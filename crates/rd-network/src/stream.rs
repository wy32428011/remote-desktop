use bytes::Bytes;
use rd_core::{RdError, Result};
use rd_protocol::{read_control_frame, write_control_frame, ControlFrame, MessageType};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;

use crate::connection::PeerConnection;

/// Sends a control frame and flushes if requested.
pub async fn send_control<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &ControlFrame,
) -> Result<()> {
    write_control_frame(writer, frame).await
}

/// Receives a control frame using pre-allocation header verification.
pub async fn recv_control<R, F>(reader: &mut R, validator: F) -> Result<ControlFrame>
where
    R: tokio::io::AsyncRead + Unpin,
    F: FnOnce(u16, MessageType, u64, u32) -> Result<()>,
{
    read_control_frame(reader, validator).await
}

/// Sends a single complete encoded video frame over a dedicated unidirectional short QUIC stream
/// with deadline cancellation (`reset` on timeout) and concurrency cap.
pub async fn send_video_short_stream(
    conn: &PeerConnection,
    session_epoch: u32,
    packet: Bytes,
    deadline: Duration,
    limiter: &Arc<Semaphore>,
) -> Result<()> {
    let permit = tokio::time::timeout(deadline, limiter.clone().acquire_owned())
        .await
        .map_err(|_| RdError::Timeout("视频短流并发槽等待超时".into()))?
        .map_err(|_| RdError::Cancelled("视频短流信号量已关闭".into()))?;

    let mut send = conn
        .open_channel_uni(rd_protocol::ChannelId::Video, session_epoch)
        .await?;

    let write_res = tokio::time::timeout(deadline, async {
        send.write_all(&packet)
            .await
            .map_err(|e| RdError::Network(format!("写入视频短流失败: {e}")))?;
        send.finish()
            .map_err(|e| RdError::Network(format!("结束视频短流失败: {e}")))?;
        Ok::<(), RdError>(())
    })
    .await;

    drop(permit);

    match write_res {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => {
            let _ = send.reset(1u32.into());
            Err(e)
        }
        Err(_) => {
            let _ = send.reset(2u32.into());
            Err(RdError::Timeout("视频短流发送超时，已重置流".into()))
        }
    }
}

/// Reads a single bounded video frame packet from a unidirectional short QUIC stream.
pub async fn recv_video_short_stream(
    mut recv: iroh::endpoint::RecvStream,
    max_bytes: usize,
    deadline: Duration,
) -> Result<Bytes> {
    let res = tokio::time::timeout(deadline, async {
        let data = recv
            .read_to_end(max_bytes)
            .await
            .map_err(|e| RdError::Network(format!("读取视频短流失败: {e}")))?;
        Ok::<Bytes, RdError>(Bytes::from(data))
    })
    .await;

    match res {
        Ok(inner) => inner,
        Err(_) => {
            let _ = recv.stop(2u32.into());
            Err(RdError::Timeout("视频短流接收超时，已停止读取".into()))
        }
    }
}
