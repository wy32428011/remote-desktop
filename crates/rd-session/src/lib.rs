pub mod controller;
pub mod events;
pub mod host;
pub mod node;
pub mod state;
pub mod wire;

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
}
