//! Запасной путь для приложений, которые не отдают медиа в Windows (например, Яндекс Браузер):
//! кто сейчас играет звук (аудиосессии устройства по умолчанию) и что написано в заголовке его окна.
//! Срабатывает только для медиасайтов в браузерах и для известных плееров: звук игры или Дискорда не считается музыкой.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::core::{Interface, Result, BOOL, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::WindowsAndMessaging::*;

/// Приложение, у которого сейчас открыт звуковой поток.
pub struct Sounding {
    pub exe: String,
    pub peak: f32,
}

/// Что нашли: название, источник (сайт или плеер), имя exe и слышно ли его прямо сейчас.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub title: String,
    pub source: String,
    pub exe: String,
    pub audible: bool,
}

const BROWSERS: [&str; 9] = ["browser.exe", "chrome.exe", "msedge.exe", "firefox.exe", "opera.exe", "vivaldi.exe", "brave.exe", "yandex.exe", "zen.exe"];
const PLAYERS: [(&str, &str); 8] = [
    ("potplayermini64.exe", "PotPlayer"),
    ("potplayermini.exe", "PotPlayer"),
    ("mpc-hc64.exe", "MPC-HC"),
    ("mpc-be64.exe", "MPC-BE"),
    ("aimp.exe", "AIMP"),
    ("foobar2000.exe", "foobar2000"),
    ("vlc.exe", "VLC"),
    ("mpv.exe", "mpv"),
];
/// (что искать в заголовке вкладки, как показать источник)
const SITES: [(&str, &str); 11] = [
    ("YouTube Music", "YouTube Music"),
    ("YouTube", "YouTube"),
    ("Twitch", "Twitch"),
    ("VK Видео", "VK Видео"),
    ("ВКонтакте", "ВКонтакте"),
    ("Яндекс Музыка", "Яндекс Музыка"),
    ("SoundCloud", "SoundCloud"),
    ("RUTUBE", "RUTUBE"),
    ("Кинопоиск", "Кинопоиск"),
    ("Spotify", "Spotify"),
    ("Аниме", "Аниме"),
];

fn exe_name(pid: u32) -> String {
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut buf = [0u16; 520];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(h);
        if !ok {
            return String::new();
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        path.rsplit('\\').next().unwrap_or("").to_lowercase()
    }
}

/// Все приложения, которые сейчас держат активный звуковой поток (кроме нас и системных звуков).
pub fn sounding() -> Result<Vec<Sounding>> {
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let dev = en.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let mgr: IAudioSessionManager2 = dev.Activate(CLSCTX_ALL, None)?;
        let list = mgr.GetSessionEnumerator()?;
        let n = list.GetCount()?;
        let me = GetCurrentProcessId();
        let mut out = Vec::new();
        for i in 0..n {
            let Ok(ctl) = list.GetSession(i) else { continue };
            if ctl.GetState().map(|s| s != AudioSessionStateActive).unwrap_or(true) {
                continue;
            }
            let Ok(c2) = ctl.cast::<IAudioSessionControl2>() else { continue };
            let pid = c2.GetProcessId().unwrap_or(0);
            if pid == 0 || pid == me {
                continue; // 0 = системные звуки
            }
            let peak = ctl.cast::<IAudioMeterInformation>().ok().and_then(|m| m.GetPeakValue().ok()).unwrap_or(0.0);
            let exe = exe_name(pid);
            if !exe.is_empty() {
                out.push(Sounding { exe, peak });
            }
        }
        Ok(out)
    }
}

struct EnumCtx {
    wins: Vec<(u32, String)>,
}

unsafe extern "system" fn enum_cb(h: HWND, l: LPARAM) -> BOOL {
    let ctx = &mut *(l.0 as *mut EnumCtx);
    if IsWindowVisible(h).as_bool() {
        let mut buf = [0u16; 512];
        let n = GetWindowTextW(h, &mut buf);
        if n > 0 {
            let mut pid = 0u32;
            GetWindowThreadProcessId(h, Some(&mut pid));
            ctx.wins.push((pid, String::from_utf16_lossy(&buf[..n as usize])));
        }
    }
    BOOL(1)
}

/// Заголовки видимых окон по имени exe (порядок: сверху вниз по Z).
fn window_titles() -> HashMap<String, Vec<String>> {
    let mut ctx = EnumCtx { wins: Vec::new() };
    unsafe {
        let _ = EnumWindows(Some(enum_cb), LPARAM(&mut ctx as *mut EnumCtx as isize));
    }
    let mut names: HashMap<u32, String> = HashMap::new();
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for (pid, title) in ctx.wins {
        let exe = names.entry(pid).or_insert_with(|| exe_name(pid)).clone();
        out.entry(exe).or_default().push(title);
    }
    out
}

/// «(3) Название ролика - YouTube, группа Вкладки окна — Яндекс Браузер» -> («Название ролика», «YouTube»)
pub fn parse_browser_title(raw: &str) -> Option<(String, String)> {
    let mut t = raw.trim();
    // счётчик уведомлений в начале: «(3) »
    if t.starts_with('(') {
        if let Some(end) = t.find(") ") {
            if t[1..end].chars().all(|c| c.is_ascii_digit()) {
                t = &t[end + 2..];
            }
        }
    }
    for (needle, source) in SITES {
        if let Some(pos) = t.find(needle) {
            let mut title = t[..pos].trim_end();
            for sep in [" - ", " — ", " | ", " – ", " · "] {
                if let Some(s) = title.strip_suffix(sep.trim_end()) {
                    title = s.trim_end();
                }
                if let Some(s) = title.strip_suffix(sep) {
                    title = s;
                }
            }
            let title = title.trim().trim_end_matches(['-', '—', '|', '–', '·']).trim();
            if title.is_empty() {
                return Some((source.to_string(), String::new()));
            }
            return Some((title.to_string(), source.to_string()));
        }
    }
    None
}

fn parse_player_title(raw: &str, player: &str) -> String {
    let mut t = raw.trim();
    for sep in [" - ", " — "] {
        if let Some(pos) = t.rfind(sep) {
            if t[pos + sep.len()..].to_lowercase().contains(&player.to_lowercase()) {
                t = &t[..pos];
            }
        }
    }
    t.trim().to_string()
}

/// Ищет, что сейчас играет в обход медиасессий Windows.
/// `last_exe`: приложение, которое играло в прошлый раз (оно остаётся «на паузе», пока окно на месте).
pub fn detect(last_exe: Option<&str>) -> Option<Found> {
    let snd = sounding().unwrap_or_default();
    let mut audible: HashMap<&str, f32> = HashMap::new();
    for s in &snd {
        let e = audible.entry(s.exe.as_str()).or_insert(0.0);
        *e = e.max(s.peak);
    }
    let mut candidates: Vec<String> = audible.keys().map(|s| s.to_string()).collect();
    if let Some(l) = last_exe {
        if !candidates.iter().any(|c| c == l) {
            candidates.push(l.to_string());
        }
    }
    // только браузеры и плееры; если таких нет, окна не перебираем вовсе (это дорого)
    candidates.retain(|c| BROWSERS.contains(&c.as_str()) || PLAYERS.iter().any(|(e, _)| e == c));
    if candidates.is_empty() {
        return None;
    }
    let titles = window_titles();
    // сначала то, что реально звучит громче
    candidates.sort_by(|a, b| audible.get(b.as_str()).unwrap_or(&-1.0).partial_cmp(audible.get(a.as_str()).unwrap_or(&-1.0)).unwrap_or(std::cmp::Ordering::Equal));
    for exe in candidates {
        let peak = *audible.get(exe.as_str()).unwrap_or(&0.0);
        let Some(wins) = titles.get(&exe) else { continue };
        if BROWSERS.contains(&exe.as_str()) {
            if let Some((title, source)) = wins.iter().find_map(|w| parse_browser_title(w)) {
                return Some(Found { title, source, exe, audible: peak > 0.0005 });
            }
        } else if let Some((_, player)) = PLAYERS.iter().find(|(e, _)| *e == exe) {
            if let Some(w) = wins.first() {
                let title = parse_player_title(w, player);
                return Some(Found { title, source: player.to_string(), exe, audible: peak > 0.0005 });
            }
        }
    }
    None
}

// ---------------- звук при изменении громкости ----------------

/// Ключ в settings.txt: «Звук при изменении громкости» (по умолчанию включён).
pub const VOLUME_TICK: &str = "volume_tick";
/// Тишина после последнего изменения, после которой играет «тук» (и минимальный интервал между «туками»).
const TICK_QUIET_MS: u64 = 120;

struct TickState {
    deadline: Option<Instant>,
    running: bool,
}

static TICK: Mutex<TickState> = Mutex::new(TickState { deadline: None, running: false });
/// Ползунок сейчас тащат: «тук» ждёт отпускания.
static TICK_HOLD: AtomicBool = AtomicBool::new(false);
static TICK_WAV: OnceLock<Vec<u8>> = OnceLock::new();

/// Мягкий «тук» со спадом частоты за 45 мс.
fn tick_wav() -> Vec<u8> {
    const RATE: u32 = 44_100;
    const N: u32 = RATE * 45 / 1000;
    let data = N * 2;
    let mut w = Vec::with_capacity(44 + data as usize);
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + data).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&RATE.to_le_bytes());
    w.extend_from_slice(&(RATE * 2).to_le_bytes());
    w.extend_from_slice(&2u16.to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&data.to_le_bytes());
    let end = (N - 1) as f32 / RATE as f32;
    let fade = |x: f32| (1.0 - (std::f32::consts::PI * x.clamp(0.0, 1.0)).cos()) * 0.5;
    for i in 0..N {
        let t = i as f32 / RATE as f32;
        let envelope = fade(t / 0.002) * (-t / 0.012).exp() * fade((end - t) / 0.008);
        // Интеграл линейного спада частоты с 1100 до 650 Гц даёт непрерывную фазу.
        let phase = std::f32::consts::TAU * t * (1100.0 + 0.5 * (650.0 - 1100.0) * t / end);
        let wave = phase.sin() + 0.12 * (2.0 * phase).sin();
        // С этой огибающей пиковый уровень около -18 dBFS.
        let sample = (wave * envelope * 0.145 * i16::MAX as f32) as i16;
        w.extend_from_slice(&sample.to_le_bytes());
    }
    w
}

fn tick_enabled() -> bool {
    crate::setting(VOLUME_TICK).map(|v| v.trim() != "0").unwrap_or(true)
}

fn play_tick() {
    if !tick_enabled() {
        return;
    }
    let wav = TICK_WAV.get_or_init(tick_wav);
    unsafe {
        // Громкость потока уже масштабируется новой общей громкостью устройства.
        // SND_MEMORY + SND_ASYNC: буфер статический, живёт до конца программы
        let _ = PlaySoundW(PCWSTR(wav.as_ptr() as *const u16), None, SND_MEMORY | SND_ASYNC | SND_NODEFAULT);
    }
}

/// Ползунок громкости взяли (true) или отпустили (false). «Тук» играет только после отпускания.
pub fn volume_tick_hold(hold: bool) {
    TICK_HOLD.store(hold, Ordering::Release);
}

/// Громкость изменили из панели или колёсиком: сыграть «тук» уже с новой громкостью.
/// Пачка вызовов подряд (колёсико, перетаскивание) даёт один звук через 120 мс после последнего.
pub fn volume_tick_request() {
    let spawn = {
        let Ok(mut st) = TICK.lock() else { return };
        st.deadline = Some(Instant::now() + Duration::from_millis(TICK_QUIET_MS));
        !std::mem::replace(&mut st.running, true)
    };
    if !spawn {
        return;
    }
    let started = std::thread::Builder::new().name("volume-tick".into()).spawn(|| loop {
        std::thread::sleep(Duration::from_millis(15));
        let fire = {
            let Ok(mut st) = TICK.lock() else { return };
            match st.deadline {
                // ползунок держат: ждём отпускания (но не дольше 2 с на случай потерянного отпускания)
                Some(d) if Instant::now() >= d && (!TICK_HOLD.load(Ordering::Acquire) || Instant::now() >= d + Duration::from_secs(2)) => {
                    st.deadline = None;
                    st.running = false;
                    true
                }
                Some(_) => false,
                None => {
                    st.running = false;
                    return;
                }
            }
        };
        if fire {
            play_tick();
            return;
        }
    });
    if started.is_err() {
        if let Ok(mut st) = TICK.lock() {
            st.running = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yandex_youtube() {
        let r = parse_browser_title("(3) Обзор новой музыки - YouTube, группа Вкладки окна  — Яндекс Браузер");
        assert_eq!(r, Some(("Обзор новой музыки".into(), "YouTube".into())));
    }

    #[test]
    fn chrome_youtube() {
        let r = parse_browser_title("Lo-fi beats - YouTube - Google Chrome");
        assert_eq!(r, Some(("Lo-fi beats".into(), "YouTube".into())));
    }

    #[test]
    fn not_media() {
        assert_eq!(parse_browser_title("GitHub - Яндекс Браузер"), None);
    }
}
