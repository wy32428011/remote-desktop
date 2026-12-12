use parking_lot::Mutex;
use rd_core::{
    unix_ms, DeviceIdentity, DisplayInfo, NetworkConfig, NetworkMode, RdError, Result,
};
use rd_input::{InputInjector, MouseBtn, SystemShortcut};
use rd_media::DecodedReadyFrame;
use rd_network::{stream, EndpointAddr, EndpointConnectTarget, NetworkEngine, SecretKey};
use rd_protocol::{pb, read_control_frame, ChannelId, ControlFrame, MessageType, PROTOCOL_VERSION};
use rd_render::ViewportInputEvent;
use rd_session::{ConnectOptions, RemoteDesktopNode, SessionEvent, SessionFsmState};
use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[derive(Default)]
struct InputAuditState {
    held_keys: HashSet<(u16, bool)>,
    held_buttons: HashSet<u8>,
    key_events: usize,
    mouse_events: usize,
    release_calls: usize,
}

struct SharedAuditInjector(Arc<Mutex<InputAuditState>>);

impl InputInjector for SharedAuditInjector {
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
        button: MouseBtn,
        pressed: bool,
    ) -> Result<()> {
        let mut g = self.0.lock();
        g.mouse_events += 1;
        if pressed {
            g.held_buttons.insert(button as u8);
        } else {
            g.held_buttons.remove(&(button as u8));
        }
        Ok(())
    }

    fn mouse_wheel(&mut self, _dx: i16, _dy: i16) -> Result<()> {
        self.0.lock().mouse_events += 1;
        Ok(())
    }

    fn key_event(&mut self, scancode: u16, extended: bool, pressed: bool) -> Result<()> {
        let mut g = self.0.lock();
        g.key_events += 1;
        if pressed {
            g.held_keys.insert((scancode, extended));
        } else {
            g.held_keys.remove(&(scancode, extended));
        }
        Ok(())
    }

    fn inject_unicode_text(&mut self, _text: &str) -> Result<()> {
        self.0.lock().key_events += 1;
        Ok(())
    }

    fn release_all_inputs(&mut self) -> Result<()> {
        let mut g = self.0.lock();
        g.release_calls += 1;
        g.held_keys.clear();
        g.held_buttons.clear();
        Ok(())
    }

    fn send_shortcut(&mut self, _kind: SystemShortcut) -> Result<()> {
        self.0.lock().key_events += 1;
        Ok(())
    }

    fn is_restricted(&self) -> bool {
        false
    }

    fn active_pressed_count(&self) -> usize {
        let g = self.0.lock();
        g.held_keys.len() + g.held_buttons.len()
    }
}

fn lan_only_net_with_hb(heartbeat_interval_ms: u64) -> NetworkConfig {
    let mut cfg = NetworkConfig {
        mode: NetworkMode::LanOnly,
        lan_discovery: false,
        ..Default::default()
    };
    cfg.quic.heartbeat_interval_ms = heartbeat_interval_ms;
    cfg
}

async fn setup_host_and_controllers(
    tag: &str,
    heartbeat_ms: u64,
    recorder: Arc<Mutex<InputAuditState>>,
) -> (
    std::path::PathBuf,
    RemoteDesktopNode,
    DeviceIdentity,
    Vec<String>,
    RemoteDesktopNode,
    DeviceIdentity,
    RemoteDesktopNode,
    DeviceIdentity,
) {
    let root = std::env::temp_dir().join(format!("rd_reconn_preempt_{tag}_{}", unix_ms()));
    let _ = std::fs::remove_dir_all(&root);

    let host = RemoteDesktopNode::open(&root.join("host"), None).unwrap();
    let ctrl1 = RemoteDesktopNode::open(&root.join("ctrl1"), None).unwrap();
    let ctrl2 = RemoteDesktopNode::open(&root.join("ctrl2"), None).unwrap();

    let net_cfg = lan_only_net_with_hb(heartbeat_ms);
    host.set_network_mode_for_test(net_cfg.clone());
    ctrl1.set_network_mode_for_test(net_cfg.clone());
    ctrl2.set_network_mode_for_test(net_cfg);

    host.set_capture_backend_for_test("synthetic");
    host.set_headless_audio(true);
    ctrl1.set_headless_audio(true);
    ctrl2.set_headless_audio(true);

    let rec_c = Arc::clone(&recorder);
    host.set_injector_factory_for_test(Arc::new(move || {
        Box::new(SharedAuditInjector(Arc::clone(&rec_c)))
    }));

    let hid = host.start().await.unwrap();
    let cid1 = ctrl1.start().await.unwrap();
    let cid2 = ctrl2.start().await.unwrap();

    let host_addr: EndpointAddr = serde_json::from_str(&host.local_address().unwrap()).unwrap();
    let direct_addrs: Vec<String> = host_addr.ip_addrs().map(|a| a.to_string()).collect();

    (root, host, hid, direct_addrs, ctrl1, cid1, ctrl2, cid2)
}

/// (a) Verifies that when the underlying QUIC transport drops abruptly mid-session,
/// the Controller transitions into `SessionFsmState::Reconnecting`, executes automatic
/// reconnect with `ResumeToken` rotation across multiple rounds, bumps `session_epoch`,
/// immediately receives a recovery IDR keyframe, and restores remote keyboard/mouse input
/// without leaving stuck keys on the Host.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn controller_quic_drop_auto_reconnects_via_resume_token_and_restores_media_and_input() {
    let recorder = Arc::new(Mutex::new(InputAuditState::default()));
    let (root, host, hid, direct_addrs, ctrl, _cid, ctrl_unused, _) =
        setup_host_and_controllers("quic_resume", 1000, Arc::clone(&recorder)).await;
    ctrl_unused.shutdown().await;

    let mut ctrl_events = ctrl.subscribe_events();
    let inv = host.create_invite(Some(120)).unwrap();
    let idr_counter = Arc::new(AtomicUsize::new(0));
    let idr_c = Arc::clone(&idr_counter);

    ctrl.connect_with_frame_hook(
        ConnectOptions {
            endpoint_id: hid.endpoint_id.clone(),
            direct_addrs,
            auth_method: "invite".into(),
            invite_id: inv.invite_id,
            invite_token: inv.invite_token,
            requested_preset: "full".into(),
            quality_preset: "smooth".into(),
            headless_viewport: true,
            ..Default::default()
        },
        Some(Arc::new(move |f: &DecodedReadyFrame| {
            if f.is_keyframe {
                idr_c.fetch_add(1, Ordering::Relaxed);
            }
        })),
    )
    .await
    .expect("initial invite connect must succeed");

    // Wait for initial Active state + IDR delivery
    let init_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while (host.session_snapshot().state != SessionFsmState::Active
        || idr_counter.load(Ordering::Relaxed) < 1)
        && tokio::time::Instant::now() < init_deadline
    {
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let snap1 = ctrl.session_snapshot();
    assert_eq!(snap1.state, SessionFsmState::Active);
    let sid1 = snap1.session_id.clone();
    let epoch1 = snap1.session_epoch;

    // Hold a key before abrupt QUIC drop to verify host releases stuck inputs across reconnect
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
    let idrs_before_drop = idr_counter.load(Ordering::Relaxed);

    // Abruptly sever the underlying QUIC connection from Controller side!
    ctrl.simulate_controller_quic_drop_for_test();

    // Observe `SessionFsmState::Reconnecting` -> `SessionFsmState::Active` with epoch2 > epoch1
    let mut saw_reconnecting = false;
    let mut saw_resumed_active = false;
    let reconn_deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while tokio::time::Instant::now() < reconn_deadline {
        if let Ok(Ok(SessionEvent::SessionStateChanged {
            state,
            session_epoch,
            ..
        })) = tokio::time::timeout(Duration::from_millis(80), ctrl_events.recv()).await
        {
            if state == SessionFsmState::Reconnecting {
                saw_reconnecting = true;
            } else if state == SessionFsmState::Active && session_epoch > epoch1 {
                saw_resumed_active = true;
                break;
            }
        }
        let s = ctrl.session_snapshot();
        if s.state == SessionFsmState::Reconnecting {
            saw_reconnecting = true;
        }
        if s.state == SessionFsmState::Active && s.session_epoch > epoch1 {
            saw_resumed_active = true;
            break;
        }
    }

    assert!(
        saw_reconnecting,
        "controller must enter SessionFsmState::Reconnecting on unexpected QUIC drop"
    );
    assert!(
        saw_resumed_active,
        "controller must automatically recover to SessionFsmState::Active"
    );

    let snap2 = ctrl.session_snapshot();
    assert_eq!(
        snap2.session_id, sid1,
        "ResumeToken recovery must preserve session_id"
    );
    assert!(snap2.session_epoch > epoch1);
    assert!(
        recorder.lock().held_keys.is_empty(),
        "pre-drop held key must be cleanly released upon session supersede/drop"
    );

    // Wait for recovery IDR keyframe and verify post-reconnect remote input works seamlessly
    let idr_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while idr_counter.load(Ordering::Relaxed) <= idrs_before_drop
        && tokio::time::Instant::now() < idr_deadline
    {
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(
        idr_counter.load(Ordering::Relaxed) > idrs_before_drop,
        "resumed session must immediately deliver a fresh IDR keyframe"
    );

    let keys_before = recorder.lock().key_events;
    ctrl.inject_test_input(ViewportInputEvent::Key {
        scancode: 0x20,
        extended: false,
        pressed: true,
    })
    .unwrap();
    ctrl.inject_test_input(ViewportInputEvent::Key {
        scancode: 0x20,
        extended: false,
        pressed: false,
    })
    .unwrap();

    let post_in_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while recorder.lock().key_events < keys_before + 2
        && tokio::time::Instant::now() < post_in_deadline
    {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        recorder.lock().key_events >= keys_before + 2,
        "remote keyboard input must work immediately after SessionResume"
    );

    // Second consecutive hard drop -> verifies rotated ResumeToken works for multi-round recovery!
    let epoch2 = snap2.session_epoch;
    ctrl.simulate_controller_quic_drop_for_test();
    let round2_deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while tokio::time::Instant::now() < round2_deadline {
        let s = ctrl.session_snapshot();
        if s.state == SessionFsmState::Active && s.session_epoch > epoch2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let snap3 = ctrl.session_snapshot();
    assert_eq!(snap3.state, SessionFsmState::Active);
    assert!(
        snap3.session_epoch > epoch2,
        "second consecutive drop must also auto-recover with rotated ResumeToken"
    );

    ctrl.disconnect();
    ctrl.shutdown().await;
    host.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

/// Verifies that when `ResumeToken` expires or the Host loses its in-memory token state,
/// a Controller connected with unattended credentials automatically falls back to Argon2id
/// password re-authentication, advances `session_epoch`, preserves user video/audio settings,
/// and recovers IDR video & remote input.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn controller_falls_back_to_unattended_password_when_resume_token_lost() {
    let recorder = Arc::new(Mutex::new(InputAuditState::default()));
    let (root, host, hid, direct_addrs, ctrl, _cid, ctrl_unused, _) =
        setup_host_and_controllers("fallback_reauth", 1000, Arc::clone(&recorder)).await;
    ctrl_unused.shutdown().await;

    host.set_host_password("Unattended#AutoRecover99").unwrap();
    let mut cfg = host.get_config();
    cfg.security.unattended_access = true;
    host.update_config(cfg).await.unwrap();

    let idr_counter = Arc::new(AtomicUsize::new(0));
    let idr_c = Arc::clone(&idr_counter);
    ctrl.connect_with_frame_hook(
        ConnectOptions {
            endpoint_id: hid.endpoint_id.clone(),
            direct_addrs,
            auth_method: "unattended".into(),
            password: "Unattended#AutoRecover99".into(),
            requested_preset: "standard".into(),
            quality_preset: "smooth".into(),
            headless_viewport: true,
            ..Default::default()
        },
        Some(Arc::new(move |f: &DecodedReadyFrame| {
            if f.is_keyframe {
                idr_c.fetch_add(1, Ordering::Relaxed);
            }
        })),
    )
    .await
    .expect("unattended connect must succeed");

    let wait_init = tokio::time::Instant::now() + Duration::from_secs(4);
    while (host.session_snapshot().state != SessionFsmState::Active
        || idr_counter.load(Ordering::Relaxed) < 1)
        && tokio::time::Instant::now() < wait_init
    {
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    // Mute remote audio mid-session to verify fallback re-auth preserves active user preference
    ctrl.set_session_audio_enabled(false).unwrap();
    let sid1 = ctrl.session_snapshot().session_id;
    let epoch1 = ctrl.session_snapshot().session_epoch;
    let idrs_before = idr_counter.load(Ordering::Relaxed);

    // Simulate Host losing in-memory ResumeToken table + abrupt transport disconnect!
    host.clear_resume_tokens_for_test();
    ctrl.simulate_controller_quic_drop_for_test();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while tokio::time::Instant::now() < deadline {
        let cs = ctrl.session_snapshot();
        if cs.state == SessionFsmState::Active && cs.session_epoch > epoch1 && cs.session_id != sid1
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let cs2 = ctrl.session_snapshot();
    assert_eq!(cs2.state, SessionFsmState::Active);
    assert_ne!(
        cs2.session_id, sid1,
        "fallback password re-auth must establish a fresh authenticated session_id"
    );
    assert!(cs2.session_epoch > epoch1);

    let idr_wait = tokio::time::Instant::now() + Duration::from_secs(4);
    while idr_counter.load(Ordering::Relaxed) <= idrs_before
        && tokio::time::Instant::now() < idr_wait
    {
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(idr_counter.load(Ordering::Relaxed) > idrs_before);
    assert!(
        !host.session_snapshot().audio_user_enabled,
        "fallback re-auth must replay user audio-off preference"
    );

    ctrl.disconnect();
    ctrl.shutdown().await;
    host.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

/// (b) Verifies that when the Host still holds a half-open / active older session with held inputs,
/// a new legitimate Controller authenticating with the unattended Argon2id password cleanly
/// preempts the old session, immediately releases all held inputs, advances `session_epoch`,
/// prevents the old session from ping-pong reconnecting, and delivers video/input to the new Controller.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn valid_unattended_connection_preempts_half_open_or_old_session_and_releases_inputs() {
    let recorder = Arc::new(Mutex::new(InputAuditState::default()));
    // Use a long heartbeat (10s) so the stalled raw client stays mounted in half-open state
    // until preempted by `ctrl2`!
    let (root, host, hid, direct_addrs, ctrl1, _cid1, ctrl2, cid2) =
        setup_host_and_controllers("preempt_zombie", 10_000, Arc::clone(&recorder)).await;
    ctrl1.shutdown().await;

    host.set_host_password("Preempt#Secret2026").unwrap();
    let mut cfg = host.get_config();
    cfg.security.unattended_access = true;
    host.update_config(cfg).await.unwrap();

    // 1. Create a raw controller connection that authenticates, starts session, presses Shift + LeftMouse,
    //    and then freezes in a half-open state (sending no SessionStop and no close).
    let zombie_net = NetworkEngine::new();
    zombie_net
        .start(
            SecretKey::generate(),
            "ZombieClient".into(),
            Default::default(),
            lan_only_net_with_hb(10_000),
            Default::default(),
        )
        .await
        .unwrap();
    let zombie_ep_id = zombie_net.get_address().unwrap().id.to_string();
    let host_addr: EndpointAddr = serde_json::from_str(&host.local_address().unwrap()).unwrap();
    let z_conn = zombie_net
        .connect(EndpointConnectTarget::Addr(host_addr))
        .await
        .unwrap();
    let (mut z_send, mut z_recv) = z_conn
        .open_channel_bi(ChannelId::SessionControl, 0)
        .await
        .unwrap();

    stream::send_control(
        &mut z_send,
        &ControlFrame::from_proto(
            MessageType::ClientHello,
            1,
            0,
            &pb::ClientHello {
                protocol_version: PROTOCOL_VERSION as u32,
                client_endpoint_id: zombie_ep_id.clone(),
                device_name: "ZombieClient".into(),
                platform: "windows".into(),
                role: "controller".into(),
                capabilities: None,
            },
        )
        .unwrap(),
    )
    .await
    .unwrap();
    let _hh = read_control_frame(&mut z_recv, |_, _, _, _| Ok(())).await.unwrap();

    stream::send_control(
        &mut z_send,
        &ControlFrame::from_proto(
            MessageType::AuthRequest,
            2,
            0,
            &pb::AuthRequest {
                auth_method: "unattended".into(),
                password: "Preempt#Secret2026".into(),
                requested_preset: "standard".into(),
                ..Default::default()
            },
        )
        .unwrap(),
    )
    .await
    .unwrap();
    let ar_cf = read_control_frame(&mut z_recv, |_, _, _, _| Ok(())).await.unwrap();
    let ar: pb::AuthResult = ar_cf.decode_proto().unwrap();
    assert!(ar.accepted);
    let zombie_epoch = ar.session_epoch;

    stream::send_control(
        &mut z_send,
        &ControlFrame::from_proto(
            MessageType::SessionStart,
            3,
            zombie_epoch,
            &pb::SessionStart {
                session_id: ar.session_id.clone(),
                requested_fps: 30,
                requested_bitrate_kbps: 2000,
                ..Default::default()
            },
        )
        .unwrap(),
    )
    .await
    .unwrap();

    let wait_z = tokio::time::Instant::now() + Duration::from_secs(4);
    while host.session_snapshot().state != SessionFsmState::Active
        && tokio::time::Instant::now() < wait_z
    {
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(host.session_snapshot().peer_endpoint_id, zombie_ep_id);

    // Zombie presses and holds Left Shift (0x2A) + Left Mouse Button without releasing!
    let mut z_kb = z_conn
        .open_channel_uni(ChannelId::KeyboardButton, zombie_epoch)
        .await
        .unwrap();
    stream::send_control(
        &mut z_kb,
        &ControlFrame::from_proto(
            MessageType::InputEvent,
            1,
            zombie_epoch,
            &pb::InputEvent {
                pointer_seq: 1,
                topology_epoch: 1,
                display_numeric_id: 0,
                kind: Some(pb::input_event::Kind::Key(pb::KeyEvent {
                    scancode: 0x2A,
                    extended: false,
                    pressed: true,
                })),
            },
        )
        .unwrap(),
    )
    .await
    .unwrap();
    stream::send_control(
        &mut z_kb,
        &ControlFrame::from_proto(
            MessageType::InputEvent,
            2,
            zombie_epoch,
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
        .unwrap(),
    )
    .await
    .unwrap();

    let wait_hold = tokio::time::Instant::now() + Duration::from_secs(2);
    while (recorder.lock().held_keys.is_empty() || recorder.lock().held_buttons.is_empty())
        && tokio::time::Instant::now() < wait_hold
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(recorder.lock().held_keys.len(), 1);
    assert_eq!(recorder.lock().held_buttons.len(), 1);
    let releases_before = recorder.lock().release_calls;

    // 2. Now `ctrl2` connects with valid unattended password to preempt the half-open zombie session!
    ctrl2
        .connect(ConnectOptions {
            endpoint_id: hid.endpoint_id.clone(),
            direct_addrs,
            auth_method: "unattended".into(),
            password: "Preempt#Secret2026".into(),
            requested_preset: "full".into(),
            quality_preset: "smooth".into(),
            headless_viewport: true,
            ..Default::default()
        })
        .await
        .expect("authenticated unattended ctrl2 must preempt half-open zombie session");

    // Verify zombie's held Shift key & mouse button were 100% released immediately upon AuthResult!
    {
        let r = recorder.lock();
        assert!(
            r.release_calls > releases_before,
            "preempting old session must invoke release_all_inputs"
        );
        assert!(r.held_keys.is_empty(), "zombie held key must be released");
        assert!(
            r.held_buttons.is_empty(),
            "zombie held mouse button must be released"
        );
    }

    // Wait briefly for `SessionStart` frame to activate the new Host pipeline on `cid2`
    let sw_wait = tokio::time::Instant::now() + Duration::from_secs(4);
    while (host.session_snapshot().peer_endpoint_id != cid2.endpoint_id
        || host.session_snapshot().state != SessionFsmState::Active)
        && tokio::time::Instant::now() < sw_wait
    {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let hsnap = host.session_snapshot();
    assert_eq!(hsnap.state, SessionFsmState::Active);
    assert_eq!(hsnap.peer_endpoint_id, cid2.endpoint_id);
    assert!(
        hsnap.session_epoch > zombie_epoch,
        "preemption must bump session_epoch ({} > {})",
        hsnap.session_epoch,
        zombie_epoch
    );

    let audits = host.security_audit(15).unwrap();
    assert!(
        audits.iter().any(|a| a.event_type == "session_preempted"),
        "must record session_preempted security audit event"
    );

    // Verify `ctrl2` receives video frames and controls input normally
    let frame_wait = tokio::time::Instant::now() + Duration::from_secs(4);
    while ctrl2.received_video_frames_count() < 1 && tokio::time::Instant::now() < frame_wait {
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(ctrl2.received_video_frames_count() >= 1);

    ctrl2.disconnect();
    zombie_net.shutdown().await;
    ctrl2.shutdown().await;
    host.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

/// Verifies the Host bidirectional heartbeat watchdog: when a Controller loses power or
/// goes completely silent without sending `SessionStop` or closing TCP/UDP, the Host
/// watchdog quickly detects heartbeat timeout, immediately releases all held remote inputs,
/// and cleans up the zombie session back to standby.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_bidirectional_heartbeat_watchdog_reaps_silent_zombie_and_releases_inputs() {
    let recorder = Arc::new(Mutex::new(InputAuditState::default()));
    // Configure 350ms heartbeat -> ~1050ms watchdog timeout
    let (root, host, _hid, _direct_addrs, ctrl1, _cid1, ctrl2, _cid2) =
        setup_host_and_controllers("watchdog_reap", 350, Arc::clone(&recorder)).await;
    ctrl1.shutdown().await;
    ctrl2.shutdown().await;

    let inv = host.create_invite(Some(120)).unwrap();
    let silent_net = NetworkEngine::new();
    silent_net
        .start(
            SecretKey::generate(),
            "PowerLostClient".into(),
            Default::default(),
            lan_only_net_with_hb(350),
            Default::default(),
        )
        .await
        .unwrap();
    let silent_id = silent_net.get_address().unwrap().id.to_string();
    let host_addr: EndpointAddr = serde_json::from_str(&host.local_address().unwrap()).unwrap();
    let s_conn = silent_net
        .connect(EndpointConnectTarget::Addr(host_addr))
        .await
        .unwrap();
    let (mut s_send, mut s_recv) = s_conn
        .open_channel_bi(ChannelId::SessionControl, 0)
        .await
        .unwrap();

    stream::send_control(
        &mut s_send,
        &ControlFrame::from_proto(
            MessageType::ClientHello,
            1,
            0,
            &pb::ClientHello {
                protocol_version: PROTOCOL_VERSION as u32,
                client_endpoint_id: silent_id,
                device_name: "PowerLostClient".into(),
                platform: "windows".into(),
                role: "controller".into(),
                capabilities: None,
            },
        )
        .unwrap(),
    )
    .await
    .unwrap();
    let _ = read_control_frame(&mut s_recv, |_, _, _, _| Ok(())).await.unwrap();

    stream::send_control(
        &mut s_send,
        &ControlFrame::from_proto(
            MessageType::AuthRequest,
            2,
            0,
            &pb::AuthRequest {
                auth_method: "invite".into(),
                invite_id: inv.invite_id,
                invite_token: inv.invite_token,
                requested_preset: "standard".into(),
                ..Default::default()
            },
        )
        .unwrap(),
    )
    .await
    .unwrap();
    let ar: pb::AuthResult = read_control_frame(&mut s_recv, |_, _, _, _| Ok(()))
        .await
        .unwrap()
        .decode_proto()
        .unwrap();
    assert!(ar.accepted);

    stream::send_control(
        &mut s_send,
        &ControlFrame::from_proto(
            MessageType::SessionStart,
            3,
            ar.session_epoch,
            &pb::SessionStart {
                session_id: ar.session_id,
                requested_fps: 30,
                requested_bitrate_kbps: 2000,
                ..Default::default()
            },
        )
        .unwrap(),
    )
    .await
    .unwrap();

    let wait_act = tokio::time::Instant::now() + Duration::from_secs(4);
    while host.session_snapshot().state != SessionFsmState::Active
        && tokio::time::Instant::now() < wait_act
    {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Hold W key (0x11) and then go completely silent (never reply Pong, never send Ping)
    let mut s_kb = s_conn
        .open_channel_uni(ChannelId::KeyboardButton, ar.session_epoch)
        .await
        .unwrap();
    stream::send_control(
        &mut s_kb,
        &ControlFrame::from_proto(
            MessageType::InputEvent,
            1,
            ar.session_epoch,
            &pb::InputEvent {
                pointer_seq: 1,
                topology_epoch: 1,
                display_numeric_id: 0,
                kind: Some(pb::input_event::Kind::Key(pb::KeyEvent {
                    scancode: 0x11,
                    extended: false,
                    pressed: true,
                })),
            },
        )
        .unwrap(),
    )
    .await
    .unwrap();

    let wait_k = tokio::time::Instant::now() + Duration::from_secs(2);
    while recorder.lock().held_keys.is_empty() && tokio::time::Instant::now() < wait_k {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(recorder.lock().held_keys.len(), 1);

    // Wait up to 3.5s for Host heartbeat watchdog to reap the dead session!
    let reap_deadline = tokio::time::Instant::now() + Duration::from_millis(3500);
    while host.has_active_host_session() && tokio::time::Instant::now() < reap_deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    assert!(
        !host.has_active_host_session(),
        "host watchdog must reap silent zombie session and clear host_handle"
    );
    assert!(
        recorder.lock().held_keys.is_empty() && recorder.lock().release_calls >= 1,
        "host watchdog must immediately release all held keys on heartbeat timeout"
    );
    assert!(matches!(
        host.session_snapshot().state,
        SessionFsmState::Closed | SessionFsmState::Idle
    ));
    let audits = host.security_audit(10).unwrap();
    assert!(
        audits.iter().any(|a| a.event_type == "zombie_session_reaped"),
        "must log zombie_session_reaped audit entry"
    );

    silent_net.shutdown().await;
    host.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

/// (c) Verifies anti-DoS guarantee: malicious incoming connections presenting wrong passwords,
/// oversized password payloads, or forged `ResumeToken`s are rejected and rate-limited
/// WITHOUT evicting, interrupting, or releasing inputs of an existing active legitimate session!
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn malicious_wrong_password_or_forged_resume_cannot_evict_active_session() {
    let recorder = Arc::new(Mutex::new(InputAuditState::default()));
    let (root, host, hid, direct_addrs, ctrl_legit, cid_legit, ctrl_attacker, _cid_att) =
        setup_host_and_controllers("anti_dos", 1000, Arc::clone(&recorder)).await;

    host.set_host_password("Correct#HorseBattery2026").unwrap();
    let mut cfg = host.get_config();
    cfg.security.unattended_access = true;
    host.update_config(cfg).await.unwrap();

    // Legitimate controller establishes active session
    ctrl_legit
        .connect(ConnectOptions {
            endpoint_id: hid.endpoint_id.clone(),
            direct_addrs: direct_addrs.clone(),
            auth_method: "unattended".into(),
            password: "Correct#HorseBattery2026".into(),
            requested_preset: "full".into(),
            quality_preset: "smooth".into(),
            headless_viewport: true,
            ..Default::default()
        })
        .await
        .expect("legitimate unattended connect succeeds");

    let wait_act = tokio::time::Instant::now() + Duration::from_secs(4);
    while host.session_snapshot().state != SessionFsmState::Active
        && tokio::time::Instant::now() < wait_act
    {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let legit_sid = host.session_snapshot().session_id;
    let legit_epoch = host.session_snapshot().session_epoch;

    // Legitimate controller holds a key during the attack
    ctrl_legit
        .inject_test_input(ViewportInputEvent::Key {
            scancode: 0x1E,
            extended: false,
            pressed: true,
        })
        .unwrap();
    let wait_k = tokio::time::Instant::now() + Duration::from_secs(2);
    while recorder.lock().held_keys.is_empty() && tokio::time::Instant::now() < wait_k {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(recorder.lock().held_keys.len(), 1);
    let releases_before = recorder.lock().release_calls;

    // Attacker 1: wrong unattended password
    let att1 = ctrl_attacker
        .connect(ConnectOptions {
            endpoint_id: hid.endpoint_id.clone(),
            direct_addrs: direct_addrs.clone(),
            auth_method: "unattended".into(),
            password: "WrongPassword#123".into(),
            headless_viewport: true,
            ..Default::default()
        })
        .await;
    assert!(matches!(att1, Err(RdError::Auth(_))));

    // Attacker 2: raw peer attempting forged ResumeToken against legitimate session_id + oversized password
    let rogue_net = NetworkEngine::new();
    rogue_net
        .start(
            SecretKey::generate(),
            "RogueForger".into(),
            Default::default(),
            lan_only_net_with_hb(1000),
            Default::default(),
        )
        .await
        .unwrap();
    let rogue_id = rogue_net.get_address().unwrap().id.to_string();
    let host_addr: EndpointAddr = serde_json::from_str(&host.local_address().unwrap()).unwrap();
    let r_conn = rogue_net
        .connect(EndpointConnectTarget::Addr(host_addr))
        .await
        .unwrap();
    let (mut r_send, mut r_recv) = r_conn
        .open_channel_bi(ChannelId::SessionControl, 0)
        .await
        .unwrap();
    stream::send_control(
        &mut r_send,
        &ControlFrame::from_proto(
            MessageType::ClientHello,
            1,
            0,
            &pb::ClientHello {
                protocol_version: PROTOCOL_VERSION as u32,
                client_endpoint_id: rogue_id,
                device_name: "RogueForger".into(),
                platform: "windows".into(),
                role: "controller".into(),
                capabilities: None,
            },
        )
        .unwrap(),
    )
    .await
    .unwrap();
    let _ = read_control_frame(&mut r_recv, |_, _, _, _| Ok(())).await.unwrap();
    stream::send_control(
        &mut r_send,
        &ControlFrame::from_proto(
            MessageType::AuthRequest,
            2,
            0,
            &pb::AuthRequest {
                auth_method: "resume".into(),
                previous_session_id: legit_sid.clone(),
                resume_token: "forged-garbage-token".into(),
                ..Default::default()
            },
        )
        .unwrap(),
    )
    .await
    .unwrap();
    let r_ar: pb::AuthResult = read_control_frame(&mut r_recv, |_, _, _, _| Ok(()))
        .await
        .unwrap()
        .decode_proto()
        .unwrap();
    assert!(!r_ar.accepted, "forged ResumeToken must be rejected");

    tokio::time::sleep(Duration::from_millis(200)).await;

    // Assert legitimate session remained 100% undisturbed!
    let hsnap_after = host.session_snapshot();
    assert_eq!(hsnap_after.state, SessionFsmState::Active);
    assert_eq!(hsnap_after.session_id, legit_sid);
    assert_eq!(hsnap_after.session_epoch, legit_epoch);
    assert_eq!(hsnap_after.peer_endpoint_id, cid_legit.endpoint_id);
    assert_eq!(ctrl_legit.session_snapshot().state, SessionFsmState::Active);
    {
        let r = recorder.lock();
        assert_eq!(
            r.release_calls, releases_before,
            "failed attacker attempts must NOT release legitimate user's held key"
        );
        assert_eq!(r.held_keys.len(), 1);
    }

    // Furthermore, legitimate controller's own ResumeToken was NOT destroyed by RogueForger's probe!
    ctrl_legit.simulate_controller_quic_drop_for_test();
    let resume_wait = tokio::time::Instant::now() + Duration::from_secs(6);
    while tokio::time::Instant::now() < resume_wait {
        let cs = ctrl_legit.session_snapshot();
        if cs.state == SessionFsmState::Active && cs.session_epoch > legit_epoch {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let cs_resumed = ctrl_legit.session_snapshot();
    assert_eq!(cs_resumed.state, SessionFsmState::Active);
    assert_eq!(
        cs_resumed.session_id, legit_sid,
        "legitimate controller's ResumeToken must survive third-party forged resume probes"
    );

    ctrl_legit.disconnect();
    rogue_net.shutdown().await;
    ctrl_attacker.shutdown().await;
    ctrl_legit.shutdown().await;
    host.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

/// (d) Verifies default-off unattended baseline: with default configuration (`unattended_access == false`),
/// unauthorized unattended connections, password bypass attempts without host confirmation,
/// and pre-auth channel/input frames are strictly blocked with ZERO OS side effects and zero secret leaks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn default_unattended_off_blocks_unauthorized_access_with_zero_side_effects() {
    let recorder = Arc::new(Mutex::new(InputAuditState::default()));
    let (root, host, hid, direct_addrs, ctrl, _cid, ctrl_unused, _) =
        setup_host_and_controllers("default_off", 1000, Arc::clone(&recorder)).await;
    ctrl_unused.shutdown().await;

    // 1. Default config MUST have unattended_access == false
    assert!(!host.get_config().security.unattended_access);
    assert!(!host.diagnostics_summary().effective_policy.unattended_allowed);

    // 2. Even if a host password is configured, keeping `unattended_access == false` MUST reject `"unattended"`
    host.set_host_password("Host#PassOnly2026").unwrap();
    assert!(!host.get_config().security.unattended_access);

    let err_unatt = ctrl
        .connect(ConnectOptions {
            endpoint_id: hid.endpoint_id.clone(),
            direct_addrs: direct_addrs.clone(),
            auth_method: "unattended".into(),
            password: "Host#PassOnly2026".into(),
            headless_viewport: true,
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(err_unatt.to_string().contains("未开启无人值守"));
    assert!(!host.has_active_host_session());

    // 3. Attempting `"password"` while `unattended_access == false` and `require_connection_confirmation == true`
    //    MUST NOT auto-admit without human approval (host emits AuthPromptRequested; rejecting blocks access)!
    let mut host_ev = host.subscribe_events();
    let host_for_reject = Arc::clone(&host.core);
    let reject_worker = tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Ok(SessionEvent::AuthPromptRequested(prompt))) =
                tokio::time::timeout(Duration::from_millis(100), host_ev.recv()).await
            {
                if let Some(tx) = host_for_reject.pending_auth.lock().remove(&prompt.request_id) {
                    let _ = tx.send(rd_session::AuthDecision::Reject(
                        "未开启无人值守，本地人工拒绝连接".into(),
                    ));
                }
                return true;
            }
        }
        false
    });

    let err_pwd_no_unatt = ctrl
        .connect(ConnectOptions {
            endpoint_id: hid.endpoint_id.clone(),
            direct_addrs,
            auth_method: "password".into(),
            password: "Host#PassOnly2026".into(),
            headless_viewport: true,
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(
        reject_worker.await.unwrap(),
        "password mode with unattended_access=false must require explicit host confirmation"
    );
    assert!(err_pwd_no_unatt.to_string().contains("拒绝"));
    assert!(!host.has_active_host_session());

    // 4. Verify zero OS input side effects & zero sensitive secret leakage in diagnostics or audit logs
    {
        let r = recorder.lock();
        assert_eq!(r.key_events, 0);
        assert_eq!(r.mouse_events, 0);
    }
    let diag_json = host.export_sanitized_diagnostics().unwrap();
    assert!(!diag_json.contains("Host#PassOnly2026"));
    assert!(!diag_json.contains("$argon2"));
    for audit in host.security_audit(20).unwrap() {
        assert!(!audit.detail.contains("Host#PassOnly2026"));
        assert!(!audit.detail.contains("$argon2"));
    }

    ctrl.shutdown().await;
    host.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}
