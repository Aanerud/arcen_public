// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! A Deck's Match My Layout request, negotiated against the offer a Pier sent.
//!
//! Every Pier checks an authenticated `AuthResponse.multi_monitor_v1` sidecar
//! the same three ways, in the same order, before it plans anything:
//!
//! 1. the request against the exact pre-authentication offer this connection
//!    sent: an offer that is itself valid, a request within its monitor count
//!    and rotations, and at least one carrier both sides support;
//! 2. the carrier the Pier applies: its own preference first, otherwise the
//!    first common carrier in the Deck's order;
//! 3. the request converted into the validated [`RequestedMonitorTopology`].
//!
//! [`negotiate_regions`] is that sequence. Each failure keeps the step that
//! produced it ([`NegotiationFailure`]); a missing carrier is found by the
//! offer check, as the protocol reports it. Nothing here reads a host's
//! outputs or decides what to serve: that follows in `arcen_outputs`.

use arcen_protocol::messages::{
    AdvertisedMultiMonitorOffer, AuthMultiMonitorOfferMsg, AuthMultiMonitorRequestMsg,
    MultiMonitorCarrierMsg, MultiMonitorValidationError,
};

use crate::{MediaContractError, RequestedMonitorTopology};

/// A Match My Layout request that fits the offer this connection sent.
///
/// Built only by [`negotiate_regions`]: holding one is the proof that the
/// request was checked against the offer, that `carrier` is common to both
/// sides, and that the topology is valid. The topology keeps the Deck's
/// roster order and its client display ids.
#[derive(Debug, Clone, PartialEq)]
pub struct NegotiatedRegions<C> {
    topology: RequestedMonitorTopology,
    carrier: C,
}

impl<C> NegotiatedRegions<C> {
    /// The requested topology, in the Deck's roster order.
    #[must_use]
    pub const fn topology(&self) -> &RequestedMonitorTopology {
        &self.topology
    }

    /// The carrier the Pier applies.
    #[must_use]
    pub const fn carrier(&self) -> &C {
        &self.carrier
    }
}

/// Why a request does not fit the offer, by the step that found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NegotiationFailure {
    /// The offer is invalid, or the request exceeds it (monitor count,
    /// rotations) or shares no carrier with it.
    Offer(MultiMonitorValidationError),
    /// No carrier could be selected after the offer check passed.
    Carrier(MultiMonitorValidationError),
    /// The request is not a valid topology.
    Request(MediaContractError),
}

impl NegotiationFailure {
    /// This failure as a host's own reason: a request that does not fit the
    /// offer or shares no carrier with it (`exceeds_offer`), or a request
    /// that is not a valid topology (`invalid_request`).
    pub fn into_reason<E>(
        self,
        exceeds_offer: impl FnOnce(MultiMonitorValidationError) -> E,
        invalid_request: impl FnOnce(MediaContractError) -> E,
    ) -> E {
        match self {
            Self::Offer(error) | Self::Carrier(error) => exceeds_offer(error),
            Self::Request(error) => invalid_request(error),
        }
    }
}

impl std::fmt::Display for NegotiationFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Offer(error) => write!(formatter, "the request does not fit the offer: {error}"),
            Self::Carrier(error) => write!(formatter, "no common carrier: {error}"),
            Self::Request(error) => write!(formatter, "the requested topology is invalid: {error}"),
        }
    }
}

impl std::error::Error for NegotiationFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Offer(error) | Self::Carrier(error) => Some(error),
            Self::Request(error) => Some(error),
        }
    }
}

/// Negotiates `request` against `offer`, the offer this connection sent.
///
/// `preferred` is the Pier's carrier preference; when it names no common
/// carrier, the Deck's first common carrier is applied.
///
/// # Errors
///
/// Returns the first step's [`NegotiationFailure`], in the order above.
pub fn negotiate_regions(
    offer: &AuthMultiMonitorOfferMsg,
    request: &AuthMultiMonitorRequestMsg,
    preferred: &[MultiMonitorCarrierMsg],
) -> Result<NegotiatedRegions<MultiMonitorCarrierMsg>, NegotiationFailure> {
    let advertised =
        AdvertisedMultiMonitorOffer::from_offer(offer).map_err(NegotiationFailure::Offer)?;
    advertised
        .validate_request(request)
        .map_err(NegotiationFailure::Offer)?;
    let carrier = advertised
        .select_carrier(request, preferred)
        .map_err(NegotiationFailure::Carrier)?;
    let topology = RequestedMonitorTopology::try_from(request.requested_topology())
        .map_err(NegotiationFailure::Request)?;
    Ok(NegotiatedRegions { topology, carrier })
}

#[cfg(test)]
mod tests {
    use arcen_protocol::messages::{
        ClientDisplayId, MonitorQualityIntentMsg, RequestedMonitorDescriptorMsg,
        RequestedMonitorTopologyMsg, RotationMsg, SafeAreaPolicyMsg,
    };

    use super::*;

    #[test]
    fn a_failure_is_named_as_the_offer_or_the_request_it_came_from() {
        let name = |failure: NegotiationFailure| {
            failure.into_reason(|_| "exceeds the offer", |_| "invalid request")
        };
        assert_eq!(
            name(NegotiationFailure::Carrier(
                MultiMonitorValidationError::NoCommonAuthCarrier
            )),
            "exceeds the offer"
        );
        assert_eq!(
            name(NegotiationFailure::Request(
                MediaContractError::PrimaryMonitorCount(0)
            )),
            "invalid request"
        );
    }

    const MUXED: MultiMonitorCarrierMsg = MultiMonitorCarrierMsg::MuxedReliableStream;
    const PER_MONITOR: MultiMonitorCarrierMsg = MultiMonitorCarrierMsg::PerMonitorReliableStream;

    fn monitor(
        id: &str,
        x: i32,
        primary: bool,
        rotation: RotationMsg,
    ) -> RequestedMonitorDescriptorMsg {
        RequestedMonitorDescriptorMsg {
            client_display_id: ClientDisplayId::new(id.to_owned()).expect("id"),
            client_monitor_id: u32::try_from(x / 1_920 + 1).expect("id"),
            x,
            y: 0,
            width_px: 1_920,
            height_px: 1_080,
            logical_width: 1_920,
            logical_height: 1_080,
            scale: 1.0,
            refresh_hz: 60,
            rotation,
            is_primary: primary,
            name: id.to_owned(),
            width_mm: 0.0,
            height_mm: 0.0,
            vendor: 0,
            model: 0,
            serial: 0,
            edid: String::new(),
            color: None,
            safe_area_policy: SafeAreaPolicyMsg::StandardFullscreen,
            quality_intent: MonitorQualityIntentMsg::HostDefault,
        }
    }

    fn request(
        monitors: Vec<RequestedMonitorDescriptorMsg>,
        carriers: Vec<MultiMonitorCarrierMsg>,
    ) -> AuthMultiMonitorRequestMsg {
        AuthMultiMonitorRequestMsg::new(
            RequestedMonitorTopologyMsg::new(monitors).expect("topology"),
            carriers,
        )
        .expect("request")
    }

    fn two(carriers: Vec<MultiMonitorCarrierMsg>) -> AuthMultiMonitorRequestMsg {
        request(
            vec![
                monitor("side", 1_920, false, RotationMsg::Degrees0),
                monitor("main", 0, true, RotationMsg::Degrees0),
            ],
            carriers,
        )
    }

    fn offer(
        max: u8,
        rotations: Vec<RotationMsg>,
        carriers: Vec<MultiMonitorCarrierMsg>,
    ) -> AuthMultiMonitorOfferMsg {
        AuthMultiMonitorOfferMsg::new(max, rotations, carriers).expect("offer")
    }

    #[test]
    fn a_request_within_the_offer_keeps_the_deck_roster_and_ids() {
        let negotiated = negotiate_regions(
            &offer(4, RotationMsg::ALL.to_vec(), vec![MUXED]),
            &two(vec![MUXED]),
            &[MUXED],
        )
        .expect("negotiated");
        assert_eq!(*negotiated.carrier(), MUXED);
        let ids: Vec<_> = negotiated
            .topology()
            .monitors()
            .iter()
            .map(|monitor| monitor.monitor().identity.id.as_str())
            .collect();
        assert_eq!(ids, ["side", "main"]);
        assert_eq!(
            negotiated.topology().primary().monitor().identity.id,
            "main"
        );
    }

    #[test]
    fn each_offer_violation_is_found_by_the_offer_step() {
        let cases = [
            (
                offer(1, RotationMsg::ALL.to_vec(), vec![MUXED]),
                two(vec![MUXED]),
            ),
            (
                offer(4, vec![RotationMsg::Degrees0], vec![MUXED]),
                request(
                    vec![
                        monitor("main", 0, true, RotationMsg::Degrees0),
                        monitor("side", 1_920, false, RotationMsg::Degrees90),
                    ],
                    vec![MUXED],
                ),
            ),
            (
                offer(4, RotationMsg::ALL.to_vec(), vec![MUXED]),
                two(vec![PER_MONITOR]),
            ),
        ];
        let found: Vec<_> = cases
            .iter()
            .map(|(offer, request)| negotiate_regions(offer, request, &[MUXED]))
            .collect();
        assert!(matches!(
            found[0],
            Err(NegotiationFailure::Offer(
                MultiMonitorValidationError::RequestedMonitorCountExceedsMax {
                    count: 2,
                    max_monitors: 1
                }
            ))
        ));
        assert!(matches!(
            found[1],
            Err(NegotiationFailure::Offer(
                MultiMonitorValidationError::UnsupportedRequestedRotation { .. }
            ))
        ));
        assert_eq!(
            found[2],
            Err(NegotiationFailure::Offer(
                MultiMonitorValidationError::NoCommonAuthCarrier
            ))
        );
    }
}
