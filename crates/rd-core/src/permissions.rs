use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionPreset {
    ViewOnly,
    StandardControl,
    FullControl,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPermissions {
    pub view_desktop: bool,
    pub control_mouse: bool,
    pub control_keyboard: bool,
    pub receive_audio: bool,
    pub clipboard_read: bool,
    pub clipboard_write: bool,
    pub file_upload: bool,
    pub file_download: bool,
    pub switch_display: bool,
    /// V1.0 policy enforces unattended = false by default.
    pub unattended: bool,
}

impl Default for SessionPermissions {
    fn default() -> Self {
        Self::from_preset(PermissionPreset::ViewOnly)
    }
}

impl SessionPermissions {
    pub fn from_preset(preset: PermissionPreset) -> Self {
        match preset {
            PermissionPreset::ViewOnly => Self {
                view_desktop: true,
                control_mouse: false,
                control_keyboard: false,
                receive_audio: false,
                clipboard_read: false,
                clipboard_write: false,
                file_upload: false,
                file_download: false,
                switch_display: false,
                unattended: false,
            },
            PermissionPreset::StandardControl => Self {
                view_desktop: true,
                control_mouse: true,
                control_keyboard: true,
                receive_audio: true,
                clipboard_read: false,
                clipboard_write: false,
                file_upload: false,
                file_download: false,
                switch_display: true,
                unattended: false,
            },
            PermissionPreset::FullControl => Self {
                view_desktop: true,
                control_mouse: true,
                control_keyboard: true,
                receive_audio: true,
                clipboard_read: true,
                clipboard_write: true,
                file_upload: true,
                file_download: true,
                switch_display: true,
                unattended: false,
            },
        }
    }

    /// Intersects requested permissions with host maximum allowed policy.
    /// Note: default presets keep `unattended = false`; `unattended` is only true when
    /// explicitly enabled on both sides and permitted by host policy.
    pub fn clamp_to(&self, policy_max: &Self) -> Self {
        Self {
            view_desktop: self.view_desktop && policy_max.view_desktop,
            control_mouse: self.control_mouse && policy_max.control_mouse,
            control_keyboard: self.control_keyboard && policy_max.control_keyboard,
            receive_audio: self.receive_audio && policy_max.receive_audio,
            clipboard_read: self.clipboard_read && policy_max.clipboard_read,
            clipboard_write: self.clipboard_write && policy_max.clipboard_write,
            file_upload: self.file_upload && policy_max.file_upload,
            file_download: self.file_download && policy_max.file_download,
            switch_display: self.switch_display && policy_max.switch_display,
            unattended: self.unattended && policy_max.unattended,
        }
    }

    pub fn is_view_only(&self) -> bool {
        self.view_desktop && !self.control_mouse && !self.control_keyboard
    }
}
