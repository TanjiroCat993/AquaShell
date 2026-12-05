//! Чёлка в стиле MacBook: прилипает к верхнему краю экрана, всегда глубоко чёрная.
//! Наведение: сразу лёгкое «подглядывание», через 0.25 с раскрытие вниз. Уход курсора: закрытие через 150 мс.
//! Состояния: покой, музыка («крылья»: обложка слева, полоски справа), громкость (HUD), раскрытые карточки.
//! При запуске чёлка «вырастает» из края экрана, при выходе уходит обратно в край.
//! Спецификация: docs/notch-spec-v0.2.md (параметры пружин и размеры взяты из boring.notch).
//!
//! Несколько мониторов: на каждом своя чёлка (`Notch`, своё окно, своя графика, своё наведение и пружины),
//! общие данные (медиа, громкость, настройки) одни на всех и живут в `Island`. Служебное скрытое окно
//! (hub) получает уведомления медиа и громкости, смену мониторов, события окон и таймеры.
//!
//! Пропуск кликов (notch_clickthrough): если под закрытой чёлкой лежит чужое окно (вкладки браузера,
//! кнопки заголовка развёрнутого окна), чёлка становится «призрачной»: WS_EX_TRANSPARENT (клики насквозь),
//! при подходе курсора бледнеет до 35%. Курсор продержался над ней hover_ms: стиль снимается, чёлка
//! раскрывается и снова кликабельна. Что лежит под чёлкой, проверяем по событиям окон (SetWinEventHook),
//! при входе курсора в чёлку и при входе в верхнюю полосу; постоянного опроса окон нет.
//! Слежение за курсором в призрачном режиме: таймер 250 мс (GetCursorPos), а пока курсор в полосе
//! 40 px у чёлки, таймер 50 мс. Низкоуровневый хук мыши дороже: будит процесс на каждое движение мыши
//! по всей системе, а если наш поток занят кадром, тормозит курсор всем; Windows ещё и молча снимает
//! такие хуки после таймаутов. Таймер 250 мс это 4 пробуждения в секунду и одно GetCursorPos.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::time::{Duration, Instant};

use windows::core::{w, Interface, Result, BOOL, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectComposition::IDCompositionEffectGroup;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_numerics::Matrix3x2;

use crate::anim::{lerp, Spring};
use crate::audio::{Audio, WM_APP_VOLUME};
use crate::gfx::{color, rect, Gfx};
use crate::glass::{Glass, Params};
use crate::media::{Cmd, Media, WM_APP_MEDIA};
use crate::menu::{self, MenuItem, WM_APP_MENU};

/// Размер окна (логические пиксели): самое большое состояние 380x104 плюс запас под тень и крупный размер.
pub const WIN_W: f32 = 460.0;
pub const WIN_H: f32 = 136.0;

const CLASS: PCWSTR = w!("AquaShellIsland");
const HUB_CLASS: PCWSTR = w!("AquaShellIslandHub");

const WM_MOUSELEAVE_: u32 = 0x02A3;
/// события окон (склеенные), просьба перечитать настройки
const WM_APP_WINEV: u32 = 0x8000 + 41;
const WM_APP_RELOAD: u32 = 0x8000 + 42;

// таймеры окна чёлки
const T_LEAVE: usize = 2;
const T_TRANSIENT: usize = 3;
const T_PROGRESS: usize = 4;
const T_BARS: usize = 5;
const T_OPEN: usize = 6;
const T_INTRO: usize = 7;
const T_EXIT: usize = 8;
// таймеры служебного окна
const T_HOUSE: usize = 1;
const T_SLOW: usize = 11;
const T_FAST: usize = 12;
const T_REBUILD: usize = 13;
const T_COVER: usize = 14;

const MI_TOGGLE: u32 = 1;
const MI_NEXT: u32 = 2;
const MI_AUTOSTART: u32 = 3;
const MI_RESTART: u32 = 4;
const MI_EXIT: u32 = 5;
const MI_SETTINGS: u32 = 6;
const MI_SIZE: u32 = 20; // 20.. = пункты размера из SIZES
const SIZES: [(f32, &str); 3] = [(0.85, "Размер: маленький"), (1.0, "Размер: обычный"), (1.15, "Размер: крупный")];

/// Призрачная чёлка: непрозрачность при подходе курсора, полоса слежения, минимальная задержка раскрытия.
const GHOST_ALPHA: f32 = 0.35;
const BAND_H: f32 = 40.0;
const BAND_SIDE: f32 = 40.0;
const GHOST_DWELL_MIN_MS: u32 = 200;
const SLOW_MS: u32 = 250;
const FAST_MS: u32 = 50;

#[derive(Clone, Copy, PartialEq, Debug)]
enum View {
    Intro,
    Idle,
    Music,
    Volume,
}

/// Что сейчас нарисовано внутри: вид и раскрыто ли.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Face {
    view: View,
    open: bool,
}

/// Ключи настроек чёлки (перечитываются на лету через reload_settings).
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Cfg {
    pub hover_ms: u32,
    pub show_volume: bool,
    pub wings: bool,
    pub volume_ms: u32,
    pub all_screens: bool,
    pub clickthrough: bool,
    pub size: f32,
}

impl Cfg {
    fn load() -> Cfg {
        Cfg::from_fn(crate::setting, crate::ui_size())
    }

    fn from_fn(get: impl Fn(&str) -> Option<String>, size: f32) -> Cfg {
        let flag = |k: &str| get(k).map(|v| v.trim() != "0").unwrap_or(true);
        let num = |k: &str| get(k).and_then(|v| v.trim().parse::<f32>().ok()).filter(|v| v.is_finite());
        Cfg {
            hover_ms: num("notch_hover_ms").map(|v| v.max(0.0) as u32).unwrap_or(250).min(1000),
            show_volume: flag("notch_volume"),
            wings: flag("notch_wings"),
            volume_ms: num("notch_volume_ms").map(|v| v.max(0.0) as u32).unwrap_or(1800).clamp(1000, 4000),
            all_screens: flag("notch_all_screens"),
            clickthrough: flag("notch_clickthrough"),
            size,
        }
    }
}

/// Где стоит чёлка: монитор, окно (физические пиксели), масштаб.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Place {
    hmon: isize,
    mon: RECT,
    dpi: u32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    s: f32,
}

/// Отложенные действия: они синхронно шлют сообщения нашим окнам, поэтому выполняются вне заимствования.
enum Act {
    ExStyle(HWND, bool),
    Show(HWND, bool),
    Topmost(HWND),
    Rebuild(bool),
}

/// События чёлки, которые решаются на уровне всех чёлок.
enum Ev {
    Menu(u32),
    Exit,
    Display,
}

struct Fonts {
    title: IDWriteTextFormat,
    sub: IDWriteTextFormat,
    small: IDWriteTextFormat,
    clock: IDWriteTextFormat,
    brand: IDWriteTextFormat,
    icon: IDWriteTextFormat,
    icon_mid: IDWriteTextFormat,
    icon_big: IDWriteTextFormat,
}

struct Btn {
    rc: D2D_RECT_F,
    cmd: u8, // 1 назад, 2 плей/пауза, 3 вперёд
}

thread_local! {
    static ISL: RefCell<Option<Island>> = const { RefCell::new(None) };
    static DEFER: RefCell<Vec<Act>> = const { RefCell::new(Vec::new()) };
    /// уведомления, пришедшие, пока состояние было занято: доделаем в следующем кадре
    static LOST: Cell<u8> = const { Cell::new(0) };
}
static HUB: AtomicIsize = AtomicIsize::new(0);
static EV_PENDING: AtomicBool = AtomicBool::new(false);

const LOST_MEDIA: u8 = 1;
const LOST_VOLUME: u8 = 2;
const LOST_WINEV: u8 = 4;
const LOST_RELOAD: u8 = 8;

fn defer(a: Act) {
    DEFER.with(|d| d.borrow_mut().push(a));
}

pub struct Notch {
    hwnd: HWND,
    hmon: isize,
    mon: RECT,
    dpi: u32,
    wx: i32,
    wy: i32,
    s: f32,
    g: Gfx,
    glass: Option<Glass>,
    media: Rc<Media>,
    audio: Rc<RefCell<Audio>>,
    cfg: Cfg,
    fonts: Fonts,
    brush: ID2D1SolidColorBrush,
    // геометрия (полная ширина вместе с плечами)
    sw: Spring,
    sh: Spring,
    sr: Spring,
    ss: Spring,
    glassy: Spring,
    shadow: Spring,
    content: Spring,
    hover_k: Spring,
    press: [Spring; 3],
    btn_hot: [Spring; 3],
    /// непрозрачность всего окна (призрачный режим), применяется через DirectComposition
    fade: Spring,
    // состояние
    hover: bool,
    peek: bool,
    expanded: bool,
    view: View,
    face: Face,
    shown: Face,
    transient_until: Option<Instant>,
    vol_shown: f32,
    mouse: (f32, f32),
    t0: Instant,
    last_frame: Instant,
    bars: [f32; 4],
    bar_targets: [f32; 4],
    last_bar_shuffle: Instant,
    rng: u32,
    cover_bmp: Option<(u64, ID2D1Bitmap1)>,
    buttons: Vec<Btn>,
    pressed: Option<usize>,
    hidden_fullscreen: bool,
    region_rc: (i32, i32, i32, i32),
    need_frame: bool,
    intro_step: u8,
    intro_t: Option<Instant>,
    exiting: u8,
    // пропуск кликов
    /// под закрытой чёлкой лежит чужое окно
    cover: bool,
    /// окно сейчас WS_EX_TRANSPARENT
    ghost: bool,
    /// курсор в верхней полосе у чёлки (по последнему тику)
    in_band: bool,
    /// с какого момента курсор над призрачной чёлкой
    over_since: Option<Instant>,
    /// раскрылась из призрачного режима, WM_MOUSEMOVE ещё не было
    ghost_opened: bool,
    leave_armed: bool,
    alpha_applied: f32,
    effect: Option<IDCompositionEffectGroup>,
}

fn text_format(dw: &IDWriteFactory, family: PCWSTR, weight: DWRITE_FONT_WEIGHT, size: f32) -> Result<IDWriteTextFormat> {
    unsafe {
        let f = dw.CreateTextFormat(family, None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("ru-ru"))?;
        f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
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

fn smooth(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Перенастроить пружину, сохранив её текущую позицию и скорость.
fn tune(sp: &mut Spring, target: f32, response: f32, damping: f32) {
    let w = std::f32::consts::TAU / response.max(0.05);
    sp.stiffness = w * w;
    sp.damping = 2.0 * damping * w;
    sp.target = target;
}

fn rc_contains(r: &RECT, p: POINT) -> bool {
    p.x >= r.left && p.x < r.right && p.y >= r.top && p.y < r.bottom
}

fn rc_intersects(a: &RECT, b: &RECT) -> bool {
    a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
}

impl Notch {
    fn new(hwnd: HWND, p: Place, cfg: Cfg, media: Rc<Media>, audio: Rc<RefCell<Audio>>, intro: bool) -> Result<Notch> {
        let s = p.s;
        let g = Gfx::new(hwnd, p.w as u32, p.h as u32)?;
        let glass = match Glass::new(&g) {
            Ok(gl) => Some(gl),
            Err(e) => {
                crate::log(&format!("шейдер недоступен, рисую через D2D: {e}"));
                None
            }
        };
        let dw = &g.dwrite;
        let ui = w!("Segoe UI Variable Text");
        let disp = w!("Segoe UI Variable Display");
        // текст уменьшается мягче формы, чтобы оставаться читаемым с дивана
        let uis = cfg.size;
        let fs = s / uis * (0.5 + 0.5 * uis);
        let fonts = Fonts {
            title: text_format(dw, disp, DWRITE_FONT_WEIGHT_SEMI_BOLD, 14.0 * fs)?,
            sub: text_format(dw, ui, DWRITE_FONT_WEIGHT_NORMAL, 12.0 * fs)?,
            small: text_format(dw, ui, DWRITE_FONT_WEIGHT_NORMAL, 11.0 * fs)?,
            clock: text_format(dw, disp, DWRITE_FONT_WEIGHT_LIGHT, 28.0 * fs)?,
            brand: text_format(dw, disp, DWRITE_FONT_WEIGHT_SEMI_BOLD, 13.0 * fs)?,
            icon: text_format(dw, icon_family(), DWRITE_FONT_WEIGHT_NORMAL, 14.0 * fs)?,
            icon_mid: text_format(dw, icon_family(), DWRITE_FONT_WEIGHT_NORMAL, 16.0 * fs)?,
            icon_big: text_format(dw, icon_family(), DWRITE_FONT_WEIGHT_NORMAL, 22.0 * fs)?,
        };
        let brush = unsafe { g.d2d.CreateSolidColorBrush(&color(1.0, 1.0, 1.0, 1.0), None)? };
        let seed = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(7)) ^ 0x9E37_79B9 ^ (p.hmon as u32);
        let (w0, h0) = if intro { (56.0 * s, 0.0) } else { (176.0 * s, 28.0 * s) };
        let mut n = Notch {
            hwnd,
            hmon: p.hmon,
            mon: p.mon,
            dpi: p.dpi,
            wx: p.x,
            wy: p.y,
            s,
            g,
            glass,
            media,
            audio,
            cfg,
            fonts,
            brush,
            // интро: узкая полоска нулевой высоты над краем экрана; без интро сразу закрытая чёлка
            sw: Spring::apple(w0, 0.45, 0.72),
            sh: Spring::apple(h0, 0.35, 0.75),
            sr: Spring::apple(10.0 * s, 0.4, 0.9),
            ss: Spring::apple(6.0 * s, 0.4, 0.9),
            glassy: Spring::unit(0.6, 0.4, 1.0),
            shadow: Spring::unit(0.0, 0.38, 1.0),
            content: Spring::unit(0.0, 0.32, 1.0),
            hover_k: Spring::unit(0.0, 0.3, 1.0),
            press: [Spring::unit(1.0, 0.3, 0.55); 3],
            btn_hot: [Spring::unit(0.0, 0.12, 1.0); 3],
            fade: Spring::unit(1.0, 0.22, 1.0),
            hover: false,
            peek: false,
            expanded: false,
            view: if intro { View::Intro } else { View::Idle },
            face: Face { view: if intro { View::Intro } else { View::Idle }, open: false },
            shown: Face { view: if intro { View::Intro } else { View::Idle }, open: false },
            transient_until: None,
            vol_shown: 0.0,
            mouse: (-1.0, -1.0),
            t0: Instant::now(),
            last_frame: Instant::now(),
            bars: [0.35; 4],
            bar_targets: [0.35; 4],
            last_bar_shuffle: Instant::now(),
            rng: seed | 1,
            cover_bmp: None,
            buttons: Vec::new(),
            pressed: None,
            hidden_fullscreen: false,
            region_rc: (0, 0, 0, 0),
            need_frame: true,
            intro_step: 0,
            intro_t: None,
            exiting: 0,
            cover: false,
            ghost: false,
            in_band: false,
            over_since: None,
            ghost_opened: false,
            leave_armed: false,
            alpha_applied: 1.0,
            effect: None,
        };
        if intro {
            n.start_intro();
        } else {
            n.retarget();
        }
        Ok(n)
    }

    fn rand01(&mut self) -> f32 {
        // xorshift: случайные высоты полосок
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.rng = x;
        (x >> 8) as f32 / (1u32 << 24) as f32
    }

    // ---------------- интро и выход ----------------

    fn start_intro(&mut self) {
        // 1) высота 0 -> 28: чёлка выезжает из края экрана
        let s = self.s;
        self.intro_step = 1;
        tune(&mut self.sh, 28.0 * s, 0.35, 0.75);
        self.set_region_now(true);
        unsafe {
            SetTimer(Some(self.hwnd), T_INTRO, 120, None);
        }
    }

    fn intro_next(&mut self) {
        let s = self.s;
        unsafe {
            let _ = KillTimer(Some(self.hwnd), T_INTRO);
        }
        match self.intro_step {
            1 => {
                // 2) ширина 56 -> 176 с лёгким перелётом
                tune(&mut self.sw, 176.0 * s, 0.45, 0.72);
                self.intro_step = 2;
                unsafe {
                    SetTimer(Some(self.hwnd), T_INTRO, 330, None);
                }
            }
            2 => {
                // 3) «вдох»: короткое раскрытие с названием и бегущим бликом
                tune(&mut self.sw, 300.0 * s, 0.42, 0.8);
                tune(&mut self.sh, 48.0 * s, 0.42, 0.8);
                tune(&mut self.sr, 18.0 * s, 0.42, 0.8);
                tune(&mut self.ss, 9.0 * s, 0.42, 0.8);
                self.shadow.set(0.35);
                self.glassy.set(1.0);
                self.face = Face { view: View::Intro, open: true };
                self.shown = self.face;
                tune(&mut self.content, 1.0, 0.32, 1.0);
                self.intro_t = Some(Instant::now());
                self.intro_step = 3;
                unsafe {
                    SetTimer(Some(self.hwnd), T_INTRO, 1700, None);
                }
            }
            _ => {
                // 4) закрытие и обычная работа
                self.intro_step = 0;
                self.intro_t = None;
                self.view = View::Idle;
                if std::env::args().any(|a| a == "--open") {
                    // для проверки без мыши: сразу раскрытый вид
                    self.expanded = true;
                    self.peek = true;
                }
                self.retarget();
            }
        }
        self.need_frame = true;
    }

    fn begin_exit(&mut self) {
        if self.exiting > 0 {
            return;
        }
        self.exiting = 1;
        self.intro_step = 0;
        self.intro_t = None;
        self.expanded = false;
        self.peek = false;
        self.fade.set(1.0);
        tune(&mut self.content, 0.0, 0.2, 1.0);
        self.shadow.set(0.0);
        let s = self.s;
        // 1) свернуться до обычной чёлки, 2) сузиться, 3) уйти в край экрана
        tune(&mut self.sw, 176.0 * s, 0.30, 1.0);
        tune(&mut self.sh, 28.0 * s, 0.30, 1.0);
        tune(&mut self.sr, 10.0 * s, 0.30, 1.0);
        tune(&mut self.ss, 6.0 * s, 0.30, 1.0);
        unsafe {
            let _ = KillTimer(Some(self.hwnd), T_INTRO);
            SetTimer(Some(self.hwnd), T_EXIT, 220, None);
        }
        self.need_frame = true;
    }

    fn exit_next(&mut self) {
        let s = self.s;
        unsafe {
            let _ = KillTimer(Some(self.hwnd), T_EXIT);
        }
        match self.exiting {
            1 => {
                tune(&mut self.sw, 56.0 * s, 0.30, 1.0);
                self.exiting = 2;
                unsafe {
                    SetTimer(Some(self.hwnd), T_EXIT, 80, None);
                }
            }
            2 => {
                tune(&mut self.sh, 0.0, 0.28, 1.0);
                tune(&mut self.ss, 0.0, 0.28, 1.0);
                self.glassy.set(0.0);
                self.exiting = 3;
                // страховка: через 700 мс выходим в любом случае
                unsafe {
                    SetTimer(Some(self.hwnd), T_EXIT, 700, None);
                }
            }
            3 => {
                // готово: выход из цикла ставит Island, когда ушли все чёлки
                self.exiting = 4;
            }
            _ => {}
        }
        self.need_frame = true;
    }

    // ---------------- состояние и цели анимации ----------------

    fn music_active(&self) -> bool {
        let m = self.media.state.lock().unwrap();
        m.has_session && (m.playing || !m.title.is_empty())
    }

    fn music_playing(&self) -> bool {
        let m = self.media.state.lock().unwrap();
        m.has_session && m.playing
    }

    /// Показать HUD громкости на ms миллисекунд.
    fn show_volume_hud(&mut self, ms: u32) {
        self.transient_until = Some(Instant::now() + Duration::from_millis(ms as u64));
        unsafe {
            SetTimer(Some(self.hwnd), T_TRANSIENT, ms, None);
        }
        self.retarget();
    }

    fn retarget(&mut self) {
        self.sync_ghost();
        if self.intro_step > 0 || self.exiting > 0 {
            return;
        }
        let s = self.s;
        let transient = self.transient_until.map(|t| t > Instant::now()).unwrap_or(false);
        self.view = if transient {
            View::Volume
        } else if self.music_active() {
            View::Music
        } else {
            View::Idle
        };
        let open = self.expanded && self.view != View::Volume;
        // (полная ширина, высота, низ R, плечо R): docs/notch-spec-v0.2.md
        let (mut w, mut h, mut r, mut sh) = match (self.view, open) {
            (View::Music, true) => (380.0, 104.0, 20.0, 12.0),
            (_, true) => (240.0, 74.0, 18.0, 10.0),
            (View::Volume, _) => (300.0, 40.0, 16.0, 8.0),
            (View::Music, false) if self.cfg.wings => (264.0, 28.0, 10.0, 6.0),
            _ => (176.0, 28.0, 10.0, 6.0),
        };
        if self.peek && !open && self.view != View::Volume {
            w += 8.0;
            h += 2.0;
            r += 1.0;
            sh += 1.0;
        }
        let was_open = self.face.open;
        let (resp, damp) = if open && !was_open {
            (0.42, 0.80) // открытие: живая пружина с небольшим перелётом
        } else if !open && was_open {
            (0.45, 1.00) // закрытие: спокойно, без отскока
        } else {
            (0.38, 0.82) // подглядывание и смена состояния
        };
        tune(&mut self.sw, w * s, resp, damp);
        tune(&mut self.sh, h * s, resp, damp);
        tune(&mut self.sr, r * s, resp, damp);
        tune(&mut self.ss, sh * s, resp, damp);
        self.glassy.set(if open { 1.0 } else { 0.6 });
        self.shadow.set(if open || self.view == View::Volume {
            1.0
        } else if self.peek {
            0.35
        } else {
            0.0
        });
        self.hover_k.set(if self.hover { 1.0 } else { 0.0 });
        let face = Face { view: self.view, open };
        if face != self.face {
            self.face = face;
            // старое содержимое уходит быстро, новое войдёт, когда старое погаснет
            tune(&mut self.content, 0.0, 0.20, 1.0);
        } else if self.shown == self.face {
            tune(&mut self.content, 1.0, 0.32, 1.0);
        }
        unsafe {
            // полоски рисуются только в закрытой чёлке с крыльями: в раскрытом виде и без крыльев
            // кадры по таймеру шли бы впустую (одна и та же картинка 24 раза в секунду)
            if self.view == View::Music && !open && self.cfg.wings && self.music_playing() {
                SetTimer(Some(self.hwnd), T_BARS, 42, None); // полоски ~24 кадра в секунду
            } else {
                let _ = KillTimer(Some(self.hwnd), T_BARS);
            }
            if open && self.view == View::Music {
                SetTimer(Some(self.hwnd), T_PROGRESS, 500, None);
            } else {
                let _ = KillTimer(Some(self.hwnd), T_PROGRESS);
            }
        }
        self.grow_region();
        self.need_frame = true;
    }

    // ---------------- пропуск кликов ----------------

    /// Ширина закрытой чёлки (физические пиксели) в текущем виде.
    fn closed_w(&self) -> f32 {
        (if self.view == View::Music && self.cfg.wings { 264.0 } else { 176.0 }) * self.s
    }

    fn screen_cx(&self) -> i32 {
        self.wx + self.g.w as i32 / 2
    }

    /// Прямоугольник закрытой чёлки на экране. Снизу на 6 px меньше: окно, которое начинается под
    /// строкой меню (своей высотой 28 или MyDockFinder высотой 24) и задевает край чёлки на пару
    /// пикселей, не считается лежащим под ней.
    fn closed_screen_rect(&self) -> RECT {
        let half = (self.closed_w() / 2.0).round() as i32;
        let cx = self.screen_cx();
        RECT { left: cx - half + 2, top: self.wy, right: cx + half - 2, bottom: self.wy + (28.0 * self.s).floor() as i32 - 6 }
    }

    fn mon_rect(&self) -> RECT {
        self.mon
    }

    /// Верхняя полоса у чёлки: пока курсор в ней, следим за ним часто.
    fn band_rect(&self) -> RECT {
        let half = (self.closed_w() / 2.0 + BAND_SIDE * self.s).round() as i32;
        let cx = self.screen_cx();
        RECT { left: cx - half, top: self.wy, right: cx + half, bottom: self.wy + (BAND_H * self.s).round() as i32 }
    }

    /// Курсор «над чёлкой» в призрачном режиме (с небольшим запасом).
    fn over_rect(&self) -> RECT {
        let half = (self.closed_w() / 2.0 + 4.0 * self.s).round() as i32;
        let cx = self.screen_cx();
        RECT { left: cx - half, top: self.wy, right: cx + half, bottom: self.wy + (32.0 * self.s).round() as i32 }
    }

    fn ghost_wanted(&self) -> bool {
        self.cfg.clickthrough && self.cover && !self.expanded && self.intro_step == 0 && self.exiting == 0 && !self.hidden_fullscreen
    }

    /// Включить или выключить призрачный режим по текущему состоянию.
    fn sync_ghost(&mut self) {
        let want = self.ghost_wanted();
        if want == self.ghost {
            return;
        }
        self.ghost = want;
        defer(Act::ExStyle(self.hwnd, want));
        if want {
            // клики уходят в окно под чёлкой; наведение дальше отслеживает таймер
            self.ghost_opened = false;
            self.hover = false;
            self.hover_k.set(0.0);
            for b in self.btn_hot.iter_mut() {
                b.set(0.0);
            }
            unsafe {
                let _ = KillTimer(Some(self.hwnd), T_OPEN);
            }
        } else {
            self.in_band = false;
            self.over_since = None;
            self.fade.set(1.0);
            if !self.expanded && !self.hover {
                // «подглядывание» из призрачного режима: без этого оно залипало бы до движения мыши
                self.peek = false;
            }
        }
        self.need_frame = true;
    }

    fn set_cover(&mut self, c: bool) {
        if c != self.cover {
            self.cover = c;
            self.retarget();
        }
    }

    /// Призрачная чёлка: курсор продержался над ней, раскрываемся и снова принимаем клики.
    fn ghost_open(&mut self) {
        self.over_since = None;
        self.ghost_opened = true;
        self.leave_armed = false;
        self.expanded = true;
        self.peek = true;
        self.retarget();
    }

    /// Тик слежения за курсором (таймер служебного окна). p: позиция курсора на экране.
    fn track_tick(&mut self, p: POINT) {
        if self.hidden_fullscreen {
            self.in_band = false;
            return;
        }
        if self.ghost {
            let band = rc_contains(&self.band_rect(), p);
            self.in_band = band;
            let a = if band { GHOST_ALPHA } else { 1.0 };
            if (self.fade.target - a).abs() > 0.001 {
                self.fade.set(a);
                self.need_frame = true;
            }
            if rc_contains(&self.over_rect(), p) {
                match self.over_since {
                    None => {
                        self.over_since = Some(Instant::now());
                        if !self.peek {
                            // лёгкое «подглядывание» показывает, что чёлка сейчас откроется
                            self.peek = true;
                            self.retarget();
                        }
                    }
                    Some(t) if t.elapsed() >= Duration::from_millis(self.cfg.hover_ms.max(GHOST_DWELL_MIN_MS) as u64) => self.ghost_open(),
                    _ => {}
                }
            } else if self.over_since.take().is_some() && self.peek && !self.expanded {
                self.peek = false;
                self.retarget();
            }
        } else {
            self.in_band = false;
            if self.ghost_opened && self.expanded && !self.hover && !self.leave_armed {
                // раскрылись без движения мыши над окном: уход курсора ловим здесь
                let (x, y) = ((p.x - self.wx) as f32, (p.y - self.wy) as f32);
                if !self.point_in_shape(x, y) {
                    self.leave_armed = true;
                    unsafe {
                        SetTimer(Some(self.hwnd), T_LEAVE, 150, None);
                    }
                }
            }
        }
    }

    /// Применить непрозрачность окна (DirectComposition: без перерисовки содержимого).
    fn apply_alpha(&mut self, a: f32) {
        self.alpha_applied = a;
        unsafe {
            if a >= 0.999 {
                if self.effect.take().is_some() {
                    let _ = self.g.visual.SetEffect(None::<&windows::Win32::Graphics::DirectComposition::IDCompositionEffect>);
                }
            } else {
                if self.effect.is_none() {
                    match self.g.dcomp.CreateEffectGroup() {
                        Ok(e) => {
                            let _ = self.g.visual.SetEffect(&e);
                            self.effect = Some(e);
                        }
                        Err(e) => {
                            crate::log(&format!("чёлка: прозрачность недоступна: {e}"));
                            return;
                        }
                    }
                }
                if let Some(e) = &self.effect {
                    let _ = e.SetOpacity2(a);
                }
            }
            let _ = self.g.dcomp.Commit();
        }
    }

    /// Прямоугольник области кликов для текущей цели (с запасом под тень, если раскрыто).
    fn target_region(&self) -> (i32, i32, i32, i32) {
        let s = self.s;
        let w = self.sw.target.max(self.sw.value);
        let h = self.sh.target.max(self.sh.value);
        let margin = if self.shadow.target > 0.5 { 14.0 * s } else { 6.0 * s };
        let cx = self.g.w as f32 / 2.0;
        (
            (cx - w / 2.0 - margin).floor() as i32,
            -40,
            (cx + w / 2.0 + margin).ceil() as i32,
            (h + margin).ceil() as i32,
        )
    }

    fn apply_region(&mut self, rc: (i32, i32, i32, i32)) {
        if rc == self.region_rc {
            return;
        }
        self.region_rc = rc;
        unsafe {
            let rgn = CreateRectRgn(rc.0, rc.1, rc.2, rc.3);
            if !rgn.is_invalid() && SetWindowRgn(self.hwnd, Some(rgn), false) == 0 {
                // область не принята: система её не забрала, удаляем сами
                let _ = DeleteObject(rgn.into());
            }
        }
    }

    /// Расширить область сразу, если цель больше текущей.
    fn grow_region(&mut self) {
        let t = self.target_region();
        let c = self.region_rc;
        if c == (0, 0, 0, 0) {
            self.apply_region(t);
        } else if t.0 < c.0 || t.2 > c.2 || t.3 > c.3 {
            self.apply_region((t.0.min(c.0), -40, t.2.max(c.2), t.3.max(c.3)));
        }
    }

    fn set_region_now(&mut self, whole: bool) {
        if whole {
            self.apply_region((0, -40, self.g.w as i32, self.g.h as i32));
        } else {
            let t = self.target_region();
            self.apply_region(t);
        }
    }

    fn springs_settled(&self) -> bool {
        self.sw.settled()
            && self.sh.settled()
            && self.sr.settled()
            && self.ss.settled()
            && self.glassy.settled()
            && self.shadow.settled()
            && self.content.settled()
            && self.hover_k.settled()
            && self.press.iter().all(|p| p.settled())
            && self.btn_hot.iter().all(|p| p.settled())
            && self.fade.settled()
    }

    pub fn wants_frames(&self) -> bool {
        if self.hidden_fullscreen {
            return false;
        }
        self.need_frame || self.intro_t.is_some() || !self.springs_settled()
    }

    pub fn frame(&mut self) {
        let now = Instant::now();
        let dt = now.duration_since(self.last_frame).as_secs_f32().clamp(0.0, 0.05);
        self.last_frame = now;
        self.need_frame = false;
        for sp in [&mut self.sw, &mut self.sh, &mut self.sr, &mut self.ss, &mut self.glassy, &mut self.shadow, &mut self.content, &mut self.hover_k, &mut self.fade] {
            sp.step(dt);
        }
        for sp in self.press.iter_mut().chain(self.btn_hot.iter_mut()) {
            sp.step(dt);
        }
        let a = self.fade.value.clamp(0.0, 1.0);
        if (a - self.alpha_applied).abs() > 0.002 || (a >= 0.999 && self.alpha_applied < 0.999) {
            self.apply_alpha(a);
        }
        // старое содержимое погасло: показываем новое (вход 0.32 с, без отскока)
        if self.shown != self.face && self.content.value < 0.04 {
            self.shown = self.face;
            tune(&mut self.content, 1.0, 0.32, 1.0);
        }
        // всё успокоилось: область кликов точно по форме
        if self.springs_settled() && self.exiting == 0 && self.intro_step == 0 {
            let t = self.target_region();
            self.apply_region(t);
        }
        if self.exiting == 3 && self.sh.value < 0.5 * self.s {
            self.exit_next();
            return;
        }
        if self.view == View::Music && self.music_playing() {
            // полоски: случайные высоты раз в 0.3 с (как в boring.notch), громче звук = выше
            if self.last_bar_shuffle.elapsed() >= Duration::from_millis(300) {
                self.last_bar_shuffle = now;
                let p = self.audio.borrow().peak().clamp(0.0, 1.0);
                for i in 0..4 {
                    let r = self.rand01();
                    self.bar_targets[i] = (0.35 + 0.65 * r) * (0.55 + 0.45 * p.sqrt().max(0.3));
                }
            }
            for i in 0..4 {
                self.bars[i] = lerp(self.bars[i], self.bar_targets[i], (dt * 9.0).min(1.0));
            }
        } else {
            for b in self.bars.iter_mut() {
                *b = lerp(*b, 0.35, (dt * 9.0).min(1.0));
            }
        }
        self.render();
    }

    // ---------------- отрисовка ----------------

    /// (центр x, ширина тела, высота, низ R, плечо R)
    fn shape(&self) -> (f32, f32, f32, f32, f32) {
        let ss = self.ss.value.max(0.0);
        let w = (self.sw.value - 2.0 * ss).max(2.0);
        let h = self.sh.value.max(0.0);
        let r = self.sr.value.min(h).max(0.0);
        (self.g.w as f32 / 2.0, w, h, r, ss)
    }

    fn render(&mut self) {
        self.draw_frame();
        self.g.present();
    }

    /// Нарисовать кадр в задний буфер (без Present: превью читает буфер до показа).
    fn draw_frame(&mut self) {
        self.g.clear();
        let (cx, w, h, r, ss) = self.shape();
        let sweep = self.intro_t.map(|t| {
            let k = (t.elapsed().as_secs_f32() / 0.9).clamp(0.0, 1.0);
            let e = k * k * (3.0 - 2.0 * k);
            -1.2 + 2.4 * e
        });
        if h > 0.3 {
            if let Some(gl) = &self.glass {
                let p = Params {
                    view_size: [self.g.w as f32, self.g.h as f32],
                    // верх тела уходит за край экрана на радиус: сверху углы прямые
                    shape_center: [cx, (h - r) / 2.0],
                    shape_half: [w / 2.0, (h + r) / 2.0],
                    radius: r,
                    glass: self.glassy.value.clamp(0.0, 1.0),
                    time: self.t0.elapsed().as_secs_f32(),
                    dpi: self.s,
                    shadow: self.shadow.value.clamp(0.0, 1.0),
                    sweep: sweep.unwrap_or(9.0),
                    mouse: [self.mouse.0, self.mouse.1],
                    hover: self.hover_k.value,
                    shoulder: ss,
                    ..Default::default()
                };
                gl.draw(&self.g, &p);
            }
        }
        unsafe {
            let d = self.g.d2d.clone();
            d.BeginDraw();
            d.SetTransform(&Matrix3x2::identity());
            let rr = D2D1_ROUNDED_RECT { rect: rect(cx - w / 2.0, -r - 1.0, cx + w / 2.0, h), radiusX: r, radiusY: r };
            if self.glass.is_none() && h > 0.3 {
                self.brush.SetColor(&color(0.0, 0.0, 0.0, 1.0));
                d.FillRoundedRectangle(&rr, &self.brush);
            }
            let a = self.content.value.clamp(0.0, 1.0);
            self.buttons.clear();
            if a > 0.01 && h > 8.0 {
                // содержимое не вылезает за форму; вход: прозрачность и масштаб 0.94 -> 1 от верхнего центра
                let geo = self.g.d2d_factory.CreateRoundedRectangleGeometry(&rr).ok();
                if let Some(geo) = &geo {
                    let lp = D2D1_LAYER_PARAMETERS1 {
                        contentBounds: rect(-1e6, -1e6, 1e6, 1e6),
                        geometricMask: std::mem::ManuallyDrop::new(geo.cast().ok()),
                        maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                        maskTransform: Matrix3x2::identity(),
                        opacity: 1.0,
                        opacityBrush: std::mem::ManuallyDrop::new(None),
                        layerOptions: D2D1_LAYER_OPTIONS1_NONE,
                    };
                    d.PushLayer(&lp, None);
                }
                let k = 0.94 + 0.06 * a;
                d.SetTransform(&Matrix3x2 { m11: k, m12: 0.0, m21: 0.0, m22: k, m31: cx * (1.0 - k), m32: 0.0 });
                match (self.shown.view, self.shown.open) {
                    (View::Intro, _) => self.draw_intro(cx, w, h, a),
                    (View::Idle, true) => self.draw_idle_open(cx, w, h, a),
                    (View::Music, true) => self.draw_music_open(cx, w, h, a),
                    (View::Music, false) if self.cfg.wings => self.draw_music_wings(cx, w, h, a),
                    (View::Volume, _) => self.draw_volume(cx, w, h, a),
                    _ => {}
                }
                d.SetTransform(&Matrix3x2::identity());
                if geo.is_some() {
                    d.PopLayer();
                }
            }
            if let Err(e) = d.EndDraw(None, None) {
                crate::log(&format!("EndDraw: {e}"));
            }
        }
    }

    fn text(&self, s: &str, f: &IDWriteTextFormat, rc: D2D_RECT_F, c: D2D1_COLOR_F, align: DWRITE_TEXT_ALIGNMENT) {
        let w: Vec<u16> = s.encode_utf16().collect();
        unsafe {
            let _ = f.SetTextAlignment(align);
            let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
            self.brush.SetColor(&c);
            self.g.d2d.DrawText(&w, f, &rc, &self.brush, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
        }
    }

    /// Каскадное появление блоков: i-й блок входит чуть позже предыдущего.
    fn stagger(a: f32, i: usize) -> f32 {
        smooth(i as f32 * 0.09, i as f32 * 0.09 + 0.62, a)
    }

    fn draw_intro(&mut self, cx: f32, w: f32, h: f32, a: f32) {
        if h < 30.0 * self.s {
            return;
        }
        let s = self.s;
        let top = 10.0 * s;
        let _ = w;
        self.text("AquaShell", &self.fonts.brand, rect(cx - 120.0 * s, top, cx + 120.0 * s, h - 4.0 * s), color(1.0, 1.0, 1.0, 0.95 * Self::stagger(a, 1)), DWRITE_TEXT_ALIGNMENT_CENTER);
    }

    fn draw_idle_open(&mut self, cx: f32, w: f32, h: f32, a: f32) {
        let s = self.s;
        let st = unsafe { GetLocalTime() };
        let days = ["воскресенье", "понедельник", "вторник", "среда", "четверг", "пятница", "суббота"];
        let months = ["января", "февраля", "марта", "апреля", "мая", "июня", "июля", "августа", "сентября", "октября", "ноября", "декабря"];
        let time = format!("{:02}:{:02}", st.wHour, st.wMinute);
        let date = format!("{}, {} {}", days[st.wDayOfWeek as usize % 7], st.wDay, months[(st.wMonth as usize).saturating_sub(1) % 12]);
        // компактно: время и под ним дата
        let l = cx - w / 2.0 + 16.0 * s;
        let r = cx + w / 2.0 - 16.0 * s;
        let top = 8.0 * s;
        let _ = h;
        self.text(&time, &self.fonts.clock, rect(l, top, r, top + 36.0 * s), color(1.0, 1.0, 1.0, Self::stagger(a, 0)), DWRITE_TEXT_ALIGNMENT_LEADING);
        self.text(&date, &self.fonts.sub, rect(l, top + 36.0 * s, r, top + 54.0 * s), color(1.0, 1.0, 1.0, 0.55 * Self::stagger(a, 1)), DWRITE_TEXT_ALIGNMENT_LEADING);
    }

    fn cover_bitmap(&mut self) -> Option<ID2D1Bitmap1> {
        let cover = self.media.state.lock().unwrap().cover.clone()?;
        if let Some((gen, bmp)) = &self.cover_bmp {
            if *gen == cover.gen {
                return Some(bmp.clone());
            }
        }
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            colorContext: std::mem::ManuallyDrop::new(None),
        };
        let bmp = unsafe {
            self.g
                .d2d
                .CreateBitmap(D2D_SIZE_U { width: cover.w, height: cover.h }, Some(cover.pixels.as_ptr() as *const _), cover.w * 4, &props)
                .ok()?
        };
        self.cover_bmp = Some((cover.gen, bmp.clone()));
        Some(bmp)
    }

    fn draw_cover(&mut self, rc: D2D_RECT_F, radius: f32, alpha: f32) {
        let d = self.g.d2d.clone();
        let rr = D2D1_ROUNDED_RECT { rect: rc, radiusX: radius, radiusY: radius };
        match self.cover_bitmap() {
            Some(bmp) => unsafe {
                let size = bmp.GetPixelSize();
                let sx = (rc.right - rc.left) / size.width as f32;
                let sy = (rc.bottom - rc.top) / size.height as f32;
                let bp = D2D1_BITMAP_BRUSH_PROPERTIES1 {
                    extendModeX: D2D1_EXTEND_MODE_CLAMP,
                    extendModeY: D2D1_EXTEND_MODE_CLAMP,
                    interpolationMode: D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC,
                };
                if let Ok(br) = d.CreateBitmapBrush(&bmp, Some(&bp), None) {
                    br.SetOpacity(alpha);
                    br.SetTransform(&Matrix3x2 { m11: sx, m12: 0.0, m21: 0.0, m22: sy, m31: rc.left, m32: rc.top });
                    d.FillRoundedRectangle(&rr, &br);
                }
            },
            None => unsafe {
                self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.10 * alpha));
                d.FillRoundedRectangle(&rr, &self.brush);
                let f = if rc.bottom - rc.top > 40.0 * self.s { &self.fonts.icon_big } else { &self.fonts.icon };
                self.text("\u{E8D6}", f, rc, color(1.0, 1.0, 1.0, 0.6 * alpha), DWRITE_TEXT_ALIGNMENT_CENTER);
            },
        }
    }

    /// 4 полоски по 2 px с зазором 2 px, скруглённые (как в boring.notch).
    fn draw_bars(&self, x: f32, cy: f32, hmax: f32, alpha: f32) {
        let s = self.s;
        unsafe {
            self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.9 * alpha));
            for (i, b) in self.bars.iter().enumerate() {
                let hh = (hmax * b).max(2.0 * s);
                let bx = x + i as f32 * 4.0 * s;
                let rr = D2D1_ROUNDED_RECT { rect: rect(bx, cy - hh / 2.0, bx + 2.0 * s, cy + hh / 2.0), radiusX: 1.0 * s, radiusY: 1.0 * s };
                self.g.d2d.FillRoundedRectangle(&rr, &self.brush);
            }
        }
    }

    fn draw_music_wings(&mut self, cx: f32, w: f32, h: f32, a: f32) {
        let s = self.s;
        let l = cx - w / 2.0;
        let r = cx + w / 2.0;
        let side = 18.0 * s;
        let cy = h / 2.0;
        self.draw_cover(rect(l + 8.0 * s, cy - side / 2.0, l + 8.0 * s + side, cy + side / 2.0), 4.0 * s, Self::stagger(a, 0));
        self.draw_bars(r - 8.0 * s - 14.0 * s, cy, 12.0 * s, Self::stagger(a, 1));
    }

    fn draw_music_open(&mut self, cx: f32, w: f32, h: f32, a: f32) {
        let s = self.s;
        let m = self.media.state.lock().unwrap().clone();
        let l = cx - w / 2.0;
        let r = cx + w / 2.0;
        // компактно: обложка 52, рядом название и артист, справа кнопки, снизу прогресс во всю ширину
        let pad = 14.0 * s;
        let top = 12.0 * s;
        let cov = 52.0 * s;
        self.draw_cover(rect(l + pad, top, l + pad + cov, top + cov), 10.0 * s, Self::stagger(a, 0));
        let bw = 28.0 * s;
        let step = 32.0 * s;
        let buttons_l = r - pad - 3.0 * step;
        let tx = l + pad + cov + 12.0 * s;
        let title = if m.title.is_empty() { "Ничего не играет".to_string() } else { m.title.clone() };
        self.text(&title, &self.fonts.title, rect(tx, top + 6.0 * s, buttons_l - 6.0 * s, top + 26.0 * s), color(1.0, 1.0, 1.0, Self::stagger(a, 1)), DWRITE_TEXT_ALIGNMENT_LEADING);
        self.text(&m.artist, &self.fonts.sub, rect(tx, top + 26.0 * s, buttons_l - 6.0 * s, top + 44.0 * s), color(1.0, 1.0, 1.0, 0.6 * Self::stagger(a, 2)), DWRITE_TEXT_ALIGNMENT_LEADING);
        // прогресс во всю ширину под обложкой
        let pa = Self::stagger(a, 3);
        let py = top + cov + 15.0 * s;
        let (pl, pr) = (l + pad + 38.0 * s, r - pad - 38.0 * s);
        let frac = if m.duration > 1.0 { (m.position_now() / m.duration).clamp(0.0, 1.0) as f32 } else { 0.0 };
        // длительность неизвестна (вкладка браузера без медиасессии): полосу не рисуем
        if m.duration > 1.0 { unsafe {
            self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.18 * pa));
            let track = D2D1_ROUNDED_RECT { rect: rect(pl, py - 1.5 * s, pr, py + 1.5 * s), radiusX: 1.5 * s, radiusY: 1.5 * s };
            self.g.d2d.FillRoundedRectangle(&track, &self.brush);
            if frac > 0.0 {
                self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.95 * pa));
                let fill = D2D1_ROUNDED_RECT { rect: rect(pl, py - 1.5 * s, pl + (pr - pl) * frac, py + 1.5 * s), radiusX: 1.5 * s, radiusY: 1.5 * s };
                self.g.d2d.FillRoundedRectangle(&fill, &self.brush);
            }
        } }
        let fmt = |x: f64| format!("{}:{:02}", (x.max(0.0) as i64) / 60, (x.max(0.0) as i64) % 60);
        if m.duration > 1.0 {
            self.text(&fmt(m.position_now()), &self.fonts.small, rect(l + pad, py - 8.0 * s, pl - 6.0 * s, py + 8.0 * s), color(1.0, 1.0, 1.0, 0.5 * pa), DWRITE_TEXT_ALIGNMENT_LEADING);
            self.text(&format!("-{}", fmt(m.duration - m.position_now())), &self.fonts.small, rect(pr + 6.0 * s, py - 8.0 * s, r - pad, py + 8.0 * s), color(1.0, 1.0, 1.0, 0.5 * pa), DWRITE_TEXT_ALIGNMENT_TRAILING);
        }
        // три кнопки справа на уровне обложки
        let ba = Self::stagger(a, 4);
        let by = top + cov / 2.0;
        let _ = h;
        let items: [(&str, u8); 3] = [("\u{E892}", 1), (if m.playing { "\u{E769}" } else { "\u{E768}" }, 2), ("\u{E893}", 3)];
        for (i, (glyph, cmd)) in items.iter().enumerate() {
            let bx = buttons_l + step * (i as f32 + 0.5);
            let k = self.press[i].value;
            let half = bw / 2.0 * k;
            let rc = rect(bx - step / 2.0, by - bw / 2.0, bx + step / 2.0, by + bw / 2.0);
            let hot = self.btn_hot[i].value;
            if hot > 0.01 {
                unsafe {
                    self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.08 * hot * ba));
                    let e = D2D1_ELLIPSE { point: windows_numerics::Vector2 { x: bx, y: by }, radiusX: half, radiusY: half };
                    self.g.d2d.FillEllipse(&e, &self.brush);
                }
            }
            let f = if *cmd == 2 { &self.fonts.icon_big } else { &self.fonts.icon_mid };
            let src = rect(bx - half, by - half, bx + half, by + half);
            self.text(glyph, f, src, color(1.0, 1.0, 1.0, (0.85 + 0.15 * hot) * ba), DWRITE_TEXT_ALIGNMENT_CENTER);
            self.buttons.push(Btn { rc, cmd: *cmd });
        }
    }

    fn draw_volume(&mut self, cx: f32, w: f32, h: f32, a: f32) {
        let s = self.s;
        let (v, muted) = self.audio.borrow().volume();
        self.vol_shown = lerp(self.vol_shown, v, 0.35);
        let l = cx - w / 2.0;
        let r = cx + w / 2.0;
        let glyph = if muted || v < 0.005 {
            "\u{E74F}"
        } else if v < 0.34 {
            "\u{E993}"
        } else if v < 0.67 {
            "\u{E994}"
        } else {
            "\u{E995}"
        };
        let cy = h / 2.0 + 1.0 * s;
        self.text(glyph, &self.fonts.icon_mid, rect(l + 10.0 * s, cy - 14.0 * s, l + 38.0 * s, cy + 14.0 * s), color(1.0, 1.0, 1.0, 0.95 * Self::stagger(a, 0)), DWRITE_TEXT_ALIGNMENT_CENTER);
        let (bl, br) = (l + 44.0 * s, r - 46.0 * s);
        let ba = Self::stagger(a, 1);
        unsafe {
            self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.18 * ba));
            let track = D2D1_ROUNDED_RECT { rect: rect(bl, cy - 3.0 * s, br, cy + 3.0 * s), radiusX: 3.0 * s, radiusY: 3.0 * s };
            self.g.d2d.FillRoundedRectangle(&track, &self.brush);
            let f = if muted { 0.0 } else { self.vol_shown.clamp(0.0, 1.0) };
            if f > 0.0 {
                self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.96 * ba));
                let fill = D2D1_ROUNDED_RECT { rect: rect(bl, cy - 3.0 * s, bl + (br - bl) * f, cy + 3.0 * s), radiusX: 3.0 * s, radiusY: 3.0 * s };
                self.g.d2d.FillRoundedRectangle(&fill, &self.brush);
            }
        }
        let pct = if muted { "выкл".to_string() } else { format!("{}", (v * 100.0).round() as i32) };
        self.text(&pct, &self.fonts.small, rect(br + 4.0 * s, cy - 10.0 * s, r - 8.0 * s, cy + 10.0 * s), color(1.0, 1.0, 1.0, 0.8 * ba), DWRITE_TEXT_ALIGNMENT_CENTER);
        if (self.vol_shown - v).abs() > 0.002 {
            self.need_frame = true;
        }
    }


    // ---------------- ввод и события ----------------

    fn point_in_shape(&self, x: f32, y: f32) -> bool {
        let (cx, w, h, _, ss) = self.shape();
        let m = 6.0 * self.s;
        x >= cx - w / 2.0 - ss - m && x <= cx + w / 2.0 + ss + m && y <= h + m
    }

    fn button_at(&self, x: f32, y: f32) -> Option<usize> {
        self.buttons.iter().position(|b| x >= b.rc.left && x <= b.rc.right && y >= b.rc.top && y <= b.rc.bottom)
    }

    fn on_message(&mut self, msg: u32, wp: WPARAM, lp: LPARAM, ev: &mut Vec<Ev>) -> Option<LRESULT> {
        match msg {
            WM_MOUSEACTIVATE => Some(LRESULT(MA_NOACTIVATE as isize)),
            WM_MOUSEMOVE => {
                let x = (lp.0 & 0xffff) as i16 as f32;
                let y = ((lp.0 >> 16) & 0xffff) as i16 as f32;
                self.mouse = (x, y);
                if self.intro_step > 0 || self.exiting > 0 || self.ghost {
                    return Some(LRESULT(0));
                }
                if !self.hover {
                    // курсор вошёл: свежая проверка, не лежит ли под закрытой чёлкой чужое окно
                    // (события окон ловят не всё, например развёртывание уже активного окна)
                    if self.cfg.clickthrough && !self.expanded {
                        self.cover = covered(&[(self.closed_screen_rect(), self.mon_rect())])[0];
                        self.sync_ghost();
                        if self.ghost {
                            self.in_band = true;
                            self.fade.set(GHOST_ALPHA);
                            return Some(LRESULT(0));
                        }
                    }
                    self.hover = true;
                    self.leave_armed = false;
                    let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: self.hwnd, dwHoverTime: 0 };
                    unsafe {
                        let _ = TrackMouseEvent(&mut tme);
                        let _ = KillTimer(Some(self.hwnd), T_LEAVE);
                    }
                }
                let inside = self.point_in_shape(x, y);
                if inside && !self.peek && !self.expanded {
                    // сразу лёгкое «подглядывание», раскрытие через 0.25 с непрерывного наведения
                    self.peek = true;
                    unsafe {
                        SetTimer(Some(self.hwnd), T_OPEN, self.cfg.hover_ms.max(1), None);
                    }
                    self.retarget();
                }
                let hot = self.button_at(x, y);
                for i in 0..3 {
                    self.btn_hot[i].set(if hot == Some(i) { 1.0 } else { 0.0 });
                }
                self.need_frame = true;
                Some(LRESULT(0))
            }
            WM_MOUSELEAVE_ => {
                self.hover = false;
                self.mouse = (-1.0, -1.0);
                for b in self.btn_hot.iter_mut() {
                    b.set(0.0);
                }
                self.hover_k.set(0.0);
                self.need_frame = true;
                if self.ghost {
                    // окно стало прозрачным для мыши: наведением занимается таймер
                    return Some(LRESULT(0));
                }
                self.leave_armed = true;
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), T_OPEN);
                    SetTimer(Some(self.hwnd), T_LEAVE, 150, None);
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN => {
                let x = (lp.0 & 0xffff) as i16 as f32;
                let y = ((lp.0 >> 16) & 0xffff) as i16 as f32;
                if let Some(i) = self.button_at(x, y) {
                    self.pressed = Some(i);
                    tune(&mut self.press[i], 0.88, 0.18, 1.0);
                    self.need_frame = true;
                } else if !self.expanded && self.intro_step == 0 && self.exiting == 0 {
                    // клик по свёрнутой чёлке: раскрыть сразу
                    self.expanded = true;
                    self.peek = true;
                    self.retarget();
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                let x = (lp.0 & 0xffff) as i16 as f32;
                let y = ((lp.0 >> 16) & 0xffff) as i16 as f32;
                if let Some(i) = self.pressed.take() {
                    tune(&mut self.press[i], 1.0, 0.30, 0.55); // отпускание с отскоком
                    if self.button_at(x, y) == Some(i) {
                        let cmd = self.buttons[i].cmd;
                        self.media.send(match cmd {
                            1 => Cmd::Prev,
                            3 => Cmd::Next,
                            _ => Cmd::Toggle,
                        });
                    }
                    self.need_frame = true;
                }
                Some(LRESULT(0))
            }
            WM_RBUTTONUP => {
                if self.exiting == 0 {
                    self.show_menu();
                }
                Some(LRESULT(0))
            }
            WM_TIMER => {
                match wp.0 {
                    T_OPEN => unsafe {
                        let _ = KillTimer(Some(self.hwnd), T_OPEN);
                        if self.hover && self.peek {
                            self.expanded = true;
                            self.retarget();
                        }
                    },
                    T_LEAVE => unsafe {
                        let _ = KillTimer(Some(self.hwnd), T_LEAVE);
                        self.leave_armed = false;
                        if menu::is_open() {
                            // пока открыто наше меню, чёлка не закрывается
                            self.leave_armed = true;
                            SetTimer(Some(self.hwnd), T_LEAVE, 300, None);
                        } else if !self.hover && !self.ghost {
                            self.expanded = false;
                            self.peek = false;
                            self.ghost_opened = false;
                            self.retarget();
                        }
                    },
                    T_TRANSIENT => unsafe {
                        let _ = KillTimer(Some(self.hwnd), T_TRANSIENT);
                        self.transient_until = None;
                        self.retarget();
                    },
                    T_PROGRESS => self.need_frame = true,
                    T_BARS => {
                        if !self.hidden_fullscreen {
                            self.need_frame = true;
                        }
                    }
                    T_INTRO => self.intro_next(),
                    T_EXIT => self.exit_next(),
                    _ => {}
                }
                Some(LRESULT(0))
            }
            WM_APP_MENU => {
                ev.push(Ev::Menu(wp.0 as u32));
                Some(LRESULT(0))
            }
            WM_DISPLAYCHANGE => {
                ev.push(Ev::Display);
                Some(LRESULT(0))
            }
            WM_DPICHANGED => {
                // своё окно сами не двигаем и не растягиваем: при новом dpi пересоздаём чёлки
                if (wp.0 & 0xffff) as u32 != self.dpi {
                    ev.push(Ev::Display);
                }
                Some(LRESULT(0))
            }
            WM_CLOSE => {
                ev.push(Ev::Exit);
                Some(LRESULT(0))
            }
            WM_DESTROY => Some(LRESULT(0)),
            _ => None,
        }
    }

    fn show_menu(&mut self) {
        let playing = self.music_playing();
        let has_media = self.music_active();
        let item = |id: u32, text: &str, glyph: char| MenuItem { id, text: text.into(), glyph: Some(glyph), checked: false, danger: false, separator: false };
        let sep = || MenuItem { id: 0, text: String::new(), glyph: None, checked: false, danger: false, separator: true };
        let mut items = Vec::new();
        if has_media {
            items.push(if playing { item(MI_TOGGLE, "Пауза", '\u{E769}') } else { item(MI_TOGGLE, "Играть", '\u{E768}') });
            items.push(item(MI_NEXT, "Следующий трек", '\u{E893}'));
            items.push(sep());
        }
        let mut auto = item(MI_AUTOSTART, "Запускать вместе с Windows", '\u{E7E8}');
        auto.checked = autostart_enabled();
        items.push(auto);
        items.push(sep());
        let cur = self.cfg.size;
        for (i, (v, name)) in SIZES.iter().enumerate() {
            let mut it = item(MI_SIZE + i as u32, name, '\u{E740}');
            it.glyph = if i == 0 { Some('\u{E73F}') } else if i == 2 { Some('\u{E740}') } else { Some('\u{E9A6}') };
            it.checked = (cur - v).abs() < 0.01;
            items.push(it);
        }
        items.push(sep());
        items.push(item(MI_SETTINGS, "Настройки…", '\u{E713}'));
        items.push(item(MI_RESTART, "Перезапустить", '\u{E72C}'));
        let mut exit = item(MI_EXIT, "Выход", '\u{E711}');
        exit.danger = true;
        items.push(exit);
        let mut wr = RECT::default();
        unsafe {
            let _ = GetWindowRect(self.hwnd, &mut wr);
        }
        let (_, _, h, _, _) = self.shape();
        let x = wr.left + (self.g.w as i32) / 2;
        let y = wr.top + h.round() as i32 + (8.0 * self.s) as i32;
        // меню в обычном размере экрана, независимо от размера чёлки
        menu::show(self.hwnd, x, y, items, self.s / self.cfg.size);
    }
}

// ---------------- все чёлки вместе ----------------

struct Island {
    hinst: HINSTANCE,
    hub: HWND,
    media: Rc<Media>,
    audio: Rc<RefCell<Audio>>,
    cfg: Cfg,
    notches: Vec<Notch>,
    /// где стоят чёлки: пересоздаём, только если это поменялось (или принудительно)
    sig: Vec<Place>,
    last_vol: Option<(f32, bool)>,
    hooks: Vec<HWINEVENTHOOK>,
    slow_on: bool,
    fast_on: bool,
    cover_armed: bool,
    quitting: bool,
    quit_posted: bool,
}

impl Island {
    fn on_message(&mut self, hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        let r = if hwnd == self.hub {
            self.on_hub(msg, wp, lp)
        } else if let Some(i) = self.notches.iter().position(|n| n.hwnd == hwnd) {
            let mut ev = Vec::new();
            let r = self.notches[i].on_message(msg, wp, lp, &mut ev);
            for e in ev {
                match e {
                    Ev::Menu(id) => self.menu_cmd(id),
                    Ev::Exit => self.begin_exit_all(),
                    Ev::Display => self.schedule_rebuild(),
                }
            }
            r
        } else {
            None
        };
        self.update_timers();
        self.check_quit();
        r
    }

    fn on_hub(&mut self, msg: u32, wp: WPARAM, _lp: LPARAM) -> Option<LRESULT> {
        match msg {
            WM_APP_MEDIA => {
                for n in self.notches.iter_mut() {
                    n.retarget();
                }
                Some(LRESULT(0))
            }
            WM_APP_VOLUME => {
                self.on_volume();
                Some(LRESULT(0))
            }
            WM_APP_WINEV => {
                EV_PENDING.store(false, Ordering::Release);
                // пачку событий (смена окна, показ, скрытие) проверяем одним разом
                if !self.cover_armed {
                    self.cover_armed = true;
                    unsafe {
                        SetTimer(Some(self.hub), T_COVER, 120, None);
                    }
                }
                Some(LRESULT(0))
            }
            WM_APP_RELOAD => {
                self.reload();
                Some(LRESULT(0))
            }
            WM_DISPLAYCHANGE => {
                self.schedule_rebuild();
                Some(LRESULT(0))
            }
            WM_CLOSE => {
                // служебное окно не закрываем (DefWindowProc уничтожил бы его молча): уходим как по «Выход»
                self.begin_exit_all();
                Some(LRESULT(0))
            }
            WM_TIMER => {
                match wp.0 {
                    T_HOUSE => self.housekeeping(),
                    T_SLOW | T_FAST => self.track(),
                    T_REBUILD => unsafe {
                        let _ = KillTimer(Some(self.hub), T_REBUILD);
                        defer(Act::Rebuild(false));
                    },
                    T_COVER => unsafe {
                        let _ = KillTimer(Some(self.hub), T_COVER);
                        self.cover_armed = false;
                        self.update_cover();
                    },
                    _ => {}
                }
                Some(LRESULT(0))
            }
            _ => None,
        }
    }

    fn schedule_rebuild(&mut self) {
        if self.quitting {
            return;
        }
        // мониторы присылают пачку сообщений: пересоздаём один раз, когда всё утихнет
        unsafe {
            SetTimer(Some(self.hub), T_REBUILD, 500, None);
        }
    }

    fn on_volume(&mut self) {
        let v = self.audio.borrow().volume();
        let changed = self.last_vol.map(|(a, m)| (a - v.0).abs() > 0.001 || m != v.1).unwrap_or(true);
        self.last_vol = Some(v);
        if changed && !self.quitting && self.cfg.show_volume {
            if let Some(i) = self.notch_for_cursor() {
                let ms = self.cfg.volume_ms;
                self.notches[i].show_volume_hud(ms);
            }
        }
    }

    /// Чёлка на мониторе, где курсор (или основная).
    fn notch_for_cursor(&self) -> Option<usize> {
        if self.notches.is_empty() {
            return None;
        }
        let mut p = POINT::default();
        if unsafe { GetCursorPos(&mut p) }.is_ok() {
            let hm = unsafe { MonitorFromPoint(p, MONITOR_DEFAULTTONEAREST) }.0 as isize;
            if let Some(i) = self.notches.iter().position(|n| n.hmon == hm) {
                return Some(i);
            }
        }
        Some(0)
    }

    fn housekeeping(&mut self) {
        // полноэкранная игра или видео: прячем чёлку на том мониторе, где оно идёт
        let busy = unsafe { matches!(SHQueryUserNotificationState(), Ok(QUNS_BUSY) | Ok(QUNS_RUNNING_D3D_FULL_SCREEN) | Ok(QUNS_PRESENTATION_MODE)) };
        let fg_mon = if busy { unsafe { MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTOPRIMARY) }.0 as isize } else { 0 };
        for n in self.notches.iter_mut() {
            let hide = busy && n.hmon == fg_mon;
            if hide != n.hidden_fullscreen {
                n.hidden_fullscreen = hide;
                defer(Act::Show(n.hwnd, !hide));
                n.retarget();
            }
            if !hide {
                // поверх остальных (MyDockFinder тоже «поверх всех»)
                defer(Act::Topmost(n.hwnd));
            }
            // раскрытая чёлка с часами: обновить минуты
            if n.face.open && n.view == View::Idle {
                n.need_frame = true;
            }
        }
        // устройство вывода могли сменить (наушники): переподключиться
        let playing = {
            let m = self.media.state.lock().unwrap();
            m.has_session && m.playing
        };
        if playing && self.audio.borrow().peak() == 0.0 {
            self.audio.borrow_mut().reconnect();
        }
    }

    /// Свежая проверка: что лежит под каждой закрытой чёлкой.
    fn update_cover(&mut self) {
        if !self.cfg.clickthrough {
            for n in self.notches.iter_mut() {
                n.set_cover(false);
            }
            return;
        }
        let rects: Vec<(RECT, RECT)> = self.notches.iter().map(|n| (n.closed_screen_rect(), n.mon_rect())).collect();
        let c = covered(&rects);
        for (n, c) in self.notches.iter_mut().zip(c) {
            n.set_cover(c);
        }
    }

    /// Тик слежения за курсором (только пока есть призрачные чёлки).
    fn track(&mut self) {
        let mut p = POINT::default();
        if unsafe { GetCursorPos(&mut p) }.is_err() {
            return;
        }
        // курсор только что зашёл в полосу у призрачной чёлки: проверим, лежит ли под ней ещё окно
        let entered = self.notches.iter().any(|n| n.ghost && !n.in_band && !n.hidden_fullscreen && rc_contains(&n.band_rect(), p));
        if entered {
            self.update_cover();
        }
        for n in self.notches.iter_mut() {
            n.track_tick(p);
        }
    }

    /// Таймеры слежения: 50 мс, пока курсор у призрачной чёлки; 250 мс, пока есть призрачные; иначе ничего.
    fn update_timers(&mut self) {
        let live = |n: &Notch| !n.hidden_fullscreen && n.exiting == 0;
        let need_fast = self
            .notches
            .iter()
            .any(|n| live(n) && ((n.ghost && (n.in_band || n.over_since.is_some())) || (n.ghost_opened && n.expanded && !n.hover && !n.leave_armed)));
        let need_slow = !need_fast && self.notches.iter().any(|n| live(n) && n.ghost);
        unsafe {
            if need_fast != self.fast_on {
                self.fast_on = need_fast;
                if need_fast {
                    SetTimer(Some(self.hub), T_FAST, FAST_MS, None);
                } else {
                    let _ = KillTimer(Some(self.hub), T_FAST);
                }
            }
            if need_slow != self.slow_on {
                self.slow_on = need_slow;
                if need_slow {
                    SetTimer(Some(self.hub), T_SLOW, SLOW_MS, None);
                } else {
                    let _ = KillTimer(Some(self.hub), T_SLOW);
                }
            }
        }
    }

    fn set_hooks(&mut self, on: bool) {
        if on && self.hooks.is_empty() {
            self.hooks = install_hooks();
        } else if !on {
            for h in self.hooks.drain(..) {
                unsafe {
                    let _ = UnhookWinEvent(h);
                }
            }
        }
    }

    fn reload(&mut self) {
        let new = Cfg::load();
        let old = self.cfg;
        if new == old {
            return;
        }
        self.cfg = new;
        crate::log(&format!("чёлка: настройки {new:?}"));
        if (new.size - old.size).abs() > 0.001 || new.all_screens != old.all_screens || new.clickthrough != old.clickthrough {
            // размер, число чёлок и стиль окна (WS_EX_LAYERED) меняются пересозданием окон
            defer(Act::Rebuild(true));
        }
        self.set_hooks(new.clickthrough);
        for n in self.notches.iter_mut() {
            n.cfg = new;
            if !new.show_volume && n.transient_until.is_some() {
                n.transient_until = None;
            }
            n.retarget();
        }
        self.update_cover();
    }

    fn menu_cmd(&mut self, id: u32) {
        match id {
            MI_TOGGLE => self.media.send(Cmd::Toggle),
            MI_NEXT => self.media.send(Cmd::Next),
            MI_AUTOSTART => set_autostart(!autostart_enabled()),
            MI_RESTART => restart_self(),
            MI_EXIT => self.begin_exit_all(),
            MI_SETTINGS => crate::settings::open(self.hinst, 0),
            id if (MI_SIZE..MI_SIZE + SIZES.len() as u32).contains(&id) => {
                let v = SIZES[(id - MI_SIZE) as usize].0;
                if (self.cfg.size - v).abs() > 0.01 {
                    // новый размер без перезапуска: окна чёлок пересоздаются
                    crate::set_ui_size(v);
                    self.cfg.size = crate::ui_size();
                    for n in self.notches.iter_mut() {
                        n.cfg.size = self.cfg.size;
                    }
                    defer(Act::Rebuild(true));
                }
            }
            _ => {}
        }
    }

    fn begin_exit_all(&mut self) {
        self.quitting = true;
        for n in self.notches.iter_mut() {
            n.begin_exit();
        }
    }

    fn check_quit(&mut self) {
        if self.quitting && !self.quit_posted && self.notches.iter().all(|n| n.exiting >= 4) {
            self.quit_posted = true;
            unsafe { PostQuitMessage(0) };
        }
    }
}

// ---------------- мониторы и окна ----------------

unsafe extern "system" fn enum_mon(h: HMONITOR, _: HDC, _: *mut RECT, l: LPARAM) -> BOOL {
    let v = &mut *(l.0 as *mut Vec<(isize, RECT, bool)>);
    let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    if GetMonitorInfoW(h, &mut mi).as_bool() {
        v.push((h.0 as isize, mi.rcMonitor, mi.dwFlags & MONITORINFOF_PRIMARY != 0));
    }
    BOOL(1)
}

/// Мониторы: основной первый, остальные слева направо.
fn monitors() -> Vec<(isize, RECT, bool)> {
    let mut v: Vec<(isize, RECT, bool)> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(enum_mon), LPARAM(&mut v as *mut _ as isize));
    }
    v.sort_by_key(|m| (!m.2, m.1.left, m.1.top));
    v
}

/// Где ставить чёлки: верх по центру каждого монитора (или только основного), с dpi каждого монитора.
fn places(cfg: &Cfg) -> Vec<Place> {
    let mons = monitors();
    let mut out = Vec::new();
    for (i, (h, mon, primary)) in mons.iter().enumerate() {
        if !cfg.all_screens && !*primary && !(i == 0 && !mons.iter().any(|m| m.2)) {
            continue;
        }
        let (mut dx, mut dy) = (96u32, 96u32);
        unsafe {
            let _ = GetDpiForMonitor(HMONITOR(*h as *mut _), MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        }
        let s = dx as f32 / 96.0 * cfg.size;
        let w = (WIN_W * s).round() as i32;
        let hh = (WIN_H * s).round() as i32;
        out.push(Place { hmon: *h, mon: *mon, dpi: dx, x: mon.left + ((mon.right - mon.left) - w) / 2, y: mon.top, w, h: hh, s });
    }
    out
}

fn register_classes(hinst: HINSTANCE) {
    unsafe {
        for class in [CLASS, HUB_CLASS] {
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_DBLCLKS,
                lpfnWndProc: Some(wndproc),
                hInstance: hinst,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: class,
                ..Default::default()
            };
            RegisterClassExW(&wc);
        }
    }
}

fn create_notch(hinst: HINSTANCE, p: Place, cfg: Cfg, media: Rc<Media>, audio: Rc<RefCell<Audio>>, intro: bool) -> Result<Notch> {
    unsafe {
        let mut ex = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP;
        if cfg.clickthrough {
            // WS_EX_TRANSPARENT пропускает клики только у слоистого окна
            ex |= WS_EX_LAYERED;
        }
        let hwnd = CreateWindowExW(ex, CLASS, w!("AquaShell Island"), WS_POPUP, p.x, p.y, p.w, p.h, None, None, Some(hinst), None)?;
        if cfg.clickthrough {
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
        }
        match Notch::new(hwnd, p, cfg, media, audio, intro) {
            Ok(n) => Ok(n),
            Err(e) => {
                let _ = DestroyWindow(hwnd);
                Err(e)
            }
        }
    }
}

struct CoverScan<'a> {
    /// (прямоугольник чёлки, монитор)
    rects: &'a [(RECT, RECT)],
    out: Vec<bool>,
    pid: u32,
}

/// Прямоугольник чужого окна, которое может принять клик, и панель ли это задач (или None).
unsafe fn foreign_rect(h: HWND, pid: u32) -> Option<(RECT, bool)> {
    if !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() {
        return None;
    }
    let mut p = 0u32;
    GetWindowThreadProcessId(h, Some(&mut p));
    if p == pid {
        // наши окна: строка меню, док, меню, настройки
        return None;
    }
    let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
    if ex & WS_EX_TRANSPARENT.0 != 0 {
        return None; // сквозное окно-оверлей
    }
    if ex & WS_EX_LAYERED.0 != 0 {
        let mut a = 255u8;
        let mut f = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
        if GetLayeredWindowAttributes(h, None, Some(&mut a), Some(&mut f)).is_ok() && f.0 & LWA_ALPHA.0 != 0 && a == 0 {
            return None; // полностью прозрачное
        }
    }
    let mut cloaked = 0u32;
    if DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut c_void, 4).is_ok() && cloaked != 0 {
        return None; // другой рабочий стол, спящее UWP-окно
    }
    let mut cls = [0u16; 32];
    let n = GetClassNameW(h, &mut cls);
    let c = String::from_utf16_lossy(&cls[..n.max(0) as usize]);
    if c == "Progman" || c == "WorkerW" {
        return None; // рабочий стол
    }
    let mut r = RECT::default();
    if DwmGetWindowAttribute(h, DWMWA_EXTENDED_FRAME_BOUNDS, &mut r as *mut RECT as *mut c_void, std::mem::size_of::<RECT>() as u32).is_err() {
        GetWindowRect(h, &mut r).ok()?;
    }
    if r.right - r.left < 2 || r.bottom - r.top < 2 {
        return None;
    }
    Some((r, c == "Shell_TrayWnd" || c == "Shell_SecondaryTrayWnd"))
}

/// Чужая строка меню (например MyDockFinder): тонкая полоса во всю ширину у верхнего края монитора.
/// В её середине кнопок нет, поэтому чёлка над ней остаётся обычной. Панель задач сверху не пропускаем.
fn is_top_bar(r: &RECT, notch: &RECT, mon: &RECT, tray: bool) -> bool {
    let bar_h = (notch.bottom - notch.top + 6) * 2;
    !tray && r.top <= mon.top + 1 && r.bottom - r.top <= bar_h && (r.right - r.left) * 10 >= (mon.right - mon.left) * 6
}

unsafe extern "system" fn enum_cover(h: HWND, l: LPARAM) -> BOOL {
    let st = &mut *(l.0 as *mut CoverScan);
    if let Some((r, tray)) = foreign_rect(h, st.pid) {
        for (i, (nr, mon)) in st.rects.iter().enumerate() {
            if !st.out[i] && rc_intersects(&r, nr) && !is_top_bar(&r, nr, mon, tray) {
                st.out[i] = true;
            }
        }
        if st.out.iter().all(|b| *b) {
            return BOOL(0);
        }
    }
    BOOL(1)
}

/// Для каждой чёлки (прямоугольник, монитор): лежит ли под ней видимое чужое окно
/// (не рабочий стол, не наше, не чужая строка меню). Один проход EnumWindows, без сообщений окнам:
/// можно звать изнутри обработчика.
fn covered(rects: &[(RECT, RECT)]) -> Vec<bool> {
    let mut st = CoverScan { rects, out: vec![false; rects.len()], pid: unsafe { GetCurrentProcessId() } };
    if !rects.is_empty() {
        unsafe {
            let _ = EnumWindows(Some(enum_cover), LPARAM(&mut st as *mut CoverScan as isize));
        }
    }
    st.out
}

unsafe extern "system" fn on_winevent(_hook: HWINEVENTHOOK, _event: u32, h: HWND, id_object: i32, id_child: i32, _thread: u32, _time: u32) {
    if id_object != OBJID_WINDOW.0 || id_child != CHILDID_SELF as i32 || h.0.is_null() {
        return;
    }
    if GetAncestor(h, GA_ROOT) != h {
        return;
    }
    let hub = HUB.load(Ordering::Acquire);
    if hub != 0 && !EV_PENDING.swap(true, Ordering::AcqRel) {
        let _ = PostMessageW(Some(HWND(hub as *mut c_void)), WM_APP_WINEV, WPARAM(0), LPARAM(0));
    }
}

/// События окон, после которых может поменяться, что лежит под чёлкой. Без EVENT_OBJECT_LOCATIONCHANGE:
/// оно приходит на каждое движение мыши и каретки; развёртывание активного окна ловим при входе курсора.
fn install_hooks() -> Vec<HWINEVENTHOOK> {
    let ranges = [
        (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
        (EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZEEND),
        (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
        (EVENT_OBJECT_SHOW, EVENT_OBJECT_HIDE),
        (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
    ];
    let mut hooks = Vec::new();
    for (a, b) in ranges {
        let h = unsafe { SetWinEventHook(a, b, None, Some(on_winevent), 0, 0, WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS) };
        if h.0.is_null() {
            crate::log(&format!("чёлка: хук событий {a:#x} не поставился"));
        } else {
            hooks.push(h);
        }
    }
    hooks
}

// ---------------- окно, отложенные действия, пересоздание ----------------

fn with_isl<R>(f: impl FnOnce(&mut Island) -> R) -> Option<R> {
    ISL.with(|s| s.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

thread_local! {
    static REBUILDING: Cell<bool> = const { Cell::new(false) };
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // состояние занято (повторный вход): важные уведомления не теряем, а доделываем в кадре
    let busy = ISL.with(|s| s.try_borrow_mut().is_err());
    if busy {
        let bit = match msg {
            WM_APP_MEDIA => LOST_MEDIA,
            WM_APP_VOLUME => LOST_VOLUME,
            WM_APP_WINEV => LOST_WINEV,
            WM_APP_RELOAD => LOST_RELOAD,
            _ => 0,
        };
        if bit != 0 {
            LOST.with(|l| l.set(l.get() | bit));
            return LRESULT(0);
        }
    }
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| with_isl(|i| i.on_message(hwnd, msg, wp, lp)).flatten()));
    if !busy {
        run_deferred();
    }
    match r {
        Ok(Some(res)) => res,
        Ok(None) => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
        Err(_) => {
            crate::log("чёлка: паника в обработчике окна");
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
    }
}

fn run_deferred() {
    if REBUILDING.with(|r| r.get()) || ISL.with(|s| s.try_borrow_mut().is_err()) {
        return;
    }
    loop {
        let acts: Vec<Act> = DEFER.with(|d| std::mem::take(&mut *d.borrow_mut()));
        if acts.is_empty() {
            break;
        }
        for a in acts {
            unsafe {
                match a {
                    Act::ExStyle(h, on) => {
                        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE);
                        let t = WS_EX_TRANSPARENT.0 as isize;
                        let nex = if on { ex | t } else { ex & !t };
                        if nex != ex {
                            SetWindowLongPtrW(h, GWL_EXSTYLE, nex);
                        }
                    }
                    Act::Show(h, on) => {
                        let _ = ShowWindow(h, if on { SW_SHOWNOACTIVATE } else { SW_HIDE });
                    }
                    Act::Topmost(h) => {
                        let _ = SetWindowPos(h, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER);
                    }
                    Act::Rebuild(force) => rebuild(force),
                }
            }
        }
    }
}

/// Пересоздать чёлки (смена мониторов, dpi, размера, числа чёлок). Вне заимствования состояния.
fn rebuild(force: bool) {
    let taken = with_isl(|isl| {
        if isl.quitting {
            return None;
        }
        let places = places(&isl.cfg);
        if !force && places == isl.sig {
            return None;
        }
        isl.sig = places.clone();
        Some((std::mem::take(&mut isl.notches), places, isl.cfg, isl.hinst, isl.media.clone(), isl.audio.clone()))
    })
    .flatten();
    let Some((old, places, cfg, hinst, media, audio)) = taken else { return };
    REBUILDING.with(|r| r.set(true));
    for n in old {
        let h = n.hwnd;
        drop(n);
        unsafe {
            let _ = DestroyWindow(h);
        }
    }
    let mut fresh = Vec::new();
    for p in places {
        match create_notch(hinst, p, cfg, media.clone(), audio.clone(), false) {
            Ok(n) => fresh.push(n),
            Err(e) => crate::log(&format!("чёлка на мониторе {:?}: {e}", p.mon)),
        }
    }
    let hw: Vec<HWND> = fresh.iter().map(|n| n.hwnd).collect();
    let count = fresh.len();
    with_isl(|isl| {
        isl.notches = fresh;
        isl.update_cover();
        isl.update_timers();
    });
    REBUILDING.with(|r| r.set(false));
    for h in hw {
        unsafe {
            let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
        }
    }
    crate::log(&format!("чёлка: пересоздана, {count} шт."));
}

// ---------------- публичный интерфейс ----------------

/// Создать чёлки (на всех мониторах или только на основном) и служебное окно. Вызывать на UI-потоке.
pub fn start(hinst: HINSTANCE) -> Result<()> {
    register_classes(hinst);
    let hub = unsafe { CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, HUB_CLASS, w!("AquaShell Island Hub"), WS_POPUP, 0, 0, 0, 0, None, None, Some(hinst), None)? };
    HUB.store(hub.0 as isize, Ordering::Release);
    let media = Rc::new(Media::start(hub));
    let audio = Rc::new(RefCell::new(Audio::new(hub)));
    let cfg = Cfg::load();
    let places = places(&cfg);
    let mut notches = Vec::new();
    for p in &places {
        match create_notch(hinst, *p, cfg, media.clone(), audio.clone(), true) {
            Ok(n) => notches.push(n),
            Err(e) => crate::log(&format!("чёлка на мониторе {:?}: {e}", p.mon)),
        }
    }
    if notches.is_empty() {
        return Err(windows::core::Error::from_hresult(E_FAIL));
    }
    let hw: Vec<HWND> = notches.iter().map(|n| n.hwnd).collect();
    let last_vol = Some(audio.borrow().volume());
    let mut isl = Island {
        hinst,
        hub,
        media,
        audio,
        cfg,
        notches,
        sig: places,
        last_vol,
        hooks: Vec::new(),
        slow_on: false,
        fast_on: false,
        cover_armed: false,
        quitting: false,
        quit_posted: false,
    };
    isl.set_hooks(cfg.clickthrough);
    isl.update_cover();
    unsafe {
        SetTimer(Some(hub), T_HOUSE, 1000, None);
    }
    crate::log(&format!("чёлка: {} шт., {cfg:?}", hw.len()));
    ISL.with(|s| *s.borrow_mut() = Some(isl));
    for h in hw {
        unsafe {
            let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
        }
    }
    run_deferred();
    Ok(())
}

pub fn wants_frames() -> bool {
    if LOST.with(|l| l.get()) != 0 || DEFER.with(|d| !d.borrow().is_empty()) {
        return true;
    }
    with_isl(|i| i.notches.iter().any(|n| n.wants_frames())).unwrap_or(false)
}

pub fn frame() {
    run_deferred();
    let lost = LOST.with(|l| l.replace(0));
    with_isl(|i| {
        for (bit, msg) in [(LOST_MEDIA, WM_APP_MEDIA), (LOST_VOLUME, WM_APP_VOLUME), (LOST_WINEV, WM_APP_WINEV), (LOST_RELOAD, WM_APP_RELOAD)] {
            if lost & bit != 0 {
                i.on_hub(msg, WPARAM(0), LPARAM(0));
            }
        }
        for n in i.notches.iter_mut() {
            if n.wants_frames() {
                n.frame();
            }
        }
        i.update_timers();
        i.check_quit();
    });
    run_deferred();
}

/// Перечитать ключи чёлки (notch_*, size) и применить на лету. Можно звать откуда угодно на UI-потоке:
/// сама работа идёт через сообщение служебному окну.
pub fn reload_settings() {
    let hub = HUB.load(Ordering::Acquire);
    if hub != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(hub as *mut c_void)), WM_APP_RELOAD, WPARAM(0), LPARAM(0));
        }
    }
}

pub fn shutdown() {
    let taken = ISL.with(|s| s.try_borrow_mut().ok().and_then(|mut g| g.take()));
    HUB.store(0, Ordering::Release);
    if let Some(mut isl) = taken {
        isl.set_hooks(false);
        let hub = isl.hub;
        let hw: Vec<HWND> = isl.notches.iter().map(|n| n.hwnd).collect();
        drop(isl);
        unsafe {
            for h in hw {
                let _ = DestroyWindow(h);
            }
            let _ = DestroyWindow(hub);
        }
    }
    DEFER.with(|d| d.borrow_mut().clear());
}

const RUN_KEY: &str = "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run";

fn reg(args: &[&str]) -> bool {
    use std::os::windows::process::CommandExt;
    std::process::Command::new("reg")
        .args(args)
        .creation_flags(0x0800_0000) // без окна консоли
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn autostart_enabled() -> bool {
    reg(&["query", RUN_KEY, "/v", "AquaShell"])
}

fn set_autostart(on: bool) {
    let ok = if on {
        match std::env::current_exe() {
            Ok(exe) => {
                let val = format!("\"{}\"", exe.display());
                reg(&["add", RUN_KEY, "/v", "AquaShell", "/t", "REG_SZ", "/d", &val, "/f"])
            }
            Err(_) => false,
        }
    } else {
        reg(&["delete", RUN_KEY, "/v", "AquaShell", "/f"])
    };
    crate::log(&format!("автозапуск {}: {}", if on { "включить" } else { "выключить" }, if ok { "ок" } else { "ошибка" }));
}

fn restart_self() {
    crate::request_restart();
}

// ---------------- тесты ----------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use windows::core::{GUID, HSTRING};
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;

    fn cfg_of(pairs: &[(&str, &str)], size: f32) -> Cfg {
        let m: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Cfg::from_fn(|k| m.get(k).cloned(), size)
    }

    #[test]
    fn island_cfg_defaults_and_parse() {
        let c = cfg_of(&[], 1.0);
        assert_eq!(c.hover_ms, 250);
        assert_eq!(c.volume_ms, 1800);
        assert!(c.show_volume && c.wings && c.all_screens && c.clickthrough);
        let c = cfg_of(&[("notch_hover_ms", "400"), ("notch_volume_ms", "9000"), ("notch_all_screens", "0"), ("notch_clickthrough", "0"), ("notch_wings", "0")], 0.85);
        assert_eq!(c.hover_ms, 400);
        assert_eq!(c.volume_ms, 4000);
        assert!(!c.all_screens && !c.clickthrough && !c.wings && c.show_volume);
        assert_eq!(c.size, 0.85);
        let c = cfg_of(&[("notch_volume_ms", "10"), ("notch_hover_ms", "abc"), ("notch_volume", "0")], 1.0);
        assert_eq!(c.volume_ms, 1000);
        assert_eq!(c.hover_ms, 250);
        assert!(!c.show_volume);
        let c = cfg_of(&[("notch_volume_ms", "2500.0"), ("notch_hover_ms", "5000")], 1.0);
        assert_eq!(c.volume_ms, 2500);
        assert_eq!(c.hover_ms, 1000);
    }

    #[test]
    fn island_top_bar_heuristic() {
        let mon = RECT { left: 0, top: 0, right: 1360, bottom: 768 };
        let notch = RECT { left: 594, top: 0, right: 766, bottom: 22 };
        // строка меню MyDockFinder 1360x24: не мешает
        assert!(is_top_bar(&RECT { left: 0, top: 0, right: 1360, bottom: 24 }, &notch, &mon, false));
        // панель задач сверху: мешает
        assert!(!is_top_bar(&RECT { left: 0, top: 0, right: 1360, bottom: 48 }, &notch, &mon, true));
        // развёрнутое окно и узкое окно у края: мешают
        assert!(!is_top_bar(&RECT { left: 0, top: 0, right: 1360, bottom: 720 }, &notch, &mon, false));
        assert!(!is_top_bar(&RECT { left: 500, top: 0, right: 900, bottom: 30 }, &notch, &mon, false));
    }

    #[test]
    fn island_rect_helpers() {
        let a = RECT { left: 0, top: 0, right: 10, bottom: 10 };
        assert!(rc_intersects(&a, &RECT { left: 9, top: 9, right: 20, bottom: 20 }));
        assert!(!rc_intersects(&a, &RECT { left: 10, top: 0, right: 20, bottom: 10 }));
        // окно, начинающееся ровно под чёлкой, не пересекает её
        assert!(!rc_intersects(&a, &RECT { left: 0, top: 10, right: 10, bottom: 30 }));
        assert!(rc_contains(&a, POINT { x: 0, y: 0 }));
        assert!(!rc_contains(&a, POINT { x: 10, y: 5 }));
    }

    #[test]
    fn island_places_every_monitor() {
        let mons = monitors();
        let all = places(&cfg_of(&[], 1.0));
        assert_eq!(all.len(), mons.len());
        for p in &all {
            assert_eq!(p.y, p.mon.top);
            let left_gap = p.x - p.mon.left;
            let right_gap = p.mon.right - (p.x + p.w);
            assert!((left_gap - right_gap).abs() <= 1, "чёлка не по центру: {left_gap} / {right_gap}");
            assert!((p.s - p.dpi as f32 / 96.0).abs() < 1e-4);
            println!("монитор {:?} dpi {} окно {}x{} в ({}, {})", p.mon, p.dpi, p.w, p.h, p.x, p.y);
        }
        let one = places(&cfg_of(&[("notch_all_screens", "0")], 1.15));
        assert_eq!(one.len(), 1);
        assert!(mons.iter().any(|m| m.0 == one[0].hmon && m.2), "без всех экранов чёлка только на основном");
        assert!((one[0].s - one[0].dpi as f32 / 96.0 * 1.15).abs() < 1e-4);
    }

    #[test]
    fn island_cover_scan_runs() {
        // настоящий рабочий стол: что лежит под чёлкой каждого монитора сейчас (только печать)
        let all = places(&cfg_of(&[], 1.0));
        let rects: Vec<(RECT, RECT)> = all
            .iter()
            .map(|p| {
                let cx = p.x + p.w / 2;
                let half = (88.0 * p.s) as i32;
                (RECT { left: cx - half + 2, top: p.y, right: cx + half - 2, bottom: p.y + (28.0 * p.s) as i32 - 6 }, p.mon)
            })
            .collect();
        let t = Instant::now();
        let c = covered(&rects);
        println!("под чёлками: {c:?}, проверка {} мкс", t.elapsed().as_micros());
        assert_eq!(c.len(), rects.len());
        assert!(covered(&[]).is_empty());
    }

    /// Слоистое окно со стилем WS_EX_TRANSPARENT пропускает клики (проверка через WindowFromPoint
    /// на окне далеко за пределами экранов: на экране ничего не появляется). Наше же окно в covered() не считается.
    #[test]
    fn island_transparent_style_passes_clicks() {
        unsafe {
            let hinst: HINSTANCE = GetModuleHandleW(None).expect("module").into();
            register_classes(hinst);
            let (x, y) = (-30000, -30000);
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP | WS_EX_LAYERED,
                CLASS,
                w!("AquaShell Island Test"),
                WS_POPUP,
                x,
                y,
                100,
                100,
                None,
                None,
                Some(hinst),
                None,
            )
            .expect("окно");
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let pt = POINT { x: x + 50, y: y + 50 };
            let before = WindowFromPoint(pt);
            // своё окно не считается лежащим под чёлкой
            let own = covered(&[(RECT { left: x, top: y, right: x + 100, bottom: y + 100 }, RECT { left: x, top: y, right: x + 100, bottom: y + 100 })]);
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex | WS_EX_TRANSPARENT.0 as isize);
            let after = WindowFromPoint(pt);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex);
            let back = WindowFromPoint(pt);
            let _ = DestroyWindow(hwnd);
            println!("до {:?}, со стилем {:?}, после снятия {:?}, наше {:?}", before.0, after.0, back.0, hwnd.0);
            assert_eq!(own, vec![false]);
            if before != hwnd {
                println!("WindowFromPoint за пределами экранов не видит окна: проверка не показательна");
                return;
            }
            assert_ne!(after, hwnd, "WS_EX_TRANSPARENT не пропускает клики");
            assert_eq!(back, hwnd);
        }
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

    /// PNG из BGRA premultiplied (в обычную альфу).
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

    /// Все пружины сразу в цель: кадр как после окончания анимации.
    fn settle(n: &mut Notch) {
        for sp in [&mut n.sw, &mut n.sh, &mut n.sr, &mut n.ss, &mut n.glassy, &mut n.shadow, &mut n.hover_k, &mut n.fade] {
            let t = sp.target;
            sp.snap(t);
        }
        for sp in n.press.iter_mut().chain(n.btn_hot.iter_mut()) {
            let t = sp.target;
            sp.snap(t);
        }
        n.shown = n.face;
        n.content.snap(1.0);
        n.vol_shown = n.audio.borrow().volume().0;
    }

    /// Наложить кадр (premultiplied) на непрозрачный фон с дополнительной прозрачностью k.
    fn over(dst: &mut [u8], src: &[u8], k: f32) {
        for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
            let a = s[3] as f32 / 255.0 * k;
            for c in 0..3 {
                d[c] = (s[c] as f32 * k + d[c] as f32 * (1.0 - a)).round().clamp(0.0, 255.0) as u8;
            }
            d[3] = 255;
        }
    }

    /// Скрытое окно чёлки (не показывается), все виды в PNG и общий лист на фоне.
    #[test]
    fn island_preview_png() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let hinst: HINSTANCE = GetModuleHandleW(None).expect("module").into();
            register_classes(hinst);
            let cfg = cfg_of(&[], 1.0);
            let s = 1.25f32;
            let (w, h) = ((WIN_W * s).round() as i32, (WIN_H * s).round() as i32);
            let place = Place { hmon: 0, mon: RECT { left: 0, top: 0, right: 1920, bottom: 1080 }, dpi: 120, x: 0, y: 0, w, h, s };
            let hwnd = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP, CLASS, w!("AquaShell Island Preview"), WS_POPUP, 0, 0, w, h, None, None, Some(hinst), None).expect("окно");
            assert!(!IsWindowVisible(hwnd).as_bool());
            let media = Rc::new(Media::start(hwnd));
            let audio = Rc::new(RefCell::new(Audio::new(hwnd)));
            let mut n = Notch::new(hwnd, place, cfg, media, audio, false).expect("чёлка");
            let dir = env!("CARGO_MANIFEST_DIR");
            let (cw, ch) = (n.g.w, n.g.h);
            let fake_music = |n: &Notch, on: bool| {
                let mut m = n.media.state.lock().unwrap();
                m.has_session = on;
                m.playing = on;
                m.title = if on { "Тестовый трек".into() } else { String::new() };
                m.artist = if on { "Исполнитель".into() } else { String::new() };
                m.duration = if on { 214.0 } else { 0.0 };
                m.position = 71.0;
                m.updated = Some(Instant::now());
                m.cover = None;
            };
            // (имя, раскрыто, музыка, громкость, призрак)
            let shots: [(&str, bool, bool, bool, bool); 6] = [
                ("idle", false, false, false, false),
                ("idle_open", true, false, false, false),
                ("volume", false, false, true, false),
                ("music_wings", false, true, false, false),
                ("music_open", true, true, false, false),
                ("ghost", false, false, false, true),
            ];
            let mut sheet = vec![0u8; (cw * ch * shots.len() as u32 * 4) as usize];
            for (i, (name, open, music, vol, ghost)) in shots.iter().enumerate() {
                fake_music(&n, *music);
                n.expanded = *open;
                n.peek = *open;
                n.transient_until = if *vol { Some(Instant::now() + Duration::from_secs(30)) } else { None };
                n.cover = *ghost;
                n.retarget();
                assert_eq!(n.ghost, *ghost, "призрачный режим в кадре {name}");
                if *ghost {
                    n.fade.set(GHOST_ALPHA);
                }
                settle(&mut n);
                n.draw_frame();
                let px = read_back(&n.g);
                let at = |x: u32, y: u32| px[((y * cw + x) * 4 + 3) as usize];
                println!("{name}: альфа центра {} {} {}, угол {}, форма {:?}", at(cw / 2, 2), at(cw / 2, (10.0 * s) as u32), at(cw / 2, (20.0 * s) as u32), at(1, ch - 2), n.shape());
                assert!(at(cw / 2, (10.0 * s) as u32) > 240, "{name}: центр чёлки должен быть непрозрачным");
                assert!(at(1, ch - 2) < 8, "{name}: угол окна должен быть прозрачным");
                save_png(&px, cw, ch, &format!("{dir}\\preview_island_{name}.png"));
                // лист: под призраком светлая «полоса вкладок», чёлка поверх на 35%
                let off = (i as u32 * cw * ch * 4) as usize;
                let cell = &mut sheet[off..off + (cw * ch * 4) as usize];
                for (j, p) in cell.chunks_exact_mut(4).enumerate() {
                    let (x, y) = (j as u32 % cw, j as u32 / cw);
                    let v: u8 = if *ghost && y < (34.0 * s) as u32 {
                        if (x / (110.0 * s) as u32) % 2 == 0 {
                            0xE9
                        } else {
                            0xD2
                        }
                    } else {
                        0x5A + (y * 40 / ch) as u8
                    };
                    p.copy_from_slice(&[v.saturating_add(12), v, v.saturating_sub(8), 255]);
                }
                over(cell, &px, if *ghost { n.fade.value } else { 1.0 });
            }
            save_png(&sheet, cw, ch * shots.len() as u32, &format!("{dir}\\preview_island_all.png"));
            fake_music(&n, false);
            drop(n);
            let _ = DestroyWindow(hwnd);
        }
    }
}

#[cfg(test)]
mod layered_tests {
    use super::*;
    use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem};
    use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
    use windows::Graphics::DirectX::DirectXPixelFormat;
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
    use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

    /// Окно за пределами экранов залито красным через DirectComposition; захват окна (WGC) возвращает
    /// цвет центра (BGRA) и, если задано, цвет после прозрачности 35% через IDCompositionEffectGroup.
    unsafe fn capture_center(layered: bool, opacity: Option<f32>) -> Option<[u8; 4]> {
        let hinst: HINSTANCE = GetModuleHandleW(None).ok()?.into();
        register_classes(hinst);
        let mut ex = WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP;
        if layered {
            ex |= WS_EX_LAYERED;
        }
        let (x, y, w, h) = (-30000, -29000, 200, 100);
        let hwnd = CreateWindowExW(ex, CLASS, w!("AquaShell Layered Test"), WS_POPUP, x, y, w, h, None, None, Some(hinst), None).ok()?;
        if layered {
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
        }
        let g = Gfx::new(hwnd, w as u32, h as u32).ok()?;
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        g.ctx.ClearRenderTargetView(&g.rtv, &[1.0, 0.0, 0.0, 1.0]);
        g.present();
        let _effect = opacity.and_then(|a| {
            let e = g.dcomp.CreateEffectGroup().ok()?;
            e.SetOpacity2(a).ok()?;
            g.visual.SetEffect(&e).ok()?;
            Some(e)
        });
        let _ = g.dcomp.Commit();
        let _ = windows::Win32::Graphics::Dwm::DwmFlush();
        let res = (|| -> Result<Option<[u8; 4]>> {
            let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
            let item: GraphicsCaptureItem = interop.CreateForWindow(hwnd)?;
            let device: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&g.dxgi)?.cast()?;
            let size = item.Size()?;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&device, DirectXPixelFormat::B8G8R8A8UIntNormalized, 1, size)?;
            let session = pool.CreateCaptureSession(&item)?;
            let _ = session.SetIsBorderRequired(false);
            let _ = session.SetIsCursorCaptureEnabled(false);
            session.StartCapture()?;
            let t = Instant::now();
            let mut out = None;
            while t.elapsed() < Duration::from_millis(1500) {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
                if let Ok(f) = pool.TryGetNextFrame() {
                    let tex: ID3D11Texture2D = f.Surface()?.cast::<IDirect3DDxgiInterfaceAccess>()?.GetInterface()?;
                    let mut td = D3D11_TEXTURE2D_DESC::default();
                    tex.GetDesc(&mut td);
                    let sd = D3D11_TEXTURE2D_DESC { Usage: D3D11_USAGE_STAGING, BindFlags: 0, CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32, MiscFlags: 0, ..td };
                    let mut st = None;
                    g.d3d.CreateTexture2D(&sd, None, Some(&mut st))?;
                    let st = st.unwrap();
                    g.ctx.CopyResource(&st, &tex);
                    let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                    g.ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
                    let (cx, cy) = (td.Width as usize / 2, td.Height as usize / 2);
                    let p = (m.pData as *const u8).add(cy * m.RowPitch as usize + cx * 4);
                    out = Some([*p, *p.add(1), *p.add(2), *p.add(3)]);
                    g.ctx.Unmap(&st, 0);
                    let _ = f.Close();
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            let _ = session.Close();
            let _ = pool.Close();
            Ok(out)
        })();
        drop(g);
        let _ = DestroyWindow(hwnd);
        match res {
            Ok(v) => v,
            Err(e) => {
                println!("захват не удался: {e}");
                None
            }
        }
    }

    #[test]
    fn island_layered_window_still_renders() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let plain = capture_center(false, None);
            let layered = capture_center(true, None);
            let faded = capture_center(true, Some(0.35));
            println!("обычное окно {plain:?}, слоистое {layered:?}, слоистое на 35% {faded:?}");
            let Some(p) = plain else {
                println!("захват окна за пределами экранов не работает: проверка не показательна");
                return;
            };
            assert!(p[2] > 200 && p[1] < 40, "обычное окно должно быть красным");
            let l = layered.expect("слоистое окно не захватилось");
            assert!(l[2] > 200 && l[1] < 40, "WS_EX_LAYERED сломал отрисовку DirectComposition: {l:?}");
            if let Some(f) = faded {
                assert!(f[2] < 200, "прозрачность через IDCompositionEffectGroup не применилась: {f:?}");
            }
        }
    }
}
