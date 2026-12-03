#![forbid(unsafe_code)]

//! Versioned JSON IPC protocol, Unix socket client, and CLI types for Kanso.

pub mod cli;
pub mod client;
pub mod protocol;
pub mod socket;

pub use cli::{format_response, run_msg, MsgArgs, MsgCommand};
pub use client::{send_once, EventStream, IpcClient};
pub use protocol::{
    decode_line, encode_line, read_bounded_line, Event, OutputInfo, Request, Response, WindowInfo,
    WorkspaceInfo, MAX_MESSAGE_BYTES, PROTOCOL_VERSION,
};
pub use socket::{default_socket_path, discover_socket_path, fallback_runtime_dir, IpcError};
