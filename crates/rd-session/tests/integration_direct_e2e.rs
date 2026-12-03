use bytes::Bytes;
use parking_lot::Mutex;
use rd_core::{
    unix_ms, AppConfig, DeviceIdentity, DisplayInfo, NetworkConfig, NetworkMode, PermissionPreset,
    RdError, Result, SessionPermissions, VideoCodec,
};
use rd_input::{InputInjector, MouseBtn, SystemShortcut};
use rd_media::{
    send_encoded_frame_hybrid, ConfigAckGate, DecodedReadyFrame, OutgoingEncodedVideoFrame,
    VideoRxConfig, VideoRxPipeline, VideoTxStats,
};
use rd_network::{EndpointAddr, EndpointConnectTarget, NetworkEngine, SecretKey};
use rd_protocol::{pb, ChannelId, ControlFrame, MessageType, VIDEO_FLAG_KEYFRAME};
use rd_render::ViewportInputEvent;
use rd_session::{ConnectOptions, RemoteDesktopNode, SessionFsmState};
use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;

#[derive(Default)]
struct RecorderState {
    held_keys: HashSet<(u16, bool)>,
    key_events: usize,
    mouse_events: usize,
    release_calls: usize,
}

struct MockRecorderInjector(Arc<Mutex<RecorderState>>);

impl InputInjector for MockRecorderInjector {
    fn move_mouse_abs(&mut self, _d: &DisplayInfo, _x: f32, _y: f32) -> Result<()> {
        self.0.lock().mouse_events += 1;
        Ok(())
    }

    fn move_mouse_rel(&mut self, _dx: i32, _dy: i32) -> Result<()> {
        self.0.lock().mouse_events += 1;
        Ok(())
    }

    fn mouse_button_at(
        &mut self,
        _d: Option<&DisplayInfo>,
        _coords: Option<(f32, f32)>,
        _button: MouseBtn,
        _pressed: bool,
    ) -> Result<()> {
        self.0.lock().mouse_events += 1;
        Ok(())
    }

    fn mouse_wheel(&mut self, _dx: i16, _dy: i16) -> Result<()> {
        self.0.lock().mouse_events += 1;
        Ok(())
    }

    fn key_event(&mut self, scancode: u16, extended: bool, pressed: bool) -> Result<()> {
        let mut st = self.0.lock();
        st.key_events += 1;
        if pressed {
            st.held_keys.insert((scancode, extended));
        } else {
            st.held_keys.remove(&(scancode, extended));
        }
        Ok(())
    }

    fn inject_unicode_text(&mut self, _text: &str) -> Result<()> {
        Ok(())
    }

    fn release_all_inputs(&mut self) -> Result<()> {
        let mut st = self.0.lock();
        st.release_calls += 1;
        st.held_keys.clear();
        Ok(())
    }

    fn send_shortcut(&mut self, _kind: SystemShortcut) -> Result<()> {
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
    recorder: Arc<Mutex<RecorderState>>,
) -> (
    std::path::PathBuf,
    RemoteDesktopNode,
    DeviceIdentity,
    RemoteDesktopNode,
    DeviceIdentity,
) {
    let root = std::env::temp_dir().join(format!("rd_int_e2e_{tag}_{}", unix_ms()));
    let _ = std::fs::remove_dir_all(&root);

    let host = RemoteDesktopNode::open(&root.join("host"), None).unwrap();
    let ctrl = RemoteDesktopNode::open(&root.join("ctrl"), None).unwrap();

    host.set_network_mode_for_test(lan_only_net());
    ctrl.set_network_mode_for_test(lan_only_net());
    host.set_capture_backend_for_test("synthetic");
    host.set_headless_audio(true);
    ctrl.set_headless_audio(true);
    let rec = Arc::clone(&recorder);
    host.set_injector_factory_for_test(Arc::new(move || {
        Box::new(MockRecorderInjector(Arc::clone(&rec)))
    }));

    let hid = host.start().await.unwrap();
    let cid = ctrl.start().await.unwrap();
    (root, host, hid, ctrl, cid)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn direct_p2p_session_media_input_and_clean_release() {
    let recorder = Arc::new(Mutex::new(RecorderState::default()));
    let (root, host, hid, ctrl, _cid) = setup_pair("direct", Arc::clone(&recorder)).await;

    let issued = host.create_invite(Some(120)).unwrap();
    let compact = issued.to_compact_link().unwrap();
    let parsed = rd_security::ConnectionInvite::parse_and_filter(
        &compact,
        NetworkMode::LanOnly,
        &[],
    )
    .unwrap();
    assert_eq!(parsed.endpoint_id, hid.endpoint_id);

    let keyframe_count = Arc::new(AtomicUsize::new(0));
    let kf_clone = Arc::clone(&keyframe_count);
    ctrl.connect_with_frame_hook(
        ConnectOptions {
            endpoint_id: parsed.endpoint_id,
            relay_urls: parsed.relay_urls,
            direct_addrs: parsed.direct_addresses,
            auth_method: "invite".into(),
            invite_id: parsed.invite_id,
            invite_token: parsed.invite_token,
            requested_preset: "full".into(),
            quality_preset: "balanced".into(),
            headless_viewport: true,
            ..Default::default()
        },
        Some(Arc::new(move |frame: &DecodedReadyFrame| {
            if frame.is_keyframe {
                kf_clone.fetch_add(1, Ordering::Relaxed);
            }
        })),
    )
    .await
    .expect("Direct P2P invite connect succeeds");

    assert_eq!(ctrl.session_snapshot().state, SessionFsmState::Active);

    // Wait for Direct path establishment and synthetic video pipeline delivery
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while (ctrl.received_video_frames_count() < 2 || keyframe_count.load(Ordering::Relaxed) < 1)
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(
        ctrl.received_video_frames_count() >= 2 && keyframe_count.load(Ordering::Relaxed) >= 1,
        "controller must receive video frames on direct link"
    );

    let diag = ctrl.diagnostics_summary();
    assert!(
        diag.telemetry.path_kind.is_direct(),
        "LanOnly connection should select Direct path, got {:?}",
        diag.telemetry.path_kind
    );
    assert!(
        !ctrl.session_snapshot().view_only,
        "FullControl session must not be latched into view_only"
    );
    if let Some(net) = &diag.network {
        assert!(
            net.proxy_bypass_active,
            "default ProxyMode::Direct must report proxy_bypass_active=true"
        );
        for addr in &net.direct_addresses {
            assert!(
                !addr.starts_with("198.18.") && !addr.starts_with("198.19.") && !addr.starts_with("169.254."),
                "direct_addresses must not contain proxy TUN or APIPA addresses: {addr}"
            );
        }
    }
    // Wait briefly for controller 250ms telemetry tick to sync rx_fps / bitrate / frames_decoded
    tokio::time::sleep(Duration::from_millis(320)).await;
    let tsnap = ctrl.telemetry_snapshot();
    assert!(
        tsnap.frames_decoded >= 2,
        "controller telemetry frames_decoded must advance, got {}",
        tsnap.frames_decoded
    );
    assert!(
        tsnap.bitrate_kbps > 0 || tsnap.rx_fps > 0.0,
        "controller telemetry should reflect live received throughput/fps (bitrate_kbps={}, rx_fps={})",
        tsnap.bitrate_kbps,
        tsnap.rx_fps
    );

    // Hold a key remotely and verify clean release on disconnect
    ctrl.inject_test_input(ViewportInputEvent::Key {
        scancode: 0x1E,
        extended: false,
        pressed: true,
    })
    .unwrap();

    let key_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while recorder.lock().held_keys.is_empty() && tokio::time::Instant::now() < key_deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(recorder.lock().held_keys.len(), 1);

    ctrl.disconnect();
    let rel_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while recorder.lock().release_calls == 0 && tokio::time::Instant::now() < rel_deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    {
        let st = recorder.lock();
        assert!(st.release_calls >= 1, "disconnect must trigger release_all_inputs");
        assert!(st.held_keys.is_empty(), "held remote keys must be cleared");
    }

    host.shutdown().await;
    ctrl.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn security_boundary_unattended_disabled_and_sanitized_export() {
    // 1. Security baseline: unattended access MUST default to OFF, and enabling requires a host password
    let default_cfg = AppConfig::default();
    assert!(
        !default_cfg.security.unattended_access,
        "default config must keep unattended_access=false"
    );
    assert!(!default_cfg.effective_policy().unattended_allowed);

    let cfg = AppConfig {
        network: lan_only_net(),
        security: rd_core::SecuritySettings {
            unattended_access: true,
            ..Default::default()
        },
        ..Default::default()
    };

    let recorder = Arc::new(Mutex::new(RecorderState::default()));
    let (root, host, _hid, _ctrl, _cid) = setup_pair("sec_export", Arc::clone(&recorder)).await;
    assert!(
        host.update_config(cfg.clone()).await.is_err(),
        "enabling unattended_access without a configured Argon2id host password MUST be rejected"
    );
    assert!(!host.get_config().security.unattended_access);

    host.set_host_password("UltraSecretPass!99").unwrap();
    let saved_cfg = host.update_config(cfg).await.unwrap();
    assert!(
        saved_cfg.security.unattended_access,
        "enabling unattended_access with a host password should persist"
    );
    let inv = host.create_invite(Some(120)).unwrap();

    // 2. Sanitized diagnostics must redact sensitive tokens/passwords
    let exported = host.export_sanitized_diagnostics().unwrap();
    assert!(!exported.contains("UltraSecretPass!99"));
    assert!(!exported.contains(&inv.invite_token));
    assert!(!exported.contains("PRIVATE KEY"));

    // 3. Unauthenticated peer sending action frames causes 0 OS side effects
    let rogue = NetworkEngine::new();
    rogue
        .start(
            SecretKey::generate(),
            "Rogue".into(),
            Default::default(),
            lan_only_net(),
            Default::default(),
        )
        .await
        .unwrap();
    let addr: EndpointAddr = serde_json::from_str(&host.local_address().unwrap()).unwrap();
    let conn = rogue.connect(EndpointConnectTarget::Addr(addr)).await.unwrap();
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
    let forged_input = ControlFrame::from_proto(
        MessageType::InputEvent,
        2,
        0,
        &pb::InputEvent {
            pointer_seq: 1,
            topology_epoch: 1,
            display_numeric_id: 0,
            kind: Some(pb::input_event::Kind::Key(pb::KeyEvent {
                scancode: 0x20,
                extended: false,
                pressed: true,
            })),
        },
    )
    .unwrap();
    let _ = rd_network::stream::send_control(&mut send, &forged_input).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(recorder.lock().key_events, 0);
    assert_eq!(recorder.lock().mouse_events, 0);

    rogue.shutdown().await;
    host.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relay_policy_and_stream_fallback_path() {
    // Verify EffectivePolicy matrix
    let mut cfg = AppConfig::default();
    cfg.network.mode = NetworkMode::LanOnly;
    cfg.network.relay.official_enabled = true;
    cfg.network.official_discovery = true;
    let p_lan = cfg.effective_policy();
    assert!(!p_lan.official_relay_active);
    assert!(!p_lan.official_discovery_active);
    assert!(!p_lan.public_candidates_allowed);

    cfg.network.mode = NetworkMode::DirectOnly;
    let p_direct = cfg.effective_policy();
    assert!(!p_direct.official_relay_active);
    assert!(!p_direct.custom_relay_active);

    // Verify QUIC short-stream fallback (e.g., when datagrams disabled / Relay active)
    let mut net_cfg = lan_only_net();
    net_cfg.quic.datagram_enabled = false;
    let sec = rd_core::SecuritySettings::default();

    let tx_net = NetworkEngine::new();
    let rx_net = NetworkEngine::new();
    tx_net
        .start(
            SecretKey::generate(),
            "Tx".into(),
            Default::default(),
            net_cfg.clone(),
            sec.clone(),
        )
        .await
        .unwrap();
    rx_net
        .start(
            SecretKey::generate(),
            "Rx".into(),
            Default::default(),
            net_cfg,
            sec,
        )
        .await
        .unwrap();

    let rx_addr = rx_net.get_address().unwrap();
    let (rx_conn_res, tx_conn_res) =
        tokio::join!(rx_net.accept(), tx_net.connect(EndpointConnectTarget::Addr(rx_addr)));
    let rx_conn = rx_conn_res.unwrap();
    let tx_conn = tx_conn_res.unwrap();

    assert!(
        tx_conn.max_datagram_size().is_none(),
        "datagrams disabled -> max_datagram_size must be None"
    );

    let gate = ConfigAckGate::new();
    gate.mark_config_sent(1);
    gate.on_ack(1, true);

    let mut rx_pipe = VideoRxPipeline::new(VideoRxConfig::default());
    let ack = rx_pipe.apply_video_config(
        pb::VideoConfig {
            config_id: 1,
            codec: "h264".into(),
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 4000,
            parameter_sets: vec![0, 0, 0, 1, 0x67, 0x42],
            ..Default::default()
        },
        1,
        "test-dec",
        false,
    );
    assert!(ack.accepted);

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
        data: Bytes::from_static(&[0, 0, 0, 1, 0x65, 0x88, 9, 8]),
        encode_us: 1000,
    };
    let p_frame = OutgoingEncodedVideoFrame {
        config_id: 1,
        frame_id: 2,
        capture_timestamp: 17_666,
        codec: VideoCodec::H264,
        width: 1920,
        height: 1080,
        flags: 0,
        is_keyframe: false,
        parameter_sets: Bytes::new(),
        display_numeric_id: 0,
        display_rotation: 0,
        topology_epoch: 1,
        data: Bytes::from_static(&[0, 0, 0, 1, 0x41, 0x9a, 1, 2]),
        encode_us: 600,
    };

    let limiter = Arc::new(Semaphore::new(4));
    let mut tx_stats = VideoTxStats::default();
    send_encoded_frame_hybrid(&tx_conn, 1, &idr, &limiter, &mut tx_stats, Some(&gate))
        .await
        .unwrap();
    send_encoded_frame_hybrid(&tx_conn, 1, &p_frame, &limiter, &mut tx_stats, Some(&gate))
        .await
        .unwrap();

    assert_eq!(tx_stats.keyframes_sent, 1);
    assert_eq!(tx_stats.pframes_sent_stream_fallback, 1);

    // Receive both unidirectional short streams on rx_conn
    let mut got_frames = Vec::new();
    for _ in 0..2 {
        let (hdr, recv) = rx_conn.accept_uni_with_header().await.unwrap();
        assert_eq!(hdr.channel, ChannelId::Video);
        let pkt = rd_network::stream::recv_video_short_stream(
            recv,
            2 * 1024 * 1024,
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        let outcome = rx_pipe.on_incoming_packet(&pkt, true);
        if let Some(f) = outcome.frame {
            got_frames.push(f);
        }
    }

    assert_eq!(got_frames.len(), 2);
    assert!(got_frames[0].is_keyframe);
    assert!(!got_frames[1].is_keyframe);
    assert_eq!(got_frames[1].frame_id, 2);

    tx_net.shutdown().await;
    rx_net.shutdown().await;

    // Also confirm SessionPermissions clamps unattended cleanly against host policy
    let mut req = SessionPermissions::from_preset(PermissionPreset::FullControl);
    assert!(!req.unattended);
    req.unattended = true;
    let policy_off = SessionPermissions::from_preset(PermissionPreset::FullControl);
    assert!(!req.clamp_to(&policy_off).unattended);
    let mut policy_on = policy_off;
    policy_on.unattended = true;
    assert!(req.clamp_to(&policy_on).unattended);
    assert_eq!(
        RdError::Auth("test".into()).to_string(),
        "认证失败: test"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unattended_access_and_independent_video_params_e2e() {
    let recorder = Arc::new(Mutex::new(RecorderState::default()));
    let (root, host, hid, ctrl, cid) = setup_pair("unattended_e2e", Arc::clone(&recorder)).await;
    let host_addr: EndpointAddr = serde_json::from_str(&host.local_address().unwrap()).unwrap();
    let direct_addrs: Vec<String> = host_addr.ip_addrs().map(|a| a.to_string()).collect();

    // 1. Default OFF: unattended auth MUST be rejected before opt-in
    let err_off = ctrl
        .connect(ConnectOptions {
            endpoint_id: hid.endpoint_id.clone(),
            direct_addrs: direct_addrs.clone(),
            auth_method: "unattended".into(),
            password: "Unattended#Pass2026".into(),
            requested_preset: "standard".into(),
            headless_viewport: true,
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(
        err_off.to_string().contains("未开启无人值守"),
        "expected unattended disabled error, got: {err_off}"
    );

    // 2. Enable unattended with strong password + require_trusted_device=true
    host.set_host_password("Unattended#Pass2026").unwrap();
    let mut cfg = host.get_config();
    cfg.security.unattended_access = true;
    cfg.security.unattended_require_trusted_device = true;
    host.update_config(cfg).await.unwrap();

    // Untrusted controller MUST be rejected when unattended_require_trusted_device=true
    let err_untrusted = ctrl
        .connect(ConnectOptions {
            endpoint_id: hid.endpoint_id.clone(),
            direct_addrs: direct_addrs.clone(),
            auth_method: "unattended".into(),
            password: "Unattended#Pass2026".into(),
            requested_preset: "standard".into(),
            headless_viewport: true,
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(
        err_untrusted.to_string().contains("受信任设备"),
        "expected trusted-device restriction error, got: {err_untrusted}"
    );

    // 3. Trust controller with unattended permission enabled -> unattended password connect succeeds WITHOUT interactive prompt
    let mut trusted_perms = SessionPermissions::from_preset(PermissionPreset::StandardControl);
    trusted_perms.unattended = true;
    host.upsert_trusted_device(
        &cid.endpoint_id,
        "AdminLaptop",
        rd_core::TrustStatus::Trusted,
        true,
        "windows",
        trusted_perms,
    )
    .unwrap();

    ctrl.connect(ConnectOptions {
        endpoint_id: hid.endpoint_id.clone(),
        direct_addrs: direct_addrs.clone(),
        auth_method: "unattended".into(),
        password: "Unattended#Pass2026".into(),
        requested_preset: "standard".into(),
        resolution_mode: Some("1080p".into()),
        quality_level: Some("high".into()),
        target_width: Some(1920),
        target_height: Some(1080),
        target_fps: Some(30),
        target_bitrate_kbps: Some(10_000),
        adaptive_bitrate: Some(false),
        headless_viewport: true,
        ..Default::default()
    })
    .await
    .expect("unattended password auth should succeed for trusted device");

    let snap = ctrl.session_snapshot();
    assert!(snap.permissions.unattended);
    assert_eq!(snap.resolution_mode, "1080p");
    assert_eq!(snap.quality_level, "high");
    assert_eq!(snap.target_fps, 30);
    assert!(!snap.adaptive_bitrate);

    // Dynamically change resolution/quality/FPS independently mid-session
    ctrl.set_video_params(1280, 720, 60, 8_000, false, Some("720p"), Some("standard"), None)
        .unwrap();
    let snap2 = ctrl.session_snapshot();
    assert_eq!(snap2.resolution_mode, "720p");
    assert_eq!(snap2.quality_level, "standard");
    assert_eq!(snap2.target_fps, 60);
    assert_eq!(snap2.target_bitrate_kbps, 8_000);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while ctrl.received_video_frames_count() < 2 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(ctrl.received_video_frames_count() >= 2);
    ctrl.disconnect();
    tokio::time::sleep(Duration::from_millis(150)).await;

    // 4. Trusted device unattended exemption (`auth_method="trusted"`, no password, no interactive approval)
    ctrl.connect(ConnectOptions {
        endpoint_id: hid.endpoint_id.clone(),
        direct_addrs: direct_addrs.clone(),
        auth_method: "trusted".into(),
        requested_preset: "standard".into(),
        headless_viewport: true,
        ..Default::default()
    })
    .await
    .expect("trusted device with unattended permission should connect without prompt");
    assert!(ctrl.session_snapshot().permissions.unattended);
    ctrl.disconnect();
    tokio::time::sleep(Duration::from_millis(150)).await;

    // 5. Clearing host password MUST automatically disable unattended access and block future unattended attempts
    host.clear_host_password().unwrap();
    assert!(!host.get_config().security.unattended_access);
    let err_after_clear = ctrl
        .connect(ConnectOptions {
            endpoint_id: hid.endpoint_id.clone(),
            direct_addrs,
            auth_method: "unattended".into(),
            password: "Unattended#Pass2026".into(),
            requested_preset: "standard".into(),
            headless_viewport: true,
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(err_after_clear.to_string().contains("未开启无人值守"));

    let audits = host.security_audit(50).unwrap();
    assert!(audits.iter().any(|a| a.event_type == "unattended_session_granted"));
    assert!(audits.iter().any(|a| a.event_type == "unattended_trusted_granted"));
    assert!(audits
        .iter()
        .any(|a| a.event_type == "unattended_disabled_password_cleared"));

    host.shutdown().await;
    ctrl.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}
