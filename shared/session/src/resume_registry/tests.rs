// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The registry's own suite: moved from the Linux Pier with the registry
//! (#625 step 2), including the step-1 characterisation, which pins the
//! behaviour the move preserves.

#![allow(clippy::too_many_lines, clippy::cast_possible_truncation)]

use super::*;
use arcen_identity::{
    DirectResumeValidationContext, LogindSessionId, validate_direct_resume_grant,
};
use std::sync::atomic::{AtomicU64, Ordering};

/// What the test owner is told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OwnerCommand {
    Terminal,
    PierShutdown,
}

#[derive(Debug, Clone)]
struct TestOwner(std::sync::mpsc::Sender<OwnerCommand>);

impl OwnerRoute for TestOwner {
    fn terminal(&self) {
        let _ = self.0.send(OwnerCommand::Terminal);
    }

    fn host_stopping(&self) {
        let _ = self.0.send(OwnerCommand::PierShutdown);
    }
}

/// The owner's mailbox, shaped like the Pier's.
mod mpsc {
    pub(super) type UnboundedReceiver<T> = std::sync::mpsc::Receiver<T>;

    pub(super) fn unbounded_channel() -> (super::TestOwner, UnboundedReceiver<super::OwnerCommand>)
    {
        let (sender, receiver) = std::sync::mpsc::channel();
        (super::TestOwner(sender), receiver)
    }
}

type ResumeRegistry = super::ResumeRegistry<TestOwner>;

struct FakeClock {
    epoch: AtomicU64,
}

impl FakeClock {
    fn new(epoch: u64) -> Arc<Self> {
        Arc::new(Self {
            epoch: AtomicU64::new(epoch),
        })
    }

    fn set(&self, epoch: u64) {
        self.epoch.store(epoch, Ordering::Release);
    }
}

impl ResumeClock for FakeClock {
    fn monotonic_millis(&self) -> MonotonicMillis {
        MonotonicMillis::new(u128::from(self.epoch.load(Ordering::Acquire)) * 1_000)
    }

    fn epoch_seconds(&self) -> Result<u64, ResumeRegistryError> {
        Ok(self.epoch.load(Ordering::Acquire))
    }
}

fn bindings(suffix: &str) -> ResumeBindings {
    let (disclaimer_digest, disclaimer_version) = no_disclaimer_binding().unwrap();
    ResumeBindings {
        host_identity: HostIdentity::new(format!("spki-sha256:{suffix}")).unwrap(),
        active_session_id: ActiveHostSessionId::new("linux-logind:c7").unwrap(),
        native_principal: NativePrincipal::Linux {
            uid: 1001,
            logind_session_id: LogindSessionId::new("c7").unwrap(),
        },
        holder_nonce: DeckHolderNonce::new([3; 32]),
        disclaimer_digest,
        disclaimer_version,
        topology: TopologyBinding([9; 32]),
    }
}

/// A session the Windows Pier registers: SID and WTS session.
fn windows_bindings(suffix: &str) -> ResumeBindings {
    let mut bindings = bindings(suffix);
    bindings.active_session_id = ActiveHostSessionId::new("windows-wts:7").unwrap();
    bindings.native_principal = windows_principal("S-1-5-21-1-2-3-1001", 7);
    bindings
}

fn windows_principal(sid: &str, wts_session_id: u32) -> NativePrincipal {
    NativePrincipal::Windows {
        sid: arcen_identity::WindowsSid::new(sid).unwrap(),
        wts_session_id,
    }
}

// The grant tag is plain HMAC-SHA256; this vector was produced by an
// independent implementation, so the provider behind it can change without
// changing a grant's bytes.
#[test]
fn resume_hmac_matches_the_known_hmac_sha256_vector() {
    let key = RingResumeKey { bytes: [0x5a; 32] };
    let tag = key.sign(b"arcen resume grant canonical bytes").unwrap();
    let expected = "f6b85e769a273cd2f1a016d9615319d35fa5e74ea6dbf74586248a6752f611f9";
    let hex: String = tag.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(hex, expected);
}

#[test]
fn resume_hmac_rejects_tamper_and_debug_never_contains_key() {
    let key = RingResumeKey { bytes: [0x5a; 32] };
    let signature = key.sign(b"canonical").unwrap();
    assert!(key.verify(b"canonical", &signature).is_ok());
    assert!(key.verify(b"tampered", &signature).is_err());
    let registry = ResumeRegistry {
        key,
        clock: FakeClock::new(1_000),
        incarnations: std::sync::atomic::AtomicU64::new(0),
        entry: Mutex::new(None),
        superseded: Mutex::new(None),
    };
    let debug = format!("{registry:?}");
    assert!(!debug.contains("5a"));
    assert!(debug.contains("<redacted>"));
}

#[test]
fn token_validation_binds_host_uid_logind_session_holder_disclaimer_and_time() {
    let clock = FakeClock::new(1_000);
    let registry = ResumeRegistry::with_clock(clock.clone()).unwrap();
    let expected = bindings("host-a");
    let policy = ReconnectPolicy::new(60).unwrap();
    let nonce = [4; 32];
    let token = registry
        .sign_claims(&expected, 8, nonce, policy, 1_000)
        .unwrap();

    let validate = |bindings: &ResumeBindings, holder: DeckHolderNonce, now| {
        validate_direct_resume_grant(
            &registry.key,
            &token,
            DirectResumeValidationContext {
                expected_host_identity: &bindings.host_identity,
                expected_active_session_id: &bindings.active_session_id,
                expected_native_principal: &bindings.native_principal,
                expected_holder_nonce: holder,
                expected_generation: 8,
                expected_nonce: DirectResumeNonce::new(nonce),
                expected_disclaimer_digest: bindings.disclaimer_digest,
                expected_disclaimer_version: &bindings.disclaimer_version,
                now_epoch_seconds: now,
            },
        )
    };
    assert!(validate(&expected, expected.holder_nonce, 1_000).is_ok());
    let mut tampered = token.expose_for_transport().as_bytes().to_vec();
    let last = tampered.last_mut().unwrap();
    *last = if *last == b'0' { b'1' } else { b'0' };
    let tampered = DirectResumeGrantToken::parse(String::from_utf8(tampered).unwrap()).unwrap();
    assert!(matches!(
        validate_direct_resume_grant(
            &registry.key,
            &tampered,
            DirectResumeValidationContext {
                expected_host_identity: &expected.host_identity,
                expected_active_session_id: &expected.active_session_id,
                expected_native_principal: &expected.native_principal,
                expected_holder_nonce: expected.holder_nonce,
                expected_generation: 8,
                expected_nonce: DirectResumeNonce::new(nonce),
                expected_disclaimer_digest: expected.disclaimer_digest,
                expected_disclaimer_version: &expected.disclaimer_version,
                now_epoch_seconds: 1_000,
            },
        ),
        Err(DirectResumeValidationError::Signature(_) | DirectResumeValidationError::Claims(_))
    ));

    let changed_host = bindings("host-b");
    assert!(matches!(
        validate(&changed_host, expected.holder_nonce, 1_000),
        Err(DirectResumeValidationError::Claims(
            DirectResumeError::HostIdentityMismatch
        ))
    ));
    let mut changed_principal = expected.clone();
    changed_principal.native_principal = NativePrincipal::Linux {
        uid: 1002,
        logind_session_id: LogindSessionId::new("c7").unwrap(),
    };
    assert!(matches!(
        validate(&changed_principal, expected.holder_nonce, 1_000),
        Err(DirectResumeValidationError::Claims(
            DirectResumeError::NativePrincipalMismatch
        ))
    ));
    changed_principal.native_principal = NativePrincipal::Linux {
        uid: 1001,
        logind_session_id: LogindSessionId::new("c8").unwrap(),
    };
    assert!(matches!(
        validate(&changed_principal, expected.holder_nonce, 1_000),
        Err(DirectResumeValidationError::Claims(
            DirectResumeError::NativePrincipalMismatch
        ))
    ));
    let mut changed_session = expected.clone();
    changed_session.active_session_id = ActiveHostSessionId::new("linux-logind:c8").unwrap();
    assert!(matches!(
        validate(&changed_session, expected.holder_nonce, 1_000),
        Err(DirectResumeValidationError::Claims(
            DirectResumeError::ActiveSessionMismatch
        ))
    ));
    assert!(matches!(
        validate(&expected, DeckHolderNonce::new([5; 32]), 1_000),
        Err(DirectResumeValidationError::Claims(
            DirectResumeError::HolderNonceMismatch
        ))
    ));
    let mut changed_disclaimer = expected.clone();
    changed_disclaimer.disclaimer_version = DisclaimerVersion::new("changed").unwrap();
    assert!(matches!(
        validate(&changed_disclaimer, expected.holder_nonce, 1_000),
        Err(DirectResumeValidationError::Claims(
            DirectResumeError::DisclaimerVersionMismatch
        ))
    ));
    changed_disclaimer = expected.clone();
    changed_disclaimer.disclaimer_digest =
        DisclaimerDigest::parse_lower_hex(&"01".repeat(32)).unwrap();
    assert!(matches!(
        validate(&changed_disclaimer, expected.holder_nonce, 1_000),
        Err(DirectResumeValidationError::Claims(
            DirectResumeError::DisclaimerDigestMismatch
        ))
    ));
    assert!(validate(&expected, expected.holder_nonce, 1_060).is_ok());
    clock.set(1_120);
    assert!(matches!(
        validate(&expected, expected.holder_nonce, 1_120),
        Err(DirectResumeValidationError::Claims(
            DirectResumeError::Expired
        ))
    ));
}

#[test]
fn token_validation_binds_host_sid_wts_session_holder_disclaimer_and_time() {
    let clock = FakeClock::new(1_000);
    let registry = ResumeRegistry::with_clock(clock.clone()).unwrap();
    let expected = windows_bindings("host-a");
    let policy = ReconnectPolicy::new(60).unwrap();
    let nonce = [4; 32];
    let token = registry
        .sign_claims(&expected, 8, nonce, policy, 1_000)
        .unwrap();

    let validate = |bindings: &ResumeBindings, holder: DeckHolderNonce, now| {
        validate_direct_resume_grant(
            &registry.key,
            &token,
            DirectResumeValidationContext {
                expected_host_identity: &bindings.host_identity,
                expected_active_session_id: &bindings.active_session_id,
                expected_native_principal: &bindings.native_principal,
                expected_holder_nonce: holder,
                expected_generation: 8,
                expected_nonce: DirectResumeNonce::new(nonce),
                expected_disclaimer_digest: bindings.disclaimer_digest,
                expected_disclaimer_version: &bindings.disclaimer_version,
                now_epoch_seconds: now,
            },
        )
    };
    assert!(validate(&expected, expected.holder_nonce, 1_000).is_ok());
    let mut tampered = token.expose_for_transport().as_bytes().to_vec();
    let last = tampered.last_mut().unwrap();
    *last = if *last == b'0' { b'1' } else { b'0' };
    let tampered = DirectResumeGrantToken::parse(String::from_utf8(tampered).unwrap()).unwrap();
    assert!(matches!(
        validate_direct_resume_grant(
            &registry.key,
            &tampered,
            DirectResumeValidationContext {
                expected_host_identity: &expected.host_identity,
                expected_active_session_id: &expected.active_session_id,
                expected_native_principal: &expected.native_principal,
                expected_holder_nonce: expected.holder_nonce,
                expected_generation: 8,
                expected_nonce: DirectResumeNonce::new(nonce),
                expected_disclaimer_digest: expected.disclaimer_digest,
                expected_disclaimer_version: &expected.disclaimer_version,
                now_epoch_seconds: 1_000,
            },
        ),
        Err(DirectResumeValidationError::Signature(_) | DirectResumeValidationError::Claims(_))
    ));

    let changed_host = windows_bindings("host-b");
    assert!(matches!(
        validate(&changed_host, expected.holder_nonce, 1_000),
        Err(DirectResumeValidationError::Claims(
            DirectResumeError::HostIdentityMismatch
        ))
    ));
    let mut changed_principal = expected.clone();
    changed_principal.native_principal = windows_principal("S-1-5-21-1-2-3-1002", 7);
    assert!(matches!(
        validate(&changed_principal, expected.holder_nonce, 1_000),
        Err(DirectResumeValidationError::Claims(
            DirectResumeError::NativePrincipalMismatch
        ))
    ));
    changed_principal.native_principal = windows_principal("S-1-5-21-1-2-3-1001", 8);
    assert!(matches!(
        validate(&changed_principal, expected.holder_nonce, 1_000),
        Err(DirectResumeValidationError::Claims(
            DirectResumeError::NativePrincipalMismatch
        ))
    ));
    let mut changed_session = expected.clone();
    changed_session.active_session_id = ActiveHostSessionId::new("windows-wts:8").unwrap();
    assert!(matches!(
        validate(&changed_session, expected.holder_nonce, 1_000),
        Err(DirectResumeValidationError::Claims(
            DirectResumeError::ActiveSessionMismatch
        ))
    ));
    assert!(matches!(
        validate(&expected, DeckHolderNonce::new([5; 32]), 1_000),
        Err(DirectResumeValidationError::Claims(
            DirectResumeError::HolderNonceMismatch
        ))
    ));
    let mut changed_disclaimer = expected.clone();
    changed_disclaimer.disclaimer_version = DisclaimerVersion::new("changed").unwrap();
    assert!(matches!(
        validate(&changed_disclaimer, expected.holder_nonce, 1_000),
        Err(DirectResumeValidationError::Claims(
            DirectResumeError::DisclaimerVersionMismatch
        ))
    ));
    changed_disclaimer = expected.clone();
    changed_disclaimer.disclaimer_digest =
        DisclaimerDigest::parse_lower_hex(&"01".repeat(32)).unwrap();
    assert!(matches!(
        validate(&changed_disclaimer, expected.holder_nonce, 1_000),
        Err(DirectResumeValidationError::Claims(
            DirectResumeError::DisclaimerDigestMismatch
        ))
    ));
    assert!(validate(&expected, expected.holder_nonce, 1_060).is_ok());
    clock.set(1_120);
    assert!(matches!(
        validate(&expected, expected.holder_nonce, 1_120),
        Err(DirectResumeValidationError::Claims(
            DirectResumeError::Expired
        ))
    ));
}

#[test]
fn direct_slot_has_exactly_one_concurrent_winner() {
    let slot = Arc::new(Mutex::new(DirectResumeSlot::new(9, [7; 32])));
    let barrier = Arc::new(std::sync::Barrier::new(9));
    let winners = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut threads = Vec::new();
    for index in 0..8_u8 {
        let slot = Arc::clone(&slot);
        let barrier = Arc::clone(&barrier);
        let winners = Arc::clone(&winners);
        threads.push(std::thread::spawn(move || {
            barrier.wait();
            if matches!(
                slot.lock()
                    .unwrap()
                    .compare_and_rotate(9, &[7; 32], [index; 32]),
                DirectResumeSlotResult::Rotated { .. }
            ) {
                winners.fetch_add(1, Ordering::AcqRel);
            }
        }));
    }
    barrier.wait();
    for thread in threads {
        thread.join().unwrap();
    }
    assert_eq!(winners.load(Ordering::Acquire), 1);
}

#[test]
fn lost_successor_predecessor_is_terminal_then_cleanup_reopens_registration() {
    let clock = FakeClock::new(2_000);
    let registry = ResumeRegistry::with_clock(clock).unwrap();
    let mut response = AuthResponse::resume("03".repeat(32), "placeholder");
    let mut expected = bindings("host-a");
    expected.topology = TopologyBinding::from_response(&response).unwrap();
    let (owner, commands) = mpsc::unbounded_channel();
    let IssuedGrant {
        registration: active_session_id,
        grant,
    } = registry
        .issue_initial(
            expected.clone(),
            ReconnectPolicy::new(60).unwrap(),
            owner,
            &arcen_telemetry::CorrelationId::parse_uuid(
                "00000000-0000-4000-8000-000000000001".to_string(),
            )
            .unwrap(),
        )
        .unwrap();
    response.resume_grant = Some(grant.expose_for_transport().to_string());
    registry.mark_detached(&active_session_id).unwrap();
    assert!(registry.resume_handshake_available().unwrap());
    let attempt_id = arcen_telemetry::CorrelationId::parse_uuid(
        "00000000-0000-4000-8000-000000000002".to_string(),
    )
    .unwrap();
    let permit = registry
        .prepare_resume(&response, &expected.host_identity, &attempt_id)
        .unwrap();
    let (reserved, _) = permit.reserved.as_ref().unwrap();
    assert!(!reserved.successor_grant.expose_for_transport().is_empty());
    assert_eq!(reserved.window_secs, 60);
    registry.mark_detached(&active_session_id).unwrap();

    let replay = registry
        .prepare_resume(&response, &expected.host_identity, &attempt_id)
        .unwrap_err();
    assert_eq!(replay.code, ResumeErrorCode::Replayed);
    assert!(replay.terminal);
    replay.notify_terminal_owner();
    assert!(matches!(commands.try_recv(), Ok(OwnerCommand::Terminal)));
    {
        let guard = registry.entry.lock().unwrap();
        let entry = guard.as_ref().unwrap();
        assert_eq!(entry.state, EntryState::Draining);
        assert!(entry.slot.current().is_none());
    }

    assert!(!registry.resume_handshake_available().unwrap());

    registry.complete_drain(&active_session_id).unwrap();
    let (new_owner, _new_commands) = mpsc::unbounded_channel();
    assert!(
        registry
            .issue_initial(
                expected,
                ReconnectPolicy::new(60).unwrap(),
                new_owner,
                &arcen_telemetry::CorrelationId::from_uuid_v4_bytes([3; 16]),
            )
            .is_ok()
    );
}

#[test]
fn exact_predecessor_cannot_drain_an_attached_session() {
    let registry = ResumeRegistry::with_clock(FakeClock::new(2_000)).unwrap();
    let mut response = AuthResponse::resume("03".repeat(32), "placeholder");
    let mut expected = bindings("host-a");
    expected.topology = TopologyBinding::from_response(&response).unwrap();
    let (owner, commands) = mpsc::unbounded_channel();
    let IssuedGrant {
        registration: active_session_id,
        grant: predecessor,
    } = registry
        .issue_initial(
            expected.clone(),
            ReconnectPolicy::new(60).unwrap(),
            owner,
            &arcen_telemetry::CorrelationId::from_uuid_v4_bytes([1; 16]),
        )
        .unwrap();
    let _successor = registry.refresh_grant(&active_session_id).unwrap();
    response.resume_grant = Some(predecessor.expose_for_transport().to_string());

    let rejection = registry
        .prepare_resume(
            &response,
            &expected.host_identity,
            &arcen_telemetry::CorrelationId::from_uuid_v4_bytes([2; 16]),
        )
        .unwrap_err();
    assert_eq!(rejection.code, ResumeErrorCode::Replayed);
    assert!(!rejection.terminal);
    rejection.notify_terminal_owner();
    assert!(commands.try_recv().is_err());
    let entry = registry.entry.lock().unwrap();
    let entry = entry.as_ref().unwrap();
    assert_eq!(entry.state, EntryState::Attached);
    assert!(entry.slot.current().is_some());
}

#[test]
fn token_older_than_exact_predecessor_cannot_drain() {
    let registry = ResumeRegistry::with_clock(FakeClock::new(2_000)).unwrap();
    let mut response = AuthResponse::resume("03".repeat(32), "placeholder");
    let mut expected = bindings("host-a");
    expected.topology = TopologyBinding::from_response(&response).unwrap();
    let (owner, commands) = mpsc::unbounded_channel();
    let IssuedGrant {
        registration: active_session_id,
        grant: generation_one,
    } = registry
        .issue_initial(
            expected.clone(),
            ReconnectPolicy::new(60).unwrap(),
            owner,
            &arcen_telemetry::CorrelationId::from_uuid_v4_bytes([1; 16]),
        )
        .unwrap();
    let _generation_two = registry.refresh_grant(&active_session_id).unwrap();
    let _generation_three = registry.refresh_grant(&active_session_id).unwrap();
    response.resume_grant = Some(generation_one.expose_for_transport().to_string());
    registry.mark_detached(&active_session_id).unwrap();

    let rejection = registry
        .prepare_resume(
            &response,
            &expected.host_identity,
            &arcen_telemetry::CorrelationId::from_uuid_v4_bytes([2; 16]),
        )
        .unwrap_err();
    assert_eq!(rejection.code, ResumeErrorCode::Replayed);
    assert!(!rejection.terminal);
    rejection.notify_terminal_owner();
    assert!(commands.try_recv().is_err());
    let guard = registry.entry.lock().unwrap();
    let entry = guard.as_ref().unwrap();
    assert_eq!(entry.state, EntryState::Detached);
    assert_eq!(entry.slot.current().unwrap().0, 3);
}

#[test]
fn concurrent_authenticated_predecessor_has_one_terminal_winner() {
    let registry = ResumeRegistry::with_clock(FakeClock::new(2_000)).unwrap();
    let mut response = AuthResponse::resume("03".repeat(32), "placeholder");
    let mut expected = bindings("host-a");
    expected.topology = TopologyBinding::from_response(&response).unwrap();
    let (owner, commands) = mpsc::unbounded_channel();
    let IssuedGrant {
        registration: active_session_id,
        grant: predecessor,
    } = registry
        .issue_initial(
            expected.clone(),
            ReconnectPolicy::new(60).unwrap(),
            owner,
            &arcen_telemetry::CorrelationId::from_uuid_v4_bytes([1; 16]),
        )
        .unwrap();
    registry.refresh_grant(&active_session_id).unwrap();
    response.resume_grant = Some(predecessor.expose_for_transport().to_string());
    registry.mark_detached(&active_session_id).unwrap();

    let response = Arc::new(response);
    let host_identity = Arc::new(expected.host_identity);
    let barrier = Arc::new(std::sync::Barrier::new(9));
    let terminal_winners = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut threads = Vec::new();
    for index in 0..8_u8 {
        let registry = Arc::clone(&registry);
        let response = Arc::clone(&response);
        let host_identity = Arc::clone(&host_identity);
        let barrier = Arc::clone(&barrier);
        let terminal_winners = Arc::clone(&terminal_winners);
        threads.push(std::thread::spawn(move || {
            barrier.wait();
            let rejection = registry
                .prepare_resume(
                    &response,
                    &host_identity,
                    &arcen_telemetry::CorrelationId::from_uuid_v4_bytes([index; 16]),
                )
                .unwrap_err();
            if rejection.terminal {
                terminal_winners.fetch_add(1, Ordering::AcqRel);
            }
            rejection.notify_terminal_owner();
        }));
    }
    barrier.wait();
    for thread in threads {
        thread.join().unwrap();
    }
    assert_eq!(terminal_winners.load(Ordering::Acquire), 1);
    assert!(matches!(commands.try_recv(), Ok(OwnerCommand::Terminal)));
    assert!(commands.try_recv().is_err());
}

#[test]
fn attached_refresh_after_many_windows_rotates_once_with_two_window_lifetime() {
    let clock = FakeClock::new(2_000);
    let registry = ResumeRegistry::with_clock(clock.clone()).unwrap();
    let mut response = AuthResponse::resume("03".repeat(32), "placeholder");
    let mut expected = bindings("host-a");
    expected.topology = TopologyBinding::from_response(&response).unwrap();
    let (owner, _commands) = mpsc::unbounded_channel();
    let IssuedGrant {
        registration: active_session_id,
        grant: old,
    } = registry
        .issue_initial(
            expected.clone(),
            ReconnectPolicy::new(60).unwrap(),
            owner,
            &arcen_telemetry::CorrelationId::from_uuid_v4_bytes([1; 16]),
        )
        .unwrap();
    response.resume_grant = Some(old.expose_for_transport().to_string());

    clock.set(10_000);
    let refresh = registry.refresh_grant(&active_session_id).unwrap();
    assert_eq!(refresh.window_secs, 60);
    let debug = format!("{refresh:?}");
    assert!(debug.contains("<redacted>"));
    assert!(!debug.contains(refresh.grant.expose_for_transport()));
    let (generation, nonce) = registry
        .entry
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .slot
        .current()
        .unwrap();
    let context = |now_epoch_seconds| DirectResumeValidationContext {
        expected_host_identity: &expected.host_identity,
        expected_active_session_id: &expected.active_session_id,
        expected_native_principal: &expected.native_principal,
        expected_holder_nonce: expected.holder_nonce,
        expected_generation: generation,
        expected_nonce: DirectResumeNonce::new(nonce),
        expected_disclaimer_digest: expected.disclaimer_digest,
        expected_disclaimer_version: &expected.disclaimer_version,
        now_epoch_seconds,
    };
    assert!(validate_direct_resume_grant(&registry.key, &refresh.grant, context(10_119)).is_ok());
    assert!(matches!(
        validate_direct_resume_grant(&registry.key, &refresh.grant, context(10_120)),
        Err(DirectResumeValidationError::Claims(
            DirectResumeError::Expired
        ))
    ));

    registry.mark_detached(&active_session_id).unwrap();
    assert_eq!(
        registry.refresh_grant(&active_session_id).unwrap_err(),
        ResumeRegistryError::NotAttached
    );
    let rejection = registry
        .prepare_resume(
            &response,
            &expected.host_identity,
            &arcen_telemetry::CorrelationId::from_uuid_v4_bytes([2; 16]),
        )
        .unwrap_err();
    assert_eq!(rejection.code, ResumeErrorCode::Expired);
}

#[test]
fn refresh_generation_exhaustion_revokes_and_drains() {
    let registry = ResumeRegistry::with_clock(FakeClock::new(2_000)).unwrap();
    let expected = bindings("host-a");
    let (owner, _commands) = mpsc::unbounded_channel();
    let active_session_id = registry
        .issue_initial(
            expected,
            ReconnectPolicy::new(60).unwrap(),
            owner,
            &arcen_telemetry::CorrelationId::from_uuid_v4_bytes([1; 16]),
        )
        .unwrap()
        .registration;
    registry.entry.lock().unwrap().as_mut().unwrap().slot =
        DirectResumeSlot::new(u64::MAX, [9; 32]);

    assert_eq!(
        registry.refresh_grant(&active_session_id).unwrap_err(),
        ResumeRegistryError::GenerationExhausted
    );
    let guard = registry.entry.lock().unwrap();
    let entry = guard.as_ref().unwrap();
    assert_eq!(entry.state, EntryState::Draining);
    assert!(entry.slot.current().is_none());
}

#[test]
fn registry_rejects_the_exact_expiry_without_rotating() {
    let clock = FakeClock::new(2_000);
    let registry = ResumeRegistry::with_clock(clock.clone()).unwrap();
    let mut response = AuthResponse::resume("03".repeat(32), "placeholder");
    let mut expected = bindings("host-a");
    expected.topology = TopologyBinding::from_response(&response).unwrap();
    let (owner, _commands) = mpsc::unbounded_channel();
    let IssuedGrant {
        registration: active_session_id,
        grant,
    } = registry
        .issue_initial(
            expected.clone(),
            ReconnectPolicy::new(60).unwrap(),
            owner,
            &arcen_telemetry::CorrelationId::parse_uuid(
                "00000000-0000-4000-8000-000000000001".to_string(),
            )
            .unwrap(),
        )
        .unwrap();
    response.resume_grant = Some(grant.expose_for_transport().to_string());
    registry.mark_detached(&active_session_id).unwrap();
    clock.set(2_120);

    let rejection = registry
        .prepare_resume(
            &response,
            &expected.host_identity,
            &arcen_telemetry::CorrelationId::parse_uuid(
                "00000000-0000-4000-8000-000000000002".to_string(),
            )
            .unwrap(),
        )
        .unwrap_err();
    assert_eq!(rejection.code, ResumeErrorCode::Expired);
    assert!(registry.resume_handshake_available().unwrap());
}

#[test]
fn tls_or_display_topology_mismatch_is_terminal() {
    for mismatch in ["tls", "display"] {
        let registry = ResumeRegistry::with_clock(FakeClock::new(2_000)).unwrap();
        let mut response = AuthResponse::resume("03".repeat(32), "placeholder");
        let mut expected = bindings("host-a");
        expected.topology = TopologyBinding::from_response(&response).unwrap();
        let (owner, commands) = mpsc::unbounded_channel();
        let IssuedGrant {
            registration: active_session_id,
            grant,
        } = registry
            .issue_initial(
                expected.clone(),
                ReconnectPolicy::new(60).unwrap(),
                owner,
                &arcen_telemetry::CorrelationId::parse_uuid(
                    "00000000-0000-4000-8000-000000000001".to_string(),
                )
                .unwrap(),
            )
            .unwrap();
        response.resume_grant = Some(grant.expose_for_transport().to_string());
        if mismatch == "display" {
            response.screen_width = 1_280;
        }
        registry.mark_detached(&active_session_id).unwrap();
        let host = if mismatch == "tls" {
            HostIdentity::new("spki-sha256:host-b").unwrap()
        } else {
            expected.host_identity.clone()
        };
        let rejection = registry
            .prepare_resume(
                &response,
                &host,
                &arcen_telemetry::CorrelationId::parse_uuid(
                    "00000000-0000-4000-8000-000000000002".to_string(),
                )
                .unwrap(),
            )
            .unwrap_err();
        assert_eq!(rejection.code, ResumeErrorCode::TopologyChanged);
        assert!(rejection.terminal);
        rejection.notify_terminal_owner();
        assert!(matches!(commands.try_recv(), Ok(OwnerCommand::Terminal)));
    }
}

#[test]
fn exact_predecessor_with_topology_mismatch_cannot_force_drain() {
    for mismatch in ["tls", "display"] {
        let registry = ResumeRegistry::with_clock(FakeClock::new(2_000)).unwrap();
        let mut response = AuthResponse::resume("03".repeat(32), "placeholder");
        let mut expected = bindings("host-a");
        expected.topology = TopologyBinding::from_response(&response).unwrap();
        let (owner, commands) = mpsc::unbounded_channel();
        let IssuedGrant {
            registration: active_session_id,
            grant: predecessor,
        } = registry
            .issue_initial(
                expected.clone(),
                ReconnectPolicy::new(60).unwrap(),
                owner,
                &arcen_telemetry::CorrelationId::from_uuid_v4_bytes([1; 16]),
            )
            .unwrap();
        registry.refresh_grant(&active_session_id).unwrap();
        response.resume_grant = Some(predecessor.expose_for_transport().to_string());
        if mismatch == "display" {
            response.screen_width = 1_280;
        }
        registry.mark_detached(&active_session_id).unwrap();
        let host = if mismatch == "tls" {
            HostIdentity::new("spki-sha256:host-b").unwrap()
        } else {
            expected.host_identity.clone()
        };

        let rejection = registry
            .prepare_resume(
                &response,
                &host,
                &arcen_telemetry::CorrelationId::from_uuid_v4_bytes([2; 16]),
            )
            .unwrap_err();
        assert_eq!(rejection.code, ResumeErrorCode::TopologyChanged);
        assert!(!rejection.terminal);
        rejection.notify_terminal_owner();
        assert!(commands.try_recv().is_err());
        let guard = registry.entry.lock().unwrap();
        let entry = guard.as_ref().unwrap();
        assert_eq!(entry.state, EntryState::Detached);
        assert_eq!(entry.slot.current().unwrap().0, 2);
    }
}

#[test]
fn unauthenticated_topology_mismatch_cannot_drain_the_session() {
    let registry = ResumeRegistry::with_clock(FakeClock::new(2_000)).unwrap();
    let mut response = AuthResponse::resume("03".repeat(32), "placeholder");
    let mut expected = bindings("host-a");
    expected.topology = TopologyBinding::from_response(&response).unwrap();
    let (owner, commands) = mpsc::unbounded_channel();
    let IssuedGrant {
        registration: active_session_id,
        grant,
    } = registry
        .issue_initial(
            expected.clone(),
            ReconnectPolicy::new(60).unwrap(),
            owner,
            &arcen_telemetry::CorrelationId::parse_uuid(
                "00000000-0000-4000-8000-000000000001".to_string(),
            )
            .unwrap(),
        )
        .unwrap();
    let mut tampered = grant.expose_for_transport().as_bytes().to_vec();
    *tampered.last_mut().unwrap() ^= 1;
    response.resume_grant = Some(String::from_utf8(tampered).unwrap());
    response.screen_width = 1_280;
    registry.mark_detached(&active_session_id).unwrap();

    let rejection = registry
        .prepare_resume(
            &response,
            &expected.host_identity,
            &arcen_telemetry::CorrelationId::parse_uuid(
                "00000000-0000-4000-8000-000000000002".to_string(),
            )
            .unwrap(),
        )
        .unwrap_err();
    assert_eq!(rejection.code, ResumeErrorCode::Replayed);
    assert!(commands.try_recv().is_err());
    assert!(registry.resume_handshake_available().unwrap());
}

#[test]
fn invalid_candidates_cannot_notify_owner_or_change_detached_slot() {
    let registry = ResumeRegistry::with_clock(FakeClock::new(2_000)).unwrap();
    let mut response = AuthResponse::resume("03".repeat(32), "placeholder");
    let mut expected = bindings("host-a");
    expected.topology = TopologyBinding::from_response(&response).unwrap();
    let policy = ReconnectPolicy::new(60).unwrap();
    let (owner, commands) = mpsc::unbounded_channel();
    let IssuedGrant {
        registration: active_session_id,
        grant: current,
    } = registry
        .issue_initial(
            expected.clone(),
            policy,
            owner,
            &arcen_telemetry::CorrelationId::from_uuid_v4_bytes([1; 16]),
        )
        .unwrap();
    let (_, current_nonce) = registry
        .entry
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .slot
        .current()
        .unwrap();

    let mut changed_host = expected.clone();
    changed_host.host_identity = HostIdentity::new("spki-sha256:other-host").unwrap();
    let mut changed_session = expected.clone();
    changed_session.active_session_id = ActiveHostSessionId::new("linux-logind:c8").unwrap();
    let mut changed_principal = expected.clone();
    changed_principal.native_principal = NativePrincipal::Linux {
        uid: 1002,
        logind_session_id: LogindSessionId::new("c7").unwrap(),
    };
    let mut changed_holder = expected.clone();
    changed_holder.holder_nonce = DeckHolderNonce::new([4; 32]);
    let mut changed_disclaimer = expected.clone();
    changed_disclaimer.disclaimer_digest =
        DisclaimerDigest::parse_lower_hex(&"01".repeat(32)).unwrap();
    let mut changed_disclaimer_version = expected.clone();
    changed_disclaimer_version.disclaimer_version = DisclaimerVersion::new("changed").unwrap();

    let foreign = ResumeRegistry::with_clock(FakeClock::new(2_000)).unwrap();
    let mut tampered = current.expose_for_transport().as_bytes().to_vec();
    let last = tampered.last_mut().unwrap();
    *last = if *last == b'0' { b'1' } else { b'0' };
    let candidates = vec![
        "v1.00".to_string(),
        String::from_utf8(tampered).unwrap(),
        foreign
            .sign_claims(&expected, 1, current_nonce, policy, 2_000)
            .unwrap()
            .expose_for_transport()
            .to_string(),
        registry
            .sign_claims(&changed_host, 1, current_nonce, policy, 2_000)
            .unwrap()
            .expose_for_transport()
            .to_string(),
        registry
            .sign_claims(&changed_session, 1, current_nonce, policy, 2_000)
            .unwrap()
            .expose_for_transport()
            .to_string(),
        registry
            .sign_claims(&changed_principal, 1, current_nonce, policy, 2_000)
            .unwrap()
            .expose_for_transport()
            .to_string(),
        registry
            .sign_claims(&changed_holder, 1, current_nonce, policy, 2_000)
            .unwrap()
            .expose_for_transport()
            .to_string(),
        registry
            .sign_claims(&changed_disclaimer, 1, current_nonce, policy, 2_000)
            .unwrap()
            .expose_for_transport()
            .to_string(),
        registry
            .sign_claims(&changed_disclaimer_version, 1, current_nonce, policy, 2_000)
            .unwrap()
            .expose_for_transport()
            .to_string(),
        registry
            .sign_claims(&expected, 1, [8; 32], policy, 2_000)
            .unwrap()
            .expose_for_transport()
            .to_string(),
        registry
            .sign_claims(&expected, 2, [8; 32], policy, 2_000)
            .unwrap()
            .expose_for_transport()
            .to_string(),
        registry
            .sign_claims(&expected, 1, current_nonce, policy, 1_880)
            .unwrap()
            .expose_for_transport()
            .to_string(),
        registry
            .sign_claims(&expected, 1, current_nonce, policy, 2_001)
            .unwrap()
            .expose_for_transport()
            .to_string(),
    ];
    registry.mark_detached(&active_session_id).unwrap();

    response.resume_grant = Some(current.expose_for_transport().to_string());
    response.resume_holder_nonce = Some("04".repeat(32));
    let wrong_holder = registry
        .prepare_resume(
            &response,
            &expected.host_identity,
            &arcen_telemetry::CorrelationId::from_uuid_v4_bytes([15; 16]),
        )
        .unwrap_err();
    wrong_holder.notify_terminal_owner();
    response.resume_holder_nonce = Some("03".repeat(32));

    for (index, candidate) in candidates.into_iter().enumerate() {
        response.resume_grant = Some(candidate);
        let rejection = registry
            .prepare_resume(
                &response,
                &expected.host_identity,
                &arcen_telemetry::CorrelationId::from_uuid_v4_bytes([index as u8; 16]),
            )
            .unwrap_err();
        rejection.notify_terminal_owner();
        let guard = registry.entry.lock().unwrap();
        let entry = guard.as_ref().unwrap();
        assert_eq!(entry.state, EntryState::Detached);
        assert_eq!(entry.slot.current(), Some((1, current_nonce)));
    }
    assert!(commands.try_recv().is_err());
    assert!(registry.resume_handshake_available().unwrap());
}

/// One outcome for a malformed fresh opt-in on every Pier: the sign-in is
/// refused. A Deck that did not ask to resume signs in without a grant.
#[test]
fn a_malformed_initial_opt_in_is_refused_and_no_opt_in_is_not() {
    let valid = "01".repeat(32);
    assert_eq!(initial_resume_opt_in(false, None), Ok(None));
    assert_eq!(
        initial_resume_opt_in(true, Some(&valid))
            .unwrap()
            .map(|nonce| *nonce.as_bytes()),
        Some([1; 32])
    );
    assert_eq!(
        initial_resume_opt_in(false, Some(&valid)).unwrap_err(),
        InitialOptInRefusal::NonceWithoutOptIn
    );
    for malformed in [
        None,
        Some("malformed"),
        Some(&*"0A".repeat(32)),
        Some(&*"01".repeat(31)),
    ] {
        assert_eq!(
            initial_resume_opt_in(true, malformed).unwrap_err(),
            InitialOptInRefusal::InvalidHolderNonce,
            "{malformed:?}"
        );
    }
}

#[test]
fn holder_nonce_is_exact_lower_hex_and_topology_is_stable() {
    assert_eq!(
        decode_holder_nonce(&"01".repeat(32)).unwrap().as_bytes(),
        &[1; 32]
    );
    assert!(decode_holder_nonce(&"01".repeat(31)).is_none());
    assert!(decode_holder_nonce(&"GG".repeat(32)).is_none());

    let mut response = AuthResponse::pam("user", "password");
    response.screen_width = 1920;
    response.screen_height = 1080;
    response.displays_mode = "single_primary".to_string();
    let first = TopologyBinding::from_response(&response).unwrap();
    response.cursor_preference = arcen_protocol::messages::CursorMode::Host;
    assert_ne!(first, TopologyBinding::from_response(&response).unwrap());
    response.cursor_preference = arcen_protocol::messages::CursorMode::Local;
    response.screen_width = 1280;
    assert_ne!(first, TopologyBinding::from_response(&response).unwrap());
}

// Carrier A: helper builders for the tests below, mirroring
// `session::multi_monitor`'s own test fixtures so the canonical validated
// `AuthMultiMonitorRequestMsg` payload can be exercised here too, without
// depending on (or duplicating fields across) that module's private test
// helpers.
fn multi_monitor_descriptor(
    id: &str,
    rotation: arcen_protocol::messages::RotationMsg,
    safe_area_policy: arcen_protocol::messages::SafeAreaPolicyMsg,
) -> arcen_protocol::messages::RequestedMonitorDescriptorMsg {
    arcen_protocol::messages::RequestedMonitorDescriptorMsg {
        client_display_id: arcen_protocol::messages::ClientDisplayId::new(id.to_owned())
            .expect("client display id"),
        client_monitor_id: 1,
        x: 0,
        y: 0,
        width_px: 1920,
        height_px: 1080,
        logical_width: 1920,
        logical_height: 1080,
        scale: 1.0,
        refresh_hz: 60,
        rotation,
        is_primary: true,
        name: format!("Display {id}"),
        width_mm: 0.0,
        height_mm: 0.0,
        vendor: 0,
        model: 0,
        serial: 0,
        edid: String::new(),
        color: None,
        safe_area_policy,
        quality_intent: arcen_protocol::messages::MonitorQualityIntentMsg::HostDefault,
    }
}

fn multi_monitor_request(
    rotation: arcen_protocol::messages::RotationMsg,
    safe_area_policy: arcen_protocol::messages::SafeAreaPolicyMsg,
    carriers: Vec<arcen_protocol::messages::MultiMonitorCarrierMsg>,
) -> arcen_protocol::messages::AuthMultiMonitorRequestMsg {
    arcen_protocol::messages::AuthMultiMonitorRequestMsg::new(
        arcen_protocol::messages::RequestedMonitorTopologyMsg::new(vec![multi_monitor_descriptor(
            "display-1",
            rotation,
            safe_area_policy,
        )])
        .expect("requested topology"),
        carriers,
    )
    .expect("auth multi-monitor request")
}

#[test]
fn topology_binding_is_unaffected_by_absent_multi_monitor_v1_legacy_request() {
    // A legacy/non-multi-monitor client never sets `multi_monitor_v1`, so
    // the resume topology binding computed after this field was added
    // must still exactly match the binding a plain single-monitor client
    // (with no multi-monitor request at all) would have produced before
    // it existed — `skip_serializing_if` must actually omit the field
    // rather than serialize it as an explicit `null`.
    let mut response = AuthResponse::pam("user", "password");
    response.screen_width = 1920;
    response.screen_height = 1080;
    response.displays_mode = "single_primary".to_string();
    assert!(response.multi_monitor_v1.is_none());

    let with_none_explicitly_reasserted = TopologyBinding::from_response(&response).unwrap();
    // Reassigning `None` to `None` must be a total no-op on the computed
    // binding; this also documents that the field genuinely participates
    // in (or, when absent, is dropped from) the serialized payload
    // rather than being ignored by a stray unused-field bug.
    response.multi_monitor_v1 = None;
    assert_eq!(
        with_none_explicitly_reasserted,
        TopologyBinding::from_response(&response).unwrap()
    );
}

#[test]
fn topology_binding_roundtrips_identically_for_an_identical_multi_monitor_v1_payload() {
    let mut response = AuthResponse::pam("user", "password");
    response.screen_width = 1920;
    response.screen_height = 1080;
    response.multi_monitor_v1 = Some(multi_monitor_request(
        arcen_protocol::messages::RotationMsg::Degrees0,
        arcen_protocol::messages::SafeAreaPolicyMsg::StandardFullscreen,
        vec![arcen_protocol::messages::MultiMonitorCarrierMsg::MuxedReliableStream],
    ));

    let first = TopologyBinding::from_response(&response).unwrap();
    let second = TopologyBinding::from_response(&response).unwrap();
    assert_eq!(first, second);

    // An independently rebuilt, field-for-field identical request must
    // bind exactly the same too, proving the hash depends only on the
    // canonical payload's content, not on incidental allocation identity.
    response.multi_monitor_v1 = Some(multi_monitor_request(
        arcen_protocol::messages::RotationMsg::Degrees0,
        arcen_protocol::messages::SafeAreaPolicyMsg::StandardFullscreen,
        vec![arcen_protocol::messages::MultiMonitorCarrierMsg::MuxedReliableStream],
    ));
    assert_eq!(first, TopologyBinding::from_response(&response).unwrap());
}

#[test]
fn topology_binding_changes_when_a_resume_attempt_silently_changes_rotation() {
    let mut response = AuthResponse::pam("user", "password");
    response.screen_width = 1920;
    response.screen_height = 1080;
    response.multi_monitor_v1 = Some(multi_monitor_request(
        arcen_protocol::messages::RotationMsg::Degrees0,
        arcen_protocol::messages::SafeAreaPolicyMsg::StandardFullscreen,
        vec![arcen_protocol::messages::MultiMonitorCarrierMsg::MuxedReliableStream],
    ));
    let original = TopologyBinding::from_response(&response).unwrap();

    response.multi_monitor_v1 = Some(multi_monitor_request(
        arcen_protocol::messages::RotationMsg::Degrees90,
        arcen_protocol::messages::SafeAreaPolicyMsg::StandardFullscreen,
        vec![arcen_protocol::messages::MultiMonitorCarrierMsg::MuxedReliableStream],
    ));
    assert_ne!(original, TopologyBinding::from_response(&response).unwrap());
}

#[test]
fn topology_binding_changes_when_a_resume_attempt_silently_changes_safe_area_policy() {
    let mut response = AuthResponse::pam("user", "password");
    response.screen_width = 1920;
    response.screen_height = 1080;
    response.multi_monitor_v1 = Some(multi_monitor_request(
        arcen_protocol::messages::RotationMsg::Degrees0,
        arcen_protocol::messages::SafeAreaPolicyMsg::StandardFullscreen,
        vec![arcen_protocol::messages::MultiMonitorCarrierMsg::MuxedReliableStream],
    ));
    let original = TopologyBinding::from_response(&response).unwrap();

    response.multi_monitor_v1 = Some(multi_monitor_request(
        arcen_protocol::messages::RotationMsg::Degrees0,
        arcen_protocol::messages::SafeAreaPolicyMsg::FullFrame,
        vec![arcen_protocol::messages::MultiMonitorCarrierMsg::MuxedReliableStream],
    ));
    assert_ne!(original, TopologyBinding::from_response(&response).unwrap());
}

#[test]
fn topology_binding_changes_when_a_resume_attempt_silently_changes_the_carrier_list() {
    let mut response = AuthResponse::pam("user", "password");
    response.screen_width = 1920;
    response.screen_height = 1080;
    response.multi_monitor_v1 = Some(multi_monitor_request(
        arcen_protocol::messages::RotationMsg::Degrees0,
        arcen_protocol::messages::SafeAreaPolicyMsg::StandardFullscreen,
        vec![arcen_protocol::messages::MultiMonitorCarrierMsg::MuxedReliableStream],
    ));
    let original = TopologyBinding::from_response(&response).unwrap();

    response.multi_monitor_v1 = Some(multi_monitor_request(
        arcen_protocol::messages::RotationMsg::Degrees0,
        arcen_protocol::messages::SafeAreaPolicyMsg::StandardFullscreen,
        vec![
            arcen_protocol::messages::MultiMonitorCarrierMsg::MuxedReliableStream,
            arcen_protocol::messages::MultiMonitorCarrierMsg::PerMonitorReliableStream,
        ],
    ));
    assert_ne!(original, TopologyBinding::from_response(&response).unwrap());
}

#[test]
fn topology_binding_changes_between_absent_and_present_multi_monitor_v1() {
    // A client that upgrades from a legacy connect (no multi-monitor
    // request at all) to a multi-monitor-v1 resume attempt (or vice
    // versa) must never be treated as the same committed topology.
    let mut response = AuthResponse::pam("user", "password");
    response.screen_width = 1920;
    response.screen_height = 1080;
    let legacy = TopologyBinding::from_response(&response).unwrap();

    response.multi_monitor_v1 = Some(multi_monitor_request(
        arcen_protocol::messages::RotationMsg::Degrees0,
        arcen_protocol::messages::SafeAreaPolicyMsg::StandardFullscreen,
        vec![arcen_protocol::messages::MultiMonitorCarrierMsg::MuxedReliableStream],
    ));
    assert_ne!(legacy, TopologyBinding::from_response(&response).unwrap());
}

#[test]
fn detach_resume_expiry_and_stale_timer_keep_cleanup_boundaries_exact() {
    use crate::direct_reconnect::{
        DirectReconnect, ReconnectEvent, ReconnectState, ReconnectTimerAction,
    };

    #[derive(Default)]
    struct Probe {
        capenc_stops: usize,
        audio_stops: usize,
        queue_discards: usize,
        input_resets: usize,
        capenc_starts: usize,
        audio_starts: usize,
        fresh_idrs: usize,
        held_display_and_timezone: bool,
        restores: usize,
        revocations: usize,
        finalized: bool,
    }

    impl Probe {
        fn apply(&mut self, actions: crate::direct_reconnect::ReconnectActions) {
            if actions.stop_media {
                self.capenc_stops += 1;
                self.audio_stops += 1;
                self.queue_discards += 1;
            }
            self.input_resets += usize::from(actions.reset_input);
            if actions.start_media {
                self.capenc_starts += 1;
                self.audio_starts += 1;
                self.fresh_idrs += 1;
            }
            self.held_display_and_timezone |= actions.hold_restore_leases;
            if actions.restore_leases && !self.finalized {
                self.restores += 1;
                self.finalized = true;
            }
            if actions.revoke_grant && self.revocations == 0 {
                self.revocations = 1;
            }
        }
    }

    let mut reconnect = DirectReconnect::new(ReconnectPolicy::new(10).unwrap());
    let mut probe = Probe::default();
    let detached = reconnect.apply(ReconnectEvent::UnexpectedLoss, MonotonicMillis::new(1_000));
    assert!(detached.hold_restore_leases);
    assert!(!detached.restore_leases);
    let ReconnectTimerAction::Arm {
        timer_generation: first_timer,
        ..
    } = detached.timer
    else {
        panic!("detach must arm one timer");
    };
    probe.apply(detached);
    assert_eq!(probe.restores, 0);
    assert!(probe.held_display_and_timezone);
    assert_eq!(probe.capenc_stops, 1);
    assert_eq!(probe.audio_stops, 1);
    assert_eq!(probe.queue_discards, 1);
    assert_eq!(probe.input_resets, 1);

    probe.apply(reconnect.apply(ReconnectEvent::BeginResume, MonotonicMillis::new(2_000)));
    let resumed = reconnect.apply(ReconnectEvent::ResumeAccepted, MonotonicMillis::new(2_001));
    assert!(resumed.start_media && resumed.rotate_grant);
    probe.apply(resumed);

    let second_detach =
        reconnect.apply(ReconnectEvent::UnexpectedLoss, MonotonicMillis::new(3_000));
    let ReconnectTimerAction::Arm {
        timer_generation: second_timer,
        ..
    } = second_detach.timer
    else {
        panic!("second detach must arm one timer");
    };
    probe.apply(second_detach);
    assert_ne!(first_timer, second_timer);

    probe.apply(reconnect.apply(
        ReconnectEvent::DeadlineReached {
            timer_generation: first_timer,
        },
        MonotonicMillis::new(20_000),
    ));
    assert!(matches!(reconnect.state(), ReconnectState::Detached { .. }));
    assert_eq!(probe.restores, 0);

    probe.apply(reconnect.apply(
        ReconnectEvent::DeadlineReached {
            timer_generation: second_timer,
        },
        MonotonicMillis::new(20_000),
    ));
    probe.apply(reconnect.apply(ReconnectEvent::OwnerCrashed, MonotonicMillis::new(20_001)));
    assert_eq!(probe.capenc_starts, 1);
    assert_eq!(probe.audio_starts, 1);
    assert_eq!(probe.fresh_idrs, 1);
    assert_eq!(probe.restores, 1);
    assert_eq!(probe.revocations, 1);
}

#[test]
fn agent_crash_and_pier_shutdown_each_finalize_once() {
    use crate::direct_reconnect::{DirectReconnect, ReconnectEvent};

    for event in [
        ReconnectEvent::OwnerCrashed,
        ReconnectEvent::ExplicitDisconnect,
    ] {
        let mut reconnect = DirectReconnect::new(ReconnectPolicy::new(30).unwrap());
        let first = reconnect.apply(event, MonotonicMillis::new(1));
        assert!(first.restore_leases);
        assert!(first.stop_media);
        assert!(first.reset_input);
        assert!(first.revoke_grant);
        let repeated = reconnect.apply(event, MonotonicMillis::new(2));
        assert!(!repeated.restore_leases);
        assert!(!repeated.revoke_grant);
    }
}

#[test]
fn registry_entry_remains_draining_until_cleanup_completes() {
    let registry = ResumeRegistry::with_clock(FakeClock::new(1_000)).unwrap();
    let expected = bindings("host-a");
    let (owner, _commands) = mpsc::unbounded_channel();
    let active_session_id = registry
        .issue_initial(
            expected,
            ReconnectPolicy::new(60).unwrap(),
            owner,
            &arcen_telemetry::CorrelationId::parse_uuid(
                "00000000-0000-4000-8000-000000000001".to_string(),
            )
            .unwrap(),
        )
        .unwrap()
        .registration;

    registry.begin_drain(&active_session_id).unwrap();
    assert!(registry.entry.lock().unwrap().is_some());
    assert!(!registry.resume_handshake_available().unwrap());
    registry.complete_drain(&active_session_id).unwrap();
    assert!(registry.entry.lock().unwrap().is_none());
}

// ---- #625 step 1: what this registry does today (v0.23.2 + #637) ----
//
// Characterisation before the registry moves to shared code: these tests
// pin present behaviour, including the hazards #625 lists, so the move
// can prove it changed nothing by accident. A test that pins a hazard
// says so; the hazard is changed in its own later PR, with this test.

fn characterised_sid(byte: u8) -> arcen_telemetry::CorrelationId {
    arcen_telemetry::CorrelationId::from_uuid_v4_bytes([byte; 16])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CharacterisedSetup {
    Attached,
    Detached,
    /// Detached, then the generation-3 grant won a resume: the slot is
    /// at generation 4, whose grant only that permit held.
    Resuming,
    Draining,
}

/// What one presented resume does: its answer, whether the owner is
/// told to end, and the entry afterwards.
#[derive(Debug, PartialEq, Eq)]
struct CharacterisedEffect {
    outcome: Result<(), (ResumeErrorCode, bool)>,
    owner_notified: bool,
    state: Option<EntryState>,
    generation: Option<u64>,
    handshake_available: bool,
}

struct Characterised {
    registry: Arc<ResumeRegistry>,
    clock: Arc<FakeClock>,
    expected: ResumeBindings,
    /// Resume responses carrying the generation 1, 2 and 3 grants.
    responses: [AuthResponse; 3],
    commands: mpsc::UnboundedReceiver<OwnerCommand>,
    /// The `Resuming` setup's reservation, held as its permit's owner would.
    _reserved: Option<ResumePermit<TestOwner>>,
    /// The fixture's registration.
    registration: Registration,
}

fn characterised(setup: CharacterisedSetup) -> Characterised {
    let clock = FakeClock::new(2_000);
    let registry = ResumeRegistry::with_clock(clock.clone()).unwrap();
    let base = AuthResponse::resume("03".repeat(32), "placeholder");
    let mut expected = bindings("characterised");
    expected.topology = TopologyBinding::from_response(&base).unwrap();
    let (owner, commands) = mpsc::unbounded_channel();
    let IssuedGrant {
        registration: active_session_id,
        grant: first,
    } = registry
        .issue_initial(
            expected.clone(),
            ReconnectPolicy::new(60).unwrap(),
            owner,
            &characterised_sid(1),
        )
        .unwrap();
    let second = registry.refresh_grant(&active_session_id).unwrap().grant;
    let third = registry.refresh_grant(&active_session_id).unwrap().grant;
    let responses = [first, second, third].map(|grant| {
        let mut response = base.clone();
        response.resume_grant = Some(grant.expose_for_transport().to_string());
        response
    });
    let mut reserved = None;
    match setup {
        CharacterisedSetup::Attached => {}
        CharacterisedSetup::Detached => registry.mark_detached(&active_session_id).unwrap(),
        CharacterisedSetup::Resuming => {
            registry.mark_detached(&active_session_id).unwrap();
            reserved = Some(
                registry
                    .prepare_resume(
                        &responses[2],
                        &expected.host_identity,
                        &characterised_sid(2),
                    )
                    .unwrap(),
            );
        }
        CharacterisedSetup::Draining => registry.begin_drain(&active_session_id).unwrap(),
    }
    Characterised {
        registry,
        clock,
        expected,
        responses,
        commands,
        _reserved: reserved,
        registration: active_session_id,
    }
}

fn characterised_present(
    fixture: &mut Characterised,
    response: &AuthResponse,
    live_host: &HostIdentity,
) -> CharacterisedEffect {
    let result = fixture
        .registry
        .prepare_resume(response, live_host, &characterised_sid(7));
    if let Err(rejection) = &result {
        rejection.notify_terminal_owner();
    }
    let outcome = match &result {
        Ok(_) => Ok(()),
        Err(rejection) => Err((rejection.code, rejection.terminal)),
    };
    // A permit is read while it still holds its reservation.
    let owner_notified = matches!(fixture.commands.try_recv(), Ok(OwnerCommand::Terminal));
    let (state, generation) = {
        let guard = fixture.registry.entry.lock().unwrap();
        (
            guard.as_ref().map(|entry| entry.state),
            guard
                .as_ref()
                .and_then(|entry| entry.slot.current())
                .map(|(generation, _)| generation),
        )
    };
    let effect = CharacterisedEffect {
        outcome,
        owner_notified,
        state,
        generation,
        handshake_available: fixture.registry.resume_handshake_available().unwrap(),
    };
    drop(result);
    effect
}

/// The same grant with one bit of its HMAC signature flipped. The `v1.`
/// token is the lowercase hex of a JSON envelope `{claims, signature}`;
/// the result still decodes, so only the signature check refuses it.
fn characterised_flip_signature_bit(grant: &str) -> String {
    use std::fmt::Write as _;
    let hex = grant.strip_prefix("v1.").expect("a v1 grant");
    let bytes: Vec<u8> = (0..hex.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&hex[index..index + 2], 16).unwrap())
        .collect();
    let mut envelope: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let first = envelope["signature"][0].as_u64().expect("signature bytes");
    envelope["signature"][0] = serde_json::Value::from(first ^ 1);
    serde_json::to_vec(&envelope)
        .unwrap()
        .iter()
        .fold(String::from("v1."), |mut token, byte| {
            let _ = write!(token, "{byte:02x}");
            token
        })
}

#[test]
fn characterised_resume_decisions_and_owner_effects() {
    use CharacterisedSetup as Setup;
    use EntryState as State;
    use ResumeErrorCode as Code;

    #[derive(Debug, Clone, Copy)]
    enum Variation {
        AsIssued,
        /// The live TLS identity differs from the bound one.
        OtherLiveHost,
        /// The request asks for another desktop than the bound one.
        OtherRequest,
        OtherHolder,
        MalformedHolder,
        /// A well-formed grant whose HMAC signature has one bit flipped:
        /// it decodes and fails only the signature check.
        BadSignature,
        /// A grant that does not decode (a non-hex character).
        MalformedGrant,
        /// The resume also asks for a new opt-in.
        InvalidShape,
        /// The clock is past the grant's `2W` lifetime.
        Expired,
    }

    let effect =
        |outcome, owner_notified, state, generation, handshake_available| CharacterisedEffect {
            outcome,
            owner_notified,
            state: Some(state),
            generation,
            handshake_available,
        };
    let quiet = |code| Err((code, false));
    // (setup, presented generation, variation, expected effect)
    let rows = [
        // An attached session is never resumed or drained by a grant.
        (
            Setup::Attached,
            3,
            Variation::AsIssued,
            effect(
                quiet(Code::Replayed),
                false,
                State::Attached,
                Some(3),
                false,
            ),
        ),
        (
            Setup::Attached,
            2,
            Variation::AsIssued,
            effect(
                quiet(Code::Replayed),
                false,
                State::Attached,
                Some(3),
                false,
            ),
        ),
        // Detached: only the current grant wins, and it reserves the slot.
        (
            Setup::Detached,
            3,
            Variation::AsIssued,
            effect(Ok(()), false, State::Resuming, Some(4), true),
        ),
        // The exact predecessor proves the successor was lost or copied:
        // terminal, the owner is told once, the slot is revoked.
        (
            Setup::Detached,
            2,
            Variation::AsIssued,
            effect(
                Err((Code::Replayed, true)),
                true,
                State::Draining,
                None,
                false,
            ),
        ),
        (
            Setup::Detached,
            1,
            Variation::AsIssued,
            effect(quiet(Code::Replayed), false, State::Detached, Some(3), true),
        ),
        // The current grant on another TLS identity or request drains;
        // the predecessor in the same position only refuses.
        (
            Setup::Detached,
            3,
            Variation::OtherLiveHost,
            effect(
                Err((Code::TopologyChanged, true)),
                true,
                State::Draining,
                None,
                false,
            ),
        ),
        (
            Setup::Detached,
            2,
            Variation::OtherLiveHost,
            effect(
                quiet(Code::TopologyChanged),
                false,
                State::Detached,
                Some(3),
                true,
            ),
        ),
        (
            Setup::Detached,
            3,
            Variation::OtherRequest,
            effect(
                Err((Code::TopologyChanged, true)),
                true,
                State::Draining,
                None,
                false,
            ),
        ),
        (
            Setup::Detached,
            2,
            Variation::OtherRequest,
            effect(
                quiet(Code::TopologyChanged),
                false,
                State::Detached,
                Some(3),
                true,
            ),
        ),
        // Nothing that fails authentication changes the slot.
        (
            Setup::Detached,
            3,
            Variation::OtherHolder,
            effect(quiet(Code::Replayed), false, State::Detached, Some(3), true),
        ),
        (
            Setup::Detached,
            3,
            Variation::MalformedHolder,
            effect(quiet(Code::Replayed), false, State::Detached, Some(3), true),
        ),
        (
            Setup::Detached,
            3,
            Variation::BadSignature,
            effect(quiet(Code::Replayed), false, State::Detached, Some(3), true),
        ),
        (
            Setup::Detached,
            3,
            Variation::MalformedGrant,
            effect(quiet(Code::Replayed), false, State::Detached, Some(3), true),
        ),
        (
            Setup::Detached,
            3,
            Variation::InvalidShape,
            effect(
                quiet(Code::Unsupported),
                false,
                State::Detached,
                Some(3),
                true,
            ),
        ),
        (
            Setup::Detached,
            3,
            Variation::Expired,
            effect(quiet(Code::Expired), false, State::Detached, Some(3), true),
        ),
        // A reserved resume is never displaced, not even by the grant it
        // consumed (now the exact predecessor).
        (
            Setup::Resuming,
            3,
            Variation::AsIssued,
            effect(quiet(Code::Replayed), false, State::Resuming, Some(4), true),
        ),
        (
            Setup::Resuming,
            2,
            Variation::AsIssued,
            effect(quiet(Code::Replayed), false, State::Resuming, Some(4), true),
        ),
        // Draining: the slot is revoked, every grant is refused.
        (
            Setup::Draining,
            3,
            Variation::AsIssued,
            effect(quiet(Code::Replayed), false, State::Draining, None, false),
        ),
        (
            Setup::Draining,
            2,
            Variation::AsIssued,
            effect(quiet(Code::Replayed), false, State::Draining, None, false),
        ),
    ];
    for (setup, generation, variation, expected) in rows {
        let mut fixture = characterised(setup);
        let mut response = fixture.responses[generation - 1].clone();
        let mut live_host = fixture.expected.host_identity.clone();
        match variation {
            Variation::AsIssued => {}
            Variation::OtherLiveHost => {
                live_host = HostIdentity::new("spki-sha256:another-certificate").unwrap();
            }
            Variation::OtherRequest => response.screen_width = 1234,
            Variation::OtherHolder => {
                response.resume_holder_nonce = Some("04".repeat(32));
            }
            Variation::MalformedHolder => {
                response.resume_holder_nonce = Some("0Z".repeat(32));
            }
            Variation::BadSignature => {
                let grant = response.resume_grant.take().unwrap();
                response.resume_grant = Some(characterised_flip_signature_bit(&grant));
            }
            Variation::MalformedGrant => {
                let grant = response.resume_grant.as_mut().unwrap();
                let middle = grant.len() / 2;
                grant.replace_range(middle..=middle, "g");
            }
            Variation::InvalidShape => response.resume_requested = true,
            Variation::Expired => fixture.clock.set(2_000 + 2 * 60),
        }
        assert_eq!(
            characterised_present(&mut fixture, &response, &live_host),
            expected,
            "{setup:?}, generation {generation}, {variation:?}"
        );
    }
}

/// The `BadSignature` row reaches the HMAC check: the same re-encoding
/// with the bit flipped back resumes.
#[test]
fn characterised_bad_signature_row_differs_only_in_the_signature() {
    let mut fixture = characterised(CharacterisedSetup::Detached);
    let mut response = fixture.responses[2].clone();
    let flipped = characterised_flip_signature_bit(response.resume_grant.as_ref().unwrap());
    response.resume_grant = Some(characterised_flip_signature_bit(&flipped));
    let live_host = fixture.expected.host_identity.clone();
    assert_eq!(
        characterised_present(&mut fixture, &response, &live_host).outcome,
        Ok(())
    );
}

#[test]
fn characterised_resume_without_a_session_is_session_gone() {
    let mut fixture = characterised(CharacterisedSetup::Detached);
    let response = fixture.responses[2].clone();
    let live_host = fixture.expected.host_identity.clone();
    // Another process (a restarted Pier) knows nothing of the grant.
    fixture.registry = ResumeRegistry::with_clock(fixture.clock.clone()).unwrap();
    assert_eq!(
        characterised_present(&mut fixture, &response, &live_host),
        CharacterisedEffect {
            outcome: Err((ResumeErrorCode::SessionGone, false)),
            owner_notified: false,
            state: None,
            generation: None,
            handshake_available: false,
        }
    );
}

/// A permit given up without a hand-off (#625 difference 3) settles its
/// reservation: the slot has rotated and the successor grant left with the
/// permit, so no Deck can resume; the entry is detached again, kept for a
/// password sign-in (the handshake offers no resume), and a fresh sign-in
/// of its own account can take it over. Nobody else is told.
#[test]
fn an_abandoned_permit_keeps_the_hold_for_a_password_sign_in() {
    for explicit in [true, false] {
        let fixture = characterised(CharacterisedSetup::Detached);
        let permit = fixture
            .registry
            .prepare_resume(
                &fixture.responses[2],
                &fixture.expected.host_identity,
                &characterised_sid(2),
            )
            .unwrap();
        assert_eq!(
            entry_state(&fixture.registry),
            Some((EntryState::Resuming, Some(4)))
        );
        if explicit {
            permit.abandon();
        } else {
            drop(permit);
        }
        assert_eq!(
            entry_state(&fixture.registry),
            Some((EntryState::Detached, Some(4))),
            "explicit: {explicit}"
        );
        assert!(!fixture.registry.resume_handshake_available().unwrap());
        let snapshot = fixture.registry.detached_owner().unwrap();
        assert_eq!(
            snapshot.map(|snapshot| snapshot.native_principal().clone()),
            Some(fixture.expected.native_principal.clone())
        );
        assert!(fixture.commands.try_recv().is_err());
        assert_honest_retry_keeps_the_hold(fixture);
    }
}

/// The Deck whose reservation was given up retries its grant, now the
/// exact predecessor: nothing was lost or copied, so it is refused quietly
/// and the hold for the password sign-in continues (no owner notice, no
/// drain, still no resume offered).
fn assert_honest_retry_keeps_the_hold(mut fixture: Characterised) {
    let response = fixture.responses[2].clone();
    let live_host = fixture.expected.host_identity.clone();
    for _ in 0..2 {
        assert_eq!(
            characterised_present(&mut fixture, &response, &live_host),
            CharacterisedEffect {
                outcome: Err((ResumeErrorCode::Replayed, false)),
                owner_notified: false,
                state: Some(EntryState::Detached),
                generation: Some(4),
                handshake_available: false,
            }
        );
    }
    assert!(fixture.registry.detached_owner().unwrap().is_some());
}

/// The same after the owner refused the resume for its locked session
/// (`keep_for_fresh_sign_in`, the Windows Pier's `SignInAgain`).
#[test]
fn a_retry_after_the_password_sign_in_hold_keeps_the_hold() {
    let fixture = characterised(CharacterisedSetup::Detached);
    let active_session_id = fixture.registration.clone();
    let _delivered = fixture
        .registry
        .prepare_resume(
            &fixture.responses[2],
            &fixture.expected.host_identity,
            &characterised_sid(2),
        )
        .unwrap();
    fixture
        .registry
        .keep_for_fresh_sign_in(&active_session_id)
        .unwrap();
    assert_honest_retry_keeps_the_hold(fixture);
}

/// A plainly detached entry (not kept for a sign-in) still treats its exact
/// predecessor as lost or copied: terminal, owner told, drained.
#[test]
fn the_exact_predecessor_of_a_plainly_detached_entry_still_drains() {
    let mut fixture = characterised(CharacterisedSetup::Detached);
    let active_session_id = fixture.registration.clone();
    let permit = fixture
        .registry
        .prepare_resume(
            &fixture.responses[2],
            &fixture.expected.host_identity,
            &characterised_sid(2),
        )
        .unwrap();
    fixture.registry.mark_detached(&active_session_id).unwrap();
    drop(permit);
    let response = fixture.responses[2].clone();
    let live_host = fixture.expected.host_identity.clone();
    assert_eq!(
        characterised_present(&mut fixture, &response, &live_host),
        CharacterisedEffect {
            outcome: Err((ResumeErrorCode::Replayed, true)),
            owner_notified: true,
            state: Some(EntryState::Draining),
            generation: None,
            handshake_available: false,
        }
    );
}

/// A permit settles only the reservation it made: never a later state of
/// the entry, a delivered resume, or a later registration of the desktop.
#[test]
fn a_permit_settles_only_its_own_reservation() {
    let prepare = |fixture: &Characterised| {
        fixture
            .registry
            .prepare_resume(
                &fixture.responses[2],
                &fixture.expected.host_identity,
                &characterised_sid(2),
            )
            .unwrap()
    };

    // The owner moved on (refused the resume for its password sign-in,
    // reattached it, or drained it) before the permit went.
    for later in 0..3 {
        let fixture = characterised(CharacterisedSetup::Detached);
        let id = fixture.registration.clone();
        let permit = prepare(&fixture);
        let expected = match later {
            0 => {
                fixture.registry.mark_attached(&id).unwrap();
                Some((EntryState::Attached, Some(4)))
            }
            1 => {
                fixture.registry.mark_detached(&id).unwrap();
                Some((EntryState::Detached, Some(4)))
            }
            _ => {
                fixture.registry.begin_drain(&id).unwrap();
                Some((EntryState::Draining, None))
            }
        };
        drop(permit);
        assert_eq!(
            entry_state(&fixture.registry),
            expected,
            "later state {later}"
        );
    }

    // Delivered: the owner has it, and nothing settles behind its back.
    let fixture = characterised(CharacterisedSetup::Detached);
    let permit = prepare(&fixture);
    fixture
        .registry
        .deliver(permit, (), |_, _, ()| Ok(()))
        .unwrap();
    assert_eq!(
        entry_state(&fixture.registry),
        Some((EntryState::Resuming, Some(4)))
    );

    // A later registration of the same desktop is untouched.
    let fixture = characterised(CharacterisedSetup::Detached);
    let id = fixture.registration.clone();
    let permit = prepare(&fixture);
    fixture.registry.begin_drain(&id).unwrap();
    fixture.registry.complete_drain(&id).unwrap();
    let (owner, _commands) = mpsc::unbounded_channel();
    let later = fixture
        .registry
        .issue_initial(
            fixture.expected.clone(),
            ReconnectPolicy::new(60).unwrap(),
            owner,
            &characterised_sid(9),
        )
        .unwrap()
        .registration;
    fixture.registry.mark_detached(&later).unwrap();
    let before = fixture.registry.resume_handshake_available().unwrap();
    drop(permit);
    assert_eq!(
        entry_state(&fixture.registry),
        Some((EntryState::Detached, Some(1)))
    );
    assert_eq!(
        fixture.registry.resume_handshake_available().unwrap(),
        before
    );
}

/// Prepare-time generation exhaustion ends the entry, and its owner is
/// told once (#625: a terminal transition settles the owner too).
#[test]
fn generation_exhaustion_at_prepare_drains_and_tells_the_owner() {
    let mut fixture = characterised(CharacterisedSetup::Detached);
    let nonce = [8; 32];
    let grant = fixture
        .registry
        .sign_claims(
            &fixture.expected,
            u64::MAX,
            nonce,
            ReconnectPolicy::new(60).unwrap(),
            2_000,
        )
        .unwrap();
    fixture
        .registry
        .entry
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .slot = DirectResumeSlot::new(u64::MAX, nonce);
    let mut response = fixture.responses[2].clone();
    response.resume_grant = Some(grant.expose_for_transport().to_string());
    let live_host = fixture.expected.host_identity.clone();
    assert_eq!(
        characterised_present(&mut fixture, &response, &live_host),
        CharacterisedEffect {
            outcome: Err((ResumeErrorCode::InternalFailure, true)),
            owner_notified: true,
            state: Some(EntryState::Draining),
            generation: None,
            handshake_available: false,
        }
    );
    // Once: the drained entry refuses every later grant quietly.
    assert_eq!(
        characterised_present(&mut fixture, &response, &live_host),
        CharacterisedEffect {
            outcome: Err((ResumeErrorCode::Replayed, false)),
            owner_notified: false,
            state: Some(EntryState::Draining),
            generation: None,
            handshake_available: false,
        }
    );
}

/// A completion names one registration (#625): the cleanup of an ended
/// registration never removes a later one of the same desktop, and never
/// marks, refreshes or drains it either.
#[test]
fn a_stale_registration_never_touches_a_later_one() {
    let fixture = characterised(CharacterisedSetup::Attached);
    let ended = fixture.registration.clone();
    fixture.registry.begin_drain(&ended).unwrap();
    fixture.registry.complete_drain(&ended).unwrap();
    assert!(fixture.registry.entry.lock().unwrap().is_none());

    let (owner, _commands) = mpsc::unbounded_channel();
    let later = fixture
        .registry
        .issue_initial(
            fixture.expected.clone(),
            ReconnectPolicy::new(60).unwrap(),
            owner,
            &characterised_sid(5),
        )
        .unwrap()
        .registration;
    assert_eq!(later.active_session_id(), ended.active_session_id());
    assert_ne!(later, ended);
    // The ended attachment's late cleanup and marks arrive after the new
    // one began: every one is refused and nothing changes.
    for refused in [
        fixture.registry.complete_drain(&ended),
        fixture.registry.begin_drain(&ended),
        fixture.registry.mark_detached(&ended),
        fixture.registry.keep_for_fresh_sign_in(&ended),
        fixture.registry.mark_attached(&ended),
        fixture.registry.retire_for_successor(&ended),
        fixture.registry.refresh_grant(&ended).map(|_| ()),
    ] {
        assert_eq!(refused, Err(ResumeRegistryError::SessionMismatch));
    }
    assert_eq!(
        entry_state(&fixture.registry),
        Some((EntryState::Attached, Some(1)))
    );
    // Its own registration still completes it.
    fixture.registry.begin_drain(&later).unwrap();
    fixture.registry.complete_drain(&later).unwrap();
    assert!(fixture.registry.entry.lock().unwrap().is_none());
}

/// The registry remembers the holder of a grant a hand-over retired
/// (the Linux Pier's takeover) and tells its Deck why, before looking at the entry, also after cleanup
/// (#625 difference 2). Hazard, pinned: the remembered holder also
/// refuses a new grant issued to the same holder nonce (a tombstone
/// is not authentication evidence; #625 step 4b).
#[test]
fn characterised_retired_holder_is_told_it_was_taken_over() {
    let mut fixture = characterised(CharacterisedSetup::Detached);
    let active_session_id = fixture.registration.clone();
    let live_host = fixture.expected.host_identity.clone();
    let response = fixture.responses[2].clone();
    fixture
        .registry
        .retire_for_successor(&active_session_id)
        .unwrap();
    let taken_over = |fixture: &mut Characterised, response: &AuthResponse, state| {
        assert_eq!(
            fixture
                .registry
                .prepare_resume(response, &live_host, &characterised_sid(3))
                .unwrap_err()
                .message,
            TAKEN_OVER_REASON
        );
        let generation = (state == Some(EntryState::Detached)).then_some(1);
        assert_eq!(
            characterised_present(fixture, response, &live_host),
            CharacterisedEffect {
                outcome: Err((ResumeErrorCode::SessionGone, false)),
                owner_notified: false,
                state,
                generation,
                handshake_available: state == Some(EntryState::Detached),
            }
        );
    };
    taken_over(&mut fixture, &response, Some(EntryState::Draining));

    fixture.registry.complete_drain(&active_session_id).unwrap();
    taken_over(&mut fixture, &response, None);

    let (owner, _commands) = mpsc::unbounded_channel();
    let IssuedGrant {
        registration: active_session_id,
        grant: reissued,
    } = fixture
        .registry
        .issue_initial(
            fixture.expected.clone(),
            ReconnectPolicy::new(60).unwrap(),
            owner,
            &characterised_sid(4),
        )
        .unwrap();
    fixture.registry.mark_detached(&active_session_id).unwrap();
    let mut response = response;
    response.resume_grant = Some(reissued.expose_for_transport().to_string());
    taken_over(&mut fixture, &response, Some(EntryState::Detached));
}

// ---- #625 step 3: the fresh sign-in takeover a Windows Pier makes ----

/// A Windows Pier's fresh sign-in decision from the detached snapshot.
fn fresh_sign_in(
    registry: &ResumeRegistry,
    principal: &NativePrincipal,
) -> (
    crate::direct_reconnect::FreshAuthenticatedReconnectDecision,
    Option<DetachedSnapshot<TestOwner>>,
) {
    let snapshot = registry.detached_owner().unwrap();
    (
        crate::direct_reconnect::decide_fresh_authenticated_reconnect(
            snapshot.as_ref().map(DetachedSnapshot::native_principal),
            principal,
        ),
        snapshot,
    )
}

fn entry_state(registry: &ResumeRegistry) -> Option<(EntryState, Option<u64>)> {
    registry.entry.lock().unwrap().as_ref().map(|entry| {
        (
            entry.state,
            entry.slot.current().map(|(generation, _)| generation),
        )
    })
}

/// Only the same native principal (SID and WTS session) of a detached
/// entry takes it over; retiring it revokes the slot and drains the entry
/// in one step, and forgets the holder (the Windows Pier's Decks get the
/// generic answers).
#[test]
fn fresh_authenticated_takeover_drains_only_same_detached_principal() {
    use crate::direct_reconnect::FreshAuthenticatedReconnectDecision as Decision;
    let registry = ResumeRegistry::with_clock(FakeClock::new(2_000)).unwrap();
    let base = AuthResponse::resume("03".repeat(32), "placeholder");
    let mut expected = windows_bindings("fresh-takeover");
    expected.topology = TopologyBinding::from_response(&base).unwrap();
    let same = expected.native_principal.clone();
    let different = windows_principal("S-1-5-21-1-2-3-2002", 7);
    let other_session = windows_principal("S-1-5-21-1-2-3-1001", 8);
    assert_eq!(fresh_sign_in(&registry, &same).0, Decision::StartNewSession);

    let (owner, commands) = mpsc::unbounded_channel();
    let IssuedGrant {
        registration: active_session_id,
        grant,
    } = registry
        .issue_initial(
            expected.clone(),
            ReconnectPolicy::new(30).unwrap(),
            owner,
            &arcen_telemetry::CorrelationId::from_uuid_v4_bytes([31; 16]),
        )
        .unwrap();
    assert_eq!(fresh_sign_in(&registry, &same).0, Decision::StartNewSession);
    registry.mark_detached(&active_session_id).unwrap();

    assert_eq!(
        fresh_sign_in(&registry, &different).0,
        Decision::RefuseDifferentPrincipal
    );
    assert_eq!(
        fresh_sign_in(&registry, &other_session).0,
        Decision::RefuseDifferentPrincipal
    );
    let (decision, snapshot) = fresh_sign_in(&registry, &same);
    assert_eq!(decision, Decision::TakeOverDetached);
    let snapshot = snapshot.unwrap();
    assert_eq!(snapshot.native_principal(), &same);

    registry
        .retire_detached(&snapshot, RetiredHolder::Forget)
        .expect("the snapshot is current");
    assert_eq!(entry_state(&registry), Some((EntryState::Draining, None)));
    assert!(
        commands.try_recv().is_err(),
        "the Pier tells the owner itself"
    );
    // Retired once: the same snapshot cannot retire again.
    assert_eq!(
        registry
            .retire_detached(&snapshot, RetiredHolder::Forget)
            .unwrap_err(),
        ResumeRegistryError::SessionUnavailable
    );
    // No retired-holder record: the replaced Deck gets the generic answer.
    let mut response = base;
    response.resume_grant = Some(grant.expose_for_transport().to_string());
    let refused = registry
        .prepare_resume(
            &response,
            &expected.host_identity,
            &arcen_telemetry::CorrelationId::from_uuid_v4_bytes([32; 16]),
        )
        .unwrap_err();
    assert_eq!(
        (refused.code, refused.message),
        (ResumeErrorCode::Replayed, "resume grant was already used")
    );
}

/// The race #625 names: a resume that reserves the entry between a fresh
/// sign-in's snapshot and its retirement wins, and the retirement changes
/// nothing; so does any later change of the entry, and a later
/// registration of the same desktop.
#[test]
fn a_resume_reserved_after_the_snapshot_wins_over_the_takeover() {
    let mut fixture = characterised(CharacterisedSetup::Detached);
    let snapshot = fixture.registry.detached_owner().unwrap().unwrap();
    let permit = fixture
        .registry
        .prepare_resume(
            &fixture.responses[2],
            &fixture.expected.host_identity,
            &characterised_sid(2),
        )
        .unwrap();
    assert_eq!(
        fixture
            .registry
            .retire_detached(&snapshot, RetiredHolder::Remember)
            .unwrap_err(),
        ResumeRegistryError::SessionUnavailable
    );
    assert_eq!(
        entry_state(&fixture.registry),
        Some((EntryState::Resuming, Some(4)))
    );
    assert!(fixture.commands.try_recv().is_err());
    // The reserved resume is still delivered to the owner.
    let mut delivered = false;
    fixture
        .registry
        .deliver(permit, (), |_, envelope, ()| {
            delivered = envelope.window_secs == 60;
            Ok(())
        })
        .unwrap();
    assert!(delivered);
    // A stale snapshot recorded no retired holder either.
    let response = fixture.responses[2].clone();
    let live_host = fixture.expected.host_identity.clone();
    assert_eq!(
        characterised_present(&mut fixture, &response, &live_host).outcome,
        Err((ResumeErrorCode::Replayed, false))
    );

    // Detached again (a refused resume kept for the password sign-in):
    // still a later state than the snapshot's.
    let active_session_id = fixture.registration.clone();
    fixture
        .registry
        .keep_for_fresh_sign_in(&active_session_id)
        .unwrap();
    assert_eq!(
        fixture
            .registry
            .retire_detached(&snapshot, RetiredHolder::Forget)
            .unwrap_err(),
        ResumeRegistryError::SessionUnavailable
    );
    assert_eq!(
        entry_state(&fixture.registry),
        Some((EntryState::Detached, Some(4)))
    );

    // A later registration of the same desktop is never retired by an
    // earlier one's snapshot.
    fixture.registry.begin_drain(&active_session_id).unwrap();
    fixture.registry.complete_drain(&active_session_id).unwrap();
    let (owner, _commands) = mpsc::unbounded_channel();
    let active_session_id = fixture
        .registry
        .issue_initial(
            fixture.expected.clone(),
            ReconnectPolicy::new(60).unwrap(),
            owner,
            &characterised_sid(8),
        )
        .unwrap()
        .registration;
    fixture.registry.mark_detached(&active_session_id).unwrap();
    assert_eq!(
        fixture
            .registry
            .retire_detached(&snapshot, RetiredHolder::Forget)
            .unwrap_err(),
        ResumeRegistryError::SessionUnavailable
    );
    assert_eq!(
        entry_state(&fixture.registry),
        Some((EntryState::Detached, Some(1)))
    );
}

/// A Pier that asks for it (the Linux Pier's hand-over) has the retired
/// Deck told it was taken over.
#[test]
fn a_retirement_that_remembers_the_holder_tells_its_deck() {
    let fixture = characterised(CharacterisedSetup::Detached);
    let snapshot = fixture.registry.detached_owner().unwrap().unwrap();
    fixture
        .registry
        .retire_detached(&snapshot, RetiredHolder::Remember)
        .unwrap();
    let refused = fixture
        .registry
        .prepare_resume(
            &fixture.responses[2],
            &fixture.expected.host_identity,
            &characterised_sid(3),
        )
        .unwrap_err();
    assert_eq!(
        (refused.code, refused.message, refused.terminal),
        (ResumeErrorCode::SessionGone, TAKEN_OVER_REASON, false)
    );
    assert!(fixture.commands.try_recv().is_err());
}

/// A held session only its owner's password unlocks (the Windows Pier,
/// GAP-044): the owner refuses the credential-free resume and keeps the
/// entry detached for the password sign-in, which the handshake no longer
/// offers resume to (it is shown the disclaimer), and that sign-in of the
/// same account takes the hold over.
#[test]
fn a_resume_refused_for_a_locked_session_keeps_the_hold_for_the_password_sign_in() {
    use crate::direct_reconnect::FreshAuthenticatedReconnectDecision as Decision;
    let registry = ResumeRegistry::with_clock(FakeClock::new(2_000)).unwrap();
    let mut response = AuthResponse::resume("03".repeat(32), "placeholder");
    let mut expected = windows_bindings("held-locked");
    expected.topology = TopologyBinding::from_response(&response).unwrap();
    let principal = expected.native_principal.clone();
    let (owner, commands) = mpsc::unbounded_channel();
    let IssuedGrant {
        registration: active_session_id,
        grant,
    } = registry
        .issue_initial(
            expected.clone(),
            ReconnectPolicy::new(60).unwrap(),
            owner,
            &arcen_telemetry::CorrelationId::from_uuid_v4_bytes([1; 16]),
        )
        .unwrap();
    response.resume_grant = Some(grant.expose_for_transport().to_string());
    registry.mark_detached(&active_session_id).unwrap();

    let _permit = registry
        .prepare_resume(
            &response,
            &expected.host_identity,
            &arcen_telemetry::CorrelationId::from_uuid_v4_bytes([2; 16]),
        )
        .expect("a valid grant reaches the owner");
    // Resuming: a fresh sign-in may not take it over mid-resume.
    assert_eq!(
        fresh_sign_in(&registry, &principal).0,
        Decision::StartNewSession
    );
    assert!(registry.resume_handshake_available().unwrap());
    // The owner finds the session locked: refused, still held. The refused
    // resume consumed the Deck's grant and its successor was never
    // delivered, so no Deck can resume any more.
    registry.keep_for_fresh_sign_in(&active_session_id).unwrap();
    assert!(!registry.resume_handshake_available().unwrap());

    let (decision, snapshot) = fresh_sign_in(&registry, &principal);
    assert_eq!(decision, Decision::TakeOverDetached);
    registry
        .retire_detached(&snapshot.unwrap(), RetiredHolder::Forget)
        .unwrap();
    assert_eq!(entry_state(&registry), Some((EntryState::Draining, None)));
    assert!(commands.try_recv().is_err());
}

#[test]
fn a_later_departure_offers_resume_again_after_the_password_sign_in_hold() {
    let registry = ResumeRegistry::with_clock(FakeClock::new(2_000)).unwrap();
    let expected = windows_bindings("held-again");
    let (owner, _commands) = mpsc::unbounded_channel();
    let active_session_id = registry
        .issue_initial(
            expected,
            ReconnectPolicy::new(60).unwrap(),
            owner,
            &arcen_telemetry::CorrelationId::from_uuid_v4_bytes([4; 16]),
        )
        .unwrap()
        .registration;
    assert!(!registry.resume_handshake_available().unwrap());
    registry.keep_for_fresh_sign_in(&active_session_id).unwrap();
    assert!(!registry.resume_handshake_available().unwrap());
    registry.mark_attached(&active_session_id).unwrap();
    assert!(!registry.resume_handshake_available().unwrap());
    // A Deck attached again holds a deliverable grant once more.
    registry.mark_detached(&active_session_id).unwrap();
    assert!(registry.resume_handshake_available().unwrap());
    registry.keep_for_fresh_sign_in(&active_session_id).unwrap();
    assert!(!registry.resume_handshake_available().unwrap());
    registry.mark_detached(&active_session_id).unwrap();
    assert!(registry.resume_handshake_available().unwrap());
}

/// The takeover follows the entry state: an attached, resuming or draining
/// entry offers no snapshot, so a fresh sign-in starts a new session (the
/// Windows Pier's `characterised_windows_takeover_follows_the_entry_state`,
/// moved).
#[test]
fn characterised_snapshot_takeover_follows_the_entry_state() {
    for setup in [
        CharacterisedSetup::Attached,
        CharacterisedSetup::Resuming,
        CharacterisedSetup::Draining,
    ] {
        let fixture = characterised(setup);
        assert!(
            fixture.registry.detached_owner().unwrap().is_none(),
            "{setup:?}"
        );
        assert!(fixture.commands.try_recv().is_err(), "{setup:?}");
    }
    let mut fixture = characterised(CharacterisedSetup::Detached);
    let active_session_id = fixture.registration.clone();
    let live_host = fixture.expected.host_identity.clone();
    let response = fixture.responses[2].clone();
    let snapshot = fixture.registry.detached_owner().unwrap().unwrap();
    fixture
        .registry
        .retire_detached(&snapshot, RetiredHolder::Forget)
        .unwrap();
    assert_eq!(
        characterised_present(&mut fixture, &response, &live_host),
        CharacterisedEffect {
            outcome: Err((ResumeErrorCode::Replayed, false)),
            owner_notified: false,
            state: Some(EntryState::Draining),
            generation: None,
            handshake_available: false,
        }
    );
    fixture.registry.complete_drain(&active_session_id).unwrap();
    assert_eq!(
        characterised_present(&mut fixture, &response, &live_host),
        CharacterisedEffect {
            outcome: Err((ResumeErrorCode::SessionGone, false)),
            owner_notified: false,
            state: None,
            generation: None,
            handshake_available: false,
        }
    );
}

/// An owner that ends without completing its drain (it panicked or was
/// aborted) frees its desktop through its guard; a guard dropped after
/// the owner completed never removes a later registration (#654 review).
#[test]
fn a_dead_owner_never_leaves_its_desktop_draining() {
    let registry = ResumeRegistry::with_clock(FakeClock::new(2_000)).unwrap();
    let issue = |id: u8| {
        let (owner, _commands) = mpsc::unbounded_channel();
        registry.issue_initial(
            bindings("host-a"),
            ReconnectPolicy::new(60).unwrap(),
            owner,
            &arcen_telemetry::CorrelationId::from_uuid_v4_bytes([id; 16]),
        )
    };
    let first = issue(1).unwrap().registration;
    let owner = std::thread::spawn({
        let guard = registry.owner_guard(&first);
        let registry = Arc::clone(&registry);
        let first = first.clone();
        move || {
            let _guard = guard;
            registry.begin_drain(&first).unwrap();
            panic!("the owner dies before its cleanup completes");
        }
    });
    assert!(owner.join().is_err());
    let second = issue(2)
        .expect("a new grant after the owner died")
        .registration;

    let late = registry.owner_guard(&first);
    drop(late);
    let second_guard = registry.owner_guard(&second);
    assert!(matches!(issue(3), Err(ResumeRegistryError::Busy)));
    registry.complete_drain(&second).unwrap();
    let third = issue(4).unwrap().registration;
    drop(second_guard);
    assert!(matches!(issue(5), Err(ResumeRegistryError::Busy)));
    registry.complete_drain(&third).unwrap();
}
