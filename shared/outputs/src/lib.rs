// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Arcen shared output lifecycle primitives.
//!
//! This crate owns the host-independent half of "give this session the
//! outputs it asked for, atomically, and never leave the machine in a state
//! the operator did not choose". It is the single implementation of four
//! policies that Linux and Windows hosts previously wrote twice, in two
//! incompatible shapes:
//!
//! - [`provider`]: the frozen output provider lifecycle of
//!   [ADR 0010](../../../docs/adr/0010-shared-output-provider-lifecycle.md) —
//!   `Plan`/`Prepared`/`Binding`/`Evidence`/`Error`, a capability gate that
//!   runs before any provider code, typed stage attribution, and a
//!   transaction driver whose rollback failures are never flattened into a
//!   formatted string.
//! - [`atomic_start`]: the generic all-or-reverse-rollback start policy that
//!   both hosts hand-wrote as `spawn_all_or_rollback`.
//! - [`mode_fit`]: which listed display size to try, in order, when the size
//!   a Deck asked for cannot be set, in one of two named profiles
//!   (`Calibrated` for the one served display, `ShapeThenFit` per display of
//!   a shown layout); eligibility and the exact attempt stay with the caller.
//! - [`requested_desktop`]: the desktop a Deck asked for, kept apart from
//!   the mode a display can show and the picture a Pier captures: request
//!   classification, a route's size limits, keep-or-arrange, and the
//!   shape-keeping capture fit.
//! - [`fairness`]: the validated per-region roster plus the deterministic
//!   round-robin service order and close-one-clear-all teardown policy that
//!   both hosts hand-wrote in their video multiplexers.
//! - [`admission`]: the gate ordering, degrade attribution, and carrier
//!   intersection policy that both hosts hand-wrote in their multi-monitor
//!   admission gates, plus the frozen multi-region order over the offer a
//!   connection sent (the shared negotiation, planning, media policy) behind
//!   [`admission::OfferedRegionPolicy`].
//! - [`closest_fit`]: which of a Deck's monitors a host shows, on which
//!   outputs, when it cannot apply the whole layout: the primary always,
//!   then as many others as fit, the Deck's roster order deciding ties.
//! - [`applied_topology`]: whether the operating system applied the
//!   layout a Pier committed to: one comparison of a committed plan with a
//!   fresh observation (roster, capture order, screen, place, extent, turn,
//!   primary), evidence only; what to do about a mismatch stays the Pier's.
//!   It is the first of three proof layers: the Pier's read-back, the
//!   applied layout in the hello, and the Deck's own verdict on that hello
//!   and its decoded frames (`arcen_protocol::served_layout`). The Linux
//!   Pier's Xorg and joined-console verifies, the Windows Pier's settle and
//!   drift and the macOS Pier's proof before the hello call it; the Linux
//!   Pier on Mutter checks its virtual outputs with its own shared check
//!   (`arcen_session::wayland_session::verify_virtual_outputs`) (ADR 0010,
//!   amendment 2026-12-06).
//! - [`applied`]: the planned-region/resolved-media/negotiated-budget join,
//!   the applied origin translation, and the "publish the negotiated bitrate
//!   budget verbatim" rule that both hosts hand-wrote when assembling their
//!   applied multi-region capability.
//! - [`display_lease`]: what a session leaves behind — when its display
//!   changes are returned, which displays are removed or restored (never a
//!   display Arcen did not create), and which windows move back to a
//!   display the local user can see; and whether an in-session restore of a
//!   served display's mode succeeded and may be tried again
//!   (`RestoreAttempts`), the calls and pauses staying the Pier's.
//! - [`deck_desktop`]: the Deck's displays are the desktop: whether the
//!   outputs made for a Deck are up, by identity and never by how many the
//!   host has, and which of the host's own displays stayed on beside them.
//! - [`display_truth`]: what a Pier's displays are as the OS reads them
//!   back, and the three-part display contract judged on it: a Deck's
//!   departure leaves exactly what was there before it attached, a display
//!   is reused only when it already serves the request (refresh included),
//!   and HDR is claimed only on outputs that read back HDR; refresh rates in
//!   whole hertz (`rounded_hz`).
//! - [`composed_desktop`]: whether a session's desktop is composed at all
//!   after a display change, judged from the Pier's own sample of it, and
//!   when a desktop that stays black is reported and the shell notified.
//! - [`display_authority`]: one writer of a session's display topology at a
//!   time, across the processes that may change it (apply, restore, crash
//!   watchdog, privileged replay), and what a writer that cannot get it in
//!   time does.
//! - [`virtual_topology`]: placement of a requested topology onto virtual
//!   outputs a compositor or the OS creates on demand (no head inventory),
//!   and the refresh cadence and panel facts of a created display.
//! - [`ui_scale`]: the desktop UI scale for one virtual output, decided from
//!   the client display's facts among the scales the compositor supports.
//! - [`windows_topology`] and [`windows_recovery`]: the Windows Pier's
//!   physical multi-monitor planner (requested topology onto a probed output
//!   inventory, keyed by adapter LUID and CCD target id) and the versioned
//!   full-topology recovery model. The Pier keeps only the CCD, NVAPI and
//!   `IddCx` calls that enumerate and apply.
//! - [`windows_settle`]: whether Windows has settled on a committed
//!   multi-display plan (the capture-capable outputs at their rectangles,
//!   each planned path at its turn), over [`applied_topology`].
//! - [`windows_advanced_colour`]: when a Windows session display's colour
//!   state (SDR, WCG or HDR composition and the user's HDR toggle) admits
//!   capture, which HDR toggle to change, and what to restore. The Pier
//!   keeps only the `DisplayConfig` calls that read and set it.
//! - [`edid_provisioning`]: whether a GPU may have a display's EDID
//!   written to recreate the Deck's exact display, and what a session gets
//!   when it may not (the attached display's own modes, reported, or a
//!   refusal before any change).
//! - [`xorg_gpu`]: which PCI GPU a dedicated NVIDIA Xorg `Device` section
//!   names (`BusID`), decided from host-reported PCI facts, so a template
//!   never carries one machine's GPU address to another.
//!
//! # Dependency and runtime boundary
//!
//! The crate depends on exactly `arcen-media` (for
//! [`arcen_media::MAX_MULTI_MONITOR_COUNT`] and the shared region value
//! objects) and `arcen-telemetry` (for
//! [`arcen_telemetry::CorrelationId`]). It embeds no executor, no timer, no
//! thread, no task, and no I/O; every transition is an ordinary
//! [`core::future::Future`] the host drives on its own runtime. It never
//! names a host queue, child process, display handle, protocol message, or
//! network type: everything host-shaped enters through an associated type or
//! a caller-supplied closure.
//!
//! Because the crate carries no dev-dependency either, its own tests drive
//! futures with an in-crate `block_on` helper rather than a runtime attribute
//! macro.

#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

pub mod admission;
pub mod applied;
pub mod applied_topology;
pub mod atomic_start;
pub mod closest_fit;
pub mod composed_desktop;
pub mod console_layout;
pub mod deck_desktop;
pub mod desk_layout;
pub mod display_authority;
pub mod display_lease;
pub mod display_mirror;
pub mod display_truth;
pub mod edid;
pub mod edid_provisioning;
pub mod fairness;
pub mod mode_fit;
pub mod nvidia_heads;
pub mod provider;
pub mod requested_desktop;
pub mod ui_scale;
pub mod virtual_topology;
pub mod windows_advanced_colour;
pub mod windows_multi_monitor;
pub mod windows_recovery;
pub mod windows_served_outputs;
pub mod windows_settle;
pub mod windows_topology;
pub mod xorg_gpu;
pub mod xorg_screen;

#[cfg(test)]
mod block_on;

pub use admission::{
    AdmissionGates, AdmissionOutcome, AdmissionRejection, AdmissionStage, Availability,
    CarrierMismatch, DegradeReason, GateClosed, NegotiationEvidence, NegotiationStage,
    OfferEncoder, OfferPolicy, OfferWithheld, OfferedRegionPolicy, admit, admit_offered,
    negotiate_offered, offer_max_monitors, select_carrier,
};
pub use applied::{
    AppliedRegion, AppliedRegionAssembler, OriginTranslation, OriginTranslationOverflow,
    RegionReason, RegionReasons, assemble_applied_regions, published_region_reason,
};
pub use atomic_start::{
    AtomicStartFailure, RollbackFailure, start_all_concurrently_or_rollback, start_all_or_rollback,
};
pub use edid::{
    ArcenEdid, ArcenEdidKind, DetailedTiming, EDID_DISPLAYID_LEN, EDID_HDR10_LEN,
    EDID_MANUFACTURER_ID, EdidRequest, HDR10_MAX_TMDS_CHARACTER_RATE_MHZ, MONITOR_NAME,
    cvt_reduced_blanking, cvt_reduced_blanking_displayid, generate, generate_extended,
    generate_hdr10, generate_named, hdr10_link_fits, hdr10_refresh_hz, preferred_size, validate,
    validate_extended,
};
pub use fairness::{FairRoster, RosterError, ServiceOrder};
pub use nvidia_heads::{
    MAX_NVIDIA_DISPLAY_NAME_BYTES, NvidiaDisplayDevice, NvidiaDisplayNamesError, NvidiaRandrNames,
    NvidiaXorgOutput, choose_nvidia_xorg_heads, is_nvidia_dfp_head_token, nvidia_dfp_head_index,
    parse_nvidia_xorg_outputs, rank_nvidia_xorg_heads,
};
pub use provider::{
    BindFailure, CapabilityMismatch, CapabilityRangeError, CommittedOutput, OutputCapabilities,
    OutputContext, OutputDemand, OutputProvider, OutputStage, OutputSurface, OutputTransaction,
    OutputTransactionError, OutputTransactionState, RollbackGuarantee, ShownOutputs, admits,
};
pub use ui_scale::{
    OutputScaleChoice, OutputScaleFacts, ScaleBasis, WINDOWS_UI_SCALE_PERCENTS, WindowsUiScale,
    choose_output_scale,
};
pub use virtual_topology::{
    VirtualOutputLimits, VirtualOutputPlan, VirtualTopologyError, VirtualTopologyPlan,
    plan_virtual_topology,
};
pub use windows_multi_monitor::{
    AdminHeadlessMode, WindowsCcdModePlan, WindowsCcdOutputKind, WindowsMultiMonitorAdapter,
    WindowsMultiMonitorPolicy, WindowsMultiMonitorRefusal, WindowsMultiMonitorSelection,
    WindowsMultiMonitorSelectionReason, resolve_windows_multi_monitor_adapter,
    windows_ccd_mode_plan,
};
pub use xorg_gpu::{
    BoundDriver, GpuCandidate, NVIDIA_PCI_VENDOR, PciAddress, PciAddressError, XorgGpuDecision,
    XorgTemplateError, apply_bus_id, decide_xorg_gpu, resolve_xorg_gpu,
};
pub use xorg_screen::{
    RenderedScreen, SessionScreen, raised_virtual, with_session_screen, without_virtual,
};
