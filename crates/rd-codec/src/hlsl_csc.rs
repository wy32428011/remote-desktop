use anyhow::{anyhow, Context, Result};
use std::ffi::CString;
use windows::core::{Interface, PCSTR};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader, ID3D11RenderTargetView,
    ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_BUFFER_DESC, D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_FILTER_MIN_MAG_MIP_POINT,
    D3D11_RENDER_TARGET_VIEW_DESC, D3D11_RTV_DIMENSION_TEXTURE2D, D3D11_SAMPLER_DESC,
    D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_IMMUTABLE, D3D11_VIEWPORT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_NV12, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_SAMPLE_DESC,
};

const VS_FULLSCREEN: &str = r#"
struct VSOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};
VSOut main(uint id : SV_VertexID) {
    VSOut o;
    float2 uv = float2((id << 1) & 2, id & 2);
    o.uv = uv;
    o.pos = float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    return o;
}
"#;

const PS_BT709_Y: &str = r#"
Texture2D srcTex : register(t0);
SamplerState smp : register(s0);
cbuffer Params : register(b0) {
    float2 invSrcSize;
    float2 srcSize;
    float  fullRange;
    float  useBicubic;
    float2 _pad;
};
float main(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
    float3 rgb = srcTex.Sample(smp, uv).rgb;
    float y_full = dot(rgb, float3(0.2126, 0.7152, 0.0722));
    if (fullRange > 0.5) {
        return saturate(y_full);
    }
    return saturate((16.0 / 255.0) + y_full * (219.0 / 255.0));
}
"#;

/// Sharp 5-tap Catmull-Rom bicubic luma downscaler/resampler for crisp 1px desktop/IDE fonts
/// whenever capture resolution differs from encode resolution.
const PS_BT709_Y_BICUBIC: &str = r#"
Texture2D srcTex : register(t0);
SamplerState smp : register(s0);
cbuffer Params : register(b0) {
    float2 invSrcSize;
    float2 srcSize;
    float  fullRange;
    float  useBicubic;
    float2 _pad;
};
float3 sampleCatmullRom5(float2 uv) {
    float2 samplePos = uv * srcSize;
    float2 texPos1 = floor(samplePos - 0.5) + 0.5;
    float2 f = samplePos - texPos1;
    float2 f2 = f * f;
    float2 f3 = f2 * f;

    float2 w0 = f2 - 0.5 * (f3 + f);
    float2 w1 = 1.5 * f3 - 2.5 * f2 + 1.0;
    float2 w3 = 0.5 * (f3 - f2);
    float2 w2 = 1.0 - w0 - w1 - w3;

    float2 w12 = w1 + w2;
    float2 offset12 = w2 / max(w12, float2(1e-5, 1e-5));

    float2 minUv = invSrcSize * 0.5;
    float2 maxUv = 1.0 - minUv;
    float2 texPos0  = clamp((texPos1 - 1.0) * invSrcSize, minUv, maxUv);
    float2 texPos3  = clamp((texPos1 + 2.0) * invSrcSize, minUv, maxUv);
    float2 texPos12 = clamp((texPos1 + offset12) * invSrcSize, minUv, maxUv);

    float wTop = w12.x * w0.y;
    float wLft = w0.x  * w12.y;
    float wCtr = w12.x * w12.y;
    float wRgt = w3.x  * w12.y;
    float wBot = w12.x * w3.y;

    float3 acc = 0.0;
    acc += srcTex.Sample(smp, float2(texPos12.x, texPos0.y)).rgb  * wTop;
    acc += srcTex.Sample(smp, float2(texPos0.x,  texPos12.y)).rgb * wLft;
    acc += srcTex.Sample(smp, float2(texPos12.x, texPos12.y)).rgb * wCtr;
    acc += srcTex.Sample(smp, float2(texPos3.x,  texPos12.y)).rgb * wRgt;
    acc += srcTex.Sample(smp, float2(texPos12.x, texPos3.y)).rgb  * wBot;

    float wSum = wTop + wLft + wCtr + wRgt + wBot;
    return saturate(acc / max(wSum, 1e-5));
}
float main(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
    float3 rgb = sampleCatmullRom5(uv);
    float y_full = dot(rgb, float3(0.2126, 0.7152, 0.0722));
    if (fullRange > 0.5) {
        return saturate(y_full);
    }
    return saturate((16.0 / 255.0) + y_full * (219.0 / 255.0));
}
"#;

const PS_BT709_UV: &str = r#"
Texture2D srcTex : register(t0);
SamplerState smp : register(s0);
cbuffer Params : register(b0) {
    float2 invSrcSize;
    float2 srcSize;
    float  fullRange;
    float  useBicubic;
    float2 _pad;
};
float2 main(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
    float2 halfPx = invSrcSize * 0.5;
    float3 c0 = srcTex.Sample(smp, uv + float2(-halfPx.x, -halfPx.y)).rgb;
    float3 c1 = srcTex.Sample(smp, uv + float2( halfPx.x, -halfPx.y)).rgb;
    float3 c2 = srcTex.Sample(smp, uv + float2(-halfPx.x,  halfPx.y)).rgb;
    float3 c3 = srcTex.Sample(smp, uv + float2( halfPx.x,  halfPx.y)).rgb;
    float3 rgb = (c0 + c1 + c2 + c3) * 0.25;

    float u_full = dot(rgb, float3(-0.114572, -0.385428,  0.500000));
    float v_full = dot(rgb, float3( 0.500000, -0.454153, -0.045847));
    if (fullRange > 0.5) {
        return saturate(float2(0.5 + u_full, 0.5 + v_full));
    }
    float scale = 224.0 / 255.0;
    float bias  = 128.0 / 255.0;
    return saturate(float2(bias + u_full * scale, bias + v_full * scale));
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct CscCbParams {
    inv_src_w: f32,
    inv_src_h: f32,
    src_w: f32,
    src_h: f32,
    full_range: f32,
    use_bicubic: f32,
    _pad0: f32,
    _pad1: f32,
}

fn compile_hlsl(source: &str, entry: &str, target: &str) -> Result<Vec<u8>> {
    let mut blob = None;
    let mut err_blob = None;
    let entry_c = CString::new(entry)?;
    let target_c = CString::new(target)?;
    let res = unsafe {
        D3DCompile(
            source.as_ptr() as _,
            source.len(),
            None,
            None,
            None,
            PCSTR(entry_c.as_ptr() as _),
            PCSTR(target_c.as_ptr() as _),
            0,
            0,
            &mut blob,
            Some(&mut err_blob),
        )
    };
    if let Err(e) = res {
        let msg = err_blob
            .map(|b| unsafe {
                let s = std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize());
                String::from_utf8_lossy(s).into_owned()
            })
            .unwrap_or_default();
        return Err(anyhow!("HLSL compile ({entry}/{target}) failed: {e} {msg}"));
    }
    let blob = blob.ok_or_else(|| anyhow!("D3DCompile returned null bytecode"))?;
    Ok(unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize()).to_vec()
    })
}

pub struct HlslBt709Converter {
    pub device: ID3D11Device,
    vs: ID3D11VertexShader,
    ps_y: ID3D11PixelShader,
    ps_uv: ID3D11PixelShader,
    sampler_y: ID3D11SamplerState,
    sampler_uv: ID3D11SamplerState,
    cbuf: ID3D11Buffer,
    nv12_ring: Vec<(ID3D11Texture2D, ID3D11RenderTargetView, ID3D11RenderTargetView)>,
    cached_src_srv: Option<(usize, ID3D11Texture2D, ID3D11ShaderResourceView)>,
    ring_idx: usize,
    pub src_width: u32,
    pub src_height: u32,
    pub dst_width: u32,
    pub dst_height: u32,
    pub full_range: bool,
}

unsafe impl Send for HlslBt709Converter {}

impl HlslBt709Converter {
    pub fn new(
        device: &ID3D11Device,
        src_width: u32,
        src_height: u32,
        dst_width: u32,
        dst_height: u32,
        full_range: bool,
    ) -> Result<Self> {
        let dst_w = (dst_width & !1).max(2);
        let dst_h = (dst_height & !1).max(2);

        let is_scaling = src_width != dst_w || src_height != dst_h;
        let vs_bc = compile_hlsl(VS_FULLSCREEN, "main", "vs_5_0")?;
        let ps_y_src = if is_scaling { PS_BT709_Y_BICUBIC } else { PS_BT709_Y };
        let ps_y_bc = compile_hlsl(ps_y_src, "main", "ps_5_0")?;
        let ps_uv_bc = compile_hlsl(PS_BT709_UV, "main", "ps_5_0")?;

        let mut vs = None;
        let mut ps_y = None;
        let mut ps_uv = None;
        unsafe {
            device.CreateVertexShader(&vs_bc, None, Some(&mut vs))?;
            device.CreatePixelShader(&ps_y_bc, None, Some(&mut ps_y))?;
            device.CreatePixelShader(&ps_uv_bc, None, Some(&mut ps_uv))?;
        }

        let y_filter = if is_scaling {
            // 5-tap Catmull-Rom requires linear hardware interpolation for combined center taps
            D3D11_FILTER_MIN_MAG_MIP_LINEAR
        } else {
            D3D11_FILTER_MIN_MAG_MIP_POINT
        };
        let smp_y_desc = D3D11_SAMPLER_DESC {
            Filter: y_filter,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            ..Default::default()
        };
        let smp_uv_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            ..Default::default()
        };
        let mut sampler_y = None;
        let mut sampler_uv = None;
        unsafe {
            device.CreateSamplerState(&smp_y_desc, Some(&mut sampler_y))?;
            device.CreateSamplerState(&smp_uv_desc, Some(&mut sampler_uv))?;
        }

        let cb_params = CscCbParams {
            inv_src_w: 1.0 / (src_width.max(1) as f32),
            inv_src_h: 1.0 / (src_height.max(1) as f32),
            src_w: src_width.max(1) as f32,
            src_h: src_height.max(1) as f32,
            full_range: if full_range { 1.0 } else { 0.0 },
            use_bicubic: if is_scaling { 1.0 } else { 0.0 },
            _pad0: 0.0,
            _pad1: 0.0,
        };
        let cb_desc = D3D11_BUFFER_DESC {
            ByteWidth: std::mem::size_of::<CscCbParams>() as u32,
            Usage: D3D11_USAGE_IMMUTABLE,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let cb_init = D3D11_SUBRESOURCE_DATA {
            pSysMem: &cb_params as *const CscCbParams as *const _,
            ..Default::default()
        };
        let mut cbuf = None;
        unsafe { device.CreateBuffer(&cb_desc, Some(&cb_init), Some(&mut cbuf))? };

        let nv12_desc = D3D11_TEXTURE2D_DESC {
            Width: dst_w,
            Height: dst_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            ..Default::default()
        };
        let y_rtv_desc = D3D11_RENDER_TARGET_VIEW_DESC {
            Format: DXGI_FORMAT_R8_UNORM,
            ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        let uv_rtv_desc = D3D11_RENDER_TARGET_VIEW_DESC {
            Format: DXGI_FORMAT_R8G8_UNORM,
            ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };

        let mut nv12_ring = Vec::with_capacity(6);
        for _ in 0..6 {
            let mut tex = None;
            unsafe {
                device
                    .CreateTexture2D(&nv12_desc, None, Some(&mut tex))
                    .context("CreateTexture2D(NV12) failed")?;
            }
            let tex = tex.ok_or_else(|| anyhow!("NV12 texture null"))?;
            let mut rtv_y = None;
            let mut rtv_uv = None;
            unsafe {
                device.CreateRenderTargetView(&tex, Some(&y_rtv_desc), Some(&mut rtv_y))?;
                device.CreateRenderTargetView(&tex, Some(&uv_rtv_desc), Some(&mut rtv_uv))?;
            }
            nv12_ring.push((tex, rtv_y.unwrap(), rtv_uv.unwrap()));
        }

        Ok(Self {
            device: device.clone(),
            vs: vs.unwrap(),
            ps_y: ps_y.unwrap(),
            ps_uv: ps_uv.unwrap(),
            sampler_y: sampler_y.unwrap(),
            sampler_uv: sampler_uv.unwrap(),
            cbuf: cbuf.unwrap(),
            nv12_ring,
            cached_src_srv: None,
            ring_idx: 0,
            src_width,
            src_height,
            dst_width: dst_w,
            dst_height: dst_h,
            full_range,
        })
    }

    fn get_or_create_srv(&mut self, src_tex: &ID3D11Texture2D) -> Result<ID3D11ShaderResourceView> {
        let ptr = src_tex.as_raw() as usize;
        if let Some((cached_ptr, _, srv)) = &self.cached_src_srv {
            if *cached_ptr == ptr {
                return Ok(srv.clone());
            }
        }
        let mut srv = None;
        unsafe {
            self.device
                .CreateShaderResourceView(src_tex, None, Some(&mut srv))
                .context("CreateShaderResourceView(BGRA) failed")?;
        }
        let srv = srv.ok_or_else(|| anyhow!("SRV null"))?;
        self.cached_src_srv = Some((ptr, src_tex.clone(), srv.clone()));
        Ok(srv)
    }

    pub fn convert_bgra_to_nv12(
        &mut self,
        context: &ID3D11DeviceContext,
        src_tex: &ID3D11Texture2D,
    ) -> Result<ID3D11Texture2D> {
        let srv = self.get_or_create_srv(src_tex)?;
        let slot = self.ring_idx % self.nv12_ring.len();
        self.ring_idx = (self.ring_idx + 1) % self.nv12_ring.len();
        let (nv12_tex, rtv_y, rtv_uv) = &self.nv12_ring[slot];

        let vp_y = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: self.dst_width as f32,
            Height: self.dst_height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        let vp_uv = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: (self.dst_width / 2) as f32,
            Height: (self.dst_height / 2) as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };

        unsafe {
            context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.IASetInputLayout(None);
            context.VSSetShader(&self.vs, None);
            context.PSSetConstantBuffers(0, Some(&[Some(self.cbuf.clone())]));
            context.PSSetShaderResources(0, Some(&[Some(srv)]));

            context.RSSetViewports(Some(&[vp_y]));
            context.OMSetRenderTargets(Some(&[Some(rtv_y.clone())]), None);
            context.PSSetShader(&self.ps_y, None);
            context.PSSetSamplers(0, Some(&[Some(self.sampler_y.clone())]));
            context.Draw(3, 0);

            context.RSSetViewports(Some(&[vp_uv]));
            context.OMSetRenderTargets(Some(&[Some(rtv_uv.clone())]), None);
            context.PSSetShader(&self.ps_uv, None);
            context.PSSetSamplers(0, Some(&[Some(self.sampler_uv.clone())]));
            context.Draw(3, 0);

            context.OMSetRenderTargets(None, None);
            context.PSSetShaderResources(0, Some(&[None]));
            context.Flush();
        }
        Ok(nv12_tex.clone())
    }
}
