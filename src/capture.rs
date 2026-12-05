//! Что находится под островом: захват монитора через Windows.Graphics.Capture.
//! Наше окно исключено из захвата (WDA_EXCLUDEFROMCAPTURE), поэтому в кадре видно то, что за ним.
//! Захват работает только пока остров стеклянный; в покое выключен.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use windows::core::{Interface, Result};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::*;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::gfx::Gfx;
use crate::glass::Glass;

pub const WM_APP_FRAME: u32 = 0x8000 + 2;

pub struct Capture {
    _item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    device: IDirect3DDevice,
    pending: Arc<AtomicBool>,
    size: SizeInt32,
    pub mon: RECT,
}

impl Capture {
    pub fn start(g: &Gfx, hmon: HMONITOR, mon: RECT, hwnd: HWND) -> Result<Capture> {
        unsafe {
            let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
            let item: GraphicsCaptureItem = interop.CreateForMonitor(hmon)?;
            let device: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&g.dxgi)?.cast()?;
            let size = item.Size()?;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&device, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, size)?;
            let pending = Arc::new(AtomicBool::new(false));
            let p2 = pending.clone();
            let h = hwnd.0 as isize;
            pool.FrameArrived(&TypedEventHandler::new(move |_, _| {
                // будим UI-поток один раз на пачку кадров
                if !p2.swap(true, Ordering::AcqRel) {
                    let _ = PostMessageW(Some(HWND(h as *mut _)), WM_APP_FRAME, WPARAM(0), LPARAM(0));
                }
                Ok(())
            }))?;
            let session = pool.CreateCaptureSession(&item)?;
            // без жёлтой рамки вокруг экрана (если Windows разрешит) и без курсора
            if let Ok(op) = GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless) {
                let _ = op.join();
            }
            if let Err(e) = session.SetIsBorderRequired(false) {
                crate::log(&format!("capture: рамку отключить нельзя: {e}"));
            }
            let _ = session.SetIsCursorCaptureEnabled(false);
            // 30 кадров в секунду фону хватает и экономит видеокарту
            let _ = session.SetMinUpdateInterval(windows_time::TimeSpan { duration: 333_333 });
            session.StartCapture()?;
            Ok(Capture { _item: item, pool, session, device, pending, size, mon })
        }
    }

    /// Забирает последний кадр и копирует область окна (x, y в координатах экрана) в фон стекла.
    pub fn pull(&mut self, g: &Gfx, glass: &Glass, win_x: i32, win_y: i32) -> bool {
        self.pending.store(false, Ordering::Release);
        let mut last = None;
        while let Ok(f) = self.pool.TryGetNextFrame() {
            if let Some(old) = last.replace(f) {
                let _: Direct3D11CaptureFrame = old;
            }
        }
        let Some(frame) = last else { return false };
        let ok = (|| -> Result<bool> {
            let cs = frame.ContentSize()?;
            if cs.Width != self.size.Width || cs.Height != self.size.Height {
                self.size = cs;
                self.pool.Recreate(&self.device, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, cs)?;
                return Ok(false);
            }
            let surface = frame.Surface()?;
            let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
            let tex: ID3D11Texture2D = unsafe { access.GetInterface()? };
            let x0 = (win_x - self.mon.left).max(0);
            let y0 = (win_y - self.mon.top).max(0);
            let x1 = (x0 + glass.w as i32).min(cs.Width);
            let y1 = (y0 + glass.h as i32).min(cs.Height);
            if x1 <= x0 || y1 <= y0 {
                return Ok(false);
            }
            let b = D3D11_BOX { left: x0 as u32, top: y0 as u32, front: 0, right: x1 as u32, bottom: y1 as u32, back: 1 };
            unsafe {
                g.ctx.CopySubresourceRegion(&glass.backdrop, 0, 0, 0, 0, &tex, 0, Some(&b));
            }
            glass.backdrop_updated(g);
            Ok(true)
        })()
        .unwrap_or(false);
        let _ = frame.Close();
        ok
    }

    pub fn stop(self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}
