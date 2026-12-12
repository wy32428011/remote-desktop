use bytes::Bytes;
use iroh::endpoint::{Connection, ConnectionError, RecvStream, SendStream};
use parking_lot::Mutex;
use rd_core::{RdError, Result};
use rd_protocol::{read_stream_header, write_stream_header, ChannelId, StreamHeader};
use rd_telemetry::PathKind;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;

use crate::metrics::classify_transport_addr;

/// Timeout for reading or writing the initial stream framing header on newly opened/accepted
/// streams so half-open zombie connections cannot stall stream dispatch indefinitely.
pub const STREAM_HEADER_IO_TIMEOUT: Duration = Duration::from_secs(5);
const STREAM_HEADER_TIMEOUT_RESET_CODE: u32 = 12;

/// QUIC stream transmission priority mapping per `ChannelId`.
///
/// Higher numeric priority is scheduled ahead of lower priority by `iroh`/`noq` whenever
/// CWND is scarce, preventing video/clipboard/file bulk traffic from starving input or control.
pub fn channel_stream_priority(channel: ChannelId) -> i32 {
    match channel {
        ChannelId::KeyboardButton => 100,
        ChannelId::SessionControl => 80,
        ChannelId::DisplayManagement => 70,
        ChannelId::Telemetry => 60,
        ChannelId::PointerMotion => 40,
        ChannelId::Audio => 20,
        ChannelId::Video => 0,
        ChannelId::Clipboard => -50,
        ChannelId::FileTransfer => -100,
    }
}

/// Categorized QUIC connection close reason exposed for upper-layer session/reconnect logic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConnectionCloseKind {
    /// Local application explicitly closed the connection.
    LocallyClosed {
        error_code: Option<u32>,
        reason: Option<String>,
    },
    /// Remote application explicitly closed the connection with an application error code & reason.
    ApplicationClosed {
        error_code: u64,
        reason: String,
    },
    /// Remote QUIC stack aborted the connection with a transport-level close frame.
    PeerConnectionClosed {
        error_code: String,
        reason: String,
    },
    /// QUIC protocol/transport violation detected locally.
    TransportError {
        description: String,
    },
    /// Connection idle / keep-alive timeout expired (half-open / dead link).
    TimedOut,
    /// Stateless reset received from peer (e.g. peer restarted and lost QUIC state).
    Reset,
    /// Connection IDs exhausted.
    CidsExhausted,
    /// QUIC version mismatch during handshake.
    VersionMismatch,
}

/// Structured snapshot of why a [`PeerConnection`] closed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionCloseInfo {
    pub kind: ConnectionCloseKind,
    pub summary: String,
}

impl ConnectionCloseInfo {
    pub fn from_connection_error(
        err: &ConnectionError,
        local_meta: Option<(u32, String)>,
    ) -> Self {
        match err {
            ConnectionError::LocallyClosed => {
                let (code, reason) = match local_meta {
                    Some((c, r)) => (Some(c), Some(r)),
                    None => (None, None),
                };
                let summary = match (code, reason.as_deref()) {
                    (Some(c), Some(r)) if !r.is_empty() => {
                        format!("本地关闭连接 (code={c}, reason={r})")
                    }
                    (Some(c), _) => format!("本地关闭连接 (code={c})"),
                    _ => "本地关闭连接".to_string(),
                };
                Self {
                    kind: ConnectionCloseKind::LocallyClosed { error_code: code, reason },
                    summary,
                }
            }
            ConnectionError::ApplicationClosed(app) => {
                let code = app.error_code.into_inner();
                let reason = String::from_utf8_lossy(&app.reason).into_owned();
                let summary = if reason.is_empty() {
                    format!("对端应用层关闭连接 (code={code})")
                } else {
                    format!("对端应用层关闭连接 (code={code}, reason={reason})")
                };
                Self {
                    kind: ConnectionCloseKind::ApplicationClosed {
                        error_code: code,
                        reason,
                    },
                    summary,
                }
            }
            ConnectionError::ConnectionClosed(cc) => {
                let error_code = cc.error_code.to_string();
                let reason = String::from_utf8_lossy(&cc.reason).into_owned();
                let summary = if reason.is_empty() {
                    format!("对端传输层中止连接 ({error_code})")
                } else {
                    format!("对端传输层中止连接 ({error_code}: {reason})")
                };
                Self {
                    kind: ConnectionCloseKind::PeerConnectionClosed { error_code, reason },
                    summary,
                }
            }
            ConnectionError::TransportError(te) => {
                let description = te.to_string();
                Self {
                    summary: format!("QUIC 传输错误: {description}"),
                    kind: ConnectionCloseKind::TransportError { description },
                }
            }
            ConnectionError::TimedOut => Self {
                kind: ConnectionCloseKind::TimedOut,
                summary: "连接心跳/空闲超时断开".to_string(),
            },
            ConnectionError::Reset => Self {
                kind: ConnectionCloseKind::Reset,
                summary: "对端发送无状态重置 (Stateless Reset)".to_string(),
            },
            ConnectionError::CidsExhausted => Self {
                kind: ConnectionCloseKind::CidsExhausted,
                summary: "连接 CID 耗尽".to_string(),
            },
            ConnectionError::VersionMismatch => Self {
                kind: ConnectionCloseKind::VersionMismatch,
                summary: "QUIC 协议版本不兼容".to_string(),
            },
        }
    }

    pub fn is_locally_closed(&self) -> bool {
        matches!(self.kind, ConnectionCloseKind::LocallyClosed { .. })
    }

    pub fn is_timeout(&self) -> bool {
        matches!(self.kind, ConnectionCloseKind::TimedOut)
    }

    pub fn is_peer_reset(&self) -> bool {
        matches!(self.kind, ConnectionCloseKind::Reset)
    }

    pub fn application_error_code(&self) -> Option<u64> {
        match self.kind {
            ConnectionCloseKind::ApplicationClosed { error_code, .. } => Some(error_code),
            _ => None,
        }
    }

    /// True if the disconnect represents a transient network/peer transport drop suitable for auto-reconnect.
    pub fn is_transient_network_drop(&self) -> bool {
        matches!(
            self.kind,
            ConnectionCloseKind::TimedOut
                | ConnectionCloseKind::Reset
                | ConnectionCloseKind::TransportError { .. }
                | ConnectionCloseKind::PeerConnectionClosed { .. }
                | ConnectionCloseKind::CidsExhausted
        )
    }
}

#[derive(Clone)]
pub struct PeerConnection {
    inner: Connection,
    local_close: Arc<Mutex<Option<(u32, String)>>>,
}

impl PeerConnection {
    pub fn new(inner: Connection) -> Self {
        Self {
            inner,
            local_close: Arc::new(Mutex::new(None)),
        }
    }

    pub fn raw(&self) -> &Connection {
        &self.inner
    }

    pub fn remote_endpoint_id(&self) -> String {
        self.inner.remote_id().to_string()
    }

    pub fn stable_id(&self) -> usize {
        self.inner.stable_id()
    }

    pub fn alpn(&self) -> &[u8] {
        self.inner.alpn()
    }

    /// Fast non-blocking check returning `true` as soon as the QUIC connection has entered a closed state.
    pub fn is_closed(&self) -> bool {
        self.inner.close_reason().is_some()
    }

    /// Fast non-blocking liveness check (`!self.is_closed()`).
    pub fn is_alive(&self) -> bool {
        self.inner.close_reason().is_none()
    }

    /// Returns structured close reason details if the connection is no longer open.
    pub fn close_info(&self) -> Option<ConnectionCloseInfo> {
        let err = self.inner.close_reason()?;
        let local_meta = self.local_close.lock().clone();
        Some(ConnectionCloseInfo::from_connection_error(&err, local_meta))
    }

    /// Human-readable close reason summary if the connection has closed.
    pub fn close_reason_string(&self) -> Option<String> {
        self.close_info().map(|info| info.summary)
    }

    /// Returns the currently selected path kind (`LanDirect`, `Ipv4Direct`, `Ipv6Direct`, `Relay`, or `Unknown`).
    pub fn active_path_kind(&self) -> PathKind {
        if self.is_closed() {
            return PathKind::Unknown;
        }
        for p in self.inner.paths().iter() {
            if p.is_selected() {
                return classify_transport_addr(p.remote_addr());
            }
        }
        PathKind::Unknown
    }

    /// Best RTT estimate on the currently selected path, if any.
    pub fn selected_rtt(&self) -> Option<Duration> {
        if self.is_closed() {
            return None;
        }
        for p in self.inner.paths().iter() {
            if p.is_selected() {
                return Some(p.stats().rtt);
            }
        }
        None
    }

    /// True if the connection is open and currently has at least one active transport path.
    pub fn has_usable_path(&self) -> bool {
        self.is_alive() && !self.inner.paths().is_empty()
    }

    fn ensure_alive(&self, op: &str) -> Result<()> {
        if let Some(info) = self.close_info() {
            return Err(RdError::Network(format!("{op}失败：{}", info.summary)));
        }
        Ok(())
    }

    pub async fn open_channel_bi(
        &self,
        channel: ChannelId,
        session_epoch: u32,
    ) -> Result<(SendStream, RecvStream)> {
        self.ensure_alive("打开双向流")?;
        let (mut send, mut recv) = self
            .inner
            .open_bi()
            .await
            .map_err(|e| RdError::Network(format!("打开双向流失败: {e}")))?;
        let _ = send.set_priority(channel_stream_priority(channel));
        let hdr = StreamHeader::new(channel, session_epoch);
        match tokio::time::timeout(STREAM_HEADER_IO_TIMEOUT, write_stream_header(&mut send, &hdr))
            .await
        {
            Ok(Ok(())) => Ok((send, recv)),
            Ok(Err(e)) => {
                let _ = send.reset(STREAM_HEADER_TIMEOUT_RESET_CODE.into());
                let _ = recv.stop(STREAM_HEADER_TIMEOUT_RESET_CODE.into());
                Err(e)
            }
            Err(_) => {
                let _ = send.reset(STREAM_HEADER_TIMEOUT_RESET_CODE.into());
                let _ = recv.stop(STREAM_HEADER_TIMEOUT_RESET_CODE.into());
                Err(RdError::Timeout("写入双向流头部超时".into()))
            }
        }
    }

    pub async fn open_channel_uni(
        &self,
        channel: ChannelId,
        session_epoch: u32,
    ) -> Result<SendStream> {
        self.open_channel_uni_with_priority(
            channel,
            session_epoch,
            channel_stream_priority(channel),
        )
        .await
    }

    pub async fn open_channel_uni_with_priority(
        &self,
        channel: ChannelId,
        session_epoch: u32,
        priority: i32,
    ) -> Result<SendStream> {
        self.ensure_alive("打开单向流")?;
        let mut send = self
            .inner
            .open_uni()
            .await
            .map_err(|e| RdError::Network(format!("打开单向流失败: {e}")))?;
        let _ = send.set_priority(priority);
        let hdr = StreamHeader::new(channel, session_epoch);
        match tokio::time::timeout(STREAM_HEADER_IO_TIMEOUT, write_stream_header(&mut send, &hdr))
            .await
        {
            Ok(Ok(())) => Ok(send),
            Ok(Err(e)) => {
                let _ = send.reset(STREAM_HEADER_TIMEOUT_RESET_CODE.into());
                Err(e)
            }
            Err(_) => {
                let _ = send.reset(STREAM_HEADER_TIMEOUT_RESET_CODE.into());
                Err(RdError::Timeout("写入单向流头部超时".into()))
            }
        }
    }

    pub async fn accept_bi_with_header(&self) -> Result<(StreamHeader, SendStream, RecvStream)> {
        self.ensure_alive("接收双向流")?;
        let (mut send, mut recv) = self
            .inner
            .accept_bi()
            .await
            .map_err(|e| RdError::Network(format!("接收双向流失败: {e}")))?;
        let header = match tokio::time::timeout(
            STREAM_HEADER_IO_TIMEOUT,
            read_stream_header(&mut recv),
        )
        .await
        {
            Ok(Ok(h)) => h,
            Ok(Err(e)) => {
                let _ = send.reset(STREAM_HEADER_TIMEOUT_RESET_CODE.into());
                let _ = recv.stop(STREAM_HEADER_TIMEOUT_RESET_CODE.into());
                return Err(e);
            }
            Err(_) => {
                let _ = send.reset(STREAM_HEADER_TIMEOUT_RESET_CODE.into());
                let _ = recv.stop(STREAM_HEADER_TIMEOUT_RESET_CODE.into());
                return Err(RdError::Timeout("读取双向流头部超时".into()));
            }
        };
        let _ = send.set_priority(channel_stream_priority(header.channel));
        Ok((header, send, recv))
    }

    pub async fn accept_uni_with_header(&self) -> Result<(StreamHeader, RecvStream)> {
        self.ensure_alive("接收单向流")?;
        let mut recv = self
            .inner
            .accept_uni()
            .await
            .map_err(|e| RdError::Network(format!("接收单向流失败: {e}")))?;
        let header = match tokio::time::timeout(
            STREAM_HEADER_IO_TIMEOUT,
            read_stream_header(&mut recv),
        )
        .await
        {
            Ok(Ok(h)) => h,
            Ok(Err(e)) => {
                let _ = recv.stop(STREAM_HEADER_TIMEOUT_RESET_CODE.into());
                return Err(e);
            }
            Err(_) => {
                let _ = recv.stop(STREAM_HEADER_TIMEOUT_RESET_CODE.into());
                return Err(RdError::Timeout("读取单向流头部超时".into()));
            }
        };
        Ok((header, recv))
    }

    pub fn max_datagram_size(&self) -> Option<usize> {
        self.inner.max_datagram_size()
    }

    pub fn datagram_send_buffer_space(&self) -> usize {
        self.inner.datagram_send_buffer_space()
    }

    pub fn send_datagram(&self, payload: Bytes) -> Result<()> {
        self.ensure_alive("发送 Datagram")?;
        self.inner
            .send_datagram(payload)
            .map_err(|e| RdError::Network(format!("发送 Datagram 失败: {e}")))
    }

    pub fn send_many_datagrams(&self, packets: &[Bytes]) -> Result<usize> {
        self.ensure_alive("批量发送 Datagram")?;
        self.inner
            .send_many_datagrams(packets)
            .map_err(|e| RdError::Network(format!("批量发送 Datagram 失败: {e}")))
    }

    pub async fn read_datagram(&self) -> Result<Bytes> {
        self.ensure_alive("接收 Datagram")?;
        self.inner
            .read_datagram()
            .await
            .map_err(|e| RdError::Network(format!("接收 Datagram 失败: {e}")))
    }

    pub async fn closed(&self) {
        self.inner.closed().await;
    }

    /// Waits until the connection closes and returns structured [`ConnectionCloseInfo`].
    pub async fn wait_closed_info(&self) -> ConnectionCloseInfo {
        let err = self.inner.closed().await;
        let local_meta = self.local_close.lock().clone();
        ConnectionCloseInfo::from_connection_error(&err, local_meta)
    }

    pub fn close(&self, code: u32, reason: &[u8]) {
        {
            let mut guard = self.local_close.lock();
            if guard.is_none() {
                *guard = Some((code, String::from_utf8_lossy(reason).into_owned()));
            }
        }
        self.inner.close(code.into(), reason);
    }
}
