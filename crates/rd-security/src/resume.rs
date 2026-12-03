use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use parking_lot::Mutex;
use rand::RngCore;
use rd_core::{unix_ms, RdError, Result, SessionPermissions};
use std::collections::HashMap;
use std::time::{Duration, Instant};

struct ResumeRecord {
    token_hash: [u8; 32],
    host_id: String,
    client_id: String,
    session_id: String,
    permissions: SessionPermissions,
    expires_at: Instant,
}

/// Manages short-lived session resume tokens bound to `(host_id, client_id, session_id, permissions)`.
/// Consumed atomically and rotated on each successful resume; invalidated immediately on stop/revoke.
pub struct ResumeTokenManager {
    ttl: Duration,
    records: Mutex<HashMap<String, ResumeRecord>>,
}

impl ResumeTokenManager {
    pub fn new(ttl_ms: u64) -> Self {
        Self {
            ttl: Duration::from_millis(ttl_ms.max(5_000)),
            records: Mutex::new(HashMap::new()),
        }
    }

    pub fn issue(
        &self,
        host_id: &str,
        client_id: &str,
        session_id: &str,
        permissions: SessionPermissions,
    ) -> (String, u64) {
        let mut raw = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut raw);
        let token = URL_SAFE_NO_PAD.encode(raw);
        let token_hash = *blake3::hash(token.as_bytes()).as_bytes();
        let now = Instant::now();
        let expires_at = now + self.ttl;
        let expires_unix_ms = unix_ms() + self.ttl.as_millis() as u64;

        let mut guard = self.records.lock();
        guard.retain(|_, r| now < r.expires_at);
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
    pub fn consume_and_rotate(
        &self,
        host_id: &str,
        client_id: &str,
        session_id: &str,
        presented_token: &str,
    ) -> Result<(SessionPermissions, String, u64)> {
        let rec = {
            let mut guard = self.records.lock();
            guard.remove(session_id)
        }
        .ok_or_else(|| RdError::Auth("会话恢复凭证不存在或已失效".into()))?;

        if Instant::now() >= rec.expires_at {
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

        let (next_token, next_exp) = self.issue(host_id, client_id, session_id, rec.permissions);
        Ok((rec.permissions, next_token, next_exp))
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

        // Wrong peer fails and consumes/invalidates or rejects
        assert!(mgr.consume_and_rotate("host1", "attacker", "sess1", &tok1).is_err());

        let (tok2, _) = mgr.issue("host1", "client2", "sess2", perms);
        let (_, tok3, _) = mgr
            .consume_and_rotate("host1", "client2", "sess2", &tok2)
            .unwrap();
        // Old token cannot be replayed
        assert!(mgr.consume_and_rotate("host1", "client2", "sess2", &tok2).is_err());
        // Revoking invalidates current token
        mgr.revoke_session("sess2");
        assert!(mgr.consume_and_rotate("host1", "client2", "sess2", &tok3).is_err());
    }
}
