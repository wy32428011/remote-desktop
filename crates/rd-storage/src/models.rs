use rd_core::{SessionPermissions, TrustStatus};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrustedDeviceRow {
    pub endpoint_id: String,
    pub alias: String,
    pub trust_level: TrustStatus,
    pub favorite: bool,
    pub platform: String,
    pub last_seen: i64,
    pub permissions: SessionPermissions,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionHistoryRow {
    pub id: i64,
    pub session_id: String,
    pub peer_id: String,
    pub peer_name: String,
    pub direction: String,
    pub path_kind: String,
    pub started_at: i64,
    pub duration_ms: i64,
    pub result: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayConfigRow {
    pub id: i64,
    pub relay_url: String,
    pub enabled: bool,
    pub profile: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QualityProfileRow {
    pub id: String,
    pub label: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileTransferRecord {
    pub transfer_id: String,
    pub peer_id: String,
    pub file_name: String,
    pub direction: String,
    pub total_bytes: u64,
    pub hash: String,
    pub offset: u64,
    pub status: String,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecurityAuditRow {
    pub id: i64,
    pub event_type: String,
    pub peer_id: String,
    pub detail: String,
    pub event_time: i64,
}
