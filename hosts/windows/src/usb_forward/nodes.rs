// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The device nodes Windows made of a forwarded device, read with the
//! configuration manager: the device on usbip-win2's hub port, and every
//! node below it. What they prove is the shared
//! `arcen_usb_bridge::windows_usbip::prove_nodes`.

use arcen_usb_bridge::windows_usbip::PnpNode;

/// Most nodes read under one device: a HID device has a handful.
pub(crate) const MAX_NODES: usize = arcen_usb_bridge::windows_usbip::MAX_PNP_NODES;

/// The nodes under the device usbip-win2 put on hub `port`: the device
/// first, then its descendants. Empty while Windows has not listed it.
///
/// # Errors
///
/// The configuration manager could not be read. A device with more than
/// [`MAX_NODES`] nodes comes back with one more, which the shared
/// `refuse_nodes` refuses.
#[cfg(windows)]
pub(crate) fn collect(port: u16) -> Result<Vec<PnpNode>, String> {
    sys::collect(port)
}

#[cfg(not(windows))]
pub(crate) fn collect(_port: u16) -> Result<Vec<PnpNode>, String> {
    Err("device nodes are read on Windows only".to_owned())
}

/// Every node under usbip-win2's controllers, with the hub port and
/// location of each device on a root hub: what a lab run reads to check
/// how hub ports map to devices.
#[cfg(windows)]
pub(crate) fn describe_controllers() -> Vec<String> {
    sys::describe_controllers()
}

#[cfg(windows)]
mod sys {
    use super::{PnpNode, MAX_NODES};
    use windows::core::PCWSTR;
    use windows::Win32::Devices::DeviceAndDriverInstallation::{
        CM_Get_Child, CM_Get_DevNode_PropertyW, CM_Get_DevNode_Status, CM_Get_Device_IDW,
        CM_Get_Device_ID_ListW, CM_Get_Device_ID_List_SizeW, CM_Get_Sibling, CM_Locate_DevNodeW,
        CM_DEVNODE_STATUS_FLAGS, CM_GETIDLIST_FILTER_PRESENT, CM_GETIDLIST_FILTER_SERVICE,
        CM_LOCATE_DEVNODE_NORMAL, CM_PROB, CR_SUCCESS, DN_HAS_PROBLEM, DN_STARTED,
    };
    use windows::Win32::Devices::Properties::{
        DEVPKEY_Device_Address, DEVPKEY_Device_Class, DEVPKEY_Device_DriverInfPath,
        DEVPKEY_Device_HardwareIds, DEVPKEY_Device_LocationInfo, DEVPKEY_Device_LowerFilters,
        DEVPKEY_Device_Service, DEVPKEY_Device_UpperFilters, DEVPROPKEY, DEVPROPTYPE,
    };

    const CONTROLLER_SERVICE: &str = "usbip2_ude";

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(Some(0)).collect()
    }

    /// The instance ids of usbip-win2's present controllers.
    fn controllers() -> Result<Vec<String>, String> {
        let filter = wide(CONTROLLER_SERVICE);
        let flags = CM_GETIDLIST_FILTER_SERVICE | CM_GETIDLIST_FILTER_PRESENT;
        let mut length = 0_u32;
        // SAFETY: the filter is NUL terminated; `length` receives the size.
        let status =
            unsafe { CM_Get_Device_ID_List_SizeW(&mut length, PCWSTR(filter.as_ptr()), flags) };
        if status != CR_SUCCESS {
            return Err(format!("CM_Get_Device_ID_List_SizeW: {}", status.0));
        }
        let mut buffer = vec![0_u16; length.max(2) as usize];
        // SAFETY: the buffer holds `length` UTF-16 units.
        let status = unsafe { CM_Get_Device_ID_ListW(PCWSTR(filter.as_ptr()), &mut buffer, flags) };
        if status != CR_SUCCESS {
            return Err(format!("CM_Get_Device_ID_ListW: {}", status.0));
        }
        Ok(buffer
            .split(|unit| *unit == 0)
            .filter(|id| !id.is_empty())
            .map(String::from_utf16_lossy)
            .collect())
    }

    fn locate(instance_id: &str) -> Option<u32> {
        let id = wide(instance_id);
        let mut node = 0_u32;
        // SAFETY: the id is NUL terminated; `node` receives the devnode.
        let status =
            unsafe { CM_Locate_DevNodeW(&mut node, PCWSTR(id.as_ptr()), CM_LOCATE_DEVNODE_NORMAL) };
        (status == CR_SUCCESS).then_some(node)
    }

    fn children(node: u32) -> Vec<u32> {
        let mut found = Vec::new();
        let mut child = 0_u32;
        // SAFETY: plain configuration-manager walks of the device tree.
        if unsafe { CM_Get_Child(&mut child, node, 0) } != CR_SUCCESS {
            return found;
        }
        found.push(child);
        // One more than the bound, so an excess is seen and refused.
        while found.len() <= MAX_NODES {
            let mut sibling = 0_u32;
            // SAFETY: as above.
            if unsafe { CM_Get_Sibling(&mut sibling, child, 0) } != CR_SUCCESS {
                break;
            }
            found.push(sibling);
            child = sibling;
        }
        found
    }

    fn property(node: u32, key: &DEVPROPKEY) -> Option<(DEVPROPTYPE, Vec<u8>)> {
        let mut kind = DEVPROPTYPE::default();
        let mut size = 0_u32;
        // SAFETY: a size query with no buffer.
        unsafe { CM_Get_DevNode_PropertyW(node, key, &mut kind, None, &mut size, 0) };
        if size == 0 || size > 64 * 1024 {
            return None;
        }
        let mut buffer = vec![0_u8; size as usize];
        // SAFETY: the buffer holds `size` bytes.
        let status = unsafe {
            CM_Get_DevNode_PropertyW(
                node,
                key,
                &mut kind,
                Some(buffer.as_mut_ptr()),
                &mut size,
                0,
            )
        };
        (status == CR_SUCCESS).then(|| {
            buffer.truncate(size as usize);
            (kind, buffer)
        })
    }

    fn strings(node: u32, key: &DEVPROPKEY) -> Vec<String> {
        let Some((_, bytes)) = property(node, key) else {
            return Vec::new();
        };
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        units
            .split(|unit| *unit == 0)
            .filter(|text| !text.is_empty())
            .map(String::from_utf16_lossy)
            .collect()
    }

    fn string(node: u32, key: &DEVPROPKEY) -> Option<String> {
        strings(node, key).into_iter().next()
    }

    fn number(node: u32, key: &DEVPROPKEY) -> Option<u32> {
        let (_, bytes) = property(node, key)?;
        Some(u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?))
    }

    fn instance_id(node: u32) -> String {
        let mut buffer = [0_u16; 512];
        // SAFETY: the buffer holds 512 UTF-16 units; the id is at most 200.
        if unsafe { CM_Get_Device_IDW(node, &mut buffer, 0) } != CR_SUCCESS {
            return String::new();
        }
        let end = buffer.iter().position(|unit| *unit == 0).unwrap_or(0);
        String::from_utf16_lossy(&buffer[..end])
    }

    fn facts(node: u32) -> PnpNode {
        let mut status = CM_DEVNODE_STATUS_FLAGS::default();
        let mut problem = CM_PROB::default();
        // SAFETY: both out-parameters are valid.
        let read = unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, node, 0) };
        let (started, problem) = if read == CR_SUCCESS {
            (
                status.0 & DN_STARTED.0 != 0,
                (status.0 & DN_HAS_PROBLEM.0 != 0).then_some(problem.0),
            )
        } else {
            (false, None)
        };
        PnpNode {
            instance_id: instance_id(node),
            class: string(node, &DEVPKEY_Device_Class),
            service: string(node, &DEVPKEY_Device_Service),
            inf: string(node, &DEVPKEY_Device_DriverInfPath),
            hardware_ids: strings(node, &DEVPKEY_Device_HardwareIds),
            upper_filters: strings(node, &DEVPKEY_Device_UpperFilters),
            lower_filters: strings(node, &DEVPKEY_Device_LowerFilters),
            started,
            problem,
        }
    }

    /// A device on a root hub: its node, address and location.
    type HubDevice = (u32, Option<u32>, Option<String>);

    /// The devices on each controller's root hub, with their hub port.
    fn hub_devices() -> Result<Vec<HubDevice>, String> {
        let mut devices = Vec::new();
        for controller in controllers()? {
            let Some(node) = locate(&controller) else {
                continue;
            };
            for hub in children(node) {
                for device in children(hub) {
                    devices.push((
                        device,
                        number(device, &DEVPKEY_Device_Address),
                        string(device, &DEVPKEY_Device_LocationInfo),
                    ));
                }
            }
        }
        Ok(devices)
    }

    /// The hub port a location such as `Port_#0001.Hub_#0002` names.
    fn location_port(location: &str) -> Option<u32> {
        location
            .strip_prefix("Port_#")?
            .split('.')
            .next()?
            .parse()
            .ok()
    }

    pub(super) fn collect(port: u16) -> Result<Vec<PnpNode>, String> {
        let wanted = u32::from(port);
        let Some(device) = hub_devices()?
            .into_iter()
            .find(|(_, address, location)| {
                *address == Some(wanted)
                    || location.as_deref().and_then(location_port) == Some(wanted)
            })
            .map(|(device, ..)| device)
        else {
            return Ok(Vec::new());
        };
        let mut nodes = vec![facts(device)];
        let mut pending = children(device);
        while let Some(node) = pending.pop() {
            if nodes.len() > MAX_NODES {
                // One more than the bound: the shared refusal refuses it.
                break;
            }
            nodes.push(facts(node));
            pending.extend(children(node));
        }
        Ok(nodes)
    }

    pub(super) fn controller_security() -> Result<Vec<super::ControllerSecurity>, String> {
        controllers()?
            .into_iter()
            .map(|id| {
                super::setupapi::read(&id).map(|stored| super::ControllerSecurity {
                    live: live_dacl(&id),
                    id,
                    stored,
                })
            })
            .collect()
    }

    /// The DACL the controller's device object has now, in SDDL: what
    /// Windows checks when `usbip.exe` opens it (the stored descriptor
    /// applies only once the device restarts).
    fn live_dacl(instance_id: &str) -> Result<String, String> {
        use windows::core::PWSTR;
        use windows::Win32::Devices::Properties::DEVPKEY_Device_PDOName;
        use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL};
        use windows::Win32::Security::Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
            SE_FILE_OBJECT,
        };
        use windows::Win32::Security::{DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};
        use windows::Win32::Storage::FileSystem::{
            CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
            OPEN_EXISTING, READ_CONTROL,
        };
        let node = locate(instance_id).ok_or_else(|| format!("{instance_id} is not present"))?;
        let pdo = string(node, &DEVPKEY_Device_PDOName)
            .ok_or_else(|| format!("{instance_id} has no device object name"))?;
        let path = wide(&format!(r"\\?\GLOBALROOT{pdo}"));
        // SAFETY: the path is NUL terminated; the handle is closed below.
        let handle = unsafe {
            CreateFileW(
                PCWSTR(path.as_ptr()),
                READ_CONTROL.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                HANDLE::default(),
            )
        }
        .map_err(|error| format!("open {pdo}: {error}"))?;
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: a live handle; the descriptor is freed with LocalFree.
        let status = unsafe {
            GetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                None,
                None,
                None,
                None,
                Some(&mut descriptor),
            )
        };
        // SAFETY: the handle came from CreateFileW.
        let _ = unsafe { CloseHandle(handle) };
        if status.is_err() {
            return Err(format!("read the security of {pdo}: {}", status.0));
        }
        let mut text = PWSTR::null();
        // SAFETY: a descriptor GetSecurityInfo returned; `text` is freed below.
        let converted = unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                descriptor,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut text,
                None,
            )
        };
        // SAFETY: on success `text` is a NUL-terminated string from the call.
        let result = converted
            .map_err(|error| format!("describe the security of {pdo}: {error}"))
            .and_then(|()| unsafe { text.to_string() }.map_err(|error| error.to_string()));
        // SAFETY: both were allocated by the calls above with LocalAlloc.
        unsafe {
            if !text.is_null() {
                let _ = LocalFree(HLOCAL(text.0.cast()));
            }
            let _ = LocalFree(HLOCAL(descriptor.0));
        }
        result
    }

    pub(super) fn protect_controller(instance_id: &str) -> Result<(), String> {
        super::setupapi::write(instance_id, super::CONTROLLER_SDDL)
    }

    pub(super) fn cycle_controller(instance_id: &str) -> Result<(), String> {
        use windows::Win32::Devices::DeviceAndDriverInstallation::{
            CM_Disable_DevNode, CM_Enable_DevNode, CM_DISABLE_UI_NOT_OK,
        };
        let node = locate(instance_id).ok_or_else(|| format!("{instance_id} is not present"))?;
        // SAFETY: a located devnode; a polite, transient disable (vetoed
        // while something holds the device).
        let status = unsafe { CM_Disable_DevNode(node, CM_DISABLE_UI_NOT_OK) };
        if status != CR_SUCCESS {
            return Err(format!("CM_Disable_DevNode({instance_id}): {}", status.0));
        }
        // SAFETY: as above.
        let status = unsafe { CM_Enable_DevNode(node, 0) };
        if status != CR_SUCCESS {
            return Err(format!("CM_Enable_DevNode({instance_id}): {}", status.0));
        }
        Ok(())
    }

    pub(super) fn describe_controllers() -> Vec<String> {
        match hub_devices() {
            Ok(devices) => devices
                .into_iter()
                .map(|(device, address, location)| {
                    format!(
                        "{} address={address:?} location={location:?}",
                        instance_id(device)
                    )
                })
                .collect(),
            Err(error) => vec![error],
        }
    }
}

/// Only SYSTEM and the Administrators group may open usbip-win2's
/// controller (the Pier installer sets it; upstream leaves it open to
/// every local account).
pub(crate) const CONTROLLER_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)";

/// A present usbip-win2 controller's security.
#[derive(Debug, Clone)]
pub(crate) struct ControllerSecurity {
    pub id: String,
    /// The descriptor stored for the device (applies at its next start).
    #[allow(
        dead_code,
        reason = "logged by the lab harness and kept for diagnostics"
    )]
    pub stored: String,
    /// The DACL its device object has now, in SDDL, or why it is unreadable.
    pub live: Result<String, String>,
}

/// Each present usbip-win2 controller and its security, stored and live.
///
/// # Errors
///
/// The configuration manager or SetupAPI could not be read.
#[cfg(windows)]
pub(crate) fn controller_security() -> Result<Vec<ControllerSecurity>, String> {
    sys::controller_security()
}

#[cfg(not(windows))]
pub(crate) fn controller_security() -> Result<Vec<ControllerSecurity>, String> {
    Err("device nodes are read on Windows only".to_owned())
}

/// Gives `instance_id` [`CONTROLLER_SDDL`] (it applies once the controller
/// restarts).
///
/// # Errors
///
/// SetupAPI refused it.
#[cfg(windows)]
pub(crate) fn protect_controller(instance_id: &str) -> Result<(), String> {
    sys::protect_controller(instance_id)
}

/// Disables and enables `instance_id` politely, so a stored descriptor
/// applies when `pnputil /restart-device` is refused until a reboot.
///
/// # Errors
///
/// Something holds the device (the disable is vetoed), or it is gone.
#[cfg(windows)]
pub(crate) fn cycle_controller(instance_id: &str) -> Result<(), String> {
    sys::cycle_controller(instance_id)
}

#[cfg(windows)]
mod setupapi {
    use windows::core::PCWSTR;
    use windows::Win32::Devices::DeviceAndDriverInstallation::{
        SetupDiCreateDeviceInfoList, SetupDiDestroyDeviceInfoList,
        SetupDiGetDeviceRegistryPropertyW, SetupDiOpenDeviceInfoW,
        SetupDiSetDeviceRegistryPropertyW, SETUP_DI_REGISTRY_PROPERTY, SPDRP_SECURITY_SDS,
        SP_DEVINFO_DATA,
    };
    use windows::Win32::Foundation::HWND;

    fn with<T>(
        instance_id: &str,
        body: impl FnOnce(
            windows::Win32::Devices::DeviceAndDriverInstallation::HDEVINFO,
            &mut SP_DEVINFO_DATA,
        ) -> Result<T, String>,
    ) -> Result<T, String> {
        let id: Vec<u16> = instance_id.encode_utf16().chain(Some(0)).collect();
        // SAFETY: an empty set with no class; destroyed below.
        let set = unsafe { SetupDiCreateDeviceInfoList(None, HWND::default()) }
            .map_err(|error| format!("SetupDiCreateDeviceInfoList: {error}"))?;
        let mut data = SP_DEVINFO_DATA {
            cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        };
        // SAFETY: the id is NUL terminated and `data` is sized.
        let opened = unsafe {
            SetupDiOpenDeviceInfoW(
                set,
                PCWSTR(id.as_ptr()),
                HWND::default(),
                0,
                Some(&mut data),
            )
        }
        .map_err(|error| format!("SetupDiOpenDeviceInfoW({instance_id}): {error}"));
        let result = opened.and_then(|()| body(set, &mut data));
        // SAFETY: the set came from SetupDiCreateDeviceInfoList.
        let _ = unsafe { SetupDiDestroyDeviceInfoList(set) };
        result
    }

    pub(super) fn read(instance_id: &str) -> Result<String, String> {
        with(instance_id, |set, data| {
            let mut buffer = vec![0_u8; 4096];
            let mut required = 0_u32;
            // SAFETY: the buffer and `required` are valid for the call.
            let read = unsafe {
                SetupDiGetDeviceRegistryPropertyW(
                    set,
                    data,
                    SPDRP_SECURITY_SDS,
                    None,
                    Some(&mut buffer),
                    Some(&mut required),
                )
            };
            if read.is_err() {
                return Ok(String::new());
            }
            let units: Vec<u16> = buffer[..(required as usize).min(buffer.len())]
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .take_while(|unit| *unit != 0)
                .collect();
            Ok(String::from_utf16_lossy(&units))
        })
    }

    pub(super) fn write(instance_id: &str, sddl: &str) -> Result<(), String> {
        with(instance_id, |set, data| {
            let bytes: Vec<u8> = sddl
                .encode_utf16()
                .chain(Some(0))
                .flat_map(u16::to_le_bytes)
                .collect();
            // SAFETY: the value is a NUL-terminated UTF-16 string.
            unsafe {
                SetupDiSetDeviceRegistryPropertyW(
                    set,
                    data,
                    SETUP_DI_REGISTRY_PROPERTY(SPDRP_SECURITY_SDS.0),
                    Some(&bytes),
                )
            }
            .map_err(|error| format!("SetupDiSetDeviceRegistryPropertyW({instance_id}): {error}"))
        })
    }
}
