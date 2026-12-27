//! Стекло панели дока: шейдер dock.hlsl + фон под окном (захват экрана или обои).
//! Фон лежит в текстуре размера окна с полной цепочкой mip: шейдер берёт из неё размытие и линзу.
//! Шейдер компилируется из d3dcompiler_47.dll (есть в любой Windows 10/11) один раз на процесс:
//! байткод лежит в BYTECODE, каждое следующее окно со стеклом создаёт шейдеры из него за доли мс.
#![allow(dead_code)]

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use windows::core::{s, Interface, Result, HSTRING, PCSTR, PCWSTR};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::*;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{GENERIC_READ, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::Fxc::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL, CLSCTX_INPROC_SERVER};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::Shell::{DesktopWallpaper, IDesktopWallpaper, DESKTOP_WALLPAPER_POSITION, DWPOS_FILL, DWPOS_STRETCH};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WDA_NONE};

use crate::gfx::Gfx;
use crate::settings::GlassStyle;

const SRC: &str = include_str!("dock.hlsl");

/// Backdrop шлёт это окну notify, когда пришёл новый кадр фона.
pub const WM_APP_BACKDROP: u32 = 0x8000 + 21;

/// Пока true, стекло не берёт новые кадры захвата и держит последний: на время снимка экрана
/// (shotguard.rs) окна стекла видны захвату, и свежий кадр содержал бы само стекло.
static FREEZE_BACKDROP: AtomicBool = AtomicBool::new(false);

/// Заморозить (true) или вернуть (false) обновление подложки стекла. Вызывает shotguard.
pub fn freeze_backdrop(on: bool) {
    FREEZE_BACKDROP.store(on, Ordering::Release);
}

/// Параметры кадра (координаты в пикселях окна, начало в левом верхнем углу).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct DockParams {
    pub view_size: [f32; 2],
    /// центр и половина размеров панели (скруглённый прямоугольник)
    pub panel_center: [f32; 2],
    pub panel_half: [f32; 2],
    pub radius: f32,
    /// 0 = матовое (покой), 1 = жидкое стекло (наведение); промежуточные значения плавно смешивают
    pub liquid: f32,
    pub time: f32,
    pub dpi: f32,
    /// курсор в пикселях окна (для блика), (-1,-1) если вне окна
    pub mouse: [f32; 2],
    /// 0..1: общая непрозрачность панели (для появления/скрытия)
    pub opacity: f32,
    pub _pad: f32,
    /// Параметры матовой подложки и минимальной яркости фона, задаёт draw_popup.
    pub _pad2: [f32; 2],
}

// cbuffer должен быть кратен 16 байтам
#[repr(C)]
struct ShaderParams {
    dock: DockParams,
    /// Границы актуального фона в пикселях текстуры (лево, верх, право, низ).
    sample_bounds: [f32; 4],
    liquid_controls: [f32; 4],
}

const _: () = assert!(std::mem::size_of::<ShaderParams>() == 96);

/// Уже загруженные обои, растянутые «Заполнением» на размер монитора (BGRA premultiplied).
struct WallCache {
    path: String,
    pos: i32,
    mw: i32,
    mh: i32,
    pixels: Vec<u32>,
}

pub struct DockGlass {
    pub w: u32,
    pub h: u32,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    cb: ID3D11Buffer,
    sampler: ID3D11SamplerState,
    blend: ID3D11BlendState,
    backdrop: ID3D11Texture2D,
    backdrop_srv: ID3D11ShaderResourceView,
    backdrop_rtv: ID3D11RenderTargetView,
    sample_bounds: Cell<[f32; 4]>,
    wall: RefCell<Option<WallCache>>,
    live_frame: Cell<Option<Instant>>,
}

fn compile_src(entry: PCSTR, target: PCSTR) -> std::result::Result<ID3DBlob, String> {
    unsafe {
        let mut code: Option<ID3DBlob> = None;
        let mut err: Option<ID3DBlob> = None;
        let r = D3DCompile(
            SRC.as_ptr() as *const _,
            SRC.len(),
            s!("dock.hlsl"),
            None,
            None,
            entry,
            target,
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut err),
        );
        match (r, code) {
            (Ok(()), Some(c)) => Ok(c),
            (r, _) => {
                let msg = err.map(|e| String::from_utf8_lossy(blob_bytes(&e)).into_owned()).unwrap_or_default();
                Err(format!("{:?}: {}", r.err().map(|e| e.code()), msg))
            }
        }
    }
}

/// Байткод (вершинный, пиксельный) на весь процесс. D3DCompile с O3 стоит 250-300 мс,
/// поэтому компилируем один раз (можно заранее в фоне: prewarm_shaders), дальше берём готовое.
static BYTECODE: OnceLock<std::result::Result<(Vec<u8>, Vec<u8>), String>> = OnceLock::new();

fn bytecode() -> Result<&'static (Vec<u8>, Vec<u8>)> {
    let r = BYTECODE.get_or_init(|| {
        let t = Instant::now();
        let vs = compile_src(s!("VSMain"), s!("vs_5_0"))?;
        let ps = compile_src(s!("PSMain"), s!("ps_5_0"))?;
        crate::log(&format!("стекло: шейдеры собраны за {} мс", t.elapsed().as_millis()));
        Ok((blob_bytes(&vs).to_vec(), blob_bytes(&ps).to_vec()))
    });
    r.as_ref().map_err(|m| {
        crate::log(&format!("dock: шейдер не собрался: {m}"));
        windows::core::Error::from(windows::Win32::Foundation::E_FAIL)
    })
}

/// Собрать шейдеры заранее в фоновом потоке (вызвать при запуске): первое окно со стеклом
/// не будет ждать компиляцию. Если окно попросит раньше, оно просто дождётся этого же результата.
pub fn prewarm_shaders() {
    let spawned = std::thread::Builder::new().name("shader-warm".into()).spawn(|| {
        let _ = bytecode();
    });
    if spawned.is_err() {
        crate::log("стекло: поток прогрева шейдеров не создан");
    }
}

fn compile(entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
    compile_src(entry, target).map_err(|m| {
        crate::log(&format!("dock: шейдер не собрался: {m}"));
        windows::core::Error::from(windows::Win32::Foundation::E_FAIL)
    })
}

fn blob_bytes(b: &ID3DBlob) -> &[u8] {
    unsafe { std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()) }
}

fn missing() -> windows::core::Error {
    windows::core::Error::from(windows::Win32::Foundation::E_POINTER)
}

impl DockGlass {
    pub fn new(g: &Gfx) -> Result<DockGlass> {
        Self::with_device(&g.d3d, g.w, g.h)
    }

    /// Создание без Gfx (для тестов и offscreen).
    fn with_device(d3d: &ID3D11Device, w: u32, h: u32) -> Result<DockGlass> {
        unsafe {
            let (vsb, psb) = bytecode()?;
            let mut vs = None;
            d3d.CreateVertexShader(vsb, None, Some(&mut vs))?;
            let mut ps = None;
            d3d.CreatePixelShader(psb, None, Some(&mut ps))?;

            let cbd = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<ShaderParams>() as u32,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            let mut cb = None;
            d3d.CreateBuffer(&cbd, None, Some(&mut cb))?;

            let sd = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            let mut sampler = None;
            d3d.CreateSamplerState(&sd, Some(&mut sampler))?;

            // шейдер выдаёт premultiplied alpha
            let mut bd = D3D11_BLEND_DESC::default();
            bd.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_ONE,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            let mut blend = None;
            d3d.CreateBlendState(&bd, Some(&mut blend))?;

            let w = w.max(1);
            let h = h.max(1);
            let td = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 0, // полная цепочка
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: D3D11_RESOURCE_MISC_GENERATE_MIPS.0 as u32,
            };
            let mut tex = None;
            d3d.CreateTexture2D(&td, None, Some(&mut tex))?;
            let backdrop = tex.ok_or_else(missing)?;
            let mut srv = None;
            d3d.CreateShaderResourceView(&backdrop, None, Some(&mut srv))?;
            let mut backdrop_rtv = None;
            d3d.CreateRenderTargetView(&backdrop, None, Some(&mut backdrop_rtv))?;

            Ok(DockGlass {
                w,
                h,
                vs: vs.ok_or_else(missing)?,
                ps: ps.ok_or_else(missing)?,
                cb: cb.ok_or_else(missing)?,
                sampler: sampler.ok_or_else(missing)?,
                blend: blend.ok_or_else(missing)?,
                backdrop,
                backdrop_srv: srv.ok_or_else(missing)?,
                backdrop_rtv: backdrop_rtv.ok_or_else(missing)?,
                sample_bounds: Cell::new([0.0, 0.0, w as f32, h as f32]),
                wall: RefCell::new(None),
                live_frame: Cell::new(None),
            })
        }
    }

    /// Рисует панель в g.rtv (premultiplied alpha, поверх уже очищенного буфера). D2D рисует иконки после.
    pub fn draw(&self, g: &Gfx, p: &DockParams) {
        self.draw_to(&g.ctx, &g.rtv, g.w, g.h, p);
    }

    pub(crate) fn draw_popup(&self, g: &Gfx, p: &DockParams, style: GlassStyle, mix: f32) {
        if style != GlassStyle::Plain && (mix <= 0.001 || !live_backdrop_fresh(self.live_frame.get(), Instant::now())) {
            self.draw_popup_translucent(g, p, style);
            return;
        }
        let (liquid, matte, mix, opacity) = match style {
            GlassStyle::Liquid => (p.liquid.clamp(0.82, 1.0), 0.11, mix, p.opacity),
            GlassStyle::Frosted => (0.0, 0.32, mix, p.opacity),
            GlassStyle::Plain => (0.0, 1.0, 0.0, p.opacity * 0.96),
        };
        let mix = mix.clamp(0.0, 1.0);
        let params = DockParams {
            liquid: liquid * mix,
            opacity,
            // На готовом фоне шейдер размывает матовое по более грубым mip-уровням.
            // Matte дополняет тонировку шейдера до примерно 30% и 58% соответственно.
            // При Matte = 1 шейдер пропускает чтение фона.
            _pad: 1.0 - mix,
            _pad2: [1.0 - (1.0 - matte) * mix, 1.0],
            ..*p
        };
        self.draw(g, &params);
    }

    /// Actual DirectComposition transparency: the real desktop behind the panel
    /// stays current even when it is animated. Do not sample one-shot screen captures.
    pub(crate) fn draw_popup_translucent(&self, g: &Gfx, p: &DockParams, style: GlassStyle) {
        let params = translucent_popup_params(p, style);
        self.draw(g, &params);
    }

    fn draw_to(&self, ctx: &ID3D11DeviceContext, rtv: &ID3D11RenderTargetView, w: u32, h: u32, p: &DockParams) {
        self.draw_to_controls(ctx, rtv, w, h, p, [
            crate::settings::liquid_glass_matte(),
            crate::settings::liquid_glass_transparency(),
            crate::settings::liquid_glass_blur(),
            0.0,
        ]);
    }

    /// The preview uses its own synthetic texture and draft controls, never a
    /// cached desktop capture or a write to the saved user's settings.
    pub(crate) fn draw_popup_preview(&self, g: &Gfx, p: &DockParams, matte: f32, transparency: f32, blur: f32) {
        let params = DockParams { liquid: 1.0, _pad: 0.0, _pad2: [0.11, 1.0], ..*p };
        self.draw_to_controls(&g.ctx, &g.rtv, g.w, g.h, &params, [matte, transparency, blur, 0.0]);
    }

    pub(crate) fn backdrop_from_preview(&self, g: &Gfx) -> bool {
        if self.w == 0 || self.h == 0 { return false; }
        let mut pixels = vec![0u32; (self.w * self.h) as usize];
        for y in 0..self.h {
            for x in 0..self.w {
                // Abstract coloured bands and contrasting grid, not a wallpaper.
                let band = (x.saturating_mul(7) / self.w + y.saturating_mul(3) / self.h) % 4;
                let (r, g, b) = match band {
                    0 => (244u32, 235u32, 215u32),
                    1 => (93u32, 167u32, 218u32),
                    2 => (42u32, 40u32, 66u32),
                    _ => (202u32, 109u32, 153u32),
                };
                let k = if (x + y / 2) % 23 < 3 { 0.48 } else { 1.0 };
                let c = |v: u32| (v as f32 * k).round() as u32;
                pixels[(y * self.w + x) as usize] = 0xff00_0000 | (c(r) << 16) | (c(g) << 8) | c(b);
            }
        }
        self.upload_backdrop(&g.ctx, &pixels);
        true
    }

    fn draw_to_controls(&self, ctx: &ID3D11DeviceContext, rtv: &ID3D11RenderTargetView, w: u32, h: u32, p: &DockParams, liquid_controls: [f32; 4]) {
        let params = ShaderParams { dock: *p, sample_bounds: self.sample_bounds.get(), liquid_controls };
        unsafe {
            ctx.UpdateSubresource(&self.cb, 0, None, &params as *const ShaderParams as *const _, 0, 0);
            ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            ctx.OMSetBlendState(&self.blend, None, 0xffff_ffff);
            let vp = D3D11_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: w as f32, Height: h as f32, MinDepth: 0.0, MaxDepth: 1.0 };
            ctx.RSSetViewports(Some(&[vp]));
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.IASetInputLayout(None);
            ctx.VSSetShader(&self.vs, None);
            ctx.PSSetShader(&self.ps, None);
            ctx.PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            ctx.PSSetShaderResources(0, Some(&[Some(self.backdrop_srv.clone())]));
            ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            ctx.Draw(3, 0);
            // отвязать: D2D и копирование кадра не должны видеть занятые ресурсы
            ctx.PSSetShaderResources(0, Some(&[None]));
            ctx.OMSetRenderTargets(None, None);
        }
    }

    /// Залить фон из памяти (BGRA, w*h пикселей) и пересчитать mip.
    /// Фон = снимок экрана под окном (GDI BitBlt). Для коротко живущих окон (меню): снимать ДО показа окна,
    /// тогда в снимке то, что под ним. x, y: левый верхний угол окна в экранных координатах.
    pub fn backdrop_from_screen(&self, g: &Gfx, x: i32, y: i32) -> bool {
        let rect = RECT { left: x, top: y, right: x + self.w as i32, bottom: y + self.h as i32 };
        with_screen_pixels(rect, windows::Win32::Graphics::Gdi::SRCCOPY, |px| {
            self.upload_backdrop(&g.ctx, px);
        }).is_some()
    }

    fn upload_backdrop(&self, ctx: &ID3D11DeviceContext, px: &[u32]) {
        self.live_frame.set(None);
        if px.len() < (self.w * self.h) as usize {
            return;
        }
        unsafe {
            ctx.UpdateSubresource(&self.backdrop, 0, None, px.as_ptr() as *const _, self.w * 4, 0);
            ctx.GenerateMips(&self.backdrop_srv);
        }
        self.sample_bounds.set([0.0, 0.0, self.w as f32, self.h as f32]);
    }

    /// Тёмный вертикальный градиент: фон, когда обоев нет.
    fn fallback_gradient(&self, ctx: &ID3D11DeviceContext) {
        let (w, h) = (self.w as usize, self.h as usize);
        let mut px = vec![0u32; w * h];
        let top = [52.0f32, 44.0, 40.0]; // B, G, R
        let bot = [26.0f32, 20.0, 18.0];
        for (y, row) in px.chunks_exact_mut(w).enumerate() {
            let t = y as f32 / (h.max(2) - 1) as f32;
            let c = |i: usize| (top[i] + (bot[i] - top[i]) * t).round() as u32;
            row.fill(0xff00_0000 | (c(2) << 16) | (c(1) << 8) | c(0));
        }
        self.upload_backdrop(ctx, &px);
    }

    /// Режим «видно на скринах» (окно не исключено из захвата): фон = обои этого монитора.
    /// win: прямоугольник окна дока в экранных координатах, mon: прямоугольник монитора.
    pub fn backdrop_from_wallpaper(&self, g: &Gfx, mon: RECT, win: RECT) -> bool {
        self.wallpaper_to(&g.ctx, mon, win)
    }

    fn copy_monitor(&self, ctx: &ID3D11DeviceContext, texture: &ID3D11Texture2D, mon: RECT, x: i32, y: i32, size: [i32; 2]) -> bool {
        let Some((dx, dy, b)) = copy_box(x - mon.left, y - mon.top, self.w, self.h, size[0], size[1]) else {
            return false;
        };
        unsafe {
            if dx != 0 || dy != 0 || b.right - b.left != self.w || b.bottom - b.top != self.h {
                ctx.ClearRenderTargetView(&self.backdrop_rtv, &[0.11, 0.11, 0.125, 1.0]);
            }
            ctx.CopySubresourceRegion(&self.backdrop, 0, dx, dy, 0, texture, 0, Some(&b));
            ctx.GenerateMips(&self.backdrop_srv);
        }
        self.sample_bounds.set([dx as f32, dy as f32, (dx + b.right - b.left) as f32, (dy + b.bottom - b.top) as f32]);
        true
    }

    fn wallpaper_to(&self, ctx: &ID3D11DeviceContext, mon: RECT, win: RECT) -> bool {
        let mw = mon.right - mon.left;
        let mh = mon.bottom - mon.top;
        if mw <= 0 || mh <= 0 {
            self.fallback_gradient(ctx);
            return false;
        }
        let Some((path, pos)) = wallpaper_for(mon) else {
            self.fallback_gradient(ctx);
            return false;
        };
        let mut cache = self.wall.borrow_mut();
        let fresh = matches!(&*cache, Some(c) if c.path == path && c.pos == pos.0 && c.mw == mw && c.mh == mh);
        if !fresh {
            match load_wallpaper(&path, mw as u32, mh as u32, pos == DWPOS_STRETCH) {
                Ok(pixels) => *cache = Some(WallCache { path, pos: pos.0, mw, mh, pixels }),
                Err(e) => {
                    crate::log(&format!("dock: обои не загрузились: {e}"));
                    *cache = None;
                    drop(cache);
                    self.fallback_gradient(ctx);
                    return false;
                }
            }
        }
        let Some(c) = cache.as_ref() else { return false };
        // вырезаем область окна; за краем монитора повторяем крайние пиксели
        let (w, h) = (self.w as usize, self.h as usize);
        let ox = win.left - mon.left;
        let oy = win.top - mon.top;
        let mut out = vec![0u32; w * h];
        for (y, row) in out.chunks_exact_mut(w).enumerate() {
            let sy = (oy + y as i32).clamp(0, mh - 1) as usize;
            let src = &c.pixels[sy * mw as usize..(sy + 1) * mw as usize];
            for (x, d) in row.iter_mut().enumerate() {
                let sx = (ox + x as i32).clamp(0, mw - 1) as usize;
                *d = src[sx] | 0xff00_0000;
            }
        }
        self.upload_backdrop(ctx, &out);
        true
    }
}

/// Путь к обоям монитора mon и способ размещения. None: обоев нет (сплошной цвет) или ошибка.
fn wallpaper_for(mon: RECT) -> Option<(String, DESKTOP_WALLPAPER_POSITION)> {
    unsafe {
        let dw: IDesktopWallpaper = match CoCreateInstance(&DesktopWallpaper, None, CLSCTX_ALL) {
            Ok(d) => d,
            Err(e) => {
                crate::log(&format!("dock: IDesktopWallpaper недоступен: {e}"));
                return None;
            }
        };
        let count = dw.GetMonitorDevicePathCount().ok()?;
        // точное совпадение прямоугольника, иначе монитор с наибольшим пересечением
        let mut best: Option<(i64, String)> = None;
        for i in 0..count {
            let Ok(id) = dw.GetMonitorDevicePathAt(i) else { continue };
            let idstr = id.to_string().unwrap_or_default();
            let rc = dw.GetMonitorRECT(PCWSTR(id.0));
            CoTaskMemFree(Some(id.0 as *const _));
            let Ok(rc) = rc else { continue };
            let score = if rc == mon {
                i64::MAX
            } else {
                let iw = (rc.right.min(mon.right) - rc.left.max(mon.left)).max(0) as i64;
                let ih = (rc.bottom.min(mon.bottom) - rc.top.max(mon.top)).max(0) as i64;
                iw * ih
            };
            if score > 0 && best.as_ref().map(|b| score > b.0).unwrap_or(true) {
                best = Some((score, idstr));
            }
        }
        let (_, id) = best?;
        let hid = HSTRING::from(id.as_str());
        let wp = dw.GetWallpaper(&hid).ok()?;
        let path = wp.to_string().unwrap_or_default();
        CoTaskMemFree(Some(wp.0 as *const _));
        if path.is_empty() || !std::path::Path::new(&path).exists() {
            return None;
        }
        let pos = dw.GetPosition().unwrap_or(DWPOS_FILL);
        Some((path, pos))
    }
}

/// Загрузка обоев через WIC и размещение на мониторе mw x mh: «Заполнение» (cover по центру) или «Растянуть».
fn load_wallpaper(path: &str, mw: u32, mh: u32, stretch: bool) -> Result<Vec<u32>> {
    unsafe {
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let hpath = HSTRING::from(path);
        let dec = wic.CreateDecoderFromFilename(&hpath, None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)?;
        let frame = dec.GetFrame(0)?;
        let conv = wic.CreateFormatConverter()?;
        conv.Initialize(&frame, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;
        let (mut iw, mut ih) = (0u32, 0u32);
        conv.GetSize(&mut iw, &mut ih)?;
        if iw == 0 || ih == 0 {
            return Err(missing());
        }
        let rc = if stretch {
            WICRect { X: 0, Y: 0, Width: iw as i32, Height: ih as i32 }
        } else {
            let sc = (mw as f64 / iw as f64).max(mh as f64 / ih as f64);
            let cw = ((mw as f64 / sc).round() as u32).clamp(1, iw);
            let ch = ((mh as f64 / sc).round() as u32).clamp(1, ih);
            WICRect { X: ((iw - cw) / 2) as i32, Y: ((ih - ch) / 2) as i32, Width: cw as i32, Height: ch as i32 }
        };
        let clip = wic.CreateBitmapClipper()?;
        clip.Initialize(&conv, &rc)?;
        let scaler = wic.CreateBitmapScaler()?;
        if scaler.Initialize(&clip, mw, mh, WICBitmapInterpolationModeHighQualityCubic).is_err() {
            scaler.Initialize(&clip, mw, mh, WICBitmapInterpolationModeFant)?;
        }
        let mut px = vec![0u32; (mw * mh) as usize];
        let bytes = std::slice::from_raw_parts_mut(px.as_mut_ptr() as *mut u8, px.len() * 4);
        scaler.CopyPixels(std::ptr::null(), mw * 4, bytes)?;
        Ok(px)
    }
}

fn with_screen_pixels<T>(rect: RECT, rop: windows::Win32::Graphics::Gdi::ROP_CODE, f: impl FnOnce(&[u32]) -> T) -> Option<T> {
    use windows::Win32::Graphics::Gdi::*;
    let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
    if w <= 0 || h <= 0 {
        return None;
    }
    unsafe {
        let screen = GetDC(None);
        if screen.is_invalid() {
            return None;
        }
        let mem = CreateCompatibleDC(Some(screen));
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let mut result = None;
        if !mem.is_invalid() {
            if let Ok(dib) = CreateDIBSection(Some(mem), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
                let old = SelectObject(mem, dib.into());
                if !old.is_invalid() {
                    if !bits.is_null() && BitBlt(mem, 0, 0, w, h, Some(screen), rect.left, rect.top, rop).is_ok() && GdiFlush().as_bool() {
                        let px = std::slice::from_raw_parts_mut(bits.cast::<u32>(), w as usize * h as usize);
                        for p in px.iter_mut() {
                            *p |= 0xff00_0000;
                        }
                        result = Some(f(px));
                    }
                    SelectObject(mem, old);
                }
                let _ = DeleteObject(dib.into());
            }
            let _ = DeleteDC(mem);
        }
        ReleaseDC(None, screen);
        result
    }
}

const POPUP_FADE: Duration = Duration::from_millis(180);
const LIVE_MAX_AGE: Duration = Duration::from_millis(900);

fn live_backdrop_fresh(frame: Option<Instant>, now: Instant) -> bool {
    frame.is_some_and(|t| now.saturating_duration_since(t) < LIVE_MAX_AGE)
}

fn translucent_popup_params(p: &DockParams, style: GlassStyle) -> DockParams {
    match style {
        GlassStyle::Liquid => DockParams { liquid: 1.0, _pad: 0.0, _pad2: [1.0, 2.0], ..*p },
        GlassStyle::Frosted => DockParams { liquid: 0.0, _pad: 0.0, _pad2: [1.0, 2.0], ..*p },
        GlassStyle::Plain => DockParams { liquid: 0.0, opacity: p.opacity * 0.96, _pad: 1.0, _pad2: [1.0, 1.0], ..*p },
    }
}

enum PopupSource {
    Capture(Backdrop),
    Screen { texture: ID3D11Texture2D, bounds: RECT },
    Wallpaper(RECT),
}

/// Фон привязан к одному показу и положению окна на мониторе.
pub(crate) struct PopupBackdrop {
    source: PopupSource,
    origin: [i32; 2],
    capture_after: Option<i64>,
    ready: Option<Instant>,
}

impl PopupBackdrop {
    pub(crate) fn new(g: &Gfx, hmon: HMONITOR, mon: RECT, hwnd: HWND, origin: [i32; 2], excluded: bool, snapshot: Option<RECT>) -> Option<Self> {
        use windows::Win32::Graphics::Dwm::DwmFlush;
        use windows::Win32::Graphics::Gdi::{CAPTUREBLT, SRCCOPY};

        // Даём DWM скрыть прежнее меню или превью и применить исключение из захвата.
        let capture_after = qpc_100ns();
        unsafe { DwmFlush().ok()?; }
        if let Some(after) = capture_after.filter(|_| excluded) {
            if let Ok(capture) = Backdrop::start_capture(g, hmon, mon, hwnd, true) {
                return Some(Self {
                    source: PopupSource::Capture(capture),
                    origin,
                    capture_after: Some(after),
                    ready: None,
                });
            }
        }

        let area = snapshot?;
        let bounds = RECT {
            left: area.left.max(mon.left), top: area.top.max(mon.top),
            right: area.right.min(mon.right), bottom: area.bottom.min(mon.bottom),
        };
        let texture = with_screen_pixels(bounds, SRCCOPY | CAPTUREBLT, |px| {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: (bounds.right - bounds.left) as u32,
                Height: (bounds.bottom - bounds.top) as u32,
                MipLevels: 1, ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_IMMUTABLE, ..Default::default()
            };
            let data = D3D11_SUBRESOURCE_DATA {
                pSysMem: px.as_ptr().cast(), SysMemPitch: desc.Width * 4, SysMemSlicePitch: 0,
            };
            let mut texture = None;
            unsafe { g.d3d.CreateTexture2D(&desc, Some(&data), Some(&mut texture)).ok()?; }
            texture
        }).flatten()?;
        Some(Self {
            source: PopupSource::Screen { texture, bounds },
            origin,
            capture_after: None,
            ready: None,
        })
    }

    pub(crate) fn while_visible(g: &Gfx, glass: &DockGlass, hmon: HMONITOR, mon: RECT, hwnd: HWND, win: RECT, excluded: bool) -> Option<Self> {
        let origin = [win.left, win.top];
        if excluded {
            if let Some(capture) = Self::new(g, hmon, mon, hwnd, origin, true, None) {
                return Some(capture);
            }
        }
        // Уже открытое окно попадёт в снимок экрана. Для него берём обои монитора.
        let mut wallpaper = Self { source: PopupSource::Wallpaper(mon), origin, capture_after: None, ready: None };
        if !wallpaper.copy_latest(glass, g) {
            return None;
        }
        wallpaper.ready = Some(Instant::now());
        Some(wallpaper)
    }

    pub(crate) fn move_to(&mut self, glass: &DockGlass, g: &Gfx, x: i32, y: i32) {
        if self.origin == [x, y] {
            return;
        }
        self.origin = [x, y];
        // При расширении меню переносим область выборки того же кадра.
        // Ждать следующего кадра пришлось бы даже при неподвижном фоне.
        if !self.copy_latest(glass, g) {
            self.ready = None;
        }
    }

    fn copy_latest(&self, glass: &DockGlass, g: &Gfx) -> bool {
        let [x, y] = self.origin;
        let (texture, bounds, size) = match &self.source {
            PopupSource::Capture(capture) => {
                let Some(frame) = &capture.last_frame else { return false };
                (&frame.texture, capture.mon, frame.size)
            }
            PopupSource::Screen { texture, bounds } => {
                glass.live_frame.set(None);
                (texture, *bounds, [bounds.right - bounds.left, bounds.bottom - bounds.top])
            }
            PopupSource::Wallpaper(mon) => {
                let win = RECT { left: x, top: y, right: x + g.w as i32, bottom: y + g.h as i32 };
                return glass.backdrop_from_wallpaper(g, *mon, win);
            }
        };
        glass.copy_monitor(&g.ctx, texture, bounds, x, y, size)
    }

    pub(crate) fn update(&mut self, glass: &DockGlass, g: &Gfx) -> bool {
        let [x, y] = self.origin;
        let updated = if let PopupSource::Capture(capture) = &mut self.source {
            capture.pull_after(g, glass, x, y, self.capture_after)
        } else {
            matches!(self.source, PopupSource::Screen { .. }) && self.ready.is_none() && self.copy_latest(glass, g)
        };
        if updated {
            self.ready.get_or_insert_with(Instant::now);
        }
        updated
    }

    pub(crate) fn mix(&self) -> f32 {
        self.ready.map_or(0.0, |t| {
            let u = (t.elapsed().as_secs_f32() / POPUP_FADE.as_secs_f32()).min(1.0);
            u * u * (3.0 - 2.0 * u)
        })
    }

    pub(crate) fn fading_at(&self, at: Instant) -> bool {
        self.ready.is_some_and(|t| at.saturating_duration_since(t) < POPUP_FADE)
    }
}

// SystemRelativeTime использует QPC в единицах по 100 нс. Модуль Win32_System_Performance
// в Cargo.toml выключен, поэтому берём две функции kernel32 с их системными сигнатурами.
#[link(name = "kernel32")]
extern "system" {
    fn QueryPerformanceCounter(value: *mut i64) -> windows::core::BOOL;
    fn QueryPerformanceFrequency(value: *mut i64) -> windows::core::BOOL;
}

fn qpc_100ns() -> Option<i64> {
    static FREQ: OnceLock<i64> = OnceLock::new();
    let freq = *FREQ.get_or_init(|| {
        let mut freq = 0;
        unsafe { QueryPerformanceFrequency(&mut freq) }.as_bool().then_some(freq).unwrap_or(0)
    });
    let mut count = 0;
    if freq <= 0 || !unsafe { QueryPerformanceCounter(&mut count) }.as_bool() {
        return None;
    }
    i64::try_from(i128::from(count) * 10_000_000 / i128::from(freq)).ok()
}

struct CapturedFrame {
    frame: Direct3D11CaptureFrame,
    texture: ID3D11Texture2D,
    size: [i32; 2],
}

impl Drop for CapturedFrame {
    fn drop(&mut self) {
        let _ = self.frame.Close();
    }
}

/// Захват монитора (Windows.Graphics.Capture) для фона под доком. Окно дока должно быть исключено из захвата
/// (SetWindowDisplayAffinity WDA_EXCLUDEFROMCAPTURE), это делает сам Backdrop::start.
pub struct Backdrop {
    _item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    device: IDirect3DDevice,
    pending: Arc<AtomicBool>,
    size: SizeInt32,
    mon: RECT,
    hwnd: isize,
    /// кадр, отложенный ручным троттлингом
    held: Option<Direct3D11CaptureFrame>,
    /// Последний кадр текущего показа меню, доступный при смене координат.
    last_frame: Option<CapturedFrame>,
    /// ручной троттлинг (если SetMinUpdateInterval недоступен), 0 = выключен
    min_interval: Cell<Duration>,
    last_copy: Option<Instant>,
    /// уже ждёт отложенный будильник
    waking: Arc<AtomicBool>,
    expiry_waking: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
}

impl Backdrop {
    pub fn start(g: &Gfx, hmon: HMONITOR, mon: RECT, hwnd: HWND) -> Result<Backdrop> {
        Self::start_capture(g, hmon, mon, hwnd, false)
    }

    fn start_capture(g: &Gfx, hmon: HMONITOR, mon: RECT, hwnd: HWND, popup: bool) -> Result<Backdrop> {
        unsafe {
            let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
            let item: GraphicsCaptureItem = interop.CreateForMonitor(hmon)?;
            let device: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&g.dxgi)?.cast()?;
            let size = item.Size()?;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&device, DirectXPixelFormat::B8G8R8A8UIntNormalized, 3, size)?;
            let pending = Arc::new(AtomicBool::new(false));
            let p2 = pending.clone();
            let h = hwnd.0 as isize;
            pool.FrameArrived(&TypedEventHandler::new(move |_, _| {
                // будим UI-поток один раз на пачку кадров
                if !p2.swap(true, Ordering::AcqRel) {
                    let _ = PostMessageW(Some(HWND(h as *mut _)), WM_APP_BACKDROP, WPARAM(0), LPARAM(0));
                }
                Ok(())
            }))?;
            let session = pool.CreateCaptureSession(&item)?;
            // без жёлтой рамки (если Windows разрешит) и без курсора
            if !popup {
                if let Ok(op) = GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless) {
                    let _ = op.join();
                }
            }
            let _ = session.SetIsCursorCaptureEnabled(false);
            let b = Backdrop {
                _item: item,
                pool,
                session,
                device,
                pending,
                size,
                mon,
                hwnd: h,
                held: None,
                last_frame: None,
                min_interval: Cell::new(Duration::ZERO),
                last_copy: None,
                waking: Arc::new(AtomicBool::new(false)),
                expiry_waking: Arc::new(AtomicBool::new(false)),
                alive: Arc::new(AtomicBool::new(true)),
            };
            if let Err(e) = b.session.SetIsBorderRequired(false) {
                if popup {
                    return Err(e);
                }
                crate::log(&format!("dock: рамку захвата отключить нельзя: {e}"));
            }
            b.set_fps(15);
            // Без исключения окна в фон попадёт само стекло со значками.
            if !popup {
                SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)?;
            }
            if let Err(e) = b.session.StartCapture() {
                if !popup {
                    let _ = SetWindowDisplayAffinity(hwnd, WDA_NONE);
                }
                return Err(e);
            }
            Ok(b)
        }
    }

    /// Частота кадров захвата: в покое мало (матовое стекло), при наведении больше.
    pub fn set_fps(&self, fps: u32) {
        let fps = fps.clamp(1, 240);
        let ticks = 10_000_000i64 / fps as i64;
        match self.session.SetMinUpdateInterval(windows_time::TimeSpan { duration: ticks }) {
            Ok(()) => self.min_interval.set(Duration::ZERO),
            // старая Windows: ограничиваем сами в pull
            Err(_) => self.min_interval.set(Duration::from_micros(1_000_000 / fps as u64)),
        }
    }

    /// Забрать последний кадр и скопировать область окна в фон стекла. true, если фон обновился.
    pub fn pull(&mut self, g: &Gfx, glass: &DockGlass, win_x: i32, win_y: i32) -> bool {
        self.pull_after(g, glass, win_x, win_y, None)
    }

    fn pull_after(&mut self, g: &Gfx, glass: &DockGlass, win_x: i32, win_y: i32, after: Option<i64>) -> bool {
        self.pending.store(false, Ordering::Release);
        let expired = glass.live_frame.get().is_some_and(|t| t.elapsed() >= LIVE_MAX_AGE);
        if expired { glass.live_frame.set(None); }
        if let Some(t) = glass.live_frame.get() {
            self.wake_expiry(LIVE_MAX_AGE.saturating_sub(t.elapsed()));
        }
        if FREEZE_BACKDROP.load(Ordering::Acquire) {
            // подложка заморожена: кадры забираем и выбрасываем, чтобы пул не переполнился
            if let Some(old) = self.held.take() {
                let _ = old.Close();
            }
            while let Ok(f) = self.pool.TryGetNextFrame() {
                let _ = f.Close();
            }
            return expired;
        }
        // оставляем только самый свежий кадр
        while let Ok(f) = self.pool.TryGetNextFrame() {
            if let Some(old) = self.held.replace(f) {
                let _ = old.Close();
            }
        }
        if self.held.is_none() { return expired; }
        let iv = self.min_interval.get();
        if !iv.is_zero() {
            if let Some(t) = self.last_copy {
                let el = t.elapsed();
                if el < iv {
                    self.wake_later(iv - el);
                    return expired;
                }
            }
        }
        let Some(frame) = self.held.take() else { return expired };
        let timely = match (frame.SystemRelativeTime(), qpc_100ns()) {
            (Ok(time), Some(now)) => time.duration <= now && now - time.duration <= 7_500_000 &&
                after.is_none_or(|after| time.duration >= after),
            _ => false,
        };
        if !timely {
            let _ = frame.Close();
            return expired;
        }
        match self.copy_frame(g, glass, &frame, win_x, win_y) {
            Ok(Some((texture, size))) => {
                let copied = Instant::now();
                self.last_copy = Some(copied);
                glass.live_frame.set(Some(copied));
                self.wake_expiry(LIVE_MAX_AGE);
                if after.is_some() {
                    self.last_frame = Some(CapturedFrame { frame, texture, size });
                } else {
                    let _ = frame.Close();
                }
                true
            }
            result => {
                let _ = frame.Close();
                if let Err(e) = result {
                    crate::log(&format!("dock: кадр фона не скопирован: {e}"));
                }
                expired || glass.live_frame.take().is_some()
            }
        }
    }

    fn copy_frame(&mut self, g: &Gfx, glass: &DockGlass, frame: &Direct3D11CaptureFrame, win_x: i32, win_y: i32) -> Result<Option<(ID3D11Texture2D, [i32; 2])>> {
        let cs = frame.ContentSize()?;
        if cs.Width <= 0 || cs.Height <= 0 {
            return Ok(None);
        }
        if cs.Width != self.size.Width || cs.Height != self.size.Height {
            self.last_frame = None;
            frame.Close()?;
            self.pool.Recreate(&self.device, DirectXPixelFormat::B8G8R8A8UIntNormalized, 3, cs)?;
            self.size = cs;
            return Ok(None);
        }
        let surface = frame.Surface()?;
        let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
        let tex: ID3D11Texture2D = unsafe { access.GetInterface()? };
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { tex.GetDesc(&mut desc); }
        if desc.Width < cs.Width as u32 || desc.Height < cs.Height as u32 || desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            return Ok(None);
        }
        let size = [cs.Width, cs.Height];
        Ok(glass.copy_monitor(&g.ctx, &tex, self.mon, win_x, win_y, size).then_some((tex, size)))
    }

    /// Ручной троттлинг: разбудить UI-поток, когда отложенный кадр можно показать.
    fn wake_later(&self, after: Duration) {
        if self.waking.swap(true, Ordering::AcqRel) {
            return;
        }
        let waking = self.waking.clone();
        let h = self.hwnd;
        let spawned = std::thread::Builder::new().name("dock-backdrop-wake".into()).spawn(move || {
            std::thread::sleep(after + Duration::from_millis(1));
            waking.store(false, Ordering::Release);
            unsafe {
                let _ = PostMessageW(Some(HWND(h as *mut _)), WM_APP_BACKDROP, WPARAM(0), LPARAM(0));
            }
        });
        if spawned.is_err() {
            self.waking.store(false, Ordering::Release);
        }
    }

    fn wake_expiry(&self, after: Duration) {
        if self.expiry_waking.swap(true, Ordering::AcqRel) { return; }
        let waking = self.expiry_waking.clone();
        let alive = self.alive.clone();
        let h = self.hwnd;
        if std::thread::Builder::new().name("aqua-backdrop-expiry".into()).spawn(move || {
            std::thread::sleep(after + Duration::from_millis(2));
            waking.store(false, Ordering::Release);
            if alive.load(Ordering::Acquire) {
                unsafe { let _ = PostMessageW(Some(HWND(h as *mut _)), WM_APP_BACKDROP, WPARAM(0), LPARAM(0)); }
            }
        }).is_err() { self.expiry_waking.store(false, Ordering::Release); }
    }

    pub fn stop(self) {
        // окно снова видно на скриншотах (режим с обоями)
        unsafe {
            let _ = SetWindowDisplayAffinity(HWND(self.hwnd as *mut _), WDA_NONE);
        }
        drop(self);
    }
}

impl Drop for Backdrop {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        if let Some(f) = self.held.take() {
            let _ = f.Close();
        }
        self.last_frame = None;
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

/// Область кадра монитора для окна: (ox, oy) смещение окна от левого верхнего угла монитора
/// (может быть отрицательным), окно w x h, кадр fw x fh. Возвращает (dst_x, dst_y, src_box).
fn copy_box(ox: i32, oy: i32, w: u32, h: u32, fw: i32, fh: i32) -> Option<(u32, u32, D3D11_BOX)> {
    let x0 = ox.max(0);
    let y0 = oy.max(0);
    let x1 = ox.saturating_add(w as i32).min(fw);
    let y1 = oy.saturating_add(h as i32).min(fh);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let dx = (x0 - ox) as u32;
    let dy = (y0 - oy) as u32;
    Some((dx, dy, D3D11_BOX { left: x0 as u32, top: y0 as u32, front: 0, right: x1 as u32, bottom: y1 as u32, back: 1 }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::GUID;
    use windows::Win32::Foundation::{GENERIC_WRITE, HMODULE};
    use windows::Win32::Graphics::Dxgi::IDXGIAdapter;
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

    const W: u32 = 400;
    const H: u32 = 120;

    #[test]
    fn dock_bytecode_cached() {
        let a = bytecode().expect("байткод") as *const (Vec<u8>, Vec<u8>);
        let t = Instant::now();
        let b = bytecode().expect("байткод") as *const (Vec<u8>, Vec<u8>);
        assert_eq!(a, b, "второй раз тот же кэш");
        assert!(t.elapsed() < Duration::from_millis(5), "второй раз без компиляции");
        let (vs, ps) = bytecode().expect("байткод");
        assert!(!vs.is_empty() && !ps.is_empty());
    }

    #[test]
    fn dock_shader_compiles() {
        if let Err(e) = compile_src(s!("VSMain"), s!("vs_5_0")) {
            panic!("VSMain не собрался: {e}");
        }
        if let Err(e) = compile_src(s!("PSMain"), s!("ps_5_0")) {
            panic!("PSMain не собрался: {e}");
        }
    }

    #[test]
    fn copy_box_negative_monitor() {
        // окно левее/выше начала кадра: копируется только видимая часть со сдвигом в приёмнике
        let (dx, dy, b) = copy_box(-30, -10, 100, 50, 1920, 1080).expect("есть пересечение");
        assert_eq!((dx, dy), (30, 10));
        assert_eq!((b.left, b.top, b.right, b.bottom), (0, 0, 70, 40));
        // окно правее/ниже кадра: обрезка
        let (dx, dy, b) = copy_box(1900, 1060, 100, 50, 1920, 1080).expect("есть пересечение");
        assert_eq!((dx, dy), (0, 0));
        assert_eq!((b.left, b.top, b.right, b.bottom), (1900, 1060, 1920, 1080));
        assert!(copy_box(2000, 0, 100, 50, 1920, 1080).is_none());
    }

    /// Пёстрый фон для превью: диагональный цветной градиент и контрастные полосы (видно линзу и размытие).
    fn test_backdrop() -> Vec<u32> {
        let mut px = vec![0u32; (W * H) as usize];
        for y in 0..H {
            for x in 0..W {
                let fx = x as f32 / W as f32;
                let fy = y as f32 / H as f32;
                let mut r = 0.95 - 0.55 * fx;
                let mut g = 0.35 + 0.45 * fy;
                let mut b = 0.30 + 0.65 * fx;
                // белые и тёмные полосы
                let stripe = ((x as i32 + y as i32 / 2) / 14) % 4;
                if stripe == 0 {
                    r = r * 0.4 + 0.6;
                    g = g * 0.4 + 0.6;
                    b = b * 0.4 + 0.6;
                } else if stripe == 2 {
                    r *= 0.35;
                    g *= 0.35;
                    b *= 0.35;
                }
                let c = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
                px[(y * W + x) as usize] = 0xff00_0000 | (c(r) << 16) | (c(g) << 8) | c(b);
            }
        }
        px
    }

    const QA28_DEFAULT: [f32; 4] = [0.65, 0.15, 0.60, 0.0];

    fn render(glass: &DockGlass, d3d: &ID3D11Device, ctx: &ID3D11DeviceContext, p: &DockParams) -> Vec<u8> {
        render_controls(glass, d3d, ctx, p, QA28_DEFAULT)
    }

    fn render_controls(glass: &DockGlass, d3d: &ID3D11Device, ctx: &ID3D11DeviceContext, p: &DockParams, controls: [f32; 4]) -> Vec<u8> {
        unsafe {
            let td = D3D11_TEXTURE2D_DESC {
                Width: W,
                Height: H,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut rt = None;
            d3d.CreateTexture2D(&td, None, Some(&mut rt)).expect("rt");
            let rt = rt.expect("rt");
            let mut rtv = None;
            d3d.CreateRenderTargetView(&rt, None, Some(&mut rtv)).expect("rtv");
            let rtv = rtv.expect("rtv");
            ctx.ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 0.0]);
            glass.draw_to_controls(ctx, &rtv, W, H, p, controls);

            let sd = D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..td
            };
            let mut st = None;
            d3d.CreateTexture2D(&sd, None, Some(&mut st)).expect("staging");
            let st = st.expect("staging");
            ctx.CopyResource(&st, &rt);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m)).expect("map");
            let mut out = vec![0u8; (W * H * 4) as usize];
            for y in 0..H as usize {
                let src = std::slice::from_raw_parts((m.pData as *const u8).add(y * m.RowPitch as usize), (W * 4) as usize);
                out[y * (W * 4) as usize..(y + 1) * (W * 4) as usize].copy_from_slice(src);
            }
            ctx.Unmap(&st, 0);
            out
        }
    }

    fn px(img: &[u8], x: u32, y: u32) -> [f32; 4] {
        let i = ((y * W + x) * 4) as usize;
        [img[i + 2] as f32 / 255.0, img[i + 1] as f32 / 255.0, img[i] as f32 / 255.0, img[i + 3] as f32 / 255.0]
    }

    fn bg_px(bg: &[u32], x: u32, y: u32) -> [f32; 3] {
        let c = bg[(y * W + x) as usize];
        [((c >> 16) & 255) as f32 / 255.0, ((c >> 8) & 255) as f32 / 255.0, (c & 255) as f32 / 255.0]
    }

    /// Средний цвет области (чтобы полосы фона не мешали сравнению).
    fn avg(img: &[u8], x0: u32, y0: u32, x1: u32, y1: u32) -> [f32; 3] {
        let mut s = [0.0f32; 3];
        let mut n = 0.0;
        for y in y0..y1 {
            for x in x0..x1 {
                let p = px(img, x, y);
                s[0] += p[0];
                s[1] += p[1];
                s[2] += p[2];
                n += 1.0;
            }
        }
        [s[0] / n, s[1] / n, s[2] / n]
    }

    fn avg_bg(bg: &[u32], x0: u32, y0: u32, x1: u32, y1: u32) -> [f32; 3] {
        let mut s = [0.0f32; 3];
        let mut n = 0.0;
        for y in y0..y1 {
            for x in x0..x1 {
                let p = bg_px(bg, x, y);
                s[0] += p[0];
                s[1] += p[1];
                s[2] += p[2];
                n += 1.0;
            }
        }
        [s[0] / n, s[1] / n, s[2] / n]
    }

    fn dist(a: [f32; 3], b: [f32; 3]) -> f32 {
        ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
    }

    /// Композит кадра поверх фона (как его увидит человек) и запись PNG через WIC.
    fn save_preview(img: &[u8], bg: &[u32], path: &str) {
        let mut out = vec![0u8; img.len()];
        for i in 0..(W * H) as usize {
            let a = img[i * 4 + 3] as f32 / 255.0;
            let c = bg[i];
            let b = [(c & 255) as f32, ((c >> 8) & 255) as f32, ((c >> 16) & 255) as f32];
            for k in 0..3 {
                out[i * 4 + k] = (img[i * 4 + k] as f32 + b[k] * (1.0 - a)).round().clamp(0.0, 255.0) as u8;
            }
            out[i * 4 + 3] = 255;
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
            frame.SetSize(W, H).expect("size");
            let mut fmt: GUID = GUID_WICPixelFormat32bppBGRA;
            frame.SetPixelFormat(&mut fmt).expect("fmt");
            frame.WritePixels(H, W * 4, &out).expect("write");
            frame.Commit().expect("commit");
            enc.Commit().expect("commit");
        }
    }

    fn warp() -> (ID3D11Device, ID3D11DeviceContext) {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let mut d3d: Option<ID3D11Device> = None;
            let mut ctx: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                None::<&IDXGIAdapter>,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut d3d),
                None,
                Some(&mut ctx),
            )
            .expect("WARP");
            (d3d.expect("d3d"), ctx.expect("ctx"))
        }
    }

    /// Обои основного монитора под полосой внизу экрана: не падает; если обои есть, сохраняет превью.
    #[test]
    fn qa27_popup_capture_freshness() {
        let start = Instant::now();
        assert!(!live_backdrop_fresh(None, start));
        assert!(live_backdrop_fresh(Some(start), start));
        assert!(live_backdrop_fresh(Some(start), start + LIVE_MAX_AGE - Duration::from_millis(1)));
        assert!(!live_backdrop_fresh(Some(start), start + LIVE_MAX_AGE));
        assert!(!live_backdrop_fresh(Some(start), start + Duration::from_secs(30)));
    }

    #[test]
    fn qa27_popup_fallback_independent_of_old_image() {
        let (d3d, ctx) = warp();
        let glass = DockGlass::with_device(&d3d, W, H).expect("DockGlass");
        let p = DockParams {
            view_size: [W as f32, H as f32], panel_center: [200.0, 54.0],
            panel_half: [176.0, 32.0], radius: 22.0, dpi: 1.0,
            mouse: [-1.0, -1.0], opacity: 1.0, liquid: 1.0, ..Default::default()
        };
        let liquid = translucent_popup_params(&p, GlassStyle::Liquid);
        let frosted = translucent_popup_params(&p, GlassStyle::Frosted);
        glass.upload_backdrop(&ctx, &vec![0xffff_0000; (W * H) as usize]);
        let a = render(&glass, &d3d, &ctx, &liquid);
        let f = render(&glass, &d3d, &ctx, &frosted);
        glass.upload_backdrop(&ctx, &vec![0xff00_ffff; (W * H) as usize]);
        assert_eq!(a, render(&glass, &d3d, &ctx, &liquid), "liquid does not replay old pixels");
        assert_eq!(f, render(&glass, &d3d, &ctx, &frosted), "frosted does not replay old pixels");
        let center = px(&a, 200, 54);
        assert!((0.90..0.94).contains(&center[3]), "liquid body is gently tinted");
        assert!(px(&f, 200, 54)[3] > 0.92, "frosted body remains more matte");
        assert!(px(&a, 200, 23)[3] > center[3], "bevel denser than body");
        assert!(px(&a, 2, 2)[3] < 0.01, "no visible window rectangle");
    }

    fn qa28_luminance(rgb: [f32; 3]) -> f32 {
        let linear = |v: f32| if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) };
        0.2126 * linear(rgb[0]) + 0.7152 * linear(rgb[1]) + 0.0722 * linear(rgb[2])
    }

    fn qa28_contrast(pixel: [f32; 4], bg: [f32; 3], ink_alpha: f32) -> f32 {
        // Premultiplied DComp result, then the effective colour of white text.
        let back: [f32; 3] = std::array::from_fn(|i| (pixel[i] + bg[i] * (1.0 - pixel[3])).clamp(0.0, 1.0));
        let ink = std::array::from_fn(|i| back[i] + (1.0 - back[i]) * ink_alpha);
        (qa28_luminance(ink) + 0.05) / (qa28_luminance(back) + 0.05)
    }

    fn qa28_content_panel(dpi: f32) -> DockParams {
        DockParams {
            view_size: [W as f32, H as f32], panel_center: [200.0, 60.0],
            panel_half: [170.0, 31.0 * dpi], radius: 14.0 * dpi, dpi,
            mouse: [-1.0, -1.0], opacity: 1.0, liquid: 1.0, ..Default::default()
        }
    }

    // Reconstruct the 0.9.2 optical body in a test-only pixel shader. Only the
    // changed optical equations are replaced; the unmodified bevel/coverage
    // and synthetic input remain exactly the same.
    fn qa28_legacy_pixel_shader(d3d: &ID3D11Device) -> ID3D11PixelShader {
        let old = SRC
            .replace("    lvl += 1.7 * diffusionControl * popupGlass; // larger mip/disk, same 13 texture samples", "")
            .replace("float3 tint = lerp(float3(28.0, 28.0, 32.0), float3(19.0, 20.0, 25.0), popupLiquid * matteControl) / 255.0;",
                "float3 tint = float3(28.0, 28.0, 32.0) / 255.0;")
            .replace("sampled = lerp(sampled, tint, saturate(tintAmount));", "sampled = lerp(sampled, tint, baseTint);")
            .replace("saturate(0.12 * popupGlass + 0.35 * popupLiquid * matteControl)", "0.12 * popupGlass")
            .replace("col = lerp(sampled, tint, matte);", "col = lerp(sampled, tint, Matte);")
            .replace("float liquidBodyAlpha = lerp(0.98, 0.82, sqrt(transparencyControl));", "float liquidBodyAlpha = 0.76;");
        unsafe {
            let mut blob = None;
            let mut err = None;
            if let Err(e) = D3DCompile(old.as_ptr().cast(), old.len(), s!("qa28-legacy.hlsl"),
                None, None, s!("PSMain"), s!("ps_5_0"), D3DCOMPILE_OPTIMIZATION_LEVEL3, 0,
                &mut blob, Some(&mut err))
            {
                panic!("legacy shader {e}: {}", err.as_ref().map(|b| String::from_utf8_lossy(blob_bytes(b)).into_owned()).unwrap_or_default());
            }
            let mut shader = None;
            d3d.CreatePixelShader(blob_bytes(&blob.expect("legacy pixel bytecode")), None, Some(&mut shader))
                .expect("legacy pixel shader");
            shader.expect("legacy PS")
        }
    }


    #[test]
    fn qa28_liquid_default_text_contrast_warp() {
        let (d3d, ctx) = warp();
        let glass = DockGlass::with_device(&d3d, W, H).expect("DockGlass");
        let inputs = [
            vec![0xffff_ffff; (W * H) as usize],
            vec![0xff08_1016; (W * H) as usize],
            test_backdrop(),
        ];
        let mut legacy = DockGlass::with_device(&d3d, W, H).expect("legacy test layer");
        legacy.ps = qa28_legacy_pixel_shader(&d3d);
        legacy.upload_backdrop(&ctx, &inputs[0]);
        let p = qa28_content_panel(1.0);
        let old_fresh = DockParams { _pad: 0.0, _pad2: [0.11, 1.0], ..p };
        let old_img = render_controls(&legacy, &d3d, &ctx, &old_fresh, QA28_DEFAULT);
        assert!(qa28_contrast(px(&old_img, 200, 60), [1.0; 3], 0.65) < 4.5,
            "0.9.2 baseline must reproduce unreadable secondary text on white");
        for dpi in [1.0, 1.25, 1.5] {
            let p = qa28_content_panel(dpi);
            let fresh = DockParams { _pad: 0.0, _pad2: [0.11, 1.0], ..p };
            let fallback = translucent_popup_params(&p, GlassStyle::Liquid);
            for (scene, bg) in inputs.iter().enumerate() {
                glass.upload_backdrop(&ctx, bg);
                for (capture, params) in [(true, fresh), (false, fallback)] {
                    let img = render_controls(&glass, &d3d, &ctx, &params, QA28_DEFAULT);
                    for y in [49, 60, 71] {
                        for x in [80, 120, 200, 280, 320] {
                            let pixel = px(&img, x, y);
                            let backdrop = bg_px(bg, x, y);
                            assert!(qa28_contrast(pixel, backdrop, 0.90) >= 4.5,
                                "primary text dpi={dpi}, scene={scene}, fresh={capture}, xy={x},{y}");
                            assert!(qa28_contrast(pixel, backdrop, 0.65) >= 4.5,
                                "secondary text dpi={dpi}, scene={scene}, fresh={capture}, xy={x},{y}");
                            assert!(qa28_contrast(pixel, backdrop, 0.55) >= 3.0,
                                "controls dpi={dpi}, scene={scene}, fresh={capture}, xy={x},{y}");
                        }
                    }
                }
            }
        }
        // Optional QA artifacts use only synthetic fixtures, never the active desktop.
        if let Ok(dir) = std::env::var("AQUA_QA_GLASS_PREVIEW_DIR") {
            let dir = std::path::PathBuf::from(dir);
            std::fs::create_dir_all(&dir).expect("synthetic QA preview directory");
            let bg = &inputs[2];
            glass.upload_backdrop(&ctx, bg);
            let p = qa28_content_panel(1.25);
            let sampled = DockParams { _pad: 0.0, _pad2: [0.11, 1.0], ..p };
            let fallback = translucent_popup_params(&p, GlassStyle::Liquid);
            legacy.upload_backdrop(&ctx, bg);
            for (name, params) in [("qa28_sampled_before_092.png", sampled), ("qa28_fallback_before_092.png", fallback)] {
                let image = render_controls(&legacy, &d3d, &ctx, &params, QA28_DEFAULT);
                save_preview(&image, bg, &dir.join(name).to_string_lossy());
            }
            for (name, controls, params) in [
                ("qa28_sampled_min_matte.png", [0.0, 1.0, 0.0, 0.0], sampled),
                ("qa28_sampled_after_093.png", QA28_DEFAULT, sampled),
                ("qa28_fallback_max_transparency.png", [0.0, 1.0, 0.0, 0.0], fallback),
                ("qa28_fallback_after_093.png", QA28_DEFAULT, fallback),
            ] {
                let image = render_controls(&glass, &d3d, &ctx, &params, controls);
                save_preview(&image, bg, &dir.join(name).to_string_lossy());
            }
        }
    }

    #[test]
    fn qa28_liquid_three_independent_controls_warp() {
        let (d3d, ctx) = warp();
        let glass = DockGlass::with_device(&d3d, W, H).expect("DockGlass");
        let p = qa28_content_panel(1.0);
        let fresh = DockParams { _pad: 0.0, _pad2: [0.11, 1.0], ..p };
        let fallback = translucent_popup_params(&p, GlassStyle::Liquid);
        glass.upload_backdrop(&ctx, &test_backdrop());
        let r = |params: &DockParams, controls: [f32; 4]| render_controls(&glass, &d3d, &ctx, params, controls);
        let less_matte = px(&r(&fallback, [0.0, 0.15, 0.6, 0.0]), 200, 60);
        let more_matte = px(&r(&fallback, [1.0, 0.15, 0.6, 0.0]), 200, 60);
        assert!(qa28_luminance([more_matte[0], more_matte[1], more_matte[2]]) <
                qa28_luminance([less_matte[0], less_matte[1], less_matte[2]]));
        assert_eq!(more_matte[3], less_matte[3], "matte does not modify opacity");
        let opaque = px(&r(&fallback, [0.65, 0.0, 0.6, 0.0]), 200, 60);
        let transparent = px(&r(&fallback, [0.65, 1.0, 0.6, 0.0]), 200, 60);
        assert!(opaque[3] > transparent[3] + 0.12 && transparent[3] >= 0.81);
        assert_ne!(r(&fresh, [0.65, 0.0, 0.6, 0.0]), r(&fresh, [0.65, 1.0, 0.6, 0.0]));
        assert_ne!(r(&fresh, [0.65, 0.15, 0.0, 0.0]), r(&fresh, [0.65, 0.15, 1.0, 0.0]),
            "blur must change a fresh sampled field");
        assert_eq!(r(&fallback, [0.65, 0.15, 0.0, 0.0]), r(&fallback, [0.65, 0.15, 1.0, 0.0]),
            "without capture, blur is deliberately unavailable");
        for style in [GlassStyle::Plain, GlassStyle::Frosted] {
            let params = translucent_popup_params(&p, style);
            assert_eq!(r(&params, [0.0, 0.0, 0.0, 0.0]), r(&params, [1.0, 1.0, 1.0, 0.0]));
        }
        assert_eq!(r(&p, [0.0, 0.0, 0.0, 0.0]), r(&p, [1.0, 1.0, 1.0, 0.0]),
            "dock stays independent of popup controls");
    }


    #[test]
    fn dock_wallpaper_smoke() {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTOPRIMARY};
        let (d3d, ctx) = warp();
        let glass = DockGlass::with_device(&d3d, W, H).expect("DockGlass");
        let mon = unsafe {
            let hm = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            let _ = GetMonitorInfoW(hm, &mut mi);
            mi.rcMonitor
        };
        let cx = (mon.left + mon.right) / 2;
        let win = RECT { left: cx - W as i32 / 2, top: mon.bottom - H as i32, right: cx + W as i32 / 2, bottom: mon.bottom };
        let t = Instant::now();
        let ok = glass.wallpaper_to(&ctx, mon, win);
        let first = t.elapsed();
        let t = Instant::now();
        let ok2 = glass.wallpaper_to(&ctx, mon, win);
        let second = t.elapsed();
        assert_eq!(ok, ok2);
        println!("обои: {ok}, первая загрузка {first:?}, из кэша {second:?}");
        if ok {
            let p = DockParams {
                view_size: [W as f32, H as f32],
                panel_center: [200.0, 54.0],
                panel_half: [176.0, 32.0],
                radius: 22.0,
                dpi: 1.0,
                mouse: [-1.0, -1.0],
                opacity: 1.0,
                ..Default::default()
            };
            let img = render(&glass, &d3d, &ctx, &DockParams { liquid: 0.0, ..p });
            assert!(px(&img, 200, 54)[3] > 0.97);
        }
    }

    #[test]
    fn dock_render_warp() {
        {
            let (d3d, ctx) = warp();
            let glass = DockGlass::with_device(&d3d, W, H).expect("DockGlass");
            let bg = test_backdrop();
            glass.upload_backdrop(&ctx, &bg);

            let base = DockParams {
                view_size: [W as f32, H as f32],
                panel_center: [200.0, 54.0],
                panel_half: [176.0, 32.0],
                radius: 22.0,
                dpi: 1.0,
                mouse: [-1.0, -1.0],
                opacity: 1.0,
                ..Default::default()
            };
            let matte = render(&glass, &d3d, &ctx, &DockParams { liquid: 0.0, ..base });
            let liquid = render(&glass, &d3d, &ctx, &DockParams { liquid: 1.0, mouse: [120.0, 40.0], ..base });

            let dir = env!("CARGO_MANIFEST_DIR");
            save_preview(&matte, &bg, &format!("{dir}\\preview_matte.png"));
            save_preview(&liquid, &bg, &format!("{dir}\\preview_liquid.png"));

            for img in [&matte, &liquid] {
                // внутри панели непрозрачно
                assert!(px(img, 200, 54)[3] > 0.97, "alpha в центре {}", px(img, 200, 54)[3]);
                assert!(px(img, 40, 40)[3] > 0.97);
                // под нижним краем (низ панели y=86) есть тень, и она тёмная
                let sh = px(img, 200, 92);
                assert!(sh[3] > 0.05 && sh[3] < 0.5, "тень alpha {}", sh[3]);
                assert!(sh[0] < 0.02 && sh[1] < 0.02 && sh[2] < 0.02, "тень должна быть чёрной");
                // далеко снаружи пусто
                assert!(px(img, 2, 2)[3] < 0.01, "угол окна должен быть прозрачным");
                assert!(px(img, 200, 118)[3] < 0.02, "тень не должна доходить до низа окна");
            }
            // в центре жидкое стекло ближе к фону, чем матовое
            let bgc = avg_bg(&bg, 180, 44, 220, 64);
            let dm = dist(avg(&matte, 180, 44, 220, 64), bgc);
            let dl = dist(avg(&liquid, 180, 44, 220, 64), bgc);
            assert!(dl < dm, "liquid {dl} должно быть ближе к фону, чем matte {dm}");
            // и по деталям: жидкое повторяет полосы, матовое их размывает
            let var = |img: &[u8]| {
                let mut v = 0.0;
                for x in 150..250 {
                    let a = px(img, x, 54);
                    let b = px(img, x + 1, 54);
                    v += (a[0] - b[0]).abs() + (a[1] - b[1]).abs() + (a[2] - b[2]).abs();
                }
                v
            };
            assert!(var(&liquid) > var(&matte) * 1.5, "liquid {} matte {}", var(&liquid), var(&matte));
        }
    }
}
