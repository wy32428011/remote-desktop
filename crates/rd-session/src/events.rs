use rd_core::SessionPermissions;
use rd_network::PathSnapshot;
use serde::{Deserialize, Serialize};

use crate::state::{PendingAuthPrompt, PendingFileOfferPrompt, SessionFsmState, SessionRole, TransferUiItem};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEvent {
    NodeStarted {
        endpoint_id: String,
        device_name: String,
    },
    SessionStateChanged {
        state: SessionFsmState,
        role: SessionRole,
        session_id: String,
        peer_endpoint_id: String,
        peer_name: String,
        session_epoch: u32,
    },
    AuthPromptRequested(PendingAuthPrompt),
    PermissionsUpdated {
        session_id: String,
        permissions: SessionPermissions,
    },
    PathUpdated(PathSnapshot),
    AudioNotice {
        available: bool,
        message: String,
    },
    FileOfferReceived(PendingFileOfferPrompt),
    FileTransferUpdated(TransferUiItem),
    SecurityAuditLogged {
        event_type: String,
        peer_id: String,
        detail: String,
    },
    EmergencyStopped {
        reason: String,
    },
    Notice {
        level: String,
        message: String,
    },
}
