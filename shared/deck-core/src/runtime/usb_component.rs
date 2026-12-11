// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The Deck's half of the Arcen USB component link, over any local byte
//! stream (macOS: the privileged helper's Unix socket, ADR 0011; Windows:
//! the `ArcenUsbComponent` service's named pipe, ADR 0024).
//!
//! The component captures the tablet; the Deck forwards the *same*
//! `arcen-protocol` URB frames it exchanges with the Pier, wrapped in the
//! shared [`arcen_usb_bridge::component_ipc`] frames, so this link adds no
//! second wire format. A platform adapter only opens the stream and proves
//! who is at the other end (macOS: a root peer; Windows: the service
//! process running as `SYSTEM`); everything after that is here.

use std::time::Duration;

use arcen_input::PenEvent;
use arcen_protocol::messages::{UsbHardDeviceMsg, UsbHidReportDescriptorMsg};
use arcen_protocol::{UsbUrbSubmitHeader, encode_usb_urb_cancel, encode_usb_urb_submit};
use arcen_usb_bridge::component_ipc::{
    self, CaptureKind, CaptureRequest, ComponentInfo, TAG_CANCEL, TAG_COMPLETE, TAG_ERROR,
    TAG_HELD, TAG_HELLO, TAG_HOLD, TAG_INFO, TAG_OUT_WRITTEN, TAG_PROVE, TAG_SELECT, TAG_SUBMIT,
};
use arcen_usb_bridge::{AttachmentGeneration, UrbId};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::runtime::usb::{BoxFuture, UsbSubmitResult, UsbTabletResponder};

/// How long [`ComponentClient::handshake`] waits for the info frame after
/// the hello. A current component writes it immediately; an older one never
/// does, and then this is the only cost.
pub const INFO_WAIT: Duration = Duration::from_millis(300);

/// What the log says when the component did not name its backend.
pub const BACKEND_UNREPORTED: &str = "unreported (older helper: libusb)";

/// The error of [`ComponentClient::request`] when the component predates
/// device requests (its info frame lacks `select=1`): it captured the
/// device it picked itself, which the client already let go.
pub const COMPONENT_OUTDATED: &str =
    "the Arcen USB component on this computer predates device requests; update it";

/// How long [`ComponentClient::hold`] waits for the component's answer.
pub const HOLD_WAIT: Duration = Duration::from_secs(3);

/// Proves this Deck's identity for a component's [`TAG_PROVE`] nonce
/// (macOS: a Mach message the helper checks; #712 R5-09). Returns once the
/// proof is sent; the component decides.
pub type ComponentProver = std::sync::Arc<
    dyn Fn([u8; component_ipc::PROOF_NONCE_BYTES]) -> Result<(), String> + Send + Sync,
>;

/// One connected component session: the tablet stays captured until it is
/// dropped or [`ComponentClient::shutdown`].
pub struct ComponentClient<S> {
    stream: S,
    /// How messages name the other end ("privileged USB helper", "Arcen USB
    /// component").
    peer: &'static str,
    device: UsbHardDeviceMsg,
    /// Bytes received that do not yet form a whole frame.
    ///
    /// This lives in the struct, not on the stack of a future, because
    /// [`Self::next_completion`] is polled inside a `tokio::select!`. A future
    /// dropped mid-frame must not take received bytes with it.
    rx: Vec<u8>,
    /// What the component said in its info frame.
    info: Option<ComponentInfo>,
    /// The OUT written count ([`TAG_OUT_WRITTEN`]) for the completion that
    /// follows it; in the struct for the same reason as `rx`.
    written: Option<Vec<u8>>,
}

impl<S> std::fmt::Debug for ComponentClient<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ComponentClient")
            .field("peer", &self.peer)
            .field("device", &(self.device.vendor_id, self.device.product_id))
            .field("buffered", &self.rx.len())
            .field("info", &self.info)
            .finish_non_exhaustive()
    }
}

impl<S> ComponentClient<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    /// Reads the component's hello (or its refusal) and its info frame from
    /// a stream whose peer the caller has already verified.
    ///
    /// # Errors
    ///
    /// The component refused (its own reason), went away, or sent a
    /// malformed hello.
    pub async fn handshake(stream: S, peer: &'static str) -> Result<Self, String> {
        Self::handshake_proving(stream, peer, None).await
    }

    /// [`Self::handshake`], answering a component's [`TAG_PROVE`] with
    /// `prover`. Without one, a component that asks for a proof ends the
    /// handshake.
    ///
    /// # Errors
    ///
    /// As [`Self::handshake`]; or the proof could not be given.
    pub async fn handshake_proving(
        mut stream: S,
        peer: &'static str,
        prover: Option<&ComponentProver>,
    ) -> Result<Self, String> {
        let mut rx = Vec::new();
        let mut answered_proof = false;
        let (tag, payload) = loop {
            let (tag, payload) = read_frame(&mut stream, &mut rx, peer).await?;
            if tag != TAG_PROVE {
                break (tag, payload);
            }
            // One proof per connection, and only with a prover.
            if answered_proof {
                return Err(format!("{peer} asked for a second identity proof"));
            }
            let Some(prover) = prover else {
                return Err(format!(
                    "{peer} asks for a proof of this Deck's identity that this Deck cannot give"
                ));
            };
            let nonce = component_ipc::decode_prove(&payload)
                .ok_or_else(|| format!("{peer} sent a malformed identity proof request"))?;
            prover(nonce).map_err(|error| format!("prove this Deck to the {peer}: {error}"))?;
            answered_proof = true;
        };
        match tag {
            TAG_HELLO => {}
            TAG_ERROR => {
                return Err(format!(
                    "{peer} refused: {}",
                    String::from_utf8_lossy(&payload)
                ));
            }
            other => return Err(format!("unexpected {peer} handshake tag {other:#04x}")),
        }
        let device =
            hello_device(&payload).ok_or_else(|| format!("{peer} sent a short handshake"))?;
        let info = read_info(&mut stream, &mut rx, peer).await;
        let mut client = Self {
            stream,
            peer,
            device,
            rx,
            info,
            written: None,
        };
        client.device.serial_number = client.info.as_ref().and_then(|info| info.serial.clone());
        Ok(client)
    }

    /// Asks the component for the device `request` names ([`TAG_SELECT`],
    /// the first frame), then reads its hello and info, on a stream whose
    /// peer the caller has already verified. The device must be the one
    /// asked for.
    ///
    /// # Errors
    ///
    /// [`COMPONENT_OUTDATED`] for a component that predates requests (the
    /// stream is closed, which gives back whatever it captured); the
    /// component's refusal (an `in use:` refusal keeps its prefix); a
    /// device that is not the one asked for (given back at once); or the
    /// handshake's error.
    pub async fn request(
        stream: S,
        peer: &'static str,
        request: &CaptureRequest,
    ) -> Result<Self, String> {
        Self::request_proving(stream, peer, request, None).await
    }

    /// [`Self::request`], answering a component's [`TAG_PROVE`] with
    /// `prover`.
    ///
    /// # Errors
    ///
    /// As [`Self::request`].
    pub async fn request_proving(
        mut stream: S,
        peer: &'static str,
        request: &CaptureRequest,
        prover: Option<&ComponentProver>,
    ) -> Result<Self, String> {
        write_frame(
            &mut stream,
            TAG_SELECT,
            &component_ipc::encode_select(request),
            peer,
        )
        .await?;
        let client = Self::handshake_proving(stream, peer, prover)
            .await
            .map_err(|error| {
                // Keep the component's own `in use:` refusal recognisable.
                error
                    .strip_prefix(&format!("{peer} refused: "))
                    .filter(|reason| reason.starts_with(component_ipc::IN_USE_PREFIX))
                    .map_or(error.clone(), str::to_owned)
            })?;
        if !client.info.as_ref().is_some_and(|info| info.select) {
            client.shutdown().await;
            return Err(COMPONENT_OUTDATED.to_owned());
        }
        if !request.names(
            client.device.vendor_id,
            client.device.product_id,
            client.device.serial(),
        ) {
            let captured = (client.device.vendor_id, client.device.product_id);
            client.shutdown().await;
            return Err(format!(
                "the {peer} captured {:04x}:{:04x}, not the device asked for ({})",
                captured.0,
                captured.1,
                request.describe()
            ));
        }
        Ok(client)
    }

    /// Whether the component can keep the device across a lost connection.
    #[must_use]
    pub fn can_hold(&self) -> bool {
        self.info.as_ref().is_some_and(|info| info.hold)
    }

    /// Asks the component to drop every transfer in flight and keep the
    /// device captured for the next connection ([`TAG_HOLD`]); completions
    /// still on their way are discarded. `false` when the component cannot,
    /// did not answer within [`HOLD_WAIT`], or refused: the caller then
    /// gives the device back.
    pub async fn hold(&mut self) -> bool {
        if !self.can_hold() {
            return false;
        }
        if write_frame(&mut self.stream, TAG_HOLD, &[], self.peer)
            .await
            .is_err()
        {
            return false;
        }
        let peer = self.peer;
        self.written = None;
        let wait = async {
            loop {
                match take_frame(&mut self.rx, peer)? {
                    Some((TAG_HELD, _)) => return Ok::<bool, String>(true),
                    Some((TAG_ERROR, _)) => return Ok(false),
                    Some(_) => {}
                    None => fill(&mut self.stream, &mut self.rx, peer).await?,
                }
            }
        };
        matches!(tokio::time::timeout(HOLD_WAIT, wait).await, Ok(Ok(true)))
    }

    /// The device the component captured.
    #[must_use]
    pub fn device(&self) -> UsbHardDeviceMsg {
        self.device.clone()
    }

    /// The capture backend the component reported (`libusb`, `iousbhost`,
    /// `winusb`, `emulated`), or [`BACKEND_UNREPORTED`].
    #[must_use]
    pub fn backend(&self) -> &str {
        self.info
            .as_ref()
            .map(|info| info.backend.as_str())
            .filter(|backend| !backend.is_empty())
            .unwrap_or(BACKEND_UNREPORTED)
    }

    /// Forwards one URB to the component.
    ///
    /// # Errors
    ///
    /// Re-encoding failed or the component has gone away.
    pub async fn submit(
        &mut self,
        header: UsbUrbSubmitHeader,
        payload: &[u8],
    ) -> Result<(), String> {
        let frame = encode_usb_urb_submit(header, payload)
            .map_err(|error| format!("re-encode Hard USB submit for {}: {error:?}", self.peer))?;
        write_frame(&mut self.stream, TAG_SUBMIT, &frame, self.peer).await
    }

    /// Forwards one cancellation to the component; its terminal completion
    /// arrives through [`Self::next_completion`].
    ///
    /// # Errors
    ///
    /// The component has gone away.
    pub async fn cancel(
        &mut self,
        generation: AttachmentGeneration,
        urb_id: UrbId,
    ) -> Result<(), String> {
        let frame = encode_usb_urb_cancel(generation, urb_id);
        write_frame(&mut self.stream, TAG_CANCEL, &frame, self.peer).await
    }

    /// Waits for the component's next completion frame, ready to send to
    /// the Pier.
    ///
    /// **Cancellation-safe.** It is polled as a `tokio::select!` branch and
    /// dropped mid-flight constantly, so every received byte is accumulated
    /// in `self.rx` before any parsing, and the only await is a plain `read`
    /// (cancel-safe: either bytes land in `self.rx` or nothing happened). A
    /// component may write a frame's length, tag and payload separately; a
    /// `read_exact` on the stack would lose a lone length to a dropped
    /// future and then parse a length out of the middle of a frame.
    ///
    /// # Errors
    ///
    /// The component reported an error or disconnected.
    pub async fn next_completion(&mut self) -> Result<Vec<u8>, String> {
        loop {
            // Drain what is already buffered before touching the stream: a
            // single read can deliver several frames.
            if let Some((tag, payload)) = take_frame(&mut self.rx, self.peer)? {
                match tag {
                    TAG_COMPLETE => {
                        return Ok(match self.written.take() {
                            Some(written) => {
                                arcen_protocol::wire::usb_urb_out_written_merge(&written, payload)
                            }
                            None => payload,
                        });
                    }
                    // Kept for the completion of the same URB that follows.
                    TAG_OUT_WRITTEN
                        if payload.len() == arcen_protocol::USB_URB_COMPLETE_HEADER_SIZE =>
                    {
                        self.written = Some(payload);
                    }
                    TAG_ERROR => {
                        return Err(format!(
                            "{} error: {}",
                            self.peer,
                            String::from_utf8_lossy(&payload)
                        ));
                    }
                    // Arrived after the handshake wait: note it once.
                    TAG_INFO if self.info.is_none() => {
                        self.info = Some(ComponentInfo::decode(&payload));
                        tracing::info!(
                            target: crate::log_target::USB,
                            backend = self.backend(),
                            "{} capture backend",
                            self.peer
                        );
                    }
                    _ => {}
                }
                continue;
            }
            fill(&mut self.stream, &mut self.rx, self.peer).await?;
        }
    }

    /// Closes the session, which makes the component release the tablet.
    pub async fn shutdown(mut self) {
        let _ = self.stream.shutdown().await;
    }
}

impl<S> UsbTabletResponder for ComponentClient<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    fn device(&self) -> UsbHardDeviceMsg {
        Self::device(self)
    }

    fn update_pen(&mut self, _event: PenEvent) {}

    fn submit<'a>(
        &'a mut self,
        header: UsbUrbSubmitHeader,
        payload: &'a [u8],
    ) -> BoxFuture<'a, Result<UsbSubmitResult, String>> {
        Box::pin(async move {
            Self::submit(self, header, payload).await?;
            Ok(UsbSubmitResult::Pending)
        })
    }

    fn cancel(
        &mut self,
        generation: AttachmentGeneration,
        urb_id: UrbId,
    ) -> BoxFuture<'_, Result<Option<Vec<u8>>, String>> {
        Box::pin(async move {
            Self::cancel(self, generation, urb_id).await?;
            Ok(None)
        })
    }

    fn has_async_completions(&self) -> bool {
        true
    }

    fn next_completion(&mut self) -> BoxFuture<'_, Result<Vec<u8>, String>> {
        Box::pin(Self::next_completion(self))
    }

    fn shutdown(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(Self::shutdown(*self))
    }

    fn hold(&mut self) -> BoxFuture<'_, bool> {
        Box::pin(Self::hold(self))
    }
}

/// Opens the component (`open` connects and verifies the peer) and asks it
/// for the device `request` names. A component that predates requests is
/// asked again the old way for a tablet only, and its tablet is kept only
/// when it is the one asked for; it is never asked for another device.
///
/// # Errors
///
/// As [`ComponentClient::request`]; for another device from an older
/// component, [`crate::session_devices::CAPTURE_UNSUPPORTED`].
pub async fn open_component<S, F, Fut>(
    open: F,
    peer: &'static str,
    request: &CaptureRequest,
) -> Result<ComponentClient<S>, String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<S, String>>,
{
    open_component_proving(open, peer, request, None).await
}

/// [`open_component`], answering a component's [`TAG_PROVE`] with `prover`
/// (#712 R5-09).
///
/// # Errors
///
/// As [`open_component`].
pub async fn open_component_proving<S, F, Fut>(
    mut open: F,
    peer: &'static str,
    request: &CaptureRequest,
    prover: Option<ComponentProver>,
) -> Result<ComponentClient<S>, String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<S, String>>,
{
    match ComponentClient::request_proving(open().await?, peer, request, prover.as_ref()).await {
        Err(error) if error == COMPONENT_OUTDATED => {
            tracing::warn!(
                target: crate::log_target::USB,
                request = %request.describe(),
                "{peer} predates device requests"
            );
            if request.kind == CaptureKind::Device {
                return Err(crate::session_devices::CAPTURE_UNSUPPORTED.to_owned());
            }
            let legacy =
                ComponentClient::handshake_proving(open().await?, peer, prover.as_ref()).await?;
            let device = legacy.device();
            // An older component reports no serial number: the ids decide.
            if request.names_reported(device.vendor_id, device.product_id, device.serial()) {
                Ok(legacy)
            } else {
                legacy.shutdown().await;
                Err(format!(
                    "the {peer} picked {:04x}:{:04x}, not the ticked tablet; it was given back",
                    device.vendor_id, device.product_id
                ))
            }
        }
        other => other,
    }
}

async fn write_frame<S: AsyncWrite + Unpin>(
    stream: &mut S,
    tag: u8,
    payload: &[u8],
    peer: &str,
) -> Result<(), String> {
    let frame = component_ipc::encode_frame(tag, payload)
        .map_err(|_| format!("Hard USB frame for the {peer} exceeds the bound"))?;
    stream
        .write_all(&frame)
        .await
        .map_err(|error| format!("write {peer} frame: {error}"))?;
    stream
        .flush()
        .await
        .map_err(|error| format!("flush {peer} frame: {error}"))
}

/// Takes one whole frame out of `buffer`, or reports that more bytes are
/// needed. Kept apart from any I/O so split and coalesced delivery can be
/// tested directly.
fn take_frame(buffer: &mut Vec<u8>, peer: &str) -> Result<Option<(u8, Vec<u8>)>, String> {
    component_ipc::take_frame(buffer).map_err(|error| match error {
        component_ipc::FrameError::Empty => format!("{peer} sent an empty frame"),
        other => other.to_string(),
    })
}

/// Reads once, appending to `buffer`. `read` is cancel-safe and `buffer` is
/// owned by the caller, so a dropped future cannot lose bytes.
async fn fill<S: AsyncRead + Unpin>(
    stream: &mut S,
    buffer: &mut Vec<u8>,
    peer: &str,
) -> Result<(), String> {
    let mut chunk = [0_u8; 4096];
    let read = stream
        .read(&mut chunk)
        .await
        .map_err(|error| format!("read {peer} frame: {error}"))?;
    if read == 0 {
        return Err(format!("{peer} closed the connection"));
    }
    buffer.extend_from_slice(&chunk[..read]);
    Ok(())
}

/// Reads exactly one frame, for the handshake.
async fn read_frame<S: AsyncRead + Unpin>(
    stream: &mut S,
    buffer: &mut Vec<u8>,
    peer: &str,
) -> Result<(u8, Vec<u8>), String> {
    loop {
        if let Some(frame) = take_frame(buffer, peer)? {
            return Ok(frame);
        }
        fill(stream, buffer, peer).await?;
    }
}

/// Takes the info frame that follows the hello, waiting at most
/// [`INFO_WAIT`]. Any other frame stays buffered for
/// [`ComponentClient::next_completion`]; a read failure here is left for it
/// to report.
async fn read_info<S: AsyncRead + Unpin>(
    stream: &mut S,
    buffer: &mut Vec<u8>,
    peer: &str,
) -> Option<ComponentInfo> {
    let wait = async {
        loop {
            match component_ipc::whole_frame_tag(buffer) {
                Some(TAG_INFO) => {
                    return take_frame(buffer, peer)
                        .ok()
                        .flatten()
                        .map(|(_, payload)| ComponentInfo::decode(&payload));
                }
                Some(_) => return None,
                // A header that can never complete (empty or oversized) is
                // left for `next_completion` to refuse; stop reading here.
                None if buffer.len() >= 4
                    && component_ipc::take_frame(&mut buffer[..4].to_vec()).is_err() =>
                {
                    return None;
                }
                None => {}
            }
            if fill(stream, buffer, peer).await.is_err() {
                return None;
            }
        }
    };
    tokio::time::timeout(INFO_WAIT, wait).await.ok().flatten()
}

/// Decodes the component's hello: an eight-byte identity followed by the HID
/// report descriptors that made the device admissible. An older helper sends
/// only the identity; the Pier then refuses Hard USB with a clear reason
/// rather than guessing from the vendor id. A malformed trailer is refused.
#[must_use]
pub fn hello_device(payload: &[u8]) -> Option<UsbHardDeviceMsg> {
    let hello = component_ipc::decode_hello(payload)?;
    Some(UsbHardDeviceMsg {
        vendor_id: hello.vendor_id,
        product_id: hello.product_id,
        bcd_device: hello.bcd_device,
        device_class: hello.device_class,
        speed: hello.speed,
        hid_report_descriptors: hello
            .report_descriptors
            .iter()
            .map(|(interface, bytes)| UsbHidReportDescriptorMsg::new(*interface, bytes))
            .collect(),
        serial_number: None,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use arcen_usb_bridge::UsbSpeed;
    use arcen_usb_bridge::component_ipc::MAX_FRAME_BYTES;
    use tokio::io::{DuplexStream, duplex};

    const PEER: &str = "test component";
    const IDENTITY: [u8; 8] = [0x6a, 0x05, 0x17, 0x03, 0x00, 0x01, 0x00, 0x01];

    /// One wire frame, the way the components write it.
    fn wire(tag: u8, payload: &[u8]) -> Vec<u8> {
        component_ipc::encode_frame(tag, payload).expect("fits")
    }

    #[test]
    fn an_older_helpers_identity_only_hello_still_decodes() {
        let device = hello_device(&IDENTITY).expect("decodes");
        assert_eq!(device.vendor_id, 0x056a);
        assert_eq!(device.product_id, 0x0317);
        assert_eq!(device.bcd_device, 0x0100);
        assert_eq!(device.device_class, 0);
        assert_eq!(device.speed, UsbSpeed::Full);
        assert!(device.hid_report_descriptors.is_empty());
    }

    #[test]
    fn an_intuos5_style_hello_is_a_bridgeable_tablet() {
        use arcen_usb_bridge::descriptor_fixtures::{
            INTUOS5_STYLE_MOUSE_INTERFACE, INTUOS5_STYLE_PEN_INTERFACE,
            INTUOS5_STYLE_VENDOR_CONTROL_INTERFACE,
        };
        let mut payload = IDENTITY.to_vec();
        payload.push(3);
        for (interface, descriptor) in [
            (0_u8, INTUOS5_STYLE_PEN_INTERFACE),
            (1, INTUOS5_STYLE_VENDOR_CONTROL_INTERFACE),
            (2, INTUOS5_STYLE_MOUSE_INTERFACE),
        ] {
            payload.push(interface);
            payload.extend_from_slice(&u16::try_from(descriptor.len()).unwrap().to_le_bytes());
            payload.extend_from_slice(descriptor);
        }
        let device = hello_device(&payload).expect("decodes");
        let descriptors = device.report_descriptors().expect("valid descriptors");
        assert_eq!(descriptors.len(), 3);
        assert!(
            arcen_usb_bridge::authorize_hard_usb_tablet(device.device_class, &descriptors).is_ok()
        );
    }

    #[test]
    fn a_tablet_ticked_with_its_serial_number_stays_captured_from_the_components_hello() {
        use crate::hid_devices::{ForwardChoice, captured_is_chosen};
        // The device list read the tablet's serial number; the component's
        // hello carries none. The tick still names the captured tablet.
        let captured = hello_device(&IDENTITY).expect("decodes");
        let ticked = ForwardChoice::device(0x056a, 0x0317, Some("8HQ00Z1234".to_owned()), true);
        assert!(captured_is_chosen(&ticked, &captured));
        let another = ForwardChoice::device(0x056a, 0x0318, Some("8HQ00Z1234".to_owned()), true);
        assert!(!captured_is_chosen(&another, &captured));
    }

    #[test]
    fn a_short_or_unknown_speed_hello_is_refused() {
        assert!(hello_device(&[1, 2, 3]).is_none());
        let mut unknown = IDENTITY;
        unknown[7] = 0xff;
        assert!(hello_device(&unknown).is_none());
    }

    async fn connected(
        sent: &[u8],
    ) -> (Result<ComponentClient<DuplexStream>, String>, DuplexStream) {
        let (mut component, deck) = duplex(64 * 1024);
        component.write_all(sent).await.expect("write");
        (ComponentClient::handshake(deck, PEER).await, component)
    }

    #[tokio::test]
    async fn the_handshake_reads_the_hello_then_the_info_and_keeps_later_frames() {
        let mut sent = wire(TAG_HELLO, &IDENTITY);
        sent.extend(wire(TAG_INFO, b"backend=winusb"));
        sent.extend(wire(TAG_COMPLETE, b"urb"));
        let (client, _component) = connected(&sent).await;
        let mut client = client.expect("handshake");
        assert_eq!(client.device().product_id, 0x0317);
        assert_eq!(client.backend(), "winusb");
        assert_eq!(client.next_completion().await.expect("completion"), b"urb");
    }

    #[tokio::test]
    async fn a_refusal_carries_the_components_own_reason() {
        let (client, _component) =
            connected(&wire(TAG_ERROR, b"no prepared tablet is attached")).await;
        let refusal = client.expect_err("refused");
        assert_eq!(
            refusal,
            "test component refused: no prepared tablet is attached"
        );
    }

    /// A component that asks for an identity proof gets the nonce proved
    /// once, then the handshake goes on; a Deck without a prover, or a
    /// second request, ends it (#712 R5-09).
    #[tokio::test]
    async fn a_proof_request_is_answered_once_by_the_prover_and_refused_without_one() {
        let nonce = [9_u8; component_ipc::PROOF_NONCE_BYTES];
        let mut sent = wire(TAG_PROVE, &component_ipc::encode_prove(nonce));
        sent.extend(wire(TAG_HELLO, &IDENTITY));
        sent.extend(wire(TAG_INFO, b"backend=iousbhost"));

        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = std::sync::Arc::clone(&seen);
        let prover: ComponentProver = std::sync::Arc::new(move |nonce| {
            record.lock().unwrap().push(nonce);
            Ok(())
        });
        let (mut component, deck) = duplex(64 * 1024);
        component.write_all(&sent).await.expect("write");
        let client = ComponentClient::handshake_proving(deck, PEER, Some(&prover))
            .await
            .expect("proved, then the hello");
        assert_eq!(client.device().product_id, 0x0317);
        assert_eq!(*seen.lock().unwrap(), vec![nonce]);

        let (refused, _component) = connected(&sent).await;
        assert!(
            refused.expect_err("no prover").contains("cannot give"),
            "a Deck without a prover ends the handshake"
        );

        let mut twice = wire(TAG_PROVE, &component_ipc::encode_prove(nonce));
        twice.extend(wire(TAG_PROVE, &component_ipc::encode_prove(nonce)));
        let (mut component, deck) = duplex(64 * 1024);
        component.write_all(&twice).await.expect("write");
        let second = ComponentClient::handshake_proving(deck, PEER, Some(&prover)).await;
        assert!(second.expect_err("second proof").contains("second"));

        let failing: ComponentProver =
            std::sync::Arc::new(|_| Err("the helper's Mach service is absent".to_owned()));
        let (mut component, deck) = duplex(64 * 1024);
        component.write_all(&sent).await.expect("write");
        let failed = ComponentClient::handshake_proving(deck, PEER, Some(&failing)).await;
        assert!(failed.expect_err("failed proof").contains("absent"));
    }

    #[tokio::test]
    async fn a_hostile_header_after_the_hello_stops_the_info_wait_at_once() {
        let mut sent = wire(TAG_HELLO, &IDENTITY);
        sent.extend(u32::try_from(MAX_FRAME_BYTES + 1).unwrap().to_le_bytes());
        let started = std::time::Instant::now();
        let (client, _component) = connected(&sent).await;
        let mut client = client.expect("handshake");
        assert!(started.elapsed() < INFO_WAIT);
        assert_eq!(client.backend(), BACKEND_UNREPORTED);
        assert!(
            client.next_completion().await.is_err(),
            "left for next_completion"
        );
    }

    #[tokio::test]
    async fn an_older_helper_without_info_costs_only_the_wait() {
        let started = std::time::Instant::now();
        let (client, _component) = connected(&wire(TAG_HELLO, &IDENTITY)).await;
        assert_eq!(client.expect("handshake").backend(), BACKEND_UNREPORTED);
        assert!(started.elapsed() < INFO_WAIT * 3);
    }

    #[tokio::test]
    async fn a_late_info_frame_is_noted_and_skipped_by_the_completion_reader() {
        let (client, mut component) = connected(&wire(TAG_HELLO, &IDENTITY)).await;
        let mut client = client.expect("handshake");
        let mut sent = wire(TAG_INFO, b"backend=iousbhost");
        sent.extend(wire(TAG_COMPLETE, b"urb"));
        component.write_all(&sent).await.expect("write");
        assert_eq!(client.next_completion().await.expect("completion"), b"urb");
        assert_eq!(client.backend(), "iousbhost");
    }

    #[tokio::test]
    async fn a_completion_split_across_dropped_reads_arrives_intact() {
        let (client, mut component) = connected(&wire(TAG_HELLO, &IDENTITY)).await;
        let mut client = client.expect("handshake");
        let whole = wire(TAG_COMPLETE, b"pen-report");
        for byte in &whole[..whole.len() - 1] {
            component.write_all(&[*byte]).await.expect("write");
            // A select! branch that loses the race drops the future.
            let pending =
                tokio::time::timeout(Duration::from_millis(5), client.next_completion()).await;
            assert!(pending.is_err(), "not a whole frame yet");
        }
        component
            .write_all(&whole[whole.len() - 1..])
            .await
            .expect("write");
        assert_eq!(
            client.next_completion().await.expect("completion"),
            b"pen-report"
        );
    }

    /// #718 R1-05, both directions. A current component sends an OUT
    /// transfer's written count before its plain completion. A current Deck
    /// forwards the count to a Pier that reads it, and the plain completion
    /// (byte for byte what a Deck sent before) to an older Pier. A count for
    /// another URB, or one left over from a held device, is never used.
    #[tokio::test]
    async fn a_written_count_reaches_a_pier_that_reads_it_and_no_other() {
        use crate::runtime::usb::UsbDevices;
        use arcen_protocol::wire::{
            encode_usb_urb_out_written, usb_urb_completion_has_out_written,
        };
        use arcen_protocol::{
            UsbUrbCompletionHeader, decode_usb_urb_complete, encode_usb_urb_complete,
        };
        use arcen_usb_bridge::UrbStatus;
        use std::num::{NonZeroU32, NonZeroU64};
        let header = |urb: u32, actual_length: u32| UsbUrbCompletionHeader {
            generation: AttachmentGeneration::new(NonZeroU64::new(5).expect("non-zero")),
            urb_id: UrbId::new(NonZeroU32::new(urb).expect("non-zero")),
            status: UrbStatus::Success,
            actual_length,
        };
        let plain = |urb: u32| encode_usb_urb_complete(header(urb, 0), &[]).expect("encodes");
        let written = |urb: u32| encode_usb_urb_out_written(header(urb, 7)).expect("encodes");
        let component_sends = || {
            let mut sent = wire(TAG_HELLO, &IDENTITY);
            sent.extend(wire(TAG_OUT_WRITTEN, &written(3)));
            sent.extend(wire(TAG_COMPLETE, &plain(3)));
            // A count for URB 4 before URB 5's completion is ignored.
            sent.extend(wire(TAG_OUT_WRITTEN, &written(4)));
            sent.extend(wire(TAG_COMPLETE, &plain(5)));
            sent
        };
        for (reads_it, expected_three) in [(true, written(3)), (false, plain(3))] {
            let (client, _component) = connected(&component_sends()).await;
            let mut devices = UsbDevices::new(false).with_out_written(reads_it);
            devices.insert_hello(Box::new(client.expect("handshake")));
            let first = devices.next_completion().await.expect("completion");
            assert_eq!(first, expected_three, "Pier reads counts: {reads_it}");
            let (decoded, payload) = decode_usb_urb_complete(&first).expect("decodes");
            assert!(payload.is_empty());
            assert_eq!(decoded.actual_length, if reads_it { 7 } else { 0 });
            assert_eq!(
                devices.next_completion().await.expect("completion"),
                plain(5)
            );
        }

        // An older component sends no count: its completions pass through.
        let mut sent = wire(TAG_HELLO, &IDENTITY);
        sent.extend(wire(TAG_COMPLETE, &plain(3)));
        let (client, _component) = connected(&sent).await;
        let mut devices = UsbDevices::new(false).with_out_written(true);
        devices.insert_hello(Box::new(client.expect("handshake")));
        let only = devices.next_completion().await.expect("completion");
        assert_eq!(only, plain(3));
        assert!(!usb_urb_completion_has_out_written(&only));
    }

    #[tokio::test]
    async fn submits_and_cancels_reach_the_component_as_tagged_frames() {
        use arcen_usb_bridge::{EndpointAddress, TransferKind};
        use std::num::{NonZeroU32, NonZeroU64};
        let (client, mut component) = connected(&wire(TAG_HELLO, &IDENTITY)).await;
        let mut client: Box<dyn UsbTabletResponder> = Box::new(client.expect("handshake"));
        let generation = AttachmentGeneration::new(NonZeroU64::MIN);
        let urb_id = UrbId::new(NonZeroU32::MIN);
        let header = UsbUrbSubmitHeader {
            generation,
            urb_id,
            endpoint: EndpointAddress(0x81),
            transfer_kind: TransferKind::Interrupt,
            timeout_ms: 1_000,
            declared_length: 10,
            setup: None,
        };
        assert!(matches!(
            client.submit(header, &[]).await.expect("submit"),
            UsbSubmitResult::Pending
        ));
        assert!(
            client
                .cancel(generation, urb_id)
                .await
                .expect("cancel")
                .is_none()
        );
        assert!(client.has_async_completions());
        client.shutdown().await;
        let mut received = Vec::new();
        component.read_to_end(&mut received).await.expect("read");
        let (tag, submit) = component_ipc::take_frame(&mut received).unwrap().unwrap();
        assert_eq!(tag, TAG_SUBMIT);
        assert_eq!(submit, encode_usb_urb_submit(header, &[]).unwrap());
        let (tag, cancel) = component_ipc::take_frame(&mut received).unwrap().unwrap();
        assert_eq!(tag, TAG_CANCEL);
        assert_eq!(cancel, encode_usb_urb_cancel(generation, urb_id));
        assert!(received.is_empty(), "shutdown closes the stream");
    }

    #[tokio::test]
    async fn an_error_frame_or_a_closed_stream_ends_the_bridge_with_a_reason() {
        let (client, mut component) = connected(&wire(TAG_HELLO, &IDENTITY)).await;
        let mut client = client.expect("handshake");
        component
            .write_all(&wire(TAG_ERROR, b"tablet unplugged"))
            .await
            .expect("write");
        assert_eq!(
            client.next_completion().await.unwrap_err(),
            "test component error: tablet unplugged"
        );
        drop(component);
        assert_eq!(
            client.next_completion().await.unwrap_err(),
            "test component closed the connection"
        );
    }

    /// A component on the other end of a fresh stream: reads the Deck's
    /// first frame when `current`, then answers with `answer`.
    fn component(
        current: bool,
        answer: Vec<u8>,
    ) -> (
        DuplexStream,
        tokio::task::JoinHandle<Option<CaptureRequest>>,
    ) {
        let (mut component, deck) = duplex(64 * 1024);
        let task = tokio::spawn(async move {
            let mut asked = None;
            if current {
                let mut buffer = Vec::new();
                loop {
                    if let Some((tag, payload)) = component_ipc::take_frame(&mut buffer).unwrap() {
                        assert_eq!(tag, TAG_SELECT);
                        asked = component_ipc::decode_select(&payload);
                        break;
                    }
                    let mut chunk = [0_u8; 256];
                    let read = component.read(&mut chunk).await.unwrap();
                    buffer.extend_from_slice(&chunk[..read]);
                }
            }
            component.write_all(&answer).await.unwrap();
            // Hold the stream open until the Deck closes it.
            let mut rest = Vec::new();
            let _ = component.read_to_end(&mut rest).await;
            asked
        });
        (deck, task)
    }

    fn current_info(serial: Option<&str>, hold: bool) -> Vec<u8> {
        ComponentInfo {
            backend: "iousbhost".to_owned(),
            select: true,
            hold,
            serial: serial.map(str::to_owned),
            version: None,
        }
        .encode()
    }

    #[tokio::test]
    async fn a_current_component_is_asked_for_the_ticked_device_first() {
        let request = CaptureRequest::tablet(Some((0x056a, 0x0317)), Some("8HQ".to_owned()));
        let mut answer = wire(TAG_HELLO, &IDENTITY);
        answer.extend(wire(TAG_INFO, &current_info(Some("8HQ"), true)));
        let (deck, task) = component(true, answer);
        let client = ComponentClient::request(deck, PEER, &request)
            .await
            .expect("captured");
        assert_eq!(client.device().serial(), Some("8HQ"));
        assert!(client.can_hold());
        client.shutdown().await;
        assert_eq!(task.await.unwrap(), Some(request));
    }

    #[tokio::test]
    async fn a_device_that_is_not_the_one_asked_for_is_given_back() {
        let request = CaptureRequest::tablet(Some((0x056a, 0x0318)), None);
        let mut answer = wire(TAG_HELLO, &IDENTITY);
        answer.extend(wire(TAG_INFO, &current_info(None, false)));
        let (deck, _task) = component(true, answer);
        let refusal = ComponentClient::request(deck, PEER, &request)
            .await
            .unwrap_err();
        assert!(refusal.contains("not the device asked for"), "{refusal}");
    }

    #[tokio::test]
    async fn an_in_use_refusal_keeps_its_prefix() {
        let request = CaptureRequest::device(0x054c, 0x0ce6, None);
        let (deck, _task) = component(true, wire(TAG_ERROR, b"in use: another app"));
        let refusal = ComponentClient::request(deck, PEER, &request)
            .await
            .unwrap_err();
        assert_eq!(refusal, "in use: another app");
        assert_eq!(
            crate::session_devices::NotSent::from_capture_error(&refusal),
            crate::session_devices::NotSent::InUse
        );
    }

    #[tokio::test]
    async fn an_older_component_gets_a_tablet_the_old_way_and_never_another_device() {
        let legacy_answer = || {
            let mut answer = wire(TAG_HELLO, &IDENTITY);
            answer.extend(wire(TAG_INFO, b"backend=libusb"));
            answer
        };
        // The ticked tablet: asked twice, kept the second time.
        let opened = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = std::sync::Arc::clone(&opened);
        let ticked = CaptureRequest::tablet(Some((0x056a, 0x0317)), None);
        let client = open_component(
            || {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let (deck, _task) = component(false, legacy_answer());
                async move { Ok(deck) }
            },
            PEER,
            &ticked,
        )
        .await
        .expect("the ticked tablet");
        assert_eq!(client.device().product_id, 0x0317);
        assert_eq!(opened.load(std::sync::atomic::Ordering::SeqCst), 2);
        client.shutdown().await;
        // A tick that carries a serial number: the older component reports
        // none, which is unknown, not another tablet.
        let with_serial = CaptureRequest::tablet(Some((0x056a, 0x0317)), Some("8HQ".to_owned()));
        let client = open_component(
            || {
                let (deck, _task) = component(false, legacy_answer());
                async move { Ok(deck) }
            },
            PEER,
            &with_serial,
        )
        .await
        .expect("the ticked tablet, whose serial number the component cannot report");
        assert_eq!(client.device().product_id, 0x0317);
        client.shutdown().await;
        // Another tablet than the ticked one goes back.
        let other = CaptureRequest::tablet(Some((0x056a, 0x0318)), None);
        let refusal = open_component(
            || {
                let (deck, _task) = component(false, legacy_answer());
                async move { Ok(deck) }
            },
            PEER,
            &other,
        )
        .await
        .unwrap_err();
        assert!(refusal.contains("not the ticked tablet"), "{refusal}");
        // Another kind of device is never asked of it.
        let pad = CaptureRequest::device(0x054c, 0x0ce6, None);
        let refusal = open_component(
            || {
                let (deck, _task) = component(false, legacy_answer());
                async move { Ok(deck) }
            },
            PEER,
            &pad,
        )
        .await
        .unwrap_err();
        assert_eq!(refusal, crate::session_devices::CAPTURE_UNSUPPORTED);
    }

    #[tokio::test]
    async fn a_hold_discards_late_completions_until_the_component_answers() {
        let request = CaptureRequest::device(0x056a, 0x0317, None);
        let mut answer = wire(TAG_HELLO, &IDENTITY);
        answer.extend(wire(TAG_INFO, &current_info(None, true)));
        let (mut far, deck) = duplex(64 * 1024);
        let serve = tokio::spawn(async move {
            let mut buffer = Vec::new();
            let mut answered = false;
            loop {
                while let Some((tag, _)) = component_ipc::take_frame(&mut buffer).unwrap() {
                    match tag {
                        TAG_SELECT => far.write_all(&answer).await.unwrap(),
                        TAG_HOLD => {
                            let mut reply = wire(TAG_COMPLETE, b"late");
                            reply.extend(wire(TAG_HELD, &[]));
                            far.write_all(&reply).await.unwrap();
                            answered = true;
                        }
                        _ => {}
                    }
                }
                let mut chunk = [0_u8; 256];
                match far.read(&mut chunk).await {
                    Ok(0) | Err(_) => return answered,
                    Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                }
            }
        });
        let mut client: Box<dyn UsbTabletResponder> = Box::new(
            ComponentClient::request(deck, PEER, &request)
                .await
                .expect("captured"),
        );
        assert!(client.hold().await);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), client.next_completion())
                .await
                .is_err(),
            "the late completion was discarded"
        );
        client.shutdown().await;
        assert!(serve.await.unwrap());
        // A component that cannot hold is never asked.
        let mut older = wire(TAG_HELLO, &IDENTITY);
        older.extend(wire(TAG_INFO, &current_info(None, false)));
        let (deck, _task) = component(true, older);
        let mut client = ComponentClient::request(deck, PEER, &request)
            .await
            .expect("captured");
        assert!(!client.hold().await);
    }

    #[test]
    fn partial_frames_consume_nothing_and_coalesced_frames_come_one_at_a_time() {
        let whole = wire(TAG_COMPLETE, b"abcdefgh");
        for split in 0..whole.len() {
            let mut buffer = whole[..split].to_vec();
            assert!(take_frame(&mut buffer, PEER).unwrap().is_none());
            assert_eq!(
                buffer,
                whole[..split],
                "a partial frame must not be consumed"
            );
        }
        let mut buffer = wire(TAG_COMPLETE, b"one");
        buffer.extend(wire(TAG_ERROR, b"two"));
        let mut seen = Vec::new();
        while let Some(frame) = take_frame(&mut buffer, PEER).unwrap() {
            seen.push(frame);
        }
        assert_eq!(
            seen,
            vec![
                (TAG_COMPLETE, b"one".to_vec()),
                (TAG_ERROR, b"two".to_vec())
            ]
        );
        let mut empty = 0_u32.to_le_bytes().to_vec();
        assert_eq!(
            take_frame(&mut empty, PEER).unwrap_err(),
            "test component sent an empty frame"
        );
        let mut oversized = u32::try_from(MAX_FRAME_BYTES + 1)
            .unwrap()
            .to_le_bytes()
            .to_vec();
        assert!(take_frame(&mut oversized, PEER).is_err());
    }
}
