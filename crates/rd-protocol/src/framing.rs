use bytes::{Buf, BufMut, Bytes, BytesMut};
use prost::Message;
use rd_core::{RdError, Result};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::constants::{
    ChannelId, MessageType, CONTROL_HEADER_SIZE, DATAGRAM_PREFIX_SIZE, MAX_CLIPBOARD_BYTES,
    MAX_CONTROL_LEN, MIN_CONTROL_LEN, PROTOCOL_VERSION, PROTOCOL_VERSION_U8, STREAM_HEADER_SIZE,
};

/// 8-byte stream header (big-endian):
/// `protocol_version:u16 | channel:u8 | flags:u8 | session_epoch:u32`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamHeader {
    pub protocol_version: u16,
    pub channel: ChannelId,
    pub flags: u8,
    pub session_epoch: u32,
}

impl StreamHeader {
    pub fn new(channel: ChannelId, session_epoch: u32) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            channel,
            flags: 0,
            session_epoch,
        }
    }

    pub fn encode(&self) -> [u8; STREAM_HEADER_SIZE] {
        let mut buf = [0u8; STREAM_HEADER_SIZE];
        buf[0..2].copy_from_slice(&self.protocol_version.to_be_bytes());
        buf[2] = self.channel as u8;
        buf[3] = self.flags;
        buf[4..8].copy_from_slice(&self.session_epoch.to_be_bytes());
        buf
    }

    pub fn decode(raw: &[u8; STREAM_HEADER_SIZE]) -> Result<Self> {
        let protocol_version = u16::from_be_bytes([raw[0], raw[1]]);
        if protocol_version != PROTOCOL_VERSION {
            return Err(RdError::Protocol(format!(
                "不支持的流协议版本: {protocol_version}"
            )));
        }
        let channel = ChannelId::try_from(raw[2])?;
        let flags = raw[3];
        if flags != 0 {
            return Err(RdError::Protocol(format!("V1 流头部标志必须为 0，收到 {flags}")));
        }
        let session_epoch = u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]);
        Ok(Self {
            protocol_version,
            channel,
            flags,
            session_epoch,
        })
    }
}

pub async fn write_stream_header<W: AsyncWrite + Unpin>(
    writer: &mut W,
    header: &StreamHeader,
) -> Result<()> {
    writer
        .write_all(&header.encode())
        .await
        .map_err(|e| RdError::Network(format!("写入流头失败: {e}")))
}

pub async fn read_stream_header<R: AsyncRead + Unpin>(reader: &mut R) -> Result<StreamHeader> {
    let mut raw = [0u8; STREAM_HEADER_SIZE];
    reader
        .read_exact(&mut raw)
        .await
        .map_err(|e| RdError::Network(format!("读取流头失败: {e}")))?;
    StreamHeader::decode(&raw)
}

/// 8-byte common application datagram prefix (big-endian):
/// `version:u8 | channel:u8 | flags:u16 | session_epoch:u32`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DatagramPrefix {
    pub version: u8,
    pub channel: ChannelId,
    pub flags: u16,
    pub session_epoch: u32,
}

impl DatagramPrefix {
    pub fn new(channel: ChannelId, flags: u16, session_epoch: u32) -> Self {
        Self {
            version: PROTOCOL_VERSION_U8,
            channel,
            flags,
            session_epoch,
        }
    }

    pub fn encode_into(&self, dst: &mut BytesMut) {
        dst.put_u8(self.version);
        dst.put_u8(self.channel as u8);
        dst.put_u16(self.flags);
        dst.put_u32(self.session_epoch);
    }

    pub fn decode(raw: &[u8]) -> Result<Self> {
        if raw.len() < DATAGRAM_PREFIX_SIZE {
            return Err(RdError::Protocol("Datagram 长度不足 8 字节".into()));
        }
        let version = raw[0];
        if version != PROTOCOL_VERSION_U8 {
            return Err(RdError::Protocol(format!("不支持的 Datagram 版本: {version}")));
        }
        let channel = ChannelId::try_from(raw[1])?;
        let flags = u16::from_be_bytes([raw[2], raw[3]]);
        let session_epoch = u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]);
        Ok(Self {
            version,
            channel,
            flags,
            session_epoch,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlFrame {
    pub protocol_version: u16,
    pub message_type: MessageType,
    pub request_id: u64,
    pub session_epoch: u32,
    pub payload: Bytes,
}

impl ControlFrame {
    pub fn from_proto<M: Message>(
        message_type: MessageType,
        request_id: u64,
        session_epoch: u32,
        msg: &M,
    ) -> Result<Self> {
        let mut buf = BytesMut::with_capacity(msg.encoded_len());
        msg.encode(&mut buf)
            .map_err(|e| RdError::Protocol(format!("Protobuf 编码失败: {e}")))?;
        if CONTROL_HEADER_SIZE + buf.len() > MAX_CONTROL_LEN {
            return Err(RdError::Protocol(format!(
                "控制消息长度 {} 超出上限 {MAX_CONTROL_LEN}",
                CONTROL_HEADER_SIZE + buf.len()
            )));
        }
        Ok(Self {
            protocol_version: PROTOCOL_VERSION,
            message_type,
            request_id,
            session_epoch,
            payload: buf.freeze(),
        })
    }

    pub fn decode_proto<M: Message + Default>(&self) -> Result<M> {
        M::decode(self.payload.as_ref())
            .map_err(|e| RdError::Protocol(format!("Protobuf 解码失败 ({:?}): {e}", self.message_type)))
    }

    pub fn encode_to_bytes(&self) -> Result<Bytes> {
        let total_len = CONTROL_HEADER_SIZE + self.payload.len();
        if !(MIN_CONTROL_LEN..=MAX_CONTROL_LEN).contains(&total_len) {
            return Err(RdError::Protocol(format!("非法控制消息长度: {total_len}")));
        }
        let mut out = BytesMut::with_capacity(4 + total_len);
        out.put_u32(total_len as u32);
        out.put_u16(self.protocol_version);
        out.put_u16(self.message_type as u16);
        out.put_u64(self.request_id);
        out.put_u32(self.session_epoch);
        out.extend_from_slice(&self.payload);
        Ok(out.freeze())
    }
}

pub async fn write_control_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &ControlFrame,
) -> Result<()> {
    let encoded = frame.encode_to_bytes()?;
    writer
        .write_all(&encoded)
        .await
        .map_err(|e| RdError::Network(format!("发送控制消息失败: {e}")))
}

/// Reads length -> checks bounds (`16 <= L <= 65536`) -> reads & validates 16B fixed header ->
/// runs `header_validator` (epoch / message_type / permission checks) -> only then allocates payload buffer.
pub async fn read_control_frame<R, F>(
    reader: &mut R,
    header_validator: F,
) -> Result<ControlFrame>
where
    R: AsyncRead + Unpin,
    F: FnOnce(u16, MessageType, u64, u32) -> Result<()>,
{
    let mut len_buf = [0u8; 4];
    reader
        .read_exact(&mut len_buf)
        .await
        .map_err(|e| RdError::Network(format!("读取控制消息长度失败: {e}")))?;
    let msg_len = u32::from_be_bytes(len_buf) as usize;
    if !(MIN_CONTROL_LEN..=MAX_CONTROL_LEN).contains(&msg_len) {
        return Err(RdError::Protocol(format!(
            "控制消息长度 {msg_len} 超出合法区间 [{MIN_CONTROL_LEN}, {MAX_CONTROL_LEN}]"
        )));
    }

    let mut hdr_buf = [0u8; CONTROL_HEADER_SIZE];
    reader
        .read_exact(&mut hdr_buf)
        .await
        .map_err(|e| RdError::Network(format!("读取控制消息头失败: {e}")))?;

    let protocol_version = u16::from_be_bytes([hdr_buf[0], hdr_buf[1]]);
    if protocol_version != PROTOCOL_VERSION {
        return Err(RdError::Protocol(format!(
            "不支持的控制协议版本: {protocol_version}"
        )));
    }
    let raw_type = u16::from_be_bytes([hdr_buf[2], hdr_buf[3]]);
    let message_type = MessageType::try_from(raw_type)?;
    let request_id = u64::from_be_bytes([
        hdr_buf[4], hdr_buf[5], hdr_buf[6], hdr_buf[7], hdr_buf[8], hdr_buf[9], hdr_buf[10],
        hdr_buf[11],
    ]);
    let session_epoch = u32::from_be_bytes([hdr_buf[12], hdr_buf[13], hdr_buf[14], hdr_buf[15]]);

    header_validator(protocol_version, message_type, request_id, session_epoch)?;

    let payload_len = msg_len - CONTROL_HEADER_SIZE;
    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 {
        reader
            .read_exact(&mut payload)
            .await
            .map_err(|e| RdError::Network(format!("读取控制消息载荷失败: {e}")))?;
    }

    Ok(ControlFrame {
        protocol_version,
        message_type,
        request_id,
        session_epoch,
        payload: Bytes::from(payload),
    })
}

/// Absolute pointer motion datagram (channel 2):
/// 8B DatagramPrefix + pointer_seq(8) + topology_epoch(4) + display_id(4) + x_norm(4) + y_norm(4) = 32B
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PointerMotionDatagram {
    pub session_epoch: u32,
    pub pointer_seq: u64,
    pub topology_epoch: u32,
    pub display_numeric_id: u32,
    pub x_norm: f32,
    pub y_norm: f32,
}

impl PointerMotionDatagram {
    pub const WIRE_SIZE: usize = DATAGRAM_PREFIX_SIZE + 24;

    pub fn encode(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(Self::WIRE_SIZE);
        DatagramPrefix::new(ChannelId::PointerMotion, 0, self.session_epoch).encode_into(&mut buf);
        buf.put_u64(self.pointer_seq);
        buf.put_u32(self.topology_epoch);
        buf.put_u32(self.display_numeric_id);
        buf.put_f32(self.x_norm);
        buf.put_f32(self.y_norm);
        buf.freeze()
    }

    pub fn decode(raw: &[u8]) -> Result<Self> {
        let prefix = DatagramPrefix::decode(raw)?;
        if prefix.channel != ChannelId::PointerMotion || prefix.flags != 0 {
            return Err(RdError::Protocol("非法的指针 Datagram 头".into()));
        }
        if raw.len() != Self::WIRE_SIZE {
            return Err(RdError::Protocol(format!(
                "指针 Datagram 长度无效: {}",
                raw.len()
            )));
        }
        let mut slice = &raw[DATAGRAM_PREFIX_SIZE..];
        let pointer_seq = slice.get_u64();
        let topology_epoch = slice.get_u32();
        let display_numeric_id = slice.get_u32();
        let x_norm = slice.get_f32();
        let y_norm = slice.get_f32();
        if !x_norm.is_finite() || !y_norm.is_finite() {
            return Err(RdError::Protocol("指针坐标含非法浮点值".into()));
        }
        Ok(Self {
            session_epoch: prefix.session_epoch,
            pointer_seq,
            topology_epoch,
            display_numeric_id,
            x_norm,
            y_norm,
        })
    }
}

/// Real-time Opus audio datagram (channel 4):
/// 8B DatagramPrefix + seq(4) + timestamp_us(8) + sample_rate(4) + channels(1) + frame_ms(1) + payload
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDatagramPacket {
    pub session_epoch: u32,
    pub seq: u32,
    pub timestamp_us: u64,
    pub sample_rate: u32,
    pub channels: u8,
    pub frame_ms: u8,
    pub opus_payload: Bytes,
}

impl AudioDatagramPacket {
    pub const HEADER_SIZE: usize = DATAGRAM_PREFIX_SIZE + 18;

    pub fn encode(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(Self::HEADER_SIZE + self.opus_payload.len());
        DatagramPrefix::new(ChannelId::Audio, 0, self.session_epoch).encode_into(&mut buf);
        buf.put_u32(self.seq);
        buf.put_u64(self.timestamp_us);
        buf.put_u32(self.sample_rate);
        buf.put_u8(self.channels);
        buf.put_u8(self.frame_ms);
        buf.extend_from_slice(&self.opus_payload);
        buf.freeze()
    }

    pub fn decode(raw: &[u8]) -> Result<Self> {
        let prefix = DatagramPrefix::decode(raw)?;
        if prefix.channel != ChannelId::Audio || prefix.flags != 0 {
            return Err(RdError::Protocol("非法的音频 Datagram 头".into()));
        }
        if raw.len() <= Self::HEADER_SIZE {
            return Err(RdError::Protocol("音频 Datagram 载荷为空".into()));
        }
        let mut slice = &raw[DATAGRAM_PREFIX_SIZE..];
        let seq = slice.get_u32();
        let timestamp_us = slice.get_u64();
        let sample_rate = slice.get_u32();
        let channels = slice.get_u8();
        let frame_ms = slice.get_u8();
        Ok(Self {
            session_epoch: prefix.session_epoch,
            seq,
            timestamp_us,
            sample_rate,
            channels,
            frame_ms,
            opus_payload: Bytes::copy_from_slice(slice),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipboardStreamHeader {
    pub transfer_id: u64,
}

pub async fn write_clipboard_stream<W: AsyncWrite + Unpin>(
    writer: &mut W,
    session_epoch: u32,
    transfer_id: u64,
    utf8_bytes: &[u8],
    max_bytes: usize,
) -> Result<()> {
    let limit = max_bytes.min(MAX_CLIPBOARD_BYTES);
    if utf8_bytes.len() > limit {
        return Err(RdError::Clipboard(format!(
            "剪贴板文本字节数 {} 超出上限 {limit}",
            utf8_bytes.len()
        )));
    }
    let header = StreamHeader::new(ChannelId::Clipboard, session_epoch);
    write_stream_header(writer, &header).await?;
    writer
        .write_all(&transfer_id.to_be_bytes())
        .await
        .map_err(|e| RdError::Network(format!("写入剪贴板 transfer_id 失败: {e}")))?;
    writer
        .write_all(utf8_bytes)
        .await
        .map_err(|e| RdError::Network(format!("写入剪贴板正文失败: {e}")))?;
    Ok(())
}

/// Reads clipboard body after validating 8B transfer_id and exact byte count + EOF.
pub async fn read_clipboard_stream<R: AsyncRead + Unpin>(
    reader: &mut R,
    expected_transfer_id: u64,
    expected_bytes: usize,
    max_bytes: usize,
) -> Result<String> {
    let limit = max_bytes.min(MAX_CLIPBOARD_BYTES);
    if expected_bytes > limit {
        return Err(RdError::Clipboard(format!(
            "剪贴板声明字节数 {expected_bytes} 超出上限 {limit}"
        )));
    }
    let mut id_buf = [0u8; 8];
    reader
        .read_exact(&mut id_buf)
        .await
        .map_err(|e| RdError::Clipboard(format!("读取剪贴板 transfer_id 失败: {e}")))?;
    let actual_id = u64::from_be_bytes(id_buf);
    if actual_id != expected_transfer_id {
        return Err(RdError::Clipboard(format!(
            "剪贴板 transfer_id 不匹配: expected={expected_transfer_id}, actual={actual_id}"
        )));
    }

    let mut body = vec![0u8; expected_bytes];
    if expected_bytes > 0 {
        reader
            .read_exact(&mut body)
            .await
            .map_err(|e| RdError::Clipboard(format!("读取剪贴板正文失败: {e}")))?;
    }

    // Verify exact EOF (no trailing garbage)
    let mut eof_probe = [0u8; 1];
    let extra = reader
        .read(&mut eof_probe)
        .await
        .map_err(|e| RdError::Clipboard(format!("校验剪贴板流 EOF 失败: {e}")))?;
    if extra != 0 {
        return Err(RdError::Clipboard("剪贴板流正文长度超出元数据声明".into()));
    }

    String::from_utf8(body).map_err(|e| RdError::Clipboard(format!("剪贴板正文非有效 UTF-8: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pb;

    #[tokio::test]
    async fn control_frame_rejects_oversized_and_bad_epoch() {
        // Oversized length L = 70000
        let mut bad = Vec::new();
        bad.extend_from_slice(&70_000u32.to_be_bytes());
        let mut cursor = std::io::Cursor::new(bad);
        let err = read_control_frame(&mut cursor, |_, _, _, _| Ok(()))
            .await
            .unwrap_err();
        assert!(matches!(err, RdError::Protocol(_)));

        // Too small length L = 8
        let mut small = Vec::new();
        small.extend_from_slice(&8u32.to_be_bytes());
        let mut cursor_small = std::io::Cursor::new(small);
        assert!(read_control_frame(&mut cursor_small, |_, _, _, _| Ok(()))
            .await
            .is_err());

        // Valid Ping roundtrip with epoch validation
        let frame = ControlFrame::from_proto(
            MessageType::Ping,
            42,
            3,
            &pb::Ping {
                timestamp_us: 123456,
                sequence: 7,
            },
        )
        .unwrap();
        let bytes = frame.encode_to_bytes().unwrap();
        let mut reader = std::io::Cursor::new(bytes.to_vec());
        let decoded = read_control_frame(&mut reader, |_ver, mtype, req_id, epoch| {
            assert_eq!(mtype, MessageType::Ping);
            assert_eq!(req_id, 42);
            assert_eq!(epoch, 3);
            Ok(())
        })
        .await
        .unwrap();
        let ping: pb::Ping = decoded.decode_proto().unwrap();
        assert_eq!(ping.sequence, 7);
    }

    #[test]
    fn stream_header_rejects_nonzero_v1_flags() {
        let mut raw = StreamHeader::new(ChannelId::SessionControl, 0).encode();
        raw[3] = 1;
        assert!(StreamHeader::decode(&raw).is_err());
    }

    #[tokio::test]
    async fn audio_control_qos_status_and_extended_reports_roundtrip() {
        let audio = ControlFrame::from_proto(
            MessageType::AudioControl,
            10,
            2,
            &pb::AudioControl {
                enabled: true,
                muted: false,
                reason: "low_bw".into(),
                target_bitrate_kbps: 16,
                channels: 1,
                dtx: true,
                congestion_paused: true,
            },
        )
        .unwrap();
        let bytes = audio.encode_to_bytes().unwrap();
        let mut r = std::io::Cursor::new(bytes.to_vec());
        let dec = read_control_frame(&mut r, |_, mt, _, ep| {
            assert_eq!(mt, MessageType::AudioControl);
            assert_eq!(ep, 2);
            Ok(())
        })
        .await
        .unwrap();
        let ac: pb::AudioControl = dec.decode_proto().unwrap();
        assert_eq!(ac.target_bitrate_kbps, 16);
        assert_eq!(ac.channels, 1);
        assert!(ac.dtx);
        assert!(ac.congestion_paused);

        let qos = ControlFrame::from_proto(
            MessageType::QosStatus,
            11,
            2,
            &pb::QosStatus {
                effective_width: 640,
                effective_height: 360,
                effective_fps: 5,
                effective_bitrate_kbps: 120,
                degraded: true,
                low_bandwidth_mode: true,
                remote_file_budget_kbps: 0,
                audio_paused: true,
                audio_bitrate_kbps: 0,
                clipboard_throttled: true,
                reason: "congestion".into(),
            },
        )
        .unwrap();
        let qbytes = qos.encode_to_bytes().unwrap();
        let mut qr = std::io::Cursor::new(qbytes.to_vec());
        let qdec = read_control_frame(&mut qr, |_, mt, _, _| {
            assert_eq!(mt, MessageType::QosStatus);
            Ok(())
        })
        .await
        .unwrap();
        let qs: pb::QosStatus = qdec.decode_proto().unwrap();
        assert!(qs.low_bandwidth_mode);
        assert_eq!(qs.remote_file_budget_kbps, 0);
        assert!(qs.audio_paused);

        let sq = pb::SetQuality {
            preset_id: "control_first".into(),
            max_width: 640,
            max_height: 360,
            target_fps: 5,
            max_bitrate_kbps: 160,
            adaptive: true,
            degradation_policy: "control_first".into(),
            min_bitrate_kbps: 80,
            min_fps: 5,
        };
        let sqf = ControlFrame::from_proto(MessageType::SetQuality, 12, 2, &sq).unwrap();
        let sq_dec: pb::SetQuality = sqf.decode_proto().unwrap();
        assert_eq!(sq_dec.degradation_policy, "control_first");
        assert_eq!(sq_dec.min_bitrate_kbps, 80);
        assert_eq!(sq_dec.min_fps, 5);

        let rr = pb::ReceiverReport {
            report_timestamp_us: 99,
            config_id: 1,
            last_complete_frame_id: 42,
            rx_fps: 8.0,
            render_fps: 8.0,
            frame_loss_rate: 0.05,
            packet_loss_rate: 0.04,
            goodput_kbps: 180.0,
            decode_time_ms: 2.0,
            decode_queue_depth: 1,
            estimated_e2e_ms: 95.0,
            window_frame_loss_rate: 0.12,
            window_packet_loss_rate: 0.09,
            window_frames_received: 7,
            window_frames_dropped: 1,
            jitter_ms: 28.5,
            waiting_for_idr: true,
            stalled_ms: 420,
        };
        let rrf = ControlFrame::from_proto(MessageType::ReceiverReport, 13, 2, &rr).unwrap();
        let rr_dec: pb::ReceiverReport = rrf.decode_proto().unwrap();
        assert!(rr_dec.waiting_for_idr);
        assert_eq!(rr_dec.stalled_ms, 420);
        assert_eq!(rr_dec.window_frames_dropped, 1);
    }
}
