// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Session-bound microphone-v1 ingress and Mach delivery to the HAL plug-in.

#![allow(unsafe_code)]
#![allow(
    clippy::all,
    clippy::pedantic,
    clippy::expect_used,
    clippy::unwrap_used
)]

use std::ffi::c_void;
use std::ffi::{CStr, CString};
use std::mem::size_of;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

#[cfg(test)]
use arcen_media::audio::MicrophoneDecodeError;
use arcen_media::audio::microphone_ingress::{FeederContext, MicIngress};
pub use arcen_media::audio::microphone_ingress::{
    IngressEvent, MicrophoneDeviceError, MicrophoneIngressError, StopCause,
};
use arcen_media::audio::{
    MICROPHONE_V1_FRAME_SAMPLES, MicrophoneFrameOutput, MicrophoneStats, ResolvedMicrophoneStream,
};
use arcen_telemetry::CorrelationId;
use arcen_telemetry::microphone::MicrophoneFeederPier;
use mach2::bootstrap::{bootstrap_check_in, bootstrap_look_up, bootstrap_port};
use mach2::message::{
    MACH_MSG_SUCCESS, MACH_MSG_TRAILER_FORMAT_0, MACH_MSG_TYPE_COPY_SEND,
    MACH_MSG_TYPE_MAKE_SEND_ONCE, MACH_MSG_TYPE_MOVE_SEND, MACH_MSG_TYPE_MOVE_SEND_ONCE,
    MACH_MSGH_BITS, MACH_RCV_MSG, MACH_RCV_TIMEOUT, MACH_RCV_TRAILER_AUDIT, MACH_SEND_MSG,
    MACH_SEND_TIMEOUT, audit_token_t, mach_msg, mach_msg_audit_trailer_t, mach_msg_destroy,
    mach_msg_header_t,
};
use mach2::port::{MACH_PORT_NULL, MACH_PORT_RIGHT_RECEIVE, mach_port_t};
#[cfg(test)]
use zeroize::Zeroize;

pub const MACH_SERVICE: &str = "tech.arcen.microphone";
const DRIVER_BUNDLE: &str = "/Library/Audio/Plug-Ins/HAL/ArcenMicrophone.driver";
const MSG_REGISTER_DRIVER: i32 = 0x4152_4301;
const MSG_FRAME: i32 = 0x4152_4302;
const MSG_CLEAR: i32 = 0x4152_4303;
const MSG_PROBE: i32 = 0x4152_4304;
const MSG_ADMIT_SESSION: i32 = 0x4152_4305;
const MSG_HEARTBEAT: i32 = 0x4152_4306;
/// An agent asks who holds the service before it proves itself: the reply's
/// audit trailer names the holder (#712 R5-06).
const MSG_AGENT_HELLO: i32 = 0x4152_4307;
/// An agent proves its identity: the nonce its registration socket was
/// given, sent by the agent itself, whose audit trailer the hub checks.
const MSG_AGENT_PROOF: i32 = 0x4152_4308;
/// An agent asks for a single-use grant for the `hid-injector` child it is
/// starting for one of its attachments (#777): the attachment in `token`;
/// the reply carries the nonce, and `samples[0]` is 1 when it was issued.
const MSG_HID_GRANT: i32 = 0x4152_4309;
/// The `hid-injector` child proves its grant before it publishes a device:
/// the nonce as in [`MSG_AGENT_PROOF`], the attachment it names in
/// `samples[0..4]` ([`attachment_words`]).
const MSG_HID_PROOF: i32 = 0x4152_430A;
const DEVICE_LIFECYCLE_DEADLINE: Duration = Duration::from_millis(250);
const MACH_SEND_DEADLINE_MS: u32 = 10;
const MACH_PROBE_DEADLINE_MS: u32 = 100;
const MACH_RCV_TRAILER_AUDIT_OPTIONS: i32 =
    ((MACH_MSG_TRAILER_FORMAT_0 as i32) << 28) | ((MACH_RCV_TRAILER_AUDIT as i32) << 24);
const MAILBOX_FRAMES: usize = 2;
const CONTROL_DEADLINE: Duration = Duration::from_millis(250);
const SESSION_LEASE: Duration = Duration::from_secs(30);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
// Must match packaging/macos/validate_release_inputs.py and the Pier signing
// profile (shared: `arcen_identity::code_identity::ARCEN_RELEASE_TEAM_ID`).
use arcen_identity::code_identity::{ARCEN_RELEASE_TEAM_ID, AuditToken};
const PIER_BUNDLE_ID: &str = "pier.arcen.tech";
const AGENT_BUNDLE_ID: &str = "pier.arcen.tech.agent";
static TOKEN_COUNTER: AtomicU32 = AtomicU32::new(1);

unsafe extern "C" {
    #[cfg(test)]
    fn audit_token_to_euid(token: audit_token_t) -> libc::uid_t;
    #[cfg(test)]
    fn audit_token_to_pid(token: audit_token_t) -> libc::pid_t;
    fn proc_pidpath(pid: libc::c_int, buffer: *mut libc::c_void, buffersize: u32) -> libc::c_int;
    #[cfg(test)]
    fn mach_port_get_refs(
        task: mach2::mach_types::ipc_space_t,
        name: mach_port_t,
        right: mach2::port::mach_port_right_t,
        refs: *mut u32,
    ) -> mach2::kern_return::kern_return_t;
}

type OSStatus = libc::c_int;
type SecCSFlags = u32;
type CFIndex = isize;
type CFTypeRef = *const c_void;
type CFAllocatorRef = *const c_void;
type CFDataRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFStringRef = *const c_void;
type SecCodeRef = *const c_void;
type SecRequirementRef = *const c_void;
type AudioObjectID = u32;

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_AUDIO_OBJECT_SYSTEM_OBJECT: AudioObjectID = 1;
const K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL: u32 = 0x676c_6f62;
const K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN: u32 = 0;
const K_AUDIO_HARDWARE_PROPERTY_DEVICE_FOR_UID: u32 = 0x6475_6964;
const K_AUDIO_OBJECT_UNKNOWN: AudioObjectID = 0;

#[repr(C)]
#[derive(Clone, Copy)]
struct AudioObjectPropertyAddress {
    selector: u32,
    scope: u32,
    element: u32,
}

#[repr(C)]
struct AudioValueTranslation {
    input_data: *mut c_void,
    input_data_size: u32,
    output_data: *mut c_void,
    output_data_size: u32,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;

    fn CFDataCreate(allocator: CFAllocatorRef, bytes: *const u8, length: CFIndex) -> CFDataRef;
    fn CFDictionaryCreate(
        allocator: CFAllocatorRef,
        keys: *mut *const c_void,
        values: *mut *const c_void,
        num_values: CFIndex,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CFDictionaryRef;
    fn CFDictionaryGetValue(dictionary: CFDictionaryRef, key: *const c_void) -> *const c_void;
    fn CFGetTypeID(value: CFTypeRef) -> usize;
    fn CFRelease(value: CFTypeRef);
    fn CFStringCreateWithCString(
        allocator: CFAllocatorRef,
        c_str: *const libc::c_char,
        encoding: u32,
    ) -> CFStringRef;
    fn CFStringGetCString(
        string: CFStringRef,
        buffer: *mut u8,
        buffer_size: CFIndex,
        encoding: u32,
    ) -> bool;
    fn CFStringGetTypeID() -> usize;
}

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    static kSecGuestAttributeAudit: CFStringRef;
    static kSecCodeInfoTeamIdentifier: CFStringRef;

    fn SecCodeCheckValidity(
        code: SecCodeRef,
        flags: SecCSFlags,
        requirement: SecRequirementRef,
    ) -> OSStatus;
    #[cfg(debug_assertions)]
    fn SecCodeCopyDesignatedRequirement(
        code: SecCodeRef,
        flags: SecCSFlags,
        requirement: *mut SecRequirementRef,
    ) -> OSStatus;
    fn SecCodeCopyGuestWithAttributes(
        host: SecCodeRef,
        attributes: CFDictionaryRef,
        flags: SecCSFlags,
        guest: *mut SecCodeRef,
    ) -> OSStatus;
    fn SecCodeCopySelf(flags: SecCSFlags, code: *mut SecCodeRef) -> OSStatus;
    fn SecCodeCopySigningInformation(
        code: SecCodeRef,
        flags: SecCSFlags,
        information: *mut CFDictionaryRef,
    ) -> OSStatus;
    fn SecRequirementCreateWithString(
        text: CFStringRef,
        flags: SecCSFlags,
        requirement: *mut SecRequirementRef,
    ) -> OSStatus;
}

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectGetPropertyData(
        object_id: AudioObjectID,
        address: *const AudioObjectPropertyAddress,
        qualifier_data_size: u32,
        qualifier_data: *const c_void,
        data_size: *mut u32,
        data: *mut c_void,
    ) -> OSStatus;
}

struct CfRef {
    ptr: NonNull<c_void>,
}

impl CfRef {
    fn new(ptr: *const c_void) -> Option<Self> {
        NonNull::new(ptr.cast_mut()).map(|ptr| Self { ptr })
    }

    fn as_ptr(&self) -> *const c_void {
        self.ptr.as_ptr().cast_const()
    }
}

impl Drop for CfRef {
    fn drop(&mut self) {
        // SAFETY: CfRef is constructed only from Create/Copy-rule CoreFoundation objects.
        unsafe { CFRelease(self.as_ptr()) };
    }
}

#[derive(Debug)]
struct MachSendRight {
    name: mach_port_t,
}

impl MachSendRight {
    fn new(name: mach_port_t) -> Option<Self> {
        (name != MACH_PORT_NULL).then_some(Self { name })
    }

    fn as_name(&self) -> mach_port_t {
        self.name
    }
}

impl Drop for MachSendRight {
    fn drop(&mut self) {
        if self.name != MACH_PORT_NULL {
            // SAFETY: name is a send right owned by this RAII wrapper.
            unsafe {
                let _ = mach2::mach_port::mach_port_deallocate(
                    mach2::traps::mach_task_self(),
                    self.name,
                );
            }
            self.name = MACH_PORT_NULL;
        }
    }
}

#[derive(Debug)]
struct MachReceiveRight {
    name: mach_port_t,
}

impl MachReceiveRight {
    fn allocate() -> Result<Self, MicrophoneDeviceError> {
        let mut name = MACH_PORT_NULL;
        // SAFETY: mach_task_self is the current task port; name points to writable storage.
        let allocated = unsafe {
            mach2::mach_port::mach_port_allocate(
                mach2::traps::mach_task_self(),
                MACH_PORT_RIGHT_RECEIVE,
                &mut name,
            )
        };
        if allocated == mach2::kern_return::KERN_SUCCESS {
            Ok(Self { name })
        } else {
            Err(MicrophoneDeviceError::DeviceUnavailable)
        }
    }

    fn as_name(&self) -> mach_port_t {
        self.name
    }
}

impl Drop for MachReceiveRight {
    fn drop(&mut self) {
        if self.name != MACH_PORT_NULL {
            // SAFETY: name is a receive right owned by this RAII wrapper.
            unsafe {
                let _ =
                    mach2::mach_port::mach_port_destroy(mach2::traps::mach_task_self(), self.name);
            }
            self.name = MACH_PORT_NULL;
        }
    }
}

#[cfg(test)]
fn send_refs(port: mach_port_t) -> u32 {
    port_refs(port, mach2::port::MACH_PORT_RIGHT_SEND)
}

#[cfg(test)]
fn send_once_refs(port: mach_port_t) -> u32 {
    port_refs(port, mach2::port::MACH_PORT_RIGHT_SEND_ONCE)
}

#[cfg(test)]
fn port_refs(port: mach_port_t, right: mach2::port::mach_port_right_t) -> u32 {
    let mut refs = 0;
    // SAFETY: refs points to writable storage and port is a name in the current task.
    let status =
        unsafe { mach_port_get_refs(mach2::traps::mach_task_self(), port, right, &mut refs) };
    if status == mach2::kern_return::KERN_SUCCESS {
        refs
    } else {
        0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MicrophoneSessionBinding {
    pub generation: u32,
}

impl MicrophoneSessionBinding {
    pub fn new(generation: u32) -> Result<Self, MicrophoneDeviceError> {
        if generation == 0 {
            return Err(MicrophoneDeviceError::InvalidBinding);
        }
        Ok(Self { generation })
    }
}

pub trait MicrophoneDevice {
    fn write_frame(
        &mut self,
        binding: &MicrophoneSessionBinding,
        frame: &[i16; MICROPHONE_V1_FRAME_SAMPLES],
    ) -> Result<(), MicrophoneDeviceError>;

    fn clear(&mut self, binding: &MicrophoneSessionBinding) -> Result<(), MicrophoneDeviceError>;
}

#[must_use]
pub fn backend_available() -> bool {
    std::path::Path::new(DRIVER_BUNDLE).exists()
        && hal_device_published()
        && probe_service().is_ok()
}

/// Whether to advertise the microphone to a Deck, before its sign-in.
///
/// Nothing is probed when the operator turned the microphone off. Otherwise
/// the answer comes from [`BACKEND_PROBE`]: one native probe at a time, on a
/// blocking worker rather than the agent's shared session thread, its result
/// reused for a while, and a probe that hangs (a wedged Core Audio) answers
/// "unavailable" at [`BACKEND_PROBE_DEADLINE`] instead of holding the
/// connection, the other sessions' input and the watchdog's heartbeat.
pub async fn backend_available_if_enabled(
    operator_enabled: bool,
) -> Result<bool, MicrophoneDeviceError> {
    Ok(available_if_enabled(operator_enabled, &BACKEND_PROBE, backend_available).await)
}

async fn available_if_enabled(
    operator_enabled: bool,
    cache: &'static BackendProbe,
    probe: fn() -> bool,
) -> bool {
    operator_enabled && cache.available(probe).await
}

/// The shared result of the native microphone probe.
static BACKEND_PROBE: BackendProbe = BackendProbe::new();

/// How long a probe may take before the answer is "unavailable".
pub const BACKEND_PROBE_DEADLINE: Duration = Duration::from_millis(500);
/// How long an "available" answer is reused.
const BACKEND_AVAILABLE_FRESH: Duration = Duration::from_secs(10);
/// How long an "unavailable" answer is reused (a service that comes back is
/// seen soon).
const BACKEND_UNAVAILABLE_FRESH: Duration = Duration::from_secs(2);

/// A single-flight, time-bounded, cached native probe.
#[derive(Debug)]
pub struct BackendProbe {
    last: tokio::sync::Mutex<Option<(Instant, bool)>>,
    /// The native probe, supervised by [`crate::blocking::run_exclusive`]:
    /// it may outlive its deadline, and no second one starts meanwhile.
    slot: crate::blocking::BlockingSlot,
}

impl BackendProbe {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            last: tokio::sync::Mutex::const_new(None),
            slot: crate::blocking::BlockingSlot::new(),
        }
    }

    /// The cached answer while fresh; otherwise `probe` once, for every
    /// caller waiting at the time.
    pub async fn available(&'static self, probe: fn() -> bool) -> bool {
        let mut last = self.last.lock().await;
        if let Some((at, available)) = *last {
            let fresh = if available {
                BACKEND_AVAILABLE_FRESH
            } else {
                BACKEND_UNAVAILABLE_FRESH
            };
            if at.elapsed() < fresh {
                return available;
            }
        }
        // A probe still running from before (it never came back), a worker
        // that cannot start, or no answer by the deadline: unavailable.
        let probe =
            crate::blocking::run_exclusive("microphone-probe", &self.slot, |_failure| (), probe);
        let available = matches!(
            tokio::time::timeout(BACKEND_PROBE_DEADLINE, probe).await,
            Ok(Ok(true))
        );
        *last = Some((Instant::now(), available));
        available
    }
}

#[derive(Debug)]
pub struct NativeMicrophoneDevice {
    sender: mpsc::SyncSender<DeviceCommand>,
    control: mpsc::SyncSender<ControlCommand>,
    sequence: AtomicU32,
    accepting: Arc<AtomicBool>,
    token: u64,
    deadlines: DeviceDeadlines,
}

/// How long a clear and a stop may wait for the sender's acknowledgement.
#[derive(Debug, Clone, Copy)]
struct DeviceDeadlines {
    control: Duration,
    lifecycle: Duration,
}

impl DeviceDeadlines {
    const NATIVE: Self = Self {
        control: CONTROL_DEADLINE,
        lifecycle: DEVICE_LIFECYCLE_DEADLINE,
    };
}

#[derive(Debug)]
enum DeviceCommand {
    Frame(FrameMessage),
}

#[derive(Debug)]
enum ControlCommand {
    Clear(
        FrameMessage,
        mpsc::SyncSender<Result<(), MicrophoneDeviceError>>,
    ),
    Stop(mpsc::SyncSender<Result<(), MicrophoneDeviceError>>),
}

impl NativeMicrophoneDevice {
    pub fn open(binding: &MicrophoneSessionBinding) -> Result<Self, MicrophoneDeviceError> {
        let token = admit_session(binding.generation)?;
        let service_port = lookup_service()?;
        let (sender, receiver) = mpsc::sync_channel(MAILBOX_FRAMES);
        let (control, control_rx) = mpsc::sync_channel(1);
        let accepting = Arc::new(AtomicBool::new(true));
        let worker_accepting = Arc::clone(&accepting);
        let generation = binding.generation;
        std::thread::Builder::new()
            .name("arcen-microphone-sender".to_owned())
            .spawn(move || {
                device_sender(
                    service_port,
                    receiver,
                    control_rx,
                    worker_accepting,
                    generation,
                    token,
                )
            })
            .map_err(|_| MicrophoneDeviceError::WorkerFailed)?;
        Ok(Self {
            sender,
            control,
            sequence: AtomicU32::new(1),
            accepting,
            token,
            deadlines: DeviceDeadlines::NATIVE,
        })
    }

    pub async fn shutdown_wait(&mut self) -> Result<(), MicrophoneDeviceError> {
        self.accepting.store(false, Ordering::Release);
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        self.control
            .send(ControlCommand::Stop(ack_tx))
            .map_err(|_| MicrophoneDeviceError::DeviceRemoved)?;
        wait_for_ack(ack_rx, self.deadlines.lifecycle).await
    }

    /// A device with no driver, Mach service or admission token: a stand-in
    /// worker never drains frames and answers clear and stop with the
    /// scripted results, so tests can drive the native-typed ingress paths.
    /// Its acknowledgement deadlines are far longer than the native ones, so
    /// a slow test runner cannot turn a scripted reply into a timeout.
    #[cfg(test)]
    pub(crate) fn scripted_for_test(
        clear: Result<(), MicrophoneDeviceError>,
        stop: Result<(), MicrophoneDeviceError>,
    ) -> Self {
        Self::scripted_with_reply_delay(clear, stop, Duration::ZERO)
    }

    #[cfg(test)]
    fn scripted_with_reply_delay(
        clear: Result<(), MicrophoneDeviceError>,
        stop: Result<(), MicrophoneDeviceError>,
        reply_delay: Duration,
    ) -> Self {
        let (sender, frames) = mpsc::sync_channel(MAILBOX_FRAMES);
        let (control, control_rx) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let _frames = frames;
            for command in control_rx {
                std::thread::sleep(reply_delay);
                match command {
                    ControlCommand::Clear(_, ack) => {
                        let _ = ack.send(clear);
                    }
                    ControlCommand::Stop(ack) => {
                        let _ = ack.send(stop);
                        break;
                    }
                }
            }
        });
        Self {
            sender,
            control,
            sequence: AtomicU32::new(1),
            accepting: Arc::new(AtomicBool::new(true)),
            token: 1,
            deadlines: DeviceDeadlines {
                control: Duration::from_secs(60),
                lifecycle: Duration::from_secs(60),
            },
        }
    }
}

impl MicrophoneDevice for NativeMicrophoneDevice {
    fn write_frame(
        &mut self,
        binding: &MicrophoneSessionBinding,
        frame: &[i16; MICROPHONE_V1_FRAME_SAMPLES],
    ) -> Result<(), MicrophoneDeviceError> {
        if !self.accepting.load(Ordering::Acquire) {
            return Err(MicrophoneDeviceError::DeviceRemoved);
        }
        let sequence = self.sequence.fetch_add(1, Ordering::AcqRel);
        let message = frame_message(
            MACH_PORT_NULL,
            MSG_FRAME,
            sequence,
            binding.generation,
            self.token,
            frame,
        );
        self.sender
            .try_send(DeviceCommand::Frame(message))
            .map_err(|error| match error {
                mpsc::TrySendError::Full(_) => MicrophoneDeviceError::Backpressure,
                mpsc::TrySendError::Disconnected(_) => MicrophoneDeviceError::DeviceRemoved,
            })
    }

    fn clear(&mut self, binding: &MicrophoneSessionBinding) -> Result<(), MicrophoneDeviceError> {
        self.accepting.store(false, Ordering::Release);
        let silence = [0_i16; MICROPHONE_V1_FRAME_SAMPLES];
        let message = frame_message(
            MACH_PORT_NULL,
            MSG_CLEAR,
            0,
            binding.generation,
            self.token,
            &silence,
        );
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        self.control
            .send(ControlCommand::Clear(message, ack_tx))
            .map_err(|_| MicrophoneDeviceError::DeviceRemoved)?;
        ack_rx
            .recv_timeout(self.deadlines.control)
            .map_err(|_| MicrophoneDeviceError::Timeout)?
    }
}

fn device_sender(
    service_port: MachSendRight,
    receiver: mpsc::Receiver<DeviceCommand>,
    control: mpsc::Receiver<ControlCommand>,
    accepting: Arc<AtomicBool>,
    generation: u32,
    token: u64,
) {
    let mut last_heartbeat = Instant::now();
    loop {
        while let Ok(command) = control.try_recv() {
            match command {
                ControlCommand::Clear(mut message, ack) => {
                    let result =
                        send_clear_message(service_port.as_name(), &receiver, &mut message);
                    let _ = ack.send(result);
                }
                ControlCommand::Stop(ack) => {
                    accepting.store(false, Ordering::Release);
                    drain_queued_frames(&receiver);
                    let _ = ack.send(Ok(()));
                    return;
                }
            }
        }
        match receiver.recv_timeout(Duration::from_millis(5)) {
            Ok(DeviceCommand::Frame(mut message)) => {
                if !accepting.load(Ordering::Acquire) {
                    continue;
                }
                message.header.msgh_remote_port = service_port.as_name();
                let _ = send_frame_message(&mut message);
                last_heartbeat = Instant::now();
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if accepting.load(Ordering::Acquire)
                    && last_heartbeat.elapsed() >= HEARTBEAT_INTERVAL
                {
                    let mut heartbeat = frame_message(
                        service_port.as_name(),
                        MSG_HEARTBEAT,
                        0,
                        generation,
                        token,
                        &[0; MICROPHONE_V1_FRAME_SAMPLES],
                    );
                    let _ = send_frame_message(&mut heartbeat);
                    last_heartbeat = Instant::now();
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn drain_queued_frames(receiver: &mpsc::Receiver<DeviceCommand>) {
    while receiver.try_recv().is_ok() {}
}

fn send_clear_message(
    service_port: mach_port_t,
    receiver: &mpsc::Receiver<DeviceCommand>,
    message: &mut FrameMessage,
) -> Result<(), MicrophoneDeviceError> {
    drain_queued_frames(receiver);
    let reply_port = MachReceiveRight::allocate()?;
    message.header.msgh_remote_port = service_port;
    message.header.msgh_local_port = reply_port.as_name();
    message.header.msgh_bits =
        MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MAKE_SEND_ONCE);
    send_frame_message(message)?;
    let reply = receive_control_reply(reply_port.as_name(), MSG_CLEAR)?;
    if reply.generation == message.generation && reply.token == message.token {
        Ok(())
    } else {
        Err(MicrophoneDeviceError::FatalCleanup)
    }
}

async fn wait_for_ack(
    receiver: mpsc::Receiver<Result<(), MicrophoneDeviceError>>,
    deadline: Duration,
) -> Result<(), MicrophoneDeviceError> {
    let until = Instant::now() + deadline;
    loop {
        match receiver.try_recv() {
            Ok(result) => return result,
            Err(mpsc::TryRecvError::Disconnected) => {
                return Err(MicrophoneDeviceError::DeviceRemoved);
            }
            Err(mpsc::TryRecvError::Empty) => {
                if Instant::now() >= until {
                    return Err(MicrophoneDeviceError::Timeout);
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct FrameMessage {
    header: mach_msg_header_t,
    sequence: u32,
    generation: u32,
    token: u64,
    samples: [i16; MICROPHONE_V1_FRAME_SAMPLES],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FrameEnvelope {
    message: FrameMessage,
    trailer: mach_msg_audit_trailer_t,
}

fn lookup_service() -> Result<MachSendRight, MicrophoneDeviceError> {
    let service = CString::new(MACH_SERVICE).expect("static service name has no nul");
    let mut service_port = MACH_PORT_NULL;
    // SAFETY: bootstrap_port is provided by libSystem; service is a valid C string.
    let status = unsafe { bootstrap_look_up(bootstrap_port, service.as_ptr(), &mut service_port) };
    if status == mach2::kern_return::KERN_SUCCESS && service_port != MACH_PORT_NULL {
        MachSendRight::new(service_port).ok_or(MicrophoneDeviceError::DeviceUnavailable)
    } else {
        Err(MicrophoneDeviceError::DeviceUnavailable)
    }
}

/// Whether Core Audio publishes the Arcen microphone device: Core Audio is
/// serving and has loaded the driver.
#[must_use]
pub fn hal_device_published() -> bool {
    hal_device().is_some()
}

/// The Arcen microphone's Core Audio device, when Core Audio publishes it.
#[must_use]
pub fn hal_device() -> Option<u32> {
    let uid = cf_string("tech.arcen.microphone.input")?;
    let mut uid_ref = uid.as_ptr();
    let mut device = K_AUDIO_OBJECT_UNKNOWN;
    let mut translation = AudioValueTranslation {
        input_data: (&raw mut uid_ref).cast::<c_void>(),
        input_data_size: u32::try_from(size_of::<CFStringRef>()).unwrap_or(u32::MAX),
        output_data: (&raw mut device).cast::<c_void>(),
        output_data_size: u32::try_from(size_of::<AudioObjectID>()).unwrap_or(u32::MAX),
    };
    let mut size = u32::try_from(size_of::<AudioValueTranslation>()).unwrap_or(u32::MAX);
    let address = AudioObjectPropertyAddress {
        selector: K_AUDIO_HARDWARE_PROPERTY_DEVICE_FOR_UID,
        scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    // SAFETY: arguments point to valid storage and the qualifier is a retained CFStringRef.
    let status = unsafe {
        AudioObjectGetPropertyData(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            &address,
            0,
            std::ptr::null(),
            &mut size,
            (&raw mut translation).cast::<c_void>(),
        )
    };
    (status == 0 && device != K_AUDIO_OBJECT_UNKNOWN).then_some(device)
}

fn frame_message(
    remote: mach_port_t,
    id: i32,
    sequence: u32,
    generation: u32,
    token: u64,
    samples: &[i16; MICROPHONE_V1_FRAME_SAMPLES],
) -> FrameMessage {
    FrameMessage {
        header: mach_msg_header_t {
            msgh_bits: MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0),
            msgh_size: u32::try_from(size_of::<FrameMessage>()).unwrap_or(u32::MAX),
            msgh_remote_port: remote,
            msgh_local_port: MACH_PORT_NULL,
            msgh_voucher_port: MACH_PORT_NULL,
            msgh_id: id,
        },
        sequence,
        generation,
        token,
        samples: *samples,
    }
}

fn send_frame_message(message: &mut FrameMessage) -> Result<(), MicrophoneDeviceError> {
    // SAFETY: message is a fixed-size initialized Mach message with a send right destination.
    let status = unsafe {
        mach_msg(
            &mut message.header,
            MACH_SEND_MSG | MACH_SEND_TIMEOUT,
            message.header.msgh_size,
            0,
            MACH_PORT_NULL,
            MACH_SEND_DEADLINE_MS,
            MACH_PORT_NULL,
        )
    };
    if status == MACH_MSG_SUCCESS {
        mark_moved_rights_consumed(&mut message.header);
        Ok(())
    } else if status == mach2::message::MACH_SEND_TIMED_OUT {
        destroy_returned_rights(&mut message.header);
        Err(MicrophoneDeviceError::Backpressure)
    } else {
        destroy_returned_rights(&mut message.header);
        Err(MicrophoneDeviceError::DeviceRemoved)
    }
}

fn remote_disposition(bits: u32) -> u32 {
    bits & 0xff
}

fn local_disposition(bits: u32) -> u32 {
    (bits >> 8) & 0xff
}

fn mark_moved_rights_consumed(header: &mut mach_msg_header_t) {
    let remote = remote_disposition(header.msgh_bits);
    if remote == u32::try_from(MACH_MSG_TYPE_MOVE_SEND_ONCE).unwrap()
        || remote == u32::try_from(MACH_MSG_TYPE_MOVE_SEND).unwrap()
    {
        header.msgh_remote_port = MACH_PORT_NULL;
    }
    let local = local_disposition(header.msgh_bits);
    if local == u32::try_from(MACH_MSG_TYPE_MOVE_SEND_ONCE).unwrap()
        || local == u32::try_from(MACH_MSG_TYPE_MOVE_SEND).unwrap()
    {
        header.msgh_local_port = MACH_PORT_NULL;
    }
}

fn destroy_returned_rights(header: &mut mach_msg_header_t) {
    release_returned_local_right(header);
    // SAFETY: on send failure the kernel leaves any returned rights represented by the
    // message header/body. mach_msg_destroy understands the returned dispositions.
    unsafe { mach_msg_destroy(header) };
    header.msgh_remote_port = MACH_PORT_NULL;
    header.msgh_local_port = MACH_PORT_NULL;
}

fn release_returned_local_right(header: &mut mach_msg_header_t) {
    let local = header.msgh_local_port;
    if local == MACH_PORT_NULL {
        return;
    }
    let disposition = local_disposition(header.msgh_bits);
    let owns_local = disposition == u32::try_from(MACH_MSG_TYPE_MOVE_SEND).unwrap()
        || disposition == u32::try_from(MACH_MSG_TYPE_MOVE_SEND_ONCE).unwrap();
    if owns_local {
        // SAFETY: the failed send returned an owned local send/send-once right.
        unsafe {
            let _ = mach2::mach_port::mach_port_deallocate(mach2::traps::mach_task_self(), local);
        }
        header.msgh_local_port = MACH_PORT_NULL;
    }
}

/// Receives the service's or the driver's reply to `id` on `receive_port`
/// through the one validated receive path ([`receive_sender_reply`]): only
/// the expected simple, full-size reply is accepted, and whatever was
/// received is destroyed, accepted or not.
fn receive_control_reply(
    receive_port: mach_port_t,
    expected_id: i32,
) -> Result<FrameMessage, MicrophoneDeviceError> {
    receive_sender_reply(receive_port, expected_id).map(|(message, _)| message)
}

fn request_control_message(
    id: i32,
    generation: u32,
) -> Result<FrameMessage, MicrophoneDeviceError> {
    let service_port = lookup_service()?;
    let receive_port = MachReceiveRight::allocate()?;
    let mut request = FrameMessage {
        header: mach_msg_header_t {
            msgh_bits: MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MAKE_SEND_ONCE),
            msgh_size: if id == MSG_ADMIT_SESSION {
                u32::try_from(size_of::<FrameMessage>()).unwrap_or(u32::MAX)
            } else {
                u32::try_from(size_of::<mach_msg_header_t>()).unwrap_or(u32::MAX)
            },
            msgh_remote_port: service_port.as_name(),
            msgh_local_port: receive_port.as_name(),
            msgh_voucher_port: MACH_PORT_NULL,
            msgh_id: id,
        },
        sequence: 0,
        generation,
        token: 0,
        samples: [0; MICROPHONE_V1_FRAME_SAMPLES],
    };
    // SAFETY: request is initialized and carries a send-once reply port.
    let sent = unsafe {
        mach_msg(
            &mut request.header,
            MACH_SEND_MSG | MACH_SEND_TIMEOUT,
            request.header.msgh_size,
            0,
            MACH_PORT_NULL,
            MACH_PROBE_DEADLINE_MS,
            MACH_PORT_NULL,
        )
    };
    if sent != MACH_MSG_SUCCESS {
        return Err(MicrophoneDeviceError::DeviceUnavailable);
    }
    receive_control_reply(receive_port.as_name(), id)
}

fn probe_service() -> Result<(), MicrophoneDeviceError> {
    let reply = request_control_message(MSG_PROBE, 0)?;
    if reply.generation == 1 {
        Ok(())
    } else {
        Err(MicrophoneDeviceError::DeviceUnavailable)
    }
}

fn admit_session(generation: u32) -> Result<u64, MicrophoneDeviceError> {
    if generation == 0 {
        return Err(MicrophoneDeviceError::InvalidBinding);
    }
    let reply = request_control_message(MSG_ADMIT_SESSION, generation)?;
    if reply.generation == generation && reply.token != 0 {
        Ok(reply.token)
    } else {
        Err(MicrophoneDeviceError::AccessDenied)
    }
}

#[derive(Debug)]
pub struct MicrophoneHub {
    driver_port: Arc<Mutex<Option<MachSendRight>>>,
}

impl MicrophoneHub {
    pub fn start() -> Result<Self, MicrophoneDeviceError> {
        let service = CString::new(MACH_SERVICE).expect("static service name has no nul");
        let mut receive_port = MACH_PORT_NULL;
        // SAFETY: bootstrap check-in is the documented LaunchDaemon MachServices receive-port path.
        let status =
            unsafe { bootstrap_check_in(bootstrap_port, service.as_ptr(), &mut receive_port) };
        if status != mach2::kern_return::KERN_SUCCESS || receive_port == MACH_PORT_NULL {
            return Err(MicrophoneDeviceError::DeviceUnavailable);
        }
        let driver_port = Arc::new(Mutex::new(None));
        let worker_driver = Arc::clone(&driver_port);
        std::thread::Builder::new()
            .name("arcen-microphone-hub".to_owned())
            .spawn(move || hub_thread(receive_port, worker_driver))
            .map_err(|_| MicrophoneDeviceError::WorkerFailed)?;
        Ok(Self { driver_port })
    }

    #[must_use]
    pub fn driver_connected(&self) -> bool {
        self.driver_port.lock().is_ok_and(|guard| guard.is_some())
    }
}

fn mach_round_msg(size: usize) -> usize {
    (size + 3) & !3
}

#[derive(Clone, Copy)]
struct ReceivedFrame {
    message: FrameMessage,
    audit: audit_token_t,
}

fn dispose_received_rights(message: &mut FrameMessage) {
    // SAFETY: message was received from mach_msg and may still own carried rights.
    unsafe { mach_msg_destroy(&mut message.header) };
    message.header.msgh_remote_port = MACH_PORT_NULL;
    message.header.msgh_local_port = MACH_PORT_NULL;
}

/// A Mach receive buffer of `N` bytes, aligned for the message header the
/// kernel writes at its start.
///
/// A `[u8; N]` guarantees alignment 1 only, so handing its pointer to
/// `mach_msg` as a header, or building a `&mut mach_msg_header_t` over it
/// for `mach_msg_destroy`, relied on whatever the stack happened to give.
/// Parsing still reads the bytes unaligned; the kernel call and the
/// rejected-message cleanup use [`Self::header`], which is aligned.
#[repr(C, align(8))]
struct ReceiveEnvelope<const N: usize> {
    bytes: [u8; N],
}

const _: () = assert!(align_of::<ReceiveEnvelope<0>>() >= align_of::<mach_msg_header_t>());

/// The hub's receive buffer: the largest message plus its audit trailer.
type HubReceiveEnvelope =
    ReceiveEnvelope<{ size_of::<FrameMessage>() + size_of::<mach_msg_audit_trailer_t>() + 8 }>;

impl<const N: usize> ReceiveEnvelope<N> {
    const fn new() -> Self {
        Self { bytes: [0; N] }
    }

    fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    fn len_u32(&self) -> u32 {
        u32::try_from(self.bytes.len()).unwrap_or(u32::MAX)
    }

    /// The start of the buffer as the header `mach_msg` receives into.
    fn header(&mut self) -> *mut mach_msg_header_t {
        self.bytes.as_mut_ptr().cast::<mach_msg_header_t>()
    }
}

fn dispose_received_buffer<const N: usize>(envelope: &mut ReceiveEnvelope<N>) {
    if N < size_of::<mach_msg_header_t>() {
        return;
    }
    // SAFETY: the envelope is aligned for a header (`ReceiveEnvelope`), at
    // least header-sized, and starts with the header mach_msg wrote; the
    // reference covers the original received buffer, descriptors included.
    let header = unsafe { &mut *envelope.header() };
    // SAFETY: header points into the original received message buffer, including any descriptors.
    unsafe { mach_msg_destroy(header) };
    header.msgh_remote_port = MACH_PORT_NULL;
    header.msgh_local_port = MACH_PORT_NULL;
}

fn take_remote_send_right(message: &mut FrameMessage) -> Option<MachSendRight> {
    let port = message.header.msgh_remote_port;
    message.header.msgh_remote_port = MACH_PORT_NULL;
    MachSendRight::new(port)
}

fn replace_driver_port(
    driver_port: &Arc<Mutex<Option<MachSendRight>>>,
    replacement: MachSendRight,
) {
    if let Ok(mut guard) = driver_port.lock() {
        *guard = Some(replacement);
    }
}

fn parse_received_frame(buffer: &[u8]) -> Option<ReceivedFrame> {
    if buffer.len() < size_of::<mach_msg_header_t>() {
        return None;
    }
    // SAFETY: buffer has enough bytes for a Mach header; unaligned read avoids alignment assumptions.
    let header = unsafe { buffer.as_ptr().cast::<mach_msg_header_t>().read_unaligned() };
    let msg_size = usize::try_from(header.msgh_size).ok()?;
    let header_size = size_of::<mach_msg_header_t>();
    let frame_size = size_of::<FrameMessage>();
    if msg_size != header_size && msg_size != frame_size {
        return None;
    }
    let trailer_offset = mach_round_msg(msg_size);
    let trailer_end = trailer_offset.checked_add(size_of::<mach_msg_audit_trailer_t>())?;
    if trailer_end > buffer.len() {
        return None;
    }
    // SAFETY: bounds checked above and unaligned read avoids stack buffer alignment assumptions.
    let trailer = unsafe {
        buffer
            .as_ptr()
            .add(trailer_offset)
            .cast::<mach_msg_audit_trailer_t>()
            .read_unaligned()
    };
    if usize::try_from(trailer.msgh_trailer_size).ok()? < size_of::<mach_msg_audit_trailer_t>() {
        return None;
    }
    let mut message = FrameMessage {
        header,
        sequence: 0,
        generation: 0,
        token: 0,
        samples: [0; MICROPHONE_V1_FRAME_SAMPLES],
    };
    if msg_size == frame_size {
        // SAFETY: frame-sized message bounds checked above.
        message = unsafe { buffer.as_ptr().cast::<FrameMessage>().read_unaligned() };
    }
    Some(ReceivedFrame {
        message,
        audit: trailer.msgh_audit,
    })
}

fn valid_hub_message(message: &FrameMessage) -> bool {
    let header_size = u32::try_from(size_of::<mach_msg_header_t>()).unwrap_or(u32::MAX);
    let frame_size = u32::try_from(size_of::<FrameMessage>()).unwrap_or(u32::MAX);
    if (message.header.msgh_bits & mach2::message::MACH_MSGH_BITS_COMPLEX) != 0 {
        return false;
    }
    match message.header.msgh_id {
        MSG_REGISTER_DRIVER | MSG_PROBE | MSG_AGENT_HELLO => {
            message.header.msgh_size == header_size
        }
        MSG_FRAME | MSG_CLEAR | MSG_ADMIT_SESSION | MSG_HEARTBEAT | MSG_AGENT_PROOF
        | MSG_HID_GRANT | MSG_HID_PROOF => message.header.msgh_size == frame_size,
        _ => false,
    }
}

/// The sender's effective user, read by the shared audit-token layout.
fn audit_euid(token: audit_token_t) -> libc::uid_t {
    AuditToken::from_words(token.val).euid()
}

/// The sender's process id (`-1`, which names no process, if it does not
/// fit).
fn audit_pid(token: audit_token_t) -> libc::pid_t {
    libc::pid_t::try_from(AuditToken::from_words(token.val).pid()).unwrap_or(-1)
}

fn pid_path(pid: libc::pid_t) -> Option<String> {
    let mut buffer = [0_i8; 4096];
    // SAFETY: buffer is valid writable memory and proc_pidpath writes at most its size.
    let length = unsafe {
        proc_pidpath(
            pid,
            buffer.as_mut_ptr().cast(),
            u32::try_from(buffer.len()).ok()?,
        )
    };
    if length <= 0 {
        return None;
    }
    // SAFETY: proc_pidpath returned a positive length and NUL-terminates the buffer on success.
    Some(
        unsafe { CStr::from_ptr(buffer.as_ptr()) }
            .to_string_lossy()
            .into_owned(),
    )
}

fn authorize_driver(token: audit_token_t) -> bool {
    let euid = audit_euid(token);
    let pid = audit_pid(token);
    let coreaudiod_uid = user_id("_coreaudiod");
    if euid == coreaudiod_uid {
        return true;
    }
    if euid != 0 {
        return false;
    }
    pid_path(pid)
        .is_some_and(|path| path == "/usr/sbin/coreaudiod" || path.ends_with("/coreaudiod"))
}

fn cf_string(value: &str) -> Option<CfRef> {
    let value = CString::new(value).ok()?;
    // SAFETY: value is a valid NUL-terminated UTF-8 C string.
    CfRef::new(unsafe {
        CFStringCreateWithCString(std::ptr::null(), value.as_ptr(), K_CF_STRING_ENCODING_UTF8)
    })
}

fn sec_requirement(requirement: &str) -> Option<CfRef> {
    let text = cf_string(requirement)?;
    let mut raw = std::ptr::null();
    // SAFETY: text is a CFString and raw points to writable storage for a retained requirement.
    let status = unsafe { SecRequirementCreateWithString(text.as_ptr(), 0, &mut raw) };
    (status == 0).then(|| CfRef::new(raw)).flatten()
}

fn release_requirement(identifier: &str) -> Option<CfRef> {
    sec_requirement(&arcen_identity::code_identity::release_requirement(
        identifier,
        ARCEN_RELEASE_TEAM_ID,
    )?)
}

fn sec_code_for_audit_token(token: audit_token_t) -> Option<CfRef> {
    let audit_bytes = &token as *const audit_token_t;
    // SAFETY: audit_bytes points to a live audit_token_t for the duration of CFDataCreate.
    let audit_data = CfRef::new(unsafe {
        CFDataCreate(
            std::ptr::null(),
            audit_bytes.cast::<u8>(),
            CFIndex::try_from(size_of::<audit_token_t>()).ok()?,
        )
    })?;
    let mut keys = [unsafe { kSecGuestAttributeAudit }.cast::<c_void>()];
    let mut values = [audit_data.as_ptr()];
    // SAFETY: key/value arrays hold one valid CF key and one CFData value.
    let attributes = CfRef::new(unsafe {
        CFDictionaryCreate(
            std::ptr::null(),
            keys.as_mut_ptr(),
            values.as_mut_ptr(),
            1,
            (&raw const kCFTypeDictionaryKeyCallBacks).cast::<c_void>(),
            (&raw const kCFTypeDictionaryValueCallBacks).cast::<c_void>(),
        )
    })?;
    let mut code = std::ptr::null();
    // SAFETY: attributes is a CFDictionary containing kSecGuestAttributeAudit; code is writable.
    let status = unsafe {
        SecCodeCopyGuestWithAttributes(std::ptr::null(), attributes.as_ptr(), 0, &mut code)
    };
    (status == 0).then(|| CfRef::new(code)).flatten()
}

fn code_satisfies(code: &CfRef, requirement: &CfRef) -> bool {
    // SAFETY: both arguments are valid Security framework objects retained by CfRef.
    unsafe { SecCodeCheckValidity(code.as_ptr(), 0, requirement.as_ptr()) == 0 }
}

fn release_authorized_code(code: &CfRef) -> bool {
    [PIER_BUNDLE_ID, AGENT_BUNDLE_ID]
        .into_iter()
        .filter_map(release_requirement)
        .any(|requirement| code_satisfies(code, &requirement))
}

#[cfg(debug_assertions)]
fn debug_authorized_current_build(code: &CfRef) -> bool {
    let mut current = std::ptr::null();
    // SAFETY: current points to writable storage for a retained SecCodeRef.
    if unsafe { SecCodeCopySelf(0, &mut current) } != 0 {
        return false;
    }
    let Some(current) = CfRef::new(current) else {
        return false;
    };
    let mut requirement = std::ptr::null();
    // SAFETY: current is a valid SecCodeRef and requirement is writable.
    if unsafe { SecCodeCopyDesignatedRequirement(current.as_ptr(), 0, &mut requirement) } != 0 {
        return false;
    }
    let Some(requirement) = CfRef::new(requirement) else {
        return false;
    };
    code_satisfies(code, &requirement)
}

#[cfg(not(debug_assertions))]
fn debug_authorized_current_build(_code: &CfRef) -> bool {
    false
}

/// Whether the process behind `token` is the Arcen Agent Helper as Arcen
/// signs it for release: the check is bound to that exact process (its
/// audit token), not to a pid that could be reused (#712 R5-06).
pub(crate) fn release_signed_agent(token: audit_token_t) -> bool {
    sec_code_for_audit_token(token).is_some_and(|code| {
        release_requirement(AGENT_BUNDLE_ID)
            .is_some_and(|requirement| code_satisfies(&code, &requirement))
    })
}

/// Whether the process behind `token` is the Pier's own executable as
/// Arcen signs it for release: the `hid-injector` child (#777).
fn release_signed_pier(token: audit_token_t) -> bool {
    sec_code_for_audit_token(token).is_some_and(|code| {
        release_requirement(PIER_BUNDLE_ID)
            .is_some_and(|requirement| code_satisfies(&code, &requirement))
    })
}

/// `kSecCSSigningInformation`: include the certificates and team.
const SIGNING_INFORMATION: SecCSFlags = 1 << 1;
/// `errSecCSUnsigned`: the code carries no signature at all.
const ERR_SEC_CS_UNSIGNED: OSStatus = -67062;

/// The team `code` is signed by: `Ok(None)` when it is unsigned or ad hoc,
/// `Err` when its signing information cannot be read.
fn signing_team(code: &CfRef) -> Result<Option<String>, ()> {
    let mut raw = std::ptr::null();
    // SAFETY: code is a live SecCodeRef; raw receives a retained CFDictionary.
    let status =
        unsafe { SecCodeCopySigningInformation(code.as_ptr(), SIGNING_INFORMATION, &mut raw) };
    if status == ERR_SEC_CS_UNSIGNED {
        return Ok(None);
    }
    if status != 0 {
        return Err(());
    }
    let information = CfRef::new(raw).ok_or(())?;
    // SAFETY: a CFDictionary and an immutable framework key; the value is
    // borrowed (Get rule) from `information`, which outlives its use.
    let team = unsafe { CFDictionaryGetValue(information.as_ptr(), kSecCodeInfoTeamIdentifier) };
    if team.is_null() {
        return Ok(None);
    }
    // SAFETY: team is a live CF object borrowed from `information`.
    if unsafe { CFGetTypeID(team) != CFStringGetTypeID() } {
        return Err(());
    }
    let mut buffer = [0_u8; 256];
    let size = CFIndex::try_from(buffer.len()).map_err(|_| ())?;
    // SAFETY: team is a CFString; buffer is writable for `size` bytes.
    if !unsafe { CFStringGetCString(team, buffer.as_mut_ptr(), size, K_CF_STRING_ENCODING_UTF8) } {
        return Err(());
    }
    CStr::from_bytes_until_nul(&buffer)
        .ok()
        .and_then(|team| team.to_str().ok())
        .map(|team| Some(team.to_owned()))
        .ok_or(())
}

/// What this process's own signature says for the program Arcen signs for
/// release as `identifier` ([`crate::hid_grant::SelfSignature::classify`]).
fn self_signature_for(identifier: &str) -> crate::hid_grant::SelfSignature {
    use crate::hid_grant::SelfSignature;
    let mut current = std::ptr::null();
    // SAFETY: current points to writable storage for a retained SecCodeRef.
    if unsafe { SecCodeCopySelf(0, &mut current) } != 0 {
        return SelfSignature::Unverified;
    }
    let Some(current) = CfRef::new(current) else {
        return SelfSignature::Unverified;
    };
    let team = signing_team(&current);
    SelfSignature::classify(
        code_check(&current, release_requirement(identifier)),
        code_check(
            &current,
            sec_requirement(crate::hid_grant::DEVELOPER_ID_REQUIREMENT),
        ),
        team.as_ref().map(Option::as_deref).map_err(|_| ()),
    )
}

/// `errSecCSReqFailed`: valid code that does not satisfy a requirement.
const ERR_SEC_CS_REQ_FAILED: OSStatus = -67050;

fn code_check(code: &CfRef, requirement: Option<CfRef>) -> crate::hid_grant::Check {
    use crate::hid_grant::Check;
    let Some(requirement) = requirement else {
        return Check::Failed;
    };
    // SAFETY: both arguments are valid Security framework objects retained by CfRef.
    match unsafe { SecCodeCheckValidity(code.as_ptr(), 0, requirement.as_ptr()) } {
        0 => Check::Satisfied,
        ERR_SEC_CS_REQ_FAILED => Check::NotSatisfied,
        _ => Check::Failed,
    }
}

/// What this process's signature says, as the Pier's own executable.
pub fn self_signature() -> crate::hid_grant::SelfSignature {
    self_signature_for(PIER_BUNDLE_ID)
}

/// What this process's signature says, as the Agent Helper.
pub fn self_signature_agent() -> crate::hid_grant::SelfSignature {
    self_signature_for(AGENT_BUNDLE_ID)
}

fn authorize_pier(token: audit_token_t) -> bool {
    sec_code_for_audit_token(token)
        .is_some_and(|code| release_authorized_code(&code) || debug_authorized_current_build(&code))
}

fn user_id(name: &str) -> libc::uid_t {
    let Ok(name) = CString::new(name) else {
        return u32::MAX;
    };
    // SAFETY: getpwnam accepts a NUL-terminated username and returns process-global static storage.
    let entry = unsafe { libc::getpwnam(name.as_ptr()) };
    if entry.is_null() {
        return u32::MAX;
    }
    // SAFETY: entry is non-null and points to a passwd struct owned by libc.
    unsafe { (*entry).pw_uid }
}

fn mint_token() -> u64 {
    let mut bytes = [0_u8; 8];
    if getrandom::getrandom(&mut bytes).is_ok() {
        let token = u64::from_le_bytes(bytes);
        if token != 0 {
            return token;
        }
    }
    u64::from(TOKEN_COUNTER.fetch_add(1, Ordering::AcqRel)).max(1)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SessionOwner {
    generation: u32,
    audit: audit_token_t,
}

/// An admitted session.
///
/// Admitted only for a sender whose code signature passed
/// [`authorize_pier`], and owned by that sender's exact audit token, which
/// names its process and exec (pid and pid version). Its frames are not
/// re-checked against the signing requirement each time: that built
/// Security objects and validated code on the forwarding thread for every
/// audio frame. The owner, token, generation and lease are checked on every
/// frame; the signature again once a lease ([`SESSION_LEASE`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ActiveSession {
    owner: SessionOwner,
    token: u64,
    last_seen: Instant,
    /// When the owner's code signature was last verified.
    signature_checked: Instant,
}

impl ActiveSession {
    fn admits(self, owner: SessionOwner) -> bool {
        self.owner.audit == owner.audit
    }

    fn owns(self, owner: SessionOwner, token: u64) -> bool {
        self.owner == owner && self.token != 0 && self.token == token
    }

    fn signature_check_due(self, now: Instant) -> bool {
        now.duration_since(self.signature_checked) >= SESSION_LEASE
    }
}

/// Re-verifies the active session owner's code signature when a lease has
/// passed since it was last verified (`authorized` runs the check), and
/// revokes the session when it no longer passes. Returns whether the
/// session still stands.
fn reverify_active_session(
    active: &mut Option<ActiveSession>,
    now: Instant,
    authorized: impl FnOnce() -> bool,
) -> bool {
    let Some(session) = active.as_mut() else {
        return false;
    };
    if !session.signature_check_due(now) {
        return true;
    }
    if authorized() {
        session.signature_checked = now;
        true
    } else {
        *active = None;
        false
    }
}

fn admit_active_session(
    active: &mut Option<ActiveSession>,
    owner: SessionOwner,
    now: Instant,
) -> Option<u64> {
    revoke_expired_session(active, now);
    if owner.generation == 0 {
        return None;
    }
    if active.is_some_and(|session| !session.admits(owner)) {
        return None;
    }
    let token = mint_token();
    *active = Some(ActiveSession {
        owner,
        token,
        last_seen: now,
        signature_checked: now,
    });
    Some(token)
}

fn active_session_allows(
    active: &mut Option<ActiveSession>,
    owner: SessionOwner,
    token: u64,
    now: Instant,
) -> bool {
    revoke_expired_session(active, now);
    let Some(session) = active.as_mut() else {
        return false;
    };
    if session.owns(owner, token) {
        session.last_seen = now;
        true
    } else {
        false
    }
}

fn revoke_active_session(active: &mut Option<ActiveSession>, owner: SessionOwner, token: u64) {
    if active.is_some_and(|session| session.owns(owner, token)) {
        *active = None;
    }
}

fn revoke_expired_session(active: &mut Option<ActiveSession>, now: Instant) -> bool {
    if active.is_some_and(|session| now.duration_since(session.last_seen) >= SESSION_LEASE) {
        *active = None;
        true
    } else {
        false
    }
}

fn control_reply(
    request: &FrameMessage,
    id: i32,
    generation: u32,
    token: u64,
) -> Option<FrameMessage> {
    let reply_port = request.header.msgh_remote_port;
    if reply_port == MACH_PORT_NULL {
        return None;
    }
    let mut reply = frame_message(
        reply_port,
        id,
        0,
        generation,
        token,
        &[0; MICROPHONE_V1_FRAME_SAMPLES],
    );
    reply.header.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_MOVE_SEND_ONCE, 0);
    reply.header.msgh_size = u32::try_from(size_of::<FrameMessage>()).unwrap_or(u32::MAX);
    Some(reply)
}

fn clear_driver_without_ack(driver_port: &Arc<Mutex<Option<MachSendRight>>>) -> bool {
    let Ok(mut guard) = driver_port.lock() else {
        return false;
    };
    let Some(destination) = guard.as_ref().map(MachSendRight::as_name) else {
        return false;
    };
    let mut clear = frame_message(
        destination,
        MSG_CLEAR,
        0,
        0,
        0,
        &[0; MICROPHONE_V1_FRAME_SAMPLES],
    );
    if send_frame_message(&mut clear).is_ok() {
        true
    } else {
        *guard = None;
        false
    }
}

fn hub_thread(receive_port: mach_port_t, driver_port: Arc<Mutex<Option<MachSendRight>>>) {
    let mut active_session: Option<ActiveSession> = None;
    loop {
        if revoke_expired_session(&mut active_session, Instant::now()) {
            let _ = clear_driver_without_ack(&driver_port);
        }
        let mut buffer = HubReceiveEnvelope::new();
        let capacity = buffer.len_u32();
        // SAFETY: the envelope is writable, header-aligned, and large enough
        // for the largest message plus audit trailer.
        let status = unsafe {
            mach_msg(
                buffer.header(),
                MACH_RCV_MSG | MACH_RCV_TRAILER_AUDIT_OPTIONS,
                0,
                capacity,
                receive_port,
                0,
                MACH_PORT_NULL,
            )
        };
        let Some(received) = parse_received_frame(buffer.as_bytes()) else {
            if holds_received_message(status) {
                dispose_received_buffer(&mut buffer);
            }
            continue;
        };
        if status != MACH_MSG_SUCCESS || !valid_hub_message(&received.message) {
            dispose_received_buffer(&mut buffer);
            continue;
        }
        let audit = received.audit;
        let mut message = received.message;
        match message.header.msgh_id {
            MSG_REGISTER_DRIVER => {
                if authorize_driver(audit) {
                    if let Some(replacement) = take_remote_send_right(&mut message) {
                        replace_driver_port(&driver_port, replacement);
                    }
                } else {
                    dispose_received_rights(&mut message);
                }
            }
            MSG_FRAME | MSG_CLEAR | MSG_HEARTBEAT => {
                let owner = SessionOwner {
                    generation: message.generation,
                    audit,
                };
                let now = Instant::now();
                // Exactly the audit token admitted after its signature
                // passed, so the signature is re-checked once a lease, not
                // per frame (`ActiveSession`).
                if !active_session_allows(&mut active_session, owner, message.token, now) {
                    dispose_received_rights(&mut message);
                    continue;
                }
                if !reverify_active_session(&mut active_session, now, || authorize_pier(audit)) {
                    let _ = clear_driver_without_ack(&driver_port);
                    dispose_received_rights(&mut message);
                    continue;
                }
                if message.header.msgh_id == MSG_HEARTBEAT {
                    dispose_received_rights(&mut message);
                    continue;
                }
                if message.header.msgh_id == MSG_CLEAR {
                    revoke_active_session(&mut active_session, owner, message.token);
                }
                let mut forwarded = false;
                if let Ok(mut guard) = driver_port.lock()
                    && let Some(destination) = guard.as_ref().map(MachSendRight::as_name)
                {
                    let reply_port = message.header.msgh_remote_port;
                    message.header.msgh_bits =
                        if message.header.msgh_id == MSG_CLEAR && reply_port != MACH_PORT_NULL {
                            MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MOVE_SEND_ONCE)
                        } else {
                            MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0)
                        };
                    message.header.msgh_remote_port = destination;
                    message.header.msgh_local_port = if message.header.msgh_id == MSG_CLEAR {
                        reply_port
                    } else {
                        MACH_PORT_NULL
                    };
                    forwarded = send_frame_message(&mut message).is_ok();
                    if !forwarded {
                        message.header.msgh_remote_port = MACH_PORT_NULL;
                        *guard = None;
                    }
                }
                if !forwarded {
                    dispose_received_rights(&mut message);
                }
            }
            MSG_PROBE => {
                if !authorize_pier(audit) {
                    dispose_received_rights(&mut message);
                    continue;
                }
                let live = driver_port.lock().is_ok_and(|guard| guard.is_some());
                if let Some(mut reply) = control_reply(&message, MSG_PROBE, u32::from(live), 0) {
                    let _ = send_frame_message(&mut reply);
                }
            }
            MSG_ADMIT_SESSION => {
                if !authorize_pier(audit) {
                    dispose_received_rights(&mut message);
                    continue;
                }
                if revoke_expired_session(&mut active_session, Instant::now()) {
                    let _ = clear_driver_without_ack(&driver_port);
                }
                let live = driver_port.lock().is_ok_and(|guard| guard.is_some());
                let token = if live {
                    admit_active_session(
                        &mut active_session,
                        SessionOwner {
                            generation: message.generation,
                            audit,
                        },
                        Instant::now(),
                    )
                    .unwrap_or(0)
                } else {
                    0
                };
                let generation = if token == 0 { 0 } else { message.generation };
                if let Some(mut reply) =
                    control_reply(&message, MSG_ADMIT_SESSION, generation, token)
                {
                    let _ = send_frame_message(&mut reply);
                }
            }
            MSG_AGENT_HELLO => {
                if let Some(mut reply) = control_reply(&message, MSG_AGENT_HELLO, 1, 0) {
                    let _ = send_frame_message(&mut reply);
                } else {
                    dispose_received_rights(&mut message);
                }
            }
            MSG_HID_GRANT => {
                // Only the release-signed Agent Helper, for an attachment
                // the service holds for its own account (#777).
                let nonce = if release_signed_agent(audit) {
                    crate::hid_grant::issue(message.token, audit_euid(audit))
                } else {
                    None
                };
                if let Some(mut reply) = grant_reply(&message, nonce) {
                    let _ = send_frame_message(&mut reply);
                } else {
                    dispose_received_rights(&mut message);
                }
            }
            MSG_HID_PROOF => {
                // Only the release-signed Pier executable, the child that
                // publishes devices, proves a grant (#777).
                let accepted = release_signed_pier(audit)
                    && crate::hid_grant::redeem(
                        nonce_from_message(&message),
                        attachment_from_words(&message.samples),
                        audit_euid(audit),
                    );
                if let Some(mut reply) =
                    control_reply(&message, MSG_HID_PROOF, u32::from(accepted), 0)
                {
                    let _ = send_frame_message(&mut reply);
                } else {
                    dispose_received_rights(&mut message);
                }
            }
            MSG_AGENT_PROOF => {
                // The kernel names the sender in the trailer, at send time:
                // only the release-signed Agent Helper's own proof counts.
                let recorded = release_signed_agent(audit)
                    && crate::agent_identity::record_proof(
                        nonce_from_message(&message),
                        audit_euid(audit),
                    );
                if let Some(mut reply) =
                    control_reply(&message, MSG_AGENT_PROOF, u32::from(recorded), 0)
                {
                    let _ = send_frame_message(&mut reply);
                } else {
                    dispose_received_rights(&mut message);
                }
            }
            _ => {}
        }
    }
}

/// The nonce an agent's proof carries: its 16 bytes in the message's
/// `token` (first 8), `sequence` and `generation` fields.
fn nonce_from_message(message: &FrameMessage) -> arcen_session::agent_relay::IdentityNonce {
    let mut bytes = [0_u8; 16];
    bytes[..8].copy_from_slice(&message.token.to_le_bytes());
    bytes[8..12].copy_from_slice(&message.sequence.to_le_bytes());
    bytes[12..].copy_from_slice(&message.generation.to_le_bytes());
    arcen_session::agent_relay::IdentityNonce::from_bytes(bytes)
}

/// The message fields that carry `nonce` ([`nonce_from_message`]).
fn nonce_fields(nonce: arcen_session::agent_relay::IdentityNonce) -> (u64, u32, u32) {
    let bytes = nonce.to_bytes();
    let mut token = [0_u8; 8];
    token.copy_from_slice(&bytes[..8]);
    let mut sequence = [0_u8; 4];
    sequence.copy_from_slice(&bytes[8..12]);
    let mut generation = [0_u8; 4];
    generation.copy_from_slice(&bytes[12..]);
    (
        u64::from_le_bytes(token),
        u32::from_le_bytes(sequence),
        u32::from_le_bytes(generation),
    )
}

/// The reply to [`MSG_HID_GRANT`]: the nonce in the fields that carry one,
/// and `samples[0]` 1 when it was issued.
fn grant_reply(
    request: &FrameMessage,
    nonce: Option<arcen_session::agent_relay::IdentityNonce>,
) -> Option<FrameMessage> {
    let mut reply = control_reply(request, MSG_HID_GRANT, 0, 0)?;
    if let Some(nonce) = nonce {
        (reply.token, reply.sequence, reply.generation) = nonce_fields(nonce);
        reply.samples[0] = 1;
    }
    Some(reply)
}

/// An attachment id as the first four sample words of a message.
fn attachment_words(attachment: u64) -> [i16; 4] {
    let bytes = attachment.to_le_bytes();
    let mut words = [0_i16; 4];
    for (word, pair) in words.iter_mut().zip(bytes.chunks_exact(2)) {
        *word = i16::from_le_bytes([pair[0], pair[1]]);
    }
    words
}

/// The attachment id [`attachment_words`] put in `samples`.
fn attachment_from_words(samples: &[i16; MICROPHONE_V1_FRAME_SAMPLES]) -> u64 {
    let mut bytes = [0_u8; 8];
    for (pair, word) in bytes.chunks_exact_mut(2).zip(&samples[..4]) {
        pair.copy_from_slice(&word.to_le_bytes());
    }
    u64::from_le_bytes(bytes)
}

/// Whether the process behind `token` is the Pier service as Arcen signs it
/// for release, running as the service account.
fn genuine_service(token: audit_token_t) -> bool {
    audit_euid(token) == user_id("_arcen")
        && sec_code_for_audit_token(token).is_some_and(|code| {
            release_requirement(PIER_BUNDLE_ID)
                .is_some_and(|requirement| code_satisfies(&code, &requirement))
        })
}

/// Sends `id` with a reply port to `service` and returns the reply and the
/// audit token the kernel recorded for whoever sent it.
fn request_with_sender(
    service: &MachSendRight,
    id: i32,
    fields: (u64, u32, u32),
    words: [i16; 4],
    full_size: bool,
) -> Result<(FrameMessage, audit_token_t), MicrophoneDeviceError> {
    let receive_port = MachReceiveRight::allocate()?;
    let (token, sequence, generation) = fields;
    let mut samples = [0; MICROPHONE_V1_FRAME_SAMPLES];
    samples[..4].copy_from_slice(&words);
    let mut request = FrameMessage {
        header: mach_msg_header_t {
            msgh_bits: MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MAKE_SEND_ONCE),
            msgh_size: if full_size {
                u32::try_from(size_of::<FrameMessage>()).unwrap_or(u32::MAX)
            } else {
                u32::try_from(size_of::<mach_msg_header_t>()).unwrap_or(u32::MAX)
            },
            msgh_remote_port: service.as_name(),
            msgh_local_port: receive_port.as_name(),
            msgh_voucher_port: MACH_PORT_NULL,
            msgh_id: id,
        },
        sequence,
        generation,
        token,
        samples,
    };
    // SAFETY: request is initialized and carries a send-once reply port.
    let sent = unsafe {
        mach_msg(
            &mut request.header,
            MACH_SEND_MSG | MACH_SEND_TIMEOUT,
            request.header.msgh_size,
            0,
            MACH_PORT_NULL,
            MACH_PROBE_DEADLINE_MS,
            MACH_PORT_NULL,
        )
    };
    if sent != MACH_MSG_SUCCESS {
        return Err(MicrophoneDeviceError::DeviceUnavailable);
    }
    receive_sender_reply(receive_port.as_name(), id)
}

/// Receives the service's reply to `id` on `receive_port`, with the audit
/// token of its sender. Only the expected simple reply is accepted: no
/// body descriptors, no right carried in its header, the full frame size
/// and a complete audit trailer. Whatever was received is destroyed here,
/// accepted or not, so no right or out-of-line memory a reply carried
/// outlives it.
fn receive_sender_reply(
    receive_port: mach_port_t,
    id: i32,
) -> Result<(FrameMessage, audit_token_t), MicrophoneDeviceError> {
    let mut reply = FrameEnvelope {
        message: FrameMessage {
            header: mach_msg_header_t::default(),
            sequence: 0,
            generation: 0,
            token: 0,
            samples: [0; MICROPHONE_V1_FRAME_SAMPLES],
        },
        trailer: mach_msg_audit_trailer_t::default(),
    };
    // The whole envelope, not its first field: the kernel writes, and
    // `mach_msg_destroy` reads, past the header.
    let header = std::ptr::from_mut(&mut reply).cast::<mach_msg_header_t>();
    // SAFETY: header starts writable storage large enough for message plus trailer.
    let received = unsafe {
        mach_msg(
            header,
            MACH_RCV_MSG | MACH_RCV_TIMEOUT | MACH_RCV_TRAILER_AUDIT_OPTIONS,
            0,
            u32::try_from(size_of::<FrameEnvelope>()).unwrap_or(u32::MAX),
            receive_port,
            MACH_PROBE_DEADLINE_MS,
            MACH_PORT_NULL,
        )
    };
    if !holds_received_message(received) {
        return Err(MicrophoneDeviceError::DeviceUnavailable);
    }
    let simple = (reply.message.header.msgh_bits & mach2::message::MACH_MSGH_BITS_COMPLEX) == 0
        && reply.message.header.msgh_remote_port == MACH_PORT_NULL;
    let full_reply = reply.message.header.msgh_size
        == u32::try_from(size_of::<FrameMessage>()).unwrap_or(u32::MAX);
    let trailer_complete = usize::try_from(reply.trailer.msgh_trailer_size)
        .is_ok_and(|size| size >= size_of::<mach_msg_audit_trailer_t>());
    let accepted = received == MACH_MSG_SUCCESS
        && simple
        && reply.message.header.msgh_id == id
        && full_reply
        && trailer_complete;
    // SAFETY: header points at the message mach_msg just received into this
    // envelope, descriptors included (a partly delivered body as far as it
    // was delivered); it is destroyed once.
    unsafe { mach_msg_destroy(header) };
    reply.message.header.msgh_remote_port = MACH_PORT_NULL;
    reply.message.header.msgh_local_port = MACH_PORT_NULL;
    if accepted {
        Ok((reply.message, reply.trailer.msgh_audit))
    } else {
        Err(MicrophoneDeviceError::DeviceUnavailable)
    }
}

/// Whether a receive left a message in the buffer whose rights and memory
/// this process now holds, so it must be destroyed: a whole one, or one
/// whose body was only partly delivered (`MACH_RCV_BODY_ERROR` with its
/// special bits: the header and whatever of the body could be copied out).
/// Any other failure leaves nothing held: no message was taken, the kernel
/// destroyed it (`MACH_RCV_TOO_LARGE` without `MACH_RCV_LARGE`), or it
/// destroyed its rights and memory and delivered a bare header
/// (`MACH_RCV_HEADER_ERROR`; XNU `mach_msg_receive_results`).
fn holds_received_message(received: mach2::message::mach_msg_return_t) -> bool {
    received == MACH_MSG_SUCCESS
        || (received & !mach2::message::MACH_MSG_MASK) == mach2::message::MACH_RCV_BODY_ERROR
}

/// Proves this agent's identity to the Pier service (#712 R5-06): first
/// asks who holds the service and requires the reply to come from the
/// release-signed service, so a name shadowed in this session's bootstrap
/// is never given the nonce; then sends `nonce` from this process, whose
/// audit trailer the service checks, and requires the same service to
/// record it.
///
/// # Errors
///
/// Why the proof was not made.
pub(crate) fn prove_agent_identity(
    nonce: arcen_session::agent_relay::IdentityNonce,
) -> Result<(), String> {
    let service = genuine_service_holder()?;
    let (reply, recorder) =
        request_with_sender(&service, MSG_AGENT_PROOF, nonce_fields(nonce), [0; 4], true)
            .map_err(|error| format!("identity proof: {error:?}"))?;
    if !genuine_service(recorder) {
        return Err("the identity proof was answered by another process".to_owned());
    }
    if reply.generation != 1 {
        return Err("the Pier service did not accept the identity proof".to_owned());
    }
    Ok(())
}

/// The Pier's Mach service, once it answered as the release-signed Pier
/// service: a name shadowed in this session's bootstrap is never sent a
/// nonce.
fn genuine_service_holder() -> Result<MachSendRight, String> {
    let service = lookup_service().map_err(|error| format!("service lookup: {error:?}"))?;
    let (_, holder) = request_with_sender(&service, MSG_AGENT_HELLO, (0, 0, 0), [0; 4], false)
        .map_err(|error| format!("service hello: {error:?}"))?;
    if !genuine_service(holder) {
        return Err("the Mach service is not the release-signed Pier service".to_owned());
    }
    Ok(service)
}

/// Asks the Pier service for a single-use grant for a `hid-injector` child
/// this agent starts for `attachment` (#777). The service issues one only
/// to the release-signed Agent Helper, for a live attachment of its own
/// account.
///
/// # Errors
///
/// Why no grant was issued.
pub(crate) fn request_hid_grant(
    attachment: u64,
) -> Result<arcen_session::agent_relay::IdentityNonce, String> {
    let service = genuine_service_holder()?;
    let (reply, issuer) =
        request_with_sender(&service, MSG_HID_GRANT, (attachment, 0, 0), [0; 4], true)
            .map_err(|error| format!("device grant: {error:?}"))?;
    if !genuine_service(issuer) {
        return Err("the device grant was answered by another process".to_owned());
    }
    if reply.samples[0] != 1 {
        return Err("the Pier service issued no device grant for this attachment".to_owned());
    }
    Ok(nonce_from_message(&reply))
}

/// Proves this `hid-injector` child's grant to the Pier service before it
/// publishes a device (#777): the service checks, from the kernel's audit
/// trailer, that this process is the release-signed Pier executable of the
/// account the grant was issued to, that `attachment` is still live and
/// the grant's, and that the grant was never used.
///
/// # Errors
///
/// Why the proof was not accepted.
pub(crate) fn prove_hid_grant(
    nonce: arcen_session::agent_relay::IdentityNonce,
    attachment: u64,
) -> Result<(), String> {
    let service = genuine_service_holder()?;
    let (reply, recorder) = request_with_sender(
        &service,
        MSG_HID_PROOF,
        nonce_fields(nonce),
        attachment_words(attachment),
        true,
    )
    .map_err(|error| format!("device grant proof: {error:?}"))?;
    if !genuine_service(recorder) {
        return Err("the device grant proof was answered by another process".to_owned());
    }
    if reply.generation != 1 {
        return Err("the Pier service did not accept this device owner's grant".to_owned());
    }
    Ok(())
}

/// The shared receiver, started and bound before any native device exists,
/// so a refused stream never admits a session to the hub.
#[derive(Debug)]
pub struct PreparedMicrophone {
    binding: MicrophoneSessionBinding,
    core: MicIngress,
}

impl PreparedMicrophone {
    pub fn new(
        binding: MicrophoneSessionBinding,
        stream: ResolvedMicrophoneStream,
    ) -> Result<Self, MicrophoneIngressError> {
        let core = MicIngress::start_bound(binding.generation, stream)?;
        Ok(Self { binding, core })
    }

    #[must_use]
    pub fn binding(&self) -> &MicrophoneSessionBinding {
        &self.binding
    }

    /// Bind the receiver to the device opened for its binding.
    pub fn attach<D: MicrophoneDevice>(
        self,
        device: D,
        session_log_id: CorrelationId,
    ) -> MicrophoneIngress<D> {
        MicrophoneIngress {
            binding: self.binding,
            core: self.core,
            device,
            started_at: std::time::Instant::now(),
            session_log_id,
            finished: None,
        }
    }
}

/// Held by every test that writes a teardown record. One test reads the
/// record through a scoped subscriber; another thread reaching the same
/// callsite with no subscriber at that moment can cache it as disabled, so
/// the record would not be seen.
#[cfg(test)]
pub(crate) static TEARDOWN_RECORD_TESTS: Mutex<()> = Mutex::new(());

/// The shared receiver bound to this session's HAL sender.
#[derive(Debug)]
pub struct MicrophoneIngress<D: MicrophoneDevice> {
    binding: MicrophoneSessionBinding,
    core: MicIngress,
    device: D,
    started_at: std::time::Instant,
    session_log_id: CorrelationId,
    /// What the one native teardown returned, once it ran.
    finished: Option<Result<(), MicrophoneIngressError>>,
}

impl<D: MicrophoneDevice> MicrophoneIngress<D> {
    /// One wire frame, in the shared strict form: an implausible ordering
    /// jump is [`IngressEvent::Stop`], for the Pier to stop the microphone,
    /// never a rebase.
    pub fn ingest(&mut self, bytes: &[u8]) -> Result<IngressEvent, MicrophoneIngressError> {
        self.core.ingest_strict(bytes).map_err(Into::into)
    }

    /// The generation this attachment negotiated, stopped or not.
    #[must_use]
    pub fn generation(&self) -> u32 {
        self.binding.generation
    }

    /// Whether frames and ticks are still taken: false once a stop began.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.core.is_open()
    }

    pub fn playout_tick(&mut self) -> Result<MicrophoneFrameOutput, MicrophoneIngressError> {
        let Self {
            binding,
            core,
            device,
            ..
        } = self;
        core.tick_device(|frame| device.write_frame(binding, frame))
    }

    pub fn shutdown(&mut self) -> Result<(), MicrophoneIngressError> {
        self.clear_once()
    }

    pub fn take_interval_stats(&mut self) -> MicrophoneStats {
        self.core.take_interval_stats()
    }

    fn clear_once(&mut self) -> Result<(), MicrophoneIngressError> {
        if self.core.begin_stop().is_none() {
            return Ok(());
        }
        self.device
            .clear(&self.binding)
            .map_err(MicrophoneIngressError::Device)
    }
}

impl<D: MicrophoneDevice> Drop for MicrophoneIngress<D> {
    fn drop(&mut self) {
        let _ = self.clear_once();
    }
}

impl MicrophoneIngress<NativeMicrophoneDevice> {
    /// Clears and stops the HAL sender once and writes the one teardown
    /// record. A Pier that stopped the microphone mid-session calls it
    /// then; the call at the session's end returns that first result and
    /// touches nothing.
    pub async fn shutdown_wait(
        &mut self,
        stop_reason: &'static str,
    ) -> Result<(), MicrophoneIngressError> {
        if let Some(result) = self.finished {
            return result;
        }
        let jitter_depth = self.core.queued_frames();
        let clear_result = self.clear_once();
        let stop_result = self
            .device
            .shutdown_wait()
            .await
            .map_err(MicrophoneIngressError::Device);
        let result = clear_result.and(stop_result);
        let duration_ms = self
            .started_at
            .elapsed()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        let summary = self.core.finish_stop(
            &result,
            FeederContext {
                pier: MicrophoneFeederPier::Macos,
                sid: self.session_log_id.as_str(),
                duration_ms,
                pre_clear_depth: jitter_depth,
                stop_reason,
            },
        );
        arcen_observability::microphone::log_feeder_summary(&summary);
        self.finished = Some(result);
        result
    }
}

#[cfg(test)]
#[derive(Debug)]
pub struct SessionAudioRing {
    binding: MicrophoneSessionBinding,
    frames: [[i16; MICROPHONE_V1_FRAME_SAMPLES]; 10],
    read: usize,
    len: usize,
}

#[cfg(test)]
impl SessionAudioRing {
    pub fn new(binding: MicrophoneSessionBinding) -> Self {
        Self {
            binding,
            frames: [[0; MICROPHONE_V1_FRAME_SAMPLES]; 10],
            read: 0,
            len: 0,
        }
    }
    pub fn read_frame(&mut self, output: &mut [i16; MICROPHONE_V1_FRAME_SAMPLES]) {
        if self.len == 0 {
            output.zeroize();
            return;
        }
        output.copy_from_slice(&self.frames[self.read]);
        self.frames[self.read].zeroize();
        self.read = (self.read + 1) % self.frames.len();
        self.len -= 1;
    }
    fn authorize(&self, candidate: &MicrophoneSessionBinding) -> Result<(), MicrophoneDeviceError> {
        if candidate.generation != self.binding.generation {
            return Err(MicrophoneDeviceError::StaleGeneration);
        }
        Ok(())
    }
}

#[cfg(test)]
impl MicrophoneDevice for SessionAudioRing {
    fn write_frame(
        &mut self,
        binding: &MicrophoneSessionBinding,
        frame: &[i16; MICROPHONE_V1_FRAME_SAMPLES],
    ) -> Result<(), MicrophoneDeviceError> {
        self.authorize(binding)?;
        if self.len == self.frames.len() {
            self.frames[self.read].zeroize();
            self.read = (self.read + 1) % self.frames.len();
            self.len -= 1;
        }
        let write = (self.read + self.len) % self.frames.len();
        self.frames[write].copy_from_slice(frame);
        self.len += 1;
        Ok(())
    }
    fn clear(&mut self, binding: &MicrophoneSessionBinding) -> Result<(), MicrophoneDeviceError> {
        self.authorize(binding)?;
        self.frames.iter_mut().for_each(Zeroize::zeroize);
        self.read = 0;
        self.len = 0;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A test binary is ad hoc signed or unsigned: its own signature is read
    /// as a development build's, not as a failed check (night review N-01).
    #[test]
    fn a_test_build_reads_its_signature_as_development() {
        assert_eq!(
            self_signature(),
            crate::hid_grant::SelfSignature::Development
        );
        assert_eq!(
            self_signature_agent(),
            crate::hid_grant::SelfSignature::Development
        );
    }

    /// The shared audit-token layout reads what Apple's own accessors read,
    /// on this task's real token (#712 R5-09).
    #[test]
    fn the_shared_audit_token_layout_matches_libbsm() {
        let mut token = audit_token_t { val: [0; 8] };
        let mut count = mach2::message::mach_msg_type_number_t::try_from(
            size_of::<audit_token_t>() / size_of::<libc::c_int>(),
        )
        .expect("count");
        // SAFETY: token is writable storage of TASK_AUDIT_TOKEN's size and
        // count says so; mach_task_self names this task.
        let status = unsafe {
            mach2::task::task_info(
                mach2::traps::mach_task_self(),
                mach2::task_info::TASK_AUDIT_TOKEN,
                (&raw mut token).cast(),
                &raw mut count,
            )
        };
        assert_eq!(status, 0);
        // SAFETY: token is a valid audit token value read from the kernel.
        let (euid, pid) = unsafe { (audit_token_to_euid(token), audit_token_to_pid(token)) };
        assert_eq!(audit_euid(token), euid);
        assert_eq!(audit_pid(token), pid);
        // SAFETY: getpid and geteuid have no preconditions.
        assert_eq!(pid, unsafe { libc::getpid() });
        assert_eq!(euid, unsafe { libc::geteuid() });
    }

    mod backend_probe {
        use super::super::{BACKEND_PROBE_DEADLINE, BackendProbe, available_if_enabled};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{Duration, Instant};

        #[tokio::test]
        async fn a_microphone_the_operator_turned_off_is_never_probed() {
            static CACHE: BackendProbe = BackendProbe::new();
            static PROBES: AtomicUsize = AtomicUsize::new(0);
            fn probe() -> bool {
                PROBES.fetch_add(1, Ordering::SeqCst);
                true
            }
            for _ in 0..10 {
                assert!(!available_if_enabled(false, &CACHE, probe).await);
            }
            assert_eq!(PROBES.load(Ordering::SeqCst), 0);
            assert!(available_if_enabled(true, &CACHE, probe).await);
            assert_eq!(PROBES.load(Ordering::SeqCst), 1);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn connections_arriving_together_share_one_probe_and_reuse_it() {
            static CACHE: BackendProbe = BackendProbe::new();
            static PROBES: AtomicUsize = AtomicUsize::new(0);
            fn probe() -> bool {
                PROBES.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(50));
                true
            }
            let callers: Vec<_> = (0..16)
                .map(|_| tokio::spawn(available_if_enabled(true, &CACHE, probe)))
                .collect();
            for caller in callers {
                assert!(caller.await.unwrap());
            }
            assert!(available_if_enabled(true, &CACHE, probe).await);
            assert_eq!(PROBES.load(Ordering::SeqCst), 1);
        }

        /// The probe is supervised like every other native call that cannot
        /// be cancelled (the workspace disallows `spawn_blocking`, which this
        /// module's blanket clippy allowance would hide).
        #[test]
        fn the_probe_runs_under_the_shared_blocking_supervision() {
            let source = include_str!("microphone_input.rs");
            let production = &source[..source.find("\n#[cfg(test)]\nmod tests").unwrap()];
            assert!(!production.contains(concat!("spawn", "_blocking")));
            assert!(production.contains("crate::blocking::run_exclusive("));
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_probe_that_hangs_answers_unavailable_at_its_deadline_and_is_not_repeated() {
            static CACHE: BackendProbe = BackendProbe::new();
            static PROBES: AtomicUsize = AtomicUsize::new(0);
            fn probe() -> bool {
                PROBES.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_secs(4));
                true
            }
            let started = Instant::now();
            assert!(!available_if_enabled(true, &CACHE, probe).await);
            assert!(started.elapsed() < BACKEND_PROBE_DEADLINE + Duration::from_millis(400));
            // Past the "unavailable" reuse, the first probe still hangs:
            // no second one starts beside it.
            tokio::time::sleep(Duration::from_millis(2_100)).await;
            assert!(!available_if_enabled(true, &CACHE, probe).await);
            assert_eq!(PROBES.load(Ordering::SeqCst), 1);
        }
    }
    use arcen_media::audio::MicrophoneIngestOutcome;

    fn binding(generation: u32) -> MicrophoneSessionBinding {
        MicrophoneSessionBinding::new(generation).unwrap()
    }

    fn receive_with_audit<const N: usize>(port: mach_port_t, buffer: &mut ReceiveEnvelope<N>) {
        let capacity = buffer.len_u32();
        // SAFETY: the envelope is writable, header-aligned, and large enough
        // for the expected message plus audit trailer.
        let received = unsafe {
            mach_msg(
                buffer.header(),
                MACH_RCV_MSG | MACH_RCV_TRAILER_AUDIT_OPTIONS,
                0,
                capacity,
                port,
                MACH_PROBE_DEADLINE_MS,
                MACH_PORT_NULL,
            )
        };
        assert_eq!(received, MACH_MSG_SUCCESS);
    }

    fn fill_receive_queue(port: mach_port_t) {
        for sequence in 0..64 {
            let mut frame = frame_message(
                port,
                MSG_FRAME,
                sequence,
                1,
                1,
                &[1; MICROPHONE_V1_FRAME_SAMPLES],
            );
            if send_frame_message(&mut frame).is_err() {
                return;
            }
        }
        panic!("Mach queue did not fill");
    }

    #[test]
    fn binding_rejects_stale_writers() {
        let owner = binding(7);
        let mut ring = SessionAudioRing::new(owner.clone());
        let frame = [5; MICROPHONE_V1_FRAME_SAMPLES];
        assert_eq!(
            ring.write_frame(&binding(8), &frame),
            Err(MicrophoneDeviceError::StaleGeneration)
        );
    }

    #[test]
    fn ring_wrap_is_bounded_and_drops_oldest() {
        let owner = binding(7);
        let mut ring = SessionAudioRing::new(owner.clone());
        for value in 1..=12 {
            ring.write_frame(&owner, &[value; MICROPHONE_V1_FRAME_SAMPLES])
                .unwrap();
        }
        let mut output = [0; MICROPHONE_V1_FRAME_SAMPLES];
        ring.read_frame(&mut output);
        assert_eq!(output[0], 3);
    }

    #[test]
    fn underrun_and_clear_are_exact_silence() {
        let owner = binding(7);
        let mut ring = SessionAudioRing::new(owner.clone());
        let mut output = [9; MICROPHONE_V1_FRAME_SAMPLES];
        ring.read_frame(&mut output);
        assert!(output.iter().all(|sample| *sample == 0));
        ring.write_frame(&owner, &[6; MICROPHONE_V1_FRAME_SAMPLES])
            .unwrap();
        ring.clear(&owner).unwrap();
        output.fill(9);
        ring.read_frame(&mut output);
        assert!(output.iter().all(|sample| *sample == 0));
    }

    #[test]
    fn active_session_is_explicit_and_owner_bound() {
        let owner = SessionOwner {
            generation: 9,
            audit: audit_token_t { val: [1; 8] },
        };
        let other_generation = SessionOwner {
            generation: 10,
            audit: owner.audit,
        };
        let other_sender = SessionOwner {
            generation: 9,
            audit: audit_token_t { val: [2; 8] },
        };
        let mut active = None;
        let now = Instant::now();

        assert!(!active_session_allows(&mut active, owner, 7, now));
        let token = admit_active_session(&mut active, owner, now).expect("token");
        assert_ne!(token, 0);
        assert!(active_session_allows(&mut active, owner, token, now));
        assert!(!active_session_allows(
            &mut active,
            owner,
            token.wrapping_add(1),
            now
        ));
        assert!(!active_session_allows(
            &mut active,
            other_generation,
            token,
            now
        ));
        assert_eq!(admit_active_session(&mut active, other_sender, now), None);

        let replacement = admit_active_session(&mut active, owner, now).expect("replacement token");
        assert_ne!(replacement, token);
        assert!(!active_session_allows(&mut active, owner, token, now));
        assert!(active_session_allows(&mut active, owner, replacement, now));
        revoke_active_session(&mut active, other_sender, replacement);
        assert!(active_session_allows(&mut active, owner, replacement, now));
        revoke_active_session(&mut active, owner, replacement);
        assert!(!active_session_allows(&mut active, owner, replacement, now));
    }

    #[test]
    fn expired_session_lease_admits_restarted_owner() {
        let owner = SessionOwner {
            generation: 9,
            audit: audit_token_t { val: [1; 8] },
        };
        let restarted = SessionOwner {
            generation: 10,
            audit: audit_token_t { val: [2; 8] },
        };
        let now = Instant::now();
        let mut active = None;
        let first = admit_active_session(&mut active, owner, now).expect("first token");
        assert_eq!(admit_active_session(&mut active, restarted, now), None);
        assert!(active_session_allows(&mut active, owner, first, now));

        let later = now + SESSION_LEASE + Duration::from_millis(1);
        assert!(!active_session_allows(&mut active, owner, first, later));
        let second = admit_active_session(&mut active, restarted, later).expect("second token");
        assert_ne!(second, 0);
        assert!(active_session_allows(&mut active, restarted, second, later));
    }

    #[test]
    fn an_admitted_owner_is_reverified_once_a_lease_not_per_frame() {
        let owner = SessionOwner {
            generation: 9,
            audit: audit_token_t { val: [1; 8] },
        };
        let now = Instant::now();
        let mut active = None;
        assert!(!reverify_active_session(&mut active, now, || true));
        let token = admit_active_session(&mut active, owner, now).expect("token");

        let checks = std::cell::Cell::new(0);
        let passing = || {
            checks.set(checks.get() + 1);
            true
        };
        let within = now + SESSION_LEASE / 2;
        assert!(active_session_allows(&mut active, owner, token, within));
        assert!(reverify_active_session(&mut active, within, passing));
        assert_eq!(checks.get(), 0);

        let due = now + SESSION_LEASE;
        assert!(active_session_allows(&mut active, owner, token, due));
        assert!(reverify_active_session(&mut active, due, passing));
        assert_eq!(checks.get(), 1);
        assert!(reverify_active_session(&mut active, due, passing));
        assert_eq!(checks.get(), 1);

        let between = due + SESSION_LEASE * 2 / 3;
        assert!(active_session_allows(&mut active, owner, token, between));
        assert!(reverify_active_session(&mut active, between, || false));
        let next = due + SESSION_LEASE;
        assert!(active_session_allows(&mut active, owner, token, next));
        assert!(!reverify_active_session(&mut active, next, || false));
        assert_eq!(active, None);
        assert!(!active_session_allows(&mut active, owner, token, next));
    }

    #[test]
    fn replacing_driver_registration_keeps_send_refs_flat() {
        let receive = MachReceiveRight::allocate().expect("receive right");
        // SAFETY: inserts a send right for the receive right just allocated in this task.
        let inserted = unsafe {
            mach2::mach_port::mach_port_insert_right(
                mach2::traps::mach_task_self(),
                receive.as_name(),
                receive.as_name(),
                mach2::message::MACH_MSG_TYPE_MAKE_SEND,
            )
        };
        assert_eq!(inserted, mach2::kern_return::KERN_SUCCESS);
        let driver = Arc::new(Mutex::new(None));
        replace_driver_port(
            &driver,
            MachSendRight::new(receive.as_name()).expect("send right"),
        );
        assert_eq!(send_refs(receive.as_name()), 1);

        for _ in 0..3 {
            // SAFETY: creates one additional send right to model a new driver registration.
            let inserted = unsafe {
                mach2::mach_port::mach_port_insert_right(
                    mach2::traps::mach_task_self(),
                    receive.as_name(),
                    receive.as_name(),
                    mach2::message::MACH_MSG_TYPE_MAKE_SEND,
                )
            };
            assert_eq!(inserted, mach2::kern_return::KERN_SUCCESS);
            assert_eq!(send_refs(receive.as_name()), 2);
            replace_driver_port(
                &driver,
                MachSendRight::new(receive.as_name()).expect("replacement send right"),
            );
            assert_eq!(send_refs(receive.as_name()), 1);
        }

        driver.lock().unwrap().take();
        assert_eq!(send_refs(receive.as_name()), 0);
    }

    #[test]
    fn parser_rejection_destroys_received_send_once_right() {
        let receive = MachReceiveRight::allocate().expect("receive right");
        // SAFETY: inserts a send right for the receive right just allocated in this task.
        let inserted = unsafe {
            mach2::mach_port::mach_port_insert_right(
                mach2::traps::mach_task_self(),
                receive.as_name(),
                receive.as_name(),
                mach2::message::MACH_MSG_TYPE_MAKE_SEND,
            )
        };
        assert_eq!(inserted, mach2::kern_return::KERN_SUCCESS);
        let reply = MachReceiveRight::allocate().expect("reply receive right");
        let mut send_once = MACH_PORT_NULL;
        let mut send_once_type = 0;
        // SAFETY: extracts a send-once right from the reply receive right.
        let extracted = unsafe {
            mach2::mach_port::mach_port_extract_right(
                mach2::traps::mach_task_self(),
                reply.as_name(),
                MACH_MSG_TYPE_MAKE_SEND_ONCE,
                &mut send_once,
                &mut send_once_type,
            )
        };
        assert_eq!(extracted, mach2::kern_return::KERN_SUCCESS);
        assert_eq!(send_once_type, MACH_MSG_TYPE_MOVE_SEND_ONCE);

        #[repr(C)]
        struct MalformedMessage {
            header: mach_msg_header_t,
            pad: u32,
        }
        let mut malformed = MalformedMessage {
            header: mach_msg_header_t {
                msgh_bits: MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MOVE_SEND_ONCE),
                msgh_size: u32::try_from(size_of::<MalformedMessage>()).unwrap(),
                msgh_remote_port: receive.as_name(),
                msgh_local_port: send_once,
                msgh_voucher_port: MACH_PORT_NULL,
                msgh_id: MSG_PROBE,
            },
            pad: 0,
        };
        // SAFETY: malformed is an initialized fixed-size Mach message.
        let sent = unsafe {
            mach_msg(
                &mut malformed.header,
                MACH_SEND_MSG | MACH_SEND_TIMEOUT,
                malformed.header.msgh_size,
                0,
                MACH_PORT_NULL,
                MACH_PROBE_DEADLINE_MS,
                MACH_PORT_NULL,
            )
        };
        assert_eq!(sent, MACH_MSG_SUCCESS);
        let mut buffer = HubReceiveEnvelope::new();
        receive_with_audit(receive.as_name(), &mut buffer);
        let header = unsafe {
            buffer
                .as_bytes()
                .as_ptr()
                .cast::<mach_msg_header_t>()
                .read_unaligned()
        };
        assert!(parse_received_frame(buffer.as_bytes()).is_none());
        assert_eq!(send_once_refs(header.msgh_remote_port), 1);
        dispose_received_buffer(&mut buffer);
        assert_eq!(send_once_refs(header.msgh_remote_port), 0);
    }

    #[test]
    fn complex_rejection_destroys_body_port_rights() {
        let receive = MachReceiveRight::allocate().expect("receive right");
        // SAFETY: inserts a send right for the receive right just allocated in this task.
        let inserted = unsafe {
            mach2::mach_port::mach_port_insert_right(
                mach2::traps::mach_task_self(),
                receive.as_name(),
                receive.as_name(),
                mach2::message::MACH_MSG_TYPE_MAKE_SEND,
            )
        };
        assert_eq!(inserted, mach2::kern_return::KERN_SUCCESS);
        let carried = MachReceiveRight::allocate().expect("carried receive right");
        // SAFETY: inserts a send right for the carried receive right.
        let inserted = unsafe {
            mach2::mach_port::mach_port_insert_right(
                mach2::traps::mach_task_self(),
                carried.as_name(),
                carried.as_name(),
                mach2::message::MACH_MSG_TYPE_MAKE_SEND,
            )
        };
        assert_eq!(inserted, mach2::kern_return::KERN_SUCCESS);
        assert_eq!(send_refs(carried.as_name()), 1);

        #[repr(C)]
        struct ComplexMessage {
            header: mach_msg_header_t,
            body: mach2::message::mach_msg_body_t,
            descriptor: mach2::message::mach_msg_port_descriptor_t,
        }
        let mut complex = ComplexMessage {
            header: mach_msg_header_t {
                msgh_bits: MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0)
                    | mach2::message::MACH_MSGH_BITS_COMPLEX,
                msgh_size: u32::try_from(size_of::<ComplexMessage>()).unwrap(),
                msgh_remote_port: receive.as_name(),
                msgh_local_port: MACH_PORT_NULL,
                msgh_voucher_port: MACH_PORT_NULL,
                msgh_id: MSG_PROBE,
            },
            body: mach2::message::mach_msg_body_t {
                msgh_descriptor_count: 1,
            },
            descriptor: mach2::message::mach_msg_port_descriptor_t::new(
                carried.as_name(),
                MACH_MSG_TYPE_COPY_SEND,
            ),
        };
        // SAFETY: complex is an initialized complex Mach message carrying one port descriptor.
        let sent = unsafe {
            mach_msg(
                &mut complex.header,
                MACH_SEND_MSG | MACH_SEND_TIMEOUT,
                complex.header.msgh_size,
                0,
                MACH_PORT_NULL,
                MACH_PROBE_DEADLINE_MS,
                MACH_PORT_NULL,
            )
        };
        assert_eq!(sent, MACH_MSG_SUCCESS);
        let mut buffer = ReceiveEnvelope::<
            { size_of::<ComplexMessage>() + size_of::<mach_msg_audit_trailer_t>() + 8 },
        >::new();
        receive_with_audit(receive.as_name(), &mut buffer);
        assert!(parse_received_frame(buffer.as_bytes()).is_none());
        assert_eq!(send_refs(carried.as_name()), 2);
        dispose_received_buffer(&mut buffer);
        assert_eq!(send_refs(carried.as_name()), 1);
    }

    /// A receive that partly delivered a body (`MACH_RCV_BODY_ERROR`, with
    /// its special bits) left rights and memory in the buffer: it is
    /// destroyed like a whole message. A failure that delivered nothing the
    /// process holds is not (b1 re-review R2-04).
    #[test]
    fn a_partly_delivered_reply_is_destroyed_too() {
        use mach2::message::{
            MACH_MSG_IPC_SPACE, MACH_MSG_VM_KERNEL, MACH_MSG_VM_SPACE, MACH_RCV_BODY_ERROR,
            MACH_RCV_HEADER_ERROR, MACH_RCV_INVALID_DATA, MACH_RCV_TIMED_OUT, MACH_RCV_TOO_LARGE,
        };
        assert!(holds_received_message(MACH_MSG_SUCCESS));
        for partial in [
            MACH_RCV_BODY_ERROR,
            MACH_RCV_BODY_ERROR | MACH_MSG_VM_SPACE,
            MACH_RCV_BODY_ERROR | MACH_MSG_VM_KERNEL | MACH_MSG_IPC_SPACE,
        ] {
            assert!(holds_received_message(partial), "{partial:#x}");
        }
        for nothing_held in [
            MACH_RCV_HEADER_ERROR | MACH_MSG_IPC_SPACE,
            MACH_RCV_TOO_LARGE,
            MACH_RCV_TIMED_OUT,
            MACH_RCV_INVALID_DATA,
        ] {
            assert!(!holds_received_message(nothing_held), "{nothing_held:#x}");
        }
        let source = include_str!("microphone_input.rs");
        let production = &source[..source.find("\n#[cfg(test)]\nmod tests").unwrap()];
        // Both receivers that destroy what they took decide by it.
        assert_eq!(production.matches("holds_received_message(").count(), 3);
    }

    #[test]
    fn an_agent_accepts_only_a_simple_proof_reply_and_destroys_every_reply() {
        let with_send = || {
            let receive = MachReceiveRight::allocate().expect("receive right");
            // SAFETY: inserts a send right for the receive right just allocated in this task.
            let inserted = unsafe {
                mach2::mach_port::mach_port_insert_right(
                    mach2::traps::mach_task_self(),
                    receive.as_name(),
                    receive.as_name(),
                    mach2::message::MACH_MSG_TYPE_MAKE_SEND,
                )
            };
            assert_eq!(inserted, mach2::kern_return::KERN_SUCCESS);
            receive
        };
        let send = |header: &mut mach_msg_header_t| {
            // SAFETY: header starts an initialized Mach message of msgh_size bytes.
            let sent = unsafe {
                mach_msg(
                    header,
                    MACH_SEND_MSG | MACH_SEND_TIMEOUT,
                    header.msgh_size,
                    0,
                    MACH_PORT_NULL,
                    MACH_PROBE_DEADLINE_MS,
                    MACH_PORT_NULL,
                )
            };
            assert_eq!(sent, MACH_MSG_SUCCESS);
        };
        let reply_port = with_send();
        let carried = with_send();
        assert_eq!(send_refs(carried.as_name()), 1);

        // A complex reply carrying a port right: refused, and its right
        // released.
        #[repr(C)]
        struct ComplexMessage {
            header: mach_msg_header_t,
            body: mach2::message::mach_msg_body_t,
            descriptor: mach2::message::mach_msg_port_descriptor_t,
        }
        let mut complex = ComplexMessage {
            header: mach_msg_header_t {
                msgh_bits: MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0)
                    | mach2::message::MACH_MSGH_BITS_COMPLEX,
                msgh_size: u32::try_from(size_of::<ComplexMessage>()).unwrap(),
                msgh_remote_port: reply_port.as_name(),
                msgh_local_port: MACH_PORT_NULL,
                msgh_voucher_port: MACH_PORT_NULL,
                msgh_id: MSG_AGENT_PROOF,
            },
            body: mach2::message::mach_msg_body_t {
                msgh_descriptor_count: 1,
            },
            descriptor: mach2::message::mach_msg_port_descriptor_t::new(
                carried.as_name(),
                MACH_MSG_TYPE_COPY_SEND,
            ),
        };
        send(&mut complex.header);
        assert!(receive_sender_reply(reply_port.as_name(), MSG_AGENT_PROOF).is_err());
        assert_eq!(send_refs(carried.as_name()), 1);

        // A full-size reply with the right id that carries a right in its
        // header: refused, and the right released.
        let mut carrying = frame_message(
            reply_port.as_name(),
            MSG_AGENT_PROOF,
            0,
            1,
            0,
            &[0; MICROPHONE_V1_FRAME_SAMPLES],
        );
        carrying.header.msgh_bits =
            MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_COPY_SEND);
        carrying.header.msgh_local_port = carried.as_name();
        send(&mut carrying.header);
        assert!(receive_sender_reply(reply_port.as_name(), MSG_AGENT_PROOF).is_err());
        assert_eq!(send_refs(carried.as_name()), 1);

        // The service's own reply shape is accepted.
        let mut simple = frame_message(
            reply_port.as_name(),
            MSG_AGENT_PROOF,
            0,
            1,
            0,
            &[0; MICROPHONE_V1_FRAME_SAMPLES],
        );
        send(&mut simple.header);
        let (reply, _) = receive_sender_reply(reply_port.as_name(), MSG_AGENT_PROOF)
            .expect("the expected simple reply");
        assert_eq!(reply.generation, 1);
        assert_eq!(reply.header.msgh_remote_port, MACH_PORT_NULL);
    }

    /// The replies to a probe, an admission and a clear go through the one
    /// validated receive path: a reply that carries a right is refused and
    /// its right released, never accepted by its id alone (b1 re-review
    /// R3-13).
    #[test]
    fn control_replies_are_validated_and_destroyed() {
        let with_send = || {
            let receive = MachReceiveRight::allocate().expect("receive right");
            // SAFETY: inserts a send right for the receive right just allocated in this task.
            let inserted = unsafe {
                mach2::mach_port::mach_port_insert_right(
                    mach2::traps::mach_task_self(),
                    receive.as_name(),
                    receive.as_name(),
                    mach2::message::MACH_MSG_TYPE_MAKE_SEND,
                )
            };
            assert_eq!(inserted, mach2::kern_return::KERN_SUCCESS);
            receive
        };
        let send = |header: &mut mach_msg_header_t| {
            // SAFETY: header starts an initialized Mach message of msgh_size bytes.
            let sent = unsafe {
                mach_msg(
                    header,
                    MACH_SEND_MSG | MACH_SEND_TIMEOUT,
                    header.msgh_size,
                    0,
                    MACH_PORT_NULL,
                    MACH_PROBE_DEADLINE_MS,
                    MACH_PORT_NULL,
                )
            };
            assert_eq!(sent, MACH_MSG_SUCCESS);
        };
        let reply_port = with_send();
        let carried = with_send();
        assert_eq!(send_refs(carried.as_name()), 1);
        for id in [MSG_PROBE, MSG_ADMIT_SESSION, MSG_CLEAR] {
            let mut carrying = frame_message(
                reply_port.as_name(),
                id,
                0,
                1,
                7,
                &[0; MICROPHONE_V1_FRAME_SAMPLES],
            );
            carrying.header.msgh_bits =
                MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_COPY_SEND);
            carrying.header.msgh_local_port = carried.as_name();
            send(&mut carrying.header);
            assert!(
                receive_control_reply(reply_port.as_name(), id).is_err(),
                "{id:#x}"
            );
            assert_eq!(send_refs(carried.as_name()), 1, "{id:#x}");

            let mut short = frame_message(
                reply_port.as_name(),
                id,
                0,
                1,
                7,
                &[0; MICROPHONE_V1_FRAME_SAMPLES],
            );
            short.header.msgh_size = u32::try_from(size_of::<mach_msg_header_t>()).unwrap();
            send(&mut short.header);
            assert!(
                receive_control_reply(reply_port.as_name(), id).is_err(),
                "{id:#x}"
            );

            let mut simple = frame_message(
                reply_port.as_name(),
                id,
                0,
                1,
                7,
                &[0; MICROPHONE_V1_FRAME_SAMPLES],
            );
            send(&mut simple.header);
            let reply = receive_control_reply(reply_port.as_name(), id).expect("a simple reply");
            assert_eq!((reply.generation, reply.token), (1, 7));
        }
    }

    #[test]
    fn timed_out_copy_send_frame_keeps_remote_refs_flat() {
        let receive = MachReceiveRight::allocate().expect("receive right");
        // SAFETY: inserts a send right for the receive right just allocated in this task.
        let inserted = unsafe {
            mach2::mach_port::mach_port_insert_right(
                mach2::traps::mach_task_self(),
                receive.as_name(),
                receive.as_name(),
                mach2::message::MACH_MSG_TYPE_MAKE_SEND,
            )
        };
        assert_eq!(inserted, mach2::kern_return::KERN_SUCCESS);
        fill_receive_queue(receive.as_name());
        let refs_after_fill = send_refs(receive.as_name());
        for sequence in 100..103 {
            let mut frame = frame_message(
                receive.as_name(),
                MSG_FRAME,
                sequence,
                1,
                1,
                &[1; MICROPHONE_V1_FRAME_SAMPLES],
            );
            assert_eq!(
                send_frame_message(&mut frame),
                Err(MicrophoneDeviceError::Backpressure)
            );
            assert_eq!(send_refs(receive.as_name()), refs_after_fill);
        }
    }

    #[test]
    fn timed_out_forwarded_clear_releases_local_send_once() {
        let receive = MachReceiveRight::allocate().expect("receive right");
        // SAFETY: inserts a send right for the receive right just allocated in this task.
        let inserted = unsafe {
            mach2::mach_port::mach_port_insert_right(
                mach2::traps::mach_task_self(),
                receive.as_name(),
                receive.as_name(),
                mach2::message::MACH_MSG_TYPE_MAKE_SEND,
            )
        };
        assert_eq!(inserted, mach2::kern_return::KERN_SUCCESS);
        fill_receive_queue(receive.as_name());
        let refs_after_fill = send_refs(receive.as_name());
        let reply = MachReceiveRight::allocate().expect("reply receive right");
        let mut send_once = MACH_PORT_NULL;
        let mut send_once_type = 0;
        // SAFETY: extracts a send-once right from the reply receive right.
        let extracted = unsafe {
            mach2::mach_port::mach_port_extract_right(
                mach2::traps::mach_task_self(),
                reply.as_name(),
                MACH_MSG_TYPE_MAKE_SEND_ONCE,
                &mut send_once,
                &mut send_once_type,
            )
        };
        assert_eq!(extracted, mach2::kern_return::KERN_SUCCESS);
        assert_eq!(send_once_type, MACH_MSG_TYPE_MOVE_SEND_ONCE);
        assert_eq!(send_once_refs(send_once), 1);
        let mut clear = frame_message(
            receive.as_name(),
            MSG_CLEAR,
            0,
            1,
            1,
            &[0; MICROPHONE_V1_FRAME_SAMPLES],
        );
        clear.header.msgh_bits =
            MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MOVE_SEND_ONCE);
        clear.header.msgh_local_port = send_once;
        // SAFETY: clear is an initialized fixed-size Mach message with a full destination queue.
        let sent = unsafe {
            mach_msg(
                &mut clear.header,
                MACH_SEND_MSG | MACH_SEND_TIMEOUT,
                clear.header.msgh_size,
                0,
                MACH_PORT_NULL,
                MACH_SEND_DEADLINE_MS,
                MACH_PORT_NULL,
            )
        };
        assert_eq!(sent, mach2::message::MACH_SEND_TIMED_OUT);
        let returned_local = clear.header.msgh_local_port;
        assert_ne!(returned_local, MACH_PORT_NULL);
        assert_eq!(send_once_refs(returned_local), 1);
        destroy_returned_rights(&mut clear.header);
        assert_eq!(send_refs(receive.as_name()), refs_after_fill);
        assert_eq!(send_once_refs(returned_local), 0);
    }

    #[test]
    fn probe_reply_uses_received_remote_reply_port() {
        let mut reply_port = MACH_PORT_NULL;
        // SAFETY: the current task port is valid and reply_port points to writable storage.
        let allocated = unsafe {
            mach2::mach_port::mach_port_allocate(
                mach2::traps::mach_task_self(),
                mach2::port::MACH_PORT_RIGHT_RECEIVE,
                &mut reply_port,
            )
        };
        assert_eq!(allocated, mach2::kern_return::KERN_SUCCESS);
        let mut send_once = MACH_PORT_NULL;
        let mut send_once_type = 0;
        // SAFETY: extracts a send-once right from the receive right for this task.
        let extracted = unsafe {
            mach2::mach_port::mach_port_extract_right(
                mach2::traps::mach_task_self(),
                reply_port,
                MACH_MSG_TYPE_MAKE_SEND_ONCE,
                &mut send_once,
                &mut send_once_type,
            )
        };
        assert_eq!(extracted, mach2::kern_return::KERN_SUCCESS);
        assert_eq!(send_once_type, MACH_MSG_TYPE_MOVE_SEND_ONCE);
        let request = FrameMessage {
            header: mach_msg_header_t {
                msgh_bits: MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MAKE_SEND_ONCE),
                msgh_size: u32::try_from(size_of::<mach_msg_header_t>()).unwrap(),
                msgh_remote_port: send_once,
                msgh_local_port: 999_999,
                msgh_voucher_port: MACH_PORT_NULL,
                msgh_id: MSG_PROBE,
            },
            sequence: 0,
            generation: 0,
            token: 0,
            samples: [0; MICROPHONE_V1_FRAME_SAMPLES],
        };
        let mut reply = control_reply(&request, MSG_PROBE, 1, 0).expect("reply");
        assert_eq!(reply.header.msgh_remote_port, send_once);
        assert_ne!(
            reply.header.msgh_remote_port,
            request.header.msgh_local_port
        );
        assert_eq!(
            reply.header.msgh_bits,
            MACH_MSGH_BITS(MACH_MSG_TYPE_MOVE_SEND_ONCE, 0)
        );
        send_frame_message(&mut reply).expect("send reply");

        let mut reply_buffer =
            [0_u8; size_of::<FrameMessage>() + size_of::<mach_msg_audit_trailer_t>() + 8];
        // SAFETY: buffer is writable and large enough for the reply plus audit trailer.
        let received = unsafe {
            mach_msg(
                reply_buffer.as_mut_ptr().cast::<mach_msg_header_t>(),
                MACH_RCV_MSG | MACH_RCV_TRAILER_AUDIT_OPTIONS,
                0,
                u32::try_from(reply_buffer.len()).unwrap(),
                reply_port,
                0,
                MACH_PORT_NULL,
            )
        };
        assert_eq!(received, MACH_MSG_SUCCESS);
        let parsed = parse_received_frame(&reply_buffer).expect("reply with audit trailer");
        assert_eq!(parsed.message.header.msgh_id, MSG_PROBE);
        assert_eq!(parsed.message.generation, 1);
        assert_eq!(parsed.message.token, 0);
    }

    #[test]
    fn clear_drains_pending_frames_before_acknowledgement() {
        let service = MachReceiveRight::allocate().expect("service receive right");
        let port = service.as_name();
        // SAFETY: inserts a send right for the receive right just allocated in this task.
        let inserted = unsafe {
            mach2::mach_port::mach_port_insert_right(
                mach2::traps::mach_task_self(),
                port,
                port,
                mach2::message::MACH_MSG_TYPE_MAKE_SEND,
            )
        };
        assert_eq!(inserted, mach2::kern_return::KERN_SUCCESS);
        let (tx, rx) = mpsc::sync_channel(2);
        tx.try_send(DeviceCommand::Frame(frame_message(
            MACH_PORT_NULL,
            MSG_FRAME,
            1,
            42,
            9,
            &[5; MICROPHONE_V1_FRAME_SAMPLES],
        )))
        .unwrap();
        let mut clear = frame_message(
            MACH_PORT_NULL,
            MSG_CLEAR,
            0,
            42,
            9,
            &[0; MICROPHONE_V1_FRAME_SAMPLES],
        );
        let driver_received = Arc::new(AtomicBool::new(false));
        let worker_received = Arc::clone(&driver_received);
        let worker = std::thread::spawn(move || {
            let _service = service;
            let mut buffer =
                [0_u8; size_of::<FrameMessage>() + size_of::<mach_msg_audit_trailer_t>() + 8];
            // SAFETY: buffer is writable and large enough for the clear plus audit trailer.
            let received = unsafe {
                mach_msg(
                    buffer.as_mut_ptr().cast::<mach_msg_header_t>(),
                    MACH_RCV_MSG | MACH_RCV_TRAILER_AUDIT_OPTIONS,
                    0,
                    u32::try_from(buffer.len()).unwrap(),
                    port,
                    MACH_PROBE_DEADLINE_MS,
                    MACH_PORT_NULL,
                )
            };
            assert_eq!(received, MACH_MSG_SUCCESS);
            let parsed = parse_received_frame(&buffer).expect("clear with audit trailer");
            assert_eq!(parsed.message.header.msgh_id, MSG_CLEAR);
            assert_eq!(parsed.message.generation, 42);
            assert_eq!(parsed.message.token, 9);
            worker_received.store(true, Ordering::Release);
            let mut reply = control_reply(
                &parsed.message,
                MSG_CLEAR,
                parsed.message.generation,
                parsed.message.token,
            )
            .expect("clear reply");
            send_frame_message(&mut reply).expect("clear ack");
        });

        send_clear_message(port, &rx, &mut clear).expect("clear send");
        worker.join().unwrap();
        assert!(driver_received.load(Ordering::Acquire));
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }

    #[test]
    fn clear_without_driver_ack_is_not_successful_teardown() {
        let service = MachReceiveRight::allocate().expect("service receive right");
        let port = service.as_name();
        // SAFETY: inserts a send right for the receive right just allocated in this task.
        let inserted = unsafe {
            mach2::mach_port::mach_port_insert_right(
                mach2::traps::mach_task_self(),
                port,
                port,
                mach2::message::MACH_MSG_TYPE_MAKE_SEND,
            )
        };
        assert_eq!(inserted, mach2::kern_return::KERN_SUCCESS);
        let (_tx, rx) = mpsc::sync_channel(1);
        let mut clear = frame_message(
            MACH_PORT_NULL,
            MSG_CLEAR,
            0,
            42,
            9,
            &[0; MICROPHONE_V1_FRAME_SAMPLES],
        );
        assert_eq!(
            send_clear_message(port, &rx, &mut clear),
            Err(MicrophoneDeviceError::DeviceUnavailable)
        );
    }

    #[test]
    fn mach_trailer_parser_handles_small_and_full_messages() {
        let mut port = MACH_PORT_NULL;
        // SAFETY: the current task port is valid and port points to writable storage.
        let allocated = unsafe {
            mach2::mach_port::mach_port_allocate(
                mach2::traps::mach_task_self(),
                mach2::port::MACH_PORT_RIGHT_RECEIVE,
                &mut port,
            )
        };
        assert_eq!(allocated, mach2::kern_return::KERN_SUCCESS);
        // SAFETY: inserts a send right for the receive right just allocated in this task.
        let inserted = unsafe {
            mach2::mach_port::mach_port_insert_right(
                mach2::traps::mach_task_self(),
                port,
                port,
                mach2::message::MACH_MSG_TYPE_MAKE_SEND,
            )
        };
        assert_eq!(inserted, mach2::kern_return::KERN_SUCCESS);

        let mut small = mach_msg_header_t {
            msgh_bits: MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0),
            msgh_size: u32::try_from(size_of::<mach_msg_header_t>()).unwrap(),
            msgh_remote_port: port,
            msgh_local_port: MACH_PORT_NULL,
            msgh_voucher_port: MACH_PORT_NULL,
            msgh_id: MSG_PROBE,
        };
        // SAFETY: small is an initialized header-only Mach message with a valid send right.
        let sent = unsafe {
            mach_msg(
                &mut small,
                MACH_SEND_MSG | MACH_SEND_TIMEOUT,
                small.msgh_size,
                0,
                MACH_PORT_NULL,
                MACH_SEND_DEADLINE_MS,
                MACH_PORT_NULL,
            )
        };
        assert_eq!(sent, MACH_MSG_SUCCESS);
        let mut small_buffer =
            [0_u8; size_of::<FrameMessage>() + size_of::<mach_msg_audit_trailer_t>() + 8];
        // SAFETY: buffer is writable and large enough for the small message plus audit trailer.
        let received = unsafe {
            mach_msg(
                small_buffer.as_mut_ptr().cast::<mach_msg_header_t>(),
                MACH_RCV_MSG | MACH_RCV_TRAILER_AUDIT_OPTIONS,
                0,
                u32::try_from(small_buffer.len()).unwrap(),
                port,
                0,
                MACH_PORT_NULL,
            )
        };
        assert_eq!(received, MACH_MSG_SUCCESS);
        let parsed = parse_received_frame(&small_buffer).expect("small message trailer");
        assert_eq!(parsed.message.header.msgh_id, MSG_PROBE);
        assert_eq!(
            parsed.message.header.msgh_size,
            size_of::<mach_msg_header_t>() as u32
        );

        let mut full = frame_message(
            port,
            MSG_FRAME,
            7,
            11,
            0x1234,
            &[4; MICROPHONE_V1_FRAME_SAMPLES],
        );
        let sent = send_frame_message(&mut full).expect("full send");
        assert_eq!(sent, ());
        let mut full_buffer =
            [0_u8; size_of::<FrameMessage>() + size_of::<mach_msg_audit_trailer_t>() + 8];
        // SAFETY: buffer is writable and large enough for the full message plus audit trailer.
        let received = unsafe {
            mach_msg(
                full_buffer.as_mut_ptr().cast::<mach_msg_header_t>(),
                MACH_RCV_MSG | MACH_RCV_TRAILER_AUDIT_OPTIONS,
                0,
                u32::try_from(full_buffer.len()).unwrap(),
                port,
                0,
                MACH_PORT_NULL,
            )
        };
        assert_eq!(received, MACH_MSG_SUCCESS);
        let parsed = parse_received_frame(&full_buffer).expect("full message trailer");
        assert_eq!(parsed.message.sequence, 7);
        assert_eq!(parsed.message.generation, 11);
        assert_eq!(parsed.message.token, 0x1234);
        assert_eq!(parsed.message.samples[0], 4);
    }

    // #630 characterisation, now driven through the shared receiver. The
    // Windows Pier pins the same traces (`hosts/windows/src/microphone_input.rs`)
    // and the shared receiver reproduces them
    // (`arcen_media::audio::microphone_ingress`); differences are reviewed
    // steps, named where they occur.

    #[derive(Debug, Default)]
    struct SinkLog {
        writes: Vec<i16>,
        clears: usize,
        dropped: bool,
    }

    #[derive(Debug, Default)]
    struct ScriptedSink {
        log: Arc<Mutex<SinkLog>>,
        writes: std::collections::VecDeque<Result<(), MicrophoneDeviceError>>,
    }

    impl MicrophoneDevice for ScriptedSink {
        fn write_frame(
            &mut self,
            _binding: &MicrophoneSessionBinding,
            frame: &[i16; MICROPHONE_V1_FRAME_SAMPLES],
        ) -> Result<(), MicrophoneDeviceError> {
            assert!(frame.iter().all(|sample| *sample == frame[0]));
            self.log.lock().unwrap().writes.push(frame[0]);
            self.writes.pop_front().unwrap_or(Ok(()))
        }

        fn clear(
            &mut self,
            _binding: &MicrophoneSessionBinding,
        ) -> Result<(), MicrophoneDeviceError> {
            self.log.lock().unwrap().clears += 1;
            Ok(())
        }
    }

    impl Drop for ScriptedSink {
        fn drop(&mut self) {
            if let Ok(mut log) = self.log.lock() {
                log.dropped = true;
            }
        }
    }

    fn pcm_stream(generation: u32) -> ResolvedMicrophoneStream {
        ResolvedMicrophoneStream {
            codec: Some(arcen_protocol::AudioCodec::Pcm),
            bitrate: arcen_media::audio::AudioBitrateTier::Off,
            generation,
            reason: arcen_protocol::messages::MicrophoneStreamReason::Enabled,
        }
    }

    fn test_ingress<D: MicrophoneDevice>(
        binding: MicrophoneSessionBinding,
        stream: ResolvedMicrophoneStream,
        device: D,
    ) -> Result<MicrophoneIngress<D>, MicrophoneIngressError> {
        let prepared = PreparedMicrophone::new(binding, stream)?;
        Ok(prepared.attach(device, CorrelationId::new("test-session").unwrap()))
    }

    fn pcm_frame(sequence: u32, generation: u32, value: i16) -> Vec<u8> {
        let header = arcen_protocol::encode_microphone_header(arcen_protocol::MicrophoneHeader {
            codec: arcen_protocol::AudioCodec::Pcm,
            sequence,
            timestamp_ms: (sequence - 1) * 20,
            generation,
        })
        .unwrap();
        [
            header.as_slice(),
            &value.to_le_bytes().repeat(MICROPHONE_V1_FRAME_SAMPLES),
        ]
        .concat()
    }

    #[test]
    fn characterised_trace_matches_the_windows_pier() {
        let sink = ScriptedSink::default();
        let log = Arc::clone(&sink.log);
        let mut ingress = test_ingress(binding(7), pcm_stream(7), sink).unwrap();
        let frame_bytes = pcm_frame(1, 7, 1).len() as u64;
        let mut malformed = pcm_frame(6, 7, 6);
        malformed.pop();

        // An active tick with nothing queued writes exact silence.
        assert_eq!(ingress.playout_tick(), Ok(MicrophoneFrameOutput::Silence));
        for sequence in 1..=3 {
            assert_eq!(
                ingress.ingest(&pcm_frame(sequence, 7, sequence as i16)),
                Ok(IngressEvent::Observed(MicrophoneIngestOutcome::Accepted))
            );
        }
        assert_eq!(
            ingress.ingest(&pcm_frame(3, 7, 3)),
            Ok(IngressEvent::Observed(
                MicrophoneIngestOutcome::DroppedDuplicate
            ))
        );
        assert_eq!(
            ingress.ingest(&pcm_frame(2, 7, 2)),
            Ok(IngressEvent::Observed(MicrophoneIngestOutcome::DroppedLate))
        );
        assert_eq!(
            ingress.ingest(&pcm_frame(4, 8, 4)),
            Ok(IngressEvent::Observed(
                MicrophoneIngestOutcome::DroppedWrongGeneration
            ))
        );
        assert_eq!(
            ingress.ingest(&malformed),
            Err(MicrophoneIngressError::MalformedFrame)
        );
        assert_eq!(
            ingress.ingest(&pcm_frame(5, 7, 5)),
            Ok(IngressEvent::Observed(
                MicrophoneIngestOutcome::AcceptedAfterGap { silence_frames: 1 }
            ))
        );
        assert_eq!(ingress.core.queued_frames(), 5);

        // An implausible jump stops the microphone: the frame is neither
        // decoded nor queued, and the order is not rebased on it, so the
        // frame after it is a jump too.
        for sequence in [40, 41] {
            assert_eq!(
                ingress.ingest(&pcm_frame(sequence, 7, sequence as i16)),
                Ok(IngressEvent::Stop(StopCause::Discontinuity))
            );
        }
        assert_eq!(ingress.core.queued_frames(), 5);
        assert_eq!(log.lock().unwrap().writes, [0]);

        let expected = MicrophoneStats {
            received_frames: 10,
            received_bytes: 10 * frame_bytes - 1,
            accepted_frames: 4,
            accepted_bytes: 4 * frame_bytes,
            duplicate_frames: 1,
            late_frames: 1,
            wrong_generation_frames: 1,
            rejected_discontinuities: 2,
            silence_frames: 2,
            underflow_frames: 1,
            decoder_errors: 1,
            ..MicrophoneStats::default()
        };
        assert_eq!(ingress.take_interval_stats(), expected);
        assert_eq!(ingress.take_interval_stats(), MicrophoneStats::default());
        assert_eq!(ingress.core.total_stats(), expected);

        // Stop clears the device once and closes the receiver: no later tick
        // writes and no later frame is decoded.
        assert_eq!(ingress.shutdown(), Ok(()));
        assert_eq!(ingress.shutdown(), Ok(()));
        assert_eq!(ingress.core.queued_frames(), 0);
        assert_eq!(ingress.playout_tick(), Err(MicrophoneIngressError::Closed));
        assert_eq!(
            ingress.ingest(&pcm_frame(50, 7, 50)),
            Err(MicrophoneIngressError::Closed)
        );
        drop(ingress);
        let log = log.lock().unwrap();
        assert_eq!(log.writes.len(), 1);
        assert_eq!(log.clears, 1);
        assert!(log.dropped);
    }

    #[test]
    fn characterised_sink_outcomes_match_the_windows_pier() {
        let mut sink = ScriptedSink::default();
        sink.writes = [
            Err(MicrophoneDeviceError::Backpressure),
            Err(MicrophoneDeviceError::Timeout),
            Err(MicrophoneDeviceError::DeviceRemoved),
            Err(MicrophoneDeviceError::StaleGeneration),
        ]
        .into();
        let log = Arc::clone(&sink.log);
        let mut ingress = test_ingress(binding(7), pcm_stream(7), sink).unwrap();
        for sequence in 1..=3 {
            ingress.ingest(&pcm_frame(sequence, 7, 5)).unwrap();
        }

        // A full mailbox drops that frame, without replay, and playout goes on.
        assert_eq!(ingress.playout_tick(), Ok(MicrophoneFrameOutput::Audio));
        // Every other fault is returned; only the first one is counted.
        for error in [
            MicrophoneDeviceError::Timeout,
            MicrophoneDeviceError::DeviceRemoved,
            MicrophoneDeviceError::StaleGeneration,
        ] {
            assert_eq!(
                ingress.playout_tick(),
                Err(MicrophoneIngressError::Device(error))
            );
        }
        // No fault closes the receiver: the next tick writes again.
        assert_eq!(ingress.playout_tick(), Ok(MicrophoneFrameOutput::Silence));
        assert_eq!(log.lock().unwrap().writes, [5, 5, 5, 0, 0]);

        let frame_bytes = pcm_frame(1, 7, 5).len() as u64;
        assert_eq!(
            ingress.core.total_stats(),
            MicrophoneStats {
                received_frames: 3,
                received_bytes: 3 * frame_bytes,
                accepted_frames: 3,
                accepted_bytes: 3 * frame_bytes,
                transport_backpressure_drops: 1,
                backend_timeouts: 1,
                silence_frames: 2,
                underflow_frames: 2,
                ..MicrophoneStats::default()
            }
        );
    }

    #[test]
    fn characterised_constructor_failure_drops_the_unused_device() {
        for (stream, error) in [
            (
                pcm_stream(8),
                MicrophoneIngressError::Device(MicrophoneDeviceError::StaleGeneration),
            ),
            (
                ResolvedMicrophoneStream::disabled(
                    7,
                    arcen_protocol::messages::MicrophoneStreamReason::DisabledByClient,
                ),
                MicrophoneIngressError::Decode(MicrophoneDecodeError::Disabled),
            ),
        ] {
            let sink = ScriptedSink::default();
            let log = Arc::clone(&sink.log);
            assert_eq!(test_ingress(binding(7), stream, sink).err(), Some(error));
            let log = log.lock().unwrap();
            assert!(log.dropped);
            assert_eq!(log.clears, 0);
        }
    }

    type FieldRecords = Arc<Mutex<Vec<std::collections::BTreeMap<String, String>>>>;

    struct FieldLog(FieldRecords);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for FieldLog {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _context: tracing_subscriber::layer::Context<'_, S>,
        ) {
            struct Fields<'a>(&'a mut std::collections::BTreeMap<String, String>);
            impl tracing::field::Visit for Fields<'_> {
                fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                    self.0.insert(field.name().to_owned(), value.to_owned());
                }
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    self.0.insert(field.name().to_owned(), format!("{value:?}"));
                }
            }
            let mut fields = std::collections::BTreeMap::new();
            event.record(&mut Fields(&mut fields));
            self.0.lock().unwrap().push(fields);
        }
    }

    #[test]
    fn native_teardown_reports_pre_clear_depth_and_counts_its_fault_once() {
        use tracing_subscriber::layer::SubscriberExt;

        let _records = TEARDOWN_RECORD_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let timeout = MicrophoneDeviceError::Timeout;
        let removed = MicrophoneDeviceError::DeviceRemoved;
        for (clear, stop, expected) in [
            (Ok(()), Ok(()), Ok(())),
            (Err(timeout), Ok(()), Err(timeout)),
            (Ok(()), Err(removed), Err(removed)),
            (Err(timeout), Err(removed), Err(timeout)),
        ] {
            let records = FieldRecords::default();
            let subscriber = tracing_subscriber::registry().with(FieldLog(Arc::clone(&records)));
            let mut ingress = test_ingress(
                binding(7),
                pcm_stream(7),
                NativeMicrophoneDevice::scripted_for_test(clear, stop),
            )
            .unwrap();
            for sequence in 1..=3 {
                ingress.ingest(&pcm_frame(sequence, 7, 1)).unwrap();
            }
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap();
            let result = tracing::subscriber::with_default(subscriber, || {
                runtime.block_on(ingress.shutdown_wait("characterisation"))
            });

            // The clear result wins over the stop result and is counted once;
            // a failed teardown is its own event, as on Windows (#630).
            assert_eq!(result, expected.map_err(MicrophoneIngressError::Device));
            assert_eq!(ingress.core.queued_frames(), 0);
            let records = records.lock().unwrap();
            let summaries: Vec<_> = records
                .iter()
                .filter(|record| {
                    record
                        .get("event")
                        .is_some_and(|event| event.starts_with("mic_macos_"))
                })
                .collect();
            assert_eq!(summaries.len(), 1);
            let summary = summaries[0];
            let (event, timeouts, failures) = match expected {
                Ok(()) => ("mic_macos_feeder_stopped", "0", "0"),
                Err(MicrophoneDeviceError::Timeout) => ("mic_macos_feeder_timeout", "1", "0"),
                Err(_) => ("mic_macos_device_removed", "0", "1"),
            };
            assert_eq!(summary["event"], event);
            assert_eq!(summary["jitter_depth"], "3");
            assert_eq!(summary["accepted_frames"], "3");
            assert_eq!(summary["feeder_timeouts"], timeouts);
            assert_eq!(summary["device_failures"], failures);
            assert_eq!(summary["stop_reason"], "characterisation");
            if expected.is_err() {
                assert_eq!(summary["cleanup_verified"], "true");
            }
        }
    }

    #[test]
    fn a_scripted_reply_slower_than_the_native_deadlines_is_not_a_timeout() {
        let _records = TEARDOWN_RECORD_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let slow = CONTROL_DEADLINE.max(DEVICE_LIFECYCLE_DEADLINE) + Duration::from_millis(50);
        let mut ingress = test_ingress(
            binding(7),
            pcm_stream(7),
            NativeMicrophoneDevice::scripted_with_reply_delay(Ok(()), Ok(()), slow),
        )
        .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        assert_eq!(runtime.block_on(ingress.shutdown_wait("slow")), Ok(()));
    }
}
