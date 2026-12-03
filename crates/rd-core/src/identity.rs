use serde::{Deserialize, Serialize};

use crate::codec::CapabilityManifest;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustStatus {
    #[default]
    Untrusted,
    AskEachTime,
    Trusted,
    Blocked,
}

/// Public device identity (never carries private SecretKey material).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceIdentity {
    pub endpoint_id: String,
    pub device_name: String,
    pub device_code: Option<String>,
    pub platform: String,
    pub capabilities: CapabilityManifest,
    pub trust_status: TrustStatus,
}

impl DeviceIdentity {
    pub fn current_platform() -> &'static str {
        #[cfg(target_os = "windows")]
        {
            "windows"
        }
        #[cfg(target_os = "macos")]
        {
            "macos"
        }
        #[cfg(target_os = "linux")]
        {
            "linux"
        }
        #[cfg(target_os = "android")]
        {
            "android"
        }
        #[cfg(target_os = "ios")]
        {
            "ios"
        }
        #[cfg(not(any(
            target_os = "windows",
            target_os = "macos",
            target_os = "linux",
            target_os = "android",
            target_os = "ios"
        )))]
        {
            "unknown"
        }
    }
}
