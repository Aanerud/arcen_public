// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Shared session state and crash-safe restore leases.

#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

pub mod agent_relay;
pub mod auth_throttle;
pub mod compositor_prefix;
pub mod connection_diagnostics;
pub mod console_session;
pub mod credential_check;
pub mod credential_route;
pub mod deskside;
pub mod desktop_provider;
pub mod desktop_session;
pub mod direct_reconnect;
pub mod foreground_vt;
pub mod host_lifecycle;
pub mod host_shutdown;
pub mod install_lifecycle;
pub mod install_provider;
pub mod local_playback;
pub mod login_cgroup;
pub mod login_window_handover;
pub mod native_seat;
#[cfg(feature = "paired-status")]
pub mod native_state;
pub mod native_warmup;
pub mod network_reachability;
pub mod operator_policy;
#[cfg(feature = "paired-status")]
pub mod paired_status;
pub mod pier_config;
#[cfg(feature = "pier-config-migration")]
pub mod pier_config_migration;
pub mod polkit_remote;
pub mod preauth_snapshot;
pub mod restore_lease;
#[cfg(feature = "resume-registry")]
pub mod resume_registry;
pub mod session_admission;
pub mod session_handover;
pub mod session_locale;
pub mod session_setup;
pub mod setup_budget;
#[cfg(feature = "share-driver")]
pub mod share_driver;
#[cfg(feature = "paired-status")]
pub mod share_registry;
pub mod wayland_outputs;
pub mod wayland_qualification;
pub mod wayland_session;
pub mod wayland_x11;
pub mod x11_seat;
pub mod zoneinfo;
