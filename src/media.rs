//! Музыка: системные медиасессии Windows (GSMTC). Отдельный поток: события сессии,
//! чтение названия, исполнителя, обложки; команды плей/пауза/вперёд/назад.

use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::{Interface, HSTRING};
use windows::Foundation::TypedEventHandler;
use windows::Media::Control::*;
use windows::Storage::Streams::{DataReader, IInputStream};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::*;
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

pub const WM_APP_MEDIA: u32 = 0x8000 + 1;
pub const COVER: u32 = 112;

/// Общий доступ к медиа для других окон (центр управления): состояние и команды.
static SHARED: Mutex<Option<(Arc<Mutex<MediaState>>, Sender<Request>)>> = Mutex::new(None);
/// Ещё одно окно, которому слать WM_APP_MEDIA при смене трека (0 = никому).
static LISTENER: AtomicIsize = AtomicIsize::new(0);

/// Снимок текущего состояния (None, если медиа ещё не запущено).
pub fn snapshot() -> Option<MediaState> {
    let g = SHARED.lock().ok()?;
    let (st, _) = g.as_ref()?;
    let s = st.lock().ok()?.clone();
    Some(s)
}

/// Команда плееру (плей/пауза, вперёд, назад) из любого окна.
pub fn command(session: Option<&Session>, c: Cmd) {
    if let Ok(g) = SHARED.lock() {
        if let Some((_, tx)) = g.as_ref() {
            send_control(tx, session, c);
        }
    }
}

/// Окно, которое тоже получает WM_APP_MEDIA при изменениях (None: отписаться).
pub fn set_listener(hwnd: Option<HWND>) {
    LISTENER.store(hwnd.map(|h| h.0 as isize).unwrap_or(0), Ordering::Release);
}

#[derive(Clone, Default)]
pub struct Cover {
    pub gen: u64,
    pub w: u32,
    pub h: u32,
    pub pixels: Vec<u8>, // 32bpp premultiplied BGRA
}

#[derive(Clone, Default)]
pub struct MediaState {
    pub session: Option<Session>,
    pub has_session: bool,
    pub playing: bool,
    pub title: String,
    pub artist: String,
    pub app: String,
    pub cover: Option<Cover>,
    /// позиция и длина (секунды) на момент updated
    pub position: f64,
    pub duration: f64,
    pub updated: Option<Instant>,
    /// найдено запасным путём (звук + заголовок окна), а не через медиасессии Windows
    pub fallback: bool,
}

impl MediaState {
    pub fn display_title(&self) -> &str {
        let title = self.title.trim();
        if title.is_empty() { "Название трека недоступно" } else { title }
    }

    pub fn position_now(&self) -> f64 {
        let mut p = self.position;
        if self.playing {
            if let Some(t) = self.updated {
                p += t.elapsed().as_secs_f64();
            }
        }
        if self.duration > 0.0 {
            p.min(self.duration)
        } else {
            p
        }
    }
}

pub enum Cmd {
    Toggle,
    Next,
    Prev,
}

enum Request {
    Refresh,
    Control(Session, Cmd),
}

fn send_control(tx: &Sender<Request>, session: Option<&Session>, cmd: Cmd) {
    if let Some(session) = session {
        let _ = tx.send(Request::Control(session.clone(), cmd));
    }
}

pub struct Media {
    pub state: Arc<Mutex<MediaState>>,
    tx: Sender<Request>,
}

impl Media {
    #[cfg(test)]
    pub(crate) fn empty_for_test() -> Media {
        let (tx, _) = channel::<Request>();
        Media { state: Arc::new(Mutex::new(MediaState::default())), tx }
    }
    pub fn start(hwnd: HWND) -> Media {
        let state = Arc::new(Mutex::new(MediaState::default()));
        let (tx, rx) = channel::<Request>();
        let st = state.clone();
        let tx2 = tx.clone();
        let hwnd_raw = hwnd.0 as isize;
        std::thread::Builder::new()
            .name("media".into())
            .spawn(move || {
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                }
                let notify = move || unsafe {
                    let _ = PostMessageW(Some(HWND(hwnd_raw as *mut _)), WM_APP_MEDIA, WPARAM(0), LPARAM(0));
                    let extra = LISTENER.load(Ordering::Acquire);
                    if extra != 0 {
                        let _ = PostMessageW(Some(HWND(extra as *mut _)), WM_APP_MEDIA, WPARAM(0), LPARAM(0));
                    }
                };
                let mgr = loop {
                    match GlobalSystemMediaTransportControlsSessionManager::RequestAsync().and_then(|op| op.join()) {
                        Ok(m) => break m,
                        Err(e) => {
                            log(&format!("media: менеджер сессий недоступен: {e}"));
                            std::thread::sleep(Duration::from_secs(10));
                        }
                    }
                };
                {
                    let t = tx2.clone();
                    let _ = mgr.CurrentSessionChanged(&TypedEventHandler::new(move |_, _| {
                        let _ = t.send(Request::Refresh);
                        Ok(())
                    }));
                    // сессии появляются и пропадают не только у «текущей»: выбираем сами (см. pick_session)
                    let t = tx2.clone();
                    let _ = mgr.SessionsChanged(&TypedEventHandler::new(move |_, _| {
                        let _ = t.send(Request::Refresh);
                        Ok(())
                    }));
                }
                let mut session: Option<GlobalSystemMediaTransportControlsSession> = None;
                let mut tokens: (i64, i64, i64) = (0, 0, 0);
                let mut last_cover_key = String::new();
                let mut cover_gen = 0u64;
                // запасной путь: какое приложение играло и когда его было слышно в последний раз
                let mut fb_exe: Option<String> = None;
                let mut fb_heard: Option<Instant> = None;
                loop {
                    let selected = pick_session(&mgr, session.as_ref());
                    let cur = selected.as_ref().map(|(s, ..)| s.clone());
                    let same = cur == session;
                    if !same {
                        if let Some(old) = &session {
                            let _ = old.RemoveMediaPropertiesChanged(tokens.0);
                            let _ = old.RemovePlaybackInfoChanged(tokens.1);
                            let _ = old.RemoveTimelinePropertiesChanged(tokens.2);
                        }
                        if let Some(s) = &cur {
                            let (a, b, c) = (tx2.clone(), tx2.clone(), tx2.clone());
                            tokens.0 = s
                                .MediaPropertiesChanged(&TypedEventHandler::new(move |_, _| {
                                    let _ = a.send(Request::Refresh);
                                    Ok(())
                                }))
                                .unwrap_or(0);
                            tokens.1 = s
                                .PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| {
                                    let _ = b.send(Request::Refresh);
                                    Ok(())
                                }))
                                .unwrap_or(0);
                            tokens.2 = s
                                .TimelinePropertiesChanged(&TypedEventHandler::new(move |_, _| {
                                    let _ = c.send(Request::Refresh);
                                    Ok(())
                                }))
                                .unwrap_or(0);
                        }
                        session = cur;
                    }
                    let mut ns = MediaState::default();
                    if let Some((s, props, app, title, playing)) = selected {
                        ns.session = Some(s.clone());
                        ns.has_session = true;
                        ns.app = app;
                        ns.playing = playing;
                        if let Ok(tl) = s.GetTimelineProperties() {
                            let pos = tl.Position().map(|t| t.duration).unwrap_or(0) as f64 / 1e7;
                            let end = tl.EndTime().map(|t| t.duration).unwrap_or(0) as f64 / 1e7;
                            let start = tl.StartTime().map(|t| t.duration).unwrap_or(0) as f64 / 1e7;
                            ns.duration = (end - start).max(0.0);
                            ns.position = (pos - start).max(0.0);
                            // LastUpdatedTime: сколько прошло с обновления позиции
                            let age = tl
                                .LastUpdatedTime()
                                .ok()
                                .map(|d| filetime_age_secs(d.universal_time))
                                .unwrap_or(0.0);
                            if ns.playing && age > 0.0 && age < 3600.0 {
                                ns.position += age;
                            }
                            ns.updated = Some(Instant::now());
                        }
                        {
                            ns.title = title;
                            ns.artist = if ns.title.is_empty() { "Яндекс Музыка".into() } else { props.Artist().map(|h| h.to_string_lossy()).unwrap_or_default() };
                            let key = format!("{}\u{1}{}\u{1}{}", ns.app, ns.title, ns.artist);
                            if !same || key != last_cover_key {
                                last_cover_key = key;
                                cover_gen += 1;
                                ns.cover = if ns.title.is_empty() { None } else { props
                                    .Thumbnail()
                                    .ok()
                                    .and_then(|r| read_cover(&r, cover_gen).ok()) };
                            } else {
                                ns.cover = st.lock().unwrap().cover.clone();
                            }
                        }
                    }
                    // Звучащая вкладка без GSMTC важнее оставшейся на паузе карточки.
                    if !ns.playing {
                        match crate::sound::detect(fb_exe.as_deref()) {
                            Some(f) => {
                                if fb_exe.as_deref() != Some(f.exe.as_str()) {
                                    fb_heard = None;
                                }
                                if f.audible {
                                    fb_heard = Some(Instant::now());
                                }
                                // тишина в ролике бывает: «играет», если звук был за последние 2.5 с
                                let recent = fb_heard.map(|t| t.elapsed() < Duration::from_millis(2500)).unwrap_or(false);
                                // на паузе держим карточку 2 минуты, пока вкладка открыта
                                let alive = fb_heard.map(|t| t.elapsed() < Duration::from_secs(120)).unwrap_or(false);
                                if (!ns.has_session && alive) || (recent && (f.audible || fb_exe.is_some())) {
                                    fb_exe = Some(f.exe.clone());
                                    ns = MediaState {
                                        has_session: true,
                                        playing: recent,
                                        title: f.title,
                                        artist: f.source,
                                        app: f.exe,
                                        updated: Some(Instant::now()),
                                        fallback: true,
                                        ..Default::default()
                                    };
                                } else if !alive {
                                    fb_exe = None;
                                }
                            }
                            None => {
                                fb_exe = None;
                                fb_heard = None;
                            }
                        }
                    } else {
                        fb_exe = None;
                        fb_heard = None;
                    }
                    {
                        let mut g = st.lock().unwrap();
                        let changed = g.title != ns.title
                            || g.session != ns.session
                            || g.app != ns.app
                            || g.fallback != ns.fallback
                            || g.artist != ns.artist
                            || g.playing != ns.playing
                            || g.has_session != ns.has_session
                            || g.cover.as_ref().map(|c| c.gen) != ns.cover.as_ref().map(|c| c.gen)
                            || (g.duration - ns.duration).abs() > 0.5
                            || (g.position_now() - ns.position).abs() > 1.5;
                        *g = ns;
                        if changed {
                            notify();
                        }
                    }
                    // в запасном режиме событий нет: опрашиваем чаще
                    let wait = if fb_exe.is_some() { 700 } else if session.is_none() { 2500 } else { 5000 };
                    match rx.recv_timeout(Duration::from_millis(wait)) {
                        Ok(Request::Refresh) | Err(RecvTimeoutError::Timeout) => {}
                        Ok(Request::Control(target, c)) => {
                            if let Some(s) = sessions(&mgr).into_iter().find(|s| s == &target) {
                                match run_control(&s, c) {
                                    Ok(true) => {}
                                    Ok(false) => log("медиа: показанная сессия отклонила команду"),
                                    Err(e) => log(&format!("медиа: команда не выполнилась: {e}")),
                                }
                            }
                        }
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
            })
            .expect("media thread");
        if let Ok(mut g) = SHARED.lock() {
            *g = Some((state.clone(), tx.clone()));
        }
        Media { state, tx }
    }

    pub fn send(&self, session: Option<&Session>, c: Cmd) {
        send_control(&self.tx, session, c);
    }
}

pub type Session = GlobalSystemMediaTransportControlsSession;

fn run_control(s: &Session, cmd: Cmd) -> windows::core::Result<bool> {
    match cmd {
        Cmd::Next => s.TrySkipNextAsync()?.join(),
        Cmd::Prev => s.TrySkipPreviousAsync()?.join(),
        Cmd::Toggle => {
            if s.TryTogglePlayPauseAsync()?.join()? {
                return Ok(true);
            }
            // Некоторые плееры публикуют отдельные кнопки Play и Pause.
            if session_playing(s) { s.TryPauseAsync()?.join() } else { s.TryPlayAsync()?.join() }
        }
    }
}

/// Программы звонков и голосовых чатов: их медиасессии (звуки и голос Discord, звонки) не музыка.
pub const NOT_MUSIC: [&str; 8] = ["discord", "teams", "zoom", "skype", "whatsapp", "viber", "slack", "webex"];

/// Служебные webview-сессии без нормального имени: Tauri/Electron-приложения отдают
/// AppUserModelId вроде «tauri.localhost» или адрес. В чёлке это выглядит как мусор, отбрасываем.
pub const JUNK_SOURCE: [&str; 4] = ["localhost", "tauri", "://", "127.0.0.1"];

/// Можно ли считать медиасессию этой программы музыкой (по AppUserModelId, без учёта регистра).
pub fn is_music_app(aumid: &str) -> bool {
    let a = aumid.to_lowercase();
    !NOT_MUSIC.iter().any(|b| a.contains(b)) && !JUNK_SOURCE.iter().any(|b| a.contains(b))
}

fn session_playing(s: &Session) -> bool {
    s.GetPlaybackInfo()
        .and_then(|p| p.PlaybackStatus())
        .map(|p| p == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing)
        .unwrap_or(false)
}

fn sessions(mgr: &GlobalSystemMediaTransportControlsSessionManager) -> Vec<Session> {
    let Ok(list) = mgr.GetSessions() else { return Vec::new() };
    (0..list.Size().unwrap_or(0)).filter_map(|i| list.GetAt(i).ok()).collect()
}

/// Диагностика: в журнал попадает список медиасессий Windows (приложение, статус, отфильтрована ли), но только при изменении.
fn log_sessions(list: &[Session]) {
    static LAST: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
    let mut parts = Vec::new();
    for s in list {
        let app = s.SourceAppUserModelId().map(|h| h.to_string_lossy()).unwrap_or_default();
        let status = if session_playing(s) { "играет" } else { "пауза" };
        let skipped = if app.trim().is_empty() || !is_music_app(&app) { ", отброшена фильтром" } else { "" };
        parts.push(format!("{app} ({status}{skipped})"));
    }
    let line = if parts.is_empty() { "нет сессий".to_string() } else { parts.join("; ") };
    let mut last = LAST.lock().unwrap();
    if *last != line {
        log(&format!("media: сессии SMTC: {line}"));
        *last = line;
    }
}

/// A generic Yandex Music landing-page caption is not track metadata. Keep it
/// recognizable and distinct from a real title, even when the browser is playing.
pub(crate) fn generic_yandex_title(title: &str, source: &str) -> bool {
    let title = title.trim().to_lowercase();
    let source = source.to_lowercase();
    let known = title.contains("яндекс музыка") || title.contains("yandex music")
        || source.contains("яндекс музыка") || source.contains("yandex music") || source.contains("yandexmusic") || source.contains("yandex.music");
    let plain = title.trim_matches(|c: char| c.is_whitespace() || ".!—-|".contains(c));
    let search_caption = plain.starts_with("поиск музыки") && (plain.contains("подкаст") || plain.contains("аудио"));
    (known && (search_caption || matches!(plain, "" | "яндекс музыка" | "yandex music"))) || search_caption
}

/// Real playing metadata wins over a generic playing caption. Among valid
/// tracks keep the same session if possible, then the Windows current session.
fn pick_session(mgr: &GlobalSystemMediaTransportControlsSessionManager, previous: Option<&Session>)
    -> Option<(Session, GlobalSystemMediaTransportControlsSessionMediaProperties, String, String, bool)>
{
    let current = mgr.GetCurrentSession().ok();
    let mut available = sessions(mgr);
    if let Some(s) = current.as_ref().filter(|s| !available.contains(s)) {
        available.push(s.clone());
    }
    log_sessions(&available);
    let mut candidates: Vec<_> = available.into_iter().filter_map(|s| {
        let app = s.SourceAppUserModelId().ok()?.to_string_lossy();
        if app.trim().is_empty() || !is_music_app(&app) {
            return None;
        }
        let playing = session_playing(&s);
        let priority = (playing, previous == Some(&s), current.as_ref() == Some(&s));
        Some((priority, s, app))
    }).collect();
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    let mut generic_fallback = None;
    for ((playing, ..), s, app) in candidates {
        if generic_fallback.as_ref().is_some_and(|(_, _, _, _, was_playing)| *was_playing && !playing) {
            break;
        }
        let Ok(props) = s.TryGetMediaPropertiesAsync().and_then(|op| op.join()) else { continue };
        let Ok(title) = props.Title().map(|t| t.to_string_lossy()) else { continue };
        if generic_yandex_title(&title, &app) {
            if generic_fallback.is_none() {
                generic_fallback = Some((s, props, app, String::new(), playing));
            }
        } else if !title.trim().is_empty() {
            return Some((s, props, app, title, playing));
        }
    }
    generic_fallback
}

fn filetime_age_secs(universal_time_100ns: i64) -> f64 {
    // UniversalTime: 100-нс интервалы с 1601-01-01
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i128 / 100)
        .unwrap_or(0)
        + 116_444_736_000_000_000i128;
    ((now - universal_time_100ns as i128) as f64) / 1e7
}

fn read_cover(r: &windows::Storage::Streams::IRandomAccessStreamReference, gen: u64) -> windows::core::Result<Cover> {
    let stream = r.OpenReadAsync()?.join()?;
    let size = stream.Size()? as u32;
    if size == 0 || size > 20_000_000 {
        return Err(windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL));
    }
    let input: IInputStream = stream.cast()?;
    let reader = DataReader::CreateDataReader(&input)?;
    let got = reader.LoadAsync(size)?.join()?;
    let mut buf = vec![0u8; got as usize];
    reader.ReadBytes(&mut buf)?;
    decode_image(&buf, COVER, gen)
}

pub fn decode_image(bytes: &[u8], side: u32, gen: u64) -> windows::core::Result<Cover> {
    unsafe {
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let stream = wic.CreateStream()?;
        stream.InitializeFromMemory(bytes)?;
        let dec = wic.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)?;
        let frame = dec.GetFrame(0)?;
        let (mut w, mut h) = (0u32, 0u32);
        frame.GetSize(&mut w, &mut h)?;
        // квадрат по центру (обложки бывают 16:9 у видео)
        let s = w.min(h).max(1);
        let clip = wic.CreateBitmapClipper()?;
        let rc = WICRect { X: ((w - s) / 2) as i32, Y: ((h - s) / 2) as i32, Width: s as i32, Height: s as i32 };
        clip.Initialize(&frame, &rc)?;
        let scaler = wic.CreateBitmapScaler()?;
        scaler.Initialize(&clip, side, side, WICBitmapInterpolationModeHighQualityCubic)?;
        let conv = wic.CreateFormatConverter()?;
        conv.Initialize(&scaler, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;
        let mut px = vec![0u8; (side * side * 4) as usize];
        conv.CopyPixels(std::ptr::null(), side * 4, &mut px)?;
        Ok(Cover { gen, w: side, h: side, pixels: px })
    }
}

pub fn log(s: &str) {
    crate::log(s);
}

#[allow(dead_code)]
fn _h(s: &str) -> HSTRING {
    HSTRING::from(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qa27_yandex_generic_caption_is_not_track() {
        assert!(generic_yandex_title("Поиск музыки, подкастов, аудио — Яндекс Музыка", "browser.exe"));
        assert!(generic_yandex_title("Яндекс Музыка", "browser.exe"));
        assert!(generic_yandex_title("", "Yandex.Music"));
        assert!(!generic_yandex_title("Синтетический тестовый трек", "Yandex.Music"));
        assert!(!generic_yandex_title("Трек", "Spotify.exe"));
    }

    #[test]
    fn media_discord_is_not_music() {
        assert!(!is_music_app("com.squirrel.Discord.Discord"));
        assert!(!is_music_app("Discord.exe"));
        assert!(!is_music_app("MSTeams_8wekyb3d8bbwe!MSTeams"));
        assert!(is_music_app("Spotify.exe"));
        assert!(is_music_app("Yandex.Music"));
        assert!(!is_music_app("tauri.localhost"));
        assert!(!is_music_app("https://127.0.0.1"));
        assert!(is_music_app("TelegramDesktop"), "плеер Telegram может играть музыку (звонки без названия отсекаются отдельно)");
        assert!(is_music_app("Chrome"));
        assert!(is_music_app("chrome.exe"));
        assert!(is_music_app("Chrome._crx_example"));
        assert!(is_music_app("firefox.exe"));
        assert!(is_music_app("browser.exe"));
    }
}
