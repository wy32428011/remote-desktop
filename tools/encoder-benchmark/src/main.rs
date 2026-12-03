use anyhow::{anyhow, Result};
use rd_capture::{CapturedFrame, FrameSurface};
use rd_codec::{create_video_encoder, EncodeRequest, EncoderConfig};
use rd_core::VideoCodec;
use rd_render::renderer_d3d11::create_d3d11_video_device;
use std::time::Instant;
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BIND_SHADER_RESOURCE,
    D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIDevice, IDXGIFactory1};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn list_gpu_adapters() -> Vec<String> {
    let mut out = Vec::new();
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return out;
    };
    for idx in 0..8 {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(idx) }) else {
            break;
        };
        if let Ok(desc) = unsafe { adapter.GetDesc1() } {
            let name = String::from_utf16_lossy(&desc.Description)
                .trim_end_matches('\0')
                .to_string();
            let vram_gb = desc.DedicatedVideoMemory as f64 / (1024.0 * 1024.0 * 1024.0);
            out.push(format!("{name} ({vram_gb:.1} GB VRAM)"));
        }
    }
    out
}

fn active_adapter_name(device: &ID3D11Device) -> String {
    device
        .cast::<IDXGIDevice>()
        .ok()
        .and_then(|d| unsafe { d.GetAdapter().ok() })
        .and_then(|a| unsafe { a.GetDesc().ok() })
        .map(|desc| {
            String::from_utf16_lossy(&desc.Description)
                .trim_end_matches('\0')
                .to_string()
        })
        .unwrap_or_else(|| "Unknown Adapter".into())
}

fn create_vram_bgra_pattern_textures(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    variants: usize,
) -> Result<Vec<ID3D11Texture2D>> {
    let w = width as usize;
    let h = height as usize;
    let mut textures = Vec::with_capacity(variants);
    let mut bgra = vec![0u8; w * h * 4];

    for v in 0..variants {
        let shift = v * 29;
        for y in 0..h {
            let row = y * w * 4;
            let stripe = ((y / 48) % 3) as u8;
            for x in 0..w {
                let p = row + x * 4;
                let bar = ((x + shift) % 192) < 36;
                let (b, g, r) = if bar {
                    (230, 195, 45)
                } else {
                    match stripe {
                        0 => (24, 30, 40),
                        1 => (34, 44, 56),
                        _ => (18, 22, 32),
                    }
                };
                bgra[p] = b;
                bgra[p + 1] = g;
                bgra[p + 2] = r;
                bgra[p + 3] = 255;
            }
        }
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
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: bgra.as_ptr() as _,
            SysMemPitch: width * 4,
            SysMemSlicePitch: 0,
        };
        let mut tex = None;
        unsafe { device.CreateTexture2D(&desc, Some(&init), Some(&mut tex))? };
        textures.push(tex.ok_or_else(|| anyhow!("CreateTexture2D returned null"))?);
    }
    Ok(textures)
}

fn bench_profile(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    codec: VideoCodec,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
) -> Result<()> {
    let gpu_textures = create_vram_bgra_pattern_textures(device, width, height, 4)?;
    let cfg = EncoderConfig::new(codec, width, height, fps, bitrate_kbps);
    let mut enc = match create_video_encoder(cfg) {
        Ok(e) => e,
        Err(err) => {
            println!("[{codec:?} {width}x{height}@{fps}] 跳过: {err}");
            return Ok(());
        }
    };

    let warmup_frames = 15usize;
    let measured_frames = 120usize;
    let mut times_ms = Vec::with_capacity(measured_frames);
    let mut total_output_bytes = 0usize;
    let mut produced_measured = 0usize;

    let mut frame_idx = 0usize;
    let t_total_start = Instant::now();
    let mut t_measure_start = Instant::now();

    while frame_idx < warmup_frames + measured_frames {
        if frame_idx == warmup_frames {
            t_measure_start = Instant::now();
        }
        let tex = &gpu_textures[frame_idx % gpu_textures.len()];
        let cap = CapturedFrame {
            width,
            height,
            timestamp_us: (frame_idx as u64) * 16_666,
            display_numeric_id: 0,
            dirty_area_ratio: 0.25,
            surface: FrameSurface::GpuD3D11 {
                texture: tex.clone(),
                device: device.clone(),
                context: context.clone(),
            },
        };
        let req = EncodeRequest {
            force_keyframe: frame_idx == 0 || frame_idx == warmup_frames || frame_idx.is_multiple_of(60),
            still_refine: false,
        };
        let t0 = Instant::now();
        let out = enc.encode_ex(&cap, req)?;
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

        if frame_idx >= warmup_frames {
            times_ms.push(elapsed_ms);
            if let Some(f) = out {
                total_output_bytes += f.data.len() + f.parameter_sets.len();
                produced_measured += 1;
            }
        }
        frame_idx += 1;
    }
    while let Ok(Some(f)) = enc.drain_pending() {
        total_output_bytes += f.data.len() + f.parameter_sets.len();
        produced_measured += 1;
    }
    let measure_elapsed = t_measure_start.elapsed().as_secs_f64().max(0.001);
    let _ = t_total_start;

    times_ms.sort_by(f64::total_cmp);
    let mean = times_ms.iter().sum::<f64>() / times_ms.len().max(1) as f64;
    let actual_fps = (measured_frames as f64) / measure_elapsed;
    let avg_mbps =
        (total_output_bytes as f64 * 8.0) / ((produced_measured.max(1) as f64 / fps as f64) * 1_000_000.0);

    println!(
        "[{codec:?} {width}x{height}@{fps} 目标{}Mbps] 编码器={} | HW={} | 出帧={}/{} | Mean={:.2}ms | P50={:.2}ms | P95={:.2}ms | P99={:.2}ms | 吞吐={:.1} FPS | 平均码率={:.2} Mbps",
        bitrate_kbps / 1000,
        enc.encoder_name(),
        enc.is_hardware(),
        produced_measured,
        measured_frames,
        mean,
        percentile(&times_ms, 0.50),
        percentile(&times_ms, 0.95),
        percentile(&times_ms, 0.99),
        actual_fps,
        avg_mbps
    );
    Ok(())
}

fn main() -> Result<()> {
    println!("=== RemoteDesktop Media Foundation GPU 零拷贝编码基准测试 ===");
    println!("检测到系统 DXGI 适配器:");
    for (i, a) in list_gpu_adapters().into_iter().enumerate() {
        println!("  GPU[{i}]: {a}");
    }

    let (device, context) = create_d3d11_video_device()?;
    println!("当前基准使用 D3D11 设备: {}", active_adapter_name(&device));
    println!("输入方式: GPU VRAM BGRA ID3D11Texture2D -> HLSL BT.709 NV12 -> MF MFT");
    println!("------------------------------------------------------------");

    for &(codec, w, h, fps, kbps) in &[
        (VideoCodec::H264, 1920, 1080, 60, 10_000),
        (VideoCodec::H264, 3840, 2160, 60, 25_000),
        (VideoCodec::Hevc, 1920, 1080, 60, 10_000),
        (VideoCodec::Hevc, 3840, 2160, 60, 25_000),
    ] {
        if let Err(err) = bench_profile(&device, &context, codec, w, h, fps, kbps) {
            println!("[{codec:?} {w}x{h}@{fps}] 执行异常并跳过: {err}");
        }
    }

    Ok(())
}
