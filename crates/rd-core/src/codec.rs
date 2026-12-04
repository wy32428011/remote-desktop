use serde::{Deserialize, Serialize};

pub const MIN_VIDEO_BITRATE_KBPS: u32 = 80;
pub const MAX_VIDEO_BITRATE_KBPS: u32 = 100_000;
pub const MIN_VIDEO_FPS: u32 = 5;
pub const MAX_VIDEO_FPS: u32 = 240;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DegradationPolicy {
    #[default]
    Balanced,
    ControlFirst,
    LowBandwidth,
    Clarity,
}

impl DegradationPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Balanced => "balanced",
            Self::ControlFirst => "control_first",
            Self::LowBandwidth => "low_bandwidth",
            Self::Clarity => "clarity",
        }
    }

    pub fn from_str_opt(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "control_first" | "control" | "survival" => Self::ControlFirst,
            "low_bandwidth" | "low_bw" | "narrow" => Self::LowBandwidth,
            "clarity" | "crisp" | "sharp" => Self::Clarity,
            _ => Self::Balanced,
        }
    }
}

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionPreset {
    /// Use host active display native resolution (0x0 sentinel, capped at 3840x2160).
    #[default]
    Native,
    Uhd4k,
    Qhd2k,
    Fhd1080,
    Hd900,
    Hd720,
    Sd540,
    Sd480,
    Sd360,
}

impl ResolutionPreset {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Uhd4k => "2160p",
            Self::Qhd2k => "1440p",
            Self::Fhd1080 => "1080p",
            Self::Hd900 => "900p",
            Self::Hd720 => "720p",
            Self::Sd540 => "540p",
            Self::Sd480 => "480p",
            Self::Sd360 => "360p",
        }
    }

    pub fn from_str_opt(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "2160p" | "4k" | "3840x2160" => Self::Uhd4k,
            "1440p" | "2k" | "2560x1440" => Self::Qhd2k,
            "1080p" | "fhd" | "1920x1080" => Self::Fhd1080,
            "900p" | "1600x900" => Self::Hd900,
            "720p" | "hd" | "1280x720" => Self::Hd720,
            "540p" | "960x540" => Self::Sd540,
            "480p" | "854x480" => Self::Sd480,
            "360p" | "640x360" => Self::Sd360,
            _ => Self::Native,
        }
    }

    /// Returns `(max_width, max_height)` where `(0, 0)` means "fit host native resolution".
    pub fn dimensions(self) -> (u32, u32) {
        match self {
            Self::Native => (0, 0),
            Self::Uhd4k => (3840, 2160),
            Self::Qhd2k => (2560, 1440),
            Self::Fhd1080 => (1920, 1080),
            Self::Hd900 => (1600, 900),
            Self::Hd720 => (1280, 720),
            Self::Sd540 => (960, 540),
            Self::Sd480 => (854, 480),
            Self::Sd360 => (640, 360),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum VideoQualityLevel {
    ControlFirst,
    Low,
    Standard,
    #[default]
    High,
    Ultra,
    CrispText,
}

impl VideoQualityLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ControlFirst => "control_first",
            Self::Low => "low",
            Self::Standard => "standard",
            Self::High => "high",
            Self::Ultra => "ultra",
            Self::CrispText => "crisp",
        }
    }

    pub fn from_str_opt(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "control_first" | "low_bandwidth" | "survival" => Self::ControlFirst,
            "low" | "saving" | "ultra_low" => Self::Low,
            "standard" | "balanced" | "smooth" => Self::Standard,
            "ultra" | "super" => Self::Ultra,
            "crisp" | "crisp_text" | "lossless" | "lossless_text" => Self::CrispText,
            _ => Self::High,
        }
    }

    /// Baseline `(initial_kbps, target_max_kbps)` for 1920x1080 @ 60fps.
    pub fn base_1080p60_kbps(self) -> (u32, u32) {
        match self {
            Self::ControlFirst => (1_000, 1_600),
            Self::Low => (1_500, 2_500),
            Self::Standard => (4_500, 6_000),
            Self::High => (8_000, 12_000),
            Self::Ultra => (14_000, 22_000),
            Self::CrispText => (20_000, 35_000),
        }
    }

    /// Computes resolution- and frame-rate-scaled `(initial_kbps, target_max_kbps)` so
    /// independent Resolution / Quality / FPS choices yield crisp text without wasting bandwidth,
    /// while supporting ultra-low-bandwidth survival floors down to 80 kbps / 5 fps.
    pub fn bitrate_for(self, width: u32, height: u32, fps: u32) -> (u32, u32) {
        let w = if width == 0 { 1920 } else { width.clamp(320, 3840) };
        let h = if height == 0 { 1080 } else { height.clamp(240, 2160) };
        let f = fps.clamp(MIN_VIDEO_FPS, MAX_VIDEO_FPS);
        let (base_init, base_max) = self.base_1080p60_kbps();

        let area_ratio = ((w as f64 * h as f64) / (1920.0 * 1080.0)).clamp(0.08, 4.5);
        let fps_ratio = (f as f64 / 60.0).clamp(0.08, 2.5);
        let scale = area_ratio.powf(0.75) * fps_ratio.powf(0.55);

        let init = ((base_init as f64 * scale).round() as u32)
            .clamp(MIN_VIDEO_BITRATE_KBPS, 80_000);
        let max = ((base_max as f64 * scale).round() as u32)
            .clamp(init.max(120), MAX_VIDEO_BITRATE_KBPS);
        (init, max)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityPresetId {
    ControlFirst,      // 360p8  (80-220 kbps, control priority)
    LowBandwidth,      // 480p12 (200-450 kbps, narrow link)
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
            Self::ControlFirst => "control_first",
            Self::LowBandwidth => "low_bandwidth",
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

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "control_first" | "survival" => Some(Self::ControlFirst),
            "low_bandwidth" | "low_bw" => Some(Self::LowBandwidth),
            "ultra_low" | "540p15" => Some(Self::UltraLowBandwidth),
            "smooth" | "720p30" => Some(Self::Smooth),
            "balanced" | "1080p30" => Some(Self::Balanced),
            "hd60" | "1080p60" => Some(Self::Hd60),
            "2k60" | "1440p60" => Some(Self::Uhd2k60),
            "2k144" | "1440p144" => Some(Self::HighRefresh144),
            "4k60" | "2160p60" => Some(Self::Uhd4k60),
            "4k120" | "2160p120" => Some(Self::Uhd4k120),
            _ => None,
        }
    }

    pub fn degradation_policy(self) -> DegradationPolicy {
        match self {
            Self::ControlFirst => DegradationPolicy::ControlFirst,
            Self::LowBandwidth | Self::UltraLowBandwidth => DegradationPolicy::LowBandwidth,
            _ => DegradationPolicy::Balanced,
        }
    }

    pub fn target_spec(self) -> (u32, u32, u32, u32, u32) {
        // (width, height, fps, initial_kbps, max_kbps)
        match self {
            Self::ControlFirst => (640, 360, 8, 120, 220),
            Self::LowBandwidth => (854, 480, 12, 250, 450),
            Self::UltraLowBandwidth => (960, 540, 15, 450, 900),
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

    #[test]
    fn independent_resolution_quality_fps_bitrate_scaling() {
        assert_eq!(ResolutionPreset::from_str_opt("native").dimensions(), (0, 0));
        assert_eq!(ResolutionPreset::from_str_opt("1440p").dimensions(), (2560, 1440));
        assert_eq!(ResolutionPreset::from_str_opt("900p").dimensions(), (1600, 900));

        let (_, br_720_30_std) = VideoQualityLevel::Standard.bitrate_for(1280, 720, 30);
        let (_, br_1080_60_high) = VideoQualityLevel::High.bitrate_for(1920, 1080, 60);
        let (_, br_1440_60_high) = VideoQualityLevel::High.bitrate_for(2560, 1440, 60);
        let (_, br_1440_60_crisp) = VideoQualityLevel::CrispText.bitrate_for(2560, 1440, 60);

        assert!(br_720_30_std < br_1080_60_high);
        assert!(br_1080_60_high < br_1440_60_high);
        assert!(br_1440_60_high < br_1440_60_crisp);
    }

    #[test]
    fn ultra_low_bandwidth_presets_and_floors_work_down_to_80kbps_5fps() {
        assert_eq!(ResolutionPreset::from_str_opt("360p").dimensions(), (640, 360));
        assert_eq!(ResolutionPreset::from_str_opt("480p").dimensions(), (854, 480));
        assert_eq!(
            VideoQualityLevel::from_str_opt("control_first"),
            VideoQualityLevel::ControlFirst
        );
        assert_eq!(
            DegradationPolicy::from_str_opt("control_first"),
            DegradationPolicy::ControlFirst
        );

        let (init_cf, max_cf) = VideoQualityLevel::ControlFirst.bitrate_for(640, 360, 5);
        assert_eq!(init_cf, MIN_VIDEO_BITRATE_KBPS);
        assert!(max_cf <= 200);

        let (w, h, fps, init_k, max_k) = QualityPresetId::ControlFirst.target_spec();
        assert_eq!((w, h, fps), (640, 360, 8));
        assert!(init_k >= MIN_VIDEO_BITRATE_KBPS && max_k <= 300);

        let (lw, lh, lfps, linit, lmax) = QualityPresetId::LowBandwidth.target_spec();
        assert_eq!((lw, lh, lfps), (854, 480, 12));
        assert!(linit <= 300 && lmax <= 500);
        assert_eq!(
            QualityPresetId::from_str_opt("low_bandwidth"),
            Some(QualityPresetId::LowBandwidth)
        );
    }
}

