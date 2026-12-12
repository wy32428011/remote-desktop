use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use parking_lot::Mutex;
use rand::RngCore;
use rd_core::{unix_ms, RdError, Result, SessionPermissions};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use zeroize::Zeroize;

const MAX_RESUME_RECORDS: usize = 256;
const MAX_RESUME_TOKEN_LEN: usize = 256;

struct ResumeRecord {
    token_hash: [u8; 32],
    host_id: String,
    client_id: String,
    session_id: String,
    permissions: SessionPermissions,
    expires_at: Instant,
}

impl Drop for ResumeRecord {
    fn drop(&mut self) {
        self.token_hash.zeroize();
    }
}

/// Manages short-lived session resume tokens bound to `(host_id, client_id, session_id, permissions)`.
/// Consumed atomically and rotated on each successful resume; invalidated immediately on stop/revoke.
pub struct ResumeTokenManager {
    ttl_ms: AtomicU64,
    records: Mutex<HashMap<String, ResumeRecord>>,
}

impl std::fmt::Debug for ResumeTokenManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResumeTokenManager")
            .field("ttl_ms", &self.ttl_ms.load(Ordering::Relaxed))
            .field("active_records", &self.records.lock().len())
            .finish()
    }
}

impl ResumeTokenManager {
    pub fn new(ttl_ms: u64) -> Self {
        Self {
            ttl_ms: AtomicU64::new(ttl_ms.clamp(5_000, 300_000)),
            records: Mutex::new(HashMap::new()),
        }
    }

    pub fn set_ttl_ms(&self, ttl_ms: u64) {
        self.ttl_ms
            .store(ttl_ms.clamp(200, 300_000), Ordering::Relaxed);
    }

    pub fn ttl(&self) -> Duration {
        Duration::from_millis(self.ttl_ms.load(Ordering::Relaxed))
    }

    fn generate_token_and_hash() -> (String, [u8; 32]) {
        let mut raw = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut raw);
        let token = URL_SAFE_NO_PAD.encode(raw);
        raw.zeroize();
        let token_hash = *blake3::hash(token.as_bytes()).as_bytes();
        (token, token_hash)
    }

    pub fn issue(
        &self,
        host_id: &str,
        client_id: &str,
        session_id: &str,
        permissions: SessionPermissions,
    ) -> (String, u64) {
        let (token, token_hash) = Self::generate_token_and_hash();
        let ttl = self.ttl();
        let now = Instant::now();
        let expires_at = now + ttl;
        let expires_unix_ms = unix_ms() + ttl.as_millis() as u64;

        let mut guard = self.records.lock();
        guard.retain(|_, r| now < r.expires_at);
        if guard.len() >= MAX_RESUME_RECORDS && !guard.contains_key(session_id) {
            if let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, r)| r.expires_at)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }
        guard.insert(
            session_id.to_string(),
            ResumeRecord {
                token_hash,
                host_id: host_id.to_string(),
                client_id: client_id.to_string(),
                session_id: session_id.to_string(),
                permissions,
                expires_at,
            },
        );
        (token, expires_unix_ms)
    }

    /// Validates, atomically consumes, and rotates the resume token if still within window and identities match.
    /// Rejects unauthorized third-party peers without destroying the legitimate peer's active resume record.
    pub fn consume_and_rotate(
        &self,
        host_id: &str,
        client_id: &str,
        session_id: &str,
        presented_token: &str,
    ) -> Result<(SessionPermissions, String, u64)> {
        if session_id.is_empty()
            || session_id.len() > 128
            || presented_token.is_empty()
            || presented_token.len() > MAX_RESUME_TOKEN_LEN
        {
            return Err(RdError::Auth("会话恢复凭证格式无效".into()));
        }

        let now = Instant::now();
        let ttl = self.ttl();
        let mut guard = self.records.lock();
        let Some(rec) = guard.get_mut(session_id) else {
            return Err(RdError::Auth("会话恢复凭证不存在或已失效".into()));
        };

        if now >= rec.expires_at {
            guard.remove(session_id);
            return Err(RdError::Auth("会话恢复窗口已超时".into()));
        }
        if rec.host_id != host_id || rec.client_id != client_id || rec.session_id != session_id {
            return Err(RdError::Auth("会话恢复凭证与当前设备身份不匹配".into()));
        }

        let presented_hash = *blake3::hash(presented_token.as_bytes()).as_bytes();
        let mut diff = 0u8;
        for (a, b) in rec.token_hash.iter().zip(presented_hash.iter()) {
            diff |= a ^ b;
        }
        if diff != 0 {
            return Err(RdError::Auth("会话恢复凭证无效".into()));
        }

        let (next_token, next_hash) = Self::generate_token_and_hash();
        rec.token_hash.zeroize();
        rec.token_hash = next_hash;
        rec.expires_at = now + ttl;
        let next_exp = unix_ms() + ttl.as_millis() as u64;
        let perms = rec.permissions;
        Ok((perms, next_token, next_exp))
    }

    pub fn revoke_session(&self, session_id: &str) {
        self.records.lock().remove(session_id);
    }

    pub fn revoke_all(&self) {
        self.records.lock().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_token_rotates_and_rejects_replay_or_wrong_peer() {
        let mgr = ResumeTokenManager::new(30_000);
        let perms = SessionPermissions::default();
        let (tok1, _) = mgr.issue("host1", "client1", "sess1", perms);

        // Wrong peer fails WITHOUT destroying legitimate client1's active resume record (anti-DoS)
        assert!(mgr.consume_and_rotate("host1", "attacker", "sess1", &tok1).is_err());
        assert!(mgr.consume_and_rotate("host1", "client1", "sess1", "wrong-tok").is_err());
        let (_, rotated_tok1, _) = mgr
            .consume_and_rotate("host1", "client1", "sess1", &tok1)
            .expect("legitimate client1 must still be able to resume after attacker probe");
        assert_ne!(rotated_tok1, tok1);

        let (tok2, _) = mgr.issue("host1", "client2", "sess2", perms);
        let (_, tok3, _) = mgr
            .consume_and_rotate("host1", "client2", "sess2", &tok2)
            .unwrap();
        // Old token cannot be replayed
        assert!(mgr.consume_and_rotate("host1", "client2", "sess2", &tok2).is_err());
        // Revoking invalidates current token
        mgr.revoke_session("sess2");
        assert!(mgr.consume_and_rotate("host1", "client2", "sess2", &tok3).is_err());

        // Short TTL expiration test
        mgr.set_ttl_ms(200);
        let (tok_exp, _) = mgr.issue("host1", "client3", "sess3", perms);
        std::thread::sleep(Duration::from_millis(240));
        assert!(mgr.consume_and_rotate("host1", "client3", "sess3", &tok_exp).is_err());
    }
}
