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
    "token",
];

/// Recursively redacts any sensitive key before exporting diagnostic payloads.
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
        _ => {}
    }
}
