// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

use super::*;

const LINUX: PierPlatform = PierPlatform::Linux {
    wayland_adapter_built: false,
};
const PLATFORMS: [PierPlatform; 3] = [LINUX, PierPlatform::Windows, PierPlatform::Macos];
const LIMIT: u8 = 8;

fn common(json: &str) -> MultiMonitorConfig {
    serde_json::from_str(json).expect("common multi_monitor")
}

fn legacy(
    advertise_enabled: Option<bool>,
    max_monitors: Option<u8>,
    nvenc_session_limit: Option<u8>,
    allow_software_fallback: Option<bool>,
) -> LegacyMultiMonitor {
    LegacyMultiMonitor {
        advertise_enabled,
        max_monitors,
        nvenc_session_limit,
        allow_software_fallback,
    }
}

/// (`enabled`, `max_monitors`, `encoder_session_limit`, `allow_software_fallback`)
type Effective = (bool, Option<u8>, Option<u8>, bool);

fn effective(policy: &MultiMonitorPolicy) -> Effective {
    (
        policy.enabled.value,
        policy.max_monitors.value,
        policy.encoder_session_limit.value,
        policy.allow_software_fallback.value,
    )
}

#[test]
fn defaults_are_each_piers_own() {
    let none = LegacyMultiMonitor::default();
    let expected: [Effective; 3] = [
        (true, None, None, false),
        (true, None, None, true),
        (false, None, None, false),
    ];
    for (platform, expected) in PLATFORMS.into_iter().zip(expected) {
        let policy = resolve_multi_monitor(platform, &common("{}"), &none, LIMIT).expect("default");
        assert_eq!(effective(&policy), expected, "{platform:?}");
        assert_eq!(policy.enabled.source, SettingSource::Default);
        assert!(policy.legacy_keys.is_empty());
        assert_eq!(policy, MultiMonitorPolicy::defaults(platform));
    }
}

#[test]
fn earlier_platform_keys_still_apply_and_are_reported() {
    // An old Linux or Windows configuration, with an operator's off.
    for platform in [LINUX, PierPlatform::Windows] {
        let policy = resolve_multi_monitor(
            platform,
            &common("{}"),
            &legacy(Some(false), Some(2), Some(3), Some(true)),
            LIMIT,
        )
        .expect("legacy");
        assert_eq!(effective(&policy), (false, Some(2), Some(3), true));
        assert_eq!(policy.enabled.source, SettingSource::Legacy);
        assert_eq!(policy.legacy_keys.len(), 4, "{platform:?}");
    }
    // An old macOS configuration: the opt-in and its count ceiling.
    let policy = resolve_multi_monitor(
        PierPlatform::Macos,
        &common("{}"),
        &legacy(Some(true), Some(4), None, None),
        LIMIT,
    )
    .expect("macOS legacy");
    assert_eq!(effective(&policy), (true, Some(4), None, false));
}

#[test]
fn common_keys_apply_on_every_pier_and_off_is_kept() {
    for platform in PLATFORMS {
        let policy = resolve_multi_monitor(
            platform,
            &common(r#"{"enabled":false,"max_monitors":3}"#),
            &LegacyMultiMonitor::default(),
            LIMIT,
        )
        .expect("common");
        assert!(!policy.enabled.value, "{platform:?}");
        assert_eq!(policy.enabled.source, SettingSource::Common);
        assert_eq!(policy.max_monitors.value, Some(3));
    }
}

#[test]
fn agreeing_keys_are_accepted_and_contradicting_keys_refused() {
    let both = |json, old| resolve_multi_monitor(LINUX, &common(json), &old, LIMIT);
    let agreed = both(
        r#"{"enabled":true,"encoder_session_limit":2}"#,
        legacy(Some(true), None, Some(2), None),
    )
    .expect("agreeing");
    assert_eq!(agreed.enabled.source, SettingSource::Common);
    assert_eq!(agreed.encoder_session_limit.value, Some(2));
    for (json, old, key) in [
        (
            r#"{"enabled":true}"#,
            legacy(Some(false), None, None, None),
            "platform.multi_monitor.advertise_enabled",
        ),
        (
            r#"{"max_monitors":2}"#,
            legacy(None, Some(4), None, None),
            "platform.multi_monitor.max_monitors",
        ),
        (
            r#"{"encoder_session_limit":2}"#,
            legacy(None, None, Some(3), None),
            "platform.multi_monitor.nvenc_session_limit",
        ),
        (
            r#"{"allow_software_fallback":false}"#,
            legacy(None, None, None, Some(true)),
            "platform.multi_monitor.allow_software_fallback",
        ),
    ] {
        let error = both(json, old).expect_err("contradiction");
        assert!(
            matches!(&error, OperatorPolicyError::Conflict { legacy, .. } if *legacy == key),
            "{error}"
        );
    }
}

#[test]
fn ranges_and_unsupported_keys_are_refused() {
    for (platform, json, old) in [
        (
            LINUX,
            r#"{"max_monitors":0}"#,
            LegacyMultiMonitor::default(),
        ),
        (
            LINUX,
            r#"{"max_monitors":9}"#,
            LegacyMultiMonitor::default(),
        ),
        (
            PierPlatform::Macos,
            r#"{"enabled":true,"max_monitors":0}"#,
            LegacyMultiMonitor::default(),
        ),
        (
            PierPlatform::Macos,
            r#"{"enabled":true,"max_monitors":9}"#,
            LegacyMultiMonitor::default(),
        ),
        // Windows range-checked its earlier ceiling while on; it still does.
        (
            PierPlatform::Windows,
            "{}",
            legacy(Some(true), Some(9), None, None),
        ),
        (
            PierPlatform::Windows,
            "{}",
            legacy(Some(true), Some(0), None, None),
        ),
        (
            PierPlatform::Windows,
            r#"{"encoder_session_limit":0}"#,
            LegacyMultiMonitor::default(),
        ),
        (
            PierPlatform::Macos,
            r#"{"encoder_session_limit":2}"#,
            LegacyMultiMonitor::default(),
        ),
        (
            PierPlatform::Macos,
            r#"{"allow_software_fallback":true}"#,
            LegacyMultiMonitor::default(),
        ),
    ] {
        assert!(
            resolve_multi_monitor(platform, &common(json), &old, LIMIT).is_err(),
            "{platform:?} {json} {old:?}"
        );
    }
    // With multi-monitor off, an out-of-range ceiling is dropped, as earlier
    // releases ignored it, rather than refusing an operator's off.
    let off = resolve_multi_monitor(
        PierPlatform::Windows,
        &common("{}"),
        &legacy(Some(false), Some(9), Some(0), None),
        LIMIT,
    )
    .expect("off keeps loading");
    assert!(!off.enabled.value);
    assert_eq!(off.max_monitors.value, None);
    assert_eq!(off.encoder_session_limit.value, None);
    assert_eq!(off.ignored_while_off.len(), 2);
    // A command line that turns it on brings the operator's limit back, and
    // an out-of-range one is refused rather than silently dropped.
    let error = off
        .clone()
        .with_command_line(Some(true))
        .expect_err("turning multi-monitor on refuses the limit set aside");
    assert!(
        matches!(error, OperatorPolicyError::OutOfRange { key, .. } if key == "platform.multi_monitor.max_monitors"),
        "{error}"
    );
    // Keeping it off, or no override, still loads.
    assert!(off.clone().with_command_line(Some(false)).is_ok());
    assert!(off.with_command_line(None).is_ok());
    let linux_off = resolve_multi_monitor(
        LINUX,
        &common(r#"{"enabled":false,"encoder_session_limit":0}"#),
        &LegacyMultiMonitor::default(),
        LIMIT,
    )
    .expect("off keeps loading");
    let error = linux_off
        .with_command_line(Some(true))
        .expect_err("--multi-monitor with an encoder limit of 0");
    assert!(
        matches!(error, OperatorPolicyError::OutOfRange { key, value: 0, .. } if key == "multi_monitor.encoder_session_limit"),
        "{error}"
    );
    // Saying "no fallback" where there is none is not a contradiction.
    let policy = resolve_multi_monitor(
        PierPlatform::Macos,
        &common(r#"{"allow_software_fallback":false}"#),
        &LegacyMultiMonitor::default(),
        LIMIT,
    )
    .expect("off where absent");
    assert!(!policy.allow_software_fallback.value);
}

#[test]
fn a_command_line_switch_outranks_the_configuration() {
    let policy = resolve_multi_monitor(
        LINUX,
        &common(r#"{"enabled":false}"#),
        &LegacyMultiMonitor::default(),
        LIMIT,
    )
    .expect("config")
    .with_command_line(Some(true))
    .expect("nothing set aside");
    assert!(policy.enabled.value);
    assert_eq!(policy.enabled.source, SettingSource::CommandLine);
    assert!(
        policy
            .summary()
            .contains("multi_monitor.enabled=true (command_line)")
    );
}

fn logging(json: &str) -> LoggingConfig {
    serde_json::from_str(json).expect("logging")
}

/// [`super::resolve_logging`] for a configuration without a file.
fn resolve_logging(
    platform: PierPlatform,
    common: &LoggingConfig,
    legacy: &LegacyLogging,
) -> Result<LogPolicy, OperatorPolicyError> {
    super::resolve_logging(platform, common, legacy, None)
}

#[test]
fn a_managed_log_is_checked_as_written_and_placed_in_the_configurations_directory() {
    let resolve = |json: &str, legacy: Option<&str>, directory: &str| {
        super::resolve_logging(
            LINUX,
            &logging(json),
            &LegacyLogging {
                rotate_mb: None,
                managed_log: legacy.map(str::to_owned),
            },
            Some(Path::new(directory)),
        )
        .map(|policy| policy.managed_log.value)
    };
    // `--config ../etc/pier.json` or `./pier.json`: the directory may hold
    // `..` or `.`; only the value the operator wrote is checked.
    for (json, legacy, directory, expected) in [
        (
            r#"{"managed_log":"logs/pier.log"}"#,
            None,
            "/home/artist/../etc",
            "/home/artist/../etc/logs/pier.log",
        ),
        (
            r#"{"managed_log":"pier.log"}"#,
            None,
            "/srv/arcen/.",
            "/srv/arcen/./pier.log",
        ),
        (
            r#"{"managed_log":"/var/log/arcen/arcen-pier.log"}"#,
            None,
            "/etc/arcen",
            "/var/log/arcen/arcen-pier.log",
        ),
        // The earlier key keeps its earlier meaning, `..` included.
        (
            "{}",
            Some("/etc/arcen/../logs/pier.log"),
            "/etc/arcen",
            "/etc/arcen/../logs/pier.log",
        ),
        // Both keys naming one file agree.
        (
            r#"{"managed_log":"logs/pier.log"}"#,
            Some("/etc/arcen/logs/pier.log"),
            "/etc/arcen",
            "/etc/arcen/logs/pier.log",
        ),
    ] {
        assert_eq!(
            resolve(json, legacy, directory).expect("accepted"),
            Some(PathBuf::from(expected)),
            "{json} {legacy:?} {directory}"
        );
    }
    for json in [
        r#"{"managed_log":"../logs/pier.log"}"#,
        r#"{"managed_log":"./pier.log"}"#,
        r#"{"managed_log":"logs/"}"#,
    ] {
        assert!(resolve(json, None, "/etc/arcen").is_err(), "{json}");
    }
    assert!(
        resolve(
            r#"{"managed_log":"logs/pier.log"}"#,
            Some("/etc/arcen/other.log"),
            "/etc/arcen"
        )
        .is_err()
    );
}

#[test]
fn log_defaults_old_and_new_rotation_keys() {
    let none = LegacyLogging::default();
    for platform in PLATFORMS {
        let policy = resolve_logging(platform, &logging("{}"), &none).expect("default");
        assert_eq!(policy.retention.rotate_bytes(), 32 * MIB);
        assert_eq!(policy.retention.retention_days(), 30);
        assert_eq!(policy.rotate_source, SettingSource::Default);
        assert_eq!(policy, LogPolicy::defaults(platform));
    }
    for platform in [LINUX, PierPlatform::Windows] {
        let policy = resolve_logging(platform, &logging(r#"{"rotate_mb":64}"#), &none)
            .expect("common rotation");
        assert_eq!(policy.retention.rotate_bytes(), 64 * MIB);
        assert_eq!(policy.rotate_source, SettingSource::Common);
    }
    // The macOS Pier rotates with newsyslog: a size it cannot apply is
    // refused, and its retention is reported as not enforced.
    let error = resolve_logging(PierPlatform::Macos, &logging(r#"{"rotate_mb":64}"#), &none)
        .expect_err("macOS rotation size");
    assert!(matches!(error, OperatorPolicyError::Unsupported { .. }));
    let macos = resolve_logging(
        PierPlatform::Macos,
        &logging(r#"{"retention_days":30}"#),
        &none,
    )
    .expect("macOS retention");
    assert!(macos.summary().contains("not enforced on this Pier"));
    let windows_legacy = LegacyLogging {
        rotate_mb: Some(16),
        managed_log: None,
    };
    let policy = resolve_logging(PierPlatform::Windows, &logging("{}"), &windows_legacy)
        .expect("legacy rotation");
    assert_eq!(policy.retention.rotate_bytes(), 16 * MIB);
    assert_eq!(policy.legacy_keys, vec!["platform.logging.rotate_mb"]);
    assert!(
        resolve_logging(
            PierPlatform::Windows,
            &logging(r#"{"rotate_mb":64}"#),
            &windows_legacy
        )
        .is_err()
    );
    for bad in [r#"{"rotate_mb":0}"#, r#"{"rotate_mb":4194305}"#] {
        assert!(
            resolve_logging(
                PierPlatform::Windows,
                &logging(bad),
                &LegacyLogging::default()
            )
            .is_err()
        );
    }
}

#[test]
fn retention_outside_the_range_is_clamped_and_reported() {
    let policy = resolve_logging(
        LINUX,
        &logging(r#"{"retention_days":2}"#),
        &LegacyLogging::default(),
    )
    .expect("clamped");
    assert_eq!(policy.retention.retention_days(), 7);
    assert_eq!(policy.retention_clamped_from, Some(2));
    assert!(policy.summary().contains("clamped from 2"));
}

#[test]
fn the_managed_log_is_linux_only_validated_and_agrees_with_the_old_key() {
    let old = LegacyLogging {
        rotate_mb: None,
        managed_log: Some("/var/log/arcen/arcen-pier.log".to_owned()),
    };
    let policy = resolve_logging(LINUX, &logging("{}"), &old).expect("legacy path");
    assert_eq!(
        policy.managed_log.value.as_deref(),
        Some(Path::new("/var/log/arcen/arcen-pier.log"))
    );
    assert_eq!(policy.managed_log.source, SettingSource::Legacy);
    assert!(
        resolve_logging(
            LINUX,
            &logging(r#"{"managed_log":"/var/log/arcen/other.log"}"#),
            &old
        )
        .is_err()
    );
    for path in [
        "relative.log",
        "/var/log/arcen/",
        "/var/log/../etc/passwd",
        "/var/log/arcen/a\u{7}.log",
        "",
    ] {
        let json = serde_json::json!({ "managed_log": path }).to_string();
        assert!(
            resolve_logging(LINUX, &logging(&json), &LegacyLogging::default()).is_err(),
            "{path:?}"
        );
    }
    for platform in [PierPlatform::Windows, PierPlatform::Macos] {
        let error = resolve_logging(
            platform,
            &logging(r#"{"managed_log":"/var/log/arcen/arcen-pier.log"}"#),
            &LegacyLogging::default(),
        )
        .expect_err("not this Pier");
        assert!(matches!(error, OperatorPolicyError::Unsupported { .. }));
    }
}

#[test]
fn the_common_section_is_strict() {
    assert!(serde_json::from_str::<MultiMonitorConfig>(r#"{"heads":[]}"#).is_err());
    assert!(serde_json::from_str::<MultiMonitorConfig>(r#"{"enabled":"yes"}"#).is_err());
}

#[test]
fn the_effective_settings_fit_the_effective_profile_record_at_every_length() {
    let multi_monitor = MultiMonitorPolicy::defaults(LINUX);
    let mut logging = LogPolicy::defaults(LINUX);
    // A path of multi-byte characters longer than a field holds is cut at a
    // character boundary, not dropped.
    logging.managed_log = Setting {
        value: Some(PathBuf::from(format!("/var/log/{}.log", "é".repeat(400)))),
        source: SettingSource::Legacy,
    };
    let mut fields = effective_settings_fields(&multi_monitor, &logging);
    let text = |name: &str| match fields.as_map().get(name) {
        Some(FieldValue::String(text)) => text.clone(),
        other => panic!("{name}: {other:?}"),
    };
    assert_eq!(text("multi_monitor"), multi_monitor.summary());
    let log_policy = text("log_policy");
    assert!(log_policy.len() <= MAX_FIELD_STRING_BYTES);
    assert!(logging.summary().starts_with(&log_policy));
    for (name, value) in [
        ("profile_level", FieldValue::Integer(0)),
        ("profile_name", FieldValue::String("critical".into())),
        (
            "profile_source",
            FieldValue::String("production_default".into()),
        ),
    ] {
        fields.insert(name, value).expect("profile field");
    }
    arcen_telemetry::ValidatedLifecycleEvent::new(
        arcen_telemetry::LifecycleEventKind::EffectiveProfile,
        arcen_telemetry::CorrelationId::new("pier-startup").expect("correlation"),
        fields,
    )
    .expect("EFFECTIVE_PROFILE declares the settings fields");
}

#[test]
fn an_earlier_macos_ceiling_keeps_its_earlier_meaning() {
    // The macOS Pier never range-checked platform.multi_monitor.max_monitors:
    // 0 withheld the offer and a larger value was capped by the shared offer
    // rule. It still loads that way, with a notice naming the common key.
    for (written, expected, summary) in [
        (0, 0, "max_monitors=0 (legacy_platform_key, no offer)"),
        (5, 4, "max_monitors=4 (legacy_platform_key, capped from 5)"),
        (
            255,
            4,
            "max_monitors=4 (legacy_platform_key, capped from 255)",
        ),
    ] {
        let policy = resolve_multi_monitor(
            PierPlatform::Macos,
            &common("{}"),
            &legacy(Some(true), Some(written), None, None),
            4,
        )
        .expect("an earlier ceiling keeps loading");
        assert_eq!(policy.max_monitors.value, Some(expected), "{written}");
        assert_eq!(policy.max_monitors_as_written, Some(written));
        assert!(policy.ignored_while_off.is_empty());
        assert!(policy.summary().contains(summary), "{}", policy.summary());
        assert_eq!(policy.earlier_key_notices().len(), 1);
    }
    let in_range = resolve_multi_monitor(
        PierPlatform::Macos,
        &common("{}"),
        &legacy(Some(true), Some(3), None, None),
        4,
    )
    .expect("in range");
    assert!(in_range.earlier_key_notices().is_empty());
    // macOS reports what it refuses as unsupported.
    assert!(
        in_range
            .summary()
            .contains("encoder_session_limit=unsupported, allow_software_fallback=unsupported"),
        "{}",
        in_range.summary()
    );
}
