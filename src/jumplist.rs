//! Списки переходов (jump lists) для меню значка в доке: закреплённые и недавние файлы программы
//! и её задачи, как в меню значка macOS и на панели задач Windows.
//!
//! Источник: файлы оболочки в %APPDATA%\Microsoft\Windows\Recent.
//! - AutomaticDestinations\<AppID>.automaticDestinations-ms: составной файл OLE. Поток DestList
//!   даёт порядок, закрепление, время и частоту; остальные потоки (имя: номер записи в hex) это
//!   сериализованные ярлыки, они грузятся через IPersistStream::Load в CLSID_ShellLink.
//! - CustomDestinations\<AppID>.customDestinations-ms: задачи и свои категории программы
//!   (последовательность сериализованных ярлыков с заголовками категорий).
//!
//! AppID: CRC-64 (полином 0x92C64265D32139A4 в отражённой записи, начальное значение все единицы,
//! без финального XOR) от строки в верхнем регистре в UTF-16LE. Строка это AppUserModelID окна,
//! а без явного AUMID путь exe, в котором начало заменено на GUID известной папки
//! (System, SystemX86, Windows, ProgramFilesX64, ProgramFilesX86). Имя файла: AppID в hex без ведущих нулей.
//! Проверено на файлах этого ПК: Проводник f01b4d95cf55d32a, Блокнот (64) 9b9cdc69c1c24e2b и т.д.
//!
//! Файлы только читаются: копия в памяти (std::fs::read), разбор через ILockBytes на HGLOBAL.
//! Разобранное кэшируется по времени изменения и размеру файлов.

// публичный интерфейс шире, чем нужен доку (for_app, prefetch, поля для сортировки и отладки)
#![allow(dead_code)]

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use windows::core::{w, Interface, GUID, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetFileAttributesW, FILE_ATTRIBUTE_DIRECTORY, INVALID_FILE_ATTRIBUTES};
use windows::Win32::System::Com::StructuredStorage::*;
use windows::Win32::System::Com::*;
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::{CharUpperBuffW, PostMessageW, SW_SHOWNORMAL};

use crate::menu::{Extra, MenuItem};

/// Диапазон id пунктов меню дока под список переходов.
pub const MI_FIRST: u32 = 2000;
pub const MI_LAST: u32 = 2099;

/// Сколько пунктов показывать в меню значка.
const SHOW_PINNED: usize = 6;
const SHOW_RECENT: usize = 8;
const SHOW_TASKS: usize = 6;
const SHOW_CUSTOM: usize = 5;
const SHOW_TOTAL: usize = 20;
/// Сколько хранить в разобранном списке (на раздел).
const KEEP: usize = 12;
/// Длина заголовка пункта в символах до укорачивания.
const TITLE_MAX: usize = 34;
const HINT_MAX: usize = 16;

/// PKEY_Title
const PKEY_TITLE: PROPERTYKEY = PROPERTYKEY { fmtid: GUID::from_u128(0xF29F85E0_4FF9_1068_AB91_08002B27B3D9), pid: 2 };
/// PKEY_AppUserModel_ID
const PKEY_AUMID: PROPERTYKEY = PROPERTYKEY { fmtid: GUID::from_u128(0x9F4C2855_9F79_4B39_A8D0_E1D42DE1D5F3), pid: 5 };
/// PKEY_AppUserModel_IsDestListSeparator
const PKEY_SEPARATOR: PROPERTYKEY = PROPERTYKEY { fmtid: GUID::from_u128(0x9F4C2855_9F79_4B39_A8D0_E1D42DE1D5F3), pid: 6 };
/// PKEY_Link_TargetParsingPath
const PKEY_LINK_TARGET: PROPERTYKEY = PROPERTYKEY { fmtid: GUID::from_u128(0xB9B4B3FC_2B51_4A42_B5D8_324146AFCF25), pid: 2 };

/// Известные папки, которые оболочка подставляет в путь exe перед хэшированием.
const KNOWN_FOLDERS: [GUID; 5] = [
    FOLDERID_System,
    FOLDERID_SystemX86,
    FOLDERID_Windows,
    FOLDERID_ProgramFilesX64,
    FOLDERID_ProgramFilesX86,
];

const CUSTOM_FOOTER: u32 = 0xBABF_FBAB;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Pinned,
    Recent,
    Task,
    /// своя категория программы (имя в JumpList::custom)
    Custom,
}

#[derive(Clone, Debug)]
pub struct JumpItem {
    /// что показывать в меню
    pub title: String,
    /// файл, папка, exe задачи или имя объекта оболочки ("::{GUID}"); пусто, если только ярлык
    pub path: String,
    /// аргументы (задачи)
    pub args: String,
    pub workdir: String,
    pub is_folder: bool,
    pub section: Section,
    /// чем открывать недавние и закреплённые: путь exe или AUMID упакованной программы; пусто: как по умолчанию
    pub app: String,
    /// сериализованный ярлык (IPersistStream), если был: им открываются задачи и объекты без пути
    pub link: Vec<u8>,
    /// время последнего открытия (FILETIME), 0 если неизвестно
    pub last_used: u64,
    /// сколько раз открывали (по DestList)
    pub uses: u32,
}

#[derive(Clone, Debug, Default)]
pub struct JumpList {
    /// AppID, по которому найдены файлы
    pub app_id: String,
    pub pinned: Vec<JumpItem>,
    pub recent: Vec<JumpItem>,
    /// показывать недавние как «Часто используемые» (Проводник и программы с категорией KDC_FREQUENT)
    pub frequent: bool,
    pub tasks: Vec<JumpItem>,
    /// свои категории программы: (заголовок, пункты)
    pub custom: Vec<(String, Vec<JumpItem>)>,
}

impl JumpList {
    pub fn is_empty(&self) -> bool {
        self.pinned.is_empty() && self.recent.is_empty() && self.tasks.is_empty() && self.custom.iter().all(|c| c.1.is_empty())
    }
}

// ---------------- AppID ----------------

/// CRC-64 оболочки для AppID: строка в верхнем регистре (как CharUpper), UTF-16LE.
pub fn app_id_hash(s: &str) -> u64 {
    let mut u: Vec<u16> = s.encode_utf16().collect();
    if !u.is_empty() {
        unsafe {
            CharUpperBuffW(&mut u);
        }
    }
    let table = crc_table();
    let mut c = u64::MAX;
    for ch in u {
        for b in ch.to_le_bytes() {
            c = table[((c ^ b as u64) & 0xFF) as usize] ^ (c >> 8);
        }
    }
    c
}

fn crc_table() -> &'static [u64; 256] {
    static T: OnceLock<[u64; 256]> = OnceLock::new();
    T.get_or_init(|| {
        let mut t = [0u64; 256];
        for (i, v) in t.iter_mut().enumerate() {
            let mut c = i as u64;
            for _ in 0..8 {
                c = if c & 1 != 0 { (c >> 1) ^ 0x92C6_4265_D321_39A4 } else { c >> 1 };
            }
            *v = c;
        }
        t
    })
}

/// Имя файла списка (без расширения) для AUMID или уже нормализованного пути.
pub fn app_id(aumid_or_norm_path: &str) -> String {
    format!("{:x}", app_id_hash(aumid_or_norm_path))
}

fn known_folder_paths() -> &'static Vec<(String, String)> {
    static K: OnceLock<Vec<(String, String)>> = OnceLock::new();
    K.get_or_init(|| {
        let mut v = Vec::new();
        for id in KNOWN_FOLDERS.iter() {
            unsafe {
                if let Ok(p) = SHGetKnownFolderPath(id, KF_FLAG_DONT_VERIFY, None) {
                    if let Ok(s) = p.to_string() {
                        if !s.is_empty() {
                            v.push((s.trim_end_matches('\\').to_lowercase(), format!("{{{:?}}}", id).to_uppercase()));
                        }
                    }
                    CoTaskMemFree(Some(p.0 as *const c_void));
                }
            }
        }
        v
    })
}

/// Путь exe в виде, который оболочка хэширует: самая длинная подходящая известная папка заменена на {GUID}.
pub fn normalize_exe(path: &str) -> String {
    let low = path.to_lowercase();
    let mut best: Option<(usize, &str)> = None;
    for (dir, guid) in known_folder_paths() {
        if low.len() > dir.len() && low.starts_with(dir.as_str()) && low.as_bytes()[dir.len()] == b'\\' && best.map(|b| dir.len() > b.0).unwrap_or(true) {
            best = Some((dir.len(), guid.as_str()));
        }
    }
    match best {
        // срез по байтам безопасен: префикс совпал в нижнем регистре, а у путей известных папок ASCII
        Some((n, guid)) if path.is_char_boundary(n) && path.len() == low.len() => format!("{guid}{}", &path[n..]),
        Some((n, guid)) => format!("{guid}{}", &low[n..]),
        None => path.to_string(),
    }
}

/// Папка Recent текущего пользователя.
fn recent_dir() -> Option<String> {
    std::env::var("APPDATA").ok().map(|a| format!("{a}\\Microsoft\\Windows\\Recent"))
}

fn auto_file(id: &str) -> Option<String> {
    recent_dir().map(|d| format!("{d}\\AutomaticDestinations\\{id}.automaticDestinations-ms"))
}

fn custom_file(id: &str) -> Option<String> {
    recent_dir().map(|d| format!("{d}\\CustomDestinations\\{id}.customDestinations-ms"))
}

/// Кандидаты на AppID по порядку: AUMID окна, AUMID из ярлыка, путь exe, AUMID из меню «Пуск».
/// Второе значение: чем открывать файлы (exe или AUMID упакованной программы).
fn candidates(exe_path: &str, aumid: Option<&str>) -> (Vec<String>, String) {
    let mut ids: Vec<String> = Vec::new();
    let mut opener = String::new();
    let push = |s: &str, ids: &mut Vec<String>| {
        let s = s.trim();
        if !s.is_empty() {
            let id = app_id(s);
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    };
    let mut exe = exe_path.trim().to_string();
    let mut aumid = aumid.map(|a| a.trim().to_string()).filter(|a| !a.is_empty());
    const APPS: &str = "shell:appsfolder\\";
    // срез по длине ASCII-префикса, а не по нижнему регистру: to_lowercase может менять длину в байтах
    if exe.get(..APPS.len()).is_some_and(|p| p.eq_ignore_ascii_case(APPS)) {
        let a = exe[APPS.len()..].to_string();
        aumid.get_or_insert(a);
        exe.clear();
    } else if exe.to_lowercase().ends_with(".lnk") {
        if let Some((target, a)) = read_lnk_file(&exe) {
            if let Some(a) = a {
                aumid.get_or_insert(a);
            }
            exe = target;
        }
    }
    let exe_name = exe.rsplit('\\').next().unwrap_or("").to_lowercase();
    if exe_name == "explorer.exe" && aumid.is_none() {
        aumid = Some("Microsoft.Windows.Explorer".into());
    }
    if let Some(a) = &aumid {
        push(a, &mut ids);
        if a.contains('!') {
            opener = a.clone();
        }
    }
    if !exe.is_empty() {
        push(&normalize_exe(&exe), &mut ids);
        if opener.is_empty() && exe_name.ends_with(".exe") && exe_name != "explorer.exe" && exe_name != "applicationframehost.exe" {
            opener = exe.clone();
        }
        if let Some(a) = start_menu_aumid(&exe) {
            push(&a, &mut ids);
        }
    }
    (ids, opener)
}

// ---------------- меню «Пуск»: exe -> AUMID (в фоне, один раз) ----------------

static START_MAP: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);
static START_BUSY: AtomicBool = AtomicBool::new(false);

/// AUMID программы по пути exe из shell:AppsFolder (то же, что Get-StartApps). Карта строится
/// в фоне при первом обращении; пока не готова, None (в следующий раз найдётся).
fn start_menu_aumid(exe: &str) -> Option<String> {
    let low = exe.to_lowercase();
    if let Ok(g) = START_MAP.lock() {
        if let Some(m) = g.as_ref() {
            return m.get(&low).cloned();
        }
    }
    if !START_BUSY.swap(true, Ordering::AcqRel) {
        let _ = std::thread::Builder::new().name("jumplist-start".into()).spawn(|| {
            let m = build_start_map();
            if let Ok(mut g) = START_MAP.lock() {
                *g = Some(m);
            }
        });
    }
    None
}

fn build_start_map() -> HashMap<String, String> {
    let mut m = HashMap::new();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        let r = (|| -> windows::core::Result<()> {
            let apps: IShellItem = SHGetKnownFolderItem(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None)?;
            let en: IEnumShellItems = apps.BindToHandler(None, &BHID_EnumItems)?;
            loop {
                let mut one: [Option<IShellItem>; 1] = [None];
                let mut got = 0u32;
                if en.Next(&mut one, Some(&mut got)).is_err() || got == 0 {
                    break;
                }
                let Some(it) = one[0].take() else { break };
                let Ok(it2) = it.cast::<IShellItem2>() else { continue };
                let (Some(a), Some(t)) = (take_pwstr(it2.GetString(&PKEY_AUMID)), take_pwstr(it2.GetString(&PKEY_LINK_TARGET))) else { continue };
                if !t.is_empty() && !a.is_empty() {
                    m.entry(t.to_lowercase()).or_insert(a);
                }
            }
            Ok(())
        })();
        if let Err(e) = r {
            crate::log(&format!("jumplist: shell:AppsFolder не прочитан: {e}"));
        }
        CoUninitialize();
    }
    m
}

fn take_pwstr(r: windows::core::Result<PWSTR>) -> Option<String> {
    let p = r.ok()?;
    if p.is_null() {
        return None;
    }
    let s = unsafe { p.to_string().ok() };
    unsafe { CoTaskMemFree(Some(p.0 as *const c_void)) };
    s
}

/// Цель ярлыка .lnk и его AUMID (если задан).
fn read_lnk_file(path: &str) -> Option<(String, Option<String>)> {
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let pf: IPersistFile = link.cast().ok()?;
        pf.Load(&HSTRING::from(path), STGM_READ).ok()?;
        let target = link_path(&link);
        let aumid = link.cast::<IPropertyStore>().ok().and_then(|ps| prop_string(&ps, &PKEY_AUMID));
        Some((target, aumid))
    }
}

// ---------------- DestList ----------------

/// Запись потока DestList.
#[derive(Clone, Debug)]
pub struct DestEntry {
    /// номер записи: имя потока с ярлыком (hex)
    pub id: u64,
    pub path: String,
    /// -1: не закреплён, иначе место среди закреплённых
    pub pin: i32,
    /// «вес» частоты (растёт при открытии, со временем убывает)
    pub score: f32,
    pub uses: u32,
    /// FILETIME последнего открытия
    pub time: u64,
}

fn rd_u16(b: &[u8], o: usize) -> Option<u16> {
    b.get(o..o + 2).map(|s| u16::from_le_bytes([s[0], s[1]]))
}
fn rd_u32(b: &[u8], o: usize) -> Option<u32> {
    b.get(o..o + 4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}
fn rd_u64(b: &[u8], o: usize) -> Option<u64> {
    b.get(o..o + 8).map(|s| u64::from_le_bytes(s.try_into().unwrap_or([0; 8])))
}

/// Разбор потока DestList. Версия 1 (Windows 7/8) и 3+ (Windows 10/11).
pub fn parse_destlist(b: &[u8]) -> Option<Vec<DestEntry>> {
    let version = rd_u32(b, 0)?;
    let count = rd_u32(b, 4)? as usize;
    if count > 10_000 {
        return None;
    }
    let (path_off, tail) = if version >= 2 { (0x80usize, 4usize) } else { (0x70usize, 0usize) };
    let mut out = Vec::with_capacity(count);
    let mut o = 32usize;
    for _ in 0..count {
        let id = rd_u64(b, o + 0x58)?;
        let score = f32::from_bits(rd_u32(b, o + 0x60)?);
        let time = rd_u64(b, o + 0x64)?;
        let pin = rd_u32(b, o + 0x6C)? as i32;
        let uses = if version >= 2 { rd_u32(b, o + 0x74)? } else { score.max(0.0) as u32 };
        let n = rd_u16(b, o + path_off)? as usize;
        let ps = o + path_off + 2;
        let raw = b.get(ps..ps + n * 2)?;
        let path = String::from_utf16_lossy(&raw.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>());
        out.push(DestEntry { id, path, pin, score, uses, time });
        o = ps + n * 2 + tail;
    }
    Some(out)
}

/// Потоки составного файла: DestList и ярлыки по номеру записи. Копия в памяти, файл не держим.
fn read_compound(bytes: &[u8]) -> windows::core::Result<(Vec<DestEntry>, HashMap<u64, Vec<u8>>)> {
    unsafe {
        let lb: ILockBytes = CreateILockBytesOnHGlobal(None, true)?;
        lb.WriteAt(0, bytes.as_ptr() as *const c_void, bytes.len() as u32, None)?;
        let stg: IStorage = StgOpenStorageOnILockBytes(&lb, None, STGM_READ | STGM_SHARE_EXCLUSIVE, None, None)?;
        // пустой список: потока DestList нет или он нулевой длины
        let dl = read_stream(&stg, "DestList").unwrap_or_default();
        if dl.len() < 32 {
            return Ok((Vec::new(), HashMap::new()));
        }
        let entries = parse_destlist(&dl).ok_or_else(|| windows::core::Error::from(E_FAIL))?;
        let mut links = HashMap::new();
        for e in &entries {
            if let Ok(b) = read_stream(&stg, &format!("{:x}", e.id)) {
                links.insert(e.id, b);
            }
        }
        Ok((entries, links))
    }
}

unsafe fn read_stream(stg: &IStorage, name: &str) -> windows::core::Result<Vec<u8>> {
    unsafe {
        let st: IStream = stg.OpenStream(&HSTRING::from(name), None, STGM_READ | STGM_SHARE_EXCLUSIVE, 0)?;
        let mut stat = STATSTG::default();
        st.Stat(&mut stat, STATFLAG_NONAME)?;
        let size = stat.cbSize.min(16 << 20) as usize;
        let mut buf = vec![0u8; size];
        let mut got = 0u32;
        st.Read(buf.as_mut_ptr() as *mut c_void, size as u32, Some(&mut got)).ok()?;
        buf.truncate(got as usize);
        Ok(buf)
    }
}

// ---------------- ярлыки ----------------

/// Загруженный ярлык: путь, аргументы, папка, заголовок, имя по IDList.
#[derive(Default, Debug)]
struct LinkInfo {
    path: String,
    args: String,
    workdir: String,
    title: String,
    pidl_name: String,
    separator: bool,
}

unsafe fn link_path(link: &IShellLinkW) -> String {
    let mut buf = vec![0u16; 1024];
    unsafe {
        if link.GetPath(&mut buf, std::ptr::null_mut(), 0).is_ok() {
            return from_wide(&buf);
        }
    }
    String::new()
}

fn from_wide(b: &[u16]) -> String {
    let n = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf16_lossy(&b[..n])
}

unsafe fn prop_string(ps: &IPropertyStore, key: &PROPERTYKEY) -> Option<String> {
    unsafe {
        // PROPVARIANT в windows 0.101 без Drop: строку внутри освобождает только PropVariantClear
        let mut pv = ps.GetValue(key).ok()?;
        let r = PropVariantToStringAlloc(&pv);
        let _ = PropVariantClear(&mut pv);
        let p = r.ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const c_void));
        s.filter(|s| !s.is_empty())
    }
}

/// "@shell32.dll,-123" и "@{пакет?ms-resource://...}" в текст.
fn indirect(s: String) -> String {
    if !s.starts_with('@') {
        return s;
    }
    let mut out = vec![0u16; 512];
    unsafe {
        if SHLoadIndirectString(&HSTRING::from(s.as_str()), &mut out, None).is_ok() {
            let r = from_wide(&out);
            if !r.is_empty() {
                return r;
            }
        }
    }
    s
}

/// Ярлык из потока в памяти. Возвращает сведения и сколько байт он занял.
unsafe fn load_link_stream(data: &[u8]) -> Option<(IShellLinkW, u64)> {
    unsafe {
        let st = SHCreateMemStream(Some(data))?;
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let ps: IPersistStream = link.cast().ok()?;
        ps.Load(&st).ok()?;
        let mut pos = 0u64;
        st.Seek(0, STREAM_SEEK_CUR, Some(&mut pos)).ok()?;
        Some((link, pos))
    }
}

unsafe fn link_info(link: &IShellLinkW, want_name: bool) -> LinkInfo {
    let mut li = LinkInfo::default();
    unsafe {
        li.path = link_path(link);
        let mut buf = vec![0u16; 2048];
        if link.GetArguments(&mut buf).is_ok() {
            li.args = from_wide(&buf);
        }
        let mut buf = vec![0u16; 1024];
        if link.GetWorkingDirectory(&mut buf).is_ok() {
            li.workdir = from_wide(&buf);
        }
        if let Ok(ps) = link.cast::<IPropertyStore>() {
            li.title = prop_string(&ps, &PKEY_TITLE).map(indirect).unwrap_or_default();
            if let Ok(mut pv) = ps.GetValue(&PKEY_SEPARATOR) {
                li.separator = PropVariantToBoolean(&pv).map(|b| b.as_bool()).unwrap_or(false);
                let _ = PropVariantClear(&mut pv);
            }
        }
        if li.title.is_empty() {
            let mut buf = vec![0u16; 1024];
            if link.GetDescription(&mut buf).is_ok() {
                li.title = indirect(from_wide(&buf));
            }
        }
        if !want_name {
            return li;
        }
        if let Ok(pidl) = link.GetIDList() {
            if !pidl.is_null() {
                if let Ok(n) = SHGetNameFromIDList(pidl, SIGDN_NORMALDISPLAY) {
                    li.pidl_name = take_pwstr(Ok(n)).unwrap_or_default();
                }
                CoTaskMemFree(Some(pidl as *const c_void));
            }
        }
    }
    li
}

// ---------------- файловая система (быстро и без зависаний) ----------------

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetThreadErrorMode(new_mode: u32, old_mode: *mut u32) -> i32;
}

/// Без системного окна «Вставьте диск» при проверке пути на пустом картридере (только этот поток).
/// SEM_FAILCRITICALERRORS | SEM_NOOPENFILEERRORBOX. Своя декларация, чтобы не добавлять feature Diagnostics_Debug.
unsafe fn quiet_errors() {
    let mut old = 0u32;
    unsafe {
        SetThreadErrorMode(0x0001 | 0x8000, &mut old);
    }
}

/// Что известно о пути: None: локальный файл пропал (не показываем).
fn probe(path: &str) -> Option<bool> {
    let b = path.as_bytes();
    let drive = b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\';
    if !drive {
        // UNC и прочее не трогаем (сеть может висеть секундами): папка, если нет расширения
        let last = path.trim_end_matches('\\').rsplit('\\').next().unwrap_or("");
        return Some(!last.contains('.') || path.starts_with("::"));
    }
    let root: String = path[..3].to_string();
    let kind = unsafe { GetDriveTypeW(&HSTRING::from(root.as_str())) };
    // 3 DRIVE_FIXED, 2 DRIVE_REMOVABLE, 6 DRIVE_RAMDISK: проверяем; сеть и CD нет
    if !matches!(kind, 2 | 3 | 6) {
        return Some(!path.trim_end_matches('\\').rsplit('\\').next().unwrap_or("").contains('.'));
    }
    let a = unsafe { GetFileAttributesW(&HSTRING::from(path)) };
    if a == INVALID_FILE_ATTRIBUTES {
        return None;
    }
    Some(a & FILE_ATTRIBUTE_DIRECTORY.0 != 0)
}

// ---------------- разбор файлов в JumpList ----------------

fn file_name(path: &str) -> String {
    let t = path.trim_end_matches('\\');
    let n = t.rsplit('\\').next().unwrap_or(t);
    if n.is_empty() {
        path.to_string()
    } else {
        n.to_string()
    }
}

fn is_fs_path(p: &str) -> bool {
    let b = p.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\') || p.starts_with("\\\\")
}

/// Пункт из записи DestList (и ярлыка, если он есть).
unsafe fn dest_item(e: &DestEntry, link: Option<&Vec<u8>>, section: Section, app: &str) -> Option<JumpItem> {
    // сначала дешёвая проверка пути: пропавшие файлы не грузим
    let is_folder = if e.path.is_empty() { false } else { probe(&e.path)? };
    let fs_path = is_fs_path(&e.path);
    // локализованное имя нужно объектам оболочки и папкам с desktop.ini («Загрузки», «Рабочий стол»)
    let want_name = !fs_path || (is_folder && probe(&format!("{}\\desktop.ini", e.path.trim_end_matches('\\'))).is_some());
    let mut li = LinkInfo::default();
    if let Some(b) = link {
        if let Some((l, _)) = unsafe { load_link_stream(b) } {
            li = unsafe { link_info(&l, want_name) };
        }
    }
    let path = if !e.path.is_empty() { e.path.clone() } else { li.path.clone() };
    if path.is_empty() && li.pidl_name.is_empty() {
        return None;
    }
    let title = if !li.title.is_empty() {
        li.title.clone()
    } else if (is_folder || !fs_path) && !li.pidl_name.is_empty() {
        // папки и объекты оболочки: локализованное имя («Загрузки», «Этот компьютер»)
        li.pidl_name.clone()
    } else if fs_path {
        file_name(&path)
    } else {
        li.pidl_name.clone()
    };
    Some(JumpItem {
        title,
        path,
        args: li.args,
        workdir: li.workdir,
        is_folder,
        section,
        app: app.to_string(),
        link: link.cloned().unwrap_or_default(),
        last_used: e.time,
        uses: e.uses,
    })
}

/// Разбор .automaticDestinations-ms: (закреплённые, недавние по времени или по частоте).
unsafe fn load_auto(bytes: &[u8], app: &str, frequent: bool) -> (Vec<JumpItem>, Vec<JumpItem>) {
    let Ok((entries, links)) = read_compound(bytes) else { return Default::default() };
    let mut pinned: Vec<&DestEntry> = entries.iter().filter(|e| e.pin >= 0).collect();
    pinned.sort_by_key(|e| e.pin);
    let mut recent: Vec<&DestEntry> = entries.iter().filter(|e| e.pin < 0).collect();
    if frequent {
        recent.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal).then(b.time.cmp(&a.time)));
    } else {
        recent.sort_by(|a, b| b.time.cmp(&a.time));
    }
    let take = |list: &[&DestEntry], section: Section, max: usize| -> Vec<JumpItem> {
        let mut out = Vec::new();
        for e in list {
            if out.len() >= max {
                break;
            }
            if let Some(it) = unsafe { dest_item(e, links.get(&e.id), section, app) } {
                out.push(it);
            }
        }
        out
    };
    (take(&pinned, Section::Pinned, SHOW_PINNED + 2), take(&recent, Section::Recent, SHOW_RECENT + 2))
}

/// Разобранный .customDestinations-ms.
#[derive(Default, Debug, Clone)]
struct Custom {
    tasks: Vec<JumpItem>,
    custom: Vec<(String, Vec<JumpItem>)>,
    /// известные категории, которые программа включила: 1 KDC_FREQUENT, 2 KDC_RECENT
    known: Vec<u32>,
}

/// Один объект (ярлык или элемент оболочки) из потока: пункт и длина в байтах после CLSID.
unsafe fn custom_entry(data: &[u8], section: Section) -> Option<(Option<JumpItem>, usize)> {
    let clsid = GUID::from_values(
        rd_u32(data, 0)?,
        rd_u16(data, 4)?,
        rd_u16(data, 6)?,
        data.get(8..16)?.try_into().ok()?,
    );
    let body = data.get(16..)?;
    if clsid == ShellLink {
        let (link, used) = unsafe { load_link_stream(body)? };
        let li = unsafe { link_info(&link, true) };
        let used = used as usize;
        if li.separator {
            return Some((None, 16 + used));
        }
        let title = if !li.title.is_empty() {
            li.title.clone()
        } else if !li.path.is_empty() {
            file_name(&li.path)
        } else {
            li.pidl_name.clone()
        };
        let is_folder = !li.path.is_empty() && li.args.is_empty() && probe(&li.path).unwrap_or(false);
        let it = JumpItem {
            title,
            path: li.path,
            args: li.args,
            workdir: li.workdir,
            is_folder,
            section,
            app: String::new(),
            link: body.get(..used).map(|b| b.to_vec()).unwrap_or_default(),
            last_used: 0,
            uses: 0,
        };
        Some((Some(it), 16 + used))
    } else if clsid == ShellItem {
        // элемент оболочки (IShellItem): путь и имя
        unsafe {
            let st = SHCreateMemStream(Some(body))?;
            let ps: IPersistStream = CoCreateInstance(&ShellItem, None, CLSCTX_INPROC_SERVER).ok()?;
            ps.Load(&st).ok()?;
            let mut pos = 0u64;
            st.Seek(0, STREAM_SEEK_CUR, Some(&mut pos)).ok()?;
            let si: IShellItem = ps.cast().ok()?;
            let path = take_pwstr(si.GetDisplayName(SIGDN_DESKTOPABSOLUTEPARSING)).unwrap_or_default();
            let title = take_pwstr(si.GetDisplayName(SIGDN_NORMALDISPLAY)).unwrap_or_else(|| file_name(&path));
            let is_folder = probe(&path);
            let it = is_folder.map(|f| JumpItem {
                title,
                path,
                args: String::new(),
                workdir: String::new(),
                is_folder: f,
                section,
                app: String::new(),
                link: Vec::new(),
                last_used: 0,
                uses: 0,
            });
            Some((it, 16 + pos as usize))
        }
    } else {
        // неизвестный объект: длину не узнать, дальше не читаем
        None
    }
}

/// Разбор .customDestinations-ms (версия 2): категории подряд, каждая кончается 0xBABFFBAB.
unsafe fn load_custom(b: &[u8]) -> Custom {
    let mut c = Custom::default();
    let Some(n_cat) = rd_u32(b, 4) else { return c };
    let mut o = 12usize;
    for _ in 0..n_cat.min(64) {
        let Some(kind) = rd_u32(b, o) else { break };
        o += 4;
        match kind {
            0 | 2 => {
                let mut name = String::new();
                if kind == 0 {
                    let Some(n) = rd_u16(b, o) else { break };
                    let n = n as usize;
                    let Some(raw) = b.get(o + 2..o + 2 + n * 2) else { break };
                    name = indirect(String::from_utf16_lossy(&raw.chunks_exact(2).map(|x| u16::from_le_bytes([x[0], x[1]])).collect::<Vec<_>>()));
                    o += 2 + n * 2;
                }
                let Some(count) = rd_u32(b, o) else { break };
                o += 4;
                let section = if kind == 2 { Section::Task } else { Section::Custom };
                let mut items = Vec::new();
                let mut ok = true;
                for _ in 0..count.min(1000) {
                    match b.get(o..).and_then(|d| unsafe { custom_entry(d, section) }) {
                        Some((it, used)) => {
                            if let Some(it) = it {
                                if items.len() < KEEP {
                                    items.push(it);
                                }
                            }
                            o += used;
                        }
                        None => {
                            ok = false;
                            break;
                        }
                    }
                }
                if kind == 2 {
                    c.tasks.extend(items);
                } else if !items.is_empty() {
                    c.custom.push((name, items));
                }
                if !ok {
                    break;
                }
            }
            1 => {
                let Some(id) = rd_u32(b, o) else { break };
                c.known.push(id);
                o += 4;
            }
            _ => break,
        }
        if rd_u32(b, o) == Some(CUSTOM_FOOTER) {
            o += 4;
        }
    }
    c
}

// ---------------- кэш и сборка ----------------

#[derive(Clone, PartialEq)]
struct Stamp(Option<(SystemTime, u64)>);

fn stamp(path: &Option<String>) -> Stamp {
    Stamp(path.as_ref().and_then(|p| std::fs::metadata(p).ok()).and_then(|m| m.modified().ok().map(|t| (t, m.len()))))
}

struct Cached {
    auto: Stamp,
    custom: Stamp,
    list: JumpList,
}

static CACHE: Mutex<Option<HashMap<String, Cached>>> = Mutex::new(None);

/// Список переходов программы. `exe_path`: путь exe, .lnk или "shell:AppsFolder\<AUMID>";
/// `aumid`: AppUserModelID окна, если есть. Повторно отдаётся из кэша, пока файлы не менялись.
/// Нужна инициализация COM на потоке (на UI-потоке AquaShell она есть).
pub fn for_app(exe_path: &str, aumid: Option<&str>) -> JumpList {
    let Some(src) = locate(exe_path, aumid) else { return JumpList::default() };
    if let Some((list, fresh)) = cached(&src) {
        if fresh {
            return list;
        }
    }
    load_and_cache(&src)
}

/// Как for_app, но не держит вызывающий поток дольше `wait`: свежий кэш сразу; устаревший кэш сразу,
/// а перечитывание в фоне; без кэша чтение в фоне, ждём не дольше `wait` (иначе пусто, а к следующему
/// разу будет готово). Для меню на UI-потоке.
pub fn for_app_fast(exe_path: &str, aumid: Option<&str>, wait: std::time::Duration) -> JumpList {
    let Some(src) = locate(exe_path, aumid) else { return JumpList::default() };
    let have = cached(&src);
    if let Some((list, true)) = &have {
        return list.clone();
    }
    let rx = spawn_load(src);
    match have {
        Some((stale, _)) => stale,
        None => rx.and_then(|rx| rx.recv_timeout(wait).ok()).unwrap_or_default(),
    }
}

/// Работа оболочки и с диском выполняется в одном фоновом потоке.
#[derive(Default)]
pub struct MenuData {
    pub jump: JumpList,
    pub can_reveal: bool,
}

pub fn request(exe_path: String, aumid: Option<String>, hwnd: isize) -> Option<std::sync::mpsc::Receiver<MenuData>> {
    use std::sync::mpsc;
    type Job = (String, Option<String>, isize, mpsc::Sender<MenuData>);
    struct Worker {
        latest: Arc<Mutex<Option<Job>>>,
        wake: mpsc::SyncSender<()>,
    }
    static WORKER: OnceLock<Option<Worker>> = OnceLock::new();
    let worker = WORKER.get_or_init(|| {
        let latest = Arc::new(Mutex::new(None::<Job>));
        let pending = latest.clone();
        let (wake, rx) = mpsc::sync_channel(1);
        std::thread::Builder::new().name("jumplist-menu".into()).spawn(move || unsafe {
            quiet_errors();
            let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).is_ok();
            while rx.recv().is_ok() {
                // Из очереди нужен только последний запрос: прежнее меню уже закрыто.
                let job = pending.lock().ok().and_then(|mut slot| slot.take());
                let Some((path, aumid, hwnd, reply)) = job else { continue };
                let data = std::panic::catch_unwind(|| MenuData {
                    jump: for_app(&path, aumid.as_deref()),
                    can_reveal: std::path::Path::new(&path).exists(),
                }).unwrap_or_default();
                if reply.send(data).is_ok() {
                    let _ = PostMessageW(Some(HWND(hwnd as *mut _)), crate::menu::WM_DOCK_JUMP_READY, WPARAM(0), LPARAM(0));
                }
            }
            if com {
                CoUninitialize();
            }
        }).ok().map(|_| Worker { latest, wake })
    }).as_ref()?;
    let (tx, rx) = mpsc::channel();
    *worker.latest.lock().ok()? = Some((exe_path, aumid, hwnd, tx));
    match worker.wake.try_send(()) {
        Ok(()) | Err(mpsc::TrySendError::Full(())) => {}
        Err(mpsc::TrySendError::Disconnected(())) => return None,
    }
    Some(rx)
}

/// Где лежат файлы списка программы.
#[derive(Clone)]
struct Source {
    id: String,
    opener: String,
    af: Option<String>,
    cf: Option<String>,
    sa: Stamp,
    sc: Stamp,
}

impl Source {
    fn key(&self) -> String {
        format!("{}|{}", self.id, self.opener)
    }
}

fn locate(exe_path: &str, aumid: Option<&str>) -> Option<Source> {
    let (ids, opener) = candidates(exe_path, aumid);
    for id in ids {
        let (af, cf) = (auto_file(&id), custom_file(&id));
        let (sa, sc) = (stamp(&af), stamp(&cf));
        if sa.0.is_some() || sc.0.is_some() {
            return Some(Source { id, opener, af, cf, sa, sc });
        }
    }
    None
}

/// (список, свежий ли он)
fn cached(src: &Source) -> Option<(JumpList, bool)> {
    let g = CACHE.lock().ok()?;
    let c = g.as_ref()?.get(&src.key())?;
    Some((c.list.clone(), c.auto == src.sa && c.custom == src.sc))
}

fn load_and_cache(src: &Source) -> JumpList {
    let explorer = src.id == app_id("Microsoft.Windows.Explorer");
    let list = build(&src.id, src.af.as_deref(), src.cf.as_deref(), &src.opener, explorer);
    if let Ok(mut g) = CACHE.lock() {
        let m = g.get_or_insert_with(HashMap::new);
        if m.len() > 64 {
            m.clear();
        }
        m.insert(src.key(), Cached { auto: src.sa.clone(), custom: src.sc.clone(), list: list.clone() });
    }
    list
}

static IN_FLIGHT: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Чтение в фоновом потоке (одно на программу). None, если такое чтение уже идёт.
fn spawn_load(src: Source) -> Option<std::sync::mpsc::Receiver<JumpList>> {
    let key = src.key();
    {
        let mut f = IN_FLIGHT.lock().ok()?;
        if f.contains(&key) {
            return None;
        }
        f.push(key.clone());
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let key2 = key.clone();
    let r = std::thread::Builder::new().name("jumplist-load".into()).spawn(move || {
        unsafe {
            quiet_errors();
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        }
        let list = std::panic::catch_unwind(|| load_and_cache(&src)).unwrap_or_default();
        unsafe { CoUninitialize() };
        if let Ok(mut f) = IN_FLIGHT.lock() {
            f.retain(|k| k != &key);
        }
        let _ = tx.send(list);
    });
    if r.is_err() {
        if let Ok(mut f) = IN_FLIGHT.lock() {
            f.retain(|k| k != &key2);
        }
        return None;
    }
    Some(rx)
}

fn build(id: &str, af: Option<&str>, cf: Option<&str>, opener: &str, explorer: bool) -> JumpList {
    let mut jl = JumpList { app_id: id.to_string(), ..Default::default() };
    let custom = cf.and_then(|p| std::fs::read(p).ok()).map(|b| unsafe { load_custom(&b) }).unwrap_or_default();
    // Проводник показывает частые папки; программы выбирают KDC_FREQUENT или KDC_RECENT сами
    jl.frequent = explorer || (custom.known.contains(&1) && !custom.known.contains(&2));
    if let Some(b) = af.and_then(|p| std::fs::read(p).ok()) {
        let (pinned, recent) = unsafe { load_auto(&b, if explorer { "" } else { opener }, jl.frequent) };
        jl.pinned = pinned;
        jl.recent = recent;
    }
    jl.tasks = custom.tasks;
    jl.custom = custom.custom;
    jl
}

// ---------------- меню дока ----------------

thread_local! {
    /// пункты последнего показанного меню: индекс = id - MI_FIRST
    static LAST: std::cell::RefCell<Vec<JumpItem>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Укоротить по середине, сохранив расширение: «очень_длинное…имя.docx».
pub fn shorten(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max || max < 8 {
        return s.to_string();
    }
    let ext = s.rfind('.').map(|i| &s[i..]).filter(|e| e.chars().count() <= 6 && !e.contains(' ')).unwrap_or("");
    let ext_n = ext.chars().count();
    let tail_n = ((max - 1) / 3).max(ext_n + 2).min(max - 2);
    let head_n = max - 1 - tail_n;
    let head: String = s.chars().take(head_n).collect();
    let tail: String = s.chars().skip(n - tail_n).collect();
    format!("{}…{}", head.trim_end(), tail)
}

/// Подпись справа: папка, где лежит файл.
fn hint_for(it: &JumpItem) -> String {
    if it.section == Section::Task || it.path.is_empty() || it.path.starts_with("::") {
        return String::new();
    }
    let t = it.path.trim_end_matches('\\');
    let parent = match t.rfind('\\') {
        Some(i) => &t[..i],
        None => return String::new(),
    };
    let name = parent.rsplit('\\').next().unwrap_or(parent);
    if name.is_empty() {
        return String::new();
    }
    shorten(name, HINT_MAX)
}

fn glyph_for(it: &JumpItem) -> char {
    match it.section {
        Section::Task => '\u{E8A7}', // OpenInNewWindow
        _ if it.is_folder => '\u{E8B7}', // Folder
        _ => '\u{E8A5}', // Document
    }
}

/// Пункты для меню значка: заголовки разделов (серые), закреплённые, недавние (или частые), свои категории
/// и задачи, в конце разделитель. Запоминает пункты для command(). Пусто, если списка нет.
/// Вторая часть: Extra по тем же индексам (для menu::show_above_ex).
/// `scale`: масштаб меню, `other_rows`: сколько строк займёт остальное меню (окна и команды):
/// список укорачивается, чтобы меню целиком влезло в высоту экрана под курсором.
pub fn menu_items(exe_path: &str, aumid: Option<&str>, scale: f32, other_rows: usize) -> (Vec<MenuItem>, Vec<Extra>) {
    // UI-поток не ждёт дольше 30 мс: первый раз большой список (Проводник) может дочитаться в фоне
    let jl = for_app_fast(exe_path, aumid, std::time::Duration::from_millis(30));
    menu_from(&jl, fit_rows(scale).saturating_sub(other_rows))
}

/// Сколько строк меню (34 логических пикселя) помещается по высоте рабочей области экрана под курсором,
/// с запасом под док и поля меню.
pub(crate) fn fit_rows(scale: f32) -> usize {
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST};
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
    let s = if scale.is_finite() && scale > 0.1 { scale } else { 1.0 };
    unsafe {
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(mon, &mut mi).as_bool() {
            return 16;
        }
        let h = (mi.rcMonitor.bottom - mi.rcMonitor.top) as f32;
        // запас: док с наибольшим увеличением (до 128 + 20 полей) и поля меню
        (((h - 170.0 * s) / (34.0 * s)).max(0.0)) as usize
    }
}

/// Ширина меню значка, когда в нём список переходов (имена файлов длиннее пунктов меню).
pub const MENU_WIDTH: f32 = 330.0;

/// Параметры показа меню значка: Extra списка переходов (по индексам пунктов) и ширина.
/// Пустые extras: обычное меню без изменений.
pub fn menu_opts(extras: Vec<Extra>) -> crate::menu::Opts {
    let width = if extras.is_empty() { None } else { Some(MENU_WIDTH) };
    crate::menu::Opts { extras, align_left: false, width }
}

/// То же для готового списка (тесты и превью). `max_rows`: сколько строк можно занять (с заголовками).
pub fn menu_from(jl: &JumpList, max_rows: usize) -> (Vec<MenuItem>, Vec<Extra>) {
    let mut items = Vec::new();
    let mut extras = Vec::new();
    let mut keep: Vec<JumpItem> = Vec::new();
    let mut total = 0usize;
    let mut rows = 0usize;
    // один и тот же файл в двух разделах (Word: «Недавние» и своя «Последние») показываем один раз
    let key = |it: &JumpItem| format!("{}|{}|{}", it.path.to_lowercase(), it.args, it.title.to_lowercase());
    let mut section = |title: &str, list: &[JumpItem], max: usize, items: &mut Vec<MenuItem>, extras: &mut Vec<Extra>, keep: &mut Vec<JumpItem>| {
        let fresh: Vec<&JumpItem> = list.iter().filter(|it| !keep.iter().any(|k| key(k) == key(it))).collect();
        // строка заголовка плюс пункты; раздел из одного заголовка не показываем
        let room = SHOW_TOTAL.saturating_sub(total).min(max).min(fresh.len()).min(max_rows.saturating_sub(rows + 1));
        if room == 0 {
            return;
        }
        rows += 1 + room;
        items.push(MenuItem { id: 0, text: title.to_string(), glyph: None, checked: false, danger: false, separator: false });
        extras.push(Extra { disabled: true, ..Default::default() });
        for it in fresh.into_iter().take(room) {
            let id = MI_FIRST + keep.len() as u32;
            if id > MI_LAST {
                break;
            }
            items.push(MenuItem { id, text: shorten(&it.title, TITLE_MAX), glyph: Some(glyph_for(it)), checked: false, danger: false, separator: false });
            extras.push(Extra { hint: hint_for(it), ..Default::default() });
            keep.push(it.clone());
            total += 1;
        }
    };
    // при нехватке места закреплённым не больше половины, чтобы недавние тоже были видны
    let others = !jl.recent.is_empty() || !jl.tasks.is_empty() || !jl.custom.is_empty();
    let pin_max = if others { SHOW_PINNED.min((max_rows / 2).saturating_sub(1).max(1)) } else { SHOW_PINNED };
    section("Закреплённые", &jl.pinned, pin_max, &mut items, &mut extras, &mut keep);
    section(if jl.frequent { "Часто используемые" } else { "Недавние" }, &jl.recent, SHOW_RECENT, &mut items, &mut extras, &mut keep);
    for (name, list) in jl.custom.iter().take(2) {
        let title = if name.is_empty() { "Разное" } else { name.as_str() };
        section(title, list, SHOW_CUSTOM, &mut items, &mut extras, &mut keep);
    }
    section("Задачи", &jl.tasks, SHOW_TASKS, &mut items, &mut extras, &mut keep);
    if !items.is_empty() {
        items.push(MenuItem { id: 0, text: String::new(), glyph: None, checked: false, danger: false, separator: true });
        extras.push(Extra::default());
    }
    LAST.with(|l| {
        if let Ok(mut l) = l.try_borrow_mut() {
            *l = keep;
        }
    });
    (items, extras)
}

/// Выбор пункта меню из диапазона MI_FIRST..=MI_LAST. true, если id наш.
pub fn command(id: u32) -> bool {
    if !(MI_FIRST..=MI_LAST).contains(&id) {
        return false;
    }
    let it = LAST.with(|l| l.try_borrow().ok().and_then(|l| l.get((id - MI_FIRST) as usize).cloned()));
    if let Some(it) = it {
        open(&it);
    }
    true
}

/// Открыть пункт (в отдельном потоке: ShellExecute может ждать диск или запуск программы).
pub fn open(item: &JumpItem) {
    let it = item.clone();
    let _ = std::thread::Builder::new().name("jumplist-open".into()).spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        if !open_inner(&it) {
            crate::log(&format!("jumplist: не открылось «{}»", it.title));
        }
        CoUninitialize();
    });
}

unsafe fn open_inner(it: &JumpItem) -> bool {
    let fs_path = is_fs_path(&it.path);
    unsafe {
        // задачи, свои категории, пункты с аргументами и объекты без пути: как ярлык
        let via_link = !it.link.is_empty() && (matches!(it.section, Section::Task | Section::Custom) || !it.args.is_empty() || !fs_path);
        if via_link && invoke_link(&it.link) {
            return true;
        }
        if fs_path && !it.is_folder && !it.app.is_empty() {
            if it.app.contains('!') {
                if activate_for_file(&it.app, &it.path) {
                    return true;
                }
            } else if std::path::Path::new(&it.app).exists() {
                let dir = std::path::Path::new(&it.path).parent().map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
                if shell_exec(&it.app, &format!("\"{}\"", it.path), &dir) {
                    return true;
                }
            }
        }
        if it.path.is_empty() {
            return false;
        }
        if !fs_path {
            // "::{GUID}" и прочие имена оболочки открывает Проводник
            return shell_exec("explorer.exe", &it.path, "");
        }
        shell_exec(&it.path, &it.args, &it.workdir)
    }
}

unsafe fn shell_exec(file: &str, args: &str, dir: &str) -> bool {
    let f = HSTRING::from(file);
    let a = HSTRING::from(args);
    let d = HSTRING::from(dir);
    let r = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            &f,
            if args.is_empty() { PCWSTR::null() } else { PCWSTR(a.as_ptr()) },
            if dir.is_empty() { PCWSTR::null() } else { PCWSTR(d.as_ptr()) },
            SW_SHOWNORMAL,
        )
    };
    r.0 as isize > 32
}

/// Запуск сериализованного ярлыка: по пути, а без пути по IDList (объекты оболочки, упакованные программы).
unsafe fn invoke_link(data: &[u8]) -> bool {
    unsafe {
        let Some((link, _)) = load_link_stream(data) else { return false };
        let li = link_info(&link, false);
        if !li.path.is_empty() {
            return shell_exec(&li.path, &li.args, &li.workdir);
        }
        let Ok(pidl) = link.GetIDList() else { return false };
        if pidl.is_null() {
            return false;
        }
        let a = HSTRING::from(li.args.as_str());
        let d = HSTRING::from(li.workdir.as_str());
        let mut sei = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            // NOASYNC: поток jumplist-open завершается сразу после вызова
            fMask: SEE_MASK_INVOKEIDLIST | SEE_MASK_NOASYNC,
            lpVerb: PCWSTR::null(),
            lpParameters: if li.args.is_empty() { PCWSTR::null() } else { PCWSTR(a.as_ptr()) },
            lpDirectory: if li.workdir.is_empty() { PCWSTR::null() } else { PCWSTR(d.as_ptr()) },
            nShow: SW_SHOWNORMAL.0,
            lpIDList: pidl as *mut c_void,
            ..Default::default()
        };
        let ok = ShellExecuteExW(&mut sei).is_ok();
        CoTaskMemFree(Some(pidl as *const ITEMIDLIST as *const c_void));
        ok
    }
}

/// Открыть файл упакованной программой (как делает панель задач для её списка).
unsafe fn activate_for_file(aumid: &str, path: &str) -> bool {
    unsafe {
        let r = (|| -> windows::core::Result<()> {
            let aam: IApplicationActivationManager = CoCreateInstance(&ApplicationActivationManager, None, CLSCTX_ALL)?;
            let si: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(path), None)?;
            let arr: IShellItemArray = SHCreateShellItemArrayFromShellItem(&si)?;
            aam.ActivateForFile(&HSTRING::from(aumid), &arr, w!("open"))?;
            Ok(())
        })();
        r.is_ok()
    }
}

// ---------------- тесты (только чтение файлов Recent) ----------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn com() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        }
    }

    /// Личные части пути (имя пользователя) в отчёте не нужны.
    fn mask(s: &str) -> String {
        let user = std::env::var("USERPROFILE").unwrap_or_default();
        if !user.is_empty() && s.to_lowercase().starts_with(&user.to_lowercase()) {
            format!("~{}", &s[user.len()..])
        } else {
            s.to_string()
        }
    }

    #[test]
    fn jumplist_crc_known_values() {
        // значения из открытых источников по форензике и файлы этого ПК
        assert_eq!(app_id("Microsoft.Windows.Explorer"), "f01b4d95cf55d32a");
        assert_eq!(app_id("{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\\notepad.exe"), "9b9cdc69c1c24e2b");
        assert_eq!(app_id("{D65231B0-B2F1-4857-A4CE-A8E7C6EA7D27}\\notepad.exe"), "918e0ecb43d17e23");
        assert_eq!(app_id("Microsoft.InternetExplorer.Default"), "28c8b86deab549a1");
        assert_eq!(app_id("Microsoft.Windows.StickyNotes"), "337ed59af273c758");
        // регистр не важен
        assert_eq!(app_id("microsoft.windows.explorer"), "f01b4d95cf55d32a");
    }

    #[test]
    fn jumplist_normalize_paths() {
        com();
        let win = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
        assert_eq!(normalize_exe(&format!("{win}\\System32\\notepad.exe")), "{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\\notepad.exe");
        assert_eq!(normalize_exe(&format!("{win}\\regedit.exe")), "{F38BF404-1D43-42F2-9305-67DE0B28FC23}\\regedit.exe");
        assert_eq!(app_id(&normalize_exe(&format!("{}\\system32\\notepad.exe", win.to_lowercase()))), "9b9cdc69c1c24e2b");
        let pf = std::env::var("ProgramW6432").unwrap_or_else(|_| "C:\\Program Files".into());
        assert_eq!(normalize_exe(&format!("{pf}\\7-Zip\\7zFM.exe")), "{6D809377-6AF0-444B-8957-A3773F02200E}\\7-Zip\\7zFM.exe");
        // папки пользователя не заменяются
        assert_eq!(normalize_exe("D:\\Games\\a.exe"), "D:\\Games\\a.exe");
    }

    #[test]
    fn jumplist_shorten() {
        assert_eq!(shorten("короткое.txt", 34), "короткое.txt");
        let s = shorten("Очень длинное название документа про новогоднее шоу 2026.docx", 34);
        assert_eq!(s.chars().count(), 34);
        assert!(s.ends_with(".docx") && s.contains('…'), "{s}");
    }

    /// AUMID с символами, у которых нижний регистр длиннее в байтах (İ -> i̇), не должен ронять разбор пути.
    #[test]
    fn jumplist_appsfolder_non_ascii() {
        com();
        let a = "İİİİİİİİİİİİİİİİİİİİ.Test_x!App";
        let (ids, opener) = candidates(&format!("SHELL:AppsFolder\\{a}"), None);
        assert_eq!(ids.first().map(String::as_str), Some(app_id(a).as_str()));
        assert_eq!(opener, a);
    }

    #[test]
    fn jumplist_destlist_synthetic() {
        // запись версии 4 руками: путь "C:\a.txt", закреплена первой
        let mut b = vec![0u8; 32];
        b[0] = 4;
        b[4] = 1;
        let mut e = vec![0u8; 0x82];
        e[0x58] = 0x1a;
        e[0x60..0x64].copy_from_slice(&2.5f32.to_bits().to_le_bytes());
        e[0x64..0x6C].copy_from_slice(&133_000_000_000_000_000u64.to_le_bytes());
        e[0x6C..0x70].copy_from_slice(&0i32.to_le_bytes());
        e[0x74..0x78].copy_from_slice(&7u32.to_le_bytes());
        let p: Vec<u16> = "C:\\a.txt".encode_utf16().collect();
        e[0x80..0x82].copy_from_slice(&(p.len() as u16).to_le_bytes());
        for c in p {
            e.extend_from_slice(&c.to_le_bytes());
        }
        e.extend_from_slice(&[0; 4]);
        b.extend_from_slice(&e);
        let v = parse_destlist(&b).expect("разбор");
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].id, 0x1a);
        assert_eq!(v[0].path, "C:\\a.txt");
        assert_eq!(v[0].pin, 0);
        assert_eq!(v[0].uses, 7);
    }

    /// Все файлы AutomaticDestinations этого ПК разбираются (только чтение копии в памяти).
    #[test]
    fn jumplist_real_files_parse() {
        com();
        let Some(dir) = recent_dir() else { return };
        let Ok(rd) = std::fs::read_dir(format!("{dir}\\AutomaticDestinations")) else { return };
        let (mut ok, mut all) = (0, 0);
        for f in rd.flatten() {
            let p = f.path();
            if p.extension().and_then(|e| e.to_str()) != Some("automaticDestinations-ms") {
                continue;
            }
            all += 1;
            let b = std::fs::read(&p).expect("чтение");
            match read_compound(&b) {
                Ok((entries, links)) => {
                    ok += 1;
                    let pinned = entries.iter().filter(|e| e.pin >= 0).count();
                    println!("{} записей {} закреплено {} ярлыков {}", p.file_stem().unwrap().to_string_lossy(), entries.len(), pinned, links.len());
                    // у каждой записи есть свой поток-ярлык
                    assert!(links.len() * 10 >= entries.len() * 9, "мало потоков у {:?}", p);
                }
                Err(e) => println!("{:?}: {e}", p.file_name()),
            }
        }
        println!("разобрано {ok} из {all}");
        assert!(all == 0 || ok * 10 >= all * 9, "разобрано {ok} из {all}");
    }

    #[test]
    fn jumplist_real_custom_parse() {
        com();
        let Some(dir) = recent_dir() else { return };
        let Ok(rd) = std::fs::read_dir(format!("{dir}\\CustomDestinations")) else { return };
        let (mut with_items, mut all) = (0, 0);
        for f in rd.flatten() {
            let p = f.path();
            if p.extension().and_then(|e| e.to_str()) != Some("customDestinations-ms") {
                continue;
            }
            all += 1;
            let b = std::fs::read(&p).expect("чтение");
            let c = unsafe { load_custom(&b) };
            if !c.tasks.is_empty() || !c.custom.is_empty() {
                with_items += 1;
            }
        }
        println!("custom: с пунктами {with_items} из {all}");
        assert!(all == 0 || with_items * 2 >= all, "{with_items} из {all}");
    }

    fn dump(name: &str, jl: &JumpList, ms: f64) {
        println!("== {name}: AppID {} ({ms:.2} мс){}", jl.app_id, if jl.frequent { " частые" } else { "" });
        for (t, list) in [("закреплённые", &jl.pinned), ("недавние", &jl.recent), ("задачи", &jl.tasks)] {
            for it in list.iter().take(6) {
                println!("  [{t}] {} | {}{}{}", it.title, mask(&it.path), if it.args.is_empty() { "" } else { " +арг" }, if it.is_folder { " (папка)" } else { "" });
            }
        }
        for (c, list) in &jl.custom {
            for it in list.iter().take(4) {
                println!("  [{c}] {} | {} | арг {} | ярлык {} байт", it.title, mask(&it.path), it.args.chars().count(), it.link.len());
            }
        }
    }

    /// Что нашлось для нескольких программ этого ПК и сколько это стоит по времени.
    /// cargo test --release jumplist_real_apps -- --nocapture
    #[test]
    fn jumplist_real_apps() {
        com();
        let win = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
        let pf = std::env::var("ProgramW6432").unwrap_or_else(|_| "C:\\Program Files".into());
        let cases: Vec<(&str, String, Option<&str>)> = vec![
            ("Проводник", format!("{win}\\explorer.exe"), None),
            ("Блокнот (классический)", format!("{win}\\System32\\notepad.exe"), None),
            ("Notepad++", format!("{pf}\\Notepad++\\notepad++.exe"), None),
            ("Word", String::new(), Some("Microsoft.Office.WINWORD.EXE.15")),
            ("Firefox", String::new(), Some("308046B0AF4A39CB")),
            ("Chrome", String::new(), Some("Chrome")),
            ("PowerShell", format!("{win}\\System32\\WindowsPowerShell\\v1.0\\powershell.exe"), None),
            ("Блокнот (новый)", "shell:AppsFolder\\Microsoft.WindowsNotepad_8wekyb3d8bbwe!App".into(), None),
        ];
        let mut found = 0;
        for (name, exe, aumid) in cases {
            let t = Instant::now();
            let jl = for_app(&exe, aumid);
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            // второй раз из кэша
            let t2 = Instant::now();
            let jl2 = for_app(&exe, aumid);
            let ms2 = t2.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(jl.recent.len(), jl2.recent.len());
            dump(name, &jl, ms);
            println!("  из кэша: {ms2:.3} мс");
            if !jl.is_empty() {
                found += 1;
            }
        }
        // exe без AUMID окна: AUMID из меню «Пуск» (карта строится в фоне при первом обращении)
        let chrome = format!("{pf}\\Google\\Chrome\\Application\\chrome.exe");
        if std::path::Path::new(&chrome).exists() {
            let _ = for_app(&chrome, None);
            let t = Instant::now();
            while START_MAP.lock().map(|g| g.is_none()).unwrap_or(false) && t.elapsed().as_secs() < 5 {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            println!("карта «Пуск»: {:.0} мс, {} программ", t.elapsed().as_secs_f64() * 1000.0, START_MAP.lock().ok().and_then(|g| g.as_ref().map(|m| m.len())).unwrap_or(0));
            let jl = for_app(&chrome, None);
            dump("Chrome по пути exe", &jl, 0.0);
            assert_eq!(jl.app_id, app_id("Chrome"));
        }
        // на этом ПК у Проводника всегда есть список
        let ex = for_app(&format!("{win}\\explorer.exe"), None);
        assert_eq!(ex.app_id, "f01b4d95cf55d32a");
        assert!(ex.frequent);
        assert!(found >= 1);
    }

    /// Быстрый путь для меню: без кэша не дольше ожидания, потом из кэша за доли миллисекунды.
    #[test]
    fn jumplist_fast_path() {
        com();
        let win = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
        let exe = format!("{win}\\explorer.exe");
        if let Ok(mut g) = CACHE.lock() {
            if let Some(m) = g.as_mut() {
                m.retain(|k, _| !k.starts_with("f01b4d95cf55d32a"));
            }
        }
        // холодное чтение по шагам (DLL оболочки уже загружены прошлым кругом)
        for round in 0..2 {
            let t = Instant::now();
            let b = std::fs::read(auto_file("f01b4d95cf55d32a").unwrap()).unwrap();
            let t1 = t.elapsed().as_secs_f64() * 1000.0;
            let (e, l) = read_compound(&b).unwrap();
            let t2 = t.elapsed().as_secs_f64() * 1000.0;
            let (p, r) = unsafe { load_auto(&b, "", true) };
            let t3 = t.elapsed().as_secs_f64() * 1000.0;
            let c = custom_file("f01b4d95cf55d32a").and_then(|f| std::fs::read(f).ok()).map(|b| unsafe { load_custom(&b) });
            let t4 = t.elapsed().as_secs_f64() * 1000.0;
            println!("круг {round}: чтение {t1:.2}, OLE {:.2} ({} записей, {} потоков), пункты {:.2} ({}+{}), custom {:.2} ({:?})", t2 - t1, e.len(), l.len(), t3 - t2, p.len(), r.len(), t4 - t3, c.map(|c| c.known));
        }
        if let Ok(mut g) = CACHE.lock() {
            if let Some(m) = g.as_mut() {
                m.retain(|k, _| !k.starts_with("f01b4d95cf55d32a"));
            }
        }
        let t = Instant::now();
        let _ = for_app_fast(&exe, None, std::time::Duration::from_millis(30));
        let first = t.elapsed().as_secs_f64() * 1000.0;
        assert!(first < 60.0, "первый вызов {first:.1} мс");
        // дождаться фона
        for _ in 0..100 {
            if IN_FLIGHT.lock().map(|f| f.is_empty()).unwrap_or(true) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let t = Instant::now();
        let jl = for_app_fast(&exe, None, std::time::Duration::from_millis(30));
        let second = t.elapsed().as_secs_f64() * 1000.0;
        println!("fast: первый {first:.2} мс, второй {second:.3} мс, пунктов {}", jl.pinned.len() + jl.recent.len());
        assert!(second < 5.0);
    }

    /// Меню из списка: заголовки серые, id в своём диапазоне, разделитель в конце.
    #[test]
    fn jumplist_menu_layout() {
        let mk = |t: &str, s: Section| JumpItem {
            title: t.into(),
            path: format!("C:\\Папка\\{t}"),
            args: String::new(),
            workdir: String::new(),
            is_folder: false,
            section: s,
            app: String::new(),
            link: Vec::new(),
            last_used: 0,
            uses: 0,
        };
        let jl = JumpList {
            app_id: "x".into(),
            pinned: vec![mk("План.docx", Section::Pinned)],
            recent: (0..12).map(|i| mk(&format!("Файл {i}.txt"), Section::Recent)).collect(),
            frequent: false,
            tasks: vec![mk("Новое окно", Section::Task)],
            custom: vec![],
        };
        let (items, extras) = menu_from(&jl, 99);
        assert_eq!(items.len(), extras.len());
        assert_eq!(items[0].text, "Закреплённые");
        assert!(extras[0].disabled);
        assert_eq!(items[1].id, MI_FIRST);
        assert_eq!(extras[1].hint, "Папка");
        let recent_n = items.iter().filter(|i| i.text.starts_with("Файл")).count();
        assert_eq!(recent_n, SHOW_RECENT);
        assert!(items.last().unwrap().separator);
        assert!(items.iter().all(|i| i.id == 0 || (MI_FIRST..=MI_LAST).contains(&i.id)));
        assert!(!command(MI_FIRST - 1));
        // мало места: заголовок и 3 пункта закреплённых не влезут целиком, поэтому 1 заголовок + 1 пункт и т.д.
        let (items, _) = menu_from(&jl, 5);
        let rows = items.iter().filter(|i| !i.separator).count();
        assert!(rows <= 5, "{rows}");
        let (items, _) = menu_from(&jl, 0);
        assert!(items.is_empty());
    }
}

