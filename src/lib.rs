//! Platform-independent core of the unofficial AutoDisplayChanger application.
pub mod config;
pub mod localization;
pub mod profiles;

#[cfg(windows)]
pub mod windows_watcher;

#[cfg(windows)]
pub mod windows_display;

pub mod watcher;

pub mod service;

pub mod startup_policy;
pub mod tray_behavior;

#[cfg(windows)]
pub mod windows_autostart;
