//! Windows DXGI Desktop Duplication capturer with multi-adapter support,
//! active-desktop/DPI attachment, rotation tracking, GPU HDR->SDR tone-mapping, and GDI fallback.

#[cfg(target_os = "windows")]
use rd_core::{monotonic_us, DisplayInfo, DisplayRotation};
#[cfg(target_os = "windows")]
use rd_platform_windows::dpi::{
    active_input_desktop_name, attach_active_input_desktop_if_changed,
    current_thread_desktop_name, is_running_as_system, is_secure_desktop_likely_active,
    wake_display_if_asleep, DesktopAttachOutcome, ThreadDpiGuard,
};
#[cfg(target_os = "windows")]
use rd_platform_windows::system_service::{
    HelperRequest, HelperResponse, ShmFrameReader, SystemHelperClient,
};
#[cfg(target_os = "windows")]
use std::mem::size_of;
#[cfg(target_os = "windows")]
use std::ptr;
#[cfg(target_os = "windows")]
use std::time::{Duration, Instant};
#[cfg(target_os = "windows")]
use tracing::{debug, info, warn};

#[cfg(target_os = "windows")]
use crate::{CaptureError, CaptureResult, CapturedFrame, FrameSurface, ScreenCapture};

#[cfg(target_os = "windows")]
mod imp {
    use super::*;
    use windows::core::{Interface, PCWSTR};
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
        D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
    };
    use windows::Win32::Graphics::Direct3D10::ID3D10Multithread;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader,
        ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D,
        ID3D11VertexShader, D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET,
        D3D11_BIND_SHADER_RESOURCE, D3D11_BUFFER_DESC, D3D11_CPU_ACCESS_READ,
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
        D3D11_FILTER_MIN_MAG_MIP_POINT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
        D3D11_SAMPLER_DESC, D3D11_SDK_VERSION, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC,
        D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11_VIEWPORT,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
        DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270, DXGI_MODE_ROTATION_ROTATE90,
        DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput, IDXGIOutput1,
        IDXGIOutputDuplication, DXGI_ERROR_ACCESS_DENIED, DXGI_ERROR_ACCESS_LOST,
        DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_ERROR_INVALID_CALL,
        DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
        DXGI_OUTDUPL_POINTER_SHAPE_INFO, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR,
        DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
    };
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, EnumDisplaySettingsW,
        GetDC, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DEVMODEW,
        DIB_RGB_COLORS, ENUM_CURRENT_SETTINGS, HBITMAP, HDC, HGDIOBJ, SRCCOPY,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        DrawIconEx, GetCursorInfo, GetIconInfo, CURSORINFO, CURSOR_SHOWING, DI_NORMAL, HICON,
        ICONINFO,
    };

    struct OutputEntry {
        info: DisplayInfo,
        adapter: IDXGIAdapter1,
        output: IDXGIOutput1,
    }

    fn utf16_to_string(slice: &[u16]) -> String {
        let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        String::from_utf16_lossy(&slice[..end])
    }

    fn query_refresh_hz(device_name: &[u16; 32]) -> u32 {
        let mut devmode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let ok = unsafe {
            EnumDisplaySettingsW(
                PCWSTR(device_name.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &mut devmode,
            )
        };
        if ok.as_bool() && devmode.dmDisplayFrequency > 1 {
            devmode.dmDisplayFrequency
        } else {
            60
        }
    }

    fn map_dxgi_rotation(rot: windows::Win32::Graphics::Dxgi::Common::DXGI_MODE_ROTATION) -> DisplayRotation {
        if rot == DXGI_MODE_ROTATION_ROTATE90 {
            DisplayRotation::Deg90
        } else if rot == DXGI_MODE_ROTATION_ROTATE180 {
            DisplayRotation::Deg180
        } else if rot == DXGI_MODE_ROTATION_ROTATE270 {
            DisplayRotation::Deg270
        } else {
            DisplayRotation::Deg0
        }
    }

    fn enumerate_outputs_internal() -> CaptureResult<Vec<OutputEntry>> {
        let _dpi = ThreadDpiGuard::enter_per_monitor_v2();
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }
            .map_err(|e| CaptureError::Backend(format!("CreateDXGIFactory1 失败: {e}")))?;
        let mut entries = Vec::new();
        let mut display_id = 0u32;

        let mut adapter_idx = 0u32;
        loop {
            let adapter = match unsafe { factory.EnumAdapters1(adapter_idx) } {
                Ok(a) => a,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => return Err(CaptureError::Backend(format!("EnumAdapters1 失败: {e}"))),
            };
            adapter_idx += 1;

            let adapter_desc = unsafe { adapter.GetDesc1() }
                .map_err(|e| CaptureError::Backend(format!("GetDesc1 失败: {e}")))?;
            let adapter_name = utf16_to_string(&adapter_desc.Description);

            let mut output_idx = 0u32;
            loop {
                let output: IDXGIOutput = match unsafe { adapter.EnumOutputs(output_idx) } {
                    Ok(o) => o,
                    Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(e) => return Err(CaptureError::Backend(format!("EnumOutputs 失败: {e}"))),
                };
                output_idx += 1;

                let desc = unsafe { output.GetDesc() }
                    .map_err(|e| CaptureError::Backend(format!("IDXGIOutput::GetDesc 失败: {e}")))?;
                if !desc.AttachedToDesktop.as_bool() {
                    continue;
                }

                let rect = desc.DesktopCoordinates;
                let width = (rect.right - rect.left).max(0) as u32;
                let height = (rect.bottom - rect.top).max(0) as u32;
                if width == 0 || height == 0 {
                    continue;
                }

                let output1: IDXGIOutput1 = output
                    .cast()
                    .map_err(|e| CaptureError::Backend(format!("转换 IDXGIOutput1 失败: {e}")))?;
                let name = utf16_to_string(&desc.DeviceName);
                let refresh_hz = query_refresh_hz(&desc.DeviceName);
                let is_primary = rect.left == 0 && rect.top == 0;

                entries.push(OutputEntry {
                    info: DisplayInfo {
                        id: format!("display-{display_id}"),
                        numeric_id: display_id,
                        name,
                        adapter_name: adapter_name.clone(),
                        width,
                        height,
                        refresh_hz,
                        x: rect.left,
                        y: rect.top,
                        rotation: map_dxgi_rotation(desc.Rotation),
                        is_primary,
                        scale_factor: 1.0,
                    },
                    adapter: adapter.clone(),
                    output: output1,
                });
                display_id += 1;
            }
        }

        Ok(entries)
    }

    pub fn enumerate_displays() -> CaptureResult<Vec<DisplayInfo>> {
        Ok(enumerate_outputs_internal()?
            .into_iter()
            .map(|e| e.info)
            .collect())
    }

    struct GpuHdrToneMapper {
        vs: ID3D11VertexShader,
        ps_scrgb: ID3D11PixelShader,
        ps_r10g10b10a2: ID3D11PixelShader,
        sampler: ID3D11SamplerState,
        dst_rtv: ID3D11RenderTargetView,
        width: u32,
        height: u32,
    }

    impl GpuHdrToneMapper {
        fn new(
            device: &ID3D11Device,
            dst_tex: &ID3D11Texture2D,
            width: u32,
            height: u32,
        ) -> CaptureResult<Self> {
            const VS_SRC: &str = r#"
                struct VSOut { float4 pos : SV_Position; float2 uv : TEXCOORD0; };
                VSOut main(uint id : SV_VertexID) {
                    VSOut o;
                    float2 uv = float2((id << 1) & 2, id & 2);
                    o.uv = uv;
                    o.pos = float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
                    return o;
                }
            "#;
            const PS_SCRGB: &str = r#"
                Texture2D srcTex : register(t0);
                SamplerState smp : register(s0);
                float3 aces(float3 x) {
                    const float a = 2.51, b = 0.03, c = 2.43, d = 0.59, e = 0.14;
                    return saturate((x * (a * x + b)) / (x * (c * x + d) + e));
                }
                float3 lin_to_srgb(float3 c) {
                    c = max(c, 0.0);
                    return (c <= 0.0031308) ? (c * 12.92) : (1.055 * pow(c, 1.0 / 2.4) - 0.055);
                }
                float4 main(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
                    float3 hdr = max(srcTex.Sample(smp, uv).rgb, 0.0);
                    float3 mapped = (max(hdr.r, max(hdr.g, hdr.b)) <= 1.0) ? hdr : aces(hdr * 0.55);
                    return float4(saturate(lin_to_srgb(mapped)), 1.0);
                }
            "#;
            const PS_10BIT: &str = r#"
                Texture2D srcTex : register(t0);
                SamplerState smp : register(s0);
                float4 main(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
                    return float4(saturate(srcTex.Sample(smp, uv).rgb), 1.0);
                }
            "#;

            let compile = |src: &str, entry: &str, target: &str| -> CaptureResult<Vec<u8>> {
                let mut blob = None;
                let mut err_blob = None;
                let entry_c = std::ffi::CString::new(entry).unwrap();
                let target_c = std::ffi::CString::new(target).unwrap();
                let res = unsafe {
                    D3DCompile(
                        src.as_ptr() as _,
                        src.len(),
                        None,
                        None,
                        None,
                        windows::core::PCSTR(entry_c.as_ptr() as _),
                        windows::core::PCSTR(target_c.as_ptr() as _),
                        0,
                        0,
                        &mut blob,
                        Some(&mut err_blob),
                    )
                };
                if let Err(e) = res {
                    return Err(CaptureError::Backend(format!("HLSL HDR 编译失败 ({entry}): {e}")));
                }
                let blob = blob.ok_or_else(|| CaptureError::Backend("D3DCompile 返回空".into()))?;
                Ok(unsafe {
                    std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize()).to_vec()
                })
            };

            let vs_bc = compile(VS_SRC, "main", "vs_5_0")?;
            let ps_scrgb_bc = compile(PS_SCRGB, "main", "ps_5_0")?;
            let ps_10_bc = compile(PS_10BIT, "main", "ps_5_0")?;

            let mut vs = None;
            let mut ps_scrgb = None;
            let mut ps_r10g10b10a2 = None;
            let mut sampler = None;
            let mut dst_rtv = None;
            let smp_desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_POINT,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                ..Default::default()
            };
            unsafe {
                device
                    .CreateVertexShader(&vs_bc, None, Some(&mut vs))
                    .map_err(|e| CaptureError::Backend(e.to_string()))?;
                device
                    .CreatePixelShader(&ps_scrgb_bc, None, Some(&mut ps_scrgb))
                    .map_err(|e| CaptureError::Backend(e.to_string()))?;
                device
                    .CreatePixelShader(&ps_10_bc, None, Some(&mut ps_r10g10b10a2))
                    .map_err(|e| CaptureError::Backend(e.to_string()))?;
                device
                    .CreateSamplerState(&smp_desc, Some(&mut sampler))
                    .map_err(|e| CaptureError::Backend(e.to_string()))?;
                device
                    .CreateRenderTargetView(dst_tex, None, Some(&mut dst_rtv))
                    .map_err(|e| CaptureError::Backend(e.to_string()))?;
            }

            Ok(Self {
                vs: vs.unwrap(),
                ps_scrgb: ps_scrgb.unwrap(),
                ps_r10g10b10a2: ps_r10g10b10a2.unwrap(),
                sampler: sampler.unwrap(),
                dst_rtv: dst_rtv.unwrap(),
                width,
                height,
            })
        }

        fn tonemap(
            &self,
            device: &ID3D11Device,
            context: &ID3D11DeviceContext,
            src_tex: &ID3D11Texture2D,
            is_fp16: bool,
        ) -> CaptureResult<()> {
            let mut srv: Option<ID3D11ShaderResourceView> = None;
            unsafe {
                device
                    .CreateShaderResourceView(src_tex, None, Some(&mut srv))
                    .map_err(|e| CaptureError::Backend(e.to_string()))?;
            }
            let srv = srv.ok_or_else(|| CaptureError::Backend("SRV(HDR) 返回空".into()))?;
            let vp = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: self.width as f32,
                Height: self.height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            let ps = if is_fp16 {
                &self.ps_scrgb
            } else {
                &self.ps_r10g10b10a2
            };
            unsafe {
                context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                context.IASetInputLayout(None);
                context.RSSetViewports(Some(&[vp]));
                context.OMSetRenderTargets(Some(&[Some(self.dst_rtv.clone())]), None);
                context.VSSetShader(&self.vs, None);
                context.PSSetShader(ps, None);
                context.PSSetShaderResources(0, Some(&[Some(srv)]));
                context.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
                context.Draw(3, 0);
                context.PSSetShaderResources(0, Some(&[None]));
                context.OMSetRenderTargets(None, None);
            }
            Ok(())
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CursorCb {
        ndc_rect: [f32; 4],
        mode: f32,
        desktop_w: f32,
        desktop_h: f32,
        _pad: f32,
    }

    /// Pure-GPU hardware cursor compositor (`< 0.05 ms`, zero desktop CPU readback).
    /// Supports all three Windows DXGI pointer shapes: COLOR, MASKED_COLOR, and MONOCHROME.
    struct GpuCursorOverlay {
        vs: ID3D11VertexShader,
        ps: ID3D11PixelShader,
        sampler: ID3D11SamplerState,
        cb: ID3D11Buffer,
        desktop_srv: ID3D11ShaderResourceView,
        dst_rtv: ID3D11RenderTargetView,
        desktop_w: u32,
        desktop_h: u32,
        shape_buf: Vec<u8>,
        cursor_tex: Option<ID3D11Texture2D>,
        cursor_srv: Option<ID3D11ShaderResourceView>,
        cursor_w: u32,
        cursor_h: u32,
        cursor_mode: f32,
        visible: bool,
        pos_x: i32,
        pos_y: i32,
    }

    impl GpuCursorOverlay {
        fn new(
            device: &ID3D11Device,
            desktop_tex: &ID3D11Texture2D,
            dst_tex: &ID3D11Texture2D,
            desktop_w: u32,
            desktop_h: u32,
        ) -> CaptureResult<Self> {
            const VS_CURSOR: &str = r#"
                cbuffer CursorParams : register(b0) {
                    float4 ndcRect;
                    float  mode;
                    float  desktopW;
                    float  desktopH;
                    float  _pad;
                };
                struct VSOut {
                    float4 pos : SV_Position;
                    float2 uv  : TEXCOORD0;
                };
                VSOut main(uint id : SV_VertexID) {
                    float2 uvs[6] = {
                        float2(0.0, 0.0), float2(1.0, 0.0), float2(0.0, 1.0),
                        float2(1.0, 0.0), float2(1.0, 1.0), float2(0.0, 1.0)
                    };
                    float2 uv = uvs[id];
                    VSOut o;
                    o.pos = float4(
                        lerp(ndcRect.x, ndcRect.z, uv.x),
                        lerp(ndcRect.y, ndcRect.w, uv.y),
                        0.0,
                        1.0
                    );
                    o.uv = uv;
                    return o;
                }
            "#;
            const PS_CURSOR: &str = r#"
                Texture2D<float4> cursorTex  : register(t0);
                Texture2D<float4> desktopTex : register(t1);
                SamplerState      smp        : register(s0);

                cbuffer CursorParams : register(b0) {
                    float4 ndcRect;
                    float  mode;
                    float  desktopW;
                    float  desktopH;
                    float  _pad;
                };

                float4 main(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
                    int2 maxCoord = int2(max(1, (int)desktopW) - 1, max(1, (int)desktopH) - 1);
                    int2 p = clamp(int2(pos.xy), int2(0, 0), maxCoord);
                    float4 dst = desktopTex.Load(int3(p, 0));
                    float4 src = cursorTex.Sample(smp, uv);

                    if (mode < 0.5) {
                        return float4(lerp(dst.rgb, src.rgb, src.a), 1.0);
                    } else if (mode < 1.5) {
                        if (src.a < 0.5) {
                            return float4(src.rgb, 1.0);
                        } else {
                            uint3 d = uint3(round(saturate(dst.rgb) * 255.0));
                            uint3 s = uint3(round(saturate(src.rgb) * 255.0));
                            return float4(float3(d ^ s) / 255.0, 1.0);
                        }
                    } else {
                        if (src.a < 0.25) {
                            return float4(dst.rgb, 1.0);
                        } else if (src.a < 0.75) {
                            return float4(1.0 - dst.rgb, 1.0);
                        } else {
                            return float4(src.rgb, 1.0);
                        }
                    }
                }
            "#;

            let compile = |src: &str, target: &str| -> CaptureResult<Vec<u8>> {
                let mut blob = None;
                let mut err_blob = None;
                let entry_c = std::ffi::CString::new("main").unwrap();
                let target_c = std::ffi::CString::new(target).unwrap();
                let res = unsafe {
                    D3DCompile(
                        src.as_ptr() as _,
                        src.len(),
                        None,
                        None,
                        None,
                        windows::core::PCSTR(entry_c.as_ptr() as _),
                        windows::core::PCSTR(target_c.as_ptr() as _),
                        0,
                        0,
                        &mut blob,
                        Some(&mut err_blob),
                    )
                };
                if let Err(e) = res {
                    return Err(CaptureError::Backend(format!("HLSL 光标着色器编译失败: {e}")));
                }
                let blob = blob.ok_or_else(|| CaptureError::Backend("D3DCompile(cursor) 返回空".into()))?;
                Ok(unsafe {
                    std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize()).to_vec()
                })
            };

            let vs_bc = compile(VS_CURSOR, "vs_5_0")?;
            let ps_bc = compile(PS_CURSOR, "ps_5_0")?;

            let mut vs = None;
            let mut ps = None;
            let mut sampler = None;
            let mut cb = None;
            let mut desktop_srv = None;
            let mut dst_rtv = None;

            let smp_desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_POINT,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                ..Default::default()
            };
            let cb_desc = D3D11_BUFFER_DESC {
                ByteWidth: size_of::<CursorCb>() as u32,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            unsafe {
                device
                    .CreateVertexShader(&vs_bc, None, Some(&mut vs))
                    .map_err(|e| CaptureError::Backend(e.to_string()))?;
                device
                    .CreatePixelShader(&ps_bc, None, Some(&mut ps))
                    .map_err(|e| CaptureError::Backend(e.to_string()))?;
                device
                    .CreateSamplerState(&smp_desc, Some(&mut sampler))
                    .map_err(|e| CaptureError::Backend(e.to_string()))?;
                device
                    .CreateBuffer(&cb_desc, None, Some(&mut cb))
                    .map_err(|e| CaptureError::Backend(e.to_string()))?;
                device
                    .CreateShaderResourceView(desktop_tex, None, Some(&mut desktop_srv))
                    .map_err(|e| CaptureError::Backend(e.to_string()))?;
                device
                    .CreateRenderTargetView(dst_tex, None, Some(&mut dst_rtv))
                    .map_err(|e| CaptureError::Backend(e.to_string()))?;
            }

            Ok(Self {
                vs: vs.unwrap(),
                ps: ps.unwrap(),
                sampler: sampler.unwrap(),
                cb: cb.unwrap(),
                desktop_srv: desktop_srv.unwrap(),
                dst_rtv: dst_rtv.unwrap(),
                desktop_w,
                desktop_h,
                shape_buf: Vec::with_capacity(16 * 1024),
                cursor_tex: None,
                cursor_srv: None,
                cursor_w: 0,
                cursor_h: 0,
                cursor_mode: 0.0,
                visible: false,
                pos_x: 0,
                pos_y: 0,
            })
        }

        fn update_from_frame(
            &mut self,
            device: &ID3D11Device,
            duplication: &IDXGIOutputDuplication,
            frame_info: &DXGI_OUTDUPL_FRAME_INFO,
        ) {
            if frame_info.LastMouseUpdateTime == 0 {
                return;
            }
            self.visible = frame_info.PointerPosition.Visible.as_bool();
            self.pos_x = frame_info.PointerPosition.Position.x;
            self.pos_y = frame_info.PointerPosition.Position.y;

            let shape_bytes = frame_info.PointerShapeBufferSize as usize;
            if shape_bytes == 0 || shape_bytes > 8 * 1024 * 1024 {
                return;
            }
            if self.shape_buf.len() < shape_bytes {
                self.shape_buf.resize(shape_bytes, 0);
            }
            let mut req_size = 0u32;
            let mut shape_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
            let got = unsafe {
                duplication.GetFramePointerShape(
                    shape_bytes as u32,
                    self.shape_buf.as_mut_ptr() as *mut core::ffi::c_void,
                    &mut req_size,
                    &mut shape_info,
                )
            };
            if got.is_err() || shape_info.Width == 0 || shape_info.Height == 0 {
                return;
            }

            let w = shape_info.Width;
            let pitch = shape_info.Pitch as usize;
            let (actual_h, mode, rgba_bgra) = match shape_info.Type {
                t if t == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32 => {
                    let h = shape_info.Height;
                    let mut out = vec![0u8; (w * h * 4) as usize];
                    for y in 0..h as usize {
                        let src_off = y * pitch;
                        let row_len = (w * 4) as usize;
                        if src_off + row_len <= self.shape_buf.len() {
                            out[y * row_len..(y + 1) * row_len]
                                .copy_from_slice(&self.shape_buf[src_off..src_off + row_len]);
                        }
                    }
                    (h, 0.0f32, out)
                }
                t if t == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32 => {
                    let h = shape_info.Height;
                    let mut out = vec![0u8; (w * h * 4) as usize];
                    for y in 0..h as usize {
                        let src_off = y * pitch;
                        let row_len = (w * 4) as usize;
                        if src_off + row_len <= self.shape_buf.len() {
                            out[y * row_len..(y + 1) * row_len]
                                .copy_from_slice(&self.shape_buf[src_off..src_off + row_len]);
                        }
                    }
                    (h, 1.0f32, out)
                }
                t if t == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32 => {
                    let h = (shape_info.Height / 2).max(1);
                    let mut out = vec![0u8; (w * h * 4) as usize];
                    for y in 0..h as usize {
                        let and_row = y * pitch;
                        let xor_row = (y + h as usize) * pitch;
                        for x in 0..w as usize {
                            let byte_idx = x / 8;
                            let bit_mask = 0x80u8 >> (x % 8);
                            let and_bit = self
                                .shape_buf
                                .get(and_row + byte_idx)
                                .is_some_and(|b| (b & bit_mask) != 0);
                            let xor_bit = self
                                .shape_buf
                                .get(xor_row + byte_idx)
                                .is_some_and(|b| (b & bit_mask) != 0);
                            let dst = (y * w as usize + x) * 4;
                            let px: [u8; 4] = match (and_bit, xor_bit) {
                                (false, false) => [0, 0, 0, 255],       // opaque black
                                (false, true) => [255, 255, 255, 255],  // opaque white
                                (true, false) => [0, 0, 0, 0],          // transparent
                                (true, true) => [255, 255, 255, 128],   // XOR invert desktop
                            };
                            out[dst..dst + 4].copy_from_slice(&px);
                        }
                    }
                    (h, 2.0f32, out)
                }
                _ => return,
            };

            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: actual_h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                ..Default::default()
            };
            let init = D3D11_SUBRESOURCE_DATA {
                pSysMem: rgba_bgra.as_ptr() as *const core::ffi::c_void,
                SysMemPitch: w * 4,
                SysMemSlicePitch: 0,
            };
            let mut tex = None;
            let mut srv = None;
            unsafe {
                if device.CreateTexture2D(&desc, Some(&init), Some(&mut tex)).is_ok() {
                    if let Some(t) = tex {
                        if device.CreateShaderResourceView(&t, None, Some(&mut srv)).is_ok() {
                            self.cursor_tex = Some(t);
                            self.cursor_srv = srv;
                            self.cursor_w = w;
                            self.cursor_h = actual_h;
                            self.cursor_mode = mode;
                        }
                    }
                }
            }
        }

        fn draw(&self, context: &ID3D11DeviceContext) {
            if !self.visible || self.cursor_w == 0 || self.cursor_h == 0 {
                return;
            }
            let Some(cursor_srv) = self.cursor_srv.as_ref() else {
                return;
            };
            let dw = self.desktop_w.max(1) as f32;
            let dh = self.desktop_h.max(1) as f32;
            let x0 = (self.pos_x as f32 / dw) * 2.0 - 1.0;
            let x1 = ((self.pos_x + self.cursor_w as i32) as f32 / dw) * 2.0 - 1.0;
            let y0 = 1.0 - (self.pos_y as f32 / dh) * 2.0;
            let y1 = 1.0 - ((self.pos_y + self.cursor_h as i32) as f32 / dh) * 2.0;

            let cb_data = CursorCb {
                ndc_rect: [x0, y0, x1, y1],
                mode: self.cursor_mode,
                desktop_w: dw,
                desktop_h: dh,
                _pad: 0.0,
            };
            let vp = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: dw,
                Height: dh,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            unsafe {
                context.UpdateSubresource(
                    &self.cb,
                    0,
                    None,
                    &cb_data as *const CursorCb as *const core::ffi::c_void,
                    0,
                    0,
                );
                context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                context.IASetInputLayout(None);
                context.RSSetViewports(Some(&[vp]));
                context.OMSetRenderTargets(Some(&[Some(self.dst_rtv.clone())]), None);
                context.VSSetShader(&self.vs, None);
                context.VSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
                context.PSSetShader(&self.ps, None);
                context.PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
                context.PSSetShaderResources(
                    0,
                    Some(&[Some(cursor_srv.clone()), Some(self.desktop_srv.clone())]),
                );
                context.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
                context.Draw(6, 0);
                context.PSSetShaderResources(0, Some(&[None, None]));
                context.OMSetRenderTargets(None, None);
            }
        }
    }

    struct DxgiSession {
        info: DisplayInfo,
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        duplication: IDXGIOutputDuplication,
        desktop_tex: ID3D11Texture2D,
        frame_tex: ID3D11Texture2D,
        hdr_mapper: Option<GpuHdrToneMapper>,
        cursor_overlay: Option<GpuCursorOverlay>,
        dirty_buf: Vec<RECT>,
        sent_first_frame: bool,
        last_secure_check: Instant,
    }
    unsafe impl Send for DxgiSession {}
    impl Drop for DxgiSession {
        fn drop(&mut self) {
            // Unbind all SRVs/RTVs and flush the immediate context so DWM duplication surfaces
            // and VRAM textures release deterministically during UAC / Lock Screen transitions.
            unsafe {
                self.context.ClearState();
                self.context.Flush();
            }
        }
    }

    struct GdiSession {
        info: DisplayInfo,
        mem_dc: HDC,
        bitmap: HBITMAP,
        prev_obj: HGDIOBJ,
        bits_ptr: *mut u8,
        stride: u32,
        byte_len: usize,
        last_hash: Option<u64>,
        last_desktop_check: Instant,
        last_dxgi_retry: Instant,
    }
    unsafe impl Send for GdiSession {}
    impl Drop for GdiSession {
        fn drop(&mut self) {
            unsafe {
                if !self.prev_obj.is_invalid() {
                    let _ = SelectObject(self.mem_dc, self.prev_obj);
                }
                let _ = DeleteObject(self.bitmap.into());
                let _ = DeleteDC(self.mem_dc);
            }
        }
    }

    struct SystemHelperSession {
        info: DisplayInfo,
        client: SystemHelperClient,
        shm: Option<ShmFrameReader>,
        last_shm_meta: Option<(u32, u32, u32, u32)>,
        entered_at: Instant,
        last_default_check: Instant,
    }
    unsafe impl Send for SystemHelperSession {}
    impl Drop for SystemHelperSession {
        fn drop(&mut self) {
            // Unmap and close the shared-memory handle BEFORE stopping the helper so the kernel
            // section object is destroyed immediately without lingering mapped views.
            let _ = self.shm.take();
            let _ = self.client.request_with_timeout(&HelperRequest::CaptureStop, 400);
        }
    }

    #[derive(Clone)]
    struct FallbackBgraCache {
        width: u32,
        height: u32,
        stride: u32,
        display_numeric_id: u32,
        data: Vec<u8>,
    }

    fn synthesize_fallback_desktop_frame(info: &DisplayInfo) -> CapturedFrame {
        let w = info.width.max(64);
        let h = info.height.max(64);
        let stride = w * 4;
        let mut data = vec![0u8; (stride as usize).saturating_mul(h as usize)];
        for y in 0..h as usize {
            let row_off = y * stride as usize;
            let luma_bias = ((y * 14) / h.max(1) as usize) as u8;
            for x in 0..w as usize {
                let px = row_off + x * 4;
                let grid = (x % 64 == 0) || (y % 64 == 0);
                let (b, g, r) = if grid {
                    (46u8.saturating_add(luma_bias), 36u8.saturating_add(luma_bias), 28u8.saturating_add(luma_bias))
                } else {
                    (30u8.saturating_add(luma_bias), 22u8.saturating_add(luma_bias), 16u8.saturating_add(luma_bias))
                };
                data[px] = b;
                data[px + 1] = g;
                data[px + 2] = r;
                data[px + 3] = 255;
            }
        }
        CapturedFrame {
            width: w,
            height: h,
            timestamp_us: monotonic_us(),
            display_numeric_id: info.numeric_id,
            dirty_area_ratio: 1.0,
            surface: FrameSurface::CpuBgra { data, stride },
        }
    }

    enum CaptureBackend {
        Dxgi(DxgiSession),
        Gdi(GdiSession),
        SystemHelper(SystemHelperSession),
    }

    /// Draws the live OS cursor onto a GDI memory DC so Lock Screen / Login Screen / GDI fallback
    /// captures always show a visible pointer for clicking password fields.
    unsafe fn draw_cursor_onto_dc(mem_dc: HDC, info: &DisplayInfo) {
        let mut ci = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        if GetCursorInfo(&mut ci).is_err()
            || (ci.flags.0 & CURSOR_SHOWING.0) == 0
            || ci.hCursor.is_invalid()
        {
            return;
        }
        let hicon = HICON(ci.hCursor.0);
        let mut hot_x = 0i32;
        let mut hot_y = 0i32;
        let mut ii = ICONINFO::default();
        if GetIconInfo(hicon, &mut ii).is_ok() {
            hot_x = ii.xHotspot as i32;
            hot_y = ii.yHotspot as i32;
            if !ii.hbmMask.is_invalid() {
                let _ = DeleteObject(ii.hbmMask.into());
            }
            if !ii.hbmColor.is_invalid() {
                let _ = DeleteObject(ii.hbmColor.into());
            }
        }
        let x = ci.ptScreenPos.x - info.x - hot_x;
        let y = ci.ptScreenPos.y - info.y - hot_y;
        let _ = DrawIconEx(mem_dc, x, y, hicon, 0, 0, 0, None, DI_NORMAL);
    }

    fn create_d3d11_device_for_adapter(
        adapter: &IDXGIAdapter1,
    ) -> CaptureResult<(ID3D11Device, ID3D11DeviceContext)> {
        let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device = None;
        let mut context = None;

        let res = unsafe {
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };
        if res.is_err() {
            device = None;
            context = None;
            unsafe {
                D3D11CreateDevice(
                    adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    Default::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .map_err(|e| CaptureError::Backend(format!("D3D11CreateDevice 失败: {e}")))?;
            }
        }
        let device = device.ok_or_else(|| CaptureError::Backend("D3D11Device 为空".into()))?;
        let context = context.ok_or_else(|| CaptureError::Backend("D3D11DeviceContext 为空".into()))?;
        if let Ok(mt) = device.cast::<ID3D10Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }
        Ok((device, context))
    }

    fn open_gdi_session(info: DisplayInfo) -> CaptureResult<GdiSession> {
        let screen_dc = unsafe { GetDC(None) };
        if screen_dc.is_invalid() {
            return Err(CaptureError::ProtectedOrLocked);
        }
        let mem_dc = unsafe { CreateCompatibleDC(Some(screen_dc)) };
        if mem_dc.is_invalid() {
            unsafe { ReleaseDC(None, screen_dc) };
            return Err(CaptureError::Backend("CreateCompatibleDC 失败".into()));
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: info.width as i32,
                biHeight: -(info.height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            bmiColors: [Default::default()],
        };
        let mut bits_ptr_void: *mut core::ffi::c_void = ptr::null_mut();
        let bitmap = unsafe {
            CreateDIBSection(Some(screen_dc), &bmi, DIB_RGB_COLORS, &mut bits_ptr_void, None, 0)
        };
        unsafe { ReleaseDC(None, screen_dc) };

        let bitmap = match bitmap {
            Ok(b) if !bits_ptr_void.is_null() => b,
            Ok(b) => {
                unsafe {
                    let _ = DeleteObject(b.into());
                    let _ = DeleteDC(mem_dc);
                }
                return Err(CaptureError::Backend("CreateDIBSection 返回空指针".into()));
            }
            Err(e) => {
                unsafe { let _ = DeleteDC(mem_dc); }
                return Err(CaptureError::Backend(format!("CreateDIBSection 失败: {e}")));
            }
        };

        let prev_obj = unsafe { SelectObject(mem_dc, bitmap.into()) };
        let stride = info.width * 4;
        let byte_len = stride as usize * info.height as usize;

        warn!(
            display = %info.id,
            width = info.width,
            height = info.height,
            "using GDI BitBlt fallback capturer"
        );

        Ok(GdiSession {
            info,
            mem_dc,
            bitmap,
            prev_obj,
            bits_ptr: bits_ptr_void as *mut u8,
            stride,
            byte_len,
            last_hash: None,
            last_desktop_check: Instant::now(),
            last_dxgi_retry: Instant::now(),
        })
    }

    fn open_system_helper_session(
        target_id: Option<&str>,
    ) -> CaptureResult<(DisplayInfo, CaptureBackend)> {
        let mut client = SystemHelperClient::connect(500).map_err(|e| {
            warn!(error = %e, "SYSTEM helper service unavailable for secure desktop capture");
            CaptureError::ProtectedOrLocked
        })?;
        let _ = client.request_with_timeout(&HelperRequest::WakeDisplay, 500);
        let resp = client
            .request_with_timeout(
                &HelperRequest::CaptureStart {
                    display_id: target_id.map(str::to_string),
                },
                3000,
            )
            .map_err(|e| {
                warn!(error = %e, "SYSTEM helper CaptureStart IPC failed");
                CaptureError::ProtectedOrLocked
            })?;
        match resp {
            HelperResponse::CaptureStarted {
                shm_name,
                shm_size,
                display: disp,
                desktop_name,
            } => {
                let shm = ShmFrameReader::open(&shm_name, shm_size as usize).map_err(|e| {
                    CaptureError::Backend(format!("映射系统助手共享内存帧失败: {e}"))
                })?;
                info!(
                    display = %disp.id,
                    width = disp.width,
                    height = disp.height,
                    desktop = %desktop_name,
                    "switched screen capture to SYSTEM helper for secure desktop"
                );
                let now = Instant::now();
                Ok((
                    disp.clone(),
                    CaptureBackend::SystemHelper(SystemHelperSession {
                        info: disp,
                        client,
                        shm: Some(shm),
                        last_shm_meta: None,
                        entered_at: now,
                        last_default_check: now,
                    }),
                ))
            }
            HelperResponse::Error { message } => {
                warn!(error = %message, "SYSTEM helper refused CaptureStart");
                Err(CaptureError::ProtectedOrLocked)
            }
            other => {
                warn!(resp = ?other, "unexpected SYSTEM helper CaptureStart response");
                Err(CaptureError::ProtectedOrLocked)
            }
        }
    }

    fn capture_gdi_snapshot(info: &DisplayInfo) -> CaptureResult<CapturedFrame> {
        let _dpi = ThreadDpiGuard::enter_per_monitor_v2();
        let screen_dc = unsafe { GetDC(None) };
        if screen_dc.is_invalid() {
            return Err(CaptureError::ProtectedOrLocked);
        }
        let mem_dc = unsafe { CreateCompatibleDC(Some(screen_dc)) };
        if mem_dc.is_invalid() {
            unsafe { ReleaseDC(None, screen_dc) };
            return Err(CaptureError::Backend("CreateCompatibleDC 失败".into()));
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: info.width as i32,
                biHeight: -(info.height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            bmiColors: [Default::default()],
        };
        let mut bits_ptr_void: *mut core::ffi::c_void = ptr::null_mut();
        let bitmap = unsafe {
            CreateDIBSection(Some(screen_dc), &bmi, DIB_RGB_COLORS, &mut bits_ptr_void, None, 0)
        };
        let bitmap = match bitmap {
            Ok(b) if !bits_ptr_void.is_null() => b,
            _ => {
                unsafe {
                    let _ = DeleteDC(mem_dc);
                    ReleaseDC(None, screen_dc);
                }
                return Err(CaptureError::Backend("GDI snapshot 失败".into()));
            }
        };

        let prev_obj = unsafe { SelectObject(mem_dc, bitmap.into()) };
        let blt_res = unsafe {
            BitBlt(
                mem_dc,
                0,
                0,
                info.width as i32,
                info.height as i32,
                Some(screen_dc),
                info.x,
                info.y,
                SRCCOPY,
            )
        };
        unsafe { ReleaseDC(None, screen_dc) };
        let stride = info.width * 4;
        let byte_len = stride as usize * info.height as usize;

        let res = if blt_res.is_err() {
            Err(CaptureError::ProtectedOrLocked)
        } else {
            unsafe { draw_cursor_onto_dc(mem_dc, info) };
            let pixels = unsafe { std::slice::from_raw_parts(bits_ptr_void as *const u8, byte_len) };
            Ok(CapturedFrame {
                width: info.width,
                height: info.height,
                timestamp_us: monotonic_us(),
                display_numeric_id: info.numeric_id,
                dirty_area_ratio: 1.0,
                surface: FrameSurface::CpuBgra {
                    data: pixels.to_vec(),
                    stride,
                },
            })
        };

        unsafe {
            let _ = SelectObject(mem_dc, prev_obj);
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(mem_dc);
        }
        res
    }

    fn open_capture_backend(
        target_id: Option<&str>,
        allow_system_helper: bool,
    ) -> CaptureResult<(DisplayInfo, CaptureBackend)> {
        let attach_outcome = attach_active_input_desktop_if_changed(true);
        let running_as_system = is_running_as_system();
        let secure_desktop = !running_as_system
            && (matches!(attach_outcome, DesktopAttachOutcome::AccessDenied)
                || is_secure_desktop_likely_active());
        if secure_desktop {
            if allow_system_helper {
                return open_system_helper_session(target_id);
            }
            return Err(CaptureError::ProtectedOrLocked);
        }

        let _dpi = ThreadDpiGuard::enter_per_monitor_v2();
        let entries = enumerate_outputs_internal()?;
        if entries.is_empty() {
            return Err(CaptureError::DisplayDisconnected("未检测到活动显示器".into()));
        }

        let chosen = match target_id {
            Some(id) => entries
                .into_iter()
                .find(|e| e.info.id == id || e.info.numeric_id.to_string() == id)
                .ok_or_else(|| CaptureError::DisplayDisconnected(id.to_string()))?,
            None => {
                let idx = entries.iter().position(|e| e.info.is_primary).unwrap_or(0);
                entries.into_iter().nth(idx).unwrap()
            }
        };

        let info = chosen.info.clone();
        let (device, context) = create_d3d11_device_for_adapter(&chosen.adapter)?;

        // Right after returning from UAC / Lock Screen back to `Default`, DWM may need a brief
        // beat (~20ms) to release the previous duplication slot. Retry once before falling back.
        let mut dup_res = unsafe { chosen.output.DuplicateOutput(&device) };
        if let Err(ref first_err) = dup_res {
            let code = first_err.code();
            let transient_busy = code == DXGI_ERROR_ACCESS_DENIED
                || code == windows::core::HRESULT(0x887A0022u32 as i32); // DXGI_ERROR_NOT_CURRENTLY_AVAILABLE
            if transient_busy && !is_secure_desktop_likely_active() {
                std::thread::sleep(Duration::from_millis(25));
                let _ = attach_active_input_desktop_if_changed(true);
                dup_res = unsafe { chosen.output.DuplicateOutput(&device) };
            }
        }

        match dup_res {
            Ok(duplication) => {
                let tex_desc = D3D11_TEXTURE2D_DESC {
                    Width: info.width,
                    Height: info.height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                    ..Default::default()
                };
                let mut desktop_tex = None;
                let mut frame_tex = None;
                unsafe {
                    device
                        .CreateTexture2D(&tex_desc, None, Some(&mut desktop_tex))
                        .map_err(|e| CaptureError::Backend(format!("CreateTexture2D(desktop) 失败: {e}")))?;
                    device
                        .CreateTexture2D(&tex_desc, None, Some(&mut frame_tex))
                        .map_err(|e| CaptureError::Backend(format!("CreateTexture2D(frame) 失败: {e}")))?;
                }
                let desktop_tex =
                    desktop_tex.ok_or_else(|| CaptureError::Backend("桌面纹理为空".into()))?;
                let frame_tex =
                    frame_tex.ok_or_else(|| CaptureError::Backend("输出纹理为空".into()))?;
                let cursor_overlay = match GpuCursorOverlay::new(
                    &device,
                    &desktop_tex,
                    &frame_tex,
                    info.width,
                    info.height,
                ) {
                    Ok(ov) => Some(ov),
                    Err(e) => {
                        warn!(error = %e, "GPU hardware cursor overlay init failed; continuing without cursor");
                        None
                    }
                };
                info!(
                    display = %info.id,
                    adapter = %info.adapter_name,
                    width = info.width,
                    height = info.height,
                    refresh_hz = info.refresh_hz,
                    rotation = ?info.rotation,
                    desktop = ?attach_outcome.desktop_name(),
                    as_system = running_as_system,
                    cursor_overlay = cursor_overlay.is_some(),
                    "DXGI Desktop Duplication initialized"
                );
                Ok((
                    info.clone(),
                    CaptureBackend::Dxgi(DxgiSession {
                        info,
                        device,
                        context,
                        duplication,
                        desktop_tex,
                        frame_tex,
                        hdr_mapper: None,
                        cursor_overlay,
                        dirty_buf: Vec::with_capacity(64),
                        sent_first_frame: false,
                        last_secure_check: Instant::now(),
                    }),
                ))
            }
            Err(err) if err.code() == DXGI_ERROR_ACCESS_DENIED => {
                if !running_as_system && is_secure_desktop_likely_active() {
                    if allow_system_helper {
                        if let Ok(helper_session) = open_system_helper_session(target_id) {
                            return Ok(helper_session);
                        }
                    }
                    warn!(
                        "DXGI access denied on secure desktop (Winlogon/UAC) and SYSTEM helper unavailable"
                    );
                    return Err(CaptureError::ProtectedOrLocked);
                }
                warn!(
                    desktop = ?attach_outcome.desktop_name(),
                    as_system = running_as_system,
                    "DXGI access denied on Default desktop; trying GDI fallback before SYSTEM helper"
                );
                match open_gdi_session(info.clone()) {
                    Ok(gdi) => Ok((info, CaptureBackend::Gdi(gdi))),
                    Err(e) => {
                        if !running_as_system && allow_system_helper {
                            if let Ok(helper_session) = open_system_helper_session(target_id) {
                                return Ok(helper_session);
                            }
                        }
                        Err(e)
                    }
                }
            }
            Err(err) => {
                if !running_as_system && is_secure_desktop_likely_active() {
                    if allow_system_helper {
                        if let Ok(helper_session) = open_system_helper_session(target_id) {
                            return Ok(helper_session);
                        }
                    }
                    return Err(CaptureError::ProtectedOrLocked);
                }
                warn!(error = %err, "DXGI DuplicateOutput failed; falling back to GDI");
                match open_gdi_session(info.clone()) {
                    Ok(gdi) => Ok((info, CaptureBackend::Gdi(gdi))),
                    Err(e) => {
                        if !running_as_system && allow_system_helper {
                            if let Ok(helper_session) = open_system_helper_session(target_id) {
                                return Ok(helper_session);
                            }
                        }
                        Err(e)
                    }
                }
            }
        }
    }

    fn sample_frame_hash(bytes: &[u8]) -> u64 {
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        let step = (bytes.len() / 2048).max(16);
        for &b in bytes.iter().step_by(step) {
            h ^= b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h
    }

    pub struct DxgiCapture {
        target_id: Option<String>,
        active_info: DisplayInfo,
        backend: Option<CaptureBackend>,
        allow_system_helper: bool,
        fallback_cache: Option<FallbackBgraCache>,
        emitted_any_frame: bool,
    }

    impl DxgiCapture {
        pub fn new(target_id: Option<String>) -> Self {
            Self::new_with_options(target_id, !is_running_as_system())
        }

        pub fn new_for_system_helper(target_id: Option<String>) -> Self {
            Self::new_with_options(target_id, false)
        }

        fn new_with_options(target_id: Option<String>, allow_system_helper: bool) -> Self {
            let initial_info = enumerate_displays()
                .ok()
                .and_then(|list| {
                    if let Some(ref tid) = target_id {
                        list.iter()
                            .find(|d| d.id == *tid || d.numeric_id.to_string() == *tid)
                            .cloned()
                    } else {
                        list.iter().find(|d| d.is_primary).cloned()
                    }
                    .or_else(|| list.into_iter().next())
                })
                .unwrap_or(DisplayInfo {
                    id: "display-0".into(),
                    numeric_id: 0,
                    name: "Primary".into(),
                    adapter_name: "Unknown".into(),
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60,
                    x: 0,
                    y: 0,
                    rotation: DisplayRotation::Deg0,
                    is_primary: true,
                    scale_factor: 1.0,
                });
            Self {
                target_id,
                active_info: initial_info,
                backend: None,
                allow_system_helper,
                fallback_cache: None,
                emitted_any_frame: false,
            }
        }

        fn cache_cpu_frame_if_applicable(&mut self, frame: &CapturedFrame) {
            self.emitted_any_frame = true;
            if let FrameSurface::CpuBgra { data, stride } = &frame.surface {
                let expected = (*stride as usize).saturating_mul(frame.height as usize);
                if frame.width > 0 && frame.height > 0 && data.len() >= expected {
                    self.fallback_cache = Some(FallbackBgraCache {
                        width: frame.width,
                        height: frame.height,
                        stride: *stride,
                        display_numeric_id: frame.display_numeric_id,
                        data: data[..expected].to_vec(),
                    });
                }
            }
        }

        fn cached_or_synthesized_fallback(&mut self) -> CapturedFrame {
            if let Some(cache) = &self.fallback_cache {
                if cache.width == self.active_info.width && cache.height == self.active_info.height {
                    self.emitted_any_frame = true;
                    return CapturedFrame {
                        width: cache.width,
                        height: cache.height,
                        timestamp_us: monotonic_us(),
                        display_numeric_id: cache.display_numeric_id,
                        dirty_area_ratio: 0.0,
                        surface: FrameSurface::CpuBgra {
                            data: cache.data.clone(),
                            stride: cache.stride,
                        },
                    };
                }
            }
            let synth = synthesize_fallback_desktop_frame(&self.active_info);
            self.cache_cpu_frame_if_applicable(&synth);
            synth
        }

        fn rebuild(&mut self) -> CaptureResult<()> {
            self.backend = None;
            let (info, backend) =
                open_capture_backend(self.target_id.as_deref(), self.allow_system_helper)?;
            self.active_info = info;
            self.backend = Some(backend);
            Ok(())
        }

        fn capture_timeout(
            &mut self,
            timeout_ms: u32,
            force_helper: bool,
        ) -> CaptureResult<Option<CapturedFrame>> {
            if self.backend.is_none() {
                self.rebuild()?;
            }

            let mut drop_backend = false;
            let mut fallback_gdi_info: Option<DisplayInfo> = None;

            let res = match self.backend.as_mut().unwrap() {
                CaptureBackend::Dxgi(session) => {
                    let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
                    let mut resource = None;
                    let acquire = unsafe {
                        session
                            .duplication
                            .AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource)
                    };
                    match acquire {
                        Ok(()) => {
                            struct ReleaseGuard<'a>(&'a IDXGIOutputDuplication);
                            impl Drop for ReleaseGuard<'_> {
                                fn drop(&mut self) {
                                    unsafe { let _ = self.0.ReleaseFrame(); }
                                }
                            }
                            let _guard = ReleaseGuard(&session.duplication);

                            let has_mouse = frame_info.LastMouseUpdateTime != 0;
                            if has_mouse {
                                if let Some(ov) = session.cursor_overlay.as_mut() {
                                    ov.update_from_frame(
                                        &session.device,
                                        &session.duplication,
                                        &frame_info,
                                    );
                                }
                            }

                            let has_img = frame_info.AccumulatedFrames > 0 || !session.sent_first_frame;
                            if !has_img && !(has_mouse && session.sent_first_frame) {
                                Ok(None)
                            } else if !has_img && has_mouse && session.sent_first_frame {
                                // Cursor-only update on a static desktop: re-composite clean desktop + new cursor on GPU.
                                unsafe {
                                    session
                                        .context
                                        .CopyResource(&session.frame_tex, &session.desktop_tex);
                                }
                                if let Some(ov) = session.cursor_overlay.as_ref() {
                                    ov.draw(&session.context);
                                }
                                Ok(Some(CapturedFrame {
                                    width: session.info.width,
                                    height: session.info.height,
                                    timestamp_us: monotonic_us(),
                                    display_numeric_id: session.info.numeric_id,
                                    dirty_area_ratio: 0.01,
                                    surface: FrameSurface::GpuD3D11 {
                                        texture: session.frame_tex.clone(),
                                        device: session.device.clone(),
                                        context: session.context.clone(),
                                    },
                                }))
                            } else if let Some(resource) = resource {
                                let acquired: ID3D11Texture2D = resource
                                    .cast()
                                    .map_err(|e| CaptureError::Backend(e.to_string()))?;
                                let mut src_desc = D3D11_TEXTURE2D_DESC::default();
                                unsafe { acquired.GetDesc(&mut src_desc) };

                                if src_desc.Width != session.info.width || src_desc.Height != session.info.height {
                                    drop_backend = true;
                                    Err(CaptureError::ResolutionChanged)
                                } else {
                                    let mut dirty_area_ratio = if !session.sent_first_frame { 1.0f32 } else { 0.0f32 };
                                    if frame_info.TotalMetadataBufferSize > 0 {
                                        let max_rects = (frame_info.TotalMetadataBufferSize as usize / size_of::<RECT>())
                                            .clamp(1, 2048);
                                        if session.dirty_buf.len() < max_rects {
                                            session.dirty_buf.resize(max_rects, RECT::default());
                                        }
                                        let mut req_bytes = 0u32;
                                        let buf_bytes = (session.dirty_buf.len() * size_of::<RECT>()) as u32;
                                        if unsafe {
                                            session.duplication.GetFrameDirtyRects(
                                                buf_bytes,
                                                session.dirty_buf.as_mut_ptr(),
                                                &mut req_bytes,
                                            )
                                        }
                                        .is_ok()
                                        {
                                            let count = (req_bytes as usize) / size_of::<RECT>();
                                            let total_px = (session.info.width as f64 * session.info.height as f64).max(1.0);
                                            let mut dirty_px = 0.0f64;
                                            for r in &session.dirty_buf[..count.min(session.dirty_buf.len())] {
                                                dirty_px += (r.right - r.left).max(0) as f64 * (r.bottom - r.top).max(0) as f64;
                                            }
                                            dirty_area_ratio = (dirty_px / total_px).clamp(0.0, 1.0) as f32;
                                        }
                                    } else if frame_info.AccumulatedFrames > 0 {
                                        dirty_area_ratio = 1.0;
                                    }

                                    let copied_ok = if src_desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM {
                                        unsafe {
                                            session.context.CopyResource(&session.desktop_tex, &acquired);
                                        }
                                        true
                                    } else if src_desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT
                                        || src_desc.Format == DXGI_FORMAT_R10G10B10A2_UNORM
                                    {
                                        if session.hdr_mapper.is_none() {
                                            if let Ok(m) = GpuHdrToneMapper::new(
                                                &session.device,
                                                &session.desktop_tex,
                                                session.info.width,
                                                session.info.height,
                                            ) {
                                                session.hdr_mapper = Some(m);
                                            }
                                        }
                                        if let Some(mapper) = &session.hdr_mapper {
                                            mapper
                                                .tonemap(
                                                    &session.device,
                                                    &session.context,
                                                    &acquired,
                                                    src_desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT,
                                                )
                                                .is_ok()
                                        } else {
                                            false
                                        }
                                    } else {
                                        false
                                    };

                                    if !copied_ok {
                                        fallback_gdi_info = Some(session.info.clone());
                                        Ok(None)
                                    } else {
                                        unsafe {
                                            session
                                                .context
                                                .CopyResource(&session.frame_tex, &session.desktop_tex);
                                        }
                                        if let Some(ov) = session.cursor_overlay.as_ref() {
                                            ov.draw(&session.context);
                                        }
                                        session.sent_first_frame = true;
                                        Ok(Some(CapturedFrame {
                                            width: session.info.width,
                                            height: session.info.height,
                                            timestamp_us: monotonic_us(),
                                            display_numeric_id: session.info.numeric_id,
                                            dirty_area_ratio,
                                            surface: FrameSurface::GpuD3D11 {
                                                texture: session.frame_tex.clone(),
                                                device: session.device.clone(),
                                                context: session.context.clone(),
                                            },
                                        }))
                                    }
                                }
                            } else {
                                Ok(None)
                            }
                        }
                        Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                            let switched_secure = if !is_running_as_system()
                                && session.last_secure_check.elapsed() >= Duration::from_millis(250)
                            {
                                session.last_secure_check = Instant::now();
                                is_secure_desktop_likely_active()
                            } else {
                                false
                            };
                            if switched_secure {
                                info!("Secure desktop detected during DXGI wait timeout; switching to SYSTEM helper");
                                drop_backend = true;
                                Err(CaptureError::AccessLost)
                            } else {
                                Ok(None)
                            }
                        }
                        Err(e)
                            if e.code() == DXGI_ERROR_ACCESS_LOST
                                || e.code() == DXGI_ERROR_INVALID_CALL =>
                        {
                            drop_backend = true;
                            Err(CaptureError::AccessLost)
                        }
                        Err(e)
                            if e.code() == DXGI_ERROR_DEVICE_REMOVED
                                || e.code() == DXGI_ERROR_DEVICE_RESET =>
                        {
                            drop_backend = true;
                            Err(CaptureError::DeviceReset)
                        }
                        Err(e) => Err(CaptureError::Backend(format!("AcquireNextFrame 失败: {e}"))),
                    }
                }
                CaptureBackend::Gdi(session) => {
                    // Track desktop transitions (Default <-> Winlogon) and periodically retry GPU DXGI upgrade.
                    if session.last_desktop_check.elapsed() >= Duration::from_millis(200) {
                        session.last_desktop_check = Instant::now();
                        match attach_active_input_desktop_if_changed(false) {
                            DesktopAttachOutcome::Switched(name) => {
                                info!(desktop = %name, "active input desktop changed while in GDI mode; rebuilding capture");
                                self.backend = None;
                                return Err(CaptureError::AccessLost);
                            }
                            DesktopAttachOutcome::AccessDenied if !is_running_as_system() => {
                                self.backend = None;
                                return Err(CaptureError::AccessLost);
                            }
                            _ => {}
                        }
                    }
                    if session.last_dxgi_retry.elapsed() >= Duration::from_millis(1500) {
                        session.last_dxgi_retry = Instant::now();
                        self.backend = None;
                        return Err(CaptureError::AccessLost);
                    }

                    let _dpi = ThreadDpiGuard::enter_per_monitor_v2();
                    let screen_dc = unsafe { GetDC(None) };
                    if screen_dc.is_invalid() {
                        drop_backend = true;
                        Err(CaptureError::ProtectedOrLocked)
                    } else {
                        let blt = unsafe {
                            BitBlt(
                                session.mem_dc,
                                0,
                                0,
                                session.info.width as i32,
                                session.info.height as i32,
                                Some(screen_dc),
                                session.info.x,
                                session.info.y,
                                SRCCOPY,
                            )
                        };
                        unsafe { ReleaseDC(None, screen_dc) };
                        if blt.is_err() {
                            drop_backend = true;
                            Err(CaptureError::ProtectedOrLocked)
                        } else {
                            unsafe { draw_cursor_onto_dc(session.mem_dc, &session.info) };
                            let pixels = unsafe {
                                std::slice::from_raw_parts(session.bits_ptr, session.byte_len)
                            };
                            let h = sample_frame_hash(pixels);
                            if !force_helper && session.last_hash == Some(h) {
                                Ok(None)
                            } else {
                                session.last_hash = Some(h);
                                Ok(Some(CapturedFrame {
                                    width: session.info.width,
                                    height: session.info.height,
                                    timestamp_us: monotonic_us(),
                                    display_numeric_id: session.info.numeric_id,
                                    dirty_area_ratio: 1.0,
                                    surface: FrameSurface::CpuBgra {
                                        data: pixels.to_vec(),
                                        stride: session.stride,
                                    },
                                }))
                            }
                        }
                    }
                }
                CaptureBackend::SystemHelper(session) => {
                    // Once Windows unlocks back to `Default`, return smoothly to in-process zero-copy GPU DXGI.
                    if session.entered_at.elapsed() >= Duration::from_millis(600)
                        && session.last_default_check.elapsed() >= Duration::from_millis(400)
                    {
                        session.last_default_check = Instant::now();
                        if !is_secure_desktop_likely_active() {
                            info!("Windows returned to Default desktop; switching back to in-process GPU DXGI");
                            self.backend = None;
                            return Err(CaptureError::AccessLost);
                        }
                    }

                    let resp = session.client.request_with_timeout(
                        &HelperRequest::CaptureFrame {
                            force: force_helper,
                            timeout_ms,
                        },
                        2500,
                    );
                    match resp {
                        Ok(HelperResponse::CaptureFrameResult {
                            has_frame,
                            desktop_is_default,
                            desktop_name: _,
                            width,
                            height,
                            stride,
                            timestamp_us,
                            display_numeric_id,
                            dirty_area_ratio,
                            shm_name,
                            shm_size,
                        }) => {
                            if let Some(new_name) = shm_name {
                                let need_remap = match &session.shm {
                                    Some(cur) => {
                                        new_name != cur.name() || shm_size as usize != cur.size()
                                    }
                                    None => true,
                                };
                                if need_remap {
                                    // Explicitly release previous mapping handle before opening the new SHM section.
                                    session.shm = None;
                                    session.last_shm_meta = None;
                                    match ShmFrameReader::open(&new_name, shm_size as usize) {
                                        Ok(reader) => {
                                            session.shm = Some(reader);
                                            session.info.width = width;
                                            session.info.height = height;
                                            self.active_info.width = width;
                                            self.active_info.height = height;
                                        }
                                        Err(e) => {
                                            warn!(error = %e, "failed remapping helper SHM");
                                            self.backend = None;
                                            return Err(CaptureError::AccessLost);
                                        }
                                    }
                                }
                            }
                            if desktop_is_default
                                && session.entered_at.elapsed() >= Duration::from_millis(600)
                                && !is_secure_desktop_likely_active()
                            {
                                info!("SYSTEM helper confirmed Default desktop active; resuming in-process GPU DXGI");
                                self.backend = None;
                                return Err(CaptureError::AccessLost);
                            }
                            if !has_frame {
                                if let (true, Some(shm), Some((cw, ch, cs, cd))) =
                                    (force_helper, &session.shm, session.last_shm_meta)
                                {
                                    let byte_len = (cs as usize).saturating_mul(ch as usize);
                                    if let Ok(data) = shm.copy_prefix(byte_len) {
                                        return Ok(Some(CapturedFrame {
                                            width: cw,
                                            height: ch,
                                            timestamp_us: monotonic_us(),
                                            display_numeric_id: cd,
                                            dirty_area_ratio: 0.0,
                                            surface: FrameSurface::CpuBgra { data, stride: cs },
                                        }));
                                    }
                                }
                                Ok(None)
                            } else if let Some(shm) = session.shm.as_ref() {
                                let byte_len = (stride as usize).saturating_mul(height as usize);
                                match shm.copy_prefix(byte_len) {
                                    Ok(data) => {
                                        session.last_shm_meta =
                                            Some((width, height, stride, display_numeric_id));
                                        Ok(Some(CapturedFrame {
                                            width,
                                            height,
                                            timestamp_us,
                                            display_numeric_id,
                                            dirty_area_ratio,
                                            surface: FrameSurface::CpuBgra { data, stride },
                                        }))
                                    }
                                    Err(e) => {
                                        warn!(error = %e, "reading frame from SYSTEM helper SHM failed");
                                        drop_backend = true;
                                        Err(CaptureError::AccessLost)
                                    }
                                }
                            } else {
                                drop_backend = true;
                                Err(CaptureError::AccessLost)
                            }
                        }
                        Ok(HelperResponse::Error { message }) => {
                            warn!(error = %message, "SYSTEM helper capture frame error");
                            drop_backend = true;
                            Err(CaptureError::AccessLost)
                        }
                        Ok(_) => Ok(None),
                        Err(e) => {
                            warn!(error = %e, "SYSTEM helper pipe capture error");
                            drop_backend = true;
                            Err(CaptureError::AccessLost)
                        }
                    }
                }
            };

            if let Some(info) = fallback_gdi_info {
                self.backend = Some(CaptureBackend::Gdi(open_gdi_session(info)?));
                return self.capture_forced();
            }
            if drop_backend {
                self.backend = None;
            }
            if let Ok(Some(ref frame)) = res {
                self.cache_cpu_frame_if_applicable(frame);
            }
            res
        }
    }

    impl ScreenCapture for DxgiCapture {
        fn initialize(&mut self) -> CaptureResult<()> {
            self.rebuild()
        }

        fn capture_frame(&mut self) -> CaptureResult<Option<CapturedFrame>> {
            self.capture_timeout(8, false)
        }

        fn capture_forced(&mut self) -> CaptureResult<Option<CapturedFrame>> {
            if !self.emitted_any_frame {
                wake_display_if_asleep();
            }
            match self.capture_timeout(16, true) {
                Ok(Some(f)) => return Ok(Some(f)),
                Err(CaptureError::AccessLost)
                | Err(CaptureError::ResolutionChanged)
                | Err(CaptureError::DeviceReset)
                    if self.rebuild().is_ok() =>
                {
                    if let Ok(Some(f)) = self.capture_timeout(16, true) {
                        return Ok(Some(f));
                    }
                }
                _ => {}
            }

            if self.backend.is_none() {
                let _ = self.rebuild();
            }

            let forced_opt = match self.backend.as_mut() {
                Some(CaptureBackend::Dxgi(session)) => {
                    if session.sent_first_frame {
                        Some(CapturedFrame {
                            width: session.info.width,
                            height: session.info.height,
                            timestamp_us: monotonic_us(),
                            display_numeric_id: session.info.numeric_id,
                            dirty_area_ratio: 0.0,
                            surface: FrameSurface::GpuD3D11 {
                                texture: session.frame_tex.clone(),
                                device: session.device.clone(),
                                context: session.context.clone(),
                            },
                        })
                    } else if let Ok(snap) = capture_gdi_snapshot(&session.info) {
                        // Seed GPU desktop/frame textures with the snapshot so subsequent forced
                        // keyframes on a completely static desktop stay zero-copy on GPU.
                        if let FrameSurface::CpuBgra { ref data, stride } = snap.surface {
                            let expected = (stride as usize).saturating_mul(snap.height as usize);
                            if snap.width == session.info.width
                                && snap.height == session.info.height
                                && data.len() >= expected
                            {
                                unsafe {
                                    session.context.UpdateSubresource(
                                        &session.desktop_tex,
                                        0,
                                        None,
                                        data.as_ptr() as *const core::ffi::c_void,
                                        stride,
                                        0,
                                    );
                                    session
                                        .context
                                        .CopyResource(&session.frame_tex, &session.desktop_tex);
                                }
                                if let Some(ov) = session.cursor_overlay.as_ref() {
                                    ov.draw(&session.context);
                                }
                                session.sent_first_frame = true;
                            }
                        }
                        Some(snap)
                    } else {
                        None
                    }
                }
                Some(CaptureBackend::Gdi(session)) => {
                    session.last_hash = None;
                    self.capture_timeout(4, true).ok().flatten()
                }
                Some(CaptureBackend::SystemHelper(_)) => {
                    self.capture_timeout(16, true).ok().flatten()
                }
                None => None,
            };

            if let Some(frame) = forced_opt {
                self.cache_cpu_frame_if_applicable(&frame);
                return Ok(Some(frame));
            }

            // Ultimate guarantee for asleep/headless/transitional displays: never starve initial or recovery IDR!
            Ok(Some(self.cached_or_synthesized_fallback()))
        }

        fn switch_display(&mut self, display_id: &str) -> CaptureResult<()> {
            self.target_id = Some(display_id.to_string());
            self.fallback_cache = None;
            self.emitted_any_frame = false;
            self.rebuild()
        }

        fn displays(&self) -> CaptureResult<Vec<DisplayInfo>> {
            enumerate_displays()
        }

        fn active_display(&self) -> DisplayInfo {
            self.active_info.clone()
        }

        fn stop(&mut self) {
            self.backend = None;
            self.fallback_cache = None;
            self.emitted_any_frame = false;
            debug!("DXGI capture stopped and GPU duplication / SHM resources released");
        }
    }

    /// Capture engine used inside the `NT AUTHORITY\SYSTEM` active-console-session helper process.
    /// Captures any active desktop (`Winlogon`, `Default`, UAC) via DXGI (with GPU cursor + reusable
    /// staging readback) or GDI (with cursor overlay) and writes BGRA pixels directly into caller-provided
    /// shared memory without intermediate frame allocations.
    pub struct SystemHelperCaptureEngine {
        capture: DxgiCapture,
        staging: Option<(usize, u32, u32, ID3D11Texture2D)>,
    }
    unsafe impl Send for SystemHelperCaptureEngine {}

    pub struct HelperCapturedFrameMeta {
        pub width: u32,
        pub height: u32,
        pub stride: u32,
        pub timestamp_us: u64,
        pub display_numeric_id: u32,
        pub dirty_area_ratio: f32,
        pub desktop_name: String,
        pub desktop_is_default: bool,
    }

    impl SystemHelperCaptureEngine {
        pub fn start(display_id: Option<String>) -> CaptureResult<(Self, DisplayInfo, String)> {
            wake_display_if_asleep();
            let mut capture = DxgiCapture::new_for_system_helper(display_id);
            capture.initialize()?;
            let disp = capture.active_display();
            let desktop = current_thread_desktop_name()
                .or_else(|| active_input_desktop_name().ok())
                .unwrap_or_else(|| "Unknown".to_string());
            Ok((
                Self {
                    capture,
                    staging: None,
                },
                disp,
                desktop,
            ))
        }

        pub fn active_display(&self) -> DisplayInfo {
            self.capture.active_display()
        }

        pub fn switch_display(&mut self, display_id: &str) -> CaptureResult<DisplayInfo> {
            self.staging = None;
            self.capture.switch_display(display_id)?;
            Ok(self.capture.active_display())
        }

        pub fn current_desktop_name(&self) -> String {
            current_thread_desktop_name()
                .or_else(|| active_input_desktop_name().ok())
                .unwrap_or_else(|| "Unknown".to_string())
        }

        fn ensure_staging_copy(
            staging: &mut Option<(usize, u32, u32, ID3D11Texture2D)>,
            device: &ID3D11Device,
            context: &ID3D11DeviceContext,
            texture: &ID3D11Texture2D,
            width: u32,
            height: u32,
            dst_bgra: &mut [u8],
        ) -> CaptureResult<u32> {
            let dev_ptr = device.as_raw() as usize;
            let need_new = match staging {
                Some((p, w, h, _)) => *p != dev_ptr || *w != width || *h != height,
                None => true,
            };
            if need_new {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut tex = None;
                unsafe {
                    device
                        .CreateTexture2D(&desc, None, Some(&mut tex))
                        .map_err(|e| CaptureError::Backend(format!("CreateTexture2D(staging) 失败: {e}")))?;
                }
                let tex = tex.ok_or_else(|| CaptureError::Backend("staging 纹理为空".into()))?;
                *staging = Some((dev_ptr, width, height, tex));
            }
            let st_tex = &staging.as_ref().unwrap().3;
            let dst_stride = width * 4;
            let needed = (dst_stride as usize).saturating_mul(height as usize);
            if dst_bgra.len() < needed {
                return Err(CaptureError::ResolutionChanged);
            }
            unsafe {
                context.CopyResource(st_tex, texture);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                context
                    .Map(st_tex, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .map_err(|e| CaptureError::Backend(format!("Map(staging) 失败: {e}")))?;
                let src_pitch = mapped.RowPitch as usize;
                let row_bytes = dst_stride as usize;
                let src_base = mapped.pData as *const u8;
                for y in 0..height as usize {
                    let src_row = std::slice::from_raw_parts(src_base.add(y * src_pitch), row_bytes);
                    let dst_off = y * row_bytes;
                    dst_bgra[dst_off..dst_off + row_bytes].copy_from_slice(src_row);
                }
                context.Unmap(st_tex, 0);
            }
            Ok(dst_stride)
        }

        pub fn capture_into_shm(
            &mut self,
            dst_bgra: &mut [u8],
            force: bool,
            timeout_ms: u32,
        ) -> CaptureResult<Option<HelperCapturedFrameMeta>> {
            let cap_res = if force {
                self.capture.capture_forced()
            } else {
                self.capture.capture_timeout(timeout_ms.min(50), false)
            };

            let frame_opt = match cap_res {
                Ok(v) => v,
                Err(CaptureError::AccessLost)
                | Err(CaptureError::ResolutionChanged)
                | Err(CaptureError::DeviceReset) => {
                    self.staging = None;
                    self.capture.initialize()?;
                    self.capture.capture_forced()?
                }
                Err(e) => return Err(e),
            };

            let Some(frame) = frame_opt else {
                return Ok(None);
            };
            let stride = match &frame.surface {
                FrameSurface::GpuD3D11 {
                    texture,
                    device,
                    context,
                } => Self::ensure_staging_copy(
                    &mut self.staging,
                    device,
                    context,
                    texture,
                    frame.width,
                    frame.height,
                    dst_bgra,
                )?,
                FrameSurface::CpuBgra { data, stride } => {
                    let needed = (*stride as usize).saturating_mul(frame.height as usize);
                    if dst_bgra.len() < needed || data.len() < needed {
                        return Err(CaptureError::ResolutionChanged);
                    }
                    dst_bgra[..needed].copy_from_slice(&data[..needed]);
                    *stride
                }
            };
            let desktop_name = self.current_desktop_name();
            let desktop_is_default = desktop_name.eq_ignore_ascii_case("Default");
            Ok(Some(HelperCapturedFrameMeta {
                width: frame.width,
                height: frame.height,
                stride,
                timestamp_us: frame.timestamp_us,
                display_numeric_id: frame.display_numeric_id,
                dirty_area_ratio: frame.dirty_area_ratio,
                desktop_name,
                desktop_is_default,
            }))
        }
    }
}

#[cfg(target_os = "windows")]
pub use imp::{enumerate_displays, DxgiCapture, HelperCapturedFrameMeta, SystemHelperCaptureEngine};

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;

    #[test]
    fn dxgi_enumerates_displays_with_rotation_and_captures_frame() {
        let displays = enumerate_displays().expect("enumerate_displays");
        assert!(!displays.is_empty());
        let target = displays
            .iter()
            .find(|d| d.adapter_name.contains("NVIDIA") || d.adapter_name.contains("AMD") || d.adapter_name.contains("Intel"))
            .unwrap_or(&displays[0]);
        let mut cap = DxgiCapture::new(Some(target.id.clone()));
        cap.initialize().expect("DXGI initialize");
        let frame = cap.capture_forced().expect("capture_forced").expect("at least snapshot");
        assert_eq!(frame.width, target.width);
        assert_eq!(frame.height, target.height);
        // Repeated capture_forced calls on a static desktop (where AcquireNextFrame may time out)
        // must immediately return a valid cached/GPU frame without returning None or blocking black screen.
        for _ in 0..3 {
            let forced_again = cap
                .capture_forced()
                .expect("repeated capture_forced ok")
                .expect("static desktop must still yield valid frame");
            assert_eq!(forced_again.width, target.width);
            assert_eq!(forced_again.height, target.height);
            if let crate::FrameSurface::CpuBgra { ref data, stride } = forced_again.surface {
                assert!(data.len() >= (stride as usize) * (forced_again.height as usize));
            }
        }
        cap.stop();

        // Even an uninitialized/asleep capturer pointing at a non-existent display ID must produce
        // a valid fallback frame on `capture_forced()` rather than leaving a newly-connected controller black!
        let mut asleep_cap = DxgiCapture::new(Some("display-nonexistent-999".into()));
        let fallback = asleep_cap
            .capture_forced()
            .expect("fallback capture_forced ok")
            .expect("must synthesize fallback desktop frame");
        assert!(fallback.width >= 64 && fallback.height >= 64);
        asleep_cap.stop();
    }
}
