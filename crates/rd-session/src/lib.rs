pub mod controller;
pub mod dedicated_channel;
pub mod events;
pub mod host;
pub mod input_queue;
pub mod node;
pub mod state;
pub mod wire;

pub use dedicated_channel::{DedicatedChannelManager, DedicatedChannelStatus};
pub use events::SessionEvent;
pub use node::{DiagnosticsSummary, RemoteDesktopNode};
pub use state::{
    AuthDecision, ConnectOptions, PendingAuthPrompt, PendingFileOfferPrompt, SessionFsmState,
    SessionRole, SessionSnapshot, TransferUiItem,
};

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use parking_lot::Mutex;
    use rd_core::{
        unix_ms, DeviceIdentity, DisplayInfo, NetworkConfig, NetworkMode, RdError, Result,
        SessionPermissions,
    };
    use rd_input::{InputInjector, MouseBtn, SystemShortcut};
    use rd_media::{DecodedReadyFrame, VideoRxConfig, VideoRxPipeline};
    use rd_network::{EndpointConnectTarget, NetworkEngine};
    use rd_protocol::{pb, ChannelId, ControlFrame, MessageType, VideoFragmenter, VIDEO_FLAG_KEYFRAME};
    use rd_render::ViewportInputEvent;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    #[derive(Default)]
    struct MockInputRecorder {
        keys: Vec<(u16, bool, bool)>,
        clicks: Vec<(u8, bool)>,
        abs_moves: Vec<(f32, f32)>,
        unicode: Vec<String>,
        held_keys: std::collections::HashSet<(u16, bool)>,
        release_calls: usize,
        total_events: usize,
        fail_inputs: bool,
    }

    struct SharedMockInjector(Arc<Mutex<MockInputRecorder>>);

    impl InputInjector for SharedMockInjector {
        fn move_mouse_abs(&mut self, _d: &DisplayInfo, x: f32, y: f32) -> Result<()> {
            let mut g = self.0.lock();
            if g.fail_inputs {
                return Err(RdError::Input(
                    "SendInput 返回 0 (last_error=WIN32_ERROR(5))，前景窗口可能处于较高权限级别 (UIPI)"
                        .into(),
                ));
            }
            g.total_events += 1;
            g.abs_moves.push((x, y));
            Ok(())
        }
        fn move_mouse_rel(&mut self, _dx: i32, _dy: i32) -> Result<()> {
            let mut g = self.0.lock();
            if g.fail_inputs {
                return Err(RdError::Input("SendInput 返回 0 (UIPI)".into()));
            }
            g.total_events += 1;
            Ok(())
        }
        fn mouse_button_at(
            &mut self,
            _d: Option<&DisplayInfo>,
            _coords: Option<(f32, f32)>,
            button: MouseBtn,
            pressed: bool,
        ) -> Result<()> {
            let mut g = self.0.lock();
            if g.fail_inputs {
                return Err(RdError::Input("SendInput 返回 0 (UIPI)".into()));
            }
            g.total_events += 1;
            g.clicks.push((button as u8, pressed));
            Ok(())
        }
        fn mouse_wheel(&mut self, _dx: i16, _dy: i16) -> Result<()> {
            let mut g = self.0.lock();
            if g.fail_inputs {
                return Err(RdError::Input("SendInput 返回 0 (UIPI)".into()));
            }
            g.total_events += 1;
            Ok(())
        }
        fn key_event(&mut self, scancode: u16, extended: bool, pressed: bool) -> Result<()> {
            let mut g = self.0.lock();
            if g.fail_inputs {
                return Err(RdError::Input("SendInput 返回 0 (UIPI)".into()));
            }
            g.total_events += 1;
            g.keys.push((scancode, extended, pressed));
            if pressed {
                g.held_keys.insert((scancode, extended));
            } else {
                g.held_keys.remove(&(scancode, extended));
            }
            Ok(())
        }
        fn inject_unicode_text(&mut self, text: &str) -> Result<()> {
            let mut g = self.0.lock();
            g.total_events += 1;
            g.unicode.push(text.to_string());
            Ok(())
        }
        fn release_all_inputs(&mut self) -> Result<()> {
            let mut g = self.0.lock();
            g.release_calls += 1;
            g.held_keys.clear();
            Ok(())
        }
        fn send_shortcut(&mut self, _kind: SystemShortcut) -> Result<()> {
            self.0.lock().total_events += 1;
            Ok(())
        }
        fn is_restricted(&self) -> bool {
            false
        }
        fn active_pressed_count(&self) -> usize {
            self.0.lock().held_keys.len()
        }
    }

    fn lan_only_net() -> NetworkConfig {
        NetworkConfig {
            mode: NetworkMode::LanOnly,
            lan_discovery: false,
            ..Default::default()
        }
    }

    async fn setup_pair(
        tag: &str,
        recorder: Arc<Mutex<MockInputRecorder>>,
    ) -> (std::path::PathBuf, RemoteDesktopNode, DeviceIdentity, RemoteDesktopNode, DeviceIdentity) {
        let root = std::env::temp_dir().join(format!("rd_sess_test_{tag}_{}", unix_ms()));
        let _ = std::fs::remove_dir_all(&root);
        let host = RemoteDesktopNode::open(&root.join("host"), None).unwrap();
        let ctrl = RemoteDesktopNode::open(&root.join("ctrl"), None).unwrap();

        host.set_network_mode_for_test(lan_only_net());
        ctrl.set_network_mode_for_test(lan_only_net());
        host.set_capture_backend_for_test("synthetic");
        host.set_headless_audio(true);
        ctrl.set_headless_audio(true);
        let rec_clone = Arc::clone(&recorder);
        host.set_injector_factory_for_test(Arc::new(move || {
            Box::new(SharedMockInjector(Arc::clone(&rec_clone)))
        }));

        let hid = host.start().await.unwrap();
        let cid = ctrl.start().await.unwrap();
        (root, host, hid, ctrl, cid)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn rejects_unauthenticated_actions_with_zero_os_side_effects() {
        let recorder = Arc::new(Mutex::new(MockInputRecorder::default()));
        let (root, host, _hid, _ctrl, _cid) = setup_pair("unauth", Arc::clone(&recorder)).await;

        let rogue = NetworkEngine::new();
        rogue
            .start(
                rd_network::SecretKey::generate(),
                "Rogue".into(),
                Default::default(),
                lan_only_net(),
                Default::default(),
            )
            .await
            .unwrap();
        let addr_json = host.local_address().unwrap();
        let addr: rd_network::EndpointAddr = serde_json::from_str(&addr_json).unwrap();
        let conn = rogue.connect(EndpointConnectTarget::Addr(addr)).await.unwrap();

        // Try sending ClientHello followed immediately by InputEvent instead of AuthRequest!
        let (mut send, _recv) = conn
            .open_channel_bi(ChannelId::SessionControl, 0)
            .await
            .unwrap();
        let hello = ControlFrame::from_proto(
            MessageType::ClientHello,
            1,
            0,
            &pb::ClientHello {
                protocol_version: 1,
                client_endpoint_id: rogue.get_address().unwrap().id.to_string(),
                device_name: "Rogue".into(),
                platform: "windows".into(),
                role: "controller".into(),
                capabilities: None,
            },
        )
        .unwrap();
        rd_network::stream::send_control(&mut send, &hello)
            .await
            .unwrap();
        let bad_inp = ControlFrame::from_proto(
            MessageType::InputEvent,
            2,
            0,
            &pb::InputEvent {
                pointer_seq: 1,
                topology_epoch: 1,
                display_numeric_id: 0,
                kind: Some(pb::input_event::Kind::Key(pb::KeyEvent {
                    scancode: 0x1E,
                    extended: false,
                    pressed: true,
                })),
            },
        )
        .unwrap();
        let _ = rd_network::stream::send_control(&mut send, &bad_inp).await;
        tokio::time::sleep(Duration::from_millis(250)).await;

        assert_eq!(recorder.lock().total_events, 0, "must have ZERO OS input side effects");
        let audits = host.security_audit(10).unwrap();
        assert!(
            audits
                .iter()
                .any(|a| a.event_type == "unauthenticated_action_rejected"),
            "must log unauthenticated attempt"
        );

        rogue.shutdown().await;
        host.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn rejects_invite_replay_and_rate_limits_wrong_password() {
        let recorder = Arc::new(Mutex::new(MockInputRecorder::default()));
        let (root, host, hid, ctrl, _cid) = setup_pair("replay_rl", Arc::clone(&recorder)).await;
        let inv = host.create_invite(Some(120)).unwrap();

        let opts = ConnectOptions {
            endpoint_id: hid.endpoint_id.clone(),
            relay_urls: vec![],
            direct_addrs: inv.direct_addresses.clone(),
            auth_method: "invite".into(),
            invite_id: inv.invite_id.clone(),
            invite_token: inv.invite_token.clone(),
            requested_preset: "standard".into(),
            headless_viewport: true,
            ..Default::default()
        };
        ctrl.connect(opts.clone()).await.expect("first invite connect ok");
        ctrl.disconnect();
        tokio::time::sleep(Duration::from_millis(120)).await;

        // Second attempt reusing same one-time invite MUST fail
        let replay = ctrl.connect(opts).await;
        assert!(matches!(replay, Err(RdError::Auth(_))), "invite replay must fail");

        // Wrong password triggers rate limiting
        host.set_host_password("Secret#2026!").unwrap();
        let mut saw_backoff = false;
        for _ in 0..3 {
            let err = ctrl
                .connect(ConnectOptions {
                    endpoint_id: hid.endpoint_id.clone(),
                    direct_addrs: inv.direct_addresses.clone(),
                    auth_method: "password".into(),
                    password: "WrongPassword".into(),
                    headless_viewport: true,
                    ..Default::default()
                })
                .await
                .unwrap_err();
            if err.to_string().contains("频繁") {
                saw_backoff = true;
                break;
            }
        }
        assert!(saw_backoff, "repeated wrong password attempts must trigger rate limiter");

        host.shutdown().await;
        ctrl.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn e2e_video_input_file_transfer_and_disconnect_input_cleanup() {
        let recorder = Arc::new(Mutex::new(MockInputRecorder::default()));
        let (root, host, hid, ctrl, _cid) = setup_pair("e2e_full", Arc::clone(&recorder)).await;

        // Enable file transfer & clipboard in host config
        let mut cfg = host.get_config();
        cfg.file_transfer.enabled = true;
        cfg.file_transfer.require_confirmation = false;
        cfg.clipboard.enabled = true;
        host.update_config(cfg).await.unwrap();

        let inv = host.create_invite(Some(120)).unwrap();
        let received_idr = Arc::new(AtomicUsize::new(0));
        let r_clone = Arc::clone(&received_idr);
        ctrl.connect_with_frame_hook(
            ConnectOptions {
                endpoint_id: hid.endpoint_id.clone(),
                direct_addrs: inv.direct_addresses.clone(),
                auth_method: "invite".into(),
                invite_id: inv.invite_id,
                invite_token: inv.invite_token,
                requested_preset: "full".into(),
                quality_preset: "balanced".into(),
                headless_viewport: true,
                ..Default::default()
            },
            Some(Arc::new(move |f: &DecodedReadyFrame| {
                if f.is_keyframe {
                    r_clone.fetch_add(1, Ordering::Relaxed);
                }
            })),
        )
        .await
        .unwrap();

        // Wait up to 3s for synthetic capture -> encode -> VideoConfigAck -> IDR + P frames
        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while ctrl.received_video_frames_count() < 2 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert!(
            ctrl.received_video_frames_count() >= 2 && received_idr.load(Ordering::Relaxed) >= 1,
            "controller should receive at least IDR + P-frame"
        );

        // Input roundtrip + held key cleanup on disconnect
        ctrl.inject_test_input(ViewportInputEvent::Key {
            scancode: 0x1E,
            extended: false,
            pressed: true,
        })
        .unwrap();
        ctrl.inject_test_input(ViewportInputEvent::MouseButton {
            button: 0,
            pressed: true,
            display_numeric_id: 0,
            x_norm: 0.5,
            y_norm: 0.5,
            pointer_seq: 1,
            topology_epoch: 1,
        })
        .unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        {
            let r = recorder.lock();
            assert!(!r.keys.is_empty());
            assert!(!r.clicks.is_empty());
            assert_eq!(r.held_keys.len(), 1);
        }

        // File transfer (>140 KiB, multi-64KiB chunk + BLAKE3 check)
        let src_file = root.join("e2e_sample.bin");
        let file_bytes: Vec<u8> = (0..(150 * 1024)).map(|i| (i % 251) as u8).collect();
        std::fs::write(&src_file, &file_bytes).unwrap();
        ctrl.send_file(&src_file).await.unwrap();
        let recv_file = root.join("host/downloads/e2e_sample.bin");
        let fdeadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while !recv_file.exists() && tokio::time::Instant::now() < fdeadline {
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert!(
            recv_file.exists(),
            "received file missing; host_transfers={:?}, ctrl_transfers={:?}",
            host.list_transfers(),
            ctrl.list_transfers()
        );
        assert_eq!(std::fs::read(&recv_file).unwrap(), file_bytes);

        // Disconnect and assert Host released held key (zero stuck inputs)
        ctrl.disconnect();
        tokio::time::sleep(Duration::from_millis(150)).await;
        {
            let r = recorder.lock();
            assert!(r.release_calls >= 1);
            assert!(r.held_keys.is_empty());
        }

        host.shutdown().await;
        ctrl.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn session_resume_within_30s_bumps_epoch_and_drops_old_epoch() {
        let recorder = Arc::new(Mutex::new(MockInputRecorder::default()));
        let (root, host, hid, ctrl, _cid) = setup_pair("resume_ep", Arc::clone(&recorder)).await;
        let inv = host.create_invite(Some(120)).unwrap();

        ctrl.connect(ConnectOptions {
            endpoint_id: hid.endpoint_id.clone(),
            direct_addrs: inv.direct_addresses.clone(),
            auth_method: "invite".into(),
            invite_id: inv.invite_id,
            invite_token: inv.invite_token,
            requested_preset: "standard".into(),
            quality_preset: "smooth".into(),
            headless_viewport: true,
            ..Default::default()
        })
        .await
        .unwrap();

        let epoch1 = ctrl.session_snapshot().session_epoch;
        assert!(epoch1 >= 1);
        let h_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while host.session_snapshot().state != SessionFsmState::Active
            && tokio::time::Instant::now() < h_deadline
        {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert_eq!(host.session_snapshot().state, SessionFsmState::Active);

        // Drop host connection abruptly without revoking resume token -> controller auto-resumes!
        host.simulate_drop_for_test();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
        let mut epoch2 = epoch1;
        while tokio::time::Instant::now() < deadline {
            let snap = ctrl.session_snapshot();
            if snap.state == SessionFsmState::Active && snap.session_epoch > epoch1 {
                epoch2 = snap.session_epoch;
                break;
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        assert!(epoch2 > epoch1, "resumed session must advance session_epoch ({epoch2} > {epoch1})");

        // Verify VideoRxPipeline drops packets carrying stale epoch1 when configured for epoch2
        let mut rx = VideoRxPipeline::new(VideoRxConfig::default());
        rx.apply_video_config(
            pb::VideoConfig {
                config_id: 1,
                codec: "h264".into(),
                width: 1280,
                height: 720,
                fps: 30,
                ..Default::default()
            },
            epoch2,
            "test",
            false,
        );
        let stale_pkt = VideoFragmenter::encode_single_stream_frame(
            epoch1,
            1,
            99,
            1000,
            VIDEO_FLAG_KEYFRAME,
            &[0, 0, 0, 1, 0x65],
        )
        .unwrap();
        assert!(rx.on_incoming_packet(&stale_pkt, true).frame.is_none());

        ctrl.disconnect();
        host.shutdown().await;
        ctrl.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dynamic_permission_revoke_and_emergency_stop_zero_stuck_inputs() {
        let recorder = Arc::new(Mutex::new(MockInputRecorder::default()));
        let (root, host, hid, ctrl, _cid) = setup_pair("revoke", Arc::clone(&recorder)).await;
        let inv = host.create_invite(Some(120)).unwrap();

        ctrl.connect(ConnectOptions {
            endpoint_id: hid.endpoint_id.clone(),
            direct_addrs: inv.direct_addresses,
            auth_method: "invite".into(),
            invite_id: inv.invite_id,
            invite_token: inv.invite_token,
            requested_preset: "full".into(),
            headless_viewport: true,
            ..Default::default()
        })
        .await
        .unwrap();

        // Wait until host finishes capture init and enters Active state before injecting inputs
        let h_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while host.session_snapshot().state != SessionFsmState::Active
            && tokio::time::Instant::now() < h_deadline
        {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert_eq!(host.session_snapshot().state, SessionFsmState::Active);

        // Press and hold W key
        ctrl.inject_test_input(ViewportInputEvent::Key {
            scancode: 0x11,
            extended: false,
            pressed: true,
        })
        .unwrap();
        let k_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while recorder.lock().held_keys.is_empty() && tokio::time::Instant::now() < k_deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(recorder.lock().held_keys.len(), 1);

        // Revoke keyboard & mouse dynamically -> held keys must clear immediately
        host.update_active_permissions(SessionPermissions::default())
            .unwrap();
        assert_eq!(recorder.lock().held_keys.len(), 0);
        let before = recorder.lock().total_events;

        // Subsequent key injection while revoked MUST be ignored
        ctrl.inject_test_input(ViewportInputEvent::Key {
            scancode: 0x1E,
            extended: false,
            pressed: true,
        })
        .unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(recorder.lock().total_events, before);

        // Emergency stop terminates session immediately
        host.emergency_stop("user triggered panic button");
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(matches!(
            host.session_snapshot().state,
            SessionFsmState::Closed | SessionFsmState::Idle
        ));

        let _ = Bytes::new();
        ctrl.shutdown().await;
        host.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn mouse_abs_falls_back_to_reliable_stream_when_datagram_disabled() {
        let recorder = Arc::new(Mutex::new(MockInputRecorder::default()));
        let root = std::env::temp_dir().join(format!("rd_sess_test_nodg_{}", unix_ms()));
        let _ = std::fs::remove_dir_all(&root);
        let host = RemoteDesktopNode::open(&root.join("host"), None).unwrap();
        let ctrl = RemoteDesktopNode::open(&root.join("ctrl"), None).unwrap();

        let mut no_dg = lan_only_net();
        no_dg.quic.datagram_enabled = false;
        host.set_network_mode_for_test(no_dg.clone());
        ctrl.set_network_mode_for_test(no_dg);
        host.set_capture_backend_for_test("synthetic");
        host.set_headless_audio(true);
        ctrl.set_headless_audio(true);
        let rec_clone = Arc::clone(&recorder);
        host.set_injector_factory_for_test(Arc::new(move || {
            Box::new(SharedMockInjector(Arc::clone(&rec_clone)))
        }));

        let hid = host.start().await.unwrap();
        let _cid = ctrl.start().await.unwrap();
        let inv = host.create_invite(Some(120)).unwrap();

        ctrl.connect(ConnectOptions {
            endpoint_id: hid.endpoint_id.clone(),
            direct_addrs: inv.direct_addresses,
            auth_method: "invite".into(),
            invite_id: inv.invite_id,
            invite_token: inv.invite_token,
            requested_preset: "standard".into(),
            headless_viewport: true,
            ..Default::default()
        })
        .await
        .unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while host.session_snapshot().state != SessionFsmState::Active
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert_eq!(host.session_snapshot().state, SessionFsmState::Active);

        ctrl.inject_test_input(ViewportInputEvent::MouseMoveAbs {
            display_numeric_id: 0,
            x_norm: 0.42,
            y_norm: 0.73,
            pointer_seq: 1,
            topology_epoch: 1,
        })
        .unwrap();

        let move_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while recorder.lock().abs_moves.is_empty() && tokio::time::Instant::now() < move_deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let moves = recorder.lock().abs_moves.clone();
        assert_eq!(moves.len(), 1, "MouseMoveAbs must fall back cleanly to reliable Channel 1");
        assert!((moves[0].0 - 0.42).abs() < 0.001);
        assert!((moves[0].1 - 0.73).abs() < 0.001);

        ctrl.disconnect();
        ctrl.shutdown().await;
        host.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn host_uipi_input_failure_notifies_both_host_and_controller() {
        let recorder = Arc::new(Mutex::new(MockInputRecorder {
            fail_inputs: true,
            ..Default::default()
        }));
        let (root, host, hid, ctrl, _cid) = setup_pair("uipi_notice", Arc::clone(&recorder)).await;
        let mut host_ev = host.subscribe_events();
        let mut ctrl_ev = ctrl.subscribe_events();
        let inv = host.create_invite(Some(120)).unwrap();

        ctrl.connect(ConnectOptions {
            endpoint_id: hid.endpoint_id.clone(),
            direct_addrs: inv.direct_addresses,
            auth_method: "invite".into(),
            invite_id: inv.invite_id,
            invite_token: inv.invite_token,
            requested_preset: "standard".into(),
            headless_viewport: true,
            ..Default::default()
        })
        .await
        .unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while host.session_snapshot().state != SessionFsmState::Active
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert_eq!(host.session_snapshot().state, SessionFsmState::Active);

        ctrl.inject_test_input(ViewportInputEvent::MouseButton {
            button: 0,
            pressed: true,
            display_numeric_id: 0,
            x_norm: 0.5,
            y_norm: 0.5,
            pointer_seq: 1,
            topology_epoch: 1,
        })
        .unwrap();

        let mut host_notified = false;
        let mut ctrl_notified = false;
        let wait_until = tokio::time::Instant::now() + Duration::from_secs(3);
        while (!host_notified || !ctrl_notified) && tokio::time::Instant::now() < wait_until {
            tokio::select! {
                Ok(ev) = host_ev.recv() => {
                    if let SessionEvent::Notice { level, message } = ev {
                        if level == "warn" && message.contains("UIPI") {
                            host_notified = true;
                        }
                    }
                }
                Ok(ev) = ctrl_ev.recv() => {
                    if let SessionEvent::Notice { level, message } = ev {
                        if level == "warn" && message.contains("UIPI") {
                            ctrl_notified = true;
                        }
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
        }

        assert!(host_notified, "Host must emit UIPI warning notice");
        assert!(ctrl_notified, "Controller must receive UIPI warning notice over MessageType::Error");

        ctrl.disconnect();
        ctrl.shutdown().await;
        host.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn low_bandwidth_preset_syncs_qos_file_budget_audio_view_only_and_resume() {
        let recorder = Arc::new(Mutex::new(MockInputRecorder::default()));
        let (root, host, hid, ctrl, _cid) =
            setup_pair("low_bw_qos", Arc::clone(&recorder)).await;
        let inv = host.create_invite(Some(120)).unwrap();

        ctrl.connect(ConnectOptions {
            endpoint_id: hid.endpoint_id.clone(),
            direct_addrs: inv.direct_addresses,
            auth_method: "invite".into(),
            invite_id: inv.invite_id,
            invite_token: inv.invite_token,
            requested_preset: "standard".into(),
            quality_preset: "control_first".into(),
            headless_viewport: true,
            ..Default::default()
        })
        .await
        .unwrap();

        // Wait until QosStatus propagates from Host to Controller with low_bandwidth_mode=true
        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while tokio::time::Instant::now() < deadline {
            let cs = ctrl.session_snapshot();
            let hs = host.session_snapshot();
            if cs.low_bandwidth_mode
                && cs.effective_bitrate_kbps > 0
                && cs.effective_bitrate_kbps <= 250
                && hs.effective_bitrate_kbps <= 250
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        let cs = ctrl.session_snapshot();
        let hs = host.session_snapshot();
        assert!(
            hs.effective_bitrate_kbps <= 250 && hs.effective_fps <= 10,
            "Host must NOT clamp control_first up to 2 Mbps: got {}kbps @ {}fps",
            hs.effective_bitrate_kbps,
            hs.effective_fps
        );
        assert!(cs.low_bandwidth_mode, "Controller must receive QosStatus low_bandwidth_mode");
        assert!(
            ctrl.core.file_limiter.budget_kbps() < 1000,
            "Controller file_limiter must be throttled by Host QosStatus, got {} kbps",
            ctrl.core.file_limiter.budget_kbps()
        );

        // Toggle remote audio off from controller -> Host updates audio_user_enabled
        ctrl.set_session_audio_enabled(false).unwrap();
        let aud_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while host.session_snapshot().audio_user_enabled && tokio::time::Instant::now() < aud_deadline
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(!host.session_snapshot().audio_user_enabled);
        assert!(!ctrl.session_snapshot().audio_user_enabled);

        // Hold a key and switch Controller locally into view_only -> Host must release held key!
        ctrl.inject_test_input(ViewportInputEvent::Key {
            scancode: 0x1E,
            extended: false,
            pressed: true,
        })
        .unwrap();
        let key_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while recorder.lock().held_keys.is_empty() && tokio::time::Instant::now() < key_deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(recorder.lock().held_keys.len(), 1);
        ctrl.set_viewport_options("fit", 0.45, true).unwrap();
        let rel_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !recorder.lock().held_keys.is_empty() && tokio::time::Instant::now() < rel_deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            recorder.lock().held_keys.is_empty(),
            "switching to view_only must send InputReset and release held keys"
        );

        // Simulate abrupt drop -> SessionResume must preserve low-bandwidth & audio-off preferences!
        let epoch1 = ctrl.session_snapshot().session_epoch;
        host.simulate_drop_for_test();
        let res_deadline = tokio::time::Instant::now() + Duration::from_secs(6);
        while tokio::time::Instant::now() < res_deadline {
            let cs2 = ctrl.session_snapshot();
            let hs2 = host.session_snapshot();
            if cs2.session_epoch > epoch1
                && hs2.session_epoch == cs2.session_epoch
                && hs2.effective_bitrate_kbps > 0
                && hs2.effective_bitrate_kbps <= 250
                && !hs2.audio_user_enabled
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let hs2 = host.session_snapshot();
        assert!(hs2.session_epoch > epoch1);
        assert!(
            hs2.effective_bitrate_kbps <= 250,
            "SessionResume must preserve low-bandwidth cap, got {}kbps",
            hs2.effective_bitrate_kbps
        );
        assert!(
            !hs2.audio_user_enabled,
            "SessionResume must preserve controller audio mute state"
        );

        ctrl.disconnect();
        ctrl.shutdown().await;
        host.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn mouse_move_burst_coalesces_without_dropping_keys_over_pointer_channel() {
        let recorder = Arc::new(Mutex::new(MockInputRecorder::default()));
        let root = std::env::temp_dir().join(format!("rd_sess_test_coalesce_{}", unix_ms()));
        let _ = std::fs::remove_dir_all(&root);
        let host = RemoteDesktopNode::open(&root.join("host"), None).unwrap();
        let ctrl = RemoteDesktopNode::open(&root.join("ctrl"), None).unwrap();

        let mut no_dg = lan_only_net();
        no_dg.quic.datagram_enabled = false;
        host.set_network_mode_for_test(no_dg.clone());
        ctrl.set_network_mode_for_test(no_dg);
        host.set_capture_backend_for_test("synthetic");
        host.set_headless_audio(true);
        ctrl.set_headless_audio(true);
        let rec_clone = Arc::clone(&recorder);
        host.set_injector_factory_for_test(Arc::new(move || {
            Box::new(SharedMockInjector(Arc::clone(&rec_clone)))
        }));

        let hid = host.start().await.unwrap();
        let _cid = ctrl.start().await.unwrap();
        let inv = host.create_invite(Some(120)).unwrap();

        ctrl.connect(ConnectOptions {
            endpoint_id: hid.endpoint_id.clone(),
            direct_addrs: inv.direct_addresses,
            auth_method: "invite".into(),
            invite_id: inv.invite_id,
            invite_token: inv.invite_token,
            requested_preset: "standard".into(),
            headless_viewport: true,
            ..Default::default()
        })
        .await
        .unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while host.session_snapshot().state != SessionFsmState::Active
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }

        // Burst 100 rapid absolute mouse moves ending at (0.88, 0.77), then key press/release + click
        for i in 1..=100u64 {
            let (x, y) = if i == 100 {
                (0.88, 0.77)
            } else {
                (i as f32 / 200.0, 0.25)
            };
            ctrl.inject_test_input(ViewportInputEvent::MouseMoveAbs {
                display_numeric_id: 0,
                x_norm: x,
                y_norm: y,
                pointer_seq: i,
                topology_epoch: 1,
            })
            .unwrap();
        }
        ctrl.inject_test_input(ViewportInputEvent::Key {
            scancode: 0x1F,
            extended: false,
            pressed: true,
        })
        .unwrap();
        ctrl.inject_test_input(ViewportInputEvent::Key {
            scancode: 0x1F,
            extended: false,
            pressed: false,
        })
        .unwrap();
        ctrl.inject_test_input(ViewportInputEvent::MouseButton {
            button: 0,
            pressed: true,
            display_numeric_id: 0,
            x_norm: 0.88,
            y_norm: 0.77,
            pointer_seq: 101,
            topology_epoch: 1,
        })
        .unwrap();

        let wait_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < wait_deadline {
            let ready = {
                let r = recorder.lock();
                r.keys.len() >= 2 && !r.clicks.is_empty() && !r.abs_moves.is_empty()
            };
            if ready {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        {
            let r = recorder.lock();
            assert_eq!(r.keys.len(), 2, "key down + key up must never be dropped");
            assert!(r.held_keys.is_empty(), "key up must arrive cleanly");
            assert_eq!(r.clicks.len(), 1, "mouse click must arrive cleanly");
            assert!(
                r.abs_moves.len() < 100,
                "rapid mouse moves must be coalesced (received {})",
                r.abs_moves.len()
            );
            let last_mv = *r.abs_moves.last().expect("final mouse position must be delivered");
            assert!(
                (last_mv.0 - 0.88).abs() < 0.01 && (last_mv.1 - 0.77).abs() < 0.01,
                "trailing-edge final mouse coordinate must arrive accurately, got {:?}",
                last_mv
            );
        }

        ctrl.disconnect();
        ctrl.shutdown().await;
        host.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn controller_clipboard_perms_inverts_host_directions_accurately() {
        let host_read_only = SessionPermissions {
            clipboard_read: true,
            clipboard_write: false,
            ..Default::default()
        };
        let ctrl_local = crate::controller::controller_clipboard_perms(&host_read_only);
        assert!(
            !ctrl_local.clipboard_read,
            "controller must NOT poll/push local clipboard when host denies clipboard_write"
        );
        assert!(
            ctrl_local.clipboard_write,
            "controller MUST accept host clipboard when host grants clipboard_read"
        );

        let host_write_only = SessionPermissions {
            clipboard_read: false,
            clipboard_write: true,
            ..Default::default()
        };
        let ctrl_local2 = crate::controller::controller_clipboard_perms(&host_write_only);
        assert!(
            ctrl_local2.clipboard_read,
            "controller MUST be allowed to push local clipboard when host grants clipboard_write"
        );
        assert!(
            !ctrl_local2.clipboard_write,
            "controller must NOT accept host clipboard when host denies clipboard_read"
        );
    }

    #[test]
    fn receiver_report_f64_sanitization_blocks_nan_inf_and_clamps() {
        assert_eq!(crate::host::sanitize_f64_to_f32(f64::NAN, 0.0, 1.0, 0.0), 0.0);
        assert_eq!(
            crate::host::sanitize_f64_to_f32(f64::INFINITY, 0.0, 480.0, 0.0),
            0.0
        );
        assert_eq!(
            crate::host::sanitize_f64_to_f32(f64::NEG_INFINITY, 0.0, 10_000.0, 0.0),
            0.0
        );
        assert_eq!(crate::host::sanitize_f64_to_f32(-5.0, 0.0, 1.0, 0.5), 0.0);
        assert_eq!(crate::host::sanitize_f64_to_f32(99.0, 0.0, 1.0, 0.5), 1.0);
        assert_eq!(crate::host::sanitize_f64_to_f32(12.5, 0.0, 10_000.0, 0.0), 12.5);
    }

    #[test]
    fn controller_audio_snapshot_never_marks_available_without_player() {
        let mut snap = SessionSnapshot {
            audio_bitrate_kbps: 32,
            ..Default::default()
        };
        let relay_reason = "当前中继模式不支持 Datagram 音频";
        crate::controller::apply_controller_audio_snapshot(
            &mut snap,
            true,
            true,
            false,
            false,
            false,
            Some(relay_reason),
        );
        assert!(!snap.audio_available);
        assert_eq!(snap.audio_status, relay_reason);

        // User toggles audio off then back on -> must restore unavailability reason, never claim "播放中"
        crate::controller::apply_controller_audio_snapshot(
            &mut snap,
            true,
            false,
            false,
            false,
            false,
            Some(relay_reason),
        );
        assert!(!snap.audio_available);
        assert_eq!(snap.audio_status, "已手动关闭音频（省流）");

        crate::controller::apply_controller_audio_snapshot(
            &mut snap,
            true,
            true,
            false,
            false,
            false,
            Some(relay_reason),
        );
        assert!(!snap.audio_available);
        assert_eq!(snap.audio_status, relay_reason);

        // With an actual audio player running -> reports active Opus bitrate
        crate::controller::apply_controller_audio_snapshot(
            &mut snap,
            true,
            true,
            false,
            false,
            true,
            None,
        );
        assert!(snap.audio_available);
        assert_eq!(snap.audio_status, "Opus 32kbps 播放中");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn host_security_rejects_unauthorized_audio_pointer_channel_abuse_nan_and_preserves_view_only() {
        let recorder = Arc::new(Mutex::new(MockInputRecorder::default()));
        let (root, host, hid, ctrl, _cid) = setup_pair("sec_p1_fixes", Arc::clone(&recorder)).await;
        let inv = host.create_invite(Some(120)).unwrap();

        // Start WITHOUT receive_audio permission so unauthorized AudioControl can be verified
        let init_perms = SessionPermissions {
            view_desktop: true,
            control_mouse: true,
            control_keyboard: true,
            receive_audio: false,
            clipboard_read: true,
            clipboard_write: false,
            file_upload: false,
            file_download: false,
            switch_display: true,
            unattended: false,
        };
        ctrl.connect(ConnectOptions {
            endpoint_id: hid.endpoint_id.clone(),
            direct_addrs: inv.direct_addresses,
            auth_method: "invite".into(),
            invite_id: inv.invite_id,
            invite_token: inv.invite_token,
            requested_permissions: Some(init_perms),
            headless_viewport: true,
            ..Default::default()
        })
        .await
        .unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while host.session_snapshot().state != SessionFsmState::Active
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert_eq!(host.session_snapshot().state, SessionFsmState::Active);

        let ctrl_handle = ctrl
            .active_controller_for_test()
            .expect("active controller handle");
        let ep = ctrl_handle.session_epoch.load(Ordering::Relaxed);

        // 1. Unauthorized AudioControl with absurd 256 kbps must be rejected cleanly
        let bad_ac = ControlFrame::from_proto(
            MessageType::AudioControl,
            10,
            ep,
            &pb::AudioControl {
                enabled: false,
                muted: true,
                reason: "spoof".into(),
                target_bitrate_kbps: 256,
                channels: 2,
                dtx: false,
                congestion_paused: false,
            },
        )
        .unwrap();
        ctrl_handle.send_control(bad_ac);

        // 2. Malformed ReceiverReport with NaN / +Inf must NOT poison host telemetry
        let nan_rr = ControlFrame::from_proto(
            MessageType::ReceiverReport,
            11,
            ep,
            &pb::ReceiverReport {
                render_fps: f64::INFINITY,
                decode_time_ms: f64::NAN,
                decode_queue_depth: 9999,
                estimated_e2e_ms: f64::NAN,
                packet_loss_rate: f64::NAN,
                frame_loss_rate: f64::NAN,
                goodput_kbps: f64::INFINITY,
                window_frames_received: 10,
                window_frames_dropped: 1,
                window_frame_loss_rate: f64::NAN,
                waiting_for_idr: false,
                stalled_ms: u32::MAX,
                jitter_ms: f64::NAN,
                ..Default::default()
            },
        )
        .unwrap();
        ctrl_handle.send_control(nan_rr);

        // 3. PointerMotion channel abuse: send Key, MouseButton, InputReset + NaN MouseAbs on ChannelId::PointerMotion
        let conn = ctrl_handle.conn.lock().clone().expect("active conn");
        let mut ptr_stream = conn
            .open_channel_uni(ChannelId::PointerMotion, ep)
            .await
            .unwrap();
        let bad_key = ControlFrame::from_proto(
            MessageType::InputEvent,
            1,
            ep,
            &pb::InputEvent {
                pointer_seq: 1,
                topology_epoch: 1,
                display_numeric_id: 0,
                kind: Some(pb::input_event::Kind::Key(pb::KeyEvent {
                    scancode: 0x1E,
                    extended: false,
                    pressed: true,
                })),
            },
        )
        .unwrap();
        rd_network::stream::send_control(&mut ptr_stream, &bad_key)
            .await
            .unwrap();
        let bad_click = ControlFrame::from_proto(
            MessageType::InputEvent,
            2,
            ep,
            &pb::InputEvent {
                pointer_seq: 2,
                topology_epoch: 1,
                display_numeric_id: 0,
                kind: Some(pb::input_event::Kind::MouseButton(pb::MouseButtonEvent {
                    button: 0,
                    pressed: true,
                    has_coords: true,
                    x_norm: 0.5,
                    y_norm: 0.5,
                })),
            },
        )
        .unwrap();
        rd_network::stream::send_control(&mut ptr_stream, &bad_click)
            .await
            .unwrap();
        let nan_abs = ControlFrame::from_proto(
            MessageType::InputEvent,
            3,
            ep,
            &pb::InputEvent {
                pointer_seq: 3,
                topology_epoch: 1,
                display_numeric_id: 0,
                kind: Some(pb::input_event::Kind::MouseAbs(pb::MouseAbsoluteMove {
                    x_norm: f32::NAN,
                    y_norm: 0.5,
                })),
            },
        )
        .unwrap();
        rd_network::stream::send_control(&mut ptr_stream, &nan_abs)
            .await
            .unwrap();
        // Valid finite MouseAbs on PointerMotion MUST still pass
        let ok_abs = ControlFrame::from_proto(
            MessageType::InputEvent,
            4,
            ep,
            &pb::InputEvent {
                pointer_seq: 4,
                topology_epoch: 1,
                display_numeric_id: 0,
                kind: Some(pb::input_event::Kind::MouseAbs(pb::MouseAbsoluteMove {
                    x_norm: 0.42,
                    y_norm: 0.64,
                })),
            },
        )
        .unwrap();
        rd_network::stream::send_control(&mut ptr_stream, &ok_abs)
            .await
            .unwrap();
        let _ = ptr_stream.finish();

        // Wait until the valid MouseAbs arrives on host
        let wait_abs = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < wait_abs {
            if !recorder.lock().abs_moves.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        {
            let r = recorder.lock();
            assert!(r.keys.is_empty(), "Key event on PointerMotion must be dropped");
            assert!(r.clicks.is_empty(), "MouseButton on PointerMotion must be dropped");
            assert_eq!(r.abs_moves.len(), 1, "NaN MouseAbs must be dropped while finite passes");
            assert!((r.abs_moves[0].0 - 0.42).abs() < 0.001);
        }

        // Verify unauthorized AudioControl was rejected & NaN ReceiverReport did not poison telemetry
        let h_snap = host.session_snapshot();
        assert!(!h_snap.audio_available);
        assert_eq!(h_snap.audio_status, "未授权");
        assert!(h_snap.audio_user_enabled, "unauthorized AudioControl must not flip user flag");
        let h_tel = host.telemetry_snapshot();
        assert!(h_tel.render_fps.is_finite());
        assert!(h_tel.decode_ms.unwrap_or(0.0).is_finite());
        assert!(h_tel.frame_loss_rate.is_finite());
        assert!(h_tel.decode_queue_depth <= 256);

        // 4. Local controller view_only MUST survive host permission updates;
        //    and granting receive_audio + spoofed 256 kbps AudioControl must NEVER exceed 64 kbps or mark headless available
        ctrl.set_viewport_options("fit", 0.45, true).unwrap();
        assert!(ctrl.session_snapshot().view_only);

        let mut updated_perms = init_perms;
        updated_perms.receive_audio = true;
        host.update_active_permissions(updated_perms).unwrap();

        let wait_perm = tokio::time::Instant::now() + Duration::from_secs(3);
        while !ctrl.session_snapshot().permissions.receive_audio
            && tokio::time::Instant::now() < wait_perm
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(ctrl.session_snapshot().permissions.receive_audio);
        assert!(
            ctrl.session_snapshot().view_only,
            "mid-session AuthResult must preserve controller local view_only"
        );
        assert!(
            !ctrl.session_snapshot().audio_available,
            "controller without audio player must never mark audio_available=true"
        );

        let spoof_br = ControlFrame::from_proto(
            MessageType::AudioControl,
            12,
            ep,
            &pb::AudioControl {
                enabled: true,
                muted: false,
                reason: "spoof_high_bitrate".into(),
                target_bitrate_kbps: 256,
                channels: 2,
                dtx: false,
                congestion_paused: false,
            },
        )
        .unwrap();
        ctrl_handle.send_control(spoof_br);
        tokio::time::sleep(Duration::from_millis(150)).await;
        let h_snap2 = host.session_snapshot();
        assert!(
            !h_snap2.audio_available,
            "host without audio sender must never mark audio_available=true"
        );
        assert!(
            h_snap2.audio_bitrate_kbps <= 64,
            "peer AudioControl target_bitrate_kbps must be clamped to ABR/64kbps cap (got {})",
            h_snap2.audio_bitrate_kbps
        );

        ctrl.disconnect();
        ctrl.shutdown().await;
        host.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn jittered_exponential_reconnect_backoff_and_connect_options_redaction() {
        assert_eq!(
            crate::controller::compute_reconnect_backoff(0, 0),
            Duration::ZERO
        );
        assert_eq!(
            crate::controller::compute_reconnect_backoff(0, 1500),
            Duration::from_millis(1500)
        );
        let b1 = crate::controller::compute_reconnect_backoff(1, 0);
        assert!(
            b1 >= Duration::from_millis(400) && b1 <= Duration::from_millis(600),
            "attempt 1 should be ~500ms ±20%, got {:?}",
            b1
        );
        let b2 = crate::controller::compute_reconnect_backoff(2, 0);
        assert!(
            b2 >= Duration::from_millis(800) && b2 <= Duration::from_millis(1200),
            "attempt 2 should be ~1000ms ±20%, got {:?}",
            b2
        );
        let b3 = crate::controller::compute_reconnect_backoff(3, 0);
        assert!(
            b3 >= Duration::from_millis(1600) && b3 <= Duration::from_millis(2400),
            "attempt 3 should be ~2000ms ±20%, got {:?}",
            b3
        );
        let b4 = crate::controller::compute_reconnect_backoff(4, 0);
        assert!(
            b4 >= Duration::from_millis(3200) && b4 <= Duration::from_millis(4800),
            "attempt 4 should be ~4000ms ±20%, got {:?}",
            b4
        );
        let b8 = crate::controller::compute_reconnect_backoff(8, 0);
        assert!(
            b8 >= Duration::from_millis(6400) && b8 <= Duration::from_millis(9600),
            "attempt 8 should cap around 8000ms ±20%, got {:?}",
            b8
        );

        let opts = ConnectOptions {
            password: "TopSecretPlainPassword!".into(),
            invite_token: "TopSecretInviteToken!".into(),
            ..Default::default()
        };
        let dbg_str = format!("{:?}", opts);
        assert!(!dbg_str.contains("TopSecretPlainPassword!"));
        assert!(!dbg_str.contains("TopSecretInviteToken!"));
        assert!(dbg_str.contains("<redacted>"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn one_time_password_reconnect_credential_zeroizes_immediately_after_single_use() {
        let recorder = Arc::new(Mutex::new(MockInputRecorder::default()));
        let (root, host, hid, ctrl, _cid) = setup_pair("one_time_zeroize", Arc::clone(&recorder)).await;

        host.set_host_password("OneTime#SessionSecret88").unwrap();
        let mut cfg = host.get_config();
        cfg.security.require_connection_confirmation = false;
        host.update_config(cfg).await.unwrap();

        let host_addr: rd_network::EndpointAddr =
            serde_json::from_str(&host.local_address().unwrap()).unwrap();
        let direct_addrs: Vec<String> = host_addr.ip_addrs().map(|a| a.to_string()).collect();

        ctrl.connect(ConnectOptions {
            endpoint_id: hid.endpoint_id.clone(),
            direct_addrs,
            auth_method: "password".into(),
            password: "OneTime#SessionSecret88".into(),
            requested_preset: "standard".into(),
            quality_preset: "smooth".into(),
            headless_viewport: true,
            ..Default::default()
        })
        .await
        .expect("password connect succeeds");

        let handle = ctrl.active_controller_for_test().expect("active ctrl");
        assert!(
            handle.has_in_memory_fallback_secret_for_test(),
            "one-time session reconnect password must initially reside in zeroizing vault"
        );
        let epoch1 = ctrl.session_snapshot().session_epoch;

        // Expire/clear host ResumeTokens and drop QUIC connection -> forces Stage B one-time password fallback!
        host.clear_resume_tokens_for_test();
        ctrl.simulate_controller_quic_drop_for_test();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
        while tokio::time::Instant::now() < deadline {
            let s = ctrl.session_snapshot();
            if s.state == SessionFsmState::Active && s.session_epoch > epoch1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(ctrl.session_snapshot().state, SessionFsmState::Active);
        assert!(ctrl.session_snapshot().session_epoch > epoch1);
        assert!(
            !handle.has_in_memory_fallback_secret_for_test(),
            "one-time session password MUST be consumed and zeroized immediately upon fallback re-auth!"
        );

        ctrl.disconnect();
        ctrl.shutdown().await;
        host.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dedicated_channel_lifecycle_access_control_and_secret_isolation() {
        let root = std::env::temp_dir().join(format!(
            "rd_session_dedicated_channel_{}_{}",
            std::process::id(),
            unix_ms()
        ));
        let host_dir = root.join("host");
        let _ = std::fs::create_dir_all(&host_dir);

        let free_port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind free port");
            l.local_addr().unwrap().port()
        };

        let host = RemoteDesktopNode::open(&host_dir, None).expect("open host");
        host.set_capture_backend_for_test("synthetic");
        host.set_headless_audio(true);
        let _hid = host.start().await.expect("start host");

        // 1. Default baseline: embedded relay is OFF
        assert!(!host.dedicated_channel_status().enabled);
        assert!(!host.dedicated_channel_status().embedded_relay.running);

        // 2. Enable embedded loopback relay (cloudflared disabled for deterministic offline test)
        let mut cfg = host.get_config();
        cfg.network.mode = NetworkMode::Auto;
        cfg.network.embedded_relay.enabled = true;
        cfg.network.embedded_relay.local_port = free_port;
        cfg.network.embedded_relay.cloudflared_enabled = false;
        cfg.network.embedded_relay.auto_register_local_relay = false;
        cfg.network.embedded_relay.access_mode = rd_core::EmbeddedRelayAccessMode::TrustedAndInvites;
        host.update_config(cfg.clone())
            .await
            .expect("enable embedded relay");

        let st = host.dedicated_channel_status();
        assert!(st.enabled);
        assert!(!st.suppressed_by_network_mode);
        assert!(st.embedded_relay.running);
        assert_eq!(
            st.embedded_relay.listen_addr.as_deref(),
            Some(format!("127.0.0.1:{free_port}").as_str())
        );

        // 3. Local /healthz probe succeeds
        let probe = host.probe_dedicated_channel(None).await;
        assert!(
            probe.local_relay_ok,
            "expected local embedded relay probe OK, got: {}",
            probe.local_relay_message
        );

        // 4. Secret isolation: saving Tunnel Token MUST NOT leak into config.toml, diagnostics, or audit log
        let secret_token = "eyJTestSecretTokenPayloadForRdSessionAudit9876543210";
        let st_tok = host
            .set_cloudflare_tunnel_token(&format!("cloudflared service install {secret_token}"))
            .await
            .expect("save tunnel token");
        assert!(st_tok.token_configured);

        let toml_on_disk = std::fs::read_to_string(host_dir.join("config.toml")).unwrap();
        assert!(!toml_on_disk.contains(secret_token));
        let diag_json = host.export_sanitized_diagnostics().unwrap();
        assert!(!diag_json.contains(secret_token));
        let audits = host.security_audit(20).unwrap();
        assert!(audits
            .iter()
            .any(|a| a.event_type == "cloudflare_tunnel_token_updated"));
        assert!(audits.iter().all(|a| !a.detail.contains(secret_token)));

        let st_cleared = host
            .clear_cloudflare_tunnel_token()
            .await
            .expect("clear token");
        assert!(!st_cleared.token_configured);

        // 5. Dynamic AccessControl: unauthorized peer is denied, then trusted peer is admitted
        let mut peer_net_cfg = NetworkConfig {
            mode: NetworkMode::Private,
            lan_discovery: false,
            official_discovery: false,
            ..Default::default()
        };
        peer_net_cfg.relay.official_enabled = false;
        peer_net_cfg.relay.custom_enabled = true;
        peer_net_cfg.relay.custom_urls = vec![format!("http://127.0.0.1:{free_port}")];

        let rogue_engine = NetworkEngine::new();
        let rogue_key = rd_network::SecretKey::generate();
        rogue_engine
            .start(
                rogue_key,
                "RoguePeer".into(),
                rd_core::CapabilityManifest::default(),
                peer_net_cfg.clone(),
                rd_core::AppConfig::default().security,
            )
            .await
            .expect("start rogue engine");

        let deny_deadline = tokio::time::Instant::now() + Duration::from_secs(6);
        while tokio::time::Instant::now() < deny_deadline {
            if host.dedicated_channel_status().embedded_relay.denied_connects >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            host.dedicated_channel_status().embedded_relay.denied_connects >= 1,
            "rogue endpoint should be denied by TrustedAndInvites embedded relay"
        );
        rogue_engine.shutdown().await;

        let trusted_key = rd_network::SecretKey::generate();
        let trusted_id = trusted_key.public().to_string();
        host.upsert_trusted_device(
            &trusted_id,
            "TrustedPeer",
            rd_core::TrustStatus::Trusted,
            false,
            "windows",
            SessionPermissions::from_preset(rd_core::PermissionPreset::StandardControl),
        )
        .expect("trust peer");

        let trusted_engine = NetworkEngine::new();
        trusted_engine
            .start(
                trusted_key,
                "TrustedPeer".into(),
                rd_core::CapabilityManifest::default(),
                peer_net_cfg,
                rd_core::AppConfig::default().security,
            )
            .await
            .expect("start trusted engine");

        let allow_deadline = tokio::time::Instant::now() + Duration::from_secs(6);
        while tokio::time::Instant::now() < allow_deadline {
            if host.dedicated_channel_status().embedded_relay.allowed_connects >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            host.dedicated_channel_status().embedded_relay.allowed_connects >= 1,
            "trusted peer should be admitted by embedded relay"
        );
        trusted_engine.shutdown().await;

        // 6. LanOnly mode strictly suppresses embedded relay
        cfg.network.mode = NetworkMode::LanOnly;
        host.update_config(cfg).await.expect("switch to lan_only");
        let st_lan = host.dedicated_channel_status();
        assert!(st_lan.suppressed_by_network_mode);
        assert!(!st_lan.embedded_relay.running);

        host.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }
}
