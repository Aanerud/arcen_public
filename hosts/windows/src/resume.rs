// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The Windows Pier's side of direct-session resume: the QUIC session socket
//! a resumed Deck arrives on, and the broker's owner mailbox on the shared
//! one-slot authority (`arcen_session::resume_registry`, #625).

use arcen_identity::NativePrincipal;
use arcen_protocol::lanes::PeerTransportMismatch;
use arcen_session::direct_reconnect::{
    decide_fresh_authenticated_reconnect, FreshAuthenticatedReconnectDecision,
};
#[cfg(test)]
pub(crate) use arcen_session::resume_registry::no_disclaimer_binding;
pub(crate) use arcen_session::resume_registry::{
    decode_holder_nonce, disclaimer_binding, initial_resume_opt_in, Registration, ResumeBindings,
    ResumeRegistryError, TopologyBinding,
};
use arcen_session::resume_registry::{DetachedSnapshot, HandoffRoute, OwnerRoute, RetiredHolder};
pub(crate) use arcen_transport::quic::{message_to_record, record_to_message};
use tokio::sync::mpsc;

/// The session socket a Deck arrives on: the control lane of its QUIC
/// connection, as the session code's message stream (shared
/// `arcen_transport::quic::SessionMessageSocket`, ADR 0014). How its lane
/// ended is read back with the shared `message_error_lane_end`, so the
/// sign-in read tells a departure from a broken lane as every Pier does
/// (#632 B3).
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
        target: crate::logging::NET,
        reason = %mismatch,
        "Deck speaks another transport layout"
    );
}

/// The resume authority of this Pier process: the shared registry, reaching
/// the held session's broker task through its mailbox.
pub(crate) type ResumeRegistry = arcen_session::resume_registry::ResumeRegistry<OwnerMailbox>;
/// A reserved resume ([`ResumeRegistry::prepare_resume`]).
pub(crate) type ResumePermit = arcen_session::resume_registry::ResumePermit<OwnerMailbox>;
/// A refused resume and, when it revoked the grant, the owner to tell.
pub(crate) type ResumeRejection = arcen_session::resume_registry::ResumeRejection<OwnerMailbox>;

/// The owner of the registered session: its broker task's mailbox.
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
        let _ = self.0.send(OwnerCommand::BrokerShutdown);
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
    Terminal,
    /// A fresh sign-in of the session's own account pre-empts the detached
    /// owner: hand the desktop over now, unlocked, instead of holding it
    /// for the rest of the reconnect window.
    TakenOver,
    BrokerShutdown,
}

/// What only the Windows Pier does with the shared registry: let a fresh
/// sign-in of the held session's own native principal (SID and WTS
/// session) take it over. A resumed socket reaches the broker task through
/// the shared `hand_off`.
pub(crate) trait WindowsResumeRegistry {
    /// What a fresh sign-in of `native_principal` does about the detached
    /// session, if any (shared `decide_fresh_authenticated_reconnect`).
    fn fresh_authentication_decision(
        &self,
        native_principal: &NativePrincipal,
    ) -> Result<FreshAuthenticatedReconnectDecision, ResumeRegistryError>;

    /// Takes the detached session over for a fresh sign-in of its own
    /// native principal: decided again and retired in one step (a resume
    /// reserved meanwhile wins), then its owner is told. The retired Deck
    /// gets the generic answers: this Pier keeps no retired holder.
    fn begin_fresh_authenticated_takeover(
        &self,
        native_principal: &NativePrincipal,
    ) -> Result<(), ResumeRegistryError>;
}

fn detached_principal(
    snapshot: Option<&DetachedSnapshot<OwnerMailbox>>,
) -> Option<&NativePrincipal> {
    snapshot.map(DetachedSnapshot::native_principal)
}

impl WindowsResumeRegistry for ResumeRegistry {
    fn fresh_authentication_decision(
        &self,
        native_principal: &NativePrincipal,
    ) -> Result<FreshAuthenticatedReconnectDecision, ResumeRegistryError> {
        let snapshot = self.detached_owner()?;
        Ok(decide_fresh_authenticated_reconnect(
            detached_principal(snapshot.as_ref()),
            native_principal,
        ))
    }

    fn begin_fresh_authenticated_takeover(
        &self,
        native_principal: &NativePrincipal,
    ) -> Result<(), ResumeRegistryError> {
        let snapshot = self.detached_owner()?;
        match decide_fresh_authenticated_reconnect(
            detached_principal(snapshot.as_ref()),
            native_principal,
        ) {
            FreshAuthenticatedReconnectDecision::TakeOverDetached => {}
            FreshAuthenticatedReconnectDecision::StartNewSession => {
                return Err(ResumeRegistryError::SessionUnavailable);
            }
            FreshAuthenticatedReconnectDecision::RefuseDifferentPrincipal => {
                return Err(ResumeRegistryError::SessionMismatch);
            }
        }
        let snapshot = snapshot.ok_or(ResumeRegistryError::SessionUnavailable)?;
        let owner = self.retire_detached(&snapshot, RetiredHolder::Forget)?;
        let _ = owner.0.send(OwnerCommand::TakenOver);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registered() -> (
        std::sync::Arc<ResumeRegistry>,
        ResumeBindings,
        Registration,
        arcen_protocol::messages::AuthResponse,
        mpsc::UnboundedReceiver<OwnerCommand>,
    ) {
        let registry = ResumeRegistry::new().unwrap();
        let mut response = arcen_protocol::messages::AuthResponse::resume("03".repeat(32), "x");
        let (disclaimer_digest, disclaimer_version) = no_disclaimer_binding().unwrap();
        let expected = ResumeBindings {
            host_identity: arcen_identity::HostIdentity::new("spki-sha256:windows").unwrap(),
            active_session_id: arcen_identity::ActiveHostSessionId::new("windows-wts:7").unwrap(),
            native_principal: principal(7),
            holder_nonce: arcen_identity::DeckHolderNonce::new([3; 32]),
            disclaimer_digest,
            disclaimer_version,
            topology: TopologyBinding::from_response(&response).unwrap(),
        };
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

    fn principal(wts_session_id: u32) -> NativePrincipal {
        NativePrincipal::Windows {
            sid: arcen_identity::WindowsSid::new("S-1-5-21-1-2-3-1001").unwrap(),
            wts_session_id,
        }
    }

    /// The registry's notices reach the broker task as its commands.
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
            Ok(OwnerCommand::BrokerShutdown)
        ));
    }

    /// The Windows takeover keeps its answers: only a detached entry, only
    /// the same SID and WTS session, and the owner is told `TakenOver`.
    #[test]
    fn fresh_authenticated_takeover_keeps_its_decisions_and_errors() {
        let (registry, expected, registration, _, mut commands) = registered();
        let same = expected.native_principal.clone();
        assert_eq!(
            registry.fresh_authentication_decision(&same).unwrap(),
            FreshAuthenticatedReconnectDecision::StartNewSession
        );
        assert_eq!(
            registry
                .begin_fresh_authenticated_takeover(&same)
                .unwrap_err(),
            ResumeRegistryError::SessionUnavailable
        );
        registry.mark_detached(&registration).unwrap();
        assert_eq!(
            registry
                .fresh_authentication_decision(&principal(8))
                .unwrap(),
            FreshAuthenticatedReconnectDecision::RefuseDifferentPrincipal
        );
        assert_eq!(
            registry
                .begin_fresh_authenticated_takeover(&principal(8))
                .unwrap_err(),
            ResumeRegistryError::SessionMismatch
        );
        assert!(commands.try_recv().is_err());
        assert_eq!(
            registry.fresh_authentication_decision(&same).unwrap(),
            FreshAuthenticatedReconnectDecision::TakeOverDetached
        );
        registry.begin_fresh_authenticated_takeover(&same).unwrap();
        assert!(matches!(commands.try_recv(), Ok(OwnerCommand::TakenOver)));
        assert!(!registry.resume_handshake_available().unwrap());
        assert_eq!(
            registry
                .begin_fresh_authenticated_takeover(&same)
                .unwrap_err(),
            ResumeRegistryError::SessionUnavailable
        );
    }
}
