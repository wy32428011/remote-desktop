use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use parking_lot::Mutex;
use rand::RngCore;
use rd_core::{NetworkMode, RdError, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use zeroize::Zeroize;

const INVITE_LINK_PREFIX: &str = "rd-invite://v1/";
const MAX_INVITE_TEXT_LEN: usize = 8192;
const MAX_DIRECT_ADDRS: usize = 16;
const MAX_RELAY_URLS: usize = 4;

/// Spec section 4.4 serverless connection invite payload.
/// Custom `Debug` redacts `invite_token` so secrets never enter logs.
#[derive(Clone, Serialize, Deserialize)]
pub struct ConnectionInvite {
    pub version: u32,
    pub endpoint_id: String,
    pub relay_urls: Vec<String>,
    pub direct_addresses: Vec<String>,
    pub invite_id: String,
    pub invite_token: String,
    pub expires_in_seconds: u64,
}

impl std::fmt::Debug for ConnectionInvite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectionInvite")
            .field("version", &self.version)
            .field("endpoint_id", &self.endpoint_id)
            .field("relay_urls", &self.relay_urls)
            .field("direct_addresses", &self.direct_addresses)
            .field("invite_id", &self.invite_id)
            .field("invite_token", &"<redacted>")
            .field("expires_in_seconds", &self.expires_in_seconds)
            .finish()
    }
}

impl ConnectionInvite {
    pub fn to_json_pretty(&self) -> Result<String> {
        serde_json::to_string_pretty(self)
            .map_err(|e| RdError::Protocol(format!("序列化连接邀请失败: {e}")))
    }

    pub fn to_compact_link(&self) -> Result<String> {
        let json = serde_json::to_vec(self)
            .map_err(|e| RdError::Protocol(format!("编码邀请链接失败: {e}")))?;
        Ok(format!("{INVITE_LINK_PREFIX}{}", URL_SAFE_NO_PAD.encode(json)))
    }

    /// Parses either `rd-invite://v1/...` or raw JSON invite, enforcing length, address count,
    /// and local `NetworkMode` relay filtering rules.
    pub fn parse_and_filter(raw: &str, mode: NetworkMode, allowed_custom_relays: &[String]) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_INVITE_TEXT_LEN {
            return Err(RdError::Security("连接邀请文本为空或超出最大长度限制".into()));
        }

        let mut invite: Self = if let Some(b64) = trimmed.strip_prefix(INVITE_LINK_PREFIX) {
            let decoded = URL_SAFE_NO_PAD
                .decode(b64)
                .map_err(|e| RdError::Security(format!("连接邀请编码无效: {e}")))?;
            if decoded.len() > MAX_INVITE_TEXT_LEN {
                return Err(RdError::Security("解码后的邀请体积过大".into()));
            }
            serde_json::from_slice(&decoded)
                .map_err(|e| RdError::Security(format!("邀请 JSON 结构无效: {e}")))?
        } else {
            serde_json::from_str(trimmed)
                .map_err(|e| RdError::Security(format!("邀请 JSON 结构无效: {e}")))?
        };

        if invite.version != 1 {
            return Err(RdError::Security(format!(
                "不支持的连接邀请版本: {}",
                invite.version
            )));
        }
        if invite.endpoint_id.len() != 64 || !invite.endpoint_id.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(RdError::Security("邀请中的 EndpointId 格式无效".into()));
        }
        if invite.invite_id.trim().is_empty() || invite.invite_token.trim().is_empty() {
            return Err(RdError::Security("邀请缺少必需的一次性凭证".into()));
        }

        // Bound and validate direct addresses (reject TUN Fake-IP 198.18.0.0/15 & APIPA 169.254.0.0/16)
        invite.direct_addresses.truncate(MAX_DIRECT_ADDRS);
        invite.direct_addresses.retain(|addr| {
            let Ok(sa) = addr.parse::<SocketAddr>() else {
                return false;
            };
            if is_junk_or_proxy_tun_addr(&sa) {
                return false;
            }
            match mode {
                NetworkMode::LanOnly => is_local_or_private_addr(&sa),
                _ => true,
            }
        });

        // Filter relay URLs per local network policy
        invite.relay_urls.truncate(MAX_RELAY_URLS);
        invite.relay_urls.retain(|url| match mode {
            NetworkMode::LanOnly | NetworkMode::DirectOnly => false,
            NetworkMode::Private => allowed_custom_relays
                .iter()
                .any(|allowed| url.trim_end_matches('/') == allowed.trim_end_matches('/')),
            NetworkMode::Auto => url.starts_with("https://") || url.starts_with("http://"),
        });

        Ok(invite)
    }
}

fn is_junk_or_proxy_tun_addr(sa: &SocketAddr) -> bool {
    match sa.ip() {
        std::net::IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            let is_tun_198_18 = a == 198 && (b == 18 || b == 19);
            is_tun_198_18
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
        }
        std::net::IpAddr::V6(v6) => v6.is_unspecified() || v6.is_multicast(),
    }
}

fn is_local_or_private_addr(sa: &SocketAddr) -> bool {
    match sa.ip() {
        std::net::IpAddr::V4(v4) => v4.is_loopback() || v4.is_private(),
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InviteSummary {
    pub invite_id: String,
    pub expires_in_seconds: u64,
    pub remaining_seconds: u64,
    pub redeemed: bool,
    pub redeemed_by_endpoint: Option<String>,
}

struct IssuedInviteRecord {
    token_hash: [u8; 32],
    expires_at: Instant,
    ttl_seconds: u64,
    redeemed_by: Option<String>,
}

impl Drop for IssuedInviteRecord {
    fn drop(&mut self) {
        self.token_hash.zeroize();
    }
}

/// Host-side single-use invite ledger storing only BLAKE3 token digests and authoritative expiry.
pub struct InviteManager {
    records: Mutex<HashMap<String, IssuedInviteRecord>>,
}

impl std::fmt::Debug for InviteManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InviteManager")
            .field("records_count", &self.records.lock().len())
            .finish()
    }
}

impl Default for InviteManager {
    fn default() -> Self {
        Self::new()
    }
}

impl InviteManager {
    pub fn new() -> Self {
        Self {
            records: Mutex::new(HashMap::new()),
        }
    }

    pub fn issue(
        &self,
        endpoint_id: String,
        relay_urls: Vec<String>,
        direct_addresses: Vec<String>,
        ttl_seconds: u64,
    ) -> ConnectionInvite {
        let mut id_bytes = [0u8; 12];
        let mut tok_bytes = [0u8; 32]; // 256-bit one-time pairing credential
        rand::thread_rng().fill_bytes(&mut id_bytes);
        rand::thread_rng().fill_bytes(&mut tok_bytes);

        let invite_id = hex::encode(id_bytes);
        let invite_token = URL_SAFE_NO_PAD.encode(tok_bytes);
        tok_bytes.zeroize();
        let token_hash = *blake3::hash(invite_token.as_bytes()).as_bytes();

        let mut guard = self.records.lock();
        let now = Instant::now();
        guard.retain(|_, rec| now < rec.expires_at && rec.redeemed_by.is_none());
        guard.insert(
            invite_id.clone(),
            IssuedInviteRecord {
                token_hash,
                expires_at: now + Duration::from_secs(ttl_seconds),
                ttl_seconds,
                redeemed_by: None,
            },
        );

        ConnectionInvite {
            version: 1,
            endpoint_id,
            relay_urls: relay_urls.into_iter().take(MAX_RELAY_URLS).collect(),
            direct_addresses: direct_addresses.into_iter().take(MAX_DIRECT_ADDRS).collect(),
            invite_id,
            invite_token,
            expires_in_seconds: ttl_seconds,
        }
    }

    /// Atomically redeems an invite bound to the TLS-authenticated `controller_endpoint_id`.
    pub fn redeem_atomic(
        &self,
        invite_id: &str,
        presented_token: &str,
        controller_endpoint_id: &str,
    ) -> Result<()> {
        let mut guard = self.records.lock();
        let Some(rec) = guard.get_mut(invite_id) else {
            return Err(RdError::Auth("连接邀请不存在或已过期".into()));
        };

        if Instant::now() >= rec.expires_at {
            guard.remove(invite_id);
            return Err(RdError::Auth("连接邀请已过期".into()));
        }

        if rec.redeemed_by.is_some() {
            return Err(RdError::Auth("该一次性连接邀请已被兑换使用".into()));
        }

        let presented_hash = *blake3::hash(presented_token.as_bytes()).as_bytes();
        // Constant-time comparison
        let mut diff = 0u8;
        for (a, b) in rec.token_hash.iter().zip(presented_hash.iter()) {
            diff |= a ^ b;
        }
        if diff != 0 {
            return Err(RdError::Auth("连接邀请凭证校验失败".into()));
        }

        rec.redeemed_by = Some(controller_endpoint_id.to_string());
        Ok(())
    }

    pub fn revoke_all(&self) {
        self.records.lock().clear();
    }

    pub fn list_active(&self) -> Vec<InviteSummary> {
        let guard = self.records.lock();
        let now = Instant::now();
        guard
            .iter()
            .filter_map(|(id, rec)| {
                if now >= rec.expires_at {
                    return None;
                }
                Some(InviteSummary {
                    invite_id: id.clone(),
                    expires_in_seconds: rec.ttl_seconds,
                    remaining_seconds: rec.expires_at.saturating_duration_since(now).as_secs(),
                    redeemed: rec.redeemed_by.is_some(),
                    redeemed_by_endpoint: rec.redeemed_by.clone(),
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invite_redeems_atomically_once_and_filters_by_mode() {
        let mgr = InviteManager::new();
        let ep = "a".repeat(64);
        let invite = mgr.issue(
            ep.clone(),
            vec!["https://relay.example.com/".into()],
            vec![
                "192.168.1.10:5000".into(),
                "198.18.0.1:5000".into(),
                "169.254.173.86:5000".into(),
                "8.8.8.8:5000".into(),
            ],
            300,
        );

        let link = invite.to_compact_link().unwrap();
        let lan_filtered = ConnectionInvite::parse_and_filter(&link, NetworkMode::LanOnly, &[]).unwrap();
        assert!(lan_filtered.relay_urls.is_empty());
        assert_eq!(lan_filtered.direct_addresses, vec!["192.168.1.10:5000"]);

        let auto_filtered = ConnectionInvite::parse_and_filter(&link, NetworkMode::Auto, &[]).unwrap();
        assert_eq!(
            auto_filtered.direct_addresses,
            vec!["192.168.1.10:5000", "8.8.8.8:5000"]
        );

        // First redemption succeeds
        mgr.redeem_atomic(&invite.invite_id, &invite.invite_token, "peer-1")
            .unwrap();
        // Second redemption (replay) MUST fail
        assert!(mgr
            .redeem_atomic(&invite.invite_id, &invite.invite_token, "peer-1")
            .is_err());
    }
}
