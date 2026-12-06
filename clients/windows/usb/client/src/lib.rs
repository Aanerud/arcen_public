// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The Windows Deck's side of the optional Arcen USB component (ADR 0024).
//!
//! The Deck stays unprivileged. It only:
//!
//! - **reports where the component stands** ([`component_state`]): the
//!   operating system, the `ArcenUsbComponent` service, and whether the
//!   attached tablet's model is prepared, resolved by the shared
//!   [`arcen_usb_bridge::NativeComponentFacts::resolve`] so both Decks rank
//!   problems and word them the same way;
//! - **runs the control's action** ([`run_action`]): add USB support to the
//!   installed Deck (its MSI feature `UsbComponent`),
//!   start the service, or run `arcen-usb-prepare.exe` with one
//!   administrator approval;
//! - **opens the verified pipe** ([`start_responder`]): the pipe must be
//!   served by the running `ArcenUsbComponent` service process, and the
//!   Deck opens it at identification level only, so the service can never
//!   act as the user. Everything after the open is the shared component
//!   client (`arcen_deck_core::runtime::usb_component`), the same code the
//!   macOS Deck uses with its helper.

#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

#[cfg(windows)]
mod traced;
#[cfg(windows)]
mod win;

use arcen_deck_core::runtime::usb::UsbTabletResponder;
use arcen_usb_bridge::NativeComponentFacts;
use arcen_usb_bridge::component_root::RootRefusal;
use arcen_usb_bridge::winusb_package::{TabletPreparation, is_device_instance_id};

pub use arcen_usb_bridge::component_ipc::CaptureRequest;
pub use arcen_usb_bridge::{
    DeckPlatform, NativeComponentAction, NativeUsbComponentState, NativeUsbSystem,
};

/// The platform whose wording the Windows Deck shows.
pub const PLATFORM: DeckPlatform = DeckPlatform::Windows;

/// How messages name the other end of the pipe.
pub const PEER: &str = "Arcen USB component";

/// Win32 exit codes that mean a system policy kept the service from
/// running: `ERROR_ACCESS_DISABLED_BY_POLICY` (1260) and
/// `ERROR_SYSTEM_INTEGRITY_POLICY_VIOLATION` (4551, App Control and Smart
/// App Control).
pub const POLICY_BLOCK_CODES: [u32; 2] = [1260, 4551];

/// What the service control manager reports about `ArcenUsbComponent`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ServiceFacts {
    /// The service is registered.
    pub installed: bool,
    /// It is running.
    pub running: bool,
    /// An administrator set it to Disabled.
    pub disabled: bool,
    /// Its last Win32 exit code (0 when none).
    pub exit_code: u32,
    /// The refusal a running service recorded because it does not trust its
    /// folder (`arcen_usb_bridge::component_root::REFUSAL_KEY`); 0 when none.
    pub refusal_code: u32,
}

/// The shared facts, from what the Windows adapter observed: `system` is
/// the shared verdict on this Windows
/// ([`arcen_usb_bridge::windows_native_usb`]).
#[must_use]
pub fn facts_from(
    system: NativeUsbSystem,
    service: ServiceFacts,
    tablet: &TabletPreparation,
) -> NativeComponentFacts {
    NativeComponentFacts {
        unsupported_os: system == NativeUsbSystem::Unsupported,
        os_not_qualified: system == NativeUsbSystem::NotQualified,
        blocked_by_policy: service.installed
            && !service.running
            && POLICY_BLOCK_CODES.contains(&service.exit_code),
        installed: service.installed,
        awaiting_approval: false,
        running: service.running,
        refusal: (service.running && service.refusal_code != 0)
            .then(|| RootRefusal::reason_for_code(service.refusal_code)),
        device_prepared: tablet.device_prepared(),
    }
}

/// The command line `arcen-usb-prepare.exe` gets for one tablet instance.
///
/// # Errors
///
/// The instance ID is not one a command line can carry safely.
pub fn prepare_parameters(instance_id: &str) -> Result<String, String> {
    if !is_device_instance_id(instance_id) || instance_id.contains('"') {
        return Err(format!(
            "the tablet's device instance ID cannot be passed on: {instance_id:?}"
        ));
    }
    Ok(format!("--instance \"{instance_id}\""))
}

/// The Deck MSI's `UpgradeCode` (`packaging/windows-deck/wix/ArcenDeck.wxs`):
/// the installed Deck product is found through it.
pub const DECK_UPGRADE_CODE: &str = "{2DDC0F1A-DB47-42C2-AE74-EEFF30428FC4}";

/// The Deck MSI's feature that carries USB support.
pub const USB_FEATURE: &str = "UsbComponent";

/// The `msiexec.exe` command line that adds USB support to the installed
/// Deck `product` (a `{GUID}` product code), with progress and no restart.
///
/// # Errors
///
/// The product code is not a braced GUID, so it cannot be passed on.
pub fn add_usb_support_parameters(product: &str) -> Result<String, String> {
    let inner = product
        .strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'))
        .unwrap_or_default();
    let groups: Vec<&str> = inner.split('-').collect();
    let shaped = groups.iter().map(|group| group.len()).eq([8, 4, 4, 4, 12])
        && groups
            .iter()
            .all(|group| group.chars().all(|c| c.is_ascii_hexdigit()));
    if !shaped {
        return Err(format!(
            "the installed Deck's product code {product:?} is not a GUID"
        ));
    }
    Ok(format!(
        "/i {product} ADDLOCAL={USB_FEATURE} /qb /norestart"
    ))
}

/// The folder in Windows Installer's `LastUsedSource` value of a product
/// (`<type>;<index>;<folder>`, the type `n` for a folder, `u` for a URL,
/// `m` for media): only a folder can be checked from here.
#[must_use]
pub fn last_used_source_folder(value: &str) -> Option<std::path::PathBuf> {
    let mut parts = value.splitn(3, ';');
    let kind = parts.next()?;
    let _index = parts.next()?;
    let folder = parts.next()?.trim();
    (kind.eq_ignore_ascii_case("n") && !folder.is_empty()).then(|| std::path::PathBuf::from(folder))
}

/// The line the Deck shows when the installer the Deck was set up from is
/// gone, so Windows Installer cannot add a feature (it keeps the installed
/// package without its files).
pub const INSTALLER_GONE: &str = "Windows needs the Arcen Deck installer this PC was set up with, \
                                  and it is no longer where it was. Open that same installer \
                                  once, then try again";

/// What `msiexec.exe`'s exit code means for "Install USB support".
///
/// # Errors
///
/// Why USB support was not installed, in words the Deck shows.
pub fn add_usb_support_outcome(code: u32) -> Result<(), String> {
    match code {
        // ERROR_SUCCESS, ERROR_SUCCESS_REBOOT_REQUIRED.
        0 | 3010 => Ok(()),
        // ERROR_INSTALL_USEREXIT.
        1602 => Err("the installation was cancelled".to_owned()),
        // ERROR_INSTALL_ALREADY_RUNNING.
        1618 => Err("another installation is running; try again when it has finished".to_owned()),
        // ERROR_INSTALL_SOURCE_ABSENT, ERROR_INSTALL_PACKAGE_OPEN_FAILED:
        // Windows keeps the installer without its files and needs the one
        // this PC was set up from.
        1612 | 1619 => Err(INSTALLER_GONE.to_owned()),
        other => Err(format!(
            "Windows Installer stopped with error {other}; the Application event log (source \
             MsiInstaller) says why"
        )),
    }
}

/// Whether the process serving the component pipe may be trusted: it must
/// be the running service's own process. `accept_other` is the lab build's
/// console-mode service, which the service control manager did not start.
///
/// # Errors
///
/// The refusal, naming both processes.
pub fn check_pipe_server(
    server: u32,
    service: Option<u32>,
    accept_other: bool,
) -> Result<(), String> {
    match service {
        Some(service) if service == server => Ok(()),
        _ if accept_other => Ok(()),
        Some(service) => Err(format!(
            "refusing the {PEER} pipe: process {server} serves it, not the service (process \
             {service}); another program may be impersonating the component"
        )),
        None => Err(format!(
            "refusing the {PEER} pipe: process {server} serves it while the service is not \
             running; another program may be impersonating the component"
        )),
    }
}

/// The executable a service's command line names: the quoted path, or the
/// text up to and including the first `.exe`.
#[must_use]
pub fn binary_from_command_line(command_line: &str) -> Option<std::path::PathBuf> {
    let line = command_line.trim();
    let path = if let Some(quoted) = line.strip_prefix('"') {
        quoted.split_once('"')?.0
    } else {
        let end = line.to_ascii_lowercase().find(".exe")? + ".exe".len();
        &line[..end]
    };
    (!path.is_empty()).then(|| std::path::PathBuf::from(path))
}

/// The message for an action that cannot change anything.
pub(crate) fn nothing_to_do(action: NativeComponentAction) -> Result<(), String> {
    match action {
        NativeComponentAction::Approve | NativeComponentAction::Recheck => Ok(()),
        other => Err(format!("{other:?} is not available on this system")),
    }
}

/// Every fact the Deck can observe about the component, now. Costs a few
/// service control manager calls and a scan of HID devices: read it once per
/// settings visit, not per frame.
#[must_use]
pub fn component_facts() -> NativeComponentFacts {
    #[cfg(windows)]
    {
        win::facts()
    }
    #[cfg(not(windows))]
    {
        facts_from(
            NativeUsbSystem::Unsupported,
            ServiceFacts::default(),
            &TabletPreparation::NoTablet,
        )
    }
}

/// The devices Settings › USB forwarding lists: the attached pen tablets
/// the HID scan finds, each marked when its model still needs preparing.
/// Read unprivileged; nothing is opened for writing.
#[must_use]
pub fn usb_devices() -> Vec<arcen_deck_core::hid_devices::AttachedDevice> {
    #[cfg(windows)]
    {
        win::usb_devices()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// Prepares the model of the listed device whose key (its instance ID) is
/// `key`, with one administrator approval. Blocks until the elevated step
/// ends: call it off the UI thread.
///
/// # Errors
///
/// A one-line reason to show.
pub fn prepare_device(key: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        if let Some(reason) = native_usb_system().refusal() {
            return Err(reason);
        }
        win::prepare_instance(key)
    }
    #[cfg(not(windows))]
    {
        let _ = key;
        nothing_to_do(NativeComponentAction::Prepare)
    }
}

/// Whether this Windows may use the component at all: the shared verdict
/// ([`arcen_usb_bridge::windows_native_usb`]) on this PC's build and
/// architecture. Off Windows, never.
#[must_use]
pub fn native_usb_system() -> NativeUsbSystem {
    #[cfg(windows)]
    {
        win::native_usb_system()
    }
    #[cfg(not(windows))]
    {
        NativeUsbSystem::Unsupported
    }
}

/// Where the component stands ([`component_facts`], resolved).
#[must_use]
pub fn component_state() -> NativeUsbComponentState {
    component_facts().resolve()
}

/// Carries out the settings control's action. `Install` opens the component
/// installer (beside the Deck, or the release page); `Start` starts the
/// service (asking for administrator approval when the user may not);
/// `Prepare` runs `arcen-usb-prepare.exe` for the attached tablet with one
/// administrator approval. Blocks until the elevated step ends (at most two
/// minutes): call it off the UI thread.
///
/// # Errors
///
/// A one-line reason to show under the option.
pub fn run_action(action: NativeComponentAction) -> Result<(), String> {
    #[cfg(windows)]
    {
        // Nothing is installed, started or prepared on a system that may
        // not use the component.
        if !matches!(
            action,
            NativeComponentAction::Approve | NativeComponentAction::Recheck
        ) && let Some(reason) = native_usb_system().refusal()
        {
            return Err(reason);
        }
        win::run_action(action)
    }
    #[cfg(not(windows))]
    {
        nothing_to_do(action)
    }
}

/// Connects to the component, which captures the prepared device `request`
/// names (the ticked tablet, or a ticked device that is not a tablet) for
/// this session; it goes back to Windows when the responder shuts down or
/// is dropped. Each device is its own connection.
///
/// # Errors
///
/// Why the device could not be captured, in the Deck's words (`in use:`
/// when another application holds it). On a system that may not use the
/// component (an ARM64 PC, or Windows 10 while it is not qualified there)
/// it refuses at once, with
/// the reason Settings shows, and never opens the pipe.
#[cfg_attr(not(windows), allow(clippy::unused_async))]
pub async fn start_responder(
    request: arcen_usb_bridge::component_ipc::CaptureRequest,
) -> Result<Box<dyn UsbTabletResponder>, String> {
    if let Some(reason) = native_usb_system().refusal() {
        return Err(reason);
    }
    #[cfg(windows)]
    {
        use arcen_observability::usb_forward::{self, UsbForwardLog};
        use arcen_usb_bridge::forward_trace::{ForwardRoute, ForwardSide};
        let client = win::pipe::connect(&request).await.inspect_err(|reason| {
            usb_forward::capture_failed(ForwardSide::Deck, Some(ForwardRoute::WinUsb), reason);
        })?;
        let device = client.device();
        tracing::info!(
            target: arcen_deck_core::log_target::USB,
            vendor_id = device.vendor_id,
            product_id = device.product_id,
            request = %request.describe(),
            backend = client.backend(),
            hold = client.can_hold(),
            "Arcen USB component captured the device"
        );
        let route =
            ForwardRoute::from_component_backend(client.backend()).unwrap_or(ForwardRoute::WinUsb);
        usb_forward::admission(ForwardSide::Deck, route, Some(&device), Ok(()));
        let forward = UsbForwardLog::new(
            ForwardSide::Deck,
            route,
            usb_forward::offered_identity(&device),
        );
        let interfaces: Vec<u8> = device
            .hid_report_descriptors
            .iter()
            .map(|claim| claim.interface)
            .collect();
        forward.attached(None, &interfaces, &[]);
        Ok(Box::new(traced::TracedResponder::new(
            Box::new(client),
            forward,
        )))
    }
    #[cfg(not(windows))]
    {
        let _ = request;
        Err("the Arcen USB component exists on Windows only".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INSTANCE: &str = "USB\\VID_056A&PID_0317\\8&2A1B3C4D&0&1";

    fn running() -> ServiceFacts {
        ServiceFacts {
            installed: true,
            running: true,
            ..ServiceFacts::default()
        }
    }

    #[test]
    fn the_facts_resolve_to_the_shared_states() {
        let prepared = TabletPreparation::Prepared {
            instance_id: INSTANCE.to_owned(),
        };
        let unprepared = TabletPreparation::NeedsPreparing {
            instance_id: INSTANCE.to_owned(),
        };
        let none = TabletPreparation::NoTablet;
        let state =
            |os, service, tablet: &TabletPreparation| facts_from(os, service, tablet).resolve();
        assert_eq!(
            state(NativeUsbSystem::Supported, running(), &prepared),
            NativeUsbComponentState::Ready
        );
        assert_eq!(
            state(NativeUsbSystem::Supported, running(), &none),
            NativeUsbComponentState::Ready
        );
        assert_eq!(
            state(NativeUsbSystem::Supported, running(), &unprepared),
            NativeUsbComponentState::DeviceNotPrepared
        );
        assert_eq!(
            state(
                NativeUsbSystem::Supported,
                ServiceFacts::default(),
                &prepared
            ),
            NativeUsbComponentState::NotInstalled
        );
        let stopped = ServiceFacts {
            installed: true,
            exit_code: 1077,
            ..ServiceFacts::default()
        };
        assert_eq!(
            state(NativeUsbSystem::Supported, stopped, &prepared),
            NativeUsbComponentState::ServiceStopped
        );
        for code in POLICY_BLOCK_CODES {
            let blocked = ServiceFacts {
                exit_code: code,
                ..stopped
            };
            assert_eq!(
                state(NativeUsbSystem::Supported, blocked, &prepared),
                NativeUsbComponentState::BlockedByPolicy
            );
        }
        assert_eq!(
            state(NativeUsbSystem::Unsupported, running(), &prepared),
            NativeUsbComponentState::UnsupportedOs
        );
        // Windows 10 22H2, installed and running: offered as on Windows 11.
        assert_eq!(
            state(
                arcen_usb_bridge::windows_native_usb(
                    Some(arcen_usb_bridge::WINDOWS_DECK_MIN_BUILD),
                    true
                ),
                running(),
                &prepared
            ),
            NativeUsbComponentState::Ready
        );
        // An unqualified release (Windows 10 while
        // arcen_usb_bridge::NATIVE_USB_QUALIFIED_ON_WINDOWS_10 is off).
        assert_eq!(
            state(NativeUsbSystem::NotQualified, running(), &prepared),
            NativeUsbComponentState::NotQualifiedOs
        );
    }

    #[test]
    fn a_running_service_that_refuses_its_folder_says_why_and_how_to_fix_it() {
        let refused = ServiceFacts {
            refusal_code: RootRefusal::Untrusted.code(),
            ..running()
        };
        let prepared = TabletPreparation::Prepared {
            instance_id: INSTANCE.to_owned(),
        };
        let state = facts_from(NativeUsbSystem::Supported, refused, &prepared).resolve();
        assert_eq!(
            state,
            NativeUsbComponentState::Refused(RootRefusal::Untrusted.reason())
        );
        assert!(!state.is_ready());
        let shown = state.guidance(PLATFORM);
        assert!(shown.contains(r"ProgramData\Arcen") && shown.contains("installer again"));
        // A code this Deck does not know still points at the event log.
        let unknown = ServiceFacts {
            refusal_code: 9,
            ..refused
        };
        assert!(matches!(
            facts_from(NativeUsbSystem::Supported, unknown, &prepared).resolve(),
            NativeUsbComponentState::Refused(reason) if reason.as_str().contains("event log")
        ));
        // What a service that has stopped recorded is history, not a refusal.
        let stopped = ServiceFacts {
            running: false,
            ..refused
        };
        assert_eq!(
            facts_from(NativeUsbSystem::Supported, stopped, &prepared).resolve(),
            NativeUsbComponentState::ServiceStopped
        );
    }

    #[test]
    fn every_windows_state_offers_a_windows_action() {
        for (state, action) in [
            (
                NativeUsbComponentState::NotInstalled,
                NativeComponentAction::Install,
            ),
            (
                NativeUsbComponentState::ServiceStopped,
                NativeComponentAction::Start,
            ),
            (
                NativeUsbComponentState::DeviceNotPrepared,
                NativeComponentAction::Prepare,
            ),
            (
                NativeUsbComponentState::Ready,
                NativeComponentAction::Recheck,
            ),
        ] {
            assert_eq!(state.action(), action);
            assert!(!state.guidance(PLATFORM).contains("Mac"));
        }
    }

    #[test]
    fn only_a_plain_instance_id_reaches_the_prepare_command_line() {
        assert_eq!(
            prepare_parameters(INSTANCE).unwrap(),
            format!("--instance \"{INSTANCE}\"")
        );
        for hostile in [
            "USB\\VID_056A&PID_0317\\1\" --remove-all \"",
            "USB\\VID_056A&PID_0317\\a b",
            "USB\\VID_056A&PID_0317",
            "",
        ] {
            assert!(prepare_parameters(hostile).is_err(), "{hostile:?}");
        }
    }

    #[test]
    fn only_the_running_service_may_serve_the_pipe() {
        assert!(check_pipe_server(4_242, Some(4_242), false).is_ok());
        let impostor = check_pipe_server(4_243, Some(4_242), false).unwrap_err();
        assert!(impostor.contains("process 4243 serves it, not the service (process 4242)"));
        let stopped = check_pipe_server(4_243, None, false).unwrap_err();
        assert!(stopped.contains("not running"), "{stopped}");
        assert!(
            check_pipe_server(4_243, None, true).is_ok(),
            "lab console service"
        );
    }

    #[test]
    fn the_service_binary_is_read_from_its_command_line() {
        let path = |line| binary_from_command_line(line).map(|path| path.display().to_string());
        assert_eq!(
            path(r#""C:\Program Files\Arcen\USB\arcen-usb-service.exe""#).as_deref(),
            Some(r"C:\Program Files\Arcen\USB\arcen-usb-service.exe")
        );
        assert_eq!(
            path(r#""C:\Program Files\Arcen\USB\arcen-usb-service.exe" --flag"#).as_deref(),
            Some(r"C:\Program Files\Arcen\USB\arcen-usb-service.exe")
        );
        assert_eq!(
            path(r"C:\Arcen\USB\arcen-usb-service.EXE run").as_deref(),
            Some(r"C:\Arcen\USB\arcen-usb-service.EXE")
        );
        assert_eq!(path(r#""unterminated"#), None);
        assert_eq!(path("no executable here"), None);
        assert_eq!(path(r#""""#), None);
    }

    #[test]
    fn approving_and_rechecking_change_nothing_and_succeed() {
        assert_eq!(nothing_to_do(NativeComponentAction::Approve), Ok(()));
        assert_eq!(nothing_to_do(NativeComponentAction::Recheck), Ok(()));
        assert!(nothing_to_do(NativeComponentAction::Install).is_err());
    }

    #[test]
    fn usb_support_is_added_to_the_installed_deck_only_by_its_product_code() {
        assert_eq!(
            add_usb_support_parameters("{F9025BA7-DC56-45B4-8649-2B334FCB6B1F}").as_deref(),
            Ok("/i {F9025BA7-DC56-45B4-8649-2B334FCB6B1F} ADDLOCAL=UsbComponent /qb /norestart")
        );
        for bad in [
            "",
            "F9025BA7-DC56-45B4-8649-2B334FCB6B1F",
            "{F9025BA7-DC56-45B4-8649-2B334FCB6B1}",
            "{F9025BA7-DC56-45B4-8649-2B334FCB6B1F} REMOVE=ALL",
            "{F9025BA7-DC56-45B4-8649 2B334FCB6B1F}",
        ] {
            assert!(add_usb_support_parameters(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_installer_outcome_says_what_to_do() {
        assert_eq!(add_usb_support_outcome(0), Ok(()));
        assert_eq!(add_usb_support_outcome(3010), Ok(()));
        assert!(add_usb_support_outcome(1602).is_err_and(|why| why.contains("cancelled")));
        assert!(add_usb_support_outcome(1612).is_err_and(|why| why.contains("same installer")));
        assert!(add_usb_support_outcome(1603).is_err_and(|why| why.contains("1603")));
    }

    #[test]
    fn only_a_folder_source_is_checked() {
        assert_eq!(
            last_used_source_folder(r"n;1;C:\Users\artist\Downloads\"),
            Some(std::path::PathBuf::from(r"C:\Users\artist\Downloads\"))
        );
        assert_eq!(
            last_used_source_folder("u;1;https://example.internal/"),
            None
        );
        assert_eq!(last_used_source_folder("m;1;"), None);
        assert_eq!(last_used_source_folder("n;1"), None);
        assert_eq!(last_used_source_folder(""), None);
    }
}
