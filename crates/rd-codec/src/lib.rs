//! Video encoding abstraction (PAL) with GPU HLSL BT.709 color pipeline,
//! Media Foundation Hardware H.264 / HEVC / AV1 probing & encoding, and software fallback.

pub mod nv12;

#[cfg(target_os = "windows")]
pub mod hlsl_csc;
#[cfg(target_os = "windows")]
pub mod windows_mft;

use bytes::Bytes;
use rd_capture::CapturedFrame;
#[cfg(not(target_os = "windows"))]
use rd_core::{RdError, SurfaceFormat};
use rd_core::{CodecProfile, Result, VideoCodec};
use rd_protocol::VIDEO_FLAG_KEYFRAME;

pub const MIN_VIDEO_BITRATE_KBPS: u32 = 80;
pub const MAX_VIDEO_BITRATE_KBPS: u32 = 120_000;
pub const LOW_BITRATE_CBR_THRESHOLD_KBPS: u32 = 1_500;
pub const STILL_REFINE_MIN_BITRATE_KBPS: u32 = 2_500;
pub const DEFAULT_GOP_SECONDS: u32 = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderConfig {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub target_fps: u32,
    pub bitrate_kbps: u32,
    pub full_range: bool,
    pub low_latency: bool,
    pub gop_seconds: u32,
    pub allow_hardware: bool,
}

impl EncoderConfig {
    pub fn new(codec: VideoCodec, width: u32, height: u32, target_fps: u32, bitrate_kbps: u32) -> Self {
        Self {
            codec,
            width,
            height,
            target_fps: target_fps.max(1),
            bitrate_kbps: bitrate_kbps.clamp(MIN_VIDEO_BITRATE_KBPS, MAX_VIDEO_BITRATE_KBPS),
            full_range: false,
            low_latency: true,
            gop_seconds: DEFAULT_GOP_SECONDS,
            allow_hardware: true,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct EncodeRequest {
    pub force_keyframe: bool,
    pub still_refine: bool,
}

#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub codec: VideoCodec,
    pub data: Bytes,
    pub parameter_sets: Bytes,
    pub width: u32,
    pub height: u32,
    pub is_keyframe: bool,
    pub flags: u16,
    pub profile_level: [u8; 3],
    pub capture_ts_us: u64,
    pub encode_us: u32,
}

impl EncodedFrame {
    pub fn wire_flags(&self) -> u16 {
        let mut f = self.flags;
        if self.is_keyframe {
            f |= VIDEO_FLAG_KEYFRAME;
        } else {
            f &= !VIDEO_FLAG_KEYFRAME;
        }
        f
    }
}

pub trait VideoEncoder: Send {
    fn encoder_name(&self) -> &str;
    fn active_codec(&self) -> VideoCodec {
        self.config().codec
    }
    fn config(&self) -> EncoderConfig;
    fn is_hardware(&self) -> bool;
    fn current_parameter_sets(&self) -> Bytes;
    fn set_bitrate(&mut self, bitrate_kbps: u32) -> Result<()>;
    fn set_still_refine_enabled(&mut self, _enabled: bool) {}
    fn still_refine_enabled(&self) -> bool {
        true
    }
    fn reconfigure(&mut self, config: EncoderConfig) -> Result<()>;
    fn encode_ex(&mut self, frame: &CapturedFrame, req: EncodeRequest) -> Result<Option<EncodedFrame>>;
    fn drain_pending(&mut self) -> Result<Option<EncodedFrame>> {
        Ok(None)
    }
}

pub fn probe_encode_capabilities() -> Vec<CodecProfile> {
    #[cfg(target_os = "windows")]
    {
        windows_mft::probe_encode_capabilities()
    }
    #[cfg(not(target_os = "windows"))]
    {
        vec![CodecProfile {
            codec: VideoCodec::H264,
            profile: "main".into(),
            width: 1920,
            height: 1080,
            fps: 30,
            surface: SurfaceFormat::Nv12,
            hardware: false,
        }]
    }
}

pub fn create_video_encoder(config: EncoderConfig) -> Result<Box<dyn VideoEncoder>> {
    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(windows_mft::MfVideoEncoder::new(config)?))
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = config;
        Err(RdError::Codec("非 Windows 平台暂未配置硬件编码器".into()))
    }
}
