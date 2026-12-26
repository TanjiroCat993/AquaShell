//! Отдельное окно обновлений. Только собственные HWND и стандартные read-only
//! контролы Windows: история релизов прокручивается, внешние строки не исполняются.
use std::cell::Cell;
use windows::core::{w, PCWSTR, Result};
use windows::Win32::Foundation::{HWND, HINSTANCE, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{GetStockObject, DEFAULT_GUI_FONT, HBRUSH, COLOR_WINDOW};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::Win32::UI::HiDpi::GetDpiForSystem;

const CLASS: PCWSTR = w!("AquaShellReleaseHistoryDialog");
const EM_SETLIMITTEXT: u32 = 0x00C5; // standard edit control message
const ACCEPT: usize = 1;
const CANCEL: usize = 2;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Choice { Accept, Dismiss, Quit }

thread_local! {
    static HARD: Cell<bool> = const { Cell::new(false) };
    static OUTCOME: Cell<Choice> = const { Cell::new(Choice::Dismiss) };
}

fn wide(text: &str) -> Vec<u16> {
    text.chars().filter(|c| *c != '\0').collect::<String>().encode_utf16().chain(Some(0)).collect()
}

fn cancelled() -> Choice {
    if HARD.get() { Choice::Quit } else { Choice::Dismiss }
}

unsafe fn close(hwnd: HWND, result: Choice) {
    OUTCOME.set(result);
    let _ = DestroyWindow(hwnd);
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let id = wp.0 & 0xffff;
            if id == ACCEPT {
                close(hwnd, Choice::Accept);
                return LRESULT(0);
            }
            if id == CANCEL {
                close(hwnd, cancelled());
                return LRESULT(0);
            }
        }
        WM_CLOSE => {
            close(hwnd, cancelled());
            return LRESULT(0);
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

/// Вызывается из отдельного потока проверки. Нет HWND_TOPMOST, блокировки
/// ввода, захвата рабочего стола или отключения окон других приложений.
/// Escape/Закрыть в обязательном режиме завершает только нашу оболочку.
pub(super) fn show(title: &str, summary: &str, history: &str, action: &str, hard: bool) -> Result<Choice> {
    unsafe {
        HARD.set(hard);
        OUTCOME.set(cancelled());
        let hinst: HINSTANCE = GetModuleHandleW(None)?.into();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            lpszClassName: CLASS,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hbrBackground: HBRUSH((COLOR_WINDOW.0 as usize + 1) as *mut _),
            ..Default::default()
        };
        // Повторные запросы регистрируют класс повторно безопасно: предыдущий
        // экземпляр уже освобождён, а WNDCLASS относится к тому же модулю.
        let _ = RegisterClassW(&wc);
        let mut work = RECT::default();
        SystemParametersInfoW(SPI_GETWORKAREA, 0, Some((&mut work as *mut RECT).cast()), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0))?;
        let dpi = GetDpiForSystem().max(96);
        let px = |n: i32| (n * dpi as i32 / 96).max(1);
        let width = px(620).min(work.right - work.left - px(16)).max(px(330));
        let height = px(500).min(work.bottom - work.top - px(16)).max(px(250));
        let name = wide(title);
        let hwnd = CreateWindowExW(
            WS_EX_CONTROLPARENT | WS_EX_APPWINDOW, CLASS, PCWSTR(name.as_ptr()),
            WS_CAPTION | WS_SYSMENU,
            work.left + (work.right-work.left-width)/2,
            work.top + (work.bottom-work.top-height)/2,
            width, height, None, None, Some(hinst), None,
        )?;
        let result = (|| {
            let mut client = RECT::default();
            GetClientRect(hwnd, &mut client)?;
            let w = client.right;
            let h = client.bottom;
            let pad = px(16);
            let font = GetStockObject(DEFAULT_GUI_FONT);
            let child = |class: PCWSTR, text: &str, ex: WINDOW_EX_STYLE, style: WINDOW_STYLE, x: i32, y: i32, cw: i32, ch: i32, id: usize| -> Result<HWND> {
                let text = wide(text);
                let c = CreateWindowExW(ex, class, PCWSTR(text.as_ptr()), style | WS_CHILD | WS_VISIBLE,
                    x, y, cw, ch, Some(hwnd), Some(HMENU(id as *mut _)), Some(hinst), None)?;
                let _ = SendMessageW(c, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
                Ok(c)
            };
            let bh = px(34);
            let bottom = h - pad - bh;
            let label_h = px(20);
            let summary_h = px(54);
            let history_y = pad + summary_h + px(26);
            child(w!("STATIC"), summary, WINDOW_EX_STYLE(0), WINDOW_STYLE(0), pad, pad,
                w - pad*2, summary_h, 0)?;
            child(w!("STATIC"), "Изменения во всех пропущенных версиях", WINDOW_EX_STYLE(0),
                WINDOW_STYLE(0), pad, pad+summary_h+px(5), w-pad*2, label_h, 0)?;
            // EDIT без rich-text/auto-links; текст можно выделять и копировать.
            let edit = child(w!("EDIT"), "", WS_EX_CLIENTEDGE,
                WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE(ES_MULTILINE as u32 | ES_READONLY as u32 | ES_AUTOVSCROLL as u32 | ES_NOHIDESEL as u32),
                pad, history_y, w-pad*2, (bottom-px(12)-history_y).max(px(30)), 3)?;
            let _ = SendMessageW(edit, EM_SETLIMITTEXT, Some(WPARAM(0x7fff_ffff)), None);
            let content = wide(history);
            SetWindowTextW(edit, PCWSTR(content.as_ptr()))?;
            let button_w = px(156).min((w-pad*3)/2);
            let cancel = child(w!("BUTTON"), if hard { "Выйти из AquaShell" } else { "Позже" },
                WINDOW_EX_STYLE(0), WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
                w-pad-button_w*2-px(8), bottom, button_w, bh, CANCEL)?;
            child(w!("BUTTON"), action, WINDOW_EX_STYLE(0), WS_TABSTOP | WINDOW_STYLE(BS_DEFPUSHBUTTON as u32),
                w-pad-button_w, bottom, button_w, bh, ACCEPT)?;
            let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
            // STARTUPINFO can override the first ShowWindow call; show only this own HWND.
            SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_SHOWWINDOW)?;
            let _ = SetForegroundWindow(hwnd);
            let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(Some(cancel));
            let mut msg = MSG::default();
            loop {
                let r = GetMessageW(&mut msg, None, 0, 0).0;
                if r <= 0 { break; }
                if msg.message == WM_KEYDOWN && msg.wParam.0 == 27 {
                    close(hwnd, cancelled());
                    continue;
                }
                if !IsDialogMessageW(hwnd, &msg).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            Ok(OUTCOME.get())
        })();
        if IsWindow(Some(hwnd)).as_bool() { let _ = DestroyWindow(hwnd); }
        result
    }
}
