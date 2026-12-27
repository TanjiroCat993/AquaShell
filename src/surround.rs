//! Связь с Surround 5.1 (surround51, Dolby Digital Live): только данные, без интерфейса.
//! Договор между программами: IPC.md в репозитории Surround51 (github.com/TanjiroCat993/Surround51).
//!
//! 1. Подпись в реестре HKCU\Software\TanjiroCat\Surround51 (пишет движок при каждом запуске).
//!    Surround настоящий, если `Signature` начинается с "S51·DDLIVE".
//! 2. Живой статус: %LOCALAPPDATA%\Surround51\status.json (раз в 500 мс). Движок считается запущенным,
//!    если открывается мьютекс Local_surround51_single и `updated_ms` не старше 3 секунд.
//! 3. Управление: speakers.ini в папке `Dir`; меняем одну строку, остальное (комментарии) сохраняем,
//!    сохраняем UTF-8 и исходную метку BOM, движок перечитывает файл раз в секунду.
//!
//! Всё читается с главного потока, но кеши за мьютексами: функции можно звать откуда угодно.
//! Регистр и файл читаются не чаще раза в ~300 мс.

#![allow(dead_code)]

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicU32, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0};
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};
use windows::Win32::System::Threading::{CreateMutexW, OpenMutexW, ReleaseMutex, WaitForSingleObject, SYNCHRONIZATION_ACCESS_RIGHTS};

use crate::discordrpc::json::{self, Val};

/// Начало подписи, по которому узнаём настоящий Surround.
pub const SIGNATURE_PREFIX: &str = "S51·DDLIVE";
/// как долго статус считается свежим
const FRESH_MS: u64 = 3000;
/// кеш чтения
const CACHE_MS: u128 = 300;
/// право SYNCHRONIZE для мьютекса
const SYNCHRONIZE: u32 = 0x0010_0000;

/// Подпись из реестра.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Info {
    pub signature: String,
    pub driver_name: String,
    pub version: String,
    pub exe_path: String,
    pub panel_path: String,
    pub dir: String,
    pub status_path: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Channel {
    pub id: String,
    pub name: String,
    /// None: тихо (ниже -90 дБ)
    pub level_db: Option<f32>,
    pub trim_db: f32,
    pub delay_ms: f32,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ActiveApp {
    pub exe: String,
    pub native51: bool,
    pub boost_db: f32,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AppSession {
    pub exe: String,
    pub native51: bool,
    pub peak: f32,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Settings {
    pub upmix: bool,
    pub rear_gain: f32,
    pub lfe_gain: f32,
    pub bass_move: bool,
    pub quiet_after_s: f32,
}

/// Разобранный status.json.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub signature: String,
    pub driver_name: String,
    pub version: String,
    pub pid: u32,
    pub updated_ms: u64,
    /// playing | silence | paused | waiting | starting | stopped
    pub state: String,
    /// ac3 | pcm
    pub output: String,
    pub bitrate_kbps: u32,
    pub capture_device: String,
    pub output_device: String,
    /// upmix | native | mixed | idle
    pub mode: String,
    /// раскладка источника: "2.0" | "5.1" | "7.1"; пусто, если старый движок поля не пишет
    pub source_layout: String,
    pub boost_db: f32,
    pub boost_auto: bool,
    pub channels: Vec<Channel>,
    pub active_app: Option<ActiveApp>,
    pub apps: Vec<AppSession>,
    pub settings: Settings,
}

impl Status {
    /// Прошло ли не больше 3 секунд с последнего обновления.
    pub fn fresh(&self) -> bool {
        self.fresh_at(now_ms())
    }

    fn fresh_at(&self, now: u64) -> bool {
        match now.checked_sub(self.updated_ms) {
            Some(age) => age <= FRESH_MS,
            None => self.updated_ms - now <= 5000,
        }
    }

    /// Звук идёт сейчас (состояние playing).
    pub fn playing(&self) -> bool {
        self.state == "playing"
    }

    /// Программа сама отдаёт 5.1 (режим native или mixed).
    pub fn native51(&self) -> bool {
        self.mode == "native" || self.mode == "mixed"
    }

    /// Источник отдаёт 7.1 (движок сводит его в 5.1).
    pub fn source_71(&self) -> bool {
        self.source_layout == "7.1"
    }

    /// Подпись режима: «7.1 → 5.1», если источник 7.1, иначе «5.1».
    pub fn mode_label(&self) -> &'static str {
        if self.source_71() {
            "7.1 → 5.1"
        } else {
            "5.1"
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

// ---------------- подпись (реестр) ----------------

fn reg_str(name: PCWSTR) -> String {
    let mut buf = [0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    let r = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, w!("Software\\TanjiroCat\\Surround51"), name, RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as *mut _), Some(&mut size))
    };
    if r != ERROR_SUCCESS {
        return String::new();
    }
    let n = (size as usize / 2).min(buf.len());
    String::from_utf16(&buf[..n]).unwrap_or_default().trim_end_matches('\0').to_string()
}

fn read_info() -> Info {
    Info {
        signature: reg_str(w!("Signature")),
        driver_name: reg_str(w!("DriverName")),
        version: reg_str(w!("Version")),
        exe_path: reg_str(w!("ExePath")),
        panel_path: reg_str(w!("PanelPath")),
        dir: reg_str(w!("Dir")),
        status_path: reg_str(w!("StatusPath")),
    }
}

static INFO_CACHE: Mutex<Option<(Instant, Info)>> = Mutex::new(None);

/// Подпись из реестра (пусто, если Surround не ставился). Кеш 300 мс.
pub fn info() -> Info {
    if let Ok(mut g) = INFO_CACHE.lock() {
        if let Some((t, i)) = g.as_ref() {
            if t.elapsed().as_millis() < CACHE_MS {
                return i.clone();
            }
        }
        let i = read_info();
        *g = Some((Instant::now(), i.clone()));
        return i;
    }
    read_info()
}

/// Подпись настоящая: Surround 5.1 от TanjiroCat установлен (хотя бы раз запускался).
pub fn is_installed() -> bool {
    info().signature.starts_with(SIGNATURE_PREFIX)
}

/// Красивое имя для меню: «Surround51 · Dolby Digital Live 5.1».
pub fn driver_name() -> String {
    let i = info();
    if i.driver_name.is_empty() {
        "Surround 5.1".to_string()
    } else {
        i.driver_name
    }
}

// ---------------- статус (status.json) ----------------

fn status_file(i: &Info) -> String {
    if !i.status_path.is_empty() {
        return i.status_path.clone();
    }
    std::env::var("LOCALAPPDATA").map(|d| format!("{d}\\Surround51\\status.json")).unwrap_or_default()
}

fn f32_of(v: &Val) -> f32 {
    v.num().map(|n| n as f32).unwrap_or(0.0)
}

fn string_of(v: &Val) -> String {
    v.str().unwrap_or("").to_string()
}

/// Разбор status.json. None, если это не JSON-объект.
pub fn parse_status(text: &str) -> Option<Status> {
    let text = text.trim_start_matches('\u{feff}');
    let v = json::parse(text)?;
    if !matches!(v, Val::Obj(_)) {
        return None;
    }
    let channels = match v.get("channels") {
        Val::Arr(a) => a
            .iter()
            .map(|c| Channel {
                id: string_of(c.get("id")),
                name: string_of(c.get("name")),
                level_db: c.get("level_db").num().map(|n| n as f32),
                trim_db: c.get("trim_db").num().map(|n| n as f32).unwrap_or(f32::NAN),
                delay_ms: f32_of(c.get("delay_ms")),
            })
            .collect(),
        _ => Vec::new(),
    };
    let active_app = match v.get("active_app") {
        a @ Val::Obj(_) => Some(ActiveApp { exe: string_of(a.get("exe")), native51: a.get("native51").bool().unwrap_or(false), boost_db: f32_of(a.get("boost_db")) }),
        _ => None,
    };
    let apps = match v.get("apps") {
        Val::Arr(a) => a.iter().map(|x| AppSession { exe: string_of(x.get("exe")), native51: x.get("native51").bool().unwrap_or(false), peak: f32_of(x.get("peak")) }).collect(),
        _ => Vec::new(),
    };
    let s = v.get("settings");
    Some(Status {
        signature: string_of(v.get("signature")),
        driver_name: string_of(v.get("driver_name")),
        version: string_of(v.get("version")),
        pid: v.get("pid").num().unwrap_or(0.0) as u32,
        updated_ms: v.get("updated_ms").num().unwrap_or(0.0).max(0.0) as u64,
        state: string_of(v.get("state")),
        output: string_of(v.get("output")),
        bitrate_kbps: v.get("bitrate_kbps").num().unwrap_or(0.0) as u32,
        capture_device: string_of(v.get("capture_device")),
        output_device: string_of(v.get("output_device")),
        mode: string_of(v.get("mode")),
        source_layout: string_of(v.get("source_layout")),
        boost_db: f32_of(v.get("boost_db")),
        boost_auto: v.get("boost_auto").bool().unwrap_or(false),
        channels,
        active_app,
        apps,
        settings: Settings {
            upmix: s.get("upmix").bool().unwrap_or(false),
            rear_gain: f32_of(s.get("rear_gain")),
            lfe_gain: f32_of(s.get("lfe_gain")),
            bass_move: s.get("bass_move").bool().unwrap_or(false),
            quiet_after_s: f32_of(s.get("quiet_after_s")),
        },
    })
}

static STATUS_CACHE: Mutex<Option<(Instant, Option<Status>)>> = Mutex::new(None);

fn read_status() -> Option<Status> {
    let path = status_file(&info());
    if path.is_empty() {
        return None;
    }
    parse_status(&std::fs::read_to_string(path).ok()?)
}

/// Свежий статус движка (None: файла нет, он не разобрался или устарел больше чем на 3 с). Кеш 300 мс.
pub fn status() -> Option<Status> {
    if let Ok(mut g) = STATUS_CACHE.lock() {
        if let Some((t, s)) = g.as_ref() {
            if t.elapsed().as_millis() < CACHE_MS {
                return s.as_ref().filter(|status| status.fresh()).cloned();
            }
        }
        let s = read_status().filter(|s| s.fresh());
        *g = Some((Instant::now(), s.clone()));
        return s;
    }
    read_status().filter(|s| s.fresh())
}

/// Открывается ли мьютекс движка Local_surround51_single.
fn mutex_exists() -> bool {
    unsafe {
        match OpenMutexW(SYNCHRONIZATION_ACCESS_RIGHTS(SYNCHRONIZE), false, w!("Local_surround51_single")) {
            Ok(h) => {
                let _ = CloseHandle(h);
                true
            }
            Err(_) => false,
        }
    }
}

/// Проверяем подпись, мьютекс и свежесть статуса движка.
pub fn is_running() -> bool {
    is_installed() && mutex_exists() && status().is_some_and(|status| status.state != "stopped" && status.signature == info().signature)
}

/// The IPC identifies the active capture endpoint by its exact friendly name.
fn capture_matches(capture: &str, endpoint: &str, matches: usize) -> bool {
    !capture.trim().is_empty() && matches == 1 && capture.trim().eq_ignore_ascii_case(endpoint.trim())
}

/// Read only the chosen endpoint and its configured mix format. Never initialize
/// a playback stream, set a default endpoint, or treat a global engine as active
/// for another device. Cache short-lived results for multiple UI consumers.
#[derive(Clone, Default)]
struct EndpointInfo {
    name: String,
    matching_names: usize,
    channels: u16,
    channel_mask: u32,
}
static ENDPOINT_CACHE: Mutex<Option<(Instant, u64, EndpointInfo)>> = Mutex::new(None);
static ENDPOINT_GENERATION: AtomicU64 = AtomicU64::new(1);
static SWITCHES: AtomicU32 = AtomicU32::new(0);

/// Callback-safe invalidation: never lock a COM query from inside its notification.
pub fn invalidate_endpoint() {
    ENDPOINT_GENERATION.fetch_add(1, Ordering::AcqRel);
}

pub fn endpoint_generation() -> u64 {
    ENDPOINT_GENERATION.load(Ordering::Acquire)
}

fn generation_matches(expected: u64, now: u64, pending_switches: u32) -> bool {
    expected == now && pending_switches == 0
}

pub fn generation_current(expected: u64) -> bool {
    generation_matches(expected, endpoint_generation(), SWITCHES.load(Ordering::Acquire))
}

pub struct EndpointChange;
pub fn begin_endpoint_change() -> EndpointChange {
    SWITCHES.fetch_add(1, Ordering::AcqRel);
    invalidate_endpoint();
    EndpointChange
}
impl Drop for EndpointChange {
    fn drop(&mut self) {
        invalidate_endpoint();
        SWITCHES.fetch_sub(1, Ordering::AcqRel);
    }
}

fn read_endpoint_info() -> Option<EndpointInfo> {
    use windows::Win32::Media::Audio::*;
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::System::Com::*;
    use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc};
    unsafe fn name(dev: &IMMDevice) -> Option<String> {
        let store = dev.OpenPropertyStore(STGM_READ).ok()?;
        let mut pv = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
        let result = PropVariantToStringAlloc(&pv).ok().map(|p| {
            let v = p.to_string().unwrap_or_default();
            CoTaskMemFree(Some(p.0.cast()));
            v
        });
        let _ = PropVariantClear(&mut pv);
        result
    }
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let dev = en.GetDefaultAudioEndpoint(eRender, eConsole).ok()?;
        let friendly = name(&dev)?;
        let coll = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE).ok()?;
        let mut matching_names = 0;
        for i in 0..coll.GetCount().ok()? {
            if coll.Item(i).ok().and_then(|d| name(&d)).is_some_and(|n| n.trim().eq_ignore_ascii_case(friendly.trim())) {
                matching_names += 1;
            }
        }
        let (channels, channel_mask) = (|| {
            let client: IAudioClient = dev.Activate(CLSCTX_ALL, None).ok()?;
            let format = client.GetMixFormat().ok()?;
            if format.is_null() { return None; }
            let n = std::ptr::addr_of!((*format).nChannels).read_unaligned();
            let tag = std::ptr::addr_of!((*format).wFormatTag).read_unaligned();
            let extra = std::ptr::addr_of!((*format).cbSize).read_unaligned();
            let mask = if tag == 0xfffe && extra >= 22 {
                std::ptr::addr_of!((*(format.cast::<WAVEFORMATEXTENSIBLE>())).dwChannelMask).read_unaligned()
            } else { 0 };
            CoTaskMemFree(Some(format.cast()));
            Some((n, mask))
        })().unwrap_or_default();
        Some(EndpointInfo { name: friendly, matching_names, channels, channel_mask })
    }
}

fn endpoint_info() -> EndpointInfo {
    let generation = endpoint_generation();
    if !generation_current(generation) { return EndpointInfo::default(); }
    let Ok(mut cache) = ENDPOINT_CACHE.lock() else { return EndpointInfo::default(); };
    if let Some((at, cached_generation, data)) = cache.as_ref() {
        if *cached_generation == generation && at.elapsed().as_millis() < CACHE_MS && generation_current(generation) {
            return data.clone();
        }
    }
    let data = read_endpoint_info().unwrap_or_default();
    if !generation_current(generation) { return EndpointInfo::default(); }
    *cache = Some((Instant::now(), generation, data.clone()));
    data
}

fn has_control_channels(status: &Status) -> bool {
    ["fl", "fr", "c", "lfe", "rl", "rr"].iter().all(|id| {
        let mut channel = status.channels.iter().filter(|channel| channel.id == *id);
        channel.next().is_some_and(|c| c.trim_db.is_finite()) && channel.next().is_none()
    })
}

/// Only the live, signed engine's actual capture device may expose its trim controls.
/// Fail closed during startup, device changes, missing/duplicate channel descriptions.
pub fn active_status() -> Option<Status> {
    let generation = endpoint_generation();
    if !generation_current(generation) || !is_running() { return None; }
    let status = status()?;
    let ep = endpoint_info();
    (generation_current(generation) && has_control_channels(&status)
        && capture_matches(&status.capture_device, &ep.name, ep.matching_names)).then_some(status)
}

fn active_status_uncached(generation: u64) -> Option<Status> {
    if !generation_current(generation) { return None; }
    let info = read_info();
    if !info.signature.starts_with(SIGNATURE_PREFIX) || !mutex_exists() { return None; }
    let status = parse_status(&std::fs::read_to_string(status_file(&info)).ok()?)?;
    if !status.fresh() || status.state == "stopped" || status.signature != info.signature || !has_control_channels(&status) {
        return None;
    }
    let ep = read_endpoint_info()?;
    (generation_current(generation) && capture_matches(&status.capture_device, &ep.name, ep.matching_names)).then_some(status)
}

fn native_layout(channels: u16, mask: u32) -> Option<&'static str> {
    // Match WAVEFORMATEXTENSIBLE speaker positions, not just a count.
    // 0x3f = 5.1 back, 0x60f = 5.1 side; 0x63f = 7.1 surround, 0xff = 7.1 wide.
    match (channels, mask) {
        (6, 0x3f | 0x60f) => Some("5.1"),
        (8, 0x63f | 0xff) => Some("7.1"),
        _ => None,
    }
}

/// A badge describes the active endpoint; PCM stereo on a physical output must
/// never inherit the source layout from a different virtual capture device.
pub fn active_layout() -> Option<&'static str> {
    let endpoint = endpoint_info();
    native_layout(endpoint.channels, endpoint.channel_mask)
}

// ---------------- панель ----------------

/// Запустить панель Surround (PanelPath из реестра). false, если пути нет или запуск не удался.
pub fn open_panel() -> bool {
    let i = info();
    if !i.signature.starts_with(SIGNATURE_PREFIX) || i.panel_path.is_empty() || !std::path::Path::new(&i.panel_path).exists() {
        return false;
    }
    let mut cmd = std::process::Command::new(&i.panel_path);
    if let Some(dir) = std::path::Path::new(&i.panel_path).parent() {
        cmd.current_dir(dir);
    }
    match cmd.spawn() {
        Ok(_) => true,
        Err(e) => {
            crate::log(&format!("surround: панель не запустилась: {e}"));
            false
        }
    }
}

// ---------------- speakers.ini ----------------

/// Русские имена колонок в ключах speakers.ini по id канала из status.json.
fn channel_key(channel: &str) -> Option<&'static str> {
    Some(match channel {
        "fl" => "фронт_левый",
        "fr" => "фронт_правый",
        "c" => "центр",
        "lfe" => "саб",
        "rl" => "тыл_левый",
        "rr" => "тыл_правый",
        _ => return None,
    })
}

fn ini_path() -> Option<std::path::PathBuf> {
    let i = read_info();
    if !i.signature.starts_with(SIGNATURE_PREFIX) || !std::path::Path::new(&i.dir).is_absolute() || i.dir.contains('\0') {
        return None;
    }
    Some(std::path::Path::new(&i.dir).join("speakers.ini"))
}

/// Заменить значение ключа в тексте ini (одна строка), остальное не трогать; нет ключа: дописать в конец.
/// Перевод строки берём тот, что в файле (по умолчанию CRLF).
pub fn replace_key(text: &str, key: &str, value: &str) -> String {
    let body = text.strip_prefix('\u{feff}').unwrap_or(text);
    let wanted = key.to_lowercase();
    let boost = |name: &str| matches!(name, "подъём_5.1" | "подъем_5.1");
    let mut offset = text.len() - body.len();
    let mut last = None;
    for line in body.split_inclusive('\n') {
        offset += line.len();
        let Some((name, rest)) = line.split_once('=') else { continue };
        let name = name.trim().to_lowercase();
        if name.starts_with([';', '#']) || (name != wanted && !(boost(&name) && boost(&wanted))) {
            continue;
        }
        let field = rest.split(';').next().unwrap_or_default().trim_end_matches(['\r', '\n']);
        let start = offset - rest.len() + field.len() - field.trim_start().len();
        last = Some(start..start + field.trim().len());
    }
    let mut out = text.to_string();
    if let Some(range) = last {
        out.replace_range(range, value);
    } else {
        let eol = match body.split_once('\n') {
            Some((prev, _)) if !prev.ends_with('\r') => "\n",
            _ => "\r\n",
        };
        if !body.is_empty() && !body.ends_with('\n') {
            out.push_str(eol);
        }
        out.push_str(&format!("{key} = {value}{eol}"));
    }
    out
}

struct IniLock(HANDLE);

impl IniLock {
    fn acquire() -> Option<Self> {
        unsafe {
            let handle = CreateMutexW(None, false, w!("Local\\surround51_ini_lock")).ok()?;
            match WaitForSingleObject(handle, 2000) {
                WAIT_OBJECT_0 | WAIT_ABANDONED => Some(Self(handle)),
                _ => {
                    let _ = CloseHandle(handle);
                    None
                }
            }
        }
    }
}

impl Drop for IniLock {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

pub fn set_key(key: &str, value: &str) -> bool {
    let Some(_lock) = IniLock::acquire() else { return false };
    let Some(path) = ini_path() else { return false };
    let old = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => "\u{feff}".to_string(),
        Err(_) => return false,
    };
    let updated = replace_key(&old, key, value);
    old == updated || crate::atomic_file::replace(&path, updated.as_bytes()).is_ok()
}


/// Result of a deferred trim write. Stale means the user switched endpoint or
/// the engine became unverifiable: cancel the pending control, never retry it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TrimWrite { Written, Stale, Retry }

pub fn set_trim_current(channel: &str, db: f32, generation: u64) -> TrimWrite {
    let Some(name) = channel_key(channel) else { return TrimWrite::Stale };
    if !db.is_finite() || active_status_uncached(generation).is_none() {
        return TrimWrite::Stale;
    }
    let db = (db.clamp(-20.0, 12.0) * 10.0).round() / 10.0 + 0.0;
    let Some(_lock) = IniLock::acquire() else { return TrimWrite::Retry };
    // Lock acquisition can block. Read the actual current endpoint again,
    // bypass both the endpoint and IPC caches, before a live file write.
    if active_status_uncached(generation).is_none() { return TrimWrite::Stale; }
    let Some(path) = ini_path() else { return TrimWrite::Stale };
    let old = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => "\u{feff}".to_string(),
        Err(_) => return TrimWrite::Retry,
    };
    let updated = replace_key(&old, &format!("громкость_{name}"), &format!("{db:.1}"));
    if active_status_uncached(generation).is_none() { return TrimWrite::Stale; }
    if old == updated || crate::atomic_file::replace(&path, updated.as_bytes()).is_ok() { TrimWrite::Written } else { TrimWrite::Retry }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qa27_surround_stale_generations_and_unknown_channels() {
        assert!(generation_matches(4, 4, 0));
        assert!(!generation_matches(4, 5, 0));
        assert!(!generation_matches(4, 6, 0)); // rapid away/back still invalidates
        assert!(!generation_matches(4, 4, 1));
        let mut status = Status::default();
        assert!(!has_control_channels(&status));
        status.channels = ["fl", "fr", "c", "lfe", "rl", "rr"].iter()
            .map(|id| Channel { id: id.to_string(), ..Default::default() }).collect();
        assert!(has_control_channels(&status));
        status.channels.push(status.channels[0].clone());
        assert!(!has_control_channels(&status));
        status.channels.pop();
        status.channels[0].trim_db = f32::NAN;
        assert!(!has_control_channels(&status));
    }

    #[test]
    fn qa27_surround_exact_capture_and_native_layout() {
        let captured = "Capture A";
        assert!(capture_matches(captured, captured, 1));
        assert!(!capture_matches(captured, "Output B", 1));
        assert!(!capture_matches(captured, "Stereo C", 1));
        assert!(!capture_matches(captured, captured, 2));
        assert!(!capture_matches("", "", 1));
        for n in [0, 1, 2, 3, 4, 5, 7] { assert_eq!(native_layout(n, 0x3), None); }
        assert_eq!(native_layout(6, 0), None);
        assert_eq!(native_layout(8, 0x3f), None);
        assert_eq!(native_layout(6, 0x3f), Some("5.1"));
        assert_eq!(native_layout(6, 0x60f), Some("5.1"));
        assert_eq!(native_layout(8, 0x63f), Some("7.1"));
    }

    #[test]
    fn surround_parse_status() {
        let t = r#"{"signature":"S51·DDLIVE·5.1·TanjiroCat","driver_name":"Surround51 · Dolby Digital Live 5.1","version":"0.2.0","pid":1234,"updated_ms":1797158185123,"state":"playing","output":"ac3","bitrate_kbps":640,"capture_device":"Steam Streaming Speakers","output_device":"Digital TV","mode":"upmix","boost_db":3.0,"boost_auto":true,
"channels":[{"id":"fl","name":"Фронт левый","level_db":-18.5,"trim_db":0.0,"delay_ms":0},{"id":"lfe","name":"Саб","level_db":null,"trim_db":4.0,"delay_ms":0}],
"active_app":{"exe":"genshinimpact.exe","native51":true,"boost_db":2.5},
"apps":[{"exe":"browser.exe","native51":false,"peak":0.42}],
"settings":{"upmix":true,"rear_gain":1.6,"lfe_gain":2.0,"bass_move":true,"quiet_after_s":600}}"#;
        let s = parse_status(t).expect("разбор");
        assert_eq!(s.state, "playing");
        assert_eq!(s.bitrate_kbps, 640);
        assert!(s.boost_auto && s.settings.upmix && s.settings.bass_move);
        assert_eq!(s.channels.len(), 2);
        assert_eq!(s.channels[0].level_db, Some(-18.5));
        assert_eq!(s.channels[1].level_db, None);
        assert_eq!(s.channels[1].trim_db, 4.0);
        assert_eq!(s.active_app.as_ref().map(|a| a.native51), Some(true));
        assert_eq!(s.apps[0].exe, "browser.exe");
        assert!(s.fresh_at(s.updated_ms + 3000));
        assert!(!s.fresh_at(s.updated_ms + 3001));
        assert!(s.fresh_at(s.updated_ms - 5000));
        assert!(!s.fresh_at(s.updated_ms - 5001));
        // старый движок без source_layout: обычная подпись
        assert_eq!(s.source_layout, "");
        assert_eq!(s.mode_label(), "5.1");
        let s71 = parse_status(&t.replace(r#""mode":"upmix""#, r#""mode":"native","source_layout":"7.1""#)).expect("разбор 7.1");
        assert!(s71.source_71());
        assert_eq!(s71.mode_label(), "7.1 → 5.1");
        assert!(parse_status("не json").is_none());
        assert!(parse_status("[1]").is_none());
    }

    #[test]
    fn surround_replace_key() {
        let src = "\u{feff}; комментарий\r\nгромкость_саб = 0\r\nзадержка_саб = 5\r\n";
        let r = replace_key(src, "громкость_саб", "4.0");
        assert_eq!(r, "\u{feff}; комментарий\r\nгромкость_саб = 4.0\r\nзадержка_саб = 5\r\n");
        let r = replace_key(&r, "апмикс", "вкл");
        assert!(r.ends_with("апмикс = вкл\r\n") && r.contains("; комментарий"));
        // ключ в комментарии не считается
        let r = replace_key("; апмикс = выкл\r\n", "апмикс", "вкл");
        assert_eq!(r, "; апмикс = выкл\r\nапмикс = вкл\r\n");
        let src = "подъём_5.1 = 1\n# подъём_5.1 = 2\r\n\tПОДЪЕМ_5.1  =  3 \t; звук";
        assert_eq!(replace_key(src, "подъём_5.1", "авто"), src.replace("  3 ", "  авто "));
        assert_eq!(replace_key("\u{feff}подъём_5.1=2", "подъем_5.1", "4"), "\u{feff}подъём_5.1=4");
        assert_eq!(replace_key("первый\nвторой", "апмикс", "вкл"), "первый\nвторой\nапмикс = вкл\n");
    }
}
