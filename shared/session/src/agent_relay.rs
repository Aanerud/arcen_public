// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The contract between a Pier's network service and its desktop agents.
//!
//! A Pier that has to survive logout, user switching and a reboot with nobody
//! logged in cannot be one process running as whoever is at the screen. The
//! network half — the listener, the TLS key, admission — has to belong to the
//! machine, and the desktop half — capture, input, pasteboard, audio — has to
//! belong to the session it serves. Linux and Windows already split the two;
//! this is the vocabulary a split host uses to hand a Deck from one to the
//! other, kept here so every host that adopts the shape agrees on it.
//!
//! The exchange is one line of JSON each way, then raw bytes:
//!
//! 1. an agent connects and sends an [`AgentRegistration`];
//! 2. the service answers [`ServiceMessage::Registered`] and parks the agent;
//! 3. when a Deck is admitted the service picks one parked agent with
//!    [`select_agent`], sends it [`ServiceMessage::Attach`], waits for
//!    [`AgentMessage::Attached`], and from then on relays the Deck's stream
//!    verbatim in both directions.
//!
//! Identity is never taken from a message. The account an agent runs as comes
//! from the kernel's peer credentials, so a registration can describe what the
//! agent *is* but cannot claim who it runs as.

use arcen_telemetry::PathSignal;
use serde::{Deserialize, Serialize};

/// Version of the exchange described in this module. Version 2 adds the
/// identity proof ([`ServiceMessage::ProveIdentity`], #712 R5-06); version 3
/// the agent's committed health ([`AgentMessage::CommittedHealth`]), which an
/// older service would pass to the Deck as if it were the Deck's own.
pub const AGENT_RELAY_VERSION: u16 = 3;

/// Longest control line either side may send, newline included.
///
/// The lines carry a handful of short fields. A peer sending more than this is
/// broken or hostile, and reading it unbounded would let one local process
/// hold the service's memory.
pub const MAX_RELAY_LINE_BYTES: usize = 4096;

/// Which kind of graphical session an agent lives in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopSessionKind {
    /// A logged-in user's desktop.
    User,
    /// The login screen, before anyone has signed in.
    LoginWindow,
}

/// What an agent tells the service when it connects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRegistration {
    /// Must equal [`AGENT_RELAY_VERSION`].
    pub version: u16,
    /// The session the agent serves.
    pub kind: DesktopSessionKind,
    /// The agent's own build version, recorded for diagnostics only.
    pub agent_version: String,
    /// When set, this connection is not a parked agent but the audio side
    /// channel of the attached session with this id: after registering, it
    /// carries u32-length-prefixed audio frames that the service forwards on
    /// the Deck's audio priority stream. A side channel of its own keeps
    /// sound from waiting behind a video frame on the session socket.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_for_session: Option<u64>,
}

impl AgentRegistration {
    /// Builds a registration for this build.
    #[must_use]
    pub fn new(kind: DesktopSessionKind, agent_version: impl Into<String>) -> Self {
        Self {
            version: AGENT_RELAY_VERSION,
            kind,
            agent_version: agent_version.into(),
            audio_for_session: None,
        }
    }

    /// Builds the registration for an attached session's audio side channel.
    #[must_use]
    pub fn audio_channel(
        kind: DesktopSessionKind,
        agent_version: impl Into<String>,
        session: u64,
    ) -> Self {
        Self {
            audio_for_session: Some(session),
            ..Self::new(kind, agent_version)
        }
    }
}

/// Lines the service sends to an agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServiceMessage {
    /// The agent is parked and may be handed a Deck.
    Registered {
        /// The service's exchange version.
        version: u16,
    },
    /// A Deck has been admitted; everything after the agent's
    /// [`AgentMessage::Attached`] line is that Deck's stream.
    Attach {
        /// The Deck's network address, for the agent's records.
        peer: String,
        /// This session's id, which the agent's audio side channel names.
        #[serde(default)]
        session: u64,
        /// The service checks this Deck's password itself and strips it
        /// from the `auth_response` it relays: the agent admits the sign-in
        /// only with an [`Self::AuthGranted`] answering its own
        /// [`AgentMessage::GrantChallenge`], and never checks a password.
        /// Absent (old services, and every login window's agent): the agent
        /// checks the password it is relayed.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        checks_sign_in: bool,
    },
    /// Live transport signal forwarded by a split service to its desktop agent.
    /// Old agents never see this before they have accepted an attachment; old
    /// services never send it, so absence means "no path signal available".
    PathSignal {
        /// This session's id.
        #[serde(default)]
        session: u64,
        /// Latest transport sample.
        signal: PathSignal,
    },
    /// The service's lane relay has released `released` video frames of this
    /// attachment in total, into the video lane or dropped under its own
    /// policy. A running count, never a delta, so the agent's
    /// `sent - released` stays exact whatever the reports' timing. The agent
    /// keeps at most
    /// `arcen_media::video::RELAYED_VIDEO_FRAMES_IN_FLIGHT` frames
    /// unreleased, so a slow network holds frames in the agent's budgeted
    /// queue instead of the relay's. Old agents ignore it; an agent that
    /// never receives one never limits its frames in flight. Sent only once
    /// the agent is streaming; a handshake passes over a late one.
    VideoReleased {
        /// This session's id.
        #[serde(default)]
        session: u64,
        /// Frames this attachment's relay has released so far.
        released: u64,
    },
    /// Sent to a *parked* agent of the session a confirmed change of
    /// account signs out (`session_handover`): ask the operating system
    /// for a graceful logout of this agent's own session, answer with
    /// [`AgentMessage::SignOutRequested`] and park again. Only the
    /// session's own account asks; the service never signs a session out
    /// itself. Old agents end the parking connection on it.
    SignOut {
        /// The relayed Deck that confirmed the change, for the records.
        #[serde(default)]
        session: u64,
    },
    /// Sent to a *parked* agent of the account a Deck signed in through the
    /// streamed sign-in screen (`console_session::streamed_sign_in`): hold
    /// that sign-in as a hand-over, which a Deck of the account takes over
    /// and which locks the session after `time_left_ms` (at once for 0),
    /// answer with [`AgentMessage::SignInHeld`] and park again. An agent
    /// already serving a Deck leaves the session to that attachment. Old
    /// agents end the parking connection on it.
    HoldSignIn {
        /// What is left of the hand-over's guard, in milliseconds.
        time_left_ms: u64,
    },
    /// Sent to a *parked* agent when a paired peer asks whether the Pier is
    /// in use (ADR 0033): answer with [`AgentMessage::UseAnswer`], read from
    /// the agent's own `SessionAdmissionRuntime::observe_use`, and park
    /// again. Nothing is claimed or changed. Old agents end the parking
    /// connection on it, which the service reads as no answer.
    UseQuery,
    /// The registration was refused; the service closes the connection.
    Refused {
        /// Why, in words an operator can act on.
        reason: String,
    },
    /// Sent after the registration line when the service requires agents to
    /// prove who they are: the agent sends `nonce` back to the service over
    /// a channel the kernel ties to the sending process (on macOS a Mach
    /// message, whose audit trailer the service checks against the Agent
    /// Helper's signing requirement), and the service answers
    /// [`Self::Registered`] once the proof for this socket arrived
    /// ([`IdentityProofBook`]). A socket's peer credentials name only its
    /// last user, which a forked holder of the socket can change.
    ProveIdentity {
        /// [`IdentityNonce::to_hex`] of this socket's nonce.
        nonce: String,
    },
    /// The answer to [`AgentMessage::GrantChallenge`], on the attached
    /// Deck's stream: the service proved the Deck's password for the
    /// agent's own account (an attachment with `checks_sign_in`), and this
    /// grant stands in for the credential
    /// ([`crate::credential_route::GrantChallenges::admit`]).
    AuthGranted {
        /// The grant.
        grant: crate::credential_route::AuthGrant,
    },
    /// The answer to [`AgentMessage::IncumbentCheck`], on the asking
    /// Deck's stream before its `auth_result`: what the service's transport
    /// proved about the Deck of the relayed session `carrier`. A silent one
    /// was closed as lost; a live one was left alone. An older service never
    /// sends it, and the agent then treats the holder's Deck as present.
    IncumbentProof {
        /// The relayed session that was asked about.
        carrier: u64,
        /// What the transport proved.
        proof: crate::session_admission::IncumbentProof,
    },
}

impl ServiceMessage {
    /// Every `type` this enum is tagged with.
    pub const TYPES: [&'static str; 11] = [
        "registered",
        "attach",
        "path_signal",
        "video_released",
        "sign_out",
        "hold_sign_in",
        "use_query",
        "refused",
        "incumbent_proof",
        "prove_identity",
        "auth_granted",
    ];

    /// Whether a message `type` belongs to the service's own vocabulary to its
    /// agent. Only the service speaks it: a relay must never forward such a
    /// message when it arrived from a Deck, or a client could feed the agent
    /// a forged path signal or attach command.
    #[must_use]
    pub fn is_service_type(message_type: &str) -> bool {
        Self::TYPES.contains(&message_type)
    }
}

/// Lines an agent sends after registering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentMessage {
    /// The agent accepted the Deck and is ready to read its stream.
    Attached,
    /// Sent on an attached Deck's stream instead of `auth_result`, to the
    /// service only: the Deck's account (`uid`, short name `user`) proved
    /// its password but is not this agent's, and the Deck can confirm a
    /// change of account (`account_switch_v1`). The service decides
    /// (`session_handover`) and answers the Deck; the agent shows the Deck
    /// nothing. `logout_route`: this agent may ask the operating system for
    /// a graceful logout of its session without asking anybody first.
    SwitchCandidate {
        /// The authenticated account's numeric id.
        uid: u32,
        /// Its short name.
        user: String,
        /// The graceful logout route is proved available.
        logout_route: bool,
    },
    /// The answer to [`ServiceMessage::SignOut`]: whether the operating
    /// system accepted the request (`status` 0) or the native error. An
    /// accepted request is not a logout: the service proves the session's
    /// end itself.
    SignOutRequested {
        /// The native status of the request.
        status: i32,
    },
    /// The answer to [`ServiceMessage::HoldSignIn`]: whether the agent holds
    /// the hand-over (`false`: a Deck it already serves keeps the session,
    /// or this agent serves no signed-in account).
    SignInHeld {
        /// The hand-over is held.
        held: bool,
    },
    /// Sent on an attached Deck's stream before its `auth_result`, to the
    /// service only: the Deck authenticated as the account whose Deck holds
    /// this agent's session slot through the relayed session `carrier`
    /// (`session_admission::ClaimStep::Prove`). The service proves that
    /// Deck alive or silent on its own connection, closes a silent one as
    /// lost, and answers with [`ServiceMessage::IncumbentProof`]. It only
    /// answers about a session it relays to an agent of the same account.
    IncumbentCheck {
        /// The relayed session whose Deck holds the slot.
        carrier: u64,
    },
    /// Sent on an attached Deck's stream after the credential-free
    /// `auth_response` of an attachment with `checks_sign_in`, to the
    /// service only: the challenge the service's
    /// [`ServiceMessage::AuthGranted`] must answer. A fresh nonce for each
    /// sign-in, issued into the agent's own
    /// [`crate::credential_route::GrantChallenges`], so a grant is bound
    /// to this attachment and read on the agent's clock.
    GrantChallenge {
        /// [`IdentityNonce::to_hex`] of the challenge.
        nonce: String,
    },
    /// The answer to [`ServiceMessage::UseQuery`]: whether a stranger's claim
    /// of the agent's session slot would find it held
    /// (`PierUse::InUse`). Never says by whom.
    UseAnswer {
        /// The agent's slot is held, or cannot be read.
        in_use: bool,
    },
    /// Sent on every health tick while the agent streams, to the service
    /// only: the state the attached session has committed
    /// (`arcen_observability::HealthObservation::committed`, after the
    /// two-window hysteresis), for the service's minute `HEALTH_SNAPSHOT`
    /// (`arcen_observability::ServiceHealth`). The service keeps it and never
    /// forwards it to the Deck. `None`: the session has not settled on a
    /// state yet, which leaves the minute as it is.
    CommittedHealth {
        /// The committed state, if any.
        committed: Option<arcen_telemetry::HealthState>,
    },
}

impl AgentMessage {
    /// The `type` of [`Self::SwitchCandidate`].
    pub const SWITCH_CANDIDATE: &'static str = "switch_candidate";
    /// The `type` of [`Self::CommittedHealth`].
    pub const COMMITTED_HEALTH: &'static str = "committed_health";
}

/// What an agent's message before the attachment claims about the Deck's
/// sign-in. A relay decodes it by the message's `type` and fields as the
/// Deck reads them, never by matching raw text: a type written with JSON
/// escapes is the same message to the Deck.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentSignInClaim {
    /// An `auth_result` that accepts the sign-in.
    Accepted,
    /// An [`AgentMessage::SwitchCandidate`]: the Deck's password proved
    /// another account than the agent's.
    SwitchCandidate,
    /// Not a plain object: readers disagree about its type, so the relay can
    /// neither judge it nor forward it.
    Ambiguous,
    /// An `auth_result` the Deck cannot read (the protocol's
    /// `read_auth_result`): never forwarded as something else.
    Malformed,
    /// Anything else: a refusal, a prompt, liveness.
    Other,
}

/// Why the service ends a Deck's relay over its sign-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignInRefusal {
    /// The Deck sent another `auth_response` on a connection that already
    /// answered once.
    SecondAnswer,
    /// The Deck sent an `auth_response` after its attachment: the sign-in
    /// is over, whether or not it answered before.
    AnswerAfterAttachment,
    /// The agent accepted a sign-in, or proposed a change of account,
    /// before the Deck answered on this connection.
    UnansweredClaim,
    /// The agent accepted a sign-in the service checks and did not grant.
    UngrantedAcceptance,
    /// The agent proposed a change of account where only the service's own
    /// check may.
    UnprovedSwitch,
    /// The agent sent a message whose type readers disagree about.
    AmbiguousMessage,
    /// The agent sent an `auth_result` the Deck cannot read.
    MalformedResult,
}

impl SignInRefusal {
    /// In words for the service's log.
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::SecondAnswer => "the Deck sent a second auth_response on one connection",
            Self::AnswerAfterAttachment => "the Deck sent an auth_response after its attachment",
            Self::UnansweredClaim => "the agent claimed a sign-in result before the Deck answered",
            Self::UngrantedAcceptance => "the agent accepted a sign-in the service did not grant",
            Self::UnprovedSwitch => {
                "the agent proposed a change of account the service did not prove"
            }
            Self::AmbiguousMessage => "the agent sent a message whose type is ambiguous",
            Self::MalformedResult => "the agent sent an auth_result the Deck cannot read",
        }
    }
}

impl std::fmt::Display for SignInRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.reason())
    }
}

/// The service's admission of one Deck connection's sign-in, across every
/// relay pass on it (a replayed sign-in after a change of account is the
/// same connection).
///
/// - The Deck answers once, before its attachment: every `auth_response`
///   after the first, and every one after the attachment (the first
///   included), ends the relay unforwarded.
/// - An agent accepts a sign-in, or proposes a change of account, only
///   after the Deck answered on this connection.
/// - With the service checking the sign-in ([`ServiceMessage::Attach`]
///   `checks_sign_in`), an agent's acceptance counts only after the service
///   issued this attachment's [`ServiceMessage::AuthGranted`], and a change
///   of account is the service's to propose, never the agent's.
/// - A message whose type readers disagree about, or an `auth_result` the
///   Deck cannot read, is never judged or forwarded before the attachment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools, reason = "four independent facts")]
pub struct ConnectionSignIn {
    checks_sign_in: bool,
    answered: bool,
    granted: bool,
    attached: bool,
}

impl ConnectionSignIn {
    /// One relay pass: `checks_sign_in` when the service checks the
    /// password, `answered` when the Deck already answered on this
    /// connection (a replayed sign-in).
    #[must_use]
    pub const fn new(checks_sign_in: bool, answered: bool) -> Self {
        Self {
            checks_sign_in,
            answered,
            granted: false,
            attached: false,
        }
    }

    /// The Deck sent an `auth_response`: admitted only as the first on this
    /// connection, before its attachment.
    ///
    /// # Errors
    ///
    /// [`SignInRefusal::AnswerAfterAttachment`] for any once the Deck is
    /// attached, [`SignInRefusal::SecondAnswer`] for every later one before.
    pub fn deck_answer(&mut self) -> Result<(), SignInRefusal> {
        if self.attached {
            return Err(SignInRefusal::AnswerAfterAttachment);
        }
        if self.answered {
            return Err(SignInRefusal::SecondAnswer);
        }
        self.answered = true;
        Ok(())
    }

    /// The Deck was granted its lanes: the sign-in is over.
    pub fn attach(&mut self) {
        self.attached = true;
    }

    /// The service issued this attachment's grant to its agent.
    pub fn grant_issued(&mut self) {
        self.granted = true;
    }

    /// Whether an agent's `claim` before the attachment may stand.
    ///
    /// # Errors
    ///
    /// Why the relay must end instead of acting on it or forwarding it.
    pub const fn agent_claim(&self, claim: AgentSignInClaim) -> Result<(), SignInRefusal> {
        match claim {
            AgentSignInClaim::Ambiguous => Err(SignInRefusal::AmbiguousMessage),
            AgentSignInClaim::Malformed => Err(SignInRefusal::MalformedResult),
            AgentSignInClaim::Accepted if self.checks_sign_in && !self.granted => {
                Err(SignInRefusal::UngrantedAcceptance)
            }
            AgentSignInClaim::SwitchCandidate if self.checks_sign_in => {
                Err(SignInRefusal::UnprovedSwitch)
            }
            AgentSignInClaim::Accepted | AgentSignInClaim::SwitchCandidate if !self.answered => {
                Err(SignInRefusal::UnansweredClaim)
            }
            AgentSignInClaim::Accepted
            | AgentSignInClaim::SwitchCandidate
            | AgentSignInClaim::Other => Ok(()),
        }
    }
}

/// Why a registration is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistrationError {
    /// The agent speaks a different version of this exchange.
    VersionMismatch {
        /// What the agent sent.
        agent: u16,
    },
    /// A user-session agent is running as the superuser.
    UserAgentIsRoot,
    /// A login-window agent is running as an ordinary account.
    LoginWindowAgentIsNotRoot {
        /// The account it runs as.
        uid: u32,
    },
    /// The account is one the service will never hand a Deck to.
    Forbidden {
        /// The account it runs as.
        uid: u32,
    },
}

impl std::fmt::Display for RegistrationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::VersionMismatch { agent } => write!(
                formatter,
                "agent relay version {agent} is not {AGENT_RELAY_VERSION}; the agent and the \
                 service come from different installs"
            ),
            Self::UserAgentIsRoot => {
                formatter.write_str("a user-session agent must not run as root")
            }
            Self::LoginWindowAgentIsNotRoot { uid } => write!(
                formatter,
                "a login-window agent must run as root, not uid {uid}"
            ),
            Self::Forbidden { uid } => write!(formatter, "uid {uid} may not serve a desktop"),
        }
    }
}

impl std::error::Error for RegistrationError {}

/// A registered agent, as the service knows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParkedAgent {
    /// The account the kernel says the agent runs as.
    pub uid: u32,
    /// The session it serves.
    pub kind: DesktopSessionKind,
    /// Increases with every registration, so the newest agent can be told
    /// from an older one for the same session.
    pub sequence: u64,
}

/// Accepts or refuses a registration against the kernel's view of the peer.
///
/// `forbidden_uid` is the service's own account: the service never hands a
/// Deck back to itself.
///
/// # Errors
///
/// Returns [`RegistrationError`] when the version differs or the claimed
/// session kind does not fit the account the kernel reports.
pub fn validate_registration(
    registration: &AgentRegistration,
    peer_uid: u32,
    forbidden_uid: Option<u32>,
    sequence: u64,
) -> Result<ParkedAgent, RegistrationError> {
    if registration.version != AGENT_RELAY_VERSION {
        return Err(RegistrationError::VersionMismatch {
            agent: registration.version,
        });
    }
    if forbidden_uid == Some(peer_uid) {
        return Err(RegistrationError::Forbidden { uid: peer_uid });
    }
    match (registration.kind, peer_uid) {
        (DesktopSessionKind::User, 0) => return Err(RegistrationError::UserAgentIsRoot),
        (DesktopSessionKind::LoginWindow, uid) if uid != 0 => {
            return Err(RegistrationError::LoginWindowAgentIsNotRoot { uid });
        }
        _ => {}
    }
    Ok(ParkedAgent {
        uid: peer_uid,
        kind: registration.kind,
        sequence,
    })
}

/// Who holds the physical console right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleHolder {
    /// A logged-in account.
    User(u32),
    /// Nobody: the login screen owns the console.
    LoginWindow,
}

/// What a Deck is told while the console's signed-in session has no agent
/// yet ([`RouteRefusal::UserAgentMissing`]). Decks read it as "the desktop is
/// starting" ([`says_desktop_starting`]), so it is wire text: keep it.
pub const USER_AGENT_MISSING_REASON: &str = "the desktop session at this Mac's console has no Arcen agent running yet; \
     wait a few seconds after login and reconnect";

/// Whether a host's close `reason` (as the Deck shows it, possibly wrapped)
/// says the signed-in desktop is starting and not served yet.
#[must_use]
pub fn says_desktop_starting(reason: &str) -> bool {
    reason.contains("has no Arcen agent running yet")
}

/// Why no agent can take a Deck.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteRefusal {
    /// Somebody is logged in but their session has no agent yet.
    UserAgentMissing {
        /// The console owner.
        uid: u32,
    },
    /// Nobody is logged in and the login screen has no agent.
    LoginWindowAgentMissing,
}

impl std::fmt::Display for RouteRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UserAgentMissing { .. } => formatter.write_str(USER_AGENT_MISSING_REASON),
            Self::LoginWindowAgentMissing => formatter.write_str(
                "nobody is logged in at this Mac's console and the login screen is not being \
                 served; log in at the machine and reconnect",
            ),
        }
    }
}

/// Picks the agent that should receive the next Deck.
///
/// Only the session on the console is served: a background Fast User
/// Switching session cannot be captured, and handing a Deck to it would
/// authenticate someone and then show them nothing. Among several agents for
/// the console session the newest wins, because an older one is the survivor
/// of a restart that has not noticed yet.
///
/// # Errors
///
/// Returns [`RouteRefusal`] naming what is missing.
pub fn select_agent(agents: &[ParkedAgent], console: ConsoleHolder) -> Result<usize, RouteRefusal> {
    let wanted = |agent: &ParkedAgent| match console {
        ConsoleHolder::User(uid) => agent.kind == DesktopSessionKind::User && agent.uid == uid,
        ConsoleHolder::LoginWindow => agent.kind == DesktopSessionKind::LoginWindow,
    };
    agents
        .iter()
        .enumerate()
        .filter(|(_, agent)| wanted(agent))
        .max_by_key(|(_, agent)| agent.sequence)
        .map(|(index, _)| index)
        .ok_or(match console {
            ConsoleHolder::User(uid) => RouteRefusal::UserAgentMissing { uid },
            ConsoleHolder::LoginWindow => RouteRefusal::LoginWindowAgentMissing,
        })
}

/// Whether a registration refusal's `reason` says the agent and the service
/// speak different versions of this exchange: they come from different
/// installs, and the agent should be restarted from the installed one.
#[must_use]
pub fn refused_for_version(reason: &str) -> bool {
    reason.starts_with("agent relay version ")
}

// The nonce and the proof book are portable and shared with every product
// that binds a local connection to a code-signing proof: they live in
// `arcen-identity` (#712 R5-09) and are re-exported here unchanged.
pub use arcen_identity::local_proof::{
    AttachmentGrant, AttachmentGrants, GRANT_PREAMBLE_LEN, GrantRefusal, IdentityNonce,
    IdentityProofBook, IssueRefusal, MAX_PENDING_PROOFS, MalformedGrant, PROOF_LIFETIME,
    ProofOutcome,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn committed_health_is_typed_and_round_trips() {
        for committed in [None, Some(arcen_telemetry::HealthState::Degraded)] {
            let text = serde_json::to_string(&AgentMessage::CommittedHealth { committed })
                .expect("encode");
            assert!(text.contains(&format!("\"type\":\"{}\"", AgentMessage::COMMITTED_HEALTH)));
            assert_eq!(
                serde_json::from_str::<AgentMessage>(&text).expect("decode"),
                AgentMessage::CommittedHealth { committed }
            );
        }
    }

    #[test]
    fn the_use_question_and_answer_round_trip() {
        let query = serde_json::to_string(&ServiceMessage::UseQuery).expect("encode");
        assert_eq!(query, r#"{"type":"use_query"}"#);
        assert!(ServiceMessage::is_service_type("use_query"));
        for in_use in [false, true] {
            let text = serde_json::to_string(&AgentMessage::UseAnswer { in_use }).expect("encode");
            assert_eq!(
                serde_json::from_str::<AgentMessage>(&text).expect("decode"),
                AgentMessage::UseAnswer { in_use }
            );
        }
    }

    #[test]
    fn a_version_refusal_is_recognised() {
        assert!(refused_for_version(
            &RegistrationError::VersionMismatch { agent: 1 }.to_string()
        ));
        assert!(!refused_for_version(
            "a user-session agent must not run as root"
        ));
    }

    #[test]
    fn a_deck_frame_is_never_mistaken_for_the_service() {
        let samples = [
            ServiceMessage::Registered {
                version: AGENT_RELAY_VERSION,
            },
            ServiceMessage::PathSignal {
                session: 7,
                signal: PathSignal {
                    rtt_micros: 30_000,
                    baseline_rtt_micros: 30_000,
                    congestion_window_bytes: 64_000,
                    bytes_in_flight: None,
                    congestion_events_delta: 0,
                    lost_packets_delta: 0,
                    lost_bytes_delta: 0,
                    sent_packets_delta: 10,
                },
            },
            ServiceMessage::VideoReleased {
                session: 7,
                released: 2,
            },
            ServiceMessage::SignOut { session: 7 },
            ServiceMessage::HoldSignIn {
                time_left_ms: 18_000,
            },
            ServiceMessage::Refused {
                reason: "no".to_string(),
            },
            ServiceMessage::IncumbentProof {
                carrier: 7,
                proof: crate::session_admission::IncumbentProof::Gone,
            },
            ServiceMessage::AuthGranted {
                grant: crate::credential_route::AuthGrant::issue(
                    "alice".to_owned(),
                    501,
                    7,
                    IdentityNonce::from_bytes([1; 16]),
                ),
            },
        ];
        for sample in samples {
            let value = serde_json::to_value(&sample).expect("encode");
            let message_type = value["type"].as_str().expect("tagged");
            assert!(
                ServiceMessage::is_service_type(message_type),
                "{message_type}"
            );
        }
        assert!(ServiceMessage::is_service_type("attach"));
        assert!(!ServiceMessage::is_service_type("client_hello"));
        assert!(!ServiceMessage::is_service_type("auth_response"));
    }

    fn parked(uid: u32, kind: DesktopSessionKind, sequence: u64) -> ParkedAgent {
        ParkedAgent {
            uid,
            kind,
            sequence,
        }
    }

    #[test]
    fn identity_comes_from_the_kernel_not_the_message() {
        let registration = AgentRegistration::new(DesktopSessionKind::User, "0.12.0");
        let agent = validate_registration(&registration, 501, Some(290), 7).expect("valid");
        assert_eq!(agent.uid, 501);
        assert_eq!(agent.sequence, 7);
    }

    #[test]
    fn a_user_agent_running_as_root_is_refused() {
        let registration = AgentRegistration::new(DesktopSessionKind::User, "0.12.0");
        assert_eq!(
            validate_registration(&registration, 0, None, 1),
            Err(RegistrationError::UserAgentIsRoot)
        );
    }

    #[test]
    fn a_login_window_agent_must_be_root() {
        let registration = AgentRegistration::new(DesktopSessionKind::LoginWindow, "0.12.0");
        assert_eq!(
            validate_registration(&registration, 501, None, 1),
            Err(RegistrationError::LoginWindowAgentIsNotRoot { uid: 501 })
        );
        assert!(validate_registration(&registration, 0, None, 1).is_ok());
    }

    #[test]
    fn the_service_account_never_serves_a_desktop() {
        let registration = AgentRegistration::new(DesktopSessionKind::User, "0.12.0");
        assert_eq!(
            validate_registration(&registration, 290, Some(290), 1),
            Err(RegistrationError::Forbidden { uid: 290 })
        );
    }

    #[test]
    fn a_different_version_is_refused_by_name() {
        let mut registration = AgentRegistration::new(DesktopSessionKind::User, "0.12.0");
        registration.version = AGENT_RELAY_VERSION + 1;
        let error = validate_registration(&registration, 501, None, 1).expect_err("mismatch");
        assert!(error.to_string().contains("different installs"));
    }

    #[test]
    fn only_the_console_session_is_served() {
        let agents = [
            parked(502, DesktopSessionKind::User, 1),
            parked(501, DesktopSessionKind::User, 2),
            parked(0, DesktopSessionKind::LoginWindow, 3),
        ];
        assert_eq!(select_agent(&agents, ConsoleHolder::User(501)), Ok(1));
        assert_eq!(select_agent(&agents, ConsoleHolder::User(502)), Ok(0));
        assert_eq!(select_agent(&agents, ConsoleHolder::LoginWindow), Ok(2));
    }

    #[test]
    fn the_newest_agent_for_a_session_wins() {
        let agents = [
            parked(501, DesktopSessionKind::User, 4),
            parked(501, DesktopSessionKind::User, 9),
            parked(501, DesktopSessionKind::User, 6),
        ];
        assert_eq!(select_agent(&agents, ConsoleHolder::User(501)), Ok(1));
    }

    #[test]
    fn a_missing_agent_is_named_rather_than_guessed() {
        let agents = [parked(502, DesktopSessionKind::User, 1)];
        assert_eq!(
            select_agent(&agents, ConsoleHolder::User(501)),
            Err(RouteRefusal::UserAgentMissing { uid: 501 })
        );
        assert_eq!(
            select_agent(&agents, ConsoleHolder::LoginWindow),
            Err(RouteRefusal::LoginWindowAgentMissing)
        );
        // A background session's agent is not a fallback for the login screen.
        assert!(
            select_agent(&[], ConsoleHolder::LoginWindow)
                .expect_err("none")
                .to_string()
                .contains("log in at the machine")
        );
    }

    #[test]
    fn the_lines_have_a_stable_spelling() {
        let registration = AgentRegistration::new(DesktopSessionKind::LoginWindow, "0.12.0");
        let json = serde_json::to_string(&registration).expect("encode");
        assert_eq!(
            json,
            r#"{"version":3,"kind":"login_window","agent_version":"0.12.0"}"#
        );
        let attach = serde_json::to_string(&ServiceMessage::Attach {
            peer: "203.0.113.7:50000".to_owned(),
            session: 7,
            checks_sign_in: false,
        })
        .expect("encode");
        assert_eq!(
            attach,
            r#"{"type":"attach","peer":"203.0.113.7:50000","session":7}"#
        );
        let checked: ServiceMessage = serde_json::from_str(
            r#"{"type":"attach","peer":"203.0.113.7:50000","session":7,"checks_sign_in":true}"#,
        )
        .expect("decode");
        assert_eq!(
            checked,
            ServiceMessage::Attach {
                peer: "203.0.113.7:50000".to_owned(),
                session: 7,
                checks_sign_in: true,
            }
        );
        let channel = serde_json::to_string(&AgentRegistration::audio_channel(
            DesktopSessionKind::User,
            "0.12.0",
            7,
        ))
        .expect("encode");
        assert_eq!(
            channel,
            r#"{"version":3,"kind":"user","agent_version":"0.12.0","audio_for_session":7}"#
        );
        let prove = serde_json::to_string(&ServiceMessage::ProveIdentity {
            nonce: IdentityNonce::from_bytes([0xab; 16]).to_hex(),
        })
        .expect("encode");
        assert_eq!(
            prove,
            r#"{"type":"prove_identity","nonce":"abababababababababababababababab"}"#
        );
        let attached = serde_json::to_string(&AgentMessage::Attached).expect("encode");
        assert_eq!(attached, r#"{"type":"attached"}"#);
        let back: ServiceMessage =
            serde_json::from_str(r#"{"type":"registered","version":1}"#).expect("decode");
        assert_eq!(back, ServiceMessage::Registered { version: 1 });
    }

    /// The Deck answers once per connection, never after the attachment
    /// and not again on a replayed pass; an agent's result needs the Deck's
    /// answer, and with the service checking the sign-in its acceptance
    /// needs the service's grant and a change of account is the service's;
    /// an ambiguous message or an unreadable result is never judged (b1
    /// re-review R2-02, R2-03, R3-10, R3-11).
    #[test]
    fn a_connection_signs_in_once_and_only_as_the_service_admits() {
        use AgentSignInClaim::{Accepted, Ambiguous, Malformed, Other, SwitchCandidate};
        let mut first = ConnectionSignIn::new(false, false);
        assert_eq!(first.deck_answer(), Ok(()));
        for _ in 0..3 {
            assert_eq!(first.deck_answer(), Err(SignInRefusal::SecondAnswer));
        }
        let mut replayed = ConnectionSignIn::new(true, true);
        assert_eq!(replayed.deck_answer(), Err(SignInRefusal::SecondAnswer));
        // Once attached, every answer is refused, the first included.
        let mut attached = ConnectionSignIn::new(false, false);
        attached.attach();
        assert_eq!(
            attached.deck_answer(),
            Err(SignInRefusal::AnswerAfterAttachment)
        );
        first.attach();
        assert_eq!(
            first.deck_answer(),
            Err(SignInRefusal::AnswerAfterAttachment)
        );

        let mut checked = ConnectionSignIn::new(true, false);
        assert_eq!(checked.deck_answer(), Ok(()));
        assert_eq!(
            checked.agent_claim(Accepted),
            Err(SignInRefusal::UngrantedAcceptance)
        );
        assert_eq!(
            checked.agent_claim(SwitchCandidate),
            Err(SignInRefusal::UnprovedSwitch)
        );
        assert_eq!(checked.agent_claim(Other), Ok(()));
        checked.grant_issued();
        assert_eq!(checked.agent_claim(Accepted), Ok(()));
        assert_eq!(
            checked.agent_claim(SwitchCandidate),
            Err(SignInRefusal::UnprovedSwitch)
        );

        // The agent's own check: a result only after the Deck answered.
        let mut unchecked = ConnectionSignIn::new(false, false);
        assert_eq!(
            unchecked.agent_claim(Accepted),
            Err(SignInRefusal::UnansweredClaim)
        );
        assert_eq!(
            unchecked.agent_claim(SwitchCandidate),
            Err(SignInRefusal::UnansweredClaim)
        );
        assert_eq!(unchecked.agent_claim(Other), Ok(()));
        assert_eq!(unchecked.deck_answer(), Ok(()));
        assert_eq!(unchecked.agent_claim(Accepted), Ok(()));
        assert_eq!(unchecked.agent_claim(SwitchCandidate), Ok(()));
        assert_eq!(
            ConnectionSignIn::new(false, true).agent_claim(Accepted),
            Ok(())
        );
        for admission in [unchecked, checked] {
            assert_eq!(
                admission.agent_claim(Ambiguous),
                Err(SignInRefusal::AmbiguousMessage)
            );
            assert_eq!(
                admission.agent_claim(Malformed),
                Err(SignInRefusal::MalformedResult)
            );
        }
        let candidate = serde_json::to_string(&AgentMessage::SwitchCandidate {
            uid: 502,
            user: "bob".to_owned(),
            logout_route: false,
        })
        .expect("encode");
        assert!(
            candidate.starts_with(&format!(r#"{{"type":"{}""#, AgentMessage::SWITCH_CANDIDATE))
        );
    }
}
