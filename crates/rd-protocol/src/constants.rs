pub const ALPN: &[u8] = b"remote-desktop/1";
pub const PROTOCOL_VERSION: u16 = 1;
pub const PROTOCOL_VERSION_U8: u8 = 1;

pub const STREAM_HEADER_SIZE: usize = 8;
pub const DATAGRAM_PREFIX_SIZE: usize = 8;
pub const VIDEO_HEADER_SIZE: usize = 36;

pub const CONTROL_HEADER_SIZE: usize = 16;
pub const MIN_CONTROL_LEN: usize = CONTROL_HEADER_SIZE;
pub const MAX_CONTROL_LEN: usize = 65_536;
pub const MAX_CONTROL_PAYLOAD: usize = MAX_CONTROL_LEN - CONTROL_HEADER_SIZE;
pub const MAX_CLIPBOARD_BYTES: usize = 1_048_576;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ChannelId {
    SessionControl = 0,
    KeyboardButton = 1,
    PointerMotion = 2,
    Video = 3,
    Audio = 4,
    Clipboard = 5,
    FileTransfer = 6,
    Telemetry = 7,
    DisplayManagement = 8,
}

impl TryFrom<u8> for ChannelId {
    type Error = rd_core::RdError;

    fn try_from(v: u8) -> Result<Self, Self::Error> {
        match v {
            0 => Ok(Self::SessionControl),
            1 => Ok(Self::KeyboardButton),
            2 => Ok(Self::PointerMotion),
            3 => Ok(Self::Video),
            4 => Ok(Self::Audio),
            5 => Ok(Self::Clipboard),
            6 => Ok(Self::FileTransfer),
            7 => Ok(Self::Telemetry),
            8 => Ok(Self::DisplayManagement),
            _ => Err(rd_core::RdError::Protocol(format!("未知通道编号: {v}"))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum MessageType {
    ClientHello = 1001,
    HostHello = 1002,
    AuthRequest = 1003,
    AuthResult = 1004,
    SessionStart = 1101,
    SessionStop = 1102,
    SessionResume = 1103,
    VideoConfig = 1201,
    VideoConfigAck = 1202,
    RequestKeyframe = 1203,
    SetQuality = 1204,
    AudioControl = 1205,
    InputEvent = 1301,
    InputReset = 1302,
    Ping = 1401,
    Pong = 1402,
    ClipboardUpdate = 1501,
    FileOffer = 1601,
    FileAccept = 1602,
    DisplayList = 1701,
    DisplaySwitch = 1702,
    ReceiverReport = 1801,
    QosStatus = 1802,
    Error = 1901,
}

impl TryFrom<u16> for MessageType {
    type Error = rd_core::RdError;

    fn try_from(v: u16) -> std::result::Result<Self, rd_core::RdError> {
        match v {
            1001 => Ok(Self::ClientHello),
            1002 => Ok(Self::HostHello),
            1003 => Ok(Self::AuthRequest),
            1004 => Ok(Self::AuthResult),
            1101 => Ok(Self::SessionStart),
            1102 => Ok(Self::SessionStop),
            1103 => Ok(Self::SessionResume),
            1201 => Ok(Self::VideoConfig),
            1202 => Ok(Self::VideoConfigAck),
            1203 => Ok(Self::RequestKeyframe),
            1204 => Ok(Self::SetQuality),
            1205 => Ok(Self::AudioControl),
            1301 => Ok(Self::InputEvent),
            1302 => Ok(Self::InputReset),
            1401 => Ok(Self::Ping),
            1402 => Ok(Self::Pong),
            1501 => Ok(Self::ClipboardUpdate),
            1601 => Ok(Self::FileOffer),
            1602 => Ok(Self::FileAccept),
            1701 => Ok(Self::DisplayList),
            1702 => Ok(Self::DisplaySwitch),
            1801 => Ok(Self::ReceiverReport),
            1802 => Ok(Self::QosStatus),
            1901 => Ok(Self::Error),
            _ => Err(rd_core::RdError::Protocol(format!("未知控制消息类型: {v}"))),
        }
    }
}
