//! Проверка релизов AquaShell на GitHub и запуск обновления.

use std::cmp::Ordering;
use std::env;
use std::fs::{self, File};
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{self, Command, Output};
use std::sync::Mutex;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW, WM_CLOSE};

use crate::notify::update_dialog;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const RELEASE_API: &str = "https://api.github.com/repos/TanjiroCat993/AquaShell/releases/latest";
const RELEASE_DOWNLOAD: &str = "https://github.com/TanjiroCat993/AquaShell/releases/download/";
const CHECK_INTERVAL: u64 = 6 * 60 * 60;

struct State {
    busy: bool,
    status: String,
    available: Option<Update>,
}

#[derive(Clone)]
struct Update {
    version: String,
    url: String,
}

static STATE: Mutex<State> = Mutex::new(State {
    busy: false,
    status: String::new(),
    available: None,
});

/// Запустить автоматическую проверку после создания окон AquaShell.
pub fn start() {
    check_now(false);
}

/// Ручная проверка не зависит от настройки и шестичасового интервала.
pub fn check_now(manual: bool) {
    background(move || {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if !manual {
            if crate::setting("update_check").as_deref() == Some("0") {
                return;
            }
            let last = crate::setting("update_last").and_then(|value| value.parse::<u64>().ok());
            if last.is_some_and(|last| now >= last && now - last < CHECK_INTERVAL) {
                return;
            }
        }
        crate::set_setting("update_last", &now.to_string());
        {
            let mut state = STATE.lock().unwrap();
            state.status = "Проверяю...".into();
            state.available = None;
        }
        crate::log("Обновления: проверка релиза на GitHub");

        match find_update() {
            Ok(Some(update)) => {
                let message = format!("Доступна версия {}", update.version);
                {
                    let mut state = STATE.lock().unwrap();
                    state.status = message.clone();
                    state.available = Some(update.clone());
                }
                crate::log(&format!("Обновления: {message}"));
                if !installed_copy() {
                    developer_notice(&update.version);
                } else if update_dialog(
                    &message,
                    &format!("У вас установлена версия {VERSION}. Обновить сейчас?"),
                    true,
                ) {
                    install(update);
                }
            }
            Ok(None) => {
                STATE.lock().unwrap().status = "Последняя версия".into();
                crate::log(&format!("Обновления: используется последняя версия {VERSION}"));
                if manual {
                    update_dialog(
                        "У вас последняя версия",
                        &format!("Установлена AquaShell {VERSION}."),
                        false,
                    );
                }
            }
            Err(error) => report_error("Ошибка проверки", &error, manual),
        }
    });
}

pub fn status() -> String {
    let state = STATE.lock().unwrap();
    if state.status.is_empty() {
        "Обновления ещё не проверялись".into()
    } else {
        state.status.clone()
    }
}

/// Запустить установку уже найденного релиза.
pub fn install_available() {
    background(|| {
        let update = STATE.lock().unwrap().available.clone();
        if let Some(update) = update {
            if installed_copy() {
                install(update);
            } else {
                developer_notice(&update.version);
            }
        }
    });
}

fn background(action: impl FnOnce() + Send + 'static) {
    {
        let mut state = STATE.lock().unwrap();
        if state.busy {
            return;
        }
        state.busy = true;
    }
    let worker = thread::Builder::new().name("AquaShell-updater".into());
    if let Err(error) = worker.spawn(move || {
        action();
        STATE.lock().unwrap().busy = false;
    }) {
        report_error("Ошибка проверки", &error.to_string(), false);
        STATE.lock().unwrap().busy = false;
    }
}

fn installed_copy() -> bool {
    let Some(local) = env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    else {
        return false;
    };
    let installed = local.join(r"Programs\AquaShell\aqua_shell.exe");
    matches!(
        (env::current_exe().and_then(fs::canonicalize), fs::canonicalize(installed)),
        (Ok(current), Ok(target)) if current == target
    )
}

fn install(update: Update) {
    STATE.lock().unwrap().status = format!("Загружаю обновление {}...", update.version);
    crate::log(&format!("Обновления: загрузка версии {}", update.version));
    match launch_installer(&update.url) {
        Ok(()) => {
            let mut state = STATE.lock().unwrap();
            state.status = format!("Запущено обновление до версии {}", update.version);
            state.available = None;
            drop(state);
            crate::log("Обновления: установщик запущен, завершение AquaShell");
            // Если чёлка скрыта, WM_CLOSE принимает служебное окно главного потока.
            unsafe {
                if FindWindowW(w!("AquaShellIsland"), PCWSTR::null()).is_err() {
                    if let Ok(hub) = FindWindowW(w!("AquaShellIslandHub"), PCWSTR::null()) {
                        let _ = PostMessageW(Some(hub), WM_CLOSE, WPARAM(0), LPARAM(0));
                    }
                }
            }
            crate::request_exit();
        }
        Err(error) => report_error("Ошибка установки обновления", &error, true),
    }
}

fn launch_installer(url: &str) -> Result<(), String> {
    let temp = env::var_os("TEMP")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(env::temp_dir);
    let root = temp.join("AquaShell-update");
    fs::create_dir_all(&root).map_err(|error| format!("Не удалось создать папку TEMP. {error}"))?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = root.join(format!("{}-{stamp}", process::id()));
    fs::create_dir(&dir).map_err(|error| format!("Не удалось создать папку загрузки. {error}"))?;
    let path = dir.join("AquaShell-Setup.exe");
    let result = (|| {
        download(url, &path)?;
        Command::new(&path)
            .arg("--update")
            .arg(process::id().to_string())
            .creation_flags(CREATE_NO_WINDOW.0)
            .spawn()
            .map_err(|error| format!("Не удалось запустить установщик. {error}"))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&path);
        let _ = fs::remove_dir(&dir);
    }
    result
}

fn download(url: &str, path: &Path) -> Result<(), String> {
    run_curl(curl("120")?.arg("--output").arg(path).arg("--").arg(url))?;
    let mut signature = [0; 2];
    File::open(path)
        .and_then(|mut file| file.read_exact(&mut signature))
        .map_err(|error| format!("Не удалось прочитать скачанный установщик. {error}"))?;
    if signature != *b"MZ" {
        return Err("Скачанный установщик не начинается с MZ.".into());
    }
    Ok(())
}

fn curl(timeout: &str) -> Result<Command, String> {
    let root = env::var_os("SystemRoot")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| "Переменная SystemRoot отсутствует или содержит относительный путь.".to_owned())?;
    let mut command = Command::new(root.join(r"System32\curl.exe"));
    command.creation_flags(CREATE_NO_WINDOW.0).args([
        "--disable",
        "-sSL",
        "--fail",
        "--max-time",
        timeout,
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--globoff",
        "-H",
        "User-Agent: AquaShell-updater",
    ]);
    Ok(command)
}

fn run_curl(command: &mut Command) -> Result<Output, String> {
    let output = command
        .output()
        .map_err(|error| format!("Не удалось запустить curl.exe. {error}"))?;
    if output.status.success() {
        Ok(output)
    } else {
        Err(format!("curl.exe завершился с кодом {}.", output.status))
    }
}

fn find_update() -> Result<Option<Update>, String> {
    let response = run_curl(
        curl("20")?
            .args(["-H", "Accept: application/vnd.github+json", "--", RELEASE_API]),
    )?;
    let body = std::str::from_utf8(&response.stdout)
        .map_err(|_| "Ответ GitHub содержит некорректный UTF-8.")?;
    let release = parse_release(body)?;
    let latest = Version::parse(&release.tag).ok_or("Некорректная версия релиза GitHub.")?;
    let current = Version::parse(VERSION).ok_or("Некорректная версия AquaShell.")?;
    if latest.compare(current) != Ordering::Greater {
        return Ok(None);
    }
    let asset = select_asset(&release.assets).ok_or("В релизе нет установщика AquaShell.")?;
    if !asset
        .url
        .strip_prefix(RELEASE_DOWNLOAD)
        .is_some_and(|path| !path.is_empty())
    {
        return Err("Ссылка на установщик не ведёт к релизу AquaShell на GitHub.".into());
    }
    let version = release.tag.strip_prefix('v').unwrap_or(&release.tag).to_owned();
    Ok(Some(Update {
        version,
        url: asset.url.clone(),
    }))
}

fn report_error(action: &str, error: &str, show: bool) {
    let message = format!("{action}: {error}");
    STATE.lock().unwrap().status = message.clone();
    crate::log(&format!("Обновления: {message}"));
    if show {
        update_dialog(action, error, false);
    }
}

fn developer_notice(version: &str) {
    update_dialog(
        &format!("Доступна версия {version}"),
        "Эта копия AquaShell не установлена через установщик. Обновите её вручную с GitHub.",
        false,
    );
}

struct Version<'a> {
    core: [&'a str; 3],
    pre: Option<&'a str>,
}

impl<'a> Version<'a> {
    fn parse(text: &'a str) -> Option<Self> {
        let text = text.strip_prefix('v').unwrap_or(text);
        let base = if let Some((base, build)) = text.split_once('+') {
            if !valid_identifiers(build, false) {
                return None;
            }
            base
        } else {
            text
        };
        let (core, pre) = if let Some((core, pre)) = base.split_once('-') {
            if !valid_identifiers(pre, true) {
                return None;
            }
            (core, Some(pre))
        } else {
            (base, None)
        };
        let mut parts = core.split('.');
        let core = [parts.next()?, parts.next()?, parts.next()?];
        if parts.next().is_some() || !core.iter().all(|part| digits(part) && !leading_zero(part)) {
            return None;
        }
        Some(Self { core, pre })
    }

    fn compare(self, other: Self) -> Ordering {
        for (left, right) in self.core.into_iter().zip(other.core) {
            let order = number_order(left, right);
            if order != Ordering::Equal {
                return order;
            }
        }
        match (self.pre, other.pre) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(left), Some(right)) => {
                let mut right = right.split('.');
                for left in left.split('.') {
                    let Some(right) = right.next() else {
                        return Ordering::Greater;
                    };
                    let order = match (digits(left), digits(right)) {
                        (true, true) => number_order(left, right),
                        (true, false) => Ordering::Less,
                        (false, true) => Ordering::Greater,
                        (false, false) => left.cmp(right),
                    };
                    if order != Ordering::Equal {
                        return order;
                    }
                }
                if right.next().is_some() {
                    Ordering::Less
                } else {
                    Ordering::Equal
                }
            }
        }
    }
}

fn valid_identifiers(text: &str, prerelease: bool) -> bool {
    text.split('.').all(|part| {
        !part.is_empty()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            && !(prerelease && digits(part) && leading_zero(part))
    })
}

fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

fn leading_zero(text: &str) -> bool {
    text.len() > 1 && text.starts_with('0')
}

fn number_order(left: &str, right: &str) -> Ordering {
    left.len().cmp(&right.len()).then_with(|| left.cmp(right))
}

#[derive(Default)]
struct Asset {
    name: String,
    url: String,
}

#[derive(Default)]
struct Release {
    tag: String,
    assets: Vec<Asset>,
}

fn select_asset(assets: &[Asset]) -> Option<&Asset> {
    assets.iter().find(|asset| {
        asset.name.starts_with("AquaShell-Setup")
            && asset.name.ends_with(".exe")
            && !asset.url.is_empty()
    })
}

fn parse_release(body: &str) -> Result<Release, &'static str> {
    let mut release = Release::default();
    let mut json = Json(body);
    json.object(|key, json| match key {
        "tag_name" => {
            release.tag = json.string()?;
            Ok(())
        }
        "assets" => json.list('[', ']', |json| {
            let mut asset = Asset::default();
            json.object(|key, json| match key {
                "name" => {
                    asset.name = json.string()?;
                    Ok(())
                }
                "browser_download_url" => {
                    asset.url = json.string()?;
                    Ok(())
                }
                _ => json.skip(0),
            })?;
            release.assets.push(asset);
            Ok(())
        }),
        _ => json.skip(0),
    })?;
    if !json.0.trim().is_empty() || release.tag.is_empty() {
        return Err("В ответе GitHub отсутствует тег релиза или повреждён JSON.");
    }
    Ok(release)
}

const INVALID_JSON: &str = "Некорректный JSON в ответе GitHub.";

// Читаем лишь поля релиза и вложений, остальные значения пропускаем.
struct Json<'a>(&'a str);

impl Json<'_> {
    fn take(&mut self, token: char) -> bool {
        self.0 = self.0.trim_start();
        if let Some(rest) = self.0.strip_prefix(token) {
            self.0 = rest;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, token: char) -> Result<(), &'static str> {
        self.take(token).then_some(()).ok_or(INVALID_JSON)
    }

    fn list(
        &mut self,
        open: char,
        close: char,
        mut read: impl FnMut(&mut Self) -> Result<(), &'static str>,
    ) -> Result<(), &'static str> {
        self.expect(open)?;
        if self.take(close) {
            return Ok(());
        }
        loop {
            read(self)?;
            if self.take(close) {
                return Ok(());
            }
            self.expect(',')?;
        }
    }

    fn object(
        &mut self,
        mut read: impl FnMut(&str, &mut Self) -> Result<(), &'static str>,
    ) -> Result<(), &'static str> {
        self.list('{', '}', |json| {
            let key = json.string()?;
            json.expect(':')?;
            read(&key, json)
        })
    }

    fn string(&mut self) -> Result<String, &'static str> {
        self.expect('"')?;
        let mut chars = self.0.chars();
        let mut text = String::new();
        while let Some(ch) = chars.next() {
            match ch {
                '"' => {
                    self.0 = chars.as_str();
                    return Ok(text);
                }
                '\\' => text.push(match chars.next() {
                    Some(ch @ ('"' | '\\' | '/')) => ch,
                    Some('b') => '\u{0008}',
                    Some('f') => '\u{000C}',
                    Some('n') => '\n',
                    Some('r') => '\r',
                    Some('t') => '\t',
                    Some('u') => unicode_escape(&mut chars)?,
                    _ => return Err(INVALID_JSON),
                }),
                '\u{0000}'..='\u{001F}' => return Err(INVALID_JSON),
                _ => text.push(ch),
            }
        }
        Err(INVALID_JSON)
    }

    fn skip(&mut self, depth: usize) -> Result<(), &'static str> {
        if depth == 64 {
            return Err(INVALID_JSON);
        }
        self.0 = self.0.trim_start();
        match self.0.chars().next() {
            Some('{') => self.object(|_, json| json.skip(depth + 1)),
            Some('[') => self.list('[', ']', |json| json.skip(depth + 1)),
            Some('"') => self.string().map(drop),
            Some('-' | '0'..='9') => {
                let length = self
                    .0
                    .bytes()
                    .take_while(|byte| matches!(byte, b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E'))
                    .count();
                self.0 = &self.0[length..];
                Ok(())
            }
            _ => {
                let rest = ["null", "true", "false"]
                    .into_iter()
                    .find_map(|value| self.0.strip_prefix(value));
                self.0 = rest.ok_or(INVALID_JSON)?;
                Ok(())
            }
        }
    }
}

fn unicode_escape(chars: &mut std::str::Chars<'_>) -> Result<char, &'static str> {
    fn code_unit(chars: &mut std::str::Chars<'_>) -> Result<u16, &'static str> {
        let mut unit = 0;
        for _ in 0..4 {
            let digit = chars.next().and_then(|ch| ch.to_digit(16)).ok_or(INVALID_JSON)?;
            unit = (unit << 4) | digit as u16;
        }
        Ok(unit)
    }

    let first = code_unit(chars)?;
    if (0xD800..=0xDBFF).contains(&first) {
        if chars.next() != Some('\\') || chars.next() != Some('u') {
            return Err(INVALID_JSON);
        }
        char::decode_utf16([first, code_unit(chars)?])
            .next()
            .and_then(Result::ok)
            .ok_or(INVALID_JSON)
    } else {
        char::from_u32(u32::from(first)).ok_or(INVALID_JSON)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_semantic_versions() {
        let cmp = |left, right| Version::parse(left).unwrap().compare(Version::parse(right).unwrap());
        assert_eq!(cmp("v0.10.0", "0.9.0"), Ordering::Greater);
        assert_eq!(cmp("1.0.0-rc.2", "1.0.0-rc.10"), Ordering::Less);
        assert_eq!(cmp("1.0.0-rc.1", "1.0.0"), Ordering::Less);
        assert_eq!(cmp("1.0.0-rc", "1.0.0-rc.1"), Ordering::Less);
        assert_eq!(cmp("1.0.0-9", "1.0.0-rc"), Ordering::Less);
        assert_eq!(cmp("1.0.0+build.2", "1.0.0+build.1"), Ordering::Equal);
        assert!(Version::parse("0.07.0").is_none());
        assert!(Version::parse("0.7.0-rc.01").is_none());
        assert!(Version::parse("0.7").is_none());
    }

    #[test]
    fn parses_github_release() {
        let release = parse_release(r#"{
            "name": "AquaShell 0.7.0",
            "author": {"login": "TanjiroCat993", "site_admin": false},
            "body": "Примечания \"assets\": []\n\u0410\uD834\uDD1E",
            "assets": [{
                "browser_download_url": "https:\/\/github.com/TanjiroCat993/AquaShell/releases/download/v0.7.0/AquaShell-Setup.exe",
                "uploader": {"id": 42, "labels": ["one", null]},
                "name": "AquaShell-\u0053etup.exe"
            }],
            "tag_name": "v0.7.0"
        }"#).unwrap();
        assert_eq!(release.tag, "v0.7.0");
        assert_eq!(release.assets.len(), 1);
        assert_eq!(release.assets[0].name, "AquaShell-Setup.exe");
        assert_eq!(
            release.assets[0].url,
            "https://github.com/TanjiroCat993/AquaShell/releases/download/v0.7.0/AquaShell-Setup.exe"
        );
        assert!(parse_release(r#"{"tag_name":"v0.7.0","assets":[}"#).is_err());
        assert!(parse_release(r#"{"assets":[],"message":"Not Found"}"#).is_err());
    }

    #[test]
    fn selects_setup_executable() {
        let release = parse_release(r#"{
            "tag_name":"v0.7.0",
            "assets":[
                {"name":"AquaShell-Setup.exe.sha256","browser_download_url":"https://example.com/hash"},
                {"name":"Other-AquaShell-Setup.exe","browser_download_url":"https://example.com/other"},
                {"name":"AquaShell-Setup.exe"},
                {"name":"AquaShell-Setup-v0.7.0.exe","browser_download_url":"https://example.com/setup"}
            ]
        }"#).unwrap();
        assert!(select_asset(&release.assets[..3]).is_none());
        let asset = select_asset(&release.assets).unwrap();
        assert_eq!(asset.name, "AquaShell-Setup-v0.7.0.exe");
        assert_eq!(asset.url, "https://example.com/setup");
    }
}
