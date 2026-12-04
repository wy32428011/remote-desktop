pub mod codec;
pub mod jitter;
pub mod pipeline;

pub use codec::{
    OpusAudioDecoder, OpusAudioEncoder, MAX_AUDIO_BITRATE_KBPS, MIN_AUDIO_BITRATE_KBPS,
    MONO_AUDIO_THRESHOLD_KBPS, OPUS_CHANNELS, OPUS_SAMPLE_RATE,
};
pub use jitter::{AudioJitterBuffer, JitterPop};
pub use pipeline::{
    check_datagram_audio_support, AudioAvailability, ControllerAudioPlayer, HostAudioSender,
    SilenceGate,
};

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    fn make_sine_frame(frame_idx: usize, total_samples: usize, amplitude: f32) -> Vec<f32> {
        let mut pcm = vec![0.0f32; total_samples];
        for i in 0..(total_samples / 2) {
            let t = ((frame_idx * 960 + i) as f32) / 48_000.0;
            let v = (2.0 * std::f32::consts::PI * 440.0 * t).sin() * amplitude;
            pcm[i * 2] = v;
            pcm[i * 2 + 1] = v;
        }
        pcm
    }

    #[test]
    fn opus_48khz_stereo_f32_roundtrip_preserves_sine_energy() {
        let mut enc = OpusAudioEncoder::new(64, 20).expect("opus encoder");
        let mut dec = OpusAudioDecoder::new(20).expect("opus decoder");
        let total_samples = enc.samples_per_frame_interleaved();
        assert_eq!(total_samples, 960 * 2);
        assert!(!enc.is_mono_mode());
        assert_eq!(enc.active_channels(), 2);

        let mut last_decoded = Vec::new();
        for frame_idx in 0..4 {
            let pcm = make_sine_frame(frame_idx, total_samples, 0.4);
            let pkt = enc.encode_f32(&pcm).expect("encode_f32");
            assert!(!pkt.is_empty());
            last_decoded = dec.decode_f32(&pkt, false).expect("decode_f32");
            assert_eq!(last_decoded.len(), total_samples);
        }

        let rms =
            (last_decoded.iter().map(|v| v * v).sum::<f32>() / last_decoded.len() as f32).sqrt();
        assert!(rms > 0.15, "decoded sine RMS too low: {rms}");
    }

    #[test]
    fn opus_low_bitrate_12kbps_mono_to_stereo_decoder_and_runtime_switch() {
        let mut enc = OpusAudioEncoder::new(12, 20).expect("12kbps opus encoder");
        let mut dec = OpusAudioDecoder::new(20).expect("opus stereo decoder");
        let total_samples = enc.samples_per_frame_interleaved();
        assert_eq!(enc.bitrate_kbps(), MIN_AUDIO_BITRATE_KBPS);
        assert!(enc.is_mono_mode());
        assert_eq!(enc.active_channels(), 1);

        let mut last_decoded = Vec::new();
        for frame_idx in 0..6 {
            let pcm = make_sine_frame(frame_idx, total_samples, 0.4);
            let pkt = enc.encode_f32(&pcm).expect("encode mono 12kbps");
            assert!(!OpusAudioEncoder::is_dtx_packet(&pkt));
            last_decoded = dec.decode_f32(&pkt, false).expect("decode mono into stereo");
            assert_eq!(last_decoded.len(), total_samples);
        }
        let rms_mono =
            (last_decoded.iter().map(|v| v * v).sum::<f32>() / last_decoded.len() as f32).sqrt();
        assert!(rms_mono > 0.10, "decoded 12kbps mono sine RMS too low: {rms_mono}");

        // Dynamically switch across VoIP stereo SILK (36kbps), fullband stereo CELT (64kbps),
        // and back down to 12kbps mono VoIP SILK
        enc.set_bitrate_kbps(36);
        assert!(!enc.is_mono_mode());
        assert_eq!(enc.active_channels(), 2);
        let pkt_voip_st = enc
            .encode_f32(&make_sine_frame(6, total_samples, 0.4))
            .expect("encode voip stereo 36kbps");
        let dec_voip_st = dec.decode_f32(&pkt_voip_st, false).expect("decode voip stereo");
        assert_eq!(dec_voip_st.len(), total_samples);

        enc.set_bitrate_kbps(64);
        assert!(!enc.is_mono_mode());
        let pkt_fb = enc
            .encode_f32(&make_sine_frame(7, total_samples, 0.4))
            .expect("encode fullband stereo 64kbps");
        let dec_fb = dec.decode_f32(&pkt_fb, false).expect("decode fullband stereo");
        assert_eq!(dec_fb.len(), total_samples);

        enc.set_bitrate_kbps(8); // below min clamps to 12
        assert_eq!(enc.bitrate_kbps(), MIN_AUDIO_BITRATE_KBPS);
        assert!(enc.is_mono_mode());
    }

    #[test]
    fn silence_gate_rejects_noise_floor_and_preserves_200ms_hangover() {
        let mut gate = SilenceGate::new(20);
        // 10 frames hangover for 200ms @ 20ms
        let quiet_noise = vec![0.0002f32; 960 * 2]; // > 1e-5 old gate, below 0.001 RMS
        assert!(!gate.process_frame(&quiet_noise));

        let speech = make_sine_frame(0, 960 * 2, 0.2);
        assert!(gate.process_frame(&speech));

        // Exactly 10 hangover frames (200ms) remain active before gating off
        for i in 0..10 {
            assert!(
                gate.process_frame(&quiet_noise),
                "hangover frame {i} should stay active"
            );
        }
        assert!(
            !gate.process_frame(&quiet_noise),
            "frame after 200ms hangover must be gated as silence"
        );
    }

    #[test]
    fn jitter_buffer_reorders_and_recovers_missing_packets_with_fec_and_plc() {
        let mut jb = AudioJitterBuffer::new(2, 8);
        jb.push(3, Bytes::from_static(b"pkt3"));
        assert!(jb.pop_next().is_none(), "must wait for min_prefill");
        jb.push(1, Bytes::from_static(b"pkt1"));
        assert_eq!(jb.pop_next(), Some(JitterPop::Packet(Bytes::from_static(b"pkt1"))));
        // Packet 2 is missing, packet 3 exists -> trigger in-band FEC from packet 3
        assert_eq!(
            jb.pop_next(),
            Some(JitterPop::FecFromNext(Bytes::from_static(b"pkt3")))
        );
        assert_eq!(jb.pop_next(), Some(JitterPop::Packet(Bytes::from_static(b"pkt3"))));
        // Packet 4 missing with empty queue -> PLC concealment
        assert_eq!(jb.pop_next(), Some(JitterPop::PlcConceal));
        assert_eq!(jb.fec_count, 1);
        assert_eq!(jb.plc_count, 1);
    }

    #[test]
    fn jitter_buffer_resyncs_after_prolonged_silence_with_clock_drift() {
        let mut jb = AudioJitterBuffer::new(2, 8);
        jb.push(10, Bytes::from_static(b"a10"));
        jb.push(11, Bytes::from_static(b"a11"));
        assert_eq!(jb.pop_next(), Some(JitterPop::Packet(Bytes::from_static(b"a10"))));
        assert_eq!(jb.pop_next(), Some(JitterPop::Packet(Bytes::from_static(b"a11"))));

        // Prolonged silence: 4 PLC frames, then jitter buffer disarms so next_play_seq stops drifting
        for _ in 0..4 {
            assert_eq!(jb.pop_next(), Some(JitterPop::PlcConceal));
        }
        assert_eq!(jb.pop_next(), None);
        assert_eq!(jb.pop_next(), None);
        assert_eq!(jb.resync_count, 1);

        // Simulate receiver ticked faster than sender during silence (sender resumes at seq=14,
        // which would have been < drifted next_play_seq without resync!). Must play with 0 late drops!
        jb.push(14, Bytes::from_static(b"b14"));
        assert_eq!(jb.pop_next(), None); // waits for min_prefill=2
        jb.push(15, Bytes::from_static(b"b15"));
        assert_eq!(jb.late_drops, 0);
        assert_eq!(jb.pop_next(), Some(JitterPop::Packet(Bytes::from_static(b"b14"))));
        assert_eq!(jb.pop_next(), Some(JitterPop::Packet(Bytes::from_static(b"b15"))));
    }
}
