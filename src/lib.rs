//! Platform-independent core for an **incomplete** unofficial Rust port.
//! The experimental GUI and Windows backend do not yet provide full feature parity.
pub mod config;
pub mod profiles;

#[cfg(windows)]
pub mod windows_watcher;

#[cfg(windows)]
pub mod windows_display;

pub mod watcher;

pub mod service;

pub mod tray_behavior;

pub mod autostart;

#[cfg(windows)]
pub mod windows_autostart;
