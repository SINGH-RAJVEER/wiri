//! wiri-shell's UI-free core.
//!
//! - [`model`]: the state a bar renders, kept from wiri's event stream.
//! - [`ipc`]: the named-pipe client that subscribes to the stream and sends commands.
//! - [`taskbar`]: hiding and restoring the Windows taskbar.
//!
//! Nothing here depends on a UI toolkit, so it builds and tests quickly.

pub mod config;
pub mod ipc;
pub mod model;
#[cfg(windows)]
pub mod taskbar;

pub use model::{Command, ShellState, Window, Workspace};
