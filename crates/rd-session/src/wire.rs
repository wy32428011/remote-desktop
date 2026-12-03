use rd_core::{
    CapabilityManifest, CodecProfile, DisplayInfo, DisplayRotation, PermissionPreset,
    SessionPermissions, SurfaceFormat, VideoCodec,
};
use rd_protocol::pb;

pub fn random_hex_id() -> String {
    let mut b = [0u8; 16];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut b);
    hex::encode(b)
}

pub fn perms_to_proto(p: &SessionPermissions) -> pb::PermissionSetProto {
    pb::PermissionSetProto {
        view_desktop: p.view_desktop,
        control_mouse: p.control_mouse,
        control_keyboard: p.control_keyboard,
        receive_audio: p.receive_audio,
        clipboard_read: p.clipboard_read,
        clipboard_write: p.clipboard_write,
        file_upload: p.file_upload,
        file_download: p.file_download,
        switch_display: p.switch_display,
        unattended: p.unattended,
    }
}

pub fn perms_from_proto(p: &pb::PermissionSetProto) -> SessionPermissions {
    SessionPermissions {
        view_desktop: p.view_desktop,
        control_mouse: p.control_mouse,
        control_keyboard: p.control_keyboard,
        receive_audio: p.receive_audio,
        clipboard_read: p.clipboard_read,
        clipboard_write: p.clipboard_write,
        file_upload: p.file_upload,
        file_download: p.file_download,
        switch_display: p.switch_display,
        unattended: p.unattended,
    }
}

pub fn preset_from_str(s: &str) -> PermissionPreset {
    match s.trim().to_ascii_lowercase().as_str() {
        "full" | "full_control" => PermissionPreset::FullControl,
        "standard" | "standard_control" => PermissionPreset::StandardControl,
        _ => PermissionPreset::ViewOnly,
    }
}

pub fn caps_to_proto(c: &CapabilityManifest) -> pb::CapabilityManifestProto {
    pb::CapabilityManifestProto {
        video_encode: c
            .video_encode
            .iter()
            .map(|p| pb::CodecProfileProto {
                codec: p.codec.as_str().to_string(),
                profile: p.profile.clone(),
                width: p.width,
                height: p.height,
                fps: p.fps,
                surface: p.surface.as_str().to_string(),
                hardware: p.hardware,
            })
            .collect(),
        video_decode: c
            .video_decode
            .iter()
            .map(|p| pb::CodecProfileProto {
                codec: p.codec.as_str().to_string(),
                profile: p.profile.clone(),
                width: p.width,
                height: p.height,
                fps: p.fps,
                surface: p.surface.as_str().to_string(),
                hardware: p.hardware,
            })
            .collect(),
        hdr: c.hdr,
    }
}

pub fn caps_from_proto(c: Option<&pb::CapabilityManifestProto>) -> CapabilityManifest {
    let Some(c) = c else {
        return CapabilityManifest::default();
    };
    let map_list = |items: &[pb::CodecProfileProto]| -> Vec<CodecProfile> {
        items
            .iter()
            .filter_map(|p| {
                Some(CodecProfile {
                    codec: VideoCodec::from_wire_str(&p.codec)?,
                    profile: p.profile.clone(),
                    width: p.width,
                    height: p.height,
                    fps: p.fps,
                    surface: SurfaceFormat::from_wire_str(&p.surface),
                    hardware: p.hardware,
                })
            })
            .collect()
    };
    CapabilityManifest {
        video_encode: map_list(&c.video_encode),
        video_decode: map_list(&c.video_decode),
        hdr: c.hdr,
    }
}

pub fn display_to_proto(d: &DisplayInfo) -> pb::DisplayInfoProto {
    pb::DisplayInfoProto {
        id: d.id.clone(),
        numeric_id: d.numeric_id,
        name: d.name.clone(),
        adapter_name: d.adapter_name.clone(),
        width: d.width,
        height: d.height,
        refresh_hz: d.refresh_hz,
        x: d.x,
        y: d.y,
        rotation: match d.rotation {
            DisplayRotation::Deg0 => 0,
            DisplayRotation::Deg90 => 90,
            DisplayRotation::Deg180 => 180,
            DisplayRotation::Deg270 => 270,
        },
        is_primary: d.is_primary,
        scale_factor: d.scale_factor,
    }
}

pub fn display_from_proto(d: &pb::DisplayInfoProto) -> DisplayInfo {
    DisplayInfo {
        id: d.id.clone(),
        numeric_id: d.numeric_id,
        name: d.name.clone(),
        adapter_name: d.adapter_name.clone(),
        width: d.width,
        height: d.height,
        refresh_hz: d.refresh_hz,
        x: d.x,
        y: d.y,
        rotation: match d.rotation {
            90 => DisplayRotation::Deg90,
            180 => DisplayRotation::Deg180,
            270 => DisplayRotation::Deg270,
            _ => DisplayRotation::Deg0,
        },
        is_primary: d.is_primary,
        scale_factor: d.scale_factor,
    }
}
