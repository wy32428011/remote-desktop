use bytes::Bytes;
use parking_lot::Mutex;
use rd_core::monotonic_us;
use rd_network::connection::PeerConnection;
use rd_platform_windows::audio::{WasapiLoopbackCapturer, WasapiPlayer};
use rd_protocol::AudioDatagramPacket;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{info, warn};

use crate::codec::{OpusAudioDecoder, OpusAudioEncoder, OPUS_SAMPLE_RATE};
use crate::jitter::{AudioJitterBuffer, JitterPop};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioAvailability {
    Enabled,
    DisabledByPermission,
    DisabledNoDatagram(String),
    DeviceUnavailable(String),
}

/// Validates QUIC datagram support for low-latency Opus audio (spec section 8).
pub fn check_datagram_audio_support(conn: &PeerConnection) -> Result<(), String> {
    if conn.max_datagram_size().is_none() {
        return Err("当前路径不支持 QUIC Datagram，已自动停用音频传输（画面与键鼠不受影响）".into());
    }
    Ok(())
}

pub struct HostAudioSender {
    stop: Arc<AtomicBool>,
    enabled: Arc<AtomicBool>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl HostAudioSender {
    pub fn start(
        conn: PeerConnection,
        session_epoch: u32,
        bitrate_kbps: u32,
        frame_ms: u32,
    ) -> Result<(Self, AudioAvailability), AudioAvailability> {
        if let Err(msg) = check_datagram_audio_support(&conn) {
            return Err(AudioAvailability::DisabledNoDatagram(msg));
        }

        let stop = Arc::new(AtomicBool::new(false));
        let enabled = Arc::new(AtomicBool::new(true));
        let stop_t = Arc::clone(&stop);
        let enabled_t = Arc::clone(&enabled);
        let (init_tx, init_rx) = std_mpsc::sync_channel::<Result<(), AudioAvailability>>(1);

        let join = std::thread::Builder::new()
            .name("rd-audio-tx".into())
            .spawn(move || {
                // Create COM/WASAPI capturer inside dedicated worker thread so COM apartment stays thread-confined
                let mut capturer = match WasapiLoopbackCapturer::new() {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = init_tx.send(Err(AudioAvailability::DeviceUnavailable(format!(
                            "WASAPI 音频采集初始化失败: {e}"
                        ))));
                        return;
                    }
                };
                let mut encoder = match OpusAudioEncoder::new(bitrate_kbps, frame_ms) {
                    Ok(e) => e,
                    Err(e) => {
                        let _ = init_tx.send(Err(AudioAvailability::DeviceUnavailable(format!(
                            "Opus 编码器初始化失败: {e}"
                        ))));
                        return;
                    }
                };
                let _ = init_tx.send(Ok(()));

                let frame_samples = encoder.samples_per_frame_interleaved();
                let mut pcm_accum: Vec<f32> = Vec::with_capacity(frame_samples * 4);
                let mut seq = 1u32;

                while !stop_t.load(Ordering::Relaxed) {
                    if !enabled_t.load(Ordering::Relaxed) {
                        pcm_accum.clear();
                        std::thread::sleep(Duration::from_millis(30));
                        continue;
                    }
                    match capturer.read_available_48k() {
                        Ok(chunk) if !chunk.is_empty() => {
                            pcm_accum.extend_from_slice(&chunk);
                            while pcm_accum.len() >= frame_samples {
                                let frame: Vec<f32> = pcm_accum.drain(..frame_samples).collect();
                                let active = frame.iter().any(|s| s.abs() > 1e-5);
                                if !active {
                                    seq = seq.wrapping_add(1);
                                    continue;
                                }
                                if let Ok(opus_payload) = encoder.encode_f32(&frame) {
                                    let pkt = AudioDatagramPacket {
                                        session_epoch,
                                        seq,
                                        timestamp_us: monotonic_us(),
                                        sample_rate: OPUS_SAMPLE_RATE,
                                        channels: 2,
                                        frame_ms: frame_ms as u8,
                                        opus_payload: Bytes::from(opus_payload),
                                    };
                                    seq = seq.wrapping_add(1);
                                    let _ = conn.send_datagram(pkt.encode());
                                }
                            }
                        }
                        Ok(_) => {}
                        Err(e) => {
                            warn!(error = %e, "WASAPI audio read error");
                            std::thread::sleep(Duration::from_millis(20));
                        }
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                info!("host WASAPI audio sender stopped");
            })
            .map_err(|e| AudioAvailability::DeviceUnavailable(format!("创建音频线程失败: {e}")))?;

        match init_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => Ok((
                Self {
                    stop,
                    enabled,
                    thread: Mutex::new(Some(join)),
                },
                AudioAvailability::Enabled,
            )),
            Ok(Err(avail)) => {
                stop.store(true, Ordering::Relaxed);
                let _ = join.join();
                Err(avail)
            }
            Err(_) => {
                stop.store(true, Ordering::Relaxed);
                let _ = join.join();
                Err(AudioAvailability::DeviceUnavailable("WASAPI 采集初始化超时".into()))
            }
        }
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.thread.lock().take() {
            let _ = h.join();
        }
    }
}

impl Drop for HostAudioSender {
    fn drop(&mut self) {
        self.stop();
    }
}

pub struct ControllerAudioPlayer {
    stop: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
    jitter: Arc<Mutex<AudioJitterBuffer>>,
    active_epoch: Arc<AtomicU32>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl ControllerAudioPlayer {
    pub fn start(frame_ms: u32, session_epoch: u32) -> Result<Self, AudioAvailability> {
        let stop = Arc::new(AtomicBool::new(false));
        let muted = Arc::new(AtomicBool::new(false));
        let jitter = Arc::new(Mutex::new(AudioJitterBuffer::new(2, 8)));
        let active_epoch = Arc::new(AtomicU32::new(session_epoch));

        let stop_t = Arc::clone(&stop);
        let muted_t = Arc::clone(&muted);
        let jitter_t = Arc::clone(&jitter);
        let step_dur = Duration::from_millis((frame_ms.clamp(10, 20)) as u64);
        let (init_tx, init_rx) = std_mpsc::sync_channel::<Result<(), AudioAvailability>>(1);

        let join = std::thread::Builder::new()
            .name("rd-audio-rx".into())
            .spawn(move || {
                let mut player = match WasapiPlayer::new() {
                    Ok(p) => p,
                    Err(e) => {
                        let _ = init_tx.send(Err(AudioAvailability::DeviceUnavailable(format!(
                            "WASAPI 播放初始化失败: {e}"
                        ))));
                        return;
                    }
                };
                let mut decoder = match OpusAudioDecoder::new(frame_ms) {
                    Ok(d) => d,
                    Err(e) => {
                        let _ = init_tx.send(Err(AudioAvailability::DeviceUnavailable(format!(
                            "Opus 解码器初始化失败: {e}"
                        ))));
                        return;
                    }
                };
                let _ = init_tx.send(Ok(()));

                let mut next_tick = Instant::now() + step_dur;
                let mut consecutive_plc = 0u32;
                while !stop_t.load(Ordering::Relaxed) {
                    if muted_t.load(Ordering::Relaxed) {
                        jitter_t.lock().reset();
                        std::thread::sleep(Duration::from_millis(20));
                        next_tick = Instant::now() + step_dur;
                        continue;
                    }

                    let pop = jitter_t.lock().pop_next();
                    if let Some(item) = pop {
                        let pcm_res = match item {
                            JitterPop::Packet(pkt) => {
                                consecutive_plc = 0;
                                decoder.decode_f32(&pkt, false)
                            }
                            JitterPop::FecFromNext(next_pkt) => {
                                consecutive_plc = 0;
                                decoder.decode_f32(&next_pkt, true)
                            }
                            JitterPop::PlcConceal => {
                                consecutive_plc += 1;
                                if consecutive_plc <= 4 {
                                    decoder.conceal_f32()
                                } else {
                                    Ok(Vec::new())
                                }
                            }
                        };
                        if let Ok(pcm) = pcm_res {
                            if !pcm.is_empty() {
                                let _ = player.write_48k_stereo(&pcm);
                            }
                        }
                    }

                    let now = Instant::now();
                    if next_tick > now {
                        std::thread::sleep(next_tick - now);
                    }
                    next_tick += step_dur;
                    if next_tick < Instant::now() {
                        next_tick = Instant::now() + step_dur;
                    }
                }
            })
            .map_err(|e| AudioAvailability::DeviceUnavailable(format!("创建播放线程失败: {e}")))?;

        match init_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => Ok(Self {
                stop,
                muted,
                jitter,
                active_epoch,
                thread: Mutex::new(Some(join)),
            }),
            Ok(Err(avail)) => {
                stop.store(true, Ordering::Relaxed);
                let _ = join.join();
                Err(avail)
            }
            Err(_) => {
                stop.store(true, Ordering::Relaxed);
                let _ = join.join();
                Err(AudioAvailability::DeviceUnavailable("WASAPI 播放初始化超时".into()))
            }
        }
    }

    pub fn set_epoch(&self, epoch: u32) {
        self.active_epoch.store(epoch, Ordering::Relaxed);
        self.jitter.lock().reset();
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    pub fn push_datagram(&self, raw: &[u8]) {
        let Ok(pkt) = AudioDatagramPacket::decode(raw) else {
            return;
        };
        let active = self.active_epoch.load(Ordering::Relaxed);
        if active != 0 && pkt.session_epoch != active {
            return;
        }
        self.jitter.lock().push(pkt.seq, pkt.opus_payload);
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.thread.lock().take() {
            let _ = h.join();
        }
    }
}

impl Drop for ControllerAudioPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}
