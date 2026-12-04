pub mod engine;
pub mod limiter;
pub mod sandbox;

pub use engine::{
    compute_file_blake3, prepare_incoming_receive, prepare_outgoing_offer, recv_file_stream,
    send_file_stream, write_file_stream_to, IncomingTransferPlan, ProgressThrottler,
    TransferProgress, FILE_CHUNK_SIZE, PROGRESS_THROTTLE_INTERVAL,
};
pub use limiter::{
    dynamic_chunk_size_for_kbps, TransferRateLimiter, DEFAULT_REALTIME_YIELD_DURATION,
    FILE_CHUNK_SIZE_HIGH_BW, FILE_CHUNK_SIZE_LOW_BW, FILE_CHUNK_SIZE_MID_BW,
    MIN_NONZERO_BYTES_PER_SEC,
};
pub use sandbox::{make_part_path, resolve_safe_receive_path};

#[cfg(test)]
mod tests {
    use super::*;
    use rd_core::unix_ms;
    use rd_network::{EndpointConnectTarget, NetworkEngine};
    use rd_protocol::ChannelId;
    use rd_storage::Storage;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    #[test]
    fn sandbox_rejects_traversal_reserved_names_and_escape_attempts() {
        let root = std::env::temp_dir().join(format!("rd_sandbox_test_{}", unix_ms()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        assert!(resolve_safe_receive_path(&root, "../evil.exe").is_err());
        assert!(resolve_safe_receive_path(&root, "..\\evil.exe").is_err());
        assert!(resolve_safe_receive_path(&root, "C:\\Windows\\system.ini").is_err());
        assert!(resolve_safe_receive_path(&root, "sub/file.txt").is_err());
        assert!(resolve_safe_receive_path(&root, "CON").is_err());
        assert!(resolve_safe_receive_path(&root, "nul.txt").is_err());
        assert!(resolve_safe_receive_path(&root, "").is_err());
        assert!(resolve_safe_receive_path(&root, "report.pdf.") .is_err());

        let ok = resolve_safe_receive_path(&root, "archive_v1.zip").unwrap();
        assert_eq!(ok.file_name().unwrap().to_str().unwrap(), "archive_v1.zip");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn rate_limiter_throttles_and_pauses_on_zero_budget() {
        let limiter = TransferRateLimiter::new(0);
        let cancel = AtomicBool::new(false);
        let lim_ref = std::sync::Arc::new(limiter);
        let lim_t = lim_ref.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            lim_t.set_unlimited();
        });
        let t0 = Instant::now();
        lim_ref.wait_for_chunk(FILE_CHUNK_SIZE, &cancel).await.unwrap();
        assert!(t0.elapsed() >= Duration::from_millis(60));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chunked_resume_and_blake3_verification_over_iroh_channel_6() {
        let root = std::env::temp_dir().join(format!("rd_ft_e2e_{}", unix_ms()));
        let _ = std::fs::remove_dir_all(&root);
        let src_dir = root.join("src");
        let dst_dir = root.join("dst");
        let db_dir = root.join("db");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&dst_dir).unwrap();
        let storage = Storage::open(&db_dir).unwrap();

        let src_file = src_dir.join("payload.bin");
        let payload: Vec<u8> = (0..(220 * 1024)).map(|i| ((i * 31) % 251) as u8).collect();
        std::fs::write(&src_file, &payload).unwrap();

        let (offer1, hash) = prepare_outgoing_offer(&src_file, 101, true).unwrap();
        assert_eq!(offer1.total_bytes, payload.len() as u64);

        // Pre-seed a 96 KiB `.rdpart` + SQLite record to exercise real resume offset!
        let plan1 = prepare_incoming_receive(&dst_dir, Some(&storage), "peer-A", &offer1, 10_000_000)
            .unwrap();
        assert_eq!(plan1.resume_offset, 0);
        std::fs::write(&plan1.part_path, &payload[..96 * 1024]).unwrap();
        storage
            .upsert_file_transfer(&rd_storage::FileTransferRecord {
                transfer_id: plan1.record_key.clone(),
                peer_id: "peer-A".into(),
                file_name: "payload.bin".into(),
                direction: "download".into(),
                total_bytes: payload.len() as u64,
                hash: hex::encode(hash),
                offset: 96 * 1024,
                status: "paused".into(),
                updated_at: unix_ms() as i64,
            })
            .unwrap();

        // Next offer picks up the 96 KiB resume offset automatically
        let (offer2, _) = prepare_outgoing_offer(&src_file, 102, true).unwrap();
        let plan2 = prepare_incoming_receive(&dst_dir, Some(&storage), "peer-A", &offer2, 10_000_000)
            .unwrap();
        assert_eq!(plan2.resume_offset, 96 * 1024);

        let net_cfg = rd_core::NetworkConfig {
            mode: rd_core::NetworkMode::LanOnly,
            lan_discovery: false,
            ..Default::default()
        };
        let sec = rd_core::SecuritySettings::default();

        let host = NetworkEngine::new();
        host.start(
            rd_network::SecretKey::generate(),
            "Host".into(),
            Default::default(),
            net_cfg.clone(),
            sec.clone(),
        )
        .await
        .unwrap();
        let addr = host.get_address().unwrap();

        let client = NetworkEngine::new();
        client
            .start(
                rd_network::SecretKey::generate(),
                "Client".into(),
                Default::default(),
                net_cfg,
                sec,
            )
            .await
            .unwrap();

        let (h_conn, c_conn) = tokio::join!(
            host.accept(),
            client.connect(EndpointConnectTarget::Addr(addr))
        );
        let h_conn = h_conn.unwrap();
        let c_conn = c_conn.unwrap();

        let limiter = TransferRateLimiter::default();
        limiter.set_unlimited();
        let cancel = AtomicBool::new(false);

        let send_fut = send_file_stream(
            &c_conn,
            1,
            &src_file,
            offer2.transfer_id,
            plan2.resume_offset,
            offer2.total_bytes,
            &limiter,
            &cancel,
            |_| {},
        );
        let recv_fut = async {
            let (hdr, recv) = h_conn.accept_uni_with_header().await.unwrap();
            assert_eq!(hdr.channel, ChannelId::FileTransfer);
            recv_file_stream(recv, &plan2, Some(&storage), "peer-A", &cancel, |_| {}).await
        };

        let (s_res, r_res) = tokio::join!(send_fut, recv_fut);
        s_res.unwrap();
        let out_path = r_res.unwrap();
        assert_eq!(std::fs::read(&out_path).unwrap(), payload);
        assert!(!plan2.part_path.exists());

        host.shutdown().await;
        client.shutdown().await;
        drop(storage);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rate_limiter_allows_ultra_low_budgets_and_dynamic_chunk_sizes() {
        let limiter = TransferRateLimiter::new(0);
        assert!(limiter.is_paused());
        assert_eq!(limiter.budget_kbps(), 0);
        assert_eq!(limiter.recommended_chunk_size(), FILE_CHUNK_SIZE_LOW_BW);

        // 16 kbps (~2 KiB/s) must NOT be clamped up to 131 kbps anymore
        limiter.set_budget_kbps(16);
        assert!(!limiter.is_paused());
        assert_eq!(limiter.budget_bytes_per_sec(), 2_000);
        assert_eq!(limiter.budget_kbps(), 16);
        assert_eq!(limiter.recommended_chunk_size(), FILE_CHUNK_SIZE_LOW_BW);

        // Tiny non-zero budget floors cleanly at 1 KiB/s (~8 kbps)
        limiter.set_budget_kbps(1);
        assert_eq!(limiter.budget_bytes_per_sec(), MIN_NONZERO_BYTES_PER_SEC);
        assert_eq!(limiter.recommended_chunk_size(), FILE_CHUNK_SIZE_LOW_BW);

        // Mid bandwidth uses 16 KiB chunks; high bandwidth uses 64 KiB chunks
        limiter.set_budget_kbps(1024);
        assert_eq!(limiter.recommended_chunk_size(), FILE_CHUNK_SIZE_MID_BW);
        limiter.set_budget_kbps(4096);
        assert_eq!(limiter.recommended_chunk_size(), FILE_CHUNK_SIZE_HIGH_BW);

        // Adaptive disable ignores QoS budget changes while explicit pause still works
        limiter.set_adaptive_enabled(false);
        limiter.apply_qos_budget_kbps(64);
        assert_eq!(limiter.budget_kbps(), 4096);
        limiter.set_paused(true);
        assert!(limiter.is_paused());
        assert_eq!(limiter.recommended_chunk_size(), FILE_CHUNK_SIZE_LOW_BW);
    }

    #[tokio::test]
    async fn rate_limiter_yields_immediately_on_realtime_activity() {
        let limiter = TransferRateLimiter::default();
        limiter.set_unlimited();
        let cancel = AtomicBool::new(false);

        limiter.notify_realtime_activity_for(Duration::from_millis(90));
        assert!(limiter.is_yielding_to_realtime());
        let t0 = Instant::now();
        limiter
            .wait_for_chunk(FILE_CHUNK_SIZE_LOW_BW, &cancel)
            .await
            .unwrap();
        assert!(
            t0.elapsed() >= Duration::from_millis(70),
            "file transfer must yield while realtime input/control window is active"
        );
        assert!(!limiter.is_yielding_to_realtime());
    }

    struct RecordingWriter {
        writes: Vec<usize>,
        buf: Vec<u8>,
    }

    impl tokio::io::AsyncWrite for RecordingWriter {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            data: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            self.writes.push(data.len());
            self.buf.extend_from_slice(data);
            std::task::Poll::Ready(Ok(data.len()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn dynamic_small_chunks_and_progress_throttling_under_low_budget() {
        let root = std::env::temp_dir().join(format!("rd_ft_chunk_test_{}", unix_ms()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let src_file = root.join("sample.bin");
        let payload: Vec<u8> = (0..(24 * 1024)).map(|i| (i % 239) as u8).collect();
        std::fs::write(&src_file, &payload).unwrap();

        let limiter = TransferRateLimiter::new(512); // <= 512 kbps -> 4 KiB chunks
        let cancel = AtomicBool::new(false);
        let mut writer = RecordingWriter {
            writes: Vec::new(),
            buf: Vec::new(),
        };
        let mut progress_events = Vec::new();
        write_file_stream_to(
            &mut writer,
            &src_file,
            77,
            0,
            payload.len() as u64,
            &limiter,
            &cancel,
            |p| progress_events.push(p),
        )
        .await
        .unwrap();

        // First two writes are 8B transfer_id + 8B start_offset; data writes must all be <= 4 KiB
        assert!(writer.writes.len() >= 2 + 6);
        let data_writes = &writer.writes[2..];
        assert_eq!(data_writes.len(), 6);
        assert!(data_writes.iter().all(|&sz| sz == FILE_CHUNK_SIZE_LOW_BW));
        assert_eq!(&writer.buf[16..], payload.as_slice());

        // Progress callbacks must be throttled and ALWAYS include the terminal completed event
        assert!(!progress_events.is_empty());
        assert!(progress_events.last().unwrap().completed);
        assert_eq!(progress_events.last().unwrap().transferred_bytes, payload.len() as u64);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn progress_throttler_suppresses_bursts_and_always_emits_terminal() {
        let mut throttler = ProgressThrottler::new(Duration::from_millis(150));
        let t0 = Instant::now();
        assert!(throttler.should_emit_at(t0, false));
        assert!(!throttler.should_emit_at(t0 + Duration::from_millis(10), false));
        assert!(!throttler.should_emit_at(t0 + Duration::from_millis(149), false));
        assert!(throttler.should_emit_at(t0 + Duration::from_millis(150), false));
        // Terminal completion always passes even 1ms after prior emit
        assert!(throttler.should_emit_at(t0 + Duration::from_millis(151), true));
    }
}
