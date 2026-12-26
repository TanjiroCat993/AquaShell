//! Проверка релизов AquaShell на GitHub и запуск обновления.
//!
//! Установщик запускается только после проверки SHA256: файл SHA256SUMS.txt берётся из того же
//! релиза (его пишет pack_release.ps1, строки «<sha256 hex>  <имя файла>»), сумма скачанного файла
//! считается через Windows CNG. Нет файла сумм, нет строки для установщика или сумма не совпала:
//! установщик не запускается, причина уходит в журнал и в окно обновления.

use std::cmp::Ordering;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{self, Child, Command, Output};
use std::sync::{Mutex, atomic::{AtomicU32, Ordering as AtomicOrdering}};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{LPARAM, NTSTATUS, WPARAM};
use windows::Win32::Security::Cryptography::{
    BCryptCloseAlgorithmProvider, BCryptCreateHash, BCryptDestroyHash, BCryptFinishHash, BCryptHashData,
    BCryptOpenAlgorithmProvider, BCRYPT_ALG_HANDLE, BCRYPT_HASH_HANDLE, BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS,
    BCRYPT_SHA256_ALGORITHM,
};
use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows::Win32::System::Threading::{CREATE_NO_WINDOW, GetCurrentThreadId};
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, GetWindowThreadProcessId, PostMessageW, PostThreadMessageW, WM_CLOSE, WM_QUIT};

use crate::notify::update_dialog;
#[path = "update_dialog.rs"]
mod details;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const RELEASE_API: &str = "https://api.github.com/repos/TanjiroCat993/AquaShell/releases";
const RELEASE_DOWNLOAD: &str = "https://github.com/TanjiroCat993/AquaShell/releases/download/";
const PAGE_SIZE: usize = 100;
const MAX_PAGES: usize = 20;
const REQUIRED_MARKER: &str = "<!-- aquashell-update: required -->";
const OPTIONAL_MARKER: &str = "<!-- aquashell-update: optional -->";
static MAIN_THREAD: AtomicU32 = AtomicU32::new(0);
/// Имя файла контрольных сумм в релизе (pack_release.ps1).
const SUMS_NAME: &str = "SHA256SUMS.txt";
/// Файл сумм маленький: больше не скачиваем.
const SUMS_MAX_BYTES: &str = "65536";

struct State {
    busy: bool,
    status: String,
    available: Option<Update>,
}

#[derive(Clone)]
struct Update {
    version: String,
    tag: String,
    required: bool,
    history: String,
    /// Имя файла установщика в релизе: по нему ищем строку в SHA256SUMS.txt.
    name: String,
    url: String,
    /// Ссылка на SHA256SUMS.txt того же релиза (None: в релизе его нет).
    sums_url: Option<String>,
}

static STATE: Mutex<State> = Mutex::new(State {
    busy: false,
    status: String::new(),
    available: None,
});

/// Проверка при каждом запуске: обязательные обновления не зависят от переключателя.
pub fn start() {
    MAIN_THREAD.store(unsafe { GetCurrentThreadId() }, AtomicOrdering::Release);
    check_now(false);
}

/// Ручная проверка не зависит от переключателя. Без успешного свежего ответа
/// не сохраняем запрет настроек: недоступный GitHub не должен запирать пользователя.
pub fn check_now(manual: bool) {
    background(move || {
        {
            let mut state = STATE.lock().unwrap();
            state.status = "Проверяю...".into();
            state.available = None;
        }
        crate::log("Обновления: проверка списка релизов GitHub");
        match find_update() {
            Ok(Some(update)) => {
                let message = if update.required {
                    format!("Обязательное обновление {}", update.version)
                } else {
                    format!("Доступна версия {}", update.version)
                };
                {
                    let mut state = STATE.lock().unwrap();
                    state.status = message.clone();
                    state.available = Some(update.clone());
                }
                crate::log(&format!("Обновления: {message}"));
                // Настройка отключает только необязательные предложения при запуске.
                if manual || update.required || crate::setting("update_check").as_deref() != Some("0") {
                    let previously_deferred = already_deferred(VERSION, crate::setting("update_required_deferred").as_deref());
                    show_update(update, if manual { Trigger::Manual } else { Trigger::Startup }, previously_deferred);
                }
            }
            Ok(None) => {
                STATE.lock().unwrap().status = "Последняя версия".into();
                crate::log(&format!("Обновления: используется последняя версия {VERSION}"));
                if manual {
                    update_dialog("У вас последняя версия", &format!("Установлена AquaShell {VERSION}."), false);
                }
            }
            Err(error) => report_error("Ошибка проверки", &error, manual),
        }
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Trigger { Startup, Manual, Settings }

/// Проверяем только сведения текущего запуска: сохранённое откладывание не является
/// свидетельством наличия обновления. Вход в настройки повторно показывает требование.
pub fn gate_settings() -> bool {
    let candidate = {
        let state = STATE.lock().unwrap();
        state.available.as_ref().filter(|u| u.required && u.sums_url.is_some()).cloned()
    };
    if let Some(update) = candidate {
        // Нельзя блокировать настройки копии разработчика, которую этот установщик
        // не умеет обновлять на месте.
        if installed_copy() {
            background(move || show_update(update, Trigger::Settings, true));
            return true;
        }
    }
    false
}


fn already_deferred(installed: &str, stored: Option<&str>) -> bool {
    match (Version::parse(installed), stored.and_then(Version::parse)) {
        (Some(installed), Some(stored)) => stored.compare(installed) == Ordering::Greater,
        _ => false,
    }
}

fn hard_prompt(required: bool, installed: bool, integrity_available: bool, trigger: Trigger, previously_deferred: bool) -> bool {
    required && installed && integrity_available && (trigger == Trigger::Settings || previously_deferred)
}

fn show_update(update: Update, trigger: Trigger, previously_deferred: bool) {
    let installed = installed_copy();
    let integrity_available = update.sums_url.is_some();
    let hard = hard_prompt(update.required, installed, integrity_available, trigger, previously_deferred);
    let heading = if update.required { "Обязательное обновление" } else { "Доступно обновление" };
    let title = format!("{heading} AquaShell");
    let summary = format!(
        "Установлена {VERSION}   →   доступна {}\r\n{}",
        update.version,
        if !installed {
            "Копия разработчика: откройте страницу релиза, чтобы обновиться вручную."
        } else if !integrity_available {
            "В релизе нет SHA256SUMS.txt. Автоматическая установка недоступна."
        } else if hard {
            "Для доступа к настройкам обновите AquaShell либо завершите её работу."
        } else if update.required {
            "Это обязательное обновление. Сейчас его можно отложить."
        } else {
            "Установите обновление сейчас или отложите до следующего запуска."
        }
    );
    let button = if installed && integrity_available { "Обновить…" } else { "Открыть GitHub" };
    match details::show(&title, &summary, &update.history, button, hard) {
        Ok(details::Choice::Accept) => {
            if update.required && installed && integrity_available { crate::set_setting("update_required_deferred", &update.version); }
            if installed && integrity_available {
                install(update);
            } else {
                open_release(&update.tag);
            }
        }
        Ok(details::Choice::Dismiss) => {
            if update.required && installed && integrity_available {
                crate::set_setting("update_required_deferred", &update.version);
            }
        }
        Ok(details::Choice::Quit) => quit_shell(),
        Err(error) => {
            // Если даже окно не удалось создать, не удерживаем настройки.
            let mut state = STATE.lock().unwrap();
            state.available = None;
            drop(state);
            report_error("Ошибка окна обновления", &error.to_string(), false);
        }
    }
}

fn quit_shell() {
    unsafe {
        // Не трогаем чужие приложения или окна. Даже при скрытой чёлке выходим
        // через собственный основной поток, чтобы отработала очистка AquaShell.
        for class in [w!("AquaShellIsland"), w!("AquaShellIslandHub")] {
            if let Ok(hwnd) = FindWindowW(class, PCWSTR::null()) {
                let mut pid = 0;
                let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
                if pid == process::id() {
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                    return;
                }
            }
        }
        let main = MAIN_THREAD.load(AtomicOrdering::Acquire);
        if main != 0 {
            let _ = PostThreadMessageW(main, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

fn open_release(tag: &str) {
    if Version::parse(tag).is_none() {
        return;
    }
    let url = format!("https://github.com/TanjiroCat993/AquaShell/releases/tag/{tag}");
    let target: Vec<u16> = url.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let _ = windows::Win32::UI::Shell::ShellExecuteW(
            None, w!("open"), PCWSTR(target.as_ptr()), PCWSTR::null(), PCWSTR::null(),
            windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL);
    }
}
pub fn status() -> String {
    let state = STATE.lock().unwrap();
    if state.status.is_empty() {
        "Обновления ещё не проверялись".into()
    } else {
        state.status.clone()
    }
}

/// Показать уже найденный релиз и попросить явное подтверждение.
pub fn install_available() {
    background(|| {
        let update = STATE.lock().unwrap().available.clone();
        if let Some(update) = update {
            show_update(update, Trigger::Manual, false);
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
    match launch_installer(&update) {
        Ok((mut child, path, dir)) => {
            STATE.lock().unwrap().status = format!("Открыт установщик версии {}", update.version);
            // Установщик показывает собственное подтверждение и завершает оболочку
            // штатно только после выбора установки. Отмена сохраняет рабочий процесс.
            crate::log("Обновления: проверенный установщик запущен, ждёт подтверждения");
            let _ = child.wait();
            let _ = fs::remove_file(&path);
            let _ = fs::remove_dir(&dir);
            STATE.lock().unwrap().status = "Установщик закрыт; при необходимости повторите проверку".into();
        }
        Err(error) => {
            // Проверку не обходим. Кнопка повторной проверки доступна при ошибке.
            STATE.lock().unwrap().available = None;
            report_error("Ошибка установки обновления", &error, true);
        }
    }
}
fn launch_installer(update: &Update) -> Result<(Child, PathBuf, PathBuf), String> {
    if !exact_asset_url(&update.tag, &Asset { name: update.name.clone(), url: update.url.clone() }) { return Err("Некорректная ссылка на установщик.".into()); }
    // Сначала суммы: без них установщик даже не скачиваем.
    let sums_url = update.sums_url.as_deref().ok_or_else(|| {
        format!(
            "В релизе {} нет файла {SUMS_NAME}, установщик нельзя проверить. Обновление не установлено: скачайте его вручную со страницы релизов на GitHub.",
            update.version
        )
    })?;
    if !exact_asset_url(&update.tag, &Asset { name: SUMS_NAME.into(), url: sums_url.to_owned() }) { return Err("Некорректная ссылка на контрольные суммы.".into()); }
    let expected = fetch_expected_hash(sums_url, &update.name)?;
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
        // Файл держим открытым без права записи для других: между проверкой и запуском его не подменить.
        let file = download(&update.url, &path, &update.name, &expected)?;
        let child = Command::new(&path)
            .arg("--update")
            .arg(process::id().to_string())
            .creation_flags(CREATE_NO_WINDOW.0)
            .spawn()
            .map_err(|error| format!("Не удалось запустить установщик. {error}"))?;
        drop(file);
        Ok((child, path.clone(), dir.clone()))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&path);
        let _ = fs::remove_dir(&dir);
    }
    result
}

/// Скачать установщик и сверить его SHA256 с ожидаемой суммой. Возвращает открытый файл
/// (другим процессам доступно только чтение), пока он открыт, файл не изменить.
fn download(url: &str, path: &Path, name: &str, expected: &[u8; 32]) -> Result<File, String> {
    run_curl(curl("120")?.args(["--max-filesize", "268435456"]).arg("--output").arg(path).arg("--").arg(url))?;
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .open(path)
        .map_err(|error| format!("Не удалось открыть скачанный установщик. {error}"))?;
    let mut signature = [0; 2];
    file.read_exact(&mut signature)
        .map_err(|error| format!("Не удалось прочитать скачанный установщик. {error}"))?;
    if signature != *b"MZ" {
        return Err("Скачанный установщик не начинается с MZ.".into());
    }
    file.seek(SeekFrom::Start(0))
        .map_err(|error| format!("Не удалось прочитать скачанный установщик. {error}"))?;
    let actual = sha256(&mut file)?;
    if actual != *expected {
        crate::log(&format!(
            "Обновления: SHA256 файла {name} не совпал с {SUMS_NAME}: ожидалось {}, у скачанного {}",
            to_hex(expected),
            to_hex(&actual)
        ));
        return Err(format!(
            "Контрольная сумма скачанного установщика не совпала с {SUMS_NAME}. Файл повреждён или подменён, обновление не установлено."
        ));
    }
    crate::log(&format!("Обновления: SHA256 файла {name} совпал с {SUMS_NAME}"));
    Ok(file)
}

/// Скачать SHA256SUMS.txt релиза и найти в нём сумму установщика.
fn fetch_expected_hash(url: &str, name: &str) -> Result<[u8; 32], String> {
    if !url.strip_prefix(RELEASE_DOWNLOAD).is_some_and(|path| !path.is_empty()) {
        return Err(format!("Ссылка на {SUMS_NAME} не ведёт к релизу AquaShell на GitHub."));
    }
    let output = run_curl(curl("30")?.args(["--max-filesize", SUMS_MAX_BYTES, "--"]).arg(url))
        .map_err(|error| format!("Не удалось скачать {SUMS_NAME} из релиза, обновление не установлено. {error}"))?;
    let text = std::str::from_utf8(&output.stdout)
        .map_err(|_| format!("Файл {SUMS_NAME} повреждён (не текст), обновление не установлено."))?;
    expected_hash(text, name)
}

/// Сумма файла name из текста SHA256SUMS.txt (строки «<64 hex>  <имя>» или «<64 hex> *<имя>»).
fn expected_hash(text: &str, name: &str) -> Result<[u8; 32], String> {
    let mut found: Option<[u8; 32]> = None;
    for line in text.trim_start_matches('\u{feff}').lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((hash, file)) = line.split_once(char::is_whitespace) else { continue };
        let file = file.trim_start();
        let file = file.strip_prefix('*').unwrap_or(file);
        if file != name {
            continue;
        }
        let hash = from_hex32(hash).ok_or_else(|| format!("В {SUMS_NAME} некорректная сумма для {name}, обновление не установлено."))?;
        if found.is_some_and(|other| other != hash) {
            return Err(format!("В {SUMS_NAME} две разные суммы для {name}, обновление не установлено."));
        }
        found = Some(hash);
    }
    found.ok_or_else(|| format!("В {SUMS_NAME} нет строки для {name}, установщик нельзя проверить. Обновление не установлено."))
}

fn from_hex32(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn cng(status: NTSTATUS, what: &str) -> Result<(), String> {
    if status.0 >= 0 {
        Ok(())
    } else {
        Err(format!("Не удалось посчитать SHA256 через Windows CNG ({what}, {:#x}).", status.0))
    }
}

/// SHA256 через Windows CNG (BCrypt), читаем кусками по 64 КБ.
fn sha256(reader: &mut impl Read) -> Result<[u8; 32], String> {
    unsafe {
        let mut alg = BCRYPT_ALG_HANDLE::default();
        cng(
            BCryptOpenAlgorithmProvider(&mut alg, BCRYPT_SHA256_ALGORITHM, None, BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS(0)),
            "BCryptOpenAlgorithmProvider",
        )?;
        let mut hash = BCRYPT_HASH_HANDLE::default();
        let result = (|| {
            cng(BCryptCreateHash(alg, &mut hash, None, None, 0), "BCryptCreateHash")?;
            let mut buffer = vec![0u8; 64 * 1024];
            loop {
                let read = reader
                    .read(&mut buffer)
                    .map_err(|error| format!("Не удалось прочитать скачанный установщик. {error}"))?;
                if read == 0 {
                    break;
                }
                cng(BCryptHashData(hash, &buffer[..read], 0), "BCryptHashData")?;
            }
            let mut out = [0u8; 32];
            cng(BCryptFinishHash(hash, &mut out, 0), "BCryptFinishHash")?;
            Ok(out)
        })();
        if !hash.0.is_null() {
            let _ = BCryptDestroyHash(hash);
        }
        let _ = BCryptCloseAlgorithmProvider(alg, 0);
        result
    }
}

pub(crate) fn curl(timeout: &str) -> Result<Command, String> {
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

pub(crate) fn run_curl(command: &mut Command) -> Result<Output, String> {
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
    let releases = collect_releases(|page| {
        let url = format!("{RELEASE_API}?per_page={PAGE_SIZE}&page={page}");
        let response = run_curl(curl("20")?.args([
            "--max-filesize", "8388608", "--max-redirs", "0",
            "-H", "Accept: application/vnd.github+json", "--", &url,
        ]))?;
        let body = std::str::from_utf8(&response.stdout)
            .map_err(|_| "Ответ GitHub содержит некорректный UTF-8.")?;
        parse_releases(body).map_err(str::to_owned)
    })?;
    plan_update(VERSION, releases)
}

/// GitHub может выдавать релизы не в порядке версий. Страницы забираются целиком,
/// включая старые, чтобы не потерять историю при перемешанном порядке публикации.
fn collect_releases(mut fetch: impl FnMut(usize) -> Result<Vec<Release>, String>) -> Result<Vec<Release>, String> {
    let mut all = Vec::new();
    for page in 1..=MAX_PAGES {
        let releases = fetch(page)?;
        if releases.len() > PAGE_SIZE {
            return Err("GitHub вернул слишком много релизов на странице.".into());
        }
        let last = releases.len() < PAGE_SIZE;
        all.extend(releases);
        if last {
            return Ok(all);
        }
    }
    Err("Список релизов превышает безопасный предел; история неполная.".into())
}

fn plan_update(installed: &str, releases: Vec<Release>) -> Result<Option<Update>, String> {
    let current = Version::parse(installed).ok_or("Некорректная версия AquaShell.")?;
    let mut newer: Vec<_> = releases.into_iter().filter(|r| {
        !r.draft && !r.prerelease && Version::parse(&r.tag).is_some_and(|v| {
            v.pre.is_none() && v.compare(current) == Ordering::Greater
        })
    }).collect();
    newer.sort_by(|a,b| Version::parse(&a.tag).unwrap().compare(Version::parse(&b.tag).unwrap()));
    // Две записи одного семантического номера с разными тегами/содержимым неоднозначны.
    // Дубликат страницы (тот же тег, точно те же данные) безопасно исключается.
    newer.dedup_by(|a,b| a == b);
    if newer.windows(2).any(|p| Version::parse(&p[0].tag).unwrap().compare(Version::parse(&p[1].tag).unwrap()) == Ordering::Equal) {
        return Err("В GitHub есть неоднозначные теги одной версии.".into());
    }
    let Some(target) = newer.last() else { return Ok(None); };
    let asset = target.assets.iter().find(|a| {
        select_asset(std::slice::from_ref(a)).is_some() && exact_asset_url(&target.tag, a)
    }).ok_or("В последнем стабильном релизе нет подходящего установщика AquaShell.")?;
    let sums = target.assets.iter().find(|a| a.name == SUMS_NAME && exact_asset_url(&target.tag, a))
        .map(|a| a.url.clone());
    // Требование любой пропущенной стабильной версии распространяется на целевое
    // обновление. Более новый optional не снимает ранее опубликованное требование.
    let required = newer.iter().any(|r| is_required(&r.body));
    let history = render_history(&newer);
    if history.len() > 2 * 1024 * 1024 { return Err("Полная история обновлений слишком велика для безопасного показа.".into()); }
    let version = target.tag.strip_prefix('v').unwrap_or(&target.tag).to_owned();
    Ok(Some(Update { version, tag: target.tag.clone(), required, history, name: asset.name.clone(), url: asset.url.clone(), sums_url: sums }))
}

fn exact_asset_url(tag: &str, asset: &Asset) -> bool {
    if Version::parse(tag).is_none() || asset.name.is_empty() ||
        !asset.name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')) {
        return false;
    }
    // Не принимаем соседний репозиторий, вложенный путь, параметры или переадресацию
    // из тела описания релиза. GitHub может кодировать плюс build metadata.
    let canonical = format!("{RELEASE_DOWNLOAD}{tag}/{}", asset.name);
    let encoded = format!("{RELEASE_DOWNLOAD}{}/{}", tag.replace('+', "%2B"), asset.name);
    asset.url == canonical || asset.url == encoded
}

/// Метаданные распознаются исключительно по целой первой строке (совместимость:
/// отсутствующий, ошибочный или неизвестный маркер = optional). Маркер внутри
/// примера/описания или code fence не имеет силы.
fn is_required(body: &str) -> bool {
    body.trim_start_matches('\u{feff}').lines().next().map(str::trim) == Some(REQUIRED_MARKER)
}

fn render_history(releases: &[Release]) -> String {
    let mut text = String::new();
    for release in releases.iter().rev() {
        if !text.is_empty() { text.push_str("\r\n\r\n"); }
        let version = release.tag.strip_prefix('v').unwrap_or(&release.tag);
        text.push_str(&format!("Версия {version}{}\r\n", if is_required(&release.body) { " · обязательная" } else { "" }));
        let body = release.body.trim_start_matches('\u{feff}');
        let mut lines = body.lines().peekable();
        if matches!(lines.peek().map(|l| l.trim()), Some(REQUIRED_MARKER | OPTIONAL_MARKER)) { lines.next(); }
        let plain = lines.map(safe_plain_line).collect::<Vec<_>>().join("\r\n");
        let plain = plain.trim();
        if plain.is_empty() {
            text.push_str("Описание релиза отсутствует.");
        } else {
            text.push_str(plain);
        }
    }
    text
}

/// Стандартное read-only поле Windows, не HTML/Markdown-шаблон. Убираем управляющие
/// символы и bidi-коды (включая NUL); ссылки, теги и команды лишь видимый текст.
fn safe_plain_line(line: &str) -> String {
    line.chars().filter(|ch| *ch == '\t' || (!ch.is_control() && !matches!(*ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200e}' | '\u{200f}'))).collect()
}
/// Ссылка на SHA256SUMS.txt: только из того же релиза, что и установщик (та же папка download/<тег>/).
#[cfg(test)]
fn sums_url(assets: &[Asset], installer_url: &str) -> Option<String> {
    let dir = |url: &str| url.strip_prefix(RELEASE_DOWNLOAD).and_then(|path| path.rsplit_once('/')).map(|(dir, _)| dir.to_owned());
    let installer_dir = dir(installer_url).filter(|dir| !dir.is_empty())?;
    assets
        .iter()
        .find(|asset| asset.name == SUMS_NAME && !asset.url.is_empty())
        .filter(|asset| dir(&asset.url).as_deref() == Some(installer_dir.as_str()))
        .map(|asset| asset.url.clone())
}

fn report_error(action: &str, error: &str, show: bool) {
    let message = format!("{action}: {error}");
    STATE.lock().unwrap().status = message.clone();
    crate::log(&format!("Обновления: {message}"));
    if show {
        update_dialog(action, error, false);
    }
}

#[derive(Clone, Copy)]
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

#[derive(Clone, Default, PartialEq, Eq, Debug)]
struct Asset {
    name: String,
    url: String,
}

#[derive(Clone, Default, PartialEq, Eq, Debug)]
struct Release {
    tag: String,
    body: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

fn select_asset(assets: &[Asset]) -> Option<&Asset> {
    assets.iter().find(|asset| {
        asset.name.starts_with("AquaShell-Setup")
            && asset.name.ends_with(".exe")
            && !asset.url.is_empty()
    })
}

#[cfg(test)]
fn parse_release(body: &str) -> Result<Release, &'static str> {
    let mut json = Json(body);
    let release = read_release(&mut json, false)?;
    if !json.0.trim().is_empty() { return Err(INVALID_JSON); }
    Ok(release)
}

fn parse_releases(body: &str) -> Result<Vec<Release>, &'static str> {
    let mut json = Json(body);
    let mut releases = Vec::new();
    json.list('[', ']', |json| {
        releases.push(read_release(json, true)?);
        if releases.len() > PAGE_SIZE { return Err(INVALID_JSON); }
        Ok(())
    })?;
    if !json.0.trim().is_empty() { return Err(INVALID_JSON); }
    Ok(releases)
}

fn read_release(json: &mut Json<'_>, require_flags: bool) -> Result<Release, &'static str> {
    let mut release = Release::default();
    let mut fields = std::collections::HashSet::new();
    json.object(|key, json| match key {
        "tag_name" | "body" | "draft" | "prerelease" | "assets" => {
            if !fields.insert(key.to_owned()) { return Err(INVALID_JSON); }
            match key {
                "tag_name" => { release.tag = json.string()?; Ok(()) }
                "body" => {
                    if json.literal("null") { release.body = String::new(); }
                    else { release.body = json.string()?; }
                    Ok(())
                }
                "draft" => { release.draft = json.boolean()?; Ok(()) }
                "prerelease" => { release.prerelease = json.boolean()?; Ok(()) }
                "assets" => json.list('[', ']', |json| {
                    let mut asset = Asset::default();
                    let mut keys = std::collections::HashSet::new();
                    json.object(|key, json| match key {
                        "name" | "browser_download_url" => {
                            if !keys.insert(key.to_owned()) { return Err(INVALID_JSON); }
                            let value = json.string()?;
                            if key == "name" { asset.name = value; } else { asset.url = value; }
                            Ok(())
                        }
                        _ => json.skip(0),
                    })?;
                    release.assets.push(asset);
                    Ok(())
                }),
                _ => unreachable!(),
            }
        }
        _ => json.skip(0),
    })?;
    if release.tag.is_empty() {
        return Err("В ответе GitHub отсутствует тег релиза.");
    }
    if require_flags && (!fields.contains("draft") || !fields.contains("prerelease")) {
        return Err("В ответе GitHub отсутствуют признаки стабильного релиза.");
    }
    Ok(release)
}
const INVALID_JSON: &str = "Некорректный JSON в ответе GitHub.";

// Читаем лишь поля релиза и вложений, остальные значения пропускаем.
struct Json<'a>(&'a str);

impl Json<'_> {
    fn literal(&mut self, value: &str) -> bool {
        self.0 = self.0.trim_start();
        if let Some(rest) = self.0.strip_prefix(value) { self.0 = rest; true } else { false }
    }

    fn boolean(&mut self) -> Result<bool, &'static str> {
        if self.literal("true") { Ok(true) }
        else if self.literal("false") { Ok(false) }
        else { Err(INVALID_JSON) }
    }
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

    #[test]
    fn sha256_known_values() {
        let hex = |data: &[u8]| to_hex(&sha256(&mut std::io::Cursor::new(data.to_vec())).unwrap());
        assert_eq!(hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        // больше одного куска чтения (64 КБ)
        let big = vec![b'a'; 1_000_000];
        assert_eq!(hex(&big), "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0");
    }

    #[test]
    fn reads_sha256sums() {
        let setup = "ab".repeat(32);
        let zip = "CD".repeat(32);
        // так пишет pack_release.ps1: «hash  имя», ASCII, CRLF
        let text = format!("{setup}  AquaShell-Setup-0.9.1.exe\r\n{}  aqua_shell.exe\r\n{zip}  AquaShell-0.9.1.zip\r\n", "00".repeat(32));
        assert_eq!(to_hex(&expected_hash(&text, "AquaShell-Setup-0.9.1.exe").unwrap()), setup);
        assert_eq!(to_hex(&expected_hash(&text, "AquaShell-0.9.1.zip").unwrap()), zip.to_lowercase());
        // двоичный режим sha256sum и BOM
        let text = format!("\u{feff}{setup} *AquaShell-Setup-0.9.1.exe\n");
        assert!(expected_hash(&text, "AquaShell-Setup-0.9.1.exe").is_ok());
        assert!(expected_hash(&text, "AquaShell-Setup-0.9.2.exe").is_err());
        assert!(expected_hash("xyz  AquaShell-Setup-0.9.1.exe\n", "AquaShell-Setup-0.9.1.exe").is_err());
        assert!(expected_hash("", "AquaShell-Setup-0.9.1.exe").is_err());
        let twice = format!("{setup}  a.exe\n{zip}  a.exe\n");
        assert!(expected_hash(&twice, "a.exe").is_err());
    }

    #[test]
    fn sums_only_from_same_release() {
        let base = "https://github.com/TanjiroCat993/AquaShell/releases/download/";
        let asset = |name: &str, url: String| Asset { name: name.into(), url };
        let setup = format!("{base}v0.9.1/AquaShell-Setup-0.9.1.exe");
        let good = [asset("AquaShell-Setup-0.9.1.exe", setup.clone()), asset(SUMS_NAME, format!("{base}v0.9.1/{SUMS_NAME}"))];
        assert_eq!(sums_url(&good, &setup), Some(format!("{base}v0.9.1/{SUMS_NAME}")));
        let other_tag = [asset(SUMS_NAME, format!("{base}v0.9.0/{SUMS_NAME}"))];
        assert_eq!(sums_url(&other_tag, &setup), None);
        let foreign = [asset(SUMS_NAME, format!("https://example.com/v0.9.1/{SUMS_NAME}"))];
        assert_eq!(sums_url(&foreign, &setup), None);
        assert_eq!(sums_url(&[], &setup), None);
    }


    fn release(tag: &str, body: &str) -> Release {
        let asset = format!("AquaShell-Setup-{}.exe", tag.trim_start_matches('v'));
        Release {
            tag: tag.into(), body: body.into(), draft: false, prerelease: false,
            assets: vec![
                Asset { name: asset.clone(), url: format!("{RELEASE_DOWNLOAD}{tag}/{asset}") },
                Asset { name: SUMS_NAME.into(), url: format!("{RELEASE_DOWNLOAD}{tag}/{SUMS_NAME}") }
            ]
        }
    }

    #[test]
    fn history_and_policy_cover_all_skipped_versions() {
        let mut draft = release("v8.0.0", "Draft");
        draft.draft = true;
        let mut preview = release("v9.0.0", "Preview");
        preview.prerelease = true;
        let input = vec![
            release("v1.10.0", "Change C"), release("v1.0.0", "Installed"),
            release("v1.2.0", &format!("{REQUIRED_MARKER}\nChange A")),
            release("v1.9.0", &format!("{OPTIONAL_MARKER}\nChange B")),
            release("v10.0.0-rc.2", "Prerelease by semver"),
            release("v0.9.0", "Old"), draft, preview
        ];
        let update = plan_update("1.0.0", input).unwrap().unwrap();
        assert_eq!(update.version, "1.10.0");
        assert!(update.required);
        assert!(update.sums_url.is_some());
        assert!(update.history.find("Change C").unwrap() < update.history.find("Change B").unwrap());
        assert!(update.history.find("Change B").unwrap() < update.history.find("Change A").unwrap());
        for hidden in ["Installed", "Draft", "Preview", "Prerelease by semver", "Old", REQUIRED_MARKER, OPTIONAL_MARKER] {
            assert!(!update.history.contains(hidden));
        }
    }

    #[test]
    fn policy_marker_is_explicit_and_unambiguous() {
        assert!(is_required(REQUIRED_MARKER));
        assert!(is_required(&format!("\u{feff}{REQUIRED_MARKER}\r\nFix")));
        assert!(!is_required(OPTIONAL_MARKER));
        assert!(!is_required("required"));
        assert!(!is_required(&format!("Example:\n{REQUIRED_MARKER}")));
        assert!(!is_required(&format!("{REQUIRED_MARKER} ignored")));
        assert!(!is_required("<!-- AQUASHELL-UPDATE: REQUIRED -->"));
        assert!(!plan_update("1.0.0", vec![release("1.1.0", "Plain changes")]).unwrap().unwrap().required);
    }

    #[test]
    fn paginated_json_fixtures_are_complete_and_fail_open() {
        let full = format!("[{}]", (0..100).map(|i| format!(r#"{{"tag_name":"v0.0.{i}","draft":false,"prerelease":false,"body":null,"assets":[]}}"#)).collect::<Vec<_>>().join(","));
        let tail = r#"[{"tag_name":"v2.0.0","draft":false,"prerelease":false,"body":"<!-- aquashell-update: required -->\nChanges \u0410","assets":[{"name":"AquaShell-Setup-2.0.0.exe","browser_download_url":"https://github.com/TanjiroCat993/AquaShell/releases/download/v2.0.0/AquaShell-Setup-2.0.0.exe"},{"name":"SHA256SUMS.txt","browser_download_url":"https://github.com/TanjiroCat993/AquaShell/releases/download/v2.0.0/SHA256SUMS.txt"}]}]"#;
        let mut requested = Vec::new();
        let data = collect_releases(|page| {
            requested.push(page);
            parse_releases(if page==1 { &full } else { tail }).map_err(str::to_owned)
        }).unwrap();
        assert_eq!(requested, vec![1,2]);
        assert_eq!(data.len(), 101);
        assert!(plan_update("1.0.0", data).unwrap().unwrap().required);
        assert!(collect_releases(|page| if page==1 { parse_releases(&full).map_err(str::to_owned) } else { Err("offline".into()) }).is_err());
        assert!(collect_releases(|_| parse_releases(&full).map_err(str::to_owned)).is_err());
        assert!(parse_releases(r#"[{"tag_name":"v2.0.0","draft":"false"}]"#).is_err());
        assert!(parse_releases(r#"[{"tag_name":"v2.0.0","tag_name":"v3.0.0"}]"#).is_err());
        assert!(parse_releases(r#"[{"tag_name":"v2.0.0"}]"#).is_err());
    }

    #[test]
    fn exact_release_asset_provenance_and_ambiguous_tags() {
        let mut bad = release("v2.0.0", "");
        bad.assets[0].url = format!("{RELEASE_DOWNLOAD}v1.0.0/AquaShell-Setup-2.0.0.exe");
        assert!(plan_update("1.0.0", vec![bad]).is_err());
        let mut foreign = release("v2.0.0", "");
        foreign.assets[0].url += "?download=malware";
        assert!(plan_update("1.0.0", vec![foreign]).is_err());
        let mut sums = release("v2.0.0", REQUIRED_MARKER);
        sums.assets[1].url = "https://example.com/SHA256SUMS.txt".into();
        assert!(plan_update("1.0.0", vec![sums]).unwrap().unwrap().sums_url.is_none());
        assert!(plan_update("1.0.0", vec![release("v2.0.0", "A"),release("2.0.0", "B")]).is_err());
        let r = release("v2.0.0", "A");
        assert!(plan_update("1.0.0", vec![r.clone(), r]).is_ok());
        assert!(plan_update("1.0.0", vec![release("1.0.0+build.2", "A")]).unwrap().is_none());
    }

    #[test]
    fn no_active_content_and_no_fabricated_changelog() {
        let r = release("v2.0.0", &format!("{OPTIONAL_MARKER}\n<script>alert(1)</script>\n[download](https://bad.example/x)\0\u{202e}!"));
        let history = plan_update("1.0.0", vec![r]).unwrap().unwrap().history;
        assert!(history.contains("<script>alert(1)</script>"));
        assert!(history.contains("[download](https://bad.example/x)"));
        assert!(!history.contains('\0'));
        assert!(!history.contains('\u{202e}'));
        assert!(!history.contains(OPTIONAL_MARKER));
        assert!(plan_update("1.0.0", vec![release("2.0.0","")]).unwrap().unwrap().history.contains("Описание релиза отсутствует."));
    }

    #[test]
    fn mandatory_only_hard_after_previous_launch_or_settings_and_when_installable() {
        assert!(!hard_prompt(true, true, true, Trigger::Startup, false));
        assert!(hard_prompt(true, true, true, Trigger::Startup, true));
        assert!(hard_prompt(true, true, true, Trigger::Settings, false));
        assert!(!hard_prompt(false, true, true, Trigger::Settings, true));
        assert!(!hard_prompt(true, false, true, Trigger::Settings, true));
        assert!(!hard_prompt(true, true, false, Trigger::Settings, true));
        assert!(already_deferred("1.0.0", Some("1.1.0")));
        assert!(!already_deferred("1.1.0", Some("1.1.0")));
        assert!(!already_deferred("1.0.0", Some("broken")));
    }

}
