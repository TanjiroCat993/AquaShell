//! Док, строка меню и меню видны на скриншотах.
//!
//! Окна жидкого стекла исключены из захвата (WDA_EXCLUDEFROMCAPTURE), иначе стекло, снимая экран
//! через Windows.Graphics.Capture, видело бы само себя. Побочный эффект: на скриншотах пользователя
//! (PrtScn, Win+Shift+S, Win+PrtScn, Alt+PrtScn, «Ножницы») дока и строки меню нет.
//!
//! Поток с низкоуровневым хуком клавиатуры ловит PrtScn (с любыми модификаторами) и Win+Shift+S.
//! Хук только кладёт сообщение в очередь своего потока и всегда зовёт CallNextHookEx. Поток по
//! сообщению: замораживает подложку стекла (dockglass::freeze_backdrop), ставит у всех наших окон
//! с исключением WDA_NONE, через ~1,5 с (для Win+Shift+S ~1,2 с, снимок замораживается в момент
//! нажатия) возвращает WDA_EXCLUDEFROMCAPTURE и ещё через 150 мс размораживает подложку.
//! Настройка shot_visible=0 в settings.txt выключает всё это (по умолчанию 1).

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_HIGHEST};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LSHIFT, VK_LWIN, VK_RSHIFT, VK_RWIN, VK_S, VK_SHIFT, VK_SNAPSHOT};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, EnumWindows, GetMessageW, GetWindowDisplayAffinity, GetWindowThreadProcessId, IsWindow, KillTimer, PeekMessageW,
    PostThreadMessageW, SetTimer, SetWindowDisplayAffinity, SetWindowsHookExW, UnhookWindowsHookEx, KBDLLHOOKSTRUCT, MSG, PM_NOREMOVE,
    WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WH_KEYBOARD_LL, WM_KEYDOWN, WM_QUIT, WM_SYSKEYDOWN, WM_TIMER, WM_USER,
};

/// Сообщение потоку хука: wParam = сколько мс держать окна видимыми.
const WM_SHOT: u32 = 0x8000 + 60;
/// PrtScn (любые модификаторы): Windows делает снимок почти сразу, держим с запасом.
const HOLD_PRTSCN_MS: usize = 1500;
/// Win+Shift+S: экран замораживается в момент нажатия, дальше выбор области идёт по готовой картинке.
const HOLD_SNIP_MS: usize = 1200;
/// После возврата исключения DWM ещё несколько кадров применяет его: подложку держим замороженной.
const SETTLE_MS: u32 = 150;

/// id потока хука (0 = не запущен)
static TID: AtomicU32 = AtomicU32::new(0);
static THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

/// Включено ли (настройка shot_visible, по умолчанию 1). Файл настроек читаем вне критичного пути
/// (при старте и после каждого снимка), а при нажатии берём готовое значение: чтение файла задержало бы переключение.
static ENABLED: AtomicBool = AtomicBool::new(true);

fn refresh_enabled() {
    ENABLED.store(crate::setting("shot_visible").map(|v| v != "0").unwrap_or(true), Ordering::Release);
}

fn key_down(vk: u16) -> bool {
    unsafe { GetAsyncKeyState(vk as i32) as u16 & 0x8000 != 0 }
}

/// Низкоуровневый хук: никакой тяжёлой работы, только PostThreadMessage, клавишу всегда отдаём дальше.
unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && lparam.0 != 0 {
        let msg = wparam.0 as u32;
        if msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN {
            let vk = (*(lparam.0 as *const KBDLLHOOKSTRUCT)).vkCode;
            let hold = if vk == VK_SNAPSHOT.0 as u32 {
                HOLD_PRTSCN_MS
            } else if vk == VK_S.0 as u32 && (key_down(VK_LWIN.0) || key_down(VK_RWIN.0)) && (key_down(VK_SHIFT.0) || key_down(VK_LSHIFT.0) || key_down(VK_RSHIFT.0)) {
                HOLD_SNIP_MS
            } else {
                0
            };
            if hold != 0 {
                let tid = TID.load(Ordering::Acquire);
                if tid != 0 {
                    let _ = PostThreadMessageW(tid, WM_SHOT, WPARAM(hold), LPARAM(0));
                }
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

struct Found {
    pid: u32,
    list: Vec<isize>,
}

unsafe extern "system" fn enum_excluded(h: HWND, l: LPARAM) -> BOOL {
    let found = &mut *(l.0 as *mut Found);
    let mut pid = 0u32;
    GetWindowThreadProcessId(h, Some(&mut pid));
    if pid == found.pid {
        let mut aff = 0u32;
        if GetWindowDisplayAffinity(h, &mut aff).is_ok() && aff == WDA_EXCLUDEFROMCAPTURE.0 {
            found.list.push(h.0 as isize);
        }
    }
    BOOL(1)
}

#[derive(PartialEq)]
enum Phase {
    Idle,
    /// окна видны захвату, подложка заморожена
    Hold,
    /// исключение возвращено, ждём, пока DWM его применит
    Settle,
}

struct State {
    phase: Phase,
    /// окна, которым мы поставили WDA_NONE
    wins: Vec<isize>,
    deadline: Instant,
    timer: usize,
}

impl State {
    fn arm(&mut self, ms: u32) {
        unsafe {
            if self.timer != 0 {
                let _ = KillTimer(None, self.timer);
            }
            self.timer = SetTimer(None, 0, ms.max(1), None);
        }
    }

    fn disarm(&mut self) {
        if self.timer != 0 {
            unsafe {
                let _ = KillTimer(None, self.timer);
            }
            self.timer = 0;
        }
    }

    /// Нажали PrtScn или Win+Shift+S.
    fn press(&mut self, hold_ms: u64) {
        if !ENABLED.load(Ordering::Acquire) {
            refresh_enabled();
            if !ENABLED.load(Ordering::Acquire) {
                return;
            }
        }
        let want = Instant::now() + Duration::from_millis(hold_ms);
        if self.phase != Phase::Hold {
            // сначала замораживаем подложку, потом открываем окна: ни один кадр со стеклом не попадёт в фон
            crate::dockglass::freeze_backdrop(true);
            let mut found = Found { pid: unsafe { GetCurrentProcessId() }, list: Vec::new() };
            unsafe {
                let _ = EnumWindows(Some(enum_excluded), LPARAM(&mut found as *mut Found as isize));
                for h in &found.list {
                    let _ = SetWindowDisplayAffinity(HWND(*h as *mut _), WDA_NONE);
                }
            }
            self.wins = found.list;
            self.phase = Phase::Hold;
            self.deadline = want;
        } else if want > self.deadline {
            // повторное нажатие (автоповтор, второй снимок подряд): продлеваем
            self.deadline = want;
        }
        let left = self.deadline.saturating_duration_since(Instant::now()).as_millis() as u32;
        self.arm(left);
    }

    fn on_timer(&mut self) {
        self.disarm();
        match self.phase {
            Phase::Hold => {
                let now = Instant::now();
                if now < self.deadline {
                    self.arm((self.deadline - now).as_millis() as u32 + 1);
                    return;
                }
                self.restore_windows();
                self.phase = Phase::Settle;
                self.arm(SETTLE_MS);
            }
            Phase::Settle => {
                crate::dockglass::freeze_backdrop(false);
                self.phase = Phase::Idle;
                refresh_enabled();
            }
            Phase::Idle => {}
        }
    }

    fn restore_windows(&mut self) {
        for h in self.wins.drain(..) {
            unsafe {
                let hwnd = HWND(h as *mut _);
                if IsWindow(Some(hwnd)).as_bool() {
                    let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
                }
            }
        }
    }

    /// Выход: вернуть всё как было.
    fn finish(&mut self) {
        self.disarm();
        if self.phase == Phase::Hold {
            self.restore_windows();
        }
        if self.phase != Phase::Idle {
            crate::dockglass::freeze_backdrop(false);
            self.phase = Phase::Idle;
        }
    }
}

fn run(ready: std::sync::mpsc::Sender<bool>) {
    unsafe {
        // очередь сообщений потока нужна до первого PostThreadMessage
        let mut m = MSG::default();
        let _ = PeekMessageW(&mut m, None, WM_USER, WM_USER, PM_NOREMOVE);
        // хук должен отвечать быстро: окна переключаем раньше, чем Windows снимет экран
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
        let hinst = GetModuleHandleW(None).ok().map(Into::into);
        let hook = match SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), hinst, 0) {
            Ok(h) => h,
            Err(e) => {
                crate::log(&format!("скриншоты: хук клавиатуры не встал: {e}"));
                let _ = ready.send(false);
                return;
            }
        };
        TID.store(GetCurrentThreadId(), Ordering::Release);
        let _ = ready.send(true);
        let mut st = State { phase: Phase::Idle, wins: Vec::new(), deadline: Instant::now(), timer: 0 };
        loop {
            let r = GetMessageW(&mut m, None, 0, 0);
            if r.0 <= 0 {
                break;
            }
            if m.message == WM_SHOT {
                st.press(m.wParam.0 as u64);
            } else if m.message == WM_TIMER && st.timer != 0 && m.wParam.0 == st.timer {
                st.on_timer();
            }
        }
        TID.store(0, Ordering::Release);
        let _ = UnhookWindowsHookEx(hook);
        st.finish();
    }
}

/// Запустить поток хука. Хук ставится всегда, а при shot_visible=0 нажатия просто игнорируются
/// (значение настройки обновляется после каждого нажатия, так что смена действует со следующего снимка).
pub fn start() {
    if TID.load(Ordering::Acquire) != 0 || THREAD.lock().map(|t| t.is_some()).unwrap_or(false) {
        return;
    }
    refresh_enabled();
    let (tx, rx) = std::sync::mpsc::channel::<bool>();
    let spawned = std::thread::Builder::new().name("shotguard".into()).spawn(move || {
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(tx))).is_err() {
            crate::log("скриншоты: паника в потоке хука");
            crate::dockglass::freeze_backdrop(false);
        }
    });
    match spawned {
        Ok(h) => {
            if let Ok(mut t) = THREAD.lock() {
                *t = Some(h);
            }
            let _ = rx.recv_timeout(Duration::from_secs(2));
        }
        Err(e) => crate::log(&format!("скриншоты: поток не запустился: {e}")),
    }
}

/// Остановить поток, снять хук, вернуть исключение из захвата.
pub fn shutdown() {
    let tid = TID.load(Ordering::Acquire);
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
    let handle = THREAD.lock().ok().and_then(|mut t| t.take());
    if let Some(h) = handle {
        // поток хука не должен держать выход дольше секунды
        let end = Instant::now() + Duration::from_secs(1);
        while !h.is_finished() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
        if h.is_finished() {
            let _ = h.join();
        }
    }
}
