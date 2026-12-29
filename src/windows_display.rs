//! Windows CCD display backend. Experimental until verified on real hardware.
use crate::profiles::{DisplayBackend, DisplayBaseline, Mode};
use std::io;
use std::mem::size_of;
use std::sync::Arc;
use windows::core::PCWSTR;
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
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, HWND};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_DESC, DXGI_MODE_SCANLINE_ORDER_LOWER_FIELD_FIRST,
    DXGI_MODE_SCANLINE_ORDER_UPPER_FIELD_FIRST,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput, DXGI_ENUM_MODES_SCALING, DXGI_ERROR_NOT_FOUND,
};
use windows::Win32::Graphics::Gdi::{
    ChangeDisplaySettingsExW, EnumDisplaySettingsW, CDS_TEST, CDS_UPDATEREGISTRY, DEVMODEW,
    DISP_CHANGE_SUCCESSFUL, DM_DISPLAYFLAGS, DM_DISPLAYFREQUENCY, DM_INTERLACED, DM_PELSHEIGHT,
    DM_PELSWIDTH, ENUM_DISPLAY_SETTINGS_MODE,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveDisplay {
    /// Windows monitor device path, which may change after physical reconnection or driver changes.
    pub id: String,
    pub friendly_name: String,
    /// GDI DISPLAY number when available (may differ from Windows Settings identification).
    pub display_number: Option<u32>,
    pub current_mode: Mode,
    /// Physical signal reported by CCD, or None if the target timing is unavailable.
    pub signal_mode: Option<Mode>,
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
    // QDC_ONLY_ACTIVE_PATHS without virtual-mode flags exposes the target mode index.
    // The target timing describes the physical signal; do not rotate its dimensions to desktop coordinates.
    // SAFETY: no virtual-mode flag was requested, so the union contains modeInfoIdx.
    let target_index = unsafe { path.targetInfo.Anonymous.modeInfoIdx } as usize;
    let signal_mode = modes
        .get(target_index)
        .filter(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_TARGET)
        .and_then(|target| {
            // SAFETY: infoType identifies the targetMode union member.
            let signal = unsafe { target.Anonymous.targetMode.targetVideoSignalInfo };
            let mode = Mode {
                width: signal.activeSize.cx,
                height: signal.activeSize.cy,
                refresh_num: signal.vSyncFreq.Numerator,
                refresh_den: signal.vSyncFreq.Denominator,
            };
            mode.valid().then_some(mode)
        });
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
        signal_mode,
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

/// Exact CCD information required to restore the previously active output timing.
#[derive(Clone, Copy)]
struct WindowsBaseline {
    source: DISPLAYCONFIG_MODE_INFO,
    target: DISPLAYCONFIG_MODE_INFO,
    target_path: windows::Win32::Devices::Display::DISPLAYCONFIG_PATH_TARGET_INFO,
    source_adapter: windows::Win32::Foundation::LUID,
    source_id: u32,
}

fn exact_baseline(id: &str) -> io::Result<(Mode, WindowsBaseline)> {
    let (paths, modes) = query_config(QDC_ONLY_ACTIVE_PATHS)?;
    let index = matched_path(id, &paths, &modes)?;
    let path = &paths[index];
    if paths.iter().enumerate().any(|(i, p)| {
        i != index
            && p.sourceInfo.id == path.sourceInfo.id
            && p.sourceInfo.adapterId == path.sourceInfo.adapterId
    }) {
        return Err(io::Error::other("Cloned displays are not supported"));
    }
    // SAFETY: QDC_ONLY_ACTIVE_PATHS was used without virtual mode flags.
    let source_idx = unsafe { path.sourceInfo.Anonymous.modeInfoIdx } as usize;
    // SAFETY: the target union also contains the legacy modeInfoIdx in this query.
    let target_idx = unsafe { path.targetInfo.Anonymous.modeInfoIdx } as usize;
    let source = *modes
        .get(source_idx)
        .filter(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)
        .ok_or_else(|| io::Error::other("Cannot capture source mode"))?;
    let target = *modes
        .get(target_idx)
        .filter(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_TARGET)
        .ok_or_else(|| io::Error::other("Cannot capture target signal timing"))?;
    let mut target_path = path.targetInfo;
    let (database, _) = query_config(QDC_DATABASE_CURRENT)?;
    target_path.scaling = database
        .iter()
        .find(|p| {
            p.targetInfo.id == path.targetInfo.id
                && p.targetInfo.adapterId == path.targetInfo.adapterId
        })
        .ok_or_else(|| io::Error::other("Cannot capture persisted display scaling"))?
        .targetInfo
        .scaling;
    Ok((
        read_display(path, &modes)?.current_mode,
        WindowsBaseline {
            source,
            target,
            target_path,
            source_adapter: path.sourceInfo.adapterId,
            source_id: path.sourceInfo.id,
        },
    ))
}

fn same_target_timing(a: &DISPLAYCONFIG_MODE_INFO, b: &DISPLAYCONFIG_MODE_INFO) -> bool {
    if a.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_TARGET
        || b.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_TARGET
    {
        return false;
    }
    // SAFETY: both infoType values were verified as TARGET.
    let a = unsafe { a.Anonymous.targetMode.targetVideoSignalInfo };
    // SAFETY: both infoType values were verified as TARGET.
    let b = unsafe { b.Anonymous.targetMode.targetVideoSignalInfo };
    // SAFETY: both fields of this union are u32 representations of the same signal metadata.
    let a_extra = unsafe { a.Anonymous.videoStandard };
    // SAFETY: as above, reading the same u32 representation is valid.
    let b_extra = unsafe { b.Anonymous.videoStandard };
    a.pixelRate == b.pixelRate
        && a.hSyncFreq == b.hSyncFreq
        && a.vSyncFreq == b.vSyncFreq
        && a.activeSize == b.activeSize
        && a.totalSize == b.totalSize
        && a.scanLineOrdering == b.scanLineOrdering
        && a_extra == b_extra
}

fn restore_exact_baseline(id: &str, saved: &WindowsBaseline) -> io::Result<()> {
    let (mut paths, mut modes) = query_config(QDC_ONLY_ACTIVE_PATHS)?;
    let index = matched_path(id, &paths, &modes)?;
    let current = paths[index];
    if current.sourceInfo.id != saved.source_id
        || current.sourceInfo.adapterId != saved.source_adapter
        || current.targetInfo.id != saved.target_path.id
        || current.targetInfo.adapterId != saved.target_path.adapterId
    {
        return Err(io::Error::other(
            "Display path changed; cannot safely restore signal",
        ));
    }
    if paths.iter().enumerate().any(|(i, p)| {
        i != index
            && p.sourceInfo.id == current.sourceInfo.id
            && p.sourceInfo.adapterId == current.sourceInfo.adapterId
    }) {
        return Err(io::Error::other("Cloned displays are not supported"));
    }
    // Preserve each display's persisted scaling when supplying the complete path array.
    let (database, _) = query_config(QDC_DATABASE_CURRENT)?;
    for path in &mut paths {
        path.targetInfo.scaling = database
            .iter()
            .find(|p| {
                p.targetInfo.id == path.targetInfo.id
                    && p.targetInfo.adapterId == path.targetInfo.adapterId
            })
            .ok_or_else(|| io::Error::other("Cannot determine persisted display scaling"))?
            .targetInfo
            .scaling;
    }
    // SAFETY: QDC_ONLY_ACTIVE_PATHS was queried without virtual mode flags.
    let source_idx = unsafe { current.sourceInfo.Anonymous.modeInfoIdx } as usize;
    // SAFETY: the target union contains the legacy modeInfoIdx for this query.
    let target_idx = unsafe { current.targetInfo.Anonymous.modeInfoIdx } as usize;
    let source = modes
        .get(source_idx)
        .filter(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)
        .ok_or_else(|| io::Error::other("Missing current source mode"))?;
    // SAFETY: the type of both records is SOURCE, so sourceMode is the active union member.
    let old_source = unsafe { saved.source.Anonymous.sourceMode };
    // SAFETY: source.infoType identifies the sourceMode union member.
    let existing_source = unsafe { source.Anonymous.sourceMode };
    if existing_source.width == old_source.width
        && existing_source.height == old_source.height
        && existing_source.pixelFormat == old_source.pixelFormat
        && current.targetInfo.rotation == saved.target_path.rotation
        && current.targetInfo.refreshRate == saved.target_path.refreshRate
        && current.targetInfo.scanLineOrdering == saved.target_path.scanLineOrdering
        && paths[index].targetInfo.scaling == saved.target_path.scaling
        && modes
            .get(target_idx)
            .is_some_and(|target| same_target_timing(target, &saved.target))
    {
        return Ok(());
    }
    let source = &mut modes[source_idx];
    // SAFETY: as above, source.infoType identifies the sourceMode union member.
    let current_source = unsafe { &mut source.Anonymous.sourceMode };
    // Keep the current desktop position so we do not move unrelated displays.
    current_source.width = old_source.width;
    current_source.height = old_source.height;
    current_source.pixelFormat = old_source.pixelFormat;
    let target_slot = if modes
        .get(target_idx)
        .is_some_and(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_TARGET)
    {
        target_idx
    } else {
        // Avoid duplicate target identities when a target mode exists but the path does not reference it.
        modes
            .iter()
            .position(|m| {
                m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_TARGET
                    && m.id == saved.target.id
                    && m.adapterId == saved.target.adapterId
            })
            .unwrap_or_else(|| {
                modes.push(saved.target);
                modes.len() - 1
            })
    };
    modes[target_slot] = saved.target;
    let target = &mut paths[index].targetInfo;
    target.Anonymous.modeInfoIdx =
        u32::try_from(target_slot).map_err(|_| io::Error::other("Too many display modes"))?;
    target.rotation = saved.target_path.rotation;
    target.scaling = saved.target_path.scaling;
    target.refreshRate = saved.target_path.refreshRate;
    target.scanLineOrdering = saved.target_path.scanLineOrdering;
    // SAFETY: both arrays are initialized CCD data; the first call only validates them.
    let status = unsafe {
        SetDisplayConfig(
            Some(&paths),
            Some(&modes),
            SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_VALIDATE,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status));
    }
    // SAFETY: the exact configuration was validated above; no ALLOW_CHANGES flag is used.
    let status = unsafe {
        SetDisplayConfig(
            Some(&paths),
            Some(&modes),
            SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_APPLY | SDC_SAVE_TO_DATABASE,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status));
    }
    let (paths_after, modes_after) = query_config(QDC_ONLY_ACTIVE_PATHS)?;
    let i = matched_path(id, &paths_after, &modes_after)?;
    // SAFETY: info types checked during capture; targetMode is valid here.
    let requested = unsafe { saved.target.Anonymous.targetMode.targetVideoSignalInfo };
    let actual = read_display(&paths_after[i], &modes_after)?;
    let expected = Mode {
        width: requested.activeSize.cx,
        height: requested.activeSize.cy,
        refresh_num: requested.vSyncFreq.Numerator,
        refresh_den: requested.vSyncFreq.Denominator,
    };
    // SAFETY: type was checked during capture.
    let original_source = unsafe { saved.source.Anonymous.sourceMode };
    let rotate = saved.target_path.rotation == DISPLAYCONFIG_ROTATION_ROTATE90
        || saved.target_path.rotation == DISPLAYCONFIG_ROTATION_ROTATE270;
    let expected_width = if rotate {
        original_source.height
    } else {
        original_source.width
    };
    let expected_height = if rotate {
        original_source.width
    } else {
        original_source.height
    };
    // SAFETY: QDC_ONLY_ACTIVE_PATHS was queried without virtual mode flags.
    let result_target = unsafe { paths_after[i].targetInfo.Anonymous.modeInfoIdx } as usize;
    if actual.current_mode.width != expected_width
        || actual.current_mode.height != expected_height
        || !actual
            .signal_mode
            .as_ref()
            .is_some_and(|m| m.equivalent(&expected))
        || !modes_after
            .get(result_target)
            .is_some_and(|m| same_target_timing(m, &saved.target))
    {
        return Err(io::Error::other(
            "Windows did not restore the original desktop and signal",
        ));
    }
    Ok(())
}

/// Compare the desktop and the physical target signal, with the target rotated into
/// desktop coordinates. Unknown signal timings are never treated as a match.
fn requested_mode_active(id: &str, desired: &Mode) -> io::Result<bool> {
    let (paths, modes) = query_config(QDC_ONLY_ACTIVE_PATHS)?;
    let index = matched_path(id, &paths, &modes)?;
    let display = read_display(&paths[index], &modes)?;
    let rotate = paths[index].targetInfo.rotation == DISPLAYCONFIG_ROTATION_ROTATE90
        || paths[index].targetInfo.rotation == DISPLAYCONFIG_ROTATION_ROTATE270;
    Ok(display.current_mode.equivalent(desired)
        && display.signal_mode.as_ref().is_some_and(|signal| {
            let signal = Mode {
                width: if rotate { signal.height } else { signal.width },
                height: if rotate { signal.width } else { signal.height },
                refresh_num: signal.refresh_num,
                refresh_den: signal.refresh_den,
            };
            signal.equivalent(desired)
        }))
}

/// GDI does not expose rational refresh rates. Only try exact integer rates, and only
/// on a single active display so GDI cannot unexpectedly rearrange other displays.
fn try_gdi_mode(id: &str, desired: &Mode) -> io::Result<()> {
    if !desired.valid() || desired.refresh_num % desired.refresh_den != 0 {
        return Err(io::Error::other(
            "Exact signal timing unavailable through GDI",
        ));
    }
    let (paths, modes) = query_config(QDC_ONLY_ACTIVE_PATHS)?;
    if paths.len() != 1 {
        return Err(io::Error::other(
            "Signal fallback is unavailable with multiple displays",
        ));
    }
    let index = matched_path(id, &paths, &modes)?;
    let name = gdi_name(&paths[index])?;
    let name: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let name = PCWSTR(name.as_ptr());
    for number in 0..4096u32 {
        let mut available = DEVMODEW {
            dmSize: u16::try_from(size_of::<DEVMODEW>())
                .map_err(|_| io::Error::other("DEVMODE too large"))?,
            ..Default::default()
        };
        // SAFETY: name is a terminated GDI device string; available points to a correctly sized record.
        if !unsafe {
            EnumDisplaySettingsW(name, ENUM_DISPLAY_SETTINGS_MODE(number), &mut available)
        }
        .as_bool()
        {
            break;
        }
        // SAFETY: DM_DISPLAYFLAGS identifies dmDisplayFlags as the active DEVMODE union field.
        let interlaced = (available.dmFields & DM_DISPLAYFLAGS).0 != 0
            && (unsafe { available.Anonymous2.dmDisplayFlags } & DM_INTERLACED.0) != 0;
        if available.dmPelsWidth != desired.width
            || available.dmPelsHeight != desired.height
            || available.dmDisplayFrequency != desired.refresh_num / desired.refresh_den
            || interlaced
        {
            continue;
        }
        let requested = DEVMODEW {
            dmSize: available.dmSize,
            dmFields: DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY,
            dmPelsWidth: available.dmPelsWidth,
            dmPelsHeight: available.dmPelsHeight,
            dmDisplayFrequency: available.dmDisplayFrequency,
            ..Default::default()
        };
        // SAFETY: the DEVMODE contains only the explicitly selected enumerated fields. CDS_TEST changes nothing.
        let tested = unsafe {
            ChangeDisplaySettingsExW(name, Some(&requested), HWND::default(), CDS_TEST, None)
        };
        if tested != DISP_CHANGE_SUCCESSFUL {
            continue;
        }
        // SAFETY: the exact same mode passed CDS_TEST; the stable name and record remain live.
        let applied = unsafe {
            ChangeDisplaySettingsExW(
                name,
                Some(&requested),
                HWND::default(),
                CDS_UPDATEREGISTRY,
                None,
            )
        };
        if applied != DISP_CHANGE_SUCCESSFUL {
            return Err(io::Error::other(format!(
                "Windows GDI rejected display mode ({})",
                applied.0
            )));
        }
        if requested_mode_active(id, desired)? {
            return Ok(());
        }
        return Err(io::Error::other(
            "Windows applied a different physical signal",
        ));
    }
    Err(io::Error::other("No matching GDI mode passed validation"))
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
    fn capture_baseline(&mut self, id: &str) -> io::Result<DisplayBaseline> {
        let (mode, snapshot) = exact_baseline(id)?;
        Ok(DisplayBaseline {
            mode,
            platform: Some(Arc::new(snapshot)),
        })
    }
    fn restore_baseline(&mut self, id: &str, baseline: &DisplayBaseline) -> io::Result<()> {
        let snapshot = baseline
            .platform
            .as_ref()
            .and_then(|p| p.downcast_ref::<WindowsBaseline>())
            .ok_or_else(|| io::Error::other("Missing original Windows signal snapshot"))?;
        restore_exact_baseline(id, snapshot)
    }
    fn needs_apply(&mut self, id: &str, _current: &Mode, desired: &Mode) -> io::Result<bool> {
        Ok(!requested_mode_active(id, desired)?)
    }
    fn apply_mode(&mut self, id: &str, mode: &Mode) -> io::Result<()> {
        if requested_mode_active(id, mode)? {
            return Ok(());
        }
        let (_, before) = exact_baseline(id)?;
        match self.apply_checked(id, mode, true) {
            Ok(()) => Ok(()),
            Err(error) => match restore_exact_baseline(id, &before) {
                Ok(()) => Err(error),
                Err(restore) => Err(io::Error::other(format!(
                    "{error}; signal rollback failed: {restore}"
                ))),
            },
        }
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
            return if require_dxgi && !requested_mode_active(id, mode)? {
                try_gdi_mode(id, mode)
            } else {
                Ok(())
            };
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
        if require_dxgi && !requested_mode_active(id, mode)? {
            return try_gdi_mode(id, mode);
        }
        Ok(())
    }
}
