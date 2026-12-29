//! Win32 GUI boundary. All calls into Win32 are confined to this module.
use autodisplaychanger::config::{self, Config, Hotkey, ManualSlot, SLOT_COUNT};
use autodisplaychanger::localization::{self, text as tr, Language};
use autodisplaychanger::profiles::{normalized_path, Mode, Rule};
use autodisplaychanger::service::{Event, Service};
use autodisplaychanger::startup_policy;
use autodisplaychanger::tray_behavior::{self, CloseAction, MinimizeAction};
use autodisplaychanger::windows_autostart;
use autodisplaychanger::windows_display::{active_displays, supported_modes, ActiveDisplay};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::io;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Globalization::GetUserDefaultUILanguage;
use windows::Win32::Graphics::Gdi::{
    CreateFontW, CreateRoundRectRgn, DeleteObject, GetDC, GetDeviceCaps, GetStockObject,
    GetTextExtentPoint32W, ReleaseDC, SelectObject, SetWindowRgn, COLOR_WINDOW, DEFAULT_GUI_FONT,
    HBRUSH, HFONT, HGDIOBJ, LOGPIXELSX,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::Dialogs::{
    CommDlgExtendedError, GetOpenFileNameW, OFN_ALLOWMULTISELECT, OFN_EXPLORER, OFN_FILEMUSTEXIST,
    OFN_PATHMUSTEXIST, OPENFILENAMEW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, RegisterHotKey, SetFocus, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_NOREPEAT,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::*;

const ID_ENABLE: u16 = 101;
const ID_DISPLAYS: u16 = 102;
const ID_MODES: u16 = 103;
const ID_LIST: u16 = 104;
const ID_ADD: u16 = 105;
const ID_EDIT: u16 = 106;
const ID_TOGGLE: u16 = 107;
const ID_DELETE: u16 = 108;
const ID_ABOUT: u16 = 109;
const ID_REFRESH: u16 = 110;
const ID_APPLY: u16 = 111;
const ID_INFO: u16 = 112;
const ID_CLOSE_TRAY: u16 = 113;
const ID_MINIMIZE_TRAY: u16 = 114;
const ID_STARTUP: u16 = 115;
const ID_FOCUS_RESTORE: u16 = 116;
const ID_OVERLAY_SECONDS: u16 = 117;
const ID_INFO_KEY: u16 = 118;
const ID_RESTORE_MINIMIZED: u16 = 119;
const ID_SLOT_BASE: u16 = 120;
const ID_KEY_BASE: u16 = 130;
const ID_SLOT_PAGE: u16 = 140;
const ID_LANGUAGE: u16 = 141;
const PAGE_SIZE: usize = 4;
const HOTKEY_BASE: i32 = 200;
const HOTKEY_INFO: i32 = 300;
const TIMER_OVERLAY: usize = 2;
const TRAY_MESSAGE: u32 = WM_APP + 1;
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Copy)]
enum Action {
    Command(u16, u16),
    Close,
    Minimize,
    Timer,
    Hotkey(usize),
    TrayMenu,
    Open,
    Exit,
    TaskbarCreated,
    ToggleProfiles,
    ShowInfo,
    CancelCapture,
}
thread_local! {
    static UI_DPI: Cell<i32> = const { Cell::new(96) };
    static UI_FONT: Cell<HFONT> = const { Cell::new(HFONT(std::ptr::null_mut())) };
    static ACTIONS: RefCell<VecDeque<Action>> = const { RefCell::new(VecDeque::new()) };
    static CAPTURE_ACTIVE: Cell<bool> = const { Cell::new(false) };
    static HOTKEYS_BLOCKED: Cell<bool> = const { Cell::new(false) };
    static INFO_WINDOWS: RefCell<Vec<HWND>> = const { RefCell::new(Vec::new()) };
    static INFO_FONTS: RefCell<Vec<HFONT>> = const { RefCell::new(Vec::new()) };
    static INFO_DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let taskbar_message = TASKBAR_CREATED.load(Ordering::Relaxed);
    if taskbar_message != 0 && msg == taskbar_message {
        ACTIONS.with(|q| q.borrow_mut().push_back(Action::TaskbarCreated));
        return LRESULT(0);
    }
    match msg {
        TRAY_MESSAGE => {
            let action = match lparam.0 as u32 {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => Some(Action::Open),
                WM_RBUTTONUP | WM_CONTEXTMENU => Some(Action::TrayMenu),
                _ => None,
            };
            if let Some(action) = action {
                ACTIONS.with(|q| q.borrow_mut().push_back(action));
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            ACTIONS.with(|q| {
                q.borrow_mut().push_back(Action::Command(
                    (wparam.0 & 0xffff) as u16,
                    ((wparam.0 >> 16) & 0xffff) as u16,
                ))
            });
            LRESULT(0)
        }
        WM_HOTKEY => {
            if wparam.0 == HOTKEY_INFO as usize {
                HOTKEYS_BLOCKED.with(|blocked| {
                    if !blocked.get() {
                        ACTIONS.with(|q| q.borrow_mut().push_back(Action::ShowInfo));
                    }
                });
                return LRESULT(0);
            }
            let index = (wparam.0 as i32).checked_sub(HOTKEY_BASE);
            if let Some(index) = index.filter(|i| (0..SLOT_COUNT as i32).contains(i)) {
                HOTKEYS_BLOCKED.with(|blocked| {
                    if !blocked.get() {
                        ACTIONS.with(|q| q.borrow_mut().push_back(Action::Hotkey(index as usize)));
                    }
                });
            }
            LRESULT(0)
        }
        WM_KILLFOCUS => {
            CAPTURE_ACTIVE.with(|active| {
                if active.get() {
                    ACTIONS.with(|q| q.borrow_mut().push_back(Action::CancelCapture));
                }
            });
            // SAFETY: preserve default focus handling.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_TIMER => {
            if wparam.0 == TIMER_OVERLAY {
                if INFO_DEADLINE.with(|d| d.get().is_some_and(|t| Instant::now() >= t)) {
                    close_info_windows(hwnd);
                }
            } else {
                ACTIONS.with(|q| q.borrow_mut().push_back(Action::Timer));
            }
            LRESULT(0)
        }
        WM_SIZE if wparam.0 == SIZE_MINIMIZED as usize => {
            ACTIONS.with(|q| q.borrow_mut().push_back(Action::Minimize));
            // SAFETY: preserve the default system handling for this WM_SIZE message.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CLOSE => {
            ACTIONS.with(|q| q.borrow_mut().push_back(Action::Close));
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: terminating this window's message loop is valid during WM_DESTROY.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: Windows supplied the arguments for unhandled window messages.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
fn message(hwnd: HWND, text: &str, flags: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
    let text = wide(&tr(text));
    // SAFETY: UTF-16 buffers are NUL-terminated and live throughout the synchronous call.
    unsafe { MessageBoxW(hwnd, PCWSTR(text.as_ptr()), w!("AutoDisplayChanger"), flags) }
}
pub fn fatal(text: &str) {
    let _ = message(HWND::default(), text, MB_OK | MB_ICONERROR);
}
fn send(hwnd: HWND, msg: u32, wp: usize, lp: isize) -> isize {
    // SAFETY: all callers use control-specific message IDs and correctly-typed scalar or live pointer arguments.
    unsafe { SendMessageW(hwnd, msg, WPARAM(wp), LPARAM(lp)).0 }
}
fn add_text(hwnd: HWND, msg: u32, value: &str) -> io::Result<()> {
    let text = wide(&tr(value));
    let result = send(hwnd, msg, 0, text.as_ptr() as isize);
    if result < 0 {
        return Err(io::Error::other(
            "Недостаточно памяти для элемента интерфейса",
        ));
    }
    Ok(())
}
fn scaled(value: i32) -> i32 {
    UI_DPI.with(|dpi| (value * dpi.get() + 48) / 96)
}
fn control(
    parent: HWND,
    instance: HINSTANCE,
    class: PCWSTR,
    text: &str,
    id: u16,
    style: WINDOW_STYLE,
    rect: (i32, i32, i32, i32),
) -> windows::core::Result<HWND> {
    let text = wide(&tr(text));
    // SAFETY: class is a known built-in class, text is NUL-terminated, and parent/instance remain live.
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            PCWSTR(text.as_ptr()),
            WS_CHILD | WS_VISIBLE | style,
            scaled(rect.0),
            scaled(rect.1),
            scaled(rect.2),
            scaled(rect.3),
            parent,
            HMENU(id as usize as *mut c_void),
            instance,
            None,
        )?
    };
    // SAFETY: DEFAULT_GUI_FONT is a shared stock font; WM_SETFONT does not transfer ownership.
    let font = UI_FONT.with(|font| font.get());
    // SAFETY: the custom font remains live while the controls exist; fallback is a shared stock font.
    let font_handle = if font.is_invalid() {
        unsafe { GetStockObject(DEFAULT_GUI_FONT) }.0
    } else {
        font.0
    };
    send(hwnd, WM_SETFONT, font_handle as usize, 1);
    Ok(hwnd)
}
fn choose_files(owner: HWND) -> io::Result<Vec<PathBuf>> {
    let mut data = vec![0u16; 65536];
    let filter: Vec<u16> = "Windows programs (*.exe)\0*.exe\0\0"
        .encode_utf16()
        .collect();
    let mut dialog = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(data.as_mut_ptr()),
        nMaxFile: data.len() as u32,
        Flags: OFN_EXPLORER | OFN_ALLOWMULTISELECT | OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST,
        ..Default::default()
    };
    // SAFETY: dialog contains live writable buffer and NUL-terminated filter for the synchronous API.
    if !unsafe { GetOpenFileNameW(&mut dialog).as_bool() } {
        // SAFETY: no pointer arguments; returns error from the immediately preceding common dialog.
        let code = unsafe { CommDlgExtendedError() };
        return if code.0 == 0 {
            Ok(vec![])
        } else {
            Err(io::Error::other(format!(
                "{}: {:?}",
                tr("Диалог выбора файлов"),
                code
            )))
        };
    }
    let chunks: Vec<String> = data
        .split(|x| *x == 0)
        .take_while(|x| !x.is_empty())
        .map(String::from_utf16_lossy)
        .collect();
    if chunks.len() == 1 {
        return Ok(vec![PathBuf::from(&chunks[0])]);
    }
    if chunks.len() < 2 {
        return Err(io::Error::other("Пустой результат диалога"));
    }
    Ok(chunks[1..]
        .iter()
        .map(|name| Path::new(&chunks[0]).join(name))
        .collect())
}
/// Owns the shell registration, not the shared application icon handle.
struct Tray {
    data: NOTIFYICONDATAW,
    active: bool,
}
impl Tray {
    fn new(hwnd: HWND, icon: HICON) -> Self {
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: TRAY_MESSAGE,
            hIcon: icon,
            ..Default::default()
        };
        for (dst, src) in data
            .szTip
            .iter_mut()
            .zip("AutoDisplayChanger".encode_utf16())
        {
            *dst = src;
        }
        Self {
            data,
            active: false,
        }
    }
    fn add(&mut self) -> io::Result<()> {
        // SAFETY: data is fully initialized and the window and shared icon are valid.
        if unsafe { Shell_NotifyIconW(NIM_MODIFY, &self.data) }.as_bool()
            || unsafe { Shell_NotifyIconW(NIM_ADD, &self.data) }.as_bool()
        {
            self.active = true;
            Ok(())
        } else {
            self.active = false;
            Err(io::Error::other(
                "Не удалось создать значок в системном трее",
            ))
        }
    }
    fn remove(&mut self) {
        if self.active {
            // SAFETY: this is the same identity used when adding the icon.
            let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &self.data) };
            self.active = false;
        }
    }
}
impl Drop for Tray {
    fn drop(&mut self) {
        self.remove();
    }
}

fn tray_menu(hwnd: HWND, enabled: bool) -> io::Result<Option<Action>> {
    // SAFETY: creates a new popup menu which is destroyed below.
    let menu = unsafe { CreatePopupMenu() }.map_err(io::Error::other)?;
    let result = (|| -> io::Result<Option<Action>> {
        // SAFETY: menu is valid; static text is null terminated; menu item IDs are local.
        unsafe {
            // The UTF-16 label lives through each synchronous AppendMenuW call.
            for (id, source) in [
                (1, "Открыть AutoDisplayChanger"),
                (
                    3,
                    if enabled {
                        "Отключить автопрофили и восстановить режим"
                    } else {
                        "Включить автопрофили"
                    },
                ),
                (4, "Показать сведения о дисплеях"),
                (2, "Выход и восстановление режима"),
            ] {
                let label = wide(&tr(source));
                AppendMenuW(menu, MF_STRING, id, PCWSTR(label.as_ptr()))
                    .map_err(io::Error::other)?;
            }
            let mut point = POINT::default();
            GetCursorPos(&mut point).map_err(io::Error::other)?;
            let _ = SetForegroundWindow(hwnd);
            let command = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON,
                point.x,
                point.y,
                0,
                hwnd,
                None,
            )
            .0;
            Ok(match command {
                1 => Some(Action::Open),
                2 => Some(Action::Exit),
                3 => Some(Action::ToggleProfiles),
                4 => Some(Action::ShowInfo),
                _ => None,
            })
        }
    })();
    // SAFETY: menu was allocated by CreatePopupMenu and no longer in use.
    unsafe {
        let _ = DestroyMenu(menu);
    }
    result
}

/// Destroy the transient display-info windows and their main-window timer.
fn close_info_windows(owner: HWND) {
    INFO_DEADLINE.with(|d| d.set(None));
    // SAFETY: the timer belongs to this GUI thread and is identified by a private ID.
    unsafe {
        let _ = KillTimer(owner, TIMER_OVERLAY);
    }
    INFO_WINDOWS.with(|windows| {
        for hwnd in windows.borrow_mut().drain(..) {
            // SAFETY: these windows were created on this thread and have not been destroyed elsewhere.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
    });
    // Fonts are not owned by child controls; destroy them only after all windows are gone.
    INFO_FONTS.with(|fonts| {
        for font in fonts.borrow_mut().drain(..) {
            // SAFETY: font was created by CreateFontW and is no longer selected by a live control.
            unsafe {
                let _ = DeleteObject(font);
            }
        }
    });
}
fn show_info_windows(owner: HWND, instance: HINSTANCE, seconds: u8) -> io::Result<()> {
    if !(1..=20).contains(&seconds) {
        return Err(io::Error::other("Недопустимое время оверлея"));
    }
    let displays = active_displays()?;
    if displays.is_empty() {
        return Err(io::Error::other("Нет активных дисплеев"));
    }
    close_info_windows(owner);
    for display in &displays {
        let mode = &display.current_mode;
        let caption = wide("");
        // SAFETY: this unowned, non-activating popup and its children are owned by the GUI thread.
        let created = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
                w!("STATIC"),
                PCWSTR(caption.as_ptr()),
                WS_POPUP,
                display.desktop_x.saturating_add(16),
                display.desktop_y.saturating_add(16),
                scaled(440),
                scaled(150),
                None,
                None,
                instance,
                None,
            )
        };
        let window = match created {
            Ok(window) => window,
            Err(error) => {
                close_info_windows(owner);
                return Err(io::Error::other(error));
            }
        };
        INFO_WINDOWS.with(|windows| windows.borrow_mut().push(window));
        // SAFETY: the region is owned by us until SetWindowRgn succeeds; Windows owns it afterwards.
        let region =
            unsafe { CreateRoundRectRgn(0, 0, scaled(441), scaled(151), scaled(22), scaled(22)) };
        if region.is_invalid() {
            close_info_windows(owner);
            return Err(io::Error::last_os_error());
        }
        // SAFETY: window and region are live, and true requests immediate redraw.
        if unsafe { SetWindowRgn(window, region, true) } == 0 {
            // SAFETY: ownership was not transferred because SetWindowRgn failed.
            unsafe {
                let _ = DeleteObject(region);
            }
            close_info_windows(owner);
            return Err(io::Error::last_os_error());
        }
        // SAFETY: window uses WS_EX_LAYERED; 225/255 opacity applies to the entire popup.
        if let Err(error) =
            unsafe { SetLayeredWindowAttributes(window, COLORREF(0), 225, LWA_ALPHA) }
        {
            close_info_windows(owner);
            return Err(io::Error::other(error));
        }
        // SAFETY: parameters describe a standard Segoe UI font; the returned handle is owned.
        let font = unsafe {
            CreateFontW(
                -scaled(20),
                0,
                0,
                0,
                400,
                0,
                0,
                0,
                1,
                0,
                0,
                5,
                0,
                w!("Segoe UI"),
            )
        };
        if font.is_invalid() {
            close_info_windows(owner);
            return Err(io::Error::last_os_error());
        }
        INFO_FONTS.with(|fonts| fonts.borrow_mut().push(font));
        let monitor = tr("Монитор");
        let title = match (display.display_number, display.friendly_name.trim()) {
            (Some(number), "") => format!("{monitor} {number}"),
            (Some(number), name) => format!("{monitor} {number}: {name}"),
            (None, "") => monitor,
            (None, name) => format!("{monitor}: {name}"),
        };
        let signal = match &display.signal_mode {
            Some(signal) => format!(
                "{}: {} × {} · {:.2} Hz",
                tr("Сигнал"),
                signal.width,
                signal.height,
                f64::from(signal.refresh_num) / f64::from(signal.refresh_den)
            ),
            None => format!("{}: {}", tr("Сигнал"), tr("недоступен")),
        };
        let rows = [
            title,
            format!(
                "{}: {} × {} · {:.2} Hz",
                tr("Рабочий стол"),
                mode.width,
                mode.height,
                f64::from(mode.refresh_num) / f64::from(mode.refresh_den)
            ),
            signal,
        ];
        let contents = (|| -> windows::core::Result<()> {
            for (row, text) in rows.iter().enumerate() {
                let child = control(
                    window,
                    instance,
                    w!("STATIC"),
                    text,
                    0,
                    WINDOW_STYLE(0),
                    (18, 18 + row as i32 * 35, 404, 29),
                )?;
                // SAFETY: font remains owned by INFO_FONTS until all popup children are destroyed.
                send(child, WM_SETFONT, font.0 as usize, 1);
            }
            Ok(())
        })();
        if let Err(error) = contents {
            close_info_windows(owner);
            return Err(io::Error::other(error));
        }
        // SAFETY: popup is live on this GUI thread and must not steal focus.
        unsafe {
            let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
        }
    }
    INFO_DEADLINE.with(|d| {
        d.set(Some(
            Instant::now() + Duration::from_secs(u64::from(seconds)),
        ))
    });
    // SAFETY: owner is a live window on this thread and timer ID 2 is private to overlays.
    if unsafe { SetTimer(owner, TIMER_OVERLAY, u32::from(seconds) * 1000, None) } == 0 {
        let error = io::Error::last_os_error();
        close_info_windows(owner);
        return Err(error);
    }
    Ok(())
}
struct InfoHotkey {
    hwnd: HWND,
    active: Option<Hotkey>,
}
impl InfoHotkey {
    fn new(hwnd: HWND) -> Self {
        Self { hwnd, active: None }
    }
    fn sync(&mut self, wanted: Option<Hotkey>) -> bool {
        if self.active == wanted {
            return true;
        }
        self.remove();
        let Some(key) = wanted else {
            return true;
        };
        // SAFETY: ID is unique, the window belongs to this thread, and the hotkey is validated.
        let result = unsafe {
            RegisterHotKey(
                self.hwnd,
                HOTKEY_INFO,
                HOT_KEY_MODIFIERS(key.modifiers) | MOD_NOREPEAT,
                key.key,
            )
        };
        if result.is_ok() {
            self.active = Some(key);
            true
        } else {
            false
        }
    }
    fn remove(&mut self) {
        if self.active.take().is_some() {
            // SAFETY: this ID was registered for this window by this GUI thread.
            let _ = unsafe { UnregisterHotKey(self.hwnd, HOTKEY_INFO) };
        }
    }
}
impl Drop for InfoHotkey {
    fn drop(&mut self) {
        self.remove();
    }
}

struct Hotkeys {
    hwnd: HWND,
    active: [Option<Hotkey>; SLOT_COUNT],
}
impl Hotkeys {
    fn new(hwnd: HWND) -> Self {
        Self {
            hwnd,
            active: [None; SLOT_COUNT],
        }
    }
    fn clear(&mut self) {
        for i in 0..SLOT_COUNT {
            if self.active[i].take().is_some() {
                // SAFETY: ID was registered on this GUI thread.
                let _ = unsafe { UnregisterHotKey(self.hwnd, HOTKEY_BASE + i as i32) };
            }
        }
    }
    fn sync(
        &mut self,
        slots: &[Option<ManualSlot>; SLOT_COUNT],
        hotkeys: &[Option<Hotkey>; SLOT_COUNT],
    ) -> Vec<usize> {
        let mut failed = Vec::new();
        // Release obsolete registrations first so moving a shortcut between slots works.
        for i in 0..SLOT_COUNT {
            let wanted = if slots[i].is_some() { hotkeys[i] } else { None };
            if self.active[i].is_some() && self.active[i] != wanted {
                // SAFETY: the ID was registered by this GUI thread for this window.
                let _ = unsafe { UnregisterHotKey(self.hwnd, HOTKEY_BASE + i as i32) };
                self.active[i] = None;
            }
        }
        for i in 0..SLOT_COUNT {
            if slots[i].is_none() || hotkeys[i].is_none() || self.active[i] == hotkeys[i] {
                continue;
            }
            let Some(key) = hotkeys[i] else {
                continue;
            };
            // SAFETY: the ID and live window belong to this GUI thread; key was validated.
            match unsafe {
                RegisterHotKey(
                    self.hwnd,
                    HOTKEY_BASE + i as i32,
                    HOT_KEY_MODIFIERS(key.modifiers) | MOD_NOREPEAT,
                    key.key,
                )
            } {
                Ok(()) => self.active[i] = Some(key),
                Err(_) => failed.push(i + 1),
            }
        }
        failed
    }
}
impl Drop for Hotkeys {
    fn drop(&mut self) {
        for (i, active) in self.active.iter().enumerate() {
            if active.is_some() {
                // SAFETY: unregister the IDs registered by this GUI thread.
                let _ = unsafe { UnregisterHotKey(self.hwnd, HOTKEY_BASE + i as i32) };
            }
        }
    }
}

fn hotkey_label(key: Option<Hotkey>) -> String {
    let Some(key) = key else {
        return tr("Назначить сочетание");
    };
    let mut parts = Vec::new();
    for (flag, label) in [(2, "Ctrl"), (1, "Alt"), (4, "Shift"), (8, "Win")] {
        if key.modifiers & flag != 0 {
            parts.push(label.to_owned());
        }
    }
    let name = match key.key {
        0x30..=0x39 | 0x41..=0x5a => char::from_u32(key.key).unwrap_or('?').to_string(),
        0x70..=0x87 => format!("F{}", key.key - 0x6f),
        0x20 => "Space".into(),
        0x0d => "Enter".into(),
        0x09 => "Tab".into(),
        0x21 => "PageUp".into(),
        0x22 => "PageDown".into(),
        0x23 => "End".into(),
        0x24 => "Home".into(),
        0x25 => "←".into(),
        0x26 => "↑".into(),
        0x27 => "→".into(),
        0x28 => "↓".into(),
        0x2d => "Insert".into(),
        0x2e => "Delete".into(),
        _ => format!("VK-{:02X}", key.key),
    };
    parts.push(name);
    parts.join("+")
}

/// Compute the longest rendered row using the list's actual font; no owned GDI objects are kept.
fn list_text_extent(list: HWND, lines: &[String]) -> i32 {
    if lines.is_empty() {
        return 0;
    }
    // The fallback is deliberately generous, so a failed measurement cannot hide the row's end.
    let fallback = lines
        .iter()
        .map(|s| s.encode_utf16().count())
        .max()
        .unwrap_or(0)
        .saturating_mul(scaled(24).max(1) as usize)
        .min(i32::MAX as usize) as i32;
    // SAFETY: list is live. GetDC is paired with ReleaseDC, and the borrowed font is restored.
    unsafe {
        let dc = GetDC(list);
        if dc.is_invalid() {
            return fallback;
        }
        let font = HGDIOBJ(send(list, WM_GETFONT, 0, 0) as *mut c_void);
        let previous = if font.is_invalid() {
            HGDIOBJ::default()
        } else {
            SelectObject(dc, font)
        };
        let mut maximum = 0i32;
        let mut measured = !previous.is_invalid();
        if measured {
            for line in lines {
                let utf16: Vec<u16> = line.encode_utf16().collect();
                let mut size = SIZE::default();
                if utf16.len() > i32::MAX as usize
                    || !GetTextExtentPoint32W(dc, &utf16, &mut size).as_bool()
                {
                    measured = false;
                    break;
                }
                maximum = maximum.max(size.cx);
            }
            let _ = SelectObject(dc, previous);
        }
        let _ = ReleaseDC(list, dc);
        if measured {
            maximum.saturating_add(scaled(20))
        } else {
            fallback
        }
    }
}

fn display_label(display: &ActiveDisplay) -> String {
    let name = display.friendly_name.trim();
    if name.is_empty() {
        display
            .display_number
            .map(|n| format!("{} {n}", tr("Монитор")))
            .unwrap_or_else(|| tr("Монитор"))
    } else {
        name.to_owned()
    }
}

struct Ui {
    hwnd: HWND,
    status: HWND,
    language_control: HWND,
    global: HWND,
    startup: HWND,
    focus_restore: HWND,
    restore_minimized: HWND,
    startup_enabled: bool,
    close_tray: HWND,
    minimize_tray: HWND,
    overlay_seconds: HWND,
    info_key_button: HWND,
    displays: HWND,
    modes: HWND,
    list: HWND,
    slot_buttons: [HWND; PAGE_SIZE],
    key_choices: [HWND; PAGE_SIZE],
    capture: Option<usize>,
    slot_page: usize,
    slot_page_control: HWND,
    hotkeys: Hotkeys,
    info_hotkey: InfoHotkey,
    instance: HINSTANCE,
    tray: Option<Tray>,
    config: Config,
    path: PathBuf,
    service: Service,
    available_displays: Vec<ActiveDisplay>,
    available_modes: Vec<Mode>,
    pending: Vec<std::sync::mpsc::Receiver<Result<(), String>>>,
}
impl Ui {
    fn error(&self, e: impl std::fmt::Display) {
        let text = format!(
            "{}: {}",
            tr("Ошибка"),
            localization::diagnostic(&e.to_string())
        );
        eprintln!("AutoDisplayChanger: {text}");
        let text = wide(&text);
        // SAFETY: status belongs to this window and text is NUL-terminated for this call.
        unsafe {
            let _ = SetWindowTextW(self.status, PCWSTR(text.as_ptr()));
        }
    }
    fn persist(&mut self) -> io::Result<()> {
        // Persist before dispatch: a failed write leaves the running service and file unchanged.
        config::save(&self.path, &self.config)?;
        let reply = self
            .service
            .update(
                self.config.enabled,
                self.config.restore_on_focus_loss,
                self.config.restore_on_minimize,
                self.config.rules.clone(),
            )
            .map_err(io::Error::other)?;
        self.pending.push(reply);
        Ok(())
    }
    fn update_displays(&mut self) -> io::Result<()> {
        let displays = active_displays()?;
        send(self.displays, CB_RESETCONTENT, 0, 0);
        for display in &displays {
            add_text(self.displays, CB_ADDSTRING, &display_label(display))?;
        }
        self.available_displays = displays;
        if !self.available_displays.is_empty() {
            send(self.displays, CB_SETCURSEL, 0, 0);
        }
        self.update_modes()?;
        self.refresh_list()
    }
    fn update_modes(&mut self) -> io::Result<()> {
        send(self.modes, CB_RESETCONTENT, 0, 0);
        self.available_modes.clear();
        let index = send(self.displays, CB_GETCURSEL, 0, 0);
        if index < 0 {
            return Ok(());
        }
        let Some(display) = self.available_displays.get(index as usize) else {
            return Ok(());
        };
        let modes = supported_modes(&display.id)?;
        for mode in &modes {
            add_text(
                self.modes,
                CB_ADDSTRING,
                &format!(
                    "{} × {}  |  {:.2} Hz",
                    mode.width,
                    mode.height,
                    f64::from(mode.refresh_num) / f64::from(mode.refresh_den)
                ),
            )?;
        }
        self.available_modes = modes;
        if !self.available_modes.is_empty() {
            send(self.modes, CB_SETCURSEL, 0, 0);
        }
        Ok(())
    }
    fn selected_target(&self) -> io::Result<(String, Mode)> {
        let display = send(self.displays, CB_GETCURSEL, 0, 0);
        let mode = send(self.modes, CB_GETCURSEL, 0, 0);
        if display < 0 || mode < 0 {
            return Err(io::Error::other("Выберите дисплей и поддерживаемый режим"));
        }
        let display = self
            .available_displays
            .get(display as usize)
            .ok_or_else(|| io::Error::other("Дисплей недоступен"))?;
        let mode = self
            .available_modes
            .get(mode as usize)
            .ok_or_else(|| io::Error::other("Режим недоступен"))?;
        Ok((display.id.clone(), mode.clone()))
    }
    fn refresh_list(&self) -> io::Result<()> {
        send(self.list, LB_RESETCONTENT, 0, 0);
        send(self.list, LB_SETHORIZONTALEXTENT, 0, 0);
        let mut lines = Vec::with_capacity(self.config.rules.len());
        for r in &self.config.rules {
            let text = format!(
                "{}  {}  —  {}×{}  {:.2} Hz  [{}]",
                if r.enabled { "[✓]" } else { "[ ]" },
                r.executable,
                r.mode.width,
                r.mode.height,
                f64::from(r.mode.refresh_num) / f64::from(r.mode.refresh_den),
                self.available_displays
                    .iter()
                    .find(|d| d.id.eq_ignore_ascii_case(&r.display_id))
                    .map(display_label)
                    .unwrap_or_else(|| tr("Дисплей недоступен"))
            );
            add_text(self.list, LB_ADDSTRING, &text)?;
            lines.push(text);
        }
        // The horizontal scrollbar needs the width of the longest row, in pixels.
        let extent = list_text_extent(self.list, &lines);
        send(self.list, LB_SETHORIZONTALEXTENT, extent as usize, 0);
        Ok(())
    }
    fn selected_indices(&self) -> io::Result<Vec<usize>> {
        let count = send(self.list, LB_GETSELCOUNT, 0, 0);
        if count < 0 {
            return Err(io::Error::other("Не удалось получить выделение"));
        }
        let mut items = vec![0i32; count as usize];
        if count > 0 {
            let read = send(
                self.list,
                LB_GETSELITEMS,
                count as usize,
                items.as_mut_ptr() as isize,
            );
            if read < 0 {
                return Err(io::Error::other("Не удалось получить выделение"));
            }
            items.truncate(read as usize);
        }
        Ok(items
            .into_iter()
            .filter_map(|i| usize::try_from(i).ok())
            .collect())
    }
    fn commit(&mut self, previous: Config) {
        if let Err(error) = self.persist() {
            self.config = previous;
            self.error(error);
        }
        self.refresh_slots();
        if let Err(error) = self.refresh_list() {
            self.error(error);
        }
        self.refresh_checkboxes();
    }
    fn refresh_checkboxes(&self) {
        for (control, checked) in [
            (self.global, self.config.enabled),
            (self.startup, self.startup_enabled),
            (self.focus_restore, self.config.restore_on_focus_loss),
            (self.restore_minimized, self.config.restore_on_minimize),
            (self.close_tray, self.config.close_to_tray),
            (self.minimize_tray, self.config.minimize_to_tray),
        ] {
            send(control, BM_SETCHECK, usize::from(checked), 0);
        }
        let text = wide(&self.config.overlay_seconds.to_string());
        // SAFETY: edit control is live and the text is NUL-terminated for this synchronous call.
        unsafe {
            let _ = SetWindowTextW(self.overlay_seconds, PCWSTR(text.as_ptr()));
        }
    }
    fn refresh_slots(&mut self) {
        let info_label = if self.capture == Some(SLOT_COUNT) {
            tr("Нажмите клавиши…")
        } else {
            hotkey_label(self.config.info_hotkey)
        };
        let text = wide(&format!("{}: {info_label}", tr("Сведения")));
        // SAFETY: the live button consumes the NUL-terminated text synchronously.
        unsafe {
            let _ = SetWindowTextW(self.info_key_button, PCWSTR(text.as_ptr()));
        }
        for (visible, button) in self.slot_buttons.iter().enumerate() {
            let index = self.slot_page * PAGE_SIZE + visible;
            let label = match &self.config.slots[index] {
                Some(slot) => format!(
                    "{}: {}×{} {:.2} Hz",
                    index + 1,
                    slot.mode.width,
                    slot.mode.height,
                    f64::from(slot.mode.refresh_num) / f64::from(slot.mode.refresh_den)
                ),
                None => format!("{}: {}", index + 1, tr("пусто")),
            };
            let text = wide(&label);
            // SAFETY: the live button consumes the NUL-terminated text synchronously.
            unsafe {
                let _ = SetWindowTextW(*button, PCWSTR(text.as_ptr()));
            }
            let label = if self.capture == Some(index) {
                tr("Нажмите клавиши…")
            } else {
                hotkey_label(self.config.hotkeys[index])
            };
            let text = wide(&label);
            // SAFETY: live button consumes the NUL-terminated text synchronously.
            unsafe {
                let _ = SetWindowTextW(self.key_choices[visible], PCWSTR(text.as_ptr()));
            }
        }
        if self.capture.is_some() {
            return;
        }
        if !self.info_hotkey.sync(self.config.info_hotkey) {
            self.error("Не удалось зарегистрировать сочетание сведений о дисплеях: возможно, оно занято. Кнопка и меню остаются доступны.");
        }
        let failed = self.hotkeys.sync(&self.config.slots, &self.config.hotkeys);
        if !failed.is_empty() {
            self.error(format!(
                "{} {failed:?}: {}.",
                tr("Не удалось зарегистрировать сочетания для слотов"),
                tr("они могут быть заняты другой программой")
            ));
        }
    }
    fn begin_capture(&mut self, index: usize) {
        self.hotkeys.clear();
        self.info_hotkey.remove();
        self.capture = Some(index);
        CAPTURE_ACTIVE.with(|active| active.set(true));
        self.refresh_slots();
        // SAFETY: hwnd belongs to this thread; focus delivers keystrokes to the message loop.
        let _ = unsafe { SetFocus(self.hwnd) };
    }
    fn finish_capture(&mut self, value: Option<Option<Hotkey>>) {
        let Some(index) = self.capture.take() else {
            return;
        };
        CAPTURE_ACTIVE.with(|active| active.set(false));
        if let Some(key) = value {
            let previous = self.config.clone();
            if index == SLOT_COUNT {
                self.config.info_hotkey = key;
            } else {
                self.config.hotkeys[index] = key;
            }
            self.commit(previous);
        } else {
            self.refresh_slots();
        }
    }
    fn capture_key(&mut self, vk: u32) {
        // SAFETY: GetKeyState reads the keyboard state of the calling GUI thread.
        let down = |key| unsafe { GetKeyState(key) < 0 };
        let modifiers = u32::from(down(0x12))
            | (u32::from(down(0x11)) << 1)
            | (u32::from(down(0x10)) << 2)
            | (u32::from(down(0x5b) || down(0x5c)) << 3);
        if vk == 0x1b && modifiers == 0 {
            self.finish_capture(None);
            return;
        }
        if vk == 0x08 && modifiers == 0 {
            self.finish_capture(Some(None));
            return;
        }
        if matches!(vk, 0x10..=0x12 | 0x5b..=0x5c | 0xa0..=0xa5) {
            return;
        }
        let key = Hotkey { modifiers, key: vk };
        if !key.valid() {
            self.error("Удерживайте Ctrl, Alt, Shift или Win и нажмите клавишу. F12 зарезервирована. Esc — отмена, Backspace — очистка.");
            // SAFETY: restore keyboard focus after the informational dialog.
            let _ = unsafe { SetFocus(self.hwnd) };
            return;
        }
        self.finish_capture(Some(Some(key)));
    }
    fn apply_target(&mut self, display: String, mode: Mode) -> io::Result<()> {
        let reply = self
            .service
            .apply_manual(display, mode)
            .map_err(io::Error::other)?;
        reply
            .recv()
            .map_err(io::Error::other)?
            .map_err(io::Error::other)
    }
    fn use_slot(&mut self, index: usize) -> io::Result<()> {
        let slot = self
            .config
            .slots
            .get(index)
            .and_then(Clone::clone)
            .ok_or_else(|| io::Error::other("Слот пуст"))?;
        self.apply_target(slot.display_id, slot.mode)
    }
    fn command(&mut self, id: u16, event: u16) -> io::Result<()> {
        if id == ID_DISPLAYS && event as u32 == CBN_SELCHANGE {
            return self.update_modes();
        }
        if id == ID_OVERLAY_SECONDS && event as u32 == EN_KILLFOCUS {
            let mut text = [0u16; 16];
            // SAFETY: edit is live and text is a writable buffer.
            let count = unsafe { GetWindowTextW(self.overlay_seconds, &mut text) };
            let value = String::from_utf16_lossy(&text[..count.max(0) as usize]);
            match value.parse::<u8>() {
                Ok(seconds) if (1..=20).contains(&seconds) => {
                    let previous = self.config.clone();
                    self.config.overlay_seconds = seconds;
                    if self.config != previous {
                        self.commit(previous);
                    }
                }
                _ => {
                    self.refresh_checkboxes();
                    return Err(io::Error::other("Введите время от 1 до 20 секунд."));
                }
            }
            return Ok(());
        }
        if id == ID_INFO_KEY && event == 0 {
            self.begin_capture(SLOT_COUNT);
            return Ok(());
        }
        // Language is persisted immediately, but active widgets change only after a restart.
        // This avoids rebuilding window handles while a profile or hotkey capture is active.
        if id == ID_LANGUAGE && event as u32 == CBN_SELCHANGE {
            let index = send(self.language_control, CB_GETCURSEL, 0, 0);
            if let Some(&language) = usize::try_from(index)
                .ok()
                .and_then(|i| Language::OPTIONS.get(i))
            {
                if language != self.config.language {
                    let previous = self.config.clone();
                    self.config.language = language;
                    self.commit(previous);
                    if self.config.language == language {
                        let _ = message(
                            self.hwnd,
                            "Перезапустите программу для применения языка.",
                            MB_OK,
                        );
                    } else if let Some(i) = Language::OPTIONS
                        .iter()
                        .position(|v| *v == self.config.language)
                    {
                        send(self.language_control, CB_SETCURSEL, i, 0);
                    }
                }
            }
            return Ok(());
        }
        if id == ID_SLOT_PAGE && event as u32 == CBN_SELCHANGE {
            let page = send(self.slot_page_control, CB_GETCURSEL, 0, 0);
            if !(0..3).contains(&page) {
                return Err(io::Error::other("Недопустимая страница слотов"));
            }
            self.slot_page = page as usize;
            self.refresh_slots();
            return Ok(());
        }
        if (ID_KEY_BASE..ID_KEY_BASE + PAGE_SIZE as u16).contains(&id) && event == 0 {
            self.begin_capture(self.slot_page * PAGE_SIZE + usize::from(id - ID_KEY_BASE));
            return Ok(());
        }
        if event != 0 {
            return Ok(());
        }
        let previous = self.config.clone();
        match id {
            ID_ENABLE => self.config.enabled = send(self.global, BM_GETCHECK, 0, 0) == 1,
            ID_FOCUS_RESTORE => {
                self.config.restore_on_focus_loss = send(self.focus_restore, BM_GETCHECK, 0, 0) == 1
            }
            ID_RESTORE_MINIMIZED => {
                self.config.restore_on_minimize =
                    send(self.restore_minimized, BM_GETCHECK, 0, 0) == 1;
            }
            ID_STARTUP => {
                let wanted = send(self.startup, BM_GETCHECK, 0, 0) == 1;
                if let Err(error) = windows_autostart::set_enabled(wanted) {
                    self.refresh_checkboxes();
                    return Err(error);
                }
                self.startup_enabled = wanted;
                return Ok(());
            }
            ID_CLOSE_TRAY => {
                self.config.close_to_tray = send(self.close_tray, BM_GETCHECK, 0, 0) == 1
            }
            ID_MINIMIZE_TRAY => {
                self.config.minimize_to_tray = send(self.minimize_tray, BM_GETCHECK, 0, 0) == 1
            }
            ID_ADD => {
                let target = self.selected_target()?;
                let files = choose_files(self.hwnd)?;
                let mut skipped = 0;
                for file in files {
                    let path = file.to_string_lossy().into_owned();
                    if self
                        .config
                        .rules
                        .iter()
                        .any(|r| normalized_path(&r.executable) == normalized_path(&path))
                    {
                        skipped += 1;
                        continue;
                    }
                    self.config.rules.push(Rule {
                        executable: path,
                        display_id: target.0.clone(),
                        mode: target.1.clone(),
                        enabled: true,
                    });
                }
                if skipped > 0 {
                    let _ = message(
                        self.hwnd,
                        &format!("{}: {skipped}", tr("Пропущено дубликатов")),
                        MB_OK,
                    );
                }
            }
            ID_EDIT => {
                let indices = self.selected_indices()?;
                if indices.len() != 1 {
                    return Err(io::Error::other("Выберите одну запись"));
                }
                let target = self.selected_target()?;
                if let Some(rule) = self.config.rules.get_mut(indices[0]) {
                    rule.display_id = target.0;
                    rule.mode = target.1;
                }
            }
            ID_TOGGLE => {
                let indices = self.selected_indices()?;
                for i in indices {
                    if let Some(rule) = self.config.rules.get_mut(i) {
                        rule.enabled = !rule.enabled;
                    }
                }
            }
            ID_DELETE => {
                let mut indices = self.selected_indices()?;
                if indices.is_empty() {
                    return Ok(());
                }
                if message(
                    self.hwnd,
                    "Удалить выбранные правила?",
                    MB_YESNO | MB_ICONQUESTION,
                ) != IDYES
                {
                    return Ok(());
                }
                indices.sort_unstable();
                indices.dedup();
                for i in indices.into_iter().rev() {
                    if i < self.config.rules.len() {
                        self.config.rules.remove(i);
                    }
                }
            }
            ID_INFO => {
                return show_info_windows(self.hwnd, self.instance, self.config.overlay_seconds)
            }
            ID_APPLY => {
                let (display, mode) = self.selected_target()?;
                return self.apply_target(display, mode);
            }
            id if (ID_SLOT_BASE..ID_SLOT_BASE + PAGE_SIZE as u16).contains(&id) => {
                let index = self.slot_page * PAGE_SIZE + usize::from(id - ID_SLOT_BASE);
                if self.config.slots[index].is_some() {
                    let choice = message(self.hwnd, "Да — заменить слот выбранным дисплеем и режимом. Нет — очистить слот. Отмена — ничего не менять.", MB_YESNOCANCEL | MB_ICONQUESTION);
                    if choice == IDCANCEL {
                        return Ok(());
                    }
                    if choice == IDNO {
                        self.config.slots[index] = None;
                    } else {
                        let (display_id, mode) = self.selected_target()?;
                        self.config.slots[index] = Some(ManualSlot { display_id, mode });
                    }
                } else {
                    let (display_id, mode) = self.selected_target()?;
                    self.config.slots[index] = Some(ManualSlot { display_id, mode });
                }
            }
            ID_ABOUT => {
                if localization::active() == Language::Ru {
                    let _ = message(self.hwnd, "AutoDisplayChanger — неофициальная модифицированная версия Display Hot Keys; это не оригинальное программное обеспечение. Автор изменений krysnik-ai не является оригинальным автором Display Hot Keys.\n\nИзменено krysnik-ai: 4 декабря 2026 года. Код создан с использованием LLM.\n\nОригинальный разработчик Display Hot Keys: Jonathan R. Miller.\nCopyright © 2024-2026 Jonathan R. Miller.\nhttps://github.com/jon-mil-92/DisplayHotKeys\n\nModified versions are not endorsed by Jonathan R. Miller, who is not responsible or liable for them.\n\nРаспространяется по GPL версии 3 и дополнительным условиям; см. LICENSE.txt и ADDITIONAL_TERMS.txt. Без каких-либо гарантий.", MB_OK);
                } else {
                    let _ = message(self.hwnd, &tr("ABOUT"), MB_OK);
                }
                return Ok(());
            }
            ID_REFRESH => return self.update_displays(),
            _ => return Ok(()),
        }
        if self.config != previous {
            self.commit(previous);
        }
        Ok(())
    }
    fn timer(&mut self) {
        if let Some(tray) = self.tray.as_mut() {
            if !tray.active {
                let _ = tray.add();
            }
        }
        let mut replies = std::mem::take(&mut self.pending);
        for reply in replies.drain(..) {
            match reply.try_recv() {
                Ok(Err(error)) => self.error(error),
                Ok(Ok(())) => {}
                Err(std::sync::mpsc::TryRecvError::Empty) => self.pending.push(reply),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.error("Сервис остановился")
                }
            }
        }
        while let Some(event) = self.service.try_event() {
            if let Event::Error(error) = event {
                eprintln!("AutoDisplayChanger: {error}");
                self.error(error);
            }
        }
    }
}

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    // System DPI awareness keeps text and layout sharp at the primary display scale.
    // SAFETY: called before creating any windows; Windows may reject it if already configured.
    unsafe {
        let _ = SetProcessDPIAware();
    }
    // SAFETY: a screen DC is released immediately; fallback uses the standard 96 DPI.
    let dpi = unsafe {
        let dc = GetDC(None);
        if dc.is_invalid() {
            96
        } else {
            let value = GetDeviceCaps(dc, LOGPIXELSX);
            let _ = ReleaseDC(None, dc);
            if value > 0 {
                value
            } else {
                96
            }
        }
    };
    UI_DPI.with(|value| value.set(dpi));
    // SAFETY: the created Segoe UI font is owned until the window loop has completed.
    let font = unsafe {
        CreateFontW(
            -scaled(15),
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            1,
            0,
            0,
            5,
            0,
            w!("Segoe UI"),
        )
    };
    UI_FONT.with(|value| value.set(font));
    let path = config::default_path()?;
    // Never replace a corrupt settings file with defaults.
    let saved = config::load(&path)?;
    // Query the user's Windows UI language; explicit preferences override it on every launch.
    // SAFETY: this Win32 call has no pointers, side effects, or lifetime requirements.
    let system_language = Language::from_windows_langid(unsafe { GetUserDefaultUILanguage() });
    localization::set_active(saved.language.resolve(system_language));
    // SAFETY: None retrieves this process's module handle; it remains valid for the process lifetime.
    let instance = HINSTANCE(unsafe { GetModuleHandleW(None)? }.0);
    // SAFETY: IDC_ARROW refers to a shared system cursor, with no ownership transferred.
    let cursor = unsafe { LoadCursorW(None, IDC_ARROW)? };
    // SAFETY: resource ID 1 was embedded by build.rs into this executable.
    let icon = unsafe { LoadIconW(instance, PCWSTR(1usize as *const u16))? };
    let class = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hIcon: icon,
        hInstance: instance,
        hCursor: cursor,
        hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as usize as *mut c_void),
        lpszClassName: w!("AutoDisplayChangerMain"),
        ..Default::default()
    };
    // SAFETY: class fields and callback are valid for process lifetime; class name is static.
    if unsafe { RegisterClassW(&class) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: static class/title are NUL-terminated and the registered class remains valid.
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("AutoDisplayChangerMain"),
            w!("AutoDisplayChanger"),
            WS_OVERLAPPEDWINDOW & !WS_THICKFRAME & !WS_MAXIMIZEBOX,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            scaled(900),
            scaled(795),
            None,
            None,
            instance,
            None,
        )?
    };
    let window_title = wide(&format!("AutoDisplayChanger {}", env!("CARGO_PKG_VERSION")));
    // SAFETY: the main window is live and the UTF-16 title is valid for this call.
    unsafe {
        let _ = SetWindowTextW(hwnd, PCWSTR(window_title.as_ptr()));
    }
    // Group boxes are created first so sibling controls remain above the frames in z-order.
    for (title, rect) in [
        ("Дисплей и режим", (12, 12, 542, 124)),
        ("Профили приложений", (12, 145, 542, 312)),
        ("Настройки", (565, 12, 304, 445)),
        ("Ручные слоты и сочетания", (12, 466, 857, 188)),
    ] {
        control(
            hwnd,
            instance,
            w!("BUTTON"),
            title,
            0,
            WINDOW_STYLE(BS_GROUPBOX as u32),
            rect,
        )?;
    }
    control(
        hwnd,
        instance,
        w!("STATIC"),
        "Дисплей",
        0,
        WINDOW_STYLE(0),
        (28, 43, 73, 20),
    )?;
    let displays = control(
        hwnd,
        instance,
        w!("COMBOBOX"),
        "",
        ID_DISPLAYS,
        WINDOW_STYLE(CBS_DROPDOWNLIST as u32) | WS_VSCROLL | WS_TABSTOP,
        (103, 39, 307, 200),
    )?;
    control(
        hwnd,
        instance,
        w!("BUTTON"),
        "Обновить",
        ID_REFRESH,
        WS_TABSTOP,
        (420, 38, 116, 27),
    )?;
    control(
        hwnd,
        instance,
        w!("STATIC"),
        "Режим",
        0,
        WINDOW_STYLE(0),
        (28, 82, 73, 20),
    )?;
    let modes = control(
        hwnd,
        instance,
        w!("COMBOBOX"),
        "",
        ID_MODES,
        WINDOW_STYLE(CBS_DROPDOWNLIST as u32) | WS_VSCROLL | WS_TABSTOP,
        (103, 78, 252, 300),
    )?;
    control(
        hwnd,
        instance,
        w!("BUTTON"),
        "Применить",
        ID_APPLY,
        WS_TABSTOP,
        (365, 77, 171, 27),
    )?;

    let global = control(
        hwnd,
        instance,
        w!("BUTTON"),
        "Включить автопереключение",
        ID_ENABLE,
        WINDOW_STYLE(BS_AUTOCHECKBOX as u32) | WS_TABSTOP,
        (28, 169, 500, 25),
    )?;
    let list = control(
        hwnd,
        instance,
        w!("LISTBOX"),
        "",
        ID_LIST,
        WINDOW_STYLE((LBS_EXTENDEDSEL | LBS_NOTIFY | LBS_NOINTEGRALHEIGHT) as u32)
            | WS_BORDER
            | WS_VSCROLL
            | WS_HSCROLL
            | WS_TABSTOP,
        (28, 200, 508, 182),
    )?;
    let buttons = [
        ("Добавить EXE…", ID_ADD),
        ("Изменить", ID_EDIT),
        ("Вкл./выкл.", ID_TOGGLE),
        ("Удалить", ID_DELETE),
    ];
    for (i, (text, id)) in buttons.iter().enumerate() {
        control(
            hwnd,
            instance,
            w!("BUTTON"),
            text,
            *id,
            WS_TABSTOP,
            (28 + 128 * i as i32, 394, 124, 30),
        )?;
    }
    control(
        hwnd,
        instance,
        w!("STATIC"),
        "Выберите дисплей и режим для нового профиля.",
        0,
        WINDOW_STYLE(0),
        (28, 430, 500, 20),
    )?;

    let startup = control(
        hwnd,
        instance,
        w!("BUTTON"),
        "Запускать вместе с Windows",
        ID_STARTUP,
        WINDOW_STYLE(BS_AUTOCHECKBOX as u32) | WS_TABSTOP,
        (582, 40, 270, 25),
    )?;
    let close_tray = control(
        hwnd,
        instance,
        w!("BUTTON"),
        "Закрывать окно в трей",
        ID_CLOSE_TRAY,
        WINDOW_STYLE(BS_AUTOCHECKBOX as u32) | WS_TABSTOP,
        (582, 72, 270, 25),
    )?;
    let minimize_tray = control(
        hwnd,
        instance,
        w!("BUTTON"),
        "Сворачивать окно в трей",
        ID_MINIMIZE_TRAY,
        WINDOW_STYLE(BS_AUTOCHECKBOX as u32) | WS_TABSTOP,
        (582, 104, 270, 25),
    )?;
    control(
        hwnd,
        instance,
        w!("STATIC"),
        "Возвращать исходный режим:",
        0,
        WINDOW_STYLE(0),
        (582, 144, 270, 20),
    )?;
    let focus_restore = control(
        hwnd,
        instance,
        w!("BUTTON"),
        "При потере фокуса",
        ID_FOCUS_RESTORE,
        WINDOW_STYLE(BS_AUTOCHECKBOX as u32) | WS_TABSTOP,
        (582, 169, 270, 25),
    )?;
    let restore_minimized = control(
        hwnd,
        instance,
        w!("BUTTON"),
        "При сворачивании приложения",
        ID_RESTORE_MINIMIZED,
        WINDOW_STYLE(BS_AUTOCHECKBOX as u32) | WS_TABSTOP,
        (582, 201, 270, 25),
    )?;
    control(
        hwnd,
        instance,
        w!("STATIC"),
        "Сведения о дисплеях",
        0,
        WINDOW_STYLE(0),
        (582, 245, 270, 20),
    )?;
    control(
        hwnd,
        instance,
        w!("STATIC"),
        "Длительность, сек. (1–20)",
        0,
        WINDOW_STYLE(0),
        (582, 275, 195, 22),
    )?;
    let overlay_seconds = control(
        hwnd,
        instance,
        w!("EDIT"),
        "5",
        ID_OVERLAY_SECONDS,
        WINDOW_STYLE(ES_NUMBER as u32) | WS_BORDER | WS_TABSTOP,
        (790, 271, 58, 27),
    )?;
    control(
        hwnd,
        instance,
        w!("BUTTON"),
        "Показать сведения",
        ID_INFO,
        WS_TABSTOP,
        (582, 311, 266, 28),
    )?;
    let info_key_button = control(
        hwnd,
        instance,
        w!("BUTTON"),
        "Сведения: Ctrl+Alt+I",
        ID_INFO_KEY,
        WS_TABSTOP,
        (582, 347, 266, 28),
    )?;
    control(
        hwnd,
        instance,
        w!("STATIC"),
        "Сочетание: нажмите кнопку, затем клавиши.\nEsc — отмена, Backspace — удалить.",
        0,
        WINDOW_STYLE(0),
        (582, 382, 266, 38),
    )?;
    control(
        hwnd,
        instance,
        w!("BUTTON"),
        "О программе",
        ID_ABOUT,
        WS_TABSTOP,
        (600, 664, 248, 27),
    )?;

    let slot_page_control = control(
        hwnd,
        instance,
        w!("COMBOBOX"),
        "",
        ID_SLOT_PAGE,
        WINDOW_STYLE(CBS_DROPDOWNLIST as u32) | WS_VSCROLL | WS_TABSTOP,
        (28, 493, 200, 140),
    )?;
    for label in ["Слоты 1–4", "Слоты 5–8", "Слоты 9–12"] {
        add_text(slot_page_control, CB_ADDSTRING, label)?;
    }
    send(slot_page_control, CB_SETCURSEL, 0, 0);
    control(
        hwnd,
        instance,
        w!("STATIC"),
        "Выберите дисплей и режим выше, затем нажмите слот для сохранения.",
        0,
        WINDOW_STYLE(0),
        (240, 497, 600, 22),
    )?;
    let mut slot_buttons = [HWND::default(); PAGE_SIZE];
    for (i, button) in slot_buttons.iter_mut().enumerate() {
        *button = control(
            hwnd,
            instance,
            w!("BUTTON"),
            "",
            ID_SLOT_BASE + i as u16,
            WS_TABSTOP,
            (28 + 204 * i as i32, 529, 196, 32),
        )?;
    }
    let mut key_choices = [HWND::default(); PAGE_SIZE];
    for (i, choice) in key_choices.iter_mut().enumerate() {
        *choice = control(
            hwnd,
            instance,
            w!("BUTTON"),
            "Назначить сочетание",
            ID_KEY_BASE + i as u16,
            WS_TABSTOP,
            (28 + 204 * i as i32, 567, 196, 30),
        )?;
    }
    control(
        hwnd,
        instance,
        w!("STATIC"),
        "Сочетание: нажмите кнопку под слотом, затем клавиши; Esc — отмена, Backspace — удалить.",
        0,
        WINDOW_STYLE(0),
        (28, 611, 816, 22),
    )?;
    control(
        hwnd,
        instance,
        w!("STATIC"),
        "Язык",
        0,
        WINDOW_STYLE(0),
        (582, 424, 65, 22),
    )?;
    let language_control = control(
        hwnd,
        instance,
        w!("COMBOBOX"),
        "",
        ID_LANGUAGE,
        WINDOW_STYLE(CBS_DROPDOWNLIST as u32) | WS_VSCROLL | WS_TABSTOP,
        (648, 420, 200, 190),
    )?;
    for label in [
        "Автоматически (язык системы)",
        "Русский",
        "English",
        "简体中文",
        "Italiano",
        "Français",
    ] {
        add_text(language_control, CB_ADDSTRING, label)?;
    }
    let language_index = Language::OPTIONS
        .iter()
        .position(|value| *value == saved.language)
        .unwrap_or(0);
    send(language_control, CB_SETCURSEL, language_index, 0);
    let status = control(
        hwnd,
        instance,
        w!("STATIC"),
        "Состояние: готово",
        0,
        WINDOW_STYLE(0),
        (15, 702, 850, 40),
    )?;
    let startup_state = windows_autostart::enabled();
    let startup_enabled = startup_state.as_ref().copied().unwrap_or(false);
    let service = Service::start_windows(Duration::from_millis(350), Duration::from_millis(250))?;
    let mut ui = Ui {
        hwnd,
        status,
        language_control,
        global,
        startup,
        focus_restore,
        restore_minimized,
        startup_enabled,
        close_tray,
        minimize_tray,
        overlay_seconds,
        info_key_button,
        displays,
        modes,
        list,
        slot_buttons,
        key_choices,
        capture: None,
        slot_page: 0,
        slot_page_control,
        hotkeys: Hotkeys::new(hwnd),
        info_hotkey: InfoHotkey::new(hwnd),
        instance,
        tray: None,
        config: saved,
        path,
        service,
        available_displays: Vec::new(),
        available_modes: Vec::new(),
        pending: Vec::new(),
    };
    ui.refresh_checkboxes();
    if let Err(error) = startup_state {
        ui.error(format!(
            "{}: {}",
            tr("Не удалось прочитать автозапуск"),
            localization::diagnostic(&error.to_string())
        ));
    }
    // SAFETY: the registered system message name is a NUL-terminated static string.
    TASKBAR_CREATED.store(
        unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
        Ordering::Relaxed,
    );
    let mut tray = Tray::new(hwnd, icon);
    if let Err(error) = tray.add() {
        ui.error(format!(
            "{}. {}",
            localization::diagnostic(&error.to_string()),
            tr("Будет выполнена повторная попытка.")
        ));
    }
    ui.tray = Some(tray);
    ui.refresh_list()?;
    ui.refresh_slots();
    if let Err(error) = ui.update_displays() {
        ui.error(error);
    }
    ui.pending.push(
        ui.service
            .update(
                ui.config.enabled,
                ui.config.restore_on_focus_loss,
                ui.config.restore_on_minimize,
                ui.config.rules.clone(),
            )
            .map_err(io::Error::other)?,
    );
    // SAFETY: hwnd is a live top-level window; timer ID is private to that window, callback None uses WM_TIMER.
    if unsafe { SetTimer(hwnd, 1, 500, None) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    let tray_available = ui.tray.as_ref().is_some_and(|tray| tray.active);
    if !startup_policy::start_hidden(std::env::args_os().skip(1), tray_available) {
        // SAFETY: hwnd is valid and its controls have been constructed.
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
    }
    let mut msg = MSG::default();
    loop {
        // SAFETY: msg is writable, and a null window retrieves the calling thread's messages.
        let status = unsafe { GetMessageW(&mut msg, None, 0, 0) }.0;
        if status == -1 {
            return Err(io::Error::last_os_error().into());
        }
        if status == 0 {
            break;
        }
        // Capture only keyboard messages targeted at this application, not modal dialogs.
        if ui.capture.is_some()
            && msg.hwnd == hwnd
            && (msg.message == WM_KEYDOWN || msg.message == WM_SYSKEYDOWN)
        {
            ui.capture_key(msg.wParam.0 as u32);
            continue;
        }
        // SAFETY: msg was populated by GetMessageW and remains valid during dispatch.
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        loop {
            let action = ACTIONS.with(|queue| queue.borrow_mut().pop_front());
            match action {
                Some(Action::Command(id, event)) => {
                    if let Err(error) = ui.command(id, event) {
                        ui.error(error);
                    }
                }
                Some(Action::Timer) => ui.timer(),
                Some(Action::Hotkey(index)) if ui.capture.is_none() => {
                    if let Err(error) = ui.use_slot(index) {
                        ui.error(error);
                    }
                }
                Some(Action::CancelCapture) => ui.finish_capture(None),
                Some(Action::Hotkey(_)) => {}
                Some(Action::ShowInfo) if ui.capture.is_none() => {
                    if let Err(error) =
                        show_info_windows(hwnd, ui.instance, ui.config.overlay_seconds)
                    {
                        ui.error(error);
                    }
                }
                Some(Action::ShowInfo) => {}
                Some(Action::Open) => {
                    // SAFETY: hwnd is the live GUI window owned by this thread.
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_RESTORE);
                        let _ = SetForegroundWindow(hwnd);
                    }
                }
                Some(Action::TrayMenu) => match tray_menu(hwnd, ui.config.enabled) {
                    Ok(Some(action)) => ACTIONS.with(|q| q.borrow_mut().push_front(action)),
                    Ok(None) => {}
                    Err(error) => ui.error(error),
                },
                Some(Action::ToggleProfiles) => {
                    let previous = ui.config.clone();
                    ui.config.enabled = !ui.config.enabled;
                    ui.commit(previous);
                }
                Some(Action::TaskbarCreated) => {
                    if let Some(tray) = ui.tray.as_mut() {
                        if let Err(error) = tray.add() {
                            // SAFETY: keep our live window reachable if Explorer cannot restore the icon.
                            unsafe {
                                let _ = ShowWindow(hwnd, SW_RESTORE);
                            }
                            ui.error(error);
                        }
                    }
                }
                Some(Action::Minimize) => {
                    let tray_active = ui.tray.as_ref().is_some_and(|tray| tray.active);
                    // SAFETY: the window belongs to this thread; ignore stale minimize notifications.
                    if tray_behavior::on_minimize(ui.config.minimize_to_tray, tray_active)
                        == MinimizeAction::Hide
                        && unsafe { IsIconic(hwnd).as_bool() }
                    {
                        // SAFETY: tray is available and hwnd remains owned by this thread.
                        unsafe {
                            let _ = ShowWindow(hwnd, SW_HIDE);
                        }
                    }
                }
                Some(Action::Close)
                    if tray_behavior::on_close(
                        ui.config.close_to_tray,
                        ui.tray.as_ref().is_some_and(|tray| tray.active),
                    ) == CloseAction::Hide =>
                {
                    // SAFETY: hide the live GUI window while the tray icon remains available.
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                }
                Some(Action::Close | Action::Exit) => {
                    if let Err(error) = ui.service.shutdown() {
                        let text = format!(
                            "{}: {error}\n{}",
                            tr("Не удалось восстановить исходный режим"),
                            tr("Выйти всё равно? Повторите попытку, выбрав Нет.")
                        );
                        if message(hwnd, &text, MB_YESNO | MB_ICONERROR) != IDYES {
                            continue;
                        }
                    }
                    ui.hotkeys.clear();
                    ui.info_hotkey.remove();
                    close_info_windows(hwnd);
                    if let Some(tray) = ui.tray.as_mut() {
                        tray.remove();
                    }
                    // SAFETY: the timer and window belong to this GUI thread and are still live.
                    unsafe {
                        let _ = KillTimer(hwnd, 1);
                        let _ = DestroyWindow(hwnd);
                    }
                }
                None => break,
            }
        }
    }
    UI_FONT.with(|value| {
        let font = value.replace(HFONT(std::ptr::null_mut()));
        if !font.is_invalid() {
            // SAFETY: the main message loop has exited and controls are destroyed.
            unsafe {
                let _ = DeleteObject(font);
            }
        }
    });
    Ok(())
}
