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
//! Необязательные ключи home и user: значок «Главная» (CLSID) и папки пользователя. Значки особых папок ставятся и в
//! desktop.ini, и в CLSID панели навигации (HKCU Software\Classes\CLSID и Explorer\CLSID); все прежние значения в бэкапе.
//! serde_json в зависимостях нет, поэтому ниже маленький разбор JSON.

#[path = "icon_journal.rs"]
mod journal;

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
    look: Option<crate::icons::IconLook>,
}

static STATE: Mutex<State> = Mutex::new(State { theme: String::new(), current: None, list: None, gen: 1, look: None });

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
    let look = crate::icons::IconLook::load();
    let mut s = state();
    let mut changed = false;
    if s.theme != id {
        s.theme = id;
        s.current = None;
        changed = true;
    }
    if s.look != Some(look) {
        s.look = Some(look);
        changed = true;
    }
    if changed { s.gen += 1; }
}
pub fn icon_look() -> crate::icons::IconLook {
    let look = state().look;
    look.unwrap_or_else(crate::icons::IconLook::load)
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
pub fn apply_system_elevated(id: &str, look: crate::icons::IconLook, square: bool) -> Result<u32, String> {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
    use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let params = format!(
        "--apply-icons \"{}\" \"{}\" \"{}\" {} {} {}",
        id.replace('"', ""),
        packs_dir().to_string_lossy().trim_end_matches(['\\', '/']),
        crate::icons::store_dir().to_string_lossy().trim_end_matches(['\\', '/']),
        look.mode.key(), crate::icons::rgb_hex(look.accent), if square { "1" } else { "0" }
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
static ICON_OPERATION: Mutex<()> = Mutex::new(());

fn failure_message(e: &str) {
    crate::log(&format!("иконки: {e}"));
    use windows::core::HSTRING;
    use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONWARNING, MB_OK};
    let msg = HSTRING::from(format!("Не удалось полностью изменить иконки.\n\n{e}\n\nИсходные данные сохранены. Повторите после устранения причины."));
    unsafe { let _ = MessageBoxW(None, &msg, windows::core::w!("AquaShell — Иконки"), MB_OK | MB_ICONWARNING); }
}
fn square_enabled() -> bool {
    crate::setting("dock_square_icons").is_some_and(|s| s.trim() == "1")
}
fn system_scope() -> bool {
    crate::setting("icon_appearance_scope").as_deref() == Some("system")
}
#[derive(Clone,Copy,Debug,Eq,PartialEq)]
enum AppearanceAction { None, Restore, Apply }
fn appearance_action(system:bool,explicit_scope_or_apply:bool)->AppearanceAction {
    if system { AppearanceAction::Apply }
    else if explicit_scope_or_apply { AppearanceAction::Restore }
    else { AppearanceAction::None }
}
static ICON_REQUEST_SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// App appearance is independent from Explorer folder/drive/recycle packs.
/// Dock-only color/shape changes never queue shell work. Explicitly choosing
/// dock-only restores only previously managed app shortcuts.
pub fn sync_appearance_async(force_scope: bool) {
    use std::sync::atomic::Ordering;
    if appearance_action(system_scope(), force_scope)==AppearanceAction::None { return; }
    let serial = ICON_REQUEST_SERIAL.fetch_add(1, Ordering::AcqRel) + 1;
    std::thread::spawn(move || {
        let _op = ICON_OPERATION.lock().unwrap_or_else(|e| e.into_inner());
        if ICON_REQUEST_SERIAL.load(Ordering::Acquire) != serial { return; }
        let action=appearance_action(system_scope(),force_scope);
        if action==AppearanceAction::None{return;}
        let data=crate::icons::store_dir();
        let packs=scan(&packs_dir());
        let result=if action==AppearanceAction::Restore {
            journal::sync_shortcuts(false,None,crate::icons::IconLook::NORMAL,false,&data,&packs)
        }else{
            let id=current_id();let look=crate::icons::IconLook::load();let square=square_enabled();
            let Some(pack)=packs.iter().find(|p|p.id==id)else{failure_message("Набор иконок не найден.");return;};
            journal::sync_shortcuts(look.active(square)||!pack.apps.is_empty(),Some(pack),look,square,&data,&packs)
        };
        if let Err(e)=result {failure_message(&e)} else {refresh_icon_cache();}
    });
}
/// An explicit icon pack selection applies its original, uncolored system-role
/// artwork separately. Palette changes and scope switches never call this.
pub fn apply_system_async(id: String) {
    std::thread::spawn(move || {
        let _op=ICON_OPERATION.lock().unwrap_or_else(|e|e.into_inner());
        if current_id()!=id{return;}
        let data=crate::icons::store_dir();let packs=scan(&packs_dir());
        let Some(pack)=packs.iter().find(|p|p.id==id)else{failure_message("Набор иконок не найден.");return;};
        let mut errors=Vec::new();
        if let Err(e)=journal::apply_user(pack,&data,&packs){errors.push(e);}
        if !pack.restore||journal::machine_needed(&data){
            match apply_system_elevated(&id,crate::icons::IconLook::NORMAL,false){Ok(0)=>{},Ok(c)=>errors.push(format!("Системная часть вернула код {c}; журнал сохранён.")),Err(e)=>errors.push(e)}
        }
        if !errors.is_empty(){failure_message(&errors.join("; "));}
        refresh_icon_cache();
        drop(_op);
        sync_appearance_async(false);
    });
}
fn restore_scopes() -> i32 {
    let data = crate::icons::store_dir();
    let packs = scan(&packs_dir());
    let mut code = 0;
    for result in [journal::restore_user(&data, &packs), journal::sync_shortcuts(false, None, crate::icons::IconLook::NORMAL, false, &data, &packs)] {
        if let Err(e)=result { crate::log(&format!("иконки: восстановление: {e}")); code=4; }
    }
    if journal::machine_needed(&data) {
        // Uninstall/rollback must never use the currently selected tint.
        match apply_system_elevated(STANDARD, crate::icons::IconLook::NORMAL, false) {
            Ok(0) => {}
            Ok(4) => code=4,
            Ok(c) => { crate::log(&format!("иконки: системный откат, код {c}")); code=5; }
            Err(e) => { crate::log(&format!("иконки: системный откат: {e}")); code=5; }
        }
    }
    refresh_icon_cache();
    if code == 0 { crate::log("иконки: восстановлены; при необходимости войдите в Windows заново"); }
    code
}
/// Headless restoration for same-user uninstall, prior to main singleton or UI.
pub fn restore_cli() -> i32 {
    let _op = ICON_OPERATION.lock().unwrap_or_else(|e| e.into_inner());
    restore_scopes()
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

fn delete_key(root: HKEY, sub: &str) -> bool {
    let p = wide(sub);
    let rc = unsafe { RegDeleteKeyW(root, PCWSTR(p.as_ptr())) };
    rc.is_ok() || rc == windows::Win32::Foundation::ERROR_FILE_NOT_FOUND
}

/// Значение строкой (без раскрытия %переменных%) и его тип (REG_SZ или REG_EXPAND_SZ).
fn delete_value(hk: HKEY, name: &str) -> bool {
    let n = wide(name);
    let rc = unsafe { RegDeleteValueW(hk, PCWSTR(n.as_ptr())) };
    // значения и так нет: тоже хорошо
    rc.is_ok() || rc == windows::Win32::Foundation::ERROR_FILE_NOT_FOUND
}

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

#[cfg(test)]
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
#[cfg(test)]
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

fn backup_key_existed(lines: &[String], hklm: bool, sub: &str) -> Option<bool> {
    let pre = format!("KEY|{}|{}|", hive_name(hklm), sub);
    let mut found = lines.iter().filter(|l| l.starts_with(&pre));
    let val = &found.next()?[pre.len()..];
    if found.next().is_some() { return None; }
    match val.trim() { "0" => Some(false), "1" => Some(true), _ => None }
}

fn system_letter() -> char {
    let sd = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
    sd.trim().chars().next().filter(|c| c.is_ascii_alphabetic()).map(|c| c.to_ascii_uppercase()).unwrap_or('C')
}

fn drive_tracked(letter: char) -> Vec<String> {
    let parent = format!(r"{DRIVE_ICONS}\{letter}");
    vec![DRIVE_ICONS.to_string(), parent.clone(), format!(r"{parent}\DefaultIcon")]
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetThreadErrorMode(new_mode: u32, old_mode: *mut u32) -> i32;
}

/// Виртуальный диск Google Диска: метка «Google Drive» или файловая система GoogleDriveFS. Его значок не трогаем.
fn is_google_drive(letter: char) -> bool {
    use windows::Win32::Storage::FileSystem::GetVolumeInformationW;
    let root = wide(&format!("{letter}:\\"));
    let mut label = [0u16; 261];
    let mut fs = [0u16; 261];
    // пустой картридер или дисковод: без системного окна «Вставьте диск» (только этот поток, режим возвращаем)
    let ok = unsafe {
        let mut old = 0u32;
        SetThreadErrorMode(0x0001 | 0x8000, &mut old);
        let ok = GetVolumeInformationW(PCWSTR(root.as_ptr()), Some(&mut label), None, None, None, Some(&mut fs)).is_ok();
        SetThreadErrorMode(old, std::ptr::null_mut());
        ok
    };
    if !ok {
        return false;
    }
    let to_s = |b: &[u16]| String::from_utf16_lossy(&b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())]).to_lowercase();
    let (l, f) = (to_s(&label), to_s(&fs));
    l.starts_with("google drive") || l.starts_with("google диск") || f.contains("googledrive")
}

/// Какие буквы сейчас заняты (бит 0 = A).
fn mounted_mask() -> u32 {
    unsafe { windows::Win32::Storage::FileSystem::GetLogicalDrives() }
}

fn letter_mounted(letter: char) -> bool {
    mounted_mask() & (1u32 << (letter as u32 - 'A' as u32)) != 0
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

#[cfg(test)]
fn esc(s: &str) -> String {
    s.replace('%', "%25").replace('|', "%7C").replace('\r', "%0D").replace('\n', "%0A")
}

fn unesc(s: &str) -> String {
    s.replace("%0A", "\n").replace("%0D", "\r").replace("%7C", "|").replace("%25", "%")
}

#[cfg(test)]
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

#[cfg(test)]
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
#[cfg(test)]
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
#[cfg(test)]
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
#[cfg(test)]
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
#[cfg(test)]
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

/// Значки в панели навигации Проводника, диалогах и «Быстром доступе» берутся не из desktop.ini, а из CLSID
/// специальных папок: ключ system в pack.json -> CLSID. «home» (Главная) в стандартных наборах необязателен.
const NAV_CLSIDS: [(&str, &str); 7] = [
    ("desktop", "{B4BFCC3A-DB2C-424C-B029-7FE99A87C641}"),
    ("documents", "{D3162B92-9365-467A-956B-92703ACA08AF}"),
    ("downloads", "{374DE290-123F-4565-9164-39C4925E467B}"),
    ("pictures", "{24AD3AD4-A569-4530-98E1-AB02F9417AA8}"),
    ("music", "{3DFDF296-DBEC-4FB4-81D1-6A3438BCF4DE}"),
    ("videos", "{F86FA3AB-70D2-4FC7-9C99-FCBF05467F3A}"),
    ("home", "{F874310E-B6B7-47DC-BC84-B9E6B38F5903}"),
];

/// Ветки HKCU, где лежит DefaultIcon этого CLSID: общая для классов и личная для Проводника (как у корзины).
/// Обе без прав администратора. Цепочка: родитель CLSID, затем его DefaultIcon (для отката созданных ключей).
fn nav_tracked(classes: bool, clsid: &str) -> Vec<String> {
    let base = if classes { r"Software\Classes\CLSID" } else { r"Software\Microsoft\Windows\CurrentVersion\Explorer\CLSID" };
    vec![format!(r"{base}\{clsid}"), format!(r"{base}\{clsid}\DefaultIcon")]
}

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
        "user" => &FOLDERID_Profile,
        _ => return None,
    };
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const std::ffi::c_void));
        s.filter(|s| !s.is_empty()).map(PathBuf::from)
    }
}

// ---------------- значки новых дисков (без прав администратора) ----------------

/// Ключ существует и в нём нет ни значений, ни подключей.
fn key_empty(root: HKEY, sub: &str) -> bool {
    let Some(hk) = open_key_ro(root, sub) else { return false };
    let (mut keys, mut values) = (0u32, 0u32);
    let rc = unsafe { RegQueryInfoKeyW(hk, None, None, None, Some(&mut keys), None, None, Some(&mut values), None, None, None, None) };
    unsafe {
        let _ = RegCloseKey(hk);
    }
    rc.is_ok() && keys == 0 && values == 0
}

fn user_drive_key(letter: char) -> String {
    format!(r"Software\Classes\Applications\Explorer.exe\Drives\{letter}\DefaultIcon")
}

pub fn start_drive_watch() {
    // The generic Shell Icons drive entry applies to new drives. Avoid silent
    // unjournalled per-letter writes from a background loop.
    std::thread::spawn(|| {
        let mut last = mounted_mask();
        loop {
            std::thread::sleep(std::time::Duration::from_secs(3));
            let now = mounted_mask();
            if now != last {
                use windows::Win32::UI::Shell::{SHChangeNotify, SHCNE_ASSOCCHANGED, SHCNF_IDLIST};
                unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None); }
                last = now;
            }
        }
    });
}

pub fn refresh_icon_cache() {
    use std::os::windows::process::CommandExt;
    use windows::Win32::UI::Shell::{SHChangeNotify, SHCNE_ASSOCCHANGED, SHCNF_FLUSH, SHCNF_IDLIST};
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST | SHCNF_FLUSH, None, None) };
    // 0x08000000 = CREATE_NO_WINDOW
    if let Some(root) = std::env::var_os("SystemRoot") {
        let tool = PathBuf::from(root).join("System32").join("ie4uinit.exe");
        let _ = std::process::Command::new(&tool).arg("-ClearIconCache").creation_flags(0x0800_0000).status();
        let _ = std::process::Command::new(&tool).arg("-show").creation_flags(0x0800_0000).status();
    }
    // Do not change the Shell Icon Size merely to force cache invalidation.
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST | SHCNF_FLUSH, None, None) };
    crate::log("иконки: кэш значков Проводника сброшен");
}

pub fn apply_cli(args: &[String]) -> i32 {
    let Some(id) = args.first().map(|s| s.trim().to_string()).filter(|s| !s.is_empty() && !s.starts_with("--")) else {
        crate::log("иконки: --apply-icons без id набора");
        return 2;
    };
    let dir = packs_dir();
    let data = crate::icons::store_dir();
    // Reject a runas prompt answered by a different Windows account (or arbitrary
    // caller-selected journal paths). Only this user's own settings and icon packs are used.
    if args.get(1).map(PathBuf::from).as_ref() != Some(&dir)
        || args.get(2).map(PathBuf::from).as_ref() != Some(&data)
        || !matches!(args.len(), 3 | 6) {
        crate::log("иконки: неверный пользователь или путь журнала помощника");
        return 5;
    }
    if args.len()==6 {
        let Some(_mode)=crate::icons::IconMode::parse(&args[3]) else {return 2};
        let Some(_accent)=crate::icons::parse_rgb(&args[4]) else {return 2};
        if !matches!(args[5].as_str(),"0"|"1"){return 2;}
    }
    let packs = scan(&dir);
    let Some(pack) = packs.iter().find(|p| p.id == id) else { return 3 };
    match if pack.restore { journal::restore_machine(&data, &packs) }
          else { journal::apply_machine(pack, &data, &packs) } {
        Ok(()) => 0,
        Err(e) => { crate::log(&format!("иконки: {e}")); 4 }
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
    fn dock_only_color_changes_never_invoke_system_writers() {
        // Scope gating occurs before any write, journal open, cache materialization
        // or runas helper. Re-evaluated again after acquiring the worker lock.
        assert_eq!(appearance_action(false,false),AppearanceAction::None);
        assert_eq!(appearance_action(false,true),AppearanceAction::Restore);
        assert_eq!(appearance_action(true,false),AppearanceAction::Apply);
        assert_eq!(appearance_action(true,true),AppearanceAction::Apply);
    }

    #[test]
    fn cli_rejects_missing_id() {
        assert_eq!(apply_cli(&[]), 2);
        assert_eq!(apply_cli(&["--x".into()]), 2);
    }
}
