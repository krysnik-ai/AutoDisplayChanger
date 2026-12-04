#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(windows)]
mod native_ui;

#[cfg(windows)]
fn main() {
    if let Err(error) = native_ui::run() {
        native_ui::fatal(&error.to_string());
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("AutoDisplayChanger's graphical interface requires Windows 10/11.");
}
