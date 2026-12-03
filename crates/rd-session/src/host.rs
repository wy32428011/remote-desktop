use parking_lot::{Mutex, RwLock};
use rd_audio::{AudioAvailability, HostAudioSender};
use rd_capture::enumerate_displays;
use rd_clipboard::ClipboardSyncManager;
use rd_core::{
    negotiate_video_profile, unix_ms, CodecProfile, DisplayInfo, RdError, SessionPermissions,
    TrustStatus, VideoCodec,
};
use rd_file_transfer::{
    prepare_incoming_receive, recv_file_stream, send_file_stream, IncomingTransferPlan,
    TransferProgress,
};
use rd_input::{InputInjector, InputOrderGuard, MouseBtn, SystemShortcut};
use rd_media::{
    send_encoded_frame_hybrid, ConfigAckGate, HostCaptureEncodeHandle, HostVideoPipelineConfig,
    VideoTxStats,
};
use rd_network::{stream, PeerConnection, RecvStream, SendStream};
use rd_protocol::{
    pb, read_control_frame, ChannelId, ControlFrame, MessageType, PointerMotionDatagram,
    MAX_CLIPBOARD_BYTES, PROTOCOL_VERSION,
};
use rd_qos::{AbrController, QosObservation};
use rd_security::{authorize_action, SecurityAction};
use rd_storage::{SessionHistoryRow, TrustedDeviceRow};
use rd_telemetry::PathKind;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Semaphore};
use tracing::{info, warn};

use crate::events::SessionEvent;
use crate::node::SharedNodeCore;
use crate::state::{
    AuthDecision, PendingAuthPrompt, PendingFileOfferPrompt, SessionFsmState, SessionRole,
    TransferUiItem,
};
use crate::wire::{
    caps_from_proto, caps_to_proto, display_to_proto, perms_from_proto, perms_to_proto,
    preset_from_str,
};

pub struct ActiveHostHandle {
    pub session_id: String,
    pub peer_id: String,
    pub session_epoch: u32,
    pub permissions: Arc<RwLock<SessionPermissions>>,
    pub injector: Arc<Mutex<Box<dyn InputInjector>>>,
    pub capture_handle: Arc<Mutex<Option<Arc<HostCaptureEncodeHandle>>>>,
    pub audio_sender: Arc<Mutex<Option<HostAudioSender>>>,
    pub ctrl_tx: mpsc::Sender<ControlFrame>,
    pub stop: Arc<AtomicBool>,
    pub conn: PeerConnection,
    pub pending_outgoing_files: Arc<Mutex<HashMap<u64, PathBuf>>>,
    pub pending_incoming_files: Arc<Mutex<HashMap<u64, PendingIncomingOffer>>>,
    pub active_incoming_plans: Arc<Mutex<HashMap<u64, IncomingTransferPlan>>>,
}

impl ActiveHostHandle {
    pub fn update_permissions(&self, core: &SharedNodeCore, mut new_perms: SessionPermissions) {
        let (was_input_allowed, prev_unattended) = {
            let cur = self.permissions.read();
            (cur.control_mouse || cur.control_keyboard, cur.unattended)
        };
        // Never escalate an interactive session to unattended mid-session.
        new_perms.unattended = new_perms.unattended && prev_unattended;
        *self.permissions.write() = new_perms;

        // Always release all held inputs immediately when permissions change or revoke
        if was_input_allowed || !new_perms.control_mouse || !new_perms.control_keyboard {
            let _ = self.injector.lock().release_all_inputs();
        }
        if let Some(audio) = self.audio_sender.lock().as_ref() {
            audio.set_enabled(new_perms.receive_audio);
        }
        let mut snap = core.snapshot.write();
        snap.permissions = new_perms;
        snap.clipboard_enabled = new_perms.clipboard_read || new_perms.clipboard_write;
        drop(snap);

        core.emit(SessionEvent::PermissionsUpdated {
            session_id: self.session_id.clone(),
            permissions: new_perms,
        });
        if let Ok(cf) = ControlFrame::from_proto(
            MessageType::AuthResult,
            0,
            self.session_epoch,
            &pb::AuthResult {
                accepted: true,
                session_epoch: self.session_epoch,
                session_id: self.session_id.clone(),
                granted_permissions: Some(perms_to_proto(&new_perms)),
                resume_token: String::new(),
                resume_expires_unix_ms: 0,
                reason: "permissions_updated".into(),
                retry_after_ms: 0,
            },
        ) {
            let _ = self.ctrl_tx.try_send(cf);
        }
        let _ = core.storage.append_security_audit(
            "permissions_updated",
            &self.peer_id,
            &format!(
                "mouse={},kb={},clip_r={},clip_w={},file_up={},file_down={}",
                new_perms.control_mouse,
                new_perms.control_keyboard,
                new_perms.clipboard_read,
                new_perms.clipboard_write,
                new_perms.file_upload,
                new_perms.file_download
            ),
        );
    }

    pub fn emergency_stop(&self, core: &SharedNodeCore, reason: &str) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.injector.lock().release_all_inputs();
        if let Some(cap) = self.capture_handle.lock().take() {
            cap.stop();
        }
        if let Some(aud) = self.audio_sender.lock().take() {
            aud.stop();
        }
        if let Ok(cf) = ControlFrame::from_proto(
            MessageType::SessionStop,
            0,
            self.session_epoch,
            &pb::SessionStop {
                session_id: self.session_id.clone(),
                reason: reason.to_string(),
                revoke_resume: true,
            },
        ) {
            let _ = self.ctrl_tx.try_send(cf);
        }
        core.resume_mgr.revoke_session(&self.session_id);
        let _ = core
            .storage
            .append_security_audit("emergency_stop", &self.peer_id, reason);
        core.emit(SessionEvent::EmergencyStopped {
            reason: reason.to_string(),
        });
        self.conn.close(1, reason.as_bytes());
    }
}

pub struct PendingIncomingOffer {
    pub offer: pb::FileOffer,
    pub peer_id: String,
}

fn synthetic_display() -> DisplayInfo {
    DisplayInfo {
        id: "synthetic-0".into(),
        numeric_id: 0,
        name: "Synthetic 1080p Display".into(),
        adapter_name: "Software Synthetic".into(),
        width: 1920,
        height: 1080,
        refresh_hz: 60,
        x: 0,
        y: 0,
        rotation: rd_core::DisplayRotation::Deg0,
        is_primary: true,
        scale_factor: 1.0,
    }
}

fn build_host_displays(capture_backend: &str) -> Vec<DisplayInfo> {
    if capture_backend.eq_ignore_ascii_case("synthetic") {
        return vec![synthetic_display()];
    }
    let list = enumerate_displays().unwrap_or_default();
    if list.is_empty() {
        vec![synthetic_display()]
    } else {
        list
    }
}

async fn send_auth_error(
    send: &mut SendStream,
    req_id: u64,
    epoch: u32,
    reason: impl Into<String>,
    retry_after_ms: u32,
) {
    let res = pb::AuthResult {
        accepted: false,
        session_epoch: epoch,
        session_id: String::new(),
        granted_permissions: None,
        resume_token: String::new(),
        resume_expires_unix_ms: 0,
        reason: reason.into(),
        retry_after_ms,
    };
    if let Ok(cf) = ControlFrame::from_proto(MessageType::AuthResult, req_id, epoch, &res) {
        let _ = stream::send_control(send, &cf).await;
        let _ = send.finish();
        // Allow QUIC stream frame carrying AuthResult to flush before closing connection
        tokio::time::sleep(Duration::from_millis(35)).await;
    }
}

pub async fn handle_incoming_connection(core: Arc<SharedNodeCore>, conn: PeerConnection) {
    let remote_id = conn.remote_endpoint_id();
    info!(remote = %remote_id, "host accepted QUIC connection; awaiting Channel 0 handshake");

    let stop = Arc::new(AtomicBool::new(false));
    let (hdr, mut ctrl_send, mut ctrl_recv) =
        match tokio::time::timeout(Duration::from_secs(8), conn.accept_bi_with_header()).await {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                warn!(remote = %remote_id, error = %e, "failed reading initial stream header");
                conn.close(2, b"bad initial stream");
                return;
            }
            Err(_) => {
                warn!(remote = %remote_id, "handshake timed out");
                conn.close(3, b"handshake timeout");
                return;
            }
        };

    if hdr.channel != ChannelId::SessionControl {
        let _ = core.storage.append_security_audit(
            "unauthorized_channel_attempt",
            &remote_id,
            &format!("opened {:?} before authentication", hdr.channel),
        );
        conn.close(4, b"SessionControl required first");
        return;
    }

    // 1. Read ClientHello (strict pre-auth message check)
    let hello_frame = match tokio::time::timeout(
        Duration::from_secs(6),
        read_control_frame(&mut ctrl_recv, |_, mt, _, _| {
            if mt != MessageType::ClientHello {
                return Err(RdError::PermissionDenied(format!(
                    "认证前仅允许 ClientHello，拒绝 {:?}",
                    mt
                )));
            }
            Ok(())
        }),
    )
    .await
    {
        Ok(Ok(f)) => f,
        Ok(Err(e)) => {
            let _ = core.storage.append_security_audit(
                "pre_auth_protocol_violation",
                &remote_id,
                &e.to_string(),
            );
            conn.close(5, b"client hello required");
            return;
        }
        Err(_) => {
            conn.close(5, b"client hello timeout");
            return;
        }
    };

    let Ok(client_hello) = hello_frame.decode_proto::<pb::ClientHello>() else {
        conn.close(5, b"invalid client hello");
        return;
    };
    if client_hello.protocol_version != PROTOCOL_VERSION as u32
        || (!client_hello.client_endpoint_id.is_empty()
            && client_hello.client_endpoint_id != remote_id)
    {
        let _ = core.storage.append_security_audit(
            "identity_mismatch",
            &remote_id,
            "ClientHello endpoint_id mismatch or unsupported version",
        );
        conn.close(6, b"identity mismatch");
        return;
    }

    let cfg_snap = core.config.read().clone();
    let cap_backend = core.capture_backend.read().clone();
    let displays = build_host_displays(&cap_backend);
    let active_display_num = displays
        .iter()
        .find(|d| d.is_primary)
        .or_else(|| displays.first())
        .map(|d| d.numeric_id)
        .unwrap_or(0);
    let local_identity = core.local_identity.read().clone();
    let host_ep_id = local_identity
        .as_ref()
        .map(|i| i.endpoint_id.clone())
        .unwrap_or_default();
    let host_name = local_identity
        .as_ref()
        .map(|i| i.device_name.clone())
        .unwrap_or_else(|| cfg_snap.application.name.clone());
    let host_caps = local_identity
        .as_ref()
        .map(|i| i.capabilities.clone())
        .unwrap_or_default();
    let client_caps = caps_from_proto(client_hello.capabilities.as_ref());

    let has_host_pwd = core
        .local_password_hash
        .read()
        .as_deref()
        .is_some_and(|s| !s.is_empty());
    let unattended_active = cfg_snap.security.unattended_access && has_host_pwd;

    let host_hello = pb::HostHello {
        protocol_version: PROTOCOL_VERSION as u32,
        host_endpoint_id: host_ep_id.clone(),
        device_name: host_name,
        platform: rd_core::DeviceIdentity::current_platform().to_string(),
        capabilities: Some(caps_to_proto(&host_caps)),
        displays: displays.iter().map(display_to_proto).collect(),
        active_display_numeric_id: active_display_num,
        unattended_allowed: unattended_active,
        audio_supported: cfg_snap.audio.enabled && !core.headless_audio.load(Ordering::Relaxed),
    };
    if let Ok(cf) = ControlFrame::from_proto(
        MessageType::HostHello,
        hello_frame.request_id,
        0,
        &host_hello,
    ) {
        if stream::send_control(&mut ctrl_send, &cf).await.is_err() {
            return;
        }
    }

    // Load trusted device row & check blocked status before accepting AuthRequest
    let existing_dev = core.storage.get_trusted_device(&remote_id).ok().flatten();
    if existing_dev
        .as_ref()
        .is_some_and(|dev| dev.trust_level == TrustStatus::Blocked)
    {
        let _ = core.storage.append_security_audit(
            "blocked_peer_rejected",
            &remote_id,
            "blocked device attempted connection",
        );
        conn.close(7, b"blocked");
        return;
    }

    // 2. Read AuthRequest (reject any non-AuthRequest pre-auth message!)
    let auth_frame = match tokio::time::timeout(
        Duration::from_secs(10),
        read_control_frame(&mut ctrl_recv, |_, mt, _, _| {
            if mt != MessageType::AuthRequest {
                return Err(RdError::PermissionDenied(format!(
                    "未完成应用层认证，拒绝执行 {:?}",
                    mt
                )));
            }
            Ok(())
        }),
    )
    .await
    {
        Ok(Ok(f)) => f,
        Ok(Err(e)) => {
            let _ = core.storage.append_security_audit(
                "unauthenticated_action_rejected",
                &remote_id,
                &e.to_string(),
            );
            conn.close(8, b"auth required");
            return;
        }
        Err(_) => {
            conn.close(8, b"auth timeout");
            return;
        }
    };

    let Ok(auth_req) = auth_frame.decode_proto::<pb::AuthRequest>() else {
        conn.close(8, b"invalid auth request");
        return;
    };

    if let Err(retry_ms) = core.rate_limiter.check_allowed(&remote_id) {
        let _ = core.storage.append_security_audit(
            "auth_rate_limited",
            &remote_id,
            &format!("retry_after_ms={retry_ms}"),
        );
        send_auth_error(
            &mut ctrl_send,
            auth_frame.request_id,
            0,
            "认证尝试过于频繁，请稍后重试",
            retry_ms,
        )
        .await;
        conn.close(9, b"rate limited");
        return;
    }

    let requested_perms = auth_req
        .requested_permissions
        .as_ref()
        .map(perms_from_proto)
        .unwrap_or_else(|| SessionPermissions::from_preset(preset_from_str(&auth_req.requested_preset)));

    let host_policy_max = SessionPermissions {
        view_desktop: true,
        control_mouse: true,
        control_keyboard: true,
        receive_audio: cfg_snap.audio.enabled,
        clipboard_read: cfg_snap.clipboard.enabled,
        clipboard_write: cfg_snap.clipboard.enabled,
        file_upload: cfg_snap.file_transfer.enabled,
        file_download: cfg_snap.file_transfer.enabled,
        switch_display: true,
        unattended: unattended_active,
    };

    let mut session_id = crate::wire::random_hex_id();
    let mut granted_perms: SessionPermissions;
    let mut granted_via_unattended = false;

    match auth_req.auth_method.trim().to_ascii_lowercase().as_str() {
        "invite" => {
            if let Err(e) = core.invites.redeem_atomic(
                &auth_req.invite_id,
                &auth_req.invite_token,
                &remote_id,
            ) {
                let retry_ms = core.rate_limiter.record_failure(&remote_id);
                let _ = core.storage.append_security_audit(
                    "invite_rejected",
                    &remote_id,
                    &e.to_string(),
                );
                send_auth_error(&mut ctrl_send, auth_frame.request_id, 0, e.to_string(), retry_ms)
                    .await;
                conn.close(10, b"invite rejected");
                return;
            }
            core.rate_limiter.record_success(&remote_id);
            granted_perms = requested_perms.clamp_to(&host_policy_max);
            granted_perms.unattended = false;
        }
        "password" => {
            let stored_hash = core.local_password_hash.read().clone();
            let valid = stored_hash
                .as_deref()
                .is_some_and(|h| rd_security::PasswordGuard::verify_password(&auth_req.password, h));
            if !valid {
                let retry_ms = core.rate_limiter.record_failure(&remote_id);
                let _ = core.storage.append_security_audit(
                    "password_rejected",
                    &remote_id,
                    "invalid or unconfigured host password",
                );
                send_auth_error(
                    &mut ctrl_send,
                    auth_frame.request_id,
                    0,
                    "访问密码无效或本机未启用密码认证",
                    retry_ms,
                )
                .await;
                conn.close(11, b"bad password");
                return;
            }
            core.rate_limiter.record_success(&remote_id);
            granted_perms = requested_perms.clamp_to(&host_policy_max);
            granted_perms.unattended = false;
        }
        "unattended" => {
            if !unattended_active {
                let _ = core.storage.append_security_audit(
                    "unattended_rejected",
                    &remote_id,
                    "unattended access disabled or host password missing",
                );
                send_auth_error(
                    &mut ctrl_send,
                    auth_frame.request_id,
                    0,
                    "被控端未开启无人值守访问",
                    0,
                )
                .await;
                conn.close(11, b"unattended disabled");
                return;
            }
            if cfg_snap.security.unattended_require_trusted_device
                && !existing_dev
                    .as_ref()
                    .is_some_and(|d| d.trust_level == TrustStatus::Trusted)
            {
                let retry_ms = core.rate_limiter.record_failure(&remote_id);
                let _ = core.storage.append_security_audit(
                    "unattended_untrusted_rejected",
                    &remote_id,
                    "host requires trusted device for unattended access",
                );
                send_auth_error(
                    &mut ctrl_send,
                    auth_frame.request_id,
                    0,
                    "被控端已限制仅受信任设备可进行无人值守连接，请先在被控端添加本设备为受信任设备",
                    retry_ms,
                )
                .await;
                conn.close(11, b"untrusted device");
                return;
            }
            let stored_hash = core.local_password_hash.read().clone();
            let valid = stored_hash
                .as_deref()
                .is_some_and(|h| rd_security::PasswordGuard::verify_password(&auth_req.password, h));
            if !valid {
                let retry_ms = core.rate_limiter.record_failure(&remote_id);
                let _ = core.storage.append_security_audit(
                    "unattended_password_rejected",
                    &remote_id,
                    "invalid host password for unattended access",
                );
                send_auth_error(
                    &mut ctrl_send,
                    auth_frame.request_id,
                    0,
                    "无人值守访问密码错误",
                    retry_ms,
                )
                .await;
                conn.close(11, b"bad unattended password");
                return;
            }
            core.rate_limiter.record_success(&remote_id);
            let clamped = if let Some(dev) = existing_dev
                .as_ref()
                .filter(|d| d.trust_level == TrustStatus::Trusted)
            {
                requested_perms
                    .clamp_to(&dev.permissions)
                    .clamp_to(&host_policy_max)
            } else {
                requested_perms.clamp_to(&host_policy_max)
            };
            granted_perms = clamped;
            granted_perms.unattended = true;
            granted_via_unattended = true;
            let _ = core.storage.append_security_audit(
                "unattended_session_granted",
                &remote_id,
                &format!("device={}, method=unattended_password", client_hello.device_name),
            );
            core.emit(SessionEvent::Notice {
                level: "warn".into(),
                message: format!(
                    "无人值守会话已接入：{}（可随时点击「紧急停止」中断控制）",
                    if client_hello.device_name.is_empty() {
                        &remote_id
                    } else {
                        &client_hello.device_name
                    }
                ),
            });
        }
        "resume" => {
            match core.resume_mgr.consume_and_rotate(
                &host_ep_id,
                &remote_id,
                &auth_req.previous_session_id,
                &auth_req.resume_token,
            ) {
                Ok((prev_perms, _next_tok_unused, _)) => {
                    // Notice we re-issue below with final clamped perms and fresh token if needed
                    session_id = auth_req.previous_session_id.clone();
                    core.rate_limiter.record_success(&remote_id);
                    granted_perms = prev_perms.clamp_to(&host_policy_max);
                }
                Err(e) => {
                    let retry_ms = core.rate_limiter.record_failure(&remote_id);
                    let _ = core.storage.append_security_audit(
                        "resume_rejected",
                        &remote_id,
                        &e.to_string(),
                    );
                    send_auth_error(&mut ctrl_send, auth_frame.request_id, 0, e.to_string(), retry_ms)
                        .await;
                    conn.close(12, b"resume rejected");
                    return;
                }
            }
        }
        "trusted" | "interactive" => {
            let is_trusted_method = auth_req.auth_method.trim().eq_ignore_ascii_case("trusted");
            let trusted_unattended_dev = if is_trusted_method && unattended_active {
                existing_dev
                    .as_ref()
                    .filter(|d| d.trust_level == TrustStatus::Trusted && d.permissions.unattended)
            } else {
                None
            };

            if let Some(dev) = trusted_unattended_dev {
                // Explicitly trusted device with unattended permission on a host that enabled unattended access
                core.rate_limiter.record_success(&remote_id);
                granted_perms = requested_perms
                    .clamp_to(&dev.permissions)
                    .clamp_to(&host_policy_max);
                granted_perms.unattended = true;
                granted_via_unattended = true;
                let _ = core.storage.append_security_audit(
                    "unattended_trusted_granted",
                    &remote_id,
                    &format!("device={}, method=trusted_unattended", client_hello.device_name),
                );
                core.emit(SessionEvent::Notice {
                    level: "warn".into(),
                    message: format!(
                        "受信任设备已通过无人值守免确认接入：{}（可随时点击「紧急停止」断开）",
                        if dev.alias.is_empty() {
                            &client_hello.device_name
                        } else {
                            &dev.alias
                        }
                    ),
                });
            } else {
                let auto_test = *core.auto_approve_for_test.read();
                if let Some(test_perms) = auto_test {
                    granted_perms = requested_perms.clamp_to(&test_perms).clamp_to(&host_policy_max);
                    granted_perms.unattended = false;
                } else {
                    let req_id = crate::wire::random_hex_id();
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    core.pending_auth.lock().insert(req_id.clone(), tx);
                    let mut prompt_perms = requested_perms.clamp_to(&host_policy_max);
                    prompt_perms.unattended = false;
                    core.emit(SessionEvent::AuthPromptRequested(PendingAuthPrompt {
                        request_id: req_id.clone(),
                        peer_endpoint_id: remote_id.clone(),
                        peer_device_name: client_hello.device_name.clone(),
                        peer_platform: client_hello.platform.clone(),
                        auth_method: auth_req.auth_method.clone(),
                        requested_preset: auth_req.requested_preset.clone(),
                        requested_permissions: prompt_perms,
                        created_at_unix_ms: unix_ms(),
                    }));
                    let decision = tokio::time::timeout(Duration::from_secs(45), rx).await;
                    core.pending_auth.lock().remove(&req_id);
                    match decision {
                        Ok(Ok(AuthDecision::Approve(approved))) => {
                            granted_perms = approved.clamp_to(&host_policy_max);
                            granted_perms.unattended = false;
                        }
                        Ok(Ok(AuthDecision::Reject(reason))) => {
                            let _ = core.storage.append_security_audit(
                                "interactive_rejected",
                                &remote_id,
                                &reason,
                            );
                            send_auth_error(&mut ctrl_send, auth_frame.request_id, 0, reason, 0).await;
                            conn.close(13, b"rejected by host");
                            return;
                        }
                        _ => {
                            send_auth_error(
                                &mut ctrl_send,
                                auth_frame.request_id,
                                0,
                                "等待被控端确认超时",
                                0,
                            )
                            .await;
                            conn.close(13, b"approval timeout");
                            return;
                        }
                    }
                }
            }
        }
        other => {
            let _ = core.storage.append_security_audit(
                "unknown_auth_method",
                &remote_id,
                other,
            );
            send_auth_error(
                &mut ctrl_send,
                auth_frame.request_id,
                0,
                format!("不支持的认证方式: {other}"),
                0,
            )
            .await;
            conn.close(14, b"unknown auth");
            return;
        }
    }

    let session_epoch = core.alloc_epoch();
    let (resume_token, resume_expires_unix_ms) = if cfg_snap.network.reconnect_enabled {
        core.resume_mgr
            .issue(&host_ep_id, &remote_id, &session_id, granted_perms)
    } else {
        (String::new(), 0)
    };

    // Preserve user-configured alias, favorite flag, trust level, and saved Trusted permissions
    // instead of overwriting them on subsequent sessions.
    let preserved_alias = existing_dev
        .as_ref()
        .filter(|r| !r.alias.trim().is_empty())
        .map(|r| r.alias.clone())
        .unwrap_or_else(|| client_hello.device_name.clone());
    let preserved_trust = existing_dev
        .as_ref()
        .map(|r| r.trust_level)
        .unwrap_or(TrustStatus::AskEachTime);
    let preserved_fav = existing_dev.as_ref().is_some_and(|r| r.favorite);
    let preserved_perms = existing_dev
        .as_ref()
        .filter(|r| r.trust_level == TrustStatus::Trusted)
        .map(|r| r.permissions)
        .unwrap_or(granted_perms);

    let _ = core.storage.upsert_trusted_device(&TrustedDeviceRow {
        endpoint_id: remote_id.clone(),
        alias: preserved_alias,
        trust_level: preserved_trust,
        favorite: preserved_fav,
        platform: client_hello.platform.clone(),
        last_seen: unix_ms() as i64,
        permissions: preserved_perms,
    });
    let _ = core.storage.append_security_audit(
        "auth_granted",
        &remote_id,
        &format!(
            "session={session_id},epoch={session_epoch},unattended={granted_via_unattended}"
        ),
    );

    let auth_ok = pb::AuthResult {
        accepted: true,
        session_epoch,
        session_id: session_id.clone(),
        granted_permissions: Some(perms_to_proto(&granted_perms)),
        resume_token,
        resume_expires_unix_ms,
        reason: String::new(),
        retry_after_ms: 0,
    };
    if let Ok(cf) = ControlFrame::from_proto(
        MessageType::AuthResult,
        auth_frame.request_id,
        session_epoch,
        &auth_ok,
    ) {
        if stream::send_control(&mut ctrl_send, &cf).await.is_err() {
            return;
        }
    }

    // 3. Await SessionStart / SessionResume matching current epoch
    let start_frame = match tokio::time::timeout(
        Duration::from_secs(15),
        read_control_frame(&mut ctrl_recv, |_, mt, _, ep| {
            if ep != session_epoch {
                return Err(RdError::Protocol("会话代数不匹配".into()));
            }
            if mt != MessageType::SessionStart && mt != MessageType::SessionResume {
                return Err(RdError::Protocol("期望 SessionStart 或 SessionResume".into()));
            }
            Ok(())
        }),
    )
    .await
    {
        Ok(Ok(f)) => f,
        _ => {
            conn.close(15, b"missing session start");
            return;
        }
    };

    let (pref_disp_num, req_w_raw, req_h_raw, req_fps_raw, req_bitrate_kbps, has_explicit_req) =
        if start_frame.message_type == MessageType::SessionStart {
            if let Ok(s) = start_frame.decode_proto::<pb::SessionStart>() {
                (
                    s.preferred_display_numeric_id,
                    s.requested_width,
                    s.requested_height,
                    if s.requested_fps > 0 { s.requested_fps } else { cfg_snap.video.fps },
                    if s.requested_bitrate_kbps > 0 {
                        s.requested_bitrate_kbps
                    } else {
                        cfg_snap.video.initial_bitrate_kbps
                    },
                    s.requested_fps > 0 || s.requested_bitrate_kbps > 0,
                )
            } else {
                (
                    active_display_num,
                    0,
                    0,
                    cfg_snap.video.fps,
                    cfg_snap.video.initial_bitrate_kbps,
                    false,
                )
            }
        } else {
            (
                active_display_num,
                0,
                0,
                cfg_snap.video.fps,
                cfg_snap.video.initial_bitrate_kbps,
                false,
            )
        };

    let selected_disp = displays
        .iter()
        .find(|d| d.numeric_id == pref_disp_num)
        .or_else(|| displays.first())
        .cloned()
        .unwrap_or_else(synthetic_display);

    // `0x0` means "Native" (use selected host display's native resolution capped at 4K).
    let req_w = if req_w_raw > 0 {
        req_w_raw.min(3840)
    } else {
        selected_disp.width.clamp(640, 3840)
    };
    let req_h = if req_h_raw > 0 {
        req_h_raw.min(2160)
    } else {
        selected_disp.height.clamp(360, 2160)
    };
    let req_fps = req_fps_raw.clamp(15, 240);

    // Negotiate mutually supported codec & hardware capability ceiling (up to 4K / requested FPS)
    // without quantizing custom/intermediate targets like 1600x900 or 2560x1600 down to a lower tier.
    let cap_probe_w = req_w.max(selected_disp.width).clamp(640, 3840);
    let cap_probe_h = req_h.max(selected_disp.height).clamp(360, 2160);
    let negotiated_profile: Option<CodecProfile> = negotiate_video_profile(
        &host_caps.video_encode,
        &client_caps.video_decode,
        None,
        cap_probe_w,
        cap_probe_h,
        req_fps.max(60),
    );
    let initial_codec = negotiated_profile
        .as_ref()
        .map(|p| p.codec)
        .unwrap_or(VideoCodec::H264);
    let codec_cap_w = negotiated_profile
        .as_ref()
        .map(|p| p.width)
        .unwrap_or(3840);
    let codec_cap_h = negotiated_profile
        .as_ref()
        .map(|p| p.height)
        .unwrap_or(2160);
    let codec_cap_fps = negotiated_profile
        .as_ref()
        .map(|p| p.fps)
        .unwrap_or(240);

    let init_w = req_w.min(selected_disp.width).min(codec_cap_w).max(320) & !1;
    let init_h = req_h.min(selected_disp.height).min(codec_cap_h).max(240) & !1;
    let init_fps = req_fps.min(codec_cap_fps.max(15)).clamp(15, 240);

    // Close any superseded host session first so input/capture cleanly resets
    if let Some(prev) = core.host_handle.lock().take() {
        prev.stop.store(true, Ordering::Relaxed);
        let _ = prev.injector.lock().release_all_inputs();
        if let Some(cap) = prev.capture_handle.lock().take() {
            cap.stop();
        }
        if let Some(aud) = prev.audio_sender.lock().take() {
            aud.stop();
        }
        prev.conn.close(0, b"superseded");
    }

    let injector = (core.injector_factory.read())();
    let injector_arc = Arc::new(Mutex::new(injector));
    let perms_arc = Arc::new(RwLock::new(granted_perms));
    let topology_epoch = Arc::new(AtomicU32::new(1));
    let displays_arc = Arc::new(RwLock::new(displays.clone()));
    let active_display_id_arc = Arc::new(AtomicU32::new(selected_disp.numeric_id));

    let path_watcher = core.network.watch_paths(&conn);
    let initial_path = path_watcher.latest().active_path_kind;

    let abr = Arc::new(Mutex::new(AbrController::new(
        cfg_snap.video.clone(),
        init_w,
        init_h,
        init_fps,
        initial_path,
    )));
    let abr_init = if has_explicit_req && initial_path.is_direct() {
        // On direct links, start directly at the user's chosen resolution/FPS with crisp initial bitrate
        // (capped safely on frame 1 at 16 Mbps while ABR/user override ramps or maintains clarity;
        // `on_idr_send_failure` still fast-downshifts if an unexpectedly constrained link drops IDR).
        let direct_start_kbps = req_bitrate_kbps.clamp(2_000, 35_000);
        abr.lock().apply_user_override(
            init_w,
            init_h,
            init_fps,
            direct_start_kbps,
            cfg_snap.video.adaptive_bitrate,
        )
    } else {
        abr.lock().current_decision("initial")
    };

    // Start Capture+Encode pipeline
    // If host is currently at Lock Screen / Secure Desktop and SYSTEM helper is running, wake display first
    // so the monitor immediately exits power-save and renders the login password screen.
    if rd_platform_windows::dpi::is_secure_desktop_likely_active() {
        rd_platform_windows::dpi::wake_display_if_asleep();
        if let Ok(mut hc) = rd_platform_windows::system_service::SystemHelperClient::connect(250) {
            let _ = hc.request(&rd_platform_windows::system_service::HelperRequest::WakeDisplay);
        }
    }
    let cap_handle_box = match HostCaptureEncodeHandle::start(HostVideoPipelineConfig {
        capture_backend: cap_backend.clone(),
        display_id: if cap_backend.eq_ignore_ascii_case("synthetic") {
            None
        } else {
            Some(selected_disp.id.clone())
        },
        codec: initial_codec,
        width: abr_init.target_width,
        height: abr_init.target_height,
        fps: abr_init.target_fps,
        bitrate_kbps: abr_init.target_bitrate_kbps.max(400),
        full_range: false,
        allow_hardware: true,
        topology_epoch: topology_epoch.load(Ordering::Relaxed),
        shared_topology_epoch: Some(Arc::clone(&topology_epoch)),
    }) {
        Ok(h) => Arc::new(h),
        Err(e) => {
            warn!(error = %e, "failed to start host capture/encode pipeline");
            let _ = injector_arc.lock().release_all_inputs();
            conn.close(16, b"capture init failed");
            return;
        }
    };
    let cap_shared: Arc<Mutex<Option<Arc<HostCaptureEncodeHandle>>>> =
        Arc::new(Mutex::new(Some(Arc::clone(&cap_handle_box))));

    // Audio pipeline (spawned asynchronously so WASAPI init never delays initial VideoConfig / IDR delivery)
    let audio_status = if granted_perms.receive_audio && !core.headless_audio.load(Ordering::Relaxed) {
        "音频初始化中...".to_string()
    } else {
        "未授权".to_string()
    };
    let audio_available = false;
    let audio_sender: Arc<Mutex<Option<HostAudioSender>>> = Arc::new(Mutex::new(None));
    if granted_perms.receive_audio && !core.headless_audio.load(Ordering::Relaxed) {
        let aud_conn = conn.clone();
        let aud_slot = Arc::clone(&audio_sender);
        let aud_stop = Arc::clone(&stop);
        let aud_core = Arc::clone(&core);
        let aud_sid = session_id.clone();
        let frame_dur_ms = cfg_snap.audio.frame_duration_ms;
        tokio::spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                HostAudioSender::start(aud_conn, session_epoch, 64, frame_dur_ms)
            })
            .await;
            match res {
                Ok(Ok((sender, _))) => {
                    if aud_stop.load(Ordering::Relaxed) {
                        sender.stop();
                        return;
                    }
                    *aud_slot.lock() = Some(sender);
                    let mut snap = aud_core.snapshot.write();
                    if snap.session_id == aud_sid {
                        snap.audio_available = true;
                        snap.audio_status = "Opus 48kHz 实时传输中".into();
                    }
                }
                Ok(Err(AudioAvailability::DisabledNoDatagram(msg)))
                | Ok(Err(AudioAvailability::DeviceUnavailable(msg))) => {
                    let mut snap = aud_core.snapshot.write();
                    if snap.session_id == aud_sid {
                        snap.audio_available = false;
                        snap.audio_status = msg.clone();
                    }
                    drop(snap);
                    aud_core.emit(SessionEvent::AudioNotice {
                        available: false,
                        message: msg,
                    });
                }
                _ => {}
            }
        });
    }

    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<ControlFrame>(128);
    let pending_outgoing_files = Arc::new(Mutex::new(HashMap::new()));
    let pending_incoming_files = Arc::new(Mutex::new(HashMap::new()));
    let active_incoming_plans = Arc::new(Mutex::new(HashMap::new()));

    let active_handle = Arc::new(ActiveHostHandle {
        session_id: session_id.clone(),
        peer_id: remote_id.clone(),
        session_epoch,
        permissions: Arc::clone(&perms_arc),
        injector: Arc::clone(&injector_arc),
        capture_handle: Arc::clone(&cap_shared),
        audio_sender: Arc::clone(&audio_sender),
        ctrl_tx: ctrl_tx.clone(),
        stop: Arc::clone(&stop),
        conn: conn.clone(),
        pending_outgoing_files: Arc::clone(&pending_outgoing_files),
        pending_incoming_files: Arc::clone(&pending_incoming_files),
        active_incoming_plans: Arc::clone(&active_incoming_plans),
    });
    *core.host_handle.lock() = Some(Arc::clone(&active_handle));

    core.telemetry.reset_session();
    core.telemetry.update_with(|s| {
        s.session_id = session_id.clone();
        s.session_epoch = session_epoch;
    });
    core.set_session_state(
        SessionFsmState::Active,
        SessionRole::Host,
        &session_id,
        session_epoch,
        &remote_id,
        &client_hello.device_name,
        granted_perms,
        displays.clone(),
        selected_disp.numeric_id,
        audio_available,
        &audio_status,
    );

    // Send DisplayList
    let disp_list_msg = pb::DisplayList {
        displays: displays.iter().map(display_to_proto).collect(),
        active_display_numeric_id: selected_disp.numeric_id,
        topology_epoch: 1,
    };
    if let Ok(cf) = ControlFrame::from_proto(
        MessageType::DisplayList,
        0,
        session_epoch,
        &disp_list_msg,
    ) {
        let _ = ctrl_tx.send(cf).await;
    }

    let started_at_ms = unix_ms() as i64;
    let started_instant = Instant::now();

    // Control Writer task
    let writer_stop = Arc::clone(&stop);
    let writer_task = tokio::spawn(async move {
        while let Some(frame) = ctrl_rx.recv().await {
            if writer_stop.load(Ordering::Relaxed) {
                break;
            }
            if stream::send_control(&mut ctrl_send, &frame).await.is_err() {
                writer_stop.store(true, Ordering::Relaxed);
                break;
            }
        }
    });

    // Video TX task (Channel 0 VideoConfig + ConfigAckGate + Channel 3 hybrid TX)
    let ack_gate = Arc::new(ConfigAckGate::new());
    let video_tx_stop2 = Arc::clone(&stop);
    let video_tx_conn2 = conn.clone();
    let video_tx_ctrl2 = ctrl_tx.clone();
    let video_tx_gate2 = Arc::clone(&ack_gate);
    let video_tx_core2 = Arc::clone(&core);
    let video_tx_abr2 = Arc::clone(&abr);
    let cap_arc_opt = Some(cap_handle_box);
    let video_tx_task = tokio::spawn(async move {
        let Some(cap) = cap_arc_opt else {
            return;
        };
        let limiter = Arc::new(Semaphore::new(6));
        let mut tx_stats = VideoTxStats::default();
        let mut last_idr_retry_at = Instant::now() - Duration::from_secs(2);
        while !video_tx_stop2.load(Ordering::Relaxed) {
            let (cfg_opt, frame_opt) = tokio::select! {
                res = cap.next_output() => res,
                _ = tokio::time::sleep(Duration::from_millis(200)) => continue,
            };
            if let Some(vcfg) = cfg_opt {
                let cid = vcfg.config_id;
                video_tx_gate2.mark_config_sent(cid);
                if let Ok(cf) =
                    ControlFrame::from_proto(MessageType::VideoConfig, cid as u64, session_epoch, &vcfg)
                {
                    let _ = video_tx_ctrl2.send(cf).await;
                }
            }
            if let Some(frame) = frame_opt {
                if frame.is_keyframe && !video_tx_gate2.is_acked(frame.config_id) {
                    let acked = video_tx_gate2
                        .wait_for_ack(frame.config_id, Duration::from_millis(2000))
                        .await;
                    if !acked {
                        warn!(
                            config_id = frame.config_id,
                            frame_id = frame.frame_id,
                            "VideoConfigAck wait timed out; sending IDR anyway and will refresh upon ACK"
                        );
                    }
                }
                if let Err(err) = send_encoded_frame_hybrid(
                    &video_tx_conn2,
                    session_epoch,
                    &frame,
                    &limiter,
                    &mut tx_stats,
                    Some(&video_tx_gate2),
                )
                .await
                {
                    warn!(
                        error = %err,
                        frame_id = frame.frame_id,
                        is_keyframe = frame.is_keyframe,
                        bytes = frame.data.len(),
                        "host video frame send failed"
                    );
                    if frame.is_keyframe {
                        if let Some(dec) = video_tx_abr2.lock().on_idr_send_failure(Instant::now()) {
                            video_tx_core2
                                .file_limiter
                                .set_budget_kbps(dec.file_transfer_budget_kbps);
                            cap.set_quality(
                                dec.target_width,
                                dec.target_height,
                                dec.target_fps,
                                dec.target_bitrate_kbps,
                            );
                            warn!(
                                target_w = dec.target_width,
                                target_h = dec.target_height,
                                target_fps = dec.target_fps,
                                target_bitrate_kbps = dec.target_bitrate_kbps,
                                "IDR delivery failed; ABR stepped down video profile"
                            );
                            last_idr_retry_at = Instant::now();
                        } else if last_idr_retry_at.elapsed() >= Duration::from_millis(1000) {
                            last_idr_retry_at = Instant::now();
                            cap.request_keyframe();
                        }
                    }
                }

                let hstats = cap.stats();
                video_tx_core2.telemetry.record_encode_ms(frame.encode_us as f32 / 1000.0);
                video_tx_core2.telemetry.update_with(|s| {
                    s.capture_fps = hstats.encode_fps;
                    s.encode_fps = hstats.encode_fps;
                    s.codec_name = hstats.codec;
                    s.hardware_accelerated = hstats.hardware_encoding;
                    s.width = frame.width;
                    s.height = frame.height;
                    s.bitrate_kbps = hstats.bitrate_kbps;
                    s.frames_encoded = hstats.encoded_frames;
                    s.frames_dropped = hstats.dropped_capture_frames + hstats.dropped_encode_frames;
                });
            }
        }
        cap.stop();
    });

    // Helper for input dispatch
    let input_guard = Arc::new(Mutex::new(InputOrderGuard::default()));
    input_guard
        .lock()
        .set_topology_epoch(topology_epoch.load(Ordering::Relaxed));
    let input_reporter = InputFailureReporter::new(
        Arc::clone(&core),
        ctrl_tx.clone(),
        session_epoch,
    );
    let clipboard_mgr = Arc::new(ClipboardSyncManager::default());
    clipboard_mgr.seed_initial_sequence();

    // Channel 0 Control Reader Task
    let ctrl_read_stop = Arc::clone(&stop);
    let ctrl_read_core = Arc::clone(&core);
    let ctrl_read_perms = Arc::clone(&perms_arc);
    let ctrl_read_inj = Arc::clone(&injector_arc);
    let ctrl_read_guard = Arc::clone(&input_guard);
    let ctrl_read_gate = Arc::clone(&ack_gate);
    let ctrl_read_cap = Arc::clone(&cap_shared);
    let ctrl_read_abr = Arc::clone(&abr);
    let ctrl_read_disps = Arc::clone(&displays_arc);
    let ctrl_read_act_disp = Arc::clone(&active_display_id_arc);
    let ctrl_read_topo = Arc::clone(&topology_epoch);
    let ctrl_read_tx = ctrl_tx.clone();
    let ctrl_read_clip = Arc::clone(&clipboard_mgr);
    let ctrl_read_conn = conn.clone();
    let ctrl_read_remote = remote_id.clone();
    let ctrl_read_out_files = Arc::clone(&pending_outgoing_files);
    let ctrl_read_in_files = Arc::clone(&pending_incoming_files);
    let ctrl_read_in_plans = Arc::clone(&active_incoming_plans);
    let ctrl_read_session_id = session_id.clone();

    let ctrl_read_task = tokio::spawn(async move {
        while !ctrl_read_stop.load(Ordering::Relaxed) {
            let cf = match read_control_frame(&mut ctrl_recv, |_, _, _, ep| {
                if ep != session_epoch {
                    return Err(RdError::Protocol(format!(
                        "拒绝旧会话代数控制帧: got={ep}, active={session_epoch}"
                    )));
                }
                Ok(())
            })
            .await
            {
                Ok(f) => f,
                Err(_) => {
                    ctrl_read_stop.store(true, Ordering::Relaxed);
                    break;
                }
            };

            let perms_now = *ctrl_read_perms.read();
            match cf.message_type {
                MessageType::VideoConfigAck => {
                    if let Ok(ack) = cf.decode_proto::<pb::VideoConfigAck>() {
                        ctrl_read_gate.on_ack(ack.config_id, ack.accepted);
                        if ack.accepted {
                            if let Some(cap) = ctrl_read_cap.lock().as_ref() {
                                cap.request_keyframe();
                            }
                        }
                    }
                }
                MessageType::RequestKeyframe => {
                    if let Some(cap) = ctrl_read_cap.lock().as_ref() {
                        cap.request_keyframe();
                    }
                }
                MessageType::SetQuality => {
                    if let Ok(q) = cf.decode_proto::<pb::SetQuality>() {
                        let (disp_w, disp_h) = {
                            let active_num = ctrl_read_act_disp.load(Ordering::Relaxed);
                            let dlist = ctrl_read_disps.read();
                            dlist
                                .iter()
                                .find(|d| d.numeric_id == active_num)
                                .or_else(|| dlist.first())
                                .map(|d| (d.width.clamp(640, 3840), d.height.clamp(360, 2160)))
                                .unwrap_or((1920, 1080))
                        };
                        // `0` width/height means "Native" (host active display resolution, capped at 4K)
                        let w = if q.max_width > 0 {
                            q.max_width.min(disp_w).clamp(320, 3840)
                        } else {
                            disp_w
                        };
                        let h = if q.max_height > 0 {
                            q.max_height.min(disp_h).clamp(240, 2160)
                        } else {
                            disp_h
                        };
                        let fps = if q.target_fps > 0 {
                            q.target_fps.clamp(15, 240)
                        } else {
                            60
                        };
                        let br = if q.max_bitrate_kbps > 0 {
                            q.max_bitrate_kbps.clamp(400, 100_000)
                        } else {
                            12_000
                        };
                        // Update ABR controller FIRST so subsequent ReceiverReport ticks never revert user settings!
                        let dec = ctrl_read_abr
                            .lock()
                            .apply_user_override(w, h, fps, br, q.adaptive);
                        if let Some(cap) = ctrl_read_cap.lock().as_ref() {
                            cap.set_quality(
                                dec.target_width,
                                dec.target_height,
                                dec.target_fps,
                                dec.target_bitrate_kbps,
                            );
                        }
                    }
                }
                MessageType::DisplaySwitch => {
                    if authorize_action(&perms_now, SecurityAction::SwitchDisplay).is_err() {
                        continue;
                    }
                    if let Ok(sw) = cf.decode_proto::<pb::DisplaySwitch>() {
                        let target_disp = {
                            let dlist = ctrl_read_disps.read();
                            dlist
                                .iter()
                                .find(|d| {
                                    (!sw.display_id.is_empty() && d.id == sw.display_id)
                                        || d.numeric_id == sw.display_numeric_id
                                })
                                .cloned()
                        };
                        if let Some(disp) = target_disp {
                            ctrl_read_act_disp.store(disp.numeric_id, Ordering::Relaxed);
                            let new_topo = ctrl_read_topo.fetch_add(1, Ordering::Relaxed) + 1;
                            ctrl_read_guard.lock().set_topology_epoch(new_topo);
                            if let Some(cap) = ctrl_read_cap.lock().as_ref() {
                                cap.switch_display(disp.id.clone());
                            }
                            let _ = ctrl_read_inj.lock().release_all_inputs();
                            let dl = pb::DisplayList {
                                displays: ctrl_read_disps.read().iter().map(display_to_proto).collect(),
                                active_display_numeric_id: disp.numeric_id,
                                topology_epoch: new_topo,
                            };
                            if let Ok(out) = ControlFrame::from_proto(
                                MessageType::DisplayList,
                                cf.request_id,
                                session_epoch,
                                &dl,
                            ) {
                                let _ = ctrl_read_tx.send(out).await;
                            }
                        }
                    }
                }
                MessageType::Ping => {
                    if let Ok(p) = cf.decode_proto::<pb::Ping>() {
                        let pong = pb::Pong {
                            ping_timestamp_us: p.timestamp_us,
                            host_timestamp_us: rd_core::monotonic_us(),
                            sequence: p.sequence,
                        };
                        if let Ok(out) = ControlFrame::from_proto(
                            MessageType::Pong,
                            cf.request_id,
                            session_epoch,
                            &pong,
                        ) {
                            let _ = ctrl_read_tx.send(out).await;
                        }
                    }
                }
                MessageType::ReceiverReport => {
                    if let Ok(rep) = cf.decode_proto::<pb::ReceiverReport>() {
                        let net_snap = ctrl_read_core.network.get_metrics(&ctrl_read_conn);
                        ctrl_read_core.telemetry.update_with(|s| {
                            s.render_fps = rep.render_fps as f32;
                            s.decode_ms = Some(rep.decode_time_ms as f32);
                            s.decode_queue_depth = rep.decode_queue_depth;
                            s.frame_loss_rate = rep.frame_loss_rate as f32;
                            s.packet_loss_rate = rep.packet_loss_rate as f32;
                        });
                        let snap_now = ctrl_read_core.telemetry.snapshot();
                        let net_rtt = net_snap.selected_rtt_ms.unwrap_or(10.0);
                        let obs = QosObservation {
                            rtt_ms: net_rtt,
                            rtt_baseline_ms: snap_now.rtt_baseline_ms.unwrap_or(net_rtt),
                            packet_loss_rate: rep.packet_loss_rate as f32,
                            frame_loss_rate: rep.frame_loss_rate as f32,
                            goodput_kbps: rep.goodput_kbps as f32,
                            send_queue_age_ms: 0.0,
                            decode_queue_depth: rep.decode_queue_depth,
                            render_fps: rep.render_fps as f32,
                            path_kind: net_snap.active_path_kind,
                            encode_ms: snap_now.encode_ms.unwrap_or(2.0),
                            decode_ms: rep.decode_time_ms as f32,
                        };
                        if let Some(dec) = ctrl_read_abr.lock().evaluate_at(&obs, Instant::now()) {
                            ctrl_read_core
                                .file_limiter
                                .set_budget_kbps(dec.file_transfer_budget_kbps);
                            if let Some(cap) = ctrl_read_cap.lock().as_ref() {
                                let cur_st = cap.stats();
                                if dec.target_width != cur_st.width
                                    || dec.target_height != cur_st.height
                                    || dec.target_fps != cur_st.target_fps
                                {
                                    cap.set_quality(
                                        dec.target_width,
                                        dec.target_height,
                                        dec.target_fps,
                                        dec.target_bitrate_kbps,
                                    );
                                } else {
                                    cap.set_bitrate_kbps(dec.target_bitrate_kbps);
                                    if dec.request_keyframe {
                                        cap.request_keyframe();
                                    }
                                }
                            }
                        }
                    }
                }
                MessageType::ClipboardUpdate => {
                    if let Ok(upd) = cf.decode_proto::<pb::ClipboardUpdate>() {
                        let max_b = ctrl_read_core
                            .config
                            .read()
                            .clipboard
                            .max_text_bytes
                            .min(MAX_CLIPBOARD_BYTES);
                        if let Err(e) = ctrl_read_clip.register_remote_update(&upd, &perms_now, max_b) {
                            let _ = ctrl_read_core.storage.append_security_audit(
                                "clipboard_rejected",
                                &ctrl_read_remote,
                                &e.to_string(),
                            );
                        }
                    }
                }
                MessageType::FileOffer => {
                    if let Ok(offer) = cf.decode_proto::<pb::FileOffer>() {
                        let allowed = authorize_action(&perms_now, SecurityAction::FileUpload).is_ok();
                        if !allowed {
                            let rej = pb::FileAccept {
                                transfer_id: offer.transfer_id,
                                accepted: false,
                                resume_offset: 0,
                                reason: "主机未授予文件上传权限".into(),
                            };
                            if let Ok(out) = ControlFrame::from_proto(
                                MessageType::FileAccept,
                                cf.request_id,
                                session_epoch,
                                &rej,
                            ) {
                                let _ = ctrl_read_tx.send(out).await;
                            }
                            continue;
                        }
                        let cfg_ft = ctrl_read_core.config.read().file_transfer.clone();
                        let base_dir = ctrl_read_core.receive_dir();
                        let max_file = 4 * 1024 * 1024 * 1024u64;
                        if !cfg_ft.require_confirmation || ctrl_read_core.auto_approve_for_test.read().is_some() {
                            match prepare_incoming_receive(
                                &base_dir,
                                Some(&ctrl_read_core.storage),
                                &ctrl_read_remote,
                                &offer,
                                max_file,
                            ) {
                                Ok(plan) => {
                                    let resume_offset = plan.resume_offset;
                                    ctrl_read_in_plans.lock().insert(offer.transfer_id, plan);
                                    ctrl_read_core.record_transfer_item(TransferUiItem {
                                        transfer_id: offer.transfer_id,
                                        file_name: offer.file_name.clone(),
                                        direction: "download".into(),
                                        transferred_bytes: resume_offset,
                                        total_bytes: offer.total_bytes,
                                        rate_bytes_per_sec: 0,
                                        status: "accepted".into(),
                                        blake3_verified: false,
                                        error: None,
                                    });
                                    let ok_msg = pb::FileAccept {
                                        transfer_id: offer.transfer_id,
                                        accepted: true,
                                        resume_offset,
                                        reason: String::new(),
                                    };
                                    if let Ok(out) = ControlFrame::from_proto(
                                        MessageType::FileAccept,
                                        cf.request_id,
                                        session_epoch,
                                        &ok_msg,
                                    ) {
                                        let _ = ctrl_read_tx.send(out).await;
                                    }
                                }
                                Err(e) => {
                                    let rej = pb::FileAccept {
                                        transfer_id: offer.transfer_id,
                                        accepted: false,
                                        resume_offset: 0,
                                        reason: e.to_string(),
                                    };
                                    if let Ok(out) = ControlFrame::from_proto(
                                        MessageType::FileAccept,
                                        cf.request_id,
                                        session_epoch,
                                        &rej,
                                    ) {
                                        let _ = ctrl_read_tx.send(out).await;
                                    }
                                }
                            }
                        } else {
                            ctrl_read_in_files.lock().insert(
                                offer.transfer_id,
                                PendingIncomingOffer {
                                    offer: offer.clone(),
                                    peer_id: ctrl_read_remote.clone(),
                                },
                            );
                            ctrl_read_core.emit(SessionEvent::FileOfferReceived(
                                PendingFileOfferPrompt {
                                    transfer_id: offer.transfer_id,
                                    peer_endpoint_id: ctrl_read_remote.clone(),
                                    file_name: offer.file_name,
                                    total_bytes: offer.total_bytes,
                                    is_upload: offer.is_upload,
                                },
                            ));
                        }
                    }
                }
                MessageType::FileAccept => {
                    if let Ok(acc) = cf.decode_proto::<pb::FileAccept>() {
                        if acc.accepted {
                            if let Some(src_path) = ctrl_read_out_files.lock().remove(&acc.transfer_id) {
                                let conn_f = ctrl_read_conn.clone();
                                let lim_f = Arc::clone(&ctrl_read_core.file_limiter);
                                let stop_f = Arc::clone(&ctrl_read_stop);
                                let core_f = Arc::clone(&ctrl_read_core);
                                let total_b = std::fs::metadata(&src_path).map(|m| m.len()).unwrap_or(0);
                                let fname = src_path
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("file")
                                    .to_string();
                                tokio::spawn(async move {
                                    let res = send_file_stream(
                                        &conn_f,
                                        session_epoch,
                                        &src_path,
                                        acc.transfer_id,
                                        acc.resume_offset,
                                        total_b,
                                        &lim_f,
                                        &stop_f,
                                        |p: TransferProgress| {
                                            core_f.record_transfer_item(TransferUiItem {
                                                transfer_id: p.transfer_id,
                                                file_name: p.file_name.clone(),
                                                direction: "upload".into(),
                                                transferred_bytes: p.transferred_bytes,
                                                total_bytes: p.total_bytes,
                                                rate_bytes_per_sec: p.rate_bytes_per_sec,
                                                status: if p.completed {
                                                    "completed".into()
                                                } else {
                                                    "sending".into()
                                                },
                                                blake3_verified: p.completed,
                                                error: None,
                                            });
                                        },
                                    )
                                    .await;
                                    if let Err(e) = res {
                                        core_f.record_transfer_item(TransferUiItem {
                                            transfer_id: acc.transfer_id,
                                            file_name: fname,
                                            direction: "upload".into(),
                                            transferred_bytes: acc.resume_offset,
                                            total_bytes: total_b,
                                            rate_bytes_per_sec: 0,
                                            status: "error".into(),
                                            blake3_verified: false,
                                            error: Some(e.to_string()),
                                        });
                                    }
                                });
                            }
                        }
                    }
                }
                MessageType::SessionStop => {
                    if let Ok(s) = cf.decode_proto::<pb::SessionStop>() {
                        if s.revoke_resume {
                            ctrl_read_core.resume_mgr.revoke_session(&ctrl_read_session_id);
                        }
                    }
                    let _ = ctrl_read_inj.lock().release_all_inputs();
                    ctrl_read_stop.store(true, Ordering::Relaxed);
                    break;
                }
                _ => {}
            }
        }
    });

    // Uni stream accept loop (Channel 1 KeyboardButton / Channel 5 Clipboard / Channel 6 FileTransfer)
    let uni_stop = Arc::clone(&stop);
    let uni_conn = conn.clone();
    let uni_perms = Arc::clone(&perms_arc);
    let uni_inj = Arc::clone(&injector_arc);
    let uni_guard = Arc::clone(&input_guard);
    let uni_disps = Arc::clone(&displays_arc);
    let uni_reporter = input_reporter.clone();
    let uni_core = Arc::clone(&core);
    let uni_clip = Arc::clone(&clipboard_mgr);
    let uni_plans = Arc::clone(&active_incoming_plans);
    let uni_remote = remote_id.clone();

    let uni_task = tokio::spawn(async move {
        while !uni_stop.load(Ordering::Relaxed) {
            let (uhdr, recv) = match uni_conn.accept_uni_with_header().await {
                Ok(v) => v,
                Err(_) => break,
            };
            if uhdr.session_epoch != session_epoch {
                continue;
            }
            match uhdr.channel {
                ChannelId::KeyboardButton => {
                    let perms_c = Arc::clone(&uni_perms);
                    let inj_c = Arc::clone(&uni_inj);
                    let guard_c = Arc::clone(&uni_guard);
                    let disps_c = Arc::clone(&uni_disps);
                    let rep_c = uni_reporter.clone();
                    let stop_c = Arc::clone(&uni_stop);
                    tokio::spawn(async move {
                        handle_input_stream(
                            recv,
                            session_epoch,
                            stop_c,
                            perms_c,
                            inj_c,
                            guard_c,
                            disps_c,
                            rep_c,
                        )
                        .await;
                    });
                }
                ChannelId::Clipboard => {
                    let perms_now = *uni_perms.read();
                    let max_b = uni_core
                        .config
                        .read()
                        .clipboard
                        .max_text_bytes
                        .min(MAX_CLIPBOARD_BYTES);
                    let clip_c = Arc::clone(&uni_clip);
                    let core_c = Arc::clone(&uni_core);
                    let rem_c = uni_remote.clone();
                    tokio::spawn(async move {
                        let mut r = recv;
                        if let Err(e) = clip_c
                            .apply_incoming_stream_dynamic(&mut r, &perms_now, max_b)
                            .await
                        {
                            let _ = core_c.storage.append_security_audit(
                                "clipboard_stream_rejected",
                                &rem_c,
                                &e.to_string(),
                            );
                        }
                    });
                }
                ChannelId::FileTransfer => {
                    let plans_c = Arc::clone(&uni_plans);
                    let core_c = Arc::clone(&uni_core);
                    let stop_c = Arc::clone(&uni_stop);
                    let rem_c = uni_remote.clone();
                    let perms_now = *uni_perms.read();
                    tokio::spawn(async move {
                        if !perms_now.file_upload {
                            return;
                        }
                        // Peek transfer_id so we locate the exact plan even across concurrent offers
                        let mut r = recv;
                        let mut id_buf = [0u8; 8];
                        if tokio::io::AsyncReadExt::read_exact(&mut r, &mut id_buf)
                            .await
                            .is_err()
                        {
                            return;
                        }
                        let tid = u64::from_be_bytes(id_buf);
                        let plan = plans_c.lock().remove(&tid);
                        if let Some(plan) = plan {
                            // Reconstruct stream prefixed with transfer_id so `recv_file_stream` verifies both tid & offset!
                            let prefix = tokio::io::AsyncReadExt::chain(&id_buf[..], r);
                            let fname = plan.file_name.clone();
                            let tbytes = plan.total_bytes;
                            let res = recv_file_stream(
                                prefix,
                                &plan,
                                Some(&core_c.storage),
                                &rem_c,
                                &stop_c,
                                |p| {
                                    core_c.record_transfer_item(TransferUiItem {
                                        transfer_id: p.transfer_id,
                                        file_name: p.file_name.clone(),
                                        direction: "download".into(),
                                        transferred_bytes: p.transferred_bytes,
                                        total_bytes: p.total_bytes,
                                        rate_bytes_per_sec: p.rate_bytes_per_sec,
                                        status: if p.completed {
                                            "completed".into()
                                        } else {
                                            "receiving".into()
                                        },
                                        blake3_verified: p.completed,
                                        error: None,
                                    });
                                },
                            )
                            .await;
                            if let Err(e) = res {
                                core_c.record_transfer_item(TransferUiItem {
                                    transfer_id: tid,
                                    file_name: fname,
                                    direction: "download".into(),
                                    transferred_bytes: plan.resume_offset,
                                    total_bytes: tbytes,
                                    rate_bytes_per_sec: 0,
                                    status: "error".into(),
                                    blake3_verified: false,
                                    error: Some(e.to_string()),
                                });
                            }
                        }
                    });
                }
                _ => {}
            }
        }
    });

    // Pointer Motion Datagram accept loop (Channel 2)
    let dg_stop = Arc::clone(&stop);
    let dg_conn = conn.clone();
    let dg_perms = Arc::clone(&perms_arc);
    let dg_inj = Arc::clone(&injector_arc);
    let dg_guard = Arc::clone(&input_guard);
    let dg_disps = Arc::clone(&displays_arc);
    let dg_reporter = input_reporter.clone();
    let dg_task = tokio::spawn(async move {
        let mut last_drop_log = Instant::now() - Duration::from_secs(10);
        let mut dropped_perm_or_guard = 0u64;
        while !dg_stop.load(Ordering::Relaxed) {
            let Ok(raw) = dg_conn.read_datagram().await else {
                break;
            };
            let Ok(pkt) = PointerMotionDatagram::decode(&raw) else {
                continue;
            };
            if pkt.session_epoch != session_epoch {
                continue;
            }
            if !dg_perms.read().control_mouse {
                dropped_perm_or_guard += 1;
                if last_drop_log.elapsed() >= Duration::from_secs(5) {
                    last_drop_log = Instant::now();
                    warn!(
                        dropped = dropped_perm_or_guard,
                        "host dropped pointer datagram(s): control_mouse permission is false"
                    );
                }
                continue;
            }
            if !dg_guard
                .lock()
                .allow_absolute_motion(pkt.topology_epoch, pkt.pointer_seq)
            {
                dropped_perm_or_guard += 1;
                if last_drop_log.elapsed() >= Duration::from_secs(5) {
                    last_drop_log = Instant::now();
                    warn!(
                        dropped = dropped_perm_or_guard,
                        pkt_topo = pkt.topology_epoch,
                        pkt_seq = pkt.pointer_seq,
                        "host InputOrderGuard rejected pointer datagram(s)"
                    );
                }
                continue;
            }
            let disp_opt = {
                let list = dg_disps.read();
                list.iter()
                    .find(|d| d.numeric_id == pkt.display_numeric_id)
                    .or_else(|| list.first())
                    .cloned()
            };
            if let Some(disp) = disp_opt {
                if let Err(err) = dg_inj
                    .lock()
                    .move_mouse_abs(&disp, pkt.x_norm, pkt.y_norm)
                {
                    dg_reporter.report("move_mouse_abs_dg", &err);
                }
            }
        }
    });

    // Clipboard local poll & metrics/path watcher loop
    let poll_stop = Arc::clone(&stop);
    let poll_core = Arc::clone(&core);
    let poll_conn = conn.clone();
    let poll_perms = Arc::clone(&perms_arc);
    let poll_clip = Arc::clone(&clipboard_mgr);
    let poll_ctrl_tx = ctrl_tx.clone();
    let poll_watcher = path_watcher;
    let poll_task = tokio::spawn(async move {
        let mut last_path = PathKind::Unknown;
        let mut last_clip_at = Instant::now();
        while !poll_stop.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(350)).await;
            if poll_stop.load(Ordering::Relaxed) {
                break;
            }
            let ps = poll_watcher.latest();
            poll_core.telemetry.set_path(
                ps.active_path_kind,
                ps.selected_remote_addr.clone(),
                ps.selected_relay_url.clone(),
            );
            if let Some(rtt) = ps.selected_rtt_ms {
                poll_core.telemetry.record_rtt_ms(rtt);
            }
            poll_core.telemetry.update_with(|s| {
                s.connected = true;
                s.relay_traffic_ratio = ps.relay_traffic_ratio;
            });
            if ps.active_path_kind != last_path {
                last_path = ps.active_path_kind;
                poll_core.emit(SessionEvent::PathUpdated(ps));
            }

            if last_clip_at.elapsed() >= Duration::from_millis(450) {
                last_clip_at = Instant::now();
                let perms_now = *poll_perms.read();
                let max_b = poll_core
                    .config
                    .read()
                    .clipboard
                    .max_text_bytes
                    .min(MAX_CLIPBOARD_BYTES);
                if let Ok(Some(ch)) = poll_clip.poll_local_change(&perms_now, max_b) {
                    let update = pb::ClipboardUpdate {
                        transfer_id: ch.transfer_id,
                        mime: "text/plain; charset=utf-8".into(),
                        byte_length: ch.utf8_bytes.len() as u64,
                        blake3_hash: ch.blake3_hash.to_vec(),
                    };
                    if let Ok(cf) = ControlFrame::from_proto(
                        MessageType::ClipboardUpdate,
                        ch.transfer_id,
                        session_epoch,
                        &update,
                    ) {
                        if poll_ctrl_tx.send(cf).await.is_ok() {
                            if let Ok(mut uni) = poll_conn.raw().open_uni().await {
                                let _ = rd_protocol::write_clipboard_stream(
                                    &mut uni,
                                    session_epoch,
                                    ch.transfer_id,
                                    &ch.utf8_bytes,
                                    max_b,
                                )
                                .await;
                                let _ = uni.finish();
                            }
                        }
                    }
                }
            }
        }
    });

    // Wait for control loop termination (or unexpected uni shutdown), then abort auxiliary tasks immediately.
    // Note: `dg_task` may exit early when datagrams are disabled (e.g. relay/fallback), which must NOT end the session.
    let mut ctrl_read_task = ctrl_read_task;
    let mut uni_task = uni_task;
    tokio::select! {
        _ = &mut ctrl_read_task => {}
        _ = &mut uni_task => {}
    }

    stop.store(true, Ordering::Relaxed);
    let _ = injector_arc.lock().release_all_inputs();
    ctrl_read_task.abort();
    video_tx_task.abort();
    uni_task.abort();
    dg_task.abort();
    poll_task.abort();
    writer_task.abort();
    if let Some(cap) = cap_shared.lock().take() {
        cap.stop();
    }
    if let Some(aud) = audio_sender.lock().take() {
        aud.stop();
    }
    if core
        .host_handle
        .lock()
        .as_ref()
        .is_some_and(|h| h.session_epoch == session_epoch)
    {
        *core.host_handle.lock() = None;
    }

    let path_snap = core.network.get_metrics(&conn);
    let _ = core.storage.record_session_history(&SessionHistoryRow {
        id: 0,
        session_id: session_id.clone(),
        peer_id: remote_id.clone(),
        peer_name: client_hello.device_name,
        direction: "inbound".into(),
        path_kind: path_snap.active_path_kind.label().into(),
        started_at: started_at_ms,
        duration_ms: started_instant.elapsed().as_millis() as i64,
        result: "closed".into(),
    });

    let is_still_current = core.snapshot.read().session_epoch == session_epoch;
    if is_still_current {
        core.set_session_state(
            SessionFsmState::Closed,
            SessionRole::None,
            &session_id,
            session_epoch,
            &remote_id,
            "",
            SessionPermissions::default(),
            displays,
            active_display_num,
            false,
            "已断开",
        );
    }
}

#[derive(Clone)]
struct InputFailureReporter {
    core: Arc<SharedNodeCore>,
    ctrl_tx: mpsc::Sender<ControlFrame>,
    session_epoch: u32,
    last_reported: Arc<Mutex<Option<Instant>>>,
    error_count: Arc<AtomicU64>,
}

impl InputFailureReporter {
    fn new(
        core: Arc<SharedNodeCore>,
        ctrl_tx: mpsc::Sender<ControlFrame>,
        session_epoch: u32,
    ) -> Self {
        Self {
            core,
            ctrl_tx,
            session_epoch,
            last_reported: Arc::new(Mutex::new(None)),
            error_count: Arc::new(AtomicU64::new(0)),
        }
    }

    fn report(&self, action: &str, err: &RdError) {
        let count = self.error_count.fetch_add(1, Ordering::Relaxed) + 1;
        let should_emit = {
            let mut last = self.last_reported.lock();
            if last.is_none_or(|t| t.elapsed() >= Duration::from_secs(6)) {
                *last = Some(Instant::now());
                true
            } else {
                false
            }
        };
        if !should_emit {
            return;
        }
        let elevated = rd_platform_windows::sysinfo::is_process_elevated();
        let secure_desktop = rd_platform_windows::dpi::is_secure_desktop_likely_active();
        let err_text = err.to_string();
        let msg = if secure_desktop
            || err_text.contains("Winlogon")
            || err_text.contains("系统权限服务")
        {
            format!(
                "被控端当前正处于 Windows 锁屏/登录密码界面或 UAC 安全桌面，普通管理员权限无法采集安全桌面或注入键鼠 ({action})。请在被控端主页或安全中心点击「一键启用系统权限服务」后即可正常显示锁屏并输入密码。"
            )
        } else if !elevated && (err_text.contains("UIPI") || err_text.contains("SendInput 返回 0"))
        {
            "被控端输入注入被 Windows 安全隔离 (UIPI) 拦截：目标前台窗口为管理员权限，而被控端当前为普通权限。请在被控端启用「系统权限服务」（推荐）或点击「以管理员身份重启」。".to_string()
        } else if err_text.contains("UIPI") || err_text.contains("SendInput 返回 0") {
            format!(
                "被控端已处于管理员权限，但键鼠注入仍被 Windows 安全桌面 / UIPI 或安全策略拦截 ({action})：{err_text}。请在被控端启用「系统权限服务」（LocalSystem）以支持锁屏/登录密码/UAC 控制。"
            )
        } else {
            format!("被控端键鼠注入失败 ({action}): {err_text}")
        };
        warn!(
            action,
            count,
            elevated,
            error = %err_text,
            "host input injection failed"
        );
        self.core.emit(SessionEvent::Notice {
            level: "warn".into(),
            message: msg.clone(),
        });
        if let Ok(cf) = ControlFrame::from_proto(
            MessageType::Error,
            count,
            self.session_epoch,
            &pb::ErrorMessage {
                code: 4031,
                message: msg,
                fatal: false,
            },
        ) {
            let _ = self.ctrl_tx.try_send(cf);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_input_stream(
    mut recv: RecvStream,
    session_epoch: u32,
    stop: Arc<AtomicBool>,
    perms: Arc<RwLock<SessionPermissions>>,
    injector: Arc<Mutex<Box<dyn InputInjector>>>,
    guard: Arc<Mutex<InputOrderGuard>>,
    displays: Arc<RwLock<Vec<DisplayInfo>>>,
    reporter: InputFailureReporter,
) {
    let mut last_guard_warn = Instant::now() - Duration::from_secs(10);
    while !stop.load(Ordering::Relaxed) {
        let cf = match read_control_frame(&mut recv, |_, mt, _, ep| {
            if ep != session_epoch {
                return Err(RdError::Protocol("输入流会话代数不匹配".into()));
            }
            if mt != MessageType::InputEvent && mt != MessageType::InputReset {
                return Err(RdError::Protocol("通道 1 仅允许 InputEvent/InputReset".into()));
            }
            Ok(())
        })
        .await
        {
            Ok(f) => f,
            Err(_) => break,
        };

        if cf.message_type == MessageType::InputReset {
            let _ = injector.lock().release_all_inputs();
            continue;
        }
        let Ok(ev) = cf.decode_proto::<pb::InputEvent>() else {
            continue;
        };
        let p = *perms.read();
        let Some(kind) = ev.kind else {
            continue;
        };

        match kind {
            pb::input_event::Kind::Key(k) => {
                if authorize_action(&p, SecurityAction::ControlKeyboard).is_ok() {
                    if let Err(err) =
                        injector
                            .lock()
                            .key_event(k.scancode as u16, k.extended, k.pressed)
                    {
                        reporter.report("key_event", &err);
                    }
                } else if last_guard_warn.elapsed() >= Duration::from_secs(5) {
                    last_guard_warn = Instant::now();
                    warn!("host dropped key_event: control_keyboard permission is false");
                }
            }
            pb::input_event::Kind::UnicodeText(t) => {
                if authorize_action(&p, SecurityAction::ControlKeyboard).is_ok() {
                    if let Err(err) = injector.lock().inject_unicode_text(&t.text) {
                        reporter.report("unicode_text", &err);
                    }
                }
            }
            pb::input_event::Kind::SystemShortcut(s) => {
                if authorize_action(&p, SecurityAction::ControlKeyboard).is_ok() {
                    if let Some(sc) = SystemShortcut::from_u32(s.shortcut) {
                        if let Err(err) = injector.lock().send_shortcut(sc) {
                            reporter.report("system_shortcut", &err);
                        }
                    }
                }
            }
            pb::input_event::Kind::MouseButton(b) => {
                if authorize_action(&p, SecurityAction::ControlMouse).is_err() {
                    if last_guard_warn.elapsed() >= Duration::from_secs(5) {
                        last_guard_warn = Instant::now();
                        warn!("host dropped mouse_button: control_mouse permission is false");
                    }
                    continue;
                }
                if !guard
                    .lock()
                    .accept_reliable_click(ev.topology_epoch, ev.pointer_seq)
                {
                    if last_guard_warn.elapsed() >= Duration::from_secs(5) {
                        last_guard_warn = Instant::now();
                        warn!(
                            ev_topo = ev.topology_epoch,
                            ev_seq = ev.pointer_seq,
                            "host InputOrderGuard rejected reliable mouse click"
                        );
                    }
                    continue;
                }
                let Some(btn) = MouseBtn::from_u32(b.button) else {
                    continue;
                };
                let disp_opt = {
                    let list = displays.read();
                    list.iter()
                        .find(|d| d.numeric_id == ev.display_numeric_id)
                        .or_else(|| list.first())
                        .cloned()
                };
                let coords = if b.has_coords {
                    Some((b.x_norm, b.y_norm))
                } else {
                    None
                };
                if let Err(err) =
                    injector
                        .lock()
                        .mouse_button_at(disp_opt.as_ref(), coords, btn, b.pressed)
                {
                    reporter.report("mouse_button", &err);
                }
            }
            pb::input_event::Kind::MouseAbs(m) => {
                if authorize_action(&p, SecurityAction::ControlMouse).is_err() {
                    continue;
                }
                if !guard
                    .lock()
                    .allow_absolute_motion(ev.topology_epoch, ev.pointer_seq)
                {
                    continue;
                }
                let disp_opt = {
                    let list = displays.read();
                    list.iter()
                        .find(|d| d.numeric_id == ev.display_numeric_id)
                        .or_else(|| list.first())
                        .cloned()
                };
                if let Some(disp) = disp_opt {
                    if let Err(err) = injector.lock().move_mouse_abs(&disp, m.x_norm, m.y_norm) {
                        reporter.report("move_mouse_abs_stream", &err);
                    }
                }
            }
            pb::input_event::Kind::MouseRel(m) => {
                if authorize_action(&p, SecurityAction::ControlMouse).is_ok() {
                    if let Err(err) = injector.lock().move_mouse_rel(m.dx, m.dy) {
                        reporter.report("move_mouse_rel", &err);
                    }
                }
            }
            pb::input_event::Kind::MouseWheel(w) => {
                if authorize_action(&p, SecurityAction::ControlMouse).is_ok() {
                    if let Err(err) = injector.lock().mouse_wheel(w.dx as i16, w.dy as i16) {
                        reporter.report("mouse_wheel", &err);
                    }
                }
            }
        }
    }
}
