//! Картинка окна для джинна: последний кадр окна в текстуре D3D, в том числе у уже свёрнутого окна.
//!
//! Как добываем. Windows.Graphics.Capture по самому свёрнутому окну кадров не даёт (проверено: 0 кадров за
//! 700 мс), а миниатюра DWM свёрнутого окна показывает его последний кадр. Поэтому делаем «станцию»: своё
//! маленькое окно за пределами экрана и вдобавок скрытое DWMWA_CLOAK (на экране его нет ни при каких
//! условиях), на нём одна миниатюра DWM нужного окна во весь размер, а это своё окно захватываем WGC.
//! Первый кадр приходит через 45..65 мс после начала; на потоке интерфейса из них около 2 мс, настройку
//! WGC делает фоновый поток (замеры в отчёте). Кадр копируем в свою
//! текстуру с мип-уровнями (сжатое окно без мерцания), станцию сразу закрываем.
//! Перед сворачиванием по команде AquaShell можно снять видимое окно напрямую, в физических пикселях.

use std::ffi::c_void;
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::Instant;

use windows::core::{w, Interface, Result, BOOL, PCWSTR};
use windows::Graphics::Capture::*;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::*;

const CLASS: PCWSTR = w!("AquaShellGenieStation");
/// станция далеко за любым экраном (виртуальный экран не бывает таким большим)
const FAR: i32 = -30000;

/// Кадр окна в текстуре (с мип-уровнями) и вид для шейдера.
pub struct Shot {
    pub srv: ID3D11ShaderResourceView,
    _tex: ID3D11Texture2D,
    pub w: u32,
    pub h: u32,
    pub mip_levels: u32,
}

/// Итог настройки захвата в фоновом потоке.
#[derive(Default)]
struct Slot {
    result: Option<std::result::Result<(Direct3D11CaptureFramePool, GraphicsCaptureSession), String>>,
    /// захват уже не нужен: фоновый поток сам закроет сессию
    abandoned: bool,
}

/// Идущий захват одного кадра. Окно-станция и миниатюра создаются на потоке интерфейса (около 2 мс), а сам
/// захват WGC (CreateForWindow, сессия, старт: 25..40 мс) настраивает фоновый поток, интерфейс не ждёт.
/// Drop закрывает сессию, миниатюру и окно-станцию.
pub struct Grab {
    station: HWND,
    thumb: isize,
    slot: Option<Arc<Mutex<Slot>>>,
    pool: Option<Direct3D11CaptureFramePool>,
    session: Option<GraphicsCaptureSession>,
    failed: bool,
    pub t0: Instant,
    /// размер кадра DWM окна (он же размер станции)
    pub size: SIZE,
}

extern "system" fn station_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match m {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        _ => unsafe { DefWindowProcW(h, m, w, l) },
    }
}

fn station_window(w: i32, h: i32) -> Result<HWND> {
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None)?.into();
        let wc = WNDCLASSEXW { cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32, lpfnWndProc: Some(station_proc), hInstance: hinst, lpszClassName: CLASS, ..Default::default() };
        if RegisterClassExW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            return Err(windows::core::Error::from_thread());
        }
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
            CLASS,
            w!("AquaShell Genie Station"),
            WS_POPUP,
            FAR - w,
            FAR - h,
            w,
            h,
            None,
            None,
            Some(hinst),
            None,
        )?;
        // спрятано и для DWM: на экран не попадёт, даже если окно кто-то сдвинет
        let on = BOOL(1);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_CLOAK, &on as *const BOOL as *const c_void, 4);
        Ok(hwnd)
    }
}

struct Job {
    target: isize,
    visible: bool,
    device: ID3D11Device,
    slot: Arc<Mutex<Slot>>,
}

/// Фоновый поток захвата (один на процесс, свой MTA): настраивает сессии WGC по заявкам.
static WORKER: OnceLock<Mutex<Option<mpsc::Sender<Job>>>> = OnceLock::new();

type Session = (Direct3D11CaptureFramePool, GraphicsCaptureSession);

fn setup(target: isize, visible: bool, d3d: &ID3D11Device) -> Result<Session> {
    unsafe {
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item: GraphicsCaptureItem = interop.CreateForWindow(HWND(target as *mut c_void))?;
        let dxgi: IDXGIDevice = d3d.cast()?;
        let device: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&device, DirectXPixelFormat::B8G8R8A8UIntNormalized, 1, item.Size()?)?;
        let session = pool.CreateCaptureSession(&item)?;
        let border = session.SetIsBorderRequired(false);
        if visible && (border.is_err() || session.IsBorderRequired().unwrap_or(true)) {
            let _ = session.Close();
            let _ = pool.Close();
            return Err(windows::core::Error::from(E_ACCESSDENIED));
        }
        let _ = session.SetIsCursorCaptureEnabled(false);
        if let Err(e) = session.StartCapture() {
            let _ = session.Close();
            let _ = pool.Close();
            return Err(e);
        }
        Ok((pool, session))
    }
}

fn close(s: Session) {
    let _ = s.1.Close();
    let _ = s.0.Close();
}

fn send(job: Job) -> bool {
    let w = WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Job>();
        let spawned = std::thread::Builder::new().name("genie-capture".into()).spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            for job in rx {
                // заявка уже не нужна (Win+M: очередь из многих окон, ждать устали): не тратить 30..40 мс
                if job.slot.lock().map(|s| s.abandoned).unwrap_or(true) {
                    continue;
                }
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| setup(job.target, job.visible, &job.device).map_err(|e| e.to_string()))).unwrap_or_else(|_| Err("паника".into()));
                let Ok(mut s) = job.slot.lock() else { continue };
                if s.abandoned {
                    if let Ok(x) = r {
                        close(x);
                    }
                } else {
                    s.result = Some(r);
                }
            }
        });
        Mutex::new(spawned.ok().map(|_| tx))
    });
    w.lock().ok().and_then(|g| g.as_ref().map(|tx| tx.send(job).is_ok())).unwrap_or(false)
}

impl Grab {
    fn new() -> Grab {
        Grab { station: HWND::default(), thumb: 0, slot: None, pool: None, session: None, failed: false, t0: Instant::now(), size: SIZE::default() }
    }

    fn begin(&mut self, target: isize, d3d: &ID3D11Device) -> Result<()> {
        let slot = Arc::new(Mutex::new(Slot::default()));
        if !send(Job { target, visible: self.is_direct(), device: d3d.clone(), slot: slot.clone() }) {
            return Err(windows::core::Error::from(E_FAIL));
        }
        self.slot = Some(slot);
        Ok(())
    }

    pub fn start_visible(hwnd: isize, d3d: &ID3D11Device) -> Result<Grab> {
        let mut g = Grab::new();
        g.begin(hwnd, d3d)?;
        Ok(g)
    }

    pub fn is_direct(&self) -> bool {
        self.station.0.is_null()
    }

    /// Захват тестового окна в исходном размере кадра DWM.
    #[cfg(test)]
    pub fn start(src: isize, d3d: &ID3D11Device) -> Result<Grab> {
        Grab::start_at_size(src, d3d, Some)
    }

    /// Снять миниатюру в заданных физических пикселях, даже если источник рисует в логических.
    pub fn start_at_size(src: isize, d3d: &ID3D11Device, destination: impl FnOnce(SIZE) -> Option<SIZE>) -> Result<Grab> {
        let mut g = Grab::new();
        unsafe {
            g.station = station_window(64, 64)?;
            g.thumb = DwmRegisterThumbnail(g.station, HWND(src as *mut c_void))?;
            let sz = destination(DwmQueryThumbnailSourceSize(g.thumb)?).ok_or_else(|| windows::core::Error::from(E_INVALIDARG))?;
            if sz.cx < 8 || sz.cy < 8 || sz.cx > 16384 || sz.cy > 16384 {
                return Err(windows::core::Error::from(E_INVALIDARG));
            }
            SetWindowPos(g.station, None, FAR - sz.cx, FAR - sz.cy, sz.cx, sz.cy, SWP_NOACTIVATE | SWP_NOZORDER)?;
            let mut client = RECT::default();
            GetClientRect(g.station, &mut client)?;
            if client.right - client.left != sz.cx || client.bottom - client.top != sz.cy {
                return Err(windows::core::Error::from(E_INVALIDARG));
            }
            g.size = sz;
            let props = DWM_THUMBNAIL_PROPERTIES {
                dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_OPACITY | DWM_TNP_VISIBLE | DWM_TNP_SOURCECLIENTAREAONLY,
                rcDestination: RECT { left: 0, top: 0, right: sz.cx, bottom: sz.cy },
                rcSource: RECT::default(),
                opacity: 255,
                fVisible: true.into(),
                fSourceClientAreaOnly: false.into(),
            };
            DwmUpdateThumbnailProperties(g.thumb, &props)?;
            let _ = ShowWindow(g.station, SW_SHOWNOACTIVATE);
        }
        g.begin(g.station.0 as isize, d3d)?;
        Ok(g)
    }

    /// Захват не удался (кадра не будет): можно сразу на запасной путь.
    pub fn failed(&self) -> bool {
        self.failed
    }

    /// Кадр пришёл: копия в свою текстуру с мип-уровнями. None: ещё нет (или не вышло).
    pub fn poll(&mut self, d3d: &ID3D11Device, ctx: &ID3D11DeviceContext) -> Option<Shot> {
        if self.pool.is_none() {
            let r = self.slot.as_ref().and_then(|s| s.lock().ok().and_then(|mut g| g.result.take()));
            match r {
                Some(Ok((p, s))) => {
                    self.pool = Some(p);
                    self.session = Some(s);
                    self.slot = None;
                }
                Some(Err(e)) => {
                    crate::log(&format!("джинн: захват кадра окна не настроился: {e}"));
                    self.failed = true;
                    self.slot = None;
                    return None;
                }
                None => return None,
            }
        }
        let pool = self.pool.as_ref()?;
        let frame = pool.TryGetNextFrame().ok()?;
        let r = (|| -> Result<Shot> {
            let cs = frame.ContentSize()?;
            let surf = frame.Surface()?;
            let acc: IDirect3DDxgiInterfaceAccess = surf.cast()?;
            let src: ID3D11Texture2D = unsafe { acc.GetInterface()? };
            let mut sd = D3D11_TEXTURE2D_DESC::default();
            unsafe { src.GetDesc(&mut sd) };
            let (w, h) = (cs.Width as u32, cs.Height as u32);
            if cs.Width <= 0 || cs.Height <= 0 || w > sd.Width || h > sd.Height || sd.Format != DXGI_FORMAT_B8G8R8A8_UNORM
                || (self.thumb != 0 && (cs.Width != self.size.cx || cs.Height != self.size.cy))
            {
                return Err(windows::core::Error::from(E_INVALIDARG));
            }
            shot_from(d3d, ctx, &src, w, h)
        })();
        let _ = frame.Close();
        match r {
            Ok(s) => {
                self.stop();
                Some(s)
            }
            Err(e) => {
                crate::log(&format!("джинн: кадр окна не скопировался: {e}"));
                self.failed = true;
                None
            }
        }
    }

    /// Закрыть сессию и станцию (кадр получен или ждать больше нечего).
    pub fn stop(&mut self) {
        if let Some(slot) = self.slot.take() {
            if let Ok(mut g) = slot.lock() {
                g.abandoned = true;
                if let Some(Ok(x)) = g.result.take() {
                    close(x);
                }
            }
        }
        if let (Some(p), Some(s)) = (self.pool.take(), self.session.take()) {
            close((p, s));
        }
        unsafe {
            if self.thumb != 0 {
                let _ = DwmUnregisterThumbnail(self.thumb);
                self.thumb = 0;
            }
            if !self.station.0.is_null() {
                let _ = DestroyWindow(self.station);
                self.station = HWND::default();
            }
        }
    }
}

impl Drop for Grab {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Текстура с полной цепочкой мип-уровней из части (0, 0, w, h) текстуры src.
pub fn shot_from(d3d: &ID3D11Device, ctx: &ID3D11DeviceContext, src: &ID3D11Texture2D, w: u32, h: u32) -> Result<Shot> {
    unsafe {
        let format = DXGI_FORMAT_B8G8R8A8_UNORM;
        if d3d.CheckFormatSupport(format)? & D3D11_FORMAT_SUPPORT_MIP_AUTOGEN.0 as u32 == 0 {
            return Err(windows::core::Error::from(E_FAIL));
        }
        let mip_levels = u32::BITS - w.max(h).leading_zeros();
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: mip_levels,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: D3D11_RESOURCE_MISC_GENERATE_MIPS.0 as u32,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        d3d.CreateTexture2D(&desc, None, Some(&mut tex))?;
        let tex = tex.ok_or_else(|| windows::core::Error::from(E_POINTER))?;
        let b = D3D11_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
        ctx.CopySubresourceRegion(&tex, 0, 0, 0, 0, src, 0, Some(&b));
        let mut srv: Option<ID3D11ShaderResourceView> = None;
        d3d.CreateShaderResourceView(&tex, None, Some(&mut srv))?;
        let srv = srv.ok_or_else(|| windows::core::Error::from(E_POINTER))?;
        ctx.GenerateMips(&srv);
        Ok(Shot { srv, _tex: tex, w, h, mip_levels })
    }
}

/// Текстура из пикселей BGRA (premultiplied), для тестов и рендера диафильма.
#[cfg(test)]
pub fn shot_from_pixels(d3d: &ID3D11Device, ctx: &ID3D11DeviceContext, px: &[u8], w: u32, h: u32) -> Result<Shot> {
    unsafe {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let data = D3D11_SUBRESOURCE_DATA { pSysMem: px.as_ptr() as *const c_void, SysMemPitch: w * 4, SysMemSlicePitch: 0 };
        let mut tex: Option<ID3D11Texture2D> = None;
        d3d.CreateTexture2D(&desc, Some(&data), Some(&mut tex))?;
        let tex = tex.ok_or_else(|| windows::core::Error::from(E_POINTER))?;
        shot_from(d3d, ctx, &tex, w, h)
    }
}
