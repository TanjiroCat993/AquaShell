//! Плагины AquaShell: реестр официальных (встроенных, «от нас») и список неофициальных.
//!
//! Состояние плагина лежит в settings.txt ключом `plugin_<id>` = auto | on | off:
//! - auto: включается сам, когда плагин нашёл свою программу (для Surround: подпись в реестре);
//! - on / off: выбор пользователя. Выключение руками автовключение не перебивает.
//! Исключения: «Активность Claude» это обёртка над существующей настройкой `island_claude`
//! (одно и то же значение, состояния только вкл и выкл), «Discord» только показывает статус интеграции.
//!
//! Неофициальные плагины: папки %LOCALAPPDATA%\AquaShell\plugins\<имя>\plugin.ini
//! (ключи name, author, version, description). Мы их только показываем: чужой код не запускается.
//!
//! Раз в ~3 с (таймер главного потока, без отдельного потока) проверяем, не нашёлся ли Surround:
//! если у плагина состояние auto и программа найдена впервые, один раз показываем уведомление.
//! Другим частям: `plugins::enabled("surround")` и т.п.

use std::io::Read;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::SetTimer;

/// Как часто проверяем установленные плагины.
const TICK_MS: u32 = 3000;

/// Описание плагина.
#[derive(Clone, Copy, Debug)]
pub struct Plugin {
    pub id: &'static str,
    pub name: &'static str,
    pub desc: &'static str,
    pub official: bool,
    pub author: &'static str,
    pub version: &'static str,
    /// значок Segoe Fluent Icons
    pub glyph: u16,
}

pub const ID_SURROUND: &str = "surround";
pub const ID_CLAUDE: &str = "claude";
pub const ID_DISCORD: &str = "discord";

/// Официальные плагины в порядке показа.
pub const OFFICIAL: [Plugin; 3] = [
    Plugin {
        id: ID_SURROUND,
        name: "Surround 5.1",
        desc: "Объёмный звук 5.1 в микшере",
        official: true,
        author: "AquaShell",
        version: env!("CARGO_PKG_VERSION"),
        glyph: 0xE767,
    },
    Plugin {
        id: ID_CLAUDE,
        name: "Активность Claude",
        desc: "Работа Claude в чёлке",
        official: true,
        author: "AquaShell",
        version: env!("CARGO_PKG_VERSION"),
        glyph: 0xE943,
    },
    Plugin {
        id: ID_DISCORD,
        name: "Discord",
        desc: "Звонки Discord в чёлке",
        official: true,
        author: "AquaShell",
        version: env!("CARGO_PKG_VERSION"),
        glyph: 0xE717,
    },
];

/// Описание официального плагина по id.
pub fn official(id: &str) -> Option<&'static Plugin> {
    OFFICIAL.iter().find(|p| p.id == id)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Auto,
    On,
    Off,
}

impl State {
    pub fn key(self) -> &'static str {
        match self {
            State::Auto => "auto",
            State::On => "on",
            State::Off => "off",
        }
    }

    pub fn parse(s: &str) -> Option<State> {
        match s.trim() {
            "auto" => Some(State::Auto),
            "on" => Some(State::On),
            "off" => Some(State::Off),
            _ => None,
        }
    }
}

#[derive(PartialEq)]
struct Preferences {
    surround: State,
    claude: bool,
    mixer: bool,
    discord_id: Option<String>,
}

static PREFS: Mutex<Option<Preferences>> = Mutex::new(None);

pub(crate) fn cache_settings(text: &str) {
    let prefs = Preferences {
        surround: crate::setting_in(text, "plugin_surround").and_then(State::parse).unwrap_or(State::Auto),
        claude: crate::setting_in(text, "island_claude") != Some("0"),
        mixer: crate::setting_in(text, "surround_mixer") != Some("0"),
        discord_id: crate::setting_in(text, crate::discordrpc::CLIENT_ID_KEY).filter(|id| !id.is_empty()).map(str::to_string),
    };
    let mut cache = PREFS.lock().unwrap_or_else(|err| err.into_inner());
    if cache.as_ref() != Some(&prefs) {
        *cache = Some(prefs);
        REVISION.fetch_add(1, Ordering::AcqRel);
    }
}

pub fn show_mixer() -> bool {
    PREFS.lock().ok().is_some_and(|cache| cache.as_ref().is_some_and(|prefs| prefs.mixer))
}

pub fn discord_id() -> Option<String> {
    PREFS.lock().ok()?.as_ref()?.discord_id.clone()
}

/// Состояние плагина. Claude: по island_claude (вкл по умолчанию). Discord: всегда auto (только статус).
pub fn state(id: &str) -> State {
    let cache = PREFS.lock().unwrap_or_else(|err| err.into_inner());
    let Some(prefs) = cache.as_ref() else { return State::Off };
    match id {
        ID_CLAUDE if prefs.claude => State::On,
        ID_CLAUDE => State::Off,
        ID_SURROUND => prefs.surround,
        _ => State::Auto,
    }
}

/// Записать состояние плагина (и сообщить модулям). Для Discord ничего не делает.
pub fn set_state(id: &str, st: State) {
    let (key, value) = match id {
        ID_CLAUDE => ("island_claude", if st == State::Off { "0" } else { "1" }),
        ID_SURROUND => ("plugin_surround", st.key()),
        _ => return,
    };
    if matches!(crate::update_setting(key, value, |_| true), Ok(true)) {
        crate::settings_changed();
    }
}

/// Нашёл ли плагин свою программу.
pub fn found(id: &str) -> bool {
    match id {
        ID_SURROUND => crate::surround::is_installed(),
        ID_CLAUDE => true,
        ID_DISCORD => discord_id().is_some(),
        _ => false,
    }
}

/// Плагин включён сейчас: Off выключает, On включает, Auto включает, когда программа найдена.
pub fn enabled(id: &str) -> bool {
    match id {
        ID_DISCORD => crate::discordrpc::ready(),
        _ => match state(id) {
            State::Off => false,
            State::On => true,
            State::Auto => found(id),
        },
    }
}

/// Строка состояния для окна настроек.
pub fn status(id: &str) -> String {
    match id {
        ID_SURROUND => {
            if !crate::surround::is_installed() {
                return "Программа не найдена".to_string();
            }
            let name = crate::surround::driver_name();
            if crate::surround::is_running() {
                format!("Работает · {name}")
            } else {
                format!("Найден {name}")
            }
        }
        ID_CLAUDE => {
            if enabled(id) {
                "Работает".to_string()
            } else {
                "Выключен".to_string()
            }
        }
        ID_DISCORD => crate::discordrpc::status_text().to_string(),
        _ => String::new(),
    }
}

// ---------------- неофициальные ----------------

/// Неофициальный плагин (только показываем).
#[derive(Clone, Debug, PartialEq)]
pub struct Unofficial {
    pub name: String,
    /// «автор · версия · описание»
    pub caption: String,
}

/// Папка неофициальных плагинов.
pub fn dir() -> Option<std::path::PathBuf> {
    std::env::var("LOCALAPPDATA").ok().map(|d| std::path::Path::new(&d).join("AquaShell").join("plugins"))
}

/// Открыть папку плагинов в Проводнике (создав её).
pub fn open_dir() {
    let Some(dir) = dir() else { return };
    let _ = std::fs::create_dir_all(&dir);
    if let Err(e) = std::process::Command::new("explorer.exe").arg(&dir).spawn() {
        crate::log(&format!("плагины: Проводник не открылся: {e}"));
    }
}

/// Разбор plugin.ini: ключи name, author, version, description (строки `ключ = значение`, `;` и `#` комментарии).
pub fn parse_ini(text: &str, folder: &str) -> Unofficial {
    let text = text.trim_start_matches('\u{feff}');
    let (mut name, mut author, mut version, mut desc) = (String::new(), String::new(), String::new(), String::new());
    for l in text.lines() {
        let l = l.trim();
        if l.starts_with(';') || l.starts_with('#') {
            continue;
        }
        let Some((k, v)) = l.split_once('=') else { continue };
        let v = v.trim().to_string();
        match k.trim().to_lowercase().as_str() {
            "name" => name = v,
            "author" => author = v,
            "version" => version = v,
            "description" => desc = v,
            _ => {}
        }
    }
    if name.is_empty() {
        name = folder.to_string();
    }
    let caption = [author, version, desc].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ");
    Unofficial { name, caption: if caption.is_empty() { "Без описания".to_string() } else { caption } }
}

fn scan() -> Vec<Unofficial> {
    let Some(dir) = dir() else { return Vec::new() };
    let Ok(rd) = std::fs::read_dir(&dir) else { return Vec::new() };
    let mut out: Vec<Unofficial> = rd
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .take(64)
        .filter_map(|e| {
            let ini = e.path().join("plugin.ini");
            let file = std::fs::File::open(ini).ok()?;
            let meta = file.metadata().ok()?;
            if !meta.is_file() || meta.len() > 16 * 1024 {
                return None;
            }
            let mut text = String::new();
            file.take(16 * 1024 + 1).read_to_string(&mut text).ok()?;
            if text.len() > 16 * 1024 {
                return None;
            }
            let folder = e.file_name().to_string_lossy().into_owned();
            Some(parse_ini(&text, &folder))
        })
        .collect();
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    out
}

static LIST: Mutex<Option<(Instant, Vec<Unofficial>)>> = Mutex::new(None);
static REVISION: AtomicU32 = AtomicU32::new(1);

/// Список неофициальных плагинов (кеш 3 с). Меняется содержимое: номер ревизии растёт.
pub fn refresh_list() {
    let Ok(mut g) = LIST.lock() else { return };
    if g.as_ref().is_some_and(|(time, _)| time.elapsed().as_millis() < TICK_MS as u128) {
        return;
    }
    let fresh = scan();
    if g.as_ref().map(|(_, l)| l != &fresh).unwrap_or(true) {
        REVISION.fetch_add(1, Ordering::AcqRel);
    }
    *g = Some((Instant::now(), fresh));
}

pub fn unofficial() -> Vec<Unofficial> {
    refresh_list();
    LIST.lock().ok().and_then(|cache| cache.as_ref().map(|(_, list)| list.clone())).unwrap_or_default()
}

/// Номер версии списка и найденных программ: окно настроек перестраивает раздел, когда он меняется.
pub fn revision() -> u32 {
    REVISION.load(Ordering::Acquire)
}

// ---------------- автовключение ----------------

/// Один шаг проверки (раз в ~3 с): автовключение Surround.
pub fn tick() {
    let seen_key = "plugin_surround_seen";
    let before = revision();
    let marked = crate::update_setting(seen_key, "1", |text| {
        cache_settings(text);
        state(ID_SURROUND) == State::Auto && crate::setting_in(text, seen_key) != Some("1") && crate::surround::is_installed()
    });
    if matches!(marked, Ok(true)) {
        crate::log("плагины: найден Surround 5.1, плагин включён автоматически");
        crate::notify::post_banner("Плагины", "Найден Surround 5.1: плагин включён");
    }
    if matches!(marked, Ok(true)) || revision() != before {
        crate::settings_changed();
    }
}

unsafe extern "system" fn timer_proc(_hwnd: HWND, _msg: u32, _id: usize, _time: u32) {
    let r = std::panic::catch_unwind(tick);
    if r.is_err() {
        crate::log("плагины: паника при проверке");
    }
}

/// Запустить проверку: таймер потока (приходит в главный цикл как WM_TIMER), первая проверка сразу.
pub fn start() {
    unsafe {
        SetTimer(None, 0, TICK_MS, Some(timer_proc));
    }
    tick();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugins_parse_ini() {
        let u = parse_ini("\u{feff}; тест\r\nname = Мой плагин\r\nauthor=Влад\r\nversion = 1.0\r\ndescription = Делает штуки\r\n", "папка");
        assert_eq!(u.name, "Мой плагин");
        assert_eq!(u.caption, "Влад · 1.0 · Делает штуки");
        let u = parse_ini("", "abc");
        assert_eq!((u.name.as_str(), u.caption.as_str()), ("abc", "Без описания"));
        assert_eq!(State::parse(" on "), Some(State::On));
        assert_eq!(State::parse("x"), None);
        assert!(official(ID_SURROUND).is_some_and(|p| p.official));
    }
}
