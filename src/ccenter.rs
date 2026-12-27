//! Всплывающие стеклянные панели под строкой меню: «Звук», «Центр управления», «Календарь».
//! Одно окно WS_POPUP + DirectComposition на открытую панель, состояние в thread_local, всё на UI-потоке.
//! Стекло DockGlass поверх снимка экрана (сразу) и живого захвата Backdrop (после появления) или обоев
//! в режиме «видно на скриншотах». Рисуем только пока идут пружины, есть ввод или пришёл новый фон.
//! Медленное (яркость DDC/CI и WMI, радио Wi-Fi и Bluetooth) делается в отдельных потоках.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::core::{implement, w, Result, BOOL, BSTR, GUID, PCWSTR};
use windows::Win32::Devices::Display::*;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Media::Audio::Endpoints::*;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc};
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::*;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Variant::*;
use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};
use windows::Win32::System::Wmi::*;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_numerics::{Matrix3x2, Vector2};

use crate::anim::{lerp, Spring};
use crate::dockglass::{Backdrop, DockGlass, DockParams, WM_APP_BACKDROP};
use crate::gfx::{color, rect, Gfx};
use crate::media::{Cmd, MediaState, WM_APP_MEDIA};
use crate::menu::PopupOpacity;
use crate::mixer::InlineMixer;
use crate::settings::{glass_style, GlassStyle};

/// Какую панель открыть.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Volume,
    Control,
    Calendar,
}

impl Kind {
    fn glass_style(self) -> GlassStyle {
        glass_style(match self {
            Kind::Volume => "sound",
            Kind::Control => "ccenter",
            Kind::Calendar => "calendar",
        })
    }
}

const CLASS: PCWSTR = w!("AquaShellControlCenter");
/// Внутреннее: закрыть сразу (после паники). Шлётся только своему окну.
const WM_CC_KILL: u32 = 0x8000 + 0x3F3;
/// Громкость или список устройств вывода поменялись (из потоков звука).
const WM_CC_AUDIO: u32 = 0x8000 + 0x40;
/// Пришли результаты фоновых проверок (радио, яркость).
const WM_CC_REFRESH: u32 = 0x8000 + 0x41;
const WM_MOUSELEAVE: u32 = 0x02A3;

/// запас окна вокруг панели (под пружину масштаба)
pub(crate) const MARGIN: f32 = 6.0;
pub(crate) const RADIUS: f32 = 14.0;
pub(crate) const HOVER_RESPONSE: f32 = 0.15;
/// кадров захвата фона в секунду, пока панель открыта
const BACKDROP_FPS: u32 = 30;
/// отступ панели от низа строки меню и от края монитора
const GAP: f32 = 6.0;
/// повторный open того же вида сразу после закрытия потерей фокуса: это тот же клик по значку
pub(crate) const TOGGLE_GUARD: Duration = Duration::from_millis(350);
pub(crate) const SOUND_SETTINGS_URI: &str = "ms-settings:sound";
const T_DEACTIVATE: usize = 1;
const T_MIXER_POLL: usize = 2;
const T_SURROUND: usize = 3;
/// отложенная запись громкости колонки Surround в speakers.ini (после последнего движения)
const T_SPK_FLUSH: usize = 4;
const SPK_FLUSH_MS: u32 = 250;

pub(crate) const BLUE: (f32, f32, f32) = (0.039, 0.518, 1.0);

// ---------------- раскладка (логические пиксели) ----------------

// Звук
const VW: f32 = 300.0;
const V_SL_Y: f32 = 52.0;
const V_SL_X0: f32 = 20.0;
const V_SL_X1: f32 = VW - 58.0;
const V_MUTE: (f32, f32) = (VW - 30.0, 52.0);
const V_DEV_TOP: f32 = 102.0;
const V_DEV_H: f32 = 34.0;
const MAX_DEV: usize = 12;
const MIX_ROW_H: f32 = 46.0;
const MIX_ROWS: usize = 5;
/// Меню «Колонки Surround» над громкостью программ (пока движок Surround работает): строка со
/// стрелкой, по клику под ней раскрывается список колонок, как микшер.
const N_SPK: usize = 6;
/// id каналов в status.json и speakers.ini
const SPK_IDS: [&str; N_SPK] = ["fl", "fr", "c", "lfe", "rl", "rr"];
const SPK_NAMES: [&str; N_SPK] = ["Фронт левый", "Фронт правый", "Центр", "Саб", "Тыл левый", "Тыл правый"];
const SPK_ROW_H: f32 = 30.0;
/// строка-ссылка «Колонки Surround»
const V_SPK_ROW: f32 = 32.0;
/// высота раскрытого списка колонок
const V_SPK_LIST: f32 = N_SPK as f32 * SPK_ROW_H + 4.0;
/// ключ settings.txt: список колонок раскрыт (1) или свёрнут (0, по умолчанию)
const SPK_OPEN_KEY: &str = "ccenter_speakers_open";
const SPK_SL_X0: f32 = 122.0;
const SPK_SL_X1: f32 = VW - 70.0;
const SPK_MIN: f32 = -20.0;
const SPK_MAX: f32 = 12.0;
/// после нашей записи столько ждём, пока движок перечитает speakers.ini, и его старое значение не берём
const SPK_HOLD: Duration = Duration::from_millis(2500);

// Центр управления: раскладка зависит от того, есть ли Wi-Fi и Bluetooth и сколько дисплеев (см. ctrl_layout)
const CW: f32 = 300.0;
const C_BTN_X: [f32; 3] = [208.0, 238.0, 268.0];
/// дисплеев с отдельным ползунком яркости
const MAX_DISP: usize = 4;

// Календарь
const KW: f32 = 284.0;
const K_TODAY: D2D_RECT_F = D2D_RECT_F { left: 12.0, top: 47.0, right: KW - 92.0, bottom: 75.0 };
const K_PREV: D2D_RECT_F = D2D_RECT_F { left: KW - 78.0, top: 16.0, right: KW - 48.0, bottom: 46.0 };
const K_NEXT: D2D_RECT_F = D2D_RECT_F { left: KW - 44.0, top: 16.0, right: KW - 14.0, bottom: 46.0 };
const K_HEAD_Y: f32 = 81.0;
const K_GRID_X: f32 = 16.0;
const K_GRID_Y: f32 = 105.0;
const K_CELL_W: f32 = (KW - 32.0) / 7.0;
const K_CELL_H: f32 = 32.0;
const K_DAYS: usize = 42;
const KH: f32 = K_GRID_Y + 6.0 * K_CELL_H + 10.0;

const MONTHS_NOM: [&str; 12] = ["Январь", "Февраль", "Март", "Апрель", "Май", "Июнь", "Июль", "Август", "Сентябрь", "Октябрь", "Ноябрь", "Декабрь"];
const MONTHS_GEN: [&str; 12] = ["января", "февраля", "марта", "апреля", "мая", "июня", "июля", "августа", "сентября", "октября", "ноября", "декабря"];
const WD_SHORT: [&str; 7] = ["Пн", "Вт", "Ср", "Чт", "Пт", "Сб", "Вс"];

// значки Segoe Fluent Icons / MDL2
const G_MUTE: u16 = 0xE74F;
const G_VOL: [u16; 4] = [0xE992, 0xE993, 0xE994, 0xE995];
pub(crate) const G_SPEAKER: u16 = 0xE7F5;
const G_HEADPHONE: u16 = 0xE7F6;
const G_TV: u16 = 0xE7F4;
const G_DEVICES: u16 = 0xE772;
const G_WIFI: u16 = 0xE701;
const G_BT: u16 = 0xE702;
const G_MOON: u16 = 0xE708;
const G_NIGHT: u16 = 0xE793;
const G_NOTE: u16 = 0xE8D6;
const G_PLAY: u16 = 0xE768;
const G_PAUSE: u16 = 0xE769;
const G_PREV: u16 = 0xE892;
const G_NEXT: u16 = 0xE893;
const G_LEFT: u16 = 0xE76B;
const G_RIGHT: u16 = 0xE76C;
pub(crate) const G_SETTINGS: u16 = 0xE713;
/// эквалайзер: значок микшера
pub(crate) const G_MIXER: u16 = 0xE9E9;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hit {
    Mute,
    VolSlider,
    SoundSettings,
    Wifi,
    Bluetooth,
    Focus,
    Night,
    Prev,
    Toggle,
    Next,
    MonthPrev,
    MonthNext,
    Today,
    Day(usize),
    /// Строка «Громкость программ»: раскрывает микшер.
    Mixer,
    AppVolume(usize),
    /// ползунок яркости дисплея i (по порядку в списке)
    Bright(usize),
    Device(usize),
    /// ползунок громкости колонки Surround i (окно «Звук»)
    Speaker(usize),
    /// Строка «Колонки Surround»: раскрывает список колонок.
    SpkMenu,
}

const N_HIT: usize = 15 + MAX_DISP + MAX_DEV + MIX_ROWS + K_DAYS + N_SPK;

impl Hit {
    fn idx(self) -> usize {
        match self {
            Hit::Mute => 0,
            Hit::VolSlider => 1,
            Hit::SoundSettings => 2,
            Hit::Wifi => 3,
            Hit::Bluetooth => 4,
            Hit::Focus => 5,
            Hit::Night => 6,
            Hit::Prev => 7,
            Hit::Toggle => 8,
            Hit::Next => 9,
            Hit::MonthPrev => 10,
            Hit::MonthNext => 11,
            Hit::Today => 12,
            Hit::Mixer => 13,
            Hit::Bright(i) => 14 + i.min(MAX_DISP - 1),
            Hit::Device(i) => 14 + MAX_DISP + i.min(MAX_DEV - 1),
            Hit::AppVolume(i) => 14 + MAX_DISP + MAX_DEV + i,
            Hit::Day(i) => 14 + MAX_DISP + MAX_DEV + MIX_ROWS + i,
            Hit::Speaker(i) => 14 + MAX_DISP + MAX_DEV + MIX_ROWS + K_DAYS + i.min(N_SPK - 1),
            Hit::SpkMenu => N_HIT - 1,
        }
    }

    fn is_slider(self) -> bool {
        matches!(self, Hit::VolSlider | Hit::Bright(_) | Hit::AppVolume(_) | Hit::Speaker(_))
    }
}

thread_local! {
    static STATE: RefCell<Option<St>> = const { RefCell::new(None) };
    static CLASS_OK: Cell<bool> = const { Cell::new(false) };
    /// сообщения, пришедшие, пока состояние было занято: 1 фон, 2 звук, 4 фоновые проверки, 8 медиа,
    /// 16 запись громкости колонки Surround
    static LOST: Cell<u8> = const { Cell::new(0) };
    /// режим «видно на скриншотах» (dock_visible=1): фон из обоев
    static VISIBLE: Cell<Option<bool>> = const { Cell::new(None) };
    /// раскрыт ли список «Колонки Surround» (из settings.txt, читаем один раз)
    static SPK_OPEN: Cell<Option<bool>> = const { Cell::new(None) };
    static AUDIO: RefCell<Option<AudioCtl>> = const { RefCell::new(None) };
    static AUDIO_FAIL: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// окно открытой панели (для сообщений из других потоков), 0 = нет
static PANEL_HWND: AtomicIsize = AtomicIsize::new(0);

fn post_panel(msg: u32) {
    let h = PANEL_HWND.load(Ordering::Acquire);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(h as *mut _)), msg, WPARAM(0), LPARAM(0));
        }
    }
}

// ---------------- звук: громкость и устройства вывода ----------------

/// громкость 0..1000 и mute в старшем бите
static LEVEL: AtomicU32 = AtomicU32::new(0);
static HAS_OUTPUT: AtomicBool = AtomicBool::new(false);
/// сменилось устройство по умолчанию или набор устройств: переподключиться на UI-потоке
static AUDIO_DIRTY: AtomicBool = AtomicBool::new(false);
/// то же для списка устройств в открытой панели. Отдельный флаг: AUDIO_DIRTY сбрасывает любой
/// вызов volume() (например, из полосы меню), и панель тогда не узнала бы о новых устройствах.
static DEVICES_DIRTY: AtomicBool = AtomicBool::new(false);

fn mark_audio_dirty() {
    crate::surround::invalidate_endpoint();
    crate::mixer::post_audio();
    AUDIO_DIRTY.store(true, Ordering::Release);
    DEVICES_DIRTY.store(true, Ordering::Release);
}

fn encode_level(v: f32, mute: bool) -> u32 {
    (v.clamp(0.0, 1.0) * 1000.0).round() as u32 | if mute { 1 << 31 } else { 0 }
}

fn decode_level(x: u32) -> (f32, bool) {
    ((x & 0x7fff_ffff) as f32 / 1000.0, x & (1 << 31) != 0)
}

/// Контекст наших собственных изменений громкости (SetMasterVolumeLevelScalar, SetMute, громкость
/// приложений в микшере). Уведомление с этим контекстом это эхо нашего же вызова: оно приходит
/// с задержкой и, если его применить, откатывает ползунок к старому значению.
pub(crate) const AQUA_CTX: GUID = GUID::from_u128(0x6b1f3a52_7c1e_4d8a_9a3e_a9a5c0de5e11);

/// Применять ли уведомление о громкости: своё эхо пропускаем, чужие изменения (клавиши, Параметры) берём.
fn accept_notify(ctx: &GUID) -> bool {
    *ctx != AQUA_CTX
}

#[implement(IAudioEndpointVolumeCallback)]
struct VolCb;

impl IAudioEndpointVolumeCallback_Impl for VolCb_Impl {
    fn OnNotify(&self, pnotify: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> Result<()> {
        unsafe {
            if let Some(d) = pnotify.as_ref() {
                if accept_notify(&d.guidEventContext) {
                    LEVEL.store(encode_level(d.fMasterVolume, d.bMuted.as_bool()), Ordering::Release);
                    post_panel(WM_CC_AUDIO);
                    crate::mixer::post_audio();
                }
            }
        }
        Ok(())
    }
}

/// Колесо мыши: копит дельту (обычное колесо 120 за щелчок, точные колёса и тачпады шлют мелкие
/// дельты) и отдаёт целые шаги. Смена направления или пауза больше 400 мс сбрасывают остаток.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct WheelAcc {
    acc: i32,
    last: Option<Instant>,
}

impl WheelAcc {
    pub(crate) const fn new() -> WheelAcc {
        WheelAcc { acc: 0, last: None }
    }

    /// Сколько шагов дала прокрутка: щелчок (WHEEL_DELTA = 120) = per_notch шагов.
    pub(crate) fn feed(&mut self, delta: i32, per_notch: i32, now: Instant) -> i32 {
        if delta == 0 {
            return 0;
        }
        let stale = self.last.map(|t| now.saturating_duration_since(t) > Duration::from_millis(400)).unwrap_or(true);
        if stale || (self.acc != 0 && self.acc.signum() != delta.signum()) {
            self.acc = 0;
        }
        self.last = Some(now);
        self.acc += delta * per_notch;
        let steps = self.acc / WHEEL_DELTA as i32;
        self.acc -= steps * WHEEL_DELTA as i32;
        steps
    }
}

#[implement(IMMNotificationClient)]
struct DevCb;

impl IMMNotificationClient_Impl for DevCb_Impl {
    fn OnDeviceStateChanged(&self, _id: &PCWSTR, _state: DEVICE_STATE) -> Result<()> {
        mark_audio_dirty();
        post_panel(WM_CC_AUDIO);
        Ok(())
    }
    fn OnDeviceAdded(&self, _id: &PCWSTR) -> Result<()> {
        mark_audio_dirty();
        post_panel(WM_CC_AUDIO);
        Ok(())
    }
    fn OnDeviceRemoved(&self, _id: &PCWSTR) -> Result<()> {
        mark_audio_dirty();
        post_panel(WM_CC_AUDIO);
        Ok(())
    }
    fn OnDefaultDeviceChanged(&self, flow: EDataFlow, role: ERole, _id: &PCWSTR) -> Result<()> {
        if flow == eRender && role == eConsole {
            mark_audio_dirty();
            post_panel(WM_CC_AUDIO);
        }
        Ok(())
    }
    fn OnPropertyValueChanged(&self, _id: &PCWSTR, _key: &PROPERTYKEY) -> Result<()> {
        crate::surround::invalidate_endpoint();
        post_panel(WM_CC_AUDIO);
        Ok(())
    }
}

/// Неофициальный интерфейс Windows для смены устройства по умолчанию (как в EarTrumpet, SoundSwitch).
/// Порядок методов важен: vtable объявлена целиком, вызываем только SetDefaultEndpoint.
mod policy {
    #![allow(non_snake_case)]
    use std::ffi::c_void;
    use windows::core::{BOOL, HRESULT, PCWSTR};
    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::Media::Audio::ERole;

    #[windows_core::interface("f8679f50-850a-41cf-9c72-430f290290c8")]
    pub unsafe trait IPolicyConfig: windows_core::IUnknown {
        fn GetMixFormat(&self, device: PCWSTR, format: *mut *mut c_void) -> HRESULT;
        fn GetDeviceFormat(&self, device: PCWSTR, default: BOOL, format: *mut *mut c_void) -> HRESULT;
        fn ResetDeviceFormat(&self, device: PCWSTR) -> HRESULT;
        fn SetDeviceFormat(&self, device: PCWSTR, endpoint: *const c_void, mix: *const c_void) -> HRESULT;
        fn GetProcessingPeriod(&self, device: PCWSTR, default: BOOL, default_period: *mut i64, min_period: *mut i64) -> HRESULT;
        fn SetProcessingPeriod(&self, device: PCWSTR, period: *const i64) -> HRESULT;
        fn GetShareMode(&self, device: PCWSTR, mode: *mut c_void) -> HRESULT;
        fn SetShareMode(&self, device: PCWSTR, mode: *const c_void) -> HRESULT;
        fn GetPropertyValue(&self, device: PCWSTR, fx_store: BOOL, key: *const PROPERTYKEY, value: *mut c_void) -> HRESULT;
        fn SetPropertyValue(&self, device: PCWSTR, fx_store: BOOL, key: *const PROPERTYKEY, value: *const c_void) -> HRESULT;
        fn SetDefaultEndpoint(&self, device: PCWSTR, role: ERole) -> HRESULT;
        fn SetEndpointVisibility(&self, device: PCWSTR, visible: BOOL) -> HRESULT;
    }

    /// Методы интерфейса видны только внутри этого модуля.
    pub unsafe fn set_default_endpoint(pc: &IPolicyConfig, device: PCWSTR, role: ERole) -> HRESULT {
        pc.SetDefaultEndpoint(device, role)
    }
}
use policy::IPolicyConfig;

const CLSID_POLICY_CONFIG: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

#[derive(Clone, Debug, PartialEq)]
struct Device {
    id: String,
    name: String,
    default: bool,
}

struct AudioCtl {
    en: IMMDeviceEnumerator,
    client: IMMNotificationClient,
    ep: Option<IAudioEndpointVolume>,
    cb: Option<IAudioEndpointVolumeCallback>,
    default_id: String,
}

fn pwstr_take(p: windows::core::PWSTR) -> String {
    unsafe {
        let s = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as *const c_void));
        s
    }
}

impl AudioCtl {
    fn new() -> Result<AudioCtl> {
        unsafe {
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let client: IMMNotificationClient = DevCb.into();
            en.RegisterEndpointNotificationCallback(&client)?;
            let mut a = AudioCtl { en, client, ep: None, cb: None, default_id: String::new() };
            a.connect();
            Ok(a)
        }
    }

    /// Подключиться к громкости устройства вывода по умолчанию.
    fn connect(&mut self) {
        unsafe {
            if let (Some(ep), Some(cb)) = (self.ep.take(), self.cb.take()) {
                let _ = ep.UnregisterControlChangeNotify(&cb);
            }
            let r = (|| -> Result<(IAudioEndpointVolume, IAudioEndpointVolumeCallback, String)> {
                let dev = self.en.GetDefaultAudioEndpoint(eRender, eConsole)?;
                let id = pwstr_take(dev.GetId()?);
                let ep: IAudioEndpointVolume = dev.Activate(CLSCTX_ALL, None)?;
                let cb: IAudioEndpointVolumeCallback = VolCb.into();
                ep.RegisterControlChangeNotify(&cb)?;
                Ok((ep, cb, id))
            })();
            match r {
                Ok((ep, cb, id)) => {
                    let v = ep.GetMasterVolumeLevelScalar().unwrap_or(0.0);
                    let m = ep.GetMute().map(|b| b.as_bool()).unwrap_or(false);
                    if self.default_id != id {
                        TARGET.with(|t| t.set(None));
                    }
                    LEVEL.store(encode_level(v, m), Ordering::Release);
                    HAS_OUTPUT.store(true, Ordering::Release);
                    self.ep = Some(ep);
                    self.cb = Some(cb);
                    self.default_id = id;
                }
                Err(_) => {
                    TARGET.with(|t| t.set(None));
                    HAS_OUTPUT.store(false, Ordering::Release);
                    LEVEL.store(0, Ordering::Release);
                    self.default_id.clear();
                }
            }
        }
    }

    /// Активные устройства вывода, имена из PKEY_Device_FriendlyName.
    fn devices(&self) -> Vec<Device> {
        let mut out = Vec::new();
        unsafe {
            let Ok(coll) = self.en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else { return out };
            let n = coll.GetCount().unwrap_or(0);
            for i in 0..n {
                let Ok(dev) = coll.Item(i) else { continue };
                let Ok(p) = dev.GetId() else { continue };
                let id = pwstr_take(p);
                let name = dev
                    .OpenPropertyStore(STGM_READ)
                    .ok()
                    .and_then(|store| {
                        let mut pv = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
                        let s = PropVariantToStringAlloc(&pv).ok().map(pwstr_take);
                        let _ = PropVariantClear(&mut pv);
                        s
                    })
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "Устройство вывода".to_string());
                let default = id == self.default_id;
                out.push(Device { id, name, default });
                if out.len() >= MAX_DEV {
                    break;
                }
            }
        }
        out
    }
}

impl Drop for AudioCtl {
    fn drop(&mut self) {
        unsafe {
            if let (Some(ep), Some(cb)) = (&self.ep, &self.cb) {
                let _ = ep.UnregisterControlChangeNotify(cb);
            }
            let _ = self.en.UnregisterEndpointNotificationCallback(&self.client);
        }
    }
}

/// Работа со звуком на UI-потоке. Подключается при первом вызове, переподключается после смены устройства.
fn with_audio<R>(f: impl FnOnce(&mut AudioCtl) -> R) -> Option<R> {
    AUDIO.with(|a| {
        let mut g = a.try_borrow_mut().ok()?;
        if g.is_none() {
            // без перебора в каждом кадре: после неудачи ждём 10 секунд
            if AUDIO_FAIL.with(|c| c.get()).map(|t| t.elapsed() < Duration::from_secs(10)).unwrap_or(false) {
                return None;
            }
            match AudioCtl::new() {
                Ok(c) => *g = Some(c),
                Err(e) => {
                    crate::log(&format!("ccenter: звук недоступен: {e}"));
                    AUDIO_FAIL.with(|c| c.set(Some(Instant::now())));
                    return None;
                }
            }
        }
        let ctl = g.as_mut()?;
        if AUDIO_DIRTY.swap(false, Ordering::AcqRel) {
            ctl.connect();
        }
        Some(f(ctl))
    })
}

/// Громкость устройства вывода по умолчанию 0..1 и mute (для значка в полосе).
pub fn volume() -> (f32, bool) {
    with_audio(|_| ());
    if !has_output() {
        return (0.0, false);
    }
    decode_level(LEVEL.load(Ordering::Acquire))
}

pub(crate) fn has_output() -> bool {
    HAS_OUTPUT.load(Ordering::Acquire)
}

/// Пока человек крутит или тянет, новая громкость считается от нашего последнего значения,
/// а не от того, что успело прийти из службы звука.
const HOLD: Duration = Duration::from_millis(600);

thread_local! {
    /// последнее значение, которое мы сами поставили, и когда
    static TARGET: Cell<Option<(f32, Instant)>> = const { Cell::new(None) };
    static MASTER_WHEEL: Cell<WheelAcc> = const { Cell::new(WheelAcc::new()) };
}

/// Громкость для показа и для следующего шага: во время взаимодействия наше целевое значение.
pub(crate) fn local_volume() -> (f32, bool) {
    let (v, m) = volume();
    match TARGET.with(|t| t.get()) {
        Some((t, at)) if at.elapsed() < HOLD && HAS_OUTPUT.load(Ordering::Acquire) => (t, m),
        _ => (v, m),
    }
}

pub(crate) fn set_volume(v: f32, unmute: bool) {
    let v = v.clamp(0.0, 1.0);
    let audible_change = with_audio(|a| unsafe {
        let Some(ep) = &a.ep else { return false };
        let old = LEVEL.load(Ordering::Acquire);
        let (_, muted) = decode_level(old);
        if ep.SetMasterVolumeLevelScalar(v, &AQUA_CTX).is_err() {
            return false;
        }
        let mute = muted && !(unmute && v > 0.0 && ep.SetMute(false, &AQUA_CTX).is_ok());
        let level = encode_level(v, mute);
        LEVEL.store(level, Ordering::Release);
        TARGET.with(|t| t.set(Some((v, Instant::now()))));
        !mute && v > 0.0 && old != level
    }).unwrap_or(false);
    if audible_change {
        crate::sound::volume_tick_request();
    }
}

pub(crate) fn set_mute(m: bool) {
    with_audio(|a| unsafe {
        if let Some(ep) = &a.ep {
            let _ = ep.SetMute(m, &AQUA_CTX);
            let (v, _) = decode_level(LEVEL.load(Ordering::Acquire));
            LEVEL.store(encode_level(v, m), Ordering::Release);
        }
    });
}

/// Изменить громкость на delta процентов (громче: снимает mute).
pub fn volume_nudge(delta: i32) {
    let (v, _) = local_volume();
    let nv = ((v * 100.0).round() + delta as f32).clamp(0.0, 100.0) / 100.0;
    set_volume(nv, delta > 0);
    crate::mixer::post_audio();
}

/// Колесо над значком звука или ползунком: delta из WM_MOUSEWHEEL как есть (120 за щелчок = 2%).
pub fn volume_wheel(delta: i32) {
    volume_wheel_ex(delta, false);
}

/// То же, но fine (Shift) даёт шаг 1% вместо 2%.
pub fn volume_wheel_ex(delta: i32, fine: bool) {
    let steps = MASTER_WHEEL.with(|c| {
        let mut w = c.get();
        let n = w.feed(delta, if fine { 1 } else { 2 }, Instant::now());
        c.set(w);
        n
    });
    if steps != 0 {
        volume_nudge(steps);
    }
}

fn output_devices() -> Vec<Device> {
    with_audio(|a| a.devices()).unwrap_or_default()
}

/// Сделать устройство выводом по умолчанию (консоль и мультимедиа) через IPolicyConfig.
/// Вызов идёт в службу звука (RPC), поэтому в отдельном потоке: зависшая служба не заморозит UI.
fn set_default_device(id: &str) {
    let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
    let switch = crate::surround::begin_endpoint_change();
    let spawned = std::thread::Builder::new().name("cc-default-device".into()).spawn(move || {
        unsafe {
            let init = CoInitializeEx(None, COINIT_MULTITHREADED);
            {
                let pc: Result<IPolicyConfig> = CoCreateInstance(&CLSID_POLICY_CONFIG, None, CLSCTX_ALL);
                match pc {
                    Ok(pc) => {
                        for role in [eConsole, eMultimedia] {
                            let hr = policy::set_default_endpoint(&pc, PCWSTR(wide.as_ptr()), role);
                            if hr.is_err() {
                                crate::log(&format!("ccenter: SetDefaultEndpoint {role:?}: {hr:?}"));
                            }
                        }
                    }
                    Err(e) => crate::log(&format!("ccenter: IPolicyConfig недоступен: {e}")),
                }
            }
            if init.is_ok() {
                CoUninitialize();
            }
        }
        drop(switch);
        mark_audio_dirty();
        post_panel(WM_CC_AUDIO);
    });
    if let Err(e) = spawned {
        mark_audio_dirty();
        post_panel(WM_CC_AUDIO);
        crate::log(&format!("ccenter: поток смены устройства не запустился: {e}"));
    }
}

fn device_glyph(name: &str) -> u16 {
    let n = name.to_lowercase();
    let has = |keys: &[&str]| keys.iter().any(|k| n.contains(k));
    if has(&["наушник", "headphone", "headset", "airpods", "buds", "гарнитур"]) {
        G_HEADPHONE
    } else if has(&["tv", "hdmi", "display", "monitor", "монитор", "телевизор", "digital"]) {
        G_TV
    } else if has(&["virtual", "steam", "cable", "виртуал"]) {
        G_DEVICES
    } else {
        G_SPEAKER
    }
}

pub(crate) fn volume_glyph(v: f32, muted: bool) -> u16 {
    if muted {
        G_MUTE
    } else if v < 0.01 {
        G_VOL[0]
    } else if v < 0.34 {
        G_VOL[1]
    } else if v < 0.67 {
        G_VOL[2]
    } else {
        G_VOL[3]
    }
}

// ---------------- радио: Wi-Fi и Bluetooth (только состояние) ----------------

#[allow(dead_code)]
const R_UNKNOWN: u32 = 0;
const R_NONE: u32 = 1;
const R_PRESENT: u32 = 2;
const R_OFF: u32 = 3;
const R_ON: u32 = 4;

/// состояние Wi-Fi в младшем байте, Bluetooth во втором
static RADIOS: AtomicU32 = AtomicU32::new(0);
static RADIO_BUSY: AtomicBool = AtomicBool::new(false);

fn radios() -> (u32, u32) {
    let r = RADIOS.load(Ordering::Acquire);
    (r & 0xff, (r >> 8) & 0xff)
}

/// Прочитать состояние радио (Windows.Devices.Radios). Блокирует: только в фоновом потоке или в тесте.
fn probe_radios() -> Result<(u32, u32)> {
    use windows::Devices::Radios::{Radio, RadioKind, RadioState};
    let (mut wifi, mut bt) = (R_NONE, R_NONE);
    let list = Radio::GetRadiosAsync()?.join()?;
    for i in 0..list.Size()? {
        let radio = list.GetAt(i)?;
        let state = match radio.Kind()? {
            RadioKind::WiFi => &mut wifi,
            RadioKind::Bluetooth => &mut bt,
            _ => continue,
        };
        let next = match radio.State() {
            Ok(RadioState::On) => R_ON,
            Ok(RadioState::Off | RadioState::Disabled) => R_OFF,
            _ => R_PRESENT,
        };
        *state = (*state).max(next);
    }
    Ok((wifi, bt))
}

fn start_radio_probe() {
    if RADIO_BUSY.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = std::thread::Builder::new().name("cc-radios".into()).spawn(|| {
        let result = unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.and_then(|()| {
            let result = probe_radios();
            unsafe { RoUninitialize() };
            result
        });
        match result {
            Ok((w, b)) => RADIOS.store(w | (b << 8), Ordering::Release),
            Err(e) => crate::log(&format!("ccenter: радио не прочитались: {e}")),
        }
        RADIO_BUSY.store(false, Ordering::Release);
        post_panel(WM_CC_REFRESH);
    });
    if spawned.is_err() {
        RADIO_BUSY.store(false, Ordering::Release);
    }
}

// ---------------- яркость: DDC/CI для мониторов, WMI для ноутбука, у каждого дисплея свой ползунок ----------------

const B_PROBING: u32 = 0;
const B_NONE: u32 = 1;
const B_OK: u32 = 2;

/// Дисплей с регулируемой яркостью: номер среди всех мониторов (1, 2, ...) и яркость 0..100.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Disp {
    num: u32,
    value: u32,
}

/// состояние проверки (B_*) и сколько мониторов всего (для подписей «Дисплей 1», «Дисплей 2»)
static BRIGHT: AtomicU32 = AtomicU32::new(0);
static MON_COUNT: AtomicU32 = AtomicU32::new(1);
static DISPS: Mutex<Vec<Disp>> = Mutex::new(Vec::new());
static BRIGHT_TX: Mutex<Option<Sender<BCmd>>> = Mutex::new(None);

enum BCmd {
    Probe,
    /// (индекс в списке дисплеев, яркость 0..100)
    Set(usize, u32),
}

/// (состояние, дисплеи) из последней проверки.
fn bright() -> (u32, Vec<Disp>) {
    let list = DISPS.lock().map(|g| g.clone()).unwrap_or_default();
    (BRIGHT.load(Ordering::Acquire), list)
}

/// Подпись дисплея: при одном мониторе просто «Дисплей», иначе с номером.
fn disp_label(num: u32, monitors: u32) -> String {
    if monitors <= 1 {
        "Дисплей".to_string()
    } else {
        format!("Дисплей {num}")
    }
}

fn bright_send(c: BCmd) {
    let Ok(mut g) = BRIGHT_TX.lock() else { return };
    if g.is_none() {
        let (tx, rx) = channel::<BCmd>();
        let ok = std::thread::Builder::new().name("cc-brightness".into()).spawn(move || bright_thread(rx)).is_ok();
        if !ok {
            BRIGHT.store(B_NONE, Ordering::Release);
            return;
        }
        *g = Some(tx);
    }
    if let Some(tx) = g.as_ref() {
        let _ = tx.send(c);
    }
}

struct Ddc {
    mon: PHYSICAL_MONITOR,
    min: u32,
    max: u32,
}

struct Wmi {
    svc: IWbemServices,
    path: BSTR,
}

/// Чем регулируется дисплей.
enum Target {
    /// физические мониторы одного HMONITOR (обычно один)
    Ddc(Vec<Ddc>),
    Wmi(Wmi),
}

unsafe extern "system" fn enum_mon(h: HMONITOR, _: HDC, _: *mut RECT, l: LPARAM) -> BOOL {
    let v = &mut *(l.0 as *mut Vec<HMONITOR>);
    v.push(h);
    BOOL(1)
}

/// Номер из имени устройства вида \\.\DISPLAY2 (2); без номера 0.
fn display_number(dev: &str) -> u32 {
    let tail: Vec<char> = dev.chars().rev().take_while(|c| c.is_ascii_digit()).collect();
    let digits: String = tail.into_iter().rev().collect();
    digits.parse().unwrap_or(0)
}

/// Мониторы по порядку номеров Windows (DISPLAY1, DISPLAY2, ...).
fn monitors_in_order() -> Vec<HMONITOR> {
    let mut mons: Vec<HMONITOR> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(enum_mon), LPARAM(&mut mons as *mut _ as isize));
    }
    let mut keyed: Vec<(u32, bool, i32, HMONITOR)> = mons
        .into_iter()
        .map(|h| unsafe {
            let mut mi = MONITORINFOEXW::default();
            mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            let ok = GetMonitorInfoW(h, &mut mi.monitorInfo).as_bool();
            let len = mi.szDevice.iter().position(|&c| c == 0).unwrap_or(mi.szDevice.len());
            let num = if ok { display_number(&String::from_utf16_lossy(&mi.szDevice[..len])) } else { 0 };
            let primary = ok && mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0;
            (if num == 0 { u32::MAX } else { num }, !primary, mi.monitorInfo.rcMonitor.left, h)
        })
        .collect();
    keyed.sort_by_key(|k| (k.0, k.1, k.2));
    keyed.into_iter().map(|k| k.3).collect()
}

/// Яркость одного монитора по DDC/CI: поддерживающие физические мониторы и текущая яркость 0..100.
fn probe_ddc_one(h: HMONITOR) -> (Vec<Ddc>, Option<u32>) {
    let mut found = Vec::new();
    let mut first = None;
    unsafe {
        let mut n = 0u32;
        if GetNumberOfPhysicalMonitorsFromHMONITOR(h, &mut n).is_err() || n == 0 {
            return (found, None);
        }
        let mut arr = vec![PHYSICAL_MONITOR::default(); n as usize];
        if GetPhysicalMonitorsFromHMONITOR(h, &mut arr).is_err() {
            return (found, None);
        }
        let mut unused = Vec::new();
        for pm in arr {
            let (mut mn, mut cur, mut mx) = (0u32, 0u32, 0u32);
            if GetMonitorBrightness(pm.hPhysicalMonitor, &mut mn, &mut cur, &mut mx) != 0 && mx > mn {
                if first.is_none() {
                    first = Some(((cur.clamp(mn, mx) - mn) * 100 + (mx - mn) / 2) / (mx - mn));
                }
                found.push(Ddc { mon: pm, min: mn, max: mx });
            } else {
                unused.push(pm);
            }
        }
        if !unused.is_empty() {
            let _ = DestroyPhysicalMonitors(&unused);
        }
    }
    (found, first)
}

/// Все дисплеи с регулируемой яркостью: DDC/CI у мониторов, WMI у встроенного экрана ноутбука
/// (он достаётся первому монитору без DDC/CI). Цели, их номера и яркость, число мониторов.
fn probe_displays() -> (Vec<Target>, Vec<Disp>, u32) {
    let mons = monitors_in_order();
    let total = mons.len().max(1) as u32;
    let mut wmi = wmi_connect();
    let mut targets = Vec::new();
    let mut disps = Vec::new();
    for (i, h) in mons.into_iter().enumerate() {
        if targets.len() >= MAX_DISP {
            break;
        }
        let num = i as u32 + 1;
        let (ddc, cur) = probe_ddc_one(h);
        if !ddc.is_empty() {
            targets.push(Target::Ddc(ddc));
            disps.push(Disp { num, value: cur.unwrap_or(50).min(100) });
        } else if let Some((w, c)) = wmi.take() {
            targets.push(Target::Wmi(w));
            disps.push(Disp { num, value: c.min(100) });
        }
    }
    (targets, disps, total)
}

fn free_targets(t: &mut Vec<Target>) {
    for x in t.drain(..) {
        if let Target::Ddc(d) = x {
            let arr: Vec<PHYSICAL_MONITOR> = d.iter().map(|x| x.mon).collect();
            unsafe {
                let _ = DestroyPhysicalMonitors(&arr);
            }
        }
    }
}

fn var_i4(x: i32) -> VARIANT {
    let mut v = VARIANT::default();
    unsafe {
        let a = &mut *v.Anonymous.Anonymous;
        a.vt = VT_I4;
        a.Anonymous.lVal = x;
    }
    v
}

fn var_u1(x: u8) -> VARIANT {
    let mut v = VARIANT::default();
    unsafe {
        let a = &mut *v.Anonymous.Anonymous;
        a.vt = VT_UI1;
        a.Anonymous.bVal = x;
    }
    v
}

fn wmi_first(svc: &IWbemServices, query: &str) -> Option<IWbemClassObject> {
    unsafe {
        let en = svc.ExecQuery(&BSTR::from("WQL"), &BSTR::from(query), WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY, None).ok()?;
        let mut objs = [None];
        let mut n = 0u32;
        let _ = en.Next(WBEM_INFINITE, &mut objs, &mut n);
        if n == 0 {
            return None;
        }
        objs[0].take()
    }
}

/// Яркость встроенного экрана ноутбука (WmiMonitorBrightness). На настольных ПК её обычно нет.
fn wmi_connect() -> Option<(Wmi, u32)> {
    unsafe {
        let loc: IWbemLocator = CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER).ok()?;
        let e = BSTR::new();
        let svc = loc.ConnectServer(&BSTR::from("ROOT\\WMI"), &e, &e, &e, 0, &e, None).ok()?;
        // RPC_C_AUTHN_WINNT = 10, RPC_C_AUTHZ_NONE = 0
        let _ = CoSetProxyBlanket(&svc, 10, 0, PCWSTR::null(), RPC_C_AUTHN_LEVEL_CALL, RPC_C_IMP_LEVEL_IMPERSONATE, None, EOAC_NONE);
        let obj = wmi_first(&svc, "SELECT CurrentBrightness FROM WmiMonitorBrightness WHERE Active=TRUE")?;
        let mut v = VARIANT::default();
        obj.Get(w!("CurrentBrightness"), 0, &mut v, None, None).ok()?;
        let cur = VariantToUInt32(&v).ok();
        let _ = VariantClear(&mut v);
        let cur = cur?;
        let m = wmi_first(&svc, "SELECT * FROM WmiMonitorBrightnessMethods WHERE Active=TRUE")?;
        let mut pv = VARIANT::default();
        m.Get(w!("__PATH"), 0, &mut pv, None, None).ok()?;
        let path = VariantToStringAlloc(&pv).ok().map(pwstr_take);
        let _ = VariantClear(&mut pv);
        let path = path.filter(|p| !p.is_empty())?;
        Some((Wmi { svc, path: BSTR::from(path) }, cur.min(100)))
    }
}

fn wmi_set(w: &Wmi, p: u32) -> bool {
    unsafe {
        let r = (|| -> Result<()> {
            let mut cls = None;
            w.svc.GetObject(&BSTR::from("WmiMonitorBrightnessMethods"), WBEM_FLAG_RETURN_WBEM_COMPLETE, None, Some(&mut cls), None)?;
            let cls: IWbemClassObject = cls.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
            let mut insig = None;
            cls.GetMethod(w!("WmiSetBrightness"), 0, &mut insig, std::ptr::null_mut())?;
            let insig = insig.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
            let inp = insig.SpawnInstance(0)?;
            inp.Put(w!("Timeout"), 0, &var_i4(0), 0)?;
            inp.Put(w!("Brightness"), 0, &var_u1(p.min(100) as u8), 0)?;
            w.svc.ExecMethod(&w.path, &BSTR::from("WmiSetBrightness"), WBEM_FLAG_RETURN_WBEM_COMPLETE, None, &inp, None, None)?;
            Ok(())
        })();
        r.is_ok()
    }
}

fn absorb_bcmd(c: BCmd, probe: &mut bool, sets: &mut [Option<u32>; MAX_DISP]) {
    match c {
        BCmd::Probe => *probe = true,
        BCmd::Set(i, v) => {
            if i < MAX_DISP {
                sets[i] = Some(v);
            }
        }
    }
}

fn bright_thread(rx: Receiver<BCmd>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let mut targets: Vec<Target> = Vec::new();
    let mut last_write: Option<Instant> = None;
    // Probe, пришедший во время ожидания перед записью: выполним на следующем круге, не дожидаясь recv
    let mut pending_probe = false;
    loop {
        let first = if pending_probe {
            None
        } else {
            match rx.recv() {
                Ok(c) => Some(c),
                Err(_) => break,
            }
        };
        // склеиваем очередь: для каждого дисплея важен только последний Set
        let mut probe = std::mem::take(&mut pending_probe);
        let mut sets: [Option<u32>; MAX_DISP] = [None; MAX_DISP];
        if let Some(c) = first {
            absorb_bcmd(c, &mut probe, &mut sets);
        }
        while let Ok(c) = rx.try_recv() {
            absorb_bcmd(c, &mut probe, &mut sets);
        }
        if probe {
            free_targets(&mut targets);
            let (t, disps, total) = probe_displays();
            targets = t;
            MON_COUNT.store(total, Ordering::Release);
            let state = if disps.is_empty() { B_NONE } else { B_OK };
            if let Ok(mut g) = DISPS.lock() {
                *g = disps;
            }
            BRIGHT.store(state, Ordering::Release);
            post_panel(WM_CC_REFRESH);
        }
        if sets.iter().any(|s| s.is_some()) {
            // не чаще 10 раз в секунду: ждём, а за это время могло прийти новое значение
            if let Some(t) = last_write {
                let el = t.elapsed();
                if el < Duration::from_millis(100) {
                    std::thread::sleep(Duration::from_millis(100) - el);
                }
            }
            let mut probe_later = false;
            while let Ok(c) = rx.try_recv() {
                absorb_bcmd(c, &mut probe_later, &mut sets);
            }
            pending_probe |= probe_later;
            for (i, p) in sets.iter().enumerate() {
                let Some(p) = p.map(|p| p.min(100)) else { continue };
                match targets.get(i) {
                    Some(Target::Ddc(list)) => {
                        for d in list {
                            let v = d.min + (d.max - d.min) * p / 100;
                            unsafe {
                                let _ = SetMonitorBrightness(d.mon.hPhysicalMonitor, v);
                            }
                        }
                    }
                    Some(Target::Wmi(w)) => {
                        if !wmi_set(w, p) {
                            crate::log("ccenter: WMI яркость не записалась");
                        }
                    }
                    None => {}
                }
                if let Ok(mut g) = DISPS.lock() {
                    if let Some(d) = g.get_mut(i) {
                        d.value = p;
                    }
                }
            }
            last_write = Some(Instant::now());
        }
    }
    free_targets(&mut targets);
}

// ---------------- ночной свет: блоб CloudStore bluelightreductionstate ----------------

/// Где Windows хранит состояние ночного света (значение Data, REG_BINARY).
const NL_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\CloudStore\\Store\\DefaultAccount\\Current\\default$windows.data.bluelightreduction.bluelightreductionstate\\windows.data.bluelightreduction.bluelightreductionstate");
/// заголовок блоба CloudStore
const CB_HEAD: [u8; 4] = [0x43, 0x42, 0x01, 0x00];
/// поле «включено» внутри вложенного блоба
const NL_ON_FIELD: [u8; 2] = [0x10, 0x00];

fn read_varint(b: &[u8], i: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let x = *b.get(*i)?;
        *i += 1;
        v |= ((x & 0x7f) as u64) << shift;
        if x & 0x80 == 0 {
            return Some(v);
        }
    }
    None
}

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let x = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(x);
            return;
        }
        out.push(x | 0x80);
    }
}

/// Разобранный блоб: что до отметки времени, сама отметка (секунды Unix), вложенный блоб и хвост.
/// Формат: «CB» 01 00, поля ..., 2A 06 <varint время>, 2A 2B 0E <varint длина> <вложенный «CB» блоб>, хвост.
/// Во вложенном блобе сразу после заголовка стоит 10 00, если ночной свет включён.
struct NlBlob<'a> {
    pre: &'a [u8],
    stamp: u64,
    inner: &'a [u8],
    tail: &'a [u8],
}

fn nl_parse(b: &[u8]) -> Option<NlBlob<'_>> {
    if b.len() < 16 || b[..4] != CB_HEAD {
        return None;
    }
    // отметка времени: первое поле 2A 06 после заголовка
    let ts = (4..b.len() - 1).find(|&i| b[i] == 0x2A && b[i + 1] == 0x06)?;
    let mut i = ts + 2;
    let stamp = read_varint(b, &mut i)?;
    if b.get(i..i + 3)? != [0x2A, 0x2B, 0x0E] {
        return None;
    }
    i += 3;
    let len = read_varint(b, &mut i)? as usize;
    let inner = b.get(i..i + len)?;
    if inner.len() < 4 || inner[..4] != CB_HEAD {
        return None;
    }
    Some(NlBlob { pre: &b[..ts], stamp, inner, tail: &b[i + len..] })
}

/// Включён ли ночной свет по блобу (None: формат незнакомый).
fn nl_is_on(b: &[u8]) -> Option<bool> {
    let p = nl_parse(b)?;
    Some(p.inner.get(4..6) == Some(&NL_ON_FIELD[..]))
}

/// Новый блоб с нужным состоянием. Отметка времени растёт (не меньше now_unix), иначе Windows
/// посчитает запись старой и не применит её.
fn nl_set_blob(b: &[u8], on: bool, now_unix: u64) -> Option<Vec<u8>> {
    let p = nl_parse(b)?;
    let was_on = p.inner.get(4..6) == Some(&NL_ON_FIELD[..]);
    let mut inner: Vec<u8> = Vec::with_capacity(p.inner.len() + 2);
    inner.extend_from_slice(&p.inner[..4]);
    if on {
        inner.extend_from_slice(&NL_ON_FIELD);
    }
    inner.extend_from_slice(&p.inner[if was_on { 6 } else { 4 }..]);
    let mut out = Vec::with_capacity(b.len() + 4);
    out.extend_from_slice(p.pre);
    out.extend_from_slice(&[0x2A, 0x06]);
    put_varint(&mut out, now_unix.max(p.stamp + 1));
    out.extend_from_slice(&[0x2A, 0x2B, 0x0E]);
    put_varint(&mut out, inner.len() as u64);
    out.extend_from_slice(&inner);
    out.extend_from_slice(p.tail);
    Some(out)
}

fn night_read() -> Option<Vec<u8>> {
    unsafe {
        let mut size = 0u32;
        let r = RegGetValueW(HKEY_CURRENT_USER, NL_KEY, w!("Data"), RRF_RT_REG_BINARY, None, None, Some(&mut size));
        if r.is_err() || size == 0 || size > 4096 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        let r = RegGetValueW(HKEY_CURRENT_USER, NL_KEY, w!("Data"), RRF_RT_REG_BINARY, None, Some(buf.as_mut_ptr() as *mut c_void), Some(&mut size));
        if r.is_err() {
            return None;
        }
        buf.truncate(size as usize);
        Some(buf)
    }
}

/// Состояние ночного света: Some(вкл) или None (ключа нет, формат незнакомый).
fn night_state() -> Option<bool> {
    night_read().as_deref().and_then(nl_is_on)
}

/// Переключить ночной свет записью блоба. false: не вышло (тогда откроем Параметры).
fn night_set(on: bool) -> bool {
    let Some(old) = night_read() else { return false };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let Some(new) = nl_set_blob(&old, on, now) else {
        crate::log("ccenter: блоб ночного света незнакомого формата");
        return false;
    };
    let r = unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, NL_KEY, w!("Data"), REG_BINARY.0, Some(new.as_ptr() as *const c_void), new.len() as u32) };
    if r.is_err() {
        crate::log(&format!("ccenter: ночной свет не записался: {r:?}"));
        return false;
    }
    true
}

// ---------------- фокусирование: Windows.UI.Shell.FocusSessionManager ----------------

const F_UNKNOWN: u32 = 0;
const F_UNSUPPORTED: u32 = 1;
const F_OFF: u32 = 2;
const F_ON: u32 = 3;

static FOCUS: AtomicU32 = AtomicU32::new(F_UNKNOWN);
static FOCUS_BUSY: AtomicBool = AtomicBool::new(false);
/// просьба переключить, пришедшая, пока поток ещё читал состояние: выполнит тот же поток
static FOCUS_TOGGLE: AtomicBool = AtomicBool::new(false);

fn focus_manager() -> Option<windows::UI::Shell::FocusSessionManager> {
    use windows::UI::Shell::FocusSessionManager;
    if !FocusSessionManager::IsSupported().unwrap_or(false) {
        return None;
    }
    FocusSessionManager::GetDefault().ok()
}

/// Прочитать (и при toggle переключить) фокусирование. Блокирует: только в фоновом потоке или в тесте.
fn focus_probe(toggle: bool) -> u32 {
    let Some(m) = focus_manager() else { return F_UNSUPPORTED };
    let Ok(active) = m.IsFocusActive() else { return F_UNSUPPORTED };
    if toggle {
        let r = if active { m.DeactivateFocus() } else { m.TryStartFocusSession().map(|_| ()) };
        if let Err(e) = r {
            crate::log(&format!("ccenter: фокусирование не переключилось: {e}"));
        }
        return if m.IsFocusActive().unwrap_or(active) { F_ON } else { F_OFF };
    }
    if active {
        F_ON
    } else {
        F_OFF
    }
}

fn start_focus(toggle: bool) {
    if toggle {
        FOCUS_TOGGLE.store(true, Ordering::Release);
    }
    if FOCUS_BUSY.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = std::thread::Builder::new().name("cc-focus".into()).spawn(move || {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        loop {
            let t = FOCUS_TOGGLE.swap(false, Ordering::AcqRel);
            let st = focus_probe(t);
            FOCUS.store(st, Ordering::Release);
            if !FOCUS_TOGGLE.load(Ordering::Acquire) {
                break;
            }
        }
        FOCUS_BUSY.store(false, Ordering::Release);
        post_panel(WM_CC_REFRESH);
        unsafe { CoUninitialize() };
    });
    if spawned.is_err() {
        FOCUS_BUSY.store(false, Ordering::Release);
    }
}

// ---------------- календарь ----------------

fn is_leap(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn days_in_month(y: i32, m: i32) -> i32 {
    match m {
        2 => {
            if is_leap(y) {
                29
            } else {
                28
            }
        }
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// День недели, понедельник = 0.
fn weekday_mon0(y: i32, m: i32, d: i32) -> i32 {
    const T: [i32; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    let yy = if m < 3 { y - 1 } else { y };
    let sun0 = (yy + yy / 4 - yy / 100 + yy / 400 + T[(m - 1) as usize] + d).rem_euclid(7);
    (sun0 + 6) % 7
}

/// Сетка месяца 6 x 7 с понедельника: (число, свой ли месяц).
fn month_grid(y: i32, m: i32) -> [(i32, bool); K_DAYS] {
    let first = weekday_mon0(y, m, 1);
    let dim = days_in_month(y, m);
    let (py, pm) = if m == 1 { (y - 1, 12) } else { (y, m - 1) };
    let pdim = days_in_month(py, pm);
    let mut out = [(0, false); K_DAYS];
    for (i, cell) in out.iter_mut().enumerate() {
        let d = i as i32 - first + 1;
        *cell = if d < 1 {
            (pdim + d, false)
        } else if d > dim {
            (d - dim, false)
        } else {
            (d, true)
        };
    }
    out
}

fn day_cell(i: usize) -> D2D_RECT_F {
    let col = i % 7;
    let x = K_GRID_X + col as f32 * K_CELL_W;
    let y = K_GRID_Y + (i / 7) as f32 * K_CELL_H;
    rect(x, y, K_GRID_X + (col + 1) as f32 * K_CELL_W, y + K_CELL_H)
}

fn add_month(y: i32, m: i32, delta: i32) -> (i32, i32) {
    let t = y * 12 + (m - 1) + delta;
    (t.div_euclid(12), t.rem_euclid(12) + 1)
}

/// Сегодня: (год, месяц, число).
fn today() -> (i32, i32, i32) {
    let t = unsafe { GetLocalTime() };
    (t.wYear as i32, t.wMonth as i32, t.wDay as i32)
}

// ---------------- раскладка и попадания ----------------

/// Раскладка центра управления. Плитки Wi-Fi и Bluetooth есть, только если есть адаптер;
/// у дисплея по ползунку на каждый монитор с регулируемой яркостью.
#[derive(Clone, Debug, PartialEq)]
struct CtrlLayout {
    /// общая плитка сети (если есть хоть один адаптер)
    net: Option<D2D_RECT_F>,
    wifi: Option<D2D_RECT_F>,
    bt: Option<D2D_RECT_F>,
    focus: D2D_RECT_F,
    night: D2D_RECT_F,
    disp: D2D_RECT_F,
    /// по дисплею: (верх строки подписи, дорожка ползунка x0, x1, cy)
    disp_rows: Vec<(f32, (f32, f32, f32))>,
    snd: D2D_RECT_F,
    snd_sl: (f32, f32, f32),
    mute: (f32, f32),
    mixer: D2D_RECT_F,
    media: D2D_RECT_F,
    cover: D2D_RECT_F,
    btn_y: f32,
    h: f32,
}

/// Есть ли адаптер, в том числе когда включённость радио прочитать не удалось.
fn radio_present(state: u32) -> bool {
    matches!(state, R_OFF | R_ON | R_PRESENT)
}

fn ctrl_layout(wifi: bool, bt: bool, ndisp: usize) -> CtrlLayout {
    let (net, wifi_rc, bt_rc, focus, night, top_end);
    if wifi || bt {
        let n = rect(10.0, 10.0, 138.0, 114.0);
        net = Some(n);
        if wifi && bt {
            wifi_rc = Some(rect(10.0, 10.0, 138.0, 62.0));
            bt_rc = Some(rect(10.0, 62.0, 138.0, 114.0));
        } else if wifi {
            wifi_rc = Some(n);
            bt_rc = None;
        } else {
            wifi_rc = None;
            bt_rc = Some(n);
        }
        focus = rect(146.0, 10.0, 290.0, 58.0);
        night = rect(146.0, 66.0, 290.0, 114.0);
        top_end = 114.0;
    } else {
        // адаптеров нет: фокусирование и ночной свет в один ряд на всю ширину
        net = None;
        wifi_rc = None;
        bt_rc = None;
        focus = rect(10.0, 10.0, 146.0, 62.0);
        night = rect(154.0, 10.0, 290.0, 62.0);
        top_end = 62.0;
    }
    let n = ndisp.clamp(1, MAX_DISP);
    let dt = top_end + 8.0;
    let disp = rect(10.0, dt, 290.0, dt + 62.0 + 46.0 * (n - 1) as f32);
    let disp_rows = (0..n).map(|i| (dt + 6.0 + 46.0 * i as f32, (26.0, 274.0, dt + 42.0 + 46.0 * i as f32))).collect();
    let st = disp.bottom + 8.0;
    let snd = rect(10.0, st, 290.0, st + 62.0);
    let mixer = rect(10.0, snd.bottom + 8.0, 290.0, snd.bottom + 8.0 + 34.0);
    let mt = mixer.bottom + 8.0;
    let media = rect(10.0, mt, 290.0, mt + 68.0);
    CtrlLayout {
        net,
        wifi: wifi_rc,
        bt: bt_rc,
        focus,
        night,
        disp,
        disp_rows,
        snd,
        snd_sl: (26.0, 236.0, st + 42.0),
        mute: (264.0, st + 42.0),
        mixer,
        media,
        cover: rect(22.0, mt + 12.0, 66.0, mt + 56.0),
        btn_y: mt + 34.0,
        h: media.bottom + 10.0,
    }
}

/// Раскладка по текущим данным: радио и число дисплеев.
fn ctrl_layout_for(radios: (u32, u32), ndisp: usize) -> CtrlLayout {
    ctrl_layout(radio_present(radios.0), radio_present(radios.1), ndisp)
}

/// spk: в окне «Звук» есть строка «Колонки Surround» (панель выше на V_SPK_ROW; раскрытый список
/// колонок, как и микшер, добавляется к высоте окна сверху, см. St::extra).
fn panel_size(kind: Kind, ndev: usize, lay: &CtrlLayout, spk: bool) -> (f32, f32) {
    match kind {
        Kind::Volume => {
            let rows = ndev.clamp(1, MAX_DEV) as f32;
            (VW, V_DEV_TOP + rows * V_DEV_H + 10.0 + 32.0 + 32.0 + 6.0 + v_spk_h(spk))
        }
        Kind::Control => (CW, lay.h),
        Kind::Calendar => (KW, KH),
    }
}

fn v_sep2(ndev: usize) -> f32 {
    V_DEV_TOP + ndev.clamp(1, MAX_DEV) as f32 * V_DEV_H + 5.0
}

fn v_dev_rect(i: usize) -> D2D_RECT_F {
    let y = V_DEV_TOP + i as f32 * V_DEV_H;
    rect(6.0, y, VW - 6.0, y + V_DEV_H)
}

fn v_mixer_rect(ndev: usize) -> D2D_RECT_F {
    let y = v_sep2(ndev) + 5.0;
    rect(6.0, y, VW - 6.0, y + 32.0)
}

fn v_settings_rect(ndev: usize) -> D2D_RECT_F {
    let y = v_sep2(ndev) + 5.0 + 32.0;
    rect(6.0, y, VW - 6.0, y + 32.0)
}

// Строка «Колонки Surround» стоит под разделителем v_sep2, на месте, где без неё «Громкость программ»;
// под строкой раскрывается список колонок. Всё ниже (микшер со списком, «Настройки звука») сдвинуто
// на V_SPK_ROW и на текущую высоту списка колонок (v_spk_shift).

fn v_spk_h(spk: bool) -> f32 {
    if spk { V_SPK_ROW } else { 0.0 }
}

/// Сколько места под раскрытый список колонок держать в буфере окна.
fn v_spk_list_h(spk: bool) -> f32 {
    if spk { V_SPK_LIST } else { 0.0 }
}

fn v_spk_header(ndev: usize) -> D2D_RECT_F {
    v_mixer_rect(ndev)
}

/// Строка колонки i в раскрытом списке (сам список от низа строки-ссылки, она не двигается).
fn v_spk_row(ndev: usize, i: usize) -> D2D_RECT_F {
    let y = v_spk_header(ndev).bottom + 2.0 + i as f32 * SPK_ROW_H;
    rect(6.0, y, VW - 6.0, y + SPK_ROW_H)
}

/// Сдвиг всего ниже строки «Колонки Surround»: сама строка и раскрытая часть списка (spk_ex).
fn v_spk_shift(spk: bool, spk_ex: f32) -> f32 {
    if spk { V_SPK_ROW + spk_ex } else { 0.0 }
}

/// y окна «Звук» (строка колонок, раскрытые списки) в y раскладки hit_test, где их нет. Точки на строке
/// колонок и внутри раскрытых списков сюда не доходят: их St::hit разбирает раньше.
fn v_unshift(ndev: usize, spk: bool, spk_ex: f32, mix_ex: f32, y: f32) -> f32 {
    let shift = v_spk_shift(spk, spk_ex);
    // низ строки «Громкость программ» на экране: с него начинается список программ
    let mix_list_top = v_mixer_rect(ndev).bottom + shift;
    let y = if y >= mix_list_top + mix_ex { y - mix_ex } else { y };
    if spk && y >= v_spk_header(ndev).bottom + spk_ex { y - shift } else { y }
}

/// Раскрыт ли список колонок (запоминается между открытиями окна и перезапусками).
fn spk_open_pref() -> bool {
    SPK_OPEN.with(|c| {
        if let Some(b) = c.get() {
            return b;
        }
        let b = crate::setting(SPK_OPEN_KEY).as_deref() == Some("1");
        c.set(Some(b));
        b
    })
}

fn set_spk_open_pref(open: bool) {
    SPK_OPEN.with(|c| c.set(Some(open)));
    crate::set_setting(SPK_OPEN_KEY, if open { "1" } else { "0" });
}

/// (x0, x1, cy) дорожки ползунка колонки в строке row.
fn spk_track(row: D2D_RECT_F) -> (f32, f32, f32) {
    (SPK_SL_X0, SPK_SL_X1, (row.top + row.bottom) / 2.0)
}

fn spk_to_t(db: f32) -> f32 {
    ((db - SPK_MIN) / (SPK_MAX - SPK_MIN)).clamp(0.0, 1.0)
}

/// Положение на дорожке (0..1) в целые дБ.
fn t_to_spk(t: f32) -> f32 {
    (SPK_MIN + t.clamp(0.0, 1.0) * (SPK_MAX - SPK_MIN)).round().clamp(SPK_MIN, SPK_MAX)
}

/// «+4 дБ», «0 дБ», «-3 дБ».
fn spk_text(db: f32) -> String {
    if db.abs() < 0.5 { "0 дБ".to_string() } else { format!("{db:+.0} дБ") }
}

/// Показывать ли меню колонок: только окно «Звук», плагин включён, колонки в микшере не отключены
/// и движок работает. Как секция в mixer.rs: громкость колонок можно менять и на паузе, а меню
/// не мигает вместе с высотой окна, когда трек кончился или встал на паузу.
fn speakers_wanted(kind: Kind) -> bool {
    kind == Kind::Volume && crate::plugins::enabled("surround") && crate::plugins::show_mixer() && crate::surround::active_status().is_some()
}

fn shift_y(rc: D2D_RECT_F, dy: f32) -> D2D_RECT_F {
    rect(rc.left, rc.top + dy, rc.right, rc.bottom + dy)
}

fn mixer_capacity(kind: Kind, mon: RECT, s: f32, wy: i32, wh: i32) -> usize {
    if kind == Kind::Calendar {
        return 0;
    }
    let available = (mon.bottom - wy - wh) as f32 / s - GAP;
    ((available / MIX_ROW_H) as usize).clamp(1, MIX_ROWS)
}

pub(crate) fn circle_rect(c: (f32, f32), r: f32) -> D2D_RECT_F {
    rect(c.0 - r, c.1 - r, c.0 + r, c.1 + r)
}

pub(crate) fn slider_zone(x0: f32, x1: f32, cy: f32) -> D2D_RECT_F {
    rect(x0 - 10.0, cy - 13.0, x1 + 10.0, cy + 13.0)
}

/// Зоны попадания панели (логические координаты), сверху вниз.
fn zones(kind: Kind, ndev: usize, lay: &CtrlLayout) -> Vec<(Hit, D2D_RECT_F)> {
    let mut z = Vec::new();
    match kind {
        Kind::Volume => {
            z.push((Hit::Mute, circle_rect(V_MUTE, 15.0)));
            z.push((Hit::VolSlider, slider_zone(V_SL_X0, V_SL_X1, V_SL_Y)));
            for i in 0..ndev.min(MAX_DEV) {
                z.push((Hit::Device(i), v_dev_rect(i)));
            }
            z.push((Hit::Mixer, v_mixer_rect(ndev)));
            z.push((Hit::SoundSettings, v_settings_rect(ndev)));
        }
        Kind::Control => {
            if let Some(rc) = lay.wifi {
                z.push((Hit::Wifi, rc));
            }
            if let Some(rc) = lay.bt {
                z.push((Hit::Bluetooth, rc));
            }
            z.push((Hit::Focus, lay.focus));
            z.push((Hit::Night, lay.night));
            for (i, (_, (x0, x1, cy))) in lay.disp_rows.iter().enumerate() {
                z.push((Hit::Bright(i), slider_zone(*x0, *x1, *cy)));
            }
            z.push((Hit::Mute, circle_rect(lay.mute, 15.0)));
            z.push((Hit::VolSlider, slider_zone(lay.snd_sl.0, lay.snd_sl.1, lay.snd_sl.2)));
            z.push((Hit::Mixer, lay.mixer));
            for (i, h) in [Hit::Prev, Hit::Toggle, Hit::Next].into_iter().enumerate() {
                z.push((h, rect(C_BTN_X[i] - 14.0, lay.btn_y - 16.0, C_BTN_X[i] + 14.0, lay.btn_y + 16.0)));
            }
        }
        Kind::Calendar => {
            z.reserve(K_DAYS + 3);
            z.push((Hit::Today, K_TODAY));
            z.push((Hit::MonthPrev, K_PREV));
            z.push((Hit::MonthNext, K_NEXT));
            z.extend((0..K_DAYS).map(|i| (Hit::Day(i), day_cell(i))));
        }
    }
    z
}

pub(crate) fn inside(rc: D2D_RECT_F, x: f32, y: f32) -> bool {
    x >= rc.left && x < rc.right && y >= rc.top && y < rc.bottom
}

pub(crate) fn inflate(rc: D2D_RECT_F, dx: f32, dy: f32) -> D2D_RECT_F {
    rect(rc.left - dx, rc.top - dy, rc.right + dx, rc.bottom + dy)
}

fn hit_test(kind: Kind, ndev: usize, lay: &CtrlLayout, x: f32, y: f32) -> Option<Hit> {
    zones(kind, ndev, lay).into_iter().find(|(_, rc)| inside(*rc, x, y)).map(|(h, _)| h)
}

/// (x0, x1, cy) дорожки ползунка в этой панели.
fn slider_track(kind: Kind, lay: &CtrlLayout, h: Hit) -> (f32, f32, f32) {
    match (kind, h) {
        (Kind::Volume, _) => (V_SL_X0, V_SL_X1, V_SL_Y),
        (_, Hit::Bright(i)) => lay.disp_rows.get(i).map(|r| r.1).unwrap_or(lay.snd_sl),
        _ => lay.snd_sl,
    }
}

/// Рамка окна для панели: правый край у anchor_right_x (не за краем монитора), верх под строкой меню.
/// Возвращает (левый, верхний угол окна, ширина, высота окна, якорь появления x в координатах окна).
pub(crate) fn place(anchor_right_x: i32, top_y: i32, mon: RECT, s: f32, pw: f32, ph: f32) -> (i32, i32, i32, i32, f32) {
    let m = (MARGIN * s).round() as i32;
    let pwp = (pw * s).round() as i32;
    let php = (ph * s).round() as i32;
    let edge = (GAP * s).round() as i32;
    let right = anchor_right_x.min(mon.right - edge);
    let left = (right - pwp).max(mon.left + edge);
    let top = top_y + edge;
    let (wx, wy) = (left - m, top - m);
    // появление из точки под значком (значок левее своего правого края)
    let r = RADIUS * s;
    let ax = ((anchor_right_x - wx) as f32 - 12.0 * s).clamp(m as f32 + r, (m + pwp) as f32 - r);
    (wx, wy, pwp + 2 * m, php + 2 * m, ax)
}

// ---------------- ресурсы отрисовки ----------------

pub(crate) struct Fonts {
    pub(crate) title: IDWriteTextFormat,
    pub(crate) text: IDWriteTextFormat,
    pub(crate) text_b: IDWriteTextFormat,
    pub(crate) small: IDWriteTextFormat,
    pub(crate) small_r: IDWriteTextFormat,
    pub(crate) label: IDWriteTextFormat,
    pub(crate) big: IDWriteTextFormat,
    pub(crate) cal: IDWriteTextFormat,
    pub(crate) cal_b: IDWriteTextFormat,
    pub(crate) wd: IDWriteTextFormat,
    pub(crate) icon: IDWriteTextFormat,
    pub(crate) icon_l: IDWriteTextFormat,
    pub(crate) icon_s: IDWriteTextFormat,
}

pub(crate) struct Res {
    pub(crate) g: Gfx,
    style: GlassStyle,
    pub(crate) glass: Option<DockGlass>,
    pub(crate) backdrop: Option<Backdrop>,
    pub(crate) brush: ID2D1SolidColorBrush,
    pub(crate) rim: ID2D1LinearGradientBrush,
    fade: Option<PopupOpacity>,
    pub(crate) f: Fonts,
    /// обложка трека: (поколение, кисть с картинкой 112x112)
    pub(crate) cover: Option<(u64, ID2D1BitmapBrush1, u32)>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Bg {
    /// снимок экрана до показа окна, пока нет живого кадра
    Screen,
    /// обои (режим «видно на скриншотах», тесты)
    Wallpaper,
    /// живой захват сразу (окно уже видно: пересборка)
    Live,
}

pub(crate) fn icon_family() -> PCWSTR {
    let path = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into()) + "\\Fonts\\SegoeIcons.ttf";
    if std::path::Path::new(&path).exists() {
        w!("Segoe Fluent Icons")
    } else {
        w!("Segoe MDL2 Assets")
    }
}

pub(crate) fn text_format(dw: &IDWriteFactory, family: PCWSTR, weight: DWRITE_FONT_WEIGHT, size: f32, align: DWRITE_TEXT_ALIGNMENT) -> Result<IDWriteTextFormat> {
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

pub(crate) fn window_rect(hwnd: HWND) -> RECT {
    let mut wr = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut wr);
    }
    wr
}

impl Res {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(hwnd: HWND, w: i32, h: i32, hmon: HMONITOR, mon: RECT, bg: Bg, style: GlassStyle) -> Result<Res> {
        let g = Gfx::new(hwnd, w as u32, h as u32)?;
        let fade = PopupOpacity::new(&g);
        let d = &g.d2d;
        let brush = unsafe { d.CreateSolidColorBrush(&color(1.0, 1.0, 1.0, 1.0), None)? };
        let gradient = |stops: &[D2D1_GRADIENT_STOP]| unsafe {
            let coll = d.CreateGradientStopCollection(stops, D2D1_COLOR_SPACE_SRGB, D2D1_COLOR_SPACE_SRGB, D2D1_BUFFER_PRECISION_8BPC_UNORM, D2D1_EXTEND_MODE_CLAMP, D2D1_COLOR_INTERPOLATION_MODE_STRAIGHT)?;
            let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES { startPoint: Vector2 { x: 0.0, y: 0.0 }, endPoint: Vector2 { x: 0.0, y: 1.0 } };
            d.CreateLinearGradientBrush(&props, None, &coll)
        };
        let rim = gradient(&[
            D2D1_GRADIENT_STOP { position: 0.0, color: white(0.24) },
            D2D1_GRADIENT_STOP { position: 0.5, color: white(0.07) },
            D2D1_GRADIENT_STOP { position: 1.0, color: white(0.04) },
        ])?;
        let dw = &g.dwrite;
        let text = w!("Segoe UI Variable Text");
        let disp = w!("Segoe UI Variable Display");
        let icons = icon_family();
        let lead = DWRITE_TEXT_ALIGNMENT_LEADING;
        let center = DWRITE_TEXT_ALIGNMENT_CENTER;
        let f = Fonts {
            title: text_format(dw, text, DWRITE_FONT_WEIGHT_SEMI_BOLD, 13.0, lead)?,
            text: text_format(dw, text, DWRITE_FONT_WEIGHT_NORMAL, 13.0, lead)?,
            text_b: text_format(dw, text, DWRITE_FONT_WEIGHT_SEMI_BOLD, 13.0, lead)?,
            small: text_format(dw, text, DWRITE_FONT_WEIGHT_NORMAL, 11.0, lead)?,
            small_r: text_format(dw, text, DWRITE_FONT_WEIGHT_NORMAL, 11.0, DWRITE_TEXT_ALIGNMENT_TRAILING)?,
            label: text_format(dw, text, DWRITE_FONT_WEIGHT_SEMI_BOLD, 12.0, lead)?,
            big: text_format(dw, disp, DWRITE_FONT_WEIGHT_SEMI_BOLD, 23.0, lead)?,
            cal: text_format(dw, text, DWRITE_FONT_WEIGHT_NORMAL, 13.0, center)?,
            cal_b: text_format(dw, text, DWRITE_FONT_WEIGHT_SEMI_BOLD, 13.0, center)?,
            wd: text_format(dw, text, DWRITE_FONT_WEIGHT_SEMI_BOLD, 11.0, center)?,
            icon: text_format(dw, icons, DWRITE_FONT_WEIGHT_NORMAL, 14.0, center)?,
            icon_l: text_format(dw, icons, DWRITE_FONT_WEIGHT_NORMAL, 16.0, center)?,
            icon_s: text_format(dw, icons, DWRITE_FONT_WEIGHT_NORMAL, 12.0, center)?,
        };
        let mut res = Res {
            g, style: GlassStyle::Plain, glass: None, backdrop: None,
            brush, rim, fade, f, cover: None,
        };
        // При открытии захват готовится до показа окна и отсчёта анимации.
        res.set_style(style, hwnd, hmon, mon, bg);
        Ok(res)
    }

    pub(crate) fn set_style(&mut self, style: GlassStyle, hwnd: HWND, hmon: HMONITOR, mon: RECT, bg: Bg) -> bool {
        if style == self.style {
            return false;
        }
        self.style = style;
        if style == GlassStyle::Plain {
            if let Some(backdrop) = self.backdrop.take() {
                backdrop.stop();
            }
            self.glass = None;
        } else if self.glass.is_none() {
            match DockGlass::new(&self.g) {
                Ok(gl) => {
                    let wr = window_rect(hwnd);
                    if bg != Bg::Screen || !gl.backdrop_from_screen(&self.g, wr.left, wr.top) {
                        gl.backdrop_from_wallpaper(&self.g, mon, wr);
                    }
                    self.glass = Some(gl);
                    if bg != Bg::Wallpaper {
                        match Backdrop::start(&self.g, hmon, mon, hwnd) {
                            Ok(b) => {
                                b.set_fps(BACKDROP_FPS);
                                self.backdrop = Some(b);
                            }
                            Err(e) => crate::log(&format!("панель: захват фона недоступен: {e}")),
                        }
                    }
                }
                Err(e) => crate::log(&format!("панель: стекло недоступно: {e}")),
            }
        }
        true
    }

    pub(crate) fn pull_backdrop(&mut self, hwnd: HWND) -> bool {
        let (Some(b), Some(gl)) = (&mut self.backdrop, &self.glass) else { return false };
        let wr = window_rect(hwnd);
        b.pull(&self.g, gl, wr.left, wr.top)
    }

    pub(crate) fn color(&self, c: D2D1_COLOR_F) -> &ID2D1SolidColorBrush {
        unsafe { self.brush.SetColor(&c) };
        &self.brush
    }

    pub(crate) fn fill_rr(&self, rc: D2D_RECT_F, r: f32, c: D2D1_COLOR_F) {
        let rr = D2D1_ROUNDED_RECT { rect: rc, radiusX: r, radiusY: r };
        unsafe { self.g.d2d.FillRoundedRectangle(&rr, self.color(c)) };
    }

    /// Кромка стекла: светлее сверху. lw: 1 физический пиксель в логических.
    pub(crate) fn rim_rr(&self, rc: D2D_RECT_F, r: f32, alpha: f32, lw: f32) {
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

    pub(crate) fn sheen_rr(&self, rc: D2D_RECT_F, r: f32, alpha: f32) {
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

    pub(crate) fn circle(&self, cx: f32, cy: f32, r: f32, c: D2D1_COLOR_F) {
        let e = D2D1_ELLIPSE { point: Vector2 { x: cx, y: cy }, radiusX: r, radiusY: r };
        unsafe { self.g.d2d.FillEllipse(&e, self.color(c)) };
    }

    pub(crate) fn line(&self, x0: f32, y0: f32, x1: f32, y1: f32, c: D2D1_COLOR_F, w: f32) {
        unsafe { self.g.d2d.DrawLine(Vector2 { x: x0, y: y0 }, Vector2 { x: x1, y: y1 }, self.color(c), w, None) };
    }

    pub(crate) fn text(&self, s: &str, f: &IDWriteTextFormat, rc: D2D_RECT_F, c: D2D1_COLOR_F) {
        let t: Vec<u16> = s.encode_utf16().collect();
        unsafe { self.g.d2d.DrawText(&t, f, &rc, self.color(c), D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL) };
    }

    pub(crate) fn glyph(&self, g: u16, f: &IDWriteTextFormat, rc: D2D_RECT_F, c: D2D1_COLOR_F) {
        unsafe { self.g.d2d.DrawText(&[g], f, &rc, self.color(c), D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL) };
    }

    /// Стеклянная поверхность внутри панели (плитка, строка): полупрозрачная заливка,
    /// блик сверху и светлая кромка. hv: наведение 0..1.
    pub(crate) fn glass_tile(&self, rc: D2D_RECT_F, r: f32, hv: f32, lw: f32) {
        self.fill_rr(rc, r, white(0.064 + 0.033 * hv));
        self.sheen_rr(rc, r, 0.30 + 0.36 * hv);
        self.rim_rr(rc, r, 0.54 + 0.38 * hv, lw);
    }

    pub(crate) fn highlight_rr(&self, rc: D2D_RECT_F, r: f32, hv: f32, p: f32, lw: f32) {
        if hv <= 0.003 && p <= 0.003 {
            return;
        }
        self.fill_rr(rc, r, white(0.066 * hv + 0.042 * p));
        self.sheen_rr(rc, r, 0.26 * hv);
        self.rim_rr(rc, r, 0.64 * hv + 0.15 * p, lw);
    }

    /// Обложка из состояния медиа (premultiplied BGRA). Пересоздаётся только при смене поколения.
    fn set_cover(&mut self, m: Option<&MediaState>) {
        let cov = m.and_then(|m| m.cover.as_ref()).filter(|c| c.w > 0 && c.h > 0 && c.pixels.len() >= (c.w * c.h * 4) as usize);
        let Some(c) = cov else {
            self.cover = None;
            return;
        };
        if self.cover.as_ref().map(|x| x.0) == Some(c.gen) {
            return;
        }
        let made = unsafe {
            (|| -> Result<ID2D1BitmapBrush1> {
                let props = D2D1_BITMAP_PROPERTIES1 {
                    pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                    dpiX: 96.0,
                    dpiY: 96.0,
                    bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
                    colorContext: ManuallyDrop::new(None),
                };
                let bmp = self.g.d2d.CreateBitmap(D2D_SIZE_U { width: c.w, height: c.h }, Some(c.pixels.as_ptr() as *const c_void), c.w * 4, &props)?;
                let bp = D2D1_BITMAP_BRUSH_PROPERTIES1 { extendModeX: D2D1_EXTEND_MODE_CLAMP, extendModeY: D2D1_EXTEND_MODE_CLAMP, interpolationMode: D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC };
                self.g.d2d.CreateBitmapBrush(&bmp, Some(&bp), None)
            })()
        };
        self.cover = made.ok().map(|b| (c.gen, b, c.w));
    }
}

pub(crate) fn white(a: f32) -> D2D1_COLOR_F {
    color(1.0, 1.0, 1.0, a)
}

pub(crate) fn rgb(c: (f32, f32, f32), a: f32) -> D2D1_COLOR_F {
    color(c.0, c.1, c.2, a)
}

pub(crate) fn mix(a: D2D1_COLOR_F, b: D2D1_COLOR_F, t: f32) -> D2D1_COLOR_F {
    let t = t.clamp(0.0, 1.0);
    color(lerp(a.r, b.r, t), lerp(a.g, b.g, t), lerp(a.b, b.b, t), lerp(a.a, b.a, t))
}

pub(crate) fn retune(sp: &Spring, response: f32, damping: f32, target: f32) -> Spring {
    let mut n = Spring::unit(sp.value, response, damping);
    n.velocity = sp.velocity;
    n.target = target;
    n
}

pub(crate) fn panel_frame_dt(last: Option<Instant>, now: Instant) -> f32 {
    // После покоя начинаем с текущей позиции. Длинная задержка UI не превращается в скачок.
    now.saturating_duration_since(last.unwrap_or(now)).as_secs_f32().min(0.033)
}

/// Подпись метки, пока Surround играет (плагин включён, движок отдаёт звук): «5.1» или «7.1 → 5.1».
/// None: Surround не играет.
fn surround_badge() -> Option<&'static str> {
    if !crate::plugins::enabled("surround") { return None; }
    crate::surround::active_layout()
}

/// Ширина метки Surround: под «5.1» прежние 24 px, под «7.1 → 5.1» шире.
fn badge_w(label: &str) -> f32 {
    if label.len() > 3 { 62.0 } else { 24.0 }
}

/// Синяя метка «5.1» в рамке b (у значков и подписей, когда звук идёт через Surround).
pub(crate) fn draw_badge51(res: &Res, b: D2D_RECT_F) {
    draw_badge(res, b, "5.1");
}

/// Синяя метка с подписью label в рамке b.
fn draw_badge(res: &Res, b: D2D_RECT_F, label: &str) {
    let r = (b.bottom - b.top) / 2.0;
    res.fill_rr(b, r, rgb(BLUE, 0.95));
    res.rim_rr(b, r, 0.5, 1.0);
    res.text(label, &res.f.wd, b, white(0.98));
}

pub(crate) fn pct(v: f32) -> String {
    format!("{}%", (v.clamp(0.0, 1.0) * 100.0).round() as i32)
}

/// Масштаб и прозрачность появления, размер панели и степень наведения.
pub(crate) struct PanelView {
    pub(crate) s: f32,
    /// масштаб появления (пружина)
    pub(crate) k: f32,
    pub(crate) op: f32,
    /// точка, из которой растёт панель (физические пиксели окна)
    pub(crate) anchor: (f32, f32),
    pub(crate) pw: f32,
    pub(crate) ph: f32,
    pub(crate) hover: f32,
}

impl PanelView {
    /// Логические координаты панели из клиентских (физических) пикселей окна.
    pub(crate) fn to_logical(&self, x: i32, y: i32) -> (f32, f32) {
        let k = self.k.max(0.5);
        let sk = self.s * k;
        let (ax, ay) = self.anchor;
        ((x as f32 - ax * (1.0 - k)) / sk - MARGIN, (y as f32 - ay * (1.0 - k)) / sk - MARGIN)
    }
}

/// Кадр панели: DockGlass или тёмная подложка, затем содержимое body(res, lw)
/// в логических координатах (lw: один физический пиксель). false: отрисовка сломалась.
pub(crate) fn render_panel(res: &Res, v: &PanelView, present: bool, body: impl FnOnce(&Res, f32)) -> bool {
    let s = v.s;
    let k = v.k;
    let opacity = v.op.clamp(0.0, 1.0);
    let hover = v.hover.clamp(0.0, 1.0);
    let fade = res.fade.as_ref().filter(|_| present);
    let op = if fade.is_some() { 1.0 } else { opacity };
    let sk = s * k;
    let (ax, ay) = v.anchor;
    let ox = ax * (1.0 - k) + sk * MARGIN;
    let oy = ay * (1.0 - k) + sk * MARGIN;
    res.g.clear();
    if let (Some(gl), true) = (&res.glass, op > 0.003) {
        let p = DockParams {
            view_size: [res.g.w as f32, res.g.h as f32],
            panel_center: [ox + v.pw / 2.0 * sk, oy + v.ph / 2.0 * sk],
            panel_half: [v.pw / 2.0 * sk, v.ph / 2.0 * sk],
            radius: RADIUS * sk,
            liquid: 0.82 + 0.18 * hover,
            time: 0.0,
            dpi: s,
            // Блик остаётся на кромке и меняет яркость вместе с материалом.
            mouse: [-1.0, -1.0],
            opacity: op,
            ..Default::default()
        };
        gl.draw_popup(&res.g, &p, res.style, 1.0);
    }
    let d = &res.g.d2d;
    let r = unsafe {
        d.BeginDraw();
        d.SetTransform(&Matrix3x2::identity());
        if op > 0.003 {
            d.SetTransform(&Matrix3x2 { m11: sk, m12: 0.0, m21: 0.0, m22: sk, m31: ox, m32: oy });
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
            let lw = 1.0 / sk.max(0.1);
            let panel = rect(0.0, 0.0, v.pw, v.ph);
            if res.glass.is_none() {
                res.fill_rr(panel, RADIUS, color(0.11, 0.11, 0.12, 0.96));
                res.rim_rr(panel, RADIUS, 0.5, lw);
            }
            body(res, lw);
            if layered {
                d.PopLayer();
            }
        }
        d.EndDraw(None, None)
    };
    if let Err(e) = r {
        crate::log(&format!("ccenter: EndDraw: {e}"));
        return false;
    }
    if present {
        if let Some(fade) = fade {
            if let Err(e) = fade.update(&res.g, opacity) {
                crate::log(&format!("ccenter: прозрачность окна: {e}"));
                return false;
            }
        }
        return unsafe { res.g.swap.Present(0, windows::Win32::Graphics::Dxgi::DXGI_PRESENT(0)).is_ok() };
    }
    true
}

/// Ползунок как в настройках: синяя заливка, белая ручка; при перетаскивании ручка становится линзой.
/// hv: наведение 0..1, p: нажатие 0..1.2.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_slider_raw(res: &Res, x0: f32, x1: f32, cy: f32, t: f32, hv: f32, p: f32, enabled: bool, lw: f32) {
    let am = if enabled { 1.0 } else { 0.35 };
    let t = if enabled { t.clamp(0.0, 1.0) } else { 0.0 };
    let hv = hv * am;
    let p = if enabled { p } else { 0.0 };
    let track = rect(x0, cy - 2.0, x1, cy + 2.0);
    let x = lerp(x0, x1, t);
    res.fill_rr(track, 2.0, white((0.18 + 0.05 * hv) * am));
    if x > x0 + 0.5 {
        res.fill_rr(rect(x0, track.top, x, track.bottom), 2.0, rgb(BLUE, am));
    }
    let kw = 20.0 + 10.0 * p;
    let kh = 18.0 + 4.0 * p;
    let knob = rect(x - kw / 2.0, cy - kh / 2.0, x + kw / 2.0, cy + kh / 2.0);
    let r = kh / 2.0;
    res.fill_rr(rect(knob.left - 0.5, knob.top + 0.4, knob.right + 0.5, knob.bottom + 1.6), r + 0.5, color(0.0, 0.0, 0.0, 0.20 * am));
    let pa = p.min(1.0);
    res.fill_rr(knob, r, white(lerp(0.81, 0.30, pa) * lerp(0.55, 1.0, am)));
    res.sheen_rr(knob, r, (0.26 + 0.20 * hv + 0.52 * pa) * am);
    res.rim_rr(knob, r, (0.48 + 0.22 * hv + 0.30 * pa) * am, lw);
}

/// Круглая стеклянная кнопка со значком: синяя, если включено.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_round_raw(res: &Res, c: (f32, f32), r: f32, on: f32, hv: f32, p: f32, glyph: u16, f: &IDWriteTextFormat, lw: f32, enabled: bool) {
    let r = r - 1.2 * p.min(1.0);
    let am = if enabled { 1.0 } else { 0.4 };
    let off = white((0.14 + 0.07 * hv) * am);
    let onc = rgb((BLUE.0 + 0.06 * hv, BLUE.1 + 0.06 * hv, BLUE.2), am);
    let fill = mix(off, onc, on);
    res.circle(c.0, c.1, r, fill);
    // блик сверху: кнопка тоже из стекла
    res.sheen_rr(circle_rect(c, r), r, 0.35 + 0.2 * hv);
    res.rim_rr(circle_rect(c, r), r, 0.45 * (1.0 - on.clamp(0.0, 1.0)) + 0.2, lw);
    res.glyph(glyph, f, circle_rect(c, r), white(0.95 * am));
}

/// Кнопка mute: нейтральная, при выключенном звуке (mk) светлее.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_mute_raw(res: &Res, c: (f32, f32), mk: f32, hv: f32, p: f32, glyph: u16, f: &IDWriteTextFormat, lw: f32, enabled: bool) {
    draw_round_raw(res, c, 14.0, 0.0, hv, p, glyph, f, lw, enabled);
    if mk > 0.003 {
        let r = 14.0 - 1.2 * p.min(1.0);
        res.circle(c.0, c.1, r, white(0.16 * mk));
    }
}

// ---------------- состояние окна ----------------

/// Действия вне заимствования состояния (они синхронно шлют сообщения окну или ходят в COM).
#[derive(Default)]
struct Post {
    capture: Option<bool>,
    bar_click: bool,
    destroy: bool,
    rebuild: bool,
    uri: Option<&'static str>,
    restore_fg: Option<HWND>,
    set_default: Option<String>,
    resize_height: Option<i32>,
}

struct St {
    hwnd: HWND,
    /// окно, активное до панели: вернём ему фокус при закрытии по Esc или повторному клику
    prev_fg: HWND,
    kind: Kind,
    s: f32,
    hmon: HMONITOR,
    mon: RECT,
    win_w: i32,
    win_h: i32,
    /// точка, из которой растёт панель (физические пиксели окна)
    anchor: (f32, f32),
    pw: f32,
    ph: f32,
    res: Option<Res>,
    visible_mode: bool,
    // пружины
    op: Spring,
    sc: Spring,
    glass_hover: Spring,
    hov: [Spring; N_HIT],
    press: [Spring; N_HIT],
    vol_t: Spring,
    bright_t: [Spring; MAX_DISP],
    mute_k: Spring,
    focus_k: Spring,
    night_k: Spring,
    // ввод
    mouse: Option<(i32, i32)>,
    hover: Option<Hit>,
    pressed: Option<Hit>,
    drag: Option<Hit>,
    tracking: bool,
    closing: bool,
    need_frame: bool,
    backdrop_fresh: bool,
    last_frame: Option<Instant>,
    // данные
    devices: Vec<Device>,
    vol: (f32, bool),
    has_output: bool,
    media: Option<MediaState>,
    radios: (u32, u32),
    bright: (u32, Vec<Disp>),
    mon_count: u32,
    focus: u32,
    night: Option<bool>,
    cal: (i32, i32),
    /// раскладка центра управления (для других видов не используется)
    lay: CtrlLayout,
    /// Где открыли: правый край и низ строки меню.
    open_at: (i32, i32),
    mix: InlineMixer,
    /// подпись метки Surround («5.1» или «7.1 → 5.1»), None: Surround не играет
    surround_badge: Option<&'static str>,
    mix_open: bool,
    mix_height: Spring,
    mix_capacity: usize,
    mix_scroll: usize,
    mix_wheel: WheelAcc,
    /// колесо над яркостью и календарём (общая громкость копит своё)
    wheel: WheelAcc,
    /// строка «Колонки Surround» показана (только Kind::Volume)
    spk: bool,
    /// список колонок раскрыт (как mix_open)
    spk_open: bool,
    /// высота раскрытой части списка колонок, 0..V_SPK_LIST
    spk_height: Spring,
    /// громкость колонок (целые дБ) как её видит ползунок
    spk_db: [f32; N_SPK],
    spk_t: [Spring; N_SPK],
    /// когда меняли сами: старое значение из статуса движка ползунок не перебивает
    spk_hold: [Option<Instant>; N_SPK],
    /// ещё не записано в speakers.ini
    spk_dirty: [bool; N_SPK],
    spk_generation: u64,
    spk_retries: [u8; N_SPK],
    spk_wheel: [WheelAcc; N_SPK],
    /// взяли ручку колонки не по центру: на сколько px сдвинуть курсор, чтобы значение не прыгнуло
    spk_grab: f32,
}

impl St {
    #[allow(clippy::too_many_arguments)]
    /// spk: показать строку колонок Surround (та же, что учтена в размере окна win; если список
    /// колонок запомнен раскрытым, win уже с ним, см. open).
    fn new(hwnd: HWND, kind: Kind, s: f32, hmon: HMONITOR, mon: RECT, win: (i32, i32), anchor_x: f32, visible: bool, bg: Bg, devices: Vec<Device>, radios: (u32, u32), br: (u32, Vec<Disp>), spk: bool) -> Result<St> {
        let spk = spk && kind == Kind::Volume;
        let lay = ctrl_layout_for(radios, br.1.len());
        let (pw, ph) = panel_size(kind, devices.len(), &lay, spk);
        // высота окна без раскрытых списков (win.1 может уже включать раскрытый список колонок)
        let base_h = (ph * s).round() as i32 + 2 * (MARGIN * s).round() as i32;
        let spk_px = (v_spk_list_h(spk) * s).ceil() as i32;
        let mix_capacity = mixer_capacity(kind, mon, s, window_rect(hwnd).top, base_h + spk_px);
        // Размер буфера постоянный. В анимации меняются только высота окна и видимая область списков.
        let reserve = (mix_capacity as f32 * MIX_ROW_H * s).ceil() as i32 + spk_px;
        let res = Res::new(hwnd, win.0, base_h + reserve, hmon, mon, bg, kind.glass_style())?;
        let vol = local_volume();
        let night = if kind == Kind::Control { night_state() } else { None };
        let focus = FOCUS.load(Ordering::Acquire);
        let mut bright_t = [Spring::unit(0.0, 0.16, 0.95); MAX_DISP];
        for (i, d) in br.1.iter().enumerate().take(MAX_DISP) {
            bright_t[i].snap(d.value as f32 / 100.0);
        }
        let (y, m, _) = today();
        let mut st = St {
            hwnd,
            prev_fg: HWND::default(),
            kind,
            s,
            hmon,
            mon,
            win_w: win.0,
            win_h: win.1,
            anchor: (anchor_x, MARGIN * s),
            pw,
            ph,
            res: Some(res),
            visible_mode: visible,
            op: Spring::unit(0.0, 0.25, 1.0),
            sc: Spring::unit(0.96, 0.28, 1.0),
            glass_hover: Spring::unit(0.0, HOVER_RESPONSE, 1.0),
            hov: [Spring::unit(0.0, HOVER_RESPONSE, 1.0); N_HIT],
            press: [Spring::unit(0.0, 0.14, 0.72); N_HIT],
            vol_t: Spring::unit(vol.0, 0.16, 0.95),
            bright_t,
            mute_k: Spring::unit(if vol.1 { 1.0 } else { 0.0 }, 0.22, 0.9),
            focus_k: Spring::unit(if focus == F_ON { 1.0 } else { 0.0 }, 0.22, 0.9),
            night_k: Spring::unit(if night == Some(true) { 1.0 } else { 0.0 }, 0.22, 0.9),
            mouse: None,
            hover: None,
            pressed: None,
            drag: None,
            tracking: false,
            closing: false,
            need_frame: true,
            backdrop_fresh: false,
            last_frame: None,
            devices,
            vol,
            has_output: HAS_OUTPUT.load(Ordering::Acquire),
            media: None,
            radios,
            bright: br,
            mon_count: MON_COUNT.load(Ordering::Acquire),
            focus,
            night,
            cal: (y, m),
            lay,
            open_at: (0, 0),
            mix: InlineMixer::default(),
            surround_badge: if kind != Kind::Calendar { surround_badge() } else { None },
            mix_open: false,
            mix_height: Spring::apple(0.0, 0.25, 1.0),
            mix_capacity,
            mix_scroll: 0,
            mix_wheel: WheelAcc::new(),
            wheel: WheelAcc::new(),
            spk,
            spk_open: false,
            spk_height: Spring::apple(0.0, 0.25, 1.0),
            spk_db: [0.0; N_SPK],
            spk_t: [Spring::unit(spk_to_t(0.0), 0.16, 0.95); N_SPK],
            spk_hold: [None; N_SPK],
            spk_dirty: [false; N_SPK],
            spk_generation: crate::surround::endpoint_generation(),
            spk_retries: [0; N_SPK],
            spk_wheel: [WheelAcc::new(); N_SPK],
            spk_grab: 0.0,
        };
        st.op.set(1.0);
        st.sc.set(1.0);
        if st.spk {
            st.show_spk();
        }
        if kind == Kind::Control {
            st.media = crate::media::snapshot();
            st.sync_cover();
        }
        Ok(st)
    }

    fn ndev(&self) -> usize {
        self.devices.len()
    }

    fn mix_extra(&self) -> f32 {
        self.mix_height.value.clamp(0.0, self.mix_capacity as f32 * MIX_ROW_H)
    }

    fn mix_rows(&self) -> usize {
        self.mix.len().min(self.mix_capacity)
    }

    /// Видимая высота списка колонок (0, пока он свёрнут или строки колонок нет).
    fn spk_extra(&self) -> f32 {
        if self.spk { self.spk_height.value.clamp(0.0, V_SPK_LIST) } else { 0.0 }
    }

    /// Насколько панель сейчас выше ph: раскрытые части обоих списков.
    fn extra(&self) -> f32 {
        self.spk_extra() + self.mix_extra()
    }

    fn spk_header(&self) -> D2D_RECT_F {
        v_spk_header(self.ndev())
    }

    /// Видимая часть списка колонок под строкой-ссылкой.
    fn spk_clip(&self) -> D2D_RECT_F {
        let header = self.spk_header();
        rect(header.left, header.bottom, header.right, header.bottom + self.spk_extra())
    }

    fn spk_row(&self, i: usize) -> D2D_RECT_F {
        v_spk_row(self.ndev(), i)
    }

    /// Строка колонки под точкой (только в видимой части раскрытого списка).
    fn spk_row_at(&self, x: f32, y: f32) -> Option<usize> {
        if !self.spk || !self.spk_open || !inside(self.spk_clip(), x, y) {
            return None;
        }
        (0..N_SPK).find(|&i| inside(self.spk_row(i), x, y))
    }

    /// Строка колонок появилась: громкость из статуса и запомненное раскрытие (без анимации,
    /// окно под него пересобирается сразу).
    fn show_spk(&mut self) {
        self.read_spk(true);
        self.spk_open = spk_open_pref();
        self.spk_height.snap(if self.spk_open { V_SPK_LIST } else { 0.0 });
    }

    /// Discard commands belonging to a former device (including away/back).
    fn cancel_spk_pending(&mut self) {
        self.spk_dirty = [false; N_SPK];
        self.spk_hold = [None; N_SPK];
        self.spk_retries = [0; N_SPK];
        self.spk_generation = crate::surround::endpoint_generation();
        let mut captured = false;
        if let Some(h @ Hit::Speaker(_)) = self.drag {
            self.drag = None;
            self.press[h.idx()].snap(0.0);
            captured = true;
        }
        if let Some(h @ Hit::Speaker(_)) = self.pressed {
            self.pressed = None;
            self.press[h.idx()].snap(0.0);
            captured = true;
        }
        unsafe {
            let _ = KillTimer(Some(self.hwnd), T_SPK_FLUSH);
            if captured && GetCapture() == self.hwnd { let _ = ReleaseCapture(); }
        }
        self.need_frame = true;
    }

    fn spk_generation_changed(&mut self) -> bool {
        if crate::surround::generation_current(self.spk_generation) { return false; }
        self.cancel_spk_pending();
        true
    }

    /// Перечитать громкость колонок из статуса движка. Колонку, которую сейчас тянут или только что
    /// записали, не трогаем: движок подхватывает speakers.ini с задержкой. snap: без анимации (открытие).
    fn read_spk(&mut self, snap: bool) {
        let snap = self.spk_generation_changed() || snap;
        let Some(status) = crate::surround::active_status() else { return };
        for (i, id) in SPK_IDS.iter().enumerate() {
            let Some(c) = status.channels.iter().find(|c| c.id == *id) else { continue };
            let db = if c.trim_db.is_finite() { c.trim_db.round().clamp(SPK_MIN, SPK_MAX) } else { 0.0 };
            let ours = self.spk_dirty[i]
                || self.drag == Some(Hit::Speaker(i))
                || (self.spk_hold[i].is_some_and(|t| t.elapsed() < SPK_HOLD) && (db - self.spk_db[i]).abs() > 0.05);
            if ours {
                continue;
            }
            if snap {
                self.spk_db[i] = db;
                self.spk_t[i].snap(spk_to_t(db));
            } else if (db - self.spk_db[i]).abs() > 0.01 {
                self.spk_db[i] = db;
                self.spk_t[i].set(spk_to_t(db));
                self.need_frame = true;
            }
        }
    }

    /// Громкость колонки i (целые дБ): на ползунке сразу, в speakers.ini через SPK_FLUSH_MS после
    /// последнего движения (таймер перезапускается на каждом шаге).
    fn set_spk_db(&mut self, i: usize, db: f32) {
        if i >= N_SPK || self.spk_generation_changed() || crate::surround::active_status().is_none() {
            return;
        }
        let db = db.round().clamp(SPK_MIN, SPK_MAX);
        if (db - self.spk_db[i]).abs() < 0.01 {
            return;
        }
        self.spk_db[i] = db;
        self.spk_t[i].set(spk_to_t(db));
        self.spk_hold[i] = Some(Instant::now());
        self.spk_dirty[i] = true;
        self.spk_retries[i] = 0;
        unsafe {
            SetTimer(Some(self.hwnd), T_SPK_FLUSH, SPK_FLUSH_MS, None);
        }
        self.need_frame = true;
    }

    /// Дописать накопленные громкости колонок в speakers.ini; не вышло: повтор (до 5 раз).
    fn flush_spk(&mut self) {
        if self.spk_generation_changed() { return; }
        let mut retry = false;
        for i in 0..N_SPK {
            if !self.spk_dirty[i] {
                continue;
            }
            let write = crate::surround::set_trim_current(SPK_IDS[i], self.spk_db[i], self.spk_generation);
            if write == crate::surround::TrimWrite::Stale {
                self.cancel_spk_pending();
                return;
            }
            if write == crate::surround::TrimWrite::Written {
                self.spk_dirty[i] = false;
                self.spk_hold[i] = Some(Instant::now());
            } else {
                self.spk_retries[i] += 1;
                if self.spk_retries[i] <= 5 {
                    retry = true;
                } else {
                    // сдаёмся: ползунок снова покажет то, что на самом деле у движка
                    self.spk_dirty[i] = false;
                    self.spk_hold[i] = None;
                    crate::log("ccenter: громкость колонки Surround не записалась");
                }
            }
        }
        unsafe {
            if retry {
                SetTimer(Some(self.hwnd), T_SPK_FLUSH, SPK_FLUSH_MS, None);
            } else {
                let _ = KillTimer(Some(self.hwnd), T_SPK_FLUSH);
            }
        }
    }

    /// Тик T_SURROUND: показать или спрятать меню колонок и перечитать их громкость.
    /// true: строка появилась или пропала, окно надо пересобрать под новую высоту.
    fn sync_spk(&mut self) -> bool {
        if self.kind != Kind::Volume || self.closing {
            return false;
        }
        self.spk_generation_changed();
        let want = speakers_wanted(self.kind);
        if !want && self.spk {
            self.cancel_spk_pending();
        }
        if want == self.spk {
            if self.spk {
                self.read_spk(false);
            }
            return false;
        }
        self.spk = want;
        if want {
            self.show_spk();
        }
        self.set_hover(None);
        self.need_frame = true;
        true
    }

    fn mix_header(&self) -> D2D_RECT_F {
        match self.kind {
            Kind::Volume => shift_y(v_mixer_rect(self.ndev()), v_spk_shift(self.spk, self.spk_extra())),
            Kind::Control => self.lay.mixer,
            Kind::Calendar => D2D_RECT_F::default(),
        }
    }

    fn mix_clip(&self) -> D2D_RECT_F {
        let header = self.mix_header();
        rect(header.left, header.bottom, header.right, header.bottom + self.mix_extra())
    }

    fn mix_row(&self, i: usize) -> D2D_RECT_F {
        let header = self.mix_header();
        let y = header.bottom + i as f32 * MIX_ROW_H;
        rect(header.left, y, header.right, y + MIX_ROW_H)
    }

    fn mix_track(&self, i: usize) -> (f32, f32, f32) {
        let row = self.mix_row(i);
        (row.left + 50.0, row.right - 18.0, row.top + 31.0)
    }

    fn update_mix_height(&mut self) {
        let rows = self.mix_rows().max(1).min(self.mix_capacity);
        self.mix_scroll = self.mix_scroll.min(self.mix.len().saturating_sub(rows));
        self.mix_height.set(if self.mix_open { rows as f32 * MIX_ROW_H } else { 0.0 });
    }

    fn poll_mix(&mut self) {
        if !self.mix_open || self.closing || matches!(self.drag, Some(Hit::AppVolume(_))) {
            return;
        }
        let en = with_audio(|ctl| ctl.en.clone());
        let changed = self.mix.poll(en.as_ref(), self.res.as_ref(), has_output());
        self.update_mix_height();
        if changed {
            self.refresh_hover();
            self.need_frame = true;
        }
    }

    fn sync_cover(&mut self) {
        let m = self.media.clone();
        if let Some(res) = self.res.as_mut() {
            res.set_cover(m.as_ref());
        }
    }

    /// Закрыть с анимацией и вернуть фокус окну, активному до панели.
    fn close(&mut self, post: &mut Post) {
        if !self.closing && !self.prev_fg.0.is_null() && self.prev_fg != self.hwnd {
            post.restore_fg = Some(self.prev_fg);
        }
        self.close_quiet(post);
    }

    /// Закрыть, не трогая фокус (его уже забрало другое окно или откроются Параметры).
    fn close_quiet(&mut self, post: &mut Post) {
        if self.closing {
            return;
        }
        self.closing = true;
        self.op = retune(&self.op, 0.18, 1.0, 0.0);
        self.sc = retune(&self.sc, 0.18, 1.0, 0.97);
        self.glass_hover.set(0.0);
        self.set_hover(None);
        self.drag = None;
        crate::sound::volume_tick_hold(false);
        if let Some(h) = self.pressed.take() {
            self.press[h.idx()].set(0.0);
        }
        post.capture = Some(false);
        self.need_frame = true;
    }

    fn reopen(&mut self) {
        if self.closing {
            self.closing = false;
            self.op = retune(&self.op, 0.25, 1.0, 1.0);
            self.sc = retune(&self.sc, 0.28, 1.0, 1.0);
            self.need_frame = true;
        }
    }

    fn springs(&self) -> impl Iterator<Item = &Spring> {
        [&self.op, &self.sc, &self.vol_t, &self.mute_k, &self.glass_hover, &self.focus_k, &self.night_k, &self.mix_height, &self.spk_height]
            .into_iter()
            .chain(self.bright_t.iter())
            .chain(self.spk_t.iter())
            .chain(self.hov.iter())
            .chain(self.press.iter())
    }

    fn springs_mut(&mut self) -> impl Iterator<Item = &mut Spring> {
        [&mut self.op, &mut self.sc, &mut self.vol_t, &mut self.mute_k, &mut self.glass_hover, &mut self.focus_k, &mut self.night_k, &mut self.mix_height, &mut self.spk_height]
            .into_iter()
            .chain(self.bright_t.iter_mut())
            .chain(self.spk_t.iter_mut())
            .chain(self.hov.iter_mut())
            .chain(self.press.iter_mut())
    }

    fn wants_frames(&self) -> bool {
        self.need_frame || self.backdrop_fresh || self.animating()
    }

    fn animating(&self) -> bool {
        self.closing || self.springs().any(|s| !s.settled()) || (self.mix_open && self.mix.wants_frames())
    }

    /// Логические координаты панели из клиентских (физических) пикселей окна.
    fn to_logical(&self, x: i32, y: i32) -> (f32, f32) {
        self.view().to_logical(x, y)
    }

    fn inside_panel(&self, x: f32, y: f32) -> bool {
        x >= 0.0 && y >= 0.0 && x < self.pw && y < self.ph + self.extra()
    }

    fn hit(&self, x: f32, y: f32) -> Option<Hit> {
        if self.spk {
            if inside(self.spk_header(), x, y) {
                return Some(Hit::SpkMenu);
            }
            // список колонок: только ползунки (по подписи и значению клик ничего не делает)
            if inside(self.spk_clip(), x, y) {
                return if self.spk_open {
                    (0..N_SPK).find_map(|i| {
                        let (x0, x1, cy) = spk_track(self.spk_row(i));
                        inside(slider_zone(x0, x1, cy), x, y).then_some(Hit::Speaker(i))
                    })
                } else {
                    None
                };
            }
        }
        let list = self.mix_clip();
        if inside(list, x, y) {
            return if self.mix_open {
                (0..self.mix_rows()).find_map(|i| {
                    let (x0, x1, cy) = self.mix_track(i);
                    inside(slider_zone(x0, x1, cy), x, y).then_some(Hit::AppVolume(i))
                })
            } else {
                None
            };
        }
        // ниже строки колонок и раскрытых списков зоны те же, что без них, только сдвинуты
        let y = if self.kind == Kind::Volume { v_unshift(self.ndev(), self.spk, self.spk_extra(), self.mix_extra(), y) } else if y >= list.bottom { y - self.mix_extra() } else { y };
        let h = hit_test(self.kind, self.ndev(), &self.lay, x, y)?;
        // без устройства вывода и без поддержки яркости ползунки неактивны
        match h {
            Hit::Bright(i) if self.bright.0 != B_OK || i >= self.bright.1.len() => None,
            Hit::VolSlider | Hit::Mute if !self.has_output => None,
            _ => Some(h),
        }
    }

    fn set_hover(&mut self, h: Option<Hit>) {
        if h == self.hover {
            return;
        }
        self.hover = h;
        for (i, sp) in self.hov.iter_mut().enumerate() {
            sp.set(if h.map(|x| x.idx()) == Some(i) { 1.0 } else { 0.0 });
        }
        self.need_frame = true;
    }

    fn refresh_hover(&mut self) {
        if self.drag.is_none() && !self.closing {
            let pt = self.mouse.map(|(x, y)| self.to_logical(x, y));
            let hovered = pt.is_some_and(|(x, y)| self.inside_panel(x, y));
            self.glass_hover.set(if hovered { 1.0 } else { 0.0 });
            let h = pt.and_then(|(x, y)| self.hit(x, y));
            self.set_hover(h);
        }
    }

    fn drag_to(&mut self, h: Hit, x: f32) {
        let (x0, x1, _) = match h {
            Hit::AppVolume(i) => self.mix_track(i),
            Hit::Speaker(i) => spk_track(self.spk_row(i)),
            _ => slider_track(self.kind, &self.lay, h),
        };
        let x = if matches!(h, Hit::Speaker(_)) { x + self.spk_grab } else { x };
        let t = ((x - x0) / (x1 - x0)).clamp(0.0, 1.0);
        match h {
            Hit::VolSlider => {
                // «тук» играет после отпускания ползунка
                if self.drag == Some(h) {
                    crate::sound::volume_tick_hold(true);
                }
                set_volume(t, true);
                self.vol = local_volume();
                self.vol_t.set(self.vol.0);
                crate::mixer::post_audio();
                self.mute_k.set(if self.vol.1 { 1.0 } else { 0.0 });
            }
            Hit::Bright(i) => {
                let p = (t * 100.0).round() as u32;
                if let Some(d) = self.bright.1.get_mut(i) {
                    if d.value != p {
                        d.value = p;
                        bright_send(BCmd::Set(i, p));
                    }
                    self.bright_t[i.min(MAX_DISP - 1)].set(t);
                }
            }
            Hit::AppVolume(i) => self.mix.set_volume(self.mix_scroll + i, t),
            Hit::Speaker(i) => self.set_spk_db(i, t_to_spk(t)),
            _ => {}
        }
        self.need_frame = true;
    }

    fn page(&mut self, delta: i32) {
        self.cal = add_month(self.cal.0, self.cal.1, delta);
        self.need_frame = true;
    }

    fn activate(&mut self, h: Hit, post: &mut Post) {
        match h {
            Hit::Mute => {
                let m = !self.vol.1;
                set_mute(m);
                self.vol = local_volume();
                self.mute_k.set(if self.vol.1 { 1.0 } else { 0.0 });
                crate::mixer::post_audio();
            }
            Hit::Mixer => {
                self.mix_open = !self.mix_open;
                unsafe {
                    if self.mix_open {
                        SetTimer(Some(self.hwnd), T_MIXER_POLL, 1000, None);
                    } else {
                        let _ = KillTimer(Some(self.hwnd), T_MIXER_POLL);
                    }
                }
                if self.mix_open {
                    self.poll_mix();
                } else {
                    if matches!(self.drag, Some(Hit::AppVolume(_))) {
                        self.end_drag();
                        post.capture = Some(false);
                    }
                    self.mix_height.set(0.0);
                }
            }
            Hit::SpkMenu => {
                self.spk_open = !self.spk_open;
                set_spk_open_pref(self.spk_open);
                if !self.spk_open && matches!(self.drag, Some(Hit::Speaker(_))) {
                    self.end_drag();
                    post.capture = Some(false);
                }
                self.spk_height.set(if self.spk_open { V_SPK_LIST } else { 0.0 });
            }
            Hit::Device(i) => {
                if let Some(d) = self.devices.get(i) {
                    if !d.default {
                        post.set_default = Some(d.id.clone());
                        self.cancel_spk_pending();
                        // Wait for the real eConsole notification/refresh; no optimistic checkmark.
                        if self.spk {
                            self.spk = false;
                            post.rebuild = true;
                        }
                    }
                }
            }
            Hit::SoundSettings => {
                post.uri = Some(SOUND_SETTINGS_URI);
                self.close_quiet(post);
            }
            Hit::Wifi => {
                post.uri = Some("ms-settings:network-wifi");
                self.close_quiet(post);
            }
            Hit::Bluetooth => {
                post.uri = Some("ms-settings:bluetooth");
                self.close_quiet(post);
            }
            Hit::Focus => {
                if self.focus == F_UNSUPPORTED {
                    post.uri = Some("ms-settings:quiethours");
                    self.close_quiet(post);
                } else {
                    // переключаем сразу на вид, настоящее состояние придёт из потока
                    self.focus = if self.focus == F_ON { F_OFF } else { F_ON };
                    self.focus_k.set(if self.focus == F_ON { 1.0 } else { 0.0 });
                    start_focus(true);
                }
            }
            Hit::Night => match self.night {
                Some(on) if night_set(!on) => {
                    self.night = night_state().or(Some(!on));
                    self.night_k.set(if self.night == Some(true) { 1.0 } else { 0.0 });
                }
                _ => {
                    post.uri = Some("ms-settings:nightlight");
                    self.close_quiet(post);
                }
            },
            Hit::Prev | Hit::Next | Hit::Toggle => {
                let cmd = match h { Hit::Prev => Cmd::Prev, Hit::Next => Cmd::Next, _ => Cmd::Toggle };
                crate::media::command(self.media.as_ref().and_then(|m| m.session.as_ref()), cmd);
            }
            Hit::MonthPrev => self.page(-1),
            Hit::MonthNext => self.page(1),
            Hit::Today => {
                let (y, m, _) = today();
                self.cal = (y, m);
                self.wheel = WheelAcc::new();
            }
            Hit::VolSlider | Hit::Bright(_) | Hit::AppVolume(_) | Hit::Speaker(_) | Hit::Day(_) => {}
        }
        self.need_frame = true;
    }

    fn end_drag(&mut self) {
        if let Some(h) = self.drag.take() {
            self.press[h.idx()].set(0.0);
            if h == Hit::VolSlider {
                crate::sound::volume_tick_hold(false);
            }
            // отпустили колонку: пишем сразу, не дожидаясь таймера
            if matches!(h, Hit::Speaker(_)) {
                self.flush_spk();
            }
            self.need_frame = true;
        }
    }

    /// Перечитать звук после уведомления. true: число устройств поменялось (нужна пересборка окна).
    fn refresh_audio(&mut self) -> bool {
        // список устройств перечитываем только после смены устройств, а не на каждый шаг громкости
        let devices_changed = DEVICES_DIRTY.swap(false, Ordering::AcqRel);
        // во время прокрутки и перетаскивания здесь наше целевое значение, а не запоздавшее из службы
        self.vol = local_volume();
        self.has_output = HAS_OUTPUT.load(Ordering::Acquire);
        if self.drag != Some(Hit::VolSlider) {
            self.vol_t.set(self.vol.0);
        }
        self.mute_k.set(if self.vol.1 { 1.0 } else { 0.0 });
        self.need_frame = true;
        if self.kind == Kind::Volume && (devices_changed || self.devices.is_empty()) {
            let list = output_devices();
            let resize = list.len().clamp(1, MAX_DEV) != self.devices.len().clamp(1, MAX_DEV);
            self.devices = list;
            return resize;
        }
        false
    }

    /// Перечитать фоновые проверки (радио, яркость, фокусирование). true: раскладка центра управления
    /// поменялась (появилась или пропала плитка, другое число дисплеев) и окно надо пересобрать.
    fn refresh_bg_probes(&mut self) -> bool {
        if self.kind != Kind::Control {
            return false;
        }
        let radios = radios();
        let mon_count = MON_COUNT.load(Ordering::Acquire);
        let (bs, list) = bright();
        let f = FOCUS.load(Ordering::Acquire);
        let focus_changed = f != F_UNKNOWN && f != self.focus && !FOCUS_BUSY.load(Ordering::Acquire);
        if self.radios == radios && self.bright.0 == bs && self.bright.1 == list
            && self.mon_count == mon_count && !focus_changed
        {
            return false;
        }
        self.radios = radios;
        let was = self.bright.0;
        for (i, d) in list.iter().enumerate().take(MAX_DISP) {
            if self.drag == Some(Hit::Bright(i)) {
                continue;
            }
            let t = d.value as f32 / 100.0;
            if was != B_OK {
                self.bright_t[i].snap(t);
            } else {
                self.bright_t[i].set(t);
            }
        }
        self.bright = (bs, list);
        self.mon_count = mon_count;
        if focus_changed {
            self.focus = f;
            self.focus_k.set(if f == F_ON { 1.0 } else { 0.0 });
        }
        self.need_frame = true;
        let lay = ctrl_layout_for(self.radios, self.bright.1.len());
        if lay != self.lay {
            let resize = lay.h != self.lay.h;
            self.lay = lay;
            self.refresh_hover();
            return resize;
        }
        false
    }

    fn refresh_media(&mut self) {
        if self.kind != Kind::Control {
            return;
        }
        self.media = crate::media::snapshot();
        self.sync_cover();
        self.need_frame = true;
    }

    fn frame(&mut self, post: &mut Post) {
        let now = Instant::now();
        let redraw = std::mem::take(&mut self.need_frame) || self.animating();
        let dt = panel_frame_dt(self.last_frame, now);
        let old_scale = self.sc.value;
        let old_extra = self.extra();
        for sp in self.springs_mut() {
            sp.step(dt);
        }
        self.mix.step(dt);
        let height = ((self.ph + self.extra()) * self.s).round() as i32 + 2 * (MARGIN * self.s).round() as i32;
        if self.win_h != height {
            self.win_h = height;
            post.resize_height = Some(height);
        }
        if old_scale != self.sc.value || old_extra != self.extra() {
            self.refresh_hover();
        }
        self.last_frame = self.animating().then_some(now);
        if self.closing && (self.op.value <= 0.01 || self.op.settled()) {
            post.destroy = true;
            return;
        }
        let background = std::mem::take(&mut self.backdrop_fresh)
            && self.res.as_mut().is_some_and(|res| res.pull_backdrop(self.hwnd));
        if (std::mem::take(&mut self.need_frame) || redraw || background) && !self.render(true) {
            post.destroy = true;
        }
    }

    // ---------------- отрисовка ----------------

    /// Нарисовать кадр. present=false: только в буфер (превью в тестах). false: отрисовка сломалась.
    fn render(&self, present: bool) -> bool {
        let Some(res) = self.res.as_ref() else { return true };
        render_panel(res, &self.view(), present, |res, lw| match self.kind {
            Kind::Volume => self.draw_volume(res, lw),
            Kind::Control => self.draw_control(res, lw),
            Kind::Calendar => self.draw_calendar(res, lw),
        })
    }

    fn view(&self) -> PanelView {
        PanelView { s: self.s, k: self.sc.value, op: self.op.value, anchor: self.anchor, pw: self.pw, ph: self.ph + self.extra(), hover: self.glass_hover.value }
    }

    fn hv(&self, h: Hit) -> f32 {
        self.hov[h.idx()].value.clamp(0.0, 1.0)
    }

    fn pr(&self, h: Hit) -> f32 {
        self.press[h.idx()].value.clamp(0.0, 1.2)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_slider(&self, res: &Res, x0: f32, x1: f32, cy: f32, t: f32, h: Hit, enabled: bool, lw: f32) {
        draw_slider_raw(res, x0, x1, cy, t, self.hv(h), self.pr(h), enabled, lw);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_round(&self, res: &Res, c: (f32, f32), r: f32, on: f32, h: Option<Hit>, glyph: u16, f: &IDWriteTextFormat, lw: f32, enabled: bool) {
        let (hv, p) = h.map(|h| (self.hv(h), self.pr(h))).unwrap_or((0.0, 0.0));
        draw_round_raw(res, c, r, on, hv, p, glyph, f, lw, enabled);
    }

    /// Кнопка mute: нейтральная, при выключенном звуке светлее и со значком без звука.
    fn draw_mute(&self, res: &Res, c: (f32, f32), mk: f32, glyph: u16, f: &IDWriteTextFormat, lw: f32) {
        draw_mute_raw(res, c, mk, self.hv(Hit::Mute), self.pr(Hit::Mute), glyph, f, lw, self.has_output);
    }

    /// Стеклянная плитка; при нажатии чуть проседает. Возвращает её прямоугольник.
    fn tile(&self, res: &Res, rc: D2D_RECT_F, h: Option<Hit>, lw: f32) -> D2D_RECT_F {
        let (hv, p) = h.map(|h| (self.hv(h), self.pr(h))).unwrap_or((0.0, 0.0));
        let rc = inflate(rc, -1.4 * p.min(1.0), -1.0 * p.min(1.0));
        res.glass_tile(rc, 12.0, hv, lw);
        rc
    }

    fn toggle_highlight(&self, res: &Res, rc: D2D_RECT_F, hit: Hit, lw: f32) {
        let hover = self.hv(hit);
        let press = self.pr(hit).min(1.0);
        if hover <= 0.003 && press <= 0.003 {
            return;
        }
        let pill = inflate(rc, -4.0 - 2.0 * (1.0 - hover), -4.0 - press);
        let radius = (pill.bottom - pill.top) / 2.0;
        res.fill_rr(pill, radius, white(0.16 * hover + 0.06 * press));
        res.rim_rr(pill, radius, 0.72 * hover, lw);
    }

    fn separator(&self, res: &Res, y: f32, lw: f32) {
        res.line(14.0, y, self.pw - 14.0, y, white(0.12), lw);
    }

    /// Строка-ссылка со значком справа (микшер, настройки звука): подсветка при наведении.
    fn link_row(&self, res: &Res, rc: D2D_RECT_F, h: Hit, label: &str, glyph: u16, lw: f32) {
        let f = &res.f;
        let hv = self.hv(h);
        res.highlight_rr(inflate(rc, 0.0, -1.0), 8.0, hv, self.pr(h).min(1.0), lw);
        res.text(label, &f.text, rect(rc.left + 10.0, rc.top, rc.right - 36.0, rc.bottom), white(0.88));
        res.glyph(glyph, &f.icon_s, rect(rc.right - 34.0, rc.top, rc.right - 8.0, rc.bottom), white(0.55 + 0.35 * hv));
    }

    fn draw_volume(&self, res: &Res, lw: f32) {
        let f = &res.f;
        res.text("Звук", &f.title, rect(16.0, 10.0, VW - 16.0, 32.0), white(0.95));
        if let Some(label) = self.surround_badge {
            draw_badge(res, rect(54.0, 14.0, 54.0 + badge_w(label), 29.0), label);
        }
        let (v, muted) = self.vol;
        if self.has_output {
            let note = if muted { "Без звука".to_string() } else { pct(self.vol_t.value) };
            res.text(&note, &f.small_r, rect(VW - 110.0, 10.0, VW - 16.0, 32.0), white(0.5));
        }
        let mk = self.mute_k.value.clamp(0.0, 1.0);
        self.draw_slider(res, V_SL_X0, V_SL_X1, V_SL_Y, self.vol_t.value * (1.0 - mk), Hit::VolSlider, self.has_output, lw);
        self.draw_mute(res, V_MUTE, mk, volume_glyph(v, muted), &f.icon, lw);
        self.separator(res, 76.0, lw);
        res.text("Вывод", &f.label, rect(16.0, 80.0, VW - 16.0, 100.0), white(0.55));
        if self.devices.is_empty() {
            res.text("Нет устройств вывода", &f.text, inflate(v_dev_rect(0), -12.0, 0.0), white(0.5));
        }
        for (i, dv) in self.devices.iter().enumerate().take(MAX_DEV) {
            let rc = v_dev_rect(i);
            let h = Hit::Device(i);
            let hv = self.hv(h);
            let p = self.pr(h).min(1.0);
            res.highlight_rr(inflate(rc, 0.0, -1.0), 8.0, hv, p, lw);
            let c = (rc.left + 22.0, (rc.top + rc.bottom) / 2.0);
            let on = if dv.default { 1.0 } else { 0.0 };
            self.draw_round(res, c, 13.0, on, None, device_glyph(&dv.name), &f.icon_s, lw, true);
            let tc = if dv.default { white(0.96) } else { white(0.82) };
            res.text(&dv.name, &f.text, rect(rc.left + 44.0, rc.top, rc.right - 10.0, rc.bottom), tc);
        }
        self.separator(res, v_sep2(self.ndev()), lw);
        if self.spk {
            self.draw_speakers(res, lw);
        }
        let dy = v_spk_shift(self.spk, self.spk_extra());
        let arrow = if self.mix_open { 0xE70E } else { 0xE70D };
        self.link_row(res, self.mix_header(), Hit::Mixer, "Громкость программ", arrow, lw);
        self.draw_mix_rows(res, lw);
        self.link_row(res, shift_y(v_settings_rect(self.ndev()), self.mix_extra() + dy), Hit::SoundSettings, "Настройки звука", G_SETTINGS, lw);
    }

    /// Меню «Колонки Surround»: строка со стрелкой и под ней раскрывающийся список, по строке на
    /// колонку (подпись, ползунок -20..+12 дБ, значение).
    fn draw_speakers(&self, res: &Res, lw: f32) {
        let f = &res.f;
        let arrow = if self.spk_open { 0xE70E } else { 0xE70D };
        self.link_row(res, self.spk_header(), Hit::SpkMenu, "Колонки Surround", arrow, lw);
        let clip = self.spk_clip();
        if clip.bottom <= clip.top + 0.1 {
            return;
        }
        unsafe {
            res.g.d2d.PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        }
        for i in 0..N_SPK {
            let row = self.spk_row(i);
            let h = Hit::Speaker(i);
            let hv = self.hv(h);
            res.highlight_rr(inflate(row, 0.0, -1.0), 8.0, hv, self.pr(h).min(1.0), lw);
            res.text(SPK_NAMES[i], &f.text, rect(row.left + 10.0, row.top, SPK_SL_X0 - 12.0, row.bottom), white(0.88));
            let (x0, x1, cy) = spk_track(row);
            // чёрточка на 0 дБ (под ручкой, когда колонка не подстроена)
            let xz = lerp(x0, x1, spk_to_t(0.0));
            res.line(xz, cy - 6.0, xz, cy + 6.0, white(0.30), lw);
            self.draw_slider(res, x0, x1, cy, self.spk_t[i].value, h, true, lw);
            let db = self.spk_db[i];
            let a = if db.abs() < 0.5 { 0.5 } else { 0.85 };
            res.text(&spk_text(db), &f.small_r, rect(x1 + 12.0, row.top, row.right - 10.0, row.bottom), white(a));
        }
        unsafe {
            res.g.d2d.PopAxisAlignedClip();
        }
    }

    fn draw_mix_rows(&self, res: &Res, lw: f32) {
        let clip = self.mix_clip();
        if clip.bottom <= clip.top + 0.1 {
            return;
        }
        unsafe {
            res.g.d2d.PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        }
        if self.mix.len() == 0 {
            let row = self.mix_row(0);
            res.text("Нет активных программ", &res.f.text, inflate(row, -10.0, 0.0), white(0.55));
        }
        for i in 0..self.mix_rows() {
            let row = self.mix_row(i);
            let app = self.mix_scroll + i;
            let h = Hit::AppVolume(i);
            res.highlight_rr(inflate(row, 0.0, -2.0), 9.0, self.hv(h), self.pr(h).min(1.0), lw);
            self.mix.draw_icon_and_name(res, app, row);
            let (x0, x1, cy) = self.mix_track(i);
            self.draw_slider(res, x0, x1, cy, self.mix.level(app), h, true, lw);
        }
        let rows = self.mix_rows();
        if self.mix.len() > rows && rows > 0 {
            let track_h = rows as f32 * MIX_ROW_H - 6.0;
            let unit = track_h / self.mix.len() as f32;
            let y = clip.top + 3.0 + self.mix_scroll as f32 * unit;
            res.fill_rr(rect(clip.right - 3.0, y, clip.right - 1.0, y + unit * rows as f32), 1.0, white(0.38));
        }
        unsafe {
            res.g.d2d.PopAxisAlignedClip();
        }
    }

    /// Плитка-переключатель (фокусирование, ночной свет): круглая кнопка синеет, когда включено.
    #[allow(clippy::too_many_arguments)]
    fn toggle_tile(&self, res: &Res, rc: D2D_RECT_F, h: Hit, g: u16, name: &str, status: &str, on: f32, lw: f32) {
        let f = &res.f;
        self.tile(res, rc, None, lw);
        self.toggle_highlight(res, rc, h, lw);
        let cy = (rc.top + rc.bottom) / 2.0;
        self.draw_round(res, (rc.left + 22.0, cy), 13.0, on, Some(h), g, &f.icon, lw, true);
        if status.is_empty() {
            res.text(name, &f.label, rect(rc.left + 41.0, rc.top, rc.right - 5.0, rc.bottom), white(0.95));
        } else {
            res.text(name, &f.label, rect(rc.left + 41.0, cy - 16.0, rc.right - 5.0, cy + 1.0), white(0.95));
            res.text(status, &f.small, rect(rc.left + 41.0, cy + 1.0, rc.right - 5.0, cy + 15.0), white(0.55));
        }
    }

    fn draw_control(&self, res: &Res, lw: f32) {
        let f = &res.f;
        let lay = &self.lay;
        // сеть: только те адаптеры, что есть (на ПК без Wi-Fi и Bluetooth плитки нет вовсе)
        if let Some(net) = lay.net {
            self.tile(res, net, None, lw);
            let net = [(Hit::Wifi, lay.wifi, G_WIFI, "Wi-Fi", self.radios.0), (Hit::Bluetooth, lay.bt, G_BT, "Bluetooth", self.radios.1)];
            for (h, rc, g, name, state) in net {
                let Some(rc) = rc else { continue };
                self.toggle_highlight(res, rc, h, lw);
                let cy = (rc.top + rc.bottom) / 2.0;
                let on = if state == R_ON { 1.0 } else { 0.0 };
                self.draw_round(res, (rc.left + 26.0, cy), 15.0, on, Some(h), g, &f.icon, lw, true);
                let status = match state {
                    R_ON => "Вкл.",
                    R_OFF => "Выкл.",
                    _ => "Неизвестно",
                };
                res.text(name, &f.text_b, rect(rc.left + 48.0, cy - 17.0, rc.right - 6.0, cy + 1.0), white(0.95));
                res.text(status, &f.small, rect(rc.left + 48.0, cy + 1.0, rc.right - 6.0, cy + 16.0), white(0.55));
            }
        }
        // фокусирование и ночной свет: переключаются прямо здесь
        let fs = match self.focus {
            F_ON => "Вкл.",
            F_OFF => "Выкл.",
            _ => "",
        };
        self.toggle_tile(res, lay.focus, Hit::Focus, G_MOON, "Фокусирование", fs, self.focus_k.value.clamp(0.0, 1.0), lw);
        let ns = match self.night {
            Some(true) => "Вкл.",
            Some(false) => "Выкл.",
            None => "",
        };
        self.toggle_tile(res, lay.night, Hit::Night, G_NIGHT, "Ночной свет", ns, self.night_k.value.clamp(0.0, 1.0), lw);
        // дисплеи: у каждого свой ползунок и подпись «Дисплей 1», «Дисплей 2»
        self.tile(res, lay.disp, None, lw);
        let (bs, list) = (&self.bright.0, &self.bright.1);
        if *bs != B_OK || list.is_empty() {
            let (top, (x0, x1, cy)) = lay.disp_rows[0];
            res.text("Дисплей", &f.label, rect(lay.disp.left + 14.0, top, lay.disp.right - 14.0, top + 20.0), white(0.92));
            let note = if *bs == B_PROBING { "…" } else { "Недоступно" };
            res.text(note, &f.small_r, rect(lay.disp.right - 120.0, top, lay.disp.right - 14.0, top + 20.0), white(0.5));
            self.draw_slider(res, x0, x1, cy, 0.0, Hit::Bright(0), false, lw);
        } else {
            for (i, (d, (top, (x0, x1, cy)))) in list.iter().zip(lay.disp_rows.iter()).enumerate() {
                let t = self.bright_t[i.min(MAX_DISP - 1)].value;
                res.text(&disp_label(d.num, self.mon_count), &f.label, rect(lay.disp.left + 14.0, *top, lay.disp.right - 14.0, top + 20.0), white(0.92));
                res.text(&pct(t), &f.small_r, rect(lay.disp.right - 120.0, *top, lay.disp.right - 14.0, top + 20.0), white(0.5));
                self.draw_slider(res, *x0, *x1, *cy, t, Hit::Bright(i), true, lw);
            }
        }
        // звук
        let snd = lay.snd;
        self.tile(res, snd, None, lw);
        res.text("Звук", &f.label, rect(snd.left + 14.0, snd.top + 6.0, snd.right - 14.0, snd.top + 26.0), white(0.92));
        if let Some(label) = self.surround_badge {
            draw_badge(res, rect(snd.left + 50.0, snd.top + 9.0, snd.left + 50.0 + badge_w(label), snd.top + 24.0), label);
        }
        let (v, muted) = self.vol;
        if self.has_output {
            let note = if muted { "Без звука".to_string() } else { pct(self.vol_t.value) };
            res.text(&note, &f.small_r, rect(snd.right - 120.0, snd.top + 6.0, snd.right - 14.0, snd.top + 26.0), white(0.5));
        }
        let mk = self.mute_k.value.clamp(0.0, 1.0);
        let (x0, x1, cy) = lay.snd_sl;
        self.draw_slider(res, x0, x1, cy, self.vol_t.value * (1.0 - mk), Hit::VolSlider, self.has_output, lw);
        self.draw_mute(res, lay.mute, mk, volume_glyph(v, muted), &f.icon_s, lw);
        // строка микшера под громкостью
        let mx = self.tile(res, lay.mixer, Some(Hit::Mixer), lw);
        let hv = self.hv(Hit::Mixer);
        res.glyph(G_MIXER, &f.icon_s, rect(mx.left + 8.0, mx.top, mx.left + 34.0, mx.bottom), white(0.85));
        res.text("Громкость программ", &f.text, rect(mx.left + 38.0, mx.top, mx.right - 34.0, mx.bottom), white(0.9));
        let arrow = if self.mix_open { 0xE70E } else { 0xE70D };
        res.glyph(arrow, &f.icon_s, rect(mx.right - 30.0, mx.top, mx.right - 8.0, mx.bottom), white(0.5 + 0.4 * hv));
        self.draw_mix_rows(res, lw);
        // мини-плеер
        let dy = self.mix_extra();
        self.tile(res, shift_y(lay.media, dy), None, lw);
        let m = self.media.as_ref().filter(|m| m.has_session && !(m.title.is_empty() && m.artist.is_empty()));
        let cv = shift_y(lay.cover, dy);
        match (&res.cover, m) {
            (Some((_, brush, side)), Some(_)) => unsafe {
                let k = (cv.right - cv.left) / *side as f32;
                brush.SetTransform(&Matrix3x2 { m11: k, m12: 0.0, m21: 0.0, m22: k, m31: cv.left, m32: cv.top });
                let rr = D2D1_ROUNDED_RECT { rect: cv, radiusX: 8.0, radiusY: 8.0 };
                res.g.d2d.FillRoundedRectangle(&rr, brush);
                res.rim_rr(cv, 8.0, 0.4, lw);
            },
            _ => {
                res.glass_tile(cv, 8.0, 0.0, lw);
                res.glyph(G_NOTE, &f.icon_l, cv, white(0.55));
            }
        }
        let tl = cv.right + 10.0;
        let tr = C_BTN_X[0] - 18.0;
        let by = lay.btn_y + dy;
        match m {
            Some(m) => {
                let title = if m.title.is_empty() { "Без названия" } else { m.title.as_str() };
                res.text(title, &f.text_b, rect(tl, by - 19.0, tr, by), white(0.95));
                res.text(&m.artist, &f.small, rect(tl, by + 1.0, tr, by + 18.0), white(0.58));
            }
            None => {
                res.text("Не воспроизводится", &f.text, rect(tl, by - 10.0, tr, by + 10.0), white(0.55));
            }
        }
        let playing = m.map(|m| m.playing).unwrap_or(false);
        let can_control = m.is_some_and(|m| !m.fallback);
        let btns = [(Hit::Prev, G_PREV), (Hit::Toggle, if playing { G_PAUSE } else { G_PLAY }), (Hit::Next, G_NEXT)];
        for (i, (h, g)) in btns.into_iter().enumerate() {
            let c = (C_BTN_X[i], by);
            let hv = self.hv(h);
            let p = self.pr(h).min(1.0);
            if can_control {
                res.highlight_rr(circle_rect(c, 14.0), 14.0, hv, p, lw);
            }
            let a = if can_control { 0.92 } else { 0.4 };
            let fnt = if h == Hit::Toggle { &f.icon_l } else { &f.icon };
            res.glyph(g, fnt, circle_rect(c, 14.0), white(a));
        }
    }

    fn draw_calendar(&self, res: &Res, lw: f32) {
        let f = &res.f;
        let (ty, tm, td) = today();
        let (cy, cm) = self.cal;
        let cur = (cy, cm) == (ty, tm);
        let title = format!("{} {}", MONTHS_NOM[(cm - 1) as usize], cy);
        res.text(&title, &f.big, rect(K_GRID_X, 12.0, K_PREV.left - 5.0, 47.0), white(0.98));
        let hv = self.hv(Hit::Today);
        res.highlight_rr(K_TODAY, 9.0, hv, self.pr(Hit::Today).min(1.0), lw);
        let date = format!("Сегодня, {} {}", td, MONTHS_GEN[(tm - 1) as usize]);
        res.text(&date, &f.label, rect(K_GRID_X, K_TODAY.top, K_TODAY.right - 4.0, K_TODAY.bottom), white(0.70 + 0.25 * hv));
        for (h, rc, g) in [(Hit::MonthPrev, K_PREV, G_LEFT), (Hit::MonthNext, K_NEXT, G_RIGHT)] {
            let hv = self.hv(h);
            let button = inflate(rc, -2.0, -2.0);
            res.glass_tile(button, 9.0, hv, lw);
            res.highlight_rr(button, 9.0, 0.0, self.pr(h).min(1.0), lw);
            res.glyph(g, &f.icon_s, rc, white(0.78 + 0.20 * hv));
        }
        for (i, name) in WD_SHORT.iter().enumerate() {
            let x = K_GRID_X + i as f32 * K_CELL_W;
            let al = if i >= 5 { 0.57 } else { 0.70 };
            res.text(name, &f.wd, rect(x, K_HEAD_Y, x + K_CELL_W, K_HEAD_Y + 18.0), white(al));
        }
        res.line(K_GRID_X, K_HEAD_Y + 20.0, KW - K_GRID_X, K_HEAD_Y + 20.0, white(0.08), lw);
        let grid = month_grid(cy, cm);
        for (i, &(day, own)) in grid.iter().enumerate() {
            let col = i % 7;
            let cell = day_cell(i);
            let c = ((cell.left + cell.right) / 2.0, (cell.top + cell.bottom) / 2.0);
            let is_today = own && cur && day == td;
            let label = day.to_string();
            if is_today {
                let dot = circle_rect(c, 14.0);
                res.circle(c.0, c.1, 14.0, color(0.10, 0.36, 0.81, 1.0));
                res.sheen_rr(dot, 14.0, 0.40);
                res.rim_rr(dot, 14.0, 0.78, lw);
            }
            let hv = self.hv(Hit::Day(i));
            if hv > 0.003 {
                res.circle(c.0, c.1, 14.0, white(0.18 * hv));
            }
            if is_today {
                res.text(&label, &f.cal_b, cell, white(1.0));
            } else {
                let base = if !own {
                    0.22
                } else if col >= 5 {
                    0.76
                } else {
                    0.95
                };
                res.text(&label, &f.cal, cell, white(base));
            }
        }
    }

    // ---------------- сообщения ----------------

    fn on_message(&mut self, msg: u32, wp: WPARAM, lp: LPARAM, post: &mut Post) -> Option<LRESULT> {
        let client = || ((lp.0 & 0xFFFF) as u16 as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as u16 as i16 as i32);
        match msg {
            WM_MOUSEMOVE => {
                let (x, y) = client();
                let (lx, ly) = self.to_logical(x, y);
                self.mouse = Some((x, y));
                if !self.tracking {
                    let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: self.hwnd, dwHoverTime: 0 };
                    self.tracking = unsafe { TrackMouseEvent(&mut tme) }.is_ok();
                }
                if self.closing {
                    return Some(LRESULT(0));
                }
                self.glass_hover.set(if self.inside_panel(lx, ly) { 1.0 } else { 0.0 });
                if let Some(h) = self.drag {
                    self.drag_to(h, lx);
                } else {
                    let h = self.hit(lx, ly);
                    self.set_hover(h);
                }
                Some(LRESULT(0))
            }
            WM_MOUSELEAVE => {
                self.tracking = false;
                self.mouse = None;
                self.glass_hover.set(0.0);
                self.set_hover(None);
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_RBUTTONDOWN => {
                if self.closing {
                    return Some(LRESULT(0));
                }
                let (x, y) = client();
                let (lx, ly) = self.to_logical(x, y);
                if !self.inside_panel(lx, ly) {
                    post.bar_click = msg != WM_RBUTTONDOWN;
                    self.close(post);
                    return Some(LRESULT(0));
                }
                if msg == WM_RBUTTONDOWN {
                    return Some(LRESULT(0));
                }
                // двойной клик по строке колонки: сброс в 0 дБ (первый клик уже отработал как обычный)
                if msg == WM_LBUTTONDBLCLK && self.drag.is_none() {
                    if let Some(i) = self.spk_row_at(lx, ly) {
                        self.set_spk_db(i, 0.0);
                        self.flush_spk();
                        return Some(LRESULT(0));
                    }
                }
                let h = self.hit(lx, ly);
                if matches!(h, Some(Hit::Day(_))) {
                    return Some(LRESULT(0));
                }
                self.pressed = h;
                if let Some(h) = h {
                    self.press[h.idx()].set(1.0);
                    if h.is_slider() {
                        if let Hit::Speaker(i) = h {
                            // 1 дБ это около 3 px: взяли за ручку, значит тянем от неё, а не ставим под курсор
                            // (иначе простое нажатие на ручку сдвигает громкость и пишет её в файл)
                            let (x0, x1, _) = spk_track(self.spk_row(i));
                            let kx = lerp(x0, x1, spk_to_t(self.spk_db[i]));
                            self.spk_grab = if (lx - kx).abs() <= 11.0 { kx - lx } else { 0.0 };
                        }
                        self.drag = Some(h);
                        self.drag_to(h, lx);
                    }
                }
                post.capture = Some(true);
                self.need_frame = true;
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                let (x, y) = client();
                let (lx, ly) = self.to_logical(x, y);
                post.capture = Some(false);
                if self.drag.is_some() {
                    self.end_drag();
                } else if let Some(p) = self.pressed {
                    self.press[p.idx()].set(0.0);
                    if !self.closing && self.hit(lx, ly) == Some(p) {
                        self.activate(p, post);
                    }
                }
                self.pressed = None;
                if !self.closing {
                    self.glass_hover.set(if self.inside_panel(lx, ly) { 1.0 } else { 0.0 });
                    let h = self.hit(lx, ly);
                    self.set_hover(h);
                }
                self.need_frame = true;
                Some(LRESULT(0))
            }
            WM_CAPTURECHANGED => {
                if lp.0 != self.hwnd.0 as isize {
                    self.end_drag();
                    if let Some(p) = self.pressed.take() {
                        self.press[p.idx()].set(0.0);
                    }
                    self.need_frame = true;
                }
                Some(LRESULT(0))
            }
            WM_MOUSEWHEEL => {
                if self.closing {
                    return Some(LRESULT(0));
                }
                let delta = ((wp.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
                let mut pt = POINT { x: client().0, y: client().1 };
                unsafe {
                    let _ = ScreenToClient(self.hwnd, &mut pt);
                }
                let (lx, ly) = self.to_logical(pt.x, pt.y);
                let now = Instant::now();
                let fine = wp.0 & 0x0004 != 0; // MK_SHIFT
                if self.spk && inside(self.spk_clip(), lx, ly) {
                    // над строкой колонки: её громкость, 1 дБ за щелчок; общую громкость список не крутит
                    let row = if self.drag.is_none() { self.spk_row_at(lx, ly) } else { None };
                    if let Some(i) = row {
                        let steps = self.spk_wheel[i].feed(delta, 1, now);
                        if steps != 0 {
                            let v = self.spk_db[i].round() + steps as f32;
                            self.set_spk_db(i, v);
                        }
                    }
                    return Some(LRESULT(0));
                }
                if inside(self.mix_clip(), lx, ly) {
                    if self.mix_open && self.drag.is_none() {
                        // над ползунком и правой частью строки: громкость программы (2%, Shift 1%);
                        // над значком и названием: прокрутка списка
                        let row = (0..self.mix_rows()).find(|&i| inside(self.mix_row(i), lx, ly)).filter(|&i| lx >= self.mix_track(i).0 - 10.0);
                        if let Some(i) = row {
                            self.mix.wheel_volume(self.mix_scroll + i, delta, fine, now);
                            self.need_frame = true;
                        } else if self.mix.len() > self.mix_rows() {
                            let steps = self.mix_wheel.feed(delta, 1, now);
                            self.mix_scroll = self.mix_scroll.saturating_add_signed(-steps as isize).min(self.mix.len() - self.mix_rows());
                            self.set_hover(self.hit(lx, ly));
                            self.need_frame = true;
                        }
                    }
                    return Some(LRESULT(0));
                }
                match self.kind {
                    Kind::Calendar => {
                        let steps = self.wheel.feed(delta, 1, now);
                        if steps != 0 {
                            self.page(-steps);
                        }
                    }
                    Kind::Volume => {
                        if self.has_output {
                            volume_wheel_ex(delta, fine);
                            let _ = self.refresh_audio();
                        }
                    }
                    Kind::Control => {
                        if inside(self.lay.disp, lx, ly) && self.bright.0 == B_OK && !self.bright.1.is_empty() {
                            // ближайший к курсору ползунок яркости
                            let i = self
                                .lay
                                .disp_rows
                                .iter()
                                .take(self.bright.1.len())
                                .enumerate()
                                .min_by(|a, b| ((a.1).1 .2 - ly).abs().total_cmp(&((b.1).1 .2 - ly).abs()))
                                .map(|(i, _)| i)
                                .unwrap_or(0);
                            let steps = self.wheel.feed(delta, if fine { 1 } else { 5 }, now);
                            if steps != 0 {
                                let d = &mut self.bright.1[i];
                                let p = (d.value as i32 + steps).clamp(0, 100) as u32;
                                if p != d.value {
                                    d.value = p;
                                    self.bright_t[i].set(p as f32 / 100.0);
                                    bright_send(BCmd::Set(i, p));
                                }
                            }
                        } else if (inside(self.lay.snd, lx, ly) || inside(self.lay.mixer, lx, ly)) && self.has_output {
                            volume_wheel_ex(delta, fine);
                            let _ = self.refresh_audio();
                        }
                    }
                }
                self.need_frame = true;
                Some(LRESULT(0))
            }
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                let vk = wp.0 as u16;
                if vk == VK_ESCAPE.0 {
                    self.close(post);
                } else if self.kind == Kind::Calendar && (vk == VK_LEFT.0 || vk == VK_PRIOR.0) {
                    self.page(-1);
                } else if self.kind == Kind::Calendar && (vk == VK_RIGHT.0 || vk == VK_NEXT.0) {
                    self.page(1);
                } else if self.kind == Kind::Calendar && vk == VK_HOME.0 {
                    self.activate(Hit::Today, post);
                } else if self.kind != Kind::Calendar && (vk == VK_UP.0 || vk == VK_DOWN.0) && self.has_output {
                    volume_nudge(if vk == VK_UP.0 { 5 } else { -5 });
                    let _ = self.refresh_audio();
                } else if vk == VK_RETURN.0 && self.kind != Kind::Calendar {
                    self.activate(Hit::Mixer, post);
                }
                Some(LRESULT(0))
            }
            WM_ACTIVATE => {
                if (wp.0 & 0xFFFF) as u32 == WA_INACTIVE && !self.closing {
                    // WM_TIMER обрабатывается после ожидающего ввода, включая нажатие на строку меню.
                    if unsafe { SetTimer(Some(self.hwnd), T_DEACTIVATE, USER_TIMER_MINIMUM, None) } == 0 {
                        self.close_quiet(post);
                    }
                }
                None
            }
            WM_TIMER if wp.0 == T_DEACTIVATE => {
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), T_DEACTIVATE);
                    if GetForegroundWindow() != self.hwnd {
                        self.close_quiet(post);
                    }
                }
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == T_MIXER_POLL => {
                self.poll_mix();
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == T_SURROUND => {
                if !self.closing {
                    let badge = surround_badge();
                    if self.surround_badge != badge {
                        self.surround_badge = badge;
                        self.need_frame = true;
                    }
                    if self.sync_spk() {
                        post.rebuild = true;
                    }
                }
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == T_SPK_FLUSH => {
                self.flush_spk();
                Some(LRESULT(0))
            }
            WM_CANCELMODE => {
                self.close_quiet(post);
                None
            }
            WM_APP_BACKDROP => {
                self.backdrop_fresh = true;
                Some(LRESULT(0))
            }
            WM_CC_AUDIO => {
                if self.refresh_audio() {
                    post.rebuild = true;
                }
                if self.sync_spk() { post.rebuild = true; }
                let badge = surround_badge();
                if self.surround_badge != badge {
                    self.surround_badge = badge;
                    self.need_frame = true;
                }
                Some(LRESULT(0))
            }
            WM_CC_REFRESH => {
                if self.refresh_bg_probes() {
                    post.rebuild = true;
                }
                Some(LRESULT(0))
            }
            WM_APP_MEDIA => {
                self.refresh_media();
                Some(LRESULT(0))
            }
            WM_CC_KILL => {
                post.destroy = true;
                Some(LRESULT(0))
            }
            WM_DISPLAYCHANGE => {
                self.close(post);
                None
            }
            WM_SETCURSOR => {
                if (lp.0 & 0xFFFF) as u32 == HTCLIENT {
                    let link = matches!(self.hover, Some(Hit::SoundSettings | Hit::Mixer | Hit::SpkMenu | Hit::Device(_) | Hit::Wifi | Hit::Bluetooth | Hit::Focus | Hit::Night | Hit::Today | Hit::MonthPrev | Hit::MonthNext));
                    unsafe {
                        if let Ok(c) = LoadCursorW(None, if link { IDC_HAND } else { IDC_ARROW }) {
                            let _ = SetCursor(Some(c));
                        }
                    }
                    return Some(LRESULT(1));
                }
                None
            }
            WM_NCHITTEST if self.closing => Some(LRESULT(HTTRANSPARENT as isize)),
            WM_MOUSEACTIVATE if self.closing => Some(LRESULT(MA_NOACTIVATE as isize)),
            WM_DPICHANGED => Some(LRESULT(0)),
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
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        if RegisterClassExW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            crate::log("ccenter: RegisterClassExW не удался");
            return false;
        }
    }
    CLASS_OK.with(|c| c.set(true));
    true
}

pub(crate) fn monitor_info(hmon: HMONITOR) -> (RECT, f32) {
    unsafe {
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let ok = GetMonitorInfoW(hmon, &mut mi).as_bool();
        let (mut dx, mut dy) = (96u32, 96u32);
        let _ = GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        let s = (dx as f32 / 96.0).clamp(0.5, 4.0);
        if ok {
            (mi.rcMonitor, s)
        } else {
            (RECT { left: 0, top: 0, right: 1920, bottom: 1080 }, s)
        }
    }
}

pub(crate) fn visible_mode() -> bool {
    VISIBLE.with(|v| {
        if let Some(b) = v.get() {
            return b;
        }
        let b = crate::setting("dock_visible").as_deref() == Some("1");
        v.set(Some(b));
        b
    })
}

pub(crate) fn open_uri(uri: &'static str) {
    let _ = std::thread::Builder::new().name("cc-open".into()).spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        let wide: Vec<u16> = uri.encode_utf16().chain(std::iter::once(0)).collect();
        let r = ShellExecuteW(None, w!("open"), PCWSTR(wide.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
        if r.0 as isize <= 32 {
            crate::log(&format!("ccenter: не открылось {uri}: код {}", r.0 as isize));
        }
        CoUninitialize();
    });
}

/// Открыть панель: правый край у anchor_right_x (не за краем монитора), верх на 6 логических px ниже top_y.
/// Панель другого вида или на другом экране заменяет открытую.
pub fn open(kind: Kind, anchor_right_x: i32, top_y: i32) {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| open_inner(kind, anchor_right_x, top_y)));
    match r {
        Ok(Ok(())) => {}
        Ok(Err(e)) => crate::log(&format!("ccenter: панель не открылась: {e}")),
        Err(_) => {
            crate::log("ccenter: паника при открытии панели");
            kill_now();
        }
    }
}

fn open_inner(kind: Kind, anchor_right_x: i32, top_y: i32) -> Result<()> {
    let cur = STATE.with(|c| c.try_borrow().ok().map(|g| g.as_ref().map(|st| (st.kind, st.open_at, st.hwnd, st.prev_fg))));
    let mut prev_fg = unsafe { GetForegroundWindow() };
    // открытый микшер уступает место панели (и не попадает в снимок фона)
    if let Some(old) = crate::mixer::close_now() {
        if prev_fg == old.0 {
            prev_fg = old.1;
        }
        unsafe {
            let _ = DwmFlush();
        }
    }
    match cur {
        None => {
            crate::log("ccenter: open вызван изнутри обработчика панели, пропускаю");
            return Ok(());
        }
        Some(Some((k, at, h, _))) if k == kind && at == (anchor_right_x, top_y) => {
            STATE.with(|c| {
                if let Some(st) = c.borrow_mut().as_mut() {
                    st.reopen();
                }
            });
            unsafe {
                let _ = SetForegroundWindow(h);
            }
            return Ok(());
        }
        Some(Some((_, _, h, old_prev))) => {
            // другой вид: старую панель убираем сразу, чтобы её не было в снимке фона
            if prev_fg == h {
                prev_fg = old_prev;
            }
            kill_now();
            unsafe {
                let _ = DwmFlush();
            }
        }
        Some(None) => {}
    }
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None)?.into();
        if !register_class(hinst) {
            return Ok(());
        }
        let hmon = MonitorFromPoint(POINT { x: anchor_right_x - 1, y: top_y + 1 }, MONITOR_DEFAULTTONEAREST);
        let (mon, s) = monitor_info(hmon);
        // список читаем заново, старые пометки «устройства поменялись» больше не нужны
        DEVICES_DIRTY.store(false, Ordering::Release);
        let devices = if kind == Kind::Volume { output_devices() } else { Vec::new() };
        let radios = radios();
        let br = bright();
        let lay = ctrl_layout_for(radios, br.1.len());
        // меню колонок решаем один раз здесь: от него зависит высота окна, St::new получает тот же ответ
        let spk = speakers_wanted(kind);
        let (pw, ph) = panel_size(kind, devices.len(), &lay, spk);
        // запомненный раскрытым список колонок открывается сразу раскрытым (St::new делает то же)
        let spk_ex = if spk && spk_open_pref() { V_SPK_LIST } else { 0.0 };
        let (wx, wy, ww, wh, ax) = place(anchor_right_x, top_y, mon, s, pw, ph + spk_ex);
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP,
            CLASS,
            w!("Центр управления AquaShell"),
            WS_POPUP,
            wx,
            wy,
            ww,
            wh,
            None,
            None,
            Some(hinst),
            None,
        )?;
        let pref = DWMWCP_DONOTROUND;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &pref as *const _ as *const _, std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32);
        let visible = visible_mode();
        let bg = if visible { Bg::Wallpaper } else { Bg::Screen };
        let st = match St::new(hwnd, kind, s, hmon, mon, (ww, wh), ax, visible, bg, devices, radios, br, spk) {
            Ok(mut st) => {
                st.prev_fg = prev_fg;
                st.open_at = (anchor_right_x, top_y);
                st
            }
            Err(e) => {
                let _ = DestroyWindow(hwnd);
                return Err(e);
            }
        };
        // первый кадр (прозрачный) до показа окна
        if !st.render(true) {
            drop(st);
            let _ = DestroyWindow(hwnd);
            return Ok(());
        }
        STATE.with(|c| {
            if let Ok(mut g) = c.try_borrow_mut() {
                *g = Some(st);
            }
        });
        PANEL_HWND.store(hwnd.0 as isize, Ordering::Release);
        if kind != Kind::Calendar {
            SetTimer(Some(hwnd), T_SURROUND, 1000, None);
        }
        if kind == Kind::Control {
            crate::media::set_listener(Some(hwnd));
            start_radio_probe();
            bright_send(BCmd::Probe);
            start_focus(false);
        }
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(hwnd));
        crate::island::raise_over_popup();
    }
    Ok(())
}

/// Заранее (при старте оболочки) узнать, есть ли Wi-Fi и Bluetooth, какие дисплеи и включено ли
/// фокусирование: первая же панель откроется с правильной раскладкой. Всё в фоновых потоках.
pub fn prewarm() {
    start_radio_probe();
    bright_send(BCmd::Probe);
    start_focus(false);
}

/// Закрыть панель сразу (её место занимает микшер). Возвращает (окно панели, окно до панели).
pub(crate) fn close_now() -> Option<(HWND, HWND)> {
    let info = STATE.with(|c| c.try_borrow().ok().and_then(|g| g.as_ref().map(|st| (st.hwnd, st.prev_fg))));
    if info.is_some() {
        kill_now();
    }
    info
}

pub(crate) fn dismiss() {
    let mut post = Post::default();
    let hwnd = STATE.with(|c| {
        let mut g = c.try_borrow_mut().ok()?;
        let st = g.as_mut()?;
        if unsafe { GetForegroundWindow() } == st.hwnd {
            st.close(&mut post);
        } else {
            st.close_quiet(&mut post);
        }
        Some(st.hwnd)
    });
    if let Some(h) = hwnd {
        apply(h, post);
    }
}

/// Открыта ли панель (закрывающаяся не считается).
pub fn is_open() -> bool {
    STATE.with(|c| c.try_borrow().map(|g| g.as_ref().map(|st| !st.closing).unwrap_or(false)).unwrap_or(true))
}

/// Для общего цикла сообщений: нужны ли кадры анимации.
pub fn wants_frames() -> bool {
    if LOST.with(|c| c.get()) != 0 {
        return true;
    }
    STATE.with(|c| c.try_borrow().ok().and_then(|g| g.as_ref().map(|st| st.wants_frames())).unwrap_or(false))
}

/// Нарисовать кадр (из общего цикла, потом DwmFlush).
pub fn frame() {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut post = Post::default();
        let hwnd = STATE.with(|c| {
            let mut g = c.try_borrow_mut().ok()?;
            let st = g.as_mut()?;
            let lost = LOST.with(|l| l.replace(0));
            if lost & 1 != 0 {
                st.backdrop_fresh = true;
            }
            if lost & 2 != 0 && st.refresh_audio() {
                post.rebuild = true;
            }
            if lost & 4 != 0 && st.refresh_bg_probes() {
                post.rebuild = true;
            }
            if lost & 8 != 0 {
                st.refresh_media();
            }
            if lost & 16 != 0 {
                st.flush_spk();
            }
            if st.wants_frames() {
                st.frame(&mut post);
            }
            Some(st.hwnd)
        });
        if let Some(h) = hwnd {
            apply(h, post);
        } else {
            LOST.with(|l| l.set(0));
        }
    }));
    if r.is_err() {
        crate::log("ccenter: паника в кадре, закрываю");
        kill_now();
    }
}

/// Применить стиль открытой панели. При смене режима захвата панель закрывается.
pub fn reload_settings() {
    VISIBLE.with(|v| v.set(None));
    let now = visible_mode();
    let mut post = Post::default();
    let h = STATE.with(|c| {
        let mut g = c.try_borrow_mut().ok()?;
        let st = g.as_mut()?;
        if st.visible_mode != now {
            st.close(&mut post);
        } else if let Some(res) = &mut st.res {
            let bg = if now { Bg::Wallpaper } else { Bg::Live };
            if res.set_style(st.kind.glass_style(), st.hwnd, st.hmon, st.mon, bg) {
                st.need_frame = true;
                st.backdrop_fresh = res.backdrop.is_some();
            }
            if st.kind.glass_style() == GlassStyle::Liquid { st.need_frame = true; }
        }
        Some(st.hwnd)
    });
    if let Some(h) = h {
        apply(h, post);
    }
}

/// Выход из оболочки: закрыть панель (захват фона, D3D) и отписаться от уведомлений звука,
/// пока COM ещё жив. Иначе это сделали бы деструкторы thread_local уже при выгрузке процесса.
pub fn shutdown() {
    kill_now();
    let ctl = AUDIO.with(|a| a.try_borrow_mut().ok().and_then(|mut g| g.take()));
    drop(ctl);
    HAS_OUTPUT.store(false, Ordering::Release);
}

fn take_state() -> Option<St> {
    STATE.with(|c| c.try_borrow_mut().ok().and_then(|mut g| g.take()))
}

fn forget(st: &St) {
    if st.drag == Some(Hit::VolSlider) {
        crate::sound::volume_tick_hold(false);
    }
    if PANEL_HWND.load(Ordering::Acquire) == st.hwnd.0 as isize {
        PANEL_HWND.store(0, Ordering::Release);
    }
    if st.kind == Kind::Control {
        crate::media::set_listener(None);
    }
}

/// Закрыть сразу, без анимации.
fn kill_now() {
    if let Some(mut st) = take_state() {
        // недописанная громкость колонок не должна пропасть вместе с панелью
        st.flush_spk();
        forget(&st);
        let h = st.hwnd;
        drop(st);
        unsafe {
            if GetCapture() == h {
                let _ = ReleaseCapture();
            }
            let _ = DestroyWindow(h);
        }
    }
}

/// Пересобрать окно под новый размер панели (сменилось число устройств вывода).
fn rebuild(hwnd: HWND) {
    let Some(mut st) = STATE.with(|c| c.try_borrow_mut().ok().and_then(|mut g| if g.as_ref().map(|s| s.hwnd == hwnd).unwrap_or(false) { g.take() } else { None })) else {
        return;
    };
    st.res = None;
    let (pw, ph) = panel_size(st.kind, st.ndev(), &st.lay, st.spk);
    let s = st.s;
    let wr = window_rect(hwnd);
    let m = (MARGIN * s).round() as i32;
    let ww = (pw * s).round() as i32 + 2 * m;
    let base_h = (ph * s).round() as i32 + 2 * m;
    // место под раскрытый список колонок держим всегда, пока есть их строка
    let spk_px = (v_spk_list_h(st.spk) * s).ceil() as i32;
    st.mix_capacity = mixer_capacity(st.kind, st.mon, s, wr.top, base_h + spk_px);
    st.update_mix_height();
    st.mix.reset_bitmaps();
    let wh = ((ph + st.extra()) * s).round() as i32 + 2 * m;
    let backing_h = base_h + spk_px + (st.mix_capacity as f32 * MIX_ROW_H * s).ceil() as i32;
    unsafe {
        // правый верхний угол остаётся на месте
        let _ = SetWindowPos(hwnd, None, wr.right - ww, wr.top, ww, wh, SWP_NOZORDER | SWP_NOACTIVATE);
    }
    let bg = if st.visible_mode { Bg::Wallpaper } else { Bg::Live };
    match Res::new(hwnd, ww, backing_h, st.hmon, st.mon, bg, st.kind.glass_style()) {
        Ok(res) => {
            st.res = Some(res);
            st.anchor.0 += (ww - st.win_w) as f32;
            st.win_w = ww;
            st.win_h = wh;
            st.pw = pw;
            st.ph = ph;
            st.backdrop_fresh = true;
            st.need_frame = true;
            st.sync_cover();
            st.mix.sync_icons(st.res.as_ref());
            let _ = st.render(true);
            STATE.with(|c| {
                if let Ok(mut g) = c.try_borrow_mut() {
                    *g = Some(st);
                }
            });
        }
        Err(e) => {
            crate::log(&format!("ccenter: пересборка панели не удалась: {e}"));
            st.flush_spk();
            forget(&st);
            drop(st);
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}

fn apply(hwnd: HWND, post: Post) {
    if post.bar_click {
        crate::menubar::popup_closed_by_click(None);
    }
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
        if let Some(id) = post.set_default {
            set_default_device(&id);
        }
        if let Some(uri) = post.uri {
            open_uri(uri);
        }
        if let Some(fg) = post.restore_fg {
            if IsWindow(Some(fg)).as_bool() {
                let _ = SetForegroundWindow(fg);
            }
        }
        if post.rebuild && !post.destroy {
            rebuild(hwnd);
        } else if let Some(height) = post.resize_height.filter(|_| !post.destroy) {
            let wr = window_rect(hwnd);
            let _ = SetWindowPos(hwnd, None, 0, 0, wr.right - wr.left, height, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
        if post.destroy {
            let mut st = STATE.with(|c| c.try_borrow_mut().ok().and_then(|mut g| if g.as_ref().map(|s| s.hwnd == hwnd).unwrap_or(false) { g.take() } else { None }));
            if let Some(s) = &mut st {
                s.flush_spk();
                forget(s);
            }
            if GetCapture() == hwnd {
                let _ = ReleaseCapture();
            }
            let _ = DestroyWindow(hwnd);
            drop(st);
        }
    }
}

fn handle(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    if msg == WM_DESTROY {
        let mut st = STATE.with(|c| c.try_borrow_mut().ok().and_then(|mut g| if g.as_ref().map(|s| s.hwnd == hwnd).unwrap_or(false) { g.take() } else { None }));
        if let Some(s) = &mut st {
            s.flush_spk();
            forget(s);
        }
        drop(st);
        return None;
    }
    let mut post = Post::default();
    let res = STATE.with(|c| {
        let Ok(mut g) = c.try_borrow_mut() else {
            // повторный вход: запоминаем то, что нельзя потерять, и разберём в следующем кадре
            let bit = match msg {
                WM_APP_BACKDROP => 1,
                WM_CC_AUDIO => 2,
                WM_CC_REFRESH => 4,
                WM_APP_MEDIA => 8,
                WM_TIMER if wp.0 == T_SPK_FLUSH => 16,
                _ => 0,
            };
            if bit != 0 {
                LOST.with(|l| l.set(l.get() | bit));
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
            crate::log("ccenter: паника в обработчике, закрываю");
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CC_KILL, WPARAM(0), LPARAM(0));
                DefWindowProcW(hwnd, msg, wp, lp)
            }
        }
    }
}

// ---------------- тесты ----------------

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::HSTRING;
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Imaging::*;

    #[test]
    fn ccenter_calendar_math() {
        // 5 декабря 2026: суббота; 1 декабря 2026: вторник
        assert_eq!(weekday_mon0(2026, 12, 5), 5);
        assert_eq!(weekday_mon0(2026, 12, 1), 1);
        assert_eq!(weekday_mon0(2024, 1, 1), 0);
        assert_eq!(weekday_mon0(2000, 3, 1), 2);
        assert_eq!(days_in_month(2024, 2), 29);
        assert_eq!(days_in_month(2026, 2), 28);
        assert_eq!(days_in_month(1900, 2), 28);
        assert_eq!(days_in_month(2000, 2), 29);
        let g = month_grid(2026, 12);
        assert_eq!(g[0], (30, false));
        assert_eq!(g[1], (1, true));
        assert_eq!(g[31], (31, true));
        assert_eq!(g[32], (1, false));
        assert_eq!(add_month(2026, 12, 1), (2027, 1));
        assert_eq!(add_month(2026, 1, -1), (2025, 12));
        assert_eq!(add_month(2026, 5, -17), (2024, 12));
    }

    #[test]
    fn ccenter_layout_and_place() {
        let center = |rc: D2D_RECT_F| ((rc.left + rc.right) / 2.0, (rc.top + rc.bottom) / 2.0);
        let full = ctrl_layout(true, true, 1);
        // Звук: устройства, кнопка mute, микшер, ссылка на настройки
        let (x, y) = center(v_dev_rect(2));
        assert_eq!(hit_test(Kind::Volume, 4, &full, x, y), Some(Hit::Device(2)));
        let (x, y) = center(v_settings_rect(4));
        assert_eq!(hit_test(Kind::Volume, 4, &full, x, y), Some(Hit::SoundSettings));
        let (x, y) = center(v_mixer_rect(4));
        assert_eq!(hit_test(Kind::Volume, 4, &full, x, y), Some(Hit::Mixer));
        assert_eq!(hit_test(Kind::Volume, 4, &full, V_MUTE.0, V_MUTE.1), Some(Hit::Mute));
        assert_eq!(hit_test(Kind::Volume, 4, &full, V_SL_X0 + 5.0, V_SL_Y + 8.0), Some(Hit::VolSlider));
        let (_, h4) = panel_size(Kind::Volume, 4, &full, false);
        assert!(v_settings_rect(4).bottom < h4);
        // пустой список: высота как у одного устройства
        assert_eq!(panel_size(Kind::Volume, 0, &full, false), panel_size(Kind::Volume, 1, &full, false));
        // меню колонок Surround: окно выше ровно на строку-ссылку (раскрытый список сверх ph, как микшер),
        // строка на месте «Громкости программ», раскрытый список целиком под ней
        assert_eq!(panel_size(Kind::Volume, 4, &full, true).1, h4 + V_SPK_ROW);
        assert_eq!(v_spk_header(4), v_mixer_rect(4));
        assert!(v_spk_row(4, 0).top >= v_spk_header(4).bottom);
        assert!(v_spk_row(4, N_SPK - 1).bottom <= v_spk_header(4).bottom + V_SPK_LIST);
        // при любом раскрытии обоих списков (и посреди анимации) нарисованные строки попадают в свои зоны
        for (spk, spk_ex) in [(false, 0.0), (true, 0.0), (true, V_SPK_LIST * 0.4), (true, V_SPK_LIST)] {
            for mix_ex in [0.0, MIX_ROW_H * 1.5, MIX_ROW_H * MIX_ROWS as f32] {
                let un = |y: f32| v_unshift(4, spk, spk_ex, mix_ex, y);
                let shift = v_spk_shift(spk, spk_ex);
                let (x, y) = center(v_dev_rect(3));
                assert_eq!(hit_test(Kind::Volume, 4, &full, x, un(y)), Some(Hit::Device(3)));
                let (x, y) = center(shift_y(v_mixer_rect(4), shift));
                assert_eq!(hit_test(Kind::Volume, 4, &full, x, un(y)), Some(Hit::Mixer), "spk {spk} {spk_ex} mix {mix_ex}");
                let settings = shift_y(v_settings_rect(4), shift + mix_ex);
                let (x, y) = center(settings);
                assert_eq!(hit_test(Kind::Volume, 4, &full, x, un(y)), Some(Hit::SoundSettings), "spk {spk} {spk_ex} mix {mix_ex}");
                // «Настройки звука» внутри панели нужной высоты, список колонок не залезает на микшер
                let (_, ph) = panel_size(Kind::Volume, 4, &full, spk);
                assert!(settings.bottom < ph + spk_ex + mix_ex);
                if spk {
                    assert!(v_spk_header(4).bottom + spk_ex <= shift_y(v_mixer_rect(4), shift).top);
                }
            }
        }
        assert_eq!((t_to_spk(0.0), t_to_spk(1.0), t_to_spk(spk_to_t(4.0))), (SPK_MIN, SPK_MAX, 4.0));
        assert_eq!((spk_text(4.0), spk_text(0.0), spk_text(-3.0)), ("+4 дБ".to_string(), "0 дБ".to_string(), "-3 дБ".to_string()));
        // Центр управления с обоими адаптерами: прежняя раскладка
        assert_eq!(full.h, 340.0 + 42.0, "высота с микшером");
        assert_eq!(hit_test(Kind::Control, 0, &full, 40.0, 30.0), Some(Hit::Wifi));
        assert_eq!(hit_test(Kind::Control, 0, &full, 40.0, 90.0), Some(Hit::Bluetooth));
        assert_eq!(hit_test(Kind::Control, 0, &full, 200.0, 30.0), Some(Hit::Focus));
        assert_eq!(hit_test(Kind::Control, 0, &full, 100.0, full.disp_rows[0].1 .2), Some(Hit::Bright(0)));
        assert_eq!(hit_test(Kind::Control, 0, &full, 100.0, full.snd_sl.2), Some(Hit::VolSlider));
        assert_eq!(hit_test(Kind::Control, 0, &full, full.mute.0, full.mute.1), Some(Hit::Mute));
        let (x, y) = center(full.mixer);
        assert_eq!(hit_test(Kind::Control, 0, &full, x, y), Some(Hit::Mixer));
        assert_eq!(hit_test(Kind::Control, 0, &full, C_BTN_X[1], full.btn_y), Some(Hit::Toggle));
        // без адаптеров: плиток Wi-Fi и Bluetooth нет, панель ниже, фокус и ночной свет в одном ряду
        let bare = ctrl_layout(false, false, 1);
        assert!(bare.net.is_none() && bare.wifi.is_none() && bare.bt.is_none());
        assert_eq!(bare.h, full.h - 52.0);
        assert_eq!(bare.focus.top, bare.night.top);
        assert!(zones(Kind::Control, 0, &bare).iter().all(|(h, _)| !matches!(h, Hit::Wifi | Hit::Bluetooth)));
        assert_eq!(hit_test(Kind::Control, 0, &bare, 40.0, 30.0), Some(Hit::Focus));
        assert_eq!(hit_test(Kind::Control, 0, &bare, 250.0, 30.0), Some(Hit::Night));
        // только Wi-Fi: одна плитка на всю высоту левой колонки
        let wifi = ctrl_layout(true, false, 1);
        assert_eq!(wifi.wifi, wifi.net);
        assert!(wifi.bt.is_none());
        assert_eq!(hit_test(Kind::Control, 0, &wifi, 40.0, 90.0), Some(Hit::Wifi));
        // неизвестное состояние радио считается «нет адаптера» (плитка не мигает пустой)
        assert_eq!(ctrl_layout_for((R_UNKNOWN, R_NONE), 1), bare);
        assert_eq!(ctrl_layout_for((R_PRESENT, R_NONE), 1), wifi);
        assert_eq!(ctrl_layout_for((R_OFF, R_ON), 1), full);
        // два дисплея: два ползунка, панель выше на строку
        let two = ctrl_layout(false, false, 2);
        assert_eq!(two.disp_rows.len(), 2);
        assert_eq!(two.h, bare.h + 46.0);
        assert_eq!(hit_test(Kind::Control, 0, &two, 100.0, two.disp_rows[1].1 .2), Some(Hit::Bright(1)));
        for lay in [&full, &bare, &wifi, &two] {
            for (_, rc) in zones(Kind::Control, 0, lay) {
                assert!(rc.right <= CW && rc.bottom <= lay.h, "зона за краем панели");
            }
        }
        // подписи дисплеев
        assert_eq!(disp_label(1, 1), "Дисплей");
        assert_eq!(disp_label(2, 2), "Дисплей 2");
        assert_eq!(display_number("\\\\.\\DISPLAY12"), 12);
        assert_eq!(display_number("WinDisc"), 0);
        // Календарь
        assert_eq!(hit_test(Kind::Calendar, 0, &full, center(K_NEXT).0, center(K_NEXT).1), Some(Hit::MonthNext));
        assert_eq!(hit_test(Kind::Calendar, 0, &full, center(K_PREV).0, center(K_PREV).1), Some(Hit::MonthPrev));
        assert_eq!(hit_test(Kind::Calendar, 0, &full, center(K_TODAY).0, center(K_TODAY).1), Some(Hit::Today));
        for i in 0..K_DAYS {
            let (x, y) = center(day_cell(i));
            assert_eq!(hit_test(Kind::Calendar, 0, &full, x, y), Some(Hit::Day(i)));
        }
        assert!(KH > K_GRID_Y + 6.0 * K_CELL_H);
        // индексы попаданий не пересекаются
        let mut seen = std::collections::HashSet::new();
        let all = [Hit::Mute, Hit::VolSlider, Hit::SoundSettings, Hit::Wifi, Hit::Bluetooth, Hit::Focus, Hit::Night, Hit::Prev, Hit::Toggle, Hit::Next, Hit::MonthPrev, Hit::MonthNext, Hit::Today, Hit::Mixer, Hit::SpkMenu];
        for h in all.into_iter().chain((0..MAX_DISP).map(Hit::Bright)).chain((0..MAX_DEV).map(Hit::Device))
            .chain((0..MIX_ROWS).map(Hit::AppVolume)).chain((0..K_DAYS).map(Hit::Day)).chain((0..N_SPK).map(Hit::Speaker))
        {
            assert!(h.idx() < N_HIT && seen.insert(h.idx()), "индекс {h:?}");
        }

        // место: правый край у якоря, верх на 6 px ниже строки, не за краем монитора
        let mon = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let (wx, wy, ww, wh, ax) = place(1500, 30, mon, 1.0, 300.0, 200.0);
        assert_eq!((wx + ww - 6, wy + 6), (1500, 36));
        assert_eq!(wh, 212);
        assert!(ax > 6.0 && ax < (ww - 6) as f32);
        let (wx, _, ww, _, _) = place(1919, 30, mon, 1.5, 300.0, 200.0);
        assert_eq!(wx + ww - 9, 1920 - 9);
        // второй монитор человека: справа и выше (Y отрицательный)
        let mon2 = RECT { left: 1360, top: -105, right: 2640, bottom: 919 };
        let (wx, wy, ww, _, _) = place(2600, -105 + 32, mon2, 1.0, 300.0, 200.0);
        assert_eq!((wx + ww - 6, wy + 6), (2600, -105 + 32 + 6));
        // второй монитор слева
        let mon3 = RECT { left: -1920, top: 0, right: 0, bottom: 1080 };
        let (wx, _, _, _, _) = place(-1900, 30, mon3, 1.0, 300.0, 200.0);
        assert_eq!(wx + 6, -1920 + 6);
    }

    #[test]
    fn ccenter_wheel_accumulates() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        // обычное колесо: щелчок = 2 шага
        let mut w = WheelAcc::new();
        assert_eq!(w.feed(120, 2, ms(0)), 2);
        assert_eq!(w.feed(-120, 2, ms(10)), -2);
        // точное колесо: четыре дельты по 30 дают те же 2 шага, без потерь и без лишнего
        let mut w = WheelAcc::new();
        let sum: i32 = (0..4).map(|i| w.feed(30, 2, ms(i * 8))).sum();
        assert_eq!(sum, 2);
        // мелочь копится: 15 x 8 = 120 = 2 шага
        let mut w = WheelAcc::new();
        let sum: i32 = (0..8).map(|i| w.feed(15, 2, ms(i * 8))).sum();
        assert_eq!(sum, 2);
        // смена направления сбрасывает остаток
        let mut w = WheelAcc::new();
        assert_eq!(w.feed(50, 2, ms(0)), 0);
        assert_eq!(w.feed(-50, 2, ms(5)), 0);
        assert_eq!(w.feed(-10, 2, ms(10)), -1);
        // пауза больше 400 мс тоже
        let mut w = WheelAcc::new();
        assert_eq!(w.feed(50, 2, ms(0)), 0);
        assert_eq!(w.feed(20, 2, ms(1000)), 0);
        // быстрая прокрутка: 20 щелчков подряд = 40 шагов (ничего не откатывается)
        let mut w = WheelAcc::new();
        let sum: i32 = (0..20).map(|i| w.feed(120, 2, ms(i * 5))).sum();
        assert_eq!(sum, 40);
        assert_eq!(w.feed(0, 2, ms(200)), 0);
        // яркость: 5 шагов (процентов) на щелчок
        let mut w = WheelAcc::new();
        assert_eq!(w.feed(240, 5, ms(0)), 10);
    }

    #[test]
    fn ccenter_volume_echo_filter() {
        // своё эхо (наш контекст) пропускается, чужие изменения применяются
        assert!(!accept_notify(&AQUA_CTX));
        assert!(accept_notify(&GUID::zeroed()));
        assert!(accept_notify(&GUID::from_u128(0x1234)));
        assert_eq!(decode_level(encode_level(0.37, true)), (0.37, true));
        assert_eq!(decode_level(encode_level(1.5, false)), (1.0, false));
    }

    /// Блобы как в реестре Windows 11 (из живого ПК), только преобразование, реестр не трогаем.
    #[test]
    fn ccenter_night_light_blob() {
        let hex = |s: &str| (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect::<Vec<u8>>();
        let on = hex("434201000A0201002A06A2DBFBD6062A2B0E15434201001000D00A02C614E7DECDE4FFA1D9EE0100000000");
        assert_eq!(nl_is_on(&on), Some(true));
        let p = nl_parse(&on).unwrap();
        assert_eq!(p.inner.len(), 0x15);
        let stamp = p.stamp;
        assert!(stamp > 1_700_000_000 && stamp < 2_000_000_000, "время {stamp}");
        // выключить: убрали 10 00, длина 0x13, время выросло
        let off = nl_set_blob(&on, false, 0).unwrap();
        assert_eq!(nl_is_on(&off), Some(false));
        assert_eq!(off.len(), on.len() - 2);
        assert_eq!(off[18], 0x13);
        assert_eq!(&off[19..25], &[0x43, 0x42, 0x01, 0x00, 0xD0, 0x0A]);
        assert_eq!(nl_parse(&off).unwrap().stamp, stamp + 1);
        // хвост и прочие поля не тронуты
        assert_eq!(&off[off.len() - 5..], &on[on.len() - 5..]);
        assert_eq!(&off[..10], &on[..10]);
        // включить обратно: тот же блоб, кроме времени
        let back = nl_set_blob(&off, true, 0).unwrap();
        assert_eq!(nl_is_on(&back), Some(true));
        assert_eq!(back.len(), on.len());
        assert_eq!(&back[15..], &on[15..]);
        assert_eq!(nl_parse(&back).unwrap().stamp, stamp + 2);
        // время «сейчас» больше старого: берём его (тут varint может стать длиннее)
        let now = 4_000_000_000u64;
        let late = nl_set_blob(&off, true, now).unwrap();
        assert_eq!(nl_parse(&late).unwrap().stamp, now);
        assert_eq!(nl_is_on(&late), Some(true));
        // повторное выключение выключенного ничего не ломает
        let off2 = nl_set_blob(&off, false, 0).unwrap();
        assert_eq!(nl_is_on(&off2), Some(false));
        assert_eq!(off2.len(), off.len());
        // чужой или битый блоб не трогаем
        assert!(nl_is_on(&[1, 2, 3]).is_none());
        assert!(nl_set_blob(&on[..20], true, 0).is_none());
        let mut bad = on.clone();
        bad[19] = 0x00;
        assert!(nl_is_on(&bad).is_none());
        // varint туда и обратно
        for v in [0u64, 1, 127, 128, 300, 1_793_000_000, u32::MAX as u64 * 3] {
            let mut b = Vec::new();
            put_varint(&mut b, v);
            let mut i = 0;
            assert_eq!(read_varint(&b, &mut i), Some(v));
            assert_eq!(i, b.len());
        }
    }

    /// Только чтение: поддерживается ли FocusSessionManager на этом ПК, ночной свет из реестра.
    #[test]
    fn ccenter_focus_and_night_probe() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let sup = windows::UI::Shell::FocusSessionManager::IsSupported();
        let st = focus_probe(false);
        crate::log(&format!("ccenter тест: FocusSessionManager.IsSupported={sup:?}, состояние {st}, ночной свет {:?}", night_state()));
        println!("FocusSessionManager.IsSupported={sup:?} state={st} night={:?}", night_state());
        assert!(st != F_UNKNOWN);
    }

    #[test]
    fn ccenter_policy_config_interface() {
        // vtable: IUnknown (3) + 12 методов; объект создаётся, но ничего не меняем
        assert_eq!(std::mem::size_of::<policy::IPolicyConfig_Vtbl>(), 15 * std::mem::size_of::<usize>());
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let pc: Result<IPolicyConfig> = CoCreateInstance(&CLSID_POLICY_CONFIG, None, CLSCTX_ALL);
            assert!(pc.is_ok(), "IPolicyConfig: {:?}", pc.err());
        }
    }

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

    /// Обложка-заглушка: градиент (для вида мини-плеера).
    fn fake_cover() -> crate::media::Cover {
        let side = 112u32;
        let mut px = vec![0u8; (side * side * 4) as usize];
        for y in 0..side {
            for x in 0..side {
                let i = ((y * side + x) * 4) as usize;
                px[i] = (120 + x) as u8;
                px[i + 1] = (40 + y) as u8;
                px[i + 2] = (200 - x / 2) as u8;
                px[i + 3] = 255;
            }
        }
        crate::media::Cover { gen: 7, w: side, h: side, pixels: px }
    }

    /// Панели в скрытое окно, PNG в папку проекта. Громкость, устройства, радио, яркость, ночной свет
    /// только читаются. Второй вид центра управления: как на ноутбуке (адаптеры и два дисплея).
    #[test]
    fn ccenter_preview_png() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let hinst: HINSTANCE = GetModuleHandleW(None).expect("module").into();
            assert!(register_class(hinst));
            let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let (mon, _) = monitor_info(hmon);
            let s = 1.25;
            let dir = env!("CARGO_MANIFEST_DIR");
            // состояние радио/яркости/фокусирования как есть на этом ПК (только чтение)
            let (wifi, bt) = probe_radios().unwrap_or((R_UNKNOWN, R_UNKNOWN));
            let (mut targets, disps, total) = probe_displays();
            let ndisp = disps.len();
            free_targets(&mut targets);
            let focus = focus_probe(false);
            crate::log(&format!("ccenter тест: радио wifi={wifi} bt={bt}, дисплеев с яркостью {ndisp} {disps:?} из {total}, фокус {focus}, ночной свет {:?}", night_state()));
            let devices = output_devices();
            let vol = volume();
            crate::log(&format!("ccenter тест: устройств вывода {}, громкость {:?}", devices.len(), vol));

            let real = || {
                RADIOS.store(wifi | (bt << 8), Ordering::Release);
                BRIGHT.store(if ndisp > 0 { B_OK } else { B_NONE }, Ordering::Release);
                *DISPS.lock().unwrap() = disps.clone();
                MON_COUNT.store(total, Ordering::Release);
                FOCUS.store(focus, Ordering::Release);
            };
            let laptop = || {
                RADIOS.store(R_ON | (R_OFF << 8), Ordering::Release);
                BRIGHT.store(B_OK, Ordering::Release);
                *DISPS.lock().unwrap() = vec![Disp { num: 1, value: 72 }, Disp { num: 2, value: 35 }];
                MON_COUNT.store(2, Ordering::Release);
                FOCUS.store(F_ON, Ordering::Release);
            };
            let cases: [(Kind, &str, bool); 4] = [
                (Kind::Volume, "preview_cc_volume.png", false),
                (Kind::Control, "preview_cc_control.png", false),
                (Kind::Control, "preview_cc_control_laptop.png", true),
                (Kind::Calendar, "preview_cc_calendar.png", false),
            ];
            for (kind, name, lap) in cases {
                if lap {
                    laptop();
                } else {
                    real();
                }
                let devs = if kind == Kind::Volume { devices.clone() } else { Vec::new() };
                let lay = ctrl_layout_for(radios(), bright().1.len());
                let (pw, ph) = panel_size(kind, devs.len(), &lay, false);
                let (wx, wy, ww, wh, ax) = place(mon.right - 200, mon.top + 30, mon, s, pw, ph);
                let hwnd = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP, CLASS, w!("AquaShell CC Test"), WS_POPUP, wx, wy, ww, wh, None, None, Some(hinst), None).expect("окно");
                assert!(!IsWindowVisible(hwnd).as_bool());
                let mut st = St::new(hwnd, kind, s, hmon, mon, (ww, wh), ax, true, Bg::Wallpaper, devs, radios(), bright(), false).expect("состояние");
                assert_eq!((st.pw, st.ph), (pw, ph));
                st.op.snap(1.0);
                st.sc.snap(1.0);
                match kind {
                    Kind::Volume => {
                        if !st.devices.is_empty() {
                            st.set_hover(Some(Hit::Device(st.devices.len().min(2) - 1)));
                            let i = Hit::Device(st.devices.len().min(2) - 1).idx();
                            st.hov[i].snap(1.0);
                        }
                    }
                    Kind::Control => {
                        st.media = Some(MediaState {
                            has_session: true,
                            playing: true,
                            title: "Последний вагон".into(),
                            artist: "Исполнитель для превью".into(),
                            cover: Some(fake_cover()),
                            ..Default::default()
                        });
                        st.sync_cover();
                        if lap {
                            st.night = Some(true);
                            st.night_k.snap(1.0);
                            st.hov[Hit::Mixer.idx()].snap(1.0);
                        } else {
                            // ручка громкости в состоянии «тянут»: видна стеклянная линза
                            st.press[Hit::VolSlider.idx()].snap(1.0);
                            st.hov[Hit::VolSlider.idx()].snap(1.0);
                        }
                    }
                    Kind::Calendar => {
                        st.hov[Hit::MonthNext.idx()].snap(1.0);
                    }
                }
                // полностью открытое состояние, все пружины на месте
                for sp in st.springs_mut() {
                    let t = sp.target;
                    sp.snap(t);
                }
                assert!(st.render(false), "кадр не нарисовался");
                let res = st.res.as_ref().expect("ресурсы");
                let px = read_back(&res.g);
                let (cw, ch) = (res.g.w, res.g.h);
                let at = |x: u32, y: u32| px[((y * cw + x) * 4 + 3) as usize];
                assert!(at(cw / 2, ch / 2) > 240, "центр панели alpha {}", at(cw / 2, ch / 2));
                assert!(at(0, 0) < 8, "угол окна должен быть прозрачным");
                save_png(&px, cw, ch, &format!("{dir}\\{name}"));
                // попадание мышью: из логических координат в физические и обратно
                let (lx, ly) = st.to_logical(cw as i32 / 2, ch as i32 / 2);
                assert!((lx - pw / 2.0).abs() < 1.5 && (ly - ph / 2.0).abs() < 1.5, "to_logical {lx},{ly}");
                // посреди появления (масштаб 0.96 от якоря): обратное преобразование совпадает с отрисовкой
                st.sc.snap(0.96);
                let k = 0.96;
                let sk = s * k;
                let ox = st.anchor.0 * (1.0 - k) + sk * MARGIN;
                let oy = st.anchor.1 * (1.0 - k) + sk * MARGIN;
                let (lx, ly) = st.to_logical((ox + 100.0 * sk).round() as i32, (oy + 40.0 * sk).round() as i32);
                assert!((lx - 100.0).abs() < 1.0 && (ly - 40.0).abs() < 1.0, "to_logical при k=0.96: {lx},{ly}");
                drop(st);
                let _ = DestroyWindow(hwnd);
            }
            real();
        }
    }
}
