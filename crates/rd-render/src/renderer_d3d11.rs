//! Zero-copy D3D11 SwapChain (`FLIP_DISCARD` + Waitable Frame Latency = 1 + `ALLOW_TEARING`)
//! and single-pass HLSL Pixel Shader (NV12 -> exact ITU-R BT.709 RGB + AMD FidelityFX CAS sharpening).

use anyhow::{anyhow, Context, Result};
use std::ffi::{c_void, CString};
use tracing::{debug, info, warn};
use windows::core::{Interface, PCSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{
    D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D11_SRV_DIMENSION_TEXTURE2D,
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    ID3D11PixelShader, ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView,
    ID3D11Texture2D, ID3D11VertexShader, D3D11_BIND_CONSTANT_BUFFER, D3D11_BUFFER_DESC,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_FILTER_MIN_MAG_MIP_POINT, D3D11_SAMPLER_DESC,
    D3D11_SDK_VERSION, D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SUBRESOURCE_DATA,
    D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DEFAULT, D3D11_VIEWPORT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8_UNORM,
    DXGI_FORMAT_R8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIFactory2, IDXGIFactory5, IDXGISwapChain1, IDXGISwapChain2,
    DXGI_FEATURE_PRESENT_ALLOW_TEARING, DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT,
    DXGI_PRESENT_ALLOW_TEARING, DXGI_SCALING_NONE, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING,
    DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::System::Threading::WaitForSingleObjectEx;

use crate::NativeDisplayFit;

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

/// Single-pass NV12 -> exact ITU-R BT.709 RGB with:
/// - Separate luma (`smpY`) & always-linear chroma (`smpUV`) samplers (zero blocky 2x2 ClearType fringes!)
/// - Crisp 5-tap Catmull-Rom bicubic luma reconstruction when scaling (`useBicubic > 0.5`)
/// - Lightweight AMD FidelityFX CAS contrast-adaptive sharpening (razor-sharp 1px desktop/IDE fonts).
const PS_NV12_BT709_CAS: &str = r#"
Texture2D<float>  yTex  : register(t0);
Texture2D<float2> uvTex : register(t1);
SamplerState      smpY  : register(s0);
SamplerState      smpUV : register(s1);

cbuffer RenderParams : register(b0) {
    float2 invTexSize;
    float  casStrength;
    float  fullRange;
    float2 uvMax;
    float2 texSize;
    float  useBicubic;
    float3 _pad;
};

float sampleLumaBicubic(float2 uv) {
    float2 minUv = invTexSize * 0.5;
    float2 maxUv = max(minUv, uvMax - minUv);
    float2 samplePos = clamp(uv, minUv, maxUv) * texSize;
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

    float2 texPos0  = clamp((texPos1 - 1.0) * invTexSize, minUv, maxUv);
    float2 texPos3  = clamp((texPos1 + 2.0) * invTexSize, minUv, maxUv);
    float2 texPos12 = clamp((texPos1 + offset12) * invTexSize, minUv, maxUv);

    float wTop = w12.x * w0.y;
    float wLft = w0.x  * w12.y;
    float wCtr = w12.x * w12.y;
    float wRgt = w3.x  * w12.y;
    float wBot = w12.x * w3.y;

    float acc = 0.0;
    acc += yTex.Sample(smpUV, float2(texPos12.x, texPos0.y))  * wTop;
    acc += yTex.Sample(smpUV, float2(texPos0.x,  texPos12.y)) * wLft;
    acc += yTex.Sample(smpUV, float2(texPos12.x, texPos12.y)) * wCtr;
    acc += yTex.Sample(smpUV, float2(texPos3.x,  texPos12.y)) * wRgt;
    acc += yTex.Sample(smpUV, float2(texPos12.x, texPos3.y))  * wBot;

    float wSum = wTop + wLft + wCtr + wRgt + wBot;
    return saturate(acc / max(wSum, 1e-5));
}

float3 yuvToBt709Rgb(float y, float2 uvRaw) {
    float  yNorm;
    float2 c;
    if (fullRange > 0.5) {
        yNorm = y;
        c = uvRaw - 0.5;
    } else {
        // Exact ITU-R BT.709 studio swing inverse
        yNorm = saturate((y - (16.0 / 255.0)) * (255.0 / 219.0));
        c = (uvRaw - (128.0 / 255.0)) * (255.0 / 224.0);
    }
    float r = yNorm + 1.5748   * c.y;
    float g = yNorm - 0.187324 * c.x - 0.468124 * c.y;
    float b = yNorm + 1.8556   * c.x;
    return saturate(float3(r, g, b));
}

float3 sampleBt709(float2 uv, bool allowBicubic) {
    float2 minY  = invTexSize * 0.5;
    float2 maxY  = max(minY, uvMax - minY);
    float2 safeY = clamp(uv, minY, maxY);

    // 4:2:0 UV plane has half dimensions of Y plane -> clamp at 1 full Y texel inset
    float2 minUv  = invTexSize;
    float2 maxUv  = max(minUv, uvMax - minUv);
    float2 safeUv = clamp(uv, minUv, maxUv);

    float  y = (allowBicubic && useBicubic > 0.5) ? sampleLumaBicubic(safeY) : yTex.Sample(smpY, safeY);
    float2 uvRaw = uvTex.Sample(smpUV, safeUv);
    return yuvToBt709Rgb(y, uvRaw);
}

float4 main(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
    float2 suv = uv * uvMax;
    float3 e = sampleBt709(suv, true);
    if (casStrength <= 0.001) {
        return float4(e, 1.0);
    }

    // 5-tap FidelityFX CAS contrast-adaptive sharpening kernel
    float3 b = sampleBt709(suv + float2(0.0, -invTexSize.y), false);
    float3 d = sampleBt709(suv + float2(-invTexSize.x, 0.0), false);
    float3 f = sampleBt709(suv + float2( invTexSize.x, 0.0), false);
    float3 h = sampleBt709(suv + float2(0.0,  invTexSize.y), false);

    float3 mn = min(min(min(d, e), min(f, b)), h);
    float3 mx = max(max(max(d, e), max(f, b)), h);

    // Distance to nearest gamut boundary prevents clipping/ringing on crisp black/white text
    float3 rcpMx = rcp(max(mx, float3(1e-4, 1e-4, 1e-4)));
    float3 amp = saturate(min(mn, 1.0 - mx) * rcpMx);
    amp = sqrt(amp);

    // Peak negative lobe scales smoothly from -1/8 (subtle) to -1/4.5 (crisp desktop text)
    float peak = -rcp(lerp(8.0, 4.5, saturate(casStrength)));
    float3 w = amp * peak;

    float3 rcpWeight = rcp(1.0 + 4.0 * w);
    float3 outRgb = saturate(((b + d + f + h) * w + e) * rcpWeight);
    return float4(outRgb, 1.0);
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct RenderCbParams {
    inv_tex_w: f32,
    inv_tex_h: f32,
    cas_strength: f32,
    full_range: f32,
    uv_max_x: f32,
    uv_max_y: f32,
    tex_w: f32,
    tex_h: f32,
    use_bicubic: f32,
    _pad0: f32,
    _pad1: f32,
    _pad2: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoViewportRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl VideoViewportRect {
    /// Returns `true` iff client pixel `(px, py)` falls strictly inside the active rendered video area
    /// (excluding Letterbox / Pillarbox black bars).
    pub fn contains_client_point(&self, px: f32, py: f32) -> bool {
        px.is_finite()
            && py.is_finite()
            && self.width > 0.0
            && self.height > 0.0
            && px >= self.x
            && px < (self.x + self.width)
            && py >= self.y
            && py < (self.y + self.height)
    }

    /// Map a client pixel coordinate `(px, py)` into normalized `[0.0, 1.0]` video coordinates,
    /// clamping out-of-bounds drag coordinates cleanly to `[0.0, 1.0]`.
    /// Uses `(width - 1.0)` span so `px = x` maps to `0.0`, `px = x + width - 1` maps to `1.0`,
    /// and 1:1 mode maps every integer pixel `0..W-1` with zero off-by-one drift.
    pub fn client_to_norm(&self, px: f32, py: f32) -> (f32, f32) {
        let nx = if self.width <= 1.0 {
            0.0
        } else {
            ((px - self.x) / (self.width - 1.0)).clamp(0.0, 1.0)
        };
        let ny = if self.height <= 1.0 {
            0.0
        } else {
            ((py - self.y) / (self.height - 1.0)).clamp(0.0, 1.0)
        };
        (nx, ny)
    }

    /// Maps `(px, py)` into normalized `[0.0, 1.0]` coordinates ONLY when inside the active video
    /// rectangle; returns `None` on Letterbox/Pillarbox black bars so outer clicks never misfire edges.
    pub fn client_to_norm_checked(&self, px: f32, py: f32) -> Option<(f32, f32)> {
        if !self.contains_client_point(px, py) {
            return None;
        }
        Some(self.client_to_norm(px, py))
    }
}

/// Compute exact rendered video rectangle inside client area for Fit, Fill, or 1:1 physical mode.
pub fn compute_video_rect(
    client_w: u32,
    client_h: u32,
    video_w: u32,
    video_h: u32,
    fit_mode: NativeDisplayFit,
) -> VideoViewportRect {
    compute_video_rect_with_logical(
        client_w,
        client_h,
        video_w,
        video_h,
        video_w,
        video_h,
        fit_mode,
    )
}

/// Like [`compute_video_rect`], but in `Actual1To1` mode preserves the logical native display
/// dimensions when ABR temporarily downscales `(video_w, video_h)` at the same aspect ratio.
pub fn compute_video_rect_with_logical(
    client_w: u32,
    client_h: u32,
    video_w: u32,
    video_h: u32,
    logical_w: u32,
    logical_h: u32,
    fit_mode: NativeDisplayFit,
) -> VideoViewportRect {
    let cw = client_w.max(1) as f32;
    let ch = client_h.max(1) as f32;
    let vw = video_w.max(1) as f32;
    let vh = video_h.max(1) as f32;

    match fit_mode {
        NativeDisplayFit::Fill => VideoViewportRect {
            x: 0.0,
            y: 0.0,
            width: cw,
            height: ch,
        },
        NativeDisplayFit::Actual1To1 => {
            let (target_w, target_h) = if logical_w >= 64 && logical_h >= 64 {
                let lw = logical_w as f32;
                let lh = logical_h as f32;
                let video_aspect = vw / vh;
                let logical_aspect = lw / lh;
                let aspect_diff = ((video_aspect / logical_aspect) - 1.0).abs();
                if aspect_diff <= 0.08 {
                    (lw.max(vw), lh.max(vh))
                } else {
                    (vw, vh)
                }
            } else {
                (vw, vh)
            };
            if target_w <= cw && target_h <= ch {
                let x = ((cw - target_w) * 0.5).floor();
                let y = ((ch - target_h) * 0.5).floor();
                VideoViewportRect {
                    x,
                    y,
                    width: target_w,
                    height: target_h,
                }
            } else {
                compute_video_rect_with_logical(
                    client_w,
                    client_h,
                    target_w.round() as u32,
                    target_h.round() as u32,
                    target_w.round() as u32,
                    target_h.round() as u32,
                    NativeDisplayFit::Fit,
                )
            }
        }
        NativeDisplayFit::Fit => {
            let video_aspect = vw / vh;
            let client_aspect = cw / ch;
            if client_aspect > video_aspect {
                let h = ch;
                let w = (h * video_aspect).round().min(cw);
                VideoViewportRect {
                    x: ((cw - w) * 0.5).floor(),
                    y: 0.0,
                    width: w,
                    height: h,
                }
            } else {
                let w = cw;
                let h = (w / video_aspect).round().min(ch);
                VideoViewportRect {
                    x: 0.0,
                    y: ((ch - h) * 0.5).floor(),
                    width: w,
                    height: h,
                }
            }
        }
    }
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
                let ptr = b.GetBufferPointer() as *const u8;
                let len = b.GetBufferSize();
                String::from_utf8_lossy(std::slice::from_raw_parts(ptr, len)).to_string()
            })
            .unwrap_or_default();
        return Err(anyhow!("D3DCompile({entry}/{target}) failed: {e} {msg}"));
    }
    let blob = blob.ok_or_else(|| anyhow!("D3DCompile returned null blob"))?;
    let slice = unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())
    };
    Ok(slice.to_vec())
}

/// Create a hardware D3D11 device with BGRA + Video decode support and multithread protection.
pub fn create_d3d11_video_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let mut device = None;
    let mut context = None;
    let mut chosen_level = D3D_FEATURE_LEVEL::default();

    let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
    let hr = unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            windows::Win32::Foundation::HMODULE::default(),
            flags,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            Some(&mut chosen_level),
            Some(&mut context),
        )
    };
    if let Err(err) = hr {
        warn!(error = %err, "D3D11CreateDevice with VIDEO_SUPPORT failed; retrying BGRA-only");
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                windows::Win32::Foundation::HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                Some(&mut chosen_level),
                Some(&mut context),
            )
            .context("D3D11CreateDevice failed")?;
        }
    }

    let device = device.ok_or_else(|| anyhow!("null ID3D11Device"))?;
    let context = context.ok_or_else(|| anyhow!("null ID3D11DeviceContext"))?;
    if let Ok(mt) = device.cast::<ID3D11Multithread>() {
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }
    }
    Ok((device, context))
}

/// Reusable HLSL shader pipeline (works with both SwapChain backbuffer and offscreen RTV).
pub struct Nv12Bt709CasPipeline {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    point_sampler: ID3D11SamplerState,
    linear_sampler: ID3D11SamplerState,
    cb: ID3D11Buffer,
    cached_tex: Option<ID3D11Texture2D>,
    cached_tex_dims: (u32, u32),
    cached_y_srv: Option<ID3D11ShaderResourceView>,
    cached_uv_srv: Option<ID3D11ShaderResourceView>,
}

impl Nv12Bt709CasPipeline {
    pub fn new(device: ID3D11Device, context: ID3D11DeviceContext) -> Result<Self> {
        let vs_bc = compile_hlsl(VS_FULLSCREEN, "main", "vs_5_0")?;
        let ps_bc = compile_hlsl(PS_NV12_BT709_CAS, "main", "ps_5_0")?;

        let mut vs = None;
        let mut ps = None;
        unsafe {
            device.CreateVertexShader(&vs_bc, None, Some(&mut vs))?;
            device.CreatePixelShader(&ps_bc, None, Some(&mut ps))?;
        }
        let vs = vs.ok_or_else(|| anyhow!("null VS"))?;
        let ps = ps.ok_or_else(|| anyhow!("null PS"))?;

        let make_sampler = |filter| -> Result<ID3D11SamplerState> {
            let desc = D3D11_SAMPLER_DESC {
                Filter: filter,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxAnisotropy: 1,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            let mut smp = None;
            unsafe { device.CreateSamplerState(&desc, Some(&mut smp))? };
            smp.ok_or_else(|| anyhow!("null sampler"))
        };
        let point_sampler = make_sampler(D3D11_FILTER_MIN_MAG_MIP_POINT)?;
        let linear_sampler = make_sampler(D3D11_FILTER_MIN_MAG_MIP_LINEAR)?;

        let init_cb = RenderCbParams {
            inv_tex_w: 1.0 / 1920.0,
            inv_tex_h: 1.0 / 1080.0,
            cas_strength: 0.45,
            full_range: 0.0,
            uv_max_x: 1.0,
            uv_max_y: 1.0,
            tex_w: 1920.0,
            tex_h: 1080.0,
            use_bicubic: 0.0,
            _pad0: 0.0,
            _pad1: 0.0,
            _pad2: 0.0,
        };
        let cb_desc = D3D11_BUFFER_DESC {
            ByteWidth: std::mem::size_of::<RenderCbParams>() as u32,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let init_data = D3D11_SUBRESOURCE_DATA {
            pSysMem: &init_cb as *const _ as _,
            ..Default::default()
        };
        let mut cb = None;
        unsafe { device.CreateBuffer(&cb_desc, Some(&init_data), Some(&mut cb))? };
        let cb = cb.ok_or_else(|| anyhow!("null constant buffer"))?;

        Ok(Self {
            device,
            context,
            vs,
            ps,
            point_sampler,
            linear_sampler,
            cb,
            cached_tex: None,
            cached_tex_dims: (1920, 1080),
            cached_y_srv: None,
            cached_uv_srv: None,
        })
    }

    fn ensure_nv12_srvs(
        &mut self,
        nv12: &ID3D11Texture2D,
    ) -> Result<(ID3D11ShaderResourceView, ID3D11ShaderResourceView, u32, u32)> {
        if self
            .cached_tex
            .as_ref()
            .is_some_and(|t| t.as_raw() == nv12.as_raw())
        {
            if let (Some(y), Some(uv)) = (&self.cached_y_srv, &self.cached_uv_srv) {
                return Ok((
                    y.clone(),
                    uv.clone(),
                    self.cached_tex_dims.0,
                    self.cached_tex_dims.1,
                ));
            }
        }

        let mut tex_desc = windows::Win32::Graphics::Direct3D11::D3D11_TEXTURE2D_DESC::default();
        unsafe { nv12.GetDesc(&mut tex_desc) };
        let tex_w = tex_desc.Width.max(2);
        let tex_h = tex_desc.Height.max(2);

        let mut y_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R8_UNORM,
            ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        y_desc.Anonymous.Texture2D.MipLevels = 1;
        let mut y_srv = None;
        unsafe {
            self.device
                .CreateShaderResourceView(nv12, Some(&y_desc), Some(&mut y_srv))
                .context("CreateShaderResourceView(NV12 Y R8_UNORM) failed")?;
        }
        let y_srv = y_srv.ok_or_else(|| anyhow!("null Y SRV"))?;

        let mut uv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R8G8_UNORM,
            ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        uv_desc.Anonymous.Texture2D.MipLevels = 1;
        let mut uv_srv = None;
        unsafe {
            self.device
                .CreateShaderResourceView(nv12, Some(&uv_desc), Some(&mut uv_srv))
                .context("CreateShaderResourceView(NV12 UV R8G8_UNORM) failed")?;
        }
        let uv_srv = uv_srv.ok_or_else(|| anyhow!("null UV SRV"))?;

        self.cached_tex = Some(nv12.clone());
        self.cached_tex_dims = (tex_w, tex_h);
        self.cached_y_srv = Some(y_srv.clone());
        self.cached_uv_srv = Some(uv_srv.clone());
        Ok((y_srv, uv_srv, tex_w, tex_h))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_nv12_to_rtv(
        &mut self,
        nv12: &ID3D11Texture2D,
        video_w: u32,
        video_h: u32,
        rtv: &ID3D11RenderTargetView,
        rect: VideoViewportRect,
        cas_strength: f32,
        full_range: bool,
    ) -> Result<()> {
        let (y_srv, uv_srv, tex_w, tex_h) = self.ensure_nv12_srvs(nv12)?;
        let exact_1to1 = (rect.width.round() as u32 == video_w)
            && (rect.height.round() as u32 == video_h);

        let uv_max_x = (video_w.min(tex_w).max(1) as f32) / (tex_w.max(1) as f32);
        let uv_max_y = (video_h.min(tex_h).max(1) as f32) / (tex_h.max(1) as f32);
        let params = RenderCbParams {
            inv_tex_w: 1.0 / (tex_w.max(1) as f32),
            inv_tex_h: 1.0 / (tex_h.max(1) as f32),
            cas_strength: cas_strength.clamp(0.0, 1.0),
            full_range: if full_range { 1.0 } else { 0.0 },
            uv_max_x,
            uv_max_y,
            tex_w: tex_w.max(1) as f32,
            tex_h: tex_h.max(1) as f32,
            use_bicubic: if exact_1to1 { 0.0 } else { 1.0 },
            _pad0: 0.0,
            _pad1: 0.0,
            _pad2: 0.0,
        };
        unsafe {
            self.context
                .UpdateSubresource(&self.cb, 0, None, &params as *const _ as _, 0, 0);
        }

        let vp = D3D11_VIEWPORT {
            TopLeftX: rect.x,
            TopLeftY: rect.y,
            Width: rect.width.max(1.0),
            Height: rect.height.max(1.0),
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        let smp_y = if exact_1to1 {
            &self.point_sampler
        } else {
            &self.linear_sampler
        };
        // Chroma UV (4:2:0) ALWAYS uses linear filtering so 1:1 ClearType text never gets blocky 2x2 fringes.
        let smp_uv = &self.linear_sampler;
        let clear = [0.02f32, 0.03f32, 0.05f32, 1.0f32];

        unsafe {
            self.context.ClearRenderTargetView(rtv, &clear);
            self.context.IASetInputLayout(None);
            self.context
                .IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.context.VSSetShader(&self.vs, None);
            self.context.PSSetShader(&self.ps, None);
            self.context
                .PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            self.context
                .PSSetSamplers(0, Some(&[Some(smp_y.clone()), Some(smp_uv.clone())]));
            self.context
                .PSSetShaderResources(0, Some(&[Some(y_srv), Some(uv_srv)]));
            self.context.RSSetViewports(Some(&[vp]));
            self.context
                .OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            self.context.Draw(3, 0);
            // Unbind SRVs so decoder VRAM CopySubresourceRegion never triggers hazard warnings
            self.context.PSSetShaderResources(0, Some(&[None, None]));
        }
        Ok(())
    }
}

pub struct D3D11ZeroCopyRenderer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    swap_chain: IDXGISwapChain1,
    waitable_handle: Option<HANDLE>,
    allow_tearing: bool,
    rtv: Option<ID3D11RenderTargetView>,
    pipeline: Nv12Bt709CasPipeline,
    width: u32,
    height: u32,
    renderer_name: String,
    last_video_rect: VideoViewportRect,
}

impl D3D11ZeroCopyRenderer {
    pub fn new(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        hwnd: HWND,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        let w = width.max(64);
        let h = height.max(64);

        let dxgi_dev: IDXGIDevice = device.cast()?;
        let adapter = unsafe { dxgi_dev.GetAdapter()? };
        let factory: IDXGIFactory2 = unsafe { adapter.GetParent()? };

        unsafe {
            let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
        }

        let allow_tearing = factory
            .cast::<IDXGIFactory5>()
            .ok()
            .map(|f5| {
                let mut val: u32 = 0;
                unsafe {
                    f5.CheckFeatureSupport(
                        DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                        &mut val as *mut u32 as *mut c_void,
                        std::mem::size_of::<u32>() as u32,
                    )
                    .is_ok()
                        && val != 0
                }
            })
            .unwrap_or(false);

        let mut flags = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32;
        if allow_tearing {
            flags |= DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32;
        }

        let make_desc = |scaling| DXGI_SWAP_CHAIN_DESC1 {
            Width: w,
            Height: h,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: scaling,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: flags,
        };

        let swap_chain = match unsafe {
            factory.CreateSwapChainForHwnd(&device, hwnd, &make_desc(DXGI_SCALING_NONE), None, None)
        } {
            Ok(sc) => sc,
            Err(_) => unsafe {
                factory
                    .CreateSwapChainForHwnd(
                        &device,
                        hwnd,
                        &make_desc(DXGI_SCALING_STRETCH),
                        None,
                        None,
                    )
                    .context("CreateSwapChainForHwnd(FLIP_DISCARD) failed")?
            },
        };

        let waitable_handle = swap_chain.cast::<IDXGISwapChain2>().ok().and_then(|sc2| unsafe {
            let _ = sc2.SetMaximumFrameLatency(1);
            let handle = sc2.GetFrameLatencyWaitableObject();
            if handle.is_invalid() {
                None
            } else {
                Some(handle)
            }
        });

        let pipeline = Nv12Bt709CasPipeline::new(device.clone(), context.clone())?;
        let renderer_name = if allow_tearing {
            "D3D11 Flip-Discard Waitable + CAS (Tearing)".to_string()
        } else {
            "D3D11 Flip-Discard Waitable + CAS".to_string()
        };

        let mut renderer = Self {
            device,
            context,
            swap_chain,
            waitable_handle,
            allow_tearing,
            rtv: None,
            pipeline,
            width: w,
            height: h,
            renderer_name,
            last_video_rect: VideoViewportRect {
                x: 0.0,
                y: 0.0,
                width: w as f32,
                height: h as f32,
            },
        };
        renderer.recreate_backbuffer_rtv()?;
        info!(
            width = w,
            height = h,
            allow_tearing,
            waitable = renderer.waitable_handle.is_some(),
            "D3D11 zero-copy swapchain renderer ready"
        );
        Ok(renderer)
    }

    pub fn renderer_name(&self) -> &str {
        &self.renderer_name
    }

    pub fn last_video_rect(&self) -> VideoViewportRect {
        self.last_video_rect
    }

    fn recreate_backbuffer_rtv(&mut self) -> Result<()> {
        self.rtv = None;
        let backbuffer: ID3D11Texture2D = unsafe { self.swap_chain.GetBuffer(0)? };
        let mut rtv = None;
        unsafe {
            self.device
                .CreateRenderTargetView(&backbuffer, None, Some(&mut rtv))
                .context("CreateRenderTargetView(SwapChain backbuffer) failed")?;
        }
        self.rtv = rtv;
        Ok(())
    }

    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        let w = width.max(64);
        let h = height.max(64);
        if w == self.width && h == self.height {
            return Ok(());
        }
        unsafe {
            self.context.OMSetRenderTargets(None, None);
        }
        self.rtv = None;
        unsafe {
            self.context.Flush();
        }
        let mut flags = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32;
        if self.allow_tearing {
            flags |= DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32;
        }
        let resize_res = unsafe {
            self.swap_chain
                .ResizeBuffers(
                    2,
                    w,
                    h,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    windows::Win32::Graphics::Dxgi::DXGI_SWAP_CHAIN_FLAG(flags as i32),
                )
                .context("ResizeBuffers failed")
        };
        if let Err(err) = resize_res {
            // Re-acquire existing backbuffer RTV so subsequent renders never permanently fail with "missing swapchain RTV".
            let _ = self.recreate_backbuffer_rtv();
            return Err(err);
        }
        self.width = w;
        self.height = h;
        self.recreate_backbuffer_rtv()?;
        debug!(width = w, height = h, "D3D11 swapchain resized");
        Ok(())
    }

    pub fn render_and_present(
        &mut self,
        nv12: &ID3D11Texture2D,
        video_w: u32,
        video_h: u32,
        fit_mode: NativeDisplayFit,
        cas_strength: f32,
        full_range: bool,
    ) -> Result<()> {
        self.render_and_present_with_logical(
            nv12,
            video_w,
            video_h,
            video_w,
            video_h,
            fit_mode,
            cas_strength,
            full_range,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render_and_present_with_logical(
        &mut self,
        nv12: &ID3D11Texture2D,
        video_w: u32,
        video_h: u32,
        logical_w: u32,
        logical_h: u32,
        fit_mode: NativeDisplayFit,
        cas_strength: f32,
        full_range: bool,
    ) -> Result<()> {
        if let Some(h) = self.waitable_handle {
            unsafe {
                let _ = WaitForSingleObjectEx(h, 4, true);
            }
        }

        let rtv = self
            .rtv
            .as_ref()
            .ok_or_else(|| anyhow!("missing swapchain RTV"))?
            .clone();
        let rect = compute_video_rect_with_logical(
            self.width,
            self.height,
            video_w,
            video_h,
            logical_w,
            logical_h,
            fit_mode,
        );
        self.last_video_rect = rect;

        self.pipeline.draw_nv12_to_rtv(
            nv12,
            video_w,
            video_h,
            &rtv,
            rect,
            cas_strength,
            full_range,
        )?;

        let present_flags = if self.allow_tearing {
            DXGI_PRESENT_ALLOW_TEARING
        } else {
            DXGI_PRESENT(0)
        };
        let hr = unsafe { self.swap_chain.Present(0, present_flags) };
        if hr.is_err() {
            let hr2 = unsafe { self.swap_chain.Present(0, DXGI_PRESENT(0)) };
            if hr2.is_err() {
                warn!(hr = ?hr, hr_fallback = ?hr2, "D3D11 SwapChain::Present failed");
            }
        }
        Ok(())
    }
}

impl Drop for D3D11ZeroCopyRenderer {
    fn drop(&mut self) {
        if let Some(h) = self.waitable_handle.take() {
            unsafe {
                let _ = CloseHandle(h);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decoder_windows::{probe_decode_capabilities, MfHardwareDecoder};
    use rd_capture::{CapturedFrame, FrameSurface};
    use rd_codec::{create_video_encoder, EncodeRequest, EncoderConfig};
    use rd_core::VideoCodec;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC,
        D3D11_USAGE_STAGING,
    };

    #[test]
    fn actual_1to1_preserves_logical_size_under_abr_downscale() {
        // 1920x1080 logical desktop inside 2560x1440 window, ABR downscaled stream to 640x360
        let rect = compute_video_rect_with_logical(
            2560,
            1440,
            640,
            360,
            1920,
            1080,
            NativeDisplayFit::Actual1To1,
        );
        assert_eq!(rect.width, 1920.0);
        assert_eq!(rect.height, 1080.0);
        assert_eq!(rect.x, 320.0);
        assert_eq!(rect.y, 180.0);

        // If aspect ratio actually switches (e.g. rotated portrait display 720x1280), do not distort
        let rotated = compute_video_rect_with_logical(
            2560,
            1440,
            720,
            1280,
            1920,
            1080,
            NativeDisplayFit::Actual1To1,
        );
        assert_eq!(rotated.width, 720.0);
        assert_eq!(rotated.height, 1280.0);
    }

    #[test]
    fn viewport_letterbox_pillarbox_and_1to1_cropping_rejects_black_bars_and_maps_pixel_exact() {
        // 1. Letterbox (top/bottom 60px black bars: 1920x1200 client showing 1920x1080 stream)
        let letterbox = compute_video_rect(1920, 1200, 1920, 1080, NativeDisplayFit::Fit);
        assert_eq!(
            letterbox,
            VideoViewportRect {
                x: 0.0,
                y: 60.0,
                width: 1920.0,
                height: 1080.0,
            }
        );
        // Clicks on top/bottom black bars MUST return None (never misfire top titlebar or bottom taskbar!)
        assert_eq!(letterbox.client_to_norm_checked(960.0, 0.0), None);
        assert_eq!(letterbox.client_to_norm_checked(960.0, 59.9), None);
        assert_eq!(letterbox.client_to_norm_checked(960.0, 1140.0), None);
        assert_eq!(letterbox.client_to_norm_checked(960.0, 1199.0), None);
        // Active area boundaries map pixel-exact to 0.0 and 1.0
        assert_eq!(letterbox.client_to_norm_checked(0.0, 60.0), Some((0.0, 0.0)));
        assert_eq!(
            letterbox.client_to_norm_checked(1919.0, 1139.0),
            Some((1.0, 1.0))
        );
        // Dragging past black bar clamps smoothly to edge
        assert_eq!(letterbox.client_to_norm(960.0, 10.0).1, 0.0);
        assert_eq!(letterbox.client_to_norm(960.0, 1190.0).1, 1.0);

        // 2. Pillarbox (left/right 320px black bars: 2560x1080 ultrawide client showing 1920x1080)
        let pillarbox = compute_video_rect(2560, 1080, 1920, 1080, NativeDisplayFit::Fit);
        assert_eq!(
            pillarbox,
            VideoViewportRect {
                x: 320.0,
                y: 0.0,
                width: 1920.0,
                height: 1080.0,
            }
        );
        assert_eq!(pillarbox.client_to_norm_checked(319.0, 540.0), None);
        assert_eq!(pillarbox.client_to_norm_checked(2240.0, 540.0), None);
        assert_eq!(pillarbox.client_to_norm_checked(320.0, 0.0), Some((0.0, 0.0)));
        assert_eq!(
            pillarbox.client_to_norm_checked(2239.0, 1079.0),
            Some((1.0, 1.0))
        );

        // 3. Pixel-exact 1:1 roundtrip on every integer pixel 0..1920 without off-by-one drift
        for px in [0u32, 1, 2, 511, 960, 1440, 1918, 1919] {
            let (u, _) = pillarbox
                .client_to_norm_checked(320.0 + px as f32, 500.0)
                .expect("inside active video rect");
            let host_x = (u as f64 * 1919.0).round() as u32;
            assert_eq!(host_x, px, "pixel {px} must roundtrip with 0px error");
        }

        // 4. Window resize without reconnect (e.g. resized to 1280x800 in Fit vs Fill)
        let resized_fit = compute_video_rect(1280, 800, 1920, 1080, NativeDisplayFit::Fit);
        assert_eq!(resized_fit.x, 0.0);
        assert_eq!(resized_fit.y, 40.0);
        assert_eq!(resized_fit.width, 1280.0);
        assert_eq!(resized_fit.height, 720.0);
        assert_eq!(resized_fit.client_to_norm_checked(640.0, 39.0), None);
        assert_eq!(resized_fit.client_to_norm_checked(1279.0, 759.0), Some((1.0, 1.0)));

        let resized_fill = compute_video_rect(1280, 800, 1920, 1080, NativeDisplayFit::Fill);
        assert_eq!(resized_fill.client_to_norm_checked(0.0, 0.0), Some((0.0, 0.0)));
        assert_eq!(
            resized_fill.client_to_norm_checked(1279.0, 799.0),
            Some((1.0, 1.0))
        );
    }

    #[test]
    fn encode_decode_d3d11va_and_hlsl_cas_render_roundtrip_on_gpu() {
        let caps = probe_decode_capabilities();
        assert!(
            caps.iter().any(|c| c.codec == VideoCodec::H264),
            "Windows must expose an H.264 MF decoder"
        );

        let (device, context) = create_d3d11_video_device().expect("D3D11 video device");
        let w = 640u32;
        let h = 360u32;

        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                if x < w / 2 {
                    bgra[i] = 240;
                    bgra[i + 1] = 240;
                    bgra[i + 2] = 240;
                    bgra[i + 3] = 255;
                } else {
                    bgra[i] = 30;
                    bgra[i + 1] = 210;
                    bgra[i + 2] = 40;
                    bgra[i + 3] = 255;
                }
            }
        }

        let mut enc = create_video_encoder(EncoderConfig::new(VideoCodec::H264, w, h, 60, 4_000))
            .expect("create H.264 encoder");
        let mut dec = MfHardwareDecoder::new(device.clone(), context.clone(), VideoCodec::H264, w, h)
            .expect("create H.264 MF D3D11VA decoder");
        let mut pipeline = Nv12Bt709CasPipeline::new(device.clone(), context.clone())
            .expect("compile BT.709 + CAS HLSL pipeline");

        let mut decoded_frame = None;
        for idx in 0..8 {
            let cap = CapturedFrame {
                width: w,
                height: h,
                timestamp_us: idx * 16_666,
                display_numeric_id: 0,
                dirty_area_ratio: 1.0,
                surface: FrameSurface::CpuBgra {
                    data: bgra.clone(),
                    stride: w * 4,
                },
            };
            if let Ok(Some(pkt)) = enc.encode_ex(
                &cap,
                EncodeRequest {
                    force_keyframe: idx == 0,
                    still_refine: false,
                },
            ) {
                if let Ok(Some(df)) = dec.decode(&pkt.data, w, h) {
                    decoded_frame = Some(df);
                    break;
                }
            }
        }

        let df = decoded_frame.expect("MF decoder should output a decoded NV12 GPU texture");
        assert_eq!(df.width, w);
        assert_eq!(df.height, h);

        let rt_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut rt_tex = None;
        let mut rtv = None;
        unsafe {
            device.CreateTexture2D(&rt_desc, None, Some(&mut rt_tex)).unwrap();
            let rt_tex_ref = rt_tex.as_ref().unwrap();
            device.CreateRenderTargetView(rt_tex_ref, None, Some(&mut rtv)).unwrap();
        }
        let rt_tex = rt_tex.unwrap();
        let rtv = rtv.unwrap();

        pipeline
            .draw_nv12_to_rtv(
                &df.nv12_texture,
                df.width,
                df.height,
                &rtv,
                compute_video_rect(w, h, w, h, NativeDisplayFit::Actual1To1),
                0.35,
                false,
            )
            .expect("HLSL BT.709 + CAS render pass");

        let mut stage_desc = rt_desc;
        stage_desc.Usage = D3D11_USAGE_STAGING;
        stage_desc.BindFlags = 0;
        stage_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let mut stage_tex = None;
        unsafe {
            device
                .CreateTexture2D(&stage_desc, None, Some(&mut stage_tex))
                .unwrap();
            let stage = stage_tex.as_ref().unwrap();
            context.CopyResource(stage, &rt_tex);
            let mut mapped = Default::default();
            context
                .Map(stage, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .unwrap();
            let row = std::slice::from_raw_parts(
                (mapped.pData as *const u8).add((h as usize / 2) * mapped.RowPitch as usize),
                (w * 4) as usize,
            );
            let lx = (w as usize / 4) * 4;
            let (lb, lg, lr) = (row[lx], row[lx + 1], row[lx + 2]);
            let rx = (w as usize * 3 / 4) * 4;
            let (rb, rg, rr) = (row[rx], row[rx + 1], row[rx + 2]);
            context.Unmap(stage, 0);

            assert!(
                lr > 200 && lg > 200 && lb > 200,
                "left half should be bright white"
            );
            assert!(
                rg > 170 && rr < 90 && rb < 90,
                "right half should be vivid green"
            );
        }

        if caps.iter().any(|c| c.codec == VideoCodec::Hevc) {
            if let Ok(mut hevc_enc) =
                create_video_encoder(EncoderConfig::new(VideoCodec::Hevc, w, h, 60, 4_000))
            {
                let mut hevc_dec = MfHardwareDecoder::new(
                    device.clone(),
                    context.clone(),
                    VideoCodec::Hevc,
                    w,
                    h,
                )
                .expect("create HEVC MF D3D11VA decoder");
                let mut hevc_decoded = None;
                for idx in 0..10 {
                    let cap = CapturedFrame {
                        width: w,
                        height: h,
                        timestamp_us: idx * 16_666,
                        display_numeric_id: 0,
                        dirty_area_ratio: 1.0,
                        surface: FrameSurface::CpuBgra {
                            data: bgra.clone(),
                            stride: w * 4,
                        },
                    };
                    if let Ok(Some(pkt)) = hevc_enc.encode_ex(
                        &cap,
                        EncodeRequest {
                            force_keyframe: idx == 0,
                            still_refine: false,
                        },
                    ) {
                        if let Ok(Some(df)) = hevc_dec.decode(&pkt.data, w, h) {
                            hevc_decoded = Some(df);
                            break;
                        }
                    }
                }
                let hdf = hevc_decoded.expect("HEVC MF decoder should output NV12 GPU texture");
                assert_eq!(hdf.width, w);
                assert_eq!(hdf.height, h);
                pipeline
                    .draw_nv12_to_rtv(
                        &hdf.nv12_texture,
                        hdf.width,
                        hdf.height,
                        &rtv,
                        compute_video_rect(w, h, w, h, NativeDisplayFit::Actual1To1),
                        0.35,
                        false,
                    )
                    .expect("HLSL BT.709 + CAS render pass for HEVC");
            }
        }
    }

    #[test]
    fn gpu_zero_copy_hlsl_encode_decode_full_surface_crop_is_non_black() {
        let (device, context) = create_d3d11_video_device().expect("D3D11 video device");
        // 1080p exercises non-16-multiple height (decoder allocates 1920x1088 coded NV12 surface)
        // verifying full-surface CopySubresourceRegion + HLSL uvMax visible-area cropping.
        let w = 1920u32;
        let h = 1080u32;

        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                bgra[i] = 220;
                bgra[i + 1] = 220;
                bgra[i + 2] = 220;
                bgra[i + 3] = 255;
            }
        }
        let src_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0
                | windows::Win32::Graphics::Direct3D11::D3D11_BIND_SHADER_RESOURCE.0)
                as u32,
            ..Default::default()
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: bgra.as_ptr() as _,
            SysMemPitch: w * 4,
            SysMemSlicePitch: 0,
        };
        let mut src_tex = None;
        unsafe {
            device
                .CreateTexture2D(&src_desc, Some(&init), Some(&mut src_tex))
                .unwrap();
        }
        let src_tex = src_tex.unwrap();

        let mut enc = create_video_encoder(EncoderConfig::new(VideoCodec::H264, w, h, 60, 6_000))
            .expect("H.264 GPU encoder");
        let mut dec = MfHardwareDecoder::new(device.clone(), context.clone(), VideoCodec::H264, w, h)
            .expect("H.264 D3D11VA decoder");
        let mut pipeline = Nv12Bt709CasPipeline::new(device.clone(), context.clone())
            .expect("HLSL BT.709 + CAS pipeline");

        let mut decoded_frame = None;
        for idx in 0..6 {
            let cap = CapturedFrame {
                width: w,
                height: h,
                timestamp_us: idx * 16_666,
                display_numeric_id: 0,
                dirty_area_ratio: 1.0,
                surface: FrameSurface::GpuD3D11 {
                    texture: src_tex.clone(),
                    device: device.clone(),
                    context: context.clone(),
                },
            };
            if let Ok(Some(pkt)) = enc.encode_ex(
                &cap,
                EncodeRequest {
                    force_keyframe: idx == 0,
                    still_refine: idx == 1,
                },
            ) {
                let mut payload = Vec::new();
                if !pkt.parameter_sets.is_empty() && !pkt.data.starts_with(&pkt.parameter_sets) {
                    payload.extend_from_slice(&pkt.parameter_sets);
                }
                payload.extend_from_slice(&pkt.data);
                if let Ok(Some(df)) = dec.decode(&payload, w, h) {
                    decoded_frame = Some(df);
                    break;
                }
            }
        }
        let df = decoded_frame.expect("D3D11VA decoded 1080p frame");
        assert_eq!(df.width, w);
        assert_eq!(df.height, h);

        let rt_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        let mut rt_tex = None;
        let mut rtv = None;
        unsafe {
            device.CreateTexture2D(&rt_desc, None, Some(&mut rt_tex)).unwrap();
            device
                .CreateRenderTargetView(rt_tex.as_ref().unwrap(), None, Some(&mut rtv))
                .unwrap();
        }
        let rt_tex = rt_tex.unwrap();
        let rtv = rtv.unwrap();

        pipeline
            .draw_nv12_to_rtv(
                &df.nv12_texture,
                df.width,
                df.height,
                &rtv,
                compute_video_rect(w, h, w, h, NativeDisplayFit::Actual1To1),
                0.35,
                false,
            )
            .expect("render 1080p cropped from coded NV12 surface");

        let mut stage_desc = rt_desc;
        stage_desc.Usage = D3D11_USAGE_STAGING;
        stage_desc.BindFlags = 0;
        stage_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let mut stage_tex = None;
        unsafe {
            device
                .CreateTexture2D(&stage_desc, None, Some(&mut stage_tex))
                .unwrap();
            let stage = stage_tex.as_ref().unwrap();
            context.CopyResource(stage, &rt_tex);
            let mut mapped = Default::default();
            context
                .Map(stage, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .unwrap();
            let bottom_row = std::slice::from_raw_parts(
                (mapped.pData as *const u8).add(((h - 2) as usize) * mapped.RowPitch as usize),
                (w * 4) as usize,
            );
            let cx = (w as usize / 2) * 4;
            let (b, g, r) = (bottom_row[cx], bottom_row[cx + 1], bottom_row[cx + 2]);
            context.Unmap(stage, 0);
            assert!(
                r > 190 && g > 190 && b > 190,
                "1080p GPU zero-copy bottom row must be bright white without padding bar, got RGB=({r},{g},{b})"
            );
        }
    }
}
