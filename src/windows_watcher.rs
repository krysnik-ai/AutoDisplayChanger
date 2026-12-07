//! Windows-only top-level window enumeration. No UI state is accessed here.
use crate::profiles::{Executable, Window};
use crate::watcher::WindowSnapshot;
use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, BOOL, HANDLE, HWND, LPARAM};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetAncestor, GetForegroundWindow, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible, GA_ROOTOWNER,
};

struct OwnedHandle(HANDLE);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: OwnedHandle is constructed only from successful APIs returning owned handles.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct Inventory {
    foreground: HWND,
    self_pid: u32,
    windows: Vec<Window>,
    names: Option<HashMap<u32, String>>,
    incomplete: bool,
    foreground_seen: bool,
    foreground_incomplete: bool,
}

fn process_names() -> HashMap<u32, String> {
    let mut result = HashMap::new();
    // SAFETY: A successful snapshot is an owned handle; entry's size is initialized as required.
    unsafe {
        if let Ok(handle) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
            let snapshot = OwnedHandle(handle);
            let mut entry = PROCESSENTRY32W {
                dwSize: size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };
            if Process32FirstW(snapshot.0, &mut entry).is_ok() {
                loop {
                    let length = entry
                        .szExeFile
                        .iter()
                        .position(|&x| x == 0)
                        .unwrap_or(entry.szExeFile.len());
                    result.insert(
                        entry.th32ProcessID,
                        String::from_utf16_lossy(&entry.szExeFile[..length]),
                    );
                    if Process32NextW(snapshot.0, &mut entry).is_err() {
                        break;
                    }
                }
            }
        }
    }
    result
}

fn image_path(pid: u32) -> Option<String> {
    // SAFETY: pid comes from Windows; the returned process handle is owned and closed by OwnedHandle.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()? };
    let handle = OwnedHandle(handle);
    let mut path = vec![0u16; 32768];
    let mut length = path.len() as u32;
    // SAFETY: path is writable for `length` UTF-16 units, and `length` is a valid out-parameter.
    unsafe {
        QueryFullProcessImageNameW(
            handle.0,
            PROCESS_NAME_FORMAT(0),
            PWSTR(path.as_mut_ptr()),
            &mut length,
        )
        .ok()?;
    }
    Some(String::from_utf16_lossy(&path[..length as usize]))
}

unsafe extern "system" fn collect(hwnd: HWND, parameter: LPARAM) -> BOOL {
    // SAFETY: parameter points to the Inventory passed to EnumWindows, which synchronously invokes this callback.
    let inventory = unsafe { &mut *(parameter.0 as *mut Inventory) };
    // SAFETY: hwnd is supplied by EnumWindows and all calls are read-only; pid is a valid out-parameter.
    let (visible, root, minimized, pid) = unsafe {
        let root = GetAncestor(hwnd, GA_ROOTOWNER);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        (
            IsWindowVisible(hwnd).as_bool(),
            root,
            IsIconic(hwnd).as_bool() || (!root.0.is_null() && IsIconic(root).as_bool()),
            pid,
        )
    };
    if root == inventory.foreground && visible && !minimized {
        inventory.foreground_seen = true;
        if pid == 0 {
            inventory.foreground_incomplete = true;
        }
    }
    if !visible {
        return BOOL(1);
    }
    if pid == 0 {
        inventory.incomplete = true;
        return BOOL(1);
    }
    if pid == inventory.self_pid {
        return BOOL(1);
    }
    let executable = match image_path(pid) {
        Some(path) => Executable::Path(path),
        None => {
            let names = inventory.names.get_or_insert_with(process_names);
            match names.get(&pid) {
                Some(name) => Executable::Name(name.clone()),
                None => {
                    inventory.incomplete = true;
                    if root == inventory.foreground {
                        inventory.foreground_incomplete = true;
                    }
                    return BOOL(1);
                }
            }
        }
    };
    inventory.windows.push(Window {
        executable,
        foreground: !minimized && root == inventory.foreground,
        minimized,
    });
    BOOL(1)
}

/// Windows enumeration order is topmost first; an API failure is an error, never an empty list.
pub fn visible_windows() -> windows::core::Result<WindowSnapshot> {
    // SAFETY: calls take no pointers and merely read the current process/foreground window.
    let (foreground, self_pid) = unsafe {
        (
            GetAncestor(GetForegroundWindow(), GA_ROOTOWNER),
            GetCurrentProcessId(),
        )
    };
    let mut inventory = Inventory {
        foreground,
        self_pid,
        windows: Vec::new(),
        names: None,
        incomplete: false,
        foreground_seen: false,
        foreground_incomplete: false,
    };
    // SAFETY: EnumWindows is synchronous; inventory is live and exclusively borrowed for the call.
    unsafe {
        EnumWindows(
            Some(collect),
            LPARAM((&mut inventory as *mut Inventory).cast::<c_void>() as isize),
        )?;
    }
    Ok(WindowSnapshot {
        windows: inventory.windows,
        complete: !inventory.incomplete,
        foreground_complete: inventory.foreground_seen && !inventory.foreground_incomplete,
    })
}
