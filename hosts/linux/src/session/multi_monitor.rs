// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Pre-auth `multi_monitor_v1` capability offer and post-auth admission
//! gating.
//!
//! This module is the only place that decides whether this host advertises
//! `multi_monitor_v1` before authentication and whether an authenticated
//! client's requested topology is admitted. It never starts an X server or a
//! capenc child; it only produces a typed decision that `net::server` logs
//! and, once the decision is [`MultiMonitorOutcome::Planned`], acts on by
//! spawning a per-monitor capenc supervisor and a
//! session-launcher-generated multi-head dedicated Xorg.
//!
//! Two independent gates must both be open before this host ever advertises
//! or admits `multi_monitor_v1`:
//!
//! - **Operator gate** ([`MultiMonitorGate::advertise_enabled`] plus a
//!   non-empty configured head inventory): the explicit config/CLI opt-in
//!   this tranche's task requires.
//! - **Carrier gate** ([`crate::media::multi_capenc::MULTI_MONITOR_CARRIER_READY`]):
//!   a hardcoded `true` constant now that the capenc supervisor, generated
//!   multi-head Xorg config, RandR verification, and `MonitorMux` transport
//!   wiring are all complete — the operator gate above is the sole
//!   remaining production safety switch.
//!
//! Legacy/default behavior (no offer, no request, existing single-primary /
//! `match_layout` degrade in `session::auth`) is completely unaffected: this
//! module only adds a new, additive decision path that a caller must opt
//! into, and it can never make session establishment less safe than today,
//! only refuse to enable the new one.

use arcen_media::video::ResolvedMediaPlan;
use arcen_media::{
    negotiate_regions, MediaContractError, NegotiatedRegions, NegotiationFailure,
    RegionMediaRoster, RequestedMonitorTopology, SessionMonitorId, TopologyGeneration,
};
use arcen_outputs::admission::{
    admit_offered, offer_max_monitors, AdmissionGates, AdmissionOutcome, Availability, GateClosed,
    OfferEncoder, OfferPolicy, OfferedRegionPolicy,
};
use arcen_outputs::applied::{
    assemble_applied_regions, AppliedRegion, AppliedRegionAssembler, OriginTranslation,
    RegionReason, RegionReasons,
};
use arcen_protocol::messages::{
    AppliedMonitorDescriptorMsg, AppliedMonitorTopologyMsg, AuthMultiMonitorOfferMsg,
    AuthMultiMonitorRequestMsg, ClientDisplayId, ClientDisplayIdError, MultiMonitorCarrierMsg,
    MultiMonitorValidationError, RotationMsg, ServerMultiMonitorMsg, TopologyBackendKindMsg,
};
use arcen_session::session_setup::SetupRefusal;
use thiserror::Error;

use crate::config::LinuxMultiMonitorConfig;
use crate::display::topology::{
    self, HeadCapability, HeadInventory, LinuxMonitorPlan, LinuxTopologyBackend,
    LinuxTopologyError, LinuxTopologyPlan,
};
use crate::media::capenc::EncoderSelection;
use crate::media::multi_capenc::{
    validate_uniform_exact_encoder_policy, MultiCapencConfigError, MULTI_MONITOR_CARRIER_READY,
};

/// Reliable carrier this Linux tranche advertises once its carrier gate
/// opens: `MuxedReliableStream` (Carrier A) multiplexes every applied
/// monitor's tagged `VideoHeader` frames onto the session's one existing
/// reliable transport stream via `session::monitor_mux::MonitorMux`. This is
/// independent of the capenc *process* model: `media::multi_capenc` still
/// runs one dedicated `capenc` child per monitor for capture isolation, but
/// their encoded output is multiplexed at the wire-frame level onto a single
/// stream rather than opened as one transport stream per monitor
/// (`PerMonitorReliableStream`, Carrier B), which this Linux tranche does
/// not select.
const OFFERED_CARRIERS: [MultiMonitorCarrierMsg; 1] = [MultiMonitorCarrierMsg::MuxedReliableStream];

/// Operator-facing gate for `multi_monitor_v1`. `advertise_enabled: false`
/// disables the feature; otherwise a usable configured or discovered
/// `inventory` is required before this host advertises multi-monitor support.
/// `encoder` carries this host's configured/resolved
/// `video.encoder` policy so [`build_offer`] and
/// [`admit_requested_topology`] can apply the same fail-closed
/// encoder-admission contract `media::multi_capenc` already enforces later
/// (post-Xorg-commit, pre-spawn) — but earlier still, before this host ever
/// advertises the capability or commits a dedicated Xorg for an admitted
/// request.
#[derive(Debug, Clone, Default)]
pub struct MultiMonitorGate {
    /// Config/CLI advertisement switch. `false` is an administrator off switch.
    pub advertise_enabled: bool,
    /// Configured/discovered NVIDIA head inventory. `None`/empty means no
    /// heads are available to plan against regardless of `advertise_enabled`.
    pub inventory: Option<HeadInventory>,
    /// This host's resolved `video.encoder` policy. `Auto` (the type
    /// default), `MediaFoundationHardware` and `SoftwareAv1` withhold the offer
    /// outright ([`build_offer`]); `NativeNvenc` and `SoftwareH264` are otherwise
    /// admitted, with `SoftwareH264` additionally re-checked against the
    /// planned topology's exact geometry at admission time (see
    /// [`LinuxRegionAdmission::check_media_policy`]).
    pub encoder: EncoderSelection,
    /// Set on a Pier serving headless Wayland sessions: the topology is
    /// served by compositor virtual outputs instead of NVIDIA heads, and
    /// [`Self::inventory`] is unused.
    pub virtual_outputs: Option<VirtualOutputGate>,
    /// Set on a Pier that joins the console (ADR 0025 §6): the plan is laid
    /// on the console's own outputs while the Deck is attached
    /// ([`LinuxTopologyBackend::ConsoleOutputs`]); [`Self::inventory`] (the
    /// GPU's heads) bounds the offer.
    pub console: bool,
    /// The operator's `multi_monitor.max_monitors`: the offer never
    /// exceeds it, whatever the heads or virtual outputs allow.
    pub operator_ceiling: Option<u8>,
}

/// What a Wayland Pier can serve as virtual outputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualOutputGate {
    /// Most outputs one session serves: the compositor's output mode, the
    /// qualification record's proven concurrent outputs and the shared
    /// roster bound, whichever is least.
    pub max_outputs: usize,
    /// How the compositor provides outputs.
    pub mode: arcen_session::wayland_outputs::VirtualOutputMode,
}

impl VirtualOutputGate {
    /// The gate for a compositor in `mode` on a host whose record proved
    /// `proven_outputs` concurrent outputs.
    #[must_use]
    pub fn new(
        mode: arcen_session::wayland_outputs::VirtualOutputMode,
        proven_outputs: usize,
    ) -> Self {
        Self {
            max_outputs: mode
                .max_outputs()
                .min(proven_outputs)
                .min(arcen_media::MAX_MULTI_MONITOR_COUNT),
            mode,
        }
    }

    /// Whether this gate serves more than one output.
    #[must_use]
    pub const fn serves_several(&self) -> bool {
        self.max_outputs >= 2
    }
}

impl MultiMonitorGate {
    /// The fully disabled gate.
    #[must_use]
    pub const fn disabled() -> Self {
        Self {
            advertise_enabled: false,
            inventory: None,
            encoder: EncoderSelection::Auto,
            virtual_outputs: None,
            console: false,
            operator_ceiling: None,
        }
    }

    /// The gate of a Pier joining the console: the configured or
    /// discovered heads bound the offer, and an admitted plan is laid on
    /// the console's own outputs.
    ///
    /// # Errors
    ///
    /// As [`Self::from_config`].
    pub fn console(
        config: &LinuxMultiMonitorConfig,
        encoder: EncoderSelection,
    ) -> Result<Self, LinuxTopologyError> {
        Self::from_config(config, encoder).map(|gate| Self {
            console: gate.advertise_enabled,
            ..gate
        })
    }

    /// The gate of a Pier serving headless Wayland sessions: the operator's
    /// switch, the encoder policy, and what the compositor and the
    /// qualification record prove. `virtual_outputs` `None` (no valid
    /// record) withholds the offer.
    #[must_use]
    pub const fn wayland(
        config: &LinuxMultiMonitorConfig,
        encoder: EncoderSelection,
        virtual_outputs: Option<VirtualOutputGate>,
    ) -> Self {
        Self {
            advertise_enabled: config.advertise_enabled,
            inventory: None,
            encoder,
            virtual_outputs,
            console: false,
            operator_ceiling: config.max_monitors,
        }
    }

    /// Whether anything is available to plan against: NVIDIA heads, or
    /// several proven virtual outputs.
    fn has_outputs(&self) -> bool {
        match self.virtual_outputs {
            Some(gate) => gate.serves_several(),
            None => self.usable_inventory().is_some(),
        }
    }

    /// The `(max_monitors, supported_rotations)` this gate declares: what
    /// the host can serve, within the operator's ceiling.
    fn advertised(&self) -> Option<(u8, Vec<RotationMsg>)> {
        let (max, rotations) = self.host_capability()?;
        Some((max.min(self.operator_ceiling.unwrap_or(max)), rotations))
    }

    /// The `(max_monitors, supported_rotations)` the host itself can serve.
    fn host_capability(&self) -> Option<(u8, Vec<RotationMsg>)> {
        match self.virtual_outputs {
            // Mutter accepts a transform on a virtual monitor, but what its
            // stream then carries is unproven, so virtual outputs are not
            // rotated.
            Some(gate) => gate
                .serves_several()
                .then(|| u8::try_from(gate.max_outputs).ok())
                .flatten()
                .map(|max| (max, vec![RotationMsg::Degrees0])),
            None => advertised_capability(self.usable_inventory()?),
        }
    }

    /// Builds an operator gate from the validated `[platform.multi_monitor]`
    /// config section and this host's configured `video.encoder` policy.
    ///
    /// Every configured head is treated as rotation-capable
    /// ([`HeadCapability::new`]): this tranche has no per-head rotation
    /// discovery yet (a roadmap item in `hosts/linux/ARCHITECTURE.md`,
    /// "Deferred / roadmap"), so a conservative "assume full rotation
    /// support" default is used rather than inventing an unvalidated
    /// per-head config schema this tranche cannot yet back with real
    /// discovery.
    ///
    /// # Errors
    ///
    /// Returns the underlying [`LinuxTopologyError`] when advertisement is
    /// enabled but the configured head roster itself is invalid (duplicate
    /// or unrecognized head token), so a caller can log a clear
    /// configuration diagnostic and fall back to the safe disabled gate
    /// rather than silently accepting a broken roster. In practice this
    /// should already be unreachable in production: `cli::parse` now builds
    /// and rejects an invalid `HeadInventory` at config-load/CLI-parse time
    /// (`validate-config` fails closed), so this constructor should only
    /// ever see an already-valid roster; it is kept fallible regardless,
    /// since this is the only place that actually builds the inventory this
    /// gate carries.
    pub fn from_config(
        config: &LinuxMultiMonitorConfig,
        encoder: EncoderSelection,
    ) -> Result<Self, LinuxTopologyError> {
        if !config.advertise_enabled {
            return Ok(Self::disabled());
        }
        if config.heads.is_empty() {
            return Ok(Self {
                advertise_enabled: true,
                inventory: None,
                encoder,
                virtual_outputs: None,
                console: false,
                operator_ceiling: config.max_monitors,
            });
        }
        let heads = config
            .heads
            .iter()
            .cloned()
            .map(HeadCapability::new)
            .collect();
        let inventory = HeadInventory::new(heads)?;
        Ok(Self {
            advertise_enabled: true,
            inventory: Some(inventory),
            encoder,
            virtual_outputs: None,
            console: false,
            operator_ceiling: config.max_monitors,
        })
    }

    fn usable_inventory(&self) -> Option<&HeadInventory> {
        self.inventory
            .as_ref()
            .filter(|inventory| !inventory.is_empty())
    }
}

/// Outcome of admitting an authenticated client's requested `multi_monitor_v1`
/// topology (if any) against this host's gate and head inventory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MultiMonitorOutcome {
    /// The client did not send a `multi_monitor_v1` requested topology;
    /// today's legacy/default single-primary (or windowed / `match_layout`)
    /// behavior in `session::auth` applies completely unchanged.
    NotRequested,
    /// There is no plan for the requested topology. The reason distinguishes
    /// legacy single-primary fallback from a terminal setup refusal.
    Degraded(MultiMonitorDegradeReason),
    /// The requested topology, or on Xorg its closest fit when the whole
    /// layout cannot be planned (`plan_closest_fit_within`; the Deck names
    /// the monitors left out), was planned whole onto this host's
    /// configured head inventory, using `carrier` — the host-selected
    /// element of the client/host common carrier intersection computed via
    /// [`arcen_media::negotiate_regions`] — as the carrier this
    /// session applies. Reaching this variant already required the carrier
    /// gate to be open, so `net::server` acts on it: spawning a per-monitor
    /// capenc supervisor, a session-launcher-generated multi-head dedicated
    /// Xorg, and the `MonitorMux`-based transport this `carrier` names.
    Planned {
        plan: LinuxTopologyPlan,
        carrier: MultiMonitorCarrierMsg,
    },
}

impl MultiMonitorOutcome {
    /// Refuses layouts with no viable plan, without treating a successful
    /// closest fit or the legacy gate and negotiation paths as a refusal.
    #[must_use]
    pub fn setup_refusal(&self) -> Option<SetupRefusal> {
        let Self::Degraded(reason) = self else {
            return None;
        };
        match reason {
            MultiMonitorDegradeReason::PlanningFailed(_)
            | MultiMonitorDegradeReason::EncoderPolicyRejected(_) => {
                Some(SetupRefusal::multi_monitor(reason))
            }
            _ => None,
        }
    }

    /// Extracts this outcome's committed plan/carrier pair, or `None` for
    /// every non-[`Self::Planned`] outcome (`NotRequested`, or `Degraded` for
    /// any reason — including the operator's own gate staying off, this
    /// host's default).
    ///
    /// Consumed by `net::server`'s session-creation path to thread a
    /// [`Self::Planned`] outcome's plan/carrier into
    /// [`crate::session::lifecycle::SessionRegistry::acquire`], so it can be
    /// committed once at `Create` time and persist unchanged across
    /// reconnects (a reconnecting attempt's freshly recomputed outcome is
    /// discarded in favor of the original `Create`'s stored plan).
    #[must_use]
    pub fn into_planned(self) -> Option<(LinuxTopologyPlan, MultiMonitorCarrierMsg)> {
        match self {
            Self::Planned { plan, carrier } => Some((plan, carrier)),
            Self::NotRequested | Self::Degraded(_) => None,
        }
    }
}

/// Names this host's own degrade reason for every shared gate and every
/// host-typed refusal the shared admission driver can produce.
///
/// This is the whole of the translation between
/// [`arcen_outputs::admission`]'s host-independent outcome and this host's
/// public one: the gate order, the stage attribution, and the atomic-degrade
/// rule are the shared crate's, while the operator-facing wording stays here.
impl From<SharedAdmissionOutcome> for MultiMonitorOutcome {
    fn from(outcome: SharedAdmissionOutcome) -> Self {
        match outcome {
            AdmissionOutcome::NotRequested => Self::NotRequested,
            AdmissionOutcome::Degraded(reason) => {
                Self::Degraded(reason.into_host_reason(|gate| match gate {
                    GateClosed::CarrierNotReady => MultiMonitorDegradeReason::CarrierNotYetEnabled,
                    GateClosed::OperatorDisabled => MultiMonitorDegradeReason::GateDisabled,
                    GateClosed::NoInventoryAvailable => {
                        MultiMonitorDegradeReason::NoInventoryConfigured
                    }
                    GateClosed::NotAdvertised => MultiMonitorDegradeReason::NotAdvertised,
                    // `GateClosed` is `#[non_exhaustive]`: a gate this host
                    // does not yet name still refuses, and refusing is
                    // exactly what `GateDisabled` already means to an
                    // operator. Fail closed rather than admit an unknown
                    // gate's request.
                    _ => MultiMonitorDegradeReason::GateDisabled,
                }))
            }
            AdmissionOutcome::Admitted { plan, carrier } => Self::Planned { plan, carrier },
        }
    }
}

/// The shared outcome this host's [`MultiMonitorOutcome`] is built from.
type SharedAdmissionOutcome =
    AdmissionOutcome<LinuxTopologyPlan, MultiMonitorCarrierMsg, MultiMonitorDegradeReason>;

/// Typed reason this host did not admit a requested `multi_monitor_v1` topology.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum MultiMonitorDegradeReason {
    #[error("the capenc multi-monitor carrier is not yet enabled on this host")]
    CarrierNotYetEnabled,
    #[error("the multi_monitor_v1 advertisement gate is disabled on this host")]
    GateDisabled,
    #[error("no NVIDIA head inventory is configured for multi_monitor_v1 on this host")]
    NoInventoryConfigured,
    #[error("client requested multi_monitor_v1 without this host having advertised it")]
    NotAdvertised,
    #[error("requested topology exceeds this host's advertised multi_monitor_v1 offer: {0}")]
    ExceedsAdvertisedOffer(MultiMonitorValidationError),
    #[error("requested topology is invalid: {0}")]
    InvalidRequestedTopology(MediaContractError),
    #[error("requested topology could not be planned: {0}")]
    PlanningFailed(LinuxTopologyError),
    #[error(
        "requested topology's committed geometry is not exactly supported by this host's \
         configured encoder policy: {0}"
    )]
    EncoderPolicyRejected(MultiCapencConfigError),
}

/// The `(max_monitors, supported_rotations)` this host declares for a given
/// head inventory, shared by [`build_offer`]'s pre-auth advertisement and
/// [`build_applied_capability`]'s post-admission applied capability so the
/// applied capability can never advertise more than this session's original
/// pre-auth offer already promised.
///
/// Every configured head is currently assumed rotation-capable (see
/// [`MultiMonitorGate::from_config`]'s doc comment), so `supported_rotations`
/// only narrows to `[Degrees0]` when at least one configured head is
/// declared non-rotation-capable.
fn advertised_capability(inventory: &HeadInventory) -> Option<(u8, Vec<RotationMsg>)> {
    let max_monitors =
        u8::try_from(inventory.len().min(arcen_media::MAX_MULTI_MONITOR_COUNT)).ok()?;
    let supported_rotations = if inventory.heads().iter().all(|head| head.supports_rotation) {
        RotationMsg::ALL.to_vec()
    } else {
        vec![RotationMsg::Degrees0]
    };
    Some((max_monitors, supported_rotations))
}

/// Builds this host's pre-auth `multi_monitor_v1` offer for `AuthRequest`, or
/// `None` when the shared offer policy ([`offer_max_monitors`]) withholds it:
/// the carrier gate is not yet open, the operator gate is disabled, no heads
/// or proven virtual outputs are available, or the resolved encoder
/// ([`MultiMonitorGate::encoder`]) is not one multi-monitor admission plans
/// (`Auto`, `MediaFoundationHardware`, `SoftwareAv1`). Withholding the offer
/// itself (rather than only rejecting admission later) means an
/// incompatible-encoder host never advertises a capability it cannot
/// deliver, so a client never even attempts to request it.
#[must_use]
pub fn build_offer(gate: &MultiMonitorGate) -> Option<AuthMultiMonitorOfferMsg> {
    let advertised = gate.advertised();
    let max_monitors = offer_max_monitors(&OfferPolicy {
        gates: AdmissionGates {
            carrier_ready: MULTI_MONITOR_CARRIER_READY,
            operator_enabled: gate.advertise_enabled,
            inventory_available: advertised.is_some(),
            offer_advertised: false,
        },
        encoder: OfferEncoder::Resolved(gate.encoder),
        host_capacity: advertised.as_ref().map(|(max, _)| usize::from(*max)),
        operator_ceiling: None,
    })
    .ok()?;
    let (_, supported_rotations) = advertised?;
    AuthMultiMonitorOfferMsg::new(max_monitors, supported_rotations, OFFERED_CARRIERS.to_vec()).ok()
}

/// Admits (or degrades) an authenticated client's optional requested
/// `multi_monitor_v1` topology.
///
/// `offer` must be the exact offer this host attached to the `AuthRequest`
/// that preceded `requested` (or `None` if this host never advertised
/// support this connection). `requested` is the client's `AuthResponse`
/// `multi_monitor_v1` sidecar: the requested topology plus the client's
/// ordered carrier support, bundled together since [`AuthMultiMonitorRequestMsg`]
/// became the auth-time carrier authority.
///
/// The gate order and the negotiation against the sent offer live in
/// [`arcen_outputs::admission::admit_offered`] and
/// [`arcen_media::negotiate_regions`], not here: this function only states
/// which of this host's facts open each shared gate and hands over a
/// [`LinuxRegionAdmission`] policy for planning and the encoder policy. The carrier gate is checked first and unconditionally,
/// so every other check (operator gate, inventory,
/// advertised-offer/carrier validation, request conversion, planning, encoder
/// policy) only ever runs once [`MULTI_MONITOR_CARRIER_READY`] is `true` —
/// now always the case, so this host's admitted behavior is governed entirely
/// by `gate` (the operator's own explicit, default-off configuration) and what
/// the client requested.
#[must_use]
pub fn admit_requested_topology(
    gate: &MultiMonitorGate,
    offer: Option<&AuthMultiMonitorOfferMsg>,
    requested: Option<&AuthMultiMonitorRequestMsg>,
) -> MultiMonitorOutcome {
    let policy = LinuxRegionAdmission::new(gate);
    admit_offered(policy.availability(), &policy, offer, requested).into()
}

/// A Deck states each monitor as seen on its desk (a quarter-turned monitor
/// in its portrait size, `AlreadyCompositorOriented`). The Xorg planner
/// drives a head's native panel mode and rotates it, so the heads of a
/// joined console and of a dedicated Xorg desktop alike are planned from the
/// native (unrotated) size: swapped for 90 and 270 degrees, the logical
/// arrangement unchanged.
fn native_oriented(
    topology: &RequestedMonitorTopology,
) -> Result<RequestedMonitorTopology, MediaContractError> {
    let monitors = topology
        .monitors()
        .iter()
        .map(|requested| {
            let rect = requested.logical_arrangement_rect()?;
            let mut monitor = requested.monitor().clone();
            if matches!(
                monitor.rotation,
                arcen_media::Rotation::Degrees90 | arcen_media::Rotation::Degrees270
            ) {
                std::mem::swap(&mut monitor.width_px, &mut monitor.height_px);
            }
            arcen_media::RequestedMonitor::new(monitor, rect.width, rect.height)
        })
        .collect::<Result<Vec<_>, _>>()?;
    RequestedMonitorTopology::new(monitors)
}

/// This host's implementation of the shared multi-region admission steps.
struct LinuxRegionAdmission<'a> {
    gate: &'a MultiMonitorGate,
    inventory: Option<&'a HeadInventory>,
}

impl<'a> LinuxRegionAdmission<'a> {
    fn new(gate: &'a MultiMonitorGate) -> Self {
        Self {
            gate,
            inventory: gate.usable_inventory(),
        }
    }

    fn availability(&self) -> Availability {
        Availability {
            carrier_ready: MULTI_MONITOR_CARRIER_READY,
            operator_enabled: self.gate.advertise_enabled,
            inventory_available: self.gate.has_outputs(),
        }
    }
}

impl OfferedRegionPolicy for LinuxRegionAdmission<'_> {
    type Offer = AuthMultiMonitorOfferMsg;
    type Request = AuthMultiMonitorRequestMsg;
    type Negotiated = NegotiatedRegions<MultiMonitorCarrierMsg>;
    type Failure = NegotiationFailure;
    type Plan = LinuxTopologyPlan;
    type Rejection = MultiMonitorDegradeReason;

    fn negotiate(
        &self,
        offer: &AuthMultiMonitorOfferMsg,
        requested: &AuthMultiMonitorRequestMsg,
    ) -> Result<NegotiatedRegions<MultiMonitorCarrierMsg>, NegotiationFailure> {
        // This host has no carrier preference beyond the single carrier it
        // advertises, so `OFFERED_CARRIERS` doubles as the preferred order.
        negotiate_regions(offer, requested, &OFFERED_CARRIERS)
    }

    fn negotiation_rejection(&self, failure: NegotiationFailure) -> MultiMonitorDegradeReason {
        failure.into_reason(
            MultiMonitorDegradeReason::ExceedsAdvertisedOffer,
            MultiMonitorDegradeReason::InvalidRequestedTopology,
        )
    }

    fn plan_topology(
        &self,
        requested: &AuthMultiMonitorRequestMsg,
        negotiated: &NegotiatedRegions<MultiMonitorCarrierMsg>,
        generation: TopologyGeneration,
    ) -> Result<LinuxTopologyPlan, MultiMonitorDegradeReason> {
        let topology = negotiated.topology();
        let mut plan = match self.gate.virtual_outputs {
            Some(virtual_outputs) => topology::plan_virtual_topology(
                topology,
                generation,
                topology::wayland_output_limits(virtual_outputs.max_outputs),
                virtual_outputs.mode,
            ),
            None => {
                let Some(inventory) = self.inventory else {
                    return Err(MultiMonitorDegradeReason::NoInventoryConfigured);
                };
                let native = native_oriented(topology)
                    .map_err(MultiMonitorDegradeReason::InvalidRequestedTopology)?;
                // A joined console's monitors are captured one by one, so
                // only its X screen bounds the layout; a dedicated Xorg
                // desktop keeps the encoder's ceiling.
                let max_screen_edge = if self.gate.console {
                    topology::MAX_CONSOLE_SCREEN_DIMENSION_PX
                } else {
                    topology::MAX_VIRTUAL_FRAMEBUFFER_DIMENSION_PX
                };
                match topology::plan_topology_within(&native, generation, inventory, max_screen_edge)
                {
                    // The one alternative after the exact plan: the closest
                    // fit, which the Deck is told about by the applied
                    // sidecar (ADR 0009, amendment 2026-12-06). A joined
                    // console may be fitted as well (amendment, ADR 0025).
                    Err(exact) if exact.fit_eligible() => {
                        match topology::plan_closest_fit_within(
                            &native,
                            generation,
                            inventory,
                            max_screen_edge,
                        ) {
                            Some(fit) => {
                                tracing::warn!(
                                    target: crate::logging::target::DISPLAY,
                                    %exact,
                                    requested = native.monitors().len(),
                                    shown = fit.monitors.len(),
                                    "Match My Layout cannot be served whole on this desktop; serving the closest fit, which the Deck names"
                                );
                                Ok(fit)
                            }
                            None => Err(exact),
                        }
                    }
                    planned => planned,
                }
            }
        }
        // The backend's permitted fallback is exhausted; keep the planning
        // cause so the server refuses setup instead of starting one stream.
        .map_err(MultiMonitorDegradeReason::PlanningFailed)?;
        if self.gate.console {
            plan.backend = topology::LinuxTopologyBackend::ConsoleOutputs;
        }
        // A fit names fewer monitors than were asked for, so each wire-only
        // quality is found by the display's id, never by roster position.
        for planned in &mut plan.monitors {
            if let Some(requested) = requested
                .requested_topology()
                .monitors()
                .iter()
                .find(|monitor| monitor.client_display_id.as_str() == planned.client_display_id)
            {
                planned.quality_intent = requested.quality_intent;
            }
        }
        Ok(plan)
    }

    /// Defense-in-depth, run unconditionally after planning: [`build_offer`]
    /// already withholds the offer for `Auto`/`MediaFoundationHardware`, so an
    /// honest client can never even reach this admission path with an
    /// incompatible encoder — but this host's own committed geometry is only
    /// known once `plan_topology` has resolved every monitor's exact applied
    /// size, so the "would `SoftwareH264` clamp any monitor" half of the
    /// fail-closed contract can only be checked here, not earlier. Refusing
    /// at this step guarantees no dedicated Xorg for this topology is ever
    /// committed for a policy-incompatible plan.
    fn check_media_policy(
        &self,
        plan: &LinuxTopologyPlan,
    ) -> Result<(), MultiMonitorDegradeReason> {
        validate_uniform_exact_encoder_policy(plan, self.gate.encoder)
            .map_err(MultiMonitorDegradeReason::EncoderPolicyRejected)
    }
}

/// Failure building the applied `server_hello.multi_monitor_v1` capability
/// from a [`MultiMonitorOutcome::Planned`] plan (see
/// [`build_applied_capability`]).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AppliedCapabilityError {
    /// The operator gate's head inventory has become unusable since the
    /// request was admitted. Should be unreachable in practice — reaching
    /// [`MultiMonitorOutcome::Planned`] already required a usable inventory
    /// — but kept as a typed guard rather than an `unreachable!()` in case
    /// that invariant is ever weakened upstream.
    #[error("no NVIDIA head inventory is configured for multi_monitor_v1 on this host")]
    NoInventoryConfigured,
    /// A planned monitor has no matching resolved `capenc` media plan.
    /// Every planned monitor's dedicated capenc child must have started and
    /// resolved successfully (see
    /// `media::multi_capenc::MultiCapencSupervisor::take_frame_sources`)
    /// before this is called.
    #[error(
        "planned monitor {0:?} has no resolved media plan; its capenc child must start before the applied capability can be built"
    )]
    MissingMediaPlan(String),
    /// A planned monitor's stored `client_display_id` is no longer a valid
    /// [`ClientDisplayId`]. Should be unreachable — the id already passed
    /// this exact validation once when the client's requested topology was
    /// admitted (see `RequestedMonitor::try_from`) and planning only copies
    /// it verbatim — but kept as a typed guard for the same reason as
    /// [`AppliedCapabilityError::NoInventoryConfigured`].
    #[error("planned monitor client display id {0:?} is invalid: {1}")]
    InvalidClientDisplayId(String, ClientDisplayIdError),
    /// A planned monitor's applied origin left the published coordinate
    /// range. Unreachable on this host — `display::topology::plan_topology`
    /// always lands the applied desktop on a non-negative origin, so the
    /// shared translation is the identity — but kept as a typed guard rather
    /// than an `unreachable!()`.
    #[error("applied multi_monitor_v1 origin translation left the published coordinate range")]
    AppliedTranslationOverflow,
    /// The assembled capability failed the shared protocol crate's own
    /// `multi_monitor_v1` wire invariants.
    #[error("applied multi_monitor_v1 capability is invalid: {0}")]
    Invalid(#[from] MultiMonitorValidationError),
}

/// Builds this session's applied `server_hello.multi_monitor_v1` capability
/// from a [`MultiMonitorOutcome::Planned`] plan/carrier, every planned
/// monitor's resolved `capenc` media plan, and the negotiated
/// [`RegionMediaRoster`] its encoder set was admitted with, for
/// `session::handshake::build_server_hello` to attach before this session's
/// first IDR is requested.
///
/// `media` must contain one `(session_monitor_id, ResolvedMediaPlan)` entry
/// per monitor in `plan.monitors`, and `negotiated` one plan per monitor,
/// both matched by [`SessionMonitorId`] rather than by roster position or
/// NvFBC output index — a `MultiCapencSupervisor`'s child/routing order is
/// not guaranteed to match `plan.monitors`'s requested-roster order. The join
/// itself, its order, and the "publish the negotiated budget verbatim" rule
/// are [`arcen_outputs::applied`]'s.
///
/// `degradation_reason` is the session's degradation, which every display's
/// media plan names (`degraded` with that reason).
///
/// # Errors
///
/// See [`AppliedCapabilityError`].
pub fn build_applied_capability(
    gate: &MultiMonitorGate,
    plan: &LinuxTopologyPlan,
    carrier: MultiMonitorCarrierMsg,
    media: &[(SessionMonitorId, ResolvedMediaPlan)],
    negotiated: &RegionMediaRoster,
    degradation_reason: Option<&str>,
    region_reasons: &[RegionReason],
) -> Result<ServerMultiMonitorMsg, AppliedCapabilityError> {
    let (max_monitors, supported_rotations) = gate
        .advertised()
        .ok_or(AppliedCapabilityError::NoInventoryConfigured)?;

    // `display::topology::plan_topology` always translates the applied
    // bounding box's minimum origin to exactly `(0, 0)`
    // (`LayoutBounds::translation_to_origin`'s definition only shifts when
    // `x<0`/`y<0`, and the primary monitor's own rect is always placed at
    // `(0, 0)` by construction), so this host's applied desktop always starts
    // at a non-negative origin and the shared translation is the identity.
    let translation = OriginTranslation::to_origin(0, 0);
    let descriptors = assemble_applied_regions(
        &LinuxAppliedRegions {
            backend: plan.backend,
        },
        &plan.monitors,
        media,
        negotiated,
        translation,
        RegionReasons {
            session_degradation: degradation_reason,
            regions: region_reasons,
        },
    )?;

    // The declared desktop is the applied monitors' bounding box: the whole
    // virtual raster for a desktop Arcen lays out, the shown outputs only
    // on another product's desktop that shows more than the Deck has.
    let (desktop_x, desktop_y, desktop_width, desktop_height) = applied_bounds(plan);
    let applied_topology = AppliedMonitorTopologyMsg::new(
        plan.generation.get(),
        desktop_x,
        desktop_y,
        desktop_width,
        desktop_height,
        translation.x(),
        translation.y(),
        carrier,
        descriptors,
    )?;

    Ok(ServerMultiMonitorMsg::new(
        max_monitors,
        supported_rotations,
        true,
        match plan.backend {
            LinuxTopologyBackend::DedicatedXorg => TopologyBackendKindMsg::DedicatedXorg,
            LinuxTopologyBackend::VirtualOutputs => TopologyBackendKindMsg::VirtualOutputs,
            LinuxTopologyBackend::ConsoleOutputs => TopologyBackendKindMsg::PhysicalOutputs,
        },
        OFFERED_CARRIERS.to_vec(),
        Some(applied_topology),
    )?)
}

/// The bounding box of `plan`'s monitors in the X screen (`0,0` and the
/// virtual raster for an empty plan, which never reaches the wire).
fn applied_bounds(plan: &LinuxTopologyPlan) -> (i32, i32, u32, u32) {
    let Some(left) = plan.monitors.iter().map(|monitor| monitor.x).min() else {
        return (0, 0, plan.virtual_width, plan.virtual_height);
    };
    let top = plan
        .monitors
        .iter()
        .map(|monitor| monitor.y)
        .min()
        .unwrap_or(0);
    let end = |origin: i32, extent: u32| i64::from(origin) + i64::from(extent);
    let right = plan
        .monitors
        .iter()
        .map(|monitor| end(monitor.x, monitor.width))
        .max()
        .unwrap_or(0);
    let bottom = plan
        .monitors
        .iter()
        .map(|monitor| end(monitor.y, monitor.height))
        .max()
        .unwrap_or(0);
    let extent = |from: i32, to: i64| u32::try_from(to - i64::from(from)).unwrap_or(0);
    (left, top, extent(left, right), extent(top, bottom))
}

/// The degradation every display's applied media plan names: this
/// sign-in's plan-time downgrade first, else the encoder set's frame-rate
/// step-down (the shared precedence, [`arcen_media::session_degradation`]).
#[must_use]
pub fn session_degradation<'a>(
    served_downgrade: Option<&'a crate::cli::ServedDowngrade>,
    fps_stepdown: Option<&arcen_media::EncoderFpsStepdown>,
) -> Option<&'a str> {
    arcen_media::session_degradation(
        served_downgrade.map(|downgrade| downgrade.reason.as_str()),
        fps_stepdown,
    )
}

/// `plan` with each display's quality intent as the served contract keeps
/// it (shared [`arcen_media::served_quality_intent`]), and how many
/// full-colour marks went with a preset served 4:2:0. Encoder planning
/// takes this plan: a sign-in served as another contract than it asked
/// for (Grading on an eight-bit Xorg desktop served as Auto, #596) is
/// planned as served on every display.
#[must_use]
pub fn plan_under_served_contract(
    plan: &LinuxTopologyPlan,
    served_chroma: arcen_media::ChromaSubsampling,
) -> (LinuxTopologyPlan, usize) {
    let mut served = plan.clone();
    let mut relaxed = 0_usize;
    for monitor in &mut served.monitors {
        let intent = arcen_media::served_quality_intent(monitor.quality_intent, served_chroma);
        if intent != monitor.quality_intent {
            monitor.quality_intent = intent;
            relaxed += 1;
        }
    }
    (served, relaxed)
}

/// This host's implementation of the shared applied-region join.
///
/// Everything here is wire glue this crate owns: the protocol descriptor
/// shape, the `client_display_id` re-validation, and this host's own
/// `refresh_hz` placeholder. The join order and the budget rule are
/// [`assemble_applied_regions`]'s.
struct LinuxAppliedRegions {
    backend: LinuxTopologyBackend,
}

impl AppliedRegionAssembler for LinuxAppliedRegions {
    type Region = LinuxMonitorPlan;
    type Resolved = ResolvedMediaPlan;
    type Descriptor = AppliedMonitorDescriptorMsg;
    type Error = AppliedCapabilityError;

    fn session_monitor_id(region: &LinuxMonitorPlan) -> SessionMonitorId {
        region.session_monitor_id
    }

    fn missing_media_plan(&self, region: &LinuxMonitorPlan) -> AppliedCapabilityError {
        AppliedCapabilityError::MissingMediaPlan(region.client_display_id.clone())
    }

    fn describe(
        &self,
        region: AppliedRegion<'_, LinuxMonitorPlan, ResolvedMediaPlan>,
    ) -> Result<AppliedMonitorDescriptorMsg, AppliedCapabilityError> {
        let monitor = region.region;
        let resolved = region.resolved;
        let (degraded, reason) = region.published_reason();
        let client_display_id =
            ClientDisplayId::new(monitor.client_display_id.clone()).map_err(|error| {
                AppliedCapabilityError::InvalidClientDisplayId(
                    monitor.client_display_id.clone(),
                    error,
                )
            })?;
        let (x, y) = region
            .published_origin(monitor.x, monitor.y)
            .map_err(|_| AppliedCapabilityError::AppliedTranslationOverflow)?;
        Ok(AppliedMonitorDescriptorMsg {
            client_display_id,
            session_monitor_id: monitor.session_monitor_id.get(),
            x,
            y,
            width_px: monitor.width,
            height_px: monitor.height,
            // A virtual output runs at the requested refresh. The dedicated
            // Xorg path keeps its documented placeholder (its heads run the
            // MetaMode's rate, which planning does not track). Diagnostic
            // only — no invariant depends on this value.
            refresh_hz: match self.backend {
                LinuxTopologyBackend::DedicatedXorg => {
                    crate::display::topology::DEDICATED_XORG_HEAD_REFRESH_HZ
                }
                LinuxTopologyBackend::VirtualOutputs | LinuxTopologyBackend::ConsoleOutputs => {
                    monitor.refresh_hz
                }
            },
            rotation: monitor.rotation.into(),
            is_primary: monitor.primary,
            // The host-authoritative per-region budget this session's encoder
            // set was actually admitted with, read verbatim off the
            // negotiated `RegionMediaPlan` rather than recomputed here, so
            // plan and wire cannot diverge. The session's degradation names
            // every display; otherwise a display's own degradation, else its
            // own non-degrading reason (the shared rule).
            media_plan: resolved.applied_media_plan_msg(
                region.stream_epoch(),
                region.bitrate_kbps(),
                degraded,
                reason,
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use crate::session::console_layout::{GuestLayout, ShownHead};
    use arcen_media::Rotation;
    use arcen_protocol::messages::{RequestedMonitorDescriptorMsg, RequestedMonitorTopologyMsg};

    const CROSS_HOST_OUTCOME_BASELINE: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/runtime/multi_monitor_outcomes.json"
    ));

    fn descriptor(
        id: &str,
        client_monitor_id: u32,
        position: (i32, i32),
        size_px: (u32, u32),
        primary: bool,
        rotation: RotationMsg,
    ) -> RequestedMonitorDescriptorMsg {
        let (x, y) = position;
        let (width_px, height_px) = size_px;
        RequestedMonitorDescriptorMsg {
            client_display_id: arcen_protocol::messages::ClientDisplayId::new(id.to_owned())
                .expect("client display id"),
            client_monitor_id,
            x,
            y,
            width_px,
            height_px,
            logical_width: width_px,
            logical_height: height_px,
            scale: 1.0,
            refresh_hz: 60,
            rotation,
            is_primary: primary,
            name: format!("Display {id}"),
            width_mm: 0.0,
            height_mm: 0.0,
            vendor: 0,
            model: 0,
            serial: 0,
            edid: String::new(),
            color: None,
            safe_area_policy: arcen_protocol::messages::SafeAreaPolicyMsg::StandardFullscreen,
            quality_intent: arcen_protocol::messages::MonitorQualityIntentMsg::HostDefault,
        }
    }

    fn enabled_gate(heads: usize) -> MultiMonitorGate {
        enabled_gate_with_encoder(heads, EncoderSelection::NativeNvenc)
    }

    fn enabled_gate_with_encoder(heads: usize, encoder: EncoderSelection) -> MultiMonitorGate {
        MultiMonitorGate {
            advertise_enabled: true,
            inventory: Some(
                HeadInventory::new(
                    topology::VALID_HEAD_TOKENS
                        .iter()
                        .take(heads)
                        .map(|head| HeadCapability::new(*head))
                        .collect(),
                )
                .expect("inventory"),
            ),
            encoder,
            virtual_outputs: None,
            console: false,
            operator_ceiling: None,
        }
    }

    #[test]
    fn offer_is_produced_once_the_carrier_gate_is_open_and_the_operator_gate_is_on() {
        // MULTI_MONITOR_CARRIER_READY is `true` now that Carrier A is fully
        // wired end to end, so a fully opted-in operator gate (advertised
        // heads present) now genuinely produces an offer.
        assert!(build_offer(&enabled_gate(2)).is_some());
    }

    #[test]
    fn offer_is_withheld_when_the_operator_gate_is_disabled() {
        assert!(build_offer(&MultiMonitorGate::disabled()).is_none());
    }

    #[test]
    fn offer_is_withheld_when_no_heads_are_configured() {
        let gate = MultiMonitorGate {
            advertise_enabled: true,
            inventory: None,
            encoder: EncoderSelection::NativeNvenc,
            virtual_outputs: None,
            console: false,
            operator_ceiling: None,
        };
        assert!(build_offer(&gate).is_none());
    }

    #[test]
    fn offer_is_withheld_when_the_encoder_policy_is_auto() {
        // Startup discovery resolves `Auto` to `NativeNvenc` once heads are
        // known. A raw `Auto` gate means discovery did not resolve a concrete
        // backend, so this host must not advertise.
        let gate = enabled_gate_with_encoder(2, EncoderSelection::Auto);
        assert!(build_offer(&gate).is_none());
    }

    #[test]
    fn offer_is_withheld_when_the_encoder_policy_is_windows_media_foundation() {
        // The Windows-only backend is never valid on this Linux host.
        let gate = enabled_gate_with_encoder(2, EncoderSelection::MediaFoundationHardware);
        assert!(build_offer(&gate).is_none());
    }

    #[test]
    fn offer_is_withheld_when_the_encoder_policy_is_software_av1() {
        // Admission (`validate_uniform_exact_encoder_policy`) refuses AV1, so
        // the offer must not promise it.
        let gate = enabled_gate_with_encoder(2, EncoderSelection::SoftwareAv1);
        assert!(build_offer(&gate).is_none());
    }

    #[test]
    fn offer_is_produced_when_the_encoder_policy_is_pinned_software_h264() {
        // `SoftwareH264` is an offerable policy: whether a *specific*
        // requested geometry actually fits exactly is only knowable once a
        // concrete topology is planned, so the offer itself is not withheld
        // for this backend — only admission-time geometry is (see
        // `admit_request_rejects_software_h264_when_a_monitor_would_be_clamped`).
        let gate = enabled_gate_with_encoder(2, EncoderSelection::SoftwareH264);
        assert!(build_offer(&gate).is_some());
    }

    #[test]
    fn admission_degrades_to_not_requested_when_the_client_sends_nothing() {
        let gate = enabled_gate(2);
        assert_eq!(
            admit_requested_topology(&gate, None, None),
            MultiMonitorOutcome::NotRequested
        );
    }

    #[test]
    fn from_config_default_offers_nothing_until_heads_are_discovered() {
        // On by default; the offer appears once startup discovery fills heads.
        let gate = MultiMonitorGate::from_config(
            &LinuxMultiMonitorConfig::default(),
            EncoderSelection::NativeNvenc,
        )
        .expect("default config is always valid");
        assert!(gate.advertise_enabled);
        assert!(gate.inventory.is_none());
        assert!(build_offer(&gate).is_none());
    }

    #[test]
    fn from_config_with_enabled_flag_but_no_heads_yields_no_usable_inventory() {
        let config = LinuxMultiMonitorConfig {
            advertise_enabled: true,
            heads: Vec::new(),
            ..LinuxMultiMonitorConfig::default()
        };
        let gate = MultiMonitorGate::from_config(&config, EncoderSelection::NativeNvenc)
            .expect("valid config");
        assert!(gate.advertise_enabled);
        assert!(gate.usable_inventory().is_none());
    }

    #[test]
    fn the_operator_ceiling_caps_the_offer_of_heads_and_virtual_outputs() {
        // `multi_monitor.max_monitors`: three heads, or four proven
        // virtual outputs, offered as two.
        let config = LinuxMultiMonitorConfig {
            heads: vec!["DFP-0".to_owned(), "DFP-1".to_owned(), "DFP-2".to_owned()],
            max_monitors: Some(2),
            ..LinuxMultiMonitorConfig::default()
        };
        let gate = MultiMonitorGate::from_config(&config, EncoderSelection::NativeNvenc)
            .expect("valid config");
        assert_eq!(build_offer(&gate).expect("offer").max_monitors(), 2);
        let wayland = MultiMonitorGate::wayland(
            &config,
            EncoderSelection::NativeNvenc,
            Some(VirtualOutputGate::new(
                arcen_session::wayland_outputs::VirtualOutputMode::RemoteMonitors,
                4,
            )),
        );
        assert_eq!(build_offer(&wayland).expect("offer").max_monitors(), 2);
        let unlimited = LinuxMultiMonitorConfig {
            max_monitors: None,
            ..config
        };
        let gate = MultiMonitorGate::from_config(&unlimited, EncoderSelection::NativeNvenc)
            .expect("valid config");
        assert_eq!(build_offer(&gate).expect("offer").max_monitors(), 3);
    }

    #[test]
    fn from_config_builds_a_usable_inventory_from_valid_head_tokens() {
        let config = LinuxMultiMonitorConfig {
            advertise_enabled: true,
            heads: vec!["DFP-0".to_owned(), "DFP-1".to_owned()],
            ..LinuxMultiMonitorConfig::default()
        };
        let gate = MultiMonitorGate::from_config(&config, EncoderSelection::NativeNvenc)
            .expect("valid config");
        assert_eq!(
            gate.usable_inventory().expect("inventory").len(),
            2,
            "both configured heads must be present"
        );
    }

    #[test]
    fn from_config_rejects_an_invalid_head_token() {
        let config = LinuxMultiMonitorConfig {
            advertise_enabled: true,
            heads: vec!["HDMI-0".to_owned()],
            ..LinuxMultiMonitorConfig::default()
        };
        let error = MultiMonitorGate::from_config(&config, EncoderSelection::NativeNvenc)
            .expect_err("unknown head token must fail");
        assert_eq!(
            error,
            LinuxTopologyError::InvalidHeadToken("HDMI-0".to_owned())
        );
    }

    #[test]
    fn admission_plans_a_plannable_request_now_that_the_carrier_gate_is_open() {
        // MULTI_MONITOR_CARRIER_READY is `true` now that Carrier A is fully
        // wired end to end, so `admit_requested_topology` must now forward a
        // plannable request with a matching advertised offer straight through
        // the shared gate order to `Planned`, exactly as the post-gate steps
        // are already independently tested to do.
        let gate = enabled_gate(2);
        let offer = sample_offer(2);
        let requested = sample_request(vec![descriptor(
            "primary",
            1,
            (0, 0),
            (1920, 1080),
            true,
            RotationMsg::Degrees0,
        )]);
        let outcome = admit_requested_topology(&gate, Some(&offer), Some(&requested));
        match outcome {
            MultiMonitorOutcome::Planned { plan, carrier } => {
                assert_eq!(plan.monitors.len(), 1);
                assert_eq!(carrier, MultiMonitorCarrierMsg::MuxedReliableStream);
            }
            other => panic!("expected Planned, got {other:?}"),
        }
    }

    #[test]
    fn admission_degrades_when_this_host_never_advertised_an_offer_this_connection() {
        // The carrier gate being open does not bypass the rest of admission:
        // a request arriving without this host having ever advertised an
        // offer this connection still degrades, exactly as
        // `admit_request_degrades_when_this_host_never_advertised` already covers
        // directly for the post-gate steps.
        let gate = enabled_gate(2);
        let requested = sample_request(vec![descriptor(
            "primary",
            1,
            (0, 0),
            (1920, 1080),
            true,
            RotationMsg::Degrees0,
        )]);
        assert_eq!(
            admit_requested_topology(&gate, None, Some(&requested)),
            MultiMonitorOutcome::Degraded(MultiMonitorDegradeReason::NotAdvertised)
        );
    }

    #[test]
    fn convert_requested_topology_round_trips_a_two_monitor_wire_roster() {
        let requested = RequestedMonitorTopologyMsg::new(vec![
            descriptor("a", 1, (0, 0), (1920, 1080), true, RotationMsg::Degrees0),
            descriptor(
                "b",
                2,
                (1920, 0),
                (1280, 720),
                false,
                RotationMsg::Degrees90,
            ),
        ])
        .expect("requested topology");
        let media = RequestedMonitorTopology::try_from(&requested).expect("converted topology");
        assert_eq!(media.monitors().len(), 2);
        assert_eq!(media.primary().monitor().width_px, 1920);
        assert_eq!(media.monitors()[1].monitor().rotation, Rotation::Degrees90);
    }

    fn sample_offer(max_monitors: u8) -> AuthMultiMonitorOfferMsg {
        AuthMultiMonitorOfferMsg::new(
            max_monitors,
            vec![
                RotationMsg::Degrees0,
                RotationMsg::Degrees90,
                RotationMsg::Degrees180,
                RotationMsg::Degrees270,
            ],
            OFFERED_CARRIERS.to_vec(),
        )
        .expect("offer")
    }

    #[test]
    fn a_console_plans_a_quarter_turned_monitor_from_its_native_panel() {
        // The Deck states a portrait monitor in its portrait size; the
        // console head drives the panel's native landscape mode, rotated.
        let gate = MultiMonitorGate {
            console: true,
            operator_ceiling: None,
            ..enabled_gate(2)
        };
        let requested = sample_request(vec![
            descriptor(
                "primary",
                1,
                (0, 0),
                (2560, 1600),
                true,
                RotationMsg::Degrees0,
            ),
            descriptor(
                "portrait",
                2,
                (2560, 0),
                (1200, 1920),
                false,
                RotationMsg::Degrees90,
            ),
        ]);
        let (plan, _) = admit_request(&gate, Some(&sample_offer(2)), &requested).expect("planned");
        assert_eq!(plan.backend, LinuxTopologyBackend::ConsoleOutputs);
        let portrait = &plan.monitors[1];
        assert_eq!(portrait.mode_token, "1920x1200");
        assert_eq!((portrait.width, portrait.height), (1200, 1920));
        assert_eq!((portrait.x, portrait.y), (2560, 0));
    }

    #[test]
    fn a_dedicated_desktop_plans_a_quarter_turned_monitor_from_its_native_panel() {
        // The same portrait monitor on a dedicated Xorg desktop: its head
        // stands in the X screen at the size the Deck sees (portrait), and
        // drives the native landscape raster rotated.
        let gate = enabled_gate(2);
        let requested = sample_request(vec![
            descriptor(
                "primary",
                1,
                (0, 0),
                (2560, 1600),
                true,
                RotationMsg::Degrees0,
            ),
            descriptor(
                "portrait",
                2,
                (2560, 0),
                (1200, 1920),
                false,
                RotationMsg::Degrees90,
            ),
        ]);
        let (plan, _) = admit_request(&gate, Some(&sample_offer(2)), &requested).expect("planned");
        assert_eq!(plan.backend, LinuxTopologyBackend::DedicatedXorg);
        let portrait = &plan.monitors[1];
        assert_eq!(portrait.mode_token, "1920x1200");
        assert_eq!((portrait.width, portrait.height), (1200, 1920));
        assert_eq!((portrait.x, portrait.y), (2560, 0));
        assert_eq!(
            (plan.virtual_width, plan.virtual_height),
            (2560 + 1200, 1920)
        );
    }

    #[cfg(target_os = "linux")]
    fn shown_head(name: &str, (width, height): (u32, u32), (x, y): (i32, i32)) -> ShownHead {
        ShownHead {
            name: name.to_owned(),
            x,
            y,
            width,
            height,
            rotation: Rotation::Degrees0,
            refresh_mhz: 60_000,
        }
    }

    #[cfg(target_os = "linux")]
    /// Another product's desktop shows four 3840x2160 outputs in a row; the
    /// Deck has two 1920x1080 displays. The two the mapping chose (the
    /// third and fourth) are served at their own size and place, the
    /// pointer spans the whole screen, and the Deck is told the shown
    /// outputs' box, which does not start at the screen's origin.
    #[test]
    fn a_guest_plan_is_served_as_the_desktop_shows_it() {
        let gate = MultiMonitorGate {
            console: true,
            operator_ceiling: None,
            ..enabled_gate(4)
        };
        let requested = sample_request(vec![
            descriptor("left", 1, (0, 0), (1920, 1080), true, RotationMsg::Degrees0),
            descriptor(
                "right",
                2,
                (1920, 0),
                (1920, 1080),
                false,
                RotationMsg::Degrees0,
            ),
        ]);
        let (plan, carrier) =
            admit_request(&gate, Some(&sample_offer(4)), &requested).expect("planned");
        let shown = GuestLayout {
            heads: vec![
                Some(shown_head("DVI-D-2", (3840, 2160), (7680, 0))),
                Some(shown_head("DVI-D-3", (3840, 2160), (11520, 0))),
            ],
            screen: (15360, 2160),
            note: String::new(),
            exact: false,
        };
        let fitted = shown.fit(&plan).expect("fits");
        assert_eq!((fitted.virtual_width, fitted.virtual_height), (15360, 2160));
        let rects: Vec<_> = fitted
            .monitors
            .iter()
            .map(|monitor| {
                (
                    monitor.client_display_id.as_str(),
                    monitor.x,
                    monitor.width,
                    monitor.mode_token.as_str(),
                )
            })
            .collect();
        assert_eq!(
            rects,
            [
                ("left", 7680, 3840, "3840x2160"),
                ("right", 11520, 3840, "3840x2160")
            ]
        );
        // The Deck's logical geometry stays: its pointer maps proportionally.
        assert_eq!(
            fitted.monitors[0].logical_rect,
            plan.monitors[0].logical_rect
        );
        crate::input::region_adapter::RegionInputAdapter::from_plan(&fitted)
            .expect("the pointer maps into the screen");
        let media: Vec<(SessionMonitorId, ResolvedMediaPlan)> = fitted
            .monitors
            .iter()
            .map(|monitor| {
                (
                    monitor.session_monitor_id,
                    resolved_plan(monitor.width, monitor.height, 60),
                )
            })
            .collect();
        let capability = build_applied_capability(
            &gate,
            &fitted,
            carrier,
            &media,
            &negotiated_roster(&fitted),
            None,
            &[],
        )
        .expect("applied capability must build");
        let applied = capability.applied_topology().expect("applied");
        assert_eq!(
            (
                applied.desktop_x(),
                applied.desktop_width_px(),
                applied.desktop_height_px()
            ),
            (7680, 7680, 2160)
        );
        assert_eq!(applied.monitors()[1].width_px, 3840);
        assert_eq!(shown.outputs(), ["DVI-D-2", "DVI-D-3"]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_deck_monitor_without_an_output_gets_no_window_but_its_primary_must_have_one() {
        let gate = MultiMonitorGate {
            console: true,
            operator_ceiling: None,
            ..enabled_gate(4)
        };
        let requested = sample_request(vec![
            descriptor("main", 1, (0, 0), (2560, 1440), true, RotationMsg::Degrees0),
            descriptor(
                "side",
                2,
                (2560, 0),
                (1920, 1080),
                false,
                RotationMsg::Degrees0,
            ),
        ]);
        let (plan, _) = admit_request(&gate, Some(&sample_offer(4)), &requested).expect("planned");
        let mut shown = GuestLayout {
            heads: vec![Some(shown_head("DP-0", (2560, 1440), (0, 0))), None],
            screen: (2560, 1440),
            note: String::new(),
            exact: false,
        };
        let fitted = shown.fit(&plan).expect("fits");
        assert_eq!(fitted.monitors.len(), 1);
        assert_eq!(fitted.monitors[0].client_display_id, "main");
        assert!(fitted.primary().primary);
        shown.heads = vec![None, Some(shown_head("DP-0", (2560, 1440), (0, 0)))];
        assert!(shown.fit(&plan).is_err(), "the primary must be shown");
        shown.heads = vec![Some(shown_head("DP-0", (2560, 1440), (0, 0)))];
        assert!(
            shown.fit(&plan).is_err(),
            "the mapping belongs to another plan"
        );
        shown.heads = vec![Some(shown_head("DP-0", (2560, 1440), (100, 0))), None];
        assert!(shown.fit(&plan).is_err(), "an output outside the screen");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_rotated_output_is_served_at_its_screen_extent() {
        let gate = MultiMonitorGate {
            console: true,
            operator_ceiling: None,
            ..enabled_gate(4)
        };
        let requested = sample_request(vec![
            descriptor("main", 1, (0, 0), (2560, 1440), true, RotationMsg::Degrees0),
            descriptor(
                "side",
                2,
                (2560, 0),
                (1920, 1080),
                false,
                RotationMsg::Degrees0,
            ),
        ]);
        let (plan, _) = admit_request(&gate, Some(&sample_offer(4)), &requested).expect("planned");
        let mut portrait = shown_head("DP-2", (1920, 1080), (2560, 0));
        portrait.rotation = Rotation::Degrees90;
        let shown = GuestLayout {
            heads: vec![
                Some(shown_head("DP-0", (2560, 1440), (0, 0))),
                Some(portrait),
            ],
            screen: (3640, 1920),
            note: String::new(),
            exact: false,
        };
        let fitted = shown.fit(&plan).expect("fits");
        let side = &fitted.monitors[1];
        assert_eq!((side.width, side.height), (1080, 1920));
        assert_eq!(side.mode_token, "1920x1080");
        assert_eq!(side.rotation, Rotation::Degrees90);
        crate::input::region_adapter::RegionInputAdapter::from_plan(&fitted)
            .expect("the pointer maps into the screen");
    }

    fn sample_request(monitors: Vec<RequestedMonitorDescriptorMsg>) -> AuthMultiMonitorRequestMsg {
        AuthMultiMonitorRequestMsg::new(
            RequestedMonitorTopologyMsg::new(monitors).expect("requested topology"),
            OFFERED_CARRIERS.to_vec(),
        )
        .expect("auth request")
    }

    fn baseline_outcome_name(outcome: MultiMonitorOutcome) -> &'static str {
        match outcome {
            MultiMonitorOutcome::NotRequested => "not_requested",
            MultiMonitorOutcome::Degraded(MultiMonitorDegradeReason::GateDisabled) => {
                "gate_disabled"
            }
            MultiMonitorOutcome::Degraded(MultiMonitorDegradeReason::NoInventoryConfigured) => {
                "no_inventory"
            }
            MultiMonitorOutcome::Degraded(MultiMonitorDegradeReason::NotAdvertised) => {
                "not_advertised"
            }
            MultiMonitorOutcome::Degraded(MultiMonitorDegradeReason::ExceedsAdvertisedOffer(
                MultiMonitorValidationError::NoCommonAuthCarrier,
            )) => "no_common_carrier",
            MultiMonitorOutcome::Degraded(MultiMonitorDegradeReason::ExceedsAdvertisedOffer(_)) => {
                "exceeds_offer"
            }
            MultiMonitorOutcome::Degraded(MultiMonitorDegradeReason::PlanningFailed(_)) => {
                "planning_failed"
            }
            MultiMonitorOutcome::Planned {
                carrier: MultiMonitorCarrierMsg::MuxedReliableStream,
                ..
            } => "planned_carrier_a",
            other => panic!("unexpected baseline outcome {other:?}"),
        }
    }

    #[test]
    fn cross_host_offer_degrade_and_carrier_outcomes_match_baseline() {
        let baseline: serde_json::Value =
            serde_json::from_str(CROSS_HOST_OUTCOME_BASELINE).unwrap();
        let offer = build_offer(&enabled_gate(4)).expect("four-head offer");
        assert_eq!(
            u64::from(offer.max_monitors()),
            baseline["offer"]["max_monitors"].as_u64().unwrap()
        );
        assert_eq!(
            serde_json::to_value(offer.supported_rotations()).unwrap(),
            baseline["offer"]["supported_rotations"]
        );
        assert_eq!(
            serde_json::to_value(offer.carriers()).unwrap(),
            baseline["offer"]["carriers"]
        );

        let one_monitor = sample_request(vec![descriptor(
            "primary",
            1,
            (0, 0),
            (1_920, 1_080),
            true,
            RotationMsg::Degrees0,
        )]);
        let two_monitors = sample_request(vec![
            descriptor(
                "primary",
                1,
                (0, 0),
                (1_920, 1_080),
                true,
                RotationMsg::Degrees0,
            ),
            descriptor(
                "secondary",
                2,
                (1_920, 0),
                (1_280, 720),
                false,
                RotationMsg::Degrees0,
            ),
        ]);
        let no_common_carrier = AuthMultiMonitorRequestMsg::new(
            one_monitor.requested_topology().clone(),
            vec![MultiMonitorCarrierMsg::PerMonitorReliableStream],
        )
        .unwrap();
        let no_inventory = MultiMonitorGate {
            advertise_enabled: true,
            inventory: None,
            encoder: EncoderSelection::NativeNvenc,
            virtual_outputs: None,
            console: false,
            operator_ceiling: None,
        };
        let outcomes = [
            baseline_outcome_name(admit_requested_topology(
                &enabled_gate(4),
                Some(&offer),
                None,
            )),
            baseline_outcome_name(admit_requested_topology(
                &MultiMonitorGate::disabled(),
                Some(&offer),
                Some(&one_monitor),
            )),
            baseline_outcome_name(admit_requested_topology(
                &no_inventory,
                Some(&offer),
                Some(&one_monitor),
            )),
            baseline_outcome_name(admit_requested_topology(
                &enabled_gate(4),
                None,
                Some(&one_monitor),
            )),
            baseline_outcome_name(admit_requested_topology(
                &enabled_gate(4),
                Some(&sample_offer(1)),
                Some(&two_monitors),
            )),
            baseline_outcome_name(admit_requested_topology(
                &enabled_gate(4),
                Some(&offer),
                Some(&no_common_carrier),
            )),
            baseline_outcome_name(admit_requested_topology(
                &enabled_gate(1),
                Some(&offer),
                Some(&two_monitors),
            )),
            baseline_outcome_name(admit_requested_topology(
                &enabled_gate(2),
                Some(&offer),
                Some(&two_monitors),
            )),
        ];
        // A Linux outcome #626 changed is named, with its reason, in the
        // fixture's `outcome_differences`; the row stays the Windows one.
        let mut expected = baseline["outcomes"].clone();
        for difference in baseline["outcome_differences"]["linux"]
            .as_array()
            .expect("Linux outcome differences")
        {
            let index =
                usize::try_from(difference["index"].as_u64().expect("index")).expect("index fits");
            assert!(difference["changed"]
                .as_str()
                .is_some_and(|why| !why.is_empty()));
            expected[index] = difference["outcome"].clone();
        }
        assert_eq!(serde_json::to_value(outcomes).unwrap(), expected);
    }

    /// The facts a baseline case may state for this Pier.
    const BASELINE_FACTS: [&str; 5] = [
        "operator_enabled",
        "operator_ceiling",
        "encoder",
        "outputs",
        "virtual_outputs",
    ];

    /// The variant path of a typed reason's `Debug` form without its fields:
    /// `PlanningFailed(InsufficientHeads { .. })` is
    /// `PlanningFailed(InsufficientHeads)`.
    fn variant_path(debug: &str) -> String {
        let name: String = debug
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        match debug[name.len()..].strip_prefix('(') {
            Some(inner) if inner.starts_with(|c: char| c.is_ascii_uppercase()) => {
                format!("{name}({})", variant_path(inner))
            }
            _ => name,
        }
    }

    fn baseline_rotation(degrees: &serde_json::Value) -> RotationMsg {
        match degrees.as_u64().expect("rotation in degrees") {
            0 => RotationMsg::Degrees0,
            90 => RotationMsg::Degrees90,
            180 => RotationMsg::Degrees180,
            270 => RotationMsg::Degrees270,
            other => panic!("rotation {other}"),
        }
    }

    fn baseline_request(
        baseline: &serde_json::Value,
        case: &serde_json::Value,
    ) -> Option<AuthMultiMonitorRequestMsg> {
        let roster = baseline["rosters"][case["request"].as_str()?]
            .as_array()
            .expect("roster");
        let monitors = roster
            .iter()
            .enumerate()
            .map(|(index, monitor)| {
                let coordinate =
                    |key: &str| i32::try_from(monitor[key].as_i64().expect(key)).expect(key);
                let extent =
                    |key: &str| u32::try_from(monitor[key].as_u64().expect(key)).expect(key);
                descriptor(
                    monitor["id"].as_str().expect("id"),
                    u32::try_from(index + 1).expect("index"),
                    (coordinate("x"), coordinate("y")),
                    (extent("w"), extent("h")),
                    monitor["primary"].as_bool().expect("primary"),
                    baseline_rotation(&monitor["rot"]),
                )
            })
            .collect();
        let carriers = case.get("carriers").map_or_else(
            || OFFERED_CARRIERS.to_vec(),
            |carriers| serde_json::from_value(carriers.clone()).expect("carriers"),
        );
        Some(
            AuthMultiMonitorRequestMsg::new(
                RequestedMonitorTopologyMsg::new(monitors).expect("roster"),
                carriers,
            )
            .expect("request"),
        )
    }

    /// This Pier's gate for a case's facts, built as `net::server`'s
    /// `multi_monitor_gate` builds it for a dedicated Xorg desktop
    /// (`MultiMonitorGate::from_config` with the configured or discovered
    /// heads, every one rotation-capable) or, given proven virtual outputs,
    /// a Wayland one (`MultiMonitorGate::wayland`). The encoder is what the
    /// configuration accepts (`parse_encoder_selection`) and resolves
    /// (`Config::resolved_multi_monitor_encoder`, for Wayland
    /// `Config::wayland_multi_monitor_encoder`), never a raw `auto`.
    fn baseline_gate(facts: &serde_json::Value) -> MultiMonitorGate {
        let fact = facts["encoder"].as_str().unwrap_or("auto");
        let requested = match fact {
            "auto" => EncoderSelection::Auto,
            "native_nvenc" => EncoderSelection::NativeNvenc,
            "software_h264" => EncoderSelection::SoftwareH264,
            "software_av1" => EncoderSelection::SoftwareAv1,
            "media_foundation_hardware" => EncoderSelection::MediaFoundationHardware,
            other => panic!("encoder {other}"),
        };
        let encoder = crate::media::capenc::parse_encoder_selection(requested.as_arg())
            .unwrap_or_else(|error| {
                panic!("this Pier does not accept encoder {fact} ({error}); mark the column n/a")
            });
        let outputs = usize::try_from(facts["outputs"].as_u64().unwrap_or(4)).expect("outputs");
        let config = crate::cli::Config {
            encoder,
            desktop_mode: arcen_session::console_session::DesktopMode::Dedicated,
            multi_monitor: LinuxMultiMonitorConfig {
                advertise_enabled: facts["operator_enabled"].as_bool().unwrap_or(true),
                max_monitors: facts["operator_ceiling"]
                    .as_u64()
                    .map(|ceiling| u8::try_from(ceiling).expect("ceiling")),
                heads: topology::VALID_HEAD_TOKENS
                    .iter()
                    .take(outputs)
                    .map(|head| (*head).to_owned())
                    .collect(),
                ..LinuxMultiMonitorConfig::default()
            },
            ..crate::cli::Config::default()
        };
        if let Some(outputs) = facts["virtual_outputs"].as_u64() {
            return MultiMonitorGate::wayland(
                &config.multi_monitor,
                config.wayland_multi_monitor_encoder(),
                Some(VirtualOutputGate::new(
                    arcen_session::wayland_outputs::VirtualOutputMode::RemoteMonitors,
                    usize::try_from(outputs).expect("outputs"),
                )),
            );
        }
        MultiMonitorGate::from_config(
            &config.multi_monitor,
            config.resolved_multi_monitor_encoder(),
        )
        .expect("valid heads")
    }

    fn baseline_ids(plan: &LinuxTopologyPlan) -> String {
        plan.monitors
            .iter()
            .map(|monitor| {
                format!(
                    "{}={}",
                    monitor.client_display_id,
                    monitor.session_monitor_id.get()
                )
            })
            .collect::<Vec<_>>()
            .join(",")
    }

    /// What this Pier does with one baseline case, as its token.
    fn baseline_token(baseline: &serde_json::Value, case: &serde_json::Value) -> String {
        let facts = &case["facts"];
        if let Some(facts) = facts.as_object() {
            for fact in facts.keys() {
                assert!(
                    BASELINE_FACTS.contains(&fact.as_str()),
                    "{}: this Pier has no fact {fact}; mark its column n/a",
                    case["name"]
                );
            }
        }
        let gate = baseline_gate(facts);
        // `net::server` admits against the offer `build_offer` makes from
        // the same gate, never one the gate could not make.
        let offer = build_offer(&gate);
        if case["phase"] == "preauth" {
            return offer.map_or_else(
                || "withheld".to_owned(),
                |offer| {
                    let rotations = match offer.supported_rotations() {
                        rotations if rotations == RotationMsg::ALL => "all",
                        [RotationMsg::Degrees0] => "upright",
                        other => panic!("rotations {other:?}"),
                    };
                    format!("offer max={} rotations={rotations}", offer.max_monitors())
                },
            );
        }
        let outcome = admit_requested_topology(
            &gate,
            offer.as_ref(),
            baseline_request(baseline, case).as_ref(),
        );
        let served = case["phase"] == "served";
        match outcome {
            MultiMonitorOutcome::NotRequested => "not_requested".to_owned(),
            MultiMonitorOutcome::Degraded(reason) => {
                let reason = variant_path(&format!("{reason:?}"));
                // `net::server` serves a request that was not admitted as one
                // stream on the legacy path.
                if served {
                    format!("single_stream after degraded:{reason}")
                } else {
                    format!("degraded:{reason}")
                }
            }
            MultiMonitorOutcome::Planned { plan, carrier } => {
                assert_eq!(carrier, MultiMonitorCarrierMsg::MuxedReliableStream);
                let verb = if served { "exact" } else { "planned" };
                format!("{verb} ids={}", baseline_ids(&plan))
            }
        }
    }

    /// #626 step 1: what this Pier offers, admits and serves for every case
    /// of the cross-Pier baseline, which the Windows and macOS Piers run
    /// with their own facts.
    #[test]
    fn match_my_layout_decisions_match_the_cross_pier_baseline() {
        let baseline: serde_json::Value =
            serde_json::from_str(CROSS_HOST_OUTCOME_BASELINE).expect("baseline");
        let mut differences = Vec::new();
        for case in baseline["cases"].as_array().expect("cases") {
            let name = case["name"].as_str().expect("name");
            let expected = case["expect"]["linux"]
                .as_str()
                .unwrap_or_else(|| panic!("{name} has no linux column"));
            if expected.starts_with("n/a: ") {
                continue;
            }
            let observed = baseline_token(&baseline, case);
            if observed != expected {
                differences.push(format!(
                    "{name}: expected {expected:?}, observed {observed:?}"
                ));
            }
        }
        assert!(differences.is_empty(), "{}", differences.join("\n"));
    }

    /// Drives the shared admission steps for a request this host definitely
    /// received, in the pre-share call shape, so the gate/offer/carrier/
    /// planning assertions below stay byte-for-byte the ones that guarded the
    /// host-local implementation before it moved into
    /// [`arcen_outputs::admission`].
    ///
    /// `requested` is always `Some` here, so the driver's `NotRequested` arm
    /// is unreachable; the end-to-end `NotRequested` path is covered by
    /// `admission_degrades_to_not_requested_when_the_client_sends_nothing`.
    fn admit_request(
        gate: &MultiMonitorGate,
        offer: Option<&AuthMultiMonitorOfferMsg>,
        requested: &AuthMultiMonitorRequestMsg,
    ) -> Result<(LinuxTopologyPlan, MultiMonitorCarrierMsg), MultiMonitorDegradeReason> {
        match admit_requested_topology(gate, offer, Some(requested)) {
            MultiMonitorOutcome::Planned { plan, carrier } => Ok((plan, carrier)),
            MultiMonitorOutcome::Degraded(reason) => Err(reason),
            MultiMonitorOutcome::NotRequested => {
                panic!("a request was supplied, so admission cannot be NotRequested")
            }
        }
    }

    // The following tests exercise the post-gate admission steps through
    // `admit_request` (rather than matching on the public
    // `admit_requested_topology`'s outcome enum) to isolate the
    // gate/offer/carrier-selection/planning logic from the
    // not-requested arm, which
    // `admission_plans_a_plannable_request_now_that_the_carrier_gate_is_open`
    // and `admission_degrades_when_this_host_never_advertised_an_offer_this_connection`
    // cover end to end through the public entry point instead.

    #[test]
    fn admit_request_degrades_when_the_operator_gate_is_disabled() {
        let gate = MultiMonitorGate::disabled();
        let offer = sample_offer(2);
        let request = sample_request(vec![descriptor(
            "primary",
            1,
            (0, 0),
            (1920, 1080),
            true,
            RotationMsg::Degrees0,
        )]);
        let outcome = admit_requested_topology(&gate, Some(&offer), Some(&request));
        assert_eq!(
            outcome,
            MultiMonitorOutcome::Degraded(MultiMonitorDegradeReason::GateDisabled)
        );
        assert!(outcome.setup_refusal().is_none());
    }

    #[test]
    fn admit_request_degrades_when_no_inventory_is_configured() {
        let gate = MultiMonitorGate {
            advertise_enabled: true,
            inventory: None,
            encoder: EncoderSelection::NativeNvenc,
            virtual_outputs: None,
            console: false,
            operator_ceiling: None,
        };
        let offer = sample_offer(2);
        let request = sample_request(vec![descriptor(
            "primary",
            1,
            (0, 0),
            (1920, 1080),
            true,
            RotationMsg::Degrees0,
        )]);
        assert_eq!(
            admit_request(&gate, Some(&offer), &request),
            Err(MultiMonitorDegradeReason::NoInventoryConfigured)
        );
    }

    #[test]
    fn admit_request_degrades_when_this_host_never_advertised() {
        let gate = enabled_gate(2);
        let request = sample_request(vec![descriptor(
            "primary",
            1,
            (0, 0),
            (1920, 1080),
            true,
            RotationMsg::Degrees0,
        )]);
        assert_eq!(
            admit_request(&gate, None, &request),
            Err(MultiMonitorDegradeReason::NotAdvertised)
        );
    }

    #[test]
    fn admit_request_degrades_when_the_request_exceeds_the_advertised_offer() {
        let gate = enabled_gate(2);
        // Only 1 monitor advertised, but the request asks for 2.
        let offer = sample_offer(1);
        let request = sample_request(vec![
            descriptor("a", 1, (0, 0), (1920, 1080), true, RotationMsg::Degrees0),
            descriptor("b", 2, (1920, 0), (1280, 720), false, RotationMsg::Degrees0),
        ]);
        let error = admit_request(&gate, Some(&offer), &request).expect_err("must fail");
        assert!(matches!(
            error,
            MultiMonitorDegradeReason::ExceedsAdvertisedOffer(_)
        ));
    }

    #[test]
    fn admit_request_degrades_when_no_common_carrier_exists() {
        let gate = enabled_gate(2);
        let offer = AuthMultiMonitorOfferMsg::new(
            2,
            vec![RotationMsg::Degrees0],
            vec![MultiMonitorCarrierMsg::MuxedReliableStream],
        )
        .expect("offer");
        let request = AuthMultiMonitorRequestMsg::new(
            RequestedMonitorTopologyMsg::new(vec![descriptor(
                "primary",
                1,
                (0, 0),
                (1920, 1080),
                true,
                RotationMsg::Degrees0,
            )])
            .expect("requested topology"),
            vec![MultiMonitorCarrierMsg::PerMonitorReliableStream],
        )
        .expect("auth request");
        assert_eq!(
            admit_request(&gate, Some(&offer), &request),
            Err(MultiMonitorDegradeReason::ExceedsAdvertisedOffer(
                MultiMonitorValidationError::NoCommonAuthCarrier
            ))
        );
    }

    #[test]
    fn admit_request_selects_the_common_carrier_and_plans_the_topology() {
        let gate = enabled_gate(2);
        let offer = sample_offer(2);
        let request = sample_request(vec![
            descriptor("a", 1, (0, 0), (1920, 1080), true, RotationMsg::Degrees0),
            descriptor("b", 2, (1920, 0), (1280, 720), false, RotationMsg::Degrees0),
        ]);
        let (plan, carrier) =
            admit_request(&gate, Some(&offer), &request).expect("request must be admitted");
        assert_eq!(carrier, MultiMonitorCarrierMsg::MuxedReliableStream);
        assert_eq!(plan.monitors.len(), 2);
        assert_eq!(plan.monitors[0].session_monitor_id.get(), 1);
        assert_eq!(plan.monitors[1].session_monitor_id.get(), 2);
    }

    #[test]
    fn a_request_beyond_the_heads_is_planned_as_the_closest_fit_not_in_part() {
        // The offer permits 4 monitors but only 2 heads remain: the closest
        // fit is the primary and the first other monitor, planned whole
        // (never the exact plan's first two heads with the third dropped
        // half-way); the Deck names the third.
        let gate = enabled_gate(2);
        let offer = sample_offer(4);
        let request = sample_request(vec![
            descriptor("a", 1, (0, 0), (1920, 1080), true, RotationMsg::Degrees0),
            descriptor("b", 2, (1920, 0), (1280, 720), false, RotationMsg::Degrees0),
            descriptor("c", 3, (3200, 0), (1280, 720), false, RotationMsg::Degrees0),
        ]);
        let outcome = admit_requested_topology(&gate, Some(&offer), Some(&request));
        assert!(outcome.setup_refusal().is_none());
        let (plan, _) = outcome.into_planned().expect("a fit");
        let shown: Vec<_> = plan
            .monitors
            .iter()
            .map(|monitor| (monitor.client_display_id.as_str(), monitor.head.as_str()))
            .collect();
        assert_eq!(shown, [("a", "DFP-0"), ("b", "DFP-1")]);
    }

    #[test]
    fn four_wide_monitors_beyond_the_screen_are_fitted_to_three_with_their_qualities() {
        // Four 2560-wide monitors need a 10240-pixel screen; a dedicated
        // Xorg screen stops at 8192. Before #626 the whole layout fell back
        // to one legacy stream; now three are served and the fourth named.
        let gate = enabled_gate(4);
        let offer = sample_offer(4);
        let mut far = descriptor(
            "d",
            4,
            (7680, 0),
            (2560, 1440),
            false,
            RotationMsg::Degrees0,
        );
        far.quality_intent = arcen_protocol::messages::MonitorQualityIntentMsg::FullColorRequired;
        let mut third = descriptor(
            "c",
            3,
            (5120, 0),
            (2560, 1440),
            false,
            RotationMsg::Degrees0,
        );
        third.quality_intent = arcen_protocol::messages::MonitorQualityIntentMsg::FullColorRequired;
        let request = sample_request(vec![
            descriptor("a", 1, (0, 0), (2560, 1440), true, RotationMsg::Degrees0),
            descriptor(
                "b",
                2,
                (2560, 0),
                (2560, 1440),
                false,
                RotationMsg::Degrees0,
            ),
            third,
            far,
        ]);
        let (plan, _) = admit_request(&gate, Some(&offer), &request).expect("a fit");
        let shown: Vec<_> = plan
            .monitors
            .iter()
            .map(|monitor| {
                (
                    monitor.client_display_id.as_str(),
                    monitor.session_monitor_id.get(),
                    monitor.quality_intent,
                )
            })
            .collect();
        assert_eq!(
            shown,
            [
                (
                    "a",
                    1,
                    arcen_protocol::messages::MonitorQualityIntentMsg::HostDefault
                ),
                (
                    "b",
                    2,
                    arcen_protocol::messages::MonitorQualityIntentMsg::HostDefault
                ),
                (
                    "c",
                    3,
                    arcen_protocol::messages::MonitorQualityIntentMsg::FullColorRequired
                ),
            ]
        );
        assert_eq!(plan.virtual_width, 7680);
    }

    #[test]
    fn a_primary_this_desktop_cannot_show_yields_a_multi_monitor_setup_refusal() {
        let gate = enabled_gate(2);
        let offer = sample_offer(2);
        let request = sample_request(vec![
            descriptor("a", 1, (0, 0), (8192, 4320), true, RotationMsg::Degrees0),
            descriptor(
                "b",
                2,
                (8192, 0),
                (1920, 1080),
                false,
                RotationMsg::Degrees0,
            ),
        ]);
        let outcome = admit_requested_topology(&gate, Some(&offer), Some(&request));
        assert!(matches!(
            &outcome,
            MultiMonitorOutcome::Degraded(MultiMonitorDegradeReason::PlanningFailed(
                LinuxTopologyError::MonitorTooLarge(..)
            ))
        ));
        let refusal = outcome.setup_refusal().expect("terminal planning failure");
        assert_eq!(refusal.code(), "multi_monitor_refused");
        assert!(refusal.detail().contains("8192x4320, above the maximum"));
    }

    #[test]
    fn admit_request_rejects_software_h264_when_a_monitor_would_be_clamped() {
        // 5120x3200 exceeds OpenH264's own 3840x2160 (see
        // `media::multi_capenc`'s own clamp-detection fixtures): this
        // experimental v1 must fail admission closed rather than silently
        // commit a topology one of its pipelines cannot exactly encode.
        let gate = enabled_gate_with_encoder(2, EncoderSelection::SoftwareH264);
        let offer = sample_offer(2);
        let request = sample_request(vec![descriptor(
            "primary",
            1,
            (0, 0),
            (5120, 3200),
            true,
            RotationMsg::Degrees0,
        )]);
        let error = admit_request(&gate, Some(&offer), &request)
            .expect_err("clamping geometry must be rejected");
        assert!(matches!(
            error,
            MultiMonitorDegradeReason::EncoderPolicyRejected(
                crate::media::multi_capenc::MultiCapencConfigError::SoftwareGeometryWouldClamp {
                    width: 5120,
                    height: 3200,
                    ..
                }
            )
        ));
    }

    #[test]
    fn admit_request_accepts_software_h264_when_geometry_fits_exactly() {
        // 3840x2160 fits OpenH264's own ceiling with no clamp, so this
        // policy may exactly honor it: admission must succeed.
        let gate = enabled_gate_with_encoder(2, EncoderSelection::SoftwareH264);
        let offer = sample_offer(2);
        let request = sample_request(vec![descriptor(
            "primary",
            1,
            (0, 0),
            (3840, 2160),
            true,
            RotationMsg::Degrees0,
        )]);
        let (plan, _carrier) = admit_request(&gate, Some(&offer), &request)
            .expect("exact-fit software geometry must be admitted");
        assert_eq!(plan.monitors.len(), 1);
    }

    #[test]
    fn admit_request_accepts_native_nvenc_for_any_geometry() {
        // `NativeNvenc` is pinned with no software fallback, so it is never
        // subject to the OpenH264 clamp preflight: even geometry that would
        // clamp under `SoftwareH264` must be admitted unchanged.
        let gate = enabled_gate_with_encoder(2, EncoderSelection::NativeNvenc);
        let offer = sample_offer(2);
        let request = sample_request(vec![descriptor(
            "primary",
            1,
            (0, 0),
            (2560, 1600),
            true,
            RotationMsg::Degrees0,
        )]);
        let (plan, _carrier) = admit_request(&gate, Some(&offer), &request)
            .expect("nvenc-pinned geometry must be admitted regardless of size");
        assert_eq!(plan.monitors.len(), 1);
    }

    fn resolved_plan(width: u32, height: u32, fps: u32) -> ResolvedMediaPlan {
        ResolvedMediaPlan {
            backend: arcen_media::video::EncoderBackend::NativeNvenc,
            video: arcen_media::VideoConfiguration::legacy_h264(),
            width,
            height,
            fps,
            codecs: arcen_media::CodecSet::from_slice(&[arcen_media::VideoCodec::H264]),
            chroma: arcen_media::ChromaSet::from_slice(&[arcen_media::ChromaSubsampling::Yuv420]),
            bit_depths: arcen_media::BitDepthSet::from_slice(&[arcen_media::BitDepth::Eight]),
            ranges: arcen_media::ColorRangeSet::from_slice(&[arcen_media::ColorRange::Limited]),
            cursor_mode: arcen_protocol::messages::CursorMode::Local,
            cursor_in_video: false,
        }
    }

    /// The negotiated roster the session's encoder set was admitted with,
    /// built the same way `media::encoder_admission` builds it for this exact
    /// plan (one region per planned monitor, at the planned geometry).
    fn negotiated_roster(plan: &LinuxTopologyPlan) -> RegionMediaRoster {
        let epoch =
            arcen_media::MediaStreamEpoch::new(plan.generation.get()).expect("nonzero epoch");
        RegionMediaRoster::new(
            plan.monitors
                .iter()
                .map(|monitor| {
                    arcen_media::RegionMediaPlan::new(
                        monitor.session_monitor_id,
                        epoch,
                        arcen_media::video::EncoderBackend::NativeNvenc,
                        arcen_media::VideoConfiguration::legacy_h264(),
                        monitor.width,
                        monitor.height,
                        60,
                        arcen_media::BitrateBudgetKbps::nominal_for_geometry(
                            monitor.width,
                            monitor.height,
                            60,
                        ),
                    )
                    .expect("valid region media plan")
                })
                .collect(),
        )
        .expect("valid negotiated roster")
    }

    fn wayland_gate(proven_outputs: usize) -> MultiMonitorGate {
        MultiMonitorGate::wayland(
            &LinuxMultiMonitorConfig::default(),
            EncoderSelection::NativeNvenc,
            Some(VirtualOutputGate::new(
                arcen_session::wayland_outputs::VirtualOutputMode::RemoteMonitors,
                proven_outputs,
            )),
        )
    }

    #[test]
    fn a_wayland_pier_offers_the_outputs_its_record_proved_without_heads() {
        let offer = build_offer(&wayland_gate(4)).expect("offer");
        assert_eq!(offer.max_monitors(), 4);
        assert_eq!(offer.supported_rotations(), &[RotationMsg::Degrees0]);
        assert_eq!(
            build_offer(&wayland_gate(2)).expect("offer").max_monitors(),
            2
        );
        // One proven output, no record, or a fixed-output compositor: no offer.
        assert!(build_offer(&wayland_gate(1)).is_none());
        assert!(build_offer(&MultiMonitorGate::wayland(
            &LinuxMultiMonitorConfig::default(),
            EncoderSelection::NativeNvenc,
            None,
        ))
        .is_none());
        assert!(build_offer(&MultiMonitorGate::wayland(
            &LinuxMultiMonitorConfig::default(),
            EncoderSelection::NativeNvenc,
            Some(VirtualOutputGate::new(
                arcen_session::wayland_outputs::VirtualOutputMode::StartupMonitors,
                4,
            )),
        ))
        .is_none());
        // `auto` is never a multi-monitor encoder.
        let mut auto = wayland_gate(4);
        auto.encoder = EncoderSelection::Auto;
        assert!(build_offer(&auto).is_none());
    }

    #[test]
    fn a_wayland_topology_is_planned_onto_virtual_outputs_and_published_as_such() {
        let gate = wayland_gate(4);
        let offer = build_offer(&gate).expect("offer");
        let request = sample_request(vec![
            descriptor("a", 1, (0, 0), (1920, 1080), true, RotationMsg::Degrees0),
            descriptor(
                "b",
                2,
                (-1280, 0),
                (1280, 1024),
                false,
                RotationMsg::Degrees0,
            ),
        ]);
        let (plan, carrier) =
            admit_request(&gate, Some(&offer), &request).expect("request must be admitted");
        assert_eq!(plan.backend, LinuxTopologyBackend::VirtualOutputs);
        assert_eq!((plan.virtual_width, plan.virtual_height), (3200, 1080));
        let rects: Vec<_> = plan
            .monitors
            .iter()
            .map(|monitor| (monitor.head.as_str(), monitor.x, monitor.width))
            .collect();
        assert_eq!(
            rects,
            vec![("virtual-1", 1280, 1920), ("virtual-2", 0, 1280)]
        );
        let placed = plan.placed_outputs().expect("placed outputs");
        assert_eq!(placed[0].0, 0, "the primary is placed first");
        assert_eq!((placed[0].1.x, placed[1].1.x), (1280, 0));

        let media: Vec<(SessionMonitorId, ResolvedMediaPlan)> = plan
            .monitors
            .iter()
            .map(|monitor| {
                (
                    monitor.session_monitor_id,
                    resolved_plan(monitor.width, monitor.height, 60),
                )
            })
            .collect();
        let capability = build_applied_capability(
            &gate,
            &plan,
            carrier,
            &media,
            &negotiated_roster(&plan),
            None,
            &[],
        )
        .expect("applied capability must build");
        assert_eq!(
            capability.topology_backend(),
            TopologyBackendKindMsg::VirtualOutputs
        );
        assert_eq!(capability.max_monitors(), 4);
    }

    #[test]
    fn a_rotated_or_too_large_wayland_request_degrades_whole() {
        let gate = wayland_gate(2);
        let offer = build_offer(&gate).expect("offer");
        let rotated = sample_request(vec![
            descriptor("a", 1, (0, 0), (1920, 1080), true, RotationMsg::Degrees0),
            descriptor(
                "b",
                2,
                (1920, 0),
                (1080, 1920),
                false,
                RotationMsg::Degrees90,
            ),
        ]);
        assert!(matches!(
            admit_requested_topology(&gate, Some(&offer), Some(&rotated)),
            MultiMonitorOutcome::Degraded(_)
        ));
        let three = sample_request(vec![
            descriptor("a", 1, (0, 0), (1920, 1080), true, RotationMsg::Degrees0),
            descriptor(
                "b",
                2,
                (1920, 0),
                (1920, 1080),
                false,
                RotationMsg::Degrees0,
            ),
            descriptor(
                "c",
                3,
                (3840, 0),
                (1920, 1080),
                false,
                RotationMsg::Degrees0,
            ),
        ]);
        assert!(matches!(
            admit_requested_topology(&gate, Some(&offer), Some(&three)),
            MultiMonitorOutcome::Degraded(_)
        ));
    }

    #[test]
    fn applied_media_plan_bitrate_is_the_negotiated_region_budget_verbatim() {
        let gate = enabled_gate(2);
        let offer = sample_offer(2);
        let request = sample_request(vec![
            descriptor("a", 1, (0, 0), (1920, 1080), true, RotationMsg::Degrees0),
            descriptor("b", 2, (1920, 0), (1280, 720), false, RotationMsg::Degrees0),
        ]);
        let (plan, carrier) =
            admit_request(&gate, Some(&offer), &request).expect("request must be admitted");
        let media: Vec<(SessionMonitorId, ResolvedMediaPlan)> = plan
            .monitors
            .iter()
            .map(|monitor| {
                (
                    monitor.session_monitor_id,
                    resolved_plan(monitor.width, monitor.height, 60),
                )
            })
            .collect();
        let negotiated = negotiated_roster(&plan);

        let capability =
            build_applied_capability(&gate, &plan, carrier, &media, &negotiated, None, &[])
                .expect("applied capability must build");
        let applied = capability
            .applied_topology()
            .expect("applied topology must be present");
        for monitor in applied.monitors() {
            let negotiated_plan = negotiated
                .plan(
                    SessionMonitorId::new(monitor.session_monitor_id)
                        .expect("published monitor id must be nonzero"),
                )
                .expect("every applied monitor has a negotiated plan");
            assert_eq!(
                monitor.media_plan.bitrate_kbps,
                negotiated_plan.applied_bitrate_kbps(),
                "the published bitrate is the negotiated budget, read verbatim"
            );
            assert_eq!(
                arcen_media::BitrateBudgetKbps::new(monitor.media_plan.bitrate_kbps),
                Ok(negotiated_plan.bitrate_budget),
                "every published bitrate must round-trip through the value object"
            );
        }
    }

    #[test]
    fn applied_media_plan_bitrate_follows_the_negotiated_budget_not_the_applied_geometry() {
        // The proof that nothing recomputes a nominal budget at assembly
        // time: hand assembly a roster whose budgets are deliberately not the
        // nominal ones for the applied geometry and require the wire to carry
        // the negotiated numbers anyway.
        let gate = enabled_gate(2);
        let offer = sample_offer(2);
        let request = sample_request(vec![
            descriptor("a", 1, (0, 0), (1920, 1080), true, RotationMsg::Degrees0),
            descriptor("b", 2, (1920, 0), (1280, 720), false, RotationMsg::Degrees0),
        ]);
        let (plan, carrier) =
            admit_request(&gate, Some(&offer), &request).expect("request must be admitted");
        let media: Vec<(SessionMonitorId, ResolvedMediaPlan)> = plan
            .monitors
            .iter()
            .map(|monitor| {
                (
                    monitor.session_monitor_id,
                    resolved_plan(monitor.width, monitor.height, 60),
                )
            })
            .collect();
        let nominal = negotiated_roster(&plan);
        let negotiated = RegionMediaRoster::new(
            nominal
                .plans()
                .iter()
                .map(|region| {
                    let mut region = *region;
                    region.bitrate_budget = arcen_media::BitrateBudgetKbps::new(
                        arcen_media::BitrateBudgetKbps::NOMINAL_FLOOR_KBPS,
                    )
                    .expect("floor is an in-band budget");
                    region
                })
                .collect(),
        )
        .expect("valid negotiated roster");
        for region in nominal.plans() {
            assert_ne!(
                region.applied_bitrate_kbps(),
                arcen_media::BitrateBudgetKbps::NOMINAL_FLOOR_KBPS,
                "the test's negotiated budget must actually differ from the nominal one"
            );
        }

        let capability =
            build_applied_capability(&gate, &plan, carrier, &media, &negotiated, None, &[])
                .expect("applied capability must build");
        let applied = capability
            .applied_topology()
            .expect("applied topology must be present");
        assert!(
            applied
                .monitors()
                .iter()
                .all(|monitor| monitor.media_plan.bitrate_kbps
                    == arcen_media::BitrateBudgetKbps::NOMINAL_FLOOR_KBPS),
            "the applied capability must publish the negotiated budget, never a re-derived one"
        );
    }

    /// #627 step 5b (GAP-059): each display publishes its own reason, as on
    /// Windows: a display moved to another encoder is degraded and says why;
    /// a 4:2:0 request refused inside a 4:4:4 contract says so without being
    /// a degradation; a session degradation still names every display.
    #[test]
    fn each_display_publishes_its_own_encoder_and_chroma_reason() {
        let gate = enabled_gate(2);
        let offer = sample_offer(2);
        let request = sample_request(vec![
            descriptor("a", 1, (0, 0), (1920, 1080), true, RotationMsg::Degrees0),
            descriptor("b", 2, (1920, 0), (1280, 720), false, RotationMsg::Degrees0),
        ]);
        let (plan, carrier) =
            admit_request(&gate, Some(&offer), &request).expect("request must be admitted");
        let media: Vec<(SessionMonitorId, ResolvedMediaPlan)> = plan
            .monitors
            .iter()
            .map(|monitor| {
                (
                    monitor.session_monitor_id,
                    resolved_plan(monitor.width, monitor.height, 60),
                )
            })
            .collect();
        let negotiated = negotiated_roster(&plan);
        let id = |index: usize| plan.monitors[index].session_monitor_id;
        let reasons = [
            RegionReason {
                session_monitor_id: id(0),
                reason: "chroma_420_outside_full_color_contract",
                degraded: false,
            },
            RegionReason {
                session_monitor_id: id(1),
                reason: arcen_media::ENCODER_CEILING_DEGRADATION_REASON,
                degraded: true,
            },
        ];
        let published = |session: Option<&str>| {
            build_applied_capability(
                &gate,
                &plan,
                carrier,
                &media,
                &negotiated,
                session,
                &reasons,
            )
            .expect("applied capability must build")
            .applied_topology()
            .expect("applied topology")
            .monitors()
            .iter()
            .map(|monitor| {
                (
                    monitor.media_plan.degraded,
                    monitor.media_plan.degradation_reason.clone(),
                )
            })
            .collect::<Vec<_>>()
        };
        assert_eq!(
            published(None),
            [
                (false, "chroma_420_outside_full_color_contract".to_owned()),
                (true, "hardware_encoder_ceiling".to_owned()),
            ]
        );
        assert_eq!(
            published(Some("fps_reduced_by_encoder_capacity")),
            [
                (true, "fps_reduced_by_encoder_capacity".to_owned()),
                (true, "fps_reduced_by_encoder_capacity".to_owned()),
            ]
        );
    }

    #[test]
    fn build_applied_capability_assembles_a_valid_server_multi_monitor_msg_for_a_planned_topology()
    {
        let gate = enabled_gate(2);
        let offer = sample_offer(2);
        let request = sample_request(vec![
            descriptor("a", 1, (0, 0), (1920, 1080), true, RotationMsg::Degrees0),
            descriptor("b", 2, (1920, 0), (1280, 720), false, RotationMsg::Degrees0),
        ]);
        let (plan, carrier) =
            admit_request(&gate, Some(&offer), &request).expect("request must be admitted");
        let media: Vec<(SessionMonitorId, ResolvedMediaPlan)> = plan
            .monitors
            .iter()
            .map(|monitor| {
                (
                    monitor.session_monitor_id,
                    resolved_plan(monitor.width, monitor.height, 60),
                )
            })
            .collect();
        let negotiated = negotiated_roster(&plan);

        let capability =
            build_applied_capability(&gate, &plan, carrier, &media, &negotiated, None, &[])
                .expect("applied capability must build");
        assert_eq!(capability.max_monitors(), 2);
        assert_eq!(
            capability
                .applied_topology()
                .expect("applied topology must be present")
                .monitors()
                .len(),
            2
        );
        assert!(capability
            .applied_topology()
            .expect("applied topology")
            .monitors()
            .iter()
            .all(|monitor| monitor.media_plan.stream_epoch == plan.generation.get()));
    }

    #[test]
    fn every_display_names_the_sessions_plan_downgrade_before_a_rate_stepdown() {
        use arcen_media::video::AdmissionReason;
        let gate = enabled_gate(2);
        let offer = sample_offer(2);
        let request = sample_request(vec![
            descriptor("a", 1, (0, 0), (1920, 1080), true, RotationMsg::Degrees0),
            descriptor("b", 2, (1920, 0), (1280, 720), false, RotationMsg::Degrees0),
        ]);
        let (plan, carrier) =
            admit_request(&gate, Some(&offer), &request).expect("request must be admitted");
        let media: Vec<(SessionMonitorId, ResolvedMediaPlan)> = plan
            .monitors
            .iter()
            .map(|monitor| {
                (
                    monitor.session_monitor_id,
                    resolved_plan(monitor.width, monitor.height, 60),
                )
            })
            .collect();
        let negotiated = negotiated_roster(&plan);
        // Grading asked for on two Wayland outputs, served as Auto.
        let multi_output = crate::cli::ServedDowngrade {
            reason: AdmissionReason::FidelityMultiOutputUnqualified
                .token()
                .to_owned(),
            detail: None,
        };
        let stepdown = arcen_media::EncoderFpsStepdown {
            requested_fps: 60,
            admitted_fps: 30,
            reason: arcen_media::ENCODER_CAPACITY_FPS_DEGRADATION_REASON,
        };
        let published =
            |downgrade: Option<&crate::cli::ServedDowngrade>,
             stepdown: Option<&arcen_media::EncoderFpsStepdown>| {
                build_applied_capability(
                    &gate,
                    &plan,
                    carrier,
                    &media,
                    &negotiated,
                    session_degradation(downgrade, stepdown),
                    &[],
                )
                .expect("applied capability must build")
                .applied_topology()
                .expect("applied topology")
                .monitors()
                .iter()
                .map(|monitor| {
                    (
                        monitor.media_plan.degraded,
                        monitor.media_plan.degradation_reason.clone(),
                    )
                })
                .collect::<Vec<_>>()
            };
        let downgraded = (true, "fidelity_multi_output_unqualified".to_owned());
        assert_eq!(
            published(Some(&multi_output), None),
            [downgraded.clone(), downgraded.clone()]
        );
        assert_eq!(
            published(Some(&multi_output), Some(&stepdown)),
            [downgraded.clone(), downgraded],
            "the served contract changed; the step-down shows in each plan's fps"
        );
        let stepped = (true, stepdown.reason.to_owned());
        assert_eq!(published(None, Some(&stepdown)), [stepped.clone(), stepped]);
        let clean = (false, String::new());
        assert_eq!(published(None, None), [clean.clone(), clean]);
    }

    #[test]
    fn build_applied_capability_fails_when_a_planned_monitor_has_no_matching_media_plan() {
        let gate = enabled_gate(2);
        let offer = sample_offer(2);
        let request = sample_request(vec![
            descriptor("a", 1, (0, 0), (1920, 1080), true, RotationMsg::Degrees0),
            descriptor("b", 2, (1920, 0), (1280, 720), false, RotationMsg::Degrees0),
        ]);
        let (plan, carrier) =
            admit_request(&gate, Some(&offer), &request).expect("request must be admitted");
        // Only one of the two planned monitors has a resolved media plan.
        let media = vec![(
            plan.monitors[0].session_monitor_id,
            resolved_plan(1920, 1080, 60),
        )];
        let negotiated = negotiated_roster(&plan);

        let error = build_applied_capability(&gate, &plan, carrier, &media, &negotiated, None, &[])
            .expect_err("must fail when a monitor's media plan is missing");
        assert!(matches!(error, AppliedCapabilityError::MissingMediaPlan(_)));
    }

    #[test]
    fn build_applied_capability_fails_when_the_gate_has_no_usable_inventory() {
        let gate = enabled_gate(2);
        let offer = sample_offer(2);
        let request = sample_request(vec![descriptor(
            "a",
            1,
            (0, 0),
            (1920, 1080),
            true,
            RotationMsg::Degrees0,
        )]);
        let (plan, carrier) =
            admit_request(&gate, Some(&offer), &request).expect("request must be admitted");
        let media = vec![(
            plan.monitors[0].session_monitor_id,
            resolved_plan(1920, 1080, 60),
        )];
        let negotiated = negotiated_roster(&plan);

        let empty_gate = MultiMonitorGate {
            advertise_enabled: true,
            inventory: None,
            encoder: EncoderSelection::NativeNvenc,
            virtual_outputs: None,
            console: false,
            operator_ceiling: None,
        };
        let error =
            build_applied_capability(&empty_gate, &plan, carrier, &media, &negotiated, None, &[])
                .expect_err("must fail without a usable inventory");
        assert_eq!(error, AppliedCapabilityError::NoInventoryConfigured);
    }
}
