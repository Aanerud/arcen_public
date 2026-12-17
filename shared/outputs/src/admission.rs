// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Admission orchestration policy.
//!
//! Both hosts hand-wrote the same decision shape for the multi-region
//! capability: an unconditional carrier gate, then an operator opt-in, then an
//! inventory check, then "did this host actually advertise it", then carrier
//! intersection, then planning — and every refusal degraded atomically to the
//! host's existing single-primary behaviour rather than applying a partial
//! topology.
//!
//! This module owns the gate ordering, the outcome shape, the degrade
//! attribution, and the carrier intersection rule, so two hosts cannot drift
//! into refusing the same request in a different order or for differently
//! worded reasons. It owns nothing else, and in particular it depends on no
//! host inventory, no protocol message, and no network runtime:
//!
//! - The gates are plain booleans a host computes from its own configuration
//!   and its own freshly probed inventory.
//! - Everything that can only be decided by reading a host plan, a protocol
//!   offer, or an encoder policy is a caller-supplied closure that returns a
//!   host-typed [`AdmissionRejection`], attributed to an [`AdmissionStage`].
//! - The carrier is a caller-chosen type. This module only implements the
//!   intersection rule: the first carrier this host prefers that the client
//!   also supports.
//!
//! Admission never produces a partial result. [`admit`] either returns a
//! fully planned [`AdmissionOutcome::Admitted`] or degrades, which is the
//! ADR 0009 atomic-topology invariant at the decision boundary.
//!
//! [`admit`] is the bare two-callback form. [`admit_offered`] is the
//! multi-region form every Pier runs. It takes the offer the connection
//! actually sent, so "advertised" cannot disagree with it, and runs the
//! shared negotiation ([`arcen_media::negotiate_regions`]: the request
//! against that offer, the carrier, the validated topology), then planning
//! at the session's first [`arcen_media::TopologyGeneration`] and a trailing
//! media-policy check, behind the [`OfferedRegionPolicy`] trait. A Pier
//! supplies its gates ([`Availability`]), its wording for a failed
//! negotiation, its planner and its media policy.

use core::fmt;

use arcen_media::video::EncoderRequest;
use arcen_media::{LayoutRect, TopologyGeneration};

/// The host-independent gates that must all be open before a request can be
/// admitted.
///
/// Every field is a fact the host already knows before it looks at the
/// request.
// Each gate is an independent fact with its own typed `GateClosed` reason, and
// `evaluate` reads them in a frozen order, so a state machine would hide the
// ordering this type exists to freeze.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AdmissionGates {
    /// The carrier that delivers multi-region media is implemented and
    /// enabled on this host.
    pub carrier_ready: bool,
    /// The operator explicitly opted this host in. Defaults to closed.
    pub operator_enabled: bool,
    /// This host has a usable, non-empty output inventory to plan against.
    pub inventory_available: bool,
    /// This host actually advertised the capability on this connection.
    pub offer_advertised: bool,
}

impl AdmissionGates {
    /// Every gate closed: the default, safe posture.
    pub const CLOSED: Self = Self {
        carrier_ready: false,
        operator_enabled: false,
        inventory_available: false,
        offer_advertised: false,
    };

    /// Every gate open.
    pub const OPEN: Self = Self {
        carrier_ready: true,
        operator_enabled: true,
        inventory_available: true,
        offer_advertised: true,
    };

    /// Whether this host may advertise the capability before authentication.
    ///
    /// The pre-authentication offer does not depend on
    /// [`Self::offer_advertised`], which is the record of that decision.
    /// Withholding the offer, rather than only refusing admission later,
    /// means a host never advertises a capability it cannot deliver, so a
    /// client never even attempts to request it.
    #[must_use]
    pub const fn may_advertise(&self) -> bool {
        self.carrier_ready && self.operator_enabled && self.inventory_available
    }

    /// Checks the gates in their frozen order.
    ///
    /// The carrier gate is checked first and unconditionally, so a host whose
    /// carrier is not enabled behaves exactly like a host with the capability
    /// switched off, regardless of configuration or request.
    ///
    /// # Errors
    ///
    /// Returns the first [`GateClosed`] in that order.
    pub const fn evaluate(&self) -> Result<(), GateClosed> {
        if !self.carrier_ready {
            return Err(GateClosed::CarrierNotReady);
        }
        if !self.operator_enabled {
            return Err(GateClosed::OperatorDisabled);
        }
        if !self.inventory_available {
            return Err(GateClosed::NoInventoryAvailable);
        }
        if !self.offer_advertised {
            return Err(GateClosed::NotAdvertised);
        }
        Ok(())
    }
}

/// Which host-independent gate refused the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum GateClosed {
    /// The multi-region carrier is not enabled on this host.
    CarrierNotReady,
    /// The operator did not opt this host in.
    OperatorDisabled,
    /// This host has no usable output inventory to plan against.
    NoInventoryAvailable,
    /// The client requested a capability this host never advertised.
    NotAdvertised,
}

impl fmt::Display for GateClosed {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::CarrierNotReady => "the multi-region carrier is not enabled on this host",
            Self::OperatorDisabled => "the multi-region gate is disabled on this host",
            Self::NoInventoryAvailable => "no output inventory is available on this host",
            Self::NotAdvertised => "the client requested a capability this host never advertised",
        })
    }
}

impl std::error::Error for GateClosed {}

/// Which host-typed step refused the request.
///
/// `#[non_exhaustive]` so new steps are additive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum AdmissionStage {
    /// Validating the request against the offer this host advertised.
    Offer,
    /// Selecting a carrier both sides support.
    Carrier,
    /// Converting the request into this host's validated request type.
    Request,
    /// Planning the request onto this host's inventory.
    Planning,
    /// Checking the planned geometry against this host's media policy.
    MediaPolicy,
}

impl fmt::Display for AdmissionStage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Offer => "offer",
            Self::Carrier => "carrier",
            Self::Request => "request",
            Self::Planning => "planning",
            Self::MediaPolicy => "media policy",
        })
    }
}

/// A host-typed refusal, attributed to the step that produced it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmissionRejection<E> {
    /// Which step refused.
    pub stage: AdmissionStage,
    /// The host's own typed reason.
    pub source: E,
}

impl<E> AdmissionRejection<E> {
    /// Attributes a host refusal to a step.
    #[must_use]
    pub const fn new(stage: AdmissionStage, source: E) -> Self {
        Self { stage, source }
    }
}

impl<E: fmt::Display> fmt::Display for AdmissionRejection<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} refused the request: {}",
            self.stage, self.source
        )
    }
}

impl<E: fmt::Debug + fmt::Display> std::error::Error for AdmissionRejection<E> {}

/// Why a request degraded to this host's existing single-region behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DegradeReason<E> {
    /// A host-independent gate was closed.
    Gate(GateClosed),
    /// A host-typed step refused.
    Rejected(AdmissionRejection<E>),
}

impl<E> DegradeReason<E> {
    /// The closed gate, when a gate was the reason.
    #[must_use]
    pub const fn gate(&self) -> Option<GateClosed> {
        match self {
            Self::Gate(gate) => Some(*gate),
            Self::Rejected(_) => None,
        }
    }

    /// The refusing step, when a host step was the reason.
    #[must_use]
    pub const fn stage(&self) -> Option<AdmissionStage> {
        match self {
            Self::Gate(_) => None,
            Self::Rejected(rejection) => Some(rejection.stage),
        }
    }

    /// The host's own typed reason, when a host step was the reason.
    #[must_use]
    pub const fn source(&self) -> Option<&E> {
        match self {
            Self::Gate(_) => None,
            Self::Rejected(rejection) => Some(&rejection.source),
        }
    }

    /// This degrade as the host's own reason: a closed gate as `gate`
    /// words it for the host's operator, a host step's refusal as that step
    /// gave it. The gate order and the stage attribution stay this crate's;
    /// only the wording is the host's.
    pub fn into_host_reason(self, gate: impl FnOnce(GateClosed) -> E) -> E {
        match self {
            Self::Gate(closed) => gate(closed),
            Self::Rejected(rejection) => rejection.source,
        }
    }
}

impl<E> From<GateClosed> for DegradeReason<E> {
    fn from(gate: GateClosed) -> Self {
        Self::Gate(gate)
    }
}

impl<E> From<AdmissionRejection<E>> for DegradeReason<E> {
    fn from(rejection: AdmissionRejection<E>) -> Self {
        Self::Rejected(rejection)
    }
}

impl<E: fmt::Display> fmt::Display for DegradeReason<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Gate(gate) => write!(formatter, "{gate}"),
            Self::Rejected(rejection) => write!(formatter, "{rejection}"),
        }
    }
}

impl<E: fmt::Debug + fmt::Display> std::error::Error for DegradeReason<E> {}

/// What a host does with a client's optional multi-region request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionOutcome<P, C, E> {
    /// The client did not request the capability. This host's legacy default
    /// behaviour applies completely unchanged.
    NotRequested,
    /// The client requested it, and this host falls back to its existing
    /// single-region behaviour for a documented, typed reason. No partial
    /// topology is ever applied.
    Degraded(DegradeReason<E>),
    /// The request was fully, atomically planned, using the host-selected
    /// element of the client and host common carrier set.
    Admitted { plan: P, carrier: C },
}

impl<P, C, E> AdmissionOutcome<P, C, E> {
    /// Whether the request was admitted.
    #[must_use]
    pub const fn is_admitted(&self) -> bool {
        matches!(self, Self::Admitted { .. })
    }

    /// The admitted plan and carrier, or `None` for every other outcome.
    #[must_use]
    pub fn into_admitted(self) -> Option<(P, C)> {
        match self {
            Self::Admitted { plan, carrier } => Some((plan, carrier)),
            Self::NotRequested | Self::Degraded(_) => None,
        }
    }

    /// Why the request degraded, or `None` when it did not.
    #[must_use]
    pub const fn degrade_reason(&self) -> Option<&DegradeReason<E>> {
        match self {
            Self::Degraded(reason) => Some(reason),
            Self::NotRequested | Self::Admitted { .. } => None,
        }
    }
}

/// Why no carrier could be selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CarrierMismatch {
    /// This host offered no carrier at all.
    HostOffersNone,
    /// The client declared support for no carrier at all.
    ClientSupportsNone,
    /// The two sets do not intersect.
    NoCommonCarrier,
}

impl fmt::Display for CarrierMismatch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::HostOffersNone => "this host offers no multi-region carrier",
            Self::ClientSupportsNone => "the client supports no multi-region carrier",
            Self::NoCommonCarrier => "the client and this host share no multi-region carrier",
        })
    }
}

impl std::error::Error for CarrierMismatch {}

/// Selects the first carrier this host prefers that the client also supports.
///
/// Host preference decides, not client order: the host is the side that has to
/// deliver the media. The rule is deterministic, so the same pair of sets
/// always selects the same carrier.
///
/// # Errors
///
/// Returns [`CarrierMismatch`] when either side offers nothing, or when the
/// two sets do not intersect.
pub fn select_carrier<C: Copy + Eq>(
    host_preference: &[C],
    client_supported: &[C],
) -> Result<C, CarrierMismatch> {
    if host_preference.is_empty() {
        return Err(CarrierMismatch::HostOffersNone);
    }
    if client_supported.is_empty() {
        return Err(CarrierMismatch::ClientSupportsNone);
    }
    host_preference
        .iter()
        .find(|carrier| client_supported.contains(carrier))
        .copied()
        .ok_or(CarrierMismatch::NoCommonCarrier)
}

/// Runs the frozen admission order over one optional request.
///
/// The order is: no request at all, then the host-independent gates in
/// [`AdmissionGates::evaluate`] order, then `select`, then `plan`. Neither
/// closure runs until every gate is open, and `plan` does not run unless
/// `select` succeeded, so a host can never plan against a carrier it has not
/// agreed on.
///
/// `select` and `plan` are where everything host-shaped lives: validating the
/// request against the advertised offer, choosing a carrier through
/// [`select_carrier`], converting the request into the host's own validated
/// type, planning it onto the host's inventory, and checking the planned
/// geometry against the host's media policy. Each returns an
/// [`AdmissionRejection`] naming the step that refused.
#[must_use]
pub fn admit<R, P, C, E>(
    gates: AdmissionGates,
    requested: Option<R>,
    select: impl FnOnce(&R) -> Result<C, AdmissionRejection<E>>,
    plan: impl FnOnce(R, &C) -> Result<P, AdmissionRejection<E>>,
) -> AdmissionOutcome<P, C, E> {
    let Some(requested) = requested else {
        return AdmissionOutcome::NotRequested;
    };
    if let Err(gate) = gates.evaluate() {
        return AdmissionOutcome::Degraded(DegradeReason::Gate(gate));
    }
    let carrier = match select(&requested) {
        Ok(carrier) => carrier,
        Err(rejection) => return AdmissionOutcome::Degraded(DegradeReason::Rejected(rejection)),
    };
    match plan(requested, &carrier) {
        Ok(plan) => AdmissionOutcome::Admitted { plan, carrier },
        Err(rejection) => AdmissionOutcome::Degraded(DegradeReason::Rejected(rejection)),
    }
}

fn degraded<P, C, E>(stage: AdmissionStage, source: E) -> AdmissionOutcome<P, C, E> {
    AdmissionOutcome::Degraded(DegradeReason::Rejected(AdmissionRejection::new(
        stage, source,
    )))
}

/// The gates a Pier knows before it reads a request.
///
/// Whether it advertised is not among them: [`admit_offered`] derives that
/// from the offer it sent, so the two cannot disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Availability {
    /// The multi-region carrier is implemented and enabled on this Pier.
    pub carrier_ready: bool,
    /// The operator opted this Pier in.
    pub operator_enabled: bool,
    /// This Pier has outputs to plan against.
    pub inventory_available: bool,
}

impl Availability {
    /// These facts, with `offer_sent` as [`AdmissionGates::offer_advertised`].
    #[must_use]
    pub const fn gates(self, offer_sent: bool) -> AdmissionGates {
        AdmissionGates {
            carrier_ready: self.carrier_ready,
            operator_enabled: self.operator_enabled,
            inventory_available: self.inventory_available,
            offer_advertised: offer_sent,
        }
    }
}

/// The proof a negotiated request carries into planning: the carrier both
/// sides agreed on. [`arcen_media::NegotiatedRegions`] is the production one.
pub trait NegotiationEvidence {
    /// The carrier type.
    type Carrier: Copy + Eq;

    /// The carrier the Pier applies.
    fn carrier(&self) -> Self::Carrier;
}

impl<C: Copy + Eq> NegotiationEvidence for arcen_media::NegotiatedRegions<C> {
    type Carrier = C;

    fn carrier(&self) -> C {
        *arcen_media::NegotiatedRegions::carrier(self)
    }
}

/// The admission step a negotiation failure belongs to.
pub trait NegotiationStage {
    /// [`AdmissionStage::Offer`], [`AdmissionStage::Carrier`] or
    /// [`AdmissionStage::Request`].
    fn stage(&self) -> AdmissionStage;
}

impl NegotiationStage for arcen_media::NegotiationFailure {
    fn stage(&self) -> AdmissionStage {
        match self {
            Self::Offer(_) => AdmissionStage::Offer,
            Self::Carrier(_) => AdmissionStage::Carrier,
            Self::Request(_) => AdmissionStage::Request,
        }
    }
}

/// A Pier's half of [`admit_offered`]: the shared negotiation, the Pier's
/// wording for its failures, its planner and its media policy.
pub trait OfferedRegionPolicy {
    /// The offer this connection sent before authentication.
    type Offer: ?Sized;
    /// The request sidecar the Deck sent after authentication.
    type Request: ?Sized;
    /// The proof [`Self::negotiate`] returns.
    type Negotiated: NegotiationEvidence;
    /// Why negotiation failed, by step.
    type Failure: NegotiationStage;
    /// This Pier's validated plan.
    type Plan;
    /// This Pier's typed refusal.
    type Rejection;

    /// Negotiates the request against the sent offer
    /// ([`arcen_media::negotiate_regions`] in production).
    ///
    /// # Errors
    ///
    /// The failing step's typed failure.
    fn negotiate(
        &self,
        offer: &Self::Offer,
        requested: &Self::Request,
    ) -> Result<Self::Negotiated, Self::Failure>;

    /// This Pier's refusal for a failed negotiation.
    fn negotiation_rejection(&self, failure: Self::Failure) -> Self::Rejection;

    /// Plans the negotiated request onto this Pier's outputs
    /// ([`AdmissionStage::Planning`]). Planning is atomic.
    ///
    /// # Errors
    ///
    /// This Pier's refusal when the request cannot be planned in full.
    fn plan_topology(
        &self,
        requested: &Self::Request,
        negotiated: &Self::Negotiated,
        generation: TopologyGeneration,
    ) -> Result<Self::Plan, Self::Rejection>;

    /// Checks the plan against this Pier's media policy
    /// ([`AdmissionStage::MediaPolicy`]). Defaults to accepting.
    ///
    /// # Errors
    ///
    /// This Pier's refusal when the committed geometry is not served
    /// exactly by its media policy.
    fn check_media_policy(&self, _plan: &Self::Plan) -> Result<(), Self::Rejection> {
        Ok(())
    }
}

/// The first half of [`admit_offered`]: the gates, with "advertised" read
/// from `sent`, then the negotiation against `sent`, attributed to its step.
/// It plans nothing and touches no output.
///
/// A Pier that creates the outputs it plans on (the Windows Pier's NVIDIA
/// headless and `IddCx` providers) runs this before it creates any, so a
/// request the offer never allowed is refused before a display changes.
///
/// # Errors
///
/// The first closed gate or the negotiation's refusal, as [`admit_offered`]
/// would report it.
pub fn negotiate_offered<P: OfferedRegionPolicy + ?Sized>(
    availability: Availability,
    policy: &P,
    sent: Option<&P::Offer>,
    requested: &P::Request,
) -> Result<P::Negotiated, DegradeReason<P::Rejection>> {
    availability
        .gates(sent.is_some())
        .evaluate()
        .map_err(DegradeReason::Gate)?;
    let sent = sent.ok_or(DegradeReason::Gate(GateClosed::NotAdvertised))?;
    policy.negotiate(sent, requested).map_err(|failure| {
        let stage = failure.stage();
        DegradeReason::Rejected(AdmissionRejection::new(
            stage,
            policy.negotiation_rejection(failure),
        ))
    })
}

/// The frozen admission order over a request and the offer this connection
/// actually sent.
///
/// No request is [`AdmissionOutcome::NotRequested`]. Then
/// [`negotiate_offered`]: the gates, in [`AdmissionGates::evaluate`] order,
/// with "advertised" read from `sent`, and the negotiation, attributed to its
/// step. Then planning at [`TopologyGeneration::FIRST`] and the media policy.
/// No step runs after one that refused, and the result is never partial.
#[must_use]
pub fn admit_offered<P: OfferedRegionPolicy + ?Sized>(
    availability: Availability,
    policy: &P,
    sent: Option<&P::Offer>,
    requested: Option<&P::Request>,
) -> AdmissionOutcome<P::Plan, <P::Negotiated as NegotiationEvidence>::Carrier, P::Rejection> {
    let Some(requested) = requested else {
        return AdmissionOutcome::NotRequested;
    };
    let negotiated = match negotiate_offered(availability, policy, sent, requested) {
        Ok(negotiated) => negotiated,
        Err(reason) => return AdmissionOutcome::Degraded(reason),
    };
    let plan = match policy.plan_topology(requested, &negotiated, TopologyGeneration::FIRST) {
        Ok(plan) => plan,
        Err(source) => return degraded(AdmissionStage::Planning, source),
    };
    if let Err(source) = policy.check_media_policy(&plan) {
        return degraded(AdmissionStage::MediaPolicy, source);
    }
    AdmissionOutcome::Admitted {
        plan,
        carrier: negotiated.carrier(),
    }
}

/// The encoder a Pier's multi-monitor sessions will be admitted with, as
/// far as the Pier knows it before authentication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfferEncoder {
    /// The Pier has one native encoder that carries every output (the macOS
    /// Pier's `VideoToolbox`).
    Native,
    /// The request admission will use, resolved before the offer (the Linux
    /// Pier resolves `auto` from its configuration and qualification record).
    Resolved(EncoderRequest),
    /// The configured request; the Pier resolves `auto` for each session
    /// before admission (the Windows Pier: the adapter that owns a session's
    /// outputs is known only in the signed-in user's session, never in
    /// session 0 where the offer is built).
    PerSession(EncoderRequest),
}

impl OfferEncoder {
    /// Whether a multi-monitor plan can be served with this encoder.
    ///
    /// Multi-monitor admission plans only direct NVENC and `OpenH264`
    /// (the Linux Pier's `validate_uniform_exact_encoder_policy`, the
    /// Windows Pier's `encoder_admission`); Media Foundation and AV1 are
    /// refused there, so offering them would promise what admission
    /// refuses. An unresolved `auto` is servable only when the Pier
    /// resolves it per session.
    #[must_use]
    pub const fn serves_multi_monitor(self) -> bool {
        match self {
            Self::Native => true,
            Self::Resolved(request) => matches!(
                request,
                EncoderRequest::NativeNvenc | EncoderRequest::SoftwareH264
            ),
            Self::PerSession(request) => matches!(
                request,
                EncoderRequest::Auto | EncoderRequest::NativeNvenc | EncoderRequest::SoftwareH264
            ),
        }
    }
}

/// What decides a Pier's pre-authentication `multi_monitor_v1` offer.
///
/// Rotations and carriers stay the Pier's own: they are capabilities of its
/// outputs and its media path, not policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OfferPolicy {
    /// Carrier, operator switch and outputs. `offer_advertised` is ignored:
    /// it records this decision.
    pub gates: AdmissionGates,
    pub encoder: OfferEncoder,
    /// Most outputs this Pier can serve at once, when it can know that
    /// before authentication (configured heads, proven virtual outputs,
    /// concurrent captures). `None` for the Windows Pier, which cannot see
    /// the interactive desktop's outputs from session 0.
    pub host_capacity: Option<usize>,
    /// The operator's `platform.multi_monitor.max_monitors`, where the Pier
    /// has one.
    pub operator_ceiling: Option<u8>,
}

/// Why a Pier withholds its multi-monitor offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum OfferWithheld {
    /// A gate is closed (carrier, operator switch or outputs, in that order).
    Gate(GateClosed),
    /// The encoder multi-monitor sessions would use cannot serve them.
    Encoder(OfferEncoder),
    /// The ceilings leave no monitor to offer.
    NoMonitors,
}

impl fmt::Display for OfferWithheld {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Gate(gate) => gate.fmt(formatter),
            Self::Encoder(encoder) => write!(
                formatter,
                "the encoder multi-monitor sessions would use cannot serve them ({encoder:?})"
            ),
            Self::NoMonitors => formatter.write_str("the monitor ceiling is zero"),
        }
    }
}

impl std::error::Error for OfferWithheld {}

/// The `max_monitors` a Pier advertises, or why it advertises nothing.
///
/// The gates are checked in [`AdmissionGates::evaluate`]'s order, then the
/// encoder; the count is the least of the Pier's capacity, the operator's
/// ceiling and [`arcen_media::MAX_MULTI_MONITOR_COUNT`].
///
/// # Errors
///
/// Returns the first reason the offer is withheld.
pub fn offer_max_monitors(policy: &OfferPolicy) -> Result<u8, OfferWithheld> {
    AdmissionGates {
        offer_advertised: true,
        ..policy.gates
    }
    .evaluate()
    .map_err(OfferWithheld::Gate)?;
    if !policy.encoder.serves_multi_monitor() {
        return Err(OfferWithheld::Encoder(policy.encoder));
    }
    let protocol = u8::try_from(arcen_media::MAX_MULTI_MONITOR_COUNT).unwrap_or(u8::MAX);
    let capacity = policy.host_capacity.map_or(protocol, |capacity| {
        u8::try_from(capacity).unwrap_or(u8::MAX)
    });
    let max = protocol
        .min(capacity)
        .min(policy.operator_ceiling.unwrap_or(protocol));
    if max == 0 {
        return Err(OfferWithheld::NoMonitors);
    }
    Ok(max)
}

/// What a Pier that reads its outputs live learned about them before
/// authentication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreauthOutputs {
    /// The outputs could not be read where the offer is built. The Windows
    /// Pier's service cannot read the display topology while Windows shows
    /// its sign-in or lock screen (`QueryDisplayConfig` is refused with
    /// access denied), which is exactly when a remote-first sign-in arrives.
    Unreadable,
    /// The topology was read and lists this many outputs the Pier could
    /// serve.
    Read(usize),
}

/// What a Pier does with its multi-monitor offer, from [`PreauthOutputs`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreauthOutputsVerdict {
    /// The outputs were read and there are some: the offer stands.
    Advertise,
    /// The outputs are not known yet: they could not be read, or the Pier
    /// creates them for the session. The offer stands; the signed-in
    /// session reads them and admission degrades visibly when they cannot
    /// carry the requested layout.
    AdvertiseReadAfterSignIn,
    /// The topology was read and has no output this Pier could serve or
    /// create: the offer is withheld.
    Withhold,
}

/// Whether a Pier's pre-authentication output read lets its offer stand.
///
/// Only a topology that was read and found empty withholds the offer. A
/// read that failed says nothing about the outputs, so it must not cost
/// every remote-first sign-in its layout. `creates_outputs` is a Pier that
/// provisions its own outputs per session (an NVIDIA headless provider).
#[must_use]
pub const fn preauth_outputs_verdict(
    outputs: PreauthOutputs,
    creates_outputs: bool,
) -> PreauthOutputsVerdict {
    match outputs {
        PreauthOutputs::Read(0) if !creates_outputs => PreauthOutputsVerdict::Withhold,
        PreauthOutputs::Read(0) | PreauthOutputs::Unreadable => {
            PreauthOutputsVerdict::AdvertiseReadAfterSignIn
        }
        PreauthOutputs::Read(_) => PreauthOutputsVerdict::Advertise,
    }
}

/// The first pair of rectangles that share at least one pixel, as indices in
/// input order. Rectangles that only touch along an edge or corner do not
/// overlap. Arithmetic is widened to `i64` so extreme origins cannot wrap.
#[must_use]
pub fn first_overlap(rects: &[LayoutRect]) -> Option<(usize, usize)> {
    let span = |rect: &LayoutRect| {
        (
            i64::from(rect.x),
            i64::from(rect.y),
            i64::from(rect.x) + i64::from(rect.width),
            i64::from(rect.y) + i64::from(rect.height),
        )
    };
    for (first, a) in rects.iter().enumerate() {
        let (ax, ay, ar, ab) = span(a);
        for (offset, b) in rects[first + 1..].iter().enumerate() {
            let (bx, by, br, bb) = span(b);
            if ax < br && bx < ar && ay < bb && by < ab {
                return Some((first, first + 1 + offset));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::{
        AdmissionGates, AdmissionOutcome, AdmissionRejection, AdmissionStage, CarrierMismatch,
        DegradeReason, GateClosed, admit, first_overlap, select_carrier,
    };

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Carrier {
        Muxed,
        PerRegion,
    }

    fn rect(x: i32, y: i32, width: u32, height: u32) -> arcen_media::LayoutRect {
        arcen_media::LayoutRect::new(x, y, width, height).expect("valid rect")
    }

    #[test]
    fn first_overlap_finds_shared_pixels_in_index_order() {
        let r = |x, y| rect(x, y, 1920, 1080);
        assert_eq!(first_overlap(&[r(0, 0), r(1000, 0)]), Some((0, 1)));
        assert_eq!(first_overlap(&[r(0, 0), r(0, 0)]), Some((0, 1)));
        assert_eq!(first_overlap(&[r(0, 0), r(1919, 1079)]), Some((0, 1)));
        assert_eq!(
            first_overlap(&[r(5000, 0), r(0, 0), r(100, 100)]),
            Some((1, 2))
        );
        assert_eq!(
            first_overlap(&[rect(0, 0, 1920, 1080), rect(100, 100, 10, 10)]),
            Some((0, 1))
        );
        assert_eq!(first_overlap(&[r(-1920, 0), r(-1000, 0)]), Some((0, 1)));
    }

    #[test]
    fn first_overlap_ignores_edge_and_corner_contact() {
        let r = |x, y| rect(x, y, 1920, 1080);
        assert_eq!(first_overlap(&[r(0, 0), r(1920, 0)]), None);
        assert_eq!(first_overlap(&[r(-1920, 0), r(0, 0)]), None);
        assert_eq!(first_overlap(&[r(0, 0), r(0, 1080)]), None);
        assert_eq!(first_overlap(&[r(0, 0), r(1920, 1080)]), None);
        assert_eq!(first_overlap(&[]), None);
    }

    #[test]
    fn a_degrade_becomes_the_host_reason_with_only_the_gate_worded_by_the_host() {
        let worded = |gate: GateClosed| format!("host words {gate:?}");
        assert_eq!(
            DegradeReason::<String>::Gate(GateClosed::NotAdvertised).into_host_reason(worded),
            "host words NotAdvertised"
        );
        let refused = DegradeReason::Rejected(AdmissionRejection {
            stage: AdmissionStage::Planning,
            source: "no head for it".to_owned(),
        });
        assert_eq!(refused.into_host_reason(worded), "no head for it");
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Request {
        regions: usize,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Plan {
        regions: usize,
        carrier: Carrier,
    }

    #[derive(Debug, Default)]
    struct Steps {
        ran: RefCell<Vec<&'static str>>,
    }

    impl Steps {
        fn note(&self, step: &'static str) {
            self.ran.borrow_mut().push(step);
        }

        fn ran(&self) -> Vec<&'static str> {
            self.ran.borrow().clone()
        }
    }

    fn run(
        gates: AdmissionGates,
        requested: Option<Request>,
        reject: Option<AdmissionRejection<&'static str>>,
    ) -> (Steps, AdmissionOutcome<Plan, Carrier, &'static str>) {
        let steps = Steps::default();
        let outcome = admit(
            gates,
            requested,
            |_request| {
                steps.note("select");
                match reject {
                    Some(rejection) if rejection.stage == AdmissionStage::Carrier => Err(rejection),
                    _ => Ok(Carrier::Muxed),
                }
            },
            |request, carrier| {
                steps.note("plan");
                match reject {
                    Some(rejection) if rejection.stage != AdmissionStage::Carrier => Err(rejection),
                    _ => Ok(Plan {
                        regions: request.regions,
                        carrier: *carrier,
                    }),
                }
            },
        );
        (steps, outcome)
    }

    #[test]
    fn no_request_leaves_legacy_behaviour_completely_unchanged() {
        let (steps, outcome) = run(AdmissionGates::OPEN, None, None);
        assert_eq!(outcome, AdmissionOutcome::NotRequested);
        assert!(!outcome.is_admitted());
        assert!(outcome.degrade_reason().is_none());
        assert!(steps.ran().is_empty());
    }

    #[test]
    fn every_gate_is_checked_in_its_frozen_order_before_any_host_step() {
        let cases = [
            (AdmissionGates::CLOSED, GateClosed::CarrierNotReady),
            (
                AdmissionGates {
                    carrier_ready: true,
                    ..AdmissionGates::CLOSED
                },
                GateClosed::OperatorDisabled,
            ),
            (
                AdmissionGates {
                    carrier_ready: true,
                    operator_enabled: true,
                    ..AdmissionGates::CLOSED
                },
                GateClosed::NoInventoryAvailable,
            ),
            (
                AdmissionGates {
                    offer_advertised: false,
                    ..AdmissionGates::OPEN
                },
                GateClosed::NotAdvertised,
            ),
        ];
        for (gates, expected) in cases {
            let (steps, outcome) = run(gates, Some(Request { regions: 2 }), None);
            assert_eq!(
                outcome,
                AdmissionOutcome::Degraded(DegradeReason::Gate(expected))
            );
            assert_eq!(
                outcome.degrade_reason().and_then(DegradeReason::gate),
                Some(expected)
            );
            assert!(
                steps.ran().is_empty(),
                "no host step runs while a gate is closed"
            );
        }
    }

    #[test]
    fn the_carrier_gate_outranks_every_operator_choice() {
        let gates = AdmissionGates {
            carrier_ready: false,
            ..AdmissionGates::OPEN
        };
        let (_steps, outcome) = run(gates, Some(Request { regions: 4 }), None);
        assert_eq!(
            outcome.degrade_reason().and_then(DegradeReason::gate),
            Some(GateClosed::CarrierNotReady)
        );
    }

    #[test]
    fn an_open_gate_set_plans_the_request_atomically() {
        let (steps, outcome) = run(AdmissionGates::OPEN, Some(Request { regions: 3 }), None);
        assert!(outcome.is_admitted());
        assert_eq!(steps.ran(), ["select", "plan"]);
        assert_eq!(
            outcome.into_admitted(),
            Some((
                Plan {
                    regions: 3,
                    carrier: Carrier::Muxed,
                },
                Carrier::Muxed
            ))
        );
    }

    #[test]
    fn a_carrier_rejection_never_reaches_planning() {
        let rejection = AdmissionRejection::new(AdmissionStage::Carrier, "no common carrier");
        let (steps, outcome) = run(
            AdmissionGates::OPEN,
            Some(Request { regions: 2 }),
            Some(rejection),
        );
        assert_eq!(
            outcome,
            AdmissionOutcome::Degraded(DegradeReason::Rejected(rejection))
        );
        assert_eq!(steps.ran(), ["select"]);
        let reason = outcome.degrade_reason().expect("degraded");
        assert_eq!(reason.stage(), Some(AdmissionStage::Carrier));
        assert_eq!(reason.source(), Some(&"no common carrier"));
        assert_eq!(reason.gate(), None);
    }

    #[test]
    fn every_host_step_keeps_its_own_attribution() {
        for stage in [
            AdmissionStage::Offer,
            AdmissionStage::Request,
            AdmissionStage::Planning,
            AdmissionStage::MediaPolicy,
        ] {
            let rejection = AdmissionRejection::new(stage, "host refused");
            let (steps, outcome) = run(
                AdmissionGates::OPEN,
                Some(Request { regions: 2 }),
                Some(rejection),
            );
            assert_eq!(steps.ran(), ["select", "plan"]);
            let reason = outcome.degrade_reason().expect("degraded");
            assert_eq!(reason.stage(), Some(stage));
            assert_eq!(reason.source(), Some(&"host refused"));
            assert!(reason.to_string().contains("host refused"));
            assert!(outcome.into_admitted().is_none());
        }
    }

    #[test]
    fn advertising_needs_the_carrier_operator_and_inventory_gates_but_not_the_offer_record() {
        assert!(!AdmissionGates::CLOSED.may_advertise());
        assert!(AdmissionGates::OPEN.may_advertise());
        assert!(
            AdmissionGates {
                offer_advertised: false,
                ..AdmissionGates::OPEN
            }
            .may_advertise(),
            "the offer record is the result of advertising, not a precondition"
        );
        for closed in [
            AdmissionGates {
                carrier_ready: false,
                ..AdmissionGates::OPEN
            },
            AdmissionGates {
                operator_enabled: false,
                ..AdmissionGates::OPEN
            },
            AdmissionGates {
                inventory_available: false,
                ..AdmissionGates::OPEN
            },
        ] {
            assert!(!closed.may_advertise());
        }
        assert_eq!(AdmissionGates::default(), AdmissionGates::CLOSED);
    }

    #[test]
    fn carrier_selection_follows_host_preference_deterministically() {
        assert_eq!(
            select_carrier(
                &[Carrier::Muxed, Carrier::PerRegion],
                &[Carrier::PerRegion, Carrier::Muxed]
            ),
            Ok(Carrier::Muxed)
        );
        assert_eq!(
            select_carrier(
                &[Carrier::PerRegion, Carrier::Muxed],
                &[Carrier::Muxed, Carrier::PerRegion]
            ),
            Ok(Carrier::PerRegion)
        );
        assert_eq!(
            select_carrier(&[Carrier::Muxed], &[Carrier::PerRegion]),
            Err(CarrierMismatch::NoCommonCarrier)
        );
        assert_eq!(
            select_carrier::<Carrier>(&[], &[Carrier::Muxed]),
            Err(CarrierMismatch::HostOffersNone)
        );
        assert_eq!(
            select_carrier(&[Carrier::Muxed], &[]),
            Err(CarrierMismatch::ClientSupportsNone)
        );
    }

    #[test]
    fn degrade_reasons_convert_from_both_halves() {
        let gate: DegradeReason<&str> = GateClosed::NotAdvertised.into();
        assert_eq!(gate.gate(), Some(GateClosed::NotAdvertised));
        assert!(gate.to_string().contains("never advertised"));

        let rejection: DegradeReason<&str> =
            AdmissionRejection::new(AdmissionStage::Planning, "no head").into();
        assert_eq!(rejection.stage(), Some(AdmissionStage::Planning));
        assert!(rejection.to_string().contains("planning"));
    }
}

#[cfg(test)]
mod offer_tests {
    use arcen_media::video::EncoderRequest;

    use super::{
        AdmissionGates, GateClosed, OfferEncoder, OfferPolicy, OfferWithheld, offer_max_monitors,
    };

    const ALL: [EncoderRequest; 5] = [
        EncoderRequest::Auto,
        EncoderRequest::NativeNvenc,
        EncoderRequest::MediaFoundationHardware,
        EncoderRequest::SoftwareH264,
        EncoderRequest::SoftwareAv1,
    ];

    fn policy(encoder: OfferEncoder) -> OfferPolicy {
        OfferPolicy {
            gates: AdmissionGates::OPEN,
            encoder,
            host_capacity: None,
            operator_ceiling: None,
        }
    }

    #[test]
    fn gates_close_the_offer_in_admission_order() {
        let mut closed = policy(OfferEncoder::Native);
        closed.gates = AdmissionGates::CLOSED;
        assert_eq!(
            offer_max_monitors(&closed),
            Err(OfferWithheld::Gate(GateClosed::CarrierNotReady))
        );
        closed.gates.carrier_ready = true;
        assert_eq!(
            offer_max_monitors(&closed),
            Err(OfferWithheld::Gate(GateClosed::OperatorDisabled))
        );
        closed.gates.operator_enabled = true;
        assert_eq!(
            offer_max_monitors(&closed),
            Err(OfferWithheld::Gate(GateClosed::NoInventoryAvailable))
        );
        closed.gates.inventory_available = true;
        assert_eq!(offer_max_monitors(&closed), Ok(4));
    }

    #[test]
    fn only_encoders_admission_plans_are_offered() {
        for request in ALL {
            let resolved = offer_max_monitors(&policy(OfferEncoder::Resolved(request)));
            let per_session = offer_max_monitors(&policy(OfferEncoder::PerSession(request)));
            match request {
                EncoderRequest::NativeNvenc | EncoderRequest::SoftwareH264 => {
                    assert_eq!(resolved, Ok(4));
                    assert_eq!(per_session, Ok(4));
                }
                EncoderRequest::Auto => {
                    assert_eq!(
                        resolved,
                        Err(OfferWithheld::Encoder(OfferEncoder::Resolved(request)))
                    );
                    assert_eq!(per_session, Ok(4));
                }
                EncoderRequest::MediaFoundationHardware | EncoderRequest::SoftwareAv1 => {
                    assert!(resolved.is_err() && per_session.is_err(), "{request:?}");
                }
            }
        }
        assert_eq!(offer_max_monitors(&policy(OfferEncoder::Native)), Ok(4));
    }

    #[test]
    fn the_least_ceiling_wins_and_zero_withholds() {
        let mut ceilings = policy(OfferEncoder::Native);
        for (capacity, operator, expected) in [
            (None, None, Ok(4)),
            (Some(1), None, Ok(1)),
            (Some(3), Some(2), Ok(2)),
            (Some(9), None, Ok(4)),
            (None, Some(9), Ok(4)),
            (None, Some(0), Err(OfferWithheld::NoMonitors)),
            (Some(0), None, Err(OfferWithheld::NoMonitors)),
        ] {
            ceilings.host_capacity = capacity;
            ceilings.operator_ceiling = operator;
            assert_eq!(
                offer_max_monitors(&ceilings),
                expected,
                "{capacity:?} {operator:?}"
            );
        }
    }

    #[test]
    fn only_a_topology_read_and_found_empty_withholds_the_offer() {
        use super::{PreauthOutputs, PreauthOutputsVerdict, preauth_outputs_verdict};
        for creates_outputs in [false, true] {
            assert_eq!(
                preauth_outputs_verdict(PreauthOutputs::Unreadable, creates_outputs),
                PreauthOutputsVerdict::AdvertiseReadAfterSignIn,
                "an unreadable topology never withholds ({creates_outputs})"
            );
            assert_eq!(
                preauth_outputs_verdict(PreauthOutputs::Read(2), creates_outputs),
                PreauthOutputsVerdict::Advertise
            );
        }
        assert_eq!(
            preauth_outputs_verdict(PreauthOutputs::Read(0), false),
            PreauthOutputsVerdict::Withhold
        );
        assert_eq!(
            preauth_outputs_verdict(PreauthOutputs::Read(0), true),
            PreauthOutputsVerdict::AdvertiseReadAfterSignIn
        );
    }
}

#[cfg(test)]
mod offered_region_tests {
    use std::cell::RefCell;

    use arcen_media::TopologyGeneration;

    use super::{
        AdmissionOutcome, AdmissionStage, Availability, DegradeReason, GateClosed,
        NegotiationEvidence, NegotiationStage, OfferedRegionPolicy, admit_offered,
        negotiate_offered,
    };

    const OPEN: Availability = Availability {
        carrier_ready: true,
        operator_enabled: true,
        inventory_available: true,
    };

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Carrier {
        Muxed,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Refusal {
        Offer,
        Carrier,
        Request,
        Planning,
        MediaPolicy,
    }

    /// The offer a connection sent; the driver only hands it back.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct SentOffer;

    /// Stands in for a Pier's wire request sidecar.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Request {
        regions: usize,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Negotiated {
        regions: usize,
    }

    impl NegotiationEvidence for Negotiated {
        type Carrier = Carrier;

        fn carrier(&self) -> Carrier {
            Carrier::Muxed
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Failed(AdmissionStage);

    impl NegotiationStage for Failed {
        fn stage(&self) -> AdmissionStage {
            self.0
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Plan {
        regions: usize,
        generation: u64,
    }

    #[derive(Debug, Default)]
    struct Policy {
        refuse: Option<Refusal>,
        steps: RefCell<Vec<&'static str>>,
    }

    impl Policy {
        fn refusing(refusal: Refusal) -> Self {
            Self {
                refuse: Some(refusal),
                steps: RefCell::new(Vec::new()),
            }
        }

        fn note(&self, step: &'static str) {
            self.steps.borrow_mut().push(step);
        }

        fn steps(&self) -> Vec<&'static str> {
            self.steps.borrow().clone()
        }
    }

    impl OfferedRegionPolicy for Policy {
        type Offer = SentOffer;
        type Request = Request;
        type Negotiated = Negotiated;
        type Failure = Failed;
        type Plan = Plan;
        type Rejection = Refusal;

        fn negotiate(&self, _offer: &SentOffer, requested: &Request) -> Result<Negotiated, Failed> {
            self.note("negotiate");
            match self.refuse {
                Some(Refusal::Offer) => Err(Failed(AdmissionStage::Offer)),
                Some(Refusal::Carrier) => Err(Failed(AdmissionStage::Carrier)),
                Some(Refusal::Request) => Err(Failed(AdmissionStage::Request)),
                _ => Ok(Negotiated {
                    regions: requested.regions,
                }),
            }
        }

        fn negotiation_rejection(&self, failure: Failed) -> Refusal {
            match failure.0 {
                AdmissionStage::Offer => Refusal::Offer,
                AdmissionStage::Carrier => Refusal::Carrier,
                _ => Refusal::Request,
            }
        }

        fn plan_topology(
            &self,
            _requested: &Request,
            negotiated: &Negotiated,
            generation: TopologyGeneration,
        ) -> Result<Plan, Refusal> {
            self.note("planning");
            if self.refuse == Some(Refusal::Planning) {
                return Err(Refusal::Planning);
            }
            Ok(Plan {
                regions: negotiated.regions,
                generation: generation.get(),
            })
        }

        fn check_media_policy(&self, _plan: &Plan) -> Result<(), Refusal> {
            self.note("media policy");
            if self.refuse == Some(Refusal::MediaPolicy) {
                return Err(Refusal::MediaPolicy);
            }
            Ok(())
        }
    }

    #[test]
    fn no_request_runs_no_step_at_all() {
        let policy = Policy::default();
        assert_eq!(
            admit_offered(OPEN, &policy, Some(&SentOffer), None),
            AdmissionOutcome::NotRequested
        );
        assert!(policy.steps().is_empty());
    }

    #[test]
    fn a_closed_gate_runs_no_step_and_reports_the_first_closed_gate() {
        let policy = Policy::default();
        let outcome = admit_offered(
            Availability {
                operator_enabled: false,
                ..OPEN
            },
            &policy,
            None,
            Some(&Request { regions: 1 }),
        );
        assert_eq!(
            outcome.degrade_reason().and_then(DegradeReason::gate),
            Some(GateClosed::OperatorDisabled)
        );
        assert!(policy.steps().is_empty());
    }

    #[test]
    fn advertised_is_whether_an_offer_was_sent() {
        let policy = Policy::default();
        let outcome = admit_offered(OPEN, &policy, None, Some(&Request { regions: 1 }));
        assert_eq!(
            outcome.degrade_reason().and_then(DegradeReason::gate),
            Some(GateClosed::NotAdvertised)
        );
        assert!(policy.steps().is_empty());
    }

    #[test]
    fn every_step_runs_in_the_frozen_order_and_stamps_the_first_generation() {
        let policy = Policy::default();
        let outcome = admit_offered(
            OPEN,
            &policy,
            Some(&SentOffer),
            Some(&Request { regions: 2 }),
        );
        assert_eq!(
            outcome,
            AdmissionOutcome::Admitted {
                plan: Plan {
                    regions: 2,
                    generation: TopologyGeneration::FIRST.get(),
                },
                carrier: Carrier::Muxed,
            }
        );
        assert_eq!(
            policy.steps(),
            vec!["negotiate", "planning", "media policy"]
        );
    }

    #[test]
    fn negotiating_alone_plans_nothing_and_refuses_as_admission_would() {
        let policy = Policy::default();
        assert_eq!(
            negotiate_offered(OPEN, &policy, Some(&SentOffer), &Request { regions: 2 }),
            Ok(Negotiated { regions: 2 })
        );
        assert_eq!(policy.steps(), vec!["negotiate"]);
        let refusing = Policy::refusing(Refusal::Offer);
        let refused = negotiate_offered(OPEN, &refusing, Some(&SentOffer), &Request { regions: 2 })
            .expect_err("refused");
        assert_eq!(
            Some(&refused),
            admit_offered(
                OPEN,
                &refusing,
                Some(&SentOffer),
                Some(&Request { regions: 2 })
            )
            .degrade_reason()
        );
        let unsent = Policy::default();
        assert_eq!(
            negotiate_offered(OPEN, &unsent, None, &Request { regions: 2 }),
            Err(DegradeReason::Gate(GateClosed::NotAdvertised))
        );
        assert!(unsent.steps().is_empty());
    }

    #[test]
    fn each_step_stops_the_order_and_is_attributed_to_its_own_stage() {
        for (refusal, stage, ran) in [
            (Refusal::Offer, AdmissionStage::Offer, vec!["negotiate"]),
            (Refusal::Carrier, AdmissionStage::Carrier, vec!["negotiate"]),
            (Refusal::Request, AdmissionStage::Request, vec!["negotiate"]),
            (
                Refusal::Planning,
                AdmissionStage::Planning,
                vec!["negotiate", "planning"],
            ),
            (
                Refusal::MediaPolicy,
                AdmissionStage::MediaPolicy,
                vec!["negotiate", "planning", "media policy"],
            ),
        ] {
            let policy = Policy::refusing(refusal);
            let outcome = admit_offered(
                OPEN,
                &policy,
                Some(&SentOffer),
                Some(&Request { regions: 1 }),
            );
            let reason = outcome.degrade_reason().expect("degraded");
            assert_eq!(reason.stage(), Some(stage));
            assert_eq!(reason.source(), Some(&refusal));
            assert_eq!(policy.steps(), ran, "steps after {stage} must not run");
        }
    }
}
