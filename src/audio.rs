//! Громкость: подписка на изменения громкости (IAudioEndpointVolumeCallback) и пиковый уровень
//! звука для «волны» в острове (IAudioMeterInformation). Устройство по умолчанию.

use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::sync::Arc;

use windows::core::{implement, Result, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, PROPERTYKEY, WPARAM};
use windows::Win32::Media::Audio::Endpoints::*;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

/// wparam 0: громкость или mute изменились; wparam 1: устройство вывода по умолчанию сменилось
/// (получатель зовёт Audio::reconnect и перечитывает громкость).
pub const WM_APP_VOLUME: u32 = 0x8000 + 3;

pub struct Shared {
    /// громкость 0..1000 (целые, чтобы обойтись атомиками) и mute в старшем бите
    pub level: AtomicU32,
    hwnd: AtomicIsize,
}

#[implement(IAudioEndpointVolumeCallback)]
struct VolumeCb {
    shared: Arc<Shared>,
}

impl IAudioEndpointVolumeCallback_Impl for VolumeCb_Impl {
    fn OnNotify(&self, pnotify: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> Result<()> {
        unsafe {
            if let Some(d) = pnotify.as_ref() {
                let v = (d.fMasterVolume.clamp(0.0, 1.0) * 1000.0) as u32 | if d.bMuted.as_bool() { 1 << 31 } else { 0 };
                self.shared.level.store(v, Ordering::Release);
                let h = self.shared.hwnd.load(Ordering::Acquire);
                let _ = PostMessageW(Some(HWND(h as *mut _)), WM_APP_VOLUME, WPARAM(0), LPARAM(0));
            }
        }
        Ok(())
    }
}

/// Смена устройства вывода по умолчанию (наушники, HDMI, Bluetooth): сообщаем окну, COM здесь не трогаем.
#[implement(IMMNotificationClient)]
struct DevCb {
    shared: Arc<Shared>,
}

impl IMMNotificationClient_Impl for DevCb_Impl {
    fn OnDeviceStateChanged(&self, _id: &PCWSTR, _state: DEVICE_STATE) -> Result<()> {
        Ok(())
    }
    fn OnDeviceAdded(&self, _id: &PCWSTR) -> Result<()> {
        Ok(())
    }
    fn OnDeviceRemoved(&self, _id: &PCWSTR) -> Result<()> {
        Ok(())
    }
    fn OnDefaultDeviceChanged(&self, flow: EDataFlow, role: ERole, _id: &PCWSTR) -> Result<()> {
        if flow == eRender && role == eConsole {
            let h = self.shared.hwnd.load(Ordering::Acquire);
            unsafe {
                let _ = PostMessageW(Some(HWND(h as *mut _)), WM_APP_VOLUME, WPARAM(1), LPARAM(0));
            }
        }
        Ok(())
    }
    fn OnPropertyValueChanged(&self, _id: &PCWSTR, _key: &PROPERTYKEY) -> Result<()> {
        Ok(())
    }
}

pub struct Audio {
    pub shared: Arc<Shared>,
    en: Option<IMMDeviceEnumerator>,
    dev_cb: Option<IMMNotificationClient>,
    endpoint: Option<IAudioEndpointVolume>,
    meter: Option<IAudioMeterInformation>,
    cb: Option<IAudioEndpointVolumeCallback>,
}

impl Audio {
    #[cfg(test)]
    pub(crate) fn empty_for_test() -> Audio {
        Audio { shared:Arc::new(Shared{level:AtomicU32::new(0),hwnd:AtomicIsize::new(0)}),en:None,dev_cb:None,endpoint:None,meter:None,cb:None }
    }
    pub fn new(hwnd: HWND) -> Audio {
        let shared = Arc::new(Shared { level: AtomicU32::new(0), hwnd: AtomicIsize::new(hwnd.0 as isize) });
        let mut a = Audio { shared, en: None, dev_cb: None, endpoint: None, meter: None, cb: None };
        // слушатель смены устройства по умолчанию живёт независимо от connect: если при запуске
        // устройства не было, оно подхватится, когда появится
        unsafe {
            if let Ok(en) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) {
                let client: IMMNotificationClient = DevCb { shared: a.shared.clone() }.into();
                if en.RegisterEndpointNotificationCallback(&client).is_ok() {
                    a.dev_cb = Some(client);
                }
                a.en = Some(en);
            }
        }
        if let Err(e) = a.connect() {
            crate::log(&format!("audio: нет устройства вывода: {e}"));
        }
        a
    }

    fn connect(&mut self) -> Result<()> {
        unsafe {
            // сначала отпускаем старое устройство: его запоздалый OnNotify не должен перезаписать новый уровень
            if let (Some(old), Some(ocb)) = (self.endpoint.take(), self.cb.take()) {
                let _ = old.UnregisterControlChangeNotify(&ocb);
            }
            self.meter = None;
            let en: IMMDeviceEnumerator = match &self.en {
                Some(e) => e.clone(),
                None => CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?,
            };
            let dev = en.GetDefaultAudioEndpoint(eRender, eConsole)?;
            let ep: IAudioEndpointVolume = dev.Activate(CLSCTX_ALL, None)?;
            let meter: IAudioMeterInformation = dev.Activate(CLSCTX_ALL, None)?;
            let cb: IAudioEndpointVolumeCallback = VolumeCb { shared: self.shared.clone() }.into();
            ep.RegisterControlChangeNotify(&cb)?;
            let v = ep.GetMasterVolumeLevelScalar().unwrap_or(0.0);
            let m = ep.GetMute().map(|b| b.as_bool()).unwrap_or(false);
            self.shared.level.store((v.clamp(0.0, 1.0) * 1000.0) as u32 | if m { 1 << 31 } else { 0 }, Ordering::Release);
            self.endpoint = Some(ep);
            self.meter = Some(meter);
            self.cb = Some(cb);
            Ok(())
        }
    }

    /// Устройство по умолчанию сменилось (наушники и т.п.): переподключиться.
    pub fn reconnect(&mut self) {
        if let Err(e) = self.connect() {
            crate::log(&format!("audio: переподключение не удалось: {e}"));
        }
    }

    pub fn volume(&self) -> (f32, bool) {
        let v = self.shared.level.load(Ordering::Acquire);
        ((v & 0x7fff_ffff) as f32 / 1000.0, v & (1 << 31) != 0)
    }

    /// Пиковый уровень звука 0..1 (для полосок).
    pub fn peak(&self) -> f32 {
        unsafe { self.meter.as_ref().and_then(|m| m.GetPeakValue().ok()).unwrap_or(0.0) }
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        unsafe {
            if let (Some(ep), Some(cb)) = (&self.endpoint, &self.cb) {
                let _ = ep.UnregisterControlChangeNotify(cb);
            }
            if let (Some(en), Some(c)) = (&self.en, &self.dev_cb) {
                let _ = en.UnregisterEndpointNotificationCallback(c);
            }
        }
    }
}
