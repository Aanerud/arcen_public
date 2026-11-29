// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The dispatcher's I/O for one connection's forwarded devices (ADR 0030,
//! design §5.1). Which handle is in use, what a give-back during an attach
//! means and what counts against the bound are the shared
//! `arcen_usb_bridge::device_lifecycle::PierDevices`'s; admission, the
//! session decision and the bridge are `crate::usb_bridge::forwarded`'s.
//! This starts attaches off the dispatcher, sends every `usb_device_result`
//! on the bulk lane (ahead of a device's first URB) to a Deck that reads
//! them, and writes each request and outcome at Level 2.

use arcen_observability::usb_forward::{self, DeviceRequest};
use arcen_protocol::lanes::SessionRecord;
use arcen_protocol::messages::{UsbDeviceResultMsg, UsbHardDeviceMsg, HELLO_USB_DEVICE};
use arcen_usb_bridge::device_lifecycle::{
    AttachFinish, AttachRefusal, DetachOutcome, GateRefusal, GateStep, InputGate, PierDevices,
};
use arcen_usb_bridge::forward_trace::ForwardSide;
use tokio::sync::mpsc;

use crate::logging::target::NET;
use crate::usb_bridge::forwarded::{self, ForwardedBridge, ForwardedEvent};

type Attached = (u16, UsbHardDeviceMsg, Result<ForwardedBridge, String>);

/// What happened to the connection's devices.
#[derive(Debug)]
pub(crate) enum DeviceEvent {
    /// An attach finished.
    Attached(Attached),
    /// A device did something; a frame comes with room on the bulk lane.
    Bridge(Option<mpsc::OwnedPermit<SessionRecord>>, ForwardedEvent),
}

/// The forwarded devices of one connection.
#[derive(Debug)]
pub(crate) struct DeviceForwarding {
    devices: PierDevices<ForwardedBridge>,
    /// The Deck reads `usb_device_result`.
    records: bool,
    /// The Deck offered `usb_hid_forward_v1`.
    deck_forwards: bool,
    session: Option<crate::session::lifecycle::SessionMetadata>,
    binary: Option<std::path::PathBuf>,
    done_tx: mpsc::Sender<Attached>,
    done_rx: mpsc::Receiver<Attached>,
}

impl DeviceForwarding {
    /// The devices of a connection to `session`, with a Deck that reads
    /// the records (`records`) and offered forwarding (`deck_forwards`);
    /// `others` devices (the hello's tablet) are on it already.
    pub(crate) fn new(
        session: Option<crate::session::lifecycle::SessionMetadata>,
        records: bool,
        deck_forwards: bool,
        others: usize,
    ) -> Self {
        let (done_tx, done_rx) = mpsc::channel(4);
        Self {
            devices: PierDevices::new(others),
            records,
            deck_forwards,
            session,
            binary: crate::current_pier_exe(),
            done_tx,
            done_rx,
        }
    }

    /// Whether any device is attached or attaching.
    pub(crate) fn active(&self) -> bool {
        self.devices.active()
    }

    /// The hello's tablet stopped: it no longer counts.
    pub(crate) fn tablet_ended(&mut self) {
        self.devices.other_ended();
    }

    async fn send(&self, usb_out: &mpsc::Sender<SessionRecord>, result: &UsbDeviceResultMsg) {
        if !self.records {
            return;
        }
        if let Ok(text) = serde_json::to_string(result) {
            let _ = usb_out.send(SessionRecord::Text(text)).await;
        }
    }

    async fn refuse(
        &self,
        handle: u16,
        device: &UsbHardDeviceMsg,
        reason: &str,
        usb_out: &mpsc::Sender<SessionRecord>,
    ) {
        tracing::info!(target: NET, handle, %reason, "forwarded device refused; the session goes on");
        self.send(
            usb_out,
            &UsbDeviceResultMsg::refused(handle, device, reason),
        )
        .await;
    }

    /// Asks for `device` as `handle`, because of `reason`: refused at once
    /// (the answer goes out now), or attached off the dispatcher
    /// ([`Self::next_event`] brings the outcome).
    pub(crate) async fn attach(
        &mut self,
        handle: u16,
        device: UsbHardDeviceMsg,
        reason: &str,
        usb_out: &mpsc::Sender<SessionRecord>,
    ) {
        usb_forward::request(
            ForwardSide::Pier,
            DeviceRequest::Attach,
            handle,
            Some(&device),
            ForwardSide::Deck,
            reason,
        );
        let checked = self.devices.check(
            handle,
            handle == HELLO_USB_DEVICE,
            device.vendor_id,
            device.product_id,
        );
        if let Err(refusal @ AttachRefusal::RefusedEarlier { .. }) = &checked {
            usb_forward::refused(
                ForwardSide::Pier,
                Some(usb_forward::offered_identity(&device)),
                &refusal.to_string(),
            );
        }
        let authorized = checked
            .map_err(|refusal| refusal.to_string())
            .and_then(|()| {
                forwarded::authorize(&device, self.deck_forwards, self.devices.counted())
            })
            .and_then(|authorized| {
                self.binary
                    .clone()
                    .map(|binary| (authorized, binary))
                    .ok_or_else(|| "the Hard USB helper binary is unavailable".to_owned())
            });
        let (authorized, binary) = match authorized {
            Ok(ready) => ready,
            Err(reason) => {
                self.refuse(handle, &device, &reason, usb_out).await;
                return;
            }
        };
        self.devices.begin(handle);
        let session = self.session.clone();
        let taken = forwarded::generations(&self.devices);
        let done = self.done_tx.clone();
        tokio::spawn(async move {
            let result =
                forwarded::attach(&binary, session.as_ref(), handle, authorized, &taken).await;
            let _ = done.send((handle, device, result)).await;
        });
    }

    /// The Deck gives `handle` back: it is detached at once, and the answer
    /// says so. Every other device goes on.
    pub(crate) async fn detach(
        &mut self,
        handle: u16,
        reason: &str,
        usb_out: &mpsc::Sender<SessionRecord>,
    ) {
        usb_forward::request(
            ForwardSide::Pier,
            DeviceRequest::Detach,
            handle,
            None,
            ForwardSide::Deck,
            reason,
        );
        if let DetachOutcome::Detached(bridge) = self.devices.detach(handle) {
            let device = bridge.device.clone();
            bridge
                .shutdown_because(&format!("given back to the Deck: {reason}"))
                .await;
            self.send(
                usb_out,
                &UsbDeviceResultMsg::refused(handle, &device, "given back to the Deck"),
            )
            .await;
        }
    }

    /// Stops `handle` on this Pier's side because of `reason`; a refused
    /// device (`remember`) is not attached again on this connection.
    async fn stop(
        &mut self,
        handle: u16,
        reason: &str,
        remember: bool,
        usb_out: &mpsc::Sender<SessionRecord>,
    ) {
        let Some(mut bridge) = self.devices.remove(handle) else {
            return;
        };
        let dropped = bridge.gate.refuse();
        let device = bridge.device.clone();
        if remember {
            self.devices
                .remember_refusal(device.vendor_id, device.product_id);
        }
        if dropped > 0 {
            tracing::info!(
                target: NET,
                handle,
                dropped,
                "the refused device's held input reports were dropped; none reached the host"
            );
        }
        usb_forward::request(
            ForwardSide::Pier,
            DeviceRequest::Detach,
            handle,
            Some(&device),
            ForwardSide::Pier,
            reason,
        );
        tracing::warn!(target: NET, handle, %reason, "forwarded device stopped; the session goes on");
        bridge.shutdown_because(reason).await;
        self.send(
            usb_out,
            &UsbDeviceResultMsg::refused(handle, &device, reason),
        )
        .await;
    }

    /// The next thing to act on (pending forever while there is none). A
    /// device's frame waits for room on the bulk lane, so a congested lane
    /// slows the helpers, never the dispatcher. Cancel-safe.
    pub(crate) async fn next_event(
        &mut self,
        usb_out: &mpsc::Sender<SessionRecord>,
    ) -> DeviceEvent {
        let devices = &mut self.devices;
        let done = &mut self.done_rx;
        tokio::select! {
            Some(attached) = done.recv() => DeviceEvent::Attached(attached),
            Some((permit, event)) = async {
                if !devices.active() {
                    return std::future::pending().await;
                }
                let permit = usb_out.clone().reserve_owned().await.ok()?;
                Some((permit, forwarded::next_event(devices).await))
            } => DeviceEvent::Bridge(Some(permit), event),
        }
    }

    /// Acts on `event`.
    pub(crate) async fn handle(
        &mut self,
        event: DeviceEvent,
        usb_out: &mpsc::Sender<SessionRecord>,
    ) {
        match event {
            DeviceEvent::Attached((handle, device, result)) => {
                match self.devices.finish(handle, result) {
                    AttachFinish::GivenBack(bridge) => {
                        bridge
                            .shutdown_because("given back to the Deck while attaching")
                            .await;
                        self.send(
                            usb_out,
                            &UsbDeviceResultMsg::refused(handle, &device, "given back to the Deck"),
                        )
                        .await;
                    }
                    AttachFinish::Keep(bridge) => {
                        // The answer goes out ahead of the device's first
                        // URB: its frames are read only once it is in.
                        self.send(
                            usb_out,
                            &UsbDeviceResultMsg::attached(
                                handle,
                                &device,
                                std::num::NonZeroU64::new(bridge.generation().get())
                                    .unwrap_or(std::num::NonZeroU64::MIN),
                            ),
                        )
                        .await;
                        self.devices.insert(handle, bridge);
                    }
                    AttachFinish::Failed(reason) => {
                        self.refuse(handle, &device, &reason, usb_out).await;
                    }
                }
            }
            DeviceEvent::Bridge(permit, ForwardedEvent::Frame { handle, frame }) => {
                // The gate follows every transfer the host sends, and learns
                // which carry input reports, before the Deck sees it.
                let followed = self
                    .devices
                    .get_mut(handle)
                    .map_or(Ok(()), |bridge| follow_outbound(&mut bridge.gate, &frame));
                match followed {
                    Ok(()) => {
                        if let Some(permit) = permit {
                            permit.send(SessionRecord::Binary(frame));
                        }
                    }
                    Err(refusal) => {
                        drop(permit);
                        self.stop(handle, &refusal.to_string(), true, usb_out).await;
                    }
                }
            }
            DeviceEvent::Bridge(_, ForwardedEvent::Failed { handle, error }) => {
                let remember = error.kind() == std::io::ErrorKind::InvalidData;
                self.stop(handle, &failure_reason(&error), remember, usb_out)
                    .await;
            }
            DeviceEvent::Bridge(_, ForwardedEvent::Verdict { handle, result }) => match result {
                Ok(()) => self.proved(handle, usb_out).await,
                Err(reason) => self.stop(handle, &reason, true, usb_out).await,
            },
        }
    }

    /// The device's nodes are proved: its held input reports go to the
    /// host, in order, and the rest pass from now on.
    async fn proved(&mut self, handle: u16, usb_out: &mpsc::Sender<SessionRecord>) {
        let Some(bridge) = self.devices.get_mut(handle) else {
            return;
        };
        if bridge.gate.proved() {
            return;
        }
        let held = bridge.gate.prove();
        tracing::info!(target: NET, handle, held = held.len(), "forwarded device verified; its input reaches the host now");
        let mut failed = None;
        for frame in held {
            if let Err(error) = bridge.send_frame(&frame).await {
                failed = Some(error);
                break;
            }
        }
        if let Some(error) = failed {
            let remember = error.kind() == std::io::ErrorKind::InvalidData;
            self.stop(handle, &failure_reason(&error), remember, usb_out)
                .await;
        }
    }

    /// A completion from the Deck for one of the devices: `false` when no
    /// forwarded device has its generation. Until a device's nodes are
    /// proved, its input reports are held ([`arcen_usb_bridge::device_lifecycle::InputGate`]).
    pub(crate) async fn deck_frame(
        &mut self,
        generation: arcen_usb_bridge::AttachmentGeneration,
        frame: &[u8],
        usb_out: &mpsc::Sender<SessionRecord>,
    ) -> bool {
        let Some(handle) = forwarded::handle_of(&self.devices, generation) else {
            return false;
        };
        let Some(bridge) = self.devices.get_mut(handle) else {
            return false;
        };
        let step = match arcen_protocol::decode_usb_urb_complete(frame) {
            Ok((header, _)) => bridge.gate.completed(header.urb_id, frame.to_vec()),
            // Routed here by its generation, so it decodes; fail closed.
            Err(_) => GateStep::Refused(GateRefusal::Unknown(arcen_usb_bridge::UrbId::new(
                std::num::NonZeroU32::MIN,
            ))),
        };
        match step {
            GateStep::Pass(frame) => {
                if let Err(error) = bridge.send_frame(&frame).await {
                    let remember = error.kind() == std::io::ErrorKind::InvalidData;
                    self.stop(handle, &failure_reason(&error), remember, usb_out)
                        .await;
                }
            }
            GateStep::Held => {
                tracing::trace!(target: NET, handle, "input report held until the device's nodes are proved");
            }
            GateStep::Refused(refusal) => {
                // Nothing of it reached the helper.
                self.stop(handle, &refusal.to_string(), true, usb_out).await;
            }
        }
        true
    }

    /// Ends every device with the attachment.
    pub(crate) async fn shutdown(&mut self, reason: &str) {
        for (_, bridge) in self.devices.drain() {
            bridge.shutdown_because(reason).await;
        }
    }
}

/// Where a completion from the Deck goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompletionRoute {
    /// The hello tablet's bridge: its generation, or one that does not
    /// decode (an older Deck; the tablet's helper refuses a malformed one).
    Tablet,
    /// A forwarded device's, or a device's that is gone: never the tablet's
    /// helper, which would end the session on a generation it does not own.
    Forwarded(arcen_usb_bridge::AttachmentGeneration),
    /// No bridge takes it.
    Drop,
}

/// The route of a completion carrying `generation` (`None`: it does not
/// decode) while the hello tablet's bridge has `tablet`.
pub(crate) fn completion_route(
    generation: Option<arcen_usb_bridge::AttachmentGeneration>,
    tablet: Option<arcen_usb_bridge::AttachmentGeneration>,
) -> CompletionRoute {
    match (generation, tablet) {
        (Some(generation), Some(tablet)) if generation == tablet => CompletionRoute::Tablet,
        (Some(generation), _) => CompletionRoute::Forwarded(generation),
        (None, Some(_)) => CompletionRoute::Tablet,
        (None, None) => CompletionRoute::Drop,
    }
}

/// Records a frame the host's helper sends to the Deck at the device's gate:
/// a submit, or a cancel.
fn follow_outbound(gate: &mut InputGate, frame: &[u8]) -> Result<(), GateRefusal> {
    if let Ok((header, _)) = arcen_protocol::decode_usb_urb_submit(frame) {
        return gate.submitted(header.urb_id, header.endpoint, header.transfer_kind);
    }
    if let Ok((_, urb_id)) = arcen_protocol::decode_usb_urb_cancel(frame) {
        gate.cancelled(urb_id);
    }
    Ok(())
}

fn failure_reason(error: &std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::InvalidData {
        format!("a descriptor it served contradicts what was admitted: {error}")
    } else {
        format!("its bridge ended: {error}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device() -> UsbHardDeviceMsg {
        UsbHardDeviceMsg {
            vendor_id: 0x1EDB,
            product_id: 0xDA0F,
            bcd_device: 1,
            device_class: 0,
            speed: arcen_usb_bridge::UsbSpeed::Full,
            hid_report_descriptors: Vec::new(),
            serial_number: None,
        }
    }

    #[tokio::test]
    async fn a_refused_device_is_answered_and_the_rest_go_on() {
        let (usb_out, mut sent) = mpsc::channel(8);
        let mut forwarding = DeviceForwarding::new(None, true, false, 0);
        // A Deck that did not offer forwarding: refused, with the answer.
        forwarding.attach(1, device(), "ticked", &usb_out).await;
        let Some(SessionRecord::Text(text)) = sent.recv().await else {
            panic!("an answer");
        };
        let answer: UsbDeviceResultMsg = serde_json::from_str(&text).unwrap();
        assert_eq!(answer.device, 1);
        assert!(!answer.accepted);
        assert!(!forwarding.active());
        // A Deck that does not read the records hears nothing.
        let mut quiet = DeviceForwarding::new(None, false, false, 0);
        quiet.attach(1, device(), "ticked", &usb_out).await;
        assert!(sent.try_recv().is_err());
        // Giving back a device that is not attached is no error.
        forwarding.detach(9, "given back", &usb_out).await;
        assert!(sent.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_late_completion_for_a_gone_device_never_reaches_the_tablet() {
        let generation = |value| {
            arcen_usb_bridge::AttachmentGeneration::new(std::num::NonZeroU64::new(value).unwrap())
        };
        let (tablet, late) = (generation(7), generation(9));
        // With a live tablet bridge, the tablet's completions are its own,
        // and a forwarded device's late one (given back, stopped) is not.
        assert_eq!(
            completion_route(Some(tablet), Some(tablet)),
            CompletionRoute::Tablet
        );
        assert_eq!(
            completion_route(Some(late), Some(tablet)),
            CompletionRoute::Forwarded(late)
        );
        // An older Deck's frame that does not decode stays the tablet's.
        assert_eq!(
            completion_route(None, Some(tablet)),
            CompletionRoute::Tablet
        );
        assert_eq!(completion_route(None, None), CompletionRoute::Drop);
        // The forwarding set has no such device: the completion is dropped
        // and the session goes on.
        let (usb_out, mut sent) = mpsc::channel(8);
        let mut forwarding = DeviceForwarding::new(None, true, true, 1);
        let complete = arcen_protocol::encode_usb_urb_complete(
            arcen_protocol::UsbUrbCompletionHeader {
                generation: late,
                urb_id: arcen_usb_bridge::UrbId::new(std::num::NonZeroU32::MIN),
                status: arcen_usb_bridge::UrbStatus::Success,
                actual_length: 0,
            },
            &[],
        )
        .unwrap();
        assert!(!forwarding.deck_frame(late, &complete, &usb_out).await);
        assert!(sent.try_recv().is_err(), "nothing is answered for it");
    }

    #[tokio::test]
    async fn a_device_refused_after_it_attached_is_refused_again_at_once() {
        let (usb_out, mut sent) = mpsc::channel(8);
        let mut forwarding = DeviceForwarding::new(None, true, true, 0);
        forwarding
            .devices
            .remember_refusal(device().vendor_id, device().product_id);
        let mut again = device();
        again.serial_number = Some("another".to_owned());
        forwarding.attach(4, again, "plugged in", &usb_out).await;
        let Some(SessionRecord::Text(text)) = sent.recv().await else {
            panic!("an answer");
        };
        let answer: UsbDeviceResultMsg = serde_json::from_str(&text).unwrap();
        assert!(!answer.accepted);
        assert!(
            answer
                .reason
                .as_str()
                .contains("refused on this connection"),
            "{}",
            answer.reason.as_str()
        );
        assert!(!forwarding.active());
    }

    #[cfg(feature = "native-tablet")]
    mod gate {
        use super::*;
        use arcen_usb_bridge::{
            AttachmentGeneration, EndpointAddress, TransferKind, UrbId, UrbStatus,
        };
        use std::num::{NonZeroU32, NonZeroU64};
        use std::time::Duration;

        const HANDLE: u16 = 3;

        fn generation() -> AttachmentGeneration {
            AttachmentGeneration::new(NonZeroU64::new(41).unwrap())
        }

        fn urb(id: u32) -> UrbId {
            UrbId::new(NonZeroU32::new(id).unwrap())
        }

        /// A connection holding one forwarded device whose helper echoes
        /// every frame that reaches it.
        fn forwarding() -> DeviceForwarding {
            let mut forwarding = DeviceForwarding::new(None, true, true, 0);
            let process =
                crate::usb_bridge::BridgeProcess::echo_for_test(generation()).expect("cat");
            forwarding
                .devices
                .insert(HANDLE, ForwardedBridge::for_test(HANDLE, device(), process));
            forwarding
        }

        async fn host_submits_input(
            forwarding: &mut DeviceForwarding,
            id: u32,
            usb_out: &mpsc::Sender<SessionRecord>,
        ) {
            let submit = arcen_protocol::encode_usb_urb_submit(
                arcen_protocol::UsbUrbSubmitHeader {
                    generation: generation(),
                    urb_id: urb(id),
                    endpoint: EndpointAddress(0x81),
                    transfer_kind: TransferKind::Interrupt,
                    timeout_ms: 1_000,
                    declared_length: 8,
                    setup: None,
                },
                &[],
            )
            .unwrap();
            forwarding
                .handle(
                    DeviceEvent::Bridge(
                        None,
                        ForwardedEvent::Frame {
                            handle: HANDLE,
                            frame: submit,
                        },
                    ),
                    usb_out,
                )
                .await;
        }

        fn report(id: u32) -> Vec<u8> {
            arcen_protocol::encode_usb_urb_complete(
                arcen_protocol::UsbUrbCompletionHeader {
                    generation: generation(),
                    urb_id: urb(id),
                    status: UrbStatus::Success,
                    actual_length: 8,
                },
                &[0x5A; 8],
            )
            .unwrap()
        }

        /// What reached the helper (it echoes it), if anything did soon.
        async fn reached_helper(forwarding: &mut DeviceForwarding) -> Option<Vec<u8>> {
            match tokio::time::timeout(
                Duration::from_millis(300),
                forwarded::next_event(&mut forwarding.devices),
            )
            .await
            {
                Ok(ForwardedEvent::Frame { frame, .. }) => Some(frame),
                Ok(other) => panic!("{other:?}"),
                Err(_) => None,
            }
        }

        fn refusal(record: Option<SessionRecord>) -> String {
            let Some(SessionRecord::Text(text)) = record else {
                panic!("an answer");
            };
            let answer: UsbDeviceResultMsg = serde_json::from_str(&text).unwrap();
            assert!(!answer.accepted);
            answer.reason.as_str().to_owned()
        }

        #[tokio::test]
        async fn an_input_report_reaches_the_helper_only_after_the_verdict() {
            let (usb_out, mut sent) = mpsc::channel(8);
            let mut forwarding = forwarding();
            host_submits_input(&mut forwarding, 1, &usb_out).await;
            assert!(
                forwarding
                    .deck_frame(generation(), &report(1), &usb_out)
                    .await
            );
            assert_eq!(reached_helper(&mut forwarding).await, None, "held");
            forwarding
                .handle(
                    DeviceEvent::Bridge(
                        None,
                        ForwardedEvent::Verdict {
                            handle: HANDLE,
                            result: Ok(()),
                        },
                    ),
                    &usb_out,
                )
                .await;
            assert_eq!(reached_helper(&mut forwarding).await, Some(report(1)));
            // Proved: the next report passes at once.
            host_submits_input(&mut forwarding, 2, &usb_out).await;
            assert!(
                forwarding
                    .deck_frame(generation(), &report(2), &usb_out)
                    .await
            );
            assert_eq!(reached_helper(&mut forwarding).await, Some(report(2)));
            assert!(forwarding.active());
            assert!(sent.try_recv().is_err(), "no refusal");
        }

        #[tokio::test]
        async fn a_second_copy_of_a_held_report_stops_the_device_with_nothing_delivered() {
            let (usb_out, mut sent) = mpsc::channel(8);
            let mut forwarding = forwarding();
            host_submits_input(&mut forwarding, 1, &usb_out).await;
            assert!(
                forwarding
                    .deck_frame(generation(), &report(1), &usb_out)
                    .await
            );
            assert_eq!(reached_helper(&mut forwarding).await, None, "held");
            assert!(
                forwarding
                    .deck_frame(generation(), &report(1), &usb_out)
                    .await
            );
            assert!(!forwarding.active(), "stopped");
            assert!(refusal(sent.recv().await).contains("twice"));
            // Refused for the rest of the connection.
            forwarding.attach(4, device(), "plugged in", &usb_out).await;
            assert!(refusal(sent.recv().await).contains("refused on this connection"));
        }

        #[tokio::test]
        async fn an_answer_to_a_transfer_the_host_never_sent_stops_the_device() {
            let (usb_out, mut sent) = mpsc::channel(8);
            let mut forwarding = forwarding();
            assert!(
                forwarding
                    .deck_frame(generation(), &report(9), &usb_out)
                    .await
            );
            assert!(!forwarding.active(), "stopped");
            assert!(refusal(sent.recv().await).contains("has not sent"));
        }
    }
}
