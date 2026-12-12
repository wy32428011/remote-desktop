pub mod pipeline_host;
pub mod rx;
pub mod tx;

pub use pipeline_host::{
    HostCaptureEncodeHandle, HostVideoPipelineConfig, HostVideoStats, OutgoingEncodedVideoFrame,
    MAX_PIPELINE_BITRATE_KBPS, MAX_PIPELINE_FPS, MIN_PIPELINE_BITRATE_KBPS, MIN_PIPELINE_FPS,
};
pub use rx::{DecodedReadyFrame, VideoRxConfig, VideoRxOutcome, VideoRxPipeline, VideoRxStats};
pub use tx::{
    compute_datagram_max_age, compute_idr_stream_deadline, compute_pframe_stream_deadline,
    send_encoded_frame_hybrid, send_encoded_frame_hybrid_tracked, ConfigAckGate, VideoTxOptions,
    VideoTxOutcome, VideoTxStats, DEFAULT_MAX_DATAGRAM_FRAGS_PER_PFRAME,
};

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use rd_core::VideoCodec;
    use rd_network::{EndpointConnectTarget, NetworkEngine};
    use rd_protocol::{pb, ChannelId, VIDEO_FLAG_KEYFRAME};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::Semaphore;

    #[test]
    fn rx_pipeline_drops_pframes_until_clean_idr_and_detects_gaps() {
        let mut rx = VideoRxPipeline::new(VideoRxConfig {
            keyframe_request_cooldown: Duration::from_millis(10),
            ..Default::default()
        });
        let vcfg = pb::VideoConfig {
            config_id: 1,
            codec: "h264".into(),
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_kbps: 4000,
            parameter_sets: vec![0, 0, 0, 1, 0x67, 0x42],
            ..Default::default()
        };
        let ack = rx.apply_video_config(vcfg, 7, "test-dec", false);
        assert!(ack.accepted);

        // 1. P-frame arriving before initial IDR must be dropped and trigger RequestKeyframe
        let p1 = rd_protocol::VideoFragmenter::encode_single_stream_frame(
            7,
            1,
            10,
            1000,
            0,
            &[0, 0, 0, 1, 0x41, 0x9a],
        )
        .unwrap();
        let out1 = rx.on_incoming_packet(&p1, true);
        assert!(out1.frame.is_none());
        assert!(out1.request_keyframe.is_some());

        // 2. Clean IDR unlocks reference chain and prepends parameter sets once
        let idr = rd_protocol::VideoFragmenter::encode_single_stream_frame(
            7,
            1,
            11,
            2000,
            VIDEO_FLAG_KEYFRAME,
            &[0, 0, 0, 1, 0x65, 0x88],
        )
        .unwrap();
        let out2 = rx.on_incoming_packet(&idr, true);
        let ready_idr = out2.frame.expect("IDR should pass");
        assert!(ready_idr.is_keyframe);
        assert!(ready_idr.payload.starts_with(&[0, 0, 0, 1, 0x67, 0x42]));

        // 3. Contiguous P-frame (12) passes cleanly
        let p12 = rd_protocol::VideoFragmenter::encode_single_stream_frame(
            7,
            1,
            12,
            3000,
            0,
            &[0, 0, 0, 1, 0x41, 0x9b],
        )
        .unwrap();
        assert!(rx.on_incoming_packet(&p12, false).frame.is_some());

        // 4. Gap P-frame (14 skipped 13) breaks ref chain -> dropped and requests IDR
        std::thread::sleep(Duration::from_millis(15));
        let p14 = rd_protocol::VideoFragmenter::encode_single_stream_frame(
            7,
            1,
            14,
            4000,
            0,
            &[0, 0, 0, 1, 0x41, 0x9c],
        )
        .unwrap();
        let out4 = rx.on_incoming_packet(&p14, false);
        assert!(out4.frame.is_none());
        assert!(out4.request_keyframe.is_some());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hybrid_video_tx_rx_loopback_over_iroh_quic() {
        let net_cfg = rd_core::NetworkConfig {
            mode: rd_core::NetworkMode::LanOnly,
            lan_discovery: false,
            ..Default::default()
        };
        let sec = rd_core::SecuritySettings::default();

        let host_net = NetworkEngine::new();
        let host_id = host_net
            .start(
                rd_network::SecretKey::generate(),
                "Host".into(),
                Default::default(),
                net_cfg.clone(),
                sec.clone(),
            )
            .await
            .unwrap();
        let host_addr = host_net.get_address().unwrap();

        let ctrl_net = NetworkEngine::new();
        ctrl_net
            .start(
                rd_network::SecretKey::generate(),
                "Ctrl".into(),
                Default::default(),
                net_cfg,
                sec,
            )
            .await
            .unwrap();

        let (host_conn_res, ctrl_conn_res) = tokio::join!(
            host_net.accept(),
            ctrl_net.connect(EndpointConnectTarget::Addr(host_addr))
        );
        let host_conn = host_conn_res.expect("host accept");
        let ctrl_conn = ctrl_conn_res.expect("ctrl connect");
        assert_eq!(ctrl_conn.remote_endpoint_id(), host_id.endpoint_id);

        let gate = ConfigAckGate::new();
        gate.mark_config_sent(1);
        gate.on_ack(1, true);

        let mut rx_pipe = VideoRxPipeline::new(VideoRxConfig::default());
        let vcfg = pb::VideoConfig {
            config_id: 1,
            codec: "h264".into(),
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 8000,
            parameter_sets: vec![0, 0, 0, 1, 0x67, 0x42],
            ..Default::default()
        };
        assert!(rx_pipe.apply_video_config(vcfg, 1, "mock", true).accepted);

        let idr = OutgoingEncodedVideoFrame {
            config_id: 1,
            frame_id: 1,
            capture_timestamp: 1000,
            codec: VideoCodec::H264,
            width: 1920,
            height: 1080,
            flags: VIDEO_FLAG_KEYFRAME,
            is_keyframe: true,
            parameter_sets: Bytes::from_static(&[0, 0, 0, 1, 0x67, 0x42]),
            display_numeric_id: 0,
            display_rotation: 0,
            topology_epoch: 1,
            data: Bytes::from(vec![0, 0, 0, 1, 0x65, 0x88, 1, 2, 3]),
            encode_us: 1500,
        };
        let p2 = OutgoingEncodedVideoFrame {
            config_id: 1,
            frame_id: 2,
            capture_timestamp: 17666,
            codec: VideoCodec::H264,
            width: 1920,
            height: 1080,
            flags: 0,
            is_keyframe: false,
            parameter_sets: Bytes::new(),
            display_numeric_id: 0,
            display_rotation: 0,
            topology_epoch: 1,
            data: Bytes::from(vec![0xAA; 3200]), // multi-fragment datagram
            encode_us: 900,
        };

        let limiter = Arc::new(Semaphore::new(4));
        let mut tx_stats = VideoTxStats::default();
        send_encoded_frame_hybrid(&host_conn, 1, &idr, &limiter, &mut tx_stats, Some(&gate))
            .await
            .unwrap();
        assert_eq!(tx_stats.keyframes_sent, 1);

        let mut got_kf = false;
        let deadline_kf = tokio::time::Instant::now() + Duration::from_secs(3);
        while !got_kf && tokio::time::Instant::now() < deadline_kf {
            tokio::select! {
                Ok((hdr, recv)) = ctrl_conn.accept_uni_with_header() => {
                    if hdr.channel == ChannelId::Video {
                        let pkt = rd_network::stream::recv_video_short_stream(recv, 4*1024*1024, Duration::from_secs(1)).await.unwrap();
                        if let Some(f) = rx_pipe.on_incoming_packet(&pkt, true).frame {
                            if f.frame_id == 1 { got_kf = true; }
                        }
                    }
                }
                _ = tokio::time::sleep_until(deadline_kf) => break,
            }
        }
        assert!(got_kf, "must receive IDR short-stream first");

        send_encoded_frame_hybrid(&host_conn, 1, &p2, &limiter, &mut tx_stats, Some(&gate))
            .await
            .unwrap();
        assert_eq!(tx_stats.pframes_sent_datagram + tx_stats.pframes_sent_stream_fallback, 1);

        let mut got_p2 = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while !got_p2 && tokio::time::Instant::now() < deadline {
            tokio::select! {
                Ok((hdr, recv)) = ctrl_conn.accept_uni_with_header() => {
                    if hdr.channel == ChannelId::Video {
                        let pkt = rd_network::stream::recv_video_short_stream(recv, 4*1024*1024, Duration::from_secs(1)).await.unwrap();
                        if let Some(f) = rx_pipe.on_incoming_packet(&pkt, true).frame {
                            if f.frame_id == 2 { got_p2 = true; }
                        }
                    }
                }
                Ok(dg) = ctrl_conn.read_datagram() => {
                    if let Some(f) = rx_pipe.on_incoming_packet(&dg, false).frame {
                        if f.frame_id == 2 { got_p2 = true; }
                    }
                }
                _ = tokio::time::sleep_until(deadline) => break,
            }
        }
        assert!(got_kf && got_p2, "must receive both IDR short-stream and multi-fragment P2");

        let _ = host_net.shutdown().await;
        let _ = ctrl_net.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn host_pipeline_preserves_initial_idr_and_honors_keyframe_request() {
        let handle = HostCaptureEncodeHandle::start(HostVideoPipelineConfig {
            capture_backend: "synthetic".into(),
            width: 640,
            height: 360,
            fps: 30,
            bitrate_kbps: 2000,
            ..Default::default()
        })
        .expect("start synthetic host pipeline");

        // Wait while several frames are encoded without draining next_output();
        // PendingOutputQueue must NEVER evict the initial IDR keyframe.
        tokio::time::sleep(Duration::from_millis(350)).await;

        let mut saw_cfg = false;
        let mut saw_idr = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !(saw_cfg && saw_idr) && tokio::time::Instant::now() < deadline {
            if let Ok((cfg_opt, frame_opt)) =
                tokio::time::timeout(Duration::from_millis(200), handle.next_output()).await
            {
                if cfg_opt.is_some() {
                    saw_cfg = true;
                }
                if let Some(f) = frame_opt {
                    if f.is_keyframe {
                        saw_idr = true;
                    }
                }
            }
        }
        assert!(saw_cfg, "must emit initial VideoConfig");
        assert!(saw_idr, "must preserve and deliver initial IDR keyframe even after startup burst");

        // Request an on-demand keyframe and confirm another IDR arrives promptly.
        handle.request_keyframe();
        let mut saw_recovery_idr = false;
        let deadline2 = tokio::time::Instant::now() + Duration::from_secs(2);
        while !saw_recovery_idr && tokio::time::Instant::now() < deadline2 {
            if let Ok((_, Some(f))) =
                tokio::time::timeout(Duration::from_millis(200), handle.next_output()).await
            {
                if f.is_keyframe {
                    saw_recovery_idr = true;
                }
            }
        }
        assert!(saw_recovery_idr, "request_keyframe must promptly emit a fresh IDR");
        handle.stop();
    }

    #[test]
    fn rx_pipeline_tick_requests_idr_if_initial_idr_never_arrives() {
        let mut rx = VideoRxPipeline::new(VideoRxConfig {
            keyframe_request_cooldown: Duration::from_millis(10),
            ..Default::default()
        });
        let vcfg = pb::VideoConfig {
            config_id: 1,
            codec: "h264".into(),
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_kbps: 4000,
            ..Default::default()
        };
        assert!(rx.apply_video_config(vcfg, 1, "test-dec", false).accepted);
        assert!(rx.tick().is_none());
        std::thread::sleep(Duration::from_millis(480));
        let req = rx
            .tick()
            .expect("must actively request IDR if none arrived after VideoConfig");
        assert_eq!(req.config_id, 1);
    }

    #[test]
    fn tx_deadlines_scale_for_low_bandwidth_and_high_rtt() {
        // Low RTT + high bitrate -> floor 250ms
        assert_eq!(
            compute_pframe_stream_deadline(20.0, 4_000, 4_000),
            Duration::from_millis(250)
        );
        // 200ms RTT + 150kbps + 4KB P-frame: 400ms + 213ms = 613ms
        let d = compute_pframe_stream_deadline(200.0, 150, 4_000);
        assert!(d >= Duration::from_millis(600) && d <= Duration::from_millis(630));
        // IDR at 100kbps, 40KB -> 3*200 + 3200*1.5 + 1500 = 6900ms
        let idr_d = compute_idr_stream_deadline(200.0, 100, 40_000);
        assert!(idr_d >= Duration::from_millis(6_500));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn host_pipeline_fps_and_bitrate_changes_avoid_reconfigure_and_preserve_low_bitrate() {
        let handle = HostCaptureEncodeHandle::start(HostVideoPipelineConfig {
            capture_backend: "synthetic".into(),
            width: 640,
            height: 360,
            fps: 30,
            bitrate_kbps: 2_000,
            ..Default::default()
        })
        .expect("start synthetic host pipeline");

        let gate = Arc::new(ConfigAckGate::new());
        gate.mark_config_sent(1);
        handle.set_config_ack_gate(Arc::clone(&gate));

        // Drain initial config and initial IDR
        let mut saw_idr = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while !saw_idr && tokio::time::Instant::now() < deadline {
            if let Ok((cfg_opt, frame_opt)) =
                tokio::time::timeout(Duration::from_millis(200), handle.next_output()).await
            {
                if let Some(c) = cfg_opt {
                    gate.mark_config_sent(c.config_id);
                }
                if let Some(f) = frame_opt {
                    if f.is_keyframe {
                        saw_idr = true;
                    }
                }
            }
        }
        assert!(saw_idr, "must emit initial IDR");

        // While ConfigAckGate is NOT acked yet, encoder must pause P-frames so frame_id stays contiguous!
        tokio::time::sleep(Duration::from_millis(120)).await;
        let first_cfg_id = handle.active_config_id();

        // Acknowledge config 1 -> next P-frame must arrive with NO gap
        gate.on_ack(first_cfg_id, true);
        let mut pframes = Vec::new();
        let deadline_p = tokio::time::Instant::now() + Duration::from_secs(2);
        while pframes.len() < 2 && tokio::time::Instant::now() < deadline_p {
            if let Ok((_, Some(f))) =
                tokio::time::timeout(Duration::from_millis(200), handle.next_output()).await
            {
                if !f.is_keyframe {
                    pframes.push(f.frame_id);
                }
            }
        }
        assert!(
            pframes.len() >= 2 && pframes[1] == pframes[0] + 1,
            "P-frames after VideoConfigAck must be contiguous: {pframes:?}"
        );

        // Lower bitrate to 120kbps and FPS to 5 via set_quality (SAME resolution 640x360):
        // Must NOT bump active_config_id or tear down MFT!
        handle.set_bitrate_kbps(120);
        handle.set_quality(640, 360, 5, 120);
        handle.set_network_feedback(180.0, 120, 4, true);
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(
            handle.active_config_id(),
            first_cfg_id,
            "pure FPS/bitrate change must NOT trigger MFT reconfigure or bump config_id"
        );
        let st = handle.stats();
        assert_eq!(st.target_fps, 5);
        assert_eq!(st.bitrate_kbps, 120);
        assert_eq!(handle.tx_options().max_datagram_frags_per_pframe, 4);

        // Flush stale frames and verify queue age & ref-chain break signaling work cleanly
        handle.flush_stale_frames();
        assert!(handle.send_queue_age_ms() >= 0.0);
        handle.notify_tx_ref_chain_broken();
        assert!(handle.is_dropping_pframes_until_idr());

        handle.stop();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn host_pipeline_delivers_deferred_recovery_idr_even_when_break_occurs_inside_cooldown() {
        let handle = HostCaptureEncodeHandle::start(HostVideoPipelineConfig {
            capture_backend: "synthetic".into(),
            width: 640,
            height: 360,
            fps: 30,
            bitrate_kbps: 2_000,
            ..Default::default()
        })
        .expect("start synthetic host pipeline");

        // Trigger an explicit keyframe to arm `last_kf_request_at = Instant::now()`, then drain initial IDR
        handle.request_keyframe();
        let mut saw_first_idr = false;
        let dl1 = tokio::time::Instant::now() + Duration::from_secs(2);
        while !saw_first_idr && tokio::time::Instant::now() < dl1 {
            if let Ok((_, Some(f))) =
                tokio::time::timeout(Duration::from_millis(150), handle.next_output()).await
            {
                if f.is_keyframe {
                    saw_first_idr = true;
                }
            }
        }
        assert!(saw_first_idr);

        // Immediately break ref chain (< 400ms cooldown): request is throttled initially,
        // halts doomed P-frames, and MUST automatically emit a recovery IDR once cooldown elapses!
        handle.notify_tx_ref_chain_broken();
        assert!(handle.is_dropping_pframes_until_idr());

        let mut saw_recovery_idr = false;
        let dl2 = tokio::time::Instant::now() + Duration::from_millis(1500);
        while !saw_recovery_idr && tokio::time::Instant::now() < dl2 {
            if let Ok((_, Some(f))) =
                tokio::time::timeout(Duration::from_millis(150), handle.next_output()).await
            {
                assert!(
                    f.is_keyframe,
                    "no doomed P-frame may escape while waiting for deferred recovery IDR"
                );
                saw_recovery_idr = true;
            }
        }
        assert!(
            saw_recovery_idr,
            "throttled ref-chain break must still automatically deliver recovery IDR after cooldown"
        );
        assert!(!handle.is_dropping_pframes_until_idr());

        handle.stop();
    }
}
