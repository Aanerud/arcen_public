// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! One forwarded device in the session agent: its loopback endpoint, the
//! import exchange, the URB phase between usbip-win2 and the Deck, the proof
//! of the nodes Windows made of it, and its end.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;

use arcen_observability::usb_forward::{self, UsbForwardLog, UsbipNotes};
use arcen_protocol::messages::UsbHardDeviceMsg;
use arcen_usb_bridge::forward_trace::{ForwardRoute as TraceRoute, ForwardSide};
use arcen_usb_bridge::windows_usbip::{admit_peer, expected_collections, prove_nodes, NodeVerdict};
use arcen_usb_bridge::{
    decode_command, AttachmentGeneration, BridgedDeviceGuard, InterfaceReportDescriptor, UrbStatus,
    UsbipBridgeStep, UsbipBusId, UsbipCommand, UsbipDevlistPolicy, UsbipExportedDevice,
    UsbipOpEndpoint, UsbipOpStep, UsbipServerState, UsbipUrbBridge, USBIP_HEADER_BYTES,
    USBIP_OP_PHASE_TIMEOUT,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

use super::forwarding::BrokerClient;
use super::UsbipAction;

/// How long usbip-win2 has to connect and import after the attach.
const IMPORT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long Windows has to list the device and bind its drivers.
const PROOF_TIMEOUT: Duration = Duration::from_secs(15);
/// How often the nodes are read while the proof is pending.
const PROOF_POLL: Duration = Duration::from_millis(250);
/// How often a proved device's nodes are read again.
const RECHECK: Duration = Duration::from_secs(1);
/// The `busnum`/`devnum` the import names; usbip-win2 folds them into the
/// `devid` it echoes.
const BUSNUM: u16 = 1;
const DEVNUM: u16 = 2;

/// A device the agent may attach: its claims, admitted for this route.
#[derive(Debug, Clone)]
pub(crate) struct Authorized {
    pub device: UsbHardDeviceMsg,
    pub claims: Vec<InterfaceReportDescriptor>,
}

/// What a device did.
#[derive(Debug)]
pub(crate) enum DeviceEvent {
    /// A submit or cancel frame for the Deck.
    Frame(Vec<u8>),
    /// The proof of its nodes (passed, or refused with the reason).
    Verdict(Result<(), String>),
    /// It ended on its own side: usbip-win2 dropped it, or it broke a rule
    /// (`remember`: refuse it for the rest of the connection).
    Ended { reason: String, remember: bool },
}

enum DeviceInput {
    /// A Deck completion the gate let through.
    Completion(Vec<u8>),
    /// End it; `release` asks the service to detach it now (otherwise the
    /// service's lease does when the attachment ends).
    Stop {
        reason: String,
        release: bool,
        done: oneshot::Sender<()>,
    },
}

/// One attached device.
pub(crate) struct Device {
    pub handle: u16,
    pub device: UsbHardDeviceMsg,
    pub generation: AttachmentGeneration,
    pub gate: arcen_usb_bridge::device_lifecycle::InputGate,
    pub log: Arc<UsbForwardLog>,
    input: mpsc::Sender<DeviceInput>,
    pub(crate) events: mpsc::Receiver<DeviceEvent>,
}

impl std::fmt::Debug for Device {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Device")
            .field("handle", &self.handle)
            .field("generation", &self.generation.get())
            .finish_non_exhaustive()
    }
}

impl Device {
    /// Passes a Deck completion (already through the gate) to usbip-win2.
    pub(crate) async fn completion(&self, frame: Vec<u8>) {
        let _ = self.input.send(DeviceInput::Completion(frame)).await;
    }

    /// Ends the device. Its task asks the service to detach it and closes
    /// the endpoint on its own: the agent's loop carries that request, so it
    /// never waits here for it.
    pub(crate) async fn stop(self, reason: &str, release: bool) {
        let (done, _finished) = oneshot::channel();
        let _ = self
            .input
            .send(DeviceInput::Stop {
                reason: reason.to_owned(),
                release,
                done,
            })
            .await;
        self.log.detached(reason);
    }
}

fn notes() -> UsbipNotes {
    UsbipNotes::new(ForwardSide::Pier, TraceRoute::UsbipWin2)
}

/// Attaches `authorized` as `handle` with `generation`: the endpoint, the
/// service's attach, the import exchange with the System process alone.
///
/// # Errors
///
/// A loopback listener on a free port that no other socket may share
/// (`SO_EXCLUSIVEADDRUSE`), so the service's owner check names this
/// process alone.
fn exclusive_loopback_listener() -> std::io::Result<TcpListener> {
    let socket = tokio::net::TcpSocket::new_v4()?;
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows::Win32::Networking::WinSock::{
            setsockopt, SOCKET, SOL_SOCKET, SO_EXCLUSIVEADDRUSE,
        };
        let on: i32 = 1;
        // SAFETY: a live socket and a 4-byte option value.
        let status = unsafe {
            setsockopt(
                SOCKET(socket.as_raw_socket() as usize),
                SOL_SOCKET,
                SO_EXCLUSIVEADDRUSE,
                Some(&on.to_ne_bytes()),
            )
        };
        if status != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    socket.bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?;
    socket.listen(1)
}

/// The reason shown to the Deck; nothing stays attached.
pub(crate) async fn attach(
    authorized: Authorized,
    handle: u16,
    generation: AttachmentGeneration,
    broker: BrokerClient,
) -> Result<Device, String> {
    let identity = usb_forward::offered_identity(&authorized.device);
    let listener = exclusive_loopback_listener()
        .map_err(|error| format!("open the loopback endpoint: {error}"))?;
    let SocketAddr::V4(server) = listener
        .local_addr()
        .map_err(|error| format!("read the loopback endpoint: {error}"))?
    else {
        return Err("the loopback endpoint is not IPv4".to_owned());
    };
    let mut nonce = [0_u8; 8];
    getrandom::getrandom(&mut nonce).map_err(|error| format!("draw a bus ID: {error}"))?;
    let busid = UsbipBusId::from_nonce(u64::from_le_bytes(nonce));
    let exported = UsbipExportedDevice::from_claim(
        busid.clone(),
        BUSNUM,
        DEVNUM,
        authorized.device.speed,
        authorized.device.vendor_id,
        authorized.device.product_id,
        authorized.device.bcd_device,
        authorized.device.device_class,
        authorized.claims.len(),
    )
    .map_err(|error| error.to_string())?;
    let release = UsbipAction::Release {
        tcp_port: server.port(),
        busid: busid.to_string(),
    };
    let attach = {
        let broker = broker.clone();
        let action = UsbipAction::Attach {
            tcp_port: server.port(),
            busid: busid.to_string(),
        };
        tokio::spawn(async move { broker.call(action).await })
    };
    let imported = import(&listener, server, exported, identity).await;
    drop(listener);
    let port = attach
        .await
        .map_err(|error| format!("the attach task ended: {error}"))
        .and_then(|result| result)
        .and_then(|port| port.ok_or_else(|| "usbip-win2 named no hub port".to_owned()));
    let (stream, state, port) = match (imported, port) {
        (Ok((stream, state)), Ok(port)) => (stream, state, port),
        (imported, port) => {
            let _ = broker.call(release).await;
            let reason = imported.err().or(port.err()).unwrap_or_default();
            usb_forward::attach_failed(
                ForwardSide::Pier,
                TraceRoute::UsbipWin2,
                Some(identity),
                &reason,
            );
            return Err(reason);
        }
    };
    usb_forward::relay_line(&notes().imported(
        busid.as_str(),
        (u32::from(BUSNUM) << 16) | u32::from(DEVNUM),
    ));
    let log = Arc::new(
        UsbForwardLog::new(ForwardSide::Pier, TraceRoute::UsbipWin2, identity).with_handle(handle),
    );
    let kept: Vec<u8> = authorized
        .claims
        .iter()
        .map(|claim| claim.interface)
        .collect();
    log.attached(Some(generation), &kept, &[]);
    tracing::info!(
        target: crate::logging::INPUT,
        handle,
        port,
        tcp_port = server.port(),
        vendor_id = authorized.device.vendor_id,
        product_id = authorized.device.product_id,
        "forwarded device imported by usbip-win2; its input waits for the proof of its nodes"
    );
    #[cfg(windows)]
    {
        // How usbip-win2's hub ports map to device nodes, for the record.
        #[allow(
            clippy::disallowed_methods,
            reason = "awaited to completion; one bounded configuration-manager, IP-helper or WinVerifyTrust read"
        )]
        let layout = tokio::task::spawn_blocking(super::nodes::describe_controllers)
            .await
            .unwrap_or_default();
        tracing::info!(target: crate::logging::INPUT, port, layout = ?layout, "usbip-win2 hub devices after the import");
    }
    let (input, input_rx) = mpsc::channel(64);
    let (events_tx, events) = mpsc::channel(64);
    let serve = Serve {
        bridge: UsbipUrbBridge::new(state),
        guard: BridgedDeviceGuard::new(identity, authorized.claims.clone()),
        expected: expected_collections(&authorized.claims),
        generation,
        port,
        tcp_port: server.port(),
        busid: busid.to_string(),
        broker,
        log: Arc::clone(&log),
        notes: notes(),
        events: events_tx,
    };
    tokio::spawn(serve.run(stream, input_rx));
    Ok(Device {
        handle,
        device: authorized.device,
        generation,
        gate: arcen_usb_bridge::device_lifecycle::InputGate::new(),
        log,
        input,
        events,
    })
}

/// Waits for usbip-win2's connection and runs the import exchange; refuses
/// every other connection (another address, another process, a device list,
/// another bus ID) and waits on until [`IMPORT_TIMEOUT`].
async fn import(
    listener: &TcpListener,
    server: SocketAddrV4,
    exported: UsbipExportedDevice,
    identity: arcen_usb_bridge::UsbDeviceId,
) -> Result<(TcpStream, UsbipServerState), String> {
    let deadline = tokio::time::Instant::now() + IMPORT_TIMEOUT;
    loop {
        let (stream, peer) = tokio::time::timeout_at(deadline, listener.accept())
            .await
            .map_err(|_| "usbip-win2 did not connect to the endpoint in time".to_owned())?
            .map_err(|error| format!("accept on the loopback endpoint: {error}"))?;
        let (loopback, owner) = match peer {
            SocketAddr::V4(peer) => {
                #[allow(
                    clippy::disallowed_methods,
                    reason = "awaited to completion; one bounded configuration-manager, IP-helper or WinVerifyTrust read"
                )]
                let owner = tokio::task::spawn_blocking(move || super::peer::owner(peer, server))
                    .await
                    .ok()
                    .flatten();
                (peer.ip().is_loopback(), owner)
            }
            SocketAddr::V6(_) => (false, None),
        };
        if let Err(refusal) = admit_peer(loopback, owner) {
            usb_forward::refused(
                ForwardSide::Pier,
                Some(identity),
                &format!("the loopback endpoint refused {refusal}"),
            );
            continue;
        }
        match op_phase(stream, exported.clone()).await {
            Ok(Some(imported)) => return Ok(imported),
            Ok(None) => {}
            Err(error) => {
                usb_forward::refused(
                    ForwardSide::Pier,
                    Some(identity),
                    &format!("the import exchange failed: {error}"),
                );
            }
        }
    }
}

async fn op_phase(
    mut stream: TcpStream,
    exported: UsbipExportedDevice,
) -> Result<Option<(TcpStream, UsbipServerState)>, String> {
    let mut endpoint = UsbipOpEndpoint::new(exported, UsbipDevlistPolicy::Hidden);
    tokio::time::timeout(USBIP_OP_PHASE_TIMEOUT, async move {
        loop {
            let mut bytes = vec![0_u8; endpoint.wanted()];
            stream
                .read_exact(&mut bytes)
                .await
                .map_err(|error| format!("read: {error}"))?;
            match endpoint.feed(&bytes).map_err(|error| error.to_string())? {
                UsbipOpStep::Read => {}
                UsbipOpStep::Imported { reply, state } => {
                    stream
                        .write_all(&reply)
                        .await
                        .map_err(|error| format!("write: {error}"))?;
                    return Ok(Some((stream, state)));
                }
                UsbipOpStep::Close { reply, outcome } => {
                    if let Some(reply) = reply {
                        let _ = stream.write_all(&reply).await;
                    }
                    if let Some(line) = notes().op_closed(&outcome) {
                        usb_forward::relay_line(&line);
                    }
                    return Ok(None);
                }
            }
        }
    })
    .await
    .map_err(|_| "the import exchange took too long".to_owned())?
}

/// Reads whole commands off the socket for the serve loop.
async fn read_commands(
    mut read: tokio::net::tcp::OwnedReadHalf,
    commands: mpsc::Sender<Result<(UsbipCommand, Vec<u8>), String>>,
) {
    loop {
        let mut header = [0_u8; USBIP_HEADER_BYTES];
        if let Err(error) = read.read_exact(&mut header).await {
            let reason = if error.kind() == std::io::ErrorKind::UnexpectedEof {
                "usbip-win2 closed the connection".to_owned()
            } else {
                format!("the connection to usbip-win2 failed: {error}")
            };
            let _ = commands.send(Err(reason)).await;
            return;
        }
        let command = match decode_command(&header) {
            Ok(command) => command,
            Err(error) => {
                usb_forward::relay_line(&notes().error(&error));
                let _ = commands
                    .send(Err(format!("usbip-win2 broke the protocol: {error}")))
                    .await;
                return;
            }
        };
        let mut trailing = vec![0_u8; UsbipUrbBridge::trailing_bytes(&command)];
        if let Err(error) = read.read_exact(&mut trailing).await {
            let _ = commands
                .send(Err(format!("the connection to usbip-win2 failed: {error}")))
                .await;
            return;
        }
        if commands.send(Ok((command, trailing))).await.is_err() {
            return;
        }
    }
}

struct Serve {
    bridge: UsbipUrbBridge,
    guard: BridgedDeviceGuard,
    expected: usize,
    generation: AttachmentGeneration,
    port: u16,
    tcp_port: u16,
    busid: String,
    broker: BrokerClient,
    log: Arc<UsbForwardLog>,
    notes: UsbipNotes,
    events: mpsc::Sender<DeviceEvent>,
}

/// Why the serve loop ended.
enum Exit {
    /// Stopped by the agent.
    Stopped(bool, oneshot::Sender<()>),
    /// Ended on its own side.
    Ended { reason: String, remember: bool },
}

impl Serve {
    async fn run(mut self, stream: TcpStream, mut input: mpsc::Receiver<DeviceInput>) {
        let (read, mut write) = stream.into_split();
        let (commands_tx, mut commands) = mpsc::channel(64);
        let reader = tokio::spawn(read_commands(read, commands_tx));
        let deadline = tokio::time::Instant::now() + PROOF_TIMEOUT;
        let mut proved = false;
        let mut verdict_sent = false;
        let mut poll = tokio::time::interval(PROOF_POLL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_look = tokio::time::Instant::now();
        let exit = loop {
            tokio::select! {
                            command = commands.recv() => match command {
                                Some(Ok((command, trailing))) => {
                                    if let Err(exit) = self.command(command, &trailing, &mut write).await {
                                        break exit;
                                    }
                                }
                                // The driver redials a dropped endpoint by itself: the
                                // release below stops it at once.
                                Some(Err(reason)) => break Exit::Ended { reason, remember: false },
                                None => {
                                    break Exit::Ended {
                                        reason: "the connection to usbip-win2 ended".to_owned(),
                                        remember: false,
                                    };
                                }
                            },
                            received = input.recv() => match received {
                                Some(DeviceInput::Completion(frame)) => {
                                    if let Err(exit) = self.completion(&frame, &mut write).await {
                                        break exit;
                                    }
                                }
                                Some(DeviceInput::Stop { reason, release, done }) => {
                                    tracing::info!(target: crate::logging::INPUT, port = self.port, %reason, "forwarded device stopping");
                                    break Exit::Stopped(release, done);
                                }
                                None => break Exit::Ended { reason: "the attachment ended".to_owned(), remember: false },
                            },
                            _ = poll.tick() => {
                                let now = tokio::time::Instant::now();
                                if proved && now.duration_since(last_look) < RECHECK {
                                    continue;
                                }
                                last_look = now;
                                let port = self.port;
            #[allow(
                clippy::disallowed_methods,
                reason = "awaited to completion; one bounded configuration-manager, IP-helper or WinVerifyTrust read"
            )]
                                let nodes = tokio::task::spawn_blocking(move || super::nodes::collect(port))
                                    .await
                                    .unwrap_or_else(|error| Err(error.to_string()));
                                let verdict = match nodes {
                                    Ok(nodes) => prove_nodes(&nodes, self.expected),
                                    Err(error) => NodeVerdict::Refused(
                                        arcen_usb_bridge::windows_usbip::unreadable_nodes(&error),
                                    ),
                                };
                                match verdict {
                                    NodeVerdict::Proved if !proved => {
                                        proved = true;
                                        verdict_sent = true;
                                        let _ = self.events.send(DeviceEvent::Verdict(Ok(()))).await;
                                    }
                                    NodeVerdict::Refused(reason) => {
                                        let _ = self.events.send(DeviceEvent::Verdict(Err(reason))).await;
                                        verdict_sent = true;
                                        // The agent stops it; keep serving until then.
                                    }
                                    NodeVerdict::Pending(reason) if !proved && !verdict_sent && now >= deadline => {
                                        verdict_sent = true;
                                        let _ = self
                                            .events
                                            .send(DeviceEvent::Verdict(Err(format!(
                                                "Windows did not finish setting the device up in time ({reason})"
                                            ))))
                                            .await;
                                    }
                                    _ => {}
                                }
                            }
                        }
        };
        reader.abort();
        match exit {
            Exit::Stopped(release, done) => {
                if release {
                    self.release().await;
                }
                drop(write);
                if let Some(line) = self.notes.summary() {
                    usb_forward::relay_line(&line);
                }
                let _ = done.send(());
            }
            Exit::Ended { reason, remember } => {
                self.release().await;
                drop(write);
                self.log.failed(&reason);
                let _ = self
                    .events
                    .send(DeviceEvent::Ended { reason, remember })
                    .await;
            }
        }
    }

    async fn release(&self) {
        let action = UsbipAction::Release {
            tcp_port: self.tcp_port,
            busid: self.busid.clone(),
        };
        if let Err(error) = self.broker.call(action).await {
            tracing::warn!(target: crate::logging::INPUT, port = self.port, %error, "usbip-win2 release failed; the service releases it when the attachment ends");
        }
    }

    async fn command(
        &mut self,
        command: UsbipCommand,
        trailing: &[u8],
        write: &mut tokio::net::tcp::OwnedWriteHalf,
    ) -> Result<(), Exit> {
        let steps = self
            .bridge
            .command(command, trailing)
            .map_err(|error| Exit::Ended {
                reason: format!("usbip-win2 broke the protocol: {error}"),
                remember: false,
            })?;
        for step in steps {
            match step {
                UsbipBridgeStep::ToDeck(submit) => {
                    self.guard
                        .observe_submit(submit.urb_id, submit.setup)
                        .map_err(|violation| Exit::Ended {
                            reason: violation.to_string(),
                            remember: true,
                        })?;
                    let frame = arcen_protocol::encode_usb_urb_submit(
                        arcen_protocol::UsbUrbSubmitHeader {
                            generation: self.generation,
                            urb_id: submit.urb_id,
                            endpoint: submit.endpoint,
                            transfer_kind: submit.kind,
                            timeout_ms: 1_000,
                            declared_length: submit.declared_length,
                            setup: submit.setup,
                        },
                        &submit.out,
                    )
                    .map_err(|error| Exit::Ended {
                        reason: format!("encode a submit: {error:?}"),
                        remember: false,
                    })?;
                    self.log.frame(&frame);
                    let _ = self.events.send(DeviceEvent::Frame(frame)).await;
                }
                UsbipBridgeStep::CancelToDeck(urb_id) => {
                    self.guard.observe_cancel(urb_id);
                    let frame = arcen_protocol::encode_usb_urb_cancel(self.generation, urb_id);
                    self.log.frame(&frame);
                    let _ = self.events.send(DeviceEvent::Frame(frame.to_vec())).await;
                }
                UsbipBridgeStep::ToHost(pdu) => write_pdu(write, &pdu).await?,
                UsbipBridgeStep::Refused(refused) => {
                    if let Some(line) = self.notes.submit_refused(&refused) {
                        usb_forward::relay_line(&line);
                    }
                }
                UsbipBridgeStep::PortReset(seqnum) => {
                    usb_forward::relay_line(&self.notes.port_reset(seqnum));
                }
            }
        }
        Ok(())
    }

    /// A Deck completion the gate let through: the guard checks what it
    /// carries, then the bridge answers usbip-win2.
    async fn completion(
        &mut self,
        frame: &[u8],
        write: &mut tokio::net::tcp::OwnedWriteHalf,
    ) -> Result<(), Exit> {
        let (header, payload) =
            arcen_protocol::decode_usb_urb_complete(frame).map_err(|_| Exit::Ended {
                reason: "a completion from the Deck does not decode".to_owned(),
                remember: true,
            })?;
        self.log.frame(frame);
        if let Err(violation) =
            self.guard
                .check_completion(header.urb_id, header.status == UrbStatus::Success, payload)
        {
            self.log.guard_violation(&violation.to_string());
            return Err(Exit::Ended {
                reason: format!(
                    "a descriptor it served contradicts what was admitted: {violation}"
                ),
                remember: true,
            });
        }
        let out_actual = usize::try_from(header.actual_length).unwrap_or(usize::MAX);
        match self
            .bridge
            .completion(header.urb_id, header.status, out_actual, payload)
        {
            Ok(Some(pdu)) => write_pdu(write, &pdu).await,
            Ok(None) => Ok(()),
            Err(error) => Err(Exit::Ended {
                reason: error.to_string(),
                remember: true,
            }),
        }
    }
}

async fn write_pdu(write: &mut tokio::net::tcp::OwnedWriteHalf, pdu: &[u8]) -> Result<(), Exit> {
    write.write_all(pdu).await.map_err(|error| Exit::Ended {
        reason: format!("the connection to usbip-win2 failed: {error}"),
        remember: false,
    })
}
