// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Platform-neutral policy, state, and test-device support for Arcen Hard USB
//! bridging, including the vendor-neutral pen-tablet classifier that decides
//! which devices may be bridged at all.
//!
//! This crate deliberately contains no OS APIs, async runtime, transport,
//! foreign handles, or unsafe code. Product adapters own physical-device and
//! virtual-host-controller I/O; `arcen-protocol` owns serialization.
//!
//! The exporter side of a bridge — URB admission, cancellation, locally
//! answered standard requests, status mapping and release accounting — is the
//! portable [`UsbExporter`]; a platform supplies only a [`CapturedUsbDevice`]
//! (ADR 0019).

#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

mod backend;
pub mod bridge_seat;
mod bridged_device_guard;
pub mod captured_facts;
pub mod component_ipc;
pub mod component_lease;
pub mod component_root;
pub mod component_session;
mod descriptor;
pub mod descriptor_fixtures;
pub mod device_lifecycle;
mod emulated_hid;
mod exporter;
pub mod forward_trace;
mod generic_pen;
mod generic_pen_tablet;
mod hid_admission;
pub mod hid_device_ipc;
mod hid_digitizer;
mod hid_host;
mod hid_publish;
mod hid_view;
mod host_pen;
mod host_pen_bridge;
pub mod joined_pen;
mod kernel_package;
mod ledger;
mod native_component;
mod policy;
mod raw_hid;
mod session_seat;
mod state;
mod state_replay;
mod synthetic;
mod synthetic_device;
mod tablet_claim;
mod types;
mod usbip;
mod usbip_bridge;
mod usbip_op;
mod wacom_intuos5;
mod wacom_intuos_pen;
pub mod windows_usbip;
pub mod winusb_package;

pub use backend::{
    BackendRefusal, BackendStatus, CapturedDeviceFacts, CapturedUsbDevice, CompletionSink,
    ControlOperation, InterruptPoll, PendingCompletion, RawDescriptors, ReleaseOutcome,
    ReleaseReason, hold_until_report,
};
pub use bridge_seat::{
    BridgeSeat, BridgeSeatError, BridgedInputNode, BridgedNodeRole, MAX_BRIDGED_INPUT_NODES,
};
pub use bridged_device_guard::{
    BridgedDeviceGuard, BridgedDeviceViolation, ConfigurationViolation, DeviceDescriptorViolation,
    UnsafeReport, check_report_descriptor, validate_configuration_descriptor,
    validate_device_descriptor, validate_device_qualifier,
};
pub use descriptor::{
    DescriptorError, EndpointDescriptor, InterfaceDescriptor, ParsedConfiguration,
    parse_configuration_descriptor,
};
pub use emulated_hid::{
    EMULATED_DUALSENSE_IN, EMULATED_DUALSENSE_PRODUCT_ID, EMULATED_DUALSENSE_REPORT_DESCRIPTOR,
    EMULATED_DUALSENSE_REPORT_LEN, EMULATED_DUALSENSE_SERIAL, EMULATED_DUALSENSE_VENDOR_ID,
    EMULATED_GAMEPAD_IN, EMULATED_GAMEPAD_PRODUCT_ID, EMULATED_GAMEPAD_REPORT_DESCRIPTOR,
    EMULATED_GAMEPAD_SERIAL, EMULATED_LAB_VENDOR_PAGE, EMULATED_PANEL_IN, EMULATED_PANEL_OUT,
    EMULATED_PANEL_SERIAL, EmulatedHidDevice, EmulatedHidKind, EmulatedHidReport, GAMEPAD_HAT_NULL,
    GamepadState, dualsense_ids_scripted_sequence, gamepad_scripted_sequence,
    panel_scripted_sequence,
};
pub use exporter::{
    CaptureRefusal, ControlDispatch, EndSignal, ExportedCompletion, ExporterError, ForwardedDevice,
    SHUTDOWN_DRAIN, USB_CLASS_HID, UrbSubmission, UsbExporter, admissible_tablet, control_dispatch,
    tablet_profile_for, verify_captured_tablet, verify_forwarded_device,
};
pub use generic_pen::{
    GENERIC_QUIET_EXIT, GENERIC_TOUCH_THRESHOLD, GenericPenLayout, GenericPenReader,
    GenericPenRefusal, MAX_PEN_FIELD_BITS, MAX_PEN_REPORT_BITS, MAX_PEN_REPORTS, PenField,
    PenReportLayout, UNITLESS_TILT_DEGREES, generic_pen_layout,
};
pub use generic_pen_tablet::{
    GENERIC_PEN_IN, GENERIC_PEN_MAX_PRESSURE, GENERIC_PEN_MAX_X, GENERIC_PEN_MAX_Y,
    GENERIC_PEN_PRODUCT_ID, GENERIC_PEN_REPORT_ID, GENERIC_PEN_VENDOR_ID, GENERIC_SCRIPTED_CORNER,
    GENERIC_SCRIPTED_END, GENERIC_SCRIPTED_PRESSURE, GENERIC_SCRIPTED_START, GenericPenState,
    GenericPenTablet, GenericScriptedReport, generic_pen_scripted_stroke,
};
pub use hid_admission::{
    AdmittedHidClass, AdmittedHidDevice, CapturedClassification, DeviceAdmission, ForwardRefusal,
    ForwardRequest, ForwardRoute, HidForwardPolicy, HidForwardPolicyError, HidForwardRule,
    HidRefusal, InputPathKind, MAX_HID_FORWARD_DEVICES, MAX_HID_FORWARD_RULES, PositionAxisFault,
    admit_forwarded_device, classify_captured_device, classify_claimed_device, is_pointer_like,
    position_axis_fault,
};
pub use hid_digitizer::{
    AxisRange, CollectionClass, DESCRIPTOR_HID, DESCRIPTOR_HID_REPORT, HidClassDescriptorError,
    HidDescriptorError, MAX_COLLECTION_DEPTH, MAX_GLOBAL_STACK_DEPTH,
    MAX_HID_REPORT_DESCRIPTOR_BYTES, MAX_HID_SUBORDINATE_DESCRIPTORS, MAX_LOCAL_USAGES,
    MAX_TOP_LEVEL_COLLECTIONS, NotPenTablet, PenCapabilities, PenTabletEvidence, PenTabletProfile,
    PositionAxisDefect, PositionAxisFindings, ReportDescriptorSummary, TopLevelCollection,
    USAGE_PAGE_BUTTON, USAGE_PAGE_DIGITIZER, USAGE_PAGE_GENERIC_DESKTOP,
    USAGE_PAGE_VENDOR_DEFINED_MIN, USAGE_PAGE_VENDOR_DIGITIZER, classify_pen_tablet,
    declares_any_digitizer, declares_pen_or_vendor_digitizer, disqualifying_collection,
    hid_report_descriptor_length, hid_report_descriptor_request, is_boot_keyboard_interface,
    names_pen_digitizer, parse_hid_class_descriptor, parse_report_descriptor,
    requested_report_descriptor_interface,
};
pub use hid_host::{
    BridgedHidDevice, DEFAULT_PRODUCT_NAME, HID_HOST_CONTROL_DEADLINE, HID_HOST_CONTROL_TIMEOUT_MS,
    HID_HOST_ENUMERATION_DEADLINE, HidHostAdapter, HidHostError, HidHostOutput, HidHostPhase,
    HidHostStats, HidHostUrb, HidReportFailure, HidReportRequest, INTERRUPT_IDLE_RESUBMIT,
    LOCATION_ID_BASE, MAX_INTERRUPT_ERRORS, MAX_PROPERTY_CHARS, MAX_QUEUED_REPORT_REQUESTS,
    hid_country_codes, is_bridged_location_id, location_id, string_descriptor,
};
pub use hid_publish::{
    APPLE_COLLECTION_USAGES, APPLE_EVENT_PAGES, APPLE_VENDOR_PAGE, BoundDriver, BoundDriverRefusal,
    DRIVER_DEADLINE, DRIVER_SETTLE, DriverGate, DriverRead, DriverRefusal, DriverVerdict,
    HeldReport, HidPublishPolicy, INERT_DRIVER_CLASSES, MAX_HELD_REPORTS, NamingRefusal,
    PublicationRefusal, PublishRefusal, PublishedNaming, admit_publication, bound_driver_verdict,
    primary_usage, publishable, published_naming_verdict,
};
pub use hid_view::{
    HidView, HidViewError, HiddenTarget, InterfaceNumbering, MAX_RAW_INTERFACE_DESCRIPTORS,
    MINIMAL_USB2_BOS, RawInterface, ViewRequest,
};
pub use host_pen::{HostPenReader, HostPenRoute, NoHostPenRoute, host_pen_route};
pub use host_pen_bridge::{
    HOST_PEN_BACKLOG, HOST_PEN_TOKENS, HostPenBridge, HostPenBridgeOutput, HostPenMode,
    HostPenNote, NoPenInterface, read_pen_mode,
};
pub use joined_pen::{JoinedPenRefusal, NativeTabletRoute, native_tablet_route};
pub use kernel_package::{
    VhciHcdFacts, el_point_release, kernel_arch, kernel_modules_internal_command,
    kernel_modules_internal_package, missing_vhci_hcd_reason, os_release_is_rhel_family,
    rocky_package_urls, valid_kernel_release,
};
pub use ledger::{
    ANSWERS_AFTER_CANCEL, HostCompletion, HostUrbLedger, InFlightLedger, LedgerError,
    MAX_CANCELLED_URBS, UrbRecord,
};
pub use native_component::{
    ComponentReason, DeckPlatform, MAX_COMPONENT_REASON_CHARS, NATIVE_USB_QUALIFIED_ON_WINDOWS_10,
    NativeComponentAction, NativeComponentFacts, NativeUsbComponentState, NativeUsbSystem,
    WINDOWS_11_FIRST_BUILD, WINDOWS_DECK_MIN_BUILD, windows_native_usb,
};
pub use policy::{
    DeviceProfile, DeviceSnapshot, InterfaceRule, PolicyDecision, PolicyDenial, evaluate_profile,
    is_permanently_prohibited_class,
};
pub use raw_hid::{AdmittedRawHidDevice, RawHidAdmission, RawHidRefusal};
pub use session_seat::{
    HardUsbSessionDenial, HardUsbSessionSeat, admit_forwarded_session, admit_hard_usb_session,
};
pub use state::{AttachmentMachine, AttachmentState, StateError};
pub use state_replay::{
    DeviceStateReplay, MAX_REPLAYED_PAYLOAD, MAX_REPLAYED_REQUESTS, is_state_setting,
};
pub use synthetic::{
    ARCEN_LAB_PRODUCT_ID, ARCEN_LAB_VENDOR_ID, ControlResponse, PenSample, PenSwitch, PenSwitches,
    SYNTHETIC_TABLET_REPORT_DESCRIPTOR, SyntheticTabletDevice,
};
pub use synthetic_device::{
    EmulatedUsbFunction, MAX_QUEUED_REPORTS, SYNTHETIC_INTERRUPT_IN, SyntheticDevice,
    SyntheticHandle, SyntheticOp,
};
pub use tablet_claim::{
    HardUsbTabletDenial, InterfaceReportDescriptor, MAX_CLAIMED_REPORT_DESCRIPTOR_BYTES,
    authorize_hard_usb_tablet,
};
pub use types::{
    AlternateSetting, AttachmentGeneration, EndpointAddress, InterfaceNumber, SetupPacket,
    TransferDirection, TransferKind, UrbId, UrbStatus, UsbDeviceId, UsbSpeed,
};
pub use usbip::{
    MAX_ISO_PACKETS, MAX_VHCI_STATUS_ROWS, USBIP_HEADER_BYTES, USBIP_ISO_DESCRIPTOR_BYTES,
    UnlinkAction, UsbipCommand, UsbipError, UsbipRefusedSubmit, UsbipServerState, UsbipSubmit,
    UsbipSubmitRefusal, UsbipTransferFlags, VhciHub, VhciPortRow, VhciStatus, decode_command,
    devpath_under, encode_ret_submit, encode_ret_unlink, linux_errno, linux_urb_status,
    port_devpath_prefix,
};
pub use usbip_bridge::{BridgedSubmit, UsbipBridgeError, UsbipBridgeStep, UsbipUrbBridge};
pub use usbip_op::{
    USBIP_BUSID_BYTES, USBIP_OP_COMMON_BYTES, USBIP_OP_PHASE_TIMEOUT, USBIP_PATH_BYTES,
    USBIP_USB_DEVICE_BYTES, USBIP_VERSION, UsbipBusId, UsbipDevlistPolicy, UsbipExportedDevice,
    UsbipInterfaceClass, UsbipOpEndpoint, UsbipOpError, UsbipOpOutcome, UsbipOpRefusal,
    UsbipOpStep, usbip_speed,
};

pub use wacom_intuos_pen::{
    HOST_DECODED_INTUOS_MODELS, HostPenSample, INTUOS_MODE_SWITCH, INTUOS_PRO_M_MAX_X,
    INTUOS_PRO_M_MAX_Y, INTUOS_PRO_M_PRODUCT_ID, INTUOS_TOUCH_THRESHOLD, IntuosPenModel,
    IntuosPenPacket, IntuosPenReader, decode_intuos_pen_report, host_decoded_intuos_model,
    intuos_tool_is_eraser,
};
pub use wacom_intuos5::{
    HidReportKind, INTUOS_PRO_GRIP_PEN_TOOL_ID, INTUOS5_CONFIGURATION_DESCRIPTOR,
    INTUOS5_DEVICE_DESCRIPTOR, INTUOS5_GRIP_PEN_TOOL_ID, INTUOS5_MAX_DISTANCE,
    INTUOS5_MAX_PRESSURE, INTUOS5_MAX_X, INTUOS5_MAX_Y, INTUOS5_MODE_REPORT_ID, INTUOS5_MOUSE_IN,
    INTUOS5_MOUSE_REPORT_DESCRIPTOR, INTUOS5_PEN_IN, INTUOS5_PEN_REPORT_DESCRIPTOR,
    INTUOS5_PEN_REPORT_ID, INTUOS5_PEN_REPORT_LENGTH, INTUOS5_TOUCH_IN, INTUOS5_TOUCH_L_PRODUCT_ID,
    INTUOS5_TOUCH_REPORT_DESCRIPTOR, INTUOS5_WACOM_MODE, Intuos5PenReport, Intuos5PenState,
    RESTING_HOLD, SCRIPTED_CORNER, SCRIPTED_END, SCRIPTED_HOVER_DISTANCE, SCRIPTED_LEG_STEPS,
    SCRIPTED_MINIMUM_INTERVAL, SCRIPTED_MOVE_PRESSURE, SCRIPTED_PEN_SERIAL, SCRIPTED_RAMP_STEPS,
    SCRIPTED_START, ScriptedReport, WACOM_VENDOR_ID, WacomIntuos5, declared_report_lengths,
    intuos5_landing_stroke, intuos5_realistic_stroke, intuos5_resting_stroke,
    intuos5_scripted_stroke, with_upper_switch_held,
};

/// Maximum bytes accepted in one configuration descriptor snapshot.
pub const MAX_CONFIGURATION_DESCRIPTOR_BYTES: usize = 4 * 1024;
/// Maximum interfaces accepted for one bridged device.
pub const MAX_INTERFACES: usize = 16;
/// Maximum endpoints accepted across one bridged device.
pub const MAX_ENDPOINTS: usize = 32;
/// Maximum payload accepted for one v1 control/interrupt transfer.
pub const MAX_TRANSFER_BYTES: usize = 16 * 1024;
/// Maximum simultaneously outstanding URBs for one attachment.
pub const MAX_IN_FLIGHT_URBS: usize = 128;
