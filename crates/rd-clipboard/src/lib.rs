use parking_lot::Mutex;
use rd_core::{RdError, Result, SessionPermissions};
use rd_network::connection::PeerConnection;
use rd_platform_windows::clipboard::{
    clipboard_sequence_number, read_clipboard_text, write_clipboard_text,
};
use rd_protocol::{
    pb, read_clipboard_stream, write_clipboard_stream, ControlFrame, MessageType,
    MAX_CLIPBOARD_BYTES,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::sync::Notify;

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

        let deadline = Instant::now() + Duration::from_secs(2);
        let offer = loop {
            if let Some(found) = self.pending_offers.lock().remove(&transfer_id) {
                break found;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(RdError::Clipboard(format!(
                    "未声明的剪贴板传输 ID: {transfer_id}"
                )));
            }
            let _ = tokio::time::timeout(rem.min(Duration::from_millis(200)), self.offer_notify.notified()).await;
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

    /// Sends control `ClipboardUpdate` on `control_send` and payload over raw channel 5 uni stream.
    /// NOTE: `write_clipboard_stream` internally writes the 8B `StreamHeader`, so `conn.raw().open_uni()` is used.
    pub async fn send_clipboard_sync<W: AsyncWrite + Unpin>(
        &self,
        conn: &PeerConnection,
        control_send: &mut W,
        session_epoch: u32,
        change: &LocalClipboardChange,
        max_bytes: usize,
    ) -> Result<()> {
        let update = pb::ClipboardUpdate {
            transfer_id: change.transfer_id,
            mime: "text/plain; charset=utf-8".to_string(),
            byte_length: change.utf8_bytes.len() as u64,
            blake3_hash: change.blake3_hash.to_vec(),
        };
        let frame = ControlFrame::from_proto(
            MessageType::ClipboardUpdate,
            change.transfer_id,
            session_epoch,
            &update,
        )?;
        rd_network::stream::send_control(control_send, &frame).await?;

        let mut uni = conn
            .raw()
            .open_uni()
            .await
            .map_err(|e| RdError::Network(format!("打开剪贴板通道 5 失败: {e}")))?;
        write_clipboard_stream(
            &mut uni,
            session_epoch,
            change.transfer_id,
            &change.utf8_bytes,
            max_bytes,
        )
        .await?;
        uni.finish()
            .map_err(|e| RdError::Network(format!("关闭剪贴板发送流失败: {e}")))?;
        Ok(())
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
}
