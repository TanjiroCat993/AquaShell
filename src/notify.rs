//! Уведомления Windows в стиле macOS: стеклянные баннеры сверху справа под строкой меню.
//!
//! Откуда берутся уведомления: UserNotificationListener (WinRT). Ему нужны идентичность пакета
//! (sparse package с разрешением на этот exe) и согласие пользователя в «Параметры - Конфиденциальность -
//! Доступ к уведомлениям». Без идентичности слушатель недоступен: модуль тихо отключается, пишет причину в
//! лог, и системные баннеры Windows остаются как были (мы их не гасим). Появится идентичность, и всё
//! заработает без правок кода.
//!
//! Слушатель опрашивается раз в секунду в своём потоке (событие NotificationChanged требует фоновой
//! задачи, опрос проще и надёжнее). Первый опрос только запоминает уже лежащие в центре уведомлений.
//! Новые уходят в очередь, главный поток рисует баннеры (кадры только пока они видны).
//!
//! Баннер: окно WS_EX_NOACTIVATE | TOOLWINDOW | TOPMOST, фокус не берёт, в Alt+Tab не попадает.
//! Въезжает справа пружиной, висит 5 с (наведение держит), уходит вправо. Клик открывает программу,
//! крестик, свайп вправо или правый клик закрывают только баннер (запись в центре Windows остаётся). Настройка `notify` в settings.txt: 0 выключает (по умолчанию включено).

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectComposition::IDCompositionEffectGroup;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Dxgi::DXGI_PRESENT;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::UI::Notifications::Management::{UserNotificationListener, UserNotificationListenerAccessStatus};
use windows::UI::Notifications::NotificationKinds;
use windows_numerics::{Matrix3x2, Vector2};

#[path = "notify_gesture.rs"]
mod gesture;
use gesture::{End, Input, Part, Point, Press};
use windows::Win32::UI::Input::Pointer::GetPointerType;
use crate::anim::Spring;
use crate::dockglass::{DockGlass, DockParams};
use crate::gfx::{color, rect, Gfx};
use crate::settings::{glass_style, GlassStyle};

const CLASS: PCWSTR = w!("AquaShellNotify");
const DIALOG_CLASS: PCWSTR = w!("AquaShellUpdateDialog");
const WM_MOUSELEAVE: u32 = 0x02A3;

// ---- раскладка (логические пиксели, умножаются на масштаб монитора) ----
/// ширина баннера
const BW: f32 = 360.0;
/// высота баннера
const BH: f32 = 72.0;
/// просвет между баннерами
const GAP: f32 = 8.0;
/// запас окна под тень вокруг баннера
const M: f32 = 14.0;
/// отступ баннера от правого края экрана
const EDGE: f32 = 10.0;
/// отступ от низа строки меню
const TOP_GAP: f32 = 6.0;
/// сколько баннеров одновременно (старый уходит, когда приходит лишний)
const MAXN: usize = 4;
/// сколько секунд висит баннер без наведения
const HOLD_S: f32 = 5.0;
const RADIUS: f32 = 16.0;
const ICON: f32 = 36.0;

// ---------------- баннеры Windows: ShowBanner=0 в реестре ----------------

/// Подключи HKCU\Software\Microsoft\Windows\CurrentVersion\Notifications\Settings\<AUMID>:
/// DWORD ShowBanner=0 прячет системный баннер, уведомление остаётся в центре уведомлений
/// (UserNotificationListener читает именно центр, поэтому слушатель его по-прежнему получает).
mod banners {
    use std::collections::{BTreeMap, HashSet};
    use std::ffi::c_void;
    use std::sync::Mutex;
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::*;

    const SETTINGS: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Notifications\\Settings";
    static LOCK: Mutex<()> = Mutex::new(());

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn backup_path() -> Option<std::path::PathBuf> {
        let base = std::env::var_os("LOCALAPPDATA")?;
        Some(std::path::PathBuf::from(base).join("AquaShell").join("banners_backup.txt"))
    }

    /// Строка файла: имя ключа, табуляция, прежнее значение или «-» (значения не было).
    fn load_backup() -> BTreeMap<String, Option<u32>> {
        let mut m = BTreeMap::new();
        if let Some(t) = backup_path().and_then(|p| std::fs::read_to_string(p).ok()) {
            for l in t.lines() {
                if l.starts_with('#') {
                    continue;
                }
                if let Some((k, v)) = l.rsplit_once('\t') {
                    if !k.is_empty() {
                        m.insert(k.to_string(), v.trim().parse::<u32>().ok());
                    }
                }
            }
        }
        m
    }

    fn save_backup(m: &BTreeMap<String, Option<u32>>) {
        let Some(p) = backup_path() else { return };
        if m.is_empty() {
            let _ = std::fs::remove_file(&p);
            return;
        }
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let mut t = String::from("# Прежние значения ShowBanner (имя ключа, табуляция, число или минус, если значения не было)\n");
        for (k, v) in m {
            t.push_str(&format!("{}\t{}\n", k, v.map(|n| n.to_string()).unwrap_or_else(|| "-".into())));
        }
        if let Err(e) = std::fs::write(&p, t) {
            crate::log(&format!("баннеры Windows: не удалось записать резервную копию: {e}"));
        }
    }

    /// Ключи AquaShell (если у него есть AUMID) не трогаем.
    fn own(name: &str) -> bool {
        name.to_lowercase().contains("aquashell")
    }

    unsafe fn open(sub: &str, access: REG_SAM_FLAGS) -> Option<HKEY> {
        let path = wide(&if sub.is_empty() { SETTINGS.to_string() } else { format!("{}\\{}", SETTINGS, sub) });
        let mut hk = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(path.as_ptr()), None, access, &mut hk).is_err() {
            return None;
        }
        Some(hk)
    }

    unsafe fn read(hk: HKEY) -> Option<u32> {
        let name = wide("ShowBanner");
        let mut v = 0u32;
        let mut cb = 4u32;
        if RegGetValueW(hk, PCWSTR::null(), PCWSTR(name.as_ptr()), RRF_RT_REG_DWORD, None, Some(&mut v as *mut u32 as *mut c_void), Some(&mut cb)).is_err() {
            return None;
        }
        Some(v)
    }

    unsafe fn write(hk: HKEY, v: Option<u32>) -> bool {
        let name = wide("ShowBanner");
        match v {
            Some(n) => RegSetValueExW(hk, PCWSTR(name.as_ptr()), None, REG_DWORD, Some(&n.to_le_bytes())).is_ok(),
            None => {
                let r = RegDeleteValueW(hk, PCWSTR(name.as_ptr()));
                r.is_ok() || r == windows::Win32::Foundation::ERROR_FILE_NOT_FOUND
            }
        }
    }

    fn list_keys() -> Vec<String> {
        let mut out = Vec::new();
        unsafe {
            let Some(hk) = open("", KEY_READ) else { return out };
            let mut i = 0u32;
            loop {
                let mut buf = [0u16; 512];
                let mut n = buf.len() as u32;
                if RegEnumKeyExW(hk, i, Some(windows::core::PWSTR(buf.as_mut_ptr())), &mut n, None, None, None, None).is_err() {
                    break;
                }
                i += 1;
                out.push(String::from_utf16_lossy(&buf[..n as usize]));
            }
            let _ = RegCloseKey(hk);
        }
        out
    }

    /// Ставит ShowBanner=0 для ключа, запомнив прежнее значение. create: создать ключ, если его нет.
    fn hide_one(name: &str, create: bool, backup: &mut BTreeMap<String, Option<u32>>) -> bool {
        if own(name) || backup.contains_key(name) {
            return false;
        }
        unsafe {
            let (hk, existed) = match open(name, KEY_READ | KEY_SET_VALUE) {
                Some(h) => (h, true),
                None if create && !name.contains('\\') && !name.is_empty() => {
                    let path = wide(&format!("{}\\{}", SETTINGS, name));
                    let mut h = HKEY::default();
                    if RegCreateKeyExW(HKEY_CURRENT_USER, PCWSTR(path.as_ptr()), None, PCWSTR::null(), REG_OPTION_NON_VOLATILE, KEY_READ | KEY_SET_VALUE, None, &mut h, None).is_err() {
                        return false;
                    }
                    (h, false)
                }
                None => return false,
            };
            let prev = if existed { read(hk) } else { None };
            let mut changed = false;
            if prev != Some(0) && write(hk, Some(0)) {
                backup.insert(name.to_string(), prev);
                changed = true;
            }
            let _ = RegCloseKey(hk);
            changed
        }
    }

    /// При старте: все существующие подключи.
    pub fn hide_all() {
        let _g = LOCK.lock();
        let mut backup = load_backup();
        let mut n = 0;
        for k in list_keys() {
            if hide_one(&k, false, &mut backup) {
                n += 1;
            }
        }
        save_backup(&backup);
        crate::log(&format!("баннеры Windows: скрыто для {n} приложений (ShowBanner=0)"));
    }

    /// Приложение, у которого ключа ещё нет (или он без ShowBanner).
    pub fn hide_new(aumid: &str, known: &mut HashSet<String>) {
        if aumid.is_empty() || !known.insert(aumid.to_string()) {
            return;
        }
        let _g = LOCK.lock();
        let mut backup = load_backup();
        if hide_one(aumid, true, &mut backup) {
            save_backup(&backup);
            crate::log(&format!("баннеры Windows: скрыт баннер для {aumid}"));
        }
    }

    /// Вернуть прежние значения из резервной копии.
    pub fn restore() {
        let _g = LOCK.lock();
        let backup = load_backup();
        let mut left = BTreeMap::new();
        let mut n = 0;
        for (k, prev) in backup {
            unsafe {
                if let Some(hk) = open(&k, KEY_READ | KEY_SET_VALUE) {
                    if write(hk, prev) {
                        n += 1;
                    } else {
                        left.insert(k, prev);
                    }
                    let _ = RegCloseKey(hk);
                }
            }
        }
        save_backup(&left);
        crate::log(&format!("баннеры Windows: возвращено прежнее состояние для {n} приложений"));
    }
}

static HIDE_TOASTS: AtomicBool = AtomicBool::new(false);

fn setting_hide_toasts() -> bool {
    crate::setting("hide_windows_toasts").as_deref() != Some("0")
}

/// Применить или откатить в отдельном потоке (реестр и диск не на главном потоке).
fn sync_banners(on: bool) {
    let prev = HIDE_TOASTS.swap(on, Ordering::AcqRel);
    if prev == on && !on {
        return;
    }
    if prev == on {
        // повторный вызов при смене других настроек: ключи уже обработаны
        return;
    }
    let _ = std::thread::Builder::new().name("notify-banners".into()).spawn(move || {
        if on {
            banners::hide_all();
        } else {
            banners::restore();
        }
    });
}

// ---------------- слушатель уведомлений (свой поток) ----------------

struct Incoming {
    aumid: String,
    app: String,
    title: String,
    body: String,
}

static QUEUE: Mutex<VecDeque<Incoming>> = Mutex::new(VecDeque::new());
static ENABLED: AtomicBool = AtomicBool::new(true);
static STOP: AtomicBool = AtomicBool::new(false);
static MAIN_THREAD: AtomicU32 = AtomicU32::new(0);

fn setting_enabled() -> bool {
    crate::setting("notify").as_deref() != Some("0")
}

fn wake_main() {
    let t = MAIN_THREAD.load(Ordering::Acquire);
    if t != 0 {
        unsafe {
            let _ = PostThreadMessageW(t, WM_NULL, WPARAM(0), LPARAM(0));
        }
    }
}

/// Тексты уведомления: первая строка заголовок, остальные склеены в текст.
fn read_notification(n: &windows::UI::Notifications::UserNotification) -> Option<Incoming> {
    let (aumid, app) = match n.AppInfo() {
        Ok(ai) => {
            let aumid = ai.AppUserModelId().map(|s| s.to_string_lossy()).unwrap_or_default();
            let name = ai.DisplayInfo().and_then(|d| d.DisplayName()).map(|s| s.to_string_lossy()).unwrap_or_default();
            (aumid, name)
        }
        Err(_) => (String::new(), String::new()),
    };
    let visual = n.Notification().ok()?.Visual().ok()?;
    let binding = visual.GetBinding(&windows::core::HSTRING::from("ToastGeneric")).ok().or_else(|| visual.Bindings().ok().and_then(|b| b.GetAt(0).ok()))?;
    let mut texts: Vec<String> = Vec::new();
    for t in &binding.GetTextElements().ok()? {
        let s = t.Text().map(|s| s.to_string_lossy()).unwrap_or_default();
        let s = s.trim().to_string();
        if !s.is_empty() {
            texts.push(s);
        }
    }
    if texts.is_empty() {
        return None;
    }
    let title = texts.remove(0);
    let body = texts.join(" ");
    let app = if app.is_empty() { aumid.clone() } else { app };
    Some(Incoming { aumid, app, title, body })
}

/// Цикл опроса. Ok(()) при остановке или когда слушатель недоступен (причина в логе).
fn listen() -> Result<()> {
    let l = UserNotificationListener::Current()?;
    // GetAccessStatus без идентичности пакета даёт ошибку: это и есть «слушатель недоступен»
    let mut st = l.GetAccessStatus()?;
    if st == UserNotificationListenerAccessStatus::Unspecified {
        st = l.RequestAccessAsync()?.join()?;
    }
    if st != UserNotificationListenerAccessStatus::Allowed {
        crate::log("уведомления: доступ к уведомлениям не разрешён пользователем (Параметры - Конфиденциальность - Уведомления), баннеры AquaShell выключены");
        return Ok(());
    }
    crate::log("уведомления: слушатель работает");
    let mut seen: std::collections::HashSet<u32> = std::collections::HashSet::new();
    let mut baseline = false;
    let mut fails = 0;
    let mut known_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
    while !STOP.load(Ordering::Acquire) {
        if !ENABLED.load(Ordering::Acquire) {
            seen.clear();
            baseline = false;
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }
        match l.GetNotificationsAsync(NotificationKinds::Toast).and_then(|op| op.join()) {
            Ok(list) => {
                fails = 0;
                let mut now: std::collections::HashSet<u32> = std::collections::HashSet::new();
                let mut fresh = Vec::new();
                for n in &list {
                    let Ok(id) = n.Id() else { continue };
                    now.insert(id);
                    if baseline && !seen.contains(&id) {
                        if let Some(inc) = read_notification(&n) {
                            if HIDE_TOASTS.load(Ordering::Acquire) {
                                banners::hide_new(&inc.aumid, &mut known_keys);
                            }
                            fresh.push(inc);
                        }
                    }
                }
                seen = now;
                baseline = true;
                if !fresh.is_empty() {
                    if let Ok(mut q) = QUEUE.lock() {
                        q.extend(fresh);
                    }
                    wake_main();
                }
            }
            Err(e) => {
                fails += 1;
                if fails >= 5 {
                    crate::log(&format!("уведомления: опрос слушателя не удаётся, останавливаюсь: {e}"));
                    return Ok(());
                }
            }
        }
        for _ in 0..10 {
            if STOP.load(Ordering::Acquire) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    Ok(())
}

fn spawn_listener() {
    let _ = std::thread::Builder::new().name("notify-listener".into()).spawn(|| unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let r = std::panic::catch_unwind(|| listen());
        match r {
            Ok(Ok(())) => {}
            Ok(Err(e)) => crate::log(&format!("уведомления: слушатель недоступен (нет идентичности пакета или доступа), баннеры выключены: {e}")),
            Err(_) => crate::log("уведомления: паника в слушателе, баннеры выключены"),
        }
        CoUninitialize();
    });
}

// ---------------- состояние баннеров (главный поток) ----------------

struct Banner {
    id: u64,
    app: String,
    title: String,
    body: String,
    aumid: String,
    icon: Option<ID2D1Bitmap1>,
    /// сколько секунд осталось висеть
    remaining: f32,
    leaving: bool,
    /// 0 = за краем справа, 1 = на месте
    slide: Spring,
    /// верх баннера (логические пиксели окна)
    y: Spring,
    hov: Spring,
}

struct Fonts {
    app: IDWriteTextFormat,
    title: IDWriteTextFormat,
    body: IDWriteTextFormat,
    time: IDWriteTextFormat,
    initial: IDWriteTextFormat,
}

struct PanelGlass {
    style: GlassStyle,
    backdrop: Option<DockGlass>,
}

impl PanelGlass {
    fn new(g: &Gfx, hwnd: HWND, style: GlassStyle, capture_screen: bool) -> Self {
        let backdrop = if style == GlassStyle::Plain {
            None
        } else {
            Self::capture(g, hwnd, capture_screen)
        };
        Self { style, backdrop }
    }

    fn capture(g: &Gfx, hwnd: HWND, capture_screen: bool) -> Option<DockGlass> {
        let mut win = RECT::default();
        unsafe { GetWindowRect(hwnd, &mut win).ok()? };
        let glass = match DockGlass::new(g) {
            Ok(glass) => glass,
            Err(e) => {
                crate::log(&format!("Уведомления и диалоги: стекло недоступно: {e}"));
                return None;
            }
        };
        if capture_screen && glass.backdrop_from_screen(g, win.left, win.top) {
            return Some(glass);
        }
        let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        let (mon, _) = crate::ccenter::monitor_info(hmon);
        // Если обои недоступны, DockGlass подставляет тёмный градиент.
        let _ = glass.backdrop_from_wallpaper(g, mon, win);
        Some(glass)
    }

    fn reload(&mut self, g: &Gfx, hwnd: HWND, style: GlassStyle) -> bool {
        if self.style == style {
            return false;
        }
        self.style = style;
        if style == GlassStyle::Plain {
            self.backdrop = None;
        } else if self.backdrop.is_none() {
            // Окно уже видно, поэтому прямой снимок захватил бы его содержимое.
            self.backdrop = Self::capture(g, hwnd, false);
        }
        true
    }

    fn active(&self) -> bool {
        self.style != GlassStyle::Plain && self.backdrop.is_some()
    }

    fn draw(&self, g: &Gfx, p: &DockParams) {
        if let Some(glass) = &self.backdrop {
            glass.draw_popup(g, p, self.style, 1.0);
        }
    }

    fn draw_plain(
        &self, g: &Gfx, brush: &ID2D1SolidColorBrush, bounds: D2D_RECT_F, radius: f32, scale: f32,
    ) {
        if self.active() {
            return;
        }
        let d = &g.d2d;
        let edge = (1.0 / scale).min(radius);
        let inset = edge / 2.0;
        unsafe {
            for step in (1..=10).rev() {
                let spread = step as f32;
                let shadow = rect(
                    bounds.left - spread, bounds.top + 3.0 - spread,
                    bounds.right + spread, bounds.bottom + 3.0 + spread,
                );
                brush.SetColor(&color(0.0, 0.0, 0.0, 0.006 + 0.004 * (10.0 - spread)));
                d.FillRoundedRectangle(&rounded(shadow, radius + spread), brush);
            }
            brush.SetColor(&color(0.11, 0.11, 0.12, 0.96));
            d.FillRoundedRectangle(&rounded(bounds, radius), brush);
            brush.SetColor(&color(1.0, 1.0, 1.0, 0.13));
            let inner = rect(bounds.left + inset, bounds.top + inset, bounds.right - inset, bounds.bottom - inset);
            d.DrawRoundedRectangle(&rounded(inner, radius - inset), brush, edge, None);
        }
    }
}

fn rounded(rect: D2D_RECT_F, radius: f32) -> D2D1_ROUNDED_RECT {
    D2D1_ROUNDED_RECT { rect, radiusX: radius, radiusY: radius }
}

fn in_rounded_rect(bounds: D2D_RECT_F, radius: f32, x: f32, y: f32) -> bool {
    let dx = (bounds.left + radius - x).max(x - (bounds.right - radius)).max(0.0);
    let dy = (bounds.top + radius - y).max(y - (bounds.bottom - radius)).max(0.0);
    dx * dx + dy * dy <= radius * radius
}

struct St {
    hwnd: HWND,
    g: Gfx,
    glass: PanelGlass,
    brush: ID2D1SolidColorBrush,
    f: Fonts,
    s: f32,
    banners: Vec<Banner>,
    region: Option<Vec<[i32; 5]>>,
    next_id: u64,
    press: Option<Press>,
    /// курсор в клиентских физических пикселях окна
    mouse: Option<(i32, i32)>,
    tracking: bool,
    need_frame: bool,
    last: Instant,
}

thread_local! {
    static STATE: RefCell<Option<St>> = const { RefCell::new(None) };
    static CLASS_OK: Cell<bool> = const { Cell::new(false) };
}

fn slide_spring(v: f32) -> Spring {
    Spring::unit(v, 0.46, 0.80)
}

fn slot_y(i: usize) -> f32 {
    M + i as f32 * (BH + GAP)
}

fn window_logical() -> (f32, f32) {
    (M + BW + EDGE, M + MAXN as f32 * (BH + GAP) + M)
}

/// Сдвиг баннера вправо в логических пикселях при slide (1 = на месте).
fn offset_x(slide: f32) -> f32 {
    ((1.0 - slide) * (BW + EDGE + M)).max(-8.0)
}

fn make_bitmap(g: &Gfx, ic: &crate::icons::Icon) -> Option<ID2D1Bitmap1> {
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
    unsafe { g.d2d.CreateBitmap(D2D_SIZE_U { width: ic.w, height: ic.h }, Some(ic.pixels.as_ptr() as *const _), ic.w * 4, &props).ok() }
}

fn norm(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(|c| c.to_lowercase()).collect()
}

fn exe_stem(p: &str) -> String {
    let name = p.rsplit(['\\', '/']).next().unwrap_or(p);
    name.rsplit_once('.').map(|(a, _)| a).unwrap_or(name).to_string()
}

/// Окно программы, приславшей уведомление: по AUMID, потом по имени exe и отображаемому имени.
fn find_window(aumid: &str, app: &str) -> Option<crate::winlist::AppWindow> {
    let list = crate::winlist::list();
    if !aumid.is_empty() {
        if let Some(w) = list.iter().find(|w| w.aumid.as_deref().map(|a| a.eq_ignore_ascii_case(aumid)).unwrap_or(false)) {
            return Some(w.clone());
        }
    }
    let na = norm(aumid);
    let nn = norm(app);
    list.into_iter().find(|w| {
        let stem = norm(&exe_stem(&w.exe));
        if stem.len() < 3 {
            return false;
        }
        (!na.is_empty() && (na == stem || (stem.len() >= 4 && na.contains(&stem)))) || (!nn.is_empty() && (nn == stem || norm(&crate::icons::display_name(&w.exe)) == nn))
    })
}

fn app_icon(aumid: &str, app: &str) -> Option<crate::icons::Icon> {
    if !aumid.is_empty() {
        if let Some(ic) = crate::icons::for_aumid(aumid, 96) {
            return Some(ic);
        }
        if aumid.to_lowercase().ends_with(".exe") {
            if let Some(ic) = crate::icons::for_path(aumid, 96) {
                return Some(ic);
            }
        }
    }
    let w = find_window(aumid, app)?;
    crate::icons::for_path(&w.exe, 96)
}

impl St {
    fn new(hwnd: HWND, ww: i32, wh: i32, s: f32, style: GlassStyle) -> Result<St> {
        let g = Gfx::new(hwnd, ww as u32, wh as u32)?;
        let glass = PanelGlass::new(&g, hwnd, style, true);
        let brush = unsafe { g.d2d.CreateSolidColorBrush(&color(1.0, 1.0, 1.0, 1.0), None)? };
        let dw = &g.dwrite;
        let fam = w!("Segoe UI Variable Text");
        let lead = DWRITE_TEXT_ALIGNMENT_LEADING;
        let f = Fonts {
            app: crate::ccenter::text_format(dw, fam, DWRITE_FONT_WEIGHT_SEMI_BOLD, 11.5, lead)?,
            title: crate::ccenter::text_format(dw, fam, DWRITE_FONT_WEIGHT_SEMI_BOLD, 13.0, lead)?,
            body: crate::ccenter::text_format(dw, fam, DWRITE_FONT_WEIGHT_NORMAL, 12.5, lead)?,
            time: crate::ccenter::text_format(dw, fam, DWRITE_FONT_WEIGHT_NORMAL, 11.0, DWRITE_TEXT_ALIGNMENT_TRAILING)?,
            initial: crate::ccenter::text_format(dw, fam, DWRITE_FONT_WEIGHT_SEMI_BOLD, 17.0, DWRITE_TEXT_ALIGNMENT_CENTER)?,
        };
        Ok(St { hwnd, g, glass, brush, f, s, banners: Vec::new(), region: None, next_id: 0, press: None, mouse: None, tracking: false, need_frame: true, last: Instant::now() })
    }

    fn add(&mut self, inc: Incoming) {
        // лишние (старше MAXN) начинают уходить сразу
        let live: Vec<usize> = self.banners.iter().enumerate().filter(|(_, b)| !b.leaving).map(|(i, _)| i).collect();
        if live.len() >= MAXN {
            for &i in live.iter().skip(MAXN - 1) {
                self.banners[i].leaving = true;
                self.banners[i].slide.set(0.0);
            }
        }
        let icon = app_icon(&inc.aumid, &inc.app).and_then(|ic| make_bitmap(&self.g, &ic));
        // новый сверху, остальные съезжают вниз
        let mut slide = slide_spring(0.0);
        slide.set(1.0);
        let mut y = Spring::apple(slot_y(0), 0.42, 0.86);
        y.snap(slot_y(0));
        self.next_id = self.next_id.wrapping_add(1);
        self.banners.insert(
            0,
            Banner { id: self.next_id, app: inc.app, title: inc.title, body: inc.body, aumid: inc.aumid, icon, remaining: HOLD_S, leaving: false, slide, y, hov: Spring::unit(0.0, 0.25, 0.9) },
        );
        for (i, b) in self.banners.iter_mut().enumerate().skip(1) {
            b.y.set(slot_y(i));
        }
        self.need_frame = true;
    }

    fn banner_rect_px(&self, b: &Banner) -> (f32, f32, f32, f32) {
        let s = self.s;
        let x0 = (M + offset_x(b.slide.value)) * s;
        (x0, b.y.value * s, x0 + BW * s, (b.y.value + BH) * s)
    }

    fn hit(&self, x: i32, y: i32) -> Option<usize> {
        let (x, y) = (x as f32, y as f32);
        self.banners.iter().position(|b| {
            let (l, t, r, bt) = self.banner_rect_px(b);
            !b.leaving && b.slide.value > 0.25
                && in_rounded_rect(rect(l, t, r, bt), RADIUS * self.s, x, y)
        })
    }

    fn hit_part(&self, x: i32, y: i32) -> Option<(u64, Part)> {
        let b = &self.banners[self.hit(x, y)?];
        let (left, top, _, _) = self.banner_rect_px(b);
        Some((b.id, gesture::part_at(BW, Point((x as f32 - left) / self.s, (y as f32 - top) / self.s))))
    }

    fn begin_press(&mut self, input: Input, x: i32, y: i32) -> bool {
        if self.press.is_some() { return false; }
        let Some((id, part)) = self.hit_part(x, y) else { return false };
        let b = self.banners.iter_mut().find(|b| b.id == id).unwrap();
        let slide = b.slide.value;
        b.slide.snap(slide); // Hold the exact position at the moment of contact.
        self.press = Some(Press::new(id, input, part, Point(x as f32 / self.s, y as f32 / self.s), slide));
        self.need_frame = true;
        true
    }

    fn move_press(&mut self, input: Input, x: i32, y: i32) {
        let Some(p) = self.press.as_mut().filter(|p| p.input == input) else { return };
        let Some(dx) = p.movement(Point(x as f32 / self.s, y as f32 / self.s)) else { return };
        if let Some(b) = self.banners.iter_mut().find(|b| b.id == p.id && !b.leaving) {
            b.slide.snap((p.start_slide - dx / (BW + EDGE + M)).max(0.0));
            self.need_frame = true;
        }
    }

    fn cancel_press(&mut self, input: Option<Input>) {
        if let Some(p) = self.press.take_if(|p| input.is_none() || Some(p.input) == input) {
            if let Some(b) = self.banners.iter_mut().find(|b| b.id == p.id && !b.leaving) {
                b.slide.set(1.0);
            }
            self.need_frame = true;
        }
    }

    fn finish_press(&mut self, input: Input, x: i32, y: i32) -> Option<(String, String)> {
        self.move_press(input, x, y);
        let p = self.press.take_if(|p| p.input == input)?;
        let action = p.finish(Point(x as f32 / self.s, y as f32 / self.s), self.hit_part(x, y));
        let b = self.banners.iter_mut().find(|b| b.id == p.id && !b.leaving)?;
        b.leaving = action != End::Cancel;
        b.slide.set(if b.leaving { 0.0 } else { 1.0 });
        self.need_frame = true;
        (action == End::Open).then(|| (b.aumid.clone(), b.app.clone()))
    }

    fn wants_frames(&self) -> bool {
        !self.banners.is_empty()
    }

    fn frame(&mut self) -> bool {
        let now = Instant::now();
        let mut dt = now.duration_since(self.last).as_secs_f32();
        if dt > 0.1 {
            dt = 1.0 / 60.0;
        }
        let dt = dt.clamp(0.001, 0.05);
        self.last = now;
        let hover = self.mouse.and_then(|(x, y)| self.hit(x, y));
        let mut moving = false;
        for (i, b) in self.banners.iter_mut().enumerate() {
            let hovered = hover == Some(i);
            b.hov.set(if hovered { 1.0 } else { 0.0 });
            if !b.leaving && !hovered && !self.press.is_some_and(|p| p.id == b.id) && b.slide.settled() {
                b.remaining -= dt;
                if b.remaining <= 0.0 {
                    b.leaving = true;
                    b.slide.set(0.0);
                }
            }
            b.slide.step(dt);
            b.y.step(dt);
            b.hov.step(dt);
            if !b.slide.settled() || !b.y.settled() || !b.hov.settled() {
                moving = true;
            }
        }
        // ушедшие за край убираем, остальные съезжают вверх
        let before = self.banners.len();
        self.banners.retain(|b| !(b.leaving && b.slide.value <= 0.01 && b.slide.settled()));
        if self.banners.len() != before {
            for (i, b) in self.banners.iter_mut().enumerate() {
                b.y.set(slot_y(i));
            }
            moving = true;
        }
        if self.banners.is_empty() {
            return true;
        }
        if moving || self.need_frame {
            self.need_frame = false;
            return self.render();
        }
        true
    }

    fn set_brush(&self, c: D2D1_COLOR_F) -> &ID2D1SolidColorBrush {
        unsafe { self.brush.SetColor(&c) };
        &self.brush
    }

    fn text(&self, s: &str, f: &IDWriteTextFormat, rc: D2D_RECT_F, c: D2D1_COLOR_F) {
        let t: Vec<u16> = s.encode_utf16().collect();
        unsafe { self.g.d2d.DrawText(&t, f, &rc, self.set_brush(c), D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL) };
    }

    /// HTTRANSPARENT alone can only pass input through windows of the same thread.
    /// The topmost composition surface covers four slots even when only one is occupied:
    /// exclude its holes at the HWND level, before Windows chooses the target thread.
    /// Window regions clip drawing too, so include cards until their exit animation finishes.
    fn apply_card_region(&mut self) -> bool {
        let mut shape = Vec::with_capacity(self.banners.len());
        let diameter = (2.0 * RADIUS * self.s).round().max(1.0) as i32;
        for b in &self.banners {
            let (l,t,r,bt) = self.banner_rect_px(b);
            if l < self.g.w as f32 && t < self.g.h as f32 && r > 0. && bt > 0. {
                shape.push([l.round() as i32,t.round() as i32,r.round() as i32,bt.round() as i32,diameter]);
            }
        }
        if self.region.as_ref() == Some(&shape) { return true; }
        unsafe {
            let all = CreateRectRgn(0,0,0,0);
            if all.is_invalid() { return false; }
            for &[l,t,r,bt,d] in &shape {
                let one = CreateRoundRectRgn(l,t,r,bt,d,d);
                if one.is_invalid() { let _=DeleteObject(all.into()); return false; }
                let ok=CombineRgn(Some(all),Some(all),Some(one),RGN_OR) != RGN_ERROR;
                let _=DeleteObject(one.into());
                if !ok { let _=DeleteObject(all.into()); return false; }
            }
            // Success transfers ownership to USER32. Never fall back to a rectangular blocker.
            if SetWindowRgn(self.hwnd,Some(all),false)==0 { let _=DeleteObject(all.into());return false; }
        }
        self.region = Some(shape);
        true
    }

    fn render(&mut self) -> bool {
        if !self.apply_card_region() { return false; }
        let s = self.s;
        self.g.clear();
        if self.glass.active() {
            for b in &self.banners {
                let ox = offset_x(b.slide.value);
                let p = DockParams {
                    view_size: [self.g.w as f32, self.g.h as f32],
                    panel_center: [(M + ox + BW / 2.0) * s, (b.y.value + BH / 2.0) * s],
                    panel_half: [BW / 2.0 * s, BH / 2.0 * s],
                    radius: RADIUS * s,
                    liquid: 1.0,
                    time: 0.0,
                    dpi: s,
                    mouse: self.mouse.map(|(x, y)| [x as f32, y as f32]).unwrap_or([-1.0, -1.0]),
                    opacity: 1.0,
                    ..Default::default()
                };
                self.glass.draw(&self.g, &p);
            }
        }
        let d = &self.g.d2d;
        let r = unsafe {
            d.BeginDraw();
            d.SetTransform(&Matrix3x2 { m11: s, m12: 0.0, m21: 0.0, m22: s, m31: 0.0, m32: 0.0 });
            for b in &self.banners {
                self.draw_banner(b);
            }
            d.EndDraw(None, None)
        };
        if let Err(e) = r {
            crate::log(&format!("уведомления: EndDraw: {e}"));
            return false;
        }
        self.g.present();
        true
    }

    fn draw_banner(&self, b: &Banner) {
        let ox = M + offset_x(b.slide.value);
        let top = b.y.value;
        let card = rect(ox, top, ox + BW, top + BH);
        let d = &self.g.d2d;
        self.glass.draw_plain(&self.g, &self.brush, card, RADIUS, self.s);
        unsafe {
            let hover = b.hov.value.clamp(0.0, 1.0);
            if hover > 0.0 {
                let inset = rect(card.left + 2.0, card.top + 2.0, card.right - 2.0, card.bottom - 2.0);
                d.FillRoundedRectangle(&rounded(inset, RADIUS - 2.0), self.set_brush(color(1.0, 1.0, 1.0, 0.06 * hover)));
            }
            // значок программы
            let ir = rect(ox + 14.0, top + (BH - ICON) / 2.0, ox + 14.0 + ICON, top + (BH + ICON) / 2.0);
            match &b.icon {
                Some(bmp) => d.DrawBitmap(bmp, Some(&ir), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None),
                None => {
                    d.FillRoundedRectangle(&rounded(ir, 9.0), self.set_brush(color(1.0, 1.0, 1.0, 0.14)));
                    let letter: String = b.app.chars().next().map(|c| c.to_uppercase().collect()).unwrap_or_else(|| "?".into());
                    self.text(&letter, &self.f.initial, ir, color(1.0, 1.0, 1.0, 0.85));
                }
            }
        }
        let tx = ox + 14.0 + ICON + 11.0;
        let tr = ox + BW - 14.0;
        let cx = card.right - gesture::CLOSE_FROM_RIGHT;
        let cy = card.top + gesture::CLOSE_FROM_TOP;
        let time_right = cx - 17.0;
        unsafe {
            let hot = self.mouse.and_then(|(x, y)| self.hit_part(x, y)) == Some((b.id, Part::Close));
            let ink = self.set_brush(color(0.10, 0.10, 0.12, if hot { 0.88 } else { 0.68 }));
            d.FillEllipse(&D2D1_ELLIPSE { point: Vector2 { x: cx, y: cy }, radiusX: 9.0, radiusY: 9.0 }, ink);
            let ink = self.set_brush(color(1.0, 1.0, 1.0, 0.96));
            let pt = |x, y| Vector2 { x: cx + x, y: cy + y };
            d.DrawLine(pt(-3.0, -3.0), pt(3.0, 3.0), ink, 1.65, None);
            d.DrawLine(pt(-3.0, 3.0), pt(3.0, -3.0), ink, 1.65, None);
        }
        self.text(&b.app, &self.f.app, rect(tx, top + 9.0, time_right - 52.0, top + 25.0), color(1.0, 1.0, 1.0, 0.6));
        self.text("сейчас", &self.f.time, rect(time_right - 52.0, top + 9.0, time_right, top + 25.0), color(1.0, 1.0, 1.0, 0.5));
        let (title_top, body_top) = (top + 25.0, top + 44.0);
        self.text(&b.title, &self.f.title, rect(tx, title_top, tr, title_top + 19.0), color(1.0, 1.0, 1.0, 0.96));
        if !b.body.is_empty() {
            self.text(&b.body, &self.f.body, rect(tx, body_top, tr, body_top + 19.0), color(1.0, 1.0, 1.0, 0.78));
        }
    }
}

// ---------------- окно ----------------

fn register_class(hinst: HINSTANCE) -> bool {
    if CLASS_OK.with(|c| c.get()) {
        return true;
    }
    if let Err(e) = register_window_class(hinst, CLASS, Some(wndproc)) {
        crate::log(&format!("уведомления: RegisterClassExW: {e}"));
        return false;
    }
    CLASS_OK.with(|c| c.set(true));
    true
}

fn register_window_class(hinst: HINSTANCE, class: PCWSTR, wndproc: WNDPROC) -> Result<()> {
    unsafe {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: wndproc,
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: class,
            ..Default::default()
        };
        if RegisterClassExW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            return Err(windows::core::Error::from_thread());
        }
    }
    Ok(())
}

fn create_window() -> Result<St> {
    create_styled_window(glass_style("notify"))
}

fn create_styled_window(style: GlassStyle) -> Result<St> {
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None)?.into();
        if !register_class(hinst) {
            return Err(windows::core::Error::from(E_FAIL));
        }
        let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let (mon, s) = crate::ccenter::monitor_info(hmon);
        let (lw, lh) = window_logical();
        let (ww, wh) = ((lw * s).round() as i32, (lh * s).round() as i32);
        let wx = mon.right - ww;
        let wy = mon.top + crate::menubar::overlay_inset(s) + (TOP_GAP * s).round() as i32 - (M * s).round() as i32;
        let ex = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP;
        let hwnd = CreateWindowExW(ex, CLASS, w!("Уведомления AquaShell"), WS_POPUP, wx, wy, ww, wh, None, None, Some(hinst), None)?;
        let pref = DWMWCP_DONOTROUND;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &pref as *const _ as *const _, std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32);
        match St::new(hwnd, ww, wh, s, style) {
            Ok(mut st) => {
                // пустой прозрачный кадр до показа, чтобы не мелькнул мусор
                if !st.render() {
                    let _ = DestroyWindow(hwnd);
                    return Err(windows::core::Error::from(E_FAIL));
                }
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                Ok(st)
            }
            Err(e) => {
                let _ = DestroyWindow(hwnd);
                Err(e)
            }
        }
    }
}

/// Окно создаётся лениво при первом уведомлении и уничтожается, когда баннеров не осталось
/// (следующее снова снимет свежий фон).
fn kill_window() {
    let st = STATE.with(|c| c.try_borrow_mut().ok().and_then(|mut g| g.take()));
    if let Some(st) = st {
        let h = st.hwnd;
        drop(st);
        unsafe {
            let _ = DestroyWindow(h);
        }
    }
}

// ---------------- общий интерфейс модуля ----------------

pub fn start(_hinst: HINSTANCE) {
    MAIN_THREAD.store(unsafe { GetCurrentThreadId() }, Ordering::Release);
    ENABLED.store(setting_enabled(), Ordering::Release);
    sync_banners(setting_hide_toasts());
    spawn_listener();
}

/// Показать собственный баннер AquaShell (например «Найден Surround 5.1»). Если уведомления выключены, молчим.
pub fn post_banner(title: &str, body: &str) {
    if !ENABLED.load(Ordering::Acquire) {
        return;
    }
    if let Ok(mut q) = QUEUE.lock() {
        q.push_back(Incoming { aumid: String::new(), app: "AquaShell".into(), title: title.into(), body: body.into() });
    }
    wake_main();
}

pub fn reload_settings() {
    reload_dialog_glass();
    sync_banners(setting_hide_toasts());
    let on = setting_enabled();
    ENABLED.store(on, Ordering::Release);
    if !on {
        if let Ok(mut q) = QUEUE.lock() {
            q.clear();
        }
    }
    STATE.with(|c| {
        if let Ok(mut g) = c.try_borrow_mut() {
            if let Some(st) = g.as_mut() {
                st.need_frame |= st.glass.reload(&st.g, st.hwnd, glass_style("notify"));
                if !on {
                    // Показанные баннеры доигрывают уход.
                    for b in st.banners.iter_mut() {
                        b.leaving = true;
                        b.slide.set(0.0);
                    }
                }
            }
        }
    });
}

pub fn wants_frames() -> bool {
    if dialog_wants_frames() {
        return true;
    }
    if QUEUE.lock().map(|q| !q.is_empty()).unwrap_or(false) {
        return true;
    }
    STATE.with(|c| c.try_borrow().ok().and_then(|g| g.as_ref().map(|st| st.wants_frames())).unwrap_or(false))
}

pub fn frame() {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        open_pending_dialog();
        frame_dialog();
        let incoming: Vec<Incoming> = if ENABLED.load(Ordering::Acquire) { QUEUE.lock().map(|mut q| q.drain(..).collect()).unwrap_or_default() } else { Vec::new() };
        let have = STATE.with(|c| c.try_borrow().map(|g| g.is_some()).unwrap_or(true));
        if !have && !incoming.is_empty() {
            match create_window() {
                Ok(st) => STATE.with(|c| {
                    if let Ok(mut g) = c.try_borrow_mut() {
                        *g = Some(st);
                    }
                }),
                Err(e) => {
                    crate::log(&format!("уведомления: окно баннера не создалось: {e}"));
                    return;
                }
            }
        }
        let mut dead = false;
        STATE.with(|c| {
            if let Ok(mut g) = c.try_borrow_mut() {
                if let Some(st) = g.as_mut() {
                    for inc in incoming {
                        st.add(inc);
                    }
                    if st.wants_frames() {
                        dead = !st.frame() || !st.wants_frames();
                    } else {
                        dead = true;
                    }
                }
            }
        });
        if dead {
            kill_window();
        }
    }));
    if r.is_err() {
        crate::log("уведомления: паника в кадре, закрываю баннеры");
        kill_window();
    }
}

pub fn shutdown() {
    STOP.store(true, Ordering::Release);
    if let Ok(mut request) = DIALOG_REQUEST.lock() {
        request.take();
    }
    if let Some(hwnd) = DIALOG.with(|d| d.borrow().as_ref().map(|st| st.hwnd)) {
        finish_dialog(hwnd, false);
    }
    kill_window();
}

// ---------------- сообщения окна ----------------

fn client_point(hwnd: HWND, lp: LPARAM) -> (i32, i32) {
    let _ = hwnd;
    (lp.0 as i16 as i32, (lp.0 >> 16) as i16 as i32)
}

/// Системные уведомления с «непакетными» AUMID (Windows.Defender.SecurityCenter и т.п.): запустить такой
/// AUMID нельзя, зато у них есть протокол или страница параметров. Публичного API «нажать» на чужое
/// уведомление в Windows нет, а атрибут launch в UserNotification не отдаётся, поэтому это практичный путь.
fn system_target(aumid: &str) -> Option<&'static str> {
    let a = aumid.to_lowercase();
    Some(match a.as_str() {
        "windows.defender.securitycenter" | "windows.systemtoast.securitycenter" | "windows.systemtoast.securityandmaintenance" => "windowsdefender:",
        "windows.systemtoast.autoplay" => "ms-settings:autoplay",
        "windows.systemtoast.startupapp" => "ms-settings:startupapps",
        "windows.systemtoast.bthquickpair" => "ms-settings:bluetooth",
        "windows.systemtoast.windowsupdate" | "windows.systemtoast.updatesessionorchestrator" => "ms-settings:windowsupdate",
        _ => {
            if a.contains("sechealthui") || a.contains("windowsdefender") {
                "windowsdefender:"
            } else {
                return None;
            }
        }
    })
}

/// Запуск вне главного потока (ShellExecute и COM могут ждать): протокол, AUMID пакета или shell:AppsFolder.
fn launch_async(aumid: String, protocol: Option<&'static str>) {
    let _ = std::thread::Builder::new().name("notify-open".into()).spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        if let Some(uri) = protocol {
            let f: Vec<u16> = uri.encode_utf16().chain(std::iter::once(0)).collect();
            let r = windows::Win32::UI::Shell::ShellExecuteW(None, w!("open"), PCWSTR(f.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
            let code = r.0 as isize;
            crate::log(&format!("уведомления: клик, AUMID {aumid}: способ протокол {uri}, код {code}{}", if code <= 32 { " (не удалось)" } else { "" }));
        } else if aumid.contains('!') {
            // пакетное приложение (UWP, MSIX): IApplicationActivationManager, как делает сама Windows
            let a: Vec<u16> = aumid.encode_utf16().chain(std::iter::once(0)).collect();
            let r = CoCreateInstance::<_, windows::Win32::UI::Shell::IApplicationActivationManager>(&windows::Win32::UI::Shell::ApplicationActivationManager, None, CLSCTX_LOCAL_SERVER)
                .and_then(|m| m.ActivateApplication(PCWSTR(a.as_ptr()), PCWSTR::null(), windows::Win32::UI::Shell::AO_NONE));
            match r {
                Ok(pid) => crate::log(&format!("уведомления: клик, AUMID {aumid}: способ ActivateApplication, процесс {pid}")),
                Err(e) => {
                    crate::log(&format!("уведомления: клик, AUMID {aumid}: ActivateApplication не удался ({e}), пробую shell:AppsFolder"));
                    open_apps_folder(&aumid);
                }
            }
        } else if aumid.to_lowercase().ends_with(".exe") && aumid.contains('\\') {
            crate::log(&format!("уведомления: клик, AUMID {aumid}: способ запуск exe"));
            crate::winlist::launch(&aumid, "");
        } else {
            open_apps_folder(&aumid);
        }
        CoUninitialize();
    });
}

/// Настольные программы с AUMID из ярлыка меню «Пуск»: explorer.exe shell:AppsFolder\<AUMID>.
unsafe fn open_apps_folder(aumid: &str) {
    let f: Vec<u16> = "explorer.exe".encode_utf16().chain(std::iter::once(0)).collect();
    let p: Vec<u16> = format!("shell:AppsFolder\\{aumid}").encode_utf16().chain(std::iter::once(0)).collect();
    let r = windows::Win32::UI::Shell::ShellExecuteW(None, w!("open"), PCWSTR(f.as_ptr()), PCWSTR(p.as_ptr()), PCWSTR::null(), SW_SHOWNORMAL);
    let code = r.0 as isize;
    crate::log(&format!("уведомления: клик, AUMID {aumid}: способ explorer shell:AppsFolder, код {code}{}", if code <= 32 { " (не удалось)" } else { "" }));
}

/// Действие по клику (главный поток, вне заимствования состояния). Порядок: известная системная цель
/// (протокол), иначе существующее окно приложения (поднять), иначе запуск по AUMID. Для пакетных
/// приложений AUMID активируется и при наличии окна (достаёт из трея и из свёрнутого состояния).
fn open_app(aumid: &str, app: &str) {
    if let Some(uri) = system_target(aumid) {
        // окно Защитника Windows уже может быть открыто: поднимаем его, а протокол всё равно отправляем
        if let Some(w) = find_window(aumid, app) {
            crate::log(&format!("уведомления: клик, AUMID {aumid}: поднимаю существующее окно «{}»", w.title));
            crate::winlist::activate(w.hwnd);
        }
        launch_async(aumid.to_string(), Some(uri));
        return;
    }
    let win = find_window(aumid, app);
    let packaged = aumid.contains('!');
    if let Some(w) = &win {
        crate::log(&format!("уведомления: клик, AUMID {aumid}: способ поднять окно «{}»", w.title));
        crate::winlist::activate(w.hwnd);
        if !packaged {
            return;
        }
    }
    if aumid.is_empty() {
        if win.is_none() {
            crate::log(&format!("уведомления: клик по «{app}»: нет ни AUMID, ни окна, открывать нечего"));
        }
        return;
    }
    if aumid.starts_with("NotifyIconGeneratedAumid_") && win.is_none() {
        crate::log(&format!("уведомления: клик по «{app}» ({aumid}): значок в трее без окна, запускать нечем"));
        return;
    }
    launch_async(aumid.to_string(), None);
}

fn with_banner<T>(hwnd: HWND, f: impl FnOnce(&mut St) -> T) -> Option<T> {
    STATE.with(|c| c.try_borrow_mut().ok()?.as_mut().filter(|st| st.hwnd == hwnd).map(f))
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => {
            // мимо баннеров окно прозрачно для мыши
            let mut pt = POINT { x: lp.0 as i16 as i32, y: (lp.0 >> 16) as i16 as i32 };
            let mapped = ScreenToClient(hwnd, &mut pt).as_bool();
            let over = mapped && STATE.with(|c| c.try_borrow().ok().is_some_and(|g|
                g.as_ref().is_some_and(|st| st.hwnd == hwnd && st.hit(pt.x, pt.y).is_some())));
            return LRESULT((if over { HTCLIENT as i32 } else { HTTRANSPARENT }) as isize);
        }
        WM_MOUSEMOVE => {
            let (x, y) = client_point(hwnd, lp);
            STATE.with(|c| {
                if let Ok(mut g) = c.try_borrow_mut() {
                    if let Some(st) = g.as_mut() {
                        st.move_press(Input::Mouse, x, y);
                        st.mouse = Some((x, y));
                        st.need_frame = true;
                        if !st.tracking {
                            st.tracking = true;
                            let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                            let _ = TrackMouseEvent(&mut tme);
                        }
                    }
                }
            });
            return LRESULT(0);
        }
        WM_MOUSELEAVE => {
            STATE.with(|c| {
                if let Ok(mut g) = c.try_borrow_mut() {
                    if let Some(st) = g.as_mut() {
                        st.mouse = None;
                        st.tracking = false;
                        st.need_frame = true;
                    }
                }
            });
            return LRESULT(0);
        }
        WM_SETCURSOR => {
            if (lp.0 & 0xFFFF) as u32 == HTCLIENT {
                if let Ok(c) = LoadCursorW(None, IDC_HAND) {
                    let _ = SetCursor(Some(c));
                }
                return LRESULT(1);
            }
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            let (x, y) = client_point(hwnd, lp);
            if with_banner(hwnd, |st| st.begin_press(Input::Mouse, x, y)) == Some(true) {
                // Capture/release can synchronously re-enter the wndproc: no RefCell borrow here.
                SetCapture(hwnd);
            }
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let (x, y) = client_point(hwnd, lp);
            let target = with_banner(hwnd, |st| st.finish_press(Input::Mouse, x, y)).flatten();
            if GetCapture() == hwnd { let _ = ReleaseCapture(); }
            if let Some((aumid, app)) = target { open_app(&aumid, &app); }
            return LRESULT(0);
        }
        WM_CAPTURECHANGED | WM_CANCELMODE => {
            with_banner(hwnd, |st| st.cancel_press(if msg == WM_CANCELMODE { None } else { Some(Input::Mouse) }));
            if msg == WM_CANCELMODE && GetCapture() == hwnd { let _ = ReleaseCapture(); }
            return LRESULT(0);
        }
        WM_POINTERDOWN | WM_POINTERUPDATE | WM_POINTERUP | WM_POINTERCAPTURECHANGED => {
            let id = (wp.0 & 0xffff) as u16;
            let source = Input::Touch(id);
            let flags = (wp.0 >> 16) as u32;
            let tracked = with_banner(hwnd, |st| st.press.is_some_and(|p| p.input == source)).unwrap_or(false);
            if !tracked {
                let mut kind = POINTER_INPUT_TYPE::default();
                if GetPointerType(id as u32, &mut kind).is_err() || kind != PT_TOUCH { return DefWindowProcW(hwnd, msg, wp, lp); }
                // Handle the whole touch stream; do not promote another finger to a click.
                if msg != WM_POINTERDOWN || flags & POINTER_MESSAGE_FLAG_PRIMARY == 0 { return LRESULT(0); }
            }
            let mut pt = POINT { x: lp.0 as i16 as i32, y: (lp.0 >> 16) as i16 as i32 };
            if msg == WM_POINTERCAPTURECHANGED || flags & POINTER_MESSAGE_FLAG_CANCELED != 0
                || !ScreenToClient(hwnd, &mut pt).as_bool() {
                with_banner(hwnd, |st| st.cancel_press(Some(source)));
                return LRESULT(0);
            }
            match msg {
                WM_POINTERDOWN => { with_banner(hwnd, |st| st.begin_press(source, pt.x, pt.y)); }
                WM_POINTERUPDATE => { with_banner(hwnd, |st| st.move_press(source, pt.x, pt.y)); }
                WM_POINTERUP => {
                    let target = with_banner(hwnd, |st| st.finish_press(source, pt.x, pt.y)).flatten();
                    if let Some((aumid, app)) = target { open_app(&aumid, &app); }
                }
                _ => {}
            }
            return LRESULT(0);
        }
        WM_RBUTTONUP => {
            let (x, y) = client_point(hwnd, lp);
            with_banner(hwnd, |st| {
                if let Some(i) = st.hit(x, y) {
                    let b = &mut st.banners[i];
                    b.leaving = true;
                    b.slide.set(0.0);
                    st.need_frame = true;
                }
            });
            return LRESULT(0);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let _ = BeginPaint(hwnd, &mut ps);
            let _ = EndPaint(hwnd, &ps);
            STATE.with(|c| {
                if let Ok(mut g) = c.try_borrow_mut() {
                    if let Some(st) = g.as_mut() {
                        st.need_frame = true;
                    }
                }
            });
            return LRESULT(0);
        }
        WM_DPICHANGED | WM_DISPLAYCHANGE => return LRESULT(0),
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

// ---------------- диалог обновления ----------------

const DIALOG_W: f32 = 260.0;
const DIALOG_PAD: f32 = 22.0;
const DIALOG_INSET: f32 = 18.0;
const DIALOG_ICON: f32 = 60.0;
const BUTTON_H: f32 = 28.0;
const BUTTON_R: f32 = 8.0;
const DIALOG_OPEN: Duration = Duration::from_millis(220);
const DIALOG_CLOSE: Duration = Duration::from_millis(140);

struct DialogRequest {
    title: String,
    message: String,
    confirm: bool,
    /// подписи кнопок (отказ, согласие); пусто: «Позже» и «Обновить»
    labels: Option<(String, String)>,
    /// своя картинка вместо значка AquaShell (PNG, ICO, путь к программе)
    icon: Option<String>,
    /// жёлтый значок «осторожно» в углу картинки, кнопка согласия красная
    warning: bool,
    reply: Sender<bool>,
}

static DIALOG_REQUEST: Mutex<Option<DialogRequest>> = Mutex::new(None);

thread_local! {
    static DIALOG: RefCell<Option<UpdateDialog>> = const { RefCell::new(None) };
}

/// Поток обновления ждёт ответа, пока главный поток рисует окно и обрабатывает ввод.
pub(crate) fn update_dialog(title: &str, message: &str, confirm: bool) -> bool {
    let main = MAIN_THREAD.load(Ordering::Acquire);
    if main == 0 || main == unsafe { GetCurrentThreadId() } {
        return false;
    }
    let (reply, answer) = mpsc::channel();
    {
        let Ok(mut pending) = DIALOG_REQUEST.lock() else {
            return false;
        };
        if STOP.load(Ordering::Acquire) || pending.is_some() {
            return false;
        }
        *pending = Some(DialogRequest {
            title: title.into(),
            message: message.into(),
            confirm,
            labels: None,
            icon: None,
            warning: false,
            reply,
        });
    }
    wake_main();
    answer.recv().unwrap_or(false)
}

/// Вопрос в стиле macOS со своей картинкой и подписями кнопок. Вызывать только из фонового потока:
/// ждёт ответа, пока главный поток рисует окно. true: нажата кнопка согласия.
pub(crate) fn ask_dialog(title: &str, message: &str, cancel: &str, ok: &str, icon: Option<String>, warning: bool) -> bool {
    let main = MAIN_THREAD.load(Ordering::Acquire);
    if main == 0 || main == unsafe { GetCurrentThreadId() } {
        return false;
    }
    let (reply, answer) = mpsc::channel();
    {
        let Ok(mut pending) = DIALOG_REQUEST.lock() else {
            return false;
        };
        if STOP.load(Ordering::Acquire) || pending.is_some() {
            return false;
        }
        *pending = Some(DialogRequest {
            title: title.into(),
            message: message.into(),
            confirm: true,
            labels: Some((cancel.into(), ok.into())),
            icon,
            warning,
            reply,
        });
    }
    wake_main();
    answer.recv().unwrap_or(false)
}

struct DialogLayout {
    title: IDWriteTextLayout,
    body: IDWriteTextLayout,
    title_y: f32,
    body_y: f32,
    button_y: f32,
}

impl DialogLayout {
    fn new(request: &DialogRequest) -> Result<Self> {
        let dw: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)? };
        let width = DIALOG_W - 2.0 * DIALOG_INSET;
        let layout = |text: &str, weight, size, max_height| -> Result<(IDWriteTextLayout, f32)> {
            let format = crate::ccenter::text_format(
                &dw, w!("Segoe UI Variable Text"), weight, size, DWRITE_TEXT_ALIGNMENT_CENTER,
            )?;
            let text: Vec<u16> = text.encode_utf16().collect();
            unsafe {
                format.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP)?;
                format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR)?;
                let layout = dw.CreateTextLayout(&text, &format, width, max_height)?;
                let mut metrics = DWRITE_TEXT_METRICS::default();
                layout.GetMetrics(&mut metrics)?;
                Ok((layout, metrics.height.ceil().min(max_height)))
            }
        };
        let (title, title_h) = layout(&request.title, DWRITE_FONT_WEIGHT_SEMI_BOLD, 18.0, 46.0)?;
        let (body, body_h) = layout(&request.message, DWRITE_FONT_WEIGHT_NORMAL, 44.0 / 3.0, 112.0)?;
        let title_y = DIALOG_PAD + DIALOG_INSET + DIALOG_ICON + 12.0;
        let body_y = title_y + title_h + 6.0;
        let button_y = body_y + body_h + 16.0;
        Ok(Self { title, body, title_y, body_y, button_y })
    }

    fn height(&self) -> f32 {
        self.button_y + BUTTON_H + DIALOG_INSET + DIALOG_PAD
    }

    fn card(&self) -> D2D_RECT_F {
        rect(DIALOG_PAD, DIALOG_PAD, DIALOG_PAD + DIALOG_W, self.height() - DIALOG_PAD)
    }
}

struct DialogClosing {
    start: Instant,
    scale: f32,
    opacity: f32,
    confirmed: bool,
}

struct UpdateDialog {
    hwnd: HWND,
    g: Gfx,
    glass: PanelGlass,
    brush: ID2D1SolidColorBrush,
    icon: Option<ID2D1Bitmap1>,
    layout: DialogLayout,
    button_format: IDWriteTextFormat,
    request: DialogRequest,
    s: f32,
    focus: usize,
    keyboard_focus: bool,
    hover: Option<usize>,
    pressed: Option<usize>,
    tracking: bool,
    button_light: [Spring; 2],
    effect: IDCompositionEffectGroup,
    opening_scale: Spring,
    scale: f32,
    opacity: f32,
    opening: bool,
    closing: Option<DialogClosing>,
    shown_at: Instant,
    last_frame: Instant,
    dirty: bool,
}

impl UpdateDialog {
    fn new(hwnd: HWND, w: i32, h: i32, s: f32, request: DialogRequest, layout: DialogLayout) -> Result<Self> {
        let g = Gfx::new(hwnd, w as u32, h as u32)?;
        let glass = PanelGlass::new(&g, hwnd, glass_style("dialog"), true);
        let button_format = crate::ccenter::text_format(
            &g.dwrite, w!("Segoe UI Variable Text"), DWRITE_FONT_WEIGHT_SEMI_BOLD, 13.0,
            DWRITE_TEXT_ALIGNMENT_CENTER,
        )?;
        let icon_size = (DIALOG_ICON * s).ceil() as u32;
        let own = request.icon.as_deref().and_then(|spec| crate::icons::from_spec(spec, icon_size)).and_then(|icon| make_bitmap(&g, &icon));
        let icon = own.or_else(|| std::env::current_exe().ok()
            .and_then(|exe| {
                let path = exe.to_string_lossy();
                if crate::icons::resource_count(&path) == 0 {
                    return None;
                }
                crate::icons::from_resource(&path, 0, icon_size)
            })
            .and_then(|icon| make_bitmap(&g, &icon)));
        let (brush, effect) = unsafe {
            let brush = g.d2d.CreateSolidColorBrush(&color(1.0, 1.0, 1.0, 1.0), None)?;
            let effect = g.dcomp.CreateEffectGroup()?;
            effect.SetOpacity2(0.0)?;
            g.visual.SetEffect(&effect)?;
            (brush, effect)
        };
        let mut opening_scale = Spring::unit(0.92, 0.22, 0.75);
        opening_scale.set(1.0);
        let focus = request.confirm as usize;
        let now = Instant::now();
        Ok(Self {
            hwnd,
            g,
            glass,
            brush,
            icon,
            layout,
            button_format,
            request,
            s,
            focus,
            keyboard_focus: false,
            hover: None,
            pressed: None,
            tracking: false,
            button_light: [Spring::unit(0.0, 0.19, 0.9); 2],
            effect,
            opening_scale,
            scale: 0.92,
            opacity: 0.0,
            opening: true,
            closing: None,
            shown_at: now,
            last_frame: now,
            dirty: false,
        })
    }

    fn brush(&self, c: D2D1_COLOR_F) -> &ID2D1SolidColorBrush {
        unsafe { self.brush.SetColor(&c) };
        &self.brush
    }

    fn button_count(&self) -> usize {
        if self.request.confirm { 2 } else { 1 }
    }

    fn button(&self, i: usize) -> (D2D_RECT_F, &str) {
        let left = DIALOG_PAD + DIALOG_INSET;
        let right = DIALOG_PAD + DIALOG_W - DIALOG_INSET;
        let center = (left + right) / 2.0;
        let (left, right, label) = match (self.request.confirm, i) {
            (false, _) => (left, right, "ОК"),
            (true, 0) => (left, center - 4.0, self.request.labels.as_ref().map_or("Позже", |l| l.0.as_str())),
            (true, _) => (center + 4.0, right, self.request.labels.as_ref().map_or("Обновить", |l| l.1.as_str())),
        };
        let y = self.layout.button_y;
        (rect(left, y, right, y + BUTTON_H), label)
    }

    fn logical_point(&self, x: i32, y: i32) -> (f32, f32) {
        let (cx, cy) = (self.g.w as f32 / 2.0, self.g.h as f32 / 2.0);
        let x = cx + (x as f32 - cx) / self.scale;
        let y = cy + (y as f32 - cy) / self.scale;
        (x / self.s, y / self.s)
    }

    fn hit(&self, x: i32, y: i32) -> Option<usize> {
        let (x, y) = self.logical_point(x, y);
        (0..self.button_count()).find(|&i| {
            let (r, _) = self.button(i);
            in_rounded_rect(r, BUTTON_R, x, y)
        })
    }

    fn commit_pose(&self) -> Result<()> {
        let scale = self.scale;
        let m = Matrix3x2 {
            m11: scale, m12: 0.0, m21: 0.0, m22: scale,
            m31: (1.0 - scale) * self.g.w as f32 / 2.0,
            m32: (1.0 - scale) * self.g.h as f32 / 2.0,
        };
        unsafe {
            self.effect.SetOpacity2(self.opacity)?;
            self.g.visual.SetTransform2(&m)?;
            self.g.dcomp.Commit()
        }
    }

    fn wants_frames(&self) -> bool {
        self.opening || self.closing.is_some() || self.dirty
            || self.button_light.iter().any(|light| !light.settled())
    }

    fn frame(&mut self) -> Result<Option<bool>> {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_frame).as_secs_f32();
        let dt = if elapsed > 0.1 { 1.0 / 60.0 } else { elapsed.min(0.05) };
        self.last_frame = now;
        if let Some(close) = &self.closing {
            let t = (now.duration_since(close.start).as_secs_f32() / DIALOG_CLOSE.as_secs_f32()).min(1.0);
            let ease = 1.0 - (1.0 - t) * (1.0 - t);
            self.scale = crate::anim::lerp(close.scale, 0.98, ease);
            self.opacity = close.opacity * (1.0 - ease);
            self.commit_pose()?;
            return Ok((t >= 1.0).then_some(close.confirmed));
        }
        if self.opening {
            let t = (now.duration_since(self.shown_at).as_secs_f32() / DIALOG_OPEN.as_secs_f32()).min(1.0);
            self.opening = t < 1.0;
            self.opening_scale.step(dt);
            self.scale = if self.opening { self.opening_scale.value } else { 1.0 };
            self.opacity = t * t * (3.0 - 2.0 * t);
            self.commit_pose()?;
        }
        for (i, light) in self.button_light.iter_mut().enumerate() {
            let target = match (self.hover == Some(i), self.pressed == Some(i)) {
                (true, true) => -1.0,
                (true, false) => 1.0,
                _ => 0.0,
            };
            light.set(target);
            let before = light.value;
            light.step(dt);
            self.dirty |= before != light.value;
        }
        if self.dirty {
            self.render()?;
            self.dirty = false;
        }
        Ok(None)
    }

    /// Жёлтый треугольник «осторожно» как в macOS: левый верхний угол описывающего квадрата (x, y), ширина 36 (в 1,4 раза больше прежних 26).
    fn draw_warning(&self, x: f32, y: f32) {
        let d = &self.g.d2d;
        let k = 1.4f32;
        let (w, h, r) = (26.0f32 * k, 23.0f32 * k, 3.6f32 * k);
        let verts = [(x + w / 2.0, y), (x + w, y + h), (x, y + h)];
        let mut pts: Vec<Vector2> = Vec::new();
        for i in 0..3 {
            let (px, py) = verts[(i + 2) % 3];
            let (cx, cy) = verts[i];
            let (nx, ny) = verts[(i + 1) % 3];
            let towards = |ax: f32, ay: f32| {
                let (dx, dy) = (ax - cx, ay - cy);
                let len = (dx * dx + dy * dy).sqrt();
                (cx + dx / len * r * 1.6, cy + dy / len * r * 1.6)
            };
            let (sx, sy) = towards(px, py);
            let (ex, ey) = towards(nx, ny);
            // скругление угла: квадратичная кривая через вершину, 8 отрезков
            for k in 0..=8 {
                let t = k as f32 / 8.0;
                let u = 1.0 - t;
                pts.push(Vector2 {
                    x: u * u * sx + 2.0 * u * t * cx + t * t * ex,
                    y: u * u * sy + 2.0 * u * t * cy + t * t * ey,
                });
            }
        }
        unsafe {
            let Ok(geo) = self.g.d2d_factory.CreatePathGeometry() else { return };
            let Ok(sink) = geo.Open() else { return };
            sink.BeginFigure(pts[0], D2D1_FIGURE_BEGIN_FILLED);
            sink.AddLines(&pts[1..]);
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            if sink.Close().is_err() {
                return;
            }
            d.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            let stops = [
                D2D1_GRADIENT_STOP { position: 0.0, color: color(1.0, 0.82, 0.12, 1.0) },
                D2D1_GRADIENT_STOP { position: 1.0, color: color(1.0, 0.72, 0.0, 1.0) },
            ];
            let fill = d.CreateGradientStopCollection(
                &stops, D2D1_COLOR_SPACE_SRGB, D2D1_COLOR_SPACE_SRGB, D2D1_BUFFER_PRECISION_8BPC_UNORM,
                D2D1_EXTEND_MODE_CLAMP, D2D1_COLOR_INTERPOLATION_MODE_STRAIGHT,
            ).ok().and_then(|coll| {
                let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                    startPoint: Vector2 { x: 0.0, y },
                    endPoint: Vector2 { x: 0.0, y: y + h },
                };
                d.CreateLinearGradientBrush(&props, None, &coll).ok()
            });
            match &fill {
                Some(b) => d.FillGeometry(&geo, b, None),
                None => d.FillGeometry(&geo, self.brush(color(1.0, 0.80, 0.0, 1.0)), None),
            }
            // тонкая тёмная обводка
            d.DrawGeometry(&geo, self.brush(color(0.55, 0.38, 0.0, 0.85)), 1.1, None);
            // знак «!»: палочка и точка
            let ink = color(0.13, 0.10, 0.02, 1.0);
            let cx = x + w / 2.0;
            let bar = rect(cx - 2.2, y + 11.0, cx + 2.2, y + 21.6);
            d.FillRoundedRectangle(&rounded(bar, 2.0), self.brush(ink));
            d.FillEllipse(&D2D1_ELLIPSE { point: Vector2 { x: cx, y: y + 25.6 }, radiusX: 2.5, radiusY: 2.5 }, self.brush(ink));
        }
    }

    fn draw_icon(&self, x: f32, y: f32) {
        let d = &self.g.d2d;
        let bounds = rect(x, y, x + DIALOG_ICON, y + DIALOG_ICON);
        unsafe {
            if let Some(icon) = &self.icon {
                d.DrawBitmap(icon, Some(&bounds), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
                if self.request.warning {
                    self.draw_warning(x + DIALOG_ICON - 30.8, y + DIALOG_ICON - 30.8);
                }
                return;
            }
            d.FillRoundedRectangle(&rounded(bounds, 14.0), self.brush(color(0.11, 0.42, 0.80, 1.0)));
            let point = |dx, dy| Vector2 { x: x + dx, y: y + dy };
            let ink = self.brush(color(0.94, 0.97, 1.0, 1.0));
            d.DrawLine(point(16.0, 45.0), point(30.0, 15.0), ink, 3.5, None);
            d.DrawLine(point(30.0, 15.0), point(44.0, 45.0), ink, 3.5, None);
            d.DrawLine(point(22.0, 34.0), point(38.0, 34.0), ink, 3.0, None);
            if self.request.warning {
                self.draw_warning(x + DIALOG_ICON - 30.8, y + DIALOG_ICON - 30.8);
            }
        }
    }

    fn render(&self) -> Result<()> {
        let s = self.s;
        let card = self.layout.card();
        self.g.clear();
        self.glass.draw(&self.g, &DockParams {
            view_size: [self.g.w as f32, self.g.h as f32],
            panel_center: [(card.left + card.right) * s / 2.0, (card.top + card.bottom) * s / 2.0],
            panel_half: [(card.right - card.left) * s / 2.0, (card.bottom - card.top) * s / 2.0],
            radius: RADIUS * s,
            liquid: 1.0,
            dpi: s,
            mouse: [-1.0, -1.0],
            opacity: 1.0,
            ..Default::default()
        });
        let d = &self.g.d2d;
        unsafe {
            d.BeginDraw();
            d.SetTransform(&Matrix3x2 { m11: s, m12: 0.0, m21: 0.0, m22: s, m31: 0.0, m32: 0.0 });
            self.glass.draw_plain(&self.g, &self.brush, card, RADIUS, s);
            self.draw_icon((card.left + card.right - DIALOG_ICON) / 2.0, card.top + DIALOG_INSET);
            let x = card.left + DIALOG_INSET;
            d.DrawTextLayout(
                Vector2 { x, y: self.layout.title_y }, &self.layout.title,
                self.brush(color(1.0, 1.0, 1.0, 1.0)), D2D1_DRAW_TEXT_OPTIONS_CLIP,
            );
            d.DrawTextLayout(
                Vector2 { x, y: self.layout.body_y }, &self.layout.body,
                self.brush(color(1.0, 1.0, 1.0, 0.75)), D2D1_DRAW_TEXT_OPTIONS_CLIP,
            );
            for i in 0..self.button_count() {
                let (r, label) = self.button(i);
                let shape = rounded(r, BUTTON_R);
                let light = self.button_light[i].value.clamp(-1.0, 1.0);
                let focus = if self.keyboard_focus && self.focus == i { 0.12 } else { 0.0 };
                if self.request.confirm && i == 0 {
                    d.FillRoundedRectangle(&shape, self.brush(color(1.0, 1.0, 1.0, 0.15 + 0.08 * light + focus)));
                } else {
                    if self.request.warning {
                        // опасное действие: красная кнопка
                        d.FillRoundedRectangle(&shape, self.brush(color(0.90 + 0.05 * light, 0.20 + 0.07 * light + focus, 0.19 + 0.06 * light + focus, 1.0)));
                    } else {
                        d.FillRoundedRectangle(&shape, self.brush(color(0.05, 0.37 + 0.08 * light + focus, 0.88 + 0.09 * light, 1.0)));
                    }
                }
                let label: Vec<u16> = label.encode_utf16().collect();
                d.DrawText(&label, &self.button_format, &r, self.brush(color(1.0, 1.0, 1.0, 1.0)),
                    D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
            }
            d.EndDraw(None, None)?;
            self.g.swap.Present(0, DXGI_PRESENT(0)).ok()
        }
    }
}

fn open_pending_dialog() {
    if DIALOG.with(|d| d.borrow().is_some()) {
        return;
    }
    let request = DIALOG_REQUEST.lock().ok().and_then(|mut r| r.take());
    let Some(request) = request else {
        return;
    };
    match create_dialog(request) {
        Ok(mut st) => {
            let hwnd = st.hwnd;
            st.shown_at = Instant::now();
            st.last_frame = st.shown_at;
            DIALOG.with(|d| *d.borrow_mut() = Some(st));
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = SetForegroundWindow(hwnd);
            }
        }
        Err(e) => crate::log(&format!("Обновления: не удалось открыть диалог: {e}")),
    }
}

fn create_dialog(request: DialogRequest) -> Result<UpdateDialog> {
    let layout = DialogLayout::new(&request)?;
    let width = DIALOG_W + 2.0 * DIALOG_PAD;
    let height = layout.height();
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None)?.into();
        register_window_class(hinst, DIALOG_CLASS, Some(dialog_wndproc))?;
        let hmon = MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTOPRIMARY);
        let (mon, mut s) = crate::ccenter::monitor_info(hmon);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let work = if GetMonitorInfoW(hmon, &mut mi).as_bool()
            && mi.rcWork.right > mi.rcWork.left
            && mi.rcWork.bottom > mi.rcWork.top
        {
            mi.rcWork
        } else {
            mon
        };
        let (work_w, work_h) = (work.right - work.left, work.bottom - work.top);
        s = s.min(work_w as f32 / width).min(work_h as f32 / height);
        let (w, h) = ((width * s).round() as i32, (height * s).round() as i32);
        let x = work.left + (work_w - w) / 2;
        let y = work.top + ((work_h - h) / 2 - (28.0 * s).round() as i32).max(0);
        let ex = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP;
        let hwnd = CreateWindowExW(
            ex, DIALOG_CLASS, w!("Обновление AquaShell"), WS_POPUP,
            x, y, w, h, None, None, Some(hinst), None,
        )?;
        let pref = DWMWCP_DONOTROUND;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &pref as *const _ as *const _, std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32);
        let state = UpdateDialog::new(hwnd, w, h, s, request, layout).and_then(|st| {
            st.commit_pose()?;
            // Готовый кадр ждёт показа окна при нулевой прозрачности визуала.
            st.render()?;
            Ok(st)
        });
        if state.is_err() {
            let _ = DestroyWindow(hwnd);
        }
        state
    }
}

fn reload_dialog_glass() {
    DIALOG.with(|d| {
        if let Some(st) = d.borrow_mut().as_mut() {
            st.dirty |= st.glass.reload(&st.g, st.hwnd, glass_style("dialog"));
        }
    });
}

fn dialog_wants_frames() -> bool {
    if let Some(wants_frames) = DIALOG.with(|d| d.borrow().as_ref().map(UpdateDialog::wants_frames)) {
        return wants_frames;
    }
    DIALOG_REQUEST.lock().map(|r| r.is_some()).unwrap_or(false)
}

fn frame_dialog() {
    let result = DIALOG.with(|d| {
        let mut d = d.borrow_mut();
        let st = d.as_mut().filter(|st| st.wants_frames())?;
        Some((st.hwnd, st.frame(), st.closing.as_ref().is_some_and(|close| close.confirmed)))
    });
    match result {
        Some((hwnd, Ok(Some(confirmed)), _)) => finish_dialog(hwnd, confirmed),
        Some((hwnd, Err(e), confirmed)) => {
            crate::log(&format!("Обновления: отрисовка диалога: {e}"));
            finish_dialog(hwnd, confirmed);
        }
        _ => {}
    }
}

fn begin_dialog_close(hwnd: HWND, confirmed: bool) {
    with_dialog(hwnd, |st| {
        if st.closing.is_none() {
            st.closing = Some(DialogClosing { start: Instant::now(), scale: st.scale, opacity: st.opacity, confirmed });
        }
    });
    unsafe {
        if GetCapture() == hwnd {
            let _ = ReleaseCapture();
        }
    }
}

fn finish_dialog(hwnd: HWND, confirmed: bool) {
    let st = DIALOG.with(|d| d.borrow_mut().take_if(|st| st.hwnd == hwnd));
    if let Some(st) = st {
        let reply = st.request.reply.clone();
        drop(st);
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        let _ = reply.send(confirmed);
    }
}

fn with_dialog<T>(hwnd: HWND, f: impl FnOnce(&mut UpdateDialog) -> T) -> Option<T> {
    DIALOG.with(|d| {
        let mut d = d.try_borrow_mut().ok()?;
        d.as_mut().filter(|st| st.hwnd == hwnd).map(f)
    })
}

unsafe extern "system" fn dialog_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_NCHITTEST => {
            let (x, y) = client_point(hwnd, lp);
            let mut p = POINT { x, y };
            let _ = ScreenToClient(hwnd, &mut p);
            let inside = with_dialog(hwnd, |st| {
                let (x, y) = st.logical_point(p.x, p.y);
                in_rounded_rect(st.layout.card(), RADIUS, x, y)
            });
            if inside == Some(false) {
                return LRESULT(HTTRANSPARENT as isize);
            }
            return LRESULT(HTCLIENT as isize);
        }
        WM_MOUSEMOVE | WM_MOUSELEAVE => {
            with_dialog(hwnd, |st| {
                if st.closing.is_some() {
                    return;
                }
                let (x, y) = client_point(hwnd, lp);
                let hit = if msg == WM_MOUSEMOVE { st.hit(x, y) } else { None };
                st.dirty |= st.hover != hit;
                st.hover = hit;
                if msg == WM_MOUSELEAVE {
                    st.tracking = false;
                } else if !st.tracking {
                    let mut track = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0,
                    };
                    st.tracking = TrackMouseEvent(&mut track).is_ok();
                }
            });
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            let (x, y) = client_point(hwnd, lp);
            let pressed = with_dialog(hwnd, |st| {
                if st.closing.is_some() {
                    return None;
                }
                let i = st.hit(x, y)?;
                st.focus = i;
                st.keyboard_focus = false;
                st.pressed = Some(i);
                st.hover = Some(i);
                st.dirty = true;
                Some(i)
            }).flatten();
            if pressed.is_some() {
                SetCapture(hwnd);
            }
        }
        WM_LBUTTONUP => {
            let (x, y) = client_point(hwnd, lp);
            let button = with_dialog(hwnd, |st| {
                let hit = st.hit(x, y);
                st.dirty |= st.pressed.is_some() || st.hover != hit;
                st.hover = hit;
                st.pressed.take().filter(|&i| hit == Some(i))
            })
            .flatten();
            if let Some(i) = button {
                begin_dialog_close(hwnd, i == 1);
            } else if GetCapture() == hwnd {
                let _ = ReleaseCapture();
            }
        }
        WM_CAPTURECHANGED | WM_CANCELMODE => {
            with_dialog(hwnd, |st| st.dirty |= st.pressed.take().is_some());
            if msg == WM_CANCELMODE && GetCapture() == hwnd {
                let _ = ReleaseCapture();
            }
        }
        WM_KEYDOWN => match VIRTUAL_KEY(wp.0 as u16) {
            VK_ESCAPE => begin_dialog_close(hwnd, false),
            VK_RETURN | VK_SPACE => {
                if lp.0 & (1 << 30) == 0 {
                    let confirmed = with_dialog(hwnd, |st| {
                        if wp.0 as u16 == VK_RETURN.0 { st.request.confirm } else { st.focus == 1 }
                    });
                    if let Some(confirmed) = confirmed {
                        begin_dialog_close(hwnd, confirmed);
                    }
                }
            }
            VK_TAB | VK_LEFT | VK_RIGHT => {
                with_dialog(hwnd, |st| {
                    st.focus = (st.focus + 1) % st.button_count();
                    st.keyboard_focus = true;
                    st.dirty = true;
                });
            }
            _ => return DefWindowProcW(hwnd, msg, wp, lp),
        },
        WM_CLOSE => begin_dialog_close(hwnd, false),
        WM_NCDESTROY => {
            DIALOG.with(|d| {
                if let Ok(mut d) = d.try_borrow_mut() {
                    d.take_if(|st| st.hwnd == hwnd);
                }
            });
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let _ = BeginPaint(hwnd, &mut ps);
            let _ = EndPaint(hwnd, &ps);
            with_dialog(hwnd, |st| st.dirty = true);
        }
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    LRESULT(0)
}

#[cfg(test)]
mod banner_window_smoke {
    use super::*;
    // Run explicitly on an interactive Windows desktop. No WinRT listener/registry
    // writes, source apps, screen/wallpaper capture, or global input injection.
    #[test]
    #[ignore = "requires an interactive Windows desktop with D3D/DirectComposition"]
    fn dismiss_synthetic_banners_through_the_real_wndproc() {
        let _com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let mut st = create_styled_window(GlassStyle::Plain).expect("popup window");
        let (hwnd, scale) = (st.hwnd, st.s);
        for id in 1..=4 {
            st.banners.push(Banner {
                id, app: "Тест".into(), title: "Тестовое уведомление".into(),
                body: "Проверка закрытия баннера".into(), aumid: String::new(),
                icon: None, remaining: HOLD_S, leaving: false, slide: slide_spring(1.0),
                y: Spring::apple(slot_y((id - 1) as usize), 0.42, 0.86),
                hov: Spring::unit(0.0, 0.25, 0.9),
            });
        }
        st.next_id = 4;
        assert!(st.render());
        STATE.with(|c| *c.borrow_mut() = Some(st));
        struct Cleanup;
        impl Drop for Cleanup { fn drop(&mut self) { kill_window(); } }
        let _cleanup = Cleanup;
        let send = |msg: u32, x: f32, y: f32| unsafe {
            let lp = ((x * scale).round() as i16 as u16 as u32)
                | (((y * scale).round() as i16 as u16 as u32) << 16);
            SendMessageW(hwnd, msg, Some(WPARAM(0)), Some(LPARAM(lp as isize)))
        };
        let snapshot = || with_banner(hwnd, |st| st.banners.iter()
            .map(|b| (b.leaving,b.slide.target)).collect::<Vec<_>>()).unwrap();
        let screen = |x:f32,y:f32| { let mut p=POINT{x:(x*scale).round() as i32,y:(y*scale).round() as i32};
            assert!(unsafe{ClientToScreen(hwnd,&mut p)}.as_bool()); p };
        let check = |x:f32,y:f32,inside:bool| unsafe{
            let p = screen(x,y);
            let pack = p.x as u16 as usize | ((p.y as u16 as usize)<<16);
            let hit=SendMessageW(hwnd,WM_NCHITTEST,None,Some(LPARAM(pack as isize))).0;
            assert_eq!(hit,if inside { HTCLIENT as isize }else{ HTTRANSPARENT as isize });
            let r=CreateRectRgn(0,0,0,0); assert!(!r.is_invalid()); assert_ne!(GetWindowRgn(hwnd,r),RGN_ERROR);
            let in_region=PtInRegion(r,(x*scale).round() as i32,(y*scale).round() as i32).as_bool();
            let _=DeleteObject(r.into()); assert_eq!(in_region,inside);
            if !inside { assert_ne!(WindowFromPoint(p),hwnd,"system routing must skip empty space"); }
        };
        check(M+80.,slot_y(0)+BH/2.,true);
        check(M+BW-gesture::CLOSE_FROM_RIGHT,slot_y(0)+gesture::CLOSE_FROM_TOP,true);
        check(M+40.,slot_y(0)+BH+GAP/2.,false); check(1.,slot_y(0)+BH/2.,false);
        check(M+1.,slot_y(0)+1.,false);
        send(WM_LBUTTONDOWN,1.,slot_y(0)+BH/2.);
        assert_ne!(unsafe{GetCapture()},hwnd);
        // An entire now-empty slot and the old position of an entering card are transparent.
        with_banner(hwnd,|s|{s.banners[3].slide.snap(0.);s.banners[2].slide.snap(0.55);assert!(s.render())});
        check(M+80.,slot_y(3)+BH/2.,false); check(M+20.,slot_y(2)+BH/2.,false);check(M+250.,slot_y(2)+BH/2.,true);
        with_banner(hwnd,|s|{s.banners[3].slide.snap(1.);s.banners[2].slide.snap(1.);assert!(s.render())});
        let top = slot_y(0);
        send(WM_LBUTTONDOWN, M + BW - gesture::CLOSE_FROM_RIGHT, top + gesture::CLOSE_FROM_TOP);
        send(WM_LBUTTONUP, M + BW - gesture::CLOSE_FROM_RIGHT, top + gesture::CLOSE_FROM_TOP);
        assert_eq!(snapshot(), [(true,0.),(false,1.),(false,1.),(false,1.)]);
        let body = slot_y(1) + BH / 2.;
        send(WM_LBUTTONDOWN,M+80.,body); send(WM_MOUSEMOVE,M+160.,body);
        assert!(snapshot()[1].1 < 0.9);
        send(WM_LBUTTONUP,M+160.,body);
        assert_eq!(snapshot(), [(true,0.),(true,0.),(false,1.),(false,1.)]);
        let body = slot_y(2) + BH / 2.;
        send(WM_LBUTTONDOWN,M+80.,body); send(WM_MOUSEMOVE,M+98.,body); send(WM_LBUTTONUP,M+98.,body);
        assert_eq!(snapshot()[2],(false,1.));
        let body = slot_y(3) + BH / 2.;
        send(WM_LBUTTONDOWN,M+80.,body); send(WM_MOUSEMOVE,M+98.,body); send(WM_CANCELMODE,0.,0.);
        send(WM_LBUTTONUP,M+180.,body);
        assert_eq!(snapshot(), [(true,0.),(true,0.),(false,1.),(false,1.)]);
    }
}
