//! Startup command and visibility policy, independent of Windows APIs.
use std::ffi::OsStr;

pub const START_IN_TRAY: &str = "--start-in-tray";

pub fn command(path: &str, start_in_tray: bool) -> String {
    if start_in_tray {
        format!("\"{path}\" {START_IN_TRAY}")
    } else {
        format!("\"{path}\"")
    }
}

pub fn is_owned(value: &str, path: &str) -> bool {
    value.eq_ignore_ascii_case(&command(path, false))
        || value.eq_ignore_ascii_case(&command(path, true))
}

pub fn start_hidden<I, S>(args: I, tray_available: bool) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    tray_available
        && args
            .into_iter()
            .any(|arg| arg.as_ref() == OsStr::new(START_IN_TRAY))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_autostart_flag_hides_with_a_tray() {
        assert!(!start_hidden(["app.exe"], true));
        assert!(!start_hidden(["app.exe", START_IN_TRAY], false));
        assert!(start_hidden(["app.exe", START_IN_TRAY], true));
        assert!(!start_hidden(["app.exe", "--other"], true));
    }

    #[test]
    fn legacy_and_new_entries_belong_to_same_executable_only() {
        let path = r"C:\My Apps\AutoDisplayChanger.exe";
        assert_eq!(
            command(path, true),
            r#""C:\My Apps\AutoDisplayChanger.exe" --start-in-tray"#
        );
        assert!(is_owned(&command(path, false), path));
        assert!(is_owned(&command(path, true), path));
        assert!(!is_owned(
            &command(r"C:\Other\AutoDisplayChanger.exe", true),
            path
        ));
        assert!(!is_owned(
            &format!("{} --other", command(path, false)),
            path
        ));
    }
}
