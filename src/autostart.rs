//! Safe construction of the per-user Task Scheduler XML; no shell command interpolation.
use std::io;

pub const TASK_MARKER: &str = "AutoDisplayChanger per-user logon task v1";

pub fn validate_sid(sid: &str) -> bool {
    let mut parts = sid.split('-');
    parts.next() == Some("S")
        && parts.next() == Some("1")
        && {
            let rest: Vec<_> = parts.collect();
            rest.len() >= 2
                && rest.len() <= 16
                && rest
                    .iter()
                    .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        }
        && sid.len() <= 184
}

/// Extract an ASCII SID from whoami's output regardless of the console code page.
pub fn sid_from_whoami(output: &[u8]) -> io::Result<String> {
    let mut found = None;
    for (index, _) in output.windows(4).enumerate().filter(|(_, w)| *w == b"S-1-") {
        let end = output[index..]
            .iter()
            .position(|c| !c.is_ascii_digit() && *c != b'-' && *c != b'S')
            .map_or(output.len(), |n| index + n);
        let sid = std::str::from_utf8(&output[index..end]).map_err(io::Error::other)?;
        if validate_sid(sid) {
            if found.is_some() {
                return Err(io::Error::other("multiple user SIDs in whoami output"));
            }
            found = Some(sid.to_owned());
        }
    }
    found.ok_or_else(|| io::Error::other("unable to determine the current user's SID"))
}

fn xml_escape(value: &str) -> io::Result<String> {
    if value
        .chars()
        .any(|c| matches!(c as u32, 0..=8 | 11 | 12 | 14..=31 | 0xfffe | 0xffff))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid XML character",
        ));
    }
    Ok(value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;"))
}

pub fn task_name(sid: &str) -> io::Result<String> {
    if !validate_sid(sid) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid user SID",
        ));
    }
    Ok(format!("AutoDisplayChanger-{sid}"))
}

/// Absolute exe path is supplied by `current_exe`; command is an XML element, not a shell string.
pub fn task_xml(sid: &str, executable: &str) -> io::Result<String> {
    if !validate_sid(sid) || executable.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid task identity or executable",
        ));
    }
    let command = xml_escape(executable)?;
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
<RegistrationInfo><Description>{TASK_MARKER}</Description></RegistrationInfo>
<Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{sid}</UserId></LogonTrigger></Triggers>
<Principals><Principal id="Author"><UserId>{sid}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>HighestAvailable</RunLevel></Principal></Principals>
<Settings><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy><DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries><StopIfGoingOnBatteries>false</StopIfGoingOnBatteries><StartWhenAvailable>true</StartWhenAvailable><ExecutionTimeLimit>PT0S</ExecutionTimeLimit></Settings>
<Actions Context="Author"><Exec><Command>{command}</Command></Exec></Actions>
</Task>"#
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sid_parsing_is_codepage_independent_and_strict() {
        assert_eq!(
            sid_from_whoami(b"\xff\xfe name,\"S-1-5-21-123-456-789-1001\"\r\n")
                .ok()
                .as_deref(),
            Some("S-1-5-21-123-456-789-1001")
        );
        assert!(sid_from_whoami(b"no sid").is_err());
        assert!(sid_from_whoami(b"S-1-5-21 S-1-5-22").is_err());
        assert!(!validate_sid("S-1-5-21<evil>"));
    }
    #[test]
    fn xml_escapes_path_and_requests_interactive_highest_run_level() -> io::Result<()> {
        let xml = task_xml("S-1-5-21-123", r"C:\A & B\app.exe")?;
        assert!(xml.contains(r"C:\A &amp; B\app.exe"));
        assert!(xml.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(xml.contains("<RunLevel>HighestAvailable</RunLevel>"));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(task_xml("bad", "app.exe").is_err());
        assert!(task_xml("S-1-5-21", "bad\u{1}path").is_err());
        Ok(())
    }
}
