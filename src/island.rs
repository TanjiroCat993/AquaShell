//! Чёлка в стиле MacBook: прилипает к верхнему краю экрана, всегда чисто чёрная (на любом мониторе
//! и в любом режиме: никакой прозрачности тела, сквозь чёлку ничего не просвечивает).
//! После короткой задержки наведения звонок раскрывается сразу, музыка сначала показывает сводку.
//! Клик сразу открывает карточку. При уходе курсора чёлка плавно сворачивается.
//! В полноэкранном режиме исходная форма тонкая, а наведение работает по тем же правилам.
//! Состояния: покой, музыка («крылья»: обложка слева, звуковая волна справа), звонок (Discord, Telegram),
//! громкость (HUD), раскрытые карточки. Две активности сразу: основная в чёлке, вторая кружком сбоку
//! (как в iPhone), клик по кружку меняет их местами. Стили: классика, пилюля, тонкая, только при активности.
//! При запуске чёлка «вырастает» из края экрана, при выходе уходит обратно в край.
//! Спецификация: docs/notch-spec-v0.2.md (параметры пружин и размеры взяты из boring.notch).
//!
//! Несколько мониторов: на каждом своя чёлка (`Notch`, своё окно, своя графика, своё наведение и пружины),
//! общие данные (медиа, громкость, настройки) одни на всех и живут в `Island`. Служебное скрытое окно
//! (hub) получает уведомления медиа и громкости, смену мониторов, события окон и таймеры.
//!
//! Пропуск кликов (notch_clickthrough): если под закрытой чёлкой лежит чужое окно (вкладки браузера,
//! кнопки заголовка развёрнутого окна), чёлка становится «призрачной»: WS_EX_TRANSPARENT (клики насквозь),
//! при клике насквозь уезжает в тонкую чёрную полоску у края. После задержки над её контуром
//! пропуск кликов снимается. Что лежит под чёлкой, проверяем по событиям окон (SetWinEventHook),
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
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_numerics::Matrix3x2;

use crate::anim::{lerp, Spring};
use crate::audio::{Audio, WM_APP_VOLUME};
use crate::calls::{self, CallInfo, DiscordAction, Hotkey, WM_APP_CALL};
use crate::claudeact;
use crate::agentstatus::{self, Activity as AgentActivity, Provider};
use crate::gfx::{color, rect, Gfx};
use crate::glass::{Glass, Params};
use crate::media::{Cmd, Media, WM_APP_MEDIA};
use crate::menu::{self, MenuItem, WM_APP_MENU};

/// Размер окна (логические пиксели): самое большое состояние (раскрытая музыка 330x120, у пилюли ещё
/// отступ 6 сверху) плюс запас под тень и кружок второй активности сбоку.
pub const WIN_W: f32 = 460.0;
pub const WIN_H: f32 = 150.0;

const CLASS: PCWSTR = w!("AquaShellIsland");
const HUB_CLASS: PCWSTR = w!("AquaShellIslandHub");

const WM_MOUSELEAVE_: u32 = 0x02A3;
/// события окон (склеенные), просьба перечитать настройки
const WM_APP_WINEV: u32 = 0x8000 + 41;
const WM_APP_RELOAD: u32 = 0x8000 + 42;
pub const WM_APP_OPEN_SETTINGS: u32 = 0x8000 + 92;

// таймеры окна чёлки
const T_TRANSIENT: usize = 3;
const T_PROGRESS: usize = 4;
const T_BARS: usize = 5;
const T_MICFLASH: usize = 6;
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
const MI_MIC: u32 = 7;
const MI_OUT: u32 = 8;
const MI_OPEN_CALL: u32 = 9;
const MI_SIZE: u32 = 20; // 20.. = пункты размера из SIZES
const SIZES: [(f32, &str); 3] = [(0.85, "Размер: маленький"), (1.0, "Размер: обычный"), (1.15, "Размер: крупный")];

// Полоса ускоряет слежение за курсором у призрачной чёлки. Наведение проверяется по контуру.
const BAND_H: f32 = 40.0;
const BAND_SIDE: f32 = 40.0;
const HOVER_MIN_MS: u32 = 250;
const HOVER_STILL_PX: i32 = 8;
const EXPAND_DWELL: Duration = Duration::from_millis(700);
const LEAVE_DWELL: Duration = Duration::from_millis(150);
const SUMMARY_MIN_W: f32 = 132.0;
const SUMMARY_MIN_H: f32 = 22.0;
const CALL_OPEN_H: f32 = 118.0;
const CLAUDE_OPEN_H: f32 = 64.0;
const RETRACT_H: f32 = 5.0;
/// кнопок в раскрытой карточке не больше
const NB: usize = 6;
/// зелёный звонка и красный «покинуть»
const GREEN: (f32, f32, f32) = (0.204, 0.780, 0.349);
const RED: (f32, f32, f32) = (1.0, 0.271, 0.227);
const MUTE_ANIMATION: Duration = Duration::from_millis(300);
/// Сколько держать пилюлю звонка в полном экране после смены состояния микрофона.
const MIC_FLASH: Duration = Duration::from_millis(2200);
const HIT_MARGIN: f32 = 1.5;
const SLOW_MS: u32 = 250;
const FAST_MS: u32 = 50;

#[derive(Clone, Copy, PartialEq, Debug)]
enum View {
    Intro,
    Idle,
    Music,
    Volume,
    Call,
    Claude,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Stage {
    Rest,
    Summary,
    Open { clicked: bool },
}

impl Stage {
    fn is_open(self) -> bool {
        matches!(self, Self::Open { .. })
    }
}

/// Живая активность: что может занять чёлку или кружок сбоку.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Live {
    Music,
    Call,
    /// работа Claude Code (claudeact.rs)
    Claude,
}

/// Активность, которая целиком видна в свёрнутой чёлке: наведение раскрывает её сразу, без сводки.
fn direct_open(live: Option<Live>) -> bool {
    matches!(live, Some(Live::Call | Live::Claude))
}

/// Вид чёлки (настройка notch_style).
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Style {
    /// как в MacBook: прилегает к краю, вогнутые плечики
    Classic,
    /// плавающая капсула чуть ниже края (Dynamic Island)
    Pill,
    /// тонкая полоска у края, содержимое появляется после задержки или по клику
    Thin,
    /// в покое не видна, появляется с активностью или при наведении на край
    Activity,
}

impl Style {
    pub const ALL: [(Style, &'static str); 4] = [(Style::Classic, "classic"), (Style::Pill, "pill"), (Style::Thin, "thin"), (Style::Activity, "activity")];

    pub fn parse(v: &str) -> Style {
        let v = v.trim();
        Style::ALL.iter().find(|(_, k)| *k == v).map(|(s, _)| *s).unwrap_or(Style::Classic)
    }

    fn floating(self) -> bool {
        self == Style::Pill
    }
}

/// Цель формы в логических пикселях: полная ширина (с плечами), высота тела, радиус низа, радиус плеч,
/// отступ тела от края экрана (только у пилюли).
#[derive(Clone, Copy, PartialEq, Debug)]
struct Geo {
    w: f32,
    h: f32,
    r: f32,
    sh: f32,
    gap: f32,
}

/// Текущая форма в физических пикселях: центр, ширина тела, высота, радиус, плечи, отступ сверху.
#[derive(Clone, Copy, Debug)]
struct Shape {
    cx: f32,
    w: f32,
    h: f32,
    r: f32,
    ss: f32,
    gap: f32,
    floating: bool,
}

impl Shape {
    fn contains(self, x: f32, y: f32, glass: bool) -> bool {
        let Self { cx, w, h, r, ss, gap, floating } = self;
        let dx = (x - cx).abs();
        let half = w / 2.0;
        let bottom = gap + h;
        if y < (gap - HIT_MARGIN).max(0.0) || y > bottom + HIT_MARGIN {
            return false;
        }
        if dx <= half + HIT_MARGIN {
            let qx = dx - (half - r);
            let qy = if floating { (y - gap - h / 2.0).abs() - (h / 2.0 - r) } else { y - (bottom - r) };
            let (a, b) = (qx.max(0.0), qy.max(0.0));
            let sd = if a == 0.0 && b == 0.0 {
                qx.max(qy) - r
            } else if floating || !glass {
                a.hypot(b) - r
            } else {
                // Скругление четвёртой степени из glass.hlsl.
                let n = (a.powi(4) + b.powi(4)).sqrt().sqrt();
                (n - r) / (a / n).powi(3).hypot((b / n).powi(3))
            };
            if sd <= HIT_MARGIN {
                return true;
            }
        }
        // Вогнутое плечико у верхнего края, как в ShoulderSDF.
        glass && !floating && ss > 0.5 && y <= ss + HIT_MARGIN
            && dx >= half - HIT_MARGIN && dx <= half + ss + HIT_MARGIN
            && (dx - half - ss).hypot(y - ss) >= ss - HIT_MARGIN
    }
}

fn mouse_buttons() -> u8 {
    let keys = [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2];
    keys.into_iter().enumerate().fold(0, |bits, (i, key)| {
        let down = unsafe { GetAsyncKeyState(key.0 as i32) } < 0;
        bits | (u8::from(down) << i)
    })
}

/// Что влияет на форму.
#[derive(Clone, Copy, Debug)]
struct GeoIn {
    style: Style,
    view: View,
    open: bool,
    wings: bool,
    width: f32,
    /// у музыки есть длительность (строка прогресса)
    progress: bool,
    summary: bool,
    fullscreen: bool,
    retract: bool,
}

impl GeoIn {
    fn mini(self) -> bool {
        !self.open && !self.summary && (self.fullscreen || (self.style == Style::Thin && self.view != View::Volume))
    }
}

/// Форма для состояния. Чистая функция (тесты).
fn target_geo(c: GeoIn) -> Geo {
    let pill = c.style == Style::Pill;
    let active = matches!(c.view, View::Music | View::Call | View::Claude);
    let wide = match c.view {
        View::Music => c.wings || c.summary,
        View::Call | View::Claude => true,
        _ => false,
    };
    let mut g = if c.mini() {
        let w = if c.fullscreen { 120.0 } else { 190.0 };
        Geo { w: w * c.width, h: 6.0, r: 3.0, sh: if pill { 0.0 } else { 3.0 }, gap: 0.0 }
    } else if c.open && c.view != View::Volume {
        let (w, h) = match c.view {
            View::Music => (330.0, if c.progress { 120.0 } else { 98.0 }),
            View::Call => (360.0, CALL_OPEN_H),
            View::Claude => (330.0, CLAUDE_OPEN_H),
            _ => (240.0, 74.0),
        };
        if pill {
            Geo { w, h, r: 26.0, sh: 0.0, gap: 6.0 }
        } else {
            Geo { w, h, r: if h > 90.0 { 22.0 } else { 18.0 }, sh: if h > 90.0 { 12.0 } else { 10.0 }, gap: 0.0 }
        }
    } else if c.view == View::Volume {
        if pill {
            Geo { w: 300.0, h: 36.0, r: 18.0, sh: 0.0, gap: 5.0 }
        } else {
            Geo { w: 300.0, h: 40.0, r: 16.0, sh: 8.0, gap: 0.0 }
        }
    } else {
        match c.style {
            Style::Pill => Geo { w: (if wide { 240.0 } else { 150.0 }) * c.width, h: 26.0, r: 13.0, sh: 0.0, gap: 5.0 },
            Style::Activity if !active && !c.summary => Geo { w: 176.0 * c.width, h: 0.0, r: 0.0, sh: 0.0, gap: 0.0 },
            _ => Geo { w: (if wide { 264.0 } else { 176.0 }) * c.width, h: 28.0, r: 10.0, sh: 6.0, gap: 0.0 },
        }
    };
    if c.retract && !c.open && c.view != View::Volume && g.h > RETRACT_H {
        // призрачная чёлка уступает место окну под ней: тонкая чёрная полоска у края
        g.h = RETRACT_H;
        g.r = g.r.min(2.5);
        g.sh = g.sh.min(2.0);
    }
    g
}

/// Что сейчас нарисовано внутри: вид и раскрыто ли.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Face {
    view: View,
    open: bool,
    summary: bool,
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
    pub style: Style,
    /// множитель ширины свёрнутой чёлки 0.8..1.3
    pub width: f32,
    /// показывать звонки Discord и Telegram
    pub calls: bool,
    pub mic: Option<Hotkey>,
    pub out: Option<Hotkey>,
    /// Запасное сочетание для отключения от голосового канала из строки меню.
    pub leave: Option<Hotkey>,
    /// показывать работу Claude (island_claude)
    pub claude: bool,
    pub agents: bool,
}

impl Cfg {
    fn load() -> Cfg {
        Cfg::from_fn(crate::setting, crate::ui_size())
    }

    fn from_fn(get: impl Fn(&str) -> Option<String>, size: f32) -> Cfg {
        let flag = |k: &str| get(k).map(|v| v.trim() != "0").unwrap_or(true);
        let num = |k: &str| get(k).and_then(|v| v.trim().parse::<f32>().ok()).filter(|v| v.is_finite());
        Cfg {
            hover_ms: num("notch_hover_ms").map(|v| v.max(0.0) as u32).unwrap_or(HOVER_MIN_MS).min(1000),
            show_volume: flag("notch_volume"),
            wings: flag("notch_wings"),
            volume_ms: num("notch_volume_ms").map(|v| v.max(0.0) as u32).unwrap_or(1800).clamp(1000, 4000),
            all_screens: flag("notch_all_screens"),
            clickthrough: flag("notch_clickthrough"),
            size,
            style: get("notch_style").map(|v| Style::parse(&v)).unwrap_or(Style::Classic),
            width: num("notch_width").unwrap_or(1.0).clamp(0.8, 1.3),
            calls: flag("notch_calls"),
            mic: get(calls::DISCORD_MIC_KEY).and_then(|v| Hotkey::parse(&v)),
            out: get(calls::DISCORD_OUT_KEY).and_then(|v| Hotkey::parse(&v)),
            leave: get(calls::DISCORD_LEAVE_KEY).and_then(|v| Hotkey::parse(&v)),
            claude: flag("island_claude"),
            agents: get("island_agents").as_deref() == Some("1"),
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
    Topmost(HWND),
    SyncFullscreen,
    Rebuild(bool),
    OpenSettings(HINSTANCE),
    OpenCall(CallInfo, RECT),
}

/// События чёлки, которые решаются на уровне всех чёлок.
enum Ev {
    Menu(u32),
    Exit,
    Display,
    /// клик по кружку: поменять главную и вторую активность
    Swap,
}

struct Fonts {
    title: IDWriteTextFormat,
    summary: IDWriteTextFormat,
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
    cmd: u8, // 1 назад, 2 плей/пауза, 3 вперёд; 10 микрофон, 11 звук, 12 открыть, 13 покинуть звонок
}

const B_PREV: u8 = 1;
const B_TOGGLE: u8 = 2;
const B_NEXT: u8 = 3;
const B_MIC: u8 = 10;
const B_OUT: u8 = 11;
const B_OPEN: u8 = 12;

thread_local! {
    static ISL: RefCell<Option<Island>> = const { RefCell::new(None) };
    static DEFER: RefCell<Vec<Act>> = const { RefCell::new(Vec::new()) };
    /// уведомления, пришедшие, пока состояние было занято: доделаем в следующем кадре
    static LOST: Cell<u8> = const { Cell::new(0) };
    /// какая из активностей главная (клик по кружку сдвигает), общее для всех чёлок
    static ROT: Cell<usize> = const { Cell::new(0) };
}
static HUB: AtomicIsize = AtomicIsize::new(0);
static EV_PENDING: AtomicBool = AtomicBool::new(false);

const LOST_MEDIA: u8 = 1;
const LOST_VOLUME: u8 = 2;
const LOST_WINEV: u8 = 4;
const LOST_RELOAD: u8 = 8;
const LOST_CALL: u8 = 16;
const LOST_SETTINGS: u8 = 32;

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
    music_session: Option<crate::media::Session>,
    menu_session: Option<crate::media::Session>,
    audio: Rc<RefCell<Audio>>,
    cfg: Cfg,
    fonts: Fonts,
    brush: ID2D1SolidColorBrush,
    button_glint: Option<ID2D1LinearGradientBrush>,
    // геометрия (полная ширина вместе с плечами)
    sw: Spring,
    sh: Spring,
    sr: Spring,
    ss: Spring,
    glassy: Spring,
    shadow: Spring,
    content: Spring,
    hover_k: Spring,
    press: [Spring; NB],
    btn_hot: [Spring; NB],
    /// отступ тела от края экрана (пилюля)
    sgap: Spring,
    /// сжатие при нажатии на чёлку (0.96) и отскок
    squeeze: Spring,
    /// кружок второй активности: появление 0..1 и сжатие при нажатии
    bubble: Spring,
    bubble_press: Spring,
    // состояние
    hover: bool,
    popup_hover: bool,
    stage: Stage,
    dwell_since: Option<Instant>,
    dwell_anchor: POINT,
    outside_since: Option<Instant>,
    view: View,
    face: Face,
    shown: Face,
    transient_until: Option<Instant>,
    /// до какого момента звонок показывается пилюлей даже в полном экране и тонком стиле (смена микрофона)
    mic_flash_until: Option<Instant>,
    vol_shown: f32,
    mouse: (f32, f32),
    t0: Instant,
    last_frame: Instant,
    music_level: f32,
    music_peak: f32,
    last_peak_sample: Instant,
    cover_bmp: Option<(u64, ID2D1Bitmap1)>,
    buttons: Vec<Btn>,
    pressed: Option<(usize, u8)>,
    /// нажато тело чёлки (идёт сжатие), нажат кружок
    body_pressed: bool,
    bubble_pressed: bool,
    /// активности сейчас: главная и вторая (кружок)
    primary: Option<Live>,
    secondary: Option<Live>,
    /// что нарисовано в кружке (остаётся, пока кружок гаснет)
    bubble_kind: Option<Live>,
    /// звонок (снимок calls.rs, обновляется в retarget)
    call: Option<CallInfo>,
    /// работа Claude (снимок claudeact.rs, обновляется в retarget)
    claude: Option<AgentActivity>,
    mic_transition: Option<(Instant, f32)>,
    out_transition: Option<(Instant, f32)>,
    mic_hint: bool,
    /// где стоял курсор, когда форма или окно поменялись под ним: WM_MOUSEMOVE в той же точке
    /// не наведение (Windows шлёт его сама, когда под неподвижным курсором оказалось наше окно)
    still_pt: Option<POINT>,
    fullscreen: bool,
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
    /// Последняя позиция курсора в призрачном режиме.
    ghost_cursor: Option<POINT>,
    /// над призрачной чёлкой нажали кнопку (клик по вкладке под ней): не раскрываться, пока курсор не уйдёт
    ghost_block: bool,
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

/// Доля диагонали и амплитуда однократного красного импульса.
fn mute_visual(muted: bool, transition: Option<(Instant, f32)>, now: Instant) -> (f32, f32) {
    let end = if muted { 1.0 } else { 0.0 };
    let Some((start, from)) = transition else { return (end, 0.0) };
    let t = (now.duration_since(start).as_secs_f32() / MUTE_ANIMATION.as_secs_f32()).min(1.0);
    let pulse = if muted { (std::f32::consts::PI * t).sin().max(0.0) } else { 0.0 };
    (lerp(from, end, smooth(0.0, 1.0, t)), pulse)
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
        let button_glint = unsafe {
            use windows_numerics::Vector2;
            let stops = [
                D2D1_GRADIENT_STOP { position: 0.0, color: color(1.0, 1.0, 1.0, 0.20) },
                D2D1_GRADIENT_STOP { position: 0.65, color: color(1.0, 1.0, 1.0, 0.0) },
                D2D1_GRADIENT_STOP { position: 1.0, color: color(1.0, 1.0, 1.0, 0.0) },
            ];
            let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                startPoint: Vector2 { x: 0.0, y: 0.0 },
                endPoint: Vector2 { x: 0.0, y: 1.0 },
            };
            g.d2d.CreateGradientStopCollection(&stops, D2D1_COLOR_SPACE_SRGB, D2D1_COLOR_SPACE_SRGB,
                D2D1_BUFFER_PRECISION_8BPC_UNORM, D2D1_EXTEND_MODE_CLAMP, D2D1_COLOR_INTERPOLATION_MODE_STRAIGHT)
                .and_then(|stops| g.d2d.CreateLinearGradientBrush(&props, None, &stops)).ok()
        };
        // Локальный шейдер чёрной формы и её кромки, независимый от настроек стекла.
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
        let summary = text_format(dw, ui, DWRITE_FONT_WEIGHT_NORMAL, 11.0 * fs)?;
        unsafe {
            summary.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            let ellipsis = dw.CreateEllipsisTrimmingSign(&summary)?;
            let trim = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, ..Default::default() };
            summary.SetTrimming(&trim, &ellipsis)?;
        }
        let fonts = Fonts {
            title: text_format(dw, disp, DWRITE_FONT_WEIGHT_SEMI_BOLD, 14.0 * fs)?,
            summary,
            sub: text_format(dw, ui, DWRITE_FONT_WEIGHT_NORMAL, 12.0 * fs)?,
            small: text_format(dw, ui, DWRITE_FONT_WEIGHT_NORMAL, 11.0 * fs)?,
            clock: text_format(dw, disp, DWRITE_FONT_WEIGHT_LIGHT, 28.0 * fs)?,
            brand: text_format(dw, disp, DWRITE_FONT_WEIGHT_SEMI_BOLD, 13.0 * fs)?,
            icon: text_format(dw, icon_family(), DWRITE_FONT_WEIGHT_NORMAL, 14.0 * fs)?,
            icon_mid: text_format(dw, icon_family(), DWRITE_FONT_WEIGHT_NORMAL, 16.0 * fs)?,
            icon_big: text_format(dw, icon_family(), DWRITE_FONT_WEIGHT_NORMAL, 22.0 * fs)?,
        };
        let brush = unsafe { g.d2d.CreateSolidColorBrush(&color(1.0, 1.0, 1.0, 1.0), None)? };
        unsafe {
            // чёлка всегда непрозрачна: никакого эффекта прозрачности на корневом визуале
            let _ = g.visual.SetEffect(None::<&windows::Win32::Graphics::DirectComposition::IDCompositionEffect>);
            let _ = g.dcomp.Commit();
        }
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
            music_session: None,
            menu_session: None,
            audio,
            cfg,
            fonts,
            brush,
            button_glint,
            // интро: узкая полоска нулевой высоты над краем экрана; без интро сразу закрытая чёлка
            sw: Spring::apple(w0, 0.45, 0.72),
            sh: Spring::apple(h0, 0.35, 0.75),
            sr: Spring::apple(10.0 * s, 0.4, 0.9),
            ss: Spring::apple(6.0 * s, 0.4, 0.9),
            glassy: Spring::unit(0.6, 0.4, 1.0),
            shadow: Spring::unit(0.0, 0.38, 1.0),
            content: Spring::unit(0.0, 0.32, 1.0),
            hover_k: Spring::unit(0.0, 0.3, 1.0),
            press: [Spring::unit(1.0, 0.3, 0.55); NB],
            btn_hot: [Spring::unit(0.0, 0.12, 1.0); NB],
            sgap: Spring::apple(0.0, 0.4, 0.9),
            squeeze: Spring::unit(1.0, 0.3, 0.5),
            bubble: Spring::unit(0.0, 0.38, 0.62),
            bubble_press: Spring::unit(1.0, 0.3, 0.5),
            hover: false,
            popup_hover: false,
            stage: Stage::Rest,
            dwell_since: None,
            dwell_anchor: POINT::default(),
            outside_since: None,
            view: if intro { View::Intro } else { View::Idle },
            face: Face { view: if intro { View::Intro } else { View::Idle }, open: false, summary: false },
            shown: Face { view: if intro { View::Intro } else { View::Idle }, open: false, summary: false },
            transient_until: None,
            mic_flash_until: None,
            vol_shown: 0.0,
            mouse: (-1.0, -1.0),
            t0: Instant::now(),
            last_frame: Instant::now(),
            music_level: 0.0,
            music_peak: 0.0,
            last_peak_sample: Instant::now(),
            cover_bmp: None,
            buttons: Vec::new(),
            pressed: None,
            body_pressed: false,
            bubble_pressed: false,
            primary: None,
            secondary: None,
            bubble_kind: None,
            call: None,
            claude: None,
            mic_transition: None,
            out_transition: None,
            mic_hint: false,
            still_pt: None,
            fullscreen: false,
            region_rc: (0, 0, 0, 0),
            need_frame: true,
            intro_step: 0,
            intro_t: None,
            exiting: 0,
            cover: false,
            ghost: false,
            in_band: false,
            ghost_cursor: None,
            ghost_block: false,
        };
        if intro {
            n.start_intro();
        } else {
            n.retarget();
        }
        Ok(n)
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
                self.face = Face { view: View::Intro, open: true, summary: false };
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
                    self.stage = Stage::Open { clicked: true };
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
        self.stage = Stage::Rest;
        self.clear_hover();
        tune(&mut self.content, 0.0, 0.2, 1.0);
        self.shadow.set(0.0);
        tune(&mut self.bubble, 0.0, 0.2, 1.0);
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

    fn music_progress(&self) -> bool {
        self.media.state.lock().unwrap().duration > 1.0
    }

    /// Звонок получает основную карточку, кружок позволяет вручную переключиться на музыку.
    fn lives(&self) -> Vec<Live> {
        let mut v = Vec::new();
        if self.call.is_some() {
            v.push(Live::Call);
        }
        // звонок важнее Claude; музыка остаётся в кружке и меняется местами по клику
        if self.claude.is_some() {
            v.push(Live::Claude);
        }
        if self.music_active() {
            v.push(Live::Music);
        }
        v
    }

    fn geo_in(&self, stage: Stage, retract: bool) -> GeoIn {
        let open = stage.is_open();
        GeoIn {
            style: self.cfg.style,
            view: self.view,
            open,
            wings: self.cfg.wings,
            width: self.cfg.width,
            progress: open && self.music_progress(),
            summary: stage == Stage::Summary,
            fullscreen: self.fullscreen,
            retract,
        }
    }

    /// Показать HUD громкости на ms миллисекунд.
    fn show_volume_hud(&mut self, ms: u32) {
        if self.fullscreen {
            return;
        }
        self.transient_until = Some(Instant::now() + Duration::from_millis(ms as u64));
        unsafe {
            SetTimer(Some(self.hwnd), T_TRANSIENT, ms, None);
        }
        self.retarget();
    }

    fn retarget(&mut self) {
        let call = if self.cfg.calls { calls::snapshot() } else { None };
        let now = Instant::now();
        let call_changed = match (&self.call, &call) {
            (Some(old), Some(new)) if old.exe == new.exe && old.since == new.since => {
                match (old.effective_mic_muted(), new.effective_mic_muted()) {
                    (Some(old), Some(new)) if old != new => {
                        self.mic_transition = Some((now, mute_visual(old, self.mic_transition, now).0));
                        // В полном экране и в тонком стиле чёлка 6 px: на секунды показываем пилюлю, чтобы была видна анимация микрофона.
                        self.mic_flash_until = Some(now + MIC_FLASH);
                        unsafe {
                            SetTimer(Some(self.hwnd), T_MICFLASH, MIC_FLASH.as_millis() as u32, None);
                        }
                    }
                    (None, _) | (_, None) => self.mic_transition = None,
                    _ => {}
                }
                if old.out_muted != new.out_muted {
                    self.out_transition = Some((now, mute_visual(old.out_muted, self.out_transition, now).0));
                }
                false
            }
            _ => {
                self.mic_transition = None;
                self.out_transition = None;
                if call.is_some() {
                    ROT.with(|r| r.set(0));
                }
                self.call.is_some() || call.is_some()
            }
        };
        self.call = call;
        let legacy = if self.cfg.claude { claudeact::snapshot().map(AgentActivity::from_claude) } else { None };
        self.claude = agentstatus::snapshot(self.cfg.agents, legacy);
        if self.intro_step > 0 || self.exiting > 0 {
            return;
        }
        let s = self.s;
        let lives = self.lives();
        let n = lives.len();
        if n < 2 {
            ROT.with(|r| r.set(0));
        }
        let rot = ROT.with(|r| r.get());
        let primary = (n > 0).then(|| lives[rot % n]);
        let activity_changed = primary != self.primary || (primary == Some(Live::Call) && call_changed);
        self.primary = primary;
        self.secondary = (n > 1).then(|| lives[(rot + 1) % n]);
        // Новая главная активность сбрасывает задержку сводки. Звонок раскрывается сразу.
        if activity_changed {
            self.mic_hint = false;
            let auto_open = matches!(self.stage, Stage::Open { clicked: false });
            if auto_open || self.pressed.is_some() {
                self.release_press();
            }
            if auto_open && !direct_open(primary) {
                self.stage = Stage::Summary;
            }
            if self.stage == Stage::Summary {
                self.dwell_since = None;
                if direct_open(primary) && !self.fullscreen {
                    self.stage = if self.hover { Stage::Open { clicked: false } } else { Stage::Rest };
                }
            }
        }
        self.sync_ghost();
        let summary = self.stage == Stage::Summary;
        let open = self.stage.is_open();
        self.view = if self.stage == Stage::Rest && self.transient_until.is_some_and(|t| t > now) {
            View::Volume
        } else {
            match self.primary {
                Some(Live::Music) => View::Music,
                Some(Live::Call) => View::Call,
                Some(Live::Claude) => View::Claude,
                None => View::Idle,
            }
        };
        let retract = self.ghost && self.ghost_block;
        let mic_flash = self.view == View::Call && self.stage == Stage::Rest && self.mic_flash_until.is_some_and(|t| t > now);
        let geo = self.geo_in(if mic_flash { Stage::Summary } else { self.stage }, retract);
        let mini = geo.mini();
        let closed_content = !open && !retract && !mini;
        let music_wings = self.cfg.wings || summary;
        let g = target_geo(geo);
        let was_open = self.face.open;
        let (resp, damp) = if open && !was_open {
            (0.42, 0.80) // открытие: живая пружина с небольшим перелётом
        } else if !open && was_open {
            (0.45, 1.00) // закрытие: спокойно, без отскока
        } else {
            (0.38, 0.90) // смена компактной формы
        };
        tune(&mut self.sw, g.w * s, resp, damp);
        tune(&mut self.sh, g.h * s, resp, damp);
        tune(&mut self.sr, g.r * s, resp, damp);
        tune(&mut self.ss, g.sh * s, resp, damp);
        tune(&mut self.sgap, g.gap * s, resp, damp);
        self.glassy.set(if open { 1.0 } else { 0.6 });
        self.shadow.set(if open || self.view == View::Volume {
            1.0
        } else if self.view == View::Idle {
            0.0
        } else if summary {
            0.35
        } else if self.cfg.style.floating() && !retract && !mini {
            0.25 // пилюля чуть парит над окнами
        } else {
            0.0
        });
        self.retarget_hover();
        let show_bubble = closed_content && self.view != View::Volume && self.secondary.is_some();
        if show_bubble {
            self.bubble_kind = self.secondary;
            if self.bubble.target < 0.5 {
                tune(&mut self.bubble, 1.0, 0.38, 0.62);
            }
        } else if self.bubble.target > 0.5 {
            tune(&mut self.bubble, 0.0, 0.22, 1.0);
        }
        let view = match self.view {
            View::Music if !open && (!closed_content || !music_wings) => View::Idle,
            view => view,
        };
        let face = Face { view, open, summary: summary && view == View::Music };
        if face != self.face {
            if face.summary {
                // Первый кадр сводки вмещает всё содержимое, дальше форма растёт плавно.
                for (spring, min) in [(&mut self.sw, SUMMARY_MIN_W), (&mut self.sh, SUMMARY_MIN_H)] {
                    if spring.value < min * s {
                        let target = spring.target;
                        spring.snap(min * s);
                        spring.set(target);
                    }
                }
                self.shown = face;
                self.content.snap(1.0);
            } else if matches!(view, View::Call | View::Claude) && self.shown.view == view {
                // Компактный и раскрытый звонок рисуются по текущей высоте одной формы.
                self.shown = face;
            }
            self.face = face;
            if self.shown != face {
                tune(&mut self.content, 0.0, 0.20, 1.0);
            }
        }
        if self.shown == face {
            tune(&mut self.content, 1.0, 0.32, 1.0);
        }
        unsafe {
            // Волна рисуется только в закрытой чёлке с крыльями.
            // кадры по таймеру шли бы впустую (одна и та же картинка 24 раза в секунду)
            if face.view == View::Music && !open && !face.summary && self.music_playing() {
                SetTimer(Some(self.hwnd), T_BARS, 42, None);
            } else {
                let _ = KillTimer(Some(self.hwnd), T_BARS);
            }
            // прогресс трека в раскрытом виде, длительность звонка раз в секунду, пока её видно
            if open && self.view == View::Music {
                SetTimer(Some(self.hwnd), T_PROGRESS, 500, None);
            } else if face.view == View::Call && (open || closed_content) {
                SetTimer(Some(self.hwnd), T_PROGRESS, 1000, None);
            } else if face.view == View::Claude && (open || closed_content) && self.claude.as_ref().is_some_and(|c| c.working) {
                // таймер Claude раз в секунду, пока идёт ответ
                SetTimer(Some(self.hwnd), T_PROGRESS, 1000, None);
            } else {
                let _ = KillTimer(Some(self.hwnd), T_PROGRESS);
            }
        }
        self.grow_region();
        self.need_frame = true;
    }

    // ---------------- пропуск кликов ----------------

    /// Форма в покое в текущем виде (логические px).
    fn closed_geo(&self) -> Geo {
        target_geo(self.geo_in(Stage::Rest, false))
    }

    /// Ширина закрытой чёлки (физические пиксели) в текущем виде.
    fn closed_w(&self) -> f32 {
        self.closed_geo().w * self.s
    }

    fn screen_cx(&self) -> i32 {
        self.wx + self.g.w as i32 / 2
    }

    /// Прямоугольник закрытой чёлки на экране. Снизу на 6 px меньше: окно, которое начинается под
    /// строкой меню (своей высотой 28 или MyDockFinder высотой 24) и задевает край чёлки на пару
    /// пикселей, не считается лежащим под ней. Невидимая чёлка («только при активности») пустая.
    fn closed_screen_rect(&self) -> RECT {
        let g = self.closed_geo();
        let half = (g.w * self.s / 2.0).round() as i32;
        let cx = self.screen_cx();
        let top = self.wy + (g.gap * self.s).round() as i32;
        let h = (g.h * self.s).floor() as i32;
        let cut = if g.h >= 20.0 { 6 } else { h / 2 };
        RECT { left: cx - half + 2, top, right: cx + half - 2, bottom: top + h - cut }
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

    fn closed_shape(&self) -> Shape {
        let g = self.closed_geo();
        Shape {
            cx: self.g.w as f32 / 2.0,
            w: (g.w - 2.0 * g.sh) * self.s,
            h: g.h * self.s,
            r: g.r * self.s,
            ss: g.sh * self.s,
            gap: g.gap * self.s,
            floating: self.cfg.style.floating(),
        }
    }

    fn ghost_wanted(&self) -> bool {
        self.cfg.clickthrough && self.cover && self.stage == Stage::Rest
            && self.intro_step == 0 && self.exiting == 0 && !self.fullscreen
    }

    /// Запомнить, где курсор, если форма или окно меняются под ним (см. still_pt).
    fn note_still(&mut self) {
        if self.hover || self.dwell_since.is_some() {
            return;
        }
        let mut p = POINT::default();
        if unsafe { GetCursorPos(&mut p) }.is_ok() {
            self.still_pt = Some(p);
        }
    }

    /// Отпустить сжатие и нажатия (кнопку отпустили за пределами окна, окно стало призрачным).
    fn release_press(&mut self) {
        if self.body_pressed {
            self.body_pressed = false;
            tune(&mut self.squeeze, 1.0, 0.38, 0.5);
        }
        if self.bubble_pressed {
            self.bubble_pressed = false;
            tune(&mut self.bubble_press, 1.0, 0.3, 0.5);
        }
        if let Some((i, _)) = self.pressed.take() {
            tune(&mut self.press[i], 1.0, 0.30, 0.55);
        }
        self.need_frame = true;
    }

    fn enter_hover(&mut self, x: f32, y: f32) {
        self.hover = true;
        self.mouse = (x, y);
        self.retarget_hover();
        self.outside_since = None;
    }

    fn retarget_hover(&mut self) {
        let highlight = self.hover && self.stage != Stage::Rest && (self.view != View::Idle || self.stage.is_open());
        self.hover_k.set(if highlight { 1.0 } else { 0.0 });
    }

    fn clear_hover(&mut self) {
        self.hover = false;
        self.dwell_since = None;
        self.mouse = (-1.0, -1.0);
        self.hover_k.set(0.0);
        for b in &mut self.btn_hot {
            b.set(0.0);
        }
        self.release_press();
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
            let mut p = POINT::default();
            self.ghost_cursor = unsafe { GetCursorPos(&mut p) }.ok().map(|_| p);
            self.clear_hover();
        } else {
            self.in_band = false;
            self.ghost_cursor = None;
            self.ghost_block = false;
            if self.stage == Stage::Rest {
                self.dwell_since = None;
                // Окно снова ловит мышь. Положение курсора могло остаться прежним.
                self.note_still();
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

    fn track_dwell(&mut self, p: POINT, now: Instant) {
        let (wait, next) = match self.stage {
            Stage::Rest => {
                if (p.x - self.dwell_anchor.x).abs() > HOVER_STILL_PX
                    || (p.y - self.dwell_anchor.y).abs() > HOVER_STILL_PX
                {
                    self.dwell_since = None;
                }
                // Ступени: мини (полный экран), обычная, раскрытая. Обычный звонок вне полного экрана уже
                // виден целиком в свёрнутой чёлке, поэтому оттуда сразу раскрывается.
                let next = if direct_open(self.primary) && !self.fullscreen { Stage::Open { clicked: false } } else { Stage::Summary };
                (Duration::from_millis(u64::from(self.cfg.hover_ms.max(HOVER_MIN_MS))), next)
            }
            Stage::Summary if (self.face.summary || matches!(self.face.view, View::Call | View::Claude)) && self.shown == self.face && self.content.value >= 0.5 => {
                (EXPAND_DWELL, Stage::Open { clicked: false })
            }
            _ => {
                self.dwell_since = None;
                return;
            }
        };
        let Some(since) = self.dwell_since else {
            self.dwell_since = Some(now);
            self.dwell_anchor = p;
            return;
        };
        if now.duration_since(since) >= wait {
            self.stage = next;
            self.dwell_since = None;
            self.enter_hover((p.x - self.wx) as f32, (p.y - self.wy) as f32);
            self.retarget();
        }
    }

    /// Общий таймер отслеживает курсор даже при пропуске кликов и после смены формы.
    fn track_tick(&mut self, p: POINT, buttons: u8, pressed: bool, now: Instant) {
        if self.intro_step > 0 || self.exiting > 0 {
            return;
        }
        let (x, y) = ((p.x - self.wx) as f32, (p.y - self.wy) as f32);
        let inside = self.point_in_shape(x, y);
        if self.ghost {
            self.in_band = rc_contains(&self.band_rect(), p);
            let moved = self.ghost_cursor.replace(p) != Some(p);
            if self.ghost_block {
                if !self.closed_shape().contains(x, y, self.glass.is_some()) {
                    self.ghost_block = false;
                    self.retarget();
                }
                return;
            }
            if inside {
                if buttons != 0 {
                    // После клика по вкладке ждём, пока курсор уйдёт с исходной формы.
                    self.ghost_block = true;
                    self.dwell_since = None;
                    self.retarget();
                } else if moved || self.dwell_since.is_some() {
                    // Рост чёлки под неподвижным курсором не начинает отсчёт.
                    self.track_dwell(p, now);
                }
            } else {
                self.dwell_since = None;
            }
            return;
        }

        if inside || self.point_in_bubble(x, y) {
            self.outside_since = None;
            if inside && buttons == 0 && (self.hover || self.stage == Stage::Summary) {
                self.track_dwell(p, now);
            } else {
                self.dwell_since = None;
            }
        } else {
            if self.hover {
                self.clear_hover();
            }
            if self.stage == Stage::Rest {
                return;
            }
            let outside = *self.outside_since.get_or_insert(now);
            if (self.stage.is_open() && self.view == View::Music && pressed)
                || now.duration_since(outside) >= LEAVE_DWELL
            {
                self.close_card();
            }
        }
    }

    fn close_card(&mut self) {
        self.stage = Stage::Rest;
        self.outside_since = None;
        self.mic_hint = false;
        self.clear_hover();
        self.note_still();
        self.retarget();
    }

    fn set_fullscreen(&mut self, fullscreen: bool) {
        if self.fullscreen == fullscreen || self.exiting > 0 {
            return;
        }
        self.fullscreen = fullscreen;
        self.transient_until = None;
        if self.intro_step > 0 {
            self.intro_step = 0;
            self.intro_t = None;
            unsafe {
                let _ = KillTimer(Some(self.hwnd), T_INTRO);
            }
        }
        self.close_card();
        defer(Act::Topmost(self.hwnd));
    }

    /// Кружок второй активности: центр и радиус (физические px). wmain: полная ширина чёлки.
    fn bubble_geo(&self, wmain: f32) -> (f32, f32, f32) {
        let s = self.s;
        let rad = 12.0 * s;
        let closed_h = if self.cfg.style == Style::Pill { 26.0 } else { 28.0 } * s;
        let bx = self.g.w as f32 / 2.0 + wmain / 2.0 + 7.0 * s + rad;
        let by = self.sgap.target.max(self.sgap.value) + closed_h / 2.0;
        (bx, by, rad)
    }

    /// Прямоугольник области кликов для текущей цели (с запасом под тень, если раскрыто).
    fn target_region(&self) -> (i32, i32, i32, i32) {
        let s = self.s;
        let w = self.sw.target.max(self.sw.value);
        let h = self.sh.target.max(self.sh.value) + self.sgap.target.max(self.sgap.value);
        let margin = if self.shadow.target > 0.5 { 14.0 * s } else { 6.0 * s };
        let cx = self.g.w as f32 / 2.0;
        let mut right = cx + w / 2.0 + margin;
        let mut bottom = h + margin;
        if self.bubble.target > 0.5 || self.bubble.value > 0.01 {
            let (bx, by, rad) = self.bubble_geo(w);
            right = right.max(bx + rad * 1.1 + 4.0 * s);
            bottom = bottom.max(by + rad * 1.1 + 4.0 * s);
        }
        ((cx - w / 2.0 - margin).floor() as i32, -40, right.ceil() as i32, bottom.ceil() as i32)
    }

    fn apply_region(&mut self, rc: (i32, i32, i32, i32)) {
        if rc == self.region_rc {
            return;
        }
        self.region_rc = rc;
        // форма меняется под курсором: Windows пришлёт WM_MOUSEMOVE, это не наведение
        self.note_still();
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
            && self.sgap.settled()
            && self.glassy.settled()
            && self.shadow.settled()
            && self.content.settled()
            && self.hover_k.settled()
            && self.squeeze.settled()
            && self.bubble.settled()
            && self.bubble_press.settled()
            && self.press.iter().all(|p| p.settled())
            && self.btn_hot.iter().all(|p| p.settled())
    }

    pub fn wants_frames(&self) -> bool {
        self.need_frame || self.intro_t.is_some() || self.mic_transition.is_some() || self.out_transition.is_some() || !self.springs_settled()
    }

    pub fn frame(&mut self) {
        let now = Instant::now();
        for transition in [&mut self.mic_transition, &mut self.out_transition] {
            if transition.is_some_and(|(start, _)| now.duration_since(start) >= MUTE_ANIMATION) {
                *transition = None;
            }
        }
        let dt = now.duration_since(self.last_frame).as_secs_f32().clamp(0.0, 0.05);
        self.last_frame = now;
        self.need_frame = false;
        for sp in [
            &mut self.sw,
            &mut self.sh,
            &mut self.sr,
            &mut self.ss,
            &mut self.sgap,
            &mut self.glassy,
            &mut self.shadow,
            &mut self.content,
            &mut self.hover_k,
            &mut self.squeeze,
            &mut self.bubble,
            &mut self.bubble_press,
        ] {
            sp.step(dt);
        }
        for sp in self.press.iter_mut().chain(self.btn_hot.iter_mut()) {
            sp.step(dt);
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
        let level = if self.face.view == View::Music && self.music_playing() {
            if self.last_peak_sample.elapsed() >= Duration::from_millis(300) {
                self.last_peak_sample = now;
                self.music_peak = self.audio.borrow().peak().clamp(0.0, 1.0).sqrt();
            }
            self.music_peak
        } else {
            0.0
        };
        self.music_level = lerp(self.music_level, level, (dt * 9.0).min(1.0));
        self.render();
    }

    // ---------------- отрисовка ----------------

    /// Текущая форма (физические px) с учётом сжатия при нажатии.
    fn shape(&self) -> Shape {
        let k = self.squeeze.value;
        let floating = self.cfg.style.floating();
        let ss = if floating { 0.0 } else { (self.ss.value * k).max(0.0) };
        let w = (self.sw.value * k - 2.0 * ss).max(2.0);
        let h = (self.sh.value * k).max(0.0);
        let mut r = (self.sr.value * k).min(h).max(0.0);
        if floating {
            r = r.min(h / 2.0);
        }
        Shape { cx: self.g.w as f32 / 2.0, w, h, r, ss, gap: self.sgap.value.max(0.0), floating }
    }

    fn render(&mut self) {
        self.draw_frame();
        self.g.present();
    }

    /// Нарисовать кадр в задний буфер (без Present: превью читает буфер до показа).
    fn draw_frame(&mut self) {
        self.g.clear();
        let Shape { cx, w, h, r, ss, gap, floating } = self.shape();
        let sweep = self.intro_t.map(|t| {
            let k = (t.elapsed().as_secs_f32() / 0.9).clamp(0.0, 1.0);
            let e = k * k * (3.0 - 2.0 * k);
            -1.2 + 2.4 * e
        });
        if h > 0.3 {
            if let Some(gl) = &self.glass {
                // прилегающая чёлка: верх тела уходит за край экрана на радиус (сверху углы прямые);
                // пилюля: тело целиком ниже края, скруглено со всех сторон
                let (center, half) = if floating { ([cx, gap + h / 2.0], [w / 2.0, h / 2.0]) } else { ([cx, (h - r) / 2.0], [w / 2.0, (h + r) / 2.0]) };
                let p = Params {
                    view_size: [self.g.w as f32, self.g.h as f32],
                    shape_center: center,
                    shape_half: half,
                    radius: r,
                    glass: self.glassy.value.clamp(0.0, 1.0),
                    time: self.t0.elapsed().as_secs_f32(),
                    dpi: self.s,
                    shadow: self.shadow.value.clamp(0.0, 1.0),
                    sweep: sweep.unwrap_or(9.0),
                    tint: [if floating { 1.0 } else { 0.0 }, 0.0, 0.0, 0.0],
                    mouse: [self.mouse.0, self.mouse.1],
                    hover: self.hover_k.value,
                    shoulder: ss,
                };
                gl.draw(&self.g, &p);
            }
        }
        unsafe {
            let d = self.g.d2d.clone();
            d.BeginDraw();
            d.SetTransform(&Matrix3x2::identity());
            let rr = if floating {
                D2D1_ROUNDED_RECT { rect: rect(cx - w / 2.0, gap, cx + w / 2.0, gap + h), radiusX: r, radiusY: r }
            } else {
                D2D1_ROUNDED_RECT { rect: rect(cx - w / 2.0, -r - 1.0, cx + w / 2.0, h), radiusX: r, radiusY: r }
            };
            if self.glass.is_none() && h > 0.3 {
                self.brush.SetColor(&color(0.0, 0.0, 0.0, 1.0));
                d.FillRoundedRectangle(&rr, &self.brush);
            }
            self.draw_bubble();
            let a = self.content.value.clamp(0.0, 1.0);
            self.buttons.clear();
            self.music_session = None;
            let sq = self.squeeze.value.max(0.5);
            // содержимое рисуется в размерах без сжатия, сжатие делает общий масштаб
            let (w0, h0) = (w / sq, h / sq);
            let closed_ok = h0 > 16.0 * self.s;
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
                let k = (0.94 + 0.06 * a) * sq;
                let tx = cx * (1.0 - k);
                d.SetTransform(&Matrix3x2 { m11: k, m12: 0.0, m21: 0.0, m22: k, m31: tx, m32: gap });
                match (self.shown.view, self.shown.open) {
                    (View::Intro, _) => self.draw_intro(cx, w0, h0, a),
                    (View::Idle, true) => self.draw_idle_open(cx, w0, h0, a),
                    (View::Music, true) => self.draw_music_open(cx, w0, h0, a),
                    (View::Call, _) => self.draw_call(cx, w0, h0, a),
                    (View::Claude, _) => self.draw_claude(cx, w0, h0, a),
                    (View::Music, false) if self.shown.summary => self.draw_music_summary(cx, w0, h0, a),
                    (View::Music, false) if closed_ok => self.draw_music_wings(cx, w0, h0, a),
                    (View::Volume, _) => self.draw_volume(cx, w0, h0, a),
                    _ => {}
                }
                // Клики приходят в физических координатах окна, как и нарисованные кнопки.
                for b in &mut self.buttons {
                    let rc = b.rc;
                    b.rc = rect(rc.left * k + tx, rc.top * k + gap, rc.right * k + tx, rc.bottom * k + gap);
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
        let hot = if self.hover { self.button_at(self.mouse.0, self.mouse.1) } else { None };
        for (i, spring) in self.btn_hot.iter_mut().enumerate() {
            spring.set(if hot == Some(i) { 1.0 } else { 0.0 });
        }
    }

    /// Кружок второй активности сбоку от чёлки: чёрный, как сама чёлка, внутри значок.
    fn draw_bubble(&mut self) {
        let v = self.bubble.value;
        let Some(kind) = self.bubble_kind else { return };
        if v < 0.01 {
            return;
        }
        let s = self.s;
        let (bx, by, rad0) = self.bubble_geo(self.sw.value * self.squeeze.value);
        let rad = rad0 * v.max(0.0) * self.bubble_press.value;
        if rad < 0.5 {
            return;
        }
        let d = self.g.d2d.clone();
        unsafe {
            let e = D2D1_ELLIPSE { point: windows_numerics::Vector2 { x: bx, y: by }, radiusX: rad, radiusY: rad };
            self.brush.SetColor(&color(0.0, 0.0, 0.0, 1.0));
            d.FillEllipse(&e, &self.brush);
            self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.07));
            d.DrawEllipse(&e, &self.brush, 1.0 * s, None);
        }
        let ca = smooth(0.35, 1.0, v.clamp(0.0, 1.0));
        let k = rad / rad0;
        match kind {
            Live::Call => {
                let g = 8.0 * s * k;
                let rc = rect(bx - g, by - g, bx + g, by + g);
                self.draw_call_icon(rc, ca);
            }
            Live::Music => {
                let rr = (rad - 4.0 * s * k).max(1.0);
                self.draw_cover(rect(bx - rr, by - rr, bx + rr, by + rr), rr, ca);
            }
            Live::Claude => {
                let g = 9.0 * s * k;
                self.draw_claude_mark(rect(bx - g, by - g, bx + g, by + g), ca);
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

    fn draw_music_wings(&mut self, cx: f32, w: f32, h: f32, a: f32) {
        let s = self.s;
        let l = cx - w / 2.0;
        let r = cx + w / 2.0;
        let side = 18.0 * s;
        let cy = h / 2.0;
        self.draw_cover(rect(l + 8.0 * s, cy - side / 2.0, l + 8.0 * s + side, cy + side / 2.0), 4.0 * s, Self::stagger(a, 0));
        let wave = rect(r - 8.0 * s - side, cy - side / 2.0, r - 8.0 * s, cy + side / 2.0);
        let alpha = (0.6 + 0.4 * self.music_level) * Self::stagger(a, 1);
        self.text("\u{F61F}", &self.fonts.icon, wave, color(1.0, 1.0, 1.0, alpha), DWRITE_TEXT_ALIGNMENT_CENTER);
    }

    fn draw_music_summary(&mut self, cx: f32, w: f32, h: f32, a: f32) {
        let s = self.s;
        let (l, r) = (cx - w / 2.0, cx + w / 2.0);
        let cy = h / 2.0;
        let icon = rect(l + 8.0 * s, cy - 9.0 * s, l + 26.0 * s, cy + 9.0 * s);
        let label = {
            let m = self.media.state.lock().unwrap();
            m.display_title().to_owned()
        };
        self.draw_cover(icon, 4.0 * s, a);
        self.text(&label, &self.fonts.summary, rect(l + 34.0 * s, 0.0, r - 10.0 * s, h),
            color(1.0, 1.0, 1.0, 0.9 * a), DWRITE_TEXT_ALIGNMENT_LEADING);
    }

    /// Компактная музыка как в Dynamic Island: обложка 50 слева, название и исполнитель рядом,
    /// под ними прогресс со временем, внизу ряд из трёх кнопок по центру. Высота 120 (без прогресса 98).
    fn draw_music_open(&mut self, cx: f32, w: f32, h: f32, a: f32) {
        let s = self.s;
        let m = self.media.state.lock().unwrap().clone();
        let l = cx - w / 2.0;
        let r = cx + w / 2.0;
        let _ = h;
        let pad = 13.0 * s;
        let top = 10.0 * s;
        let cov = 50.0 * s;
        self.draw_cover(rect(l + pad, top, l + pad + cov, top + cov), 10.0 * s, Self::stagger(a, 0));
        let tx = l + pad + cov + 11.0 * s;
        self.text(m.display_title(), &self.fonts.title, rect(tx, top + 5.0 * s, r - pad, top + 25.0 * s), color(1.0, 1.0, 1.0, Self::stagger(a, 1)), DWRITE_TEXT_ALIGNMENT_LEADING);
        self.text(&m.artist, &self.fonts.sub, rect(tx, top + 25.0 * s, r - pad, top + 43.0 * s), color(1.0, 1.0, 1.0, 0.6 * Self::stagger(a, 2)), DWRITE_TEXT_ALIGNMENT_LEADING);
        // прогресс со временем по краям (длительность неизвестна у вкладки браузера: строки нет)
        let has_progress = m.duration > 1.0;
        let py = top + cov + 12.0 * s;
        if has_progress {
            let pa = Self::stagger(a, 3);
            let (pl, pr) = (l + pad + 36.0 * s, r - pad - 36.0 * s);
            let frac = (m.position_now() / m.duration).clamp(0.0, 1.0) as f32;
            unsafe {
                self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.18 * pa));
                let track = D2D1_ROUNDED_RECT { rect: rect(pl, py - 1.5 * s, pr, py + 1.5 * s), radiusX: 1.5 * s, radiusY: 1.5 * s };
                self.g.d2d.FillRoundedRectangle(&track, &self.brush);
                if frac > 0.0 {
                    self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.95 * pa));
                    let fill = D2D1_ROUNDED_RECT { rect: rect(pl, py - 1.5 * s, pl + (pr - pl) * frac, py + 1.5 * s), radiusX: 1.5 * s, radiusY: 1.5 * s };
                    self.g.d2d.FillRoundedRectangle(&fill, &self.brush);
                }
            }
            let fmt = |x: f64| format!("{}:{:02}", (x.max(0.0) as i64) / 60, (x.max(0.0) as i64) % 60);
            self.text(&fmt(m.position_now()), &self.fonts.small, rect(l + pad, py - 8.0 * s, pl - 5.0 * s, py + 8.0 * s), color(1.0, 1.0, 1.0, 0.5 * pa), DWRITE_TEXT_ALIGNMENT_LEADING);
            self.text(&format!("-{}", fmt(m.duration - m.position_now())), &self.fonts.small, rect(pr + 5.0 * s, py - 8.0 * s, r - pad, py + 8.0 * s), color(1.0, 1.0, 1.0, 0.5 * pa), DWRITE_TEXT_ALIGNMENT_TRAILING);
        }
        // ряд кнопок по центру
        let ba = Self::stagger(a, 4);
        let by = if has_progress { py + 24.0 * s } else { top + cov + 14.0 * s };
        self.music_session = m.session;
        if m.fallback {
            self.text("Управление доступно в плеере", &self.fonts.small, rect(l + pad, by - 9.0 * s, r - pad, by + 9.0 * s), color(1.0, 1.0, 1.0, 0.62 * ba), DWRITE_TEXT_ALIGNMENT_CENTER);
            return;
        }
        let bw = 30.0 * s;
        let step = 52.0 * s;
        let items: [(&str, u8); 3] = [("\u{E892}", B_PREV), (if m.playing { "\u{E769}" } else { "\u{E768}" }, B_TOGGLE), ("\u{E893}", B_NEXT)];
        for (i, (glyph, cmd)) in items.iter().enumerate() {
            let bx = cx + step * (i as f32 - 1.0);
            let k = self.press[i].value;
            let half = bw / 2.0 * k;
            let hot = self.btn_hot[i].value;
            self.draw_glass_button(bx, by, half + 3.0 * s * k, hot, 0.0, ba);
            let f = if *cmd == B_TOGGLE { &self.fonts.icon_big } else { &self.fonts.icon_mid };
            self.text(glyph, f, rect(bx - half, by - half, bx + half, by + half), color(1.0, 1.0, 1.0, (0.85 + 0.15 * hot) * ba), DWRITE_TEXT_ALIGNMENT_CENTER);
            self.buttons.push(Btn { rc: rect(bx - step / 2.0, by - bw / 2.0 - 3.0 * s, bx + step / 2.0, by + bw / 2.0 + 3.0 * s), cmd: *cmd });
        }
    }

    fn draw_glass_button(&self, x: f32, y: f32, r: f32, hot: f32, muted: f32, a: f32) {
        use windows_numerics::Vector2;
        let d = &self.g.d2d;
        let ellipse = D2D1_ELLIPSE { point: Vector2 { x, y }, radiusX: r, radiusY: r };
        unsafe {
            self.brush.SetColor(&color(0.84 + 0.12 * muted, 0.89 - 0.54 * muted, 0.97 - 0.64 * muted, (0.12 + 0.08 * hot + 0.06 * muted) * a));
            d.FillEllipse(&ellipse, &self.brush);
            if let Some(glint) = &self.button_glint {
                glint.SetStartPoint(Vector2 { x, y: y - r });
                glint.SetEndPoint(Vector2 { x, y: y + r });
                glint.SetOpacity((0.78 + 0.22 * hot) * a);
                d.FillEllipse(&ellipse, glint);
            }
            self.brush.SetColor(&color(0.94, 0.97, 1.0, (0.19 + 0.11 * hot) * a));
            d.DrawEllipse(&ellipse, &self.brush, (0.7 * self.s).max(1.0), None);
        }
    }

    fn draw_mute_icon(&self, glyph: &str, rc: D2D_RECT_F, c: D2D1_COLOR_F, slash: f32, pulse: f32) {
        use windows_numerics::Vector2;
        self.text(glyph, &self.fonts.icon, rc, c, DWRITE_TEXT_ALIGNMENT_CENTER);
        let x = (rc.left + rc.right) / 2.0;
        let y = (rc.top + rc.bottom) / 2.0;
        let span = (rc.right - rc.left) * 0.37;
        unsafe {
            if slash > 0.01 {
                let start = Vector2 { x: x - span, y: y + span };
                let end = Vector2 { x: lerp(start.x, x + span, slash), y: lerp(start.y, y - span, slash) };
                self.brush.SetColor(&color(0.0, 0.0, 0.0, 0.72 * c.a));
                self.g.d2d.DrawLine(start, end, &self.brush, 3.1 * self.s, None);
                self.brush.SetColor(&color(RED.0, RED.1, RED.2, c.a));
                self.g.d2d.DrawLine(start, end, &self.brush, 1.6 * self.s, None);
            }
            if pulse > 0.01 {
                let r = span * (1.2 + 0.7 * pulse);
                let ring = D2D1_ELLIPSE { point: Vector2 { x, y }, radiusX: r, radiusY: r };
                self.brush.SetColor(&color(RED.0, RED.1, RED.2, 0.38 * pulse * c.a));
                self.g.d2d.DrawEllipse(&ring, &self.brush, self.s, None);
            }
        }
    }

    fn draw_call_icon(&self, rc: D2D_RECT_F, a: f32) {
        let Some(muted) = self.call.as_ref().and_then(CallInfo::effective_mic_muted) else {
            self.text("\u{E720}", &self.fonts.icon, rc, color(0.68, 0.68, 0.68, a), DWRITE_TEXT_ALIGNMENT_CENTER);
            return;
        };
        let (slash, pulse) = mute_visual(muted, self.mic_transition, Instant::now());
        let mic = smooth(0.0, 0.45, slash);
        if mic < 0.99 {
            self.text("\u{E717}", &self.fonts.icon, rc, color(GREEN.0, GREEN.1, GREEN.2, a * (1.0 - mic)), DWRITE_TEXT_ALIGNMENT_CENTER);
        }
        if mic > 0.01 {
            self.draw_mute_icon("\u{E720}", rc, color(RED.0, RED.1, RED.2, a * mic), slash, pulse);
        }
    }

    fn draw_call(&mut self, cx: f32, w: f32, h: f32, a: f32) {
        // Компактный звонок: форма средней ступени (в полном экране и в тонком стиле свёрнутая чёлка
        // слишком мала для значков, поэтому берём форму сводки, она не бывает мини).
        let closed = target_geo(GeoIn { view: View::Call, ..self.geo_in(Stage::Summary, false) });
        let ch = closed.h * self.s;
        let progress = (h - ch) / (CALL_OPEN_H * self.s - ch);
        let compact = a * (1.0 - smooth(0.06, 0.52, progress));
        if ch > 16.0 * self.s && h > 16.0 * self.s && compact > 0.01 {
            // Крылья остаются в компактных позициях, пока форма раскрывается.
            let cw = (closed.w - 2.0 * closed.sh) * self.s;
            self.draw_call_wings(cx, w.min(cw), h.min(ch), compact);
        }
        let card = a * smooth(0.20, 1.0, progress);
        if card > 0.01 && (self.view == View::Call || self.shown.open) {
            self.draw_call_open(cx, w, card);
        }
    }

    /// Свёрнутый звонок: состояние микрофона и звука слева, длительность справа.
    fn draw_call_wings(&self, cx: f32, w: f32, h: f32, a: f32) {
        let Some(c) = &self.call else { return };
        let s = self.s;
        let l = cx - w / 2.0;
        let r = cx + w / 2.0;
        let cy = h / 2.0;
        let side = 18.0 * s;
        let a0 = Self::stagger(a, 0);
        let rc = rect(l + 8.0 * s, cy - side / 2.0, l + 8.0 * s + side, cy + side / 2.0);
        self.draw_call_icon(rc, a0);
        let (out, pulse) = mute_visual(c.out_muted, self.out_transition, Instant::now());
        if out > 0.01 {
            let rc = rect(rc.left + 22.0 * s, rc.top, rc.right + 22.0 * s, rc.bottom);
            self.draw_mute_icon("\u{E7F6}", rc, color(RED.0, RED.1, RED.2, a0 * smooth(0.0, 0.45, out)), out, pulse);
        }
        self.text(&c.duration_text(), &self.fonts.sub, rect(r - 80.0 * s, 0.0, r - 10.0 * s, h), color(GREEN.0, GREEN.1, GREEN.2, Self::stagger(a, 1)), DWRITE_TEXT_ALIGNMENT_TRAILING);
    }

    /// Раскрытый звонок: длительность, состояние микрофона и действия звонка.
    fn draw_call_open(&mut self, cx: f32, w: f32, a: f32) {
        let Some(c) = &self.call else { return };
        let s = self.s;
        let l = cx - w / 2.0;
        let r = cx + w / 2.0;
        let pad = 14.0 * s;
        let top = 10.0 * s;
        let av = 38.0 * s;
        // значок звонка
        let a0 = Self::stagger(a, 0);
        unsafe {
            self.brush.SetColor(&color(GREEN.0, GREEN.1, GREEN.2, a0));
            let e = D2D1_ELLIPSE { point: windows_numerics::Vector2 { x: l + pad + av / 2.0, y: top + av / 2.0 }, radiusX: av / 2.0, radiusY: av / 2.0 };
            self.g.d2d.FillEllipse(&e, &self.brush);
        }
        self.text("\u{E717}", &self.fonts.icon_mid, rect(l + pad, top, l + pad + av, top + av), color(1.0, 1.0, 1.0, a0), DWRITE_TEXT_ALIGNMENT_CENTER);
        let tx = l + pad + av + 11.0 * s;
        self.text("Звонок", &self.fonts.title, rect(tx, top + 1.0 * s, r - pad - 60.0 * s, top + 20.0 * s), color(1.0, 1.0, 1.0, Self::stagger(a, 1)), DWRITE_TEXT_ALIGNMENT_LEADING);
        let now = Instant::now();
        let muted = c.effective_mic_muted();
        let (mic, mic_pulse) = muted.map_or((0.0, 0.0), |muted| mute_visual(muted, self.mic_transition, now));
        let (out, out_pulse) = mute_visual(c.out_muted, self.out_transition, now);
        let can_toggle_out = self.can_toggle_call_out(c);
        let mic_needs_hotkey = c.is_discord() && !c.discord.deafened && !c.can_use_discord(DiscordAction::Mic, self.cfg.mic);
        let show_mic_hint = self.mic_hint || self.btn_hot[0].target > 0.5;
        let out_tip = if c.out_muted { "Включить звук звонка" } else { "Выключить звук звонка" };
        let sub = if can_toggle_out && self.btn_hot[1].target > 0.5 && self.btn_hot[1].value > 0.8 {
            out_tip
        } else if show_mic_hint && c.discord.deafened {
            "Сначала включите звук звонка"
        } else if show_mic_hint && mic_needs_hotkey {
            "Задайте сочетание микрофона"
        } else if c.discord.deafened {
            "Звук и микрофон выключены"
        } else if muted == Some(true) {
            "Микрофон выключен"
        } else if muted.is_none() {
            "Состояние микрофона неизвестно"
        } else {
            ""
        };
        if !sub.is_empty() {
            self.text(sub, &self.fonts.sub, rect(tx, top + 20.0 * s, r - pad, top + 38.0 * s), color(1.0, 1.0, 1.0, 0.6 * Self::stagger(a, 2)), DWRITE_TEXT_ALIGNMENT_LEADING);
        }
        self.text(&c.duration_text(), &self.fonts.title, rect(r - pad - 70.0 * s, top, r - pad, top + av), color(GREEN.0, GREEN.1, GREEN.2, Self::stagger(a, 1)), DWRITE_TEXT_ALIGNMENT_TRAILING);
        let mic_label = if c.discord.deafened {
            "Микрофон выкл."
        } else if mic_needs_hotkey || muted.is_none() {
            "Микрофон"
        } else if muted == Some(true) {
            "Вкл. микрофон"
        } else {
            "Выкл. микрофон"
        };
        let mut items = vec![(B_MIC, "\u{E720}", mic_label, mic, mic_pulse, false)];
        if can_toggle_out || c.is_discord() || c.out_muted {
            items.push((B_OUT, "\u{E7F6}", if c.out_muted { "Слышать" } else { "Не слышать" }, out, out_pulse, !can_toggle_out));
        }
        items.push((B_OPEN, "\u{E8A7}", "Окно звонка", 0.0, 0.0, false));
        let ba = Self::stagger(a, 3);
        let d = 34.0 * s;
        let step = 86.0 * s;
        let by = top + av + 10.0 * s + d / 2.0;
        let x0 = cx - step * (items.len() as f32 - 1.0) / 2.0;
        for (i, &(cmd, glyph, label, slash, pulse, dim)) in items.iter().enumerate() {
            let bx = x0 + step * i as f32;
            let k = if dim { 1.0 } else { self.press[i].value };
            let hot = if dim { 0.0 } else { self.btn_hot[i].value };
            let rad = d / 2.0 * k;
            self.draw_glass_button(bx, by, rad, hot, slash, ba);
            let fg = color(1.0, lerp(1.0, 0.6, slash), lerp(1.0, 0.57, slash), ba);
            let g = 9.0 * s * k;
            let grc = rect(bx - g, by - g, bx + g, by + g);
            if cmd == B_MIC || cmd == B_OUT {
                self.draw_mute_icon(glyph, grc, fg, slash, pulse);
            } else {
                self.text(glyph, &self.fonts.icon, rect(bx - rad, by - rad, bx + rad, by + rad), fg, DWRITE_TEXT_ALIGNMENT_CENTER);
            }
            self.text(label, &self.fonts.small, rect(bx - step / 2.0, by + d / 2.0 + 1.0 * s, bx + step / 2.0, by + d / 2.0 + 15.0 * s), color(1.0, 1.0, 1.0, 0.62 * ba), DWRITE_TEXT_ALIGNMENT_CENTER);
            if ba > 0.01 {
                self.buttons.push(Btn { rc: rect(bx - step / 2.0 + 4.0 * s, by - d / 2.0 - 2.0 * s, bx + step / 2.0 - 4.0 * s, by + d / 2.0 + 15.0 * s), cmd });
            }
        }
    }

    /// Provider badge. Official OpenCode asset, fallback neutral lettermarks for restricted logos.
    fn draw_claude_mark(&self, rc: D2D_RECT_F, a: f32) {
        let Some(c) = &self.claude else { return };
        let col = c.provider.accent();
        // Runtime registered Windows app icon; no copied trademark files or network requests.
        if let Some(ic)=agentstatus::icon(c.provider) {
            let props=D2D1_BITMAP_PROPERTIES1 {
                pixelFormat:D2D1_PIXEL_FORMAT{format:DXGI_FORMAT_B8G8R8A8_UNORM,alphaMode:D2D1_ALPHA_MODE_PREMULTIPLIED},
                dpiX:96.0,dpiY:96.0,bitmapOptions:D2D1_BITMAP_OPTIONS_NONE,colorContext:std::mem::ManuallyDrop::new(None),
            };
            unsafe {
                if let Ok(bmp)=self.g.d2d.CreateBitmap(D2D_SIZE_U{width:ic.w,height:ic.h},Some(ic.pixels.as_ptr() as *const _),ic.w*4,&props){
                    let side=(rc.right-rc.left).min(rc.bottom-rc.top)*0.82;
                    let x=(rc.left+rc.right-side)*0.5; let y=(rc.top+rc.bottom-side)*0.5;
                    self.g.d2d.DrawBitmap(&bmp,Some(&rect(x,y,x+side,y+side)),a,D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC,None,None);
                    return;
                }
            }
        }
        let k=if c.working {1.0}else{0.7};
        self.text(c.provider.glyph(), &self.fonts.sub, rc, color(col.0,col.1,col.2,a*k), DWRITE_TEXT_ALIGNMENT_CENTER);
    }

    fn draw_claude(&mut self, cx: f32, w: f32, h: f32, a: f32) {
        // как у звонка: компактный вид по форме средней ступени, раскрытый проявляется с ростом высоты
        let closed = target_geo(GeoIn { view: View::Claude, ..self.geo_in(Stage::Summary, false) });
        let ch = closed.h * self.s;
        let progress = ((h - ch) / (CLAUDE_OPEN_H * self.s - ch)).clamp(0.0, 1.0);
        let compact = a * (1.0 - smooth(0.06, 0.52, progress));
        if ch > 16.0 * self.s && h > 16.0 * self.s && compact > 0.01 {
            let cw = (closed.w - 2.0 * closed.sh) * self.s;
            self.draw_claude_wings(cx, w.min(cw), h.min(ch), compact);
        }
        let card = a * smooth(0.20, 1.0, progress);
        if card > 0.01 && (self.view == View::Claude || self.shown.open) {
            self.draw_claude_open(cx, w, card);
        }
    }

    /// Свёрнутый Claude: звёздочка и «Claude» слева, таймер справа.
    fn draw_claude_wings(&self, cx: f32, w: f32, h: f32, a: f32) {
        let Some(c) = &self.claude else { return };
        let s = self.s;
        let l = cx - w / 2.0;
        let r = cx + w / 2.0;
        let cy = h / 2.0;
        let side = 18.0 * s;
        let a0 = Self::stagger(a, 0);
        self.draw_claude_mark(rect(l + 8.0 * s, cy - side / 2.0, l + 8.0 * s + side, cy + side / 2.0), a0);
        // The compact status is the task itself, not just the provider name.
        // Leave the timer untouched; the expanded view always has the full provider and detail.
        let mut label=if c.working {c.action.clone()}else{c.provider.name().to_string()};
        if c.total>1 {label=format!("{} · {}",c.total,label);}
        let max_chars=((w/s-110.0)/7.0).floor().clamp(7.0,32.0) as usize;
        if label.chars().count()>max_chars {label=label.chars().take(max_chars-1).collect::<String>()+"…";}
        self.text(&label, &self.fonts.sub, rect(l + 30.0 * s, 0.0, r - 80.0 * s, h), color(1.0, 1.0, 1.0, 0.85 * a0), DWRITE_TEXT_ALIGNMENT_LEADING);
        let (txt, col) = if c.working { (calls::fmt_duration(c.elapsed_secs()), c.provider.accent()) } else { ("Готово".to_string(), GREEN) };
        self.text(&txt, &self.fonts.sub, rect(r - 80.0 * s, 0.0, r - 10.0 * s, h), color(col.0, col.1, col.2, Self::stagger(a, 1)), DWRITE_TEXT_ALIGNMENT_TRAILING);
    }

    /// Раскрытый Claude: таймер, текущее действие и число параллельных сессий.
    fn draw_claude_open(&mut self, cx: f32, w: f32, a: f32) {
        let Some(c) = self.claude.clone() else { return };
        let s = self.s;
        let l = cx - w / 2.0;
        let r = cx + w / 2.0;
        let pad = 14.0 * s;
        let top = 10.0 * s;
        let av = 38.0 * s;
        let a0 = Self::stagger(a, 0);
        let accent=c.provider.accent();
        if c.provider != Provider::OpenCode && agentstatus::icon(c.provider).is_none() { unsafe {
            self.brush.SetColor(&color(accent.0, accent.1, accent.2, 0.22 * a0));
            let e = D2D1_ELLIPSE { point: windows_numerics::Vector2 { x: l + pad + av / 2.0, y: top + av / 2.0 }, radiusX: av / 2.0, radiusY: av / 2.0 };
            self.g.d2d.FillEllipse(&e, &self.brush);
        } }
        self.draw_claude_mark(rect(l + pad, top, l + pad + av, top + av), a0);
        let tx = l + pad + av + 11.0 * s;
        let title = if c.total>1 {format!("{} · {}",c.provider.name(),c.total)}else{c.provider.name().to_string()};
        self.text(&title, &self.fonts.title, rect(tx, top + 1.0 * s, r - pad - 70.0 * s, top + 20.0 * s), color(1.0, 1.0, 1.0, Self::stagger(a, 1)), DWRITE_TEXT_ALIGNMENT_LEADING);
        let sub = if c.working { c.action.clone() } else { format!("Готово за {}", calls::fmt_duration(c.elapsed_secs())) };
        self.text(&sub, &self.fonts.sub, rect(tx, top + 20.0 * s, r - pad, top + 38.0 * s), color(1.0, 1.0, 1.0, 0.6 * Self::stagger(a, 2)), DWRITE_TEXT_ALIGNMENT_LEADING);
        let (txt, col) = if c.working { (calls::fmt_duration(c.elapsed_secs()), accent) } else { ("\u{2713}".to_string(), GREEN) };
        self.text(&txt, &self.fonts.title, rect(r - pad - 70.0 * s, top, r - pad, top + 20.0 * s), color(col.0, col.1, col.2, Self::stagger(a, 1)), DWRITE_TEXT_ALIGNMENT_TRAILING);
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
        self.shape().contains(x, y, self.glass.is_some())
    }

    fn point_in_bubble(&self, x: f32, y: f32) -> bool {
        if self.bubble.target < 0.5 || self.bubble_kind.is_none() {
            return false;
        }
        let (bx, by, rad) = self.bubble_geo(self.sw.value * self.squeeze.value);
        let rad = rad * self.bubble.value.max(0.0) * self.bubble_press.value;
        let (dx, dy) = (x - bx, y - by);
        rad >= 0.5 && dx.hypot(dy) <= rad + HIT_MARGIN
    }

    fn button_at(&self, x: f32, y: f32) -> Option<usize> {
        if !self.face.open || self.shown != self.face || !self.point_in_shape(x, y) {
            return None;
        }
        self.buttons.iter().position(|b| x >= b.rc.left && x <= b.rc.right && y >= b.rc.top && y <= b.rc.bottom)
    }

    fn track_mouse_leave(&self) {
        let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: self.hwnd, dwHoverTime: 0 };
        unsafe {
            let _ = TrackMouseEvent(&mut tme);
        }
    }

    /// Нажатие кнопки в раскрытой карточке.
    fn button_cmd(&mut self, cmd: u8, _ev: &mut Vec<Ev>) {
        match cmd {
            B_PREV => self.media.send(self.music_session.as_ref(), Cmd::Prev),
            B_TOGGLE => self.media.send(self.music_session.as_ref(), Cmd::Toggle),
            B_NEXT => self.media.send(self.music_session.as_ref(), Cmd::Next),
            B_MIC => self.toggle_call_mic(),
            B_OUT => self.toggle_call_out(),
            B_OPEN => self.open_call(),
            _ => {}
        }
    }

    /// Переключить микрофон звонка. Настройки отсюда никогда не открываются.
    fn toggle_call_mic(&mut self) {
        let Some(call) = &self.call else { return };
        self.mic_hint = false;
        if call.is_discord() && call.can_use_discord(DiscordAction::Mic, self.cfg.mic) {
            calls::command(calls::Cmd::Discord(call.exe.clone(), call.since, DiscordAction::Mic, self.cfg.mic));
        } else if call.is_discord() && call.discord.deafened {
            // при выключенном звуке Discord сам держит микрофон выключенным: только подсказка
            self.mic_hint = true;
            self.need_frame = true;
        } else {
            // Telegram и Discord без сочетания: заглушить захват звука приложения
            calls::command(calls::Cmd::ToggleMic(call.since));
        }
    }

    fn can_toggle_call_out(&self, call: &CallInfo) -> bool {
        if call.is_discord() {
            call.can_use_discord(DiscordAction::Out, self.cfg.out)
        } else {
            call.can_toggle_out()
        }
    }

    fn toggle_call_out(&self) {
        let Some(call) = &self.call else { return };
        if call.is_discord() {
            calls::toggle_discord_out(call);
        } else if call.can_toggle_out() {
            calls::command(calls::Cmd::ToggleOut(call.since));
        }
    }

    fn open_call(&self) {
        if let Some(c) = &self.call {
            let shape = self.shape();
            let x = self.screen_cx();
            let y = self.wy + shape.gap.round() as i32;
            let half = (18.0 * self.s).round() as i32;
            let h = (10.0 * self.s).round() as i32;
            defer(Act::OpenCall(c.clone(), RECT { left: x - half, top: y, right: x + half, bottom: y + h }));
        }
    }

    fn on_message(&mut self, msg: u32, wp: WPARAM, lp: LPARAM, ev: &mut Vec<Ev>) -> Option<LRESULT> {
        match msg {
            WM_NCHITTEST => {
                let x = lp.0 as i16 as i32 - self.wx;
                let y = (lp.0 >> 16) as i16 as i32 - self.wy;
                let inside = self.point_in_shape(x as f32, y as f32) || self.point_in_bubble(x as f32, y as f32);
                Some(LRESULT(if inside && !self.ghost { HTCLIENT as isize } else { HTTRANSPARENT as isize }))
            }
            WM_MOUSEACTIVATE => Some(LRESULT(MA_NOACTIVATE as isize)),
            WM_MOUSEMOVE => {
                let x = (lp.0 & 0xffff) as i16 as f32;
                let y = ((lp.0 >> 16) & 0xffff) as i16 as f32;
                if self.intro_step > 0 || self.exiting > 0 || self.ghost {
                    return Some(LRESULT(0));
                }
                let inside = self.point_in_shape(x, y);
                if !inside && !self.point_in_bubble(x, y) {
                    self.clear_hover();
                    return Some(LRESULT(0));
                }
                let pt = POINT { x: self.wx + x as i32, y: self.wy + y as i32 };
                if !self.hover && self.still_pt == Some(pt) {
                    // курсор не двигался: это чёлка выросла под ним (медиа, громкость, смена окна), не наведение
                    return Some(LRESULT(0));
                }
                self.still_pt = None;
                if !self.hover {
                    // курсор вошёл: свежая проверка, не лежит ли под закрытой чёлкой чужое окно
                    // (события окон ловят не всё, например развёртывание уже активного окна)
                    if inside && self.cfg.clickthrough && !self.fullscreen && self.stage == Stage::Rest {
                        self.cover = covered(&[(self.closed_screen_rect(), self.mon_rect())])[0];
                        self.sync_ghost();
                        if self.ghost {
                            self.ghost_cursor = None; // сюда попали из движения мыши, отсчёт можно начать
                            self.in_band = true;
                            self.retarget();
                            return Some(LRESULT(0));
                        }
                    }
                    if !self.popup_hover {
                        self.track_mouse_leave();
                    }
                }
                self.enter_hover(x, y);
                if !inside {
                    self.dwell_since = None;
                }
                self.need_frame = true;
                Some(LRESULT(0))
            }
            WM_MOUSELEAVE_ if self.popup_hover => Some(LRESULT(0)),
            WM_MOUSELEAVE_ => {
                if !self.ghost {
                    self.clear_hover();
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                let x = (lp.0 & 0xffff) as i16 as f32;
                let y = ((lp.0 >> 16) & 0xffff) as i16 as f32;
                if self.intro_step > 0 || self.exiting > 0 {
                    return Some(LRESULT(0));
                }
                self.dwell_since = None;
                if let Some(i) = self.button_at(x, y) {
                    self.pressed = Some((i, self.buttons[i].cmd));
                    tune(&mut self.press[i], 0.88, 0.18, 1.0);
                } else if self.point_in_bubble(x, y) {
                    self.bubble_pressed = true;
                    tune(&mut self.bubble_press, 0.86, 0.15, 1.0);
                } else if self.point_in_shape(x, y) {
                    // нажатие на чёлку: пружинное сжатие, действие при отпускании
                    self.body_pressed = true;
                    tune(&mut self.squeeze, 0.96, 0.15, 1.0);
                }
                self.need_frame = true;
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                let x = (lp.0 & 0xffff) as i16 as f32;
                let y = ((lp.0 >> 16) & 0xffff) as i16 as f32;
                if let Some((i, cmd)) = self.pressed.take() {
                    tune(&mut self.press[i], 1.0, 0.30, 0.55); // отпускание с отскоком
                    if self.button_at(x, y) == Some(i) && self.buttons[i].cmd == cmd {
                        self.button_cmd(cmd, ev);
                    }
                } else if self.bubble_pressed {
                    self.bubble_pressed = false;
                    tune(&mut self.bubble_press, 1.0, 0.32, 0.45);
                    if self.point_in_bubble(x, y) {
                        ev.push(Ev::Swap);
                    }
                } else if self.body_pressed {
                    self.body_pressed = false;
                    // отскок: перелёт за 1.0 и обратно
                    tune(&mut self.squeeze, 1.0, 0.38, 0.45);
                    if self.point_in_shape(x, y) && !self.stage.is_open() && self.intro_step == 0 && self.exiting == 0 {
                        // клик по свёрнутой чёлке: раскрыть сразу
                        self.stage = Stage::Open { clicked: true };
                        self.retarget();
                    }
                }
                self.need_frame = true;
                Some(LRESULT(0))
            }
            WM_CAPTURECHANGED => {
                self.release_press();
                Some(LRESULT(0))
            }
            WM_RBUTTONUP => {
                if self.exiting == 0 {
                    self.release_press();
                    self.show_menu();
                }
                Some(LRESULT(0))
            }
            WM_TIMER => {
                match wp.0 {
                    T_TRANSIENT => unsafe {
                        let _ = KillTimer(Some(self.hwnd), T_TRANSIENT);
                        self.transient_until = None;
                        self.retarget();
                    },
                    T_MICFLASH => unsafe {
                        let _ = KillTimer(Some(self.hwnd), T_MICFLASH);
                        self.mic_flash_until = None;
                        self.retarget();
                    },
                    T_PROGRESS | T_BARS => self.need_frame = true,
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
        let media = self.media.state.lock().unwrap().clone();
        self.menu_session = media.session;
        let item = |id: u32, text: &str, glyph: char| MenuItem { id, text: text.into(), glyph: Some(glyph), checked: false, danger: false, separator: false };
        let sep = || MenuItem { id: 0, text: String::new(), glyph: None, checked: false, danger: false, separator: true };
        let mut items = Vec::new();
        if self.menu_session.is_some() {
            items.push(if media.playing { item(MI_TOGGLE, "Пауза", '\u{E769}') } else { item(MI_TOGGLE, "Играть", '\u{E768}') });
            items.push(item(MI_NEXT, "Следующий трек", '\u{E893}'));
            items.push(sep());
        }
        if let Some(c) = &self.call {
            if !c.discord.deafened {
                let mic_label = if c.is_discord() && !c.discord.can_toggle_mic && self.cfg.mic.is_none() {
                    "Задать сочетание микрофона…"
                } else {
                    match c.effective_mic_muted() {
                        Some(true) => "Включить микрофон",
                        Some(false) => "Выключить микрофон",
                        None => "Переключить микрофон",
                    }
                };
                items.push(item(MI_MIC, mic_label, '\u{E720}'));
            }
            if self.can_toggle_call_out(c) {
                items.push(item(MI_OUT, if c.out_muted { "Включить звук звонка" } else { "Выключить звук звонка" }, '\u{E7F6}'));
            }
            items.push(item(MI_OPEN_CALL, "Открыть окно звонка", '\u{E8A7}'));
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
        let sh = self.shape();
        let x = wr.left + (self.g.w as i32) / 2;
        let y = wr.top + (sh.gap + sh.h).round() as i32 + (8.0 * self.s) as i32;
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
    popup_mouse_down: bool,
    tracked_buttons: u8,
    quitting: bool,
    quit_posted: bool,
    /// после смены устройства вывода громкость «меняется» сама: HUD не показываем
    vol_quiet_until: Option<Instant>,
    last_reconnect: Instant,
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
                    Ev::Menu(id) => self.menu_cmd(i, id),
                    Ev::Exit => self.begin_exit_all(),
                    Ev::Display => self.schedule_rebuild(),
                    Ev::Swap => self.swap(),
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
            WM_APP_MEDIA | WM_APP_CALL => {
                // смена трека или звонка меняет только содержимое; раскрывается чёлка лишь от человека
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
                defer(Act::SyncFullscreen);
                // пачку событий (смена окна, показ, скрытие) проверяем одним разом
                if !self.cover_armed {
                    self.cover_armed = true;
                    unsafe {
                        SetTimer(Some(self.hub), T_COVER, 120, None);
                    }
                }
                Some(LRESULT(0))
            }
            WM_APP_OPEN_SETTINGS => {
                if !self.quitting {defer(Act::OpenSettings(self.hinst));}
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
                        defer(Act::SyncFullscreen);
                        self.update_cover();
                        self.raise_notches();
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

    /// Клик по кружку: вторая активность становится главной (во всех чёлках).
    fn swap(&mut self) {
        ROT.with(|r| r.set(r.get().wrapping_add(1)));
        for n in self.notches.iter_mut() {
            n.retarget();
        }
    }

    fn on_volume(&mut self) {
        let v = self.audio.borrow().volume();
        // заметная смена громкости или звука: мелочь и изменения каналов HUD не вызывают
        let changed = self.last_vol.map(|(a, m)| (a - v.0).abs() > 0.004 || m != v.1).unwrap_or(true);
        self.last_vol = Some(v);
        let quiet = self.vol_quiet_until.map(|t| Instant::now() < t).unwrap_or(false);
        if changed && !quiet && !self.quitting && self.cfg.show_volume {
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

    fn update_fullscreen(&mut self, fullscreen: Option<RECT>) {
        for n in &mut self.notches {
            let full = fullscreen.is_some_and(|r| {
                r.left <= n.mon.left && r.top <= n.mon.top && r.right >= n.mon.right && r.bottom >= n.mon.bottom
            });
            n.set_fullscreen(full);
        }
    }

    fn housekeeping(&mut self) {
        defer(Act::SyncFullscreen);
        self.raise_notches();
        for n in &mut self.notches {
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
        // (не чаще раза в 15 с: в тихих местах трека пик тоже 0; после переподключения HUD молчит)
        if playing && self.audio.borrow().peak() == 0.0 && self.last_reconnect.elapsed() >= Duration::from_secs(15) {
            self.last_reconnect = Instant::now();
            self.vol_quiet_until = Some(Instant::now() + Duration::from_millis(1500));
            self.audio.borrow_mut().reconnect();
            self.last_vol = Some(self.audio.borrow().volume());
        }
    }

    fn raise_notches(&mut self) {
        for n in &mut self.notches {
            // Окно может оказаться под неподвижным курсором. Это не начало наведения.
            n.note_still();
            defer(Act::Topmost(n.hwnd));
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

    /// Единый снимок курсора и кнопок для всех мониторов.
    fn track(&mut self) {
        let mut p = POINT::default();
        if unsafe { GetCursorPos(&mut p) }.is_err() {
            return;
        }
        // курсор только что зашёл в полосу у призрачной чёлки: проверим, лежит ли под ней ещё окно
        let entered = self.notches.iter().any(|n| n.ghost && !n.in_band && rc_contains(&n.band_rect(), p));
        if entered {
            self.update_cover();
        }
        let buttons = mouse_buttons();
        let pressed = buttons & !std::mem::replace(&mut self.tracked_buttons, buttons) != 0;
        let now = Instant::now();
        for n in self.notches.iter_mut() {
            n.track_tick(p, buttons, pressed, now);
        }
    }

    /// Быстрый таймер действует во время наведения, показа карточки и рядом с призрачной чёлкой.
    fn update_timers(&mut self) {
        let live = |n: &Notch| n.exiting == 0;
        let need_fast = self
            .notches
            .iter()
            .any(|n| live(n) && (n.hover || n.stage != Stage::Rest || (n.ghost && n.in_band)));
        let need_slow = !need_fast && self.notches.iter().any(|n| live(n) && n.ghost);
        unsafe {
            if need_fast != self.fast_on {
                self.fast_on = need_fast;
                if need_fast {
                    self.tracked_buttons = mouse_buttons();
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
        calls::set_discord_hotkeys(new.mic, new.out, new.leave);
        crate::log(&format!("чёлка: настройки {new:?}"));
        if (new.size - old.size).abs() > 0.001 || new.all_screens != old.all_screens || new.clickthrough != old.clickthrough {
            // размер, число чёлок и стиль окна (WS_EX_LAYERED) меняются пересозданием окон
            defer(Act::Rebuild(true));
        }
        if new.calls != old.calls {
            calls::set_enabled(new.calls);
        }
        for n in self.notches.iter_mut() {
            n.cfg = new;
            if !new.show_volume && n.transient_until.is_some() {
                n.transient_until = None;
            }
            n.retarget();
        }
        self.update_cover();
    }

    fn menu_cmd(&mut self, notch: usize, id: u32) {
        let menu_session = self.notches[notch].menu_session.take();
        match id {
            MI_TOGGLE => self.media.send(menu_session.as_ref(), Cmd::Toggle),
            MI_NEXT => self.media.send(menu_session.as_ref(), Cmd::Next),
            MI_MIC => self.notches[notch].toggle_call_mic(),
            MI_OUT => self.notches[notch].toggle_call_out(),
            MI_OPEN_CALL => self.notches[notch].open_call(),
            MI_AUTOSTART => set_autostart(!autostart_enabled()),
            MI_RESTART => restart_self(),
            MI_EXIT => self.begin_exit_all(),
            MI_SETTINGS => defer(Act::OpenSettings(self.hinst)),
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
pub(crate) fn monitors() -> Vec<(isize, RECT, bool)> {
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
        no_dwm_decor(hwnd);
        match Notch::new(hwnd, p, cfg, media, audio, intro) {
            Ok(n) => Ok(n),
            Err(e) => {
                let _ = DestroyWindow(hwnd);
                Err(e)
            }
        }
    }
}

/// Никаких украшений DWM у окна чёлки: ни рамки цвета акцента, ни скругления, ни системного
/// фона (Mica/акрил). Окно рисует только DirectComposition, поэтому видна одна чёрная форма.
fn no_dwm_decor(hwnd: HWND) {
    unsafe {
        let none = DWMWA_COLOR_NONE;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, &none as *const u32 as *const c_void, 4);
        let pref = DWMWCP_DONOTROUND;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &pref as *const _ as *const c_void, std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32);
        let bd = DWMSBT_NONE;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_SYSTEMBACKDROP_TYPE, &bd as *const _ as *const c_void, std::mem::size_of::<DWM_SYSTEMBACKDROP_TYPE>() as u32);
        let nc = DWMNCRP_DISABLED;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_NCRENDERING_POLICY, &nc as *const _ as *const c_void, std::mem::size_of::<DWMNCRENDERINGPOLICY>() as u32);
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

unsafe extern "system" fn on_winevent(_hook: HWINEVENTHOOK, event: u32, h: HWND, id_object: i32, id_child: i32, _thread: u32, _time: u32) {
    if id_object != OBJID_WINDOW.0 || id_child != CHILDID_SELF as i32 || h.0.is_null() {
        return;
    }
    if GetAncestor(h, GA_ROOT) != h {
        return;
    }
    if matches!(event, EVENT_OBJECT_LOCATIONCHANGE | EVENT_OBJECT_NAMECHANGE)
        && h != GetAncestor(GetForegroundWindow(), GA_ROOT)
        && GetWindowLongW(h, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 == 0
    {
        return;
    }
    let hub = HUB.load(Ordering::Acquire);
    if hub != 0 && !EV_PENDING.swap(true, Ordering::AcqRel)
        && PostMessageW(Some(HWND(hub as *mut c_void)), WM_APP_WINEV, WPARAM(0), LPARAM(0)).is_err()
    {
        EV_PENDING.store(false, Ordering::Release);
    }
}

/// События окон, после которых может поменяться верхний край экрана.
/// Геометрию и заголовок отслеживаем у активного окна и окон поверх остальных.
fn install_hooks() -> Vec<HWINEVENTHOOK> {
    let ranges = [
        (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
        (EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZEEND),
        (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
        (EVENT_OBJECT_SHOW, EVENT_OBJECT_HIDE),
        (EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE),
        (EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_NAMECHANGE),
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

/// Половина зоны строки меню в физических пикселях, включая зазор вокруг закрытой чёлки.
pub(crate) fn menubar_half_gap(hmon: isize) -> f32 {
    with_isl(|i| {
        let Some(n) = i.notches.iter().find(|n| n.hmon == hmon) else { return 0.0 };
        let g = n.closed_geo();
        if g.h == 0.0 {
            return 0.0;
        }
        let mut half = g.w / 2.0;
        if !n.fullscreen && n.secondary.is_some() && n.view != View::Volume && n.cfg.style != Style::Thin {
            let (x, _, r) = n.bubble_geo(g.w * n.s);
            half = (x + r - n.g.w as f32 / 2.0) / n.s;
        }
        (half + 16.0) * n.s
    }).unwrap_or(0.0)
}

pub(crate) fn raise_over_popup() {
    with_isl(|i| {
        for n in &i.notches {
            defer(Act::Topmost(n.hwnd));
        }
    });
    run_deferred();
}

/// При захвате мыши меню получает сообщения и над чёлкой. Передаём ей только её жесты.
pub(crate) fn route_popup_mouse(popup: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> bool {
    let mut p = POINT { x: lp.0 as i16 as i32, y: (lp.0 >> 16) as i16 as i32 };
    let hit = match msg {
        WM_CAPTURECHANGED => HWND::default(),
        WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_LBUTTONUP if unsafe { GetCapture() == popup } => {
            if !unsafe { ClientToScreen(popup, &mut p) }.as_bool() {
                return false;
            }
            unsafe { WindowFromPoint(p) }
        }
        _ => return false,
    };
    let handled = with_isl(|i| {
        let release = msg == WM_LBUTTONUP && std::mem::take(&mut i.popup_mouse_down);
        if msg == WM_CAPTURECHANGED {
            i.popup_mouse_down = false;
        }
        let mut target = None;
        for n in &mut i.notches {
            let (x, y) = (p.x - n.wx, p.y - n.wy);
            if hit == n.hwnd && !n.ghost && (n.point_in_shape(x as f32, y as f32) || n.point_in_bubble(x as f32, y as f32)) {
                n.popup_hover = true;
                let local = LPARAM((x as u16 as u32 | (y as u16 as u32) << 16) as isize);
                target = Some((n.hwnd, local));
            } else if n.popup_hover {
                n.popup_hover = false;
                n.on_message(WM_MOUSELEAVE_, WPARAM(0), LPARAM(0), &mut Vec::new());
            }
        }
        if let Some((h, local)) = target {
            if matches!(msg, WM_LBUTTONDOWN | WM_LBUTTONDBLCLK) {
                i.popup_mouse_down = true;
            }
            i.on_message(h, msg, wp, local);
            true
        } else {
            release
        }
    }).unwrap_or(false);
    run_deferred();
    handled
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
            WM_APP_CALL => LOST_CALL,
            WM_APP_OPEN_SETTINGS => LOST_SETTINGS,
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
                    Act::Topmost(h) => {
                        // поверх экрана блокировки чёлку не поднимаем
                        // Не переставляем каждую секунду зря и не накрываем полноэкранную игру: перестановка TOPMOST над ней
                        // может выбить игру из полного экрана.
                        if !crate::lockscreen::is_showing() && crate::winlist::should_raise_over_others(h, true) {
                            let _ = SetWindowPos(h, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER);
                        }
                    }
                    Act::SyncFullscreen => {
                        // Строка меню может синхронно послать сообщения нашим окнам.
                        let fullscreen = crate::menubar::sync_fullscreen();
                        with_isl(|isl| isl.update_fullscreen(fullscreen));
                    }
                    Act::Rebuild(force) => rebuild(force),
                    Act::OpenSettings(hinst) => crate::settings::open(hinst, crate::settings::SECTION_NOTCH),
                    Act::OpenCall(info, origin) => calls::open_app(&info, origin),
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
    let fullscreen = crate::menubar::sync_fullscreen();
    with_isl(|isl| {
        isl.notches = fresh;
        isl.update_fullscreen(fullscreen);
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
    calls::set_discord_hotkeys(cfg.mic, cfg.out, cfg.leave);
    calls::start(hub, cfg.calls);
    // работа Claude: изменения приходят тем же сообщением, что и звонки (перерисовать чёлки)
    claudeact::start(hub, WM_APP_CALL);
    agentstatus::start(hub, WM_APP_CALL);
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
        popup_mouse_down: false,
        tracked_buttons: 0,
        quitting: false,
        quit_posted: false,
        vol_quiet_until: None,
        last_reconnect: Instant::now(),
    };
    isl.set_hooks(true);
    isl.update_fullscreen(crate::menubar::sync_fullscreen());
    isl.update_cover();
    isl.update_timers();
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
        for (bit, msg) in [(LOST_MEDIA, WM_APP_MEDIA), (LOST_VOLUME, WM_APP_VOLUME), (LOST_WINEV, WM_APP_WINEV), (LOST_RELOAD, WM_APP_RELOAD), (LOST_CALL, WM_APP_CALL), (LOST_SETTINGS, WM_APP_OPEN_SETTINGS)] {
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
    // звук Discord, выключенный кнопками чёлки, вернуть до выхода
    calls::shutdown();
    claudeact::shutdown();
    agentstatus::shutdown();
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
                let val = format!("\"{}\" --startup", exe.display());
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
    fn island_hit_test_follows_the_visible_contour() {
        let classic = Shape { cx: 100.0, w: 160.0, h: 28.0, r: 10.0, ss: 6.0, gap: 0.0, floating: false };
        assert!(classic.contains(185.0, 0.0, true));
        assert!(!classic.contains(185.0, 7.0, true));
        assert!(!classic.contains(180.0, 28.0, true));
        assert!(classic.contains(100.0, 29.0, true));
        assert!(!classic.contains(100.0, 30.0, true));

        let pill = Shape { h: 26.0, r: 13.0, ss: 0.0, gap: 5.0, floating: true, ..classic };
        assert!(pill.contains(100.0, 4.0, true));
        assert!(!pill.contains(100.0, 1.0, true));
        assert!(!pill.contains(20.0, 5.0, true));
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
        for sp in [&mut n.sw, &mut n.sh, &mut n.sr, &mut n.ss, &mut n.sgap, &mut n.glassy, &mut n.shadow, &mut n.hover_k, &mut n.squeeze, &mut n.bubble, &mut n.bubble_press] {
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

    /// Наложить кадр (premultiplied) на непрозрачный фон.
    fn over(dst: &mut [u8], src: &[u8]) {
        for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
            let a = s[3] as f32 / 255.0;
            for c in 0..3 {
                d[c] = (s[c] as f32 + d[c] as f32 * (1.0 - a)).round().clamp(0.0, 255.0) as u8;
            }
            d[3] = 255;
        }
    }

    #[test]
    fn island_style_and_new_keys() {
        let c = cfg_of(&[], 1.0);
        assert_eq!(c.style, Style::Classic);
        assert_eq!(c.width, 1.0);
        assert!(c.calls && c.leave.is_none());
        let c = cfg_of(&[("notch_style", "pill"), ("notch_width", "2"), ("notch_calls", "0"), ("notch_call_leave", "ctrl+shift+f9")], 1.0);
        assert_eq!(c.style, Style::Pill);
        assert_eq!(c.width, 1.3);
        assert!(!c.calls);
        assert_eq!(c.leave, Hotkey::parse("ctrl+shift+f9"));
        assert_eq!(cfg_of(&[("notch_style", "что-то")], 1.0).style, Style::Classic);
        assert_eq!(cfg_of(&[("notch_width", "0.1")], 1.0).width, 0.8);
        for (st, key) in Style::ALL {
            assert_eq!(Style::parse(key), st);
        }
    }

    #[test]
    fn island_geo_rules() {
        let base = GeoIn { style: Style::Classic, view: View::Idle, open: false, wings: true, width: 1.0, progress: true, summary: false, fullscreen: false, retract: false };
        let g = target_geo(base);
        assert_eq!((g.w, g.h, g.gap), (176.0, 28.0, 0.0));
        // крылья у музыки и у звонка, ширина множится
        assert_eq!(target_geo(GeoIn { view: View::Music, ..base }).w, 264.0);
        assert_eq!(target_geo(GeoIn { view: View::Call, wings: false, ..base }).w, 264.0);
        assert_eq!(target_geo(GeoIn { width: 1.2, ..base }).w, 176.0 * 1.2);
        // раскрытая музыка компактная: 110..130 по высоте
        let m = target_geo(GeoIn { view: View::Music, open: true, ..base });
        assert!((110.0..=130.0).contains(&m.h) && m.w <= 340.0, "{m:?}");
        assert!(target_geo(GeoIn { view: View::Music, open: true, progress: false, ..base }).h < m.h);
        let c = target_geo(GeoIn { view: View::Call, open: true, ..base });
        assert!((110.0..=130.0).contains(&c.h), "{c:?}");
        // пилюля парит ниже края и без плеч
        let p = target_geo(GeoIn { style: Style::Pill, ..base });
        assert!(p.gap > 0.0 && p.sh == 0.0 && p.r * 2.0 >= p.h);
        // тонкая
        assert!(target_geo(GeoIn { style: Style::Thin, view: View::Music, ..base }).h <= 6.0);
        // «Только при активности»: в покое не видна, после задержки обычная форма.
        assert_eq!(target_geo(GeoIn { style: Style::Activity, ..base }).h, 0.0);
        assert_eq!(target_geo(GeoIn { style: Style::Activity, summary: true, ..base }), g);
        assert_eq!(target_geo(GeoIn { style: Style::Activity, view: View::Music, ..base }).h, 28.0);
        // призрачная чёлка у курсора: тонкая полоска, а не прозрачность
        assert_eq!(target_geo(GeoIn { retract: true, ..base }).h, RETRACT_H);
        assert_eq!(target_geo(GeoIn { retract: true, open: true, ..base }).h, 74.0);
        // громкость не зависит от стиля тонкой
        assert_eq!(target_geo(GeoIn { style: Style::Thin, view: View::Volume, ..base }).h, 40.0);

        let full_music = GeoIn { fullscreen: true, view: View::Music, wings: false, ..base };
        let mini = target_geo(full_music);
        assert_eq!((mini.w, mini.h, mini.gap), (120.0, 6.0, 0.0));
        let summary = target_geo(GeoIn { summary: true, ..full_music });
        assert_eq!((summary.w, summary.h), (264.0, 28.0));
        assert_eq!(target_geo(GeoIn { open: true, ..full_music }), m);
        assert_eq!(target_geo(GeoIn { style: Style::Thin, summary: true, ..base }), g);
        let full_pill = target_geo(GeoIn { fullscreen: true, style: Style::Pill, ..base });
        assert_eq!((full_pill.h, full_pill.sh, full_pill.gap), (6.0, 0.0, 0.0));
    }

    /// Render four provider cards with synthetic data; hidden window, no live media/audio worker.
    #[test]
    fn agent_status_preview_png() {
        unsafe {
            let _=CoInitializeEx(None,COINIT_MULTITHREADED);
            let hinst:HINSTANCE=GetModuleHandleW(None).expect("module").into();
            register_classes(hinst);
            let s=1.25f32;
            let (w,h)=((WIN_W*s).round() as i32,(WIN_H*s).round() as i32);
            let place=Place{hmon:0,mon:RECT{left:0,top:0,right:1920,bottom:1080},dpi:120,x:0,y:0,w,h,s};
            let hwnd=CreateWindowExW(WS_EX_TOOLWINDOW|WS_EX_NOREDIRECTIONBITMAP,CLASS,w!("AquaShell Agent Status Preview"),WS_POPUP,0,0,w,h,None,None,Some(hinst),None).expect("hidden window");
            assert!(!IsWindowVisible(hwnd).as_bool());
            let media=Rc::new(Media::empty_for_test());
            let audio=Rc::new(RefCell::new(Audio::empty_for_test()));
            let cfg=cfg_of(&[("island_agents","1"),("island_claude","0"),("notch_calls","0")],1.0);
            let mut n=Notch::new(hwnd,place,cfg,media,audio,false).expect("notch");
            let dir=std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("png").join("agent-status");
            std::fs::create_dir_all(&dir).unwrap();
            let now=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
            let data=[(Provider::Codex,"Обновляю нейросеть"),(Provider::Antigravity,"Проверяю интерфейс"),(Provider::Claude,"Анализирую тесты"),(Provider::OpenCode,"Собираю проект")];
            for (provider,text) in data {
                agentstatus::set_for_test(vec![AgentActivity{provider,working:true,since:now-42,until:None,action:text.into(),sessions:1,total:1}]);
                for (suffix,stage) in [("_compact",Stage::Rest),("",Stage::Open{clicked:true})] {
                    n.stage=stage;
                    n.retarget();
                    settle(&mut n);
                    n.draw_frame();
                    let px=read_back(&n.g);
                    assert_eq!(n.view,View::Claude);
                    assert_eq!(n.claude.as_ref().unwrap().provider,provider);
                    assert!(px.chunks_exact(4).any(|p|p[3]>200&&p[0].max(p[1]).max(p[2])>100));
                    let filename=format!("{:?}{suffix}.png",provider);
                    save_png(&px,n.g.w,n.g.h,dir.join(filename).to_str().unwrap());
                    assert!(!IsWindowVisible(hwnd).as_bool());
                }
            }
            agentstatus::set_for_test(vec![]);
            n.retarget();
            assert!(n.claude.is_none());
            drop(n);
            let _=DestroyWindow(hwnd);
        }
    }

    /// Скрытое окно чёлки (не показывается), все виды в PNG и общий лист на синеватом фоне
    /// (как стекло строки меню на втором экране: чёлка должна остаться чисто чёрной).
    #[test]
    fn island_preview_png() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let hinst: HINSTANCE = GetModuleHandleW(None).expect("module").into();
            register_classes(hinst);
            let s = 1.25f32;
            let (w, h) = ((WIN_W * s).round() as i32, (WIN_H * s).round() as i32);
            let place = Place { hmon: 0, mon: RECT { left: 0, top: 0, right: 1920, bottom: 1080 }, dpi: 120, x: 0, y: 0, w, h, s };
            let hwnd = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP, CLASS, w!("AquaShell Island Preview"), WS_POPUP, 0, 0, w, h, None, None, Some(hinst), None).expect("окно");
            assert!(!IsWindowVisible(hwnd).as_bool());
            let media = Rc::new(Media::start(hwnd));
            let audio = Rc::new(RefCell::new(Audio::new(hwnd)));
            let mut n = Notch::new(hwnd, place, cfg_of(&[], 1.0), media, audio, false).expect("чёлка");
            let dir = format!("{}\\png\\after", env!("CARGO_MANIFEST_DIR"));
            let _ = std::fs::create_dir_all(&dir);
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
                m.fallback = false;
            };
            let fake_call = |on: bool, muted: bool, can_toggle_mic: bool| {
                calls::set_for_test(on.then(|| CallInfo {
                    app: "Discord".into(),
                    exe: "discord.exe".into(),
                    path: String::new(),
                    since: Instant::now() - Duration::from_secs(754),
                    mic_muted: Some(muted),
                    out_muted: muted,
                    has_out: true,
                    discord: calls::DiscordStatus { deafened: muted, can_toggle_mic, can_toggle_out: true, can_leave: true },
                }));
            };
            struct Shot {
                name: &'static str,
                open: bool,
                music: bool,
                call: bool,
                muted: bool,
                vol: bool,
                ghost: bool,
                rot: usize,
                style: &'static str,
                peek: bool,
                press: bool,
            }
            let d = Shot { name: "", open: false, music: false, call: false, muted: false, vol: false, ghost: false, rot: 0, style: "classic", peek: false, press: false };
            let shots = [
                Shot { name: "idle", ..d },
                Shot { name: "idle_open", open: true, ..d },
                Shot { name: "volume", vol: true, ..d },
                Shot { name: "music_wings", music: true, ..d },
                Shot { name: "music_open", music: true, open: true, ..d },
                Shot { name: "call_wings", call: true, ..d },
                Shot { name: "call_hover_open", call: true, peek: true, ..d },
                Shot { name: "split_music_call", music: true, call: true, ..d },
                Shot { name: "split_swapped", music: true, call: true, rot: 1, ..d },
                Shot { name: "call_open", call: true, open: true, ..d },
                Shot { name: "call_open_muted", call: true, muted: true, open: true, ..d },
                Shot { name: "ghost_retracted", ghost: true, ..d },
                Shot { name: "press_squeeze", press: true, ..d },
                Shot { name: "pill_idle", style: "pill", ..d },
                Shot { name: "pill_idle_hover", style: "pill", peek: true, ..d },
                Shot { name: "pill_split", style: "pill", music: true, call: true, ..d },
                Shot { name: "pill_music_open", style: "pill", music: true, open: true, ..d },
                Shot { name: "pill_call_open", style: "pill", call: true, open: true, ..d },
                Shot { name: "thin_idle", style: "thin", ..d },
                Shot { name: "thin_music", style: "thin", music: true, ..d },
                Shot { name: "thin_call_hover_muted", style: "thin", call: true, muted: true, peek: true, ..d },
                Shot { name: "activity_idle", style: "activity", ..d },
                Shot { name: "activity_peek", style: "activity", peek: true, ..d },
                Shot { name: "activity_music", style: "activity", music: true, ..d },
            ];
            let mut sheet = vec![0u8; (cw * ch * shots.len() as u32 * 4) as usize];
            for (i, sh) in shots.iter().enumerate() {
                n.cfg = cfg_of(&[("notch_style", sh.style), ("notch_call_leave", "ctrl+shift+f9")], 1.0);
                fake_music(&n, sh.music);
                let mic_without_hotkey = sh.name == "pill_call_open";
                fake_call(sh.call, sh.muted, !mic_without_hotkey);
                ROT.with(|r| r.set(sh.rot));
                n.clear_hover();
                n.stage = if sh.open {
                    Stage::Open { clicked: true }
                } else if sh.peek && !sh.call {
                    Stage::Summary
                } else {
                    Stage::Rest
                };
                n.transient_until = if sh.vol { Some(Instant::now() + Duration::from_secs(30)) } else { None };
                n.cover = sh.ghost;
                n.in_band = false;
                n.retarget();
                assert_eq!(n.ghost, sh.ghost, "призрачный режим в кадре {}", sh.name);
                let call_hover = sh.call && sh.peek;
                if call_hover {
                    settle(&mut n);
                    let shape = n.shape();
                    let p = POINT { x: n.screen_cx(), y: n.wy + (shape.gap + shape.h / 2.0).round() as i32 };
                    let start = Instant::now();
                    let wait = Duration::from_millis(u64::from(n.cfg.hover_ms.max(HOVER_MIN_MS)));
                    let closed = (n.sw.value, n.sh.value);
                    n.track_dwell(p, start);
                    assert_eq!(n.stage, Stage::Rest);
                    n.track_dwell(p, start + wait);
                    assert_eq!(n.stage, Stage::Open { clicked: false });
                    assert_eq!(n.shown, Face { view: View::Call, open: true, summary: false });
                    assert_eq!((n.sw.value, n.sh.value), closed);
                    assert_eq!(n.content.target, 1.0);
                } else if sh.peek {
                    let shape = n.shape();
                    n.enter_hover(shape.cx, shape.gap + shape.h / 2.0);
                }
                if sh.ghost {
                    // курсор подошёл к призрачной чёлке
                    n.in_band = true;
                    n.retarget();
                }
                if sh.press {
                    n.squeeze.target = 0.96;
                }
                settle(&mut n);
                n.draw_frame();
                let px = read_back(&n.g);
                let at = |x: u32, y: u32| {
                    let o = ((y * cw + x) * 4) as usize;
                    [px[o], px[o + 1], px[o + 2], px[o + 3]]
                };
                let shp = n.shape();
                if sh.name == "pill_idle_hover" {
                    let y = (shp.gap + shp.h + 4.0 * s).ceil() as u32;
                    assert_eq!(at(cw / 2, y)[3], 0, "под пустой пилюлей появилась тень");
                    assert_eq!(n.hover_k.value, 0.0);
                }
                if mic_without_hotkey {
                    let x = (shp.cx - 86.0 * s).round() as i32;
                    // Нижняя часть подписи с отступом плавающей чёлки.
                    let y = (shp.gap + 106.0 * s).round() as i32;
                    n.enter_hover(x as f32, y as f32);
                    n.draw_frame();
                    assert_eq!(n.button_at(x as f32, y as f32), Some(0));
                    assert_eq!(n.btn_hot[0].target, 1.0);
                    let lp = LPARAM((x | (y << 16)) as isize);
                    let mut ev = Vec::new();
                    let _ = n.on_message(WM_LBUTTONDOWN, WPARAM(0), lp, &mut ev);
                    assert_eq!(n.press[0].target, 0.88);
                    let _ = n.on_message(WM_LBUTTONUP, WPARAM(0), lp, &mut ev);
                    assert!(!n.mic_hint);
                    assert!(ev.is_empty(), "кнопка микрофона не открывает настройки");
                }
                println!("{}: вид {:?}, главная {:?}, кружок {:?}, форма {:?}", sh.name, n.view, n.primary, n.secondary, shp);
                assert!(at(1, ch - 2)[3] < 8, "{}: угол окна должен быть прозрачным", sh.name);
                // никакой синевы нигде в кадре (тело и тень чёрные, значки белые, зелёные, красные)
                let blue = px.chunks_exact(4).filter(|p| p[0] as i32 - (p[1].max(p[2]) as i32) > 18).count();
                assert_eq!(blue, 0, "{}: в кадре есть синеватые пиксели", sh.name);
                if shp.h > 3.0 {
                    // тело чёрное и непрозрачное у края формы (там нет содержимого)
                    let bx = (shp.cx - shp.w / 2.0 + 3.0 * s).round() as u32;
                    let by = (shp.gap + shp.h * 0.5).round() as u32;
                    let p = at(bx, by);
                    assert!(p[3] > 240 && p[0] < 12 && p[1] < 12 && p[2] < 12, "{}: тело не чёрное {:?} в ({bx}, {by})", sh.name, p);
                } else {
                    assert!(at(cw / 2, 2)[3] < 8, "{}: невидимая чёлка нарисовалась", sh.name);
                }
                if sh.ghost {
                    assert!(at(cw / 2, (12.0 * s) as u32)[3] < 8, "призрак у курсора должен уехать в полоску");
                }
                if n.secondary.is_some() && sh.style != "thin" && !sh.open {
                    let (bx, by, rad) = n.bubble_geo(n.sw.value);
                    // низ кружка (значок в середине не задевает)
                    let p = at(bx.round() as u32, (by + rad * 0.8).round() as u32);
                    assert!(p[3] > 240 && p[0] < 12 && p[1] < 12 && p[2] < 12, "{}: кружок не чёрный {:?}", sh.name, p);
                }
                save_png(&px, cw, ch, &format!("{dir}\\island_{}.png", sh.name));
                // лист: сверху тёмно-синяя полоса (стекло строки меню с синими обоями), ниже серый фон;
                // у призрака под чёлкой светлые «вкладки»
                let off = (i as u32 * cw * ch * 4) as usize;
                let cell = &mut sheet[off..off + (cw * ch * 4) as usize];
                let bar = (28.0 * s) as u32;
                for (j, p) in cell.chunks_exact_mut(4).enumerate() {
                    let (x, y) = (j as u32 % cw, j as u32 / cw);
                    let bgra: [u8; 4] = if sh.ghost && y < (34.0 * s) as u32 {
                        let v = if (x / (110.0 * s) as u32) % 2 == 0 { 0xE9 } else { 0xD2 };
                        [v, v, v.saturating_sub(10), 255]
                    } else if y < bar {
                        [0x6a, 0x3a, 0x1c, 255]
                    } else {
                        let v = 0x5A + (y * 40 / ch) as u8;
                        [v.saturating_add(12), v, v.saturating_sub(8), 255]
                    };
                    p.copy_from_slice(&bgra);
                }
                over(cell, &px);
                if call_hover {
                    let open = (n.sw.value, n.sh.value);
                    n.close_card();
                    assert_eq!(n.shown, Face { view: View::Call, open: false, summary: false });
                    assert_eq!((n.sw.value, n.sh.value), open);
                    assert_eq!(n.content.target, 1.0);
                }
            }
            save_png(&sheet, cw, ch * shots.len() as u32, &format!("{dir}\\island_all.png"));
            fake_music(&n, false);
            fake_call(false, false, false);
            ROT.with(|r| r.set(0));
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
