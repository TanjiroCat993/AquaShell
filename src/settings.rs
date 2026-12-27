//! Окно настроек AquaShell в стиле «Параметров» Windows 11: слева поиск и разделы, справа карточки.
//! Разделы: чёлка, док, строка меню, пункт управления, стекло, экран блокировки, обои, светофоры,
//! обновления, об AquaShell. Своё окно и своя отрисовка
//! (D3D11 + DirectComposition + D2D), фон из жидкого стекла (шейдер дока), свои контролы на пружинах.
//! Состояние в thread_local, всё на UI-потоке. В покое кадров нет: рисуем, только пока идут пружины,
//! приходит фон или двигается мышь.
//!
//! Открытие за один кадр: устройство D3D общее на поток (gfx), шейдеры стекла из кэша процесса
//! (dockglass), первый кадр с нейтральным фоном рисуем до показа. Захват WGC (Backdrop) запускается после
//! анимации появления, чтобы ожидание разрешения на захват не задерживало и не дёргало окно.
//!
//! Каждая запись настройки сразу зовёт crate::settings_changed(): модули перечитывают ключи на лету.
//! Плашка «Применится после перезапуска» только для ключей, которые без перезапуска не применить.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::mem::ManuallyDrop;
#[cfg(not(test))]
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use windows::core::{w, Interface, Result, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_numerics::{Matrix3x2, Vector2};

use crate::anim::{lerp, Spring};
use crate::calls::{Hotkey, DISCORD_LEAVE_KEY, DISCORD_MIC_KEY, DISCORD_OUT_KEY};
use crate::dockglass::{Backdrop, DockGlass, DockParams, WM_APP_BACKDROP};
use crate::gfx::{color, rect, Gfx};

const CLASS: PCWSTR = w!("AquaShellSettings");
/// Внутреннее: закрыть сразу (после паники). Шлётся только своему окну.
const WM_SET_KILL: u32 = 0x8000 + 0x3F2;
/// Внутреннее: фоновый поток узнал, включён ли автозапуск (WPARAM 1/0).
const WM_SET_AUTOSTART: u32 = 0x8000 + 0x3F3;
/// нет в включённых features крейта windows (UI_Controls)
const WM_MOUSELEAVE: u32 = 0x02A3;
/// таймер кадров на время перетаскивания окна (общий цикл в это время стоит в модальном цикле Windows)
const T_DRAG: usize = 1;
/// таймер: спрятать полосу прокрутки после паузы (одноразовый)
const T_SBAR: usize = 2;
/// таймер: перерисовать статус обновлений, пока открыт раздел «Обновления»
const T_UPD: usize = 3;
/// частота захвата фона в покое и при перетаскивании
const IDLE_FPS: u32 = 4;
const DRAG_FPS: u32 = 60;

// Раскладка в логических пикселях панели (умножаются на dpi).
const PW: f32 = 980.0;
const PH: f32 = 680.0;
/// запас вокруг панели под тень шейдера
const MARGIN: f32 = 26.0;
const RADIUS: f32 = 22.0;
/// зона перетаскивания сверху
const HEADER: f32 = 48.0;
/// правый край сайдбара
const SIDE_R: f32 = 280.0;
/// строка поиска над списком разделов
const SEARCH_TOP: f32 = 56.0;
const SEARCH_H: f32 = 36.0;
const SIDE_TOP: f32 = 104.0;
const SIDE_STEP: f32 = 40.0;
const SIDE_ITEM_H: f32 = 36.0;
/// поле контента
const CL: f32 = SIDE_R + 24.0;
const CR: f32 = PW - 32.0;
const VIEW_TOP: f32 = 76.0;
const ROW_H: f32 = 56.0;
const ROW_CAP_H: f32 = 68.0;
const ROW_CAPTURE_H: f32 = 96.0;
/// строка набора иконок: превью 64 px
const ROW_PACK_H: f32 = 84.0;
const PACK_PREV: f32 = 64.0;
const PADX: f32 = 16.0;
/// значок слева в строке карточки: ширина места под него
const ICON_W: f32 = 36.0;
const CARD_R: f32 = 8.0;
const GROUP_GAP: f32 = 20.0;
/// высота подзаголовка группы карточек
const HEAD_H: f32 = 36.0;
const SL_W: f32 = 220.0;
const VAL_W: f32 = 60.0;
/// светофор: кружки 12 px через 20 px, как в macOS
const LIGHT_X0: f32 = 26.0;
const LIGHT_Y: f32 = 26.0;
const LIGHT_GAP: f32 = 20.0;
const LIGHT_R: f32 = 6.0;
const BANNER_H: f32 = 40.0;
/// выпадающий список: высота капсулы
const DROP_H: f32 = 28.0;
/// кружки акцента: шаг и радиус
const ACC_STEP: f32 = 24.0;
const ACC_R: f32 = 8.0;
/// меню выпадающего списка
const POP_ITEM_H: f32 = 26.0;
const POP_PAD: f32 = 5.0;
const POP_R: f32 = 10.0;
const POP_CHECK_W: f32 = 24.0;
/// полоса прокрутки (правый край панели)
const SB_X0: f32 = PW - 13.0;
const SB_X1: f32 = PW - 3.0;
/// «жидкость» стекла: матовое, но живое

const BLUE: (f32, f32, f32) = (0.039, 0.518, 1.0);
const RED: (f32, f32, f32) = (1.0, 0.271, 0.227);
const VERSION: &str = env!("CARGO_PKG_VERSION");

// Разделы. Номера постоянные (их передают в open): 0-2 как раньше, дальше по порядку в сайдбаре.
pub const SECTION_NOTCH: usize = 0;
pub const SECTION_DOCK: usize = 1;
pub const SECTION_MENUBAR: usize = 2;
pub const SECTION_CCENTER: usize = 3;
pub const SECTION_GLASS: usize = 4;
pub const SECTION_LOCK: usize = 5;
pub const SECTION_WALLPAPER: usize = 6;
pub const SECTION_LIGHTS: usize = 7;
pub const SECTION_UPDATES: usize = 8;
pub const SECTION_ABOUT: usize = 9;
pub const SECTION_ICONS: usize = 10;
pub const SECTION_PLUGINS: usize = 11;
const N_SEC: usize = 12;
const SECTIONS: [&str; N_SEC] = ["Чёлка", "Док", "Строка меню", "Пункт управления", "Liquid Glass", "Экран блокировки", "Обои", "Светофоры", "Обновления", "Об AquaShell", "Иконки", "Плагины"];
/// значки Segoe Fluent Icons
const SECTION_GLYPH: [u16; N_SEC] = [0xE7F4, 0xE8A9, 0xE700, 0xE9E9, 0xE790, 0xE72E, 0xE91B, 0xE8A7, 0xE895, 0xE946, 0xECAA, 0xEA86];
/// порядок разделов в сайдбаре сверху вниз
const SIDEBAR: [usize; N_SEC] = [
    SECTION_NOTCH, SECTION_DOCK, SECTION_ICONS, SECTION_MENUBAR, SECTION_CCENTER, SECTION_GLASS, SECTION_LOCK, SECTION_WALLPAPER, SECTION_LIGHTS, SECTION_PLUGINS, SECTION_UPDATES, SECTION_ABOUT,
];
const BANNER_TEXT: &str = "Применится после перезапуска";
const LOCKSCREEN_PREVIEW: &str = "Показать";

thread_local! {
    static STATE: RefCell<Option<St>> = const { RefCell::new(None) };
    static CLASS_OK: Cell<bool> = const { Cell::new(false) };
    /// фон пришёл, пока состояние было занято
    static LOST_BACKDROP: Cell<bool> = const { Cell::new(false) };
    /// просьба перечитать настройки пришла, пока состояние было занято
    static LOST_RELOAD: Cell<bool> = const { Cell::new(false) };
    /// значения на момент первого открытия: с ними сравниваем, нужна ли перезагрузка
    static BASELINE: RefCell<Option<Values>> = const { RefCell::new(None) };
}

// ---------------- ключи и значения ----------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GlassStyle {
    Liquid,
    Frosted,
    Plain,
}

const GLASS_MODE_KEY: &str = "glass_mode";

const LIQUID_KEYS: [&str; 3] = ["liquid_glass_matte", "liquid_glass_transparency", "liquid_glass_blur"];
const LIQUID_DEFAULTS: [u8; 3] = [65, 15, 60];
const LIQUID_DEFAULT_PACK: u32 = 65 | (15 << 8) | (60 << 16);
#[cfg(not(test))]
static LIQUID_CACHE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(LIQUID_DEFAULT_PACK);
#[cfg(test)]
thread_local! { static LIQUID_CACHE: Cell<u32> = const { Cell::new(LIQUID_DEFAULT_PACK) }; }

fn liquid_percent(raw: Option<String>, default: u8) -> u8 {
    raw.and_then(|v| v.trim().parse::<i32>().ok()).map(|v| v.clamp(0, 100) as u8).unwrap_or(default)
}

fn liquid_tuning(get: &dyn Fn(&str) -> Option<String>) -> [u8; 3] {
    std::array::from_fn(|i| liquid_percent(get(LIQUID_KEYS[i]), LIQUID_DEFAULTS[i]))
}

/// One cached snapshot; shader rendering never reads settings.txt.
pub(crate) fn refresh_liquid_glass_cache() {
    let v = liquid_tuning(&store_get);
    let pack = v[0] as u32 | ((v[1] as u32) << 8) | ((v[2] as u32) << 16);
    #[cfg(not(test))]
    LIQUID_CACHE.store(pack, std::sync::atomic::Ordering::Release);
    #[cfg(test)]
    LIQUID_CACHE.with(|c| c.set(pack));
}

fn liquid_cached() -> u32 {
    #[cfg(not(test))]
    { LIQUID_CACHE.load(std::sync::atomic::Ordering::Acquire) }
    #[cfg(test)]
    { LIQUID_CACHE.with(Cell::get) }
}

fn liquid_component(i: usize) -> f32 { ((liquid_cached() >> (i * 8)) & 0xff) as f32 / 100.0 }
pub(crate) fn liquid_glass_matte() -> f32 { liquid_component(0) }
pub(crate) fn liquid_glass_transparency() -> f32 { liquid_component(1) }
pub(crate) fn liquid_glass_blur() -> f32 { liquid_component(2) }

impl GlassStyle {
    fn from_key(key: &str) -> Option<Self> {
        match key {
            "liquid" => Some(Self::Liquid),
            "frosted" => Some(Self::Frosted),
            "plain" => Some(Self::Plain),
            _ => None,
        }
    }

    fn choice(self) -> usize {
        match self {
            Self::Liquid => 0,
            Self::Frosted => 1,
            Self::Plain => 2,
        }
    }
}

fn legacy_glass_mode(get: &dyn Fn(&str) -> Option<String>) -> Option<GlassStyle> {
    let frosted = get("glass_frosted");
    if frosted.as_deref() == Some("1") {
        return Some(GlassStyle::Frosted);
    }
    match get("glass_everywhere").as_deref() {
        Some("0") => Some(GlassStyle::Plain),
        Some(_) => Some(GlassStyle::Liquid),
        None => frosted.map(|_| GlassStyle::Liquid),
    }
}

fn glass_mode(get: &dyn Fn(&str) -> Option<String>) -> GlassStyle {
    get(GLASS_MODE_KEY).as_deref().and_then(GlassStyle::from_key)
        .or_else(|| legacy_glass_mode(get))
        .unwrap_or(GlassStyle::Liquid)
}

fn migrate_glass_mode() {
    if store_get(GLASS_MODE_KEY).is_none() {
        if let Some(style) = legacy_glass_mode(&store_get) {
            store_set(GLASS_MODE_KEY, GLASS_MODES[style.choice()].val);
        }
    }
}

/// Стиль стекла для элемента: "menus", "preview", "settings", "about", "calendar", "sound", "ccenter", "mixer", "notify", "dialog".
pub fn glass_style(elem: &str) -> GlassStyle {
    store_get(&format!("glass_{elem}")).as_deref().and_then(GlassStyle::from_key)
        .unwrap_or_else(|| glass_mode(&store_get))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Id {
    NotchSize,
    NotchHover,
    NotchVolume,
    NotchVolumeMs,
    NotchWings,
    NotchAllScreens,
    NotchClick,
    NotchStyle,
    NotchWidth,
    NotchCalls,
    NotchMic,
    NotchOut,
    NotchLeave,
    NotchClaude,
    NotchAgents,
    DiscordId,
    DiscordRedirectCopy,
    DiscordRedirectPaste,
    DiscordConnect,
    Autostart,
    Menubar,
    MenubarAppMenus,
    MenubarDiscovery,
    MenubarReserve,
    MenubarHeight,
    DockSize,
    MagOn,
    DockMag,
    DockMode,
    DockSpacing,
    DockMargin,
    DockHideMode,
    DockHideAnim,
    DockHideDelay,
    DockMinAnim,
    DockMinAnimMs,
    DockLabels,
    DockBounce,
    DockDots,
    DockRunning,
    DockLock,
    DockSquareIcons,
    DockPreview,
    DockPreviewSize,
    DockPreviewDelay,
    DockReserve,
    DockReservePx,
    DockHideTaskbar,
    DockVisible,
    DockLiquid,
    Accent,
    GlassMode,
    LiquidMatte,
    LiquidTransparency,
    LiquidBlur,
    LiquidReset,
    GlassWindowsVisible,
    GlassMenus,
    GlassPreview,
    GlassSettings,
    GlassAbout,
    GlassCalendar,
    GlassSound,
    GlassCcenter,
    GlassMixer,
    GlassNotify,
    GlassDialog,
    TrafficLights,
    TrafficLightsAll,
    WallpaperGuard,
    WallpaperGallery,
    WallpaperMine,
    WallpaperWindows,
    UpdateCheck,
    UpdateCheckNow,
    UpdateInstall,
    IconAppearance,
    IconScope,
    IconAccentSource,
    IconCustomColor,
    IconApplyScope,
    IconPack0,
    IconPack1,
    IconPack2,
    IconPack3,
    IconPack4,
    IconPack5,
    IconPack6,
    IconPack7,
    Lockscreen,
    LockSounds,
    StartupSound,
    VolumeTick,
    LockscreenPreview,
    PluginSurround,
    PluginClaude,
    PluginDiscord,
    PluginOpenSurround,
    PluginMixer,
    PluginOpenFolder,
    OpenFolder,
    Restart,
    Exit,
    CursorDiagnostics,
    BannerRestart,
}
const N_ID: usize = Id::BannerRestart as usize + 1;

const ALL: [Id; N_ID] = {
    use Id::*;
    [
        NotchSize, NotchHover, NotchVolume, NotchVolumeMs, NotchWings, NotchAllScreens, NotchClick, NotchStyle, NotchWidth, NotchCalls, NotchMic, NotchOut, NotchLeave, NotchClaude, NotchAgents, DiscordId, DiscordRedirectCopy, DiscordRedirectPaste, DiscordConnect, Autostart, Menubar, MenubarAppMenus, MenubarDiscovery, MenubarReserve, MenubarHeight, DockSize, MagOn, DockMag,
        DockMode, DockSpacing, DockMargin, DockHideMode, DockHideAnim, DockHideDelay, DockMinAnim, DockMinAnimMs, DockLabels, DockBounce, DockDots, DockRunning, DockLock, DockSquareIcons, DockPreview, DockPreviewSize, DockPreviewDelay,
        DockReserve, DockReservePx, DockHideTaskbar, DockVisible, DockLiquid, Accent, GlassMode, LiquidMatte, LiquidTransparency, LiquidBlur, LiquidReset, GlassWindowsVisible,
        GlassMenus, GlassPreview, GlassSettings, GlassAbout, GlassCalendar, GlassSound, GlassCcenter, GlassMixer, GlassNotify, GlassDialog,
        TrafficLights, TrafficLightsAll, WallpaperGuard, WallpaperGallery, WallpaperMine, WallpaperWindows, UpdateCheck, UpdateCheckNow, UpdateInstall, IconAppearance, IconScope, IconAccentSource, IconCustomColor, IconApplyScope, IconPack0, IconPack1, IconPack2, IconPack3, IconPack4, IconPack5, IconPack6, IconPack7, Lockscreen, LockSounds, StartupSound, VolumeTick, LockscreenPreview, PluginSurround, PluginClaude, PluginDiscord, PluginOpenSurround, PluginMixer, PluginOpenFolder, OpenFolder, Restart, Exit, CursorDiagnostics, BannerRestart,
    ]
};

impl Id {
    fn idx(self) -> usize {
        self as usize
    }
    /// Номер места набора иконок (0..8), если это IconPackN.
    fn pack_slot(self) -> Option<usize> {
        let i = self.idx();
        (Id::IconPack0.idx()..=Id::IconPack7.idx()).contains(&i).then(|| i - Id::IconPack0.idx())
    }
    fn is_dock(self) -> bool {
        (Id::DockSize.idx()..=Id::DockLiquid.idx()).contains(&self.idx())
    }
}

/// Вариант выбора: значение в файле, текст в меню, текст в капсуле.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Opt {
    val: &'static str,
    menu: &'static str,
    short: &'static str,
}

const fn opt(val: &'static str, menu: &'static str, short: &'static str) -> Opt {
    Opt { val, menu, short }
}

const DOCK_MODES: [Opt; 4] = [
    opt("auto", "Авто", "Авто"),
    opt("all", "Все экраны", "Все экраны"),
    opt("primary", "Только основной", "Только основной"),
    opt("off", "Выключен", "Выключен"),
];
const DOCK_OFF: usize = 3;
/// состояние плагина (plugins.rs): ключ plugin_<id>
const PLUGIN_STATES: [Opt; 3] = [
    opt("auto", "Авто (включится, когда найдётся программа)", "Авто"),
    opt("on", "Включён", "Вкл"),
    opt("off", "Выключен", "Выкл"),
];
/// вид чёлки (island.rs, Style)
const NOTCH_STYLES: [Opt; 4] = [
    opt("classic", "Классика", "Классика"),
    opt("pill", "Пилюля (капсула чуть ниже края)", "Пилюля"),
    opt("thin", "Тонкая полоска", "Тонкая"),
    opt("activity", "Только при активности", "При активности"),
];
const HIDE_MODES: [Opt; 3] = [
    opt("always", "Всегда показывать", "Всегда показывать"),
    opt("auto", "Автоматически скрывать", "Автоматически скрывать"),
    opt("smart", "Умное скрытие (когда окно заходит на док)", "Умное скрытие"),
];
const HIDE_ANIMS: [Opt; 2] = [opt("slide", "Выезд", "Выезд"), opt("fade", "Растворение", "Растворение")];
const MIN_ANIMS: [Opt; 3] = [opt("genie", "Джинн", "Джинн"), opt("scale", "Масштаб", "Масштаб"), opt("system", "Системная", "Системная")];
const MIN_ANIM_SYSTEM: usize = 2;

const ICON_APPEARANCES: [Opt; 4] = [
    opt("normal", "Обычные — исходные цвета", "Обычные"),
    opt("light", "Светлые — светлая плитка", "Светлые"),
    opt("dark", "Тёмные — тёмная плитка", "Тёмные"),
    opt("tinted", "Тонированные — один акцентный цвет", "Тонированные"),
];
const ICON_SCOPES: [Opt; 2] = [
    opt("dock", "Только док — не менять Windows", "Только док"),
    opt("system", "Док и личные ярлыки приложений Windows", "Док и ярлыки"),
];
const ICON_ACCENT_SOURCES: [Opt; 2] = [
    opt("windows", "Акцентный цвет Windows", "Windows"),
    opt("custom", "Собственный оттенок", "Свой цвет"),
];
const GLASS_MODES: [Opt; 3] = [
    opt("liquid", "Liquid Glass", "Liquid Glass"),
    opt("frosted", "Матовое", "Матовое"),
    opt("plain", "Без стекла", "Без стекла"),
];
const GLASS_STYLES: [Opt; 4] = [
    opt("auto", "Как выбрано выше", "Как выбрано выше"),
    GLASS_MODES[0], GLASS_MODES[1], GLASS_MODES[2],
];

/// Цвета акцента как в macOS (тёмная тема): значение в файле, название, цвет. Порядок как в «Оформлении» macOS.
const ACCENTS: [(&str, &str, (f32, f32, f32)); 9] = [
    ("multicolor", "Разноцветный", BLUE),
    ("blue", "Синий", BLUE),
    ("purple", "Фиолетовый", (0.749, 0.353, 0.949)),
    ("pink", "Розовый", (1.0, 0.216, 0.373)),
    ("red", "Красный", RED),
    ("orange", "Оранжевый", (1.0, 0.624, 0.039)),
    ("yellow", "Жёлтый", (1.0, 0.839, 0.039)),
    ("green", "Зелёный", (0.188, 0.820, 0.345)),
    ("graphite", "Графит", (0.596, 0.596, 0.616)),
];
const ACCENT_DEFAULT: usize = 1;
/// клинья разноцветного кружка
const RAINBOW: [(f32, f32, f32); 7] = [(1.0, 0.271, 0.227), (1.0, 0.624, 0.039), (1.0, 0.839, 0.039), (0.188, 0.820, 0.345), BLUE, (0.749, 0.353, 0.949), (1.0, 0.216, 0.373)];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Unit {
    Pct,
    PercentPoints,
    Ms,
    Sec,
    Px,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Action,
    Hotkey,
    Toggle(bool),
    Slider { lo: f32, hi: f32, step: f32, def: f32, unit: Unit },
    Choice(&'static [Opt], usize),
    Accent,
}

#[derive(Clone, Copy, Debug)]
struct Spec {
    key: &'static str,
    kind: Kind,
    /// применяется только после перезапуска
    restart: bool,
}

fn spec(id: Id) -> Spec {
    use Id::*;
    let tg = |key: &'static str, d: bool| Spec { key, kind: Kind::Toggle(d), restart: false };
    let sl = |key: &'static str, lo: f32, hi: f32, step: f32, def: f32, unit: Unit| Spec { key, kind: Kind::Slider { lo, hi, step, def, unit }, restart: false };
    let ch = |key: &'static str, opts: &'static [Opt], def: usize| Spec { key, kind: Kind::Choice(opts, def), restart: false };
    match id {
        NotchSize => sl("size", 0.85, 1.15, 0.05, 1.0, Unit::Pct),
        NotchHover => sl("notch_hover_ms", 0.0, 600.0, 50.0, 250.0, Unit::Ms),
        NotchVolume => tg("notch_volume", true),
        NotchVolumeMs => sl("notch_volume_ms", 1000.0, 4000.0, 100.0, 1800.0, Unit::Sec),
        NotchWings => tg("notch_wings", true),
        NotchAllScreens => Spec { restart: true, ..tg("notch_all_screens", true) },
        NotchClick => tg("notch_clickthrough", true),
        NotchStyle => ch("notch_style", &NOTCH_STYLES, 0),
        NotchWidth => sl("notch_width", 0.8, 1.3, 0.05, 1.0, Unit::Pct),
        NotchCalls => tg("notch_calls", true),
        NotchClaude => tg("island_claude", true),
        NotchAgents => tg("island_agents", false),
        PluginSurround => ch("plugin_surround", &PLUGIN_STATES, 0),
        // обёртка над той же настройкой, что и переключатель в «Чёлке»
        PluginClaude => tg("", true),
        PluginMixer => tg("surround_mixer", true),
        DiscordId | DiscordRedirectCopy | DiscordRedirectPaste | DiscordConnect => Spec { key: "", kind: Kind::Action, restart: false },
        NotchMic | NotchOut | NotchLeave => Spec {
            key: match id {
                NotchMic => DISCORD_MIC_KEY,
                NotchOut => DISCORD_OUT_KEY,
                _ => DISCORD_LEAVE_KEY,
            },
            kind: Kind::Hotkey,
            restart: false,
        },
        // автозапуск живёт в реестре, не в файле
        Autostart => tg("", false),
        Menubar => Spec { restart: true, ..tg("menubar", true) },
        MenubarAppMenus => tg("menubar_app_menus", true),
        MenubarDiscovery => tg(crate::menubar::DISCOVERY_PREF, false),
        MenubarReserve => tg("menubar_reserve", true),
        MenubarHeight => sl(crate::menubar::HEIGHT_KEY, crate::menubar::MIN_HEIGHT, crate::menubar::MAX_HEIGHT, 1.0, crate::menubar::DEFAULT_HEIGHT, Unit::Px),
        DockSize => sl("dock_size", crate::dock::MIN_ICON_SIZE, 80.0, 2.0, 42.0, Unit::Px),
        MagOn => tg("dock_mag_on", true),
        // нижняя граница и умолчание зависят от размера значков (см. Values)
        DockMag => sl("dock_mag", crate::dock::MIN_ICON_SIZE, 128.0, 2.0, 74.0, Unit::Px),
        DockMode => Spec { restart: true, ..ch("dock_mode", &DOCK_MODES, 0) },
        DockSpacing => sl("dock_spacing", 0.0, 48.0, 1.0, 6.0, Unit::Px),
        DockMargin => sl("dock_margin", 0.0, crate::dock::MAX_MARGIN, 1.0, crate::dock::DEFAULT_MARGIN, Unit::Px),
        DockHideMode => ch("dock_hide_mode", &HIDE_MODES, 0),
        DockHideAnim => ch("dock_hide_anim", &HIDE_ANIMS, 0),
        DockHideDelay => sl("dock_hide_delay_ms", 0.0, 3000.0, 50.0, 1000.0, Unit::Ms),
        DockMinAnim => ch("dock_min_anim", &MIN_ANIMS, 0),
        DockMinAnimMs => sl("dock_min_anim_ms", 200.0, 1000.0, 50.0, 500.0, Unit::Ms),
        DockLabels => tg("dock_labels", true),
        DockBounce => tg("dock_bounce", true),
        DockDots => tg("dock_dots", true),
        DockRunning => tg("dock_show_running", true),
        DockLock => tg("dock_lock_icons", false),
        DockSquareIcons => tg("dock_square_icons", false),
        DockPreview => tg("dock_preview", true),
        DockPreviewSize => sl("dock_preview_size", 120.0, 360.0, 10.0, crate::preview::DEFAULT_THUMB_W, Unit::Px),
        DockPreviewDelay => sl("dock_preview_delay_ms", 0.0, 3000.0, 100.0, crate::preview::DEFAULT_DELAY_MS as f32, Unit::Ms),
        DockReserve => tg("dock_reserve", true),
        // Резерв рабочей области. По умолчанию 58 px для размера значков 42 px.
        DockReservePx => sl("dock_reserve_px", 30.0, crate::dock::MAX_RESERVE, 1.0, 58.0, Unit::Px),
        DockHideTaskbar => tg("dock_hide_taskbar", true),
        DockVisible => tg("dock_visible", false),
        DockLiquid => tg("dock_liquid", true),
        Accent => Spec { key: "ui_accent", kind: Kind::Accent, restart: false },
        GlassMode => ch(GLASS_MODE_KEY, &GLASS_MODES, 0),
        LiquidMatte => sl(LIQUID_KEYS[0], 0.0, 100.0, 1.0, LIQUID_DEFAULTS[0] as f32, Unit::PercentPoints),
        LiquidTransparency => sl(LIQUID_KEYS[1], 0.0, 100.0, 1.0, LIQUID_DEFAULTS[1] as f32, Unit::PercentPoints),
        LiquidBlur => sl(LIQUID_KEYS[2], 0.0, 100.0, 1.0, LIQUID_DEFAULTS[2] as f32, Unit::PercentPoints),
        LiquidReset => Spec { key: "", kind: Kind::Action, restart: false },
        GlassWindowsVisible => tg("glass_windows_visible", false),
        GlassMenus => ch("glass_menus", &GLASS_STYLES, 0),
        GlassPreview => ch("glass_preview", &GLASS_STYLES, 0),
        GlassSettings => ch("glass_settings", &GLASS_STYLES, 0),
        GlassAbout => ch("glass_about", &GLASS_STYLES, 0),
        GlassCalendar => ch("glass_calendar", &GLASS_STYLES, 0),
        GlassSound => ch("glass_sound", &GLASS_STYLES, 0),
        GlassCcenter => ch("glass_ccenter", &GLASS_STYLES, 0),
        GlassMixer => ch("glass_mixer", &GLASS_STYLES, 0),
        GlassNotify => ch("glass_notify", &GLASS_STYLES, 0),
        GlassDialog => ch("glass_dialog", &GLASS_STYLES, 0),
        TrafficLights => tg("traffic_lights", true),
        TrafficLightsAll => tg("traffic_lights_all", true),
        CursorDiagnostics => tg("cursor_diagnostics", false),
        // выкл только при "0": так читает wallguard.rs
        WallpaperGuard => tg("wallpaper_guard", true),
        UpdateCheck => tg("update_check", true),
        IconAppearance => ch("icon_appearance_mode", &ICON_APPEARANCES, 0),
        IconScope => ch("icon_appearance_scope", &ICON_SCOPES, 0),
        IconAccentSource => ch("icon_accent_source", &ICON_ACCENT_SOURCES, 0),
        IconCustomColor | IconApplyScope => Spec { key: "", kind: Kind::Action, restart: false },
        Lockscreen => tg(crate::lockscreen::ENABLED, true),
        LockSounds => tg(crate::lockscreen::LOCK_SOUNDS, true),
        StartupSound => tg(crate::lockscreen::STARTUP_SOUND, true),
        VolumeTick => tg(crate::sound::VOLUME_TICK, true),
        WallpaperGallery | WallpaperMine | WallpaperWindows | PluginDiscord | PluginOpenSurround | PluginOpenFolder | LockscreenPreview | UpdateCheckNow | UpdateInstall | OpenFolder | Restart | Exit | BannerRestart | IconPack0 | IconPack1 | IconPack2 | IconPack3 | IconPack4 | IconPack5 | IconPack6 | IconPack7 => Spec { key: "", kind: Kind::Action, restart: false },
    }
}

/// Варианты, которые показываем сегментами (остальные выборы: выпадающим списком).
fn is_seg(id: Id) -> bool {
    id == Id::DockHideAnim
}

#[derive(Clone, Copy, PartialEq, Debug)]
struct Values {
    /// значение каждого контрола: переключатель 0/1, слайдер число, выбор номер варианта
    v: [f32; N_ID],
    /// dock_mag записан явно (иначе он следует за размером значков)
    mag_set: bool,
    hotkeys: [Option<Hotkey>; 3],
}

impl Values {
    fn load(get: &dyn Fn(&str) -> Option<String>, autostart: bool) -> Values {
        let num = |k: &str| get(k).and_then(|v| v.trim().parse::<f32>().ok()).filter(|v| v.is_finite());
        // флаги читаем так же, как модули: «по умолчанию вкл» выключает только "0", «по умолчанию выкл» включает только "1"
        let flag = |k: &str, d: bool| match get(k) {
            Some(v) => {
                if d {
                    v.trim() != "0"
                } else {
                    v.trim() == "1"
                }
            }
            None => d,
        };
        let mut v = [0.0f32; N_ID];
        for id in ALL {
            let sp = spec(id);
            v[id.idx()] = match sp.kind {
                Kind::Toggle(_) if id == Id::Autostart => autostart as i32 as f32,
                // тот же ключ, что у «Показывать работу Claude в чёлке»
                Kind::Toggle(d) if id == Id::PluginClaude => flag("island_claude", d) as i32 as f32,
                Kind::Toggle(d) => flag(sp.key, d) as i32 as f32,
                Kind::Slider { unit: Unit::PercentPoints, def, .. } => liquid_percent(get(sp.key), def as u8) as f32,
                Kind::Slider { lo, hi, def, .. } => num(sp.key).unwrap_or(def).clamp(lo, hi),
                Kind::Choice(..) if id == Id::GlassMode => glass_mode(get).choice() as f32,
                Kind::Choice(opts, d) => {
                    // старый ключ «dock» тоже понимаем
                    let raw = if id == Id::DockMode { get("dock_mode").or_else(|| get("dock")) } else { get(sp.key) };
                    raw.and_then(|r| opts.iter().position(|o| o.val == r.trim())).unwrap_or(d) as f32
                }
                Kind::Accent => get(sp.key).and_then(|r| ACCENTS.iter().position(|a| a.0 == r.trim())).unwrap_or(ACCENT_DEFAULT) as f32,
                Kind::Action | Kind::Hotkey => 0.0,
            };
        }
        let ds = v[Id::DockSize.idx()];
        let mag = num("dock_mag");
        v[Id::DockMag.idx()] = mag.unwrap_or(ds * 1.75).clamp(ds, 128.0);
        let hotkeys = [DISCORD_MIC_KEY, DISCORD_OUT_KEY, DISCORD_LEAVE_KEY].map(|key| get(key).and_then(|v| Hotkey::parse(&v)));
        Values { v, mag_set: mag.is_some(), hotkeys }
    }

    fn hotkey(&self, id: Id) -> Option<Hotkey> {
        self.hotkeys[id.idx() - Id::NotchMic.idx()]
    }

    fn set_hotkey(&mut self, id: Id, key: Option<Hotkey>) {
        self.hotkeys[id.idx() - Id::NotchMic.idx()] = key;
    }

    fn get(&self, id: Id) -> f32 {
        self.v[id.idx()]
    }

    fn on(&self, id: Id) -> bool {
        self.v[id.idx()] > 0.5
    }

    fn choice(&self, id: Id) -> usize {
        self.v[id.idx()].round().max(0.0) as usize
    }

    /// Ключи, которые применяются только при запуске.
    fn restart_key(&self) -> Vec<i32> {
        ALL.iter().filter(|&&id| spec(id).restart).map(|&id| (self.get(id) * 100.0).round() as i32).collect()
    }

    fn toggle(&self, id: Id) -> Option<bool> {
        matches!(spec(id).kind, Kind::Toggle(_)).then(|| self.on(id))
    }

    fn set_toggle(&mut self, id: Id, on: bool) {
        if matches!(spec(id).kind, Kind::Toggle(_)) {
            self.v[id.idx()] = on as i32 as f32;
        }
    }

    fn n_choices(id: Id) -> usize {
        match spec(id).kind {
            Kind::Choice(opts, _) => opts.len(),
            Kind::Accent => ACCENTS.len(),
            _ => 0,
        }
    }

    /// Выбрать вариант i. true, если изменилось.
    fn set_choice(&mut self, id: Id, i: usize) -> bool {
        let n = Self::n_choices(id);
        if n == 0 || i >= n || self.choice(id) == i {
            return false;
        }
        self.v[id.idx()] = i as f32;
        true
    }

    /// Можно ли сейчас менять контрол (иначе строка приглушена).
    fn enabled(&self, id: Id) -> bool {
        use Id::*;
        let dock_on = self.choice(DockMode) != DOCK_OFF;
        match id {
            NotchVolumeMs => self.on(NotchVolume),
            PluginOpenSurround => crate::surround::is_installed(),
            PluginMixer => crate::plugins::enabled(crate::plugins::ID_SURROUND),
            TrafficLightsAll => self.on(TrafficLights),
            MenubarDiscovery => self.on(Menubar) && self.on(MenubarAppMenus),
            MenubarAppMenus | MenubarReserve | MenubarHeight => self.on(Menubar),
            DockMode => true,
            DockMag => dock_on && self.on(MagOn),
            DockHideAnim | DockHideDelay => dock_on && self.choice(DockHideMode) != 0,
            DockPreviewSize | DockPreviewDelay => dock_on && self.on(DockPreview),
            // сворачивание работает и без дока (летит к низу экрана)
            DockMinAnim => true,
            DockMinAnimMs => self.choice(DockMinAnim) != MIN_ANIM_SYSTEM,
            _ if id.is_dock() => dock_on,
            _ => true,
        }
    }

    /// (мин, макс, шаг) слайдера
    fn range(&self, id: Id) -> (f32, f32, f32) {
        match spec(id).kind {
            Kind::Slider { .. } if id == Id::DockMag => (self.get(Id::DockSize), 128.0, 2.0),
            Kind::Slider { lo, hi, step, .. } => (lo, hi, step),
            _ => (0.0, 1.0, 1.0),
        }
    }

    fn slider(&self, id: Id) -> f32 {
        let (lo, hi, _) = self.range(id);
        self.get(id).clamp(lo, hi)
    }

    fn slider_t(&self, id: Id) -> f32 {
        let (lo, hi, _) = self.range(id);
        if hi - lo < 1e-6 {
            return 1.0;
        }
        ((self.slider(id) - lo) / (hi - lo)).clamp(0.0, 1.0)
    }

    /// Поставить значение по доле дорожки 0..1 (с шагом). true, если изменилось.
    fn set_slider_t(&mut self, id: Id, t: f32) -> bool {
        let (lo, hi, step) = self.range(id);
        let raw = lo + t.clamp(0.0, 1.0) * (hi - lo);
        let v = (lo + ((raw - lo) / step).round() * step).clamp(lo, hi);
        // убрать хвосты вроде 0.90000004
        let v = (v * 1000.0).round() / 1000.0;
        if (self.slider(id) - v).abs() < 1e-4 {
            return false;
        }
        match id {
            Id::DockSize => {
                self.v[id.idx()] = v;
                let m = self.get(Id::DockMag);
                self.v[Id::DockMag.idx()] = if self.mag_set { m.clamp(v, 128.0) } else { (v * 1.75).clamp(v, 128.0) };
            }
            Id::DockMag => {
                self.v[id.idx()] = v;
                self.mag_set = true;
            }
            _ => self.v[id.idx()] = v,
        }
        true
    }

    fn slider_text(&self, id: Id) -> String {
        let v = self.slider(id);
        let unit = match spec(id).kind {
            Kind::Slider { unit, .. } => unit,
            _ => Unit::Px,
        };
        match unit {
            Unit::Pct => format!("{}%", (v * 100.0).round() as i32),
            Unit::PercentPoints => format!("{}%", v.round() as i32),
            Unit::Ms => format!("{} мс", v.round() as i32),
            Unit::Sec => format!("{:.1} с", v / 1000.0).replace('.', ","),
            Unit::Px => format!("{} px", v.round() as i32),
        }
    }

    /// Значение слайдера для файла.
    fn slider_store(&self, id: Id) -> String {
        if id == Id::NotchSize || id == Id::NotchWidth {
            fmt_num(self.slider(id))
        } else {
            (self.slider(id).round() as i32).to_string()
        }
    }
}

/// Число для файла настроек без лишних нулей: 1, 0.9, 1.05.
fn fmt_num(v: f32) -> String {
    let s = format!("{:.2}", v);
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s.is_empty() || s == "-" {
        "0".into()
    } else {
        s.to_string()
    }
}

fn flag_str(b: bool) -> &'static str {
    if b {
        "1"
    } else {
        "0"
    }
}

/// Записать настройку контрола id и сообщить модулям.
fn persist(id: Id, v: &Values) -> bool {
    let sp = spec(id);
    let saved = match id {
        Id::Autostart => {
            autostart_set(v.on(id));
            return true;
        }
        Id::PluginClaude => store_set("island_claude", flag_str(v.on(id))),
        Id::DockSize => {
            store_set(sp.key, &v.slider_store(id)) && (!v.mag_set || store_set("dock_mag", &v.slider_store(Id::DockMag)))
        }
        Id::DockMode => {
            // и старый ключ «dock», пока его читает док
            let val = DOCK_MODES[v.choice(id).min(DOCK_MODES.len() - 1)].val;
            store_set("dock_mode", val) && store_set("dock", val)
        }
        _ => match sp.kind {
            Kind::Toggle(_) => store_set(sp.key, flag_str(v.on(id))),
            Kind::Slider { .. } => store_set(sp.key, &v.slider_store(id)),
            Kind::Choice(opts, _) => store_set(sp.key, opts[v.choice(id).min(opts.len() - 1)].val),
            Kind::Accent => store_set(sp.key, ACCENTS[v.choice(id).min(ACCENTS.len() - 1)].0),
            Kind::Hotkey => store_set(sp.key, &v.hotkey(id).map(|key| key.store()).unwrap_or_else(|| "off".into())),
            Kind::Action => return false,
        },
    };
    if saved {
        if matches!(id, Id::LiquidMatte | Id::LiquidTransparency | Id::LiquidBlur) {
            refresh_liquid_glass_cache();
        }
        notify_changed();
        #[cfg(not(test))]
        if matches!(id, Id::DockSquareIcons | Id::IconAppearance | Id::IconAccentSource | Id::IconScope) {
            if id != Id::IconAccentSource || crate::icons::IconLook::load().mode == crate::icons::IconMode::Tinted {
                crate::iconthemes::sync_appearance_async(id == Id::IconScope);
            }
        }
    }
    saved
}

/// Reset only the three Liquid Glass tuning values, not the chosen styles,
/// per-window overrides, capture privacy, wallpaper or application settings.
fn reset_liquid_values(v: &mut Values) {
    for (i, id) in [Id::LiquidMatte, Id::LiquidTransparency, Id::LiquidBlur].into_iter().enumerate() {
        let _ = store_set(LIQUID_KEYS[i], &LIQUID_DEFAULTS[i].to_string());
        v.v[id.idx()] = liquid_percent(store_get(LIQUID_KEYS[i]), LIQUID_DEFAULTS[i]) as f32;
    }
    refresh_liquid_glass_cache();
    notify_changed();
}

thread_local! {
    /// «Вставить» ID приложения Discord: в буфере обмена не нашлось ID
    static DISCORD_CLIP_FAIL: Cell<bool> = const { Cell::new(false) };
    // 0 = idle; 1/2 = copied/valid paste; -1/-2 = copy/validation failure.
    static DISCORD_REDIRECT_FEEDBACK: Cell<i8> = const { Cell::new(0) };
}

// ---------------- хранилище (в тестах: отдельный временный файл) ----------------

#[cfg(not(test))]
fn store_get(key: &str) -> Option<String> {
    use crate::plugins::{self, ID_CLAUDE, ID_SURROUND};
    match key {
        "plugin_surround" => Some(plugins::state(ID_SURROUND).key().into()),
        "island_claude" => Some(flag_str(plugins::enabled(ID_CLAUDE)).into()),
        "surround_mixer" => Some(flag_str(plugins::show_mixer()).into()),
        _ => crate::setting(key),
    }
}

#[cfg(not(test))]
fn store_set(key: &str, value: &str) -> bool {
    matches!(crate::update_setting(key, value, |_| true), Ok(true))
}

#[cfg(not(test))]
fn notify_changed() {
    crate::settings_changed();
}

#[cfg(test)]
thread_local! {
    static TEST_PATH: RefCell<Option<std::path::PathBuf>> = const { RefCell::new(None) };
    static TEST_NOTIFY: Cell<u32> = const { Cell::new(0) };
}

#[cfg(test)]
fn notify_changed() {
    TEST_NOTIFY.with(|n| n.set(n.get() + 1));
}

/// Путь настроек в тестах: переопределённый или временный, но никогда не настоящий.
#[cfg(test)]
fn test_path() -> std::path::PathBuf {
    TEST_PATH
        .with(|p| p.borrow().clone())
        .unwrap_or_else(|| std::env::temp_dir().join(format!("aquashell_settings_test_{}.txt", std::process::id())))
}

#[cfg(test)]
fn store_get(key: &str) -> Option<String> {
    let text = std::fs::read_to_string(test_path()).ok()?;
    text.lines().find_map(|l| {
        let (k, v) = l.split_once('=')?;
        (k.trim() == key).then(|| v.trim().to_string())
    })
}

/// Та же логика, что crate::set_setting, но в тестовый файл.
#[cfg(test)]
fn store_set(key: &str, value: &str) -> bool {
    let path = test_path();
    crate::update_setting_at(&path, key, value, |_| true, |_| {}).unwrap_or(false)
}

// ---------------- автозапуск (реестр через reg.exe, в фоне) ----------------

#[cfg(not(test))]
const RUN_KEY: &str = "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run";

/// Последнее известное состояние автозапуска: 0 = ещё не знаем, 1 = выкл, 2 = вкл.
/// reg.exe работает десятки мс, поэтому при открытии окна его не ждём.
#[cfg(not(test))]
static AUTOSTART: AtomicU8 = AtomicU8::new(0);

#[cfg(not(test))]
fn reg(args: &[&str]) -> bool {
    use std::os::windows::process::CommandExt;
    std::process::Command::new("reg")
        .args(args)
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW: без окна консоли
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[cfg(not(test))]
fn autostart_cached() -> Option<bool> {
    match AUTOSTART.load(Ordering::Acquire) {
        1 => Some(false),
        2 => Some(true),
        _ => None,
    }
}

/// Узнать состояние в фоне и прислать окну WM_SET_AUTOSTART.
#[cfg(not(test))]
fn autostart_query_async(hwnd: HWND) {
    let h = hwnd.0 as isize;
    let spawned = std::thread::Builder::new().name("autostart-query".into()).spawn(move || {
        let on = reg(&["query", RUN_KEY, "/v", "AquaShell"]);
        // запись могла успеть раньше (пользователь щёлкнул): её не затираем
        let _ = AUTOSTART.compare_exchange(0, if on { 2 } else { 1 }, Ordering::AcqRel, Ordering::Acquire);
        let on = AUTOSTART.load(Ordering::Acquire) == 2;
        unsafe {
            let _ = PostMessageW(Some(HWND(h as *mut _)), WM_SET_AUTOSTART, WPARAM(on as usize), LPARAM(0));
        }
    });
    if spawned.is_err() {
        crate::log("настройки: поток автозапуска не создан");
    }
}

#[cfg(not(test))]
fn autostart_set(on: bool) {
    AUTOSTART.store(if on { 2 } else { 1 }, Ordering::Release);
    // reg.exe работает десятки мс: не держим UI-поток
    let spawned = std::thread::Builder::new().name("autostart".into()).spawn(move || {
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
        crate::log(&format!("настройки: автозапуск {}: {}", if on { "вкл" } else { "выкл" }, if ok { "ок" } else { "ошибка" }));
    });
    if spawned.is_err() {
        crate::log("настройки: поток автозапуска не создан");
    }
}

#[cfg(test)]
fn autostart_cached() -> Option<bool> {
    Some(store_get("test_autostart").as_deref() == Some("1"))
}

#[cfg(test)]
fn autostart_query_async(_hwnd: HWND) {}

#[cfg(test)]
fn autostart_set(on: bool) {
    store_set("test_autostart", flag_str(on));
}

/// Подпись строки плагина: статус и короткое описание.
fn plugin_caption(id: &str) -> String {
    let st = crate::plugins::status(id);
    let desc = crate::plugins::official(id).map(|p| p.desc).unwrap_or("");
    if desc.is_empty() || st.chars().count() + desc.chars().count() > 70 {
        st
    } else {
        format!("{st} · {desc}")
    }
}

/// Сводка статусов плагинов и ревизия списка: изменилась, значит пора перерисовать раздел.
fn plugins_sig() -> String {
    let mut s = format!("{}", crate::plugins::revision());
    for p in crate::plugins::OFFICIAL.iter() {
        s.push('|');
        s.push_str(&crate::plugins::status(p.id));
    }
    s
}

fn open_folder() {
    let Ok(base) = std::env::var("LOCALAPPDATA") else { return };
    let dir = format!("{base}\\AquaShell");
    let _ = std::fs::create_dir_all(&dir);
    if let Err(e) = std::process::Command::new("explorer.exe").arg(&dir).spawn() {
        crate::log(&format!("настройки: Проводник не открылся: {e}"));
    }
}

// ---------------- раскладка ----------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tone {
    Plain,
    Danger,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Ctl {
    Toggle(Id),
    Slider(Id),
    Seg(Id),
    Drop(Id),
    Hotkey(Id),
    Accent(Id),
    /// набор иконок: плитка с превью и отметкой выбора
    Pack(Id),
    Button(Id, &'static str, Tone),
    Link(Id, &'static str),
    Value(&'static str),
}

impl Ctl {
    fn id(&self) -> Option<Id> {
        match *self {
            Ctl::Toggle(i) | Ctl::Slider(i) | Ctl::Seg(i) | Ctl::Drop(i) | Ctl::Hotkey(i) | Ctl::Accent(i) | Ctl::Pack(i) | Ctl::Button(i, ..) | Ctl::Link(i, _) => Some(i),
            Ctl::Value(_) => None,
        }
    }
}

#[derive(Clone)]
struct Row {
    y: f32,
    h: f32,
    label: Cow<'static, str>,
    caption: Option<Cow<'static, str>>,
    ctl: Ctl,
    /// значок слева (Segoe Fluent Icons)
    icon: u16,
}

/// Значок строки по контролу; None: берём значок раздела.
fn row_glyph(ctl: Ctl) -> Option<u16> {
    use Id::*;
    let Some(id) = ctl.id() else { return Some(0xE946) };
    Some(match id {
        NotchStyle | NotchSize | NotchWidth | NotchAllScreens => 0xE7F4,
        NotchHover => 0xE916,
        NotchVolume | NotchVolumeMs | VolumeTick => 0xE767,
        NotchWings | LockSounds | StartupSound => 0xE8D6,
        NotchCalls | DiscordId | DiscordRedirectCopy | DiscordRedirectPaste | DiscordConnect => 0xE717,
        NotchClaude | NotchAgents | PluginClaude => 0xE943,
        PluginSurround | PluginOpenSurround => 0xE767,
        PluginMixer => 0xE9E9,
        PluginDiscord => 0xE717,
        PluginOpenFolder => 0xE838,
        NotchMic | NotchOut | NotchLeave => 0xE720,
        Autostart | Exit => 0xE7E8,
        DockMinAnim | DockMinAnimMs => 0xE921,
        DockVisible | LockscreenPreview => 0xE7B3,
        Accent | IconAppearance | IconAccentSource | IconCustomColor => 0xE790,
        IconScope => 0xE8A7,
        IconApplyScope => 0xE72C,
        GlassWindowsVisible => 0xE722,
        Lockscreen => 0xE72E,
        WallpaperGuard | WallpaperGallery | WallpaperMine | WallpaperWindows => 0xE91B,
        UpdateCheck => 0xE895,
        UpdateCheckNow | Restart => 0xE72C,
        UpdateInstall => 0xE896,
        OpenFolder => 0xE838,
        _ => return None,
    })
}

#[derive(Default)]
struct Lay {
    /// подложки карточек (верх, низ)
    groups: Vec<(f32, f32)>,
    /// подзаголовки над карточками
    heads: Vec<(f32, &'static str)>,
    /// мелкие пояснения под карточками
    notes: Vec<(f32, &'static str)>,
    rows: Vec<Row>,
    liquid_sample: Option<f32>,
    bottom: f32,
}

struct Builder {
    y: f32,
    start: f32,
    /// значок раздела: для строк без своего значка
    icon: u16,
    lay: Lay,
}

fn row_height(ctl: Ctl, caption: Option<&str>) -> f32 {
    match ctl {
        Ctl::Toggle(Id::GlassWindowsVisible) => ROW_CAPTURE_H,
        Ctl::Pack(_) => ROW_PACK_H,
        _ if caption.is_some() => ROW_CAP_H,
        _ => ROW_H,
    }
}

impl Builder {
    fn new(section: usize) -> Self {
        Builder { y: VIEW_TOP + 8.0, start: 0.0, icon: SECTION_GLYPH[section.min(N_SEC - 1)], lay: Lay::default() }
    }
    /// карточка с подзаголовком
    fn card(&mut self, head: Option<&'static str>) {
        if let Some(t) = head {
            self.lay.heads.push((self.y, t));
            self.y += HEAD_H;
        }
        self.start = self.y;
    }
    fn row(&mut self, label: &'static str, caption: Option<&'static str>, ctl: Ctl) {
        self.row_text(label.into(), caption.map(Into::into), ctl);
    }
    fn row_text(&mut self, label: Cow<'static, str>, caption: Option<Cow<'static, str>>, ctl: Ctl) {
        let h = row_height(ctl, caption.as_deref());
        let icon = row_glyph(ctl).unwrap_or(self.icon);
        self.lay.rows.push(Row { y: self.y, h, label, caption, ctl, icon });
        self.y += h;
    }
    /// готовая строка из другого раздела (поиск): положение пересчитываем, значок оставляем
    fn push(&mut self, r: &Row) {
        self.lay.rows.push(Row { y: self.y, ..r.clone() });
        self.y += r.h;
    }
    fn end(&mut self) {
        self.lay.groups.push((self.start, self.y));
        self.y += GROUP_GAP;
    }
    fn liquid_sample(&mut self) {
        self.lay.heads.push((self.y, "Живой предпросмотр Liquid Glass"));
        self.y += HEAD_H;
        self.lay.liquid_sample = Some(self.y);
        self.y += 98.0 + GROUP_GAP;
    }
    /// пояснение под только что закрытой карточкой
    fn note(&mut self, t: &'static str) {
        self.y -= GROUP_GAP;
        self.lay.notes.push((self.y + 6.0, t));
        self.y += 6.0 + 16.0 + GROUP_GAP;
    }
    fn done(mut self) -> Lay {
        self.lay.bottom = self.y - GROUP_GAP;
        self.lay
    }
}

fn layout(section: usize) -> Lay {
    use Id::*;
    let mut b = Builder::new(section);
    match section {
        SECTION_NOTCH => {
            b.card(None);
            b.row("Вид", None, Ctl::Drop(NotchStyle));
            b.row("Размер", None, Ctl::Slider(NotchSize));
            b.row("Ширина", Some("Свёрнутой чёлки"), Ctl::Slider(NotchWidth));
            b.row("Задержка раскрытия", Some("Сколько держать курсор над чёлкой"), Ctl::Slider(NotchHover));
            b.end();
            b.card(Some("Содержимое"));
            b.row("Показывать громкость", None, Ctl::Toggle(NotchVolume));
            b.row("Время показа громкости", None, Ctl::Slider(NotchVolumeMs));
            b.row("Звук при изменении громкости", Some("Короткий «тук» с новой громкостью"), Ctl::Toggle(VolumeTick));
            b.row("Музыка в свёрнутой чёлке", Some("Обложка и полоски по бокам"), Ctl::Toggle(NotchWings));
            b.row("Показывать работу Claude в чёлке", Some("Таймер ответа и что Claude сейчас делает"), Ctl::Toggle(NotchClaude));
            b.row("Статусы ИИ-агентов", Some("Codex, Antigravity, Claude и OpenCode · локальный хук, только по согласию"), Ctl::Toggle(NotchAgents));
            b.row("Звонки Discord", Some("Запись голосового сообщения в другом приложении не считается звонком"), Ctl::Toggle(NotchCalls));
            b.row("Сочетание Discord: микрофон", Some("Не задано"), Ctl::Hotkey(NotchMic));
            b.row("Сочетание Discord: не слышать", Some("Не задано"), Ctl::Hotkey(NotchOut));
            b.row("Сочетание Discord: покинуть звонок", Some("Не задано"), Ctl::Hotkey(NotchLeave));
            b.end();
            b.note("Назначьте такие же сочетания в Discord в разделе «Горячие клавиши»");
            b.card(Some("Discord напрямую"));
            b.row("Discord: ID приложения", Some("Не задан"), Ctl::Button(DiscordId, "Вставить", Tone::Plain));
            b.row("OAuth2 Redirect URI", Some("Точный адрес для Discord Developer Portal"), Ctl::Button(DiscordRedirectCopy, "Копировать", Tone::Plain));
            b.row("Другой зарегистрированный URI", Some("Скопируйте точное значение из OAuth2 Redirects"), Ctl::Button(DiscordRedirectPaste, "Вставить", Tone::Plain));
            b.row("Подключить Discord", Some("Не подключено"), Ctl::Button(DiscordConnect, "Подключить", Tone::Plain));
            b.end();
            b.note("OAuth2 → Redirects: добавьте адрес точно как указан выше.");
            b.note("Скопируйте Application ID в Discord Developer Portal и нажмите «Вставить»");
            b.card(Some("Экраны и мышь"));
            b.row("Чёлка на всех экранах", None, Ctl::Toggle(NotchAllScreens));
            b.row("Пропускать клики к окнам под чёлкой", Some("Свёрнутая чёлка не мешает нажимать на окна"), Ctl::Toggle(NotchClick));
            b.end();
            b.card(Some("Система"));
            b.row("Запускать вместе с Windows", None, Ctl::Toggle(Autostart));
            b.end();
        }
        SECTION_DOCK => {
            b.card(Some("Сворачивание окон"));
            b.row("Анимация сворачивания", Some("Как окно сворачивается в док"), Ctl::Drop(DockMinAnim));
            b.row("Длительность", None, Ctl::Slider(DockMinAnimMs));
            b.end();
            b.card(None);
            b.row("Размер значков в доке", None, Ctl::Slider(DockSize));
            b.row("Увеличение под курсором", None, Ctl::Toggle(MagOn));
            b.row("Увеличение при наведении", None, Ctl::Slider(DockMag));
            b.end();
            b.card(Some("Расположение"));
            b.row("На каких экранах", None, Ctl::Drop(DockMode));
            b.row("Расстояние между значками", None, Ctl::Slider(DockSpacing));
            b.row("Отступ дока от края экрана", None, Ctl::Slider(DockMargin));
            b.end();
            b.note("Авто: не ставить на экран, где работает док MyDockFinder");
            b.card(Some("Скрытие"));
            b.row("Скрывать док", None, Ctl::Drop(DockHideMode));
            b.row("Анимация", None, Ctl::Seg(DockHideAnim));
            b.row("Задержка скрытия", None, Ctl::Slider(DockHideDelay));
            b.end();
            b.card(Some("Значки"));
            b.row("Подписи при наведении", Some("Название программы над значком"), Ctl::Toggle(DockLabels));
            b.row("Прыжки при запуске", None, Ctl::Toggle(DockBounce));
            b.row("Точки под запущенными", None, Ctl::Toggle(DockDots));
            b.row("Незакреплённые запущенные", Some("Программы с окнами, которых нет в доке"), Ctl::Toggle(DockRunning));
            b.row("Заблокировать перемещение значков", Some("Бросать файлы на значки и в корзину можно"), Ctl::Toggle(DockLock));
            b.row("Квадратные значки", Some("Скруглённая форма приложений; режим и область в разделе Иконки"), Ctl::Toggle(DockSquareIcons));
            b.end();
            b.card(Some("Превью окон"));
            b.row("Превью при наведении", None, Ctl::Toggle(DockPreview));
            b.row("Размер превью", None, Ctl::Slider(DockPreviewSize));
            b.row("Задержка превью", None, Ctl::Slider(DockPreviewDelay));
            b.end();
            b.card(Some("Окна и система"));
            b.row("Окна не заходят под док", Some("Как с панелью задач"), Ctl::Toggle(DockReserve));
            b.row("Место под док для окон", Some("Сколько пикселей снизу не занимают окна"), Ctl::Slider(DockReservePx));
            b.row("Прятать панель задач Windows", None, Ctl::Toggle(DockHideTaskbar));
            b.row("Видно на скриншотах", Some("Стекло берёт обои, зато док виден на снимках экрана"), Ctl::Toggle(DockVisible));
            b.row("Жидкое стекло при наведении", None, Ctl::Toggle(DockLiquid));
            b.end();
        }
        SECTION_ICONS => {
            let packs = crate::iconthemes::list();
            b.card(Some("Оформление"));
            b.row("Режим значков", Some("Цветные, светлые, тёмные или тонированные плитки"), Ctl::Drop(IconAppearance));
            b.row("Область применения", Some("Только приложения дока или также ярлыки приложений Windows"), Ctl::Drop(IconScope));
            b.row("Акцент тонировки", Some("Использовать цвет Windows или задать свой"), Ctl::Drop(IconAccentSource));
            let color = store_get("icon_custom_color").as_deref().and_then(crate::icons::parse_rgb).map(crate::icons::rgb_hex).unwrap_or_else(|| "#2472EA".into());
            b.row("Свой оттенок", Some(crate::iconthemes::intern(&format!("Сохранённый цвет: {color}"))), Ctl::Button(IconCustomColor, "Выбрать цвет…", Tone::Plain));
            b.row("Обновить значки", Some("Возвращает или обновляет только личные ярлыки приложений; папки и диски не перекрашиваются."), Ctl::Button(IconApplyScope, "Применить", Tone::Plain));
            b.end();
            b.note("Смена цвета Windows обновляет док. Для личных ярлыков приложений нажмите Применить; папки, диски и корзина не тонируются.");
            b.card(Some("Наборы формы значков (без тонировки)"));
            for (slot, p) in packs.iter().take(crate::iconthemes::MAX_PACKS).enumerate() {
                let id = ALL[Id::IconPack0.idx() + slot];
                let cap = if p.author.is_empty() { String::new() } else { format!("Автор: {}", p.author) };
                b.row(crate::iconthemes::intern(&p.name), Some(crate::iconthemes::intern(&cap)), Ctl::Pack(id));
            }
            b.end();
            b.note("Чтобы вернуть исходные значки папок, дисков и корзины, выберите стандартный набор. Прежние значки личных ярлыков возвращаются отдельно через «Только док».");
            b.note("Форма набора применяется к поддерживаемым системным значкам независимо от цвета приложений. Иконки внутри EXE и окон Windows не меняются.");
            if packs.len() <= 1 {
                b.note("Других наборов нет: положите папки с pack.json в dev-tools\\icon-packs");
            }
        }
        SECTION_MENUBAR => {
            b.card(None);
            b.row("Строка меню", Some("Полоса сверху экрана, как в macOS"), Ctl::Toggle(Menubar));
            b.row("Высота строки", Some("Размер по вертикали. Ширина остаётся по экрану."), Ctl::Slider(MenubarHeight));
            b.row("Меню программ в строке", Some("Пункты меню активной программы"), Ctl::Toggle(MenubarAppMenus));
            b.row("Окна не заходят под строку", None, Ctl::Toggle(MenubarReserve));
            b.row("Изучать меню программ", Some("Только для программ без готового профиля"), Ctl::Toggle(MenubarDiscovery));
            b.end();
            b.note("Экспериментальная функция: не все приложения предоставляют команды, горячие клавиши и язык.");
        }
        SECTION_CCENTER => {
            b.card(Some("Вид окон"));
            b.row("Центр управления", Some("Стекло или обычный фон окна"), Ctl::Drop(GlassCcenter));
            b.row("Микшер громкости", Some("Стекло или обычный фон окна"), Ctl::Drop(GlassMixer));
            b.row("Панель звука", Some("Стекло или обычный фон окна"), Ctl::Drop(GlassSound));
            b.row("Уведомления", Some("Стекло или обычный фон окна"), Ctl::Drop(GlassNotify));
            b.end();
            b.note("Как рисуется фон: «Как выбрано выше» берёт общий вид из раздела «Liquid Glass»");
        }
        SECTION_GLASS => {
            b.liquid_sample();
            b.note("Синтетический фон • не снимок ваших окон или обоев");
            b.card(Some("Параметры Liquid Glass"));
            b.row("Матовость", Some("Приглушает цвет фона, повышает читаемость"), Ctl::Slider(LiquidMatte));
            b.row("Прозрачность", Some("Меняет видимость фона; сохраняет читаемость"), Ctl::Slider(LiquidTransparency));
            b.row("Размытие", Some("Рассеивание при свежем захвате фона"), Ctl::Slider(LiquidBlur));
            b.row("Стандартные параметры", Some("Матовость 65%, прозрачность 15%, размытие 60%"), Ctl::Button(LiquidReset, "Сбросить", Tone::Plain));
            b.end();
            b.note("Только панели Liquid Glass. Матовое и обычное стекло не меняются.");
            b.card(Some("Общий вид"));
            b.row("Стекло", Some("Общий вид окон и панелей AquaShell"), Ctl::Drop(GlassMode));
            b.row("Цвет акцента", Some(""), Ctl::Accent(Accent));
            b.row(
                "Разрешить снимки экрана окон AquaShell",
                Some("Сейчас окна настроек скрыты от скриншотов и записи экрана, чтобы стекло преломляло живой фон. Включите, чтобы их можно было сфотографировать: стекло будет брать фон из обоев"),
                Ctl::Toggle(GlassWindowsVisible),
            );
            b.end();
            b.card(Some("Меню и уведомления"));
            b.row("Контекстные меню", None, Ctl::Drop(GlassMenus));
            b.row("Уведомления", None, Ctl::Drop(GlassNotify));
            b.row("Центр управления", None, Ctl::Drop(GlassCcenter));
            b.row("Микшер громкости", None, Ctl::Drop(GlassMixer));
            b.row("Панель звука", None, Ctl::Drop(GlassSound));
            b.end();
            b.card(Some("Док и другие окна"));
            b.row("Жидкое стекло в доке при наведении", Some("Эффект дока настраивается отдельно"), Ctl::Toggle(DockLiquid));
            b.row("Превью окон в доке", None, Ctl::Drop(GlassPreview));
            b.row("Окно настроек", None, Ctl::Drop(GlassSettings));
            b.row("Об этом ПК", None, Ctl::Drop(GlassAbout));
            b.row("Календарь", None, Ctl::Drop(GlassCalendar));
            b.row("Окна сообщений (обновления)", None, Ctl::Drop(GlassDialog));
            b.end();
        }
        SECTION_LOCK => {
            b.card(None);
            b.row("Экран блокировки в стиле macOS", None, Ctl::Toggle(Lockscreen));
            b.row("Звуки блокировки и входа", None, Ctl::Toggle(LockSounds));
            b.row("Звук при входе в систему", None, Ctl::Toggle(StartupSound));
            b.row("Проверить экран блокировки", Some("Без блокировки Windows"), Ctl::Button(LockscreenPreview, LOCKSCREEN_PREVIEW, Tone::Plain));
            b.note("Ctrl+Win+Q (резерв Ctrl+Alt+Q) — оформление AquaShell. Win+L — настоящая блокировка Windows.");
            b.end();
        }
        SECTION_WALLPAPER => {
            b.card(None);
            b.row("Хранить мои обои", Some("Если Windows сама сменит обои на стандартные, AquaShell вернёт ваши"), Ctl::Toggle(WallpaperGuard));
            b.end();
            b.card(Some("Коллекция AquaShell"));
            b.row("Оригинальные обои", Some("Три собственных абстрактных пейзажа, сохраняются локально"), Ctl::Button(WallpaperGallery, "Открыть", Tone::Plain));
            b.row("Мои обои", Some("Открыть папку Wallpapers в системной папке Изображения; выбрать фон вручную"), Ctl::Button(WallpaperMine, "Открыть", Tone::Plain));
            b.row("Своя фотография", Some("Выбрать изображение в настройках Windows"), Ctl::Button(WallpaperWindows, "Выбрать", Tone::Plain));
            b.end();
        }
        SECTION_LIGHTS => {
            b.card(None);
            b.row("Светофоры на окнах программ", Some("Кнопки закрыть, свернуть и развернуть, как в macOS"), Ctl::Toggle(TrafficLights));
            b.row("На всех окнах, а не только на активном", Some("Если выключить, светофоры будут только у окна, с которым вы работаете"), Ctl::Toggle(TrafficLightsAll));
            b.end();
            b.note("Функция экспериментальная");
        }
        SECTION_PLUGINS => {
            b.card(Some("Официальные"));
            b.row("Surround 5.1", Some(crate::plugins::OFFICIAL[0].desc), Ctl::Drop(PluginSurround));
            b.row("Открыть панель Surround", Some("Громкость колонок, темы и настройки звука"), Ctl::Button(PluginOpenSurround, "Открыть панель Surround", Tone::Plain));
            b.row("Колонки 5.1 в микшере", Some("Шесть ползунков громкости колонок в микшере приложений, когда Surround работает"), Ctl::Toggle(PluginMixer));
            b.row("Активность Claude", Some(crate::plugins::OFFICIAL[1].desc), Ctl::Toggle(PluginClaude));
            b.row("Discord", Some(crate::plugins::OFFICIAL[2].desc), Ctl::Button(PluginDiscord, "Настроить", Tone::Plain));
            b.end();
            b.note("От AquaShell: встроены в программу и обновляются вместе с ней");
            b.card(Some("Неофициальные"));
            let extra = crate::plugins::unofficial();
            if extra.is_empty() {
                b.row("Пока нет", Some("Пока нет. Положи плагин в папку plugins"), Ctl::Value(""));
            }
            for u in extra {
                b.row_text(u.name.into(), Some(u.caption.into()), Ctl::Value("Неофициальный"));
            }
            b.row("Папка плагинов", Some("%LOCALAPPDATA%\\AquaShell\\plugins"), Ctl::Link(PluginOpenFolder, "Открыть папку плагинов"));
            b.end();
            b.note("Запуск сторонних плагинов появится позже");
        }
        SECTION_UPDATES => {
            b.card(None);
            b.row("Проверять обновления автоматически", Some("При запуске предлагать необязательные обновления"), Ctl::Toggle(UpdateCheck));
            b.end();
            b.card(Some("Состояние"));
            // подпись первой строки: статус обновлений (рисуется на лету)
            b.row("Проверить сейчас", Some(""), Ctl::Button(UpdateCheckNow, "Проверить", Tone::Plain));
            b.row("Установить найденное обновление", Some("Доступно, когда проверка нашла новую версию"), Ctl::Button(UpdateInstall, "Установить", Tone::Plain));
            b.end();
        }
        _ => {
            b.card(None);
            b.row("Версия", None, Ctl::Value(VERSION));
            b.row("Диагностика ограничения мыши", Some("По желанию: только локальный журнал изменений границ и PID. Без заголовков окон."), Ctl::Toggle(CursorDiagnostics));
            b.row("Файл настроек", Some("%LOCALAPPDATA%\\AquaShell"), Ctl::Link(OpenFolder, "Открыть папку"));
            b.end();
            b.card(Some("Управление"));
            b.row("Перезапустить AquaShell", Some("Применить все изменения"), Ctl::Button(Restart, "Перезапустить", Tone::Plain));
            b.row("Завершить AquaShell", Some("Закрыть чёлку и док"), Ctl::Button(Exit, "Выход", Tone::Danger));
            b.end();
        }
    }
    b.done()
}

/// Результаты поиска: строки всех разделов, у которых запрос есть в названии или пояснении.
/// Группы идут по разделам, над каждой группой имя раздела.
fn search(query: &str) -> Lay {
    let q = query.trim().to_lowercase();
    let mut b = Builder::new(SECTION_NOTCH);
    if q.is_empty() {
        return b.done();
    }
    // Prefer sections and controls whose titles match before explanatory text.
    let mut sections: Vec<(bool,usize,Lay)> = (0..N_SEC).map(|sec| {
        let src=layout(sec);
        let has_title=src.rows.iter().any(|r| r.label.to_lowercase().contains(&q));
        (!has_title,sec,src)
    }).collect();
    sections.sort_by_key(|(caption_only,sec,_)|(*caption_only,*sec));
    for (_,sec,src) in sections {
        let mut hits: Vec<&Row> = src.rows.iter().filter(|r| r.label.to_lowercase().contains(&q) || r.caption.as_deref().is_some_and(|c| c.to_lowercase().contains(&q))).collect();
        if hits.is_empty(){continue;}
        hits.sort_by_key(|r| !r.label.to_lowercase().contains(&q));
        b.card(Some(SECTIONS[sec]));
        for r in hits { b.push(r); }
        b.end();
    }
    b.done()
}

/// Ширины без измерения текста (тесты и запасной вариант).
fn default_bw() -> [f32; N_ID] {
    let mut b = [110.0f32; N_ID];
    b[Id::DockHideAnim.idx()] = 190.0;
    b[Id::DockMode.idx()] = 150.0;
    b[Id::DockHideMode.idx()] = 190.0;
    b[Id::LockscreenPreview.idx()] = 110.0;
    b[Id::UpdateCheckNow.idx()] = 120.0;
    b[Id::UpdateInstall.idx()] = 120.0;
    b[Id::PluginSurround.idx()] = 110.0;
    b[Id::PluginOpenSurround.idx()] = 200.0;
    b[Id::PluginDiscord.idx()] = 110.0;
    b[Id::PluginOpenFolder.idx()] = 170.0;
    b
}

/// Прямоугольник контрола в координатах контента (без прокрутки). bw: ширины кнопок, капсул и сегментов.
fn ctl_rect(row: &Row, bw: &[f32; N_ID]) -> D2D_RECT_F {
    let cy = row.y + row.h / 2.0;
    let r = CR - PADX;
    match row.ctl {
        Ctl::Toggle(_) => rect(r - 36.0, cy - 10.0, r, cy + 10.0),
        Ctl::Slider(_) => rect(r - VAL_W - SL_W, cy - 2.0, r - VAL_W, cy + 2.0),
        Ctl::Seg(id) => rect(r - bw[id.idx()], cy - 13.0, r, cy + 13.0),
        Ctl::Drop(id) => rect(r - bw[id.idx()], cy - DROP_H / 2.0, r, cy + DROP_H / 2.0),
        Ctl::Hotkey(_) => rect(r - 154.0, cy - 13.0, r, cy + 13.0),
        Ctl::Pack(_) => rect(r - 24.0, cy - 12.0, r, cy + 12.0),
        Ctl::Accent(_) => rect(r - ACC_STEP * ACCENTS.len() as f32, cy - ACC_STEP / 2.0, r, cy + ACC_STEP / 2.0),
        Ctl::Button(id, ..) => rect(r - bw[id.idx()], cy - 13.0, r, cy + 13.0),
        Ctl::Link(id, _) => rect(r - bw[id.idx()], cy - 10.0, r, cy + 10.0),
        Ctl::Value(_) => rect(r - 120.0, cy - 10.0, r, cy + 10.0),
    }
}

fn hotkey_buttons(rc: D2D_RECT_F) -> (D2D_RECT_F, D2D_RECT_F) {
    (
        rect(rc.left, rc.top, rc.right - 86.0, rc.bottom),
        rect(rc.right - 80.0, rc.top, rc.right, rc.bottom),
    )
}

fn inside(rc: D2D_RECT_F, x: f32, y: f32) -> bool {
    x >= rc.left && x < rc.right && y >= rc.top && y < rc.bottom
}

fn inflate(rc: D2D_RECT_F, dx: f32, dy: f32) -> D2D_RECT_F {
    rect(rc.left - dx, rc.top - dy, rc.right + dx, rc.bottom + dy)
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Hit {
    Light(usize),
    Side(usize),
    /// строка поиска и её кнопка «очистить»
    Search,
    SearchClear,
    Ctl(Id),
    HotkeyReset(Id),
    /// пункт открытого меню выпадающего списка (None: отступ меню)
    Pop(Option<usize>),
    /// мимо открытого меню
    PopOut,
    Scrollbar,
}

fn light_center(i: usize) -> (f32, f32) {
    (LIGHT_X0 + i as f32 * LIGHT_GAP, LIGHT_Y)
}

fn lights_zone() -> D2D_RECT_F {
    rect(LIGHT_X0 - 12.0, LIGHT_Y - 12.0, LIGHT_X0 + 2.0 * LIGHT_GAP + 12.0, LIGHT_Y + 12.0)
}

/// Пункт сайдбара по месту сверху вниз.
fn side_item(pos: usize) -> D2D_RECT_F {
    let y = SIDE_TOP + pos as f32 * SIDE_STEP;
    rect(16.0, y, SIDE_R - 8.0, y + SIDE_ITEM_H)
}

/// Строка поиска над списком разделов.
fn search_rect() -> D2D_RECT_F {
    rect(16.0, SEARCH_TOP, SIDE_R - 8.0, SEARCH_TOP + SEARCH_H)
}

/// Кнопка «очистить» справа в строке поиска.
fn search_clear_rect() -> D2D_RECT_F {
    let r = search_rect();
    rect(r.right - 32.0, r.top, r.right, r.bottom)
}

/// Место раздела в сайдбаре.
fn side_pos(section: usize) -> usize {
    SIDEBAR.iter().position(|&s| s == section).unwrap_or(0)
}

/// Зона перетаскивания окна (логические координаты панели).
fn is_caption(x: f32, y: f32) -> bool {
    x >= 0.0 && x < PW && y >= 0.0 && y < HEADER && !inside(lights_zone(), x, y)
}

#[cfg_attr(not(test), allow(dead_code))]
fn hit_test(lay: &Lay, x: f32, y: f32, scroll: f32, bw: &[f32; N_ID], banner: Option<D2D_RECT_F>, wheel: bool) -> Option<Hit> {
    hit_test_q(lay, x, y, scroll, bw, banner, wheel, false)
}

/// has_query: в строке поиска есть текст (тогда у неё есть кнопка «очистить»).
#[allow(clippy::too_many_arguments)]
fn hit_test_q(lay: &Lay, x: f32, y: f32, scroll: f32, bw: &[f32; N_ID], banner: Option<D2D_RECT_F>, wheel: bool, has_query: bool) -> Option<Hit> {
    if let Some(b) = banner {
        if inside(b, x, y) {
            let br = banner_button(b, bw);
            return inside(inflate(br, 2.0, 4.0), x, y).then_some(Hit::Ctl(Id::BannerRestart));
        }
    }
    for i in 0..3 {
        let (cx, cy) = light_center(i);
        if (x - cx).powi(2) + (y - cy).powi(2) <= (LIGHT_R + 3.0).powi(2) {
            return Some(Hit::Light(i));
        }
    }
    if has_query && inside(search_clear_rect(), x, y) {
        return Some(Hit::SearchClear);
    }
    if inside(search_rect(), x, y) {
        return Some(Hit::Search);
    }
    for (pos, &sec) in SIDEBAR.iter().enumerate() {
        if inside(side_item(pos), x, y) {
            return Some(Hit::Side(sec));
        }
    }
    if x < SIDE_R + 4.0 || !(VIEW_TOP..PH - 6.0).contains(&y) {
        return None;
    }
    let cy = y + scroll;
    for row in &lay.rows {
        let Some(id) = row.ctl.id() else { continue };
        let rc = ctl_rect(row, bw);
        if matches!(row.ctl, Ctl::Hotkey(_)) {
            let (set, reset) = hotkey_buttons(rc);
            if inside(reset, x, cy) {
                return Some(Hit::HotkeyReset(id));
            }
            if inside(set, x, cy) {
                return Some(Hit::Ctl(id));
            }
            continue;
        }
        let zone = match row.ctl {
            // переключатель: вся строка
            Ctl::Toggle(_) | Ctl::Pack(_) => rect(CL, row.y, CR, row.y + row.h),
            Ctl::Slider(_) if wheel => rc,
            Ctl::Slider(_) => rect(rc.left - 10.0, rc.top - 12.0, rc.right + 10.0, rc.bottom + 12.0),
            Ctl::Accent(_) => inflate(rc, 2.0, 0.0),
            _ => inflate(rc, 2.0, 2.0),
        };
        if inside(zone, x, cy) {
            return Some(Hit::Ctl(id));
        }
    }
    None
}

fn banner_button(b: D2D_RECT_F, bw: &[f32; N_ID]) -> D2D_RECT_F {
    let w = bw[Id::BannerRestart.idx()];
    let cy = (b.top + b.bottom) / 2.0;
    rect(b.right - 6.0 - w, cy - 14.0, b.right - 6.0, cy + 14.0)
}

fn banner_rect(bw: &[f32; N_ID], text_w: f32) -> D2D_RECT_F {
    let w = 14.0 + 16.0 + 8.0 + text_w + 14.0 + bw[Id::BannerRestart.idx()] + 6.0;
    rect(CR - w, PH - 16.0 - BANNER_H, CR, PH - 16.0)
}

/// Номер ячейки из n равных по x (сегменты, кружки акцента).
fn seg_index(rc: D2D_RECT_F, x: f32, n: usize) -> usize {
    let n = n.max(1);
    let w = (rc.right - rc.left) / n as f32;
    (((x - rc.left) / w).floor().max(0.0) as usize).min(n - 1)
}

fn accent_center(rc: D2D_RECT_F, i: usize) -> (f32, f32) {
    (rc.left + ACC_STEP / 2.0 + i as f32 * ACC_STEP, (rc.top + rc.bottom) / 2.0)
}

/// Меню выпадающего списка (координаты панели, без прокрутки).
#[derive(Clone, Copy, Debug)]
struct Popup {
    id: Id,
    rc: D2D_RECT_F,
    n: usize,
    hover: Option<usize>,
    /// точка, из которой меню вырастает
    anchor: (f32, f32),
    closing: bool,
}

impl Popup {
    fn item_top(&self, i: usize) -> f32 {
        self.rc.top + POP_PAD + i as f32 * POP_ITEM_H
    }
    fn item_at(&self, x: f32, y: f32) -> Option<usize> {
        if x < self.rc.left + POP_PAD || x >= self.rc.right - POP_PAD {
            return None;
        }
        let k = ((y - self.rc.top - POP_PAD) / POP_ITEM_H).floor();
        (k >= 0.0 && (k as usize) < self.n).then_some(k as usize)
    }
}

/// Где показать меню: выбранный пункт ложится на капсулу (как в macOS), меню не вылезает за панель.
/// cap: капсула в координатах панели, w: ширина меню.
fn popup_rect(cap: D2D_RECT_F, n: usize, sel: usize, w: f32) -> D2D_RECT_F {
    let h = 2.0 * POP_PAD + n as f32 * POP_ITEM_H;
    let cy = (cap.top + cap.bottom) / 2.0;
    let y0 = (cy - POP_PAD - (sel as f32 + 0.5) * POP_ITEM_H).clamp(10.0, (PH - 10.0 - h).max(10.0));
    // текст пунктов начинается там же, где текст капсулы
    let mut x0 = cap.left - POP_PAD - POP_CHECK_W + 10.0;
    if x0 + w > PW - 10.0 {
        x0 = PW - 10.0 - w;
    }
    let x0 = x0.max(SIDE_R + 6.0);
    rect(x0, y0, x0 + w, y0 + h)
}

// ---------------- ресурсы отрисовки ----------------

struct Fonts {
    title: IDWriteTextFormat,
    text: IDWriteTextFormat,
    text_r: IDWriteTextFormat,
    small: IDWriteTextFormat,
    caption_wrap: IDWriteTextFormat,
    /// подзаголовок группы карточек
    head: IDWriteTextFormat,
    seg: IDWriteTextFormat,
    btn: IDWriteTextFormat,
    badge: IDWriteTextFormat,
    icon: IDWriteTextFormat,
}

/// Фон первого кадра.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Bg {
    Pending,
    #[cfg(test)]
    Screen,
    #[cfg(test)]
    Wallpaper,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct GlassAppearance {
    pub style: GlassStyle,
    pub windows_visible: bool,
}

impl GlassAppearance {
    pub(crate) fn load(elem: &str) -> Self {
        Self {
            style: glass_style(elem),
            // Окно настроек всегда на обоях: с живым захватом экрана (окно исключено из захвата)
            // у пользователя оно не доходило до экрана, хотя рисовалось (12.12).
            windows_visible: elem == "settings" || store_get("glass_windows_visible").as_deref() == Some("1"),
        }
    }

    pub(crate) fn live(self) -> bool {
        self.style != GlassStyle::Plain && !self.windows_visible
    }

    pub(crate) fn wallpaper(self) -> bool {
        self.style != GlassStyle::Plain && self.windows_visible
    }

    pub(crate) fn source_changed(self, next: Self) -> bool {
        self.live() != next.live() || self.wallpaper() != next.wallpaper()
    }
}

pub(crate) struct WindowGlass {
    shader: Option<DockGlass>,
    capture: Option<Backdrop>,
    pub ready: bool,
}

impl WindowGlass {
    pub(crate) fn new(g: &Gfx, name: &str) -> Self {
        let shader = DockGlass::new(g).inspect_err(|e| crate::log(&format!("{name}: стекло недоступно: {e}"))).ok();
        Self { shader, capture: None, ready: false }
    }

    pub(crate) fn available(&self) -> bool {
        self.shader.is_some()
    }

    pub(crate) fn capturing(&self) -> bool {
        self.capture.is_some()
    }

    pub(crate) fn start(&mut self, g: &Gfx, hmon: HMONITOR, mon: RECT, hwnd: HWND, fps: u32) -> Result<()> {
        self.ready = false;
        let capture = Backdrop::start(g, hmon, mon, hwnd)?;
        capture.set_fps(fps);
        self.capture = Some(capture);
        Ok(())
    }

    pub(crate) fn take_capture(&mut self) -> Option<Backdrop> {
        self.capture.take()
    }

    pub(crate) fn set_fps(&self, fps: u32) {
        if let Some(capture) = &self.capture {
            capture.set_fps(fps);
        }
    }

    pub(crate) fn pull(&mut self, g: &Gfx, window: RECT) {
        if let (Some(capture), Some(shader)) = (&mut self.capture, &self.shader) {
            self.ready |= capture.pull(g, shader, window.left, window.top);
        }
    }

    pub(crate) fn pull_wallpaper(&mut self, g: &Gfx, hwnd: HWND, window: RECT) {
        let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        self.load_wallpaper(g, monitor_info(hmon).0, window);
    }

    pub(crate) fn draw(&self, g: &Gfx, params: &DockParams, style: GlassStyle) {
        if let Some(shader) = &self.shader {
            let mix = if self.ready { 1.0 } else { 0.0 };
            shader.draw_popup(g, params, style, mix);
        }
    }

    pub(crate) fn load_wallpaper(&mut self, g: &Gfx, mon: RECT, window: RECT) {
        if let Some(shader) = &self.shader {
            self.ready = shader.backdrop_from_wallpaper(g, mon, window);
        }
    }
}

/// Замеры открытия, мс.
#[derive(Default, Debug, Clone, Copy)]
struct Times {
    load: f64,
    gfx: f64,
    glass: f64,
    bg: f64,
    res: f64,
}

fn ms_since(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

struct Res {
    g: Gfx,
    glass: WindowGlass,
    outside_panel: ID2D1PathGeometry1,
    brush: ID2D1SolidColorBrush,
    /// кромка и блик: белый сверху ярче, снизу слабее (точки ставим под элемент)
    rim: ID2D1LinearGradientBrush,
    /// светофор: лёгкий вертикальный градиент на каждый цвет
    lights: [ID2D1LinearGradientBrush; 3],
    /// круглые концы линий (значки светофора, стрелки, галочка)
    round: ID2D1StrokeStyle,
    /// маска прокрутки: контент мягко уходит под шапку и низ
    fade: ID2D1Brush,
    panel: ID2D1PathGeometry1,
    f: Fonts,
    bw: [f32; N_ID],
    /// ширина самого длинного пункта меню выпадающего списка
    pop_w: [f32; N_ID],
    banner_tw: f32,
    /// превью наборов иконок (id набора -> картинка), читаются один раз
    pack_bmp: RefCell<std::collections::HashMap<String, Option<ID2D1Bitmap1>>>,
    /// Dedicated synthetic input; never reuses or overwrites the real backdrop.
    liquid_preview: RefCell<Option<Option<DockGlass>>>,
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

fn text_format(dw: &IDWriteFactory, family: PCWSTR, weight: DWRITE_FONT_WEIGHT, size: f32, align: DWRITE_TEXT_ALIGNMENT) -> Result<IDWriteTextFormat> {
    unsafe {
        let f = dw.CreateTextFormat(family, None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("ru-ru"))?;
        f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        f.SetTextAlignment(align)?;
        let sign = dw.CreateEllipsisTrimmingSign(&f)?;
        let trim = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
        f.SetTrimming(&trim, &sign)?;
        Ok(f)
    }
}

fn measure(dw: &IDWriteFactory, f: &IDWriteTextFormat, s: &str) -> f32 {
    let t: Vec<u16> = s.encode_utf16().collect();
    unsafe {
        let Ok(l) = dw.CreateTextLayout(&t, f, 4000.0, 100.0) else { return s.chars().count() as f32 * 7.5 };
        let mut m = DWRITE_TEXT_METRICS::default();
        if l.GetMetrics(&mut m).is_ok() {
            m.widthIncludingTrailingWhitespace.ceil()
        } else {
            s.chars().count() as f32 * 7.5
        }
    }
}

/// Контур панели как в шейдере: скругление суперэллипсом степени 4 (непрерывная кривизна).
fn squircle(factory: &ID2D1Factory1, rc: D2D_RECT_F, r: f32) -> Result<ID2D1PathGeometry1> {
    unsafe {
        let geo = factory.CreatePathGeometry()?;
        let sink = geo.Open()?;
        let corners = [
            (rc.right - r, rc.top + r, -std::f32::consts::FRAC_PI_2),
            (rc.right - r, rc.bottom - r, 0.0),
            (rc.left + r, rc.bottom - r, std::f32::consts::FRAC_PI_2),
            (rc.left + r, rc.top + r, std::f32::consts::PI),
        ];
        let n = 14;
        let mut pts = Vec::with_capacity(4 * (n + 1));
        for (cx, cy, a0) in corners {
            for i in 0..=n {
                let a = a0 + std::f32::consts::FRAC_PI_2 * i as f32 / n as f32;
                let (sn, cs) = a.sin_cos();
                let x = cx + r * cs.signum() * cs.abs().sqrt();
                let y = cy + r * sn.signum() * sn.abs().sqrt();
                pts.push(Vector2 { x, y });
            }
        }
        sink.BeginFigure(pts[0], D2D1_FIGURE_BEGIN_FILLED);
        sink.AddLines(&pts[1..]);
        sink.EndFigure(D2D1_FIGURE_END_CLOSED);
        sink.Close()?;
        Ok(geo)
    }
}

fn gradient(d: &ID2D1DeviceContext, stops: &[D2D1_GRADIENT_STOP], y0: f32, y1: f32) -> Result<ID2D1LinearGradientBrush> {
    unsafe {
        let coll = d.CreateGradientStopCollection(
            stops,
            D2D1_COLOR_SPACE_SRGB,
            D2D1_COLOR_SPACE_SRGB,
            D2D1_BUFFER_PRECISION_8BPC_UNORM,
            D2D1_EXTEND_MODE_CLAMP,
            D2D1_COLOR_INTERPOLATION_MODE_STRAIGHT,
        )?;
        let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES { startPoint: Vector2 { x: 0.0, y: y0 }, endPoint: Vector2 { x: 0.0, y: y1 } };
        d.CreateLinearGradientBrush(&props, None, &coll)
    }
}

fn stop(position: f32, c: D2D1_COLOR_F) -> D2D1_GRADIENT_STOP {
    D2D1_GRADIENT_STOP { position, color: c }
}

/// Размер окна в физических пикселях для масштаба s.
fn win_size(s: f32) -> (i32, i32) {
    (((PW + 2.0 * MARGIN) * s).round() as i32, ((PH + 2.0 * MARGIN) * s).round() as i32)
}

fn window_rect(hwnd: HWND) -> RECT {
    let mut wr = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut wr);
    }
    wr
}

/// Цвета светофора macOS: заливка (#FF5F57, #FEBC2E, #28C840), ободок, значок.
const LIGHT_COLORS: [((f32, f32, f32), (f32, f32, f32), (f32, f32, f32)); 3] = [
    ((1.0, 0.373, 0.341), (0.886, 0.275, 0.247), (0.302, 0.0, 0.0)),
    ((0.996, 0.737, 0.180), (0.882, 0.631, 0.086), (0.600, 0.341, 0.0)),
    ((0.157, 0.784, 0.251), (0.102, 0.671, 0.161), (0.0, 0.396, 0.0)),
];

impl Res {
    /// Графика окна и фон первого кадра. Захват (Backdrop) здесь не запускается: см. start_backdrop.
    fn new(hwnd: HWND, s: f32, _mon: RECT, _bg: Bg, t: &mut Times) -> Result<Res> {
        let (w, h) = win_size(s);
        let t0 = Instant::now();
        let g = Gfx::new(hwnd, w as u32, h as u32)?;
        t.gfx = ms_since(t0);
        let t0 = Instant::now();
        #[allow(unused_mut)]
        let mut glass = WindowGlass::new(&g, "настройки");
        t.glass = ms_since(t0);
        let t0 = Instant::now();
        #[cfg(test)]
        if _bg != Bg::Pending {
            let wr = window_rect(hwnd);
            if _bg == Bg::Screen {
                glass.ready = glass.shader.as_ref().is_some_and(|shader| shader.backdrop_from_screen(&g, wr.left, wr.top));
            }
            if !glass.ready {
                glass.load_wallpaper(&g, _mon, wr);
            }
        }
        t.bg = ms_since(t0);
        let t0 = Instant::now();
        let d = &g.d2d;
        let brush = unsafe { d.CreateSolidColorBrush(&color(1.0, 1.0, 1.0, 1.0), None)? };
        let rim = gradient(d, &[stop(0.0, color(1.0, 1.0, 1.0, 0.24)), stop(0.5, color(1.0, 1.0, 1.0, 0.07)), stop(1.0, color(1.0, 1.0, 1.0, 0.04))], 0.0, 1.0)?;
        let light = |i: usize| -> Result<ID2D1LinearGradientBrush> {
            let (c, _, _) = LIGHT_COLORS[i];
            let top = rgb(lighten(c, 0.10), 1.0);
            let bot = color(c.0 * 0.93, c.1 * 0.93, c.2 * 0.93, 1.0);
            gradient(d, &[stop(0.0, top), stop(0.55, rgb(c, 1.0)), stop(1.0, bot)], 0.0, 1.0)
        };
        let lights = [light(0)?, light(1)?, light(2)?];
        let round: ID2D1StrokeStyle = unsafe {
            let p = D2D1_STROKE_STYLE_PROPERTIES1 {
                startCap: D2D1_CAP_STYLE_ROUND,
                endCap: D2D1_CAP_STYLE_ROUND,
                dashCap: D2D1_CAP_STYLE_ROUND,
                lineJoin: D2D1_LINE_JOIN_ROUND,
                miterLimit: 1.0,
                dashStyle: D2D1_DASH_STYLE_SOLID,
                dashOffset: 0.0,
                transformType: D2D1_STROKE_TRANSFORM_TYPE_NORMAL,
            };
            g.d2d_factory.CreateStrokeStyle(&p, None)?.cast()?
        };
        let span = PH - 4.0 - VIEW_TOP;
        let fade: ID2D1Brush = gradient(
            d,
            &[
                stop(0.0, color(0.0, 0.0, 0.0, 0.0)),
                stop(6.0 / span, color(0.0, 0.0, 0.0, 1.0)),
                stop((span - 14.0) / span, color(0.0, 0.0, 0.0, 1.0)),
                stop(1.0, color(0.0, 0.0, 0.0, 0.0)),
            ],
            VIEW_TOP,
            PH - 4.0,
        )?
        .cast()?;
        let panel = squircle(&g.d2d_factory, rect(0.0, 0.0, PW, PH), RADIUS)?;
        let outside_panel = unsafe {
            let factory = &g.d2d_factory;
            let bounds = factory.CreateRectangleGeometry(&rect(-PW, -PH, 2.0 * PW, 2.0 * PH))?;
            let outside = factory.CreatePathGeometry()?;
            let sink = outside.Open()?;
            bounds.CombineWithGeometry(&panel, D2D1_COMBINE_MODE_EXCLUDE, None, 0.1, &sink)?;
            sink.Close()?;
            outside
        };
        let dw = &g.dwrite;
        let text = w!("Segoe UI Variable Text");
        let icons = icon_family();
        let lead = DWRITE_TEXT_ALIGNMENT_LEADING;
        let center = DWRITE_TEXT_ALIGNMENT_CENTER;
        let caption_wrap = text_format(dw, text, DWRITE_FONT_WEIGHT_NORMAL, 12.0, lead)?;
        unsafe {
            caption_wrap.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP)?;
            caption_wrap.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR)?;
        }
        let f = Fonts {
            title: text_format(dw, w!("Segoe UI Variable Display"), DWRITE_FONT_WEIGHT_SEMI_BOLD, 28.0, lead)?,
            text: text_format(dw, text, DWRITE_FONT_WEIGHT_NORMAL, 14.0, lead)?,
            text_r: text_format(dw, text, DWRITE_FONT_WEIGHT_NORMAL, 14.0, DWRITE_TEXT_ALIGNMENT_TRAILING)?,
            small: text_format(dw, text, DWRITE_FONT_WEIGHT_NORMAL, 12.0, lead)?,
            caption_wrap,
            head: text_format(dw, text, DWRITE_FONT_WEIGHT_SEMI_BOLD, 14.0, lead)?,
            seg: text_format(dw, text, DWRITE_FONT_WEIGHT_NORMAL, 12.0, center)?,
            btn: text_format(dw, text, DWRITE_FONT_WEIGHT_MEDIUM, 13.0, center)?,
            badge: text_format(dw, icons, DWRITE_FONT_WEIGHT_NORMAL, 18.0, center)?,
            icon: text_format(dw, icons, DWRITE_FONT_WEIGHT_NORMAL, 14.0, center)?,
        };
        let mut bw = default_bw();
        bw[Id::Restart.idx()] = measure(dw, &f.btn, "Перезапустить") + 30.0;
        bw[Id::Exit.idx()] = (measure(dw, &f.btn, "Выход") + 30.0).max(bw[Id::Restart.idx()]);
        bw[Id::BannerRestart.idx()] = measure(dw, &f.btn, "Перезапустить") + 26.0;
        bw[Id::OpenFolder.idx()] = measure(dw, &f.text, "Открыть папку") + 2.0;
        bw[Id::LockscreenPreview.idx()] = measure(dw, &f.btn, LOCKSCREEN_PREVIEW) + 30.0;
        bw[Id::UpdateCheckNow.idx()] = measure(dw, &f.btn, "Проверить") + 30.0;
        bw[Id::UpdateInstall.idx()] = measure(dw, &f.btn, "Установить") + 30.0;
        bw[Id::PluginOpenSurround.idx()] = measure(dw, &f.btn, "Открыть панель Surround") + 30.0;
        bw[Id::PluginDiscord.idx()] = measure(dw, &f.btn, "Настроить") + 30.0;
        bw[Id::PluginOpenFolder.idx()] = measure(dw, &f.text, "Открыть папку плагинов") + 2.0;
        bw[Id::DiscordId.idx()] = measure(dw, &f.btn, "Вставить") + 30.0;
        bw[Id::DiscordConnect.idx()] = measure(dw, &f.btn, "Подключить") + 30.0;
        bw[Id::IconCustomColor.idx()] = measure(dw, &f.btn, "Выбрать цвет…") + 30.0;
        bw[Id::IconApplyScope.idx()] = measure(dw, &f.btn, "Применить") + 30.0;
        let mut pop_w = [200.0f32; N_ID];
        for id in ALL {
            if let Kind::Choice(opts, _) = spec(id).kind {
                if is_seg(id) {
                    let m = opts.iter().map(|o| measure(dw, &f.seg, o.short)).fold(0.0f32, f32::max);
                    bw[id.idx()] = ((m + 28.0) * opts.len() as f32).max(70.0 * opts.len() as f32);
                } else {
                    let m = opts.iter().map(|o| measure(dw, &f.text, o.short)).fold(0.0f32, f32::max);
                    bw[id.idx()] = m + 10.0 + 28.0;
                    pop_w[id.idx()] = opts.iter().map(|o| measure(dw, &f.text, o.menu)).fold(0.0f32, f32::max);
                }
            }
        }
        let banner_tw = measure(dw, &f.text, BANNER_TEXT);
        t.res = ms_since(t0);
        Ok(Res { g, glass, outside_panel, brush, rim, lights, round, fade, panel, f, bw, pop_w, banner_tw, pack_bmp: RefCell::new(Default::default()), liquid_preview: RefCell::new(None) })
    }

    fn color(&self, c: D2D1_COLOR_F) -> &ID2D1SolidColorBrush {
        unsafe { self.brush.SetColor(&c) };
        &self.brush
    }

    fn fill_rr(&self, rc: D2D_RECT_F, r: f32, c: D2D1_COLOR_F) {
        let rr = D2D1_ROUNDED_RECT { rect: rc, radiusX: r, radiusY: r };
        unsafe { self.g.d2d.FillRoundedRectangle(&rr, self.color(c)) };
    }

    /// Кромка стекла: светлее сверху. lw: толщина (1 физ. пиксель = 1/scale).
    fn rim_rr(&self, rc: D2D_RECT_F, r: f32, alpha: f32, lw: f32) {
        if alpha <= 0.003 {
            return;
        }
        let rc = rect(rc.left + lw / 2.0, rc.top + lw / 2.0, rc.right - lw / 2.0, rc.bottom - lw / 2.0);
        let rr = D2D1_ROUNDED_RECT { rect: rc, radiusX: (r - lw / 2.0).max(0.0), radiusY: (r - lw / 2.0).max(0.0) };
        unsafe {
            self.rim.SetStartPoint(Vector2 { x: 0.0, y: rc.top });
            self.rim.SetEndPoint(Vector2 { x: 0.0, y: rc.bottom });
            self.rim.SetOpacity(alpha.min(1.0));
            self.g.d2d.DrawRoundedRectangle(&rr, &self.rim, lw, None);
        }
    }

    /// Блик-заливка (тот же градиент): объём сверху.
    fn sheen_rr(&self, rc: D2D_RECT_F, r: f32, alpha: f32) {
        if alpha <= 0.003 {
            return;
        }
        let rr = D2D1_ROUNDED_RECT { rect: rc, radiusX: r, radiusY: r };
        unsafe {
            self.rim.SetStartPoint(Vector2 { x: 0.0, y: rc.top });
            self.rim.SetEndPoint(Vector2 { x: 0.0, y: rc.bottom });
            self.rim.SetOpacity(alpha.min(1.0));
            self.g.d2d.FillRoundedRectangle(&rr, &self.rim);
        }
    }

    /// Мягкая тень под всплывающим элементом (стопка полупрозрачных скруглений).
    fn shadow_rr(&self, rc: D2D_RECT_F, r: f32, a: f32, steps: i32, dy: f32) {
        for i in (1..=steps).rev() {
            let e = i as f32 * 2.0;
            self.fill_rr(rect(rc.left - e, rc.top - e + dy, rc.right + e, rc.bottom + e + dy), r + e, color(0.0, 0.0, 0.0, 0.035 * a));
        }
    }

    fn circle(&self, cx: f32, cy: f32, r: f32, c: D2D1_COLOR_F) {
        let e = D2D1_ELLIPSE { point: Vector2 { x: cx, y: cy }, radiusX: r, radiusY: r };
        unsafe { self.g.d2d.FillEllipse(&e, self.color(c)) };
    }

    fn ring(&self, cx: f32, cy: f32, r: f32, c: D2D1_COLOR_F, w: f32) {
        let e = D2D1_ELLIPSE { point: Vector2 { x: cx, y: cy }, radiusX: r, radiusY: r };
        unsafe { self.g.d2d.DrawEllipse(&e, self.color(c), w, None) };
    }

    fn line(&self, x0: f32, y0: f32, x1: f32, y1: f32, c: D2D1_COLOR_F, w: f32) {
        unsafe { self.g.d2d.DrawLine(Vector2 { x: x0, y: y0 }, Vector2 { x: x1, y: y1 }, self.color(c), w, None) };
    }

    /// Линия с круглыми концами (значки).
    fn rline(&self, x0: f32, y0: f32, x1: f32, y1: f32, c: D2D1_COLOR_F, w: f32) {
        unsafe { self.g.d2d.DrawLine(Vector2 { x: x0, y: y0 }, Vector2 { x: x1, y: y1 }, self.color(c), w, &self.round) };
    }

    /// Ломаная с круглыми концами и стыками (галочка, шевроны).
    fn polyline(&self, pts: &[(f32, f32)], c: D2D1_COLOR_F, w: f32) {
        let Some(geo) = self.path(pts, false) else { return };
        unsafe { self.g.d2d.DrawGeometry(&geo, self.color(c), w, &self.round) };
    }

    fn fill_poly(&self, pts: &[(f32, f32)], c: D2D1_COLOR_F) {
        let Some(geo) = self.path(pts, true) else { return };
        unsafe { self.g.d2d.FillGeometry(&geo, self.color(c), None) };
    }

    fn path(&self, pts: &[(f32, f32)], closed: bool) -> Option<ID2D1PathGeometry1> {
        if pts.len() < 2 {
            return None;
        }
        unsafe {
            let geo = self.g.d2d_factory.CreatePathGeometry().ok()?;
            let sink = geo.Open().ok()?;
            let v: Vec<Vector2> = pts.iter().map(|&(x, y)| Vector2 { x, y }).collect();
            sink.BeginFigure(v[0], if closed { D2D1_FIGURE_BEGIN_FILLED } else { D2D1_FIGURE_BEGIN_HOLLOW });
            sink.AddLines(&v[1..]);
            sink.EndFigure(if closed { D2D1_FIGURE_END_CLOSED } else { D2D1_FIGURE_END_OPEN });
            sink.Close().ok()?;
            Some(geo)
        }
    }

    /// Клин круга от угла a0 до a1 (радианы, по часовой от оси x).
    fn wedge(&self, cx: f32, cy: f32, r: f32, a0: f32, a1: f32, c: D2D1_COLOR_F) {
        unsafe {
            let Ok(geo) = self.g.d2d_factory.CreatePathGeometry() else { return };
            let Ok(sink) = geo.Open() else { return };
            sink.BeginFigure(Vector2 { x: cx, y: cy }, D2D1_FIGURE_BEGIN_FILLED);
            sink.AddLine(Vector2 { x: cx + r * a0.cos(), y: cy + r * a0.sin() });
            let arc = D2D1_ARC_SEGMENT {
                point: Vector2 { x: cx + r * a1.cos(), y: cy + r * a1.sin() },
                size: D2D_SIZE_F { width: r, height: r },
                rotationAngle: 0.0,
                sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE,
                arcSize: D2D1_ARC_SIZE_SMALL,
            };
            sink.AddArc(&arc);
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            if sink.Close().is_err() {
                return;
            }
            self.g.d2d.FillGeometry(&geo, self.color(c), None);
        }
    }

    fn text(&self, s: &str, f: &IDWriteTextFormat, rc: D2D_RECT_F, c: D2D1_COLOR_F) {
        let t: Vec<u16> = s.encode_utf16().collect();
        unsafe { self.g.d2d.DrawText(&t, f, &rc, self.color(c), D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL) };
    }

    fn glyph(&self, g: u16, f: &IDWriteTextFormat, rc: D2D_RECT_F, c: D2D1_COLOR_F) {
        unsafe { self.g.d2d.DrawText(&[g], f, &rc, self.color(c), D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL) };
    }

    /// Превью набора иконок (PNG из pack.json), кэш по id набора. None: картинки нет или она не читается.
    fn pack_preview(&self, pack: &crate::iconthemes::Pack) -> Option<ID2D1Bitmap1> {
        if let Some(b) = self.pack_bmp.borrow().get(&pack.id) {
            return b.clone();
        }
        let bmp = pack.preview.as_ref().and_then(|p| crate::icons::from_file_plain(&p.to_string_lossy(), 192)).and_then(|ic| {
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT { format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
                colorContext: ManuallyDrop::new(None),
            };
            unsafe { self.g.d2d.CreateBitmap(D2D_SIZE_U { width: ic.w, height: ic.h }, Some(ic.pixels.as_ptr() as *const _), ic.w * 4, &props).ok() }
        });
        self.pack_bmp.borrow_mut().insert(pack.id.clone(), bmp.clone());
        bmp
    }
}

fn white(a: f32) -> D2D1_COLOR_F {
    color(1.0, 1.0, 1.0, a)
}

fn rgb(c: (f32, f32, f32), a: f32) -> D2D1_COLOR_F {
    color(c.0, c.1, c.2, a)
}

fn mix(a: D2D1_COLOR_F, b: D2D1_COLOR_F, t: f32) -> D2D1_COLOR_F {
    let t = t.clamp(0.0, 1.0);
    color(lerp(a.r, b.r, t), lerp(a.g, b.g, t), lerp(a.b, b.b, t), lerp(a.a, b.a, t))
}

fn lighten(c: (f32, f32, f32), k: f32) -> (f32, f32, f32) {
    (lerp(c.0, 1.0, k), lerp(c.1, 1.0, k), lerp(c.2, 1.0, k))
}

fn xform(sk: f32, ox: f32, oy: f32) -> Matrix3x2 {
    Matrix3x2 { m11: sk, m12: 0.0, m21: 0.0, m22: sk, m31: ox, m32: oy }
}

fn glass_panel(base: Matrix3x2, rc: D2D_RECT_F, radius: f32, params: &DockParams) -> DockParams {
    let s = base.m11;
    DockParams {
        panel_center: [base.m31 + (rc.left + rc.right) * s / 2.0, base.m32 + (rc.top + rc.bottom) * s / 2.0],
        panel_half: [(rc.right - rc.left) * s / 2.0, (rc.bottom - rc.top) * s / 2.0],
        radius: radius * s,
        ..*params
    }
}

/// Пружина с новыми параметрами, но с той же позицией и скоростью (без рывка).
fn retune(sp: &Spring, response: f32, damping: f32, target: f32) -> Spring {
    let mut n = Spring::unit(sp.value, response, damping);
    n.velocity = sp.velocity;
    n.target = target;
    n
}

/// Цвет акцента для самого окна настроек (разноцветный = синий, как в macOS).
fn accent_rgb(i: usize) -> (f32, f32, f32) {
    ACCENTS.get(i).map(|a| a.2).unwrap_or(BLUE)
}

// ---------------- состояние окна ----------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum After {
    Nothing,
    Quit,
    Restart,
}

/// Действия, которые нельзя делать, пока занят RefCell (они синхронно шлют сообщения окну).
#[derive(Default)]
struct Post {
    capture: Option<bool>,
    minimize: bool,
    center: bool,
    rebuild: bool,
    open_folder: bool,
    check_updates: bool,
    install_update: bool,
    /// выбран набор иконок: применить системные иконки (запуск с правами администратора)
    apply_icons: Option<String>,
    choose_icon_color: bool,
    apply_icon_scope: bool,
    preview_lockscreen: bool,
    start_backdrop: bool,
    stop_backdrop: bool,
    destroy: bool,
}

struct St {
    hwnd: HWND,
    s: f32,
    hmon: HMONITOR,
    mon: RECT,
    win_w: i32,
    win_h: i32,
    res: Option<Res>,
    appearance: GlassAppearance,
    /// захват фона ещё не запущен: запустим после анимации появления (или сразу при перемещении окна)
    backdrop_pending: bool,
    vals: Values,
    section: usize,
    lay: Lay,
    /// выбранный набор иконок (id)
    icon_theme: String,
    // пружины
    op: Spring,
    sc: Spring,
    side_y: Spring,
    side_hover: [Spring; N_SEC],
    /// рамка строки поиска: 1 = в фокусе
    search_a: Spring,
    content_a: Spring,
    hov: [Spring; N_ID],
    press: [Spring; N_ID],
    /// переключатель 0/1; сегменты и кружки акцента: номер выбранного
    knob: [Spring; N_ID],
    slide: [Spring; N_ID],
    /// 1 = контрол доступен, 0 = приглушён
    en: [Spring; N_ID],
    /// цвет акцента (r, g, b): меняется плавно
    acc: [Spring; 3],
    lights: Spring,
    scroll: Spring,
    banner: Spring,
    sbar: Spring,
    pop: Spring,
    pop_hl_y: Spring,
    pop_hl_a: Spring,
    popup: Option<Popup>,
    // ввод
    mouse: Option<(f32, f32)>,
    hover: Option<Hit>,
    pressed: Option<Hit>,
    recording_hotkey: Option<Id>,
    recorded_vk: Option<u16>,
    /// строка поиска: текст (UTF-16 из WM_CHAR, пары склеиваются), он же строкой, фокус
    qbuf: Vec<u16>,
    query: String,
    search_focus: bool,
    /// последний показанный статус обновлений (для перерисовки по таймеру)
    upd_status: String,
    /// сводка статусов плагинов (раздел «Плагины» перерисовывается, когда она меняется)
    plug_sig: String,
    drag: Option<Id>,
    /// перетаскивание бегунка прокрутки: (y мыши в начале, прокрутка в начале)
    sb_drag: Option<(f32, f32)>,
    /// колесо над ползунком
    wheel: crate::ccenter::WheelAcc,
    sbar_timer: bool,
    tracking: bool,
    active: bool,
    minimized: bool,
    /// секунда после открытия, за которую уже записан кадр в лог (диагностика)
    diag_sec: Option<u64>,
    diag_t0: Instant,
    in_move: bool,
    closing: bool,
    after: After,
    need_frame: bool,
    backdrop_fresh: bool,
    last_pos: (i32, i32),
    last_frame: Instant,
    opened: Instant,
}

impl St {
    /// capture: потом запустить захват WGC (в тестах false: только фон первого кадра).
    #[allow(clippy::too_many_arguments)]
    fn new(hwnd: HWND, s: f32, hmon: HMONITOR, mon: RECT, section: usize, bg: Bg, capture: bool, t: &mut Times) -> Result<St> {
        let t0 = Instant::now();
        // свежий список наборов иконок (папку могли пополнить, пока окно было закрыто)
        crate::iconthemes::rescan();
        let cached = autostart_cached();
        let vals = Values::load(&store_get, cached.unwrap_or(false));
        let appearance = GlassAppearance::load("settings");
        t.load = ms_since(t0);
        let res = Res::new(hwnd, s, mon, bg, t)?;
        let (win_w, win_h) = win_size(s);
        let section = section.min(N_SEC - 1);
        let a = accent_rgb(vals.choice(Id::Accent));
        let mut st = St {
            hwnd,
            s,
            hmon,
            mon,
            win_w,
            win_h,
            res: Some(res),
            appearance,
            backdrop_pending: capture && appearance.live(),
            vals,
            section,
            lay: layout(section),
            icon_theme: store_get(crate::iconthemes::THEME_KEY).map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).unwrap_or_else(|| crate::iconthemes::STANDARD.into()),
            // первый кадр уже видимый: появление начинается не с пустоты
            op: Spring::unit(0.80, 0.28, 0.92),
            sc: Spring::unit(0.975, 0.30, 0.86),
            side_y: Spring::apple(side_item(side_pos(section)).top, 0.34, 0.80),
            side_hover: [Spring::unit(0.0, 0.18, 1.0); N_SEC],
            search_a: Spring::unit(0.0, 0.18, 1.0),
            content_a: Spring::unit(1.0, 0.24, 0.92),
            hov: [Spring::unit(0.0, 0.18, 1.0); N_ID],
            press: [Spring::unit(0.0, 0.14, 0.72); N_ID],
            knob: [Spring::unit(0.0, 0.30, 0.74); N_ID],
            slide: [Spring::unit(0.0, 0.16, 0.95); N_ID],
            en: [Spring::unit(1.0, 0.25, 1.0); N_ID],
            acc: [Spring::unit(a.0, 0.35, 1.0), Spring::unit(a.1, 0.35, 1.0), Spring::unit(a.2, 0.35, 1.0)],
            lights: Spring::unit(0.0, 0.16, 1.0),
            scroll: Spring::apple(0.0, 0.30, 1.0),
            banner: Spring::unit(0.0, 0.36, 0.82),
            sbar: Spring::unit(0.0, 0.20, 1.0),
            pop: Spring::unit(0.0, 0.22, 0.92),
            pop_hl_y: Spring::apple(0.0, 0.16, 1.0),
            pop_hl_a: Spring::unit(0.0, 0.14, 1.0),
            popup: None,
            mouse: None,
            hover: None,
            pressed: None,
            recording_hotkey: None,
            recorded_vk: None,
            qbuf: Vec::new(),
            query: String::new(),
            search_focus: false,
            upd_status: String::new(),
            plug_sig: plugins_sig(),
            drag: None,
            sb_drag: None,
            wheel: crate::ccenter::WheelAcc::new(),
            sbar_timer: false,
            tracking: false,
            active: true,
            minimized: false,
            diag_sec: None,
            diag_t0: Instant::now(),
            in_move: false,
            closing: false,
            after: After::Nothing,
            need_frame: true,
            backdrop_fresh: true,
            last_pos: (i32::MIN, i32::MIN),
            last_frame: Instant::now(),
            opened: Instant::now(),
        };
        BASELINE.with(|b| {
            let mut b = b.borrow_mut();
            if b.is_none() {
                *b = Some(vals);
            }
        });
        st.sync(true);
        st.sync_upd_timer();
        st.op.set(1.0);
        st.sc.set(1.0);
        if cached.is_none() {
            autostart_query_async(hwnd);
        }
        Ok(st)
    }

    fn bw(&self) -> [f32; N_ID] {
        self.res.as_ref().map(|r| r.bw).unwrap_or_else(default_bw)
    }

    fn accent(&self) -> (f32, f32, f32) {
        (self.acc[0].value.clamp(0.0, 1.0), self.acc[1].value.clamp(0.0, 1.0), self.acc[2].value.clamp(0.0, 1.0))
    }

    fn banner_needed(&self) -> bool {
        BASELINE.with(|b| b.borrow().as_ref().map(|v| v.restart_key() != self.vals.restart_key()).unwrap_or(false))
    }

    fn banner_rect(&self) -> D2D_RECT_F {
        let tw = self.res.as_ref().map(|r| r.banner_tw).unwrap_or(190.0);
        banner_rect(&self.bw(), tw)
    }

    fn max_scroll(&self) -> f32 {
        let pad = if self.banner.target > 0.5 { 16.0 + BANNER_H + 12.0 } else { 16.0 };
        (self.lay.bottom + pad - PH).max(0.0)
    }

    /// Полоса прокрутки: (дорожка, верх бегунка, высота бегунка). None: прокручивать нечего.
    fn sb_geom(&self) -> Option<(D2D_RECT_F, f32, f32)> {
        let ms = self.max_scroll();
        if ms <= 0.5 {
            return None;
        }
        let (y0, y1) = (VIEW_TOP + 6.0, PH - 10.0);
        let th = y1 - y0;
        let view = PH - VIEW_TOP;
        let h = (th * view / (view + ms)).clamp(28.0, th);
        let t = (self.scroll.value / ms).clamp(0.0, 1.0);
        Some((rect(SB_X0, y0, SB_X1, y1), y0 + t * (th - h), h))
    }

    /// Цели пружин по текущим значениям. snap: сразу, без анимации.
    fn sync(&mut self, snap: bool) {
        let set = |sp: &mut Spring, v: f32| if snap { sp.snap(v) } else { sp.set(v) };
        for id in ALL {
            let i = id.idx();
            match spec(id).kind {
                Kind::Toggle(_) => set(&mut self.knob[i], if self.vals.on(id) { 1.0 } else { 0.0 }),
                Kind::Slider { .. } => {
                    let t = self.vals.slider_t(id);
                    set(&mut self.slide[i], t);
                }
                Kind::Choice(..) | Kind::Accent => set(&mut self.knob[i], self.vals.choice(id) as f32),
                Kind::Action | Kind::Hotkey => {}
            }
            if let Some(slot) = id.pack_slot() {
                let on = crate::iconthemes::list().get(slot).is_some_and(|p| p.id == self.icon_theme);
                set(&mut self.knob[i], if on { 1.0 } else { 0.0 });
            }
            set(&mut self.en[i], if self.vals.enabled(id) { 1.0 } else { 0.0 });
        }
        let a = accent_rgb(self.vals.choice(Id::Accent));
        for (sp, v) in self.acc.iter_mut().zip([a.0, a.1, a.2]) {
            set(sp, v);
        }
        let b = if self.banner_needed() { 1.0 } else { 0.0 };
        set(&mut self.banner, b);
        let ms = self.max_scroll();
        if self.scroll.target > ms {
            self.scroll.set(ms);
        }
    }

    /// В строке поиска есть текст: справа результаты вместо раздела.
    fn searching(&self) -> bool {
        !self.query.trim().is_empty()
    }

    /// Текст поиска изменился: пересобрать правую часть (раздел или результаты).
    fn apply_query(&mut self) {
        self.query = String::from_utf16_lossy(&self.qbuf);
        self.popup = None;
        self.pop.snap(0.0);
        self.recording_hotkey = None;
        self.lay = if self.searching() { search(&self.query) } else { layout(self.section) };
        self.scroll.snap(0.0);
        self.hover = None;
        self.pressed = None;
        self.drag = None;
        self.sb_drag = None;
        self.sbar.snap(0.0);
        self.sync(true);
        self.sync_upd_timer();
        self.need_frame = true;
    }

    fn clear_query(&mut self) {
        if !self.qbuf.is_empty() {
            self.qbuf.clear();
            self.apply_query();
        }
    }

    /// Символ из WM_CHAR в строку поиска.
    fn query_char(&mut self, c: u16) {
        match c {
            8 => {
                // Backspace: убрать символ, пару UTF-16 целиком
                if let Some(last) = self.qbuf.pop() {
                    if (0xDC00..0xE000).contains(&last) {
                        self.qbuf.pop();
                    }
                }
            }
            0..=31 | 127 => return,
            // пробел в начале не нужен
            32 if self.qbuf.is_empty() => return,
            _ => {
                if self.qbuf.len() >= 64 {
                    return;
                }
                self.qbuf.push(c);
            }
        }
        // половинку пары не показываем, ждём вторую
        if self.qbuf.last().is_some_and(|l| (0xD800..0xDC00).contains(l)) {
            return;
        }
        self.apply_query();
    }

    /// Таймер статуса обновлений: нужен, пока на экране раздел «Обновления» или результаты поиска.
    fn sync_upd_timer(&self) {
        unsafe {
            if self.section == SECTION_UPDATES || self.section == SECTION_PLUGINS || self.searching() {
                SetTimer(Some(self.hwnd), T_UPD, 700, None);
            } else {
                let _ = KillTimer(Some(self.hwnd), T_UPD);
            }
        }
    }

    fn set_search_focus(&mut self, on: bool) {
        self.search_focus = on;
        self.search_a.set(if on { 1.0 } else { 0.0 });
        self.need_frame = true;
    }

    fn set_section(&mut self, i: usize) {
        let i = i.min(N_SEC - 1);
        let was_searching = !self.qbuf.is_empty();
        if i == self.section && !was_searching {
            return;
        }
        self.qbuf.clear();
        self.query.clear();
        self.popup = None;
        self.pop.snap(0.0);
        self.section = i;
        self.recording_hotkey = None;
        self.lay = layout(i);
        self.side_y.set(side_item(side_pos(i)).top);
        self.content_a.snap(0.0);
        self.content_a.set(1.0);
        self.scroll.snap(0.0);
        self.sync_layout();
    }

    fn sync_layout(&mut self) {
        self.hover = None;
        self.pressed = None;
        self.drag = None;
        self.sb_drag = None;
        self.sync(false);
        let max = self.max_scroll();
        self.scroll.snap(self.scroll.target.clamp(0.0, max));
        // длинный раздел: на миг показываем полосу прокрутки, как macOS
        if max > 0.0 {
            self.sbar.set(1.0);
        } else {
            self.sbar.snap(0.0);
        }
        self.sync_upd_timer();
        self.need_frame = true;
    }

    fn reopen(&mut self, section: usize) {
        if self.closing {
            self.closing = false;
            self.after = After::Nothing;
            self.op = retune(&self.op, 0.28, 0.92, 1.0);
            self.sc = retune(&self.sc, 0.30, 0.86, 1.0);
        }
        self.set_section(section);
        self.need_frame = true;
        self.diag_sec = None;
        self.diag_t0 = Instant::now();
    }

    fn close(&mut self, after: After, post: &mut Post) {
        if self.closing {
            return;
        }
        self.closing = true;
        self.after = after;
        self.op = retune(&self.op, 0.20, 1.0, 0.0);
        self.sc = retune(&self.sc, 0.20, 1.0, 0.97);
        self.drag = None;
        self.sb_drag = None;
        self.pressed = None;
        self.close_popup();
        post.capture = Some(false);
        self.need_frame = true;
    }

    /// Перечитать настройки (их могли поменять док или чёлка). Свои же записи ничего не меняют.
    fn reload(&mut self) {
        if self.closing {
            return;
        }
        let appearance = GlassAppearance::load("settings");
        if self.appearance != appearance {
            if self.appearance.source_changed(appearance) {
                self.backdrop_pending = appearance.live();
                self.last_pos = (i32::MIN, i32::MIN);
                if let Some(res) = &mut self.res {
                    res.glass.ready = false;
                }
            }
            self.appearance = appearance;
            self.need_frame = true;
        }
        if self.appearance.style == GlassStyle::Liquid {
            self.need_frame = true;
        }
        if self.drag.is_some() {
            return;
        }
        let nv = Values::load(&store_get, self.vals.on(Id::Autostart));
        if nv != self.vals {
            self.vals = nv;
            self.sync(false);
            self.need_frame = true;
        }
    }

    fn springs(&self) -> impl Iterator<Item = &Spring> {
        [&self.op, &self.sc, &self.side_y, &self.search_a, &self.content_a, &self.lights, &self.scroll, &self.banner, &self.sbar, &self.pop, &self.pop_hl_y, &self.pop_hl_a]
            .into_iter()
            .chain(self.side_hover.iter())
            .chain(self.hov.iter())
            .chain(self.press.iter())
            .chain(self.knob.iter())
            .chain(self.slide.iter())
            .chain(self.en.iter())
            .chain(self.acc.iter())
    }

    fn springs_mut(&mut self) -> impl Iterator<Item = &mut Spring> {
        [
            &mut self.op,
            &mut self.sc,
            &mut self.side_y,
            &mut self.search_a,
            &mut self.content_a,
            &mut self.lights,
            &mut self.scroll,
            &mut self.banner,
            &mut self.sbar,
            &mut self.pop,
            &mut self.pop_hl_y,
            &mut self.pop_hl_a,
        ]
        .into_iter()
        .chain(self.side_hover.iter_mut())
        .chain(self.hov.iter_mut())
        .chain(self.press.iter_mut())
        .chain(self.knob.iter_mut())
        .chain(self.slide.iter_mut())
        .chain(self.en.iter_mut())
        .chain(self.acc.iter_mut())
    }

    fn wants_frames(&self) -> bool {
        if self.minimized && !self.closing {
            return !self.appearance.live() && self.res.as_ref().is_some_and(|r| r.glass.capturing());
        }
        self.need_frame || self.backdrop_fresh || self.closing || self.springs().any(|s| !s.settled())
    }

    /// Логические координаты панели из клиентских (физических) пикселей окна.
    fn to_logical(&self, x: i32, y: i32) -> (f32, f32) {
        let sk = self.s * self.sc.value.max(0.5);
        ((x as f32 - self.win_w as f32 / 2.0) / sk + PW / 2.0, (y as f32 - self.win_h as f32 / 2.0) / sk + PH / 2.0)
    }

    fn popup_open(&self) -> bool {
        self.popup.map(|p| !p.closing).unwrap_or(false)
    }

    fn hit(&self, x: f32, y: f32, wheel: bool) -> Option<Hit> {
        if let Some(p) = self.popup.filter(|p| !p.closing) {
            return Some(if inside(p.rc, x, y) { Hit::Pop(p.item_at(x, y)) } else { Hit::PopOut });
        }
        let banner = (self.banner.target > 0.5 && self.banner.value > 0.5).then(|| self.banner_rect());
        let on_banner = banner.map(|b| inside(b, x, y)).unwrap_or(false);
        if !on_banner && self.sb_geom().is_some() && (SB_X0 - 1.0..PW).contains(&x) && (VIEW_TOP..PH - 6.0).contains(&y) {
            return Some(Hit::Scrollbar);
        }
        hit_test_q(&self.lay, x, y, self.scroll.value, &self.bw(), banner, wheel, !self.query.is_empty())
    }

    fn row_of(&self, id: Id) -> Option<&Row> {
        self.lay.rows.iter().find(|r| r.ctl.id() == Some(id))
    }

    fn set_hover(&mut self, h: Option<Hit>) {
        if let (Some(Hit::Pop(i)), Some(p)) = (h, self.popup.as_mut()) {
            if p.hover != i {
                p.hover = i;
                if let Some(i) = i {
                    let top = p.item_top(i);
                    self.pop_hl_y.set(top);
                    self.pop_hl_a.set(1.0);
                } else {
                    self.pop_hl_a.set(0.0);
                }
            }
        }
        if h == self.hover {
            return;
        }
        self.hover = h;
        for (i, sp) in self.side_hover.iter_mut().enumerate() {
            sp.set(if h == Some(Hit::Side(i)) { 1.0 } else { 0.0 });
        }
        for (i, sp) in self.hov.iter_mut().enumerate() {
            sp.set(if matches!(h, Some(Hit::Ctl(id)) if id.idx() == i) { 1.0 } else { 0.0 });
        }
        if h == Some(Hit::Scrollbar) {
            self.sbar.set(1.0);
        }
    }

    /// Слайдер под курсором: значение по x (в координатах панели). Пишем сразу: модули применяют на лету.
    fn drag_slider(&mut self, id: Id, x: f32) {
        if !self.vals.enabled(id) {
            return;
        }
        let bw = self.bw();
        let Some(row) = self.row_of(id) else { return };
        let rc = ctl_rect(row, &bw);
        let t = (x - rc.left) / (rc.right - rc.left).max(1.0);
        if self.vals.set_slider_t(id, t) {
            // The bar owns a GPU surface per monitor. Preview its value while dragging,
            // and replace the surface once when released rather than at pointer frequency.
            if id != Id::MenubarHeight { persist(id, &self.vals); }
            self.sync(false);
        }
        self.need_frame = true;
    }

    /// Колесо над ползунком: щелчок двигает на 1/50 диапазона (кратно шагу шкалы), с Shift на один шаг шкалы.
    fn wheel_slider(&mut self, id: Id, delta: i32, fine: bool) {
        let (lo, hi, step) = self.vals.range(id);
        let notch = if fine { step } else { (((hi - lo) / 50.0) / step).round().max(1.0) * step };
        let n = self.wheel.feed(delta, 1, Instant::now());
        if n == 0 {
            return;
        }
        let v = (self.vals.slider(id) + n as f32 * notch).clamp(lo, hi);
        if hi - lo > 1e-6 && self.vals.set_slider_t(id, (v - lo) / (hi - lo)) {
            persist(id, &self.vals);
            self.sync(false);
        }
        self.need_frame = true;
    }

    fn set_choice(&mut self, id: Id, i: usize) {
        let previous = self.vals.choice(id);
        if self.vals.set_choice(id, i) {
            if !persist(id, &self.vals) {
                self.vals.set_choice(id, previous);
            }
            self.sync(false);
        }
    }

    fn open_popup(&mut self, id: Id) {
        let Kind::Choice(opts, _) = spec(id).kind else { return };
        let bw = self.bw();
        let Some(row) = self.row_of(id) else { return };
        let mut cap = ctl_rect(row, &bw);
        cap.top -= self.scroll.value;
        cap.bottom -= self.scroll.value;
        let tw = self.res.as_ref().map(|r| r.pop_w[id.idx()]).unwrap_or(200.0);
        let w = (tw + 2.0 * POP_PAD + POP_CHECK_W + 18.0).max(cap.right - cap.left + 2.0 * POP_PAD);
        let sel = self.vals.choice(id).min(opts.len() - 1);
        let rc = popup_rect(cap, opts.len(), sel, w);
        let p = Popup { id, rc, n: opts.len(), hover: Some(sel), anchor: ((rc.left + rc.right) / 2.0, (cap.top + cap.bottom) / 2.0), closing: false };
        self.pop_hl_y.snap(p.item_top(sel));
        self.pop_hl_a.snap(1.0);
        self.popup = Some(p);
        self.pop.snap(0.0);
        self.pop.set(1.0);
        self.hov[id.idx()].set(0.0);
        self.need_frame = true;
    }

    fn close_popup(&mut self) {
        if let Some(p) = self.popup.as_mut() {
            if !p.closing {
                p.closing = true;
                self.pop = retune(&self.pop, 0.16, 1.0, 0.0);
                self.need_frame = true;
            }
        }
    }

    fn choose(&mut self, i: usize) {
        let Some(p) = self.popup else { return };
        self.set_choice(p.id, i);
        self.close_popup();
    }

    fn activate(&mut self, h: Hit, x: f32, post: &mut Post) {
        let recording = self.recording_hotkey.take();
        if !matches!(h, Hit::Search | Hit::SearchClear) && self.search_focus {
            self.set_search_focus(false);
        }
        match h {
            Hit::Light(0) => self.close(After::Nothing, post),
            Hit::Light(1) => post.minimize = true,
            Hit::Light(_) => {
                post.center = true;
                if self.backdrop_pending {
                    self.backdrop_pending = false;
                    post.start_backdrop = true;
                }
            }
            Hit::Side(i) => self.set_section(i),
            Hit::Search => self.set_search_focus(true),
            Hit::SearchClear => {
                self.clear_query();
                self.set_search_focus(true);
            }
            Hit::Pop(Some(i)) => self.choose(i),
            Hit::Pop(None) | Hit::PopOut | Hit::Scrollbar => {}
            Hit::HotkeyReset(id) => {
                self.vals.set_hotkey(id, None);
                persist(id, &self.vals);
            }
            Hit::Ctl(id) => match id {
                Id::Restart | Id::BannerRestart => self.close(After::Restart, post),
                Id::Exit => self.close(After::Quit, post),
                Id::OpenFolder => post.open_folder = true,
                Id::LiquidReset => {
                    reset_liquid_values(&mut self.vals);
                    self.sync(false);
                    self.need_frame = true;
                }
                Id::WallpaperGallery => crate::wallguard::open_gallery(),
                Id::WallpaperMine => crate::wallguard::open_my_wallpapers(),
                Id::WallpaperWindows => crate::wallguard::open_windows_background(),
                Id::IconCustomColor => post.choose_icon_color = true,
                Id::IconApplyScope => post.apply_icon_scope = true,
                Id::PluginOpenFolder => crate::plugins::open_dir(),
                Id::PluginOpenSurround => {
                    crate::surround::open_panel();
                }
                Id::PluginDiscord => self.set_section(SECTION_NOTCH),
                Id::UpdateCheckNow => post.check_updates = true,
                Id::UpdateInstall => post.install_update = true,
                Id::LockscreenPreview => post.preview_lockscreen = true,
                Id::DiscordId => {
                    let id = crate::discordrpc::clipboard_text().and_then(|t| crate::discordrpc::parse_client_id(&t));
                    DISCORD_CLIP_FAIL.with(|f| f.set(id.is_none()));
                    if let Some(id) = id {
                        store_set(crate::discordrpc::CLIENT_ID_KEY, &id);
                        notify_changed();
                        crate::discordrpc::reload();
                    }
                }
                Id::DiscordRedirectCopy => {
                    let ok = crate::discordrpc::copy_redirect_uri();
                    DISCORD_REDIRECT_FEEDBACK.with(|v| v.set(if ok { 1 } else { -1 }));
                    self.need_frame = true;
                }
                Id::DiscordRedirectPaste => {
                    let ok = crate::discordrpc::paste_redirect_uri();
                    DISCORD_REDIRECT_FEEDBACK.with(|v| v.set(if ok { 2 } else { -2 }));
                    self.need_frame = true;
                }
                Id::DiscordConnect => crate::discordrpc::connect(),
                _ if id.pack_slot().is_some() => {
                    let pack = id.pack_slot().and_then(|s| crate::iconthemes::list().get(s).cloned());
                    if let Some(p) = pack {
                        self.icon_theme = p.id.clone();
                        store_set(crate::iconthemes::THEME_KEY, &p.id);
                        notify_changed();
                        self.sync(false);
                        post.apply_icons = Some(p.id.clone());
                    }
                }
                Id::NotchMic | Id::NotchOut | Id::NotchLeave => {
                    if recording != Some(id) {
                        self.recording_hotkey = Some(id);
                    }
                }
                _ => {
                    let bw = self.bw();
                    let rc = self.row_of(id).map(|r| ctl_rect(r, &bw));
                    match spec(id).kind {
                        Kind::Choice(opts, _) if is_seg(id) => {
                            if let Some(rc) = rc {
                                self.set_choice(id, seg_index(rc, x, opts.len()));
                            }
                        }
                        Kind::Choice(..) => self.open_popup(id),
                        Kind::Accent => {
                            if let Some(rc) = rc {
                                self.set_choice(id, seg_index(rc, x, ACCENTS.len()));
                            }
                        }
                        Kind::Toggle(_) => {
                            if let Some(on) = self.vals.toggle(id) {
                                let previous = self.vals;
                                self.vals.set_toggle(id, !on);
                                // «Активность Claude» в плагинах и в «Чёлке»: одна и та же настройка
                                if matches!(id, Id::NotchClaude | Id::PluginClaude) {
                                    self.vals.set_toggle(Id::NotchClaude, !on);
                                    self.vals.set_toggle(Id::PluginClaude, !on);
                                }
                                if !persist(id, &self.vals) {
                                    self.vals = previous;
                                }
                                self.sync(false);
                            }
                        }
                        _ => {}
                    }
                }
            },
        }
        self.need_frame = true;
    }

    fn end_drag(&mut self) {
        if let Some(id) = self.drag.take() {
            if id == Id::MenubarHeight && store_get(spec(id).key).as_deref() != Some(&self.vals.slider_store(id)) {
                persist(id, &self.vals);
            }
            self.press[id.idx()].set(0.0);
            self.need_frame = true;
        }
        self.sb_drag = None;
    }

    fn scroll_to(&mut self, t: f32, snap: bool) {
        let t = t.clamp(0.0, self.max_scroll());
        if snap {
            self.scroll.snap(t);
        } else {
            self.scroll.set(t);
        }
        self.sbar.set(1.0);
        self.need_frame = true;
    }

    fn frame(&mut self, post: &mut Post) {
        let now = Instant::now();
        let mut dt = now.duration_since(self.last_frame).as_secs_f32();
        // после покоя первый шаг как обычный кадр, а не скачок
        if dt > 0.1 {
            dt = 1.0 / 60.0;
        }
        let dt = dt.clamp(0.001, 0.05);
        self.last_frame = now;
        for sp in self.springs_mut() {
            sp.step(dt);
        }
        if self.closing && (self.op.value <= 0.01 || self.op.settled()) {
            post.destroy = true;
            return;
        }
        if self.popup.map(|p| p.closing).unwrap_or(false) && (self.pop.value <= 0.02 || self.pop.settled()) {
            self.popup = None;
            self.pop.snap(0.0);
        }
        post.stop_backdrop = !self.appearance.live() && self.res.as_ref().is_some_and(|r| r.glass.capturing());
        if self.minimized && !self.closing {
            return;
        }
        // захват фона: когда окно появилось (или его уже двигают)
        if self.backdrop_pending && (self.in_move || (self.op.settled() && self.sc.settled())) {
            self.backdrop_pending = false;
            post.start_backdrop = true;
        }
        // полоса прокрутки гаснет после паузы (одноразовый таймер, кадров в покое нет)
        if self.sbar.target > 0.5 && !self.sbar_timer && self.scroll.settled() && self.sb_drag.is_none() && self.hover != Some(Hit::Scrollbar) {
            unsafe {
                SetTimer(Some(self.hwnd), T_SBAR, 900, None);
            }
            self.sbar_timer = true;
        }
        self.pull_backdrop();
        self.need_frame = false;
        self.backdrop_fresh = false;
        let age = self.diag_t0.elapsed().as_secs();
        if age < 4 && self.diag_sec != Some(age) {
            self.diag_sec = Some(age);
            let ready = self.res.as_ref().map(|r| r.glass.ready).unwrap_or(false);
            crate::log(&format!(
                "настройки: кадр {age} с, прозрачность {:.2}, масштаб {:.2}, стекло {}, фон готов {ready}, раздел {}",
                self.op.value,
                self.sc.value,
                if self.appearance.live() { "живое" } else if self.appearance.wallpaper() { "обои" } else { "без фона" },
                self.section
            ));
        }
        if !self.render(true) {
            post.destroy = true;
        }
    }

    fn pull_backdrop(&mut self) {
        let Some(res) = self.res.as_mut() else { return };
        let wr = window_rect(self.hwnd);
        let moved = (wr.left, wr.top) != self.last_pos;
        self.last_pos = (wr.left, wr.top);
        if self.appearance.live() && (self.backdrop_fresh || moved) {
            res.glass.pull(&res.g, wr);
        } else if self.appearance.wallpaper() && moved {
            res.glass.pull_wallpaper(&res.g, self.hwnd, wr);
        }
    }

    // ---------------- отрисовка ----------------

    /// Нарисовать кадр. present=false: только в буфер (для превью в тестах). false: отрисовка сломалась.
    fn render(&self, present: bool) -> bool {
        let Some(res) = self.res.as_ref() else { return true };
        let s = self.s;
        let k = self.sc.value;
        let op = self.op.value.clamp(0.0, 1.0);
        let (cw, ch) = (res.g.w as f32, res.g.h as f32);
        let (cx, cy) = (cw / 2.0, ch / 2.0);
        let sk = s * k;
        let base = xform(sk, cx - PW / 2.0 * sk, cy - PH / 2.0 * sk);
        let use_glass = self.appearance.style != GlassStyle::Plain && res.glass.available();
        let params = DockParams {
            view_size: [cw, ch],
            liquid: 1.0,
            dpi: s,
            mouse: self.mouse.map(|(x, y)| [base.m31 + x * sk, base.m32 + y * sk]).unwrap_or([-1.0, -1.0]),
            opacity: op,
            ..Default::default()
        };
        res.g.clear();
        if use_glass && op > 0.003 {
            let panel = glass_panel(base, rect(0.0, 0.0, PW, PH), RADIUS, &params);
            res.glass.draw(&res.g, &panel, self.appearance.style);
        }
        let d = &res.g.d2d;
        let r = unsafe {
            d.BeginDraw();
            if op > 0.003 {
                d.SetTransform(&base);
                if use_glass {
                    // Стираем тень шейдера за контуром окна перед отрисовкой интерфейса.
                    let blend = d.GetPrimitiveBlend();
                    d.SetPrimitiveBlend(D2D1_PRIMITIVE_BLEND_COPY);
                    d.FillGeometry(&res.outside_panel, res.color(color(0.0, 0.0, 0.0, 0.0)), None);
                    d.SetPrimitiveBlend(blend);
                }
                let layered = op < 0.999;
                if layered {
                    let lp = D2D1_LAYER_PARAMETERS1 {
                        contentBounds: rect(-1e6, -1e6, 1e6, 1e6),
                        geometricMask: ManuallyDrop::new(None),
                        maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                        maskTransform: Matrix3x2::identity(),
                        opacity: op,
                        opacityBrush: ManuallyDrop::new(None),
                        layerOptions: D2D1_LAYER_OPTIONS1_NONE,
                    };
                    d.PushLayer(&lp, None);
                }
                self.draw_body(res, sk, base, use_glass);
                if layered {
                    d.PopLayer();
                }
                self.draw_popup(res, base, op, use_glass);
            }
            d.EndDraw(None, None)
        };
        if let Err(e) = r {
            crate::log(&format!("настройки: EndDraw: {e}"));
            return false;
        }
        if let Some(y) = self.lay.liquid_sample.filter(|_| !self.searching() && self.popup.is_none() && self.content_a.value > 0.99) {
            let y = y - self.scroll.value;
            // Do not paint over sticky headers or outside the content viewport.
            if y >= VIEW_TOP + 6.0 && y + 98.0 <= PH - 16.0 && op > 0.95 {
                let mut preview = res.liquid_preview.borrow_mut();
                if preview.is_none() {
                    let shader = DockGlass::new(&res.g).ok().filter(|shader| shader.backdrop_from_preview(&res.g));
                    *preview = Some(shader);
                }
                if let Some(shader) = preview.as_ref().and_then(Option::as_ref) {
                    let panel = glass_panel(base, rect(CL + 8.0, y + 8.0, CR - 8.0, y + 90.0), 16.0, &params);
                    shader.draw_popup_preview(&res.g, &panel,
                        self.vals.slider(Id::LiquidMatte) / 100.0,
                        self.vals.slider(Id::LiquidTransparency) / 100.0,
                        self.vals.slider(Id::LiquidBlur) / 100.0);
                }
            }
        }
        if present {
            res.g.present();
        }
        true
    }

    fn draw_body(&self, res: &Res, sk: f32, base: Matrix3x2, use_glass: bool) {
        let d = &res.g.d2d;
        let lw = 1.0 / sk.max(0.1);
        unsafe {
            if !use_glass {
                d.FillGeometry(&res.panel, res.color(color(0.11, 0.11, 0.12, 0.96)), None);
                d.DrawGeometry(&res.panel, res.color(white(0.10)), lw, None);
            }
        }
        // Тёмные карточки сохраняют читаемость поверх светлого фона Liquid Glass.
        let liquid = use_glass && self.appearance.style == GlassStyle::Liquid;
        self.draw_sidebar(res, lw, liquid);
        self.draw_lights(res, lw);

        // заголовок раздела
        let ca = self.content_a.value.clamp(0.0, 1.0);
        let title = if self.searching() { "Результаты поиска" } else { SECTIONS[self.section] };
        res.text(title, &res.f.title, rect(CL, 20.0, CR - 20.0, 68.0), white(0.96 * ca));

        // контент с прокруткой: слой с маской, чтобы строки мягко уходили под шапку
        unsafe {
            let lp = D2D1_LAYER_PARAMETERS1 {
                contentBounds: rect(SIDE_R + 2.0, VIEW_TOP, PW, PH - 4.0),
                geometricMask: ManuallyDrop::new(None),
                maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                maskTransform: Matrix3x2::identity(),
                opacity: ca,
                opacityBrush: ManuallyDrop::new(Some(res.fade.clone())),
                layerOptions: D2D1_LAYER_OPTIONS1_NONE,
            };
            d.PushLayer(&lp, None);
            let D2D1_LAYER_PARAMETERS1 { opacityBrush, .. } = lp;
            drop(ManuallyDrop::into_inner(opacityBrush));
            let dy = -self.scroll.value + (1.0 - ca) * 8.0;
            d.SetTransform(&xform(sk, base.m31, base.m32 + dy * sk));
            self.draw_content(res, lw, liquid);
            d.SetTransform(&base);
            d.PopLayer();
        }
        self.draw_scrollbar(res);
        self.draw_banner(res, lw);
    }

    fn draw_sidebar(&self, res: &Res, lw: f32, liquid: bool) {
        let side = rect(8.0, 8.0, SIDE_R, PH - 8.0);
        let fill = if liquid { color(0.08, 0.08, 0.10, 0.40) } else { white(0.045) };
        res.fill_rr(side, 16.0, fill);
        res.rim_rr(side, 16.0, 0.75, lw);
        let acc = self.accent();
        self.draw_search(res, lw);

        // выбранный пункт, как в Параметрах Windows 11: светлая плашка и полоска цвета акцента слева.
        // Плашка переезжает пружиной; пока идёт поиск, ни один раздел не выбран.
        if !self.searching() {
            let y = self.side_y.value;
            let pill = rect(16.0, y, SIDE_R - 8.0, y + SIDE_ITEM_H);
            res.fill_rr(pill, 8.0, white(if self.active { 0.10 } else { 0.06 }));
            res.rim_rr(pill, 8.0, 0.35, lw);
            let bar = rect(pill.left + 3.0, y + (SIDE_ITEM_H - 16.0) / 2.0, pill.left + 6.0, y + (SIDE_ITEM_H + 16.0) / 2.0);
            res.fill_rr(bar, 1.5, if self.active { rgb(lighten(acc, 0.10), 1.0) } else { white(0.35) });
        }
        for (pos, &sec) in SIDEBAR.iter().enumerate() {
            let rc = side_item(pos);
            let h = self.side_hover[sec].value;
            let selected = sec == self.section && !self.searching();
            if !selected && h > 0.003 {
                res.fill_rr(rc, 8.0, white(0.06 * h));
            }
            let cy = (rc.top + rc.bottom) / 2.0;
            let gl = rect(rc.left + 12.0, cy - 12.0, rc.left + 36.0, cy + 12.0);
            let gc = if selected { rgb(lighten(acc, 0.12), 1.0) } else { white(0.78) };
            res.glyph(SECTION_GLYPH[sec], &res.f.badge, gl, gc);
            let ta = if selected { 0.98 } else { 0.86 };
            res.text(SECTIONS[sec], &res.f.text, rect(rc.left + 48.0, rc.top, rc.right - 6.0, rc.bottom), white(ta));
        }
        res.text(&format!("AquaShell {VERSION}"), &res.f.small, rect(24.0, PH - 40.0, SIDE_R - 8.0, PH - 20.0), white(0.40));
    }

    /// Строка поиска: плашка со значком лупы, подсказка или текст с кареткой, «×» для очистки.
    fn draw_search(&self, res: &Res, lw: f32) {
        let rc = search_rect();
        let focus = self.search_a.value.clamp(0.0, 1.0);
        let hov = matches!(self.hover, Some(Hit::Search) | Some(Hit::SearchClear));
        res.fill_rr(rc, 8.0, white(0.07 + 0.03 * focus + if hov { 0.03 } else { 0.0 }));
        res.rim_rr(rc, 8.0, 0.55, lw);
        if focus > 0.01 {
            // нижняя полоска акцента, как у текстовых полей Windows 11
            let acc = lighten(self.accent(), 0.10);
            res.fill_rr(rect(rc.left + 6.0, rc.bottom - 2.0, rc.right - 6.0, rc.bottom), 1.0, rgb(acc, focus));
        }
        let cy = (rc.top + rc.bottom) / 2.0;
        res.glyph(0xE721, &res.f.icon, rect(rc.left + 8.0, cy - 10.0, rc.left + 30.0, cy + 10.0), white(0.60));
        let tx = rc.left + 36.0;
        let right = rc.right - if self.query.is_empty() { 10.0 } else { 32.0 };
        if self.query.is_empty() {
            res.text("Найти настройку", &res.f.text, rect(tx, rc.top, right, rc.bottom), white(0.45));
            if self.search_focus {
                res.line(tx, cy - 8.0, tx, cy + 8.0, white(0.85 * focus), 1.0);
            }
        } else {
            res.text(&self.query, &res.f.text, rect(tx, rc.top, right, rc.bottom), white(0.95));
            if self.search_focus {
                let w = measure(&res.g.dwrite, &res.f.text, &self.query).min(right - tx - 1.0);
                res.line(tx + w + 1.0, cy - 8.0, tx + w + 1.0, cy + 8.0, white(0.85 * focus), 1.0);
            }
            let clear = search_clear_rect();
            let hc = self.hover == Some(Hit::SearchClear);
            res.glyph(0xE711, &res.f.icon, rect(clear.left + 6.0, cy - 10.0, clear.right - 6.0, cy + 10.0), white(if hc { 0.95 } else { 0.60 }));
        }
    }

    /// Светофор как в macOS: кружки 12 px с лёгким градиентом и тонким ободком; при наведении на группу
    /// внутри тёмные значки; нажатый темнеет; у неактивного окна все три серые.
    fn draw_lights(&self, res: &Res, lw: f32) {
        let d = &res.g.d2d;
        let hv = self.lights.value.clamp(0.0, 1.0);
        let lit = if self.active { 1.0 } else { hv };
        for (i, &(_, rimc, glyphc)) in LIGHT_COLORS.iter().enumerate() {
            let (cx, cy) = light_center(i);
            let e = D2D1_ELLIPSE { point: Vector2 { x: cx, y: cy }, radiusX: LIGHT_R, radiusY: LIGHT_R };
            unsafe {
                if lit < 0.999 {
                    d.FillEllipse(&e, res.color(color(0.30, 0.30, 0.32, 1.0)));
                }
                if lit > 0.001 {
                    let b = &res.lights[i];
                    b.SetStartPoint(Vector2 { x: 0.0, y: cy - LIGHT_R });
                    b.SetEndPoint(Vector2 { x: 0.0, y: cy + LIGHT_R });
                    b.SetOpacity(lit);
                    d.FillEllipse(&e, b);
                }
                // тонкий тёмный ободок внутри круга (1 физический пиксель)
                let er = D2D1_ELLIPSE { point: e.point, radiusX: LIGHT_R - lw / 2.0, radiusY: LIGHT_R - lw / 2.0 };
                let rc = mix(color(0.0, 0.0, 0.0, 0.28), rgb(rimc, 0.95), lit);
                d.DrawEllipse(&er, res.color(rc), lw, None);
            }
            let pressed = self.pressed == Some(Hit::Light(i)) && self.hover == Some(Hit::Light(i));
            if pressed {
                res.circle(cx, cy, LIGHT_R, color(0.0, 0.0, 0.0, 0.24));
            }
            if hv > 0.01 {
                let gc = rgb(glyphc, 0.92 * hv);
                match i {
                    0 => {
                        let a = 2.3;
                        res.rline(cx - a, cy - a, cx + a, cy + a, gc, 1.15);
                        res.rline(cx - a, cy + a, cx + a, cy - a, gc, 1.15);
                    }
                    1 => res.rline(cx - 2.9, cy, cx + 2.9, cy, gc, 1.3),
                    _ => {
                        // две диагональные стрелки-треугольника: к левому верхнему и правому нижнему углу
                        let (a, b) = (2.9, 0.55);
                        res.fill_poly(&[(cx - a, cy - a), (cx + b, cy - a), (cx - a, cy + b)], gc);
                        res.fill_poly(&[(cx + a, cy + a), (cx - b, cy + a), (cx + a, cy - b)], gc);
                    }
                }
            }
        }
    }

    fn draw_content(&self, res: &Res, lw: f32, liquid: bool) {
        let lay = &self.lay;
        let card = if liquid { color(0.08, 0.08, 0.10, 0.40) } else { white(0.055) };
        for &(y0, y1) in &lay.groups {
            let rc = rect(CL, y0, CR, y1);
            res.fill_rr(rc, CARD_R, card);
            res.rim_rr(rc, CARD_R, 0.55, lw);
        }
        if let Some(y) = lay.liquid_sample {
            let rc = rect(CL + 8.0, y + 8.0, CR - 8.0, y + 90.0);
            res.fill_rr(rc, 16.0, color(0.10, 0.11, 0.14, 0.92));
            res.rim_rr(rc, 16.0, 0.75, lw);
            res.text("Предпросмотр", &res.f.head, rect(rc.left + 16.0, y + 26.0, rc.right - 12.0, y + 56.0), white(0.70));
        }
        for &(y, t) in &lay.heads {
            res.text(t, &res.f.head, rect(CL + 4.0, y + 4.0, CR, y + HEAD_H - 4.0), white(0.80));
        }
        for &(y, t) in &lay.notes {
            res.text(t, &res.f.small, rect(CL + 4.0, y, CR, y + 16.0), white(0.50));
        }
        if lay.rows.is_empty() && self.searching() {
            res.text("Ничего не найдено", &res.f.head, rect(CL + 4.0, VIEW_TOP + 8.0, CR, VIEW_TOP + 44.0), white(0.80));
            res.text("Попробуйте другое слово: название параметра или часть пояснения", &res.f.small, rect(CL + 4.0, VIEW_TOP + 44.0, CR, VIEW_TOP + 68.0), white(0.50));
        }
        let bw = res.bw;
        let tx = CL + PADX + ICON_W;
        // строки за пределами видимой области не рисуем
        let (vis0, vis1) = (self.scroll.value - 20.0, self.scroll.value + PH + 20.0);
        for row in &lay.rows {
            let bottom = row.y + row.h;
            if bottom < vis0 || row.y > vis1 {
                continue;
            }
            // разделитель, если строка не последняя в карточке
            if !lay.groups.iter().any(|&(_, y1)| (y1 - bottom).abs() < 0.5) {
                let yy = bottom - lw / 2.0;
                res.line(CL + PADX, yy, CR - PADX, yy, white(0.075), lw);
            }
            let am = row.ctl.id().map(|id| 0.35 + 0.65 * self.en[id.idx()].value.clamp(0.0, 1.0)).unwrap_or(1.0);
            let crc = ctl_rect(row, &bw);
            let label_r = match row.ctl {
                Ctl::Slider(_) => crc.left - 16.0,
                _ => crc.left - 12.0,
            };
            let hotkey_text;
            let status_text;
            let caption = match row.ctl {
                Ctl::Accent(id) => Some(ACCENTS[self.vals.choice(id).min(ACCENTS.len() - 1)].1),
                Ctl::Hotkey(id) if self.recording_hotkey == Some(id) => Some("Нажмите сочетание или Esc для отмены"),
                Ctl::Hotkey(id) => {
                    hotkey_text = self.vals.hotkey(id).map(|key| key.label());
                    hotkey_text.as_deref().or(row.caption.as_deref())
                }
                Ctl::Button(Id::UpdateCheckNow, ..) => {
                    status_text = crate::updater::status();
                    Some(status_text.as_str())
                }
                Ctl::Button(Id::DiscordId, ..) => {
                    status_text = if DISCORD_CLIP_FAIL.with(|f| f.get()) {
                        "В буфере обмена нет ID приложения (17-20 цифр)".to_string()
                    } else {
                        match crate::plugins::discord_id() {
                            Some(id) => format!("ID: {}", id.trim()),
                            None => "Не задан".to_string(),
                        }
                    };
                    Some(status_text.as_str())
                }
                Ctl::Button(Id::DiscordRedirectCopy, ..) => {
                    status_text = crate::discordrpc::redirect_uri_display();
                    Some(status_text.as_str())
                }
                Ctl::Button(Id::DiscordRedirectPaste, ..) => match DISCORD_REDIRECT_FEEDBACK.with(Cell::get) {
                    1 => Some("Адрес скопирован"),
                    2 => Some("Адрес сохранён. Теперь нажмите «Подключить»"),
                    -1 => Some("Не удалось скопировать URI"),
                    -2 => Some("В буфере нет допустимого Redirect URI"),
                    _ => row.caption.as_deref(),
                },
                Ctl::Button(Id::DiscordConnect, ..) => Some(crate::discordrpc::status_text()),
                Ctl::Drop(Id::PluginSurround) => {
                    status_text = plugin_caption(crate::plugins::ID_SURROUND);
                    Some(status_text.as_str())
                }
                Ctl::Toggle(Id::PluginClaude) => {
                    status_text = plugin_caption(crate::plugins::ID_CLAUDE);
                    Some(status_text.as_str())
                }
                Ctl::Button(Id::PluginDiscord, ..) => {
                    status_text = plugin_caption(crate::plugins::ID_DISCORD);
                    Some(status_text.as_str())
                }
                _ => row.caption.as_deref(),
            };
            // значок слева; у высокой строки с длинным пояснением он у первой строки текста
            let icy = if row.h > ROW_CAP_H { row.y + ROW_CAP_H / 2.0 } else { row.y + row.h / 2.0 };
            if let Ctl::Pack(id) = row.ctl {
                self.draw_pack(res, row, id, lw);
                continue;
            }
            res.glyph(row.icon, &res.f.badge, rect(CL + PADX, icy - 12.0, CL + PADX + 24.0, icy + 12.0), white(0.72 * am));
            if let Some(cap) = caption {
                res.text(&row.label, &res.f.text, rect(tx, row.y + 11.0, label_r, row.y + 34.0), white(0.92 * am));
                let (font, end) = if matches!(row.ctl, Ctl::Toggle(Id::GlassWindowsVisible)) {
                    (&res.f.caption_wrap, bottom - 8.0)
                } else {
                    (&res.f.small, row.y + 57.0)
                };
                res.text(cap, font, rect(tx, row.y + 34.0, label_r, end), white(0.55 * am));
            } else {
                res.text(&row.label, &res.f.text, rect(tx, row.y, label_r, bottom), white(0.92 * am));
            }
            match row.ctl {
                Ctl::Toggle(id) => self.draw_toggle(res, crc, id, am, lw),
                Ctl::Slider(id) => self.draw_slider(res, crc, id, am, lw),
                Ctl::Seg(id) => self.draw_seg(res, crc, id, am, lw),
                Ctl::Drop(id) => self.draw_drop(res, crc, id, am, lw),
                Ctl::Hotkey(id) => {
                    let (set, reset) = hotkey_buttons(crc);
                    let label = if self.recording_hotkey == Some(id) { "Отмена" } else { "Задать" };
                    self.draw_button(res, set, id, label, Tone::Plain, lw);
                    let hot = self.hover == Some(Hit::HotkeyReset(id));
                    res.fill_rr(reset, 13.0, white(if hot { 0.18 } else { 0.11 }));
                    res.rim_rr(reset, 13.0, 0.7, lw);
                    res.text("Сбросить", &res.f.btn, reset, white(0.92));
                }
                Ctl::Accent(id) => self.draw_accent(res, crc, id, lw),
                Ctl::Button(id, label, tone) => self.draw_button(res, crc, id, label, tone, lw),
                Ctl::Link(id, label) => {
                    let h = self.hov[id.idx()].value.clamp(0.0, 1.0);
                    let acc = self.accent();
                    let c = mix(rgb(acc, 1.0), rgb(lighten(acc, 0.3), 1.0), h);
                    res.text(label, &res.f.text_r, crc, c);
                    if h > 0.01 {
                        let y = crc.bottom - 2.0;
                        res.line(crc.left + 1.0, y, crc.right, y, rgb(lighten(acc, 0.3), h), lw);
                    }
                }
                Ctl::Value(v) => res.text(v, &res.f.text_r, crc, white(0.55)),
                Ctl::Pack(_) => {}
            }
        }
    }

    fn draw_toggle(&self, res: &Res, rc: D2D_RECT_F, id: Id, am: f32, lw: f32) {
        let i = id.idx();
        let k = self.knob[i].value;
        let h = self.hov[i].value.clamp(0.0, 1.0) * am;
        let p = self.press[i].value.clamp(0.0, 1.2);
        let acc = lighten(self.accent(), 0.05 * h);
        let off = white((0.15 + 0.06 * h) * am);
        let on = rgb(acc, lerp(0.45, 1.0, am));
        res.fill_rr(rc, 10.0, mix(off, on, k));
        res.rim_rr(rc, 10.0, (0.5 * (1.0 - k.clamp(0.0, 1.0)) + 0.25) * am, lw);
        // ручка: при нажатии вытягивается, как в iOS/macOS
        let kw = 16.0 + 5.0 * p;
        let left = lerp(rc.left + 2.0, rc.right - 2.0 - kw, k);
        let cy = (rc.top + rc.bottom) / 2.0;
        let knob = rect(left, cy - 8.0, left + kw, cy + 8.0);
        res.fill_rr(rect(knob.left - 0.5, knob.top + 0.2, knob.right + 0.5, knob.bottom + 1.3), 8.5, color(0.0, 0.0, 0.0, 0.22 * am));
        res.fill_rr(knob, 8.0, white(lerp(0.55, 1.0, am)));
    }

    fn draw_slider(&self, res: &Res, rc: D2D_RECT_F, id: Id, am: f32, lw: f32) {
        let i = id.idx();
        let t = self.slide[i].value.clamp(0.0, 1.0);
        let h = self.hov[i].value.clamp(0.0, 1.0) * am;
        let p = self.press[i].value.clamp(0.0, 1.2);
        let cy = (rc.top + rc.bottom) / 2.0;
        let x = lerp(rc.left, rc.right, t);
        res.fill_rr(rc, 2.0, white((0.16 + 0.04 * h) * am));
        if x > rc.left + 0.5 {
            res.fill_rr(rect(rc.left, rc.top, x, rc.bottom), 2.0, rgb(self.accent(), am));
        }
        // ручка: в покое белая, при перетаскивании становится стеклянной линзой
        let kw = 20.0 + 10.0 * p;
        let kh = 20.0 + 2.0 * p - 2.0 * (1.0 - h) * (1.0 - p.min(1.0));
        let knob = rect(x - kw / 2.0, cy - kh / 2.0, x + kw / 2.0, cy + kh / 2.0);
        let r = kh / 2.0;
        res.fill_rr(rect(knob.left - 0.5, knob.top + 0.4, knob.right + 0.5, knob.bottom + 1.6), r + 0.5, color(0.0, 0.0, 0.0, 0.20 * am));
        let pa = p.min(1.0);
        res.fill_rr(knob, r, white(lerp(1.0, 0.30, pa) * lerp(0.55, 1.0, am)));
        if pa > 0.01 {
            res.sheen_rr(knob, r, 0.9 * pa);
            res.rim_rr(knob, r, 1.0 * pa, lw * 1.5);
        }
        let val = self.vals.slider_text(id);
        res.text(&val, &res.f.text_r, rect(rc.right + 8.0, cy - 10.0, rc.right + VAL_W, cy + 10.0), white(0.70 * am));
    }

    fn draw_seg(&self, res: &Res, rc: D2D_RECT_F, id: Id, am: f32, lw: f32) {
        let i = id.idx();
        let Kind::Choice(opts, _) = spec(id).kind else { return };
        let n = opts.len() as f32;
        let sw = (rc.right - rc.left) / n;
        let r = (rc.bottom - rc.top) / 2.0;
        res.fill_rr(rc, r, color(0.0, 0.0, 0.0, 0.16));
        res.rim_rr(rc, r, 0.35 * am, lw);
        let p = self.press[i].value.clamp(0.0, 1.2);
        let sx = rc.left + self.knob[i].value * sw;
        let inset = 2.0 + 0.8 * p;
        let pill = rect(sx + inset, rc.top + inset, sx + sw - inset, rc.bottom - inset);
        let pr = r - inset;
        res.fill_rr(rect(pill.left, pill.top + 0.8, pill.right, pill.bottom + 1.2), pr, color(0.0, 0.0, 0.0, 0.18 * am));
        res.fill_rr(pill, pr, white(0.20 * am));
        res.sheen_rr(pill, pr, 0.6 * am);
        res.rim_rr(pill, pr, 0.9 * am, lw);
        let hov_seg = match (self.hover, self.mouse) {
            (Some(Hit::Ctl(h)), Some((mx, _))) if h == id => Some(seg_index(rc, mx, opts.len())),
            _ => None,
        };
        for (k, o) in opts.iter().enumerate() {
            let sel = k == self.vals.choice(id);
            let a = if sel { 0.96 } else if hov_seg == Some(k) { 0.85 } else { 0.62 };
            let x0 = rc.left + k as f32 * sw;
            res.text(o.short, &res.f.seg, rect(x0, rc.top, x0 + sw, rc.bottom), white(a * am));
        }
    }

    /// Выпадающий список: капсула со значением и двойной стрелкой справа.
    fn draw_drop(&self, res: &Res, rc: D2D_RECT_F, id: Id, am: f32, lw: f32) {
        let i = id.idx();
        let Kind::Choice(opts, _) = spec(id).kind else { return };
        let h = self.hov[i].value.clamp(0.0, 1.0) * am;
        let p = self.press[i].value.clamp(0.0, 1.2);
        let open = self.popup.map(|pp| pp.id == id && !pp.closing).unwrap_or(false);
        let rc = inflate(rc, -0.8 * p, -0.6 * p);
        let r = (rc.bottom - rc.top) / 2.0;
        res.fill_rr(rect(rc.left, rc.top + 0.6, rc.right, rc.bottom + 1.0), r, color(0.0, 0.0, 0.0, 0.14 * am));
        res.fill_rr(rc, r, white((0.11 + 0.06 * h + if open { 0.05 } else { 0.0 }) * am));
        res.sheen_rr(rc, r, 0.45 * am);
        res.rim_rr(rc, r, 0.7 * am, lw);
        let sel = opts[self.vals.choice(id).min(opts.len() - 1)];
        res.text(sel.short, &res.f.text, rect(rc.left + 12.0, rc.top, rc.right - 24.0, rc.bottom), white(0.92 * am));
        // двойная стрелка (вверх и вниз)
        let cx = rc.right - 14.0;
        let cy = (rc.top + rc.bottom) / 2.0;
        let c = white(0.78 * am);
        res.polyline(&[(cx - 3.0, cy - 1.8), (cx, cy - 4.6), (cx + 3.0, cy - 1.8)], c, 1.3);
        res.polyline(&[(cx - 3.0, cy + 1.8), (cx, cy + 4.6), (cx + 3.0, cy + 1.8)], c, 1.3);
    }

    /// Строка набора иконок: превью слева, название и автор, справа кружок выбора.
    fn draw_pack(&self, res: &Res, row: &Row, id: Id, lw: f32) {
        let i = id.idx();
        let Some(pack) = id.pack_slot().and_then(|s| crate::iconthemes::list().get(s).cloned()) else { return };
        let h = self.hov[i].value.clamp(0.0, 1.0);
        let p = self.press[i].value.clamp(0.0, 1.2);
        let k = self.knob[i].value.clamp(0.0, 1.0);
        let cy = row.y + row.h / 2.0;
        if h > 0.01 {
            res.fill_rr(rect(CL + 6.0, row.y + 4.0, CR - 6.0, row.y + row.h - 4.0), 12.0, white(0.045 * h));
        }
        // превью: картинка набора, иначе значок раздела на мягкой плашке
        let sc = 1.0 + 0.04 * h - 0.04 * p.min(1.0);
        let half = PACK_PREV / 2.0 * sc;
        let px = CL + PADX + PACK_PREV / 2.0;
        let prc = rect(px - half, cy - half, px + half, cy + half);
        match res.pack_preview(&pack) {
            Some(b) => unsafe {
                res.g.d2d.DrawBitmap(&b, Some(&prc), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
            },
            None => {
                res.fill_rr(prc, 14.0, white(0.08));
                res.rim_rr(prc, 14.0, 0.5, lw);
                res.glyph(0xECAA, &res.f.badge, prc, white(0.6));
            }
        }
        let tx = CL + PADX + PACK_PREV + 16.0;
        let label_r = CR - PADX - 24.0 - 12.0;
        res.text(&pack.name, &res.f.text, rect(tx, cy - 22.0, label_r, cy + 2.0), white(0.92));
        let cap = if pack.author.is_empty() { String::new() } else { format!("Автор: {}", pack.author) };
        res.text(&cap, &res.f.small, rect(tx, cy + 2.0, label_r, cy + 22.0), white(0.55));
        // кружок выбора: у выбранного заливка цветом акцента и галочка
        let (cx, ccy) = (CR - PADX - 12.0, cy);
        let acc = self.accent();
        res.circle(cx, ccy, 10.0, white(0.14 + 0.05 * h));
        if k > 0.01 {
            res.circle(cx, ccy, 10.0 * (0.6 + 0.4 * k), rgb(acc, k));
            res.polyline(&[(cx - 4.2, ccy + 0.2), (cx - 1.2, ccy + 3.2), (cx + 4.4, ccy - 3.4)], white(k), 1.8);
        } else {
            res.rim_rr(rect(cx - 10.0, ccy - 10.0, cx + 10.0, ccy + 10.0), 10.0, 0.55, lw);
        }
    }

    /// Кружки цвета акцента; выбранный в белом кольце (кольцо переезжает пружиной).
    fn draw_accent(&self, res: &Res, rc: D2D_RECT_F, id: Id, lw: f32) {
        let hov_i = match (self.hover, self.mouse) {
            (Some(Hit::Ctl(h)), Some((mx, _))) if h == id => Some(seg_index(rc, mx, ACCENTS.len())),
            _ => None,
        };
        for (k, a) in ACCENTS.iter().enumerate() {
            let (cx, cy) = accent_center(rc, k);
            let r = ACC_R + if hov_i == Some(k) { 0.8 } else { 0.0 };
            if k == 0 {
                // разноцветный: клинья всех цветов
                let n = RAINBOW.len();
                let step = std::f32::consts::TAU / n as f32;
                for (j, c) in RAINBOW.iter().enumerate() {
                    let a0 = -std::f32::consts::FRAC_PI_2 + j as f32 * step;
                    res.wedge(cx, cy, r, a0 - 0.01, a0 + step + 0.01, rgb(*c, 1.0));
                }
            } else {
                res.circle(cx, cy, r, rgb(a.2, 1.0));
            }
            // объём: светлее сверху, тонкий тёмный ободок
            unsafe {
                let e = D2D1_ELLIPSE { point: Vector2 { x: cx, y: cy }, radiusX: r, radiusY: r };
                res.rim.SetStartPoint(Vector2 { x: 0.0, y: cy - r });
                res.rim.SetEndPoint(Vector2 { x: 0.0, y: cy + r });
                res.rim.SetOpacity(0.7);
                res.g.d2d.FillEllipse(&e, &res.rim);
            }
            res.ring(cx, cy, r - lw / 2.0, color(0.0, 0.0, 0.0, 0.25), lw);
        }
        // кольцо выбранного
        let t = self.knob[id.idx()].value.clamp(0.0, (ACCENTS.len() - 1) as f32);
        let (x0, cy) = accent_center(rc, 0);
        res.ring(x0 + t * ACC_STEP, cy, ACC_R + 3.2, white(0.95), 1.8);
    }

    fn draw_button(&self, res: &Res, rc: D2D_RECT_F, id: Id, label: &str, tone: Tone, lw: f32) {
        let i = id.idx();
        let h = self.hov[i].value.clamp(0.0, 1.0);
        let p = self.press[i].value.clamp(0.0, 1.2);
        let rc = inflate(rc, -1.6 * p, -1.0 * p);
        let r = (rc.bottom - rc.top) / 2.0;
        let (fill, text) = match tone {
            Tone::Plain => (white(0.11 + 0.07 * h), white(0.92)),
            Tone::Danger => (rgb(RED, 0.16 + 0.10 * h), rgb((1.0, 0.42, 0.38), 1.0)),
        };
        res.fill_rr(rc, r, fill);
        res.sheen_rr(rc, r, 0.45);
        res.rim_rr(rc, r, 0.7, lw);
        res.text(label, &res.f.btn, rc, text);
    }

    fn draw_scrollbar(&self, res: &Res) {
        let a = self.sbar.value.clamp(0.0, 1.0);
        if a < 0.01 {
            return;
        }
        let Some((tr, y, h)) = self.sb_geom() else { return };
        let wide = self.hover == Some(Hit::Scrollbar) || self.sb_drag.is_some();
        let w = if wide { 7.0 } else { 5.0 };
        let x1 = tr.right - 1.0;
        if wide {
            res.fill_rr(rect(x1 - w - 1.0, tr.top, x1 + 1.0, tr.bottom), (w + 2.0) / 2.0, white(0.06 * a));
        }
        res.fill_rr(rect(x1 - w, y, x1, y + h), w / 2.0, white((if self.sb_drag.is_some() { 0.55 } else { 0.38 }) * a));
    }

    fn draw_banner(&self, res: &Res, lw: f32) {
        let a = self.banner.value.clamp(0.0, 1.0);
        if a < 0.01 {
            return;
        }
        let b0 = self.banner_rect();
        let dy = (1.0 - a) * 14.0;
        let b = rect(b0.left, b0.top + dy, b0.right, b0.bottom + dy);
        let r = BANNER_H / 2.0;
        res.shadow_rr(b, r, a, 6, 3.0);
        res.fill_rr(b, r, color(0.07, 0.07, 0.09, 0.82 * a));
        res.sheen_rr(b, r, 0.35 * a);
        res.rim_rr(b, r, 0.9 * a, lw);
        let cy = (b.top + b.bottom) / 2.0;
        res.glyph(0xE72C, &res.f.icon, rect(b.left + 12.0, cy - 9.0, b.left + 30.0, cy + 9.0), white(0.70 * a));
        res.text(BANNER_TEXT, &res.f.text, rect(b.left + 38.0, b.top, b.left + 38.0 + res.banner_tw + 4.0, b.bottom), white(0.92 * a));
        let br = banner_button(b, &res.bw);
        let i = Id::BannerRestart.idx();
        let h = self.hov[i].value.clamp(0.0, 1.0);
        let p = self.press[i].value.clamp(0.0, 1.2);
        let br = inflate(br, -1.6 * p, -1.0 * p);
        let rr = (br.bottom - br.top) / 2.0;
        res.fill_rr(br, rr, rgb(lighten(self.accent(), 0.06 * h), a));
        res.sheen_rr(br, rr, 0.4 * a);
        res.text("Перезапустить", &res.f.btn, br, white(a));
    }

    /// Список вырастает из капсулы, выбранный пункт отмечен галочкой.
    fn draw_popup(&self, res: &Res, base: Matrix3x2, opacity: f32, use_glass: bool) {
        let Some(p) = self.popup else { return };
        let progress = self.pop.value.clamp(0.0, 1.0);
        let a = opacity * progress;
        if a < 0.01 {
            return;
        }
        let Kind::Choice(opts, _) = spec(p.id).kind else { return };
        let d = &res.g.d2d;
        let sk = base.m11;
        let k = lerp(0.94, 1.0, progress);
        let m = xform(sk * k, base.m31 + sk * p.anchor.0 * (1.0 - k), base.m32 + sk * p.anchor.1 * (1.0 - k));
        let rc = p.rc;
        unsafe {
            d.SetTransform(&m);
            let lp = D2D1_LAYER_PARAMETERS1 {
                contentBounds: rect(-1e6, -1e6, 1e6, 1e6),
                geometricMask: ManuallyDrop::new(None),
                maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                maskTransform: Matrix3x2::identity(),
                opacity: a,
                opacityBrush: ManuallyDrop::new(None),
                layerOptions: D2D1_LAYER_OPTIONS1_NONE,
            };
            d.PushLayer(&lp, None);
        }
        if use_glass {
            res.fill_rr(rc, POP_R, color(0.11, 0.11, 0.13, 1.0));
        } else {
            res.shadow_rr(rc, POP_R, 1.4, 8, 5.0);
            res.fill_rr(rc, POP_R, color(0.11, 0.11, 0.13, 0.90));
        }
        res.fill_rr(rc, POP_R, white(0.06));
        res.sheen_rr(rc, POP_R, 0.30);
        res.rim_rr(rc, POP_R, 1.0, 1.0 / (sk * k).max(0.1));
        let ha = self.pop_hl_a.value.clamp(0.0, 1.0);
        if ha > 0.01 {
            let y = self.pop_hl_y.value;
            let hl = rect(rc.left + POP_PAD, y, rc.right - POP_PAD, y + POP_ITEM_H);
            res.fill_rr(hl, 6.0, rgb(self.accent(), 0.95 * ha));
            res.sheen_rr(hl, 6.0, 0.25 * ha);
        }
        let sel = self.vals.choice(p.id);
        for (i, o) in opts.iter().enumerate() {
            let y = p.item_top(i);
            let lit = p.hover == Some(i);
            if i == sel {
                let cx = rc.left + POP_PAD + POP_CHECK_W / 2.0;
                let cy = y + POP_ITEM_H / 2.0;
                res.polyline(&[(cx - 4.0, cy + 0.2), (cx - 1.2, cy + 3.0), (cx + 4.2, cy - 3.4)], white(0.95), 1.6);
            }
            let tx = rc.left + POP_PAD + POP_CHECK_W;
            res.text(o.menu, &res.f.text, rect(tx, y, rc.right - POP_PAD - 8.0, y + POP_ITEM_H), white(if lit { 1.0 } else { 0.90 }));
        }
        unsafe {
            d.PopLayer();
            d.SetTransform(&base);
        }
    }

    // ---------------- сообщения ----------------

    fn on_message(&mut self, msg: u32, wp: WPARAM, lp: LPARAM, post: &mut Post) -> Option<LRESULT> {
        let client = || ((lp.0 & 0xFFFF) as u16 as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as u16 as i16 as i32);
        match msg {
            WM_MOUSEMOVE => {
                let (x, y) = client();
                let (lx, ly) = self.to_logical(x, y);
                self.mouse = Some((lx, ly));
                if !self.tracking {
                    let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: self.hwnd, dwHoverTime: 0 };
                    unsafe {
                        let _ = TrackMouseEvent(&mut tme);
                    }
                    self.tracking = true;
                }
                if self.closing {
                    return Some(LRESULT(0));
                }
                if let Some((y0, s0)) = self.sb_drag {
                    if let Some((tr, _, h)) = self.sb_geom() {
                        let span = (tr.bottom - tr.top - h).max(1.0);
                        let t = s0 + (ly - y0) / span * self.max_scroll();
                        self.scroll_to(t, true);
                    }
                } else if let Some(id) = self.drag {
                    self.drag_slider(id, lx);
                } else {
                    let h = self.hit(lx, ly, false);
                    self.set_hover(h);
                    let in_lights = !self.popup_open() && inside(lights_zone(), lx, ly);
                    self.lights.set(if in_lights { 1.0 } else { 0.0 });
                }
                self.need_frame = true;
                Some(LRESULT(0))
            }
            WM_MOUSELEAVE => {
                self.tracking = false;
                if self.drag.is_none() && self.sb_drag.is_none() {
                    self.mouse = None;
                    self.set_hover(None);
                    self.lights.set(0.0);
                }
                self.need_frame = true;
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN => {
                if self.closing {
                    return Some(LRESULT(0));
                }
                let (x, y) = client();
                let (lx, ly) = self.to_logical(x, y);
                let h = self.hit(lx, ly, false);
                self.need_frame = true;
                if self.popup_open() {
                    // меню открыто: щелчок по пункту выбирает (на отпускании), мимо закрывает
                    match h {
                        Some(Hit::Pop(Some(_))) => {
                            self.pressed = h;
                            post.capture = Some(true);
                        }
                        Some(Hit::Pop(None)) => {}
                        _ => {
                            self.close_popup();
                            self.pressed = None;
                        }
                    }
                    return Some(LRESULT(0));
                }
                self.pressed = h;
                match h {
                    Some(Hit::Scrollbar) => {
                        if let Some((tr, ty, th)) = self.sb_geom() {
                            if !(ty..ty + th).contains(&ly) {
                                // щелчок по дорожке: бегунок центром под курсор
                                let span = (tr.bottom - tr.top - th).max(1.0);
                                let t = ((ly - tr.top - th / 2.0) / span).clamp(0.0, 1.0) * self.max_scroll();
                                self.scroll_to(t, false);
                                self.sb_drag = Some((ly, t));
                            } else {
                                self.sb_drag = Some((ly, self.scroll.value));
                            }
                        }
                    }
                    Some(Hit::Ctl(id)) if self.vals.enabled(id) => {
                        self.press[id.idx()].set(1.0);
                        if matches!(spec(id).kind, Kind::Slider { .. }) {
                            self.drag = Some(id);
                            self.drag_slider(id, lx);
                        }
                    }
                    _ => {}
                }
                post.capture = Some(true);
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                let (x, y) = client();
                let (lx, ly) = self.to_logical(x, y);
                post.capture = Some(false);
                if self.sb_drag.is_some() || self.drag.is_some() {
                    self.end_drag();
                } else if let Some(p) = self.pressed {
                    if let Hit::Ctl(id) = p {
                        self.press[id.idx()].set(0.0);
                    }
                    if !self.closing && self.hit(lx, ly, false) == Some(p) {
                        let ok = match p {
                            Hit::Ctl(id) => self.vals.enabled(id),
                            _ => true,
                        };
                        if ok {
                            self.activate(p, lx, post);
                        }
                    }
                }
                self.pressed = None;
                // после отпускания подсветка по текущему месту
                if !self.closing {
                    let h = self.hit(lx, ly, false);
                    self.set_hover(h);
                }
                self.need_frame = true;
                Some(LRESULT(0))
            }
            WM_CAPTURECHANGED => {
                if lp.0 != self.hwnd.0 as isize {
                    self.end_drag();
                    if let Some(Hit::Ctl(id)) = self.pressed.take() {
                        self.press[id.idx()].set(0.0);
                    }
                    self.need_frame = true;
                }
                Some(LRESULT(0))
            }
            WM_MOUSEWHEEL => {
                let raw = ((wp.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
                let delta = raw as f32;
                // Колесо меняет значение только над дорожкой. Shift включает мелкий шаг.
                if !self.popup_open() && self.drag.is_none() && self.sb_drag.is_none() {
                    let mut pt = POINT { x: client().0, y: client().1 };
                    unsafe {
                        let _ = ScreenToClient(self.hwnd, &mut pt);
                    }
                    let (lx, ly) = self.to_logical(pt.x, pt.y);
                    if let Some(Hit::Ctl(id)) = self.hit(lx, ly, true) {
                        if matches!(spec(id).kind, Kind::Slider { .. }) && self.vals.enabled(id) {
                            self.wheel_slider(id, raw, wp.0 & 0x0004 != 0);
                            return Some(LRESULT(0));
                        }
                    }
                }
                if self.popup_open() {
                    self.close_popup();
                }
                self.wheel = Default::default();
                if self.max_scroll() > 0.0 {
                    let t = self.scroll.target - delta / 120.0 * 56.0;
                    self.scroll_to(t, false);
                }
                Some(LRESULT(0))
            }
            WM_KEYDOWN | WM_SYSKEYDOWN if self.recording_hotkey.is_some() || self.recorded_vk == Some(wp.0 as u16) => {
                let vk = wp.0 as u16;
                if lp.0 & (1 << 30) == 0 {
                    let key = Hotkey::capture(vk);
                    if vk == VK_ESCAPE.0 && key.is_none() {
                        self.recording_hotkey = None;
                        self.recorded_vk = Some(vk);
                    } else if let Some((id, key)) = self.recording_hotkey.zip(key) {
                        self.vals.set_hotkey(id, Some(key));
                        persist(id, &self.vals);
                        self.recording_hotkey = None;
                        self.recorded_vk = Some(vk);
                    }
                }
                self.need_frame = true;
                Some(LRESULT(0))
            }
            WM_KEYUP | WM_SYSKEYUP if self.recorded_vk == Some(wp.0 as u16) => {
                self.recorded_vk = None;
                Some(LRESULT(0))
            }
            WM_SYSKEYUP if self.recording_hotkey.is_some() => Some(LRESULT(0)),
            WM_SYSCHAR if self.recording_hotkey.is_some() || self.recorded_vk.is_some() => Some(LRESULT(0)),
            WM_CHAR if self.recording_hotkey.is_some() || self.recorded_vk.is_some() => Some(LRESULT(0)),
            WM_CHAR => {
                // ввод в строку поиска (на меню не реагируем: сначала его закрывает Esc или щелчок)
                if !self.closing && !self.popup_open() {
                    if !self.search_focus {
                        self.set_search_focus(true);
                    }
                    self.query_char(wp.0 as u16);
                }
                Some(LRESULT(0))
            }
            WM_KEYDOWN => {
                let vk = wp.0 as u16;
                let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
                if let Some(p) = self.popup.filter(|p| !p.closing) {
                    // клавиатура в открытом меню
                    let cur = p.hover.unwrap_or(self.vals.choice(p.id));
                    if vk == VK_ESCAPE.0 {
                        self.close_popup();
                    } else if vk == VK_UP.0 || vk == VK_DOWN.0 {
                        let n = if vk == VK_UP.0 { cur.saturating_sub(1) } else { (cur + 1).min(p.n - 1) };
                        self.set_hover(Some(Hit::Pop(Some(n))));
                    } else if vk == VK_RETURN.0 || vk == VK_SPACE.0 {
                        self.choose(cur);
                    }
                    self.need_frame = true;
                    return Some(LRESULT(0));
                }
                let page = PH - VIEW_TOP - 60.0;
                if vk == VK_ESCAPE.0 && !self.qbuf.is_empty() {
                    // Esc сначала очищает поиск, окно закрывает только следующий
                    self.clear_query();
                } else if vk == VK_ESCAPE.0 || (ctrl && vk == b'W' as u16) {
                    self.close(After::Nothing, post);
                } else if self.searching() && (vk == VK_UP.0 || vk == VK_DOWN.0) {
                    // в результатах стрелки двигают список
                    let t = self.scroll.target + if vk == VK_UP.0 { -56.0 } else { 56.0 };
                    self.scroll_to(t, false);
                } else if vk == VK_UP.0 || (ctrl && vk == VK_TAB.0 && unsafe { GetKeyState(VK_SHIFT.0 as i32) } < 0) {
                    let pos = side_pos(self.section);
                    self.set_section(SIDEBAR[(pos + N_SEC - 1) % N_SEC]);
                } else if vk == VK_DOWN.0 || (ctrl && vk == VK_TAB.0) {
                    let pos = side_pos(self.section);
                    self.set_section(SIDEBAR[(pos + 1) % N_SEC]);
                } else if vk == VK_NEXT.0 {
                    let t = self.scroll.target + page;
                    self.scroll_to(t, false);
                } else if vk == VK_PRIOR.0 {
                    let t = self.scroll.target - page;
                    self.scroll_to(t, false);
                } else if vk == VK_HOME.0 {
                    self.scroll_to(0.0, false);
                } else if vk == VK_END.0 {
                    let t = self.max_scroll();
                    self.scroll_to(t, false);
                }
                Some(LRESULT(0))
            }
            WM_NCHITTEST => {
                if self.closing || self.popup_open() {
                    // при открытом меню шапка не таскает окно: щелчок должен закрыть меню
                    return Some(LRESULT(HTCLIENT as isize));
                }
                let mut pt = POINT { x: client().0, y: client().1 };
                unsafe {
                    let _ = ScreenToClient(self.hwnd, &mut pt);
                }
                let (lx, ly) = self.to_logical(pt.x, pt.y);
                let code = if is_caption(lx, ly) { HTCAPTION } else { HTCLIENT };
                Some(LRESULT(code as isize))
            }
            WM_SETCURSOR => {
                if (lp.0 & 0xFFFF) as u32 == HTCLIENT {
                    let id = match self.hover {
                        Some(Hit::Ctl(Id::OpenFolder)) | Some(Hit::SearchClear) => IDC_HAND,
                        Some(Hit::Search) => IDC_IBEAM,
                        _ => IDC_ARROW,
                    };
                    unsafe {
                        if let Ok(c) = LoadCursorW(None, id) {
                            let _ = SetCursor(Some(c));
                        }
                    }
                    return Some(LRESULT(1));
                }
                None
            }
            WM_ACTIVATE => {
                self.active = (wp.0 & 0xFFFF) as u32 != WA_INACTIVE;
                if !self.active {
                    self.recording_hotkey = None;
                    self.recorded_vk = None;
                    self.close_popup();
                }
                self.need_frame = true;
                None
            }
            WM_SIZE => {
                if wp.0 as u32 == SIZE_MINIMIZED {
                    self.minimized = true;
                    self.close_popup();
                } else if self.minimized {
                    self.minimized = false;
                    self.need_frame = true;
                }
                None
            }
            WM_ENTERSIZEMOVE => {
                self.in_move = true;
                if self.backdrop_pending {
                    self.backdrop_pending = false;
                    post.start_backdrop = true;
                }
                if let Some(res) = &self.res {
                    res.glass.set_fps(DRAG_FPS);
                }
                unsafe {
                    SetTimer(Some(self.hwnd), T_DRAG, 15, None);
                }
                None
            }
            WM_EXITSIZEMOVE => {
                self.in_move = false;
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), T_DRAG);
                }
                if let Some(res) = &self.res {
                    res.glass.set_fps(IDLE_FPS);
                }
                // перетащили на другой монитор: захват и масштаб под него
                let hm = unsafe { MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST) };
                if hm != self.hmon {
                    post.rebuild = true;
                }
                self.backdrop_fresh = true;
                self.need_frame = true;
                None
            }
            WM_TIMER => {
                if wp.0 == T_DRAG {
                    self.backdrop_fresh = true;
                    self.frame(post);
                } else if wp.0 == T_UPD {
                    if self.section != SECTION_UPDATES && self.section != SECTION_PLUGINS && !self.searching() {
                        unsafe {
                            let _ = KillTimer(Some(self.hwnd), T_UPD);
                        }
                    } else {
                        // плагины: статусы и список неофициальных меняются сами (программа запустилась, папка пополнилась)
                        if self.section == SECTION_PLUGINS || self.searching() {
                            crate::plugins::refresh_list();
                            let sig = plugins_sig();
                            if sig != self.plug_sig && self.drag.is_none() && self.sb_drag.is_none() && self.pressed.is_none() {
                                self.plug_sig = sig;
                                self.lay = if self.searching() { search(&self.query) } else { layout(self.section) };
                                self.sync_layout();
                                if !self.minimized {
                                    self.frame(post);
                                }
                            }
                        }
                        let st = crate::updater::status();
                        if st != self.upd_status {
                            self.upd_status = st;
                            self.need_frame = true;
                            if !self.minimized {
                                self.frame(post);
                            }
                        }
                    }
                } else if wp.0 == T_SBAR {
                    unsafe {
                        let _ = KillTimer(Some(self.hwnd), T_SBAR);
                    }
                    self.sbar_timer = false;
                    if self.sb_drag.is_none() && self.hover != Some(Hit::Scrollbar) && self.scroll.settled() {
                        self.sbar.set(0.0);
                        self.need_frame = true;
                    }
                }
                Some(LRESULT(0))
            }
            WM_MOVE => {
                self.backdrop_fresh = true;
                self.need_frame = true;
                None
            }
            WM_DPICHANGED => {
                // окно уже нужного размера; после перетаскивания пересоберём под новый dpi
                if !self.in_move {
                    post.rebuild = true;
                }
                Some(LRESULT(0))
            }
            WM_DISPLAYCHANGE => {
                post.rebuild = true;
                None
            }
            WM_APP_BACKDROP => {
                self.backdrop_fresh = true;
                Some(LRESULT(0))
            }
            WM_SET_AUTOSTART => {
                let on = wp.0 != 0;
                if self.vals.on(Id::Autostart) != on {
                    self.vals.set_toggle(Id::Autostart, on);
                    let i = Id::Autostart.idx();
                    // ответ пришёл сразу после открытия: ставим без анимации, как будто знали заранее
                    if self.opened.elapsed() < Duration::from_millis(350) {
                        self.knob[i].snap(on as i32 as f32);
                    } else {
                        self.knob[i].set(on as i32 as f32);
                    }
                    self.need_frame = true;
                }
                Some(LRESULT(0))
            }
            WM_CLOSE => {
                self.close(After::Nothing, post);
                Some(LRESULT(0))
            }
            WM_SET_KILL => {
                post.destroy = true;
                Some(LRESULT(0))
            }
            WM_ERASEBKGND => Some(LRESULT(1)),
            WM_PAINT => {
                unsafe {
                    let mut ps = PAINTSTRUCT::default();
                    let _ = BeginPaint(self.hwnd, &mut ps);
                    let _ = EndPaint(self.hwnd, &ps);
                }
                self.need_frame = true;
                Some(LRESULT(0))
            }
            _ => None,
        }
    }
}

// ---------------- окно ----------------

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
            hIcon: LoadIconW(None, IDI_APPLICATION).unwrap_or_default(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        if RegisterClassExW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            crate::log("настройки: RegisterClassExW не удался");
            return false;
        }
    }
    CLASS_OK.with(|c| c.set(true));
    true
}

/// Масштаб окна: dpi монитора, но не больше, чем позволяет рабочая область (окно большое: 1032 x 732
/// логических px с полем под тень, на экране 1366x768 или при крупном масштабе оно иначе не влезло бы).
fn fit_scale(s: f32, work: RECT) -> f32 {
    let (ww, wh) = ((work.right - work.left) as f32, (work.bottom - work.top) as f32);
    if ww < 100.0 || wh < 100.0 {
        return s;
    }
    s.min(ww / (PW + 2.0 * MARGIN)).min(wh / (PH + 2.0 * MARGIN)).max(0.5)
}

fn monitor_info(hmon: HMONITOR) -> (RECT, RECT, f32) {
    unsafe {
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let ok = GetMonitorInfoW(hmon, &mut mi).as_bool();
        let (mut dx, mut dy) = (96u32, 96u32);
        let _ = GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        let s = (dx as f32 / 96.0).clamp(0.5, 4.0);
        if ok {
            (mi.rcMonitor, mi.rcWork, fit_scale(s, mi.rcWork))
        } else {
            let r = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
            (r, r, fit_scale(s, r))
        }
    }
}

/// Левый верхний угол окна w x h по центру рабочей области, не вылезая за неё.
fn centered(work: RECT, w: i32, h: i32) -> (i32, i32) {
    let x = work.left + ((work.right - work.left) - w) / 2;
    let y = work.top + ((work.bottom - work.top) - h) / 2;
    (x.max(work.left), y.max(work.top))
}

/// Открыть окно настроек (если уже открыто: вывести вперёд). section: SECTION_NOTCH, SECTION_DOCK,
/// SECTION_MENUBAR, SECTION_CCENTER, SECTION_GLASS, SECTION_LOCK, SECTION_WALLPAPER, SECTION_LIGHTS,
/// SECTION_UPDATES, SECTION_ABOUT (0 и 1 как раньше: чёлка и док).
pub fn open(hinst: HINSTANCE, section: usize) {
    if crate::updater::gate_settings() { return; }
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| open_inner(hinst, section)));
    match r {
        Ok(Ok(())) => {}
        Ok(Err(e)) => crate::log(&format!("настройки не открылись: {e}")),
        Err(_) => {
            crate::log("паника при открытии настроек");
            kill_now();
        }
    }
}

/// Вывести окно настроек наверх: SetForegroundWindow из фона Windows может не выполнить,
/// тогда окно остаётся под другими. Короткий TOPMOST поднимает его в любом случае.
/// В лог: что лежит поверх центра окна (если не оно само), это видно и без скриншотов.
unsafe fn bring_front(hwnd: HWND) {
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW;
    let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, flags);
    let _ = SetWindowPos(hwnd, Some(HWND_NOTOPMOST), 0, 0, 0, 0, flags);
    let fg = SetForegroundWindow(hwnd).as_bool();
    let wr = window_rect(hwnd);
    let c = POINT { x: (wr.left + wr.right) / 2, y: (wr.top + wr.bottom) / 2 };
    let top = WindowFromPoint(c);
    let top_root = GetAncestor(top, GA_ROOT);
    let mut cls = [0u16; 128];
    let n = GetClassNameW(top_root, &mut cls);
    let cls = String::from_utf16_lossy(&cls[..n.max(0) as usize]);
    crate::log(&format!(
        "настройки: показ, окно {}x{} в ({}, {}), видимо {}, свёрнуто {}, передний план {}, в центре {}",
        wr.right - wr.left,
        wr.bottom - wr.top,
        wr.left,
        wr.top,
        IsWindowVisible(hwnd).as_bool(),
        IsIconic(hwnd).as_bool(),
        if fg { "да" } else { "нет" },
        if top_root == hwnd { "оно само".to_string() } else { format!("чужое окно класса {cls}") }
    ));
}

fn open_inner(hinst: HINSTANCE, section: usize) -> Result<()> {
    let t0 = Instant::now();
    let existing = STATE.with(|c| c.try_borrow_mut().ok().map(|mut g| g.as_mut().map(|st| {
        st.reopen(section);
        st.hwnd
    })));
    match existing {
        None => {
            crate::log("настройки: open вызван изнутри обработчика, пропускаю");
            return Ok(());
        }
        Some(Some(h)) => {
            unsafe {
                if IsIconic(h).as_bool() {
                    let _ = ShowWindow(h, SW_RESTORE);
                }
                let _ = ShowWindow(h, SW_SHOW);
                bring_front(h);
            }
            return Ok(());
        }
        Some(None) => {}
    }
    if !register_class(hinst) {
        return Ok(());
    }
    migrate_glass_mode();
    unsafe {
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let (mon, work, s) = monitor_info(hmon);
        let (w, h) = win_size(s);
        let (x, y) = centered(work, w, h);
        let hwnd = CreateWindowExW(
            WS_EX_APPWINDOW | WS_EX_NOREDIRECTIONBITMAP,
            CLASS,
            w!("Настройки AquaShell"),
            WS_POPUP | WS_MINIMIZEBOX | WS_SYSMENU,
            x,
            y,
            w,
            h,
            None,
            None,
            Some(hinst),
            None,
        )?;
        let pref = DWMWCP_DONOTROUND;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &pref as *const _ as *const _, std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32);
        let t_win = ms_since(t0);
        let mut times = Times::default();
        let st = match St::new(hwnd, s, hmon, mon, section, Bg::Pending, true, &mut times) {
            Ok(st) => st,
            Err(e) => {
                let _ = DestroyWindow(hwnd);
                return Err(e);
            }
        };
        // первый кадр, уже видимый, до показа окна: Windows покажет окно сразу с ним
        let t1 = Instant::now();
        if !st.render(true) {
            drop(st);
            let _ = DestroyWindow(hwnd);
            return Ok(());
        }
        let t_frame = ms_since(t1);
        STATE.with(|c| {
            if let Ok(mut g) = c.try_borrow_mut() {
                *g = Some(st);
            }
        });
        let t1 = Instant::now();
        let _ = ShowWindow(hwnd, SW_SHOW);
        bring_front(hwnd);
        let _ = SetFocus(Some(hwnd));
        let t_show = ms_since(t1);
        crate::log(&format!(
            "настройки: открыто за {:.1} мс (окно {:.1}, чтение {:.1}, графика {:.1}, стекло {:.1}, фон {:.1}, кисти и шрифты {:.1}, первый кадр {:.1}, показ {:.1})",
            ms_since(t0),
            t_win,
            times.load,
            times.gfx,
            times.glass,
            times.bg,
            times.res,
            t_frame,
            t_show
        ));
    }
    Ok(())
}

#[allow(dead_code)]
pub fn is_open() -> bool {
    STATE.with(|c| c.try_borrow().map(|g| g.as_ref().map(|st| !st.closing).unwrap_or(false)).unwrap_or(true))
}

/// Перечитать настройки (зовёт main.rs после crate::settings_changed): окно показывает свежие значения.
pub fn reload_settings() {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        STATE.with(|c| match c.try_borrow_mut() {
            Ok(mut g) => {
                if let Some(st) = g.as_mut() {
                    st.reload();
                }
            }
            Err(_) => LOST_RELOAD.with(|l| l.set(true)),
        });
        crate::aboutpc::reload_appearance();
    }));
    if r.is_err() {
        crate::log("паника при перечитывании настроек");
    }
}

/// Для общего цикла сообщений: нужны ли кадры анимации.
pub fn wants_frames() -> bool {
    if LOST_BACKDROP.with(|c| c.get()) || LOST_RELOAD.with(|c| c.get()) {
        return true;
    }
    STATE.with(|c| c.try_borrow().ok().and_then(|g| g.as_ref().map(|st| st.wants_frames())).unwrap_or(false))
}

/// Нарисовать кадр (вызывается из общего цикла, потом DwmFlush).
pub fn frame() {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut post = Post::default();
        let hwnd = STATE.with(|c| {
            let mut g = c.try_borrow_mut().ok()?;
            let Some(st) = g.as_mut() else {
                // окна нет: просьбы перечитать некому выполнять
                LOST_RELOAD.with(|l| l.set(false));
                LOST_BACKDROP.with(|l| l.set(false));
                return None;
            };
            if LOST_BACKDROP.with(|l| l.replace(false)) {
                st.backdrop_fresh = true;
            }
            if LOST_RELOAD.with(|l| l.replace(false)) {
                st.reload();
            }
            if st.wants_frames() {
                st.frame(&mut post);
            }
            Some(st.hwnd)
        });
        if let Some(h) = hwnd {
            apply(h, post);
        }
    }));
    if r.is_err() {
        crate::log("паника в кадре настроек, закрываю");
        kill_now();
    }
}

fn take_state() -> Option<St> {
    STATE.with(|c| c.try_borrow_mut().ok().and_then(|mut g| g.take()))
}

/// Закрыть сразу, без анимации.
fn kill_now() {
    if let Some(st) = take_state() {
        let h = st.hwnd;
        drop(st);
        unsafe {
            let _ = DestroyWindow(h);
        }
    }
}

/// Запустить захват WGC под окном. Ресурсы на это время вынимаем из состояния: Backdrop::start ждёт
/// разрешения на захват без рамки, и Windows может прислать окну сообщения (они пройдут мимо).
fn start_backdrop(hwnd: HWND) {
    let taken = STATE.with(|c| {
        let mut g = c.try_borrow_mut().ok()?;
        let st = g.as_mut().filter(|st| st.hwnd == hwnd && st.appearance.live())?;
        let res = st.res.take()?;
        Some((res, st.hmon, st.mon, st.in_move))
    });
    let Some((mut res, hmon, mon, in_move)) = taken else { return };
    if res.glass.available() && !res.glass.capturing() {
        let t = Instant::now();
        match res.glass.start(&res.g, hmon, mon, hwnd, if in_move { DRAG_FPS } else { IDLE_FPS }) {
            Ok(()) => {
                crate::log(&format!("настройки: захват фона запущен за {:.1} мс", ms_since(t)));
            }
            Err(e) => crate::log(&format!("настройки: захват фона недоступен: {e}")),
        }
    }
    let mut res = Some(res);
    STATE.with(|c| {
        if let Ok(mut g) = c.try_borrow_mut() {
            if let Some(st) = g.as_mut().filter(|st| st.hwnd == hwnd) {
                st.res = res.take();
                st.backdrop_fresh = true;
                st.need_frame = true;
            }
        }
    });
    // окно успело закрыться: ресурсы просто освобождаем
    drop(res);
}

/// Пересобрать графику под текущий монитор (другой dpi или другой экран для захвата).
fn rebuild(hwnd: HWND) {
    let Some(mut st) = STATE.with(|c| c.try_borrow_mut().ok().and_then(|mut g| if g.as_ref().map(|s| s.hwnd == hwnd).unwrap_or(false) { g.take() } else { None })) else {
        return;
    };
    // старые D3D/DComp ресурсы освобождаем до новых: у окна может быть только одна цель композиции
    if let Some(mut res) = st.res.take() {
        if let Some(capture) = res.glass.take_capture() {
            capture.stop();
        }
    }
    let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let (mon, work, s) = monitor_info(hmon);
    let (w, h) = win_size(s);
    let wr = window_rect(hwnd);
    // центр окна оставляем на месте
    let (cx, cy) = ((wr.left + wr.right) / 2, (wr.top + wr.bottom) / 2);
    let x = (cx - w / 2).clamp(work.left - w / 2, work.right - w / 2);
    let y = (cy - h / 2).max(work.top - (MARGIN * s) as i32);
    unsafe {
        let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
    }
    let mut times = Times::default();
    match Res::new(hwnd, s, mon, Bg::Pending, &mut times) {
        Ok(res) => {
            st.res = Some(res);
            st.s = s;
            st.hmon = hmon;
            st.mon = mon;
            st.win_w = w;
            st.win_h = h;
            st.last_pos = (i32::MIN, i32::MIN);
            st.backdrop_pending = st.appearance.live();
            st.backdrop_fresh = true;
            st.need_frame = true;
            STATE.with(|c| {
                if let Ok(mut g) = c.try_borrow_mut() {
                    *g = Some(st);
                }
            });
        }
        Err(e) => {
            crate::log(&format!("настройки: пересборка графики не удалась: {e}"));
            drop(st);
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}

fn apply(hwnd: HWND, post: Post) {
    unsafe {
        match post.capture {
            Some(true) => {
                let _ = SetCapture(hwnd);
            }
            Some(false) => {
                if GetCapture() == hwnd {
                    let _ = ReleaseCapture();
                }
            }
            None => {}
        }
        if post.open_folder {
            open_folder();
        }
        if post.preview_lockscreen {
            crate::lockscreen::preview();
        }
        if post.check_updates {
            crate::updater::check_now(true);
        }
        if post.install_update {
            crate::updater::install_available();
        }
        if let Some(id) = post.apply_icons.clone() {
            crate::iconthemes::apply_system_async(id);
        }
        if post.choose_icon_color {
            let initial = store_get("icon_custom_color").as_deref().and_then(crate::icons::parse_rgb).unwrap_or(crate::icons::IconLook::load().accent);
            if let Some(color) = crate::icons::choose_custom_color(hwnd, initial) {
                let rgb = crate::icons::rgb_hex(color);
                let _ = store_set("icon_custom_color", &rgb);
                let _ = store_set("icon_accent_source", "custom");
                if store_get("icon_custom_color").as_deref() == Some(rgb.as_str()) && store_get("icon_accent_source").as_deref() == Some("custom") {
                    notify_changed();
                    if crate::icons::IconLook::load().mode == crate::icons::IconMode::Tinted {
                        crate::iconthemes::sync_appearance_async(false);
                    }
                }
            }
        }
        if post.apply_icon_scope {
            crate::iconthemes::sync_appearance_async(true);
        }
        if post.minimize {
            let _ = ShowWindow(hwnd, SW_MINIMIZE);
        }
        if post.stop_backdrop && !post.destroy {
            let capture = STATE.with(|c| {
                let mut g = c.try_borrow_mut().ok()?;
                let st = g.as_mut().filter(|st| st.hwnd == hwnd)?;
                st.res.as_mut()?.glass.take_capture()
            });
            if let Some(capture) = capture {
                capture.stop();
            }
        }
        if post.start_backdrop && !post.destroy {
            start_backdrop(hwnd);
        }
        if post.center {
            let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let (_, work, _) = monitor_info(hmon);
            let wr = window_rect(hwnd);
            let (x, y) = centered(work, wr.right - wr.left, wr.bottom - wr.top);
            let _ = SetWindowPos(hwnd, None, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
        if post.rebuild && !post.destroy {
            rebuild(hwnd);
        }
        if post.destroy {
            let st = STATE.with(|c| c.try_borrow_mut().ok().and_then(|mut g| if g.as_ref().map(|s| s.hwnd == hwnd).unwrap_or(false) { g.take() } else { None }));
            let after = st.as_ref().map(|s| s.after).unwrap_or(After::Nothing);
            let _ = KillTimer(Some(hwnd), T_DRAG);
            let _ = KillTimer(Some(hwnd), T_SBAR);
            let _ = KillTimer(Some(hwnd), T_UPD);
            if GetCapture() == hwnd {
                let _ = ReleaseCapture();
            }
            let _ = DestroyWindow(hwnd);
            drop(st);
            match after {
                After::Quit => PostQuitMessage(0),
                After::Restart => crate::request_restart(),
                After::Nothing => {}
            }
        }
    }
}

fn handle(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    if msg == WM_DESTROY {
        // окно уничтожили снаружи: освобождаем состояние
        let st = STATE.with(|c| c.try_borrow_mut().ok().and_then(|mut g| if g.as_ref().map(|s| s.hwnd == hwnd).unwrap_or(false) { g.take() } else { None }));
        drop(st);
        return None;
    }
    let mut post = Post::default();
    let res = STATE.with(|c| {
        // повторный вход (сообщение пришло изнутри нашего же обработчика): обычная обработка
        let Ok(mut g) = c.try_borrow_mut() else {
            if msg == WM_APP_BACKDROP {
                LOST_BACKDROP.with(|l| l.set(true));
            }
            return None;
        };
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
            crate::log("паника в обработчике настроек, закрываю");
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_SET_KILL, WPARAM(0), LPARAM(0));
                DefWindowProcW(hwnd, msg, wp, lp)
            }
        }
    }
}

// ---------------- тесты ----------------

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use windows::core::{GUID, HSTRING};
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;

    /// Свой временный файл настроек на поток теста.
    fn temp_store(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("aquashell_settings_{name}_{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&p);
        TEST_PATH.with(|t| *t.borrow_mut() = Some(p.clone()));
        p
    }

    #[test]
    fn qa28_liquid_settings_defaults_live_cache_and_reset() {
        let p = temp_store("qa28_liquid_settings");
        std::fs::write(&p, "glass_mode=plain\nglass_notify=frosted\ndock_liquid=0\nliquid_glass_matte=31\nliquid_glass_transparency=101\nliquid_glass_blur=NaN\n").unwrap();
        refresh_liquid_glass_cache();
        let mut v = Values::load(&store_get, false);
        assert_eq!(v.slider_text(Id::LiquidMatte), "31%");
        assert_eq!(v.slider_text(Id::LiquidTransparency), "100%");
        assert_eq!(v.slider_text(Id::LiquidBlur), "60%");
        assert!((liquid_glass_matte() - 0.31).abs() < 0.001);
        assert_eq!(liquid_glass_transparency(), 1.0);
        assert!((liquid_glass_blur() - 0.60).abs() < 0.001);
        assert!(v.set_slider_t(Id::LiquidMatte, 0.82));
        assert!(persist(Id::LiquidMatte, &v));
        assert_eq!(store_get(LIQUID_KEYS[0]).as_deref(), Some("82"));
        assert!((liquid_glass_matte() - 0.82).abs() < 0.001);
        reset_liquid_values(&mut v);
        assert_eq!(liquid_tuning(&store_get), LIQUID_DEFAULTS);
        assert_eq!(glass_style("notify"), GlassStyle::Frosted);
        assert_eq!(glass_style("menus"), GlassStyle::Plain);
        assert_eq!(store_get("dock_liquid").as_deref(), Some("0"));
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn qa28_liquid_section_has_preview_controls() {
        let panel = layout(SECTION_GLASS);
        assert!(panel.liquid_sample.is_some());
        for id in [Id::LiquidMatte, Id::LiquidTransparency, Id::LiquidBlur, Id::LiquidReset] {
            assert_eq!(panel.rows.iter().filter(|row| row.ctl.id() == Some(id)).count(), 1);
        }
        assert_eq!(SECTIONS[SECTION_GLASS], "Liquid Glass");
    }

    // Smoke only on a private desktop created by the external QA harness.
    // The test itself neither creates nor switches the interactive desktop.
    pub(crate) fn require_private_settings_desktop() {
        use std::ffi::c_void;
        use windows::Win32::System::Threading::GetCurrentThreadId;
        #[link(name = "user32")]
        extern "system" {
            fn GetThreadDesktop(thread_id: u32) -> HANDLE;
            fn GetUserObjectInformationW(object: HANDLE, index: i32, data: *mut c_void,
                bytes: u32, needed: *mut u32) -> windows::core::BOOL;
        }
        let expected = std::env::var("AQUA_QA_DESKTOP").expect("private QA desktop opt-in required");
        assert!(expected.starts_with("AquaShellQA-") && expected.len() > "AquaShellQA-".len());
        unsafe {
            let desktop = GetThreadDesktop(GetCurrentThreadId());
            assert!(!desktop.is_invalid(), "failed to get thread desktop");
            let mut name = [0u16; 256];
            let mut needed = 0u32;
            assert!(GetUserObjectInformationW(desktop, 2, name.as_mut_ptr().cast(),
                (name.len() * 2) as u32, &mut needed).as_bool(),
                "failed to get desktop UOI_NAME");
            let end = name.iter().position(|u| *u == 0).expect("desktop name must terminate");
            let actual = String::from_utf16(&name[..end]).expect("valid desktop name");
            assert_eq!(actual, expected, "refusing to open settings outside the private desktop");
        }
    }

    #[test]
    #[ignore = "requires an externally prepared private AquaShellQA desktop"]
    fn qa27_private_settings_reopen() {
        require_private_settings_desktop();
        assert!(!is_open(), "unexpected prior settings state");
        let path = temp_store("qa27_private_settings_reopen");
        // Test store and plain style prevent live backdrop/WGC and real setting writes.
        std::fs::write(&path, "glass_mode=plain\nglass_settings=plain\n").expect("test store");
        assert!(!GlassAppearance::load("settings").live());
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                kill_now();
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let _cleanup = Cleanup(path);
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let hinst: HINSTANCE = GetModuleHandleW(None).expect("module").into();
            let check = |section| -> HWND {
                assert!(is_open(), "settings did not open on private desktop");
                STATE.with(|slot| {
                    let state = slot.borrow();
                    let st = state.as_ref().expect("settings state");
                    assert_eq!(st.section, section);
                    assert!(IsWindow(Some(st.hwnd)).as_bool());
                    assert!(IsWindowVisible(st.hwnd).as_bool(), "settings window invisible");
                    assert!(!st.closing);
                    assert!(!st.backdrop_pending, "live capture must remain disabled");
                    st.hwnd
                })
            };
            open(hinst, SECTION_DOCK);
            let first = check(SECTION_DOCK);
            kill_now();
            assert!(!is_open());
            assert!(!IsWindow(Some(first)).as_bool(), "first window must be destroyed");
            // Reenter the exported path used by the application's settings actions.
            open(hinst, SECTION_ICONS);
            let _second = check(SECTION_ICONS);
            kill_now();
            assert!(!is_open());
        }
    }


    #[test]
    #[ignore = "requires an externally prepared private AquaShellQA desktop"]
    fn qa28_private_liquid_preview() {
        require_private_settings_desktop();
        assert!(!is_open(), "unexpected prior settings state");
        let path = temp_store("qa28_private_liquid_preview");
        // Main settings panel is Plain; only the separate synthetic shader
        // draws the preview, so neither wallpaper nor WGC input is needed.
        std::fs::write(&path, "glass_mode=plain\nglass_settings=plain\n").expect("test store");
        refresh_liquid_glass_cache();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                kill_now();
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let _cleanup = Cleanup(path);
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let hinst: HINSTANCE = GetModuleHandleW(None).expect("module").into();
            open(hinst, SECTION_GLASS);
        }
        assert!(is_open(), "settings did not open on private desktop");
        STATE.with(|slot| {
            let mut state = slot.borrow_mut();
            let st = state.as_mut().expect("settings state");
            assert_eq!(st.section, SECTION_GLASS);
            assert!(unsafe { IsWindowVisible(st.hwnd).as_bool() });
            assert!(!st.appearance.live());
            assert!(!st.appearance.wallpaper());
            assert!(!st.backdrop_pending);
            st.op.snap(1.0);
            st.sc.snap(1.0);
            st.content_a.snap(1.0);
            st.scroll.snap(0.0);
            assert!(st.render(false), "initial preview frame failed");
            let r = st.res.as_ref().expect("settings renderer");
            assert!(
                r.liquid_preview.borrow().as_ref().is_some_and(|p| p.is_some()),
                "dedicated synthetic preview shader did not initialize"
            );
            let w = r.g.w as usize;
            let h = r.g.h as usize;
            let sample_y = st.lay.liquid_sample.expect("preview layout slot");
            let left = w as f32 / 2.0 - PW * st.s / 2.0;
            let top = h as f32 / 2.0 - PH * st.s / 2.0;
            let x0 = (left + (CL + 30.0) * st.s).round().max(0.0) as usize;
            let y0 = (top + (sample_y + 22.0) * st.s).round().max(0.0) as usize;
            let x1 = ((left + (CR - 30.0) * st.s).round() as usize).min(w);
            let y1 = ((top + (sample_y + 78.0) * st.s).round() as usize).min(h);
            assert!(x1 > x0 && y1 > y0);
            let before = read_back(&r.g);
            let track = ctl_rect(st.row_of(Id::LiquidMatte).expect("matte row"), &st.bw());
            st.drag_slider(Id::LiquidMatte, track.left + 0.05 * (track.right - track.left));
            assert_eq!(store_get(LIQUID_KEYS[0]).as_deref(), Some("5"));
            assert!((liquid_glass_matte() - 0.05).abs() < 0.001);
            assert!(st.render(false), "changed preview frame failed");
            let after = read_back(&st.res.as_ref().expect("settings renderer").g);
            let mut changed = 0usize;
            for y in y0..y1 {
                for x in x0..x1 {
                    let i = (y * w + x) * 4;
                    if before[i..i+4] != after[i..i+4] { changed += 1; }
                }
            }
            assert!(changed > 20, "synthetic preview pixels did not respond to matte");
            assert!(!st.backdrop_pending);
            assert_eq!(glass_style("settings"), GlassStyle::Plain);
        });
    }

    fn notified() -> u32 {
        TEST_NOTIFY.with(|n| n.get())
    }

    fn autostart_get_test() -> bool {
        autostart_cached().unwrap_or(false)
    }

    #[test]
    fn settings_menubar_height_persists() {
        let path = temp_store("menubar_height");
        let mut v = Values::load(&store_get, false);
        assert_eq!(v.slider(Id::MenubarHeight), 28.0);
        for (t, expected) in [(0.0, 24.0), (0.5, 36.0), (1.0, 48.0)] {
            v.set_slider_t(Id::MenubarHeight, t);
            assert!(persist(Id::MenubarHeight, &v));
            assert_eq!(Values::load(&store_get, false).slider(Id::MenubarHeight), expected);
        }
        v.set_toggle(Id::Menubar, false);
        assert!(!v.enabled(Id::MenubarHeight));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn settings_values_defaults() {
        let _path = temp_store("defaults");
        let v = Values::load(&store_get, autostart_get_test());
        use Id::*;
        // чёлка
        assert_eq!(v.get(NotchSize), 1.0);
        assert_eq!(v.get(NotchHover), 250.0);
        assert_eq!(v.get(NotchVolumeMs), 1800.0);
        assert!(v.on(NotchVolume) && v.on(NotchWings) && v.on(NotchAllScreens) && v.on(NotchClick) && !v.on(Autostart));
        // строка меню
        assert!(v.on(Menubar) && v.on(MenubarAppMenus) && v.on(MenubarReserve));
        assert!(!v.on(MenubarDiscovery));
        // док
        assert_eq!(v.get(DockSize), 42.0);
        assert!(v.on(MagOn) && !v.mag_set);
        assert_eq!(v.get(DockMag), 73.5);
        assert_eq!(v.slider_text(DockMag), "74 px");
        assert_eq!(v.choice(DockMode), 0);
        assert_eq!(v.choice(DockHideMode), 0);
        assert_eq!(v.choice(DockHideAnim), 0);
        assert_eq!(v.get(DockHideDelay), 1000.0);
        assert_eq!(v.range(DockHideDelay), (0.0, 3000.0, 50.0));
        assert_eq!(MIN_ANIMS[v.choice(DockMinAnim)].val, "genie");
        assert_eq!(v.get(DockMinAnimMs), 500.0);
        assert!(v.enabled(DockMinAnimMs));
        assert_eq!(v.get(DockSpacing), 6.0);
        assert_eq!(v.get(DockMargin), 4.0);
        assert_eq!(v.range(DockMargin), (0.0, 24.0, 1.0));
        assert!(v.on(DockLabels) && v.on(DockBounce) && v.on(DockDots) && v.on(DockRunning));
        assert!(v.on(DockReserve), "окна не заходят под док: теперь по умолчанию вкл");
        assert!(v.on(DockHideTaskbar) && !v.on(DockVisible) && v.on(DockLiquid) && v.on(DockPreview));
        assert_eq!(v.get(DockPreviewSize), crate::preview::DEFAULT_THUMB_W);
        assert_eq!(v.get(DockPreviewDelay), 1200.0);
        assert_eq!(v.range(DockPreviewDelay), (0.0, 3000.0, 100.0));
        // оформление
        assert_eq!(ACCENTS[v.choice(Accent)].0, "blue");
        assert_eq!(GLASS_MODES[v.choice(GlassMode)].val, "liquid");
        assert!(!v.on(GlassWindowsVisible) && v.on(TrafficLights) && v.on(TrafficLightsAll), "светофоры по умолчанию включены");
        assert!(v.on(WallpaperGuard) && v.on(UpdateCheck), "обои и проверка обновлений по умолчанию включены");
        assert_eq!(spec(WallpaperGuard).key, "wallpaper_guard");
        assert!(v.on(Lockscreen) && v.on(LockSounds) && v.on(StartupSound));
        // подписи значений
        assert_eq!(v.slider_text(NotchVolumeMs), "1,8 с");
        assert_eq!(v.slider_text(NotchHover), "250 мс");
        assert_eq!(v.slider_text(NotchSize), "100%");
        // перезапуск нужен только для трёх ключей
        let restart: Vec<&str> = ALL.iter().filter(|&&id| spec(id).restart).map(|&id| spec(id).key).collect();
        assert_eq!(restart, vec!["notch_all_screens", "menubar", "dock_mode"]);
        // у каждого контрола со значением свой ключ, ключи не повторяются
        let mut keys: Vec<&str> = ALL.iter().map(|&id| spec(id).key).filter(|k| !k.is_empty()).collect();
        let n = keys.len();
        keys.sort();
        keys.dedup();
        assert_eq!(keys.len(), n, "ключи повторяются");
        assert!(keys.contains(&crate::menubar::HEIGHT_KEY));
        assert!(keys.contains(&crate::menubar::DISCOVERY_PREF));
        for id in ALL {
            if !matches!(spec(id).kind, Kind::Action) && !matches!(id, Id::Autostart | Id::PluginClaude) {
                assert!(!spec(id).key.is_empty(), "storage key for {id:?}");
            }
        }
    }

    #[test]
    fn plugin_settings_preserve_file() {
        let path = temp_store("plugins");
        let initial = "\u{feff}другое=значение\r\n\r\nplugin_surround=off\r\n";
        std::fs::write(&path, initial).unwrap();
        assert!(store_set("plugin_surround_seen", "1"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("{initial}plugin_surround_seen=1\r\n"));
        std::fs::write(&path, [0xff, 0x80]).unwrap();
        let before = notified();
        let vals = Values::load(&store_get, false);
        assert!(!persist(Id::PluginSurround, &vals));
        assert!(!store_set("plugin_surround_seen", "1"));
        assert_eq!(notified(), before);
        assert_eq!(std::fs::read(&path).unwrap(), [0xff, 0x80]);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn settings_values_write_and_reload() {
        let path = temp_store("values");
        let n0 = notified();
        let v = Values::load(&store_get, false);
        let mut v2 = v;
        use Id::*;
        // размер значков 56: увеличение следует за ним, но не пишется, пока его не трогали
        let (lo, hi, _) = v2.range(DockSize);
        assert!(v2.set_slider_t(DockSize, (56.0 - lo) / (hi - lo)));
        persist(DockSize, &v2);
        assert_eq!(store_get("dock_size").as_deref(), Some("56"));
        assert_eq!(store_get("dock_mag"), None);
        assert_eq!(v2.get(DockMag), 98.0);
        // увеличение явно: 100
        let (lo, hi, _) = v2.range(DockMag);
        assert!(v2.set_slider_t(DockMag, (100.0 - lo) / (hi - lo)));
        persist(DockMag, &v2);
        assert_eq!(store_get("dock_mag").as_deref(), Some("100"));
        // размер значков больше увеличения: увеличение подтягивается и записывается
        v2.v[DockMag.idx()] = 60.0;
        assert!(v2.set_slider_t(DockSize, 1.0));
        persist(DockSize, &v2);
        assert_eq!(store_get("dock_size").as_deref(), Some("80"));
        assert_eq!(store_get("dock_mag").as_deref(), Some("80"));

        // шаг слайдера и формат числа
        assert!(v2.set_slider_t(NotchSize, 0.68));
        persist(NotchSize, &v2);
        assert_eq!(store_get("size").as_deref(), Some("1.05"));
        assert_eq!(v2.slider_text(NotchSize), "105%");
        assert!(v2.set_slider_t(NotchVolumeMs, 1.0));
        persist(NotchVolumeMs, &v2);
        assert_eq!(store_get("notch_volume_ms").as_deref(), Some("4000"));
        let mic = Hotkey::parse("ctrl+shift+m");
        let out = Hotkey::parse("ctrl+shift+d");
        let leave = Hotkey::parse("alt+shift+f12");
        v2.set_hotkey(NotchMic, mic);
        v2.set_hotkey(NotchOut, out);
        v2.set_hotkey(NotchLeave, leave);
        persist(NotchMic, &v2);
        persist(NotchOut, &v2);
        persist(NotchLeave, &v2);
        let saved = Values::load(&store_get, false);
        assert_eq!(saved.hotkey(NotchMic), mic);
        assert_eq!(saved.hotkey(NotchOut), out);
        assert_eq!(saved.hotkey(NotchLeave), leave);
        v2.set_hotkey(NotchMic, None);
        persist(NotchMic, &v2);
        assert_eq!(store_get(DISCORD_MIC_KEY).as_deref(), Some("off"));
        assert!(v2.set_slider_t(DockPreviewSize, 0.5));
        persist(DockPreviewSize, &v2);
        assert_eq!(store_get("dock_preview_size").as_deref(), Some("240"));

        // выборы: значения в файле, режим дока пишется и в старый ключ
        assert!(v2.set_choice(DockMode, 2));
        persist(DockMode, &v2);
        assert_eq!(store_get("dock_mode").as_deref(), Some("primary"));
        assert_eq!(store_get("dock").as_deref(), Some("primary"));
        assert!(v2.set_choice(DockHideMode, 2));
        persist(DockHideMode, &v2);
        assert_eq!(store_get("dock_hide_mode").as_deref(), Some("smart"));
        assert!(v2.set_choice(DockHideAnim, 1));
        persist(DockHideAnim, &v2);
        assert_eq!(store_get("dock_hide_anim").as_deref(), Some("fade"));
        assert!(!v2.set_choice(DockHideAnim, 1), "тот же вариант: без записи");
        assert!(!v2.set_choice(DockHideAnim, 7), "чужой номер не принимаем");
        assert!(v2.set_choice(Accent, 2));
        persist(Accent, &v2);
        assert_eq!(store_get("ui_accent").as_deref(), Some("purple"));

        // переключатели
        for (id, key, val) in [
            (DockVisible, "dock_visible", "1"), (DockReserve, "dock_reserve", "0"), (Menubar, "menubar", "0"),
            (NotchClick, "notch_clickthrough", "0"), (DockLiquid, "dock_liquid", "0"),
            (TrafficLights, "traffic_lights", "0"), (TrafficLightsAll, "traffic_lights_all", "0"),
            (WallpaperGuard, "wallpaper_guard", "0"), (UpdateCheck, "update_check", "0"),
        ] {
            let on = v2.on(id);
            v2.set_toggle(id, !on);
            persist(id, &v2);
            assert_eq!(store_get(key).as_deref(), Some(val), "{key}");
        }
        v2.set_toggle(Autostart, true);
        persist(Autostart, &v2);
        // каждая запись в файл сообщила модулям (автозапуск живёт в реестре: без сообщения)
        assert_eq!(notified() - n0, 23); // 14 записей значений и 9 переключателей

        // перечитываем файл: всё сохранилось
        let r = Values::load(&store_get, autostart_get_test());
        assert_eq!(r, v2);
        assert_eq!(r.get(NotchSize), 1.05);
        assert_eq!((r.get(DockSize), r.get(DockMag), r.mag_set), (80.0, 80.0, true));
        assert!(r.on(DockVisible) && !r.on(DockReserve) && !r.on(Menubar) && r.on(Autostart));
        assert_ne!(r.restart_key(), v.restart_key());
        // одна строка на ключ
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        assert_eq!(text.lines().filter(|l| l.starts_with("dock_size=")).count(), 1);
        assert_eq!(fmt_num(0.9), "0.9");
        assert_eq!(fmt_num(1.0), "1");

        // только старый ключ «dock»: понимаем его; мусор: умолчания
        let old = |k: &str| match k {
            "dock" => Some("off".to_string()),
            "dock_hide_mode" => Some("weird".to_string()),
            "ui_accent" => Some("magenta".to_string()),
            "size" => Some("3".to_string()),
            _ => None,
        };
        let o = Values::load(&old, false);
        assert_eq!(o.choice(DockMode), DOCK_OFF);
        assert_eq!(o.choice(DockHideMode), 0);
        assert_eq!(o.choice(Accent), ACCENT_DEFAULT);
        assert_eq!(o.get(NotchSize), 1.15);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn settings_glass_styles() {
        use GlassStyle::*;
        use Id::*;
        let path = temp_store("glass");
        let n0 = notified();
        assert_eq!(glass_style("settings"), Liquid);
        assert!(GlassAppearance::load("settings").wallpaper());

        for (liquid, frosted, expected) in [(false, false, Plain), (false, true, Frosted), (true, false, Liquid), (true, true, Frosted)] {
            store_set("glass_everywhere", flag_str(liquid));
            store_set("glass_frosted", flag_str(frosted));
            assert_eq!(glass_style("settings"), expected);
            assert_eq!(Values::load(&store_get, false).choice(GlassMode), expected.choice());
        }
        migrate_glass_mode();
        assert_eq!(store_get(GLASS_MODE_KEY).as_deref(), Some("frosted"));
        let mut v = Values::load(&store_get, false);
        for (value, expected) in [("plain", Plain), ("frosted", Frosted), ("liquid", Liquid)] {
            assert!(v.set_choice(GlassMode, expected.choice()));
            persist(GlassMode, &v);
            migrate_glass_mode();
            assert_eq!(store_get(GLASS_MODE_KEY).as_deref(), Some(value));
            assert_eq!(glass_style("settings"), expected);
        }

        for (index, stored, expected) in [(2, "frosted", Frosted), (3, "plain", Plain), (1, "liquid", Liquid), (0, "auto", Liquid)] {
            assert!(v.set_choice(GlassSettings, index));
            persist(GlassSettings, &v);
            assert_eq!(store_get("glass_settings").as_deref(), Some(stored));
            assert_eq!(glass_style("settings"), expected);
            assert_eq!(glass_style("about"), Liquid);
        }

        v.set_toggle(GlassWindowsVisible, true);
        persist(GlassWindowsVisible, &v);
        assert!(v.set_choice(GlassAbout, 3));
        persist(GlassAbout, &v);
        assert!(GlassAppearance::load("settings").wallpaper());
        let about = GlassAppearance::load("about");
        assert_eq!(about.style, Plain);
        assert!(!about.live() && !about.wallpaper());
        assert_eq!(Values::load(&store_get, false), v);
        assert_eq!(notified() - n0, 9);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn settings_enabled_deps() {
        use Id::*;
        let mut v = Values::load(&|_| None, false);
        // скрытие по умолчанию «всегда»: анимация и задержка скрытия приглушены
        assert!(!v.enabled(DockHideAnim) && !v.enabled(DockHideDelay));
        v.set_choice(DockHideMode, 1);
        assert!(v.enabled(DockHideAnim) && v.enabled(DockHideDelay));
        v.set_toggle(MagOn, false);
        assert!(!v.enabled(DockMag));
        v.set_toggle(DockPreview, false);
        assert!(!v.enabled(DockPreviewSize) && !v.enabled(DockPreviewDelay));
        v.set_toggle(NotchVolume, false);
        assert!(!v.enabled(NotchVolumeMs));
        v.set_toggle(Menubar, false);
        assert!(!v.enabled(MenubarAppMenus) && !v.enabled(MenubarReserve) && v.enabled(Menubar));
        // док выключен: всё про док приглушено, кроме самого выбора экранов и сворачивания окон (работает и без дока)
        v.set_choice(DockMode, DOCK_OFF);
        assert!(v.enabled(DockMode) && v.enabled(DockMinAnim) && v.enabled(DockMinAnimMs));
        assert!(ALL.iter().filter(|id| id.is_dock() && !matches!(**id, DockMode | DockMinAnim | DockMinAnimMs)).all(|&id| !v.enabled(id)));
        // «Системная»: длительность не наша
        v.set_choice(DockMinAnim, MIN_ANIM_SYSTEM);
        assert!(!v.enabled(DockMinAnimMs));
        assert!(v.enabled(NotchSize) && v.enabled(Accent) && v.enabled(Restart));
    }

    #[test]
    fn settings_layout_hit() {
        let bw = default_bw();
        let lay = layout(SECTION_DOCK);
        let row = |id: Id| lay.rows.iter().find(|r| r.ctl.id() == Some(id)).expect("строка есть");
        let center = |rc: D2D_RECT_F| ((rc.left + rc.right) / 2.0, (rc.top + rc.bottom) / 2.0);

        // каждый контрол раздела «Док» есть ровно один раз
        for id in ALL.iter().filter(|id| id.is_dock()) {
            assert_eq!(lay.rows.iter().filter(|r| r.ctl.id() == Some(*id)).count(), 1, "{id:?}");
        }
        assert_eq!(row(Id::DockMode).ctl, Ctl::Drop(Id::DockMode));
        assert_eq!(lay.rows.first().map(|row| row.ctl), Some(Ctl::Drop(Id::DockMinAnim)));
        assert_eq!(row(Id::DockHideMode).ctl, Ctl::Drop(Id::DockHideMode));
        assert_eq!(row(Id::DockHideAnim).ctl, Ctl::Seg(Id::DockHideAnim));
        // карточки с подзаголовками, строки не налезают друг на друга и не выходят из карточек
        assert!(lay.heads.len() >= 5);
        for w in lay.rows.windows(2) {
            assert!(w[1].y >= w[0].y + w[0].h - 0.01);
        }
        for r in &lay.rows {
            assert!(lay.groups.iter().any(|&(a, b)| r.y >= a - 0.01 && r.y + r.h <= b + 0.01), "строка вне карточки: {}", r.label);
        }

        // переключатель: и сам контрол, и подпись строки
        let r = row(Id::MagOn);
        let (x, y) = center(ctl_rect(r, &bw));
        assert_eq!(hit_test(&lay, x, y, 0.0, &bw, None, false), Some(Hit::Ctl(Id::MagOn)));
        assert_eq!(hit_test(&lay, CL + 30.0, y, 0.0, &bw, None, false), Some(Hit::Ctl(Id::MagOn)));
        assert_eq!(r.icon, SECTION_GLYPH[SECTION_DOCK], "у строки есть значок");
        assert!(r.h >= 56.0 && r.h <= 96.0);

        // слайдер: дорожка с запасом по высоте, подпись мимо
        let r = row(Id::DockSize);
        let rc = ctl_rect(r, &bw);
        let (x, y) = center(rc);
        assert_eq!(hit_test(&lay, x, y + 8.0, 0.0, &bw, None, false), Some(Hit::Ctl(Id::DockSize)));
        assert_eq!(hit_test(&lay, CL + 30.0, y, 0.0, &bw, None, false), None);
        // Колесо работает только над видимой дорожкой с учётом прокрутки.
        let scroll = 20.0;
        assert_eq!(hit_test(&lay, x, y - scroll, scroll, &bw, None, true), Some(Hit::Ctl(Id::DockSize)));
        for (wheel_x, wheel_y) in [(CL + 30.0, y), (rc.right + VAL_W / 2.0, y), (x, y + 8.0)] {
            assert_eq!(hit_test(&lay, wheel_x, wheel_y - scroll, scroll, &bw, None, true), None);
        }
        assert_eq!(hit_test(&lay, x, VIEW_TOP - 1.0, y - VIEW_TOP + 1.0, &bw, None, true), None);
        let mut v = Values::load(&|_| None, false);
        v.set_slider_t(Id::DockSize, 0.0);
        assert_eq!(v.get(Id::DockSize), 20.0);
        v.set_slider_t(Id::DockSize, 1.0);
        assert_eq!(v.get(Id::DockSize), 80.0);

        // выпадающий список: капсула у правого края, подпись мимо
        let r = row(Id::DockMode);
        let rc = ctl_rect(r, &bw);
        assert!((rc.right - (CR - PADX)).abs() < 0.01 && (rc.bottom - rc.top - DROP_H).abs() < 0.01);
        let (x, y) = center(rc);
        assert_eq!(hit_test(&lay, x, y, 0.0, &bw, None, false), Some(Hit::Ctl(Id::DockMode)));
        assert_eq!(hit_test(&lay, rc.left - 30.0, y, 0.0, &bw, None, false), None);

        // сегменты из двух вариантов (строка ниже первого экрана: попадание с прокруткой)
        let r = row(Id::DockHideAnim);
        let rc = ctl_rect(r, &bw);
        let (_, y) = center(rc);
        let scroll = (y - 200.0).max(0.0);
        assert_eq!(hit_test(&lay, rc.left + 5.0, y - scroll, scroll, &bw, None, false), Some(Hit::Ctl(Id::DockHideAnim)));
        assert_eq!(seg_index(rc, rc.left + 5.0, 2), 0);
        assert_eq!(seg_index(rc, rc.right - 1.0, 2), 1);

        // прокрутка сдвигает попадание, раздел длинный
        let r = row(Id::DockLiquid);
        let (x, y) = center(ctl_rect(r, &bw));
        assert!(r.y + r.h > PH * 2.0, "раздел «Док» длиннее двух окон: {}", r.y + r.h);
        let sc = y - 300.0;
        assert_eq!(hit_test(&lay, x, 300.0, sc, &bw, None, false), Some(Hit::Ctl(Id::DockLiquid)));
        assert_eq!(hit_test(&lay, x, y, 0.0, &bw, None, false), None);

        // шапка, светофор, сайдбар (свой порядок)
        assert!(is_caption(400.0, 20.0));
        assert!(!is_caption(LIGHT_X0, LIGHT_Y));
        assert!(!is_caption(400.0, HEADER + 2.0));
        assert_eq!(hit_test(&lay, LIGHT_X0, LIGHT_Y, 0.0, &bw, None, false), Some(Hit::Light(0)));
        assert_eq!(hit_test(&lay, LIGHT_X0 + 2.0 * LIGHT_GAP, LIGHT_Y, 0.0, &bw, None, false), Some(Hit::Light(2)));
        let menu_row = SIDEBAR.iter().position(|&id| id == SECTION_MENUBAR).expect("menubar section");
        let (x, y) = center(side_item(menu_row));
        assert_eq!(hit_test(&lay, x, y, 0.0, &bw, None, false), Some(Hit::Side(SECTION_MENUBAR)));
        let (x, y) = center(search_rect());
        assert_eq!(hit_test(&lay, x, y, 0.0, &bw, None, false), Some(Hit::Search));
        assert_eq!(hit_test_q(&lay, search_clear_rect().left + 4.0, y, 0.0, &bw, None, false, true), Some(Hit::SearchClear));
        assert_eq!(hit_test_q(&lay, search_clear_rect().left + 4.0, y, 0.0, &bw, None, false, false), Some(Hit::Search));
        assert!(search_rect().bottom < side_item(0).top);
        assert!(SIDE_R >= 260.0 && SIDE_R <= 280.0 && ROW_H >= 56.0 && ROW_CAP_H <= 68.0);
        let (x, y) = center(side_item(side_pos(SECTION_DOCK)));
        assert_eq!(hit_test(&lay, x, y, 0.0, &bw, None, false), Some(Hit::Side(SECTION_DOCK)));
        assert!(side_item(N_SEC - 1).bottom < PH - 44.0, "сайдбар влезает над подписью версии");

        // плашка перезапуска перекрывает контент под собой
        let b = banner_rect(&bw, 190.0);
        let br = banner_button(b, &bw);
        let (x, y) = center(br);
        assert_eq!(hit_test(&lay, x, y, 0.0, &bw, Some(b), false), Some(Hit::Ctl(Id::BannerRestart)));
        assert_eq!(hit_test(&lay, b.left + 20.0, y, 0.0, &bw, Some(b), false), None);

        // кружки акцента: девять ячеек, попадание в каждую
        let lay3 = layout(SECTION_GLASS);
        let r = lay3.rows.iter().find(|r| r.ctl == Ctl::Accent(Id::Accent)).expect("акцент");
        let rc = ctl_rect(r, &bw);
        assert!(rc.left > CL + PADX + ICON_W + 100.0, "подпись «Цвет акцента» влезает слева от кружков");
        for i in 0..ACCENTS.len() {
            let (cx, cy) = accent_center(rc, i);
            assert_eq!(hit_test(&lay3, cx, cy, 0.0, &bw, None, false), Some(Hit::Ctl(Id::Accent)));
            assert_eq!(seg_index(rc, cx, ACCENTS.len()), i);
        }

        // раздел «Об AquaShell»: кнопки; «Строка меню»: четыре переключателя
        let lay2 = layout(SECTION_ABOUT);
        let r = lay2.rows.iter().find(|r| r.ctl.id() == Some(Id::Exit)).expect("выход");
        let (x, y) = center(ctl_rect(r, &bw));
        assert_eq!(hit_test(&lay2, x, y, 0.0, &bw, None, false), Some(Hit::Ctl(Id::Exit)));
        let lm = layout(SECTION_MENUBAR);
        assert_eq!(lm.rows.iter().filter(|r| matches!(r.ctl, Ctl::Toggle(_))).count(), 4);
        // все разделы: слева от контролов остаётся место под подпись
        for sec in 0..N_SEC {
            for r in &layout(sec).rows {
                let rc = ctl_rect(r, &bw);
                assert!(rc.left > CL + PADX + ICON_W + 90.0, "раздел {sec}: контрол «{}» слишком широкий", r.label);
                assert!(r.h >= ROW_H && r.icon != 0);
            }
        }
    }

    #[test]
    fn settings_new_sections_and_search() {
        let bw = default_bw();
        // порядок и номера: первые три как раньше
        assert_eq!((SECTION_NOTCH, SECTION_DOCK, SECTION_MENUBAR), (0, 1, 2));
        assert_eq!(SIDEBAR.len(), N_SEC);
        for sec in 0..N_SEC {
            assert!(SIDEBAR.contains(&sec));
            assert!(!layout(sec).rows.is_empty(), "раздел {sec} пуст");
        }
        // обои и светофоры
        let lw = layout(SECTION_WALLPAPER);
        let r = lw.rows.iter().find(|r| r.ctl == Ctl::Toggle(Id::WallpaperGuard)).expect("обои");
        assert_eq!(r.label, "Хранить мои обои");
        let ll = layout(SECTION_LIGHTS);
        assert!(ll.rows.iter().any(|r| r.ctl == Ctl::Toggle(Id::TrafficLights)));
        assert!(ll.rows.iter().any(|r| r.ctl == Ctl::Toggle(Id::TrafficLightsAll)));
        let lu = layout(SECTION_UPDATES);
        assert!(lu.rows.iter().any(|r| r.ctl.id() == Some(Id::UpdateCheckNow)) && lu.rows.iter().any(|r| r.ctl.id() == Some(Id::UpdateInstall)));
        // каждый контрол есть ровно в одном разделе, кроме служебных
        for id in ALL {
            if matches!(id, Id::BannerRestart) || id.pack_slot().is_some() {
                continue;
            }
            let n: usize = (0..N_SEC).map(|s| layout(s).rows.iter().filter(|r| r.ctl.id() == Some(id)).count()).sum();
            assert_eq!(n, 1, "{id:?} в {n} разделах");
        }
        // поиск: по названию, по пояснению, с именем раздела; пустой запрос и мусор
        let res = search("обои");
        assert!(res.rows.iter().any(|r| r.ctl == Ctl::Toggle(Id::WallpaperGuard)));
        assert_eq!(res.rows.first().map(|r| r.label.as_ref()), Some("Хранить мои обои"));
        assert!(res.heads.iter().any(|&(_, t)| t == "Обои"));
        let res = search("  ОБОИ ");
        assert!(res.rows.iter().any(|r| r.ctl == Ctl::Toggle(Id::WallpaperGuard)), "регистр и пробелы не важны");
        assert!(search("светофор").rows.len() >= 2);
        assert!(search("яяяяя").rows.is_empty());
        assert!(search("   ").rows.is_empty());
        // результаты ложатся в карточки без наложений, попадание работает как в разделе
        let res = search("размер");
        assert!(res.rows.len() >= 2);
        for w in res.rows.windows(2) {
            assert!(w[1].y >= w[0].y + w[0].h - 0.01);
        }
        for r in &res.rows {
            assert!(res.groups.iter().any(|&(a, b)| r.y >= a - 0.01 && r.y + r.h <= b + 0.01), "строка вне карточки: {}", r.label);
        }
        let r = &res.rows[0];
        let rc = ctl_rect(r, &bw);
        let (x, y) = ((rc.left + rc.right) / 2.0, (rc.top + rc.bottom) / 2.0);
        assert_eq!(hit_test(&res, x, y, 0.0, &bw, None, false), r.ctl.id().map(Hit::Ctl));
        // шаг по подписям: у каждого раздела свои
        for sec in 0..N_SEC {
            assert!(!SECTIONS[sec].is_empty() && SECTION_GLYPH[sec] != 0);
        }
    }

    #[test]
    fn settings_popup_place() {
        // выбранный пункт ложится на капсулу
        let cap = rect(500.0, 200.0, 680.0, 224.0);
        let w = 300.0;
        for sel in 0..3 {
            let rc = popup_rect(cap, 3, sel, w);
            let p = Popup { id: Id::DockHideMode, rc, n: 3, hover: None, anchor: (0.0, 0.0), closing: false };
            let mid = p.item_top(sel) + POP_ITEM_H / 2.0;
            assert!((mid - 212.0).abs() < 0.01, "пункт {sel}: {mid}");
            assert!(rc.right <= PW - 10.0 + 0.01 && rc.left >= SIDE_R + 6.0 - 0.01);
            assert_eq!(p.item_at(rc.left + 40.0, mid), Some(sel));
            assert_eq!(p.item_at(rc.left + 1.0, mid), None);
            assert_eq!(p.item_at(rc.left + 40.0, rc.top + 1.0), None);
        }
        // у самого низа и самого верха меню не вылезает за панель
        let low = popup_rect(rect(500.0, PH - 30.0, 680.0, PH - 6.0), 4, 0, w);
        assert!(low.bottom <= PH - 10.0 + 0.01);
        let high = popup_rect(rect(500.0, 20.0, 680.0, 44.0), 4, 3, w);
        assert!(high.top >= 10.0 - 0.01);
    }

    /// Скопировать задний буфер в память (BGRA premultiplied).
    fn read_back(g: &Gfx) -> Vec<u8> {
        unsafe {
            let mut td = D3D11_TEXTURE2D_DESC::default();
            g.backbuf.GetDesc(&mut td);
            let sd = D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
                ..td
            };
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

    fn hidden_window(hinst: HINSTANCE, s: f32, work: RECT) -> HWND {
        let (w, h) = win_size(s);
        let (x, y) = centered(work, w, h);
        let hwnd = unsafe { CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP, CLASS, w!("AquaShell Settings Test"), WS_POPUP, x, y, w, h, None, None, Some(hinst), None) }.expect("окно");
        assert!(!unsafe { IsWindowVisible(hwnd) }.as_bool());
        hwnd
    }

    /// Время открытия как в open_inner (окно, графика, стекло, фон снимком экрана, первый кадр),
    /// но окно не показывается. Первый проход холодный (устройство D3D и шейдеры), дальше тёплые.
    #[test]
    fn settings_open_timing() {
        let _path = temp_store("timing");
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let hinst: HINSTANCE = GetModuleHandleW(None).expect("module").into();
            assert!(register_class(hinst));
            let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let (mon, work, s) = monitor_info(hmon);
            let mut warm = Vec::new();
            for run in 0..4 {
                let t0 = Instant::now();
                let hwnd = hidden_window(hinst, s, work);
                let t_win = ms_since(t0);
                let mut t = Times::default();
                let st = St::new(hwnd, s, hmon, mon, SECTION_DOCK, Bg::Screen, false, &mut t).expect("состояние");
                // кадр как в open_inner (render + Present), но перед Present читаем буфер для проверки
                let t1 = Instant::now();
                assert!(st.render(false));
                let mut t_frame = ms_since(t1);
                let mut total = ms_since(t0);
                println!(
                    "открытие {run}: всего {total:.1} мс (окно {t_win:.1}, чтение {:.1}, графика {:.1}, стекло {:.1}, фон {:.1}, кисти и шрифты {:.1}, кадр {t_frame:.1})",
                    t.load, t.gfx, t.glass, t.bg, t.res
                );
                // первый кадр уже видимый: центр панели почти непрозрачный, без пустых кадров
                let res = st.res.as_ref().expect("ресурсы");
                let px = read_back(&res.g);
                let (cw, ch) = (res.g.w, res.g.h);
                let a = px[((ch / 2 * cw + cw / 2) * 4 + 3) as usize];
                assert!(a > 150, "первый кадр почти прозрачный: alpha {a}");
                let t2 = Instant::now();
                res.g.present();
                t_frame += ms_since(t2);
                total += ms_since(t2);
                println!("  кадр с Present {t_frame:.1} мс, итого {total:.1} мс");
                if run > 0 {
                    warm.push(total);
                }
                drop(st);
                let _ = DestroyWindow(hwnd);
            }
            let best = warm.iter().cloned().fold(f64::MAX, f64::min);
            println!("тёплое открытие: лучшее {best:.1} мс");
            // запас на загруженную машину; без кэшей было больше 500 мс
            assert!(best < 120.0, "тёплое открытие {best:.1} мс");
        }
    }

    /// Два окна одновременно на одном общем устройстве D3D (как чёлка, доки и настройки в одном потоке):
    /// оба рисуются, кадры не мешают друг другу.
    #[test]
    fn settings_two_windows_share_device() {
        let _path = temp_store("two");
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let hinst: HINSTANCE = GetModuleHandleW(None).expect("module").into();
            assert!(register_class(hinst));
            let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let (mon, work, _) = monitor_info(hmon);
            let mut t = Times::default();
            let h1 = hidden_window(hinst, 1.0, work);
            let h2 = hidden_window(hinst, 1.5, work);
            let a = St::new(h1, 1.0, hmon, mon, SECTION_NOTCH, Bg::Wallpaper, false, &mut t).expect("первое");
            let b = St::new(h2, 1.5, hmon, mon, SECTION_DOCK, Bg::Wallpaper, false, &mut t).expect("второе");
            let (ga, gb) = (&a.res.as_ref().unwrap().g, &b.res.as_ref().unwrap().g);
            assert_eq!(ga.d3d.as_raw(), gb.d3d.as_raw(), "устройство общее");
            for _ in 0..3 {
                assert!(a.render(false) && b.render(false));
                for (st, g) in [(&a, ga), (&b, gb)] {
                    let px = read_back(g);
                    let alpha = px[((g.h / 2 * g.w + g.w / 2) * 4 + 3) as usize];
                    assert!(alpha > 150, "окно {:?}: alpha {alpha}", st.section);
                }
                ga.present();
                gb.present();
            }
            drop(a);
            drop(b);
            let _ = DestroyWindow(h1);
            let _ = DestroyWindow(h2);
        }
    }

    /// Скрытое окно своего класса, своя графика, кадры всех разделов в PNG (окно не показывается).
    #[test]
    fn settings_preview_png() {
        let path = temp_store("preview");
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let hinst: HINSTANCE = GetModuleHandleW(None).expect("module").into();
            assert!(register_class(hinst));
            let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let (mon, work, _) = monitor_info(hmon);
            let s = 1.25;
            let hwnd = hidden_window(hinst, s, work);
            let mut t = Times::default();
            let mut st = St::new(hwnd, s, hmon, mon, SECTION_NOTCH, Bg::Wallpaper, false, &mut t).expect("состояние");
            let dir = env!("CARGO_MANIFEST_DIR").to_string() + "\\preview";
            let _ = std::fs::create_dir_all(&dir);
            let shot = |st: &St, name: &str| {
                assert!(st.render(false), "кадр не нарисовался");
                let res = st.res.as_ref().expect("ресурсы");
                let px = read_back(&res.g);
                let (cw, ch) = (res.g.w, res.g.h);
                let at = |x: u32, y: u32| px[((y * cw + x) * 4 + 3) as usize];
                assert!(at(cw / 2, ch / 2) > 240, "центр панели alpha {}", at(cw / 2, ch / 2));
                assert!(at(1, 1) < 8, "угол окна должен быть прозрачным");
                let top = (ch as f32 - PH * st.s * st.sc.value) / 2.0;
                let outside = (top - 4.0 * st.s).max(0.0) as u32;
                assert!(at(cw / 2, outside) < 8, "над краем стекла должно быть прозрачно");
                save_png(&px, cw, ch, &format!("{dir}\\{name}"));
            };
            fn settle(st: &mut St) {
                for sp in st.springs_mut() {
                    let t = sp.target;
                    sp.snap(t);
                }
            }
            fn goto(st: &mut St, sec: usize) {
                st.set_section(sec);
                st.sync(true);
                settle(st);
                st.sbar.snap(0.0);
            }
            settle(&mut st);

            // Чёлка: наведение на переключатель
            st.set_hover(Some(Hit::Ctl(Id::NotchClick)));
            settle(&mut st);
            shot(&st, "settings_notch.png");

            // Строка меню: строка выключена, зависимые приглушены, плашка перезапуска
            goto(&mut st, SECTION_MENUBAR);
            st.vals.set_toggle(Id::Menubar, false);
            st.sync(true);
            settle(&mut st);
            shot(&st, "settings_menubar.png");
            st.vals.set_toggle(Id::Menubar, true);

            // Док: верх, наведение на капсулу
            goto(&mut st, SECTION_DOCK);
            st.set_hover(Some(Hit::Ctl(Id::DockMode)));
            settle(&mut st);
            shot(&st, "settings_dock.png");

            // Док: середина, умное скрытие, видна полоса прокрутки
            st.vals.set_choice(Id::DockHideMode, 2);
            st.sync(true);
            let hide_y = st.row_of(Id::DockHideMode).map(|r| r.y).unwrap_or(0.0);
            let ms = st.max_scroll();
            st.scroll.snap((hide_y - 140.0).clamp(0.0, ms));
            st.set_hover(None);
            settle(&mut st);
            st.sbar.snap(1.0);
            shot(&st, "settings_dock_middle.png");

            // Док: открыто меню «Скрывать док», курсор на втором пункте
            st.sbar.snap(0.0);
            st.open_popup(Id::DockHideMode);
            st.set_hover(Some(Hit::Pop(Some(1))));
            settle(&mut st);
            shot(&st, "settings_dock_popup.png");
            st.popup = None;

            // Док: низ, режим «Выключен» приглушает всё, плашка перезапуска
            st.vals.set_choice(Id::DockMode, DOCK_OFF);
            st.sync(true);
            settle(&mut st);
            let ms = st.max_scroll();
            st.scroll.snap(ms);
            st.sbar.snap(1.0);
            shot(&st, "settings_dock_bottom.png");
            st.vals.set_choice(Id::DockMode, 0);
            st.vals.set_choice(Id::DockHideMode, 0);

            // Оформление: фиолетовый акцент красит выделение
            goto(&mut st, SECTION_GLASS);
            st.vals.set_choice(Id::Accent, 2);
            st.sync(true);
            settle(&mut st);
            shot(&st, "settings_appearance.png");
            st.vals.set_choice(Id::Accent, ACCENT_DEFAULT);
            st.sync(true);

            // Обои, светофоры, обновления
            goto(&mut st, SECTION_WALLPAPER);
            shot(&st, "settings_wallpaper.png");
            goto(&mut st, SECTION_LIGHTS);
            shot(&st, "settings_lights.png");
            goto(&mut st, SECTION_UPDATES);
            shot(&st, "settings_updates.png");

            // Поиск: «обои», поле в фокусе
            st.set_search_focus(true);
            for c in "обои".encode_utf16() {
                st.query_char(c);
            }
            settle(&mut st);
            shot(&st, "settings_search.png");
            st.query_char(27);
            for _ in 0..4 {
                st.query_char(8);
            }
            st.set_search_focus(false);

            // Об AquaShell: неактивное окно (светофор серый, выделение серое)
            goto(&mut st, SECTION_ABOUT);
            st.active = false;
            shot(&st, "settings_general_inactive.png");
            drop(st);
            let _ = DestroyWindow(hwnd);

            // Светофор крупно (x4): обычный, наведение, нажатый красный, неактивное окно
            let s4 = 4.0;
            let hwnd = hidden_window(hinst, s4, work);
            let mut st = St::new(hwnd, s4, hmon, mon, SECTION_ABOUT, Bg::Wallpaper, false, &mut t).expect("состояние x4");
            settle(&mut st);
            let (x0, y0) = (((MARGIN + 10.0) * s4) as u32, ((MARGIN + 12.0) * s4) as u32);
            let (cw_c, ch_c) = ((64.0 * s4) as u32, (28.0 * s4) as u32);
            let mut strip: Vec<u8> = Vec::new();
            for state in 0..4 {
                st.active = state != 3;
                st.lights.snap(if state == 1 || state == 2 { 1.0 } else { 0.0 });
                st.pressed = (state == 2).then_some(Hit::Light(0));
                st.hover = (state == 2).then_some(Hit::Light(0));
                assert!(st.render(false));
                let res = st.res.as_ref().expect("ресурсы");
                let px = read_back(&res.g);
                let cw = res.g.w;
                for y in y0..y0 + ch_c {
                    let a = ((y * cw + x0) * 4) as usize;
                    strip.extend_from_slice(&px[a..a + (cw_c * 4) as usize]);
                }
            }
            save_png(&strip, cw_c, ch_c * 4, &format!("{dir}\\settings_lights_x4.png"));
            drop(st);
            let _ = DestroyWindow(hwnd);
        }
        let _ = std::fs::remove_file(&path);
    }
}
