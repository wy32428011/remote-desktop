pub mod constants;
pub mod framing;
pub mod nal;
pub mod video;

pub mod pb {
    include!(concat!(env!("OUT_DIR"), "/rd.proto.v1.rs"));
}

pub use constants::{
    ChannelId, MessageType, ALPN, DATAGRAM_PREFIX_SIZE, MAX_CLIPBOARD_BYTES,
    MAX_CONTROL_LEN, MAX_CONTROL_PAYLOAD, MIN_CONTROL_LEN, PROTOCOL_VERSION,
    PROTOCOL_VERSION_U8, STREAM_HEADER_SIZE, VIDEO_HEADER_SIZE,
};
pub use framing::{
    AudioDatagramPacket, ClipboardStreamHeader, ControlFrame, DatagramPrefix,
    PointerMotionDatagram, StreamHeader, read_clipboard_stream, read_control_frame,
    read_stream_header, write_clipboard_stream, write_control_frame, write_stream_header,
};
pub use video::{
    VideoFragmentHeader, VideoFragmenter, VideoReassembler, ReassembledVideoFrame,
    ReassemblerConfig, VIDEO_FLAG_FULL_RANGE, VIDEO_FLAG_HDR, VIDEO_FLAG_KEYFRAME,
    VIDEO_FLAG_STILL_REFINE, VIDEO_FLAGS_V1_MASK,
};
