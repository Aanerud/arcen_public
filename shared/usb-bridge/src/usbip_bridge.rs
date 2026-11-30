// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The URB phase of one USB/IP connection, bridged to the Deck: what a TCP
//! USB/IP client (Windows' usbip-win2) sends becomes the Deck's URB submits
//! and cancels, and the Deck's completions become the client's replies.
//! Sans I/O: the adapter reads each 48-byte header off its socket, decodes it
//! with [`crate::decode_command`], reads [`UsbipUrbBridge::trailing_bytes`]
//! more, and hands both here; it writes every [`UsbipBridgeStep::ToHost`] to
//! the socket and every [`UsbipBridgeStep::ToDeck`] and
//! [`UsbipBridgeStep::CancelToDeck`] to the Deck.
//!
//! This bridge does not judge what reaches the host. Before the adapter
//! calls [`UsbipUrbBridge::completion`], every Deck answer passes the
//! device's [`crate::device_lifecycle::InputGate`] (fed with every submit and
//! cancel the bridge sends the Deck), which holds the device's input
//! reports until the host's nodes are proved (on Windows,
//! [`crate::windows_usbip::prove_nodes`]), and the
//! [`crate::BridgedDeviceGuard`], which checks every descriptor the Deck
//! serves against what was admitted. The device was admitted, with the
//! route's publish policy and [`crate::windows_usbip::check_before_attach`],
//! before the client was ever told to attach.
//!
//! Each URB is answered at most once ([`crate::HostUrbLedger`], the same
//! rules as the Linux Pier's helper): an answer for an URB the client never
//! sent, or one answered already, is an error that ends the device; the
//! late answers a cancelled URB is owed are absorbed and never reach the
//! client. Status values on the wire are Linux errno values
//! ([`crate::linux_urb_status`]), whatever the host.

use std::fmt::{Display, Formatter};
use std::num::NonZeroU32;

use crate::{
    EndpointAddress, HostCompletion, HostUrbLedger, LedgerError, SetupPacket, TransferKind,
    UnlinkAction, UrbId, UrbStatus, UsbipCommand, UsbipError, UsbipRefusedSubmit, UsbipServerState,
    encode_ret_unlink, linux_errno, linux_urb_status,
};

/// One URB the client submitted, for the Deck.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgedSubmit {
    /// The id the Deck's answer names.
    pub urb_id: UrbId,
    /// Endpoint address with the direction bit.
    pub endpoint: EndpointAddress,
    /// Control on endpoint 0, interrupt elsewhere.
    pub kind: TransferKind,
    /// The client's buffer length.
    pub declared_length: u32,
    /// The setup packet of a control transfer.
    pub setup: Option<SetupPacket>,
    /// The OUT payload.
    pub out: Vec<u8>,
}

/// What the adapter does next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsbipBridgeStep {
    /// Send the Deck this submit.
    ToDeck(BridgedSubmit),
    /// Tell the Deck the client cancelled this URB.
    CancelToDeck(UrbId),
    /// Write this PDU to the client.
    ToHost(Vec<u8>),
    /// The server refused this submit on its own (already answered in a
    /// [`Self::ToHost`]); for the adapter's log.
    Refused(UsbipRefusedSubmit),
    /// The client reset the port; answered in a [`Self::ToHost`].
    PortReset(u32),
}

/// Why the bridge ends the device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsbipBridgeError {
    /// The client broke the protocol.
    Protocol(UsbipError),
    /// More URBs in flight than the bound, or a reused id.
    Ledger(LedgerError),
    /// The Deck answered an URB the client never sent, or one answered
    /// already.
    UnknownCompletion(UrbId),
    /// The trailing bytes are not what the command announced.
    Trailing { expected: usize, actual: usize },
}

impl Display for UsbipBridgeError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Protocol(error) => write!(formatter, "USB/IP client: {error}"),
            Self::Ledger(error) => write!(formatter, "USB/IP bridge: {error}"),
            Self::UnknownCompletion(id) => write!(
                formatter,
                "the Deck answered transfer {}, which the host has not sent or was answered already",
                id.get()
            ),
            Self::Trailing { expected, actual } => write!(
                formatter,
                "USB/IP command announced {expected} trailing bytes, got {actual}"
            ),
        }
    }
}

impl std::error::Error for UsbipBridgeError {}

/// The URB phase of one imported device.
#[derive(Debug)]
pub struct UsbipUrbBridge {
    state: UsbipServerState,
    /// The client's sequence number of every URB the Deck holds.
    forwarded: HostUrbLedger<u32>,
    next_urb_id: NonZeroU32,
}

impl UsbipUrbBridge {
    /// The bridge for a connection whose op phase imported the device with
    /// this fresh `state` ([`crate::UsbipOpStep::Imported`]).
    #[must_use]
    pub fn new(state: UsbipServerState) -> Self {
        Self {
            state,
            forwarded: HostUrbLedger::default(),
            next_urb_id: NonZeroU32::MIN,
        }
    }

    /// Bytes that follow `command`'s header on the stream.
    #[must_use]
    pub const fn trailing_bytes(command: &UsbipCommand) -> usize {
        match command {
            UsbipCommand::Submit(submit) => submit.out_payload_len(),
            UsbipCommand::Refused(refused) => refused.trailing_bytes(),
            UsbipCommand::PortReset { .. } | UsbipCommand::Unlink { .. } => 0,
        }
    }

    /// URBs the Deck holds now.
    #[must_use]
    pub fn in_flight(&self) -> usize {
        self.forwarded.len()
    }

    /// Takes one command and the `trailing` bytes read after its header.
    ///
    /// # Errors
    ///
    /// [`UsbipBridgeError`]: the connection, and the device, end.
    pub fn command(
        &mut self,
        command: UsbipCommand,
        trailing: &[u8],
    ) -> Result<Vec<UsbipBridgeStep>, UsbipBridgeError> {
        let expected = Self::trailing_bytes(&command);
        if trailing.len() != expected {
            return Err(UsbipBridgeError::Trailing {
                expected,
                actual: trailing.len(),
            });
        }
        match command {
            UsbipCommand::Submit(submit) => {
                self.state
                    .submit(&submit)
                    .map_err(UsbipBridgeError::Protocol)?;
                let urb_id = UrbId::new(self.next_urb_id);
                self.next_urb_id = NonZeroU32::new(self.next_urb_id.get().wrapping_add(1))
                    .unwrap_or(NonZeroU32::MIN);
                self.forwarded
                    .submit(urb_id, submit.seqnum)
                    .map_err(UsbipBridgeError::Ledger)?;
                let kind = submit.transfer_kind();
                Ok(vec![UsbipBridgeStep::ToDeck(BridgedSubmit {
                    urb_id,
                    endpoint: EndpointAddress(submit.endpoint_address),
                    kind,
                    declared_length: u32::try_from(submit.length).map_err(|_| {
                        UsbipBridgeError::Protocol(UsbipError::TransferTooLarge(u32::MAX))
                    })?,
                    setup: (kind == TransferKind::Control).then_some(submit.setup),
                    out: trailing.to_vec(),
                })])
            }
            UsbipCommand::Refused(refused) => {
                let pdu = self
                    .state
                    .refuse(&refused, trailing)
                    .map_err(UsbipBridgeError::Protocol)?;
                Ok(vec![
                    UsbipBridgeStep::ToHost(pdu),
                    UsbipBridgeStep::Refused(refused),
                ])
            }
            UsbipCommand::PortReset { seqnum } => {
                let pdu = self
                    .state
                    .answer_port_reset(seqnum)
                    .map_err(UsbipBridgeError::Protocol)?;
                Ok(vec![
                    UsbipBridgeStep::ToHost(pdu),
                    UsbipBridgeStep::PortReset(seqnum),
                ])
            }
            UsbipCommand::Unlink { seqnum, target } => match self.state.unlink(target) {
                UnlinkAction::Cancel => {
                    let mut steps = Vec::with_capacity(2);
                    if let Some(urb_id) = self.forwarded.find(|held| *held == target) {
                        // The Deck's answer and its cancel may cross: both
                        // are owed and absorbed; the client hears only the
                        // unlink's answer.
                        self.forwarded.cancel(urb_id);
                        steps.push(UsbipBridgeStep::CancelToDeck(urb_id));
                    }
                    steps.push(UsbipBridgeStep::ToHost(
                        encode_ret_unlink(seqnum, -linux_errno::ECONNRESET).to_vec(),
                    ));
                    Ok(steps)
                }
                UnlinkAction::AlreadyDone => Ok(vec![UsbipBridgeStep::ToHost(
                    encode_ret_unlink(seqnum, 0).to_vec(),
                )]),
            },
        }
    }

    /// The Deck answered `urb_id`: the PDU for the client, or `None` when
    /// the client is owed nothing (it cancelled the URB).
    ///
    /// # Errors
    ///
    /// [`UsbipBridgeError::UnknownCompletion`] for an URB the client never
    /// sent or that was answered already.
    pub fn completion(
        &mut self,
        urb_id: UrbId,
        status: UrbStatus,
        out_actual: usize,
        data: &[u8],
    ) -> Result<Option<Vec<u8>>, UsbipBridgeError> {
        let seqnum = match self.forwarded.complete(urb_id) {
            Ok(HostCompletion::Live(seqnum)) => seqnum,
            Ok(HostCompletion::AfterCancel) => return Ok(None),
            Err(_) => return Err(UsbipBridgeError::UnknownCompletion(urb_id)),
        };
        match self
            .state
            .reply(seqnum, linux_urb_status(status), out_actual, data)
        {
            Ok(pdu) => Ok(pdu),
            // A reply longer than the client's buffer would make it drop the
            // connection: fail the URB instead.
            Err(_) => self
                .state
                .reply(seqnum, -linux_errno::EOVERFLOW, 0, &[])
                .map_err(UsbipBridgeError::Protocol),
        }
    }
}

#[cfg(test)]
#[path = "usbip_bridge_tests.rs"]
mod tests;
