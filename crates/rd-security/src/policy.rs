use rd_core::{RdError, Result, SessionPermissions};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecurityAction {
    ViewDesktop,
    ControlMouse,
    ControlKeyboard,
    ReceiveAudio,
    ClipboardRead,
    ClipboardWrite,
    FileUpload,
    FileDownload,
    SwitchDisplay,
}

pub fn authorize_action(perms: &SessionPermissions, action: SecurityAction) -> Result<()> {
    let allowed = match action {
        SecurityAction::ViewDesktop => perms.view_desktop,
        SecurityAction::ControlMouse => perms.control_mouse,
        SecurityAction::ControlKeyboard => perms.control_keyboard,
        SecurityAction::ReceiveAudio => perms.receive_audio,
        SecurityAction::ClipboardRead => perms.clipboard_read,
        SecurityAction::ClipboardWrite => perms.clipboard_write,
        SecurityAction::FileUpload => perms.file_upload,
        SecurityAction::FileDownload => perms.file_download,
        SecurityAction::SwitchDisplay => perms.switch_display,
    };
    if allowed {
        Ok(())
    } else {
        Err(RdError::PermissionDenied(format!(
            "当前会话未授予 {:?} 权限",
            action
        )))
    }
}

const SENSITIVE_KEYS: &[&str] = &[
    "secret_key",
    "private_key",
    "invite_token",
    "resume_token",
    "password",
    "password_hash",
    "clipboard_text",
    "credential",
    "auth_secret",
    "phc",
    "token",
];

fn looks_like_secret_value(s: &str) -> bool {
    let trimmed = s.trim();
    trimmed.starts_with("$argon2")
        || trimmed.contains("$argon2id$")
        || trimmed.contains("rd-invite://v1/")
        || trimmed.contains("-----BEGIN ")
}

/// Recursively redacts any sensitive key or secret-bearing string value before exporting diagnostic payloads.
pub fn sanitize_json_for_export(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                let lower = k.to_ascii_lowercase();
                if SENSITIVE_KEYS.iter().any(|s| lower.contains(s)) {
                    *v = Value::String("<REDACTED>".to_string());
                } else {
                    sanitize_json_for_export(v);
                }
            }
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                sanitize_json_for_export(item);
            }
        }
        Value::String(s) if looks_like_secret_value(s) => {
            *s = "<REDACTED>".to_string();
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sanitize_json_redacts_sensitive_keys_and_secret_value_patterns() {
        let mut payload = json!({
            "endpoint_id": "abc123",
            "nested": {
                "resume_token": "tok_secret_123",
                "host_password_hash": "$argon2id$v=19$m=19456,t=2,p=1$salt$hash",
                "note_with_phc": "leaked $argon2id$v=19$foo",
                "note_with_invite": "link rd-invite://v1/eyJmb28iOiJiYXIifQ"
            }
        });
        sanitize_json_for_export(&mut payload);
        let serialized = serde_json::to_string(&payload).unwrap();
        assert!(!serialized.contains("tok_secret_123"));
        assert!(!serialized.contains("$argon2"));
        assert!(!serialized.contains("rd-invite://v1/"));
        assert_eq!(payload["endpoint_id"], "abc123");
        assert_eq!(payload["nested"]["resume_token"], "<REDACTED>");
        assert_eq!(payload["nested"]["note_with_phc"], "<REDACTED>");
        assert_eq!(payload["nested"]["note_with_invite"], "<REDACTED>");
    }
}
