use super::{PrivacyMode, PrivacyModeState, INVALID_PRIVACY_MODE_CONN_ID, NO_PHYSICAL_DISPLAYS};
use crate::{platform::windows::reg_display_settings, virtual_display_manager};
use hbb_common::{allow_err, bail, config::Config, log, ResultType};
use std::{
    io::Error,
    ops::{Deref, DerefMut},
    thread,
    time::Duration,
};
use virtual_display::MonitorMode;
use winapi::{
    shared::{
        basetsd::UINT32,
        minwindef::{DWORD, FALSE},
        ntdef::{LUID, NULL, WCHAR},
        windef::POINTL,
    },
    um::{
        wingdi::{
            DEVMODEW, DISPLAY_DEVICEW, DISPLAY_DEVICE_ACTIVE, DISPLAY_DEVICE_ATTACHED_TO_DESKTOP,
            DISPLAY_DEVICE_MIRRORING_DRIVER, DISPLAY_DEVICE_PRIMARY_DEVICE, DM_POSITION,
            DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
            DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
            DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_PATH_MODE_IDX_INVALID,
            DISPLAYCONFIG_PIXELFORMAT_32BPP, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
            QDC_ONLY_ACTIVE_PATHS, SDC_APPLY,
            SDC_ALLOW_CHANGES, SDC_USE_SUPPLIED_DISPLAY_CONFIG, SDC_VALIDATE,
        },
        winuser::{
            ChangeDisplaySettingsExW, EnumDisplayDevicesW, EnumDisplaySettingsExW,
            EnumDisplaySettingsW, CDS_NORESET, CDS_RESET, CDS_SET_PRIMARY, CDS_UPDATEREGISTRY,
            DISP_CHANGE_FAILED, DISP_CHANGE_SUCCESSFUL, EDD_GET_DEVICE_INTERFACE_NAME,
            ENUM_CURRENT_SETTINGS, ENUM_REGISTRY_SETTINGS,
        },
    },
};

// CCD (SetDisplayConfig) is exported by user32.dll on Windows 10+.
// These functions are not exposed by the `winapi` crate, so we declare them here.
#[link(name = "user32")]
extern "system" {
    fn GetDisplayConfigBufferSizes(
        flags: DWORD,
        numPathArrayElements: *mut UINT32,
        numModeInfoArrayElements: *mut UINT32,
    ) -> i32;
    fn QueryDisplayConfig(
        flags: DWORD,
        numPathArrayElements: *mut UINT32,
        pathArray: *mut DISPLAYCONFIG_PATH_INFO,
        numModeInfoArrayElements: *mut UINT32,
        modeInfoArray: *mut DISPLAYCONFIG_MODE_INFO,
        currentTopologyId: *mut DWORD,
    ) -> i32;
    fn SetDisplayConfig(
        numPathArrayElements: UINT32,
        pathArray: *const DISPLAYCONFIG_PATH_INFO,
        numModeInfoArrayElements: UINT32,
        modeInfoArray: *const DISPLAYCONFIG_MODE_INFO,
        flags: DWORD,
    ) -> i32;
    fn DisplayConfigGetDeviceInfo(requestPacket: *mut DISPLAYCONFIG_DEVICE_INFO_HEADER) -> i32;
}

pub(super) const PRIVACY_MODE_IMPL: &str = super::PRIVACY_MODE_IMPL_WIN_VIRTUAL_DISPLAY;

const CONFIG_KEY_REG_RECOVERY: &str = "reg_recovery";

struct Display {
    dm: DEVMODEW,
    name: [WCHAR; 32],
    primary: bool,
}

// A snapshot of the display configuration (CCD paths and modes) captured
// before the privacy mode topology is applied, used to restore it.
#[derive(Clone)]
struct CcdConfig {
    paths: Vec<DISPLAYCONFIG_PATH_INFO>,
    modes: Vec<DISPLAYCONFIG_MODE_INFO>,
}

pub struct PrivacyModeImpl {
    impl_key: String,
    conn_id: i32,
    displays: Vec<Display>,
    virtual_displays: Vec<Display>,
    virtual_displays_added: Vec<u32>,
    // DVForge: true when the topology change succeeded via SetDisplayConfig (CCD)
    // because the driver refuses ChangeDisplaySettingsEx (e.g. Intel laptop iGPU).
    use_ccd: bool,
    ccd_saved: Option<CcdConfig>,
    // DVForge: true when the physical detach itself was applied via CCD —
    // the legacy change_resolution (CDS_GLOBAL | CDS_RESET) must then be
    // skipped, because CDS_RESET re-applies the stored topology for ALL
    // devices and re-attaches the just-detached physical displays.
    ccd_disabled: bool,
}

struct TurnOnGuard<'a> {
    privacy_mode: &'a mut PrivacyModeImpl,
    succeeded: bool,
}

impl<'a> Deref for TurnOnGuard<'a> {
    type Target = PrivacyModeImpl;

    fn deref(&self) -> &Self::Target {
        self.privacy_mode
    }
}

impl<'a> DerefMut for TurnOnGuard<'a> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.privacy_mode
    }
}

impl<'a> Drop for TurnOnGuard<'a> {
    fn drop(&mut self) {
        if !self.succeeded {
            self.privacy_mode
                .turn_off_privacy(INVALID_PRIVACY_MODE_CONN_ID, None)
                .ok();
        }
    }
}

impl PrivacyModeImpl {
    pub fn new(impl_key: &str) -> Self {
        Self {
            impl_key: impl_key.to_owned(),
            conn_id: INVALID_PRIVACY_MODE_CONN_ID,
            displays: Vec::new(),
            virtual_displays: Vec::new(),
            virtual_displays_added: Vec::new(),
            use_ccd: false,
            ccd_saved: None,
            ccd_disabled: false,
        }
    }

    // mainly from https://github.com/rustdesk-org/rustdesk/blob/44c3a52ca8502cf53b58b59db130611778d34dbe/libs/scrap/src/dxgi/mod.rs#L365
    fn set_displays(&mut self) {
        self.displays.clear();
        self.virtual_displays.clear();

        let mut i: DWORD = 0;
        loop {
            #[allow(invalid_value)]
            let mut dd: DISPLAY_DEVICEW = unsafe { std::mem::MaybeUninit::uninit().assume_init() };
            dd.cb = std::mem::size_of::<DISPLAY_DEVICEW>() as _;
            let ok = unsafe { EnumDisplayDevicesW(std::ptr::null(), i, &mut dd as _, 0) };
            if ok == FALSE {
                break;
            }
            i += 1;
            if 0 == (dd.StateFlags & DISPLAY_DEVICE_ACTIVE)
                || (dd.StateFlags & DISPLAY_DEVICE_MIRRORING_DRIVER) > 0
            {
                continue;
            }
            #[allow(invalid_value)]
            let mut dm: DEVMODEW = unsafe { std::mem::MaybeUninit::uninit().assume_init() };
            dm.dmSize = std::mem::size_of::<DEVMODEW>() as _;
            dm.dmDriverExtra = 0;
            unsafe {
                if FALSE
                    == EnumDisplaySettingsExW(
                        dd.DeviceName.as_ptr(),
                        ENUM_CURRENT_SETTINGS,
                        &mut dm as _,
                        0,
                    )
                {
                    if FALSE
                        == EnumDisplaySettingsExW(
                            dd.DeviceName.as_ptr(),
                            ENUM_REGISTRY_SETTINGS,
                            &mut dm as _,
                            0,
                        )
                    {
                        continue;
                    }
                }
            }

            let primary = (dd.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE) > 0;
            let display = Display {
                dm,
                name: dd.DeviceName,
                primary,
            };

            let ds = virtual_display_manager::get_cur_device_string();
            if let Ok(s) = String::from_utf16(&dd.DeviceString) {
                if s.len() >= ds.len() && &s[..ds.len()] == ds {
                    self.virtual_displays.push(display);
                    continue;
                }
            }
            self.displays.push(display);
        }
    }

    fn restore_plug_out_monitor(&mut self) {
        let _ = virtual_display_manager::plug_out_monitor_indices(
            &self.virtual_displays_added,
            true,
            false,
        );
        self.virtual_displays_added.clear();
    }

    #[inline]
    fn change_display_settings_ex_err_msg(rc: i32) -> String {
        if rc != DISP_CHANGE_FAILED {
            format!("ret: {}", rc)
        } else {
            format!(
                "ret: {}, last error: {:?}",
                rc,
                std::io::Error::last_os_error()
            )
        }
    }

    // ---- DVForge: CCD (SetDisplayConfig) fallback ----
    // Some display drivers (Intel UHD on hybrid laptops for example) reject any
    // ChangeDisplaySettingsEx call that moves or detaches a display as soon as a
    // second display exists (ret: -1), while accepting resolution changes.
    // The modern CCD API (the one used by the Windows Settings panel) works on
    // these machines, so we fall back to it when the legacy calls fail.

    fn display_device_string(name: &str) -> Option<String> {
        unsafe {
            let mut i: DWORD = 0;
            loop {
                #[allow(invalid_value)]
                let mut dd: DISPLAY_DEVICEW = std::mem::MaybeUninit::uninit().assume_init();
                dd.cb = std::mem::size_of::<DISPLAY_DEVICEW>() as _;
                if FALSE == EnumDisplayDevicesW(std::ptr::null(), i, &mut dd as _, 0) {
                    break;
                }
                if let Ok(s) = String::from_utf16(&dd.DeviceName) {
                    if s.trim_end_matches('\0') == name {
                        return String::from_utf16(&dd.DeviceString).ok();
                    }
                }
                i += 1;
            }
        }
        None
    }

    fn ccd_is_virtual_name(name: &str) -> bool {
        let ds = virtual_display_manager::get_cur_device_string();
        match Self::display_device_string(name) {
            Some(s) => s.len() >= ds.len() && &s[..ds.len()] == ds,
            None => false,
        }
    }

    fn ccd_query_active() -> ResultType<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>)> {
        const ERROR_INSUFFICIENT_BUFFER: i32 = 122;
        unsafe {
            for _ in 0..3 {
                let mut num_paths: UINT32 = 0;
                let mut num_modes: UINT32 = 0;
                if 0 != GetDisplayConfigBufferSizes(
                    QDC_ONLY_ACTIVE_PATHS,
                    &mut num_paths,
                    &mut num_modes,
                ) {
                    bail!(
                        "Failed GetDisplayConfigBufferSizes, error: {}",
                        Error::last_os_error()
                    );
                }
                let mut paths: Vec<DISPLAYCONFIG_PATH_INFO> =
                    vec![std::mem::zeroed(); num_paths as usize];
                let mut modes: Vec<DISPLAYCONFIG_MODE_INFO> =
                    vec![std::mem::zeroed(); num_modes as usize];
                let mut np = num_paths;
                let mut nm = num_modes;
                let rc = QueryDisplayConfig(
                    QDC_ONLY_ACTIVE_PATHS,
                    &mut np,
                    paths.as_mut_ptr(),
                    &mut nm,
                    modes.as_mut_ptr(),
                    std::ptr::null_mut(),
                );
                if rc == 0 {
                    paths.truncate(np as usize);
                    modes.truncate(nm as usize);
                    return Ok((paths, modes));
                }
                if rc != ERROR_INSUFFICIENT_BUFFER {
                    bail!("Failed QueryDisplayConfig, ret: {}", rc);
                }
            }
        }
        bail!("Failed QueryDisplayConfig, insufficient buffer");
    }

    fn ccd_source_name(p: &DISPLAYCONFIG_PATH_INFO) -> Option<String> {
        unsafe {
            let mut sn: DISPLAYCONFIG_SOURCE_DEVICE_NAME = std::mem::zeroed();
            sn.header._type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            sn.header.size = std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as _;
            sn.header.adapterId = p.sourceInfo.adapterId;
            sn.header.id = p.sourceInfo.id;
            if 0 != DisplayConfigGetDeviceInfo(&mut sn.header) {
                return None;
            }
            String::from_utf16(&sn.viewGdiDeviceName)
                .ok()
                .map(|s| s.trim_end_matches('\0').to_owned())
        }
    }

    fn ccd_apply(
        paths: &[DISPLAYCONFIG_PATH_INFO],
        modes: &[DISPLAYCONFIG_MODE_INFO],
        allow_changes: bool,
    ) -> ResultType<()> {
        unsafe {
            let mut flags = SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_VALIDATE;
            if allow_changes {
                flags |= SDC_ALLOW_CHANGES;
            }
            let rc = SetDisplayConfig(
                paths.len() as UINT32,
                paths.as_ptr(),
                modes.len() as UINT32,
                modes.as_ptr(),
                flags,
            );
            if rc != 0 {
                bail!("Failed SetDisplayConfig(validate), ret: {}", rc);
            }
            let mut flags = SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_APPLY;
            if allow_changes {
                flags |= SDC_ALLOW_CHANGES;
            }
            let rc = SetDisplayConfig(
                paths.len() as UINT32,
                paths.as_ptr(),
                modes.len() as UINT32,
                modes.as_ptr(),
                flags,
            );
            if rc != 0 {
                bail!("Failed SetDisplayConfig(apply), ret: {}", rc);
            }
        }
        Ok(())
    }

    // DVForge: try the legacy ChangeDisplaySettingsEx flow first, and fall back
    // to the CCD (SetDisplayConfig) flow when the driver refuses the calls.
    fn set_primary_display(&mut self) -> ResultType<String> {
        match self.set_primary_display_cds() {
            Ok(name) => Ok(name),
            Err(err) => {
                log::warn!(
                    "set_primary_display via ChangeDisplaySettingsEx failed: {}, trying SetDisplayConfig (CCD) fallback",
                    err
                );
                let name = self.set_primary_display_ccd()?;
                self.use_ccd = true;
                Ok(name)
            }
        }
    }

    fn set_primary_display_ccd(&mut self) -> ResultType<String> {
        let display = &self.virtual_displays[0];
        let display_name = std::string::String::from_utf16(&display.name)?;
        let (paths, mut modes) = Self::ccd_query_active()?;
        // Save the current (pre-privacy-mode) topology for the restore.
        if self.ccd_saved.is_none() {
            self.ccd_saved = Some(CcdConfig {
                paths: paths.clone(),
                modes: modes.clone(),
            });
        }
        let name = display_name.trim_end_matches('\0');
        // Find the virtual display path.
        let virt_key: (LUID, UINT32) = {
            let mut found: Option<(LUID, UINT32)> = None;
            for p in paths.iter() {
                if let Some(n) = Self::ccd_source_name(p) {
                    if n.trim_end_matches('\0') == name {
                        found = Some((p.sourceInfo.adapterId, p.sourceInfo.id));
                        break;
                    }
                }
            }
            match found {
                Some(k) => k,
                None => bail!("No virtual display path found for CCD set-primary"),
            }
        };
        // The virtual display becomes the primary: origin (0, 0).
        let mut virt_pos: Option<POINTL> = None;
        for m in modes.iter_mut() {
            if m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
                && m.adapterId.LowPart == virt_key.0.LowPart
                && m.adapterId.HighPart == virt_key.0.HighPart
                && m.id == virt_key.1
            {
                unsafe {
                    let pos = m.u.sourceMode().position;
                    virt_pos = Some(pos);
                    m.u.sourceMode_mut().position.x = 0;
                    m.u.sourceMode_mut().position.y = 0;
                }
            }
        }
        let virt_pos = match virt_pos {
            Some(p) => p,
            None => bail!("No source mode for the virtual display (CCD set-primary)"),
        };
        // The other displays are positioned relative to the new primary origin.
        for m in modes.iter_mut() {
            if m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
                && !(m.adapterId.LowPart == virt_key.0.LowPart
                    && m.adapterId.HighPart == virt_key.0.HighPart
                    && m.id == virt_key.1)
            {
                unsafe {
                    m.u.sourceMode_mut().position.x -= virt_pos.x;
                    m.u.sourceMode_mut().position.y -= virt_pos.y;
                }
            }
        }
        Self::ccd_apply(&paths, &modes, true)?;
        log::info!("set_primary_display via SetDisplayConfig (CCD) OK");
        Ok(display_name)
    }

    fn set_primary_display_cds(&mut self) -> ResultType<String> {
        // Multiple virtual displays with different origins are tested.
        let display = &self.virtual_displays[0];
        let display_name = std::string::String::from_utf16(&display.name)?;

        #[allow(invalid_value)]
        let mut new_primary_dm: DEVMODEW = unsafe { std::mem::MaybeUninit::uninit().assume_init() };
        new_primary_dm.dmSize = std::mem::size_of::<DEVMODEW>() as _;
        new_primary_dm.dmDriverExtra = 0;
        unsafe {
            if FALSE
                == EnumDisplaySettingsW(
                    display.name.as_ptr(),
                    ENUM_CURRENT_SETTINGS,
                    &mut new_primary_dm,
                )
            {
                bail!(
                    "Failed EnumDisplaySettingsW, device name: {:?}, error: {}",
                    std::string::String::from_utf16(&display.name),
                    Error::last_os_error()
                );
            }

            // Windows 24H2 requires the virtual display to be set first.
            // No idea why, maybe the same issue: https://developercommunity.visualstudio.com/t/Windows-11-Enterprise-24H2-using-WinApi/10851936?sort=newest
            let flags = CDS_UPDATEREGISTRY | CDS_NORESET;
            let offx = new_primary_dm.u1.s2().dmPosition.x;
            let offy = new_primary_dm.u1.s2().dmPosition.y;
            new_primary_dm.u1.s2_mut().dmPosition.x = 0;
            new_primary_dm.u1.s2_mut().dmPosition.y = 0;
            new_primary_dm.dmFields |= DM_POSITION;
            let rc = ChangeDisplaySettingsExW(
                display.name.as_ptr(),
                &mut new_primary_dm,
                NULL as _,
                flags | CDS_SET_PRIMARY,
                NULL,
            );
            if rc != DISP_CHANGE_SUCCESSFUL {
                let err = Self::change_display_settings_ex_err_msg(rc);
                log::error!(
                    "Failed ChangeDisplaySettingsEx, the virtual display, {}",
                    &err
                );
                bail!("Failed ChangeDisplaySettingsEx, {}", err);
            }

            let mut i: DWORD = 0;
            loop {
                #[allow(invalid_value)]
                let mut dd: DISPLAY_DEVICEW = std::mem::MaybeUninit::uninit().assume_init();
                dd.cb = std::mem::size_of::<DISPLAY_DEVICEW>() as _;
                if FALSE
                    == EnumDisplayDevicesW(NULL as _, i, &mut dd, EDD_GET_DEVICE_INTERFACE_NAME)
                {
                    break;
                }
                i += 1;
                if (dd.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP) == 0 {
                    continue;
                }
                // Skip the virtual display.
                if dd.DeviceName == display.name {
                    continue;
                }

                #[allow(invalid_value)]
                let mut dm: DEVMODEW = std::mem::MaybeUninit::uninit().assume_init();
                dm.dmSize = std::mem::size_of::<DEVMODEW>() as _;
                dm.dmDriverExtra = 0;
                if FALSE
                    == EnumDisplaySettingsW(dd.DeviceName.as_ptr(), ENUM_CURRENT_SETTINGS, &mut dm)
                {
                    bail!(
                        "Failed EnumDisplaySettingsW, device name: {:?}, error: {}",
                        std::string::String::from_utf16(&dd.DeviceName),
                        Error::last_os_error()
                    );
                }

                dm.u1.s2_mut().dmPosition.x -= offx;
                dm.u1.s2_mut().dmPosition.y -= offy;
                dm.dmFields |= DM_POSITION;
                let rc = ChangeDisplaySettingsExW(
                    dd.DeviceName.as_ptr(),
                    &mut dm,
                    NULL as _,
                    flags,
                    NULL,
                );
                if rc != DISP_CHANGE_SUCCESSFUL {
                    let err = Self::change_display_settings_ex_err_msg(rc);
                    log::error!(
                        "Failed ChangeDisplaySettingsEx, device name: {:?}, flags: {}, {}",
                        std::string::String::from_utf16(&dd.DeviceName),
                        flags,
                        &err
                    );
                    bail!("Failed ChangeDisplaySettingsEx, {}", err);
                }

                // If we want to set dpi, the following references may be helpful.
                // And setting dpi should be called after changing the display settings.
                // https://stackoverflow.com/questions/35233182/how-can-i-change-windows-10-display-scaling-programmatically-using-c-sharp
                // https://github.com/lihas/windows-DPI-scaling-sample/blob/master/DPIHelper/DpiHelper.cpp
                //
                // But the official API does not provide a way to get/set dpi.
                // https://learn.microsoft.com/en-us/windows/win32/api/wingdi/ne-wingdi-displayconfig_device_info_type
                // https://github.com/lihas/windows-DPI-scaling-sample/blob/738ac18b7a7ce2d8fdc157eb825de9cb5eee0448/DPIHelper/DpiHelper.h#L37
            }
        }

        Ok(display_name)
    }

    // NOTE: We can't detect if the other virtual displays are physical displays or not.
    // We can only use `DeviceString` == `virtual_display_manager::get_cur_device_string()` to detect if the display is a virtual display.
    // The other virtual displays can't be restored after exiting the privacy mode on Windows 24H2.
    // DVForge: try the legacy flow first, and fall back to the CCD (SetDisplayConfig)
    // flow when the driver refuses the calls.
    fn disable_physical_displays(&mut self) -> ResultType<()> {
        match self.disable_physical_displays_cds() {
            Ok(()) => Ok(()),
            Err(err) => {
                log::warn!(
                    "disable_physical_displays via ChangeDisplaySettingsEx failed: {}, trying SetDisplayConfig (CCD) fallback",
                    err
                );
                self.disable_physical_displays_ccd()
            }
        }
    }

    // DVForge: set every active source mode to 1920x1080. Called right after
    // disable_physical_displays_ccd, when the topology only contains virtual
    // displays, so this cannot touch the physical displays.
    fn set_virtual_resolution_ccd() -> ResultType<()> {
        let (paths, mut modes) = Self::ccd_query_active()?;
        if paths.is_empty() {
            bail!("No active display path for CCD resolution change");
        }
        for m in modes.iter_mut() {
            if m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
                // Safety: modes is a local Vec built from the QueryDisplayConfig
                // snapshot; the union variant is guaranteed by infoType.
                let sm = unsafe { m.u.sourceMode_mut() };
                sm.width = 1920;
                sm.height = 1080;
                sm.pixelFormat = DISPLAYCONFIG_PIXELFORMAT_32BPP;
            }
        }
        match Self::ccd_apply(&paths, &modes, false) {
            Ok(()) => {
                log::info!("virtual display resolution via SetDisplayConfig (CCD) OK");
                Ok(())
            }
            Err(e) => {
                log::warn!(
                    "CCD resolution change strict failed: {}, retrying with allow changes",
                    e
                );
                Self::ccd_apply(&paths, &modes, true)
            }
        }
    }

    // Detach the physical displays by supplying only the virtual display paths:
    // the physical paths are removed from the topology.
    fn disable_physical_displays_ccd(&mut self) -> ResultType<()> {
        let (paths, modes) = Self::ccd_query_active()?;
        // Save the current topology (the physical displays are still active here)
        // for the restore, unless an earlier step already saved it.
        if self.ccd_saved.is_none() {
            self.ccd_saved = Some(CcdConfig {
                paths: paths.clone(),
                modes: modes.clone(),
            });
        }
        let mut virt_paths: Vec<DISPLAYCONFIG_PATH_INFO> = Vec::new();
        let mut virt_modes: Vec<DISPLAYCONFIG_MODE_INFO> = Vec::new();
        for p in paths.iter() {
            if let Some(n) = Self::ccd_source_name(p) {
                if Self::ccd_is_virtual_name(n.trim_end_matches('\0')) {
                    virt_paths.push(*p);
                }
            }
        }
        if virt_paths.is_empty() {
            bail!("No virtual display path found for CCD disable");
        }
        for m in modes.iter() {
            if m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
                for p in virt_paths.iter() {
                    if m.adapterId.LowPart == p.sourceInfo.adapterId.LowPart
                        && m.adapterId.HighPart == p.sourceInfo.adapterId.HighPart
                        && m.id == p.sourceInfo.id
                    {
                        virt_modes.push(*m);
                        break;
                    }
                }
            }
        }
        if virt_modes.is_empty() {
            bail!("No virtual display source mode found for CCD disable");
        }
        let mut new_paths = virt_paths;
        for p in new_paths.iter_mut() {
            p.sourceInfo.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
            p.targetInfo.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
        }
        // The legacy change_resolution must NOT run afterwards: its
        // CDS_RESET flag re-applies the stored topology for every device
        // and re-attaches the physical displays we are detaching here.
        // The resolution is set in a dedicated CCD step after this call.
        Self::ccd_apply(&new_paths, &virt_modes, false)?;
        self.use_ccd = true;
        self.ccd_disabled = true;
        log::info!("disable_physical_displays via SetDisplayConfig (CCD) OK");
        Ok(())
    }

    fn disable_physical_displays_cds(&self) -> ResultType<()> {
        for display in &self.displays {
            let mut dm = display.dm.clone();
            unsafe {
                dm.u1.s2_mut().dmPosition.x = 10000;
                dm.u1.s2_mut().dmPosition.y = 10000;
                dm.dmPelsHeight = 0;
                dm.dmPelsWidth = 0;
                let flags = CDS_UPDATEREGISTRY | CDS_NORESET;
                let rc = ChangeDisplaySettingsExW(
                    display.name.as_ptr(),
                    &mut dm,
                    NULL as _,
                    flags,
                    NULL as _,
                );
                if rc != DISP_CHANGE_SUCCESSFUL {
                    let err = Self::change_display_settings_ex_err_msg(rc);
                    log::error!(
                        "Failed ChangeDisplaySettingsEx, device name: {:?}, flags: {}, {}",
                        std::string::String::from_utf16(&display.name),
                        flags,
                        &err
                    );
                    bail!("Failed ChangeDisplaySettingsEx, {}", err);
                }
            }
        }
        Ok(())
    }

    #[inline]
    fn default_display_modes() -> Vec<MonitorMode> {
        vec![MonitorMode {
            width: 1920,
            height: 1080,
            sync: 60,
        }]
    }

    // This function will wait at most 6 seconds for the virtual displays to be ready.
    // It's ok to wait, because:
    // 1. A new thread is created to handle the async privacy mode.
    // 2. The user is usually not in a hurry to turn on the privacy mode.
    pub fn ensure_virtual_display(&mut self, is_async_mode: bool) -> ResultType<()> {
        if self.virtual_displays.is_empty() {
            let displays =
                virtual_display_manager::plug_in_peer_request(vec![Self::default_display_modes()])?;
            if is_async_mode {
                thread::sleep(Duration::from_secs(1));
            }
            self.set_displays();
            // DVForge: on some machines the physical display transiently
            // disappears from the active enumeration while the virtual display
            // is being plugged in (driver/topology churn — seen on a GPU with
            // an attached but unused TV output). Re-check before giving up,
            // otherwise the privacy mode is refused on machines that do have
            // a physical display.
            if self.displays.is_empty() {
                for _ in 0..3 {
                    thread::sleep(Duration::from_millis(400));
                    self.set_displays();
                    if !self.displays.is_empty() {
                        break;
                    }
                }
            }
            // No physical displays, no need to use the privacy mode.
            if self.displays.is_empty() {
                // DVForge: force the plug-out. The plain plug-out is refused
                // by the "only virtual display" protection when the display
                // we just added is the only active one, which surfaces a
                // confusing error instead of the no-physical-displays tip.
                // Forcing here is safe: we just plugged these displays in
                // ourselves and there is nothing else to disturb.
                let _ = virtual_display_manager::plug_out_monitor_indices(&displays, true, false);
                bail!(NO_PHYSICAL_DISPLAYS);
            }

            if is_async_mode {
                let now = std::time::Instant::now();
                while self.virtual_displays.is_empty()
                    && now.elapsed() < Duration::from_millis(5000)
                {
                    thread::sleep(Duration::from_millis(500));
                    self.set_displays();
                }
            }

            self.virtual_displays_added.extend(displays);
        }

        Ok(())
    }

    #[inline]
    fn commit_change_display(flags: DWORD) -> ResultType<()> {
        unsafe {
            // use winapi::{
            //     shared::windef::HDESK,
            //     um::{
            //         processthreadsapi::GetCurrentThreadId,
            //         winnt::MAXIMUM_ALLOWED,
            //         winuser::{CloseDesktop, GetThreadDesktop, OpenInputDesktop, SetThreadDesktop},
            //     },
            // };
            // let mut desk_input: HDESK = NULL as _;
            // let desk_current: HDESK = GetThreadDesktop(GetCurrentThreadId());
            // if !desk_current.is_null() {
            //     desk_input = OpenInputDesktop(0, FALSE, MAXIMUM_ALLOWED);
            //     if desk_input.is_null() {
            //         SetThreadDesktop(desk_input);
            //     }
            // }

            let rc = ChangeDisplaySettingsExW(NULL as _, NULL as _, NULL as _, flags, NULL as _);
            if rc != DISP_CHANGE_SUCCESSFUL {
                let err = Self::change_display_settings_ex_err_msg(rc);
                bail!("Failed ChangeDisplaySettingsEx, {}", err);
            }

            // if !desk_current.is_null() {
            //     SetThreadDesktop(desk_current);
            // }
            // if !desk_input.is_null() {
            //     CloseDesktop(desk_input);
            // }
        }
        Ok(())
    }

    fn restore(&mut self) {
        // DVForge: when the topology change was applied via SetDisplayConfig (CCD),
        // restore the saved pre-privacy-mode topology the same way.
        let use_ccd = self.use_ccd;
        let ccd_saved = self.ccd_saved.take();
        self.use_ccd = false;
        self.ccd_disabled = false;
        let mut restored = false;
        if use_ccd {
            if let Some(cfg) = ccd_saved {
                match Self::ccd_apply(&cfg.paths, &cfg.modes, true) {
                    Ok(()) => {
                        log::info!("restore displays via SetDisplayConfig (CCD) OK");
                        restored = true;
                    }
                    Err(e) => log::error!("Failed restore via SetDisplayConfig (CCD): {}", e),
                }
            }
        }
        if !restored {
            Self::restore_displays(&self.displays);
            Self::restore_displays(&self.virtual_displays);
            allow_err!(Self::commit_change_display(0));
        }
        self.displays.clear();
        self.virtual_displays.clear();
        let is_virtual_display_added = self.virtual_displays_added.len() > 0;
        if is_virtual_display_added {
            self.restore_plug_out_monitor();
        } else {
            // https://github.com/rustdesk/rustdesk/pull/12114#issuecomment-2983054370
            // No virtual displays added, we need to change the display combination to force the display settings to be reloaded.
            // This function changes the user behavior of the virtual displays.
            // But it makes the privacy mode more stable.
            // No need to restore the virtual displays. It's easy to notice that the virtual displays are plugged out.
            let _ = virtual_display_manager::plug_out_monitor(-1, true, false);

            // We can't replug the virtual dislays here.
            // TODO: plug out + plug in the virtual displays (`IDD_IMPL_AMYUNI`) in a short time makes the server side crash.
        }
    }

    fn restore_displays(displays: &[Display]) {
        for display in displays {
            unsafe {
                let mut dm = display.dm.clone();
                let flags = if display.primary {
                    CDS_NORESET | CDS_UPDATEREGISTRY | CDS_SET_PRIMARY
                } else {
                    CDS_NORESET | CDS_UPDATEREGISTRY
                };
                ChangeDisplaySettingsExW(
                    display.name.as_ptr(),
                    &mut dm,
                    std::ptr::null_mut(),
                    flags,
                    std::ptr::null_mut(),
                );
            }
        }
    }
}

impl PrivacyMode for PrivacyModeImpl {
    fn is_async_privacy_mode(&self) -> bool {
        virtual_display_manager::is_amyuni_idd()
    }

    fn init(&self) -> ResultType<()> {
        Ok(())
    }

    fn clear(&mut self) {
        allow_err!(self.turn_off_privacy(self.conn_id, None));
    }

    fn turn_on_privacy(&mut self, conn_id: i32) -> ResultType<bool> {
        if !virtual_display_manager::is_virtual_display_supported() {
            bail!("idd_not_support_under_win10_2004_tip");
        }

        if self.check_on_conn_id(conn_id)? {
            log::debug!("Privacy mode of conn {} is already on", conn_id);
            return Ok(true);
        }
        self.set_displays();
        if self.displays.is_empty() {
            log::debug!("{}", NO_PHYSICAL_DISPLAYS);
            bail!(NO_PHYSICAL_DISPLAYS);
        }

        let is_async_mode = self.is_async_privacy_mode();
        let mut guard = TurnOnGuard {
            privacy_mode: self,
            succeeded: false,
        };

        guard.ensure_virtual_display(is_async_mode)?;
        if guard.virtual_displays.is_empty() {
            log::debug!("No virtual displays");
            bail!("No virtual displays.");
        }

        let reg_connectivity_1 = reg_display_settings::read_reg_connectivity()?;
        let primary_display_name = guard.set_primary_display()?;
        guard.disable_physical_displays()?;
        // DVForge: when the topology change was applied via SetDisplayConfig (CCD),
        // the legacy commit would only re-apply stale registry values.
        if !guard.use_ccd {
            Self::commit_change_display(CDS_RESET)?;
        }
        // Explicitly set the resolution(virtual display) to 1920x1080.
        // DVForge: skip the legacy call when the detach itself was applied via
        // CCD — the resolution is already set there, and this call's
        // CDS_RESET/CDS_GLOBAL flags would re-attach the physical displays.
        if !guard.ccd_disabled {
            allow_err!(crate::platform::change_resolution(
                &primary_display_name,
                1920,
                1080
            ));
        } else {
            // DVForge: apply the resolution in a dedicated CCD call. Supplying
            // it in the same apply as the detach is silently clamped to the
            // current target mode by the driver (e.g. 1024x768). The topology
            // now contains only virtual displays, so this call cannot
            // re-attach anything.
            if let Err(e) = Self::set_virtual_resolution_ccd() {
                log::warn!("Failed to set virtual display resolution via CCD: {}", e);
            }
        }
        let reg_connectivity_2 = reg_display_settings::read_reg_connectivity()?;

        if let Some(reg_recovery) =
            reg_display_settings::diff_recent_connectivity(reg_connectivity_1, reg_connectivity_2)
        {
            Config::set_option(
                CONFIG_KEY_REG_RECOVERY.to_owned(),
                serde_json::to_string(&reg_recovery)?,
            );
        } else {
            reset_config_reg_connectivity();
        };

        // OpenInputDesktop and block the others' input ?
        guard.conn_id = conn_id;
        guard.succeeded = true;

        allow_err!(super::win_input::hook());

        Ok(true)
    }

    fn turn_off_privacy(
        &mut self,
        conn_id: i32,
        state: Option<PrivacyModeState>,
    ) -> ResultType<()> {
        self.check_off_conn_id(conn_id)?;
        super::win_input::unhook()?;
        let _tmp_ignore_changed_holder = crate::display_service::temp_ignore_displays_changed();
        self.restore();
        // We need to force restore the registry connectivity.
        // This is because the registry connection may be changed by `self.restore()`, but will not be fully restored.
        restore_reg_connectivity(false, true);

        if self.conn_id != INVALID_PRIVACY_MODE_CONN_ID {
            if let Some(state) = state {
                allow_err!(super::set_privacy_mode_state(
                    conn_id,
                    state,
                    PRIVACY_MODE_IMPL.to_string(),
                    1_000
                ));
            }
            self.conn_id = INVALID_PRIVACY_MODE_CONN_ID.to_owned();
        }

        Ok(())
    }

    #[inline]
    fn pre_conn_id(&self) -> i32 {
        self.conn_id
    }

    #[inline]
    fn get_impl_key(&self) -> &str {
        &self.impl_key
    }
}

impl Drop for PrivacyModeImpl {
    fn drop(&mut self) {
        if self.conn_id != INVALID_PRIVACY_MODE_CONN_ID {
            allow_err!(self.turn_off_privacy(self.conn_id, None));
        }
    }
}

#[inline]
fn reset_config_reg_connectivity() {
    Config::set_option(CONFIG_KEY_REG_RECOVERY.to_owned(), "".to_owned());
}

pub fn restore_reg_connectivity(plug_out_monitors: bool, force: bool) {
    let config_recovery_value = Config::get_option(CONFIG_KEY_REG_RECOVERY);
    if config_recovery_value.is_empty() {
        return;
    }
    if plug_out_monitors {
        let _ = virtual_display_manager::plug_out_monitor(-1, true, false);
    }
    if let Ok(reg_recovery) =
        serde_json::from_str::<reg_display_settings::RegRecovery>(&config_recovery_value)
    {
        if let Err(e) = reg_display_settings::restore_reg_connectivity(reg_recovery, force) {
            log::error!("Failed restore_reg_connectivity, error: {}", e);
        }
    }
    reset_config_reg_connectivity();
}
