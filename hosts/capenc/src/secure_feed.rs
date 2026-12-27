// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The secure-desktop feed (issue #449): what the engine encodes while a
//! consent prompt has the input.
//!
//! Windows draws a User Account Control prompt on the secure desktop, which
//! this engine (running as the signed-in user) can neither duplicate nor
//! capture: Desktop Duplication reports `ACCESS_LOST` and then refuses, and
//! Windows.Graphics.Capture delivers nothing. The Pier's `LocalSystem`
//! secure-desktop bridge copies that desktop into a read-only section named
//! for the session agent (shared `secure_prompt::feed_object_name`); this
//! module reads it, crops this engine's output and hands the picture to the
//! encoder as if the capture had produced it. Which picture is encoded is
//! the shared `secure_prompt::capture_source`.
//!
//! A feed not owned by `LocalSystem` is never read: a process of the user
//! could create one under the expected name, and would otherwise put its
//! own picture in front of the Deck.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use arcen_session::console_session::secure_prompt::{
    self, CaptureSource, FeedHeader, OutputRect, PromptPhase, FEED_HEADER_BYTES,
};
use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{LocalFree, HANDLE, HLOCAL};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::Security::Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT};
use windows::Win32::Security::{
    IsWellKnownSid, WinLocalSystemSid, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
};
use windows::Win32::Storage::FileSystem::READ_CONTROL;
use windows::Win32::System::Memory::{
    MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS,
};
use windows::Win32::System::Memory::{VirtualQuery, MEMORY_BASIC_INFORMATION, MEM_COMMIT};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, OpenInputDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS,
};

use crate::log;

/// How often a missing feed is looked for again.
const REOPEN_PERIOD: Duration = Duration::from_secs(1);
/// How long the encode loop rests when the prompt has no new picture.
const IDLE_REST: Duration = Duration::from_millis(5);

/// Whether the input desktop is one this process may not open: the secure
/// desktop of a consent prompt, or the sign-in and lock screens.
pub fn secure_desktop_showing() -> bool {
    // SAFETY: no pointers; the handle is closed at once.
    match unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) } {
        Ok(desktop) => {
            // SAFETY: opened above.
            unsafe {
                let _ = CloseDesktop(desktop);
            }
            false
        }
        Err(_) => true,
    }
}

/// The desktop rectangle of `monitor`, in physical pixels, from DXGI (which
/// is not subject to this process's DPI awareness).
pub(crate) fn output_rect_of_monitor(monitor: HMONITOR) -> Option<OutputRect> {
    // SAFETY: plain DXGI enumeration.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let mut adapter_index = 0;
        while let Ok(adapter) = factory.EnumAdapters1(adapter_index) {
            adapter_index += 1;
            let mut output_index = 0;
            while let Ok(output) = adapter.EnumOutputs(output_index) {
                output_index += 1;
                let Ok(desc) = output.GetDesc() else {
                    continue;
                };
                if desc.Monitor == monitor {
                    return Some(output_rect(desc.DesktopCoordinates));
                }
            }
        }
    }
    None
}

/// An output rectangle from DXGI desktop coordinates.
pub(crate) fn output_rect(rect: windows::Win32::Foundation::RECT) -> OutputRect {
    OutputRect {
        left: rect.left,
        top: rect.top,
        width: u32::try_from(rect.right.saturating_sub(rect.left)).unwrap_or(0),
        height: u32::try_from(rect.bottom.saturating_sub(rect.top)).unwrap_or(0),
    }
}

/// Whether the kernel object behind `handle` is owned by `LocalSystem`. A
/// process of the user cannot give an object that owner, so a section or
/// pipe it squats under the bridge's name fails this check.
pub fn owned_by_local_system(handle: HANDLE) -> bool {
    let mut owner = PSID::default();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: valid out-parameters; the descriptor is freed below.
    let read = unsafe {
        GetSecurityInfo(
            handle,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut descriptor),
        )
    };
    // SAFETY: the owner points into the descriptor, live until freed.
    let system = read.is_ok() && unsafe { IsWellKnownSid(owner, WinLocalSystemSid) }.as_bool();
    if !descriptor.0.is_null() {
        // SAFETY: allocated by GetSecurityInfo.
        unsafe {
            let _ = LocalFree(HLOCAL(descriptor.0));
        }
    }
    system
}

/// A read-only view of a bridge feed owned by `LocalSystem`.
pub struct FeedView {
    section: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
}

// SAFETY: a private read-only mapping of this process; every read goes
// through the sequence lock.
unsafe impl Send for FeedView {}

impl FeedView {
    /// Opens the feed `name`, or `None` when it does not exist or is not
    /// owned by `LocalSystem`.
    pub fn open(name: &str) -> Option<Self> {
        let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
        // SAFETY: the name outlives the call.
        let section = unsafe {
            OpenFileMappingW(
                FILE_MAP_READ.0 | READ_CONTROL.0,
                false,
                PCWSTR(name.as_ptr()),
            )
        }
        .ok()?;
        let close = |section: HANDLE| {
            // SAFETY: opened above, closed once.
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(section);
            }
        };
        if !owned_by_local_system(section) {
            log("secure-desktop feed is not owned by LocalSystem; ignored");
            close(section);
            return None;
        }
        // SAFETY: the whole section, read-only.
        let view = unsafe { MapViewOfFile(section, FILE_MAP_READ, 0, 0, 0) };
        if view.Value.is_null() {
            close(section);
            return None;
        }
        let feed = Self { section, view };
        // The section is reserved: until the bridge commits the header, a
        // read of it faults. The next poll opens it again.
        let mut page = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: the view is mapped; the out-parameter is its stated size.
        unsafe { VirtualQuery(Some(feed.view.Value), &mut page, size_of_val(&page)) };
        (page.State == MEM_COMMIT).then_some(feed)
    }

    fn base(&self) -> *const u8 {
        self.view.Value.cast::<u8>().cast_const()
    }

    fn sequence(&self) -> u64 {
        // SAFETY: the mapping is page-aligned and at least a header long, so
        // the sequence word is an aligned u64 for the view's life; the
        // bridge writes it only atomically.
        let word = unsafe {
            AtomicU64::from_ptr(
                self.base()
                    .add(secure_prompt::FEED_SEQUENCE_OFFSET)
                    .cast::<u64>()
                    .cast_mut(),
            )
        };
        word.load(Ordering::Acquire)
    }

    fn copy_header(&self) -> [u8; FEED_HEADER_BYTES] {
        // SAFETY: the view holds a header; a torn copy is refused by the
        // sequence lock.
        unsafe { std::ptr::read_volatile(self.base().cast::<[u8; FEED_HEADER_BYTES]>()) }
    }

    /// The header, read under the sequence lock.
    pub fn header(&self) -> Option<FeedHeader> {
        secure_prompt::read_header(|| self.sequence(), || self.copy_header())
    }

    /// Copies `output`'s rows of the current frame into `out` (tightly
    /// packed BGRA) under the sequence lock. Returns the frame counter.
    fn copy_output(&self, output: OutputRect, out: &mut Vec<u8>) -> Option<u64> {
        secure_prompt::seqlock_read(
            || self.sequence(),
            || {
                let header = FeedHeader::decode(&self.copy_header()).ok()?;
                let frame = header.frame?;
                let plan = secure_prompt::crop_plan(&frame, output)?;
                let capacity = usize::try_from(header.capacity).ok()?;
                out.clear();
                for row in 0..plan.rows {
                    let start = plan.offset + row * plan.stride;
                    if start + plan.row_bytes > capacity {
                        return None;
                    }
                    // SAFETY: the decoded header proved the frame fits the
                    // capacity the section was made with, and the row lies
                    // inside it; a torn row is refused by the sequence lock.
                    let row = unsafe {
                        std::slice::from_raw_parts(
                            self.base().add(FEED_HEADER_BYTES + start),
                            plan.row_bytes,
                        )
                    };
                    out.extend_from_slice(row);
                }
                Some(frame.counter)
            },
            4,
        )
        .map(|(_, counter)| counter)
    }
}

impl Drop for FeedView {
    fn drop(&mut self) {
        // SAFETY: mapped and opened in `open`, released once.
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = windows::Win32::Foundation::CloseHandle(self.section);
        }
    }
}

/// What [`LiveFeed::poll`] found.
pub struct FeedPoll {
    /// The header to act on, from a live bridge only.
    pub header: Option<FeedHeader>,
    /// The heartbeat of a bridge that was live stood still past the shared
    /// limit just now: the feed was let go and is looked for again later.
    /// (A dead feed found again is let go quietly.)
    pub went_stale: bool,
}

/// A bridge feed followed over time: opened when it appears, read under the
/// sequence lock, and trusted only while the bridge's heartbeat moves (the
/// shared [`secure_prompt::HeartbeatWatch`]). A bridge that ended mid-prompt
/// leaves its last header behind; that header must not keep capture on a
/// frozen prompt or desk privacy trusting hooks that are gone.
pub struct LiveFeed {
    name: String,
    view: Option<FeedView>,
    last_open: Option<Instant>,
    last_header: Option<FeedHeader>,
    watch: secure_prompt::HeartbeatWatch,
    clock: Instant,
}

impl LiveFeed {
    /// Follows the feed of the agent `agent_pid`.
    #[must_use]
    pub fn new(agent_pid: u32) -> Self {
        Self {
            name: secure_prompt::feed_object_name(agent_pid),
            view: None,
            last_open: None,
            last_header: None,
            watch: secure_prompt::HeartbeatWatch::opened_at(0),
            clock: Instant::now(),
        }
    }

    /// Reads the feed now.
    pub fn poll(&mut self) -> FeedPoll {
        let now = u64::try_from(self.clock.elapsed().as_millis()).unwrap_or(u64::MAX);
        if self.view.is_none()
            && self
                .last_open
                .is_none_or(|opened| opened.elapsed() >= REOPEN_PERIOD)
        {
            self.last_open = Some(Instant::now());
            self.view = FeedView::open(&self.name);
            self.last_header = None;
            // The staleness clock starts at the opening: a feed that never
            // gives a header is let go like one whose heartbeat stopped.
            self.watch = secure_prompt::HeartbeatWatch::opened_at(now);
        }
        let Some(view) = self.view.as_ref() else {
            return FeedPoll {
                header: None,
                went_stale: false,
            };
        };
        // A read that meets the bridge mid-write keeps what was read last:
        // the phase does not flicker while a picture is copied in.
        if let Some(header) = view.header() {
            self.last_header = Some(header);
        }
        match self.watch.verdict(self.last_header, now) {
            secure_prompt::FeedVerdict::Live(header) => FeedPoll {
                header: Some(header),
                went_stale: false,
            },
            secure_prompt::FeedVerdict::Waiting => FeedPoll {
                header: None,
                went_stale: false,
            },
            secure_prompt::FeedVerdict::Drop { was_live } => {
                // Let go of the dead section, so a restarted bridge can make
                // a fresh one under the same name, and wait before looking
                // for it again: reopening at once would keep the dead one
                // alive.
                self.view = None;
                self.last_header = None;
                self.last_open = Some(Instant::now());
                FeedPoll {
                    header: None,
                    went_stale: was_live,
                }
            }
        }
    }

    fn view(&self) -> Option<&FeedView> {
        self.view.as_ref()
    }
}

/// The secure-desktop feed of one capture.
pub(crate) struct SecureFeed {
    feed: LiveFeed,
    output: OutputRect,
    phase: PromptPhase,
    shown: u64,
    rows: Vec<u8>,
    upload: Vec<u8>,
    texture: Option<(DXGI_FORMAT, ID3D11Texture2D)>,
    told_cannot_show: bool,
}

/// What [`SecureFeed::serve`] did.
pub(crate) enum Served {
    /// Capture its own desktop as usual.
    Desktop,
    /// The prompt is up: `true` when a new picture went to the encoder.
    Prompt(bool),
}

impl SecureFeed {
    /// The feed of the agent named in the environment, for the output at
    /// `output`; `None` for an engine started without an agent.
    pub(crate) fn from_env(output: Option<OutputRect>) -> Option<Self> {
        let agent_pid = std::env::var(secure_prompt::AGENT_PID_ENV)
            .ok()?
            .parse::<u32>()
            .ok()?;
        let output = output?;
        Some(Self {
            feed: LiveFeed::new(agent_pid),
            output,
            phase: PromptPhase::Unknown,
            shown: 0,
            rows: Vec::new(),
            upload: Vec::new(),
            texture: None,
            told_cannot_show: false,
        })
    }

    fn header(&mut self) -> Option<FeedHeader> {
        let poll = self.feed.poll();
        if poll.went_stale {
            log("secure prompt: the bridge's heartbeat stopped; capturing the desktop again");
        }
        poll.header
    }

    /// Whether a secure desktop has the input now, as the bridge reads it: a
    /// prompt, or Windows' sign-in screen over the unlocked session.
    pub(crate) fn prompt_showing(&mut self) -> bool {
        self.header()
            .is_some_and(|header| header.phase().secure_desktop_has_input())
    }

    /// Serves the prompt to the encoder while one is up: a new picture goes
    /// to `on_new` as a texture of `format` (8-bit BGRA, or FP16 scRGB for a
    /// wide capture) the size of the capture.
    ///
    /// # Safety
    ///
    /// `device` and `context` are the capture's own, used on this thread.
    pub(crate) unsafe fn serve(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        size: (u32, u32),
        wide: bool,
        damage: Option<&mut arcen_keel::ExternalDamage>,
        on_new: &mut dyn FnMut(&ID3D11Texture2D),
    ) -> Served {
        let header = self.header();
        let phase = header.map_or(PromptPhase::Unknown, |header| header.phase());
        if phase != self.phase {
            log(&format!(
                "secure prompt: phase {:?} -> {phase:?}",
                self.phase
            ));
            if phase.serves_secure_desktop() {
                self.shown = 0;
                self.told_cannot_show = false;
            } else if self.phase.serves_secure_desktop() {
                // Back to the desktop (or to the engine's own capture, the
                // bridge gone): the desktop starts again on a keyframe.
                crate::request_desktop_return_idr();
                log("secure prompt: closed; the desktop returns on a keyframe");
            }
            self.phase = phase;
        }
        let covers = header
            .and_then(|header| header.frame)
            .and_then(|frame| secure_prompt::crop_plan(&frame, self.output))
            .is_some()
            && size == (self.output.width, self.output.height);
        match secure_prompt::capture_source(phase, covers) {
            CaptureSource::Desktop => return Served::Desktop,
            CaptureSource::HoldLastFrame => {
                if phase.serves_secure_desktop() && !self.told_cannot_show {
                    self.told_cannot_show = true;
                    log("secure prompt: no picture covers this output yet; the Deck keeps the last one");
                }
                std::thread::sleep(IDLE_REST);
                return Served::Prompt(false);
            }
            CaptureSource::SecureFeed => {}
        }
        let Some(view) = self.feed.view() else {
            return Served::Prompt(false);
        };
        let counter = match view.copy_output(self.output, &mut self.rows) {
            Some(counter) if counter != self.shown => counter,
            _ => {
                std::thread::sleep(IDLE_REST);
                return Served::Prompt(false);
            }
        };
        let Some(texture) = self.texture_for(device, size, wide) else {
            return Served::Prompt(false);
        };
        let (data, pitch) = if wide {
            widen(&self.rows, &mut self.upload);
            (self.upload.as_ptr(), size.0 * 8)
        } else {
            (self.rows.as_ptr(), size.0 * 4)
        };
        let Ok(resource) = texture.cast::<ID3D11Resource>() else {
            return Served::Prompt(false);
        };
        // SAFETY: `data` holds `pitch * height` bytes for the whole texture.
        unsafe {
            context.UpdateSubresource(&resource, 0, None, data.cast(), pitch, 0);
        }
        if let Some(damage) = damage {
            damage.mark_rect(arcen_keel::PixelRect {
                x: 0,
                y: 0,
                width: size.0 as usize,
                height: size.1 as usize,
            });
        }
        on_new(&texture);
        if self.shown == 0 {
            log(&format!(
                "secure prompt: showing the secure desktop ({}x{}, picture {counter})",
                size.0, size.1
            ));
        }
        self.shown = counter;
        Served::Prompt(true)
    }

    fn texture_for(
        &mut self,
        device: &ID3D11Device,
        size: (u32, u32),
        wide: bool,
    ) -> Option<ID3D11Texture2D> {
        let format = if wide {
            DXGI_FORMAT_R16G16B16A16_FLOAT
        } else {
            DXGI_FORMAT_B8G8R8A8_UNORM
        };
        if let Some((have, texture)) = self.texture.as_ref() {
            if *have == format {
                return Some(texture.clone());
            }
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture = None;
        // SAFETY: a plain texture description; no initial data.
        if let Err(error) = unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) } {
            log(&format!("secure prompt: upload texture failed: {error:?}"));
            return None;
        }
        let texture = texture?;
        self.texture = Some((format, texture.clone()));
        Some(texture)
    }
}

/// sRGB 8-bit to linear FP16 scRGB, 1.0 = SDR white, as Windows composes an
/// SDR desktop into a wide capture.
fn widen(bgra: &[u8], out: &mut Vec<u8>) {
    static TABLE: std::sync::OnceLock<[u16; 256]> = std::sync::OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut table = [0u16; 256];
        for (code, entry) in table.iter_mut().enumerate() {
            let value = code as f32 / 255.0;
            let linear = if value <= 0.040_45 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            };
            *entry = f32_to_f16(linear);
        }
        table
    });
    const ONE: u16 = 0x3c00;
    out.clear();
    out.reserve(bgra.len() * 2);
    for pixel in bgra.chunks_exact(4) {
        for half in [
            table[usize::from(pixel[2])],
            table[usize::from(pixel[1])],
            table[usize::from(pixel[0])],
            ONE,
        ] {
            out.extend_from_slice(&half.to_le_bytes());
        }
    }
}

/// A non-negative `f32` no larger than one as IEEE half (round to nearest).
fn f32_to_f16(value: f32) -> u16 {
    let bits = value.to_bits();
    let exponent = ((bits >> 23) & 0xff) as i32 - 127 + 15;
    let mantissa = bits & 0x007f_ffff;
    if value <= 0.0 {
        return 0;
    }
    if exponent <= 0 {
        // Below the smallest normal half: no sRGB code lands here.
        return 0;
    }
    let rounded = (u32::try_from(exponent).unwrap_or(0) << 10) + ((mantissa + 0x0000_1000) >> 13);
    rounded as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_floats_of_the_srgb_range() {
        assert_eq!(f32_to_f16(0.0), 0);
        assert_eq!(f32_to_f16(1.0), 0x3c00);
        assert_eq!(f32_to_f16(0.5), 0x3800);
        // The smallest sRGB step is still a normal half.
        assert!(f32_to_f16(1.0 / 255.0 / 12.92) >= 0x0400);
    }

    #[test]
    fn widening_keeps_white_white_and_black_black() {
        let mut out = Vec::new();
        widen(&[255, 255, 255, 255, 0, 0, 0, 255], &mut out);
        assert_eq!(
            out,
            [0x00, 0x3c, 0x00, 0x3c, 0x00, 0x3c, 0x00, 0x3c, 0, 0, 0, 0, 0, 0, 0x00, 0x3c]
        );
    }
}
