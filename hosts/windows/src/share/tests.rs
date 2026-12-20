// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The Windows Pier's native share adapters: the policy read off the relay,
//! the served displays a hello names, and how a lost Windows session ends a
//! share. The shares themselves are pinned in `arcen-session`, and through the
//! real relay in `session::share_relay_tests`.

use super::*;

fn write_config(path: &std::path::Path, sharing: &str) {
    std::fs::write(
        path,
        format!(
            r#"{{"audio":{{"enabled":true,"compressed":false}},"microphone_input":{{"enabled":false}},"sharing":"{sharing}","platform":{{}}}}"#
        ),
    )
    .unwrap();
}

/// A config that cannot be read or parsed never changes the policy: a bad
/// edit does not loosen a block or block sharing; a good one is followed.
#[test]
fn the_policy_follows_the_file_and_keeps_the_last_valid_value_on_a_bad_edit() {
    let dir = std::env::temp_dir().join(format!("arcen-share-policy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("pier.json");
    write_config(&path, "allowed");
    let mut reader = PolicyReader::new(Some(path.clone()), SharingPolicy::Allowed);
    assert_eq!(reader.read(), SharingPolicy::Allowed);
    write_config(&path, "blocked");
    assert_eq!(reader.read(), SharingPolicy::Blocked);
    std::fs::write(&path, "{").unwrap();
    assert_eq!(
        reader.read(),
        SharingPolicy::Blocked,
        "a bad edit changes nothing"
    );
    std::fs::remove_file(&path).unwrap();
    assert_eq!(
        reader.read(),
        SharingPolicy::Blocked,
        "a missing file changes nothing"
    );
    write_config(&path, "allowed");
    assert_eq!(reader.read(), SharingPolicy::Allowed);
    // With no file at all, the policy the Pier started with stands.
    let mut unconfigured = PolicyReader::new(None, SharingPolicy::Blocked);
    assert_eq!(unconfigured.read(), SharingPolicy::Blocked);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_hello_without_multi_monitor_serves_one_stream_as_monitor_one() {
    assert_eq!(
        served_monitors_of_hello_text(r#"{"type":"server_hello"}"#),
        Some(vec![
            arcen_protocol::share::SINGLE_STREAM_SESSION_MONITOR_ID
        ])
    );
}

#[test]
fn the_native_session_ending_is_told_as_a_lock_or_a_sign_out() {
    assert_eq!(
        end_reason_for_native_session("Windows session is no longer connected and unlocked"),
        ShareEndReason::Locked
    );
    assert_eq!(
        end_reason_for_native_session("Windows session 7 is gone"),
        ShareEndReason::SignedOut
    );
}
