use bytes::Bytes;
use rd_core::{RdError, Result};
use std::time::{Duration, Instant};

use crate::connection::PeerConnection;

/// Sends a real-time datagram if path MTU and send buffer space allow and deadline has not expired.
pub fn try_send_datagram(
    conn: &PeerConnection,
    payload: Bytes,
    enqueued_at: Instant,
    max_age: Duration,
) -> Result<()> {
    if let Some(info) = conn.close_info() {
        return Err(RdError::Network(format!("连接已关闭，丢弃 Datagram: {}", info.summary)));
    }
    if enqueued_at.elapsed() > max_age {
        return Err(RdError::Timeout("实时 Datagram 已过期丢弃".into()));
    }
    let Some(max_sz) = conn.max_datagram_size() else {
        return Err(RdError::Network("当前路径不支持 QUIC Datagram".into()));
    };
    if payload.len() > max_sz {
        return Err(RdError::Network(format!(
            "Datagram 长度 {} 超出路径上限 {max_sz}",
            payload.len()
        )));
    }
    let avail = conn.datagram_send_buffer_space();
    if avail < payload.len() {
        return Err(RdError::Network(format!(
            "Datagram 发送缓冲不足（可用 {avail}B < {}B），丢弃本次数据报",
            payload.len()
        )));
    }
    conn.send_datagram(payload)
}

/// Atomically admits and sends all fragments of an encoded predicted video frame via QUIC datagrams.
///
/// Checks `datagram_send_buffer_space() >= total_bytes` up front so congested buffers cause a clean
/// whole-frame drop instead of evicting fragments of earlier frames or queueing a partial frame, and
/// verifies that `send_many_datagrams` queued every fragment.
pub fn send_video_fragments_datagram(
    conn: &PeerConnection,
    fragments: &[Bytes],
    enqueued_at: Instant,
    max_age: Duration,
) -> Result<()> {
    if fragments.is_empty() {
        return Ok(());
    }
    if let Some(info) = conn.close_info() {
        return Err(RdError::Network(format!(
            "连接已关闭，停止发送视频分片 Datagram: {}",
            info.summary
        )));
    }
    if enqueued_at.elapsed() > max_age {
        return Err(RdError::Timeout("预测视频帧已过期丢弃".into()));
    }
    let Some(max_sz) = conn.max_datagram_size() else {
        return Err(RdError::Network("Datagram 不可用".into()));
    };
    let mut total_bytes = 0usize;
    for p in fragments {
        if p.len() > max_sz {
            return Err(RdError::Network(
                "路径 MTU 缩小导致分片超限，丢弃本帧".into(),
            ));
        }
        total_bytes = total_bytes.saturating_add(p.len());
    }
    let avail = conn.datagram_send_buffer_space();
    if avail < total_bytes {
        return Err(RdError::Network(format!(
            "Datagram 发送缓冲不足（可用 {avail}B < 整帧 {total_bytes}B），原子丢弃本帧"
        )));
    }
    let queued = conn.send_many_datagrams(fragments)?;
    if queued < fragments.len() {
        return Err(RdError::Network(format!(
            "Datagram 仅入队 {queued}/{} 分片，判定整帧发送不完整",
            fragments.len()
        )));
    }
    Ok(())
}
