use bytes::Bytes;
use iroh::endpoint::{Connection, RecvStream, SendStream};
use rd_core::{RdError, Result};
use rd_protocol::{
    read_stream_header, write_stream_header, ChannelId, StreamHeader,
};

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

#[derive(Clone)]
pub struct PeerConnection {
    inner: Connection,
}

impl PeerConnection {
    pub fn new(inner: Connection) -> Self {
        Self { inner }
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

    pub async fn open_channel_bi(
        &self,
        channel: ChannelId,
        session_epoch: u32,
    ) -> Result<(SendStream, RecvStream)> {
        let (mut send, recv) = self
            .inner
            .open_bi()
            .await
            .map_err(|e| RdError::Network(format!("打开双向流失败: {e}")))?;
        let _ = send.set_priority(channel_stream_priority(channel));
        write_stream_header(&mut send, &StreamHeader::new(channel, session_epoch)).await?;
        Ok((send, recv))
    }

    pub async fn open_channel_uni(
        &self,
        channel: ChannelId,
        session_epoch: u32,
    ) -> Result<SendStream> {
        self.open_channel_uni_with_priority(channel, session_epoch, channel_stream_priority(channel))
            .await
    }

    pub async fn open_channel_uni_with_priority(
        &self,
        channel: ChannelId,
        session_epoch: u32,
        priority: i32,
    ) -> Result<SendStream> {
        let mut send = self
            .inner
            .open_uni()
            .await
            .map_err(|e| RdError::Network(format!("打开单向流失败: {e}")))?;
        let _ = send.set_priority(priority);
        write_stream_header(&mut send, &StreamHeader::new(channel, session_epoch)).await?;
        Ok(send)
    }

    pub async fn accept_bi_with_header(&self) -> Result<(StreamHeader, SendStream, RecvStream)> {
        let (send, mut recv) = self
            .inner
            .accept_bi()
            .await
            .map_err(|e| RdError::Network(format!("接收双向流失败: {e}")))?;
        let header = read_stream_header(&mut recv).await?;
        let _ = send.set_priority(channel_stream_priority(header.channel));
        Ok((header, send, recv))
    }

    pub async fn accept_uni_with_header(&self) -> Result<(StreamHeader, RecvStream)> {
        let mut recv = self
            .inner
            .accept_uni()
            .await
            .map_err(|e| RdError::Network(format!("接收单向流失败: {e}")))?;
        let header = read_stream_header(&mut recv).await?;
        Ok((header, recv))
    }

    pub fn max_datagram_size(&self) -> Option<usize> {
        self.inner.max_datagram_size()
    }

    pub fn datagram_send_buffer_space(&self) -> usize {
        self.inner.datagram_send_buffer_space()
    }

    pub fn send_datagram(&self, payload: Bytes) -> Result<()> {
        self.inner
            .send_datagram(payload)
            .map_err(|e| RdError::Network(format!("发送 Datagram 失败: {e}")))
    }

    pub fn send_many_datagrams(&self, packets: &[Bytes]) -> Result<usize> {
        self.inner
            .send_many_datagrams(packets)
            .map_err(|e| RdError::Network(format!("批量发送 Datagram 失败: {e}")))
    }

    pub async fn read_datagram(&self) -> Result<Bytes> {
        self.inner
            .read_datagram()
            .await
            .map_err(|e| RdError::Network(format!("接收 Datagram 失败: {e}")))
    }

    pub async fn closed(&self) {
        self.inner.closed().await;
    }

    pub fn close(&self, code: u32, reason: &[u8]) {
        self.inner.close(code.into(), reason);
    }
}
