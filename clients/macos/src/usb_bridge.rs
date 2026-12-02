// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Lab-gated Hard USB responders.
//!
//! Physical capture lives in the separate privileged `arcen-usb-helper`
//! process, which Deck reaches over a local socket; Deck itself never claims
//! the device and never needs root. Synthetic mode remains available behind an
//! explicit environment opt-in for deterministic bridge tests.
//!
//! See `docs/adr/0011-macos-privileged-usb-helper.md`.

use arcen_input::{PenEvent, PenTool};
use arcen_protocol::messages::{UsbHardDeviceMsg, UsbHidReportDescriptorMsg};
use arcen_protocol::{encode_usb_urb_complete, UsbUrbCompletionHeader, UsbUrbSubmitHeader};
use arcen_usb_bridge::component_ipc::CaptureRequest;
use arcen_usb_bridge::{
    ControlResponse, PenSample, PenSwitch, PenSwitches, SyntheticTabletDevice, TransferDirection,
    TransferKind, UrbId, UrbStatus, UsbSpeed, ARCEN_LAB_PRODUCT_ID, ARCEN_LAB_VENDOR_ID,
    SYNTHETIC_TABLET_REPORT_DESCRIPTOR,
};

/// Result of admitting one host URB.
pub use arcen_deck_core::runtime::usb::UsbSubmitResult as SubmitResult;

/// One negotiated Hard USB responder.
pub struct UsbHardResponder {
    mode: ResponderMode,
    /// The shared forwarding log: every frame to and from the Pier.
    forward: arcen_observability::usb_forward::UsbForwardLog,
}

enum ResponderMode {
    Synthetic(LabUsbTablet),
    /// Physical capture, performed by the privileged helper process. Deck never
    /// touches the device itself; see docs/adr/0011-macos-privileged-usb-helper.md.
    Helper(Box<crate::usb_helper_client::HelperClient>),
    /// A lab-only emulated device fed through the shared exporter in-process
    /// (`--usb-emulate`); nothing is captured.
    #[cfg(feature = "usb-emulate-lab")]
    Emulated(Box<crate::usb_emulate::EmulatedResponder>),
}

impl UsbHardResponder {
    /// Connects to the privileged helper for physical capture, or starts the
    /// deterministic synthetic responder when `ARCEN_USB_HARD_SYNTHETIC=1`.
    ///
    /// Deck deliberately does not capture the device in-process: that would
    /// require running the whole app as root, which leaves its per-user
    /// configuration owned by root (ADR 0011).
    pub async fn start(request: CaptureRequest) -> Result<Self, String> {
        Self::started(Self::start_mode(&request).await)
    }

    /// Captures the ticked device that is not a tablet, by its ids and
    /// serial number, through the privileged helper. Lab builds forward the
    /// selected emulated device instead (`--usb-emulate
    /// gamepad|resolve-panel|dualsense-ids`).
    pub async fn start_device(
        vendor_id: u16,
        product_id: u16,
        serial: Option<String>,
    ) -> Result<Self, String> {
        let mode = match Self::emulated_device_mode(vendor_id, product_id, serial.as_deref()) {
            Some(mode) => mode,
            None => Self::helper_mode(&CaptureRequest::device(vendor_id, product_id, serial)).await,
        };
        Self::started(mode)
    }

    #[cfg_attr(not(feature = "usb-emulate-lab"), allow(unused_variables))]
    fn emulated_device_mode(
        vendor_id: u16,
        product_id: u16,
        serial: Option<&str>,
    ) -> Option<Result<ResponderMode, String>> {
        #[cfg(feature = "usb-emulate-lab")]
        if let Some((device, playback)) = crate::usb_emulate::selected() {
            if let Some(kind) = device.forwarded() {
                let identity = kind.identity();
                let named = identity.vendor_id == vendor_id
                    && identity.product_id == product_id
                    && serial.is_none_or(|serial| serial == kind.serial());
                if named {
                    return Some(
                        crate::usb_emulate::EmulatedResponder::start(device, playback)
                            .map(|emulated| ResponderMode::Emulated(Box::new(emulated))),
                    );
                }
            }
        }
        None
    }

    fn started(mode: Result<ResponderMode, String>) -> Result<Self, String> {
        use arcen_usb_bridge::forward_trace::{ForwardRoute, ForwardSide};
        let mode = mode.inspect_err(|reason| {
            arcen_observability::usb_forward::capture_failed(ForwardSide::Deck, None, reason);
        })?;
        let route = match &mode {
            ResponderMode::Helper(client) => ForwardRoute::from_component_backend(client.backend())
                .unwrap_or(ForwardRoute::IoUsbHost),
            ResponderMode::Synthetic(_) => ForwardRoute::Synthetic,
            #[cfg(feature = "usb-emulate-lab")]
            ResponderMode::Emulated(_) => ForwardRoute::Synthetic,
        };
        let device = Self::device_of(&mode);
        arcen_observability::usb_forward::admission(
            ForwardSide::Deck,
            route,
            Some(&device),
            Ok(()),
        );
        let forward = arcen_observability::usb_forward::UsbForwardLog::new(
            ForwardSide::Deck,
            route,
            arcen_observability::usb_forward::offered_identity(&device),
        );
        let interfaces: Vec<u8> = device
            .hid_report_descriptors
            .iter()
            .map(|claim| claim.interface)
            .collect();
        forward.attached(None, &interfaces, &[]);
        Ok(Self { mode, forward })
    }

    async fn start_mode(request: &CaptureRequest) -> Result<ResponderMode, String> {
        #[cfg(feature = "usb-emulate-lab")]
        if let Some((device, playback)) = crate::usb_emulate::selected_tablet() {
            return Ok(ResponderMode::Emulated(Box::new(
                crate::usb_emulate::EmulatedResponder::start(device, playback)?,
            )));
        }
        if std::env::var("ARCEN_USB_HARD_SYNTHETIC").ok().as_deref() == Some("1") {
            return Ok(ResponderMode::Synthetic(LabUsbTablet::default()));
        }
        Self::helper_mode(request).await
    }

    /// The privileged helper's capture of the device `request` names.
    async fn helper_mode(request: &CaptureRequest) -> Result<ResponderMode, String> {
        let socket = std::env::var("ARCEN_USB_HELPER_SOCKET")
            .unwrap_or_else(|_| crate::usb_helper_client::DEFAULT_SOCKET.to_owned());

        // Make sure launchd owns the helper before trying to reach it. This is
        // what keeps `sudo` out of the user's workflow: registration prompts
        // for an administrator once, and launchd starts the helper as root for
        // every session after that.
        ensure_helper_installed(&socket)?;
        // An app update leaves launchd running the earlier helper until it
        // is registered again (or the Mac restarts).
        #[allow(
            clippy::disallowed_methods,
            reason = "awaited to completion; the check waits at most RESTART_WAIT plus one query"
        )]
        let current = tokio::task::spawn_blocking(crate::usb_helper_install::ensure_current_helper)
            .await
            .map_err(|error| format!("check the privileged USB helper's version: {error}"))?;
        // An outdated helper still serves what it can; one macOS does not
        // start (or that needs the user) cannot.
        if let Err(line) = current {
            if !crate::usb_helper_install::component_state().is_running() {
                return Err(line);
            }
        }

        let client = crate::usb_helper_client::connect(&socket, request).await?;
        tracing::info!(
            target: crate::logging::target::USB,
            socket = %socket,
            vendor_id = client.device().vendor_id,
            product_id = client.device().product_id,
            backend = client.backend(),
            request = %request.describe(),
            hold = client.can_hold(),
            "privileged USB helper captured the device"
        );
        Ok(ResponderMode::Helper(Box::new(client)))
    }

    #[must_use]
    pub fn device(&self) -> UsbHardDeviceMsg {
        Self::device_of(&self.mode)
    }

    fn device_of(mode: &ResponderMode) -> UsbHardDeviceMsg {
        match mode {
            ResponderMode::Synthetic(_) => UsbHardDeviceMsg {
                vendor_id: ARCEN_LAB_VENDOR_ID,
                product_id: ARCEN_LAB_PRODUCT_ID,
                bcd_device: 0x0100,
                device_class: 0,
                speed: UsbSpeed::High,
                hid_report_descriptors: vec![UsbHidReportDescriptorMsg::new(
                    0,
                    SYNTHETIC_TABLET_REPORT_DESCRIPTOR,
                )],
                serial_number: None,
            },
            ResponderMode::Helper(client) => client.device(),
            #[cfg(feature = "usb-emulate-lab")]
            ResponderMode::Emulated(emulated) => emulated.device(),
        }
    }

    pub fn update_pen(&mut self, event: PenEvent) {
        if let ResponderMode::Synthetic(tablet) = &mut self.mode {
            tablet.update_pen(event);
        }
    }

    pub async fn submit(
        &mut self,
        header: UsbUrbSubmitHeader,
        payload: &[u8],
    ) -> Result<SubmitResult, String> {
        self.forward.submit(&header, payload);
        let result = self.submit_to_device(header, payload).await;
        match &result {
            Ok(SubmitResult::Immediate(frame)) => self.forward.frame(frame),
            Ok(SubmitResult::Pending) => {}
            Err(reason) => self.forward.failed(reason),
        }
        result
    }

    async fn submit_to_device(
        &mut self,
        header: UsbUrbSubmitHeader,
        payload: &[u8],
    ) -> Result<SubmitResult, String> {
        match &mut self.mode {
            ResponderMode::Synthetic(tablet) => tablet
                .complete(header, payload)
                .map(SubmitResult::Immediate)
                .map_err(|error| format!("synthetic USB completion failed: {error:?}")),
            ResponderMode::Helper(client) => {
                client.submit(header, payload).await?;
                Ok(SubmitResult::Pending)
            }
            #[cfg(feature = "usb-emulate-lab")]
            ResponderMode::Emulated(emulated) => {
                emulated.submit(header, payload)?;
                Ok(SubmitResult::Pending)
            }
        }
    }

    /// Cancels one URB. Synthetic mode answers inline; the helper's terminal
    /// completion arrives asynchronously through [`Self::next_completion`], so
    /// `None` here means "already routed", not "ignored".
    pub async fn cancel(
        &mut self,
        generation: arcen_usb_bridge::AttachmentGeneration,
        urb_id: UrbId,
    ) -> Result<Option<Vec<u8>>, String> {
        self.forward.cancel(generation, urb_id);
        let result = self.cancel_on_device(generation, urb_id).await;
        match &result {
            Ok(Some(frame)) => self.forward.frame(frame),
            Ok(None) => {}
            Err(reason) => self.forward.failed(reason),
        }
        result
    }

    async fn cancel_on_device(
        &mut self,
        generation: arcen_usb_bridge::AttachmentGeneration,
        urb_id: UrbId,
    ) -> Result<Option<Vec<u8>>, String> {
        match &mut self.mode {
            ResponderMode::Synthetic(_) => cancelled_completion(generation, urb_id).map(Some),
            ResponderMode::Helper(client) => {
                client.cancel(generation, urb_id).await?;
                Ok(None)
            }
            #[cfg(feature = "usb-emulate-lab")]
            ResponderMode::Emulated(emulated) => emulated.cancel(generation, urb_id).map(Some),
        }
    }

    #[must_use]
    pub const fn has_async_completions(&self) -> bool {
        !matches!(self.mode, ResponderMode::Synthetic(_))
    }

    pub async fn next_completion(&mut self) -> Result<Vec<u8>, String> {
        let result = match &mut self.mode {
            ResponderMode::Helper(client) => client.next_completion().await,
            #[cfg(feature = "usb-emulate-lab")]
            ResponderMode::Emulated(emulated) => emulated.next_completion().await,
            ResponderMode::Synthetic(_) => std::future::pending().await,
        };
        match &result {
            Ok(frame) => self.forward.frame(frame),
            Err(reason) => self.forward.failed(reason),
        }
        result
    }

    /// Keeps the device captured for the next connection, with nothing in
    /// flight (the helper or the emulated device); `false` when it cannot.
    pub async fn hold(&mut self) -> bool {
        let held = match &mut self.mode {
            ResponderMode::Helper(client) => client.hold().await,
            #[cfg(feature = "usb-emulate-lab")]
            ResponderMode::Emulated(emulated) => emulated.hold().await,
            ResponderMode::Synthetic(_) => false,
        };
        if held {
            self.forward.detached("held for the next connection");
        }
        held
    }

    pub async fn shutdown(self) {
        self.forward.detached("the session ended");
        match self.mode {
            ResponderMode::Helper(client) => client.shutdown().await,
            #[cfg(feature = "usb-emulate-lab")]
            ResponderMode::Emulated(emulated) => emulated.shutdown().await,
            ResponderMode::Synthetic(_) => {}
        }
    }
}

/// Ensures launchd owns the privileged helper before Deck tries to reach it.
///
/// Returns Ok when the helper is already usable — including the case where an
/// administrator started one manually, which is how the lab socket is used —
/// and otherwise registers the bundled daemon, raising one administrator
/// prompt. Errors carry the user-facing guidance for the state we ended in,
/// because "approval pending" and "not installed" need different actions and
/// neither is a bug.
fn ensure_helper_installed(socket: &str) -> Result<(), String> {
    use crate::usb_helper_install::{install_state, register, HelperInstallState};

    // An already-listening socket means a helper is running, whether launchd
    // started it or an administrator did. Don't register over that.
    if std::path::Path::new(socket).exists() {
        return Ok(());
    }

    let state = match install_state() {
        // macOS reports an unregistered daemon as NotFound (BTM "record not
        // found"), not NotRegistered, so both mean "register it".
        HelperInstallState::NotRegistered | HelperInstallState::NotFound => {
            tracing::info!(
                target: crate::logging::target::USB,
                "installing the privileged USB helper as a launchd daemon"
            );
            register()?
        }
        other => other,
    };

    if state.is_ready() {
        return Ok(());
    }
    if matches!(state, HelperInstallState::RequiresApproval) {
        crate::usb_helper_install::open_login_items_settings();
    }
    Err(state.guidance())
}

fn cancelled_completion(
    generation: arcen_usb_bridge::AttachmentGeneration,
    urb_id: UrbId,
) -> Result<Vec<u8>, String> {
    encode_usb_urb_complete(
        UsbUrbCompletionHeader {
            generation,
            urb_id,
            status: UrbStatus::Cancelled,
            actual_length: 0,
        },
        &[],
    )
    .map_err(|error| format!("Hard USB cancellation failed: {error:?}"))
}

/// One session-scoped synthetic tablet.
struct LabUsbTablet {
    device: SyntheticTabletDevice,
    latest_report: [u8; 10],
}

impl Default for LabUsbTablet {
    fn default() -> Self {
        Self {
            device: SyntheticTabletDevice::default(),
            latest_report: [1, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        }
    }
}

impl LabUsbTablet {
    fn update_pen(&mut self, event: PenEvent) {
        let switches = PenSwitches::default()
            .with(PenSwitch::InRange, event.in_proximity)
            .with(PenSwitch::Touching, event.touching)
            .with(PenSwitch::Eraser, event.tool == PenTool::Eraser)
            .with(PenSwitch::Barrel, event.buttons & 1 != 0)
            .with(PenSwitch::SecondaryBarrel, event.buttons & 2 != 0);
        self.latest_report = PenSample {
            x: event.x,
            y: event.y,
            pressure: event.pressure,
            tilt_x_degrees: event.tilt_x_degrees,
            tilt_y_degrees: event.tilt_y_degrees,
            switches,
        }
        .encode_report();
    }

    fn complete(
        &mut self,
        header: UsbUrbSubmitHeader,
        payload: &[u8],
    ) -> Result<Vec<u8>, arcen_protocol::ProtocolError> {
        let (status, data) = match header.transfer_kind {
            TransferKind::Control => match self
                .device
                .handle_control(header.setup.expect("validated control URB has setup"))
            {
                ControlResponse::Ack => (UrbStatus::Success, Vec::new()),
                ControlResponse::Data(data) => (UrbStatus::Success, data),
                ControlResponse::Stall => (UrbStatus::Stall, Vec::new()),
            },
            TransferKind::Interrupt if header.endpoint.direction() == TransferDirection::In => {
                let maximum = usize::try_from(header.declared_length).unwrap_or(usize::MAX);
                (
                    UrbStatus::Success,
                    self.latest_report[..maximum.min(10)].to_vec(),
                )
            }
            TransferKind::Interrupt => (UrbStatus::Stall, Vec::new()),
        };
        let _ = payload;
        encode_usb_urb_complete(
            UsbUrbCompletionHeader {
                generation: header.generation,
                urb_id: header.urb_id,
                status,
                actual_length: u32::try_from(data.len()).unwrap_or(0),
            },
            &data,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arcen_input::LowLatencyMetadata;
    use arcen_protocol::decode_usb_urb_complete;
    use arcen_usb_bridge::{AttachmentGeneration, EndpointAddress};
    use std::num::{NonZeroU32, NonZeroU64};

    #[test]
    fn live_pen_state_becomes_interrupt_report() {
        let mut tablet = LabUsbTablet::default();
        tablet.update_pen(PenEvent {
            x: 0.25,
            y: 0.75,
            pressure: 0.5,
            tilt_x_degrees: 10.0,
            tilt_y_degrees: -20.0,
            rotation_degrees: 0.0,
            tool: PenTool::Tip,
            in_proximity: true,
            touching: true,
            buttons: 1,
            metadata: LowLatencyMetadata {
                sequence: 1,
                timestamp_ns: 1,
                coalescable: true,
            },
        });
        let frame = tablet
            .complete(
                UsbUrbSubmitHeader {
                    generation: AttachmentGeneration::new(NonZeroU64::MIN),
                    urb_id: UrbId::new(NonZeroU32::MIN),
                    endpoint: EndpointAddress(0x81),
                    transfer_kind: TransferKind::Interrupt,
                    timeout_ms: 1_000,
                    declared_length: 10,
                    setup: None,
                },
                &[],
            )
            .unwrap();
        let (completion, report) = decode_usb_urb_complete(&frame).unwrap();
        assert_eq!(completion.status, UrbStatus::Success);
        assert_eq!(report.len(), 10);
        assert_eq!(report[1] & 0b1011, 0b1011);
    }

    // The physical-capture tests moved with the code they cover, to
    // `clients/macos/usb-helper/src/capture.rs`. Deck no longer captures.
}

impl arcen_deck_core::runtime::usb::UsbTabletResponder for UsbHardResponder {
    fn device(&self) -> UsbHardDeviceMsg {
        Self::device(self)
    }

    fn update_pen(&mut self, event: PenEvent) {
        Self::update_pen(self, event);
    }

    fn submit<'a>(
        &'a mut self,
        header: UsbUrbSubmitHeader,
        payload: &'a [u8],
    ) -> arcen_deck_core::runtime::usb::BoxFuture<'a, Result<SubmitResult, String>> {
        Box::pin(Self::submit(self, header, payload))
    }

    fn cancel(
        &mut self,
        generation: arcen_usb_bridge::AttachmentGeneration,
        urb_id: UrbId,
    ) -> arcen_deck_core::runtime::usb::BoxFuture<'_, Result<Option<Vec<u8>>, String>> {
        Box::pin(Self::cancel(self, generation, urb_id))
    }

    fn has_async_completions(&self) -> bool {
        Self::has_async_completions(self)
    }

    fn next_completion(
        &mut self,
    ) -> arcen_deck_core::runtime::usb::BoxFuture<'_, Result<Vec<u8>, String>> {
        Box::pin(Self::next_completion(self))
    }

    fn shutdown(self: Box<Self>) -> arcen_deck_core::runtime::usb::BoxFuture<'static, ()> {
        Box::pin(Self::shutdown(*self))
    }

    fn hold(&mut self) -> arcen_deck_core::runtime::usb::BoxFuture<'_, bool> {
        Box::pin(Self::hold(self))
    }
}
