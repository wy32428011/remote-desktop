use anyhow::{anyhow, Result};
use bytes::Bytes;
use parking_lot::Mutex;
use rd_capture::{CapturedFrame, FrameSurface};
use rd_codec::{create_video_encoder, EncodeRequest, EncoderConfig};
use rd_core::{
    CapabilityManifest, NetworkConfig, NetworkMode, QualityPresetId, SecuritySettings, VideoCodec,
    MAX_VIDEO_BITRATE_KBPS, MAX_VIDEO_FPS, MIN_VIDEO_BITRATE_KBPS, MIN_VIDEO_FPS,
};
use rd_media::{
    send_encoded_frame_hybrid_tracked, ConfigAckGate, DecodedReadyFrame, OutgoingEncodedVideoFrame,
    VideoRxConfig, VideoRxPipeline, VideoTxOptions, VideoTxStats,
};
use rd_network::{
    EndpointConnectTarget, NetworkEngine, SecretKey, VideoShortStreamTracker,
};
use rd_protocol::{pb, ChannelId};
use rd_render::decoder_windows::MfHardwareDecoder;
use rd_render::renderer_d3d11::{
    compute_video_rect, create_d3d11_video_device, Nv12Bt709CasPipeline,
};
use rd_render::NativeDisplayFit;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, Semaphore};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Asynchronous, ID3D11Device, ID3D11DeviceContext, ID3D11Query, ID3D11RenderTargetView,
    ID3D11Texture2D, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_QUERY_DESC,
    D3D11_QUERY_EVENT, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;

#[derive(Debug, Clone)]
struct FrameTrace {
    capture_us: u64,
    encode_done_us: u64,
}

#[derive(Debug, Clone)]
struct RenderedSample {
    frame_id: u64,
    encode_ms: f64,
    net_ms: f64,
    decode_ms: f64,
    render_ms: f64,
    total_ms: f64,
    zero_copy_gpu: bool,
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn stats_line(label: &str, vals: &[f64]) {
    let mut s = vals.to_vec();
    s.sort_by(f64::total_cmp);
    let mean = s.iter().sum::<f64>() / s.len().max(1) as f64;
    println!(
        "{label:<22} | Mean={mean:6.2}ms | P50={:6.2}ms | P95={:6.2}ms | P99={:6.2}ms",
        percentile(&s, 0.50),
        percentile(&s, 0.95),
        percentile(&s, 0.99),
    );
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
        let shift = v * 37;
        for y in 0..h {
            let row = y * w * 4;
            for x in 0..w {
                let p = row + x * 4;
                let moving = ((x + shift) % 160) < 32;
                let (b, g, r) = if moving { (230, 195, 45) } else { (24, 30, 40) };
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
        textures.push(tex.ok_or_else(|| anyhow!("null GPU texture"))?);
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
    let q = q.ok_or_else(|| anyhow!("null query"))?;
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

struct LatencyOpts {
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
    datagram_enabled: bool,
    warmup: usize,
    measured: usize,
}

impl Default for LatencyOpts {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 10_000,
            datagram_enabled: true,
            warmup: 15,
            measured: 120,
        }
    }
}

fn parse_latency_args() -> Result<LatencyOpts> {
    let mut opts = LatencyOpts::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                println!("用法: latency-test [选项]");
                println!("  --preset <name>        预设档位：control_first | low_bandwidth | ultra_low | smooth | balanced | hd60");
                println!("  --width <px>           目标编码宽度（默认 1920）");
                println!("  --height <px>          目标编码高度（默认 1080）");
                println!("  --fps <fps>            目标帧率（5..=240，默认 60）");
                println!("  --bitrate-kbps <kbps>  目标码率（80..=100000，默认 10000）");
                println!("  --frames <n>           有效统计帧数（默认 120，低帧率预设默认 40）");
                println!("  --no-datagram          禁用 QUIC Datagram（测试短流回退延迟与稳定性）");
                std::process::exit(0);
            }
            "--preset" => {
                let v = args
                    .next()
                    .ok_or_else(|| anyhow!("--preset 需要预设名称"))?;
                let preset = QualityPresetId::from_str_opt(&v)
                    .ok_or_else(|| anyhow!("未知预设: {v}"))?;
                let (w, h, fps, init_kbps, _max_kbps) = preset.target_spec();
                opts.width = w;
                opts.height = h;
                opts.fps = fps;
                opts.bitrate_kbps = init_kbps;
                if fps <= 15 && opts.measured == 120 {
                    opts.warmup = 5;
                    opts.measured = 40;
                }
            }
            "--width" => {
                opts.width = args
                    .next()
                    .ok_or_else(|| anyhow!("--width 需要数值"))?
                    .parse::<u32>()?
                    .clamp(320, 3840)
                    & !1;
            }
            "--height" => {
                opts.height = args
                    .next()
                    .ok_or_else(|| anyhow!("--height 需要数值"))?
                    .parse::<u32>()?
                    .clamp(240, 2160)
                    & !1;
            }
            "--fps" => {
                opts.fps = args
                    .next()
                    .ok_or_else(|| anyhow!("--fps 需要数值"))?
                    .parse::<u32>()?
                    .clamp(MIN_VIDEO_FPS, MAX_VIDEO_FPS);
            }
            "--bitrate-kbps" => {
                opts.bitrate_kbps = args
                    .next()
                    .ok_or_else(|| anyhow!("--bitrate-kbps 需要数值"))?
                    .parse::<u32>()?
                    .clamp(MIN_VIDEO_BITRATE_KBPS, MAX_VIDEO_BITRATE_KBPS);
            }
            "--frames" => {
                opts.measured = args
                    .next()
                    .ok_or_else(|| anyhow!("--frames 需要数值"))?
                    .parse::<usize>()?
                    .max(10);
            }
            "--no-datagram" => opts.datagram_enabled = false,
            other => anyhow::bail!("未知参数: {other}（使用 --help 查看帮助）"),
        }
    }
    Ok(opts)
}

#[tokio::main]
async fn main() -> Result<()> {
    let opts = parse_latency_args()?;
    let width = opts.width;
    let height = opts.height;
    let fps = opts.fps;
    let bitrate_kbps = opts.bitrate_kbps;
    let warmup = opts.warmup;
    let measured = opts.measured;
    let total_to_send = warmup + measured;
    let base_instant = Instant::now();

    println!(
        "=== RemoteDesktop 端到端链路与媒体管线延迟基准测试 ({width}x{height}@{fps} {bitrate_kbps}kbps H.264 / Datagram={}) ===",
        opts.datagram_enabled
    );
    println!("口径说明: VRAM GPU 纹理输入 -> HLSL BT.709 NV12 -> MF 硬件编码 -> Iroh QUIC -> RX 重组 -> D3D11VA 解码 -> D3D11 BT.709+CAS 渲染完成");

    let mut net_cfg = NetworkConfig {
        mode: NetworkMode::LanOnly,
        lan_discovery: false,
        ..Default::default()
    };
    net_cfg.quic.datagram_enabled = opts.datagram_enabled;
    let sec = SecuritySettings::default();

    let host_net = NetworkEngine::new();
    host_net
        .start(
            SecretKey::generate(),
            "LatencyHost".into(),
            CapabilityManifest::default(),
            net_cfg.clone(),
            sec.clone(),
        )
        .await?;
    let ctrl_net = NetworkEngine::new();
    ctrl_net
        .start(
            SecretKey::generate(),
            "LatencyCtrl".into(),
            CapabilityManifest::default(),
            net_cfg,
            sec,
        )
        .await?;

    let host_addr = host_net.get_address()?;
    let (h_conn_res, c_conn_res) = tokio::join!(
        host_net.accept(),
        ctrl_net.connect(EndpointConnectTarget::Addr(host_addr))
    );
    let host_conn = h_conn_res?;
    let ctrl_conn = c_conn_res?;
    let watcher = ctrl_net.watch_paths(&ctrl_conn);

    // 1. Setup Host Encoder thread -> sends initial VideoConfig + OutgoingEncodedVideoFrame
    let (cfg_tx, cfg_rx) = oneshot::channel::<pb::VideoConfig>();
    let (enc_tx, mut enc_rx) = mpsc::channel::<OutgoingEncodedVideoFrame>(16);
    let traces: Arc<Mutex<HashMap<u64, FrameTrace>>> = Arc::new(Mutex::new(HashMap::new()));
    let traces_host = Arc::clone(&traces);

    let encode_thread = std::thread::spawn(move || -> Result<()> {
        let (device, context) = create_d3d11_video_device()?;
        println!("被控端 D3D11 编码设备: {}", active_adapter_name(&device));
        let gpu_textures = create_vram_bgra_textures(&device, width, height, 4)?;
        let mut enc = create_video_encoder(EncoderConfig::new(
            VideoCodec::H264,
            width,
            height,
            fps,
            bitrate_kbps,
        ))?;
        println!("被控端编码器: {} (HW={})", enc.encoder_name(), enc.is_hardware());

        // Prime first frame to obtain real parameter sets before announcing VideoConfig
        let mut primed_frame = None;
        for attempt in 0..8 {
            let cap_us = base_instant.elapsed().as_micros() as u64;
            let cap = CapturedFrame {
                width,
                height,
                timestamp_us: cap_us,
                display_numeric_id: 0,
                dirty_area_ratio: 0.25,
                surface: FrameSurface::GpuD3D11 {
                    texture: gpu_textures[attempt % gpu_textures.len()].clone(),
                    device: device.clone(),
                    context: context.clone(),
                },
            };
            if let Some(f) = enc.encode_ex(
                &cap,
                EncodeRequest {
                    force_keyframe: true,
                    still_refine: false,
                },
            )? {
                primed_frame = Some(f);
                break;
            }
        }
        let first_ef = primed_frame.ok_or_else(|| anyhow!("encoder failed to prime IDR frame"))?;
        let param_sets = if first_ef.parameter_sets.is_empty() {
            enc.current_parameter_sets().to_vec()
        } else {
            first_ef.parameter_sets.to_vec()
        };
        let _ = cfg_tx.send(pb::VideoConfig {
            config_id: 1,
            codec: "h264".into(),
            width,
            height,
            fps,
            bitrate_kbps,
            parameter_sets: param_sets.clone(),
            ..Default::default()
        });

        let mut frame_id = 1u64;
        for seq in 0..total_to_send {
            let cap_us = base_instant.elapsed().as_micros() as u64;
            let cap = CapturedFrame {
                width,
                height,
                timestamp_us: cap_us,
                display_numeric_id: 0,
                dirty_area_ratio: 0.25,
                surface: FrameSurface::GpuD3D11 {
                    texture: gpu_textures[seq % gpu_textures.len()].clone(),
                    device: device.clone(),
                    context: context.clone(),
                },
            };
            if let Some(ef) = enc.encode_ex(
                &cap,
                EncodeRequest {
                    force_keyframe: seq == 0 || seq == warmup || seq % 60 == 0,
                    still_refine: false,
                },
            )? {
                let encode_done_us = base_instant.elapsed().as_micros() as u64;
                let fid = frame_id;
                frame_id += 1;
                traces_host.lock().insert(
                    fid,
                    FrameTrace {
                        capture_us: cap_us,
                        encode_done_us,
                    },
                );
                let out = OutgoingEncodedVideoFrame {
                    config_id: 1,
                    frame_id: fid,
                    capture_timestamp: cap_us,
                    codec: VideoCodec::H264,
                    width,
                    height,
                    flags: ef.wire_flags(),
                    is_keyframe: ef.is_keyframe,
                    parameter_sets: if ef.is_keyframe {
                        Bytes::from(param_sets.clone())
                    } else {
                        Bytes::new()
                    },
                    display_numeric_id: 0,
                    display_rotation: 0,
                    topology_epoch: 1,
                    data: ef.data,
                    encode_us: ef.encode_us,
                };
                if enc_tx.blocking_send(out).is_err() {
                    break;
                }
            }
            let frame_interval_ms = (1000u64 / fps.max(1) as u64).max(1);
            std::thread::sleep(Duration::from_millis(frame_interval_ms));
        }
        Ok(())
    });

    let vcfg = cfg_rx.await?;

    // 2. Setup Controller Decode + Offscreen GPU Render thread
    let (rx_frame_tx, mut rx_frame_rx) = mpsc::channel::<(DecodedReadyFrame, u64)>(32);
    let traces_ctrl = Arc::clone(&traces);
    let (done_tx, done_rx) = oneshot::channel::<Result<Vec<RenderedSample>>>();

    let decode_thread = std::thread::spawn(move || {
        let res = (|| -> Result<Vec<RenderedSample>> {
            let (device, context) = create_d3d11_video_device()?;
            println!("控制端 D3D11 解码/渲染设备: {}", active_adapter_name(&device));
            let mut dec = MfHardwareDecoder::new(
                device.clone(),
                context.clone(),
                VideoCodec::H264,
                width,
                height,
            )?;
            println!("控制端解码器: {} (D3D11VA={})", dec.decoder_name(), dec.is_d3d11va());
            let mut pipeline = Nv12Bt709CasPipeline::new(device.clone(), context.clone())?;
            let (rtv, gpu_fence) = create_offscreen_rtv(&device, width, height)?;
            let rect = compute_video_rect(width, height, width, height, NativeDisplayFit::Fit);

            let mut samples = Vec::new();
            while let Some((ready, rx_us)) = rx_frame_rx.blocking_recv() {
                if let Some(gpu_frame) = dec.decode(&ready.payload, ready.width, ready.height)? {
                    let dec_done_us = base_instant.elapsed().as_micros() as u64;
                    pipeline.draw_nv12_to_rtv(
                        &gpu_frame.nv12_texture,
                        gpu_frame.width,
                        gpu_frame.height,
                        &rtv,
                        rect,
                        0.35,
                        false,
                    )?;
                    wait_gpu_done(&context, &gpu_fence);
                    let render_done_us = base_instant.elapsed().as_micros() as u64;

                    if let Some(tr) = traces_ctrl.lock().get(&ready.frame_id).cloned() {
                        samples.push(RenderedSample {
                            frame_id: ready.frame_id,
                            encode_ms: (tr.encode_done_us.saturating_sub(tr.capture_us)) as f64 / 1000.0,
                            net_ms: (rx_us.saturating_sub(tr.encode_done_us)) as f64 / 1000.0,
                            decode_ms: (dec_done_us.saturating_sub(rx_us)) as f64 / 1000.0,
                            render_ms: (render_done_us.saturating_sub(dec_done_us)) as f64 / 1000.0,
                            total_ms: (render_done_us.saturating_sub(tr.capture_us)) as f64 / 1000.0,
                            zero_copy_gpu: gpu_frame.zero_copy_gpu,
                        });
                    }
                }
            }
            Ok(samples)
        })();
        let _ = done_tx.send(res);
    });

    // 3. Configure VideoRxPipeline + ConfigAckGate
    let mut rx_pipe = VideoRxPipeline::new(VideoRxConfig::default());
    let ack = rx_pipe.apply_video_config(vcfg, 1, "D3D11VA", true);
    anyhow::ensure!(ack.accepted);
    let gate = ConfigAckGate::new();
    gate.mark_config_sent(1);
    gate.on_ack(1, true);

    // 4. Spawn Controller packet receivers (uni short stream + datagram)
    let (pkt_tx, mut pkt_rx) = mpsc::channel::<(Bytes, bool)>(256);
    let pkt_tx_uni = pkt_tx.clone();
    let ctrl_conn_uni = ctrl_conn.clone();
    let uni_task = tokio::spawn(async move {
        loop {
            match ctrl_conn_uni.accept_uni_with_header().await {
                Ok((hdr, recv)) if hdr.channel == ChannelId::Video => {
                    let tx = pkt_tx_uni.clone();
                    tokio::spawn(async move {
                        if let Ok(pkt) = rd_network::stream::recv_video_short_stream(
                            recv,
                            4 * 1024 * 1024,
                            Duration::from_secs(2),
                        )
                        .await
                        {
                            let _ = tx.send((pkt, true)).await;
                        }
                    });
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    });

    let pkt_tx_dg = pkt_tx;
    let ctrl_conn_dg = ctrl_conn.clone();
    let dg_task = tokio::spawn(async move {
        while let Ok(pkt) = ctrl_conn_dg.read_datagram().await {
            if pkt_tx_dg.send((pkt, false)).await.is_err() {
                break;
            }
        }
    });

    // 5. Async RX reassembly task
    let rx_task = tokio::spawn(async move {
        while let Some((pkt, from_short_stream)) = pkt_rx.recv().await {
            let out = rx_pipe.on_incoming_packet(&pkt, from_short_stream);
            if let Some(frame) = out.frame {
                let rx_us = base_instant.elapsed().as_micros() as u64;
                if rx_frame_tx.send((frame, rx_us)).await.is_err() {
                    break;
                }
            }
        }
        rx_pipe.stats().clone()
    });

    // 6. Async TX sender loop (uses tracked hybrid TX with dynamic deadlines & IDR cancellation)
    let limiter = Arc::new(Semaphore::new(4));
    let tracker = Arc::new(VideoShortStreamTracker::default());
    let tx_opts = VideoTxOptions {
        rtt_ms: 10.0,
        target_bitrate_kbps: bitrate_kbps,
        max_datagram_frags_per_pframe: if bitrate_kbps < 500 { 3 } else { 24 },
        await_idr_peer_ack: true,
    };
    let mut tx_stats = VideoTxStats::default();
    while let Some(out_frame) = enc_rx.recv().await {
        let _ = send_encoded_frame_hybrid_tracked(
            &host_conn,
            1,
            &out_frame,
            &limiter,
            &tracker,
            tx_opts,
            &mut tx_stats,
            Some(&gate),
        )
        .await;
    }

    // Drain in-flight packets cleanly
    tokio::time::sleep(Duration::from_millis(200)).await;
    let path_snap = watcher.latest();

    uni_task.abort();
    dg_task.abort();
    host_net.disconnect(&host_conn, "done");
    ctrl_net.disconnect(&ctrl_conn, "done");
    let rx_stats = rx_task.await?;
    let mut samples = done_rx.await??;
    encode_thread.join().map_err(|_| anyhow!("encode thread panic"))??;
    decode_thread.join().map_err(|_| anyhow!("decode thread panic"))?;

    // Skip warmup frames
    if samples.len() > warmup {
        samples.drain(0..warmup);
    }

    println!("------------------------------------------------------------");
    println!(
        "Iroh 路径: {:?} | 远端={} | Relay占比={:.1}%",
        path_snap.active_path_kind,
        path_snap.selected_remote_addr,
        path_snap.relay_traffic_ratio * 100.0
    );
    println!(
        "TX统计: IDR={} P-Datagram={} P-Fallback={} | RX统计: 收帧={} 完整丢帧={} 参考链丢帧={}",
        tx_stats.keyframes_sent,
        tx_stats.pframes_sent_datagram,
        tx_stats.pframes_sent_stream_fallback,
        rx_stats.received_frames,
        rx_stats.dropped_incomplete_frames,
        rx_stats.dropped_ref_chain_frames
    );
    println!("有效统计样本数: {} 帧 (已剔除前 {} 热身帧)", samples.len(), warmup);

    let enc_v: Vec<f64> = samples.iter().map(|s| s.encode_ms).collect();
    let net_v: Vec<f64> = samples.iter().map(|s| s.net_ms).collect();
    let dec_v: Vec<f64> = samples.iter().map(|s| s.decode_ms).collect();
    let ren_v: Vec<f64> = samples.iter().map(|s| s.render_ms).collect();
    let tot_v: Vec<f64> = samples.iter().map(|s| s.total_ms).collect();
    let zc_pct = if samples.is_empty() {
        0.0
    } else {
        samples.iter().filter(|s| s.zero_copy_gpu).count() as f64 / samples.len() as f64 * 100.0
    };

    stats_line("1. Encode (HLSL+MFT)", &enc_v);
    stats_line("2. Iroh QUIC + RX", &net_v);
    stats_line("3. Decode (D3D11VA)", &dec_v);
    stats_line("4. Render (BT709+CAS)", &ren_v);
    stats_line("端到端总延迟 (E2E)", &tot_v);
    println!("D3D11VA 零拷贝 GPU 帧占比: {:.1}% (样本 frame_id range: {}..={})",
        zc_pct,
        samples.first().map(|s| s.frame_id).unwrap_or(0),
        samples.last().map(|s| s.frame_id).unwrap_or(0)
    );

    host_net.shutdown().await;
    ctrl_net.shutdown().await;
    Ok(())
}
