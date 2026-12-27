// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! A secure prompt over a joined, unlocked session (ADR 0025; issue #449).
//!
//! The Deck behaves like the desk: when the operating system raises a prompt
//! the desk would see and answer, such as Windows' User Account Control
//! consent on the secure desktop, the Deck sees it and answers it with the
//! same keyboard and mouse, and the desktop comes back when it closes.
//!
//! On Windows the prompt is drawn on the secure desktop (`Winlogon`), which
//! only `LocalSystem` may read or send input to. The session agent runs as the
//! signed-in user, so a small `LocalSystem` bridge in the same session reads
//! that desktop and replays the agent's input there. This module holds every
//! decision of that arrangement that needs no operating system:
//!
//! * which phase the session is in ([`prompt_phase`]), including whether
//!   the secure desktop shows a prompt or Windows' own sign-in screen
//!   ([`InputDesktop::secure`]), and what capture, input and desk-privacy
//!   proof do in it ([`capture_source`], [`input_route`],
//!   [`desk_input_check`]);
//! * the frame feed the bridge writes and the capture engine reads
//!   ([`FeedHeader`], [`crop_plan`], the sequence lock [`seqlock_read`] and
//!   the bridge's liveness [`HeartbeatWatch`], [`FeedVerdict`]);
//! * the records the agent sends the bridge, and what the bridge accepts
//!   ([`BridgeRecord`]).
//!
//! Nothing here widens what the Deck may do: the bridge replays only input
//! the authenticated session owner's Deck sent, only while the session is
//! unlocked and showing a secure prompt, and the prompt itself still asks
//! for consent or an administrator's credentials, as it does at the desk.

/// Which desktop receives input in the session, as the bridge reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputDesktop {
    /// The user's own desktop.
    Default,
    /// A desktop only the system may open: the secure desktop of a consent
    /// or credential prompt, or the sign-in and lock screens.
    Secure,
    /// Not known (not read yet, or the read failed).
    Unknown,
    /// The secure desktop showing Windows' own sign-in UI and nothing else
    /// before the session has reached its own desktop: the welcome screen
    /// of a sign-in that is completing. Not a prompt (#502).
    SignInScreen,
    /// The secure desktop showing Windows' own sign-in UI and nothing else
    /// after the session has reached its own desktop: the security options
    /// (Ctrl+Alt+Del: Lock, Switch user, Sign out, Task Manager, Cancel).
    /// Served and answered as a prompt, but not named as one (#502).
    WindowsSecurity,
}

/// What runs on the secure desktop in the session, as the bridge reads the
/// session's processes ([`secure_desktop_ui`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SecureDesktopProcesses {
    /// The consent UI of a User Account Control prompt (`consent.exe`).
    pub consent_ui: bool,
    /// Windows' sign-in UI (`LogonUI.exe`): the sign-in, welcome, lock and
    /// security-options screens.
    pub sign_in_ui: bool,
}

impl SecureDesktopProcesses {
    /// Counts one process [`secure_desktop_ui`] identified.
    pub fn note(&mut self, ui: SecureDesktopUi) {
        match ui {
            SecureDesktopUi::Consent => self.consent_ui = true,
            SecureDesktopUi::SignIn => self.sign_in_ui = true,
        }
    }

    /// Whether these processes put a secure desktop in front of a session
    /// that is unlocked and has reached its own desktop, for a reader that
    /// cannot open the session's input desktop (the Windows service, as a
    /// Deck leaves; #529): the consent UI is a prompt, and the sign-in UI of
    /// such a session is its security options.
    #[must_use]
    pub const fn secure_desktop_up(self) -> bool {
        self.consent_ui || self.sign_in_ui
    }
}

/// A process of Windows' own secure-desktop UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecureDesktopUi {
    /// `consent.exe`, the User Account Control prompt.
    Consent,
    /// `LogonUI.exe`, the sign-in, lock and security-options screens.
    SignIn,
}

/// The `LocalSystem` account's SID.
pub const LOCAL_SYSTEM_SID: &str = "S-1-5-18";

/// Which of Windows' secure-desktop UIs a process is, from its full image
/// path, its token user's SID and the system directory
/// (`GetSystemDirectoryW`): `consent.exe` or `LogonUI.exe` in that
/// directory (compared case-insensitively), run as `LocalSystem`. Anything
/// else is neither, also a process of the user that takes either name, and
/// a caller counts a process it cannot read as neither.
#[must_use]
pub fn secure_desktop_ui(
    image_path: &str,
    user_sid: &str,
    system_directory: &str,
) -> Option<SecureDesktopUi> {
    if user_sid != LOCAL_SYSTEM_SID {
        return None;
    }
    let directory = system_directory.trim_end_matches('\\');
    if directory.is_empty() {
        return None;
    }
    [
        ("consent.exe", SecureDesktopUi::Consent),
        ("LogonUI.exe", SecureDesktopUi::SignIn),
    ]
    .into_iter()
    .find(|(name, _)| {
        image_path.len() == directory.len() + 1 + name.len()
            && image_path.eq_ignore_ascii_case(&format!("{directory}\\{name}"))
    })
    .map(|(_, ui)| ui)
}

impl InputDesktop {
    /// Classifies a desktop by its name. Windows names the user's desktop
    /// `Default`; any other named desktop is one the user's processes cannot
    /// open.
    #[must_use]
    pub fn from_name(name: &str) -> Self {
        let name = name.trim();
        if name.is_empty() {
            Self::Unknown
        } else if name.eq_ignore_ascii_case("Default") {
            Self::Default
        } else {
            Self::Secure
        }
    }

    /// The secure desktop, told apart by what runs on it and by whether the
    /// session has reached its own desktop since the bridge started
    /// (`reached_desktop`). Wherever the consent UI runs it is a prompt,
    /// the Deck's to answer, even while the sign-in UI has not exited yet.
    /// Where only the sign-in UI runs it is the sign-in of a session that
    /// has not reached its desktop yet ([`Self::SignInScreen`]), or, once it
    /// has, the security options ([`Self::WindowsSecurity`]). With neither
    /// found it stays a prompt, as before the processes were read (#449).
    #[must_use]
    pub const fn secure(processes: SecureDesktopProcesses, reached_desktop: bool) -> Self {
        if !processes.sign_in_ui || processes.consent_ui {
            Self::Secure
        } else if reached_desktop {
            Self::WindowsSecurity
        } else {
            Self::SignInScreen
        }
    }

    /// Whether this is a desktop only the system may open.
    #[must_use]
    pub const fn is_secure(self) -> bool {
        matches!(
            self,
            Self::Secure | Self::SignInScreen | Self::WindowsSecurity
        )
    }

    const fn code(self) -> u32 {
        match self {
            Self::Unknown => 0,
            Self::Default => 1,
            Self::Secure => 2,
            Self::SignInScreen => 3,
            Self::WindowsSecurity => 4,
        }
    }

    const fn from_code(code: u32) -> Option<Self> {
        match code {
            0 => Some(Self::Unknown),
            1 => Some(Self::Default),
            2 => Some(Self::Secure),
            3 => Some(Self::SignInScreen),
            4 => Some(Self::WindowsSecurity),
            _ => None,
        }
    }
}

/// Where the session is, for capture, input and desk privacy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptPhase {
    /// The user's desktop has the input: everything works as usual.
    Desktop,
    /// An unlocked session shows a secure prompt: the bridge serves it.
    SecurePrompt,
    /// The session is locked. The lock screen is not served through the
    /// bridge: a locked session ends or holds the attachment (ADR 0025).
    Locked,
    /// Nothing is known: the agent and capture behave as without a bridge.
    Unknown,
    /// A session that has not reached its own desktop yet shows Windows'
    /// sign-in UI: the welcome screen of a sign-in that is completing, not a
    /// prompt (#502). Nothing is copied or replayed and the Deck is told of
    /// no prompt; the desk's input is proved and held as for a prompt.
    SignIn,
    /// An unlocked session shows Windows' security options (Ctrl+Alt+Del).
    /// Served and answered from the Deck as a prompt is, with the same desk
    /// privacy, but the Deck is not told Windows asks for permission (#502).
    WindowsSecurity,
}

impl PromptPhase {
    /// Whether the bridge serves the secure desktop to the Deck in this
    /// phase: copies it, and replays the Deck's input on it.
    #[must_use]
    pub const fn serves_secure_desktop(self) -> bool {
        matches!(self, Self::SecurePrompt | Self::WindowsSecurity)
    }

    /// Whether a secure desktop has the input of the unlocked session: the
    /// bridge holds the desk's input there when desk privacy asks.
    #[must_use]
    pub const fn secure_desktop_has_input(self) -> bool {
        matches!(
            self,
            Self::SecurePrompt | Self::WindowsSecurity | Self::SignIn
        )
    }
}

/// The phase for what the bridge read.
#[must_use]
pub const fn prompt_phase(desktop: InputDesktop, session_locked: bool) -> PromptPhase {
    if session_locked {
        return PromptPhase::Locked;
    }
    match desktop {
        InputDesktop::Default => PromptPhase::Desktop,
        InputDesktop::Secure => PromptPhase::SecurePrompt,
        InputDesktop::SignInScreen => PromptPhase::SignIn,
        InputDesktop::WindowsSecurity => PromptPhase::WindowsSecurity,
        InputDesktop::Unknown => PromptPhase::Unknown,
    }
}

/// What the capture engine encodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureSource {
    /// Its own capture of the user's desktop.
    Desktop,
    /// The bridge's frames of the secure prompt.
    SecureFeed,
    /// The last picture, re-sent at the keepalive pace: the stream stays up
    /// and comes back on its own when the prompt closes. Used when the
    /// prompt cannot be shown (no frame yet, or one that does not cover this
    /// output).
    HoldLastFrame,
}

/// What capture does in `phase`; `feed_covers_output` says whether the
/// bridge has a frame that covers this engine's output.
#[must_use]
pub const fn capture_source(phase: PromptPhase, feed_covers_output: bool) -> CaptureSource {
    match phase {
        PromptPhase::Desktop | PromptPhase::Unknown => CaptureSource::Desktop,
        PromptPhase::SecurePrompt | PromptPhase::WindowsSecurity if feed_covers_output => {
            CaptureSource::SecureFeed
        }
        PromptPhase::SecurePrompt
        | PromptPhase::WindowsSecurity
        | PromptPhase::SignIn
        | PromptPhase::Locked => CaptureSource::HoldLastFrame,
    }
}

/// Where the Deck's input goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputRoute {
    /// Injected by the session agent, on the user's desktop.
    Desktop,
    /// Replayed by the bridge on the secure desktop.
    SecureBridge,
    /// Nowhere: no injection can reach the desktop that has the input.
    Drop,
}

/// Where input the agent could not inject goes in `phase`.
#[must_use]
pub const fn input_route(phase: PromptPhase, bridge_connected: bool) -> InputRoute {
    match phase {
        PromptPhase::Desktop | PromptPhase::Unknown => InputRoute::Desktop,
        PromptPhase::SecurePrompt | PromptPhase::WindowsSecurity if bridge_connected => {
            InputRoute::SecureBridge
        }
        PromptPhase::SecurePrompt
        | PromptPhase::WindowsSecurity
        | PromptPhase::SignIn
        | PromptPhase::Locked => InputRoute::Drop,
    }
}

/// How the desk's blocked input is proved while desk privacy blocks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeskInputCheck {
    /// The agent's own hook canary on the user's desktop.
    AgentCanary,
    /// The bridge's hooks on the secure desktop: the agent's hooks and
    /// canary live on the user's desktop, which has no input now.
    Bridge,
    /// Wait: the prompt just appeared and the bridge is still placing its
    /// hooks.
    Settling,
}

/// How long the bridge may take to place its hooks on a secure desktop that
/// just appeared before the desk's input counts as unblocked.
pub const BRIDGE_HOOK_SETTLE_MS: u64 = 3_000;

/// How the desk's input is proved in `phase`. `prompt_age_ms` is how long
/// the agent has seen this secure desktop: a prompt, the security options or
/// a sign-in screen each take the input from the agent's hooks, so the
/// bridge holds the desk on all of them.
#[must_use]
pub const fn desk_input_check(phase: PromptPhase, prompt_age_ms: u64) -> DeskInputCheck {
    match phase {
        PromptPhase::SecurePrompt | PromptPhase::WindowsSecurity | PromptPhase::SignIn
            if prompt_age_ms < BRIDGE_HOOK_SETTLE_MS =>
        {
            DeskInputCheck::Settling
        }
        PromptPhase::SecurePrompt | PromptPhase::WindowsSecurity | PromptPhase::SignIn => {
            DeskInputCheck::Bridge
        }
        PromptPhase::Desktop | PromptPhase::Unknown | PromptPhase::Locked => {
            DeskInputCheck::AgentCanary
        }
    }
}

// --- Names ----------------------------------------------------------------------

/// The environment variable that names, to the capture engine, the agent
/// whose bridge feed it reads.
pub const AGENT_PID_ENV: &str = "ARCEN_SECURE_DESKTOP_AGENT";

/// The bridge's frame feed for the agent `agent_pid`: a section in the
/// session's own namespace.
#[must_use]
pub fn feed_object_name(agent_pid: u32) -> String {
    format!("Local\\ArcenSecureDesktop-{agent_pid}")
}

/// The pipe the agent `agent_pid` sends the bridge its input on.
#[must_use]
pub fn pipe_object_name(agent_pid: u32) -> String {
    format!("\\\\.\\pipe\\arcen-secure-desktop-{agent_pid}")
}

// --- What the Deck is told, and the input nothing takes -----------------------------

/// A condition at the host the Deck names while it lasts (the
/// `health_stats` `host_notice` token).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostNotice {
    /// A secure prompt has the input and the bridge serves it: the Deck
    /// shows it and can answer it.
    SecurePrompt,
    /// A secure prompt has the input and nothing serves it (no bridge, or
    /// one that ended): the Deck keeps its last picture, its input reaches
    /// nothing, and the prompt is answered only at the host.
    SecurePromptUnserved,
    /// The session is served without sound because the host is asking for
    /// permission to record it (macOS System Audio Recording), and the
    /// prompt is on the desktop the Deck shows: the person at the Deck can
    /// answer it there, and the next connection has sound.
    AudioPermissionPrompt,
    /// The Deck's display is not the desktop's main one: the host kept a
    /// display of its own as it (macOS, a private desk, or a desk that could
    /// not be arranged), so windows may open there (ED-0020).
    HostDisplayMain,
}

/// How long [`HostNotice::HostDisplayMain`] is told before a permission
/// prompt that lasts with it.
const HOST_MAIN_FIRST: std::time::Duration = std::time::Duration::from_secs(10);

impl HostNotice {
    /// The one notice to send `elapsed` into a macOS session in which the
    /// permission `prompt` and the host's own main display (`host_main`) may
    /// both hold. The wire carries one; a Deck shows each change once.
    #[must_use]
    pub fn for_session(
        elapsed: std::time::Duration,
        prompt: bool,
        host_main: bool,
    ) -> Option<Self> {
        if host_main && (!prompt || elapsed < HOST_MAIN_FIRST) {
            return Some(Self::HostDisplayMain);
        }
        prompt.then_some(Self::AudioPermissionPrompt)
    }

    /// The wire token.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::SecurePrompt => "secure_prompt",
            Self::SecurePromptUnserved => "secure_prompt_unserved",
            Self::AudioPermissionPrompt => "audio_permission_prompt",
            Self::HostDisplayMain => "host_display_main",
        }
    }

    /// The notice for a token, `None` for one this build does not know.
    #[must_use]
    pub fn from_token(token: &str) -> Option<Self> {
        match token {
            "secure_prompt" => Some(Self::SecurePrompt),
            "secure_prompt_unserved" => Some(Self::SecurePromptUnserved),
            "audio_permission_prompt" => Some(Self::AudioPermissionPrompt),
            "host_display_main" => Some(Self::HostDisplayMain),
            _ => None,
        }
    }

    /// What a Deck shows while it lasts.
    #[must_use]
    pub const fn deck_note(self) -> &'static str {
        match self {
            Self::SecurePrompt => "Windows is showing a secure prompt at the host; answer it here",
            Self::SecurePromptUnserved => {
                "Windows is showing a secure prompt at the host that cannot be shown here; \
                 it can only be answered at the host, and the picture returns when it closes"
            }
            Self::HostDisplayMain => {
                "The host kept its own display as the main one, so windows and menus may open \
                 where you cannot see them"
            }
            Self::AudioPermissionPrompt => {
                "No sound from the host yet: it is asking for permission to record its sound. \
                 Allow it in the prompt on this screen, then reconnect for sound"
            }
        }
    }
}

/// The notice for the session now: `phase` as the agent reads the bridge,
/// `secure_desktop_has_input` whether the user's desktop has lost the input
/// to a desktop the agent cannot open. A locked session names nothing: it
/// ends or holds the attachment (ADR 0025 §4). Nor do Windows' own sign-in
/// UI screens: the welcome screen of a sign-in asks the Deck nothing, and
/// the security options are shown and answered as they are, not as a
/// request for permission (#502).
#[must_use]
pub const fn host_notice(phase: PromptPhase, secure_desktop_has_input: bool) -> Option<HostNotice> {
    match phase {
        PromptPhase::SecurePrompt => Some(HostNotice::SecurePrompt),
        PromptPhase::Unknown if secure_desktop_has_input => Some(HostNotice::SecurePromptUnserved),
        PromptPhase::Desktop
        | PromptPhase::Locked
        | PromptPhase::SignIn
        | PromptPhase::WindowsSecurity
        | PromptPhase::Unknown => None,
    }
}

/// Input events the agent could not deliver while a desktop it cannot open
/// had the input, counted per episode: one line when an episode begins and
/// one summary when input is taken again, not one warning per event (a real
/// prompt left 2,260 of them).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RefusedInputTally {
    /// Events dropped in the episode under way, if one is.
    dropped: Option<u64>,
}

/// What a [`RefusedInputTally`] has to say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TallyNote {
    /// The first refused events of an episode.
    Began,
    /// Input is taken again; `dropped` events went nowhere meanwhile.
    Ended {
        /// Events dropped in the episode.
        dropped: u64,
    },
}

impl RefusedInputTally {
    /// No episode under way.
    #[must_use]
    pub const fn new() -> Self {
        Self { dropped: None }
    }

    /// `events` went nowhere.
    pub fn refused(&mut self, events: u64) -> Option<TallyNote> {
        if let Some(dropped) = self.dropped.as_mut() {
            *dropped = dropped.saturating_add(events);
            None
        } else {
            self.dropped = Some(events);
            Some(TallyNote::Began)
        }
    }

    /// Input was taken again.
    pub fn delivered(&mut self) -> Option<TallyNote> {
        self.dropped
            .take()
            .map(|dropped| TallyNote::Ended { dropped })
    }
}

// --- The frame feed -------------------------------------------------------------

/// Bytes reserved for the header at the start of the feed. Pixels follow.
pub const FEED_HEADER_BYTES: usize = 256;
/// `ASDF`, little-endian: Arcen secure-desktop feed.
pub const FEED_MAGIC: u32 = 0x4644_5341;
/// The feed layout version.
pub const FEED_VERSION: u32 = 1;
/// The largest frame side the feed carries: the widest Windows desktop a
/// layout may span (`arcen_outputs::windows_topology`).
pub const FEED_MAX_SIDE: u32 = 32_767;
/// Bytes per pixel: 8-bit BGRA, alpha opaque.
pub const FEED_BYTES_PER_PIXEL: u32 = 4;
/// Pixel bytes the feed reserves: the rectangle around any arrangement of
/// four 5120x2880 displays. Memory is committed only for a frame written.
pub const FEED_CAPACITY: u64 = 1 << 30;

/// One frame of the secure desktop: the whole virtual screen, in desktop
/// coordinates, as top-down BGRA rows of `stride` bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeedFrame {
    /// Left edge of the virtual screen.
    pub left: i32,
    /// Top edge of the virtual screen.
    pub top: i32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Bytes from one row to the next.
    pub stride: u32,
    /// Increases with every frame written.
    pub counter: u64,
}

/// What the bridge publishes at the start of the feed.
///
/// Written under a sequence lock at [`FEED_SEQUENCE_OFFSET`]: the bridge
/// stores an odd sequence before it writes anything else ([`seqlock_begin`])
/// and the next even one after ([`seqlock_end`]); a reader keeps what it
/// copied only when the same even sequence was read before and after the
/// copy ([`seqlock_read`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeedHeader {
    /// The sequence lock.
    pub sequence: u64,
    /// The input desktop.
    pub desktop: InputDesktop,
    /// Whether the session is locked.
    pub session_locked: bool,
    /// Whether the bridge's hooks hold the desk's input on the secure
    /// desktop.
    pub desk_input_blocked: bool,
    /// Increases each time a secure prompt appears.
    pub prompt_episode: u64,
    /// The bridge's clock, in milliseconds: it moves while the bridge lives.
    pub heartbeat_ms: u64,
    /// Pixel bytes after the header.
    pub capacity: u64,
    /// The latest frame of the current prompt, if one was taken.
    pub frame: Option<FeedFrame>,
}

/// Why a feed header was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedError {
    /// Fewer bytes than a header.
    Short,
    /// Not a feed, or another version.
    Foreign,
    /// A field out of range.
    Invalid,
}

impl FeedHeader {
    /// The phase this header describes.
    #[must_use]
    pub const fn phase(&self) -> PromptPhase {
        prompt_phase(self.desktop, self.session_locked)
    }

    /// Writes every field but the sequence into the first
    /// [`FEED_HEADER_BYTES`] of `out`, leaving the sequence word
    /// ([`FEED_SEQUENCE_OFFSET`]) untouched: the writer stores that word
    /// itself, atomically, under the sequence lock. Every other byte is
    /// written, so nothing is cleared first.
    ///
    /// # Panics
    ///
    /// When `out` is shorter than a header.
    pub fn encode_body_into(&self, out: &mut [u8]) {
        let out = &mut out[..FEED_HEADER_BYTES];
        put_u32(out, 0, FEED_MAGIC);
        put_u32(out, 4, FEED_VERSION);
        put_u32(out, 16, self.desktop.code());
        put_u32(out, 20, u32::from(self.session_locked));
        put_u32(out, 24, u32::from(self.desk_input_blocked));
        put_u32(out, 28, 0);
        put_u64(out, 32, self.prompt_episode);
        put_u64(out, 40, self.heartbeat_ms);
        put_u64(out, 48, self.capacity);
        let frame = self.frame.unwrap_or(FeedFrame {
            left: 0,
            top: 0,
            width: 0,
            height: 0,
            stride: 0,
            counter: 0,
        });
        put_u32(out, 56, u32::from(self.frame.is_some()));
        put_i32(out, 60, frame.left);
        put_i32(out, 64, frame.top);
        put_u32(out, 68, frame.width);
        put_u32(out, 72, frame.height);
        put_u32(out, 76, frame.stride);
        put_u64(out, 80, frame.counter);
        out[FEED_BODY_END..].fill(0);
    }

    /// Writes the whole header, sequence included: for a feed nobody reads
    /// yet, and for tests.
    ///
    /// # Panics
    ///
    /// When `out` is shorter than a header.
    pub fn encode_into(&self, out: &mut [u8]) {
        self.encode_body_into(out);
        put_u64(out, FEED_SEQUENCE_OFFSET, self.sequence);
    }

    /// Reads a header, refusing one whose frame would not fit the feed.
    ///
    /// # Errors
    ///
    /// [`FeedError`] when the bytes are not a valid header.
    pub fn decode(bytes: &[u8]) -> Result<Self, FeedError> {
        let bytes = bytes.get(..FEED_HEADER_BYTES).ok_or(FeedError::Short)?;
        if get_u32(bytes, 0) != FEED_MAGIC || get_u32(bytes, 4) != FEED_VERSION {
            return Err(FeedError::Foreign);
        }
        let desktop = InputDesktop::from_code(get_u32(bytes, 16)).ok_or(FeedError::Invalid)?;
        let flag = |offset| match get_u32(bytes, offset) {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(FeedError::Invalid),
        };
        let capacity = get_u64(bytes, 48);
        let frame = if flag(56)? {
            let frame = FeedFrame {
                left: get_i32(bytes, 60),
                top: get_i32(bytes, 64),
                width: get_u32(bytes, 68),
                height: get_u32(bytes, 72),
                stride: get_u32(bytes, 76),
                counter: get_u64(bytes, 80),
            };
            if !frame_fits(&frame, capacity) {
                return Err(FeedError::Invalid);
            }
            Some(frame)
        } else {
            None
        };
        Ok(Self {
            sequence: get_u64(bytes, 8),
            desktop,
            session_locked: flag(20)?,
            desk_input_blocked: flag(24)?,
            prompt_episode: get_u64(bytes, 32),
            heartbeat_ms: get_u64(bytes, 40),
            capacity,
            frame,
        })
    }
}

/// Whether a frame of this geometry fits `capacity` pixel bytes.
#[must_use]
pub fn frame_fits(frame: &FeedFrame, capacity: u64) -> bool {
    frame.width > 0
        && frame.height > 0
        && frame.width <= FEED_MAX_SIDE
        && frame.height <= FEED_MAX_SIDE
        && u64::from(frame.stride) >= u64::from(frame.width) * u64::from(FEED_BYTES_PER_PIXEL)
        && u64::from(frame.stride) * u64::from(frame.height) <= capacity
}

/// The pixel bytes a virtual screen of `width` by `height` needs.
#[must_use]
pub const fn frame_bytes(width: u32, height: u32) -> u64 {
    width as u64 * height as u64 * FEED_BYTES_PER_PIXEL as u64
}

/// Byte offset of the feed's sequence word: eight bytes, eight-byte aligned
/// in a page-aligned mapping, so both sides access it as one atomic word.
pub const FEED_SEQUENCE_OFFSET: usize = 8;
/// The bytes after the last header field, zero.
const FEED_BODY_END: usize = 88;

/// The odd sequence the writer stores, before anything else, to open a
/// write after `sequence`.
#[must_use]
pub const fn seqlock_begin(sequence: u64) -> u64 {
    sequence.wrapping_add(1) | 1
}

/// The even sequence the writer stores, last, to close the write it opened
/// with `odd`.
#[must_use]
pub const fn seqlock_end(odd: u64) -> u64 {
    odd.wrapping_add(1) & !1
}

/// The reader's half of the sequence lock.
///
/// `load_sequence` loads the sequence word with Acquire ordering, so the
/// copy cannot be read before it; `copy` copies what the lock protects. A
/// copy is kept only when the sequence was the same even number before it
/// and, after an Acquire fence that keeps the copy before the second load,
/// after it: no write began or ended in between. A writer mid-write (odd)
/// or a write during the copy is retried, up to `attempts` times. Returns
/// the sequence read and the copy, or `None` (no consistent copy, or `copy`
/// refused what it read).
pub fn seqlock_read<T>(
    mut load_sequence: impl FnMut() -> u64,
    mut copy: impl FnMut() -> Option<T>,
    attempts: usize,
) -> Option<(u64, T)> {
    for _ in 0..attempts {
        let before = load_sequence();
        if before % 2 == 1 {
            std::hint::spin_loop();
            continue;
        }
        let value = copy();
        std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
        if load_sequence() == before {
            return value.map(|value| (before, value));
        }
    }
    None
}

/// Reads a header under the sequence lock: `copy_header` copies the
/// header's bytes from the live feed.
#[must_use]
pub fn read_header(
    load_sequence: impl FnMut() -> u64,
    mut copy_header: impl FnMut() -> [u8; FEED_HEADER_BYTES],
) -> Option<FeedHeader> {
    seqlock_read(load_sequence, || FeedHeader::decode(&copy_header()).ok(), 8)
        .map(|(sequence, header)| FeedHeader { sequence, ..header })
}

/// How long the bridge's heartbeat may stand still before its feed counts
/// as dead: a bridge that ended (crashed, killed) must not leave capture on
/// a frozen prompt or desk privacy trusting hooks that are gone. The bridge
/// moves it ten times a second.
pub const FEED_STALE_MS: u64 = 1_000;

/// Whether the bridge behind a feed is alive, from its heartbeat as one
/// reader sees it over time, from the moment the reader opened the feed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeartbeatWatch {
    /// The reader's clock when it opened the feed: a feed that never gives
    /// a header (a sequence a killed writer left odd, another layout
    /// version) is stale [`FEED_STALE_MS`] after it.
    opened_ms: u64,
    /// The heartbeat last seen and the reader's clock when it changed.
    last: Option<(u64, u64)>,
    /// Whether the heartbeat has moved since this watch began: a feed just
    /// opened proves nothing until it does.
    moved: bool,
}

/// What a reader does with a feed now ([`HeartbeatWatch::verdict`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedVerdict {
    /// Act on this header: its bridge is alive.
    Live(FeedHeader),
    /// Keep the feed open and act as without one, for now: it was opened
    /// less than [`FEED_STALE_MS`] ago, or its heartbeat moved that
    /// recently, but it has not proved a live bridge yet.
    Waiting,
    /// Let the feed go and look for it again later: nothing moved in it for
    /// [`FEED_STALE_MS`]. `was_live` says whether it ever spoke for a live
    /// bridge (a bridge that ended), or never did (a dead feed found again,
    /// one that never decodes).
    Drop {
        /// The feed once spoke for a live bridge.
        was_live: bool,
    },
}

impl HeartbeatWatch {
    /// A watch over a feed the reader opened at `now_ms` (its own monotonic
    /// clock).
    #[must_use]
    pub const fn opened_at(now_ms: u64) -> Self {
        Self {
            opened_ms: now_ms,
            last: None,
            moved: false,
        }
    }

    /// Records `heartbeat_ms` read at `now_ms` and says whether the bridge
    /// is alive: its heartbeat moved since the watch began, and less than
    /// [`FEED_STALE_MS`] ago.
    pub fn observe(&mut self, heartbeat_ms: u64, now_ms: u64) -> bool {
        match self.last {
            Some((seen, _)) if seen == heartbeat_ms => {}
            Some(_) => {
                self.last = Some((heartbeat_ms, now_ms));
                self.moved = true;
            }
            None => self.last = Some((heartbeat_ms, now_ms)),
        }
        self.moved
            && self
                .last
                .is_some_and(|(_, changed)| now_ms.saturating_sub(changed) < FEED_STALE_MS)
    }

    /// Whether the heartbeat has moved since the watch began: whether the
    /// feed ever spoke for a live bridge.
    #[must_use]
    pub const fn moved(&self) -> bool {
        self.moved
    }

    /// Whether the feed has gone stale: nothing moved in it for
    /// [`FEED_STALE_MS`], counted from the heartbeat's last change, or from
    /// the opening while no header has been read at all. A reader lets a
    /// stale feed go, so the section of a bridge that ended is not kept
    /// alive by its readers and a restarted bridge can create it again.
    #[must_use]
    pub const fn stale(&self, now_ms: u64) -> bool {
        let since = match self.last {
            Some((_, changed)) => changed,
            None => self.opened_ms,
        };
        now_ms.saturating_sub(since) >= FEED_STALE_MS
    }

    /// What to do with the feed given the header read now (`None`: none
    /// decoded, a torn or foreign one included), at `now_ms`.
    pub fn verdict(&mut self, header: Option<FeedHeader>, now_ms: u64) -> FeedVerdict {
        let alive = header.is_some_and(|header| self.observe(header.heartbeat_ms, now_ms));
        if self.stale(now_ms) {
            return FeedVerdict::Drop {
                was_live: self.moved,
            };
        }
        match header {
            Some(header) if alive => FeedVerdict::Live(header),
            _ => FeedVerdict::Waiting,
        }
    }
}

/// A failed desk canary that met a secure prompt the agent had not read
/// yet (the canary ran inside the bridge watch's 100 ms) is excused once:
/// the next check reads the prompt and proves the bridge's hold. A second
/// failure in a row, with no prompt seen and no canary passed in between,
/// is judged as it is, so the excuse cannot outlast a desktop that keeps
/// refusing the agent while the bridge reads the user's desktop.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CanaryGrace {
    /// The excuse was used and nothing has renewed it since.
    used: bool,
}

impl CanaryGrace {
    /// The excuse is available.
    #[must_use]
    pub const fn new() -> Self {
        Self { used: false }
    }

    /// A canary failed; `met_new_prompt` says whether it met a prompt the
    /// agent had not read. Returns whether this failure is excused.
    pub fn failed(&mut self, met_new_prompt: bool) -> bool {
        if met_new_prompt && !self.used {
            self.used = true;
            true
        } else {
            false
        }
    }

    /// A canary passed, or a prompt was seen: the excuse is available again.
    pub fn renew(&mut self) {
        self.used = false;
    }
}

/// The phase a reader acts on: the header's while its bridge is alive,
/// [`PromptPhase::Unknown`] otherwise (capture its own desktop, prove the
/// desk with the agent's own canary).
#[must_use]
pub const fn live_phase(header: &FeedHeader, bridge_alive: bool) -> PromptPhase {
    if bridge_alive {
        header.phase()
    } else {
        PromptPhase::Unknown
    }
}

/// One output of the desktop, in desktop coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputRect {
    /// Left edge.
    pub left: i32,
    /// Top edge.
    pub top: i32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

/// Where one output's pixels lie in a feed frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CropPlan {
    /// Byte offset of the output's first pixel from the start of the pixels.
    pub offset: usize,
    /// Bytes of one output row.
    pub row_bytes: usize,
    /// Rows to copy.
    pub rows: usize,
    /// Bytes from one frame row to the next.
    pub stride: usize,
}

/// The rows of `frame` that show `output`, or `None` when the frame does not
/// cover the whole output (the desktop changed shape, or this output is not
/// part of the secure desktop).
#[must_use]
pub fn crop_plan(frame: &FeedFrame, output: OutputRect) -> Option<CropPlan> {
    let x = i64::from(output.left) - i64::from(frame.left);
    let y = i64::from(output.top) - i64::from(frame.top);
    if output.width == 0
        || output.height == 0
        || x < 0
        || y < 0
        || x + i64::from(output.width) > i64::from(frame.width)
        || y + i64::from(output.height) > i64::from(frame.height)
    {
        return None;
    }
    let bpp = i64::from(FEED_BYTES_PER_PIXEL);
    Some(CropPlan {
        offset: usize::try_from(y * i64::from(frame.stride) + x * bpp).ok()?,
        row_bytes: usize::try_from(i64::from(output.width) * bpp).ok()?,
        rows: usize::try_from(output.height).ok()?,
        stride: usize::try_from(frame.stride).ok()?,
    })
}

// --- Agent to bridge ------------------------------------------------------------

/// Bytes of one [`BridgeRecord`] on the wire.
pub const BRIDGE_RECORD_BYTES: usize = 24;

/// Pointer flags the bridge replays: move, the five buttons, both wheels,
/// absolute and virtual-desktop coordinates, and uncoalesced moves
/// (Windows `MOUSEEVENTF_*`).
pub const MOUSE_FLAGS_ALLOWED: u32 = 0x0001 // MOVE
    | 0x0002 | 0x0004 // LEFT
    | 0x0008 | 0x0010 // RIGHT
    | 0x0020 | 0x0040 // MIDDLE
    | 0x0080 | 0x0100 // X buttons
    | 0x0800 // WHEEL
    | 0x1000 // HWHEEL
    | 0x2000 // MOVE_NOCOALESCE
    | 0x4000 // VIRTUALDESK
    | 0x8000; // ABSOLUTE
const MOUSE_X_BUTTONS: u32 = 0x0080 | 0x0100;
const MOUSE_WHEELS: u32 = 0x0800 | 0x1000;
/// Key flags the bridge replays: extended, key up, Unicode and scan code
/// (Windows `KEYEVENTF_*`).
pub const KEY_FLAGS_ALLOWED: u32 = 0x0001 | 0x0002 | 0x0004 | 0x0008;
/// The largest wheel step the bridge replays in one record.
pub const WHEEL_DELTA_LIMIT: i32 = 120 * 64;

/// What the session agent sends the bridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeRecord {
    /// First on every connection: whether desk privacy holds the desk's
    /// input, so the bridge holds it on the secure desktop too.
    Hello {
        /// Hold the desk's keyboard and mouse on the secure desktop.
        block_desk_input: bool,
    },
    /// One pointer event, as the agent would have injected it.
    Mouse {
        /// Horizontal position or motion.
        dx: i32,
        /// Vertical position or motion.
        dy: i32,
        /// Wheel delta or X button.
        data: i32,
        /// `MOUSEEVENTF_*` flags.
        flags: u32,
    },
    /// One key event, as the agent would have injected it.
    Key {
        /// Virtual-key code.
        vk: u16,
        /// Scan code or UTF-16 unit.
        scan: u16,
        /// `KEYEVENTF_*` flags.
        flags: u32,
    },
}

/// Why the bridge refused a record. A refused record ends the connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordError {
    /// An unknown record kind.
    UnknownKind,
    /// Flags or values the bridge does not replay.
    Refused,
}

impl BridgeRecord {
    /// The record's wire form.
    #[must_use]
    pub fn encode(&self) -> [u8; BRIDGE_RECORD_BYTES] {
        let mut out = [0_u8; BRIDGE_RECORD_BYTES];
        match *self {
            Self::Hello { block_desk_input } => {
                put_u32(&mut out, 0, 1);
                put_u32(&mut out, 4, u32::from(block_desk_input));
            }
            Self::Mouse {
                dx,
                dy,
                data,
                flags,
            } => {
                put_u32(&mut out, 0, 2);
                put_i32(&mut out, 4, dx);
                put_i32(&mut out, 8, dy);
                put_i32(&mut out, 12, data);
                put_u32(&mut out, 16, flags);
            }
            Self::Key { vk, scan, flags } => {
                put_u32(&mut out, 0, 3);
                put_u32(&mut out, 4, u32::from(vk));
                put_u32(&mut out, 8, u32::from(scan));
                put_u32(&mut out, 16, flags);
            }
        }
        out
    }

    /// Reads and validates one record.
    ///
    /// # Errors
    ///
    /// [`RecordError`] for a record the bridge must not replay.
    pub fn decode(bytes: &[u8; BRIDGE_RECORD_BYTES]) -> Result<Self, RecordError> {
        let word = |offset| get_u32(bytes, offset);
        let record = match word(0) {
            1 => Self::Hello {
                block_desk_input: match word(4) {
                    0 => false,
                    1 => true,
                    _ => return Err(RecordError::Refused),
                },
            },
            2 => Self::Mouse {
                dx: get_i32(bytes, 4),
                dy: get_i32(bytes, 8),
                data: get_i32(bytes, 12),
                flags: word(16),
            },
            3 => Self::Key {
                vk: u16::try_from(word(4)).map_err(|_| RecordError::Refused)?,
                scan: u16::try_from(word(8)).map_err(|_| RecordError::Refused)?,
                flags: word(16),
            },
            _ => return Err(RecordError::UnknownKind),
        };
        if record.replayable() {
            Ok(record)
        } else {
            Err(RecordError::Refused)
        }
    }

    fn replayable(&self) -> bool {
        match *self {
            Self::Hello { .. } => true,
            Self::Mouse { data, flags, .. } => {
                if flags & !MOUSE_FLAGS_ALLOWED != 0 {
                    return false;
                }
                let x_button = flags & MOUSE_X_BUTTONS != 0;
                let wheel = flags & MOUSE_WHEELS != 0;
                match (x_button, wheel) {
                    (true, true) => false,
                    (true, false) => data == 1 || data == 2,
                    (false, true) => (-WHEEL_DELTA_LIMIT..=WHEEL_DELTA_LIMIT).contains(&data),
                    (false, false) => data == 0,
                }
            }
            Self::Key { vk, flags, .. } => {
                const UNICODE: u32 = 0x0004;
                const SCANCODE: u32 = 0x0008;
                // A Unicode event names no virtual key; another event names
                // one, or a scan code.
                flags & !KEY_FLAGS_ALLOWED == 0
                    && if flags & UNICODE != 0 {
                        vk == 0 && flags & SCANCODE == 0
                    } else {
                        vk != 0 || flags & SCANCODE != 0
                    }
            }
        }
    }
}

fn put_u32(out: &mut [u8], offset: usize, value: u32) {
    out[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_i32(out: &mut [u8], offset: usize, value: i32) {
    out[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_u64(out: &mut [u8], offset: usize, value: u64) {
    out[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn get_u32(bytes: &[u8], offset: usize) -> u32 {
    let mut word = [0_u8; 4];
    word.copy_from_slice(&bytes[offset..offset + 4]);
    u32::from_le_bytes(word)
}

fn get_i32(bytes: &[u8], offset: usize) -> i32 {
    let mut word = [0_u8; 4];
    word.copy_from_slice(&bytes[offset..offset + 4]);
    i32::from_le_bytes(word)
}

fn get_u64(bytes: &[u8], offset: usize) -> u64 {
    let mut word = [0_u8; 8];
    word.copy_from_slice(&bytes[offset..offset + 8]);
    u64::from_le_bytes(word)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_feed_carries_any_arrangement_of_four_displays() {
        // A row and a grid of 4K, and portraits stacked between landscapes.
        for (width, height) in [(15_360, 2_160), (7_680, 4_320), (9_840, 7_680)] {
            let frame = FeedFrame {
                left: 0,
                top: 0,
                width,
                height,
                stride: width * FEED_BYTES_PER_PIXEL,
                counter: 1,
            };
            assert!(frame_fits(&frame, FEED_CAPACITY));
        }
    }

    #[test]
    fn either_secure_desktop_ui_in_a_signed_in_session_puts_a_secure_desktop_up() {
        let mut found = SecureDesktopProcesses::default();
        assert!(!found.secure_desktop_up());
        found.note(SecureDesktopUi::SignIn);
        assert!(found.secure_desktop_up());
        // A User Account Control prompt is a secure desktop like the
        // security options (#529).
        let mut found = SecureDesktopProcesses::default();
        found.note(SecureDesktopUi::Consent);
        assert!(found.secure_desktop_up());
    }

    #[test]
    fn a_secure_desktop_over_an_unlocked_session_is_a_prompt() {
        assert_eq!(InputDesktop::from_name("Default"), InputDesktop::Default);
        assert_eq!(InputDesktop::from_name("default"), InputDesktop::Default);
        assert_eq!(InputDesktop::from_name("Winlogon"), InputDesktop::Secure);
        assert_eq!(InputDesktop::from_name(""), InputDesktop::Unknown);
        assert_eq!(
            prompt_phase(InputDesktop::Secure, false),
            PromptPhase::SecurePrompt
        );
        // The lock screen is also a secure desktop, but a locked session is
        // not served through the bridge.
        assert_eq!(
            prompt_phase(InputDesktop::Secure, true),
            PromptPhase::Locked
        );
        assert_eq!(
            prompt_phase(InputDesktop::Default, true),
            PromptPhase::Locked
        );
        assert_eq!(
            prompt_phase(InputDesktop::Default, false),
            PromptPhase::Desktop
        );
        assert_eq!(
            prompt_phase(InputDesktop::Unknown, false),
            PromptPhase::Unknown
        );
    }

    #[test]
    fn capture_input_and_desk_proof_follow_the_phase() {
        assert_eq!(
            capture_source(PromptPhase::SecurePrompt, true),
            CaptureSource::SecureFeed
        );
        assert_eq!(
            capture_source(PromptPhase::SecurePrompt, false),
            CaptureSource::HoldLastFrame
        );
        assert_eq!(
            capture_source(PromptPhase::Locked, true),
            CaptureSource::HoldLastFrame
        );
        assert_eq!(
            capture_source(PromptPhase::Unknown, false),
            CaptureSource::Desktop
        );
        assert_eq!(
            input_route(PromptPhase::SecurePrompt, true),
            InputRoute::SecureBridge
        );
        assert_eq!(
            input_route(PromptPhase::SecurePrompt, false),
            InputRoute::Drop
        );
        assert_eq!(input_route(PromptPhase::Locked, true), InputRoute::Drop);
        assert_eq!(input_route(PromptPhase::Desktop, true), InputRoute::Desktop);
        assert_eq!(
            desk_input_check(PromptPhase::SecurePrompt, 0),
            DeskInputCheck::Settling
        );
        assert_eq!(
            desk_input_check(PromptPhase::SecurePrompt, BRIDGE_HOOK_SETTLE_MS),
            DeskInputCheck::Bridge
        );
        assert_eq!(
            desk_input_check(PromptPhase::Desktop, 0),
            DeskInputCheck::AgentCanary
        );
    }

    const LOGON_UI_ONLY: SecureDesktopProcesses = SecureDesktopProcesses {
        consent_ui: false,
        sign_in_ui: true,
    };

    #[test]
    fn a_first_sign_in_is_not_a_prompt() {
        // #502: a cold sign-in from the Deck (`cp_first_login`) leaves an
        // unlocked session on the Winlogon desktop while LogonUI shows the
        // welcome screen, before the session has reached its desktop; the
        // bridge copied it as a consent prompt.
        let sign_in = InputDesktop::secure(LOGON_UI_ONLY, false);
        assert_eq!(sign_in, InputDesktop::SignInScreen);
        assert!(sign_in.is_secure());
        assert_eq!(prompt_phase(sign_in, false), PromptPhase::SignIn);
        assert!(!PromptPhase::SignIn.serves_secure_desktop());
        assert!(PromptPhase::SignIn.secure_desktop_has_input());
        assert_eq!(
            capture_source(PromptPhase::SignIn, true),
            CaptureSource::HoldLastFrame
        );
        assert_eq!(input_route(PromptPhase::SignIn, true), InputRoute::Drop);
        assert_eq!(host_notice(PromptPhase::SignIn, true), None);
        // Desk privacy is proved and held as for a prompt.
        assert_eq!(
            desk_input_check(PromptPhase::SignIn, 0),
            DeskInputCheck::Settling
        );
        assert_eq!(
            desk_input_check(PromptPhase::SignIn, BRIDGE_HOOK_SETTLE_MS),
            DeskInputCheck::Bridge
        );
        let mut bytes = [0_u8; FEED_HEADER_BYTES];
        let header = FeedHeader {
            desktop: InputDesktop::SignInScreen,
            ..header(None)
        };
        header.encode_into(&mut bytes);
        let decoded = FeedHeader::decode(&bytes).expect("decodes");
        assert_eq!(decoded, header);
        assert_eq!(decoded.phase(), PromptPhase::SignIn);
    }

    #[test]
    fn ctrl_alt_del_in_an_unlocked_session_is_answered_from_the_deck() {
        // Security options (Lock, Switch user, Sign out, Task Manager,
        // Cancel) over a session that has reached its desktop: served and
        // answered as before #502, with the same desk privacy, but not
        // named as Windows asking for permission.
        let options = InputDesktop::secure(LOGON_UI_ONLY, true);
        assert_eq!(options, InputDesktop::WindowsSecurity);
        assert!(options.is_secure());
        let phase = prompt_phase(options, false);
        assert_eq!(phase, PromptPhase::WindowsSecurity);
        assert!(phase.serves_secure_desktop());
        assert_eq!(capture_source(phase, true), CaptureSource::SecureFeed);
        assert_eq!(capture_source(phase, false), CaptureSource::HoldLastFrame);
        assert_eq!(input_route(phase, true), InputRoute::SecureBridge);
        assert_eq!(input_route(phase, false), InputRoute::Drop);
        assert_eq!(desk_input_check(phase, 0), DeskInputCheck::Settling);
        assert_eq!(
            desk_input_check(phase, BRIDGE_HOOK_SETTLE_MS),
            DeskInputCheck::Bridge
        );
        assert_eq!(host_notice(phase, true), None);
        let mut bytes = [0_u8; FEED_HEADER_BYTES];
        let header = FeedHeader {
            desktop: InputDesktop::WindowsSecurity,
            ..header(None)
        };
        header.encode_into(&mut bytes);
        assert_eq!(
            FeedHeader::decode(&bytes).expect("decodes").phase(),
            PromptPhase::WindowsSecurity
        );

        // The consent UI makes it a prompt, also while LogonUI is still
        // exiting; with neither found it stays a prompt, as before (#449).
        for reached_desktop in [false, true] {
            for processes in [
                SecureDesktopProcesses {
                    consent_ui: true,
                    sign_in_ui: true,
                },
                SecureDesktopProcesses {
                    consent_ui: true,
                    sign_in_ui: false,
                },
                SecureDesktopProcesses::default(),
            ] {
                let desktop = InputDesktop::secure(processes, reached_desktop);
                assert_eq!(desktop, InputDesktop::Secure, "{processes:?}");
                let phase = prompt_phase(desktop, false);
                assert_eq!(phase, PromptPhase::SecurePrompt);
                assert!(phase.serves_secure_desktop());
                assert_eq!(host_notice(phase, true), Some(HostNotice::SecurePrompt));
            }
        }
    }

    #[test]
    fn a_locked_session_stays_locked_whatever_the_secure_desktop_shows() {
        for reached_desktop in [false, true] {
            for processes in [
                LOGON_UI_ONLY,
                SecureDesktopProcesses {
                    consent_ui: true,
                    sign_in_ui: true,
                },
                SecureDesktopProcesses::default(),
            ] {
                let desktop = InputDesktop::secure(processes, reached_desktop);
                let phase = prompt_phase(desktop, true);
                assert_eq!(phase, PromptPhase::Locked);
                assert!(!phase.serves_secure_desktop());
                assert_eq!(input_route(phase, true), InputRoute::Drop);
                assert_eq!(capture_source(phase, true), CaptureSource::HoldLastFrame);
                assert_eq!(host_notice(phase, true), None);
            }
        }
    }

    #[test]
    fn only_windows_own_secure_desktop_ui_running_as_local_system_counts() {
        let system = r"C:\Windows\system32";
        assert_eq!(
            secure_desktop_ui(r"C:\Windows\System32\consent.exe", LOCAL_SYSTEM_SID, system),
            Some(SecureDesktopUi::Consent)
        );
        assert_eq!(
            secure_desktop_ui(
                r"c:\windows\system32\LOGONUI.EXE",
                LOCAL_SYSTEM_SID,
                r"C:\Windows\System32\"
            ),
            Some(SecureDesktopUi::SignIn)
        );
        // A user's process that takes either name, from elsewhere or as
        // the user, and anything unread, counts as neither.
        for (image, sid, directory) in [
            (r"C:\Users\alice\consent.exe", LOCAL_SYSTEM_SID, system),
            (
                r"C:\Windows\System32\LogonUI.exe",
                "S-1-5-21-1-2-3-1001",
                system,
            ),
            (
                r"C:\Windows\System32\sub\LogonUI.exe",
                LOCAL_SYSTEM_SID,
                system,
            ),
            (
                r"C:\Windows\System32\LogonUI.exe.evil",
                LOCAL_SYSTEM_SID,
                system,
            ),
            (r"C:\Windows\System32\cmd.exe", LOCAL_SYSTEM_SID, system),
            ("", LOCAL_SYSTEM_SID, system),
            (r"C:\Windows\System32\consent.exe", "", system),
            (r"\consent.exe", LOCAL_SYSTEM_SID, ""),
        ] {
            assert_eq!(
                secure_desktop_ui(image, sid, directory),
                None,
                "{image} {sid}"
            );
        }
        let mut found = SecureDesktopProcesses::default();
        found.note(SecureDesktopUi::SignIn);
        assert_eq!(found, LOGON_UI_ONLY);
    }

    fn header(frame: Option<FeedFrame>) -> FeedHeader {
        FeedHeader {
            sequence: 4,
            desktop: InputDesktop::Secure,
            session_locked: false,
            desk_input_blocked: true,
            prompt_episode: 3,
            heartbeat_ms: 99,
            capacity: frame_bytes(1800, 1130),
            frame,
        }
    }

    #[test]
    fn the_feed_header_round_trips_and_refuses_what_does_not_fit() {
        let frame = FeedFrame {
            left: -1920,
            top: 0,
            width: 1800,
            height: 1130,
            stride: 7200,
            counter: 12,
        };
        let mut bytes = [0_u8; FEED_HEADER_BYTES];
        header(Some(frame)).encode_into(&mut bytes);
        assert_eq!(FeedHeader::decode(&bytes), Ok(header(Some(frame))));
        assert_eq!(header(None).phase(), PromptPhase::SecurePrompt);
        header(None).encode_into(&mut bytes);
        assert_eq!(FeedHeader::decode(&bytes), Ok(header(None)));

        let too_tall = FeedFrame {
            height: 1131,
            ..frame
        };
        header(Some(too_tall)).encode_into(&mut bytes);
        assert_eq!(FeedHeader::decode(&bytes), Err(FeedError::Invalid));
        let narrow_stride = FeedFrame {
            stride: 7199,
            ..frame
        };
        header(Some(narrow_stride)).encode_into(&mut bytes);
        assert_eq!(FeedHeader::decode(&bytes), Err(FeedError::Invalid));

        bytes[0] ^= 1;
        assert_eq!(FeedHeader::decode(&bytes), Err(FeedError::Foreign));
        assert_eq!(FeedHeader::decode(&bytes[..8]), Err(FeedError::Short));
    }

    #[test]
    fn the_bridge_objects_are_named_for_their_agent() {
        assert_eq!(feed_object_name(4242), "Local\\ArcenSecureDesktop-4242");
        assert_eq!(
            pipe_object_name(4242),
            r"\\.\pipe\arcen-secure-desktop-4242"
        );
    }

    #[test]
    fn both_notices_are_told_in_turn() {
        let at = |seconds, prompt, host_main| {
            HostNotice::for_session(std::time::Duration::from_secs(seconds), prompt, host_main)
        };
        let (prompt, main) = (
            Some(HostNotice::AudioPermissionPrompt),
            Some(HostNotice::HostDisplayMain),
        );
        assert_eq!(at(2, true, true), main);
        assert_eq!(at(12, true, true), prompt);
        for seconds in [2, 12] {
            assert_eq!(at(seconds, true, false), prompt);
            assert_eq!(at(seconds, false, true), main);
            assert_eq!(at(seconds, false, false), None);
        }
    }

    #[test]
    fn the_deck_is_told_why_and_refused_input_is_counted_once_per_prompt() {
        assert_eq!(
            host_notice(PromptPhase::SecurePrompt, true),
            Some(HostNotice::SecurePrompt)
        );
        assert_eq!(
            host_notice(PromptPhase::Unknown, true),
            Some(HostNotice::SecurePromptUnserved)
        );
        assert_eq!(host_notice(PromptPhase::Unknown, false), None);
        assert_eq!(host_notice(PromptPhase::Locked, true), None);
        assert_eq!(host_notice(PromptPhase::Desktop, false), None);
        for notice in [HostNotice::SecurePrompt, HostNotice::SecurePromptUnserved] {
            assert_eq!(HostNotice::from_token(notice.token()), Some(notice));
            assert!(notice.deck_note().contains("secure prompt"));
        }
        assert_eq!(HostNotice::from_token("from_a_newer_host"), None);

        let mut tally = RefusedInputTally::default();
        assert_eq!(tally.delivered(), None);
        assert_eq!(tally.refused(2), Some(TallyNote::Began));
        for _ in 0..2_258 {
            assert_eq!(tally.refused(1), None);
        }
        assert_eq!(tally.delivered(), Some(TallyNote::Ended { dropped: 2_260 }));
        assert_eq!(tally.delivered(), None);
        assert_eq!(tally.refused(1), Some(TallyNote::Began));
    }

    #[test]
    fn a_failed_canary_is_excused_once_in_a_row() {
        let mut grace = CanaryGrace::new();
        // A failure that met no prompt is never excused.
        assert!(!grace.failed(false));
        // The first that met a new prompt is; a second in a row is not, and
        // neither is any after it, until something renews the excuse.
        assert!(grace.failed(true));
        assert!(!grace.failed(true));
        assert!(!grace.failed(true));
        // A passing canary, or a prompt seen, renews it.
        grace.renew();
        assert!(grace.failed(true));
        assert!(!grace.failed(true));
    }

    #[test]
    fn the_writer_opens_odd_and_closes_even() {
        assert_eq!(seqlock_begin(0), 1);
        assert_eq!(seqlock_end(1), 2);
        assert_eq!(seqlock_begin(2), 3);
        // A writer that died mid-write left it odd: the next write still
        // opens odd and closes even.
        assert_eq!(seqlock_begin(3), 5);
        assert_eq!(seqlock_end(5), 6);
        assert_eq!(seqlock_end(seqlock_begin(u64::MAX - 1)), 0);
    }

    #[test]
    fn the_body_never_touches_the_sequence_word() {
        let mut bytes = [0xa5_u8; FEED_HEADER_BYTES];
        header(None).encode_body_into(&mut bytes);
        assert_eq!(
            bytes[FEED_SEQUENCE_OFFSET..FEED_SEQUENCE_OFFSET + 8],
            [0xa5; 8]
        );
        // Every other byte is the header's own: a frame written earlier
        // leaves nothing behind.
        let mut framed = [0_u8; FEED_HEADER_BYTES];
        header(Some(FeedFrame {
            left: 1,
            top: 2,
            width: 3,
            height: 4,
            stride: 12,
            counter: 5,
        }))
        .encode_into(&mut framed);
        header(None).encode_body_into(&mut framed);
        let mut plain = [0_u8; FEED_HEADER_BYTES];
        header(None).encode_body_into(&mut plain);
        framed[FEED_SEQUENCE_OFFSET..FEED_SEQUENCE_OFFSET + 8].fill(0);
        assert_eq!(framed, plain);
    }

    /// A feed in memory and a writer that runs at chosen points of a read.
    struct Feed {
        sequence: std::cell::Cell<u64>,
        bytes: std::cell::RefCell<[u8; FEED_HEADER_BYTES]>,
    }

    impl Feed {
        fn new(written: FeedHeader) -> Self {
            let mut bytes = [0_u8; FEED_HEADER_BYTES];
            written.encode_body_into(&mut bytes);
            Self {
                sequence: std::cell::Cell::new(2),
                bytes: std::cell::RefCell::new(bytes),
            }
        }

        fn begin(&self) {
            self.sequence.set(seqlock_begin(self.sequence.get()));
        }

        fn end(&self) {
            self.sequence.set(seqlock_end(self.sequence.get()));
        }

        fn write_body(&self, written: FeedHeader) {
            written.encode_body_into(&mut *self.bytes.borrow_mut());
        }
    }

    #[test]
    fn a_reader_keeps_only_a_copy_no_write_overlapped() {
        let first = header(None);
        let second = FeedHeader {
            heartbeat_ms: 777,
            ..header(None)
        };
        let feed = Feed::new(first);
        let read = read_header(|| feed.sequence.get(), || *feed.bytes.borrow());
        assert_eq!(
            read,
            Some(FeedHeader {
                sequence: 2,
                ..first
            })
        );

        // A writer mid-write: nothing is read.
        feed.begin();
        let read = read_header(|| feed.sequence.get(), || *feed.bytes.borrow());
        assert_eq!(read, None);
        feed.write_body(second);
        feed.end();

        // A write that starts and ends during the copy: the copy is thrown
        // away and the read retried, which then sees the new header whole.
        let copies = std::cell::Cell::new(0);
        let read = read_header(
            || feed.sequence.get(),
            || {
                let copy = *feed.bytes.borrow();
                if copies.replace(copies.get() + 1) == 0 {
                    feed.begin();
                    feed.write_body(first);
                    feed.end();
                }
                copy
            },
        );
        assert_eq!(copies.get(), 2);
        assert_eq!(
            read,
            Some(FeedHeader {
                sequence: 6,
                ..first
            })
        );

        // A half-written header (a writer that died mid-write) is never
        // read, however often it is tried.
        feed.begin();
        let mut torn = *feed.bytes.borrow();
        torn[40..48].copy_from_slice(&[0xff; 8]);
        *feed.bytes.borrow_mut() = torn;
        assert_eq!(
            read_header(|| feed.sequence.get(), || *feed.bytes.borrow()),
            None
        );
    }

    #[test]
    fn a_still_heartbeat_ends_the_bridge_s_say() {
        let mut watch = HeartbeatWatch::opened_at(0);
        // A feed just opened proves nothing until its heartbeat moves.
        assert!(!watch.observe(500, 0));
        assert!(watch.observe(600, 100));
        assert!(watch.observe(600, 100 + FEED_STALE_MS - 1));
        assert!(!watch.stale(100 + FEED_STALE_MS - 1));
        // It stood still for a second: the bridge is gone.
        assert!(!watch.observe(600, 100 + FEED_STALE_MS));
        assert!(watch.stale(100 + FEED_STALE_MS));
        let prompt = FeedHeader {
            desktop: InputDesktop::Secure,
            ..header(None)
        };
        assert_eq!(live_phase(&prompt, false), PromptPhase::Unknown);
        assert_eq!(live_phase(&prompt, true), PromptPhase::SecurePrompt);
        // A bridge that comes back (moves again) is believed again.
        assert!(watch.observe(700, 2_000));
        // A feed opened after its bridge ended never moves: it is let go
        // too, a second after it was opened, and never believed.
        let mut reopened = HeartbeatWatch::opened_at(10_000);
        assert!(!reopened.stale(10_000));
        assert!(!reopened.observe(600, 10_000));
        assert!(!reopened.stale(10_000 + FEED_STALE_MS - 1));
        assert!(!reopened.observe(600, 10_000 + FEED_STALE_MS));
        assert!(reopened.stale(10_000 + FEED_STALE_MS));
        assert!(!reopened.moved());
        assert!(watch.moved());
    }

    /// Reads `feed` the way a reader does, every 100 ms from `opened_ms`,
    /// until the verdict is no longer `Waiting`; returns it and when.
    fn verdict_over_time(
        sequence: &dyn Fn() -> u64,
        bytes: &dyn Fn() -> [u8; FEED_HEADER_BYTES],
        heartbeat_moves: bool,
        opened_ms: u64,
    ) -> (FeedVerdict, u64) {
        let mut watch = HeartbeatWatch::opened_at(opened_ms);
        let mut now = opened_ms;
        loop {
            let mut header = read_header(sequence, bytes);
            if heartbeat_moves {
                header = header.map(|header| FeedHeader {
                    heartbeat_ms: now,
                    ..header
                });
            }
            let verdict = watch.verdict(header, now);
            if verdict != FeedVerdict::Waiting || now - opened_ms > 10 * FEED_STALE_MS {
                return (verdict, now - opened_ms);
            }
            now += 100;
        }
    }

    #[test]
    fn a_feed_that_never_decodes_is_dropped_a_second_after_it_opened() {
        let mut bytes = [0_u8; FEED_HEADER_BYTES];
        header(None).encode_body_into(&mut bytes);
        // A bridge killed inside a write left the sequence odd for good.
        let (verdict, after) = verdict_over_time(&|| 7, &|| bytes, false, 5_000);
        assert_eq!(verdict, FeedVerdict::Drop { was_live: false });
        assert_eq!(after, FEED_STALE_MS);
        // Another layout version never decodes either.
        let mut foreign = bytes;
        foreign[4..8].copy_from_slice(&(FEED_VERSION + 1).to_le_bytes());
        let (verdict, after) = verdict_over_time(&|| 8, &|| foreign, false, 5_000);
        assert_eq!(verdict, FeedVerdict::Drop { was_live: false });
        assert_eq!(after, FEED_STALE_MS);
        // A live bridge's feed is acted on as soon as its heartbeat moves,
        // and never dropped while it does.
        let (verdict, after) = verdict_over_time(&|| 8, &|| bytes, true, 5_000);
        assert_eq!(
            verdict,
            FeedVerdict::Live(FeedHeader {
                sequence: 8,
                heartbeat_ms: 5_100,
                ..header(None)
            })
        );
        assert_eq!(after, 100);
        // One that decodes but whose heartbeat never moves is dropped too.
        let (verdict, after) = verdict_over_time(&|| 8, &|| bytes, false, 5_000);
        assert_eq!(verdict, FeedVerdict::Drop { was_live: false });
        assert_eq!(after, FEED_STALE_MS);
    }

    #[test]
    fn each_output_is_cropped_from_the_virtual_screen() {
        // Two 1920x1080 outputs, the second left of the primary.
        let frame = FeedFrame {
            left: -1920,
            top: 0,
            width: 3840,
            height: 1080,
            stride: 3840 * 4,
            counter: 1,
        };
        let primary = OutputRect {
            left: 0,
            top: 0,
            width: 1920,
            height: 1080,
        };
        assert_eq!(
            crop_plan(&frame, primary),
            Some(CropPlan {
                offset: 1920 * 4,
                row_bytes: 1920 * 4,
                rows: 1080,
                stride: 3840 * 4,
            })
        );
        let left = OutputRect {
            left: -1920,
            ..primary
        };
        assert_eq!(crop_plan(&frame, left).map(|plan| plan.offset), Some(0));
        // An output the frame does not wholly cover is not shown in part.
        let beyond = OutputRect {
            left: 100,
            ..primary
        };
        assert_eq!(crop_plan(&frame, beyond), None);
        let above = OutputRect { top: -1, ..primary };
        assert_eq!(crop_plan(&frame, above), None);
    }

    #[test]
    fn records_round_trip() {
        for record in [
            BridgeRecord::Hello {
                block_desk_input: true,
            },
            BridgeRecord::Mouse {
                dx: 32_767,
                dy: 65_535,
                data: 0,
                flags: 0x0001 | 0x4000 | 0x8000,
            },
            BridgeRecord::Mouse {
                dx: 0,
                dy: 0,
                data: -120,
                flags: 0x0800,
            },
            BridgeRecord::Mouse {
                dx: 0,
                dy: 0,
                data: 2,
                flags: 0x0080,
            },
            BridgeRecord::Key {
                vk: 0x59,
                scan: 0x15,
                flags: 0x0002,
            },
            BridgeRecord::Key {
                vk: 0,
                scan: u16::from(b'y'),
                flags: 0x0004,
            },
            BridgeRecord::Key {
                vk: 0,
                scan: 0x1c,
                flags: 0x0008 | 0x0001,
            },
        ] {
            assert_eq!(BridgeRecord::decode(&record.encode()), Ok(record));
        }
    }

    #[test]
    fn the_bridge_refuses_what_the_agent_never_injects() {
        let refused = |record: BridgeRecord| BridgeRecord::decode(&record.encode());
        // An undefined pointer flag.
        assert_eq!(
            refused(BridgeRecord::Mouse {
                dx: 0,
                dy: 0,
                data: 0,
                flags: 0x0200,
            }),
            Err(RecordError::Refused)
        );
        // A wheel step far beyond any Deck's.
        assert_eq!(
            refused(BridgeRecord::Mouse {
                dx: 0,
                dy: 0,
                data: WHEEL_DELTA_LIMIT + 1,
                flags: 0x0800,
            }),
            Err(RecordError::Refused)
        );
        // An X button that names no button, and data on a plain move.
        assert_eq!(
            refused(BridgeRecord::Mouse {
                dx: 0,
                dy: 0,
                data: 3,
                flags: 0x0080,
            }),
            Err(RecordError::Refused)
        );
        assert_eq!(
            refused(BridgeRecord::Mouse {
                dx: 0,
                dy: 0,
                data: 7,
                flags: 0x0001,
            }),
            Err(RecordError::Refused)
        );
        // An unknown key flag, and a Unicode event that names a key.
        assert_eq!(
            refused(BridgeRecord::Key {
                vk: 0x41,
                scan: 0,
                flags: 0x0010,
            }),
            Err(RecordError::Refused)
        );
        assert_eq!(
            refused(BridgeRecord::Key {
                vk: 0x41,
                scan: 0x41,
                flags: 0x0004,
            }),
            Err(RecordError::Refused)
        );
        assert_eq!(
            refused(BridgeRecord::Key {
                vk: 0,
                scan: 0x1c,
                flags: 0,
            }),
            Err(RecordError::Refused)
        );
        let mut unknown = [0_u8; BRIDGE_RECORD_BYTES];
        unknown[0] = 9;
        assert_eq!(
            BridgeRecord::decode(&unknown),
            Err(RecordError::UnknownKind)
        );
    }
}
