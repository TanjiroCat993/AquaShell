//! Док: своя панель внизу каждого монитора. Закреплённые и запущенные программы, увеличение под курсором
//! как в macOS, точки у запущенных, окна с другого экрана тусклые со значком номера экрана, корзина.
//! Стекло: в покое матовое, под курсором жидкое (dockglass.rs). Место внизу экрана резервируется (AppBar),
//! чтобы развёрнутые окна не уходили под док. На экране, где работает док MyDockFinder, наш по умолчанию не ставится.
//! Перетаскивание: значки переставляются мышью, вынос вверх убирает из дока, файлы из Проводника
//! бросаются на док через OLE (закрепить, открыть программой, в корзину).

#[path="dock_input.rs"] mod dock_input;
use dock_input::Frame as DockFrame;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use windows::core::{implement, w, Interface, Result, BOOL, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::{CoCreateInstance, IDataObject, IPersistFile, CLSCTX_INPROC_SERVER, DVASPECT_CONTENT, FORMATETC, STGM_READ, TYMED_HGLOBAL};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::{
    IDropTarget, IDropTarget_Impl, OleInitialize, OleUninitialize, RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop, CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK,
    DROPEFFECT_MOVE, DROPEFFECT_NONE,
};
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_numerics::Matrix3x2;

use crate::anim::Spring;
use crate::dockglass::{Backdrop, DockGlass, DockParams, WM_APP_BACKDROP};
use crate::gfx::{color, rect, Gfx};
use crate::icons;
use crate::menu::{self, MenuItem, WM_APP_MENU};
use crate::winlist::{self, AppWindow, DockCoverage, Watcher, WM_APP_DESKTOP_SWITCH, WM_APP_WINDOWS};

const MDF: &str = "C:\\MyDockFinder";
const TRASH: &str = "::{645FF040-5081-101B-9F08-00AA002F954E}";
const EXPLORER: &str = "c:\\windows\\explorer.exe";
/// Per-monitor reconciliation. Two observations avoid racing an in-flight shell layout.
#[derive(Default)]
struct ReserveWatch {
    mismatch: u8,
    attempts: u8,
    retry_at: Option<Instant>,
}

impl ReserveWatch {
    fn repair_due(&mut self, wanted: bool, registered: bool, work_bottom: i32, target: i32, now: Instant) -> bool {
        // A different appbar may legitimately have reserved MORE than the dock needs.
        if !wanted || (registered && work_bottom <= target) {
            *self = Self::default();
            return false;
        }
        self.mismatch = self.mismatch.saturating_add(1);
        if self.mismatch < 2 || self.retry_at.is_some_and(|t| now < t) { return false; }
        self.attempts = self.attempts.saturating_add(1);
        self.retry_at = Some(now + Duration::from_secs((1u64 << self.attempts.min(5)).min(30)));
        true
    }
}

const WM_APPBAR: u32 = 0x8000 + 30;
const WM_MOUSELEAVE_: u32 = 0x02A3;
const T_HOUSE: usize = 1;
const T_REFRESH: usize = 2;
const T_BACKDROP: usize = 3;
/// срок скрытия после ухода курсора
const T_HIDE: usize = 4;
/// превью окон: задержка наведения
const T_PREVIEW: usize = 5;
/// проверка ухода, если Windows не прислала WM_MOUSELEAVE
const T_HOVER: usize = 6;
/// перетаскивание значка: опрос Esc (док не получает фокус клавиатуры, WM_KEYDOWN к нему не приходит)
const T_DRAGKEY: usize = 7;
const T_DESKTOP_ACTIVATE: usize = 8;
/// опрос нижнего края, пока док убран
const T_EDGE: usize = 9;
const DEFAULT_HIDE_DELAY_MS: u32 = 1000;
/// поток корзины закончил перемещение файлов: обновить значок корзины
const WM_APP_TRASHED: u32 = 0x8000 + 31;
/// RegisterShellHookWindow: HSHELL_REDRAW и старший бит (вместе это HSHELL_FLASH)
const HSHELL_REDRAW_: usize = 6;
const HSHELL_HIGHBIT_: usize = 0x8000;
/// сдвиг мыши (px), после которого нажатие становится перетаскиванием
const DRAG_START_PX: f32 = 4.0;
/// MK_LBUTTON в wParam сообщений мыши
const MK_LBUTTON_: usize = 0x0001;
/// окно дока делаем по максимуму увеличения: размер и увеличение меняются на лету без пересоздания
const WIN_MAG_MAX: f32 = 128.0;
pub(crate) const MIN_ICON_SIZE: f32 = 20.0;
pub(crate) const MAX_RESERVE: f32 = 160.0;
pub(crate) const DEFAULT_MARGIN: f32 = 4.0;
pub(crate) const MAX_MARGIN: f32 = 24.0;
// Радиус размытия тени в dock.hlsl.
const SHADOW_BLUR: f32 = 18.0;
/// закреплённый разделитель в dock.txt
const SEP_PATH: &str = "---";

#[derive(Clone, Copy, PartialEq, Debug)]
enum HideMode {
    /// всегда видно
    Always,
    /// прячется, пока курсор не подойдёт к краю экрана
    Auto,
    /// прячется, когда активное окно заходит на док
    Smart,
}

/// Вызовы, которые синхронно шлют сообщения своим окнам (SetCapture, ReleaseCapture): выполняются
/// после выхода из заимствования состояния (конец wndproc, кадра или метода IDropTarget).
#[derive(Clone, Copy, Debug, PartialEq)]
enum Deferred {
    Capture(isize),
    Release(isize),
    Activate(isize),
    Minimize(isize),
}

thread_local! {
    static DEFERRED: RefCell<Vec<Deferred>> = const { RefCell::new(Vec::new()) };
    /// OleInitialize сделан доком (снять при выходе)
    static OLE_INIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn defer(d: Deferred) {
    DEFERRED.with(|q| q.borrow_mut().push(d));
}

/// Выполнить отложенное. Вызывать только вне with_docks.
fn run_deferred() {
    loop {
        let next = DEFERRED.with(|q| {
            let mut q = q.borrow_mut();
            if q.is_empty() {
                None
            } else {
                Some(q.remove(0))
            }
        });
        let Some(d) = next else { break };
        unsafe {
            match d {
                Deferred::Capture(h) => {
                    let _ = SetCapture(HWND(h as *mut _));
                }
                Deferred::Release(h) => {
                    if GetCapture() == HWND(h as *mut _) {
                        let _ = ReleaseCapture();
                    }
                }
                Deferred::Activate(h) => winlist::activate(h),
                Deferred::Minimize(h) => winlist::minimize(h),
            }
        }
    }
}

thread_local! {
    /// события, пришедшие, пока состояние было занято (повторный вход): доделаем в следующем кадре
    static LOST_WINDOWS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static LOST_DESKTOP_SWITCH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static LOST_BACKDROP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static TASKBAR_CREATED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// RegisterWindowMessage("SHELLHOOK"): HSHELL_FLASH и прочее от RegisterShellHookWindow
    static SHELL_MSG: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}
// Fresh Windows toasts travel from the existing listener to the dock UI thread.
static TOAST_ATTENTION_ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static TOAST_ATTENTION: std::sync::Mutex<VecDeque<(String, String)>> = std::sync::Mutex::new(VecDeque::new());

pub(crate) fn toast_attention_enabled() -> bool {
    TOAST_ATTENTION_ENABLED.load(std::sync::atomic::Ordering::Acquire)
}

pub(crate) fn queue_toast_attention(aumid: &str, app: &str) -> bool {
    if !toast_attention_enabled() || (aumid.trim().is_empty() && app.trim().is_empty()) {
        return false;
    }
    let Ok(mut q) = TOAST_ATTENTION.lock() else { return false; };
    if q.iter().any(|(a, n)| a.eq_ignore_ascii_case(aumid) && n.eq_ignore_ascii_case(app)) {
        return false;
    }
    // Never let a burst queue up indefinitely. A single event per sender is enough.
    if q.len() == 64 { q.pop_front(); }
    q.push_back((aumid.to_owned(), app.to_owned()));
    true
}

static FRAMES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static REFRESHES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static WHY: [std::sync::atomic::AtomicU32; 7] = [const { std::sync::atomic::AtomicU32::new(0) }; 7];
static HOUSE_TICKS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

// пункты меню
const MI_WIN: u32 = 1000; // 1000.. окна программы
const MI_NEW: u32 = 900;
const MI_PIN: u32 = 901;
const MI_UNPIN: u32 = 902;
const MI_CLOSE_ALL: u32 = 903;
const MI_UNPIN_CLOSE_ALL: u32 = 904;
const MI_TRASH_OPEN: u32 = 910;
const MI_TRASH_EMPTY: u32 = 911;
const MI_SIZE: u32 = 920; // 920.. размеры
const MI_MAG: u32 = 930;
const MI_VISIBLE: u32 = 931;
const MI_RESERVE: u32 = 932;
const MI_TASKBAR: u32 = 933;
const MI_SETTINGS: u32 = 934;
const MI_AUTOHIDE: u32 = 935;
const MI_ADD_SEP: u32 = 936;
const MI_DEL_SEP: u32 = 937;
const MI_EXIT: u32 = 938;
const MI_CHECK_UPDATES: u32 = 1938;
const MI_ADD_SEP_AFTER: u32 = 939;
const MI_REVEAL: u32 = 940;
const MI_LOCK: u32 = 941;
const MI_ICON: u32 = 942;
const SIZES: [(f32, &str); 3] = [(36.0, "Значки: маленькие"), (42.0, "Значки: обычные"), (52.0, "Значки: крупные")];

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    App,
    Sep,
    Trash,
}

#[derive(Clone, Eq, Hash, PartialEq)]
enum IconSource {
    Path,
    LiveExe(String),
    Package(String),
    Window(isize),
}

#[derive(Clone, Eq, Hash, PartialEq)]
struct IconKey {
    app: String,
    source: IconSource,
}

struct Item {
    key: String,
    kind: Kind,
    /// что запускать (exe, lnk, "shell:AppsFolder\..")
    path: String,
    name: String,
    pinned: bool,
    /// окна на этом мониторе (сверху вниз по Z)
    here: Vec<isize>,
    /// окна на других мониторах: (окно, номер экрана с 1)
    other: Vec<(isize, usize)>,
    active: bool,
    run_dot: Spring,
    appear: Spring,
    removing: bool,
    bmp: Option<ID2D1Bitmap1>,
    bmp_key: Option<IconKey>,
    bounce_t0: Option<Instant>,
    /// 1 = место значка в ряду занято, 0 = значок поднят перетаскиванием (место схлопнуто)
    hole: Spring,
    /// 0..1: перед значком открыто место для вставки (значки расступаются)
    pre: Spring,
    /// подсветка: над значком держат файлы из Проводника
    hl: Spring,
    /// непрочитанное по заголовку окна ("(3) Discord", "Telegram (5)"), 0 = нет бейджа
    badge: u32,
    /// бейдж: 0..1 масштаб появления (пружина с отскоком)
    badge_pop: Spring,
    /// бейдж уже считали хотя бы раз (рост при первом подсчёте не повод прыгать)
    badge_seen: bool,
    /// время последнего прыжка внимания (бейдж, Windows toast, HSHELL_FLASH)
    badge_jump: Option<Instant>,
    /// прыжки «обрати внимание» или при росте бейджа: начало, число прыжков, высота в долях значка
    jump: Option<(Instant, u32, f32)>,
    /// последнее «обрати внимание» (HSHELL_FLASH): повтор не раньше, чем пользователь заглянет в программу
    attn: Option<Instant>,
}

impl Item {
    fn new(key: &str, kind: Kind, path: &str, name: &str, pinned: bool, appear: Spring) -> Item {
        Item {
            key: key.to_string(),
            kind,
            path: path.to_string(),
            name: name.to_string(),
            pinned,
            here: Vec::new(),
            other: Vec::new(),
            active: false,
            run_dot: Spring::unit(0.0, 0.28, 0.65),
            appear,
            removing: false,
            bmp: None,
            bmp_key: None,
            bounce_t0: None,
            hole: Spring::unit(1.0, 0.3, 0.92),
            pre: Spring::unit(0.0, 0.3, 0.92),
            hl: Spring::unit(0.0, 0.18, 1.0),
            badge: 0,
            badge_pop: Spring::unit(0.0, 0.32, 0.55),
            badge_seen: false,
            badge_jump: None,
            jump: None,
            attn: None,
        }
    }

    fn set_run_dot(&mut self, visible: bool) {
        let damping = if visible { 0.65 } else { 1.0 };
        self.run_dot.damping = 2.0 * damping * self.run_dot.stiffness.sqrt();
        self.run_dot.set(if visible { 1.0 } else { 0.0 });
    }

    /// Начать прыжки (если уже прыгает, не перебивать).
    fn start_jump(&mut self, count: u32, height: f32) {
        if self.jump.is_none() && self.bounce_t0.is_none() {
            self.jump = Some((Instant::now(), count, height));
        }
    }

    fn start_launch(&mut self, now: Instant) {
        if self.bounce_t0.is_none() {
            self.jump = None;
            self.bounce_t0 = Some(now);
        }
    }

    /// One attention animation for correlated toast / badge / shell events.
    /// A later independent notification can bounce again, but bursts never restart the motion.
    fn request_attention(&mut self, now: Instant, count: u32, height: f32) -> bool {
        if self.bounce_t0.is_some() || self.jump.is_some()
            || self.badge_jump.is_some_and(|last| now.saturating_duration_since(last) < Duration::from_secs(3)) {
            return false;
        }
        self.jump = Some((now, count, height));
        self.badge_jump = Some(now);
        true
    }
}

const LAUNCH_JUMPS: u32 = 2;
const LAUNCH_HEIGHT: f32 = 0.85;
const TOAST_JUMPS: u32 = 2;
const TOAST_HEIGHT: f32 = 0.80;

/// Прыжки как в macOS: каждый следующий ниже и короче (мяч теряет энергию), полёт по параболе.
/// t: секунды от начала, count: прыжков, height: высота первого в долях значка.
/// Подъём в долях значка или None, когда прыжки кончились.
fn jump_lift(t: f32, count: u32, height: f32) -> Option<f32> {
    // первый прыжок 0.62 с, высота каждого следующего 0.62 от прошлого, длительность как корень из высоты
    const FIRST: f32 = 0.62;
    const DECAY: f32 = 0.62;
    if t < 0.0 {
        return Some(0.0);
    }
    let mut t0 = 0.0;
    let mut h = height;
    for _ in 0..count {
        let d = FIRST * (h / height.max(0.001)).sqrt();
        if t < t0 + d {
            let u = (t - t0) / d;
            return Some(h * 4.0 * u * (1.0 - u));
        }
        t0 += d;
        h *= DECAY;
    }
    None
}

/// Форматы счётчиков, которые публикуют поддерживаемые приложения.
fn parse_badge(title: &str, stem: &str) -> u32 {
    fn count(text: &str) -> u32 {
        let digits = text.strip_suffix('+').unwrap_or(text);
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return 0;
        }
        digits.parse().unwrap_or(0)
    }

    let names: &[&str] = match stem {
        "telegram" => &["Telegram", "Telegram Desktop"],
        "ayugram" | "ayugram-desktop" | "ayugram desktop" => &["AyuGram", "AyuGram Desktop", "Telegram", "Telegram Desktop"],
        "discord" | "discordptb" | "discordcanary" => &["Discord", "Discord PTB", "Discord Canary"],
        _ => return 0,
    };
    let title = title.trim();
    if let Some((digits, tail)) = title.strip_prefix('(').and_then(|t| t.split_once(") ")) {
        if names.iter().any(|name| {
            tail.eq_ignore_ascii_case(name)
                || tail.get(..name.len()).is_some_and(|head| head.eq_ignore_ascii_case(name))
                    && tail.get(name.len()..).is_some_and(|rest| rest.starts_with(" | ") || rest.starts_with(" - "))
        }) {
            return count(digits);
        }
    }
    title.strip_suffix(')')
        .and_then(|t| t.rsplit_once(" ("))
        .filter(|(head, _)| names.iter().any(|name| head.eq_ignore_ascii_case(name)))
        .map_or(0, |(_, digits)| count(digits))
}

/// Текст бейджа: больше 99 не помещается.
fn badge_text(n: u32) -> String {
    if n > 99 {
        "99+".into()
    } else {
        n.to_string()
    }
}

/// Закреплённый путь. У каждого свой номер на время работы: ключ разделителя «sep:<номер>»
/// не меняется при перестановке, и разделитель не появляется заново.
struct Pin {
    path: String,
    id: u32,
    /// Число незакреплённых значков перед разделителем, явно размещённым среди запущенных.
    after_running: Option<usize>,
}

static PIN_IDS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

impl Pin {
    fn new(path: &str) -> Pin {
        Pin {
            path: path.to_string(),
            id: PIN_IDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            after_running: None,
        }
    }

    /// Обычный разделитель в конце списка идёт после всех запущенных.
    fn running_position(&self, trailing: bool) -> Option<usize> {
        self.after_running.or(trailing.then_some(usize::MAX))
    }
}

fn pinned_paths_end(pins: &[Pin]) -> usize {
    pins.iter().rposition(|p| p.path != SEP_PATH).map_or(0, |i| i + 1)
}

/// Общее для всех доков: закреплённые, окна, кэш иконок и имён, настройки.
struct Shared {
    pins: Vec<Pin>,
    wins: Vec<AppWindow>,
    fg: isize,
    icons: HashMap<IconKey, Option<icons::Icon>>,
    /// поколение набора иконок, под которое набран кэш icons (iconthemes::generation)
    theme_gen: u64,
    names: HashMap<String, String>,
    /// мониторы по порядку номеров (основной первый)
    monitors: Vec<isize>,
    size: f32,
    mag: f32,
    mag_on: bool,
    visible_mode: bool,
    reserve: bool,
    icon_px: u32,
    trash_full: bool,
    /// прятать панель задач Windows (как MyDockFinder); саму работу делает поток панели задач (tb_*)
    hide_taskbar: bool,
    /// своя высота резерва внизу (dock_reserve_px, логические px); None: по верх значков
    reserve_px: Option<f32>,
    house: u32,
    /// порядок запущенных (не закреплённых) программ
    run_order: Vec<String>,
    /// флаг --visible из командной строки
    force_visible: bool,
    hide_mode: HideMode,
    /// прятать растворением (иначе выезд вниз)
    hide_fade: bool,
    hide_delay: u32,
    /// промежуток между значками и отступ от края экрана, логические px
    spacing: f32,
    margin: f32,
    labels: bool,
    bounce: bool,
    dots: bool,
    show_running: bool,
    liquid_on: bool,
    preview_on: bool,
    preview_delay: u32,
    /// «Заблокировать перемещение значков»: перестановка и вынос выключены, бросок файлов работает
    lock_icons: bool,
    square_icons: bool,
    _watcher: Option<Watcher>,
}

fn flag(key: &str, def: bool) -> bool {
    match crate::setting(key).as_deref() {
        Some("1") => true,
        Some("0") => false,
        _ => def,
    }
}

fn num(key: &str, d: f32) -> f32 {
    crate::setting(key).and_then(|v| v.parse::<f32>().ok()).unwrap_or(d)
}

fn delay_ms(key: &str, default: u32) -> u32 {
    crate::setting(key)
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .map_or(default, |v| v.clamp(0.0, 3000.0) as u32)
}

/// Прочитать настройки дока из settings.txt.
fn load_cfg(sh: &mut Shared) {
    sh.size = num("dock_size", 42.0).clamp(MIN_ICON_SIZE, 80.0);
    sh.mag = num("dock_mag", sh.size * 1.75).clamp(sh.size, WIN_MAG_MAX);
    sh.mag_on = flag("dock_mag_on", true);
    sh.visible_mode = sh.force_visible || flag("dock_visible", false);
    sh.reserve = flag("dock_reserve", true);
    sh.reserve_px = crate::setting("dock_reserve_px").and_then(|v| v.trim().parse::<f32>().ok()).filter(|v| v.is_finite() && *v > 0.0);
    sh.hide_taskbar = flag("dock_hide_taskbar", true);
    sh.hide_mode = match crate::setting("dock_hide_mode").as_deref() {
        Some("auto") => HideMode::Auto,
        Some("smart") => HideMode::Smart,
        _ => HideMode::Always,
    };
    sh.hide_fade = crate::setting("dock_hide_anim").as_deref() == Some("fade");
    sh.hide_delay = delay_ms("dock_hide_delay_ms", DEFAULT_HIDE_DELAY_MS);
    sh.spacing = num("dock_spacing", 6.0).clamp(0.0, 48.0);
    sh.margin = num("dock_margin", DEFAULT_MARGIN).clamp(0.0, MAX_MARGIN);
    sh.labels = flag("dock_labels", true);
    sh.bounce = flag("dock_bounce", true);
    TOAST_ATTENTION_ENABLED.store(sh.bounce, std::sync::atomic::Ordering::Release);
    if !sh.bounce {
        if let Ok(mut q) = TOAST_ATTENTION.lock() { q.clear(); }
    }
    sh.dots = flag("dock_dots", true);
    sh.show_running = flag("dock_show_running", true);
    sh.liquid_on = flag("dock_liquid", true);
    sh.preview_on = flag("dock_preview", true);
    sh.preview_delay = delay_ms("dock_preview_delay_ms", crate::preview::DEFAULT_DELAY_MS);
    sh.lock_icons = flag("dock_lock_icons", false);
    sh.square_icons = flag("dock_square_icons", false);
}

struct Fonts {
    tip: IDWriteTextFormat,
    badge: IDWriteTextFormat,
}

struct Slot {
    key: String,
    l: f32,
    r: f32,
    top: f32,
    bottom: f32,
}

struct DesktopActivation {
    hwnd: HWND,
    path: String,
    exe: String,
    tried_switch: bool,
}

struct Dock {
    hwnd: HWND,
    hmon: isize,
    mon: RECT,
    /// номер экрана (с 1)
    #[allow(dead_code)]
    screen: usize,
    s: f32,
    g: Gfx,
    glass: Option<DockGlass>,
    backdrop: Option<Backdrop>,
    fonts: Fonts,
    brush: ID2D1SolidColorBrush,
    items: Vec<Item>,
    mouse: Option<(f32, f32)>,
    last_mx: f32,
    mag_cursor_velocity: f32,
    mag: Spring,
    liquid: Spring,
    tip: Spring,
    slots: Vec<Slot>,
    panel: (f32, f32, f32, f32),
    region: Option<DockFrame>,
    fullscreen: bool,
    appbar: bool,
    reserve_watch: ReserveWatch,
    menu_key: Option<String>,
    desktop_activation: Option<DesktopActivation>,
    /// При повторном открытии выбрать окно, которое свернули из этого дока.
    last_minimized: Option<(isize, Instant)>,
    /// окна из открытого меню (в порядке пунктов)
    menu_wins: Vec<isize>,
    /// последний выставленный прямоугольник AppBar (не дёргать систему зря)
    last_appbar: Option<RECT>,
    /// ключ программы под курсором и нажатой (индексы меняются при обновлении списка)
    tip_key: Option<String>,
    pressed_key: Option<String>,
    need_frame: bool,
    last_frame: Instant,
    t0: Instant,
    backdrop_fresh: bool,
    backdrop_timer: bool,
    /// когда последний раз забирали фон (ограничитель: свой Present тоже рождает кадр захвата)
    last_pull: Instant,
    last_move: Instant,
    /// 1 = док на месте, 0 = спрятан (автоскрытие)
    shown: Spring,
    /// когда курсор покинул док или изменился режим, требующий скрытия
    hide_since: Option<Instant>,
    /// верхнее окно приложения на этом мониторе заходит на док (умное скрытие)
    overlapped: bool,
    /// когда закрылось меню дока: клик, который его закрыл, не должен запускать программу
    menu_closed: Option<Instant>,
    /// значок, для которого ждём или показываем превью окон
    preview_key: Option<String>,
    hover_pos: Option<(f32, f32)>,
    hover_watch: bool,
    // ---- перетаскивание ----
    /// нажатие на значок (станет перетаскиванием после сдвига)
    press: Option<Press>,
    drag: Option<Drag>,
    /// значок летит на своё место после броска или отмены
    land: Option<String>,
    /// облачко на месте убранного значка
    poof: Option<Poof>,
    /// файлы из Проводника над доком (OLE)
    ext: Option<ExtDrag>,
    /// ширина места, которое открывается между значками (значок или разделитель)
    gap_w: f32,
    /// летящий значок: центр и подъём (0..1), метка «Удалить» (0..1)
    fx: Spring,
    fy: Spring,
    flift: Spring,
    frm: Spring,
    /// новый порядок после броска: применит Docks (нужно обновить все доки)
    commit: Option<(Vec<Ent>, String)>,
    /// окно зарегистрировано как цель OLE
    drop_reg: bool,
}

/// Нажатие на значок или разделитель.
struct Press {
    key: String,
    x: f32,
    y: f32,
}

/// Перетаскивание значка внутри своего дока.
struct Drag {
    key: String,
    kind: Kind,
    pinned: bool,
    /// можно убрать из дока выносом вверх
    removable: bool,
    /// курсор относительно центра значка в момент начала, в долях размера значка
    grab: (f32, f32),
    /// место вставки в ряду без перетаскиваемого значка
    insert: usize,
    /// исходное место в том же ряду
    from: usize,
    /// значок унесён вверх, в зону «Удалить»
    out: bool,
}

/// Облачко: значок убрали из дока.
struct Poof {
    x: f32,
    y: f32,
    size: f32,
    t0: Instant,
    bmp: Option<ID2D1Bitmap1>,
    sep: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum ExtTarget {
    None,
    /// закрепить на этом месте ряда
    Insert(usize),
    /// открыть файлы программой (ключ значка)
    Open(String),
    /// переместить в корзину
    Trash,
}

/// Файлы, которые тянут из Проводника над доком.
struct ExtDrag {
    files: Vec<String>,
    /// все файлы exe или lnk (их только закрепляют)
    apps: bool,
    /// все файлы можно закрепить (exe, lnk, папки)
    pinnable: bool,
    target: ExtTarget,
}

const DROP_DURATION: f32 = 0.45;

struct Docks {
    sh: Shared,
    docks: Vec<Dock>,
}

thread_local! {
    static DOCKS: RefCell<Option<Docks>> = const { RefCell::new(None) };
    static MDF_TIMER: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn with_docks<R>(f: impl FnOnce(&mut Docks) -> R) -> Option<R> {
    DOCKS.with(|d| d.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

fn text_format(dw: &IDWriteFactory, family: PCWSTR, weight: DWRITE_FONT_WEIGHT, size: f32) -> Result<IDWriteTextFormat> {
    unsafe {
        let f = dw.CreateTextFormat(family, None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("ru-ru"))?;
        f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
        f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        Ok(f)
    }
}

// ---------------- ключи программ ----------------

/// Ключ окна: путь exe, а для UWP AUMID (у них exe не запускается напрямую).
fn win_key(w: &AppWindow) -> String {
    let uwp = w.exe.is_empty() || w.exe.ends_with("\\applicationframehost.exe") || w.exe.contains("\\windowsapps\\");
    match &w.aumid {
        Some(a) if uwp || is_package_aumid(a) => format!("aumid:{}", a.to_lowercase()),
        _ => w.exe.clone(),
    }
}

fn is_package_aumid(aumid: &str) -> bool {
    aumid.split_once('!').and_then(|(family, _)| family.rsplit_once('_'))
        .is_some_and(|(_, publisher)| publisher.len() == 13 && publisher.bytes().all(|b| b.is_ascii_alphanumeric()))
}

fn is_icon_host(path: &str) -> bool {
    let exe = path.rsplit(['\\', '/']).next().unwrap_or(path);
    ["applicationframehost.exe", "electron.exe", "javaw.exe", "pythonw.exe"].iter().any(|name| exe.eq_ignore_ascii_case(name))
}

fn pin_key(path: &str) -> String {
    let low = path.to_lowercase();
    match low.strip_prefix("shell:appsfolder\\") {
        Some(a) => format!("aumid:{a}"),
        None => low,
    }
}

fn win_matches(key: &str, w: &AppWindow) -> bool {
    if win_key(w) == key {
        return true;
    }
    match key.strip_prefix("aumid:") {
        Some(a) => w.aumid.as_deref().map(|x| x.to_lowercase() == a).unwrap_or(false),
        // У разных приложений бывают одинаковые имена exe, особенно у хостов.
        // По имени ищем только замену для пути, исчезнувшего после обновления.
        None => !w.exe.is_empty() && !is_icon_host(&w.exe)
            && w.exe.rsplit('\\').next() == key.rsplit('\\').next()
            && !std::path::Path::new(key).exists(),
    }
}

// Score only exact sender identities and unambiguous exact-name fallbacks. Never
// route by a substring (e.g. "Mail" must not bounce "Gmail").
fn sender_norm(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

fn sender_rank(aumid: &str, app: &str, key: &str, path: &str, name: &str, win_aumids: &[&str]) -> u8 {
    let a = aumid.trim().to_lowercase();
    let pa = pin_key(path);
    if !a.is_empty() {
        let exact = format!("aumid:{a}");
        if key == exact || pa == exact || win_aumids.iter().any(|w| w.eq_ignore_ascii_case(&a)) {
            return 4;
        }
        if a.ends_with(".exe") && a.contains(['\\', '/']) {
            let canon = |s: &str| s.to_lowercase().replace('/', "\\");
            return if canon(key) == canon(&a) || canon(path) == canon(&a) { 4 } else { 0 };
        }
        // Packaged IDs identify a specific package/application, not a generic display name.
        if a.contains('!') { return 0; }
    }
    let n = sender_norm(app);
    let stem = sender_norm(&exe_stem(path));
    let label = sender_norm(name);
    let tail = sender_norm(a.rsplit('.').next().unwrap_or(""));
    let tray_generated = a.starts_with("notifyicongeneratedaumid_");
    if !tray_generated && tail.len() >= 3 && !is_icon_host(path)
        && (tail == stem || tail == label) { return 2; }
    if n.len() >= 3 && ((!is_icon_host(path) && n == stem) || n == label) { return 1; }
    0
}

fn unique_sender_index(scores: impl Iterator<Item=(usize, u8)>) -> Option<usize> {
    let mut best = 0;
    let mut found = None;
    for (i, score) in scores {
        if score > best {
            best = score;
            found = Some(i);
        } else if score > 0 && score == best {
            found = None;
        }
    }
    found
}

fn pins_path() -> String {
    let dir = std::env::var("LOCALAPPDATA").map(|d| format!("{d}\\AquaShell")).unwrap_or_else(|_| ".".into());
    let _ = std::fs::create_dir_all(&dir);
    format!("{dir}\\dock.txt")
}

const SEP_RUNNING_PREFIX: &str = "# after-running=";

fn parse_pins(text: &str) -> Vec<Pin> {
    let mut pins: Vec<Pin> = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(n) = line.strip_prefix(SEP_RUNNING_PREFIX) {
            if let Some(sep) = pins.last_mut().filter(|pin| pin.path == SEP_PATH) {
                sep.after_running = n.parse().ok();
            }
        } else if !line.starts_with('#') {
            pins.push(Pin::new(line));
        }
    }
    pins
}

fn load_pins() -> Option<Vec<Pin>> {
    let text = std::fs::read_to_string(pins_path()).ok()?;
    Some(parse_pins(&text))
}

fn pins_text(pins: &[Pin]) -> String {
    let mut out = String::from("# Закреплённые в доке AquaShell: по одному пути в строке (exe, lnk или shell:AppsFolder\\<AUMID>)\n");
    for p in pins {
        out.push_str(&p.path);
        out.push('\n');
        if let Some(n) = p.after_running {
            out.push_str(&format!("{SEP_RUNNING_PREFIX}{n}\n"));
        }
    }
    out
}

fn save_pins(pins: &[Pin]) {
    let _ = std::fs::write(pins_path(), pins_text(pins));
}

fn exe_stem(path: &str) -> String {
    let file = path.rsplit('\\').next().unwrap_or(path);
    file.rsplit_once('.').map(|(a, _)| a).unwrap_or(file).to_lowercase()
}

// ---------------- порядок значков: чистая логика (тесты внизу файла) ----------------

/// Элемент ряда для перестановки. Разделители могут стоять и среди запущенных.
#[derive(Clone, Debug, PartialEq)]
struct Ent {
    key: String,
    path: String,
    pinned: bool,
    /// номер закреплённого (Pin::id), 0 у незакреплённых и новых
    id: u32,
    after_running: Option<usize>,
}

fn pinned_apps_end(ents: &[Ent]) -> usize {
    ents.iter().rposition(|e| e.pinned && e.path != SEP_PATH).map_or(0, |i| i + 1)
}

/// Тащить можно всё, кроме корзины, пока значки не заблокированы.
fn can_drag(kind: Kind, lock: bool) -> bool {
    !lock && kind != Kind::Trash
}

/// Убрать выносом можно закреплённое (кроме Finder) и разделитель. Корзину и запущенное незакреплённое нельзя.
fn can_remove(kind: Kind, key: &str, pinned: bool) -> bool {
    kind != Kind::Trash && pinned && key != EXPLORER
}

/// Перенос элемента с места from на место to (to: индекс в ряду без переносимого).
/// Приложение можно переставить только в пределах его группы.
/// None: ничего не меняется.
fn plan_move(ents: &[Ent], from: usize, to: usize) -> Option<Vec<Ent>> {
    let e = ents.get(from)?;
    let pinned_end = pinned_apps_end(ents);
    let mut to = to.min(ents.len() - 1);
    if !e.pinned {
        let trailing = ents.iter().rev().take_while(|e| e.path == SEP_PATH && e.after_running.is_none()).count();
        to = to.max(pinned_end).min(ents.len() - 1 - trailing);
    } else if e.path != SEP_PATH {
        to = to.min(pinned_end - 1);
    }
    if to == from {
        return None;
    }
    let mut rest = ents.to_vec();
    let mut e = rest.remove(from);
    if e.path == SEP_PATH {
        let pinned_end = pinned_end - usize::from(from < pinned_end);
        let among_running = to >= pinned_end && rest[to..].iter().any(|e| !e.pinned);
        e.after_running = among_running.then(|| rest[..to].iter().filter(|e| !e.pinned).count());
    }
    rest.insert(to, e);
    Some(rest)
}

/// Убрать из дока (вынос вверх): закреплённое открепляется (если программа запущена, обновление вернёт её
/// в запущенные), разделитель удаляется. Finder, корзину и незакреплённое убрать нельзя.
fn plan_remove(ents: &[Ent], idx: usize) -> Option<Vec<Ent>> {
    let e = ents.get(idx)?;
    let kind = if e.path == SEP_PATH { Kind::Sep } else { Kind::App };
    if !can_remove(kind, &e.key, e.pinned) {
        return None;
    }
    let mut out = ents.to_vec();
    out.remove(idx);
    Some(out)
}

/// Закрепить пути из Проводника на месте to (не дальше конца закреплённых). Уже закреплённый путь переезжает,
/// запущенный незакреплённый становится закреплённым.
fn plan_insert(ents: &[Ent], to: usize, paths: &[String]) -> Vec<Ent> {
    let pinned = pinned_apps_end(ents);
    let mut out = ents.to_vec();
    let mut at = to.min(pinned);
    for path in paths {
        let key = pin_key(path);
        let mut id = 0;
        if let Some(i) = out.iter().position(|e| e.key == key && e.path != SEP_PATH) {
            let old = out.remove(i);
            if old.pinned {
                id = old.id;
            }
            if i < at {
                at -= 1;
            }
        }
        out.insert(at, Ent { key, path: path.clone(), pinned: true, id, after_running: None });
        at += 1;
    }
    out
}

/// Закреплённые из ряда (номера сохраняются, новым выдаются).
fn pins_from(seq: &[Ent]) -> Vec<Pin> {
    let mut pins = Vec::new();
    let mut running = 0;
    let running_total = seq.iter().filter(|e| !e.pinned).count();
    for e in seq {
        if e.pinned {
            let mut pin = if e.id == 0 {
                Pin::new(&e.path)
            } else {
                Pin { path: e.path.clone(), id: e.id, after_running: None }
            };
            // Позиция может быть временно прижата к концу, если открыто меньше окон.
            pin.after_running = e.after_running.map(|after| if running == running_total { after.max(running) } else { running });
            pins.push(pin);
        } else {
            running += 1;
        }
    }
    pins
}

/// Ближайшее к x место вставки: индекс в ряду (0..=max_j) по центрам промежутков.
/// widths: ширины всех элементов дока в покое (у поднятого 0), movable: какие из них можно раздвигать
/// (их порядок и есть ряд), end: индекс элемента, перед которым вставка в конец ряда.
fn nearest_insert(widths: &[f32], movable: &[usize], end: usize, cx: f32, gap: f32, gap_w: f32, x: f32, max_j: usize) -> usize {
    let total: f32 = widths.iter().sum::<f32>() + gap_w - gap;
    let left0 = cx - total / 2.0;
    let mut acc = 0.0;
    let mut best = (0usize, f32::MAX);
    let mut j = 0usize;
    for (i, w) in widths.iter().enumerate() {
        let is_cand = movable.contains(&i) || (i == end && j == movable.len());
        if is_cand && j <= max_j {
            let g = left0 + acc + (gap_w - gap) / 2.0;
            let d = (x - g).abs();
            if d < best.1 {
                best = (j, d);
            }
        }
        if movable.contains(&i) {
            j += 1;
        }
        acc += w;
    }
    best.0
}

/// exe или ярлык: такие файлы из Проводника только закрепляются.
fn is_app_path(p: &str) -> bool {
    let low = p.to_lowercase();
    low.ends_with(".exe") || low.ends_with(".lnk")
}

/// Пути в кавычках через пробел (обратная косая в конце удваивается, иначе она съест кавычку).
fn quote_args(files: &[String]) -> String {
    files
        .iter()
        .map(|f| {
            let f = if f.ends_with('\\') { format!("{f}\\") } else { f.clone() };
            format!("\"{f}\"")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Действие при броске. Закрепление: LINK (или COPY), открыть программой: COPY (или LINK),
/// корзина: только MOVE (источник, который не разрешает перемещение, в корзину не бросить).
fn drop_effect(target: &ExtTarget, allowed: u32) -> u32 {
    let pick = |order: &[DROPEFFECT]| order.iter().map(|e| e.0).find(|e| allowed & e != 0).unwrap_or(0);
    match target {
        ExtTarget::None => 0,
        ExtTarget::Insert(_) => pick(&[DROPEFFECT_LINK, DROPEFFECT_COPY]),
        ExtTarget::Open(_) => pick(&[DROPEFFECT_COPY, DROPEFFECT_LINK]),
        ExtTarget::Trash => pick(&[DROPEFFECT_MOVE]),
    }
}

/// Нажата ли какая-нибудь кнопка мыши (физическая: левая, правая или средняя, перестановка кнопок не важна).
fn any_button_down() -> bool {
    [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON].iter().any(|k| unsafe { GetAsyncKeyState(k.0 as i32) } as u16 & 0x8000 != 0)
}

fn px_spring() -> Spring {
    let mut sp = Spring::apple(0.0, 0.3, 0.84);
    sp.eps = 0.4;
    sp
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

// ---------------- файлы из Проводника (OLE) ----------------

/// Пути из CF_HDROP. Пусто, если перетаскивают не файлы.
fn drop_files(obj: &IDataObject) -> Vec<String> {
    let mut out = Vec::new();
    unsafe {
        let fmt = FORMATETC { cfFormat: CF_HDROP.0, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 };
        let Ok(mut med) = obj.GetData(&fmt) else { return out };
        let h = HDROP(med.u.hGlobal.0);
        let n = DragQueryFileW(h, u32::MAX, None);
        for i in 0..n.min(512) {
            let len = DragQueryFileW(h, i, None);
            let mut buf = vec![0u16; len as usize + 1];
            let got = DragQueryFileW(h, i, Some(&mut buf));
            if got > 0 {
                out.push(String::from_utf16_lossy(&buf[..got as usize]));
            }
        }
        ReleaseStgMedium(&mut med);
    }
    out
}

/// Цель ярлыка: (exe, аргументы ярлыка). None, если у ярлыка нет пути к файлу (UWP и т.п.).
fn resolve_lnk(path: &str) -> Option<(String, String)> {
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let pf: IPersistFile = link.cast().ok()?;
        pf.Load(PCWSTR(wide(path).as_ptr()), STGM_READ).ok()?;
        let mut buf = [0u16; 1024];
        link.GetPath(&mut buf, std::ptr::null_mut(), 0).ok()?;
        let n = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
        let target = String::from_utf16_lossy(&buf[..n]);
        if target.is_empty() {
            return None;
        }
        let mut abuf = [0u16; 1024];
        let _ = link.GetArguments(&mut abuf);
        let n = abuf.iter().position(|c| *c == 0).unwrap_or(abuf.len());
        Some((target, String::from_utf16_lossy(&abuf[..n])))
    }
}

/// Что закрепить вместо брошенного ярлыка: его exe, если у ярлыка нет своих аргументов
/// (тогда значок узнаёт окна программы и ставит точку). Иначе сам ярлык.
fn pin_path_for(path: &str) -> String {
    if path.to_lowercase().ends_with(".lnk") {
        if let Some((t, args)) = resolve_lnk(path) {
            if args.trim().is_empty() && t.to_lowercase().ends_with(".exe") && std::path::Path::new(&t).exists() {
                return t;
            }
        }
    }
    path.to_string()
}

/// Открыть файлы программой значка (в отдельном потоке: ярлыки, UWP, запуск).
fn open_with(app: String, files: Vec<String>) {
    let _ = std::thread::Builder::new().name("dock-open".into()).spawn(move || unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
        let low = app.to_lowercase();
        if let Some(aumid) = low.strip_prefix("shell:appsfolder\\").map(|_| app["shell:AppsFolder\\".len()..].to_string()) {
            if let Err(e) = activate_for_files(&aumid, &files) {
                crate::log(&format!("док: не открылось в {aumid}: {e}"));
            }
        } else if low == EXPLORER {
            // Finder: каждую папку или файл отдельно (explorer берёт только первый путь)
            for f in &files {
                winlist::launch(&app, &quote_args(std::slice::from_ref(f)));
            }
        } else if low.ends_with(".lnk") {
            match resolve_lnk(&app) {
                Some((exe, args)) => {
                    let a = if args.trim().is_empty() { quote_args(&files) } else { format!("{args} {}", quote_args(&files)) };
                    winlist::launch(&exe, &a);
                }
                None => winlist::launch(&app, &quote_args(&files)),
            }
        } else {
            winlist::launch(&app, &quote_args(&files));
        }
        windows::Win32::System::Com::CoUninitialize();
    });
}

/// UWP: открыть файлы приложением через IApplicationActivationManager.
unsafe fn activate_for_files(aumid: &str, files: &[String]) -> Result<()> {
    let mgr: IApplicationActivationManager = CoCreateInstance(&ApplicationActivationManager, None, windows::Win32::System::Com::CLSCTX_LOCAL_SERVER)?;
    // по одному файлу за раз: массив из нескольких элементов требует PIDL (лишняя часть windows crate)
    let mut last = Ok(());
    for f in files {
        let item: Result<IShellItem> = SHCreateItemFromParsingName(PCWSTR(wide(f).as_ptr()), None);
        last = item.and_then(|it| SHCreateShellItemArrayFromShellItem::<_, IShellItemArray>(&it)).and_then(|arr| mgr.ActivateForFile(PCWSTR(wide(aumid).as_ptr()), &arr, w!("open")).map(|_| ()));
    }
    last
}

/// Переместить в корзину (только корзина: FOFX_RECYCLEONDELETE + FOF_ALLOWUNDO; если файл в корзину не
/// влезает, Проводник сам спросит про удаление насовсем, молча мы ничего не удаляем).
fn recycle(files: Vec<String>, notify: isize) {
    let _ = std::thread::Builder::new().name("dock-trash".into()).spawn(move || unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
        let r = (|| -> Result<()> {
            let op: IFileOperation = CoCreateInstance(&FileOperation, None, windows::Win32::System::Com::CLSCTX_ALL)?;
            op.SetOperationFlags(FOF_ALLOWUNDO | FOFX_RECYCLEONDELETE | FOF_WANTNUKEWARNING | FOFX_ADDUNDORECORD)?;
            let mut n = 0;
            for f in &files {
                let item: Result<IShellItem> = SHCreateItemFromParsingName(PCWSTR(wide(f).as_ptr()), None);
                if let Ok(item) = item {
                    op.DeleteItem(&item, None)?;
                    n += 1;
                }
            }
            if n > 0 {
                op.PerformOperations()?;
            }
            Ok(())
        })();
        if let Err(e) = r {
            crate::log(&format!("док: в корзину не переместилось: {e}"));
        }
        let _ = PostMessageW(Some(HWND(notify as *mut _)), WM_APP_TRASHED, WPARAM(0), LPARAM(0));
        windows::Win32::System::Com::CoUninitialize();
    });
}

/// Цель OLE на окне дока: всё делает состояние доков, сюда только приходят вызовы.
#[implement(IDropTarget)]
struct DropTarget {
    hwnd: isize,
}

/// Вызов в состояние доков из метода IDropTarget: без паники наружу, отложенное после.
fn ext_call(hwnd: isize, f: impl FnOnce(&mut Docks, usize) -> u32) -> u32 {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        with_docks(|d| {
            let i = d.dock_index(HWND(hwnd as *mut _))?;
            Some(f(d, i))
        })
        .flatten()
        .unwrap_or(0)
    }));
    run_deferred();
    r.unwrap_or_else(|_| {
        crate::log("док: паника в обработчике перетаскивания файлов");
        0
    })
}

fn set_effect(p: *mut DROPEFFECT, v: u32) {
    if let Some(e) = unsafe { p.as_mut() } {
        *e = DROPEFFECT(v);
    }
}

fn effect_in(p: *mut DROPEFFECT) -> u32 {
    unsafe { p.as_ref().map(|e| e.0).unwrap_or(0) }
}

impl IDropTarget_Impl for DropTarget_Impl {
    fn DragEnter(&self, obj: windows_core::Ref<IDataObject>, _keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let files = obj.ok().map(drop_files).unwrap_or_default();
        let allowed = effect_in(effect);
        let p = POINT { x: pt.x, y: pt.y };
        let n = files.len();
        let r = ext_call(self.hwnd, |d, i| d.ext_enter(i, files, p, allowed));
        crate::log(&format!("док: файлы над доком: {n}, можно {allowed:#x}, ответ {r:#x}"));
        set_effect(effect, r);
        Ok(())
    }

    fn DragOver(&self, _keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let allowed = effect_in(effect);
        let p = POINT { x: pt.x, y: pt.y };
        let r = ext_call(self.hwnd, |d, i| d.ext_over(i, p, allowed));
        set_effect(effect, r);
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        ext_call(self.hwnd, |d, i| {
            d.ext_leave(i);
            0
        });
        Ok(())
    }

    fn Drop(&self, _obj: windows_core::Ref<IDataObject>, _keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let allowed = effect_in(effect);
        let p = POINT { x: pt.x, y: pt.y };
        let r = ext_call(self.hwnd, |d, i| d.ext_drop(i, p, allowed));
        set_effect(effect, r);
        Ok(())
    }
}

impl Shared {
    fn name_of(&mut self, key: &str, path: &str) -> String {
        if let Some(n) = self.names.get(key) {
            return n.clone();
        }
        let n = if key == "trash" {
            "Корзина".to_string()
        } else {
            let n = icons::display_name(path);
            if n.is_empty() {
                exe_stem(path)
            } else {
                n
            }
        };
        self.names.insert(key.to_string(), n.clone());
        n
    }

    /// Ключ кэша иконки (у корзины два состояния).
    fn icon_key(&self, key: &str, path: &str, win: Option<&AppWindow>) -> IconKey {
        let app = if key == "trash" {
            if self.trash_full { "trash:full".into() } else { "trash:empty".into() }
        } else {
            key.to_string()
        };
        let aumid = path.split_once('\\').filter(|(prefix, _)| prefix.eq_ignore_ascii_case("shell:AppsFolder")).map(|(_, a)| a)
            .or_else(|| win.and_then(|w| w.aumid.as_deref()).filter(|a| is_package_aumid(a)));
        let source = match (aumid, win) {
            (Some(a), _) => IconSource::Package(a.to_string()),
            (None, Some(w)) if is_icon_host(&w.exe) || w.exe.is_empty() => IconSource::Window(w.hwnd),
            (None, Some(w)) if !path.eq_ignore_ascii_case(&w.exe) && !std::path::Path::new(path).exists() => IconSource::LiveExe(w.exe.clone()),
            _ => IconSource::Path,
        };
        IconKey { app, source }
    }

    fn icon(&mut self, ik: &IconKey, path: &str, win: Option<&AppWindow>) -> Option<icons::Icon> {
        if let Some(i) = self.icons.get(ik) {
            return i.clone();
        }
        let px = self.icon_px;
        let mdf = |rel: &str| -> Option<icons::Icon> {
            let p = format!("{MDF}\\{rel}");
            if std::path::Path::new(&p).exists() {
                let icon = icons::from_file_plain(&p, px);
                #[cfg(debug_assertions)]
                if icon.is_some() {
                    crate::log("значок дока: системное оформление MyDockFinder");
                }
                icon
            } else {
                None
            }
        };
        // своя иконка (окно «Изменить иконку…», icons.txt) важнее всего остального
        let custom = if ik.app.starts_with("trash:") {
            None
        } else {
            icons::override_for(&ik.app).or_else(|| icons::override_for(path)).and_then(|spec| icons::from_spec(&spec, px))
        };
        // потом иконка из выбранного набора (Настройки, Иконки): по имени exe, цели ярлыка или AUMID
        let themed = if custom.is_some() {
            None
        } else if ik.app.starts_with("trash:") {
            crate::iconthemes::trash_icon(ik.app == "trash:full", px)
        } else {
            let exe = win.map(|w| w.exe.as_str()).unwrap_or("");
            let aumid = match &ik.source {
                IconSource::Package(a) => format!("shell:AppsFolder\\{a}"),
                _ => String::new(),
            };
            let names = crate::iconthemes::names_for(&[path, &ik.app, exe, &aumid]);
            crate::iconthemes::app_icon(&names, px)
        };
        let icon = if custom.is_some() {
            #[cfg(debug_assertions)]
            crate::log("значок дока: пользовательская картинка");
            custom
        } else if themed.is_some() {
            themed
        } else if ik.app == "trash:full" {
            mdf("icons\\mac-icon\\app\\Trash_Full.png").or_else(|| icons::for_path(TRASH, px))
        } else if ik.app == "trash:empty" {
            mdf("icons\\mac-icon\\app\\Trash_Empty.png").or_else(|| icons::for_path(TRASH, px))
        } else if ik.app == EXPLORER {
            mdf("icons\\mac-icon\\app\\Finder.png").or_else(|| icons::for_path(path, px))
        } else {
            match &ik.source {
                IconSource::Package(aumid) => icons::for_aumid(aumid, px)
                    .or_else(|| win.filter(|w| !w.exe.is_empty() && !is_icon_host(&w.exe)).and_then(|w| icons::for_path(&w.exe, px)))
                    .or_else(|| win.and_then(|w| icons::for_window(w.hwnd, px))),
                IconSource::Window(hwnd) => icons::for_window(*hwnd, px),
                IconSource::LiveExe(exe) => icons::for_path(exe, px),
                IconSource::Path if !is_icon_host(path) => icons::for_path(path, px),
                IconSource::Path => None,
            }
        };
        // «Квадратные значки»: один раз при загрузке, дальше значок берётся из кеша. Корзину не трогаем.
        let look = crate::iconthemes::icon_look();
        let icon = if look.active(self.square_icons) {
            icon.map(|ic| {
                if ik.app.starts_with("trash:") { ic }
                else { icons::style_icon(ic, look, self.square_icons) }
            })
        } else { icon };
        if icon.is_some() || !matches!(ik.source, IconSource::Window(_)) {
            self.icons.insert(ik.clone(), icon.clone());
        }
        icon
    }
}

/// Резерв для окон в логических px. Автоматическая высота зависит от размера значков.
fn reserve_logical(size: f32, custom: Option<f32>) -> f32 {
    custom.unwrap_or(size + 16.0).clamp(0.0, MAX_RESERVE)
}

fn screen_of(monitors: &[isize], hmon: isize) -> usize {
    monitors.iter().position(|m| *m == hmon).map(|i| i + 1).unwrap_or(0)
}

fn mdf_dock_running() -> bool {
    // док MyDockFinder: Dock_64.exe / Mydock.exe / dock.exe
    winlist::process_running(&["dock_64.exe", "mydock.exe", "dock.exe"])
}

unsafe extern "system" fn enum_mon(h: HMONITOR, _: HDC, _: *mut RECT, l: LPARAM) -> BOOL {
    let v = &mut *(l.0 as *mut Vec<(isize, RECT, bool)>);
    let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    if GetMonitorInfoW(h, &mut mi).as_bool() {
        v.push((h.0 as isize, mi.rcMonitor, mi.dwFlags & MONITORINFOF_PRIMARY != 0));
    }
    BOOL(1)
}

fn monitors() -> Vec<(isize, RECT, bool)> {
    let mut v: Vec<(isize, RECT, bool)> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(enum_mon), LPARAM(&mut v as *mut _ as isize));
    }
    // основной первый, остальные слева направо
    v.sort_by_key(|m| (!m.2, m.1.left, m.1.top));
    v
}

// ---------------- запуск ----------------

fn register_class(hinst: HINSTANCE) {
    unsafe {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: w!("AquaShellDock"),
            ..Default::default()
        };
        RegisterClassExW(&wc);
    }
}

/// Создать доки. Вызывать на UI-потоке после создания чёлки.
pub fn start(hinst: HINSTANCE) {
    let t_start = Instant::now();
    let mode = crate::setting("dock_mode").or_else(|| crate::setting("dock")).unwrap_or_else(|| "auto".into());
    if mode == "off" {
        return;
    }
    let force_visible = std::env::args().any(|a| a == "--visible");
    register_class(hinst);
    let tc = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    TASKBAR_CREATED.with(|c| c.set(tc));
    let mons = monitors();
    let skip_primary = mode == "auto" && mdf_dock_running();
    if skip_primary {
        crate::log("док: MyDockFinder работает, на основном экране наш док не ставлю");
    }
    let pins = load_pins();
    let first_run = pins.is_none();
    let mut sh = Shared {
        pins: pins.unwrap_or_default(),
        wins: winlist::list_current_desktop(),
        fg: winlist::foreground(),
        icons: HashMap::new(),
        theme_gen: crate::iconthemes::generation(),
        names: HashMap::new(),
        monitors: mons.iter().map(|m| m.0).collect(),
        size: 42.0,
        mag: 72.0,
        mag_on: true,
        visible_mode: false,
        reserve: true,
        hide_taskbar: true,
        reserve_px: None,
        house: 0,
        run_order: Vec::new(),
        icon_px: 128,
        trash_full: trash_full(),
        force_visible,
        hide_mode: HideMode::Always,
        hide_fade: false,
        hide_delay: DEFAULT_HIDE_DELAY_MS,
        spacing: 6.0,
        margin: DEFAULT_MARGIN,
        labels: true,
        bounce: true,
        dots: true,
        show_running: true,
        liquid_on: true,
        preview_on: true,
        preview_delay: crate::preview::DEFAULT_DELAY_MS,
        lock_icons: false,
            square_icons: false,
        _watcher: None,
    };
    load_cfg(&mut sh);
    if first_run {
        // первый запуск: закреплён только Проводник (Finder); остальное приходит и уходит вместе с окнами
        sh.pins.push(Pin::new("C:\\Windows\\explorer.exe"));
        save_pins(&sh.pins);
    }
    let mut docks = Vec::new();
    for (i, (hmon, mon, primary)) in mons.iter().enumerate() {
        if *primary && skip_primary {
            continue;
        }
        if mode == "primary" && !*primary {
            continue;
        }
        match Dock::new(hinst, *hmon, *mon, i + 1, &sh) {
            Ok(d) => docks.push(d),
            Err(e) => crate::log(&format!("док на экране {}: {e}", i + 1)),
        }
    }
    if docks.is_empty() && !skip_primary {
        return;
    }
    let mut all = Docks { sh, docks };
    if !all.docks.is_empty() {
        all.start_notifications();
        let t_icons = Instant::now();
        all.update_icon_resolution();
        all.refresh();
        crate::log(&format!("док: значки и окна {} мс", t_icons.elapsed().as_millis()));
        for d in &mut all.docks {
            d.show(&all.sh);
        }
    }
    crate::log(&format!("док: {} шт., запуск {} мс", all.docks.len(), t_start.elapsed().as_millis()));
    DOCKS.with(|d| *d.borrow_mut() = Some(all));
    if skip_primary {
        // Таймер потока работает и на ПК с одним монитором, пока у нас ещё нет окна дока.
        let timer = unsafe { SetTimer(None, 0, 3000, Some(check_mdf)) };
        MDF_TIMER.with(|t| t.set(timer));
        if timer == 0 {
            crate::log("док: не удалось запустить таймер проверки MyDockFinder");
        }
    }
}

fn stop_mdf_timer() {
    let timer = MDF_TIMER.with(|t| t.replace(0));
    if timer != 0 {
        let _ = unsafe { KillTimer(None, timer) };
    }
}

unsafe extern "system" fn check_mdf(_: HWND, _: u32, timer: usize, _: u32) {
    if MDF_TIMER.with(|t| t.get()) != timer {
        return;
    }
    let result = std::panic::catch_unwind(|| {
        if crate::lockscreen::is_showing() || mdf_dock_running() {
            return;
        }
        match with_docks(Docks::add_primary) {
            Some(Ok(true)) => stop_mdf_timer(),
            Some(Err(e)) => crate::log(&format!("док на основном экране: {e}")),
            _ => {}
        }
    });
    if result.is_err() {
        stop_mdf_timer();
        crate::log("док: паника при восстановлении дока на основном экране");
    }
}

pub fn wants_frames() -> bool {
    if TOAST_ATTENTION.lock().map(|q| !q.is_empty()).unwrap_or(false) {
        return true;
    }
    if LOST_WINDOWS.with(|c| c.get()) || LOST_DESKTOP_SWITCH.with(|c| c.get()) || LOST_BACKDROP.with(|c| c.get()) {
        return true;
    }
    with_docks(|d| d.docks.iter().any(|k| k.wants_frames())).unwrap_or(false)
}

pub(crate) fn popups_visible() -> bool {
    with_docks(|d| d.sh.visible_mode).unwrap_or(true)
}

pub fn frame() {
    // Drain outside the RefCell borrow; the producer never runs dock code.
    let senders: Vec<_> = TOAST_ATTENTION.lock().map(|mut q| q.drain(..).collect()).unwrap_or_default();
    with_docks(|d| {
        if LOST_DESKTOP_SWITCH.with(|c| c.replace(false)) {
            d.on_desktop_switch();
        }
        if LOST_WINDOWS.with(|c| c.replace(false)) {
            d.refresh_windows();
            for k in d.docks.iter_mut() {
                k.set_appbar_pos(&d.sh);
            }
        }
        if LOST_BACKDROP.with(|c| c.replace(false)) {
            for k in d.docks.iter_mut() {
                k.backdrop_arrived();
            }
        }
        // Window identities may have arrived in the same frame; route only
        // after refreshing them so new icons can receive notifications.
        if d.sh.bounce {
            for (aumid, app) in senders {
                for dock in &mut d.docks {
                    dock.notification_attention(&d.sh, &aumid, &app, Instant::now());
                }
            }
        }
        let Docks { sh, docks } = d;
        for k in docks.iter_mut() {
            if k.wants_frames() {
                k.frame(sh);
            }
        }
    });
    run_deferred();
}

pub fn shutdown() {
    TOAST_ATTENTION_ENABLED.store(false, std::sync::atomic::Ordering::Release);
    if let Ok(mut q) = TOAST_ATTENTION.lock() { q.clear(); }
    stop_mdf_timer();
    // состояние забираем целиком: DestroyWindow и ReleaseCapture шлют сообщения уже без заимствования
    let Some(all) = DOCKS.with(|d| d.try_borrow_mut().ok().and_then(|mut g| g.take())) else { return };
    // панель задач возвращает её поток (ждём недолго: зависший Проводник вернёт сторож)
    tb_stop();
    if SHELL_MSG.with(|c| c.replace(0)) != 0 {
        if let Some(k) = all.docks.first() {
            unsafe {
                let _ = DeregisterShellHookWindow(k.hwnd);
            }
        }
    }
    for k in all.docks {
        unsafe {
            if k.drop_reg {
                let _ = RevokeDragDrop(k.hwnd);
            }
            if GetCapture() == k.hwnd {
                let _ = ReleaseCapture();
            }
        }
        k.remove_appbar();
        if let Some(b) = k.backdrop {
            b.stop();
        }
        unsafe {
            let _ = DestroyWindow(k.hwnd);
        }
    }
    if OLE_INIT.with(|c| c.replace(false)) {
        unsafe { OleUninitialize() };
    }
}

/// Своя иконка программы поменялась (окно «Изменить иконку…»): забыть кэш и перерисовать значок.
/// key: ключ значка (как у Item). false: док занят (вызов изнутри его обработчика), позвать ещё раз позже.
pub fn icon_changed(key: &str) -> bool {
    let k = key.to_lowercase();
    DOCKS.with(|d| {
        let Ok(mut g) = d.try_borrow_mut() else { return false };
        if let Some(all) = g.as_mut() {
            all.sh.icons.retain(|ik, _| ik.app != k);
            let Docks { sh, docks } = all;
            for dk in docks.iter_mut() {
                for t in dk.items.iter_mut().filter(|t| t.key == k || t.path.to_lowercase() == k) {
                    // значок мог найтись по пути, а в кэше лежать под своим ключом
                    sh.icons.retain(|ik, _| ik.app != t.key);
                    t.bmp = None;
                    t.bmp_key = None;
                }
                dk.need_frame = true;
            }
            // sync_items заново берёт иконки у значков без картинки
            all.refresh();
        }
        true
    })
}

/// Перечитать настройки дока на лету (окно настроек, пункты меню). Вызывать вне обработчиков дока.
pub fn reload_settings() {
    let restart = with_docks(|d| {
        let old_visible = d.sh.visible_mode;
        let old_taskbar = d.sh.hide_taskbar;
        let old_hide = (d.sh.hide_mode, d.sh.hide_delay);
        let old_size = (d.sh.size, d.sh.reserve_px);
        let old_preview = (d.sh.preview_on, d.sh.preview_delay);
        let old_square = d.sh.square_icons;
        load_cfg(&mut d.sh);
        // другой набор иконок: кэш значков устарел, значки берём заново
        let theme_gen = crate::iconthemes::generation();
        let theme_changed = d.sh.theme_gen != theme_gen || d.sh.square_icons != old_square;
        if theme_changed {
            d.sh.theme_gen = theme_gen;
            d.sh.icons.clear();
            for k in d.docks.iter_mut() {
                for t in k.items.iter_mut() {
                    t.bmp = None;
                    t.bmp_key = None;
                }
                k.need_frame = true;
            }
        }
        if d.sh.visible_mode != old_visible {
            // другой источник фона стекла: проще перезапуститься
            return true;
        }
        d.update_icon_resolution();
        if d.sh.hide_taskbar != old_taskbar {
            tb_set(d.sh.hide_taskbar);
        }
        let Docks { sh, docks } = d;
        for k in docks.iter_mut() {
            let want_ab = sh.reserve && sh.hide_mode == HideMode::Always;
            if !want_ab { k.reserve_watch = ReserveWatch::default(); }
            if want_ab && !k.appbar {
                k.add_appbar(sh);
            } else if !want_ab && k.appbar {
                k.remove_appbar();
                k.appbar = false;
                k.last_appbar = None;
            } else if (sh.size, sh.reserve_px) != old_size {
                k.last_appbar = None;
                k.set_appbar_pos(sh);
            }
            if old_hide != (sh.hide_mode, sh.hide_delay) {
                k.cancel_hide();
            }
            if old_preview != (sh.preview_on, sh.preview_delay) {
                k.preview_key = None;
                k.hover_pos = None;
                unsafe { let _ = KillTimer(Some(k.hwnd), T_PREVIEW); }
            }
            k.need_frame = true;
        }
        d.refresh_windows();
        false
    })
    .unwrap_or(false);
    if restart {
        crate::request_restart();
    } else {
        menu::reload_settings();
    }
}

/// Экранный прямоугольник значка программы окна hwnd в доке его монитора (для анимации сворачивания, genie.rs).
/// Док спрятан: узкая полоска у нижнего края экрана под значком. None: дока или значка нет, док занят.
pub fn icon_rect_for_window(hwnd: isize) -> Option<RECT> {
    with_docks(|d| {
        let Docks { sh, docks } = d;
        // док, где окно в списке «здесь»; иначе док монитора окна, значок по ключу программы
        if let Some((k, t)) = docks.iter().find_map(|k| k.items.iter().find(|t| !t.removing && t.here.contains(&hwnd)).map(|t| (k, t))) {
            return k.icon_rect_of(sh, &t.key);
        }
        let w = sh.wins.iter().find(|w| w.hwnd == hwnd)?;
        let k = docks.iter().find(|k| k.hmon == w.monitor)?;
        let t = k.items.iter().find(|t| !t.removing && t.kind == Kind::App && win_matches(&t.key, w))?;
        k.icon_rect_of(sh, &t.key)
    })
    .flatten()
}

/// Значок программы окна hwnd в доке монитора hmon (сворачивание летит в док того экрана, где окно было,
/// даже если списки доков уже пересобраны и свёрнутое окно числится за другим монитором).
pub fn icon_rect_for_window_on(hwnd: isize, hmon: isize) -> Option<RECT> {
    with_docks(|d| {
        let Docks { sh, docks } = d;
        let k = docks.iter().find(|k| k.hmon == hmon)?;
        if let Some(t) = k.items.iter().find(|t| !t.removing && (t.here.contains(&hwnd) || t.other.iter().any(|o| o.0 == hwnd))) {
            return k.icon_rect_of(sh, &t.key);
        }
        let w = sh.wins.iter().find(|w| w.hwnd == hwnd)?;
        let t = k.items.iter().find(|t| !t.removing && t.kind == Kind::App && win_matches(&t.key, w))?;
        k.icon_rect_of(sh, &t.key)
    })
    .flatten()
}

/// Ждать следующего кадра композиции (вместо vsync в Present: окон несколько).
pub fn wait_vblank() {
    unsafe {
        let _ = DwmFlush();
    }
}

unsafe extern "system" fn enum_trays(h: HWND, l: LPARAM) -> BOOL {
    let v = &mut *(l.0 as *mut Vec<HWND>);
    let mut cls = [0u16; 64];
    let n = GetClassNameW(h, &mut cls);
    let c = String::from_utf16_lossy(&cls[..n.max(0) as usize]);
    // старая кнопка «Пуск»: отдельное верхнее окно класса Button у Проводника, всегда видимое;
    // когда наше меню забирает фокус, она на миг оказывается поверх дока
    if c == "Shell_TrayWnd" || c == "Shell_SecondaryTrayWnd" || c == "Button" {
        v.push(h);
    }
    BOOL(1)
}

fn pid_of_win(h: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(h, Some(&mut pid));
    }
    pid
}

fn trays() -> Vec<HWND> {
    let mut v: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(enum_trays), LPARAM(&mut v as *mut _ as isize));
    }
    // окна панели задач первыми; кнопки Button только Проводника (того же процесса, что панель)
    let (mut tr, bt): (Vec<HWND>, Vec<HWND>) = v.into_iter().partition(|h| is_tray_class(*h));
    let pids: Vec<u32> = tr.iter().map(|h| pid_of_win(*h)).collect();
    tr.extend(bt.into_iter().filter(|h| pids.contains(&pid_of_win(*h))));
    tr
}

fn is_tray_class(h: HWND) -> bool {
    let mut cls = [0u16; 64];
    let n = unsafe { GetClassNameW(h, &mut cls) };
    let c = String::from_utf16_lossy(&cls[..n.max(0) as usize]);
    c == "Shell_TrayWnd" || c == "Shell_SecondaryTrayWnd"
}

/// Хук слушает только процесс Проводника, поэтому верхнее окно Button здесь это кнопка «Пуск».
fn is_tray(h: HWND) -> bool {
    if is_tray_class(h) {
        return true;
    }
    let mut cls = [0u16; 64];
    let n = unsafe { GetClassNameW(h, &mut cls) };
    String::from_utf16_lossy(&cls[..n.max(0) as usize]) == "Button" && unsafe { GetAncestor(h, GA_PARENT) == GetDesktopWindow() }
}

// ---------------- панель задач Windows ----------------
//
// Как прячем. Панель задач в режиме автоскрытия (не держит место внизу экрана), а окнам панели
// (Shell_TrayWnd, Shell_SecondaryTrayWnd, старая кнопка «Пуск») ставим пустой регион окна.
// Видимость окон (ShowWindow) больше не трогаем: Проводник сам показывает и выдвигает панель
// (клавиша Win, мигающие кнопки, курсор у края), но с пустым регионом она не рисуется и не ловит мышь.
// Раньше окна прятали SW_HIDE, Проводник показывал их снова, хук прятал опять: панель мигала.
// Всё это делает отдельный поток: SetWindowRgn и SHAppBarMessage синхронно ждут поток Проводника,
// зависший Проводник не должен держать док.
// Возврат: при выходе (shutdown -> tb_stop) и при падении: процесс-сторож (--taskbar-guard <pid>)
// ждёт завершения AquaShell и, если файл-метка taskbar.txt остался, возвращает панель сам.
// Метка остаётся и после выключения питания: следующий запуск берёт из неё прежнее состояние автоскрытия.

const TBM_SET: u32 = 0x8000 + 40;
const TBM_RESCAN: u32 = 0x8000 + 41;
const TBM_QUIT: u32 = 0x8000 + 42;
/// проверка, не снял ли Проводник регион (пересоздал окно без события, сменил DPI)
const TB_CHECK_MS: u32 = 2000;

/// прятать ли панель задач (читает хук событий в потоке панели)
static TB_HIDE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// регион пришлось ставить заново из хука (счётчик для лога без спама)
static TB_REAPPLIED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static TB_GUARD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

struct TbCtl {
    tid: u32,
    done: std::sync::mpsc::Receiver<()>,
}

thread_local! {
    static TB_CTL: RefCell<Option<TbCtl>> = const { RefCell::new(None) };
}

fn tb_marker_path() -> String {
    let dir = std::env::var("LOCALAPPDATA").map(|d| format!("{d}\\AquaShell")).unwrap_or_else(|_| ".".into());
    let _ = std::fs::create_dir_all(&dir);
    format!("{dir}\\taskbar.txt")
}

/// Метка «панель задач спрятана процессом pid, прежнее состояние автоскрытия prev».
fn tb_marker_text(pid: u32, prev: u32) -> String {
    format!("# AquaShell прячет панель задач; если процесса нет, панель вернёт сторож или следующий запуск\npid={pid}\nprev={prev}\n")
}

fn tb_marker_parse(text: &str) -> Option<(u32, u32)> {
    let get = |k: &str| text.lines().find_map(|l| l.trim().strip_prefix(k).and_then(|v| v.strip_prefix('=')).and_then(|v| v.trim().parse::<u32>().ok()));
    Some((get("pid")?, get("prev")?))
}

fn tb_read_marker() -> Option<(u32, u32)> {
    tb_marker_parse(&std::fs::read_to_string(tb_marker_path()).ok()?)
}

fn tb_class(h: HWND) -> String {
    let mut cls = [0u16; 64];
    let n = unsafe { GetClassNameW(h, &mut cls) };
    String::from_utf16_lossy(&cls[..n.max(0) as usize])
}

fn tb_main_tray(all: &[HWND]) -> HWND {
    all.iter().copied().find(|h| tb_class(*h) == "Shell_TrayWnd").unwrap_or_default()
}

fn tb_get_state(main: HWND) -> u32 {
    let mut abd = APPBARDATA { cbSize: std::mem::size_of::<APPBARDATA>() as u32, hWnd: main, ..Default::default() };
    unsafe { SHAppBarMessage(ABM_GETSTATE, &mut abd) as u32 }
}

fn tb_set_state(main: HWND, state: u32) {
    let mut abd = APPBARDATA { cbSize: std::mem::size_of::<APPBARDATA>() as u32, hWnd: main, lParam: LPARAM(state as isize), ..Default::default() };
    unsafe {
        SHAppBarMessage(ABM_SETSTATE, &mut abd);
    }
}

/// У окна пустой регион (его ставили мы).
fn tb_region_empty(h: HWND) -> bool {
    let mut r = RECT::default();
    unsafe { GetWindowRgnBox(h, &mut r) == NULLREGION }
}

/// Пустой регион окну панели: не рисуется и пропускает мышь. true: ставили сейчас.
fn tb_cloak(h: HWND) -> bool {
    if tb_region_empty(h) {
        return false;
    }
    unsafe {
        let rgn = CreateRectRgn(0, 0, 0, 0);
        if rgn.is_invalid() {
            return false;
        }
        // при успехе регион принадлежит окну
        if SetWindowRgn(h, Some(rgn), true) == 0 {
            let _ = DeleteObject(rgn.into());
            return false;
        }
        // прошлые версии AquaShell прятали панель SW_HIDE: вернуть видимость, раз она уже невидима регионом
        if is_tray_class(h) && !IsWindowVisible(h).as_bool() {
            let _ = ShowWindowAsync(h, SW_SHOWNA);
        }
    }
    true
}

/// Вернуть панель задач: снять наш пустой регион, показать окна, прежнее автоскрытие.
/// Зовут поток панели при выходе и сторож после падения.
fn tb_restore(prev: u32) {
    let all = trays();
    for h in all.iter().copied() {
        unsafe {
            if tb_region_empty(h) {
                let _ = SetWindowRgn(h, None, true);
            }
            if is_tray_class(h) && !IsWindowVisible(h).as_bool() {
                let _ = ShowWindowAsync(h, SW_SHOWNA);
            }
        }
    }
    let main = tb_main_tray(&all);
    if !main.0.is_null() && tb_get_state(main) != prev {
        tb_set_state(main, prev);
    }
}

unsafe extern "system" fn tb_event(_hook: HWINEVENTHOOK, _event: u32, h: HWND, id_object: i32, id_child: i32, _thread: u32, _time: u32) {
    if id_object != OBJID_WINDOW.0 || id_child != CHILDID_SELF as i32 || h.0.is_null() || !TB_HIDE.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    // Проводник создал или показал окно панели (перезапуск, смена экрана): регион сразу, до первого кадра
    if is_tray(h) && tb_cloak(h) {
        TB_REAPPLIED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Сторож падения: тот же exe с ключом --taskbar-guard, ждёт конца этого процесса (один на запуск).
fn tb_spawn_guard() {
    if TB_GUARD.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    let pid = unsafe { windows::Win32::System::Threading::GetCurrentProcessId() };
    if let Err(e) = std::env::current_exe().and_then(|exe| std::process::Command::new(exe).arg("--taskbar-guard").arg(pid.to_string()).spawn()) {
        TB_GUARD.store(false, std::sync::atomic::Ordering::Release);
        crate::log(&format!("панель задач: сторож не запустился: {e}"));
    }
}

/// Точка входа сторожа (main.rs, ключ --taskbar-guard <pid>): ждать конца AquaShell, вернуть панель, если он не успел.
pub fn taskbar_guard(pid: u32) {
    use windows::Win32::System::Threading::{OpenProcess, WaitForSingleObject, INFINITE, PROCESS_SYNCHRONIZE};
    unsafe {
        if let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            let _ = WaitForSingleObject(h, INFINITE);
            let _ = CloseHandle(h);
        }
    }
    if let Some((owner, prev)) = tb_read_marker() {
        if owner == pid {
            tb_restore(prev);
            let _ = std::fs::remove_file(tb_marker_path());
            crate::log("сторож: AquaShell завершился, не вернув панель задач; вернул её");
        }
    }
}

/// Состояние потока панели задач.
struct Tb {
    me: u32,
    hide: bool,
    /// автоскрытие до нас (вернём при выходе)
    prev: Option<u32>,
    hook: HWINEVENTHOOK,
    timer: usize,
    logged_reapply: Option<Instant>,
}

impl Tb {
    fn hook_on(&mut self) {
        self.hook_off();
        let Some(tray) = trays().into_iter().find(|h| is_tray_class(*h)) else { return };
        let pid = pid_of_win(tray);
        if pid == 0 {
            return;
        }
        // только процесс Проводника; создание и показ окон (EVENT_OBJECT_DESTROY между ними отсеет is_tray)
        self.hook = unsafe { SetWinEventHook(EVENT_OBJECT_CREATE, EVENT_OBJECT_SHOW, None, Some(tb_event), pid, 0, WINEVENT_OUTOFCONTEXT) };
    }

    fn hook_off(&mut self) {
        if !self.hook.0.is_null() {
            unsafe {
                let _ = UnhookWinEvent(self.hook);
            }
            self.hook = HWINEVENTHOOK::default();
        }
    }

    fn cloak_all(&mut self) -> usize {
        trays().into_iter().filter(|h| tb_cloak(*h)).count()
    }

    fn set(&mut self, hide: bool) {
        if hide && !self.hide {
            let all = trays();
            let main = tb_main_tray(&all);
            let cur = if main.0.is_null() { 0 } else { tb_get_state(main) };
            let prev = *self.prev.get_or_insert(cur);
            let _ = std::fs::write(tb_marker_path(), tb_marker_text(self.me, prev));
            tb_spawn_guard();
            if !main.0.is_null() && cur & ABS_AUTOHIDE == 0 {
                tb_set_state(main, cur | ABS_AUTOHIDE);
            }
            TB_HIDE.store(true, std::sync::atomic::Ordering::Relaxed);
            self.hide = true;
            self.hook_on();
            self.timer = unsafe { SetTimer(None, 0, TB_CHECK_MS, None) };
            let n = self.cloak_all();
            crate::log(&format!("панель задач: спрятана (автоскрытие и пустой регион, окон {n}, прежнее состояние {prev})"));
        } else if !hide {
            if self.hide {
                TB_HIDE.store(false, std::sync::atomic::Ordering::Relaxed);
                self.hide = false;
                self.hook_off();
                if self.timer != 0 {
                    unsafe {
                        let _ = KillTimer(None, self.timer);
                    }
                    self.timer = 0;
                }
            }
            if let Some(prev) = self.prev.take() {
                tb_restore(prev);
                let _ = std::fs::remove_file(tb_marker_path());
                crate::log("панель задач: возвращена");
            }
        }
    }

    /// Проводник перезапущен: новый процесс, новые окна.
    fn rescan(&mut self) {
        if !self.hide {
            return;
        }
        self.hook_on();
        let all = trays();
        let main = tb_main_tray(&all);
        if !main.0.is_null() {
            let cur = tb_get_state(main);
            if cur & ABS_AUTOHIDE == 0 {
                tb_set_state(main, cur | ABS_AUTOHIDE);
            }
        }
        let n = self.cloak_all();
        crate::log(&format!("панель задач: Проводник перезапущен, спрятал заново (окон {n})"));
    }

    /// Раз в 2 с: регион на месте? Ставим заново молча, в лог не чаще раза в минуту.
    fn check(&mut self) {
        if !self.hide {
            return;
        }
        let n = self.cloak_all() as u32 + TB_REAPPLIED.swap(0, std::sync::atomic::Ordering::Relaxed);
        if n > 0 && self.logged_reapply.map(|t| t.elapsed() > Duration::from_secs(60)).unwrap_or(true) {
            self.logged_reapply = Some(Instant::now());
            crate::log(&format!("панель задач: Проводник снял регион, поставил снова (окон {n})"));
        }
    }
}

fn tb_loop(hide0: bool) {
    let me = unsafe { windows::Win32::System::Threading::GetCurrentProcessId() };
    let mut tb = Tb { me, hide: false, prev: None, hook: HWINEVENTHOOK::default(), timer: 0, logged_reapply: None };
    // метка от прошлого запуска: он упал или выключили питание, панель могла остаться спрятанной
    if let Some((owner, prev)) = tb_read_marker() {
        if owner != me {
            crate::log(&format!("панель задач: прошлый запуск не вернул панель (метка процесса {owner}), прежнее состояние {prev}"));
            tb.prev = Some(prev);
            if !hide0 {
                tb.set(false);
            }
        }
    }
    if hide0 {
        tb.set(true);
    }
    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            match msg.message {
                TBM_SET => tb.set(msg.wParam.0 != 0),
                TBM_RESCAN => tb.rescan(),
                TBM_QUIT => {
                    tb.set(false);
                    break;
                }
                WM_TIMER if msg.hwnd.0.is_null() => tb.check(),
                _ => {
                    DispatchMessageW(&msg);
                }
            }
        }
    }
    tb.hook_off();
}

/// Запустить поток панели задач (из start). hide: сразу прятать.
fn tb_start(hide: bool) {
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<u32>();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let spawned = std::thread::Builder::new().name("taskbar".into()).spawn(move || {
        unsafe {
            // очередь сообщений потока нужна до первого PostThreadMessage
            let mut m = MSG::default();
            let _ = PeekMessageW(&mut m, None, WM_USER, WM_USER, PM_NOREMOVE);
            let _ = ready_tx.send(windows::Win32::System::Threading::GetCurrentThreadId());
        }
        if std::panic::catch_unwind(|| tb_loop(hide)).is_err() {
            crate::log("панель задач: паника в потоке, панель вернёт сторож после выхода");
        }
        let _ = done_tx.send(());
    });
    if let Err(e) = spawned {
        crate::log(&format!("панель задач: поток не запустился: {e}"));
        return;
    }
    match ready_rx.recv_timeout(Duration::from_secs(2)) {
        Ok(tid) => TB_CTL.with(|c| *c.borrow_mut() = Some(TbCtl { tid, done: done_rx })),
        Err(_) => crate::log("панель задач: поток не ответил"),
    }
}

fn tb_post(msg: u32, wp: usize) {
    TB_CTL.with(|c| {
        if let Some(t) = c.borrow().as_ref() {
            unsafe {
                let _ = PostThreadMessageW(t.tid, msg, WPARAM(wp), LPARAM(0));
            }
        }
    });
}

/// Прятать или вернуть панель задач (настройка, меню дока).
fn tb_set(hide: bool) {
    tb_post(TBM_SET, hide as usize);
}

/// Проводник перезапущен (TaskbarCreated).
fn tb_rescan() {
    tb_post(TBM_RESCAN, 0);
}

/// Выход: вернуть панель и дождаться (не дольше 2 с; зависший Проводник вернёт сторож по метке).
fn tb_stop() {
    let Some(t) = TB_CTL.with(|c| c.borrow_mut().take()) else { return };
    unsafe {
        let _ = PostThreadMessageW(t.tid, TBM_QUIT, WPARAM(0), LPARAM(0));
    }
    if t.done.recv_timeout(Duration::from_secs(2)).is_err() {
        crate::log("панель задач: поток не успел вернуть панель за 2 с, вернёт сторож");
    }
}

/// Число объектов и размер корзины на всех дисках.
fn trash_info() -> (i64, i64) {
    let mut info = SHQUERYRBINFO { cbSize: std::mem::size_of::<SHQUERYRBINFO>() as u32, ..Default::default() };
    if unsafe { SHQueryRecycleBinW(PCWSTR::null(), &mut info) }.is_ok() { (info.i64NumItems, info.i64Size) } else { (0, 0) }
}

fn human_size(bytes: i64) -> String {
    let b = bytes.max(0) as f64;
    if b >= 1024.0 * 1024.0 * 1024.0 {
        format!("{:.1} ГБ", b / 1024.0 / 1024.0 / 1024.0)
    } else if b >= 1024.0 * 1024.0 {
        format!("{:.0} МБ", b / 1024.0 / 1024.0)
    } else if b >= 1024.0 {
        format!("{:.0} КБ", b / 1024.0)
    } else {
        format!("{} Б", b as i64)
    }
}

/// «1 объект», «3 объекта», «12 объектов»
fn objects_text(n: i64) -> String {
    let (d10, d100) = (n % 10, n % 100);
    let word = if d10 == 1 && d100 != 11 { "объект" } else if (2..=4).contains(&d10) && !(12..=14).contains(&d100) { "объекта" } else { "объектов" };
    format!("{n} {word}")
}

/// Очистка корзины как в macOS: свой вопрос с картинкой корзины, без серого окна Windows.
/// Звук очистки играет система. После очистки значок корзины обновляется.
fn empty_trash(notify: isize) {
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
    }
    let (n, size) = trash_info();
    if n <= 0 {
        return;
    }
    let icon = Some(format!(r"{MDF}\icons\mac-icon\app\Trash_Full.png")).filter(|p| std::path::Path::new(p).exists());
    let text = format!("В корзине {}, всего {}. Это действие нельзя отменить.", objects_text(n), human_size(size));
    if !crate::notify::ask_dialog("Очистить корзину?", &text, "Отменить", "Очистить", icon, true) {
        return;
    }
    let r = unsafe { SHEmptyRecycleBinW(None, PCWSTR::null(), SHERB_NOCONFIRMATION | SHERB_NOPROGRESSUI) };
    if let Err(e) = r {
        crate::log(&format!("док: корзина не очистилась: {e}"));
    }
    if notify != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(notify as *mut _)), WM_APP_TRASHED, WPARAM(0), LPARAM(0));
        }
    }
}

fn trash_full() -> bool {
    let mut info = SHQUERYRBINFO { cbSize: std::mem::size_of::<SHQUERYRBINFO>() as u32, ..Default::default() };
    unsafe { SHQueryRecycleBinW(PCWSTR::null(), &mut info).is_ok() && info.i64NumItems > 0 }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // Windows accent changed: refresh dock palette via main-cycle cache invalidation.
    // System shortcuts/registry are reapplied only at an explicit settings action.
    if msg == WM_DWMCOLORIZATIONCOLORCHANGED { crate::settings_changed(); }

    // состояние занято (повторный вход): важные события не теряем, а откладываем
    let busy = DOCKS.with(|d| d.try_borrow_mut().is_err());
    if busy {
        match msg {
            WM_APP_WINDOWS => LOST_WINDOWS.with(|c| c.set(true)),
            WM_APP_DESKTOP_SWITCH => LOST_DESKTOP_SWITCH.with(|c| c.set(true)),
            WM_APP_BACKDROP => LOST_BACKDROP.with(|c| c.set(true)),
            WM_APPBAR => LOST_WINDOWS.with(|c| c.set(true)),
            _ => {}
        }
    }
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| with_docks(|d| d.on_message(hwnd, msg, wp, lp)).flatten()));
    // захват мыши и прочее, что шлёт сообщения синхронно: уже без заимствования состояния
    // (только когда доки есть: окна из тестов живут без общего состояния)
    if !busy && DOCKS.with(|d| d.try_borrow().map(|g| g.is_some()).unwrap_or(false)) {
        run_deferred();
    }
    match r {
        Ok(Some(res)) => res,
        Ok(None) => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
        Err(_) => {
            crate::log("док: паника в обработчике окна");
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
    }
}

impl Docks {
    fn start_notifications(&mut self) {
        let hwnd = self.docks[0].hwnd;
        self.sh._watcher = Some(Watcher::start(hwnd));
        // Панель задач обслуживает свой поток.
        tb_start(self.sh.hide_taskbar);
        unsafe {
            let m = RegisterWindowMessageW(w!("SHELLHOOK"));
            if m != 0 && RegisterShellHookWindow(hwnd).as_bool() {
                SHELL_MSG.with(|c| c.set(m));
            } else {
                crate::log("док: RegisterShellHookWindow не удался, прыжков по вниманию не будет");
            }
            // Поток UI уже STA. OLE нужен для приёма файлов из Проводника.
            let ole = OleInitialize(None).is_ok();
            OLE_INIT.with(|c| c.set(ole));
            if !ole {
                crate::log("док: OleInitialize не удался, бросок файлов на док выключен");
            }
        }
    }

    fn update_icon_resolution(&mut self) {
        let max_s = self.docks.iter().map(|d| d.s).fold(1.0f32, f32::max);
        let px = if self.sh.mag * max_s > 128.0 { 256 } else { 128 };
        if px != self.sh.icon_px {
            self.sh.icon_px = px;
            self.sh.icons.clear();
            for d in &mut self.docks {
                for item in &mut d.items {
                    item.bmp = None;
                    item.bmp_key = None;
                }
            }
        }
    }

    fn add_primary(&mut self) -> Result<bool> {
        let mons = monitors();
        let Some(&(hmon, mon, _)) = mons.iter().find(|m| m.2) else { return Ok(false) };
        if self.docks.iter().any(|d| d.hmon == hmon) {
            return Ok(true);
        }
        let hinst = unsafe { GetModuleHandleW(None)? }.into();
        let d = Dock::new(hinst, hmon, mon, 1, &self.sh)?;
        self.sh.monitors = mons.iter().map(|m| m.0).collect();
        self.docks.push(d);
        if self.docks.len() == 1 {
            self.start_notifications();
        }
        self.update_icon_resolution();
        self.refresh();
        if let Some(d) = self.docks.last_mut() {
            d.show(&self.sh);
        }
        crate::log("док: MyDockFinder закрылся, док на основном экране создан");
        Ok(true)
    }

    /// Пересобрать списки программ во всех доках (закреплённые, окна, корзина).
    fn refresh(&mut self) {
        self.refresh_with_launch(true);
    }

    fn refresh_with_launch(&mut self, animate_new: bool) {
        REFRESHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.sh.wins = winlist::list_current_desktop();
        crate::preview::refresh_titles(&self.sh.wins);
        self.sh.icons.retain(|ik, _| {
            !matches!(ik.source, IconSource::Window(hwnd) if !self.sh.wins.iter().any(|w| w.hwnd == hwnd))
        });
        self.sh.fg = winlist::foreground();
        // Закреплённые, затем запущенные. Разделители среди запущенных расставим после сортировки.
        let mut order: Vec<(String, String, bool, Option<isize>)> = Vec::new();
        let mut running_separators = Vec::new();
        let pinned_end = pinned_paths_end(&self.sh.pins);
        for (i, p) in self.sh.pins.iter().enumerate() {
            if p.path == SEP_PATH {
                let entry = (format!("sep:{}", p.id), SEP_PATH.to_string(), true, None);
                if let Some(after) = p.running_position(i >= pinned_end) {
                    running_separators.push((after, entry));
                } else {
                    order.push(entry);
                }
                continue;
            }
            let k = pin_key(&p.path);
            if !order.iter().any(|o| o.0 == k) {
                order.push((k, p.path.clone(), true, None));
            }
        }
        let pinned_len = order.len();
        let show_running = self.sh.show_running;
        // запущенные: в порядке первого появления (не скачут при смене фокуса), новые в конец
        let mut wins_sorted: Vec<&AppWindow> = self.sh.wins.iter().collect();
        let rank = |k: &str| self.sh.run_order.iter().position(|x| x == k).unwrap_or(usize::MAX);
        wins_sorted.sort_by_key(|w| rank(&win_key(w)));
        for w in wins_sorted {
            if !show_running || order.iter().any(|o| win_matches(&o.0, w)) {
                continue;
            }
            let k = win_key(w);
            if k.is_empty() {
                continue;
            }
            let path = match (&w.aumid, k.starts_with("aumid:")) {
                (Some(a), true) => format!("shell:AppsFolder\\{a}"),
                _ => w.exe.clone(),
            };
            order.push((k, path, false, Some(w.hwnd)));
        }
        if show_running {
            self.sh.run_order = order.iter().filter(|o| !o.2).map(|o| o.0.clone()).collect();
        }
        let running_len = order.len() - pinned_len;
        running_separators.sort_by_key(|(after, _)| *after);
        for (i, (after, entry)) in running_separators.into_iter().enumerate() {
            order.insert(pinned_len + after.min(running_len) + i, entry);
        }
        let Docks { sh, docks } = self;
        for d in docks.iter_mut() {
            d.sync_items_with_launch(sh, &order, animate_new);
        }
    }

    fn dock_index(&self, hwnd: HWND) -> Option<usize> {
        self.docks.iter().position(|d| d.hwnd == hwnd)
    }

    fn refresh_windows(&mut self) {
        self.refresh();
        let Docks { sh, docks } = self;
        for d in docks {
            d.check_window_policy(sh);
        }
    }

    fn on_desktop_switch(&mut self) {
        crate::preview::hide();
        for d in &mut self.docks {
            d.preview_key = None;
            d.hover_pos = None;
            d.menu_wins.clear();
            unsafe {
                let _ = KillTimer(Some(d.hwnd), T_PREVIEW);
                let _ = KillTimer(Some(d.hwnd), T_REFRESH);
            }
        }
        // The windows of the newly selected desktop are not new launches.
        self.refresh_with_launch(false);
        let Docks { sh, docks } = self;
        for d in docks { d.check_window_policy(sh); }
    }

    fn on_message(&mut self, hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        let i = self.dock_index(hwnd)?;
        match msg {
            WM_APP_WINDOWS => {
                // события идут пачками: собираем 100 мс и обновляем один раз
                unsafe {
                    SetTimer(Some(self.docks[0].hwnd), T_REFRESH, 100, None);
                }
                Some(LRESULT(0))
            }
            WM_APP_DESKTOP_SWITCH => {
                self.on_desktop_switch();
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == T_REFRESH => {
                unsafe {
                    let _ = KillTimer(Some(hwnd), T_REFRESH);
                }
                self.refresh_windows();
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == T_DESKTOP_ACTIVATE => {
                self.docks[i].check_desktop_activation();
                Some(LRESULT(0))
            }
            WM_APP_MENU => {
                let id = wp.0 as u32;
                if id != 0 {
                    self.menu_command(i, id);
                } else {
                    self.docks[i].menu_closed = Some(Instant::now());
                    let Docks { sh, docks } = self;
                    docks[i].evaluate_hide(sh);
                }
                let Docks { sh, docks } = self;
                docks[i].sample_hover(sh);
                Some(LRESULT(0))
            }
            m if m != 0 && m == SHELL_MSG.with(|c| c.get()) => {
                // HSHELL_FLASH (HSHELL_REDRAW со старшим битом): окно мигает кнопкой, просит внимания
                if wp.0 & 0x7fff == HSHELL_REDRAW_ && wp.0 & HSHELL_HIGHBIT_ != 0 {
                    self.attention(lp.0);
                }
                Some(LRESULT(0))
            }
            m if m != 0 && m == TASKBAR_CREATED.with(|c| c.get()) => {
                // Проводник перезапустился: AppBar и скрытие панели задач заново
                crate::log("док: Проводник перезапущен, восстанавливаю");
                tb_rescan();
                let d = &mut self.docks[i];
                d.remove_appbar();
                d.appbar = false;
                d.last_appbar = None;
                d.reserve_watch = ReserveWatch::default();
                if self.sh.reserve && self.sh.hide_mode == HideMode::Always {
                    d.add_appbar(&self.sh);
                }
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == T_HOUSE && i != 0 => Some(LRESULT(0)),
            WM_TIMER if wp.0 == T_HOUSE => {
                self.sh.house = self.sh.house.wrapping_add(1);
                // раз в 10 с: сколько кадров и обновлений было (поиск лишней нагрузки в покое)
                if i == 0 && HOUSE_TICKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 10 == 9 {
                    use std::sync::atomic::Ordering::Relaxed;
                    let frames = FRAMES.swap(0, Relaxed);
                    let refreshes = REFRESHES.swap(0, Relaxed);
                    let w: Vec<u32> = WHY.iter().map(|a| a.swap(0, Relaxed)).collect();
                    // пишем только аномалию: в покое около 40 кадров за 10 с
                    if frames > 600 {
                        crate::log(&format!("док за 10 с: кадров {frames}, обновлений {refreshes}, причины need/bd/mag/liq/tip/bounce/appear: {w:?}"));
                    }
                }
                // опрос корзины трогает все диски: не чаще раза в 5 с
                self.check_trash(false);
                for d in self.docks.iter_mut() {
                    d.check_window_policy(&self.sh);
                    d.verify_bottom_reserve(&self.sh);
                    d.reveal_at_edge();
                }
                Some(LRESULT(0))
            }
            WM_APP_TRASHED => {
                self.check_trash(true);
                Some(LRESULT(0))
            }
            _ => {
                let Docks { sh, docks } = self;
                let r = docks[i].on_message(sh, msg, wp, lp);
                // бросок значка поменял порядок: обновить все доки, потом посадить значок на место
                if let Some((seq, key)) = self.docks[i].commit.take() {
                    self.commit_order(&seq);
                    self.after_commit(i, &key);
                }
                r
            }
        }
    }

    /// Окно просит внимания: значок его программы прыгает три раза, затухая. Повтор только после того,
    /// как в программу заглянули (иначе Telegram с каждым сообщением дёргал бы док без конца).
    fn attention(&mut self, hwnd: isize) {
        if hwnd == 0 || !self.sh.bounce {
            return;
        }
        let root = unsafe { GetAncestor(HWND(hwnd as *mut _), GA_ROOTOWNER).0 as isize };
        let fg = winlist::foreground();
        if root == fg || hwnd == fg {
            return;
        }
        for d in self.docks.iter_mut() {
            if let Some(t) = d.items.iter_mut().find(|t| t.kind == Kind::App && !t.removing && (t.here.iter().any(|h| *h == root || *h == hwnd) || t.other.iter().any(|o| o.0 == root || o.0 == hwnd))) {
                if t.attn.is_none() && !t.active {
                    let now = Instant::now();
                    // A repeating shell flash represents one attention request
                    // even if the corresponding toast already started a bounce.
                    t.attn = Some(now);
                    if t.request_attention(now, 3, 0.80) {
                        d.need_frame = true;
                    }
                }
            }
        }
    }

    /// Корзина пустая или полная (опрос трогает все диски: не чаще раза в 5 с, если не force).
    fn check_trash(&mut self, force: bool) {
        let full = if force || self.sh.house % 5 == 0 { trash_full() } else { self.sh.trash_full };
        if full != self.sh.trash_full {
            self.sh.trash_full = full;
            let ik = self.sh.icon_key("trash", TRASH, None);
            let icon = self.sh.icon(&ik, TRASH, None);
            for d in self.docks.iter_mut() {
                let bmp = icon.as_ref().and_then(|ic| d.make_bitmap(ic));
                if let Some(t) = d.items.iter_mut().find(|t| t.kind == Kind::Trash) {
                    t.bmp = bmp;
                    t.bmp_key = Some(ik.clone());
                    // корзина наполнилась или опустела: значок коротко подпрыгивает, как в macOS
                    t.start_jump(1, 0.35);
                }
                d.need_frame = true;
            }
        }
    }

    /// Применить новый ряд: закреплённые в dock.txt, порядок запущенных, обновить все доки.
    fn commit_order(&mut self, seq: &[Ent]) {
        self.sh.pins = pins_from(seq);
        let mut run: Vec<String> = seq.iter().filter(|e| !e.pinned).map(|e| e.key.clone()).collect();
        for k in self.sh.run_order.iter() {
            if !run.contains(k) && !seq.iter().any(|e| e.pinned && &e.key == k) {
                run.push(k.clone());
            }
        }
        self.sh.run_order = run;
        save_pins(&self.sh.pins);
        self.refresh();
    }

    /// После броска: значок остался (переставлен или стал запущенным) - летит на место; убран - облачко.
    fn after_commit(&mut self, i: usize, key: &str) {
        let d = &mut self.docks[i];
        if d.items.iter().any(|t| t.key == key && !t.removing) {
            d.poof = None;
            d.start_land(key);
        } else {
            d.land = None;
            // значка с этим ключом больше нет: открытое под него место закрываем, иначе в ряду останется дыра
            for t in d.items.iter_mut() {
                t.pre.set(0.0);
            }
        }
        d.need_frame = true;
    }

    // ---------------- файлы из Проводника ----------------

    fn ext_enter(&mut self, i: usize, files: Vec<String>, pt: POINT, allowed: u32) -> u32 {
        let Docks { sh, docks } = self;
        let d = &mut docks[i];
        if files.is_empty() {
            d.ext = None;
            return 0;
        }
        let apps = files.iter().all(|f| is_app_path(f));
        let pinnable = files.iter().all(|f| is_app_path(f) || std::path::Path::new(f).is_dir());
        d.ext = Some(ExtDrag { files, apps, pinnable, target: ExtTarget::None });
        d.gap_w = sh.size * d.s + (sh.spacing * d.s).round();
        // спрятанный док показываем сразу, подсказку и превью убираем
        d.cancel_hide();
        unsafe {
            let _ = KillTimer(Some(d.hwnd), T_PREVIEW);
        }
        d.set_shown(true);
        crate::preview::hide();
        d.preview_key = None;
        d.tip.snap(0.0);
        d.tip_key = None;
        d.mouse = None;
        self.ext_over(i, pt, allowed)
    }

    fn ext_over(&mut self, i: usize, pt: POINT, allowed: u32) -> u32 {
        let Docks { sh, docks } = self;
        let d = &mut docks[i];
        if d.ext.is_none() {
            return 0;
        }
        let mut wr = RECT::default();
        unsafe {
            let _ = GetWindowRect(d.hwnd, &mut wr);
        }
        let (x, y) = ((pt.x - wr.left) as f32, (pt.y - wr.top) as f32);
        // OLE зовёт DragOver и без движения мыши: тогда ничего не пересчитываем и не рисуем
        if d.mouse == Some((x, y)) {
            if let Some(e) = d.ext.as_ref() {
                return drop_effect(&e.target, allowed);
            }
        }
        // увеличение как при наведении мыши
        if d.mag.target < 0.5 {
            d.mag.set(1.0);
            if sh.liquid_on {
                d.liquid.set(1.0);
            }
            if let Some(b) = &d.backdrop {
                b.set_fps(30);
            }
        }
        d.mouse = Some((x, y));
        if d.mag.value <= d.mag.eps {
            d.last_mx = x;
            d.mag_cursor_velocity = 0.0;
        }
        d.last_move = Instant::now();
        let target = d.ext_target(sh, x, y);
        d.apply_ext_target(&target);
        d.need_frame = true;
        let eff = drop_effect(&target, allowed);
        if let Some(e) = d.ext.as_mut() {
            e.target = target;
        }
        eff
    }

    fn ext_leave(&mut self, i: usize) {
        let Docks { sh, docks } = self;
        let d = &mut docks[i];
        d.ext = None;
        d.apply_ext_target(&ExtTarget::None);
        d.end_hover(sh);
    }

    fn ext_drop(&mut self, i: usize, pt: POINT, allowed: u32) -> u32 {
        // место считаем ещё раз по точке броска
        self.ext_over(i, pt, allowed);
        let Some(ext) = self.docks[i].ext.take() else { return 0 };
        let eff = drop_effect(&ext.target, allowed);
        let mut result = eff;
        if eff != 0 {
            match &ext.target {
                ExtTarget::Insert(j) => {
                    let paths: Vec<String> = ext.files.iter().map(|f| pin_path_for(f)).collect();
                    let ents = self.docks[i].ents(&self.sh);
                    let seq = plan_insert(&ents, *j, &paths);
                    // открытое место отдаём первому новому значку: он встаёт в промежуток без скачка
                    let gap: f32 = self.docks[i].items.iter().map(|t| t.pre.value.max(0.0)).sum::<f32>().min(1.0);
                    let had: Vec<String> = self.docks[i].items.iter().filter(|t| !t.removing).map(|t| t.key.clone()).collect();
                    self.commit_order(&seq);
                    let d = &mut self.docks[i];
                    for t in d.items.iter_mut() {
                        t.pre.snap(0.0);
                    }
                    let mut first = true;
                    for t in d.items.iter_mut().filter(|t| !t.removing && !had.contains(&t.key)) {
                        t.appear.snap(1.0);
                        t.hole.snap(if first { gap } else { 0.0 });
                        t.hole.set(1.0);
                        first = false;
                    }
                    crate::log(&format!("док: закреплено из Проводника: {}", paths.len()));
                }
                ExtTarget::Open(key) => {
                    if let Some(t) = self.docks[i].items.iter_mut().find(|t| &t.key == key) {
                        open_with(t.path.clone(), ext.files.clone());
                        if t.here.is_empty() && t.other.is_empty() && self.sh.bounce {
                            t.start_launch(Instant::now());
                        }
                    }
                }
                ExtTarget::Trash => {
                    recycle(ext.files.clone(), self.docks[i].hwnd.0 as isize);
                    // перемещение сделали мы сами: источник не должен ничего удалять у себя (как при «оптимизированном
                    // перемещении»), поэтому в ответ на Drop отдаём DROPEFFECT_NONE
                    result = DROPEFFECT_NONE.0;
                }
                ExtTarget::None => {}
            }
        }
        let Docks { sh, docks } = self;
        let d = &mut docks[i];
        d.apply_ext_target(&ExtTarget::None);
        d.end_hover(sh);
        result
    }

    fn menu_command(&mut self, i: usize, id: u32) {
        let key = self.docks[i].menu_key.take();
        let item = key.as_ref().and_then(|k| self.docks[i].items.iter().find(|t| &t.key == k));
        match id {
            crate::jumplist::MI_FIRST..=crate::jumplist::MI_LAST => {
                crate::jumplist::command(id);
            }
            crate::appactions::DOCK_FIRST..=crate::appactions::DOCK_LAST => {
                // окно этого монитора первым (here), потом с других экранов
                let path = item.map(|t| t.path.clone());
                let wins = std::mem::take(&mut self.docks[i].menu_wins);
                if let (Some(p), Some(&h)) = (path, wins.first()) {
                    if unsafe { IsWindow(Some(HWND(h as *mut _))).as_bool() } {
                        crate::appactions::dock_command(id, &p, h);
                    }
                }
            }
            MI_WIN..=1099 => {
                let wins = std::mem::take(&mut self.docks[i].menu_wins);
                if let Some(h) = wins.get((id - MI_WIN) as usize) {
                    if unsafe { IsWindow(Some(HWND(*h as *mut _))).as_bool() } {
                        defer(Deferred::Activate(*h));
                    }
                }
            }
            MI_NEW => {
                if let Some(t) = item {
                    winlist::launch(&t.path, "");
                }
            }
            MI_PIN => {
                if let Some(t) = item {
                    let p = t.path.clone();
                    let at = pinned_paths_end(&self.sh.pins);
                    self.sh.pins.insert(at, Pin::new(&p));
                    save_pins(&self.sh.pins);
                    self.refresh();
                }
            }
            MI_UNPIN => {
                if let Some(k) = key {
                    self.sh.pins.retain(|p| pin_key(&p.path) != k);
                    save_pins(&self.sh.pins);
                    self.refresh();
                }
            }
            MI_CLOSE_ALL | MI_UNPIN_CLOSE_ALL => {
                if let Some(t) = item {
                    for h in t.here.iter().copied().chain(t.other.iter().map(|o| o.0)) {
                        winlist::close_from_dock(h, id == MI_UNPIN_CLOSE_ALL);
                    }
                }
            }
            MI_TRASH_OPEN => winlist::launch("shell:RecycleBinFolder", ""),
            MI_TRASH_EMPTY => {
                // в отдельном потоке: окно подтверждения и обход дисков не должны держать док
                let notify = self.docks.first().map(|d| d.hwnd.0 as isize).unwrap_or(0);
                let _ = std::thread::Builder::new().name("trash".into()).spawn(move || empty_trash(notify));
            }
            MI_MAG => {
                self.sh.mag_on = !self.sh.mag_on;
                crate::set_setting("dock_mag_on", if self.sh.mag_on { "1" } else { "0" });
            }
            MI_AUTOHIDE => {
                let v = if self.sh.hide_mode == HideMode::Always { "auto" } else { "always" };
                crate::set_setting("dock_hide_mode", v);
                crate::settings_changed();
            }
            MI_ADD_SEP => {
                let last = self.sh.pins.iter().rfind(|p| p.after_running.is_none());
                if last.is_some_and(|p| p.path != SEP_PATH) {
                    self.sh.pins.push(Pin::new(SEP_PATH));
                    save_pins(&self.sh.pins);
                    self.refresh();
                }
            }
            MI_ADD_SEP_AFTER => {
                if let Some(k) = &key {
                    if let Some(pi) = self.sh.pins.iter().position(|p| p.path != SEP_PATH && &pin_key(&p.path) == k) {
                        let next = self.sh.pins[pi + 1..].iter().find(|p| p.after_running.is_none());
                        if next.is_none_or(|p| p.path != SEP_PATH) {
                            self.sh.pins.insert(pi + 1, Pin::new(SEP_PATH));
                            save_pins(&self.sh.pins);
                            self.refresh();
                        }
                    }
                }
            }
            MI_DEL_SEP => {
                if let Some(id) = key.as_deref().and_then(|k| k.strip_prefix("sep:")).and_then(|n| n.parse::<u32>().ok()) {
                    if let Some(pi) = self.sh.pins.iter().position(|p| p.path == SEP_PATH && p.id == id) {
                        self.sh.pins.remove(pi);
                        save_pins(&self.sh.pins);
                        self.refresh();
                    }
                }
            }
            MI_REVEAL => {
                if let Some(t) = item {
                    let p = t.path.clone();
                    if std::path::Path::new(&p).exists() {
                        winlist::launch("C:\\Windows\\explorer.exe", &format!("/select,\"{p}\""));
                    }
                }
            }
            MI_ICON => {
                if let Some(t) = item {
                    // окно встаёт над значком: середина слота по x, верх значка по y (экранные px)
                    let d = &self.docks[i];
                    let mut wr = RECT::default();
                    unsafe {
                        let _ = GetWindowRect(d.hwnd, &mut wr);
                    }
                    let (ax, ay) = d
                        .slots
                        .iter()
                        .find(|s| s.key == t.key)
                        .map(|s| (wr.left + ((s.l + s.r) / 2.0).round() as i32, wr.top + s.top.round() as i32))
                        .unwrap_or((i32::MIN, i32::MIN));
                    crate::iconpick::open(&t.key, &t.path, &t.name, ax, ay);
                }
            }
            MI_EXIT => crate::request_exit(),
            MI_CHECK_UPDATES => crate::updater::check_now(true),
            MI_LOCK => {
                let v = !self.sh.lock_icons;
                self.sh.lock_icons = v;
                crate::set_setting("dock_lock_icons", if v { "1" } else { "0" });
                crate::settings_changed();
            }
            MI_VISIBLE => {
                let v = !self.sh.visible_mode;
                crate::set_setting("dock_visible", if v { "1" } else { "0" });
                restart();
            }
            MI_SETTINGS => {
                let hinst = unsafe { GetModuleHandleW(None).map(|h| HINSTANCE(h.0)).unwrap_or_default() };
                crate::settings::open(hinst, 1);
            }
            MI_TASKBAR => {
                let v = !self.sh.hide_taskbar;
                crate::set_setting("dock_hide_taskbar", if v { "1" } else { "0" });
                self.sh.hide_taskbar = v;
                tb_set(v);
            }
            MI_RESERVE => {
                let v = !self.sh.reserve;
                crate::set_setting("dock_reserve", if v { "1" } else { "0" });
                crate::settings_changed();
            }
            x if (MI_SIZE..MI_SIZE + SIZES.len() as u32).contains(&x) => {
                let v = SIZES[(x - MI_SIZE) as usize].0;
                crate::set_setting("dock_size", &v.to_string());
                crate::set_setting("dock_mag", &(v * 1.75).round().to_string());
                crate::settings_changed();
            }
            _ => {}
        }
        for d in self.docks.iter_mut() {
            d.need_frame = true;
        }
    }
}

fn restart() {
    crate::request_restart();
}

impl Dock {
    fn new(hinst: HINSTANCE, hmon: isize, mon: RECT, screen: usize, sh: &Shared) -> Result<Dock> {
        let mut dx = 96u32;
        let mut dy = 96u32;
        unsafe {
            let _ = GetDpiForMonitor(HMONITOR(hmon as *mut _), MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        }
        let s = dx as f32 / 96.0;
        let mw = (mon.right - mon.left) as u32;
        // высота окна: увеличенные значки, подсказка над ними, запас на подпрыгивание
        // по максимуму: размер, увеличение и отступ меняются на лету (лишнее срезает регион окна)
        let h = ((WIN_MAG_MAX + 16.0 + MAX_MARGIN + 74.0 + 26.0) * s).ceil() as u32;
        let x = mon.left;
        let y = mon.bottom - h as i32;
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
                w!("AquaShellDock"),
                w!("AquaShell Dock"),
                WS_POPUP,
                x,
                y,
                mw as i32,
                h as i32,
                None,
                None,
                Some(hinst),
                None,
            )?
        };
        let resources = (|| {
            let g = Gfx::new(hwnd, mw, h)?;
            let dw = &g.dwrite;
            let fonts = Fonts {
                tip: text_format(dw, w!("Segoe UI Variable Text"), DWRITE_FONT_WEIGHT_NORMAL, 13.0 * s)?,
                badge: text_format(dw, w!("Segoe UI Variable Display"), DWRITE_FONT_WEIGHT_BOLD, 11.5 * s)?,
            };
            let brush = unsafe { g.d2d.CreateSolidColorBrush(&color(1.0, 1.0, 1.0, 1.0), None)? };
            Ok((g, fonts, brush))
        })();
        let (g, fonts, brush) = match resources {
            Ok(resources) => resources,
            Err(e) => {
                let _ = unsafe { DestroyWindow(hwnd) };
                return Err(e);
            }
        };
        let glass = match DockGlass::new(&g) {
            Ok(gl) => Some(gl),
            Err(e) => {
                crate::log(&format!("док: стекло недоступно, рисую простую панель: {e}"));
                None
            }
        };
        let win_rc = RECT { left: x, top: y, right: x + mw as i32, bottom: y + h as i32 };
        let mut backdrop = None;
        if let Some(gl) = &glass {
            if sh.visible_mode {
                gl.backdrop_from_wallpaper(&g, mon, win_rc);
            } else {
                match Backdrop::start(&g, HMONITOR(hmon as *mut _), mon, hwnd) {
                    Ok(b) => {
                        b.set_fps(2);
                        backdrop = Some(b);
                    }
                    Err(e) => {
                        crate::log(&format!("док: захват фона не работает, беру обои: {e}"));
                        gl.backdrop_from_wallpaper(&g, mon, win_rc);
                    }
                }
            }
        }
        let d = Dock {
            hwnd,
            hmon,
            mon,
            screen,
            s,
            g,
            glass,
            backdrop,
            fonts,
            brush,
            items: Vec::new(),
            mouse: None,
            last_mx: 0.0,
            mag_cursor_velocity: 0.0,
            mag: Spring::unit(0.0, 0.22, 1.0),
            liquid: Spring::unit(0.0, 0.35, 1.0),
            tip: Spring::unit(0.0, 0.16, 1.0),
            slots: Vec::new(),
            panel: (0.0, 0.0, 0.0, 0.0),
            region: None,
            fullscreen: false,
            appbar: false,
            reserve_watch: ReserveWatch::default(),
            menu_key: None,
            desktop_activation: None,
            last_minimized: None,
            menu_wins: Vec::new(),
            last_appbar: None,
            tip_key: None,
            pressed_key: None,
            need_frame: true,
            last_frame: Instant::now(),
            t0: Instant::now(),
            backdrop_fresh: false,
            backdrop_timer: false,
            last_pull: Instant::now(),
            last_move: Instant::now(),
            shown: Spring::unit(1.0, 0.34, 0.88),
            hide_since: None,
            overlapped: false,
            menu_closed: None,
            preview_key: None,
            hover_pos: None,
            hover_watch: false,
            press: None,
            drag: None,
            land: None,
            poof: None,
            ext: None,
            gap_w: (sh.size + sh.spacing) * s,
            fx: px_spring(),
            fy: px_spring(),
            flift: Spring::unit(0.0, 0.22, 0.8),
            frm: Spring::unit(0.0, 0.2, 1.0),
            commit: None,
            drop_reg: false,
        };
        unsafe {
            SetTimer(Some(hwnd), T_HOUSE, 1000, None);
        }
        Ok(d)
    }

    fn show(&mut self, sh: &Shared) {
        menu::warm_dock(self.hwnd, self.mon, self.s);
        let preview_anchor = self.mon.bottom - ((sh.margin + WIN_MAG_MAX + 22.0) * self.s).ceil() as i32;
        crate::preview::warm(HMONITOR(self.hmon as *mut _), self.mon, self.s, preview_anchor, sh.visible_mode);
        // A newly created composition surface has no frame yet: never expose its whole HWND.
        if self.region.is_none() {
            let empty=DockFrame::default(); if empty.apply(self.hwnd) { self.region=Some(empty); }
        }
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            if OLE_INIT.with(|c| c.get()) {
                let target: IDropTarget = DropTarget { hwnd: self.hwnd.0 as isize }.into();
                match RegisterDragDrop(self.hwnd, &target) {
                    Ok(()) => self.drop_reg = true,
                    Err(e) => crate::log(&format!("док: RegisterDragDrop: {e}")),
                }
            }
        }
        self.check_window_policy(sh);
        // Initial registration follows the taskbar worker startup and ShowWindow. Shell changes
        // are asynchronous; the house tick verifies the actual work area for this monitor.
        if sh.reserve && sh.hide_mode == HideMode::Always {
            self.add_appbar(sh);
        }
    }

    // ---------------- AppBar: резерв места внизу экрана ----------------

    /// Резерв внизу экрана (AppBar), физические px.
    fn reserve_height(&self, sh: &Shared) -> i32 {
        (reserve_logical(sh.size, sh.reserve_px) * self.s).round() as i32
    }

    /// Видимая высота дока от нижнего края экрана (верх стеклянной панели), физические px.
    fn visible_height(&self, sh: &Shared) -> i32 {
        ((sh.size + 16.0 + sh.margin) * self.s).round() as i32
    }

    fn verify_bottom_reserve(&mut self, sh: &Shared) {
        let wanted = sh.reserve && sh.hide_mode == HideMode::Always;
        if !wanted { return; }
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        // A disappearing monitor/DPI change goes through normal dock recreation, not repair.
        if !unsafe { GetMonitorInfoW(HMONITOR(self.hmon as *mut _), &mut mi) }.as_bool() || mi.rcMonitor != self.mon { return; }
        let target = self.mon.bottom - self.reserve_height(sh);
        if self.reserve_watch.repair_due(wanted, self.appbar, mi.rcWork.bottom, target, Instant::now()) {
            // The shell can forget an existing AppBar while our last rectangle is still cached.
            // Replace only our own registration. Do not write the global SPI_SETWORKAREA.
            self.remove_appbar();
            self.appbar = false;
            self.last_appbar = None;
            self.add_appbar(sh);
        }
    }

    fn add_appbar(&mut self, sh: &Shared) {
        unsafe {
            let mut abd = APPBARDATA { cbSize: std::mem::size_of::<APPBARDATA>() as u32, hWnd: self.hwnd, uCallbackMessage: WM_APPBAR, ..Default::default() };
            if SHAppBarMessage(ABM_NEW, &mut abd) == 0 {
                crate::log("док: AppBar не зарегистрировался");
                return;
            }
            self.appbar = true;
        }
        self.set_appbar_pos(sh);
    }

    fn set_appbar_pos(&mut self, sh: &Shared) {
        if !self.appbar {
            return;
        }
        unsafe {
            let mut abd = APPBARDATA { cbSize: std::mem::size_of::<APPBARDATA>() as u32, hWnd: self.hwnd, uEdge: ABE_BOTTOM, rc: self.mon, ..Default::default() };
            let top = self.mon.bottom - self.reserve_height(sh);
            abd.rc.top = top;
            if SHAppBarMessage(ABM_QUERYPOS, &mut abd) == 0 { return; }
            // Док привязан к краю экрана: часть полосы уже может занимать другая панель.
            abd.rc.top = top.min(abd.rc.bottom);
            // одно и то же не выставляем: иначе панели пингуют друг друга ABN_POSCHANGED
            if self.last_appbar == Some(abd.rc) {
                return;
            }
            let requested = abd.rc;
            if SHAppBarMessage(ABM_SETPOS, &mut abd) != 0 {
                // Cache the request only after submission; the watchdog separately checks rcWork.
                self.last_appbar = Some(requested);
            }
        }
    }

    fn remove_appbar(&self) {
        if self.appbar {
            unsafe {
                let mut abd = APPBARDATA { cbSize: std::mem::size_of::<APPBARDATA>() as u32, hWnd: self.hwnd, ..Default::default() };
                SHAppBarMessage(ABM_REMOVE, &mut abd);
            }
        }
    }

    // ---------------- список программ ----------------

    /// Что видно на экране: если не поменялось, перерисовывать незачем.
    fn signature(&self) -> Vec<(String, bool, bool, usize, Vec<usize>, bool, u32)> {
        self.items.iter().filter(|t| !t.removing).map(|t| (t.key.clone(), t.pinned, t.active, t.here.len(), t.other.iter().map(|o| o.1).collect(), t.bmp.is_some(), t.badge)).collect()
    }

    /// Route a fresh Windows notification to exactly one dock icon. Existing
    /// process keys, package AUMID and actual window AUMIDs outrank display names.
    fn notification_attention(&mut self, sh: &Shared, aumid: &str, app: &str, now: Instant) -> bool {
        if !sh.bounce { return false; }
        let idx = unique_sender_index(self.items.iter().enumerate().map(|(i, t)| {
            if t.kind != Kind::App || t.removing { return (i, 0); }
            let ids: Vec<&str> = sh.wins.iter()
                .filter(|w| t.here.contains(&w.hwnd) || t.other.iter().any(|o| o.0 == w.hwnd))
                .filter_map(|w| w.aumid.as_deref()).collect();
            (i, sender_rank(aumid, app, &t.key, &t.path, &t.name, &ids))
        }));
        let Some(i) = idx else { return false; };
        let started = self.items[i].request_attention(now, TOAST_JUMPS, TOAST_HEIGHT);
        self.need_frame |= started;
        started
    }

    #[cfg(test)]
    fn sync_items(&mut self, sh: &mut Shared, order: &[(String, String, bool, Option<isize>)]) {
        self.sync_items_with_launch(sh, order, true);
    }

    fn sync_items_with_launch(&mut self, sh: &mut Shared, order: &[(String, String, bool, Option<isize>)], animate_new: bool) {
        let before = self.signature();
        let mut new_items: Vec<Item> = Vec::new();
        let mut old: Vec<Item> = std::mem::take(&mut self.items);
        let mut take_old = |key: &str, kind: Kind| -> Option<Item> {
            let p = old.iter().position(|t| t.key == key && t.kind == kind && !t.removing)?;
            Some(old.remove(p))
        };
        let fg = sh.fg;
        let monitors = sh.monitors.clone();
        for (key, path, pinned, _hwnd) in order {
            if path == SEP_PATH {
                let mut sp = take_old(key, Kind::Sep).unwrap_or_else(|| Item::new(key, Kind::Sep, SEP_PATH, "", true, Spring::unit(0.0, 0.32, 0.9)));
                sp.appear.set(1.0);
                new_items.push(sp);
                continue;
            }
            let mut it = take_old(key, Kind::App).unwrap_or_else(|| Item::new(key, Kind::App, path, "", *pinned, Spring::unit(0.0, 0.32, 0.86)));
            let was_running = !it.here.is_empty() || !it.other.is_empty();
            it.pinned = *pinned;
            it.path = path.clone();
            it.appear.set(1.0);
            if it.name.is_empty() {
                it.name = sh.name_of(key, path);
            }
            it.here.clear();
            it.other.clear();
            let mut badge = 0u32;
            for w in sh.wins.iter().filter(|w| win_matches(key, w)) {
                if w.monitor == self.hmon {
                    it.here.push(w.hwnd);
                } else {
                    it.other.push((w.hwnd, screen_of(&monitors, w.monitor)));
                }
                // непрочитанное из заголовка (заголовки меняются: winlist ловит EVENT_OBJECT_NAMECHANGE)
                badge = badge.max(parse_badge(&w.title, &exe_stem(&w.exe)));
            }
            it.active = it.here.contains(&fg) || it.other.iter().any(|o| o.0 == fg);
            it.set_run_dot(sh.dots && !it.here.is_empty());
            if it.active {
                // в программу заглянули: следующее «обрати внимание» снова прыгает
                it.attn = None;
            }
            // Fast launches used to cancel the bounce before its first apex.
            // Keep the full bounded animation; newly observed apps also bounce
            // once after the initial dock baseline (not all existing apps at startup).
            let running = !it.here.is_empty() || !it.other.is_empty();
            if sh.bounce && animate_new && !before.is_empty() && !was_running && running && it.bounce_t0.is_none() {
                it.start_launch(Instant::now());
                self.need_frame = true;
            }
            if badge != it.badge {
                // Native toast, badge and shell events share the same cooldown.
                let grew = badge > it.badge && it.badge_seen && !it.active;
                if grew && sh.bounce && it.request_attention(Instant::now(), 1, 0.70) {
                    self.need_frame = true;
                }
                it.badge = badge;
                it.badge_pop.set(if badge > 0 { 1.0 } else { 0.0 });
            }
            it.badge_seen = true;
            new_items.push(it);
        }
        // Корзина всегда последняя. Разделители уже добавлены из списка закреплений.
        let mut trash = take_old("trash", Kind::Trash).unwrap_or_else(|| Item::new("trash", Kind::Trash, "shell:RecycleBinFolder", "Корзина", true, Spring::unit(1.0, 0.3, 1.0)));
        trash.appear.set(1.0);
        new_items.push(trash);
        // Исчезающие значки схлопываются в конце ряда приложений, перед разделителями у корзины.
        let mut pos = new_items.iter().rposition(|t| t.kind == Kind::App).map_or(0, |i| i + 1);
        for mut t in old {
            if t.kind != Kind::Trash {
                t.removing = true;
                t.here.clear();
                t.other.clear();
                t.active = false;
                t.set_run_dot(false);
                t.badge = 0;
                t.appear.set(0.0);
                new_items.insert(pos, t);
                pos += 1;
            }
        }
        self.items = new_items;
        // иконки
        for i in 0..self.items.len() {
            let (key, path, kind) = (self.items[i].key.clone(), self.items[i].path.clone(), self.items[i].kind);
            if kind == Kind::Sep || self.items[i].removing {
                continue;
            }
            let hwnd = self.items[i].here.iter().copied().min().or_else(|| self.items[i].other.iter().map(|o| o.0).min());
            let win = hwnd.and_then(|h| sh.wins.iter().find(|w| w.hwnd == h)).cloned();
            let path = if kind == Kind::Trash { TRASH } else { &path };
            let ik = sh.icon_key(&key, path, win.as_ref());
            if self.items[i].bmp_key.as_ref() == Some(&ik) && self.items[i].bmp.is_some() {
                continue;
            }
            let icon = sh.icon(&ik, path, win.as_ref());
            self.items[i].bmp = icon.and_then(|ic| self.make_bitmap(&ic));
            self.items[i].bmp_key = Some(ik);
            self.need_frame |= self.items[i].bmp.is_some();
        }
        if self.signature() != before {
            self.need_frame = true;
        }
    }

    fn make_bitmap(&self, ic: &icons::Icon) -> Option<ID2D1Bitmap1> {
        if ic.w == 0 || ic.h == 0 || ic.pixels.len() < (ic.w * ic.h * 4) as usize {
            return None;
        }
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            colorContext: std::mem::ManuallyDrop::new(None),
        };
        unsafe { self.g.d2d.CreateBitmap(D2D_SIZE_U { width: ic.w, height: ic.h }, Some(ic.pixels.as_ptr() as *const _), ic.w * 4, &props).ok() }
    }

    fn check_window_policy(&mut self, sh: &Shared) {
        let (pl, _, pr, _) = self.panel;
        let (left, right) = if pr > pl {
            (self.mon.left + pl.floor() as i32, self.mon.left + pr.ceil() as i32)
        } else {
            (self.mon.left, self.mon.right)
        };
        let dock = RECT { left, top: self.mon.bottom - self.visible_height(sh), right, bottom: self.mon.bottom };
        let coverage = winlist::dock_coverage(HMONITOR(self.hmon as *mut _), self.mon, dock);
        let mut fullscreen = coverage == DockCoverage::Fullscreen;
        // Игра на весь экран на миг теряет и возвращает окно (смена режима, запуск): держим «полный экран»,
        // пока активное окно закрывает монитор, и не поднимаем док над ним.
        if !fullscreen && winlist::foreground_fullscreen_on(self.mon) {
            fullscreen = true;
        }
        if self.fullscreen != fullscreen {
            crate::log(&format!("док {}x{}: полноэкранное окно {}", self.mon.left, self.mon.top, if fullscreen { "появилось" } else { "ушло" }));
        }
        self.need_frame |= self.fullscreen != fullscreen;
        self.fullscreen = fullscreen;
        self.overlapped = sh.hide_mode == HideMode::Smart && coverage == DockCoverage::Window;
        self.evaluate_hide(sh);
        if !self.fullscreen {
            self.raise_dock(false);
        } else if self.shown.target > 0.5 && self.cursor_at_edge() {
            self.raise_dock(true);
        }
    }

    /// force: выезд от края, который хочет пользователь. Без него док не накрывает полноэкранную игру
    /// и не переставляется зря (каждая перестановка TOPMOST над игрой может выбить её из полного экрана).
    fn raise_dock(&self, force: bool) {
        if !crate::lockscreen::is_showing() && (force || winlist::should_raise_over_others(self.hwnd, false)) {
            unsafe {
                let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER);
            }
        }
    }

    // ---------------- анимация и раскладка ----------------

    fn bouncing(&self) -> bool {
        self.items.iter().any(|t| t.bounce_t0.is_some() || t.jump.is_some())
    }

    fn wants_frames(&self) -> bool {
        self.need_frame
            || self.backdrop_fresh
            || !self.mag.settled()
            || self.mag_cursor().is_some_and(|x| (x - self.last_mx).abs() > 0.1 || self.mag_cursor_velocity.abs() > 3.0)
            || !self.liquid.settled()
            || !self.tip.settled()
            || self.bouncing()
            || !self.shown.settled()
            || self.land.is_some()
            || self.poof.is_some()
            || !self.flift.settled()
            || !self.frm.settled()
            || self.items.iter().any(|t| !t.appear.settled() || !t.hole.settled() || !t.pre.settled() || !t.hl.settled() || !t.badge_pop.settled() || !t.run_dot.settled())
    }

    fn mag_cursor(&self) -> Option<f32> {
        if self.mag.target > 0.5 && self.drag.is_none() && self.land.is_none() {
            self.mouse.map(|(x, _)| x)
        } else {
            None
        }
    }

    /// Раскладка: (индекс, левый край, правый край, размер значка). Увеличение «рыбий глаз» под курсором,
    /// точка под курсором остаётся на месте, док растёт в обе стороны. Место, открытое перед значком
    /// для вставки (pre), в его прямоугольник не входит: левый край начинается после него.
    fn layout(&self, sh: &Shared) -> (Vec<(usize, f32, f32, f32)>, f32, f32) {
        let s = self.s;
        let b = sh.size * s;
        let growth = if sh.mag_on { (sh.mag - sh.size).max(0.0) * s } else { 0.0 };
        let gap = (sh.spacing * s).round();
        let sep_w = 14.0 * s;
        let cx = self.g.w as f32 / 2.0;
        // место значка с промежутком справа: появление и подъём перетаскиванием сжимают его
        let slot = |t: &Item, size: f32| -> f32 {
            let a = t.appear.value.clamp(0.0, 1.0) * t.hole.value.clamp(0.0, 1.0);
            match t.kind {
                Kind::Sep => sep_w * a,
                _ => (size + gap) * a,
            }
        };
        // открытое место перед значком: соседи расступаются под вставку
        let pre: Vec<f32> = self.items.iter().map(|t| self.gap_w * t.pre.value.clamp(0.0, 1.2)).collect();
        // в покое
        let rest: Vec<f32> = self.items.iter().zip(&pre).map(|(t, p)| slot(t, b) + p).collect();
        let total: f32 = rest.iter().sum::<f32>() - gap;
        let left0 = cx - total / 2.0;
        let mut centers = Vec::with_capacity(rest.len());
        let mut x = left0;
        for (i, w) in rest.iter().enumerate() {
            let trailing = if self.items[i].kind == Kind::Sep { 0.0 } else { gap };
            centers.push(x + pre[i] + (w - pre[i]) * (b / (b + trailing)) / 2.0);
            x += w;
        }
        let k = self.mag.value.clamp(0.0, 1.0);
        let mx = self.last_mx;
        let range = 2.6 * (b + gap);
        let sizes: Vec<f32> = self
            .items
            .iter()
            .enumerate()
            .map(|(i, t)| {
                if t.kind == Kind::Sep {
                    return 0.0;
                }
                if growth == 0.0 || k <= 0.001 {
                    return b;
                }
                let d = (mx - centers[i]).abs();
                let f = if d >= range { 0.0 } else { (1.0 + (std::f32::consts::PI * d / range).cos()) / 2.0 };
                b + growth * f * k
            })
            .collect();
        let widths: Vec<f32> = self.items.iter().zip(&sizes).zip(&pre).map(|((t, sz), p)| slot(t, *sz) + p).collect();
        // Распределяем прибавку слева и справа от курсора непрерывно.
        // В окрестности центра значка переход сглажен до нулевого наклона на границах.
        let shift = -widths.iter().zip(&rest).zip(&centers).map(|((&expanded, &normal), &center)| {
            let t = (0.5 + (mx - center) / (b + gap)).clamp(0.0, 1.0);
            let left = t * t * (3.0 - 2.0 * t);
            (expanded - normal) * left
        }).sum::<f32>();
        let mut out = Vec::with_capacity(self.items.len());
        let mut x = left0 + shift;
        for (i, w) in widths.iter().enumerate() {
            out.push((i, x + pre[i], x + w, sizes[i]));
            x += w;
        }
        let l = out.first().map(|o| o.1 - pre[0]).unwrap_or(cx);
        let r = out.last().map(|o| o.2 - gap).unwrap_or(cx);
        (out, l, r)
    }

    /// Низ панели дока (с учётом выезда при автоскрытии).
    fn bottom_y(&self, sh: &Shared) -> f32 {
        let s = self.s;
        let panel_h = sh.size * s + 16.0 * s;
        let hv = self.shown.value.clamp(0.0, 1.0);
        let dy = if sh.hide_fade { 0.0 } else { (1.0 - hv) * (panel_h + (sh.margin + 12.0) * s) };
        self.g.h as f32 - sh.margin * s + dy
    }

    /// Центр значка idx на его месте в ряду (туда садится летящий значок).
    fn rest_center(&self, sh: &Shared, idx: usize) -> (f32, f32) {
        let s = self.s;
        let gap = (sh.spacing * s).round();
        let (lay, _, _) = self.layout(sh);
        let bottom = self.bottom_y(sh);
        let Some(&(_, x0, _, size)) = lay.get(idx) else { return (self.fx.value, self.fy.value) };
        match self.items[idx].kind {
            Kind::Sep => (x0 + (14.0 * s - gap) / 2.0, bottom - (sh.size * s + 16.0 * s) / 2.0),
            _ => (x0 + size / 2.0, bottom - 10.0 * s - size / 2.0),
        }
    }

    /// Значок, который сейчас рисуется отдельно от ряда (тащат или летит на место).
    fn floating_key(&self) -> Option<String> {
        self.drag.as_ref().map(|d| d.key.clone()).or_else(|| self.land.clone())
    }

    fn frame(&mut self, sh: &Shared) {
        FRAMES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        {
            let r = if self.need_frame { 0 } else if self.backdrop_fresh { 1 } else if !self.mag.settled() { 2 } else if !self.liquid.settled() { 3 } else if !self.tip.settled() { 4 } else if self.bouncing() { 5 } else { 6 };
            WHY[r].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_frame).as_secs_f32();
        // После простоя начинаем с одного кадра, чтобы новая цель пружины не перескочила вперёд.
        let dt = if elapsed > 0.05 { 1.0 / 60.0 } else { elapsed };
        self.last_frame = now;
        self.need_frame = false;
        self.sample_hover(sh);
        if let Some(x) = self.mag_cursor() {
            // Критически затухающая пружина. Скорость сохраняется между кадрами при смене цели.
            let offset = self.last_mx - x;
            if !sh.mag_on || sh.mag <= sh.size
                || (offset.abs() <= 0.1 && self.mag_cursor_velocity.abs() <= 3.0)
            {
                self.last_mx = x;
                self.mag_cursor_velocity = 0.0;
            } else {
                let response = 60.0;
                let momentum = self.mag_cursor_velocity + response * offset;
                let decay = (-response * dt).exp();
                self.last_mx = x + (offset + momentum * dt) * decay;
                self.mag_cursor_velocity = (self.mag_cursor_velocity - response * momentum * dt) * decay;
            }
        } else {
            self.mag_cursor_velocity = 0.0;
        }
        if !sh.mag_on || sh.mag <= sh.size {
            self.mag.snap(self.mag.target);
        }
        for sp in [&mut self.mag, &mut self.liquid, &mut self.tip, &mut self.shown, &mut self.fx, &mut self.fy, &mut self.flift, &mut self.frm] {
            sp.step(dt);
        }
        for t in self.items.iter_mut() {
            t.appear.step(dt);
            t.hole.step(dt);
            t.pre.step(dt);
            t.hl.step(dt);
            t.badge_pop.step(dt);
            t.run_dot.step(dt);
        }
        // схлопнувшиеся убираем
        self.items.retain(|t| !(t.removing && t.appear.value < 0.02));
        // Bounded animation based on elapsed time, not render rate. The toggle
        // also clears in-flight motion immediately.
        for t in self.items.iter_mut() {
            if !sh.bounce {
                t.bounce_t0 = None;
                t.jump = None;
                continue;
            }
            if let Some(t0) = t.bounce_t0 {
                if jump_lift(now.saturating_duration_since(t0).as_secs_f32(), LAUNCH_JUMPS, LAUNCH_HEIGHT).is_none() {
                    t.bounce_t0 = None;
                }
            }
            // прыжки «обрати внимание» и от бейджа: сами кончаются
            if let Some((t0, n, hgt)) = t.jump {
                if jump_lift(t0.elapsed().as_secs_f32(), n, hgt).is_none() {
                    t.jump = None;
                }
            }
        }
        if self.drag.is_some() {
            // список мог обновиться (окно закрылось): место вставки по новому ряду
            self.update_drag_targets();
        }
        self.step_land(sh);
        if self.poof.as_ref().map(|p| p.t0.elapsed().as_secs_f32() >= DROP_DURATION).unwrap_or(false) {
            self.poof = None;
        }
        if let (Some(b), Some(gl)) = (self.backdrop.as_mut(), self.glass.as_ref()) {
            if self.backdrop_fresh {
                let mut wr = RECT::default();
                unsafe {
                    let _ = GetWindowRect(self.hwnd, &mut wr);
                }
                if b.pull(&self.g, gl, wr.left, wr.top) {
                    self.last_pull = Instant::now();
                }
            }
        }
        self.backdrop_fresh = false;
        self.render(sh);
        if self.shown.target > 0.5 && self.drag.is_none() && self.land.is_none() && self.ext.is_none() {
            if let Some((x, y)) = self.mouse {
                self.update_hover_hit(sh, x, y);
            }
        }
    }

    fn render(&mut self, sh: &Shared) {
        let s = self.s;
        let (lay, l, r) = self.layout(sh);
        let b = sh.size * s;
        let pad = 9.0 * s;
        let h = self.g.h as f32;
        let panel_h = b + 16.0 * s;
        let gap = (sh.spacing * s).round();
        // автоскрытие: выезд вниз за край экрана или растворение
        let hv = self.shown.value.clamp(0.0, 1.0);
        let fade = if sh.hide_fade { hv } else { 1.0 };
        let bottom = self.bottom_y(sh);
        let top = bottom - panel_h;
        let (pl, pr) = (l - pad, r + pad);
        self.panel = (pl, top, pr, bottom);
        let icon_bottom = bottom - 10.0 * s;
        let floating = self.floating_key();
        self.g.clear();
        let radius = (panel_h * 0.34).round();
        if let Some(gl) = &self.glass {
            let p = DockParams {
                view_size: [self.g.w as f32, h],
                panel_center: [(pl + pr) / 2.0, (top + bottom) / 2.0],
                panel_half: [(pr - pl) / 2.0, panel_h / 2.0],
                radius,
                liquid: self.liquid.value.clamp(0.0, 1.0),
                time: self.t0.elapsed().as_secs_f32(),
                dpi: s,
                mouse: self.mouse.map(|m| [m.0, m.1]).unwrap_or([-1.0, -1.0]),
                opacity: fade,
                ..Default::default()
            };
            if fade > 0.01 && hv > 0.001 {
                gl.draw(&self.g, &p);
            }
        }
        let mut slots = Vec::new();
        let mut hit = DockFrame::default();
        hit.push(pl,top,pr,bottom,radius);
        // стеклянные капсулы с текстом (подсказка, «Удалить»): рисуются после основного прохода
        let mut pills: Vec<(D2D_RECT_F, Vec<u16>, f32)> = Vec::new();
        unsafe {
            let d = self.g.d2d.clone();
            d.BeginDraw();
            d.SetTransform(&Matrix3x2::identity());
            if self.glass.is_none() {
                // Запасная панель с тенью той же формы.
                for step in (1..=SHADOW_BLUR as i32).rev() {
                    let spread = step as f32 * s;
                    let dy = 3.0 * s;
                    let shadow = D2D1_ROUNDED_RECT {
                        rect: rect(pl - spread, top - spread + dy, pr + spread, bottom + spread + dy),
                        radiusX: radius + spread,
                        radiusY: radius + spread,
                    };
                    let weight = 1.0 - step as f32 / (SHADOW_BLUR + 1.0);
                    self.brush.SetColor(&color(0.0, 0.0, 0.0, 0.033 * weight * fade));
                    d.FillRoundedRectangle(&shadow, &self.brush);
                }
                let rr = D2D1_ROUNDED_RECT { rect: rect(pl, top, pr, bottom), radiusX: radius, radiusY: radius };
                self.brush.SetColor(&color(0.11, 0.11, 0.13, 0.82 * fade));
                d.FillRoundedRectangle(&rr, &self.brush);
                self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.14 * fade));
                d.DrawRoundedRectangle(&rr, &self.brush, 1.0, None);
            }
            for (i, x0, x1, size) in lay.iter().copied() {
                let t = &self.items[i];
                let a = t.appear.value.clamp(0.0, 1.0);
                let lifted = floating.as_deref() == Some(t.key.as_str());
                // убранный перетаскиванием: место схлопывается невидимо (его рисует облачко)
                if t.removing && t.hole.target < 0.5 {
                    continue;
                }
                if t.kind == Kind::Sep {
                    if lifted {
                        continue;
                    }
                    let cx = (x0 + x1) / 2.0 - gap / 2.0;
                    self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.22 * a * fade));
                    d.FillRectangle(&rect(cx - 0.5 * s, top + 12.0 * s, cx + 0.5 * s, bottom - 12.0 * s), &self.brush);
                    if !t.removing {
                        slots.push(Slot { key: t.key.clone(), l: x0 - gap, r: x1, top, bottom });
                    }
                    continue;
                }
                if a < 0.02 {
                    continue;
                }
                if lifted {
                    // летит на место: место в ряду есть (для попадания мышью), рисуется отдельно
                    slots.push(Slot { key: t.key.clone(), l: x0, r: x1, top: icon_bottom - size, bottom });
                    continue;
                }
                let cx = (x0 + x1 - gap * a) / 2.0;
                let hl = t.hl.value.clamp(0.0, 1.0);
                let sz = size * a * (1.0 + 0.1 * hl);
                let mut lift = 0.0f32;
                if let Some(t0) = t.bounce_t0.filter(|_| sh.bounce) {
                    lift = jump_lift(t0.elapsed().as_secs_f32(), LAUNCH_JUMPS, LAUNCH_HEIGHT).unwrap_or(0.0) * b;
                }
                if let Some((t0, n, hgt)) = t.jump.filter(|_| sh.bounce) {
                    lift = lift.max(jump_lift(t0.elapsed().as_secs_f32(), n, hgt).unwrap_or(0.0) * b);
                }
                let itop = icon_bottom - sz - lift;
                let ir = rect(cx - sz / 2.0, itop, cx + sz / 2.0, icon_bottom - lift);
                if itop < top+radius || ir.left < pl+radius || ir.right > pr-radius { hit.push(ir.left,ir.top,ir.right,ir.bottom,0.); }
                let dim = t.here.is_empty() && !t.other.is_empty();
                let pressed = self.pressed_key.as_deref() == Some(t.key.as_str());
                let op = a * fade * if dim { 0.42 } else { 1.0 } * if pressed { 0.62 } else { 1.0 };
                if hl > 0.01 {
                    // над значком держат файлы: светлая подложка
                    let g = 5.0 * s;
                    let rr = D2D1_ROUNDED_RECT { rect: rect(ir.left - g, ir.top - g, ir.right + g, ir.bottom + g), radiusX: sz * 0.3, radiusY: sz * 0.3 };
                    self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.2 * hl * fade));
                    d.FillRoundedRectangle(&rr, &self.brush);
                    self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.5 * hl * fade));
                    d.DrawRoundedRectangle(&rr, &self.brush, 1.5 * s, None);
                }
                match &t.bmp {
                    Some(bmp) => d.DrawBitmap(bmp, Some(&ir), op, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None),
                    None => {
                        let rr = D2D1_ROUNDED_RECT { rect: ir, radiusX: sz * 0.22, radiusY: sz * 0.22 };
                        self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.16 * op));
                        d.FillRoundedRectangle(&rr, &self.brush);
                    }
                }
                let dot = t.run_dot.value.max(0.0);
                if t.here.is_empty() && !t.other.is_empty() {
                    // окна только на другом экране: маленькая серая метка с номером экрана (как было раньше)
                    let scr = t.other.iter().map(|&(_, n)| n).min().unwrap_or(1);
                    let num: Vec<u16> = scr.to_string().encode_utf16().collect();
                    let hgt = 13.0 * s;
                    let cyp = bottom - 5.0 * s;
                    let rr = D2D1_ROUNDED_RECT {
                        rect: rect(cx - hgt / 2.0, cyp - hgt / 2.0, cx + hgt / 2.0, cyp + hgt / 2.0),
                        radiusX: hgt / 2.0,
                        radiusY: hgt / 2.0,
                    };
                    self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.22 * a * fade));
                    d.FillRoundedRectangle(&rr, &self.brush);
                    self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.88 * a * fade));
                    let tr = rect(cx - hgt / 2.0, cyp - hgt / 2.0 - 0.5 * s, cx + hgt / 2.0, cyp + hgt / 2.0 - 0.5 * s);
                    d.DrawText(&num, &self.fonts.badge, &tr, &self.brush, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
                } else if sh.dots && dot > 0.0 {
                    let dr = 2.0 * s * dot;
                    self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.85 * a * fade * dot.min(1.0)));
                    let e = D2D1_ELLIPSE { point: windows_numerics::Vector2 { x: cx, y: bottom - 5.0 * s }, radiusX: dr, radiusY: dr };
                    d.FillEllipse(&e, &self.brush);
                }
                // красный бейдж непрочитанного, как в macOS: растёт вместе со значком, прыгает с ним
                let bp = t.badge_pop.value.max(0.0);
                if bp > 0.01 && t.badge > 0 {
                    self.draw_badge(&d, &badge_text(t.badge), ir.right, ir.top, sz / b, bp, a * fade);
                }
                slots.push(Slot { key: t.key.clone(), l: x0, r: x1, top: itop, bottom });
            }
            // поднятый значок: за курсором, чуть крупнее, с тенью; над зоной «Удалить» полупрозрачный
            if let Some(fk) = floating.as_deref() {
                if let Some(idx) = self.items.iter().position(|t| t.key == fk) {
                    let t = &self.items[idx];
                    let base = lay.get(idx).map(|o| o.3).filter(|v| *v > 1.0).unwrap_or(b);
                    let lift = self.flift.value.clamp(0.0, 1.2);
                    let rm = self.frm.value.clamp(0.0, 1.0);
                    let sz = base * (1.0 + 0.18 * lift);
                    // окно дока не бесконечно вверх: значок с меткой упирается в его верх
                    let label_room = 40.0 * s;
                    let cx = self.fx.value;
                    let cy = (self.fy.value - 8.0 * s * lift).max(sz / 2.0 + label_room).min(h - sz / 2.0);
                    let op = fade * (1.0 - 0.5 * rm);
                    if t.kind == Kind::Sep {
                        let hh = b * 0.85;
                        let rr = D2D1_ROUNDED_RECT { rect: rect(cx - 1.5 * s, cy - hh / 2.0, cx + 1.5 * s, cy + hh / 2.0), radiusX: 1.5 * s, radiusY: 1.5 * s };
                        self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.6 * op));
                        d.FillRoundedRectangle(&rr, &self.brush);
                    } else {
                        if lift > 0.05 {
                            let e = D2D1_ELLIPSE { point: windows_numerics::Vector2 { x: cx, y: cy + sz * 0.47 }, radiusX: sz * 0.34, radiusY: sz * 0.07 };
                            self.brush.SetColor(&color(0.0, 0.0, 0.0, 0.22 * lift.min(1.0) * op));
                            d.FillEllipse(&e, &self.brush);
                        }
                        let ir = rect(cx - sz / 2.0, cy - sz / 2.0, cx + sz / 2.0, cy + sz / 2.0);
                        match &t.bmp {
                            Some(bmp) => d.DrawBitmap(bmp, Some(&ir), op, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None),
                            None => {
                                let rr = D2D1_ROUNDED_RECT { rect: ir, radiusX: sz * 0.22, radiusY: sz * 0.22 };
                                self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.16 * op));
                                d.FillRoundedRectangle(&rr, &self.brush);
                            }
                        }
                    }
                    hit.push(cx-sz/2.,cy-sz/2.,cx+sz/2.,cy+sz/2.,0.);
                    if rm > 0.01 {
                        let txt: Vec<u16> = "Удалить".encode_utf16().collect();
                        if let Ok(layout) = self.g.dwrite.CreateTextLayout(&txt, &self.fonts.tip, 300.0 * s, 40.0 * s) {
                            let mut m = DWRITE_TEXT_METRICS::default();
                            let _ = layout.GetMetrics(&mut m);
                            let tw = m.widthIncludingTrailingWhitespace + 24.0 * s;
                            let th = 26.0 * s;
                            let tb = cy - sz / 2.0 - 8.0 * s + (1.0 - rm) * 4.0 * s;
                            let tl = (cx - tw / 2.0).clamp(4.0, self.g.w as f32 - tw - 4.0);
                            pills.push((rect(tl, tb - th, tl + tw, tb), txt, rm));
                        }
                    }
                }
            }
            // облачко на месте убранного значка
            if let Some(p) = &self.poof {
                let extent=p.size*0.9;
                hit.push(p.x-extent,p.y-extent,p.x+extent,p.y+extent,extent);
                self.draw_poof(&d, p, fade);
            }
            // подсказка с названием над значком
            let tv = self.tip.value.clamp(0.0, 1.0) * if sh.labels && hv > 0.95 && floating.is_none() { 1.0 } else { 0.0 };
            if let Some(tk) = self.tip_key.clone() {
                if tv > 0.01 {
                    if let (Some(sl), Some(t)) = (slots.iter().find(|s| s.key == tk), self.items.iter().find(|t| t.key == tk)) {
                        let mut name = t.name.clone();
                        if t.here.is_empty() {
                            if let Some(o) = t.other.first() {
                                name = format!("{name} · экран {}", o.1);
                            }
                        }
                        let txt: Vec<u16> = name.encode_utf16().collect();
                        if let Ok(layout) = self.g.dwrite.CreateTextLayout(&txt, &self.fonts.tip, 600.0 * s, 40.0 * s) {
                            let mut m = DWRITE_TEXT_METRICS::default();
                            let _ = layout.GetMetrics(&mut m);
                            let tw = m.widthIncludingTrailingWhitespace + 20.0 * s;
                            let th = 26.0 * s;
                            let cx = (sl.l + sl.r - gap) / 2.0;
                            let ty = sl.top - 10.0 * s - th + (1.0 - tv) * 4.0 * s;
                            let tl = (cx - tw / 2.0).clamp(4.0, self.g.w as f32 - tw - 4.0);
                            pills.push((rect(tl, ty, tl + tw, ty + th), txt, tv));
                        }
                    }
                }
            }
            if let Err(e) = d.EndDraw(None, None) {
                crate::log(&format!("док EndDraw: {e}"));
            }
            // капсулы: стекло шейдером (или тёмная подложка без стекла), затем текст вторым проходом D2D
            for (tr, txt, tv) in pills {
                hit.push(tr.left,tr.top,tr.right,tr.bottom,(tr.bottom-tr.top)/2.);
                if let Some(gl) = self.glass.as_ref() {
                    let p = DockParams {
                        view_size: [self.g.w as f32, h],
                        panel_center: [(tr.left + tr.right) / 2.0, (tr.top + tr.bottom) / 2.0],
                        panel_half: [(tr.right - tr.left) / 2.0, (tr.bottom - tr.top) / 2.0],
                        radius: (tr.bottom - tr.top) / 2.0,
                        liquid: 0.3,
                        time: self.t0.elapsed().as_secs_f32(),
                        dpi: s,
                        mouse: [-1.0, -1.0],
                        opacity: tv,
                        ..Default::default()
                    };
                    gl.draw(&self.g, &p);
                }
                d.BeginDraw();
                d.SetTransform(&Matrix3x2::identity());
                if self.glass.is_none() {
                    let th = tr.bottom - tr.top;
                    let rr = D2D1_ROUNDED_RECT { rect: tr, radiusX: th / 2.0, radiusY: th / 2.0 };
                    self.brush.SetColor(&color(0.08, 0.08, 0.09, 0.88 * tv));
                    d.FillRoundedRectangle(&rr, &self.brush);
                }
                self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.95 * tv));
                d.DrawText(&txt, &self.fonts.tip, &tr, &self.brush, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
                if let Err(e) = d.EndDraw(None, None) {
                    crate::log(&format!("док EndDraw (капсула): {e}"));
                }
            }
        }
        unsafe {
            let _ = self.g.swap.Present(0, windows::Win32::Graphics::Dxgi::DXGI_PRESENT(0));
        }
        self.slots = slots;
        // Passive input follows painted objects, not shadow blur, tooltip room,
        // drag canvas or cached bounds. SetCapture already delivers drag input.
        if self.shown.target < 0.5 && hv < 0.02 {
            hit.0.clear();
            if !self.fullscreen { hit.push(pl,h-2.,pr,h,0.); }
        }
        if self.region.as_ref()!=Some(&hit) && hit.apply(self.hwnd) { self.region=Some(hit); }
    }

    /// Бейдж: красная капсула с белым числом у правого верхнего угла значка (right, top).
    /// k: масштаб значка относительно покоя (увеличение), pop: пружина появления, op: прозрачность.
    fn draw_badge(&self, d: &ID2D1DeviceContext, text: &str, right: f32, top: f32, k: f32, pop: f32, op: f32) {
        let s = self.s;
        let txt: Vec<u16> = text.encode_utf16().collect();
        // размер в покое: высота 18 px при значке 42; шире для двух и трёх цифр
        let hgt = 18.0 * s;
        let w = match txt.len() {
            0 | 1 => hgt,
            2 => hgt + 7.0 * s,
            _ => hgt + 13.0 * s,
        };
        // центр чуть заходит за угол значка, как в macOS
        let (cx, cy) = (right - 4.0 * s * k, top + 4.0 * s * k);
        let sc = k * pop;
        unsafe {
            d.SetTransform(&Matrix3x2::scale_around(sc, sc, windows_numerics::Vector2 { x: cx, y: cy }));
            let r = rect(cx - w / 2.0, cy - hgt / 2.0, cx + w / 2.0, cy + hgt / 2.0);
            // мягкая тень
            let sh = D2D1_ROUNDED_RECT { rect: rect(r.left, r.top + 1.0 * s, r.right, r.bottom + 1.0 * s), radiusX: hgt / 2.0, radiusY: hgt / 2.0 };
            self.brush.SetColor(&color(0.0, 0.0, 0.0, 0.28 * op));
            d.FillRoundedRectangle(&sh, &self.brush);
            let rr = D2D1_ROUNDED_RECT { rect: r, radiusX: hgt / 2.0, radiusY: hgt / 2.0 };
            // системный красный macOS (#FF3B30)
            self.brush.SetColor(&color(1.0, 0.231, 0.188, op));
            d.FillRoundedRectangle(&rr, &self.brush);
            self.brush.SetColor(&color(1.0, 1.0, 1.0, op));
            let tr = rect(r.left, r.top - 0.5 * s, r.right, r.bottom - 0.5 * s);
            d.DrawText(&txt, &self.fonts.badge, &tr, &self.brush, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
            d.SetTransform(&Matrix3x2::identity());
        }
    }

    /// Облачко: значок сжимается и растворяется, клубы разлетаются и тают.
    fn draw_poof(&self, d: &ID2D1DeviceContext, p: &Poof, fade: f32) {
        let t = (p.t0.elapsed().as_secs_f32() / DROP_DURATION).clamp(0.0, 1.0);
        let e = 1.0 - (1.0 - t).powi(3);
        let s = self.s;
        unsafe {
            let isz = p.size * (1.0 - 0.8 * e);
            let ia = (1.0 - t).powi(2) * fade;
            if p.sep {
                let hh = p.size * 0.85 * (1.0 - e);
                self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.6 * ia));
                d.FillRectangle(&rect(p.x - 1.5 * s, p.y - hh / 2.0, p.x + 1.5 * s, p.y + hh / 2.0), &self.brush);
            } else if let Some(bmp) = &p.bmp {
                let ir = rect(p.x - isz / 2.0, p.y - isz / 2.0, p.x + isz / 2.0, p.y + isz / 2.0);
                d.DrawBitmap(bmp, Some(&ir), ia, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
            }
            let appear = (t * 6.0).min(1.0);
            let ca = 0.55 * (1.0 - t).powf(1.4) * appear * fade;
            for k in 0..9 {
                let big = k % 2 == 0;
                let ang = k as f32 * std::f32::consts::TAU / 9.0 + 0.35;
                let dist = p.size * (0.12 + 0.5 * e) * if big { 1.0 } else { 0.78 };
                let r = p.size * (0.14 + 0.12 * e) * if big { 1.0 } else { 0.72 };
                let c = windows_numerics::Vector2 { x: p.x + ang.cos() * dist, y: p.y + ang.sin() * dist * 0.8 };
                self.brush.SetColor(&color(0.93, 0.94, 0.96, ca));
                d.FillEllipse(&D2D1_ELLIPSE { point: c, radiusX: r, radiusY: r }, &self.brush);
            }
            // середина облачка
            let r = p.size * (0.2 + 0.1 * e);
            self.brush.SetColor(&color(0.97, 0.97, 0.98, ca * 0.8));
            d.FillEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { x: p.x, y: p.y }, radiusX: r, radiusY: r }, &self.brush);
        }
    }

    /// Возврат заканчивается, когда значок и его место в ряду перестали двигаться.
    fn step_land(&mut self, sh: &Shared) {
        let Some(key) = self.land.clone() else { return };
        let Some(idx) = self.index_of(&key) else {
            self.land = None;
            return;
        };
        let (tx, ty) = self.rest_center(sh, idx);
        self.fx.set(tx);
        self.fy.set(ty);
        self.flift.set(0.0);
        self.frm.set(0.0);
        let near = (self.fx.value - tx).abs() < 0.2 && (self.fy.value - ty).abs() < 0.2 && self.fx.velocity.abs() < 2.0 && self.fy.velocity.abs() < 2.0;
        if near && self.flift.settled() && self.frm.settled() && self.mag.settled()
            && self.items[idx].hole.settled() && self.items.iter().all(|t| t.pre.settled())
        {
            self.land = None;
            self.sample_hover(sh);
            self.evaluate_hide(sh);
            self.need_frame = true;
        }
    }

    /// Курсор в координатах окна, если он над актуальным регионом дока.
    fn hover_cursor(&self) -> Option<(f32, f32)> {
        let mut pt = POINT::default();
        let mut wr = RECT::default();
        unsafe {
            GetCursorPos(&mut pt).ok()?;
            if WindowFromPoint(pt) != self.hwnd {
                return None;
            }
            GetWindowRect(self.hwnd, &mut wr).ok()?;
        }
        Some(((pt.x - wr.left) as f32, (pt.y - wr.top) as f32))
    }

    /// Нижняя полоса в экранных координатах работает и под полноэкранным окном.
    fn cursor_at_edge(&self) -> bool {
        let (left, _, right, _) = self.panel;
        if right <= left || crate::lockscreen::is_showing() {
            return false;
        }
        let mut pt = POINT::default();
        if unsafe { GetCursorPos(&mut pt) }.is_err() {
            return false;
        }
        let x = (pt.x - self.mon.left) as f32;
        pt.y >= self.mon.bottom - 3 && pt.y < self.mon.bottom
            && pt.x >= self.mon.left && pt.x < self.mon.right
            && x >= left - 4.0 && x <= right + 4.0
    }

    fn reveal_at_edge(&mut self) {
        if self.shown.target < 0.5 && self.cursor_at_edge() {
            self.set_shown(true);
            self.watch_hover(true);
        }
    }

    fn set_shown(&mut self, v: bool) {
        // пока значок или файлы тащат над доком, он не прячется
        if !v && (self.drag.is_some() || self.land.is_some() || self.ext.is_some()) {
            return;
        }
        let t = if v { 1.0 } else { 0.0 };
        if (self.shown.target - t).abs() > 0.5 {
            crate::log(&format!("док {}x{}: {}{}", self.mon.left, self.mon.top, if v { "показан" } else { "спрятан" }, if self.fullscreen { " (полный экран)" } else { "" }));
            self.shown.set(t);
            if v {
                unsafe { let _ = KillTimer(Some(self.hwnd), T_EDGE); }
                self.raise_dock(self.fullscreen);
                self.backdrop_fresh = self.backdrop.is_some();
            } else {
                self.stop_pointer_hover();
                crate::preview::hide();
                unsafe { let _ = SetTimer(Some(self.hwnd), T_EDGE, 40, None); }
            }
            if let Some(b) = &self.backdrop {
                b.set_fps(if v { 2 } else { 1 });
            }
            self.need_frame = true;
        }
    }

    fn cancel_hide(&mut self) {
        if self.hide_since.take().is_some() {
            unsafe { let _ = KillTimer(Some(self.hwnd), T_HIDE); }
        }
    }

    /// Один срок скрытия от момента ухода. Повторная проверка его не сдвигает.
    fn evaluate_hide(&mut self, sh: &Shared) {
        if self.ext.is_some() && self.drag.is_none() && !any_button_down() {
            // OLE не прислал DragLeave (источник упал или состояние было занято): кнопки отпущены, файлов над доком нет
            self.ext = None;
            self.apply_ext_target(&ExtTarget::None);
            self.mouse = None;
            self.need_frame = true;
        }
        let hide = self.fullscreen || sh.hide_mode == HideMode::Auto || self.overlapped;
        if !hide {
            self.cancel_hide();
            self.set_shown(true);
            return;
        }
        if self.shown.target < 0.5 || self.drag.is_some() || self.land.is_some() || self.ext.is_some()
            || menu::blocks_preview() || crate::preview::contains_cursor()
            || self.hover_cursor().is_some() || self.cursor_at_edge()
        {
            self.cancel_hide();
            return;
        }
        let delay = Duration::from_millis(u64::from(sh.hide_delay));
        if delay.is_zero() || self.hide_since.is_some_and(|since| since.elapsed() >= delay) {
            self.cancel_hide();
            self.set_shown(false);
        } else if let Some(since) = self.hide_since {
            // таймер Windows может сработать на пару мс раньше: дожидаемся остатка, а не целого второго срока
            let left = delay.saturating_sub(since.elapsed()).as_millis() as u32 + 5;
            unsafe { let _ = SetTimer(Some(self.hwnd), T_HIDE, left, None); }
        } else {
            self.hide_since = Some(Instant::now());
            unsafe { let _ = SetTimer(Some(self.hwnd), T_HIDE, sh.hide_delay, None); }
        }
    }

    /// Показать превью окон значка key (если у него есть окна).
    fn show_preview(&mut self, sh: &Shared, key: &str) {
        if menu::blocks_preview() {
            return;
        }
        let started = Instant::now();
        let Some(t) = self.items.iter().find(|t| t.key == key && t.kind == Kind::App) else { return };
        // Список дока уже ограничен текущим виртуальным рабочим столом.
        let wins: Vec<(isize, String)> = t.here.iter().copied().chain(t.other.iter().map(|o| o.0))
            .map(|h| (h, cached_title(sh, h).to_owned()))
            .collect();
        if wins.is_empty() {
            crate::preview::hide();
            return;
        }
        let Some(sl) = self.slots.iter().find(|s| s.key == key) else { return };
        let mut wr = RECT::default();
        unsafe {
            let _ = GetWindowRect(self.hwnd, &mut wr);
        }
        let gap = (sh.spacing * self.s).round();
        let cx = wr.left + ((sl.l + sl.r - gap) / 2.0).round() as i32;
        // на постоянной высоте над увеличенными значками, как меню: превью не прыгает за увеличением
        let mag = if sh.mag_on { sh.mag } else { sh.size };
        let top = wr.top + (self.panel.3 - (10.0 + mag) * self.s - 12.0 * self.s).min(sl.top - 12.0 * self.s).round() as i32;
        let icon = t.bmp_key.as_ref().and_then(|key| sh.icons.get(key)).and_then(Option::as_ref);
        crate::preview::show(cx, top, wins, HMONITOR(self.hmon as *mut _), sh.visible_mode, icon, started);
    }

    /// Пришёл кадр фона: в покое не чаще 2 раз в секунду, при наведении 30.
    fn backdrop_arrived(&mut self) {
        if self.shown.target < 0.5 && self.shown.settled() {
            return;
        }
        // живое стекло 30 к/с, только пока мышь двигается над доком
        let live = self.liquid.target > 0.5 && self.last_move.elapsed() < Duration::from_millis(1500);
        let interval = if live { 33 } else { 500 };
        let el = self.last_pull.elapsed().as_millis() as u64;
        if el >= interval {
            if self.backdrop_timer {
                unsafe { let _ = KillTimer(Some(self.hwnd), T_BACKDROP); }
                self.backdrop_timer = false;
            }
            self.backdrop_fresh = true;
        } else if !self.backdrop_timer {
            self.backdrop_timer = unsafe { SetTimer(Some(self.hwnd), T_BACKDROP, (interval - el) as u32, None) != 0 };
        }
    }

    fn reschedule_backdrop(&mut self) {
        unsafe { let _ = KillTimer(Some(self.hwnd), T_BACKDROP); }
        self.backdrop_timer = false;
        self.backdrop_arrived();
    }

    /// Ключ программы под точкой (по ключу, а не индексу: список мог обновиться после кадра).
    fn hit_key(&self, x: f32, y: f32) -> Option<String> {
        if y > self.panel.3 + 2.0 {
            return None;
        }
        let s = self.slots.iter().find(|s| x >= s.l && x < s.r && y >= s.top - 4.0 && y <= s.bottom)?;
        let t = self.items.iter().find(|t| t.key == s.key && !t.removing)?;
        (t.kind != Kind::Sep).then(|| t.key.clone())
    }

    /// Разделитель под точкой.
    fn hit_sep(&self, x: f32, y: f32) -> Option<String> {
        if y > self.panel.3 + 2.0 || y < self.panel.1 - 4.0 {
            return None;
        }
        self.slots.iter().find(|s| s.key.starts_with("sep:") && x >= s.l && x < s.r).map(|s| s.key.clone())
    }

    /// Нажатие пришло сразу после закрытия меню дока (или пока оно открыто): его съедаем.
    fn click_eaten(&self) -> bool {
        menu::is_open() || self.menu_closed.map(|t| t.elapsed() < Duration::from_millis(300)).unwrap_or(false)
    }

    fn index_of(&self, key: &str) -> Option<usize> {
        self.items.iter().position(|t| t.key == key && !t.removing)
    }

    /// После перетаскивания снимаем увеличение, если курсор вышел из окна.
    fn leave_if_outside(&mut self) {
        if self.hover_cursor().is_none() {
            self.stop_pointer_hover();
        }
    }

    fn begin_hover(&mut self, sh: &Shared) {
        self.mag.set(1.0);
        if sh.liquid_on {
            self.liquid.set(1.0);
        }
        if let Some(b) = &self.backdrop {
            b.set_fps(if sh.liquid_on { 30 } else { 2 });
        }
        if self.backdrop_timer {
            self.reschedule_backdrop();
        }
    }

    fn clear_hover_preview(&mut self) {
        if self.preview_key.take().is_some() {
            unsafe { let _ = KillTimer(Some(self.hwnd), T_PREVIEW); }
        }
        self.hover_pos = None;
        self.tip.set(0.0);
    }

    fn watch_hover(&mut self, watch: bool) {
        if self.hover_watch == watch {
            return;
        }
        self.hover_watch = unsafe {
            if watch {
                SetTimer(Some(self.hwnd), T_HOVER, 50, None) != 0
            } else {
                let _ = KillTimer(Some(self.hwnd), T_HOVER);
                false
            }
        };
    }

    fn stop_pointer_hover(&mut self) {
        self.mouse = None;
        self.watch_hover(false);
        self.clear_hover_preview();
        self.mag.set(0.0);
        self.liquid.set(0.0);
        self.pressed_key = None;
        if let Some(b) = &self.backdrop {
            b.set_fps(2);
        }
        self.need_frame = true;
    }

    /// Реальная позиция мыши для кадра: регион окна может меняться во время анимации.
    fn sample_hover(&mut self, sh: &Shared) {
        if self.drag.is_some() || self.land.is_some() || self.ext.is_some() {
            self.watch_hover(false);
            return;
        }
        if self.shown.target < 0.5 {
            self.reveal_at_edge();
            if self.shown.target < 0.5 {
                return;
            }
        }
        let was_over = self.mouse.is_some();
        let active = was_over || self.mag.target > 0.5 || self.hover_watch;
        if menu::blocks_preview() {
            self.cancel_hide();
            self.clear_hover_preview();
            self.mouse = None;
            self.need_frame |= was_over;
            self.watch_hover(active);
            return;
        }
        let Some(pos) = self.hover_cursor() else {
            if active && crate::preview::contains_cursor() {
                self.cancel_hide();
                self.clear_hover_preview();
                self.mouse = None;
                self.need_frame |= was_over;
                self.watch_hover(true);
            } else if active {
                if self.cursor_at_edge() {
                    self.cancel_hide();
                    if was_over || self.mag.target > 0.5 {
                        self.stop_pointer_hover();
                        self.watch_hover(true);
                    }
                } else {
                    self.stop_pointer_hover();
                    self.evaluate_hide(sh);
                }
            }
            return;
        };
        self.cancel_hide();
        self.watch_hover(true);
        if !was_over {
            self.track_mouse_leave();
        }
        if self.mouse != Some(pos) {
            let was_idle = self.last_move.elapsed() >= Duration::from_millis(1500);
            self.last_move = Instant::now();
            if was_idle && self.backdrop_timer {
                self.reschedule_backdrop();
            }
            self.mouse = Some(pos);
            self.need_frame = true;
        }
        if self.shown.target > 0.5 && self.mag.target < 0.5 {
            if self.mag.value <= self.mag.eps {
                self.last_mx = pos.0;
                self.mag_cursor_velocity = 0.0;
            }
            self.begin_hover(sh);
            self.need_frame = true;
        }
    }

    // ---------------- перетаскивание значков ----------------

    /// Индексы элементов ряда. Пропускаем исчезающие элементы, корзину и поднятый значок `except`.
    fn movable(&self, except: Option<&str>) -> Vec<usize> {
        self.items
            .iter()
            .enumerate()
            .filter(|(_, t)| !t.removing && t.kind != Kind::Trash && Some(t.key.as_str()) != except)
            .map(|(i, _)| i)
            .collect()
    }

    /// Индекс корзины (вставка в конец ряда открывает место перед ней).
    fn end_index(&self) -> usize {
        self.items.len().saturating_sub(1)
    }

    fn pinned_apps_end(&self, movable: &[usize]) -> usize {
        movable.iter().rposition(|&i| self.items[i].kind == Kind::App && self.items[i].pinned).map_or(0, |i| i + 1)
    }

    /// Ряд для логики перестановки (порядок как на экране).
    fn ents(&self, sh: &Shared) -> Vec<Ent> {
        self.movable(None)
            .into_iter()
            .map(|i| {
                let t = &self.items[i];
                let (id, after_running) = if t.kind == Kind::Sep {
                    let id = t.key.strip_prefix("sep:").and_then(|n| n.parse::<u32>().ok()).unwrap_or(0);
                    (id, sh.pins.iter().find(|p| p.id == id).and_then(|p| p.after_running))
                } else if t.pinned {
                    let id = sh.pins.iter().find(|p| p.path != SEP_PATH && pin_key(&p.path) == t.key).map(|p| p.id).unwrap_or(0);
                    (id, None)
                } else {
                    (0, None)
                };
                Ent { key: t.key.clone(), path: t.path.clone(), pinned: t.pinned, id, after_running }
            })
            .collect()
    }

    /// Место вставки по x: ряд без поднятого значка (except), промежуток шириной gap_w, не дальше max_j.
    fn insert_at(&self, sh: &Shared, x: f32, except: Option<&str>, max_j: usize) -> usize {
        let s = self.s;
        let b = sh.size * s;
        let gap = (sh.spacing * s).round();
        let sep_w = 14.0 * s;
        let widths: Vec<f32> = self
            .items
            .iter()
            .map(|t| {
                if Some(t.key.as_str()) == except {
                    return 0.0;
                }
                let a = t.appear.value.clamp(0.0, 1.0);
                match t.kind {
                    Kind::Sep => sep_w * a,
                    _ => (b + gap) * a,
                }
            })
            .collect();
        let movable = self.movable(except);
        // Finder всегда первый, как в macOS: перед ним ничего не встаёт
        let min_j = usize::from(movable.first().map(|i| self.items[*i].key == EXPLORER).unwrap_or(false));
        nearest_insert(&widths, &movable, self.end_index(), self.g.w as f32 / 2.0, gap, self.gap_w, x, max_j).max(min_j.min(max_j))
    }

    /// Элемент, перед которым открывается место для вставки j (в ряду без except).
    fn carrier_of(&self, j: usize, except: Option<&str>) -> usize {
        self.movable(except).get(j).copied().unwrap_or_else(|| self.end_index())
    }

    /// Нажатие ушло дальше порога: начать перетаскивание (если можно).
    fn start_drag(&mut self, sh: &Shared, x: f32, y: f32) -> bool {
        let Some(p) = self.press.take() else { return false };
        let Some(idx) = self.index_of(&p.key) else { return false };
        let (kind, pinned) = (self.items[idx].kind, self.items[idx].pinned);
        if !can_drag(kind, sh.lock_icons) || p.key == EXPLORER {
            return false;
        }
        let Some(from) = self.movable(None).iter().position(|i| *i == idx) else { return false };
        let s = self.s;
        let b = sh.size * s;
        let gap = (sh.spacing * s).round();
        // где был центр значка в момент нажатия: курсор держит значок за ту же точку
        let (cx, cy, size) = match self.slots.iter().find(|sl| sl.key == p.key) {
            Some(sl) if kind == Kind::Sep => ((sl.l + sl.r) / 2.0, (sl.top + sl.bottom) / 2.0, b),
            Some(sl) => {
                let size = (sl.r - sl.l - gap).max(1.0);
                ((sl.l + sl.r - gap) / 2.0, self.panel.3 - 10.0 * s - size / 2.0, size)
            }
            None => (p.x, p.y, b),
        };
        let grab = if kind == Kind::Sep { (0.0, 0.0) } else { (((p.x - cx) / size).clamp(-0.5, 0.5), ((p.y - cy) / size).clamp(-0.5, 0.5)) };
        self.gap_w = if kind == Kind::Sep { 14.0 * s } else { b + gap };
        self.drag = Some(Drag { key: p.key.clone(), kind, pinned, removable: can_remove(kind, &p.key, pinned), grab, insert: from, from, out: false });
        self.land = None;
        // подсказка и превью на время перетаскивания скрыты, соседи не увеличиваются
        self.pressed_key = None;
        self.tip.snap(0.0);
        self.tip.set(0.0);
        self.tip_key = None;
        self.preview_key = None;
        crate::preview::hide();
        self.mag.set(0.0);
        self.fx.snap(cx);
        self.fy.snap(cy);
        self.flift.set(1.0);
        self.frm.snap(0.0);
        unsafe {
            let _ = KillTimer(Some(self.hwnd), T_PREVIEW);
            let _ = SetTimer(Some(self.hwnd), T_DRAGKEY, 40, None);
        }
        defer(Deferred::Capture(self.hwnd.0 as isize));
        self.drag_move(sh, x, y);
        true
    }

    /// Курсор двигается с поднятым значком.
    fn drag_move(&mut self, sh: &Shared, x: f32, y: f32) {
        let Some(d) = self.drag.as_ref() else { return };
        let (key, removable, grab) = (d.key.clone(), d.removable, d.grab);
        let s = self.s;
        let b = sh.size * s;
        // зона «Удалить»: выше панели больше чем на полторы высоты значка
        let out = y < self.panel.1 - 1.5 * b;
        let movable = self.movable(None);
        let end = movable.len().saturating_sub(1);
        let pinned_end = self.pinned_apps_end(&movable);
        let (min_j, max_j) = if d.kind == Kind::Sep {
            (0, end)
        } else if d.pinned {
            (0, pinned_end.saturating_sub(1))
        } else {
            let trailing = sh.pins[pinned_paths_end(&sh.pins)..].iter().filter(|p| p.after_running.is_none()).count();
            (pinned_end, end.saturating_sub(trailing))
        };
        let j = self.insert_at(sh, x, Some(&key), max_j).max(min_j.min(max_j));
        let sz = b * (1.0 + 0.18 * self.flift.value.clamp(0.0, 1.2));
        self.fx.snap(x - grab.0 * sz);
        self.fy.snap(y - grab.1 * sz);
        self.frm.set(if out && removable { 1.0 } else { 0.0 });
        if let Some(d) = self.drag.as_mut() {
            d.insert = j;
            d.out = out;
        }
        self.update_drag_targets();
        self.need_frame = true;
    }

    /// Поднятый значок схлопнут, место открыто там, куда он встанет (над «Удалить» место закрыто).
    fn update_drag_targets(&mut self) {
        let Some(d) = self.drag.as_ref() else { return };
        let key = d.key.clone();
        let carrier = if d.out && d.removable { None } else { Some(self.carrier_of(d.insert, Some(&key))) };
        if self.index_of(&key).is_none() {
            // значок пропал из списка (окно закрылось): перетаскивать нечего
            self.cancel_drag(true);
            return;
        }
        for (k, t) in self.items.iter_mut().enumerate() {
            t.pre.set(if Some(k) == carrier { 1.0 } else { 0.0 });
            if t.key == key {
                t.hole.set(0.0);
            }
        }
    }

    /// Отпустили кнопку: новый порядок, вынос из дока или возврат на место.
    fn drag_release(&mut self, sh: &Shared, x: f32, y: f32) {
        self.drag_move(sh, x, y);
        let Some(d) = self.drag.take() else { return };
        self.end_drag_input();
        let ents = self.ents(sh);
        let Some(from) = ents.iter().position(|e| e.key == d.key) else {
            self.land = None;
            return;
        };
        if d.out && d.removable {
            if let Some(seq) = plan_remove(&ents, from) {
                let idx = self.index_of(&d.key);
                let size = sh.size * self.s * (1.0 + 0.18 * self.flift.value.clamp(0.0, 1.2));
                self.poof = Some(Poof { x: self.fx.value, y: self.fy.value - 8.0 * self.s * self.flift.value, size, t0: Instant::now(), bmp: idx.and_then(|i| self.items[i].bmp.clone()), sep: d.kind == Kind::Sep });
                // разделитель и незапущенная программа исчезают облачком; запущенная остаётся среди запущенных
                self.commit = Some((seq, d.key.clone()));
                crate::log(&format!("док: убрано из дока перетаскиванием: {}", if d.kind == Kind::Sep { "разделитель" } else { "значок" }));
                return;
            }
        }
        if d.out && !d.removable {
            // Finder и незакреплённые не убираются: на прежнее место
            self.cancel_to(&d);
            return;
        }
        match plan_move(&ents, from, d.insert) {
            Some(seq) => self.commit = Some((seq, d.key.clone())),
            None => self.start_land(&d.key),
        }
    }

    /// Отмена (Esc, чужой захват мыши): значок плавно возвращается на место.
    fn cancel_drag(&mut self, release: bool) {
        let Some(d) = self.drag.take() else { return };
        if release {
            self.end_drag_input();
        } else {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), T_DRAGKEY);
            }
            self.mouse = None;
        }
        self.cancel_to(&d);
    }

    fn cancel_to(&mut self, d: &Drag) {
        if self.index_of(&d.key).is_none() {
            self.land = None;
            for t in self.items.iter_mut() {
                t.pre.set(0.0);
            }
            return;
        }
        let carrier = self.carrier_of(d.from, Some(&d.key));
        for (k, t) in self.items.iter_mut().enumerate() {
            t.pre.set(if k == carrier { 1.0 } else { 0.0 });
        }
        self.start_land(&d.key);
    }

    /// Конец перетаскивания для мыши: снять захват (отложенно), опрос Esc, мышь отследить заново.
    fn end_drag_input(&mut self) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), T_DRAGKEY);
        }
        defer(Deferred::Release(self.hwnd.0 as isize));
        // TrackMouseEvent заново при следующем движении
        self.mouse = None;
        self.need_frame = true;
        // курсор после броска далеко от дока: увеличение не включать
        self.leave_if_outside();
    }

    /// Значок летит в своё место в новом ряду, увеличение ждёт окончания возврата.
    fn start_land(&mut self, key: &str) {
        self.land = Some(key.to_string());
        self.mag.set(0.0);
        self.flift.set(0.0);
        self.frm.set(0.0);
        if let Some(i) = self.index_of(key) {
            // Передача уже открытого места от правого соседа без сдвига остальных значков.
            if let Some(next) = self.items.get(i + 1) {
                let transfer = next.pre.value.max(0.0).min((1.0 - self.items[i].hole.value).max(0.0));
                self.items[i + 1].pre.value -= transfer;
                self.items[i].hole.value += transfer;
            }
            self.items[i].hole.set(1.0);
        }
        for t in &mut self.items {
            t.pre.set(0.0);
        }
        self.need_frame = true;
    }

    /// Новое нажатие во время полёта: посадить значок сразу.
    fn finish_land(&mut self) {
        if let Some(key) = self.land.take() {
            for t in self.items.iter_mut() {
                t.pre.snap(0.0);
                if t.key == key {
                    t.hole.snap(1.0);
                }
            }
            self.flift.snap(0.0);
            self.frm.snap(0.0);
            self.need_frame = true;
        }
    }

    /// Курсор (или файлы) ушли с дока: снять увеличение, подсказку; автоскрытие проверить.
    fn end_hover(&mut self, sh: &Shared) {
        self.mouse = None;
        self.leave_if_outside();
        self.evaluate_hide(sh);
        self.need_frame = true;
    }

    // ---------------- файлы из Проводника ----------------

    /// Что будет при броске файлов в точку (x, y).
    fn ext_target(&self, sh: &Shared, x: f32, y: f32) -> ExtTarget {
        let Some(ext) = self.ext.as_ref() else { return ExtTarget::None };
        let gap = (sh.spacing * self.s).round();
        if let Some(k) = self.hit_key(x, y) {
            if k == "trash" {
                return ExtTarget::Trash;
            }
            if let (Some(sl), Some(t)) = (self.slots.iter().find(|s| s.key == k), self.items.iter().find(|t| t.key == k)) {
                if t.kind == Kind::App {
                    // папка открывается программой, если держать над серединой значка; иначе встаёт между значками
                    let w = (sl.r - sl.l - gap).max(1.0);
                    let central = x >= sl.l + w * 0.2 && x <= sl.r - gap - w * 0.2;
                    if !ext.apps && (!ext.pinnable || central) {
                        return ExtTarget::Open(k);
                    }
                }
            }
        }
        if ext.pinnable && !sh.lock_icons && y >= self.panel.1 - 40.0 * self.s {
            let movable = self.movable(None);
            let pinned = self.pinned_apps_end(&movable);
            // дальше закреплённых не встаёт: брошенное среди запущенных встаёт сразу после последнего закреплённого
            let j = self.insert_at(sh, x, None, movable.len()).min(pinned);
            return ExtTarget::Insert(j);
        }
        ExtTarget::None
    }

    /// Показать цель броска: подсветка значка или открытое место.
    fn apply_ext_target(&mut self, target: &ExtTarget) {
        let carrier = match target {
            ExtTarget::Insert(j) => Some(self.carrier_of(*j, None)),
            _ => None,
        };
        for (k, t) in self.items.iter_mut().enumerate() {
            let lit = match target {
                ExtTarget::Open(key) => &t.key == key,
                ExtTarget::Trash => t.kind == Kind::Trash,
                _ => false,
            };
            t.hl.set(if lit { 1.0 } else { 0.0 });
            t.pre.set(if Some(k) == carrier { 1.0 } else { 0.0 });
        }
    }

    /// Подсказка и превью используют границы последнего показанного кадра.
    fn update_hover_hit(&mut self, sh: &Shared, x: f32, y: f32) {
        if menu::blocks_preview() {
            self.clear_hover_preview();
            return;
        }
        let hit = if self.hover_pos == Some((x, y))
            && self.preview_key.as_ref().is_some_and(|k| self.index_of(k).is_some())
        {
            self.preview_key.clone()
        } else {
            self.hit_key(x, y)
        };
        self.hover_pos = Some((x, y));
        if let Some(k) = hit.as_ref().filter(|k| self.tip_key.as_ref() != Some(*k)) {
            self.tip_key = Some(k.clone());
        }
        let tip = if hit.is_some() && !crate::preview::is_visible() { 1.0 } else { 0.0 };
        if self.tip.target != tip {
            self.tip.set(tip);
            self.need_frame = true;
        }
        if hit.is_none() && self.tip.settled() {
            self.tip_key = None;
        }
        if !sh.preview_on || hit == self.preview_key {
            return;
        }
        self.preview_key = hit.clone();
        unsafe { let _ = KillTimer(Some(self.hwnd), T_PREVIEW); }
        // При уже открытом превью соседний значок переключает его сразу.
        let window_key = hit.as_ref().filter(|k| self.items.iter().any(|t| {
            &t.key == *k && t.kind == Kind::App && (!t.here.is_empty() || !t.other.is_empty())
        }));
        if let Some(k) = window_key {
            if crate::preview::is_visible() || sh.preview_delay == 0 {
                self.show_preview(sh, k);
            } else {
                unsafe { let _ = SetTimer(Some(self.hwnd), T_PREVIEW, sh.preview_delay, None); }
            }
        } else if crate::preview::is_visible() && !crate::preview::contains_cursor() {
            crate::preview::hide();
        }
    }

    fn track_mouse_leave(&self) {
        let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: self.hwnd, dwHoverTime: 0 };
        unsafe { let _ = TrackMouseEvent(&mut tme); }
    }

    // ---------------- ввод ----------------

    fn on_message(&mut self, sh: &mut Shared, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        let px = || ((lp.0 & 0xffff) as i16 as f32, ((lp.0 >> 16) & 0xffff) as i16 as f32);
        match msg {
            WM_MOUSEACTIVATE => Some(LRESULT(MA_NOACTIVATE as isize)),
            WM_MOUSEMOVE => {
                let (x, y) = px();
                if self.ext.is_some() && wp.0 & 0x0013 == 0 {
                    // мышь снова у нас и без кнопок (MK_LBUTTON | MK_RBUTTON | MK_MBUTTON): бросок из Проводника
                    // закончился без DragLeave, убираем подсветку и открытое место
                    self.ext = None;
                    self.apply_ext_target(&ExtTarget::None);
                    self.need_frame = true;
                }
                if self.drag.is_some() {
                    if wp.0 & MK_LBUTTON_ == 0 {
                        // кнопку отпустили, а WM_LBUTTONUP не дошёл: бросаем здесь
                        self.drag_release(sh, x, y);
                    } else {
                        self.drag_move(sh, x, y);
                    }
                    return Some(LRESULT(0));
                }
                if let Some(p) = &self.press {
                    if wp.0 & MK_LBUTTON_ == 0 {
                        self.press = None;
                    } else if ((x - p.x).powi(2) + (y - p.y).powi(2)).sqrt() > DRAG_START_PX && self.start_drag(sh, x, y) {
                        return Some(LRESULT(0));
                    }
                }
                self.need_frame |= self.mouse != Some((x, y));
                Some(LRESULT(0))
            }
            WM_MOUSELEAVE_ => {
                let was_over = self.mouse.is_some();
                self.sample_hover(sh);
                if was_over && self.mouse.is_some() && self.hover_watch {
                    // Пока сообщение было в очереди, курсор мог вернуться в регион дока.
                    self.track_mouse_leave();
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN | WM_MBUTTONDOWN | WM_LBUTTONDBLCLK | WM_MBUTTONDBLCLK | WM_RBUTTONDOWN if self.click_eaten() => {
                // этим нажатием закрыли меню дока: программу не запускаем
                self.pressed_key = None;
                Some(LRESULT(0))
            }
            WM_RBUTTONUP if self.click_eaten() => Some(LRESULT(0)),
            // во время перетаскивания другие кнопки ничего не делают
            WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN | WM_MBUTTONUP if self.drag.is_some() => Some(LRESULT(0)),
            WM_LBUTTONDOWN | WM_MBUTTONDOWN | WM_LBUTTONDBLCLK | WM_MBUTTONDBLCLK => {
                let (x, y) = px();
                crate::preview::hide();
                // Нажимаем по видимому кадру. Исключение: досаживаем значок после перетаскивания.
                if self.land.is_some() {
                    self.finish_land();
                    self.render(sh);
                }
                let left = matches!(msg, WM_LBUTTONDOWN | WM_LBUTTONDBLCLK);
                let divider = if left { self.hit_sep(x, y) } else { None };
                self.pressed_key = if divider.is_none() { self.hit_key(x, y) } else { None };
                if msg == WM_LBUTTONDOWN {
                    // свёрнутые окна программы: картинку для джинна готовим уже на нажатии (genie.rs)
                    if let Some(t) = self.pressed_key.as_ref().and_then(|k| self.items.iter().find(|t| &t.key == k)) {
                        for h in t.here.iter().copied().chain(t.other.iter().map(|o| o.0)).take(2) {
                            crate::genie::prefetch(h);
                        }
                    }
                }
                if left {
                    // Левая кнопка может начать перетаскивание значка или разделителя.
                    self.press = self.pressed_key.clone().or(divider).map(|key| Press { key, x, y });
                }
                self.need_frame = true;
                Some(LRESULT(0))
            }
            WM_LBUTTONUP if self.drag.is_some() => {
                // бросок: программу не запускаем и не активируем
                let (x, y) = px();
                self.pressed_key = None;
                self.drag_release(sh, x, y);
                self.leave_if_outside();
                self.evaluate_hide(sh);
                Some(LRESULT(0))
            }
            WM_CAPTURECHANGED => {
                // захват забрал кто-то другой (или мы сами отпустили после броска: тогда перетаскивания уже нет)
                if self.drag.is_some() && lp.0 != self.hwnd.0 as isize {
                    self.cancel_drag(false);
                    self.leave_if_outside();
                    self.evaluate_hide(sh);
                }
                Some(LRESULT(0))
            }
            WM_KEYDOWN if wp.0 == VK_ESCAPE.0 as usize && self.drag.is_some() => {
                self.cancel_drag(true);
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == T_DRAGKEY => {
                // док без фокуса клавиатуры: Esc смотрим сами, пока тащат значок
                if self.drag.is_none() {
                    unsafe {
                        let _ = KillTimer(Some(self.hwnd), T_DRAGKEY);
                    }
                } else if unsafe { GetAsyncKeyState(VK_ESCAPE.0 as i32) } as u16 & 0x8000 != 0 {
                    self.cancel_drag(true);
                    self.leave_if_outside();
                    self.evaluate_hide(sh);
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                let (x, y) = px();
                let press = self.press.take();
                if let Some(k) = self.pressed_key.take() {
                    let stayed = press.is_some_and(|p| (x - p.x).hypot(y - p.y) <= DRAG_START_PX);
                    if stayed || self.hit_key(x, y).as_deref() == Some(k.as_str()) {
                        if let Some(i) = self.index_of(&k) {
                            self.activate_item(sh, i);
                        }
                    }
                } else if let Some(p) = press {
                    let stayed = (x - p.x).hypot(y - p.y) <= DRAG_START_PX;
                    if self.shown.target >= 0.5 && (stayed || self.hit_sep(x, y).as_deref() == Some(p.key.as_str())) {
                        if let Some(i) = self.index_of(&p.key) {
                            self.clear_hover_preview();
                            self.show_menu(sh, Some(i), x, Instant::now());
                        }
                    }
                }
                self.need_frame = true;
                Some(LRESULT(0))
            }
            WM_MBUTTONUP => {
                // средняя кнопка: новое окно
                let (x, y) = px();
                if let Some(k) = self.pressed_key.take() {
                    if self.hit_key(x, y).as_deref() == Some(k.as_str()) {
                        if let Some(i) = self.index_of(&k).filter(|i| self.items[*i].kind == Kind::App) {
                            winlist::launch(&self.items[i].path.clone(), "");
                            if sh.bounce { self.items[i].start_launch(Instant::now()); }
                        }
                    }
                }
                self.need_frame = true;
                Some(LRESULT(0))
            }
            WM_RBUTTONUP => {
                let started = Instant::now();
                let (x, y) = px();
                if self.shown.target < 0.5 {
                    return Some(LRESULT(0));
                }
                self.clear_hover_preview();
                self.need_frame = true;
                let hit = self.hit_sep(x, y).or_else(|| self.hit_key(x, y)).and_then(|k| self.index_of(&k));
                self.show_menu(sh, hit, x, started);
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == T_HIDE => {
                self.evaluate_hide(sh);
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == T_EDGE => {
                self.reveal_at_edge();
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == T_PREVIEW => {
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), T_PREVIEW);
                }
                if let (Some(k), Some((x, y))) = (self.preview_key.clone(), self.hover_cursor()) {
                    if self.hover_pos == Some((x, y)) || self.hit_key(x, y).as_deref() == Some(k.as_str()) {
                        self.show_preview(sh, &k);
                    }
                }
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == T_HOVER => {
                if self.hover_watch {
                    self.sample_hover(sh);
                }
                Some(LRESULT(0))
            }
            WM_APP_BACKDROP => {
                self.backdrop_arrived();
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == T_BACKDROP => {
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), T_BACKDROP);
                }
                self.backdrop_timer = false;
                self.backdrop_arrived();
                Some(LRESULT(0))
            }
            WM_APPBAR => {
                match wp.0 as u32 {
                    ABN_POSCHANGED => self.set_appbar_pos(sh),
                    ABN_FULLSCREENAPP => {
                        // полноэкранная игра/видео: проверим, на нашем ли экране
                        self.check_window_policy(sh);
                    }
                    _ => {}
                }
                Some(LRESULT(0))
            }
            WM_DISPLAYCHANGE | WM_DPICHANGED => {
                // мониторы поменялись: док и строку меню проще создать заново (чёлки пересоздаются сами)
                crate::request_restart();
                Some(LRESULT(0))
            }
            WM_DESTROY => Some(LRESULT(0)),
            _ => None,
        }
    }

    /// Значок по ключу в экранных координатах (по последнему кадру). Спрятан: полоска у края экрана под ним.
    fn icon_rect_of(&self, sh: &Shared, key: &str) -> Option<RECT> {
        let sl = self.slots.iter().find(|s| s.key == key)?;
        let gap = (sh.spacing * self.s).round();
        let (l, r) = (sl.l, (sl.r - gap).max(sl.l + 1.0));
        let mut wr = RECT::default();
        unsafe {
            GetWindowRect(self.hwnd, &mut wr).ok()?;
        }
        let (ox, oy) = (wr.left as f32, wr.top as f32);
        let (l, t, r, b) = if self.shown.value < 0.5 {
            let (cx, hw) = ((l + r) / 2.0, (r - l) * 0.25);
            (cx - hw, self.g.h as f32 - 3.0, cx + hw, self.g.h as f32)
        } else {
            (l, sl.top, r, sl.top + (r - l))
        };
        Some(RECT { left: (ox + l).round() as i32, top: (oy + t).round() as i32, right: (ox + r).round() as i32, bottom: (oy + b).round() as i32 })
    }

    /// Свёрнутое окно разворачиваем обратным джинном из значка (genie.rs), иначе как раньше.
    fn activate_win(&self, sh: &Shared, key: &str, h: isize) {
        // Игре (эксклюзивный полный экран) анимацию джинна не рисуем: снимок D3D-окна пустой, окно просто разворачиваем.
        if unsafe { IsIconic(HWND(h as *mut _)).as_bool() } && !winlist::is_game_window(HWND(h as *mut _)) {
            if let Some(r) = self.icon_rect_of(sh, key) {
                if crate::genie::restore(h, r) {
                    return;
                }
            }
        }
        defer(Deferred::Activate(h));
    }

    fn activate_item(&mut self, sh: &mut Shared, i: usize) {
        self.desktop_activation = None;
        unsafe {
            let _ = KillTimer(Some(self.hwnd), T_DESKTOP_ACTIVATE);
        }
        let t = &self.items[i];
        match t.kind {
            Kind::Trash => winlist::launch("shell:RecycleBinFolder", ""),
            Kind::Sep => {}
            Kind::App => {
                let windows = || t.here.iter().copied().chain(t.other.iter().map(|o| o.0));
                let actual = unsafe { GetForegroundWindow().0 as isize };
                let fg = if windows().any(|h| h == actual) { actual } else { winlist::foreground() };
                let minimized = self.last_minimized.filter(|&(h, _)| {
                    windows().any(|w| w == h) && unsafe { IsIconic(HWND(h as *mut _)).as_bool() }
                });
                // При двойном клике Windows уже могла передать фокус соседнему окну той же программы.
                let repeat = minimized.filter(|&(_, t)| t.elapsed() <= Duration::from_millis(unsafe { GetDoubleClickTime() } as u64));
                if let Some((h, _)) = repeat {
                    self.last_minimized = None;
                    self.activate_win(sh, &t.key, h);
                } else if windows().any(|h| h == fg) && !unsafe { IsIconic(HWND(fg as *mut _)).as_bool() } {
                    if winlist::is_game_window(HWND(fg as *mut _)) && winlist::covers_whole_monitor(HWND(fg as *mut _)) {
                        // Игра на весь экран уже активна: клик по её значку в доке её не сворачивает (джинн и сворачивание
                        // выбивают игру из полного экрана). Свернуть можно самой игрой или Alt+Tab.
                        self.last_minimized = None;
                    } else if crate::genie::cancel_minimize(fg) {
                        self.last_minimized = None;
                    } else {
                        self.last_minimized = Some((fg, Instant::now()));
                        defer(Deferred::Minimize(fg));
                    }
                } else if let Some(h) = minimized.map(|(h, _)| h).or_else(|| windows().next()) {
                    self.activate_win(sh, &t.key, h);
                } else if let Some(w) = winlist::list_other_desktops().into_iter().find(|w| win_matches(&t.key, w)) {
                    self.activate_on_other_desktop(w.hwnd, t.path.clone(), w.exe);
                } else {
                    let p = t.path.clone();
                    winlist::launch(&p, "");
                    if sh.bounce {
                        self.items[i].start_launch(Instant::now());
                    }
                }
            }
        }
        self.need_frame = true;
    }

    fn activate_on_other_desktop(&mut self, hwnd: isize, path: String, exe: String) {
        let h = HWND(hwnd as *mut _);
        unsafe {
            if IsWindow(Some(h)).as_bool() && !IsHungAppWindow(h).as_bool() {
                if IsIconic(h).as_bool() {
                    let _ = ShowWindowAsync(h, SW_RESTORE);
                }
                let _ = SetForegroundWindow(h);
                if SetTimer(Some(self.hwnd), T_DESKTOP_ACTIVATE, 250, None) != 0 {
                    self.desktop_activation = Some(DesktopActivation { hwnd: h, path, exe, tried_switch: false });
                    return;
                }
            }
        }
        winlist::launch_new_window(&path, &exe);
    }

    fn check_desktop_activation(&mut self) {
        let Some(mut activation) = self.desktop_activation.take() else { return };
        let h = activation.hwnd;
        unsafe {
            let _ = KillTimer(Some(self.hwnd), T_DESKTOP_ACTIVATE);
            if IsWindow(Some(h)).as_bool() && !IsHungAppWindow(h).as_bool() {
                // Активация чужого окна асинхронна: проверяем, на каком столе оно оказалось.
                if winlist::is_on_current_desktop(h) {
                    if winlist::foreground() != h.0 as isize {
                        defer(Deferred::Activate(h.0 as isize));
                    }
                    return;
                }
                if !activation.tried_switch {
                    SwitchToThisWindow(h, true);
                    if SetTimer(Some(self.hwnd), T_DESKTOP_ACTIVATE, 350, None) != 0 {
                        activation.tried_switch = true;
                        self.desktop_activation = Some(activation);
                        return;
                    }
                }
            }
        }
        winlist::launch_new_window(&activation.path, &activation.exe);
    }

    fn show_menu(&mut self, sh: &Shared, hit: Option<usize>, x: f32, started: Instant) {
        let item = |id: u32, text: String, glyph: char| MenuItem { id, text, glyph: Some(glyph), checked: false, danger: false, separator: false };
        let sep = || MenuItem { id: 0, text: String::new(), glyph: None, checked: false, danger: false, separator: true };
        let mut items = Vec::new();
        let mut jump = None;
        self.menu_key = hit.map(|i| self.items[i].key.clone());
        // подсказка не должна налезать на меню
        self.tip.snap(0.0);
        self.tip.set(0.0);
        match hit.map(|i| &self.items[i]) {
            Some(t) if t.kind == Kind::Trash => {
                items.push(item(MI_TRASH_OPEN, "Открыть".into(), '\u{E838}'));
                if sh.trash_full {
                    items.push(sep());
                    let mut e = item(MI_TRASH_EMPTY, "Очистить корзину…".into(), '\u{E74D}');
                    e.danger = true;
                    items.push(e);
                }
            }
            Some(t) if t.kind == Kind::App => {
                let aumid = sh.wins.iter().filter(|w| t.here.contains(&w.hwnd) || t.other.iter().any(|o| o.0 == w.hwnd)).find_map(|w| w.aumid.clone());
                let mut n = 0u32;
                self.menu_wins = t.here.iter().copied().chain(t.other.iter().map(|o| o.0)).collect();
                // Булавка отмечает окно с защитой от обычного закрытия из меню.
                let glyph = |h: isize| if crate::pins::is_pinned(h) { '\u{E718}' } else { '\u{E737}' };
                for h in t.here.iter() {
                    items.push(item(MI_WIN + n, menu_title(sh, *h), glyph(*h)));
                    n += 1;
                }
                for (h, scr) in t.other.iter() {
                    items.push(item(MI_WIN + n, format!("{} · экран {}", menu_title(sh, *h), scr), glyph(*h)));
                    n += 1;
                }
                let closable = t.here.iter().copied().chain(t.other.iter().map(|o| o.0)).filter(|h| !crate::pins::is_pinned(*h)).count();
                if n > 0 {
                    items.push(sep());
                }
                let actions_start = items.len();
                if n > 0 {
                    let acts = crate::appactions::dock_items(&t.path, &["Новое окно".into()]);
                    if !acts.is_empty() {
                        for (id, a) in acts {
                            items.push(item(id, a.label.to_string(), a.glyph));
                        }
                        items.push(sep());
                    }
                }
                let actions = actions_start..items.len();
                items.push(item(MI_NEW, if n > 0 { "Новое окно".into() } else { "Открыть".into() }, '\u{E710}'));
                if t.pinned {
                    // Finder из дока не убирается, как в macOS
                    if t.key != EXPLORER {
                        items.push(item(MI_UNPIN, "Убрать из Дока".into(), '\u{E77A}'));
                    }
                    items.push(item(MI_ADD_SEP_AFTER, "Добавить разделитель после".into(), '\u{E76F}'));
                } else {
                    items.push(item(MI_PIN, "Оставить в Доке".into(), '\u{E718}'));
                }
                let reveal = (items.len(), item(MI_REVEAL, "Показать в Проводнике".into(), '\u{E838}'));
                items.push(item(MI_ICON, "Изменить иконку…".into(), '\u{E8B9}'));
                if n > 0 {
                    items.push(sep());
                }
                if closable > 0 {
                    let text = match (closable, closable < n as usize) {
                        (1, false) => "Закрыть",
                        (_, false) => "Закрыть все окна",
                        (1, true) => "Закрыть незакреплённое окно",
                        (_, true) => "Закрыть незакреплённые окна",
                    };
                    let mut c = item(MI_CLOSE_ALL, text.into(), '\u{E711}');
                    c.danger = true;
                    items.push(c);
                }
                if closable < n as usize {
                    let text = if n == 1 { "Открепить и закрыть окно" } else { "Открепить и закрыть все окна" };
                    let mut c = item(MI_UNPIN_CLOSE_ALL, text.into(), '\u{E711}');
                    c.danger = true;
                    items.push(c);
                }
                jump = Some(menu::DockJump {
                    path: t.path.clone(),
                    aumid,
                    max_rows: crate::jumplist::fit_rows(self.s).saturating_sub(items.len() + 2),
                    actions,
                    reveal,
                });
            }
            divider => {
                for (i, (v, name)) in SIZES.iter().enumerate() {
                    let mut it = item(MI_SIZE + i as u32, name.to_string(), '\u{E8B9}');
                    it.checked = (sh.size - v).abs() < 0.5;
                    items.push(it);
                }
                items.push(sep());
                let mut m = item(MI_MAG, "Увеличение под курсором".into(), '\u{E8A3}');
                m.checked = sh.mag_on;
                items.push(m);
                let mut ah = item(MI_AUTOHIDE, "Скрывать Док автоматически".into(), '\u{E70D}');
                ah.checked = sh.hide_mode != HideMode::Always;
                items.push(ah);
                let mut r = item(MI_RESERVE, "Не перекрывать окна".into(), '\u{E73F}');
                r.checked = sh.reserve;
                items.push(r);
                let mut tb = item(MI_TASKBAR, "Прятать панель задач Windows".into(), '\u{E75B}');
                tb.checked = sh.hide_taskbar;
                items.push(tb);
                let mut v = item(MI_VISIBLE, "Видно на скриншотах".into(), '\u{E722}');
                v.checked = sh.visible_mode;
                items.push(v);
                items.push(sep());
                items.push(item(MI_ADD_SEP, "Добавить разделитель".into(), '\u{E76F}'));
                let mut lk = item(MI_LOCK, "Закрепить порядок значков".into(), '\u{E72E}');
                lk.checked = sh.lock_icons;
                items.push(lk);
                items.push(item(MI_SETTINGS, "Настройки дока…".into(), '\u{E713}'));
                items.push(item(MI_CHECK_UPDATES, "Проверить обновления…".into(), '\u{E72C}'));
                items.push(sep());
                let mut ex = item(MI_EXIT, "Выйти из AquaShell".into(), '\u{E7E8}');
                ex.danger = true;
                items.push(ex);
                if divider.is_some() {
                    items.push(sep());
                    let mut remove = item(MI_DEL_SEP, "Удалить разделитель".into(), '\u{E738}');
                    remove.danger = true;
                    items.push(remove);
                }
            }
        }
        let mut wr = RECT::default();
        unsafe {
            let _ = GetWindowRect(self.hwnd, &mut wr);
        }
        let mx = wr.left + x.round() as i32;
        // над увеличенными значками (увеличение ещё может расти, когда меню уже открыто)
        let mag = if sh.mag_on { sh.mag } else { sh.size };
        let top = (self.panel.3 - (10.0 + mag) * self.s).min(self.slots.iter().map(|s| s.top).fold(self.panel.1, f32::min));
        let my = wr.top + (top - 10.0 * self.s).round() as i32;
        menu::show_dock(self.hwnd, mx, my, items, self.s, sh.visible_mode, jump, started);
    }
}

fn cached_title(sh: &Shared, hwnd: isize) -> &str {
    sh.wins.iter().find(|w| w.hwnd == hwnd)
        .map(|w| w.title.as_str()).filter(|title| !title.is_empty()).unwrap_or("Окно")
}

fn menu_title(sh: &Shared, hwnd: isize) -> String {
    let title = cached_title(sh, hwnd);
    if title.chars().count() > 48 {
        title.chars().take(46).collect::<String>() + "…"
    } else {
        title.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::{GUID, HSTRING};
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

    fn ent(key: &str, pinned: bool, id: u32) -> Ent {
        let path = if key.starts_with("sep") { SEP_PATH.to_string() } else { key.to_string() };
        Ent { key: key.to_string(), path, pinned, id, after_running: None }
    }

    /// Finder, a, разделитель, b закреплены; r1, r2 запущены.
    fn row() -> Vec<Ent> {
        vec![ent(EXPLORER, true, 1), ent("c:\\a.exe", true, 2), ent("sep:3", true, 3), ent("c:\\b.exe", true, 4), ent("c:\\r1.exe", false, 0), ent("c:\\r2.exe", false, 0)]
    }

    fn keys(v: &[Ent]) -> Vec<String> {
        v.iter().map(|e| format!("{}{}", if e.pinned { "+" } else { "-" }, e.key.trim_start_matches("c:\\").trim_end_matches(".exe"))).collect()
    }

    #[test]
    fn dock_drag_plan_move() {
        let r = row();
        // закреплённый a: с 1 на 3 (после b)
        let m = plan_move(&r, 1, 3).expect("перенос");
        assert_eq!(keys(&m), ["+windows\\explorer", "+sep:3", "+b", "+a", "-r1", "-r2"]);
        // закреплённый не уходит в запущенные: место ограничено концом закреплённых
        assert_eq!(plan_move(&r, 1, 5), Some(m.clone()));
        // При переносе влево первый запущенный остаётся на своём месте.
        assert_eq!(plan_move(&r, 4, 1), None);
        // Второй запущенный может стать первым среди запущенных.
        let m = plan_move(&r, 5, 4).expect("граница");
        assert_eq!(keys(&m), ["+windows\\explorer", "+a", "+sep:3", "+b", "-r2", "-r1"]);
        assert_eq!(plan_move(&r, 5, 0), Some(m.clone()));
        assert_eq!(plan_move(&r, 4, 5), Some(m.clone()));
        assert_eq!(pins_from(&m).iter().map(|p| p.id).collect::<Vec<_>>(), [1, 2, 3, 4]);
        // на то же место: ничего не меняется (первый запущенный не закрепляется случайно)
        assert_eq!(plan_move(&r, 4, 4), None);
        assert_eq!(plan_move(&r, 1, 1), None);
        assert_eq!(plan_move(&r, 9, 0), None);
        // разделитель в начало, номер сохраняется
        let m = plan_move(&r, 2, 0).expect("разделитель");
        assert_eq!(keys(&m), ["+sep:3", "+windows\\explorer", "+a", "+b", "-r1", "-r2"]);
        let pins = pins_from(&m);
        assert_eq!(pins.iter().map(|p| (p.path.as_str(), p.id)).collect::<Vec<_>>(), [(SEP_PATH, 3), (EXPLORER, 1), ("c:\\a.exe", 2), ("c:\\b.exe", 4)]);
    }

    #[test]
    fn dock_drag_separator_among_running() {
        let r = row();
        let moved = plan_move(&r, 2, 4).expect("разделитель перед r2");
        assert_eq!(keys(&moved), ["+windows\\explorer", "+a", "+b", "-r1", "+sep:3", "-r2"]);
        let pins = pins_from(&moved);
        assert_eq!(pins.len(), 4);
        assert_eq!((pins[3].id, pins[3].after_running), (3, Some(1)));
        let restored = parse_pins(&pins_text(&pins));
        assert_eq!((restored[3].path.as_str(), restored[3].running_position(true)), (SEP_PATH, Some(1)));

        let pinned_move = plan_move(&moved, 1, 4).expect("закреплённый до запущенных");
        assert_eq!(keys(&pinned_move), ["+windows\\explorer", "+b", "+a", "-r1", "+sep:3", "-r2"]);
        let inserted = plan_insert(&moved, 5, &["c:\\z.exe".into()]);
        assert_eq!(keys(&inserted), ["+windows\\explorer", "+a", "+b", "+z", "-r1", "+sep:3", "-r2"]);

        let moved = plan_move(&moved, 3, 4).expect("r1 за разделитель");
        assert_eq!(keys(&moved), ["+windows\\explorer", "+a", "+b", "+sep:3", "-r1", "-r2"]);
        let restored = parse_pins(&pins_text(&pins_from(&moved)));
        assert_eq!(restored[3].running_position(true), Some(0));

        let moved = plan_move(&r, 2, 5).expect("разделитель перед корзиной");
        let reordered = plan_move(&moved, 3, 5).expect("запущенный перед разделителем");
        assert_eq!(keys(&reordered), ["+windows\\explorer", "+a", "+b", "-r2", "-r1", "+sep:3"]);
        let restored = parse_pins(&pins_text(&pins_from(&reordered)));
        assert_eq!(restored[3].after_running, None);
        assert_eq!(restored[3].running_position(true), Some(usize::MAX));

        // Существующий файл без метаданных различает внутренний и завершающий разделители.
        let legacy = parse_pins("c:\\a.exe\n---\nc:\\b.exe\n---\n");
        let end = pinned_paths_end(&legacy);
        assert_eq!(legacy[1].running_position(1 >= end), None);
        assert_eq!(legacy[3].running_position(3 >= end), Some(usize::MAX));
    }

    #[test]
    fn dock_drag_plan_remove() {
        let r = row();
        // закреплённая программа откреплена
        assert_eq!(keys(&plan_remove(&r, 1).expect("открепить")), ["+windows\\explorer", "+sep:3", "+b", "-r1", "-r2"]);
        // разделитель удалён
        assert_eq!(keys(&plan_remove(&r, 2).expect("разделитель")), ["+windows\\explorer", "+a", "+b", "-r1", "-r2"]);
        // Finder и незакреплённые не убираются
        assert_eq!(plan_remove(&r, 0), None);
        assert_eq!(plan_remove(&r, 4), None);
        assert_eq!(plan_remove(&r, 99), None);
    }

    #[test]
    fn dock_drag_trash_and_lock() {
        // корзину не тащат и не убирают никогда
        assert!(!can_drag(Kind::Trash, false));
        assert!(!can_remove(Kind::Trash, "trash", true));
        // блокировка выключает перетаскивание всего
        assert!(!can_drag(Kind::App, true) && !can_drag(Kind::Sep, true));
        assert!(can_drag(Kind::App, false) && can_drag(Kind::Sep, false));
        assert!(can_remove(Kind::Sep, "sep:3", true));
        assert!(!can_remove(Kind::App, EXPLORER, true));
        assert!(!can_remove(Kind::App, "c:\\r1.exe", false));
        // в корзину только перемещение: источник без MOVE в корзину не бросить
        assert_eq!(drop_effect(&ExtTarget::Trash, DROPEFFECT_COPY.0 | DROPEFFECT_LINK.0), 0);
        assert_eq!(drop_effect(&ExtTarget::Trash, DROPEFFECT_COPY.0 | DROPEFFECT_MOVE.0), DROPEFFECT_MOVE.0);
        assert_eq!(drop_effect(&ExtTarget::Insert(0), DROPEFFECT_COPY.0 | DROPEFFECT_MOVE.0 | DROPEFFECT_LINK.0), DROPEFFECT_LINK.0);
        assert_eq!(drop_effect(&ExtTarget::Insert(0), DROPEFFECT_COPY.0 | DROPEFFECT_MOVE.0), DROPEFFECT_COPY.0);
        assert_eq!(drop_effect(&ExtTarget::Open("x".into()), DROPEFFECT_COPY.0 | DROPEFFECT_LINK.0), DROPEFFECT_COPY.0);
        assert_eq!(drop_effect(&ExtTarget::None, 7), 0);
    }

    #[test]
    fn dock_drag_plan_insert() {
        let r = row();
        // новый exe закрепляется на месте вставки
        let m = plan_insert(&r, 1, &["C:\\New\\App.exe".to_string()]);
        assert_eq!(keys(&m), ["+windows\\explorer", "+new\\app", "+a", "+sep:3", "+b", "-r1", "-r2"]);
        assert_eq!(m[1].path, "C:\\New\\App.exe");
        assert_ne!(pins_from(&m)[1].id, 0);
        // место дальше закреплённых обрезается до их конца
        let m = plan_insert(&r, 9, &["c:\\z.exe".to_string()]);
        assert_eq!(keys(&m)[4], "+z");
        // уже закреплённый переезжает, номер сохраняется
        let m = plan_insert(&r, 0, &["C:\\B.exe".to_string()]);
        assert_eq!(keys(&m), ["+b", "+windows\\explorer", "+a", "+sep:3", "-r1", "-r2"]);
        assert_eq!(m[0].id, 4);
        // запущенный незакреплённый становится закреплённым, несколько файлов по порядку
        let m = plan_insert(&r, 2, &["c:\\r2.exe".to_string(), "D:\\Папка".to_string()]);
        assert_eq!(keys(&m), ["+windows\\explorer", "+a", "+r2", "+d:\\папка", "+sep:3", "+b", "-r1"]);
        // При пустом ряде запущенных последний разделитель остаётся за новым закреплением.
        let r = [ent(EXPLORER, true, 1), ent("sep:3", true, 3)];
        let m = plan_insert(&r, 2, &["c:\\z.exe".into()]);
        assert_eq!(keys(&m), ["+windows\\explorer", "+z", "+sep:3"]);
    }

    #[test]
    fn dock_drag_nearest_insert() {
        // ряд: 4 значка по 48 и разделитель (14), затем общий разделитель и корзина
        let w = [48.0, 48.0, 14.0, 48.0, 48.0, 14.0, 48.0];
        let movable = [0, 1, 2, 3, 4];
        let (cx, gap, gw) = (500.0, 6.0, 48.0);
        let at = |x: f32, max_j: usize| nearest_insert(&w, &movable, 5, cx, gap, gw, x, max_j);
        assert_eq!(at(0.0, 5), 0);
        assert_eq!(at(2000.0, 5), 5);
        assert_eq!(at(2000.0, 3), 3);
        // центры промежутков: total = 268 + 48 - 6 = 310, left0 = 345; g_j = 345 + acc + 21
        assert_eq!(at(366.0, 5), 0);
        assert_eq!(at(414.0, 5), 1);
        assert_eq!(at(462.0, 5), 2);
        assert_eq!(at(476.0, 5), 3);
        assert_eq!(at(524.0, 5), 4);
        assert_eq!(at(572.0, 5), 5);
        // посередине между двумя центрами выбирается ближайший
        assert_eq!(at(400.0, 5), 1);
        assert_eq!(at(380.0, 5), 0);
    }

    #[test]
    fn dock_drag_quote_args() {
        assert_eq!(quote_args(&["C:\\a b\\c.txt".to_string(), "D:\\".to_string()]), "\"C:\\a b\\c.txt\" \"D:\\\\\"");
        assert!(is_app_path("C:\\X\\Y.EXE") && is_app_path("c:\\l.lnk") && !is_app_path("c:\\t.txt"));
    }

    #[test]
    fn dock_badge_parse() {
        // префикс "(N) ": Discord и подобные
        assert_eq!(parse_badge("(2) Discord | #общий | Сервер", "discord"), 2);
        assert_eq!(parse_badge("(12+) Discord", "discord"), 12);
        // суффикс "Имя (N)": только если перед ним имя программы
        assert_eq!(parse_badge("Telegram (5)", "telegram"), 5);
        assert_eq!(parse_badge("Telegram Desktop (31)", "telegram"), 31);
        assert_eq!(parse_badge("(123) Happ", "happ"), 0);
        assert_eq!(parse_badge("Happ (123)", "happ"), 0);
        assert_eq!(parse_badge("Telegram Desktop Beta (4)", "telegram"), 0);
        assert_eq!(parse_badge("Telegram (5++)", "telegram"), 0);
        assert_eq!(parse_badge("Telegram (5%)", "telegram"), 0);
        assert_eq!(parse_badge("(3) Discordant", "discord"), 0);
        assert_eq!(parse_badge("Фильм (2019)", "mpc-hc64"), 0);
        assert_eq!(parse_badge("Отчёт (3)", "winword"), 0);
        // без числа, мусор, ноль
        assert_eq!(parse_badge("Discord", "discord"), 0);
        assert_eq!(parse_badge("• Discord | #общий", "discord"), 0);
        assert_eq!(parse_badge("(0) Discord", "discord"), 0);
        assert_eq!(parse_badge("(abc) Discord", "discord"), 0);
        assert_eq!(parse_badge("(3)", "discord"), 0);
        // браузеры: число в заголовке это вкладка
        assert_eq!(parse_badge("(3) YouTube - Яндекс Браузер", "browser"), 0);
        assert_eq!(parse_badge("(1) Входящие - Google Chrome", "chrome"), 0);
        assert_eq!(badge_text(7), "7");
        assert_eq!(badge_text(140), "99+");
    }

    #[test]
    fn dock_bounce_curve() {
        // три прыжка «обрати внимание»: каждый ниже прошлого, потом конец
        let (n, h) = (3, 0.55);
        assert_eq!(jump_lift(0.0, n, h), Some(0.0));
        let mut peaks = Vec::new();
        let mut cur = 0.0f32;
        let mut rising = true;
        let mut t = 0.0;
        let mut end = None;
        while t < 3.0 {
            match jump_lift(t, n, h) {
                Some(v) => {
                    if rising && v < cur {
                        peaks.push(cur);
                        rising = false;
                    } else if !rising && v > cur {
                        rising = true;
                    }
                    cur = v;
                }
                None => {
                    end = Some(t);
                    break;
                }
            }
            t += 0.002;
        }
        assert_eq!(peaks.len(), 3, "три прыжка: {peaks:?}");
        assert!((peaks[0] - h).abs() < 0.01, "первый в полную высоту");
        assert!(peaks[1] < peaks[0] * 0.7 && peaks[2] < peaks[1] * 0.7, "затухают: {peaks:?}");
        let end = end.expect("прыжки кончаются");
        assert!(end > 1.47 && end < 1.52, "длятся около 1.49 с: {end}");
        // один прыжок от бейджа
        assert!(jump_lift(0.31, 1, 0.32).unwrap() > 0.3);
        assert!(jump_lift(0.63, 1, 0.32).is_none());
    }

    #[test]
    fn dock_reserve_watch_restart_and_lost_rectangle() {
        let mut w = ReserveWatch::default();
        let now = Instant::now();
        assert!(!w.repair_due(true, false, 768, 712, now));
        assert!(w.repair_due(true, false, 768, 712, now + Duration::from_secs(1)));
        assert!(!w.repair_due(true, true, 712, 712, now + Duration::from_secs(2)));
        assert!(!w.repair_due(true, true, 768, 712, now + Duration::from_secs(3)));
        assert!(w.repair_due(true, true, 768, 712, now + Duration::from_secs(4)));
    }

    #[test]
    fn dock_reserve_watch_noop_off_foreign_bar_and_monitor_isolation() {
        let (mut a, mut b) = (ReserveWatch::default(), ReserveWatch::default());
        let t = Instant::now();
        for sec in 0..15 {
            let at = t + Duration::from_secs(sec);
            assert!(!a.repair_due(false, false, 768, 712, at));
            assert!(!b.repair_due(true, true, 850, 863, at));
        }
        assert!(!a.repair_due(true, true, 768, 712, t));
        assert!(a.repair_due(true, true, 768, 712, t));
        assert!(!a.repair_due(true, true, 768, 712, t));
        assert!(!b.repair_due(true, true, 863, 863, t));
    }

    #[test]
    fn dock_reserve_height() {
        assert_eq!(reserve_logical(42.0, None), 58.0);
        assert_eq!(reserve_logical(52.0, None), 68.0);
        assert_eq!(reserve_logical(42.0, Some(50.0)), 50.0);
        assert_eq!(reserve_logical(42.0, Some(120.0)), 120.0);
        assert_eq!(reserve_logical(42.0, Some(500.0)), 160.0);
    }

    #[test]
    fn dock_taskbar_marker() {
        let t = tb_marker_text(4242, 3);
        assert_eq!(tb_marker_parse(&t), Some((4242, 3)));
        assert_eq!(tb_marker_parse("pid=1\n"), None);
        assert_eq!(tb_marker_parse("мусор"), None);
        assert!(!t.contains('\u{2014}'));
    }

    // ---------------- кадры в PNG ----------------

    fn read_back(g: &Gfx) -> Vec<u8> {
        unsafe {
            let mut td = D3D11_TEXTURE2D_DESC::default();
            g.backbuf.GetDesc(&mut td);
            let sd = D3D11_TEXTURE2D_DESC { Usage: D3D11_USAGE_STAGING, BindFlags: 0, CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32, MiscFlags: 0, ..td };
            let mut st = None;
            g.d3d.CreateTexture2D(&sd, None, Some(&mut st)).expect("staging");
            let st = st.expect("staging");
            g.ctx.CopyResource(&st, &g.backbuf);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            g.ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m)).expect("map");
            let row = (td.Width * 4) as usize;
            let mut out = vec![0u8; row * td.Height as usize];
            for y in 0..td.Height as usize {
                let src = std::slice::from_raw_parts((m.pData as *const u8).add(y * m.RowPitch as usize), row);
                out[y * row..(y + 1) * row].copy_from_slice(src);
            }
            g.ctx.Unmap(&st, 0);
            out
        }
    }

    /// PNG на тёмно-сером фоне (прозрачное окно дока иначе не видно).
    fn save_png(px: &[u8], w: u32, h: u32, path: &str) {
        let mut out = px.to_vec();
        for p in out.chunks_exact_mut(4) {
            let a = p[3] as f32 / 255.0;
            let bg = [52.0, 58.0, 70.0];
            for c in 0..3 {
                p[c] = (p[c] as f32 + bg[c] * (1.0 - a)).round().clamp(0.0, 255.0) as u8;
            }
            p[3] = 255;
        }
        unsafe {
            let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).expect("wic");
            let stream = wic.CreateStream().expect("stream");
            stream.InitializeFromFilename(&HSTRING::from(path), GENERIC_WRITE.0).expect("файл превью");
            let enc = wic.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null()).expect("png");
            enc.Initialize(&stream, WICBitmapEncoderNoCache).expect("enc init");
            let mut frame = None;
            let mut bag = None;
            enc.CreateNewFrame(&mut frame, &mut bag).expect("frame");
            let frame = frame.expect("frame");
            frame.Initialize(bag.as_ref()).expect("frame init");
            frame.SetSize(w, h).expect("size");
            let mut fmt: GUID = GUID_WICPixelFormat32bppBGRA;
            frame.SetPixelFormat(&mut fmt).expect("fmt");
            frame.WritePixels(h, w * 4, &out).expect("write");
            frame.Commit().expect("commit");
            enc.Commit().expect("commit");
        }
    }

    fn test_shared() -> Shared {
        Shared {
            pins: Vec::new(),
            wins: Vec::new(),
            fg: 0,
            icons: HashMap::new(),
            theme_gen: 0,
            names: HashMap::new(),
            monitors: Vec::new(),
            size: 48.0,
            mag: 80.0,
            mag_on: true,
            visible_mode: true,
            reserve: false,
            icon_px: 128,
            trash_full: false,
            hide_taskbar: false,
            reserve_px: None,
            house: 0,
            run_order: Vec::new(),
            force_visible: true,
            hide_mode: HideMode::Always,
            hide_fade: false,
            hide_delay: DEFAULT_HIDE_DELAY_MS,
            spacing: 6.0,
            margin: DEFAULT_MARGIN,
            labels: true,
            bounce: true,
            dots: true,
            show_running: true,
            liquid_on: true,
            preview_on: false,
            preview_delay: crate::preview::DEFAULT_DELAY_MS,
            lock_icons: false,
            square_icons: false,
            _watcher: None,
        }
    }

    #[test]
    fn dock_icon_identity() {
        let sh = test_shared();
        let path = "c:\\app\\electron.exe";
        let mut win = AppWindow { hwnd: 11, title: String::new(), exe: path.into(), aumid: None, monitor: 0, minimized: false };
        assert!(!win_matches("c:\\other\\electron.exe", &win));
        let first = sh.icon_key(path, path, Some(&win));
        assert!(matches!(first.source, IconSource::Window(11)));
        win.hwnd = 12;
        assert!(first != sh.icon_key(path, path, Some(&win)));
        win.aumid = Some("Example.App_123456789abcd!App".into());
        assert!(matches!(sh.icon_key(path, path, Some(&win)).source, IconSource::Package(_)));
    }

    #[test]
    fn dock_notification_identity_and_cooldown() {
        let path = r"c:\discord\discord.exe";
        assert_eq!(sender_rank("com.squirrel.Discord.Discord", "Discord", path, path, "Discord", &[]), 2);
        assert_eq!(sender_rank("com.squirrel.Discord.Discord", "Discord", path, path, "Discord", &["com.squirrel.Discord.Discord"]), 4);
        assert_eq!(sender_rank(r"C:\other\Discord.exe", "Discord", path, path, "Discord", &[]), 0);
        assert_eq!(sender_rank("NotifyIconGeneratedAumid_125990", "Discord", path, path, "Discord", &[]), 1);
        assert_eq!(sender_rank("Microsoft.WindowsMail_123456789abcd!App", "Mail", "aumid:microsoft.windowsmail_123456789abcd!app", "shell:AppsFolder\\microsoft.windowsmail_123456789abcd!app", "Mail", &[]), 4);
        assert_eq!(sender_rank("Foreign.App_123456789abcd!App", "Mail", path, path, "Mail", &[]), 0);
        assert_eq!(sender_rank("", "Mail", "c:\\gmail.exe", "c:\\gmail.exe", "Gmail", &[]), 0);
        assert_eq!(unique_sender_index([(0,1),(1,1)].into_iter()), None);
        assert_eq!(unique_sender_index([(0,1),(1,1),(2,4)].into_iter()), Some(2));
        let now=Instant::now();
        let mut item=Item::new(path,Kind::App,path,"Discord",true,Spring::unit(1.0,0.3,1.0));
        assert!(item.request_attention(now, TOAST_JUMPS, TOAST_HEIGHT));
        assert!(!item.request_attention(now + Duration::from_millis(100), 3, 0.8));
        item.jump=None;
        assert!(!item.request_attention(now + Duration::from_secs(2), TOAST_JUMPS, TOAST_HEIGHT));
        assert!(item.request_attention(now + Duration::from_secs(3), TOAST_JUMPS, TOAST_HEIGHT));
        item.start_launch(now + Duration::from_secs(4));
        assert!(item.jump.is_none());
        assert!(!item.request_attention(now + Duration::from_secs(5), TOAST_JUMPS, TOAST_HEIGHT));
        assert!(jump_lift(0.31, LAUNCH_JUMPS, LAUNCH_HEIGHT).unwrap() >= 0.84);
        assert!(jump_lift(0.31, TOAST_JUMPS, TOAST_HEIGHT).unwrap() >= 0.79);
        assert!(jump_lift(0.86, TOAST_JUMPS, TOAST_HEIGHT).unwrap() < TOAST_HEIGHT);
        assert!(jump_lift(1.0, TOAST_JUMPS, TOAST_HEIGHT).is_some());
        assert!(jump_lift(1.12, TOAST_JUMPS, TOAST_HEIGHT).is_none());
        assert!(jump_lift(1.0, LAUNCH_JUMPS, LAUNCH_HEIGHT).is_some());
        assert!(jump_lift(1.12, LAUNCH_JUMPS, LAUNCH_HEIGHT).is_none());
    }

    #[test]
    fn dock_run_dot() {
        let mut item = Item::new("app", Kind::App, "", "", true, Spring::unit(1.0, 0.3, 1.0));
        assert!(item.run_dot.settled());
        item.set_run_dot(true);
        let mut peak: f32 = 0.0;
        for _ in 0..60 {
            item.run_dot.step(1.0 / 60.0);
            peak = peak.max(item.run_dot.value);
        }
        assert!(peak > 1.0);
        assert!(item.run_dot.settled());
        item.set_run_dot(false);
        for _ in 0..60 {
            item.run_dot.step(1.0 / 60.0);
            assert!(item.run_dot.value >= 0.0);
        }
        assert_eq!(item.run_dot.value, 0.0);
        assert!(item.run_dot.settled());
    }

    /// Значок-заглушка: скруглённый квадрат с вертикальным градиентом (premultiplied BGRA).
    fn fake_icon(r: f32, g: f32, b: f32) -> icons::Icon {
        let n = 96u32;
        let mut px = vec![0u8; (n * n * 4) as usize];
        let rad = n as f32 * 0.22;
        for y in 0..n {
            for x in 0..n {
                let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
                let dx = (rad - fx).max(fx - (n as f32 - rad)).max(0.0);
                let dy = (rad - fy).max(fy - (n as f32 - rad)).max(0.0);
                let a = (rad - (dx * dx + dy * dy).sqrt() + 0.5).clamp(0.0, 1.0);
                let k = 1.15 - 0.4 * fy / n as f32;
                let i = ((y * n + x) * 4) as usize;
                px[i] = ((b * k).min(1.0) * a * 255.0) as u8;
                px[i + 1] = ((g * k).min(1.0) * a * 255.0) as u8;
                px[i + 2] = ((r * k).min(1.0) * a * 255.0) as u8;
                px[i + 3] = (a * 255.0) as u8;
            }
        }
        icons::Icon { w: n, h: n, pixels: px }
    }

    /// Пружины до конца (как кадры по 1/60 с), затем два одинаковых кадра (во flip-модели буферов два).
    fn settle(d: &mut Dock, sh: &Shared, steps: usize) {
        for _ in 0..steps {
            let dt = 1.0 / 60.0;
            for sp in [&mut d.mag, &mut d.liquid, &mut d.tip, &mut d.shown, &mut d.fx, &mut d.fy, &mut d.flift, &mut d.frm] {
                sp.step(dt);
            }
            for t in d.items.iter_mut() {
                t.appear.step(dt);
                t.hole.step(dt);
                t.pre.step(dt);
                t.hl.step(dt);
                t.run_dot.step(dt);
            }
            if d.drag.is_some() {
                d.update_drag_targets();
            }
            d.step_land(sh);
        }
        d.render(sh);
        d.render(sh);
    }

    fn alpha_at(px: &[u8], w: u32, x: f32, y: f32) -> u8 {
        px[((y.round() as u32 * w + x.round() as u32) * 4 + 3) as usize]
    }

    /// Скрытое окно дока, перетаскивание по шагам, кадры в PNG (окно не показывается, мышь не трогаем).
    #[test]
    fn dock_drag_png() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let hinst: HINSTANCE = GetModuleHandleW(None).expect("module").into();
            register_class(hinst);
            let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            let _ = GetMonitorInfoW(hmon, &mut mi);
            let mut mon = mi.rcMonitor;
            mon.right = mon.left + 1000;
            let mut sh = test_shared();
            let mut d = Dock::new(hinst, hmon.0 as isize, mon, 1, &sh).expect("док");
            assert!(!IsWindowVisible(d.hwnd).as_bool());
            let s = d.s;
            let b = sh.size * s;
            let colors = [(0.25, 0.55, 1.0), (1.0, 0.45, 0.2), (0.3, 0.85, 0.45), (0.85, 0.3, 0.8), (1.0, 0.8, 0.2)];
            let names = ["c:\\windows\\explorer.exe", "c:\\a.exe", "sep:7", "c:\\b.exe", "c:\\c.exe", "c:\\run.exe"];
            let mut ci = 0;
            for k in names {
                let mut it = if k.starts_with("sep:") {
                    Item::new(k, Kind::Sep, SEP_PATH, "", true, Spring::unit(1.0, 0.3, 1.0))
                } else {
                    let mut it = Item::new(k, Kind::App, k, &exe_stem(k), k != "c:\\run.exe", Spring::unit(1.0, 0.3, 1.0));
                    let (r, g, bl) = colors[ci % colors.len()];
                    ci += 1;
                    it.bmp = d.make_bitmap(&fake_icon(r, g, bl));
                    it
                };
                if k == "c:\\run.exe" {
                    it.here.push(1);
                }
                d.items.push(it);
            }
            let mut tr = Item::new("trash", Kind::Trash, "shell:RecycleBinFolder", "Корзина", true, Spring::unit(1.0, 0.3, 1.0));
            tr.bmp = d.make_bitmap(&fake_icon(0.75, 0.78, 0.82));
            d.items.push(tr);
            sh.pins = [names[0], "c:\\a.exe", SEP_PATH, "c:\\b.exe", "c:\\c.exe"].into_iter().zip([1, 2, 7, 3, 4])
                .map(|(path, id)| Pin { path: path.into(), id, after_running: None }).collect();
            let dir = format!("{}\\png", env!("CARGO_MANIFEST_DIR"));
            let _ = std::fs::create_dir_all(&dir);
            let (w, h) = (d.g.w, d.g.h);
            let shot = |d: &Dock, name: &str| {
                let px = read_back(&d.g);
                save_png(&px, w, h, &format!("{dir}\\{name}"));
                px
            };
            // 1. покой
            settle(&mut d, &sh, 10);
            let rest_w = d.panel.2 - d.panel.0;
            let _ = shot(&d, "drag_0_rest.png");
            // ряд для логики совпадает с экраном
            assert_eq!(d.ents(&sh).iter().map(|e| e.key.as_str()).collect::<Vec<_>>(), &names[..]);
            assert_eq!(d.ents(&sh)[2].id, 7);
            assert_eq!(d.ents(&sh)[1].id, 2);
            // 2. нажали на «a» и повели вправо, за «c»
            let sl = d.slots.iter().find(|s| s.key == "c:\\a.exe").map(|s| (s.l, s.r, s.top, s.bottom)).expect("слот a");
            let (px0, py0) = ((sl.0 + sl.1) / 2.0 - 3.0, sl.3 - 10.0 * s - b / 2.0);
            d.press = Some(Press { key: "c:\\a.exe".into(), x: px0, y: py0 });
            assert!(d.start_drag(&sh, px0 + 6.0, py0));
            let c_sl = d.slots.iter().find(|s| s.key == "c:\\c.exe").map(|s| (s.l + s.r) / 2.0).expect("слот c");
            d.drag_move(&sh, c_sl + b * 0.45, py0 - 6.0);
            settle(&mut d, &sh, 60);
            let dr = d.drag.as_ref().expect("тащим");
            assert!(!dr.out);
            // ряд без «a»: Finder, разделитель, b, c, run; вставка после c (закреплённое дальше конца закреплённых не уходит)
            assert_eq!(dr.insert, 4);
            let a = d.index_of("c:\\a.exe").unwrap();
            assert!(d.items[a].hole.value < 0.02, "место «a» схлопнулось");
            let run = d.index_of("c:\\run.exe").unwrap();
            assert!(d.items[run].pre.value > 0.98, "место открылось перед run");
            assert!((d.panel.2 - d.panel.0 - rest_w).abs() < 2.0, "ширина дока та же: {} против {rest_w}", d.panel.2 - d.panel.0);
            let px = shot(&d, "drag_1_moving.png");
            assert!(alpha_at(&px, w, d.fx.value, d.fy.value - 8.0 * s) > 200, "поднятый значок нарисован под курсором");
            // окно не режет летящий значок
            unsafe {
                let rgn=CreateRectRgn(0,0,0,0); assert!(!rgn.is_invalid());
                assert_ne!(GetWindowRgn(d.hwnd,rgn),RGN_ERROR);
                assert!(PtInRegion(rgn,d.fx.value as i32,(d.fy.value-8.*s) as i32).as_bool());
                assert!(!PtInRegion(rgn,0,0).as_bool());
                let _=DeleteObject(rgn.into());
            }
            // 3. унесли вверх: зона «Удалить»
            d.drag_move(&sh, c_sl, d.panel.1 - 2.2 * b);
            settle(&mut d, &sh, 60);
            assert!(d.drag.as_ref().unwrap().out);
            assert!(d.items.iter().all(|t| t.pre.value < 0.02), "место закрылось");
            assert!(d.panel.2 - d.panel.0 < rest_w - b * 0.8, "док сжался без значка");
            assert!(d.frm.value > 0.98);
            let _ = shot(&d, "drag_2_remove.png");
            // 4. отпустили над «Удалить»: новый ряд без «a» и облачко
            let (fx, fy) = (d.fx.value, d.fy.value);
            d.drag_release(&sh, c_sl, d.panel.1 - 2.2 * b);
            assert!(d.drag.is_none());
            let (seq, key) = d.commit.take().expect("новый порядок");
            assert_eq!(key, "c:\\a.exe");
            assert_eq!(seq.iter().map(|e| e.key.as_str()).collect::<Vec<_>>(), ["c:\\windows\\explorer.exe", "sep:7", "c:\\b.exe", "c:\\c.exe", "c:\\run.exe"]);
            assert_eq!(DEFERRED.with(|q| q.borrow().clone()), vec![Deferred::Capture(d.hwnd.0 as isize), Deferred::Release(d.hwnd.0 as isize)]);
            DEFERRED.with(|q| q.borrow_mut().clear());
            let p = d.poof.as_mut().expect("облачко");
            assert!((p.x - fx).abs() < 1.0 && p.y < fy);
            p.t0 = Instant::now() - Duration::from_millis(140);
            d.items[a].removing = true;
            d.items[a].appear.set(0.0);
            d.render(&sh);
            d.render(&sh);
            let _ = shot(&d, "drag_3_poof.png");
            d.poof = None;
            d.items.remove(a);
            for t in d.items.iter_mut() {
                t.pre.snap(0.0);
            }
            settle(&mut d, &sh, 60);
            // 5. отмена: тащим «run» в зону закреплённых и жмём Esc - возвращается
            let rsl = d.slots.iter().find(|s| s.key == "c:\\run.exe").map(|q| ((q.l + q.r) / 2.0, q.bottom - 10.0 * s - b / 2.0)).expect("run");
            d.press = Some(Press { key: "c:\\run.exe".into(), x: rsl.0, y: rsl.1 });
            assert!(d.start_drag(&sh, rsl.0 - 8.0, rsl.1));
            let first = d.slots.iter().find(|s| s.key == EXPLORER).map(|s| s.l).unwrap();
            d.drag_move(&sh, first + 4.0, rsl.1);
            // Промежуток остаётся в зоне запущенных.
            assert_eq!(d.drag.as_ref().unwrap().insert, 4);
            d.cancel_drag(true);
            assert_eq!(d.land.as_deref(), Some("c:\\run.exe"));
            settle(&mut d, &sh, 120);
            assert!(d.land.is_none(), "долетел");
            let run = d.index_of("c:\\run.exe").unwrap();
            assert!((d.items[run].hole.value - 1.0).abs() < 0.01 && d.items.iter().all(|t| t.pre.value.abs() < 0.01));
            DEFERRED.with(|q| q.borrow_mut().clear());
            // 6. файлы из Проводника: exe между Finder и разделителем
            d.ext = Some(ExtDrag { files: vec!["c:\\new.exe".into()], apps: true, pinnable: true, target: ExtTarget::None });
            d.gap_w = b + (sh.spacing * s).round();
            let x_ins = d.slots.iter().find(|s| s.key == EXPLORER).map(|s| s.r + 2.0).unwrap();
            d.mouse = Some((x_ins, rsl.1));
            d.last_mx = x_ins;
            d.mag.set(1.0);
            let t = d.ext_target(&sh, x_ins, rsl.1);
            assert_eq!(t, ExtTarget::Insert(1));
            d.apply_ext_target(&t);
            settle(&mut d, &sh, 60);
            let _ = shot(&d, "drag_4_ext_insert.png");
            // 7. обычный файл над значком «b»: подсветка, открыть программой
            d.ext = Some(ExtDrag { files: vec!["c:\\doc.txt".into()], apps: false, pinnable: false, target: ExtTarget::None });
            let bs = d.slots.iter().find(|s| s.key == "c:\\b.exe").map(|s| ((s.l + s.r) / 2.0, (s.top + s.bottom) / 2.0)).unwrap();
            let t = d.ext_target(&sh, bs.0, bs.1);
            assert_eq!(t, ExtTarget::Open("c:\\b.exe".into()));
            d.apply_ext_target(&t);
            d.last_mx = bs.0;
            settle(&mut d, &sh, 60);
            let _ = shot(&d, "drag_5_ext_open.png");
            // над корзиной: в корзину
            let ts = d.slots.iter().find(|s| s.key == "trash").map(|s| ((s.l + s.r) / 2.0, (s.top + s.bottom) / 2.0)).unwrap();
            assert_eq!(d.ext_target(&sh, ts.0, ts.1), ExtTarget::Trash);
            // при блокировке exe не закрепляется, но в корзину можно
            sh.lock_icons = true;
            d.ext = Some(ExtDrag { files: vec!["c:\\new.exe".into()], apps: true, pinnable: true, target: ExtTarget::None });
            assert_eq!(d.ext_target(&sh, x_ins, rsl.1), ExtTarget::None);
            assert_eq!(d.ext_target(&sh, ts.0, ts.1), ExtTarget::Trash);
            // и перетаскивание значков выключено
            d.press = Some(Press { key: "c:\\b.exe".into(), x: bs.0, y: bs.1 });
            assert!(!d.start_drag(&sh, bs.0 + 10.0, bs.1));
            // корзину не тащат и без блокировки
            sh.lock_icons = false;
            d.press = Some(Press { key: "trash".into(), x: ts.0, y: ts.1 });
            assert!(!d.start_drag(&sh, ts.0 - 10.0, ts.1));
            let _ = DestroyWindow(d.hwnd);
        }
    }

    /// Бейджи, колечко «окна на другом экране» и кадр прыжка в PNG (скрытое окно, мышь не трогаем).
    #[test]
    fn dock_badges_png() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let hinst: HINSTANCE = GetModuleHandleW(None).expect("module").into();
            register_class(hinst);
            let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            let _ = GetMonitorInfoW(hmon, &mut mi);
            let mut mon = mi.rcMonitor;
            mon.right = mon.left + 760;
            let mut sh = test_shared();
            sh.size = 42.0;
            sh.mag = 74.0;
            let mut d = Dock::new(hinst, hmon.0 as isize, mon, 1, &sh).expect("док");
            assert!(!IsWindowVisible(d.hwnd).as_bool());
            // Use a purely synthetic backdrop, never the user's wallpaper/desktop.
            d.glass = None;
            d.backdrop = None;
            let s = d.s;
            let b = sh.size * s;
            // Finder, Discord (2 пинга), Telegram (5), программа только на втором экране, почта (140), корзина
            let apps: [(&str, &str, (f32, f32, f32)); 5] = [
                ("c:\\windows\\explorer.exe", "Проводник", (0.25, 0.6, 1.0)),
                ("c:\\discord\\discord.exe", "(2) Discord | #общий", (0.35, 0.4, 0.95)),
                ("c:\\tg\\telegram.exe", "Telegram (5)", (0.2, 0.65, 0.95)),
                ("c:\\yandex\\browser.exe", "(3) YouTube - Яндекс Браузер", (1.0, 0.8, 0.2)),
                ("c:\\mail\\mail.exe", "Почта (140)", (0.3, 0.8, 0.5)),
            ];
            let mut hw = 100isize;
            for (k, title, (r, g, bl)) in apps {
                let name = match exe_stem(k).as_str() {
                    "explorer" => "Проводник".to_string(),
                    "discord" => "Discord".into(),
                    "telegram" => "Telegram Desktop".into(),
                    "browser" => "Яндекс Браузер".into(),
                    _ => "Почта".into(),
                };
                sh.pins.push(Pin::new(k));
                sh.wins.push(AppWindow { hwnd: hw, title: title.into(), exe: k.into(), aumid: None, monitor: if k.contains("browser") { 777 } else { d.hmon }, minimized: false });
                hw += 1;
                sh.names.insert(k.to_string(), name);
                // значки-заглушки кладём в кэш: sync_items возьмёт их оттуда, не трогая систему
                sh.icons.insert(sh.icon_key(k, k, None), Some(fake_icon(r, g, bl)));
            }
            sh.icons.insert(sh.icon_key("trash", TRASH, None), Some(fake_icon(0.75, 0.78, 0.82)));
            sh.monitors = vec![d.hmon, 777];
            let order: Vec<(String, String, bool, Option<isize>)> = sh.pins.iter().map(|p| (pin_key(&p.path), p.path.clone(), true, None)).collect();
            d.sync_items(&mut sh, &order);
            let badge = |d: &Dock, k: &str| d.items.iter().find(|t| t.key == k).map(|t| t.badge).unwrap_or(99999);
            assert_eq!(badge(&d, "c:\\discord\\discord.exe"), 2, "у Discord два пинга");
            assert_eq!(badge(&d, "c:\\tg\\telegram.exe"), 5);
            assert_eq!(badge(&d, "c:\\yandex\\browser.exe"), 0, "браузер без бейджа");
            // Arbitrary title suffixes aren't trusted as unread counts.
            // Non-chat apps nevertheless receive toast-driven motion below.
            assert_eq!(badge(&d, "c:\\mail\\mail.exe"), 0);
            // первый подсчёт не прыгает
            assert!(d.items.iter().all(|t| t.jump.is_none()));
            let dir = format!("{}\\png", env!("CARGO_MANIFEST_DIR"));
            let _ = std::fs::create_dir_all(&dir);
            let (w, h) = (d.g.w, d.g.h);
            let settle_all = |d: &mut Dock, sh: &Shared| {
                for _ in 0..90 {
                    for t in d.items.iter_mut() {
                        t.badge_pop.step(1.0 / 60.0);
                    }
                    settle(d, sh, 1);
                }
            };
            // 1. покой: бейджи, точки, колечко у браузера (окно на втором экране)
            settle_all(&mut d, &sh);
            let px = read_back(&d.g);
            save_png(&px, w, h, &format!("{dir}\\badges_0_rest.png"));
            let ds = d.slots.iter().find(|q| q.key == "c:\\discord\\discord.exe").map(|q| (q.l, q.r - (sh.spacing * s).round(), q.top)).expect("слот Discord");
            // красный пиксель бейджа у правого верхнего угла значка Discord (левее цифры)
            let bx = (ds.1 - 4.0 * s - 6.5 * s).round() as u32;
            let by = (ds.2 + 4.0 * s).round() as u32;
            let i = ((by * w + bx) * 4) as usize;
            assert!(px[i + 2] > 200 && px[i + 1] < 120 && px[i] < 120, "бейдж красный: {:?}", &px[i..i + 4]);
            // 2. ещё сообщение в Telegram: бейдж растёт, один прыжок
            sh.wins[2].title = "Telegram (6)".into();
            d.sync_items(&mut sh, &order);
            let tg = d.index_of("c:\\tg\\telegram.exe").unwrap();
            assert_eq!(d.items[tg].badge, 6);
            assert!(matches!(d.items[tg].jump, Some((_, 1, _))), "рост бейджа: один прыжок");
            d.items[tg].jump = None;
            // 3. Incoming native or AquaShell toast, via the actual routing
            // entry point, at the apex of its first prominent jump.
            let di = d.index_of("c:\\discord\\discord.exe").unwrap();
            let mi = d.index_of("c:\\mail\\mail.exe").unwrap();
            let now=Instant::now();
            assert!(d.notification_attention(&sh, r"c:\mail\mail.exe", "Mail", now));
            assert!(d.items[mi].jump.is_some());
            d.items[mi].jump=None;
            assert!(d.notification_attention(&sh, "com.squirrel.Discord.Discord", "Discord", now));
            assert!(d.wants_frames());
            assert!(!d.notification_attention(&sh, "com.squirrel.Discord.Discord", "Discord", now));
            assert!(matches!(d.items[di].jump, Some((_, TOAST_JUMPS, _))));
            d.items[di].jump = Some((Instant::now() - Duration::from_millis(310), TOAST_JUMPS, TOAST_HEIGHT));
            d.render(&sh);
            d.render(&sh);
            let px = read_back(&d.g);
            save_png(&px, w, h, &format!("{dir}\\badges_1_jump.png"));
            let ds2 = d.slots.iter().find(|q| q.key == "c:\\discord\\discord.exe").map(|q| q.top).unwrap();
            assert!(ds.2 - ds2 > b * 0.70, "notification bounce: {} -> {}", ds.2, ds2);
            assert!(ds2 >= 0.0, "jump apex clipped");
            // 4. A fast launch must keep the first jump, even when its window
            // is already visible at the next sync.
            d.items[di].jump=None;
            d.items[di].start_launch(Instant::now() - Duration::from_millis(310));
            d.sync_items(&mut sh, &order);
            assert!(d.items[di].bounce_t0.is_some(), "fast launch bounce was cancelled");
            d.items[di].bounce_t0=Some(Instant::now() - Duration::from_millis(310));
            d.render(&sh);
            let px=read_back(&d.g);
            save_png(&px,w,h,&format!("{dir}\\badges_2_launch_peak.png"));
            let launch_top=d.slots.iter().find(|q|q.key=="c:\\discord\\discord.exe").unwrap().top;
            assert!(ds.2-launch_top > b*0.75 && launch_top >= 0.0, "launch lift: {}",ds.2-launch_top);
            d.items[di].bounce_t0=None;
            sh.bounce=false;
            assert!(!d.notification_attention(&sh, "com.squirrel.Discord.Discord", "Discord", Instant::now()+Duration::from_secs(10)));
            sh.bounce=true;
            println!("Synthetic D2D motion: notification {:.1}px, launch {:.1}px (base icon {:.1}px)", ds.2-ds2, ds.2-launch_top, b);
            // 4. увеличение под курсором над Discord: бейдж растёт вместе со значком
            d.items[di].jump = None;
            d.mouse = Some(((ds.0 + ds.1) / 2.0, ds.2 + b / 2.0));
            d.last_mx = (ds.0 + ds.1) / 2.0;
            d.mag.set(1.0);
            settle(&mut d, &sh, 60);
            let px = read_back(&d.g);
            save_png(&px, w, h, &format!("{dir}\\badges_2_magnified.png"));
            let _ = DestroyWindow(d.hwnd);
        }
    }
}
