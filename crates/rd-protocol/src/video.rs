use bytes::{BufMut, Bytes, BytesMut};
use rd_core::{RdError, Result};
use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use crate::constants::{ChannelId, PROTOCOL_VERSION_U8, VIDEO_HEADER_SIZE};

pub const VIDEO_FLAG_KEYFRAME: u16 = 1 << 0;
pub const VIDEO_FLAG_STILL_REFINE: u16 = 1 << 1;
pub const VIDEO_FLAG_FULL_RANGE: u16 = 1 << 2;
pub const VIDEO_FLAG_HDR: u16 = 1 << 3;
pub const VIDEO_FLAGS_V1_MASK: u16 =
    VIDEO_FLAG_KEYFRAME | VIDEO_FLAG_STILL_REFINE | VIDEO_FLAG_FULL_RANGE | VIDEO_FLAG_HDR;

/// 36-byte network-byte-order video fragment header (spec section 5.5):
/// - version(1), channel(1), flags(2), session_epoch(4),
/// - frame_id(8), capture_timestamp(8), config_id(4),
/// - fragment_index(2), fragment_count(2), frame_size(4)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoFragmentHeader {
    pub version: u8,
    pub channel: u8,
    pub flags: u16,
    pub session_epoch: u32,
    pub frame_id: u64,
    pub capture_timestamp: u64,
    pub config_id: u32,
    pub fragment_index: u16,
    pub fragment_count: u16,
    pub frame_size: u32,
}

impl VideoFragmentHeader {
    pub fn is_keyframe(&self) -> bool {
        (self.flags & VIDEO_FLAG_KEYFRAME) != 0
    }

    pub fn is_still_refine(&self) -> bool {
        (self.flags & VIDEO_FLAG_STILL_REFINE) != 0
    }

    pub fn encode(&self) -> [u8; VIDEO_HEADER_SIZE] {
        let mut buf = [0u8; VIDEO_HEADER_SIZE];
        buf[0] = self.version;
        buf[1] = self.channel;
        buf[2..4].copy_from_slice(&self.flags.to_be_bytes());
        buf[4..8].copy_from_slice(&self.session_epoch.to_be_bytes());
        buf[8..16].copy_from_slice(&self.frame_id.to_be_bytes());
        buf[16..24].copy_from_slice(&self.capture_timestamp.to_be_bytes());
        buf[24..28].copy_from_slice(&self.config_id.to_be_bytes());
        buf[28..30].copy_from_slice(&self.fragment_index.to_be_bytes());
        buf[30..32].copy_from_slice(&self.fragment_count.to_be_bytes());
        buf[32..36].copy_from_slice(&self.frame_size.to_be_bytes());
        buf
    }

    pub fn decode(raw: &[u8]) -> Result<Self> {
        if raw.len() < VIDEO_HEADER_SIZE {
            return Err(RdError::Protocol(format!(
                "视频分片头长度不足 36 字节: {}",
                raw.len()
            )));
        }
        let version = raw[0];
        if version != PROTOCOL_VERSION_U8 {
            return Err(RdError::Protocol(format!("不支持的视频协议版本: {version}")));
        }
        let channel = raw[1];
        if channel != ChannelId::Video as u8 {
            return Err(RdError::Protocol(format!("非法的视频通道号: {channel}")));
        }
        let flags = u16::from_be_bytes([raw[2], raw[3]]);
        if (flags & !VIDEO_FLAGS_V1_MASK) != 0 {
            return Err(RdError::Protocol(format!(
                "V1 未协商的视频扩展标志位必须为 0: 0x{flags:04x}"
            )));
        }
        let session_epoch = u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]);
        let frame_id = u64::from_be_bytes([
            raw[8], raw[9], raw[10], raw[11], raw[12], raw[13], raw[14], raw[15],
        ]);
        let capture_timestamp = u64::from_be_bytes([
            raw[16], raw[17], raw[18], raw[19], raw[20], raw[21], raw[22], raw[23],
        ]);
        let config_id = u32::from_be_bytes([raw[24], raw[25], raw[26], raw[27]]);
        let fragment_index = u16::from_be_bytes([raw[28], raw[29]]);
        let fragment_count = u16::from_be_bytes([raw[30], raw[31]]);
        let frame_size = u32::from_be_bytes([raw[32], raw[33], raw[34], raw[35]]);

        if fragment_count == 0 || fragment_index >= fragment_count {
            return Err(RdError::Protocol(format!(
                "非法视频分片索引: {fragment_index}/{fragment_count}"
            )));
        }
        if frame_size == 0 {
            return Err(RdError::Protocol("视频帧长度不能为 0".into()));
        }

        Ok(Self {
            version,
            channel,
            flags,
            session_epoch,
            frame_id,
            capture_timestamp,
            config_id,
            fragment_index,
            fragment_count,
            frame_size,
        })
    }
}

pub struct VideoFragmenter;

impl VideoFragmenter {
    /// Fragments an encoded frame into datagram packets bounded by `max_datagram_size` (which includes the 36B header).
    /// Returns `Err` if `max_datagram_size <= 36` or frame would exceed `u16::MAX` fragments.
    pub fn fragment_for_datagram(
        session_epoch: u32,
        config_id: u32,
        frame_id: u64,
        capture_timestamp: u64,
        flags: u16,
        frame_bytes: &[u8],
        max_datagram_size: usize,
    ) -> Result<Vec<Bytes>> {
        if max_datagram_size <= VIDEO_HEADER_SIZE {
            return Err(RdError::Network(format!(
                "Datagram 上限 {max_datagram_size} <= 36B 视频头，无法发送视频数据报"
            )));
        }
        if frame_bytes.is_empty() || frame_bytes.len() > u32::MAX as usize {
            return Err(RdError::Protocol("视频帧大小无效".into()));
        }

        let max_payload = max_datagram_size - VIDEO_HEADER_SIZE;
        let frag_count = frame_bytes.len().div_ceil(max_payload);
        if frag_count > u16::MAX as usize {
            return Err(RdError::Protocol("视频帧分片数超过 u16::MAX".into()));
        }

        let mut packets = Vec::with_capacity(frag_count);
        for (idx, chunk) in frame_bytes.chunks(max_payload).enumerate() {
            let hdr = VideoFragmentHeader {
                version: PROTOCOL_VERSION_U8,
                channel: ChannelId::Video as u8,
                flags: flags & VIDEO_FLAGS_V1_MASK,
                session_epoch,
                frame_id,
                capture_timestamp,
                config_id,
                fragment_index: idx as u16,
                fragment_count: frag_count as u16,
                frame_size: frame_bytes.len() as u32,
            };
            let mut pkt = BytesMut::with_capacity(VIDEO_HEADER_SIZE + chunk.len());
            pkt.extend_from_slice(&hdr.encode());
            pkt.put_slice(chunk);
            packets.push(pkt.freeze());
        }
        Ok(packets)
    }

    /// Encapsulates a single complete encoded frame for a dedicated unidirectional short QUIC stream
    /// (`fragment_index = 0`, `fragment_count = 1`).
    pub fn encode_single_stream_frame(
        session_epoch: u32,
        config_id: u32,
        frame_id: u64,
        capture_timestamp: u64,
        flags: u16,
        frame_bytes: &[u8],
    ) -> Result<Bytes> {
        if frame_bytes.is_empty() || frame_bytes.len() > u32::MAX as usize {
            return Err(RdError::Protocol("单流视频帧大小无效".into()));
        }
        let hdr = VideoFragmentHeader {
            version: PROTOCOL_VERSION_U8,
            channel: ChannelId::Video as u8,
            flags: flags & VIDEO_FLAGS_V1_MASK,
            session_epoch,
            frame_id,
            capture_timestamp,
            config_id,
            fragment_index: 0,
            fragment_count: 1,
            frame_size: frame_bytes.len() as u32,
        };
        let mut out = BytesMut::with_capacity(VIDEO_HEADER_SIZE + frame_bytes.len());
        out.extend_from_slice(&hdr.encode());
        out.put_slice(frame_bytes);
        Ok(out.freeze())
    }
}

#[derive(Debug, Clone)]
pub struct ReassembledVideoFrame {
    pub session_epoch: u32,
    pub config_id: u32,
    pub frame_id: u64,
    pub capture_timestamp: u64,
    pub flags: u16,
    pub data: Bytes,
}

#[derive(Debug, Clone, Copy)]
pub struct ReassemblerConfig {
    pub max_total_bytes: usize,
    pub max_active_frames: usize,
    pub max_frame_bytes: usize,
    pub max_fragments: u16,
    pub max_wait: Duration,
}

impl Default for ReassemblerConfig {
    fn default() -> Self {
        Self {
            max_total_bytes: 16 * 1024 * 1024,
            max_active_frames: 8,
            max_frame_bytes: 4 * 1024 * 1024,
            max_fragments: 2048,
            max_wait: Duration::from_millis(120),
        }
    }
}

#[derive(Debug)]
struct PendingFrame {
    header: VideoFragmentHeader,
    chunks: BTreeMap<u16, Bytes>,
    received_bytes: usize,
    created_at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FrameKey {
    session_epoch: u32,
    config_id: u32,
    frame_id: u64,
}

/// Bounded per-session video fragment reassembler enforcing spec section 5.5 security/memory limits.
pub struct VideoReassembler {
    cfg: ReassemblerConfig,
    active_epoch: u32,
    active_config_id: u32,
    pending: HashMap<FrameKey, PendingFrame>,
    total_buffered_bytes: usize,
    pub dropped_incomplete_frames: u64,
    pub rejected_malformed_packets: u64,
}

impl VideoReassembler {
    pub fn new(cfg: ReassemblerConfig) -> Self {
        Self {
            cfg,
            active_epoch: 0,
            active_config_id: 0,
            pending: HashMap::new(),
            total_buffered_bytes: 0,
            dropped_incomplete_frames: 0,
            rejected_malformed_packets: 0,
        }
    }

    pub fn set_active_epoch_and_config(&mut self, epoch: u32, config_id: u32) {
        if epoch != self.active_epoch || config_id != self.active_config_id {
            self.active_epoch = epoch;
            self.active_config_id = config_id;
            self.clear();
        }
    }

    pub fn clear(&mut self) {
        self.pending.clear();
        self.total_buffered_bytes = 0;
    }

    /// Expires stale incomplete frames. Returns the number of frames dropped due to timeout.
    pub fn purge_expired(&mut self) -> u64 {
        let now = Instant::now();
        let max_wait = self.cfg.max_wait;
        let mut expired_keys = Vec::new();
        for (k, v) in &self.pending {
            if now.duration_since(v.created_at) > max_wait {
                expired_keys.push(*k);
            }
        }
        let dropped = expired_keys.len() as u64;
        for k in expired_keys {
            if let Some(removed) = self.pending.remove(&k) {
                self.total_buffered_bytes = self
                    .total_buffered_bytes
                    .saturating_sub(removed.received_bytes);
            }
        }
        self.dropped_incomplete_frames += dropped;
        dropped
    }

    /// Feeds one datagram or single-stream frame packet into the reassembler.
    pub fn push_packet(&mut self, raw: &[u8]) -> Result<Option<ReassembledVideoFrame>> {
        self.purge_expired();

        let hdr = match VideoFragmentHeader::decode(raw) {
            Ok(h) => h,
            Err(e) => {
                self.rejected_malformed_packets += 1;
                return Err(e);
            }
        };

        if self.active_epoch != 0 && hdr.session_epoch != self.active_epoch {
            self.rejected_malformed_packets += 1;
            return Err(RdError::Protocol(format!(
                "拒绝旧会话代数视频分片: got={}, active={}",
                hdr.session_epoch, self.active_epoch
            )));
        }
        if self.active_config_id != 0 && hdr.config_id != self.active_config_id {
            return Ok(None);
        }

        let payload = &raw[VIDEO_HEADER_SIZE..];
        if payload.is_empty() {
            self.rejected_malformed_packets += 1;
            return Err(RdError::Protocol("视频分片载荷为空".into()));
        }
        if hdr.frame_size as usize > self.cfg.max_frame_bytes {
            self.rejected_malformed_packets += 1;
            return Err(RdError::Protocol(format!(
                "单帧声明大小 {} 超出上限 {}",
                hdr.frame_size, self.cfg.max_frame_bytes
            )));
        }
        if hdr.fragment_count > self.cfg.max_fragments {
            self.rejected_malformed_packets += 1;
            return Err(RdError::Protocol(format!(
                "分片数量 {} 超出上限 {}",
                hdr.fragment_count, self.cfg.max_fragments
            )));
        }

        // Fast path: single-fragment frame
        if hdr.fragment_count == 1 {
            if payload.len() != hdr.frame_size as usize {
                self.rejected_malformed_packets += 1;
                return Err(RdError::Protocol(format!(
                    "单片帧长度不匹配: payload={}, frame_size={}",
                    payload.len(),
                    hdr.frame_size
                )));
            }
            return Ok(Some(ReassembledVideoFrame {
                session_epoch: hdr.session_epoch,
                config_id: hdr.config_id,
                frame_id: hdr.frame_id,
                capture_timestamp: hdr.capture_timestamp,
                flags: hdr.flags,
                data: Bytes::copy_from_slice(payload),
            }));
        }

        let key = FrameKey {
            session_epoch: hdr.session_epoch,
            config_id: hdr.config_id,
            frame_id: hdr.frame_id,
        };

        // Enforce active frames limit (evict oldest if needed)
        if !self.pending.contains_key(&key) {
            if self.pending.len() >= self.cfg.max_active_frames {
                if let Some((oldest_key, _)) = self
                    .pending
                    .iter()
                    .min_by_key(|(_, v)| v.created_at)
                    .map(|(k, v)| (*k, v.created_at))
                {
                    if let Some(evicted) = self.pending.remove(&oldest_key) {
                        self.total_buffered_bytes = self
                            .total_buffered_bytes
                            .saturating_sub(evicted.received_bytes);
                        self.dropped_incomplete_frames += 1;
                    }
                }
            }

            if self.total_buffered_bytes + payload.len() > self.cfg.max_total_bytes {
                self.rejected_malformed_packets += 1;
                return Err(RdError::Protocol("视频重组总内存达到上限".into()));
            }

            self.pending.insert(
                key,
                PendingFrame {
                    header: hdr,
                    chunks: BTreeMap::new(),
                    received_bytes: 0,
                    created_at: Instant::now(),
                },
            );
        }

        let entry = self.pending.get_mut(&key).unwrap();
        // Verify metadata consistency across fragments of the same frame
        if entry.header.fragment_count != hdr.fragment_count
            || entry.header.frame_size != hdr.frame_size
            || entry.header.flags != hdr.flags
            || entry.header.capture_timestamp != hdr.capture_timestamp
        {
            self.rejected_malformed_packets += 1;
            let removed = self.pending.remove(&key).unwrap();
            self.total_buffered_bytes = self
                .total_buffered_bytes
                .saturating_sub(removed.received_bytes);
            self.dropped_incomplete_frames += 1;
            return Err(RdError::Protocol("同一帧分片元数据不一致".into()));
        }

        if entry.chunks.contains_key(&hdr.fragment_index) {
            return Ok(None);
        }

        if self.total_buffered_bytes + payload.len() > self.cfg.max_total_bytes
            || entry.received_bytes + payload.len() > hdr.frame_size as usize
        {
            self.rejected_malformed_packets += 1;
            let removed = self.pending.remove(&key).unwrap();
            self.total_buffered_bytes = self
                .total_buffered_bytes
                .saturating_sub(removed.received_bytes);
            self.dropped_incomplete_frames += 1;
            return Err(RdError::Protocol("视频分片累计大小越界".into()));
        }

        entry
            .chunks
            .insert(hdr.fragment_index, Bytes::copy_from_slice(payload));
        entry.received_bytes += payload.len();
        self.total_buffered_bytes += payload.len();

        if entry.chunks.len() == hdr.fragment_count as usize {
            let completed = self.pending.remove(&key).unwrap();
            self.total_buffered_bytes = self
                .total_buffered_bytes
                .saturating_sub(completed.received_bytes);

            if completed.received_bytes != hdr.frame_size as usize {
                self.dropped_incomplete_frames += 1;
                return Err(RdError::Protocol(format!(
                    "重组帧总长不匹配: got={}, expected={}",
                    completed.received_bytes, hdr.frame_size
                )));
            }

            let mut assembled = BytesMut::with_capacity(hdr.frame_size as usize);
            for idx in 0..hdr.fragment_count {
                let chunk = completed.chunks.get(&idx).ok_or_else(|| {
                    RdError::Protocol("重组帧分片缺失".into())
                })?;
                assembled.extend_from_slice(chunk);
            }

            return Ok(Some(ReassembledVideoFrame {
                session_epoch: hdr.session_epoch,
                config_id: hdr.config_id,
                frame_id: hdr.frame_id,
                capture_timestamp: hdr.capture_timestamp,
                flags: hdr.flags,
                data: assembled.freeze(),
            }));
        }

        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_50kib_fragmentation_and_out_of_order_reassembly() {
        let frame_data: Vec<u8> = (0..51_200).map(|i| (i % 251) as u8).collect();
        let packets = VideoFragmenter::fragment_for_datagram(
            1,
            7,
            99,
            123_456_789,
            VIDEO_FLAG_KEYFRAME,
            &frame_data,
            1200,
        )
        .unwrap();

        // Spec section 5.5 example: 51200 / (1200 - 36) => ceil(51200 / 1164) = 44 fragments
        assert_eq!(packets.len(), 44);

        let mut reassembler = VideoReassembler::new(ReassemblerConfig::default());
        reassembler.set_active_epoch_and_config(1, 7);

        // Deliver in reverse order to test out-of-order reassembly
        let mut output = None;
        for pkt in packets.iter().rev() {
            if let Some(frame) = reassembler.push_packet(pkt).unwrap() {
                output = Some(frame);
            }
        }
        let frame = output.expect("reassembled frame");
        assert_eq!(frame.frame_id, 99);
        assert_eq!(frame.data.as_ref(), frame_data.as_slice());
    }

    #[test]
    fn rejects_malicious_flags_oversized_and_old_epoch() {
        let mut reassembler = VideoReassembler::new(ReassemblerConfig {
            max_frame_bytes: 1024,
            ..Default::default()
        });
        reassembler.set_active_epoch_and_config(5, 1);

        // Old epoch 4 rejected
        let old = VideoFragmenter::encode_single_stream_frame(4, 1, 1, 100, 0, &[1, 2, 3]).unwrap();
        assert!(reassembler.push_packet(&old).is_err());

        // Oversized frame_size rejected
        let big = VideoFragmenter::encode_single_stream_frame(5, 1, 2, 100, 0, &[7u8; 2048]).unwrap();
        assert!(reassembler.push_packet(&big).is_err());

        // Non-zero unnegotiated flag bit rejected
        let mut raw = VideoFragmenter::encode_single_stream_frame(5, 1, 3, 100, 0, &[1, 2, 3])
            .unwrap()
            .to_vec();
        raw[2] = 0x80; // high bit in flags
        assert!(reassembler.push_packet(&raw).is_err());
    }
}
