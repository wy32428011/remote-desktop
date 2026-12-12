use parking_lot::{Mutex, RwLock};
use rd_audio::{AudioAvailability, HostAudioSender};
use rd_capture::enumerate_displays;
use rd_clipboard::{
    build_clipboard_update_frame, send_clipboard_stream_paced, ClipboardSyncManager,
    ClipboardTransferPolicy,
};
use rd_core::{
    negotiate_video_profile, unix_ms, CodecProfile, DegradationPolicy, DisplayInfo, RdError,
    SessionPermissions, TrustStatus, VideoCodec, MAX_VIDEO_BITRATE_KBPS, MAX_VIDEO_FPS,
    MIN_VIDEO_BITRATE_KBPS, MIN_VIDEO_FPS,
};
use rd_file_transfer::{
    prepare_incoming_receive, recv_file_stream, send_file_stream, IncomingTransferPlan,
    TransferProgress,
};
use rd_input::{InputOrderGuard, MouseBtn, SystemShortcut};
use rd_media::{
    send_encoded_frame_hybrid_tracked, ConfigAckGate, HostCaptureEncodeHandle,
    HostVideoPipelineConfig, VideoTxOutcome, VideoTxStats,
};
use rd_network::{stream, PeerConnection, RecvStream, SendStream};
use rd_protocol::{
    pb, read_control_frame, ChannelId, ControlFrame, MessageType, PointerMotionDatagram,
    MAX_CLIPBOARD_BYTES, PROTOCOL_VERSION,
};
use rd_qos::{AbrController, AbrDecision, QosObservation};
use rd_security::{authorize_action, PasswordGuard, SecurityAction};
use rd_storage::{SessionHistoryRow, TrustedDeviceRow};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Semaphore};
use tracing::{info, warn};
use rd_security::zeroize::{Zeroize, Zeroizing};

use crate::events::SessionEvent;
use crate::input_queue::{HostInputDispatcher, DEFAULT_STUCK_INPUT_WATCHDOG_IDLE};
use crate::node::SharedNodeCore;
use crate::state::{
    AuthDecision, PendingAuthPrompt, PendingFileOfferPrompt, SessionFsmState, SessionRole,
    SessionSnapshot, TransferUiItem,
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
    pub input_dispatcher: Arc<HostInputDispatcher>,
    pub capture_handle: Arc<Mutex<Option<Arc<HostCaptureEncodeHandle>>>>,
    pub audio_sender: Arc<Mutex<Option<HostAudioSender>>>,
    pub audio_user_enabled: Arc<AtomicBool>,
    pub audio_unavailable_reason: Arc<Mutex<Option<String>>>,
    pub ctrl_tx: mpsc::Sender<ControlFrame>,
    pub stop: Arc<AtomicBool>,
    pub conn: PeerConnection,
    pub pending_outgoing_files: Arc<Mutex<HashMap<u64, PathBuf>>>,
    pub pending_incoming_files: Arc<Mutex<HashMap<u64, PendingIncomingOffer>>>,
    pub active_incoming_plans: Arc<Mutex<HashMap<u64, IncomingTransferPlan>>>,
}

fn close_host_conn(core: &SharedNodeCore, conn: &PeerConnection, code: u32, reason: &str) {
    if code != 0 {
        conn.close(code, reason.as_bytes());
    }
    core.network.disconnect(conn, reason);
}

struct HostConnCleanupGuard {
    core: Arc<SharedNodeCore>,
    conn: PeerConnection,
}

impl Drop for HostConnCleanupGuard {
    fn drop(&mut self) {
        self.core
            .network
            .disconnect(&self.conn, "host connection ended");
    }
}

pub(crate) fn sanitize_f64_to_f32(v: f64, min: f32, max: f32, fallback: f32) -> f32 {
    if v.is_finite() {
        (v as f32).clamp(min, max)
    } else {
        fallback
    }
}

fn apply_host_audio_snapshot(
    snap: &mut SessionSnapshot,
    permitted: bool,
    user_enabled: bool,
    audio_paused: bool,
    has_sender: bool,
    effective_audio_kbps: u32,
    unavailable_reason: Option<&str>,
) {
    snap.audio_user_enabled = user_enabled;
    snap.audio_paused = audio_paused;
    if effective_audio_kbps > 0 {
        snap.audio_bitrate_kbps = effective_audio_kbps.clamp(12, 64);
    }
    if !permitted {
        snap.audio_available = false;
        snap.audio_status = "未授权".into();
    } else if !user_enabled {
        snap.audio_available = false;
        snap.audio_status = "已手动关闭音频（省流）".into();
    } else if audio_paused {
        snap.audio_available = false;
        snap.audio_status = "弱网保护已自动暂停音频".into();
    } else if has_sender {
        snap.audio_available = true;
        snap.audio_status = format!("Opus {}kbps 实时传输中", snap.audio_bitrate_kbps.clamp(12, 64));
    } else {
        snap.audio_available = false;
        if let Some(reason) = unavailable_reason {
            snap.audio_status = reason.to_string();
        } else if matches!(
            snap.audio_status.as_str(),
            "已手动关闭音频（省流）"
                | "已关闭系统音频（省流）"
                | "弱网保护已自动暂停音频"
                | "未授权"
        ) {
            snap.audio_status = "音频初始化中...".into();
        }
    }
}

impl ActiveHostHandle {
    pub fn set_local_audio_enabled(&self, core: &SharedNodeCore, enabled: bool) {
        self.audio_user_enabled.store(enabled, Ordering::Relaxed);
        let permitted = self.permissions.read().receive_audio;
        let has_sender = {
            let g = self.audio_sender.lock();
            if let Some(audio) = g.as_ref() {
                audio.set_enabled(permitted && enabled);
                true
            } else {
                false
            }
        };
        let unavailable = self.audio_unavailable_reason.lock().clone();
        let mut snap = core.snapshot.write();
        let audio_paused = snap.audio_paused;
        apply_host_audio_snapshot(
            &mut snap,
            permitted,
            enabled,
            audio_paused,
            has_sender,
            0,
            unavailable.as_deref(),
        );
    }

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
            self.input_dispatcher.release_all_sync();
        }
        let user_audio_on = self.audio_user_enabled.load(Ordering::Relaxed);
        let has_sender = {
            let g = self.audio_sender.lock();
            if let Some(audio) = g.as_ref() {
                audio.set_enabled(new_perms.receive_audio && user_audio_on);
                true
            } else {
                false
            }
        };
        let unavailable = self.audio_unavailable_reason.lock().clone();
        let mut snap = core.snapshot.write();
        snap.permissions = new_perms;
        snap.clipboard_enabled = new_perms.clipboard_read || new_perms.clipboard_write;
        let audio_paused = snap.audio_paused;
        apply_host_audio_snapshot(
            &mut snap,
            new_perms.receive_audio,
            user_audio_on,
            audio_paused,
            has_sender,
            0,
            unavailable.as_deref(),
        );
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
        self.stop.store(true, Ordering::Release);
        self.input_dispatcher.release_all_sync();
        self.input_dispatcher.shutdown_sync();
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
        close_host_conn(core, &self.conn, 1, reason);
    }
}

/// Applies every `AbrDecision` atomically across capture/encoder, audio, file transfer limiter,
/// local snapshot/telemetry, and downstream `QosStatus` notifications to the Controller.
#[derive(Clone)]
struct HostAbrApplier {
    core: Arc<SharedNodeCore>,
    cap_shared: Arc<Mutex<Option<Arc<HostCaptureEncodeHandle>>>>,
    audio_sender: Arc<Mutex<Option<HostAudioSender>>>,
    audio_user_enabled: Arc<AtomicBool>,
    audio_unavailable_reason: Arc<Mutex<Option<String>>>,
    perms: Arc<RwLock<SessionPermissions>>,
    ctrl_tx: mpsc::Sender<ControlFrame>,
    session_epoch: u32,
    /// Tracks the last `(target_width, target_height, target_fps)` sent to `cap.set_quality`
    /// so non-16:9 aspect-ratio-fitted `cur_st.width/height` NEVER triggers repeated encoder rebuilds.
    last_applied_target: Arc<Mutex<(u32, u32, u32)>>,
    last_decision: Arc<Mutex<AbrDecision>>,
    last_qos_sent: Arc<Mutex<Option<(pb::QosStatus, Instant)>>>,
}

impl HostAbrApplier {
    #[allow(clippy::too_many_arguments)]
    fn new(
        core: Arc<SharedNodeCore>,
        cap_shared: Arc<Mutex<Option<Arc<HostCaptureEncodeHandle>>>>,
        audio_sender: Arc<Mutex<Option<HostAudioSender>>>,
        audio_user_enabled: Arc<AtomicBool>,
        audio_unavailable_reason: Arc<Mutex<Option<String>>>,
        perms: Arc<RwLock<SessionPermissions>>,
        ctrl_tx: mpsc::Sender<ControlFrame>,
        session_epoch: u32,
        initial: AbrDecision,
    ) -> Self {
        let init_target = (
            initial.target_width,
            initial.target_height,
            initial.target_fps,
        );
        Self {
            core,
            cap_shared,
            audio_sender,
            audio_user_enabled,
            audio_unavailable_reason,
            perms,
            ctrl_tx,
            session_epoch,
            last_applied_target: Arc::new(Mutex::new(init_target)),
            last_decision: Arc::new(Mutex::new(initial)),
            last_qos_sent: Arc::new(Mutex::new(None)),
        }
    }

    fn latest_decision(&self) -> AbrDecision {
        self.last_decision.lock().clone()
    }

    fn apply(&self, dec: &AbrDecision, rtt_ms: f32, force_quality_set: bool) {
        *self.last_decision.lock() = dec.clone();

        // 1. Update host file transfer rate limiter honoring `file_transfer.adaptive_limit`
        let ft_cfg = self.core.config.read().file_transfer.clone();
        self.core
            .file_limiter
            .set_adaptive_enabled(ft_cfg.adaptive_limit);
        let resolved_ft = ft_cfg.resolve_budget_kbps(dec.file_transfer_budget_kbps, u32::MAX);
        if resolved_ft == u32::MAX {
            self.core.file_limiter.set_unlimited();
        } else {
            self.core.file_limiter.set_budget_kbps(resolved_ft);
        }

        // 2. Drive audio congestion pause & dynamic Opus bitrate (orthogonal to user mute)
        let has_sender = {
            let g = self.audio_sender.lock();
            if let Some(audio) = g.as_ref() {
                audio.set_congestion_paused(dec.audio_paused);
                if !dec.audio_paused && dec.audio_bitrate_kbps > 0 {
                    audio.set_bitrate_kbps(dec.audio_bitrate_kbps.clamp(12, 64));
                }
                true
            } else {
                false
            }
        };

        // 3. Drive capture/encoder smoothly without non-16:9 reconfigure storms, plus flush & network feedback
        if let Some(cap) = self.cap_shared.lock().as_ref() {
            cap.set_network_feedback(
                rtt_ms,
                dec.target_bitrate_kbps,
                dec.max_datagram_frags_per_pframe,
                dec.disable_still_refine,
            );
            if dec.flush_stale_frames {
                cap.flush_stale_frames();
            }
            let next_target = (dec.target_width, dec.target_height, dec.target_fps);
            let target_changed = {
                let mut prev = self.last_applied_target.lock();
                if force_quality_set || *prev != next_target {
                    *prev = next_target;
                    true
                } else {
                    false
                }
            };
            if target_changed {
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

        // 4. Synchronize snapshot, FSM Degraded state, and TelemetryHub
        let user_audio_on = self.audio_user_enabled.load(Ordering::Relaxed);
        let audio_permitted = self.perms.read().receive_audio;
        let unavailable = self.audio_unavailable_reason.lock().clone();
        {
            let mut snap = self.core.snapshot.write();
            snap.effective_width = dec.target_width;
            snap.effective_height = dec.target_height;
            snap.effective_fps = dec.target_fps;
            snap.effective_bitrate_kbps = dec.target_bitrate_kbps;
            snap.low_bandwidth_mode = dec.low_bandwidth_mode;
            snap.file_transfer_budget_kbps = dec.file_transfer_budget_kbps;
            apply_host_audio_snapshot(
                &mut snap,
                audio_permitted,
                user_audio_on,
                dec.audio_paused,
                has_sender,
                dec.audio_bitrate_kbps,
                unavailable.as_deref(),
            );
        }
        self.core.set_degraded_fsm(dec.degraded);
        self.core.telemetry.update_with(|t| {
            t.degraded = dec.degraded;
            t.low_bandwidth_mode = dec.low_bandwidth_mode;
            t.audio_paused = dec.audio_paused;
            t.file_transfer_budget_kbps = Some(dec.file_transfer_budget_kbps);
        });

        // 5. Notify Controller via QosStatus (for bidirectional upload throttling & UI feedback)
        self.emit_qos_status(dec, false);
    }

    fn emit_qos_status(&self, dec: &AbrDecision, force: bool) {
        let qos = pb::QosStatus {
            effective_width: dec.target_width,
            effective_height: dec.target_height,
            effective_fps: dec.target_fps,
            effective_bitrate_kbps: dec.target_bitrate_kbps,
            degraded: dec.degraded,
            low_bandwidth_mode: dec.low_bandwidth_mode,
            remote_file_budget_kbps: dec.file_transfer_budget_kbps,
            audio_paused: dec.audio_paused,
            audio_bitrate_kbps: dec.audio_bitrate_kbps,
            clipboard_throttled: dec.clipboard_throttled,
            reason: dec.reason.clone(),
        };
        let should_send = {
            let mut last = self.last_qos_sent.lock();
            let changed = last.as_ref().is_none_or(|(prev, ts)| {
                force
                    || prev.effective_width != qos.effective_width
                    || prev.effective_height != qos.effective_height
                    || prev.effective_fps != qos.effective_fps
                    || prev.effective_bitrate_kbps != qos.effective_bitrate_kbps
                    || prev.degraded != qos.degraded
                    || prev.low_bandwidth_mode != qos.low_bandwidth_mode
                    || prev.remote_file_budget_kbps != qos.remote_file_budget_kbps
                    || prev.audio_paused != qos.audio_paused
                    || prev.audio_bitrate_kbps != qos.audio_bitrate_kbps
                    || prev.clipboard_throttled != qos.clipboard_throttled
                    || ts.elapsed() >= Duration::from_secs(2)
            });
            if changed {
                *last = Some((qos.clone(), Instant::now()));
            }
            changed
        };
        if should_send {
            if let Ok(cf) =
                ControlFrame::from_proto(MessageType::QosStatus, 0, self.session_epoch, &qos)
            {
                let _ = self.ctrl_tx.try_send(cf);
            }
        }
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

const MAX_PENDING_AUTH_PROMPTS: usize = 4;

async fn verify_host_password_async(password: &str, stored_hash: Option<String>) -> bool {
    if password.is_empty() || password.len() > rd_security::password::MAX_PASSWORD_BYTES {
        return false;
    }
    let Some(hash) = stored_hash.filter(|h| PasswordGuard::is_valid_phc_hash(h)) else {
        return false;
    };
    let secret = Zeroizing::new(password.to_string());
    tokio::task::spawn_blocking(move || PasswordGuard::verify_password(&secret, &hash))
        .await
        .unwrap_or(false)
}

#[allow(clippy::too_many_arguments)]
async fn await_interactive_approval(
    core: &SharedNodeCore,
    conn: &PeerConnection,
    ctrl_send: &mut SendStream,
    req_frame_id: u64,
    remote_id: &str,
    client_hello: &pb::ClientHello,
    auth_method: &str,
    requested_preset: &str,
    requested_perms: SessionPermissions,
    host_policy_max: &SessionPermissions,
) -> Option<SessionPermissions> {
    let auto_test = *core.auto_approve_for_test.read();
    if let Some(test_perms) = auto_test {
        let mut granted = requested_perms
            .clamp_to(&test_perms)
            .clamp_to(host_policy_max);
        granted.unattended = false;
        return Some(granted);
    }

    let req_id = crate::wire::random_hex_id();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let overloaded = {
        let mut pending = core.pending_auth.lock();
        if pending.len() >= MAX_PENDING_AUTH_PROMPTS {
            true
        } else {
            pending.insert(req_id.clone(), tx);
            false
        }
    };
    if overloaded {
        send_auth_error(
            ctrl_send,
            req_frame_id,
            0,
            "被控端当前待确认连接请求过多，请稍后重试",
            3000,
        )
        .await;
        close_host_conn(core, conn, 13, "too many pending prompts");
        return None;
    }

    let mut prompt_perms = requested_perms.clamp_to(host_policy_max);
    prompt_perms.unattended = false;
    core.emit(SessionEvent::AuthPromptRequested(PendingAuthPrompt {
        request_id: req_id.clone(),
        peer_endpoint_id: remote_id.to_string(),
        peer_device_name: client_hello.device_name.clone(),
        peer_platform: client_hello.platform.clone(),
        auth_method: auth_method.to_string(),
        requested_preset: requested_preset.to_string(),
        requested_permissions: prompt_perms,
        created_at_unix_ms: unix_ms(),
    }));
    let decision = tokio::time::timeout(Duration::from_secs(45), rx).await;
    core.pending_auth.lock().remove(&req_id);
    match decision {
        Ok(Ok(AuthDecision::Approve(approved))) => {
            let mut granted = approved.clamp_to(host_policy_max);
            granted.unattended = false;
            Some(granted)
        }
        Ok(Ok(AuthDecision::Reject(reason))) => {
            let _ = core
                .storage
                .append_security_audit("interactive_rejected", remote_id, &reason);
            send_auth_error(ctrl_send, req_frame_id, 0, reason, 0).await;
            close_host_conn(core, conn, 13, "rejected by host");
            None
        }
        _ => {
            send_auth_error(ctrl_send, req_frame_id, 0, "等待被控端确认超时", 0).await;
            close_host_conn(core, conn, 13, "approval timeout");
            None
        }
    }
}

async fn preempt_existing_host_session(
    core: &SharedNodeCore,
    new_session_id: &str,
    new_session_epoch: u32,
    new_remote_id: &str,
) {
    let _guard = core.host_takeover_lock.lock().await;
    preempt_existing_host_session_locked(core, new_session_id, new_session_epoch, new_remote_id)
        .await;
}

async fn preempt_existing_host_session_locked(
    core: &SharedNodeCore,
    new_session_id: &str,
    new_session_epoch: u32,
    new_remote_id: &str,
) {
    let prev_opt = core.host_handle.lock().take();
    if let Some(prev) = prev_opt {
        let same_session_resume =
            prev.session_id == new_session_id && prev.peer_id == new_remote_id;
        prev.stop.store(true, Ordering::Release);
        // Immediately release all held keys/buttons on the superseded/zombie session!
        prev.input_dispatcher.release_all_sync();
        prev.input_dispatcher.shutdown_sync();

        if !same_session_resume {
            // Preempting a distinct older session: revoke its resume token and notify it with
            // `revoke_resume: true` so the superseded controller does not enter a reconnect ping-pong loop!
            core.resume_mgr.revoke_session(&prev.session_id);
            if prev.conn.raw().close_reason().is_none() {
                if let Ok(stop_cf) = ControlFrame::from_proto(
                    MessageType::SessionStop,
                    0,
                    prev.session_epoch,
                    &pb::SessionStop {
                        session_id: prev.session_id.clone(),
                        reason: "当前被控端已被新的已认证连接抢占接管".into(),
                        revoke_resume: true,
                    },
                ) {
                    let _ = prev.ctrl_tx.try_send(stop_cf);
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            }
            let _ = core.storage.append_security_audit(
                "session_preempted",
                new_remote_id,
                &format!(
                    "old_session={},old_peer={},old_epoch={},new_session={new_session_id},new_epoch={new_session_epoch}",
                    prev.session_id, prev.peer_id, prev.session_epoch
                ),
            );
        }

        if let Some(cap) = prev.capture_handle.lock().take() {
            cap.stop();
        }
        if let Some(aud) = prev.audio_sender.lock().take() {
            aud.stop();
        }
        close_host_conn(
            core,
            &prev.conn,
            31,
            if same_session_resume {
                "superseded by session resume"
            } else {
                "preempted by authenticated session"
            },
        );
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
    let _conn_cleanup_guard = HostConnCleanupGuard {
        core: Arc::clone(&core),
        conn: conn.clone(),
    };
    let remote_id = conn.remote_endpoint_id();
    info!(remote = %remote_id, "host accepted QUIC connection; awaiting Channel 0 handshake");

    let stop = Arc::new(AtomicBool::new(false));
    let (hdr, mut ctrl_send, mut ctrl_recv) =
        match tokio::time::timeout(Duration::from_secs(8), conn.accept_bi_with_header()).await {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                warn!(remote = %remote_id, error = %e, "failed reading initial stream header");
                close_host_conn(&core, &conn, 2, "bad initial stream");
                return;
            }
            Err(_) => {
                warn!(remote = %remote_id, "handshake timed out");
                close_host_conn(&core, &conn, 3, "handshake timeout");
                return;
            }
        };

    if hdr.channel != ChannelId::SessionControl {
        let _ = core.storage.append_security_audit(
            "unauthorized_channel_attempt",
            &remote_id,
            &format!("opened {:?} before authentication", hdr.channel),
        );
        close_host_conn(&core, &conn, 4, "SessionControl required first");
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
            close_host_conn(&core, &conn, 5, "client hello required");
            return;
        }
        Err(_) => {
            close_host_conn(&core, &conn, 5, "client hello timeout");
            return;
        }
    };

    let Ok(client_hello) = hello_frame.decode_proto::<pb::ClientHello>() else {
        close_host_conn(&core, &conn, 5, "invalid client hello");
        return;
    };
    if client_hello.protocol_version != PROTOCOL_VERSION as u32
        || client_hello.client_endpoint_id.is_empty()
        || client_hello.client_endpoint_id != remote_id
        || client_hello.device_name.len() > 256
        || client_hello.platform.len() > 64
        || client_hello.role.len() > 32
    {
        let _ = core.storage.append_security_audit(
            "identity_mismatch",
            &remote_id,
            "ClientHello endpoint_id mismatch, invalid bounds, or unsupported version",
        );
        close_host_conn(&core, &conn, 6, "identity mismatch");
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
        .is_some_and(PasswordGuard::is_valid_phc_hash);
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
        close_host_conn(&core, &conn, 7, "blocked");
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
            close_host_conn(&core, &conn, 8, "auth required");
            return;
        }
        Err(_) => {
            close_host_conn(&core, &conn, 8, "auth timeout");
            return;
        }
    };

    let Ok(mut auth_req) = auth_frame.decode_proto::<pb::AuthRequest>() else {
        close_host_conn(&core, &conn, 8, "invalid auth request");
        return;
    };

    // Strict length & boundary validation on every AuthRequest field before processing
    let malformed_auth = auth_req.auth_method.len() > 32
        || auth_req.invite_id.len() > 128
        || auth_req.invite_token.len() > 256
        || auth_req.password.len() > rd_security::password::MAX_PASSWORD_BYTES
        || auth_req.resume_token.len() > 256
        || auth_req.previous_session_id.len() > 128
        || auth_req.requested_preset.len() > 64;
    if malformed_auth {
        auth_req.password.zeroize();
        auth_req.invite_token.zeroize();
        auth_req.resume_token.zeroize();
        let retry_ms = core.rate_limiter.record_failure(&remote_id);
        let _ = core.storage.append_security_audit(
            "malformed_auth_request",
            &remote_id,
            "AuthRequest field exceeded security length boundary",
        );
        send_auth_error(
            &mut ctrl_send,
            auth_frame.request_id,
            0,
            "认证请求字段长度超出安全限制",
            retry_ms,
        )
        .await;
        close_host_conn(&core, &conn, 8, "auth field bounds exceeded");
        return;
    }

    if let Err(retry_ms) = core.rate_limiter.check_allowed(&remote_id) {
        auth_req.password.zeroize();
        auth_req.invite_token.zeroize();
        auth_req.resume_token.zeroize();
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
        close_host_conn(&core, &conn, 9, "rate limited");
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
    let granted_perms: SessionPermissions;
    let mut granted_via_unattended = false;
    let auth_method_norm = auth_req.auth_method.trim().to_ascii_lowercase();

    match auth_method_norm.as_str() {
        "invite" => {
            let redeem_res = core.invites.redeem_atomic(
                &auth_req.invite_id,
                &auth_req.invite_token,
                &remote_id,
            );
            auth_req.password.zeroize();
            auth_req.invite_token.zeroize();
            auth_req.resume_token.zeroize();
            if let Err(e) = redeem_res {
                let retry_ms = core.rate_limiter.record_failure(&remote_id);
                let _ = core.storage.append_security_audit(
                    "invite_rejected",
                    &remote_id,
                    &e.to_string(),
                );
                send_auth_error(&mut ctrl_send, auth_frame.request_id, 0, e.to_string(), retry_ms)
                    .await;
                close_host_conn(&core, &conn, 10, "invite rejected");
                return;
            }
            core.rate_limiter.record_success(&remote_id);
            let mut clamped = requested_perms.clamp_to(&host_policy_max);
            clamped.unattended = false;
            granted_perms = clamped;
        }
        "password" => {
            let stored_hash = core.local_password_hash.read().clone();
            let valid = verify_host_password_async(&auth_req.password, stored_hash).await;
            auth_req.password.zeroize();
            auth_req.invite_token.zeroize();
            auth_req.resume_token.zeroize();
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
                close_host_conn(&core, &conn, 11, "bad password");
                return;
            }
            core.rate_limiter.record_success(&remote_id);

            // Security baseline: unattended auto-admission is ONLY allowed when `unattended_active`
            // (or explicit `require_connection_confirmation == false`). When unattended access is OFF
            // and confirmation is required, valid password authentication still requires host approval!
            let trusted_ok_for_unattended = !cfg_snap.security.unattended_require_trusted_device
                || existing_dev
                    .as_ref()
                    .is_some_and(|d| d.trust_level == TrustStatus::Trusted);
            if (unattended_active && trusted_ok_for_unattended)
                || !cfg_snap.security.require_connection_confirmation
            {
                let mut clamped = if let Some(dev) = existing_dev
                    .as_ref()
                    .filter(|d| d.trust_level == TrustStatus::Trusted)
                {
                    requested_perms
                        .clamp_to(&dev.permissions)
                        .clamp_to(&host_policy_max)
                } else {
                    requested_perms.clamp_to(&host_policy_max)
                };
                clamped.unattended = unattended_active && trusted_ok_for_unattended;
                granted_via_unattended = clamped.unattended;
                granted_perms = clamped;
            } else {
                let Some(approved) = await_interactive_approval(
                    &core,
                    &conn,
                    &mut ctrl_send,
                    auth_frame.request_id,
                    &remote_id,
                    &client_hello,
                    &auth_req.auth_method,
                    &auth_req.requested_preset,
                    requested_perms,
                    &host_policy_max,
                )
                .await
                else {
                    return;
                };
                granted_perms = approved;
            }
        }
        "unattended" => {
            if !unattended_active {
                auth_req.password.zeroize();
                auth_req.invite_token.zeroize();
                auth_req.resume_token.zeroize();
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
                close_host_conn(&core, &conn, 11, "unattended disabled");
                return;
            }
            if cfg_snap.security.unattended_require_trusted_device
                && !existing_dev
                    .as_ref()
                    .is_some_and(|d| d.trust_level == TrustStatus::Trusted)
            {
                auth_req.password.zeroize();
                auth_req.invite_token.zeroize();
                auth_req.resume_token.zeroize();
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
                close_host_conn(&core, &conn, 11, "untrusted device");
                return;
            }
            let stored_hash = core.local_password_hash.read().clone();
            let valid = verify_host_password_async(&auth_req.password, stored_hash).await;
            auth_req.password.zeroize();
            auth_req.invite_token.zeroize();
            auth_req.resume_token.zeroize();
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
                close_host_conn(&core, &conn, 11, "bad unattended password");
                return;
            }
            core.rate_limiter.record_success(&remote_id);
            let mut clamped = if let Some(dev) = existing_dev
                .as_ref()
                .filter(|d| d.trust_level == TrustStatus::Trusted)
            {
                requested_perms
                    .clamp_to(&dev.permissions)
                    .clamp_to(&host_policy_max)
            } else {
                requested_perms.clamp_to(&host_policy_max)
            };
            clamped.unattended = true;
            granted_perms = clamped;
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
            let resume_res = core.resume_mgr.consume_and_rotate(
                &host_ep_id,
                &remote_id,
                &auth_req.previous_session_id,
                &auth_req.resume_token,
            );
            let prev_sid = auth_req.previous_session_id.clone();
            auth_req.password.zeroize();
            auth_req.invite_token.zeroize();
            auth_req.resume_token.zeroize();
            match resume_res {
                Ok((prev_perms, next_tok_unused, _)) => {
                    let mut unused = next_tok_unused;
                    unused.zeroize();
                    session_id = prev_sid;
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
                    close_host_conn(&core, &conn, 12, "resume rejected");
                    return;
                }
            }
        }
        "trusted" | "interactive" => {
            auth_req.password.zeroize();
            auth_req.invite_token.zeroize();
            auth_req.resume_token.zeroize();
            let is_trusted_method = auth_method_norm == "trusted";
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
                let mut clamped = requested_perms
                    .clamp_to(&dev.permissions)
                    .clamp_to(&host_policy_max);
                clamped.unattended = true;
                granted_perms = clamped;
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
                let Some(approved) = await_interactive_approval(
                    &core,
                    &conn,
                    &mut ctrl_send,
                    auth_frame.request_id,
                    &remote_id,
                    &client_hello,
                    &auth_req.auth_method,
                    &auth_req.requested_preset,
                    requested_perms,
                    &host_policy_max,
                )
                .await
                else {
                    return;
                };
                granted_perms = approved;
            }
        }
        other => {
            auth_req.password.zeroize();
            auth_req.invite_token.zeroize();
            auth_req.resume_token.zeroize();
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
            close_host_conn(&core, &conn, 14, "unknown auth");
            return;
        }
    }
    drop(auth_req);

    let session_epoch = core.alloc_epoch();
    let (resume_token, resume_expires_unix_ms) = if cfg_snap.network.reconnect_enabled {
        core.resume_mgr
            .issue(&host_ep_id, &remote_id, &session_id, granted_perms)
    } else {
        (String::new(), 0)
    };

    // Helper closure to preempt & cleanly release any existing/half-open session ONLY AFTER
    // the incoming connection has 100% passed cryptographic/policy authentication!
    preempt_existing_host_session(&core, &session_id, session_epoch, &remote_id).await;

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

    let mut auth_ok = pb::AuthResult {
        accepted: true,
        session_epoch,
        session_id: session_id.clone(),
        granted_permissions: Some(perms_to_proto(&granted_perms)),
        resume_token,
        resume_expires_unix_ms,
        reason: String::new(),
        retry_after_ms: 0,
    };
    let auth_ok_cf = ControlFrame::from_proto(
        MessageType::AuthResult,
        auth_frame.request_id,
        session_epoch,
        &auth_ok,
    );
    auth_ok.resume_token.zeroize();
    if let Ok(cf) = auth_ok_cf {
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
            close_host_conn(&core, &conn, 15, "missing session start");
            return;
        }
    };

    let (
        pref_disp_num,
        req_w_raw,
        req_h_raw,
        req_fps_raw,
        req_bitrate_kbps,
        has_explicit_req,
        req_audio_enabled,
    ) = if start_frame.message_type == MessageType::SessionStart {
        if let Ok(s) = start_frame.decode_proto::<pb::SessionStart>() {
            if !s.session_id.is_empty() && s.session_id != session_id {
                close_host_conn(&core, &conn, 15, "session_id mismatch");
                return;
            }
            let audio_req = s.audio_config.as_ref().is_none_or(|a| a.enabled);
            (
                s.preferred_display_numeric_id,
                s.requested_width,
                s.requested_height,
                if s.requested_fps > 0 {
                    s.requested_fps
                } else {
                    cfg_snap.video.fps
                },
                if s.requested_bitrate_kbps > 0 {
                    s.requested_bitrate_kbps
                } else {
                    cfg_snap.video.initial_bitrate_kbps
                },
                s.requested_fps > 0 || s.requested_bitrate_kbps > 0,
                audio_req,
            )
        } else {
            (
                active_display_num,
                0,
                0,
                cfg_snap.video.fps,
                cfg_snap.video.initial_bitrate_kbps,
                false,
                true,
            )
        }
    } else {
        if let Ok(mut r) = start_frame.decode_proto::<pb::SessionResume>() {
            r.resume_token.zeroize();
            if !r.session_id.is_empty() && r.session_id != session_id {
                close_host_conn(&core, &conn, 15, "resume session_id mismatch");
                return;
            }
        }
        (
            active_display_num,
            0,
            0,
            cfg_snap.video.fps,
            cfg_snap.video.initial_bitrate_kbps,
            false,
            true,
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
        selected_disp.width.clamp(320, 3840)
    };
    let req_h = if req_h_raw > 0 {
        req_h_raw.min(2160)
    } else {
        selected_disp.height.clamp(240, 2160)
    };
    let req_fps = req_fps_raw.clamp(MIN_VIDEO_FPS, MAX_VIDEO_FPS);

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
    let init_fps = req_fps
        .min(codec_cap_fps.max(MIN_VIDEO_FPS))
        .clamp(MIN_VIDEO_FPS, MAX_VIDEO_FPS);

    // Serialize authenticated session takeover / zombie preemption so old inputs & capture
    // are 100% released BEFORE the incoming session activates its capture & input pipeline.
    let takeover_guard = core.host_takeover_lock.lock().await;
    preempt_existing_host_session_locked(&core, &session_id, session_epoch, &remote_id).await;

    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<ControlFrame>(128);
    let input_reporter = InputFailureReporter::new(
        Arc::clone(&core),
        ctrl_tx.clone(),
        session_epoch,
    );
    let injector = (core.injector_factory.read())();
    let rep_for_disp = input_reporter.clone();
    let input_dispatcher = Arc::new(HostInputDispatcher::start(
        injector,
        DEFAULT_STUCK_INPUT_WATCHDOG_IDLE,
        Arc::new(move |action, err| rep_for_disp.report(action, err)),
    ));
    let perms_arc = Arc::new(RwLock::new(granted_perms));
    let audio_user_enabled = Arc::new(AtomicBool::new(req_audio_enabled));
    let topology_epoch = Arc::new(AtomicU32::new(1));
    input_dispatcher.set_topology_epoch(1);
    let displays_arc = Arc::new(RwLock::new(displays.clone()));
    let active_display_id_arc = Arc::new(AtomicU32::new(selected_disp.numeric_id));

    let path_watcher = core.network.watch_paths(&conn);
    let initial_ps = path_watcher.latest();
    let initial_path = initial_ps.active_path_kind;

    let abr = Arc::new(Mutex::new(AbrController::new(
        cfg_snap.video.clone(),
        init_w,
        init_h,
        init_fps,
        initial_path,
    )));
    let abr_init = if has_explicit_req {
        // Honor exact user-selected low-bandwidth or crisp-clarity bitrate without clamping up to 2 Mbps!
        let start_kbps = req_bitrate_kbps.clamp(MIN_VIDEO_BITRATE_KBPS, MAX_VIDEO_BITRATE_KBPS);
        let init_policy = if start_kbps <= 300 {
            DegradationPolicy::ControlFirst
        } else if start_kbps <= 600 {
            DegradationPolicy::LowBandwidth
        } else {
            cfg_snap.video.degradation_policy
        };
        abr.lock().apply_user_override_with_policy(
            init_w,
            init_h,
            init_fps,
            start_kbps,
            cfg_snap.video.adaptive_bitrate,
            init_policy,
            None,
            None,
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
        bitrate_kbps: abr_init.target_bitrate_kbps.max(MIN_VIDEO_BITRATE_KBPS),
        full_range: false,
        allow_hardware: true,
        topology_epoch: topology_epoch.load(Ordering::Relaxed),
        shared_topology_epoch: Some(Arc::clone(&topology_epoch)),
    }) {
        Ok(h) => Arc::new(h),
        Err(e) => {
            warn!(error = %e, "failed to start host capture/encode pipeline");
            drop(takeover_guard);
            input_dispatcher.shutdown_sync();
            close_host_conn(&core, &conn, 16, "capture init failed");
            return;
        }
    };
    let ack_gate = Arc::new(ConfigAckGate::new());
    cap_handle_box.set_config_ack_gate(Arc::clone(&ack_gate));
    let cap_shared: Arc<Mutex<Option<Arc<HostCaptureEncodeHandle>>>> =
        Arc::new(Mutex::new(Some(Arc::clone(&cap_handle_box))));

    let audio_sender: Arc<Mutex<Option<HostAudioSender>>> = Arc::new(Mutex::new(None));
    let audio_unavailable_reason: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(
        if granted_perms.receive_audio && core.headless_audio.load(Ordering::Relaxed) {
            Some("未开启".to_string())
        } else {
            None
        },
    ));
    let abr_applier = HostAbrApplier::new(
        Arc::clone(&core),
        Arc::clone(&cap_shared),
        Arc::clone(&audio_sender),
        Arc::clone(&audio_user_enabled),
        Arc::clone(&audio_unavailable_reason),
        Arc::clone(&perms_arc),
        ctrl_tx.clone(),
        session_epoch,
        abr_init.clone(),
    );

    // Audio pipeline (spawned asynchronously so WASAPI init never delays initial VideoConfig / IDR delivery)
    let audio_status = if granted_perms.receive_audio && !core.headless_audio.load(Ordering::Relaxed) {
        if !req_audio_enabled {
            "已手动关闭音频（省流）".to_string()
        } else {
            "音频初始化中...".to_string()
        }
    } else if !granted_perms.receive_audio {
        "未授权".to_string()
    } else {
        "未开启".to_string()
    };
    let audio_available = false;
    if granted_perms.receive_audio && !core.headless_audio.load(Ordering::Relaxed) {
        let aud_conn = conn.clone();
        let aud_slot = Arc::clone(&audio_sender);
        let aud_stop = Arc::clone(&stop);
        let aud_core = Arc::clone(&core);
        let aud_sid = session_id.clone();
        let aud_user_on = Arc::clone(&audio_user_enabled);
        let aud_unavail = Arc::clone(&audio_unavailable_reason);
        let aud_perms = Arc::clone(&perms_arc);
        let aud_applier = abr_applier.clone();
        let frame_dur_ms = cfg_snap.audio.frame_duration_ms;
        let init_aud_br = abr_init.audio_bitrate_kbps.clamp(12, 64);
        tokio::spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                HostAudioSender::start(aud_conn, session_epoch, init_aud_br, frame_dur_ms)
            })
            .await;
            match res {
                Ok(Ok((sender, _))) => {
                    if aud_stop.load(Ordering::Relaxed) {
                        sender.stop();
                        return;
                    }
                    let latest_dec = aud_applier.latest_decision();
                    let user_on = aud_user_on.load(Ordering::Relaxed);
                    let permitted = aud_perms.read().receive_audio;
                    sender.set_enabled(permitted && user_on);
                    sender.set_congestion_paused(latest_dec.audio_paused);
                    if !latest_dec.audio_paused && latest_dec.audio_bitrate_kbps > 0 {
                        sender.set_bitrate_kbps(latest_dec.audio_bitrate_kbps.clamp(12, 64));
                    }
                    *aud_unavail.lock() = None;
                    *aud_slot.lock() = Some(sender);
                    let mut snap = aud_core.snapshot.write();
                    if snap.session_id == aud_sid {
                        apply_host_audio_snapshot(
                            &mut snap,
                            permitted,
                            user_on,
                            latest_dec.audio_paused,
                            true,
                            latest_dec.audio_bitrate_kbps,
                            None,
                        );
                    }
                }
                Ok(Err(AudioAvailability::DisabledNoDatagram(msg)))
                | Ok(Err(AudioAvailability::DeviceUnavailable(msg))) => {
                    *aud_unavail.lock() = Some(msg.clone());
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

    let pending_outgoing_files = Arc::new(Mutex::new(HashMap::new()));
    let pending_incoming_files = Arc::new(Mutex::new(HashMap::new()));
    let active_incoming_plans = Arc::new(Mutex::new(HashMap::new()));

    let active_handle = Arc::new(ActiveHostHandle {
        session_id: session_id.clone(),
        peer_id: remote_id.clone(),
        session_epoch,
        permissions: Arc::clone(&perms_arc),
        input_dispatcher: Arc::clone(&input_dispatcher),
        capture_handle: Arc::clone(&cap_shared),
        audio_sender: Arc::clone(&audio_sender),
        audio_user_enabled: Arc::clone(&audio_user_enabled),
        audio_unavailable_reason: Arc::clone(&audio_unavailable_reason),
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
    drop(takeover_guard);

    let last_peer_activity_ms = Arc::new(AtomicU64::new(unix_ms()));

    // Apply initial ABR decision immediately to file_limiter, snapshot, telemetry & Controller QosStatus
    abr_applier.apply(&abr_init, initial_ps.selected_rtt_ms.unwrap_or(15.0), false);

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

    // Video TX task (Channel 0 VideoConfig + ConfigAckGate + Channel 3 tracked hybrid TX)
    let video_tx_stop2 = Arc::clone(&stop);
    let video_tx_conn2 = conn.clone();
    let video_tx_ctrl2 = ctrl_tx.clone();
    let video_tx_gate2 = Arc::clone(&ack_gate);
    let video_tx_core2 = Arc::clone(&core);
    let video_tx_abr2 = Arc::clone(&abr);
    let video_tx_applier2 = abr_applier.clone();
    let video_tx_path_rx = path_watcher.receiver();
    let cap_arc_opt = Some(cap_handle_box);
    let video_tx_task = tokio::spawn(async move {
        let Some(cap) = cap_arc_opt else {
            return;
        };
        let limiter = Arc::new(Semaphore::new(6));
        let tracker = cap.short_stream_tracker();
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
                match send_encoded_frame_hybrid_tracked(
                    &video_tx_conn2,
                    session_epoch,
                    &frame,
                    &limiter,
                    &tracker,
                    cap.tx_options(),
                    &mut tx_stats,
                    Some(&video_tx_gate2),
                )
                .await
                {
                    Ok(outcome) => {
                        cap.on_tx_outcome(outcome);
                        if outcome == VideoTxOutcome::DroppedRefChain {
                            warn!(
                                frame_id = frame.frame_id,
                                is_keyframe = frame.is_keyframe,
                                "video frame dropped on TX; entering drop_pframes_until_idr recovery"
                            );
                        }
                    }
                    Err(err) => {
                        cap.notify_tx_ref_chain_broken();
                        warn!(
                            error = %err,
                            frame_id = frame.frame_id,
                            is_keyframe = frame.is_keyframe,
                            bytes = frame.data.len(),
                            "host video frame send failed"
                        );
                        if frame.is_keyframe {
                            if let Some(dec) = video_tx_abr2.lock().on_idr_send_failure(Instant::now()) {
                                let rtt = video_tx_path_rx
                                    .borrow()
                                    .selected_rtt_ms
                                    .unwrap_or(50.0);
                                video_tx_applier2.apply(&dec, rtt, false);
                                warn!(
                                    target_w = dec.target_width,
                                    target_h = dec.target_height,
                                    target_fps = dec.target_fps,
                                    target_bitrate_kbps = dec.target_bitrate_kbps,
                                    "IDR delivery failed; ABR stepped down video profile"
                                );
                                last_idr_retry_at = Instant::now();
                            } else if last_idr_retry_at.elapsed() >= Duration::from_millis(1200) {
                                last_idr_retry_at = Instant::now();
                                cap.request_keyframe();
                            }
                        }
                    }
                }

                let hstats = cap.stats();
                let queue_age_ms = cap.send_queue_age_ms();
                video_tx_core2.telemetry.record_encode_ms(frame.encode_us as f32 / 1000.0);
                video_tx_core2.telemetry.update_with(|s| {
                    s.capture_fps = hstats.encode_fps;
                    s.encode_fps = hstats.encode_fps;
                    s.codec_name = hstats.codec;
                    s.hardware_accelerated = hstats.hardware_encoding;
                    s.width = frame.width;
                    s.height = frame.height;
                    s.bitrate_kbps = hstats.bitrate_kbps;
                    s.send_queue_age_ms = queue_age_ms;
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
    let clipboard_mgr = Arc::new(ClipboardSyncManager::default());
    clipboard_mgr.seed_initial_sequence();

    // Channel 0 Control Reader Task
    let ctrl_read_stop = Arc::clone(&stop);
    let ctrl_read_core = Arc::clone(&core);
    let ctrl_read_perms = Arc::clone(&perms_arc);
    let ctrl_read_disp_in = Arc::clone(&input_dispatcher);
    let ctrl_read_guard = Arc::clone(&input_guard);
    let ctrl_read_gate = Arc::clone(&ack_gate);
    let ctrl_read_cap = Arc::clone(&cap_shared);
    let ctrl_read_abr = Arc::clone(&abr);
    let ctrl_read_applier = abr_applier.clone();
    let ctrl_read_audio = Arc::clone(&audio_sender);
    let ctrl_read_audio_user = Arc::clone(&audio_user_enabled);
    let ctrl_read_audio_unavail = Arc::clone(&audio_unavailable_reason);
    let ctrl_read_path_rx = path_watcher.receiver();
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
    let ctrl_read_activity = Arc::clone(&last_peer_activity_ms);

    let ctrl_read_task = tokio::spawn(async move {
        let mut last_pli_at = Instant::now() - Duration::from_secs(5);
        let mut last_acked_config_id = 0u32;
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
                    ctrl_read_stop.store(true, Ordering::Release);
                    break;
                }
            };
            ctrl_read_activity.store(unix_ms(), Ordering::Relaxed);

            let perms_now = *ctrl_read_perms.read();
            match cf.message_type {
                MessageType::VideoConfigAck => {
                    if let Ok(ack) = cf.decode_proto::<pb::VideoConfigAck>() {
                        ctrl_read_gate.on_ack(ack.config_id, ack.accepted);
                        if ack.accepted && ack.config_id != last_acked_config_id {
                            last_acked_config_id = ack.config_id;
                            last_pli_at = Instant::now();
                            if let Some(cap) = ctrl_read_cap.lock().as_ref() {
                                cap.request_keyframe();
                            }
                        }
                    }
                }
                MessageType::RequestKeyframe => {
                    if authorize_action(&perms_now, SecurityAction::ViewDesktop).is_err() {
                        continue;
                    }
                    // RTT-aware PLI cooldown on Host to prevent keyframe storm under packet loss
                    let rtt_ms = ctrl_read_path_rx
                        .borrow()
                        .selected_rtt_ms
                        .unwrap_or(50.0);
                    let cooldown =
                        Duration::from_millis((rtt_ms * 2.0).clamp(800.0, 3000.0) as u64);
                    if last_pli_at.elapsed() >= cooldown {
                        if let Some(cap) = ctrl_read_cap.lock().as_ref() {
                            if cap.request_keyframe_rate_limited(cooldown) {
                                last_pli_at = Instant::now();
                            }
                        }
                    }
                }
                MessageType::SetQuality => {
                    if authorize_action(&perms_now, SecurityAction::ViewDesktop).is_err() {
                        continue;
                    }
                    if let Ok(q) = cf.decode_proto::<pb::SetQuality>() {
                        let (disp_w, disp_h) = {
                            let active_num = ctrl_read_act_disp.load(Ordering::Relaxed);
                            let dlist = ctrl_read_disps.read();
                            dlist
                                .iter()
                                .find(|d| d.numeric_id == active_num)
                                .or_else(|| dlist.first())
                                .map(|d| (d.width.clamp(320, 3840), d.height.clamp(240, 2160)))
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
                            q.target_fps.clamp(MIN_VIDEO_FPS, MAX_VIDEO_FPS)
                        } else {
                            60
                        };
                        let br = if q.max_bitrate_kbps > 0 {
                            q.max_bitrate_kbps
                                .clamp(MIN_VIDEO_BITRATE_KBPS, MAX_VIDEO_BITRATE_KBPS)
                        } else {
                            12_000
                        };
                        let policy = if q.degradation_policy.trim().is_empty() {
                            if br <= 300 {
                                DegradationPolicy::ControlFirst
                            } else if br <= 600 {
                                DegradationPolicy::LowBandwidth
                            } else {
                                ctrl_read_core.config.read().video.degradation_policy
                            }
                        } else {
                            DegradationPolicy::from_str_opt(&q.degradation_policy)
                        };
                        let min_br = (q.min_bitrate_kbps > 0)
                            .then_some(q.min_bitrate_kbps.clamp(MIN_VIDEO_BITRATE_KBPS, br));
                        let min_fps = (q.min_fps > 0)
                            .then_some(q.min_fps.clamp(MIN_VIDEO_FPS, fps));

                        // Update ABR controller FIRST so subsequent ReceiverReport ticks never revert user settings!
                        let dec = ctrl_read_abr.lock().apply_user_override_with_policy(
                            w, h, fps, br, q.adaptive, policy, min_br, min_fps,
                        );
                        {
                            let mut snap = ctrl_read_core.snapshot.write();
                            snap.degradation_policy = policy.as_str().to_string();
                            snap.adaptive_bitrate = q.adaptive;
                        }
                        let rtt = ctrl_read_path_rx
                            .borrow()
                            .selected_rtt_ms
                            .unwrap_or(20.0);
                        ctrl_read_applier.apply(&dec, rtt, true);
                    }
                }
                MessageType::AudioControl => {
                    if authorize_action(&perms_now, SecurityAction::ReceiveAudio).is_err() {
                        let _ = ctrl_read_core.storage.append_security_audit(
                            "audio_control_rejected",
                            &ctrl_read_remote,
                            "peer sent AudioControl without receive_audio permission",
                        );
                        continue;
                    }
                    if let Ok(ac) = cf.decode_proto::<pb::AudioControl>() {
                        let desired_on = ac.enabled && !ac.muted;
                        ctrl_read_audio_user.store(desired_on, Ordering::Relaxed);
                        let latest_dec = ctrl_read_applier.latest_decision();
                        let abr_cap_kbps = latest_dec.audio_bitrate_kbps.clamp(12, 64);
                        let effective_audio_kbps = if latest_dec.audio_paused {
                            0
                        } else if ac.target_bitrate_kbps > 0 {
                            // Peer may request a lower bitrate, but can NEVER bypass ABR's ceiling or 12..=64 kbps.
                            ac.target_bitrate_kbps.clamp(12, abr_cap_kbps)
                        } else {
                            abr_cap_kbps
                        };
                        let has_sender = {
                            let g = ctrl_read_audio.lock();
                            if let Some(audio) = g.as_ref() {
                                audio.set_enabled(desired_on);
                                if !latest_dec.audio_paused && effective_audio_kbps > 0 {
                                    audio.set_bitrate_kbps(effective_audio_kbps);
                                }
                                true
                            } else {
                                false
                            }
                        };
                        let unavailable = ctrl_read_audio_unavail.lock().clone();
                        {
                            let mut snap = ctrl_read_core.snapshot.write();
                            apply_host_audio_snapshot(
                                &mut snap,
                                true,
                                desired_on,
                                latest_dec.audio_paused,
                                has_sender,
                                effective_audio_kbps,
                                unavailable.as_deref(),
                            );
                        }
                        let mut qos_dec = latest_dec;
                        if !qos_dec.audio_paused && effective_audio_kbps > 0 {
                            qos_dec.audio_bitrate_kbps = effective_audio_kbps;
                        }
                        ctrl_read_applier.emit_qos_status(&qos_dec, true);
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
                            ctrl_read_disp_in.set_topology_epoch(new_topo);
                            if let Some(cap) = ctrl_read_cap.lock().as_ref() {
                                cap.switch_display(disp.id.clone());
                            }
                            ctrl_read_disp_in.release_all_sync();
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
                MessageType::Pong => {
                    if let Ok(pong) = cf.decode_proto::<pb::Pong>() {
                        let now_us = rd_core::monotonic_us();
                        let rtt_ms = now_us.saturating_sub(pong.ping_timestamp_us) as f32 / 1000.0;
                        if rtt_ms.is_finite() && rtt_ms < 10_000.0 {
                            ctrl_read_core.telemetry.record_app_rtt_ms(rtt_ms);
                        }
                    }
                }
                MessageType::ReceiverReport => {
                    if authorize_action(&perms_now, SecurityAction::ViewDesktop).is_err() {
                        continue;
                    }
                    if let Ok(rep) = cf.decode_proto::<pb::ReceiverReport>() {
                        // Use selected-path windowed TX metrics on Host (downlink direction) rather than Controller uplink loss!
                        let net_snap = ctrl_read_path_rx.borrow().clone();
                        let raw_frame_loss = if rep.window_frames_received > 0
                            || rep.window_frames_dropped > 0
                        {
                            rep.window_frame_loss_rate
                        } else {
                            rep.frame_loss_rate
                        };
                        let win_frame_loss = sanitize_f64_to_f32(raw_frame_loss, 0.0, 1.0, 0.0);
                        let render_fps = sanitize_f64_to_f32(rep.render_fps, 0.0, 480.0, 0.0);
                        let decode_ms = sanitize_f64_to_f32(rep.decode_time_ms, 0.0, 10_000.0, 0.0);
                        let goodput_kbps =
                            sanitize_f64_to_f32(rep.goodput_kbps, 0.0, 1_000_000.0, 0.0);
                        let jitter_ms = sanitize_f64_to_f32(rep.jitter_ms, 0.0, 10_000.0, 0.0);
                        let decode_queue_depth = rep.decode_queue_depth.min(256);
                        let stalled_ms = rep.stalled_ms.min(600_000);
                        let send_queue_age_ms = ctrl_read_cap
                            .lock()
                            .as_ref()
                            .map(|c| c.send_queue_age_ms())
                            .filter(|v| v.is_finite())
                            .map(|v| v.clamp(0.0, 60_000.0))
                            .unwrap_or(0.0);
                        let win_pkt_loss = if net_snap.window_packet_loss_rate.is_finite() {
                            net_snap.window_packet_loss_rate.clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        ctrl_read_core.telemetry.update_with(|s| {
                            s.render_fps = render_fps;
                            s.decode_ms = Some(decode_ms);
                            s.decode_queue_depth = decode_queue_depth;
                            s.frame_loss_rate = win_frame_loss;
                            s.packet_loss_rate = win_pkt_loss;
                            s.send_queue_age_ms = send_queue_age_ms;
                            s.cwnd_bytes = net_snap.cwnd_bytes;
                            s.bandwidth_estimate_kbps = net_snap.bandwidth_estimate_kbps;
                        });
                        let snap_now = ctrl_read_core.telemetry.snapshot();
                        let net_rtt = net_snap
                            .selected_rtt_ms
                            .filter(|v| v.is_finite())
                            .map(|v| v.clamp(0.0, 60_000.0))
                            .unwrap_or(10.0);
                        let rtt_baseline = snap_now
                            .rtt_baseline_ms
                            .filter(|v| v.is_finite())
                            .map(|v| v.clamp(0.0, 60_000.0))
                            .unwrap_or(net_rtt);
                        let encode_ms = snap_now
                            .encode_ms
                            .filter(|v| v.is_finite())
                            .map(|v| v.clamp(0.0, 10_000.0))
                            .unwrap_or(2.0);
                        let obs = QosObservation {
                            rtt_ms: net_rtt,
                            rtt_baseline_ms: rtt_baseline,
                            packet_loss_rate: win_pkt_loss,
                            frame_loss_rate: win_frame_loss,
                            goodput_kbps,
                            send_queue_age_ms,
                            decode_queue_depth,
                            render_fps,
                            path_kind: net_snap.active_path_kind,
                            encode_ms,
                            decode_ms,
                            bandwidth_estimate_kbps: net_snap
                                .bandwidth_estimate_kbps
                                .map(|v| v as f32),
                            congestion_events_delta: net_snap.congestion_events_delta,
                            waiting_for_idr: rep.waiting_for_idr,
                            stalled_ms,
                            jitter_ms,
                        };
                        if let Some(dec) = ctrl_read_abr.lock().evaluate_at(&obs, Instant::now()) {
                            ctrl_read_applier.apply(&dec, net_rtt, false);
                        } else if let Some(cap) = ctrl_read_cap.lock().as_ref() {
                            // Keep pipeline RTT & TX options fresh even when ABR holds the current tier
                            let cur_dec = ctrl_read_applier.latest_decision();
                            cap.set_network_feedback(
                                net_rtt,
                                cur_dec.target_bitrate_kbps,
                                cur_dec.max_datagram_frags_per_pframe,
                                cur_dec.disable_still_refine,
                            );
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
                    ctrl_read_disp_in.release_all_sync();
                    ctrl_read_stop.store(true, Ordering::Relaxed);
                    break;
                }
                _ => {}
            }
        }
    });

    // Uni stream accept loop (Channel 1 KeyboardButton / Channel 2 PointerMotion / Channel 5 Clipboard / Channel 6 FileTransfer)
    let uni_stop = Arc::clone(&stop);
    let uni_conn = conn.clone();
    let uni_perms = Arc::clone(&perms_arc);
    let uni_disp_in = Arc::clone(&input_dispatcher);
    let uni_guard = Arc::clone(&input_guard);
    let uni_disps = Arc::clone(&displays_arc);
    let uni_core = Arc::clone(&core);
    let uni_clip = Arc::clone(&clipboard_mgr);
    let uni_plans = Arc::clone(&active_incoming_plans);
    let uni_remote = remote_id.clone();
    let uni_activity = Arc::clone(&last_peer_activity_ms);

    let uni_task = tokio::spawn(async move {
        let mut uni_children = tokio::task::JoinSet::new();
        while !uni_stop.load(Ordering::Relaxed) {
            while uni_children.try_join_next().is_some() {}
            let (uhdr, recv) = match uni_conn.accept_uni_with_header().await {
                Ok(v) => v,
                Err(_) => break,
            };
            if uhdr.session_epoch != session_epoch {
                continue;
            }
            uni_activity.store(unix_ms(), Ordering::Relaxed);
            match uhdr.channel {
                ChannelId::KeyboardButton | ChannelId::PointerMotion => {
                    let is_keyboard_channel = uhdr.channel == ChannelId::KeyboardButton;
                    let perms_c = Arc::clone(&uni_perms);
                    let disp_in_c = Arc::clone(&uni_disp_in);
                    let guard_c = Arc::clone(&uni_guard);
                    let disps_c = Arc::clone(&uni_disps);
                    let core_c = Arc::clone(&uni_core);
                    let stop_c = Arc::clone(&uni_stop);
                    let act_c = Arc::clone(&uni_activity);
                    uni_children.spawn(async move {
                        handle_input_stream(
                            recv,
                            session_epoch,
                            is_keyboard_channel,
                            stop_c,
                            perms_c,
                            disp_in_c,
                            guard_c,
                            disps_c,
                            core_c,
                            act_c,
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
                    uni_children.spawn(async move {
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
                    uni_children.spawn(async move {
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
    let dg_disp_in = Arc::clone(&input_dispatcher);
    let dg_guard = Arc::clone(&input_guard);
    let dg_disps = Arc::clone(&displays_arc);
    let dg_core = Arc::clone(&core);
    let dg_activity = Arc::clone(&last_peer_activity_ms);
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
            dg_activity.store(unix_ms(), Ordering::Relaxed);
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
            if !pkt.x_norm.is_finite() || !pkt.y_norm.is_finite() {
                continue;
            }
            if let Some(disp) = disp_opt {
                dg_core.file_limiter.notify_realtime_activity();
                dg_disp_in.enqueue_mouse_abs(
                    disp,
                    pkt.x_norm.clamp(0.0, 1.0),
                    pkt.y_norm.clamp(0.0, 1.0),
                );
            }
        }
    });

    // Bidirectional Heartbeat Watchdog + Metrics & Path Watcher loop
    let poll_stop = Arc::clone(&stop);
    let poll_core = Arc::clone(&core);
    let poll_conn = conn.clone();
    let poll_ctrl_tx = ctrl_tx.clone();
    let poll_input_disp = Arc::clone(&input_dispatcher);
    let poll_activity = Arc::clone(&last_peer_activity_ms);
    let poll_sid = session_id.clone();
    let poll_remote_id = remote_id.clone();
    let poll_abr = Arc::clone(&abr);
    let poll_applier = abr_applier.clone();
    let poll_cap = Arc::clone(&cap_shared);
    let poll_watcher = path_watcher;
    let poll_task = tokio::spawn(async move {
        let mut last_path = initial_path;
        let mut last_ping_at = Instant::now();
        let mut host_ping_seq = 0u64;
        while !poll_stop.load(Ordering::Relaxed) {
            let hb_cfg_ms = poll_core
                .config
                .read()
                .network
                .quic
                .heartbeat_interval_ms
                .clamp(250, 5_000);
            let step_ms = (hb_cfg_ms / 3).clamp(100, 300);
            tokio::time::sleep(Duration::from_millis(step_ms)).await;
            if poll_stop.load(Ordering::Relaxed) {
                break;
            }

            // Bidirectional active Ping from Host -> Controller to probe half-open/dead links quickly
            let ping_interval = Duration::from_millis(hb_cfg_ms.min(2_000));
            if last_ping_at.elapsed() >= ping_interval {
                last_ping_at = Instant::now();
                host_ping_seq += 1;
                if let Ok(cf) = ControlFrame::from_proto(
                    MessageType::Ping,
                    host_ping_seq,
                    session_epoch,
                    &pb::Ping {
                        timestamp_us: rd_core::monotonic_us(),
                        sequence: host_ping_seq,
                    },
                ) {
                    let _ = poll_ctrl_tx.try_send(cf);
                }
            }

            // Zombie session watchdog: immediately release held inputs & reap session on heartbeat timeout
            let watchdog_timeout_ms = (hb_cfg_ms * 3).clamp(900, 10_000);
            let idle_ms = unix_ms().saturating_sub(poll_activity.load(Ordering::Relaxed));
            let quic_closed = poll_conn.raw().close_reason().is_some();
            if quic_closed || idle_ms > watchdog_timeout_ms {
                poll_input_disp.release_all_sync();
                if !quic_closed {
                    warn!(
                        session_id = %poll_sid,
                        remote = %poll_remote_id,
                        idle_ms,
                        watchdog_timeout_ms,
                        "host heartbeat watchdog reaped dead/zombie session and released all inputs"
                    );
                    let _ = poll_core.storage.append_security_audit(
                        "zombie_session_reaped",
                        &poll_remote_id,
                        &format!(
                            "session={poll_sid},epoch={session_epoch},idle_ms={idle_ms},timeout_ms={watchdog_timeout_ms}"
                        ),
                    );
                }
                poll_stop.store(true, Ordering::Release);
                close_host_conn(&poll_core, &poll_conn, 29, "host heartbeat watchdog timeout");
                break;
            }
            let ps = poll_watcher.latest();
            let queue_age_ms = poll_cap
                .lock()
                .as_ref()
                .map(|c| c.send_queue_age_ms())
                .unwrap_or(0.0);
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
                s.cwnd_bytes = ps.cwnd_bytes;
                s.bandwidth_estimate_kbps = ps.bandwidth_estimate_kbps;
                s.packet_loss_rate = ps.window_packet_loss_rate;
                s.send_queue_age_ms = queue_age_ms;
            });
            if ps.active_path_kind != last_path {
                last_path = ps.active_path_kind;
                if let Some(dec) = poll_abr
                    .lock()
                    .on_path_changed_at(ps.active_path_kind, Instant::now())
                {
                    poll_applier.apply(&dec, ps.selected_rtt_ms.unwrap_or(50.0), false);
                }
                poll_core.emit(SessionEvent::PathUpdated(ps));
            }
        }
    });

    // Dedicated Asynchronous Host Clipboard Sync Task (isolated from path/ABR watcher & paced!)
    let clip_stop = Arc::clone(&stop);
    let clip_core = Arc::clone(&core);
    let clip_conn = conn.clone();
    let clip_perms = Arc::clone(&perms_arc);
    let clip_mgr_tx = Arc::clone(&clipboard_mgr);
    let clip_ctrl_tx = ctrl_tx.clone();
    let clip_applier = abr_applier.clone();
    let clip_task = tokio::spawn(async move {
        let mut last_skip_notice = Instant::now() - Duration::from_secs(30);
        while !clip_stop.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(450)).await;
            if clip_stop.load(Ordering::Relaxed) {
                break;
            }
            let perms_now = *clip_perms.read();
            let max_b = clip_core
                .config
                .read()
                .clipboard
                .max_text_bytes
                .min(MAX_CLIPBOARD_BYTES);
            if let Ok(Some(ch)) = clip_mgr_tx.poll_local_change(&perms_now, max_b) {
                let latest_dec = clip_applier.latest_decision();
                let est_bw = clip_core
                    .telemetry
                    .snapshot()
                    .bandwidth_estimate_kbps
                    .unwrap_or(latest_dec.target_bitrate_kbps.max(300));
                let policy = ClipboardTransferPolicy::for_bandwidth_kbps(
                    est_bw,
                    max_b,
                    latest_dec.degraded || latest_dec.clipboard_throttled,
                );
                match build_clipboard_update_frame(session_epoch, &ch, &policy) {
                    Ok(cf) => {
                        if clip_ctrl_tx.send(cf).await.is_ok() {
                            let _ = send_clipboard_stream_paced(
                                &clip_conn,
                                session_epoch,
                                &ch,
                                &policy,
                                &clip_stop,
                            )
                            .await;
                        }
                    }
                    Err(e) => {
                        if last_skip_notice.elapsed() >= Duration::from_secs(10) {
                            last_skip_notice = Instant::now();
                            clip_core.emit(SessionEvent::Notice {
                                level: "warn".into(),
                                message: e.to_string(),
                            });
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
        _ = conn.closed() => {}
    }

    let path_snap = core.network.get_metrics(&conn);
    stop.store(true, Ordering::Release);
    input_dispatcher.release_all_sync();
    // Close QUIC connection and remove it from `NetworkEngine::state.connections` immediately so
    // any child stream readers exit right away instead of hanging until QUIC idle timeout.
    core.network.disconnect(&conn, "session closed");
    input_dispatcher.shutdown_sync();
    ctrl_read_task.abort();
    video_tx_task.abort();
    uni_task.abort();
    dg_task.abort();
    poll_task.abort();
    clip_task.abort();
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
    is_keyboard_channel: bool,
    stop: Arc<AtomicBool>,
    perms: Arc<RwLock<SessionPermissions>>,
    dispatcher: Arc<HostInputDispatcher>,
    guard: Arc<Mutex<InputOrderGuard>>,
    displays: Arc<RwLock<Vec<DisplayInfo>>>,
    core: Arc<SharedNodeCore>,
    last_peer_activity_ms: Arc<AtomicU64>,
) {
    let mut last_guard_warn = Instant::now() - Duration::from_secs(10);
    while !stop.load(Ordering::Relaxed) {
        let cf = match read_control_frame(&mut recv, |_, mt, _, ep| {
            if ep != session_epoch {
                return Err(RdError::Protocol("输入流会话代数不匹配".into()));
            }
            if is_keyboard_channel {
                if mt != MessageType::InputEvent && mt != MessageType::InputReset {
                    return Err(RdError::Protocol("输入流仅允许 InputEvent/InputReset".into()));
                }
            } else if mt != MessageType::InputEvent {
                return Err(RdError::Protocol(
                    "PointerMotion 输入流仅允许 InputEvent".into(),
                ));
            }
            Ok(())
        })
        .await
        {
            Ok(f) => f,
            Err(_) => break,
        };
        last_peer_activity_ms.store(unix_ms(), Ordering::Relaxed);

        if cf.message_type == MessageType::InputReset {
            if is_keyboard_channel {
                dispatcher.release_all_sync();
            }
            continue;
        }
        let Ok(ev) = cf.decode_proto::<pb::InputEvent>() else {
            continue;
        };
        let p = *perms.read();
        let Some(kind) = ev.kind else {
            continue;
        };

        // Channel 2 (`PointerMotion`) is strictly restricted to pointer motion/wheel events;
        // discrete keyboard/click/shortcut events are only accepted on Channel 1 (`KeyboardButton`).
        if !is_keyboard_channel
            && !matches!(
                kind,
                pb::input_event::Kind::MouseAbs(_)
                    | pb::input_event::Kind::MouseRel(_)
                    | pb::input_event::Kind::MouseWheel(_)
            )
        {
            if last_guard_warn.elapsed() >= Duration::from_secs(5) {
                last_guard_warn = Instant::now();
                warn!("host dropped non-motion input event received on PointerMotion channel");
            }
            continue;
        }

        match kind {
            pb::input_event::Kind::Key(k) => {
                if k.scancode > u16::MAX as u32 {
                    continue;
                }
                if authorize_action(&p, SecurityAction::ControlKeyboard).is_ok() {
                    core.file_limiter.notify_realtime_activity();
                    dispatcher.enqueue_key(k.scancode as u16, k.extended, k.pressed);
                } else if last_guard_warn.elapsed() >= Duration::from_secs(5) {
                    last_guard_warn = Instant::now();
                    warn!("host dropped key_event: control_keyboard permission is false");
                }
            }
            pb::input_event::Kind::UnicodeText(t) => {
                if t.text.is_empty() || t.text.len() > 4096 {
                    continue;
                }
                if authorize_action(&p, SecurityAction::ControlKeyboard).is_ok() {
                    core.file_limiter.notify_realtime_activity();
                    dispatcher.enqueue_unicode_text(t.text);
                }
            }
            pb::input_event::Kind::SystemShortcut(s) => {
                if authorize_action(&p, SecurityAction::ControlKeyboard).is_ok() {
                    if let Some(sc) = SystemShortcut::from_u32(s.shortcut) {
                        core.file_limiter.notify_realtime_activity();
                        dispatcher.enqueue_shortcut(sc);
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
                    if !b.x_norm.is_finite() || !b.y_norm.is_finite() {
                        continue;
                    }
                    Some((b.x_norm.clamp(0.0, 1.0), b.y_norm.clamp(0.0, 1.0)))
                } else {
                    None
                };
                core.file_limiter.notify_realtime_activity();
                dispatcher.enqueue_mouse_button(disp_opt, coords, btn, b.pressed);
            }
            pb::input_event::Kind::MouseAbs(m) => {
                if !m.x_norm.is_finite() || !m.y_norm.is_finite() {
                    continue;
                }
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
                    core.file_limiter.notify_realtime_activity();
                    dispatcher.enqueue_mouse_abs(
                        disp,
                        m.x_norm.clamp(0.0, 1.0),
                        m.y_norm.clamp(0.0, 1.0),
                    );
                }
            }
            pb::input_event::Kind::MouseRel(m) => {
                if authorize_action(&p, SecurityAction::ControlMouse).is_ok() {
                    core.file_limiter.notify_realtime_activity();
                    dispatcher.enqueue_mouse_rel(m.dx, m.dy);
                }
            }
            pb::input_event::Kind::MouseWheel(w) => {
                if authorize_action(&p, SecurityAction::ControlMouse).is_ok() {
                    core.file_limiter.notify_realtime_activity();
                    dispatcher.enqueue_mouse_wheel(
                        w.dx.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                        w.dy.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                    );
                }
            }
        }
    }

    // Safety net: if the primary reliable KeyboardButton stream breaks or resets, immediately
    // release all held remote keys/buttons so nothing can remain stuck while reconnecting.
    if is_keyboard_channel {
        dispatcher.release_all_sync();
    }
}
