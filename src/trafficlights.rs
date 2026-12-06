//! Светофоры поверх заголовка активного окна. Вся работа идёт в потоке интерфейса.

use std::cell::{Cell, RefCell};
use std::mem::{replace, size_of};

use windows::core::{w, Error, Result, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    IsWindowEnabled, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows::Win32::UI::Shell::{SHQueryUserNotificationState, QUNS_RUNNING_D3D_FULL_SCREEN};
use windows::Win32::UI::WindowsAndMessaging::*;

const CLASS: PCWSTR = w!("AquaShellTrafficLights");
const WM_WAKE: u32 = WM_APP + 1;
const WM_MOUSELEAVE: u32 = 0x02A3;
const STATE_SYSTEM_INVISIBLE: u32 = 0x8000;
const STATE_SYSTEM_OFFSCREEN: u32 = 0x10000;

const DIAMETER: i32 = 12;
const STEP: i32 = DIAMETER + 8;
const COLORS: [u32; 3] = [0xFF5F57, 0xFEBC2E, 0x28C840];
const WIDTH: i32 = STEP * (COLORS.len() as i32 - 1) + DIAMETER;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Button {
    Close,
    Minimize,
    Zoom,
}

const BUTTONS: [Button; 3] = [Button::Close, Button::Minimize, Button::Zoom];

#[derive(Clone, Copy, PartialEq, Eq)]
struct View {
    target: HWND,
    origin: POINT,
}

struct Hook(HWINEVENTHOOK);

impl Hook {
    unsafe fn new(first: u32, last: u32, thread: u32) -> Result<Self> {
        let hook = SetWinEventHook(
            first, last, None, Some(on_event), 0, thread, WINEVENT_OUTOFCONTEXT,
        );
        if hook.is_invalid() {
            return Err(Error::from_thread());
        }
        Ok(Self(hook))
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        unsafe { UnhookWinEvent(self.0) };
    }
}

struct Overlay {
    hwnd: HWND,
    _foreground_hook: Hook,
    target_hooks: Option<[Hook; 3]>,
    watched: HWND,
    watched_thread: u32,
    dragging: bool,
    pending: bool,
    layout_dirty: bool,
    shown: Option<View>,
    hovered: bool,
    pressed: Option<Button>,
    painted_hover: Option<bool>,
}

thread_local! {
    static INSTANCE: Cell<Option<HINSTANCE>> = const { Cell::new(None) };
    static OVERLAY: RefCell<Option<Overlay>> = const { RefCell::new(None) };
}

// За пределами замыкания можно вызывать Win32 с повторным входом в обработчик окна.
fn with_overlay<T>(f: impl FnOnce(&mut Overlay) -> T) -> Option<T> {
    OVERLAY.with(|cell| cell.borrow_mut().as_mut().map(f))
}

fn queue_frame(layout: bool) {
    let wake = with_overlay(|overlay| {
        overlay.layout_dirty |= layout;
        (!replace(&mut overlay.pending, true)).then_some(overlay.hwnd)
    })
    .flatten();
    if let Some(hwnd) = wake {
        // Будим GetMessageW, даже если уведомление WinEvent пришло в его внутреннем цикле.
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_WAKE, WPARAM(0), LPARAM(0));
        }
    }
}

unsafe extern "system" fn on_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object: i32,
    child: i32,
    thread: u32,
    _time: u32,
) {
    if event == EVENT_SYSTEM_FOREGROUND {
        with_overlay(|overlay| overlay.pressed = None);
        queue_frame(true);
        return;
    }
    if object != OBJID_WINDOW.0 || child != CHILDID_SELF as i32 {
        return;
    }
    let changed = with_overlay(|overlay| {
        if hwnd != overlay.watched || thread != overlay.watched_thread {
            return false;
        }
        match event {
            EVENT_SYSTEM_MOVESIZESTART => {
                overlay.dragging = true;
                overlay.pressed = None;
                true
            }
            EVENT_SYSTEM_MOVESIZEEND => {
                overlay.dragging = false;
                true
            }
            EVENT_OBJECT_LOCATIONCHANGE => !overlay.dragging,
            EVENT_OBJECT_DESTROY | EVENT_OBJECT_HIDE | EVENT_SYSTEM_MINIMIZESTART => {
                overlay.pressed = None;
                true
            }
            EVENT_OBJECT_SHOW | EVENT_OBJECT_STATECHANGE | EVENT_SYSTEM_MINIMIZEEND => true,
            _ => false,
        }
    });
    if changed == Some(true) {
        queue_frame(true);
    }
}

unsafe fn watch_target(target: HWND, thread: u32) -> bool {
    let (changed, old_hooks) = with_overlay(|overlay| {
        let changed = overlay.watched != target || overlay.watched_thread != thread;
        if changed {
            overlay.watched = target;
            overlay.dragging = false;
            overlay.pressed = None;
        }
        let old_hooks = if replace(&mut overlay.watched_thread, thread) != thread {
            overlay.target_hooks.take()
        } else {
            None
        };
        (changed, old_hooks)
    })
    .unwrap_or_default();
    drop(old_hooks);

    if changed && thread != 0 && with_overlay(|overlay| overlay.target_hooks.is_none()) == Some(true) {
        let hooks = (|| -> Result<_> {
            Ok([
                Hook::new(EVENT_OBJECT_DESTROY, EVENT_OBJECT_LOCATIONCHANGE, thread)?,
                Hook::new(EVENT_SYSTEM_MOVESIZESTART, EVENT_SYSTEM_MOVESIZEEND, thread)?,
                Hook::new(EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND, thread)?,
            ])
        })();
        match hooks {
            Ok(hooks) => {
                with_overlay(|overlay| overlay.target_hooks = Some(hooks));
            }
            Err(err) => crate::log(&format!("Не удалось отследить активное окно для светофоров ({err})")),
        }
    }
    with_overlay(|overlay| overlay.target_hooks.is_some() && !overlay.dragging) == Some(true)
}

fn covers(rect: RECT, area: RECT, margin: i32) -> bool {
    rect.left <= area.left + margin
        && rect.top <= area.top + margin
        && rect.right >= area.right - margin
        && rect.bottom >= area.bottom - margin
}

unsafe fn foreground_view() -> Option<View> {
    let target = GetForegroundWindow();
    let mut pid = 0;
    let mut thread = if target.0.is_null() {
        0
    } else {
        GetWindowThreadProcessId(target, Some(&mut pid))
    };
    if pid == GetCurrentProcessId() {
        thread = 0;
    }
    if !watch_target(target, thread)
        || !IsWindowVisible(target).as_bool()
        || !IsWindowEnabled(target).as_bool()
        || IsIconic(target).as_bool()
        || target == GetDesktopWindow()
        || target == GetShellWindow()
    {
        return None;
    }

    let style = WINDOW_STYLE(GetWindowLongW(target, GWL_STYLE) as u32);
    if !style.contains(WS_CAPTION) {
        return None;
    }

    let mut gui = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    GetGUIThreadInfo(thread, &mut gui).ok()?;
    if gui.flags.contains(GUI_INMOVESIZE) {
        return None;
    }

    let mut cloaked = 0u32;
    DwmGetWindowAttribute(
        target,
        DWMWA_CLOAKED,
        (&mut cloaked as *mut u32).cast(),
        size_of::<u32>() as u32,
    )
    .ok()?;
    if cloaked != 0 {
        return None;
    }
    let mut bounds = RECT::default();
    DwmGetWindowAttribute(
        target,
        DWMWA_EXTENDED_FRAME_BOUNDS,
        (&mut bounds as *mut RECT).cast(),
        size_of::<RECT>() as u32,
    )
    .ok()?;
    let mut monitor = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !GetMonitorInfoW(MonitorFromWindow(target, MONITOR_DEFAULTTONEAREST), &mut monitor).as_bool() {
        return None;
    }
    let zoomed = IsZoomed(target).as_bool();
    // На мониторе без панели задач рабочая область может совпадать с экраном.
    if covers(bounds, monitor.rcMonitor, 2)
        && (!zoomed || !covers(monitor.rcWork, monitor.rcMonitor, 2))
    {
        return None;
    }

    let mut class = [0u16; 128];
    let length = GetClassNameW(target, &mut class).max(0) as usize;
    let class_is = |name: &str| class[..length].iter().copied().eq(name.encode_utf16());
    if [
        "Progman", "WorkerW", "Shell_TrayWnd", "Shell_SecondaryTrayWnd", "MultitaskingViewFrame",
    ]
    .into_iter()
    .any(class_is)
    {
        return None;
    }
    // У развёрнутых оконных игр нет общего Win32-признака. Учитываем классы известных движков и игр.
    if (zoomed || covers(bounds, monitor.rcWork, 2))
        && [
            "UnityWndClass", "UnrealWindow", "SDL_app", "GLFW30", "Valve001", "WINDOWSCLIENT", "Roblox",
        ]
        .into_iter()
        .any(class_is)
    {
        return None;
    }
    if SHQueryUserNotificationState().is_ok_and(|state| state == QUNS_RUNNING_D3D_FULL_SCREEN) {
        return None;
    }

    let mut title = TITLEBARINFO {
        cbSize: size_of::<TITLEBARINFO>() as u32,
        ..Default::default()
    };
    GetTitleBarInfo(target, &mut title).ok()?;
    if title.rgstate[0] & (STATE_SYSTEM_INVISIBLE | STATE_SYSTEM_OFFSCREEN) != 0 {
        return None;
    }
    let top = title.rcTitleBar.top.max(bounds.top);
    let bottom = title.rcTitleBar.bottom.min(bounds.bottom);
    // Начало текста заголовка, правее штатной иконки системного меню.
    let left = (bounds.left + 8).max(title.rcTitleBar.left + 4);
    if bottom - top < DIAMETER || left + WIDTH > title.rcTitleBar.right.min(bounds.right) {
        return None;
    }
    let origin = POINT {
        x: left,
        y: top + (bottom - top - DIAMETER) / 2,
    };
    let group = RECT {
        left,
        top: origin.y,
        right: left + WIDTH,
        bottom: origin.y + DIAMETER,
    };
    let group_monitor = MonitorFromRect(&group, MONITOR_DEFAULTTONULL);
    if !GetMonitorInfoW(group_monitor, &mut monitor).as_bool() || !covers(monitor.rcMonitor, group, 0) {
        return None;
    }
    (target == GetForegroundWindow()).then_some(View { target, origin })
}

fn pixel_distance(x: i32, y: i32, index: usize) -> (f32, f32) {
    let radius = DIAMETER as f32 / 2.0;
    (
        x as f32 + 0.5 - index as f32 * STEP as f32 - radius,
        y as f32 + 0.5 - radius,
    )
}

fn button_at(pos: LPARAM) -> Option<Button> {
    let x = pos.0 as i16 as i32;
    let y = (pos.0 >> 16) as i16 as i32;
    BUTTONS.into_iter().enumerate().find_map(|(index, button)| {
        let (dx, dy) = pixel_distance(x, y, index);
        (dx.hypot(dy) < DIAMETER as f32 / 2.0 + 0.5).then_some(button)
    })
}

// Расстояние до отрезка с округлёнными концами, параллельного выбранной оси.
fn stroke(along: f32, across: f32, half_length: f32) -> f32 {
    (1.15 - (along.abs() - half_length).max(0.0).hypot(across)).clamp(0.0, 1.0)
}

fn paint(pixels: &mut [u32], hovered: bool) {
    pixels.fill(0);
    for (index, (button, color)) in BUTTONS.into_iter().zip(COLORS).enumerate() {
        let start = index as i32 * STEP;
        for y in 0..DIAMETER {
            for x in start..start + DIAMETER {
                let (dx, dy) = pixel_distance(x, y, index);
                let alpha = (DIAMETER as f32 / 2.0 + 0.5 - dx.hypot(dy)).clamp(0.0, 1.0);
                let glyph = if !hovered {
                    0.0
                } else {
                    match button {
                        Button::Close => {
                            let raised = (dx + dy) * std::f32::consts::FRAC_1_SQRT_2;
                            let lowered = (dx - dy) * std::f32::consts::FRAC_1_SQRT_2;
                            stroke(raised, lowered, 2.6).max(stroke(lowered, raised, 2.6))
                        }
                        Button::Minimize => stroke(dx, dy, 2.7),
                        Button::Zoom => stroke(dx, dy, 2.7).max(stroke(dy, dx, 2.7)),
                    }
                };
                let channel = |shift: u32| {
                    let base = ((color >> shift) & 0xFF) as f32;
                    (base * alpha * (1.0 - 0.85 * glyph)).round() as u32
                };
                pixels[(y * WIDTH + x) as usize] = ((255.0 * alpha).round() as u32) << 24
                    | channel(16) << 16
                    | channel(8) << 8
                    | channel(0);
            }
        }
    }
}

unsafe fn upload(hwnd: HWND, origin: POINT, hovered: bool) -> Result<()> {
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: WIDTH,
            biHeight: -DIAMETER,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let dc = CreateCompatibleDC(None);
    if dc.is_invalid() {
        return Err(Error::from_thread());
    }
    let result = (|| {
        let mut bits = std::ptr::null_mut();
        let bitmap = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
        let previous = SelectObject(dc, bitmap.into());
        let result = if previous.is_invalid() || bits.is_null() {
            Err(Error::from_thread())
        } else {
            let pixels = std::slice::from_raw_parts_mut(bits.cast::<u32>(), (WIDTH * DIAMETER) as usize);
            paint(pixels, hovered);
            let size = SIZE { cx: WIDTH, cy: DIAMETER };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            UpdateLayeredWindow(
                hwnd, None, Some(&origin), Some(&size), Some(dc), Some(&POINT::default()),
                COLORREF(0), Some(&blend), ULW_ALPHA,
            )
        };
        if !previous.is_invalid() {
            SelectObject(dc, previous);
        }
        let _ = DeleteObject(bitmap.into());
        result
    })();
    let _ = DeleteDC(dc);
    result
}

unsafe fn hide(hwnd: HWND) {
    let visible = with_overlay(|overlay| {
        overlay.hovered = false;
        overlay.pressed = None;
        overlay.shown.take().is_some()
    });
    if visible == Some(true) {
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}

pub fn wants_frames() -> bool {
    with_overlay(|overlay| overlay.pending) == Some(true)
}

pub fn frame() {
    let update = with_overlay(|overlay| {
        replace(&mut overlay.pending, false).then(|| {
            (
                overlay.hwnd,
                replace(&mut overlay.layout_dirty, false),
                overlay.shown,
                overlay.painted_hover,
            )
        })
    })
    .flatten();
    let Some((hwnd, layout_dirty, shown, painted_hover)) = update else {
        return;
    };
    unsafe {
        let view = if layout_dirty { foreground_view() } else { shown };
        let Some(view) = view else {
            hide(hwnd);
            return;
        };
        let moved = shown != Some(view);
        let hovered = with_overlay(|overlay| {
            if moved {
                overlay.pressed = None;
                if shown.map(|previous| previous.origin) != Some(view.origin) {
                    overlay.hovered = false;
                }
            }
            overlay.hovered
        })
        .unwrap_or(false);
        if painted_hover != Some(hovered) && upload(hwnd, view.origin, hovered).is_err() {
            with_overlay(|overlay| overlay.painted_hover = None);
            hide(hwnd);
            return;
        }
        with_overlay(|overlay| overlay.painted_hover = Some(hovered));
        if moved
            && SetWindowPos(
                hwnd, Some(HWND_TOPMOST), view.origin.x, view.origin.y, 0, 0,
                SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
            )
            .is_err()
        {
            hide(hwnd);
            return;
        }
        with_overlay(|overlay| overlay.shown = Some(view));
    }
}

unsafe fn run_button(target: HWND, button: Button) {
    if target != GetForegroundWindow()
        || !IsWindowEnabled(target).as_bool()
        || IsIconic(target).as_bool()
    {
        return;
    }
    match button {
        Button::Close => crate::winlist::close(target.0 as isize),
        Button::Minimize => crate::winlist::minimize(target.0 as isize),
        Button::Zoom => {
            let cmd = if IsZoomed(target).as_bool() {
                SW_RESTORE
            } else {
                SW_MAXIMIZE
            };
            let _ = ShowWindowAsync(target, cmd);
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_WAKE => {}
        WM_DISPLAYCHANGE | WM_SETTINGCHANGE | WM_DPICHANGED | WM_THEMECHANGED => queue_frame(true),
        WM_MOUSEMOVE => {
            let entered = with_overlay(|overlay| overlay.shown.is_some() && !overlay.hovered);
            if entered == Some(true) {
                let mut event = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                if TrackMouseEvent(&mut event).is_ok() {
                    with_overlay(|overlay| overlay.hovered = true);
                    queue_frame(false);
                }
            }
        }
        WM_MOUSELEAVE => {
            let hovered = with_overlay(|overlay| {
                overlay.pressed = None;
                replace(&mut overlay.hovered, false)
            });
            if hovered == Some(true) {
                queue_frame(false);
            }
        }
        WM_CANCELMODE => {
            with_overlay(|overlay| overlay.pressed = None);
        }
        WM_LBUTTONDOWN => {
            with_overlay(|overlay| {
                overlay.pressed = if overlay.shown.is_some() && !overlay.dragging {
                    button_at(lp)
                } else {
                    None
                };
            });
        }
        WM_LBUTTONUP => {
            let action = with_overlay(|overlay| {
                let button = overlay.pressed.take()?;
                let target = overlay.shown?.target;
                (!overlay.dragging && button_at(lp) == Some(button)).then_some((target, button))
            })
            .flatten();
            if let Some((target, button)) = action {
                run_button(target, button);
            }
        }
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    LRESULT(0)
}

unsafe fn create_overlay(hinst: HINSTANCE) -> Result<Overlay> {
    let class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wndproc),
        hInstance: hinst,
        hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
        lpszClassName: CLASS,
        ..Default::default()
    };
    if RegisterClassExW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
        return Err(Error::from_thread());
    }
    let result = (|| {
        let foreground_hook = Hook::new(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, 0)?;
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
            CLASS, PCWSTR::null(), WS_POPUP, 0, 0, WIDTH, DIAMETER, None, None, Some(hinst), None,
        )?;
        Ok(Overlay {
            hwnd,
            _foreground_hook: foreground_hook,
            target_hooks: None,
            watched: HWND::default(),
            watched_thread: 0,
            dragging: false,
            pending: false,
            layout_dirty: false,
            shown: None,
            hovered: false,
            pressed: None,
            painted_hover: None,
        })
    })();
    if result.is_err() {
        let _ = UnregisterClassW(CLASS, Some(hinst));
    }
    result
}

fn stop_overlay(hinst: HINSTANCE) {
    if let Some(overlay) = OVERLAY.with(|cell| cell.borrow_mut().take()) {
        let hwnd = overlay.hwnd;
        drop(overlay);
        unsafe {
            let _ = DestroyWindow(hwnd);
            let _ = UnregisterClassW(CLASS, Some(hinst));
        }
    }
}

pub fn start(hinst: HINSTANCE) {
    INSTANCE.with(|instance| instance.set(Some(hinst)));
    reload_settings();
}

pub fn reload_settings() {
    let Some(hinst) = INSTANCE.with(Cell::get) else {
        return;
    };
    if crate::setting("traffic_lights").as_deref() != Some("1") {
        stop_overlay(hinst);
        return;
    }
    if with_overlay(|_| ()).is_none() {
        match unsafe { create_overlay(hinst) } {
            Ok(overlay) => OVERLAY.with(|cell| *cell.borrow_mut() = Some(overlay)),
            Err(err) => {
                crate::log(&format!("Не удалось создать окно светофоров ({err})"));
                return;
            }
        }
    }
    queue_frame(true);
}

pub fn shutdown() {
    if let Some(hinst) = INSTANCE.with(Cell::take) {
        stop_overlay(hinst);
    }
}
