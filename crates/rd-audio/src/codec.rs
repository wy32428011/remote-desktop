use mousiki::{Application, Bandwidth, Bitrate, Channels, Decoder, Encoder};
use rd_core::{RdError, Result};

pub const OPUS_SAMPLE_RATE: u32 = 48_000;
pub const OPUS_CHANNELS: usize = 2;
pub const MIN_AUDIO_BITRATE_KBPS: u32 = 12;
pub const MAX_AUDIO_BITRATE_KBPS: u32 = 256;
pub const MONO_AUDIO_THRESHOLD_KBPS: u32 = 24;
pub const VOIP_STEREO_THRESHOLD_KBPS: u32 = 48;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpusTier {
    /// 12..=24 kbps: Pure SILK Mono (Wideband/Mediumband) with real In-Band LBRR FEC + DTX.
    VoipMonoSilk,
    /// 25..=48 kbps: Pure SILK Stereo (Wideband) with real In-Band LBRR FEC + DTX.
    /// Avoids mousiki 0.2.1's MODE_HYBRID stereo CELT band-overlap bug (celt/bands.rs:2559).
    VoipStereoSilk,
    /// >48 kbps: Fullband 48kHz LowDelay Stereo CELT with DTX for high-bandwidth desktop media.
    FullbandStereoCelt,
}

impl OpusTier {
    fn for_bitrate(bitrate_kbps: u32) -> Self {
        if bitrate_kbps <= MONO_AUDIO_THRESHOLD_KBPS {
            Self::VoipMonoSilk
        } else if bitrate_kbps <= VOIP_STEREO_THRESHOLD_KBPS {
            Self::VoipStereoSilk
        } else {
            Self::FullbandStereoCelt
        }
    }
}

fn build_opus_encoder(
    channels: Channels,
    application: Application,
    max_bw: Bandwidth,
    bitrate_kbps: u32,
) -> Result<Encoder> {
    let mut encoder = Encoder::new(OPUS_SAMPLE_RATE, channels, application)
        .map_err(|e| RdError::Audio(format!("初始化 Opus 编码器失败: {e:?}")))?;
    let bps = (bitrate_kbps.clamp(MIN_AUDIO_BITRATE_KBPS, MAX_AUDIO_BITRATE_KBPS) * 1000) as i32;
    let _ = encoder.set_bitrate(Bitrate::Bits(bps));
    let _ = encoder.set_inband_fec(true);
    let _ = encoder.set_packet_loss_perc(10);
    let _ = encoder.set_dtx(true);
    let _ = encoder.set_max_bandwidth(max_bw);
    Ok(encoder)
}

pub struct OpusAudioEncoder {
    mono_voip: Encoder,
    stereo_voip: Encoder,
    stereo_fullband: Encoder,
    mono_scratch: Vec<f32>,
    bitrate_kbps: u32,
    frame_ms: u32,
}

impl OpusAudioEncoder {
    pub fn new(bitrate_kbps: u32, frame_ms: u32) -> Result<Self> {
        if frame_ms != 10 && frame_ms != 20 {
            return Err(RdError::Audio(format!(
                "Opus 帧长仅支持 10ms 或 20ms，收到 {frame_ms}ms"
            )));
        }
        let clamped_kbps = bitrate_kbps.clamp(MIN_AUDIO_BITRATE_KBPS, MAX_AUDIO_BITRATE_KBPS);
        let mono_bw = if clamped_kbps <= 16 {
            Bandwidth::Mediumband
        } else {
            Bandwidth::Wideband
        };
        let mono_voip = build_opus_encoder(
            Channels::Mono,
            Application::Voip,
            mono_bw,
            clamped_kbps.min(MONO_AUDIO_THRESHOLD_KBPS),
        )?;
        let stereo_voip = build_opus_encoder(
            Channels::Stereo,
            Application::Voip,
            Bandwidth::Wideband,
            clamped_kbps.clamp(MONO_AUDIO_THRESHOLD_KBPS, VOIP_STEREO_THRESHOLD_KBPS),
        )?;
        let stereo_fullband = build_opus_encoder(
            Channels::Stereo,
            Application::LowDelay,
            Bandwidth::Fullband,
            clamped_kbps.max(VOIP_STEREO_THRESHOLD_KBPS),
        )?;
        let samples_per_ch = OPUS_SAMPLE_RATE as usize * frame_ms as usize / 1000;
        Ok(Self {
            mono_voip,
            stereo_voip,
            stereo_fullband,
            mono_scratch: vec![0.0f32; samples_per_ch],
            bitrate_kbps: clamped_kbps,
            frame_ms,
        })
    }

    pub fn samples_per_frame_interleaved(&self) -> usize {
        (OPUS_SAMPLE_RATE as usize * self.frame_ms as usize / 1000) * OPUS_CHANNELS
    }

    pub fn bitrate_kbps(&self) -> u32 {
        self.bitrate_kbps
    }

    pub fn is_mono_mode(&self) -> bool {
        matches!(OpusTier::for_bitrate(self.bitrate_kbps), OpusTier::VoipMonoSilk)
    }

    pub fn active_channels(&self) -> u8 {
        if self.is_mono_mode() {
            1
        } else {
            OPUS_CHANNELS as u8
        }
    }

    /// Returns true if an encoded Opus packet is a TOC-only DTX comfort-noise/silence frame (<= 2 bytes).
    pub fn is_dtx_packet(packet: &[u8]) -> bool {
        packet.len() <= 2
    }

    pub fn set_bitrate_kbps(&mut self, bitrate_kbps: u32) {
        let clamped = bitrate_kbps.clamp(MIN_AUDIO_BITRATE_KBPS, MAX_AUDIO_BITRATE_KBPS);
        let prev_tier = OpusTier::for_bitrate(self.bitrate_kbps);
        let next_tier = OpusTier::for_bitrate(clamped);
        self.bitrate_kbps = clamped;
        let bps = (clamped * 1000) as i32;
        match next_tier {
            OpusTier::VoipMonoSilk => {
                if prev_tier != next_tier {
                    let _ = self.mono_voip.reset_state();
                }
                let _ = self.mono_voip.set_bitrate(Bitrate::Bits(bps));
                let _ = self.mono_voip.set_max_bandwidth(if clamped <= 16 {
                    Bandwidth::Mediumband
                } else {
                    Bandwidth::Wideband
                });
            }
            OpusTier::VoipStereoSilk => {
                if prev_tier != next_tier {
                    let _ = self.stereo_voip.reset_state();
                }
                let _ = self.stereo_voip.set_bitrate(Bitrate::Bits(bps));
                let _ = self.stereo_voip.set_max_bandwidth(Bandwidth::Wideband);
            }
            OpusTier::FullbandStereoCelt => {
                if prev_tier != next_tier {
                    let _ = self.stereo_fullband.reset_state();
                }
                let _ = self.stereo_fullband.set_bitrate(Bitrate::Bits(bps));
                let _ = self.stereo_fullband.set_max_bandwidth(Bandwidth::Fullband);
            }
        }
    }

    pub fn encode_f32(&mut self, interleaved_pcm: &[f32]) -> Result<Vec<u8>> {
        let expected = self.samples_per_frame_interleaved();
        if interleaved_pcm.len() != expected {
            return Err(RdError::Audio(format!(
                "Opus 编码采样长度不匹配: expected={expected}, actual={}",
                interleaved_pcm.len()
            )));
        }
        let mut out = vec![0u8; 1500];
        let written = match OpusTier::for_bitrate(self.bitrate_kbps) {
            OpusTier::VoipMonoSilk => {
                for (dst, lr) in self
                    .mono_scratch
                    .iter_mut()
                    .zip(interleaved_pcm.as_chunks::<2>().0.iter())
                {
                    *dst = (lr[0] + lr[1]) * 0.5;
                }
                self.mono_voip
                    .encode_float(&self.mono_scratch, &mut out)
                    .map_err(|e| RdError::Audio(format!("Opus 单声道编码失败: {e:?}")))?
            }
            OpusTier::VoipStereoSilk => self
                .stereo_voip
                .encode_float(interleaved_pcm, &mut out)
                .map_err(|e| RdError::Audio(format!("Opus VoIP 编码失败: {e:?}")))?,
            OpusTier::FullbandStereoCelt => self
                .stereo_fullband
                .encode_float(interleaved_pcm, &mut out)
                .map_err(|e| RdError::Audio(format!("Opus 编码失败: {e:?}")))?,
        };
        out.truncate(written);
        Ok(out)
    }
}

pub struct OpusAudioDecoder {
    decoder: Decoder,
    frame_ms: u32,
}

impl OpusAudioDecoder {
    pub fn new(frame_ms: u32) -> Result<Self> {
        let valid_ms = if frame_ms == 10 || frame_ms == 20 {
            frame_ms
        } else {
            20
        };
        let decoder = Decoder::new(OPUS_SAMPLE_RATE, Channels::Stereo)
            .map_err(|e| RdError::Audio(format!("初始化 Opus 解码器失败: {e:?}")))?;
        Ok(Self {
            decoder,
            frame_ms: valid_ms,
        })
    }

    pub fn samples_per_frame_interleaved(&self) -> usize {
        (OPUS_SAMPLE_RATE as usize * self.frame_ms as usize / 1000) * OPUS_CHANNELS
    }

    pub fn decode_f32(&mut self, packet: &[u8], use_fec: bool) -> Result<Vec<f32>> {
        let mut pcm = vec![0.0f32; (OPUS_SAMPLE_RATE as usize * 60 / 1000) * OPUS_CHANNELS];
        let samples_per_ch = self
            .decoder
            .decode_float(packet, &mut pcm, use_fec)
            .map_err(|e| RdError::Audio(format!("Opus 解码失败: {e:?}")))?;
        pcm.truncate(samples_per_ch * OPUS_CHANNELS);
        Ok(pcm)
    }

    pub fn conceal_f32(&mut self) -> Result<Vec<f32>> {
        let mut pcm = vec![0.0f32; self.samples_per_frame_interleaved()];
        let samples_per_ch = self
            .decoder
            .conceal_float(&mut pcm)
            .map_err(|e| RdError::Audio(format!("Opus PLC 丢包补偿失败: {e:?}")))?;
        pcm.truncate(samples_per_ch * OPUS_CHANNELS);
        Ok(pcm)
    }
}
