//! Значки области уведомлений (трея) при спрятанной панели задач.
//! На этой системе трей классический: значки лежат кнопками в ToolbarWindow32 внутри TrayNotifyWnd
//! (и в NotifyIconOverflowWindow, если включено скрытие значков). Данные кнопок живут в памяти
//! Проводника, поэтому читаем их через общий буфер (VirtualAllocEx + TB_GETBUTTON/TB_GETBUTTONTEXTW
//! + ReadProcessMemory). У каждой кнопки есть TRAYDATA: окно программы, uID, сообщение обратного
//! вызова и HICON (дескрипторы значков общие для всех процессов, их можно рисовать у себя).
//! Клик пересылается самому тулбару Проводника (WM_xBUTTONDOWN/UP в точке кнопки): Проводник сам
//! шлёт программе правильное сообщение для её версии NOTIFYICON и разрешает ей выйти на передний план.

use std::ffi::c_void;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows::Win32::System::Memory::{VirtualAllocEx, VirtualFreeEx, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE};
use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_OPERATION, PROCESS_VM_READ, PROCESS_VM_WRITE};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, SetCursorPos, 
    AllowSetForegroundWindow, FindWindowExW, FindWindowW, GetWindowThreadProcessId, IsWindow, PostMessageW, SendMessageTimeoutW, HICON,
    SMTO_ABORTIFHUNG, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_RBUTTONDOWN, WM_RBUTTONUP,
};

const TB_GETBUTTON: u32 = 0x0400 + 23;
const TB_BUTTONCOUNT: u32 = 0x0400 + 24;
const TB_GETITEMRECT: u32 = 0x0400 + 29;
const TB_GETBUTTONTEXTW: u32 = 0x0400 + 75;
const TB_HIDEBUTTON: u32 = 0x0400 + 4;
const TBSTATE_HIDDEN: u8 = 0x08;

/// TBBUTTON для 64-битного Проводника.
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct TbButton {
    i_bitmap: i32,
    id_command: i32,
    fs_state: u8,
    fs_style: u8,
    reserved: [u8; 6],
    dw_data: u64,
    i_string: i64,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct TrayData {
    hwnd: u64,
    uid: u32,
    callback: u32,
    reserved: [u32; 2],
    hicon: u64,
}

/// Один значок трея.
#[derive(Clone, Debug, PartialEq)]
pub struct TrayIcon {
    /// тулбар Проводника, в котором лежит кнопка
    pub toolbar: isize,
    /// номер кнопки в тулбаре
    pub index: i32,
    /// окно программы-владельца
    pub owner: isize,
    pub uid: u32,
    pub hicon: isize,
    /// подсказка (обычно имя программы и состояние)
    pub tip: String,
    /// середина кнопки в координатах тулбара
    pub center: (i32, i32),
    /// Проводник прячет кнопку (значок убран в скрытые)
    pub hidden: bool,
    /// сообщение обратного вызова программы
    pub callback: u32,
    /// idCommand кнопки (для TB_HIDEBUTTON)
    pub id: i32,
    /// имя программы-владельца
    pub name: String,
}

/// Тулбары трея: видимая часть у часов и окно скрытых значков.
fn toolbars() -> Vec<HWND> {
    let mut v = Vec::new();
    unsafe {
        if let Ok(tray) = FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null()) {
            if let Ok(notify) = FindWindowExW(Some(tray), None, w!("TrayNotifyWnd"), PCWSTR::null()) {
                if let Ok(pager) = FindWindowExW(Some(notify), None, w!("SysPager"), PCWSTR::null()) {
                    if let Ok(tb) = FindWindowExW(Some(pager), None, w!("ToolbarWindow32"), PCWSTR::null()) {
                        v.push(tb);
                    }
                }
                if v.is_empty() {
                    if let Ok(tb) = FindWindowExW(Some(notify), None, w!("ToolbarWindow32"), PCWSTR::null()) {
                        v.push(tb);
                    }
                }
            }
        }
        if let Ok(ov) = FindWindowW(w!("NotifyIconOverflowWindow"), PCWSTR::null()) {
            if let Ok(tb) = FindWindowExW(Some(ov), None, w!("ToolbarWindow32"), PCWSTR::null()) {
                v.push(tb);
            }
        }
    }
    v
}

fn send(h: HWND, msg: u32, wp: usize, lp: isize) -> Option<usize> {
    let mut out = 0usize;
    let r = unsafe { SendMessageTimeoutW(h, msg, WPARAM(wp), LPARAM(lp), SMTO_ABORTIFHUNG, 300, Some(&mut out)) };
    (r.0 != 0).then_some(out)
}

/// Буфер в памяти Проводника.
struct Remote {
    proc: HANDLE,
    buf: *mut c_void,
}

impl Remote {
    fn new(tb: HWND, size: usize) -> Option<Remote> {
        unsafe {
            let mut pid = 0u32;
            GetWindowThreadProcessId(tb, Some(&mut pid));
            if pid == 0 {
                return None;
            }
            let proc = OpenProcess(PROCESS_VM_OPERATION | PROCESS_VM_READ | PROCESS_VM_WRITE | PROCESS_QUERY_INFORMATION, false, pid).ok()?;
            let buf = VirtualAllocEx(proc, None, size, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
            if buf.is_null() {
                let _ = CloseHandle(proc);
                return None;
            }
            Some(Remote { proc, buf })
        }
    }

    fn read<T: Copy + Default>(&self, at: u64) -> Option<T> {
        let mut v = T::default();
        let mut n = 0usize;
        unsafe { ReadProcessMemory(self.proc, at as *const c_void, &mut v as *mut T as *mut c_void, std::mem::size_of::<T>(), Some(&mut n)).ok()? };
        (n == std::mem::size_of::<T>()).then_some(v)
    }

    fn read_wide_at(&self, at: u64, chars: usize) -> String {
        let mut v = vec![0u16; chars];
        let mut n = 0usize;
        if unsafe { ReadProcessMemory(self.proc, at as *const c_void, v.as_mut_ptr() as *mut c_void, chars * 2, Some(&mut n)) }.is_err() && n == 0 {
            return String::new();
        }
        let got = (n / 2).min(chars);
        let end = v[..got].iter().position(|c| *c == 0).unwrap_or(got);
        String::from_utf16_lossy(&v[..end])
    }

    fn read_wide(&self, chars: usize) -> String {
        let mut v = vec![0u16; chars];
        let mut n = 0usize;
        if unsafe { ReadProcessMemory(self.proc, self.buf, v.as_mut_ptr() as *mut c_void, chars * 2, Some(&mut n)) }.is_err() {
            return String::new();
        }
        let end = v.iter().position(|c| *c == 0).unwrap_or(v.len());
        String::from_utf16_lossy(&v[..end])
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        unsafe {
            let _ = VirtualFreeEx(self.proc, self.buf, 0, MEM_RELEASE);
            let _ = CloseHandle(self.proc);
        }
    }
}

/// Все видимые значки трея (по порядку: сначала у часов, потом скрытые).
pub fn icons() -> Vec<TrayIcon> {
    let mut out = Vec::new();
    for tb in toolbars() {
        let Some(count) = send(tb, TB_BUTTONCOUNT, 0, 0) else { continue };
        let Some(rem) = Remote::new(tb, 4096) else { continue };
        let at = rem.buf as u64;
        for i in 0..count.min(128) as i32 {
            if send(tb, TB_GETBUTTON, i as usize, at as isize) != Some(1) {
                continue;
            }
            let Some(b) = rem.read::<TbButton>(at) else { continue };
            // скрытые кнопки: значки, которые Проводник убрал в «скрытые» (окна переполнения нет),
            // а ещё мёртвые записи. Живой значок узнаём по окну владельца и картинке.
            if b.dw_data == 0 {
                continue;
            }
            let hidden = b.fs_state & TBSTATE_HIDDEN != 0;
            let Some(td) = rem.read::<TrayData>(b.dw_data) else { continue };
            if td.hwnd == 0 || td.hicon == 0 || !unsafe { IsWindow(Some(HWND(td.hwnd as *mut c_void))).as_bool() } {
                continue;
            }
            // подсказку Проводник хранит у себя: iString указывает на строку в его памяти
            let mut tip = match send(tb, TB_GETBUTTONTEXTW, b.id_command as usize, at as isize) {
                Some(n) if n > 0 && n < 1000 => rem.read_wide(n.min(1000)),
                _ => String::new(),
            };
            if tip.is_empty() && b.i_string > 0x10000 {
                tip = rem.read_wide_at(b.i_string as u64, 256);
            }
            let center = if send(tb, TB_GETITEMRECT, i as usize, at as isize) == Some(1) {
                rem.read::<RECT>(at).map(|r| ((r.left + r.right) / 2, (r.top + r.bottom) / 2)).unwrap_or((8, 8))
            } else {
                (8, 8)
            };
            out.push(TrayIcon { toolbar: tb.0 as isize, index: i, owner: td.hwnd as isize, uid: td.uid, hicon: td.hicon as isize, tip, center, hidden, callback: td.callback, id: b.id_command, name: owner_name(td.hwnd as isize) });
        }
    }
    out
}

/// Картинка значка (премультиплицированная BGRA).
pub fn image(icon: &TrayIcon) -> Option<crate::icons::Icon> {
    if icon.hicon == 0 {
        return None;
    }
    crate::icons::hicon_to_icon(HICON(icon.hicon as *mut c_void))
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Click {
    Left,
    Right,
    Double,
}

/// Щёлкнуть по значку так, будто щёлкнули по нему на панели задач.
/// at: где стоит курсор (программы показывают своё меню у курсора).
pub fn click(icon: &TrayIcon, how: Click) {
    let tb = HWND(icon.toolbar as *mut c_void);
    unsafe {
        if !IsWindow(Some(tb)).as_bool() {
            return;
        }
        // меню и окна программы должны выйти на передний план
        let mut pid = 0u32;
        GetWindowThreadProcessId(HWND(icon.owner as *mut c_void), Some(&mut pid));
        if pid != 0 {
            let _ = AllowSetForegroundWindow(pid);
        }
        // Скрытую кнопку Проводник не находит по точке: на время клика открываем её в тулбаре
        // (сама панель задач невидима, так что глазу это не видно) и берём её настоящее место.
        let mut center = icon.center;
        if icon.hidden {
            let _ = send(tb, TB_HIDEBUTTON, icon.id as usize, 0);
            if let Some(rem) = Remote::new(tb, 64) {
                let at = rem.buf as u64;
                if let Some(idx) = index_of(tb, &rem, icon.id) {
                    if send(tb, TB_GETITEMRECT, idx as usize, at as isize) == Some(1) {
                        if let Some(r) = rem.read::<RECT>(at) {
                            center = ((r.left + r.right) / 2, (r.top + r.bottom) / 2);
                        }
                    }
                }
            }
        }
        let lp = LPARAM(((center.1 as isize & 0xFFFF) << 16) | (center.0 as isize & 0xFFFF));
        // Тулбар сверяет отпускание кнопки с позицией курсора в сообщении (её Windows запоминает при
        // отправке). На миг ставим курсор на место кнопки в невидимой панели и сразу возвращаем.
        let mut saved = POINT::default();
        let _ = GetCursorPos(&mut saved);
        let mut at = POINT { x: center.0, y: center.1 };
        let _ = ClientToScreen(tb, &mut at);
        let _ = SetCursorPos(at.x, at.y);
        let _ = PostMessageW(Some(tb), WM_MOUSEMOVE, WPARAM(0), lp);
        match how {
            Click::Left => {
                let _ = PostMessageW(Some(tb), WM_LBUTTONDOWN, WPARAM(1), lp);
                let _ = PostMessageW(Some(tb), WM_LBUTTONUP, WPARAM(0), lp);
            }
            Click::Double => {
                let _ = PostMessageW(Some(tb), WM_LBUTTONDOWN, WPARAM(1), lp);
                let _ = PostMessageW(Some(tb), WM_LBUTTONUP, WPARAM(0), lp);
                let _ = PostMessageW(Some(tb), WM_LBUTTONDBLCLK, WPARAM(1), lp);
                let _ = PostMessageW(Some(tb), WM_LBUTTONUP, WPARAM(0), lp);
            }
            Click::Right => {
                let _ = PostMessageW(Some(tb), WM_RBUTTONDOWN, WPARAM(2), lp);
                let _ = PostMessageW(Some(tb), WM_RBUTTONUP, WPARAM(0), lp);
            }
        }
        let _ = SetCursorPos(saved.x, saved.y);
        crate::log(&format!("трей: клик {:?} по «{}» (кнопка {}, {}, точка {:?})", how, icon.name, icon.id, if icon.hidden { "скрытая" } else { "видимая" }, center));
        if icon.hidden {
            // спрятать обратно, когда Проводник обработает клик
            let (tbv, id) = (icon.toolbar, icon.id);
            let _ = std::thread::Builder::new().name("tray-rehide".into()).spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(600));
                let _ = send(HWND(tbv as *mut c_void), TB_HIDEBUTTON, id as usize, 1);
            });
        }
    }
}

/// Номер кнопки по idCommand (после открытия скрытой кнопки номера не меняются, но проверим).
fn index_of(tb: HWND, rem: &Remote, id: i32) -> Option<i32> {
    let count = send(tb, TB_BUTTONCOUNT, 0, 0)?;
    let at = rem.buf as u64;
    (0..count.min(128) as i32).find(|&i| send(tb, TB_GETBUTTON, i as usize, at as isize) == Some(1) && rem.read::<TbButton>(at).is_some_and(|b| b.id_command == id))
}

/// Имя программы по окну значка: описание exe («Discord», «Happ») или имя файла.
fn owner_name(owner: isize) -> String {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(HWND(owner as *mut c_void), Some(&mut pid)) };
    let exe = crate::winlist::exe_of_pid(pid);
    if exe.is_empty() {
        return String::new();
    }
    let n = crate::icons::display_name(&exe);
    if n.is_empty() { exe.rsplit('\\').next().unwrap_or("").trim_end_matches(".exe").to_string() } else { n }
}

/// Для отладки: список значков в лог (запуск aqua_shell.exe --tray-probe).
pub fn probe() {
    for i in icons() {
        let img = image(&i).map(|ic| format!("{}x{}", ic.w, ic.h)).unwrap_or_else(|| "нет".into());
        crate::log(&format!("трей: [{}]{} «{}» «{}» окно {:#x} uid {} cb {:#x} значок {} в точке {:?}", i.index, if i.hidden { " скрыт" } else { "" }, i.name, i.tip.replace('\n', " / "), i.owner, i.uid, i.callback, img, i.center));
    }
    let _ = POINT::default();
}
