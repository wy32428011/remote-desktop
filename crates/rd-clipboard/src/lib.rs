use parking_lot::Mutex;
use rd_core::{RdError, Result, SessionPermissions};
use rd_network::connection::PeerConnection;
use rd_platform_windows::clipboard::{
    clipboard_sequence_number, read_clipboard_text, write_clipboard_text,
};
use rd_protocol::{
    pb, read_clipboard_stream, ChannelId, ControlFrame, MessageType, MAX_CLIPBOARD_BYTES,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Notify;

pub const CLIPBOARD_FAST_PASS_BYTES: usize = 8 * 1024;
pub const CLIPBOARD_CHUNK_LOW_BW: usize = 4 * 1024;
pub const CLIPBOARD_CHUNK_MID_BW: usize = 16 * 1024;
pub const CLIPBOARD_CHUNK_HIGH_BW: usize = 32 * 1024;

/// Bandwidth-aware policy governing clipboard sync payload ceilings, chunking, and pacing.
/// Designed so small text copies (<= `fast_pass_bytes`) remain snappy while large text payloads
/// (up to 1 MiB) never starve remote input or video on 100 kbps–1 Mbps links.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipboardTransferPolicy {
    /// Maximum allowed UTF-8 payload bytes under current link conditions (`0` = disabled/paused).
    pub max_bytes: usize,
    /// Target throughput budget in kbps (`u32::MAX` = unlimited, `0` = defer large payloads).
    pub budget_kbps: u32,
    /// Payloads `<= fast_pass_bytes` skip inter-chunk pacing sleeps when `max_bytes` allows them.
    pub fast_pass_bytes: usize,
    /// Single-write chunk size when writing to Channel 5.
    pub chunk_bytes: usize,
    /// Upper bound on total write time before aborting a stalled clipboard stream.
    pub write_timeout: Duration,
}

impl ClipboardTransferPolicy {
    pub fn unlimited(max_bytes: usize) -> Self {
        let cap = max_bytes.min(MAX_CLIPBOARD_BYTES);
        Self {
            max_bytes: cap,
            budget_kbps: u32::MAX,
            fast_pass_bytes: cap,
            chunk_bytes: CLIPBOARD_CHUNK_HIGH_BW,
            write_timeout: Duration::from_secs(15),
        }
    }

    /// Pauses clipboard synchronization completely (e.g. severe congestion or explicit throttle).
    pub fn paused() -> Self {
        Self {
            max_bytes: 0,
            budget_kbps: 0,
            fast_pass_bytes: 0,
            chunk_bytes: CLIPBOARD_CHUNK_LOW_BW,
            write_timeout: Duration::from_secs(5),
        }
    }

    /// Derives a safe payload cap and pacing rate from estimated link bandwidth (`link_kbps`)
    /// and congestion state.
    pub fn for_bandwidth_kbps(
        link_kbps: u32,
        configured_max_bytes: usize,
        congested: bool,
    ) -> Self {
        let configured = configured_max_bytes.min(MAX_CLIPBOARD_BYTES);
        if congested && link_kbps <= 200 {
            // Ultra-low congested link: allow tiny commands/passwords (<= 16 KiB), block big blobs
            Self {
                max_bytes: configured.min(16 * 1024),
                budget_kbps: 24,
                fast_pass_bytes: 2 * 1024,
                chunk_bytes: CLIPBOARD_CHUNK_LOW_BW,
                write_timeout: Duration::from_secs(10),
            }
        } else if link_kbps <= 350 {
            Self {
                max_bytes: configured.min(32 * 1024),
                budget_kbps: (link_kbps / 4).max(24),
                fast_pass_bytes: 4 * 1024,
                chunk_bytes: CLIPBOARD_CHUNK_LOW_BW,
                write_timeout: Duration::from_secs(12),
            }
        } else if link_kbps <= 1_000 {
            Self {
                max_bytes: configured.min(128 * 1024),
                budget_kbps: (link_kbps / 4).max(64),
                fast_pass_bytes: CLIPBOARD_FAST_PASS_BYTES,
                chunk_bytes: CLIPBOARD_CHUNK_LOW_BW,
                write_timeout: Duration::from_secs(15),
            }
        } else if congested {
            Self {
                max_bytes: configured.min(256 * 1024),
                budget_kbps: (link_kbps / 5).max(128),
                fast_pass_bytes: CLIPBOARD_FAST_PASS_BYTES,
                chunk_bytes: CLIPBOARD_CHUNK_MID_BW,
                write_timeout: Duration::from_secs(15),
            }
        } else {
            Self {
                max_bytes: configured,
                budget_kbps: (link_kbps / 3).max(512),
                fast_pass_bytes: 16 * 1024,
                chunk_bytes: CLIPBOARD_CHUNK_MID_BW,
                write_timeout: Duration::from_secs(20),
            }
        }
    }

    pub fn effective_max_bytes(&self) -> usize {
        self.max_bytes.min(MAX_CLIPBOARD_BYTES)
    }

    pub fn check_payload_allowed(&self, byte_len: usize) -> Result<()> {
        let cap = self.effective_max_bytes();
        if cap == 0 {
            return Err(RdError::Clipboard("当前链路拥堵，剪贴板同步已暂缓".into()));
        }
        if byte_len > cap {
            return Err(RdError::Clipboard(format!(
                "剪贴板文本字节数 {byte_len} 超出当前带宽策略上限 {cap} 字节，已跳过以保障操控流畅"
            )));
        }
        if self.budget_kbps == 0 && byte_len > self.fast_pass_bytes {
            return Err(RdError::Clipboard(
                "当前带宽预算为 0，大剪贴板同步已暂缓以保障实时操控".into(),
            ));
        }
        Ok(())
    }
}

/// Truncates UTF-8 text cleanly at a character boundary so its byte length is `<= max_bytes`.
pub fn truncate_utf8_to_max_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Validates payload against `policy` and builds the Channel 0 `ClipboardUpdate` metadata frame.
pub fn build_clipboard_update_frame(
    session_epoch: u32,
    change: &LocalClipboardChange,
    policy: &ClipboardTransferPolicy,
) -> Result<ControlFrame> {
    policy.check_payload_allowed(change.utf8_bytes.len())?;
    let update = pb::ClipboardUpdate {
        transfer_id: change.transfer_id,
        mime: "text/plain; charset=utf-8".to_string(),
        byte_length: change.utf8_bytes.len() as u64,
        blake3_hash: change.blake3_hash.to_vec(),
    };
    ControlFrame::from_proto(
        MessageType::ClipboardUpdate,
        change.transfer_id,
        session_epoch,
        &update,
    )
}

/// Writes clipboard `transfer_id` + UTF-8 payload in paced chunks to an already-opened Channel 5 stream
/// (after `StreamHeader` has been written by `PeerConnection::open_channel_uni`).
pub async fn write_clipboard_payload_paced<W: AsyncWrite + Unpin>(
    writer: &mut W,
    transfer_id: u64,
    utf8_bytes: &[u8],
    policy: &ClipboardTransferPolicy,
    cancel: &AtomicBool,
) -> Result<()> {
    policy.check_payload_allowed(utf8_bytes.len())?;
    if cancel.load(Ordering::Relaxed) {
        return Err(RdError::Cancelled("剪贴板同步已取消".into()));
    }

    writer
        .write_all(&transfer_id.to_be_bytes())
        .await
        .map_err(|e| RdError::Network(format!("写入剪贴板 transfer_id 失败: {e}")))?;

    let chunk_size = policy.chunk_bytes.clamp(1024, 64 * 1024);
    let paced = utf8_bytes.len() > policy.fast_pass_bytes
        && policy.budget_kbps > 0
        && policy.budget_kbps < u32::MAX;
    let bps = if paced {
        ((policy.budget_kbps as u64) * 1000 / 8).max(1024)
    } else {
        u64::MAX
    };

    let mut offset = 0usize;
    let mut next_slot = Instant::now();
    while offset < utf8_bytes.len() {
        if cancel.load(Ordering::Relaxed) {
            return Err(RdError::Cancelled("剪贴板同步已取消".into()));
        }
        let end = (offset + chunk_size).min(utf8_bytes.len());
        let slice = &utf8_bytes[offset..end];

        if paced {
            let now = Instant::now();
            if next_slot > now {
                while next_slot > Instant::now() {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(RdError::Cancelled("剪贴板同步已取消".into()));
                    }
                    let rem = next_slot.saturating_duration_since(Instant::now());
                    tokio::time::sleep(rem.min(Duration::from_millis(35))).await;
                }
            }
            let delay_ns = (slice.len() as u128 * 1_000_000_000u128) / (bps as u128);
            let step = Duration::from_nanos(delay_ns.min(5_000_000_000) as u64);
            next_slot = Instant::now() + step;
        } else if offset > 0 {
            tokio::task::yield_now().await;
        }

        writer
            .write_all(slice)
            .await
            .map_err(|e| RdError::Network(format!("写入剪贴板正文分块失败: {e}")))?;
        offset = end;
    }
    Ok(())
}

/// Opens a low-priority Channel 5 uni stream via `PeerConnection::open_channel_uni`
/// and sends the clipboard payload with chunked bandwidth pacing and a bounded write timeout.
pub async fn send_clipboard_stream_paced(
    conn: &PeerConnection,
    session_epoch: u32,
    change: &LocalClipboardChange,
    policy: &ClipboardTransferPolicy,
    cancel: &AtomicBool,
) -> Result<()> {
    policy.check_payload_allowed(change.utf8_bytes.len())?;
    let fut = async {
        let mut uni = conn
            .open_channel_uni(ChannelId::Clipboard, session_epoch)
            .await?;
        write_clipboard_payload_paced(
            &mut uni,
            change.transfer_id,
            &change.utf8_bytes,
            policy,
            cancel,
        )
        .await?;
        uni.finish()
            .map_err(|e| RdError::Network(format!("关闭剪贴板发送流失败: {e}")))?;
        Ok(())
    };
    if !policy.write_timeout.is_zero() {
        tokio::time::timeout(policy.write_timeout, fut)
            .await
            .map_err(|_| RdError::Timeout("剪贴板流写入超时，已主动中止以防阻塞链路".into()))?
    } else {
        fut.await
    }
}

pub trait ClipboardBackend: Send + Sync {
    fn sequence_number(&self) -> u32;
    fn read_text(&self, max_bytes: usize) -> Result<Option<String>>;
    fn write_text(&self, text: &str) -> Result<()>;
}

#[derive(Default)]
pub struct WindowsClipboardBackend;

impl ClipboardBackend for WindowsClipboardBackend {
    fn sequence_number(&self) -> u32 {
        clipboard_sequence_number()
    }

    fn read_text(&self, max_bytes: usize) -> Result<Option<String>> {
        read_clipboard_text(max_bytes)
    }

    fn write_text(&self, text: &str) -> Result<()> {
        write_clipboard_text(text)
    }
}

#[derive(Debug, Clone)]
pub struct LocalClipboardChange {
    pub transfer_id: u64,
    pub utf8_bytes: Vec<u8>,
    pub blake3_hash: [u8; 32],
}

#[derive(Debug, Clone)]
struct PendingRemoteClipboard {
    byte_length: usize,
    blake3_hash: [u8; 32],
}

/// Manages bidirectional UTF-8 clipboard synchronization with:
/// - Permission enforcement (`clipboard_read` / `clipboard_write`)
/// - 1 MiB payload cap (`MAX_CLIPBOARD_BYTES`)
/// - BLAKE3 echo suppression so remote writes are never echoed back
pub struct ClipboardSyncManager<B: ClipboardBackend = WindowsClipboardBackend> {
    backend: B,
    last_hash: Mutex<Option<[u8; 32]>>,
    last_seq: AtomicU32,
    next_transfer_id: AtomicU64,
    pending_offers: Mutex<HashMap<u64, PendingRemoteClipboard>>,
    offer_notify: Notify,
}

impl Default for ClipboardSyncManager<WindowsClipboardBackend> {
    fn default() -> Self {
        Self::new(WindowsClipboardBackend)
    }
}

impl<B: ClipboardBackend> ClipboardSyncManager<B> {
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            last_hash: Mutex::new(None),
            last_seq: AtomicU32::new(0),
            next_transfer_id: AtomicU64::new(1),
            pending_offers: Mutex::new(HashMap::new()),
            offer_notify: Notify::new(),
        }
    }

    /// Initializes local sequence watermark without broadcasting pre-existing clipboard contents.
    pub fn seed_initial_sequence(&self) {
        self.last_seq
            .store(self.backend.sequence_number(), Ordering::Relaxed);
    }

    /// Polls local clipboard for new UTF-8 text changes. Respects `clipboard_read` & echo suppression.
    pub fn poll_local_change(
        &self,
        perms: &SessionPermissions,
        max_bytes: usize,
    ) -> Result<Option<LocalClipboardChange>> {
        if !perms.clipboard_read {
            return Ok(None);
        }
        let seq = self.backend.sequence_number();
        if seq != 0 && seq == self.last_seq.load(Ordering::Relaxed) {
            return Ok(None);
        }
        self.last_seq.store(seq, Ordering::Relaxed);

        let limit = max_bytes.min(MAX_CLIPBOARD_BYTES);
        let Some(text) = self.backend.read_text(limit)? else {
            return Ok(None);
        };
        if text.is_empty() {
            return Ok(None);
        }
        if text.len() > limit {
            return Err(RdError::Clipboard(format!(
                "剪贴板文本超出 {} 字节上限",
                limit
            )));
        }

        let hash = *blake3::hash(text.as_bytes()).as_bytes();
        {
            let mut last = self.last_hash.lock();
            if last.as_ref() == Some(&hash) {
                return Ok(None);
            }
            *last = Some(hash);
        }

        let transfer_id = self.next_transfer_id.fetch_add(1, Ordering::Relaxed);
        Ok(Some(LocalClipboardChange {
            transfer_id,
            utf8_bytes: text.into_bytes(),
            blake3_hash: hash,
        }))
    }

    /// Registers incoming `ClipboardUpdate` control metadata after verifying `clipboard_write` and limits.
    pub fn register_remote_update(
        &self,
        update: &pb::ClipboardUpdate,
        perms: &SessionPermissions,
        max_bytes: usize,
    ) -> Result<()> {
        if !perms.clipboard_write {
            return Err(RdError::PermissionDenied("当前会话未授予剪贴板写入权限".into()));
        }
        let limit = max_bytes.min(MAX_CLIPBOARD_BYTES);
        if update.byte_length as usize > limit {
            return Err(RdError::Clipboard(format!(
                "对端剪贴板体积 {} 超过上限 {limit}",
                update.byte_length
            )));
        }
        if !update.mime.to_ascii_lowercase().starts_with("text/plain") {
            return Err(RdError::Clipboard(format!(
                "不支持的剪贴板 MIME 类型: {}",
                update.mime
            )));
        }
        if update.blake3_hash.len() != 32 {
            return Err(RdError::Clipboard("剪贴板 BLAKE3 摘要长度无效".into()));
        }

        let mut hash = [0u8; 32];
        hash.copy_from_slice(&update.blake3_hash);

        let mut offers = self.pending_offers.lock();
        if offers.len() >= 16 {
            if let Some(&oldest) = offers.keys().min() {
                offers.remove(&oldest);
            }
        }
        offers.insert(
            update.transfer_id,
            PendingRemoteClipboard {
                byte_length: update.byte_length as usize,
                blake3_hash: hash,
            },
        );
        drop(offers);
        self.offer_notify.notify_waiters();
        Ok(())
    }

    /// Reads the leading `transfer_id` from a channel 5 uni stream first so cross-stream
    /// reordering between Channel 0 (`ClipboardUpdate`) and Channel 5 never races.
    pub async fn apply_incoming_stream_dynamic<R: AsyncRead + Unpin>(
        &self,
        reader: &mut R,
        perms: &SessionPermissions,
        max_bytes: usize,
    ) -> Result<String> {
        if !perms.clipboard_write {
            return Err(RdError::PermissionDenied("当前会话未授予剪贴板写入权限".into()));
        }
        let mut id_buf = [0u8; 8];
        reader
            .read_exact(&mut id_buf)
            .await
            .map_err(|e| RdError::Clipboard(format!("读取剪贴板 transfer_id 失败: {e}")))?;
        let transfer_id = u64::from_be_bytes(id_buf);

        let deadline = Instant::now() + Duration::from_secs(5);
        let offer = loop {
            let notified = self.offer_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(found) = self.pending_offers.lock().remove(&transfer_id) {
                break found;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(RdError::Clipboard(format!(
                    "未声明的剪贴板传输 ID: {transfer_id}"
                )));
            }
            let _ = tokio::time::timeout(rem.min(Duration::from_millis(200)), notified).await;
        };

        if !perms.clipboard_write {
            return Err(RdError::PermissionDenied("当前会话未授予剪贴板写入权限".into()));
        }
        let limit = max_bytes.min(MAX_CLIPBOARD_BYTES);
        if offer.byte_length > limit {
            return Err(RdError::Clipboard(format!(
                "剪贴板声明字节数 {} 超出上限 {limit}",
                offer.byte_length
            )));
        }

        let mut body = vec![0u8; offer.byte_length];
        if offer.byte_length > 0 {
            reader
                .read_exact(&mut body)
                .await
                .map_err(|e| RdError::Clipboard(format!("读取剪贴板正文失败: {e}")))?;
        }
        let mut eof_probe = [0u8; 1];
        let extra = reader
            .read(&mut eof_probe)
            .await
            .map_err(|e| RdError::Clipboard(format!("校验剪贴板流 EOF 失败: {e}")))?;
        if extra != 0 {
            return Err(RdError::Clipboard("剪贴板流正文长度超出元数据声明".into()));
        }
        let text = String::from_utf8(body)
            .map_err(|e| RdError::Clipboard(format!("剪贴板流不是有效 UTF-8 文本: {e}")))?;
        let actual_hash = *blake3::hash(text.as_bytes()).as_bytes();
        if actual_hash != offer.blake3_hash {
            return Err(RdError::Clipboard("剪贴板内容 BLAKE3 校验失败".into()));
        }

        *self.last_hash.lock() = Some(actual_hash);
        self.backend.write_text(&text)?;
        self.last_seq
            .store(self.backend.sequence_number(), Ordering::Relaxed);
        Ok(text)
    }

    /// Reads exact clipboard body on channel 5 (after `accept_uni_with_header` consumed StreamHeader),
    /// validates BLAKE3, suppresses echo, and applies to OS clipboard.
    pub async fn apply_incoming_stream<R: AsyncRead + Unpin>(
        &self,
        transfer_id: u64,
        reader: &mut R,
        perms: &SessionPermissions,
        max_bytes: usize,
    ) -> Result<String> {
        if !perms.clipboard_write {
            return Err(RdError::PermissionDenied("当前会话未授予剪贴板写入权限".into()));
        }
        let offer = self
            .pending_offers
            .lock()
            .remove(&transfer_id)
            .ok_or_else(|| RdError::Clipboard(format!("未声明的剪贴板传输 ID: {transfer_id}")))?;

        let text =
            read_clipboard_stream(reader, transfer_id, offer.byte_length, max_bytes).await?;
        let actual_hash = *blake3::hash(text.as_bytes()).as_bytes();
        if actual_hash != offer.blake3_hash {
            return Err(RdError::Clipboard("剪贴板内容 BLAKE3 校验失败".into()));
        }

        // Update echo-suppression hash BEFORE writing to OS clipboard
        *self.last_hash.lock() = Some(actual_hash);
        self.backend.write_text(&text)?;
        self.last_seq
            .store(self.backend.sequence_number(), Ordering::Relaxed);
        Ok(text)
    }

    /// Sends control `ClipboardUpdate` on `control_send` and payload over Channel 5 uni stream
    /// opened via `PeerConnection::open_channel_uni` (inheriting low QUIC priority).
    pub async fn send_clipboard_sync<W: AsyncWrite + Unpin>(
        &self,
        conn: &PeerConnection,
        control_send: &mut W,
        session_epoch: u32,
        change: &LocalClipboardChange,
        max_bytes: usize,
    ) -> Result<()> {
        let policy = ClipboardTransferPolicy::unlimited(max_bytes);
        let cancel = AtomicBool::new(false);
        self.send_clipboard_sync_paced(conn, control_send, session_epoch, change, &policy, &cancel)
            .await
    }

    /// Bandwidth-aware version of `send_clipboard_sync`: checks policy BEFORE emitting the
    /// `ClipboardUpdate` control frame and streams Channel 5 body in paced chunks.
    pub async fn send_clipboard_sync_paced<W: AsyncWrite + Unpin>(
        &self,
        conn: &PeerConnection,
        control_send: &mut W,
        session_epoch: u32,
        change: &LocalClipboardChange,
        policy: &ClipboardTransferPolicy,
        cancel: &AtomicBool,
    ) -> Result<()> {
        let frame = build_clipboard_update_frame(session_epoch, change, policy)?;
        rd_network::stream::send_control(control_send, &frame).await?;
        send_clipboard_stream_paced(conn, session_epoch, change, policy, cancel).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rd_network::{EndpointConnectTarget, NetworkEngine};
    use rd_protocol::{read_control_frame, ChannelId};
    use std::sync::Arc;

    struct MemoryClipboard {
        text: Mutex<Option<String>>,
        seq: AtomicU32,
    }

    impl MemoryClipboard {
        fn new() -> Self {
            Self {
                text: Mutex::new(None),
                seq: AtomicU32::new(1),
            }
        }
        fn set_local(&self, s: &str) {
            *self.text.lock() = Some(s.to_string());
            self.seq.fetch_add(1, Ordering::Relaxed);
        }
    }

    impl ClipboardBackend for Arc<MemoryClipboard> {
        fn sequence_number(&self) -> u32 {
            self.seq.load(Ordering::Relaxed)
        }
        fn read_text(&self, max_bytes: usize) -> Result<Option<String>> {
            let guard = self.text.lock();
            if let Some(s) = &*guard {
                if s.len() > max_bytes {
                    return Err(RdError::Clipboard("exceeds max_bytes".into()));
                }
                return Ok(Some(s.clone()));
            }
            Ok(None)
        }
        fn write_text(&self, text: &str) -> Result<()> {
            *self.text.lock() = Some(text.to_string());
            self.seq.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    #[test]
    fn enforces_permissions_1mib_limit_and_echo_suppression() {
        let mem = Arc::new(MemoryClipboard::new());
        let mgr = ClipboardSyncManager::new(Arc::clone(&mem));
        let denied = SessionPermissions::default();
        mem.set_local("secret");
        assert!(mgr.poll_local_change(&denied, MAX_CLIPBOARD_BYTES).unwrap().is_none());

        let allowed = SessionPermissions {
            clipboard_read: true,
            clipboard_write: true,
            ..Default::default()
        };
        let big = "a".repeat(MAX_CLIPBOARD_BYTES + 10);
        mem.set_local(&big);
        assert!(mgr.poll_local_change(&allowed, MAX_CLIPBOARD_BYTES).is_err());

        mem.set_local("hello remote");
        let ch = mgr
            .poll_local_change(&allowed, MAX_CLIPBOARD_BYTES)
            .unwrap()
            .expect("first change should emit");
        assert_eq!(ch.utf8_bytes, b"hello remote");

        // Bump sequence with identical content -> suppressed via BLAKE3
        mem.set_local("hello remote");
        assert!(mgr
            .poll_local_change(&allowed, MAX_CLIPBOARD_BYTES)
            .unwrap()
            .is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn clipboard_roundtrip_over_iroh_channel_5() {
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

        let mem_a = Arc::new(MemoryClipboard::new());
        let mem_b = Arc::new(MemoryClipboard::new());
        let mgr_a = ClipboardSyncManager::new(Arc::clone(&mem_a));
        let mgr_b = ClipboardSyncManager::new(Arc::clone(&mem_b));
        let perms = SessionPermissions {
            clipboard_read: true,
            clipboard_write: true,
            ..Default::default()
        };

        mem_a.set_local("同步剪贴板文本 ✓");
        let change = mgr_a
            .poll_local_change(&perms, MAX_CLIPBOARD_BYTES)
            .unwrap()
            .unwrap();

        let (mut c_send, _c_recv) = c_conn.open_channel_bi(ChannelId::SessionControl, 1).await.unwrap();
        let (_h_hdr, _h_send, mut h_recv) = h_conn.accept_bi_with_header().await.unwrap();

        mgr_a
            .send_clipboard_sync(&c_conn, &mut c_send, 1, &change, MAX_CLIPBOARD_BYTES)
            .await
            .unwrap();

        let cf = read_control_frame(&mut h_recv, |_, mt, _, _| {
            if mt != MessageType::ClipboardUpdate {
                return Err(RdError::Protocol("unexpected type".into()));
            }
            Ok(())
        })
        .await
        .unwrap();
        let update: pb::ClipboardUpdate = cf.decode_proto().unwrap();
        mgr_b
            .register_remote_update(&update, &perms, MAX_CLIPBOARD_BYTES)
            .unwrap();

        let (uhdr, mut urecv) = h_conn.accept_uni_with_header().await.unwrap();
        assert_eq!(uhdr.channel, ChannelId::Clipboard);
        let applied = mgr_b
            .apply_incoming_stream(update.transfer_id, &mut urecv, &perms, MAX_CLIPBOARD_BYTES)
            .await
            .unwrap();
        assert_eq!(applied, "同步剪贴板文本 ✓");
        // Verify echo suppression immediately suppresses any bounce back from B!
        assert!(mgr_b
            .poll_local_change(&perms, MAX_CLIPBOARD_BYTES)
            .unwrap()
            .is_none());

        host.shutdown().await;
        client.shutdown().await;
    }

    #[test]
    fn clipboard_policy_caps_payloads_on_narrow_links_and_truncates_utf8_safely() {
        let severe = ClipboardTransferPolicy::for_bandwidth_kbps(150, MAX_CLIPBOARD_BYTES, true);
        assert_eq!(severe.max_bytes, 16 * 1024);
        assert_eq!(severe.chunk_bytes, CLIPBOARD_CHUNK_LOW_BW);
        assert!(severe.check_payload_allowed(2 * 1024).is_ok());
        assert!(severe.check_payload_allowed(64 * 1024).is_err());

        let low = ClipboardTransferPolicy::for_bandwidth_kbps(300, MAX_CLIPBOARD_BYTES, false);
        assert_eq!(low.max_bytes, 32 * 1024);
        assert!(low.check_payload_allowed(32 * 1024).is_ok());
        assert!(low.check_payload_allowed(33 * 1024).is_err());

        let paused = ClipboardTransferPolicy::paused();
        assert!(paused.check_payload_allowed(16).is_err());

        // UTF-8 safe boundary truncation (3-byte CJK chars)
        let s = "你好世界ABC";
        assert_eq!(truncate_utf8_to_max_bytes(s, 7), "你好");
        assert_eq!(truncate_utf8_to_max_bytes(s, 100), s);
    }

    struct RecordingClipboardWriter {
        writes: Vec<usize>,
        buf: Vec<u8>,
    }

    impl AsyncWrite for RecordingClipboardWriter {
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
    async fn clipboard_paced_writer_chunks_and_paces_large_payloads() {
        let payload = vec![b'x'; 12 * 1024];
        let policy = ClipboardTransferPolicy {
            max_bytes: 32 * 1024,
            budget_kbps: 512, // 64 KiB/s -> 4 KiB chunk takes ~62.5ms
            fast_pass_bytes: 2 * 1024,
            chunk_bytes: CLIPBOARD_CHUNK_LOW_BW,
            write_timeout: Duration::from_secs(5),
        };
        let cancel = AtomicBool::new(false);
        let mut writer = RecordingClipboardWriter {
            writes: Vec::new(),
            buf: Vec::new(),
        };

        let t0 = Instant::now();
        write_clipboard_payload_paced(&mut writer, 99, &payload, &policy, &cancel)
            .await
            .unwrap();
        let elapsed = t0.elapsed();

        // Write 0 is 8B transfer_id, followed by 3 chunks of 4 KiB each
        assert_eq!(writer.writes, vec![8, 4096, 4096, 4096]);
        assert_eq!(&writer.buf[..8], &99u64.to_be_bytes());
        assert_eq!(&writer.buf[8..], payload.as_slice());
        // 3 chunks -> 2 pacing gaps of ~62.5ms each (>= 90ms allowing timer tolerance)
        assert!(
            elapsed >= Duration::from_millis(90),
            "paced clipboard write should throttle large payloads (elapsed={elapsed:?})"
        );
    }

    #[tokio::test]
    async fn clipboard_paced_writer_fast_passes_small_text_without_sleep() {
        let payload = b"git status && cargo test".to_vec();
        let policy = ClipboardTransferPolicy::for_bandwidth_kbps(250, MAX_CLIPBOARD_BYTES, false);
        let cancel = AtomicBool::new(false);
        let mut writer = RecordingClipboardWriter {
            writes: Vec::new(),
            buf: Vec::new(),
        };
        let t0 = Instant::now();
        write_clipboard_payload_paced(&mut writer, 100, &payload, &policy, &cancel)
            .await
            .unwrap();
        assert!(t0.elapsed() < Duration::from_millis(50));
        assert_eq!(&writer.buf[8..], payload.as_slice());
    }

    #[test]
    fn build_clipboard_update_frame_rejects_oversize_before_sending() {
        let big = vec![b'z'; 64 * 1024];
        let change = LocalClipboardChange {
            transfer_id: 55,
            blake3_hash: *blake3::hash(&big).as_bytes(),
            utf8_bytes: big,
        };
        let policy = ClipboardTransferPolicy::for_bandwidth_kbps(200, MAX_CLIPBOARD_BYTES, true);
        assert!(build_clipboard_update_frame(1, &change, &policy).is_err());

        let small = b"short text".to_vec();
        let small_change = LocalClipboardChange {
            transfer_id: 56,
            blake3_hash: *blake3::hash(&small).as_bytes(),
            utf8_bytes: small,
        };
        let frame = build_clipboard_update_frame(1, &small_change, &policy).unwrap();
        assert_eq!(frame.message_type, MessageType::ClipboardUpdate);
        assert_eq!(frame.request_id, 56);
    }

    #[tokio::test]
    async fn apply_incoming_stream_dynamic_wakes_immediately_when_offer_registers_concurrently() {
        let mem = Arc::new(MemoryClipboard::new());
        let mgr = Arc::new(ClipboardSyncManager::new(Arc::clone(&mem)));
        let perms = SessionPermissions {
            clipboard_write: true,
            ..Default::default()
        };

        let payload = b"immediate wakeup payload";
        let hash = *blake3::hash(payload).as_bytes();
        let tid = 777u64;
        let mut wire = Vec::new();
        wire.extend_from_slice(&tid.to_be_bytes());
        wire.extend_from_slice(payload);

        let mgr_bg = Arc::clone(&mgr);
        let reg_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            mgr_bg
                .register_remote_update(
                    &pb::ClipboardUpdate {
                        transfer_id: tid,
                        mime: "text/plain; charset=utf-8".into(),
                        byte_length: payload.len() as u64,
                        blake3_hash: hash.to_vec(),
                    },
                    &perms,
                    MAX_CLIPBOARD_BYTES,
                )
                .unwrap();
        });

        let t0 = Instant::now();
        let mut cursor = std::io::Cursor::new(wire);
        let text = mgr
            .apply_incoming_stream_dynamic(&mut cursor, &perms, MAX_CLIPBOARD_BYTES)
            .await
            .unwrap();
        let elapsed = t0.elapsed();
        reg_task.await.unwrap();

        assert_eq!(text, "immediate wakeup payload");
        assert!(
            elapsed < Duration::from_millis(160),
            "offer_notify must wake immediately without hitting 200ms poll timeout (elapsed={elapsed:?})"
        );
    }
}
