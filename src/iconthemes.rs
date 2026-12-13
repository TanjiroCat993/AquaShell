//! Наборы иконок: папки C:\Users\<имя>\dev-tools\icon-packs\<id>\ с файлом pack.json.
//!
//! Набор даёт иконки приложений для дока ("apps": имя exe -> PNG) и системные иконки Проводника
//! ("system": папка, открытая папка, диск, корзина -> .ico). Док берёт иконки отсюда сразу, без перезапуска.
//! Системные иконки пишутся в реестр отдельным запуском `aqua_shell.exe --apply-icons <id>` с правами администратора:
//! этот запуск не берёт мьютекс одиночного экземпляра, не создаёт окон, только пишет реестр и выходит.
//!
//! Формат pack.json (UTF-8):
//! { "id", "name", "author", "preview", "restore", "system": {folder, folder_open, drive, trash_empty, trash_full,
//!   desktop, documents, downloads, pictures, music, videos, this_pc, drive_system},
//!   "apps": { "explorer.exe": "apps/finder.png", ... } }
//! Ключи system, кроме первых пяти, необязательны: чего нет в наборе, того не трогаем. Особые папки меняются через их
//! desktop.ini, «Этот компьютер» через HKCU CLSID (оба без прав администратора, до запуска runas), drive_system через HKLM DriveIcons.
//! serde_json в зависимостях нет, поэтому ниже маленький разбор JSON.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use windows::core::PCWSTR;
use windows::Win32::System::Registry::*;

/// Ключ настройки: выбранный набор.
pub const THEME_KEY: &str = "icon_theme";
/// Ключ настройки: своя папка с наборами.
pub const DIR_KEY: &str = "icon_packs_dir";
/// Набор по умолчанию: обычные иконки Windows.
pub const STANDARD: &str = "standard";
/// Сколько наборов показываем в настройках.
pub const MAX_PACKS: usize = 8;

const SHELL_ICONS: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\Shell Icons";
const TRASH_ICON: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\DefaultIcon";
const THIS_PC_ICON: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\CLSID\{20D04FE0-3AEA-1069-A2D8-08002B30309D}\DefaultIcon";
const DRIVE_ICONS: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\DriveIcons";
const BACKUP_FILE: &str = "icons_backup.txt";

#[derive(Debug, Clone, Default)]
pub struct Pack {
    pub id: String,
    pub name: String,
    pub author: String,
    pub preview: Option<PathBuf>,
    /// ключ (folder, folder_open, drive, trash_empty, trash_full, desktop, documents, downloads, pictures, music, videos,
    /// this_pc, drive_system) -> файл .ico
    pub system: HashMap<String, PathBuf>,
    /// имя exe (нижний регистр) или AUMID -> PNG
    pub apps: HashMap<String, PathBuf>,
    /// вернуть системные иконки Windows
    pub restore: bool,
}

impl Pack {
    fn builtin_standard() -> Pack {
        Pack { id: STANDARD.into(), name: "Стандартные".into(), author: "Windows".into(), restore: true, ..Default::default() }
    }
}

struct State {
    theme: String,
    current: Option<Arc<Pack>>,
    list: Option<Vec<Arc<Pack>>>,
    gen: u64,
}

static STATE: Mutex<State> = Mutex::new(State { theme: String::new(), current: None, list: None, gen: 1 });

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------- пути ----------------

/// Папка с наборами: настройка icon_packs_dir, иначе <профиль>\dev-tools\icon-packs.
pub fn packs_dir() -> PathBuf {
    if let Some(d) = crate::setting(DIR_KEY).map(|d| d.trim().trim_matches('"').to_string()).filter(|d| !d.is_empty()) {
        return PathBuf::from(d);
    }
    default_dir()
}

fn default_dir() -> PathBuf {
    let base = std::env::var("USERPROFILE").unwrap_or_else(|_| "C:\\Users\\Public".into());
    PathBuf::from(base).join("dev-tools").join("icon-packs")
}

// ---------------- чтение наборов ----------------

fn order_key(id: &str) -> (usize, String) {
    let rank = ["standard", "claude", "tahoe-light", "tahoe-dark", "tahoe-glass"].iter().position(|x| *x == id).unwrap_or(99);
    (rank, id.to_string())
}

/// Прочитать все наборы из папки. Стандартный есть всегда и идёт первым.
pub fn scan(dir: &Path) -> Vec<Pack> {
    let mut out: Vec<Pack> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if !p.is_dir() {
                continue;
            }
            let Some(pack) = read_pack(&p) else { continue };
            if !out.iter().any(|x| x.id == pack.id) {
                out.push(pack);
            }
        }
    }
    if !out.iter().any(|p| p.id == STANDARD) {
        out.push(Pack::builtin_standard());
    }
    out.sort_by_key(|p| order_key(&p.id));
    out
}

/// Один набор по папке: pack.json внутри.
pub fn read_pack(dir: &Path) -> Option<Pack> {
    let text = std::fs::read_to_string(dir.join("pack.json")).ok()?;
    let text = text.trim_start_matches('\u{feff}');
    let json = Json::parse(text)?;
    let folder_id = dir.file_name()?.to_string_lossy().to_string();
    let id = json.get("id").and_then(Json::as_str).map(str::trim).filter(|s| !s.is_empty()).unwrap_or(&folder_id).to_string();
    let name = json.get("name").and_then(Json::as_str).map(str::trim).filter(|s| !s.is_empty()).unwrap_or(&id).to_string();
    let author = json.get("author").and_then(Json::as_str).unwrap_or("").trim().to_string();
    let rel = |s: &str| -> PathBuf { dir.join(s.replace('/', "\\")) };
    let preview = json.get("preview").and_then(Json::as_str).filter(|s| !s.is_empty()).map(rel).filter(|p| p.exists());
    let mut system = HashMap::new();
    if let Some(Json::Obj(o)) = json.get("system") {
        for (k, v) in o {
            if let Some(f) = v.as_str().filter(|s| !s.is_empty()) {
                let p = rel(f);
                if p.exists() {
                    system.insert(k.clone(), p);
                }
            }
        }
    }
    let mut apps = HashMap::new();
    if let Some(Json::Obj(o)) = json.get("apps") {
        for (k, v) in o {
            if let Some(f) = v.as_str().filter(|s| !s.is_empty()) {
                let p = rel(f);
                if p.exists() {
                    apps.insert(k.trim().to_lowercase(), p);
                }
            }
        }
    }
    let restore = matches!(json.get("restore"), Some(Json::Bool(true)));
    Some(Pack { id, name, author, preview, system, apps, restore })
}

/// Список для настроек (кэш; сбрасывается в rescan и reload).
pub fn list() -> Vec<Arc<Pack>> {
    let mut s = state();
    if s.list.is_none() {
        s.list = Some(scan(&packs_dir()).into_iter().map(Arc::new).collect());
    }
    s.list.clone().unwrap_or_default()
}

/// Перечитать папку наборов при следующем обращении (окно настроек открылось).
pub fn rescan() {
    let mut s = state();
    s.list = None;
    s.current = None;
}

/// Выбранный набор (id) из настроек.
pub fn current_id() -> String {
    crate::setting(THEME_KEY).map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).unwrap_or_else(|| STANDARD.into())
}

/// Настройки поменялись: перечитать выбранный набор. Номер поколения растёт, если набор другой.
pub fn reload() {
    let id = current_id();
    let mut s = state();
    if s.theme != id {
        s.theme = id.clone();
        s.current = None;
        s.gen += 1;
    }
    drop(s);
}

/// Номер поколения: меняется, когда выбрали другой набор или пересканировали папку.
pub fn generation() -> u64 {
    state().gen
}

/// Выбранный набор (None: стандартный или набор не найден).
pub fn current() -> Option<Arc<Pack>> {
    {
        let s = state();
        if let Some(p) = &s.current {
            return Some(p.clone());
        }
    }
    let id = current_id();
    if id == STANDARD {
        return None;
    }
    let found = list().into_iter().find(|p| p.id == id)?;
    let mut s = state();
    s.theme = id;
    s.current = Some(found.clone());
    Some(found)
}

fn file_name_lower(p: &str) -> String {
    p.trim().trim_matches('"').rsplit(['\\', '/']).next().unwrap_or("").to_lowercase()
}

/// Имена-кандидаты для поиска иконки в наборе: имя exe, цель ярлыка, AUMID.
pub fn names_for(candidates: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut add = |s: String| {
        if !s.is_empty() && !out.contains(&s) {
            out.push(s);
        }
    };
    for c in candidates {
        let c = c.trim().trim_matches('"');
        if c.is_empty() {
            continue;
        }
        let low = c.to_lowercase();
        if let Some(a) = low.strip_prefix("shell:appsfolder\\") {
            add(a.to_string());
            continue;
        }
        if low.ends_with(".lnk") {
            if let Some((target, _)) = crate::icons::link_info(c) {
                add(file_name_lower(&target));
            }
        }
        add(file_name_lower(c));
        add(low);
    }
    out
}

/// Иконка приложения из выбранного набора, размер px (None: в наборе нет или набор стандартный).
pub fn app_icon(names: &[String], px: u32) -> Option<crate::icons::Icon> {
    let pack = current()?;
    let path = names.iter().find_map(|n| pack.apps.get(n))?;
    crate::icons::from_file_plain(&path.to_string_lossy(), px)
}

/// Иконка корзины для дока из системных иконок набора.
pub fn trash_icon(full: bool, px: u32) -> Option<crate::icons::Icon> {
    let pack = current()?;
    let key = if full { "trash_full" } else { "trash_empty" };
    let path = pack.system.get(key)?;
    crate::icons::from_file_plain(&path.to_string_lossy(), px)
}

/// Строка в &'static str (названия наборов попадают в раскладку окна настроек). Повторы не копятся.
pub fn intern(s: &str) -> &'static str {
    static POOL: Mutex<Option<HashMap<String, &'static str>>> = Mutex::new(None);
    let mut g = POOL.lock().unwrap_or_else(|e| e.into_inner());
    let m = g.get_or_insert_with(HashMap::new);
    if let Some(v) = m.get(s) {
        return v;
    }
    let leaked: &'static str = Box::leak(s.to_string().into_boxed_str());
    m.insert(s.to_string(), leaked);
    leaked
}

// ---------------- применение системных иконок ----------------

/// Запросить у системы применение системных иконок набора id: отдельный запуск с правами администратора.
/// Блокирует, пока тот не закончится; вызывать из фонового потока. Ok(код выхода).
pub fn apply_system_elevated(id: &str) -> Result<u32, String> {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
    use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let params = format!(
        "--apply-icons \"{}\" \"{}\" \"{}\"",
        id.replace('"', ""),
        packs_dir().to_string_lossy().trim_end_matches(['\\', '/']),
        crate::icons::store_dir().to_string_lossy().trim_end_matches(['\\', '/'])
    );
    let file = HSTRING::from(exe.to_string_lossy().as_ref());
    let args = HSTRING::from(params.as_str());
    let mut sei = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: windows::core::w!("runas"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(args.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    unsafe {
        ShellExecuteExW(&mut sei).map_err(|e| format!("запуск с правами администратора не удался: {e}"))?;
        let h = sei.hProcess;
        if h.is_invalid() {
            return Err("процесс не создан".into());
        }
        let waited = WaitForSingleObject(h, 60_000);
        let mut code = 0u32;
        let _ = GetExitCodeProcess(h, &mut code);
        let _ = CloseHandle(h);
        if waited != WAIT_OBJECT_0 {
            return Err("запуск с правами администратора не завершился за минуту".into());
        }
        Ok(code)
    }
}

/// Применить набор в фоне: настройки уже записаны. Сначала часть без прав администратора
/// (особые папки пользователя и «Этот компьютер»), потом системные иконки с повышением.
pub fn apply_system_async(id: String) {
    std::thread::spawn(move || {
        let packs = scan(&packs_dir());
        match packs.iter().find(|p| p.id == id) {
            Some(pack) => match write_user_part(pack, &crate::icons::store_dir()) {
                Ok(()) => crate::log(&format!("иконки: папки пользователя набора {id} обработаны")),
                Err(e) => crate::log(&format!("иконки: {e}")),
            },
            None => crate::log(&format!("иконки: набор {id} не найден, папки пользователя пропущены")),
        }
        match apply_system_elevated(&id) {
            Ok(0) => crate::log(&format!("иконки: системные иконки набора {id} применены")),
            Ok(c) => crate::log(&format!("иконки: --apply-icons {id} завершился с кодом {c}")),
            Err(e) => crate::log(&format!("иконки: {e}")),
        }
    });
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn open_key(root: HKEY, sub: &str) -> Option<HKEY> {
    let path = wide(sub);
    let mut hk = HKEY::default();
    let rc = unsafe { RegCreateKeyExW(root, PCWSTR(path.as_ptr()), None, PCWSTR::null(), REG_OPTION_NON_VOLATILE, KEY_READ | KEY_SET_VALUE, None, &mut hk, None) };
    rc.is_ok().then_some(hk)
}

/// Открыть существующий ключ на чтение, ничего не создавая.
fn open_key_ro(root: HKEY, sub: &str) -> Option<HKEY> {
    let path = wide(sub);
    let mut hk = HKEY::default();
    let rc = unsafe { RegOpenKeyExW(root, PCWSTR(path.as_ptr()), None, KEY_READ, &mut hk) };
    rc.is_ok().then_some(hk)
}

fn key_exists(root: HKEY, sub: &str) -> bool {
    match open_key_ro(root, sub) {
        Some(hk) => {
            unsafe {
                let _ = RegCloseKey(hk);
            }
            true
        }
        None => false,
    }
}

fn delete_key(root: HKEY, sub: &str) -> bool {
    let p = wide(sub);
    let rc = unsafe { RegDeleteKeyW(root, PCWSTR(p.as_ptr())) };
    rc.is_ok() || rc == windows::Win32::Foundation::ERROR_FILE_NOT_FOUND
}

/// Значение строкой (без раскрытия %переменных%) и его тип (REG_SZ или REG_EXPAND_SZ).
fn read_str(hk: HKEY, name: &str) -> Option<(String, REG_VALUE_TYPE)> {
    let n = wide(name);
    let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND;
    let mut ty = REG_VALUE_TYPE(0);
    let mut len = 0u32;
    unsafe {
        if RegGetValueW(hk, PCWSTR::null(), PCWSTR(n.as_ptr()), flags, Some(&mut ty as *mut REG_VALUE_TYPE), None, Some(&mut len as *mut u32)).is_err() || len < 2 {
            return None;
        }
        let mut buf = vec![0u8; len as usize];
        let p = buf.as_mut_ptr() as *mut std::ffi::c_void;
        if RegGetValueW(hk, PCWSTR::null(), PCWSTR(n.as_ptr()), flags, Some(&mut ty as *mut REG_VALUE_TYPE), Some(p), Some(&mut len as *mut u32)).is_err() {
            return None;
        }
        let u: Vec<u16> = buf[..(len as usize).min(buf.len())].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        Some((String::from_utf16_lossy(&u).trim_end_matches('\0').to_string(), ty))
    }
}

fn write_str(hk: HKEY, name: &str, value: &str, ty: REG_VALUE_TYPE) -> bool {
    let n = wide(name);
    let v = wide(value);
    let bytes: Vec<u8> = v.iter().flat_map(|c| c.to_le_bytes()).collect();
    unsafe { RegSetValueExW(hk, PCWSTR(n.as_ptr()), None, ty, Some(&bytes)).is_ok() }
}

fn delete_value(hk: HKEY, name: &str) -> bool {
    let n = wide(name);
    let rc = unsafe { RegDeleteValueW(hk, PCWSTR(n.as_ptr())) };
    // значения и так нет: тоже хорошо
    rc.is_ok() || rc == windows::Win32::Foundation::ERROR_FILE_NOT_FOUND
}

/// Значения реестра, которые трогает AquaShell всегда: (HKLM или HKCU, ключ, имя значения).
const TARGETS: [(bool, &str, &str); 6] = [
    (true, SHELL_ICONS, "3"),
    (true, SHELL_ICONS, "4"),
    (true, SHELL_ICONS, "8"),
    (false, TRASH_ICON, ""),
    (false, TRASH_ICON, "empty"),
    (false, TRASH_ICON, "full"),
];

fn root_of(hklm: bool) -> HKEY {
    if hklm {
        HKEY_LOCAL_MACHINE
    } else {
        HKEY_CURRENT_USER
    }
}

fn hive_name(hklm: bool) -> &'static str {
    if hklm {
        "HKLM"
    } else {
        "HKCU"
    }
}

// ---------------- бэкап ----------------
//
// Файл icons_backup.txt в папке данных, одна запись на строку, пустые и «#» пропускаются:
//   куст|ключ|имя значения|SZ или EXPAND|данные   значение реестра как было (имя пустое: значение по умолчанию)
//   куст|ключ|имя значения|нет                    значения не было
//   KEY|куст|ключ|1 или 0                         ключ существовал до нас (0: при откате удалить)
//   INI|id|путь папки|1 или 0|кодировка|1 или 0|инд:строка|...
//        desktop.ini особой папки: файл был (1) или нет (0), кодировка (utf16le, utf8bom, ansi), раздел
//        [.ShellClassInfo] добавили мы (1), далее исходные строки IconResource/IconFile/IconIndex с их
//        номером внутри раздела. В полях INI «%», «|», CR и LF экранированы как %25, %7C, %0D, %0A.
// Запись добавляется только если такой ещё нет: в файле всегда самые первые, исходные значения.

fn backup_path(data_dir: &Path) -> PathBuf {
    data_dir.join(BACKUP_FILE)
}

fn read_backup(data_dir: &Path) -> Vec<String> {
    std::fs::read_to_string(backup_path(data_dir))
        .unwrap_or_default()
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .map(String::from)
        .collect()
}

/// Дописать записи (id, строка), которых в бэкапе ещё нет. Строка начинается с id и «|».
fn backup_missing(data_dir: &Path, entries: &[(String, String)]) -> Result<(), String> {
    let file = backup_path(data_dir);
    let existing = std::fs::read_to_string(&file).unwrap_or_default();
    let mut add = String::new();
    for (id, line) in entries {
        let pre = format!("{id}|");
        if !existing.lines().any(|l| l.starts_with(&pre)) && !add.lines().any(|l| l.starts_with(&pre)) {
            add.push_str(line);
            add.push('\n');
        }
    }
    if add.is_empty() {
        return Ok(());
    }
    let mut out = if existing.is_empty() {
        String::from("# Прежние значения иконок до первой записи AquaShell (формат описан в iconthemes.rs)\n")
    } else if existing.ends_with('\n') {
        existing
    } else {
        existing + "\n"
    };
    out.push_str(&add);
    let _ = std::fs::create_dir_all(data_dir);
    std::fs::write(&file, out).map_err(|e| format!("бэкап {} не записался: {e}", file.display()))
}

/// Запись о значении реестра: (id, строка). Ключ не создаётся.
fn value_entry(hklm: bool, sub: &str, name: &str) -> (String, String) {
    let id = format!("{}|{}|{}", hive_name(hklm), sub, name);
    let cur = open_key_ro(root_of(hklm), sub).and_then(|hk| {
        let r = read_str(hk, name);
        unsafe {
            let _ = RegCloseKey(hk);
        }
        r
    });
    let line = match cur {
        Some((v, ty)) => format!("{id}|{}|{v}", if ty == REG_EXPAND_SZ { "EXPAND" } else { "SZ" }),
        None => format!("{id}|нет"),
    };
    (id, line)
}

/// Запись о существовании ключа.
fn key_entry(hklm: bool, sub: &str) -> (String, String) {
    let id = format!("KEY|{}|{}", hive_name(hklm), sub);
    let line = format!("{id}|{}", key_exists(root_of(hklm), sub) as u8);
    (id, line)
}

/// Прежнее значение: None (записи нет), Some(None) (значения не было), Some(Some((данные, тип))).
fn backup_value(lines: &[String], hklm: bool, sub: &str, name: &str) -> Option<Option<(String, REG_VALUE_TYPE)>> {
    let pre = format!("{}|{}|{}|", hive_name(hklm), sub, name);
    let l = lines.iter().find(|l| l.starts_with(&pre))?;
    let rest = &l[pre.len()..];
    if rest == "нет" {
        return Some(None);
    }
    let (ty, v) = rest.split_once('|')?;
    Some(Some((v.to_string(), if ty == "EXPAND" { REG_EXPAND_SZ } else { REG_SZ })))
}

fn backup_key_existed(lines: &[String], hklm: bool, sub: &str) -> Option<bool> {
    let pre = format!("KEY|{}|{}|", hive_name(hklm), sub);
    lines.iter().find(|l| l.starts_with(&pre)).map(|l| l[pre.len()..].trim() == "1")
}

// ---------------- значение по умолчанию подключа (Этот компьютер, диск системы) ----------------

/// Записать значение по умолчанию ключа tracked.last(). tracked: цепочка ключей от родителя к последнему,
/// для каждого запоминаем, был ли он до нас.
fn reg_default_apply(hklm: bool, tracked: &[String], value: &str, data_dir: &Path) -> Result<(), String> {
    let last = tracked.last().ok_or("пустая цепочка ключей")?;
    let mut entries: Vec<(String, String)> = tracked.iter().map(|s| key_entry(hklm, s)).collect();
    entries.push(value_entry(hklm, last, ""));
    backup_missing(data_dir, &entries)?;
    let hk = open_key(root_of(hklm), last).ok_or_else(|| format!("нет доступа к {}\\{last}", hive_name(hklm)))?;
    let ok = write_str(hk, "", value, REG_SZ);
    unsafe {
        let _ = RegCloseKey(hk);
    }
    if ok {
        Ok(())
    } else {
        Err(format!("значение {}\\{last} не записалось", hive_name(hklm)))
    }
}

/// Вернуть прежнее. Ok(false): в бэкапе ничего про этот ключ нет, значит мы его не трогали.
fn reg_default_restore(hklm: bool, tracked: &[String], lines: &[String]) -> Result<bool, String> {
    let last = tracked.last().ok_or("пустая цепочка ключей")?;
    let Some(last_existed) = backup_key_existed(lines, hklm, last) else { return Ok(false) };
    let mut ok = true;
    if last_existed {
        if let Some(prev) = backup_value(lines, hklm, last, "") {
            match open_key(root_of(hklm), last) {
                Some(hk) => {
                    ok &= match &prev {
                        Some((v, ty)) => write_str(hk, "", v, *ty),
                        None => delete_value(hk, ""),
                    };
                    unsafe {
                        let _ = RegCloseKey(hk);
                    }
                }
                None => ok = false,
            }
        }
    }
    // созданные нами ключи убираем от последнего к родителю (RegDeleteKey не удаляет непустые)
    for sub in tracked.iter().rev() {
        if backup_key_existed(lines, hklm, sub) == Some(false) && !delete_key(root_of(hklm), sub) {
            ok = false;
        }
    }
    if ok {
        Ok(true)
    } else {
        Err(format!("откат {}\\{last} не удался", hive_name(hklm)))
    }
}

fn this_pc_tracked() -> Vec<String> {
    let parent = THIS_PC_ICON.trim_end_matches(r"\DefaultIcon").to_string();
    vec![parent, THIS_PC_ICON.to_string()]
}

fn system_drive_tracked() -> Vec<String> {
    let sd = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
    let letter = sd.trim().chars().next().filter(|c| c.is_ascii_alphabetic()).map(|c| c.to_ascii_uppercase()).unwrap_or('C');
    let parent = format!(r"{DRIVE_ICONS}\{letter}");
    vec![DRIVE_ICONS.to_string(), parent.clone(), format!(r"{parent}\DefaultIcon")]
}

// ---------------- desktop.ini особых папок ----------------

#[derive(Debug, Clone, Copy, PartialEq)]
enum IniEnc {
    Utf16Le,
    Utf8Bom,
    Ansi,
}

impl IniEnc {
    fn name(self) -> &'static str {
        match self {
            IniEnc::Utf16Le => "utf16le",
            IniEnc::Utf8Bom => "utf8bom",
            IniEnc::Ansi => "ansi",
        }
    }
}

fn ansi_to_string(b: &[u8]) -> Option<String> {
    use windows::Win32::Globalization::{MultiByteToWideChar, CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS};
    unsafe {
        let n = MultiByteToWideChar(CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), b, None);
        if n <= 0 {
            return None;
        }
        let mut buf = vec![0u16; n as usize];
        let m = MultiByteToWideChar(CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), b, Some(&mut buf));
        if m <= 0 {
            return None;
        }
        String::from_utf16(&buf[..m as usize]).ok()
    }
}

fn string_to_ansi(s: &str) -> Option<Vec<u8>> {
    use windows::core::{BOOL, PCSTR};
    use windows::Win32::Globalization::{WideCharToMultiByte, CP_ACP};
    let w: Vec<u16> = s.encode_utf16().collect();
    if w.is_empty() {
        return Some(Vec::new());
    }
    const WC_NO_BEST_FIT_CHARS: u32 = 0x400;
    unsafe {
        let mut used = BOOL(0);
        let n = WideCharToMultiByte(CP_ACP, WC_NO_BEST_FIT_CHARS, &w, None, PCSTR::null(), Some(&mut used));
        if n <= 0 {
            return None;
        }
        let mut buf = vec![0u8; n as usize];
        used = BOOL(0);
        let m = WideCharToMultiByte(CP_ACP, WC_NO_BEST_FIT_CHARS, &w, Some(&mut buf), PCSTR::null(), Some(&mut used));
        if m <= 0 || used.as_bool() {
            return None;
        }
        buf.truncate(m as usize);
        Some(buf)
    }
}

/// Байты desktop.ini -> (кодировка, текст). None: кодировку не понимаем, файл лучше не трогать.
fn decode_ini(b: &[u8]) -> Option<(IniEnc, String)> {
    if b.starts_with(&[0xFF, 0xFE]) {
        let body = &b[2..];
        if body.len() % 2 != 0 {
            return None;
        }
        let u: Vec<u16> = body.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        return String::from_utf16(&u).ok().map(|s| (IniEnc::Utf16Le, s));
    }
    if b.starts_with(&[0xFE, 0xFF]) {
        return None;
    }
    if b.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8(b[3..].to_vec()).ok().map(|s| (IniEnc::Utf8Bom, s));
    }
    if b.contains(&0) {
        return None;
    }
    if b.is_ascii() {
        return String::from_utf8(b.to_vec()).ok().map(|s| (IniEnc::Ansi, s));
    }
    let s = ansi_to_string(b)?;
    // туда-обратно должно дать те же байты, иначе перезапись испортила бы файл
    (string_to_ansi(&s)? == b).then_some((IniEnc::Ansi, s))
}

fn encode_ini(enc: IniEnc, s: &str) -> Option<Vec<u8>> {
    match enc {
        IniEnc::Utf16Le => {
            let mut out = vec![0xFF, 0xFE];
            out.extend(s.encode_utf16().flat_map(|c| c.to_le_bytes()));
            Some(out)
        }
        IniEnc::Utf8Bom => {
            let mut out = vec![0xEF, 0xBB, 0xBF];
            out.extend_from_slice(s.as_bytes());
            Some(out)
        }
        IniEnc::Ansi => {
            if s.is_ascii() {
                Some(s.as_bytes().to_vec())
            } else {
                string_to_ansi(s)
            }
        }
    }
}

const INI_SECTION: &str = "[.shellclassinfo]";

/// Исходные строки, которые мы убрали, и признак, что раздел добавили мы.
#[derive(Debug, Clone, Default, PartialEq)]
struct IniSaved {
    added_section: bool,
    /// (номер строки внутри раздела после заголовка, строка как была, с хвостовым \r если был)
    items: Vec<(usize, String)>,
}

fn is_icon_key(line: &str) -> bool {
    match line.split_once('=') {
        Some((k, _)) => matches!(k.trim().to_ascii_lowercase().as_str(), "iconresource" | "iconfile" | "iconindex"),
        None => false,
    }
}

/// (индекс заголовка, индекс конца раздела не включительно).
fn section_bounds(lines: &[String]) -> Option<(usize, usize)> {
    let h = lines.iter().position(|l| l.trim().eq_ignore_ascii_case(INI_SECTION))?;
    let mut e = h + 1;
    while e < lines.len() && !lines[e].trim().starts_with('[') {
        e += 1;
    }
    Some((h, e))
}

fn split_ini(text: &str) -> Vec<String> {
    text.split('\n').map(String::from).collect()
}

/// Поставить IconResource, убрав IconFile/IconIndex/старый IconResource. Остальные строки (в том числе
/// LocalizedResourceName) и стиль переводов строк не трогаем.
fn ini_apply(text: &str, resource: &str) -> (String, IniSaved) {
    let lines = split_ini(text);
    let mut saved = IniSaved::default();
    match section_bounds(&lines) {
        Some((h, e)) => {
            let cr = lines[h].ends_with('\r');
            let mut body: Vec<String> = Vec::new();
            for (i, l) in lines[h + 1..e].iter().enumerate() {
                if is_icon_key(l) {
                    saved.items.push((i, l.clone()));
                } else {
                    body.push(l.clone());
                }
            }
            let mut out: Vec<String> = lines[..=h].to_vec();
            out.push(format!("IconResource={resource}{}", if cr { "\r" } else { "" }));
            out.extend(body);
            out.extend(lines[e..].iter().cloned());
            (out.join("\n"), saved)
        }
        None => {
            saved.added_section = true;
            let eol = if text.is_empty() || text.contains("\r\n") { "\r\n" } else { "\n" };
            let mut s = text.to_string();
            if !s.is_empty() && !s.ends_with('\n') {
                s.push_str(eol);
            }
            s.push_str(&format!("[.ShellClassInfo]{eol}IconResource={resource}{eol}"));
            (s, saved)
        }
    }
}

/// Обратное к ini_apply: убрать наши строки и вернуть сохранённые на прежние места.
fn ini_restore(text: &str, saved: &IniSaved) -> String {
    let lines = split_ini(text);
    let Some((h, e)) = section_bounds(&lines) else {
        if saved.items.is_empty() {
            return text.to_string();
        }
        let eol = if text.contains("\r\n") || text.is_empty() { "\r\n" } else { "\n" };
        let mut s = text.to_string();
        if !s.is_empty() && !s.ends_with('\n') {
            s.push_str(eol);
        }
        s.push_str(&format!("[.ShellClassInfo]{eol}"));
        for (_, l) in &saved.items {
            s.push_str(l.trim_end_matches('\r'));
            s.push_str(eol);
        }
        return s;
    };
    let mut body: Vec<String> = lines[h + 1..e].iter().filter(|l| !is_icon_key(l)).cloned().collect();
    for (idx, l) in &saved.items {
        let at = (*idx).min(body.len());
        body.insert(at, l.clone());
    }
    if saved.added_section && body.iter().all(|l| l.trim().is_empty()) {
        let mut out: Vec<String> = lines[..h].to_vec();
        out.extend(lines[e..].iter().cloned());
        if e >= lines.len() {
            out.push(String::new());
        }
        return out.join("\n");
    }
    let mut out: Vec<String> = lines[..=h].to_vec();
    out.extend(body);
    out.extend(lines[e..].iter().cloned());
    out.join("\n")
}

fn esc(s: &str) -> String {
    s.replace('%', "%25").replace('|', "%7C").replace('\r', "%0D").replace('\n', "%0A")
}

fn unesc(s: &str) -> String {
    s.replace("%0A", "\n").replace("%0D", "\r").replace("%7C", "|").replace("%25", "%")
}

fn ini_entry(key: &str, dir: &Path, existed: bool, enc: IniEnc, saved: &IniSaved) -> (String, String) {
    let id = format!("INI|{key}");
    let mut line = format!("{id}|{}|{}|{}|{}", esc(&dir.to_string_lossy()), existed as u8, enc.name(), saved.added_section as u8);
    for (i, l) in &saved.items {
        line.push_str(&format!("|{i}:{}", esc(l)));
    }
    (id, line)
}

fn parse_ini_entry(line: &str) -> Option<(bool, IniSaved)> {
    let f: Vec<&str> = line.split('|').collect();
    if f.len() < 6 || f[0] != "INI" {
        return None;
    }
    let existed = f[3] == "1";
    let mut saved = IniSaved { added_section: f[5] == "1", items: Vec::new() };
    for it in &f[6..] {
        let (i, l) = it.split_once(':')?;
        saved.items.push((i.parse().ok()?, unesc(l)));
    }
    Some((existed, saved))
}

fn set_attrs(path: &Path, attrs: u32) {
    use windows::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_FLAGS_AND_ATTRIBUTES};
    let p = wide(&path.to_string_lossy());
    unsafe {
        let _ = SetFileAttributesW(PCWSTR(p.as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(attrs));
    }
}

const ATTR_READONLY: u32 = 0x1;
const ATTR_HIDDEN: u32 = 0x2;
const ATTR_SYSTEM: u32 = 0x4;
const ATTR_ARCHIVE: u32 = 0x20;

/// Записать desktop.ini: скрытый+системный файл так просто не перезаписать, снимаем атрибуты и возвращаем.
fn write_ini_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::os::windows::fs::MetadataExt;
    let orig = std::fs::metadata(path).ok().map(|m| m.file_attributes());
    let keep = (orig.unwrap_or(0) & (ATTR_READONLY | ATTR_HIDDEN | ATTR_SYSTEM | ATTR_ARCHIVE)) | ATTR_HIDDEN | ATTR_SYSTEM;
    if orig.is_some() {
        set_attrs(path, 0x80); // FILE_ATTRIBUTE_NORMAL
    }
    let r = std::fs::write(path, bytes);
    set_attrs(path, keep);
    r.map_err(|e| format!("{}: {e}", path.display()))
}

/// Папке нужен ReadOnly или System, иначе Проводник не читает desktop.ini.
fn ensure_folder_attr(dir: &Path) {
    use std::os::windows::fs::MetadataExt;
    if let Ok(m) = std::fs::metadata(dir) {
        let a = m.file_attributes();
        if a & (ATTR_READONLY | ATTR_SYSTEM) == 0 {
            set_attrs(dir, a | ATTR_READONLY);
        }
    }
}

/// Поставить иконку на особую папку через её desktop.ini.
fn apply_folder_icon(key: &str, dir: &Path, ico: &Path, data_dir: &Path) -> Result<(), String> {
    let ini = dir.join("desktop.ini");
    let old = if ini.exists() { Some(std::fs::read(&ini).map_err(|e| format!("{}: {e}", ini.display()))?) } else { None };
    let (enc, text) = match &old {
        Some(b) => decode_ini(b).ok_or("кодировку desktop.ini не распознал, не трогаю")?,
        None => (IniEnc::Utf16Le, String::new()),
    };
    let (new_text, saved) = ini_apply(&text, &format!("{},0", ico.to_string_lossy()));
    let bytes = encode_ini(enc, &new_text).ok_or("путь к иконке не помещается в кодировку desktop.ini")?;
    backup_missing(data_dir, &[ini_entry(key, dir, old.is_some(), enc, &saved)])?;
    if old.as_deref() != Some(&bytes[..]) {
        write_ini_file(&ini, &bytes)?;
    }
    ensure_folder_attr(dir);
    Ok(())
}

/// Вернуть desktop.ini как был. Ok(false): мы эту папку не трогали или менять нечего.
fn restore_folder_icon(key: &str, dir: &Path, lines: &[String]) -> Result<bool, String> {
    let pre = format!("INI|{key}|");
    let Some(l) = lines.iter().find(|l| l.starts_with(&pre)) else { return Ok(false) };
    let (existed, saved) = parse_ini_entry(l).ok_or("запись бэкапа desktop.ini не разобрать")?;
    let ini = dir.join("desktop.ini");
    if !ini.exists() {
        return Ok(false);
    }
    let b = std::fs::read(&ini).map_err(|e| format!("{}: {e}", ini.display()))?;
    let (enc, text) = decode_ini(&b).ok_or("кодировку desktop.ini не распознал, не трогаю")?;
    let new_text = ini_restore(&text, &saved);
    if !existed && new_text.trim().is_empty() {
        set_attrs(&ini, 0x80);
        std::fs::remove_file(&ini).map_err(|e| format!("{}: {e}", ini.display()))?;
        return Ok(true);
    }
    if new_text == text {
        return Ok(false);
    }
    let bytes = encode_ini(enc, &new_text).ok_or("desktop.ini не кодируется обратно")?;
    write_ini_file(&ini, &bytes)?;
    Ok(true)
}

/// Особые папки пользователя: ключ system в pack.json.
const USER_FOLDERS: [&str; 6] = ["desktop", "documents", "downloads", "pictures", "music", "videos"];

fn known_folder(key: &str) -> Option<PathBuf> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::*;
    let id = match key {
        "desktop" => &FOLDERID_Desktop,
        "documents" => &FOLDERID_Documents,
        "downloads" => &FOLDERID_Downloads,
        "pictures" => &FOLDERID_Pictures,
        "music" => &FOLDERID_Music,
        "videos" => &FOLDERID_Videos,
        _ => return None,
    };
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const std::ffi::c_void));
        s.filter(|s| !s.is_empty()).map(PathBuf::from)
    }
}

/// Часть применения без прав администратора: desktop.ini особых папок и «Этот компьютер» в HKCU.
/// Стандартный набор откатывает всё, что есть в бэкапе. Ключ, которого нет в наборе, не трогаем.
pub fn write_user_part(pack: &Pack, data_dir: &Path) -> Result<(), String> {
    use windows::Win32::UI::Shell::{SHChangeNotify, SHCNE_ASSOCCHANGED, SHCNE_UPDATEITEM, SHCNF_FLUSH, SHCNF_IDLIST, SHCNF_PATHW};
    let restore = pack.restore || pack.system.is_empty();
    let lines = read_backup(data_dir);
    let mut failed: Vec<String> = Vec::new();
    let mut changed: Vec<PathBuf> = Vec::new();
    let mut assoc = false;

    for key in USER_FOLDERS {
        let want = pack.system.get(key);
        if !restore && want.is_none() {
            continue;
        }
        let Some(dir) = known_folder(key) else {
            if want.is_some() {
                failed.push(format!("{key}: путь папки не получен"));
            }
            continue;
        };
        let r = match want {
            Some(ico) if !restore => apply_folder_icon(key, &dir, ico, data_dir).map(|_| true),
            _ => restore_folder_icon(key, &dir, &lines),
        };
        match r {
            Ok(true) => changed.push(dir),
            Ok(false) => {}
            Err(e) => failed.push(format!("{key}: {e}")),
        }
    }

    let tracked = this_pc_tracked();
    if restore {
        match reg_default_restore(false, &tracked, &lines) {
            Ok(true) => assoc = true,
            Ok(false) => {}
            Err(e) => failed.push(format!("this_pc: {e}")),
        }
    } else if let Some(ico) = pack.system.get("this_pc") {
        match reg_default_apply(false, &tracked, &format!("{},0", ico.to_string_lossy()), data_dir) {
            Ok(()) => assoc = true,
            Err(e) => failed.push(format!("this_pc: {e}")),
        }
    }

    unsafe {
        for dir in &changed {
            let w = wide(&dir.to_string_lossy());
            SHChangeNotify(SHCNE_UPDATEITEM, SHCNF_PATHW | SHCNF_FLUSH, Some(w.as_ptr() as *const std::ffi::c_void), None);
        }
        if assoc || !changed.is_empty() {
            SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST | SHCNF_FLUSH, None, None);
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!("не записалось: {}", failed.join("; ")))
    }
}

/// Записать системные иконки набора в реестр. Нужны права администратора (HKLM).
/// Ключи, которых в наборе нет (и стандартный набор целиком), возвращают значения Windows.
/// Иконку системного диска (drive_system) трогаем только если она есть в наборе или это откат.
pub fn write_registry(pack: &Pack, data_dir: &Path) -> Result<(), String> {
    let restore = pack.restore || pack.system.is_empty();
    let mut entries: Vec<(String, String)> = TARGETS.iter().map(|(hklm, sub, name)| value_entry(*hklm, sub, name)).collect();
    let drive = system_drive_tracked();
    let drive_ico = if restore { None } else { pack.system.get("drive_system") };
    if drive_ico.is_some() {
        entries.extend(drive.iter().map(|s| key_entry(true, s)));
        entries.push(value_entry(true, drive.last().map(String::as_str).unwrap_or(""), ""));
    }
    if let Err(e) = backup_missing(data_dir, &entries) {
        crate::log(&format!("иконки: {e}"));
    }
    let ico = |k: &str| -> Option<String> { if restore { None } else { pack.system.get(k).map(|p| format!("{},0", p.to_string_lossy())) } };
    let mut failed: Vec<String> = Vec::new();

    // Проводник: Shell Icons. Другие значения (например 29 от Winaero) не трогаем.
    match open_key(HKEY_LOCAL_MACHINE, SHELL_ICONS) {
        Some(hk) => {
            for (name, key) in [("3", "folder"), ("4", "folder_open"), ("8", "drive")] {
                let ok = match ico(key) {
                    Some(v) => write_str(hk, name, &v, REG_SZ),
                    None => delete_value(hk, name),
                };
                if !ok {
                    failed.push(format!("Shell Icons\\{name}"));
                }
            }
            unsafe {
                let _ = RegCloseKey(hk);
            }
        }
        None => failed.push("доступ к HKLM Shell Icons (нужны права администратора)".into()),
    }

    // Иконка системного диска: DriveIcons\<буква>\DefaultIcon
    if restore {
        if let Err(e) = reg_default_restore(true, &drive, &read_backup(data_dir)) {
            failed.push(format!("DriveIcons: {e}"));
        }
    } else if let Some(p) = drive_ico {
        if let Err(e) = reg_default_apply(true, &drive, &format!("{},0", p.to_string_lossy()), data_dir) {
            failed.push(format!("DriveIcons: {e}"));
        }
    }

    // Корзина: по умолчанию и empty = пустая, full = полная
    match open_key(HKEY_CURRENT_USER, TRASH_ICON) {
        Some(hk) => {
            let empty = ico("trash_empty");
            let full = ico("trash_full");
            let std_empty = r"%SystemRoot%\System32\imageres.dll,-55";
            let std_full = r"%SystemRoot%\System32\imageres.dll,-54";
            let (e_val, e_ty) = empty.as_deref().map(|v| (v, REG_SZ)).unwrap_or((std_empty, REG_EXPAND_SZ));
            let (f_val, f_ty) = full.as_deref().map(|v| (v, REG_SZ)).unwrap_or((std_full, REG_EXPAND_SZ));
            for (name, v, ty) in [("", e_val, e_ty), ("empty", e_val, e_ty), ("full", f_val, f_ty)] {
                if !write_str(hk, name, v, ty) {
                    failed.push(format!("Корзина\\{}", if name.is_empty() { "(по умолчанию)" } else { name }));
                }
            }
            unsafe {
                let _ = RegCloseKey(hk);
            }
        }
        None => failed.push("ключ Корзины в HKCU".into()),
    }

    notify_shell();
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!("не записалось: {}", failed.join(", ")))
    }
}

/// Сообщить Проводнику об изменении иконок и обновить их кэш. Проводник не перезапускаем.
fn notify_shell() {
    use std::os::windows::process::CommandExt;
    use windows::Win32::UI::Shell::{SHChangeNotify, SHCNE_ASSOCCHANGED, SHCNF_FLUSH, SHCNF_IDLIST};
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST | SHCNF_FLUSH, None, None) };
    // 0x08000000 = CREATE_NO_WINDOW
    let _ = std::process::Command::new("ie4uinit.exe").arg("-show").creation_flags(0x0800_0000).status();
}

/// Разбор командной строки `--apply-icons <id> [папка наборов] [папка данных]`. Возвращает код выхода процесса.
pub fn apply_cli(args: &[String]) -> i32 {
    let Some(id) = args.first().map(|s| s.trim().to_string()).filter(|s| !s.is_empty() && !s.starts_with("--")) else {
        crate::log("иконки: --apply-icons без id набора");
        return 2;
    };
    let dir = args.get(1).map(|s| s.trim()).filter(|s| !s.is_empty() && !s.starts_with("--")).map(PathBuf::from).unwrap_or_else(packs_dir);
    let data = args.get(2).map(|s| s.trim()).filter(|s| !s.is_empty() && !s.starts_with("--")).map(PathBuf::from).unwrap_or_else(crate::icons::store_dir);
    let packs = scan(&dir);
    let Some(pack) = packs.iter().find(|p| p.id == id) else {
        crate::log(&format!("иконки: набор {id} не найден в {}", dir.display()));
        return 3;
    };
    match write_registry(pack, &data) {
        Ok(()) => {
            crate::log(&format!("иконки: набор {id} записан в реестр"));
            0
        }
        Err(e) => {
            crate::log(&format!("иконки: {e}"));
            4
        }
    }
}

// ---------------- минимальный JSON ----------------

#[derive(Debug, Clone, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    fn parse(s: &str) -> Option<Json> {
        let mut p = Parser { c: s.chars().collect(), i: 0 };
        let v = p.value(0)?;
        p.ws();
        (p.i == p.c.len()).then_some(v)
    }
    fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(o) => o.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }
}

struct Parser {
    c: Vec<char>,
    i: usize,
}

impl Parser {
    fn ws(&mut self) {
        while self.i < self.c.len() && self.c[self.i].is_whitespace() {
            self.i += 1;
        }
    }
    fn eat(&mut self, ch: char) -> bool {
        self.ws();
        if self.c.get(self.i) == Some(&ch) {
            self.i += 1;
            true
        } else {
            false
        }
    }
    fn lit(&mut self, word: &str) -> bool {
        let w: Vec<char> = word.chars().collect();
        if self.c.get(self.i..self.i + w.len()) == Some(&w[..]) {
            self.i += w.len();
            true
        } else {
            false
        }
    }
    fn value(&mut self, depth: usize) -> Option<Json> {
        if depth > 32 {
            return None;
        }
        self.ws();
        match *self.c.get(self.i)? {
            '{' => {
                self.i += 1;
                let mut o = Vec::new();
                if self.eat('}') {
                    return Some(Json::Obj(o));
                }
                loop {
                    self.ws();
                    let k = self.string()?;
                    if !self.eat(':') {
                        return None;
                    }
                    let v = self.value(depth + 1)?;
                    o.push((k, v));
                    if self.eat(',') {
                        continue;
                    }
                    return self.eat('}').then_some(Json::Obj(o));
                }
            }
            '[' => {
                self.i += 1;
                let mut a = Vec::new();
                if self.eat(']') {
                    return Some(Json::Arr(a));
                }
                loop {
                    a.push(self.value(depth + 1)?);
                    if self.eat(',') {
                        continue;
                    }
                    return self.eat(']').then_some(Json::Arr(a));
                }
            }
            '"' => self.string().map(Json::Str),
            't' => self.lit("true").then_some(Json::Bool(true)),
            'f' => self.lit("false").then_some(Json::Bool(false)),
            'n' => self.lit("null").then_some(Json::Null),
            _ => {
                let st = self.i;
                while self.i < self.c.len() && matches!(self.c[self.i], '0'..='9' | '-' | '+' | '.' | 'e' | 'E') {
                    self.i += 1;
                }
                self.c[st..self.i].iter().collect::<String>().parse::<f64>().ok().map(Json::Num)
            }
        }
    }
    fn hex4(&mut self) -> Option<u32> {
        let h: String = self.c.get(self.i..self.i + 4)?.iter().collect();
        self.i += 4;
        u32::from_str_radix(&h, 16).ok()
    }
    fn string(&mut self) -> Option<String> {
        if self.c.get(self.i) != Some(&'"') {
            return None;
        }
        self.i += 1;
        let mut s = String::new();
        loop {
            let ch = *self.c.get(self.i)?;
            self.i += 1;
            match ch {
                '"' => return Some(s),
                '\\' => {
                    let e = *self.c.get(self.i)?;
                    self.i += 1;
                    match e {
                        'n' => s.push('\n'),
                        't' => s.push('\t'),
                        'r' => s.push('\r'),
                        'b' => s.push('\u{8}'),
                        'f' => s.push('\u{c}'),
                        'u' => {
                            let mut cp = self.hex4()?;
                            if (0xD800..0xDC00).contains(&cp) && self.c.get(self.i) == Some(&'\\') && self.c.get(self.i + 1) == Some(&'u') {
                                self.i += 2;
                                let lo = self.hex4()?;
                                cp = 0x10000 + ((cp - 0xD800) << 10) + lo.wrapping_sub(0xDC00);
                            }
                            s.push(char::from_u32(cp).unwrap_or('\u{fffd}'));
                        }
                        other => s.push(other),
                    }
                }
                c => s.push(c),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pack_json() {
        let j = Json::parse(r#"{"id":"x","name":"Светлые \u0041","restore":true,"system":{"folder":"folder.ico"},"apps":{"a.exe":"apps/a.png"}}"#).unwrap();
        assert_eq!(j.get("id").and_then(Json::as_str), Some("x"));
        assert_eq!(j.get("name").and_then(Json::as_str), Some("Светлые A"));
        assert_eq!(j.get("restore"), Some(&Json::Bool(true)));
        assert!(Json::parse("{broken").is_none());
    }

    const DOCS_INI: &str = "[.ShellClassInfo]\r\nLocalizedResourceName=@%SystemRoot%\\system32\\shell32.dll,-21770\r\nIconResource=%SystemRoot%\\system32\\imageres.dll,-112\r\nIconFile=%SystemRoot%\\system32\\shell32.dll\r\nIconIndex=-235\r\n";

    #[test]
    fn ini_apply_and_restore_exact() {
        let (new, saved) = ini_apply(DOCS_INI, r"C:\p\docs.ico,0");
        assert!(new.contains("IconResource=C:\\p\\docs.ico,0\r\n"));
        assert!(new.contains("LocalizedResourceName="));
        assert!(!new.to_lowercase().contains("iconfile") && !new.to_lowercase().contains("iconindex"));
        assert_eq!(saved.items.len(), 3);
        assert_eq!(ini_restore(&new, &saved), DOCS_INI);
        // бэкап-строка туда-обратно
        let (_, line) = ini_entry("documents", Path::new(r"C:\Users\x"), true, IniEnc::Utf16Le, &saved);
        assert_eq!(parse_ini_entry(&line), Some((true, saved)));
    }

    #[test]
    fn ini_without_section_and_lf() {
        let orig = "[ViewState]\nMode=\n";
        let (new, saved) = ini_apply(orig, "a.ico,0");
        assert!(saved.added_section && new.contains("[.ShellClassInfo]\nIconResource=a.ico,0\n"));
        assert_eq!(ini_restore(&new, &saved), orig);
        let (new, saved) = ini_apply("", "a.ico,0");
        assert_eq!(ini_restore(&new, &saved).trim(), "");
    }

    #[test]
    fn ini_encodings_roundtrip() {
        for enc in [IniEnc::Utf16Le, IniEnc::Utf8Bom, IniEnc::Ansi] {
            let b = encode_ini(enc, DOCS_INI).unwrap();
            assert_eq!(decode_ini(&b), Some((enc, DOCS_INI.to_string())));
        }
        let b16 = encode_ini(IniEnc::Utf16Le, "[.ShellClassInfo]\r\nLocalizedResourceName=Документы\r\n").unwrap();
        assert_eq!(decode_ini(&b16).unwrap().1, "[.ShellClassInfo]\r\nLocalizedResourceName=Документы\r\n");
        assert!(decode_ini(&[0xFE, 0xFF, 0, 0x5B]).is_none());
    }

    #[test]
    fn folder_icon_on_temp_dir() {
        let base = std::env::temp_dir().join(format!("aqua_ini_test_{}", std::process::id()));
        let dir = base.join("Docs");
        let data = base.join("data");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&dir).unwrap();
        let ini = dir.join("desktop.ini");
        let orig = encode_ini(IniEnc::Utf16Le, DOCS_INI).unwrap();
        std::fs::write(&ini, &orig).unwrap();
        apply_folder_icon("documents", &dir, Path::new(r"C:\p\docs.ico"), &data).unwrap();
        let (enc, text) = decode_ini(&std::fs::read(&ini).unwrap()).unwrap();
        assert_eq!(enc, IniEnc::Utf16Le);
        assert!(text.contains("IconResource=C:\\p\\docs.ico,0") && text.contains("LocalizedResourceName="));
        // второй набор не затирает исходный бэкап
        apply_folder_icon("documents", &dir, Path::new(r"C:\p\other.ico"), &data).unwrap();
        let lines = read_backup(&data);
        assert_eq!(lines.iter().filter(|l| l.starts_with("INI|documents|")).count(), 1);
        assert!(restore_folder_icon("documents", &dir, &lines).unwrap());
        assert_eq!(std::fs::read(&ini).unwrap(), orig);
        // папка без desktop.ini: создаётся и при откате удаляется
        let dir2 = base.join("Pics");
        std::fs::create_dir_all(&dir2).unwrap();
        apply_folder_icon("pictures", &dir2, Path::new(r"C:\p\pics.ico"), &data).unwrap();
        assert!(dir2.join("desktop.ini").exists());
        assert!(restore_folder_icon("pictures", &dir2, &read_backup(&data)).unwrap());
        assert!(!dir2.join("desktop.ini").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cli_rejects_missing_id() {
        assert_eq!(apply_cli(&[]), 2);
        assert_eq!(apply_cli(&["--x".into()]), 2);
    }
}
