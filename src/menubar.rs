//! Строка меню сверху каждого монитора, как в macOS и MyFinder (MyDockFinder).
//! Слева: логотип (меню системы), жирное имя активной программы и её меню (классическое меню Win32,
//! меню через UI Automation или общее меню в духе macOS). Справа: раскладка, громкость, центр управления, дата и время.
//! Высота ровно как у закрытой чёлки (28 логических px * размер интерфейса * DPI), центр под чёлкой пустой.
//! Резерв места как у панели задач (AppBar сверху). Стекло DockGlass (матовое) над фоном Backdrop.
//! В покое кадров нет: рисуем только при вводе, пружинах, новом фоне или смене содержимого.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::{w, Interface, Result, BOOL, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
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
use crate::menu::{self, MenuItem, WM_APP_MENU};

const CLASS: PCWSTR = w!("AquaShellMenuBar");
/// высота полосы в логических пикселях: как закрытая чёлка (island.rs: 28 * s)
pub const BAR_H: f32 = 28.0;
/// половина пустой зоны под чёлкой (самая широкая закрытая чёлка: громкость 300 / 2) плюс зазор
const HOLE_HALF: f32 = 150.0 + 16.0;

const WM_APP_FG: u32 = 0x8000 + 40;
const WM_APP_UIA: u32 = 0x8000 + 41;
const WM_APPBAR_CB: u32 = 0x8000 + 42;
const WM_APP_RELOAD: u32 = 0x8000 + 43;
const WM_MOUSELEAVE_: u32 = 0x02A3;

const T_CLOCK: usize = 1;
const T_SLOW: usize = 2;
const T_TRACK: usize = 3;
const T_UIA: usize = 4;
const T_BACKDROP: usize = 5;
/// разовый: перечитать раскладку вскоре после выбора в нашем меню (не ждать T_SLOW)
const T_LANG: usize = 6;

/// окна программ, которые рисуют меню сами: UI Automation у них медленный или включает тяжёлый режим доступности
const UIA_SKIP: [&str; 22] = [
    "chrome.exe", "msedge.exe", "firefox.exe", "browser.exe", "opera.exe", "brave.exe", "vivaldi.exe", "blender.exe", "discord.exe", "code.exe", "claude.exe",
    "telegram.exe", "steam.exe", "steamwebhelper.exe", "spotify.exe", "slack.exe", "obsidian.exe", "notion.exe", "figma.exe", "explorer.exe", "searchhost.exe",
    "startmenuexperiencehost.exe",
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

// ---------------------------------------------------------------- состояние

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Logo,
    App,
    /// пункт меню программы (индекс в Shared::tops)
    Menu(usize),
    /// «ещё»: не поместившиеся пункты
    More,
    Lang,
    Volume,
    Control,
    Clock,
}

impl Kind {
    /// открывает наше меню (а не панель центра управления)
    fn is_menu(self) -> bool {
        matches!(self, Kind::Logo | Kind::App | Kind::Menu(_) | Kind::More | Kind::Lang)
    }
}

#[derive(Clone, Copy)]
struct Slot {
    kind: Kind,
    l: f32,
    r: f32,
}

/// Откуда меню программы.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Source {
    /// ждём ответа UI Automation
    Pending,
    Win32(isize),
    Uia,
    Generic,
    /// меню программ выключено
    Off,
}

/// Пункт классического меню Win32.
#[derive(Clone, Debug, PartialEq)]
struct Entry {
    text: String,
    hint: String,
    id: u32,
    sub: Option<isize>,
    disabled: bool,
    checked: bool,
    sep: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Cmd {
    About,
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
    /// WM_COMMAND окну программы
    Command(u32),
    /// подменю Win32: (HMENU, заголовок)
    Sub(isize, String),
    Back,
    /// открыть пункт меню программы (из «ещё»)
    Top(usize),
    Layout(isize),
}

struct Open {
    kind: Kind,
    bar: usize,
    /// меню (menu.rs) или панель ccenter
    ccenter: bool,
    actions: Vec<Action>,
    /// подменю Win32: стек (HMENU, заголовок) для «Назад»
    stack: Vec<(isize, u32, String)>,
    x: i32,
    y: i32,
    scale: f32,
    owner: HWND,
}

struct Shared {
    fg: isize,
    pid: u32,
    exe: String,
    app: String,
    desktop: bool,
    source: Source,
    tops: Vec<String>,
    win32: Vec<Entry>,
    clock: String,
    lang: String,
    hkl: isize,
    vol: (f32, bool),
    reserve: bool,
    app_menus: bool,
    visible_mode: bool,
    names: HashMap<String, String>,
    uia_cache: HashMap<isize, Vec<String>>,
    uia_gen: u64,
}

impl Shared {
    fn new() -> Shared {
        Shared {
            fg: 0,
            pid: 0,
            exe: String::new(),
            app: "Finder".into(),
            desktop: true,
            source: Source::Generic,
            tops: Vec::new(),
            win32: Vec::new(),
            clock: clock_text(&unsafe { GetLocalTime() }),
            lang: String::new(),
            hkl: 0,
            vol: (0.5, false),
            reserve: true,
            app_menus: true,
            visible_mode: false,
            names: HashMap::new(),
            uia_cache: HashMap::new(),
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
    slots: Vec<Slot>,
    hover: Option<Kind>,
    pressed: Option<Kind>,
    pill: Option<Kind>,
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
    audio: Option<crate::audio::Audio>,
    uia: Option<Uia>,
    open: Option<Open>,
    /// панель ccenter закрылась: (пункт, когда) чтобы тот же клик не открыл её снова
    cc_closed: Option<(Kind, Instant)>,
    taskbar_created: u32,
}

/// Действия, которые синхронно шлют сообщения нашим окнам: выполняются после заимствования.
enum Deferred {
    Show(HWND, SHOW_WINDOW_CMD),
    Pos(HWND, RECT),
    RaiseIslands,
    Menu { owner: HWND, x: i32, y: i32, items: Vec<MenuItem>, scale: f32, opts: menu::Opts },
    CCenter(crate::ccenter::Kind, i32, i32),
    Nudge(i32),
}

thread_local! {
    static BARS: RefCell<Option<Bars>> = const { RefCell::new(None) };
    static DEFER: RefCell<Vec<Deferred>> = const { RefCell::new(Vec::new()) };
    static CLASS_OK: Cell<bool> = const { Cell::new(false) };
    static NOTIFY: Cell<isize> = const { Cell::new(0) };
    /// окно, чьё имя сейчас в строке: его закрытие или скрытие будит on_foreground
    static TARGET: Cell<isize> = const { Cell::new(0) };
    /// хук EVENT_OBJECT_DESTROY..HIDE только на процесс текущей программы
    static TARGET_HOOK: Cell<isize> = const { Cell::new(0) };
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
                    Deferred::RaiseIslands => raise_islands(),
                    Deferred::Menu { owner, x, y, items, scale, opts } => menu::show_ex(owner, x, y, items, scale, opts),
                    Deferred::CCenter(k, x, y) => crate::ccenter::open(k, x, y),
                    Deferred::Nudge(d) => crate::ccenter::volume_nudge(d),
                }
            }
        }
    }
}

fn with_bars<R>(f: impl FnOnce(&mut Bars) -> R) -> Option<R> {
    BARS.with(|b| b.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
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
    windows_core::link!("user32.dll" "system" fn LockWorkStation() -> windows_core::BOOL);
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
                out.push(Entry { text: String::new(), hint: String::new(), id: 0, sub: None, disabled: false, checked: false, sep: true });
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
                sub,
                disabled: mii.fState.0 & MFS_DISABLED.0 != 0,
                checked: mii.fState.0 & MFS_CHECKED.0 != 0,
                sep: false,
            });
        }
    }
    tidy(out)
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
    let mut v: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(enum_islands), LPARAM(&mut v as *mut _ as isize));
        for h in v {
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

unsafe extern "system" fn on_target_event(_hook: HWINEVENTHOOK, _event: u32, h: HWND, obj: i32, child: i32, _thread: u32, _time: u32) {
    if obj != OBJID_WINDOW.0 || child != 0 || h.0 as isize != TARGET.with(|c| c.get()) {
        return;
    }
    let n = NOTIFY.with(|c| c.get());
    if n != 0 {
        let _ = PostMessageW(Some(HWND(n as *mut _)), WM_APP_FG, WPARAM(0), LPARAM(0));
    }
}

/// Следить за закрытием окна программы из строки (хук только на её процесс, событий мало).
fn watch_target(root: HWND, pid: u32) {
    unsafe {
        let old = TARGET_HOOK.with(|c| c.replace(0));
        if old != 0 {
            let _ = UnhookWinEvent(HWINEVENTHOOK(old as *mut _));
        }
        TARGET.with(|c| c.set(root.0 as isize));
        if root.0.is_null() || pid == 0 || pid == GetCurrentProcessId() {
            return;
        }
        let h = SetWinEventHook(EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE, None, Some(on_target_event), pid, 0, WINEVENT_OUTOFCONTEXT);
        TARGET_HOOK.with(|c| c.set(h.0 as isize));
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

/// Верхнее по Z видимое окно программы (не наше, не служебное): кого показать, когда прежнее закрылось.
/// None значит рабочий стол (Finder).
fn next_app_window() -> Option<HWND> {
    unsafe {
        let own = GetCurrentProcessId();
        let mut h = GetTopWindow(None).ok()?;
        for _ in 0..600 {
            if IsWindowVisible(h).as_bool() && !IsIconic(h).as_bool() && pid_of(h) != own {
                let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
                let owner = GetWindow(h, GW_OWNER).unwrap_or_default();
                let cls = class_of(h);
                if is_desktop_class(&cls) {
                    return None;
                }
                let mut rc = RECT::default();
                let _ = GetWindowRect(h, &mut rc);
                let big = rc.right - rc.left > 40 && rc.bottom - rc.top > 40;
                if ex & WS_EX_TOOLWINDOW.0 == 0 && owner.0.is_null() && big && !cloaked(h) && cls != "Shell_TrayWnd" && cls != "Shell_SecondaryTrayWnd" {
                    return Some(h);
                }
            }
            h = match GetWindow(h, GW_HWNDNEXT) {
                Ok(n) if !n.0.is_null() => n,
                _ => break,
            };
        }
        None
    }
}

unsafe extern "system" fn on_fg_event(_hook: HWINEVENTHOOK, _event: u32, _h: HWND, _obj: i32, _child: i32, _thread: u32, _time: u32) {
    let n = NOTIFY.with(|c| c.get());
    if n != 0 {
        let _ = PostMessageW(Some(HWND(n as *mut _)), WM_APP_FG, WPARAM(0), LPARAM(0));
    }
}

// ---------------------------------------------------------------- UI Automation в отдельном потоке

enum UReq {
    Query { hwnd: isize, gen: u64 },
    Invoke { hwnd: isize, idx: usize },
    Quit,
}

struct Uia {
    tx: Sender<UReq>,
    results: Arc<Mutex<Vec<(u64, isize, Vec<String>)>>>,
}

impl Uia {
    fn start(notify: HWND) -> Option<Uia> {
        let (tx, rx) = channel();
        let results: Arc<Mutex<Vec<(u64, isize, Vec<String>)>>> = Arc::new(Mutex::new(Vec::new()));
        let r2 = results.clone();
        let n = notify.0 as isize;
        let spawned = std::thread::Builder::new().name("menubar-uia".into()).spawn(move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| uia_thread(rx, r2, n)));
            if r.is_err() {
                crate::log("строка меню: паника в потоке UI Automation");
            }
        });
        if spawned.is_err() {
            crate::log("строка меню: поток UI Automation не создан");
            return None;
        }
        Some(Uia { tx, results })
    }
}

const CT_MENUBAR: i32 = 50010;
const CT_MENUITEM: i32 = 50011;
/// в эти элементы заходим при поиске полосы меню (окно, панель, группа, своё, панель инструментов)
const CT_DESCEND: [i32; 5] = [50032, 50033, 50026, 50025, 50021];

fn uia_menubar(auto: &IUIAutomation, hwnd: isize) -> Result<Vec<(String, IUIAutomationElement)>> {
    unsafe {
        let root = auto.ElementFromHandle(HWND(hwnd as *mut _))?;
        let cache = auto.CreateCacheRequest()?;
        cache.AddProperty(UIA_ControlTypePropertyId)?;
        cache.AddProperty(UIA_NamePropertyId)?;
        cache.AddProperty(UIA_AutomationIdPropertyId)?;
        let all = auto.CreateTrueCondition()?;
        let mut queue: std::collections::VecDeque<(IUIAutomationElement, u32)> = std::collections::VecDeque::new();
        queue.push_back((root, 0));
        let mut visited = 0u32;
        let t0 = Instant::now();
        while let Some((el, depth)) = queue.pop_front() {
            visited += 1;
            if visited > 300 || t0.elapsed() > Duration::from_millis(1500) {
                break;
            }
            let Ok(kids) = el.FindAllBuildCache(TreeScope_Children, &all, &cache) else { continue };
            let n = kids.Length().unwrap_or(0).min(400);
            for i in 0..n {
                let Ok(k) = kids.GetElement(i) else { continue };
                let ct = k.CachedControlType().map(|c| c.0).unwrap_or(0);
                if ct == CT_MENUBAR {
                    let aid = k.CachedAutomationId().map(|b| b.display().to_string()).unwrap_or_default();
                    if aid == "SystemMenuBar" {
                        continue;
                    }
                    let mut items = Vec::new();
                    if let Ok(arr) = k.FindAllBuildCache(TreeScope_Children, &all, &cache) {
                        for j in 0..arr.Length().unwrap_or(0).min(60) {
                            let Ok(it) = arr.GetElement(j) else { continue };
                            if it.CachedControlType().map(|c| c.0).unwrap_or(0) != CT_MENUITEM {
                                continue;
                            }
                            let name = split_menu_text(&it.CachedName().map(|b| b.display().to_string()).unwrap_or_default()).0;
                            if !name.is_empty() {
                                items.push((name, it));
                            }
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

fn uia_thread(rx: Receiver<UReq>, results: Arc<Mutex<Vec<(u64, isize, Vec<String>)>>>, notify: isize) {
    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        // все COM-объекты живут внутри uia_loop и освобождаются до CoUninitialize
        uia_loop(rx, results, notify);
        if hr.is_ok() {
            CoUninitialize();
        }
    }
}

fn uia_loop(rx: Receiver<UReq>, results: Arc<Mutex<Vec<(u64, isize, Vec<String>)>>>, notify: isize) {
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
        let mut cache: Option<(isize, Vec<IUIAutomationElement>)> = None;
        while let Ok(first) = rx.recv() {
            // из очереди берём только последний запрос меню, нажатия все по порядку
            let mut batch = vec![first];
            while let Ok(r) = rx.try_recv() {
                batch.push(r);
            }
            let last_q = batch.iter().rposition(|r| matches!(r, UReq::Query { .. }));
            for (i, req) in batch.into_iter().enumerate() {
                match req {
                    UReq::Quit => return,
                    UReq::Query { hwnd, gen } => {
                        if Some(i) != last_q {
                            continue;
                        }
                        let items = uia_menubar(&auto, hwnd).unwrap_or_default();
                        let names: Vec<String> = items.iter().map(|x| x.0.clone()).collect();
                        cache = Some((hwnd, items.into_iter().map(|x| x.1).collect()));
                        if let Ok(mut r) = results.lock() {
                            r.push((gen, hwnd, names));
                        }
                        let _ = PostMessageW(Some(HWND(notify as *mut _)), WM_APP_UIA, WPARAM(0), LPARAM(0));
                    }
                    UReq::Invoke { hwnd, idx } => {
                        if cache.as_ref().map(|c| c.0) != Some(hwnd) {
                            let items = uia_menubar(&auto, hwnd).unwrap_or_default();
                            cache = Some((hwnd, items.into_iter().map(|x| x.1).collect()));
                        }
                        let Some(el) = cache.as_ref().and_then(|c| c.1.get(idx)).cloned() else { continue };
                        let done = el
                            .GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
                            .and_then(|p| p.Expand())
                            .is_ok()
                            || el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId).and_then(|p| p.Invoke()).is_ok();
                        if !done {
                            crate::log("строка меню: пункт меню программы не открылся через UI Automation");
                        }
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------- построитель наших меню

#[derive(Default)]
struct MB {
    items: Vec<MenuItem>,
    extras: Vec<menu::Extra>,
    actions: Vec<Action>,
}

impl MB {
    fn add(&mut self, text: &str, act: Action, checked: bool, danger: bool, disabled: bool, hint: &str, submenu: bool) {
        let id = self.items.len() as u32 + 1;
        self.items.push(MenuItem { id, text: text.into(), glyph: None, checked, danger, separator: false });
        self.extras.push(menu::Extra { disabled, submenu, hint: hint.into() });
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
    /// не длиннее экрана: лишнее обрезаем серым «…»
    fn limit(&mut self, rows: usize) {
        if self.items.len() > rows && rows > 2 {
            self.items.truncate(rows - 1);
            self.extras.truncate(rows - 1);
            self.actions.truncate(rows - 1);
            self.add("…", Action::None, false, false, true, "", false);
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
    let hook = unsafe { SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, None, Some(on_fg_event), 0, 0, WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS) };
    if hook.0.is_null() {
        crate::log("строка меню: хук смены активного окна не поставился");
    }
    let audio = crate::audio::Audio::new(notify);
    sh.vol = audio.volume();
    let uia = Uia::start(notify);
    let tc = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    TASKBAR_MSG.with(|c| c.set(tc));
    let mut all = Bars { bars, sh, hook, audio: Some(audio), uia, open: None, cc_closed: None, taskbar_created: tc };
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
    with_bars(|b| b.bars.iter().any(|k| k.wants_frames())).unwrap_or(false)
}

pub fn frame() {
    with_bars(|all| {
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
        watch_target(HWND::default(), 0);
        unsafe {
            if !all.hook.0.is_null() {
                let _ = UnhookWinEvent(all.hook);
            }
        }
        if let Some(u) = &all.uia {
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
        if menus != all.sh.app_menus {
            all.sh.app_menus = menus;
            all.sh.fg = 0;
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
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| with_bars(|b| b.on_message(hwnd, msg, wp, lp)).flatten()));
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

    fn sync_pills(&mut self) {
        let open = self.open.as_ref().map(|o| (o.bar, o.kind));
        for (i, b) in self.bars.iter_mut().enumerate() {
            let t = open.filter(|o| o.0 == i).map(|o| o.1).or(b.hover);
            b.set_pill(t);
        }
    }

    /// Активное окно сменилось (или надо перечитать): имя программы и источник меню.
    fn on_foreground(&mut self) {
        let fg = unsafe { GetForegroundWindow() };
        let own = unsafe { GetCurrentProcessId() };
        let ours = fg.0.is_null() || pid_of(fg) == own;
        // своё окно (меню, панель) в фокусе: оставляем прежнюю программу, пока её окно живо;
        // закрылась или спряталась: берём следующее окно по Z, как macOS
        if ours && self.sh.fg != 0 && (alive(self.sh.fg) || self.sh.desktop) {
            return;
        }
        let root = if !ours {
            unsafe { GetAncestor(fg, GA_ROOT) }
        } else {
            next_app_window().unwrap_or_else(|| unsafe { GetShellWindow() })
        };
        let key = root.0 as isize;
        for i in 0..self.bars.len() {
            self.check_fullscreen(i, root);
        }
        if key == self.sh.fg && key != 0 {
            return;
        }
        self.sh.fg = key;
        let cls = class_of(root);
        let pid = pid_of(root);
        self.sh.pid = pid;
        watch_target(root, pid);
        let exe = exe_path(pid);
        let exe_l = exe.to_lowercase();
        let file = exe_l.rsplit('\\').next().unwrap_or("").to_string();
        self.sh.desktop = root.0.is_null() || is_desktop_class(&cls);
        self.sh.app = if self.sh.desktop || file == "explorer.exe" {
            "Finder".into()
        } else {
            let id = if file == "applicationframehost.exe" { aumid_of(root).unwrap_or_else(|| exe.clone()) } else { exe.clone() };
            if let Some(n) = self.sh.names.get(&id) {
                n.clone()
            } else {
                let mut n = crate::icons::display_name(&id);
                if n.trim().is_empty() {
                    n = exe_stem(&exe);
                }
                if n.trim().is_empty() {
                    n = "Программа".into();
                }
                self.sh.names.insert(id, n.clone());
                n
            }
        };
        self.sh.exe = file.clone();
        self.sh.win32.clear();
        self.sh.tops.clear();
        self.sh.source = Source::Generic;
        if !self.sh.app_menus {
            self.sh.source = Source::Off;
        } else if !self.sh.desktop {
            let hm = unsafe { GetMenu(root) };
            let entries = read_menu(hm);
            if entries.iter().any(|e| !e.sep) {
                self.sh.source = Source::Win32(hm.0 as isize);
                self.sh.tops = entries.iter().filter(|e| !e.sep).map(|e| e.text.clone()).collect();
                self.sh.win32 = entries.into_iter().filter(|e| !e.sep).collect();
            } else if !UIA_SKIP.contains(&file.as_str()) && self.uia.is_some() {
                self.sh.uia_gen += 1;
                let gen = self.sh.uia_gen;
                if let Some(c) = self.sh.uia_cache.get(&key).cloned() {
                    // уже знаем: показываем сразу, а в фоне проверяем
                    if c.is_empty() {
                        self.sh.source = Source::Generic;
                    } else {
                        self.sh.source = Source::Uia;
                        self.sh.tops = c;
                    }
                } else {
                    self.sh.source = Source::Pending;
                    unsafe {
                        SetTimer(Some(self.bars[0].hwnd), T_UIA, 450, None);
                    }
                }
                if let Some(u) = &self.uia {
                    let _ = u.tx.send(UReq::Query { hwnd: key, gen });
                }
            }
        }
        if self.sh.source == Source::Generic && !self.sh.desktop {
            self.sh.tops = vec!["Окно".into()];
        }
        self.update_lang();
        self.relayout();
    }

    fn uia_results(&mut self) {
        let got: Vec<(u64, isize, Vec<String>)> = self.uia.as_ref().and_then(|u| u.results.lock().ok().map(|mut r| std::mem::take(&mut *r))).unwrap_or_default();
        let mut changed = false;
        for (_gen, hwnd, names) in got {
            if self.sh.uia_cache.len() > 48 {
                self.sh.uia_cache.clear();
            }
            self.sh.uia_cache.insert(hwnd, names.clone());
            if hwnd != self.sh.fg || !matches!(self.sh.source, Source::Pending | Source::Uia | Source::Generic) {
                continue;
            }
            let (src, tops) = if names.is_empty() { (Source::Generic, vec!["Окно".to_string()]) } else { (Source::Uia, names) };
            if src != self.sh.source || tops != self.sh.tops {
                self.sh.source = src;
                self.sh.tops = tops;
                changed = true;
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

    fn check_fullscreen(&mut self, i: usize, fg: HWND) {
        let b = &mut self.bars[i];
        let mut full = false;
        unsafe {
            if !fg.0.is_null() {
                let cls = class_of(fg);
                let style = GetWindowLongW(fg, GWL_STYLE) as u32;
                let captioned = style & WS_CAPTION.0 == WS_CAPTION.0;
                let here = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST).0 as isize == b.hmon;
                let mut rc = RECT::default();
                if here && !is_desktop_class(&cls) && !captioned && GetWindowRect(fg, &mut rc).is_ok() {
                    full = rc.left <= b.mon.left && rc.top <= b.mon.top && rc.right >= b.mon.right && rc.bottom >= b.mon.bottom;
                }
            }
        }
        if full != b.hidden {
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

    fn show_mb(&mut self, bar: usize, kind: Kind, mut mb: MB, stack: Vec<(isize, u32, String)>, at: Option<(i32, i32, f32, HWND)>) {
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
        self.open = Some(Open { kind, bar, ccenter: false, actions: mb.actions, stack, x, y, scale, owner });
        unsafe {
            SetTimer(Some(self.bars[0].hwnd), T_TRACK, 30, None);
        }
        self.sync_pills();
    }

    fn logo_menu(&self) -> MB {
        let mut m = MB::default();
        m.item("Об этом ПК", Action::Do(Cmd::About));
        m.sep();
        m.item("Системные настройки…", Action::Do(Cmd::SysSettings));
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

    fn fg_hwnd(&self) -> Option<HWND> {
        (self.sh.fg != 0 && !self.sh.desktop).then(|| HWND(self.sh.fg as *mut _))
    }

    fn app_menu(&self) -> MB {
        let mut m = MB::default();
        let name = self.sh.app.clone();
        if self.sh.desktop || self.sh.exe == "explorer.exe" {
            m.item("Новое окно Finder", Action::Do(Cmd::NewFinder));
            if self.sh.desktop {
                return m;
            }
            m.sep();
        }
        let zoomed = self.fg_hwnd().map(|h| unsafe { IsZoomed(h).as_bool() }).unwrap_or(false);
        m.item(&format!("Скрыть {name}"), Action::Do(Cmd::Hide));
        m.item("Свернуть", Action::Do(Cmd::Minimize));
        m.item(if zoomed { "Восстановить" } else { "Развернуть" }, Action::Do(Cmd::Maximize));
        m.sep();
        m.item("Закрыть окно", Action::Do(Cmd::CloseWin));
        m.add(&format!("Завершить {name}"), Action::Do(Cmd::Quit), false, true, false, "", false);
        m
    }

    fn window_menu(&self) -> MB {
        let mut m = MB::default();
        let h = self.fg_hwnd();
        let zoomed = h.map(|h| unsafe { IsZoomed(h).as_bool() }).unwrap_or(false);
        let top = h.map(|h| unsafe { GetWindowLongW(h, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0 }).unwrap_or(false);
        m.item("Свернуть", Action::Do(Cmd::Minimize));
        m.item(if zoomed { "Восстановить" } else { "Развернуть" }, Action::Do(Cmd::Maximize));
        if monitors().len() > 1 {
            m.item("Переместить на другой экран", Action::Do(Cmd::MoveScreen));
        }
        m.sep();
        m.add("Поверх всех окон", Action::Do(Cmd::Topmost), top, false, false, "", false);
        m
    }

    fn lang_menu(&self) -> MB {
        let mut m = MB::default();
        for h in layouts() {
            m.add(&lang_name(h), Action::Layout(h), h == self.sh.hkl, false, false, &lang_code(h), false);
        }
        m
    }

    /// Пункты подменю Win32 в наше меню.
    fn win32_mb(&self, hm: isize, back: Option<&str>) -> MB {
        let mut m = MB::default();
        if let Some(t) = back {
            m.item(&format!("‹ {t}"), Action::Back);
            m.sep();
        }
        for e in read_menu(HMENU(hm as *mut _)) {
            if e.sep {
                m.sep();
                continue;
            }
            let (act, sub) = match e.sub {
                Some(s) => (Action::Sub(s, e.text.clone()), true),
                None => (Action::Command(e.id), false),
            };
            m.add(&e.text, if e.disabled { Action::None } else { act }, e.checked, false, e.disabled, &e.hint, sub);
        }
        m
    }

    fn open_win32_top(&mut self, bar: usize, kind: Kind, i: usize, at: Option<(i32, i32, f32, HWND)>) {
        let Source::Win32(hm) = self.sh.source else { return };
        let Some(e) = self.sh.win32.get(i).cloned() else { return };
        let Some(app) = self.fg_hwnd() else { return };
        let top = HMENU(hm as *mut _);
        if !unsafe { IsMenu(top).as_bool() } {
            // меню программы сменилось: перечитаем
            self.sh.fg = 0;
            self.on_foreground();
            return;
        }
        match e.sub {
            Some(sub) => {
                let pos = read_menu_pos(top, &e.text).unwrap_or(i as u32);
                init_menu_popup(app, Some(top), HMENU(sub as *mut _), pos);
                let mb = self.win32_mb(sub, None);
                self.show_mb(bar, kind, mb, vec![(sub, pos, e.text.clone())], at);
            }
            None => {
                if !e.disabled {
                    unsafe {
                        let _ = PostMessageW(Some(app), WM_COMMAND, WPARAM(e.id as usize & 0xFFFF), LPARAM(0));
                    }
                }
            }
        }
    }

    /// Нажатие на пункт полосы.
    fn activate(&mut self, bar: usize, kind: Kind) {
        match kind {
            Kind::Logo => {
                let mb = self.logo_menu();
                self.show_mb(bar, kind, mb, Vec::new(), None);
            }
            Kind::App => {
                let mb = self.app_menu();
                self.show_mb(bar, kind, mb, Vec::new(), None);
            }
            Kind::Lang => {
                let mb = self.lang_menu();
                self.show_mb(bar, kind, mb, Vec::new(), None);
            }
            Kind::More => {
                let shown = self.bars[bar].slots.iter().filter(|s| matches!(s.kind, Kind::Menu(_))).count();
                let mut mb = MB::default();
                for (i, t) in self.sh.tops.iter().enumerate().skip(shown) {
                    mb.add(t, Action::Top(i), false, false, false, "", true);
                }
                self.show_mb(bar, kind, mb, Vec::new(), None);
            }
            Kind::Menu(i) => self.open_top(bar, kind, i, None),
            Kind::Volume | Kind::Control | Kind::Clock => {
                let ck = match kind {
                    Kind::Volume => crate::ccenter::Kind::Volume,
                    Kind::Control => crate::ccenter::Kind::Control,
                    _ => crate::ccenter::Kind::Calendar,
                };
                // тот же клик закрыл панель: не открываем её снова
                if let Some((k, t)) = self.cc_closed {
                    if k == kind && t.elapsed() < Duration::from_millis(350) {
                        self.cc_closed = None;
                        return;
                    }
                }
                let b = &self.bars[bar];
                let Some(sl) = b.slots.iter().find(|s| s.kind == kind) else { return };
                let mut wr = RECT::default();
                unsafe {
                    let _ = GetWindowRect(b.hwnd, &mut wr);
                }
                defer(Deferred::CCenter(ck, wr.left + sl.r.round() as i32, wr.top + b.g.h as i32));
                self.open = Some(Open { kind, bar, ccenter: true, actions: Vec::new(), stack: Vec::new(), x: 0, y: 0, scale: 1.0, owner: b.hwnd });
                unsafe {
                    SetTimer(Some(self.bars[0].hwnd), T_TRACK, 30, None);
                }
                self.sync_pills();
            }
        }
    }

    fn open_top(&mut self, bar: usize, kind: Kind, i: usize, at: Option<(i32, i32, f32, HWND)>) {
        match self.sh.source {
            Source::Win32(_) => self.open_win32_top(bar, kind, i, at),
            Source::Uia => {
                if let Some(u) = &self.uia {
                    let _ = u.tx.send(UReq::Invoke { hwnd: self.sh.fg, idx: i });
                }
                // родное подменю программы откроется само: только мигнуть подсветкой
                self.bars[bar].hl_p.set(1.0);
                self.bars[bar].pressed = None;
                self.bars[bar].need_frame = true;
            }
            _ => {
                let mb = self.window_menu();
                self.show_mb(bar, kind, mb, Vec::new(), at);
            }
        }
    }

    /// Выбор пункта нашего меню (id = индекс + 1) или его закрытие (id = 0).
    fn on_menu(&mut self, id: usize) {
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
        let Some(act) = open.actions.get(id - 1).cloned() else {
            self.close_open();
            return;
        };
        let at = Some((open.x, open.y, open.scale, open.owner));
        let app = self.fg_hwnd();
        match act {
            Action::None => {}
            Action::Command(cmd) => {
                if let Some(h) = app {
                    unsafe {
                        let _ = PostMessageW(Some(h), WM_COMMAND, WPARAM(cmd as usize & 0xFFFF), LPARAM(0));
                    }
                }
            }
            Action::Sub(hm, title) => {
                if let Some(h) = app {
                    let pos = open.stack.last().and_then(|p| read_menu_pos(HMENU(p.0 as *mut _), &title)).unwrap_or(0);
                    init_menu_popup(h, None, HMENU(hm as *mut _), pos);
                }
                let parent = open.stack.last().map(|p| p.2.clone()).unwrap_or_default();
                let mb = self.win32_mb(hm, Some(&parent));
                let mut stack = open.stack.clone();
                stack.push((hm, 0, title));
                self.show_mb(open.bar, open.kind, mb, stack, at);
            }
            Action::Back => {
                let mut stack = open.stack.clone();
                stack.pop();
                if let Some(p) = stack.last().cloned() {
                    let back = if stack.len() >= 2 { Some(stack[stack.len() - 2].2.clone()) } else { None };
                    let mb = self.win32_mb(p.0, back.as_deref());
                    self.show_mb(open.bar, open.kind, mb, stack, at);
                }
            }
            Action::Top(i) => self.open_top(open.bar, open.kind, i, at),
            Action::Layout(hkl) => {
                if let Some(h) = app.or_else(|| Some(unsafe { GetForegroundWindow() })) {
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
        let app = self.fg_hwnd();
        unsafe {
            match c {
                Cmd::About => crate::winlist::launch("ms-settings:about", ""),
                Cmd::SysSettings => crate::winlist::launch("ms-settings:", ""),
                Cmd::TaskMgr => crate::winlist::launch("taskmgr.exe", ""),
                Cmd::NewFinder => crate::winlist::launch("explorer.exe", ""),
                Cmd::Sleep => {
                    let _ = std::thread::Builder::new().name("sleep".into()).spawn(|| {
                        std::thread::sleep(Duration::from_millis(300));
                        sys::SetSuspendState(0, 0, 0);
                    });
                }
                Cmd::AskRestart => self.show_mb(bar, kind, Self::confirm_menu("Перезагрузить компьютер?", "Да, перезагрузить", Cmd::Restart), Vec::new(), at),
                Cmd::AskShutdown => self.show_mb(bar, kind, Self::confirm_menu("Выключить компьютер?", "Да, выключить", Cmd::Shutdown), Vec::new(), at),
                Cmd::AskLogoff => self.show_mb(bar, kind, Self::confirm_menu("Завершить сеанс?", "Да, выйти", Cmd::Logoff), Vec::new(), at),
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
                    let _ = sys::LockWorkStation();
                }
                Cmd::Cancel => {}
                Cmd::Hide => {
                    for h in windows_of(self.sh.pid) {
                        let _ = ShowWindowAsync(h, SW_MINIMIZE);
                    }
                }
                Cmd::Minimize => {
                    if let Some(h) = app {
                        let _ = ShowWindowAsync(h, SW_MINIMIZE);
                    }
                }
                Cmd::Maximize => {
                    if let Some(h) = app {
                        let _ = ShowWindowAsync(h, if IsZoomed(h).as_bool() { SW_RESTORE } else { SW_MAXIMIZE });
                    }
                }
                Cmd::CloseWin => {
                    if let Some(h) = app {
                        let _ = PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0));
                    }
                }
                Cmd::Quit => {
                    // вежливо: WM_CLOSE всем главным окнам программы (несохранённое она спросит сама)
                    for h in windows_of(self.sh.pid) {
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
                // панель закрылась сама (клик мимо, Esc)
                self.cc_closed = Some((okind, Instant::now()));
                self.close_open();
            }
            return;
        }
        if !menu::is_open() {
            // меню уже закрывается или не открылось вовсе (show_ex мог упасть): иначе таймер 30 мс
            // крутился бы вечно, а повторный клик по тому же пункту ничего бы не делал (same_open)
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
                    if matches!(k, Kind::Menu(_)) && self.sh.source == Source::Uia {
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
                let (x, _) = xy();
                let b = &mut self.bars[bi];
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
                if let Some(k) = hit {
                    let b = &mut self.bars[bi];
                    b.pressed = Some(k);
                    b.hl_p.set(1.0);
                    b.hover = Some(k);
                    b.need_frame = true;
                    let same_open = self.open.as_ref().map(|o| o.kind == k && o.bar == bi).unwrap_or(false);
                    if !same_open {
                        self.activate(bi, k);
                    }
                    self.sync_pills();
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                let b = &mut self.bars[bi];
                b.pressed = None;
                b.hl_p.set(0.0);
                b.need_frame = true;
                Some(LRESULT(0))
            }
            WM_RBUTTONUP => Some(LRESULT(0)),
            WM_MOUSEWHEEL => {
                let delta = ((wp.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
                let (sx, _) = xy();
                let mut wr = RECT::default();
                unsafe {
                    let _ = GetWindowRect(hwnd, &mut wr);
                }
                if self.bars[bi].hit(sx - wr.left as f32) == Some(Kind::Volume) && delta != 0 {
                    let steps = (delta.abs() / 120).max(1);
                    defer(Deferred::Nudge(delta.signum() * 2 * steps));
                }
                Some(LRESULT(0))
            }
            WM_MOUSEACTIVATE => Some(LRESULT(MA_NOACTIVATE as isize)),
            WM_APP_MENU => {
                self.on_menu(wp.0);
                Some(LRESULT(0))
            }
            WM_APP_FG => {
                self.on_foreground();
                Some(LRESULT(0))
            }
            WM_APP_UIA => {
                self.uia_results();
                Some(LRESULT(0))
            }
            crate::audio::WM_APP_VOLUME => {
                if let Some(a) = &self.audio {
                    let v = a.volume();
                    if v != self.sh.vol {
                        let changed_icon = vol_glyph(v) != vol_glyph(self.sh.vol);
                        self.sh.vol = v;
                        if changed_icon {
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
                    ABN_FULLSCREENAPP => {
                        let fg = unsafe { GetForegroundWindow() };
                        let root = if fg.0.is_null() { fg } else { unsafe { GetAncestor(fg, GA_ROOT) } };
                        for i in 0..self.bars.len() {
                            self.check_fullscreen(i, root);
                        }
                    }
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
                        if self.bars.iter().any(|b| !b.hidden) {
                            self.update_lang();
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
                        if self.sh.source == Source::Pending {
                            // UI Automation молчит: общее меню, ответ ещё может прийти и заменить его
                            self.sh.source = Source::Generic;
                            self.sh.tops = vec!["Окно".into()];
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

/// Позиция пункта по тексту (для WM_INITMENUPOPUP).
fn read_menu_pos(hm: HMENU, text: &str) -> Option<u32> {
    unsafe {
        let n = GetMenuItemCount(Some(hm));
        for i in 0..n.max(0).min(200) {
            let mut buf = [0u16; 260];
            let mut mii = MENUITEMINFOW { cbSize: std::mem::size_of::<MENUITEMINFOW>() as u32, fMask: MIIM_STRING, dwTypeData: PWSTR(buf.as_mut_ptr()), cch: 259, ..Default::default() };
            if GetMenuItemInfoW(hm, i as u32, true, &mut mii).is_ok() {
                let len = (mii.cch as usize).min(259);
                if split_menu_text(&String::from_utf16_lossy(&buf[..len])).0 == text {
                    return Some(i as u32);
                }
            }
        }
    }
    None
}

fn vol_glyph(v: (f32, bool)) -> char {
    let (lvl, mute) = v;
    if mute || lvl <= 0.005 {
        G_MUTE
    } else if lvl < 0.05 {
        G_VOL0
    } else if lvl < 0.34 {
        G_VOL1
    } else if lvl < 0.67 {
        G_VOL2
    } else {
        G_VOL3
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
        let h = (BAR_H * s).round().max(8.0) as u32;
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
                slots: Vec::new(),
                hover: None,
                pressed: None,
                pill: None,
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
        self.need_frame || self.backdrop_fresh || !self.hl_l.settled() || !self.hl_r.settled() || !self.hl_a.settled() || !self.hl_p.settled()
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
        let mut slots = Vec::new();
        // слева
        let mut x = 8.0 * s;
        slots.push(Slot { kind: Kind::Logo, l: x, r: x + 30.0 * s });
        x += 30.0 * s + 2.0 * s;
        let left_limit = cx - HOLE_HALF * s;
        let name_w = self.measure(&sh.app, &self.fonts.bold).min(220.0 * s);
        let r = (x + name_w + 2.0 * pad).min(left_limit);
        if r > x + 2.0 * pad {
            slots.push(Slot { kind: Kind::App, l: x, r });
            x = r;
        }
        let more_w = 28.0 * s;
        for (i, t) in sh.tops.iter().enumerate() {
            let tw = self.measure(t, &self.fonts.text).min(200.0 * s) + 2.0 * pad;
            let last = i + 1 == sh.tops.len();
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
        // справа налево: часы, центр управления, громкость, язык
        let right_limit = cx + HOLE_HALF * s;
        let mut x = w - 8.0 * s;
        let clock_w = self.measure(&sh.clock, &self.fonts.text) + 2.0 * pad;
        let mut push_r = |kind: Kind, wd: f32, x: &mut f32| {
            if *x - wd >= right_limit {
                slots.push(Slot { kind, l: *x - wd, r: *x });
                *x -= wd + 2.0 * s;
            }
        };
        push_r(Kind::Clock, clock_w, &mut x);
        push_r(Kind::Control, 32.0 * s, &mut x);
        push_r(Kind::Volume, 32.0 * s, &mut x);
        if !sh.lang.is_empty() {
            let lw = (self.measure(&sh.lang, &self.fonts.lang) + 8.0 * s).max(18.0 * s) + 14.0 * s;
            push_r(Kind::Lang, lw, &mut x);
        }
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
                self.pill = None;
                self.hl_a.set(0.0);
            }
        }
    }

    fn hit(&self, x: f32) -> Option<Kind> {
        self.slots.iter().find(|s| x >= s.l && x < s.r).map(|s| s.kind)
    }

    fn set_pill(&mut self, t: Option<Kind>) {
        if t == self.pill {
            return;
        }
        match t.and_then(|k| self.slots.iter().find(|s| s.kind == k).copied()) {
            Some(sl) => {
                if self.pill.is_none() && self.hl_a.value < 0.05 {
                    self.hl_l.snap(sl.l);
                    self.hl_r.snap(sl.r);
                } else {
                    self.hl_l.set(sl.l);
                    self.hl_r.set(sl.r);
                }
                self.hl_a.set(1.0);
                self.pill = Some(sl.kind);
            }
            None => {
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

            // подсветка пункта: мягкая пилюля на пружинах
            let a = self.hl_a.value.clamp(0.0, 1.0);
            if a > 0.003 {
                let p = self.hl_p.value.clamp(0.0, 1.0);
                let opened = open.is_some() && open == self.pill;
                let inset = 3.5 * s + 0.6 * s * p;
                let (l, r) = (self.hl_l.value + 0.8 * s * p, self.hl_r.value - 0.8 * s * p);
                let alpha = (0.15 + 0.08 * p + if opened { 0.07 } else { 0.0 }) * a;
                let rad = (h - 2.0 * inset) / 2.0;
                self.fill_rr(rect(l, inset, r.max(l + 1.0), h - inset), rad, color(1.0, 1.0, 1.0, alpha));
            }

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
                    Kind::App => self.draw_text(&sh.app, &self.fonts.bold, rect(l + 6.0 * s, 0.0, r - 6.0 * s, h), white),
                    Kind::Menu(i) => {
                        if let Some(t) = sh.tops.get(i) {
                            self.draw_text(t, &self.fonts.text, rect(l + 4.0 * s, 0.0, r - 4.0 * s, h), color(1.0, 1.0, 1.0, 0.92));
                        }
                    }
                    Kind::More => self.draw_text(&G_MORE.to_string(), &self.fonts.icon, rect(l, 0.0, r, h), color(1.0, 1.0, 1.0, 0.9)),
                    Kind::Clock => self.draw_text(&sh.clock, &self.fonts.text, rect(l, 0.0, r, h), white),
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
    use windows::core::{GUID, HSTRING};
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Imaging::*;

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
        let e = |sep: bool| Entry { text: if sep { String::new() } else { "x".into() }, hint: String::new(), id: 1, sub: None, disabled: false, checked: false, sep };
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
            assert_eq!(read_menu_pos(top, "Справка"), Some(1));
            let _ = DestroyMenu(top);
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
                sh.app = app.into();
                sh.tops = tops.iter().map(|t| t.to_string()).collect();
                b.layout(&sh);
                // ничего не заходит в зону под чёлкой
                let cx = w as f32 / 2.0;
                for sl in &b.slots {
                    assert!(sl.r <= cx - HOLE_HALF * s + 0.5 || sl.l >= cx + HOLE_HALF * s - 0.5, "пункт {:?} под чёлкой", sl.kind);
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
                let uia: Vec<String> = if win32.is_empty() && !UIA_SKIP.contains(&file.as_str()) {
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

    /// Длинное меню не залезает под чёлку: лишнее уходит в «ещё».
    #[test]
    fn menubar_overflow_goes_to_more() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let hinst: HINSTANCE = GetModuleHandleW(None).expect("module").into();
            assert!(register_class(hinst));
            let mon = RECT { left: 0, top: 0, right: 1000, bottom: 600 };
            let mut b = Bar::new(hinst, 0, mon, 1.0, 1.0, 1000, false).expect("полоса");
            let mut sh = Shared::new();
            sh.app = "Очень длинное имя программы".into();
            sh.tops = (0..20).map(|i| format!("Пункт {i}")).collect();
            b.layout(&sh);
            assert!(b.slots.iter().any(|s| s.kind == Kind::More));
            let lim = 500.0 - HOLE_HALF;
            assert!(b.slots.iter().filter(|s| s.l < 500.0).all(|s| s.r <= lim + 0.5));
            let _ = DestroyWindow(b.hwnd);
        }
    }
}
