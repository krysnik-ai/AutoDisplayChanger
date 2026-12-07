//! Windows CCD display backend. Experimental until verified on real hardware.
use crate::profiles::{DisplayBackend, Mode};
use std::io;
use std::mem::size_of;
use windows::Win32::Devices::Display::{
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig, SetDisplayConfig,
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
    DISPLAYCONFIG_MODE_INFO_TYPE_TARGET, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_RATIONAL,
    DISPLAYCONFIG_ROTATION_ROTATE270, DISPLAYCONFIG_ROTATION_ROTATE90,
    DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
    DISPLAYCONFIG_TARGET_DEVICE_NAME, DISPLAYCONFIG_TOPOLOGY_ID, QDC_DATABASE_CURRENT,
    QDC_ONLY_ACTIVE_PATHS, QUERY_DISPLAY_CONFIG_FLAGS, SDC_APPLY, SDC_SAVE_TO_DATABASE,
    SDC_USE_SUPPLIED_DISPLAY_CONFIG, SDC_VALIDATE,
};
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_DESC, DXGI_MODE_SCANLINE_ORDER_LOWER_FIELD_FIRST,
    DXGI_MODE_SCANLINE_ORDER_UPPER_FIELD_FIRST,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput, DXGI_ENUM_MODES_SCALING, DXGI_ERROR_NOT_FOUND,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveDisplay {
    /// Windows monitor device path, which may change after physical reconnection or driver changes.
    pub id: String,
    pub friendly_name: String,
    /// GDI DISPLAY number when available (may differ from Windows Settings identification).
    pub display_number: Option<u32>,
    pub current_mode: Mode,
    pub desktop_x: i32,
    pub desktop_y: i32,
}

fn os_error(code: u32) -> io::Error {
    io::Error::from_raw_os_error(code as i32)
}
fn from_wide(value: &[u16]) -> String {
    let length = value.iter().position(|x| *x == 0).unwrap_or(value.len());
    String::from_utf16_lossy(&value[..length])
}

/// Queries all active display paths. A topology change during the query is retried up to 5 times.
/// Returns an error rather than an incomplete list if a path cannot be identified or read.
pub fn active_displays() -> io::Result<Vec<ActiveDisplay>> {
    let (paths, modes) = query_config(QDC_ONLY_ACTIVE_PATHS)?;
    paths.iter().map(|p| read_display(p, &modes)).collect()
}

fn query_config(
    flags: QUERY_DISPLAY_CONFIG_FLAGS,
) -> io::Result<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>)> {
    for _ in 0..5 {
        let (mut path_count, mut mode_count) = (0u32, 0u32);
        // SAFETY: count pointers refer to valid u32 values.
        let status =
            unsafe { GetDisplayConfigBufferSizes(flags, &mut path_count, &mut mode_count) };
        if status != ERROR_SUCCESS {
            return Err(os_error(status.0));
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        let mut topology = DISPLAYCONFIG_TOPOLOGY_ID::default();
        let topology_ptr = if flags == QDC_DATABASE_CURRENT {
            Some(&mut topology as *mut _)
        } else {
            None
        };
        // SAFETY: buffers have lengths matching the input counts; topology is present only for DATABASE_CURRENT.
        let status = unsafe {
            QueryDisplayConfig(
                flags,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                topology_ptr,
            )
        };
        if status == ERROR_INSUFFICIENT_BUFFER {
            continue;
        }
        if status != ERROR_SUCCESS {
            return Err(os_error(status.0));
        }
        paths.truncate(path_count as usize);
        modes.truncate(mode_count as usize);
        return Ok((paths, modes));
    }
    Err(io::Error::other(
        "Display topology changed repeatedly while querying",
    ))
}

fn read_display(
    path: &DISPLAYCONFIG_PATH_INFO,
    modes: &[DISPLAYCONFIG_MODE_INFO],
) -> io::Result<ActiveDisplay> {
    // SAFETY: QDC_ONLY_ACTIVE_PATHS without virtual-mode flags uses the modeInfoIdx union member.
    let source_index = unsafe { path.sourceInfo.Anonymous.modeInfoIdx } as usize;
    let source_info = modes
        .get(source_index)
        .filter(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)
        .ok_or_else(|| io::Error::other("No source mode for active display"))?;
    // SAFETY: infoType above proves that the sourceMode union member is active.
    let source = unsafe { source_info.Anonymous.sourceMode };
    let mut frequency = path.targetInfo.refreshRate;
    if frequency.Numerator == 0 || frequency.Denominator == 0 {
        // SAFETY: no virtual-mode flag was requested, so the union contains modeInfoIdx.
        let target_index = unsafe { path.targetInfo.Anonymous.modeInfoIdx } as usize;
        if let Some(target) = modes
            .get(target_index)
            .filter(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_TARGET)
        {
            // SAFETY: the infoType was checked before accessing targetMode.
            frequency = unsafe { target.Anonymous.targetMode.targetVideoSignalInfo.vSyncFreq };
        }
    }
    let rotated = path.targetInfo.rotation == DISPLAYCONFIG_ROTATION_ROTATE90
        || path.targetInfo.rotation == DISPLAYCONFIG_ROTATION_ROTATE270;
    let mode = Mode {
        width: if rotated { source.height } else { source.width },
        height: if rotated { source.width } else { source.height },
        refresh_num: frequency.Numerator,
        refresh_den: frequency.Denominator,
    };
    if !mode.valid() {
        return Err(io::Error::other("Invalid current display mode"));
    }
    let mut name = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
    name.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
    name.header.size = size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32;
    name.header.adapterId = path.targetInfo.adapterId;
    name.header.id = path.targetInfo.id;
    // SAFETY: header is first field of the correctly initialized DISPLAYCONFIG_TARGET_DEVICE_NAME.
    let status = unsafe { DisplayConfigGetDeviceInfo(&mut name.header) };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status));
    }
    let id = from_wide(&name.monitorDevicePath);
    if id.is_empty() {
        return Err(io::Error::other("No stable monitor device path"));
    }
    Ok(ActiveDisplay {
        id,
        friendly_name: from_wide(&name.monitorFriendlyDeviceName),
        display_number: gdi_name(path).ok().and_then(|name| {
            name.rsplit_once("DISPLAY")
                .and_then(|(_, number)| number.parse::<u32>().ok())
        }),
        current_mode: mode,
        desktop_x: source.position.x,
        desktop_y: source.position.y,
    })
}

fn gdi_name(path: &DISPLAYCONFIG_PATH_INFO) -> io::Result<String> {
    let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
    name.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
    name.header.size = size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
    name.header.adapterId = path.sourceInfo.adapterId;
    name.header.id = path.sourceInfo.id;
    // SAFETY: the header is the first field, with correct size/type/identity for the request.
    let code = unsafe { DisplayConfigGetDeviceInfo(&mut name.header) };
    if code != 0 {
        return Err(io::Error::from_raw_os_error(code));
    }
    let text = from_wide(&name.viewGdiDeviceName);
    if text.is_empty() {
        return Err(io::Error::other("No GDI source name"));
    }
    Ok(text)
}

fn matched_path(
    id: &str,
    paths: &[DISPLAYCONFIG_PATH_INFO],
    modes: &[DISPLAYCONFIG_MODE_INFO],
) -> io::Result<usize> {
    for (index, path) in paths.iter().enumerate() {
        if read_display(path, modes)?.id.eq_ignore_ascii_case(id) {
            return Ok(index);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "Display is no longer connected",
    ))
}

/// Enumerates native progressive DXGI modes with exact rational refresh rates. GPU-specific
/// custom resolutions or refresh rates absent from DXGI may not be returned.
pub fn supported_modes(id: &str) -> io::Result<Vec<Mode>> {
    let (paths, config_modes) = query_config(QDC_ONLY_ACTIVE_PATHS)?;
    let index = matched_path(id, &paths, &config_modes)?;
    let wanted_name = gdi_name(&paths[index])?;
    let rotated = paths[index].targetInfo.rotation == DISPLAYCONFIG_ROTATION_ROTATE90
        || paths[index].targetInfo.rotation == DISPLAYCONFIG_ROTATION_ROTATE270;
    // SAFETY: CreateDXGIFactory1 constructs an owned reference-counted COM interface.
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.map_err(io::Error::other)?;
    let mut adapter_index = 0;
    loop {
        // SAFETY: factory is a live COM interface; enumeration returns a managed COM reference.
        let adapter = match unsafe { factory.EnumAdapters1(adapter_index) } {
            Ok(a) => a,
            Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(e) => return Err(io::Error::other(e)),
        };
        adapter_index += 1;
        let mut output_index = 0;
        loop {
            // SAFETY: adapter is a live COM interface; output is managed by windows-rs.
            let output = match unsafe { adapter.EnumOutputs(output_index) } {
                Ok(o) => o,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => return Err(io::Error::other(e)),
            };
            output_index += 1;
            // SAFETY: output is a valid COM interface; returned descriptor is owned.
            let desc = unsafe { output.GetDesc() }.map_err(io::Error::other)?;
            if from_wide(&desc.DeviceName).eq_ignore_ascii_case(&wanted_name) {
                return collect_modes(&output, rotated);
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "No DXGI output for display",
    ))
}

fn collect_modes(output: &IDXGIOutput, rotated: bool) -> io::Result<Vec<Mode>> {
    let mut count = 0;
    // SAFETY: count is a valid output pointer and None requests just the required buffer length.
    unsafe {
        output.GetDisplayModeList(
            DXGI_FORMAT_B8G8R8A8_UNORM,
            DXGI_ENUM_MODES_SCALING,
            &mut count,
            None,
        )
    }
    .map_err(io::Error::other)?;
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut records = vec![DXGI_MODE_DESC::default(); count as usize];
    // SAFETY: records contains count initialized entries, and DXGI writes at most that many.
    unsafe {
        output.GetDisplayModeList(
            DXGI_FORMAT_B8G8R8A8_UNORM,
            DXGI_ENUM_MODES_SCALING,
            &mut count,
            Some(records.as_mut_ptr()),
        )
    }
    .map_err(io::Error::other)?;
    records.truncate(count as usize);
    let mut modes: Vec<Mode> = Vec::new();
    for r in records {
        if r.ScanlineOrdering == DXGI_MODE_SCANLINE_ORDER_LOWER_FIELD_FIRST
            || r.ScanlineOrdering == DXGI_MODE_SCANLINE_ORDER_UPPER_FIELD_FIRST
        {
            continue;
        }
        let mode = Mode {
            width: if rotated { r.Height } else { r.Width },
            height: if rotated { r.Width } else { r.Height },
            refresh_num: r.RefreshRate.Numerator,
            refresh_den: r.RefreshRate.Denominator,
        };
        if mode.valid() && !modes.iter().any(|m| m.equivalent(&mode)) {
            modes.push(mode);
        }
    }
    Ok(modes)
}

/// Experimental display backend. Refuses cloned sources, unknown scaling, unsupported modes,
/// or configurations Windows cannot validate without automatically changing other displays.
pub struct WindowsDisplayBackend;
impl DisplayBackend for WindowsDisplayBackend {
    type Error = io::Error;
    fn current_mode(&mut self, id: &str) -> io::Result<Mode> {
        let (paths, modes) = query_config(QDC_ONLY_ACTIVE_PATHS)?;
        let index = matched_path(id, &paths, &modes)?;
        Ok(read_display(&paths[index], &modes)?.current_mode)
    }
    fn apply_mode(&mut self, id: &str, mode: &Mode) -> io::Result<()> {
        self.apply_checked(id, mode, true)
    }
    fn restore_mode(&mut self, id: &str, mode: &Mode) -> io::Result<()> {
        self.apply_checked(id, mode, false)
    }
}
impl WindowsDisplayBackend {
    // Previously observed modes can be absent from DXGI's current list. Still require Windows
    // CCD validation and exact post-apply verification; do not broaden user-selected modes.
    fn apply_checked(&mut self, id: &str, mode: &Mode, require_dxgi: bool) -> io::Result<()> {
        if !mode.valid() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid display mode",
            ));
        }
        if self.current_mode(id)?.equivalent(mode) {
            return Ok(());
        }
        if require_dxgi && !supported_modes(id)?.iter().any(|m| m.equivalent(mode)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Mode not currently reported by DXGI",
            ));
        }
        let (mut paths, mut modes) = query_config(QDC_ONLY_ACTIVE_PATHS)?;
        let index = matched_path(id, &paths, &modes)?;
        let selected_source = paths[index].sourceInfo;
        if paths.iter().enumerate().any(|(i, p)| {
            i != index
                && p.sourceInfo.id == selected_source.id
                && p.sourceInfo.adapterId == selected_source.adapterId
        }) {
            return Err(io::Error::other("Cloned displays are not supported"));
        }
        // Preserve configured scaling, rather than persisting the active path's often-identity scaling.
        let (database, _) = query_config(QDC_DATABASE_CURRENT)?;
        for path in &mut paths {
            let stored = database
                .iter()
                .find(|p| {
                    p.targetInfo.id == path.targetInfo.id
                        && p.targetInfo.adapterId == path.targetInfo.adapterId
                })
                .ok_or_else(|| io::Error::other("Cannot determine persisted display scaling"))?;
            path.targetInfo.scaling = stored.targetInfo.scaling;
        }
        // SAFETY: QDC_ONLY_ACTIVE_PATHS without virtual-mode flags returns modeInfoIdx.
        let source_index = unsafe { paths[index].sourceInfo.Anonymous.modeInfoIdx } as usize;
        let source = modes
            .get_mut(source_index)
            .filter(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)
            .ok_or_else(|| io::Error::other("Missing display source mode"))?;
        let rotated = paths[index].targetInfo.rotation == DISPLAYCONFIG_ROTATION_ROTATE90
            || paths[index].targetInfo.rotation == DISPLAYCONFIG_ROTATION_ROTATE270;
        // Writing a union field is safe; infoType confirms it is a source mode.
        source.Anonymous.sourceMode.width = if rotated { mode.height } else { mode.width };
        source.Anonymous.sourceMode.height = if rotated { mode.width } else { mode.height };
        let target = &mut paths[index].targetInfo;
        target.refreshRate = DISPLAYCONFIG_RATIONAL {
            Numerator: mode.refresh_num,
            Denominator: mode.refresh_den,
        };
        target.scanLineOrdering = DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE;
        target.Anonymous.modeInfoIdx = u32::MAX;
        // SAFETY: paths and modes are initialized CCD arrays returned by QueryDisplayConfig;
        // validation uses their sizes, checks validity and does not change the system.
        let code = unsafe {
            SetDisplayConfig(
                Some(&paths),
                Some(&modes),
                SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_VALIDATE,
            )
        };
        if code != 0 {
            return Err(io::Error::from_raw_os_error(code));
        }
        // SAFETY: Windows validated this CCD configuration immediately above. No ALLOW_CHANGES is used.
        let code = unsafe {
            SetDisplayConfig(
                Some(&paths),
                Some(&modes),
                SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_APPLY | SDC_SAVE_TO_DATABASE,
            )
        };
        if code != 0 {
            return Err(io::Error::from_raw_os_error(code));
        }
        if !self.current_mode(id)?.equivalent(mode) {
            return Err(io::Error::other(
                "Windows did not apply the requested mode exactly",
            ));
        }
        Ok(())
    }
}
