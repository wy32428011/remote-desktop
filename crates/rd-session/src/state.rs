use rd_core::{DisplayInfo, RdError, Result, SessionPermissions};
use serde::{Deserialize, Serialize};

/// 7-state session FSM matching spec section 11.1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SessionFsmState {
    #[default]
    Idle,
    Connecting,
    Authenticating,
    Active,
    Degraded,
    Reconnecting,
    Closed,
}

impl SessionFsmState {
    pub fn can_transition_to(self, next: Self) -> bool {
        if self == next {
            return true;
        }
        match self {
            Self::Idle => matches!(next, Self::Connecting | Self::Authenticating | Self::Closed),
            Self::Connecting => matches!(next, Self::Authenticating | Self::Closed | Self::Idle),
            Self::Authenticating => matches!(next, Self::Active | Self::Closed | Self::Idle),
            Self::Active => matches!(
                next,
                Self::Degraded | Self::Reconnecting | Self::Closed | Self::Idle
            ),
            Self::Degraded => matches!(next, Self::Active | Self::Reconnecting | Self::Closed | Self::Idle),
            Self::Reconnecting => matches!(next, Self::Authenticating | Self::Active | Self::Closed | Self::Idle),
            Self::Closed => matches!(next, Self::Idle | Self::Connecting | Self::Authenticating),
        }
    }

    pub fn transition(&mut self, next: Self) -> Result<()> {
        if !self.can_transition_to(next) {
            return Err(RdError::Protocol(format!(
                "非法会话状态迁移: {:?} -> {:?}",
                self, next
            )));
        }
        *self = next;
        Ok(())
    }

    pub fn is_connected_or_active(self) -> bool {
        matches!(self, Self::Active | Self::Degraded | Self::Reconnecting)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SessionRole {
    #[default]
    None,
    Host,
    Controller,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub state: SessionFsmState,
    pub role: SessionRole,
    pub session_id: String,
    pub session_epoch: u32,
    pub peer_endpoint_id: String,
    pub peer_device_name: String,
    pub permissions: SessionPermissions,
    pub displays: Vec<DisplayInfo>,
    pub active_display_numeric_id: u32,
    pub topology_epoch: u32,
    pub audio_status: String,
    pub audio_available: bool,
    pub clipboard_enabled: bool,
    pub adaptive_bitrate: bool,
    pub quality_preset: String,
    #[serde(default)]
    pub resolution_mode: String,
    #[serde(default)]
    pub quality_level: String,
    #[serde(default)]
    pub target_width: u32,
    #[serde(default)]
    pub target_height: u32,
    #[serde(default)]
    pub target_fps: u32,
    #[serde(default)]
    pub target_bitrate_kbps: u32,
    #[serde(default)]
    pub degraded: bool,
    #[serde(default)]
    pub low_bandwidth_mode: bool,
    #[serde(default)]
    pub audio_paused: bool,
    #[serde(default = "default_true")]
    pub audio_user_enabled: bool,
    #[serde(default = "default_audio_bitrate")]
    pub audio_bitrate_kbps: u32,
    #[serde(default)]
    pub file_transfer_budget_kbps: u32,
    #[serde(default)]
    pub effective_width: u32,
    #[serde(default)]
    pub effective_height: u32,
    #[serde(default)]
    pub effective_fps: u32,
    #[serde(default)]
    pub effective_bitrate_kbps: u32,
    #[serde(default = "default_degradation_policy")]
    pub degradation_policy: String,
    pub native_viewport_open: bool,
    pub fit_mode: String,
    pub cas_sharpening: f32,
    pub view_only: bool,
    #[serde(default)]
    pub reconnect_attempt: u32,
    pub last_error: Option<String>,
}

fn default_true() -> bool {
    true
}

fn default_audio_bitrate() -> u32 {
    64
}

fn default_degradation_policy() -> String {
    "balanced".into()
}

impl Default for SessionSnapshot {
    fn default() -> Self {
        Self {
            state: SessionFsmState::Idle,
            role: SessionRole::None,
            session_id: String::new(),
            session_epoch: 0,
            peer_endpoint_id: String::new(),
            peer_device_name: String::new(),
            permissions: SessionPermissions::default(),
            displays: Vec::new(),
            active_display_numeric_id: 0,
            topology_epoch: 1,
            audio_status: "未连接".into(),
            audio_available: false,
            clipboard_enabled: false,
            adaptive_bitrate: true,
            quality_preset: "hd60".into(),
            resolution_mode: "native".into(),
            quality_level: "high".into(),
            target_width: 0,
            target_height: 0,
            target_fps: 60,
            target_bitrate_kbps: 12000,
            degraded: false,
            low_bandwidth_mode: false,
            audio_paused: false,
            audio_user_enabled: true,
            audio_bitrate_kbps: 64,
            file_transfer_budget_kbps: 0,
            effective_width: 0,
            effective_height: 0,
            effective_fps: 0,
            effective_bitrate_kbps: 0,
            degradation_policy: "balanced".into(),
            native_viewport_open: false,
            fit_mode: "fit".into(),
            cas_sharpening: 0.45,
            view_only: false,
            reconnect_attempt: 0,
            last_error: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingAuthPrompt {
    pub request_id: String,
    pub peer_endpoint_id: String,
    pub peer_device_name: String,
    pub peer_platform: String,
    pub auth_method: String,
    pub requested_preset: String,
    pub requested_permissions: SessionPermissions,
    pub created_at_unix_ms: u64,
}

#[derive(Debug, Clone)]
pub enum AuthDecision {
    Approve(SessionPermissions),
    Reject(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingFileOfferPrompt {
    pub transfer_id: u64,
    pub peer_endpoint_id: String,
    pub file_name: String,
    pub total_bytes: u64,
    pub is_upload: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferUiItem {
    pub transfer_id: u64,
    pub file_name: String,
    pub direction: String,
    pub transferred_bytes: u64,
    pub total_bytes: u64,
    pub rate_bytes_per_sec: u64,
    pub status: String,
    pub blake3_verified: bool,
    pub error: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ConnectOptions {
    pub endpoint_id: String,
    pub relay_urls: Vec<String>,
    pub direct_addrs: Vec<String>,
    /// `"invite" | "password" | "unattended" | "trusted" | "interactive"`
    pub auth_method: String,
    pub invite_id: String,
    pub invite_token: String,
    pub password: String,
    /// `"view_only" | "standard" | "full"`
    pub requested_preset: String,
    pub requested_permissions: Option<SessionPermissions>,
    pub preferred_codec: Option<String>,
    pub quality_preset: String,
    /// Optional independent resolution mode: `"native" | "2160p" | "1440p" | "1080p" | "900p" | "720p" | "540p"`.
    #[serde(default)]
    pub resolution_mode: Option<String>,
    /// Optional independent quality tier: `"low" | "standard" | "high" | "ultra" | "crisp"`.
    #[serde(default)]
    pub quality_level: Option<String>,
    #[serde(default)]
    pub target_width: Option<u32>,
    #[serde(default)]
    pub target_height: Option<u32>,
    #[serde(default)]
    pub target_fps: Option<u32>,
    #[serde(default)]
    pub target_bitrate_kbps: Option<u32>,
    #[serde(default)]
    pub adaptive_bitrate: Option<bool>,
    #[serde(default)]
    pub degradation_policy: Option<String>,
    #[serde(default)]
    pub reconnect_window_ms: Option<u64>,
    #[serde(default)]
    pub max_reconnect_attempts: Option<u32>,
    pub cas_sharpening: f32,
    pub headless_viewport: bool,
}

impl std::fmt::Debug for ConnectOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectOptions")
            .field("endpoint_id", &self.endpoint_id)
            .field("relay_urls", &self.relay_urls)
            .field("direct_addrs", &self.direct_addrs)
            .field("auth_method", &self.auth_method)
            .field("invite_id", &self.invite_id)
            .field("invite_token", &"<redacted>")
            .field("password", &"<redacted>")
            .field("requested_preset", &self.requested_preset)
            .field("quality_preset", &self.quality_preset)
            .field("resolution_mode", &self.resolution_mode)
            .field("quality_level", &self.quality_level)
            .field("target_fps", &self.target_fps)
            .field("target_bitrate_kbps", &self.target_bitrate_kbps)
            .field("reconnect_window_ms", &self.reconnect_window_ms)
            .field("max_reconnect_attempts", &self.max_reconnect_attempts)
            .field("headless_viewport", &self.headless_viewport)
            .finish()
    }
}

impl Default for ConnectOptions {
    fn default() -> Self {
        Self {
            endpoint_id: String::new(),
            relay_urls: Vec::new(),
            direct_addrs: Vec::new(),
            auth_method: "interactive".into(),
            invite_id: String::new(),
            invite_token: String::new(),
            password: String::new(),
            requested_preset: "standard".into(),
            requested_permissions: None,
            preferred_codec: None,
            quality_preset: "hd60".into(),
            resolution_mode: None,
            quality_level: None,
            target_width: None,
            target_height: None,
            target_fps: None,
            target_bitrate_kbps: None,
            adaptive_bitrate: None,
            degradation_policy: None,
            reconnect_window_ms: None,
            max_reconnect_attempts: None,
            cas_sharpening: 0.45,
            headless_viewport: false,
        }
    }
}

/// Active controller video & audio preference preserved across seamless `SessionResume` reconnects.
#[derive(Debug, Clone)]
pub struct ActiveMediaPreference {
    pub preset_id: String,
    pub max_width: u32,
    pub max_height: u32,
    pub target_fps: u32,
    pub max_bitrate_kbps: u32,
    pub adaptive: bool,
    pub degradation_policy: String,
    pub min_bitrate_kbps: u32,
    pub min_fps: u32,
    pub audio_user_enabled: bool,
}

impl Default for ActiveMediaPreference {
    fn default() -> Self {
        Self {
            preset_id: "hd60".into(),
            max_width: 0,
            max_height: 0,
            target_fps: 60,
            max_bitrate_kbps: 12_000,
            adaptive: true,
            degradation_policy: "balanced".into(),
            min_bitrate_kbps: 0,
            min_fps: 0,
            audio_user_enabled: true,
        }
    }
}
