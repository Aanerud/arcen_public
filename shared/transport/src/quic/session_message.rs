// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! A Pier's session socket: the control lane of a QUIC connection
//! ([`SessionLaneSocket`]) as a `Stream` and `Sink` of session messages in
//! tungstenite's framing, which a Pier's session code (sign-in, hello,
//! attachment) is written against (ADR 0014). There is no WebSocket
//! network connection; only the message type is tungstenite's.
//!
//! One adapter for every Pier, so how a control lane ended is read back the
//! same way everywhere ([`message_error_lane_end`]): only a departure lets a
//! sign-in wait end as the client leaving (#503, #632).

use std::pin::Pin;
use std::task::{Context, Poll};

use arcen_protocol::lanes::{PeerTransportMismatch, SessionClose, SessionRecord};
use bytes::Bytes;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::{Error as WebSocketError, Message};

use super::{
    ControlLaneEnd, LaneConnection, LaneExit, LaneSendError, LaneSender, SessionLaneSocket,
    control_exit_detail, control_lane_end, session_record_bytes,
};
use crate::lanes::ConnectionEnd;

/// Converts a session message to its lane record. `None` for raw frames,
/// which the session protocol never sends.
#[must_use]
pub fn message_to_record(message: Message) -> Option<SessionRecord> {
    Some(match message {
        Message::Text(text) => SessionRecord::Text(text),
        Message::Binary(bytes) => SessionRecord::Binary(bytes),
        Message::Ping(bytes) => SessionRecord::Ping(bytes),
        Message::Pong(bytes) => SessionRecord::Pong(bytes),
        Message::Close(frame) => SessionRecord::Close(frame.map(|frame| SessionClose {
            code: u16::from(frame.code),
            reason: frame.reason.into_owned(),
        })),
        Message::Frame(_) => return None,
    })
}

/// Converts a received lane record to the session message it carries.
#[must_use]
pub fn record_to_message(record: SessionRecord) -> Message {
    match record {
        SessionRecord::Text(text) => Message::Text(text),
        SessionRecord::Binary(bytes) => Message::Binary(bytes),
        SessionRecord::Ping(bytes) => Message::Ping(bytes),
        SessionRecord::Pong(bytes) => Message::Pong(bytes),
        SessionRecord::Close(close) => Message::Close(close.map(|close| CloseFrame {
            code: CloseCode::from(close.code),
            reason: close.reason.into(),
        })),
    }
}

/// Encodes a session message as one lane record. `None` for a raw frame.
#[must_use]
pub fn message_bytes(message: Message) -> Option<Bytes> {
    message_to_record(message).map(|record| session_record_bytes(&record))
}

/// What a Pier does when the peer closed the connection because it speaks
/// another transport layout: log it under the Pier's own target. Called
/// once, when the stream yields that end.
pub type TransportMismatchReport = fn(&PeerTransportMismatch);

/// The control lane as a `Stream` of received session messages and a
/// `Sink` of messages to send. A failed lane is reported as an I/O error
/// whose kind and payload say how it ended ([`message_error_lane_end`]).
/// Dropping it closes the session as [`SessionLaneSocket`] does.
pub struct SessionMessageSocket {
    socket: SessionLaneSocket,
    on_mismatch: TransportMismatchReport,
}

impl std::fmt::Debug for SessionMessageSocket {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("SessionMessageSocket")
            .field(&self.socket)
            .finish()
    }
}

impl SessionMessageSocket {
    /// Wraps a session's control lane; `on_mismatch` reports a peer that
    /// speaks another transport layout.
    #[must_use]
    pub const fn new(socket: SessionLaneSocket, on_mismatch: TransportMismatchReport) -> Self {
        Self {
            socket,
            on_mismatch,
        }
    }

    /// The connection's lanes, for the attachment's workers.
    #[must_use]
    pub const fn lanes(&self) -> &LaneConnection {
        self.socket.lanes()
    }

    /// A clone of the control lane's sender, for writers that encode their
    /// own records.
    #[must_use]
    pub fn control_sender(&self) -> LaneSender {
        self.socket.control_sender()
    }

    /// A clone of the live QUIC connection, for transport path sampling.
    #[must_use]
    pub fn path_signal_connection(&self) -> quinn::Connection {
        self.socket.lanes().connection().clone()
    }

    /// The transport capability this socket carries.
    #[must_use]
    pub const fn transport_capability(&self) -> &'static str {
        arcen_protocol::CAPABILITY_TRANSPORT_QUIC
    }
}

/// The stream's error for a control lane that ended with `exit`: how it
/// ended ([`message_error_lane_end`] reads it back), and the detail a Pier
/// logs (the transport-layout mismatch, reported through `on_mismatch`, or
/// the exit itself).
#[must_use]
pub fn lane_exit_message_error(
    exit: &LaneExit,
    on_mismatch: TransportMismatchReport,
) -> WebSocketError {
    lane_exit_message_error_with_cause(exit, None, on_mismatch)
}

/// [`lane_exit_message_error`] for a socket that observed how its QUIC
/// connection ended.
fn lane_exit_message_error_with_cause(
    exit: &LaneExit,
    cause: Option<ConnectionEnd>,
    on_mismatch: TransportMismatchReport,
) -> WebSocketError {
    if let LaneExit::ConnectionLost {
        mismatch: Some(mismatch),
    } = exit
    {
        on_mismatch(mismatch);
    }
    let detail = control_exit_detail(exit, cause);
    WebSocketError::Io(std::io::Error::new(
        std::io::ErrorKind::ConnectionAborted,
        ControlLaneEnded {
            end: control_lane_end(exit),
            detail,
        },
    ))
}

/// The I/O error's payload: what [`message_error_lane_end`] reads back.
#[derive(Debug)]
struct ControlLaneEnded {
    end: ControlLaneEnd,
    detail: String,
}

impl std::fmt::Display for ControlLaneEnded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.detail)
    }
}

impl std::error::Error for ControlLaneEnded {}

fn lane_send_error(error: &LaneSendError) -> WebSocketError {
    WebSocketError::Io(std::io::Error::new(
        std::io::ErrorKind::BrokenPipe,
        format!("control lane: {error}"),
    ))
}

/// How the control lane ended, when `error` came from a
/// [`SessionMessageSocket`]'s stream ([`control_lane_end`]); `None` for any
/// other error, a failed send included.
#[must_use]
pub fn message_error_lane_end(error: &WebSocketError) -> Option<ControlLaneEnd> {
    let WebSocketError::Io(error) = error else {
        return None;
    };
    error
        .get_ref()?
        .downcast_ref::<ControlLaneEnded>()
        .map(|ended| ended.end)
}

impl futures_sink::Sink<Message> for SessionMessageSocket {
    type Error = WebSocketError;

    fn poll_ready(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.get_mut().socket)
            .poll_ready(context)
            .map_err(|error| lane_send_error(&error))
    }

    fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
        match message_to_record(item) {
            Some(record) => Pin::new(&mut self.get_mut().socket)
                .start_send(record)
                .map_err(|error| lane_send_error(&error)),
            None => Ok(()),
        }
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.get_mut().socket)
            .poll_flush(context)
            .map_err(|error| lane_send_error(&error))
    }

    fn poll_close(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.get_mut().socket)
            .poll_close(context)
            .map_err(|error| lane_send_error(&error))
    }
}

impl futures_core::Stream for SessionMessageSocket {
    type Item = Result<Message, WebSocketError>;

    fn poll_next(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let on_mismatch = this.on_mismatch;
        let item = Pin::new(&mut this.socket).poll_next(context);
        item.map(|item| {
            item.map(|result| {
                result.map(record_to_message).map_err(|exit| {
                    let cause = this.socket.lanes().close_cause();
                    lane_exit_message_error_with_cause(&exit, cause, on_mismatch)
                })
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lanes::{LaneFailure, LaneRecoveryAction};
    use arcen_protocol::lanes::LaneStreamCode;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn every_session_message_survives_the_lane_record() {
        let close = Message::Close(Some(CloseFrame {
            code: CloseCode::Policy,
            reason: "bye".into(),
        }));
        for message in [
            Message::Text("hello".into()),
            Message::Binary(vec![1, 2, 3]),
            Message::Ping(vec![4]),
            Message::Pong(vec![5]),
            Message::Close(None),
            close,
        ] {
            let record = message_to_record(message.clone()).expect("a session message");
            assert_eq!(record_to_message(record), message);
            assert!(message_bytes(message).is_some());
        }
        let raw =
            Message::Frame(tokio_tungstenite::tungstenite::protocol::frame::Frame::ping(vec![]));
        assert_eq!(message_to_record(raw.clone()), None);
        assert_eq!(message_bytes(raw), None);
    }

    static MISMATCHES: AtomicUsize = AtomicUsize::new(0);

    fn count_mismatch(_: &PeerTransportMismatch) {
        MISMATCHES.fetch_add(1, Ordering::SeqCst);
    }

    #[test]
    fn how_a_control_lane_ended_is_read_back_from_its_error() {
        let mismatch = PeerTransportMismatch::LaneVersion { received: 2 };
        for (exit, end) in [
            (
                LaneExit::ConnectionLost { mismatch: None },
                ControlLaneEnd::ConnectionLost,
            ),
            (
                LaneExit::ConnectionLost {
                    mismatch: Some(mismatch),
                },
                ControlLaneEnd::Malformed,
            ),
            (
                LaneExit::Failed {
                    failure: LaneFailure::MalformedFrame,
                    action: LaneRecoveryAction::Superseded,
                },
                ControlLaneEnd::Malformed,
            ),
            (
                LaneExit::Cancelled(LaneStreamCode::Superseded),
                ControlLaneEnd::Failed,
            ),
        ] {
            let error = lane_exit_message_error(&exit, count_mismatch);
            assert_eq!(message_error_lane_end(&error), Some(end), "{exit:?}");
        }
        // Only the transport-layout mismatch is reported, once, and it is
        // the error's detail.
        assert_eq!(MISMATCHES.load(Ordering::SeqCst), 1);
        let error = lane_exit_message_error(
            &LaneExit::ConnectionLost {
                mismatch: Some(mismatch),
            },
            |_| {},
        );
        assert!(error.to_string().contains(&mismatch.message()));
        // A lost connection with an observed cause names it, still a departure.
        let error = lane_exit_message_error_with_cause(
            &LaneExit::ConnectionLost { mismatch: None },
            Some(ConnectionEnd::IdleTimeout),
            count_mismatch,
        );
        assert!(error.to_string().ends_with("idle_timeout"));
        assert_eq!(
            message_error_lane_end(&error),
            Some(ControlLaneEnd::ConnectionLost)
        );
        let failed = lane_exit_message_error_with_cause(
            &LaneExit::Finished,
            Some(ConnectionEnd::IdleTimeout),
            count_mismatch,
        );
        assert!(failed.to_string().contains("Finished"));
        // A failed send, or any other error, is not a lane end.
        let full = lane_send_error(&LaneSendError::Full(Bytes::new()));
        assert_eq!(message_error_lane_end(&full), None);
        assert_eq!(
            message_error_lane_end(&WebSocketError::ConnectionClosed),
            None
        );
    }
}
