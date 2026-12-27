//! Своё тёмное контекстное меню в стиле macOS: матовая подложка с тонким ободком, мягкая тень,
//! подсветка пункта «переезжает» пружиной. Отдельное окно WS_POPUP + DirectComposition,
//! состояние в thread_local, всё на UI-потоке (цикл сообщений приложения уже разбирает его окна).
//! В покое (ничего не анимируется) таймера нет и процессор не тратится.

use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectComposition::IDCompositionEffectGroup;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::DXGI_PRESENT;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_numerics::Matrix3x2;

use crate::anim::Spring;
use crate::dockglass::{PopupBackdrop, WM_APP_BACKDROP};
use crate::gfx::{color, rect, Gfx};
use crate::settings::{glass_style, GlassStyle};

pub const WM_APP_MENU: u32 = 0x8000 + 10;

#[derive(Clone)]
pub struct MenuItem {
    pub id: u32,
    pub text: String,
    pub glyph: Option<char>,
    pub checked: bool,
    pub danger: bool,
    pub separator: bool,
}

/// Необязательные свойства пункта для show_ex (строка меню: пункты чужих программ).
#[derive(Clone, Default)]
pub struct Extra {
    /// серый, не выбирается
    pub disabled: bool,
    /// стрелка подменю справа
    pub submenu: bool,
    /// подпись справа (сочетание клавиш)
    pub hint: String,
    /// картинка вместо значка-глифа (значки трея)
    pub image: Option<std::sync::Arc<crate::icons::Icon>>,
}

/// Как показать меню (show_ex).
#[derive(Clone, Default)]
pub struct Opts {
    /// по индексу пункта; короче списка пунктов можно
    pub extras: Vec<Extra>,
    /// левый край меню в x (а не центр)
    pub align_left: bool,
    /// своя ширина в логических пикселях
    pub width: Option<f32>,
}

/// Внутреннее: немедленно закрыть (после паники или ошибки отрисовки). Шлётся только своему окну.
const WM_MENU_KILL: u32 = 0x8000 + 0x3F1;
pub(crate) const WM_DOCK_JUMP_READY: u32 = 0x8000 + 0x3F4;

/// Прозрачность всего окна: фон и текст затухают одним слоем в композиторе.
pub(crate) struct PopupOpacity {
    effect: IDCompositionEffectGroup,
    value: Cell<f32>,
}

impl PopupOpacity {
    pub(crate) fn new(g: &Gfx) -> Option<Self> {
        let effect = Self::attach(g)?;
        unsafe { let _ = g.dcomp.WaitForCommitCompletion(); }
        Some(effect)
    }

    fn attach(g: &Gfx) -> Option<Self> {
        unsafe {
            let effect = g.dcomp.CreateEffectGroup().ok()?;
            effect.SetOpacity2(0.0).ok()?;
            g.visual.SetEffect(&effect).ok()?;
            g.dcomp.Commit().ok()?;
            Some(Self { effect, value: Cell::new(0.0) })
        }
    }

    pub(crate) fn update(&self, g: &Gfx, value: f32) -> Result<()> {
        if value != self.value.get() {
            unsafe {
                self.effect.SetOpacity2(value)?;
                g.dcomp.Commit()?;
            }
            self.value.set(value);
        }
        Ok(())
    }
}
#[path = "menu_cascade.rs"]
mod cascade;
#[cfg(test)]
pub(crate) use cascade::cascade_fixture_input;
const T_ANIM: usize = 1;
const CLASS: PCWSTR = w!("AquaShellMenu");

// Размеры в логических пикселях (умножаются на scale).
/// запас в окне под тень
const MARGIN: f32 = 20.0;
const WIDTH: f32 = 272.0;
const PAD: f32 = 6.0;
const ITEM_H: f32 = 34.0;
const SEP_H: f32 = 9.0;
/// скругление: суперэллипс, как у стекла (см. squircle); на глаз как круговое ~10-11 px у меню macOS
const RADIUS: f32 = 18.0;
const PLATE_R: f32 = 8.0;
const TEXT_PX: f32 = 13.0;
const ICON_PX: f32 = 16.0;
const CHECK_PX: f32 = 14.0;
/// внутренний отступ текста от края подсветки
const INSET: f32 = 12.0;
/// задержка появления соседних пунктов
const STAGGER: f32 = 0.018;
const CHECK_GLYPH: u16 = 0xE73E;
const CHEVRON_GLYPH: u16 = 0xE76C;

thread_local! {
    static MENU: RefCell<Option<Menu>> = const { RefCell::new(None) };
    static DOCK_GRAPHICS: RefCell<Vec<MenuGraphics>> = const { RefCell::new(Vec::new()) };
    static OPEN: Cell<bool> = const { Cell::new(false) };
    /// меню открывается вверх от точки (док внизу экрана)
    static ABOVE: Cell<bool> = const { Cell::new(false) };
    static CLASS_OK: Cell<bool> = const { Cell::new(false) };
    /// параметры для ближайшего show (show_ex)
    static NEXT_OPTS: RefCell<Option<Opts>> = const { RefCell::new(None) };
}

pub(crate) struct DockJump {
    pub path: String,
    pub aumid: Option<String>,
    pub max_rows: usize,
    pub actions: Range<usize>,
    pub reveal: (usize, MenuItem),
}

struct DockPopup {
    mon: RECT,
    y: i32,
    left: i32,
    jump: Option<(DockJump, Receiver<crate::jumplist::MenuData>)>,
}

struct MenuGraphics {
    hwnd: HWND,
    owner: HWND,
    s: f32,
    g: Gfx,
    fade: Option<PopupOpacity>,
    glass: Option<crate::dockglass::DockGlass>,
    brush: ID2D1SolidColorBrush,
    text_fmt: IDWriteTextFormat,
    icon_fmt: IDWriteTextFormat,
    check_fmt: IDWriteTextFormat,
}

impl MenuGraphics {
    fn new(owner: HWND, r: RECT, capacity: (i32, i32), s: f32) -> Result<Self> {
        unsafe {
            let hinst: HINSTANCE = GetModuleHandleW(None)?.into();
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP,
                CLASS, w!("AquaShell Menu"), WS_POPUP,
                r.left, r.top, r.right - r.left, r.bottom - r.top,
                (!owner.0.is_null()).then_some(owner), None, Some(hinst), None,
            )?;
            let result = (|| -> Result<Self> {
                let g = Gfx::new(hwnd, capacity.0 as u32, capacity.1 as u32)?;
                let fade = PopupOpacity::attach(&g);
                let glass = crate::dockglass::DockGlass::new(&g).ok();
                let brush = g.d2d.CreateSolidColorBrush(&color(1.0, 1.0, 1.0, 1.0), None)?;
                let icons = icon_family();
                let text_fmt = text_format(&g.dwrite, w!("Segoe UI Variable Text"), TEXT_PX * s)?;
                let icon_fmt = text_format(&g.dwrite, icons, ICON_PX * s)?;
                let check_fmt = text_format(&g.dwrite, icons, CHECK_PX * s)?;
                icon_fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
                check_fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
                text_fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING)?;
                Ok(Self { hwnd, owner, s, g, fade, glass, brush, text_fmt, icon_fmt, check_fmt })
            })();
            if result.is_err() {
                let _ = DestroyWindow(hwnd);
            }
            result
        }
    }
}

/// Заготовка под меню дока любой обычной высоты на этом мониторе.
pub(crate) fn warm_dock(owner: HWND, mon: RECT, s: f32) {
    let Ok(module) = (unsafe { GetModuleHandleW(None) }) else { return };
    if !register_class(module.into()) {
        return;
    }
    let r = RECT { left: mon.left, top: mon.bottom - 1, right: mon.left + 1, bottom: mon.bottom };
    let cap = (menu_width(crate::jumplist::MENU_WIDTH, s), (mon.bottom - mon.top).max(1));
    match MenuGraphics::new(owner, r, cap, s) {
        Ok(g) => DOCK_GRAPHICS.with(|pool| pool.borrow_mut().push(g)),
        Err(e) => crate::log(&format!("меню дока: не удалось подготовить графику: {e}")),
    }
}

fn menu_width(width: f32, s: f32) -> i32 {
    (width * s).round() as i32 + 2 * (MARGIN * s).round() as i32
}

struct Menu {
    hwnd: HWND,
    owner: HWND,
    /// окно, которое было активным до меню: вернём ему фокус при выборе или Esc
    prev_fg: HWND,
    items: Vec<MenuItem>,
    extras: Vec<Extra>,
    hints: Vec<Vec<u16>>,
    texts: Vec<Vec<u16>>,
    glyphs: Vec<Option<Vec<u16>>>,
    any_glyph: bool,
    /// картинки пунктов (из extras.image), создаются при первой отрисовке
    images: Vec<Option<ID2D1Bitmap1>>,
    images_ready: bool,
    /// (верх относительно панели, высота), физические пиксели
    rows: Vec<(f32, f32)>,
    s: f32,
    /// панель в координатах окна
    panel: D2D_RECT_F,
    /// Шейдер матовой подложки и жидкого стекла.
    glass: Option<crate::dockglass::DockGlass>,
    background: Option<PopupBackdrop>,
    glass_style: GlassStyle,
    excluded: bool,
    /// форма панели и ободка той же кривой, что у шейдера стекла: углы без светлых «ушек»
    shape: Option<ID2D1PathGeometry1>,
    rim_shape: Option<ID2D1PathGeometry1>,
    /// точка, от которой растёт меню при появлении
    anchor: (f32, f32),
    g: Gfx,
    fade: Option<PopupOpacity>,
    brush: ID2D1SolidColorBrush,
    text_fmt: IDWriteTextFormat,
    icon_fmt: IDWriteTextFormat,
    check_fmt: IDWriteTextFormat,
    opacity: Spring,
    scale: Spring,
    items_k: Vec<Spring>,
    hl_y: Spring,
    hl_a: Spring,
    hover: Option<usize>,
    last_mouse: (i32, i32),
    pressed: bool,
    closing: bool,
    timer: bool,
    t_open: Instant,
    last_tick: Instant,
    dock: Option<DockPopup>,
    bar_tree: bool,
}

/// Действия, которые нельзя делать, пока занят RefCell (они синхронно шлют сообщения окну меню).
#[derive(Default)]
struct Post {
    choose: Option<(HWND, u32)>,
    /// пункт выбран правой кнопкой (владелец получает LPARAM 1)
    right: bool,
    release_capture: bool,
    bar_click: Option<HWND>,
    restore_fg: Option<HWND>,
    destroy: bool,
    reposition: Option<RECT>,
}

/// Показать меню так, чтобы верх-центр был в точке (x, y) экрана. Выбор приходит владельцу
/// `owner` как WM_APP_MENU с id в WPARAM (только если пункт выбран).
pub fn show(owner: HWND, x: i32, y: i32, items: Vec<MenuItem>, scale: f32) {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| show_inner(owner, x, y, items, scale, None, None, false)));
    match r {
        Ok(Ok(())) => {}
        Ok(Err(e)) => crate::log(&format!("меню не открылось: {e}")),
        Err(_) => {
            crate::log("паника при открытии меню");
            close_now();
        }
    }
}

/// Показать меню над точкой: низ-центр меню в (x, y). Для дока внизу экрана.
pub fn show_above(owner: HWND, x: i32, y: i32, items: Vec<MenuItem>, scale: f32) {
    ABOVE.with(|a| a.set(true));
    show(owner, x, y, items, scale);
    ABOVE.with(|a| a.set(false));
}

/// Как show, но с серыми пунктами, стрелками подменю, подписями справа и выравниванием по левому краю.
/// При align_left верх-лево меню в (x, y).
pub fn show_ex(owner: HWND, x: i32, y: i32, items: Vec<MenuItem>, scale: f32, opts: Opts) {
    NEXT_OPTS.with(|o| *o.borrow_mut() = Some(opts));
    show(owner, x, y, items, scale);
    NEXT_OPTS.with(|o| *o.borrow_mut() = None);
}

/// The menubar can resolve actual submenus. Other owners keep their original interaction.
pub(super) fn show_bar(owner: HWND, x:i32, y:i32, items:Vec<MenuItem>, scale:f32, opts:Opts) {
    let tree = opts.extras.iter().any(|e| e.submenu);
    NEXT_OPTS.with(|v| *v.borrow_mut() = Some(opts));
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| show_inner(owner,x,y,items,scale,None,None,tree)));
    NEXT_OPTS.with(|v| *v.borrow_mut() = None);
    if !matches!(res, Ok(Ok(()))) { close_now(); crate::log("строка меню: не удалось открыть меню"); }
}

/// show_above с параметрами show_ex (серые заголовки, подписи справа, ширина). Для дока.
pub fn show_above_ex(owner: HWND, x: i32, y: i32, items: Vec<MenuItem>, scale: f32, opts: Opts) {
    NEXT_OPTS.with(|o| *o.borrow_mut() = Some(opts));
    show_above(owner, x, y, items, scale);
    NEXT_OPTS.with(|o| *o.borrow_mut() = None);
}

pub(crate) fn show_dock(owner: HWND, x: i32, y: i32, items: Vec<MenuItem>, scale: f32, visible: bool, jump: Option<DockJump>, started: Instant) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        show_inner(owner, x, y, items, scale, Some((visible, jump, started)), None, false)
    }));
    match result {
        Ok(Ok(())) => {}
        Ok(Err(e)) => crate::log(&format!("меню дока не открылось: {e}")),
        Err(_) => {
            crate::log("паника при открытии меню дока");
            close_now();
        }
    }
}

pub fn is_open() -> bool {
    OPEN.with(|o| o.get())
}

/// Меню занимает место на экране до конца растворения.
pub(crate) fn blocks_preview() -> bool {
    MENU.with(|m| m.try_borrow().map_or(true, |state| state.is_some()))
}

pub(crate) fn dismiss() {
    let mut post = Post::default();
    let hwnd = MENU.with(|m| {
        let mut g = m.try_borrow_mut().ok()?;
        let st = g.as_mut()?;
        st.close(&mut post, true);
        Some(st.hwnd)
    });
    if let Some(h) = hwnd {
        apply(h, post);
    }
}

fn text_format(dw: &IDWriteFactory, family: PCWSTR, size: f32) -> Result<IDWriteTextFormat> {
    unsafe {
        let f = dw.CreateTextFormat(family, None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("ru-ru"))?;
        f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        let sign = dw.CreateEllipsisTrimmingSign(&f)?;
        let trim = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
        f.SetTrimming(&trim, &sign)?;
        Ok(f)
    }
}

fn icon_family() -> PCWSTR {
    // Segoe Fluent Icons есть в Windows 11; иначе MDL2 (те же коды значков)
    let path = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into()) + "\\Fonts\\SegoeIcons.ttf";
    if std::path::Path::new(&path).exists() {
        w!("Segoe Fluent Icons")
    } else {
        w!("Segoe MDL2 Assets")
    }
}

fn register_class(hinst: HINSTANCE) -> bool {
    if CLASS_OK.with(|c| c.get()) {
        return true;
    }
    unsafe {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        if RegisterClassExW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            crate::log("меню: RegisterClassExW не удался");
            return false;
        }
    }
    CLASS_OK.with(|c| c.set(true));
    true
}

/// Пружина с новыми параметрами, но с той же позицией и скоростью (без рывка).
fn retune(sp: &Spring, response: f32, damping: f32, target: f32) -> Spring {
    let mut n = Spring::unit(sp.value, response, damping);
    n.velocity = sp.velocity;
    n.target = target;
    n
}

/// Скруглённый прямоугольник с углами-суперэллипсами степени 4, как RoundedRectSDF в dock.hlsl
/// (|x|^4 + |y|^4 = r^4 от центра угла). Обычное круговое скругление того же радиуса уже, и по углам
/// из-под тёмной заливки выглядывало светлое стекло: «квадратная подложка».
pub fn squircle(factory: &ID2D1Factory1, rc: D2D_RECT_F, r: f32) -> Option<ID2D1PathGeometry1> {
    let w = rc.right - rc.left;
    let h = rc.bottom - rc.top;
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = r.clamp(0.0, w.min(h) / 2.0);
    const N: usize = 24;
    let mut pts: Vec<windows_numerics::Vector2> = Vec::with_capacity(4 * (N + 1));
    // по часовой стрелке: правый верхний, правый нижний, левый нижний, левый верхний
    let corners = [(rc.right - r, rc.top + r, 1.0f32, -1.0f32, false), (rc.right - r, rc.bottom - r, 1.0, 1.0, true), (rc.left + r, rc.bottom - r, -1.0, 1.0, false), (rc.left + r, rc.top + r, -1.0, -1.0, true)];
    for (cx, cy, sx, sy, cos_first) in corners {
        for i in 0..=N {
            let t = i as f32 / N as f32 * std::f32::consts::FRAC_PI_2;
            let (a, b) = (t.sin().max(0.0).sqrt(), t.cos().max(0.0).sqrt());
            let (dx, dy) = if cos_first { (b, a) } else { (a, b) };
            pts.push(windows_numerics::Vector2 { x: cx + sx * dx * r, y: cy + sy * dy * r });
        }
    }
    unsafe {
        let geo = factory.CreatePathGeometry().ok()?;
        let sink = geo.Open().ok()?;
        sink.BeginFigure(pts[0], D2D1_FIGURE_BEGIN_FILLED);
        sink.AddLines(&pts[1..]);
        sink.EndFigure(D2D1_FIGURE_END_CLOSED);
        sink.Close().ok()?;
        Some(geo)
    }
}

fn take_state() -> Option<Menu> {
    MENU.with(|m| m.try_borrow_mut().ok().and_then(|mut g| g.take()))
}

/// Закрыть текущее меню сразу, без анимации.
fn close_now() {
    cascade::clear();
    if let Some(old) = take_state() {
        OPEN.with(|o| o.set(false));
        let h = old.hwnd;
        unsafe {
            let _ = DestroyWindow(h);
        }
        drop(old);
    }
}

pub(crate) fn finish_closing() {
    let hwnd = MENU.with(|m| {
        let st = m.try_borrow().ok()?;
        st.as_ref().filter(|st| st.closing).map(|st| st.hwnd)
    });
    if let Some(h) = hwnd {
        apply(h, Post { destroy: true, ..Default::default() });
    }
}

pub(crate) fn reload_settings() {
    let style = glass_style("menus");
    MENU.with(|state| {
        let Ok(mut state) = state.try_borrow_mut() else { return };
        if let Some(menu) = state.as_mut().filter(|menu| !menu.closing) {
            if menu.glass_style != style { menu.apply_glass_style(style); }
            else if style == GlassStyle::Liquid { menu.ensure_timer(); }
        }
    });
}

fn show_inner(owner: HWND, x: i32, y: i32, items: Vec<MenuItem>, scale: f32, dock: Option<(bool, Option<DockJump>, Instant)>, child:Option<cascade::Child>, bar_tree:bool) -> Result<()> {
    let s = if scale.is_finite() && scale > 0.1 { scale } else { 1.0 };
    unsafe {
        let mut prev_fg = GetForegroundWindow();
        // уже открытое меню закрываем сразу
        let busy = MENU.with(|m| m.try_borrow_mut().is_err());
        if busy {
            crate::log("меню: show вызван изнутри обработчика меню, пропускаю");
            return Ok(());
        }
        if child.is_none() { cascade::clear(); }
        if let Some(old) = child.is_none().then(take_state).flatten() {
            if prev_fg == old.hwnd {
                prev_fg = old.prev_fg;
            }
            OPEN.with(|o| o.set(false));
            old.retire();
        }
        if items.is_empty() {
            return Ok(());
        }
        let opts = child.as_ref().map(|c| c.opts.clone()).or_else(|| NEXT_OPTS.with(|o| o.borrow_mut().take())).unwrap_or_default();
        let mut extras = opts.extras.clone();
        extras.resize(items.len(), Extra::default());

        let hinst: HINSTANCE = GetModuleHandleW(None)?.into();
        if !register_class(hinst) {
            return Ok(());
        }

        // раскладка пунктов
        let mut rows = Vec::with_capacity(items.len());
        let mut cy = PAD * s;
        for it in &items {
            let h = if it.separator { SEP_H } else { ITEM_H } * s;
            rows.push((cy, h));
            cy += h;
        }
        let content_h = cy + PAD * s;

        // монитор, на котором точка: меню целиком на нём
        let hmon = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let mon = if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            if child.is_some() && mi.rcWork.bottom > mi.rcWork.top { mi.rcWork } else { mi.rcMonitor }
        } else {
            RECT { left: i32::MIN / 4, top: i32::MIN / 4, right: i32::MAX / 4, bottom: i32::MAX / 4 }
        };
        let dock_width = dock.as_ref().and_then(|(_, jump, _)| jump.as_ref()).map(|_| crate::jumplist::MENU_WIDTH);
        let pw = (dock_width.or(opts.width).unwrap_or(WIDTH).clamp(120.0, 640.0) * s).round() as i32;
        let ph = content_h.ceil() as i32;
        let m = (MARGIN * s).round() as i32;
        let edge = (6.0 * s).round() as i32;
        let min_l = mon.left + edge;
        let max_l = mon.right - edge - pw;
        let want_l = if let Some(c) = &child { cascade::side(c.left, c.right, pw, min_l, mon.right-edge) } else if opts.align_left { x } else { x - pw / 2 };
        let pl = if max_l < min_l { mon.left } else { want_l.clamp(min_l, max_l) };
        let above = dock.is_some() || ABOVE.with(|a| a.get());
        let mut pt = if above { y - ph } else { y };
        if pt + ph > mon.bottom - edge {
            pt = mon.bottom - edge - ph;
        }
        pt = pt.max(mon.top);
        let (ww, wh) = (pw + 2 * m, ph + 2 * m);

        let bounds = RECT { left: pl - m, top: pt - m, right: pl - m + ww, bottom: pt - m + wh };
        let capacity = if dock.is_some() {
            // Одна поверхность для разных меню. Окно обрезает её до размеров текущей панели.
            let extra = dock.as_ref().and_then(|(_, j, _)| j.as_ref()).map_or(0, |j| j.max_rows.min(40));
            (ww.max(menu_width(crate::jumplist::MENU_WIDTH, s)), wh.max(mon.bottom - mon.top).max(wh + (extra as f32 * ITEM_H * s).ceil() as i32))
        } else {
            (ww, wh)
        };
        let cached = dock.is_some().then(|| DOCK_GRAPHICS.with(|pool| {
            let mut pool = pool.borrow_mut();
            let pos = pool.iter().position(|p| p.owner == owner && p.s == s && p.g.w >= capacity.0 as u32 && p.g.h >= capacity.1 as u32)?;
            Some(pool.swap_remove(pos))
        })).flatten();
        let graphics = match cached {
            Some(g) => {
                if let Err(e) = SetWindowPos(g.hwnd, None, bounds.left, bounds.top, ww, wh, SWP_NOACTIVATE | SWP_NOZORDER) {
                    let _ = DestroyWindow(g.hwnd);
                    return Err(e);
                }
                g
            }
            None => MenuGraphics::new(owner, bounds, capacity, s)?,
        };
        let MenuGraphics { hwnd, g, fade, glass, brush, text_fmt, icon_fmt, check_fmt, .. } = graphics;
        crate::preview::hide_for_menu();
        let visible = dock.as_ref().map_or_else(crate::dock::popups_visible, |(visible, _, _)| *visible);
        let affinity = if visible { WDA_NONE } else { WDA_EXCLUDEFROMCAPTURE };
        let excluded = SetWindowDisplayAffinity(hwnd, affinity).is_ok() && !visible;
        let glass_style = glass_style("menus");
        let background = if glass.is_some() && glass_style != GlassStyle::Plain {
            // Для расширяемого меню снимок покрывает и область будущих пунктов.
            let snapshot = (mi.rcMonitor.bottom > mi.rcMonitor.top).then_some(RECT {
                left: bounds.left, right: bounds.left + g.w as i32, ..mon
            });
            PopupBackdrop::new(&g, hmon, mon, hwnd, [bounds.left, bounds.top], excluded, snapshot)
        } else {
            None
        };
        let first_item_opacity = if dock.is_some() { 1.0 } else { 0.72 };
        let mut menu = {
            let mf = m as f32;
            let panel = rect(mf, mf, mf + pw as f32, mf + ph as f32);
            let r = RADIUS * s;
            let shape = squircle(&g.d2d_factory, panel, r);
            let rim_shape = squircle(&g.d2d_factory, rect(panel.left + 0.5, panel.top + 0.5, panel.right - 0.5, panel.bottom - 0.5), r - 0.5);
            let ax = mf + ((x - pl) as f32).clamp(r, (pw as f32 - r).max(r));
            let texts = items.iter().map(|it| it.text.encode_utf16().collect()).collect();
            let hints = extras.iter().map(|e| e.hint.encode_utf16().collect()).collect();
            let glyphs = items
                .iter()
                .map(|it| {
                    it.glyph.filter(|_| !it.separator).map(|c| {
                        let mut b = [0u16; 2];
                        c.encode_utf16(&mut b).to_vec()
                    })
                })
                .collect();
            let any_glyph = items.iter().any(|it| it.glyph.is_some() && !it.separator) || extras.iter().any(|e| e.image.is_some());
            let mut opacity = Spring::unit(0.85, 0.25, 1.0);
            opacity.set(1.0);
            let mut scale_sp = Spring::unit(0.96, 0.28, 1.0);
            scale_sp.set(1.0);
            let n = items.len();
            let now = Instant::now();
            Menu {
                hwnd,
                owner,
                prev_fg,
                items,
                extras,
                hints,
                texts,
                glyphs,
                images: Vec::new(),
                images_ready: false,
                any_glyph,
                rows,
                s,
                panel,
                glass,
                background,
                glass_style,
                excluded,
                shape,
                rim_shape,
                // появление растёт от края, ближнего к точке вызова
                anchor: (ax, if above { mf + ph as f32 } else { mf }),
                g,
                fade,
                brush,
                text_fmt,
                icon_fmt,
                check_fmt,
                opacity,
                scale: scale_sp,
                items_k: vec![Spring::unit(first_item_opacity, 0.30, 0.85); n],
                hl_y: Spring::apple(0.0, 0.25, 0.90),
                hl_a: Spring::unit(0.0, 0.20, 1.0),
                hover: None,
                last_mouse: (i32::MIN, i32::MIN),
                pressed: false,
                closing: false,
                timer: false,
                t_open: now,
                last_tick: now,
                bar_tree,
                dock: dock.as_ref().map(|_| DockPopup {
                    mon, y, left: bounds.left, jump: None,
                }),
            }
        };
        // Первый кадр уже содержит команды и матовую подложку.
        if !menu.render() {
            let _ = DestroyWindow(hwnd);
            drop(menu);
            return Ok(());
        }
        if let Some(c) = child {
            // The root keeps focus and capture. Child windows never activate the source application.
            if c.keyboard { menu.step_sel(1); }
            menu.ensure_timer();
            if !cascade::attach(c, menu) { let _ = DestroyWindow(hwnd); return Ok(()); }
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            return Ok(());
        }
        MENU.with(|mm| {
            if let Ok(mut g) = mm.try_borrow_mut() {
                *g = Some(menu);
            }
        });
        OPEN.with(|o| o.set(true));

        // активируем меню: тогда клик в другом месте даст WA_INACTIVE, а клавиатура придёт сюда;
        // захват мыши ловит клики мимо меню, в том числе по окнам без активации (остров)
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(hwnd));
        SetCapture(hwnd);
        if let Some((_, _, started)) = &dock {
            crate::log(&format!("меню дока: открыто за {:.1} мс", started.elapsed().as_secs_f64() * 1000.0));
        }
        crate::island::raise_over_popup();
        let jump = dock.and_then(|(_, jump, _)| jump).and_then(|mut jump| {
            let rx = crate::jumplist::request(jump.path.clone(), jump.aumid.take(), hwnd.0 as isize)?;
            Some((jump, rx))
        });
        MENU.with(|mm| {
            if let Some(menu) = mm.borrow_mut().as_mut() {
                if let Some(dock) = &mut menu.dock {
                    dock.jump = jump;
                }
                menu.t_open = Instant::now();
                menu.ensure_timer();
            }
        });
        if GetForegroundWindow() != hwnd {
            crate::log("меню: не удалось стать активным окном");
        }
    }
    Ok(())
}

impl Menu {
    fn apply_glass_style(&mut self, style: GlassStyle) {
        self.glass_style = style;
        if style == GlassStyle::Plain {
            self.background = None;
        } else if let Some(glass) = self.glass.as_ref().filter(|_| self.background.is_none()) {
            unsafe {
                let mut win = RECT::default();
                let hmon = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
                let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
                if GetWindowRect(self.hwnd, &mut win).is_ok() && GetMonitorInfoW(hmon, &mut mi).as_bool() {
                    self.background = PopupBackdrop::while_visible(&self.g, glass, hmon, mi.rcMonitor, self.hwnd, win, self.excluded);
                }
            }
        }
        self.ensure_timer();
    }

    fn retire(mut self) {
        self.stop_timer();
        if self.dock.is_some() && unsafe { self.g.d3d.GetDeviceRemovedReason() }.is_ok() {
            unsafe { let _ = ShowWindow(self.hwnd, SW_HIDE); }
            let Self { hwnd, owner, s, g, fade, glass, brush, text_fmt, icon_fmt, check_fmt, .. } = self;
            let retired = DOCK_GRAPHICS.with(|pool| {
                let mut pool = pool.borrow_mut();
                let old = pool.iter().position(|p| p.owner == owner).map(|pos| pool.swap_remove(pos));
                pool.push(MenuGraphics { hwnd, owner, s, g, fade, glass, brush, text_fmt, icon_fmt, check_fmt });
                old
            });
            if let Some(old) = retired {
                unsafe { let _ = DestroyWindow(old.hwnd); }
            }
        } else {
            unsafe { let _ = DestroyWindow(self.hwnd); }
        }
    }

    fn load_jump(&mut self, post: &mut Post) {
        use std::sync::mpsc::TryRecvError;
        let hover_id = self.hover.filter(|&i| self.selectable(i)).map(|i| self.items[i].id);
        let Some(dock) = &mut self.dock else { return };
        if self.pressed {
            return;
        }
        let Some((_, rx)) = &dock.jump else { return };
        let list = match rx.try_recv() {
            Ok(list) => list,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                dock.jump = None;
                return;
            }
        };
        let Some((jump, _)) = dock.jump.take() else { return };
        let (mut items, mut extras) = crate::jumplist::menu_from(&list.jump, jump.max_rows);
        if items.is_empty() && !list.can_reveal {
            return;
        }

        let mut taken: Vec<_> = items.iter().filter(|it| !it.separator).map(|it| it.text.clone()).collect();
        taken.push("Новое окно".into());
        let keep = crate::appactions::dock_items(&jump.path, &taken);
        let (reveal_at, reveal_item) = jump.reveal;
        let mut reveal = list.can_reveal.then_some(reveal_item);
        for (i, (item, extra)) in self.items.drain(..).zip(self.extras.drain(..)).enumerate() {
            if i == reveal_at {
                if let Some(item) = reveal.take() {
                    items.push(item);
                    extras.push(Extra::default());
                }
            }
            if !jump.actions.contains(&i) || keep.iter().any(|(id, _)| *id == item.id)
                || (item.separator && !keep.is_empty())
            {
                items.push(item);
                extras.push(extra);
            }
        }
        let mut cy = PAD * self.s;
        self.rows = items.iter().map(|row| {
            let h = if row.separator { SEP_H } else { ITEM_H } * self.s;
            let result = (cy, h);
            cy += h;
            result
        }).collect();
        self.texts = items.iter().map(|it| it.text.encode_utf16().collect()).collect();
        self.hints = extras.iter().map(|e| e.hint.encode_utf16().collect()).collect();
        self.glyphs = items.iter().map(|it| it.glyph.map(|c| {
            let mut wide = [0; 2];
            c.encode_utf16(&mut wide).to_vec()
        })).collect();
        self.any_glyph = items.iter().any(|it| it.glyph.is_some() && !it.separator) || extras.iter().any(|e| e.image.is_some());
        self.images_ready = false;
        self.items_k = vec![Spring::unit(1.0, 0.30, 0.85); items.len()];
        self.items = items;
        self.extras = extras;

        let ph = (cy + PAD * self.s).ceil() as i32;
        let m = self.panel.top as i32;
        let edge = (6.0 * self.s).round() as i32;
        let pt = (dock.y - ph).min(dock.mon.bottom - edge - ph).max(dock.mon.top);
        let pw = (self.panel.right - self.panel.left) as i32;
        if let (Some(background), Some(gl)) = (&mut self.background, &self.glass) {
            background.move_to(gl, &self.g, dock.left, pt - m);
        }
        self.panel.bottom = (m + ph) as f32;
        self.anchor.1 = self.panel.bottom;
        let r = RADIUS * self.s;
        self.shape = squircle(&self.g.d2d_factory, self.panel, r);
        let p = self.panel;
        self.rim_shape = squircle(&self.g.d2d_factory, rect(p.left + 0.5, p.top + 0.5, p.right - 0.5, p.bottom - 0.5), r - 0.5);
        self.hover = hover_id.and_then(|id| self.items.iter().position(|it| it.id == id));
        if let Some(i) = self.hover {
            self.hl_y.snap(self.rows[i].0);
        } else {
            self.hl_a.snap(0.0);
        }
        post.reposition = Some(RECT {
            left: dock.left, top: pt - m,
            right: dock.left + pw + 2 * m, bottom: pt + ph + m,
        });
    }

    fn ensure_timer(&mut self) {
        if !self.timer {
            unsafe {
                SetTimer(Some(self.hwnd), T_ANIM, 16, None);
            }
            self.timer = true;
            self.last_tick = Instant::now();
        }
    }

    fn stop_timer(&mut self) {
        if self.timer {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), T_ANIM);
            }
            self.timer = false;
        }
    }

    fn inside_panel(&self, x: f32, y: f32) -> bool {
        let p = self.panel;
        x >= p.left && x < p.right && y >= p.top && y < p.bottom
    }

    fn hit(&self, x: f32, y: f32) -> Option<usize> {
        if !self.inside_panel(x, y) {
            return None;
        }
        let ly = y - self.panel.top;
        self.rows
            .iter()
            .position(|&(t, h)| ly >= t && ly < t + h)
            .filter(|&i| self.selectable(i))
    }

    fn selectable(&self, i: usize) -> bool {
        self.items.get(i).map(|it| !it.separator).unwrap_or(false) && !self.extras.get(i).map(|e| e.disabled).unwrap_or(false)
    }

    fn set_hover(&mut self, h: Option<usize>) {
        if h == self.hover {
            return;
        }
        match h {
            Some(i) => {
                let y = self.rows[i].0;
                // плашка невидима: появляется на месте, а не прилетает издалека
                if self.hover.is_none() && self.hl_a.value < 0.05 {
                    self.hl_y.snap(y);
                } else {
                    self.hl_y.set(y);
                }
                self.hl_a.set(1.0);
            }
            None => self.hl_a.set(0.0),
        }
        self.hover = h;
        self.ensure_timer();
    }

    /// Стрелки: следующий пункт, разделители пропускаем, по кругу.
    fn step_sel(&mut self, dir: i32) {
        let n = self.items.len() as i32;
        if n == 0 {
            return;
        }
        let mut i = match self.hover {
            Some(i) => i as i32,
            None => {
                if dir > 0 {
                    -1
                } else {
                    n
                }
            }
        };
        for _ in 0..n {
            i += dir;
            if i < 0 {
                i = n - 1;
            } else if i >= n {
                i = 0;
            }
            if self.selectable(i as usize) {
                self.set_hover(Some(i as usize));
                return;
            }
        }
    }

    fn choose(&mut self, i: usize, post: &mut Post) {
        if self.closing || !self.selectable(i) {
            return;
        }
        if !self.owner.0.is_null() {
            post.choose = Some((self.owner, self.items[i].id));
        }
        self.close(post, true);
    }

    /// Запустить анимацию закрытия. restore: вернуть фокус окну, активному до меню.
    fn close(&mut self, post: &mut Post, restore: bool) {
        if self.closing {
            return;
        }
        self.closing = true;
        OPEN.with(|o| o.set(false));
        self.opacity = retune(&self.opacity, 0.20, 1.0, 0.0);
        self.scale = retune(&self.scale, 0.20, 1.0, 0.96);
        self.last_tick = Instant::now();
        post.release_capture = true;
        if restore && !self.prev_fg.0.is_null() && self.prev_fg != self.hwnd {
            post.restore_fg = Some(self.prev_fg);
        }
        self.ensure_timer();
    }

    fn item_delay(i: usize) -> f32 {
        (i as f32 * STAGGER).min(0.2)
    }

    fn tick(&mut self, post: &mut Post) {
        let now = Instant::now();
        let dt = (now - self.last_tick).as_secs_f32().clamp(0.001, 0.05);
        self.last_tick = now;
        let t = self.t_open.elapsed().as_secs_f32();
        if !self.closing {
            self.load_jump(post);
            if let (Some(background), Some(gl)) = (&mut self.background, &self.glass) {
                background.update(gl, &self.g);
            }
        }
        let closing = self.closing;
        for (i, k) in self.items_k.iter_mut().enumerate() {
            if !closing && t >= Self::item_delay(i) {
                k.set(1.0);
            }
            k.step(dt);
        }
        self.opacity.step(dt);
        self.scale.step(dt);
        self.hl_y.step(dt);
        self.hl_a.step(dt);

        if self.closing && (self.opacity.value <= 0.01 || self.opacity.settled()) {
            post.destroy = true;
            return;
        }
        if !self.render() {
            post.destroy = true;
            return;
        }
        let items_done = self.items_k.iter().all(|k| k.settled() && (closing || k.target >= 1.0));
        let loading = self.background.as_ref().is_some_and(|bg| bg.fading_at(now));
        if !loading && items_done && self.opacity.settled() && self.scale.settled() && self.hl_y.settled() && self.hl_a.settled() {
            self.stop_timer();
        }
    }

    fn fill_rr(&self, rc: D2D_RECT_F, r: f32, c: D2D1_COLOR_F) {
        unsafe {
            self.brush.SetColor(&c);
            let rr = D2D1_ROUNDED_RECT { rect: rc, radiusX: r, radiusY: r };
            self.g.d2d.FillRoundedRectangle(&rr, &self.brush);
        }
    }

    /// Панель формой стекла (суперэллипс); без геометрии обычное скругление.
    fn fill_shape(&self, rc: D2D_RECT_F, r: f32, c: D2D1_COLOR_F) {
        match &self.shape {
            Some(geo) => unsafe {
                self.brush.SetColor(&c);
                self.g.d2d.FillGeometry(geo, &self.brush, None);
            },
            None => self.fill_rr(rc, r, c),
        }
    }

    fn text(&self, s: &[u16], f: &IDWriteTextFormat, rc: D2D_RECT_F, c: D2D1_COLOR_F) {
        unsafe {
            self.brush.SetColor(&c);
            self.g.d2d.DrawText(s, f, &rc, &self.brush, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
        }
    }

    /// Нарисовать кадр. false: отрисовка сломалась, меню надо закрыть.
    fn render(&mut self) -> bool {
        if !self.images_ready {
            self.images_ready = true;
            self.images = self.extras.iter().map(|e| e.image.as_ref().and_then(|ic| image_bitmap(&self.g, ic))).collect();
        }
        let s = self.s;
        let d = self.g.d2d.clone();
        let opacity = self.opacity.value.clamp(0.0, 1.0);
        let op = if self.fade.is_some() { 1.0 } else { opacity };
        self.g.clear();
        if let Some(gl) = &self.glass {
            if op > 0.003 {
                // та же пружина масштаба, что у D2D-содержимого
                let k = self.scale.value;
                let (ax, ay) = self.anchor;
                let p = self.panel;
                let (cx, cy) = ((p.left + p.right) / 2.0, (p.top + p.bottom) / 2.0);
                let params = crate::dockglass::DockParams {
                    view_size: [self.g.w as f32, self.g.h as f32],
                    panel_center: [ax + (cx - ax) * k, ay + (cy - ay) * k],
                    panel_half: [(p.right - p.left) / 2.0 * k, (p.bottom - p.top) / 2.0 * k],
                    radius: RADIUS * s * k,
                    liquid: 1.0,
                    dpi: s,
                    mouse: [-1.0, -1.0],
                    opacity: op,
                    ..Default::default()
                };
                let mix = self.background.as_ref().map_or(0.0, PopupBackdrop::mix);
                gl.draw_popup(&self.g, &params, self.glass_style, mix);
            }
        }
        let res = unsafe {
            d.BeginDraw();
            d.SetTransform(&Matrix3x2::identity());
            if op > 0.003 {
                let k = self.scale.value;
                let (ax, ay) = self.anchor;
                d.SetTransform(&Matrix3x2 { m11: k, m12: 0.0, m21: 0.0, m22: k, m31: ax * (1.0 - k), m32: ay * (1.0 - k) });
                let layered = op < 0.999;
                if layered {
                    let lp = D2D1_LAYER_PARAMETERS1 {
                        contentBounds: rect(-1e6, -1e6, 1e6, 1e6),
                        geometricMask: std::mem::ManuallyDrop::new(None),
                        maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                        maskTransform: Matrix3x2::identity(),
                        opacity: op,
                        opacityBrush: std::mem::ManuallyDrop::new(None),
                        layerOptions: D2D1_LAYER_OPTIONS1_NONE,
                    };
                    d.PushLayer(&lp, None);
                }
                self.draw_body(s);
                if layered {
                    d.PopLayer();
                }
            }
            d.EndDraw(None, None)
        };
        if let Err(e) = res {
            crate::log(&format!("меню: EndDraw: {e}"));
            return false;
        }
        if let Some(fade) = &self.fade {
            if let Err(e) = fade.update(&self.g, opacity) {
                crate::log(&format!("меню: прозрачность окна: {e}"));
                return false;
            }
        }
        unsafe { self.g.swap.Present(0, DXGI_PRESENT(0)).is_ok() }
    }

    fn draw_body(&self, s: f32) {
        let p = self.panel;
        let r = RADIUS * s;
        if self.glass.is_none() {
            // Запасная матовая подложка с мягкой тенью, если шейдер недоступен.
            let dy = 3.0 * s;
            for i in (1..=8).rev() {
                let e = i as f32 * 2.1 * s;
                self.fill_rr(rect(p.left - e, p.top - e + dy, p.right + e, p.bottom + e + dy), r + e, color(0.0, 0.0, 0.0, 0.035));
            }
            self.fill_shape(p, r, color(0.11, 0.11, 0.12, 0.96));
        }

        // скользящая подсветка
        let ha = self.hl_a.value.clamp(0.0, 1.0);
        if ha > 0.003 {
            let top = p.top + self.hl_y.value;
            self.fill_rr(rect(p.left + PAD * s, top, p.right - PAD * s, top + ITEM_H * s), PLATE_R * s, color(1.0, 1.0, 1.0, 0.08 * ha));
        }

        // пункты
        let left = p.left + PAD * s + INSET * s;
        let right = p.right - PAD * s - INSET * s;
        let icon_w = ICON_PX * s;
        let text_l = if self.any_glyph { left + icon_w + 10.0 * s } else { left };
        let check = [CHECK_GLYPH];
        for (i, it) in self.items.iter().enumerate() {
            let k = self.items_k[i].value.clamp(0.0, 1.0);
            if k < 0.003 {
                continue;
            }
            let (top, h) = self.rows[i];
            let y0 = p.top + top + (1.0 - k) * 4.0 * s;
            if it.separator {
                let yy = (y0 + h / 2.0).floor();
                let th = s.round().max(1.0);
                unsafe {
                    self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.08 * k));
                    self.g.d2d.FillRectangle(&rect(p.left + INSET * s, yy, p.right - INSET * s, yy + th), &self.brush);
                }
                continue;
            }
            let ex = &self.extras[i];
            let c = if ex.disabled {
                color(1.0, 1.0, 1.0, 0.36 * k)
            } else if it.danger {
                color(1.0, 0x45 as f32 / 255.0, 0x3A as f32 / 255.0, k)
            } else {
                color(1.0, 1.0, 1.0, 0.92 * k)
            };
            if let Some(Some(bmp)) = self.images.get(i) {
                let side = 18.0 * s;
                let (cx, cy) = (left + icon_w / 2.0, y0 + h / 2.0);
                let a = if ex.disabled { 0.4 } else { 1.0 } * k;
                unsafe { self.g.d2d.DrawBitmap(bmp, Some(&rect(cx - side / 2.0, cy - side / 2.0, cx + side / 2.0, cy + side / 2.0)), a, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None) };
            } else if let Some(gl) = &self.glyphs[i] {
                self.text(gl, &self.icon_fmt, rect(left, y0, left + icon_w, y0 + h), c);
            }
            let mut right = right;
            if ex.submenu {
                self.text(&[CHEVRON_GLYPH], &self.check_fmt, rect(right - CHECK_PX * s, y0, right + 2.0 * s, y0 + h), color(1.0, 1.0, 1.0, if ex.disabled { 0.3 } else { 0.6 } * k));
                right -= CHECK_PX * s + 6.0 * s;
            }
            if !self.hints[i].is_empty() {
                unsafe {
                    let _ = self.text_fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_TRAILING);
                }
                self.text(&self.hints[i], &self.text_fmt, rect(text_l, y0, right, y0 + h), color(1.0, 1.0, 1.0, if ex.disabled { 0.25 } else if self.glass_style == GlassStyle::Liquid { 0.65 } else { 0.45 } * k));
                unsafe {
                    let _ = self.text_fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING);
                }
                // место под подпись: примерно по длине (точная ширина не нужна, текст обрезается многоточием)
                right -= (self.hints[i].len() as f32 * 7.2 + 14.0) * s;
            }
            let text_r = if it.checked { right - CHECK_PX * s - 8.0 * s } else { right };
            if text_r > text_l {
                self.text(&self.texts[i], &self.text_fmt, rect(text_l, y0, text_r, y0 + h), c);
            }
            if it.checked {
                self.text(&check, &self.check_fmt, rect(right - CHECK_PX * s - 2.0 * s, y0, right + 2.0 * s, y0 + h), c);
            }
        }

        // тонкий внутренний ободок
        if self.glass.is_none() {
            unsafe {
                self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.10));
                match &self.rim_shape {
                    Some(geo) => self.g.d2d.DrawGeometry(geo, &self.brush, 1.0, None),
                    None => {
                        let rr = D2D1_ROUNDED_RECT { rect: rect(p.left + 0.5, p.top + 0.5, p.right - 0.5, p.bottom - 0.5), radiusX: r - 0.5, radiusY: r - 0.5 };
                        self.g.d2d.DrawRoundedRectangle(&rr, &self.brush, 1.0, None);
                    }
                }
            }
        }
    }

    fn on_message(&mut self, msg: u32, wp: WPARAM, lp: LPARAM, post: &mut Post) -> Option<LRESULT> {
        let mouse = || {
            let x = (lp.0 & 0xFFFF) as u16 as i16 as i32;
            let y = ((lp.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
            (x, y)
        };
        match msg {
            WM_MOUSEMOVE => {
                let (x, y) = mouse();
                // ложные WM_MOUSEMOVE (показ окна, смена захвата) не сбивают выбор с клавиатуры
                if !self.closing && (x, y) != self.last_mouse {
                    self.last_mouse = (x, y);
                    let h = self.hit(x as f32, y as f32);
                    self.set_hover(h);
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_LBUTTONDBLCLK | WM_RBUTTONDBLCLK => {
                let (x, y) = mouse();
                if !self.closing {
                    if self.inside_panel(x as f32, y as f32) {
                        self.pressed = true;
                    } else {
                        // Захваченное нажатие может закрыть меню до обработки клика полосой.
                        if matches!(msg, WM_LBUTTONDOWN | WM_LBUTTONDBLCLK) {
                            post.bar_click = Some(self.owner);
                        }
                        self.close(post, true);
                    }
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONUP | WM_RBUTTONUP => {
                let (x, y) = mouse();
                if !self.closing {
                    // отпускание сразу после открытия (тем же нажатием) не выбирает пункт
                    let armed = self.pressed || self.t_open.elapsed().as_secs_f32() > 0.3;
                    if let (true, Some(i)) = (armed, self.hit(x as f32, y as f32)) {
                        self.set_hover(Some(i));
                        post.right = msg == WM_RBUTTONUP;
                        self.choose(i, post);
                    }
                }
                self.pressed = false;
                if self.dock.as_ref().is_some_and(|dock| dock.jump.is_some()) {
                    self.ensure_timer();
                }
                Some(LRESULT(0))
            }
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                if self.closing {
                    return Some(LRESULT(0));
                }
                let vk = wp.0 as u16;
                if vk == VK_ESCAPE.0 || vk == VK_MENU.0 || vk == VK_LWIN.0 || vk == VK_RWIN.0 {
                    self.close(post, true);
                } else if vk == VK_UP.0 {
                    self.step_sel(-1);
                } else if vk == VK_DOWN.0 {
                    self.step_sel(1);
                } else if vk == VK_HOME.0 {
                    self.hover = None;
                    self.step_sel(1);
                } else if vk == VK_END.0 {
                    self.hover = None;
                    self.step_sel(-1);
                } else if vk == VK_RETURN.0 || vk == VK_SPACE.0 {
                    if let Some(i) = self.hover {
                        self.choose(i, post);
                    }
                }
                Some(LRESULT(0))
            }
            WM_ACTIVATE => {
                if (wp.0 & 0xFFFF) as u32 == WA_INACTIVE {
                    self.close(post, false);
                }
                None
            }
            WM_KILLFOCUS | WM_CANCELMODE => {
                self.close(post, false);
                None
            }
            WM_CAPTURECHANGED => {
                if lp.0 != self.hwnd.0 as isize {
                    self.close(post, false);
                }
                Some(LRESULT(0))
            }
            WM_TIMER => {
                if wp.0 == T_ANIM {
                    self.tick(post);
                }
                Some(LRESULT(0))
            }
            WM_APP_BACKDROP => {
                if !self.closing && self.background.is_some() {
                    self.ensure_timer();
                }
                Some(LRESULT(0))
            }
            WM_DOCK_JUMP_READY => {
                if !self.closing && !self.pressed && self.dock.as_ref().is_some_and(|dock| dock.jump.is_some()) {
                    self.ensure_timer();
                }
                Some(LRESULT(0))
            }
            WM_MENU_KILL => {
                post.destroy = true;
                Some(LRESULT(0))
            }
            WM_NCHITTEST if self.closing => Some(LRESULT(HTTRANSPARENT as isize)),
            WM_MOUSEACTIVATE if self.closing => Some(LRESULT(MA_NOACTIVATE as isize)),
            // окно уже нужного размера в физических пикселях: предложенный системой размер не нужен
            WM_DPICHANGED => Some(LRESULT(0)),
            WM_ERASEBKGND => Some(LRESULT(1)),
            WM_PAINT => {
                unsafe {
                    let mut ps = PAINTSTRUCT::default();
                    let _ = BeginPaint(self.hwnd, &mut ps);
                    let _ = EndPaint(self.hwnd, &ps);
                }
                Some(LRESULT(0))
            }
            _ => None,
        }
    }
}

fn apply(hwnd: HWND, post: Post) {
    if !is_open() { cascade::clear(); }
    if let Some(owner) = post.bar_click {
        crate::menubar::popup_closed_by_click(Some(owner));
    }
    unsafe {
        if let Some(r) = post.reposition {
            let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOACTIVATE | SWP_NOZORDER);
        }
        if post.release_capture && GetCapture() == hwnd {
            let _ = ReleaseCapture();
        }
        if let Some(fg) = post.restore_fg {
            if IsWindow(Some(fg)).as_bool() && crate::winlist::is_on_current_desktop(fg) {
                let _ = SetForegroundWindow(fg);
            }
        }
        if let Some((owner, id)) = post.choose {
            let _ = PostMessageW(Some(owner), WM_APP_MENU, WPARAM(id as usize), LPARAM(post.right as isize));
        }
        if post.destroy {
            let st = MENU.with(|m| {
                m.try_borrow_mut().ok().and_then(|mut g| if g.as_ref().map(|s| s.hwnd == hwnd).unwrap_or(false) { g.take() } else { None })
            });
            if let Some(s) = &st {
                OPEN.with(|o| o.set(false));
                // владелец узнаёт, что меню закрылось (id 0): док снимает увеличение, если курсор ушёл
                let _ = PostMessageW(Some(s.owner), WM_APP_MENU, WPARAM(0), LPARAM(0));
            }
            if let Some(s) = st {
                s.retire();
            } else {
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}

fn handle(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    if let Some(r) = cascade::message(hwnd,msg,wp,lp) { return Some(r); }
    if crate::island::route_popup_mouse(hwnd, msg, wp, lp) {
        return Some(LRESULT(0));
    }
    if msg == WM_DESTROY {
        DOCK_GRAPHICS.with(|pool| {
            if let Ok(mut pool) = pool.try_borrow_mut() {
                pool.retain(|g| g.hwnd != hwnd);
            }
        });
        // окно уничтожили снаружи (например, вместе с владельцем): освобождаем состояние
        let st = MENU.with(|m| {
            m.try_borrow_mut().ok().and_then(|mut g| if g.as_ref().map(|s| s.hwnd == hwnd).unwrap_or(false) { g.take() } else { None })
        });
        if st.is_some() {
            cascade::clear();
            OPEN.with(|o| o.set(false));
        }
        drop(st);
        return None;
    }
    let mut post = Post::default();
    let res = MENU.with(|m| {
        // повторный вход (сообщение пришло изнутри нашего же обработчика): обычная обработка
        let Ok(mut g) = m.try_borrow_mut() else { return None };
        match g.as_mut() {
            Some(st) if st.hwnd == hwnd => st.on_message(msg, wp, lp, &mut post),
            _ => None,
        }
    });
    apply(hwnd, post);
    res
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle(hwnd, msg, wp, lp)));
    match r {
        Ok(Some(res)) => res,
        Ok(None) => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
        Err(_) => {
            crate::log("паника в обработчике меню, закрываю");
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_MENU_KILL, WPARAM(0), LPARAM(0));
                DefWindowProcW(hwnd, msg, wp, lp)
            }
        }
    }
}

/// Превью меню в PNG без показа окна (список переходов дока). Только тесты.
#[cfg(test)]
pub(crate) mod jumplist_preview {
    use super::*;
    use windows::core::{GUID, HSTRING};
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::*;

    fn read_back(g: &Gfx) -> Vec<u8> {
        unsafe {
            let mut td = D3D11_TEXTURE2D_DESC::default();
            g.backbuf.GetDesc(&mut td);
            let sd = D3D11_TEXTURE2D_DESC { Usage: D3D11_USAGE_STAGING, BindFlags: 0, CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32, MiscFlags: 0, ..td };
            let mut st = None;
            g.d3d.CreateTexture2D(&sd, None, Some(&mut st)).expect("staging");
            let st = st.expect("staging");
            g.ctx.CopyResource(&st, &g.backbuf);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            g.ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m)).expect("map");
            let row = (td.Width * 4) as usize;
            let mut out = vec![0u8; row * td.Height as usize];
            for y in 0..td.Height as usize {
                let src = std::slice::from_raw_parts((m.pData as *const u8).add(y * m.RowPitch as usize), row);
                out[y * row..(y + 1) * row].copy_from_slice(src);
            }
            g.ctx.Unmap(&st, 0);
            out
        }
    }

    /// PNG на сером «рабочем столе», чтобы было видно тень и края.
    fn save_png(px: &[u8], w: u32, h: u32, path: &str) {
        let mut out = px.to_vec();
        for p in out.chunks_exact_mut(4) {
            // предумноженный BGRA поверх фона
            let a = p[3] as f32 / 255.0;
            let bg = [0.42f32, 0.36, 0.32];
            for (i, c) in p.iter_mut().take(3).enumerate() {
                *c = ((*c as f32 / 255.0 + bg[i] * (1.0 - a)) * 255.0).round().clamp(0.0, 255.0) as u8;
            }
            p[3] = 255;
        }
        unsafe {
            let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).expect("wic");
            let stream = wic.CreateStream().expect("stream");
            stream.InitializeFromFilename(&HSTRING::from(path), GENERIC_WRITE.0).expect("файл превью");
            let enc = wic.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null()).expect("png");
            enc.Initialize(&stream, WICBitmapEncoderNoCache).expect("enc init");
            let mut frame = None;
            let mut bag = None;
            enc.CreateNewFrame(&mut frame, &mut bag).expect("frame");
            let frame = frame.expect("frame");
            frame.Initialize(bag.as_ref()).expect("frame init");
            frame.SetSize(w, h).expect("size");
            let mut fmt: GUID = GUID_WICPixelFormat32bppBGRA;
            frame.SetPixelFormat(&mut fmt).expect("fmt");
            frame.WritePixels(h, w * 4, &out).expect("write");
            frame.Commit().expect("commit");
            enc.Commit().expect("commit");
        }
    }

    /// Меню как в show_inner, но окно не показывается. with_glass: стекло над обоями основного монитора
    /// (как у живого меню), иначе чёрная панель.
    pub(crate) fn render_png(items: Vec<MenuItem>, opts: Opts, s: f32, path: &str, with_glass: bool) {
        unsafe {
            let hinst: HINSTANCE = GetModuleHandleW(None).expect("module").into();
            assert!(register_class(hinst));
            let mut extras = opts.extras.clone();
            extras.resize(items.len(), Extra::default());
            let mut rows = Vec::new();
            let mut cy = PAD * s;
            for it in &items {
                let h = if it.separator { SEP_H } else { ITEM_H } * s;
                rows.push((cy, h));
                cy += h;
            }
            let ph = (cy + PAD * s).ceil() as i32;
            let pw = (opts.width.unwrap_or(WIDTH) * s).round() as i32;
            let m = (MARGIN * s).round() as i32;
            let (ww, wh) = (pw + 2 * m, ph + 2 * m);
            let hwnd = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP, CLASS, w!("AquaShell Menu Preview"), WS_POPUP, -30000, -30000, ww, wh, None, None, Some(hinst), None).expect("окно");
            assert!(!IsWindowVisible(hwnd).as_bool());
            let g = Gfx::new(hwnd, ww as u32, wh as u32).expect("gfx");
            let glass = if with_glass {
                let gl = crate::dockglass::DockGlass::new(&g).expect("стекло");
                let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
                let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
                let _ = GetMonitorInfoW(hmon, &mut mi);
                let mon = mi.rcMonitor;
                let win = RECT { left: mon.left + 40, top: mon.top + 30, right: mon.left + 40 + ww, bottom: mon.top + 30 + wh };
                gl.backdrop_from_wallpaper(&g, mon, win);
                Some(gl)
            } else {
                None
            };
            let brush = g.d2d.CreateSolidColorBrush(&color(1.0, 1.0, 1.0, 1.0), None).expect("кисть");
            let icons = icon_family();
            let text_fmt = text_format(&g.dwrite, w!("Segoe UI Variable Text"), TEXT_PX * s).expect("шрифт");
            let icon_fmt = text_format(&g.dwrite, icons, ICON_PX * s).expect("значки");
            let check_fmt = text_format(&g.dwrite, icons, CHECK_PX * s).expect("галочки");
            icon_fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER).unwrap();
            check_fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER).unwrap();
            let mf = m as f32;
            let n = items.len();
            let now = Instant::now();
            let glyphs = items
                .iter()
                .map(|it| {
                    it.glyph.filter(|_| !it.separator).map(|c| {
                        let mut b = [0u16; 2];
                        c.encode_utf16(&mut b).to_vec()
                    })
                })
                .collect();
            let mut menu = Menu {
                hwnd,
                owner: HWND::default(),
                prev_fg: HWND::default(),
                texts: items.iter().map(|it| it.text.encode_utf16().collect()).collect(),
                hints: extras.iter().map(|e| e.hint.encode_utf16().collect()).collect(),
                glyphs,
                images: Vec::new(),
                images_ready: false,
                any_glyph: items.iter().any(|it| it.glyph.is_some() && !it.separator),
                items,
                extras,
                rows,
                s,
                panel: rect(mf, mf, mf + pw as f32, mf + ph as f32),
                glass,
                background: None,
                glass_style: GlassStyle::Liquid,
                excluded: false,
                shape: squircle(&g.d2d_factory, rect(mf, mf, mf + pw as f32, mf + ph as f32), RADIUS * s),
                rim_shape: squircle(&g.d2d_factory, rect(mf + 0.5, mf + 0.5, mf + pw as f32 - 0.5, mf + ph as f32 - 0.5), RADIUS * s - 0.5),
                anchor: (mf + pw as f32 / 2.0, mf + ph as f32),
                g,
                fade: None,
                brush,
                text_fmt,
                icon_fmt,
                check_fmt,
                opacity: Spring::unit(1.0, 0.3, 0.85),
                scale: Spring::unit(1.0, 0.3, 0.85),
                items_k: vec![Spring::unit(1.0, 0.3, 0.85); n],
                hl_y: Spring::apple(0.0, 0.25, 0.9),
                hl_a: Spring::unit(0.0, 0.2, 1.0),
                hover: None,
                last_mouse: (0, 0),
                pressed: false,
                closing: false,
                timer: false,
                t_open: now,
                last_tick: now,
                dock: None,
                bar_tree: false,
            };
            // подсветка на первом выбираемом пункте (как под курсором)
            if let Some(i) = (0..n).find(|&i| menu.selectable(i)) {
                menu.hover = Some(i);
                menu.hl_y.snap(menu.rows[i].0);
                menu.hl_a.snap(1.0);
            }
            // как render(), но без Present: во flip-модели после Present буфер уже другой
            menu.g.clear();
            if let Some(gl) = &menu.glass {
                let p = menu.panel;
                let params = crate::dockglass::DockParams {
                    view_size: [menu.g.w as f32, menu.g.h as f32],
                    panel_center: [(p.left + p.right) / 2.0, (p.top + p.bottom) / 2.0],
                    panel_half: [(p.right - p.left) / 2.0, (p.bottom - p.top) / 2.0],
                    radius: RADIUS * s,
                    liquid: 1.0,
                    dpi: s,
                    mouse: [-1.0, -1.0],
                    opacity: 1.0,
                    ..Default::default()
                };
                gl.draw_popup(&menu.g, &params, menu.glass_style, 1.0);
            }
            let d = menu.g.d2d.clone();
            d.BeginDraw();
            d.SetTransform(&Matrix3x2::identity());
            menu.draw_body(s);
            d.EndDraw(None, None).expect("EndDraw");
            let px = read_back(&menu.g);
            save_png(&px, menu.g.w, menu.g.h, path);
            let _ = DestroyWindow(hwnd);
        }
    }

    /// cargo test --release jumplist_menu_png -- --nocapture
    #[test]
    fn jumplist_menu_png() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        let dir = env!("CARGO_MANIFEST_DIR");
        let win = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
        let item = |id: u32, text: &str, glyph: char| MenuItem { id, text: text.into(), glyph: Some(glyph), checked: false, danger: false, separator: false };
        let sep = || MenuItem { id: 0, text: String::new(), glyph: None, checked: false, danger: false, separator: true };
        let cases: [(&str, String, Option<&str>, &str); 3] = [
            ("jumplist_menu_explorer.png", format!("{win}\\explorer.exe"), None, "Проводник"),
            ("jumplist_menu_word.png", String::new(), Some("Microsoft.Office.WINWORD.EXE.15"), "Документ1 - Word"),
            ("jumplist_menu_chrome.png", String::new(), Some("Chrome"), "Новая вкладка - Google Chrome"),
        ];
        for (name, exe, aumid, win_title) in cases {
            let jl = crate::jumplist::for_app(&exe, aumid);
            let (mut items, extras) = crate::jumplist::menu_from(&jl, 99);
            let jump_n = items.len();
            // дальше обычная часть меню значка (как в dock.rs)
            items.push(item(1000, win_title, '\u{E737}'));
            items.push(sep());
            items.push(item(900, "Новое окно", '\u{E710}'));
            items.push(item(902, "Убрать из Дока", '\u{E77A}'));
            items.push(item(940, "Показать в Проводнике", '\u{E838}'));
            items.push(sep());
            let mut c = item(903, "Закрыть", '\u{E711}');
            c.danger = true;
            items.push(c);
            let opts = crate::jumplist::menu_opts(extras);
            println!("{name}: пунктов списка {jump_n}");
            render_png(items, opts, 1.5, &format!("{dir}\\{name}"), name.contains("chrome"));
        }
    }
}


/// Картинка пункта (BGRA с премультипликацией) в битмап Direct2D.
fn image_bitmap(g: &Gfx, ic: &crate::icons::Icon) -> Option<ID2D1Bitmap1> {
    let props = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT { format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
        dpiX: 96.0,
        dpiY: 96.0,
        bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
        colorContext: std::mem::ManuallyDrop::new(None),
    };
    unsafe { g.d2d.CreateBitmap(D2D_SIZE_U { width: ic.w, height: ic.h }, Some(ic.pixels.as_ptr() as *const _), ic.w * 4, &props).ok() }
}
