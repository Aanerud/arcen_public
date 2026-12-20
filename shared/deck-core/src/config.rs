// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The Deck's config repository: saved connections (`connections.json`),
//! settings persistence (`settings.json`), the remembered-username
//! migration and atomic writes. Moved from the macOS Deck (ADR 0024
//! extraction step 2); the root comes from `DeckServices::directories`.
//!
//! On-disk compatibility is pinned by the golden fixtures in
//! `shared/deck-core/tests/fixtures/deck-config/`.

#![allow(
    clippy::missing_errors_doc,
    reason = "every fallible function here fails with ClientConfigError, which documents each case"
)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use arcen_protocol::messages::{CursorMode, TabletModeMsg};
use sha2::{Digest, Sha256};

use crate::settings::{
    ClientConfigError, ClientConfigRepository, ClientSettings, ColorFidelity,
    ColorFidelitySettings, DisplaysMode, LogLevel, PerformanceMode, RemoteUiScale,
    SAVED_CONNECTION_SETTINGS_VERSION, SAVED_CONNECTIONS_VERSION, SavedConnectionsStore,
    SecurityMode, tablet_mode_allows_typed_pen,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionKind {
    DirectMachine,
    /// An address that lists the machines the user may open after one
    /// sign-in (ADR 0034).
    Broker,
}

/// The transport a saved connection records (`"transport"` in
/// `connections.json`). QUIC is the only one: an entry saved as `"wss"` by an
/// older Deck loads as QUIC (see [`parse_saved_connections`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SavedTransport {
    Quic,
}

impl SavedTransport {
    #[must_use]
    pub const fn as_key(self) -> &'static str {
        match self {
            Self::Quic => "quic",
        }
    }

    #[must_use]
    pub const fn default_port(self) -> u16 {
        match self {
            Self::Quic => 18_444,
        }
    }

    #[must_use]
    pub const fn accepts_port(self, port: u16) -> bool {
        match self {
            Self::Quic => port != 0,
        }
    }

    #[must_use]
    pub const fn port_validation_message(self) -> &'static str {
        match self {
            Self::Quic => "QUIC (UDP) requires a port from 1 to 65535; 18444 is the default.",
        }
    }
}

impl ConnectionKind {
    #[must_use]
    pub const fn icon(self) -> &'static str {
        match self {
            Self::DirectMachine => "◉",
            Self::Broker => "◎",
        }
    }

    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::DirectMachine => "Direct Machine",
            Self::Broker => "Broker",
        }
    }

    #[must_use]
    pub const fn short_description(self) -> &'static str {
        match self {
            Self::DirectMachine => "Connect to a specific workstation by address.",
            Self::Broker => "Sign in once, then pick a workstation from a list.",
        }
    }

    #[must_use]
    pub const fn primary_action(self) -> &'static str {
        match self {
            Self::DirectMachine | Self::Broker => "Connect",
        }
    }

    #[must_use]
    pub const fn default_port(self) -> u16 {
        match self {
            // Direct-to-Pier product sessions use QUIC on UDP 18444.
            Self::DirectMachine | Self::Broker => 18444,
        }
    }

    #[must_use]
    pub const fn as_key(self) -> &'static str {
        match self {
            Self::DirectMachine => "direct",
            Self::Broker => "broker",
        }
    }

    /// `"broker"` is a broker; every other key, unknown or retired, loads
    /// as a direct machine, so a config saved before brokers loads unchanged.
    #[must_use]
    pub fn from_key(key: &str) -> Self {
        if key == Self::Broker.as_key() {
            Self::Broker
        } else {
            Self::DirectMachine
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SavedConnectionSettings {
    /// The version this connection's settings were read as; they are
    /// written as [`SAVED_CONNECTION_SETTINGS_VERSION`].
    pub version: u32,
    pub remembered_username: Option<String>,
    /// This connection's own values for the settings that depend on the
    /// host (Typing, Option keys, Command, Displays, clipboard); everything
    /// else follows Settings. The tablet mode is not one of them: it is
    /// application-wide (`ClientSettings::tablet_mode_requested`).
    pub overrides: crate::overrides::ConnectionOverrides,
    pub unknown: serde_json::Map<String, serde_json::Value>,
}

impl Default for SavedConnectionSettings {
    fn default() -> Self {
        Self {
            version: SAVED_CONNECTION_SETTINGS_VERSION,
            remembered_username: None,
            overrides: crate::overrides::ConnectionOverrides::default(),
            unknown: serde_json::Map::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SavedConnectionSummary {
    pub id: String,
    pub kind: ConnectionKind,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub use_tls: bool,
    pub transport: SavedTransport,
    pub identity_security_mode: Option<String>,
    pub settings: SavedConnectionSettings,
    pub unknown: serde_json::Map<String, serde_json::Value>,
}

pub const MAX_REMEMBERED_USERNAME_BYTES: usize = 255;

pub fn validated_remembered_username(username: &str) -> Option<String> {
    let username = username.trim();
    (!username.is_empty()
        && username.len() <= MAX_REMEMBERED_USERNAME_BYTES
        && !username.chars().any(char::is_control))
    .then(|| username.to_string())
}

#[must_use]
pub fn normalized_connection_host(host: &str) -> String {
    let host = host.trim();
    let unbracketed = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    unbracketed.parse::<std::net::IpAddr>().map_or_else(
        |_| unbracketed.trim_end_matches('.').to_ascii_lowercase(),
        |address| address.to_string(),
    )
}

#[must_use]
pub fn migrated_saved_connection_id(
    kind: ConnectionKind,
    host: &str,
    port: u16,
    use_tls: bool,
    security_mode: Option<&str>,
    name: &str,
    ordinal: usize,
) -> String {
    let _ = use_tls;
    let transport_key = SavedTransport::Quic.as_key();
    let material = format!(
        "v1|{}|{}|{}|{}|{}|{}|{}",
        kind.as_key(),
        transport_key,
        normalized_connection_host(host),
        port,
        security_mode.unwrap_or("*"),
        name.trim(),
        ordinal,
    );
    let digest = format!("{:x}", Sha256::digest(material.as_bytes()));
    format!("connection-{}", &digest[..32])
}

#[must_use]
pub fn new_saved_connection_id(
    kind: ConnectionKind,
    host: &str,
    port: u16,
    use_tls: bool,
    security_mode: SecurityMode,
    name: &str,
    ordinal: usize,
) -> String {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    migrated_saved_connection_id(
        kind,
        host,
        port,
        use_tls,
        Some(security_mode.key()),
        &format!("{name}|{}|{nonce}", std::process::id()),
        ordinal,
    )
}

#[must_use]
pub fn find_saved_connection_index(
    connections: &[SavedConnectionSummary],
    kind: ConnectionKind,
    host: &str,
    port: u16,
    use_tls: bool,
    transport: SavedTransport,
    security_mode: SecurityMode,
) -> Option<usize> {
    let host = normalized_connection_host(host);
    let endpoint_matches = |connection: &SavedConnectionSummary| {
        connection.kind == kind
            && normalized_connection_host(&connection.host) == host
            && connection.port == port
            && connection.use_tls == use_tls
            && connection.transport == transport
    };
    let exact: Vec<_> = connections
        .iter()
        .enumerate()
        .filter(|(_, connection)| {
            endpoint_matches(connection)
                && connection.identity_security_mode.as_deref() == Some(security_mode.key())
        })
        .map(|(index, _)| index)
        .collect();
    if exact.len() == 1 {
        return exact.first().copied();
    }
    if !exact.is_empty() {
        return None;
    }
    let legacy: Vec<_> = connections
        .iter()
        .enumerate()
        .filter(|(_, connection)| {
            endpoint_matches(connection) && connection.identity_security_mode.is_none()
        })
        .map(|(index, _)| index)
        .collect();
    (legacy.len() == 1).then(|| legacy[0])
}

/// A distributable Deck starts with no environment-specific host knowledge.
#[must_use]
pub fn default_saved_connections() -> Vec<SavedConnectionSummary> {
    Vec::new()
}

/// Load the persisted saved-connections list. Absence is normal; an existing
/// malformed or unreadable document is an explicit error and is never replaced
/// with starter data.
pub fn load_saved_connections(
    repository: &ClientConfigRepository,
) -> Result<Option<SavedConnectionsStore>, ClientConfigError> {
    let path = repository
        .connections_file()
        .ok_or(ClientConfigError::ConfigUnavailable)?;
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    parse_saved_connections(&bytes).map(Some)
}

#[allow(clippy::too_many_lines, reason = "one schema walk, moved verbatim")]
pub fn parse_saved_connections(bytes: &[u8]) -> Result<SavedConnectionsStore, ClientConfigError> {
    let value = serde_json::from_slice::<serde_json::Value>(bytes)?;
    let mut unknown = value
        .as_object()
        .cloned()
        .ok_or(ClientConfigError::Invalid(
            "saved connections top-level value must be an object",
        ))?;
    let array = unknown
        .remove("connections")
        .and_then(|value| value.as_array().cloned())
        .ok_or(ClientConfigError::Invalid(
            "saved connections must contain a connections array",
        ))?;
    let version = unknown
        .remove("version")
        .and_then(|value| value.as_u64())
        .and_then(|value| u32::try_from(value).ok())
        .unwrap_or(1);
    let last_selected_connection_id = unknown
        .remove("last_selected_connection_id")
        .and_then(|value| value.as_str().map(str::to_string));
    let legacy_username_fallback = unknown
        .remove("legacy_username_fallback")
        .and_then(|value| value.as_str().map(str::to_string))
        .and_then(|value| validated_remembered_username(&value));
    let mut connections = Vec::new();
    let mut unparsed_connections = Vec::new();
    for (ordinal, raw) in array.into_iter().enumerate() {
        let parsed = (|| {
            let mut entry = raw.as_object()?.clone();
            let name = entry.remove("name")?.as_str()?.to_string();
            let host = entry.remove("host")?.as_str()?.to_string();
            let kind = entry
                .remove("kind")
                .and_then(|value| value.as_str().map(str::to_string))
                .as_deref()
                .map_or(ConnectionKind::DirectMachine, ConnectionKind::from_key);
            let transport = entry
                .remove("transport")
                .and_then(|value| value.as_str().map(str::to_string));
            // Before QUIC, every saved connection was WSS (TCP 18443): an
            // entry without a transport, or with `"wss"`, migrates to QUIC.
            let legacy_wss = transport.as_deref().is_none_or(|value| value == "wss");
            let transport = transport.unwrap_or_else(|| "quic".to_string());
            let saved_transport = match transport.as_str() {
                "quic" | "wss" => SavedTransport::Quic,
                _ => return None,
            };
            let parsed_port = entry
                .remove("port")
                .and_then(|value| value.as_u64())
                .and_then(|value| u16::try_from(value).ok())
                .filter(|value| *value != 0)
                .unwrap_or_else(|| saved_transport.default_port());
            // The WSS product port becomes the QUIC one; any other port is
            // the user's own choice and is kept.
            let port = if legacy_wss && parsed_port == 18_443 {
                SavedTransport::Quic.default_port()
            } else {
                parsed_port
            };
            let use_tls = true;
            let identity_security_mode = entry
                .remove("security_mode")
                .and_then(|value| value.as_str().map(str::to_string));
            let settings = parse_saved_connection_settings(entry.remove("settings"));
            let id = entry
                .remove("id")
                .and_then(|value| value.as_str().map(str::to_string))
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| {
                    migrated_saved_connection_id(
                        kind,
                        &host,
                        port,
                        use_tls,
                        identity_security_mode.as_deref(),
                        &name,
                        ordinal,
                    )
                });
            Some(SavedConnectionSummary {
                id,
                kind,
                name,
                host,
                port,
                use_tls,
                transport: saved_transport,
                identity_security_mode,
                settings,
                unknown: entry,
            })
        })();
        if let Some(connection) = parsed {
            connections.push(connection);
        } else {
            unparsed_connections.push(raw);
        }
    }
    Ok(SavedConnectionsStore {
        version,
        connections,
        unparsed_connections,
        last_selected_connection_id,
        legacy_username_fallback,
        unknown,
        fingerprint: Some(Sha256::digest(bytes).into()),
    })
}

#[must_use]
pub fn parse_saved_connection_settings(
    value: Option<serde_json::Value>,
) -> SavedConnectionSettings {
    let Some(mut unknown) = value.and_then(|value| value.as_object().cloned()) else {
        return SavedConnectionSettings::default();
    };
    let version = unknown
        .remove("version")
        .and_then(|value| value.as_u64())
        .and_then(|value| u32::try_from(value).ok())
        .unwrap_or(1);
    let remembered_username = match unknown.get("remembered_username") {
        Some(serde_json::Value::String(value)) => {
            let value = validated_remembered_username(value);
            unknown.remove("remembered_username");
            value
        }
        Some(serde_json::Value::Null) => {
            unknown.remove("remembered_username");
            None
        }
        _ => None,
    };
    let mut overrides = crate::overrides::ConnectionOverrides::take_from(&mut unknown);
    migrate_connection_settings_v1(&mut unknown, &mut overrides);
    SavedConnectionSettings {
        version,
        remembered_username,
        overrides,
        unknown,
    }
}

/// The keys connection settings version 1 (0.20.6 and older) wrote that
/// 0.20.7 retired. Only an older Deck writes them, so they are consumed on
/// every read and none is written back:
///
/// - `tablet_mode_requested`: the tablet mode is application-wide now
///   (`ClientSettings::tablet_mode_requested`); a connection's own choice is
///   dropped.
/// - `left_option_altgr`: replaced by the connection's Option keys, which
///   start at the application default (Automatic).
/// - `keyboard_mode`: the connection's Typing. `characters` ("always
///   characters", no longer a setting) becomes Characters
///   ([`arcen_input::text::TypingMode::Auto`]); `physical` follows the
///   Typing setting, which is what it did. A `typing_mode` the connection
///   already has wins.
///
/// The Connection menu's per-session Keyboard: Characters is unaffected.
fn migrate_connection_settings_v1(
    unknown: &mut serde_json::Map<String, serde_json::Value>,
    overrides: &mut crate::overrides::ConnectionOverrides,
) {
    unknown.remove("tablet_mode_requested");
    unknown.remove("left_option_altgr");
    let keyboard_mode = unknown
        .remove("keyboard_mode")
        .and_then(|value| value.as_str().map(str::to_owned))
        .as_deref()
        .and_then(arcen_input::text::KeyboardMode::from_token);
    if overrides.typing_mode == crate::overrides::Override::Inherit
        && keyboard_mode == Some(arcen_input::text::KeyboardMode::Characters)
    {
        overrides.typing_mode =
            crate::overrides::Override::Own(arcen_input::text::TypingMode::Auto);
    }
}

pub fn serialize_saved_connections(
    store: &SavedConnectionsStore,
) -> Result<Vec<u8>, ClientConfigError> {
    let mut items: Vec<serde_json::Value> = store
        .connections
        .iter()
        .map(|c| {
            let mut settings = c.settings.unknown.clone();
            settings.insert(
                "version".to_string(),
                c.settings
                    .version
                    .max(SAVED_CONNECTION_SETTINGS_VERSION)
                    .into(),
            );
            if let Some(username) = &c.settings.remembered_username {
                settings.insert(
                    "remembered_username".to_string(),
                    serde_json::Value::String(username.clone()),
                );
            } else {
                settings
                    .entry("remembered_username".to_string())
                    .or_insert(serde_json::Value::Null);
            }
            // Absent where the connection follows Settings, so an untouched
            // connection's stored shape is unchanged.
            c.settings.overrides.write_into(&mut settings);
            let mut entry = c.unknown.clone();
            entry.insert("id".to_string(), c.id.clone().into());
            entry.insert("kind".to_string(), c.kind.as_key().into());
            entry.insert("name".to_string(), c.name.clone().into());
            entry.insert("host".to_string(), c.host.clone().into());
            entry.insert("port".to_string(), c.port.into());
            entry.insert("transport".to_string(), c.transport.as_key().into());
            if let Some(mode) = &c.identity_security_mode {
                entry.insert("security_mode".to_string(), mode.clone().into());
            } else {
                entry.remove("security_mode");
            }
            entry.insert("settings".to_string(), settings.into());
            entry.into()
        })
        .collect();
    items.extend(store.unparsed_connections.iter().cloned());
    let mut value = store.unknown.clone();
    value.insert(
        "version".to_string(),
        store.version.max(SAVED_CONNECTIONS_VERSION).into(),
    );
    value.insert("connections".to_string(), items.into());
    if let Some(id) = &store.last_selected_connection_id {
        value.insert("last_selected_connection_id".to_string(), id.clone().into());
    } else {
        value.remove("last_selected_connection_id");
    }
    if let Some(username) = &store.legacy_username_fallback {
        value.insert(
            "legacy_username_fallback".to_string(),
            username.clone().into(),
        );
    } else {
        value.remove("legacy_username_fallback");
    }
    Ok(serde_json::to_vec_pretty(&serde_json::Value::Object(
        value,
    ))?)
}

pub fn write_saved_connections(
    repository: &ClientConfigRepository,
    store: &mut SavedConnectionsStore,
) -> Result<(), ClientConfigError> {
    let path = repository
        .connections_file()
        .ok_or(ClientConfigError::ConfigUnavailable)?;
    let bytes = serialize_saved_connections(store)?;
    atomic_write_json(&path, &bytes)?;
    // The caller keeps what the next read finds: the bytes just written,
    // parsed, so versions bumped and keys migrated on the way out are the
    // snapshot's too (otherwise its next edit no longer matches the file
    // and reads as another process's change).
    *store = parse_saved_connections(&bytes)?;
    Ok(())
}

/// Persists `store` as a whole (tests and tools).
///
/// # Panics
///
/// When the snapshot cannot be written.
#[allow(
    clippy::expect_used,
    reason = "a test and tooling helper that documents its panic"
)]
pub fn save_saved_connections(repository: &ClientConfigRepository, store: &SavedConnectionsStore) {
    repository
        .save_connections_snapshot(store)
        .expect("test saved-connections snapshot should persist");
}

static ATOMIC_FILE_NONCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug)]
pub enum AtomicWriteStep {
    Created,
    Synced,
}

#[derive(Debug)]
pub struct PendingAtomicFile {
    pub path: std::path::PathBuf,
    pub file: std::fs::File,
    pub renamed: bool,
}

impl Drop for PendingAtomicFile {
    fn drop(&mut self) {
        if !self.renamed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

pub fn atomic_write_json(path: &std::path::Path, bytes: &[u8]) -> Result<(), ClientConfigError> {
    atomic_write_json_with_hook(path, bytes, |_| Ok(()))
}

pub fn atomic_write_json_with_hook(
    path: &std::path::Path,
    bytes: &[u8],
    mut hook: impl FnMut(AtomicWriteStep) -> std::io::Result<()>,
) -> Result<(), ClientConfigError> {
    use std::io::Write;

    let parent = path.parent().ok_or(ClientConfigError::ConfigUnavailable)?;
    std::fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .ok_or(ClientConfigError::ConfigUnavailable)?
        .to_string_lossy();
    let mut pending = None;
    for _ in 0..64 {
        let nonce = ATOMIC_FILE_NONCE.fetch_add(1, Ordering::Relaxed);
        let temporary = parent.join(format!(".{file_name}.tmp-{}-{nonce}", std::process::id()));
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&temporary)
        {
            Ok(file) => {
                pending = Some(PendingAtomicFile {
                    path: temporary,
                    file,
                    renamed: false,
                });
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    }
    let mut pending = pending.ok_or_else(|| {
        ClientConfigError::Io(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not reserve a unique atomic-write file",
        ))
    })?;

    // A symbolic link in the configuration's place is refused on every OS
    // (std reads links on Windows too); only the mode bits below are Unix's.
    if std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(ClientConfigError::Invalid(
            "refusing to replace a symbolic-link configuration file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata.permissions().mode(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0o600,
            Err(error) => return Err(error.into()),
        };
        pending
            .file
            .set_permissions(std::fs::Permissions::from_mode(mode))?;
    }

    hook(AtomicWriteStep::Created)?;
    pending.file.write_all(bytes)?;
    pending.file.sync_all()?;
    hook(AtomicWriteStep::Synced)?;
    std::fs::rename(&pending.path, path)?;
    pending.renamed = true;
    // Persist the rename itself. A directory handle can be fsynced on Unix;
    // Windows refuses to open a directory as a file (access denied) and
    // commits the rename through the file system journal instead.
    if cfg!(unix) {
        std::fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

pub fn migrate_legacy_username(
    store: &mut SavedConnectionsStore,
    repository: &ClientConfigRepository,
) -> Result<(), ClientConfigError> {
    let username = store
        .legacy_username_fallback
        .take()
        .or_else(|| load_legacy_remembered_username(repository));
    let Some(username) = username else {
        return Ok(());
    };
    let identified = store
        .last_selected_connection_id
        .as_ref()
        .and_then(|id| store.connections.iter_mut().find(|saved| saved.id == *id));
    if let Some(saved) = identified
        && saved.settings.remembered_username.is_none()
    {
        saved.settings.remembered_username = Some(username);
        saved.settings.unknown.remove("remembered_username");
    }
    store.version = store.version.max(SAVED_CONNECTIONS_VERSION);
    if store.fingerprint.is_some() {
        *store = repository.save_connections_snapshot(store)?;
    }
    clear_legacy_remembered_username(repository)?;
    Ok(())
}

pub fn load_client_settings(
    repository: &ClientConfigRepository,
) -> Result<ClientSettings, ClientConfigError> {
    let path = repository
        .settings_file()
        .ok_or(ClientConfigError::ConfigUnavailable)?;
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ClientSettings::default());
        }
        Err(error) => return Err(error.into()),
    };
    parse_client_settings(&serde_json::from_str::<serde_json::Value>(&text)?)
}

/// The settings a `settings.json` document holds, migrated to
/// [`CLIENT_SETTINGS_VERSION`] ([`migrate_client_settings`]). Unknown and
/// unreadable keys leave their defaults; the document is never changed
/// here (the next [`save_client_settings`] writes the migrated values and
/// the version, keeping every key it does not know).
#[allow(
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    reason = "one schema walk, moved verbatim; out-of-range numbers keep their historical wrap"
)]
pub fn parse_client_settings(
    value: &serde_json::Value,
) -> Result<ClientSettings, ClientConfigError> {
    let mut settings = ClientSettings::default();
    if !value.is_object() {
        return Err(ClientConfigError::Invalid(
            "top-level value must be an object",
        ));
    }
    let version = value
        .get("version")
        .and_then(serde_json::Value::as_u64)
        .and_then(|version| u32::try_from(version).ok())
        .unwrap_or(1);
    if let Some(level) = value.get("log_level").and_then(serde_json::Value::as_u64) {
        settings.log_level = LogLevel::from_index(level as u8);
    }
    if let Some(mode) = value
        .get("security_mode")
        .and_then(serde_json::Value::as_str)
    {
        settings.security_mode = SecurityMode::from_key(mode);
    }
    if let Some(mode) = value
        .get("performance_mode")
        .and_then(serde_json::Value::as_str)
    {
        settings.performance_mode = PerformanceMode::from_key(mode);
    }
    if let Some(mode) = value
        .get("displays_mode")
        .and_then(serde_json::Value::as_str)
    {
        settings.displays_mode = DisplaysMode::from_key(mode);
    }
    if let Some(mode) = value
        .get("cursor_preference")
        .and_then(serde_json::Value::as_str)
    {
        settings.cursor_preference = match mode {
            "host" => CursorMode::Host,
            _ => CursorMode::Local,
        };
    }
    if let Some(enabled) = value
        .get("clipboard_enabled")
        .and_then(serde_json::Value::as_bool)
    {
        settings.clipboard_enabled = enabled;
    }
    // Microphone consent never survives process launch. Ignore legacy values,
    // including malformed ones, rather than treating them as current consent.
    settings.microphone_enabled = false;
    if let Some(flag) = value
        .get("hidpi_streaming")
        .and_then(serde_json::Value::as_bool)
    {
        settings.hidpi_streaming = flag;
    }
    if let Some(flag) = value
        .get("fullscreen_uses_notch_area")
        .and_then(serde_json::Value::as_bool)
    {
        settings.fullscreen_uses_notch_area = flag;
    }
    if let Some(percent) = value
        .get("remote_ui_scale_percent")
        .and_then(serde_json::Value::as_u64)
    {
        settings.remote_ui_scale_percent = RemoteUiScale::from_percent(percent as u32).as_percent();
    }
    if let Some(mask) = value
        .get("full_color_display_mask")
        .and_then(serde_json::Value::as_u64)
    {
        settings.full_color_display_mask = u8::try_from(mask).unwrap_or(u8::MAX) & 0x0f;
    }
    if let Some(mask) = value
        .get("hidpi_display_mask")
        .and_then(serde_json::Value::as_u64)
    {
        settings.hidpi_display_mask = u8::try_from(mask).unwrap_or(u8::MAX) & 0x0f;
    }
    if let Some(enabled) = value
        .get("tablet_input_enabled")
        .and_then(serde_json::Value::as_bool)
    {
        settings.tablet_input_enabled = enabled;
    }
    settings.tablet_mode_requested = if settings.tablet_input_enabled {
        TabletModeMsg::LocalTermination
    } else {
        TabletModeMsg::DisabledMouseCompat
    };
    if let Some(mode) = value
        .get("tablet_mode_requested")
        .and_then(serde_json::Value::as_str)
    {
        settings.tablet_mode_requested = match mode {
            // Legacy 0.15 token (still written) or the neutral spelling.
            "wacom_usb_bridge" | "usb_tablet_bridge" => TabletModeMsg::UsbTabletBridge,
            "disabled_mouse_compat" => TabletModeMsg::DisabledMouseCompat,
            _ => TabletModeMsg::LocalTermination,
        };
        settings.tablet_input_enabled =
            tablet_mode_allows_typed_pen(settings.tablet_mode_requested);
    }
    settings.usb_forward = read_usb_forward(value);
    if let Some(pending) = value
        .get("pen_notice_pending")
        .and_then(serde_json::Value::as_bool)
    {
        settings.pen_notice_pending = pending;
    }
    let pen_button = |key: &str| {
        value
            .get(key)
            .and_then(serde_json::Value::as_str)
            .and_then(arcen_input::pen_buttons::PenButtonAction::from_token)
    };
    if let Some(action) = pen_button("pen_barrel_button") {
        settings.pen_buttons.barrel = action;
    }
    if let Some(action) = pen_button("pen_lower_button") {
        settings.pen_buttons.lower = action;
    }
    if let Some(action) = pen_button("pen_upper_button") {
        settings.pen_buttons.upper = action;
    }
    if let Some(enabled) = value
        .get("exact_still_image")
        .and_then(serde_json::Value::as_bool)
    {
        settings.exact_still_image = enabled;
    }
    if let Some(enabled) = value
        .get("keep_desk_private")
        .and_then(serde_json::Value::as_bool)
    {
        settings.keep_desk_private = enabled;
    }
    settings.ntp_server = value
        .get("ntp_server")
        .and_then(serde_json::Value::as_str)
        .filter(|server| arcen_telemetry::clock::is_valid_server(server))
        .map(|server| server.trim().to_owned());
    if let Some(enabled) = value.get("canvas").and_then(serde_json::Value::as_bool) {
        settings.canvas = enabled;
    }
    if let Some(mib) = value
        .get("canvas_cache_mib")
        .and_then(serde_json::Value::as_u64)
        .and_then(|mib| u32::try_from(mib).ok())
    {
        settings.canvas_cache_mib = mib;
    }
    let mut color_fidelity = ColorFidelitySettings::default();
    if let Some(key) = value
        .get("color_fidelity")
        .and_then(serde_json::Value::as_str)
    {
        color_fidelity.preset = ColorFidelity::from_key(key);
    }
    if let Some(token) = value
        .get("color_fidelity_codec_override")
        .and_then(serde_json::Value::as_str)
    {
        color_fidelity.overrides.codec = arcen_media::VideoCodec::from_token(token);
    }
    if let Some(token) = value
        .get("color_fidelity_chroma_override")
        .and_then(serde_json::Value::as_str)
    {
        color_fidelity.overrides.chroma = arcen_media::ChromaSubsampling::from_token(token);
    }
    if let Some(token) = value
        .get("color_fidelity_bit_depth_override")
        .and_then(serde_json::Value::as_str)
    {
        color_fidelity.overrides.bit_depth = arcen_media::BitDepth::from_token(token);
    }
    if let Some(token) = value
        .get("color_fidelity_range_override")
        .and_then(serde_json::Value::as_str)
    {
        color_fidelity.overrides.range = arcen_media::ColorRange::from_token(token);
    }
    if let Some(token) = value
        .get("color_fidelity_matrix_override")
        .and_then(serde_json::Value::as_str)
    {
        color_fidelity.overrides.matrix = arcen_media::ColorMatrix::from_token(token);
    }
    if let Some(id) = value
        .get("color_fidelity_variant_override")
        .and_then(serde_json::Value::as_str)
    {
        color_fidelity.variant_override = arcen_media::video::VideoVariant::from_id(id).ok();
    }
    settings.color_fidelity = color_fidelity;
    // Unlike the colour axes -- whose overrides are `Option`, so an
    // unreadable token legitimately means "no override" -- intent has no
    // absent state. An unknown or non-string value therefore leaves the
    // default in place rather than clearing anything, so a settings.json
    // written by a newer build (or hand-edited) can only ever fail back to
    // Legacy builds persisted this independently. It is intentionally ignored
    // now: the user-facing Colour Fidelity preset is the sole authority.
    settings.encode_intent = settings.color_fidelity.preset.encode_intent();
    if let Some(mode) = value
        .get("typing_mode")
        .and_then(serde_json::Value::as_str)
        .and_then(arcen_input::text::TypingMode::from_token)
    {
        settings.typing_mode = mode;
    }
    // `keyboard_capture`; a settings file with only the keyboard grab's
    // token (`always`, `fullscreen`, `never`) keeps its meaning.
    if let Some(policy) = ["keyboard_capture", "keyboard_grab"]
        .into_iter()
        .find_map(|key| value.get(key).and_then(serde_json::Value::as_str))
        .and_then(arcen_input::keyboard::KeyboardCapturePolicy::from_token)
    {
        settings.keyboard_capture = policy;
    }
    if let Some(on) = value
        .get("capture_mac_system_shortcuts")
        .and_then(serde_json::Value::as_bool)
    {
        settings.capture_mac_system_shortcuts = on;
    }
    // `mac_spaces_to_host` (⌃← and ⌃→ to the host, 0.20.x previews) is not
    // read: those keys follow the keyboard switch like every other system
    // shortcut, and the next save drops the key.
    if let Some(on) = value
        .get("mac_system_shortcut_offer_answered")
        .and_then(serde_json::Value::as_bool)
    {
        settings.mac_system_shortcut_offer_answered = on;
    }
    if let Some(chord) = value
        .get("keyboard_switch")
        .and_then(serde_json::Value::as_str)
        .and_then(arcen_input::keyboard::KeyboardSwitchChord::parse)
    {
        settings.keyboard_switch = chord.or_default();
    }
    // `option_keys` knows Automatic; older builds wrote only
    // `option_key_mode`, their default included (see `from_settings`).
    settings.option_key_mode = arcen_input::text::OptionKeyPreference::from_settings(
        value.get("option_keys").and_then(serde_json::Value::as_str),
        value
            .get("option_key_mode")
            .and_then(serde_json::Value::as_str),
    );
    if let Some(chars) = value
        .get("paste_confirm_above")
        .and_then(serde_json::Value::as_u64)
        .and_then(|chars| usize::try_from(chars).ok())
    {
        settings.paste.confirm_above = chars;
    }
    if let Some(rate) = value
        .get("paste_chars_per_second")
        .and_then(serde_json::Value::as_u64)
        .and_then(|rate| u32::try_from(rate).ok())
    {
        settings.paste.chars_per_second = rate;
    }
    settings.paste = settings.paste.clamped();
    // This Deck writes the tablet mode it derived from `usb_forward` beside
    // it. A file whose mode no longer matches was edited by an older Deck,
    // which keeps the version and the unknown `usb_forward`: its edit wins,
    // as in the version 2 to 3 step.
    let derived_mode = value
        .get(USB_FORWARD_MODE_KEY)
        .and_then(serde_json::Value::as_str);
    let edited_by_older_deck =
        derived_mode != Some(tablet_mode_token(settings.tablet_mode_requested));
    let version = if edited_by_older_deck {
        version.min(2)
    } else {
        version
    };
    migrate_client_settings(&mut settings, version);
    Ok(settings)
}

/// The ticked devices: `usb_forward_devices` (version 4), unless an older
/// Deck changed the version 3 `usb_forward` after this one wrote the list
/// (it keeps the list it does not know, and its single tick then differs
/// from the list's first): that tick wins, as an older Deck's edit of the
/// tablet mode does. A version 3 file's `usb_forward` is a list of one.
fn read_usb_forward(value: &serde_json::Value) -> crate::hid_devices::ForwardChoice {
    use crate::hid_devices::ForwardChoice;
    let single = value
        .get("usb_forward")
        .map_or_else(ForwardChoice::nothing, ForwardChoice::from_json);
    match value.get(USB_FORWARD_DEVICES_KEY) {
        Some(list) => {
            let list = ForwardChoice::from_json(list);
            if list.to_json() == single.to_json() {
                list
            } else {
                single
            }
        }
        None => single,
    }
}

/// Every ticked device (version 4); `usb_forward` keeps the first for an
/// older Deck.
const USB_FORWARD_DEVICES_KEY: &str = "usb_forward_devices";

/// Beside `usb_forward`: the tablet mode this Deck derived from it, so a
/// later read can tell an older Deck's edit of `tablet_mode_requested`.
const USB_FORWARD_MODE_KEY: &str = "usb_forward_mode";

/// The `settings.json` token of a tablet mode (Native tablet keeps its 0.15
/// spelling for older Decks).
const fn tablet_mode_token(mode: TabletModeMsg) -> &'static str {
    match mode {
        TabletModeMsg::LocalTermination => "local_termination",
        TabletModeMsg::UsbTabletBridge => "wacom_usb_bridge",
        TabletModeMsg::DisabledMouseCompat => "disabled_mouse_compat",
    }
}

/// The settings version this Deck writes (`"version"` in `settings.json`;
/// a file without one is version 1).
pub const CLIENT_SETTINGS_VERSION: u32 = 4;

/// Brings settings read from a version-`version` file to
/// [`CLIENT_SETTINGS_VERSION`].
///
/// Version 1 to 2 (0.20.7), once, as the file is written as version 2:
/// - the tablet mode becomes one application-wide choice, Tablet support for
///   everyone (each saved connection's own mode is dropped);
/// - the Option keys go back to Automatic.
///
/// Version 2 to 3 (Settings › USB forwarding), once: the tablet mode
/// becomes a forwarded device.
/// - Native tablet ticks the first pen tablet attached
///   ([`crate::hid_devices::ForwardTick::FirstTablet`]), or keeps the
///   tablet already ticked;
/// - Tablet support unticks a ticked tablet (a Deck from before the device
///   list wrote the mode the user chose there);
/// - Mouse only, which is gone, is Tablet support with a notice
///   ([`ClientSettings::pen_notice_pending`]).
///
/// The same step runs again for a file an older Deck edited after it (its
/// `tablet_mode_requested` no longer matches `usb_forward_mode`).
///
/// Version 3 to 4 (several devices, ADR 0030), as the file is read: the one
/// ticked device becomes a list of one (`usb_forward_devices`), and any
/// number may be ticked from then on, one pen tablet among them. The first
/// tick stays in `usb_forward` for a version 3 Deck; a change it makes
/// there wins over the list ([`read_usb_forward`]).
///
/// Every version: the tablet mode is the forwarded device's
/// ([`crate::hid_devices::ForwardChoice::tablet_mode`]), so a Deck that
/// reads only `tablet_mode_requested` asks for what this one would.
///
/// Every version: "always characters" is Characters and "system shortcuts
/// to the remote computer when fullscreen" is the system-shortcuts switch on
/// ([`ClientSettings::set_system_shortcuts_to_host`]), since neither is a
/// setting any more. Paste as Keystrokes and everything else keep their
/// values, the cursor choice included: it is the request a host that does
/// not know the automatic cursor serves (`cursor_automatic_v1`).
pub fn migrate_client_settings(settings: &mut ClientSettings, version: u32) {
    if version < 2 {
        settings.tablet_mode_requested = TabletModeMsg::LocalTermination;
        settings.tablet_input_enabled =
            tablet_mode_allows_typed_pen(TabletModeMsg::LocalTermination);
        settings.option_key_mode = arcen_input::text::OptionKeyPreference::Automatic;
    }
    if version < 3 {
        use crate::hid_devices::ForwardTick;
        match settings.tablet_mode_requested {
            TabletModeMsg::UsbTabletBridge => {
                if !settings.usb_forward.is_tablet() {
                    settings.usb_forward =
                        std::mem::take(&mut settings.usb_forward).with(ForwardTick::FirstTablet);
                }
            }
            TabletModeMsg::LocalTermination | TabletModeMsg::DisabledMouseCompat => {
                if settings.usb_forward.is_tablet() {
                    settings.usb_forward =
                        std::mem::take(&mut settings.usb_forward).without_tablet();
                }
                settings.pen_notice_pending |=
                    settings.tablet_mode_requested == TabletModeMsg::DisabledMouseCompat;
            }
        }
    }
    let choice = std::mem::take(&mut settings.usb_forward);
    settings.set_usb_forward(choice);
    settings.typing_mode = crate::overrides::stored_typing_mode(settings.typing_mode);
    if settings.keyboard_capture == arcen_input::keyboard::KeyboardCapturePolicy::Fullscreen {
        settings.keyboard_capture = arcen_input::keyboard::KeyboardCapturePolicy::Host;
        settings.capture_mac_system_shortcuts = true;
    }
}

pub fn save_client_settings(
    repository: &ClientConfigRepository,
    settings: &ClientSettings,
) -> Result<(), ClientConfigError> {
    let path = repository
        .settings_file()
        .ok_or(ClientConfigError::ConfigUnavailable)?;
    let mut value = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<serde_json::Value>(&bytes)?
            .as_object()
            .cloned()
            .ok_or(ClientConfigError::Invalid(
                "client settings top-level value must be an object",
            ))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_json::Map::new(),
        Err(error) => return Err(error.into()),
    };
    write_client_settings_into(settings, &mut value);
    let bytes = serde_json::to_vec_pretty(&serde_json::Value::Object(value))?;
    atomic_write_json(&path, &bytes)
}

/// `settings.json`'s record of the bundled USB component version this Deck
/// last restarted the component for (`arcen_usb_bridge::component_ipc::
/// ComponentRestart`). Not part of [`ClientSettings`]: a save keeps it, as
/// every key it does not write.
pub const USB_COMPONENT_RESTART_KEY: &str = "usb_component_restarted_for";

/// The bundled USB component version a restart was last attempted for.
#[must_use]
pub fn usb_component_restarted_for(repository: &ClientConfigRepository) -> Option<String> {
    let bytes = std::fs::read(repository.settings_file()?).ok()?;
    serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()?
        .get(USB_COMPONENT_RESTART_KEY)?
        .as_str()
        .filter(|version| arcen_usb_bridge::component_ipc::valid_version(version))
        .map(str::to_owned)
}

/// Records that the USB component was restarted for the bundled `version`,
/// before the restart, so it is not attempted again for that version.
///
/// # Errors
///
/// The settings cannot be read or written.
pub fn record_usb_component_restart(
    repository: &ClientConfigRepository,
    version: &str,
) -> Result<(), ClientConfigError> {
    let path = repository
        .settings_file()
        .ok_or(ClientConfigError::ConfigUnavailable)?;
    let mut value = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<serde_json::Value>(&bytes)?
            .as_object()
            .cloned()
            .ok_or(ClientConfigError::Invalid(
                "client settings top-level value must be an object",
            ))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // A new file is a whole settings file, so its version is right.
            let mut value = serde_json::Map::new();
            write_client_settings_into(&ClientSettings::default(), &mut value);
            value
        }
        Err(error) => return Err(error.into()),
    };
    value.insert(USB_COMPONENT_RESTART_KEY.to_string(), version.into());
    let bytes = serde_json::to_vec_pretty(&serde_json::Value::Object(value))?;
    atomic_write_json(&path, &bytes)
}

/// Writes `settings` into a `settings.json` object, as version
/// [`CLIENT_SETTINGS_VERSION`] or the object's own when that is newer (a
/// newer Deck's file keeps its version, so its migrations never run
/// twice); keys it does not write stay as they are.
#[allow(clippy::too_many_lines, reason = "one schema write, moved verbatim")]
pub fn write_client_settings_into(
    settings: &ClientSettings,
    value: &mut serde_json::Map<String, serde_json::Value>,
) {
    let version = value
        .get("version")
        .and_then(serde_json::Value::as_u64)
        .and_then(|version| u32::try_from(version).ok())
        .unwrap_or(1)
        .max(CLIENT_SETTINGS_VERSION);
    value.insert("version".to_string(), version.into());
    value.insert("log_level".to_string(), settings.log_level.index().into());
    value.insert(
        "security_mode".to_string(),
        settings.security_mode.key().into(),
    );
    value.insert(
        "performance_mode".to_string(),
        settings.performance_mode.key().into(),
    );
    value.insert(
        "displays_mode".to_string(),
        settings.displays_mode.key().into(),
    );
    value.insert(
        "cursor_preference".to_string(),
        match settings.cursor_preference {
            CursorMode::Local => "local",
            CursorMode::Host => "host",
        }
        .into(),
    );
    value.insert(
        "clipboard_enabled".to_string(),
        settings.clipboard_enabled.into(),
    );
    value.insert(
        "hidpi_streaming".to_string(),
        settings.hidpi_streaming.into(),
    );
    value.insert(
        "typing_mode".to_string(),
        settings.typing_mode.token().into(),
    );
    value.insert(
        "keyboard_capture".to_string(),
        settings.keyboard_capture.token().into(),
    );
    value.insert(
        "capture_mac_system_shortcuts".to_string(),
        settings.capture_mac_system_shortcuts.into(),
    );
    value.remove("mac_spaces_to_host");
    value.insert(
        "mac_system_shortcut_offer_answered".to_string(),
        settings.mac_system_shortcut_offer_answered.into(),
    );
    value.insert(
        "keyboard_switch".to_string(),
        settings.keyboard_switch.pc_text().into(),
    );
    value.insert(
        "option_keys".to_string(),
        settings.option_key_mode.token().into(),
    );
    // For older builds, which read only this key.
    value.insert(
        "option_key_mode".to_string(),
        settings
            .option_key_mode
            .resolve(arcen_protocol::messages::HostPlatform::Unknown)
            .token()
            .into(),
    );
    value.insert(
        "paste_confirm_above".to_string(),
        settings.paste.confirm_above.into(),
    );
    value.insert(
        "paste_chars_per_second".to_string(),
        settings.paste.chars_per_second.into(),
    );
    value.insert(
        "fullscreen_uses_notch_area".to_string(),
        settings.fullscreen_uses_notch_area.into(),
    );
    value.insert(
        "remote_ui_scale_percent".to_string(),
        settings.remote_ui_scale_percent.into(),
    );
    value.insert(
        "full_color_display_mask".to_string(),
        settings.full_color_display_mask.into(),
    );
    value.insert(
        "hidpi_display_mask".to_string(),
        settings.hidpi_display_mask.into(),
    );
    value.insert(
        "tablet_input_enabled".to_string(),
        settings.tablet_input_enabled.into(),
    );
    value.insert(
        "exact_still_image".to_string(),
        settings.exact_still_image.into(),
    );
    value.insert(
        "keep_desk_private".to_string(),
        settings.keep_desk_private.into(),
    );
    if let Some(server) = &settings.ntp_server {
        value.insert("ntp_server".to_string(), server.clone().into());
    }
    value.insert("canvas".to_string(), settings.canvas.into());
    value.insert(
        "canvas_cache_mib".to_string(),
        settings.canvas_cache_mib.into(),
    );
    value.insert(
        "tablet_mode_requested".to_string(),
        tablet_mode_token(settings.tablet_mode_requested).into(),
    );
    value.insert(
        USB_FORWARD_MODE_KEY.to_string(),
        tablet_mode_token(settings.tablet_mode_requested).into(),
    );
    if let Some(choice) = settings.usb_forward.to_json() {
        value.insert("usb_forward".to_string(), choice);
        value.insert(
            USB_FORWARD_DEVICES_KEY.to_string(),
            settings.usb_forward.to_json_list(),
        );
    } else {
        value.remove("usb_forward");
        value.remove(USB_FORWARD_DEVICES_KEY);
    }
    if settings.pen_notice_pending {
        value.insert("pen_notice_pending".to_string(), true.into());
    } else {
        value.remove("pen_notice_pending");
    }
    for (key, action) in [
        ("pen_barrel_button", settings.pen_buttons.barrel),
        ("pen_lower_button", settings.pen_buttons.lower),
        ("pen_upper_button", settings.pen_buttons.upper),
    ] {
        value.insert(key.to_string(), action.token().into());
    }
    value.insert(
        "color_fidelity".to_string(),
        settings.color_fidelity.preset.key().into(),
    );
    match settings.color_fidelity.overrides.codec {
        Some(codec) => {
            value.insert(
                "color_fidelity_codec_override".to_string(),
                codec.token().into(),
            );
        }
        None => {
            value.remove("color_fidelity_codec_override");
        }
    }
    match settings.color_fidelity.overrides.chroma {
        Some(chroma) => {
            value.insert(
                "color_fidelity_chroma_override".to_string(),
                chroma.token().into(),
            );
        }
        None => {
            value.remove("color_fidelity_chroma_override");
        }
    }
    match settings.color_fidelity.overrides.bit_depth {
        Some(bit_depth) => {
            value.insert(
                "color_fidelity_bit_depth_override".to_string(),
                bit_depth.token().into(),
            );
        }
        None => {
            value.remove("color_fidelity_bit_depth_override");
        }
    }
    match settings.color_fidelity.overrides.range {
        Some(range) => {
            value.insert(
                "color_fidelity_range_override".to_string(),
                range.token().into(),
            );
        }
        None => {
            value.remove("color_fidelity_range_override");
        }
    }
    match settings.color_fidelity.overrides.matrix {
        Some(matrix) => {
            value.insert(
                "color_fidelity_matrix_override".to_string(),
                matrix.token().into(),
            );
        }
        None => {
            value.remove("color_fidelity_matrix_override");
        }
    }
    match settings.color_fidelity.variant_override {
        Some(variant) => {
            value.insert(
                "color_fidelity_variant_override".to_string(),
                variant.id().into(),
            );
        }
        None => {
            value.remove("color_fidelity_variant_override");
        }
    }
    value.insert(
        "encode_intent".to_string(),
        settings
            .color_fidelity
            .preset
            .encode_intent()
            .token()
            .into(),
    );
}

pub fn load_legacy_remembered_username(repository: &ClientConfigRepository) -> Option<String> {
    if let Some(username) = repository
        .remembered_username_file()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|username| validated_remembered_username(&username))
    {
        return Some(username);
    }
    let value = repository
        .settings_file()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())?;
    value
        .get("remembered_username")
        .and_then(serde_json::Value::as_str)
        .and_then(validated_remembered_username)
}

pub fn clear_legacy_remembered_username(
    repository: &ClientConfigRepository,
) -> Result<(), ClientConfigError> {
    if let Some(path) = repository.remembered_username_file() {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    let Some(path) = repository.settings_file() else {
        return Ok(());
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut value = serde_json::from_str::<serde_json::Value>(&text)?;
    let object = value.as_object_mut().ok_or(ClientConfigError::Invalid(
        "client settings top-level value must be an object",
    ))?;
    if object.remove("remembered_username").is_some() {
        atomic_write_json(&path, &serde_json::to_vec_pretty(&value)?)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overrides::{ConnectionOverrides, Override};
    use arcen_input::keyboard::KeyboardCapturePolicy;
    use arcen_input::text::{OptionKeyMode, OptionKeyPreference, TypingMode};

    #[test]
    fn the_usb_component_restart_is_recorded_and_survives_a_settings_save() {
        let directory = std::env::temp_dir().join(format!(
            "arcen-usb-restart-{}-{}",
            std::process::id(),
            line!()
        ));
        std::fs::create_dir_all(&directory).expect("create");
        let repository = ClientConfigRepository::at(directory.clone());
        assert_eq!(usb_component_restarted_for(&repository), None);
        // No settings file yet: the record makes a whole one.
        record_usb_component_restart(&repository, "0.22.3").expect("record");
        assert_eq!(
            usb_component_restarted_for(&repository).as_deref(),
            Some("0.22.3")
        );
        let loaded = load_client_settings(&repository).expect("load");
        assert_eq!(
            format!("{loaded:?}"),
            format!("{:?}", ClientSettings::default()),
            "a whole default settings file"
        );
        // A later settings save keeps the record.
        save_client_settings(&repository, &loaded).expect("save");
        assert_eq!(
            usb_component_restarted_for(&repository).as_deref(),
            Some("0.22.3")
        );
        record_usb_component_restart(&repository, "0.22.4").expect("record");
        assert_eq!(
            usb_component_restarted_for(&repository).as_deref(),
            Some("0.22.4")
        );
        assert_eq!(
            usb_component_restarted_for(&ClientConfigRepository::new(None)),
            None
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    fn settings(json: serde_json::Value) -> ClientSettings {
        parse_client_settings(&json).expect("settings parse")
    }

    fn written(settings: &ClientSettings) -> serde_json::Value {
        let mut object = serde_json::Map::new();
        write_client_settings_into(settings, &mut object);
        serde_json::Value::Object(object)
    }

    fn connection_settings(json: serde_json::Value) -> SavedConnectionSettings {
        parse_saved_connection_settings(Some(json))
    }

    #[test]
    fn a_store_written_once_after_migration_can_be_edited_by_the_same_deck() {
        let root = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .join(format!("arcen-config-migrated-edit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let repository = ClientConfigRepository::at(root.clone());
        // A 0.20.6 store: connection settings version 1, a retired key.
        std::fs::write(
            repository.connections_file().unwrap(),
            serde_json::to_vec(&serde_json::json!({
                "version": 2,
                "connections": [{
                    "id": "studio", "name": "Studio", "host": "203.0.113.10",
                    "port": 18444, "transport": "quic",
                    "settings": {"version": 1, "keyboard_mode": "characters"},
                }],
            }))
            .unwrap(),
        )
        .unwrap();
        // The first write (selecting it) migrates the file...
        let store = repository.set_last_selected("studio").unwrap();
        // ...and the snapshot it returns is what the file now holds, so the
        // next edit is not mistaken for another process's change.
        let original = store.connections[0].clone();
        assert_eq!(original.settings.version, SAVED_CONNECTION_SETTINGS_VERSION);
        let mut renamed = original.clone();
        renamed.name = "Studio B".to_owned();
        let store = repository
            .update_connection("studio", &original, renamed)
            .unwrap();
        assert_eq!(store.connections[0].name, "Studio B");
        let on_disk = load_saved_connections(&repository).unwrap().unwrap();
        assert_eq!(
            store.connections, on_disk.connections,
            "the snapshot is the file"
        );
        assert_eq!(store.fingerprint, on_disk.fingerprint);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_cursor_in_remote_video_is_kept() {
        // No automatic fallback to the host's cursor exists yet, so the
        // choice stays; only the version moves on.
        let read = settings(serde_json::json!({"cursor_preference": "host"}));
        assert_eq!(read.cursor_preference, CursorMode::Host);
        assert_eq!(written(&read)["version"], CLIENT_SETTINGS_VERSION);
        assert_eq!(written(&read)["cursor_preference"], "host");
    }

    #[test]
    fn a_newer_settings_object_keeps_its_version_and_unknown_keys() {
        let file = serde_json::json!({
            "version": 4,
            "typing_mode": "keys",
            "a_version_4_setting": {"kept": true},
        });
        let read = settings(file.clone());
        assert_eq!(read.typing_mode, TypingMode::Keys);
        let mut object = file.as_object().cloned().unwrap();
        write_client_settings_into(&read, &mut object);
        assert_eq!(object["version"], 4);
        assert_eq!(object["a_version_4_setting"]["kept"], true);
    }

    #[test]
    fn always_characters_becomes_characters() {
        for version in [1, 2] {
            let read = settings(serde_json::json!({
                "version": version,
                "typing_mode": "characters",
            }));
            assert_eq!(read.typing_mode, TypingMode::Auto, "version {version}");
            assert_eq!(written(&read)["typing_mode"], "auto");
        }
        let keys = settings(serde_json::json!({"typing_mode": "keys"}));
        assert_eq!(keys.typing_mode, TypingMode::Keys);
        // The Connection menu's per-session Characters still types every
        // character as text over the migrated setting.
        assert_eq!(
            arcen_input::text::KeyboardMode::Characters.typing_mode(TypingMode::Auto),
            TypingMode::Characters
        );
    }

    #[test]
    fn remote_when_fullscreen_becomes_the_system_shortcuts_switch_on() {
        use crate::settings::SystemShortcutRoute::{MacEventTap, PcKeyboardHook};
        let read = settings(serde_json::json!({
            "keyboard_capture": "fullscreen",
            "capture_mac_system_shortcuts": false,
        }));
        assert_eq!(read.keyboard_capture, KeyboardCapturePolicy::Host);
        assert!(read.system_shortcuts_to_host(MacEventTap));
        assert!(read.system_shortcuts_to_host(PcKeyboardHook));
        // The defaults are unchanged: off on a Mac, on on a PC.
        let defaults = ClientSettings::default();
        assert!(!defaults.system_shortcuts_to_host(MacEventTap));
        assert!(defaults.system_shortcuts_to_host(PcKeyboardHook));
        let this_computer = settings(serde_json::json!({
            "keyboard_capture": "this_computer",
            "capture_mac_system_shortcuts": true,
        }));
        assert!(!this_computer.system_shortcuts_to_host(MacEventTap));
        assert!(!this_computer.system_shortcuts_to_host(PcKeyboardHook));
        let mut switched = this_computer;
        switched.set_system_shortcuts_to_host(MacEventTap, true);
        assert!(switched.system_shortcuts_to_host(MacEventTap));
        switched.set_system_shortcuts_to_host(PcKeyboardHook, false);
        assert_eq!(
            switched.keyboard_capture,
            KeyboardCapturePolicy::ThisComputer
        );
    }

    #[test]
    fn the_tablet_mode_is_one_choice_and_everyone_starts_on_tablet_support() {
        let read = settings(serde_json::json!({
            "tablet_mode_requested": "wacom_usb_bridge",
            "tablet_input_enabled": false,
        }));
        assert_eq!(read.tablet_mode_requested, TabletModeMsg::LocalTermination);
        assert!(read.tablet_input_enabled);
        let current = settings(serde_json::json!({
            "version": 2,
            "tablet_mode_requested": "wacom_usb_bridge",
        }));
        assert_eq!(
            current.tablet_mode_requested,
            TabletModeMsg::UsbTabletBridge
        );
        // A connection's own mode is dropped, and never written back.
        let connection = connection_settings(serde_json::json!({
            "version": 1,
            "tablet_mode_requested": "wacom_usb_bridge",
        }));
        assert!(connection.unknown.is_empty());
        let store = SavedConnectionsStore::with_connections(vec![SavedConnectionSummary {
            id: "studio".to_owned(),
            kind: ConnectionKind::DirectMachine,
            name: "Studio".to_owned(),
            host: "203.0.113.10".to_owned(),
            port: 18_444,
            use_tls: true,
            transport: SavedTransport::Quic,
            identity_security_mode: None,
            settings: connection,
            unknown: serde_json::Map::new(),
        }]);
        let bytes = serialize_saved_connections(&store).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(!text.contains("tablet_mode_requested"), "{text}");
        assert!(text.contains("\"version\": 2"), "{text}");
    }

    #[test]
    fn a_saved_tablet_mode_becomes_the_forwarded_device_once() {
        use crate::hid_devices::ForwardChoice;
        // Native tablet: the first tablet attached is ticked, and the mode
        // an older Deck reads stays Native tablet.
        let native = settings(serde_json::json!({
            "version": 2,
            "tablet_mode_requested": "wacom_usb_bridge",
        }));
        assert_eq!(native.usb_forward, ForwardChoice::first_tablet());
        assert_eq!(native.tablet_mode_requested, TabletModeMsg::UsbTabletBridge);
        assert!(!native.tablet_input_enabled);
        assert!(!native.pen_notice_pending);
        let out = written(&native);
        assert_eq!(out["version"], CLIENT_SETTINGS_VERSION);
        assert_eq!(out["usb_forward"]["first_tablet"], true);
        assert_eq!(out["tablet_mode_requested"], "wacom_usb_bridge");
        assert_eq!(settings(out).usb_forward, ForwardChoice::first_tablet());

        // Mouse only: Tablet support, with the notice once.
        let mouse = settings(serde_json::json!({
            "version": 2,
            "tablet_mode_requested": "disabled_mouse_compat",
            "tablet_input_enabled": false,
        }));
        assert_eq!(mouse.usb_forward, ForwardChoice::nothing());
        assert_eq!(mouse.tablet_mode_requested, TabletModeMsg::LocalTermination);
        assert!(mouse.tablet_input_enabled);
        assert!(mouse.pen_notice_pending);
        let out = written(&mouse);
        assert_eq!(out["tablet_mode_requested"], "local_termination");
        assert_eq!(out["tablet_input_enabled"], true);
        assert_eq!(out["pen_notice_pending"], true);
        let mut reread = settings(out);
        assert!(reread.pen_notice_pending, "kept until it is shown");
        reread.pen_notice_pending = false;
        assert!(written(&reread).get("pen_notice_pending").is_none());

        // Tablet support stays as it is.
        let pen = settings(serde_json::json!({
            "version": 2,
            "tablet_mode_requested": "local_termination",
        }));
        assert_eq!(pen.usb_forward, ForwardChoice::nothing());
        assert!(!pen.pen_notice_pending);
        assert!(written(&pen).get("usb_forward").is_none());
    }

    #[test]
    fn the_mode_follows_the_device_and_an_older_decks_edit_wins() {
        use crate::hid_devices::ForwardChoice;
        let tablet = ForwardChoice::device(0x056A, 0x0027, None, true);
        let panel = ForwardChoice::device(0x1234, 0x0001, None, false);
        // A version 3 file as this Deck writes it, with the tablet ticked.
        let mut ticked = ClientSettings::default();
        ticked.set_usb_forward(tablet.clone());
        let file = written(&ticked);
        assert_eq!(file["version"], CLIENT_SETTINGS_VERSION);
        assert_eq!(file["tablet_mode_requested"], "wacom_usb_bridge");
        assert_eq!(file["usb_forward_mode"], "wacom_usb_bridge");
        let read = settings(file.clone());
        assert_eq!(read.usb_forward, tablet);
        assert_eq!(read.tablet_mode_requested, TabletModeMsg::UsbTabletBridge);

        // An older Deck reads it, the user picks Tablet support there, and
        // it saves: the version stays 3 and `usb_forward` stays, unknown to
        // it. Its edit wins.
        let edited = |mode: &str| {
            let mut file = file.clone();
            file["tablet_mode_requested"] = serde_json::json!(mode);
            file["tablet_input_enabled"] = serde_json::json!(mode == "local_termination");
            settings(file)
        };
        let tablet_support = edited("local_termination");
        assert_eq!(tablet_support.usb_forward, ForwardChoice::nothing());
        assert_eq!(
            tablet_support.tablet_mode_requested,
            TabletModeMsg::LocalTermination
        );
        assert!(!tablet_support.pen_notice_pending);
        let mouse = edited("disabled_mouse_compat");
        assert_eq!(mouse.usb_forward, ForwardChoice::nothing());
        assert_eq!(mouse.tablet_mode_requested, TabletModeMsg::LocalTermination);
        assert!(mouse.pen_notice_pending, "Mouse only is gone, said once");
        // Written back, the file is this Deck's again.
        let rewritten = written(&tablet_support);
        assert_eq!(rewritten["usb_forward_mode"], "local_termination");
        assert!(rewritten.get("usb_forward").is_none());
        assert_eq!(settings(rewritten).usb_forward, ForwardChoice::nothing());

        // Another device keeps the pen on Tablet support; an older Deck
        // that turns Native tablet on there ticks the first tablet instead.
        let mut other = ClientSettings::default();
        other.set_usb_forward(panel.clone());
        let file = written(&other);
        assert_eq!(file["tablet_mode_requested"], "local_termination");
        assert_eq!(settings(file.clone()).usb_forward, panel);
        let mut native = file;
        native["tablet_mode_requested"] = serde_json::json!("wacom_usb_bridge");
        let native = settings(native);
        assert_eq!(
            native.usb_forward,
            panel.with(crate::hid_devices::ForwardTick::FirstTablet)
        );
        assert_eq!(native.tablet_mode_requested, TabletModeMsg::UsbTabletBridge);
    }

    #[test]
    fn the_one_ticked_device_becomes_a_list_and_an_older_decks_tick_wins() {
        use crate::hid_devices::{ForwardChoice, ForwardTick};
        // A version 3 file: one device in `usb_forward`.
        let version_3 = settings(serde_json::json!({
            "version": 3,
            "tablet_mode_requested": "local_termination",
            "usb_forward_mode": "local_termination",
            "usb_forward": { "vendor_id": 0x1234, "product_id": 1, "tablet": false },
        }));
        let panel = ForwardChoice::device(0x1234, 1, None, false);
        assert_eq!(version_3.usb_forward, panel);
        // Several devices, a tablet among them, each with its serial.
        let several = panel
            .clone()
            .with(ForwardTick::Device {
                vendor_id: 0x054C,
                product_id: 0x0CE6,
                serial: Some("PAD-A".to_owned()),
                tablet: false,
            })
            .with(ForwardTick::Device {
                vendor_id: 0x054C,
                product_id: 0x0CE6,
                serial: Some("PAD-B".to_owned()),
                tablet: false,
            })
            .with(ForwardTick::Device {
                vendor_id: 0x056A,
                product_id: 0x0027,
                serial: None,
                tablet: true,
            });
        assert_eq!(several.ticks().len(), 4);
        let mut saved = ClientSettings::default();
        saved.set_usb_forward(several.clone());
        let file = written(&saved);
        assert_eq!(file["version"], CLIENT_SETTINGS_VERSION);
        assert_eq!(file["tablet_mode_requested"], "wacom_usb_bridge");
        // An older Deck reads the tablet, the first tick.
        assert_eq!(file["usb_forward"]["vendor_id"], 0x056A);
        assert_eq!(
            file["usb_forward_devices"].as_array().map(Vec::len),
            Some(4)
        );
        assert_eq!(file["usb_forward_devices"][2]["serial"], "PAD-A");
        assert_eq!(settings(file.clone()).usb_forward, several);
        // An older Deck ticks another device there: its tick wins.
        let mut edited = file.clone();
        edited["usb_forward"] =
            serde_json::json!({ "vendor_id": 0x0F0F, "product_id": 2, "tablet": false });
        assert_eq!(
            settings(edited).usb_forward,
            ForwardChoice::device(0x0F0F, 2, None, false)
        );
        // Nothing ticked: neither key is written.
        let mut none = saved;
        none.set_usb_forward(ForwardChoice::nothing());
        let out = written(&none);
        assert!(out.get("usb_forward").is_none() && out.get("usb_forward_devices").is_none());
    }

    #[test]
    fn the_option_keys_go_back_to_automatic_everywhere() {
        let read = settings(serde_json::json!({
            "option_keys": "both_characters",
            "option_key_mode": "both_characters",
        }));
        assert_eq!(read.option_key_mode, OptionKeyPreference::Automatic);
        let current = settings(serde_json::json!({
            "version": 2,
            "option_keys": "both_characters",
            "option_key_mode": "both_characters",
        }));
        assert_eq!(
            current.option_key_mode,
            OptionKeyPreference::Chosen(OptionKeyMode::BothCharacters)
        );
        let connection = connection_settings(serde_json::json!({
            "version": 1,
            "left_option_altgr": true,
        }));
        assert_eq!(connection.overrides.option_keys, Override::Inherit);
        assert!(connection.unknown.is_empty());
    }

    #[test]
    fn a_connections_keyboard_mode_becomes_its_typing() {
        let characters = connection_settings(serde_json::json!({"keyboard_mode": "characters"}));
        assert_eq!(
            characters.overrides.typing_mode,
            Override::Own(TypingMode::Auto)
        );
        let physical = connection_settings(serde_json::json!({"keyboard_mode": "physical"}));
        assert_eq!(physical.overrides, ConnectionOverrides::default());
        let both = connection_settings(serde_json::json!({
            "keyboard_mode": "characters",
            "typing_mode": "keys",
        }));
        assert_eq!(both.overrides.typing_mode, Override::Own(TypingMode::Keys));
        assert!(both.unknown.is_empty());
    }

    #[test]
    fn the_migration_keeps_paste_tuning_and_everything_else() {
        let read = settings(serde_json::json!({
            "paste_confirm_above": 500,
            "paste_chars_per_second": 10,
            "displays_mode": "windowed",
            "clipboard_enabled": false,
            "keyboard_switch": "Ctrl+Alt+Shift+Z",
            "pen_barrel_button": "middle_click",
        }));
        assert_eq!(read.paste.confirm_above, 500);
        assert_eq!(read.paste.chars_per_second, 10);
        assert_eq!(read.displays_mode, DisplaysMode::Windowed);
        assert!(!read.clipboard_enabled);
        assert_eq!(
            read.keyboard_switch,
            arcen_input::keyboard::KeyboardSwitchChord::CONTROL_ALT_SHIFT_Z
        );
        assert_eq!(
            read.pen_buttons.barrel,
            arcen_input::pen_buttons::PenButtonAction::MiddleClick
        );
        // Reading what was written migrates nothing again.
        let again = settings(written(&read));
        assert_eq!(written(&again), written(&read));
    }
}
