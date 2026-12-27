//! Превью окон над значком дока (как в macOS и MyDockFinder): стеклянная панель (DockGlass, жидкая при
//! наведении, как у дока), в ней живые миниатюры окон программы через DWM (DwmRegisterThumbnail) со
//! скруглёнными углами, под каждой заголовок. Наведение на карточку: стеклянная плитка и кнопки справа
//! сверху: «закрепить» (булавка, pins.rs) и «закрыть» (WM_CLOSE; у закреплённых окон её нет).
//! Клик: окно на передний план; средняя кнопка: закрыть (кроме закреплённых).
//!
//! Устройство как у menu.rs: окно WS_POPUP + DirectComposition, состояние в thread_local,
//! действия, которые синхронно шлют сообщения (показ окна, активация чужого окна), делаются после
//! освобождения RefCell. Кадры рисует главный цикл (wants_frames / frame), в покое ноль кадров.
//!
//! Окно одно на монитор: шириной во весь монитор, снизу до края экрана. Лишнее прозрачно, клики
//! ограничены регионом окна и WM_NCHITTEST (вне панели HTTRANSPARENT: мышь уходит доку, он в том же потоке).
//! Окно живёт между показами (спрятано), чтобы не создавать D3D-устройство на каждое наведение.
//!
//! Скругление миниатюр. Проверено (тест probe_thumb_layering, WGC-снимок окна): миниатюра DWM рисуется
//! ПОВЕРХ всего содержимого DirectComposition своего окна (и верхней, и нижней цели), поэтому срезать ей
//! углы в том же окне нельзя. Решение: второе окно «верх» (AquaShellPreviewTop) того же размера, владелец
//! которого основное окно (значит, всегда над ним), без ввода (HTTRANSPARENT, мышь уходит основному окну
//! того же потока). Основное окно после отрисовки копирует свой кадр в текстуру; верхнее рисует эту
//! текстуру только в уголках прямоугольника миниатюры (прямоугольник минус скруглённый, со сглаживанием):
//! уголки закрыты тем же стеклом, что под ними, пиксель в пиксель. Там же, поверх миниатюр, кнопки.
//! Под миниатюрой в основном окне больше нет прозрачной дыры (раньше была на случай «DWM под нами»):
//! прозрачные части чужого окна (своя тень и рамка Telegram, скругления) показывают непрозрачное стекло
//! панели, а не экран за ней, где виднелось само окно («двойное окно»). Источник миниатюры обрезается
//! по видимой рамке DWMWA_EXTENDED_FRAME_BOUNDS (без невидимых рамок изменения размера), с учётом
//! развёрнутых окон и программ без поддержки DPI.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::sync::{mpsc, OnceLock};
use std::time::{Duration, Instant};

use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_numerics::{Matrix3x2, Vector2};

use crate::anim::Spring;
use crate::dockglass::{DockGlass, DockParams, PopupBackdrop, WM_APP_BACKDROP};
use crate::gfx::{color, rect, Gfx};
use crate::settings::{glass_style, GlassStyle};

const CLASS: PCWSTR = w!("AquaShellPreview");
/// верхнее окно: уголки миниатюр и кнопки поверх них
const TOP_CLASS: PCWSTR = w!("AquaShellPreviewTop");
/// внутреннее: закрыть сразу (после паники в обработчике)
const WM_PREVIEW_KILL: u32 = 0x8000 + 0x3F2;
const WM_MOUSELEAVE_: u32 = 0x02A3;
/// присмотр, пока панель видна: курсор ушёл, окно закрылось, заголовок сменился
const T_WATCH: usize = 1;
const WM_PREVIEW_THUMBS: u32 = 0x8000 + 0x3F3;
const WATCH_MS: u32 = 100;
/// курсор в пустоте дольше этого: панель закрывается
const LEAVE_MS: u64 = 250;

// Размеры в логических пикселях (умножаются на масштаб монитора).
/// внутренний отступ панели
const PAD: f32 = 12.0;
/// между карточками
const GAP: f32 = 9.0;
/// отступ миниатюры от края карточки (рамки наведения)
const CARD_PAD: f32 = 9.0;
const TITLE_GAP: f32 = 8.0;
const TITLE_H: f32 = 22.0;
const TITLE_PX: f32 = 13.0;
const RADIUS: f32 = 18.0;
/// скругление карточки (плитки наведения): радиус миниатюры плюс отступ, чтобы углы шли параллельно
const CARD_R: f32 = 19.0;
/// скругление самой картинки окна (как окна macOS)
const THUMB_R: f32 = 11.0;
/// кнопки «закрыть» и «закрепить» справа сверху на миниатюре
const BTN_D: f32 = 20.0;
const BTN_M: f32 = 6.0;
const BTN_GAP: f32 = 5.0;
/// значок булавки у заголовка закреплённого окна
const BADGE_W: f32 = 14.0;
/// запас окна под тень стекла
const SHADOW: f32 = 26.0;
/// отступ панели от края монитора
const EDGE: f32 = 8.0;
/// откуда выезжает панель при появлении
const APPEAR_DY: f32 = 16.0;
const COLS: usize = 5;
/// пропорции рамки миниатюры (высота / ширина): очень широкие и очень высокие окна вписываются
const MIN_ASPECT: f32 = 0.42;
const MAX_ASPECT: f32 = 0.80;
const DEFAULT_ASPECT: f32 = 0.625;
const ICON_PX: f32 = 48.0;
pub(crate) const DEFAULT_THUMB_W: f32 = 280.0;
pub(crate) const DEFAULT_DELAY_MS: u32 = 1200;

// ---------------- настройки ----------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Config {
    pub enabled: bool,
    /// ширина миниатюры, логические px
    pub size: f32,
    pub delay_ms: u32,
    /// жидкое стекло при наведении (общий ключ дока dock_liquid)
    pub liquid: bool,
}

fn parse_config(get: &dyn Fn(&str) -> Option<String>) -> Config {
    let num = |k: &str, d: f32| get(k).and_then(|v| v.trim().parse::<f32>().ok()).filter(|v| v.is_finite()).unwrap_or(d);
    Config {
        enabled: get("dock_preview").map(|v| v.trim() != "0").unwrap_or(true),
        size: num("dock_preview_size", DEFAULT_THUMB_W).clamp(120.0, 360.0),
        delay_ms: num("dock_preview_delay_ms", DEFAULT_DELAY_MS as f32).clamp(0.0, 3000.0) as u32,
        liquid: get("dock_liquid").map(|v| v.trim() != "0").unwrap_or(true),
    }
}

#[cfg(not(test))]
fn store_get(key: &str) -> Option<String> {
    crate::setting(key)
}

/// В тестах настоящие настройки не читаем.
#[cfg(test)]
fn store_get(_key: &str) -> Option<String> {
    None
}

thread_local! {
    static CONFIG: Cell<Option<Config>> = const { Cell::new(None) };
    static STATE: RefCell<Option<Pv>> = const { RefCell::new(None) };
    static SPARE: RefCell<Vec<Pv>> = const { RefCell::new(Vec::new()) };
    static CLASS_OK: Cell<bool> = const { Cell::new(false) };
    static TOP_CLASS_OK: Cell<bool> = const { Cell::new(false) };
    /// верхнее окно текущего превью (для показа и скрытия вне заимствования состояния), 0: нет
    static TOP_HWND: Cell<isize> = const { Cell::new(0) };
    /// панель в экранных координатах, пока видна (для contains_cursor без заимствования состояния)
    static PANEL_SCREEN: Cell<Option<RECT>> = const { Cell::new(None) };
    static SHOWN: Cell<bool> = const { Cell::new(false) };
}

fn config() -> Config {
    CONFIG.with(|c| match c.get() {
        Some(v) => v,
        None => {
            let v = parse_config(&store_get);
            c.set(Some(v));
            v
        }
    })
}

/// Превью включено (ключ dock_preview).
pub fn enabled() -> bool {
    config().enabled
}

/// Задержка наведения перед показом (ключ dock_preview_delay_ms), отрабатывает dock.rs.
pub fn delay_ms() -> u32 {
    config().delay_ms
}

// ---------------- раскладка (чистая математика, покрыта тестами) ----------------

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct R {
    pub l: f32,
    pub t: f32,
    pub r: f32,
    pub b: f32,
}

impl R {
    fn new(l: f32, t: f32, r: f32, b: f32) -> R {
        R { l, t, r, b }
    }
    fn w(&self) -> f32 {
        self.r - self.l
    }
    fn h(&self) -> f32 {
        self.b - self.t
    }
    fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.l && x < self.r && y >= self.t && y < self.b
    }
    fn offset(&self, dx: f32, dy: f32) -> R {
        R::new(self.l + dx, self.t + dy, self.r + dx, self.b + dy)
    }
    /// сжать к центру (схлопывание карточки), k = 1 без изменений
    fn shrink(&self, k: f32) -> R {
        let (cx, cy) = ((self.l + self.r) / 2.0, (self.t + self.b) / 2.0);
        R::new(cx + (self.l - cx) * k, cy + (self.t - cy) * k, cx + (self.r - cx) * k, cy + (self.b - cy) * k)
    }
    fn d2d(&self) -> D2D_RECT_F {
        rect(self.l, self.t, self.r, self.b)
    }
}

/// Карточка в координатах панели (левый верхний угол панели = 0,0).
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct CardLay {
    /// вся карточка (рамка наведения)
    pub card: R,
    /// миниатюра с пропорциями окна (внутри рамки миниатюры)
    pub thumb: R,
    /// строка заголовка
    pub title: R,
    /// кнопка закрытия (справа сверху на миниатюре)
    pub close: R,
    /// кнопка «закрепить» (слева от закрытия)
    pub pin: R,
}

/// Часть карточки под курсором.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Body,
    Close,
    Pin,
}

/// Кнопки справа сверху на миниатюре: (закрыть, закрепить).
fn buttons_for(thumb: R, s: f32) -> (R, R) {
    let d = BTN_D * s;
    let m = BTN_M * s;
    let close = R::new(thumb.r - m - d, thumb.t + m, thumb.r - m, thumb.t + m + d);
    let pin = close.offset(-(d + BTN_GAP * s), 0.0);
    (close, pin)
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Lay {
    pub w: f32,
    pub h: f32,
    /// фактическая ширина миниатюры (меньше заданной, если не влезло)
    pub thumb_w: f32,
    pub rows: usize,
    pub cols: usize,
    pub cards: Vec<CardLay>,
}

/// Раскладка: aspects = высота/ширина окон (0 или мусор = по умолчанию), thumb_w = ширина миниатюры в px,
/// s = масштаб для отступов, max_w/max_h = сколько места есть под панель (px).
/// До COLS в ряд, дальше следующий ряд; неполный ряд по центру. Не влезает: миниатюры уменьшаются.
pub fn layout(aspects: &[f32], thumb_w: f32, s: f32, max_w: f32, max_h: f32) -> Lay {
    let n = aspects.len();
    let (pad, gap, cp, tg, th) = (PAD * s, GAP * s, CARD_PAD * s, TITLE_GAP * s, TITLE_H * s);
    if n == 0 {
        return Lay { w: 2.0 * pad, h: 2.0 * pad, thumb_w, rows: 0, cols: 0, cards: Vec::new() };
    }
    let real: Vec<f32> = aspects.iter().map(|&a| if a.is_finite() && a > 0.05 && a < 20.0 { a } else { DEFAULT_ASPECT }).collect();
    let boxa: Vec<f32> = real.iter().map(|a| a.clamp(MIN_ASPECT, MAX_ASPECT)).collect();
    let cols = n.min(COLS);
    let rows = n.div_ceil(cols);
    let row_max: Vec<f32> = (0..rows).map(|r| boxa[r * cols..((r + 1) * cols).min(n)].iter().cloned().fold(0.0, f32::max)).collect();
    // ширина и высота линейны по ширине миниатюры: fixed + tw * var
    let fixed_w = 2.0 * pad + cols as f32 * 2.0 * cp + (cols as f32 - 1.0) * gap;
    let fixed_h = 2.0 * pad + rows as f32 * (2.0 * cp + tg + th) + (rows as f32 - 1.0) * gap;
    let var_h: f32 = row_max.iter().sum();
    let mut tw = thumb_w.max(1.0);
    if fixed_w + cols as f32 * tw > max_w {
        tw = (max_w - fixed_w) / cols as f32;
    }
    if fixed_h + var_h * tw > max_h {
        tw = tw.min((max_h - fixed_h) / var_h.max(0.01));
    }
    tw = tw.max(40.0 * s).floor();
    let card_w = tw + 2.0 * cp;
    let w = fixed_w + cols as f32 * tw;
    let mut cards = Vec::with_capacity(n);
    let mut y = pad;
    for (r, rm) in row_max.iter().enumerate() {
        let box_h = (rm * tw).round();
        let in_row = ((r + 1) * cols).min(n) - r * cols;
        let row_w = in_row as f32 * card_w + (in_row as f32 - 1.0) * gap;
        let x0 = ((w - row_w) / 2.0).round();
        let card_h = 2.0 * cp + box_h + tg + th;
        for j in 0..in_row {
            let i = r * cols + j;
            let l = x0 + j as f32 * (card_w + gap);
            let card = R::new(l, y, l + card_w, y + card_h);
            // рамка миниатюры: ширина tw, высота по своему окну (не выше ряда), низом к заголовку
            let bh = (boxa[i] * tw).round().min(box_h);
            let bt = y + cp + box_h - bh;
            let (bl, br) = (l + cp, l + cp + tw);
            // само окно вписываем в рамку с его настоящими пропорциями
            let (mut tw2, mut th2) = (tw, tw * real[i]);
            if th2 > bh {
                th2 = bh;
                tw2 = bh / real[i];
            }
            let tx = bl + ((br - bl) - tw2) / 2.0;
            let ty = bt + (bh - th2) / 2.0;
            let thumb = R::new(tx, ty, tx + tw2, ty + th2);
            let title = R::new(l + cp, y + cp + box_h + tg, l + card_w - cp, y + cp + box_h + tg + th);
            let (close, pin) = buttons_for(thumb, s);
            cards.push(CardLay { card, thumb, title, close, pin });
        }
        y += card_h + gap;
    }
    let h = y - gap + pad;
    Lay { w, h, thumb_w: tw, rows, cols, cards }
}

/// Где встанет панель: центр по точке, но целиком внутри [min_l, max_r]. Возвращает левый край.
pub fn place_x(anchor_x: f32, w: f32, min_l: f32, max_r: f32) -> f32 {
    let l = anchor_x - w / 2.0;
    if max_r - min_l <= w {
        return min_l + ((max_r - min_l) - w) / 2.0;
    }
    l.clamp(min_l, max_r - w)
}


// ---------------- состояние ----------------

struct Card {
    hwnd: isize,
    title: Vec<u16>,
    /// миниатюра DWM (0: нет)
    thumb: isize,
    thumb_ready: bool,
    /// окно не свёрнуто и DWM знает его размер: под миниатюрой прозрачная дыра
    live: bool,
    aspect: f32,
    /// часть окна без невидимых рамок изменения размера (координаты окна-источника); None: всё окно
    src: Option<RECT>,
    /// значок программы (для свёрнутых: виден, если у DWM нет кадра)
    icon: Option<ID2D1Bitmap1>,
    /// закреплено (pins.rs): нет крестика, средняя кнопка не закрывает, у заголовка булавка
    pinned: bool,
    /// раскладка карточки из последнего пересчёта, где она была живой (координаты панели)
    cl: CardLay,
    /// появление / схлопывание 0..1
    k: Spring,
    /// левый верхний угол карточки относительно центра-низа панели (px)
    x: Spring,
    y: Spring,
    hov: Spring,
    removing: bool,
    /// когда нажали крестик (окно ещё может спросить «сохранить?»)
    closing: Option<Instant>,
    /// последние отданные DWM свойства (не дёргать DWM без изменений)
    last: Option<(RECT, u8, bool)>,
}

impl Card {
    fn release(&mut self) {
        if self.thumb != 0 {
            unsafe {
                let _ = DwmUnregisterThumbnail(self.thumb);
            }
            self.thumb = 0;
            self.last = None;
        }
    }

    fn settled(&self) -> bool {
        self.k.settled() && self.x.settled() && self.y.settled() && self.hov.settled()
    }
}

impl Drop for Card {
    fn drop(&mut self) {
        self.release();
    }
}

/// Действия после освобождения RefCell (они синхронно шлют сообщения окнам).
#[derive(Default)]
struct Post {
    show_window: bool,
    hide_window: bool,
    activate: Option<isize>,
    close: Option<isize>,
    destroy: bool,
}

/// Верхнее окно: уголки миниатюр (копия кадра основного окна) и кнопки поверх миниатюр. Без ввода.
struct Top {
    hwnd: HWND,
    g: Gfx,
    /// копия последнего кадра основного окна (тот же D3D-девайс потока)
    snap: ID3D11Texture2D,
    snap_brush: ID2D1BitmapBrush1,
    brush: ID2D1SolidColorBrush,
    icon_fmt: IDWriteTextFormat,
    /// в прошлом кадре что-то нарисовали (пустой кадр не повторяем)
    drawn: bool,
}

/// Шрифт со значками Windows 11 (на Windows 10 тот же набор в Segoe MDL2 Assets).
fn icon_font(dw: &IDWriteFactory) -> PCWSTR {
    unsafe {
        let mut coll = None;
        if dw.GetSystemFontCollection(&mut coll, false).is_ok() {
            if let Some(c) = coll {
                let (mut idx, mut exists) = (0u32, windows::core::BOOL(0));
                if c.FindFamilyName(w!("Segoe Fluent Icons"), &mut idx, &mut exists).is_ok() && exists.as_bool() {
                    return w!("Segoe Fluent Icons");
                }
            }
        }
    }
    w!("Segoe MDL2 Assets")
}

fn icon_format(dw: &IDWriteFactory, size: f32) -> Result<IDWriteTextFormat> {
    unsafe {
        let f = dw.CreateTextFormat(icon_font(dw), None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("ru-ru"))?;
        f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
        Ok(f)
    }
}

/// Булавка: контур (не закреплено) и залитая (закреплено), Segoe Fluent Icons / MDL2.
const GLYPH_PIN: &str = "\u{E718}";
const GLYPH_PINNED: &str = "\u{E840}";

impl Top {
    fn new(hwnd: HWND, main: &Gfx, s: f32) -> Result<Top> {
        let g = Gfx::new(hwnd, main.w, main.h)?;
        unsafe {
            let mut td = D3D11_TEXTURE2D_DESC::default();
            main.backbuf.GetDesc(&mut td);
            let sd = D3D11_TEXTURE2D_DESC { Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32, CPUAccessFlags: 0, MiscFlags: 0, ..td };
            let mut snap = None;
            g.d3d.CreateTexture2D(&sd, None, Some(&mut snap))?;
            let snap = snap.ok_or_else(|| windows::core::Error::from(E_POINTER))?;
            let surface: windows::Win32::Graphics::Dxgi::IDXGISurface = windows::core::Interface::cast(&snap)?;
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
                colorContext: std::mem::ManuallyDrop::new(None),
            };
            let bmp = g.d2d.CreateBitmapFromDxgiSurface(&surface, Some(&props))?;
            // пиксель копии ложится ровно на тот же пиксель окна (окна одного размера и места)
            let bprops = D2D1_BITMAP_BRUSH_PROPERTIES1 { extendModeX: D2D1_EXTEND_MODE_CLAMP, extendModeY: D2D1_EXTEND_MODE_CLAMP, interpolationMode: D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR };
            let snap_brush: ID2D1BitmapBrush1 = g.d2d.CreateBitmapBrush(&bmp, Some(&bprops), None)?;
            let brush = g.d2d.CreateSolidColorBrush(&color(1.0, 1.0, 1.0, 1.0), None)?;
            let icon_fmt = icon_format(&g.dwrite, 10.5 * s)?;
            Ok(Top { hwnd, g, snap, snap_brush, brush, icon_fmt, drawn: true })
        }
    }
}

struct Pv {
    hwnd: HWND,
    hmon: isize,
    mon: RECT,
    /// окно в экранных координатах
    win: RECT,
    s: f32,
    cfg: Config,
    visible_mode: bool,
    excluded: bool,
    g: Gfx,
    glass: Option<DockGlass>,
    background: Option<PopupBackdrop>,
    glass_style: GlassStyle,
    pending_thumbs: Option<mpsc::Receiver<Thumbnails>>,
    brush: ID2D1SolidColorBrush,
    title_fmt: IDWriteTextFormat,
    /// значок булавки у заголовка
    badge_fmt: IDWriteTextFormat,
    /// верхнее окно (уголки миниатюр, кнопки); None: не создалось, рисуем без скругления миниатюр
    top: Option<Top>,
    cards: Vec<Card>,
    lay: Lay,
    /// панель (координаты окна): центр по x, низ, ширина, высота
    px: Spring,
    pb: Spring,
    pw: Spring,
    ph: Spring,
    op: Spring,
    dy: Spring,
    /// плавная смена содержимого при переезде на другой значок
    content: Spring,
    /// жидкое стекло: 0 матовое (покой), 1 при наведении на панель (как у дока)
    liquid: Spring,
    /// логически показана (между show и hide)
    shown: bool,
    /// окно на экране (до конца анимации скрытия)
    window_on: bool,
    anchor: (i32, i32),
    hover: Option<isize>,
    hover_part: Part,
    pressed: Option<(isize, Part)>,
    mouse: Option<(f32, f32)>,
    tracking: bool,
    away_since: Option<Instant>,
    watch: bool,
    need_frame: bool,
    last_frame: Instant,
    t0: Instant,
    region: (i32, i32, i32, i32),
    /// тест: не трогаем DWM, захват и регион окна
    test: bool,
}

fn text_format(dw: &IDWriteFactory, size: f32) -> Result<IDWriteTextFormat> {
    unsafe {
        let f = dw.CreateTextFormat(w!("Segoe UI Variable Text"), None, DWRITE_FONT_WEIGHT_MEDIUM, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("ru-ru"))?;
        f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
        let sign = dw.CreateEllipsisTrimmingSign(&f)?;
        let trim = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
        f.SetTrimming(&trim, &sign)?;
        Ok(f)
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
            crate::log("превью: RegisterClassExW не удался");
            return false;
        }
    }
    CLASS_OK.with(|c| c.set(true));
    true
}

/// Верхнее окно без ввода: мышь проходит к основному окну превью (тот же поток), активации нет.
extern "system" fn top_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let r = std::panic::catch_unwind(|| match msg {
        WM_NCHITTEST => Some(LRESULT(HTTRANSPARENT as isize)),
        WM_MOUSEACTIVATE => Some(LRESULT(MA_NOACTIVATE as isize)),
        WM_ERASEBKGND => Some(LRESULT(1)),
        _ => None,
    });
    match r {
        Ok(Some(v)) => v,
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

fn register_top_class(hinst: HINSTANCE) -> bool {
    if TOP_CLASS_OK.with(|c| c.get()) {
        return true;
    }
    unsafe {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(top_wndproc),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: TOP_CLASS,
            ..Default::default()
        };
        if RegisterClassExW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            crate::log("превью: RegisterClassExW (верхнее окно) не удался");
            return false;
        }
    }
    TOP_CLASS_OK.with(|c| c.set(true));
    true
}

/// Верхнее окно поверх основного: тот же прямоугольник, владелец = основное (всегда над ним).
fn create_top(hinst: HINSTANCE, owner: HWND, win: RECT, ex_extra: WINDOW_EX_STYLE) -> Option<HWND> {
    if !register_top_class(hinst) {
        return None;
    }
    unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP | ex_extra,
            TOP_CLASS,
            w!("AquaShell Preview Top"),
            WS_POPUP,
            win.left,
            win.top,
            win.right - win.left,
            win.bottom - win.top,
            Some(owner),
            None,
            Some(hinst),
            None,
        )
        .map_err(|e| crate::log(&format!("превью: верхнее окно не создалось: {e}")))
        .ok()
    }
}

fn monitor_info(hmon: HMONITOR) -> (RECT, f32) {
    let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    let mut dx = 96u32;
    let mut dy = 96u32;
    unsafe {
        let _ = GetMonitorInfoW(hmon, &mut mi);
        let _ = GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
    }
    (mi.rcMonitor, (dx as f32 / 96.0).max(0.5))
}

fn hwnd_of(h: isize) -> HWND {
    HWND(h as *mut c_void)
}

fn class_of(h: HWND) -> String {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(h, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// Курсор над доком или его меню (эти окна в нашем потоке; регион дока WindowFromPoint учитывает).
fn cursor_over_dock(pt: POINT) -> bool {
    let h = unsafe { WindowFromPoint(pt) };
    if h.0.is_null() {
        return false;
    }
    let root = unsafe { GetAncestor(h, GA_ROOT) };
    let c = class_of(if root.0.is_null() { h } else { root });
    c == "AquaShellDock" || c == "AquaShellMenu"
}

/// Высота окна: место под панель (не меньше двух рядов при текущем размере, не больше 70% монитора),
/// запас под тень и выезд, и всё ниже точки привязки до края экрана.
fn window_height(cfg: &Config, s: f32, mon: RECT, anchor_y: i32, rows_needed: usize) -> i32 {
    let rows = rows_needed.clamp(2, 4) as f32;
    let row = cfg.size * s * MAX_ASPECT + (2.0 * CARD_PAD + TITLE_GAP + TITLE_H + GAP) * s;
    let panel = 2.0 * PAD * s + rows * row;
    let mon_h = (mon.bottom - mon.top) as f32;
    let above = panel.min(mon_h * 0.7) + (SHADOW + APPEAR_DY) * s;
    (above + (mon.bottom - anchor_y).max(0) as f32).ceil() as i32
}

/// Видимая часть окна в его же координатах: без невидимых рамок изменения размера Windows 10/11
/// (иначе по краям миниатюры прозрачная полоса). sz: размер источника по DWM.
fn visible_part(h: HWND, sz: SIZE) -> Option<RECT> {
    let mut wr = RECT::default();
    let mut fb = RECT::default();
    unsafe {
        GetWindowRect(h, &mut wr).ok()?;
        DwmGetWindowAttribute(h, DWMWA_EXTENDED_FRAME_BOUNDS, &mut fb as *mut RECT as *mut c_void, std::mem::size_of::<RECT>() as u32).ok()?;
    }
    crop_rect(wr, fb, sz)
}

/// Чистая часть visible_part: fb внутри wr, рамки не толще 40 px. Источник DWM бывает трёх размеров:
/// как окно (режем невидимые рамки), как видимая рамка (развёрнутые окна: DWM уже отрезал, не трогаем),
/// как окно в другом масштабе (программа без поддержки DPI: рамки пересчитываем в масштаб источника).
type Thumbnails = Vec<(isize, Option<Thumbnail>)>;

struct Thumbnail {
    id: isize,
    aspect: f32,
    live: bool,
    crop: Option<RECT>,
}

impl Thumbnail {
    fn load(dst: HWND, source: isize) -> Option<Self> {
        let hwnd = hwnd_of(source);
        let minimized = unsafe { IsIconic(hwnd).as_bool() };
        let id = unsafe { DwmRegisterThumbnail(dst, hwnd) }.ok()?;
        let mut result = Self { id, aspect: DEFAULT_ASPECT, live: false, crop: None };
        if let Ok(size) = unsafe { DwmQueryThumbnailSourceSize(id) } {
            if size.cx >= 64 && size.cy >= 48 {
                result.crop = if minimized { None } else { visible_part(hwnd, size) };
                let (w, h) = result.crop.map(|r| (r.right - r.left, r.bottom - r.top)).unwrap_or((size.cx, size.cy));
                result.aspect = h as f32 / w.max(1) as f32;
                result.live = !minimized;
            }
        }
        Some(result)
    }
}

impl Drop for Thumbnail {
    fn drop(&mut self) {
        if self.id != 0 {
            unsafe { let _ = DwmUnregisterThumbnail(self.id); }
        }
    }
}

fn request_thumbnails(dst: isize, wins: Vec<isize>) -> Option<mpsc::Receiver<Thumbnails>> {
    type Job = (isize, Vec<isize>, mpsc::Sender<Thumbnails>);
    static WORKER: OnceLock<Option<mpsc::SyncSender<Job>>> = OnceLock::new();
    let worker = WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<Job>(2);
        std::thread::Builder::new().name("preview-thumbnails".into()).spawn(move || {
            while let Ok((dst, wins, reply)) = rx.recv() {
                let hwnd = hwnd_of(dst);
                let loaded = wins.into_iter().map(|h| (h, Thumbnail::load(hwnd, h))).collect();
                if reply.send(loaded).is_ok() {
                    unsafe { let _ = PostMessageW(Some(hwnd), WM_PREVIEW_THUMBS, WPARAM(0), LPARAM(0)); }
                }
            }
        }).ok().map(|_| tx)
    }).as_ref()?;
    let (tx, rx) = mpsc::channel();
    worker.try_send((dst, wins, tx)).ok()?;
    Some(rx)
}

fn crop_rect(wr: RECT, fb: RECT, sz: SIZE) -> Option<RECT> {
    let r = RECT { left: fb.left - wr.left, top: fb.top - wr.top, right: fb.right - wr.left, bottom: fb.bottom - wr.top };
    let (ww, wh) = (wr.right - wr.left, wr.bottom - wr.top);
    let (fw, fh) = (fb.right - fb.left, fb.bottom - fb.top);
    if ww <= 0 || wh <= 0 || sz.cx <= 0 || sz.cy <= 0 {
        return None;
    }
    let sane = r.left >= 0 && r.top >= 0 && r.right <= ww && r.bottom <= wh && r.left <= 40 && r.top <= 40 && ww - r.right <= 40 && wh - r.bottom <= 40;
    let changed = r.left != 0 || r.top != 0 || r.right != ww || r.bottom != wh;
    if !sane || !changed {
        return None;
    }
    // источник уже без рамок
    if (fw - sz.cx).abs() <= 2 && (fh - sz.cy).abs() <= 2 {
        return None;
    }
    let same = (ww - sz.cx).abs() <= 2 && (wh - sz.cy).abs() <= 2;
    let out = if same {
        r
    } else {
        let (kx, ky) = (sz.cx as f32 / ww as f32, sz.cy as f32 / wh as f32);
        if !(0.4..=3.0).contains(&kx) || (kx - ky).abs() > 0.02 {
            return None;
        }
        let sc = |v: i32, k: f32| (v as f32 * k).round() as i32;
        RECT { left: sc(r.left, kx), top: sc(r.top, ky), right: sc(r.right, kx).min(sz.cx), bottom: sc(r.bottom, ky).min(sz.cy) }
    };
    (out.right - out.left >= 32 && out.bottom - out.top >= 32).then_some(out)
}

/// Уголки прямоугольника: сам прямоугольник минус скруглённый с радиусом rad (сглаженная дуга при заливке).
fn corner_geometry(f: &ID2D1Factory1, r: D2D_RECT_F, rad: f32) -> Option<ID2D1PathGeometry1> {
    unsafe {
        let outer = f.CreateRectangleGeometry(&r).ok()?;
        let inner = f.CreateRoundedRectangleGeometry(&D2D1_ROUNDED_RECT { rect: r, radiusX: rad, radiusY: rad }).ok()?;
        let path = f.CreatePathGeometry().ok()?;
        let sink = path.Open().ok()?;
        outer.CombineWithGeometry(&inner, D2D1_COMBINE_MODE_EXCLUDE, None, D2D1_DEFAULT_FLATTENING_TOLERANCE, &sink).ok()?;
        sink.Close().ok()?;
        Some(path)
    }
}

fn round_rect(r: R) -> RECT {
    RECT { left: r.l.round() as i32, top: r.t.round() as i32, right: r.r.round() as i32, bottom: r.b.round() as i32 }
}

/// Пружина с новыми параметрами, но с той же позицией и скоростью.
fn retune(sp: &Spring, response: f32, damping: f32, target: f32) -> Spring {
    let mut n = Spring::unit(sp.value, response, damping);
    n.velocity = sp.velocity;
    n.target = target;
    n
}

impl Pv {
    #[allow(clippy::too_many_arguments)]
    fn new(hwnd: HWND, top_hwnd: Option<HWND>, hmon: isize, mon: RECT, win: RECT, s: f32, cfg: Config, visible_mode: bool, test: bool) -> Result<Pv> {
        let (w, h) = ((win.right - win.left) as u32, (win.bottom - win.top) as u32);
        let g = Gfx::new(hwnd, w, h)?;
        let top = top_hwnd.and_then(|th| match Top::new(th, &g, s) {
            Ok(t) => Some(t),
            Err(e) => {
                crate::log(&format!("превью: верхнее окно без графики, миниатюры без скругления: {e}"));
                unsafe {
                    let _ = DestroyWindow(th);
                }
                None
            }
        });
        let excluded = if !visible_mode && !test {
            unsafe {
                let main = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE).is_ok();
                let overlay = top.as_ref().is_none_or(|t| SetWindowDisplayAffinity(t.hwnd, WDA_EXCLUDEFROMCAPTURE).is_ok());
                main && overlay
            }
        } else {
            false
        };
        let glass = DockGlass::new(&g).ok();
        let brush = unsafe { g.d2d.CreateSolidColorBrush(&color(1.0, 1.0, 1.0, 1.0), None)? };
        let title_fmt = text_format(&g.dwrite, TITLE_PX * s)?;
        let badge_fmt = icon_format(&g.dwrite, 10.0 * s)?;
        let now = Instant::now();
        Ok(Pv {
            hwnd,
            hmon,
            mon,
            win,
            s,
            cfg,
            visible_mode,
            excluded,
            g,
            glass,
            background: None,
            glass_style: if test { GlassStyle::Liquid } else { GlassStyle::Plain },
            pending_thumbs: None,
            brush,
            title_fmt,
            badge_fmt,
            top,
            cards: Vec::new(),
            lay: Lay::default(),
            px: Spring::apple(0.0, 0.32, 0.86),
            pb: Spring::apple(0.0, 0.32, 0.86),
            pw: Spring::apple(0.0, 0.32, 0.86),
            ph: Spring::apple(0.0, 0.32, 0.86),
            op: Spring::unit(0.0, 0.18, 1.0),
            dy: Spring::apple(0.0, 0.30, 0.72),
            content: Spring::unit(1.0, 0.20, 1.0),
            liquid: Spring::unit(0.0, 0.35, 1.0),
            shown: false,
            window_on: false,
            anchor: (0, 0),
            hover: None,
            hover_part: Part::Body,
            pressed: None,
            mouse: None,
            tracking: false,
            away_since: None,
            watch: false,
            need_frame: false,
            last_frame: now,
            t0: now,
            region: (0, 0, 0, 0),
            test,
        })
    }

    fn animating(&self) -> bool {
        self.need_frame
            || !self.px.settled()
            || !self.pb.settled()
            || !self.pw.settled()
            || !self.ph.settled()
            || !self.op.settled()
            || !self.dy.settled()
            || !self.content.settled()
            || !self.liquid.settled()
            || self.background.as_ref().is_some_and(|b| b.fading_at(self.last_frame))
            || self.cards.iter().any(|c| !c.settled())
    }

    fn wants_frames(&self) -> bool {
        self.window_on && self.animating()
    }

    /// Что-то поменялось: если до этого был покой, первый шаг пружин не прыгает на 50 мс.
    fn kick(&mut self) {
        if !self.animating() {
            self.last_frame = Instant::now();
        }
        self.need_frame = true;
    }

    fn make_bitmap(&self, ic: &crate::icons::Icon) -> Option<ID2D1Bitmap1> {
        if ic.w == 0 || ic.h == 0 || ic.pixels.len() < (ic.w * ic.h * 4) as usize {
            return None;
        }
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            colorContext: std::mem::ManuallyDrop::new(None),
        };
        unsafe { self.g.d2d.CreateBitmap(D2D_SIZE_U { width: ic.w, height: ic.h }, Some(ic.pixels.as_ptr() as *const _), ic.w * 4, &props).ok() }
    }

    fn new_card(&self, hwnd: isize, title: &str) -> Card {
        Card {
            hwnd,
            title: title.encode_utf16().collect(),
            thumb: 0,
            thumb_ready: false,
            live: false,
            aspect: DEFAULT_ASPECT,
            src: None,
            icon: None,
            pinned: !self.test && crate::pins::is_pinned(hwnd),
            cl: CardLay::default(),
            k: Spring::unit(0.0, 0.26, 0.9),
            x: Spring::apple(0.0, 0.30, 0.88),
            y: Spring::apple(0.0, 0.30, 0.88),
            hov: Spring::unit(0.0, 0.12, 1.0),
            removing: false,
            closing: None,
            last: None,
        }
    }

    fn queue_thumbnails(&mut self) {
        if self.test || !self.shown || self.pending_thumbs.is_some() {
            return;
        }
        let wins: Vec<_> = self.cards.iter().filter(|c| !c.removing && !c.thumb_ready).map(|c| c.hwnd).collect();
        if !wins.is_empty() {
            self.pending_thumbs = request_thumbnails(self.hwnd.0 as isize, wins);
        }
    }

    fn load_thumbnails(&mut self) {
        use mpsc::TryRecvError;
        let Some(rx) = &self.pending_thumbs else { return };
        let items = match rx.try_recv() {
            Ok(items) => items,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                self.pending_thumbs = None;
                return;
            }
        };
        self.pending_thumbs = None;
        if !self.shown {
            return;
        }
        let mut changed = false;
        for (hwnd, thumbnail) in items {
            if let Some(card) = self.cards.iter_mut().find(|c| c.hwnd == hwnd && !c.removing && !c.thumb_ready) {
                card.thumb_ready = true;
                if let Some(mut thumb) = thumbnail {
                    card.thumb = std::mem::take(&mut thumb.id);
                    card.aspect = thumb.aspect;
                    card.live = thumb.live;
                    card.src = thumb.crop;
                    changed = true;
                }
            }
        }
        if changed {
            self.relayout(false);
            self.kick();
        }
        self.queue_thumbnails();
    }

    fn max_panel(&self) -> (f32, f32) {
        let s = self.s;
        let max_w = (self.mon.right - self.mon.left) as f32 - 2.0 * EDGE * s;
        let max_h = (self.anchor.1 - self.win.top) as f32 - (SHADOW + APPEAR_DY) * s;
        (max_w.max(100.0), max_h.max(80.0))
    }

    /// Пересчитать раскладку живых карточек и цели пружин. snap: без анимации (первый показ).
    fn relayout(&mut self, snap: bool) {
        let s = self.s;
        let alive: Vec<usize> = (0..self.cards.len()).filter(|&i| !self.cards[i].removing).collect();
        let aspects: Vec<f32> = alive.iter().map(|&i| self.cards[i].aspect).collect();
        let (max_w, max_h) = self.max_panel();
        let lay = layout(&aspects, self.cfg.size * s, s, max_w, max_h);
        let min_l = (self.mon.left - self.win.left) as f32 + EDGE * s;
        let max_r = (self.mon.right - self.win.left) as f32 - EDGE * s;
        let ax = (self.anchor.0 - self.win.left) as f32;
        let l = place_x(ax, lay.w, min_l, max_r);
        let cx = l + lay.w / 2.0;
        let bottom = (self.anchor.1 - self.win.top) as f32;
        for (j, &i) in alive.iter().enumerate() {
            let cl = lay.cards[j];
            let c = &mut self.cards[i];
            c.cl = cl;
            // относительно центра-низа панели: карточки едут вместе с панелью
            let (tx, ty) = (cl.card.l - lay.w / 2.0, cl.card.t - lay.h);
            if snap || c.k.value < 0.02 {
                c.x.snap(tx);
                c.y.snap(ty);
            } else {
                c.x.set(tx);
                c.y.set(ty);
            }
        }
        for (sp, v) in [(&mut self.px, cx), (&mut self.pb, bottom), (&mut self.pw, lay.w), (&mut self.ph, lay.h)] {
            if snap {
                sp.snap(v);
            } else {
                sp.set(v);
            }
        }
        self.lay = lay;
        self.kick();
    }

    /// Панель сейчас (координаты окна), с выездом.
    fn panel(&self) -> R {
        let (w, h) = (self.pw.value.max(0.0), self.ph.value.max(0.0));
        let b = self.pb.value + self.dy.value;
        R::new(self.px.value - w / 2.0, b - h, self.px.value + w / 2.0, b)
    }

    /// Прямоугольники карточки сейчас (координаты окна) с учётом схлопывания.
    fn card_now(&self, c: &Card) -> CardLay {
        let ox = self.px.value + c.x.value - c.cl.card.l;
        let oy = self.pb.value + self.dy.value + c.y.value - c.cl.card.t;
        let k = 0.6 + 0.4 * c.k.value.clamp(0.0, 1.0);
        let card = c.cl.card.offset(ox, oy);
        let (cx, cy) = ((card.l + card.r) / 2.0, (card.t + card.b) / 2.0);
        let sh = |r: R| {
            let r = r.offset(ox, oy);
            R::new(cx + (r.l - cx) * k, cy + (r.t - cy) * k, cx + (r.r - cx) * k, cy + (r.b - cy) * k)
        };
        let thumb = sh(c.cl.thumb);
        // кнопки не сжимаются вместе с карточкой, а держатся за её угол
        let (close, pin) = buttons_for(thumb, self.s);
        CardLay { card: card.shrink(k), thumb, title: sh(c.cl.title), close, pin }
    }

    /// Непрозрачность карточки (панель, смена содержимого, схлопывание, нажатый крестик).
    fn card_alpha(&self, c: &Card) -> f32 {
        let a = self.op.value.clamp(0.0, 1.0) * self.content.value.clamp(0.0, 1.0) * c.k.value.clamp(0.0, 1.0);
        if c.closing.is_some() {
            a * 0.55
        } else {
            a
        }
    }

    /// Карточка под точкой (координаты окна): (окно, часть). Крестика у закреплённых нет: там тело.
    fn hit(&self, x: f32, y: f32) -> Option<(isize, Part)> {
        if !self.shown || !self.panel().contains(x, y) {
            return None;
        }
        let s = self.s;
        let e = 2.0 * s;
        let near = |b: R| R::new(b.l - e, b.t - e, b.r + e, b.b + e).contains(x, y);
        for c in self.cards.iter().filter(|c| !c.removing && c.k.value > 0.5) {
            let r = self.card_now(c);
            if r.card.contains(x, y) {
                // кнопки рисуются только на достаточно крупной миниатюре (как в draw_buttons)
                let has_btns = r.thumb.w() >= BTN_D * s * 1.5 && r.thumb.h() >= BTN_D * s * 1.5;
                let part = if has_btns && !c.pinned && near(r.close) {
                    Part::Close
                } else if has_btns && near(r.pin) {
                    Part::Pin
                } else {
                    Part::Body
                };
                return Some((c.hwnd, part));
            }
        }
        None
    }

    fn set_hover(&mut self, h: Option<(isize, Part)>) {
        let (hw, hp) = match h {
            Some((w, p)) => (Some(w), p),
            None => (None, Part::Body),
        };
        if hw == self.hover && hp == self.hover_part {
            return;
        }
        self.hover = hw;
        self.hover_part = hp;
        for c in self.cards.iter_mut() {
            c.hov.set(if Some(c.hwnd) == hw { 1.0 } else { 0.0 });
        }
        self.kick();
    }

    fn start_watch(&mut self) {
        if !self.watch && !self.test {
            unsafe {
                SetTimer(Some(self.hwnd), T_WATCH, WATCH_MS, None);
            }
            self.watch = true;
        }
    }

    fn stop_watch(&mut self) {
        if self.watch {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), T_WATCH);
            }
            self.watch = false;
        }
    }

    /// Принять кадр из захвата монитора или снимок, сделанный перед показом.
    fn refresh_backdrop(&mut self) {
        if let (Some(gl), Some(background)) = (&self.glass, &mut self.background) {
            if background.update(gl, &self.g) {
                self.kick();
            }
        }
    }

    fn apply_glass_style(&mut self, style: GlassStyle) {
        self.glass_style = style;
        if style == GlassStyle::Plain {
            self.background = None;
        } else if let Some(glass) = self.glass.as_ref().filter(|_| self.background.is_none()) {
            let hmon = HMONITOR(self.hmon as *mut _);
            self.background = if self.window_on {
                PopupBackdrop::while_visible(&self.g, glass, hmon, self.mon, self.hwnd, self.win, self.excluded)
            } else {
                PopupBackdrop::new(&self.g, hmon, self.mon, self.hwnd, [self.win.left, self.win.top], self.excluded, Some(self.win))
            };
            self.refresh_backdrop();
        }
    }

    fn show(&mut self, ax: i32, ay: i32, wins: Vec<(isize, String)>, cfg: Config, post: &mut Post) {
        let s = self.s;
        self.cfg = cfg;
        let was_visible = self.shown && self.window_on;
        let fading = !self.shown && self.window_on;
        let same_anchor = self.anchor == (ax, ay);
        self.anchor = (ax, ay);
        let overlap = was_visible && self.cards.iter().any(|c| !c.removing && wins.iter().any(|w| w.0 == c.hwnd));
        self.pending_thumbs = None;
        let mut old: Vec<Card> = std::mem::take(&mut self.cards);
        if !overlap {
            // другая программа (или новое появление): старые миниатюры сразу освобождаем
            old.clear();
        }
        let mut cards: Vec<Card> = Vec::with_capacity(wins.len());
        for (h, t) in &wins {
            if *h == 0 || cards.iter().any(|c| c.hwnd == *h) {
                continue;
            }
            if let Some(pos) = old.iter().position(|c| c.hwnd == *h && !c.removing) {
                let mut c = old.remove(pos);
                if !t.trim().is_empty() {
                    c.title = t.encode_utf16().collect();
                }
                if !self.test {
                    c.pinned = crate::pins::is_pinned(c.hwnd);
                }
                cards.push(c);
            } else {
                let mut c = self.new_card(*h, t);
                if overlap {
                    c.k.set(1.0);
                } else {
                    c.k.snap(1.0);
                }
                cards.push(c);
            }
        }
        // ушедшие из списка схлопываются
        for mut c in old {
            if !c.removing {
                c.removing = true;
                c.k.set(0.0);
            }
            cards.push(c);
        }
        self.cards = cards;
        if self.cards.iter().all(|c| c.removing) {
            self.hide();
            return;
        }
        if !self.test {
            self.apply_glass_style(glass_style("preview"));
        }
        if !was_visible {
            self.relayout(true);
            if !fading {
                self.op.snap(0.72);
                self.dy.snap(APPEAR_DY * s);
            }
            // быстрое появление: прозрачность и выезд снизу вверх пружиной
            self.op = retune(&self.op, 0.18, 1.0, 1.0);
            self.dy.set(0.0);
            self.content.snap(1.0);
            for c in self.cards.iter_mut() {
                c.k.snap(1.0);
                c.hov.snap(0.0);
            }
            self.hover = None;
            self.hover_part = Part::Body;
            self.pressed = None;
            self.liquid.snap(0.0);
            self.region = (0, 0, 0, 0);
            self.t0 = Instant::now();
            if !self.window_on {
                post.show_window = true;
            }
            self.window_on = true;
        } else {
            self.relayout(false);
            if !overlap && !same_anchor {
                // переезд на другой значок: панель едет, содержимое проявляется
                self.content.snap(0.15);
                self.content.set(1.0);
            }
        }
        self.shown = true;
        SHOWN.with(|v| v.set(true));
        self.away_since = None;
        self.start_watch();
        // первый кадр до показа окна: появляется сразу, без пустого кадра
        self.need_frame = true;
        self.last_frame = Instant::now();
        self.step(0.016);
        if !self.render() {
            post.destroy = true;
        }
    }

    fn hide(&mut self) {
        if !self.shown {
            return;
        }
        self.shown = false;
        SHOWN.with(|v| v.set(false));
        self.stop_watch();
        self.set_hover(None);
        self.pressed = None;
        self.liquid.set(0.0);
        self.op = retune(&self.op, 0.16, 1.0, 0.0);
        self.dy.set(6.0 * self.s);
        self.pending_thumbs = None;
        self.kick();
    }

    /// Конец скрытия: миниатюры освобождены, окно спрятано, таймеров нет.
    fn finish_hide(&mut self, post: &mut Post) {
        self.shown = false;
        SHOWN.with(|v| v.set(false));
        self.pending_thumbs = None;
        self.cards.clear();
        self.stop_watch();
        self.window_on = false;
        self.need_frame = false;
        self.background = None;
        self.op.snap(0.0);
        self.dy.snap(0.0);
        self.mouse = None;
        self.tracking = false;
        PANEL_SCREEN.with(|p| p.set(None));
        post.hide_window = true;
    }

    fn step(&mut self, dt: f32) {
        for sp in [&mut self.px, &mut self.pb, &mut self.pw, &mut self.ph, &mut self.op, &mut self.dy, &mut self.content, &mut self.liquid] {
            sp.step(dt);
        }
        for c in self.cards.iter_mut() {
            for sp in [&mut c.k, &mut c.x, &mut c.y, &mut c.hov] {
                sp.step(dt);
            }
        }
        // схлопнувшиеся убираем (Drop освобождает миниатюру)
        self.cards.retain(|c| !(c.removing && c.k.value < 0.02));
    }

    fn frame(&mut self, post: &mut Post) {
        let now = Instant::now();
        let dt = now.duration_since(self.last_frame).as_secs_f32().clamp(0.0, 0.05);
        self.last_frame = now;
        self.need_frame = false;
        self.step(dt);
        if !self.shown && (self.op.value <= 0.01 || (self.op.settled() && self.op.target <= 0.0)) {
            self.finish_hide(post);
            return;
        }
        if !self.render() {
            post.destroy = true;
        }
    }

    fn fill_rr(&self, r: R, radius: f32, c: D2D1_COLOR_F) {
        unsafe {
            self.brush.SetColor(&c);
            let rr = D2D1_ROUNDED_RECT { rect: r.d2d(), radiusX: radius, radiusY: radius };
            self.g.d2d.FillRoundedRectangle(&rr, &self.brush);
        }
    }

    fn stroke_rr(&self, r: R, radius: f32, c: D2D1_COLOR_F, width: f32) {
        unsafe {
            self.brush.SetColor(&c);
            let rr = D2D1_ROUNDED_RECT { rect: r.d2d(), radiusX: radius, radiusY: radius };
            self.g.d2d.DrawRoundedRectangle(&rr, &self.brush, width, None);
        }
    }

    /// Нарисовать кадр и раздать DWM положения миниатюр. false: отрисовка сломалась.
    fn render(&mut self) -> bool {
        let s = self.s;
        let op = self.op.value.clamp(0.0, 1.0);
        let p = self.panel();
        let radius = (RADIUS * s).min(p.h() / 2.0).max(0.0);
        let lq = self.liquid.value.clamp(0.0, 1.0);
        let glass = &self.glass;
        let mix = if self.test && glass.is_some() { 1.0 } else { self.background.as_ref().map_or(0.0, PopupBackdrop::mix) };
        let card_mix = if self.glass_style == GlassStyle::Liquid { mix } else { 0.0 };
        let rects: Vec<(CardLay, f32)> = self.cards.iter().map(|c| (self.card_now(c), self.card_alpha(c))).collect();
        let (cr, tr_, icon_px) = (CARD_R * s, THUMB_R * s, ICON_PX * s);
        self.g.clear();
        if op > 0.003 && p.w() > 2.0 && p.h() > 2.0 {
            if let Some(gl) = glass {
                let time = self.t0.elapsed().as_secs_f32();
                let mouse = self.mouse.map(|m| [m.0, m.1]).unwrap_or([-1.0, -1.0]);
                let params = DockParams {
                    view_size: [self.g.w as f32, self.g.h as f32],
                    panel_center: [(p.l + p.r) / 2.0, (p.t + p.b) / 2.0],
                    panel_half: [p.w() / 2.0, p.h() / 2.0],
                    radius,
                    liquid: 0.82 + 0.18 * lq,
                    time,
                    dpi: s,
                    mouse,
                    opacity: op,
                    ..Default::default()
                };
                gl.draw_popup(&self.g, &params, self.glass_style, mix);
                if card_mix > 0.003 {
                    // Линза под курсором в режиме Liquid Glass.
                    for (c, (r, a)) in self.cards.iter().zip(&rects) {
                        let hv = c.hov.value.clamp(0.0, 1.0);
                        if hv < 0.003 || *a < 0.003 || r.card.w() < 4.0 {
                            continue;
                        }
                        let card = DockParams {
                            panel_center: [(r.card.l + r.card.r) / 2.0, (r.card.t + r.card.b) / 2.0],
                            panel_half: [r.card.w() / 2.0, r.card.h() / 2.0],
                            radius: cr.min(r.card.h() / 2.0),
                            liquid: 0.90 + 0.10 * lq,
                            opacity: hv * a * 0.92,
                            ..params
                        };
                        gl.draw_popup(&self.g, &card, self.glass_style, card_mix);
                    }
                }
            }
        }
        let d = self.g.d2d.clone();
        let res = unsafe {
            d.BeginDraw();
            d.SetTransform(&Matrix3x2::identity());
            if op > 0.003 {
                if glass.is_none() {
                    // запасная панель без шейдера
                    self.fill_rr(p, radius, color(0.11, 0.11, 0.12, 0.96 * op));
                    self.stroke_rr(p, radius, color(1.0, 1.0, 1.0, 0.10 * op), 1.0);
                }
                // 1) подложки: подсветка наведения (без стекла), тёмная подложка живых миниатюр, заглушки свёрнутых
                for (c, (r, a)) in self.cards.iter().zip(&rects) {
                    let a = *a;
                    if a < 0.003 {
                        continue;
                    }
                    let hv = c.hov.value.clamp(0.0, 1.0);
                    if hv > 0.003 {
                        self.fill_rr(r.card, cr, color(1.0, 1.0, 1.0, 0.10 * hv * a * (1.0 - card_mix)));
                    }
                    let rc = round_rect(r.thumb);
                    let tb = R::new(rc.left as f32, rc.top as f32, rc.right as f32, rc.bottom as f32);
                    // под живой миниатюрой ничего не рисуем: DWM кладёт её поверх нашего слоя, и прозрачные
                    // места чужого окна (своя тень Telegram) показывают непрозрачное стекло, а не экран
                    if !c.live {
                        self.fill_rr(tb, tr_, color(1.0, 1.0, 1.0, 0.07 * a));
                        let k = (r.thumb.w() / c.cl.thumb.w().max(1.0)).clamp(0.0, 1.0);
                        let sz = (icon_px * k).min(r.thumb.h() * 0.7);
                        let (cx, cy) = ((r.thumb.l + r.thumb.r) / 2.0, (r.thumb.t + r.thumb.b) / 2.0);
                        let ir = R::new(cx - sz / 2.0, cy - sz / 2.0, cx + sz / 2.0, cy + sz / 2.0);
                        match &c.icon {
                            Some(bmp) => d.DrawBitmap(bmp, Some(&ir.d2d()), a, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None),
                            None => self.fill_rr(ir, sz * 0.22, color(1.0, 1.0, 1.0, 0.14 * a)),
                        }
                    }
                }
                // 2) рамка наведения и заголовок (вне миниатюры), булавка у закреплённых
                for (c, (r, a)) in self.cards.iter().zip(&rects) {
                    let a = *a;
                    if a < 0.003 {
                        continue;
                    }
                    let hv = c.hov.value.clamp(0.0, 1.0);
                    if hv > 0.003 {
                        let e = 0.75 * s;
                        self.stroke_rr(R::new(r.card.l + e, r.card.t + e, r.card.r - e, r.card.b - e), cr - e, color(1.0, 1.0, 1.0, 0.22 * hv * a), 1.0 * s);
                    }
                    let badge = if c.pinned { BADGE_W * s } else { 0.0 };
                    let inset = 5.0 * s;
                    let mut tr = R::new(r.title.l + inset + badge, r.title.t, r.title.r - inset - badge, r.title.b);
                    if tr.w() > 4.0 {
                        self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.88 * a));
                        d.DrawText(&c.title, &self.title_fmt, &tr.d2d(), &self.brush, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
                    }
                    if c.pinned {
                        // булавка вплотную слева от текста (текст по центру строки)
                        let tw = self.g.dwrite.CreateTextLayout(&c.title, &self.title_fmt, tr.w().max(1.0), tr.h().max(1.0)).ok().map(|l| {
                            let mut m = DWRITE_TEXT_METRICS::default();
                            let _ = l.GetMetrics(&mut m);
                            m.width
                        });
                        let tw = tw.unwrap_or(tr.w()).min(tr.w()).max(0.0);
                        let x1 = ((tr.l + tr.r) / 2.0 - tw / 2.0 - 2.0 * s).max(r.title.l + badge);
                        tr = R::new(x1 - badge, r.title.t, x1, r.title.b);
                        let glyph: Vec<u16> = GLYPH_PINNED.encode_utf16().collect();
                        self.brush.SetColor(&color(0.039, 0.518, 1.0, 0.95 * a));
                        d.DrawText(&glyph, &self.badge_fmt, &tr.d2d(), &self.brush, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
                    }
                }
                // нет верхнего окна: кнопки здесь (лягут под миниатюру DWM, но хоть видны над свёрнутыми)
                if self.top.is_none() {
                    for (c, (r, a)) in self.cards.iter().zip(&rects) {
                        self.draw_buttons(&d, &self.brush, &self.badge_fmt, c, r, *a);
                    }
                }
                // тонкий ободок панели
                self.stroke_rr(R::new(p.l + 0.5, p.t + 0.5, p.r - 0.5, p.b - 0.5), (radius - 0.5).max(0.0), color(1.0, 1.0, 1.0, 0.10 * op), 1.0);
            }
            d.EndDraw(None, None)
        };
        if let Err(e) = res {
            crate::log(&format!("превью: EndDraw: {e}"));
            return false;
        }
        // кадр основного окна для уголков верхнего (до Present: во flip-модели буфер 0 потом другой)
        if let Some(t) = &self.top {
            unsafe {
                self.g.ctx.CopyResource(&t.snap, &self.g.backbuf);
            }
        }
        if !self.test {
            // в тесте не показываем: во flip-модели после Present буфер 0 уже следующий
            self.g.present();
        }
        if !self.render_top(&rects, op) {
            return false;
        }
        self.update_thumbs(&rects);
        self.update_region(p);
        true
    }

    /// Кнопки карточки (закрепить, закрыть) справа сверху на миниатюре; видны при наведении на карточку.
    /// Закреплённое окно: булавка видна всегда (синяя), крестика нет.
    fn draw_buttons(&self, d: &ID2D1DeviceContext, brush: &ID2D1SolidColorBrush, fmt: &IDWriteTextFormat, c: &Card, r: &CardLay, a: f32) {
        let s = self.s;
        let hv = c.hov.value.clamp(0.0, 1.0);
        if a < 0.003 || (hv < 0.003 && !c.pinned) || r.thumb.w() < BTN_D * s * 1.5 || r.thumb.h() < BTN_D * s * 1.5 {
            return;
        }
        let on = |part: Part| Some(c.hwnd) == self.hover && self.hover_part == part;
        let disc = |b: R, bg: D2D1_COLOR_F, ring: f32| unsafe {
            let (cx, cy) = ((b.l + b.r) / 2.0, (b.t + b.b) / 2.0);
            let rad = b.w() / 2.0;
            let e = D2D1_ELLIPSE { point: Vector2 { x: cx, y: cy }, radiusX: rad, radiusY: rad };
            brush.SetColor(&bg);
            d.FillEllipse(&e, brush);
            if ring > 0.0 {
                brush.SetColor(&color(1.0, 1.0, 1.0, ring));
                let e2 = D2D1_ELLIPSE { point: Vector2 { x: cx, y: cy }, radiusX: rad - 0.5 * s, radiusY: rad - 0.5 * s };
                d.DrawEllipse(&e2, brush, 1.0 * s, None);
            }
        };
        // закрепить
        let pa = if c.pinned { a * hv.max(0.85) } else { a * hv };
        let bg = if c.pinned {
            color(0.039, 0.518, 1.0, 0.95 * pa)
        } else if on(Part::Pin) {
            color(0.039, 0.518, 1.0, 0.85 * pa)
        } else {
            color(0.0, 0.0, 0.0, 0.55 * pa)
        };
        disc(r.pin, bg, 0.22 * pa);
        let glyph: Vec<u16> = (if c.pinned { GLYPH_PINNED } else { GLYPH_PIN }).encode_utf16().collect();
        unsafe {
            brush.SetColor(&color(1.0, 1.0, 1.0, 0.96 * pa));
            d.DrawText(&glyph, fmt, &r.pin.d2d(), brush, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
        }
        // закрыть
        if !c.pinned && hv > 0.003 {
            let ca = a * hv;
            let bg = if on(Part::Close) { color(1.0, 0.27, 0.23, 0.95 * ca) } else { color(0.0, 0.0, 0.0, 0.55 * ca) };
            disc(r.close, bg, 0.22 * ca);
            let cb = r.close;
            let (cx, cy) = ((cb.l + cb.r) / 2.0, (cb.t + cb.b) / 2.0);
            let q = cb.w() * 0.18;
            unsafe {
                brush.SetColor(&color(1.0, 1.0, 1.0, 0.96 * ca));
                d.DrawLine(Vector2 { x: cx - q, y: cy - q }, Vector2 { x: cx + q, y: cy + q }, brush, 1.5 * s, None);
                d.DrawLine(Vector2 { x: cx - q, y: cy + q }, Vector2 { x: cx + q, y: cy - q }, brush, 1.5 * s, None);
            }
        }
    }

    /// Верхнее окно: уголки миниатюр закрыты копией кадра основного окна (там стекло), поверх кнопки.
    fn render_top(&mut self, rects: &[(CardLay, f32)], op: f32) -> bool {
        let Some(t) = &self.top else { return true };
        let s = self.s;
        let tr_ = THUMB_R * s;
        let any = op > 0.003 && self.cards.iter().zip(rects).any(|(c, (r, a))| (c.thumb != 0 || c.hov.value > 0.003 || c.pinned) && *a > 0.003 && r.thumb.w() > 1.0);
        if !any && !t.drawn {
            return true;
        }
        t.g.clear();
        let d = t.g.d2d.clone();
        let res = unsafe {
            d.BeginDraw();
            d.SetTransform(&Matrix3x2::identity());
            if any {
                for (c, (r, a)) in self.cards.iter().zip(rects) {
                    if c.thumb == 0 || *a < 0.003 {
                        continue;
                    }
                    // тот же целочисленный прямоугольник, что получил DWM
                    let rc = round_rect(r.thumb);
                    if rc.right - rc.left < 2 || rc.bottom - rc.top < 2 {
                        continue;
                    }
                    let full = rect(rc.left as f32, rc.top as f32, rc.right as f32, rc.bottom as f32);
                    let rad = tr_.min((rc.right - rc.left) as f32 / 2.0).min((rc.bottom - rc.top) as f32 / 2.0);
                    if let Some(geo) = corner_geometry(&t.g.d2d_factory, full, rad) {
                        d.FillGeometry(&geo, &t.snap_brush, None);
                    }
                }
                for (c, (r, a)) in self.cards.iter().zip(rects) {
                    self.draw_buttons(&d, &t.brush, &t.icon_fmt, c, r, *a);
                }
            }
            d.EndDraw(None, None)
        };
        if let Err(e) = res {
            crate::log(&format!("превью: EndDraw (верхнее окно): {e}"));
            return false;
        }
        if !self.test {
            t.g.present();
        }
        if let Some(t) = self.top.as_mut() {
            t.drawn = any;
        }
        true
    }

    /// Положение и прозрачность миниатюр DWM (только если поменялись).
    fn update_thumbs(&mut self, rects: &[(CardLay, f32)]) {
        if self.test {
            return;
        }
        for (c, (r, a)) in self.cards.iter_mut().zip(rects) {
            if c.thumb == 0 {
                continue;
            }
            let rc = round_rect(r.thumb);
            let alpha = (a * 255.0).round().clamp(0.0, 255.0) as u8;
            let vis = alpha > 2 && rc.right > rc.left && rc.bottom > rc.top;
            let now = (rc, alpha, vis);
            if c.last == Some(now) {
                continue;
            }
            let props = DWM_THUMBNAIL_PROPERTIES {
                dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_OPACITY | DWM_TNP_VISIBLE | DWM_TNP_SOURCECLIENTAREAONLY | if c.src.is_some() { DWM_TNP_RECTSOURCE } else { 0 },
                rcDestination: rc,
                rcSource: c.src.unwrap_or_default(),
                opacity: alpha,
                fVisible: vis.into(),
                fSourceClientAreaOnly: false.into(),
            };
            match unsafe { DwmUpdateThumbnailProperties(c.thumb, &props) } {
                Ok(()) => c.last = Some(now),
                Err(_) => {
                    // окно исчезло между проверками: миниатюру сразу отпускаем
                    c.release();
                    c.live = false;
                }
            }
        }
    }

    /// Регион окна = панель с тенью (режет и отрисовку, и попадания); панель на экране для contains_cursor.
    fn update_region(&mut self, p: R) {
        let s = self.s;
        let m = SHADOW * s;
        let rg = (
            ((p.l - m).floor() as i32).max(0),
            ((p.t - m).floor() as i32).max(0),
            ((p.r + m).ceil() as i32).min(self.g.w as i32),
            ((p.b + m).ceil() as i32).min(self.g.h as i32),
        );
        let e = 6.0 * s;
        if self.shown {
            // снизу запас: мостик между панелью и значком дока
            let scr = RECT {
                left: self.win.left + (p.l - e).floor() as i32,
                top: self.win.top + (p.t - e).floor() as i32,
                right: self.win.left + (p.r + e).ceil() as i32,
                bottom: self.win.top + (p.b + 16.0 * s).ceil() as i32,
            };
            PANEL_SCREEN.with(|c| c.set(Some(scr)));
        } else {
            PANEL_SCREEN.with(|c| c.set(None));
        }
        if self.test {
            return;
        }
        let c = self.region;
        if (rg.0 - c.0).abs() > 1 || (rg.1 - c.1).abs() > 1 || (rg.2 - c.2).abs() > 1 || (rg.3 - c.3).abs() > 1 {
            unsafe {
                let rgn = CreateRectRgn(rg.0, rg.1, rg.2.max(rg.0 + 1), rg.3.max(rg.1 + 1));
                if !rgn.is_invalid() {
                    // при успехе регион принадлежит окну; при ошибке удаляем сами
                    if SetWindowRgn(self.hwnd, Some(rgn), false) != 0 {
                        self.region = rg;
                    } else {
                        let _ = DeleteObject(rgn.into());
                    }
                }
                // верхнему окну тот же регион (свой объект: регион принадлежит окну)
                if let Some(t) = &self.top {
                    let rgn = CreateRectRgn(rg.0, rg.1, rg.2.max(rg.0 + 1), rg.3.max(rg.1 + 1));
                    if !rgn.is_invalid() && SetWindowRgn(t.hwnd, Some(rgn), false) == 0 {
                        let _ = DeleteObject(rgn.into());
                    }
                }
            }
        }
    }

    /// Булавка на карточке: закрепить или открепить окно (pins.rs).
    fn toggle_pin(&mut self, h: isize) {
        let on = if self.test {
            !self.cards.iter().any(|c| c.hwnd == h && c.pinned)
        } else {
            crate::pins::toggle(h)
        };
        for c in self.cards.iter_mut().filter(|c| c.hwnd == h) {
            c.pinned = on;
        }
        // крестик пропал или появился: часть под курсором пересчитать
        if let Some((x, y)) = self.mouse {
            let hit = self.hit(x, y);
            self.set_hover(hit);
        }
        self.kick();
    }

    /// Закрыть окно карточки (WM_CLOSE). Закреплённые AquaShell не закрывает.
    fn close_card(&mut self, h: isize, post: &mut Post) {
        if self.cards.iter().any(|c| c.hwnd == h && c.pinned) || (!self.test && crate::pins::is_pinned(h)) {
            return;
        }
        if let Some(c) = self.cards.iter_mut().find(|c| c.hwnd == h && !c.removing) {
            c.closing = Some(Instant::now());
            post.close = Some(h);
            self.kick();
        }
    }

    /// Присмотр (10 раз в секунду, только пока панель видна).
    fn watch_tick(&mut self, post: &mut Post) {
        if !self.shown {
            self.stop_watch();
            return;
        }
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        if screen_hit(pt) || cursor_over_dock(pt) {
            self.away_since = None;
        } else {
            let t = *self.away_since.get_or_insert_with(Instant::now);
            if t.elapsed() >= Duration::from_millis(LEAVE_MS) {
                self.hide();
                return;
            }
        }
        self.load_thumbnails();
        self.queue_thumbnails();
        self.refresh_backdrop();
        // закрытые и спрятанные окна схлопываются, их миниатюры отпускаем сразу
        let mut changed = false;
        let mut popup: Option<isize> = None;
        for c in self.cards.iter_mut().filter(|c| !c.removing) {
            let h = hwnd_of(c.hwnd);
            let alive = unsafe { IsWindow(Some(h)).as_bool() && IsWindowVisible(h).as_bool() };
            if !alive {
                c.removing = true;
                c.k.set(0.0);
                c.release();
                changed = true;
                continue;
            }
            if let Some(t0) = c.closing {
                let el = t0.elapsed();
                if el > Duration::from_millis(600) && popup.is_none() {
                    // окно спрашивает «сохранить?»: покажем диалог, панель уберём
                    if let Ok(p) = unsafe { GetWindow(h, GW_ENABLEDPOPUP) } {
                        if !p.0.is_null() && p != h {
                            popup = Some(p.0 as isize);
                        }
                    }
                }
                if el > Duration::from_secs(3) {
                    c.closing = None;
                    changed = true;
                }
            }
        }
        if let Some(p) = popup {
            post.activate = Some(p);
            self.hide();
            return;
        }
        if changed {
            if self.cards.iter().all(|c| c.removing) {
                self.hide();
                return;
            }
            self.relayout(false);
        }
        let mut pinned_changed = false;
        for c in self.cards.iter_mut().filter(|c| !c.removing) {
            let pinned = crate::pins::is_pinned(c.hwnd);
            pinned_changed |= pinned != c.pinned;
            c.pinned = pinned;
        }
        if pinned_changed {
            self.kick();
        }
    }

    fn on_message(&mut self, msg: u32, wp: WPARAM, lp: LPARAM, post: &mut Post) -> Option<LRESULT> {
        let mouse = || ((lp.0 & 0xFFFF) as u16 as i16 as f32, ((lp.0 >> 16) & 0xFFFF) as u16 as i16 as f32);
        match msg {
            WM_APP_BACKDROP => {
                if self.shown {
                    self.refresh_backdrop();
                }
                Some(LRESULT(0))
            }
            WM_NCHITTEST => {
                // вне панели мышь проходит насквозь к доку (он в том же потоке)
                let (sx, sy) = mouse();
                let (x, y) = (sx - self.win.left as f32, sy - self.win.top as f32);
                let inside = self.shown && self.panel().contains(x, y);
                Some(LRESULT(if inside { HTCLIENT as isize } else { HTTRANSPARENT as isize }))
            }
            WM_MOUSEACTIVATE => Some(LRESULT(MA_NOACTIVATE as isize)),
            WM_MOUSEMOVE => {
                let (x, y) = mouse();
                if self.mouse == Some((x, y)) {
                    return Some(LRESULT(0));
                }
                if !self.tracking {
                    let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: self.hwnd, dwHoverTime: 0 };
                    unsafe {
                        let _ = TrackMouseEvent(&mut tme);
                    }
                    self.tracking = true;
                }
                self.mouse = Some((x, y));
                self.away_since = None;
                let h = self.hit(x, y);
                self.set_hover(h);
                if self.cfg.liquid && self.shown && self.panel().contains(x, y) && self.liquid.target < 0.5 {
                    // жидкое стекло при наведении, как у дока
                    self.liquid.set(1.0);
                }
                if self.glass.is_some() {
                    // блик стекла следует за курсором
                    self.kick();
                }
                Some(LRESULT(0))
            }
            WM_MOUSELEAVE_ => {
                self.tracking = false;
                self.mouse = None;
                self.set_hover(None);
                self.pressed = None;
                if self.liquid.target > 0.5 {
                    self.liquid.set(0.0);
                    self.kick();
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN | WM_MBUTTONDOWN | WM_LBUTTONDBLCLK => {
                let (x, y) = mouse();
                self.pressed = self.hit(x, y);
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                let (x, y) = mouse();
                let hit = self.hit(x, y);
                if let (Some(p), Some(h)) = (self.pressed.take(), hit) {
                    if p.0 == h.0 && p.1 == h.1 {
                        match h.1 {
                            Part::Close => self.close_card(h.0, post),
                            Part::Pin => self.toggle_pin(h.0),
                            Part::Body => {
                                post.activate = Some(h.0);
                                self.hide();
                            }
                        }
                    }
                }
                Some(LRESULT(0))
            }
            WM_MBUTTONUP => {
                let (x, y) = mouse();
                if let (Some(p), Some(h)) = (self.pressed.take(), self.hit(x, y)) {
                    if p.0 == h.0 {
                        self.close_card(h.0, post);
                    }
                }
                Some(LRESULT(0))
            }
            WM_RBUTTONDOWN | WM_RBUTTONUP => Some(LRESULT(0)),
            WM_TIMER if wp.0 == T_WATCH => {
                self.watch_tick(post);
                Some(LRESULT(0))
            }
            WM_PREVIEW_THUMBS => {
                self.load_thumbnails();
                Some(LRESULT(0))
            }
            WM_PREVIEW_KILL | WM_DISPLAYCHANGE => {
                // монитор поменялся (или паника): окно пересоздастся при следующем показе
                post.destroy = true;
                Some(LRESULT(0))
            }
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

/// Точка (экран) над панелью с запасом и мостиком вниз к доку.
fn screen_hit(pt: POINT) -> bool {
    PANEL_SCREEN.with(|c| c.get()).map(|r| pt.x >= r.left && pt.x < r.right && pt.y >= r.top && pt.y < r.bottom).unwrap_or(false)
}

// ---------------- окно ----------------

fn take_state() -> Option<Pv> {
    STATE.with(|m| m.try_borrow_mut().ok().and_then(|mut g| g.take()))
}

fn destroy_state(st: Pv) {
    SHOWN.with(|v| v.set(false));
    PANEL_SCREEN.with(|p| p.set(None));
    let h = st.hwnd;
    let top = st.top.as_ref().map(|t| t.hwnd);
    TOP_HWND.with(|t| t.set(0));
    // сначала миниатюры и захват (Drop), потом окна (верхнее принадлежит основному, но уберём явно)
    drop(st);
    unsafe {
        if let Some(t) = top {
            let _ = DestroyWindow(t);
        }
        let _ = DestroyWindow(h);
    }
}

fn apply(hwnd: HWND, post: Post) {
    let top = TOP_HWND.with(|t| t.get());
    unsafe {
        if let Some(h) = post.close {
            // закреплённые не закрываем (проверка ещё раз: могли закрепить из меню дока)
            if !crate::pins::is_pinned(h) {
                crate::winlist::close(h);
            }
        }
        if post.show_window {
            // поверх дока (оба topmost: поднимаем себя наверх), без активации
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
            if top != 0 {
                // верхнее окно принадлежит основному: Windows держит его над ним
                let _ = SetWindowPos(hwnd_of(top), Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
            }
        }
        if let Some(h) = post.activate {
            if IsWindow(Some(hwnd_of(h))).as_bool() {
                crate::winlist::activate(h);
            }
        }
        if post.hide_window {
            if top != 0 {
                let _ = ShowWindow(hwnd_of(top), SW_HIDE);
            }
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        if post.destroy {
            let st = STATE.with(|m| m.try_borrow_mut().ok().and_then(|mut g| if g.as_ref().map(|s| s.hwnd == hwnd).unwrap_or(false) { g.take() } else { None }));
            match st {
                Some(s) => destroy_state(s),
                None => {
                    let _ = DestroyWindow(hwnd);
                }
            }
        }
    }
}

fn handle(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    if msg == WM_DESTROY {
        // окно уничтожили снаружи: освобождаем миниатюры и состояние
        let st = STATE.with(|m| m.try_borrow_mut().ok().and_then(|mut g| if g.as_ref().map(|s| s.hwnd == hwnd).unwrap_or(false) { g.take() } else { None }));
        SPARE.with(|pool| {
            if let Ok(mut pool) = pool.try_borrow_mut() {
                pool.retain(|p| p.hwnd != hwnd);
            }
        });
        if st.is_some() {
            SHOWN.with(|v| v.set(false));
            PANEL_SCREEN.with(|p| p.set(None));
            TOP_HWND.with(|t| t.set(0));
        }
        drop(st);
        return None;
    }
    let mut post = Post::default();
    let res = STATE.with(|m| {
        // повторный вход: обычная обработка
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
            crate::log("превью: паника в обработчике окна, закрываю");
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_PREVIEW_KILL, WPARAM(0), LPARAM(0));
                DefWindowProcW(hwnd, msg, wp, lp)
            }
        }
    }
}

fn create(hmon: HMONITOR, mon: RECT, s: f32, cfg: Config, visible_mode: bool, height: i32) -> Result<Option<Pv>> {
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None)?.into();
        if !register_class(hinst) {
            return Ok(None);
        }
        let h = height.clamp(64, (mon.bottom - mon.top).max(64));
        let win = RECT { left: mon.left, top: mon.bottom - h, right: mon.right, bottom: mon.bottom };
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
            CLASS,
            w!("AquaShell Preview"),
            WS_POPUP,
            win.left,
            win.top,
            win.right - win.left,
            h,
            None,
            None,
            Some(hinst),
            None,
        )?;
        let top = create_top(hinst, hwnd, win, WS_EX_TOPMOST);
        match Pv::new(hwnd, top, hmon.0 as isize, mon, win, s, cfg, visible_mode, false) {
            Ok(p) => Ok(Some(p)),
            Err(e) => {
                if let Some(t) = top {
                    let _ = DestroyWindow(t);
                }
                let _ = DestroyWindow(hwnd);
                Err(e)
            }
        }
    }
}

fn take_spare(hmon: isize) -> Option<Pv> {
    SPARE.with(|p| {
        let mut pool = p.borrow_mut();
        let pos = pool.iter().position(|v| v.hmon == hmon)?;
        Some(pool.swap_remove(pos))
    })
}

fn stash(mut st: Pv) {
    st.stop_watch();
    st.pending_thumbs = None;
    st.background = None;
    st.cards.clear();
    st.window_on = false;
    st.shown = false;
    st.pressed = None;
    st.mouse = None;
    st.tracking = false;
    SHOWN.with(|v| v.set(false));
    PANEL_SCREEN.with(|p| p.set(None));
    TOP_HWND.with(|t| t.set(0));
    unsafe {
        if let Some(top) = &st.top {
            let _ = ShowWindow(top.hwnd, SW_HIDE);
        }
        let _ = ShowWindow(st.hwnd, SW_HIDE);
    }
    SPARE.with(|p| p.borrow_mut().push(st));
}

pub(crate) fn warm(hmon: HMONITOR, mon: RECT, s: f32, anchor: i32, visible: bool) {
    let cfg = config();
    if !cfg.enabled {
        return;
    }
    let h = window_height(&cfg, s, mon, anchor, 2);
    let hm = hmon.0 as isize;
    if STATE.with(|p| p.borrow().as_ref().is_some_and(|v| v.hmon == hm))
        || SPARE.with(|p| p.borrow().iter().any(|v| v.hmon == hm))
    {
        return;
    }
    match create(hmon, mon, s, cfg, visible, h) {
        Ok(Some(st)) => SPARE.with(|p| p.borrow_mut().push(st)),
        Ok(None) => {}
        Err(e) => crate::log(&format!("превью: не удалось подготовить графику: {e}")),
    }
}

pub(crate) fn refresh_titles(wins: &[crate::winlist::AppWindow]) {
    STATE.with(|state| {
        let Ok(mut state) = state.try_borrow_mut() else { return };
        let Some(p) = state.as_mut().filter(|p| p.shown) else { return };
        let mut changed = false;
        for card in p.cards.iter_mut().filter(|c| !c.removing) {
            if let Some(w) = wins.iter().find(|w| w.hwnd == card.hwnd) {
                if !w.title.is_empty() && !card.title.iter().copied().eq(w.title.encode_utf16()) {
                    card.title = w.title.encode_utf16().collect();
                    changed = true;
                }
            }
        }
        if changed {
            p.kick();
        }
    });
}

fn show_inner(anchor_center_x: i32, anchor_bottom_y: i32, wins: Vec<(isize, String)>, hmon: HMONITOR, visible: bool, icon: Option<&crate::icons::Icon>, started: Instant) -> Result<()> {
    if crate::menu::blocks_preview() {
        return Ok(());
    }
    let cfg = config();
    if !cfg.enabled || wins.is_empty() || hmon.0.is_null() {
        hide();
        return Ok(());
    }
    if STATE.with(|m| m.try_borrow_mut().is_err()) {
        crate::log("превью: show вызван изнутри обработчика превью, пропускаю");
        return Ok(());
    }
    let (mon, s) = monitor_info(hmon);
    if mon.right <= mon.left || mon.bottom <= mon.top {
        return Ok(());
    }
    let rows = wins.len().div_ceil(COLS);
    let need_h = window_height(&cfg, s, mon, anchor_bottom_y, rows).min(mon.bottom - mon.top);
    let hm = hmon.0 as isize;
    let fits = |p: &Pv| {
        p.hmon == hm && (p.s - s).abs() < 0.01 && p.visible_mode == visible && p.mon == mon
            && p.win.top <= mon.bottom - need_h && unsafe { p.g.d3d.GetDeviceRemovedReason() }.is_ok()
    };
    if !STATE.with(|m| m.borrow().as_ref().is_some_and(|p| fits(p))) {
        if let Some(old) = take_state() {
            if old.hmon == hm {
                destroy_state(old);
            } else {
                stash(old);
            }
        }
        let mut reused = None;
        if let Some(old) = take_spare(hm) {
            if fits(&old) {
                reused = Some(old);
            } else {
                destroy_state(old);
            }
        }
        let Some(state) = (match reused {
            Some(state) => Some(state),
            None => create(hmon, mon, s, cfg, visible, need_h)?,
        }) else { return Ok(()) };
        TOP_HWND.with(|t| t.set(state.top.as_ref().map_or(0, |top| top.hwnd.0 as isize)));
        STATE.with(|m| *m.borrow_mut() = Some(state));
    }
    let mut post = Post::default();
    let hwnd = STATE.with(|m| {
        let Ok(mut g) = m.try_borrow_mut() else { return None };
        let p = g.as_mut()?;
        p.show(anchor_center_x, anchor_bottom_y, wins, cfg, &mut post);
        Some(p.hwnd)
    });
    if let Some(h) = hwnd {
        let rendered = !post.destroy;
        apply(h, post);
        if rendered {
            crate::log(&format!("превью: открыто за {:.1} мс", started.elapsed().as_secs_f64() * 1000.0));
            STATE.with(|m| {
                let mut state = m.borrow_mut();
                if let Some(p) = state.as_mut().filter(|p| p.hwnd == h && p.shown) {
                    if p.cards.iter().any(|c| !c.live && c.icon.is_none()) {
                        let bitmap = icon.and_then(|ic| p.make_bitmap(ic));
                        if let Some(bitmap) = bitmap {
                            for card in p.cards.iter_mut().filter(|c| !c.live && c.icon.is_none()) {
                                card.icon = Some(bitmap.clone());
                            }
                            p.kick();
                        }
                    }
                    p.queue_thumbnails();
                }
            });
        }
    }
    Ok(())
}

/// Показать карточки окон у значка на заданном мониторе. Заголовки берутся из снимка списка окон.
pub fn show(anchor_center_x: i32, anchor_bottom_y: i32, wins: Vec<(isize, String)>, hmon: HMONITOR, visible: bool, icon: Option<&crate::icons::Icon>, started: Instant) {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| show_inner(anchor_center_x, anchor_bottom_y, wins, hmon, visible, icon, started)));
    match r {
        Ok(Ok(())) => {}
        Ok(Err(e)) => crate::log(&format!("превью не открылось: {e}")),
        Err(_) => {
            crate::log("превью: паника при открытии");
            if let Some(st) = take_state() {
                destroy_state(st);
            }
        }
    }
}

/// Скрыть (быстрое растворение; миниатюры DWM освобождаются в конце анимации).
pub fn hide() {
    STATE.with(|m| {
        if let Ok(mut g) = m.try_borrow_mut() {
            if let Some(p) = g.as_mut() {
                p.hide();
            }
        }
    });
}

/// Убрать карточки и миниатюры DWM до показа меню, сохранив подготовленные поверхности.
pub(crate) fn hide_for_menu() {
    let mut post = Post::default();
    let hwnd = STATE.with(|m| {
        let mut state = m.try_borrow_mut().ok()?;
        let preview = state.as_mut().filter(|p| p.window_on)?;
        preview.finish_hide(&mut post);
        Some(preview.hwnd)
    });
    if let Some(hwnd) = hwnd {
        apply(hwnd, post);
    }
}

/// Панель показана (между show и hide; во время растворения уже false).
pub fn is_visible() -> bool {
    SHOWN.with(|v| v.get())
}

/// Курсор над панелью (с небольшим запасом и мостиком вниз к доку). Для дока: не схлопывать
/// увеличение и не прятать превью, когда мышь ушла с дока на панель.
pub fn contains_cursor() -> bool {
    if !is_visible() {
        return false;
    }
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    screen_hit(pt)
}

/// Нужны кадры (идут пружины, пришёл фон). В покое false.
pub fn wants_frames() -> bool {
    STATE.with(|m| m.try_borrow().ok().map(|g| g.as_ref().map(|p| p.wants_frames()).unwrap_or(false)).unwrap_or(false))
}

/// Кадр анимации (зовёт главный цикл, когда wants_frames()).
pub fn frame() {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut post = Post::default();
        let hwnd = STATE.with(|m| {
            let Ok(mut g) = m.try_borrow_mut() else { return None };
            let p = g.as_mut()?;
            if !p.wants_frames() {
                return None;
            }
            p.frame(&mut post);
            Some(p.hwnd)
        });
        if let Some(h) = hwnd {
            apply(h, post);
        }
    }));
    if r.is_err() {
        crate::log("превью: паника в кадре, закрываю");
        if let Some(st) = take_state() {
            destroy_state(st);
        }
    }
}

/// Перечитать настройки карточек и стекла. Режим dock_visible применяется при следующем показе.
pub fn reload_settings() {
    let new = parse_config(&store_get);
    let old = CONFIG.with(|c| c.replace(Some(new)));
    let style = glass_style("preview");
    STATE.with(|m| {
        let Ok(mut g) = m.try_borrow_mut() else { return };
        let Some(p) = g.as_mut() else { return };
        p.cfg = new;
        if !new.enabled {
            p.hide();
        } else if p.shown {
            if old.map(|o| o.size != new.size).unwrap_or(true) {
                p.relayout(false);
            }
            if p.glass_style != style {
                p.apply_glass_style(style);
                p.kick();
            } else if style == GlassStyle::Liquid {
                p.kick();
            }
        }
    });
}

/// Выход из программы: миниатюры отпустить, окно уничтожить.
pub fn shutdown() {
    if let Some(st) = take_state() {
        destroy_state(st);
    }
    for st in SPARE.with(|p| std::mem::take(&mut *p.borrow_mut())) {
        destroy_state(st);
    }
}

// ---------------- тесты ----------------

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::{GUID, HSTRING};
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.51
    }

    fn inside(outer: R, inner: R) -> bool {
        inner.l >= outer.l - 0.01 && inner.t >= outer.t - 0.01 && inner.r <= outer.r + 0.01 && inner.b <= outer.b + 0.01
    }

    #[test]
    fn preview_config_defaults_and_clamps() {
        let c = parse_config(&|_| None);
        assert_eq!(c, Config { enabled: true, size: 280.0, delay_ms: 1200, liquid: true });
        let get = |k: &str| match k {
            "dock_preview" => Some("0".to_string()),
            "dock_preview_size" => Some("999".to_string()),
            "dock_preview_delay_ms" => Some("120".to_string()),
            _ => None,
        };
        let get = |k: &str| if k == "dock_liquid" { Some("0".to_string()) } else { get(k) };
        assert_eq!(parse_config(&get), Config { enabled: false, size: 360.0, delay_ms: 120, liquid: false });
        let get2 = |k: &str| match k {
            "dock_preview" => Some(" 1 ".to_string()),
            "dock_preview_size" => Some("50".to_string()),
            "dock_preview_delay_ms" => Some("мусор".to_string()),
            _ => None,
        };
        assert_eq!(parse_config(&get2), Config { enabled: true, size: 120.0, delay_ms: 1200, liquid: true });
        for (value, expected) in [("-50", 0), ("4500", 3000)] {
            let get = |k: &str| (k == "dock_preview_delay_ms").then(|| value.to_string());
            assert_eq!(parse_config(&get).delay_ms, expected);
        }
    }

    #[test]
    fn preview_layout_single() {
        let l = layout(&[0.625], DEFAULT_THUMB_W, 1.0, 2000.0, 1000.0);
        assert_eq!((l.rows, l.cols, l.cards.len()), (1, 1, 1));
        assert_eq!(l.thumb_w, 280.0);
        // 2*PAD + 2*CARD_PAD + 280
        assert!(close(l.w, 322.0), "ширина {}", l.w);
        // 2*PAD + 2*CARD_PAD + 175 + TITLE_GAP + TITLE_H
        assert!(close(l.h, 247.0), "высота {}", l.h);
        let c = l.cards[0];
        assert!(close(c.card.l, 12.0) && close(c.card.t, 12.0));
        assert!(close(c.thumb.w(), 280.0) && close(c.thumb.h(), 175.0));
        // заголовок под миниатюрой; кнопки справа сверху на миниатюре: булавка слева от крестика
        assert!(c.title.t >= c.thumb.b);
        assert!(inside(c.thumb, c.close) && inside(c.thumb, c.pin), "кнопки на миниатюре");
        assert!(close(c.close.r, c.thumb.r - BTN_M) && close(c.close.t, c.thumb.t + BTN_M));
        assert!(c.pin.r <= c.close.l - BTN_GAP + 0.01 && close(c.pin.t, c.close.t));
        assert!(close(c.close.w(), BTN_D) && close(c.pin.w(), BTN_D));
        // масштаб 1.5: кнопки крупнее
        let (cb, _) = buttons_for(R::new(0.0, 0.0, 300.0, 200.0), 1.5);
        assert!(close(cb.w(), BTN_D * 1.5) && close(cb.r, 300.0 - BTN_M * 1.5));
    }

    #[test]
    fn preview_layout_rows_and_centering() {
        let five = layout(&[0.6; 5], 200.0, 1.0, 5000.0, 2000.0);
        assert_eq!((five.rows, five.cols), (1, 5));
        let six = layout(&[0.6; 6], 200.0, 1.0, 5000.0, 2000.0);
        assert_eq!((six.rows, six.cols), (2, 5));
        assert!(close(six.w, five.w), "ширина по самому длинному ряду");
        // шестой во втором ряду по центру
        let c6 = six.cards[5].card;
        assert!(close((c6.l + c6.r) / 2.0, six.w / 2.0), "второй ряд по центру: {:?}", c6);
        assert!(c6.t > six.cards[0].card.b);
        let twelve = layout(&[0.6; 12], 200.0, 1.0, 5000.0, 5000.0);
        assert_eq!((twelve.rows, twelve.cols), (3, 5));
        // все карточки внутри панели и не пересекаются
        for l in [&five, &six, &twelve] {
            let panel = R::new(0.0, 0.0, l.w, l.h);
            for (i, a) in l.cards.iter().enumerate() {
                assert!(inside(panel, a.card), "карточка {i} вне панели");
                assert!(inside(a.card, a.thumb) && inside(a.card, a.title));
                for b in l.cards.iter().skip(i + 1) {
                    let overlap = a.card.l < b.card.r - 0.01 && b.card.l < a.card.r - 0.01 && a.card.t < b.card.b - 0.01 && b.card.t < a.card.b - 0.01;
                    assert!(!overlap, "карточки пересекаются");
                }
            }
        }
    }

    #[test]
    fn preview_layout_fits_space() {
        // узкий монитор: 5 миниатюр по 300 не влезают в 900 px
        let l = layout(&[0.6; 5], 300.0, 1.0, 900.0, 2000.0);
        assert!(l.w <= 900.5 && l.thumb_w < 300.0, "ширина {} миниатюра {}", l.w, l.thumb_w);
        // мало места по высоте: три ряда ужимаются
        let l = layout(&[0.6; 15], 220.0, 1.0, 5000.0, 420.0);
        assert!(l.h <= 421.0, "высота {}", l.h);
        // масштаб 1.5: отступы растут вместе с ним
        let a = layout(&[0.6], 220.0, 1.0, 5000.0, 5000.0);
        let b = layout(&[0.6], 330.0, 1.5, 5000.0, 5000.0);
        assert!(close(b.w, a.w * 1.5), "{} против {}", b.w, a.w * 1.5);
    }

    #[test]
    fn preview_layout_aspects() {
        let tw = 200.0;
        // высокое окно (2:1): рамка ограничена MAX_ASPECT, окно вписано с настоящими пропорциями
        let l = layout(&[2.0], tw, 1.0, 5000.0, 5000.0);
        let t = l.cards[0].thumb;
        assert!(close(t.h(), MAX_ASPECT * tw) && (t.h() / t.w() - 2.0).abs() < 0.01, "{:?}", t);
        let c = l.cards[0].card;
        assert!(close((t.l + t.r) / 2.0, (c.l + c.r) / 2.0), "по центру");
        // очень широкое (0.3): во всю ширину, по центру рамки MIN_ASPECT
        let l = layout(&[0.3], tw, 1.0, 5000.0, 5000.0);
        let t = l.cards[0].thumb;
        assert!(close(t.w(), tw) && close(t.h(), 0.3 * tw));
        // разные пропорции в одном ряду: заголовки на одной линии, миниатюры низом к ним
        let l = layout(&[0.5, 0.75], tw, 1.0, 5000.0, 5000.0);
        assert!(close(l.cards[0].title.t, l.cards[1].title.t));
        assert!(close(l.cards[0].thumb.b, l.cards[1].thumb.b));
        assert!(l.cards[0].thumb.h() < l.cards[1].thumb.h());
        // мусор вместо пропорций: по умолчанию
        let l = layout(&[0.0, f32::NAN, -1.0], tw, 1.0, 5000.0, 5000.0);
        for c in &l.cards {
            assert!(close(c.thumb.h(), DEFAULT_ASPECT * tw));
        }
        // пусто
        let l = layout(&[], tw, 1.0, 5000.0, 5000.0);
        assert!(l.cards.is_empty() && l.rows == 0);
    }

    #[test]
    fn preview_place_and_crop() {
        assert_eq!(place_x(500.0, 200.0, 0.0, 1000.0), 400.0);
        assert_eq!(place_x(20.0, 200.0, 8.0, 1000.0), 8.0);
        assert_eq!(place_x(990.0, 200.0, 8.0, 1000.0), 800.0);
        // шире места: по центру места
        assert_eq!(place_x(100.0, 1000.0, 0.0, 800.0), -100.0);

        let rc = |l, t, r, b| RECT { left: l, top: t, right: r, bottom: b };
        // обычное окно Windows 11: невидимые рамки слева, справа и снизу по 7 px
        let r = crop_rect(rc(100, 100, 900, 700), rc(107, 100, 893, 693), SIZE { cx: 800, cy: 600 });
        assert_eq!(r, Some(rc(7, 0, 793, 593)));
        // развёрнутое: окно больше экрана на толщину рамки
        let r = crop_rect(rc(-8, -8, 1928, 1048), rc(0, 0, 1920, 1040), SIZE { cx: 1936, cy: 1056 });
        assert_eq!(r, Some(rc(8, 8, 1928, 1048)));
        // без рамок, чужой размер источника, мусор: всё окно
        assert_eq!(crop_rect(rc(0, 0, 800, 600), rc(0, 0, 800, 600), SIZE { cx: 800, cy: 600 }), None);
        assert_eq!(crop_rect(rc(100, 100, 900, 700), rc(107, 100, 893, 693), SIZE { cx: 400, cy: 360 }), None);
        assert_eq!(crop_rect(rc(100, 100, 900, 700), rc(300, 300, 400, 400), SIZE { cx: 800, cy: 600 }), None);
        // развёрнутое, но источник DWM уже размером с видимую рамку (так на этом ПК у игр и браузера): не режем
        assert_eq!(crop_rect(rc(-8, -8, 1368, 736), rc(0, 0, 1360, 728), SIZE { cx: 1360, cy: 728 }), None);
        // программа без поддержки DPI на 150%: источник в 1/1.5 размера окна, рамки пересчитываются
        let r = crop_rect(rc(0, 0, 1200, 900), rc(12, 0, 1188, 888), SIZE { cx: 800, cy: 600 });
        assert_eq!(r, Some(rc(8, 0, 792, 592)));
        // неравный масштаб по осям: не угадываем
        assert_eq!(crop_rect(rc(0, 0, 1200, 900), rc(12, 0, 1188, 888), SIZE { cx: 800, cy: 700 }), None);
    }

    #[test]
    fn preview_window_height() {
        let cfg = Config { enabled: true, size: 220.0, delay_ms: 350, liquid: true };
        let mon = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let h = window_height(&cfg, 1.0, mon, 1000, 1);
        let two_rows = layout(&[0.8; 10], 220.0, 1.0, 5000.0, 5000.0).h;
        assert!(h as f32 >= two_rows + 80.0, "окно {h} меньше двух рядов {two_rows} и дока");
        assert!(window_height(&cfg, 1.0, mon, 1000, 4) > h);
        // огромный размер на маленьком мониторе: не больше 70% высоты плюс док
        let big = Config { size: 360.0, ..cfg };
        assert!(window_height(&big, 2.0, mon, 1000, 4) <= (1080.0 * 0.7 + (SHADOW + APPEAR_DY) * 2.0 + 80.0).ceil() as i32);
    }

    /// Скопировать задний буфер в память (BGRA premultiplied).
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

    /// PNG с прозрачностью (из premultiplied в обычную альфу).
    fn save_png(px: &[u8], w: u32, h: u32, path: &str) {
        let mut out = px.to_vec();
        for p in out.chunks_exact_mut(4) {
            let a = p[3] as f32 / 255.0;
            if a > 0.0 {
                for c in p.iter_mut().take(3) {
                    *c = (*c as f32 / a).round().clamp(0.0, 255.0) as u8;
                }
            }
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

    /// Наложить верхний слой на нижний (оба premultiplied BGRA).
    fn over(top: &[u8], under: &mut [u8]) {
        for (t, u) in top.chunks_exact(4).zip(under.chunks_exact_mut(4)) {
            let k = 255 - t[3] as u32;
            for i in 0..4 {
                u[i] = (t[i] as u32 + u[i] as u32 * k / 255).min(255) as u8;
            }
        }
    }

    /// Вырезать прямоугольник из картинки gw x gh.
    fn crop_px(px: &[u8], gw: u32, l: u32, t: u32, w: u32, h: u32) -> Vec<u8> {
        let mut out = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            let src = (((t + y) * gw + l) * 4) as usize;
            out[(y * w * 4) as usize..((y + 1) * w * 4) as usize].copy_from_slice(&px[src..src + (w * 4) as usize]);
        }
        out
    }

    /// Скрытые окна (основное и верхнее), своя графика, панель с карточками в PNG. Окна не показываются,
    /// DWM не трогаем: на месте живых миниатюр в основном буфере тёмная подложка, в PNG туда кладём
    /// условную картинку окна (как это сделал бы DWM: поверх основного окна), сверху верхний слой
    /// с уголками и кнопками. Так в PNG видно ровно то, что будет на экране.
    #[test]
    fn preview_panel_png() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let hinst: HINSTANCE = GetModuleHandleW(None).expect("module").into();
            assert!(register_class(hinst));
            let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let (mon, _) = monitor_info(hmon);
            let s = 1.25;
            let cfg = Config { enabled: true, size: 220.0, delay_ms: 350, liquid: true };
            let wh = 760;
            let win = RECT { left: mon.left, top: mon.bottom - wh, right: mon.right, bottom: mon.bottom };
            let hwnd = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP, CLASS, w!("AquaShell Preview Test"), WS_POPUP, win.left, win.top, win.right - win.left, wh, None, None, Some(hinst), None).expect("окно");
            let top = create_top(hinst, hwnd, win, WINDOW_EX_STYLE(0)).expect("верхнее окно");
            assert!(!IsWindowVisible(hwnd).as_bool() && !IsWindowVisible(top).as_bool());
            let mut p = Pv::new(hwnd, Some(top), hmon.0 as isize, mon, win, s, cfg, true, true).expect("состояние");
            assert!(p.top.is_some(), "верхнее окно с графикой");
            if let Some(gl) = &p.glass {
                gl.backdrop_from_wallpaper(&p.g, mon, win);
            }
            let titles = [
                ("Загрузки", 0.62, true),
                ("AquaShell: настройки дока и превью окон, очень длинный заголовок", 0.56, true),
                ("Telegram", 1.4, true),
                ("Отчёт.docx - Word (свёрнуто)", 0.7, false),
                ("Discord", 0.5625, true),
                ("Калькулятор", 1.2, true),
            ];
            let explorer = crate::icons::for_path("C:\\Windows\\explorer.exe", 96).and_then(|ic| p.make_bitmap(&ic));
            for (i, (t, a, live)) in titles.iter().enumerate() {
                let mut c = p.new_card(0x7000 + i as isize, t);
                c.aspect = *a;
                c.live = *live;
                // условная миниатюра (в тесте DWM не трогаем, перед drop обнуляем)
                c.thumb = 0x5000 + i as isize;
                if !live {
                    c.icon = explorer.clone();
                }
                p.cards.push(c);
            }
            // Discord закреплён: булавка у заголовка и на миниатюре, крестика нет
            p.cards[4].pinned = true;
            let ww = (win.right - win.left) as f32;
            p.anchor = (win.left + (ww * 0.45) as i32, win.bottom - 120);
            p.shown = true;
            p.window_on = true;
            p.relayout(true);
            p.op.snap(1.0);
            p.dy.snap(0.0);
            p.content.snap(1.0);
            p.liquid.snap(1.0);
            for c in p.cards.iter_mut() {
                c.k.snap(1.0);
            }
            // наведение на вторую карточку, курсор на крестике (красный)
            let h1 = p.cards[1].hwnd;
            p.hover = Some(h1);
            p.hover_part = Part::Close;
            p.cards[1].hov.snap(1.0);
            let r1 = p.card_now(&p.cards[1]);
            p.mouse = Some(((r1.close.l + r1.close.r) / 2.0, (r1.close.t + r1.close.b) / 2.0));
            assert!(p.render(), "кадр не нарисовался");
            let (gw, gh) = (p.g.w, p.g.h);
            let mut px = read_back(&p.g);
            let tp = read_back(&p.top.as_ref().unwrap().g);
            let at = |px: &[u8], x: f32, y: f32| px[(((y as u32).min(gh - 1) * gw + (x as u32).min(gw - 1)) * 4 + 3) as usize];
            let pr = p.panel();
            assert_eq!(p.lay.rows, 2);
            assert!(at(&px, 2.0, 2.0) < 8, "угол окна прозрачный");
            // строка заголовка первой карточки: стекло непрозрачно
            let r0 = p.card_now(&p.cards[0]);
            let ta = at(&px, r0.title.l + 4.0, (r0.title.t + r0.title.b) / 2.0);
            eprintln!("альфа: строка заголовка {ta}, glass {}", p.glass.is_some());
            assert!(ta > 120, "панель под заголовком непрозрачна: {ta}");
            // под живой миниатюрой непрозрачное стекло, не дыра (прозрачные места чужого окна не покажут экран)
            assert!(at(&px, (r0.thumb.l + r0.thumb.r) / 2.0, (r0.thumb.t + r0.thumb.b) / 2.0) > 200, "под миниатюрой стекло");
            // верхний слой: уголок миниатюры закрыт копией основного кадра, середина пуста
            let rc0 = round_rect(r0.thumb);
            let ci = ((rc0.top as u32 * gw + rc0.left as u32) * 4) as usize;
            assert!(tp[ci + 3] > 200, "уголок закрыт: {}", tp[ci + 3]);
            assert_eq!(&tp[ci..ci + 4], &px[ci..ci + 4], "в уголке те же пиксели, что под ним (стекло)");
            assert_eq!(at(&tp, (r0.thumb.l + r0.thumb.r) / 2.0, (r0.thumb.t + r0.thumb.b) / 2.0), 0, "середина миниатюры открыта");
            // кнопки: у наведённой карточки крестик и булавка, у закреплённой (не наведённой) только булавка
            let mid = |b: R| ((b.l + b.r) / 2.0, (b.t + b.b) / 2.0);
            let (cx, cy) = mid(r1.close);
            assert!(at(&tp, cx, cy) > 200, "крестик виден");
            let (px1, py1) = mid(r1.pin);
            assert!(at(&tp, px1, py1) > 100, "булавка видна");
            let r4 = p.card_now(&p.cards[4]);
            let (bx, by) = mid(r4.pin);
            assert!(at(&tp, bx, by) > 150, "у закреплённого булавка видна всегда");
            let (kx, ky) = mid(r4.close);
            assert_eq!(at(&tp, kx, ky), 0, "у закреплённого нет крестика");
            // у не наведённой и не закреплённой кнопок нет
            let (nx, ny) = mid(r0.close);
            assert_eq!(at(&tp, nx, ny), 0, "кнопки только при наведении");
            // нижний край панели у точки привязки
            assert!(close(pr.b, (p.anchor.1 - win.top) as f32));
            // попадания
            assert_eq!(p.hit(mid(r1.thumb).0, mid(r1.thumb).1 + 20.0), Some((h1, Part::Body)));
            assert_eq!(p.hit(cx, cy), Some((h1, Part::Close)));
            assert_eq!(p.hit(px1, py1), Some((h1, Part::Pin)));
            let h4 = p.cards[4].hwnd;
            assert_eq!(p.hit(kx, ky), Some((h4, Part::Body)), "крестика закреплённого нет: клик активирует окно");
            assert_eq!(p.hit(pr.l - 5.0, pr.t - 5.0), None);
            // закреплённое окно не закрывается ни крестиком, ни средней кнопкой
            let mut post = Post::default();
            p.close_card(h4, &mut post);
            assert_eq!(post.close, None, "закреплённое не закрываем");
            p.close_card(h1, &mut post);
            assert_eq!(post.close, Some(h1));
            p.cards[1].closing = None;
            // булавка переключает
            p.toggle_pin(h1);
            assert!(p.cards[1].pinned);
            p.toggle_pin(h1);
            assert!(!p.cards[1].pinned);
            // как сделал бы DWM: условные окна поверх основного слоя (Telegram со своей прозрачной тенью 9 px)
            for (i, c) in p.cards.iter().enumerate().filter(|(_, c)| c.live) {
                let r = round_rect(p.card_now(c).thumb);
                let shadow = if i == 2 { 9 } else { 0 };
                for y in r.top.max(0)..r.bottom.min(gh as i32) {
                    for x in r.left.max(0)..r.right.min(gw as i32) {
                        if x - r.left < shadow || r.right - 1 - x < shadow || y - r.top < shadow || r.bottom - 1 - y < shadow {
                            continue;
                        }
                        let i = ((y as u32 * gw + x as u32) * 4) as usize;
                        let head = y - r.top - shadow < ((r.bottom - r.top) / 9).max(6);
                        let (b, g, rr) = if head { (238, 236, 234) } else { let v = 205 - ((x - r.left) * 45 / (r.right - r.left).max(1)) as u8; (v + 20, v + 6, v) };
                        px[i..i + 4].copy_from_slice(&[b, g, rr, 255]);
                    }
                }
            }
            over(&tp, &mut px);
            // обрезаем до панели с тенью
            let m = (SHADOW * s) as i32;
            let (cl, ct) = ((pr.l as i32 - m).max(0) as u32, (pr.t as i32 - m).max(0) as u32);
            let (cr, cb) = ((pr.r as i32 + m).min(gw as i32) as u32, (pr.b as i32 + m).min(gh as i32) as u32);
            let (cw, ch) = (cr - cl, cb - ct);
            let dir = env!("CARGO_MANIFEST_DIR");
            save_png(&crop_px(&px, gw, cl, ct, cw, ch), cw, ch, &format!("{dir}\\preview_dock_windows.png"));
            // крупно: правый верхний угол наведённой карточки (скругление и кнопки), x4
            let rc1 = round_rect(r1.thumb);
            let (zl, zt) = ((rc1.right - 90).max(0) as u32, (rc1.top - 14).max(0) as u32);
            let (zw, zh) = (104u32.min(gw - zl), 60u32.min(gh - zt));
            let z = crop_px(&px, gw, zl, zt, zw, zh);
            let mut big = vec![0u8; (zw * 4 * zh * 4 * 4) as usize];
            for y in 0..zh * 4 {
                for x in 0..zw * 4 {
                    let s = (((y / 4) * zw + x / 4) * 4) as usize;
                    let d = ((y * zw * 4 + x) * 4) as usize;
                    big[d..d + 4].copy_from_slice(&z[s..s + 4]);
                }
            }
            save_png(&big, zw * 4, zh * 4, &format!("{dir}\\preview_corner_zoom.png"));
            for c in p.cards.iter_mut() {
                c.thumb = 0;
            }
            drop(p);
            let _ = DestroyWindow(top);
            let _ = DestroyWindow(hwnd);
        }
    }

    unsafe extern "system" fn probe_enum(h: HWND, l: LPARAM) -> windows::core::BOOL {
        let v = &mut *(l.0 as *mut Vec<HWND>);
        v.push(h);
        windows::core::BOOL(1)
    }

    #[test]
    #[ignore]
    fn probe_windows() {
        unsafe {
            let hinst: HINSTANCE = GetModuleHandleW(None).expect("module").into();
            assert!(register_class(hinst));
            let dst = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP, CLASS, w!("probe"), WS_POPUP, 0, 0, 10, 10, None, None, Some(hinst), None).expect("окно");
            let mut all: Vec<HWND> = Vec::new();
            let _ = EnumWindows(Some(probe_enum), LPARAM(&mut all as *mut _ as isize));
            let wins = crate::winlist::list();
            let pids: Vec<u32> = wins.iter().map(|w| { let mut p = 0u32; GetWindowThreadProcessId(hwnd_of(w.hwnd), Some(&mut p)); p }).collect();
            for h in all {
                let mut pid = 0u32;
                GetWindowThreadProcessId(h, Some(&mut pid));
                let Some(i) = pids.iter().position(|p| *p == pid) else { continue };
                let exe = wins[i].exe.rsplit('\\').next().unwrap_or("").to_string();
                let vis = IsWindowVisible(h).as_bool();
                let mut cloaked = 0u32;
                let _ = DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut c_void, 4);
                if !vis { continue; }
                let mut wr = RECT::default();
                let _ = GetWindowRect(h, &mut wr);
                let mut fb = RECT::default();
                let _ = DwmGetWindowAttribute(h, DWMWA_EXTENDED_FRAME_BOUNDS, &mut fb as *mut RECT as *mut c_void, 16);
                let mut cr = RECT::default();
                let _ = GetClientRect(h, &mut cr);
                let mut p0 = POINT { x: 0, y: 0 };
                let _ = ClientToScreen(h, &mut p0);
                let st = GetWindowLongW(h, GWL_STYLE) as u32;
                let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
                let mut nc = windows::core::BOOL(0);
                let _ = DwmGetWindowAttribute(h, DWMWA_NCRENDERING_ENABLED, &mut nc as *mut windows::core::BOOL as *mut c_void, 4);
                let mut corner = 0u32;
                let _ = DwmGetWindowAttribute(h, DWMWA_WINDOW_CORNER_PREFERENCE, &mut corner as *mut u32 as *mut c_void, 4);
                let mut src = SIZE::default();
                if let Ok(id) = DwmRegisterThumbnail(dst, h) {
                    src = DwmQueryThumbnailSourceSize(id).unwrap_or_default();
                    let _ = DwmUnregisterThumbnail(id);
                }
                let owner = GetWindow(h, GW_OWNER).unwrap_or_default();
                let inlist = wins.iter().any(|w| w.hwnd == h.0 as isize);
                eprintln!("{exe} h={:#x} list={inlist} class={} cloak={cloaked} st={st:#x} ex={ex:#x} nc={} corner={corner} owner={:?}\n   wr={:?} fb={:?} client={}x{} at ({},{}) src={}x{}",
                    h.0 as isize, class_of(h), nc.as_bool(), owner.0, (wr.left, wr.top, wr.right, wr.bottom), (fb.left, fb.top, fb.right, fb.bottom), cr.right, cr.bottom, p0.x, p0.y, src.cx, src.cy);
            }
            let _ = DestroyWindow(dst);
        }
    }

    /// Снимок окна через WGC (окно может быть за краем экрана). BGRA, w, h.
    fn wgc_grab(g: &Gfx, h: HWND) -> Option<(Vec<u8>, u32, u32)> {
        use windows::core::Interface;
        use windows::Graphics::Capture::*;
        use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
        use windows::Graphics::DirectX::DirectXPixelFormat;
        use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
        use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
        unsafe {
            let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().ok()?;
            let item: GraphicsCaptureItem = interop.CreateForWindow(h).ok()?;
            let device: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&g.dxgi).ok()?.cast().ok()?;
            let size = item.Size().ok()?;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&device, DirectXPixelFormat::B8G8R8A8UIntNormalized, 1, size).ok()?;
            let session = pool.CreateCaptureSession(&item).ok()?;
            let _ = session.SetIsBorderRequired(false);
            let _ = session.SetIsCursorCaptureEnabled(false);
            session.StartCapture().ok()?;
            let t = Instant::now();
            let mut out = None;
            while t.elapsed() < Duration::from_secs(3) {
                pump();
                if let Ok(f) = pool.TryGetNextFrame() {
                    let cs = f.ContentSize().ok()?;
                    let tex: ID3D11Texture2D = f.Surface().ok()?.cast::<IDirect3DDxgiInterfaceAccess>().ok()?.GetInterface().ok()?;
                    let mut td = D3D11_TEXTURE2D_DESC::default();
                    tex.GetDesc(&mut td);
                    let sd = D3D11_TEXTURE2D_DESC { Usage: D3D11_USAGE_STAGING, BindFlags: 0, CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32, MiscFlags: 0, ..td };
                    let mut st = None;
                    g.d3d.CreateTexture2D(&sd, None, Some(&mut st)).ok()?;
                    let st = st?;
                    g.ctx.CopyResource(&st, &tex);
                    let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                    g.ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m)).ok()?;
                    let (w, hh) = (cs.Width.min(td.Width as i32) as u32, cs.Height.min(td.Height as i32) as u32);
                    let mut px = vec![0u8; (w * hh * 4) as usize];
                    for y in 0..hh as usize {
                        let src = std::slice::from_raw_parts((m.pData as *const u8).add(y * m.RowPitch as usize), (w * 4) as usize);
                        px[y * (w * 4) as usize..(y + 1) * (w * 4) as usize].copy_from_slice(src);
                    }
                    g.ctx.Unmap(&st, 0);
                    let _ = f.Close();
                    out = Some((px, w, hh));
                    break;
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            let _ = session.Close();
            let _ = pool.Close();
            out
        }
    }

    fn pump() {
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let _ = DwmFlush();
        }
    }

    extern "system" fn plain_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        unsafe { DefWindowProcW(h, m, w, l) }
    }

    /// Где миниатюра DWM относительно слоёв DirectComposition того же окна (верхнего и нижнего).
    #[test]
    #[ignore]
    fn probe_thumb_layering() {
        use windows::Win32::Graphics::Dxgi::*;
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let hinst: HINSTANCE = GetModuleHandleW(None).expect("module").into();
            assert!(register_class(hinst));
            let green = CreateSolidBrush(COLORREF(0x0000FF00));
            let wc = WNDCLASSEXW { cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32, lpfnWndProc: Some(plain_proc), hInstance: hinst, hbrBackground: green, lpszClassName: w!("AquaProbeGreen"), ..Default::default() };
            RegisterClassExW(&wc);
            let (x0, y0) = (-26000, -26000);
            let src = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP, w!("AquaProbeGreen"), w!("probe src"), WS_POPUP, x0, y0, 200, 100, None, None, Some(hinst), None).expect("src");
            let _ = ShowWindow(src, SW_SHOWNOACTIVATE);
            let _ = UpdateWindow(src);
            let gs = Gfx::new(src, 200, 100).expect("gfx src");
            gs.ctx.ClearRenderTargetView(&gs.rtv, &[0.0, 1.0, 0.0, 1.0]);
            gs.present();
            let dst = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP, CLASS, w!("probe dst"), WS_POPUP, x0, y0 + 300, 200, 100, None, None, Some(hinst), None).expect("dst");
            let _ = ShowWindow(dst, SW_SHOWNOACTIVATE);
            let g = Gfx::new(dst, 200, 100).expect("gfx");
            // верхний слой (topmost target): красный слева
            g.clear();
            let d = g.d2d.clone();
            let br = d.CreateSolidColorBrush(&color(1.0, 0.0, 0.0, 1.0), None).unwrap();
            d.BeginDraw();
            d.FillRectangle(&rect(0.0, 0.0, 100.0, 100.0), &br);
            d.EndDraw(None, None).unwrap();
            g.present();
            // нижний слой (не topmost target): синий везде
            let adapter = g.dxgi.GetAdapter().unwrap();
            let factory: IDXGIFactory2 = adapter.GetParent().unwrap();
            let desc = DXGI_SWAP_CHAIN_DESC1 { Width: 200, Height: 100, Format: DXGI_FORMAT_B8G8R8A8_UNORM, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT, BufferCount: 2, Scaling: DXGI_SCALING_STRETCH, SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED, ..Default::default() };
            let sw2 = factory.CreateSwapChainForComposition(&g.dxgi, &desc, None).unwrap();
            let bb: ID3D11Texture2D = sw2.GetBuffer(0).unwrap();
            let mut rtv = None;
            g.d3d.CreateRenderTargetView(&bb, None, Some(&mut rtv)).unwrap();
            g.ctx.ClearRenderTargetView(&rtv.unwrap(), &[0.0, 0.0, 1.0, 1.0]);
            let _ = sw2.Present(0, DXGI_PRESENT(0));
            let t2 = g.dcomp.CreateTargetForHwnd(dst, false).unwrap();
            let v2 = g.dcomp.CreateVisual().unwrap();
            v2.SetContent(&sw2).unwrap();
            t2.SetRoot(&v2).unwrap();
            g.dcomp.Commit().unwrap();
            // миниатюра зелёного окна на всё окно
            let id = DwmRegisterThumbnail(dst, src).expect("thumb");
            let props = DWM_THUMBNAIL_PROPERTIES { dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_VISIBLE | DWM_TNP_OPACITY, rcDestination: RECT { left: 0, top: 0, right: 200, bottom: 100 }, opacity: 255, fVisible: true.into(), ..Default::default() };
            DwmUpdateThumbnailProperties(id, &props).unwrap();
            for _ in 0..10 {
                pump();
            }
            std::thread::sleep(Duration::from_millis(300));
            pump();
            let name = |p: &[u8]| format!("bgra({},{},{},{})", p[0], p[1], p[2], p[3]);
            match wgc_grab(&g, src) {
                Some((px, w, _)) => eprintln!("источник: {}", name(&px[((50 * w + 100) * 4) as usize..])),
                None => eprintln!("источник: WGC не снял"),
            }
            match wgc_grab(&g, dst) {
                Some((px, w, h)) => {
                    eprintln!("окно {w}x{h}: слева (верхний слой красный) {}, справа (нижний слой синий) {}", name(&px[((50 * w + 50) * 4) as usize..]), name(&px[((50 * w + 150) * 4) as usize..]));
                }
                None => eprintln!("окно: WGC не снял"),
            }
            let _ = DwmUnregisterThumbnail(id);
            drop(t2);
            let _ = DestroyWindow(dst);
            let _ = DestroyWindow(src);
        }
    }
}
