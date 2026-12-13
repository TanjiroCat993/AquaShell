//! Окна приложений для дока: список как в Alt+Tab, на каком мониторе окно, активация из фона,
//! слежение за окнами через SetWinEventHook (склеенное уведомление окну дока).

use std::cell::{Cell, OnceCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::time::{Duration, Instant};

use windows::core::{w, BOOL, GUID, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DWM_CLOAKED_SHELL};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Input::KeyboardAndMouse::{IsWindowEnabled, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VK_MENU};
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
use windows::Win32::UI::Shell::{IVirtualDesktopManager, ShellExecuteW, VirtualDesktopManager};
use windows::Win32::UI::WindowsAndMessaging::*;

/// Сообщение, которое Watcher шлёт окну `notify`, когда что-то поменялось в окнах (склеено).
pub const WM_APP_WINDOWS: u32 = 0x8000 + 20;
pub const WM_APP_DESKTOP_SWITCH: u32 = 0x8000 + 22;

#[derive(Clone, Debug, PartialEq)]
pub struct AppWindow {
    pub hwnd: isize,
    pub title: String,
    /// Полный путь exe в нижнем регистре. Для UWP-окон (ApplicationFrameHost) путь настоящего приложения, если удалось.
    pub exe: String,
    /// AppUserModelID окна, если есть (UWP и программы, которые его задают).
    pub aumid: Option<String>,
    /// HMONITOR (как isize) монитора, на котором большая часть окна (для свёрнутых: где оно будет восстановлено).
    pub monitor: isize,
    pub minimized: bool,
}

static NOTIFY: AtomicIsize = AtomicIsize::new(0);

thread_local! {
    static RESTORING: Cell<Option<(isize, u32, Instant)>> = const { Cell::new(None) };
    static RAISED: Cell<Option<(isize, u32)>> = const { Cell::new(None) };
    // Док, строка меню и чёлка используют один экземпляр в основном STA.
    static DESKTOP_MANAGER: OnceCell<Option<IVirtualDesktopManager>> = const { OnceCell::new() };
    /// кэш между вызовами list(): путь exe по PID и AUMID по окну (не меняются за жизнь окна)
    static EXE_CACHE: std::cell::RefCell<HashMap<u32, String>> = std::cell::RefCell::new(HashMap::new());
    static AUMID_CACHE: std::cell::RefCell<HashMap<isize, Option<String>>> = std::cell::RefCell::new(HashMap::new());
}
static PENDING: AtomicBool = AtomicBool::new(false);

/// PKEY_AppUserModel_ID
const PKEY_AUMID: PROPERTYKEY = PROPERTYKEY { fmtid: GUID::from_u128(0x9F4C2855_9F79_4B39_A8D0_E1D42DE1D5F3), pid: 5 };

/// Процессы MyDockFinder (работает рядом) и классы оболочки: в док не попадают.
const SKIP_EXE: [&str; 5] = ["dock_64.exe", "mydock.exe", "dock.exe", "dockmod64.exe", "dockmod.exe"];
const SKIP_CLASS: [&str; 5] = ["Progman", "WorkerW", "Shell_TrayWnd", "Shell_SecondaryTrayWnd", "Windows.UI.Core.CoreWindow"];

fn class_name(h: HWND) -> String {
    let mut buf = [0u16; 128];
    let n = unsafe { GetClassNameW(h, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn window_text(h: HWND) -> String {
    let mut buf = [0u16; 512];
    let n = unsafe { GetWindowTextW(h, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn pid_of(h: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(h, Some(&mut pid));
    }
    pid
}

/// Путь exe процесса (пусто, если не открыть).
pub(crate) fn exe_of_pid(pid: u32) -> String {
    exe_path(pid)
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
            String::from_utf16_lossy(&buf[..len as usize]).to_lowercase()
        } else {
            String::new()
        }
    }
}

fn cloak_flags(h: HWND) -> u32 {
    let mut v = 0u32;
    unsafe {
        let _ = DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut v as *mut u32 as *mut c_void, 4);
    }
    v
}

pub fn is_on_current_desktop(h: HWND) -> bool {
    DESKTOP_MANAGER.with(|cell| {
        cell.get_or_init(|| unsafe { CoCreateInstance(&VirtualDesktopManager, None, CLSCTX_INPROC_SERVER).ok() })
            .as_ref()
            .and_then(|manager| unsafe { manager.IsWindowOnCurrentVirtualDesktop(h).ok() })
            .map_or(true, |current| current.as_bool())
    })
}

fn aumid_of(h: HWND) -> Option<String> {
    unsafe {
        let store: IPropertyStore = SHGetPropertyStoreForWindow(h).ok()?;
        let pv = store.GetValue(&PKEY_AUMID).ok()?;
        let p = PropVariantToStringAlloc(&pv).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const c_void));
        s.filter(|s| !s.is_empty())
    }
}

struct ChildFind {
    frame_pid: u32,
    found: u32,
}

unsafe extern "system" fn find_core(h: HWND, l: LPARAM) -> BOOL {
    let ctx = &mut *(l.0 as *mut ChildFind);
    if class_name(h) == "Windows.UI.Core.CoreWindow" {
        let p = pid_of(h);
        if p != ctx.frame_pid {
            ctx.found = p;
            return BOOL(0);
        }
    }
    BOOL(1)
}

/// Окно подходит для дока по правилам Alt+Tab.
fn eligible(h: HWND, own_pid: u32) -> bool {
    unsafe {
        if pid_of(h) == own_pid || !IsWindowVisible(h).as_bool() {
            return false;
        }
        let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
        let app = ex & WS_EX_APPWINDOW.0 != 0;
        if ex & WS_EX_TOOLWINDOW.0 != 0 && !app {
            return false;
        }
        let owner = GetWindow(h, GW_OWNER).unwrap_or_default();
        if !owner.0.is_null() && !app {
            return false;
        }
        if ex & WS_EX_NOACTIVATE.0 != 0 && !app {
            return false;
        }
        !SKIP_CLASS.contains(&class_name(h).as_str())
    }
}

struct EnumCtx {
    own: u32,
    accept: fn(HWND) -> bool,
    out: Vec<(HWND, String)>,
}

unsafe extern "system" fn enum_top(h: HWND, l: LPARAM) -> BOOL {
    let ctx = &mut *(l.0 as *mut EnumCtx);
    if eligible(h, ctx.own) {
        // GetWindowTextW берёт кэш заголовка чужого окна. Свои HWND отсеяны до вызова.
        let title = window_text(h);
        if !title.is_empty() && (ctx.accept)(h) {
            ctx.out.push((h, title));
        }
    }
    BOOL(1)
}

fn monitor_of(h: HWND, minimized: bool) -> isize {
    unsafe {
        if minimized {
            let mut wp = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
            if GetWindowPlacement(h, &mut wp).is_ok() {
                return MonitorFromRect(&wp.rcNormalPosition, MONITOR_DEFAULTTONEAREST).0 as isize;
            }
        }
        MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST).0 as isize
    }
}

// ---------------- игры и полноэкранные окна ----------------

/// Классы окон игровых движков и известных игр.
const GAME_CLASS: [&str; 15] = [
    "UnityWndClass", "UnrealWindow", "SDL_app", "GLFW30", "Valve001", "WINDOWSCLIENT", "Roblox", "LWJGL",
    "YYGameMakerYY", "Mf2MainClassTh", "Mf2MainClass", "Engine", "GLUT", "Direct3DWindowClass", "D3D Window",
];
/// Имена exe известных игр (нижний регистр).
const GAME_EXE: [&str; 9] = [
    "genshinimpact.exe", "yuanshen.exe", "starrail.exe", "zenlesszonezero.exe", "bh3.exe", "wuwa.exe",
    "client-win64-shipping.exe", "fivem.exe", "cs2.exe",
];
/// Куски пути, по которым exe считается игрой (магазины игр и папки игр).
const GAME_PATH: [&str; 6] = [
    "\\steamapps\\common\\", "\\epic games\\", "\\genshin impact game\\", "\\games\\", "\\riot games\\", "\\battle.net\\",
];

static GAME_PIDS: std::sync::Mutex<Vec<(u32, bool)>> = std::sync::Mutex::new(Vec::new());

fn exe_is_game(pid: u32) -> bool {
    if let Ok(cache) = GAME_PIDS.lock() {
        if let Some(&(_, game)) = cache.iter().find(|(p, _)| *p == pid) {
            return game;
        }
    }
    let exe = exe_path(pid);
    let name = exe.rsplit('\\').next().unwrap_or("");
    let game = !exe.is_empty() && (GAME_EXE.contains(&name) || GAME_PATH.iter().any(|p| exe.contains(p)));
    if !exe.is_empty() {
        if let Ok(mut cache) = GAME_PIDS.lock() {
            if cache.len() > 256 {
                cache.clear();
            }
            cache.push((pid, game));
        }
    }
    game
}

/// Окно игры: по классу движка или по exe. Такие окна мы не двигаем, не накрываем своими и не вешаем на них накладки.
pub(crate) fn is_game_window(h: HWND) -> bool {
    if h.0.is_null() {
        return false;
    }
    GAME_CLASS.contains(&class_name(h).as_str()) || exe_is_game(pid_of(h))
}

/// Windows считает, что на экране полноэкранное приложение, игра в D3D или презентация.
pub(crate) fn user_busy_fullscreen() -> bool {
    use windows::Win32::UI::Shell::{SHQueryUserNotificationState, QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN};
    unsafe {
        SHQueryUserNotificationState()
            .is_ok_and(|s| s == QUNS_BUSY || s == QUNS_RUNNING_D3D_FULL_SCREEN || s == QUNS_PRESENTATION_MODE)
    }
}

fn frame_rect(h: HWND) -> Option<RECT> {
    let mut r = RECT::default();
    unsafe {
        if DwmGetWindowAttribute(h, DWMWA_EXTENDED_FRAME_BOUNDS, (&mut r as *mut RECT).cast(), std::mem::size_of::<RECT>() as u32).is_err()
            && GetWindowRect(h, &mut r).is_err()
        {
            return None;
        }
    }
    (r.right > r.left && r.bottom > r.top).then_some(r)
}

fn monitor_rect_of(h: HWND) -> Option<RECT> {
    let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    unsafe { GetMonitorInfoW(MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST), &mut mi).as_bool().then_some(mi.rcMonitor) }
}

/// Окно закрывает весь свой монитор (полный экран, в том числе у игры с остатками рамки).
/// «процесс.exe (класс окна)» для журнала.
pub(crate) fn describe(h: HWND) -> String {
    if h.0.is_null() {
        return "нет окна".into();
    }
    let exe = exe_path(pid_of(h));
    let name = exe.rsplit('\\').next().filter(|s| !s.is_empty()).unwrap_or("?").to_owned();
    format!("{name} ({})", class_name(h))
}

/// Есть ли на экране развёрнутая игра на весь монитор (видимая, не свёрнутая).
/// Пока она есть, AquaShell не рисует поверх анимаций: окно поверх игры выбивает её из полного экрана,
/// и игра (например Genshin на Unity) сама сворачивается.
pub(crate) fn fullscreen_game_visible() -> bool {
    unsafe extern "system" fn cb(h: HWND, lp: LPARAM) -> BOOL {
        let found = &mut *(lp.0 as *mut bool);
        if IsWindowVisible(h).as_bool() && !IsIconic(h).as_bool() && is_game_window(h) && covers_whole_monitor(h) {
            *found = true;
            return BOOL(0);
        }
        BOOL(1)
    }
    let mut found = false;
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut found as *mut bool as isize));
    }
    found
}

pub(crate) fn covers_whole_monitor(h: HWND) -> bool {
    let (Some(f), Some(m)) = (frame_rect(h), monitor_rect_of(h)) else { return false };
    f.left <= m.left && f.top <= m.top && f.right >= m.right && f.bottom >= m.bottom
}

/// Активное окно не наше, не свёрнуто и закрывает весь монитор mon (кадр без рамки или игра).
/// Нужно, чтобы не поднимать свои окна и не двигать чужие, пока игра входит в полный экран или держит его.
pub(crate) fn foreground_fullscreen_on(mon: RECT) -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() || IsIconic(fg).as_bool() || pid_of(fg) == GetCurrentProcessId() {
            return false;
        }
        let cls = class_name(fg);
        if SKIP_CLASS.contains(&cls.as_str()) || cls == "ForegroundStaging" || cloak_flags(fg) != 0 {
            return false;
        }
        let Some(f) = frame_rect(fg) else { return false };
        if !(f.left <= mon.left && f.top <= mon.top && f.right >= mon.right && f.bottom >= mon.bottom) {
            return false;
        }
        let style = GetWindowLongW(fg, GWL_STYLE) as u32;
        is_game_window(fg) || style & WS_CAPTION.0 != WS_CAPTION.0
    }
}

/// Нужно ли поднимать наше TOPMOST-окно h выше соседей. Не нужно, если над ним нет чужих окон (своих: только при over_own).
/// И не нужно, если над ним полноэкранная игра или окно на весь монитор: такое окно не накрываем,
/// иначе эксклюзивный полный экран теряется и игру сворачивает.
pub(crate) fn should_raise_over_others(h: HWND, over_own: bool) -> bool {
    unsafe {
        if GetWindowLongW(h, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 == 0 {
            return true;
        }
        let own = GetCurrentProcessId();
        let mut need = false;
        let mut cur = GetWindow(h, GW_HWNDPREV).ok();
        for _ in 0..200 {
            let Some(w) = cur.filter(|w| !w.0.is_null()) else { break };
            cur = GetWindow(w, GW_HWNDPREV).ok();
            if !IsWindowVisible(w).as_bool() || IsIconic(w).as_bool() {
                continue;
            }
            if pid_of(w) == own {
                // свои окна другого класса (строка меню над чёлкой) считаем, одноклассные (чёлки на двух экранах) нет: иначе они бы перебивали друг друга
                if over_own && class_name(w) != class_name(h) {
                    need = true;
                }
                continue;
            }
            let ex = GetWindowLongW(w, GWL_EXSTYLE) as u32;
            // прозрачные оверлеи и окна-инструменты (подсказки и подобное) полным экраном не считаем
            if ex & (WS_EX_TRANSPARENT.0 | WS_EX_TOOLWINDOW.0) != 0 && !is_game_window(w) {
                need = true;
                continue;
            }
            if is_game_window(w) || (covers_whole_monitor(w) && GetWindowLongW(w, GWL_STYLE) as u32 & WS_CAPTION.0 != WS_CAPTION.0) {
                return false;
            }
            need = true;
        }
        need
    }
}

/// Окна как в Alt+Tab, в Z-порядке сверху вниз. Наши окна (этот процесс) не входят.
pub fn list() -> Vec<AppWindow> {
    collect_windows(|h| cloak_flags(h) == 0)
}

pub fn list_current_desktop() -> Vec<AppWindow> {
    PENDING.store(false, Ordering::Release);
    collect_windows(|h| cloak_flags(h) == 0 && is_on_current_desktop(h))
}

pub fn list_other_desktops() -> Vec<AppWindow> {
    // Окна на других столах могут быть скрыты оболочкой через DWM.
    collect_windows(|h| cloak_flags(h) & !DWM_CLOAKED_SHELL == 0 && !is_on_current_desktop(h))
}

#[derive(PartialEq)]
pub(crate) enum DockCoverage {
    Uncovered,
    Window,
    Fullscreen,
}

struct DockWindowSearch {
    own_pid: u32,
    monitor: HMONITOR,
    screen: RECT,
    dock: RECT,
    coverage: DockCoverage,
}

unsafe extern "system" fn find_dock_window(h: HWND, arg: LPARAM) -> BOOL {
    let search = &mut *(arg.0 as *mut DockWindowSearch);
    if IsIconic(h).as_bool() || MonitorFromWindow(h, MONITOR_DEFAULTTONULL) != search.monitor
        || !eligible(h, search.own_pid) || cloak_flags(h) != 0
    {
        return BOOL(1);
    }

    let mut bounds = RECT::default();
    if DwmGetWindowAttribute(h, DWMWA_EXTENDED_FRAME_BOUNDS, (&mut bounds as *mut RECT).cast(), std::mem::size_of::<RECT>() as u32).is_err()
        && GetWindowRect(h, &mut bounds).is_err()
    {
        return BOOL(1);
    }
    let dock = search.dock;
    if bounds.right <= dock.left || bounds.left >= dock.right
        || bounds.bottom <= dock.top || bounds.top >= dock.bottom
        || bounds.right <= bounds.left || bounds.bottom <= bounds.top
    {
        return BOOL(1);
    }
    let mon = search.screen;
    let style = GetWindowLongW(h, GWL_STYLE) as u32;
    let zoomed = IsZoomed(h).as_bool();
    // Браузеры на Chromium в F11 и в полноэкранном видео оставляют флаг «развёрнуто» (WS_MAXIMIZE),
    // поэтому развёрнутость не мешает: обычное развёрнутое окно не закрывает весь монитор (док и строка меню отнимают место).
    let covers_monitor = bounds.left <= mon.left && bounds.top <= mon.top
        && bounds.right >= mon.right && bounds.bottom >= mon.bottom;
    // Игра на весь монитор считается полноэкранной и с остатками рамки (WS_CAPTION у окна на время запуска).
    let fullscreen = covers_monitor && (style & WS_CAPTION.0 != WS_CAPTION.0 || is_game_window(h));
    let topmost = GetWindowLongW(h, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0;
    // Плавающие окна поверх приложений, в том числе браузерные мини-плееры.
    if (topmost && !fullscreen && !zoomed) || !is_on_current_desktop(h) {
        return BOOL(1);
    }
    if fullscreen && h != GetForegroundWindow() {
        // Полноэкранное окно лежит позади активного (например, видео в F11 за редактором):
        // это не полный экран, док нужен. Решает активное окно: заходит на место дока или нет.
        let fg = GetForegroundWindow();
        let mut fb = RECT::default();
        let fg_here = !fg.0.is_null() && !IsIconic(fg).as_bool() && pid_of(fg) != search.own_pid
            && MonitorFromWindow(fg, MONITOR_DEFAULTTONULL) == search.monitor && eligible(fg, search.own_pid)
            && (DwmGetWindowAttribute(fg, DWMWA_EXTENDED_FRAME_BOUNDS, (&mut fb as *mut RECT).cast(), std::mem::size_of::<RECT>() as u32).is_ok()
                || GetWindowRect(fg, &mut fb).is_ok());
        if fg_here {
            let over = !(fb.right <= dock.left || fb.left >= dock.right || fb.bottom <= dock.top || fb.top >= dock.bottom);
            search.coverage = if over { DockCoverage::Window } else { DockCoverage::Uncovered };
            return BOOL(0);
        }
    }
    search.coverage = if fullscreen { DockCoverage::Fullscreen } else { DockCoverage::Window };
    BOOL(0)
}

/// Первое окно приложения в Z-порядке, которое заходит на место дока. Плавающие окна пропускаются.
pub(crate) fn dock_coverage(monitor: HMONITOR, screen: RECT, dock: RECT) -> DockCoverage {
    let mut search = DockWindowSearch { own_pid: unsafe { GetCurrentProcessId() }, monitor, screen, dock, coverage: DockCoverage::Uncovered };
    unsafe {
        let _ = EnumWindows(Some(find_dock_window), LPARAM((&mut search as *mut DockWindowSearch) as isize));
    }
    search.coverage
}

fn collect_windows(accept: fn(HWND) -> bool) -> Vec<AppWindow> {
    let own = unsafe { GetCurrentProcessId() };
    let mut ctx = EnumCtx { own, accept, out: Vec::new() };
    unsafe {
        let _ = EnumWindows(Some(enum_top), LPARAM(&mut ctx as *mut EnumCtx as isize));
    }
    let mut exes: HashMap<u32, String> = EXE_CACHE.with(|c| std::mem::take(&mut *c.borrow_mut()));
    let mut aumids: HashMap<isize, Option<String>> = AUMID_CACHE.with(|c| std::mem::take(&mut *c.borrow_mut()));
    let mut live_pids: Vec<u32> = Vec::new();
    let mut live_wins: Vec<isize> = Vec::new();
    let mut out = Vec::with_capacity(ctx.out.len());
    for (h, title) in ctx.out {
        let mut pid = pid_of(h);
        // UWP: рамка ApplicationFrameHost, настоящий процесс у дочернего CoreWindow
        if class_name(h) == "ApplicationFrameWindow" {
            let mut f = ChildFind { frame_pid: pid, found: 0 };
            unsafe {
                let _ = EnumChildWindows(Some(h), Some(find_core), LPARAM(&mut f as *mut ChildFind as isize));
            }
            if f.found != 0 {
                pid = f.found;
            }
        }
        let exe = exes.entry(pid).or_insert_with(|| exe_path(pid)).clone();
        live_pids.push(pid);
        live_wins.push(h.0 as isize);
        let name = exe.rsplit('\\').next().unwrap_or("");
        if SKIP_EXE.contains(&name) {
            continue;
        }
        let minimized = unsafe { IsIconic(h).as_bool() };
        let aumid = aumids.entry(h.0 as isize).or_insert_with(|| aumid_of(h)).clone();
        out.push(AppWindow { hwnd: h.0 as isize, title, exe, aumid, monitor: monitor_of(h, minimized), minimized });
    }
    // в кэше только живое (PID и окна переиспользуются системой)
    exes.retain(|p, _| live_pids.contains(p));
    aumids.retain(|w, _| live_wins.contains(w));
    EXE_CACHE.with(|c| *c.borrow_mut() = exes);
    AUMID_CACHE.with(|c| *c.borrow_mut() = aumids);
    out
}

struct AnyCtx {
    names: Vec<String>,
    pids: HashMap<u32, bool>,
    hit: bool,
}

unsafe extern "system" fn enum_any(h: HWND, l: LPARAM) -> BOOL {
    let ctx = &mut *(l.0 as *mut AnyCtx);
    let pid = pid_of(h);
    let names = &ctx.names;
    let hit = *ctx.pids.entry(pid).or_insert_with(|| {
        let e = exe_path(pid);
        let n = e.rsplit('\\').next().unwrap_or("");
        names.iter().any(|x| x == n)
    });
    if hit {
        ctx.hit = true;
        return BOOL(0);
    }
    BOOL(1)
}

/// Есть ли окно (любое, в том числе скрытое) у процесса с одним из этих имён exe (нижний регистр). Быстро, без tasklist.
pub fn process_running(names: &[&str]) -> bool {
    let mut ctx = AnyCtx { names: names.iter().map(|s| s.to_lowercase()).collect(), pids: HashMap::new(), hit: false };
    unsafe {
        let _ = EnumWindows(Some(enum_any), LPARAM(&mut ctx as *mut AnyCtx as isize));
    }
    ctx.hit
}

/// Текущее активное окно (корневое).
pub fn foreground() -> isize {
    unsafe {
        let h = GetForegroundWindow();
        if h.0.is_null() {
            return 0;
        }
        GetAncestor(h, GA_ROOTOWNER).0 as isize
    }
}

/// Развернуть окно, затем вывести его на передний план.
pub fn activate(hwnd: isize) {
    RESTORING.with(|p| p.set(None));
    let h = HWND(hwnd as *mut c_void);
    unsafe {
        if !IsWindow(Some(h)).as_bool() {
            crate::log("winlist: окно для активации уже закрыто");
            return;
        }
        if IsIconic(h).as_bool() || !IsWindowVisible(h).as_bool() {
            if !IsHungAppWindow(h).as_bool() {
                let _ = ShowWindow(h, SW_RESTORE);
            }
            if IsIconic(h).as_bool() || !IsWindowVisible(h).as_bool() {
                RESTORING.with(|p| p.set(Some((hwnd, pid_of(h), Instant::now()))));
                if ShowWindowAsync(h, SW_RESTORE).as_bool() {
                    crate::log("winlist: жду разворачивания окна");
                } else {
                    RESTORING.with(|p| p.set(None));
                    crate::log("winlist: Windows отклонила разворачивание окна");
                }
                return;
            }
        }
        focus(h);
    }
}

unsafe fn focus(h: HWND) {
    if IsHungAppWindow(h).as_bool() {
        crate::log("winlist: окно не отвечает, активацию пропускаю");
        return;
    }
    let is_foreground = || {
        let fg = GetForegroundWindow();
        fg == h || GetAncestor(fg, GA_ROOTOWNER) == h
    };
    if !is_foreground() {
        // Пустая пара Alt снимает ограничение Windows на SetForegroundWindow.
        let input = |up| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT { wVk: VK_MENU, dwFlags: up, ..Default::default() },
            },
        };
        let input_size = std::mem::size_of::<INPUT>() as i32;
        if SendInput(&[input(Default::default()), input(KEYEVENTF_KEYUP)], input_size) == 1 {
            let _ = SendInput(&[input(KEYEVENTF_KEYUP)], input_size);
        }
        let set_foreground = || {
            if SetForegroundWindow(h).as_bool() && !is_foreground() {
                // Чужой поток может обработать запрос после возврата SetForegroundWindow.
                let _ = SendMessageTimeoutW(h, WM_NULL, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG | SMTO_BLOCK, 50, None);
            }
        };
        set_foreground();
        if !is_foreground() {
            let fg = GetForegroundWindow();
            let fg_thread = GetWindowThreadProcessId(fg, None);
            let me = GetCurrentThreadId();
            let attached = fg_thread != 0 && fg_thread != me && !IsHungAppWindow(fg).as_bool()
                && AttachThreadInput(me, fg_thread, true).as_bool();
            if attached {
                let _ = SetForegroundWindow(h);
                let _ = AttachThreadInput(me, fg_thread, false);
            }
            if !is_foreground() {
                set_foreground();
            }
        }
    }
    if !is_foreground() {
        let _ = SetWindowPos(h, Some(HWND_TOP), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS);
        crate::log("winlist: окно не дало себя активировать");
    }
    raise_past_fullscreen(h);
}

fn finish_restore(h: HWND) {
    let Some((hwnd, pid, start)) = RESTORING.with(|p| p.get()) else { return };
    if hwnd != h.0 as isize {
        return;
    }
    unsafe {
        if start.elapsed() >= Duration::from_secs(2) || pid_of(h) != pid {
            RESTORING.with(|p| p.set(None));
        } else if !IsIconic(h).as_bool() && IsWindowVisible(h).as_bool() {
            RESTORING.with(|p| p.set(None));
            focus(h);
        }
    }
}

struct Obstruction {
    target: HWND,
    target_pid: u32,
    work_area: RECT,
    pid: u32,
}

unsafe extern "system" fn find_obstruction(h: HWND, arg: LPARAM) -> BOOL {
    let o = &mut *(arg.0 as *mut Obstruction);
    if h == o.target {
        return BOOL(0);
    }
    if GetWindowLongW(h, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 == 0
        || !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool()
    {
        return BOOL(1);
    }
    let pid = pid_of(h);
    if pid == o.target_pid || pid == GetCurrentProcessId() || cloak_flags(h) != 0 {
        return BOOL(1);
    }
    let mut r = RECT::default();
    if DwmGetWindowAttribute(h, DWMWA_EXTENDED_FRAME_BOUNDS, (&mut r as *mut RECT).cast(), std::mem::size_of::<RECT>() as u32).is_err()
        && GetWindowRect(h, &mut r).is_err()
    {
        return BOOL(1);
    }
    let m = o.work_area;
    if r.left <= m.left + 2 && r.top <= m.top + 2 && r.right >= m.right - 2 && r.bottom >= m.bottom - 2 {
        o.pid = pid;
        return BOOL(0);
    }
    BOOL(1)
}

unsafe fn raise_past_fullscreen(h: HWND) {
    // Окну игры TOPMOST не ставим и не снимаем: DXGI держит его сам, смена слоя выбивает игру из полного экрана.
    if is_game_window(h) {
        return;
    }
    let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    if !GetMonitorInfoW(MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST), &mut mi).as_bool() {
        return;
    }
    let mut obstruction = Obstruction { target: h, target_pid: pid_of(h), work_area: mi.rcWork, pid: 0 };
    let _ = EnumWindows(Some(find_obstruction), LPARAM((&mut obstruction as *mut Obstruction) as isize));
    if obstruction.pid == 0 {
        return;
    }
    let exe = exe_path(obstruction.pid);
    let process = exe.rsplit('\\').next().filter(|s| !s.is_empty()).map(str::to_owned)
        .unwrap_or_else(|| format!("процесс {}", obstruction.pid));
    crate::log(&format!("winlist: окно перекрывает {process}, поднимаю выбранное окно"));
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    let _ = SetWindowPos(h, Some(HWND_TOP), 0, 0, 0, 0, flags);
    // HWND_TOP остаётся в обычной группе Z-порядка. Временно поднимаем только выбранное окно.
    obstruction.pid = 0;
    let _ = EnumWindows(Some(find_obstruction), LPARAM((&mut obstruction as *mut Obstruction) as isize));
    if obstruction.pid != 0 && !IsHungAppWindow(h).as_bool() {
        let was_topmost = GetWindowLongW(h, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0;
        if !was_topmost {
            release_raised(None);
        }
        if SetWindowPos(h, Some(HWND_TOPMOST), 0, 0, 0, 0, flags).is_ok() && !was_topmost {
            RAISED.with(|r| r.set(Some((h.0 as isize, obstruction.target_pid))));
        }
    }
}

fn release_raised(keep: Option<isize>) {
    RAISED.with(|r| {
        if let Some((hwnd, pid)) = r.get().filter(|(hwnd, _)| Some(*hwnd) != keep) {
            r.set(None);
            let h = HWND(hwnd as *mut c_void);
            unsafe {
                if pid_of(h) == pid {
                    let _ = SetWindowPos(h, Some(HWND_NOTOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS);
                }
            }
        }
    });
}

pub fn minimize(hwnd: isize) {
    // Игре джинн не рисуем (снимок D3D-окна пустой, лишние окна поверх выбивают из полного экрана).
    if is_game_window(HWND(hwnd as *mut c_void)) {
        if !minimize_now(hwnd) {
            crate::log("winlist: Windows отклонила сворачивание окна");
        }
        return;
    }
    if !crate::genie::request_minimize(hwnd) {
        if !minimize_now(hwnd) {
            crate::log("winlist: Windows отклонила сворачивание окна");
        }
    }
}

pub(crate) fn minimize_now(hwnd: isize) -> bool {
    let h = HWND(hwnd as *mut c_void);
    unsafe {
        if !IsWindow(Some(h)).as_bool() || !IsWindowVisible(h).as_bool() || !IsWindowEnabled(h).as_bool() {
            return false;
        }
        if !IsIconic(h).as_bool() {
            let mode = if IsHungAppWindow(h).as_bool() { SW_FORCEMINIMIZE } else { SW_MINIMIZE };
            let _ = ShowWindow(h, mode);
        }
        IsIconic(h).as_bool()
    }
}

fn close_target(hwnd: isize) -> Option<HWND> {
    let h = HWND(hwnd as *mut c_void);
    if !unsafe { IsWindow(Some(h)).as_bool() } {
        return None;
    }
    if class_name(h) == "Windows.UI.Core.CoreWindow" {
        let frame = unsafe { GetAncestor(h, GA_ROOT) };
        return (class_name(frame) == "ApplicationFrameWindow").then_some(frame);
    }
    Some(h)
}

fn post_close(h: HWND) {
    if let Err(err) = unsafe { PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0)) } {
        crate::log(&format!("winlist: не удалось отправить WM_CLOSE ({err})"));
    }
}

/// Запросить закрытие окна. Превью проверяет булавку перед вызовом, светофоры работают как кнопки заголовка.
pub fn close(hwnd: isize) {
    if let Some(h) = close_target(hwnd) {
        post_close(h);
    }
}

/// Обычная команда дока пропускает окна с булавкой. Отдельная команда может снять булавку и закрыть окно.
pub(crate) fn close_from_dock(hwnd: isize, unpin: bool) {
    let Some(h) = close_target(hwnd) else { return };
    let hwnd = h.0 as isize;
    if crate::pins::is_pinned(hwnd) {
        if !unpin {
            return;
        }
        crate::pins::set_pinned(hwnd, false);
    }
    post_close(h);
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Программы Squirrel (Discord и др.) живут в папке app-<версия>: после обновления старый путь пропадает.
/// Ищем тот же exe в самой новой папке app-*.
fn squirrel_fix(path: &str) -> Option<String> {
    let p = std::path::Path::new(path);
    if p.exists() {
        return None;
    }
    let file = p.file_name()?.to_owned();
    let dir = p.parent()?;
    if !dir.file_name()?.to_string_lossy().to_lowercase().starts_with("app-") {
        return None;
    }
    let root = dir.parent()?;
    let mut best: Option<(Vec<u32>, std::path::PathBuf)> = None;
    for e in std::fs::read_dir(root).ok()?.flatten() {
        let name = e.file_name().to_string_lossy().to_lowercase();
        if let Some(ver) = name.strip_prefix("app-") {
            let cand = e.path().join(&file);
            if cand.exists() {
                let v: Vec<u32> = ver.split('.').map(|x| x.parse().unwrap_or(0)).collect();
                if best.as_ref().map(|b| v > b.0).unwrap_or(true) {
                    best = Some((v, cand));
                }
            }
        }
    }
    best.map(|b| b.1.to_string_lossy().into_owned())
}

/// exe из WindowsApps напрямую не запускается: ищем AUMID пакета в shell:AppsFolder по имени семейства пакета.
fn packaged_aumid(path: &str) -> Option<String> {
    use windows::Win32::UI::Shell::{BHID_EnumItems, IEnumShellItems, IShellItem, SHCreateItemFromParsingName, SIGDN_PARENTRELATIVEPARSING};
    let low = path.to_lowercase();
    let i = low.find("\\windowsapps\\")?;
    let folder = path[i + 13..].split('\\').next()?;
    // «Имя_версия_архитектура__издатель» -> «Имя_издатель»
    let (name, rest) = folder.split_once('_')?;
    let publisher = rest.rsplit("__").next()?;
    let pfn = format!("{name}_{publisher}").to_lowercase();
    unsafe {
        let apps: IShellItem = SHCreateItemFromParsingName(w!("shell:AppsFolder"), None).ok()?;
        let en: IEnumShellItems = apps.BindToHandler(None, &BHID_EnumItems).ok()?;
        loop {
            let mut items = [None];
            let mut got = 0u32;
            if en.Next(&mut items, Some(&mut got)).is_err() || got == 0 {
                return None;
            }
            if let Some(it) = items[0].take() {
                if let Ok(p) = it.GetDisplayName(SIGDN_PARENTRELATIVEPARSING) {
                    let id = p.to_string().unwrap_or_default();
                    CoTaskMemFree(Some(p.0 as *const c_void));
                    if id.to_lowercase().starts_with(&(pfn.clone() + "!")) {
                        return Some(id);
                    }
                }
            }
        }
    }
}

/// Запустить: путь к exe/lnk/папке, либо "shell:..." (UWP, корзина) через explorer.exe. В отдельном потоке.
pub fn launch(path: &str, args: &str) {
    let path = path.to_string();
    let args = args.to_string();
    let _ = std::thread::Builder::new().name("launch".into()).spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        let mut path = squirrel_fix(&path).unwrap_or(path);
        if path.to_lowercase().contains("\\windowsapps\\") {
            if let Some(a) = packaged_aumid(&path) {
                path = format!("shell:AppsFolder\\{a}");
            }
        }
        let (file, params) = if path.to_lowercase().starts_with("shell:") { ("explorer.exe".to_string(), path.clone()) } else { (path.clone(), args.clone()) };
        let f = wide(&file);
        let p = wide(&params);
        let r = ShellExecuteW(None, w!("open"), PCWSTR(f.as_ptr()), if params.is_empty() { PCWSTR::null() } else { PCWSTR(p.as_ptr()) }, PCWSTR::null(), SW_SHOWNORMAL);
        if r.0 as isize <= 32 {
            crate::log(&format!("winlist: не запустилось {file} {params}: код {}", r.0 as isize));
        }
        CoUninitialize();
    });
}

/// Явно запросить новое окно у браузеров, которые могут переиспользовать открытое.
pub fn launch_new_window(path: &str, exe: &str) {
    let name = exe.rsplit(['\\', '/']).next().unwrap_or("");
    let args = match name {
        "chrome.exe" | "msedge.exe" | "browser.exe" | "brave.exe" | "vivaldi.exe" | "opera.exe" | "chromium.exe" | "thorium.exe" => "--new-window about:blank",
        "firefox.exe" | "librewolf.exe" | "waterfox.exe" | "floorp.exe" | "zen.exe" => "-new-window about:blank",
        _ => {
            launch(path, "");
            return;
        }
    };
    launch(exe, args);
}

unsafe extern "system" fn on_event(_hook: HWINEVENTHOOK, event: u32, h: HWND, id_object: i32, id_child: i32, _thread: u32, _time: u32) {
    let n = NOTIFY.load(Ordering::Acquire);
    if n == 0 {
        return;
    }
    if event == EVENT_SYSTEM_DESKTOPSWITCH {
        RESTORING.with(|p| p.set(None));
        release_raised(None);
        let _ = PostMessageW(Some(HWND(n as *mut c_void)), WM_APP_DESKTOP_SWITCH, WPARAM(0), LPARAM(0));
        return;
    }
    if id_object != OBJID_WINDOW.0 || id_child != CHILDID_SELF as i32 || h.0.is_null() {
        return;
    }
    if event != EVENT_OBJECT_DESTROY && GetAncestor(h, GA_ROOT) != h {
        return;
    }
    if event == EVENT_SYSTEM_FOREGROUND || event == EVENT_SYSTEM_MINIMIZESTART {
        release_raised(Some(foreground()).filter(|&fg| fg != 0 && !IsIconic(HWND(fg as *mut c_void)).as_bool()));
    }
    if matches!(event, EVENT_SYSTEM_MINIMIZEEND | EVENT_OBJECT_SHOW | EVENT_SYSTEM_FOREGROUND) {
        finish_restore(h);
    }
    if event == EVENT_SYSTEM_FOREGROUND && pid_of(h) == GetCurrentProcessId() {
        return;
    }
    if !PENDING.swap(true, Ordering::AcqRel) {
        let _ = PostMessageW(Some(HWND(n as *mut c_void)), WM_APP_WINDOWS, WPARAM(0), LPARAM(0));
    }
}

/// Слежение за окнами через SetWinEventHook на текущем (UI) потоке.
pub struct Watcher {
    hooks: Vec<HWINEVENTHOOK>,
}

impl Watcher {
    pub fn start(notify: HWND) -> Watcher {
        NOTIFY.store(notify.0 as isize, Ordering::Release);
        let ranges = [
            (EVENT_SYSTEM_DESKTOPSWITCH, EVENT_SYSTEM_DESKTOPSWITCH),
            (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
            (EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZEEND),
            (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
            (EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE),
            (EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_NAMECHANGE),
            (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
        ];
        let mut hooks = Vec::new();
        for (a, b) in ranges {
            let flags = if matches!(a, EVENT_SYSTEM_DESKTOPSWITCH | EVENT_SYSTEM_FOREGROUND) {
                WINEVENT_OUTOFCONTEXT
            } else {
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS
            };
            let h = unsafe { SetWinEventHook(a, b, None, Some(on_event), 0, 0, flags) };
            if h.0.is_null() {
                crate::log(&format!("winlist: хук событий {a:#x} не поставился"));
            } else {
                hooks.push(h);
            }
        }
        Watcher { hooks }
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        for h in self.hooks.drain(..) {
            unsafe {
                let _ = UnhookWinEvent(h);
            }
        }
        release_raised(None);
        RESTORING.with(|p| p.set(None));
        NOTIFY.store(0, Ordering::Release);
        PENDING.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn list_does_not_panic() {
        let v = super::list();
        for w in &v {
            assert!(w.hwnd != 0);
            println!("{:?} | {} | {:?} | mon {} | min {}", w.title.chars().take(40).collect::<String>(), w.exe.rsplit('\\').next().unwrap_or(""), w.aumid, w.monitor, w.minimized);
        }
    }
}
