//! Umbriel IPC client and compositor state for rusti.

pub mod client;
pub mod preview;
pub mod protocol;
pub mod state;

pub use client::{
    DEFAULT_ACTION_TIMEOUT, MAX_LINE_BYTES, UmbrielClient, UmbrielError, resolve_socket_path,
    resolve_socket_path_from_env,
};
pub use protocol::{
    LogicalSize, Output, Overview, Position, Rect, UmbrielAction, UmbrielEvent, Window, Workspace,
};
pub use state::CompositorState;
