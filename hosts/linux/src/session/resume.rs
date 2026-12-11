// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The Linux Pier's side of direct-session resume: the QUIC session socket
//! a resumed Deck arrives on, and the Pier's owner mailbox on the shared
//! one-slot authority (`arcen_session::resume_registry`, #625).

use arcen_protocol::lanes::PeerTransportMismatch;
pub(crate) use arcen_session::resume_registry::{
    decode_holder_nonce, disclaimer_binding, initial_resume_opt_in, Registration, ResumeBindings,
    ResumeRegistryError, TopologyBinding,
};
#[cfg(test)]
pub(crate) use arcen_session::resume_registry::{no_disclaimer_binding, TAKEN_OVER_REASON};
use arcen_session::resume_registry::{HandoffRoute, OwnerRoute};
pub(crate) use arcen_transport::quic::{message_bytes, record_to_message};
use tokio::sync::mpsc;

/// The session socket a Deck arrives on: the control lane of its QUIC
/// connection, as the session code's message stream (shared
/// `arcen_transport::quic::SessionMessageSocket`, ADR 0014).
pub(crate) type DirectSessionSocket = arcen_transport::quic::SessionMessageSocket;

/// Wraps a session's control lane; a Deck on another transport layout is
/// logged under this Pier's network target.
pub(crate) fn direct_session_socket(
    socket: arcen_transport::quic::SessionLaneSocket,
) -> DirectSessionSocket {
    DirectSessionSocket::new(socket, report_transport_mismatch)
}

fn report_transport_mismatch(mismatch: &PeerTransportMismatch) {
    tracing::warn!(
        target: crate::logging::target::NET,
        reason = %mismatch,
        "Deck speaks another transport layout"
    );
}

/// The session stream's error for a control lane that ended with `exit`.
#[cfg(test)]
pub(crate) fn lane_exit_error(
    exit: &arcen_transport::quic::LaneExit,
) -> tokio_tungstenite::tungstenite::Error {
    arcen_transport::quic::lane_exit_message_error(exit, report_transport_mismatch)
}

/// The resume authority of this Pier process: the shared registry, reaching
/// the session's owner through its mailbox.
pub(crate) type ResumeRegistry = arcen_session::resume_registry::ResumeRegistry<OwnerMailbox>;
/// A reserved resume ([`ResumeRegistry::prepare_resume`]).
pub(crate) type ResumePermit = arcen_session::resume_registry::ResumePermit<OwnerMailbox>;
/// A refused resume and, when it revoked the grant, the owner to tell.
pub(crate) type ResumeRejection = arcen_session::resume_registry::ResumeRejection<OwnerMailbox>;

/// The owner of the registered session: its attachment task's mailbox.
#[derive(Debug, Clone)]
pub(crate) struct OwnerMailbox(mpsc::UnboundedSender<OwnerCommand>);

impl OwnerMailbox {
    pub(crate) const fn new(sender: mpsc::UnboundedSender<OwnerCommand>) -> Self {
        Self(sender)
    }
}

impl OwnerRoute for OwnerMailbox {
    fn terminal(&self) {
        let _ = self.0.send(OwnerCommand::Terminal);
    }

    fn host_stopping(&self) {
        let _ = self.0.send(OwnerCommand::PierShutdown);
    }
}

impl HandoffRoute<DirectSessionSocket> for OwnerMailbox {
    fn send_resume(&self, handoff: Box<ResumeHandoff>) -> Result<(), Box<ResumeHandoff>> {
        self.0.send(OwnerCommand::Resume(handoff)).map_err(|error| {
            let OwnerCommand::Resume(handoff) = error.0 else {
                unreachable!("resume handoff returned a different owner command")
            };
            handoff
        })
    }
}

/// A resume handed to the session's owner (shared
/// `arcen_session::resume_registry::ResumeHandoff`).
pub(crate) type ResumeHandoff = arcen_session::resume_registry::ResumeHandoff<DirectSessionSocket>;

#[derive(Debug)]
pub(crate) enum OwnerCommand {
    Resume(Box<ResumeHandoff>),
    /// A fresh sign-in that passed full authentication asks the detached
    /// owner to hand its desktop over (`arcen_session::direct_reconnect::
    /// fresh_sign_in` decides); the owner answers on `reply`.
    TakeOver {
        /// Canonical account name of the authenticated sign-in.
        claimant: String,
        /// Its uid.
        claimant_uid: u32,
        reply: tokio::sync::oneshot::Sender<TakeoverOutcome>,
    },
    Terminal,
    PierShutdown,
}

/// The detached owner's answer to [`OwnerCommand::TakeOver`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TakeoverOutcome {
    /// The desktop was handed over: the session slot is free, the resume
    /// grant invalidated, the desktop kept for the claimant.
    HandedOver,
    /// Another user's session: untouched.
    Refused,
}

/// What only the Linux Pier does with the shared registry: ask a detached
/// owner to hand its desktop to a fresh sign-in of its own user. A resumed
/// socket reaches the owner through the shared `hand_off`.
pub(crate) trait LinuxResumeRegistry {
    /// Asks a detached session's owner to hand its desktop over to a fresh
    /// sign-in of `claimant`. `None` unless the session is detached (an
    /// attached or resuming session is never taken over this way).
    fn request_takeover(
        &self,
        claimant: &str,
        claimant_uid: u32,
    ) -> Option<tokio::sync::oneshot::Receiver<TakeoverOutcome>>;
}

impl LinuxResumeRegistry for ResumeRegistry {
    fn request_takeover(
        &self,
        claimant: &str,
        claimant_uid: u32,
    ) -> Option<tokio::sync::oneshot::Receiver<TakeoverOutcome>> {
        self.with_detached_owner(|owner| {
            let (reply, answer) = tokio::sync::oneshot::channel();
            owner
                .0
                .send(OwnerCommand::TakeOver {
                    claimant: claimant.to_owned(),
                    claimant_uid,
                    reply,
                })
                .ok()
                .map(|()| answer)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bindings(response: &arcen_protocol::messages::AuthResponse) -> ResumeBindings {
        let (disclaimer_digest, disclaimer_version) = no_disclaimer_binding().unwrap();
        ResumeBindings {
            host_identity: arcen_identity::HostIdentity::new("spki-sha256:linux").unwrap(),
            active_session_id: arcen_identity::ActiveHostSessionId::new("linux-logind:c7").unwrap(),
            native_principal: arcen_identity::NativePrincipal::Linux {
                uid: 1001,
                logind_session_id: arcen_identity::LogindSessionId::new("c7").unwrap(),
            },
            holder_nonce: arcen_identity::DeckHolderNonce::new([3; 32]),
            disclaimer_digest,
            disclaimer_version,
            topology: TopologyBinding::from_response(response).unwrap(),
        }
    }

    /// The owner of a registered, attached session and its mailbox.
    fn registered() -> (
        std::sync::Arc<ResumeRegistry>,
        ResumeBindings,
        Registration,
        arcen_protocol::messages::AuthResponse,
        mpsc::UnboundedReceiver<OwnerCommand>,
    ) {
        let registry = ResumeRegistry::new().unwrap();
        let mut response = arcen_protocol::messages::AuthResponse::resume("03".repeat(32), "x");
        let expected = bindings(&response);
        let (owner, commands) = mpsc::unbounded_channel();
        let issued = registry
            .issue_initial(
                expected.clone(),
                arcen_session::direct_reconnect::ReconnectPolicy::new(60).unwrap(),
                OwnerMailbox::new(owner),
                &arcen_telemetry::CorrelationId::from_uuid_v4_bytes([1; 16]),
            )
            .unwrap();
        response.resume_grant = Some(issued.grant.expose_for_transport().to_string());
        (registry, expected, issued.registration, response, commands)
    }

    /// The registry's notices reach the owner's mailbox as its commands.
    #[test]
    fn registry_notices_reach_the_owner_mailbox() {
        let (registry, expected, registration, response, mut commands) = registered();
        registry.mark_detached(&registration).unwrap();
        let _successor = registry
            .prepare_resume(
                &response,
                &expected.host_identity,
                &arcen_telemetry::CorrelationId::from_uuid_v4_bytes([2; 16]),
            )
            .unwrap();
        registry.mark_detached(&registration).unwrap();
        let replay = registry
            .prepare_resume(
                &response,
                &expected.host_identity,
                &arcen_telemetry::CorrelationId::from_uuid_v4_bytes([3; 16]),
            )
            .unwrap_err();
        replay.notify_terminal_owner();
        assert!(matches!(commands.try_recv(), Ok(OwnerCommand::Terminal)));

        let (registry, _, _, _, mut commands) = registered();
        registry.shutdown().unwrap();
        assert!(matches!(
            commands.try_recv(),
            Ok(OwnerCommand::PierShutdown)
        ));
    }

    /// The Linux fresh sign-in route (#625 difference 1): only a detached
    /// entry asks its owner to hand the desktop over, naming the signed-in
    /// account and uid, and the owner's task replies. Asking changes
    /// nothing in the registry; an attached, resuming or ownerless entry is
    /// never asked.
    #[test]
    fn takeover_request_reaches_only_a_detached_owner() {
        let empty = ResumeRegistry::new().unwrap();
        assert!(empty.request_takeover("alice", 1_001).is_none());

        let (registry, expected, registration, response, mut commands) = registered();
        let active_session_id = registration.clone();
        assert!(registry.request_takeover("alice", 1_001).is_none());
        assert!(!registry.resuming());

        registry.mark_detached(&active_session_id).unwrap();
        let answer = registry
            .request_takeover("alice", 1_001)
            .expect("a detached owner is asked");
        match commands.try_recv() {
            Ok(OwnerCommand::TakeOver {
                claimant,
                claimant_uid,
                reply,
            }) => {
                assert_eq!((claimant.as_str(), claimant_uid), ("alice", 1_001));
                reply.send(TakeoverOutcome::Refused).unwrap();
            }
            other => panic!("expected a takeover request, got {other:?}"),
        }
        assert_eq!(answer.blocking_recv().unwrap(), TakeoverOutcome::Refused);
        assert!(registry.resume_handshake_available().unwrap());

        // A resume being validated is protected from the takeover and
        // from the incumbent probe.
        let _permit = registry
            .prepare_resume(
                &response,
                &expected.host_identity,
                &arcen_telemetry::CorrelationId::from_uuid_v4_bytes([2; 16]),
            )
            .unwrap();
        assert!(registry.resuming());
        assert!(registry.request_takeover("alice", 1_001).is_none());

        let (registry, _, registration, _, commands) = registered();
        registry.mark_detached(&registration).unwrap();
        drop(commands);
        assert!(registry.request_takeover("alice", 1_001).is_none());
    }
}
