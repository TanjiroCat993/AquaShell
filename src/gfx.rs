//! Графика: D3D11 + DirectComposition (окно без собственной поверхности) + Direct2D/DirectWrite поверх.
//! Swapchain «для композиции» с premultiplied alpha: всё, что не нарисовали, прозрачно.

use std::cell::RefCell;

use windows::core::{Interface, Result};
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;

thread_local! {
    /// Одно устройство D3D11 на поток для всех окон (чёлка, доки, меню, настройки): D3D11CreateDevice
    /// стоит 150-250 мс, а окна создаются на лету. Своё у каждого окна только swapchain, цель
    /// DirectComposition и контекст D2D. Потерянное устройство (TDR, смена драйвера) создаём заново.
    static DEVICE: RefCell<Option<(ID3D11Device, ID3D11DeviceContext)>> = const { RefCell::new(None) };
}

fn create_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    unsafe {
        let mut d3d: Option<ID3D11Device> = None;
        let mut ctx: Option<ID3D11DeviceContext> = None;
        let levels = [D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_10_0];
        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
        let hr = D3D11CreateDevice(
            None::<&IDXGIAdapter>,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            flags,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut d3d),
            None,
            Some(&mut ctx),
        );
        if hr.is_err() {
            // WARP: программный рендер, если видеодрайвер не дал устройство
            D3D11CreateDevice(
                None::<&IDXGIAdapter>,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                flags,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut d3d),
                None,
                Some(&mut ctx),
            )?;
        }
        match (d3d, ctx) {
            (Some(d), Some(c)) => Ok((d, c)),
            _ => Err(windows::core::Error::from(windows::Win32::Foundation::E_POINTER)),
        }
    }
}

/// Общее устройство потока (создаётся при первом окне).
pub fn shared_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    if let Some((d, c)) = DEVICE.with(|s| s.borrow().clone()) {
        if unsafe { d.GetDeviceRemovedReason() }.is_ok() {
            return Ok((d, c));
        }
    }
    let (d, c) = create_device()?;
    DEVICE.with(|s| *s.borrow_mut() = Some((d.clone(), c.clone())));
    Ok((d, c))
}

pub struct Gfx {
    pub d3d: ID3D11Device,
    pub ctx: ID3D11DeviceContext,
    pub dxgi: IDXGIDevice,
    pub swap: IDXGISwapChain1,
    pub dcomp: IDCompositionDevice,
    _target: IDCompositionTarget,
    /// корневой визуал окна (чёлка вешает на него прозрачность через IDCompositionEffectGroup)
    pub visual: IDCompositionVisual,
    pub d2d_factory: ID2D1Factory1,
    pub d2d: ID2D1DeviceContext,
    pub dwrite: IDWriteFactory,
    pub backbuf: ID3D11Texture2D,
    pub rtv: ID3D11RenderTargetView,
    pub w: u32,
    pub h: u32,
}

impl Gfx {
    pub fn new(hwnd: HWND, w: u32, h: u32) -> Result<Self> {
        unsafe {
            let (d3d, ctx) = shared_device()?;
            let dxgi: IDXGIDevice = d3d.cast()?;
            let adapter = dxgi.GetAdapter()?;
            let factory: IDXGIFactory2 = adapter.GetParent()?;

            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: w,
                Height: h,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: false.into(),
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                Flags: 0,
            };
            let swap = factory.CreateSwapChainForComposition(&dxgi, &desc, None::<&IDXGIOutput>)?;

            let dcomp: IDCompositionDevice = DCompositionCreateDevice(&dxgi)?;
            let target = dcomp.CreateTargetForHwnd(hwnd, true)?;
            let visual = dcomp.CreateVisual()?;
            visual.SetContent(&swap)?;
            target.SetRoot(&visual)?;
            dcomp.Commit()?;

            let d2d_factory: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let d2d_device = d2d_factory.CreateDevice(&dxgi)?;
            let d2d = d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;

            // Во flip-модели буфер 0 всегда текущий задний буфер: цель создаём один раз.
            let backbuf: ID3D11Texture2D = swap.GetBuffer(0)?;
            let mut rtv: Option<ID3D11RenderTargetView> = None;
            d3d.CreateRenderTargetView(&backbuf, None, Some(&mut rtv))?;
            let surface: IDXGISurface = backbuf.cast()?;
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                colorContext: std::mem::ManuallyDrop::new(None),
            };
            let bmp = d2d.CreateBitmapFromDxgiSurface(&surface, Some(&props))?;
            d2d.SetTarget(&bmp);
            d2d.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);

            Ok(Gfx {
                d3d,
                ctx,
                dxgi,
                swap,
                dcomp,
                _target: target,
                visual,
                d2d_factory,
                d2d,
                dwrite,
                backbuf,
                rtv: rtv.unwrap(),
                w,
                h,
            })
        }
    }

    /// Replace the composition surface without recreating the HWND, hooks or capture session.
    /// Keep the previous surface and its dimensions if allocation fails.
    pub fn resize_height(&mut self, height: u32) -> Result<()> {
        if self.h == height { return Ok(()); }
        unsafe {
            let factory: IDXGIFactory2 = self.dxgi.GetAdapter()?.GetParent()?;
            let mut desc = self.swap.GetDesc1()?;
            desc.Width = self.w;
            desc.Height = height;
            let swap = factory.CreateSwapChainForComposition(&self.dxgi, &desc, None::<&IDXGIOutput>)?;
            let backbuf: ID3D11Texture2D = swap.GetBuffer(0)?;
            let mut rtv = None;
            self.d3d.CreateRenderTargetView(&backbuf, None, Some(&mut rtv))?;
            let rtv = rtv.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_POINTER))?;
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT { format: desc.Format, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: 96.0, dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                colorContext: std::mem::ManuallyDrop::new(None),
            };
            let surface: IDXGISurface = backbuf.cast()?;
            let bmp = self.d2d.CreateBitmapFromDxgiSurface(&surface, Some(&props))?;
            self.visual.SetContent(&swap)?;
            if let Err(e) = self.dcomp.Commit() {
                let _ = self.visual.SetContent(&self.swap);
                return Err(e);
            }
            self.d2d.SetTarget(&bmp);
            self.backbuf = backbuf;
            self.rtv = rtv;
            self.swap = swap;
            self.h = height;
            Ok(())
        }
    }

    pub fn clear(&self) {
        unsafe { self.ctx.ClearRenderTargetView(&self.rtv, &[0.0, 0.0, 0.0, 0.0]) }
    }

    pub fn present(&self) {
        unsafe {
            // без ожидания vsync: цикл сам ждёт кадр композиции (DwmFlush), окон несколько
            let _ = self.swap.Present(0, DXGI_PRESENT(0));
        }
    }
}

pub fn color(r: f32, g: f32, b: f32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r, g, b, a }
}

pub fn rect(l: f32, t: f32, r: f32, b: f32) -> D2D_RECT_F {
    D2D_RECT_F { left: l, top: t, right: r, bottom: b }
}
