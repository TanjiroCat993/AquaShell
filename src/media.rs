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
static SHARED: Mutex<Option<(Arc<Mutex<MediaState>>, Sender<Cmd>)>> = Mutex::new(None);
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
pub fn command(c: Cmd) {
    if let Ok(g) = SHARED.lock() {
        if let Some((_, tx)) = g.as_ref() {
            let _ = tx.send(c);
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
    Refresh,
    Toggle,
    Next,
    Prev,
}

pub struct Media {
    pub state: Arc<Mutex<MediaState>>,
    tx: Sender<Cmd>,
}

impl Media {
    pub fn start(hwnd: HWND) -> Media {
        let state = Arc::new(Mutex::new(MediaState::default()));
        let (tx, rx) = channel::<Cmd>();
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
                        let _ = t.send(Cmd::Refresh);
                        Ok(())
                    }));
                }
                let mut session: Option<GlobalSystemMediaTransportControlsSession> = None;
                let mut tokens: (i64, i64, i64) = (0, 0, 0);
                let mut last_cover_key = String::new();
                let mut cover_gen = 0u64;
                let mut pending = true;
                // запасной путь: какое приложение играло и когда его было слышно в последний раз
                let mut fb_exe: Option<String> = None;
                let mut fb_heard: Option<Instant> = None;
                loop {
                    if pending {
                        pending = false;
                        let cur = mgr.GetCurrentSession().ok();
                        let same = match (&cur, &session) {
                            (Some(a), Some(b)) => a.as_raw() == b.as_raw(),
                            (None, None) => true,
                            _ => false,
                        };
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
                                        let _ = a.send(Cmd::Refresh);
                                        Ok(())
                                    }))
                                    .unwrap_or(0);
                                tokens.1 = s
                                    .PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| {
                                        let _ = b.send(Cmd::Refresh);
                                        Ok(())
                                    }))
                                    .unwrap_or(0);
                                tokens.2 = s
                                    .TimelinePropertiesChanged(&TypedEventHandler::new(move |_, _| {
                                        let _ = c.send(Cmd::Refresh);
                                        Ok(())
                                    }))
                                    .unwrap_or(0);
                            }
                            session = cur;
                        }
                        let mut ns = MediaState::default();
                        if let Some(s) = &session {
                            ns.has_session = true;
                            ns.app = s.SourceAppUserModelId().map(|h| h.to_string_lossy()).unwrap_or_default();
                            if let Ok(pi) = s.GetPlaybackInfo() {
                                ns.playing = pi
                                    .PlaybackStatus()
                                    .map(|p| p == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing)
                                    .unwrap_or(false);
                            }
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
                            if let Ok(props) = s.TryGetMediaPropertiesAsync().and_then(|op| op.join()) {
                                ns.title = props.Title().map(|h| h.to_string_lossy()).unwrap_or_default();
                                ns.artist = props.Artist().map(|h| h.to_string_lossy()).unwrap_or_default();
                                let key = format!("{}\u{1}{}\u{1}{}", ns.app, ns.title, ns.artist);
                                if key != last_cover_key {
                                    last_cover_key = key;
                                    cover_gen += 1;
                                    ns.cover = props
                                        .Thumbnail()
                                        .ok()
                                        .and_then(|r| read_cover(&r, cover_gen).ok());
                                } else {
                                    ns.cover = st.lock().unwrap().cover.clone();
                                }
                            }
                        }
                        // браузер не отдаёт медиа в Windows (Яндекс Браузер): смотрим, кто звучит, и заголовок вкладки
                        if session.is_none() || !ns.playing {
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
                                    if recent || (alive && session.is_none()) {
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
                        }
                        {
                            let mut g = st.lock().unwrap();
                            let changed = g.title != ns.title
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
                    }
                    // в запасном режиме событий нет: опрашиваем чаще
                    let fb_mode = fb_exe.is_some() || session.is_none();
                    let wait = if fb_exe.is_some() { 700 } else if fb_mode { 2500 } else { 5000 };
                    match rx.recv_timeout(Duration::from_millis(wait)) {
                        Ok(Cmd::Refresh) => pending = true,
                        Ok(c) if st.lock().unwrap().fallback => {
                            use windows::Win32::UI::Input::KeyboardAndMouse::*;
                            crate::sound::media_key(match c {
                                Cmd::Next => VK_MEDIA_NEXT_TRACK,
                                Cmd::Prev => VK_MEDIA_PREV_TRACK,
                                _ => VK_MEDIA_PLAY_PAUSE,
                            });
                            std::thread::sleep(Duration::from_millis(300));
                            pending = true;
                        }
                        Ok(c) => {
                            if let Some(s) = &session {
                                let r = match c {
                                    Cmd::Toggle => s.TryTogglePlayPauseAsync(),
                                    Cmd::Next => s.TrySkipNextAsync(),
                                    Cmd::Prev => s.TrySkipPreviousAsync(),
                                    Cmd::Refresh => unreachable!(),
                                };
                                if let Ok(op) = r {
                                    let _ = op.join();
                                }
                            }
                            pending = true;
                        }
                        // сверяемся сами: не все плееры шлют события
                        Err(RecvTimeoutError::Timeout) => pending = true,
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                    // события часто приходят пачкой: собираем их за 60 мс
                    std::thread::sleep(Duration::from_millis(60));
                    while let Ok(c) = rx.try_recv() {
                        match c {
                            Cmd::Refresh => pending = true,
                            other => {
                                let _ = tx2.send(other);
                                break;
                            }
                        }
                    }
                }
            })
            .expect("media thread");
        let _ = tx.send(Cmd::Refresh);
        if let Ok(mut g) = SHARED.lock() {
            *g = Some((state.clone(), tx.clone()));
        }
        Media { state, tx }
    }

    pub fn send(&self, c: Cmd) {
        let _ = self.tx.send(c);
    }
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
