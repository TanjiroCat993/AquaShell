//! Рисование джинна: картинка окна (genie_capture.rs) на мелкой сетке D3D11, поверхность DirectComposition
//! на окне-приёмнике genie.rs.
//!
//! Сетка: строки по высоте окна (96..160), у каждой строки края по кривой джинна. Внутри строки картинка
//! растягивается линейно, поэтому на строку хватает вершин по краям; сверху, снизу и по бокам добавлена
//! растушёвка в 1 px (вершины с нулевой прозрачностью): края гладкие без MSAA. Тень: та же сетка шире,
//! чёрная, с растушёвкой 16 px. Выборка анизотропная по мип-уровням: сжатое в горло окно не мерцает.
//!
//! Память: шейдеры и состояния живут всё время (килобайты), а swapchain, его буфер вершин и текстуры окон
//! есть только пока идёт анимация, по размеру области анимации (окно, значок, тень), не во весь экран.

use std::sync::OnceLock;

use windows::core::{s, Interface, Result, PCSTR};
use windows::Win32::Foundation::{E_FAIL, E_POINTER, HWND, RECT};
use windows::Win32::Graphics::Direct3D::Fxc::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;

/// Строка сетки: экранная высота, края, доля высоты окна (координата v картинки) и прозрачность.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Row {
    pub y: f32,
    pub l: f32,
    pub r: f32,
    pub v: f32,
    pub a: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Vtx {
    pub x: f32,
    pub y: f32,
    pub u: f32,
    pub v: f32,
    pub a: f32,
}

/// Треугольники сетки по строкам (список, по 18 вершин на пару строк). uv: часть текстуры (u0, v0, u1, v1),
/// fringe: ширина растушёвки, (dx, dy): сдвиг (тень), k: общий множитель прозрачности.
pub fn build_mesh(rows: &[Row], uv: [f32; 4], fringe: f32, dx: f32, dy: f32, k: f32, out: &mut Vec<Vtx>) {
    if rows.len() < 2 {
        return;
    }
    let f = fringe.max(0.0);
    let vmap = |v: f32| uv[1] + (uv[3] - uv[1]) * v;
    // сетка: ряд растушёвки сверху, строки, ряд растушёвки снизу; в каждом ряду 4 вершины
    let mut grid: Vec<[Vtx; 4]> = Vec::with_capacity(rows.len() + 2);
    let line = |r: &Row, y: f32, a: f32| -> [Vtx; 4] {
        let v = vmap(r.v);
        let (l, rr) = (r.l, r.r);
        [
            Vtx { x: l - f + dx, y: y + dy, u: uv[0], v, a: 0.0 },
            Vtx { x: l + dx, y: y + dy, u: uv[0], v, a: a * k },
            Vtx { x: rr + dx, y: y + dy, u: uv[2], v, a: a * k },
            Vtx { x: rr + f + dx, y: y + dy, u: uv[2], v, a: 0.0 },
        ]
    };
    let first = rows[0];
    let last = rows[rows.len() - 1];
    if f > 0.0 {
        grid.push(line(&first, first.y - f, 0.0));
    }
    for r in rows {
        grid.push(line(r, r.y, r.a));
    }
    if f > 0.0 {
        grid.push(line(&last, last.y + f, 0.0));
    }
    out.reserve((grid.len() - 1) * 18);
    for w in grid.windows(2) {
        let (a, b) = (&w[0], &w[1]);
        for c in 0..3 {
            if a[c].a == 0.0 && a[c + 1].a == 0.0 && b[c].a == 0.0 && b[c + 1].a == 0.0 {
                continue;
            }
            out.extend_from_slice(&[a[c], a[c + 1], b[c + 1], a[c], b[c + 1], b[c]]);
        }
    }
}

/// Прямоугольники (полосы миниатюр в запасном пути) сплошным цветом: подложка под миниатюрами.
pub fn rect_quads(rects: &[(RECT, f32)], out: &mut Vec<Vtx>) {
    for (r, a) in rects {
        let (l, t, rr, b) = (r.left as f32, r.top as f32, r.right as f32, r.bottom as f32);
        let v = |x: f32, y: f32| Vtx { x, y, u: 0.0, v: 0.0, a: *a };
        out.extend_from_slice(&[v(l, t), v(rr, t), v(rr, b), v(l, t), v(rr, b), v(l, b)]);
    }
}

// ---------------- шейдеры ----------------

const SRC: &str = r#"
cbuffer C : register(b0) {
    float2 scr; float2 org; float2 srcpx; float radius; float mode; float4 uvr; float4 back;
};
Texture2D T : register(t0);
SamplerState S : register(s0);
struct VI { float2 p : POSITION; float2 uv : TEXCOORD0; float a : COLOR0; };
struct VO { float4 p : SV_Position; float2 uv : TEXCOORD0; float a : COLOR0; };
VO vs_main(VI i) {
    VO o;
    float2 q = i.p - org;
    o.p = float4(q.x / scr.x * 2.0 - 1.0, 1.0 - q.y / scr.y * 2.0, 0.0, 1.0);
    o.uv = i.uv;
    o.a = i.a;
    return o;
}
float4 ps_main(VO i) : SV_Target {
    if (mode > 1.5) return back * i.a;
    if (mode > 0.5) return float4(0.0, 0.0, 0.0, i.a);
    float2 crop = max(uvr.zw - uvr.xy, 1e-6);
    float2 halfTexel = 0.5 * crop / max(srcpx, 1.0);
    float2 uv = clamp(i.uv, uvr.xy + halfTexel, uvr.zw - halfTexel);
    // Производные берём до ограничения UV, иначе вдоль края теряются мип-уровни.
    float4 c = T.SampleGrad(S, uv, ddx(i.uv), ddy(i.uv));
    c = c + back * (1.0 - c.a);
    float m = 1.0;
    if (radius > 0.0) {
        float2 q = (i.uv - uvr.xy) / crop * srcpx;
        float2 d = max(radius - min(q, srcpx - q), 0.0);
        float dist = length(d);
        float pixel = max(fwidth(dist), 1.0);
        m = saturate(0.5 + (radius - dist) / pixel);
    }
    return c * (m * i.a);
}
"#;

pub const MODE_TEX: f32 = 0.0;
pub const MODE_SHADOW: f32 = 1.0;
pub const MODE_SOLID: f32 = 2.0;

fn compile(entry: PCSTR, target: PCSTR) -> std::result::Result<Vec<u8>, String> {
    unsafe {
        let mut code: Option<ID3DBlob> = None;
        let mut err: Option<ID3DBlob> = None;
        let r = D3DCompile(SRC.as_ptr() as *const _, SRC.len(), s!("genie.hlsl"), None, None, entry, target, D3DCOMPILE_OPTIMIZATION_LEVEL1, 0, &mut code, Some(&mut err));
        if r.is_err() {
            let msg = err.map(|e| String::from_utf8_lossy(std::slice::from_raw_parts(e.GetBufferPointer() as *const u8, e.GetBufferSize())).into_owned()).unwrap_or_default();
            return Err(format!("{r:?} {msg}"));
        }
        let c = code.ok_or("пустой байткод")?;
        Ok(std::slice::from_raw_parts(c.GetBufferPointer() as *const u8, c.GetBufferSize()).to_vec())
    }
}

static BYTECODE: OnceLock<std::result::Result<(Vec<u8>, Vec<u8>), String>> = OnceLock::new();

fn bytecode() -> Result<&'static (Vec<u8>, Vec<u8>)> {
    BYTECODE
        .get_or_init(|| Ok((compile(s!("vs_main"), s!("vs_4_0"))?, compile(s!("ps_main"), s!("ps_4_0"))?)))
        .as_ref()
        .map_err(|m| {
            crate::log(&format!("джинн: шейдер не собрался: {m}"));
            windows::core::Error::from(E_FAIL)
        })
}

/// Собрать шейдеры заранее в фоне (первая анимация не ждёт компилятор).
pub fn prewarm() {
    let _ = std::thread::Builder::new().name("genie-shaders".into()).spawn(|| {
        let _ = bytecode();
    });
}

fn missing() -> windows::core::Error {
    windows::core::Error::from(E_POINTER)
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Cb {
    scr: [f32; 2],
    org: [f32; 2],
    srcpx: [f32; 2],
    radius: f32,
    mode: f32,
    uvr: [f32; 4],
    back: [f32; 4],
}

/// Один вызов отрисовки: диапазон вершин и параметры.
#[derive(Clone)]
pub struct Cmd {
    pub srv: Option<ID3D11ShaderResourceView>,
    pub first: u32,
    pub count: u32,
    pub mode: f32,
    pub uvr: [f32; 4],
    pub srcpx: [f32; 2],
    pub radius: f32,
    /// цвет подложки (premultiplied); у тени и сплошного цвета: сам цвет
    pub back: [f32; 4],
}

/// Конвейер: шейдеры, состояния, буфер констант; буфер вершин растёт по нужде и отпускается в покое.
pub struct Pipe {
    pub d3d: ID3D11Device,
    pub ctx: ID3D11DeviceContext,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    layout: ID3D11InputLayout,
    sampler: ID3D11SamplerState,
    blend: ID3D11BlendState,
    raster: ID3D11RasterizerState,
    cb: ID3D11Buffer,
    vb: Option<(ID3D11Buffer, usize)>,
}

impl Pipe {
    pub fn new(d3d: ID3D11Device, ctx: ID3D11DeviceContext) -> Result<Pipe> {
        unsafe {
            let (vsb, psb) = bytecode()?;
            let mut vs = None;
            d3d.CreateVertexShader(vsb, None, Some(&mut vs))?;
            let mut ps = None;
            d3d.CreatePixelShader(psb, None, Some(&mut ps))?;
            let el = [
                D3D11_INPUT_ELEMENT_DESC { SemanticName: s!("POSITION"), SemanticIndex: 0, Format: DXGI_FORMAT_R32G32_FLOAT, InputSlot: 0, AlignedByteOffset: 0, InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA, InstanceDataStepRate: 0 },
                D3D11_INPUT_ELEMENT_DESC { SemanticName: s!("TEXCOORD"), SemanticIndex: 0, Format: DXGI_FORMAT_R32G32_FLOAT, InputSlot: 0, AlignedByteOffset: 8, InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA, InstanceDataStepRate: 0 },
                D3D11_INPUT_ELEMENT_DESC { SemanticName: s!("COLOR"), SemanticIndex: 0, Format: DXGI_FORMAT_R32_FLOAT, InputSlot: 0, AlignedByteOffset: 16, InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA, InstanceDataStepRate: 0 },
            ];
            let mut layout = None;
            d3d.CreateInputLayout(&el, vsb, Some(&mut layout))?;
            let sd = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_ANISOTROPIC,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                // Линейная фильтрация с мип-уровнями вдоль узких участков сетки.
                MaxAnisotropy: 16,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            let mut sampler = None;
            d3d.CreateSamplerState(&sd, Some(&mut sampler))?;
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
            let rd = D3D11_RASTERIZER_DESC { FillMode: D3D11_FILL_SOLID, CullMode: D3D11_CULL_NONE, DepthClipEnable: true.into(), ..Default::default() };
            let mut raster = None;
            d3d.CreateRasterizerState(&rd, Some(&mut raster))?;
            let cbd = D3D11_BUFFER_DESC { ByteWidth: std::mem::size_of::<Cb>() as u32, Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32, ..Default::default() };
            let mut cb = None;
            d3d.CreateBuffer(&cbd, None, Some(&mut cb))?;
            Ok(Pipe {
                d3d,
                ctx,
                vs: vs.ok_or_else(missing)?,
                ps: ps.ok_or_else(missing)?,
                layout: layout.ok_or_else(missing)?,
                sampler: sampler.ok_or_else(missing)?,
                blend: blend.ok_or_else(missing)?,
                raster: raster.ok_or_else(missing)?,
                cb: cb.ok_or_else(missing)?,
                vb: None,
            })
        }
    }

    fn ensure_vb(&mut self, n: usize) -> Result<ID3D11Buffer> {
        if let Some((b, cap)) = &self.vb {
            if *cap >= n {
                return Ok(b.clone());
            }
        }
        let cap = n.next_power_of_two().max(4096);
        let bd = D3D11_BUFFER_DESC {
            ByteWidth: (cap * std::mem::size_of::<Vtx>()) as u32,
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            ..Default::default()
        };
        let mut b = None;
        unsafe { self.d3d.CreateBuffer(&bd, None, Some(&mut b))? };
        let b = b.ok_or_else(missing)?;
        self.vb = Some((b.clone(), cap));
        Ok(b)
    }

    /// Буфер вершин отпустить (покой).
    pub fn release(&mut self) {
        self.vb = None;
    }

    /// Очистить цель и нарисовать вызовы. org: экранная точка левого верхнего угла цели.
    pub fn render(&mut self, rtv: &ID3D11RenderTargetView, w: u32, h: u32, org: (f32, f32), verts: &[Vtx], cmds: &[Cmd]) -> Result<()> {
        unsafe {
            self.ctx.ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 0.0]);
            if verts.is_empty() || cmds.is_empty() {
                return Ok(());
            }
            let vb = self.ensure_vb(verts.len())?;
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(&vb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m))?;
            std::ptr::copy_nonoverlapping(verts.as_ptr(), m.pData as *mut Vtx, verts.len());
            self.ctx.Unmap(&vb, 0);
            let ctx = &self.ctx;
            ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            ctx.OMSetBlendState(&self.blend, None, 0xffff_ffff);
            ctx.RSSetState(&self.raster);
            let vp = D3D11_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: w as f32, Height: h as f32, MinDepth: 0.0, MaxDepth: 1.0 };
            ctx.RSSetViewports(Some(&[vp]));
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.IASetInputLayout(&self.layout);
            let stride = std::mem::size_of::<Vtx>() as u32;
            let offset = 0u32;
            let vbs = [Some(vb)];
            ctx.IASetVertexBuffers(0, 1, Some(vbs.as_ptr()), Some(&stride), Some(&offset));
            ctx.VSSetShader(&self.vs, None);
            ctx.PSSetShader(&self.ps, None);
            ctx.VSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            ctx.PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            for c in cmds {
                if c.count == 0 {
                    continue;
                }
                let cb = Cb { scr: [w as f32, h as f32], org: [org.0, org.1], srcpx: c.srcpx, radius: c.radius, mode: c.mode, uvr: c.uvr, back: c.back };
                ctx.UpdateSubresource(&self.cb, 0, None, &cb as *const Cb as *const _, 0, 0);
                ctx.PSSetShaderResources(0, Some(&[c.srv.clone()]));
                ctx.Draw(c.count, c.first);
            }
            // отвязать всё своё: доки и меню рисуют на том же контексте
            ctx.PSSetShaderResources(0, Some(&[None]));
            ctx.IASetVertexBuffers(0, 1, Some([None].as_ptr()), Some(&stride), Some(&offset));
            ctx.IASetInputLayout(None);
            ctx.RSSetState(None);
            ctx.OMSetRenderTargets(None, None);
        }
        Ok(())
    }
}

/// Поверхность DirectComposition на окне-приёмнике: визуал создаётся один раз, swapchain только на время
/// анимаций и по размеру их области (сдвиг визуала = левый верхний угол области).
pub struct Surface {
    dcomp: IDCompositionDevice,
    _target: IDCompositionTarget,
    visual: IDCompositionVisual,
    swap: Option<(IDXGISwapChain1, ID3D11RenderTargetView, RECT)>,
}

impl Surface {
    pub fn new(hwnd: HWND, d3d: &ID3D11Device) -> Result<Surface> {
        unsafe {
            let dxgi: IDXGIDevice = d3d.cast()?;
            let dcomp: IDCompositionDevice = DCompositionCreateDevice(&dxgi)?;
            let target = dcomp.CreateTargetForHwnd(hwnd, true)?;
            let visual = dcomp.CreateVisual()?;
            target.SetRoot(&visual)?;
            dcomp.Commit()?;
            Ok(Surface { dcomp, _target: target, visual, swap: None })
        }
    }

    /// Поверхность, покрывающая area (координаты окна-приёмника). Старая подходит: та же.
    pub fn ensure(&mut self, d3d: &ID3D11Device, area: RECT) -> Result<(ID3D11RenderTargetView, RECT)> {
        if let Some((_, rtv, r)) = &self.swap {
            if r.left <= area.left && r.top <= area.top && r.right >= area.right && r.bottom >= area.bottom {
                return Ok((rtv.clone(), *r));
            }
        }
        // новая область: объединение со старой (несколько анимаций сразу), чтобы не пересоздавать каждый кадр
        let a = match &self.swap {
            Some((_, _, r)) => RECT { left: r.left.min(area.left), top: r.top.min(area.top), right: r.right.max(area.right), bottom: r.bottom.max(area.bottom) },
            None => area,
        };
        let (w, h) = ((a.right - a.left).max(1) as u32, (a.bottom - a.top).max(1) as u32);
        self.swap = None;
        unsafe {
            let dxgi: IDXGIDevice = d3d.cast()?;
            let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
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
            // во flip-модели буфер 0 всегда текущий задний
            let back: ID3D11Texture2D = swap.GetBuffer(0)?;
            let mut rtv = None;
            d3d.CreateRenderTargetView(&back, None, Some(&mut rtv))?;
            let rtv = rtv.ok_or_else(missing)?;
            self.visual.SetContent(&swap)?;
            self.visual.SetOffsetX2(a.left as f32)?;
            self.visual.SetOffsetY2(a.top as f32)?;
            self.dcomp.Commit()?;
            self.swap = Some((swap, rtv.clone(), a));
            Ok((rtv, a))
        }
    }

    pub fn present(&self) -> Result<()> {
        let (s, _, _) = self.swap.as_ref().ok_or_else(missing)?;
        unsafe { s.Present(0, DXGI_PRESENT(0)).ok() }
    }

    #[cfg(test)]
    pub fn has_swap(&self) -> bool {
        self.swap.is_some()
    }

    /// Покой: swapchain отпустить (ноль видеопамяти), визуал пустой.
    pub fn release(&mut self) {
        if self.swap.take().is_some() {
            unsafe {
                let _ = self.visual.SetContent(None::<&windows::core::IUnknown>);
                let _ = self.dcomp.Commit();
            }
        }
    }
}
