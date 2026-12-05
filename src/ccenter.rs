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
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Variant::*;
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

/// Какую панель открыть.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Volume,
    Control,
    Calendar,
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
const MARGIN: f32 = 6.0;
const RADIUS: f32 = 14.0;
const LIQUID: f32 = 0.30;
/// кадров захвата фона в секунду, пока панель открыта
const IDLE_FPS: u32 = 4;
/// отступ панели от низа строки меню и от края монитора
const GAP: f32 = 6.0;
/// повторный open того же вида сразу после закрытия потерей фокуса: это тот же клик по значку
const TOGGLE_GUARD: Duration = Duration::from_millis(350);

const BLUE: (f32, f32, f32) = (0.039, 0.518, 1.0);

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

// Центр управления
const CW: f32 = 300.0;
const C_NET: D2D_RECT_F = D2D_RECT_F { left: 10.0, top: 10.0, right: 138.0, bottom: 114.0 };
const C_WIFI: D2D_RECT_F = D2D_RECT_F { left: 10.0, top: 10.0, right: 138.0, bottom: 62.0 };
const C_BT: D2D_RECT_F = D2D_RECT_F { left: 10.0, top: 62.0, right: 138.0, bottom: 114.0 };
const C_FOCUS: D2D_RECT_F = D2D_RECT_F { left: 146.0, top: 10.0, right: 290.0, bottom: 58.0 };
const C_NIGHT: D2D_RECT_F = D2D_RECT_F { left: 146.0, top: 66.0, right: 290.0, bottom: 114.0 };
const C_DISP: D2D_RECT_F = D2D_RECT_F { left: 10.0, top: 122.0, right: 290.0, bottom: 184.0 };
const C_SND: D2D_RECT_F = D2D_RECT_F { left: 10.0, top: 192.0, right: 290.0, bottom: 254.0 };
const C_MEDIA: D2D_RECT_F = D2D_RECT_F { left: 10.0, top: 262.0, right: 290.0, bottom: 330.0 };
const C_DISP_SL: (f32, f32, f32) = (26.0, 274.0, 164.0);
const C_SND_SL: (f32, f32, f32) = (26.0, 236.0, 234.0);
const C_MUTE: (f32, f32) = (264.0, 234.0);
const C_COVER: D2D_RECT_F = D2D_RECT_F { left: 22.0, top: 274.0, right: 66.0, bottom: 318.0 };
const C_BTN_Y: f32 = 296.0;
const C_BTN_X: [f32; 3] = [208.0, 238.0, 268.0];
const CH: f32 = 340.0;

// Календарь
const KW: f32 = 284.0;
const K_MONTH_Y: (f32, f32) = (66.0, 92.0);
const K_PREV: D2D_RECT_F = D2D_RECT_F { left: KW - 78.0, top: 64.0, right: KW - 47.0, bottom: 94.0 };
const K_NEXT: D2D_RECT_F = D2D_RECT_F { left: KW - 45.0, top: 64.0, right: KW - 14.0, bottom: 94.0 };
const K_HEAD_Y: f32 = 100.0;
const K_GRID_X: f32 = 16.0;
const K_GRID_Y: f32 = 122.0;
const K_CELL_W: f32 = (KW - 32.0) / 7.0;
const K_CELL_H: f32 = 32.0;
const KH: f32 = K_GRID_Y + 6.0 * K_CELL_H + 10.0;

const MONTHS_NOM: [&str; 12] = ["Январь", "Февраль", "Март", "Апрель", "Май", "Июнь", "Июль", "Август", "Сентябрь", "Октябрь", "Ноябрь", "Декабрь"];
const MONTHS_GEN: [&str; 12] = ["января", "февраля", "марта", "апреля", "мая", "июня", "июля", "августа", "сентября", "октября", "ноября", "декабря"];
const WEEKDAYS: [&str; 7] = ["понедельник", "вторник", "среда", "четверг", "пятница", "суббота", "воскресенье"];
const WD_SHORT: [&str; 7] = ["Пн", "Вт", "Ср", "Чт", "Пт", "Сб", "Вс"];

// значки Segoe Fluent Icons / MDL2
const G_MUTE: u16 = 0xE74F;
const G_VOL: [u16; 4] = [0xE992, 0xE993, 0xE994, 0xE995];
const G_SPEAKER: u16 = 0xE7F5;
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
const G_SETTINGS: u16 = 0xE713;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hit {
    Mute,
    VolSlider,
    SoundSettings,
    Wifi,
    Bluetooth,
    Focus,
    Night,
    Bright,
    Prev,
    Toggle,
    Next,
    MonthPrev,
    MonthNext,
    Today,
    Device(usize),
}

const N_HIT: usize = 14 + MAX_DEV;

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
            Hit::Bright => 7,
            Hit::Prev => 8,
            Hit::Toggle => 9,
            Hit::Next => 10,
            Hit::MonthPrev => 11,
            Hit::MonthNext => 12,
            Hit::Today => 13,
            Hit::Device(i) => 14 + i.min(MAX_DEV - 1),
        }
    }

    fn is_slider(self) -> bool {
        matches!(self, Hit::VolSlider | Hit::Bright)
    }
}

thread_local! {
    static STATE: RefCell<Option<St>> = const { RefCell::new(None) };
    static CLASS_OK: Cell<bool> = const { Cell::new(false) };
    /// сообщения, пришедшие, пока состояние было занято: 1 фон, 2 звук, 4 фоновые проверки, 8 медиа
    static LOST: Cell<u8> = const { Cell::new(0) };
    /// последнее закрытие потерей фокуса: (вид, когда)
    static LAST_DEACT: Cell<Option<(Kind, Instant)>> = const { Cell::new(None) };
    /// режим «видно на скриншотах» (dock_visible=1): фон из обоев
    static VISIBLE: Cell<Option<bool>> = const { Cell::new(None) };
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
    AUDIO_DIRTY.store(true, Ordering::Release);
    DEVICES_DIRTY.store(true, Ordering::Release);
}

fn encode_level(v: f32, mute: bool) -> u32 {
    (v.clamp(0.0, 1.0) * 1000.0).round() as u32 | if mute { 1 << 31 } else { 0 }
}

fn decode_level(x: u32) -> (f32, bool) {
    ((x & 0x7fff_ffff) as f32 / 1000.0, x & (1 << 31) != 0)
}

#[implement(IAudioEndpointVolumeCallback)]
struct VolCb;

impl IAudioEndpointVolumeCallback_Impl for VolCb_Impl {
    fn OnNotify(&self, pnotify: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> Result<()> {
        unsafe {
            if let Some(d) = pnotify.as_ref() {
                LEVEL.store(encode_level(d.fMasterVolume, d.bMuted.as_bool()), Ordering::Release);
                post_panel(WM_CC_AUDIO);
            }
        }
        Ok(())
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
                    LEVEL.store(encode_level(v, m), Ordering::Release);
                    HAS_OUTPUT.store(true, Ordering::Release);
                    self.ep = Some(ep);
                    self.cb = Some(cb);
                    self.default_id = id;
                }
                Err(_) => {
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
    if !HAS_OUTPUT.load(Ordering::Acquire) {
        return (0.0, false);
    }
    decode_level(LEVEL.load(Ordering::Acquire))
}

fn set_volume(v: f32, unmute: bool) {
    with_audio(|a| unsafe {
        if let Some(ep) = &a.ep {
            let v = v.clamp(0.0, 1.0);
            let _ = ep.SetMasterVolumeLevelScalar(v, std::ptr::null());
            let (_, m) = decode_level(LEVEL.load(Ordering::Acquire));
            let mute = if unmute && m && v > 0.0 {
                let _ = ep.SetMute(false, std::ptr::null());
                false
            } else {
                m
            };
            LEVEL.store(encode_level(v, mute), Ordering::Release);
        }
    });
}

fn set_mute(m: bool) {
    with_audio(|a| unsafe {
        if let Some(ep) = &a.ep {
            let _ = ep.SetMute(m, std::ptr::null());
            let (v, _) = decode_level(LEVEL.load(Ordering::Acquire));
            LEVEL.store(encode_level(v, m), Ordering::Release);
        }
    });
}

/// Изменить громкость на delta процентов (громче: снимает mute).
pub fn volume_nudge(delta: i32) {
    let (v, _) = volume();
    let nv = ((v * 100.0).round() + delta as f32).clamp(0.0, 100.0) / 100.0;
    set_volume(nv, delta > 0);
}

fn output_devices() -> Vec<Device> {
    with_audio(|a| a.devices()).unwrap_or_default()
}

/// Сделать устройство выводом по умолчанию (консоль и мультимедиа) через IPolicyConfig.
/// Вызов идёт в службу звука (RPC), поэтому в отдельном потоке: зависшая служба не заморозит UI.
fn set_default_device(id: &str) {
    let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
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
        mark_audio_dirty();
        post_panel(WM_CC_AUDIO);
    });
    if let Err(e) = spawned {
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

fn volume_glyph(v: f32, muted: bool) -> u16 {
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

const R_UNKNOWN: u32 = 0;
const R_NONE: u32 = 1;
const R_OFF: u32 = 2;
const R_ON: u32 = 3;

/// состояние Wi-Fi в младшем байте, Bluetooth во втором
static RADIOS: AtomicU32 = AtomicU32::new(0);
static RADIO_BUSY: AtomicBool = AtomicBool::new(false);

fn radios() -> (u32, u32) {
    let r = RADIOS.load(Ordering::Acquire);
    (r & 0xff, (r >> 8) & 0xff)
}

/// Прочитать состояние радио (Windows.Devices.Radios). Блокирует: только в фоновом потоке или в тесте.
fn probe_radios() -> (u32, u32) {
    use windows::Devices::Radios::{Radio, RadioKind, RadioState};
    let (mut wifi, mut bt) = (R_NONE, R_NONE);
    let r = (|| -> Result<()> {
        let list = Radio::GetRadiosAsync()?.join()?;
        for i in 0..list.Size()? {
            let r = list.GetAt(i)?;
            let on = if r.State()? == RadioState::On { R_ON } else { R_OFF };
            match r.Kind()? {
                RadioKind::WiFi => wifi = wifi.max(on),
                RadioKind::Bluetooth => bt = bt.max(on),
                _ => {}
            }
        }
        Ok(())
    })();
    if let Err(e) = r {
        crate::log(&format!("ccenter: радио не прочитались: {e}"));
    }
    (wifi, bt)
}

fn start_radio_probe() {
    if RADIO_BUSY.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = std::thread::Builder::new().name("cc-radios".into()).spawn(|| {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let (w, b) = probe_radios();
        RADIOS.store(w | (b << 8), Ordering::Release);
        RADIO_BUSY.store(false, Ordering::Release);
        post_panel(WM_CC_REFRESH);
        unsafe { CoUninitialize() };
    });
    if spawned.is_err() {
        RADIO_BUSY.store(false, Ordering::Release);
    }
}

// ---------------- яркость: DDC/CI для мониторов, WMI для ноутбука ----------------

const B_PROBING: u32 = 0;
const B_NONE: u32 = 1;
const B_OK: u32 = 2;

/// (состояние << 8) | яркость 0..100
static BRIGHT: AtomicU32 = AtomicU32::new(0);
static BRIGHT_TX: Mutex<Option<Sender<BCmd>>> = Mutex::new(None);

enum BCmd {
    Probe,
    Set(u32),
}

fn bright() -> (u32, f32) {
    let b = BRIGHT.load(Ordering::Acquire);
    (b >> 8, (b & 0xff) as f32 / 100.0)
}

fn bright_send(c: BCmd) {
    let Ok(mut g) = BRIGHT_TX.lock() else { return };
    if g.is_none() {
        let (tx, rx) = channel::<BCmd>();
        let ok = std::thread::Builder::new().name("cc-brightness".into()).spawn(move || bright_thread(rx)).is_ok();
        if !ok {
            BRIGHT.store(B_NONE << 8, Ordering::Release);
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

unsafe extern "system" fn enum_mon(h: HMONITOR, _: HDC, _: *mut RECT, l: LPARAM) -> BOOL {
    let v = &mut *(l.0 as *mut Vec<HMONITOR>);
    v.push(h);
    BOOL(1)
}

/// Мониторы с яркостью по DDC/CI. Возвращает поддерживающие и текущую яркость первого (0..100).
fn probe_ddc() -> (Vec<Ddc>, Option<u32>) {
    let mut found = Vec::new();
    let mut first = None;
    unsafe {
        let mut mons: Vec<HMONITOR> = Vec::new();
        let _ = EnumDisplayMonitors(None, None, Some(enum_mon), LPARAM(&mut mons as *mut _ as isize));
        for h in mons {
            let mut n = 0u32;
            if GetNumberOfPhysicalMonitorsFromHMONITOR(h, &mut n).is_err() || n == 0 {
                continue;
            }
            let mut arr = vec![PHYSICAL_MONITOR::default(); n as usize];
            if GetPhysicalMonitorsFromHMONITOR(h, &mut arr).is_err() {
                continue;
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
    }
    (found, first)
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

fn bright_thread(rx: Receiver<BCmd>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let mut ddc: Vec<Ddc> = Vec::new();
    let mut wmi: Option<Wmi> = None;
    let mut last_write: Option<Instant> = None;
    let free = |d: &mut Vec<Ddc>| {
        if !d.is_empty() {
            let arr: Vec<PHYSICAL_MONITOR> = d.iter().map(|x| x.mon).collect();
            unsafe {
                let _ = DestroyPhysicalMonitors(&arr);
            }
            d.clear();
        }
    };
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
        // склеиваем очередь: важен только последний Set
        let mut probe = std::mem::take(&mut pending_probe);
        let mut set = None;
        let mut absorb = |c: BCmd| match c {
            BCmd::Probe => probe = true,
            BCmd::Set(v) => set = Some(v),
        };
        if let Some(c) = first {
            absorb(c);
        }
        while let Ok(c) = rx.try_recv() {
            absorb(c);
        }
        if probe {
            free(&mut ddc);
            let (found, cur) = probe_ddc();
            ddc = found;
            wmi = None;
            let mut value = cur;
            if let Some((w, c)) = wmi_connect() {
                value = value.or(Some(c));
                wmi = Some(w);
            }
            let state = if ddc.is_empty() && wmi.is_none() { B_NONE } else { B_OK };
            let old = BRIGHT.load(Ordering::Acquire) & 0xff;
            BRIGHT.store((state << 8) | value.unwrap_or(old).min(100), Ordering::Release);
            post_panel(WM_CC_REFRESH);
        }
        if let Some(mut p) = set {
            // не чаще 10 раз в секунду: ждём, а за это время могло прийти новое значение
            if let Some(t) = last_write {
                let el = t.elapsed();
                if el < Duration::from_millis(100) {
                    std::thread::sleep(Duration::from_millis(100) - el);
                }
            }
            while let Ok(c) = rx.try_recv() {
                match c {
                    BCmd::Set(v) => p = v,
                    BCmd::Probe => pending_probe = true,
                }
            }
            let p = p.min(100);
            for d in &ddc {
                let v = d.min + (d.max - d.min) * p / 100;
                unsafe {
                    let _ = SetMonitorBrightness(d.mon.hPhysicalMonitor, v);
                }
            }
            if let Some(w) = &wmi {
                if !wmi_set(w, p) {
                    crate::log("ccenter: WMI яркость не записалась");
                }
            }
            last_write = Some(Instant::now());
            if BRIGHT.load(Ordering::Acquire) >> 8 == B_OK {
                BRIGHT.store((B_OK << 8) | p, Ordering::Release);
            }
        }
    }
    free(&mut ddc);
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
fn month_grid(y: i32, m: i32) -> [(i32, bool); 42] {
    let first = weekday_mon0(y, m, 1);
    let dim = days_in_month(y, m);
    let (py, pm) = if m == 1 { (y - 1, 12) } else { (y, m - 1) };
    let pdim = days_in_month(py, pm);
    let mut out = [(0, false); 42];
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

fn panel_size(kind: Kind, ndev: usize) -> (f32, f32) {
    match kind {
        Kind::Volume => {
            let rows = ndev.clamp(1, MAX_DEV) as f32;
            (VW, V_DEV_TOP + rows * V_DEV_H + 10.0 + 32.0 + 6.0)
        }
        Kind::Control => (CW, CH),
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

fn v_settings_rect(ndev: usize) -> D2D_RECT_F {
    let y = v_sep2(ndev) + 5.0;
    rect(6.0, y, VW - 6.0, y + 32.0)
}

fn circle_rect(c: (f32, f32), r: f32) -> D2D_RECT_F {
    rect(c.0 - r, c.1 - r, c.0 + r, c.1 + r)
}

fn slider_zone(x0: f32, x1: f32, cy: f32) -> D2D_RECT_F {
    rect(x0 - 10.0, cy - 13.0, x1 + 10.0, cy + 13.0)
}

/// Зоны попадания панели (логические координаты), сверху вниз.
fn zones(kind: Kind, ndev: usize) -> Vec<(Hit, D2D_RECT_F)> {
    let mut z = Vec::new();
    match kind {
        Kind::Volume => {
            z.push((Hit::Mute, circle_rect(V_MUTE, 15.0)));
            z.push((Hit::VolSlider, slider_zone(V_SL_X0, V_SL_X1, V_SL_Y)));
            for i in 0..ndev.min(MAX_DEV) {
                z.push((Hit::Device(i), v_dev_rect(i)));
            }
            z.push((Hit::SoundSettings, v_settings_rect(ndev)));
        }
        Kind::Control => {
            z.push((Hit::Wifi, C_WIFI));
            z.push((Hit::Bluetooth, C_BT));
            z.push((Hit::Focus, C_FOCUS));
            z.push((Hit::Night, C_NIGHT));
            z.push((Hit::Bright, slider_zone(C_DISP_SL.0, C_DISP_SL.1, C_DISP_SL.2)));
            z.push((Hit::Mute, circle_rect(C_MUTE, 15.0)));
            z.push((Hit::VolSlider, slider_zone(C_SND_SL.0, C_SND_SL.1, C_SND_SL.2)));
            for (i, h) in [Hit::Prev, Hit::Toggle, Hit::Next].into_iter().enumerate() {
                z.push((h, rect(C_BTN_X[i] - 14.0, C_BTN_Y - 16.0, C_BTN_X[i] + 14.0, C_BTN_Y + 16.0)));
            }
        }
        Kind::Calendar => {
            z.push((Hit::Today, rect(10.0, 6.0, KW - 90.0, 60.0)));
            z.push((Hit::MonthPrev, K_PREV));
            z.push((Hit::MonthNext, K_NEXT));
        }
    }
    z
}

fn inside(rc: D2D_RECT_F, x: f32, y: f32) -> bool {
    x >= rc.left && x < rc.right && y >= rc.top && y < rc.bottom
}

fn inflate(rc: D2D_RECT_F, dx: f32, dy: f32) -> D2D_RECT_F {
    rect(rc.left - dx, rc.top - dy, rc.right + dx, rc.bottom + dy)
}

fn hit_test(kind: Kind, ndev: usize, x: f32, y: f32) -> Option<Hit> {
    zones(kind, ndev).into_iter().find(|(_, rc)| inside(*rc, x, y)).map(|(h, _)| h)
}

/// (x0, x1, cy) дорожки ползунка в этой панели.
fn slider_track(kind: Kind, h: Hit) -> (f32, f32, f32) {
    match (kind, h) {
        (Kind::Volume, _) => (V_SL_X0, V_SL_X1, V_SL_Y),
        (_, Hit::Bright) => C_DISP_SL,
        _ => C_SND_SL,
    }
}

/// Рамка окна для панели: правый край у anchor_right_x (не за краем монитора), верх под строкой меню.
/// Возвращает (левый, верхний угол окна, ширина, высота окна, якорь появления x в координатах окна).
fn place(anchor_right_x: i32, top_y: i32, mon: RECT, s: f32, pw: f32, ph: f32) -> (i32, i32, i32, i32, f32) {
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

struct Fonts {
    title: IDWriteTextFormat,
    text: IDWriteTextFormat,
    text_b: IDWriteTextFormat,
    small: IDWriteTextFormat,
    small_r: IDWriteTextFormat,
    label: IDWriteTextFormat,
    big: IDWriteTextFormat,
    cal: IDWriteTextFormat,
    cal_b: IDWriteTextFormat,
    wd: IDWriteTextFormat,
    icon: IDWriteTextFormat,
    icon_l: IDWriteTextFormat,
    icon_s: IDWriteTextFormat,
}

struct Res {
    g: Gfx,
    glass: Option<DockGlass>,
    backdrop: Option<Backdrop>,
    brush: ID2D1SolidColorBrush,
    rim: ID2D1LinearGradientBrush,
    panel: ID2D1PathGeometry1,
    f: Fonts,
    /// обложка трека: (поколение, кисть с картинкой 112x112)
    cover: Option<(u64, ID2D1BitmapBrush1, u32)>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Bg {
    /// снимок экрана до показа окна, живой захват позже
    Screen,
    /// обои (режим «видно на скриншотах», тесты)
    Wallpaper,
    /// живой захват сразу (окно уже видно: пересборка)
    Live,
}

fn icon_family() -> PCWSTR {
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

/// Контур панели как в шейдере: суперэллипс степени 4.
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
        let n = 12;
        let mut pts = Vec::with_capacity(4 * (n + 1));
        for (cx, cy, a0) in corners {
            for i in 0..=n {
                let a = a0 + std::f32::consts::FRAC_PI_2 * i as f32 / n as f32;
                let (sn, cs) = a.sin_cos();
                pts.push(Vector2 { x: cx + r * cs.signum() * cs.abs().sqrt(), y: cy + r * sn.signum() * sn.abs().sqrt() });
            }
        }
        sink.BeginFigure(pts[0], D2D1_FIGURE_BEGIN_FILLED);
        sink.AddLines(&pts[1..]);
        sink.EndFigure(D2D1_FIGURE_END_CLOSED);
        sink.Close()?;
        Ok(geo)
    }
}

fn window_rect(hwnd: HWND) -> RECT {
    let mut wr = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut wr);
    }
    wr
}

impl Res {
    #[allow(clippy::too_many_arguments)]
    fn new(hwnd: HWND, w: i32, h: i32, pw: f32, ph: f32, hmon: HMONITOR, mon: RECT, bg: Bg) -> Result<Res> {
        let g = Gfx::new(hwnd, w as u32, h as u32)?;
        let glass = match DockGlass::new(&g) {
            Ok(gl) => Some(gl),
            Err(e) => {
                crate::log(&format!("ccenter: стекло недоступно, рисую простую панель: {e}"));
                None
            }
        };
        let mut backdrop = None;
        if let Some(gl) = &glass {
            let wr = window_rect(hwnd);
            match bg {
                Bg::Screen => {
                    if !gl.backdrop_from_screen(&g, wr.left, wr.top) {
                        gl.backdrop_from_wallpaper(&g, mon, wr);
                    }
                }
                Bg::Wallpaper => {
                    gl.backdrop_from_wallpaper(&g, mon, wr);
                }
                Bg::Live => {
                    gl.backdrop_from_wallpaper(&g, mon, wr);
                    match Backdrop::start(&g, hmon, mon, hwnd) {
                        Ok(b) => {
                            b.set_fps(IDLE_FPS);
                            backdrop = Some(b);
                        }
                        Err(e) => crate::log(&format!("ccenter: захват фона не работает: {e}")),
                    }
                }
            }
        }
        let d = &g.d2d;
        let brush = unsafe { d.CreateSolidColorBrush(&color(1.0, 1.0, 1.0, 1.0), None)? };
        let rim = unsafe {
            let stops = [
                D2D1_GRADIENT_STOP { position: 0.0, color: color(1.0, 1.0, 1.0, 0.24) },
                D2D1_GRADIENT_STOP { position: 0.5, color: color(1.0, 1.0, 1.0, 0.07) },
                D2D1_GRADIENT_STOP { position: 1.0, color: color(1.0, 1.0, 1.0, 0.04) },
            ];
            let coll = d.CreateGradientStopCollection(&stops, D2D1_COLOR_SPACE_SRGB, D2D1_COLOR_SPACE_SRGB, D2D1_BUFFER_PRECISION_8BPC_UNORM, D2D1_EXTEND_MODE_CLAMP, D2D1_COLOR_INTERPOLATION_MODE_STRAIGHT)?;
            let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES { startPoint: Vector2 { x: 0.0, y: 0.0 }, endPoint: Vector2 { x: 0.0, y: 1.0 } };
            d.CreateLinearGradientBrush(&props, None, &coll)?
        };
        let panel = squircle(&g.d2d_factory, rect(0.0, 0.0, pw, ph), RADIUS)?;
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
            big: text_format(dw, disp, DWRITE_FONT_WEIGHT_SEMI_BOLD, 22.0, lead)?,
            cal: text_format(dw, text, DWRITE_FONT_WEIGHT_NORMAL, 13.0, center)?,
            cal_b: text_format(dw, text, DWRITE_FONT_WEIGHT_SEMI_BOLD, 13.0, center)?,
            wd: text_format(dw, text, DWRITE_FONT_WEIGHT_SEMI_BOLD, 11.0, center)?,
            icon: text_format(dw, icons, DWRITE_FONT_WEIGHT_NORMAL, 14.0, center)?,
            icon_l: text_format(dw, icons, DWRITE_FONT_WEIGHT_NORMAL, 16.0, center)?,
            icon_s: text_format(dw, icons, DWRITE_FONT_WEIGHT_NORMAL, 12.0, center)?,
        };
        Ok(Res { g, glass, backdrop, brush, rim, panel, f, cover: None })
    }

    fn color(&self, c: D2D1_COLOR_F) -> &ID2D1SolidColorBrush {
        unsafe { self.brush.SetColor(&c) };
        &self.brush
    }

    fn fill_rr(&self, rc: D2D_RECT_F, r: f32, c: D2D1_COLOR_F) {
        let rr = D2D1_ROUNDED_RECT { rect: rc, radiusX: r, radiusY: r };
        unsafe { self.g.d2d.FillRoundedRectangle(&rr, self.color(c)) };
    }

    /// Кромка стекла: светлее сверху. lw: 1 физический пиксель в логических.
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

    fn circle(&self, cx: f32, cy: f32, r: f32, c: D2D1_COLOR_F) {
        let e = D2D1_ELLIPSE { point: Vector2 { x: cx, y: cy }, radiusX: r, radiusY: r };
        unsafe { self.g.d2d.FillEllipse(&e, self.color(c)) };
    }

    fn line(&self, x0: f32, y0: f32, x1: f32, y1: f32, c: D2D1_COLOR_F, w: f32) {
        unsafe { self.g.d2d.DrawLine(Vector2 { x: x0, y: y0 }, Vector2 { x: x1, y: y1 }, self.color(c), w, None) };
    }

    fn text(&self, s: &str, f: &IDWriteTextFormat, rc: D2D_RECT_F, c: D2D1_COLOR_F) {
        let t: Vec<u16> = s.encode_utf16().collect();
        unsafe { self.g.d2d.DrawText(&t, f, &rc, self.color(c), D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL) };
    }

    fn glyph(&self, g: u16, f: &IDWriteTextFormat, rc: D2D_RECT_F, c: D2D1_COLOR_F) {
        unsafe { self.g.d2d.DrawText(&[g], f, &rc, self.color(c), D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL) };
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

fn retune(sp: &Spring, response: f32, damping: f32, target: f32) -> Spring {
    let mut n = Spring::unit(sp.value, response, damping);
    n.velocity = sp.velocity;
    n.target = target;
    n
}

fn pct(v: f32) -> String {
    format!("{}%", (v.clamp(0.0, 1.0) * 100.0).round() as i32)
}

// ---------------- состояние окна ----------------

/// Действия вне заимствования состояния (они синхронно шлют сообщения окну или ходят в COM).
#[derive(Default)]
struct Post {
    capture: Option<bool>,
    destroy: bool,
    rebuild: bool,
    uri: Option<&'static str>,
    restore_fg: Option<HWND>,
    set_default: Option<String>,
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
    /// живой захват фона ещё не запущен (запустим, когда закончится появление)
    want_live: bool,
    // пружины
    op: Spring,
    sc: Spring,
    hov: [Spring; N_HIT],
    press: [Spring; N_HIT],
    vol_t: Spring,
    bright_t: Spring,
    mute_k: Spring,
    month_dx: Spring,
    month_a: Spring,
    // ввод
    mouse: Option<(f32, f32)>,
    hover: Option<Hit>,
    pressed: Option<Hit>,
    drag: Option<Hit>,
    tracking: bool,
    closing: bool,
    need_frame: bool,
    backdrop_fresh: bool,
    last_frame: Instant,
    // данные
    devices: Vec<Device>,
    vol: (f32, bool),
    has_output: bool,
    media: Option<MediaState>,
    radios: (u32, u32),
    bright: (u32, f32),
    cal: (i32, i32),
}

impl St {
    #[allow(clippy::too_many_arguments)]
    fn new(hwnd: HWND, kind: Kind, s: f32, hmon: HMONITOR, mon: RECT, win: (i32, i32), anchor_x: f32, visible: bool, bg: Bg, devices: Vec<Device>) -> Result<St> {
        let (pw, ph) = panel_size(kind, devices.len());
        let res = Res::new(hwnd, win.0, win.1, pw, ph, hmon, mon, bg)?;
        let vol = volume();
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
            want_live: bg == Bg::Screen,
            op: Spring::unit(0.0, 0.30, 0.86),
            sc: Spring::unit(0.96, 0.32, 0.80),
            hov: [Spring::unit(0.0, 0.18, 1.0); N_HIT],
            press: [Spring::unit(0.0, 0.14, 0.72); N_HIT],
            vol_t: Spring::unit(vol.0, 0.16, 0.95),
            bright_t: Spring::unit(bright().1, 0.16, 0.95),
            mute_k: Spring::unit(if vol.1 { 1.0 } else { 0.0 }, 0.22, 0.9),
            month_dx: Spring::apple(0.0, 0.32, 0.88),
            month_a: Spring::unit(1.0, 0.26, 1.0),
            mouse: None,
            hover: None,
            pressed: None,
            drag: None,
            tracking: false,
            closing: false,
            need_frame: true,
            backdrop_fresh: false,
            last_frame: Instant::now(),
            devices,
            vol,
            has_output: HAS_OUTPUT.load(Ordering::Acquire),
            media: None,
            radios: radios(),
            bright: bright(),
            cal: (y, m),
        };
        st.op.set(1.0);
        st.sc.set(1.0);
        if kind == Kind::Control {
            st.media = crate::media::snapshot();
            st.sync_cover();
        }
        Ok(st)
    }

    fn ndev(&self) -> usize {
        self.devices.len()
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
        self.drag = None;
        self.pressed = None;
        post.capture = Some(false);
        self.need_frame = true;
    }

    fn reopen(&mut self) {
        if self.closing {
            self.closing = false;
            self.op = retune(&self.op, 0.30, 0.86, 1.0);
            self.sc = retune(&self.sc, 0.32, 0.80, 1.0);
            self.need_frame = true;
        }
    }

    fn springs(&self) -> impl Iterator<Item = &Spring> {
        [&self.op, &self.sc, &self.vol_t, &self.bright_t, &self.mute_k, &self.month_dx, &self.month_a].into_iter().chain(self.hov.iter()).chain(self.press.iter())
    }

    fn springs_mut(&mut self) -> impl Iterator<Item = &mut Spring> {
        [&mut self.op, &mut self.sc, &mut self.vol_t, &mut self.bright_t, &mut self.mute_k, &mut self.month_dx, &mut self.month_a]
            .into_iter()
            .chain(self.hov.iter_mut())
            .chain(self.press.iter_mut())
    }

    fn wants_frames(&self) -> bool {
        self.need_frame || self.backdrop_fresh || self.closing || (self.want_live && self.op.settled()) || self.springs().any(|s| !s.settled())
    }

    /// Логические координаты панели из клиентских (физических) пикселей окна.
    fn to_logical(&self, x: i32, y: i32) -> (f32, f32) {
        let k = self.sc.value.max(0.5);
        let sk = self.s * k;
        let (ax, ay) = self.anchor;
        ((x as f32 - ax * (1.0 - k)) / sk - MARGIN, (y as f32 - ay * (1.0 - k)) / sk - MARGIN)
    }

    fn inside_panel(&self, x: f32, y: f32) -> bool {
        x >= 0.0 && y >= 0.0 && x < self.pw && y < self.ph
    }

    fn hit(&self, x: f32, y: f32) -> Option<Hit> {
        let h = hit_test(self.kind, self.ndev(), x, y)?;
        // без устройства вывода и без поддержки яркости ползунки неактивны
        match h {
            Hit::Bright if self.bright.0 != B_OK => None,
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

    fn drag_to(&mut self, h: Hit, x: f32) {
        let (x0, x1, _) = slider_track(self.kind, h);
        let t = ((x - x0) / (x1 - x0)).clamp(0.0, 1.0);
        match h {
            Hit::VolSlider => {
                set_volume(t, true);
                self.vol = volume();
                self.vol_t.set(t);
                self.mute_k.set(if self.vol.1 { 1.0 } else { 0.0 });
            }
            Hit::Bright => {
                let p = (t * 100.0).round() as u32;
                if (self.bright.1 * 100.0).round() as u32 != p {
                    self.bright.1 = p as f32 / 100.0;
                    bright_send(BCmd::Set(p));
                }
                self.bright_t.set(t);
            }
            _ => {}
        }
        self.need_frame = true;
    }

    fn page(&mut self, delta: i32) {
        self.cal = add_month(self.cal.0, self.cal.1, delta);
        self.month_dx.snap(26.0 * delta as f32);
        self.month_dx.set(0.0);
        self.month_a.snap(0.0);
        self.month_a.set(1.0);
        self.need_frame = true;
    }

    fn activate(&mut self, h: Hit, post: &mut Post) {
        match h {
            Hit::Mute => {
                let m = !self.vol.1;
                set_mute(m);
                self.vol = volume();
                self.mute_k.set(if self.vol.1 { 1.0 } else { 0.0 });
            }
            Hit::Device(i) => {
                if let Some(d) = self.devices.get(i) {
                    if !d.default {
                        post.set_default = Some(d.id.clone());
                        for (k, d) in self.devices.iter_mut().enumerate() {
                            d.default = k == i;
                        }
                    }
                }
            }
            Hit::SoundSettings => {
                post.uri = Some("ms-settings:sound");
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
                post.uri = Some("ms-settings:quiethours");
                self.close_quiet(post);
            }
            Hit::Night => {
                post.uri = Some("ms-settings:nightlight");
                self.close_quiet(post);
            }
            Hit::Prev => crate::media::command(Cmd::Prev),
            Hit::Next => crate::media::command(Cmd::Next),
            Hit::Toggle => {
                crate::media::command(Cmd::Toggle);
                if let Some(m) = self.media.as_mut() {
                    m.playing = !m.playing;
                }
            }
            Hit::MonthPrev => self.page(-1),
            Hit::MonthNext => self.page(1),
            Hit::Today => {
                let (y, m, _) = today();
                if (y, m) != self.cal {
                    let delta = (y * 12 + m) - (self.cal.0 * 12 + self.cal.1);
                    self.page(delta.signum());
                    self.cal = (y, m);
                }
            }
            Hit::VolSlider | Hit::Bright => {}
        }
        self.need_frame = true;
    }

    fn end_drag(&mut self) {
        if let Some(h) = self.drag.take() {
            self.press[h.idx()].set(0.0);
            self.need_frame = true;
        }
    }

    /// Перечитать звук после уведомления. true: число устройств поменялось (нужна пересборка окна).
    fn refresh_audio(&mut self) -> bool {
        // список устройств перечитываем только после смены устройств, а не на каждый шаг громкости
        let devices_changed = DEVICES_DIRTY.swap(false, Ordering::AcqRel);
        self.vol = volume();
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

    fn refresh_bg_probes(&mut self) {
        self.radios = radios();
        let b = bright();
        let was = self.bright.0;
        self.bright = b;
        if self.drag != Some(Hit::Bright) {
            if was != B_OK {
                self.bright_t.snap(b.1);
            } else {
                self.bright_t.set(b.1);
            }
        }
        self.need_frame = true;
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
        let mut dt = now.duration_since(self.last_frame).as_secs_f32();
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
        if self.want_live && self.op.settled() && !self.closing {
            // появление закончилось: подключаем живой фон (запуск захвата занимает десятки мс)
            self.want_live = false;
            if let Some(res) = self.res.as_mut() {
                if res.glass.is_some() {
                    match Backdrop::start(&res.g, self.hmon, self.mon, self.hwnd) {
                        Ok(b) => {
                            b.set_fps(IDLE_FPS);
                            res.backdrop = Some(b);
                        }
                        Err(e) => crate::log(&format!("ccenter: захват фона не работает, остаётся снимок: {e}")),
                    }
                }
            }
        }
        if self.backdrop_fresh {
            let wr = window_rect(self.hwnd);
            if let Some(res) = self.res.as_mut() {
                if let (Some(b), Some(gl)) = (res.backdrop.as_mut(), res.glass.as_ref()) {
                    b.pull(&res.g, gl, wr.left, wr.top);
                }
            }
        }
        self.need_frame = false;
        self.backdrop_fresh = false;
        if !self.render(true) {
            post.destroy = true;
        }
    }

    // ---------------- отрисовка ----------------

    /// Нарисовать кадр. present=false: только в буфер (превью в тестах). false: отрисовка сломалась.
    fn render(&self, present: bool) -> bool {
        let Some(res) = self.res.as_ref() else { return true };
        let s = self.s;
        let k = self.sc.value;
        let op = self.op.value.clamp(0.0, 1.0);
        let sk = s * k;
        let (ax, ay) = self.anchor;
        let ox = ax * (1.0 - k) + sk * MARGIN;
        let oy = ay * (1.0 - k) + sk * MARGIN;
        res.g.clear();
        if let (Some(gl), true) = (&res.glass, op > 0.003) {
            let mouse = self.mouse.map(|(x, y)| [ox + x * sk, oy + y * sk]).unwrap_or([-1.0, -1.0]);
            let p = DockParams {
                view_size: [res.g.w as f32, res.g.h as f32],
                panel_center: [ox + self.pw / 2.0 * sk, oy + self.ph / 2.0 * sk],
                panel_half: [self.pw / 2.0 * sk, self.ph / 2.0 * sk],
                radius: RADIUS * sk,
                liquid: LIQUID,
                time: 0.0,
                dpi: s,
                mouse,
                opacity: op,
                ..Default::default()
            };
            gl.draw(&res.g, &p);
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
                self.draw_body(res, sk);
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
            res.g.present();
        }
        true
    }

    fn draw_body(&self, res: &Res, sk: f32) {
        let d = &res.g.d2d;
        let lw = 1.0 / sk.max(0.1);
        unsafe {
            if res.glass.is_some() {
                // тёмная тонировка: белый текст читается и на светлом фоне
                d.FillGeometry(&res.panel, res.color(color(0.0, 0.0, 0.0, 0.26)), None);
            } else {
                d.FillGeometry(&res.panel, res.color(color(0.08, 0.08, 0.10, 0.95)), None);
            }
            d.DrawGeometry(&res.panel, res.color(white(0.12)), lw, None);
        }
        match self.kind {
            Kind::Volume => self.draw_volume(res, lw),
            Kind::Control => self.draw_control(res, lw),
            Kind::Calendar => self.draw_calendar(res, lw),
        }
    }

    fn hv(&self, h: Hit) -> f32 {
        self.hov[h.idx()].value.clamp(0.0, 1.0)
    }

    fn pr(&self, h: Hit) -> f32 {
        self.press[h.idx()].value.clamp(0.0, 1.2)
    }

    /// Ползунок как в настройках: синяя заливка, белая ручка; при перетаскивании ручка становится линзой.
    #[allow(clippy::too_many_arguments)]
    fn draw_slider(&self, res: &Res, x0: f32, x1: f32, cy: f32, t: f32, h: Hit, enabled: bool, lw: f32) {
        let am = if enabled { 1.0 } else { 0.35 };
        let t = if enabled { t.clamp(0.0, 1.0) } else { 0.0 };
        let hv = self.hv(h) * am;
        let p = if enabled { self.pr(h) } else { 0.0 };
        let track = rect(x0, cy - 2.0, x1, cy + 2.0);
        let x = lerp(x0, x1, t);
        res.fill_rr(track, 2.0, white((0.18 + 0.05 * hv) * am));
        if x > x0 + 0.5 {
            res.fill_rr(rect(x0, track.top, x, track.bottom), 2.0, rgb(BLUE, am));
        }
        let kw = 20.0 + 10.0 * p;
        let kh = 20.0 + 2.0 * p - 2.0 * (1.0 - hv) * (1.0 - p.min(1.0));
        let knob = rect(x - kw / 2.0, cy - kh / 2.0, x + kw / 2.0, cy + kh / 2.0);
        let r = kh / 2.0;
        res.fill_rr(rect(knob.left - 0.5, knob.top + 0.4, knob.right + 0.5, knob.bottom + 1.6), r + 0.5, color(0.0, 0.0, 0.0, 0.20 * am));
        let pa = p.min(1.0);
        res.fill_rr(knob, r, white(lerp(1.0, 0.30, pa) * lerp(0.55, 1.0, am)));
        if pa > 0.01 {
            res.sheen_rr(knob, r, 0.9 * pa);
            res.rim_rr(knob, r, pa, lw * 1.5);
        }
    }

    /// Круглая кнопка со значком: синяя, если включено.
    #[allow(clippy::too_many_arguments)]
    fn draw_round(&self, res: &Res, c: (f32, f32), r: f32, on: f32, h: Option<Hit>, glyph: u16, f: &IDWriteTextFormat, lw: f32, enabled: bool) {
        let (hv, p) = h.map(|h| (self.hv(h), self.pr(h))).unwrap_or((0.0, 0.0));
        let r = r - 1.2 * p.min(1.0);
        let am = if enabled { 1.0 } else { 0.4 };
        let off = white((0.14 + 0.07 * hv) * am);
        let onc = rgb((BLUE.0 + 0.06 * hv, BLUE.1 + 0.06 * hv, BLUE.2), am);
        let fill = mix(off, onc, on);
        res.circle(c.0, c.1, r, fill);
        res.rim_rr(circle_rect(c, r), r, 0.45 * (1.0 - on.clamp(0.0, 1.0)) + 0.2, lw);
        res.glyph(glyph, f, circle_rect(c, r), white(0.95 * am));
    }

    /// Кнопка mute: нейтральная, при выключенном звуке светлее и со значком без звука.
    fn draw_mute(&self, res: &Res, c: (f32, f32), mk: f32, glyph: u16, f: &IDWriteTextFormat, lw: f32) {
        self.draw_round(res, c, 14.0, 0.0, Some(Hit::Mute), glyph, f, lw, self.has_output);
        if mk > 0.003 {
            let r = 14.0 - 1.2 * self.pr(Hit::Mute).min(1.0);
            res.circle(c.0, c.1, r, white(0.16 * mk));
        }
    }

    fn tile(&self, res: &Res, rc: D2D_RECT_F, h: Option<Hit>, lw: f32) -> D2D_RECT_F {
        let (hv, p) = h.map(|h| (self.hv(h), self.pr(h))).unwrap_or((0.0, 0.0));
        let rc = inflate(rc, -1.4 * p.min(1.0), -1.0 * p.min(1.0));
        res.fill_rr(rc, 12.0, white(0.075 + 0.045 * hv));
        res.rim_rr(rc, 12.0, 0.55, lw);
        rc
    }

    fn separator(&self, res: &Res, y: f32, lw: f32) {
        res.line(14.0, y, self.pw - 14.0, y, white(0.12), lw);
    }

    fn draw_volume(&self, res: &Res, lw: f32) {
        let f = &res.f;
        res.text("Звук", &f.title, rect(16.0, 10.0, VW - 16.0, 32.0), white(0.95));
        let (v, muted) = self.vol;
        if self.has_output {
            let note = if muted { "Без звука".to_string() } else { pct(v) };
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
            if hv > 0.003 || p > 0.003 {
                res.fill_rr(inflate(rc, 0.0, -1.0), 8.0, white(0.08 * hv + 0.05 * p));
            }
            let c = (rc.left + 22.0, (rc.top + rc.bottom) / 2.0);
            let on = if dv.default { 1.0 } else { 0.0 };
            self.draw_round(res, c, 13.0, on, None, device_glyph(&dv.name), &f.icon_s, lw, true);
            let tc = if dv.default { white(0.96) } else { white(0.82) };
            res.text(&dv.name, &f.text, rect(rc.left + 44.0, rc.top, rc.right - 10.0, rc.bottom), tc);
        }
        let y2 = v_sep2(self.ndev());
        self.separator(res, y2, lw);
        let src = v_settings_rect(self.ndev());
        let h = Hit::SoundSettings;
        let hv = self.hv(h);
        if hv > 0.003 {
            res.fill_rr(inflate(src, 0.0, -1.0), 8.0, white(0.08 * hv + 0.05 * self.pr(h).min(1.0)));
        }
        res.text("Настройки звука", &f.text, rect(src.left + 10.0, src.top, src.right - 36.0, src.bottom), white(0.88));
        res.glyph(G_SETTINGS, &f.icon_s, rect(src.right - 34.0, src.top, src.right - 8.0, src.bottom), white(0.55 + 0.35 * hv));
    }

    fn draw_control(&self, res: &Res, lw: f32) {
        let f = &res.f;
        // сеть: Wi-Fi и Bluetooth в одной плитке
        self.tile(res, C_NET, None, lw);
        let net = [(Hit::Wifi, C_WIFI, G_WIFI, "Wi-Fi", self.radios.0), (Hit::Bluetooth, C_BT, G_BT, "Bluetooth", self.radios.1)];
        for (h, rc, g, name, state) in net {
            let hv = self.hv(h);
            if hv > 0.003 {
                res.fill_rr(inflate(rc, -4.0, -4.0), 9.0, white(0.06 * hv));
            }
            let cy = (rc.top + rc.bottom) / 2.0;
            let on = if state == R_ON { 1.0 } else { 0.0 };
            self.draw_round(res, (rc.left + 26.0, cy), 15.0, on, Some(h), g, &f.icon, lw, state != R_NONE);
            let status = match state {
                R_UNKNOWN => "…",
                R_NONE => "Нет адаптера",
                R_OFF => "Выкл.",
                _ => "Вкл.",
            };
            res.text(name, &f.text_b, rect(rc.left + 48.0, cy - 17.0, rc.right - 6.0, cy + 1.0), white(0.95));
            res.text(status, &f.small, rect(rc.left + 48.0, cy + 1.0, rc.right - 6.0, cy + 16.0), white(0.55));
        }
        // фокусирование и ночной свет
        for (h, rc, g, name) in [(Hit::Focus, C_FOCUS, G_MOON, "Фокусирование"), (Hit::Night, C_NIGHT, G_NIGHT, "Ночной свет")] {
            let rc = self.tile(res, rc, Some(h), lw);
            let cy = (rc.top + rc.bottom) / 2.0;
            self.draw_round(res, (rc.left + 22.0, cy), 13.0, 0.0, None, g, &f.icon, lw, true);
            res.text(name, &f.label, rect(rc.left + 41.0, rc.top, rc.right - 5.0, rc.bottom), white(0.95));
        }
        // дисплей
        self.tile(res, C_DISP, None, lw);
        res.text("Дисплей", &f.label, rect(C_DISP.left + 14.0, C_DISP.top + 6.0, C_DISP.right - 14.0, C_DISP.top + 26.0), white(0.92));
        let (bs, _) = self.bright;
        let note = match bs {
            B_PROBING => "…".to_string(),
            B_NONE => "Недоступно".to_string(),
            _ => pct(self.bright_t.value),
        };
        res.text(&note, &f.small_r, rect(C_DISP.right - 120.0, C_DISP.top + 6.0, C_DISP.right - 14.0, C_DISP.top + 26.0), white(0.5));
        let (x0, x1, cy) = C_DISP_SL;
        self.draw_slider(res, x0, x1, cy, self.bright_t.value, Hit::Bright, bs == B_OK, lw);
        // звук
        self.tile(res, C_SND, None, lw);
        res.text("Звук", &f.label, rect(C_SND.left + 14.0, C_SND.top + 6.0, C_SND.right - 14.0, C_SND.top + 26.0), white(0.92));
        let (v, muted) = self.vol;
        if self.has_output {
            let note = if muted { "Без звука".to_string() } else { pct(v) };
            res.text(&note, &f.small_r, rect(C_SND.right - 120.0, C_SND.top + 6.0, C_SND.right - 14.0, C_SND.top + 26.0), white(0.5));
        }
        let mk = self.mute_k.value.clamp(0.0, 1.0);
        let (x0, x1, cy) = C_SND_SL;
        self.draw_slider(res, x0, x1, cy, self.vol_t.value * (1.0 - mk), Hit::VolSlider, self.has_output, lw);
        self.draw_mute(res, C_MUTE, mk, volume_glyph(v, muted), &f.icon_s, lw);
        // мини-плеер
        self.tile(res, C_MEDIA, None, lw);
        let m = self.media.as_ref().filter(|m| m.has_session && !(m.title.is_empty() && m.artist.is_empty()));
        let cv = C_COVER;
        match (&res.cover, m) {
            (Some((_, brush, side)), Some(_)) => unsafe {
                let k = (cv.right - cv.left) / *side as f32;
                brush.SetTransform(&Matrix3x2 { m11: k, m12: 0.0, m21: 0.0, m22: k, m31: cv.left, m32: cv.top });
                let rr = D2D1_ROUNDED_RECT { rect: cv, radiusX: 8.0, radiusY: 8.0 };
                res.g.d2d.FillRoundedRectangle(&rr, brush);
                res.rim_rr(cv, 8.0, 0.4, lw);
            },
            _ => {
                res.fill_rr(cv, 8.0, white(0.10));
                res.glyph(G_NOTE, &f.icon_l, cv, white(0.55));
            }
        }
        let tl = cv.right + 10.0;
        let tr = C_BTN_X[0] - 18.0;
        match m {
            Some(m) => {
                let title = if m.title.is_empty() { "Без названия" } else { m.title.as_str() };
                res.text(title, &f.text_b, rect(tl, C_BTN_Y - 19.0, tr, C_BTN_Y), white(0.95));
                res.text(&m.artist, &f.small, rect(tl, C_BTN_Y + 1.0, tr, C_BTN_Y + 18.0), white(0.58));
            }
            None => {
                res.text("Не воспроизводится", &f.text, rect(tl, C_BTN_Y - 10.0, tr, C_BTN_Y + 10.0), white(0.55));
            }
        }
        let playing = m.map(|m| m.playing).unwrap_or(false);
        let btns = [(Hit::Prev, G_PREV), (Hit::Toggle, if playing { G_PAUSE } else { G_PLAY }), (Hit::Next, G_NEXT)];
        for (i, (h, g)) in btns.into_iter().enumerate() {
            let c = (C_BTN_X[i], C_BTN_Y);
            let hv = self.hv(h);
            let p = self.pr(h).min(1.0);
            if hv > 0.003 {
                res.circle(c.0, c.1, 14.0 - 1.5 * p, white(0.10 * hv));
            }
            let a = if m.is_some() { 0.92 } else { 0.4 };
            let fnt = if h == Hit::Toggle { &f.icon_l } else { &f.icon };
            res.glyph(g, fnt, circle_rect(c, 14.0), white(a));
        }
    }

    fn draw_calendar(&self, res: &Res, lw: f32) {
        let f = &res.f;
        let (ty, tm, td) = today();
        let wd = weekday_mon0(ty, tm, td) as usize;
        let hv = self.hv(Hit::Today);
        res.text(&format!("{} {}", td, MONTHS_GEN[(tm - 1) as usize]), &f.big, rect(16.0, 10.0, KW - 90.0, 40.0), white(0.96));
        res.text(&format!("{}, {}", WEEKDAYS[wd], ty), &f.text, rect(16.0, 40.0, KW - 90.0, 58.0), white(0.55 + 0.25 * hv));
        // строка месяца со стрелками
        let a = self.month_a.value.clamp(0.0, 1.0);
        let dx = self.month_dx.value;
        let (cy, cm) = self.cal;
        let cur = (cy, cm) == (ty, tm);
        res.text(&format!("{} {}", MONTHS_NOM[(cm - 1) as usize], cy), &f.text_b, rect(16.0 + dx * 0.5, K_MONTH_Y.0, KW - 90.0, K_MONTH_Y.1), white(if cur { 0.92 } else { 0.82 } * a));
        for (h, rc, g) in [(Hit::MonthPrev, K_PREV, G_LEFT), (Hit::MonthNext, K_NEXT, G_RIGHT)] {
            let hv = self.hv(h);
            let p = self.pr(h).min(1.0);
            let rr = inflate(rc, -2.0 - 1.0 * p, -2.0 - 1.0 * p);
            if hv > 0.003 {
                res.fill_rr(rr, 8.0, white(0.10 * hv));
            }
            res.glyph(g, &f.icon_s, rc, white(0.7 + 0.25 * hv));
        }
        for (i, name) in WD_SHORT.iter().enumerate() {
            let x = K_GRID_X + i as f32 * K_CELL_W;
            let al = if i >= 5 { 0.40 } else { 0.55 };
            res.text(name, &f.wd, rect(x, K_HEAD_Y, x + K_CELL_W, K_HEAD_Y + 18.0), white(al));
        }
        res.line(K_GRID_X, K_HEAD_Y + 20.0, KW - K_GRID_X, K_HEAD_Y + 20.0, white(0.08), lw);
        let grid = month_grid(cy, cm);
        for (i, &(day, own)) in grid.iter().enumerate() {
            let col = i % 7;
            let row = i / 7;
            let x = K_GRID_X + col as f32 * K_CELL_W + dx;
            let y = K_GRID_Y + row as f32 * K_CELL_H;
            let cell = rect(x, y, x + K_CELL_W, y + K_CELL_H);
            let is_today = own && cur && day == td;
            let label = day.to_string();
            if is_today {
                let c = ((cell.left + cell.right) / 2.0, (cell.top + cell.bottom) / 2.0);
                res.circle(c.0, c.1, 14.0, rgb(BLUE, a));
                res.text(&label, &f.cal_b, cell, white(a));
            } else {
                let base = if !own {
                    0.22
                } else if col >= 5 {
                    0.62
                } else {
                    0.92
                };
                res.text(&label, &f.cal, cell, white(base * a));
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
                if let Some(h) = self.drag {
                    self.drag_to(h, lx);
                } else {
                    let h = self.hit(lx, ly);
                    self.set_hover(h);
                }
                // блик стекла идёт за курсором
                self.need_frame = true;
                Some(LRESULT(0))
            }
            WM_MOUSELEAVE => {
                self.tracking = false;
                if self.drag.is_none() {
                    self.mouse = None;
                    self.set_hover(None);
                }
                self.need_frame = true;
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_RBUTTONDOWN => {
                if self.closing {
                    return Some(LRESULT(0));
                }
                let (x, y) = client();
                let (lx, ly) = self.to_logical(x, y);
                if !self.inside_panel(lx, ly) {
                    self.close(post);
                    return Some(LRESULT(0));
                }
                if msg == WM_RBUTTONDOWN {
                    return Some(LRESULT(0));
                }
                let h = self.hit(lx, ly);
                self.pressed = h;
                if let Some(h) = h {
                    self.press[h.idx()].set(1.0);
                    if h.is_slider() {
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
                let steps = if delta > 0 { 1 } else if delta < 0 { -1 } else { 0 };
                let mut pt = POINT { x: client().0, y: client().1 };
                unsafe {
                    let _ = ScreenToClient(self.hwnd, &mut pt);
                }
                let (lx, ly) = self.to_logical(pt.x, pt.y);
                match self.kind {
                    Kind::Calendar => self.page(-steps),
                    Kind::Volume => {
                        if self.has_output {
                            volume_nudge(2 * steps);
                            let _ = self.refresh_audio();
                        }
                    }
                    Kind::Control => {
                        if inside(C_DISP, lx, ly) && self.bright.0 == B_OK {
                            let p = ((self.bright.1 * 100.0).round() as i32 + 5 * steps).clamp(0, 100) as u32;
                            self.bright.1 = p as f32 / 100.0;
                            self.bright_t.set(self.bright.1);
                            bright_send(BCmd::Set(p));
                        } else if inside(C_SND, lx, ly) && self.has_output {
                            volume_nudge(2 * steps);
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
                }
                Some(LRESULT(0))
            }
            WM_ACTIVATE => {
                if (wp.0 & 0xFFFF) as u32 == WA_INACTIVE && !self.closing {
                    LAST_DEACT.with(|c| c.set(Some((self.kind, Instant::now()))));
                    self.close_quiet(post);
                }
                None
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
                Some(LRESULT(0))
            }
            WM_CC_REFRESH => {
                self.refresh_bg_probes();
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
                    let link = matches!(self.hover, Some(Hit::SoundSettings | Hit::Device(_) | Hit::Wifi | Hit::Bluetooth | Hit::Focus | Hit::Night));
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

fn monitor_info(hmon: HMONITOR) -> (RECT, f32) {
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

fn visible_mode() -> bool {
    VISIBLE.with(|v| {
        if let Some(b) = v.get() {
            return b;
        }
        let b = crate::setting("dock_visible").as_deref() == Some("1");
        v.set(Some(b));
        b
    })
}

fn open_uri(uri: &'static str) {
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
/// Повторный open того же вида закрывает панель, другой вид заменяет открытую.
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
    let cur = STATE.with(|c| c.try_borrow().ok().map(|g| g.as_ref().map(|st| (st.kind, st.closing, st.hwnd, st.prev_fg))));
    let mut prev_fg = unsafe { GetForegroundWindow() };
    let guard = LAST_DEACT.with(|c| c.take()).map(|(k, t)| k == kind && t.elapsed() < TOGGLE_GUARD).unwrap_or(false);
    match cur {
        None => {
            crate::log("ccenter: open вызван изнутри обработчика панели, пропускаю");
            return Ok(());
        }
        Some(Some((k, closing, h, _))) if k == kind => {
            // тот же значок: открытая закрывается, закрывающаяся открывается снова (если это не тот же клик)
            let mut post = Post::default();
            STATE.with(|c| {
                if let Ok(mut g) = c.try_borrow_mut() {
                    if let Some(st) = g.as_mut() {
                        if !closing {
                            st.close(&mut post);
                        } else if !guard {
                            st.reopen();
                        }
                    }
                }
            });
            apply(h, post);
            if closing && !guard {
                unsafe {
                    let _ = SetForegroundWindow(h);
                }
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
        Some(None) => {
            if guard {
                return Ok(());
            }
        }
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
        let (pw, ph) = panel_size(kind, devices.len());
        let (wx, wy, ww, wh, ax) = place(anchor_right_x, top_y, mon, s, pw, ph);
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
        let st = match St::new(hwnd, kind, s, hmon, mon, (ww, wh), ax, visible, bg, devices) {
            Ok(mut st) => {
                st.prev_fg = prev_fg;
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
        if kind == Kind::Control {
            crate::media::set_listener(Some(hwnd));
            start_radio_probe();
            bright_send(BCmd::Probe);
        }
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(hwnd));
    }
    Ok(())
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
            if lost & 4 != 0 {
                st.refresh_bg_probes();
            }
            if lost & 8 != 0 {
                st.refresh_media();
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

/// Перечитать настройки (dock_visible). Открытая панель с другим фоном закрывается.
pub fn reload_settings() {
    let old = VISIBLE.with(|v| v.replace(None));
    let now = visible_mode();
    if old.is_some() && old != Some(now) {
        let mut post = Post::default();
        let h = STATE.with(|c| {
            let mut g = c.try_borrow_mut().ok()?;
            let st = g.as_mut()?;
            if st.visible_mode != now {
                st.close(&mut post);
            }
            Some(st.hwnd)
        });
        if let Some(h) = h {
            apply(h, post);
        }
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
    if PANEL_HWND.load(Ordering::Acquire) == st.hwnd.0 as isize {
        PANEL_HWND.store(0, Ordering::Release);
    }
    if st.kind == Kind::Control {
        crate::media::set_listener(None);
    }
}

/// Закрыть сразу, без анимации.
fn kill_now() {
    if let Some(st) = take_state() {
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
    let (pw, ph) = panel_size(st.kind, st.ndev());
    let s = st.s;
    let wr = window_rect(hwnd);
    let m = (MARGIN * s).round() as i32;
    let ww = (pw * s).round() as i32 + 2 * m;
    let wh = (ph * s).round() as i32 + 2 * m;
    unsafe {
        // правый верхний угол остаётся на месте
        let _ = SetWindowPos(hwnd, None, wr.right - ww, wr.top, ww, wh, SWP_NOZORDER | SWP_NOACTIVATE);
    }
    let bg = if st.visible_mode { Bg::Wallpaper } else { Bg::Live };
    match Res::new(hwnd, ww, wh, pw, ph, st.hmon, st.mon, bg) {
        Ok(res) => {
            st.res = Some(res);
            st.anchor.0 += (ww - st.win_w) as f32;
            st.win_w = ww;
            st.win_h = wh;
            st.pw = pw;
            st.ph = ph;
            st.want_live = false;
            st.backdrop_fresh = true;
            st.need_frame = true;
            st.sync_cover();
            STATE.with(|c| {
                if let Ok(mut g) = c.try_borrow_mut() {
                    *g = Some(st);
                }
            });
        }
        Err(e) => {
            crate::log(&format!("ccenter: пересборка панели не удалась: {e}"));
            forget(&st);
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
        }
        if post.destroy {
            let st = STATE.with(|c| c.try_borrow_mut().ok().and_then(|mut g| if g.as_ref().map(|s| s.hwnd == hwnd).unwrap_or(false) { g.take() } else { None }));
            if let Some(s) = &st {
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
        let st = STATE.with(|c| c.try_borrow_mut().ok().and_then(|mut g| if g.as_ref().map(|s| s.hwnd == hwnd).unwrap_or(false) { g.take() } else { None }));
        if let Some(s) = &st {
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
        // Звук: устройства, кнопка mute, ссылка на настройки
        let (x, y) = center(v_dev_rect(2));
        assert_eq!(hit_test(Kind::Volume, 4, x, y), Some(Hit::Device(2)));
        let (x, y) = center(v_settings_rect(4));
        assert_eq!(hit_test(Kind::Volume, 4, x, y), Some(Hit::SoundSettings));
        assert_eq!(hit_test(Kind::Volume, 4, V_MUTE.0, V_MUTE.1), Some(Hit::Mute));
        assert_eq!(hit_test(Kind::Volume, 4, V_SL_X0 + 5.0, V_SL_Y + 8.0), Some(Hit::VolSlider));
        let (_, h4) = panel_size(Kind::Volume, 4);
        assert!(v_settings_rect(4).bottom < h4);
        // пустой список: высота как у одного устройства
        assert_eq!(panel_size(Kind::Volume, 0), panel_size(Kind::Volume, 1));
        // Центр управления
        assert_eq!(hit_test(Kind::Control, 0, 40.0, 30.0), Some(Hit::Wifi));
        assert_eq!(hit_test(Kind::Control, 0, 40.0, 90.0), Some(Hit::Bluetooth));
        assert_eq!(hit_test(Kind::Control, 0, 200.0, 30.0), Some(Hit::Focus));
        assert_eq!(hit_test(Kind::Control, 0, 100.0, C_DISP_SL.2), Some(Hit::Bright));
        assert_eq!(hit_test(Kind::Control, 0, 100.0, C_SND_SL.2), Some(Hit::VolSlider));
        assert_eq!(hit_test(Kind::Control, 0, C_MUTE.0, C_MUTE.1), Some(Hit::Mute));
        assert_eq!(hit_test(Kind::Control, 0, C_BTN_X[1], C_BTN_Y), Some(Hit::Toggle));
        for (_, rc) in zones(Kind::Control, 0) {
            assert!(rc.right <= CW && rc.bottom <= CH, "зона за краем панели");
        }
        // Календарь
        assert_eq!(hit_test(Kind::Calendar, 0, center(K_NEXT).0, center(K_NEXT).1), Some(Hit::MonthNext));
        assert_eq!(hit_test(Kind::Calendar, 0, 40.0, 30.0), Some(Hit::Today));
        assert!(KH > K_GRID_Y + 6.0 * K_CELL_H);

        // место: правый край у якоря, верх на 6 px ниже строки, не за краем монитора
        let mon = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let (wx, wy, ww, wh, ax) = place(1500, 30, mon, 1.0, 300.0, 200.0);
        assert_eq!((wx + ww - 6, wy + 6), (1500, 36));
        assert_eq!(wh, 212);
        assert!(ax > 6.0 && ax < (ww - 6) as f32);
        let (wx, _, ww, _, _) = place(1919, 30, mon, 1.5, 300.0, 200.0);
        assert_eq!(wx + ww - 9, 1920 - 9);
        // второй монитор слева
        let mon2 = RECT { left: -1920, top: 0, right: 0, bottom: 1080 };
        let (wx, _, _, _, _) = place(-1900, 30, mon2, 1.0, 300.0, 200.0);
        assert_eq!(wx + 6, -1920 + 6);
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

    /// Три панели в скрытое окно, PNG в папку проекта. Громкость и устройства только читаются.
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
            // фон и состояние радио/яркости как есть на этом ПК (только чтение)
            let (wifi, bt) = probe_radios();
            RADIOS.store(wifi | (bt << 8), Ordering::Release);
            let (ddc, cur) = probe_ddc();
            let ddc_n = ddc.len();
            if !ddc.is_empty() {
                let arr: Vec<PHYSICAL_MONITOR> = ddc.iter().map(|d| d.mon).collect();
                let _ = DestroyPhysicalMonitors(&arr);
            }
            let wmi = wmi_connect().map(|(_, c)| c);
            let bstate = if ddc_n > 0 || wmi.is_some() { B_OK } else { B_NONE };
            BRIGHT.store((bstate << 8) | cur.or(wmi).unwrap_or(0).min(100), Ordering::Release);
            crate::log(&format!("ccenter тест: радио wifi={wifi} bt={bt}, DDC мониторов {ddc_n}, WMI {:?}", wmi));
            let devices = output_devices();
            let vol = volume();
            crate::log(&format!("ccenter тест: устройств вывода {}, громкость {:?}", devices.len(), vol));

            for (kind, name) in [(Kind::Volume, "preview_cc_volume.png"), (Kind::Control, "preview_cc_control.png"), (Kind::Calendar, "preview_cc_calendar.png")] {
                let devs = if kind == Kind::Volume { devices.clone() } else { Vec::new() };
                let (pw, ph) = panel_size(kind, devs.len());
                let (wx, wy, ww, wh, ax) = place(mon.right - 200, mon.top + 30, mon, s, pw, ph);
                let hwnd = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP, CLASS, w!("AquaShell CC Test"), WS_POPUP, wx, wy, ww, wh, None, None, Some(hinst), None).expect("окно");
                assert!(!IsWindowVisible(hwnd).as_bool());
                let mut st = St::new(hwnd, kind, s, hmon, mon, (ww, wh), ax, true, Bg::Wallpaper, devs).expect("состояние");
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
                        // ручка громкости в состоянии «тянут»: видна стеклянная линза
                        st.press[Hit::VolSlider.idx()].snap(1.0);
                        st.hov[Hit::VolSlider.idx()].snap(1.0);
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
        }
    }
}
