//! Экран блокировки AquaShell и переход при системной блокировке Windows.

use std::cell::RefCell;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows::core::{w, Error, Interface, PCWSTR, PWSTR, Result};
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
use crate::island::Style;

pub const ENABLED: &str = "lockscreen";
pub const LOCK_SOUNDS: &str = "lock_sounds";
pub const STARTUP_SOUND: &str = "startup_sound";

const CONTROL_CLASS: PCWSTR = w!("AquaShellLockSession");
const OVERLAY_CLASS: PCWSTR = w!("AquaShellLockOverlay");
const HOTKEY: i32 = 1;
const WAKE_TIMER: usize = 1;
const SHOW_TIME: Duration = Duration::from_millis(350);
const HIDE_TIME: Duration = Duration::from_millis(450);
const PREVIEW_TIME: Duration = Duration::from_secs(3);
const MINUTE_TRANSITION: Duration = Duration::from_millis(280);
const CLOCK_STRETCH: f32 = 1.30;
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
    SignIn(HWND, Option<Vector2>),
    CancelPreview(HWND),
    ClockChanged,
    Wake,
}

fn enqueue(event: Event) {
    EVENTS.with(|events| events.borrow_mut().push(event));
}

/// Экран блокировки рисует собственную чёлку. Окна рабочего стола остаются под ним.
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
        || STATE.with(|slot| slot.borrow().as_ref().and_then(|s| s.overlay.as_ref()).is_some_and(|o| {
            o.animation.is_some() || o.previous_time.is_some()
        }))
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

struct State {
    hwnd: HWND,
    hinst: HINSTANCE,
    session_notifications: bool,
    overlay_class: bool,
    hotkey_registered: bool,
    locked: bool,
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
                overlay: None, wake_at: None,
            }
        }
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::Request => self.request_lock(),
            Event::Preview if !self.locked && self.overlay.is_none() => {
                if self.show(true) {
                    if let Some(overlay) = &mut self.overlay {
                        overlay.preview_until = Some(Instant::now() + PREVIEW_TIME);
                    }
                }
            }
            Event::Locked => self.session_locked(),
            Event::Unlocked => {
                self.locked = false;
                play_lock_sound("unlock.wav");
                self.close_overlay();
            }
            Event::SignIn(hwnd, point) if !self.locked => {
                if let Some(overlay) = &mut self.overlay {
                    if overlay.accepts_sign_in(hwnd, point) {
                        if overlay.preview_until.take().is_none() {
                            play_lock_sound("unlock.wav");
                        }
                        overlay.animate_to(0.0, HIDE_TIME);
                    }
                }
            }
            Event::CancelPreview(hwnd) => {
                if self.overlay.as_ref().is_some_and(|o| o.preview_until.is_some() && o.contains(hwnd)) {
                    self.close_overlay();
                }
            }
            Event::ClockChanged => {
                if let Some(overlay) = &mut self.overlay {
                    overlay.clock.refresh_at = Instant::now();
                }
            }
            Event::Wake => self.set_wake(None),
            _ => {}
        }
    }

    fn request_lock(&mut self) {
        if self.locked || self.overlay.as_ref().is_some_and(|o| o.preview_until.is_none() && !o.is_closing()) {
            return;
        }
        if !self.session_notifications && !self.hwnd.is_invalid() {
            self.session_notifications = register_session(self.hwnd);
        }
        // Вход через кнопку закрывает окно AquaShell в текущем сеансе Windows.
        if !enabled(ENABLED) || !self.show(true) {
            self.overlay = None;
            if !self.session_notifications {
                play_lock_sound("lock.wav");
            }
            lock_workstation();
            return;
        }
        play_lock_sound("lock.wav");
    }

    fn session_locked(&mut self) {
        if self.locked {
            return;
        }
        self.locked = true;
        if self.overlay.as_ref().is_none_or(|o| o.preview_until.is_some() || o.is_closing()) {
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
        let wake = self.overlay.as_ref().filter(|o| !o.is_closing()).map(|o| {
            o.preview_until.map_or(o.clock.refresh_at, |end| end.min(o.clock.refresh_at))
        });
        self.set_wake(wake);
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
                    if self.overlay.as_ref().is_some_and(|o| o.preview_until.is_some()) {
                        self.close_overlay();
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

fn lock_workstation() {
    if let Err(error) = unsafe { LockWorkStation() } {
        crate::log(&format!("экран блокировки: LockWorkStation ({:#x})", error.code().0));
    }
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
        WM_TIMECHANGE => enqueue(Event::ClockChanged),
        WM_TIMER if wp.0 == WAKE_TIMER => enqueue(Event::Wake),
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    LRESULT(0)
}

unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_KEYDOWN if wp.0 == VK_RETURN.0 as usize || wp.0 == VK_SPACE.0 as usize => {
            enqueue(Event::SignIn(hwnd, None));
        }
        WM_LBUTTONUP => {
            let point = Vector2 { x: lp.0 as i16 as f32, y: (lp.0 >> 16) as i16 as f32 };
            enqueue(Event::SignIn(hwnd, Some(point)));
        }
        WM_KEYDOWN if wp.0 == VK_ESCAPE.0 as usize => enqueue(Event::CancelPreview(hwnd)),
        WM_CLOSE => enqueue(Event::CancelPreview(hwnd)),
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

fn play_lock_sound(name: &str) {
    if enabled(LOCK_SOUNDS) {
        play_sound(&sounds_dir().join(name));
    }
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
    refresh_at: Instant,
}

impl Clock {
    fn now() -> Self {
        unsafe {
            let sampled_at = Instant::now();
            let now = GetLocalTime();
            let mut date = [0u16; 96];
            let len = GetDateFormatEx(w!("ru-RU"), Default::default(), Some(&now), w!("dddd, d MMMM"), Some(&mut date), PCWSTR::null());
            let date = String::from_utf16_lossy(&date[..len.saturating_sub(1).max(0) as usize])
                .to_lowercase().encode_utf16().collect();
            let time = format!("{:02}:{:02}", now.wHour, now.wMinute).encode_utf16().collect();
            let elapsed_ms = u64::from(now.wSecond) * 1_000 + u64::from(now.wMilliseconds);
            let refresh_at = sampled_at + Duration::from_millis(60_000u64.saturating_sub(elapsed_ms).max(1));
            Self { date, time, refresh_at }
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
    let roaming = std::env::var_os("APPDATA").map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(|root| PathBuf::from(root).join(r"AppData\Roaming")));
    if let Some(dir) = roaming.map(|root| root.join(r"Microsoft\Windows\AccountPictures")) {
        let mut files: Vec<_> = fs::read_dir(dir).into_iter().flatten().flatten()
            .filter_map(|entry| {
                let metadata = entry.metadata().ok()?;
                metadata.is_file().then_some((metadata.modified().ok(), entry.path()))
            })
            .collect();
        files.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
        for (_, path) in files {
            let ext = path.extension().and_then(|ext| ext.to_str()).unwrap_or_default().to_ascii_lowercase();
            let picture = match ext.as_str() {
                "png" | "jpg" | "jpeg" | "jfif" | "bmp" | "gif" => load_picture(wic, &path).ok(),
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

pub(crate) fn user_sid() -> Option<String> {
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
    previous_time: Option<(Vec<u16>, Instant)>,
    amount: f32,
    animation: Option<Transition>,
    preview_until: Option<Instant>,
}

impl Overlay {
    fn show(hinst: HINSTANCE, activate: bool) -> Result<Self> {
        unsafe {
            let previous_focus = if activate { GetForegroundWindow() } else { HWND::default() };
            let wic: Option<IWICImagingFactory> = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok();
            let wallpaper = wic.as_ref().and_then(|wic| load_picture(wic, &wallpaper()?).ok());
            let account = Account::load(wic.as_ref());
            let clock = Clock::now();
            let amount = if activate { 0.0 } else { 1.0 };
            let mut windows = Vec::new();
            let monitors = crate::island::monitors();
            let primary = monitors.iter().position(|&(_, _, primary)| primary).unwrap_or(0);
            for (index, (_, bounds, _)) in monitors.into_iter().enumerate() {
                let mut window = MonitorWindow::new(hinst, bounds, wallpaper.as_ref(), &account, index == primary)?;
                window.set_time(&clock.time);
                window.draw(&clock, None, &account, amount, 0.0)?;
                windows.push(window);
            }
            let focus = windows.get(primary).ok_or_else(|| Error::from(E_FAIL))?.hwnd;
            for window in &windows {
                SetWindowPos(window.hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW)?;
            }
            if activate && SetForegroundWindow(focus).as_bool() {
                let _ = SetFocus(Some(focus));
            }
            let mut overlay = Self {
                windows, previous_focus, account, clock, previous_time: None,
                amount, animation: None, preview_until: None,
            };
            if activate {
                overlay.animate_to(1.0, SHOW_TIME);
            }
            Ok(overlay)
        }
    }

    fn contains(&self, hwnd: HWND) -> bool {
        self.windows.iter().any(|window| window.hwnd == hwnd)
    }

    fn accepts_sign_in(&self, hwnd: HWND, point: Option<Vector2>) -> bool {
        !self.is_closing() && self.windows.iter().any(|window| {
            window.hwnd == hwnd && window.sign_in.as_ref().is_some_and(|ui| {
                point.is_none_or(|point| ui.contains(point))
            })
        })
    }

    fn is_closing(&self) -> bool {
        self.animation.as_ref().is_some_and(|animation| animation.to == 0.0)
    }

    fn animate_to(&mut self, to: f32, duration: Duration) {
        if self.animation.as_ref().is_some_and(|a| a.to == to && !duration.is_zero()) {
            return;
        }
        self.animation = Some(Transition { start: Instant::now(), duration, from: self.amount, to });
    }

    fn update(&mut self, now: Instant) -> Result<bool> {
        let refresh = now >= self.clock.refresh_at && !self.is_closing();
        if refresh {
            let clock = Clock::now();
            if clock.time != self.clock.time {
                for window in &mut self.windows {
                    window.set_time(&clock.time);
                }
                self.previous_time = Some((std::mem::take(&mut self.clock.time), Instant::now()));
            }
            self.clock = clock;
        }

        let mut shift = 0.0;
        let mut redraw = refresh;
        if let Some(animation) = &self.animation {
            let fraction = if animation.duration.is_zero() {
                1.0
            } else {
                (now.saturating_duration_since(animation.start).as_secs_f32() / animation.duration.as_secs_f32()).min(1.0)
            };
            if fraction >= 1.0 && animation.to == 0.0 {
                return Ok(false);
            }
            let progress = fraction * fraction * (3.0 - 2.0 * fraction);
            self.amount = crate::anim::lerp(animation.from, animation.to, progress);
            if animation.to == 0.0 {
                shift = -74.0 * progress;
            }
            if fraction >= 1.0 {
                self.animation = None;
            }
            redraw = true;
        }
        let mut previous = None;
        if let Some((time, start)) = &self.previous_time {
            let fraction = now.saturating_duration_since(*start).as_secs_f32() / MINUTE_TRANSITION.as_secs_f32();
            if fraction < 1.0 {
                let progress = fraction * fraction * (3.0 - 2.0 * fraction);
                previous = Some((time.as_slice(), progress));
            }
            redraw = true;
        }
        if redraw {
            for window in &self.windows {
                window.draw(&self.clock, previous, &self.account, self.amount, shift)?;
            }
        }
        if previous.is_none() && self.previous_time.take().is_some() {
            for window in &mut self.windows {
                window.previous_clock_face = None;
            }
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
    notch: Option<D2D1_ROUNDED_RECT>,
    scale: f32,
    date_format: IDWriteTextFormat,
    time_format: IDWriteTextFormat,
    time_font: Option<IDWriteFontFace>,
    clock_face: Option<ClockFace>,
    previous_clock_face: Option<ClockFace>,
    clock_y: f32,
    time_size: f32,
    sign_in: Option<SignIn>,
}

impl MonitorWindow {
    unsafe fn new(hinst: HINSTANCE, bounds: RECT, wallpaper: Option<&IWICBitmap>, account: &Account, primary: bool) -> Result<Self> {
        let (width, height) = (bounds.right - bounds.left, bounds.bottom - bounds.top);
        let mut style = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP;
        if !primary {
            style |= WS_EX_NOACTIVATE;
        }
        let hwnd = CreateWindowExW(
            style, OVERLAY_CLASS, w!("Экран блокировки"), WS_POPUP,
            bounds.left, bounds.top, width, height, None, None, Some(hinst), None,
        )?;
        let result = Self::create_graphics(hwnd, width as u32, height as u32, wallpaper, account, primary);
        if result.is_err() {
            let _ = DestroyWindow(hwnd);
        }
        result
    }

    unsafe fn create_graphics(hwnd: HWND, w: u32, h: u32, wallpaper: Option<&IWICBitmap>, account: &Account, primary: bool) -> Result<Self> {
        let gfx = Gfx::new(hwnd, w, h)?;
        let d = &gfx.d2d;
        let opacity = gfx.dcomp.CreateEffectGroup()?;
        gfx.visual.SetEffect(&opacity)?;
        let brush = d.CreateSolidColorBrush(&color(1.0, 1.0, 1.0, 1.0), None)?;
        let (width, height) = (w as f32, h as f32);
        let dpi_scale = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
        let scale = dpi_scale.max(height / 1080.0).max(0.5)
            .min(width / 410.0).min(height / 520.0);
        let desktop = GetSysColor(COLOR_DESKTOP);
        let channel = |shift: u32| ((desktop >> shift) & 255) as f32 / 255.0;
        let desktop = color(channel(0), channel(8), channel(16), 1.0);
        let sharp = wallpaper.and_then(|bmp| d.CreateBitmapFromWicBitmap(bmp, Some(&bitmap_properties(D2D1_BITMAP_OPTIONS_NONE))).ok());
        let log_blur_error = |error: &Error| {
            crate::log(&format!("экран блокировки: размытие недоступно ({:#x})", error.code().0));
        };
        let sample = sharp.as_ref().and_then(|bitmap| {
            wallpaper_sample(&gfx, bitmap, desktop).inspect_err(log_blur_error).ok()
        });
        let blurred = sample.as_ref().and_then(|bitmap| {
            blur_bitmap(d, bitmap, bitmap.GetPixelSize(), 12.0).inspect_err(log_blur_error).ok()
        });
        let notch = lock_notch(width, dpi_scale, primary);
        let clock_y = height * if primary { 0.255 } else { 0.5 };
        let time_size = (height * 0.255).min(width * 0.28);
        let (family, time_font) = clock_font(&gfx.dwrite);
        let date_format = text_format(&gfx.dwrite, w!("Segoe UI"), DWRITE_FONT_WEIGHT_SEMI_BOLD, 22.0 * scale)?;
        let time_format = text_format(&gfx.dwrite, family, DWRITE_FONT_WEIGHT_SEMI_BOLD, time_size)?;
        let sign_in = primary.then(|| SignIn::new(&gfx, account, scale, sharp.as_ref())).transpose()?;
        Ok(Self {
            hwnd, gfx, opacity, brush, sharp, blurred, desktop, notch, scale,
            date_format, time_format, time_font, clock_face: None, previous_clock_face: None,
            clock_y, time_size, sign_in,
        })
    }

    fn set_time(&mut self, time: &[u16]) {
        self.previous_clock_face = self.clock_face.take();
        self.clock_face = self.time_font.as_ref().and_then(|font| {
            ClockFace::new(&self.gfx, font, time, self.time_size, self.clock_y, self.scale).ok()
        });
    }

    fn draw(&self, clock: &Clock, previous: Option<(&[u16], f32)>, account: &Account, amount: f32, shift: f32) -> Result<()> {
        let d = &self.gfx.d2d;
        let w = self.gfx.w as f32;
        let h = self.gfx.h as f32;
        let bounds = rect(0.0, 0.0, w, h);
        let s = self.scale;
        unsafe {
            d.BeginDraw();
            d.Clear(Some(&self.desktop));
            if let Some(sharp) = &self.sharp {
                draw_fill(d, sharp, bounds);
            }
            if let Some(blurred) = self.blurred.as_ref().filter(|_| amount < 1.0) {
                d.DrawBitmap(blurred, Some(&bounds), 1.0 - amount, D2D1_INTERPOLATION_MODE_LINEAR, None, None);
            }
            self.brush.SetColor(&color(0.0, 0.0, 0.0, 0.20 * amount));
            d.FillRectangle(&bounds, &self.brush);
            if let Some(notch) = &self.notch {
                self.brush.SetColor(&color(0.0, 0.0, 0.0, 1.0));
                d.FillRoundedRectangle(notch, &self.brush);
            }

            let transform = translation(0.0, shift * s);
            d.SetTransform(&transform);
            let text = |value: &[u16], fmt: &IDWriteTextFormat, area: D2D_RECT_F, alpha: f32| {
                let shadow = rect(area.left, area.top + s, area.right, area.bottom + s);
                self.brush.SetColor(&color(0.0, 0.0, 0.0, 0.52 * alpha * amount));
                d.DrawText(value, fmt, &shadow, &self.brush, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
                self.brush.SetColor(&color(1.0, 1.0, 1.0, alpha * amount));
                d.DrawText(value, fmt, &area, &self.brush, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
            };
            let time_top = self.clock_face.as_ref().map_or(
                self.clock_y - self.time_size * CLOCK_STRETCH * 0.36, |face| face.top,
            );
            let date_bottom = time_top - 10.0 * s;
            text(&clock.date, &self.date_format, rect(0.0, date_bottom - 36.0 * s, w, date_bottom), 0.96);
            let draw_time = |time: &[u16], face: Option<&ClockFace>, alpha: f32| {
                if let Some(face) = face {
                    if let Some((shadow, area)) = &face.shadow {
                        d.DrawBitmap(shadow, Some(area), amount * alpha, D2D1_INTERPOLATION_MODE_LINEAR, None, None);
                    }
                    self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.90 * amount * alpha));
                    d.FillGeometry(&face.outline, &self.brush, None);
                } else {
                    let half = self.time_size * 0.76;
                    d.SetTransform(&Matrix3x2 {
                        m22: CLOCK_STRETCH,
                        m32: transform.m32 + self.clock_y * (1.0 - CLOCK_STRETCH),
                        ..transform
                    });
                    text(time, &self.time_format, rect(0.0, self.clock_y - half, w, self.clock_y + half), 0.90 * alpha);
                    d.SetTransform(&transform);
                }
            };
            if let Some((time, progress)) = previous {
                draw_time(time, self.previous_clock_face.as_ref(), 1.0 - progress);
            }
            draw_time(&clock.time, self.clock_face.as_ref(), previous.map_or(1.0, |(_, progress)| progress));

            if let Some(ui) = &self.sign_in {
                ui.draw(self, account, amount, text);
            }
            d.SetTransform(&Matrix3x2::identity());
            d.EndDraw(None, None)?;
            self.opacity.SetOpacity2((amount * 2.5).min(1.0))?;
            self.gfx.dcomp.Commit()?;
            self.gfx.swap.Present(0, DXGI_PRESENT(0)).ok()
        }
    }
}

fn lock_notch(screen_width: f32, dpi_scale: f32, primary: bool) -> Option<D2D1_ROUNDED_RECT> {
    if !primary && crate::setting("notch_all_screens").is_some_and(|v| v.trim() == "0") {
        return None;
    }
    let style = crate::setting("notch_style").as_deref().map_or(Style::Classic, Style::parse);
    let width_factor = crate::setting("notch_width").and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite()).unwrap_or(1.0).clamp(0.8, 1.3);
    let scale = dpi_scale * crate::ui_size();
    let (width, height, radius, gap) = match style {
        Style::Pill => (150.0, 26.0, 13.0, 5.0),
        Style::Thin => (190.0, 6.0, 3.0, 0.0),
        // На блокировке чёлка видна и в режиме «Только при активности».
        Style::Classic | Style::Activity => (176.0, 28.0, 10.0, 0.0),
    };
    let half = (width * width_factor * scale).min(screen_width) / 2.0;
    let center = screen_width / 2.0;
    let top = if gap > 0.0 { gap } else { -radius - 1.0 };
    Some(D2D1_ROUNDED_RECT {
        rect: rect(center - half, top * scale, center + half, (gap + height) * scale),
        radiusX: radius * scale,
        radiusY: radius * scale,
    })
}

impl Drop for MonitorWindow {
    fn drop(&mut self) {
        unsafe { let _ = DestroyWindow(self.hwnd); }
    }
}

struct SignIn {
    avatar: Option<ID2D1BitmapBrush1>,
    circle: D2D1_ELLIPSE,
    button: D2D1_ROUNDED_RECT,
    glass: Glass,
    name_format: IDWriteTextFormat,
    initial_format: IDWriteTextFormat,
    label_format: IDWriteTextFormat,
    label: Vec<u16>,
}

impl SignIn {
    unsafe fn new(gfx: &Gfx, account: &Account, scale: f32, wallpaper: Option<&ID2D1Bitmap1>) -> Result<Self> {
        let (w, h) = (gfx.w as f32, gfx.h as f32);
        let cx = w / 2.0;
        let bottom = h - (h * 0.07).clamp(30.0 * scale, 95.0 * scale);
        let circle = D2D1_ELLIPSE {
            point: Vector2 { x: cx, y: bottom - 120.0 * scale },
            radiusX: 36.0 * scale,
            radiusY: 36.0 * scale,
        };
        let avatar = account.picture.as_ref().and_then(|image| avatar_brush(&gfx.d2d, image, circle).ok());
        let button = D2D1_ROUNDED_RECT {
            rect: rect(cx - 56.0 * scale, bottom - 42.0 * scale, cx + 56.0 * scale, bottom),
            radiusX: 21.0 * scale,
            radiusY: 21.0 * scale,
        };
        let family = w!("Segoe UI");
        Ok(Self {
            avatar, circle, button,
            glass: Glass::new(
                gfx, wallpaper,
                &[(0.0, 0.53), (0.42, 0.25), (0.75, 0.18), (1.0, 0.32)],
                &[(0.0, 0.91), (0.37, 0.46), (0.70, 0.21), (1.0, 0.58)],
            )?,
            name_format: text_format(&gfx.dwrite, family, DWRITE_FONT_WEIGHT_SEMI_BOLD, 19.0 * scale)?,
            initial_format: text_format(&gfx.dwrite, family, DWRITE_FONT_WEIGHT_MEDIUM, 33.0 * scale)?,
            label_format: text_format(&gfx.dwrite, family, DWRITE_FONT_WEIGHT_SEMI_BOLD, 15.0 * scale)?,
            label: "Войти".encode_utf16().collect(),
        })
    }

    fn contains(&self, point: Vector2) -> bool {
        let a = self.button.rect;
        let r = self.button.radiusX;
        let x = point.x.clamp(a.left + r, a.right - r);
        (point.x - x).hypot(point.y - (a.top + r)) <= r
    }

    unsafe fn draw(&self, window: &MonitorWindow, account: &Account, amount: f32,
        text: impl Fn(&[u16], &IDWriteTextFormat, D2D_RECT_F, f32)) {
        let d = &window.gfx.d2d;
        let brush = &window.brush;
        let s = window.scale;
        let Vector2 { x: cx, y: cy } = self.circle.point;
        let radius = self.circle.radiusX;
        if let Some(avatar) = &self.avatar {
            avatar.SetOpacity(amount);
            d.FillEllipse(&self.circle, avatar);
        } else {
            brush.SetColor(&color(0.23, 0.33, 0.45, 0.92 * amount));
            d.FillEllipse(&self.circle, brush);
            text(&account.initial, &self.initial_format, rect(cx - radius, cy - radius, cx + radius, cy + radius), 0.98);
        }
        brush.SetColor(&color(1.0, 1.0, 1.0, 0.46 * amount));
        d.DrawEllipse(&self.circle, brush, s, None);
        let a = self.button.rect;
        text(&account.name, &self.name_format, rect(16.0 * s, cy + 42.0 * s, window.gfx.w as f32 - 16.0 * s, a.top - 6.0 * s), 1.0);

        self.glass.prepare(a, amount, 0.56);
        if let Some((lens, _)) = &self.glass.lens {
            d.FillRoundedRectangle(&self.button, lens);
        }
        brush.SetColor(&color(0.08, 0.11, 0.16, 0.35 * amount));
        d.FillRoundedRectangle(&self.button, brush);
        d.FillRoundedRectangle(&self.button, &self.glass.tint);
        d.DrawRoundedRectangle(&self.button, &self.glass.rim, 1.15 * s, None);
        text(&self.label, &self.label_format, rect(a.left + 10.0 * s, a.top, a.right - 31.0 * s, a.bottom), 1.0);

        let y = (a.top + a.bottom) / 2.0;
        let tip = Vector2 { x: a.right - 16.0 * s, y };
        brush.SetColor(&color(1.0, 1.0, 1.0, amount));
        for (dx, dy) in [(-12.0, 0.0), (-5.0, -5.0), (-5.0, 5.0)] {
            let point = Vector2 { x: tip.x + dx * s, y: y + dy * s };
            d.DrawLine(point, tip, brush, 1.55 * s, None);
        }
    }
}

struct Glass {
    lens: Option<(ID2D1BitmapBrush1, Matrix3x2)>,
    tint: ID2D1LinearGradientBrush,
    rim: ID2D1LinearGradientBrush,
}

impl Glass {
    unsafe fn new(gfx: &Gfx, wallpaper: Option<&ID2D1Bitmap1>, tint: &[(f32, f32)], rim: &[(f32, f32)]) -> Result<Self> {
        let d = &gfx.d2d;
        let lens = wallpaper.and_then(|bitmap| {
            let base = cover_transform(bitmap.GetSize(), gfx.w as f32, gfx.h as f32);
            bitmap_brush(d, bitmap, base).ok().map(|brush| (brush, base))
        });
        let tint = glass_gradient(d, tint)?;
        let rim = glass_gradient(d, rim)?;
        Ok(Self { lens, tint, rim })
    }

    unsafe fn prepare(&self, bounds: D2D_RECT_F, amount: f32, tint_strength: f32) {
        let (w, h) = (bounds.right - bounds.left, bounds.bottom - bounds.top);
        let cx = bounds.left + w / 2.0;
        let cy = bounds.top + h / 2.0;
        if let Some((lens, base)) = &self.lens {
            // Выборка обоев локально увеличена и смещена внутри силуэта.
            let zoom = 1.045;
            let transform = Matrix3x2 {
                m11: base.m11 * zoom, m12: 0.0,
                m21: 0.0, m22: base.m22 * zoom,
                m31: base.m31 * zoom + cx * (1.0 - zoom) - 0.026 * h,
                m32: base.m32 * zoom + cy * (1.0 - zoom) + 0.023 * h,
            };
            lens.SetTransform(&transform);
            lens.SetOpacity(0.84 * amount);
        }
        let top = Vector2 { x: cx - w * 0.08, y: bounds.top };
        let bottom = Vector2 { x: cx + w * 0.08, y: bounds.bottom };
        self.tint.SetStartPoint(top);
        self.tint.SetEndPoint(bottom);
        self.tint.SetOpacity(tint_strength * amount);
        self.rim.SetStartPoint(top);
        self.rim.SetEndPoint(bottom);
        self.rim.SetOpacity(amount);
    }
}

unsafe fn glass_gradient(d: &ID2D1DeviceContext, values: &[(f32, f32)]) -> Result<ID2D1LinearGradientBrush> {
    let stops: Vec<_> = values.iter().map(|&(position, alpha)| D2D1_GRADIENT_STOP {
        position, color: color(0.96, 0.98, 1.0, alpha),
    }).collect();
    let collection = d.CreateGradientStopCollection(
        &stops, D2D1_COLOR_SPACE_SRGB, D2D1_COLOR_SPACE_SRGB, D2D1_BUFFER_PRECISION_8BPC_UNORM,
        D2D1_EXTEND_MODE_CLAMP, D2D1_COLOR_INTERPOLATION_MODE_STRAIGHT,
    )?;
    let points = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
        startPoint: Vector2 { x: 0.0, y: 0.0 }, endPoint: Vector2 { x: 0.0, y: 1.0 },
    };
    d.CreateLinearGradientBrush(&points, None, &collection)
}

struct ClockFace {
    outline: ID2D1TransformedGeometry,
    top: f32,
    shadow: Option<(ID2D1Bitmap1, D2D_RECT_F)>,
}

impl ClockFace {
    fn new(gfx: &Gfx, font: &IDWriteFontFace, time: &[u16], size: f32, y: f32, scale: f32) -> Result<Self> {
        let codepoints = (*b"0123456789:").map(u32::from);
        let mut indices = [0; 11];
        let mut metrics = [DWRITE_GLYPH_METRICS::default(); 11];
        let mut font_metrics = DWRITE_FONT_METRICS::default();
        unsafe {
            font.GetGlyphIndices(codepoints.as_ptr(), codepoints.len() as u32, indices.as_mut_ptr())?;
            if indices.contains(&0) {
                return Err(Error::from(E_FAIL));
            }
            font.GetDesignGlyphMetrics(indices.as_ptr(), indices.len() as u32, metrics.as_mut_ptr(), false)?;
            font.GetMetrics(&mut font_metrics);

            // Фиксированная ширина ячейки удерживает двоеточие и соседние цифры на месте.
            let digit = metrics[..10].iter().map(|m| m.advanceWidth).max().unwrap_or_default() as f32;
            let colon = metrics[10].advanceWidth as f32;
            let total = digit * 4.0 + colon;
            let em = font_metrics.designUnitsPerEm as f32;
            if total == 0.0 || em == 0.0 || font_metrics.capHeight == 0 {
                return Err(Error::from(E_FAIL));
            }
            let size = size.min(gfx.w as f32 * 0.84 * em / total);
            let px = size / em;
            let mut glyphs = Vec::with_capacity(time.len());
            let mut advances = Vec::with_capacity(time.len());
            let mut offsets = Vec::with_capacity(time.len());
            for &ch in time {
                let index = codepoints.iter().position(|&cp| cp == u32::from(ch)).ok_or_else(|| Error::from(E_FAIL))?;
                let cell = if index == 10 { colon } else { digit };
                glyphs.push(indices[index]);
                advances.push(cell * px);
                offsets.push(DWRITE_GLYPH_OFFSET {
                    advanceOffset: (cell - metrics[index].advanceWidth as f32) * px * 0.5,
                    ascenderOffset: 0.0,
                });
            }
            let path = gfx.d2d_factory.CreatePathGeometry()?;
            let sink = path.Open()?;
            font.GetGlyphRunOutline(
                size, glyphs.as_ptr(), Some(advances.as_ptr()), Some(offsets.as_ptr()),
                glyphs.len() as u32, false, false, &sink,
            )?;
            sink.Close()?;
            let half_width = total * px * 0.5;
            let half_height = font_metrics.capHeight as f32 * px * CLOCK_STRETCH * 0.5;
            let cx = gfx.w as f32 * 0.5;
            let transform = Matrix3x2 {
                m22: CLOCK_STRETCH, m31: cx - half_width, m32: y + half_height, ..Matrix3x2::identity()
            };
            let outline = gfx.d2d_factory.CreateTransformedGeometry(&path, &transform)?;
            let shadow = clock_shadow(&gfx.d2d, &outline, outline.GetBounds(None)?, scale).ok();
            Ok(Self { outline, top: y - half_height, shadow })
        }
    }
}

fn clock_font(dw: &IDWriteFactory) -> (PCWSTR, Option<IDWriteFontFace>) {
    unsafe {
        let mut collection = None;
        let _ = dw.GetSystemFontCollection(&mut collection, false);
        let find = |family: PCWSTR| {
            let collection = collection.as_ref()?;
            let (mut index, mut exists) = (0, windows::core::BOOL(0));
            collection.FindFamilyName(family, &mut index, &mut exists).ok()?;
            if !exists.as_bool() {
                return None;
            }
            collection.GetFontFamily(index).and_then(|f| f.GetFirstMatchingFont(
                DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
            )).and_then(|f| f.CreateFontFace()).ok()
        };
        for family in [w!("SF Pro Display"), w!("Segoe UI Variable Display")] {
            if let Some(face) = find(family) {
                return (family, Some(face));
            }
        }
        // Оптический размер Display может быть отдельным экземпляром общего семейства.
        let family = w!("Segoe UI Variable");
        let axes = [
            DWRITE_FONT_AXIS_VALUE { axisTag: DWRITE_FONT_AXIS_TAG_WEIGHT, value: 600.0 },
            DWRITE_FONT_AXIS_VALUE { axisTag: DWRITE_FONT_AXIS_TAG_OPTICAL_SIZE, value: 36.0 },
        ];
        let face = dw.cast::<IDWriteFactory6>()
            .and_then(|f| f.GetSystemFontCollection(false, DWRITE_FONT_FAMILY_MODEL_TYPOGRAPHIC))
            .and_then(|c| c.GetMatchingFonts(family, &axes))
            .and_then(|fonts| fonts.GetFontSet())
            .and_then(|fonts| fonts.CreateFontFace(0))
            .and_then(|face| face.cast::<IDWriteFontFace>());
        if let Ok(face) = face {
            return (family, Some(face));
        }
        (w!("Segoe UI"), find(w!("Segoe UI")))
    }
}

fn text_format(dw: &IDWriteFactory, family: PCWSTR, weight: DWRITE_FONT_WEIGHT, size: f32) -> Result<IDWriteTextFormat> {
    crate::ccenter::text_format(dw, family, weight, size, DWRITE_TEXT_ALIGNMENT_CENTER)
}

fn translation(x: f32, y: f32) -> Matrix3x2 {
    Matrix3x2 { m31: x, m32: y, ..Matrix3x2::identity() }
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

fn cover_transform(size: D2D_SIZE_F, w: f32, h: f32) -> Matrix3x2 {
    let scale = (w / size.width).max(h / size.height);
    Matrix3x2 {
        m11: scale, m12: 0.0, m21: 0.0, m22: scale,
        m31: (w - size.width * scale) / 2.0,
        m32: (h - size.height * scale) / 2.0,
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

unsafe fn wallpaper_sample(gfx: &Gfx, sharp: &ID2D1Bitmap1, desktop: D2D1_COLOR_F) -> Result<ID2D1Bitmap1> {
    let d = &gfx.d2d;
    // Уменьшенная копия обоев для размытия при появлении экрана.
    let size = D2D_SIZE_U { width: gfx.w.div_ceil(4), height: gfx.h.div_ceil(4) };
    let small = d.CreateBitmap(size, None, 0, &bitmap_properties(D2D1_BITMAP_OPTIONS_TARGET))?;
    let old_target = d.GetTarget()?;
    d.SetTarget(&small);
    d.BeginDraw();
    d.Clear(Some(&desktop));
    draw_fill(d, sharp, rect(0.0, 0.0, size.width as f32, size.height as f32));
    let drawn = d.EndDraw(None, None);
    d.SetTarget(&old_target);
    drawn?;
    Ok(small)
}

unsafe fn clock_shadow(d: &ID2D1DeviceContext, outline: &ID2D1TransformedGeometry, bounds: D2D_RECT_F, scale: f32) -> Result<(ID2D1Bitmap1, D2D_RECT_F)> {
    let sigma = 5.0 * scale;
    let pad = (4.0 * sigma).ceil();
    let left = bounds.left.floor() - pad;
    let top = bounds.top.floor() - pad;
    let size = D2D_SIZE_U {
        width: (bounds.right.ceil() + pad - left) as u32,
        height: (bounds.bottom.ceil() + pad - top) as u32,
    };
    let mask = d.CreateBitmap(size, None, 0, &bitmap_properties(D2D1_BITMAP_OPTIONS_TARGET))?;
    let black = d.CreateSolidColorBrush(&color(0.0, 0.0, 0.0, 0.28), None)?;
    let old_target = d.GetTarget()?;
    d.SetTarget(&mask);
    d.BeginDraw();
    d.Clear(None);
    d.SetTransform(&translation(-left, -top));
    d.FillGeometry(outline, &black, None);
    d.SetTransform(&Matrix3x2::identity());
    let drawn = d.EndDraw(None, None);
    d.SetTarget(&old_target);
    drawn?;

    let y = top + 3.0 * scale;
    let shadow = blur_bitmap(d, &mask, size, sigma)?;
    Ok((shadow, rect(left, y, left + size.width as f32, y + size.height as f32)))
}

unsafe fn blur_bitmap(d: &ID2D1DeviceContext, source: &ID2D1Bitmap1, size: D2D_SIZE_U, sigma: f32) -> Result<ID2D1Bitmap1> {
    let blurred = d.CreateBitmap(size, None, 0, &bitmap_properties(D2D1_BITMAP_OPTIONS_TARGET))?;
    let effect = d.CreateEffect(&CLSID_D2D1GaussianBlur)?;
    effect.SetValue(D2D1_GAUSSIANBLUR_PROP_STANDARD_DEVIATION.0 as u32, D2D1_PROPERTY_TYPE_FLOAT, &sigma.to_ne_bytes())?;
    effect.SetValue(D2D1_GAUSSIANBLUR_PROP_BORDER_MODE.0 as u32, D2D1_PROPERTY_TYPE_ENUM, &D2D1_BORDER_MODE_HARD.0.to_ne_bytes())?;
    effect.SetInput(0, source, true);
    let output = effect.GetOutput()?;
    let old_target = d.GetTarget()?;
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
    bitmap_brush(d, &bitmap, transform)
}

unsafe fn bitmap_brush(d: &ID2D1DeviceContext, bitmap: &ID2D1Bitmap1, transform: Matrix3x2) -> Result<ID2D1BitmapBrush1> {
    let props = D2D1_BITMAP_BRUSH_PROPERTIES1 {
        extendModeX: D2D1_EXTEND_MODE_CLAMP,
        extendModeY: D2D1_EXTEND_MODE_CLAMP,
        interpolationMode: D2D1_INTERPOLATION_MODE_LINEAR,
    };
    let brush = D2D1_BRUSH_PROPERTIES { opacity: 1.0, transform };
    d.CreateBitmapBrush(bitmap, Some(&props), Some(&brush))
}
