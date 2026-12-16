use serde::{Deserialize, Serialize};

use crate::codec::{DegradationPolicy, MAX_VIDEO_BITRATE_KBPS, MIN_VIDEO_BITRATE_KBPS};
use crate::error::{RdError, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum NetworkMode {
    LanOnly,
    #[default]
    Auto,
    Private,
    DirectOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ProxyMode {
    #[default]
    Direct,
    SystemEnv,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ApplicationConfig {
    pub name: String,
    pub language: String,
    pub auto_start: bool,
    pub minimize_to_tray: bool,
    #[serde(default = "default_true_bool")]
    pub close_to_background: bool,
    #[serde(default = "default_true_bool")]
    pub prevent_sleep_when_unattended: bool,
    #[serde(default = "default_true_bool")]
    pub wake_display_on_connect: bool,
    pub auto_check_updates: bool,
    pub skipped_update_version: String,
}

fn default_true_bool() -> bool {
    true
}

impl Default for ApplicationConfig {
    fn default() -> Self {
        Self {
            name: "RemoteDesktop".to_string(),
            language: "zh-CN".to_string(),
            auto_start: false,
            minimize_to_tray: true,
            close_to_background: true,
            prevent_sleep_when_unattended: true,
            wake_display_on_connect: true,
            auto_check_updates: true,
            skipped_update_version: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RelaySettings {
    pub official_enabled: bool,
    pub custom_enabled: bool,
    pub custom_urls: Vec<String>,
}

impl Default for RelaySettings {
    fn default() -> Self {
        Self {
            official_enabled: true,
            custom_enabled: false,
            custom_urls: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QuicSettings {
    pub datagram_enabled: bool,
    pub heartbeat_interval_ms: u64,
}

impl Default for QuicSettings {
    fn default() -> Self {
        Self {
            datagram_enabled: true,
            heartbeat_interval_ms: 2000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EmbeddedRelayAccessMode {
    #[default]
    TrustedAndInvites,
    AllowlistOnly,
    Everyone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CloudflareTunnelProtocol {
    #[default]
    Http2,
    Auto,
    Quic,
}

impl CloudflareTunnelProtocol {
    pub fn as_cli_flag(self) -> &'static str {
        match self {
            Self::Http2 => "http2",
            Self::Auto => "auto",
            Self::Quic => "quic",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EmbeddedRelaySettings {
    /// Master switch for the built-in loopback `iroh-relay` dedicated channel (default: OFF).
    pub enabled: bool,
    /// Loopback TCP port (`127.0.0.1:<local_port>`) bound by the embedded HTTP `iroh-relay` server.
    pub local_port: u16,
    /// Public HTTPS URL exposed via Cloudflare Tunnel (e.g. `https://relay.example.com`).
    pub public_url: String,
    /// Whether to automatically spawn and supervise `cloudflared` when `enabled` is true.
    pub cloudflared_enabled: bool,
    /// Transport protocol passed to `cloudflared` (`http2` is default for broadband reliability).
    pub tunnel_protocol: CloudflareTunnelProtocol,
    /// Optional explicit path to `cloudflared` executable; empty uses automatic detection.
    pub cloudflared_path: String,
    /// Dynamic access-control policy enforced on the embedded relay server.
    pub access_mode: EmbeddedRelayAccessMode,
    /// Additional 64-hex `EndpointId` entries admitted by the embedded relay (always merged with local + trusted).
    pub allowlist_endpoint_ids: Vec<String>,
    /// Automatically include `public_url` in active custom relays when enabled (default: true).
    pub auto_register_local_relay: bool,
}

impl Default for EmbeddedRelaySettings {
    fn default() -> Self {
        Self {
            enabled: false,
            local_port: 3340,
            public_url: String::new(),
            cloudflared_enabled: true,
            tunnel_protocol: CloudflareTunnelProtocol::Http2,
            cloudflared_path: String::new(),
            access_mode: EmbeddedRelayAccessMode::TrustedAndInvites,
            allowlist_endpoint_ids: Vec::new(),
            auto_register_local_relay: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NetworkConfig {
    pub mode: NetworkMode,
    pub ipv4_enabled: bool,
    pub ipv6_enabled: bool,
    pub lan_discovery: bool,
    pub official_discovery: bool,
    pub connection_timeout_ms: u64,
    pub reconnect_enabled: bool,
    pub reconnect_window_ms: u64,
    pub proxy_mode: ProxyMode,
    pub relay: RelaySettings,
    pub quic: QuicSettings,
    pub embedded_relay: EmbeddedRelaySettings,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            mode: NetworkMode::Auto,
            ipv4_enabled: true,
            ipv6_enabled: true,
            lan_discovery: true,
            official_discovery: true,
            connection_timeout_ms: 15000,
            reconnect_enabled: true,
            reconnect_window_ms: 30000,
            proxy_mode: ProxyMode::Direct,
            relay: RelaySettings::default(),
            quic: QuicSettings::default(),
            embedded_relay: EmbeddedRelaySettings::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RelayVideoProfile {
    pub initial_width: u32,
    pub initial_height: u32,
    pub initial_bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    pub initial_fps: u32,
}

impl Default for RelayVideoProfile {
    fn default() -> Self {
        Self {
            initial_width: 1280,
            initial_height: 720,
            initial_bitrate_kbps: 1500,
            max_bitrate_kbps: 5000,
            initial_fps: 30,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoConfigSettings {
    pub capture_backend: String,
    pub encoder_backend: String,
    pub decoder_backend: String,
    pub codec: String,
    pub hardware_acceleration: bool,
    pub resolution_mode: String,
    pub quality_level: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub initial_fps: u32,
    pub initial_bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    pub low_latency: bool,
    pub adaptive_bitrate: bool,
    pub adaptive_resolution: bool,
    pub adaptive_fps: bool,
    pub b_frames: u32,
    pub gop_seconds: u32,
    pub capture_queue_size: usize,
    pub video_queue_size: usize,
    pub degradation_policy: DegradationPolicy,
    pub relay_profile: RelayVideoProfile,
}

impl Default for VideoConfigSettings {
    fn default() -> Self {
        Self {
            capture_backend: "auto".to_string(),
            encoder_backend: "auto".to_string(),
            decoder_backend: "auto".to_string(),
            codec: "auto".to_string(),
            hardware_acceleration: true,
            resolution_mode: "native".to_string(),
            quality_level: "high".to_string(),
            width: 3840,
            height: 2160,
            fps: 60,
            initial_fps: 30,
            initial_bitrate_kbps: 6000,
            max_bitrate_kbps: 35000,
            low_latency: true,
            adaptive_bitrate: true,
            adaptive_resolution: true,
            adaptive_fps: true,
            b_frames: 0,
            gop_seconds: 30,
            capture_queue_size: 2,
            video_queue_size: 3,
            degradation_policy: DegradationPolicy::Balanced,
            relay_profile: RelayVideoProfile::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioSettings {
    pub enabled: bool,
    pub microphone_enabled: bool,
    pub codec: String,
    pub sample_rate: u32,
    pub frame_duration_ms: u32,
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            microphone_enabled: false,
            codec: "opus".to_string(),
            sample_rate: 48000,
            frame_duration_ms: 20,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct InputSettings {
    pub mouse_enabled: bool,
    pub keyboard_enabled: bool,
    pub reset_on_disconnect: bool,
}

impl Default for InputSettings {
    fn default() -> Self {
        Self {
            mouse_enabled: true,
            keyboard_enabled: true,
            reset_on_disconnect: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClipboardSettings {
    pub enabled: bool,
    pub max_text_bytes: usize,
}

impl Default for ClipboardSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            max_text_bytes: 1_048_576,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FileTransferSettings {
    pub enabled: bool,
    pub require_confirmation: bool,
    pub adaptive_limit: bool,
    pub receive_dir: String,
}

impl Default for FileTransferSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            require_confirmation: true,
            adaptive_limit: true,
            receive_dir: String::new(),
        }
    }
}

impl FileTransferSettings {
    /// Resolves effective file-transfer bandwidth budget honoring `adaptive_limit`.
    /// When `adaptive_limit == true`, directly obeys ABR's `abr_budget_kbps` (including `0` pause).
    /// When `adaptive_limit == false`, uses `unthrottled_kbps` unless emergency congestion pause is forced.
    pub fn resolve_budget_kbps(&self, abr_budget_kbps: u32, unthrottled_kbps: u32) -> u32 {
        if self.adaptive_limit {
            abr_budget_kbps
        } else {
            unthrottled_kbps
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SecuritySettings {
    pub require_connection_confirmation: bool,
    pub unattended_access: bool,
    /// When `unattended_access` is enabled, optionally restrict unattended access to
    /// devices explicitly marked as `TrustStatus::Trusted` in the host trust store.
    pub unattended_require_trusted_device: bool,
    pub invite_expiry_seconds: u64,
    pub max_auth_attempts: u32,
}

impl Default for SecuritySettings {
    fn default() -> Self {
        Self {
            require_connection_confirmation: true,
            unattended_access: false,
            unattended_require_trusted_device: false,
            invite_expiry_seconds: 300,
            max_auth_attempts: 5,
        }
    }
}

impl SecuritySettings {
    /// Returns whether unattended access is explicitly enabled in configuration.
    /// Runtime enforcement still requires an Argon2id host password to be configured.
    pub fn is_unattended_enabled(&self) -> bool {
        self.unattended_access
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LoggingSettings {
    pub level: String,
    pub max_file_size_mb: u64,
    pub max_files: usize,
}

impl Default for LoggingSettings {
    fn default() -> Self {
        Self {
            level: "info".to_string(),
            max_file_size_mb: 20,
            max_files: 5,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TelemetrySettings {
    pub enabled: bool,
    pub external_upload: bool,
    pub sample_interval_ms: u64,
}

impl Default for TelemetrySettings {
    fn default() -> Self {
        Self {
            enabled: true,
            external_upload: false,
            sample_interval_ms: 500,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AppConfig {
    pub application: ApplicationConfig,
    pub network: NetworkConfig,
    pub video: VideoConfigSettings,
    pub audio: AudioSettings,
    pub input: InputSettings,
    pub clipboard: ClipboardSettings,
    pub file_transfer: FileTransferSettings,
    pub security: SecuritySettings,
    pub logging: LoggingSettings,
    pub telemetry: TelemetrySettings,
}

/// Effective runtime policy after applying `NetworkMode` and V1.0 security invariants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectivePolicy {
    pub mode: NetworkMode,
    pub official_discovery_active: bool,
    pub lan_discovery_active: bool,
    pub official_relay_active: bool,
    pub custom_relay_active: bool,
    pub active_custom_relays: Vec<String>,
    pub public_candidates_allowed: bool,
    pub portmapper_enabled: bool,
    pub unattended_allowed: bool,
    pub notices: Vec<String>,
}

impl AppConfig {
    pub fn from_toml_str(raw: &str) -> Result<Self> {
        let cfg: Self = toml::from_str(raw)
            .map_err(|e| RdError::Config(format!("解析 TOML 配置失败: {e}")))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn to_toml_string(&self) -> Result<String> {
        toml::to_string_pretty(self)
            .map_err(|e| RdError::Config(format!("序列化 TOML 配置失败: {e}")))
    }

    pub fn validate(&self) -> Result<()> {
        if self.video.width < 320 || self.video.height < 240 {
            return Err(RdError::Config("视频分辨率不能低于 320x240".into()));
        }
        if self.video.fps == 0 || self.video.fps > 240 {
            return Err(RdError::Config("视频帧率必须在 1..=240 之间".into()));
        }
        if self.video.initial_bitrate_kbps < MIN_VIDEO_BITRATE_KBPS
            || self.video.max_bitrate_kbps < MIN_VIDEO_BITRATE_KBPS
            || self.video.max_bitrate_kbps > MAX_VIDEO_BITRATE_KBPS
        {
            return Err(RdError::Config(format!(
                "视频码率必须在 {MIN_VIDEO_BITRATE_KBPS}..={MAX_VIDEO_BITRATE_KBPS} kbps 之间"
            )));
        }
        if self.video.capture_queue_size == 0 || self.video.capture_queue_size > 4 {
            return Err(RdError::Config("待编码队列容量必须为 1..=4".into()));
        }
        if self.video.video_queue_size == 0 || self.video.video_queue_size > 5 {
            return Err(RdError::Config("待传输视频队列容量必须为 1..=5".into()));
        }
        if self.clipboard.max_text_bytes > 8 * 1024 * 1024 {
            return Err(RdError::Config("剪贴板最大长度超出安全限制".into()));
        }
        if self.security.invite_expiry_seconds == 0 || self.security.invite_expiry_seconds > 86400 {
            return Err(RdError::Config("邀请有效期必须在 1..=86400 秒之间".into()));
        }
        if self.security.max_auth_attempts == 0 {
            return Err(RdError::Config("最大认证尝试次数不能为 0".into()));
        }

        let emb = &self.network.embedded_relay;
        if emb.local_port < 1024 {
            return Err(RdError::Config(
                "内置专用通道本地端口必须在 1024..=65535 之间（默认 3340）".into(),
            ));
        }
        if emb
            .cloudflared_path
            .chars()
            .any(|c| matches!(c, '\0' | '\r' | '\n'))
        {
            return Err(RdError::Config(
                "cloudflared 可执行文件路径包含非法控制字符".into(),
            ));
        }
        let pub_url = emb.public_url.trim();
        if !pub_url.is_empty() {
            if pub_url.chars().any(|c| c.is_whitespace() || c.is_control()) {
                return Err(RdError::Config(
                    "内置专用通道对外 URL 不能包含空白或控制字符".into(),
                ));
            }
            let lower = pub_url.to_ascii_lowercase();
            let valid_scheme = lower.starts_with("https://")
                || (!emb.cloudflared_enabled
                    && (lower.starts_with("http://127.0.0.1")
                        || lower.starts_with("http://localhost")));
            if !valid_scheme {
                return Err(RdError::Config(
                    "内置专用通道对外 URL 必须以 https:// 开头（例如 https://relay.example.com）"
                        .into(),
                ));
            }
            let authority = pub_url
                .split_once("://")
                .map(|(_, rest)| rest.split('/').next().unwrap_or(""))
                .unwrap_or("");
            if authority.is_empty() || authority.contains('@') {
                return Err(RdError::Config(
                    "内置专用通道对外 URL 域名无效或包含不允许的认证凭据".into(),
                ));
            }
        }
        for raw_id in &emb.allowlist_endpoint_ids {
            let trimmed = raw_id.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.len() != 64 || !trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
                return Err(RdError::Config(format!(
                    "内置专用通道白名单 EndpointId 格式无效（需为 64 位十六进制）: {trimmed}"
                )));
            }
        }
        Ok(())
    }

    pub fn effective_policy(&self) -> EffectivePolicy {
        let mut notices = Vec::new();
        let emb = &self.network.embedded_relay;
        let emb_pub_url = emb.public_url.trim();
        let emb_auto_relay = emb.enabled && emb.auto_register_local_relay && !emb_pub_url.is_empty();

        let collect_custom_relays = || -> Vec<String> {
            let mut out: Vec<String> = Vec::new();
            let mut push_dedup = |raw: &str| {
                let t = raw.trim();
                if t.is_empty() {
                    return;
                }
                let norm = t.trim_end_matches('/');
                if !out.iter().any(|existing| existing.trim_end_matches('/') == norm) {
                    out.push(t.to_string());
                }
            };
            if emb_auto_relay {
                push_dedup(emb_pub_url);
            }
            if self.network.relay.custom_enabled {
                for u in &self.network.relay.custom_urls {
                    push_dedup(u);
                }
            }
            out
        };

        let (
            official_discovery_active,
            lan_discovery_active,
            official_relay_active,
            custom_relay_active,
            active_custom_relays,
            public_candidates_allowed,
            portmapper_enabled,
        ) = match self.network.mode {
            NetworkMode::LanOnly => {
                if self.network.official_discovery
                    || self.network.relay.official_enabled
                    || emb.enabled
                {
                    notices.push(
                        "LAN_ONLY 模式已强制禁用公网地址发现、端口映射、内置专用通道与任何 Relay"
                            .into(),
                    );
                }
                (
                    false,
                    self.network.lan_discovery,
                    false,
                    false,
                    Vec::new(),
                    false,
                    false,
                )
            }
            NetworkMode::DirectOnly => {
                if self.network.relay.official_enabled
                    || self.network.relay.custom_enabled
                    || emb.enabled
                {
                    notices.push(
                        "DIRECT_ONLY 模式已强制禁用所有 Relay 与内置专用通道，仅尝试直连 UDP 路径"
                            .into(),
                    );
                }
                (
                    self.network.official_discovery,
                    self.network.lan_discovery,
                    false,
                    false,
                    Vec::new(),
                    true,
                    true,
                )
            }
            NetworkMode::Private => {
                if self.network.official_discovery || self.network.relay.official_enabled {
                    notices.push("PRIVATE 模式已屏蔽官方公共 DNS/Pkarr 发布与公共 Relay".into());
                }
                let relays = collect_custom_relays();
                let custom_ok = !relays.is_empty();
                (
                    false,
                    self.network.lan_discovery,
                    false,
                    custom_ok,
                    relays,
                    true,
                    true,
                )
            }
            NetworkMode::Auto => {
                let relays = collect_custom_relays();
                let custom_ok = !relays.is_empty();
                (
                    self.network.official_discovery,
                    self.network.lan_discovery,
                    self.network.relay.official_enabled,
                    custom_ok,
                    relays,
                    true,
                    true,
                )
            }
        };

        if emb.enabled && matches!(self.network.mode, NetworkMode::Auto | NetworkMode::Private) {
            if emb_auto_relay {
                notices.push(format!(
                    "内置专用通道已启用（本地 127.0.0.1:{} -> {}）",
                    emb.local_port, emb_pub_url
                ));
            } else {
                notices.push(format!(
                    "内置专用通道本地 Relay 已启用（127.0.0.1:{}）",
                    emb.local_port
                ));
            }
        }

        if self.security.unattended_access {
            if self.security.unattended_require_trusted_device {
                notices.push("已开启无人值守访问（仅限受信任设备 + Argon2id 口令），可随时一键关闭或紧急停止".into());
            } else {
                notices.push("已开启无人值守访问（需通过本机 Argon2id 密码或受信任设备免确认授权），请确保强口令安全".into());
            }
            if self.application.prevent_sleep_when_unattended {
                notices.push("无人值守防休眠守卫已启用：待命期间阻止系统空闲睡眠断网".into());
            }
        }

        EffectivePolicy {
            mode: self.network.mode,
            official_discovery_active,
            lan_discovery_active,
            official_relay_active,
            custom_relay_active,
            active_custom_relays,
            public_candidates_allowed,
            portmapper_enabled,
            unattended_allowed: self.security.unattended_access,
            notices,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_spec_default_toml_and_enforces_mode_policies() {
        let cfg = AppConfig::default();
        assert!(
            !cfg.security.unattended_access,
            "unattended access MUST default to OFF"
        );
        assert!(
            !cfg.network.embedded_relay.enabled,
            "embedded dedicated relay MUST default to OFF"
        );
        assert!(!cfg.effective_policy().unattended_allowed);
        let toml_str = cfg.to_toml_string().unwrap();
        let reparsed = AppConfig::from_toml_str(&toml_str).unwrap();
        assert_eq!(cfg, reparsed);

        let mut lan_cfg = AppConfig::default();
        lan_cfg.network.mode = NetworkMode::LanOnly;
        lan_cfg.security.unattended_access = true;
        let eff = lan_cfg.effective_policy();
        assert!(!eff.official_discovery_active);
        assert!(!eff.official_relay_active);
        assert!(!eff.custom_relay_active);
        assert!(!eff.public_candidates_allowed);
        assert!(!eff.portmapper_enabled);
        assert!(eff.unattended_allowed);
        assert!(eff.notices.iter().any(|n| n.contains("无人值守")));
    }

    #[test]
    fn legacy_application_config_defaults_update_fields() {
        let legacy_toml = r#"
[application]
name = "LegacyHost"
language = "zh-CN"
auto_start = false
minimize_to_tray = false
"#;
        let cfg = AppConfig::from_toml_str(legacy_toml).unwrap();
        assert_eq!(cfg.application.name, "LegacyHost");
        assert!(!cfg.application.minimize_to_tray);
        assert!(cfg.application.close_to_background);
        assert!(cfg.application.prevent_sleep_when_unattended);
        assert!(cfg.application.wake_display_on_connect);
        assert!(cfg.application.auto_check_updates);
        assert_eq!(cfg.application.skipped_update_version, "");
        assert!(!cfg.network.embedded_relay.enabled);
        assert_eq!(cfg.network.embedded_relay.local_port, 3340);
        assert_eq!(
            cfg.network.embedded_relay.tunnel_protocol,
            CloudflareTunnelProtocol::Http2
        );
        assert_eq!(
            cfg.network.embedded_relay.access_mode,
            EmbeddedRelayAccessMode::TrustedAndInvites
        );
        assert!(
            !cfg.security.is_unattended_enabled(),
            "legacy config without security block must keep unattended disabled"
        );
    }

    #[test]
    fn embedded_relay_validation_and_policy_registration() {
        let mut cfg = AppConfig::default();
        cfg.network.mode = NetworkMode::Private;
        cfg.network.embedded_relay.enabled = true;
        cfg.network.embedded_relay.public_url = "https://relay.example.com".into();
        cfg.network.embedded_relay.allowlist_endpoint_ids = vec!["a".repeat(64)];
        assert!(cfg.validate().is_ok());

        let pol = cfg.effective_policy();
        assert!(pol.custom_relay_active);
        assert_eq!(pol.active_custom_relays, vec!["https://relay.example.com"]);
        assert!(!pol.official_relay_active);

        // LanOnly MUST suppress embedded relay registration
        cfg.network.mode = NetworkMode::LanOnly;
        let lan_pol = cfg.effective_policy();
        assert!(!lan_pol.custom_relay_active);
        assert!(lan_pol.active_custom_relays.is_empty());

        // Invalid port / non-HTTPS public URL / malformed EndpointId MUST be rejected
        cfg.network.mode = NetworkMode::Private;
        cfg.network.embedded_relay.local_port = 80;
        assert!(cfg.validate().is_err());
        cfg.network.embedded_relay.local_port = 3340;

        cfg.network.embedded_relay.public_url = "http://relay.example.com".into();
        assert!(cfg.validate().is_err());

        cfg.network.embedded_relay.public_url = "https://user:pass@relay.example.com".into();
        assert!(cfg.validate().is_err());
        cfg.network.embedded_relay.public_url = "https://relay.example.com".into();

        cfg.network.embedded_relay.allowlist_endpoint_ids = vec!["not-a-valid-hex-id".into()];
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn validates_80kbps_5fps_low_bandwidth_config_and_file_adaptive_limit() {
        let mut cfg = AppConfig::default();
        cfg.video.width = 640;
        cfg.video.height = 360;
        cfg.video.fps = 5;
        cfg.video.initial_fps = 5;
        cfg.video.initial_bitrate_kbps = 80;
        cfg.video.max_bitrate_kbps = 160;
        cfg.video.degradation_policy = DegradationPolicy::ControlFirst;
        assert!(cfg.validate().is_ok());

        cfg.video.initial_bitrate_kbps = 40;
        assert!(cfg.validate().is_err());

        let mut ft = FileTransferSettings::default();
        assert_eq!(ft.resolve_budget_kbps(0, 8000), 0);
        assert_eq!(ft.resolve_budget_kbps(120, 8000), 120);
        ft.adaptive_limit = false;
        assert_eq!(ft.resolve_budget_kbps(0, 8000), 8000);
    }
}
