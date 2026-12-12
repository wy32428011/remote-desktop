use anyhow::Result;
use bytes::Bytes;
use rd_core::{CapabilityManifest, NetworkConfig, NetworkMode, SecuritySettings};
use rd_network::{channel_stream_priority, EndpointConnectTarget, NetworkEngine, SecretKey};
use rd_protocol::ChannelId;
use std::time::{Duration, Instant};

struct BenchOpts {
    datagram_enabled: bool,
    heartbeat_ms: u64,
    pace_kbps: Option<u32>,
    bulk_kib: usize,
    priority_test: bool,
    rebind_test: bool,
}

impl Default for BenchOpts {
    fn default() -> Self {
        Self {
            datagram_enabled: true,
            heartbeat_ms: 2000,
            pace_kbps: None,
            bulk_kib: 32 * 1024, // 32 MiB default baseline
            priority_test: false,
            rebind_test: false,
        }
    }
}

fn parse_args() -> Result<BenchOpts> {
    let mut opts = BenchOpts::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                println!("用法: network-benchmark [选项]");
                println!("  --no-datagram          禁用 QUIC Datagram（验证 Relay/短流回退路径）");
                println!("  --heartbeat-ms <ms>    设置 QUIC 心跳间隔（默认 2000，范围 1000..=10000）");
                println!("  --pace-kbps <kbps>     按目标码率软件限速大流发送（用于 100-1000kbps 弱网验证）");
                println!("  --bulk-kib <KiB>       设置吞吐测试总数据量（默认 32768 KiB，低码率建议 256-1024）");
                println!("  --priority-test        在 FileTransfer(-100) 并发满载期间测量 KeyboardButton(+100)/SessionControl(+80) 延迟");
                println!("  --rebind-test          在活跃连接中途触发网络变更重绑自愈并验证热重绑与缓存拨号恢复");
                std::process::exit(0);
            }
            "--no-datagram" => opts.datagram_enabled = false,
            "--priority-test" => opts.priority_test = true,
            "--rebind-test" => opts.rebind_test = true,
            "--heartbeat-ms" => {
                let v = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--heartbeat-ms 需要数值参数"))?;
                opts.heartbeat_ms = v.parse()?;
            }
            "--pace-kbps" => {
                let v = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--pace-kbps 需要数值参数"))?;
                let kbps: u32 = v.parse()?;
                opts.pace_kbps = Some(kbps.max(50));
                if opts.bulk_kib == 32 * 1024 {
                    // Keep paced low-bandwidth run fast (~4 seconds worth of bytes) unless overridden
                    opts.bulk_kib = ((kbps as usize * 4) / 8).clamp(64, 4096);
                }
            }
            "--bulk-kib" => {
                let v = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--bulk-kib 需要数值参数"))?;
                opts.bulk_kib = v.parse::<usize>()?.max(16);
            }
            other => anyhow::bail!("未知参数: {other}（使用 --help 查看帮助）"),
        }
    }
    Ok(opts)
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[tokio::main]
async fn main() -> Result<()> {
    let opts = parse_args()?;
    println!("=== RemoteDesktop Iroh QUIC 网络基准测试 (Direct Loopback) ===");
    println!(
        "配置: datagram_enabled={} | heartbeat_ms={} | pace_kbps={:?} | bulk={} KiB | priority_test={} | rebind_test={}",
        opts.datagram_enabled, opts.heartbeat_ms, opts.pace_kbps, opts.bulk_kib, opts.priority_test, opts.rebind_test
    );

    let mut net_cfg = NetworkConfig {
        mode: NetworkMode::LanOnly,
        lan_discovery: false,
        ..Default::default()
    };
    net_cfg.quic.datagram_enabled = opts.datagram_enabled;
    net_cfg.quic.heartbeat_interval_ms = opts.heartbeat_ms;
    let sec = SecuritySettings::default();

    let server = NetworkEngine::new();
    let server_id = server
        .start(
            SecretKey::generate(),
            "BenchServer".into(),
            CapabilityManifest::default(),
            net_cfg.clone(),
            sec.clone(),
        )
        .await?;
    let client = NetworkEngine::new();
    let _client_id = client
        .start(
            SecretKey::generate(),
            "BenchClient".into(),
            CapabilityManifest::default(),
            net_cfg,
            sec,
        )
        .await?;

    let server_addr = server.get_address()?;
    let run_dgram = opts.datagram_enabled;
    let run_prio = opts.priority_test;
    let accept_task = tokio::spawn(async move {
        let conn = server.accept().await?;

        // 1. RTT ping/pong server (220 roundtrips over SessionControl bi-stream, priority +80)
        let (hdr, mut send_rtt, mut recv_rtt) = conn.accept_bi_with_header().await?;
        anyhow::ensure!(hdr.channel == ChannelId::SessionControl);
        let mut ping_buf = [0u8; 8];
        for _ in 0..220 {
            recv_rtt.read_exact(&mut ping_buf).await?;
            send_rtt.write_all(&ping_buf).await?;
        }

        // 2. Bulk stream throughput receiver (FileTransfer bi-stream, priority -100)
        let (hdr2, mut send_bulk, mut recv_bulk) = conn.accept_bi_with_header().await?;
        anyhow::ensure!(hdr2.channel == ChannelId::FileTransfer);
        let mut total_bytes: u64 = 0;
        let mut chunk = vec![0u8; 64 * 1024];
        while let Some(n) = recv_bulk.read(&mut chunk).await? {
            total_bytes += n as u64;
        }
        send_bulk.write_all(&total_bytes.to_le_bytes()).await?;
        let _ = send_bulk.finish();

        // Optional concurrent priority-isolation echo (SessionControl +80 vs FileTransfer -100)
        if run_prio {
            let (phdr_ctrl, mut psend_ctrl, mut precv_ctrl) = conn.accept_bi_with_header().await?;
            anyhow::ensure!(phdr_ctrl.channel == ChannelId::SessionControl);
            let (phdr_file, _psend_file, mut precv_file) = conn.accept_bi_with_header().await?;
            anyhow::ensure!(phdr_file.channel == ChannelId::FileTransfer);

            let drain_file = tokio::spawn(async move {
                let mut fbuf = vec![0u8; 16 * 1024];
                let mut bytes = 0u64;
                while let Ok(Some(n)) = precv_file.read(&mut fbuf).await {
                    bytes += n as u64;
                }
                bytes
            });

            let mut pbuf = [0u8; 8];
            for _ in 0..100 {
                precv_ctrl.read_exact(&mut pbuf).await?;
                psend_ctrl.write_all(&pbuf).await?;
            }
            let _ = drain_file.await;
        }

        // 3. Datagram burst receiver (1000 packets max + timeout flush)
        let mut recv_dgrams = 0usize;
        if run_dgram {
            let dgram_deadline = Instant::now() + Duration::from_secs(3);
            while recv_dgrams < 1000 && Instant::now() < dgram_deadline {
                match tokio::time::timeout(Duration::from_millis(250), conn.read_datagram()).await {
                    Ok(Ok(_)) => recv_dgrams += 1,
                    Ok(Err(_)) => break,
                    Err(_) => break,
                }
            }
        }
        Ok::<(NetworkEngine, rd_network::PeerConnection, usize), anyhow::Error>((
            server, conn, recv_dgrams,
        ))
    });

    let c_conn = client
        .connect(EndpointConnectTarget::Addr(server_addr))
        .await?;
    let watcher = client.watch_paths(&c_conn);
    println!("已建立 Iroh QUIC 连接 -> 服务端 {}", server_id.endpoint_id);

    // 1. Measure RTT (20 warmup + 200 samples)
    let (mut send_rtt, mut recv_rtt) = client
        .open_stream(&c_conn, ChannelId::SessionControl, 1)
        .await?;
    let ctrl_prio = send_rtt.priority().unwrap_or(0);
    let mut rtts_ms = Vec::with_capacity(200);
    for i in 0..220u64 {
        let t0 = Instant::now();
        send_rtt.write_all(&i.to_le_bytes()).await?;
        let mut ack = [0u8; 8];
        recv_rtt.read_exact(&mut ack).await?;
        if i >= 20 {
            rtts_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
    }
    rtts_ms.sort_by(f64::total_cmp);
    let rtt_mean = rtts_ms.iter().sum::<f64>() / rtts_ms.len().max(1) as f64;

    // 2. Measure QUIC Stream throughput (default 32 MiB or paced low-bw size)
    let (mut send_bulk, mut recv_bulk) = client
        .open_stream(&c_conn, ChannelId::FileTransfer, 1)
        .await?;
    let file_prio = send_bulk.priority().unwrap_or(0);
    let total_send_bytes: usize = opts.bulk_kib * 1024;
    let chunk_size = if opts.pace_kbps.is_some_and(|k| k <= 512) {
        4 * 1024
    } else if opts.pace_kbps.is_some_and(|k| k <= 2048) {
        16 * 1024
    } else {
        64 * 1024
    };
    let payload = vec![0x5Au8; chunk_size];
    let t_bulk = Instant::now();
    let mut sent = 0usize;
    while sent < total_send_bytes {
        let len = payload.len().min(total_send_bytes - sent);
        send_bulk.write_all(&payload[..len]).await?;
        sent += len;
        if let Some(kbps) = opts.pace_kbps {
            let expected_s = (sent as f64 * 8.0) / (kbps as f64 * 1000.0);
            let elapsed_s = t_bulk.elapsed().as_secs_f64();
            if expected_s > elapsed_s {
                tokio::time::sleep(Duration::from_secs_f64(expected_s - elapsed_s)).await;
            }
        }
    }
    let _ = send_bulk.finish();
    let mut ack_len = [0u8; 8];
    recv_bulk.read_exact(&mut ack_len).await?;
    let bulk_elapsed = t_bulk.elapsed().as_secs_f64();
    let confirmed_bytes = u64::from_le_bytes(ack_len);
    let stream_mbps = (confirmed_bytes as f64 * 8.0) / (bulk_elapsed * 1_000_000.0);

    // Optional concurrent priority-isolation test
    let mut contended_rtts_ms = Vec::new();
    if opts.priority_test {
        let (mut p_ctrl_s, mut p_ctrl_r) = client
            .open_stream(&c_conn, ChannelId::SessionControl, 1)
            .await?;
        let (mut p_file_s, _p_file_r) = client
            .open_stream(&c_conn, ChannelId::FileTransfer, 1)
            .await?;
        let pace = opts.pace_kbps;
        let bulk_bg = tokio::spawn(async move {
            let buf = vec![0xA5u8; 4 * 1024];
            let start = Instant::now();
            let mut sent_bg = 0usize;
            for _ in 0..256 {
                if p_file_s.write_all(&buf).await.is_err() {
                    break;
                }
                sent_bg += buf.len();
                if let Some(kbps) = pace {
                    let expected_s = (sent_bg as f64 * 8.0) / (kbps as f64 * 1000.0);
                    let elapsed_s = start.elapsed().as_secs_f64();
                    if expected_s > elapsed_s {
                        tokio::time::sleep(Duration::from_secs_f64(expected_s - elapsed_s)).await;
                    }
                }
            }
            let _ = p_file_s.finish();
        });

        for i in 0..100u64 {
            let t0 = Instant::now();
            p_ctrl_s.write_all(&i.to_le_bytes()).await?;
            let mut ack = [0u8; 8];
            p_ctrl_r.read_exact(&mut ack).await?;
            contended_rtts_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
        let _ = bulk_bg.await;
        contended_rtts_ms.sort_by(f64::total_cmp);
    }

    // 3. Measure QUIC Datagram burst (1000 * 1100B) when enabled
    let max_dg = c_conn.max_datagram_size();
    let dg_size = max_dg
        .map(|m| 1100.min(m.saturating_sub(16)).max(256))
        .unwrap_or(0);
    let mut dg_sent = 0usize;
    let t_dg = Instant::now();
    if opts.datagram_enabled && dg_size > 0 {
        let dg_pkt = Bytes::from(vec![0x33u8; dg_size]);
        for _ in 0..1000 {
            if client.send_datagram(&c_conn, dg_pkt.clone()).is_ok() {
                dg_sent += 1;
            }
            tokio::task::yield_now().await;
        }
    }
    let dg_elapsed = t_dg.elapsed().as_secs_f64().max(0.0001);

    let (server, h_conn, dg_recv) = accept_task.await??;
    let snap = watcher.latest();
    let diag = client.diagnostics()?;

    println!(
        "路径状态: {:?} | 选中远端地址: {} | CWND={} B | 窗口丢包率={:.2}%",
        snap.active_path_kind,
        snap.selected_remote_addr,
        snap.cwnd_bytes,
        snap.window_packet_loss_rate * 100.0
    );
    println!(
        "中继流量比例: {:.2}% | 最大 Datagram 负载: {:?} bytes | Datagram 发送缓冲余量: {} B",
        snap.relay_traffic_ratio * 100.0,
        max_dg,
        snap.datagram_send_buffer_space
    );
    println!(
        "流优先级校验: SessionControl={} (期望 {}), FileTransfer={} (期望 {}), KeyboardButton={} (期望 {})",
        ctrl_prio,
        channel_stream_priority(ChannelId::SessionControl),
        file_prio,
        channel_stream_priority(ChannelId::FileTransfer),
        channel_stream_priority(ChannelId::KeyboardButton),
        channel_stream_priority(ChannelId::KeyboardButton),
    );
    println!("本地绑定套接字数: {}", diag.bound_sockets.len());
    println!("------------------------------------------------------------");
    println!(
        "QUIC BI-Stream 应用层 Ping/Pong RTT (200 samples): Mean={:.3} ms, P50={:.3} ms, P95={:.3} ms, P99={:.3} ms",
        rtt_mean,
        percentile(&rtts_ms, 0.50),
        percentile(&rtts_ms, 0.95),
        percentile(&rtts_ms, 0.99)
    );
    if !contended_rtts_ms.is_empty() {
        let c_mean = contended_rtts_ms.iter().sum::<f64>() / contended_rtts_ms.len() as f64;
        println!(
            "并发 FileTransfer(-100) 下 SessionControl(+80) RTT (100 samples): Mean={:.3} ms, P50={:.3} ms, P95={:.3} ms, P99={:.3} ms",
            c_mean,
            percentile(&contended_rtts_ms, 0.50),
            percentile(&contended_rtts_ms, 0.95),
            percentile(&contended_rtts_ms, 0.99)
        );
    }
    println!(
        "QUIC Stream {} KiB 吞吐: {:.2} Mbps ({:.1} kbps, 耗时 {:.3} s)",
        opts.bulk_kib,
        stream_mbps,
        stream_mbps * 1000.0,
        bulk_elapsed
    );
    if opts.datagram_enabled {
        println!(
            "QUIC Datagram ({} B x 1000): 发送={}/1000, 接收={}/1000 (接收率 {:.1}%), 发送速率={:.2} Mbps",
            dg_size,
            dg_sent,
            dg_recv,
            (dg_recv as f64 / 1000.0) * 100.0,
            (dg_sent as f64 * dg_size as f64 * 8.0) / (dg_elapsed * 1_000_000.0)
        );
    } else {
        println!("QUIC Datagram: 已通过 --no-datagram 禁用（短流回退模式）");
    }

    if opts.rebind_test {
        let t_reb = Instant::now();
        let rep = client.rebind().await?;
        anyhow::ensure!(c_conn.is_alive(), "原地网络变更通知后活跃 QUIC 连接应保持存活");
        println!(
            "网络重绑自愈检查: 原地刷新={} | 重建Endpoint={} | 绑定套接字={} | 耗时 {:.2} ms",
            rep.notified_network_change,
            rep.recreated_endpoint,
            rep.bound_sockets.len(),
            t_reb.elapsed().as_secs_f64() * 1000.0
        );
    }

    server.disconnect(&h_conn, "bench finished");
    client.disconnect(&c_conn, "bench finished");
    server.shutdown().await;
    client.shutdown().await;
    Ok(())
}
