use anyhow::{anyhow, Result};
use rd_capture::{CapturedFrame, FrameSurface};
use rd_codec::{create_video_encoder, EncodeRequest, EncoderConfig};
use rd_core::VideoCodec;
use rd_render::decoder_windows::{probe_decode_capabilities, MfHardwareDecoder};
use rd_render::renderer_d3d11::{
    compute_video_rect, create_d3d11_video_device, Nv12Bt709CasPipeline,
};
use rd_render::NativeDisplayFit;
use std::time::Instant;
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Asynchronous, ID3D11Device, ID3D11DeviceContext, ID3D11Query, ID3D11RenderTargetView,
    ID3D11Texture2D, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_QUERY_DESC,
    D3D11_QUERY_EVENT, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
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

fn create_vram_bgra_textures(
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
        let shift = v * 31;
        for y in 0..h {
            let row = y * w * 4;
            for x in 0..w {
                let p = row + x * 4;
                let moving = ((x + shift) % 160) < 32;
                let (b, g, r) = if moving { (235, 200, 40) } else { (26, 32, 42) };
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

fn create_offscreen_rtv(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<(ID3D11RenderTargetView, ID3D11Asynchronous)> {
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
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        ..Default::default()
    };
    let mut rt_tex = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut rt_tex))? };
    let rt_tex = rt_tex.ok_or_else(|| anyhow!("null offscreen rt"))?;
    let mut rtv = None;
    unsafe { device.CreateRenderTargetView(&rt_tex, None, Some(&mut rtv))? };
    let rtv = rtv.ok_or_else(|| anyhow!("null RTV"))?;

    let q_desc = D3D11_QUERY_DESC {
        Query: D3D11_QUERY_EVENT,
        MiscFlags: 0,
    };
    let mut q: Option<ID3D11Query> = None;
    unsafe { device.CreateQuery(&q_desc, Some(&mut q))? };
    let q = q.ok_or_else(|| anyhow!("null D3D11_QUERY_EVENT"))?;
    let async_q: ID3D11Asynchronous = q.cast()?;
    Ok((rtv, async_q))
}

fn wait_gpu_done(context: &ID3D11DeviceContext, query: &ID3D11Asynchronous) {
    let mut done: u32 = 0;
    unsafe {
        context.End(query);
        context.Flush();
        while done == 0 {
            let _ = context.GetData(
                query,
                Some(&mut done as *mut u32 as *mut std::ffi::c_void),
                std::mem::size_of::<u32>() as u32,
                0,
            );
            if done == 0 {
                std::hint::spin_loop();
            }
        }
    }
}

fn prepare_annex_b_stream(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    codec: VideoCodec,
    width: u32,
    height: u32,
    bitrate_kbps: u32,
    total_frames: usize,
) -> Result<Vec<Vec<u8>>> {
    let gpu_tex = create_vram_bgra_textures(device, width, height, 4)?;
    let cfg = EncoderConfig::new(codec, width, height, 60, bitrate_kbps);
    let mut enc = create_video_encoder(cfg)?;
    let mut packets = Vec::with_capacity(total_frames);

    for i in 0..total_frames {
        let cap = CapturedFrame {
            width,
            height,
            timestamp_us: (i as u64) * 16_666,
            display_numeric_id: 0,
            dirty_area_ratio: 0.25,
            surface: FrameSurface::GpuD3D11 {
                texture: gpu_tex[i % gpu_tex.len()].clone(),
                device: device.clone(),
                context: context.clone(),
            },
        };
        if let Some(f) = enc.encode_ex(
            &cap,
            EncodeRequest {
                force_keyframe: i == 0 || i % 60 == 0,
                still_refine: false,
            },
        )? {
            let mut au = Vec::with_capacity(f.parameter_sets.len() + f.data.len());
            if f.is_keyframe && !f.data.starts_with(&f.parameter_sets) {
                au.extend_from_slice(&f.parameter_sets);
            }
            au.extend_from_slice(&f.data);
            packets.push(au);
        }
    }
    while let Ok(Some(f)) = enc.drain_pending() {
        let mut au = Vec::with_capacity(f.parameter_sets.len() + f.data.len());
        if f.is_keyframe && !f.data.starts_with(&f.parameter_sets) {
            au.extend_from_slice(&f.parameter_sets);
        }
        au.extend_from_slice(&f.data);
        packets.push(au);
    }
    Ok(packets)
}

fn bench_decode_profile(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    codec: VideoCodec,
    width: u32,
    height: u32,
    bitrate_kbps: u32,
) -> Result<()> {
    let warmup = 15usize;
    let measured = 120usize;
    let aus = prepare_annex_b_stream(
        device,
        context,
        codec,
        width,
        height,
        bitrate_kbps,
        warmup + measured + 5,
    )?;
    if aus.len() < warmup + 10 {
        println!("[{codec:?} {width}x{height}] 预编码帧数不足，跳过");
        return Ok(());
    }

    let mut dec = MfHardwareDecoder::new(device.clone(), context.clone(), codec, width, height)?;
    let mut pipeline = Nv12Bt709CasPipeline::new(device.clone(), context.clone())?;
    let (rtv, gpu_fence) = create_offscreen_rtv(device, width, height)?;
    let rect = compute_video_rect(width, height, width, height, NativeDisplayFit::Fit);

    let mut dec_ms_list = Vec::with_capacity(measured);
    let mut ren_ms_list = Vec::with_capacity(measured);
    let mut zero_copy_count = 0usize;
    let mut decoded_count = 0usize;
    let mut measure_start = Instant::now();

    for (idx, au) in aus.iter().take(warmup + measured).enumerate() {
        if idx == warmup {
            measure_start = Instant::now();
        }
        let t_dec = Instant::now();
        let maybe_frame = dec.decode(au, width, height)?;
        let dec_elapsed = t_dec.elapsed().as_secs_f64() * 1000.0;

        if let Some(frame) = maybe_frame {
            let t_ren = Instant::now();
            pipeline.draw_nv12_to_rtv(
                &frame.nv12_texture,
                frame.width,
                frame.height,
                &rtv,
                rect,
                0.35,
                false,
            )?;
            wait_gpu_done(context, &gpu_fence);
            let ren_elapsed = t_ren.elapsed().as_secs_f64() * 1000.0;

            if idx >= warmup {
                dec_ms_list.push(dec_elapsed);
                ren_ms_list.push(ren_elapsed);
                decoded_count += 1;
                if frame.zero_copy_gpu {
                    zero_copy_count += 1;
                }
            }
        }
    }
    let total_elapsed = measure_start.elapsed().as_secs_f64().max(0.001);

    dec_ms_list.sort_by(f64::total_cmp);
    ren_ms_list.sort_by(f64::total_cmp);
    let dec_mean = dec_ms_list.iter().sum::<f64>() / dec_ms_list.len().max(1) as f64;
    let ren_mean = ren_ms_list.iter().sum::<f64>() / ren_ms_list.len().max(1) as f64;
    let zc_pct = if decoded_count > 0 {
        (zero_copy_count as f64 / decoded_count as f64) * 100.0
    } else {
        0.0
    };

    println!(
        "[{codec:?} {width}x{height}@60] 解码器={} | D3D11VA={} | ZeroCopy={:.1}% | 解码 Mean={:.2}ms P50={:.2}ms P95={:.2}ms P99={:.2}ms | 渲染 Mean={:.2}ms P50={:.2}ms P95={:.2}ms | 吞吐={:.1} FPS",
        dec.decoder_name(),
        dec.is_d3d11va(),
        zc_pct,
        dec_mean,
        percentile(&dec_ms_list, 0.50),
        percentile(&dec_ms_list, 0.95),
        percentile(&dec_ms_list, 0.99),
        ren_mean,
        percentile(&ren_ms_list, 0.50),
        percentile(&ren_ms_list, 0.95),
        decoded_count as f64 / total_elapsed
    );
    Ok(())
}

fn main() -> Result<()> {
    println!("=== RemoteDesktop D3D11VA 解码与 HLSL BT.709+CAS GPU 渲染基准测试 ===");
    let (device, context) = create_d3d11_video_device()?;
    println!("当前使用 D3D11 设备: {}", active_adapter_name(&device));
    let caps = probe_decode_capabilities();
    println!("探测到解码能力档位数: {}", caps.len());
    println!("------------------------------------------------------------");

    for &(codec, w, h, kbps) in &[
        (VideoCodec::H264, 1920, 1080, 10_000),
        (VideoCodec::H264, 3840, 2160, 25_000),
        (VideoCodec::Hevc, 1920, 1080, 10_000),
        (VideoCodec::Hevc, 3840, 2160, 25_000),
    ] {
        if let Err(err) = bench_decode_profile(&device, &context, codec, w, h, kbps) {
            println!("[{codec:?} {w}x{h}] 解码基准跳过: {err}");
        }
    }

    Ok(())
}
