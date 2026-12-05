//! Громкость: подписка на изменения громкости (IAudioEndpointVolumeCallback) и пиковый уровень
//! звука для «волны» в острове (IAudioMeterInformation). Устройство по умолчанию.

use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::sync::Arc;

use windows::core::{implement, Result};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Media::Audio::Endpoints::*;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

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

pub struct Audio {
    pub shared: Arc<Shared>,
    endpoint: Option<IAudioEndpointVolume>,
    meter: Option<IAudioMeterInformation>,
    cb: Option<IAudioEndpointVolumeCallback>,
}

impl Audio {
    pub fn new(hwnd: HWND) -> Audio {
        let shared = Arc::new(Shared { level: AtomicU32::new(0), hwnd: AtomicIsize::new(hwnd.0 as isize) });
        let mut a = Audio { shared, endpoint: None, meter: None, cb: None };
        if let Err(e) = a.connect() {
            crate::log(&format!("audio: нет устройства вывода: {e}"));
        }
        a
    }

    fn connect(&mut self) -> Result<()> {
        unsafe {
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let dev = en.GetDefaultAudioEndpoint(eRender, eConsole)?;
            let ep: IAudioEndpointVolume = dev.Activate(CLSCTX_ALL, None)?;
            let meter: IAudioMeterInformation = dev.Activate(CLSCTX_ALL, None)?;
            let cb: IAudioEndpointVolumeCallback = VolumeCb { shared: self.shared.clone() }.into();
            ep.RegisterControlChangeNotify(&cb)?;
            let v = ep.GetMasterVolumeLevelScalar().unwrap_or(0.0);
            let m = ep.GetMute().map(|b| b.as_bool()).unwrap_or(false);
            self.shared.level.store((v * 1000.0) as u32 | if m { 1 << 31 } else { 0 }, Ordering::Release);
            if let Some(old) = self.endpoint.take() {
                if let Some(ocb) = self.cb.take() {
                    let _ = old.UnregisterControlChangeNotify(&ocb);
                }
            }
            self.endpoint = Some(ep);
            self.meter = Some(meter);
            self.cb = Some(cb);
            Ok(())
        }
    }

    /// Устройство по умолчанию сменилось (наушники и т.п.): переподключиться.
    pub fn reconnect(&mut self) {
        let _ = self.connect();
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
        }
    }
}
