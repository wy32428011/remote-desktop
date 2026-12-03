pub mod codec;
pub mod jitter;
pub mod pipeline;

pub use codec::{OpusAudioDecoder, OpusAudioEncoder, OPUS_CHANNELS, OPUS_SAMPLE_RATE};
pub use jitter::{AudioJitterBuffer, JitterPop};
pub use pipeline::{
    check_datagram_audio_support, AudioAvailability, ControllerAudioPlayer, HostAudioSender,
};

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    #[test]
    fn opus_48khz_stereo_f32_roundtrip_preserves_sine_energy() {
        let mut enc = OpusAudioEncoder::new(64, 20).expect("opus encoder");
        let mut dec = OpusAudioDecoder::new(20).expect("opus decoder");
        let total_samples = enc.samples_per_frame_interleaved();
        assert_eq!(total_samples, 960 * 2);

        let mut last_decoded = Vec::new();
        for frame_idx in 0..4 {
            let mut pcm = vec![0.0f32; total_samples];
            for i in 0..(total_samples / 2) {
                let t = ((frame_idx * 960 + i) as f32) / 48_000.0;
                let v = (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.4;
                pcm[i * 2] = v;
                pcm[i * 2 + 1] = v;
            }
            let pkt = enc.encode_f32(&pcm).expect("encode_f32");
            assert!(!pkt.is_empty());
            last_decoded = dec.decode_f32(&pkt, false).expect("decode_f32");
            assert_eq!(last_decoded.len(), total_samples);
        }

        let rms = (last_decoded.iter().map(|v| v * v).sum::<f32>() / last_decoded.len() as f32).sqrt();
        assert!(rms > 0.15, "decoded sine RMS too low: {rms}");
    }

    #[test]
    fn jitter_buffer_reorders_and_recovers_missing_packets_with_fec_and_plc() {
        let mut jb = AudioJitterBuffer::new(2, 8);
        jb.push(3, Bytes::from_static(b"pkt3"));
        assert!(jb.pop_next().is_none(), "must wait for min_prefill");
        jb.push(1, Bytes::from_static(b"pkt1"));
        assert_eq!(jb.pop_next(), Some(JitterPop::Packet(Bytes::from_static(b"pkt1"))));
        // Packet 2 is missing, packet 3 exists -> trigger in-band FEC from packet 3
        assert_eq!(jb.pop_next(), Some(JitterPop::FecFromNext(Bytes::from_static(b"pkt3"))));
        assert_eq!(jb.pop_next(), Some(JitterPop::Packet(Bytes::from_static(b"pkt3"))));
        // Packet 4 missing with empty queue -> PLC concealment
        assert_eq!(jb.pop_next(), Some(JitterPop::PlcConceal));
        assert_eq!(jb.fec_count, 1);
        assert_eq!(jb.plc_count, 1);
    }
}
