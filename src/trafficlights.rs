//! Светофоры поверх системных кнопок активного окна. Вся работа идёт в потоке интерфейса.

use std::cell::{Cell, RefCell};
use std::mem::{replace, size_of};
use std::time::{Duration, Instant};

use windows::core::{w, Error, Result, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CAPTION_BUTTON_BOUNDS, DWMWA_CAPTION_COLOR, DWMWA_CLOAKED,
    DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    IsWindowEnabled, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows::Win32::UI::Shell::{SHQueryUserNotificationState, QUNS_RUNNING_D3D_FULL_SCREEN};
use windows::Win32::UI::WindowsAndMessaging::*;

const CLASS: PCWSTR = w!("AquaShellTrafficLights");
const WM_WAKE: u32 = WM_APP + 1;
const WM_MOUSELEAVE: u32 = 0x02A3;
const SETTLE_TIMER: usize = 1;
const SETTLE_TIME: Duration = Duration::from_millis(180);
const FADE_TIME: Duration = Duration::from_millis(120);
const HIDDEN_STATE: u32 = 0x8000 | 0x10000; // STATE_SYSTEM_INVISIBLE | STATE_SYSTEM_OFFSCREEN
const STATE_SYSTEM_UNAVAILABLE: u32 = 1;

const DIAMETER: i32 = 12;
const STEP: i32 = DIAMETER + 8;
const COLORS: [u32; 3] = [0xFF5F57, 0xFEBC2E, 0x28C840];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Button {
    Close,
    Minimize,
    Zoom,
}

const BUTTONS: [Button; 3] = [Button::Close, Button::Minimize, Button::Zoom];

#[derive(Clone, Copy, PartialEq, Eq)]
struct ButtonLayout {
    width: i32,
    height: i32,
    diameter: i32,
    step: i32,
}

impl ButtonLayout {
    fn circle_origin(self, index: usize) -> POINT {
        let group = 2 * self.step + self.diameter;
        POINT {
            x: (self.width - group) / 2 + index as i32 * self.step,
            y: (self.height - self.diameter) / 2,
        }
    }

    fn pixel_distance(self, x: i32, y: i32, index: usize) -> (f32, f32) {
        let origin = self.circle_origin(index);
        let radius = self.diameter as f32 / 2.0;
        ((x - origin.x) as f32 + 0.5 - radius, (y - origin.y) as f32 + 0.5 - radius)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Geometry {
    outer: RECT,
    caption: RECT,
    zoomed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct View {
    target: HWND,
    geometry: Geometry,
    area: RECT,
    buttons: ButtonLayout,
}

#[derive(Clone, Copy)]
struct Shown {
    background: u32,
    started: Instant,
    alpha: u8,
    hovered: bool,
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
    target_hooks: Vec<Hook>,
    watched: HWND,
    watched_thread: u32,
    dragging: bool,
    minimizing: bool,
    pending: bool,
    layout_dirty: bool,
    candidate: Option<(View, Instant)>,
    shown: Option<Shown>,
    hovered: bool,
    pressed: Option<Button>,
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
        restart();
        return;
    }
    if object != OBJID_WINDOW.0 || child != CHILDID_SELF as i32 {
        return;
    }
    let watched = with_overlay(|overlay| {
        if hwnd == overlay.watched && thread == overlay.watched_thread {
            match event {
                EVENT_SYSTEM_MOVESIZESTART => overlay.dragging = true,
                EVENT_SYSTEM_MOVESIZEEND => overlay.dragging = false,
                EVENT_SYSTEM_MINIMIZESTART => overlay.minimizing = true,
                EVENT_SYSTEM_MINIMIZEEND => overlay.minimizing = false,
                _ => {}
            }
            Some((overlay.dragging || overlay.minimizing, overlay.candidate))
        } else {
            None
        }
    })
    .flatten();
    let Some((in_transition, candidate)) = watched else { return };
    match event {
        EVENT_SYSTEM_MOVESIZESTART | EVENT_SYSTEM_MOVESIZEEND | EVENT_SYSTEM_MINIMIZESTART
        | EVENT_SYSTEM_MINIMIZEEND | EVENT_OBJECT_DESTROY | EVENT_OBJECT_HIDE
        | EVENT_OBJECT_CLOAKED => restart(),
        EVENT_OBJECT_LOCATIONCHANGE | EVENT_OBJECT_STATECHANGE if !in_transition => {
            // Убираем старый прямоугольник прямо в обработчике события о перемещении.
            if candidate.is_some_and(|(view, _)| geometry(hwnd) != Some(view.geometry)) {
                restart();
            } else {
                queue_frame(true);
            }
        }
        EVENT_OBJECT_SHOW | EVENT_OBJECT_REORDER | EVENT_OBJECT_NAMECHANGE | EVENT_OBJECT_UNCLOAKED => {
            queue_frame(true);
        }
        _ => {}
    }
}

const TARGET_EVENT_RANGES: [(u32, u32); 4] = [
    (EVENT_OBJECT_DESTROY, EVENT_OBJECT_NAMECHANGE),
    (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
    (EVENT_SYSTEM_MOVESIZESTART, EVENT_SYSTEM_MOVESIZEEND),
    (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
];

unsafe fn watch_target(target: HWND, thread: u32) -> bool {
    let old_hooks = with_overlay(|overlay| {
        if overlay.watched != target || overlay.watched_thread != thread {
            overlay.watched = target;
            overlay.dragging = false;
            overlay.minimizing = false;
            overlay.pressed = None;
        }
        (replace(&mut overlay.watched_thread, thread) != thread).then(|| std::mem::take(&mut overlay.target_hooks))
    })
    .flatten();
    if let Some(old_hooks) = old_hooks {
        drop(old_hooks);
        if thread != 0 {
            let hooks: Result<Vec<_>> = TARGET_EVENT_RANGES.into_iter()
                .map(|(first, last)| Hook::new(first, last, thread))
                .collect();
            match hooks {
                Ok(hooks) => { with_overlay(|overlay| overlay.target_hooks = hooks); }
                Err(err) => crate::log(&format!("Светофоры: не удалось подписаться на события окна ({err})")),
            }
        }
    }
    thread != 0
        && with_overlay(|overlay| {
            !overlay.dragging
                && !overlay.minimizing
                && overlay.target_hooks.len() == TARGET_EVENT_RANGES.len()
        }) == Some(true)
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
    if !style.contains(WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_MAXIMIZEBOX)
        || style.contains(WS_CHILD)
        || is_topmost(target)
    {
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
    ).ok()?;
    if cloaked != 0 {
        return None;
    }
    let geometry = geometry(target)?;
    let mut bounds = RECT::default();
    DwmGetWindowAttribute(
        target,
        DWMWA_EXTENDED_FRAME_BOUNDS,
        (&mut bounds as *mut RECT).cast(),
        size_of::<RECT>() as u32,
    ).ok()?;
    if bounds.right <= bounds.left || bounds.bottom <= bounds.top {
        return None;
    }
    let mut monitor = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let window_monitor = MonitorFromWindow(target, MONITOR_DEFAULTTONEAREST);
    if !GetMonitorInfoW(window_monitor, &mut monitor).as_bool() {
        return None;
    }
    let zoomed = geometry.zoomed;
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
        "XamlExplorerHostIslandWindow",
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

    let view = position(target, bounds, geometry)?;
    (target == GetForegroundWindow()).then_some(view)
}

unsafe fn geometry(target: HWND) -> Option<Geometry> {
    let mut outer = RECT::default();
    GetWindowRect(target, &mut outer).ok()?;
    let mut raw = RECT::default();
    DwmGetWindowAttribute(
        target, DWMWA_CAPTION_BUTTON_BOUNDS, (&mut raw as *mut RECT).cast(), size_of::<RECT>() as u32,
    ).ok()?;
    // DWM возвращает координаты относительно рамки GetWindowRect.
    let caption = RECT {
        left: outer.left + raw.left,
        top: outer.top + raw.top,
        right: outer.left + raw.right,
        bottom: outer.top + raw.bottom,
    };
    (caption.right > caption.left && caption.bottom > caption.top).then_some(Geometry {
        outer, caption, zoomed: IsZoomed(target).as_bool(),
    })
}

unsafe fn native_caption_visible(target: HWND, area: RECT) -> bool {
    let mut window = WINDOWINFO {
        cbSize: size_of::<WINDOWINFO>() as u32,
        ..Default::default()
    };
    // Многие собственные заголовки сохраняют WS_CAPTION, но рисуются внутри клиентской области.
    if GetWindowInfo(target, &mut window).is_err() || area.bottom > window.rcClient.top {
        return false;
    }
    let mut title = TITLEBARINFO {
        cbSize: size_of::<TITLEBARINFO>() as u32,
        ..Default::default()
    };
    GetTitleBarInfo(target, &mut title).is_ok()
        && title.rgstate[0] & HIDDEN_STATE == 0
        // Элементы 2, 3 и 5 соответствуют трём командам накладки.
        && [2, 3, 5].into_iter().all(|i| {
            title.rgstate[i] & (HIDDEN_STATE | STATE_SYSTEM_UNAVAILABLE) == 0
        })
}

unsafe fn position(target: HWND, bounds: RECT, geometry: Geometry) -> Option<View> {
    let raw = geometry.caption;
    let area = RECT {
        left: raw.left.max(bounds.left),
        top: raw.top.max(bounds.top),
        right: raw.right.min(bounds.right),
        bottom: raw.bottom.min(bounds.bottom),
    };
    if area.right <= area.left || area.bottom <= area.top || !native_caption_visible(target, area) {
        return None;
    }
    let monitor = MonitorFromRect(&area, MONITOR_DEFAULTTONULL);
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if monitor.is_invalid() || !GetMonitorInfoW(monitor, &mut info).as_bool()
        || !covers(info.rcMonitor, area, 0)
    {
        return None;
    }
    let (mut dpi, mut dpi_y) = (0, 0);
    if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y).is_err() || dpi == 0 {
        dpi = GetDpiForWindow(target).max(96);
    }
    let px = |value: i32| (value * dpi as i32 + 48) / 96;
    let width = area.right - area.left;
    let height = area.bottom - area.top;
    if width < px(24) || width > px(256) || height < px(8) || height > px(64)
        || area.top > bounds.top + px(16) || area.right < bounds.right - px(24)
    {
        return None;
    }
    let diameter = px(DIAMETER).min(height).min(width / 4);
    let step = px(STEP).min((width - diameter) / 2);
    Some(View { target, geometry, area, buttons: ButtonLayout { width, height, diameter, step } })
}

unsafe fn caption_color(view: View) -> Option<u32> {
    let to_rgb = |bgr: u32| ((bgr & 0xFF) << 16) | (bgr & 0xFF00) | ((bgr >> 16) & 0xFF);
    let mut bgr = CLR_INVALID;
    if DwmGetWindowAttribute(
        view.target, DWMWA_CAPTION_COLOR, (&mut bgr as *mut u32).cast(), size_of::<u32>() as u32,
    ).is_ok() && bgr <= 0xFFFFFF {
        return Some(to_rgb(bgr));
    }
    let dc = GetDC(None);
    if dc.is_invalid() {
        return None;
    }
    let mut samples = [0u32; 9];
    let mut count = 0;
    let area = view.area;
    for row in 1..=3 {
        for column in 1..=3 {
            let point = POINT {
                x: area.left - column * view.buttons.diameter / 2,
                y: area.top + row * view.buttons.height / 4,
            };
            if WindowFromPoint(point) == view.target {
                let pixel = GetPixel(dc, point.x, point.y).0;
                if pixel != CLR_INVALID {
                    samples[count] = to_rgb(pixel);
                    count += 1;
                }
            }
        }
    }
    ReleaseDC(None, dc);
    let samples = &mut samples[..count];
    samples.sort_unstable_by_key(|&rgb| {
        77 * (rgb >> 16) + 150 * ((rgb >> 8) & 0xFF) + 29 * (rgb & 0xFF)
    });
    let color = *samples.get(count / 2)?;
    // Большинство точек должно совпадать с медианой по всем каналам.
    let close = |rgb: u32| [0, 8, 16].into_iter().all(|shift| {
        ((rgb >> shift) & 0xFFu32).abs_diff((color >> shift) & 0xFFu32) <= 8
    });
    (samples.iter().filter(|&&rgb| close(rgb)).count() >= 6).then_some(color)
}

fn button_at(layout: ButtonLayout, pos: LPARAM) -> Option<Button> {
    let x = pos.0 as i16 as i32;
    let y = (pos.0 >> 16) as i16 as i32;
    BUTTONS.into_iter().enumerate().find_map(|(index, button)| {
        let (dx, dy) = layout.pixel_distance(x, y, index);
        (dx.hypot(dy) < layout.diameter as f32 / 2.0 + 0.5).then_some(button)
    })
}

// Расстояние до отрезка с округлёнными концами, параллельного выбранной оси.
fn stroke(along: f32, across: f32, half_length: f32) -> f32 {
    (1.15 - (along.abs() - half_length).max(0.0).hypot(across)).clamp(0.0, 1.0)
}

fn paint(pixels: &mut [u32], layout: ButtonLayout, background: u32, hovered: bool) {
    let opaque = 0xFF000000;
    pixels.fill(opaque | background);
    let scale = layout.diameter as f32 / DIAMETER as f32;
    let radius = layout.diameter as f32 / 2.0;
    for (index, (button, color)) in BUTTONS.into_iter().zip(COLORS).enumerate() {
        let origin = layout.circle_origin(index);
        for y in origin.y..origin.y + layout.diameter {
            for x in origin.x..origin.x + layout.diameter {
                let (dx, dy) = layout.pixel_distance(x, y, index);
                let alpha = (radius + 0.5 - dx.hypot(dy)).clamp(0.0, 1.0);
                let (dx, dy) = (dx / scale, dy / scale);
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
                    let circle = ((color >> shift) & 0xFF) as f32;
                    let base = ((background >> shift) & 0xFF) as f32;
                    (circle * alpha * (1.0 - 0.85 * glyph) + base * (1.0 - alpha)).round() as u32
                };
                pixels[(y * layout.width + x) as usize] = opaque
                    | channel(16) << 16
                    | channel(8) << 8
                    | channel(0);
            }
        }
    }
}

unsafe fn upload(hwnd: HWND, view: View, shown: Shown) -> Result<()> {
    let layout = view.buttons;
    let size = SIZE { cx: layout.width, cy: layout.height };
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size.cx,
            biHeight: -size.cy,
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
            let pixels = std::slice::from_raw_parts_mut(bits.cast::<u32>(), (size.cx * size.cy) as usize);
            paint(pixels, layout, shown.background, shown.hovered);
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: shown.alpha,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let origin = POINT { x: view.area.left, y: view.area.top };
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
    let state = with_overlay(|overlay| {
        overlay.hovered = false;
        overlay.pressed = None;
        (overlay.candidate.take().is_some(), overlay.shown.take().is_some())
    });
    let Some((had_candidate, visible)) = state else { return };
    if visible {
        let flags = SWP_HIDEWINDOW | SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER;
        if SetWindowPos(hwnd, None, 0, 0, 0, 0, flags).is_err() {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
    if had_candidate && !visible {
        let _ = KillTimer(Some(hwnd), SETTLE_TIMER);
    }
}

unsafe fn restart() {
    if let Some(hwnd) = with_overlay(|overlay| overlay.hwnd) {
        hide(hwnd);
        queue_frame(true);
    }
}

unsafe fn wait_until_stable(hwnd: HWND, remaining: Duration) {
    if SetTimer(Some(hwnd), SETTLE_TIMER, remaining.as_millis() as u32 + 1, None) == 0 {
        hide(hwnd);
        crate::log("Светофоры: не удалось запустить таймер ожидания окна");
    }
}

unsafe fn is_topmost(hwnd: HWND) -> bool {
    WINDOW_EX_STYLE(GetWindowLongW(hwnd, GWL_EXSTYLE) as u32).contains(WS_EX_TOPMOST)
}

unsafe fn place_above(hwnd: HWND, target: HWND, show: bool) -> bool {
    if GetForegroundWindow() != target || is_topmost(target) {
        return false;
    }
    let previous = GetWindow(target, GW_HWNDPREV).unwrap_or(HWND_TOP);
    if previous == hwnd && !show {
        return true;
    }
    // За окном TOPMOST вставлять нельзя: Windows поднимет и накладку в эту группу.
    let after = if previous == hwnd || (previous != HWND_TOP && is_topmost(previous)) {
        HWND_TOP
    } else {
        previous
    };
    let mut flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER;
    if previous == hwnd {
        flags |= SWP_NOZORDER;
    }
    if show {
        flags |= SWP_SHOWWINDOW;
    }
    if let Err(err) = SetWindowPos(hwnd, Some(after), 0, 0, 0, 0, flags) {
        crate::log(&format!("Светофоры: не удалось разместить окно ({err})"));
        return false;
    }
    GetForegroundWindow() == target && GetWindow(target, GW_HWNDPREV).ok() == Some(hwnd)
}

pub fn wants_frames() -> bool {
    with_overlay(|overlay| {
        overlay.pending || overlay.shown.is_some_and(|shown| shown.alpha < 255)
    }) == Some(true)
}

pub fn frame() {
    let Some((hwnd, layout_dirty, candidate, shown, hovered)) = with_overlay(|overlay| {
        overlay.pending = false;
        (
            overlay.hwnd,
            replace(&mut overlay.layout_dirty, false),
            overlay.candidate,
            overlay.shown,
            overlay.hovered,
        )
    }) else {
        return;
    };
    unsafe {
        if layout_dirty {
            let view = foreground_view();
            if view != candidate.map(|(view, _)| view) {
                hide(hwnd);
                if let Some(view) = view {
                    // Позицию меняем в текущем кадре, пока накладка скрыта.
                    let flags = SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER;
                    if let Err(err) = SetWindowPos(hwnd, None, view.area.left, view.area.top, 0, 0, flags) {
                        crate::log(&format!("Светофоры: не удалось обновить позицию окна ({err})"));
                        return;
                    }
                    with_overlay(|overlay| overlay.candidate = Some((view, Instant::now())));
                    wait_until_stable(hwnd, SETTLE_TIME);
                }
                return;
            }
        }
        let Some((view, since)) = candidate else { return };
        if GetForegroundWindow() != view.target || IsIconic(view.target).as_bool()
            || !IsWindowVisible(view.target).as_bool() || geometry(view.target) != Some(view.geometry)
        {
            restart();
            return;
        }

        let mut next = if let Some(shown) = shown {
            shown
        } else {
            let remaining = SETTLE_TIME.saturating_sub(since.elapsed());
            if !remaining.is_zero() {
                wait_until_stable(hwnd, remaining);
                return;
            }
            let _ = KillTimer(Some(hwnd), SETTLE_TIMER);
            let Some(background) = caption_color(view) else {
                hide(hwnd);
                return;
            };
            if geometry(view.target) != Some(view.geometry) {
                restart();
                return;
            }
            Shown { background, started: Instant::now(), alpha: 1, hovered }
        };
        next.alpha = (255.0 * (next.started.elapsed().as_secs_f32() / FADE_TIME.as_secs_f32()).min(1.0))
            .round().max(1.0) as u8;
        next.hovered = hovered;
        if shown.is_none_or(|shown| shown.alpha != next.alpha || shown.hovered != next.hovered) {
            if let Err(err) = upload(hwnd, view, next) {
                crate::log(&format!("Светофоры: не удалось обновить изображение окна ({err})"));
                hide(hwnd);
                return;
            }
        }
        let still_current = with_overlay(|overlay| {
            if overlay.candidate != candidate {
                return false;
            }
            overlay.shown = Some(next);
            true
        });
        if still_current == Some(true) && (layout_dirty || shown.is_none())
            && !place_above(hwnd, view.target, shown.is_none())
        {
            hide(hwnd);
        }
    }
}

unsafe fn run_button(target: HWND, button: Button) {
    if target != GetForegroundWindow()
        || !IsWindowEnabled(target).as_bool()
        || IsIconic(target).as_bool()
    {
        return;
    }
    restart();
    match button {
        Button::Close => crate::winlist::close(target.0 as isize),
        Button::Minimize => crate::winlist::minimize(target.0 as isize),
        Button::Zoom => {
            if IsHungAppWindow(target).as_bool() {
                return;
            }
            let cmd = if IsZoomed(target).as_bool() {
                SW_RESTORE
            } else {
                SW_MAXIMIZE
            };
            let _ = ShowWindow(target, cmd);
            if IsWindow(Some(target)).as_bool() {
                let _ = SetForegroundWindow(target);
            }
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_WAKE => {}
        WM_TIMER if wp.0 == SETTLE_TIMER => {
            let _ = KillTimer(Some(hwnd), SETTLE_TIMER);
            queue_frame(true);
        }
        WM_DPICHANGED => queue_frame(true),
        WM_DISPLAYCHANGE | WM_SETTINGCHANGE | WM_THEMECHANGED | WM_SYSCOLORCHANGE
        | WM_DWMCOMPOSITIONCHANGED | WM_DWMCOLORIZATIONCOLORCHANGED => restart(),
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
                if let Some((view, _)) = overlay.candidate.filter(|_| overlay.shown.is_some()) {
                    overlay.pressed = button_at(view.buttons, lp);
                }
            });
        }
        WM_LBUTTONUP => {
            let action = with_overlay(|overlay| {
                let button = overlay.pressed.take()?;
                overlay.shown?;
                let (view, _) = overlay.candidate?;
                (button_at(view.buttons, lp) == Some(button)).then_some((view.target, button))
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
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            CLASS, PCWSTR::null(), WS_POPUP, 0, 0, 1, 1, None, None, Some(hinst), None,
        )?;
        Ok(Overlay {
            hwnd,
            _foreground_hook: foreground_hook,
            target_hooks: Vec::new(),
            watched: HWND::default(),
            watched_thread: 0,
            dragging: false,
            minimizing: false,
            pending: false,
            layout_dirty: false,
            candidate: None,
            shown: None,
            hovered: false,
            pressed: None,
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
