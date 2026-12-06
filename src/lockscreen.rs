//! Переход к системному экрану блокировки и обратно.

use std::cell::RefCell;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows::core::{w, Error, PCWSTR, PWSTR, Result};
use windows::Win32::Foundation::*;
use windows::Win32::Globalization::GetDateFormatEx;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectComposition::IDCompositionEffectGroup;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::DXGI_PRESENT;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_FILENAME, SND_NODEFAULT};
use windows::Win32::Security::Authentication::Identity::{GetUserNameExW, NameDisplay, NameSamCompatible};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_USER};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::System::RemoteDesktop::*;
use windows::Win32::System::Shutdown::LockWorkStation;
use windows::Win32::System::SystemInformation::{GetLocalTime, GetSystemTimeAsFileTime};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::SHCreateMemStream;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_numerics::{Matrix3x2, Vector2};

use crate::gfx::{color, rect, Gfx};

pub const ENABLED: &str = "lockscreen";
pub const LOCK_SOUNDS: &str = "lock_sounds";
pub const STARTUP_SOUND: &str = "startup_sound";

const CONTROL_CLASS: PCWSTR = w!("AquaShellLockSession");
const OVERLAY_CLASS: PCWSTR = w!("AquaShellLockOverlay");
const HOTKEY: i32 = 1;
const WAKE_TIMER: usize = 1;
const SHOW_TIME: Duration = Duration::from_millis(350);
const HIDE_TIME: Duration = Duration::from_millis(450);
const LOCK_DELAY: Duration = Duration::from_secs(1);
const LOCK_TIMEOUT: Duration = Duration::from_secs(10);
const PREVIEW_TIME: Duration = Duration::from_secs(3);
fn sounds_dir() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()).join("Music").join("MacSounds")
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    static EVENTS: RefCell<Vec<Event>> = const { RefCell::new(Vec::new()) };
}

#[derive(Clone, Copy)]
enum Event {
    Request,
    Preview,
    Locked,
    Unlocked,
    Cancel(HWND),
    Wake,
}

fn enqueue(event: Event) {
    EVENTS.with(|events| events.borrow_mut().push(event));
}

/// Экран блокировки сейчас на экране: чёлка и док не должны подниматься поверх него.
static SHOWING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn is_showing() -> bool {
    SHOWING.load(std::sync::atomic::Ordering::Relaxed)
}

fn set_showing(on: bool) {
    SHOWING.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub fn request_lock() {
    enqueue(Event::Request);
}

pub fn preview() {
    enqueue(Event::Preview);
}

pub fn start(hinst: HINSTANCE) {
    play_startup();
    let state = State::new(hinst);
    STATE.with(|slot| *slot.borrow_mut() = Some(state));
}

pub fn shutdown() {
    let state = STATE.with(|slot| slot.borrow_mut().take());
    drop(state);
    set_showing(false);
}

pub fn wants_frames() -> bool {
    EVENTS.with(|events| !events.borrow().is_empty())
        || STATE.with(|slot| slot.borrow().as_ref().and_then(|s| s.overlay.as_ref()).is_some_and(|o| o.animation.is_some()))
}

// Обработчики окон только ставят события в очередь: показ, фокус и DestroyWindow могут
// синхронно вызвать оконную процедуру во время работы с состоянием.
pub fn update() {
    let events = EVENTS.with(|slot| std::mem::take(&mut *slot.borrow_mut()));
    STATE.with(|slot| {
        if let Some(state) = slot.borrow_mut().as_mut() {
            for event in events {
                state.handle(event);
            }
            state.update();
            set_showing(state.overlay.is_some());
        }
    });
}

struct LockRequest {
    lock_at: Option<Instant>,
    expires_at: Instant,
    played: bool,
}

struct State {
    hwnd: HWND,
    hinst: HINSTANCE,
    session_notifications: bool,
    overlay_class: bool,
    hotkey_registered: bool,
    locked: bool,
    request: Option<LockRequest>,
    overlay: Option<Overlay>,
    wake_at: Option<Instant>,
}

impl State {
    fn new(hinst: HINSTANCE) -> Self {
        unsafe {
            let overlay_class = register_class(hinst, OVERLAY_CLASS, Some(overlay_proc));
            let hwnd = if register_class(hinst, CONTROL_CLASS, Some(control_proc)) {
                // Обычное скрытое окно получает события сеанса и горячую клавишу.
                CreateWindowExW(WS_EX_TOOLWINDOW, CONTROL_CLASS, w!(""), WS_POPUP, 0, 0, 0, 0, None, None, Some(hinst), None)
                    .unwrap_or_default()
            } else {
                HWND::default()
            };
            let session_notifications = register_session(hwnd);
            // Ctrl+Win+Q как на Mac (Ctrl+Cmd+Q); в Windows 11 его часто занимает «Быстрая помощь»,
            // тогда запасное Ctrl+Alt+Q.
            let hotkey_registered = !hwnd.is_invalid()
                && (RegisterHotKey(Some(hwnd), HOTKEY, MOD_CONTROL | MOD_WIN | MOD_NOREPEAT, u32::from(b'Q')).is_ok()
                    || RegisterHotKey(Some(hwnd), HOTKEY, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, u32::from(b'Q')).is_ok());
            if !hotkey_registered {
                crate::log("экран блокировки: не удалось зарегистрировать Ctrl+Win+Q и Ctrl+Alt+Q");
            }
            if !overlay_class {
                crate::log("экран блокировки: не удалось зарегистрировать класс оверлея");
            }
            Self {
                hwnd, hinst, session_notifications, overlay_class, hotkey_registered, locked: false,
                request: None, overlay: None, wake_at: None,
            }
        }
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::Request => self.request_lock(),
            Event::Preview if !self.locked && self.request.is_none() => {
                if self.show(true) {
                    if let Some(overlay) = &mut self.overlay {
                        overlay.preview_until = Some(Instant::now() + PREVIEW_TIME);
                    }
                }
            }
            Event::Locked => self.session_locked(),
            Event::Unlocked => {
                self.locked = false;
                self.request = None;
                play_lock_sound("unlock.wav");
                self.close_overlay();
            }
            Event::Cancel(hwnd) if self.overlay.as_ref().is_some_and(|o| o.contains(hwnd)) => {
                if self.request.as_ref().is_some_and(|r| r.lock_at.is_some()) {
                    self.request = None;
                }
                self.close_overlay();
            }
            Event::Wake => self.set_wake(None),
            _ => {}
        }
    }

    fn request_lock(&mut self) {
        if self.locked || self.request.is_some() {
            return;
        }
        if !self.session_notifications && !self.hwnd.is_invalid() {
            self.session_notifications = register_session(self.hwnd);
        }
        if !enabled(ENABLED) || !self.session_notifications || !self.show(true) {
            self.overlay = None;
            if !self.session_notifications {
                play_lock_sound("lock.wav");
            }
            lock_workstation();
            return;
        }
        let shown = Instant::now();
        self.request = Some(LockRequest {
            lock_at: Some(shown + LOCK_DELAY),
            expires_at: shown + LOCK_TIMEOUT,
            played: false,
        });
        self.set_wake(Some(shown + LOCK_DELAY));
        if let Some(request) = &mut self.request {
            request.played = play_lock_sound("lock.wav");
        }
    }

    fn session_locked(&mut self) {
        if self.locked {
            return;
        }
        self.locked = true;
        let played = self.request.take().is_some_and(|request| request.played);
        if !played {
            play_lock_sound("lock.wav");
        }
        if !enabled(ENABLED) {
            self.overlay = None;
        } else if let Some(overlay) = &mut self.overlay {
            overlay.preview_until = None;
            overlay.animate_to(1.0, Duration::ZERO);
        } else {
            self.show(false);
        }
    }

    fn show(&mut self, activate: bool) -> bool {
        if !self.overlay_class {
            return false;
        }
        // Сохраняем прежний фокус перед созданием нового комплекта окон.
        self.overlay = None;
        self.overlay = match Overlay::show(self.hinst, activate) {
            Ok(overlay) => Some(overlay),
            Err(error) => {
                crate::log(&format!("экран блокировки: ошибка оверлея ({:#x})", error.code().0));
                None
            }
        };
        set_showing(self.overlay.is_some());
        self.overlay.is_some()
    }

    fn close_overlay(&mut self) {
        if let Some(overlay) = &mut self.overlay {
            overlay.preview_until = None;
            overlay.animate_to(0.0, HIDE_TIME);
        }
    }

    fn update(&mut self) {
        let now = Instant::now();
        if let Some(request) = &mut self.request {
            if now >= request.expires_at {
                self.request = None;
                self.overlay = None;
            } else if request.lock_at.is_some_and(|at| now >= at) {
                request.lock_at = None;
                if !lock_workstation() {
                    self.request = None;
                    self.close_overlay();
                }
            }
        }
        if let Some(overlay) = &mut self.overlay {
            if overlay.preview_until.is_some_and(|at| now >= at) {
                overlay.preview_until = None;
                overlay.animate_to(0.0, HIDE_TIME);
            }
            match overlay.update(now) {
                Ok(true) => {}
                Ok(false) => self.overlay = None,
                Err(error) => {
                    crate::log(&format!("экран блокировки: ошибка отрисовки ({:#x})", error.code().0));
                    self.overlay = None;
                }
            }
        }
        let request_wake = self.request.as_ref().map(|r| r.lock_at.unwrap_or(r.expires_at));
        let preview_wake = self.overlay.as_ref().and_then(|o| o.preview_until);
        self.set_wake(request_wake.into_iter().chain(preview_wake).min());
    }

    fn set_wake(&mut self, at: Option<Instant>) {
        if self.wake_at == at {
            return;
        }
        unsafe {
            if self.wake_at.take().is_some() {
                let _ = KillTimer(Some(self.hwnd), WAKE_TIMER);
            }
            if let Some(at) = at {
                let wait = at.saturating_duration_since(Instant::now());
                let delay = wait.as_nanos().div_ceil(1_000_000).max(1) as u32;
                if !self.hwnd.is_invalid() && SetTimer(Some(self.hwnd), WAKE_TIMER, delay, None) != 0 {
                    self.wake_at = Some(at);
                } else {
                    crate::log("экран блокировки: не удалось запустить таймер");
                    self.overlay = None;
                    if self.request.take().is_some_and(|r| r.lock_at.is_some()) {
                        lock_workstation();
                    }
                }
            }
        }
    }
}

impl Drop for State {
    fn drop(&mut self) {
        self.overlay = None;
        if !self.hwnd.is_invalid() {
            unsafe {
                if self.session_notifications {
                    let _ = WTSUnRegisterSessionNotification(self.hwnd);
                }
                if self.hotkey_registered {
                    let _ = UnregisterHotKey(Some(self.hwnd), HOTKEY);
                }
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

fn register_session(hwnd: HWND) -> bool {
    if !hwnd.is_invalid() && unsafe { WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) }.is_ok() {
        return true;
    }
    crate::log("экран блокировки: уведомления о сеансе недоступны");
    false
}

fn lock_workstation() -> bool {
    if let Err(error) = unsafe { LockWorkStation() } {
        crate::log(&format!("экран блокировки: LockWorkStation ({:#x})", error.code().0));
        return false;
    }
    true
}

unsafe fn register_class(hinst: HINSTANCE, class: PCWSTR, proc: WNDPROC) -> bool {
    let wc = WNDCLASSW {
        lpfnWndProc: proc,
        hInstance: hinst,
        hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
        lpszClassName: class,
        ..Default::default()
    };
    RegisterClassW(&wc) != 0
}

unsafe extern "system" fn control_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_HOTKEY if wp.0 == HOTKEY as usize => enqueue(Event::Request),
        WM_WTSSESSION_CHANGE if wp.0 == WTS_SESSION_LOCK as usize => enqueue(Event::Locked),
        WM_WTSSESSION_CHANGE if wp.0 == WTS_SESSION_UNLOCK as usize => enqueue(Event::Unlocked),
        WM_TIMER if wp.0 == WAKE_TIMER => enqueue(Event::Wake),
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    LRESULT(0)
}

unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_KEYDOWN if wp.0 == VK_ESCAPE.0 as usize => enqueue(Event::Cancel(hwnd)),
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN | WM_CLOSE => enqueue(Event::Cancel(hwnd)),
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            BeginPaint(hwnd, &mut ps);
            let _ = EndPaint(hwnd, &ps);
        }
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    LRESULT(0)
}

fn enabled(key: &str) -> bool {
    crate::setting(key).as_deref() != Some("0")
}

fn play_lock_sound(name: &str) -> bool {
    enabled(LOCK_SOUNDS) && play_sound(&sounds_dir().join(name))
}

fn play_sound(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    let path = windows::core::HSTRING::from(path.as_os_str());
    unsafe { PlaySoundW(&path, None, SND_ASYNC | SND_FILENAME | SND_NODEFAULT).as_bool() }
}

fn play_startup() {
    if !enabled(STARTUP_SOUND) {
        return;
    }
    let path = sounds_dir().join("startup.wav");
    if !path.is_file() {
        return;
    }
    let Some(session) = session_info() else { return };
    // Время WTS выражено в интервалах по 100 нс. Время входа отличает новый вход
    // от перезапуска AquaShell и от повторного использования номера сеанса Windows.
    let now = unsafe { GetSystemTimeAsFileTime() };
    let now = (i64::from(now.dwHighDateTime) << 32) | i64::from(now.dwLowDateTime);
    let age = now.saturating_sub(session.LogonTime);
    if session.LogonTime <= 0 || !(0..3 * 60 * 10_000_000).contains(&age) {
        return;
    }
    let temp = std::env::var_os("TEMP").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let marker = temp.join(format!("AquaShell-startup-{}-{}.flag", session.SessionId, session.LogonTime));
    if let Ok(file) = OpenOptions::new().write(true).create_new(true).open(&marker) {
        drop(file);
        if !play_sound(&path) {
            let _ = fs::remove_file(marker);
        }
    }
}

fn session_info() -> Option<WTSINFOW> {
    unsafe {
        let mut buf = PWSTR::null();
        let mut bytes = 0;
        WTSQuerySessionInformationW(None, WTS_CURRENT_SESSION, WTSSessionInfo, &mut buf, &mut bytes).ok()?;
        let result = (!buf.is_null() && bytes as usize >= std::mem::size_of::<WTSINFOW>())
            .then(|| buf.0.cast::<WTSINFOW>().read_unaligned());
        WTSFreeMemory(buf.0.cast());
        result
    }
}

struct Clock {
    date: Vec<u16>,
    time: Vec<u16>,
}

impl Clock {
    fn now() -> Self {
        unsafe {
            let now = GetLocalTime();
            let mut date = [0u16; 96];
            let len = GetDateFormatEx(w!("ru-RU"), Default::default(), Some(&now), w!("dddd, d MMMM"), Some(&mut date), PCWSTR::null());
            let date = String::from_utf16_lossy(&date[..len.saturating_sub(1).max(0) as usize])
                .to_lowercase().encode_utf16().collect();
            let time = format!("{:02}:{:02}", now.wHour, now.wMinute).encode_utf16().collect();
            Self { date, time }
        }
    }
}

struct Account {
    name: Vec<u16>,
    initial: Vec<u16>,
    picture: Option<IWICBitmap>,
}

impl Account {
    fn load(wic: Option<&IWICImagingFactory>) -> Self {
        let username = |format| {
            let mut buf = [0u16; 256];
            let mut len = buf.len() as u32;
            let result = unsafe { GetUserNameExW(format, Some(PWSTR(buf.as_mut_ptr())), &mut len) };
            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            (result != 0 && end > 0).then(|| String::from_utf16_lossy(&buf[..end]))
        };
        let name = username(NameDisplay)
            .or_else(|| username(NameSamCompatible).map(|name| name.rsplit('\\').next().unwrap_or(&name).to_owned()))
            .or_else(|| std::env::var("USERNAME").ok())
            .unwrap_or_else(|| "Пользователь".into());
        let initial = name.trim_start().chars().next().unwrap_or('П').to_uppercase()
            .collect::<String>().encode_utf16().collect();
        Self { name: name.encode_utf16().collect(), initial, picture: wic.and_then(account_picture) }
    }
}

fn wallpaper() -> Option<PathBuf> {
    let mut buf = [0u16; 260];
    unsafe {
        SystemParametersInfoW(SPI_GETDESKWALLPAPER, buf.len() as u32, Some(buf.as_mut_ptr().cast()), Default::default()).ok()?;
    }
    let len = buf.iter().position(|&x| x == 0).unwrap_or(buf.len());
    (len > 0).then(|| PathBuf::from(OsString::from_wide(&buf[..len])))
}

fn load_picture(wic: &IWICImagingFactory, path: &Path) -> Result<IWICBitmap> {
    let path = windows::core::HSTRING::from(path.as_os_str());
    unsafe {
        let decoder = wic.CreateDecoderFromFilename(&path, None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)?;
        decode_frame(wic, &decoder.GetFrame(0)?)
    }
}

unsafe fn decode_frame(wic: &IWICImagingFactory, frame: &IWICBitmapFrameDecode) -> Result<IWICBitmap> {
    let converter = wic.CreateFormatConverter()?;
    converter.Initialize(frame, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;
    wic.CreateBitmapFromSource(&converter, WICBitmapCacheOnLoad)
}

fn account_picture(wic: &IWICImagingFactory) -> Option<IWICBitmap> {
    if let Some(dir) = std::env::var_os("APPDATA").map(|root| PathBuf::from(root).join(r"Microsoft\Windows\AccountPictures")) {
        let mut files: Vec<_> = fs::read_dir(dir).into_iter().flatten().flatten()
            .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path())))
            .collect();
        files.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
        for (_, path) in files {
            let ext = path.extension().and_then(|ext| ext.to_str()).unwrap_or_default().to_ascii_lowercase();
            let picture = match ext.as_str() {
                "png" | "jpg" | "jpeg" | "bmp" | "gif" => load_picture(wic, &path).ok(),
                "accountpicture-ms" => load_account_container(wic, &path),
                _ => None,
            };
            if picture.is_some() {
                return picture;
            }
        }
    }
    // Windows хранит готовые JPEG текущей учётной записи также в общедоступном профиле.
    if let Some((root, sid)) = std::env::var_os("PUBLIC").zip(user_sid()) {
        let dir = PathBuf::from(root).join("AccountPictures").join(sid);
        if let Some(picture) = ["Image448.jpg", "Image240.jpg", "Image192.jpg", "Image96.jpg"].into_iter()
            .find_map(|name| load_picture(wic, &dir.join(name)).ok())
        {
            return Some(picture);
        }
    }
    let root = std::env::var_os("ProgramData").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    let dir = root.join(r"Microsoft\User Account Pictures");
    ["user.png", "user-192.png", "user.bmp"].into_iter().find_map(|name| load_picture(wic, &dir.join(name)).ok())
}

fn load_account_container(wic: &IWICImagingFactory, path: &Path) -> Option<IWICBitmap> {
    use std::io::Read;
    let mut bytes = Vec::new();
    fs::File::open(path).ok()?.take(16 * 1024 * 1024).read_to_end(&mut bytes).ok()?;
    // Файл .accountpicture-ms содержит JPEG нескольких размеров. WIC читает
    // изображение с его заголовка до конца JPEG внутри файла.
    unsafe {
        let mut best = None;
        for (offset, _) in bytes.windows(3).enumerate().filter(|(_, b)| *b == [0xff, 0xd8, 0xff]).take(8) {
            let Some(stream) = SHCreateMemStream(Some(&bytes[offset..])) else { continue };
            let Ok(decoder) = wic.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand) else { continue };
            let Ok(frame) = decoder.GetFrame(0) else { continue };
            let (mut w, mut h) = (0, 0);
            if frame.GetSize(&mut w, &mut h).is_ok() && w > 0 && h > 0 && w <= 4096 && h <= 4096 {
                let area = w * h;
                if best.as_ref().is_none_or(|(largest, _)| area > *largest) {
                    if let Ok(picture) = decode_frame(wic, &frame) {
                        best = Some((area, picture));
                    }
                }
            }
        }
        best.map(|(_, picture)| picture)
    }
}

fn user_sid() -> Option<String> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), windows::Win32::Security::TOKEN_QUERY, &mut token).ok()?;
        // TOKEN_USER с SID помещается в буфер с выравниванием указателя.
        let mut buffer = [0usize; 32];
        let mut size = 0;
        let result = GetTokenInformation(token, TokenUser, Some(buffer.as_mut_ptr().cast()), std::mem::size_of_val(&buffer) as u32, &mut size);
        let _ = CloseHandle(token);
        result.ok()?;
        let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
        let mut sid = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut sid).ok()?;
        let text = sid.to_string().ok();
        let _ = LocalFree(Some(HLOCAL(sid.0.cast())));
        text
    }
}

struct Transition {
    start: Instant,
    duration: Duration,
    from: f32,
    to: f32,
}

struct Overlay {
    windows: Vec<MonitorWindow>,
    previous_focus: HWND,
    account: Account,
    clock: Clock,
    amount: f32,
    animation: Option<Transition>,
    preview_until: Option<Instant>,
}

impl Overlay {
    fn show(hinst: HINSTANCE, activate: bool) -> Result<Self> {
        unsafe {
            let previous_focus = if activate { GetForegroundWindow() } else { HWND::default() };
            let focus_monitor = MonitorFromWindow(previous_focus, MONITOR_DEFAULTTOPRIMARY);
            let wic: Option<IWICImagingFactory> = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok();
            let wallpaper = wic.as_ref().and_then(|wic| load_picture(wic, &wallpaper()?).ok());
            let account = Account::load(wic.as_ref());
            let clock = Clock::now();
            let amount = if activate { 0.0 } else { 1.0 };
            let mut windows = Vec::new();
            let mut focus = None;
            for (monitor, bounds, _) in crate::island::monitors() {
                let window = MonitorWindow::new(hinst, bounds, wallpaper.as_ref(), account.picture.as_ref())?;
                window.draw(&clock, &account, amount)?;
                if monitor == focus_monitor.0 as isize {
                    focus = Some(window.hwnd);
                }
                windows.push(window);
            }
            let first = windows.first().ok_or_else(|| Error::from(E_FAIL))?.hwnd;
            for window in &windows {
                SetWindowPos(window.hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW)?;
            }
            if activate {
                let _ = SetForegroundWindow(focus.unwrap_or(first));
            }
            let mut overlay = Self { windows, previous_focus, account, clock, amount, animation: None, preview_until: None };
            if activate {
                overlay.animate_to(1.0, SHOW_TIME);
            }
            Ok(overlay)
        }
    }

    fn contains(&self, hwnd: HWND) -> bool {
        self.windows.iter().any(|window| window.hwnd == hwnd)
    }

    fn animate_to(&mut self, to: f32, duration: Duration) {
        if self.animation.as_ref().is_some_and(|a| a.to == to && !duration.is_zero()) {
            return;
        }
        self.clock = Clock::now();
        self.animation = Some(Transition { start: Instant::now(), duration, from: self.amount, to });
    }

    fn update(&mut self, now: Instant) -> Result<bool> {
        let Some(animation) = &self.animation else { return Ok(true) };
        let fraction = if animation.duration.is_zero() {
            1.0
        } else {
            (now.saturating_duration_since(animation.start).as_secs_f32() / animation.duration.as_secs_f32()).min(1.0)
        };
        if fraction >= 1.0 && animation.to == 0.0 {
            return Ok(false);
        }
        let amount = crate::anim::lerp(animation.from, animation.to, fraction * fraction * (3.0 - 2.0 * fraction));
        if amount != self.amount || animation.duration.is_zero() {
            for window in &self.windows {
                window.draw(&self.clock, &self.account, amount)?;
            }
            self.amount = amount;
        }
        if fraction >= 1.0 {
            self.animation = None;
        }
        Ok(true)
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        unsafe {
            let restore_focus = !self.previous_focus.is_invalid() && self.contains(GetForegroundWindow());
            self.windows.clear();
            if restore_focus && IsWindow(Some(self.previous_focus)).as_bool() {
                let _ = SetForegroundWindow(self.previous_focus);
            }
        }
    }
}

struct MonitorWindow {
    hwnd: HWND,
    gfx: Gfx,
    opacity: IDCompositionEffectGroup,
    brush: ID2D1SolidColorBrush,
    sharp: Option<ID2D1Bitmap1>,
    blurred: Option<ID2D1Bitmap1>,
    desktop: D2D1_COLOR_F,
    avatar: Option<ID2D1BitmapBrush1>,
    avatar_circle: D2D1_ELLIPSE,
    scale: f32,
    date_format: IDWriteTextFormat,
    time_format: IDWriteTextFormat,
    name_format: IDWriteTextFormat,
    hint_format: IDWriteTextFormat,
    initial_format: IDWriteTextFormat,
    hint: Vec<u16>,
}

impl MonitorWindow {
    unsafe fn new(hinst: HINSTANCE, bounds: RECT, wallpaper: Option<&IWICBitmap>, avatar: Option<&IWICBitmap>) -> Result<Self> {
        let (width, height) = (bounds.right - bounds.left, bounds.bottom - bounds.top);
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP, OVERLAY_CLASS, w!("Экран блокировки"),
            WS_POPUP, bounds.left, bounds.top, width, height, None, None, Some(hinst), None,
        )?;
        let result = Self::create_graphics(hwnd, width as u32, height as u32, wallpaper, avatar);
        if result.is_err() {
            let _ = DestroyWindow(hwnd);
        }
        result
    }

    unsafe fn create_graphics(hwnd: HWND, w: u32, h: u32, wallpaper: Option<&IWICBitmap>, avatar: Option<&IWICBitmap>) -> Result<Self> {
        let gfx = Gfx::new(hwnd, w, h)?;
        let d = &gfx.d2d;
        let opacity = gfx.dcomp.CreateEffectGroup()?;
        gfx.visual.SetEffect(&opacity)?;
        let brush = d.CreateSolidColorBrush(&color(1.0, 1.0, 1.0, 1.0), None)?;
        let scale = (GetDpiForWindow(hwnd) as f32 / 96.0).max(0.5).min(w as f32 / 350.0).min(h as f32 / 460.0);
        let desktop = GetSysColor(COLOR_DESKTOP);
        let channel = |shift: u32| ((desktop >> shift) & 255) as f32 / 255.0;
        let desktop = color(channel(0), channel(8), channel(16), 1.0);
        let sharp = wallpaper.and_then(|bmp| d.CreateBitmapFromWicBitmap(bmp, Some(&bitmap_properties(D2D1_BITMAP_OPTIONS_NONE))).ok());
        let blurred = sharp.as_ref().and_then(|bitmap| {
            match blur_wallpaper(&gfx, bitmap, desktop) {
                Ok(blurred) => Some(blurred),
                Err(error) => {
                    crate::log(&format!("экран блокировки: размытие недоступно ({:#x})", error.code().0));
                    None
                }
            }
        });

        let bottom = h as f32 - (h as f32 * 0.10).clamp(32.0 * scale, 105.0 * scale);
        let radius = 33.0 * scale;
        let center = Vector2 { x: w as f32 / 2.0, y: bottom - 105.0 * scale };
        let avatar_circle = D2D1_ELLIPSE { point: center, radiusX: radius, radiusY: radius };
        let avatar = avatar.and_then(|bitmap| avatar_brush(d, bitmap, avatar_circle).ok());
        let format = |family, weight, size: f32| {
            crate::ccenter::text_format(&gfx.dwrite, family, weight, size * scale, DWRITE_TEXT_ALIGNMENT_CENTER)
        };
        let display = w!("Segoe UI Variable Display");
        let text = w!("Segoe UI Variable Text");
        let date_format = format(display, DWRITE_FONT_WEIGHT_MEDIUM, 24.0)?;
        let time_format = format(display, DWRITE_FONT_WEIGHT_LIGHT, 126.0)?;
        let name_format = format(text, DWRITE_FONT_WEIGHT_SEMI_BOLD, 16.0)?;
        let hint_format = format(text, DWRITE_FONT_WEIGHT_NORMAL, 13.0)?;
        let initial_format = format(display, DWRITE_FONT_WEIGHT_MEDIUM, 31.0)?;
        let hint = "Введите пароль".encode_utf16().collect();
        Ok(Self {
            hwnd, gfx, opacity, brush, sharp, blurred, desktop, avatar, avatar_circle, scale,
            date_format, time_format, name_format, hint_format, initial_format, hint,
        })
    }

    fn draw(&self, clock: &Clock, account: &Account, amount: f32) -> Result<()> {
        let d = &self.gfx.d2d;
        let w = self.gfx.w as f32;
        let h = self.gfx.h as f32;
        let bounds = rect(0.0, 0.0, w, h);
        let s = self.scale;
        let date_top = h * 0.115;
        let cx = self.avatar_circle.point.x;
        let cy = self.avatar_circle.point.y;
        unsafe {
            d.BeginDraw();
            d.Clear(Some(&self.desktop));
            if let Some(sharp) = self.sharp.as_ref().filter(|_| amount < 1.0 || self.blurred.is_none()) {
                draw_fill(d, sharp, bounds);
            }
            if let Some(blurred) = &self.blurred {
                d.DrawBitmap(blurred, Some(&bounds), amount, D2D1_INTERPOLATION_MODE_LINEAR, None, None);
            }
            self.brush.SetColor(&color(0.0, 0.0, 0.0, 0.27 * amount));
            d.FillRectangle(&bounds, &self.brush);
            let text = |value: &[u16], fmt: &IDWriteTextFormat, area: D2D_RECT_F, alpha: f32| {
                self.brush.SetColor(&color(1.0, 1.0, 1.0, alpha * amount));
                d.DrawText(value, fmt, &area, &self.brush, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
            };
            text(&clock.date, &self.date_format, rect(0.0, date_top, w, date_top + 35.0 * s), 0.90);
            text(&clock.time, &self.time_format, rect(0.0, date_top + 30.0 * s, w, date_top + 171.0 * s), 0.84);

            if let Some(avatar) = &self.avatar {
                avatar.SetOpacity(amount);
                d.FillEllipse(&self.avatar_circle, avatar);
            } else {
                self.brush.SetColor(&color(0.23, 0.32, 0.45, 0.78 * amount));
                d.FillEllipse(&self.avatar_circle, &self.brush);
                text(&account.initial, &self.initial_format, rect(cx - 33.0 * s, cy - 33.0 * s, cx + 33.0 * s, cy + 33.0 * s), 0.95);
            }
            self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.34 * amount));
            d.DrawEllipse(&self.avatar_circle, &self.brush, s, None);
            text(&account.name, &self.name_format, rect(16.0 * s, cy + 40.0 * s, w - 16.0 * s, cy + 67.0 * s), 0.96);
            let hint_rect = rect(cx - 90.0 * s, cy + 74.0 * s, cx + 90.0 * s, cy + 105.0 * s);
            let capsule = D2D1_ROUNDED_RECT { rect: hint_rect, radiusX: 15.5 * s, radiusY: 15.5 * s };
            self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.16 * amount));
            d.FillRoundedRectangle(&capsule, &self.brush);
            self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.31 * amount));
            d.DrawRoundedRectangle(&capsule, &self.brush, s, None);
            text(&self.hint, &self.hint_format, hint_rect, 0.80);
            d.EndDraw(None, None)?;
            self.opacity.SetOpacity2((amount * 2.5).min(1.0))?;
            self.gfx.dcomp.Commit()?;
            self.gfx.swap.Present(0, DXGI_PRESENT(0)).ok()
        }
    }
}

impl Drop for MonitorWindow {
    fn drop(&mut self) {
        unsafe { let _ = DestroyWindow(self.hwnd); }
    }
}

fn bitmap_properties(options: D2D1_BITMAP_OPTIONS) -> D2D1_BITMAP_PROPERTIES1 {
    D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
        dpiX: 96.0,
        dpiY: 96.0,
        bitmapOptions: options,
        colorContext: std::mem::ManuallyDrop::new(None),
    }
}

unsafe fn draw_fill(d: &ID2D1DeviceContext, bitmap: &ID2D1Bitmap1, target: D2D_RECT_F) {
    let src = bitmap.GetSize();
    let (w, h) = (target.right - target.left, target.bottom - target.top);
    let scale = (w / src.width).max(h / src.height);
    let (dx, dy) = ((src.width - w / scale) / 2.0, (src.height - h / scale) / 2.0);
    let crop = rect(dx, dy, src.width - dx, src.height - dy);
    d.DrawBitmap(bitmap, Some(&target), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, Some(&crop), None);
}

unsafe fn blur_wallpaper(gfx: &Gfx, sharp: &ID2D1Bitmap1, desktop: D2D1_COLOR_F) -> Result<ID2D1Bitmap1> {
    let d = &gfx.d2d;
    // Маленькая копия в раскладке Fill. Эффект рисуется один раз в отдельный
    // bitmap, во время перехода меняется только доля резкого и размытого слоёв.
    let size = D2D_SIZE_U { width: gfx.w.div_ceil(4), height: gfx.h.div_ceil(4) };
    let props = bitmap_properties(D2D1_BITMAP_OPTIONS_TARGET);
    let small = d.CreateBitmap(size, None, 0, &props)?;
    let blurred = d.CreateBitmap(size, None, 0, &props)?;
    let effect = d.CreateEffect(&CLSID_D2D1GaussianBlur)?;
    effect.SetValue(D2D1_GAUSSIANBLUR_PROP_STANDARD_DEVIATION.0 as u32, D2D1_PROPERTY_TYPE_FLOAT, &12.0f32.to_ne_bytes())?;
    effect.SetValue(D2D1_GAUSSIANBLUR_PROP_BORDER_MODE.0 as u32, D2D1_PROPERTY_TYPE_ENUM, &D2D1_BORDER_MODE_HARD.0.to_ne_bytes())?;
    let old_target = d.GetTarget()?;
    d.SetTarget(&small);
    d.BeginDraw();
    d.Clear(Some(&desktop));
    draw_fill(d, sharp, rect(0.0, 0.0, size.width as f32, size.height as f32));
    let drawn = d.EndDraw(None, None);
    d.SetTarget(&old_target);
    drawn?;

    effect.SetInput(0, &small, true);
    let output = effect.GetOutput()?;
    d.SetTarget(&blurred);
    d.BeginDraw();
    d.DrawImage(&output, None, None, D2D1_INTERPOLATION_MODE_LINEAR, D2D1_COMPOSITE_MODE_SOURCE_COPY);
    let drawn = d.EndDraw(None, None);
    d.SetTarget(&old_target);
    drawn?;
    Ok(blurred)
}

unsafe fn avatar_brush(d: &ID2D1DeviceContext, image: &IWICBitmap, circle: D2D1_ELLIPSE) -> Result<ID2D1BitmapBrush1> {
    let bitmap = d.CreateBitmapFromWicBitmap(image, Some(&bitmap_properties(D2D1_BITMAP_OPTIONS_NONE)))?;
    let size = bitmap.GetSize();
    let scale = (2.0 * circle.radiusX) / size.width.min(size.height);
    let transform = Matrix3x2 {
        m11: scale, m12: 0.0, m21: 0.0, m22: scale,
        m31: circle.point.x - size.width * scale / 2.0,
        m32: circle.point.y - size.height * scale / 2.0,
    };
    let props = D2D1_BITMAP_BRUSH_PROPERTIES1 {
        extendModeX: D2D1_EXTEND_MODE_CLAMP,
        extendModeY: D2D1_EXTEND_MODE_CLAMP,
        interpolationMode: D2D1_INTERPOLATION_MODE_LINEAR,
    };
    let brush = D2D1_BRUSH_PROPERTIES { opacity: 1.0, transform };
    d.CreateBitmapBrush(&bitmap, Some(&props), Some(&brush))
}
