//! Opt-in per-user elevated logon task, implemented through the system's schtasks.exe.
//! No command shell is used and an existing task is never overwritten.
use crate::autostart::{self, TASK_MARKER};
use std::io::{self, Write};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
fn system_program(name: &str) -> io::Result<PathBuf> {
    let mut buffer = vec![0u16; 32768];
    // SAFETY: the writable buffer is valid and covers the advertised length.
    let len = unsafe { GetSystemDirectoryW(Some(&mut buffer)) } as usize;
    if len == 0 || len >= buffer.len() {
        return Err(io::Error::last_os_error());
    }
    let dir = String::from_utf16(&buffer[..len]).map_err(io::Error::other)?;
    Ok(PathBuf::from(dir).join(name))
}
fn execute(name: &str, args: &[&str]) -> io::Result<Output> {
    Command::new(system_program(name)?)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
}
fn require_success(output: Output, action: &str) -> io::Result<Output> {
    if output.status.success() {
        Ok(output)
    } else {
        Err(io::Error::other(format!(
            "{action}: код {}. Проверьте права администратора и Планировщик заданий.",
            output.status
        )))
    }
}
fn current_sid() -> io::Result<String> {
    let output = require_success(
        execute("whoami.exe", &["/user", "/fo", "csv", "/nh"])?,
        "Не удалось определить пользователя",
    )?;
    autostart::sid_from_whoami(&output.stdout)
}
fn decoded_xml(bytes: &[u8]) -> String {
    let is_utf16 =
        bytes.starts_with(&[0xff, 0xfe]) || bytes.chunks_exact(2).take(20).any(|p| p[1] == 0);
    if is_utf16 {
        let words: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|p| u16::from_le_bytes([p[0], p[1]]))
            .collect();
        String::from_utf16_lossy(&words)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

/// Create only if absent; registration requiring elevation fails explicitly, without overwriting.
pub fn enable() -> io::Result<()> {
    let sid = current_sid()?;
    let name = autostart::task_name(&sid)?;
    let executable = std::env::current_exe()?;
    let executable = executable
        .to_str()
        .ok_or_else(|| io::Error::other("Путь к EXE не является корректной строкой Unicode"))?;
    let xml = autostart::task_xml(&sid, executable)?;
    let mut file = tempfile::NamedTempFile::new()?;
    file.write_all(&[0xff, 0xfe])?;
    for unit in xml.encode_utf16() {
        file.write_all(&unit.to_le_bytes())?;
    }
    file.flush()?;
    let path = file
        .path()
        .to_str()
        .ok_or_else(|| io::Error::other("Путь временного файла не является строкой Unicode"))?;
    require_success(
        execute("schtasks.exe", &["/Create", "/TN", &name, "/XML", path])?,
        "Не удалось создать задачу (возможно, она уже существует)",
    )?;
    Ok(())
}

/// Only remove a task containing the application's explicit ownership marker.
pub fn disable() -> io::Result<()> {
    let sid = current_sid()?;
    let name = autostart::task_name(&sid)?;
    let output = require_success(
        execute("schtasks.exe", &["/Query", "/TN", &name, "/XML"])?,
        "Не удалось прочитать задачу",
    )?;
    let marker = format!("<Description>{TASK_MARKER}</Description>");
    if !decoded_xml(&output.stdout).contains(&marker) {
        return Err(io::Error::other(
            "Задача не содержит идентификатор AutoDisplayChanger; удаление запрещено",
        ));
    }
    require_success(
        execute("schtasks.exe", &["/Delete", "/TN", &name, "/F"])?,
        "Не удалось удалить задачу",
    )?;
    Ok(())
}
