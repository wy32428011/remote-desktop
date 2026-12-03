use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    H264,
    #[serde(alias = "h265")]
    Hevc,
    Av1,
}

impl VideoCodec {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::Hevc => "hevc",
            Self::Av1 => "av1",
        }
    }

    pub fn from_wire_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "h264" | "avc" | "avc1" => Some(Self::H264),
            "hevc" | "h265" | "hvc1" => Some(Self::Hevc),
            "av1" | "av01" => Some(Self::Av1),
            _ => None,
        }
    }

    /// Negotiation preference order in V1.0 (H.264 first for broadest compatibility,
    /// HEVC second for bandwidth efficiency, AV1 third).
    pub fn priority_rank(self) -> u8 {
        match self {
            Self::H264 => 3,
            Self::Hevc => 2,
            Self::Av1 => 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SurfaceFormat {
    #[default]
    Nv12,
    Bgra8,
}

impl SurfaceFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nv12 => "nv12",
            Self::Bgra8 => "bgra8",
        }
    }

    pub fn from_wire_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "bgra8" | "bgra" => Self::Bgra8,
            _ => Self::Nv12,
        }
    }
}

/// A concrete codec capability combination that actually passed hardware/software probing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodecProfile {
    pub codec: VideoCodec,
    pub profile: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub surface: SurfaceFormat,
    pub hardware: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityManifest {
    pub video_encode: Vec<CodecProfile>,
    pub video_decode: Vec<CodecProfile>,
    pub hdr: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityPresetId {
    UltraLowBandwidth, // 540p15
    Smooth,            // 720p30
    Balanced,          // 1080p30
    Hd60,              // 1080p60
    Uhd2k60,           // 1440p60
    HighRefresh144,    // 1440p144 (extended target)
    Uhd4k60,           // 2160p60 (V1.0 special target)
    Uhd4k120,          // 2160p120 (extended verification target)
}

impl QualityPresetId {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UltraLowBandwidth => "ultra_low",
            Self::Smooth => "smooth",
            Self::Balanced => "balanced",
            Self::Hd60 => "hd60",
            Self::Uhd2k60 => "2k60",
            Self::HighRefresh144 => "2k144",
            Self::Uhd4k60 => "4k60",
            Self::Uhd4k120 => "4k120",
        }
    }

    pub fn target_spec(self) -> (u32, u32, u32, u32, u32) {
        // (width, height, fps, initial_kbps, max_kbps)
        match self {
            Self::UltraLowBandwidth => (960, 540, 15, 600, 1000),
            Self::Smooth => (1280, 720, 30, 1500, 3000),
            Self::Balanced => (1920, 1080, 30, 4000, 6000),
            Self::Hd60 => (1920, 1080, 60, 6000, 15000),
            Self::Uhd2k60 => (2560, 1440, 60, 12000, 25000),
            Self::HighRefresh144 => (2560, 1440, 144, 25000, 60000),
            Self::Uhd4k60 => (3840, 2160, 60, 25000, 50000),
            Self::Uhd4k120 => (3840, 2160, 120, 50000, 100000),
        }
    }
}

/// Negotiates a concrete mutually supported `(encode_profile, decode_profile)` pair.
///
/// Per spec section 6.4: never stitches independent max width/height/fps across unrelated entries;
/// only selects from full profile combinations mutually supported by host encoder and client decoder.
pub fn negotiate_video_profile(
    host_encode: &[CodecProfile],
    client_decode: &[CodecProfile],
    preferred_codec: Option<VideoCodec>,
    max_width: u32,
    max_height: u32,
    max_fps: u32,
) -> Option<CodecProfile> {
    let mut candidates: Vec<&CodecProfile> = Vec::new();
    for enc in host_encode {
        if enc.width > max_width || enc.height > max_height {
            continue;
        }
        let compatible_decode = client_decode.iter().any(|dec| {
            dec.codec == enc.codec
                && dec.surface == enc.surface
                && dec.width >= enc.width
                && dec.height >= enc.height
                && dec.fps >= enc.fps.min(max_fps)
        });
        if compatible_decode {
            candidates.push(enc);
        }
    }

    if candidates.is_empty() {
        return None;
    }

    candidates.sort_by_key(|p| {
        let preferred_bonus = match preferred_codec {
            Some(c) if p.codec == c => 1u8,
            _ => 0u8,
        };
        let hw_bonus = if p.hardware { 1u8 } else { 0u8 };
        let codec_rank = p.codec.priority_rank();
        let pixels = p.width as u64 * p.height as u64;
        let fps = p.fps.min(max_fps) as u64;
        (
            std::cmp::Reverse(hw_bonus),
            std::cmp::Reverse(preferred_bonus),
            std::cmp::Reverse(pixels),
            std::cmp::Reverse(fps),
            std::cmp::Reverse(codec_rank),
        )
    });

    let mut chosen = candidates[0].clone();
    chosen.fps = chosen.fps.min(max_fps).max(1);
    Some(chosen)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiates_only_complete_matching_profiles() {
        // Host supports 1080p60 H264 and 4K60 HEVC; client supports 4K60 AV1 and 1080p60 H264 only.
        // Must NOT stitch 4K60 from AV1 with HEVC.
        let host = vec![
            CodecProfile {
                codec: VideoCodec::H264,
                profile: "high".into(),
                width: 1920,
                height: 1080,
                fps: 60,
                surface: SurfaceFormat::Nv12,
                hardware: true,
            },
            CodecProfile {
                codec: VideoCodec::Hevc,
                profile: "main".into(),
                width: 3840,
                height: 2160,
                fps: 60,
                surface: SurfaceFormat::Nv12,
                hardware: true,
            },
        ];
        let client = vec![
            CodecProfile {
                codec: VideoCodec::H264,
                profile: "high".into(),
                width: 1920,
                height: 1080,
                fps: 60,
                surface: SurfaceFormat::Nv12,
                hardware: true,
            },
            CodecProfile {
                codec: VideoCodec::Av1,
                profile: "main".into(),
                width: 3840,
                height: 2160,
                fps: 60,
                surface: SurfaceFormat::Nv12,
                hardware: true,
            },
        ];

        let chosen = negotiate_video_profile(&host, &client, Some(VideoCodec::Hevc), 3840, 2160, 60)
            .expect("should fall back to mutually supported H264 1080p60");
        assert_eq!(chosen.codec, VideoCodec::H264);
        assert_eq!(chosen.width, 1920);
        assert_eq!(chosen.height, 1080);
    }
}

