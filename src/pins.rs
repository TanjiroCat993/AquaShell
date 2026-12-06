//! Закреплённые окна: AquaShell их не закрывает (крестик в превью, «Закрыть» в меню дока и строке меню,
//! «Закрыть все окна»). Сама Windows и кнопки окна не затронуты, закрепление действует только внутри AquaShell.
//!
//! Состояние двух видов:
//! - в памяти на окно (HWND): явное «закреплено» или «не закреплено», живёт, пока живо окно;
//! - по программе (имя exe), с сохранением в %LOCALAPPDATA%\AquaShell\pins.txt: закрепили окно Discord,
//!   и все будущие окна Discord (после перезапуска тоже) закреплены, пока не открепят.
//!
//! Окно без явного состояния закреплено, если закреплена его программа. При закреплении одного окна
//! программы, у которой сейчас открыто несколько окон (Яндекс Браузер), остальные её открытые окна
//! получают явное «не закреплено»: закрепляется именно выбранное, новые окна этой программы закреплены.
//! Открепили последнее закреплённое окно программы: программа забывается.
//!
//! Всё в одном Mutex (вызывают модули UI-потока; Mutex на случай вызова из другого потока).
//! Тяжёлого нет: имя exe по PID (OpenProcess) кэшируется на окно.

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::Mutex;

use windows::core::{BOOL, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM};
use windows::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::Win32::UI::WindowsAndMessaging::{EnumChildWindows, EnumWindows, GetClassNameW, GetWindowThreadProcessId, IsWindow};

const HEADER: &str = "# Закреплённые программы AquaShell: окна этих программ AquaShell не закрывает (по одному exe в строке)";

/// Состояние закреплений. Чистая логика: имя exe окна и список его соседей даёт вызывающий.
pub struct Pins {
    /// файл pins.txt; None: ничего не сохраняем (тесты)
    path: Option<PathBuf>,
    /// закреплённые программы: имена exe в нижнем регистре ("discord.exe")
    exes: Vec<String>,
    /// явное состояние окон: (hwnd, exe, закреплено)
    wins: Vec<(isize, String, bool)>,
}

/// Имя файла exe в нижнем регистре из пути или имени.
pub fn exe_key(path_or_name: &str) -> String {
    let s = path_or_name.trim().trim_matches('"');
    s.rsplit(['\\', '/']).next().unwrap_or(s).to_lowercase()
}

fn parse(text: &str) -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    for l in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let k = exe_key(l);
        if !k.is_empty() && !v.contains(&k) {
            v.push(k);
        }
    }
    v
}

impl Pins {
    /// Загрузить закреплённые программы из файла (нет файла: пусто).
    pub fn new(path: Option<PathBuf>) -> Pins {
        let exes = path.as_ref().and_then(|p| std::fs::read_to_string(p).ok()).map(|t| parse(&t)).unwrap_or_default();
        Pins { path, exes, wins: Vec::new() }
    }

    fn save(&self) {
        let Some(p) = &self.path else { return };
        let mut out = String::from(HEADER);
        out.push('\n');
        for e in &self.exes {
            out.push_str(e);
            out.push('\n');
        }
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Err(e) = std::fs::write(p, out) {
            crate::log(&format!("pins: pins.txt не записался: {e}"));
        }
    }

    /// Закреплённые программы (имена exe).
    #[allow(dead_code)]
    pub fn exes(&self) -> &[String] {
        &self.exes
    }

    /// Закреплено ли окно с этим exe.
    pub fn is_pinned_as(&self, hwnd: isize, exe: &str) -> bool {
        let exe = exe_key(exe);
        // явное состояние верно, только пока у окна тот же exe (HWND мог достаться другой программе)
        if let Some(w) = self.wins.iter().find(|w| w.0 == hwnd && w.1 == exe) {
            return w.2;
        }
        !exe.is_empty() && self.exes.contains(&exe)
    }

    /// Закрепить или открепить окно. others: другие открытые сейчас окна той же программы.
    pub fn set_pinned_as(&mut self, hwnd: isize, exe: &str, on: bool, others: &[isize]) {
        let exe = exe_key(exe);
        self.wins.retain(|w| w.0 != hwnd);
        self.wins.push((hwnd, exe.clone(), on));
        if exe.is_empty() {
            return;
        }
        let known = self.exes.contains(&exe);
        if on {
            if !known {
                // соседи, которые сейчас не закреплены, такими и остаются
                for &o in others.iter().filter(|&&o| o != hwnd) {
                    if !self.wins.iter().any(|w| w.0 == o && w.1 == exe) {
                        self.wins.push((o, exe.clone(), false));
                    }
                }
                self.exes.push(exe);
                self.save();
            }
        } else if known {
            // программа помнится, пока закреплено хоть одно её открытое окно
            let any = others.iter().filter(|&&o| o != hwnd).any(|&o| self.is_pinned_as(o, &exe));
            if !any {
                self.exes.retain(|e| *e != exe);
                // явные «не закреплено» у соседей больше не нужны
                self.wins.retain(|w| w.1 != exe || w.0 == hwnd);
                self.save();
            }
        }
    }

    /// Убрать записи мёртвых окон.
    pub fn prune(&mut self, alive: &dyn Fn(isize) -> bool) {
        self.wins.retain(|w| alive(w.0));
    }
}

// ---------------- окна Windows ----------------

static PINS: Mutex<Option<Pins>> = Mutex::new(None);

#[cfg(not(test))]
fn store_path() -> Option<PathBuf> {
    std::env::var("LOCALAPPDATA").ok().map(|d| PathBuf::from(d).join("AquaShell").join("pins.txt"))
}

/// В тестах настоящий pins.txt не трогаем.
#[cfg(test)]
fn store_path() -> Option<PathBuf> {
    None
}

fn hwnd_of(h: isize) -> HWND {
    HWND(h as *mut c_void)
}

fn pid_of(h: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(h, Some(&mut pid));
    }
    pid
}

fn class_of(h: HWND) -> String {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(h, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn exe_of_pid(pid: u32) -> String {
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(h);
        if ok {
            exe_key(&String::from_utf16_lossy(&buf[..len as usize]))
        } else {
            String::new()
        }
    }
}

struct CoreFind {
    frame: u32,
    found: u32,
}

unsafe extern "system" fn find_core(h: HWND, l: LPARAM) -> BOOL {
    let ctx = &mut *(l.0 as *mut CoreFind);
    if class_of(h) == "Windows.UI.Core.CoreWindow" {
        let p = pid_of(h);
        if p != ctx.frame {
            ctx.found = p;
            return BOOL(0);
        }
    }
    BOOL(1)
}

/// PID программы окна (у UWP рамки ApplicationFrameHost: процесс дочернего CoreWindow).
fn app_pid(h: HWND) -> u32 {
    let pid = pid_of(h);
    if class_of(h) == "ApplicationFrameWindow" {
        let mut f = CoreFind { frame: pid, found: 0 };
        unsafe {
            let _ = EnumChildWindows(Some(h), Some(find_core), LPARAM(&mut f as *mut CoreFind as isize));
        }
        if f.found != 0 {
            return f.found;
        }
    }
    pid
}

thread_local! {
    /// hwnd -> (pid, exe): имя exe по PID дорогое, PID окна дешёвый
    static EXE_CACHE: std::cell::RefCell<Vec<(isize, u32, String)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Имя exe окна в нижнем регистре ("" если окна нет или процесс недоступен).
pub fn exe_of(hwnd: isize) -> String {
    let h = hwnd_of(hwnd);
    if hwnd == 0 || unsafe { !IsWindow(Some(h)).as_bool() } {
        return String::new();
    }
    let pid = pid_of(h);
    EXE_CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if let Some(e) = c.iter().find(|e| e.0 == hwnd && e.1 == pid) {
            return e.2.clone();
        }
        let exe = exe_of_pid(app_pid(h));
        c.retain(|e| e.0 != hwnd && unsafe { IsWindow(Some(hwnd_of(e.0))).as_bool() });
        c.push((hwnd, pid, exe.clone()));
        exe
    })
}

struct SameExe {
    exe: String,
    out: Vec<isize>,
}

unsafe extern "system" fn enum_same(h: HWND, l: LPARAM) -> BOOL {
    let ctx = &mut *(l.0 as *mut SameExe);
    if windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(h).as_bool() && exe_of(h.0 as isize) == ctx.exe {
        ctx.out.push(h.0 as isize);
    }
    BOOL(1)
}

/// Видимые окна верхнего уровня этой программы.
fn windows_of(exe: &str) -> Vec<isize> {
    if exe.is_empty() {
        return Vec::new();
    }
    let mut ctx = SameExe { exe: exe.to_string(), out: Vec::new() };
    unsafe {
        let _ = EnumWindows(Some(enum_same), LPARAM(&mut ctx as *mut SameExe as isize));
    }
    ctx.out
}

fn with<R>(f: impl FnOnce(&mut Pins) -> R) -> R {
    let mut g = PINS.lock().unwrap_or_else(|e| e.into_inner());
    let p = g.get_or_insert_with(|| Pins::new(store_path()));
    f(p)
}

/// Окно закреплено: AquaShell его не закрывает.
pub fn is_pinned(hwnd: isize) -> bool {
    if hwnd == 0 {
        return false;
    }
    let exe = exe_of(hwnd);
    with(|p| p.is_pinned_as(hwnd, &exe))
}

/// Закрепить (on = true) или открепить окно; программа запоминается в pins.txt.
pub fn set_pinned(hwnd: isize, on: bool) {
    if hwnd == 0 {
        return;
    }
    let exe = exe_of(hwnd);
    let others = windows_of(&exe);
    with(|p| {
        p.prune(&|h| unsafe { IsWindow(Some(hwnd_of(h))).as_bool() });
        p.set_pinned_as(hwnd, &exe, on, &others);
    });
}

/// Переключить закрепление. Возвращает новое состояние (true: закреплено).
pub fn toggle(hwnd: isize) -> bool {
    let on = !is_pinned(hwnd);
    set_pinned(hwnd, on);
    on
}

/// Закреплённые программы (имена exe в нижнем регистре), например для настроек.
#[allow(dead_code)]
pub fn pinned_exes() -> Vec<String> {
    with(|p| p.exes().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("aquashell_pins_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d.join("pins.txt")
    }

    #[test]
    fn pins_single_app_remembered() {
        let f = temp("single");
        let mut p = Pins::new(Some(f.clone()));
        assert!(!p.is_pinned_as(100, "C:\\Users\\X\\AppData\\Local\\Discord\\app-1.0.9265\\Discord.exe"));
        p.set_pinned_as(100, "C:\\Users\\X\\AppData\\Local\\Discord\\app-1.0.9265\\Discord.exe", true, &[100]);
        assert!(p.is_pinned_as(100, "discord.exe"));
        // новое окно Discord (после перезапуска) тоже закреплено, другая версия в пути не мешает
        assert!(p.is_pinned_as(555, "C:\\Users\\X\\AppData\\Local\\Discord\\app-1.0.9300\\Discord.exe"));
        // файл сохранился и читается заново
        let text = std::fs::read_to_string(&f).expect("pins.txt");
        assert!(text.starts_with('#') && text.contains("discord.exe"));
        let p2 = Pins::new(Some(f.clone()));
        assert_eq!(p2.exes(), &["discord.exe".to_string()]);
        assert!(p2.is_pinned_as(777, "discord.exe"));
        // открепили единственное окно: программа забыта
        let mut p3 = p2;
        p3.set_pinned_as(777, "discord.exe", false, &[777]);
        assert!(!p3.is_pinned_as(777, "discord.exe"));
        assert!(!p3.is_pinned_as(888, "discord.exe"));
        assert!(Pins::new(Some(f.clone())).exes().is_empty());
        let _ = std::fs::remove_dir_all(f.parent().unwrap());
    }

    #[test]
    fn pins_one_of_several_windows() {
        let mut p = Pins::new(None);
        let ya = "C:\\Program Files\\Yandex\\YandexBrowser\\Application\\browser.exe";
        // три окна Яндекса, закрепляем второе
        p.set_pinned_as(2, ya, true, &[1, 2, 3]);
        assert!(!p.is_pinned_as(1, ya) && p.is_pinned_as(2, ya) && !p.is_pinned_as(3, ya));
        // новое окно программы закреплено
        assert!(p.is_pinned_as(4, ya));
        // закрепили ещё и третье, открепили второе: программа помнится (третье закреплено)
        p.set_pinned_as(3, ya, true, &[1, 2, 3]);
        p.set_pinned_as(2, ya, false, &[1, 2, 3]);
        assert!(!p.is_pinned_as(2, ya) && p.is_pinned_as(3, ya));
        assert_eq!(p.exes().len(), 1);
        // открепили последнее: программа забыта
        p.set_pinned_as(3, ya, false, &[1, 2, 3]);
        assert!(p.exes().is_empty());
        assert!(!p.is_pinned_as(1, ya) && !p.is_pinned_as(3, ya) && !p.is_pinned_as(9, ya));
        // HWND достался другой программе: старое явное состояние не действует
        p.set_pinned_as(50, "a.exe", true, &[50]);
        assert!(!p.is_pinned_as(50, "b.exe"));
        // чистка мёртвых окон
        p.prune(&|h| h != 50);
        assert!(p.is_pinned_as(50, "a.exe"), "программа a.exe всё ещё закреплена");
    }

    #[test]
    fn pins_file_parse_and_bad_input() {
        let v = parse("# комментарий\n\nDiscord.exe\n  c:\\program files\\ayugram\\AyuGram.exe \ndiscord.exe\n");
        assert_eq!(v, vec!["discord.exe".to_string(), "ayugram.exe".to_string()]);
        let mut p = Pins::new(None);
        // окно без exe (процесс недоступен): закрепляется только в памяти
        p.set_pinned_as(10, "", true, &[]);
        assert!(p.is_pinned_as(10, "") && p.exes().is_empty());
        assert!(!p.is_pinned_as(11, ""));
        // глобальные функции на несуществующем окне ничего не ломают
        assert!(!is_pinned(0));
        set_pinned(0, true);
        assert!(!is_pinned(0x7FFF_0001));
    }
}
