// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Lab only (`usb-forward-lab`, never in a release Pier):
//! `arcen-pier usb-forward-lab [SECONDS]` plays a synthetic HID game pad,
//! as a Deck would, through this Pier's own forwarding path: the agent's
//! loopback endpoint, admission, the input gate, the node proof and the
//! service's `usbip.exe` leases, all in one elevated process on the lab
//! host. The pad sweeps its X axis and walks its buttons at 50 Hz, so a
//! HID reader or `joy.cpl` sees it move. The console check is skipped (an
//! SSH session is not the console); everything else is the product path.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use arcen_protocol::messages::{UsbHardDeviceMsg, UsbHidReportDescriptorMsg};
use arcen_usb_bridge::{
    control_dispatch, parse_configuration_descriptor, AlternateSetting, BackendStatus,
    CapturedDeviceFacts, CapturedUsbDevice, CompletionSink, ControlDispatch, ControlOperation,
    ControlResponse, DescriptorError, DeviceSnapshot, EmulatedUsbFunction, EndpointAddress,
    InterfaceNumber, InterfaceReportDescriptor, PendingCompletion, SetupPacket, SyntheticDevice,
    TransferDirection, TransferKind, UrbId, UsbDeviceId, UsbSpeed, ARCEN_LAB_VENDOR_ID,
};
use tokio::sync::mpsc;

use super::broker::UsbipService;
use super::forwarding::{DeviceForwarding, Outbound};
use super::{ForwardPlan, UsbipRequest};

const PRODUCT_ID: u16 = 0xa2d1;
const IN: EndpointAddress = EndpointAddress(0x81);
const SERIAL: &str = "ARCENLAB0001";
const REPORT: &[u8] = &[
    0x05, 0x01, 0x09, 0x05, 0xa1, 0x01, // Generic Desktop, Game Pad, Application
    0x05, 0x09, 0x19, 0x01, 0x29, 0x10, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x10, 0x81,
    0x02, // 16 buttons
    0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x09, 0x32, 0x09, 0x35, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75,
    0x08, 0x95, 0x04, 0x81, 0x02, // X, Y, Z, Rz
    0x09, 0x39, 0x15, 0x00, 0x25, 0x07, 0x35, 0x00, 0x46, 0x3b, 0x01, 0x65, 0x14, 0x75, 0x04, 0x95,
    0x01, 0x81, 0x42, // hat with a null state
    0x65, 0x00, 0x81, 0x03, // padding
    0xc0,
];

struct LabPad {
    configuration: u8,
    idle: u8,
    report: Arc<Mutex<[u8; 7]>>,
}

fn configuration() -> Vec<u8> {
    let [low, high] = u16::try_from(REPORT.len()).unwrap_or(0).to_le_bytes();
    vec![
        9, 2, 34, 0, 1, 1, 0, 0x80, 50, // one configuration, bus powered
        9, 4, 0, 0, 1, 3, 0, 0, 0, // HID interface
        9, 0x21, 0x11, 0x01, 0, 1, 0x22, low, high, // HID 1.11
        7, 5, 0x81, 3, 8, 0, 4, // interrupt IN, 8 bytes, 4 ms
    ]
}

fn string(text: &str) -> Vec<u8> {
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut out = vec![u8::try_from(2 + units.len() * 2).unwrap_or(u8::MAX), 3];
    for unit in units {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

fn data(mut bytes: Vec<u8>, length: u16) -> ControlResponse {
    bytes.truncate(usize::from(length));
    ControlResponse::Data(bytes)
}

impl EmulatedUsbFunction for LabPad {
    fn captured_facts(&self) -> Result<CapturedDeviceFacts, DescriptorError> {
        Ok(CapturedDeviceFacts {
            snapshot: DeviceSnapshot {
                id: UsbDeviceId {
                    vendor_id: ARCEN_LAB_VENDOR_ID,
                    product_id: PRODUCT_ID,
                    bcd_device: 0x0100,
                },
                device_class: 0,
                configuration: parse_configuration_descriptor(&configuration())?,
            },
            speed: UsbSpeed::Full,
            report_descriptors: vec![InterfaceReportDescriptor {
                interface: 0,
                descriptor: REPORT.to_vec(),
            }],
        })
    }

    fn control(&mut self, setup: SetupPacket, _data: &[u8]) -> ControlResponse {
        let direction_in = setup.request_type & 0x80 != 0;
        let kind = (setup.request_type >> 5) & 0x03;
        let recipient = setup.request_type & 0x1f;
        match (kind, setup.request, direction_in, recipient) {
            (0, 0x00, true, _) => data(vec![0, 0], setup.length),
            (0, 0x01, false, 2) => ControlResponse::Ack,
            (0, 0x06, true, 0 | 1) => {
                let bytes = match (setup.descriptor_type(), setup.descriptor_index()) {
                    (1, 0) => {
                        let [vl, vh] = ARCEN_LAB_VENDOR_ID.to_le_bytes();
                        let [pl, ph] = PRODUCT_ID.to_le_bytes();
                        vec![18, 1, 0, 2, 0, 0, 0, 64, vl, vh, pl, ph, 0, 1, 1, 2, 3, 1]
                    }
                    (2, 0) => configuration(),
                    (3, 0) => vec![4, 3, 0x09, 0x04],
                    (3, 1) => string("Arcen Lab"),
                    (3, 2) => string("Arcen Lab Gamepad"),
                    (3, 3) => string(SERIAL),
                    (0x21, 0) => configuration()[18..27].to_vec(),
                    (0x22, 0) => REPORT.to_vec(),
                    _ => return ControlResponse::Stall,
                };
                data(bytes, setup.length)
            }
            (0, 0x08, true, 0) => data(vec![self.configuration], setup.length),
            (0, 0x09, false, 0) if setup.value <= 1 => {
                self.configuration = u8::try_from(setup.value).unwrap_or_default();
                ControlResponse::Ack
            }
            (0, 0x0a, true, 1) => data(vec![0], setup.length),
            (0, 0x0b, false, 1) if setup.value == 0 => ControlResponse::Ack,
            (1, 0x01, true, 1) => data(
                self.report
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .to_vec(),
                setup.length,
            ),
            (1, 0x02, true, 1) => data(vec![self.idle], setup.length),
            (1, 0x03, true, 1) => data(vec![1], setup.length),
            (1, 0x0a, false, 1) => {
                self.idle = setup.value.to_be_bytes()[0];
                ControlResponse::Ack
            }
            (1, 0x09 | 0x0b, false, 1) => ControlResponse::Ack,
            _ => ControlResponse::Stall,
        }
    }

    fn primary_interrupt_in(&self) -> EndpointAddress {
        IN
    }

    fn has_interrupt_in(&self, endpoint: EndpointAddress) -> bool {
        endpoint == IN
    }

    fn has_alternate(&self, interface: InterfaceNumber, alternate: AlternateSetting) -> bool {
        interface.0 == 0 && alternate.0 == 0
    }
}

struct Sink(mpsc::UnboundedSender<(UrbId, BackendStatus, Vec<u8>)>);

impl CompletionSink for Sink {
    fn complete(&self, urb: UrbId, status: BackendStatus, data: Vec<u8>) {
        let _ = self.0.send((urb, status, data));
    }
}

/// What the Deck's side saw, for the summary.
#[derive(Default, Debug)]
struct Tally {
    submits: u64,
    cancels: u64,
    interrupt_in: u64,
    completions: u64,
    records: Vec<String>,
    controls: BTreeMap<String, u64>,
}

/// Runs the lab pad for `seconds`, then gives it back; prints what happened.
///
/// # Errors
///
/// The pad could not be built or the session could not be read.
pub(crate) async fn run(seconds: u64) -> Result<(), String> {
    let policy = arcen_usb_bridge::HidForwardPolicy::default();
    let plan = ForwardPlan {
        unavailable: super::unavailable_reason(Default::default()).await,
        policy,
        records: true,
        deck_forwards: true,
        hello_device: None,
        others: 0,
    };
    println!(
        "usbip-win2: {}",
        plan.unavailable.as_deref().unwrap_or("qualified")
    );
    let mut forwarding = DeviceForwarding::new(plan).lab_without_console();
    let session = own_session()?;
    let mut service = UsbipService::new(session, std::process::id()).lab_without_console();
    let report = Arc::new(Mutex::new([0_u8, 0, 0x80, 0x80, 0x80, 0x80, 0x08]));
    let (device, handle) = SyntheticDevice::emulate(LabPad {
        configuration: 0,
        idle: 0,
        report: Arc::clone(&report),
    })
    .map_err(|error| error.to_string())?;
    let (sink_tx, mut completions) = mpsc::unbounded_channel();
    let sink: Arc<dyn CompletionSink> = Arc::new(Sink(sink_tx));
    let message = lab_message();
    let mut tally = Tally::default();
    // urb -> (generation, OUT length)
    let mut in_flight: BTreeMap<u32, (arcen_usb_bridge::AttachmentGeneration, u32)> =
        BTreeMap::new();
    let started = Instant::now();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(seconds);
    let mut pump = tokio::time::interval(Duration::from_millis(20));
    let mut step = 0_u32;
    let mut pending: Vec<Outbound> = forwarding.attach(1, message.clone(), "lab").await;
    let mut detached = false;
    loop {
        for out in std::mem::take(&mut pending) {
            match out {
                Outbound::Text(text) => {
                    if let Some(request) = UsbipRequest::decode(&text) {
                        service.request(request);
                    } else {
                        println!("[{:>7.3}] record {text}", started.elapsed().as_secs_f64());
                        tally.records.push(text);
                    }
                }
                Outbound::Binary(frame) => deck(&device, &sink, &frame, &mut in_flight, &mut tally),
            }
        }
        tokio::select! {
            event = forwarding.next_event() => pending = forwarding.handle(event).await,
            Some(reply) = service.next_reply() => forwarding.deliver(reply),
            Some((urb, status, data)) = completions.recv() => {
                let Some((generation, out)) = in_flight.remove(&urb.get()) else { continue };
                tally.completions += 1;
                let actual = if data.is_empty() { out } else { u32::try_from(data.len()).unwrap_or(0) };
                let frame = arcen_protocol::encode_usb_urb_complete(
                    arcen_protocol::UsbUrbCompletionHeader { generation, urb_id: urb, status: status.urb_status(), actual_length: actual },
                    &data,
                ).map_err(|error| format!("{error:?}"))?;
                if let Some(out) = forwarding.deck_frame(&frame).await {
                    pending = out;
                }
            }
            _ = pump.tick() => {
                step = step.wrapping_add(1);
                let mut current = report.lock().unwrap_or_else(PoisonError::into_inner);
                let buttons = 1_u16 << ((step / 25) % 16);
                current[0..2].copy_from_slice(&buttons.to_le_bytes());
                current[2] = u8::try_from(step % 256).unwrap_or(0);
                handle.push_report(current.to_vec());
            }
            () = tokio::time::sleep_until(deadline), if !detached => {
                println!("[{:>7.3}] giving the pad back", started.elapsed().as_secs_f64());
                pending = forwarding.detach(1, "lab run finished").await;
                detached = true;
            }
            () = tokio::time::sleep_until(deadline + Duration::from_secs(8)), if detached => break,
        }
    }
    service.release_all("lab run finished").await;
    println!(
        "summary: submits {} cancels {} interrupt IN {} completions {} controls {:?}",
        tally.submits, tally.cancels, tally.interrupt_in, tally.completions, tally.controls
    );
    Ok(())
}

fn lab_message() -> UsbHardDeviceMsg {
    UsbHardDeviceMsg {
        vendor_id: ARCEN_LAB_VENDOR_ID,
        product_id: PRODUCT_ID,
        bcd_device: 0x0100,
        device_class: 0,
        speed: UsbSpeed::Full,
        hid_report_descriptors: vec![UsbHidReportDescriptorMsg::new(0, REPORT)],
        serial_number: Some(SERIAL.to_owned()),
    }
}

/// `usb-forward-lab race N`: N times, the agent asks for an attach and the
/// attachment ends at once (as a Deck that disconnects during the attach),
/// after a delay that walks 0–95 ms across the runs. The service must leave
/// nothing imported and no reconnect running; `usbip port` is printed at
/// the end.
///
/// # Errors
///
/// The session could not be read.
pub(crate) async fn race(runs: u32) -> Result<(), String> {
    let policy = arcen_usb_bridge::HidForwardPolicy::default();
    let unavailable = super::unavailable_reason(Default::default()).await;
    println!(
        "usbip-win2: {}",
        unavailable.as_deref().unwrap_or("qualified")
    );
    let session = own_session()?;
    for run in 0..runs {
        let plan = ForwardPlan {
            unavailable: unavailable.clone(),
            policy: policy.clone(),
            records: true,
            deck_forwards: true,
            hello_device: None,
            others: 0,
        };
        let mut forwarding = DeviceForwarding::new(plan).lab_without_console();
        let service = UsbipService::new(session, std::process::id()).lab_without_console();
        let started = Instant::now();
        let mut pending = forwarding.attach(1, lab_message(), "lab race").await;
        let mut asked = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !asked {
            for out in std::mem::take(&mut pending) {
                if let Outbound::Text(text) = out {
                    if let Some(request) = UsbipRequest::decode(&text) {
                        service.request(request);
                        asked = true;
                    }
                }
            }
            if asked {
                break;
            }
            tokio::select! {
                event = forwarding.next_event() => pending = forwarding.handle(event).await,
                () = tokio::time::sleep_until(deadline) => break,
            }
        }
        let delay = Duration::from_millis(u64::from(run % 20) * 5);
        tokio::time::sleep(delay).await;
        service
            .release_all("lab race: the Deck left during the attach")
            .await;
        drop(forwarding);
        println!(
            "race {run}: asked={asked} delay={}ms released after {} ms",
            delay.as_millis(),
            started.elapsed().as_millis()
        );
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    let output = super::client::run(&arcen_usb_bridge::windows_usbip::port_list_args())
        .await
        .unwrap_or_else(|error| error);
    let imports = arcen_usb_bridge::windows_usbip::parse_imported_ports(&output);
    println!(
        "race done: {} loopback imports left\n{output}",
        arcen_usb_bridge::windows_usbip::loopback_imports(&imports).count()
    );
    Ok(())
}

/// `usb-forward-lab harden-proof [PID]`: starts two children of this
/// program as the calling user, one with the session agent's security
/// descriptors and one without, and tries to open each with the rights an
/// injector needs. With PID, also prints that process's DACL (run as an
/// administrator against a live session agent).
///
/// # Errors
///
/// A child could not be started.
#[cfg(windows)]
pub(crate) fn harden_proof(pid: Option<u32>) -> Result<(), String> {
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL};
    use windows::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW,
        ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
        SE_KERNEL_OBJECT,
    };
    use windows::Win32::Security::{
        DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
    };
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows::Win32::System::Threading::{
        CreateProcessW, GetCurrentProcess, OpenProcess, OpenProcessToken, OpenThread,
        TerminateProcess, CREATE_NO_WINDOW, PROCESS_ACCESS_RIGHTS, PROCESS_INFORMATION,
        STARTUPINFOW, THREAD_ACCESS_RIGHTS,
    };
    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(Some(0)).collect()
    }
    let threads_of = |pid: u32| -> Vec<u32> {
        let mut found = Vec::new();
        // SAFETY: a snapshot handle, closed below.
        let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) }) else {
            return found;
        };
        let mut entry = THREADENTRY32 {
            dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        // SAFETY: a live snapshot and a sized entry.
        let mut more = unsafe { Thread32First(snapshot, &mut entry) }.is_ok();
        while more {
            if entry.th32OwnerProcessID == pid {
                found.push(entry.th32ThreadID);
            }
            // SAFETY: as above.
            more = unsafe { Thread32Next(snapshot, &mut entry) }.is_ok();
        }
        // SAFETY: from CreateToolhelp32Snapshot.
        let _ = unsafe { CloseHandle(snapshot) };
        found
    };
    let mut token = HANDLE::default();
    // SAFETY: the pseudo handle and out-parameter are valid.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
        .map_err(|error| error.to_string())?;
    let sid = crate::auth::token_string_sid(token);
    // SAFETY: the token came from OpenProcessToken.
    let _ = unsafe { CloseHandle(token) };
    let sid = sid?;
    let user = std::env::var("USERNAME").unwrap_or_default();
    println!("caller {user} {sid}");
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let spawn = |hardened: bool| -> Result<(u32, HANDLE), String> {
        let process_sddl = crate::windows_session::agent_process_sddl(&sid);
        let thread_sddl = crate::windows_session::agent_thread_sddl(&sid);
        let mut descriptors = [PSECURITY_DESCRIPTOR::default(); 2];
        for (descriptor, sddl) in descriptors.iter_mut().zip([&process_sddl, &thread_sddl]) {
            let text = wide(sddl);
            // SAFETY: NUL-terminated text; freed below.
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    PCWSTR(text.as_ptr()),
                    SDDL_REVISION_1,
                    descriptor,
                    None,
                )
            }
            .map_err(|error| error.to_string())?;
        }
        let attributes = descriptors.map(|descriptor| SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: false.into(),
        });
        let mut command = wide(&format!(
            "\"{}\" usb-forward-lab {}",
            exe.display(),
            if hardened { "sleep-guarded" } else { "sleep" }
        ));
        let startup = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            ..Default::default()
        };
        let mut info = PROCESS_INFORMATION::default();
        // SAFETY: valid buffers; the descriptors live through the call.
        let created = unsafe {
            CreateProcessW(
                None,
                PWSTR(command.as_mut_ptr()),
                hardened.then_some(&attributes[0] as *const _),
                hardened.then_some(&attributes[1] as *const _),
                false,
                CREATE_NO_WINDOW,
                None,
                None,
                &startup,
                &mut info,
            )
        };
        for descriptor in descriptors {
            // SAFETY: LocalAlloc'd by the conversion.
            unsafe {
                let _ = LocalFree(HLOCAL(descriptor.0));
            }
        }
        created.map_err(|error| error.to_string())?;
        // SAFETY: the thread handle is not needed.
        let _ = unsafe { CloseHandle(info.hThread) };
        Ok((info.dwProcessId, info.hProcess))
    };
    let rights: [(&str, u32); 7] = [
        ("PROCESS_VM_WRITE", 0x20),
        ("PROCESS_VM_OPERATION", 0x8),
        ("PROCESS_CREATE_THREAD", 0x2),
        ("PROCESS_DUP_HANDLE", 0x40),
        ("WRITE_DAC", 0x4_0000),
        ("PROCESS_VM_READ", 0x10),
        ("PROCESS_QUERY_LIMITED_INFORMATION", 0x1000),
    ];
    for hardened in [false, true] {
        let (child, handle) = spawn(hardened)?;
        std::thread::sleep(Duration::from_millis(1500));
        for (name, right) in rights {
            // SAFETY: plain OpenProcess; a handle is closed at once.
            let opened = unsafe { OpenProcess(PROCESS_ACCESS_RIGHTS(right), false, child) };
            let verdict = match opened {
                Ok(opened) => {
                    // SAFETY: from OpenProcess.
                    let _ = unsafe { CloseHandle(opened) };
                    "GRANTED".to_owned()
                }
                Err(error) => format!("denied ({error})"),
            };
            println!(
                "{} child {child}: OpenProcess {name}: {verdict}",
                if hardened {
                    "agent-descriptor"
                } else {
                    "default"
                }
            );
        }
        for (name, right) in [
            ("THREAD_SET_CONTEXT", 0x10_u32),
            ("THREAD_SUSPEND_RESUME", 0x2),
            ("THREAD_QUERY_LIMITED_INFORMATION", 0x800),
        ] {
            let mut verdicts = Vec::new();
            for thread in threads_of(child) {
                // SAFETY: plain OpenThread; a handle is closed at once.
                let opened = unsafe { OpenThread(THREAD_ACCESS_RIGHTS(right), false, thread) };
                verdicts.push(match opened {
                    Ok(opened) => {
                        // SAFETY: from OpenThread.
                        let _ = unsafe { CloseHandle(opened) };
                        "GRANTED"
                    }
                    Err(_) => "denied",
                });
            }
            println!(
                "{} child {child}: OpenThread {name} on its {} threads: {}",
                if hardened {
                    "agent-descriptor"
                } else {
                    "default"
                },
                verdicts.len(),
                verdicts.join(",")
            );
        }
        // SAFETY: our own child.
        unsafe {
            let _ = TerminateProcess(handle, 0);
            let _ = CloseHandle(handle);
        }
    }
    if let Some(pid) = pid {
        // SAFETY: READ_CONTROL only; closed below.
        let process = unsafe { OpenProcess(PROCESS_ACCESS_RIGHTS(0x2_0000), false, pid) }
            .map_err(|error| format!("open {pid}: {error}"))?;
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: a live handle; freed below.
        let status = unsafe {
            GetSecurityInfo(
                process,
                SE_KERNEL_OBJECT,
                DACL_SECURITY_INFORMATION,
                None,
                None,
                None,
                None,
                Some(&mut descriptor),
            )
        };
        // SAFETY: from OpenProcess.
        let _ = unsafe { CloseHandle(process) };
        if status.is_ok() {
            let mut text = PWSTR::null();
            // SAFETY: as in the service's controller read.
            if unsafe {
                ConvertSecurityDescriptorToStringSecurityDescriptorW(
                    descriptor,
                    SDDL_REVISION_1,
                    DACL_SECURITY_INFORMATION,
                    &mut text,
                    None,
                )
            }
            .is_ok()
            {
                // SAFETY: a NUL-terminated string from the call.
                println!(
                    "process {pid} DACL: {}",
                    unsafe { text.to_string() }.unwrap_or_default()
                );
                // SAFETY: LocalAlloc'd by the call.
                unsafe {
                    let _ = LocalFree(HLOCAL(text.0.cast()));
                }
            }
            // SAFETY: LocalAlloc'd by GetSecurityInfo.
            unsafe {
                let _ = LocalFree(HLOCAL(descriptor.0));
            }
        } else {
            println!("process {pid} DACL unreadable: {}", status.0);
        }
    }
    Ok(())
}

/// The Deck's side: a submit or cancel frame to the synthetic pad.
fn deck(
    device: &SyntheticDevice<LabPad>,
    sink: &Arc<dyn CompletionSink>,
    frame: &[u8],
    in_flight: &mut BTreeMap<u32, (arcen_usb_bridge::AttachmentGeneration, u32)>,
    tally: &mut Tally,
) {
    if let Ok((_, urb)) = arcen_protocol::decode_usb_urb_cancel(frame) {
        tally.cancels += 1;
        device.cancel(urb);
        return;
    }
    let Ok((header, payload)) = arcen_protocol::decode_usb_urb_submit(frame) else {
        return;
    };
    tally.submits += 1;
    in_flight.insert(
        header.urb_id.get(),
        (header.generation, u32::try_from(payload.len()).unwrap_or(0)),
    );
    let completion = PendingCompletion::new(
        header.urb_id,
        Arc::new(AtomicBool::new(false)),
        Arc::clone(sink),
    );
    let length = usize::try_from(header.declared_length).unwrap_or(0);
    let timeout = Duration::from_secs(5);
    match header.transfer_kind {
        TransferKind::Control => {
            let Some(setup) = header.setup else {
                completion.complete(BackendStatus::Protocol, Vec::new());
                return;
            };
            *tally
                .controls
                .entry(format!("{:02x}/{:02x}", setup.request_type, setup.request))
                .or_default() += 1;
            let operation = match control_dispatch(setup, 1) {
                ControlDispatch::Ack => {
                    completion.complete(BackendStatus::Completed, Vec::new());
                    return;
                }
                ControlDispatch::Stall => {
                    completion.complete(BackendStatus::Stall, Vec::new());
                    return;
                }
                ControlDispatch::SetInterface {
                    interface,
                    alternate,
                } => ControlOperation::SelectAlternateSetting {
                    interface: InterfaceNumber(interface),
                    alternate: AlternateSetting(alternate),
                },
                ControlDispatch::ClearHalt(endpoint) => ControlOperation::ClearHalt {
                    endpoint: EndpointAddress(endpoint),
                },
                ControlDispatch::Transfer if setup.request_type & 0x80 != 0 => {
                    ControlOperation::Transfer {
                        setup,
                        data: Vec::new(),
                        in_length: length,
                    }
                }
                ControlDispatch::Transfer => ControlOperation::Transfer {
                    setup,
                    data: payload.to_vec(),
                    in_length: 0,
                },
            };
            device.submit_control(operation, timeout, completion);
        }
        TransferKind::Interrupt if header.endpoint.direction() == TransferDirection::In => {
            tally.interrupt_in += 1;
            device.submit_interrupt_in(header.endpoint, length, completion);
        }
        TransferKind::Interrupt => {
            device.submit_interrupt_out(header.endpoint, payload.to_vec(), timeout, completion);
        }
    }
}

fn own_session() -> Result<u32, String> {
    #[cfg(windows)]
    {
        let mut session = 0_u32;
        // SAFETY: the out-parameter is valid.
        unsafe {
            windows::Win32::System::RemoteDesktop::ProcessIdToSessionId(
                std::process::id(),
                &mut session,
            )
        }
        .map_err(|error| error.to_string())?;
        Ok(session)
    }
    #[cfg(not(windows))]
    {
        Err("Windows only".to_owned())
    }
}

/// `usb-forward-lab agent-proof OUTDIR`, run as SYSTEM: logs the lab user
/// in (`ARCEN_LAB_USER`, `ARCEN_LAB_PASSWORD`) and starts, on a private
/// desktop, two `target` processes of that user, one exactly as the service
/// starts a session agent (High integrity, the agent's descriptors and
/// mitigation policy) and one plain, then an `attack` process of the same
/// user at its normal integrity. The attacker races `OpenThread` on every
/// fresh thread of each target and installs a global `WH_GETMESSAGE` hook
/// with the DLL in `ARCEN_LAB_HOOKDLL`, which records every process it
/// loads into.
///
/// # Errors
///
/// The user could not be logged in, or a process could not be started.
#[cfg(windows)]
pub(crate) fn agent_proof(outdir: &str) -> Result<(), String> {
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        LogonUserW, LOGON32_LOGON_INTERACTIVE, LOGON32_PROVIDER_DEFAULT, SECURITY_ATTRIBUTES,
    };
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, CloseWindowStation, CreateDesktopW, CreateWindowStationW,
        GetProcessWindowStation, SetProcessWindowStation, DESKTOP_CONTROL_FLAGS,
    };
    use windows::Win32::System::Threading::{
        CreateProcessAsUserW, TerminateProcess, WaitForSingleObject, CREATE_NO_WINDOW,
        EXTENDED_STARTUPINFO_PRESENT, PROCESS_INFORMATION, STARTUPINFOEXW, STARTUPINFOW,
    };
    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(Some(0)).collect()
    }
    let user = std::env::var("ARCEN_LAB_USER").map_err(|_| "ARCEN_LAB_USER".to_owned())?;
    let password =
        std::env::var("ARCEN_LAB_PASSWORD").map_err(|_| "ARCEN_LAB_PASSWORD".to_owned())?;
    let dll = std::env::var("ARCEN_LAB_HOOKDLL").map_err(|_| "ARCEN_LAB_HOOKDLL".to_owned())?;
    let mut token = HANDLE::default();
    let (user_w, dot, password_w) = (wide(&user), wide("."), wide(&password));
    // SAFETY: NUL-terminated strings; the token is closed below.
    unsafe {
        LogonUserW(
            PCWSTR(user_w.as_ptr()),
            PCWSTR(dot.as_ptr()),
            PCWSTR(password_w.as_ptr()),
            LOGON32_LOGON_INTERACTIVE,
            LOGON32_PROVIDER_DEFAULT,
            &mut token,
        )
    }
    .map_err(|error| format!("LogonUserW({user}): {error}"))?;
    let sid = crate::auth::token_string_sid(token)?;
    println!("lab user {user} {sid}");
    // A private window station and desktop every account may use, so the
    // user's processes share one desktop (hooks are per desktop).
    let open_sddl = crate::windows_session::AgentDescriptor::from_sddl("D:(A;;GA;;;WD)")?;
    let open = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: open_sddl.0 .0,
        bInheritHandle: false.into(),
    };
    let station_name = wide("ArcenLabWs");
    // SAFETY: a new window station with the open descriptor.
    let station =
        unsafe { CreateWindowStationW(PCWSTR(station_name.as_ptr()), 0, 0x037F, Some(&open)) }
            .map_err(|error| format!("CreateWindowStationW: {error}"))?;
    // SAFETY: plain window-station switches of this process.
    let previous = unsafe { GetProcessWindowStation() }.map_err(|error| error.to_string())?;
    unsafe { SetProcessWindowStation(station) }.map_err(|error| error.to_string())?;
    let desktop_name = wide("Default");
    // SAFETY: a new desktop on the new window station.
    let desktop = unsafe {
        CreateDesktopW(
            PCWSTR(desktop_name.as_ptr()),
            PCWSTR::null(),
            None,
            DESKTOP_CONTROL_FLAGS(0),
            0x01FF,
            Some(&open),
        )
    }
    .map_err(|error| format!("CreateDesktopW: {error}"));
    // SAFETY: back to this process's own window station.
    let _ = unsafe { SetProcessWindowStation(previous) };
    let desktop = desktop?;
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let spawn = |args: &str, agent: bool| -> Result<(u32, HANDLE), String> {
        let mut duplicate = HANDLE::default();
        // SAFETY: a primary token duplicate, closed below.
        unsafe {
            windows::Win32::Security::DuplicateTokenEx(
                token,
                windows::Win32::Security::TOKEN_ALL_ACCESS,
                None,
                windows::Win32::Security::SecurityIdentification,
                windows::Win32::Security::TokenPrimary,
                &mut duplicate,
            )
        }
        .map_err(|error| error.to_string())?;
        let process_descriptor = crate::windows_session::AgentDescriptor::from_sddl(
            &crate::windows_session::agent_process_sddl(&sid),
        )?;
        let thread_descriptor = crate::windows_session::AgentDescriptor::from_sddl(
            &crate::windows_session::agent_thread_sddl(&sid),
        )?;
        let attributes = crate::windows_session::agent_attribute_list(Vec::new())?;
        if agent {
            crate::windows_session::raise_agent_integrity(duplicate)?;
        }
        let process_attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: process_descriptor.0 .0,
            bInheritHandle: false.into(),
        };
        let thread_attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: thread_descriptor.0 .0,
            bInheritHandle: false.into(),
        };
        let mut desktop_path = wide(r"ArcenLabWs\Default");
        let startup = STARTUPINFOEXW {
            StartupInfo: STARTUPINFOW {
                cb: std::mem::size_of::<STARTUPINFOEXW>() as u32,
                lpDesktop: PWSTR(desktop_path.as_mut_ptr()),
                ..Default::default()
            },
            lpAttributeList: if agent {
                attributes.raw
            } else {
                windows::Win32::System::Threading::LPPROC_THREAD_ATTRIBUTE_LIST(std::ptr::null_mut())
            },
        };
        let mut command = wide(&format!("\"{}\" usb-forward-lab {args}", exe.display()));
        let mut info = PROCESS_INFORMATION::default();
        eprintln!("[{:?}] creating `{args}`", std::time::SystemTime::now());
        // SAFETY: valid buffers; descriptors and attributes live through the call.
        let created = unsafe {
            CreateProcessAsUserW(
                duplicate,
                None,
                PWSTR(command.as_mut_ptr()),
                agent.then_some(std::ptr::from_ref(&process_attributes)),
                agent.then_some(std::ptr::from_ref(&thread_attributes)),
                false,
                CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT,
                None,
                None,
                &startup.StartupInfo,
                &mut info,
            )
        };
        // SAFETY: our duplicate.
        let _ = unsafe { CloseHandle(duplicate) };
        created.map_err(|error| format!("start `{args}`: {error}"))?;
        // SAFETY: the thread handle is not needed.
        let _ = unsafe { CloseHandle(info.hThread) };
        Ok((info.dwProcessId, info.hProcess))
    };
    let (agent_pid, agent_handle) = spawn("target", true)?;
    let (plain_pid, plain_handle) = spawn("target", false)?;
    println!("agent-like target {agent_pid} (High, agent descriptors and mitigation); plain target {plain_pid}");
    std::thread::sleep(Duration::from_secs(2));
    let report = format!(r"{outdir}\attack.txt");
    let (attacker_pid, attacker) = spawn(
        &format!("attack {agent_pid} {plain_pid} \"{dll}\" \"{report}\""),
        false,
    )?;
    println!("attacker {attacker_pid} started");
    // SAFETY: a live process handle.
    let waited = unsafe { WaitForSingleObject(attacker, 60_000) };
    println!("attacker wait: {}", waited.0);
    for handle in [agent_handle, plain_handle, attacker] {
        // SAFETY: our children.
        unsafe {
            let _ = TerminateProcess(handle, 0);
            let _ = CloseHandle(handle);
        }
    }
    // SAFETY: created above.
    unsafe {
        let _ = CloseDesktop(desktop);
        let _ = CloseWindowStation(station);
        let _ = CloseHandle(token);
    }
    match std::fs::read_to_string(&report) {
        Ok(text) => print!("{text}"),
        Err(error) => println!("no attack report: {error}"),
    }
    Ok(())
}

/// `usb-forward-lab target`: a process with a window and a timer (so a
/// `WH_GETMESSAGE` hook has messages to run on) that starts a fresh thread
/// every 50 ms, each living a second; the agent's thread guard runs too.
#[cfg(windows)]
pub(crate) fn target() {
    use windows::core::w;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DispatchMessageW, GetMessageW, SetTimer, TranslateMessage, MSG,
        WINDOW_EX_STYLE, WINDOW_STYLE,
    };
    crate::windows_session::guard_agent_threads();
    std::thread::spawn(|| loop {
        std::thread::spawn(|| std::thread::sleep(Duration::from_secs(1)));
        std::thread::sleep(Duration::from_millis(50));
    });
    // SAFETY: a plain STATIC window owned by this thread.
    let window = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!("arcen lab target"),
            WINDOW_STYLE(0),
            0,
            0,
            10,
            10,
            None,
            None,
            None,
            None,
        )
    };
    let window = window.unwrap_or_default();
    // SAFETY: a timer on this thread's window.
    unsafe { SetTimer(window, 1, 100, None) };
    let started = Instant::now();
    let mut message = MSG::default();
    // SAFETY: the standard message loop.
    while started.elapsed() < Duration::from_secs(40)
        && unsafe { GetMessageW(&mut message, None, 0, 0) }.as_bool()
    {
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

/// `usb-forward-lab attack AGENT PLAIN DLL REPORT`: what any process of the
/// user can try against its session agent.
#[cfg(windows)]
pub(crate) fn attack(agent: u32, plain: u32, dll: &str, report: &str) {
    use std::collections::BTreeSet;
    use std::fmt::Write as _;
    use windows::core::{s, PCWSTR};
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows::Win32::System::Threading::{
        OpenProcess, OpenThread, PROCESS_ACCESS_RIGHTS, THREAD_ACCESS_RIGHTS,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        SetWindowsHookExW, UnhookWindowsHookEx, HOOKPROC, WH_GETMESSAGE,
    };
    let mut out = String::new();
    let _ = writeln!(
        out,
        "attacker pid {} (the lab user, its normal integrity)",
        std::process::id()
    );
    let _ = std::fs::write(report, &out);
    let threads_of = |pid: u32| -> Vec<u32> {
        let mut found = Vec::new();
        // SAFETY: a snapshot handle, closed below.
        let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) }) else {
            return found;
        };
        let mut entry = THREADENTRY32 {
            dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        // SAFETY: a live snapshot and a sized entry.
        let mut more = unsafe { Thread32First(snapshot, &mut entry) }.is_ok();
        while more {
            if entry.th32OwnerProcessID == pid {
                found.push(entry.th32ThreadID);
            }
            // SAFETY: as above.
            more = unsafe { Thread32Next(snapshot, &mut entry) }.is_ok();
        }
        // SAFETY: from CreateToolhelp32Snapshot.
        let _ = unsafe { CloseHandle(snapshot) };
        found
    };
    for (name, pid) in [("agent-like", agent), ("plain", plain)] {
        for (right, mask) in [
            ("PROCESS_VM_WRITE", 0x20_u32),
            ("PROCESS_CREATE_THREAD", 0x2),
            ("PROCESS_DUP_HANDLE", 0x40),
            ("WRITE_DAC", 0x4_0000),
        ] {
            // SAFETY: plain OpenProcess; closed at once.
            let verdict = match unsafe { OpenProcess(PROCESS_ACCESS_RIGHTS(mask), false, pid) } {
                Ok(handle) => {
                    let _ = unsafe { CloseHandle(handle) };
                    "GRANTED"
                }
                Err(_) => "denied",
            };
            let _ = writeln!(out, "{name} {pid}: OpenProcess {right}: {verdict}");
            let _ = std::fs::write(report, &out);
        }
        // Race every new thread as soon as it is listed.
        let mut seen: BTreeSet<u32> = threads_of(pid).into_iter().collect();
        let (mut fresh, mut granted) = (0_u32, 0_u32);
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(3) {
            for thread in threads_of(pid) {
                if seen.insert(thread) {
                    fresh += 1;
                    // THREAD_SET_CONTEXT | THREAD_SUSPEND_RESUME.
                    // SAFETY: plain OpenThread; closed at once.
                    if let Ok(handle) =
                        unsafe { OpenThread(THREAD_ACCESS_RIGHTS(0x12), false, thread) }
                    {
                        granted += 1;
                        let _ = unsafe { CloseHandle(handle) };
                    }
                }
            }
        }
        let _ = writeln!(
            out,
            "{name} {pid}: OpenThread SET_CONTEXT|SUSPEND_RESUME on {fresh} fresh threads: {granted} GRANTED"
        );
        let _ = std::fs::write(report, &out);
    }
    let dll_w: Vec<u16> = dll.encode_utf16().chain(Some(0)).collect();
    // SAFETY: loads the lab hook DLL into this process.
    match unsafe { LoadLibraryW(PCWSTR(dll_w.as_ptr())) } {
        Ok(module) => {
            // SAFETY: the DLL's exported hook procedure.
            let procedure = unsafe { GetProcAddress(module, s!("HookProc")) };
            // SAFETY: the exported procedure has the HOOKPROC signature.
            let hook: HOOKPROC = unsafe { std::mem::transmute(procedure) };
            // SAFETY: a global hook on this desktop, removed below.
            match unsafe { SetWindowsHookExW(WH_GETMESSAGE, hook, module, 0) } {
                Ok(hook) => {
                    let _ = writeln!(out, "global WH_GETMESSAGE hook installed");
                    std::thread::sleep(Duration::from_secs(4));
                    let _ = unsafe { UnhookWindowsHookEx(hook) };
                }
                Err(error) => {
                    let _ = writeln!(out, "SetWindowsHookExW: {error}");
                }
            }
        }
        Err(error) => {
            let _ = writeln!(out, "LoadLibraryW({dll}): {error}");
        }
    }
    let directory = std::path::Path::new(dll)
        .parent()
        .map(std::path::Path::to_path_buf);
    for (name, pid) in [("agent-like", agent), ("plain", plain)] {
        let loaded = directory
            .as_ref()
            .is_some_and(|directory| directory.join(format!("hook-{pid}.txt")).is_file());
        let _ = writeln!(
            out,
            "{name} {pid}: hook DLL loaded into it: {}",
            if loaded { "YES" } else { "no" }
        );
    }
    let _ = std::fs::write(report, out);
}
