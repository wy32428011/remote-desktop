use anyhow::Result;
use bytes::Bytes;
use rd_core::{CapabilityManifest, NetworkConfig, NetworkMode, SecuritySettings};
use rd_network::{EndpointConnectTarget, NetworkEngine, SecretKey};
use rd_protocol::ChannelId;
use std::time::{Duration, Instant};

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[tokio::main]
async fn main() -> Result<()> {
    println!("=== RemoteDesktop Iroh QUIC 网络基准测试 (Direct Loopback) ===");

    let net_cfg = NetworkConfig {
        mode: NetworkMode::LanOnly,
        lan_discovery: false,
        ..Default::default()
    };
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
    let accept_task = tokio::spawn(async move {
        let conn = server.accept().await?;

        // 1. RTT ping/pong server (200 roundtrips over bi-stream)
        let (hdr, mut send_rtt, mut recv_rtt) = conn.accept_bi_with_header().await?;
        anyhow::ensure!(hdr.channel == ChannelId::SessionControl);
        let mut ping_buf = [0u8; 8];
        for _ in 0..220 {
            recv_rtt.read_exact(&mut ping_buf).await?;
            send_rtt.write_all(&ping_buf).await?;
        }

        // 2. Bulk stream throughput receiver (32 MiB)
        let (hdr2, mut send_bulk, mut recv_bulk) = conn.accept_bi_with_header().await?;
        anyhow::ensure!(hdr2.channel == ChannelId::FileTransfer);
        let mut total_bytes: u64 = 0;
        let mut chunk = vec![0u8; 64 * 1024];
        while let Some(n) = recv_bulk.read(&mut chunk).await? {
            total_bytes += n as u64;
        }
        send_bulk.write_all(&total_bytes.to_le_bytes()).await?;
        let _ = send_bulk.finish();

        // 3. Datagram burst receiver (1000 packets max + timeout flush)
        let mut recv_dgrams = 0usize;
        let dgram_deadline = Instant::now() + Duration::from_secs(3);
        while recv_dgrams < 1000 && Instant::now() < dgram_deadline {
            match tokio::time::timeout(Duration::from_millis(250), conn.read_datagram()).await {
                Ok(Ok(_)) => recv_dgrams += 1,
                Ok(Err(_)) => break,
                Err(_) => break,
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

    // 2. Measure QUIC Stream throughput (32 MiB)
    let (mut send_bulk, mut recv_bulk) = client
        .open_stream(&c_conn, ChannelId::FileTransfer, 1)
        .await?;
    let total_send_bytes: usize = 32 * 1024 * 1024;
    let payload = vec![0x5Au8; 64 * 1024];
    let t_bulk = Instant::now();
    let mut sent = 0usize;
    while sent < total_send_bytes {
        let len = payload.len().min(total_send_bytes - sent);
        send_bulk.write_all(&payload[..len]).await?;
        sent += len;
    }
    let _ = send_bulk.finish();
    let mut ack_len = [0u8; 8];
    recv_bulk.read_exact(&mut ack_len).await?;
    let bulk_elapsed = t_bulk.elapsed().as_secs_f64();
    let confirmed_bytes = u64::from_le_bytes(ack_len);
    let stream_mbps = (confirmed_bytes as f64 * 8.0) / (bulk_elapsed * 1_000_000.0);

    // 3. Measure QUIC Datagram burst (1000 * 1100B = 1.1 MB)
    let max_dg = c_conn.max_datagram_size().unwrap_or(1200);
    let dg_size = 1100.min(max_dg.saturating_sub(16)).max(256);
    let dg_pkt = Bytes::from(vec![0x33u8; dg_size]);
    let mut dg_sent = 0usize;
    let t_dg = Instant::now();
    for _ in 0..1000 {
        if client.send_datagram(&c_conn, dg_pkt.clone()).is_ok() {
            dg_sent += 1;
        }
        tokio::task::yield_now().await;
    }
    let dg_elapsed = t_dg.elapsed().as_secs_f64();

    let (server, h_conn, dg_recv) = accept_task.await??;
    let snap = watcher.latest();
    let diag = client.diagnostics()?;

    println!("路径状态: {:?} | 选中远端地址: {}", snap.active_path_kind, snap.selected_remote_addr);
    println!("中继流量比例: {:.2}% | 最大 Datagram 负载: {} bytes", snap.relay_traffic_ratio * 100.0, max_dg);
    println!("本地绑定套接字数: {}", diag.bound_sockets.len());
    println!("------------------------------------------------------------");
    println!(
        "QUIC BI-Stream 应用层 Ping/Pong RTT (200 samples): Mean={:.3} ms, P50={:.3} ms, P95={:.3} ms, P99={:.3} ms",
        rtt_mean,
        percentile(&rtts_ms, 0.50),
        percentile(&rtts_ms, 0.95),
        percentile(&rtts_ms, 0.99)
    );
    println!(
        "QUIC Stream 32 MiB 吞吐: {:.2} Mbps (耗时 {:.3} s)",
        stream_mbps, bulk_elapsed
    );
    println!(
        "QUIC Datagram ({} B x 1000): 发送={}/1000, 接收={}/1000 (接收率 {:.1}%), 发送速率={:.2} Mbps",
        dg_size,
        dg_sent,
        dg_recv,
        (dg_recv as f64 / 1000.0) * 100.0,
        (dg_sent as f64 * dg_size as f64 * 8.0) / (dg_elapsed * 1_000_000.0)
    );

    server.disconnect(&h_conn, "bench finished");
    client.disconnect(&c_conn, "bench finished");
    server.shutdown().await;
    client.shutdown().await;
    Ok(())
}
