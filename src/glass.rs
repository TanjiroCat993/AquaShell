//! Проход стекла: полноэкранный треугольник + шейдер glass.hlsl. Фон под окном лежит в текстуре
//! `backdrop` (с mip-уровнями для размытия). Шейдер компилируется при запуске из d3dcompiler_47.dll,
//! которая есть в любой Windows 10/11: Windows SDK не нужен.

use windows::core::{s, Result, PCSTR};
use windows::Win32::Graphics::Direct3D::Fxc::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use crate::gfx::Gfx;

const SRC: &str = include_str!("glass.hlsl");

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Params {
    pub view_size: [f32; 2],
    pub shape_center: [f32; 2],
    pub shape_half: [f32; 2],
    pub radius: f32,
    pub glass: f32,
    pub time: f32,
    pub dpi: f32,
    pub shadow: f32,
    pub sweep: f32,
    pub tint: [f32; 4],
    pub mouse: [f32; 2],
    pub hover: f32,
    pub shoulder: f32,
}

pub struct Glass {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    cb: ID3D11Buffer,
    sampler: ID3D11SamplerState,
    blend: ID3D11BlendState,
    pub backdrop: ID3D11Texture2D,
    backdrop_srv: ID3D11ShaderResourceView,
    pub w: u32,
    pub h: u32,
}

fn compile(entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
    unsafe {
        let mut code: Option<ID3DBlob> = None;
        let mut err: Option<ID3DBlob> = None;
        let r = D3DCompile(
            SRC.as_ptr() as *const _,
            SRC.len(),
            s!("glass.hlsl"),
            None,
            None,
            entry,
            target,
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut err),
        );
        if let Err(e) = r {
            if let Some(err) = err {
                let msg = std::slice::from_raw_parts(err.GetBufferPointer() as *const u8, err.GetBufferSize());
                crate::log(&format!("шейдер не собрался: {}", String::from_utf8_lossy(msg)));
            }
            return Err(e);
        }
        Ok(code.unwrap())
    }
}

fn blob_bytes(b: &ID3DBlob) -> &[u8] {
    unsafe { std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()) }
}

impl Glass {
    pub fn new(g: &Gfx) -> Result<Glass> {
        unsafe {
            let vsb = compile(s!("VSMain"), s!("vs_5_0"))?;
            let psb = compile(s!("PSMain"), s!("ps_5_0"))?;
            let mut vs = None;
            g.d3d.CreateVertexShader(blob_bytes(&vsb), None, Some(&mut vs))?;
            let mut ps = None;
            g.d3d.CreatePixelShader(blob_bytes(&psb), None, Some(&mut ps))?;

            let cbd = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<Params>() as u32,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            let mut cb = None;
            g.d3d.CreateBuffer(&cbd, None, Some(&mut cb))?;

            let sd = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            let mut sampler = None;
            g.d3d.CreateSamplerState(&sd, Some(&mut sampler))?;

            // Шейдер выдаёт premultiplied: пишем как есть (задний буфер очищен в ноль)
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
            g.d3d.CreateBlendState(&bd, Some(&mut blend))?;

            let (backdrop, backdrop_srv) = make_backdrop(g, g.w, g.h)?;
            Ok(Glass {
                vs: vs.unwrap(),
                ps: ps.unwrap(),
                cb: cb.unwrap(),
                sampler: sampler.unwrap(),
                blend: blend.unwrap(),
                backdrop,
                backdrop_srv,
                w: g.w,
                h: g.h,
            })
        }
    }

    /// Заливает фон ровным цветом (когда захвата нет: режим «видно на скринах»).
    pub fn fill_backdrop(&self, g: &Gfx, rgba: [f32; 4]) {
        unsafe {
            let mut rtv = None;
            if g.d3d.CreateRenderTargetView(&self.backdrop, None, Some(&mut rtv)).is_ok() {
                if let Some(rtv) = rtv {
                    g.ctx.ClearRenderTargetView(&rtv, &rgba);
                    g.ctx.GenerateMips(&self.backdrop_srv);
                }
            }
        }
    }

    /// После копирования свежего кадра в backdrop: пересчитать mip-уровни для размытия.
    pub fn backdrop_updated(&self, g: &Gfx) {
        unsafe { g.ctx.GenerateMips(&self.backdrop_srv) }
    }

    pub fn draw(&self, g: &Gfx, p: &Params) {
        unsafe {
            let ctx = &g.ctx;
            ctx.UpdateSubresource(&self.cb, 0, None, p as *const Params as *const _, 0, 0);
            ctx.OMSetRenderTargets(Some(&[Some(g.rtv.clone())]), None);
            ctx.OMSetBlendState(&self.blend, None, 0xffff_ffff);
            let vp = D3D11_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: g.w as f32, Height: g.h as f32, MinDepth: 0.0, MaxDepth: 1.0 };
            ctx.RSSetViewports(Some(&[vp]));
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.IASetInputLayout(None);
            ctx.VSSetShader(&self.vs, None);
            ctx.PSSetShader(&self.ps, None);
            ctx.PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            ctx.PSSetShaderResources(0, Some(&[Some(self.backdrop_srv.clone())]));
            ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            ctx.Draw(3, 0);
            // отвязать, чтобы D2D и копирование кадра не ругались на занятые ресурсы
            ctx.PSSetShaderResources(0, Some(&[None]));
            ctx.OMSetRenderTargets(None, None);
        }
    }
}

fn make_backdrop(g: &Gfx, w: u32, h: u32) -> Result<(ID3D11Texture2D, ID3D11ShaderResourceView)> {
    unsafe {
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
        g.d3d.CreateTexture2D(&td, None, Some(&mut tex))?;
        let tex = tex.unwrap();
        let mut srv = None;
        g.d3d.CreateShaderResourceView(&tex, None, Some(&mut srv))?;
        Ok((tex, srv.unwrap()))
    }
}
