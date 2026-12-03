use bytes::Bytes;
use rd_core::{RdError, Result};
use std::time::{Duration, Instant};

use crate::connection::PeerConnection;

/// Sends a real-time datagram if path MTU allows and deadline has not expired.
pub fn try_send_datagram(
    conn: &PeerConnection,
    payload: Bytes,
    enqueued_at: Instant,
    max_age: Duration,
) -> Result<()> {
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
    conn.send_datagram(payload)
}

pub fn send_video_fragments_datagram(
    conn: &PeerConnection,
    fragments: &[Bytes],
    enqueued_at: Instant,
    max_age: Duration,
) -> Result<()> {
    if enqueued_at.elapsed() > max_age {
        return Err(RdError::Timeout("预测视频帧已过期丢弃".into()));
    }
    let Some(max_sz) = conn.max_datagram_size() else {
        return Err(RdError::Network("Datagram 不可用".into()));
    };
    if fragments.iter().any(|p| p.len() > max_sz) {
        return Err(RdError::Network("路径 MTU 缩小导致分片超限，丢弃本帧".into()));
    }
    conn.send_many_datagrams(fragments)?;
    Ok(())
}
