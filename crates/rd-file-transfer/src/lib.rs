pub mod engine;
pub mod limiter;
pub mod sandbox;

pub use engine::{
    compute_file_blake3, prepare_incoming_receive, prepare_outgoing_offer, recv_file_stream,
    send_file_stream, IncomingTransferPlan, TransferProgress, FILE_CHUNK_SIZE,
};
pub use limiter::TransferRateLimiter;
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
}
