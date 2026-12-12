use argon2::{
    password_hash::{phc::PasswordHash, PasswordHasher, PasswordVerifier},
    Argon2,
};
use parking_lot::Mutex;
use rd_core::{RdError, Result};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Maximum accepted UTF-8 byte length for passwords to prevent Argon2id CPU DoS payloads.
pub const MAX_PASSWORD_BYTES: usize = 512;
const MAX_TRACKED_PEERS: usize = 1024;

#[derive(Default)]
struct AttemptBucket {
    failures: u32,
    blocked_until: Option<Instant>,
}

/// Per-peer + global exponential backoff rate limiter against password brute force.
pub struct AuthRateLimiter {
    max_attempts: u32,
    peers: Mutex<HashMap<String, AttemptBucket>>,
    global_failures: Mutex<(u32, Option<Instant>)>,
}

impl AuthRateLimiter {
    pub fn new(max_attempts: u32) -> Self {
        Self {
            max_attempts: max_attempts.max(1),
            peers: Mutex::new(HashMap::new()),
            global_failures: Mutex::new((0, None)),
        }
    }

    pub fn check_allowed(&self, peer_id: &str) -> std::result::Result<(), u32> {
        let now = Instant::now();
        {
            let g = self.global_failures.lock();
            if let Some(until) = g.1 {
                if now < until {
                    return Err(until.duration_since(now).as_millis() as u32);
                }
            }
        }
        let peers = self.peers.lock();
        if let Some(bucket) = peers.get(peer_id) {
            if let Some(until) = bucket.blocked_until {
                if now < until {
                    return Err(until.duration_since(now).as_millis() as u32);
                }
            }
        }
        Ok(())
    }

    pub fn record_failure(&self, peer_id: &str) -> u32 {
        let now = Instant::now();
        let mut peers = self.peers.lock();
        if peers.len() >= MAX_TRACKED_PEERS && !peers.contains_key(peer_id) {
            peers.retain(|_, b| b.blocked_until.is_some_and(|until| now < until));
        }
        let entry = peers.entry(peer_id.to_string()).or_default();
        entry.failures = entry.failures.saturating_add(1);
        let backoff_secs = if entry.failures >= self.max_attempts {
            let exp = (entry.failures - self.max_attempts).min(6);
            5u64 << exp
        } else {
            1u64 << (entry.failures.saturating_sub(1)).min(3)
        };
        let until = now + Duration::from_secs(backoff_secs);
        entry.blocked_until = Some(until);

        let mut g = self.global_failures.lock();
        g.0 = g.0.saturating_add(1);
        if g.0 >= self.max_attempts * 4 {
            g.1 = Some(now + Duration::from_secs(30));
        }

        (backoff_secs * 1000) as u32
    }

    pub fn record_success(&self, peer_id: &str) {
        self.peers.lock().remove(peer_id);
        let mut g = self.global_failures.lock();
        g.0 = 0;
        g.1 = None;
    }
}

pub struct PasswordGuard;

impl PasswordGuard {
    pub fn is_valid_phc_hash(phc_hash: &str) -> bool {
        let trimmed = phc_hash.trim();
        if trimmed.is_empty() || trimmed.len() > 512 {
            return false;
        }
        let Ok(parsed) = PasswordHash::new(trimmed) else {
            return false;
        };
        parsed.algorithm.as_str().starts_with("argon2")
    }

    pub fn hash_password(password: &str) -> Result<String> {
        if password.trim().is_empty() {
            return Err(RdError::Auth("访问密码不能为空".into()));
        }
        if password.len() > MAX_PASSWORD_BYTES {
            return Err(RdError::Auth(format!(
                "访问密码长度不能超过 {MAX_PASSWORD_BYTES} 字节"
            )));
        }
        let phc = Argon2::default()
            .hash_password(password.as_bytes())
            .map_err(|e| RdError::Security(format!("Argon2id 密码哈希失败: {e}")))?;
        Ok(phc.to_string())
    }

    pub fn verify_password(password: &str, phc_hash: &str) -> bool {
        if password.is_empty()
            || password.len() > MAX_PASSWORD_BYTES
            || !Self::is_valid_phc_hash(phc_hash)
        {
            return false;
        }
        let Ok(parsed) = PasswordHash::new(phc_hash.trim()) else {
            return false;
        };
        Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argon2id_hashes_and_rate_limits_failures() {
        let hash = PasswordGuard::hash_password("S3cur3-P@ss!").unwrap();
        assert!(PasswordGuard::is_valid_phc_hash(&hash));
        assert!(!PasswordGuard::is_valid_phc_hash("plaintext-not-phc"));
        assert!(!PasswordGuard::is_valid_phc_hash(""));
        assert!(PasswordGuard::verify_password("S3cur3-P@ss!", &hash));
        assert!(!PasswordGuard::verify_password("wrong", &hash));

        // Oversized password must be rejected before invoking Argon2id
        let huge = "A".repeat(MAX_PASSWORD_BYTES + 1);
        assert!(PasswordGuard::hash_password(&huge).is_err());
        assert!(!PasswordGuard::verify_password(&huge, &hash));

        let limiter = AuthRateLimiter::new(3);
        assert!(limiter.check_allowed("peerA").is_ok());
        let retry_ms = limiter.record_failure("peerA");
        assert!(retry_ms >= 1000);
        assert!(limiter.check_allowed("peerA").is_err());
        limiter.record_success("peerA");
        assert!(limiter.check_allowed("peerA").is_ok());
    }
}
