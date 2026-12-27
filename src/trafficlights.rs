//! Светофоры macOS (закрыть, свернуть, развернуть) вместо системных кнопок заголовка у окон других
//! программ.
//!
//! Как устроено. Каждое подходящее окно получает свою слоёную накладку, которая лежит в z-порядке сразу
//! над ним (вставка после окна, стоящего над целью). Владельца (GWLP_HWNDPARENT) не ставим: связь
//! «владелец в чужом потоке» склеивает очереди ввода, и зависшая программа подвесила бы весь AquaShell.
//! Накладка ровно закрывает область родных кнопок:
//! - обычные окна: DWMWA_CAPTION_BUTTON_BOUNDS (дёшево, считаем сразу при смене размера);
//! - окна со своим заголовком (Chromium, Electron, Яндекс Браузер, Discord, Claude, UWP, Office,
//!   Терминал, WinUI): кнопки ищет UI Automation в отдельном потоке, обходя только верхнюю правую
//!   полосу окна. Результат кэшируется по (окно, размер, развёрнуто), запрос идёт через 40 мс после
//!   последней смены размера и не чаще раза на размер.
//! Подложка берётся из настоящего заголовка: пока накладка скрыта, один BitBlt снимает область кнопок,
//! и по каждой строке берётся медиана (значки и подсветка кнопок в неё не попадают). Части области,
//! закрытые окнами выше, в медиану не идут: снимок удаётся и у частично перекрытого окна. Позже цвет
//! уточняется по полоске слева от кнопок, если она совпала с заголовком под кнопками. Цвета активного
//! и неактивного состояния хранятся отдельно. Смена темы не стирает цвета, а только просит снять их заново.
//! Шум убирается: строки снимка с разницей в пару уровней сливаются (дизеринг Mica и акрила), новый цвет,
//! почти равный прежнему, не принимается, а перекраска по полоске слева требует подтверждения вторым снимком.
//! Консоли (conhost, Windows Terminal, ISE): подложка берётся, только если заголовок ровный; акрил,
//! градиент и общая прозрачность окна отключают светофоры на таком окне (traffic_lights_console).
//! Угол: если накладка доходит до скруглённого угла окна (Windows 11, DWMWA_WINDOW_CORNER_PREFERENCE),
//! альфа срезается по той же дуге со сглаживанием, а рамка окна толщиной в пиксель остаётся видна.
//! Страховка: каждые 500 мс накладка сверяется с настоящим окном (видимость, cloak, место, z-порядок),
//! зависшее перетаскивание сбрасывается, неудачный ответ UIA повторяется с паузами, а не запоминается.
//! Движение без задержки: на EVENT_OBJECT_LOCATIONCHANGE (хук только на процессы отслеживаемых окон)
//! накладка переставляется SetWindowPos прямо в обработчике, во время перетаскивания тоже.
//! Картинка рисуется на CPU только при смене состояния (наведение, нажатие, активность, цвет), в
//! постоянный DIB накладки; кадров анимации нет.
//! Мышь: накладка лежит над родными кнопками, поэтому пропускать клики насквозь нельзя (HTTRANSPARENT
//! к тому же работает только внутри одного потока). Нажатие мимо кругов отдаётся окну как начало
//! перетаскивания заголовка (SC_MOVE | HTCAPTION), двойной щелчок разворачивает, правая кнопка
//! открывает системное меню окна.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::mem::{replace, size_of, take};
use std::sync::atomic::{AtomicIsize, AtomicU8, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::core::{w, Error, Result, BOOL, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CAPTION_BUTTON_BOUNDS, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWMWCP_ROUNDSMALL, DWM_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation8, IUIAutomation2, IUIAutomationCacheRequest, IUIAutomationCondition, IUIAutomationElement,
    SetWinEventHook, TreeScope_Children, UnhookWinEvent, HWINEVENTHOOK, UIA_AutomationIdPropertyId,
    UIA_BoundingRectanglePropertyId, UIA_ButtonControlTypeId, UIA_ControlTypePropertyId, UIA_NamePropertyId,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetCapture, GetDoubleClickTime, IsWindowEnabled, ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows::Win32::UI::Shell::{SHQueryUserNotificationState, QUNS_RUNNING_D3D_FULL_SCREEN};
use windows::Win32::UI::WindowsAndMessaging::*;

const CLASS: PCWSTR = w!("AquaShellTrafficLights");
const CLASS_NAME: &str = "AquaShellTrafficLights";
const CONTROL_CLASS: PCWSTR = w!("AquaShellTrafficControl");

const WM_FLUSH: u32 = WM_APP + 1;
const WM_UIA_DONE: u32 = WM_APP + 2;
const WM_MOUSELEAVE: u32 = 0x02A3;
const WM_POPUPSYSTEMMENU: u32 = 0x0313;
/// SC_MOVE | HTCAPTION: перетаскивание окна мышью, как за заголовок.
const SC_DRAGMOVE: usize = 0xF012;

const TIMER_CHECK: usize = 1;
const TIMER_UIA: usize = 2;
const TIMER_WAKE: usize = 3;
/// Проверка в покое: z-порядок, пропущенные события, новые окна. Два раза в секунду.
const CHECK_EVERY: u32 = 500;
const UIA_DELAY: u32 = 40;
/// Анимация появления окна (открытие, разворачивание из панели, смена рабочего стола).
const OPEN_ANIMATION: Duration = Duration::from_millis(260);
/// Анимация DWM при развороте и восстановлении.
const ZOOM_ANIMATION: Duration = Duration::from_millis(220);
/// Смена активного окна: даём DWM перекрасить заголовок, потом уточняем цвет.
const ACTIVATION_SETTLE: Duration = Duration::from_millis(250);
/// Сколько ждать после скрытия накладки, чтобы снять заголовок под ней.
const BLIND_WAIT: Duration = Duration::from_millis(60);
/// Прятать накладку ради снимка не чаще этого: никакого мигания, даже если снимок не удаётся.
const BLIND_EVERY: Duration = Duration::from_secs(2);
/// Повторные проверки после показа окна, смены активного и разворачивания: окно могут поднять в
/// z-порядке позже события (активация не удалась, SetWindowPos с SWP_ASYNCWINDOWPOS).
const RECHECKS: [Duration; 2] = [Duration::from_millis(150), Duration::from_millis(600)];
/// Паузы перед повтором запроса UIA, который не нашёл кнопок (дерево Chromium ещё не готово,
/// окно в анимации). Дальше последней паузы спрашиваем с ней же.
const UIA_RETRY: [Duration; 5] = [
    Duration::from_millis(250), Duration::from_millis(600), Duration::from_millis(1200), Duration::from_millis(2500),
    Duration::from_secs(5),
];
const UIA_RETRY_LAST: Duration = Duration::from_secs(15);
/// После стольких неудач подряд для одного размера окна старые смещения уже не показываем.
const UIA_TRUST_FAILS: u32 = 3;
/// Доля строки снимка, которая должна быть открыта (не закрыта окнами выше), в процентах.
const CAPTURE_OPEN: usize = 35;
/// Как часто сверять цвет заголовка по узкой полоске: активное окно и остальные видимые.
const PROBE_ACTIVE: Duration = Duration::from_secs(1);
const PROBE_OTHER: Duration = Duration::from_secs(4);
/// Порог отличия цвета полоски по каналу, с которого заголовок считается перекрашенным.
const PROBE_DELTA: u32 = 12;
/// Если полоска слева не похожа на заголовок (вкладки, надписи), ей верим только при большой разнице:
/// по такой полоске ловим смену темы, а не подсветку вкладки.
const PROBE_DELTA_LOOSE: u32 = 40;
/// Отличие полоски должно подтвердиться вторым снимком через это время, иначе это мигание, а не смена цвета.
const PROBE_CONFIRM: Duration = Duration::from_millis(250);
/// Новый цвет заголовка, отличающийся от прежнего не больше чем на столько по каналу, не принимаем:
/// мелкий шум (дизеринг Mica и акрила) не должен перерисовывать накладку.
const COLOR_HYSTERESIS: u32 = 4;
/// Цвет строк одного снимка в пределах этого порога считается одним цветом (шум акрила).
const ROW_NOISE: u32 = 3;
/// Все строки в пределах этого порога от медианы: заголовок ровный, красим накладку одним цветом.
const FLAT_ROWS: u32 = 8;
/// Консоль: пиксель заголовка «свой», если отличается от медианы строки не больше чем на столько.
const CONSOLE_PIXEL: u32 = 10;
/// Консоль: сколько процентов пикселей должно быть «своими» (остальное значки кнопок и подсветка).
const CONSOLE_AGREE: u32 = 70;
/// Консоль: после отказа (заголовок не ровный) снова пробуем не раньше этого.
const CONSOLE_RETRY: Duration = Duration::from_secs(15);
/// Сколько накладка может быть спрятана на время анимации джинна, если конец анимации потерялся.
const ANIMATION_HOLD: Duration = Duration::from_secs(4);
/// Пересоздавать накладку, спрятанную системой (cloak), не чаще этого.
const RECREATE_EVERY: Duration = Duration::from_secs(5);

const HIDDEN_STATE: u32 = 0x8000 | 0x10000; // STATE_SYSTEM_INVISIBLE | STATE_SYSTEM_OFFSCREEN
const STATE_SYSTEM_UNAVAILABLE: u32 = 1;

// Размеры в пикселях при 100% (96 DPI).
const DIAMETER: f32 = 12.0;
const STEP: f32 = 20.0;
const MARGIN: f32 = 12.0;
const FEATHER: f32 = 3.0;

// Порядок кругов слева направо: закрыть, свернуть, развернуть.
const FILL: [u32; 3] = [0xFF5F57, 0xFEBC2E, 0x28C840];
const RIM: [u32; 3] = [0xE0443E, 0xDEA123, 0x1AAB29];
const GLYPH: [u32; 3] = [0x4D0000, 0x5C3300, 0x0A5000];
const GLYPH_ALPHA: f32 = 0.6;
const PRESSED: f32 = 0.82;
const IDLE_LIGHT: (u32, u32) = (0xD0D0D0, 0xCDCDCD);
const IDLE_DARK: (u32, u32) = (0x5A5A5A, 0x505050);

/// Классы, которые рисуют кнопки заголовка сами: область кнопок ищем через UI Automation.
const OWN_CAPTION: [&str; 9] = [
    "ApplicationFrameWindow", "OpusApp", "XLMAIN", "PPTFrameClass", "rctrl_renwnd32", "Framework::CFrame",
    "CASCADIA_HOSTING_WINDOW_CLASS", "WinUIDesktopWin32WindowClass", "MozillaWindowClass",
];
/// Окна, у которых кадр вытянут в клиентскую область, а кнопки всё равно рисует DWM.
const DWM_EXTENDED: [&str; 2] = ["CabinetWClass", "Notepad"];
const SKIP_CLASSES: [&str; 15] = [
    "Progman", "WorkerW", "Shell_TrayWnd", "Shell_SecondaryTrayWnd", "MultitaskingViewFrame",
    "XamlExplorerHostIslandWindow", "Windows.UI.Core.CoreWindow", "#32768", "ForegroundStaging",
    "ApplicationManager_ImmersiveShellWindow", "TopLevelWindowForOverflowXamlIsland", "NotifyIconOverflowWindow",
    "Shell_InputSwitchTopLevelWindow", "TaskListThumbnailWnd", "LockScreenControllerProxyWindow",
];
/// Консоли: conhost, Windows Terminal (вкладки, акрил и Mica), PowerShell ISE (класс начинается с
/// HwndWrapper[PowerShell_ISE). Заголовок у них часто не ровный, поэтому подложку берём осторожно,
/// а если ровного цвета нет, светофоры на таком окне не показываем. Настройка traffic_lights_console:
/// 0 выключает светофоры на консолях, 1 включает всегда без проверки ровности, иначе (по умолчанию)
/// автоматический режим с проверкой.
const CONSOLE_CLASSES: [&str; 2] = ["ConsoleWindowClass", "CASCADIA_HOSTING_WINDOW_CLASS"];
const CONSOLE_OFF: u8 = 0;
const CONSOLE_FORCED: u8 = 1;
const CONSOLE_AUTO: u8 = 2;
static CONSOLE_MODE: AtomicU8 = AtomicU8::new(CONSOLE_AUTO);

fn console_mode() -> u8 {
    CONSOLE_MODE.load(Ordering::Relaxed)
}

fn is_console(class: &str) -> bool {
    CONSOLE_CLASSES.contains(&class) || class.starts_with("HwndWrapper[PowerShell_ISE")
}

/// Движки и известные игры: светофоры в играх не нужны.
const GAME_CLASSES: [&str; 15] = [
    "UnityWndClass", "UnrealWindow", "SDL_app", "GLFW30", "Valve001", "WINDOWSCLIENT", "Roblox", "LWJGL",
    "YYGameMakerYY", "Mf2MainClassTh", "Mf2MainClass", "Engine", "GLUT", "Direct3DWindowClass", "D3D Window",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Dwm,
    Uia,
}

/// Область кнопок относительно правого верхнего угла GetWindowRect: кнопки привязаны к этому углу,
/// поэтому при смене размера старые смещения годятся как приближение до ответа UIA.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Offsets {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl Offsets {
    fn new(area: RECT, outer: RECT) -> Self {
        Self {
            left: area.left - outer.right,
            top: area.top - outer.top,
            right: area.right - outer.right,
            bottom: area.bottom - outer.top,
        }
    }

    fn place(self, outer: RECT) -> RECT {
        RECT {
            left: outer.right + self.left,
            top: outer.top + self.top,
            right: outer.right + self.right,
            bottom: outer.top + self.bottom,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Layout {
    width: i32,
    height: i32,
    scale: f32,
}

impl Layout {
    fn diameter(self) -> f32 {
        (DIAMETER * self.scale).round().max(6.0)
    }

    fn step(self) -> f32 {
        (STEP * self.scale).round()
    }

    fn margin(self) -> f32 {
        (MARGIN * self.scale).round()
    }

    /// Центр круга. Группа прижата к правому краю области родных кнопок, по вертикали по центру.
    fn center(self, index: usize) -> (f32, f32) {
        let diameter = self.diameter();
        let left = self.width as f32 - self.margin() - 2.0 * self.step() - diameter;
        let top = ((self.height as f32 - diameter) / 2.0).round();
        (left + index as f32 * self.step() + diameter / 2.0, top + diameter / 2.0)
    }

    fn fits(self) -> bool {
        let need = self.margin() + 2.0 * self.step() + self.diameter() + (FEATHER * self.scale).round() + 2.0;
        self.width as f32 >= need && self.height as f32 >= self.diameter() + 2.0
    }

    fn button_at(self, point: POINT) -> Option<usize> {
        let reach = self.diameter() / 2.0 + 1.5 * self.scale;
        (0..3).find(|&index| {
            let (cx, cy) = self.center(index);
            (point.x as f32 + 0.5 - cx).hypot(point.y as f32 + 0.5 - cy) <= reach
        })
    }

    /// Наведение на группу: значки появляются на всех трёх кругах сразу, как в macOS.
    fn in_group(self, point: POINT) -> bool {
        let pad = self.diameter() / 2.0 + 4.0 * self.scale;
        let (left, cy) = self.center(0);
        let (right, _) = self.center(2);
        let (x, y) = (point.x as f32 + 0.5, point.y as f32 + 0.5);
        x >= left - pad && x <= right + pad && (y - cy).abs() <= pad
    }
}

/// Скруглённый правый верхний угол окна в пикселях накладки (центры пикселей в x + 0.5, y + 0.5).
#[derive(Clone, Copy, PartialEq)]
struct Corner {
    /// Центр дуги.
    cx: f32,
    cy: f32,
    /// Радиус непрозрачной части: радиус угла окна минус рамка.
    radius: f32,
    /// Отсюда и правее прозрачно: под накладкой видна правая рамка окна.
    right: f32,
}

#[derive(Clone, PartialEq)]
struct Look {
    layout: Layout,
    rows: Vec<u32>,
    active: bool,
    hover: bool,
    pressed: Option<usize>,
    corner: Option<Corner>,
}

/// Цвет заголовка по строкам области кнопок: [неактивное, активное].
#[derive(Default)]
struct Palette {
    rows: [Option<Vec<u32>>; 2],
    stale: [bool; 2],
    /// Цвет мог поменяться целиком (тема): полоске слева не верим, снимаем саму область кнопок.
    recapture: [bool; 2],
    /// Полоска слева от кнопок совпала с заголовком под кнопками: по ней можно обновлять цвет.
    strip: bool,
    /// Раньше этого момента накладку ради снимка не прячем.
    next_blind: Option<Instant>,
}

struct Surface {
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    bits: *mut u32,
    width: i32,
    height: i32,
}

impl Surface {
    unsafe fn new(width: i32, height: i32) -> Result<Self> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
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
        let mut bits = std::ptr::null_mut();
        let bitmap = match CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(bitmap) if !bits.is_null() => bitmap,
            Ok(bitmap) => {
                let _ = DeleteObject(bitmap.into());
                let _ = DeleteDC(dc);
                return Err(Error::from_thread());
            }
            Err(err) => {
                let _ = DeleteDC(dc);
                return Err(err);
            }
        };
        let previous = SelectObject(dc, bitmap.into());
        Ok(Self { dc, bitmap, previous, bits: bits.cast(), width, height })
    }

    fn pixels(&mut self) -> &mut [u32] {
        unsafe { std::slice::from_raw_parts_mut(self.bits, (self.width * self.height) as usize) }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.previous);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

struct Target {
    hwnd: HWND,
    overlay: HWND,
    pid: u32,
    source: Source,
    outer: RECT,
    zoomed: bool,
    offsets: Option<Offsets>,
    /// Смещения посчитаны для текущего размера окна.
    exact: bool,
    /// Запрос UIA уже в пути.
    asked: bool,
    /// Где сейчас стоит окно накладки (даже скрытое).
    placed: Option<RECT>,
    visible: bool,
    hidden_until: Option<Instant>,
    /// Накладка спрятана, чтобы снять заголовок под ней после этого момента.
    blind: Option<Instant>,
    hover: bool,
    hot: Option<usize>,
    pressed: Option<usize>,
    /// Нажатие мимо кругов: точка на экране, откуда начнётся перетаскивание окна.
    drag: Option<POINT>,
    tracking: bool,
    painted: Option<Look>,
    surface: Option<Surface>,
    /// Когда накладку последний раз пересоздавали (её спрятала система).
    recreated: Option<Instant>,
    /// Размер окна менялся при перетаскивании края: после конца смены смещения считаем заново.
    resync: bool,
    /// Запомненная полоска заголовка слева от накладки: (состояние активности, цвета строк).
    probe: Option<(usize, Vec<u32>)>,
    /// Когда сверять полоску в следующий раз.
    probe_at: Option<Instant>,
    /// Первый снимок, отличавшийся от запомненного: ждёт подтверждения вторым снимком.
    probe_next: Option<Vec<u32>>,
    /// Консольное окно (conhost, Terminal, ISE).
    console: bool,
    /// Подложка консоли не ровная: до этого момента накладку не показываем.
    rejected_until: Option<Instant>,
    /// Отказ уже записан в журнал.
    rejected_noted: bool,
}

struct Hook(HWINEVENTHOOK);

impl Hook {
    unsafe fn new(first: u32, last: u32, process: u32, flags: u32) -> Result<Self> {
        let hook = SetWinEventHook(first, last, None, Some(on_event), process, 0, flags);
        if hook.is_invalid() {
            return Err(Error::from_thread());
        }
        Ok(Self(hook))
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        unsafe {
            let _ = UnhookWinEvent(self.0);
        }
    }
}

struct State {
    hinst: HINSTANCE,
    control: HWND,
    _hooks: Vec<Hook>,
    process_hooks: HashMap<u32, Option<Hook>>,
    targets: Vec<Target>,
    pending: Vec<HWND>,
    palettes: HashMap<isize, Palette>,
    /// Найденные UIA кнопки по (окно, ширина, высота, развёрнуто).
    uia_cache: HashMap<UiaKey, Offsets>,
    /// Неудачные запросы UIA по тому же ключу: сколько подряд и когда спросить снова.
    uia_failed: HashMap<UiaKey, (u32, Instant)>,
    shown_at: HashMap<isize, Instant>,
    /// Когда пересчитать все накладки ещё раз (после показа, активации, разворачивания).
    rechecks: Vec<Instant>,
    /// Смена темы или цвета: заголовки перекрашиваются, снимать их сразу рано.
    theme_since: Instant,
    elevated: HashMap<u32, bool>,
    self_elevated: bool,
    all: bool,
    foreground: HWND,
    previous: HWND,
    foreground_since: Instant,
    sizing: HWND,
    exclusive: bool,
    uia: Option<Sender<UiaJob>>,
    last_down: Option<(Instant, POINT, HWND)>,
    ticks: u32,
}

type UiaKey = (isize, i32, i32, bool);

fn uia_key(t: &Target) -> UiaKey {
    (key(t.hwnd), width(t.outer), height(t.outer), t.zoomed)
}

impl State {
    fn recheck_soon(&mut self) {
        let now = Instant::now();
        self.rechecks.retain(|at| *at > now);
        if self.rechecks.len() < 8 {
            self.rechecks.extend(RECHECKS.iter().map(|delay| now + *delay));
        }
    }

    fn find(&self, hwnd: HWND) -> Option<usize> {
        self.targets.iter().position(|t| t.hwnd == hwnd)
    }

    fn find_overlay(&self, overlay: HWND) -> Option<usize> {
        self.targets.iter().position(|t| t.overlay == overlay)
    }
}

thread_local! {
    static INSTANCE: Cell<Option<HINSTANCE>> = const { Cell::new(None) };
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    static CONTROL: Cell<isize> = const { Cell::new(0) };
    static FLUSH_POSTED: Cell<bool> = const { Cell::new(false) };
}

// Повторный вход (Win32 вызвал наш обработчик, пока состояние занято) просто пропускается:
// работу подберёт отложенный проход или проверка по таймеру.
fn with_state<T>(f: impl FnOnce(&mut State) -> T) -> Option<T> {
    STATE.with(|cell| {
        let mut guard = cell.try_borrow_mut().ok()?;
        guard.as_mut().map(f)
    })
}

fn post_flush() {
    let control = CONTROL.with(Cell::get);
    if control != 0 && !FLUSH_POSTED.with(|posted| posted.replace(true)) {
        unsafe {
            if PostMessageW(Some(HWND(control as *mut c_void)), WM_FLUSH, WPARAM(0), LPARAM(0)).is_err() {
                FLUSH_POSTED.with(|posted| posted.set(false));
            }
        }
    }
}

// ---------------- мелочи ----------------

fn width(rect: RECT) -> i32 {
    rect.right - rect.left
}

fn height(rect: RECT) -> i32 {
    rect.bottom - rect.top
}

fn empty(rect: RECT) -> bool {
    rect.right <= rect.left || rect.bottom <= rect.top
}

fn intersects(a: RECT, b: RECT) -> bool {
    a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
}

fn covers(rect: RECT, area: RECT, margin: i32) -> bool {
    rect.left <= area.left + margin
        && rect.top <= area.top + margin
        && rect.right >= area.right - margin
        && rect.bottom >= area.bottom - margin
}

fn clip(rect: RECT, bounds: RECT) -> RECT {
    RECT {
        left: rect.left.max(bounds.left),
        top: rect.top.max(bounds.top),
        right: rect.right.min(bounds.right),
        bottom: rect.bottom.min(bounds.bottom),
    }
}

fn point(lp: LPARAM) -> POINT {
    POINT { x: lp.0 as i16 as i32, y: (lp.0 >> 16) as i16 as i32 }
}

fn point_param(point: POINT) -> LPARAM {
    LPARAM((((point.y as u16 as u32) << 16) | point.x as u16 as u32) as isize)
}

fn key(hwnd: HWND) -> isize {
    hwnd.0 as isize
}

fn luma(rgb: u32) -> u32 {
    77 * (rgb >> 16 & 0xFF) + 150 * (rgb >> 8 & 0xFF) + 29 * (rgb & 0xFF)
}

fn mix(a: u32, b: u32, t: f32) -> u32 {
    [16, 8, 0].into_iter().fold(0, |out, shift| {
        let (x, y) = ((a >> shift & 0xFF) as f32, (b >> shift & 0xFF) as f32);
        out | ((x + (y - x) * t).round().clamp(0.0, 255.0) as u32) << shift
    })
}

fn darken(rgb: u32, factor: f32) -> u32 {
    mix(0, rgb, factor)
}

fn near_color(a: u32, b: u32, tolerance: u32) -> bool {
    [16, 8, 0].into_iter().all(|shift| (a >> shift & 0xFF).abs_diff(b >> shift & 0xFF) <= tolerance)
}

unsafe fn class_of(hwnd: HWND) -> String {
    let mut buffer = [0u16; 128];
    let length = GetClassNameW(hwnd, &mut buffer).max(0) as usize;
    String::from_utf16_lossy(&buffer[..length])
}

unsafe fn is_overlay(hwnd: HWND) -> bool {
    let mut buffer = [0u16; 32];
    let length = GetClassNameW(hwnd, &mut buffer).max(0) as usize;
    buffer[..length].iter().copied().eq(CLASS_NAME.encode_utf16())
}

unsafe fn is_topmost(hwnd: HWND) -> bool {
    WINDOW_EX_STYLE(GetWindowLongW(hwnd, GWL_EXSTYLE) as u32).contains(WS_EX_TOPMOST)
}

unsafe fn cloaked(hwnd: HWND) -> bool {
    let mut value = 0u32;
    DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&mut value as *mut u32).cast(), size_of::<u32>() as u32).is_ok()
        && value != 0
}

unsafe fn visible_rect(hwnd: HWND) -> RECT {
    let mut rect = RECT::default();
    if DwmGetWindowAttribute(
        hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, (&mut rect as *mut RECT).cast(), size_of::<RECT>() as u32,
    ).is_err() || empty(rect)
    {
        let _ = GetWindowRect(hwnd, &mut rect);
    }
    rect
}

unsafe fn window_animations() -> bool {
    let mut info = ANIMATIONINFO { cbSize: size_of::<ANIMATIONINFO>() as u32, iMinAnimate: 1 };
    let _ = SystemParametersInfoW(
        SPI_GETANIMATION, info.cbSize, Some((&mut info as *mut ANIMATIONINFO).cast()),
        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
    );
    info.iMinAnimate != 0
}

unsafe fn token_elevated(process: HANDLE) -> Option<bool> {
    let mut token = HANDLE::default();
    OpenProcessToken(process, TOKEN_QUERY, &mut token).ok()?;
    let mut elevation = TOKEN_ELEVATION::default();
    let mut length = 0;
    let result = GetTokenInformation(
        token, TokenElevation, Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
        size_of::<TOKEN_ELEVATION>() as u32, &mut length,
    );
    let _ = CloseHandle(token);
    result.ok()?;
    Some(elevation.TokenIsElevated != 0)
}

/// Окна с правами администратора: из обычного процесса им нельзя слать сообщения (UIPI).
unsafe fn elevated(pid: u32) -> bool {
    let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return true };
    let result = token_elevated(process);
    let _ = CloseHandle(process);
    result.unwrap_or(true)
}

unsafe fn scale_at(rect: &RECT, hwnd: HWND) -> f32 {
    let monitor = MonitorFromRect(rect, MONITOR_DEFAULTTONEAREST);
    let (mut dpi, mut dpi_y) = (0, 0);
    if monitor.is_invalid() || GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y).is_err() || dpi == 0 {
        dpi = GetDpiForWindow(hwnd).max(96);
    }
    dpi as f32 / 96.0
}

#[derive(Clone, Copy)]
struct Frame {
    bounds: RECT,
    monitor: RECT,
    work: RECT,
}

impl Frame {
    /// Окно на весь монитор без рамки (видео, игры, F11). На мониторе без панели задач развёрнутое окно
    /// тоже закрывает весь экран: его не считаем полноэкранным.
    fn fullscreen(self, zoomed: bool) -> bool {
        covers(self.bounds, self.monitor, 2) && (!zoomed || !covers(self.work, self.monitor, 2))
    }
}

unsafe fn frame_of(hwnd: HWND) -> Option<Frame> {
    let bounds = visible_rect(hwnd);
    if empty(bounds) {
        return None;
    }
    let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    GetMonitorInfoW(monitor, &mut info).as_bool().then_some(Frame { bounds, monitor: info.rcMonitor, work: info.rcWork })
}

unsafe fn dwm_area(hwnd: HWND, outer: RECT, scale: f32) -> Option<RECT> {
    let mut raw = RECT::default();
    DwmGetWindowAttribute(
        hwnd, DWMWA_CAPTION_BUTTON_BOUNDS, (&mut raw as *mut RECT).cast(), size_of::<RECT>() as u32,
    ).ok()?;
    if empty(raw) {
        return None;
    }
    // У окон без поддержки DPI DWM может отдать логические координаты: сверяем по правому краю.
    let window_dpi = GetDpiForWindow(hwnd);
    if window_dpi > 0 {
        let factor = scale * 96.0 / window_dpi as f32;
        let outer_width = width(outer);
        if (factor - 1.0).abs() > 0.05
            && (raw.right - outer_width).abs() > 24
            && ((raw.right as f32 * factor) as i32 - outer_width).abs() <= 24
        {
            let stretch = |v: i32| (v as f32 * factor).round() as i32;
            raw = RECT { left: stretch(raw.left), top: stretch(raw.top), right: stretch(raw.right), bottom: stretch(raw.bottom) };
        }
    }
    // DWM возвращает координаты относительно рамки GetWindowRect.
    Some(RECT {
        left: outer.left + raw.left,
        top: outer.top + raw.top,
        right: outer.left + raw.right,
        bottom: outer.top + raw.bottom,
    })
}

unsafe fn native_caption_visible(target: HWND, area: RECT) -> bool {
    let mut window = WINDOWINFO { cbSize: size_of::<WINDOWINFO>() as u32, ..Default::default() };
    // Многие собственные заголовки сохраняют WS_CAPTION, но рисуются внутри клиентской области.
    if GetWindowInfo(target, &mut window).is_err() || area.bottom > window.rcClient.top {
        return false;
    }
    let mut title = TITLEBARINFO { cbSize: size_of::<TITLEBARINFO>() as u32, ..Default::default() };
    GetTitleBarInfo(target, &mut title).is_ok()
        && title.rgstate[0] & HIDDEN_STATE == 0
        // Элементы 2, 3 и 5 соответствуют трём командам накладки.
        && [2, 3, 5].into_iter().all(|i| title.rgstate[i] & (HIDDEN_STATE | STATE_SYSTEM_UNAVAILABLE) == 0)
}

fn draws_own_caption(class: &str) -> bool {
    class.contains("WidgetWin") || OWN_CAPTION.contains(&class)
}

fn plausible(area: RECT, bounds: RECT, scale: f32) -> bool {
    let px = |v: f32| (v * scale).round() as i32;
    let (w, h) = (width(area), height(area));
    w >= px(60.0) && w <= px(360.0) && h >= px(14.0) && h <= px(90.0)
        && area.right >= bounds.right - px(40.0)
        && area.top <= bounds.top + px(40.0)
        && area.left >= bounds.left
}

/// Части прямоугольника, закрытые окнами выше цели (наши накладки и прозрачные для мыши не в счёт).
/// None: закрыт целиком или перекрытие слишком сложное.
unsafe fn occluders(target: HWND, rect: RECT) -> Option<Vec<RECT>> {
    let mut holes = Vec::new();
    let mut next = GetWindow(target, GW_HWNDPREV);
    let mut guard = 0;
    while let Ok(window) = next {
        guard += 1;
        if guard > 1000 {
            return None;
        }
        if IsWindowVisible(window).as_bool() && !is_overlay(window) && !cloaked(window) {
            let ex = WINDOW_EX_STYLE(GetWindowLongW(window, GWL_EXSTYLE) as u32);
            let bounds = visible_rect(window);
            if !ex.contains(WS_EX_LAYERED | WS_EX_TRANSPARENT) && intersects(bounds, rect) {
                if covers(bounds, rect, 0) || holes.len() >= 16 {
                    return None;
                }
                holes.push(clip(bounds, rect));
            }
        }
        next = GetWindow(window, GW_HWNDPREV);
    }
    Some(holes)
}

/// Открытые пиксели строки y (в экранных координатах) прямоугольника rect.
fn open_row(rect: RECT, holes: &[RECT], y: i32) -> Vec<bool> {
    let mut open = vec![true; width(rect).max(0) as usize];
    for hole in holes.iter().filter(|hole| hole.top <= y && y < hole.bottom) {
        let from = (hole.left - rect.left).clamp(0, width(rect)) as usize;
        let to = (hole.right - rect.left).clamp(0, width(rect)) as usize;
        open[from..to.max(from)].fill(false);
    }
    open
}

fn enough_open(open: &[bool]) -> bool {
    let count = open.iter().filter(|&&pixel| pixel).count();
    count >= 3 && count * 100 >= open.len() * CAPTURE_OPEN
}

/// Можно ли снять заголовок под прямоугольником: в каждой строке открыто достаточно пикселей.
unsafe fn capturable(target: HWND, rect: RECT) -> bool {
    occluders(target, rect).is_some_and(|holes| (rect.top..rect.bottom).all(|y| enough_open(&open_row(rect, &holes, y))))
}

// ---------------- снимок заголовка ----------------

/// Снимок заголовка: цвет каждой строки и доля пикселей, совпавших с цветом своей строки.
struct Shot {
    rows: Vec<u32>,
    /// Проценты (0..=100). Низкая доля: под областью градиент, вкладки, акрил или рисунок.
    agree: u32,
}

/// Один BitBlt с экрана, потом медиана по открытым пикселям каждой строки.
unsafe fn capture_rows(rect: RECT, holes: &[RECT]) -> Option<Shot> {
    let (w, h) = (width(rect), height(rect));
    if w <= 0 || h <= 0 || w * h > 120_000 {
        return None;
    }
    let mut surface = Surface::new(w, h).ok()?;
    let screen = GetDC(None);
    if screen.is_invalid() {
        return None;
    }
    let copied = BitBlt(surface.dc, 0, 0, w, h, Some(screen), rect.left, rect.top, SRCCOPY);
    ReleaseDC(None, screen);
    copied.ok()?;
    let mut rows = Vec::with_capacity(h as usize);
    let (mut same, mut total) = (0u64, 0u64);
    for (y, row) in surface.pixels().chunks(w as usize).enumerate() {
        let open = open_row(rect, holes, rect.top + y as i32);
        if !enough_open(&open) {
            return None;
        }
        let mut colors: Vec<u32> =
            row.iter().zip(&open).filter(|(_, &open)| open).map(|(pixel, _)| pixel & 0xFF_FFFF).collect();
        colors.sort_unstable_by_key(|&rgb| luma(rgb));
        let median = colors[colors.len() / 2];
        same += colors.iter().filter(|&&rgb| near_color(rgb, median, CONSOLE_PIXEL)).count() as u64;
        total += colors.len() as u64;
        rows.push(median);
    }
    Some(Shot { rows: calm_rows(rows), agree: (same * 100 / total.max(1)) as u32 })
}

/// Убирает шум между строками одного снимка. Если все строки почти одного цвета, заголовок ровный и
/// красится одним цветом: иначе дизеринг Mica и акрила даёт полосы по ±1-3 уровня. Настоящие границы
/// (линия под заголовком, смена цвета) сохраняются.
fn calm_rows(rows: Vec<u32>) -> Vec<u32> {
    if rows.is_empty() {
        return rows;
    }
    let mut sorted = rows.clone();
    sorted.sort_unstable_by_key(|&rgb| luma(rgb));
    let median = sorted[sorted.len() / 2];
    if rows.iter().all(|&rgb| near_color(rgb, median, FLAT_ROWS)) {
        return vec![median; rows.len()];
    }
    let mut out = rows.clone();
    for i in 1..out.len() {
        if near_color(rows[i], out[i - 1], ROW_NOISE) {
            out[i] = out[i - 1];
        }
    }
    out
}

/// Новый цвет почти не отличается от прежнего: оставляем прежний, чтобы накладка не дрожала.
fn steady(old: Option<&Vec<u32>>, rows: Vec<u32>) -> Vec<u32> {
    match old {
        Some(old) if old.len() == rows.len() && old.iter().zip(&rows).all(|(a, b)| near_color(*a, *b, COLOR_HYSTERESIS)) => {
            old.clone()
        }
        _ => rows,
    }
}

/// Консольный заголовок годится для подложки: строки почти одного цвета (допускаем пару крайних
/// строк с границей), и почти все пиксели совпадают с цветом своей строки.
fn console_flat(shot: &Shot) -> bool {
    if shot.rows.is_empty() || shot.agree < CONSOLE_AGREE {
        return false;
    }
    let mut sorted = shot.rows.clone();
    sorted.sort_unstable_by_key(|&rgb| luma(rgb));
    let median = sorted[sorted.len() / 2];
    let odd = shot.rows.iter().filter(|&&rgb| !near_color(rgb, median, FLAT_ROWS * 2)).count();
    odd <= (shot.rows.len() / 10).max(2)
}

/// Окно с общей прозрачностью (слоёное, альфа меньше 100%): заголовок просвечивает, и снятый цвет
/// перестаёт совпадать, как только окно сдвинется.
unsafe fn translucent(hwnd: HWND) -> bool {
    let ex = WINDOW_EX_STYLE(GetWindowLongW(hwnd, GWL_EXSTYLE) as u32);
    if !ex.contains(WS_EX_LAYERED) {
        return false;
    }
    let (mut alpha, mut flags) = (255u8, LAYERED_WINDOW_ATTRIBUTES_FLAGS(0));
    GetLayeredWindowAttributes(hwnd, None, Some(&mut alpha as *mut u8), Some(&mut flags as *mut _)).is_ok()
        && flags.0 & LWA_ALPHA.0 != 0
        && alpha < 250
}

/// Снимок заголовка под прямоугольником с учётом окон выше цели.
unsafe fn capture_shot(target: HWND, rect: RECT) -> Option<Shot> {
    let holes = occluders(target, rect)?;
    capture_rows(rect, &holes)
}

unsafe fn capture_clear(target: HWND, rect: RECT) -> Option<Vec<u32>> {
    capture_shot(target, rect).map(|shot| shot.rows)
}

/// Радиус скругления углов окна в пикселях (0: углы прямые). Windows 11 не скругляет развёрнутые и
/// прикреплённые (snap) окна; по умолчанию радиус 8 px при 100%, DWMWCP_ROUNDSMALL: 4 px.
unsafe fn corner_radius(hwnd: HWND, zoomed: bool, scale: f32) -> f32 {
    if zoomed || IsWindowArranged(hwnd).as_bool() {
        return 0.0;
    }
    let mut preference = DWM_WINDOW_CORNER_PREFERENCE(0);
    let base = match DwmGetWindowAttribute(
        hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, (&mut preference as *mut DWM_WINDOW_CORNER_PREFERENCE).cast(),
        size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
    ) {
        Ok(()) if preference == DWMWCP_DONOTROUND => 0.0,
        Ok(()) if preference == DWMWCP_ROUNDSMALL => 4.0,
        _ => 8.0,
    };
    base * scale
}

/// Угол окна в координатах накладки, если накладка доходит до скругления. bounds: видимые границы окна.
fn corner_of(area: RECT, bounds: RECT, radius: f32) -> Option<Corner> {
    if radius < 1.0 {
        return None;
    }
    let (right, top) = (bounds.right as f32, bounds.top as f32);
    if (area.right as f32) <= right - radius || (area.top as f32) >= top + radius {
        return None;
    }
    // Рамку окна (1 px) не закрываем: под накладкой видна настоящая, и угол совпадает пиксель в пиксель.
    let border = 1.0;
    Some(Corner {
        cx: right - radius - area.left as f32,
        cy: top + radius - area.top as f32,
        radius: radius - border,
        right: right - border - area.left as f32,
    })
}

fn strip_rect(area: RECT, bounds: RECT, scale: f32) -> Option<RECT> {
    let gap = (2.0 * scale).round() as i32;
    let size = (10.0 * scale).round() as i32;
    let rect = RECT { left: area.left - gap - size, top: area.top, right: area.left - gap, bottom: area.bottom };
    (rect.left >= bounds.left + gap).then_some(rect)
}

fn similar(a: &[u32], b: &[u32]) -> bool {
    let count = a.len().min(b.len());
    count > 0 && (0..count).filter(|&i| near_color(a[i], b[i], 6)).count() * 100 >= count * 85
}

fn fit(rows: &[u32], height: i32) -> Vec<u32> {
    let height = height.max(1) as usize;
    if rows.len() == height || rows.is_empty() {
        return rows.to_vec();
    }
    (0..height).map(|y| rows[(y * rows.len() / height).min(rows.len() - 1)]).collect()
}

// ---------------- рисование ----------------

fn segment(x: f32, y: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let (vx, vy) = (bx - ax, by - ay);
    let (wx, wy) = (x - ax, y - ay);
    let t = ((wx * vx + wy * vy) / (vx * vx + vy * vy)).clamp(0.0, 1.0);
    (wx - vx * t).hypot(wy - vy * t)
}

/// Покрытие значка линиями. Координаты в пикселях от центра круга, значок задан для круга 12 px.
fn glyph(index: usize, dx: f32, dy: f32, scale: f32, nudge: f32) -> f32 {
    const HALF: f32 = 0.55;
    let (x, y) = (dx / scale, dy / scale);
    let distance = match index {
        0 => segment(x, y, -2.3, -2.3, 2.3, 2.3).min(segment(x, y, -2.3, 2.3, 2.3, -2.3)),
        // Чётный круг: центр между пикселями, сдвигаем черту на полпикселя, чтобы она была чёткой.
        1 => segment(x, (dy - nudge) / scale, -3.0, 0.0, 3.0, 0.0),
        _ => {
            let (a, h) = (2.5, 1.9);
            segment(x, y, -a, a, a, -a)
                .min(segment(x, y, a, -a, a - h, -a))
                .min(segment(x, y, a, -a, a, -a + h))
                .min(segment(x, y, -a, a, -a + h, a))
                .min(segment(x, y, -a, a, -a, a - h))
        }
    };
    ((HALF - distance) * scale + 0.5).clamp(0.0, 1.0)
}

fn paint(pixels: &mut [u32], look: &Look) {
    let layout = look.layout;
    let (width, height) = (layout.width as usize, layout.height as usize);
    if width == 0 || height == 0 || pixels.len() < width * height {
        return;
    }
    for (y, row) in pixels.chunks_mut(width).take(height).enumerate() {
        row.fill(0xFF00_0000 | look.rows.get(y).or(look.rows.last()).copied().unwrap_or(0));
    }
    let average = look.rows.iter().map(|&rgb| luma(rgb) as u64).sum::<u64>() / look.rows.len().max(1) as u64;
    let dark = average < 29_000;
    let scale = layout.scale;
    let diameter = layout.diameter();
    let radius = diameter / 2.0;
    let rim = (0.5 * scale).max(0.75);
    let nudge = if diameter as i32 % 2 == 0 { 0.5 } else { 0.0 };
    for index in 0..3 {
        let (cx, cy) = layout.center(index);
        let (mut fill, mut edge) = if look.active || look.hover {
            (FILL[index], RIM[index])
        } else if dark {
            IDLE_DARK
        } else {
            IDLE_LIGHT
        };
        if look.pressed == Some(index) {
            fill = darken(fill, PRESSED);
            edge = darken(edge, PRESSED);
        }
        let x0 = (cx - radius - 1.0).floor().max(0.0) as usize;
        let x1 = ((cx + radius + 1.0).ceil().max(0.0) as usize).min(width);
        let y0 = (cy - radius - 1.0).floor().max(0.0) as usize;
        let y1 = ((cy + radius + 1.0).ceil().max(0.0) as usize).min(height);
        for y in y0..y1 {
            for x in x0..x1 {
                let (dx, dy) = (x as f32 + 0.5 - cx, y as f32 + 0.5 - cy);
                let distance = dx.hypot(dy);
                let cover = (radius + 0.5 - distance).clamp(0.0, 1.0);
                if cover <= 0.0 {
                    continue;
                }
                let inner = (radius - rim + 0.5 - distance).clamp(0.0, 1.0);
                let mut color = mix(edge, fill, inner);
                if look.hover {
                    let ink = glyph(index, dx, dy, scale, nudge);
                    if ink > 0.0 {
                        color = mix(color, GLYPH[index], GLYPH_ALPHA * ink);
                    }
                }
                let pixel = &mut pixels[y * width + x];
                *pixel = 0xFF00_0000 | mix(*pixel & 0xFF_FFFF, color, cover);
            }
        }
    }
    // Мягкий левый край: шов с заголовком не виден, даже если цвет чуть разошёлся.
    let feather = ((FEATHER * scale).round() as usize).min(width / 4);
    for x in 0..feather {
        let alpha = (x as f32 + 0.5) / feather as f32;
        for y in 0..height {
            let pixel = &mut pixels[y * width + x];
            *pixel = ((alpha * 255.0).round() as u32) << 24 | mix(0, *pixel & 0xFF_FFFF, alpha);
        }
    }
    // Скруглённый угол окна: всё вне дуги прозрачно, край сглажен. DIB премультиплицированный,
    // поэтому покрытие умножает все четыре канала.
    if let Some(corner) = look.corner {
        let x0 = (corner.cx.min(corner.right).floor().max(0.0) as usize).min(width);
        for y in 0..height {
            let py = y as f32 + 0.5;
            for x in x0..width {
                let px = x as f32 + 0.5;
                let cover = if px >= corner.right {
                    0.0
                } else if px > corner.cx && py < corner.cy {
                    (corner.radius + 0.5 - (px - corner.cx).hypot(py - corner.cy)).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                if cover < 1.0 {
                    let value = pixels[y * width + x];
                    pixels[y * width + x] = [24, 16, 8, 0].into_iter().fold(0, |out, shift| {
                        out | (((value >> shift & 0xFF) as f32 * cover).round() as u32) << shift
                    });
                }
            }
        }
    }
}

// ---------------- накладка ----------------

unsafe fn hide(t: &mut Target) {
    if t.visible {
        let flags = SWP_HIDEWINDOW | SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER;
        if SetWindowPos(t.overlay, None, 0, 0, 0, 0, flags).is_err() {
            let _ = ShowWindow(t.overlay, SW_HIDE);
        }
        t.visible = false;
    }
    t.hover = false;
    t.hot = None;
    t.pressed = None;
    t.drag = None;
    t.tracking = false;
    if GetCapture() == t.overlay {
        let _ = ReleaseCapture();
    }
}

/// Ставит накладку в z-порядке сразу над целью.
unsafe fn stack_above(overlay: HWND, target: HWND, show: bool) {
    let previous = GetWindow(target, GW_HWNDPREV).ok();
    let mut flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER;
    if show {
        flags |= SWP_SHOWWINDOW;
    }
    // За окно TOPMOST вставлять нельзя: Windows поднимет и накладку в эту группу.
    let after = match previous {
        Some(window) if window == overlay => {
            flags |= SWP_NOZORDER;
            None
        }
        Some(window) if !window.0.is_null() && !is_topmost(window) => Some(window),
        _ => Some(HWND_TOP),
    };
    if let Err(err) = SetWindowPos(overlay, after, 0, 0, 0, 0, flags) {
        crate::log(&format!("Светофоры: не удалось поставить накладку над окном ({err})"));
    }
}

unsafe fn restack(s: &State) {
    for t in s.targets.iter().filter(|t| t.visible) {
        if GetWindow(t.overlay, GW_HWNDNEXT).ok() != Some(t.hwnd) {
            stack_above(t.overlay, t.hwnd, false);
        }
    }
}

unsafe fn show(t: &mut Target, area: RECT, look: Look) {
    let (w, h) = (width(area), height(area));
    let mut resized = false;
    if t.surface.as_ref().is_none_or(|surface| surface.width != w || surface.height != h) {
        match Surface::new(w, h) {
            Ok(surface) => {
                t.surface = Some(surface);
                t.painted = None;
                resized = true;
            }
            Err(err) => {
                crate::log(&format!("Светофоры: не удалось создать изображение накладки ({err})"));
                hide(t);
                return;
            }
        }
    }
    let repaint = t.painted.as_ref() != Some(&look);
    if repaint {
        if let Some(surface) = t.surface.as_mut() {
            paint(surface.pixels(), &look);
        }
        t.painted = Some(look);
    }
    if repaint || resized || t.placed != Some(area) {
        let result = if repaint || resized {
            let Some(surface) = t.surface.as_ref() else { return };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let origin = POINT { x: area.left, y: area.top };
            let size = SIZE { cx: w, cy: h };
            UpdateLayeredWindow(
                t.overlay, None, Some(&origin), Some(&size), Some(surface.dc), Some(&POINT::default()),
                COLORREF(0), Some(&blend), ULW_ALPHA,
            )
        } else {
            let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER;
            SetWindowPos(t.overlay, None, area.left, area.top, 0, 0, flags)
        };
        if let Err(err) = result {
            crate::log(&format!("Светофоры: не удалось обновить накладку ({err})"));
            t.painted = None;
            hide(t);
            return;
        }
        t.placed = Some(area);
    }
    if !t.visible {
        stack_above(t.overlay, t.hwnd, true);
        t.visible = true;
    }
}

/// Перерисовка после наведения или нажатия, без пересчёта геометрии.
unsafe fn restyle(t: &mut Target) {
    let (Some(mut look), Some(area)) = (t.painted.clone(), t.placed) else { return };
    if !t.visible {
        return;
    }
    look.hover = t.hover;
    look.pressed = t.pressed.filter(|&pressed| t.hot == Some(pressed));
    show(t, area, look);
}

/// Полный пересчёт окна: видимость, область кнопок, цвет, картинка. Ложь: окно больше не отслеживать.
unsafe fn sync(s: &mut State, index: usize, sample: bool) -> bool {
    let now = Instant::now();
    let State {
        targets, palettes, uia_cache, uia_failed, shown_at, foreground, previous, foreground_since, theme_since,
        exclusive, sizing, ..
    } = s;
    let t = &mut targets[index];
    let hwnd = t.hwnd;
    if !IsWindow(Some(hwnd)).as_bool() || !IsWindowVisible(hwnd).as_bool() || is_topmost(hwnd) {
        return false;
    }
    if *exclusive || IsIconic(hwnd).as_bool() || cloaked(hwnd) {
        hide(t);
        return true;
    }
    let mut outer = RECT::default();
    if GetWindowRect(hwnd, &mut outer).is_err() {
        return false;
    }
    let zoomed = IsZoomed(hwnd).as_bool();
    let mut resized = width(outer) != width(t.outer) || height(outer) != height(t.outer) || zoomed != t.zoomed;
    // Размер менялся при перетаскивании края, а накладку тогда только двигали: пересчитываем после конца.
    if *sizing != hwnd && t.resync {
        t.resync = false;
        resized = true;
    }
    if zoomed != t.zoomed && t.visible && window_animations() {
        hide(t);
        t.hidden_until = Some(now + ZOOM_ANIMATION);
    }
    t.outer = outer;
    t.zoomed = zoomed;
    let Some(frame) = frame_of(hwnd) else {
        hide(t);
        return true;
    };
    if frame.fullscreen(zoomed) {
        hide(t);
        return true;
    }
    let scale = scale_at(&frame.bounds, hwnd);
    match t.source {
        Source::Dwm => {
            if resized || t.offsets.is_none() {
                t.offsets = dwm_area(hwnd, outer, scale).map(|area| Offsets::new(area, outer));
                t.exact = true;
            }
        }
        Source::Uia => {
            if resized || !t.exact {
                let uia = uia_key(t);
                match uia_cache.get(&uia) {
                    Some(found) => {
                        t.offsets = Some(*found);
                        t.exact = true;
                    }
                    // Пока нет ответа UIA, старые смещения от правого верхнего угла служат приближением.
                    // Если UIA для этого размера уже несколько раз не нашёл кнопок, приближению не верим,
                    // но спрашивать продолжаем (wants_uia, паузы UIA_RETRY).
                    None => {
                        t.exact = false;
                        if uia_failed.get(&uia).is_some_and(|(fails, _)| *fails >= UIA_TRUST_FAILS) {
                            t.offsets = None;
                        }
                    }
                }
            }
        }
    }
    let Some(offsets) = t.offsets else {
        hide(t);
        return true;
    };
    let area = clip(offsets.place(outer), frame.bounds);
    let scale = scale_at(&area, hwnd);
    let layout = Layout { width: width(area), height: height(area), scale };
    if empty(area) || !plausible(area, frame.bounds, scale) || !layout.fits() {
        hide(t);
        return true;
    }
    if t.hidden_until.is_some_and(|until| now < until) {
        hide(t);
        return true;
    }
    t.hidden_until = None;
    if !t.visible && shown_at.get(&key(hwnd)).is_some_and(|at| now < *at + OPEN_ANIMATION) {
        return true;
    }
    // Консоль с неровным заголовком (акрил, градиент, вкладки) или с общей прозрачностью: подложка не
    // совпала бы с настоящим заголовком, поэтому светофоры не показываем, пока это так.
    if t.console && console_mode() == CONSOLE_AUTO {
        if translucent(hwnd) {
            hide(t);
            return true;
        }
        if t.rejected_until.is_some_and(|until| now < until) {
            hide(t);
            return true;
        }
    }

    let active = hwnd == *foreground;
    let state = active as usize;
    let settling = (now < *foreground_since + ACTIVATION_SETTLE && (hwnd == *foreground || hwnd == *previous))
        || now < *theme_since + ACTIVATION_SETTLE;
    let palette = palettes.entry(key(hwnd)).or_default();
    let need = palette.rows[state].is_none() || palette.stale[state];
    if !t.visible && (need || t.blind.is_some()) {
        let waiting = !sample || settling || t.blind.is_some_and(|at| now < at);
        if waiting {
            if palette.rows[state].is_none() || t.blind.is_some() {
                return true;
            }
        } else {
            // Накладка скрыта: снимаем сам заголовок под кнопками (закрытые другими окнами части не в счёт).
            t.blind = None;
            if let Some(shot) = capture_shot(hwnd, area) {
                if t.console && console_mode() == CONSOLE_AUTO && !console_flat(&shot) {
                    palette.rows[state] = None;
                    palette.stale[state] = false;
                    palette.recapture[state] = false;
                    t.rejected_until = Some(now + CONSOLE_RETRY);
                    if !t.rejected_noted {
                        t.rejected_noted = true;
                        crate::log(&format!(
                            "Светофоры: заголовок консоли {:#x} не ровный (совпало {}%), накладка не показана; \
                             traffic_lights_console=1 включает её принудительно",
                            key(hwnd), shot.agree,
                        ));
                    }
                    return true;
                }
                t.rejected_until = None;
                let rows = steady(palette.rows[state].as_ref(), shot.rows);
                let strip = strip_rect(area, frame.bounds, scale).and_then(|rect| capture_clear(hwnd, rect));
                palette.strip = strip.is_some_and(|strip| similar(&strip, &rows));
                palette.rows[state] = Some(rows);
                palette.stale[state] = false;
                palette.recapture[state] = false;
            }
            if palette.rows.iter().all(Option::is_none) {
                return true;
            }
        }
    } else if t.visible && need && sample && !settling {
        let strip = if palette.strip && !palette.recapture[state] {
            strip_rect(area, frame.bounds, scale).and_then(|rect| capture_clear(hwnd, rect))
        } else {
            None
        };
        if let Some(rows) = strip {
            palette.rows[state] = Some(steady(palette.rows[state].as_ref(), fit(&rows, layout.height)));
            palette.stale[state] = false;
        } else if palette.rows[state].is_none() || palette.recapture[state] {
            // Заголовок в этом состоянии ещё не видели (или тема сменилась), а полоске слева верить нельзя:
            // на миг прячем накладку. Только если снимок сейчас возможен и не чаще BLIND_EVERY, иначе
            // окно, закрытое другим, мигало бы каждые полсекунды. Пока показываем цвет другого состояния.
            if palette.next_blind.is_none_or(|at| now >= at) && capturable(hwnd, area) {
                palette.next_blind = Some(now + BLIND_EVERY);
                hide(t);
                t.blind = Some(now + BLIND_WAIT);
                return true;
            }
        } else if !palette.strip {
            palette.stale[state] = false;
        }
    }
    let Some(rows) = palette.rows[state].as_ref().or(palette.rows[1 - state].as_ref()) else {
        hide(t);
        return true;
    };
    let look = Look {
        layout,
        rows: fit(rows, layout.height),
        active,
        hover: t.hover,
        pressed: t.pressed.filter(|&pressed| t.hot == Some(pressed)),
        corner: corner_of(area, frame.bounds, corner_radius(hwnd, zoomed, scale)),
    };
    show(t, area, look);
    true
}

/// Окно сдвинулось: при том же размере просто переставляем накладку, прямо в обработчике события.
unsafe fn on_location(s: &mut State, hwnd: HWND) {
    let Some(index) = s.find(hwnd) else { return };
    let t = &mut s.targets[index];
    let mut outer = RECT::default();
    if GetWindowRect(hwnd, &mut outer).is_err() {
        return;
    }
    if outer == t.outer && (t.visible || s.sizing == hwnd) {
        return;
    }
    let same_size = width(outer) == width(t.outer) && height(outer) == height(t.outer);
    // Пока тянут край окна: накладка приклеена к правому верхнему углу с последними смещениями от него.
    // Без UIA и без скрытия; после конца смены размера один пересчёт уточнит место.
    if !same_size && s.sizing == hwnd && t.visible && IsZoomed(hwnd).as_bool() == t.zoomed && !IsIconic(hwnd).as_bool() {
        if let Some(placed) = t.placed {
            let (dx, dy) = (outer.right - t.outer.right, outer.top - t.outer.top);
            let area = RECT { left: placed.left + dx, top: placed.top + dy, right: placed.right + dx, bottom: placed.bottom + dy };
            t.outer = outer;
            t.resync = true;
            let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER;
            if SetWindowPos(t.overlay, None, area.left, area.top, 0, 0, flags).is_ok() {
                t.placed = Some(area);
            }
            return;
        }
    }
    if t.visible && same_size && IsZoomed(hwnd).as_bool() == t.zoomed && !IsIconic(hwnd).as_bool() {
        if let Some(placed) = t.placed {
            let (dx, dy) = (outer.left - t.outer.left, outer.top - t.outer.top);
            let area = RECT { left: placed.left + dx, top: placed.top + dy, right: placed.right + dx, bottom: placed.bottom + dy };
            t.outer = outer;
            let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER;
            if SetWindowPos(t.overlay, None, area.left, area.top, 0, 0, flags).is_ok() {
                t.placed = Some(area);
            }
            return;
        }
    }
    if !sync(s, index, false) {
        remove(s, index);
    }
    schedule_uia(s);
}

unsafe fn remove(s: &mut State, index: usize) {
    let t = s.targets.remove(index);
    let _ = DestroyWindow(t.overlay);
    drop(t);
    update_hooks(s);
}

unsafe fn update_hooks(s: &mut State) {
    let needed: Vec<u32> = s.targets.iter().map(|t| t.pid).collect();
    s.process_hooks.retain(|pid, _| needed.contains(pid));
    for pid in needed {
        if s.process_hooks.contains_key(&pid) {
            continue;
        }
        let hook = match Hook::new(EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE, pid, WINEVENT_OUTOFCONTEXT) {
            Ok(hook) => Some(hook),
            Err(err) => {
                crate::log(&format!("Светофоры: не удалось следить за движением окон процесса {pid} ({err})"));
                None
            }
        };
        s.process_hooks.insert(pid, hook);
    }
}

/// Можно ли вешать светофоры на окно. Возвращает номер процесса.
unsafe fn admissible(s: &mut State, hwnd: HWND) -> Option<u32> {
    if hwnd.0.is_null()
        || !IsWindow(Some(hwnd)).as_bool()
        || !IsWindowVisible(hwnd).as_bool()
        || IsIconic(hwnd).as_bool()
        || hwnd == GetDesktopWindow()
        || hwnd == GetShellWindow()
    {
        return None;
    }
    let mut pid = 0;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid == 0 || pid == GetCurrentProcessId() {
        return None;
    }
    let style = WINDOW_STYLE(GetWindowLongW(hwnd, GWL_STYLE) as u32);
    let ex = WINDOW_EX_STYLE(GetWindowLongW(hwnd, GWL_EXSTYLE) as u32);
    let has_frame = style.0 & (WS_CAPTION.0 | WS_SYSMENU.0 | WS_THICKFRAME.0) != 0;
    let has_buttons = style.0 & (WS_MINIMIZEBOX.0 | WS_MAXIMIZEBOX.0) != 0;
    if style.contains(WS_CHILD)
        || !has_frame
        || !has_buttons
        || ex.contains(WS_EX_TOOLWINDOW)
        || ex.contains(WS_EX_TOPMOST)
        || ex.contains(WS_EX_NOACTIVATE)
        || cloaked(hwnd)
    {
        return None;
    }
    let class = class_of(hwnd);
    if SKIP_CLASSES.contains(&class.as_str()) || GAME_CLASSES.contains(&class.as_str()) || crate::winlist::is_game_window(hwnd) {
        return None;
    }
    if is_console(&class) && console_mode() == CONSOLE_OFF {
        return None;
    }
    if !s.self_elevated && *s.elevated.entry(pid).or_insert_with(|| elevated(pid)) {
        return None;
    }
    if IsHungAppWindow(hwnd).as_bool() {
        return None;
    }
    Some(pid)
}

unsafe fn try_track(s: &mut State, hwnd: HWND) {
    if s.find(hwnd).is_some() || (!s.all && hwnd != s.foreground) {
        return;
    }
    let Some(pid) = admissible(s, hwnd) else { return };
    let mut outer = RECT::default();
    if GetWindowRect(hwnd, &mut outer).is_err() {
        return;
    }
    let class = class_of(hwnd);
    let scale = scale_at(&outer, hwnd);
    // Windows Terminal без вкладок в заголовке рисует обычный заголовок DWM: тогда кнопки берём у DWM.
    let terminal_native = class == "CASCADIA_HOSTING_WINDOW_CLASS"
        && dwm_area(hwnd, outer, scale).is_some_and(|area| native_caption_visible(hwnd, area));
    let source = if draws_own_caption(&class) && !terminal_native {
        Source::Uia
    } else {
        match dwm_area(hwnd, outer, scale) {
            Some(area) if native_caption_visible(hwnd, area) || DWM_EXTENDED.contains(&class.as_str()) => Source::Dwm,
            _ => Source::Uia,
        }
    };
    let overlay = match create_overlay(s.hinst) {
        Ok(overlay) => overlay,
        Err(err) => {
            crate::log(&format!("Светофоры: не удалось создать накладку ({err})"));
            return;
        }
    };
    s.targets.push(Target {
        hwnd,
        overlay,
        pid,
        source,
        outer: RECT::default(),
        zoomed: IsZoomed(hwnd).as_bool(),
        offsets: None,
        exact: false,
        asked: false,
        placed: None,
        visible: false,
        hidden_until: None,
        blind: None,
        hover: false,
        hot: None,
        pressed: None,
        drag: None,
        tracking: false,
        painted: None,
        surface: None,
        recreated: None,
        resync: false,
        probe: None,
        probe_at: None,
        probe_next: None,
        console: is_console(&class),
        rejected_until: None,
        rejected_noted: false,
    });
    update_hooks(s);
}

unsafe fn create_overlay(hinst: HINSTANCE) -> Result<HWND> {
    CreateWindowExW(
        WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
        CLASS, PCWSTR::null(), WS_POPUP, 0, 0, 1, 1, None, None, Some(hinst), None,
    )
}

/// Окно, которое сейчас перетаскивают или тянут за край (поток окна в цикле перемещения).
unsafe fn in_move_size(hwnd: HWND) -> bool {
    let thread = GetWindowThreadProcessId(hwnd, None);
    let mut info = GUITHREADINFO { cbSize: size_of::<GUITHREADINFO>() as u32, ..Default::default() };
    thread != 0 && GetGUIThreadInfo(thread, &mut info).is_ok() && info.flags.0 & GUI_INMOVESIZE.0 != 0
}

/// Страховка: накладка, которую считаем показанной, должна быть видна, не спрятана системой (cloak,
/// например другой виртуальный рабочий стол), стоять на своём месте. Иначе сбрасываем состояние, и
/// следующий sync покажет её заново. Ещё сбрасывает перетаскивание, конец которого потерялся.
unsafe fn heal(s: &mut State) {
    if !s.sizing.0.is_null() && (!IsWindow(Some(s.sizing)).as_bool() || !in_move_size(s.sizing)) {
        s.sizing = HWND::default();
    }
    let now = Instant::now();
    let hinst = s.hinst;
    for t in s.targets.iter_mut().filter(|t| t.visible) {
        if !IsWindowVisible(t.overlay).as_bool() {
            t.visible = false;
            t.placed = None;
            continue;
        }
        if cloaked(t.overlay) && !cloaked(t.hwnd) {
            if t.recreated.is_some_and(|at| now < at + RECREATE_EVERY) {
                continue;
            }
            match create_overlay(hinst) {
                Ok(overlay) => {
                    let old = replace(&mut t.overlay, overlay);
                    let _ = DestroyWindow(old);
                    t.recreated = Some(now);
                    t.visible = false;
                    t.placed = None;
                    t.painted = None;
                    t.hover = false;
                    t.hot = None;
                    t.pressed = None;
                    t.drag = None;
                    t.tracking = false;
                }
                Err(err) => crate::log(&format!("Светофоры: не удалось пересоздать накладку ({err})")),
            }
            continue;
        }
        let mut rect = RECT::default();
        if GetWindowRect(t.overlay, &mut rect).is_ok() && t.placed.is_some_and(|placed| placed != rect) {
            // Окно накладки сдвинула система (смена мониторов, DPI): show() поставит его на место заново.
            t.placed = None;
            t.painted = None;
        }
    }
}

unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let list = &mut *(lparam.0 as *mut Vec<HWND>);
    if IsWindowVisible(hwnd).as_bool() {
        list.push(hwnd);
    }
    true.into()
}

unsafe fn rescan(s: &mut State) {
    let mut list: Vec<HWND> = Vec::new();
    if s.all {
        let _ = EnumWindows(Some(collect), LPARAM((&mut list as *mut Vec<HWND>) as isize));
    } else {
        list.push(GetForegroundWindow());
    }
    for hwnd in list {
        if s.find(hwnd).is_none() && !s.pending.contains(&hwnd) {
            s.pending.push(hwnd);
        }
    }
}

unsafe fn on_foreground(s: &mut State, hwnd: HWND) {
    let hwnd = if hwnd.0.is_null() { GetForegroundWindow() } else { hwnd };
    if hwnd == s.foreground {
        return;
    }
    s.previous = replace(&mut s.foreground, hwnd);
    s.foreground_since = Instant::now();
    if !s.all {
        let mut index = 0;
        while index < s.targets.len() {
            if s.targets[index].hwnd != hwnd {
                remove(s, index);
            } else {
                index += 1;
            }
        }
    }
    for window in [s.previous, hwnd] {
        let Some(index) = s.find(window) else { continue };
        let state = (window == hwnd) as usize;
        if let Some(palette) = s.palettes.get_mut(&key(window)) {
            palette.stale[state] = true;
        }
        if !sync(s, index, false) {
            remove(s, index);
        }
    }
    if s.find(hwnd).is_none() && !s.pending.contains(&hwnd) {
        s.pending.push(hwnd);
    }
    // Активное окно поднялось над своей накладкой: возвращаем её наверх сразу. Окно могут поднять и
    // позже события (асинхронно), поэтому ещё две проверки следом.
    restack(s);
    s.recheck_soon();
    post_flush();
}

/// Смена темы или цвета. Раньше здесь стирались все цвета и прятались все накладки: окно, у которого
/// заголовок частично закрыт другим, потом не могло снять цвет заново и оставалось без светофоров,
/// пока его не сдвинут. Теперь старые цвета остаются, а новые снимаются, когда это возможно.
/// full: сменилась сама тема (светлая и тёмная), полоске слева не верим.
unsafe fn theme_changed(s: &mut State, full: bool) {
    for palette in s.palettes.values_mut() {
        palette.stale = [true, true];
        if full {
            palette.recapture = [true, true];
            palette.next_blind = None;
        }
    }
    s.theme_since = Instant::now();
    post_flush();
}

/// Отложенная работа: новые окна, пересчёт всех накладок, z-порядок, таймеры.
unsafe fn flush(s: &mut State) {
    s.exclusive = SHQueryUserNotificationState().is_ok_and(|state| state == QUNS_RUNNING_D3D_FULL_SCREEN) || crate::winlist::user_busy_fullscreen();
    let foreground = GetForegroundWindow();
    if foreground != s.foreground {
        on_foreground(s, foreground);
    }
    let now = Instant::now();
    s.rechecks.retain(|at| *at > now);
    for hwnd in take(&mut s.pending) {
        try_track(s, hwnd);
    }
    let mut index = 0;
    while index < s.targets.len() {
        if sync(s, index, true) {
            index += 1;
        } else {
            remove(s, index);
        }
    }
    restack(s);
    schedule_wake(s);
    schedule_uia(s);
}

unsafe fn check(s: &mut State) {
    s.ticks = s.ticks.wrapping_add(1);
    if !s.all || s.ticks % 4 == 0 {
        rescan(s);
    }
    if s.ticks % 20 == 0 {
        let now = Instant::now();
        s.shown_at.retain(|_, at| now.duration_since(*at) < Duration::from_secs(10));
        if s.elevated.len() > 256 {
            s.elevated.clear();
        }
        let alive: Vec<isize> = s.targets.iter().map(|t| key(t.hwnd)).collect();
        s.uia_failed.retain(|uia, _| alive.contains(&uia.0));
    }
    heal(s);
    probe_colors(s);
    flush(s);
}

/// Дешёвая проверка цвета заголовка: узкая полоска слева от накладки (один маленький BitBlt) сверяется
/// с запомненной. Заметно изменилась (тема самого приложения, содержимое под заголовком): цвет под
/// накладкой считаем устаревшим, и sync возьмёт его заново, по той же полоске без пряток накладки,
/// а если полоске верить нельзя, снимет заголовок под накладкой. Активное окно раз в секунду,
/// остальные видимые раз в несколько секунд. Против мерцания: разница должна подтвердиться вторым
/// снимком в том же цвете, запомненный цвет не обновляется шумом, а у полоски, не похожей на заголовок,
/// порог втрое выше (консоль с такой полоской не сверяется вовсе).
unsafe fn probe_colors(s: &mut State) {
    let now = Instant::now();
    if !s.sizing.0.is_null()
        || now < s.foreground_since + ACTIVATION_SETTLE
        || now < s.theme_since + ACTIVATION_SETTLE
    {
        return;
    }
    let State { targets, palettes, foreground, .. } = s;
    let mut changed = false;
    for t in targets.iter_mut() {
        if !t.visible || t.blind.is_some() || t.probe_at.is_some_and(|at| now < at) {
            continue;
        }
        let active = t.hwnd == *foreground;
        t.probe_at = Some(now + if active { PROBE_ACTIVE } else { PROBE_OTHER });
        let (Some(area), Some(scale)) = (t.placed, t.painted.as_ref().map(|look| look.layout.scale)) else { continue };
        let Some(frame) = frame_of(t.hwnd) else { continue };
        let Some(rect) = strip_rect(area, frame.bounds, scale) else { continue };
        let Some(rows) = capture_clear(t.hwnd, rect) else { continue };
        let state = active as usize;
        let trusted = palettes.get(&key(t.hwnd)).is_some_and(|palette| palette.strip);
        // Полоска не похожа на заголовок (у консоли там вкладки или надпись): подсветка и переключение
        // вкладок не должны перекрашивать накладку, реагируем только на большую разницу, и консоль
        // с такой полоской не сверяем вовсе (цвет задают первый снимок, смена активности и темы).
        if t.console && !trusted {
            t.probe = Some((state, rows));
            t.probe_next = None;
            continue;
        }
        let delta = if trusted { PROBE_DELTA } else { PROBE_DELTA_LOOSE };
        let far = |a: u32, b: u32| (0..3).any(|c| ((a >> (8 * c)) & 0xFF).abs_diff((b >> (8 * c)) & 0xFF) > delta);
        let differs_from = |old: &Vec<u32>| {
            old.len() == rows.len() && rows.iter().zip(old).filter(|(a, b)| far(**a, **b)).count() * 2 >= rows.len().max(1)
        };
        let baseline = match &t.probe {
            Some((was, old)) if *was == state => Some(old),
            _ => None,
        };
        let Some(old) = baseline else {
            t.probe = Some((state, rows));
            t.probe_next = None;
            continue;
        };
        if !differs_from(old) {
            // Всё как было (или дрожание в пределах порога): запомненный цвет не трогаем, чтобы медленный
            // сдвиг накапливался и в конце концов был замечен.
            t.probe_next = None;
            continue;
        }
        // Заметная разница нужна дважды подряд и в одном и том же цвете: одиночный снимок часто ловит
        // подсветку, анимацию или перерисовку и приводил к лишней пересъёмке (мерцанию накладки).
        let confirmed = t.probe_next.as_ref().is_some_and(|next| {
            next.len() == rows.len() && rows.iter().zip(next).filter(|(a, b)| far(**a, **b)).count() * 4 < rows.len().max(1)
        });
        if !confirmed {
            t.probe_next = Some(rows);
            t.probe_at = Some(now + PROBE_CONFIRM);
            continue;
        }
        t.probe = Some((state, rows));
        t.probe_next = None;
        if let Some(palette) = palettes.get_mut(&key(t.hwnd)) {
            palette.stale[state] = true;
            if !palette.strip {
                palette.recapture[state] = true;
                palette.next_blind = None;
            }
            changed = true;
        }
    }
    if changed {
        post_flush();
    }
}

unsafe fn schedule_wake(s: &State) {
    let now = Instant::now();
    let mut next: Option<Instant> = None;
    let mut consider = |at: Instant| {
        if at > now {
            next = Some(next.map_or(at, |current| current.min(at)));
        }
    };
    consider(s.foreground_since + ACTIVATION_SETTLE);
    consider(s.theme_since + ACTIVATION_SETTLE);
    s.rechecks.iter().copied().for_each(&mut consider);
    for t in &s.targets {
        t.hidden_until.into_iter().chain(t.blind).chain(t.rejected_until).for_each(&mut consider);
        if !t.visible {
            if let Some(at) = s.shown_at.get(&key(t.hwnd)) {
                consider(*at + OPEN_ANIMATION);
            }
        }
        if t.source == Source::Uia && !t.exact && !t.asked {
            if let Some((_, at)) = s.uia_failed.get(&uia_key(t)) {
                consider(*at);
            }
        }
    }
    match next {
        Some(at) => {
            SetTimer(Some(s.control), TIMER_WAKE, at.duration_since(now).as_millis() as u32 + 1, None);
        }
        None => {
            let _ = KillTimer(Some(s.control), TIMER_WAKE);
        }
    }
}

fn wants_uia(s: &State, t: &Target) -> bool {
    t.source == Source::Uia
        && !t.exact
        && !t.asked
        && s.sizing != t.hwnd
        && s.uia_failed.get(&uia_key(t)).is_none_or(|(_, at)| Instant::now() >= *at)
}

/// Таймер перезапускается при каждой смене размера: UIA спрашиваем, когда размер устоялся.
unsafe fn schedule_uia(s: &State) {
    if s.targets.iter().any(|t| wants_uia(s, t)) {
        SetTimer(Some(s.control), TIMER_UIA, UIA_DELAY, None);
    }
}

unsafe fn send_uia(s: &mut State) {
    let jobs: Vec<usize> = (0..s.targets.len()).filter(|&i| wants_uia(s, &s.targets[i])).collect();
    for index in jobs {
        let t = &s.targets[index];
        // Свёрнутое, скрытое или спрятанное DWM окно кнопок не покажет: ответ «не найдено» был бы ложным.
        // Спросим, когда окно вернётся (sync после MINIMIZEEND, UNCLOAKED, SHOW).
        if IsHungAppWindow(t.hwnd).as_bool()
            || IsIconic(t.hwnd).as_bool()
            || !IsWindowVisible(t.hwnd).as_bool()
            || cloaked(t.hwnd)
        {
            continue;
        }
        let job = UiaJob { hwnd: key(t.hwnd), outer: t.outer, zoomed: t.zoomed, scale: scale_at(&t.outer, t.hwnd) };
        if s.uia.is_none() {
            s.uia = spawn_uia();
        }
        let Some(sender) = s.uia.as_ref() else { return };
        if sender.send(job).is_err() {
            s.uia = None;
            return;
        }
        s.targets[index].asked = true;
    }
}

unsafe fn apply_uia(s: &mut State) {
    let done = UIA_DONE.lock().map(|mut done| take(&mut *done)).unwrap_or_default();
    let now = Instant::now();
    for result in done {
        if s.uia_cache.len() > 512 {
            s.uia_cache.clear();
        }
        if s.uia_failed.len() > 512 {
            s.uia_failed.clear();
        }
        let uia = (result.hwnd, width(result.outer), height(result.outer), result.zoomed);
        match result.area {
            // Окно сдвинулось или сменило размер, пока шёл обход: координаты кнопок не к тому углу.
            // Ничего не запоминаем, sync спросит заново.
            _ if result.moved => {}
            Some(area) => {
                s.uia_cache.insert(uia, Offsets::new(area, result.outer));
                s.uia_failed.remove(&uia);
            }
            // Не нашли: не запоминаем навсегда (раньше так окно оставалось без светофоров до смены
            // размера), а повторяем с растущей паузой.
            None => {
                let fails = s.uia_failed.get(&uia).map_or(0, |(fails, _)| *fails);
                let delay = UIA_RETRY.get(fails as usize).copied().unwrap_or(UIA_RETRY_LAST);
                s.uia_failed.insert(uia, (fails + 1, now + delay));
            }
        }
        if let Some(index) = s.find(HWND(result.hwnd as *mut c_void)) {
            let t = &mut s.targets[index];
            t.asked = false;
            t.exact = false;
        }
    }
}

// ---------------- мышь ----------------

enum Action {
    Button(HWND, usize),
    Drag(HWND, POINT),
    Activate(HWND),
    Zoom(HWND),
    Menu(HWND, POINT),
}

unsafe fn pointer(s: &mut State, overlay: HWND, position: Option<POINT>) -> Option<Action> {
    let index = s.find_overlay(overlay)?;
    let t = &mut s.targets[index];
    let layout = t.painted.as_ref()?.layout;
    // Перетаскивание отдаём окну, только когда мышь сдвинулась с зажатой кнопкой: после простого
    // щелчка цикл перемещения Windows не должен остаться висеть.
    if let (Some(start), Some(point), Some(placed)) = (t.drag, position, t.placed) {
        let screen = POINT { x: placed.left + point.x, y: placed.top + point.y };
        if (screen.x - start.x).abs() > GetSystemMetrics(SM_CXDRAG)
            || (screen.y - start.y).abs() > GetSystemMetrics(SM_CYDRAG)
        {
            t.drag = None;
            return Some(Action::Drag(t.hwnd, start));
        }
        return None;
    }
    let (hover, hot) = match position {
        Some(point) => (layout.in_group(point), layout.button_at(point)),
        None => (t.pressed.is_some(), None),
    };
    match position {
        Some(_) if !t.tracking => {
            let mut event = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: overlay,
                dwHoverTime: 0,
            };
            t.tracking = TrackMouseEvent(&mut event).is_ok();
        }
        None => t.tracking = false,
        _ => {}
    }
    if hover != t.hover || hot != t.hot {
        t.hover = hover;
        t.hot = hot;
        restyle(t);
    }
    None
}

unsafe fn press(s: &mut State, overlay: HWND, point: POINT) -> Option<Action> {
    let index = s.find_overlay(overlay)?;
    let t = &mut s.targets[index];
    let layout = t.painted.as_ref()?.layout;
    let placed = t.placed?;
    if let Some(button) = layout.button_at(point) {
        t.pressed = Some(button);
        t.hot = Some(button);
        t.hover = true;
        SetCapture(overlay);
        restyle(t);
        return None;
    }
    let target = t.hwnd;
    let screen = POINT { x: placed.left + point.x, y: placed.top + point.y };
    let now = Instant::now();
    let double = s.last_down.is_some_and(|(at, last, window)| {
        window == target
            && now.duration_since(at) <= Duration::from_millis(GetDoubleClickTime() as u64)
            && (last.x - screen.x).abs() <= GetSystemMetrics(SM_CXDOUBLECLK)
            && (last.y - screen.y).abs() <= GetSystemMetrics(SM_CYDOUBLECLK)
    });
    if double {
        s.last_down = None;
        return Some(Action::Zoom(target));
    }
    s.last_down = Some((now, screen, target));
    s.targets[index].drag = Some(screen);
    SetCapture(overlay);
    None
}

unsafe fn release(s: &mut State, overlay: HWND, point: POINT) -> Option<Action> {
    let index = s.find_overlay(overlay)?;
    let t = &mut s.targets[index];
    if t.drag.take().is_some() {
        // Щелчок по заголовку без движения: окно просто становится активным.
        return Some(Action::Activate(t.hwnd));
    }
    let pressed = t.pressed.take()?;
    let layout = t.painted.as_ref()?.layout;
    let hit = layout.button_at(point);
    t.hot = hit;
    t.hover = layout.in_group(point);
    restyle(t);
    if hit != Some(pressed) {
        return None;
    }
    if pressed == 1 {
        // Сворачивание играет анимацию джинна: накладку убираем сразу, чтобы она не висела над ней.
        hide(t);
        t.hidden_until = Some(Instant::now() + Duration::from_millis(800));
    }
    Some(Action::Button(t.hwnd, pressed))
}

unsafe fn menu_target(s: &State, overlay: HWND, point: POINT) -> Option<Action> {
    let t = &s.targets[s.find_overlay(overlay)?];
    let layout = t.painted.as_ref()?.layout;
    let placed = t.placed?;
    layout.button_at(point).is_none().then(|| {
        Action::Menu(t.hwnd, POINT { x: placed.left + point.x, y: placed.top + point.y })
    })
}

unsafe fn zoom(target: HWND) {
    let style = WINDOW_STYLE(GetWindowLongW(target, GWL_STYLE) as u32);
    if !style.contains(WS_MAXIMIZEBOX) {
        return;
    }
    let command = if IsZoomed(target).as_bool() { SC_RESTORE } else { SC_MAXIMIZE };
    let _ = PostMessageW(Some(target), WM_SYSCOMMAND, WPARAM(command as usize), LPARAM(0));
    let _ = SetForegroundWindow(target);
}

/// Выполняется вне занятого состояния: команды могут вызвать наши же обработчики.
unsafe fn perform(action: Action) {
    let target = match action {
        Action::Button(target, _)
        | Action::Drag(target, _)
        | Action::Activate(target)
        | Action::Zoom(target)
        | Action::Menu(target, _) => target,
    };
    if !IsWindow(Some(target)).as_bool() || IsHungAppWindow(target).as_bool() {
        return;
    }
    let enabled = IsWindowEnabled(target).as_bool();
    match action {
        Action::Button(_, 0) if enabled => crate::winlist::close(key(target)),
        Action::Button(_, 1) if enabled => crate::winlist::minimize(key(target)),
        Action::Button(_, _) | Action::Zoom(_) if enabled => zoom(target),
        Action::Drag(_, point) => {
            if GetForegroundWindow() != target {
                let _ = SetForegroundWindow(target);
            }
            let _ = ReleaseCapture();
            let _ = PostMessageW(Some(target), WM_SYSCOMMAND, WPARAM(SC_DRAGMOVE), point_param(point));
        }
        Action::Activate(_) => {
            if GetForegroundWindow() != target {
                let _ = SetForegroundWindow(target);
            }
        }
        Action::Menu(_, point) => {
            let _ = SetForegroundWindow(target);
            let _ = PostMessageW(Some(target), WM_POPUPSYSTEMMENU, WPARAM(0), point_param(point));
        }
        _ => {}
    }
}

unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_DPICHANGED => {}
        WM_MOUSEMOVE => {
            if let Some(action) = with_state(|s| pointer(s, hwnd, Some(point(lp)))).flatten() {
                perform(action);
            }
        }
        WM_MOUSELEAVE => {
            with_state(|s| pointer(s, hwnd, None));
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            if let Some(action) = with_state(|s| press(s, hwnd, point(lp))).flatten() {
                perform(action);
            }
        }
        WM_LBUTTONUP => {
            let action = with_state(|s| release(s, hwnd, point(lp))).flatten();
            if GetCapture() == hwnd { let _ = ReleaseCapture(); }
            if let Some(action) = action {
                perform(action);
            }
        }
        WM_RBUTTONUP => {
            if let Some(action) = with_state(|s| menu_target(s, hwnd, point(lp))).flatten() {
                perform(action);
            }
        }
        WM_CANCELMODE | WM_CAPTURECHANGED => {
            if msg == WM_CANCELMODE && GetCapture() == hwnd {
                let _ = ReleaseCapture();
            }
            with_state(|s| {
                if let Some(index) = s.find_overlay(hwnd) {
                    let t = &mut s.targets[index];
                    t.drag = None;
                    if t.pressed.take().is_some() {
                        restyle(t);
                    }
                }
            });
        }
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    LRESULT(0)
}

unsafe extern "system" fn control_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_FLUSH => {
            FLUSH_POSTED.with(|posted| posted.set(false));
            with_state(|s| flush(s));
        }
        WM_UIA_DONE => {
            with_state(|s| {
                apply_uia(s);
                flush(s);
            });
        }
        WM_TIMER => match wp.0 {
            TIMER_CHECK => {
                with_state(|s| check(s));
            }
            TIMER_UIA => {
                let _ = KillTimer(Some(hwnd), TIMER_UIA);
                with_state(|s| send_uia(s));
            }
            TIMER_WAKE => {
                let _ = KillTimer(Some(hwnd), TIMER_WAKE);
                with_state(|s| flush(s));
            }
            _ => {}
        },
        WM_THEMECHANGED => {
            with_state(|s| theme_changed(s, true));
        }
        WM_DWMCOLORIZATIONCOLORCHANGED | WM_SYSCOLORCHANGE => {
            with_state(|s| theme_changed(s, false));
        }
        WM_SETTINGCHANGE => {
            let immersive = lp.0 != 0
                && PCWSTR(lp.0 as *const u16).to_string().is_ok_and(|name| name == "ImmersiveColorSet");
            if immersive {
                with_state(|s| theme_changed(s, true));
            }
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED => post_flush(),
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    LRESULT(0)
}

// ---------------- события окон ----------------

unsafe extern "system" fn on_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object: i32,
    child: i32,
    _thread: u32,
    _time: u32,
) {
    if event == EVENT_SYSTEM_FOREGROUND {
        if with_state(|s| on_foreground(s, hwnd)).is_none() {
            post_flush();
        }
        return;
    }
    if event == EVENT_OBJECT_REORDER {
        // Z-порядок окон верхнего уровня меняется у контейнера «рабочий стол» (объект OBJID_CLIENT),
        // поэтому общий фильтр ниже это событие отбросил бы. Окно, поднятое без активации (например
        // SetWindowPos(HWND_TOP) после неудачной активации), закрыло бы свою накладку до проверки по таймеру.
        if hwnd.0.is_null() || hwnd == GetDesktopWindow() {
            with_state(|s| {
                if s.targets.iter().any(|t| t.visible) {
                    restack(s);
                }
            });
        }
        return;
    }
    if hwnd.0.is_null() || object != OBJID_WINDOW.0 || child != CHILDID_SELF as i32 {
        return;
    }
    let handled = with_state(|s| match event {
        EVENT_OBJECT_LOCATIONCHANGE => on_location(s, hwnd),
        EVENT_SYSTEM_MOVESIZESTART => s.sizing = hwnd,
        EVENT_SYSTEM_MOVESIZEEND => {
            if s.sizing == hwnd {
                s.sizing = HWND::default();
            }
            if s.find(hwnd).is_some() {
                // Mica зависит от места окна: цвет заголовка уточним по полоске.
                let state = (hwnd == s.foreground) as usize;
                if let Some(palette) = s.palettes.get_mut(&key(hwnd)) {
                    palette.stale[state] = true;
                }
                // Размер менялся: смещения от края пересчитает sync (DWM сразу, UIA следом без спешки).
                if let Some(index) = s.find(hwnd) {
                    let t = &mut s.targets[index];
                    if t.resync {
                        t.exact = false;
                    }
                }
                post_flush();
            }
        }
        EVENT_SYSTEM_MINIMIZESTART | EVENT_OBJECT_CLOAKED => {
            if let Some(index) = s.find(hwnd) {
                hide(&mut s.targets[index]);
            }
        }
        EVENT_SYSTEM_MINIMIZEEND | EVENT_OBJECT_UNCLOAKED => {
            if window_animations() || event == EVENT_OBJECT_UNCLOAKED {
                s.shown_at.insert(key(hwnd), Instant::now());
            }
            if s.find(hwnd).is_none() && (s.all || hwnd == s.foreground) && !s.pending.contains(&hwnd) {
                s.pending.push(hwnd);
            }
            // Окно, развёрнутое из дока (джинн), Windows иногда не активирует, и его поднимают позже.
            s.recheck_soon();
            post_flush();
        }
        EVENT_OBJECT_SHOW => {
            // Отслеживаемое окно уже было видно (при скрытии мы его отпускаем): повторный показ не мигает.
            if WINDOW_STYLE(GetWindowLongW(hwnd, GWL_STYLE) as u32).contains(WS_CHILD) {
                return;
            }
            if s.find(hwnd).is_some() {
                restack(s);
                s.recheck_soon();
                post_flush();
                return;
            }
            s.shown_at.insert(key(hwnd), Instant::now());
            if (s.all || hwnd == s.foreground) && !s.pending.contains(&hwnd) {
                s.pending.push(hwnd);
            }
            restack(s);
            post_flush();
        }
        EVENT_OBJECT_HIDE => {
            if let Some(index) = s.find(hwnd) {
                remove(s, index);
            }
        }
        EVENT_OBJECT_DESTROY => {
            if let Some(index) = s.find(hwnd) {
                remove(s, index);
            }
            s.palettes.remove(&key(hwnd));
            s.shown_at.remove(&key(hwnd));
        }
        EVENT_OBJECT_REORDER => {
            if s.targets.iter().any(|t| t.visible) {
                restack(s);
            }
        }
        _ => {}
    });
    if handled.is_none() {
        post_flush();
    }
}

const GLOBAL_EVENTS: [(u32, u32, bool); 5] = [
    // Смену активного окна слушаем и у своего процесса: окна AquaShell тоже делают чужие окна неактивными.
    (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, false),
    (EVENT_SYSTEM_MOVESIZESTART, EVENT_SYSTEM_MOVESIZEEND, true),
    (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND, true),
    (EVENT_OBJECT_DESTROY, EVENT_OBJECT_REORDER, true),
    (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED, true),
];

// ---------------- UI Automation в своём потоке ----------------

struct UiaJob {
    hwnd: isize,
    outer: RECT,
    zoomed: bool,
    scale: f32,
}

struct UiaDone {
    hwnd: isize,
    outer: RECT,
    zoomed: bool,
    area: Option<RECT>,
    /// Окно сдвинулось за время обхода: ответ не годится.
    moved: bool,
}

static UIA_DONE: Mutex<Vec<UiaDone>> = Mutex::new(Vec::new());
static UIA_NOTIFY: AtomicIsize = AtomicIsize::new(0);

fn spawn_uia() -> Option<Sender<UiaJob>> {
    let (sender, receiver) = channel();
    match std::thread::Builder::new().name("trafficlights-uia".into()).spawn(move || uia_thread(receiver)) {
        Ok(_) => Some(sender),
        Err(err) => {
            crate::log(&format!("Светофоры: не удалось запустить поток UI Automation ({err})"));
            None
        }
    }
}

fn uia_thread(receiver: Receiver<UiaJob>) {
    let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
    let finder = unsafe { Finder::new() };
    if let Err(err) = &finder {
        crate::log(&format!("Светофоры: UI Automation недоступна ({err})"));
    }
    while let Ok(job) = receiver.recv() {
        let mut jobs = vec![job];
        while let Ok(job) = receiver.try_recv() {
            jobs.retain(|old| old.hwnd != job.hwnd);
            jobs.push(job);
        }
        for job in jobs {
            let area = finder.as_ref().ok().and_then(|finder| unsafe { finder.find(&job) });
            let moved = unsafe {
                let mut now = RECT::default();
                GetWindowRect(HWND(job.hwnd as *mut c_void), &mut now).is_ok() && now != job.outer
            };
            if let Ok(mut done) = UIA_DONE.lock() {
                done.push(UiaDone { hwnd: job.hwnd, outer: job.outer, zoomed: job.zoomed, area, moved });
            }
            let notify = UIA_NOTIFY.load(Ordering::Acquire);
            if notify != 0 {
                unsafe {
                    let _ = PostMessageW(Some(HWND(notify as *mut c_void)), WM_UIA_DONE, WPARAM(0), LPARAM(0));
                }
            }
        }
    }
    drop(finder);
    if com {
        unsafe { CoUninitialize() };
    }
}

struct Finder {
    client: IUIAutomation2,
    cache: IUIAutomationCacheRequest,
    all: IUIAutomationCondition,
}

impl Finder {
    unsafe fn new() -> Result<Self> {
        let client: IUIAutomation2 = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
        client.SetConnectionTimeout(300)?;
        client.SetTransactionTimeout(400)?;
        let cache = client.CreateCacheRequest()?;
        for property in [
            UIA_BoundingRectanglePropertyId, UIA_ControlTypePropertyId, UIA_NamePropertyId, UIA_AutomationIdPropertyId,
        ] {
            cache.AddProperty(property)?;
        }
        let all = client.CreateTrueCondition()?;
        Ok(Self { client, cache, all })
    }

    /// Обходит дерево только там, где элементы задевают верхнюю правую полосу окна: в содержимое
    /// страниц Chromium и в остальную часть окна не спускаемся.
    unsafe fn find(&self, job: &UiaJob) -> Option<RECT> {
        let hwnd = HWND(job.hwnd as *mut c_void);
        if !IsWindow(Some(hwnd)).as_bool() || IsHungAppWindow(hwnd).as_bool() {
            return None;
        }
        let started = Instant::now();
        let outer = job.outer;
        let px = |v: f32| (v * job.scale).round() as i32;
        let strip = RECT { left: outer.right - px(420.0), top: outer.top - 4, right: outer.right + 4, bottom: outer.top + px(96.0) };
        let root = self.client.ElementFromHandleBuildCache(hwnd, &self.cache).ok()?;
        let mut queue: VecDeque<(IUIAutomationElement, u32)> = VecDeque::from([(root, 0)]);
        let mut found: Vec<(usize, RECT)> = Vec::new();
        let mut visited = 0;
        while let Some((element, depth)) = queue.pop_front() {
            if visited > 500 || started.elapsed() > Duration::from_millis(700) {
                break;
            }
            let Ok(children) = element.FindAllBuildCache(TreeScope_Children, &self.all, &self.cache) else { continue };
            for index in 0..children.Length().unwrap_or(0) {
                let Ok(child) = children.GetElement(index) else { continue };
                visited += 1;
                let rect = child.CachedBoundingRectangle().unwrap_or_default();
                let blank = empty(rect);
                if !blank && !intersects(rect, strip) {
                    continue;
                }
                if let Some(kind) = classify(&child) {
                    if !blank {
                        found.push((kind, rect));
                    }
                    continue;
                }
                if depth < 14 {
                    queue.push_back((child, depth + 1));
                }
            }
        }
        pick(&found, outer, job.scale)
    }
}

unsafe fn classify(element: &IUIAutomationElement) -> Option<usize> {
    if element.CachedControlType().ok()? != UIA_ButtonControlTypeId {
        return None;
    }
    let text = |value: Result<windows::core::BSTR>| {
        value.map(|text| String::from_utf16_lossy(&text).trim().to_lowercase()).unwrap_or_default()
    };
    button_kind(&text(element.CachedName()), &text(element.CachedAutomationId()))
}

/// 0: закрыть, 1: свернуть, 2: развернуть или восстановить.
/// UIA providers use spelling variants and separators in AutomationId.
fn caption_automation_id(id: &str) -> Option<usize> {
    let compact: String = id.chars().filter(|c| !matches!(c, '-' | '_' | ' ')).collect();
    if compact.contains("minimize") || compact.contains("minimise") {
        Some(1)
    } else if compact.contains("maximize") || compact.contains("maximise") || compact.contains("restore") {
        Some(2)
    } else if compact == "close" || compact.contains("closebutton") || compact.contains("closewindowbutton") {
        Some(0)
    } else {
        None
    }
}

#[cfg(test)]
#[test]
fn qa27_trafficlights_uia_caption_id_variants() {
    assert_eq!(caption_automation_id("part_close_button"), Some(0));
    assert_eq!(caption_automation_id("close-window-button"), Some(0));
    assert_eq!(caption_automation_id("caption-minimise"), Some(1));
    assert_eq!(caption_automation_id("maximise_button"), Some(2));
    assert_eq!(caption_automation_id("restore-down"), Some(2));
    assert_eq!(caption_automation_id("close-document"), None);
}


fn button_kind(name: &str, id: &str) -> Option<usize> {
    const CLOSE: [&str; 4] = ["close", "закрыть", "close window", "закрыть окно"];
    const MINIMIZE: [&str; 4] = ["minimize", "minimise", "свернуть", "свернуть окно"];
    const ZOOM: [&str; 10] = [
        "maximize", "maximise", "restore", "restore down", "развернуть", "восстановить", "свернуть в окно",
        "развернуть окно", "восстановить окно", "восстановить размер",
    ];
    if CLOSE.contains(&name) {
        Some(0)
    } else if MINIMIZE.contains(&name) {
        Some(1)
    } else if ZOOM.contains(&name) {
        Some(2)
    } else {
        caption_automation_id(id)
    }
}

/// Кнопка закрытия у правого края и рядом с ней в той же строке свернуть и развернуть.
fn pick(found: &[(usize, RECT)], outer: RECT, scale: f32) -> Option<RECT> {
    let px = |v: f32| (v * scale).round() as i32;
    let close = found
        .iter()
        .filter(|(kind, rect)| *kind == 0 && rect.right >= outer.right - px(40.0) && rect.top <= outer.top + px(48.0))
        .max_by_key(|(_, rect)| rect.right)?
        .1;
    let row = height(close);
    let same_row = |rect: &RECT| (rect.bottom.min(close.bottom) - rect.top.max(close.top)) * 2 >= row;
    let left_of = |kind: usize, edge: i32| {
        found
            .iter()
            .filter(|(k, rect)| *k == kind && same_row(rect) && rect.right <= edge + px(4.0) && rect.left >= edge - px(120.0))
            .max_by_key(|(_, rect)| rect.right)
            .map(|(_, rect)| *rect)
    };
    let zoom = left_of(2, close.left);
    let minimize = left_of(1, zoom.map_or(close.left, |rect| rect.left));
    if zoom.is_none() && minimize.is_none() {
        return None;
    }
    let mut area = close;
    for rect in [zoom, minimize].into_iter().flatten() {
        area.left = area.left.min(rect.left);
        area.top = area.top.min(rect.top);
        area.right = area.right.max(rect.right);
        area.bottom = area.bottom.max(rect.bottom);
    }
    (width(area) <= px(360.0) && height(area) >= px(14.0) && height(area) <= px(90.0)).then_some(area)
}

// ---------------- запуск и остановка ----------------

unsafe fn register(hinst: HINSTANCE, name: PCWSTR, proc_: WNDPROC) -> Result<()> {
    let class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: proc_,
        hInstance: hinst,
        hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
        lpszClassName: name,
        ..Default::default()
    };
    if RegisterClassExW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
        return Err(Error::from_thread());
    }
    Ok(())
}

unsafe fn create_state(hinst: HINSTANCE, all: bool) -> Result<State> {
    register(hinst, CLASS, Some(overlay_proc))?;
    register(hinst, CONTROL_CLASS, Some(control_proc))?;
    let control = CreateWindowExW(
        WS_EX_TOOLWINDOW, CONTROL_CLASS, PCWSTR::null(), WS_POPUP, 0, 0, 0, 0, None, None, Some(hinst), None,
    )?;
    let mut hooks = Vec::new();
    for (first, last, skip_own) in GLOBAL_EVENTS {
        let flags = if skip_own { WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS } else { WINEVENT_OUTOFCONTEXT };
        match Hook::new(first, last, 0, flags) {
            Ok(hook) => hooks.push(hook),
            Err(err) => crate::log(&format!("Светофоры: не удалось подписаться на события {first:#x} ({err})")),
        }
    }
    if hooks.is_empty() {
        let _ = DestroyWindow(control);
        return Err(Error::from_thread());
    }
    CONTROL.with(|cell| cell.set(key(control)));
    UIA_NOTIFY.store(key(control), Ordering::Release);
    SetTimer(Some(control), TIMER_CHECK, CHECK_EVERY, None);
    let foreground = GetForegroundWindow();
    Ok(State {
        hinst,
        control,
        _hooks: hooks,
        process_hooks: HashMap::new(),
        targets: Vec::new(),
        pending: Vec::new(),
        palettes: HashMap::new(),
        uia_cache: HashMap::new(),
        uia_failed: HashMap::new(),
        shown_at: HashMap::new(),
        rechecks: Vec::new(),
        theme_since: Instant::now() - ACTIVATION_SETTLE,
        elevated: HashMap::new(),
        self_elevated: token_elevated(GetCurrentProcess()).unwrap_or(false),
        all,
        foreground,
        previous: HWND::default(),
        foreground_since: Instant::now() - ACTIVATION_SETTLE,
        sizing: HWND::default(),
        exclusive: false,
        uia: None,
        last_down: None,
        ticks: 0,
    })
}

fn stop(hinst: HINSTANCE) {
    let Some(state) = STATE.with(|cell| cell.try_borrow_mut().ok().and_then(|mut guard| guard.take())) else {
        return;
    };
    CONTROL.with(|cell| cell.set(0));
    FLUSH_POSTED.with(|posted| posted.set(false));
    UIA_NOTIFY.store(0, Ordering::Release);
    let State { control, targets, _hooks, process_hooks, .. } = state;
    drop(process_hooks);
    drop(_hooks);
    unsafe {
        for t in targets {
            let _ = DestroyWindow(t.overlay);
        }
        let _ = KillTimer(Some(control), TIMER_CHECK);
        let _ = DestroyWindow(control);
        let _ = UnregisterClassW(CLASS, Some(hinst));
        let _ = UnregisterClassW(CONTROL_CLASS, Some(hinst));
    }
}

pub fn start(hinst: HINSTANCE) {
    INSTANCE.with(|instance| instance.set(Some(hinst)));
    reload_settings();
}

/// Ключи: traffic_lights (вкл. по умолчанию), traffic_lights_all (все окна, вкл. по умолчанию;
/// 0: только активное окно), traffic_lights_console (консоли: 0 выкл., 1 всегда, пусто: авто с
/// проверкой ровного заголовка).
pub fn reload_settings() {
    let Some(hinst) = INSTANCE.with(Cell::get) else {
        return;
    };
    let enabled = crate::setting("traffic_lights").as_deref() != Some("0");
    let all = crate::setting("traffic_lights_all").as_deref() != Some("0");
    let console = match crate::setting("traffic_lights_console").as_deref() {
        Some("0") => CONSOLE_OFF,
        Some("1") => CONSOLE_FORCED,
        _ => CONSOLE_AUTO,
    };
    let console_before = CONSOLE_MODE.swap(console, Ordering::Relaxed);
    if !enabled {
        stop(hinst);
        return;
    }
    let exists = STATE.with(|cell| cell.try_borrow().map(|state| state.is_some()).unwrap_or(true));
    if !exists {
        match unsafe { create_state(hinst, all) } {
            Ok(state) => STATE.with(|cell| *cell.borrow_mut() = Some(state)),
            Err(err) => {
                crate::log(&format!("Не удалось запустить светофоры ({err})"));
                return;
            }
        }
        with_state(|s| unsafe { rescan(s) });
    } else {
        with_state(|s| unsafe {
            if console != console_before {
                // Режим консолей сменился: выключенные убираем, остальным заново снимаем цвет.
                let mut index = 0;
                while index < s.targets.len() {
                    if s.targets[index].console && console == CONSOLE_OFF {
                        remove(s, index);
                    } else {
                        let t = &mut s.targets[index];
                        t.rejected_until = None;
                        t.rejected_noted = false;
                        index += 1;
                    }
                }
                rescan(s);
            }
            if s.all != all {
                s.all = all;
                if !all {
                    let foreground = s.foreground;
                    let mut index = 0;
                    while index < s.targets.len() {
                        if s.targets[index].hwnd != foreground {
                            remove(s, index);
                        } else {
                            index += 1;
                        }
                    }
                }
                rescan(s);
            }
        });
    }
    post_flush();
}

/// Кадров анимации у светофоров нет: всё делают события окон и таймеры окна-диспетчера.
pub fn wants_frames() -> bool {
    false
}

/// Текущий кадр накладки окна для анимации джинна: (экранный прямоугольник накладки, ширина, высота,
/// премультиплицированный BGRA). Накладка может быть спрятана (окно свёрнуто): берём то, что рисовали
/// последний раз, но без наведения и нажатия.
pub(crate) fn overlay_image(hwnd: isize) -> Option<(RECT, i32, i32, Vec<u8>)> {
    with_state(|s| {
        let t = s.targets.iter_mut().find(|t| t.hwnd.0 as isize == hwnd)?;
        let area = t.placed?;
        let look = t.painted.as_ref()?;
        let (w, h) = (width(area), height(area));
        if w <= 0 || h <= 0 || look.layout.width != w || look.layout.height != h {
            return None;
        }
        let pixels: Vec<u32> = if look.hover || look.pressed.is_some() {
            let mut plain = look.clone();
            plain.hover = false;
            plain.pressed = None;
            let mut pixels = vec![0u32; (w * h) as usize];
            paint(&mut pixels, &plain);
            pixels
        } else {
            let surface = t.surface.as_mut().filter(|surface| surface.width == w && surface.height == h)?;
            surface.pixels().to_vec()
        };
        let bytes = pixels.iter().flat_map(|pixel| pixel.to_le_bytes()).collect();
        Some((area, w, h, bytes))
    })
    .flatten()
}

/// Прячет накладку окна на время анимации джинна (on) и возвращает после неё. Если конец анимации
/// потеряется, накладка вернётся сама через ANIMATION_HOLD.
pub(crate) fn suspend(hwnd: isize, on: bool) {
    with_state(|s| unsafe {
        let Some(index) = s.targets.iter().position(|t| t.hwnd.0 as isize == hwnd) else { return };
        let t = &mut s.targets[index];
        if on {
            t.hidden_until = Some(Instant::now() + ANIMATION_HOLD);
            hide(t);
        } else if t.hidden_until.take().is_some() {
            post_flush();
        }
    });
}

pub fn frame() {}

pub fn shutdown() {
    if let Some(hinst) = INSTANCE.with(Cell::take) {
        stop(hinst);
    }
}
