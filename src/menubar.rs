//! Строка меню сверху каждого монитора, как в macOS и MyFinder (MyDockFinder).
//! Слева: логотип (меню системы), жирное имя активной программы и её меню (классическое меню Win32,
//! меню через UI Automation или общее меню в духе macOS). Справа: раскладка, громкость, центр управления, дата и время.
//! Высота настраивается отдельно от ширины, по умолчанию как у закрытой чёлки; центр под чёлкой пустой.
//! Резерв места как у панели задач (AppBar сверху). Стекло DockGlass (матовое) над фоном Backdrop.
//! В покое кадров нет: рисуем только при вводе, пружинах, новом фоне или смене содержимого.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::{w, Interface, Result, BOOL, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_numerics::Matrix3x2;

use crate::anim::Spring;
use crate::dockglass::{Backdrop, DockGlass, DockParams, WM_APP_BACKDROP};
use crate::gfx::{color, rect, Gfx};
use crate::appactions::{self, AppAction};
use crate::menu::{self, MenuItem, WM_APP_MENU};
use crate::winlist::{self, WM_APP_DESKTOP_SWITCH};

#[path = "menumeta.rs"]
mod discovery;
pub(crate) const DISCOVERY_PREF: &str = discovery::PREF;

const CLASS: PCWSTR = w!("AquaShellMenuBar");
pub const HEIGHT_KEY: &str = "menubar_height";
pub const MIN_HEIGHT: f32 = 24.0;
pub const DEFAULT_HEIGHT: f32 = 28.0;
pub const MAX_HEIGHT: f32 = 48.0;

fn height_setting(raw: Option<&str>) -> f32 {
    raw.and_then(|s| s.trim().parse::<f32>().ok()).filter(|n| n.is_finite())
        .unwrap_or(DEFAULT_HEIGHT).round().clamp(MIN_HEIGHT, MAX_HEIGHT)
}

fn configured_height() -> f32 {
    #[cfg(test)]
    { DEFAULT_HEIGHT }
    #[cfg(not(test))]
    { height_setting(crate::setting(HEIGHT_KEY).as_deref()) }
}

fn height_px(logical: f32, scale: f32) -> u32 {
    (logical * scale).round().max(8.0) as u32
}

/// Верхний отступ для окон, которые размещаются независимо от AppBar.
pub(crate) fn overlay_inset(dpi: f32) -> i32 {
    if flag("menubar", true) { height_px(configured_height(), dpi * crate::ui_size()) as i32 } else { 0 }
}
const WM_APP_FG: u32 = 0x8000 + 40;
const WM_APP_UIA: u32 = 0x8000 + 41;
const WM_APPBAR_CB: u32 = 0x8000 + 42;
const WM_APP_RELOAD: u32 = 0x8000 + 43;
const WM_APP_WINDOW_MOVED: u32 = 0x8000 + 44;
const WM_MOUSELEAVE_: u32 = 0x02A3;

const T_CLOCK: usize = 1;
const T_SLOW: usize = 2;
/// подпись Surround у громкости перечитываем не чаще раза в 3 с (из T_SLOW)
const SUR51_MS: u128 = 3000;
const T_TRACK: usize = 3;
const T_UIA: usize = 4;
const T_BACKDROP: usize = 5;
/// разовый: перечитать раскладку вскоре после выбора в нашем меню (не ждать T_SLOW)
const T_LANG: usize = 6;

/// окна программ, которые рисуют меню сами: UI Automation у них медленный или включает тяжёлый режим доступности
const UIA_SKIP: &[&str] = &[
    "chrome.exe", "msedge.exe", "firefox.exe", "browser.exe", "opera.exe", "brave.exe", "vivaldi.exe", "blender.exe", "discord.exe", "code.exe", "claude.exe",
    "telegram.exe", "steam.exe", "steamwebhelper.exe", "spotify.exe", "slack.exe", "obsidian.exe", "notion.exe", "figma.exe", "explorer.exe", "searchhost.exe",
    "startmenuexperiencehost.exe", "ayugram.exe", "antigravity.exe", "robloxplayerbeta.exe",
];

const MONTHS: [&str; 12] = ["января", "февраля", "марта", "апреля", "мая", "июня", "июля", "августа", "сентября", "октября", "ноября", "декабря"];
const WEEKDAYS: [&str; 7] = ["Вс", "Пн", "Вт", "Ср", "Чт", "Пт", "Сб"];

// значки Segoe Fluent Icons / MDL2
const G_MUTE: char = '\u{E74F}';
const G_VOL0: char = '\u{E992}';
const G_VOL1: char = '\u{E993}';
const G_VOL2: char = '\u{E994}';
const G_VOL3: char = '\u{E995}';
const G_MORE: char = '\u{E712}';
const G_CHEV_UP: char = '\u{E70E}';
const G_CHEV_DOWN: char = '\u{E70D}';

// ---------------------------------------------------------------- состояние

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Logo,
    App,
    /// пункт меню программы (индекс в Shared::tops)
    Menu(usize),
    /// «ещё»: не поместившиеся пункты
    More,
    /// шеврон значков трея слева от раскладки
    Tray,
    Lang,
    Volume,
    Control,
    Clock,
}

impl Kind {
    /// открывает наше меню (а не панель центра управления)
    fn is_menu(self) -> bool {
        matches!(self, Kind::Logo | Kind::App | Kind::Menu(_) | Kind::More | Kind::Tray | Kind::Lang)
    }
}

#[derive(Clone, Copy)]
struct Slot {
    kind: Kind,
    l: f32,
    r: f32,
}

struct PillFade {
    left: f32,
    right: f32,
    opacity: Spring,
}

/// Откуда меню программы.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Source {
    /// ждём ответа UI Automation
    Pending,
    Win32(isize),
    Uia,
    Generic,
    ShellSettings,
    ShellAbout,
    /// меню программ выключено
    Off,
}

/// Пункт классического меню Win32.
#[derive(Clone, Debug, PartialEq)]
struct Entry {
    text: String,
    hint: String,
    id: u32,
    pos: u32, // original position, before separators/owner-drawn items are filtered
    sub: Option<isize>,
    disabled: bool,
    checked: bool,
    sep: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Cmd {
    About,
    AquaSettings,
    SysSettings,
    TaskMgr,
    Sleep,
    AskRestart,
    AskShutdown,
    AskLogoff,
    Restart,
    Shutdown,
    Logoff,
    Lock,
    NewFinder,
    Hide,
    Minimize,
    Maximize,
    CloseWin,
    Quit,
    MoveScreen,
    Topmost,
    Cancel,
}

#[derive(Clone, Debug)]
enum Action {
    None,
    Do(Cmd),
    Native(NativeItem),
    Page(Arc<MB>),
    /// открыть пункт меню программы (из «ещё»)
    Top(usize),
    Discovered(discovery::Owner, discovery::Item, Option<discovery::Item>),
    Layout(isize),
    /// значок трея (индекс в Bars::tray_icons)
    Tray(usize),
    /// действие программы без родного меню (индекс в AppState::actions, appactions.rs)
    App(usize),
}

struct Open {
    kind: Kind,
    bar: usize,
    /// меню (menu.rs) или панель ccenter
    ccenter: bool,
    actions: Vec<Action>,
    branches: Vec<Vec<Action>>,
    target: (isize, u32),
    x: i32,
    y: i32,
    scale: f32,
    owner: HWND,
}

const LEVEL_STRIDE: usize = 1 << 16;
impl Open {
    fn action(&self, id:usize) -> Option<&Action> {
        let depth = id / LEVEL_STRIDE;
        let slot = (id % LEVEL_STRIDE).checked_sub(1)?;
        (if depth == 0 { &self.actions } else { self.branches.get(depth - 1)? }).get(slot)
    }
}

/// Called after the popup has released all RefCell borrows. No command execution here.
pub(super) fn cascade_rows(owner:HWND, id:u32) -> Option<(Vec<MenuItem>,menu::Opts)> {
    with_bars(|all| {
        let open = all.open.as_ref()?;
        let a = &all.bars.get(open.bar)?.app;
        let depth = id as usize / LEVEL_STRIDE;
        if open.ccenter || open.owner != owner || open.target != (a.fg,a.pid) || depth >= 20 {return None}
        let mut m = all.children(open.bar, open.action(id as usize)?)?;
        let b = &all.bars[open.bar];
        let rows = ((b.mon.bottom - b.mon.top) as f32 / (34.0 * open.scale) - 2.).floor().max(4.) as usize;
        m.limit(rows);
        let width = menu_width(&m.items,&m.extras);
        for row in &mut m.items { if !row.separator { row.id += ((depth+1)*LEVEL_STRIDE) as u32; } }
        let open = all.open.as_mut()?;
        open.branches.truncate(depth);
        open.branches.push(m.actions);
        Some((m.items,menu::Opts{extras:m.extras,align_left:true,width:Some(width)}))
    }).flatten()
}

/// Программа, чьё имя и меню показывает полоса одного монитора.
#[derive(Clone)]
struct AppState {
    /// корневое окно программы; 0 = рабочий стол (Finder); -1 = перечитать
    fg: isize,
    pid: u32,
    /// имя файла exe в нижнем регистре
    exe: String,
    /// полный путь exe
    path: String,
    app: String,
    desktop: bool,
    source: Source,
    tops: Vec<String>,
    win32: Vec<Entry>,
    discovered: Vec<discovery::Group>,
    scan_gen: u64,
    scan_at: Option<Instant>,
    /// действия программы без родного меню (браузеры, Discord...), см. appactions.rs
    actions: &'static [AppAction],
}

impl AppState {
    fn new() -> AppState {
        AppState { fg: 0, pid: 0, exe: String::new(), path: String::new(), app: "Finder".into(), desktop: true, source: Source::Generic, tops: Vec::new(), win32: Vec::new(), discovered: Vec::new(), scan_gen: 0, scan_at: None, actions: &[] }
    }
}

/// Верхние пункты общего меню: меню действий программы, потом «Окно».
fn generic_tops(acts: &[AppAction]) -> Vec<String> {
    let mut v: Vec<String> = appactions::menus(acts).into_iter().map(|s| s.to_string()).collect();
    v.push("Окно".into());
    v
}

struct Shared {
    /// корневое окно активного приложения: раскладка, смена языка
    fg: isize,
    clock: String,
    lang: String,
    hkl: isize,
    vol: (f32, bool),
    /// подпись Surround у значка громкости: "5.1" или "7.1" (источник), пусто: Surround не играет
    sur51: String,
    /// когда последний раз читали статус Surround (не чаще раза в SUR51_MS)
    sur51_at: Option<Instant>,
    reserve: bool,
    app_menus: bool,
    visible_mode: bool,
    names: HashMap<String, String>,
    discover: bool,
    uia_gen: u64,
}

impl Shared {
    fn new() -> Shared {
        Shared {
            fg: 0,
            clock: clock_text(&unsafe { GetLocalTime() }),
            lang: String::new(),
            hkl: 0,
            vol: (0.5, false),
            sur51: String::new(),
            sur51_at: None,
            reserve: true,
            app_menus: true,
            visible_mode: false,
            names: HashMap::new(),
            discover: false,
            uia_gen: 0,
        }
    }
}

struct Fonts {
    text: IDWriteTextFormat,
    bold: IDWriteTextFormat,
    icon: IDWriteTextFormat,
    lang: IDWriteTextFormat,
}

struct Bar {
    hwnd: HWND,
    hmon: isize,
    mon: RECT,
    /// масштаб полосы: DPI * размер интерфейса (как у чёлки)
    s: f32,
    /// только DPI (для меню, как у чёлки)
    dpi: f32,
    g: Gfx,
    glass: Option<DockGlass>,
    backdrop: Option<Backdrop>,
    brush: ID2D1SolidColorBrush,
    fonts: Fonts,
    /// программа этого монитора: окно переднего плана, если оно здесь, иначе верхнее окно на этом экране
    app: AppState,
    island_half_gap: f32,
    slots: Vec<Slot>,
    hover: Option<Kind>,
    pressed: Option<Kind>,
    pill: Option<Kind>,
    fading_pill: Option<PillFade>,
    hl_l: Spring,
    hl_r: Spring,
    hl_a: Spring,
    hl_p: Spring,
    tracking: bool,
    hidden: bool,
    appbar: bool,
    last_appbar: Option<RECT>,
    /// куда окно надо подвинуть после резерва (делается вне заимствования)
    want_pos: Option<RECT>,
    need_frame: bool,
    backdrop_fresh: bool,
    last_pull: Instant,
    last_frame: Instant,
}

struct Bars {
    bars: Vec<Bar>,
    sh: Shared,
    hook: HWINEVENTHOOK,
    /// перемещение, изменение размеров и состояния окон
    move_hooks: Vec<HWINEVENTHOOK>,
    audio: Option<crate::audio::Audio>,
    uia: Option<Uia>,
    open: Option<Open>,
    /// значки трея, показанные в открытом меню шеврона
    tray_icons: Vec<crate::tray::TrayIcon>,
    /// Пункт, закрытый тем же сообщением мыши, и время этого сообщения.
    popup_click: Option<(usize, Kind, i32)>,
    taskbar_created: u32,
}

/// Действия, которые синхронно шлют сообщения нашим окнам: выполняются после заимствования.
enum Deferred {
    Show(HWND, SHOW_WINDOW_CMD),
    Pos(HWND, RECT),
    MoveApp(HWND, i32, i32),
    RaiseIslands,
    Menu { owner: HWND, x: i32, y: i32, items: Vec<MenuItem>, scale: f32, opts: menu::Opts },
    CCenter(crate::ccenter::Kind, i32, i32),
    ClosePopup { ccenter: bool },
    CloseMixer,
    Nudge(i32),
    /// окно «Об этом ПК» (создаёт окно и активирует его: вне заимствования)
    About,
    AquaSettings,
    /// колесо над значком звука: дельта WM_MOUSEWHEEL как есть (ccenter копит её и шагает)
    Wheel(i32),
    /// правый клик по значку звука: микшер приложений (правый край, низ строки)
    Mixer(i32, i32),
}

thread_local! {
    static BARS: RefCell<Option<Bars>> = const { RefCell::new(None) };
    static DEFER: RefCell<Vec<Deferred>> = const { RefCell::new(Vec::new()) };
    static CLASS_OK: Cell<bool> = const { Cell::new(false) };
    static NOTIFY: Cell<isize> = const { Cell::new(0) };
    static MOVED_WINDOWS: RefCell<HashSet<isize>> = RefCell::new(HashSet::new());
    /// окна, чьи имена сейчас в строках (окно, его монитор): закрытие, скрытие или переезд на другой
    /// монитор будит on_foreground
    static TARGETS: RefCell<Vec<(isize, isize)>> = const { RefCell::new(Vec::new()) };
    /// хуки на процессы этих окон: (pid, DESTROY..HIDE, LOCATIONCHANGE)
    static TARGET_HOOKS: RefCell<Vec<(u32, isize, isize)>> = const { RefCell::new(Vec::new()) };
    /// RegisterWindowMessage("TaskbarCreated"): при повторном входе его тоже нельзя терять
    static TASKBAR_MSG: Cell<u32> = const { Cell::new(0) };
}

fn defer(d: Deferred) {
    DEFER.with(|q| q.borrow_mut().push(d));
}

fn run_deferred() {
    // зовётся из wndproc вне его catch_unwind: чужая паника (ccenter, меню) не должна стать abort
    if std::panic::catch_unwind(run_deferred_inner).is_err() {
        crate::log("строка меню: паника в отложенном действии");
    }
}

fn run_deferred_inner() {
    loop {
        let list: Vec<Deferred> = DEFER.with(|q| std::mem::take(&mut *q.borrow_mut()));
        if list.is_empty() {
            return;
        }
        for d in list {
            unsafe {
                match d {
                    Deferred::Show(h, cmd) => {
                        let _ = ShowWindow(h, cmd);
                    }
                    Deferred::Pos(h, rc) => {
                        let _ = SetWindowPos(h, Some(HWND_TOPMOST), rc.left, rc.top, rc.right - rc.left, rc.bottom - rc.top, SWP_NOACTIVATE);
                    }
                    Deferred::MoveApp(h, x, y) => {
                        let _ = SetWindowPos(h, None, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS);
                    }
                    Deferred::RaiseIslands => raise_islands(),
                    Deferred::Menu { owner, x, y, items, scale, opts } => menu::show_bar(owner, x, y, items, scale, opts),
                    Deferred::CCenter(k, x, y) => crate::ccenter::open(k, x, y),
                    Deferred::ClosePopup { ccenter: true } => crate::ccenter::dismiss(),
                    Deferred::ClosePopup { ccenter: false } => menu::dismiss(),
                    Deferred::CloseMixer => crate::mixer::dismiss(),
                    Deferred::Nudge(d) => crate::ccenter::volume_nudge(d),
                    Deferred::About => crate::aboutpc::open(),
                    Deferred::AquaSettings => {
                        if let Ok(module) = unsafe { GetModuleHandleW(None) } {
                            crate::settings::open(module.into(), crate::settings::SECTION_NOTCH);
                        }
                    }
                    Deferred::Wheel(d) => crate::ccenter::volume_wheel(d),
                    Deferred::Mixer(x, y) => crate::mixer::open(x, y),
                }
            }
        }
    }
}

fn with_bars<R>(f: impl FnOnce(&mut Bars) -> R) -> Option<R> {
    BARS.with(|b| b.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

/// Всплывающее окно получило нажатие по открывшему его пункту.
pub(crate) fn popup_closed_by_click(owner: Option<HWND>) {
    let pos = unsafe { GetMessagePos() };
    let x = (pos as u16 as i16) as i32;
    let y = ((pos >> 16) as u16 as i16) as i32;
    let _ = with_bars(|all| {
        let Some(open) = all.open.as_ref() else { return };
        if owner != (!open.ccenter).then_some(open.owner) {
            return;
        }
        let mut rc = RECT::default();
        let _ = unsafe { GetWindowRect(open.owner, &mut rc) };
        let b = &all.bars[open.bar];
        if x >= rc.left && x < rc.right && y >= rc.top && y < rc.bottom
            && b.hit((x - rc.left) as f32) == Some(open.kind)
        {
            all.popup_click = Some((open.bar, open.kind, unsafe { GetMessageTime() }));
            all.close_open();
        }
    });
}

/// Настройка строки меню (в тестах всегда значение по умолчанию: настоящий файл не читаем).
fn flag(key: &str, default: bool) -> bool {
    #[cfg(test)]
    {
        let _ = key;
        default
    }
    #[cfg(not(test))]
    {
        crate::setting(key).map(|v| v.trim() != "0").unwrap_or(default)
    }
}

// ---------------------------------------------------------------- чистые функции

/// «5 декабря, Сб 12:34»
fn clock_text(t: &SYSTEMTIME) -> String {
    let m = MONTHS[(t.wMonth.clamp(1, 12) - 1) as usize];
    let wd = WEEKDAYS[(t.wDayOfWeek % 7) as usize];
    format!("{} {}, {} {}:{:02}", t.wDay, m, wd, t.wHour, t.wMinute)
}

/// Через сколько мс начнётся следующая минута (+ небольшой запас).
fn ms_to_next_minute(t: &SYSTEMTIME) -> u32 {
    let into = t.wSecond as u32 * 1000 + t.wMilliseconds as u32;
    60_000u32.saturating_sub(into).clamp(1, 60_000) + 40
}

/// Текст пункта Win32: «&Файл\tCtrl+O» -> («Файл», «Ctrl+O»).
fn split_menu_text(raw: &str) -> (String, String) {
    let (label, hint) = match raw.split_once('\t') {
        Some((a, b)) => (a, b.trim()),
        None => (raw, ""),
    };
    let mut out = String::with_capacity(label.len());
    let mut it = label.chars().peekable();
    while let Some(c) = it.next() {
        if c == '&' {
            if it.peek() == Some(&'&') {
                out.push('&');
                it.next();
            }
            continue;
        }
        out.push(c);
    }
    (out.trim().to_string(), hint.to_string())
}

/// Разделители: без двойных, без первых и последних.
fn tidy(entries: Vec<Entry>) -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::with_capacity(entries.len());
    for e in entries {
        if e.sep && (out.is_empty() || out.last().map(|l| l.sep).unwrap_or(false)) {
            continue;
        }
        out.push(e);
    }
    while out.last().map(|l| l.sep).unwrap_or(false) {
        out.pop();
    }
    out
}

/// Ширина меню (логические px) по самому длинному пункту.
fn menu_width(items: &[MenuItem], extras: &[menu::Extra]) -> f32 {
    let mut w: f32 = 0.0;
    for (i, it) in items.iter().enumerate() {
        if it.separator {
            continue;
        }
        let ex = extras.get(i);
        let hint = ex.map(|e| e.hint.chars().count()).unwrap_or(0) as f32;
        let mut x = it.text.chars().count() as f32 * 7.4;
        if hint > 0.0 {
            x += hint * 7.2 + 24.0;
        }
        if ex.map(|e| e.submenu).unwrap_or(false) {
            x += 24.0;
        }
        if it.checked {
            x += 26.0;
        }
        w = w.max(x);
    }
    (w + 44.0).clamp(200.0, 480.0)
}

fn exe_stem(path: &str) -> String {
    let file = path.rsplit('\\').next().unwrap_or(path);
    let stem = file.rsplit_once('.').map(|(a, _)| a).unwrap_or(file);
    let mut c = stem.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

// ---------------------------------------------------------------- системные вызовы без лишних features

mod sys {
    windows_core::link!("powrprof.dll" "system" fn SetSuspendState(bhibernate: u8, bforce: u8, bwakeupeventsdisabled: u8) -> u8);
    windows_core::link!("kernel32.dll" "system" fn GetLocaleInfoW(locale: u32, lctype: u32, lplcdata: windows_core::PWSTR, cchdata: i32) -> i32);
}

const LOCALE_SISO639LANGNAME: u32 = 0x59;
const LOCALE_SLOCALIZEDDISPLAYNAME: u32 = 0x02;

fn locale_str(lcid: u32, what: u32) -> String {
    let mut buf = [0u16; 128];
    let n = unsafe { sys::GetLocaleInfoW(lcid, what, PWSTR(buf.as_mut_ptr()), buf.len() as i32) };
    if n <= 1 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..(n - 1) as usize])
}

fn lang_code(hkl: isize) -> String {
    let lang = (hkl as usize & 0xFFFF) as u32;
    let c = locale_str(lang, LOCALE_SISO639LANGNAME).to_uppercase();
    if c.is_empty() {
        format!("{lang:04X}")
    } else {
        c
    }
}

fn lang_name(hkl: isize) -> String {
    let lang = (hkl as usize & 0xFFFF) as u32;
    let n = locale_str(lang, LOCALE_SLOCALIZEDDISPLAYNAME);
    if n.is_empty() {
        lang_code(hkl)
    } else {
        let mut c = n.chars();
        c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
    }
}

/// Раскладка окна, в котором сейчас ввод.
fn current_hkl(fg: HWND) -> isize {
    unsafe {
        let tid = GetWindowThreadProcessId(fg, None);
        let mut gti = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        let mut t = tid;
        if tid != 0 && GetGUIThreadInfo(tid, &mut gti).is_ok() && !gti.hwndFocus.0.is_null() {
            t = GetWindowThreadProcessId(gti.hwndFocus, None);
        }
        GetKeyboardLayout(t).0 as isize
    }
}

fn layouts() -> Vec<isize> {
    unsafe {
        let n = GetKeyboardLayoutList(None);
        if n <= 0 {
            return Vec::new();
        }
        let mut v = vec![HKL::default(); n as usize];
        let got = GetKeyboardLayoutList(Some(&mut v));
        v.truncate(got.max(0) as usize);
        v.into_iter().map(|h| h.0 as isize).collect()
    }
}

fn pid_of(h: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(h, Some(&mut pid));
    }
    pid
}

fn class_of(h: HWND) -> String {
    let mut buf = [0u16; 128];
    let n = unsafe { GetClassNameW(h, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn exe_path(pid: u32) -> String {
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(h);
        if ok {
            String::from_utf16_lossy(&buf[..len as usize])
        } else {
            String::new()
        }
    }
}

fn aumid_of(h: HWND) -> Option<String> {
    use windows::core::GUID;
    use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
    use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
    const PKEY_AUMID: PROPERTYKEY = PROPERTYKEY { fmtid: GUID::from_u128(0x9F4C2855_9F79_4B39_A8D0_E1D42DE1D5F3), pid: 5 };
    unsafe {
        let store: IPropertyStore = SHGetPropertyStoreForWindow(h).ok()?;
        let pv = store.GetValue(&PKEY_AUMID).ok()?;
        let p = PropVariantToStringAlloc(&pv).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s.filter(|s| !s.is_empty())
    }
}

fn is_desktop_class(c: &str) -> bool {
    matches!(c, "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd")
}

fn shell_app(class: &str) -> Option<(Source, &'static str)> {
    match class {
        "AquaShellSettings" => Some((Source::ShellSettings, "Системные настройки")),
        "AquaShellAbout" => Some((Source::ShellAbout, "Об этом ПК")),
        _ => None,
    }
}

/// Окна оболочки Windows (Пуск, поиск, панель задач, Alt+Tab, представление задач, центр уведомлений):
/// для строки меню они не «программа», активное приложение остаётся прежним.
fn is_shell_overlay(root: HWND, cls: &str) -> bool {
    if matches!(
        cls,
        "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" | "XamlExplorerHostIslandWindow" | "MultitaskingViewFrame" | "TaskSwitcherWnd"
            | "TaskListThumbnailWnd" | "TopLevelWindowForOverflowXamlIsland" | "NotifyIconOverflowWindow" | "ForegroundStaging"
            | "Windows.UI.Input.InputSite.WindowClass" | "TaskListOverlayWnd"
    ) {
        return true;
    }
    if cls == "Windows.UI.Core.CoreWindow" {
        let exe = exe_path(pid_of(root)).to_lowercase();
        let name = exe.rsplit(['\\', '/']).next().unwrap_or("");
        return matches!(
            name,
            "startmenuexperiencehost.exe" | "searchhost.exe" | "searchapp.exe" | "shellexperiencehost.exe" | "shellhost.exe"
                | "textinputhost.exe" | "lockapp.exe"
        );
    }
    false
}

/// Классическое меню Win32 (один уровень). Пустые и картинки пропускаем.
fn read_menu(hm: HMENU) -> Vec<Entry> {
    let mut out = Vec::new();
    unsafe {
        if hm.0.is_null() || !IsMenu(hm).as_bool() {
            return out;
        }
        let n = GetMenuItemCount(Some(hm));
        if n <= 0 {
            return out;
        }
        for i in 0..n.min(200) {
            let mut buf = [0u16; 260];
            let mut mii = MENUITEMINFOW {
                cbSize: std::mem::size_of::<MENUITEMINFOW>() as u32,
                fMask: MIIM_FTYPE | MIIM_STATE | MIIM_ID | MIIM_SUBMENU | MIIM_STRING,
                dwTypeData: PWSTR(buf.as_mut_ptr()),
                cch: (buf.len() - 1) as u32,
                ..Default::default()
            };
            if GetMenuItemInfoW(hm, i as u32, true, &mut mii).is_err() {
                continue;
            }
            if mii.fType.0 & MFT_SEPARATOR.0 != 0 {
                out.push(Entry { text: String::new(), hint: String::new(), id: 0, pos: i as u32, sub: None, disabled: false, checked: false, sep: true });
                continue;
            }
            if mii.fType.0 & MFT_BITMAP.0 != 0 {
                continue;
            }
            let len = (mii.cch as usize).min(buf.len() - 1);
            let raw = String::from_utf16_lossy(&buf[..len]);
            let (text, hint) = split_menu_text(&raw);
            if text.is_empty() {
                continue;
            }
            let sub = (!mii.hSubMenu.0.is_null()).then_some(mii.hSubMenu.0 as isize);
            out.push(Entry {
                text,
                hint,
                id: mii.wID,
                pos: i as u32,
                sub,
                disabled: mii.fState.0 & MFS_DISABLED.0 != 0,
                checked: mii.fState.0 & MFS_CHECKED.0 != 0,
                sep: false,
            });
        }
    }
    tidy(out)
}

/// A live target, not a match by the displayed (possibly translated or duplicated) title.
/// Every ancestor is checked against the owning window's current menu before use.
#[derive(Clone, Debug)]
struct NativeItem {
    hwnd: isize,
    pid: u32,
    root: isize,
    parents: Vec<(u32, isize)>,
    entry: Entry,
}

impl NativeItem {
    fn parent(&self) -> Option<HMENU> {
        unsafe {
            let hwnd = HWND(self.hwnd as _);
            let mut menu = GetMenu(hwnd);
            if self.pid == 0 || pid_of(hwnd) != self.pid || menu.0 as isize != self.root { return None; }
            for &(pos, next) in &self.parents {
                let s = GetSubMenu(menu, pos as i32);
                if s.0.is_null() || s.0 as isize != next { return None; }
                let state = GetMenuState(menu, pos, MF_BYPOSITION);
                if state == u32::MAX || state & (MF_DISABLED.0 | MF_GRAYED.0) != 0 { return None; }
                menu = s;
            }
            Some(menu)
        }
    }

    fn current(&self) -> Option<(HMENU, Entry)> {
        let hm = self.parent()?;
        let e = read_menu(hm).into_iter().find(|e| e.pos == self.entry.pos)?;
        (!e.disabled && !e.sep && e.sub == self.entry.sub && e.id == self.entry.id && e.text == self.entry.text)
            .then_some((hm, e))
    }

    fn children(&self) -> Option<MB> {
        let (_, e) = self.current()?;
        let sub = e.sub?;
        if self.parents.len() >= 16 { return None; }
        let hwnd = HWND(self.hwnd as _);
        init_menu_popup(hwnd, self.parents.is_empty().then_some(HMENU(self.root as _)), HMENU(sub as _), e.pos);
        self.current()?; // app may rebuild or disable this popup during WM_INITMENUPOPUP
        let mut m = MB::default();
        for kid in read_menu(HMENU(sub as _)) {
            if kid.sep { m.sep(); continue; }
            let mut parents = self.parents.clone();
            parents.push((e.pos, sub));
            let action = Action::Native(Self { parents, entry: kid.clone(), ..self.clone() });
            m.add(&kid.text, action, kid.checked, false, kid.disabled, &kid.hint, kid.sub.is_some());
        }
        // An empty lazy menu stays a branch. Never invoke its parent as a command.
        if m.items.is_empty() { m.add("Нет доступных команд", Action::None, false, false, true, "", false); }
        Some(m)
    }

    fn invoke(&self) {
        let Some((parent, e)) = self.current() else { return };
        if e.sub.is_some() { return; }
        unsafe {
            let hwnd = HWND(self.hwnd as _);
            let mut info = MENUINFO { cbSize: std::mem::size_of::<MENUINFO>() as u32, fMask: MIM_STYLE, ..Default::default() };
            if GetMenuInfo(parent, &mut info).is_err() { return; }
            if info.dwStyle.contains(MNS_NOTIFYBYPOS) {
                let _ = PostMessageW(Some(hwnd), WM_MENUCOMMAND, WPARAM(e.pos as usize), LPARAM(parent.0 as isize));
            } else if e.id <= u16::MAX as u32 {
                let _ = PostMessageW(Some(hwnd), WM_COMMAND, WPARAM(e.id as usize), LPARAM(0));
            }
        }
    }
}

/// Дать программе обновить пункты (серые/галочки), как перед показом её собственного меню. Не ждём дольше 150 мс.
fn init_menu_popup(hwnd: HWND, top: Option<HMENU>, sub: HMENU, pos: u32) {
    unsafe {
        let mut r = 0usize;
        if let Some(t) = top {
            let _ = SendMessageTimeoutW(hwnd, WM_INITMENU, WPARAM(t.0 as usize), LPARAM(0), SMTO_ABORTIFHUNG | SMTO_BLOCK, 150, Some(&mut r));
        }
        let _ = SendMessageTimeoutW(hwnd, WM_INITMENUPOPUP, WPARAM(sub.0 as usize), LPARAM(pos as isize & 0xFFFF), SMTO_ABORTIFHUNG | SMTO_BLOCK, 150, Some(&mut r));
    }
}

unsafe extern "system" fn enum_mon(h: HMONITOR, _: HDC, _: *mut RECT, l: LPARAM) -> BOOL {
    let v = &mut *(l.0 as *mut Vec<(isize, RECT, RECT, bool)>);
    let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    if GetMonitorInfoW(h, &mut mi).as_bool() {
        v.push((h.0 as isize, mi.rcMonitor, mi.rcWork, mi.dwFlags & MONITORINFOF_PRIMARY != 0));
    }
    BOOL(1)
}

/// Мониторы: (HMONITOR, весь экран, рабочая область, основной). Основной первый, остальные слева направо.
fn monitors() -> Vec<(isize, RECT, RECT, bool)> {
    let mut v: Vec<(isize, RECT, RECT, bool)> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(enum_mon), LPARAM(&mut v as *mut _ as isize));
    }
    v.sort_by_key(|m| (!m.3, m.1.left, m.1.top));
    v
}

unsafe extern "system" fn enum_islands(h: HWND, l: LPARAM) -> BOOL {
    let v = &mut *(l.0 as *mut Vec<HWND>);
    if pid_of(h) == GetCurrentProcessId() && class_of(h).starts_with("AquaShellIsland") {
        v.push(h);
    }
    BOOL(1)
}

/// Чёлка должна лежать поверх полосы: поднимаем окна чёлки над нашими (все они TOPMOST).
fn raise_islands() {
    if crate::lockscreen::is_showing() {
        return;
    }
    let mut v: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(enum_islands), LPARAM(&mut v as *mut _ as isize));
        for h in v {
            // Не переставляем зря и не накрываем полноэкранную игру: каждая перестановка TOPMOST над ней может выбить её из полного экрана.
            if !winlist::should_raise_over_others(h, true) {
                continue;
            }
            let _ = SetWindowPos(h, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER);
        }
    }
}

struct PidWins {
    pid: u32,
    out: Vec<HWND>,
}

unsafe extern "system" fn enum_pid(h: HWND, l: LPARAM) -> BOOL {
    let c = &mut *(l.0 as *mut PidWins);
    if pid_of(h) == c.pid && IsWindowVisible(h).as_bool() {
        let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
        let owner = GetWindow(h, GW_OWNER).unwrap_or_default();
        // рабочий стол и панель задач Проводника не трогаем: WM_CLOSE рабочему столу открыл бы окно выключения
        if ex & WS_EX_TOOLWINDOW.0 == 0 && owner.0.is_null() && !is_desktop_class(&class_of(h)) {
            c.out.push(h);
        }
    }
    BOOL(1)
}

/// Видимые главные окна процесса.
fn windows_of(pid: u32) -> Vec<HWND> {
    let mut c = PidWins { pid, out: Vec::new() };
    if pid == 0 {
        return c.out;
    }
    unsafe {
        let _ = EnumWindows(Some(enum_pid), LPARAM(&mut c as *mut _ as isize));
    }
    c.out
}

fn run_hidden(exe: &str, args: &[&str]) {
    use std::os::windows::process::CommandExt;
    let r = std::process::Command::new(exe).args(args).creation_flags(0x0800_0000).spawn();
    if let Err(e) = r {
        crate::log(&format!("строка меню: не запустилось {exe}: {e}"));
    }
}

/// Перенести окно на следующий монитор, сохранив относительное место (развёрнутое остаётся развёрнутым).
fn move_to_next_screen(h: HWND) {
    let mons = monitors();
    if mons.len() < 2 {
        return;
    }
    unsafe {
        if IsHungAppWindow(h).as_bool() {
            return;
        }
        let cur = MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST).0 as isize;
        let i = mons.iter().position(|m| m.0 == cur).unwrap_or(0);
        let (a, b) = (mons[i].2, mons[(i + 1) % mons.len()].2);
        if IsZoomed(h).as_bool() {
            // координаты WINDOWPLACEMENT отсчитываются от одной точки: сдвигаем на разницу рабочих областей
            let mut wp = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
            if GetWindowPlacement(h, &mut wp).is_ok() {
                let (dx, dy) = (b.left - a.left, b.top - a.top);
                let r = &mut wp.rcNormalPosition;
                r.left += dx;
                r.right += dx;
                r.top += dy;
                r.bottom += dy;
                wp.showCmd = SW_SHOWMAXIMIZED.0 as u32;
                let _ = SetWindowPlacement(h, &wp);
            }
            return;
        }
        let mut rc = RECT::default();
        if GetWindowRect(h, &mut rc).is_err() {
            return;
        }
        let (ww, wh) = (rc.right - rc.left, rc.bottom - rc.top);
        let fx = (rc.left - a.left) as f32 / ((a.right - a.left - ww).max(1)) as f32;
        let fy = (rc.top - a.top) as f32 / ((a.bottom - a.top - wh).max(1)) as f32;
        let nw = ww.min(b.right - b.left);
        let nh = wh.min(b.bottom - b.top);
        let x = b.left + ((b.right - b.left - nw) as f32 * fx.clamp(0.0, 1.0)) as i32;
        let y = b.top + ((b.bottom - b.top - nh) as f32 * fy.clamp(0.0, 1.0)) as i32;
        let _ = SetWindowPos(h, None, x, y, nw, nh, SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS);
    }
}

unsafe extern "system" fn on_target_event(_hook: HWINEVENTHOOK, event: u32, h: HWND, obj: i32, child: i32, _thread: u32, _time: u32) {
    if obj != OBJID_WINDOW.0 || child != 0 {
        return;
    }
    let key = h.0 as isize;
    // закрытие и скрытие окна из строки; движение только если окно сменило монитор (дёшево: без отправки)
    let fire = TARGETS.with(|t| {
        t.try_borrow()
            .map(|v| v.iter().any(|&(w, mon)| w == key && (event != EVENT_OBJECT_LOCATIONCHANGE || MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST).0 as isize != mon)))
            .unwrap_or(false)
    });
    if !fire {
        return;
    }
    let n = NOTIFY.with(|c| c.get());
    if n != 0 {
        let _ = PostMessageW(Some(HWND(n as *mut _)), WM_APP_FG, WPARAM(0), LPARAM(0));
    }
}

/// Следить за окнами из строк всех мониторов: (окно, pid, монитор). Хуки только на процессы этих окон,
/// старые снимаются, одинаковые не ставятся заново. Пустой список снимает всё (shutdown).
fn watch_targets(list: &[(isize, u32, isize)]) {
    unsafe {
        let own = GetCurrentProcessId();
        TARGETS.with(|t| {
            if let Ok(mut v) = t.try_borrow_mut() {
                *v = list.iter().filter(|x| x.0 > 0).map(|x| (x.0, x.2)).collect();
            }
        });
        let mut want: Vec<u32> = Vec::new();
        for &(h, pid, _) in list {
            if h > 0 && pid != 0 && pid != own && !want.contains(&pid) {
                want.push(pid);
            }
        }
        TARGET_HOOKS.with(|th| {
            let Ok(mut v) = th.try_borrow_mut() else { return };
            v.retain(|&(pid, a, b)| {
                if want.contains(&pid) {
                    return true;
                }
                for x in [a, b] {
                    if x != 0 {
                        let _ = UnhookWinEvent(HWINEVENTHOOK(x as *mut _));
                    }
                }
                false
            });
            for pid in want {
                if v.iter().any(|x| x.0 == pid) {
                    continue;
                }
                let a = SetWinEventHook(EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE, None, Some(on_target_event), pid, 0, WINEVENT_OUTOFCONTEXT);
                let b = SetWinEventHook(EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE, None, Some(on_target_event), pid, 0, WINEVENT_OUTOFCONTEXT);
                v.push((pid, a.0 as isize, b.0 as isize));
            }
        });
    }
}

/// Окно программы ещё живо и видно (не закрыто, не спрятано, не свёрнуто в трей).
fn alive(h: isize) -> bool {
    h != 0 && unsafe { IsWindow(Some(HWND(h as *mut _))).as_bool() && IsWindowVisible(HWND(h as *mut _)).as_bool() }
}

fn cloaked(h: HWND) -> bool {
    let mut v: u32 = 0;
    unsafe {
        windows::Win32::Graphics::Dwm::DwmGetWindowAttribute(h, windows::Win32::Graphics::Dwm::DWMWA_CLOAKED, &mut v as *mut u32 as *mut _, 4).is_ok() && v != 0
    }
}

fn frame_bounds(h: HWND, fallback: RECT) -> RECT {
    let mut frame = RECT::default();
    let r = unsafe { DwmGetWindowAttribute(h, DWMWA_EXTENDED_FRAME_BOUNDS, (&mut frame as *mut RECT).cast(), std::mem::size_of::<RECT>() as u32) };
    if r.is_ok() && frame.right > frame.left && frame.bottom > frame.top {
        frame
    } else {
        fallback
    }
}

fn covers_monitor(frame: RECT, mon: RECT) -> bool {
    frame.left <= mon.left && frame.top <= mon.top && frame.right >= mon.right && frame.bottom >= mon.bottom
}

/// Границы полноэкранного окна без невидимой рамки DWM.
fn fullscreen_foreground() -> Option<RECT> {
    unsafe {
        let fg = GetForegroundWindow();
        if !alive(fg.0 as isize) || IsIconic(fg).as_bool() || pid_of(fg) == GetCurrentProcessId() {
            return None;
        }
        let style = GetWindowLongW(fg, GWL_STYLE) as u32;
        let ex = GetWindowLongW(fg, GWL_EXSTYLE) as u32;
        // Игра на весь монитор с остатками рамки на время запуска всё равно полноэкранная.
        let game = winlist::is_game_window(fg);
        if (!game && (style & WS_CAPTION.0 == WS_CAPTION.0 || (style & WS_THICKFRAME.0 != 0 && IsZoomed(fg).as_bool())))
            || ex & WS_EX_TRANSPARENT.0 != 0
        {
            return None;
        }
        let cls = class_of(fg);
        if is_desktop_class(&cls) || is_shell_overlay(fg, &cls) || cloaked(fg) || !winlist::is_on_current_desktop(fg) {
            return None;
        }
        let mut raw = RECT::default();
        GetWindowRect(fg, &mut raw).ok()?;
        Some(frame_bounds(fg, raw))
    }
}

/// Окно программы, которое может стоять в строке: видимое, не свёрнутое, не служебное.
fn is_app_window(h: HWND, own: u32) -> bool {
    unsafe {
        if !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() || (pid_of(h) == own && shell_app(&class_of(h)).is_none()) {
            return false;
        }
        let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
        if ex & WS_EX_TOOLWINDOW.0 != 0 || !GetWindow(h, GW_OWNER).unwrap_or_default().0.is_null() {
            return false;
        }
        let mut rc = RECT::default();
        let _ = GetWindowRect(h, &mut rc);
        if rc.right - rc.left <= 40 || rc.bottom - rc.top <= 40 {
            return false;
        }
        !is_desktop_class(&class_of(h)) && !cloaked(h) && winlist::is_on_current_desktop(h)
    }
}

/// Для каждого монитора из hmons верхнее по Z окно программы на нём (None: там только рабочий стол).
/// Один проход по Z-порядку; монитор окна тот, где большая часть окна.
fn top_windows(hmons: &[isize]) -> Vec<Option<HWND>> {
    let mut out: Vec<Option<HWND>> = vec![None; hmons.len()];
    unsafe {
        let own = GetCurrentProcessId();
        let Ok(mut h) = GetTopWindow(None) else { return out };
        for _ in 0..1000 {
            if out.iter().all(|o| o.is_some()) {
                break;
            }
            if is_app_window(h, own) {
                let m = MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST).0 as isize;
                if let Some(i) = hmons.iter().position(|&x| x == m) {
                    if out[i].is_none() {
                        out[i] = Some(h);
                    }
                }
            }
            h = match GetWindow(h, GW_HWNDNEXT) {
                Ok(n) if !n.0.is_null() => n,
                _ => break,
            };
        }
    }
    out
}

/// Окно всё ещё годится для строки монитора hmon (живо, видно, не свёрнуто и на этом мониторе).
fn on_monitor(h: isize, hmon: isize) -> bool {
    let hwnd = HWND(h as *mut _);
    alive(h) && unsafe { !IsIconic(hwnd).as_bool() && MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST).0 as isize == hmon }
        && !cloaked(hwnd) && winlist::is_on_current_desktop(hwnd)
}

unsafe fn queue_window_move(h: HWND) {
    let n = NOTIFY.with(Cell::get);
    if n == 0 || h.0.is_null() || GetAncestor(h, GA_ROOT) != h {
        return;
    }
    if pid_of(h) == GetCurrentProcessId() && shell_app(&class_of(h)).is_none() {
        return;
    }
    MOVED_WINDOWS.with(|pending| {
        let Ok(mut pending) = pending.try_borrow_mut() else { return };
        let wake = pending.is_empty();
        pending.insert(h.0 as isize);
        if wake && PostMessageW(Some(HWND(n as *mut _)), WM_APP_WINDOW_MOVED, WPARAM(0), LPARAM(0)).is_err() {
            pending.clear();
        }
    });
}

unsafe extern "system" fn on_window_location(_hook: HWINEVENTHOOK, _event: u32, h: HWND, obj: i32, child: i32, _thread: u32, _time: u32) {
    if obj == OBJID_WINDOW.0 && child == CHILDID_SELF as i32 {
        queue_window_move(h);
    }
}

unsafe extern "system" fn on_fg_event(_hook: HWINEVENTHOOK, event: u32, h: HWND, obj: i32, child: i32, _thread: u32, _time: u32) {
    if event == EVENT_SYSTEM_MOVESIZEEND {
        queue_window_move(h);
    }
    if matches!(event, EVENT_OBJECT_CLOAKED | EVENT_OBJECT_UNCLOAKED)
        && (h.0.is_null() || obj != OBJID_WINDOW.0 || child != CHILDID_SELF as i32 || GetAncestor(h, GA_ROOT) != h)
    {
        return;
    }
    // Из окон AquaShell в строку попадают только настройки и «Об этом ПК».
    if event != EVENT_SYSTEM_DESKTOPSWITCH && !h.0.is_null() && pid_of(h) == GetCurrentProcessId() && shell_app(&class_of(h)).is_none() {
        return;
    }
    let n = NOTIFY.with(|c| c.get());
    if n != 0 {
        let msg = if event == EVENT_SYSTEM_DESKTOPSWITCH { WM_APP_DESKTOP_SWITCH } else { WM_APP_FG };
        let _ = PostMessageW(Some(HWND(n as *mut _)), msg, WPARAM(0), LPARAM(0));
    }
}

// ---------------------------------------------------------------- UI Automation в отдельном потоке

enum UReq {
    Query { owner: discovery::Owner, gen: u64 },
    Invoke { owner: discovery::Owner, group: discovery::Item, leaf: Option<discovery::Item> },
    Clear,
    Quit,
}

struct Uia {
    tx: Sender<UReq>,
    results: Arc<Mutex<Answers>>,
    enabled: Arc<std::sync::atomic::AtomicBool>,
}

impl Uia {
    fn start(notify: HWND, active:bool) -> Option<Uia> {
        let (tx, rx) = channel();
        let results: Arc<Mutex<Answers>> = Arc::new(Mutex::new(Vec::new()));
        let enabled=Arc::new(std::sync::atomic::AtomicBool::new(active));
        let gate=enabled.clone();
        let r2 = results.clone();
        let n = notify.0 as isize;
        let spawned = std::thread::Builder::new().name("menubar-uia".into()).spawn(move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| uia_thread(rx, r2, n, gate)));
            if r.is_err() {
                crate::log("строка меню: паника в потоке UI Automation");
            }
        });
        if spawned.is_err() {
            crate::log("строка меню: поток UI Automation не создан");
            return None;
        }
        Some(Uia { tx, results, enabled })
    }
}

const CT_MENUBAR: i32 = 50010;
const CT_MENUITEM: i32 = 50011;
/// в эти элементы заходим при поиске полосы меню (окно, панель, группа, своё, панель инструментов)
const CT_DESCEND: [i32; 5] = [50032, 50033, 50026, 50025, 50021];

struct MenuFilters { headers: IUIAutomationCondition, commands: IUIAutomationCondition }
impl MenuFilters {
    unsafe fn new(auto:&IUIAutomation) -> Result<Self> {
        use windows::Win32::System::Variant::*;
        let filter=|words:&[&str],suffixes:&[&str]|->Result<IUIAutomationCondition>{
            let mut list=Vec::new();
            for w in words { for suffix in suffixes {
                let b=windows::core::BSTR::from(format!("{w}{suffix}").as_str());
                let mut v=VARIANT{Anonymous:VARIANT_0{Anonymous:std::mem::ManuallyDrop::new(VARIANT_0_0{vt:VT_BSTR,Anonymous:VARIANT_0_0_0{bstrVal:std::mem::ManuallyDrop::new(b)},..Default::default()})}};
                let c=auto.CreatePropertyConditionEx(UIA_NamePropertyId,&v,PropertyConditionFlags_IgnoreCase);
                let _=VariantClear(&mut v);
                list.push(Some(c?));
            }}
            auto.CreateOrConditionFromNativeArray(&list)
        };
        Ok(Self{headers:filter(discovery::HEADERS,&[""] )?,commands:filter(discovery::COMMANDS,&["","…","..."])?})
    }
}
#[cfg(test)]
fn uia_menubar(auto: &IUIAutomation, hwnd: isize) -> Result<Vec<(String, IUIAutomationElement)>> {
    unsafe { let f=MenuFilters::new(auto)?; filtered_menubar(auto,hwnd,&f,&std::sync::atomic::AtomicBool::new(true)) }
}
fn filtered_menubar(auto: &IUIAutomation, hwnd: isize, filters:&MenuFilters, gate:&std::sync::atomic::AtomicBool) -> Result<Vec<(String, IUIAutomationElement)>> {
    unsafe {
        let root = auto.ElementFromHandle(HWND(hwnd as *mut _))?;
        let cache = auto.CreateCacheRequest()?;
        let pid=pid_of(HWND(hwnd as *mut _)) as i32;
        if pid==0 {return Ok(Vec::new())}
        cache.AddProperty(UIA_ControlTypePropertyId)?;
        cache.AddProperty(UIA_ProcessIdPropertyId)?;
        // Container traversal needs only control type; do not prefetch labels of window/document content.
        let all = auto.CreateTrueCondition()?;
        let mut queue: std::collections::VecDeque<(IUIAutomationElement, u32)> = std::collections::VecDeque::new();
        queue.push_back((root, 0));
        let mut visited = 0u32;
        let t0 = Instant::now();
        while let Some((el, depth)) = queue.pop_front() {
            visited += 1;
            if !gate.load(std::sync::atomic::Ordering::Acquire) || visited > 300 || t0.elapsed() > Duration::from_millis(1500) {
                break;
            }
            let Ok(kids) = el.FindAllBuildCache(TreeScope_Children, &all, &cache) else { continue };
            let n = kids.Length().unwrap_or(0).min(400);
            for i in 0..n {
                let Ok(k) = kids.GetElement(i) else { continue };
                if k.CachedProcessId().ok()!=Some(pid){continue}
                let ct = k.CachedControlType().map(|c| c.0).unwrap_or(0);
                if ct == CT_MENUBAR {
                    let aid = k.CurrentAutomationId().map(|b| b.display().to_string()).unwrap_or_default();
                    if aid == "SystemMenuBar" {
                        continue;
                    }
                    let mut items = Vec::new();
                    if let Ok(arr) = k.FindAllBuildCache(TreeScope_Children, &filters.headers, &cache) {
                        for j in 0..arr.Length().unwrap_or(0).min(60) {
                            let Ok(it) = arr.GetElement(j) else { continue };
                            if it.CachedProcessId().ok()!=Some(pid){continue}
                            if it.CachedControlType().map(|c| c.0).unwrap_or(0) != CT_MENUITEM {
                                continue;
                            }
                            if !it.CurrentIsEnabled().is_ok_and(|v|v.as_bool()) || !it.CurrentIsOffscreen().is_ok_and(|v|!v.as_bool()){ continue; }
                            let label=it.CurrentName().map(|b| b.display().to_string()).unwrap_or_default();
                            if let Some(name)=discovery::clean_text(&split_menu_text(&label).0,96).filter(|v|discovery::allowed(v,discovery::HEADERS)) { items.push((name,it)); }
                        }
                    }
                    let sys_only = items.len() == 1 && matches!(items[0].0.as_str(), "Система" | "System");
                    if !items.is_empty() && !sys_only {
                        return Ok(items);
                    }
                    continue;
                }
                if depth + 1 < 6 && CT_DESCEND.contains(&ct) {
                    queue.push_back((k, depth + 1));
                }
            }
        }
        Ok(Vec::new())
    }
}

// Read descriptive metadata only after the control type is known. Search/cache
// requests for arbitrary containers deliberately do not request Name or Value.
unsafe fn menu_item_fact(el: &IUIAutomationElement, label: String) -> discovery::Item {
    let val = |v: Result<windows::core::BSTR>| v.ok().and_then(|b| discovery::clean_text(&b.display().to_string(), 40)).unwrap_or_default();
    discovery::Item {
        label,
        accelerator: val(el.CurrentAcceleratorKey()),
        access: val(el.CurrentAccessKey()),
        culture: el.CurrentCulture().ok().and_then(discovery::culture),
        can_activate: el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId).is_ok(),
    }
}
type LiveMenu = Vec<(discovery::Group, IUIAutomationElement, Vec<IUIAutomationElement>)>;
unsafe fn exposed_menu(auto: &IUIAutomation, owner: &discovery::Owner, gate:&std::sync::atomic::AtomicBool, filters:&MenuFilters) -> LiveMenu {
    let deadline = Instant::now()+Duration::from_millis(1700);
    let mut groups=Vec::new();
    if !gate.load(std::sync::atomic::Ordering::Acquire) || !owner_valid(owner) { return groups; }
    let Ok(items)=filtered_menubar(auto,owner.hwnd,filters,gate) else {return groups};
    let Ok(types)=auto.CreateCacheRequest() else {return groups};
    if types.AddProperty(UIA_ControlTypePropertyId).is_err() || types.AddProperty(UIA_ProcessIdPropertyId).is_err(){return groups}

    let mut total=0;
    for (name,el) in items.into_iter().take(discovery::MAX_GROUPS) {
        if !gate.load(std::sync::atomic::Ordering::Acquire) || Instant::now()>deadline {break}
        if el.CurrentIsEnabled().map(|b| !b.as_bool()).unwrap_or(true){continue}
        let mut group=discovery::Group{item:menu_item_fact(&el,name),children:Vec::new()};
        if !discovery::safe_hints(&group.item){group.item.access.clear();group.item.accelerator.clear();}
        group.item.can_activate |= el.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId).is_ok();
        let mut links=Vec::new();
        // Only direct, provider-filtered MenuItem children of safe top-level categories.
        // Never traverse Window, MRU or nested folders. Unknown groups stay native.
        if discovery::read_children(&group.item.label) && gate.load(std::sync::atomic::Ordering::Acquire) {
            if let Ok(a)=el.FindAllBuildCache(TreeScope_Children,&filters.commands,&types) {
                for j in 0..a.Length().unwrap_or(0).min(discovery::MAX_ROWS as i32) {
                    if Instant::now()>deadline || total>=120 || !gate.load(std::sync::atomic::Ordering::Acquire){break}
                    let Ok(c)=a.GetElement(j) else {continue};
                    if c.CachedProcessId().ok()!=Some(owner.pid as i32) || c.CachedControlType().map(|t|t.0).ok()!=Some(CT_MENUITEM){continue}
                    if !c.CurrentIsEnabled().is_ok_and(|b|b.as_bool()) || !c.CurrentIsOffscreen().is_ok_and(|b|!b.as_bool()){continue}
                    let Some(label)=c.CurrentName().ok().and_then(|b| discovery::clean_text(&split_menu_text(&b.display().to_string()).0,96)) else {continue};
                    if !discovery::allowed(&label,discovery::COMMANDS){continue}
                    let row=menu_item_fact(&c,label);
                    if row.accelerator.is_empty() && row.access.is_empty(){continue}
                    if !discovery::safe_hints(&row){continue}
                    group.children.push(row);links.push(c);total+=1;
                }
            }
        }
        groups.push((group,el,links));
    }
    groups
}
fn owner_valid(o:&discovery::Owner)->bool {
    o.pid!=0 && !o.path.is_empty() && pid_of(HWND(o.hwnd as *mut _))==o.pid && exe_path(o.pid).eq_ignore_ascii_case(&o.path)
}
fn result_current(on:bool, active_gen:u64,gen:u64, current:&discovery::Owner, reply:&discovery::Owner)->bool{
    on && active_gen!=0 && active_gen==gen && current==reply
}
type Answers = Vec<(u64,discovery::Owner,Vec<discovery::Group>)>;

fn uia_thread(rx: Receiver<UReq>, results: Arc<Mutex<Answers>>, notify: isize, enabled: Arc<std::sync::atomic::AtomicBool>) {
    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        // все COM-объекты живут внутри uia_loop и освобождаются до CoUninitialize
        uia_loop(rx, results, notify, enabled);
        if hr.is_ok() {
            CoUninitialize();
        }
    }
}

fn uia_loop(rx: Receiver<UReq>, results: Arc<Mutex<Answers>>, notify: isize, enabled: Arc<std::sync::atomic::AtomicBool>) {
    unsafe {
        let auto: IUIAutomation = match CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).or_else(|_| CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)) {
            Ok(a) => a,
            Err(e) => {
                crate::log(&format!("строка меню: UI Automation недоступен: {e}"));
                return;
            }
        };
        if let Ok(a2) = auto.cast::<IUIAutomation2>() {
            let _ = a2.SetConnectionTimeout(800);
            let _ = a2.SetTransactionTimeout(800);
        }
        let Ok(filters)=MenuFilters::new(&auto) else{return};
        let mut memo=discovery::Memo::default();
        while let Ok(first) = rx.recv() {
            // из очереди берём только последний запрос меню для каждого окна (у каждого монитора своё),
            // нажатия все по порядку
            let mut batch = vec![first];
            while let Ok(r) = rx.try_recv() {
                batch.push(r);
            }
            let later_q: Vec<bool> = (0..batch.len())
                .map(|i| match &batch[i] {
                    UReq::Query { owner, .. } => batch[i + 1..].iter().any(|r| matches!(r,UReq::Query{owner:o,..} if o.hwnd==owner.hwnd) || matches!(r,UReq::Clear)),
                    _ => false,
                })
                .collect();
            for (i, req) in batch.into_iter().enumerate() {
                match req {
                    UReq::Quit => return,
                    UReq::Clear => { memo=discovery::Memo::default(); }
                    UReq::Query { owner, gen } => {
                        if later_q[i] || !enabled.load(std::sync::atomic::Ordering::Acquire) || !owner_valid(&owner) {continue}
                        let culture=auto.ElementFromHandle(HWND(owner.hwnd as *mut _)).ok()
                            .and_then(|e|e.CurrentCulture().ok()).and_then(discovery::culture);
                        let version=discovery::revision(&owner.path,culture);
                        let now=Instant::now();
                        let cached=version.as_ref().and_then(|v|memo.get(&owner,v,now));
                        let groups=match cached {
                            Some(groups)=>groups,
                            None=>{
                                let groups=exposed_menu(&auto,&owner,&enabled,&filters).into_iter().map(|x|x.0).collect::<Vec<_>>();
                                if !enabled.load(std::sync::atomic::Ordering::Acquire) || !owner_valid(&owner){continue}
                                if let Some(v)=version{memo.put(owner.clone(),v,now,&groups);}
                                groups
                            }
                        };
                        if let Ok(mut r)=results.lock(){r.retain(|(_,o,_)|o.hwnd!=owner.hwnd);if r.len()>=32 {r.remove(0);}r.push((gen,owner.clone(),groups));}
                        let _=PostMessageW(Some(HWND(notify as *mut _)),WM_APP_UIA,WPARAM(0),LPARAM(0));
                    }
                    UReq::Invoke { owner, group, leaf } => {
                        if !enabled.load(std::sync::atomic::Ordering::Acquire) || !owner_valid(&owner) {continue}
                        // A click is the only activation path. Verify fresh provider identity and
                        // labels; never invoke by a stale cached index or send a guessed key.
                        if !group.can_activate && leaf.is_none(){continue}
                        if leaf.as_ref().is_some_and(|l| !l.can_activate){continue}
                        let live=exposed_menu(&auto,&owner,&enabled,&filters);
                        let mut matching=live.iter().filter(|(g,_,_)|g.item==group);
                        let Some((g,header,links))=matching.next() else {continue};
                        if matching.next().is_some() || !owner_valid(&owner) || !enabled.load(std::sync::atomic::Ordering::Acquire) {continue}
                        if let Some(want)=&leaf {
                            let mut matches=g.children.iter().enumerate().filter(|(_,r)|*r==want);
                            let Some((idx,_))=matches.next() else {continue};
                            if matches.next().is_some(){continue}
                            if let Some(el)=links.get(idx) {
                                if el.CurrentIsEnabled().is_ok_and(|v|v.as_bool()) {
                                    let _=el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId).and_then(|p|p.Invoke());
                                }
                            }
                        } else {
                            let _=header.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
                                .and_then(|p|p.Expand()).or_else(|_|header.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId).and_then(|p|p.Invoke()));
                        }
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------- построитель наших меню

#[derive(Clone, Default)]
struct MB {
    items: Vec<MenuItem>,
    extras: Vec<menu::Extra>,
    actions: Vec<Action>,
}

impl std::fmt::Debug for MB {
    fn fmt(&self, f:&mut std::fmt::Formatter<'_>)->std::fmt::Result { write!(f, "Menu({} rows)", self.items.len()) }
}

impl MB {
    fn add(&mut self, text: &str, act: Action, checked: bool, danger: bool, disabled: bool, hint: &str, submenu: bool) {
        let id = self.items.len() as u32 + 1;
        self.items.push(MenuItem { id, text: text.into(), glyph: None, checked, danger, separator: false });
        self.extras.push(menu::Extra { disabled, submenu, hint: hint.into(), image: None });
        self.actions.push(act);
    }
    fn item(&mut self, text: &str, act: Action) {
        self.add(text, act, false, false, false, "", false);
    }
    fn sep(&mut self) {
        if self.items.last().map(|i| i.separator).unwrap_or(true) {
            return;
        }
        self.items.push(MenuItem { id: 0, text: String::new(), glyph: None, checked: false, danger: false, separator: true });
        self.extras.push(menu::Extra::default());
        self.actions.push(Action::None);
    }
    /// Keep tall menus usable, including commands beyond the first monitor-height page.
    fn limit(&mut self, rows: usize) {
        if self.items.len() > rows && rows > 2 {
            let n = rows - 1;
            let mut rest = MB { items: self.items.split_off(n), extras: self.extras.split_off(n), actions: self.actions.split_off(n) };
            for (i, row) in rest.items.iter_mut().enumerate() { if !row.separator { row.id = i as u32 + 1; } }
            self.add("Ещё…", Action::Page(Arc::new(rest)), false, false, false, "", true);
        }
    }
}

// ---------------------------------------------------------------- запуск и цикл

fn register_class(hinst: HINSTANCE) -> bool {
    if CLASS_OK.with(|c| c.get()) {
        return true;
    }
    unsafe {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        if RegisterClassExW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            crate::log("строка меню: RegisterClassExW не удался");
            return false;
        }
    }
    CLASS_OK.with(|c| c.set(true));
    true
}

/// Создать полосы на всех мониторах. Вызывать на UI-потоке после чёлки и дока.
pub fn start(hinst: HINSTANCE) {
    if !flag("menubar", true) {
        return;
    }
    if BARS.with(|b| b.borrow().is_some()) {
        return;
    }
    let t0 = Instant::now();
    if !register_class(hinst) {
        return;
    }
    let mut sh = Shared::new();
    sh.reserve = flag("menubar_reserve", true);
    sh.app_menus = flag("menubar_app_menus", true);
    sh.discover = flag(DISCOVERY_PREF, false);
    sh.visible_mode = std::env::args().any(|a| a == "--visible") || crate::setting("dock_visible").as_deref() == Some("1");
    let ui = crate::ui_size();
    let mut bars = Vec::new();
    for (hmon, mon, _work, _primary) in monitors() {
        let mut dx = 96u32;
        let mut dy = 96u32;
        unsafe {
            let _ = GetDpiForMonitor(HMONITOR(hmon as *mut _), MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        }
        let dpi = dx as f32 / 96.0;
        match Bar::new(hinst, hmon, mon, dpi, dpi * ui, (mon.right - mon.left) as u32, !sh.visible_mode) {
            Ok(b) => bars.push(b),
            Err(e) => crate::log(&format!("строка меню на мониторе: {e}")),
        }
    }
    if bars.is_empty() {
        return;
    }
    let notify = bars[0].hwnd;
    NOTIFY.with(|c| c.set(notify.0 as isize));
    let hook = unsafe { SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, None, Some(on_fg_event), 0, 0, WINEVENT_OUTOFCONTEXT) };
    if hook.0.is_null() {
        crate::log("строка меню: хук смены активного окна не поставился");
    }
    // строка каждого монитора показывает программу своего экрана: окно перетащили, свернули или развернули
    // без смены активного (редкие события, без отправки в чужие процессы)
    let mut move_hooks: Vec<HWINEVENTHOOK> = unsafe {
        [
            (EVENT_SYSTEM_DESKTOPSWITCH, EVENT_SYSTEM_DESKTOPSWITCH),
            (EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZEEND),
            (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
            (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
        ]
            .iter()
            .map(|&(a, b)| SetWinEventHook(a, b, None, Some(on_fg_event), 0, 0, WINEVENT_OUTOFCONTEXT))
            .filter(|h| !h.0.is_null())
            .collect()
    };
    let location = unsafe {
        SetWinEventHook(EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE, None, Some(on_window_location), 0, 0, WINEVENT_OUTOFCONTEXT)
    };
    if location.0.is_null() {
        crate::log("строка меню: хук изменения геометрии окна не поставился");
    } else {
        move_hooks.push(location);
    }
    let audio = crate::audio::Audio::new(notify);
    sh.vol = audio.volume();
    let uia = if sh.discover && sh.app_menus { Uia::start(notify, true) } else { None };
    let tc = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    TASKBAR_MSG.with(|c| c.set(tc));
    let mut all = Bars { bars, sh, hook, move_hooks, audio: Some(audio), uia, open: None, tray_icons: Vec::new(), popup_click: None, taskbar_created: tc };
    all.update_fullscreen();
    all.on_foreground();
    all.update_lang();
    for b in all.bars.iter_mut() {
        b.add_appbar(all.sh.reserve);
    }
    all.relayout();
    for b in all.bars.iter_mut() {
        // первый кадр до показа: окно появляется уже нарисованным
        b.frame(&all.sh, None);
    }
    unsafe {
        let now = GetLocalTime();
        SetTimer(Some(notify), T_CLOCK, ms_to_next_minute(&now), None);
        SetTimer(Some(notify), T_SLOW, 1000, None);
    }
    let hwnds: Vec<HWND> = all.bars.iter().filter(|b| !b.hidden).map(|b| b.hwnd).collect();
    let moves: Vec<(HWND, RECT)> = all.bars.iter_mut().filter_map(|b| b.want_pos.take().map(|r| (b.hwnd, r))).collect();
    BARS.with(|b| *b.borrow_mut() = Some(all));
    for (h, r) in moves {
        defer(Deferred::Pos(h, r));
    }
    for h in hwnds {
        defer(Deferred::Show(h, SW_SHOWNOACTIVATE));
    }
    defer(Deferred::RaiseIslands);
    run_deferred();
    crate::log(&format!("строка меню: запуск {} мс", t0.elapsed().as_millis()));
}

pub fn wants_frames() -> bool {
    with_bars(|all| {
        all.sync_island_gaps();
        all.bars.iter().any(|b| b.wants_frames())
    }).unwrap_or(false)
}

/// Обновить видимость строки и вернуть те же границы для чёлки.
pub(crate) fn sync_fullscreen() -> Option<RECT> {
    let fullscreen = fullscreen_foreground();
    if with_bars(|bars| bars.set_fullscreen(fullscreen)).is_some() {
        run_deferred();
    }
    fullscreen
}

pub fn frame() {
    with_bars(|all| {
        all.sync_island_gaps();
        let open = all.open.as_ref().map(|o| (o.bar, o.kind));
        for (i, b) in all.bars.iter_mut().enumerate() {
            if b.wants_frames() {
                b.frame(&all.sh, open.filter(|o| o.0 == i).map(|o| o.1));
            }
        }
    });
    run_deferred();
}

/// Снять резерв места (обязательно при выходе), остановить захват фона, закрыть окна.
pub fn shutdown() {
    let taken = BARS.with(|b| b.try_borrow_mut().ok().and_then(|mut g| g.take()));
    if let Some(all) = taken {
        NOTIFY.with(|c| c.set(0));
        MOVED_WINDOWS.with(|pending| pending.borrow_mut().clear());
        watch_targets(&[]);
        unsafe {
            if !all.hook.0.is_null() {
                let _ = UnhookWinEvent(all.hook);
            }
            for h in &all.move_hooks {
                let _ = UnhookWinEvent(*h);
            }
        }
        if let Some(u) = &all.uia {
            u.enabled.store(false, std::sync::atomic::Ordering::Release);
            let _ = u.tx.send(UReq::Quit);
        }
        for b in all.bars {
            b.remove_appbar();
            if let Some(bd) = b.backdrop {
                bd.stop();
            }
            unsafe {
                let _ = DestroyWindow(b.hwnd);
            }
        }
    }
}

/// Перечитать ключи menubar, menubar_reserve, menubar_app_menus.
pub fn reload_settings() {
    let on = flag("menubar", true);
    let exists = BARS.with(|b| b.try_borrow().map(|g| g.is_some()).unwrap_or(true));
    if !exists {
        if on {
            if let Ok(h) = unsafe { GetModuleHandleW(None) } {
                start(h.into());
            }
        }
        return;
    }
    let n = NOTIFY.with(|c| c.get());
    if n != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(n as *mut _)), WM_APP_RELOAD, WPARAM(0), LPARAM(0));
        }
    }
}

fn reload_now() {
    if !flag("menubar", true) {
        shutdown();
        return;
    }
    with_bars(|all| {
        let reserve = flag("menubar_reserve", true);
        let menus = flag("menubar_app_menus", true);
        let logical = configured_height();
        let mut resized = false;
        for b in &mut all.bars {
            let h = height_px(logical, b.s);
            if h == b.g.h { continue; }
            let mut rc = b.mon;
            unsafe { let _ = GetWindowRect(b.hwnd, &mut rc); }
            if let Err(e) = b.g.resize_height(h) {
                crate::log(&format!("строка меню: не удалось изменить высоту: {e}"));
                continue;
            }
            rc.right = rc.left + b.g.w as i32;
            rc.bottom = rc.top + h as i32;
            b.want_pos = Some(rc);
            b.last_appbar = None;
            b.set_appbar_pos(reserve);
            if let Some(pos) = b.want_pos.take() {
                if b.backdrop.is_none() {
                    if let Some(gl) = &b.glass { gl.backdrop_from_wallpaper(&b.g, b.mon, pos); }
                }
                defer(Deferred::Pos(b.hwnd, pos));
            }
            b.need_frame = true;
            resized = true;
        }
        if resized {
            all.relayout();
            defer(Deferred::RaiseIslands);
        }
        if reserve != all.sh.reserve {
            all.sh.reserve = reserve;
            for b in all.bars.iter_mut() {
                b.last_appbar = None;
                b.set_appbar_pos(reserve);
                if !reserve {
                    // без резерва: отдать место (ABM_REMOVE), но остаться зарегистрированными ради ABN_FULLSCREENAPP
                    b.remove_appbar();
                    b.appbar = false;
                    b.add_appbar(false);
                }
                if let Some(r) = b.want_pos.take() {
                    defer(Deferred::Pos(b.hwnd, r));
                }
            }
            defer(Deferred::RaiseIslands);
        }
        let discover=flag(DISCOVERY_PREF,false);
        if menus != all.sh.app_menus || discover != all.sh.discover {
            all.sh.app_menus = menus;
            all.sh.discover = discover;
            if discover && menus {
                if all.uia.is_none(){ all.uia=Uia::start(all.bars[0].hwnd,true); }
            } else if let Some(u)=all.uia.take() {
                u.enabled.store(false,std::sync::atomic::Ordering::Release);
                let _=u.tx.send(UReq::Clear);
                let _=u.tx.send(UReq::Quit);
                if let Ok(mut r)=u.results.lock(){r.clear();}
            }
            for i in 0..all.bars.len() {
                all.invalidate(i);
            }
            all.on_foreground();
        }
    });
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let busy = BARS.with(|b| b.try_borrow_mut().is_err());
    if busy {
        // повторный вход: свои сообщения не теряем, а переотправляем
        let tc = TASKBAR_MSG.with(|c| c.get());
        if ((0x8000..0xC000).contains(&msg) && msg != WM_APP_MENU) || (tc != 0 && msg == tc) {
            unsafe {
                let _ = PostMessageW(Some(hwnd), msg, wp, lp);
            }
            return LRESULT(0);
        }
        if msg == WM_APP_MENU {
            unsafe {
                let _ = PostMessageW(Some(hwnd), msg, wp, lp);
            }
            return LRESULT(0);
        }
        return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
    }
    if msg == WM_APP_RELOAD {
        // тоже под catch_unwind: паника не должна пройти через extern "system" (это abort всего процесса)
        if std::panic::catch_unwind(reload_now).is_err() {
            crate::log("строка меню: паника при перечитывании настроек");
        }
        run_deferred();
        return LRESULT(0);
    }
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if matches!(msg, WM_APP_FG | WM_APP_DESKTOP_SWITCH) {
            // Спрятать строку до чтения меню нового приложения.
            sync_fullscreen();
        }
        with_bars(|b| b.on_message(hwnd, msg, wp, lp)).flatten()
    }));
    run_deferred();
    match r {
        Ok(Some(res)) => res,
        Ok(None) => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
        Err(_) => {
            crate::log("строка меню: паника в обработчике окна");
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
    }
}

// ---------------------------------------------------------------- общее состояние: активная программа, меню

impl Bars {
    fn bar_of(&self, hwnd: HWND) -> Option<usize> {
        self.bars.iter().position(|b| b.hwnd == hwnd)
    }

    fn relayout(&mut self) {
        for b in self.bars.iter_mut() {
            b.layout(&self.sh);
            b.need_frame = true;
        }
        self.sync_pills();
    }

    fn sync_island_gaps(&mut self) {
        let mut changed = false;
        for b in &mut self.bars {
            let half = crate::island::menubar_half_gap(b.hmon);
            if half != b.island_half_gap {
                b.island_half_gap = half;
                b.layout(&self.sh);
                b.need_frame = true;
                changed = true;
            }
        }
        if changed {
            self.sync_pills();
        }
    }

    fn sync_pills(&mut self) {
        let open = self.open.as_ref().map(|o| (o.bar, o.kind));
        for (i, b) in self.bars.iter_mut().enumerate() {
            let t = open.filter(|o| o.0 == i).map(|o| o.1).or(b.hover);
            b.set_pill(t);
        }
    }

    /// Строку монитора i надо перечитать при ближайшем on_foreground.
    fn invalidate(&mut self, i: usize) {
        if let Some(b) = self.bars.get_mut(i) {
            b.app.fg = -1;
            b.app.desktop = false;
        }
    }

    /// Активное окно сменилось (или окно переехало, свернулось, закрылось): у каждой полосы своя программа.
    /// Правило: окно переднего плана, если оно на этом мониторе; иначе верхнее по Z окно программы на этом
    /// мониторе; иначе Finder (рабочий стол). Пока впереди наше окно (меню, панель), строки не меняются,
    /// если их окна живы и на своих мониторах.
    fn on_foreground(&mut self) {
        let fg = unsafe { GetForegroundWindow() };
        let own = unsafe { GetCurrentProcessId() };
        let mut overlay = fg.0.is_null();
        let mut fg_root = HWND::default();
        let mut fg_mon = 0isize;
        let mut fg_desktop = false;
        if !overlay {
            fg_root = unsafe { GetAncestor(fg, GA_ROOT) };
            if fg_root.0.is_null() {
                fg_root = fg;
            }
            let cls = class_of(fg_root);
            fg_desktop = is_desktop_class(&cls);
            overlay = if pid_of(fg_root) == own {
                shell_app(&cls).is_none()
            } else {
                !fg_desktop && is_shell_overlay(fg_root, &cls)
            };
        }
        if !overlay {
            if fg_desktop || winlist::is_on_current_desktop(fg_root) {
                self.sh.fg = fg_root.0 as isize;
            } else {
                self.sh.fg = 0;
            }
            fg_mon = if fg_desktop {
                // щелчок по рабочему столу: Finder на том экране, где курсор
                let mut pt = POINT::default();
                unsafe {
                    let _ = GetCursorPos(&mut pt);
                    MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST).0 as isize
                }
            } else if self.sh.fg != 0 {
                unsafe { MonitorFromWindow(fg_root, MONITOR_DEFAULTTONEAREST).0 as isize }
            } else {
                0
            };
        }
        let hmons: Vec<isize> = self.bars.iter().map(|b| b.hmon).collect();
        let mut tops: Option<Vec<Option<HWND>>> = None;
        let mut changed = false;
        for i in 0..self.bars.len() {
            let hm = hmons[i];
            let cur = &self.bars[i].app;
            let want = if !overlay && fg_mon == hm {
                if fg_desktop {
                    HWND::default()
                } else {
                    fg_root
                }
            } else if overlay && cur.fg != -1 && (cur.desktop || on_monitor(cur.fg, hm)) {
                // впереди наше окно (меню, панель): программа этого экрана остаётся, пока её окно здесь
                continue;
            } else {
                tops.get_or_insert_with(|| top_windows(&hmons))[i].unwrap_or_default()
            };
            if self.bars[i].app.fg == want.0 as isize {
                continue;
            }
            self.set_bar_app(i, want);
            changed = true;
        }
        let list: Vec<(isize, u32, isize)> = self.bars.iter().map(|b| (b.app.fg, b.app.pid, b.hmon)).collect();
        watch_targets(&list);
        self.update_lang();
        if changed {
            self.relayout();
        }
    }

    /// Прочитать программу окна root (null: рабочий стол) в строку монитора i: имя, источник меню, действия.
    fn set_bar_app(&mut self, i: usize, root: HWND) {
        let key = root.0 as isize;
        let mut a = AppState::new();
        a.fg = key;
        if !root.0.is_null() {
            let cls = class_of(root);
            a.pid = pid_of(root);
            if let Some((source, name)) = shell_app(&cls).filter(|_| a.pid == unsafe { GetCurrentProcessId() }) {
                a.desktop = false;
                a.app = name.into();
                a.source = source;
                if self.sh.app_menus && source == Source::ShellSettings {
                    a.tops.push("Окно".into());
                }
                self.bars[i].app = a;
                return;
            }
            a.desktop = is_desktop_class(&cls);
            a.path = exe_path(a.pid);
        }
        let exe_l = a.path.to_lowercase();
        let file = exe_l.rsplit('\\').next().unwrap_or("").to_string();
        a.app = if a.desktop || file == "explorer.exe" {
            "Finder".into()
        } else {
            let id = if file == "applicationframehost.exe" { aumid_of(root).unwrap_or_else(|| a.path.clone()) } else { a.path.clone() };
            if let Some(n) = self.sh.names.get(&id) {
                n.clone()
            } else {
                let mut n = crate::icons::display_name(&id);
                if n.trim().is_empty() {
                    n = exe_stem(&a.path);
                }
                if n.trim().is_empty() {
                    n = "Программа".into();
                }
                self.sh.names.insert(id, n.clone());
                n
            }
        };
        a.exe = file.clone();
        a.actions = if a.desktop { &[] } else { appactions::for_exe(&a.path) };
        a.source = Source::Generic;
        if !self.sh.app_menus {
            a.source = Source::Off;
        } else if !a.desktop && a.actions.is_empty() {
            let hm = unsafe { GetMenu(root) };
            let entries = read_menu(hm);
            if entries.iter().any(|e| !e.sep) {
                a.source = Source::Win32(hm.0 as isize);
                a.tops = entries.iter().filter(|e| !e.sep).map(|e| e.text.clone()).collect();
                a.win32 = entries.into_iter().filter(|e| !e.sep).collect();
            } else if self.sh.discover && !appactions::is_codex_desktop(&a.path) && !UIA_SKIP.contains(&file.as_str()) && self.uia.is_some() && a.pid!=0 && !a.path.is_empty() {
                self.sh.uia_gen = self.sh.uia_gen.wrapping_add(1).max(1);
                a.scan_gen=self.sh.uia_gen;
                a.scan_at=Some(Instant::now());
                a.source=Source::Pending;
                unsafe { SetTimer(Some(self.bars[0].hwnd), T_UIA, 450, None); }
                let owner=discovery::Owner{hwnd:key,pid:a.pid,path:a.path.clone()};
                if let Some(u)=&self.uia { let _=u.tx.send(UReq::Query{owner,gen:a.scan_gen}); }
            }
        }
        if a.source == Source::Generic && !a.desktop {
            a.tops = generic_tops(a.actions);
        }
        self.bars[i].app = a;
    }

    fn uia_results(&mut self) {
        let got: Answers = self.uia.as_ref().and_then(|u| u.results.lock().ok().map(|mut r| std::mem::take(&mut *r))).unwrap_or_default();
        let mut changed=false;
        for (gen,owner,groups) in got {
            if !self.sh.discover || !self.sh.app_menus || !owner_valid(&owner){continue}
            for b in &mut self.bars {
                let current=discovery::Owner{hwnd:b.app.fg,pid:b.app.pid,path:b.app.path.clone()};
                if !result_current(b.app.actions.is_empty(),b.app.scan_gen,gen,&current,&owner){continue}
                let (src,tops)=if groups.is_empty(){(Source::Generic,generic_tops(b.app.actions))}else{(Source::Uia,groups.iter().map(|g|g.item.label.clone()).collect())};
                changed |= src!=b.app.source || tops!=b.app.tops || groups!=b.app.discovered;
                b.app.source=src; b.app.tops=tops; b.app.discovered=groups.clone();
            }
        }
        if changed {
            self.relayout();
        }
    }

    fn update_lang(&mut self) {
        let fg = if self.sh.fg != 0 { HWND(self.sh.fg as *mut _) } else { unsafe { GetForegroundWindow() } };
        let h = current_hkl(fg);
        if h != self.sh.hkl {
            self.sh.hkl = h;
            self.sh.lang = lang_code(h);
            self.relayout();
        }
    }

    /// Подпись Surround у громкости: «5.1» или «7.1», пока движок играет. Статус читает файл, поэтому раз в 3 с.
    fn update_surround(&mut self) {
        if self.sh.sur51_at.is_some_and(|t| t.elapsed().as_millis() < SUR51_MS) {
            return;
        }
        self.sh.sur51_at = Some(Instant::now());
        let label = if crate::plugins::enabled("surround") {
            crate::surround::active_layout().unwrap_or("")
        } else {
            ""
        };
        if label != self.sh.sur51 {
            self.sh.sur51 = label.to_string();
            self.relayout();
        }
    }

    fn update_clock(&mut self) {
        let now = unsafe { GetLocalTime() };
        let t = clock_text(&now);
        if t != self.sh.clock {
            self.sh.clock = t;
            self.relayout();
        }
        unsafe {
            SetTimer(Some(self.bars[0].hwnd), T_CLOCK, ms_to_next_minute(&now), None);
        }
    }

    fn update_fullscreen(&mut self) {
        self.set_fullscreen(fullscreen_foreground());
    }

    fn set_fullscreen(&mut self, fullscreen: Option<RECT>) {
        for b in &mut self.bars {
            let full = fullscreen.is_some_and(|frame| covers_monitor(frame, b.mon));
            if full == b.hidden {
                continue;
            }
            b.hidden = full;
            if let Some(bd) = &b.backdrop {
                bd.set_fps(1);
            }
            b.need_frame = !full;
            defer(Deferred::Show(b.hwnd, if full { SW_HIDE } else { SW_SHOWNOACTIVATE }));
            if !full {
                defer(Deferred::RaiseIslands);
            }
        }
    }

    fn keep_windows_below_bar(&mut self) {
        let moved = MOVED_WINDOWS.with(|pending| std::mem::take(&mut *pending.borrow_mut()));
        let fg = unsafe { GetForegroundWindow() };
        if moved.contains(&(fg.0 as isize)) || moved.contains(&(unsafe { GetAncestor(fg, GA_ROOT) }.0 as isize)) {
            self.update_fullscreen();
        }
        for key in moved {
            self.keep_window_below_bar(HWND(key as *mut _));
        }
    }

    fn keep_window_below_bar(&self, h: HWND) {
        unsafe {
            if GetAncestor(h, GA_ROOT) != h || !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() || IsZoomed(h).as_bool() {
                return;
            }
            let hmon = MonitorFromWindow(h, MONITOR_DEFAULTTONULL).0 as isize;
            let Some(bar) = self.bars.iter().find(|b| b.hmon == hmon) else { return };
            let mut raw = RECT::default();
            let mut strip = RECT::default();
            if GetWindowRect(h, &mut raw).is_err() || GetWindowRect(bar.hwnd, &mut strip).is_err() || raw.top >= strip.bottom {
                return;
            }
            let style = GetWindowLongW(h, GWL_STYLE) as u32;
            let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
            if ex & (WS_EX_NOACTIVATE.0 | WS_EX_TRANSPARENT.0) != 0 {
                return;
            }
            let captioned = style & WS_CAPTION.0 == WS_CAPTION.0;
            if !captioned && style & WS_THICKFRAME.0 == 0
                && (ex & WS_EX_TOOLWINDOW.0 != 0 || !GetWindow(h, GW_OWNER).unwrap_or_default().0.is_null())
            {
                return;
            }
            let cls = class_of(h);
            if (pid_of(h) == GetCurrentProcessId() && shell_app(&cls).is_none())
                || is_desktop_class(&cls) || is_shell_overlay(h, &cls)
            {
                return;
            }
            let frame = frame_bounds(h, raw);
            // Игры и всё, что Windows считает полным экраном (в том числе при запуске игры),
            // не сдвигаем: сдвиг на высоту строки выбивает игру из полного экрана и сворачивает её.
            if frame.top >= strip.bottom || (!captioned && covers_monitor(frame, bar.mon))
                || winlist::is_game_window(h) || winlist::user_busy_fullscreen() || winlist::foreground_fullscreen_on(bar.mon)
                || cloaked(h) || !winlist::is_on_current_desktop(h)
            {
                return;
            }
            // SetWindowPos принимает координату с невидимой рамкой, а ограничение относится к видимой.
            defer(Deferred::MoveApp(h, raw.left, raw.top + strip.bottom - frame.top));
        }
    }

    // ---------------- открытие меню

    fn menu_pos(&self, bar: usize, kind: Kind) -> Option<(i32, i32, f32, HWND)> {
        let b = self.bars.get(bar)?;
        let sl = b.slots.iter().find(|s| s.kind == kind)?;
        let mut wr = RECT::default();
        unsafe {
            let _ = GetWindowRect(b.hwnd, &mut wr);
        }
        Some((wr.left + sl.l.round() as i32, wr.top + b.g.h as i32 + (3.0 * b.dpi).round() as i32, b.dpi, b.hwnd))
    }

    fn show_mb(&mut self, bar: usize, kind: Kind, mut mb: MB, at: Option<(i32, i32, f32, HWND)>) {
        let Some((x, y, scale, owner)) = at.or_else(|| self.menu_pos(bar, kind)) else { return };
        if mb.items.is_empty() {
            return;
        }
        let mon_h = self.bars.get(bar).map(|b| b.mon.bottom - y).unwrap_or(800) as f32;
        let rows = ((mon_h - 24.0 * scale) / (34.0 * scale)).floor().max(4.0) as usize;
        mb.limit(rows);
        let width = menu_width(&mb.items, &mb.extras);
        let opts = menu::Opts { extras: mb.extras, align_left: true, width: Some(width) };
        defer(Deferred::Menu { owner, x, y, items: mb.items, scale, opts });
        self.open = Some(Open { kind, bar, ccenter: false, actions: mb.actions, branches: Vec::new(), target: (self.bars[bar].app.fg, self.bars[bar].app.pid), x, y, scale, owner });
        unsafe {
            SetTimer(Some(self.bars[0].hwnd), T_TRACK, 30, None);
        }
        self.sync_pills();
    }

    fn logo_menu() -> MB {
        let mut m = MB::default();
        m.item("Об этом ПК", Action::Do(Cmd::About));
        m.sep();
        m.item("Настройки AquaShell…", Action::Do(Cmd::AquaSettings));
        m.item("Параметры Windows…", Action::Do(Cmd::SysSettings));
        m.item("Диспетчер задач", Action::Do(Cmd::TaskMgr));
        m.sep();
        m.item("Режим сна", Action::Do(Cmd::Sleep));
        m.item("Перезагрузить…", Action::Do(Cmd::AskRestart));
        m.item("Выключить…", Action::Do(Cmd::AskShutdown));
        m.sep();
        m.item("Заблокировать экран", Action::Do(Cmd::Lock));
        m.item("Завершить сеанс…", Action::Do(Cmd::AskLogoff));
        m
    }

    fn confirm_menu(question: &str, yes: &str, act: Cmd) -> MB {
        let mut m = MB::default();
        m.add(question, Action::None, false, false, true, "", false);
        m.sep();
        m.add(yes, Action::Do(act), false, true, false, "", false);
        m.item("Отмена", Action::Do(Cmd::Cancel));
        m
    }

    /// Окно программы из строки монитора bar (None: рабочий стол).
    fn fg_hwnd(&self, bar: usize) -> Option<HWND> {
        let a = &self.bars.get(bar)?.app;
        (a.fg > 0 && !a.desktop).then(|| HWND(a.fg as *mut _))
            .filter(|&h| winlist::is_on_current_desktop(h))
    }

    fn app_menu(&self, bar: usize) -> MB {
        let mut m = MB::default();
        let a = &self.bars[bar].app;
        if matches!(a.source, Source::ShellSettings | Source::ShellAbout) {
            if a.source == Source::ShellSettings {
                m.item("Об этом ПК", Action::Do(Cmd::About));
            }
            m.item("Закрыть", Action::Do(Cmd::CloseWin));
            return m;
        }
        let name = a.app.clone();
        if a.desktop || a.exe == "explorer.exe" {
            m.item("Новое окно Finder", Action::Do(Cmd::NewFinder));
            if a.desktop {
                return m;
            }
            m.sep();
        }
        let zoomed = self.fg_hwnd(bar).map(|h| unsafe { IsZoomed(h).as_bool() }).unwrap_or(false);
        m.item(&format!("Скрыть {name}"), Action::Do(Cmd::Hide));
        m.item("Свернуть в Док", Action::Do(Cmd::Minimize));
        m.item(if zoomed { "Обычный размер окна" } else { "Развернуть на весь экран" }, Action::Do(Cmd::Maximize));
        m.sep();
        m.item("Закрыть окно", Action::Do(Cmd::CloseWin));
        m.add(&format!("Завершить {name}"), Action::Do(Cmd::Quit), false, true, false, "", false);
        m
    }

    /// Пункты действий программы с заголовком меню title (appactions.rs), подпись справа: сочетание клавиш.
    fn add_actions(&self, bar: usize, m: &mut MB, title: &str) {
        for (i, a) in self.bars[bar].app.actions.iter().enumerate() {
            if a.menu == title {
                m.add(a.label, Action::App(i), false, false, false, &a.hint(), false);
            }
        }
    }

    fn window_menu(&self, bar: usize) -> MB {
        let mut m = MB::default();
        if self.bars[bar].app.source == Source::ShellSettings {
            m.item("Свернуть", Action::Do(Cmd::Minimize));
            m.item("Закрыть", Action::Do(Cmd::CloseWin));
            return m;
        }
        let h = self.fg_hwnd(bar);
        let zoomed = h.map(|h| unsafe { IsZoomed(h).as_bool() }).unwrap_or(false);
        let top = h.map(|h| unsafe { GetWindowLongW(h, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0 }).unwrap_or(false);
        // действия программы из «Окно» (например, «Загрузки» браузера) сверху, как в macOS
        self.add_actions(bar, &mut m, "Окно");
        m.sep();
        m.item("Свернуть в Док", Action::Do(Cmd::Minimize));
        m.item(if zoomed { "Обычный размер окна" } else { "Развернуть на весь экран" }, Action::Do(Cmd::Maximize));
        if monitors().len() > 1 {
            m.item("Перенести на другой экран", Action::Do(Cmd::MoveScreen));
        }
        m.sep();
        m.add("Поверх всех окон", Action::Do(Cmd::Topmost), top, false, false, "", false);
        m
    }

    /// Меню действий программы без родного меню («Файл», «История»...).
    fn actions_menu(&self, bar: usize, title: &str) -> MB {
        let mut m = MB::default();
        self.add_actions(bar, &mut m, title);
        m
    }

    /// Меню значков трея: картинка и имя программы, без повторов по (owner, uid).
    fn tray_menu(&mut self) -> MB {
        let mut seen = std::collections::HashSet::new();
        let icons: Vec<crate::tray::TrayIcon> = crate::tray::icons().into_iter().filter(|i| seen.insert((i.owner, i.uid))).take(60).collect();
        let mut m = MB::default();
        for (n, ic) in icons.iter().enumerate() {
            let name = if ic.name.is_empty() { "Значок" } else { ic.name.as_str() };
            m.item(name, Action::Tray(n));
            if let Some(e) = m.extras.last_mut() {
                e.image = crate::tray::image(ic).map(std::sync::Arc::new);
            }
        }
        if m.items.is_empty() {
            m.add("Значков нет", Action::None, false, false, true, "", false);
        }
        crate::log(&format!("трей: меню в строке меню, значков {}", icons.len()));
        self.tray_icons = icons;
        m
    }

    fn lang_menu(&self) -> MB {
        let mut m = MB::default();
        for h in layouts() {
            m.add(&lang_name(h), Action::Layout(h), h == self.sh.hkl, false, false, &lang_code(h), false);
        }
        m
    }

    fn top_action(&self, bar: usize, i: usize) -> Option<(Action, bool, bool, String)> {
        let a = &self.bars.get(bar)?.app;
        match a.source {
            Source::Win32(root) => {
                let e = a.win32.get(i)?.clone();
                let action = Action::Native(NativeItem { hwnd: a.fg, pid: a.pid, root, parents: vec![], entry: e.clone() });
                Some((action, e.sub.is_some(), e.disabled, e.hint))
            }
            Source::Uia => {
                let g = a.discovered.get(i)?;
                if g.children.is_empty() {
                    let owner = discovery::Owner { hwnd: a.fg, pid: a.pid, path: a.path.clone() };
                    Some((Action::Discovered(owner, g.item.clone(), None), false, !g.item.can_activate, g.item.hint()))
                } else { Some((Action::Top(i), true, false, g.item.hint())) }
            }
            _ => Some((Action::Top(i), true, false, String::new())),
        }
    }

    /// Build just the level the user opened. UIA never expands a source app on hover.
    fn children(&self, bar: usize, action: &Action) -> Option<MB> {
        match action {
            Action::Native(row) => row.children(),
            Action::Page(rest) => Some((**rest).clone()),
            Action::Top(i) => {
                let a = &self.bars.get(bar)?.app;
                if a.source == Source::Uia {
                    if !self.sh.discover { return None; }
                    let g = a.discovered.get(*i)?;
                    if g.children.is_empty() { return None; }
                    let owner = discovery::Owner { hwnd: a.fg, pid: a.pid, path: a.path.clone() };
                    let mut m = MB::default();
                    for leaf in &g.children {
                        m.add(&leaf.label, Action::Discovered(owner.clone(),g.item.clone(),Some(leaf.clone())),false,false,!leaf.can_activate,&leaf.hint(),false);
                    }
                    m.sep();
                    m.add("Открыть меню в приложении",Action::Discovered(owner,g.item.clone(),None),false,false,!g.item.can_activate,&g.item.hint(),false);
                    Some(m)
                } else {
                    let t = a.tops.get(*i)?;
                    Some(if t == "Окно" {self.window_menu(bar)} else {self.actions_menu(bar,t)})
                }
            }
            _ => None,
        }
    }

    /// Нажатие на пункт полосы.
    fn activate(&mut self, bar: usize, kind: Kind) {
        if let Some(open) = &self.open {
            let ccenter = open.ccenter;
            let visible = if ccenter { crate::ccenter::is_open() } else { menu::is_open() };
            if open.bar == bar && open.kind == kind && visible {
                self.close_open();
                defer(Deferred::ClosePopup { ccenter });
                return;
            }
            if !visible {
                self.close_open();
            } else if ccenter == kind.is_menu() {
                self.close_open();
                defer(Deferred::ClosePopup { ccenter });
            }
        }
        match kind {
            Kind::Logo => {
                let mb = Self::logo_menu();
                self.show_mb(bar, kind, mb, None);
            }
            Kind::App => {
                let mb = self.app_menu(bar);
                self.show_mb(bar, kind, mb, None);
            }
            Kind::Tray => {
                let mb = self.tray_menu();
                self.show_mb(bar, kind, mb, None);
            }
            Kind::Lang => {
                let mb = self.lang_menu();
                self.show_mb(bar, kind, mb, None);
            }
            Kind::More => {
                let shown = self.bars[bar].slots.iter().filter(|s| matches!(s.kind, Kind::Menu(_))).count();
                let mut mb = MB::default();
                for (i, t) in self.bars[bar].app.tops.iter().enumerate().skip(shown) {
                    if let Some((act, branch, disabled, hint)) = self.top_action(bar, i) {
                        mb.add(t, act, false, false, disabled, &hint, branch);
                    }
                }
                self.show_mb(bar, kind, mb, None);
            }
            Kind::Menu(i) => self.open_top(bar, kind, i, None),
            Kind::Volume | Kind::Control | Kind::Clock => {
                let ck = match kind {
                    Kind::Volume => crate::ccenter::Kind::Volume,
                    Kind::Control => crate::ccenter::Kind::Control,
                    _ => crate::ccenter::Kind::Calendar,
                };
                let b = &self.bars[bar];
                let Some(sl) = b.slots.iter().find(|s| s.kind == kind) else { return };
                let mut wr = RECT::default();
                unsafe {
                    let _ = GetWindowRect(b.hwnd, &mut wr);
                }
                defer(Deferred::CCenter(ck, wr.left + sl.r.round() as i32, wr.top + b.g.h as i32));
                self.open = Some(Open { kind, bar, ccenter: true, actions: Vec::new(), branches: Vec::new(), target: (b.app.fg,b.app.pid), x: 0, y: 0, scale: 1.0, owner: b.hwnd });
                unsafe {
                    SetTimer(Some(self.bars[0].hwnd), T_TRACK, 30, None);
                }
                self.sync_pills();
            }
        }
    }

    fn open_top(&mut self, bar: usize, kind: Kind, i: usize, at: Option<(i32, i32, f32, HWND)>) {
        let Some((act, branch, disabled, _)) = self.top_action(bar,i) else {return};
        if disabled {return}
        if branch {
            if let Some(mb) = self.children(bar, &act) { self.show_mb(bar, kind, mb, at); }
        } else {
            match act {
                Action::Native(n) => n.invoke(),
                Action::Discovered(owner,group,None) if self.sh.discover && self.sh.app_menus =>
                    if let Some(u)=&self.uia { let _=u.tx.send(UReq::Invoke{owner,group,leaf:None}); },
                _ => {}
            }
        }
    }

    /// Выбор пункта нашего меню (id = индекс + 1) или его закрытие (id = 0).
    fn on_menu(&mut self, id: usize, right: bool) {
        if id == 0 {
            if !menu::is_open() && self.open.as_ref().map(|o| !o.ccenter).unwrap_or(false) {
                self.close_open();
            }
            return;
        }
        let Some(open) = self.open.take() else { return };
        if open.ccenter {
            self.open = Some(open);
            return;
        }
        let Some(act) = open.action(id).cloned() else {
            self.close_open();
            return;
        };
        if !self.bars.get(open.bar).is_some_and(|b| (b.app.fg,b.app.pid)==open.target) {
            self.close_open(); return;
        }
        let at = Some((open.x, open.y, open.scale, open.owner));
        let app = self.fg_hwnd(open.bar);
        match act {
            Action::None => {}
            Action::Native(n) => n.invoke(),
            Action::Top(_) | Action::Page(_) => {} // parents are handled by cascade_rows, never dispatched as leaves
            Action::Discovered(owner, group, leaf) => {
                if self.sh.discover && self.sh.app_menus && app.is_some_and(|h|h.0 as isize==owner.hwnd) {
                    if let Some(u)=&self.uia { let _=u.tx.send(UReq::Invoke{owner,group,leaf}); }
                }
            }
            Action::App(i) => {
                if let (Some(h), Some(a)) = (app, self.bars.get(open.bar).and_then(|b| b.app.actions.get(i))) {
                    crate::log(&format!("строка меню: действие «{}» для {}", a.label, self.bars[open.bar].app.exe));
                    appactions::run(h.0 as isize, a);
                }
            }
            Action::Tray(n) => {
                if let Some(ic) = self.tray_icons.get(n).cloned() {
                    crate::tray::click(&ic, if right { crate::tray::Click::Right } else { crate::tray::Click::Left });
                }
            }
            Action::Layout(hkl) => {
                // раскладка для окна, где сейчас ввод (настоящий передний план), а не для окна соседнего экрана
                let h = if self.sh.fg != 0 { HWND(self.sh.fg as *mut _) } else { unsafe { GetForegroundWindow() } };
                if !h.0.is_null() {
                    unsafe {
                        let _ = PostMessageW(Some(h), WM_INPUTLANGCHANGEREQUEST, WPARAM(0), LPARAM(hkl));
                    }
                }
                self.sh.hkl = 0;
                unsafe {
                    SetTimer(Some(self.bars[0].hwnd), T_LANG, 150, None);
                }
            }
            Action::Do(c) => self.run_cmd(c, open.bar, open.kind, at),
        }
        if self.open.is_none() {
            self.close_open();
        }
    }

    fn dismiss_on_empty(&mut self) {
        if let Some(open) = &self.open {
            if !open.ccenter {
                defer(Deferred::ClosePopup { ccenter: false });
            }
            self.close_open();
        }
        if crate::ccenter::is_open() {
            defer(Deferred::ClosePopup { ccenter: true });
        }
        if crate::mixer::is_open() {
            defer(Deferred::CloseMixer);
        }
    }

    fn close_open(&mut self) {
        self.open = None;
        for b in self.bars.iter_mut() {
            b.pressed = None;
            b.hl_p.set(0.0);
            b.need_frame = true;
        }
        self.refresh_hover();
        self.sync_pills();
    }

    /// Где сейчас курсор (после закрытия меню наведение надо пересчитать).
    fn refresh_hover(&mut self) {
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        for b in self.bars.iter_mut() {
            let mut wr = RECT::default();
            unsafe {
                let _ = GetWindowRect(b.hwnd, &mut wr);
            }
            let inside = pt.x >= wr.left && pt.x < wr.right && pt.y >= wr.top && pt.y < wr.bottom;
            b.hover = if inside { b.hit((pt.x - wr.left) as f32) } else { None };
        }
    }

    fn run_cmd(&mut self, c: Cmd, bar: usize, kind: Kind, at: Option<(i32, i32, f32, HWND)>) {
        let app = self.fg_hwnd(bar);
        let pid = self.bars.get(bar).map(|b| b.app.pid).unwrap_or(0);
        unsafe {
            match c {
                Cmd::About => defer(Deferred::About),
                Cmd::AquaSettings => defer(Deferred::AquaSettings),
                Cmd::SysSettings => crate::winlist::launch("ms-settings:", ""),
                Cmd::TaskMgr => crate::winlist::launch("taskmgr.exe", ""),
                Cmd::NewFinder => crate::winlist::launch("explorer.exe", ""),
                Cmd::Sleep => {
                    let _ = std::thread::Builder::new().name("sleep".into()).spawn(|| {
                        std::thread::sleep(Duration::from_millis(300));
                        sys::SetSuspendState(0, 0, 0);
                    });
                }
                Cmd::AskRestart => self.show_mb(bar, kind, Self::confirm_menu("Перезагрузить компьютер?", "Да, перезагрузить", Cmd::Restart), at),
                Cmd::AskShutdown => self.show_mb(bar, kind, Self::confirm_menu("Выключить компьютер?", "Да, выключить", Cmd::Shutdown), at),
                Cmd::AskLogoff => self.show_mb(bar, kind, Self::confirm_menu("Завершить сеанс?", "Да, выйти", Cmd::Logoff), at),
                Cmd::Restart => {
                    crate::log("строка меню: перезагрузка по выбору пользователя");
                    run_hidden("shutdown.exe", &["/r", "/t", "0"]);
                }
                Cmd::Shutdown => {
                    crate::log("строка меню: выключение по выбору пользователя");
                    run_hidden("shutdown.exe", &["/s", "/t", "0"]);
                }
                Cmd::Logoff => {
                    crate::log("строка меню: выход из сеанса по выбору пользователя");
                    run_hidden("shutdown.exe", &["/l"]);
                }
                Cmd::Lock => {
                    crate::lockscreen::request_lock();
                }
                Cmd::Cancel => {}
                Cmd::Hide => {
                    for h in windows_of(pid) {
                        crate::winlist::minimize(h.0 as isize);
                    }
                }
                Cmd::Minimize => {
                    if let Some(h) = app {
                        if self.bars[bar].app.source == Source::ShellSettings {
                            defer(Deferred::Show(h, SW_MINIMIZE));
                        } else {
                            crate::winlist::minimize(h.0 as isize);
                        }
                    }
                }
                Cmd::Maximize => {
                    if let Some(h) = app {
                        let _ = ShowWindowAsync(h, if IsZoomed(h).as_bool() { SW_RESTORE } else { SW_MAXIMIZE });
                    }
                }
                Cmd::CloseWin => {
                    if let Some(h) = app {
                        // закреплённое окно AquaShell не закрывает (pins.rs)
                        if crate::pins::is_pinned(h.0 as isize) {
                            crate::log("строка меню: окно закреплено, «Закрыть окно» пропущено");
                        } else {
                            let _ = PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0));
                        }
                    }
                }
                Cmd::Quit => {
                    // вежливо: WM_CLOSE всем главным окнам программы (несохранённое она спросит сама); закреплённые не трогаем
                    for h in closable(windows_of(pid)) {
                        let _ = PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0));
                    }
                }
                Cmd::MoveScreen => {
                    if let Some(h) = app {
                        // SetWindowPlacement чужому окну синхронный: занятая (ещё не «зависшая») программа
                        // держала бы UI-поток оболочки, поэтому переносим в отдельном коротком потоке
                        let hv = h.0 as isize;
                        let _ = std::thread::Builder::new().name("menubar-move".into()).spawn(move || move_to_next_screen(HWND(hv as *mut _)));
                    }
                }
                Cmd::Topmost => {
                    if let Some(h) = app {
                        let top = GetWindowLongW(h, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0;
                        crate::log(&format!("строка меню: «Поверх всех окон» {} для окна {:#x}", if top { "выключено" } else { "включено" }, h.0 as isize));
                        let _ = SetWindowPos(h, Some(if top { HWND_NOTOPMOST } else { HWND_TOPMOST }), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS);
                    }
                }
            }
        }
    }

    /// Пока открыто наше меню или панель: курсор над соседним пунктом переключает меню (как в macOS).
    fn track(&mut self) {
        let Some(open) = self.open.as_ref() else {
            unsafe {
                let _ = KillTimer(Some(self.bars[0].hwnd), T_TRACK);
            }
            return;
        };
        let (okind, obar, occ) = (open.kind, open.bar, open.ccenter);
        if occ {
            if !crate::ccenter::is_open() {
                self.close_open();
            }
            return;
        }
        if !menu::is_open() {
            self.close_open();
            return;
        }
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        for i in 0..self.bars.len() {
            let mut wr = RECT::default();
            unsafe {
                let _ = GetWindowRect(self.bars[i].hwnd, &mut wr);
            }
            if pt.x < wr.left || pt.x >= wr.right || pt.y < wr.top || pt.y >= wr.bottom {
                continue;
            }
            let hit = self.bars[i].hit((pt.x - wr.left) as f32);
            if let Some(k) = hit {
                if k.is_menu() && (k != okind || i != obar) {
                    if matches!(k, Kind::Menu(_)) && self.bars[i].app.source == Source::Uia {
                        return;
                    }
                    self.activate(i, k);
                }
            }
            return;
        }
    }

    fn on_message(&mut self, hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        let bi = self.bar_of(hwnd)?;
        if msg == self.taskbar_created && msg != 0 {
            // Проводник перезапустился: AppBar надо зарегистрировать заново
            // широковещательное сообщение приходит каждой полосе: регистрируем только эту. Раньше каждая
            // полоса перерегистрировала все, и на 2+ мониторах второй ABM_NEW для уже зарегистрированного окна
            // возвращал 0, appbar оставался false и при выходе ABM_REMOVE не вызывался (резерв висел)
            let reserve = self.sh.reserve;
            let b = &mut self.bars[bi];
            // TaskbarCreated бывает и без настоящего перезапуска Проводника: сначала снимаем старую регистрацию,
            // иначе ABM_NEW вернёт 0 и полоса будет считать себя незарегистрированной
            b.remove_appbar();
            b.appbar = false;
            b.last_appbar = None;
            b.add_appbar(reserve);
            if let Some(r) = b.want_pos.take() {
                defer(Deferred::Pos(b.hwnd, r));
                defer(Deferred::RaiseIslands);
            }
            return Some(LRESULT(0));
        }
        let xy = || ((lp.0 & 0xFFFF) as u16 as i16 as f32, ((lp.0 >> 16) & 0xFFFF) as u16 as i16 as f32);
        match msg {
            WM_MOUSEMOVE => {
                let (x, y) = xy();
                let b = &mut self.bars[bi];
                // реакция только на саму строку: ни полей, ни теней вокруг её прямоугольника
                if !b.on_bar(x, y) {
                    if b.hover.is_some() {
                        b.hover = None;
                        self.sync_pills();
                    }
                    return Some(LRESULT(0));
                }
                if !b.tracking {
                    let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                    unsafe {
                        let _ = TrackMouseEvent(&mut tme);
                    }
                    b.tracking = true;
                }
                let h = b.hit(x);
                if h != b.hover {
                    b.hover = h;
                    self.sync_pills();
                }
                Some(LRESULT(0))
            }
            WM_MOUSELEAVE_ => {
                let b = &mut self.bars[bi];
                b.tracking = false;
                b.hover = None;
                b.pressed = None;
                b.hl_p.set(0.0);
                b.need_frame = true;
                self.sync_pills();
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                let (x, _) = xy();
                let hit = self.bars[bi].hit(x);
                let closed = self.popup_click.take();
                if let Some(k) = hit {
                    if closed == Some((bi, k, unsafe { GetMessageTime() })) {
                        return Some(LRESULT(0));
                    }
                    let b = &mut self.bars[bi];
                    b.pressed = Some(k);
                    b.hl_p.set(1.0);
                    b.hover = Some(k);
                    b.need_frame = true;
                    self.activate(bi, k);
                    self.sync_pills();
                } else {
                    self.dismiss_on_empty();
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                self.popup_click = None;
                let b = &mut self.bars[bi];
                b.pressed = None;
                b.hl_p.set(0.0);
                b.need_frame = true;
                Some(LRESULT(0))
            }
            WM_RBUTTONUP => {
                let (x, _) = xy();
                let hit = self.bars[bi].hit(x);
                if hit == Some(Kind::Volume) {
                    // правый клик по значку звука: микшер приложений под значком
                    let b = &self.bars[bi];
                    if let Some(sl) = b.slots.iter().find(|s| s.kind == Kind::Volume) {
                        let mut wr = RECT::default();
                        unsafe {
                            let _ = GetWindowRect(b.hwnd, &mut wr);
                        }
                        defer(Deferred::Mixer(wr.left + sl.r.round() as i32, wr.top + b.g.h as i32));
                    }
                } else if hit.is_none() {
                    self.dismiss_on_empty();
                }
                Some(LRESULT(0))
            }
            WM_MOUSEWHEEL => {
                let delta = ((wp.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
                let (sx, _) = xy();
                let mut wr = RECT::default();
                unsafe {
                    let _ = GetWindowRect(hwnd, &mut wr);
                }
                if self.bars[bi].hit(sx - wr.left as f32) == Some(Kind::Volume) && delta != 0 {
                    // дельту не округляем: точные колёса шлют по 10-40, ccenter копит их до шага
                    defer(Deferred::Wheel(delta));
                }
                Some(LRESULT(0))
            }
            WM_MOUSEACTIVATE => Some(LRESULT(MA_NOACTIVATE as isize)),
            WM_APP_MENU => {
                self.on_menu(wp.0, lp.0 == 1);
                Some(LRESULT(0))
            }
            WM_APP_FG => {
                self.on_foreground();
                Some(LRESULT(0))
            }
            WM_APP_WINDOW_MOVED => {
                self.keep_windows_below_bar();
                Some(LRESULT(0))
            }
            WM_APP_DESKTOP_SWITCH => {
                if self.open.as_ref().is_some_and(|o| !o.ccenter) {
                    defer(Deferred::ClosePopup { ccenter: false });
                    self.close_open();
                }
                self.on_foreground();
                Some(LRESULT(0))
            }
            WM_APP_UIA => {
                self.uia_results();
                Some(LRESULT(0))
            }
            crate::audio::WM_APP_VOLUME => {
                if let Some(a) = &mut self.audio {
                    if wp.0 == 1 {
                        // устройство вывода по умолчанию сменилось: подписка на громкость нового
                        a.reconnect();
                    }
                    let v = a.volume();
                    if v != self.sh.vol {
                        let changed_icon = vol_glyph(v) != vol_glyph(self.sh.vol);
                        self.sh.vol = v;
                        if changed_icon {
                            // relayout отмечает кадр у полос всех мониторов
                            self.relayout();
                        }
                    }
                }
                Some(LRESULT(0))
            }
            WM_APP_BACKDROP => {
                self.bars[bi].backdrop_arrived();
                Some(LRESULT(0))
            }
            WM_APPBAR_CB => {
                match wp.0 as u32 {
                    ABN_POSCHANGED => {
                        let reserve = self.sh.reserve;
                        let b = &mut self.bars[bi];
                        // last_appbar не сбрасываем: set_appbar_pos сравнивает уже после ABM_QUERYPOS,
                        // настоящие сдвиги (панель задач переехала наверх) проходят, а одинаковый ABM_SETPOS
                        // не будит соседние полосы на других мониторах (иначе они пинговали бы друг друга)
                        b.set_appbar_pos(reserve);
                        if let Some(r) = b.want_pos.take() {
                            defer(Deferred::Pos(b.hwnd, r));
                            defer(Deferred::RaiseIslands);
                        }
                    }
                    ABN_FULLSCREENAPP => self.update_fullscreen(),
                    _ => {}
                }
                Some(LRESULT(0))
            }
            WM_WINDOWPOSCHANGED => {
                if self.bars[bi].appbar {
                    let mut abd = APPBARDATA { cbSize: std::mem::size_of::<APPBARDATA>() as u32, hWnd: hwnd, ..Default::default() };
                    unsafe {
                        SHAppBarMessage(ABM_WINDOWPOSCHANGED, &mut abd);
                    }
                }
                None
            }
            WM_TIMER => {
                match wp.0 {
                    T_CLOCK => self.update_clock(),
                    T_SLOW => {
                        self.update_fullscreen();
                        if self.bars.iter().any(|b| !b.hidden) {
                            self.update_lang();
                            self.update_surround();
                        }
                        if self.sh.discover && self.sh.app_menus && self.open.is_none() {
                            let expiry: Vec<usize> = self.bars.iter().enumerate()
                                .filter(|(_, b)| !b.hidden && b.app.scan_at.is_some_and(|t| t.elapsed() >= discovery::TTL))
                                .map(|(i, _)| i).collect();
                            if !expiry.is_empty() {
                                for i in expiry { self.invalidate(i); }
                                self.on_foreground();
                            }
                        }
                        // страховка к хукам: окно строки пропало или ушло с монитора (три дешёвых вызова на полосу)
                        if self.bars.iter().any(|b| !b.app.desktop && !on_monitor(b.app.fg, b.hmon)) {
                            self.on_foreground();
                        }
                    }
                    T_TRACK => self.track(),
                    T_LANG => {
                        unsafe {
                            let _ = KillTimer(Some(hwnd), T_LANG);
                        }
                        self.update_lang();
                    }
                    T_UIA => {
                        unsafe {
                            let _ = KillTimer(Some(hwnd), T_UIA);
                        }
                        let mut any = false;
                        for b in self.bars.iter_mut().filter(|b| b.app.source == Source::Pending) {
                            // UI Automation молчит: общее меню, ответ ещё может прийти и заменить его
                            b.app.source = Source::Generic;
                            b.app.tops = generic_tops(b.app.actions);
                            any = true;
                        }
                        if any {
                            self.relayout();
                        }
                    }
                    T_BACKDROP => {
                        unsafe {
                            let _ = KillTimer(Some(hwnd), T_BACKDROP);
                        }
                        self.bars[bi].backdrop_fresh = true;
                    }
                    _ => {}
                }
                Some(LRESULT(0))
            }
            WM_TIMECHANGE => {
                self.update_clock();
                Some(LRESULT(0))
            }
            WM_POWERBROADCAST => {
                if wp.0 as u32 == PBT_APMRESUMEAUTOMATIC || wp.0 as u32 == PBT_APMRESUMESUSPEND {
                    self.update_clock();
                }
                None
            }
            WM_SETTINGCHANGE => {
                // смена формата/раскладок и т.п.: часы и язык перечитать
                self.update_clock();
                self.sh.hkl = 0;
                self.update_lang();
                None
            }
            WM_DISPLAYCHANGE | WM_DPICHANGED => Some(LRESULT(0)),
            WM_ERASEBKGND => Some(LRESULT(1)),
            WM_PAINT => {
                unsafe {
                    let mut ps = PAINTSTRUCT::default();
                    let _ = BeginPaint(hwnd, &mut ps);
                    let _ = EndPaint(hwnd, &ps);
                }
                self.bars[bi].need_frame = true;
                Some(LRESULT(0))
            }
            WM_DESTROY => Some(LRESULT(0)),
            _ => None,
        }
    }
}

/// Окна, которые AquaShell может закрыть: без закреплённых (pins.rs).
fn closable(v: Vec<HWND>) -> Vec<HWND> {
    v.into_iter().filter(|h| !crate::pins::is_pinned(h.0 as isize)).collect()
}

/// Как в macOS: mute, 0 (динамик без волн), 1..33, 34..66, 67..100 процентов (1, 2, 3 волны).
fn vol_glyph(v: (f32, bool)) -> char {
    let (lvl, mute) = v;
    if mute {
        return G_MUTE;
    }
    match (lvl.clamp(0.0, 1.0) * 100.0).round() as u32 {
        0 => G_VOL0,
        1..=33 => G_VOL1,
        34..=66 => G_VOL2,
        _ => G_VOL3,
    }
}

// ---------------------------------------------------------------- одна полоса

fn text_format(dw: &IDWriteFactory, family: PCWSTR, weight: DWRITE_FONT_WEIGHT, size: f32, align: DWRITE_TEXT_ALIGNMENT) -> Result<IDWriteTextFormat> {
    unsafe {
        let f = dw.CreateTextFormat(family, None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("ru-ru"))?;
        f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        f.SetTextAlignment(align)?;
        let sign = dw.CreateEllipsisTrimmingSign(&f)?;
        let trim = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
        f.SetTrimming(&trim, &sign)?;
        Ok(f)
    }
}

fn icon_family() -> PCWSTR {
    let path = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into()) + "\\Fonts\\SegoeIcons.ttf";
    if std::path::Path::new(&path).exists() {
        w!("Segoe Fluent Icons")
    } else {
        w!("Segoe MDL2 Assets")
    }
}

impl Bar {
    /// Окно полосы (не показано). w: ширина в пикселях (обычно ширина монитора). live: фон захватом экрана.
    fn new(hinst: HINSTANCE, hmon: isize, mon: RECT, dpi: f32, s: f32, w: u32, live: bool) -> Result<Bar> {
        let h = height_px(configured_height(), s);
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
                CLASS,
                w!("AquaShell Menu Bar"),
                WS_POPUP,
                mon.left,
                mon.top,
                w as i32,
                h as i32,
                None,
                None,
                Some(hinst),
                None,
            )?
        };
        let built = (|| -> Result<Bar> {
            let g = Gfx::new(hwnd, w, h)?;
            let glass = match DockGlass::new(&g) {
                Ok(gl) => Some(gl),
                Err(e) => {
                    crate::log(&format!("строка меню: стекло недоступно: {e}"));
                    None
                }
            };
            let win_rc = RECT { left: mon.left, top: mon.top, right: mon.left + w as i32, bottom: mon.top + h as i32 };
            let mut backdrop = None;
            if let Some(gl) = &glass {
                // сразу обои: до первого кадра захвата не будет чёрной полосы
                gl.backdrop_from_wallpaper(&g, mon, win_rc);
                if live {
                    match Backdrop::start(&g, HMONITOR(hmon as *mut _), mon, hwnd) {
                        Ok(b) => {
                            b.set_fps(1);
                            backdrop = Some(b);
                        }
                        Err(e) => crate::log(&format!("строка меню: захват фона не работает, остаются обои: {e}")),
                    }
                }
            }
            let dw = &g.dwrite;
            let fonts = Fonts {
                text: text_format(dw, w!("Segoe UI Variable Text"), DWRITE_FONT_WEIGHT_NORMAL, 13.0 * s, DWRITE_TEXT_ALIGNMENT_CENTER)?,
                bold: text_format(dw, w!("Segoe UI Variable Text"), DWRITE_FONT_WEIGHT_BOLD, 13.0 * s, DWRITE_TEXT_ALIGNMENT_CENTER)?,
                icon: text_format(dw, icon_family(), DWRITE_FONT_WEIGHT_NORMAL, 15.0 * s, DWRITE_TEXT_ALIGNMENT_CENTER)?,
                lang: text_format(dw, w!("Segoe UI Variable Text"), DWRITE_FONT_WEIGHT_SEMI_BOLD, 10.0 * s, DWRITE_TEXT_ALIGNMENT_CENTER)?,
            };
            let brush = unsafe { g.d2d.CreateSolidColorBrush(&color(1.0, 1.0, 1.0, 1.0), None)? };
            let now = Instant::now();
            Ok(Bar {
                hwnd,
                hmon,
                mon,
                s,
                dpi,
                g,
                glass,
                backdrop,
                brush,
                fonts,
                app: AppState::new(),
                island_half_gap: crate::island::menubar_half_gap(hmon),
                slots: Vec::new(),
                hover: None,
                pressed: None,
                pill: None,
                fading_pill: None,
                hl_l: Spring::apple(0.0, 0.30, 0.84),
                hl_r: Spring::apple(0.0, 0.30, 0.84),
                hl_a: Spring::unit(0.0, 0.18, 1.0),
                hl_p: Spring::unit(0.0, 0.14, 1.0),
                tracking: false,
                hidden: false,
                appbar: false,
                last_appbar: None,
                want_pos: None,
                need_frame: true,
                backdrop_fresh: false,
                last_pull: now,
                last_frame: now,
            })
        })();
        match built {
            Ok(b) => Ok(b),
            Err(e) => {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                Err(e)
            }
        }
    }

    // ---------------- AppBar

    /// Зарегистрироваться (ABN_FULLSCREENAPP приходит только зарегистрированным) и, если надо, занять место.
    fn add_appbar(&mut self, reserve: bool) {
        if self.appbar {
            return;
        }
        unsafe {
            let mut abd = APPBARDATA { cbSize: std::mem::size_of::<APPBARDATA>() as u32, hWnd: self.hwnd, uCallbackMessage: WM_APPBAR_CB, ..Default::default() };
            if SHAppBarMessage(ABM_NEW, &mut abd) == 0 {
                crate::log("строка меню: AppBar не зарегистрировался");
                return;
            }
        }
        self.appbar = true;
        self.last_appbar = None;
        self.set_appbar_pos(reserve);
    }

    fn set_appbar_pos(&mut self, reserve: bool) {
        if !self.appbar || !reserve {
            return;
        }
        let h = self.g.h as i32;
        unsafe {
            let mut abd = APPBARDATA { cbSize: std::mem::size_of::<APPBARDATA>() as u32, hWnd: self.hwnd, uEdge: ABE_TOP, rc: self.mon, ..Default::default() };
            abd.rc.bottom = abd.rc.top + h;
            SHAppBarMessage(ABM_QUERYPOS, &mut abd);
            abd.rc.bottom = abd.rc.top + h;
            // одно и то же не выставляем: иначе панели пингуют друг друга ABN_POSCHANGED
            if self.last_appbar == Some(abd.rc) {
                return;
            }
            self.last_appbar = Some(abd.rc);
            SHAppBarMessage(ABM_SETPOS, &mut abd);
            let mut wr = RECT::default();
            let _ = GetWindowRect(self.hwnd, &mut wr);
            if wr.left != abd.rc.left || wr.top != abd.rc.top {
                self.want_pos = Some(RECT { left: abd.rc.left, top: abd.rc.top, right: abd.rc.left + self.g.w as i32, bottom: abd.rc.top + h });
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

    // ---------------- фон

    fn backdrop_arrived(&mut self) {
        // матовое стекло: фону хватает раза в секунду
        let el = self.last_pull.elapsed().as_millis() as u64;
        if el >= 1000 {
            self.backdrop_fresh = true;
        } else {
            unsafe {
                SetTimer(Some(self.hwnd), T_BACKDROP, (1000 - el).max(1) as u32, None);
            }
        }
    }

    fn wants_frames(&self) -> bool {
        if self.hidden {
            return false;
        }
        self.need_frame || self.backdrop_fresh || self.fading_pill.is_some()
            || !self.hl_l.settled() || !self.hl_r.settled() || !self.hl_a.settled() || !self.hl_p.settled()
    }

    // ---------------- раскладка

    fn measure(&self, text: &str, f: &IDWriteTextFormat) -> f32 {
        let t = wide(text);
        if t.is_empty() {
            return 0.0;
        }
        unsafe {
            let Ok(lay) = self.g.dwrite.CreateTextLayout(&t, f, 4000.0, self.g.h as f32) else {
                return t.len() as f32 * 7.0 * self.s;
            };
            let mut m = DWRITE_TEXT_METRICS::default();
            if lay.GetMetrics(&mut m).is_ok() {
                m.widthIncludingTrailingWhitespace
            } else {
                t.len() as f32 * 7.0 * self.s
            }
        }
    }

    fn layout(&mut self, sh: &Shared) {
        let s = self.s;
        let w = self.g.w as f32;
        let cx = w / 2.0;
        let pad = 9.0 * s;
        // Справа налево: часы, центр управления, громкость, язык.
        let mut right = Vec::new();
        let has_island = self.island_half_gap > 0.0;
        let right_limit = if has_island { cx + self.island_half_gap } else { 46.0 * s };
        let mut x = w - 8.0 * s;
        let clock_w = self.measure(&sh.clock, &self.fonts.text) + 2.0 * pad;
        let mut push_r = |kind: Kind, wd: f32, x: &mut f32| {
            if *x - wd >= right_limit {
                right.push(Slot { kind, l: *x - wd, r: *x });
                *x -= wd + 2.0 * s;
            }
        };
        push_r(Kind::Clock, clock_w, &mut x);
        push_r(Kind::Control, 32.0 * s, &mut x);
        // с подписью Surround элемент шире: значок, затем «5.1»
        let vol_w = if sh.sur51.is_empty() { 32.0 * s } else { 34.0 * s + self.measure(&sh.sur51, &self.fonts.lang) };
        push_r(Kind::Volume, vol_w, &mut x);
        if !sh.lang.is_empty() {
            let lw = (self.measure(&sh.lang, &self.fonts.lang) + 8.0 * s).max(18.0 * s) + 14.0 * s;
            push_r(Kind::Lang, lw, &mut x);
        }
        push_r(Kind::Tray, 32.0 * s, &mut x);
        let left_limit = if has_island { cx - self.island_half_gap } else { x - pad };
        let mut slots = Vec::new();
        // слева
        let mut x = 8.0 * s;
        slots.push(Slot { kind: Kind::Logo, l: x, r: x + 30.0 * s });
        x += 30.0 * s + 2.0 * s;
        let name_w = self.measure(&self.app.app, &self.fonts.bold).min(220.0 * s);
        let r = (x + name_w + 2.0 * pad).min(left_limit);
        if r > x + 2.0 * pad {
            slots.push(Slot { kind: Kind::App, l: x, r });
            x = r;
        }
        let more_w = 28.0 * s;
        for (i, t) in self.app.tops.iter().enumerate() {
            let tw = self.measure(t, &self.fonts.text).min(200.0 * s) + 2.0 * pad;
            let last = i + 1 == self.app.tops.len();
            let lim = if last { left_limit } else { left_limit - more_w };
            if x + tw > lim {
                if x + more_w <= left_limit {
                    slots.push(Slot { kind: Kind::More, l: x, r: x + more_w });
                }
                break;
            }
            slots.push(Slot { kind: Kind::Menu(i), l: x, r: x + tw });
            x += tw;
        }
        slots.extend(right.into_iter().rev());
        self.slots = slots;
        if let Some(h) = self.hover {
            if !self.slots.iter().any(|s| s.kind == h) {
                self.hover = None;
            }
        }
        if let Some(p) = self.pill {
            if let Some(sl) = self.slots.iter().find(|s| s.kind == p) {
                self.hl_l.set(sl.l);
                self.hl_r.set(sl.r);
            } else {
                self.set_pill(None);
            }
        }
    }

    /// Точка клиентской области (x, y) реально на строке (0..ширина, 0..высота без запаса).
    fn on_bar(&self, x: f32, y: f32) -> bool {
        x >= 0.0 && y >= 0.0 && x < self.g.w as f32 && y < self.g.h as f32
    }

    fn hit(&self, x: f32) -> Option<Kind> {
        self.slots.iter().find(|s| x >= s.l && x < s.r).map(|s| s.kind)
    }

    fn set_pill(&mut self, t: Option<Kind>) {
        if t == self.pill {
            return;
        }
        let next = t.and_then(|k| self.slots.iter().position(|s| s.kind == k));
        match next {
            Some(i) => {
                let sl = self.slots[i];
                let slide = self.pill.and_then(|k| self.slots.iter().position(|s| s.kind == k)).is_some_and(|j| {
                    let prev = self.slots[j];
                    i.abs_diff(j) == 1 && sl.l.max(prev.l) - sl.r.min(prev.r) <= 3.0 * self.s
                        && self.hl_l.value < prev.r && self.hl_r.value > prev.l
                });
                if slide {
                    self.hl_l.set(sl.l);
                    self.hl_r.set(sl.r);
                } else {
                    let alpha = self.hl_a.value.clamp(0.0, 1.0);
                    if alpha > 0.003 {
                        let mut opacity = Spring::unit(alpha, 0.15, 1.0);
                        opacity.set(0.0);
                        self.fading_pill = Some(PillFade { left: self.hl_l.value, right: self.hl_r.value, opacity });
                    }
                    self.hl_l.snap(sl.l);
                    self.hl_r.snap(sl.r);
                    self.hl_a.snap(0.0);
                }
                self.hl_a.set(1.0);
                self.pill = Some(sl.kind);
            }
            None => {
                self.hl_l.snap(self.hl_l.value);
                self.hl_r.snap(self.hl_r.value);
                self.hl_a.set(0.0);
                self.pill = None;
            }
        }
        self.need_frame = true;
    }

    // ---------------- кадр

    fn frame(&mut self, sh: &Shared, open: Option<Kind>) {
        let now = Instant::now();
        let dt = now.duration_since(self.last_frame).as_secs_f32().clamp(0.0, 0.05);
        self.last_frame = now;
        self.need_frame = false;
        for sp in [&mut self.hl_l, &mut self.hl_r, &mut self.hl_a, &mut self.hl_p] {
            sp.step(dt);
        }
        if let Some(fade) = &mut self.fading_pill {
            fade.opacity.step(dt);
            if fade.opacity.settled() {
                self.fading_pill = None;
            }
        }
        if let (Some(b), Some(gl)) = (self.backdrop.as_mut(), self.glass.as_ref()) {
            if self.backdrop_fresh {
                let mut wr = RECT::default();
                unsafe {
                    let _ = GetWindowRect(self.hwnd, &mut wr);
                }
                b.pull(&self.g, gl, wr.left, wr.top);
                self.last_pull = Instant::now();
            }
        }
        self.backdrop_fresh = false;
        self.render(sh, open);
        self.g.present();
    }

    fn fill_rr(&self, rc: D2D_RECT_F, r: f32, c: D2D1_COLOR_F) {
        unsafe {
            self.brush.SetColor(&c);
            self.g.d2d.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: rc, radiusX: r, radiusY: r }, &self.brush);
        }
    }

    fn draw_pill(&self, left: f32, right: f32, opacity: f32, pressed: f32, opened: bool) {
        let a = opacity.clamp(0.0, 1.0);
        if a <= 0.003 {
            return;
        }
        let s = self.s;
        let h = self.g.h as f32;
        let p = pressed.clamp(0.0, 1.0);
        let inset = (3.5 + 0.6 * p) * s;
        let l = left + 0.8 * s * p;
        let r = right - 0.8 * s * p;
        let alpha = (0.15 + 0.08 * p + if opened { 0.07 } else { 0.0 }) * a;
        self.fill_rr(rect(l, inset, r.max(l + 1.0), h - inset), (h - 2.0 * inset) / 2.0, color(1.0, 1.0, 1.0, alpha));
    }

    fn draw_text(&self, s: &str, f: &IDWriteTextFormat, rc: D2D_RECT_F, c: D2D1_COLOR_F) {
        let t = wide(s);
        unsafe {
            self.brush.SetColor(&c);
            self.g.d2d.DrawText(&t, f, &rc, &self.brush, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
        }
    }

    fn render(&mut self, sh: &Shared, open: Option<Kind>) {
        let s = self.s;
        let (w, h) = (self.g.w as f32, self.g.h as f32);
        self.g.clear();
        if let Some(gl) = &self.glass {
            // панель шире окна и выше его: видна только нижняя кромка, края за пределами окна
            let ext = 40.0 * s;
            let p = DockParams {
                view_size: [w, h],
                panel_center: [w / 2.0, h / 2.0 - ext],
                panel_half: [w / 2.0 + ext, h / 2.0 + ext],
                radius: 0.0,
                liquid: 0.0,
                dpi: s,
                mouse: [-1.0, -1.0],
                opacity: 1.0,
                ..Default::default()
            };
            gl.draw(&self.g, &p);
        }
        let d = self.g.d2d.clone();
        unsafe {
            d.BeginDraw();
            d.SetTransform(&Matrix3x2::identity());
            // тёмная тонировка: белый текст читается на любых обоях
            self.brush.SetColor(&if self.glass.is_some() { color(0.0, 0.01, 0.03, 0.46) } else { color(0.04, 0.05, 0.07, 0.94) });
            d.FillRectangle(&rect(0.0, 0.0, w, h), &self.brush);
            // тонкая линия снизу
            self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.07));
            let th = s.round().max(1.0);
            d.FillRectangle(&rect(0.0, h - th, w, h), &self.brush);

            if let Some(fade) = &self.fading_pill {
                self.draw_pill(fade.left, fade.right, fade.opacity.value, 0.0, false);
            }
            self.draw_pill(self.hl_l.value, self.hl_r.value, self.hl_a.value, self.hl_p.value, open.is_some() && open == self.pill);

            let white = color(1.0, 1.0, 1.0, 0.96);
            for sl in &self.slots {
                let (l, r) = (sl.l, sl.r);
                let mid = (l + r) / 2.0;
                let cy = h / 2.0;
                match sl.kind {
                    Kind::Logo => {
                        // свой знак: кольцо с бликом-пузырьком
                        self.brush.SetColor(&white);
                        let rr = 6.4 * s;
                        d.DrawEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { x: mid, y: cy }, radiusX: rr, radiusY: rr }, &self.brush, 1.9 * s, None);
                        d.FillEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { x: mid + 2.4 * s, y: cy - 2.4 * s }, radiusX: 1.35 * s, radiusY: 1.35 * s }, &self.brush);
                    }
                    Kind::App => self.draw_text(&self.app.app, &self.fonts.bold, rect(l + 6.0 * s, 0.0, r - 6.0 * s, h), white),
                    Kind::Menu(i) => {
                        if let Some(t) = self.app.tops.get(i) {
                            let disabled=self.app.discovered.get(i).is_some_and(|g|!g.item.can_activate && g.children.is_empty());
                            self.draw_text(t, &self.fonts.text, rect(l + 4.0 * s, 0.0, r - 4.0 * s, h), color(1.0, 1.0, 1.0, if disabled {0.45} else {0.92}));
                        }
                    }
                    Kind::More => self.draw_text(&G_MORE.to_string(), &self.fonts.icon, rect(l, 0.0, r, h), color(1.0, 1.0, 1.0, 0.9)),
                    Kind::Clock => self.draw_text(&sh.clock, &self.fonts.text, rect(l, 0.0, r, h), white),
                    Kind::Tray => {
                        let g = if open == Some(Kind::Tray) { G_CHEV_DOWN } else { G_CHEV_UP };
                        self.draw_text(&g.to_string(), &self.fonts.icon, rect(l, 0.0, r, h), white)
                    }
                    Kind::Volume if !sh.sur51.is_empty() => {
                        // значок слева (как в обычном элементе 32 px), подпись Surround сразу за ним
                        self.draw_text(&vol_glyph(sh.vol).to_string(), &self.fonts.icon, rect(l, 0.0, l + 28.0 * s, h), white);
                        self.draw_text(&sh.sur51, &self.fonts.lang, rect(l + 25.0 * s, 0.0, r - 7.0 * s, h), white);
                    }
                    Kind::Volume => self.draw_text(&vol_glyph(sh.vol).to_string(), &self.fonts.icon, rect(l, 0.0, r, h), white),
                    Kind::Control => self.draw_control(mid, cy),
                    Kind::Lang => {
                        let tw = self.measure(&sh.lang, &self.fonts.lang);
                        let bw = (tw + 8.0 * s).max(18.0 * s);
                        let bh = 15.0 * s;
                        let rc = rect(mid - bw / 2.0, cy - bh / 2.0, mid + bw / 2.0, cy + bh / 2.0);
                        self.fill_rr(rc, 3.5 * s, color(1.0, 1.0, 1.0, 0.94));
                        self.draw_text(&sh.lang, &self.fonts.lang, rc, color(0.05, 0.06, 0.09, 1.0));
                    }
                }
            }
            if let Err(e) = d.EndDraw(None, None) {
                crate::log(&format!("строка меню: EndDraw: {e}"));
            }
        }
    }

    /// Значок центра управления: два переключателя.
    fn draw_control(&self, cx: f32, cy: f32) {
        let s = self.s;
        let (pw, ph) = (15.0 * s, 6.0 * s);
        let gap = 3.0 * s;
        let stroke = 1.25 * s;
        unsafe {
            self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.96));
            for (k, knob_right) in [(-1.0f32, false), (1.0, true)] {
                let top = if k < 0.0 { cy - gap / 2.0 - ph } else { cy + gap / 2.0 };
                let rc = rect(cx - pw / 2.0, top, cx + pw / 2.0, top + ph);
                let rr = D2D1_ROUNDED_RECT { rect: rc, radiusX: ph / 2.0, radiusY: ph / 2.0 };
                self.g.d2d.DrawRoundedRectangle(&rr, &self.brush, stroke, None);
                let kx = if knob_right { rc.right - ph / 2.0 } else { rc.left + ph / 2.0 };
                let kr = ph / 2.0 - 1.1 * s;
                self.g.d2d.FillEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { x: kx, y: top + ph / 2.0 }, radiusX: kr, radiusY: kr }, &self.brush);
            }
        }
    }
}

// ---------------------------------------------------------------- тесты

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn qa27_logo_settings_is_available_without_settings_window() {
        let menu = Bars::logo_menu();
        assert!(menu.items.iter().zip(&menu.actions).zip(&menu.extras).any(|((item, action), extra)| {
            item.text == "Настройки AquaShell…" && matches!(action, Action::Do(Cmd::AquaSettings)) && !extra.disabled
        }));
    }
    use windows::core::{GUID, HSTRING};
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Imaging::*;

    #[test]
    fn menubar_height_geometry() {
        for input in [None, Some("bad"), Some("NaN"), Some("inf")] {
            assert_eq!(height_setting(input), DEFAULT_HEIGHT);
        }
        assert_eq!(height_setting(Some(" 29.8 ")), 30.0);
        assert_eq!(height_setting(Some("-100")), MIN_HEIGHT);
        assert_eq!(height_setting(Some("90")), MAX_HEIGHT);
        for scale in [0.5, 1.0, 1.25, 1.5, 2.0] {
            for logical in [MIN_HEIGHT, DEFAULT_HEIGHT, MAX_HEIGHT] {
                let px = height_px(logical, scale);
                assert_eq!(px, (logical * scale).round() as u32);
                // Even at the minimum both the 16 DIP tray icon and its padding fit.
                assert!(px as f32 >= 20.0 * scale);
            }
        }
    }

    /// Local DirectComposition integration check: synthetic pixels in a never-shown window.
    #[test]
    #[ignore = "requires a Windows graphics device"]
    fn menubar_height_hidden_surface() {
        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP, w!("STATIC"),
                w!(""), WS_POPUP, -32000, -32000, 640, 28, None, None, None, None,
            ).expect("hidden test window");
            struct Cleanup(HWND);
            impl Drop for Cleanup { fn drop(&mut self) { unsafe { let _ = DestroyWindow(self.0); } } }
            let _cleanup = Cleanup(hwnd);
            let mut gfx = Gfx::new(hwnd, 640, 28).expect("composition surface");
            for h in [24, 48, 28, 36, 24] {
                gfx.resize_height(h).expect("resize surface");
                assert!(!IsWindowVisible(hwnd).as_bool());
                assert_eq!((gfx.w, gfx.h), (640, h));
                let size = gfx.d2d.GetPixelSize();
                assert_eq!((size.width, size.height), (640, h));
                gfx.d2d.BeginDraw();
                gfx.d2d.Clear(Some(&color(0.0, 0.0, 1.0, 1.0)));
                gfx.d2d.EndDraw(None, None).expect("draw resized D2D target");
                let px = read_back(&gfx);
                assert_eq!(px.len(), 640 * h as usize * 4);
                assert_eq!(&px[..4], &[255, 0, 0, 255]);
                assert_eq!(&px[px.len() - 4..], &[255, 0, 0, 255]);
            }
        }
    }

    #[test]
    fn discovery_rejects_late_answers() {
        let o=discovery::Owner{hwnd:10,pid:20,path:"app.exe".into()};
        let mut other=o.clone();other.pid+=1;
        assert!(result_current(true,7,7,&o,&o));
        assert!(!result_current(false,7,7,&o,&o));assert!(!result_current(true,7,6,&o,&o));
        assert!(!result_current(true,7,7,&other,&o));assert!(!result_current(true,0,0,&o,&o));
    }

    #[test]
    fn menubar_clock_text() {
        let t = SYSTEMTIME { wYear: 2026, wMonth: 12, wDayOfWeek: 6, wDay: 5, wHour: 12, wMinute: 4, wSecond: 59, wMilliseconds: 500 };
        assert_eq!(clock_text(&t), "5 декабря, Сб 12:04");
        assert_eq!(ms_to_next_minute(&t), 540);
        let t2 = SYSTEMTIME { wMonth: 1, wDayOfWeek: 0, wDay: 31, wHour: 7, wMinute: 30, ..t };
        assert_eq!(clock_text(&t2), "31 января, Вс 7:30");
    }

    #[test]
    fn menubar_menu_text() {
        assert_eq!(split_menu_text("&Файл"), ("Файл".to_string(), String::new()));
        assert_eq!(split_menu_text("&Открыть...\tCtrl+O"), ("Открыть...".to_string(), "Ctrl+O".to_string()));
        assert_eq!(split_menu_text("Tom && Jerry"), ("Tom & Jerry".to_string(), String::new()));
        let e = |sep: bool| Entry { text: if sep { String::new() } else { "x".into() }, hint: String::new(), id: 1, pos: 0, sub: None, disabled: false, checked: false, sep };
        let t = tidy(vec![e(true), e(false), e(true), e(true), e(false), e(true)]);
        assert_eq!(t.iter().map(|x| x.sep).collect::<Vec<_>>(), vec![false, true, false]);
        assert_eq!(exe_stem("C:\\Program Files\\Blender\\blender.exe"), "Blender");
    }

    #[test]
    fn menubar_real_menu_reads() {
        // классическое меню из ресурсов процесса нам недоступно: строим своё и читаем как чужое
        unsafe {
            let top = CreateMenu().expect("menu");
            let sub = CreatePopupMenu().expect("popup");
            let _ = AppendMenuW(sub, MF_STRING, 101, w!("&Открыть\tCtrl+O"));
            let _ = AppendMenuW(sub, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(sub, MF_STRING | MF_GRAYED, 102, w!("Со&хранить"));
            let _ = AppendMenuW(sub, MF_STRING | MF_CHECKED, 103, w!("Перенос"));
            let _ = AppendMenuW(top, MF_POPUP, sub.0 as usize, w!("&Файл"));
            let _ = AppendMenuW(top, MF_STRING, 200, w!("&Справка"));
            let t = read_menu(top);
            assert_eq!(t.len(), 2);
            assert_eq!(t[0].text, "Файл");
            assert_eq!(t[0].sub, Some(sub.0 as isize));
            assert_eq!(t[1].id, 200);
            let s = read_menu(sub);
            assert_eq!(s.len(), 4);
            assert_eq!(s[0].hint, "Ctrl+O");
            assert!(s[1].sep);
            assert!(s[2].disabled && s[2].text == "Сохранить");
            assert!(s[3].checked);
            assert_eq!(t[1].pos, 1);
            let _ = DestroyMenu(top);
        }
    }

    #[test]
    fn native_tree_pages_preserve_all_actions() {
        let mut m = MB::default();
        for n in 0..31 {m.item(&format!("row {n}"),Action::Top(n));}
        let mut seen=vec![];
        loop {
            m.limit(6);
            let mut next=None;
            for (i,(a,it)) in m.actions.iter().zip(&m.items).enumerate() {
                assert_eq!(it.id as usize, i+1);
                match a {Action::Top(n)=>seen.push(*n),Action::Page(p)=>next=Some((**p).clone()), other=>panic!("{other:?}")}
            }
            if let Some(p)=next {m=p}else{break}
        }
        assert_eq!(seen,(0..31).collect::<Vec<_>>());
    }

    /// Does not hook other windows, move the real cursor or invoke anything in Notepad++.
    /// Uses an actual HWND/HMENU and the same overflow, WM_MOUSEMOVE, timer and keyboard paths.
    #[test]
    #[ignore="interactive Windows desktop required"]
    fn native_tree_overflow_hover_and_command() {
        unsafe {
            let _=CoInitializeEx(None, COINIT_MULTITHREADED);
            let module:HINSTANCE=GetModuleHandleW(None).unwrap().into();
            unsafe extern "system" fn fixture_proc(h:HWND,m:u32,w:WPARAM,l:LPARAM)->LRESULT { DefWindowProcW(h,m,w,l) }
            let class=w!("AquaShellCascadeFixture");
            let wc=WNDCLASSEXW{cbSize:std::mem::size_of::<WNDCLASSEXW>() as u32,hInstance:module,lpfnWndProc:Some(fixture_proc),lpszClassName:class,..Default::default()};
            RegisterClassExW(&wc);
            let app=CreateWindowExW(WS_EX_TOOLWINDOW,class,w!("Menu test"),WS_OVERLAPPEDWINDOW,0,0,200,100,None,None,Some(module),None).unwrap();
            let top=CreateMenu().unwrap();let enc=CreatePopupMenu().unwrap();let family=CreatePopupMenu().unwrap();
            AppendMenuW(top,MF_STRING,100,w!("Top")).unwrap(); // visible slot, not included in More
            AppendMenuW(top,MF_POPUP,enc.0 as usize,w!("Кодировки")).unwrap();
            AppendMenuW(top,MF_STRING,600,w!("Leaf")).unwrap();
            AppendMenuW(enc,MF_POPUP,family.0 as usize,w!("Наборы символов")).unwrap();
            AppendMenuW(enc,MF_STRING,700,w!("UTF-8")).unwrap();
            AppendMenuW(family,MF_STRING|MF_GRAYED,801,w!("Disabled")).unwrap();
            AppendMenuW(family,MF_STRING,809,w!("Western")).unwrap();
            SetMenu(app,Some(top)).unwrap();
            assert!(register_class(module));
            let (hm,mon,_,_)=monitors()[0];
            let mut b=Bar::new(module,hm,mon,1.,1.,800,false).unwrap();
            let owner=b.hwnd;
            b.slots=vec![Slot{kind:Kind::Menu(0),l:5.,r:40.},Slot{kind:Kind::More,l:45.,r:72.}];
            b.app.fg=app.0 as isize;b.app.desktop=false;b.app.pid=GetCurrentProcessId();
            b.app.source=Source::Win32(top.0 as isize);b.app.win32=read_menu(top);
            b.app.tops=b.app.win32.iter().map(|e|e.text.clone()).collect();
            BARS.with(|v|*v.borrow_mut()=Some(Bars{bars:vec![b],sh:Shared::new(),hook:Default::default(),move_hooks:vec![],audio:None,uia:None,open:None,tray_icons:vec![],popup_click:None,taskbar_created:0}));
            with_bars(|b|b.activate(0,Kind::More));run_deferred();
            crate::menu::cascade_fixture_input(); // selects Western via a two-level branch
            let mut msg=MSG::default();
            assert!(PeekMessageW(&mut msg,Some(app),WM_COMMAND,WM_COMMAND,PM_REMOVE).as_bool());
            assert_eq!(msg.wParam.0,809);
            assert!(!PeekMessageW(&mut msg,Some(app),WM_COMMAND,WM_COMMAND,PM_REMOVE).as_bool());
            let native=NativeItem{hwnd:app.0 as isize,pid:GetCurrentProcessId(),root:top.0 as isize,parents:vec![(1,enc.0 as isize),(0,family.0 as isize)],entry:read_menu(family)[1].clone()};
            let info=MENUINFO{cbSize:std::mem::size_of::<MENUINFO>() as u32,fMask:MIM_STYLE,dwStyle:MNS_NOTIFYBYPOS,..Default::default()};
            SetMenuInfo(family,&info).unwrap();
            native.invoke();
            assert!(PeekMessageW(&mut msg,Some(app),WM_MENUCOMMAND,WM_MENUCOMMAND,PM_REMOVE).as_bool());
            assert_eq!((msg.wParam.0,msg.lParam.0),(1,family.0 as isize));
            EnableMenuItem(family,1,MF_BYPOSITION|MF_GRAYED);native.invoke();
            assert!(!PeekMessageW(&mut msg,Some(app),WM_MENUCOMMAND,WM_MENUCOMMAND,PM_REMOVE).as_bool());
            crate::menu::finish_closing();BARS.with(|b| b.borrow_mut().take());
            let _=DestroyWindow(owner);let _=DestroyWindow(app);
        }
    }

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

    fn save_png(px: &[u8], w: u32, h: u32, path: &str) {
        let mut out = px.to_vec();
        for p in out.chunks_exact_mut(4) {
            let a = p[3] as f32 / 255.0;
            if a > 0.0 {
                for c in p.iter_mut().take(3) {
                    *c = (*c as f32 / a).round().clamp(0.0, 255.0) as u8;
                }
            }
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

    /// Скрытые окна полосы, кадры в PNG (окна не показываются, AppBar и хуки не трогаем).
    #[test]
    fn menubar_preview_png() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let hinst: HINSTANCE = GetModuleHandleW(None).expect("module").into();
            assert!(register_class(hinst));
            let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            let _ = GetMonitorInfoW(hmon, &mut mi);
            let s = 1.5;
            let w = 1800u32;
            let mut mon = mi.rcMonitor;
            mon.right = mon.left + w as i32;
            let dir = env!("CARGO_MANIFEST_DIR");
            let mut sh = Shared::new();
            sh.clock = "5 декабря, Сб 12:34".into();
            sh.lang = "RU".into();
            sh.vol = (0.55, false);
            let cases: [(&str, &str, Vec<&str>, Option<Kind>, Option<Kind>); 3] = [
                ("menubar_finder.png", "Finder", vec![], None, None),
                ("menubar_app_menu.png", "Блокнот", vec!["Файл", "Правка", "Формат", "Вид", "Справка"], Some(Kind::Menu(1)), Some(Kind::Menu(1))),
                ("menubar_generic.png", "Blender", vec!["Окно"], Some(Kind::Volume), None),
            ];
            for (name, app, tops, hover, open) in cases {
                let mut b = Bar::new(hinst, hmon.0 as isize, mon, s, s, w, false).expect("полоса");
                assert!(!IsWindowVisible(b.hwnd).as_bool());
                assert_eq!(b.g.h, (28.0f32 * s).round() as u32, "высота как у закрытой чёлки");
                b.app.app = app.into();
                b.app.tops = tops.iter().map(|t| t.to_string()).collect();
                b.island_half_gap = 104.0 * s;
                b.layout(&sh);
                // ничего не заходит в зону под чёлкой
                let cx = w as f32 / 2.0;
                for sl in &b.slots {
                    assert!(sl.r <= cx - b.island_half_gap + 0.5 || sl.l >= cx + b.island_half_gap - 0.5, "пункт {:?} под чёлкой", sl.kind);
                }
                b.hover = hover;
                b.set_pill(open.or(hover));
                b.hl_a.snap(1.0);
                if open.is_some() {
                    b.hl_p.snap(0.0);
                }
                b.render(&sh, open);
                let px = read_back(&b.g);
                let at = |x: u32, y: u32| px[((y * b.g.w + x) * 4 + 3) as usize];
                assert!(at(w / 2, b.g.h / 2) > 240, "полоса непрозрачна");
                save_png(&px, b.g.w, b.g.h, &format!("{dir}\\{name}"));
                let _ = DestroyWindow(b.hwnd);
            }
        }
    }

    /// Только чтение: какие меню видны у открытых окон (Win32 и UI Automation). Ничего не нажимает.
    /// Запуск вручную: cargo test --release menubar_probe_windows -- --ignored --nocapture
    #[test]
    #[ignore]
    fn menubar_probe_windows() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let auto: IUIAutomation = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).expect("uia");
            if let Ok(a2) = auto.cast::<IUIAutomation2>() {
                let _ = a2.SetConnectionTimeout(800);
                let _ = a2.SetTransactionTimeout(800);
            }
            for w in crate::winlist::list() {
                let h = HWND(w.hwnd as *mut _);
                let file = w.exe.rsplit('\\').next().unwrap_or("").to_string();
                let win32: Vec<String> = read_menu(GetMenu(h)).into_iter().filter(|e| !e.sep).map(|e| e.text).collect();
                let t0 = Instant::now();
                let uia: Vec<String> = if win32.is_empty() && !appactions::is_codex_desktop(&w.exe) && !UIA_SKIP.contains(&file.as_str()) {
                    uia_menubar(&auto, w.hwnd).map(|v| v.into_iter().map(|x| x.0).collect()).unwrap_or_default()
                } else {
                    Vec::new()
                };
                let name = crate::icons::display_name(&w.exe);
                println!("{file} [{name}] win32={win32:?} uia={uia:?} ({} мс)", t0.elapsed().as_millis());
            }
        }
    }

    /// UI Automation находит полосу меню у скрытого окна с классическим меню (окно в другом потоке
    /// крутит сообщения, как чужая программа) и не путает её с системным меню.
    #[test]
    fn menubar_uia_finds_menu() {
        extern "system" fn def(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            unsafe { DefWindowProcW(h, m, w, l) }
        }
        let (tx, rx) = channel::<(isize, u32)>();
        let th = std::thread::spawn(move || unsafe {
            let hinst: HINSTANCE = GetModuleHandleW(None).expect("module").into();
            let wc = WNDCLASSEXW { cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32, lpfnWndProc: Some(def), hInstance: hinst, lpszClassName: w!("AquaShellMenuBarTestApp"), ..Default::default() };
            RegisterClassExW(&wc);
            let h = CreateWindowExW(WINDOW_EX_STYLE(0), w!("AquaShellMenuBarTestApp"), w!("Тест"), WS_OVERLAPPEDWINDOW, 0, 0, 400, 300, None, None, Some(hinst), None).expect("окно");
            let top = CreateMenu().expect("menu");
            let sub = CreatePopupMenu().expect("popup");
            let _ = AppendMenuW(sub, MF_STRING, 101, w!("&Открыть"));
            let _ = AppendMenuW(top, MF_POPUP, sub.0 as usize, w!("&Файл"));
            let _ = AppendMenuW(top, MF_STRING, 200, w!("&Правка"));
            let _ = SetMenu(h, Some(top));
            tx.send((h.0 as isize, GetCurrentThreadId())).unwrap();
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let _ = DestroyWindow(h);
        });
        let (h, tid) = rx.recv().unwrap();
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let auto: IUIAutomation = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).expect("uia");
            let t0 = Instant::now();
            let names: Vec<String> = uia_menubar(&auto, h).expect("uia").into_iter().map(|x| x.0).collect();
            println!("uia: {names:?} за {} мс", t0.elapsed().as_millis());
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
            assert_eq!(names, vec!["Файл".to_string(), "Правка".to_string()]);
        }
        th.join().unwrap();
    }

    /// Браузер без родного меню: строка с меню действий (Файл, История, Окно) и сами меню на стекле.
    /// cargo test --release menubar_browser_png -- --nocapture
    #[test]
    fn menubar_browser_png() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let hinst: HINSTANCE = GetModuleHandleW(None).expect("module").into();
            assert!(register_class(hinst));
            let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            let _ = GetMonitorInfoW(hmon, &mut mi);
            let s = 1.5;
            let w = 1800u32;
            let mut mon = mi.rcMonitor;
            mon.right = mon.left + w as i32;
            let dir = env!("CARGO_MANIFEST_DIR");
            let acts = appactions::for_exe("C:\\Program Files\\Yandex\\YandexBrowser\\Application\\browser.exe");
            let mut sh = Shared::new();
            sh.clock = "5 декабря, Сб 12:34".into();
            sh.lang = "RU".into();
            let mut b = Bar::new(hinst, hmon.0 as isize, mon, s, s, w, false).expect("полоса");
            b.app.app = "Яндекс Браузер".into();
            b.app.actions = acts;
            b.app.tops = generic_tops(acts);
            assert_eq!(b.app.tops, ["Файл", "Вид", "История", "Вкладки", "Окно"]);
            b.layout(&sh);
            b.hover = Some(Kind::Menu(0));
            b.set_pill(Some(Kind::Menu(0)));
            b.hl_a.snap(1.0);
            b.render(&sh, Some(Kind::Menu(0)));
            let px = read_back(&b.g);
            save_png(&px, b.g.w, b.g.h, &format!("{dir}\\menubar_browser_bar.png"));
            let _ = DestroyWindow(b.hwnd);
            // меню «Файл», «История» и «Окно» (как window_menu: действия «Окно» сверху)
            for (title, file) in [("Файл", "menubar_browser_file.png"), ("История", "menubar_browser_history.png"), ("Окно", "menubar_browser_window.png")] {
                let mut m = MB::default();
                for (i, a) in acts.iter().enumerate() {
                    if a.menu == title {
                        m.add(a.label, Action::App(i), false, false, false, &a.hint(), false);
                    }
                }
                if title == "Окно" {
                    m.sep();
                    m.item("Свернуть в Док", Action::Do(Cmd::Minimize));
                    m.item("Обычный размер окна", Action::Do(Cmd::Maximize));
                    m.item("Перенести на другой экран", Action::Do(Cmd::MoveScreen));
                    m.sep();
                    m.add("Поверх всех окон", Action::Do(Cmd::Topmost), true, false, false, "", false);
                }
                assert!(!m.items.is_empty());
                let width = menu_width(&m.items, &m.extras);
                crate::menu::jumplist_preview::render_png(m.items, menu::Opts { extras: m.extras, align_left: true, width: Some(width) }, s, &format!("{dir}\\{file}"), true);
            }
        }
    }

    /// Строка каждого монитора берёт верхнее окно своего экрана: проверка на настоящих окнах (только чтение).
    #[test]
    fn menubar_top_windows_per_monitor() {
        let mons: Vec<isize> = monitors().iter().map(|m| m.0).collect();
        let t = top_windows(&mons);
        assert_eq!(t.len(), mons.len());
        for (i, w) in t.iter().enumerate() {
            if let Some(h) = w {
                let m = unsafe { MonitorFromWindow(*h, MONITOR_DEFAULTTONEAREST).0 as isize };
                assert_eq!(m, mons[i], "окно не с того монитора");
                println!("монитор {i}: {} [{}]", exe_path(pid_of(*h)), class_of(*h));
            } else {
                println!("монитор {i}: рабочий стол");
            }
        }
    }

    /// Длинное меню не залезает под чёлку: лишнее уходит в «ещё».
    #[test]
    fn menubar_overflow_goes_to_more() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let hinst: HINSTANCE = GetModuleHandleW(None).expect("module").into();
            assert!(register_class(hinst));
            let mon = RECT { left: 0, top: 0, right: 1000, bottom: 600 };
            let mut b = Bar::new(hinst, 0, mon, 1.0, 1.0, 1000, false).expect("полоса");
            let sh = Shared::new();
            b.app.app = "Очень длинное имя программы".into();
            b.app.tops = (0..20).map(|i| format!("Пункт {i}")).collect();
            b.island_half_gap = 104.0;
            b.layout(&sh);
            assert!(b.slots.iter().any(|s| s.kind == Kind::More));
            let lim = 500.0 - b.island_half_gap;
            assert!(b.slots.iter().filter(|s| s.l < 500.0).all(|s| s.r <= lim + 0.5));
            b.island_half_gap = 0.0;
            b.layout(&sh);
            assert!(b.slots.iter().any(|s| matches!(s.kind, Kind::Menu(_)) && s.r > 500.0));
            let _ = DestroyWindow(b.hwnd);
        }
    }
}
