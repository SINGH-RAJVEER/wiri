//! wiri-shell's UI-free core.
//!
//! - [`model`]: the state a bar renders, kept from wiri's event stream.
//! - [`ipc`]: the named-pipe client that subscribes to the stream and sends commands.
//! - [`config`]: the `shell { }` config section wiri sends.
//! - [`clock`]: the clock's strftime-style format and wake-up schedule.
//! - [`taskbar`]: hiding and restoring the Windows taskbar.
//! - [`providers`]: system state for widgets (audio, network, Bluetooth, power,
//!   media, brightness), one worker thread each, built per Cargo feature.
//!
//! Nothing here depends on a UI toolkit, so it builds and tests quickly.

pub mod clock;
pub mod config;
pub mod ipc;
pub mod model;
#[cfg(all(windows, feature = "provider-notifications"))]
pub mod banners;
#[cfg(windows)]
pub mod providers;
#[cfg(windows)]
pub mod taskbar;

pub use config::ShellConfig;
pub use model::{Command, ShellState, Window, Workspace};
