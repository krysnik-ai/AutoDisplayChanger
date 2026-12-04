//! Platform-independent tray policy; a missing tray must never make the UI inaccessible.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum CloseAction {
    Hide,
    Exit,
}
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum MinimizeAction {
    Hide,
    LeaveMinimized,
}
pub fn on_close(close_to_tray: bool, tray_available: bool) -> CloseAction {
    if close_to_tray && tray_available {
        CloseAction::Hide
    } else {
        CloseAction::Exit
    }
}
pub fn on_minimize(minimize_to_tray: bool, tray_available: bool) -> MinimizeAction {
    if minimize_to_tray && tray_available {
        MinimizeAction::Hide
    } else {
        MinimizeAction::LeaveMinimized
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn close_and_minimize_respect_settings_and_missing_tray() {
        for setting in [false, true] {
            assert_eq!(on_close(setting, false), CloseAction::Exit);
            assert_eq!(on_minimize(setting, false), MinimizeAction::LeaveMinimized);
        }
        assert_eq!(on_close(true, true), CloseAction::Hide);
        assert_eq!(on_close(false, true), CloseAction::Exit);
        assert_eq!(on_minimize(true, true), MinimizeAction::Hide);
        assert_eq!(on_minimize(false, true), MinimizeAction::LeaveMinimized);
    }
}
