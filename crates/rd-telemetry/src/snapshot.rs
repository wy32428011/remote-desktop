use rd_core::unix_ms;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PathKind {
    Ipv4Direct,
    Ipv6Direct,
    LanDirect,
    Relay,
    #[default]
    Unknown,
}

impl PathKind {
    pub fn is_direct(self) -> bool {
        matches!(self, Self::Ipv4Direct | Self::Ipv6Direct | Self::LanDirect)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ipv4Direct => "IPv4 Direct",
            Self::Ipv6Direct => "IPv6 Direct",
            Self::LanDirect => "LAN Direct",
            Self::Relay => "Iroh Relay",
            Self::Unknown => "探测中",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryPoint {
    pub timestamp_ms: u64,
    pub render_fps: f32,
    pub capture_fps: f32,
    pub rtt_ms: f32,
    pub bitrate_kbps: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    pub connected: bool,
    pub session_id: String,
    pub session_epoch: u32,
    pub path_kind: PathKind,
    pub path_label: String,
    pub selected_remote_addr: String,
    pub relay_url: Option<String>,
    pub relay_traffic_ratio: f32,
    pub rtt_ms: Option<f32>,
    pub rtt_baseline_ms: Option<f32>,
    pub rtt_p95_ms: Option<f32>,
    /// Application-level control-stream Ping/Pong RTT (kept separate from QUIC transport RTT
    /// so HoL blocking never pollutes `rtt_baseline_ms`).
    #[serde(default)]
    pub app_rtt_ms: Option<f32>,
    #[serde(default)]
    pub cwnd_bytes: u64,
    #[serde(default)]
    pub bandwidth_estimate_kbps: Option<u32>,
    #[serde(default)]
    pub degraded: bool,
    #[serde(default)]
    pub low_bandwidth_mode: bool,
    #[serde(default)]
    pub audio_paused: bool,
    #[serde(default)]
    pub file_transfer_budget_kbps: Option<u32>,
    pub capture_fps: f32,
    pub encode_fps: f32,
    #[serde(default)]
    pub rx_fps: f32,
    pub render_fps: f32,
    pub encode_ms: Option<f32>,
    pub encode_p95_ms: Option<f32>,
    pub decode_ms: Option<f32>,
    pub decode_p95_ms: Option<f32>,
    pub render_ms: Option<f32>,
    pub send_queue_age_ms: f32,
    pub video_queue_depth: u32,
    pub decode_queue_depth: u32,
    pub bitrate_kbps: u32,
    pub packet_loss_rate: f32,
    pub frame_loss_rate: f32,
    pub frames_encoded: u64,
    pub frames_decoded: u64,
    pub frames_dropped: u64,
    pub codec_name: String,
    pub hardware_accelerated: bool,
    pub width: u32,
    pub height: u32,
    pub estimated_pipeline_latency_ms: Option<f32>,
    pub sample_window_ms: u64,
    pub estimation_method: String,
    pub missing_fields: Vec<String>,
    pub history: Vec<TelemetryPoint>,
}

impl Default for TelemetrySnapshot {
    fn default() -> Self {
        Self {
            connected: false,
            session_id: String::new(),
            session_epoch: 0,
            path_kind: PathKind::Unknown,
            path_label: "未连接".into(),
            selected_remote_addr: String::new(),
            relay_url: None,
            relay_traffic_ratio: 0.0,
            rtt_ms: None,
            rtt_baseline_ms: None,
            rtt_p95_ms: None,
            app_rtt_ms: None,
            cwnd_bytes: 0,
            bandwidth_estimate_kbps: None,
            degraded: false,
            low_bandwidth_mode: false,
            audio_paused: false,
            file_transfer_budget_kbps: None,
            capture_fps: 0.0,
            encode_fps: 0.0,
            rx_fps: 0.0,
            render_fps: 0.0,
            encode_ms: None,
            encode_p95_ms: None,
            decode_ms: None,
            decode_p95_ms: None,
            render_ms: None,
            send_queue_age_ms: 0.0,
            video_queue_depth: 0,
            decode_queue_depth: 0,
            bitrate_kbps: 0,
            packet_loss_rate: 0.0,
            frame_loss_rate: 0.0,
            frames_encoded: 0,
            frames_decoded: 0,
            frames_dropped: 0,
            codec_name: "—".into(),
            hardware_accelerated: false,
            width: 0,
            height: 0,
            estimated_pipeline_latency_ms: None,
            sample_window_ms: 500,
            estimation_method: "单帧采集时间戳至呈现的同机/半RTT合成估算（不含外接物理显示器扫描延迟）".into(),
            missing_fields: vec!["rtt_ms".into(), "encode_ms".into(), "decode_ms".into()],
            history: Vec::new(),
        }
    }
}

impl TelemetrySnapshot {
    pub fn recompute_annotations(&mut self) {
        let mut missing = Vec::new();
        if self.rtt_ms.is_none() {
            missing.push("rtt_ms".into());
        }
        if self.encode_ms.is_none() {
            missing.push("encode_ms".into());
        }
        if self.decode_ms.is_none() {
            missing.push("decode_ms".into());
        }
        if self.render_ms.is_none() {
            missing.push("render_ms".into());
        }
        self.missing_fields = missing;

        // Pipeline latency estimate = encode + 0.5*RTT + decode + render + queue age
        self.estimated_pipeline_latency_ms = match (self.rtt_ms, self.encode_ms, self.decode_ms) {
            (Some(rtt), Some(enc), Some(dec)) => {
                let ren = self.render_ms.unwrap_or(0.0);
                Some(enc + (rtt * 0.5) + dec + ren + self.send_queue_age_ms)
            }
            _ => None,
        };
    }

    pub fn push_history_point(&mut self, max_points: usize) {
        self.history.push(TelemetryPoint {
            timestamp_ms: unix_ms(),
            render_fps: self.render_fps,
            capture_fps: self.capture_fps,
            rtt_ms: self.rtt_ms.unwrap_or(0.0),
            bitrate_kbps: self.bitrate_kbps,
        });
        if self.history.len() > max_points {
            let drain = self.history.len() - max_points;
            self.history.drain(0..drain);
        }
    }
}
