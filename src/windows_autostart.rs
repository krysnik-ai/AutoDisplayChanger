//! Per-user logon startup via HKCU Run. No elevation and no shell interpolation.
use crate::startup_policy;
use std::io;
use windows::core::w;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegGetValueW, RegOpenKeyExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ, RRF_RT_REG_SZ,
};

struct Key(HKEY);
impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: this handle was returned by RegOpenKeyExW and is owned by this object.
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}
fn key(write: bool) -> io::Result<Key> {
    let mut handle = HKEY::default();
    let access = if write {
        KEY_QUERY_VALUE | KEY_SET_VALUE
    } else {
        KEY_QUERY_VALUE
    };
    // SAFETY: key path is static and the out pointer refers to valid writable storage.
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run"),
            0,
            access,
            &mut handle,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status.0 as i32));
    }
    Ok(Key(handle))
}
fn executable_path() -> io::Result<String> {
    let exe = std::env::current_exe()?;
    let path = exe
        .to_str()
        .ok_or_else(|| io::Error::other("Путь программы не является Unicode"))?;
    if path.contains('"') {
        return Err(io::Error::other("Недопустимый путь программы"));
    }
    Ok(path.to_owned())
}
fn read(key: &Key) -> io::Result<Option<String>> {
    let mut bytes = 0u32;
    // SAFETY: query size into an initialized out-parameter; no value buffer is passed.
    let status = unsafe {
        RegGetValueW(
            key.0,
            None,
            w!("AutoDisplayChanger"),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut bytes),
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status.0 as i32));
    }
    if bytes > 65536 || bytes % 2 != 0 {
        return Err(io::Error::other("Некорректная запись автозапуска"));
    }
    let mut data = vec![0u16; bytes as usize / 2 + 1];
    // SAFETY: buffer holds at least `bytes` bytes and remains live for the synchronous call.
    let status = unsafe {
        RegGetValueW(
            key.0,
            None,
            w!("AutoDisplayChanger"),
            RRF_RT_REG_SZ,
            None,
            Some(data.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status.0 as i32));
    }
    let end = data.iter().position(|c| *c == 0).unwrap_or(data.len());
    Ok(Some(
        String::from_utf16(&data[..end]).map_err(io::Error::other)?,
    ))
}
pub fn enabled() -> io::Result<bool> {
    let path = executable_path()?;
    let existing = read(&key(false)?)?;
    if let Some(value) = existing {
        if startup_policy::is_owned(&value, &path) {
            // Upgrade the old no-argument entry only for this exact executable.
            if value.eq_ignore_ascii_case(&startup_policy::command(&path, false)) {
                set_enabled(true)?;
            }
            return Ok(true);
        }
    }
    Ok(false)
}
pub fn set_enabled(enabled: bool) -> io::Result<()> {
    let key = key(true)?;
    let path = executable_path()?;
    let expected = startup_policy::command(&path, true);
    if let Some(existing) = read(&key)? {
        if !startup_policy::is_owned(&existing, &path) {
            return Err(io::Error::other("Запись AutoDisplayChanger указывает на другой путь или содержит неизвестные параметры. Проверьте её в реестре; автоматическая замена запрещена."));
        }
        if !enabled {
            // SAFETY: the key and value name are valid; ownership was checked above.
            let status = unsafe { RegDeleteValueW(key.0, w!("AutoDisplayChanger")) };
            if status != ERROR_SUCCESS {
                return Err(io::Error::from_raw_os_error(status.0 as i32));
            }
            return Ok(());
        }
        if existing.eq_ignore_ascii_case(&expected) {
            return Ok(());
        }
    } else if !enabled {
        return Ok(());
    }
    let utf16: Vec<u16> = expected.encode_utf16().chain(Some(0)).collect();
    let bytes: Vec<u8> = utf16.iter().flat_map(|v| v.to_le_bytes()).collect();
    // SAFETY: data is NUL-terminated UTF-16 and the key is open for writing.
    let status =
        unsafe { RegSetValueExW(key.0, w!("AutoDisplayChanger"), 0, REG_SZ, Some(&bytes)) };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status.0 as i32));
    }
    Ok(())
}
