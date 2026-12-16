use bytes::Bytes;
use rd_core::{CapabilityManifest, NetworkConfig, NetworkMode, RdError, SecuritySettings};
use rd_network::stream::{
    recv_video_short_stream, send_video_short_stream_tracked, VideoShortStreamTracker,
    VIDEO_STREAM_RESET_PATH_SWITCH,
};
use rd_network::{
    BoundedScheduler, ConnectionCloseKind, EndpointAddr, EndpointConnectTarget, EndpointId,
    NetworkEngine, OutboundClass, RelayUrl, SecretKey,
};
use rd_protocol::ChannelId;
use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;

#[tokio::test]
async fn dual_node_cached_dial_stale_port_eviction_and_strict_mode_isolation() {
    let host = NetworkEngine::new();
    let client = NetworkEngine::new();

    let cfg = NetworkConfig {
        mode: NetworkMode::LanOnly,
        lan_discovery: false,
        official_discovery: false,
        connection_timeout_ms: 3500,
        ..Default::default()
    };

    let host_ident = host
        .start(
            SecretKey::generate(),
            "CacheHost".into(),
            CapabilityManifest::default(),
            cfg.clone(),
            SecuritySettings::default(),
        )
        .await
        .unwrap();
    client
        .start(
            SecretKey::generate(),
            "CacheClient".into(),
            CapabilityManifest::default(),
            cfg,
            SecuritySettings::default(),
        )
        .await
        .unwrap();

    let host_id = EndpointId::from_str(&host_ident.endpoint_id).unwrap();

    // 1. LanOnly mode MUST block public direct IP + external Relay URL when mDNS is off
    let pub_ip: SocketAddr = "8.8.4.4:4433".parse().unwrap();
    let ext_relay: RelayUrl = "https://euc1-1.relay.n0.iroh-canary.iroh.link"
        .parse()
        .unwrap();
    let forbidden_target = EndpointConnectTarget::parse(
        &host_ident.endpoint_id,
        std::slice::from_ref(&ext_relay),
        &[pub_ip],
    )
    .unwrap();
    let err = client.connect(forbidden_target).await.err().expect("LanOnly must block public/relay target");
    assert!(
        matches!(err, RdError::Security(_)),
        "expected Security isolation error in LanOnly, got {err:?}"
    );

    // 2. Seeding cache with mixed forbidden (public + relay + Clash Fake-IP) + real loopback LAN addr:
    //    LanOnly must strip all forbidden entries while retaining the real LAN loopback address!
    let real_host_addr = host.get_address().unwrap();
    let real_sa = *real_host_addr.ip_addrs().next().expect("host bound socket");
    let fake_tun_sa: SocketAddr = "198.18.0.99:4433".parse().unwrap();
    let mixed_target = EndpointConnectTarget::parse(
        &host_ident.endpoint_id,
        &[ext_relay],
        &[pub_ip, fake_tun_sa, real_sa],
    )
    .unwrap();
    client.cache_peer_addr(mixed_target.into_endpoint_addr());

    let cached: EndpointAddr = client
        .cached_peer_addr(host_id)
        .expect("valid LAN addr must remain cached");
    assert_eq!(cached.relay_urls().count(), 0);
    let cached_ips: Vec<SocketAddr> = cached.ip_addrs().copied().collect();
    assert_eq!(cached_ips, vec![real_sa]);

    // 3. Dialing bare `EndpointId` (simulating Pkarr/DNS outage) succeeds via sanitized cache!
    let host_acc = host.clone();
    let acc_handle = tokio::spawn(async move { host_acc.accept().await.unwrap() });
    let c_conn = client
        .connect(EndpointConnectTarget::EndpointId(host_id))
        .await
        .expect("bare EndpointId dial must succeed via cached LAN addr");
    let h_conn = acc_handle.await.unwrap();
    assert!(c_conn.is_alive());
    assert!(c_conn.active_path_kind().is_direct());
    assert!(c_conn.selected_rtt().is_some());

    host.disconnect(&h_conn, "first_round_done");
    client.disconnect(&c_conn, "first_round_done");

    // 4. Periodic health check tick when topology is unchanged is a clean no-op
    let health_noop = host.check_health_once().await.unwrap();
    assert!(health_noop.is_none());

    host.shutdown().await;
    client.shutdown().await;
}

#[tokio::test]
async fn mdns_supervisor_recovers_on_network_change_and_short_streams_abort_on_path_switch() {
    let host = NetworkEngine::new();
    let client = NetworkEngine::new();

    let host_cfg = NetworkConfig {
        mode: NetworkMode::LanOnly,
        lan_discovery: true,
        official_discovery: false,
        ..Default::default()
    };
    let client_cfg = NetworkConfig {
        mode: NetworkMode::LanOnly,
        lan_discovery: false,
        official_discovery: false,
        ..Default::default()
    };

    host.start(
        SecretKey::generate(),
        "MdnsHost".into(),
        CapabilityManifest::default(),
        host_cfg,
        SecuritySettings::default(),
    )
    .await
    .unwrap();
    client
        .start(
            SecretKey::generate(),
            "StreamClient".into(),
            CapabilityManifest::default(),
            client_cfg,
            SecuritySettings::default(),
        )
        .await
        .unwrap();

    // Trigger explicit network-change notification on mDNS-enabled host and verify diagnostics stay healthy
    let rep = host.notify_network_change().await.unwrap();
    assert!(rep.notified_network_change);
    assert!(rep.mdns_refreshed);
    tokio::time::sleep(Duration::from_millis(120)).await;
    let diag = host.diagnostics().unwrap();
    assert!(!diag.bound_sockets.is_empty());

    // Connect client -> host and verify tracked video short-stream cancellation during simulated path switch
    let host_addr = host.get_address().unwrap();
    let host_acc = host.clone();
    let recv_task = tokio::spawn(async move {
        let h_conn = host_acc.accept().await.unwrap();
        // Wait for the fresh IDR keyframe (4096B) sent after path-switch cancellation
        loop {
            let (hdr, urecv) = h_conn.accept_uni_with_header().await.unwrap();
            if hdr.channel == ChannelId::Video {
                if let Ok(pkt) = recv_video_short_stream(urecv, 64 * 1024, Duration::from_secs(2)).await
                {
                    if pkt.len() == 4096 {
                        return h_conn;
                    }
                }
            }
        }
    });

    let c_conn = client
        .connect(EndpointConnectTarget::Addr(host_addr))
        .await
        .unwrap();

    // Hold the single semaphore slot to simulate a congested/CWND-stalled old-path stream,
    // enqueue a P-frame short stream that blocks on the semaphore, then fire `tracker.on_path_switch()`!
    let limiter = Arc::new(Semaphore::new(1));
    let held_permit = limiter.clone().acquire_owned().await.unwrap();
    let tracker = Arc::new(VideoShortStreamTracker::new(2));

    let c_conn_p = c_conn.clone();
    let limiter_p = Arc::clone(&limiter);
    let tracker_p = Arc::clone(&tracker);
    let stalled_pframe = tokio::spawn(async move {
        send_video_short_stream_tracked(
            &c_conn_p,
            1,
            Bytes::from(vec![0x11; 1024]),
            false,
            Duration::from_secs(5),
            &limiter_p,
            &tracker_p,
            true,
        )
        .await
    });

    // Wait briefly so the P-frame registers in `tracker` BEFORE semaphore acquisition completes
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(tracker.in_flight_count(), 1);

    // Path switch flushes media scheduler + immediately aborts the blocked P-frame short stream!
    let sched = BoundedScheduler::<u32>::default();
    sched.push_control(99).unwrap();
    sched.push_key_button(7).unwrap();
    sched.push_video(1, false);
    assert_eq!(sched.flush_media_for_path_switch(), (1, 0));
    assert_eq!(
        sched.pop_next(),
        Some((OutboundClass::Control, 99)),
        "control commands must survive path-switch media flush"
    );
    assert_eq!(
        sched.pop_next(),
        Some((OutboundClass::KeyboardButton, 7)),
        "key release/button events must survive path-switch media flush"
    );

    let cancelled = tracker.on_path_switch();
    assert_eq!(cancelled, 1);

    let p_err = tokio::time::timeout(Duration::from_millis(500), stalled_pframe)
        .await
        .expect("blocked P-frame must abort immediately on path switch")
        .unwrap()
        .expect_err("cancelled P-frame returns Cancelled error");
    assert!(
        p_err
            .to_string()
            .contains(&VIDEO_STREAM_RESET_PATH_SWITCH.to_string()),
        "unexpected error: {p_err}"
    );
    assert_eq!(tracker.in_flight_count(), 0);

    // Release the congested slot and immediately transmit a recovery IDR keyframe (4096B)
    drop(held_permit);
    send_video_short_stream_tracked(
        &c_conn,
        1,
        Bytes::from(vec![0xEE; 4096]),
        true,
        Duration::from_secs(2),
        &limiter,
        &tracker,
        true,
    )
    .await
    .expect("recovery IDR keyframe must succeed immediately");

    let h_conn = recv_task.await.unwrap();

    // Verify peer close detection and post-close fail-fast protection
    h_conn.close(77, b"session_preempted");
    let ci = tokio::time::timeout(Duration::from_secs(2), c_conn.wait_closed_info())
        .await
        .unwrap();
    assert_eq!(
        ci.kind,
        ConnectionCloseKind::ApplicationClosed {
            error_code: 77,
            reason: "session_preempted".into(),
        }
    );
    assert!(c_conn
        .open_channel_bi(ChannelId::SessionControl, 1)
        .await
        .is_err());
    assert!(c_conn.send_datagram(Bytes::from_static(b"x")).is_err());

    host.shutdown().await;
    client.shutdown().await;
}

#[tokio::test]
async fn embedded_relay_access_control_probe_and_private_bare_id_dial() {
    use rd_core::ProxyMode;
    use rd_network::{probe_dedicated_channel, EmbeddedRelayServer};
    use std::collections::HashSet;

    let host_key = SecretKey::generate();
    let client_key = SecretKey::generate();
    let rogue_key = SecretKey::generate();

    let host_ep = host_key.public();
    let client_ep = client_key.public();

    let mut allowed_ids = HashSet::new();
    allowed_ids.insert(host_ep);
    allowed_ids.insert(client_ep);
    let allowed_ids = Arc::new(allowed_ids);

    let auth_ids = Arc::clone(&allowed_ids);
    let relay = EmbeddedRelayServer::start(
        0,
        Arc::new(move |ep| auth_ids.contains(&ep)),
    )
    .await
    .expect("embedded loopback iroh-relay must start cleanly");

    let relay_addr = relay.local_addr();
    let relay_url = format!("http://{relay_addr}");

    // 1. Verify probe succeeds on both local /healthz and WebSocket /relay upgrade (HTTP 101)
    let probe = probe_dedicated_channel(relay_addr.port(), &relay_url, ProxyMode::Direct).await;
    assert!(probe.local_relay_ok, "local healthz failed: {:?}", probe);
    assert!(probe.public_ws_ok, "ws upgrade failed: {:?}", probe);
    assert_eq!(probe.public_status_code, Some(101));

    // 2. Start Host + Controller + Rogue in strict `NetworkMode::Private` (NO mDNS, NO official Pkarr/DNS)
    let mut cfg = NetworkConfig {
        mode: NetworkMode::Private,
        lan_discovery: false,
        official_discovery: false,
        connection_timeout_ms: 8000,
        ..Default::default()
    };
    cfg.relay.official_enabled = false;
    cfg.relay.custom_enabled = true;
    cfg.relay.custom_urls = vec![relay_url.clone()];

    let host = NetworkEngine::new();
    let client = NetworkEngine::new();
    let rogue = NetworkEngine::new();

    host.start(
        host_key,
        "EmbHost".into(),
        CapabilityManifest::default(),
        cfg.clone(),
        SecuritySettings::default(),
    )
    .await
    .unwrap();
    client
        .start(
            client_key,
            "EmbClient".into(),
            CapabilityManifest::default(),
            cfg.clone(),
            SecuritySettings::default(),
        )
        .await
        .unwrap();
    rogue
        .start(
            rogue_key,
            "RoguePeer".into(),
            CapabilityManifest::default(),
            cfg,
            SecuritySettings::default(),
        )
        .await
        .unwrap();

    // Wait briefly for home relay registration & rogue denial
    let wait_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let h_diag = host.diagnostics().unwrap();
        let c_diag = client.diagnostics().unwrap();
        let stats = relay.stats();
        if h_diag.home_relay_connected && c_diag.home_relay_connected && stats.denied_connects >= 1 {
            break;
        }
        if tokio::time::Instant::now() >= wait_deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }

    let h_diag = host.diagnostics().unwrap();
    let c_diag = client.diagnostics().unwrap();
    let r_diag = rogue.diagnostics().unwrap();
    assert!(h_diag.home_relay_connected, "authorized host must connect to embedded relay");
    assert!(c_diag.home_relay_connected, "authorized client must connect to embedded relay");
    assert!(!r_diag.home_relay_connected, "unauthorized rogue peer MUST be denied by embedded relay");
    assert!(
        relay.stats().denied_connects >= 1,
        "embedded relay must record denied rogue connect attempts"
    );

    // 3. Dial Host using ONLY bare `EndpointId` (NO invite hints, NO Pkarr/DNS, NO mDNS)!
    //    `NetworkEngine::connect` automatically seeds configured private relay URL!
    let host_acc = host.clone();
    let acc_task = tokio::spawn(async move {
        let conn = host_acc.accept().await.unwrap();
        let (_hdr, mut send, mut recv) = conn.accept_bi_with_header().await.unwrap();
        let mut buf = [0u8; 5];
        tokio::io::AsyncReadExt::read_exact(&mut recv, &mut buf)
            .await
            .unwrap();
        assert_eq!(&buf, b"hello");
        tokio::io::AsyncWriteExt::write_all(&mut send, b"world")
            .await
            .unwrap();
        let _ = send.finish();
        conn
    });

    let c_conn = client
        .connect(EndpointConnectTarget::EndpointId(host_ep))
        .await
        .expect("bare EndpointId dial in Private mode must succeed via configured embedded relay");

    let (mut s, mut r) = c_conn
        .open_channel_bi(ChannelId::SessionControl, 1)
        .await
        .unwrap();
    tokio::io::AsyncWriteExt::write_all(&mut s, b"hello")
        .await
        .unwrap();
    let mut ack = [0u8; 5];
    tokio::io::AsyncReadExt::read_exact(&mut r, &mut ack)
        .await
        .unwrap();
    assert_eq!(&ack, b"world");

    let h_conn = acc_task.await.unwrap();
    host.disconnect(&h_conn, "done");
    client.disconnect(&c_conn, "done");
    rogue.shutdown().await;
    host.shutdown().await;
    client.shutdown().await;
    relay.shutdown().await;
}

