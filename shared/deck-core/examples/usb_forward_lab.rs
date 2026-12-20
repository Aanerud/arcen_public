// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Lab only: a headless Deck session, on any operating system, that ticks an
//! emulated HID device that is not a tablet (`gamepad`, `resolve-panel`,
//! `dualsense-ids`;
//! `arcen_usb_bridge::EmulatedHidDevice`) and forwards it to a Pier through
//! the shared session engine, exactly as a Deck's capture does:
//! `DeckServices::start_usb_device_responder` → `UsbExporter::forwarded` (the
//! HID view) → the per-device records and URB frames. It plays the device's
//! scripted input `--sequences N` times once the host polls it, unticks it
//! (the host detaches it) and closes the session (the device is released).
//!
//! ```text
//! usb_forward_lab <host> [port] --pin-sha256 FP [--usb-emulate gamepad|resolve-panel|dualsense-ids]
//!                 [--sequences N] [--log-dir DIR]
//! ```
//!
//! Credentials: two lines (user, password) on standard input, never on the
//! command line. Video is dropped undecoded. With `--log-dir` the Deck log is
//! written there at Level 3, for `scripts/usb-forward-trace-diff.py`.

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arcen_deck_core::DeckServices;
use arcen_deck_core::clipboard::PlatformClipboard;
use arcen_deck_core::decode::{DecodeCapabilities, DecoderBackendFamily};
use arcen_deck_core::hid_devices::{ForwardChoice, ForwardTick};
use arcen_deck_core::microphone::{
    MicrophoneCancel, MicrophoneCaptureError, MicrophoneFrameSink, MicrophoneStream,
};
use arcen_deck_core::network::{NetworkIdentityPermission, NetworkProbeResult, OutgoingInterface};
use arcen_deck_core::runtime::session::{
    AuthSubmission, ConnectOptions, SessionCommand, SessionEvent, SessionHandle, StreamProfile,
    UsbDeviceCommand, spawn_session,
};
use arcen_deck_core::runtime::tls::{TlsTrustConfig, parse_fingerprint};
use arcen_deck_core::runtime::usb::{BoxFuture, UsbSubmitResult, UsbTabletResponder};
use arcen_deck_core::session_devices::UsbDeviceNews;
use arcen_input::{CapabilityAvailability, PenEvent};
use arcen_observability::usb_forward::{self, UsbForwardLog};
use arcen_protocol::messages::{
    BuildIdentityMsg, ClientMonitor, CursorMode, DisplayColorMsg, TabletModeMsg, UsbHardDeviceMsg,
    UsbHidReportDescriptorMsg,
};
use arcen_protocol::{UsbUrbCompletionHeader, UsbUrbSubmitHeader, encode_usb_urb_complete};
use arcen_usb_bridge::forward_trace::{ForwardRoute, ForwardSide};
use arcen_usb_bridge::{
    AttachmentGeneration, EmulatedHidDevice, EmulatedHidKind, ExportedCompletion, ReleaseReason,
    SyntheticDevice, SyntheticHandle, UrbId, UrbSubmission, UsbExporter,
};

/// How long a scripted report waits for the host's next poll.
const POLL_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the host may take to bind a driver and start polling.
const HOST_READY_TIMEOUT: Duration = Duration::from_secs(60);
/// Pause after the host first polls, so a host-side reader is open.
const LEAD_IN: Duration = Duration::from_secs(3);
/// Pause between reports.
const REPORT_GAP: Duration = Duration::from_millis(60);

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("usb_forward_lab: runtime: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run(&args)) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("usb_forward_lab failed: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// Where the emulated device's playback is.
#[derive(Debug, Default)]
struct Playback {
    reports: AtomicUsize,
    done: AtomicBool,
    failed: Mutex<Option<String>>,
}

/// Only what a device proof needs: one 1920×1080 display, H.264 advertised
/// (frames are dropped), and the emulated device.
#[derive(Debug)]
struct LabServices {
    kind: EmulatedHidKind,
    sequences: usize,
    playback: Arc<Playback>,
}

impl DeckServices for LabServices {
    fn build_identity(&self) -> BuildIdentityMsg {
        arcen_protocol::build_identity::this_build(
            "arcen-usb-forward-lab",
            env!("CARGO_PKG_VERSION"),
        )
    }
    fn platform_summary(&self) -> String {
        "usb_forward_lab (arcen-deck-core example)".to_owned()
    }
    fn native_config_dir(&self) -> Option<PathBuf> {
        None
    }
    fn native_log_dir(&self) -> Option<PathBuf> {
        None
    }
    fn decode_capabilities(&self) -> DecodeCapabilities {
        DecodeCapabilities {
            backend: DecoderBackendFamily::D3d11Video,
            h264: true,
            ..DecodeCapabilities::default()
        }
    }
    fn displays(&self) -> Vec<ClientMonitor> {
        vec![monitor()]
    }
    fn display_color(&self, _display_id: u32) -> Option<DisplayColorMsg> {
        None
    }
    fn captures_typed_pen(&self) -> bool {
        false
    }
    fn tablet_presence(&self) -> CapabilityAvailability {
        CapabilityAvailability::Unknown
    }
    fn open_clipboard(&self) -> Option<Box<dyn PlatformClipboard>> {
        None
    }
    fn start_microphone(
        &self,
        _sink: Arc<dyn MicrophoneFrameSink>,
        _cancel: MicrophoneCancel,
    ) -> Result<Box<dyn MicrophoneStream>, MicrophoneCaptureError> {
        Err(MicrophoneCaptureError::UnsupportedPlatform)
    }
    fn probe_network(&self, _host: &str, _port: u16) -> NetworkProbeResult {
        NetworkProbeResult {
            snapshot: None,
            permission: NetworkIdentityPermission::NotRequested,
        }
    }
    fn outgoing_interface(&self, _peer: IpAddr) -> OutgoingInterface {
        OutgoingInterface::default()
    }
    fn timezone(&self) -> Option<String> {
        None
    }
    fn native_tablet_supported(&self) -> bool {
        true
    }
    fn forwards_usb_devices(&self) -> bool {
        true
    }
    fn start_usb_device_responder(
        &self,
        vendor_id: u16,
        product_id: u16,
        serial: Option<String>,
    ) -> BoxFuture<'static, Result<Box<dyn UsbTabletResponder>, String>> {
        let identity = self.kind.identity();
        let named = (identity.vendor_id, identity.product_id) == (vendor_id, product_id)
            && serial
                .as_deref()
                .is_none_or(|serial| serial == self.kind.serial());
        let started = if named {
            LabResponder::start(self.kind, self.sequences, Arc::clone(&self.playback))
        } else {
            Err("not the emulated device".to_owned())
        };
        Box::pin(async move {
            started.map(|responder| Box::new(responder) as Box<dyn UsbTabletResponder>)
        })
    }
}

/// The emulated device behind the shared exporter, its traffic logged the
/// way every Deck logs it.
struct LabResponder {
    exporter: Arc<UsbExporter>,
    device: UsbHardDeviceMsg,
    completions: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    stop: Arc<AtomicBool>,
    forward: UsbForwardLog,
}

impl LabResponder {
    fn start(
        kind: EmulatedHidKind,
        sequences: usize,
        playback: Arc<Playback>,
    ) -> Result<Self, String> {
        let (emulated, handle) = SyntheticDevice::emulate(kind.device())
            .map_err(|error| format!("emulated {}: {error:?}", kind.name()))?;
        let exporter = UsbExporter::forwarded(Box::new(emulated)).map_err(|(refusal, _)| {
            format!(
                "emulated {} refused by the shared policy: {refusal}",
                kind.name()
            )
        })?;
        let facts = exporter.facts().clone();
        let device = UsbHardDeviceMsg {
            vendor_id: facts.snapshot.id.vendor_id,
            product_id: facts.snapshot.id.product_id,
            bcd_device: facts.snapshot.id.bcd_device,
            device_class: facts.snapshot.device_class,
            speed: facts.speed,
            hid_report_descriptors: facts
                .report_descriptors
                .iter()
                .map(|claim| UsbHidReportDescriptorMsg::new(claim.interface, &claim.descriptor))
                .collect(),
            serial_number: Some(kind.serial().to_owned()),
        };
        usb_forward::admission(
            ForwardSide::Deck,
            ForwardRoute::Synthetic,
            Some(&device),
            Ok(()),
        );
        let forward = UsbForwardLog::new(
            ForwardSide::Deck,
            ForwardRoute::Synthetic,
            usb_forward::offered_identity(&device),
        );
        let kept: Vec<u8> = device
            .hid_report_descriptors
            .iter()
            .map(|claim| claim.interface)
            .collect();
        let hidden: Vec<u8> = exporter
            .view()
            .map(|view| {
                view.hidden_interfaces()
                    .iter()
                    .map(|raw| raw.number)
                    .collect()
            })
            .unwrap_or_default();
        forward.attached(None, &kept, &hidden);
        let exporter = Arc::new(exporter);
        let stop = Arc::new(AtomicBool::new(false));
        let (sender, completions) = tokio::sync::mpsc::unbounded_channel();
        {
            let exporter = Arc::clone(&exporter);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || pump(&exporter, &stop, &sender));
        }
        {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || play(&handle, kind, sequences, &stop, &playback));
        }
        println!(
            "lab: emulated {} {:04x}:{:04x} class {:02x}, {} report descriptor(s), hidden \
             interfaces {hidden:?}",
            kind.name(),
            device.vendor_id,
            device.product_id,
            device.device_class,
            device.hid_report_descriptors.len()
        );
        Ok(Self {
            exporter,
            device,
            completions,
            stop,
            forward,
        })
    }
}

fn encode(completion: &ExportedCompletion) -> Option<Vec<u8>> {
    encode_usb_urb_complete(
        UsbUrbCompletionHeader {
            generation: completion.generation,
            urb_id: completion.urb_id,
            status: completion.status,
            actual_length: u32::try_from(completion.data.len()).ok()?,
        },
        &completion.data,
    )
    .ok()
}

fn pump(
    exporter: &UsbExporter,
    stop: &AtomicBool,
    sender: &tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
) {
    while !stop.load(Ordering::Acquire) {
        match exporter.next_completion_within(Duration::from_millis(100)) {
            Ok(Some(completion)) => {
                let Some(frame) = encode(&completion) else {
                    return;
                };
                if sender.send(frame).is_err() {
                    return;
                }
            }
            Ok(None) => {}
            Err(_) => return,
        }
    }
}

/// Waits for `ready`; `false` on timeout or stop.
fn wait_for(stop: &AtomicBool, timeout: Duration, ready: impl Fn() -> bool) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while !stop.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
        if ready() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

fn play(
    handle: &SyntheticHandle<EmulatedHidDevice>,
    kind: EmulatedHidKind,
    sequences: usize,
    stop: &AtomicBool,
    playback: &Playback,
) {
    let fail = |reason: String| {
        println!("lab: playback failed: {reason}");
        *playback
            .failed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(reason);
    };
    if !wait_for(stop, HOST_READY_TIMEOUT, || {
        handle.held_on(kind.input_endpoint()) > 0
    }) {
        return fail("the host never polled the input endpoint".to_owned());
    }
    println!(
        "lab: the host polls {}; playing after {LEAD_IN:?}",
        kind.name()
    );
    let _ = wait_for(stop, LEAD_IN, || false);
    for sequence in 1..=sequences {
        for step in kind.script() {
            if stop.load(Ordering::Acquire) {
                return fail(format!("stopped during sequence {sequence}"));
            }
            if !handle.deliver_when_polled(kind.input_endpoint(), step.report.clone(), POLL_TIMEOUT)
            {
                return fail(format!(
                    "sequence {sequence}: the host stopped polling at {}",
                    step.phase
                ));
            }
            playback.reports.fetch_add(1, Ordering::AcqRel);
            println!(
                "lab: report sequence={sequence} phase=\"{}\" bytes={:02x?}",
                step.phase, step.report
            );
            std::thread::sleep(REPORT_GAP);
        }
    }
    playback.done.store(true, Ordering::Release);
}

impl UsbTabletResponder for LabResponder {
    fn device(&self) -> UsbHardDeviceMsg {
        self.device.clone()
    }

    fn update_pen(&mut self, _event: PenEvent) {}

    fn submit<'a>(
        &'a mut self,
        header: UsbUrbSubmitHeader,
        payload: &'a [u8],
    ) -> BoxFuture<'a, Result<UsbSubmitResult, String>> {
        Box::pin(async move {
            self.forward.submit(&header, payload);
            let submitted = self
                .exporter
                .submit(
                    UrbSubmission {
                        generation: header.generation,
                        urb_id: header.urb_id,
                        endpoint: header.endpoint,
                        transfer_kind: header.transfer_kind,
                        timeout_ms: header.timeout_ms,
                        declared_length: header.declared_length,
                        setup: header.setup,
                    },
                    payload,
                )
                .map_err(|error| error.to_string());
            match submitted {
                Ok(()) => Ok(UsbSubmitResult::Pending),
                Err(reason) => {
                    self.forward.failed(&reason);
                    Err(reason)
                }
            }
        })
    }

    fn cancel(
        &mut self,
        generation: AttachmentGeneration,
        urb_id: UrbId,
    ) -> BoxFuture<'_, Result<Option<Vec<u8>>, String>> {
        Box::pin(async move {
            self.forward.cancel(generation, urb_id);
            let cancelled = self
                .exporter
                .cancel(generation, urb_id)
                .map_err(|error| error.to_string())?;
            let frame = encode(&cancelled).ok_or("encode the cancellation")?;
            self.forward.frame(&frame);
            Ok(Some(frame))
        })
    }

    fn has_async_completions(&self) -> bool {
        true
    }

    fn next_completion(&mut self) -> BoxFuture<'_, Result<Vec<u8>, String>> {
        Box::pin(async move {
            let frame = self
                .completions
                .recv()
                .await
                .ok_or_else(|| "the emulated device stopped".to_owned())?;
            self.forward.frame(&frame);
            Ok(frame)
        })
    }

    fn shutdown(self: Box<Self>) -> BoxFuture<'static, ()> {
        let Self {
            exporter,
            stop,
            forward,
            ..
        } = *self;
        forward.detached("the session ended");
        stop.store(true, Ordering::Release);
        Box::pin(async move {
            let (done, released) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                let _ = done.send(exporter.release(ReleaseReason::SessionEnded));
            });
            println!("lab: device released: {:?}", released.await.ok().flatten());
        })
    }
}

fn monitor() -> ClientMonitor {
    ClientMonitor {
        id: 1,
        x: 0,
        y: 0,
        width_px: 1920,
        height_px: 1080,
        scale: 1.0,
        refresh_hz: 60,
        is_primary: true,
        name: "usb_forward_lab".to_owned(),
        width_mm: 0.0,
        height_mm: 0.0,
        vendor: 0,
        model: 0,
        serial: 0,
        edid: String::new(),
        color: None,
        rotation_degrees: 0,
    }
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == name)
        .and_then(|index| args.get(index + 1).cloned())
}

fn credentials() -> Result<AuthSubmission, String> {
    let mut text = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)
        .map_err(|error| format!("read credentials: {error}"))?;
    let mut lines = text.lines().map(str::trim_end);
    match (lines.next(), lines.next()) {
        (Some(username), Some(password)) if !username.is_empty() && !password.is_empty() => {
            Ok(AuthSubmission {
                username: username.to_owned(),
                password: password.to_owned(),
            })
        }
        _ => Err("standard input must hold two lines: user, password".to_owned()),
    }
}

async fn close(session: &mut SessionHandle) {
    let _ = session.commands.send(SessionCommand::Close);
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = session.events.recv().await {
            if matches!(event, SessionEvent::Ended(_)) {
                break;
            }
        }
    })
    .await;
}

/// What the run learnt about the device.
#[derive(Debug, Default)]
struct Seen {
    attached: bool,
    detached: bool,
}

/// Handles one event; `Err` ends the run.
fn on_event(
    session: &mut SessionHandle,
    event: Option<SessionEvent>,
    auth: &mut Option<AuthSubmission>,
    seen: &mut Seen,
) -> Result<(), String> {
    match event {
        None => Err("the session ended".to_owned()),
        Some(SessionEvent::Ended(end)) => Err(format!("the session ended: {}", end.message)),
        Some(SessionEvent::AuthRequired(request)) => {
            if request.disclaimer.is_some() {
                return Err("the Pier shows a disclaimer; accept it interactively".to_owned());
            }
            let submission = auth.take().ok_or("the Pier asked for credentials twice")?;
            let _ = session
                .commands
                .send(SessionCommand::SubmitAuth(submission));
            Ok(())
        }
        Some(SessionEvent::Authenticated(_)) => {
            let _ = session.commands.send(SessionCommand::AcceptAuthentication);
            Ok(())
        }
        Some(SessionEvent::CertificateUntrusted(_) | SessionEvent::CertificateChanged(_)) => {
            Err("the Pier's certificate does not match the pin".to_owned())
        }
        Some(SessionEvent::ServerHello(hello)) => {
            println!(
                "lab: server hello usb_hard_v1={} usb_hid_forward={:?} usb_hard_devices_v1={} \
                 max={}",
                hello.usb_hard_v1,
                hello.usb_hid_forward(),
                hello.usb_hard_devices_v1(),
                hello.usb_hard_devices_max()
            );
            Ok(())
        }
        Some(SessionEvent::UsbDevice(news)) => {
            match &news {
                UsbDeviceNews::HostResult(result)
                    if result.accepted && result.generation.is_some() =>
                {
                    seen.attached = true;
                }
                UsbDeviceNews::HostResult(_) if seen.attached => seen.detached = true,
                _ => {}
            }
            println!("lab: usb-device {news:?}");
            Ok(())
        }
        // The host's answer arrives as a control record; a client's media
        // worker turns it into `UsbDeviceNews`, this headless Deck does it here.
        Some(SessionEvent::Json(value))
            if value.get("type").and_then(serde_json::Value::as_str)
                == Some(arcen_protocol::messages::USB_DEVICE_RESULT) =>
        {
            if let Ok(result) =
                serde_json::from_value::<arcen_protocol::messages::UsbDeviceResultMsg>(value)
            {
                if result.accepted && result.generation.is_some() {
                    seen.attached = true;
                } else if seen.attached {
                    seen.detached = true;
                }
                println!("lab: host result {result:?}");
            }
            Ok(())
        }
        Some(SessionEvent::MediaReady) => {
            let _ = session.media.take_batch();
            Ok(())
        }
        Some(_) => Ok(()),
    }
}

#[allow(clippy::too_many_lines)] // one linear lab script
async fn run(args: &[String]) -> Result<(), String> {
    let host = args
        .first()
        .cloned()
        .ok_or("usage: usb_forward_lab <host> [port] --pin-sha256 FP [--usb-emulate gamepad]")?;
    let port = args
        .get(1)
        .filter(|value| !value.starts_with("--"))
        .map(|value| {
            value
                .parse::<u16>()
                .map_err(|_| format!("bad port {value}"))
        })
        .transpose()?
        .unwrap_or(18444);
    let pin = flag(args, "--pin-sha256").ok_or("--pin-sha256 is required")?;
    let kind_name = flag(args, "--usb-emulate").unwrap_or_else(|| "gamepad".to_owned());
    let kind = EmulatedHidKind::parse(&kind_name).ok_or_else(|| {
        format!("--usb-emulate {kind_name}: gamepad, resolve-panel or dualsense-ids")
    })?;
    let sequences = flag(args, "--sequences")
        .map(|value| {
            value
                .parse::<usize>()
                .map_err(|_| format!("bad --sequences {value}"))
        })
        .transpose()?
        .unwrap_or(2);
    if let Some(dir) = flag(args, "--log-dir") {
        let installed = arcen_deck_core::logging::init(arcen_deck_core::logging::LogInit {
            profile: arcen_deck_core::logging::Profile::Debug,
            dir: Some(PathBuf::from(dir)),
            platform: arcen_telemetry::TelemetryPlatform::Linux,
            start_facts: Vec::new(),
        });
        println!("lab: Deck log in {installed:?}");
    }
    let mut auth = Some(credentials()?);
    let playback = Arc::new(Playback::default());
    let identity = kind.identity();
    let tick = ForwardTick::Device {
        vendor_id: identity.vendor_id,
        product_id: identity.product_id,
        serial: Some(kind.serial().to_owned()),
        tablet: false,
    };
    let options = ConnectOptions {
        display_refresh: None,
        services: Arc::new(LabServices {
            kind,
            sequences,
            playback: Arc::clone(&playback),
        }),
        host,
        port,
        use_tls: true,
        username: String::new(),
        password: String::new(),
        timeout: Duration::from_secs(30),
        tls: TlsTrustConfig::pinned(parse_fingerprint(&pin).map_err(|error| error.to_string())?),
        profile: StreamProfile::default(),
        monitors: vec![monitor()],
        displays_mode: "single_primary".to_owned(),
        multi_monitor_topology: None,
        replace_incompatible_desktop: false,
        timezone: None,
        cursor_preference: CursorMode::Local,
        clipboard_enabled: false,
        microphone_enabled: false,
        tablet_input_enabled: true,
        tablet_mode_requested: TabletModeMsg::LocalTermination,
        telemetry: Arc::new(arcen_deck_core::client_telemetry::ClientTelemetry::default()),
        exact_still_image: false,
        keep_desk_private: true,
        canvas: arcen_deck_core::canvas::CanvasRequest::Unavailable,
        account_switch: arcen_deck_core::account_switch::AccountSwitchMode::Off,
        usb_forward: ForwardChoice::nothing().with(tick),
        broker_route: None,
    };
    let mut session = spawn_session(options);
    let mut seen = Seen::default();
    let budget =
        Duration::from_secs(120) + REPORT_GAP * 40 * u32::try_from(sequences).unwrap_or(100);
    let deadline = tokio::time::Instant::now() + budget;
    let played = loop {
        if playback.done.load(Ordering::Acquire) {
            break Ok(());
        }
        let failed = playback
            .failed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(reason) = failed {
            break Err(reason);
        }
        if tokio::time::Instant::now() >= deadline {
            break Err(format!("the playback did not finish within {budget:?}"));
        }
        if let Ok(event) =
            tokio::time::timeout(Duration::from_millis(100), session.events.recv()).await
            && let Err(error) = on_event(&mut session, event, &mut auth, &mut seen)
        {
            break Err(error);
        }
    };
    // Let the host read the last reports, then untick the device.
    tokio::time::sleep(Duration::from_millis(750)).await;
    let _ = session
        .commands
        .send(SessionCommand::UsbDevice(UsbDeviceCommand::GiveBack {
            vendor_id: identity.vendor_id,
            product_id: identity.product_id,
            serial: Some(kind.serial().to_owned()),
            reason: "unticked by usb_forward_lab".to_owned(),
        }));
    println!("lab: unticked");
    let untick_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !seen.detached && tokio::time::Instant::now() < untick_deadline {
        if let Ok(event) =
            tokio::time::timeout(Duration::from_millis(100), session.events.recv()).await
            && on_event(&mut session, event, &mut auth, &mut seen).is_err()
        {
            break;
        }
    }
    // Hold a moment after the untick so the host's detach can be observed.
    tokio::time::sleep(Duration::from_secs(2)).await;
    close(&mut session).await;
    println!(
        "usb_forward_lab done: device={} attached={} detached={} reports={}",
        kind.name(),
        seen.attached,
        seen.detached,
        playback.reports.load(Ordering::Acquire)
    );
    played?;
    if seen.attached {
        Ok(())
    } else {
        Err("the host never attached the emulated device".to_owned())
    }
}
