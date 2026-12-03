use mousiki::{Application, Bitrate, Channels, Decoder, Encoder};
use rd_core::{RdError, Result};

pub const OPUS_SAMPLE_RATE: u32 = 48_000;
pub const OPUS_CHANNELS: usize = 2;

pub struct OpusAudioEncoder {
    encoder: Encoder,
    frame_ms: u32,
}

impl OpusAudioEncoder {
    pub fn new(bitrate_kbps: u32, frame_ms: u32) -> Result<Self> {
        if frame_ms != 10 && frame_ms != 20 {
            return Err(RdError::Audio(format!(
                "Opus 帧长仅支持 10ms 或 20ms，收到 {frame_ms}ms"
            )));
        }
        let mut encoder = Encoder::new(OPUS_SAMPLE_RATE, Channels::Stereo, Application::LowDelay)
            .map_err(|e| RdError::Audio(format!("初始化 Opus 编码器失败: {e:?}")))?;
        let bps = (bitrate_kbps.clamp(24, 256) * 1000) as i32;
        let _ = encoder.set_bitrate(Bitrate::Bits(bps));
        let _ = encoder.set_inband_fec(true);
        let _ = encoder.set_packet_loss_perc(5);
        Ok(Self { encoder, frame_ms })
    }

    pub fn samples_per_frame_interleaved(&self) -> usize {
        (OPUS_SAMPLE_RATE as usize * self.frame_ms as usize / 1000) * OPUS_CHANNELS
    }

    pub fn set_bitrate_kbps(&mut self, bitrate_kbps: u32) {
        let bps = (bitrate_kbps.clamp(24, 256) * 1000) as i32;
        let _ = self.encoder.set_bitrate(Bitrate::Bits(bps));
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
        let written = self
            .encoder
            .encode_float(interleaved_pcm, &mut out)
            .map_err(|e| RdError::Audio(format!("Opus 编码失败: {e:?}")))?;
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
