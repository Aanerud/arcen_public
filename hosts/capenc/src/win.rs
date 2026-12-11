// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
// Windows host implementation: DXGI Desktop Duplication capture +
// (feature "nvenc") NVENC D3D11 zero-copy encode. Split out of main.rs
// when the Linux (NvFBC->CUDA->NVENC) implementation landed; the paced
// encode loop / stdin IDR / stats contract is identical on both.

#[cfg(feature = "nvenc")]
use crate::frame_policy::{choose_frame_action, FrameAction};
use crate::log;

use std::time::Instant;

use windows::core::Interface;
use windows::Win32::Foundation::{E_ACCESSDENIED, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC,
};
#[cfg(feature = "nvenc")]
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Resource, D3D11_CPU_ACCESS_READ, D3D11_CPU_ACCESS_WRITE, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_MAP_WRITE, D3D11_USAGE_STAGING,
};
#[cfg(feature = "nvenc")]
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory1, IDXGIOutput, IDXGIOutput1, IDXGIOutput6,
    IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_MORE_DATA,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_MOVE_RECT,
};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO, MONITORINFOEXW};
use windows::Win32::System::Power::{
    SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
};

/// Explicit adapter/output/device selector for resolving one specific DXGI
/// output, threaded from the pier's freshly re-resolved stable capture
/// binding (see `arcen_outputs::windows_topology`'s
/// `CaptureSelector` and `hosts/windows/src/capenc.rs`'s `CapencConfig`).
///
/// `capenc`'s argv cannot select an output by stable adapter LUID directly
/// (there is no `luid=`/`target=` argv contract), so this selector matches on
/// the resolved, human-readable identity the pier already threads through
/// `adapter=`/`adapter-output=`/`device=`: adapter description string,
/// adapter-local output index, and the Win32 `\\.\DISPLAYn` device name. Any
/// field left `None` is not used to narrow candidates; `device_name` alone is
/// enough to resolve uniquely since Windows assigns it per active
/// desktop-attached output system-wide (not scoped to one adapter).
///
/// When every field is `None` — no explicit selector at all, the legacy/
/// standalone invocation shape — resolution falls back to
/// `global_output_index`, the positional attached-output enumeration
/// ordinal, exactly as this crate behaved before an explicit selector
/// existed. Once ANY explicit field is present it takes priority over
/// `global_output_index`: a re-enumeration that shuffles global indices
/// (a monitor unplugged/replugged, or another adapter's output attached)
/// must never silently bind the wrong physical output just because its
/// position in the enumeration order changed.
#[derive(Clone, Copy, Debug)]
pub(crate) struct OutputSelector<'a> {
    pub global_output_index: u32,
    pub adapter_hint: Option<&'a str>,
    pub adapter_output_index: Option<u32>,
    pub device_name: Option<&'a str>,
}

impl OutputSelector<'_> {
    fn has_explicit_selector(&self) -> bool {
        self.adapter_hint.is_some()
            || self.adapter_output_index.is_some()
            || self.device_name.is_some()
    }

    /// Whether one enumerated candidate satisfies every explicit field this
    /// selector actually specifies. Returns `false` when the selector has no
    /// explicit field at all — that case is resolved by `global_output_index`
    /// instead, never by this predicate.
    fn matches(
        &self,
        candidate_adapter_name: &str,
        candidate_local_index: u32,
        candidate_device_name: &str,
    ) -> bool {
        self.has_explicit_selector()
            && self
                .adapter_hint
                .is_none_or(|wanted| candidate_adapter_name.eq_ignore_ascii_case(wanted))
            && self
                .adapter_output_index
                .is_none_or(|wanted| wanted == candidate_local_index)
            && self
                .device_name
                .is_none_or(|wanted| candidate_device_name.eq_ignore_ascii_case(wanted))
    }

    /// Human-readable identity for logs: what the parent asked this child to
    /// bind. Emitted alongside the resolved adapter/output on every backend
    /// so the parent's pre-READY diagnostics (already captured verbatim —
    /// see `hosts/windows/src/capenc.rs::wait_for_ready`) are sufficient to
    /// fail closed on a requested-vs-resolved mismatch without any new IPC.
    pub(crate) fn describe(&self) -> String {
        if self.has_explicit_selector() {
            format!(
                "adapter={} adapter-output={} device={}",
                self.adapter_hint.unwrap_or("<any>"),
                self.adapter_output_index
                    .map_or_else(|| "<any>".to_string(), |value| value.to_string()),
                self.device_name.unwrap_or("<any>"),
            )
        } else {
            format!("output_index={}", self.global_output_index)
        }
    }
}

/// One resolved DXGI adapter+output pair, ready for `DuplicateOutput`/WGC
/// device creation. Every capture backend (DDA, the in-process WGC fallback,
/// and the software H.264 paths) resolves through the same
/// [`resolve_output`] so an `adapter=`/`adapter-output=`/`device=` selector
/// picks the identical DXGI output on every code path — never `output_index`
/// alone once an explicit selector is present.
pub(crate) struct ResolvedOutput {
    pub adapter: IDXGIAdapter,
    pub adapter_name: String,
    pub output: IDXGIOutput,
    pub monitor: HMONITOR,
    pub adapter_index: u32,
    pub vendor_id: u32,
}

/// Decode a NUL-terminated UTF-16 buffer (`WCHAR[N]` Win32 struct fields,
/// e.g. `DXGI_ADAPTER_DESC::Description`/`DXGI_OUTPUT_DESC::DeviceName`) into
/// a `String`, stopping at the first NUL.
fn decode_wide_z(units: &[u16]) -> String {
    units
        .iter()
        .take_while(|&&unit| unit != 0)
        .map(|&unit| char::from_u32(unit as u32).unwrap_or('?'))
        .collect()
}

/// One enumerated desktop-attached output's pure identity fields — no live
/// COM handles — so the actual match/ambiguity decision in
/// [`resolve_selector`] is unit-testable without a real display adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
struct OutputCandidate {
    attached_global_index: u32,
    adapter_name: String,
    local_index: u32,
    device_name: String,
}

/// Outcome of matching an [`OutputSelector`] against a list of enumerated
/// [`OutputCandidate`]s: which position — if any — resolves, or why it fails
/// closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectorResolution {
    Resolved(usize),
    Missing,
    /// Carries the number of candidates that matched (always `>= 2`).
    Ambiguous(usize),
}

/// Pure resolution core shared by every backend: given the outputs a fresh
/// enumeration found (`candidates`, in enumeration order) and what the pier
/// asked for (`selector`), decide which single candidate — if any — this
/// selector names. All-or-nothing: exactly one candidate must satisfy the
/// selector, or resolution fails closed — either because nothing matched
/// (missing binding, e.g. the monitor was unplugged since the pier last
/// probed) or because more than one candidate matched (ambiguous binding,
/// e.g. two identically named adapters and no `device=` narrowing it
/// further). Never returns a partial/best-effort match.
fn resolve_selector(
    selector: &OutputSelector<'_>,
    candidates: &[OutputCandidate],
) -> SelectorResolution {
    if selector.has_explicit_selector() {
        let mut matches = candidates.iter().enumerate().filter(|(_, candidate)| {
            selector.matches(
                &candidate.adapter_name,
                candidate.local_index,
                &candidate.device_name,
            )
        });
        let Some((first_index, _)) = matches.next() else {
            return SelectorResolution::Missing;
        };
        let extra = matches.count();
        return if extra == 0 {
            SelectorResolution::Resolved(first_index)
        } else {
            SelectorResolution::Ambiguous(extra + 1)
        };
    }
    candidates
        .iter()
        .position(|candidate| candidate.attached_global_index == selector.global_output_index)
        .map_or(SelectorResolution::Missing, SelectorResolution::Resolved)
}

fn unresolved_output_error(
    selector: &OutputSelector<'_>,
    available: &[String],
) -> windows::core::Error {
    windows::core::Error::new(
        E_ACCESSDENIED,
        format!(
            "configured DXGI output not found: {}; available attached outputs: [{}]",
            selector.describe(),
            available.join("; ")
        ),
    )
}

fn ambiguous_output_error(
    selector: &OutputSelector<'_>,
    available: &[String],
    match_count: usize,
) -> windows::core::Error {
    windows::core::Error::new(
        E_ACCESSDENIED,
        format!(
            "configured DXGI output selector is ambiguous ({match_count} outputs matched: {}); \
             available attached outputs: [{}]",
            selector.describe(),
            available.join("; ")
        ),
    )
}

/// One enumerated desktop-attached output: live COM handles plus the pure
/// [`OutputCandidate`] identity `resolve_selector` decides on.
struct EnumeratedOutput {
    adapter: IDXGIAdapter,
    output: IDXGIOutput,
    monitor: HMONITOR,
    adapter_index: u32,
    vendor_id: u32,
    identity: OutputCandidate,
}

/// Enumerate every DXGI adapter and its desktop-attached outputs. Called
/// fresh on every `resolve_output` invocation — i.e. fresh on every process
/// start/restart of this child — so a re-enumeration between the pier's own
/// probe and this child spawning always sees the CURRENT hardware state, not
/// a cached one.
unsafe fn enumerate_attached_outputs() -> windows::core::Result<Vec<EnumeratedOutput>> {
    let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
    let mut outputs = Vec::new();
    let mut attached_global_index = 0u32;
    let mut ai = 0u32;
    loop {
        let adapter: IDXGIAdapter = match factory.EnumAdapters(ai) {
            Ok(adapter) => adapter,
            Err(_) => break,
        };
        let adapter_desc = adapter.GetDesc().unwrap_or_default();
        let adapter_name = decode_wide_z(&adapter_desc.Description);
        let mut oi = 0u32;
        loop {
            let output = match adapter.EnumOutputs(oi) {
                Ok(output) => output,
                Err(_) => break,
            };
            let local_index = oi;
            oi += 1;
            let output_desc = match output.GetDesc() {
                Ok(desc) => desc,
                Err(error) => {
                    log(&format!(
                        "adapter {ai} output {local_index} GetDesc failed: {error:?}"
                    ));
                    continue;
                }
            };
            if !output_desc.AttachedToDesktop.as_bool() {
                continue;
            }
            let device_name = decode_wide_z(&output_desc.DeviceName);
            outputs.push(EnumeratedOutput {
                adapter: adapter.clone(),
                output,
                monitor: output_desc.Monitor,
                adapter_index: ai,
                vendor_id: adapter_desc.VendorId,
                identity: OutputCandidate {
                    attached_global_index,
                    adapter_name: adapter_name.clone(),
                    local_index,
                    device_name,
                },
            });
            attached_global_index += 1;
        }
        ai += 1;
    }
    Ok(outputs)
}

/// Enumerate every DXGI adapter + desktop-attached output and resolve
/// `selector` against it via [`resolve_selector`]. See that function's
/// documentation for the all-or-nothing fail-closed contract.
pub(crate) unsafe fn resolve_output(
    selector: &OutputSelector<'_>,
) -> windows::core::Result<ResolvedOutput> {
    let outputs = enumerate_attached_outputs()?;
    let candidates: Vec<OutputCandidate> =
        outputs.iter().map(|found| found.identity.clone()).collect();
    let available: Vec<String> = candidates
        .iter()
        .map(|candidate| {
            format!(
                "global={} adapter={:?} adapter_output={} device={}",
                candidate.attached_global_index,
                candidate.adapter_name,
                candidate.local_index,
                candidate.device_name
            )
        })
        .collect();
    match resolve_selector(selector, &candidates) {
        SelectorResolution::Resolved(index) => {
            let found = outputs
                .into_iter()
                .nth(index)
                .expect("resolved index is within the enumerated candidates");
            Ok(ResolvedOutput {
                adapter_name: found.identity.adapter_name,
                adapter: found.adapter,
                output: found.output,
                monitor: found.monitor,
                adapter_index: found.adapter_index,
                vendor_id: found.vendor_id,
            })
        }
        SelectorResolution::Missing => Err(unresolved_output_error(selector, &available)),
        SelectorResolution::Ambiguous(count) => {
            Err(ambiguous_output_error(selector, &available, count))
        }
    }
}

/// [`crate::nvenc_output_codecs`]: the codecs NVENC lists on the adapter
/// that owns the named desktop output, probed once per adapter (its LUID)
/// in this process. A failed probe is not remembered.
#[cfg(feature = "nvenc")]
pub(crate) fn nvenc_output_codecs(
    adapter_name: &str,
    adapter_output_index: u32,
    device_name: &str,
) -> Result<crate::NvencAdapterCodecs, String> {
    static PROVED: std::sync::Mutex<std::collections::BTreeMap<u64, Vec<arcen_media::VideoCodec>>> =
        std::sync::Mutex::new(std::collections::BTreeMap::new());
    let selector = OutputSelector {
        global_output_index: 0,
        adapter_hint: Some(adapter_name),
        adapter_output_index: Some(adapter_output_index),
        device_name: Some(device_name),
    };
    unsafe {
        let resolved = resolve_output(&selector).map_err(|error| error.message())?;
        let desc = resolved
            .adapter
            .GetDesc()
            .map_err(|error| format!("adapter GetDesc: {error}"))?;
        let adapter_luid = (u64::from(desc.AdapterLuid.HighPart as u32) << 32)
            | u64::from(desc.AdapterLuid.LowPart);
        let cached = PROVED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&adapter_luid)
            .cloned();
        if let Some(codecs) = cached {
            return Ok(crate::NvencAdapterCodecs {
                adapter_luid,
                codecs,
                cached: true,
            });
        }
        let codecs = crate::nvenc::adapter_encode_codecs(&resolved.adapter)?;
        PROVED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(adapter_luid, codecs.clone());
        Ok(crate::NvencAdapterCodecs {
            adapter_luid,
            codecs,
            cached: false,
        })
    }
}

/// Result of [`Capture::find_output_device`]: the resolved DXGI output plus
/// the D3D11 device/context created on the SAME adapter (required for
/// `DuplicateOutput`), and enough resolved identity (`adapter_name`,
/// `adapter_index`, `vendor_id`) for callers to log which physical output
/// and adapter this child actually bound.
pub(crate) struct FoundOutputDevice {
    output1: IDXGIOutput1,
    pub(crate) device: ID3D11Device,
    pub(crate) context: ID3D11DeviceContext,
    monitor: HMONITOR,
    pub(crate) adapter_index: u32,
    pub(crate) vendor_id: u32,
    pub(crate) adapter_name: String,
}

/// D3D11 creation flags of every capture device that serves NVENC or capture
/// only. The Media Foundation hardware path adds video support.
pub(crate) const CAPTURE_DEVICE_FLAGS: D3D11_CREATE_DEVICE_FLAG = D3D11_CREATE_DEVICE_BGRA_SUPPORT;

pub(crate) struct Capture {
    _device: ID3D11Device,
    _context: ID3D11DeviceContext,
    output1: IDXGIOutput1,
    dupl: IDXGIOutputDuplication,
    width: u32,
    height: u32,
    dirty_rects: Vec<RECT>,
    move_rects: Vec<DXGI_OUTDUPL_MOVE_RECT>,
    damage_first_frame: bool,
    /// Frames on which Desktop Duplication reported pointer movement.
    ///
    /// A display with a hardware cursor reports every pointer move here and
    /// keeps the pointer out of the picture. One whose driver leaves the
    /// pointer to Windows reports none, because Windows draws it into the
    /// picture instead, and a Deck that draws its own pointer then shows two.
    pointer_updates: u64,
    /// Presents Desktop Duplication accumulated beyond the one each new
    /// acquisition returned: frames the loop never saw because it was away.
    frames_behind: u64,
    /// The secure-desktop bridge's picture of a consent prompt (#449).
    #[cfg(feature = "nvenc")]
    secure: Option<crate::secure_feed::SecureFeed>,
    /// Duplication was lost to the secure desktop: it is re-created when
    /// the user's desktop has the input again, not given up on.
    #[cfg(feature = "nvenc")]
    lost_to_secure_desktop: Option<Instant>,
}

impl Capture {
    /// Find the adapter that OWNS the selected desktop-attached output,
    /// create the D3D11 device ON THAT ADAPTER, and duplicate that output.
    ///
    /// The naive `D3D11CreateDevice(default adapter)` + `EnumOutputs(0)` fails
    /// on multi-GPU hosts (here: V100 + RTX6000 + virtio): DuplicateOutput
    /// succeeds but AcquireNextFrame times out FOREVER because the desktop is
    /// composited on a different adapter. Desktop Duplication requires the
    /// device and the output to be on the same adapter. `selector` picks the
    /// exact output — either by `global_output_index` (0 = primary, the
    /// legacy/standalone shape) or by an explicit adapter/output/device
    /// binding resolved fresh via [`resolve_output`].
    unsafe fn new(
        selector: &OutputSelector<'_>,
        device_flags: D3D11_CREATE_DEVICE_FLAG,
    ) -> windows::core::Result<Self> {
        let found = Self::find_output_device(selector, device_flags)?;
        let (dupl, width, height) = Self::duplicate(&found.output1, &found.device)?;
        log(&format!(
            "bound {} -> adapter {} ({:?})",
            selector.describe(),
            found.adapter_index,
            found.adapter_name
        ));
        #[cfg(feature = "nvenc")]
        let secure = crate::secure_feed::SecureFeed::from_env(
            found
                .output1
                .GetDesc()
                .ok()
                .map(|desc| crate::secure_feed::output_rect(desc.DesktopCoordinates)),
        );
        Ok(Self {
            _device: found.device,
            _context: found.context,
            output1: found.output1,
            dupl,
            width,
            height,
            dirty_rects: Vec::new(),
            move_rects: Vec::new(),
            damage_first_frame: true,
            pointer_updates: 0,
            frames_behind: 0,
            #[cfg(feature = "nvenc")]
            secure,
            #[cfg(feature = "nvenc")]
            lost_to_secure_desktop: None,
        })
    }

    /// `device_flags` are the D3D11 creation flags: [`CAPTURE_DEVICE_FLAGS`]
    /// for every NVENC and capture-only path, plus video support where a
    /// Media Foundation encoder shares the device.
    pub(crate) unsafe fn find_output_device(
        selector: &OutputSelector<'_>,
        device_flags: D3D11_CREATE_DEVICE_FLAG,
    ) -> windows::core::Result<FoundOutputDevice> {
        let resolved = resolve_output(selector)?;
        let output1: IDXGIOutput1 = resolved.output.cast()?;
        let mut device = None;
        let mut context = None;
        D3D11CreateDevice(
            &resolved.adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            None,
            device_flags,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
        Ok(FoundOutputDevice {
            output1,
            device: device.expect("D3D11 device"),
            context: context.expect("D3D11 context"),
            monitor: resolved.monitor,
            adapter_index: resolved.adapter_index,
            vendor_id: resolved.vendor_id,
            adapter_name: resolved.adapter_name,
        })
    }

    unsafe fn duplicate(
        output1: &IDXGIOutput1,
        device: &ID3D11Device,
    ) -> windows::core::Result<(IDXGIOutputDuplication, u32, u32)> {
        let dupl = output1.DuplicateOutput(device)?;
        // windows-rs: IDXGIOutputDuplication::GetDesc() RETURNS the desc.
        let desc = dupl.GetDesc();
        let w = desc.ModeDesc.Width;
        let h = desc.ModeDesc.Height;
        Ok((dupl, w, h))
    }

    /// Re-establish the output duplication after `ACCESS_LOST` (mode change /
    /// secure desktop / lock / fast-user-switch). `DuplicateOutput` ITSELF
    /// transiently fails while the desktop is mid-transition — the display
    /// needs ~200–500 ms to settle after a modeset — so a single call that
    /// propagates its error with `?` would kill the whole helper on an event
    /// we are expected to survive. Retry with a short backoff instead. Honest
    /// logging: report how long recovery took and whether the geometry changed
    /// (a geometry change means the fixed-size NVENC encoder is now mismatched;
    /// dynamic re-init is the documented Track-1 follow-up — for the current
    /// bring-up the head is sized once at startup so steady-state recovery is
    /// same-geometry).
    unsafe fn reduplicate(&mut self) -> windows::core::Result<()> {
        let (prev_w, prev_h) = (self.width, self.height);
        let mut last_err: Option<windows::core::Error> = None;
        for attempt in 1..=25u32 {
            // Up to ~5 s total; the display settle window is 200–500 ms.
            std::thread::sleep(std::time::Duration::from_millis(200));
            match Self::duplicate(&self.output1, &self._device) {
                Ok((dupl, w, h)) => {
                    self.dupl = dupl;
                    self.width = w;
                    self.height = h;
                    self.damage_first_frame = true;
                    if (w, h) != (prev_w, prev_h) {
                        log(&format!(
                            "duplication re-established at {w}x{h} (was {prev_w}x{prev_h}) \
                             after {attempt} attempt(s) — GEOMETRY CHANGED, encoder now \
                             mismatched until helper restart"
                        ));
                    } else {
                        log(&format!(
                            "duplication re-established ({w}x{h}) after {attempt} attempt(s)"
                        ));
                    }
                    return Ok(());
                }
                Err(e) => last_err = Some(e),
            }
        }
        log("duplication recovery FAILED after 25 attempts (~5s)");
        Err(last_err.unwrap_or_else(|| {
            windows::core::Error::new(E_ACCESSDENIED, "reduplicate exhausted retries")
        }))
    }

    /// Acquire one frame. Returns Some(texture) on a new frame, None on timeout
    /// (no change). Recreates the duplication on AccessLost (modeset / secure
    /// desktop / session switch). `dbg` counts outcome categories. Used by the
    /// capture-only build; the NVENC build stages inside `acquire_into`.
    #[cfg(not(feature = "nvenc"))]
    unsafe fn acquire(
        &mut self,
        timeout_ms: u32,
        dbg: &mut (u64, u64, u64),
    ) -> windows::core::Result<Option<ID3D11Texture2D>> {
        let mut info: DXGI_OUTDUPL_FRAME_INFO = Default::default();
        let mut resource: Option<IDXGIResource> = None;
        match self
            .dupl
            .AcquireNextFrame(timeout_ms, &mut info, &mut resource)
        {
            Ok(()) => {
                let tex: ID3D11Texture2D = resource.unwrap().cast()?;
                let new_image = info.AccumulatedFrames > 0 || info.LastPresentTime != 0;
                if new_image {
                    dbg.0 += 1;
                } else {
                    dbg.2 += 1;
                } // new / cursor-only
                self.dupl.ReleaseFrame()?;
                Ok(if new_image { Some(tex) } else { None })
            }
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                dbg.1 += 1; // timeout
                Ok(None)
            }
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                log("AccessLost — recreating duplication (settle + retry)");
                self.reduplicate()?;
                Ok(None)
            }
            Err(e) if e.code() == E_ACCESSDENIED => {
                // Session 0 / no desktop access.
                Err(e)
            }
            Err(e) => Err(e),
        }
    }

    #[cfg(feature = "nvenc")]
    fn device(&self) -> &ID3D11Device {
        &self._device
    }
    #[cfg(feature = "nvenc")]
    fn context(&self) -> &ID3D11DeviceContext {
        &self._context
    }

    #[cfg(feature = "nvenc")]
    fn mark_whole_frame(&self, damage: &mut arcen_keel::ExternalDamage) {
        damage.mark_rect(arcen_keel::PixelRect {
            x: 0,
            y: 0,
            width: self.width as usize,
            height: self.height as usize,
        });
    }

    #[cfg(feature = "nvenc")]
    unsafe fn collect_move_rects(
        &mut self,
        damage: &mut arcen_keel::ExternalDamage,
    ) -> windows::core::Result<usize> {
        let mut required = 0u32;
        let bytes = self
            .move_rects
            .len()
            .saturating_mul(std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>());
        let status = self.dupl.GetFrameMoveRects(
            u32::try_from(bytes).unwrap_or(u32::MAX),
            self.move_rects.as_mut_ptr(),
            &mut required,
        );
        if let Err(error) = status {
            if error.code() != DXGI_ERROR_MORE_DATA {
                return Err(error);
            }
            let needed = required as usize / std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>();
            self.move_rects
                .resize(needed, DXGI_OUTDUPL_MOVE_RECT::default());
            self.dupl
                .GetFrameMoveRects(required, self.move_rects.as_mut_ptr(), &mut required)?;
        }
        let count = required as usize / std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>();
        for rect in &self.move_rects[..count] {
            damage.mark_move_rect(
                i64::from(rect.SourcePoint.x),
                i64::from(rect.SourcePoint.y),
                i64::from(rect.DestinationRect.left),
                i64::from(rect.DestinationRect.top),
                i64::from(rect.DestinationRect.right),
                i64::from(rect.DestinationRect.bottom),
            );
        }
        Ok(count)
    }

    #[cfg(feature = "nvenc")]
    unsafe fn collect_dirty_rects(
        &mut self,
        damage: &mut arcen_keel::ExternalDamage,
    ) -> windows::core::Result<usize> {
        let mut required = 0u32;
        let bytes = self
            .dirty_rects
            .len()
            .saturating_mul(std::mem::size_of::<RECT>());
        let status = self.dupl.GetFrameDirtyRects(
            u32::try_from(bytes).unwrap_or(u32::MAX),
            self.dirty_rects.as_mut_ptr(),
            &mut required,
        );
        if let Err(error) = status {
            if error.code() != DXGI_ERROR_MORE_DATA {
                return Err(error);
            }
            let needed = required as usize / std::mem::size_of::<RECT>();
            self.dirty_rects.resize(needed, RECT::default());
            self.dupl
                .GetFrameDirtyRects(required, self.dirty_rects.as_mut_ptr(), &mut required)?;
        }
        let count = required as usize / std::mem::size_of::<RECT>();
        for rect in &self.dirty_rects[..count] {
            damage.mark_rect_bounds(
                i64::from(rect.left),
                i64::from(rect.top),
                i64::from(rect.right),
                i64::from(rect.bottom),
            );
        }
        Ok(count)
    }

    #[cfg(feature = "nvenc")]
    unsafe fn collect_frame_damage(
        &mut self,
        info: &DXGI_OUTDUPL_FRAME_INFO,
        damage: &mut arcen_keel::ExternalDamage,
    ) {
        if self.damage_first_frame {
            self.damage_first_frame = false;
            self.mark_whole_frame(damage);
            return;
        }
        let move_count = match self.collect_move_rects(damage) {
            Ok(count) => count,
            Err(error) => {
                crate::debug_log(&format!(
                    "DXGI move-rect damage unavailable for this frame ({error:?}); marking full \
                     frame"
                ));
                self.mark_whole_frame(damage);
                return;
            }
        };
        let dirty_count = match self.collect_dirty_rects(damage) {
            Ok(count) => count,
            Err(error) => {
                crate::debug_log(&format!(
                    "DXGI dirty-rect damage unavailable for this frame ({error:?}); marking full \
                     frame"
                ));
                self.mark_whole_frame(damage);
                return;
            }
        };
        if arcen_keel::coalesced_rect_metadata_status(
            false,
            info.AccumulatedFrames,
            move_count.saturating_add(dirty_count),
        ) == arcen_keel::DamageMetadataStatus::Unknown
        {
            crate::debug_log(&format!(
                "DXGI damage metadata ambiguous (accumulated={} move_rects={} dirty_rects={}); \
                 marking full frame",
                info.AccumulatedFrames, move_count, dirty_count
            ));
            self.mark_whole_frame(damage);
        }
    }

    /// Acquire one frame and, if it's a NEW desktop image, hand it to `on_new`
    /// BEFORE `ReleaseFrame` (so the callback can CopyResource the still-valid
    /// surface). Returns true if a new image was staged. Recreates on
    /// AccessLost. Used by the NVENC encode loop.
    #[cfg(feature = "nvenc")]
    unsafe fn acquire_into(
        &mut self,
        timeout_ms: u32,
        dbg: &mut (u64, u64, u64),
        mut damage: Option<&mut arcen_keel::ExternalDamage>,
        mut on_new: impl FnMut(&ID3D11Texture2D),
    ) -> windows::core::Result<bool> {
        // A consent prompt on the secure desktop: encode the bridge's
        // picture of it, and duplicate again once it has closed (#449).
        if let Some(secure) = self.secure.as_mut() {
            let size = (self.width, self.height);
            let served = secure.serve(
                &self._device,
                &self._context,
                size,
                false,
                damage.as_deref_mut(),
                &mut on_new,
            );
            if let crate::secure_feed::Served::Prompt(new_image) = served {
                if new_image {
                    dbg.0 += 1;
                }
                return Ok(new_image);
            }
        }
        if let Some(since) = self.lost_to_secure_desktop {
            match Self::duplicate(&self.output1, &self._device) {
                Ok((dupl, w, h)) => {
                    self.dupl = dupl;
                    self.width = w;
                    self.height = h;
                    self.damage_first_frame = true;
                    self.lost_to_secure_desktop = None;
                    log(&format!(
                        "duplication re-established ({w}x{h}) after the secure desktop, {} ms",
                        since.elapsed().as_millis()
                    ));
                    crate::request_desktop_return_idr();
                }
                Err(_) => {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    dbg.1 += 1;
                    return Ok(false);
                }
            }
        }
        let mut info: DXGI_OUTDUPL_FRAME_INFO = Default::default();
        let mut resource: Option<IDXGIResource> = None;
        match self
            .dupl
            .AcquireNextFrame(timeout_ms, &mut info, &mut resource)
        {
            Ok(()) => {
                let new_image = info.AccumulatedFrames > 0 || info.LastPresentTime != 0;
                if info.LastMouseUpdateTime != 0 {
                    self.pointer_updates += 1;
                }
                if new_image {
                    dbg.0 += 1;
                    self.frames_behind = self
                        .frames_behind
                        .saturating_add(u64::from(info.AccumulatedFrames.saturating_sub(1)));
                    let tex: ID3D11Texture2D = resource.unwrap().cast()?;
                    if let Some(ref mut damage) = damage {
                        self.collect_frame_damage(&info, damage);
                    }
                    on_new(&tex); // stage (GPU copy) while the frame is still held
                } else {
                    dbg.2 += 1;
                }
                self.dupl.ReleaseFrame()?;
                Ok(new_image)
            }
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                dbg.1 += 1;
                Ok(false)
            }
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                // The secure desktop (a consent prompt) took the input: this
                // process may not duplicate it, and waiting out the retries
                // below would end the stream. Keep the stream up instead.
                if crate::secure_feed::secure_desktop_showing()
                    || self
                        .secure
                        .as_mut()
                        .is_some_and(crate::secure_feed::SecureFeed::prompt_showing)
                {
                    log("AccessLost to the secure desktop — holding the stream until it closes");
                    self.lost_to_secure_desktop = Some(Instant::now());
                    return Ok(false);
                }
                log("AccessLost — recreating duplication (settle + retry)");
                self.reduplicate()?;
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }
}

/// Capture backend selected at runtime. DXGI Desktop Duplication is the primary
/// (lowest latency on bare metal); WGC is the fallback that works on headless
/// NVIDIA vGPU / RDP consoles where DD delivers no frames.
#[cfg(feature = "nvenc")]
pub(crate) enum SourceKind {
    Dda {
        capture: Capture,
        primed: Option<ID3D11Texture2D>,
    },
    Wgc(crate::wgc::WgcCapture),
}

/// The selected capture, and the black picture an odd-sized one is padded
/// into when the Pier asks (`pad=even`, #499): everything downstream sees
/// the padded size.
#[cfg(feature = "nvenc")]
pub(crate) struct Source {
    kind: SourceKind,
    pad: crate::even_pad::EvenPad,
}

#[cfg(feature = "nvenc")]
impl From<SourceKind> for Source {
    fn from(kind: SourceKind) -> Self {
        Self {
            kind,
            pad: crate::even_pad::EvenPad::new(),
        }
    }
}

#[cfg(feature = "nvenc")]
impl Source {
    /// Which capture path this source is, for the READY line.
    ///
    /// Derived from the variant that actually won the probe rather than from
    /// what was configured: the DDA -> WGC fallback is silent, and on a
    /// headless vGPU WGC is what really runs.
    /// Whether this source delivers FP16 scRGB samples.
    ///
    /// DDA has no wide path here -- `DuplicateOutput1` returns BGRA8 whatever
    /// format list it is given -- so only a WGC pool that was actually granted
    /// FP16 answers true.
    fn is_wide(&self) -> bool {
        match &self.kind {
            SourceKind::Dda { .. } => false,
            SourceKind::Wgc(w) => w.is_wide(),
        }
    }

    pub(crate) fn capture_backend(&self) -> arcen_media::video::CaptureBackend {
        match &self.kind {
            SourceKind::Dda { .. } => arcen_media::video::CaptureBackend::DesktopDuplication,
            SourceKind::Wgc(_) => arcen_media::video::CaptureBackend::WindowsGraphicsCapture,
        }
    }

    fn qp_damage_source(&self) -> crate::nvenc::QpDamageSource {
        match &self.kind {
            SourceKind::Dda { .. } => crate::nvenc::QpDamageSource::DxgiRects,
            SourceKind::Wgc(w) if w.dirty_regions_enabled() => {
                crate::nvenc::QpDamageSource::WgcDirtyRegions
            }
            SourceKind::Wgc(_) => crate::nvenc::QpDamageSource::None,
        }
    }

    /// Pointer updates Desktop Duplication reported since the last call.
    /// WGC reports none: it is configured to leave the pointer out.
    pub(crate) fn take_pointer_updates(&mut self) -> u64 {
        match &mut self.kind {
            SourceKind::Dda { capture, .. } => std::mem::take(&mut capture.pointer_updates),
            SourceKind::Wgc(_) => 0,
        }
    }

    pub(crate) fn device(&self) -> &ID3D11Device {
        match &self.kind {
            SourceKind::Dda { capture, .. } => capture.device(),
            SourceKind::Wgc(w) => w.device(),
        }
    }
    pub(crate) fn context(&self) -> &ID3D11DeviceContext {
        match &self.kind {
            SourceKind::Dda { capture, .. } => capture.context(),
            SourceKind::Wgc(w) => w.context(),
        }
    }
    pub(crate) fn take_raw_frames_superseded(&mut self) -> u64 {
        match &mut self.kind {
            SourceKind::Dda { .. } => 0,
            SourceKind::Wgc(w) => w.take_raw_frames_superseded(),
        }
    }
    /// Desktop Duplication presents the loop was away for (see
    /// `Capture::frames_behind`); Windows.Graphics.Capture counts its own as
    /// superseded frames.
    pub(crate) fn take_frames_behind(&mut self) -> u64 {
        match &mut self.kind {
            SourceKind::Dda { capture, .. } => std::mem::take(&mut capture.frames_behind),
            SourceKind::Wgc(_) => 0,
        }
    }
    fn captured_size(&self) -> (u32, u32) {
        match &self.kind {
            SourceKind::Dda { capture, .. } => (capture.width, capture.height),
            SourceKind::Wgc(w) => (w.width, w.height),
        }
    }
    /// The width of the picture encoded: the capture's, padded to even when
    /// the Pier asked (`pad=even`).
    pub(crate) fn width(&self) -> u32 {
        let (width, height) = self.captured_size();
        crate::even_pad::stream_size(width, height).0
    }
    /// The height of the picture encoded (see [`Self::width`]).
    pub(crate) fn height(&self) -> u32 {
        let (width, height) = self.captured_size();
        crate::even_pad::stream_size(width, height).1
    }
    pub(crate) unsafe fn acquire_into(
        &mut self,
        timeout_ms: u32,
        dbg: &mut (u64, u64, u64),
        mut damage: Option<&mut arcen_keel::ExternalDamage>,
        mut on_new: impl FnMut(&ID3D11Texture2D),
    ) -> windows::core::Result<bool> {
        let device = self.device().clone();
        let context = self.context().clone();
        let pad = &mut self.pad;
        // SAFETY: the capture's own device and context, on this thread.
        let mut on_new = |texture: &ID3D11Texture2D| unsafe {
            pad.stage(&device, &context, texture, &mut on_new);
        };
        match &mut self.kind {
            SourceKind::Dda { capture, primed } => {
                if let Some(texture) = primed.take() {
                    dbg.0 += 1;
                    if let Some(ref mut damage) = damage {
                        capture.mark_whole_frame(damage);
                    }
                    on_new(&texture);
                    Ok(true)
                } else {
                    capture.acquire_into(timeout_ms, dbg, damage, on_new)
                }
            }
            SourceKind::Wgc(w) => w.acquire_into(dbg, damage, &mut on_new),
        }
    }
}

#[cfg(feature = "nvenc")]
unsafe fn retain_texture(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    source: &ID3D11Texture2D,
) -> windows::core::Result<ID3D11Texture2D> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    source.GetDesc(&mut desc);
    let mut retained = None;
    device.CreateTexture2D(&desc, None, Some(&mut retained))?;
    let retained = retained.expect("retained probe texture");
    let src: ID3D11Resource = source.cast()?;
    let dst: ID3D11Resource = retained.cast()?;
    context.CopyResource(&dst, &src);
    Ok(retained)
}

#[cfg(feature = "nvenc")]
fn bgra_sample_has_visible_rgb(
    data: &[u8],
    row_pitch: usize,
    width: u32,
    height: u32,
    samples_per_axis: u32,
) -> Result<bool, String> {
    if width == 0 || height == 0 || samples_per_axis == 0 {
        return Err("mapped DDA probe texture has invalid geometry".to_string());
    }
    let rows = height.min(samples_per_axis);
    let cols = width.min(samples_per_axis);
    let row_step = (height / rows.max(1)).max(1);
    let col_step = (width / cols.max(1)).max(1);
    for y in 0..rows {
        let row_offset = ((y * row_step).min(height - 1) as usize)
            .checked_mul(row_pitch)
            .ok_or_else(|| "DDA probe row offset overflowed".to_string())?;
        for x in 0..cols {
            let px_offset = ((x * col_step).min(width - 1) as usize)
                .checked_mul(4)
                .and_then(|value| row_offset.checked_add(value))
                .ok_or_else(|| "DDA probe pixel offset overflowed".to_string())?;
            let pixel = data
                .get(px_offset..px_offset + 3)
                .ok_or_else(|| "DDA probe sample exceeded mapped texture bounds".to_string())?;
            if pixel.iter().any(|channel| *channel != 0) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[cfg(feature = "nvenc")]
unsafe fn texture_has_visible_bgra_rgb(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    texture: &ID3D11Texture2D,
) -> Result<bool, String> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    texture.GetDesc(&mut desc);
    if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
        return Err(format!(
            "DDA probe cannot classify unsupported texture format {:?}",
            desc.Format
        ));
    }
    let staging_desc = D3D11_TEXTURE2D_DESC {
        Width: desc.Width,
        Height: desc.Height,
        MipLevels: 1,
        ArraySize: 1,
        Format: desc.Format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut staging = None;
    device
        .CreateTexture2D(&staging_desc, None, Some(&mut staging))
        .map_err(|error| format!("create DDA probe staging texture: {error:?}"))?;
    let staging = staging.ok_or_else(|| "DDA probe staging texture was null".to_string())?;
    let src: ID3D11Resource = texture
        .cast()
        .map_err(|error| format!("cast DDA probe source texture: {error:?}"))?;
    let dst: ID3D11Resource = staging
        .cast()
        .map_err(|error| format!("cast DDA probe staging texture: {error:?}"))?;
    context.CopyResource(&dst, &src);

    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    context
        .Map(&dst, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        .map_err(|error| format!("map DDA probe staging texture: {error:?}"))?;
    if mapped.pData.is_null() {
        context.Unmap(&dst, 0);
        return Err("mapped DDA probe texture returned a null data pointer".to_string());
    }
    let mapped_len = (desc.Height.saturating_sub(1) as usize)
        .checked_mul(mapped.RowPitch as usize)
        .and_then(|value| value.checked_add(desc.Width as usize * 4))
        .ok_or_else(|| "mapped DDA probe texture size overflowed".to_string())?;
    // SAFETY: D3D11 `Map(READ)` returned a non-null pointer to at least every
    // row described by `RowPitch` for this staging texture until `Unmap`.
    let mapped_bytes = unsafe { std::slice::from_raw_parts(mapped.pData.cast(), mapped_len) };
    let visible = bgra_sample_has_visible_rgb(
        mapped_bytes,
        mapped.RowPitch as usize,
        desc.Width,
        desc.Height,
        64,
    );
    context.Unmap(&dst, 0);
    visible
}

/// Pick the live capture backend. Order: forced flag > DXGI DD (probed for
/// actual desktop-image delivery) > WGC fallback. The probe is what makes this
/// robust on headless vGPU: DD `Capture::new` succeeds and can even deliver
/// cursor-only metadata, but no desktop presents. Cursor-only frames do not
/// prove that usable pixels flow, so only a real image accepts the DDA path.
#[cfg(feature = "nvenc")]
const fn wide_capture_required(bit_depth: arcen_media::BitDepth) -> bool {
    !matches!(bit_depth, arcen_media::BitDepth::Eight)
}

#[cfg(feature = "nvenc")]
const fn hdr_output_required(transfer: arcen_media::TransferCharacteristics) -> bool {
    matches!(transfer, arcen_media::TransferCharacteristics::Pq)
}

#[cfg(feature = "nvenc")]
fn wgc_requirement(
    force_wgc: bool,
    cursor_mode: crate::CursorCaptureMode,
    wide_capture: bool,
) -> Option<&'static str> {
    if wide_capture {
        Some("capture backend: WGC (required by FP16 wide capture)")
    } else if cursor_mode.requires_wgc() {
        Some("capture backend: WGC (required by host cursor mode)")
    } else if force_wgc {
        Some("capture backend: WGC (forced via 'wgc' arg)")
    } else {
        None
    }
}

#[cfg(feature = "nvenc")]
/// `wide_capture` asks the WGC path for an FP16 scRGB pool. Without it the
/// desktop arrives as 8-bit BGRA no matter what bit depth the stream is
/// signalled as. `hdr_required` is stricter: it additionally proves that the
/// selected output is actually compositing PQ/BT.2020 before capture starts.
pub(crate) unsafe fn select_source(
    selector: &OutputSelector<'_>,
    force_wgc: bool,
    force_dda: bool,
    cursor_mode: crate::CursorCaptureMode,
    wide_capture: bool,
    hdr_required: bool,
    device_flags: D3D11_CREATE_DEVICE_FLAG,
) -> Source {
    if force_dda && wide_capture {
        log("ERROR: Desktop Duplication cannot serve an FP16 wide capture");
        let _ = crate::announce_unavailable(
            arcen_media::video::EncoderBackend::NativeNvenc,
            arcen_media::video::BackendUnavailableReason::UnsupportedDisplay,
        );
        std::process::exit(2);
    }
    if let Some(reason) = wgc_requirement(force_wgc, cursor_mode, wide_capture) {
        log(reason);
        return build_wgc(
            selector,
            cursor_mode,
            wide_capture,
            hdr_required,
            device_flags,
        );
    }
    let mut capture = Capture::new(selector, device_flags);
    let secure_desktop_waited = matches!(&capture, Err(error) if error.code() == E_ACCESSDENIED);
    if secure_desktop_waited {
        // Duplication is refused while the secure desktop is showing, and
        // right after a sign-in that is usually only for a moment. Settling
        // for WGC at once would keep a capture that may never deliver a frame
        // of the desktop that follows, so wait for it first.
        log(&format!(
            "DXGI Desktop Duplication refused; input desktop: {}; retrying for up to {} s",
            input_desktop_state(),
            SECURE_DESKTOP_WAIT.as_secs()
        ));
        let waited = Instant::now();
        while waited.elapsed() < SECURE_DESKTOP_WAIT {
            std::thread::sleep(std::time::Duration::from_millis(250));
            capture = Capture::new(selector, device_flags);
            if !matches!(&capture, Err(error) if error.code() == E_ACCESSDENIED) {
                break;
            }
        }
        if capture.is_ok() {
            log(&format!(
                "DXGI Desktop Duplication available after {} ms",
                waited.elapsed().as_millis()
            ));
        }
    }
    match capture {
        Ok(mut cap) => {
            log(&format!(
                "DXGI ready: {}x{} {} — probing frame delivery",
                cap.width,
                cap.height,
                selector.describe()
            ));
            if force_dda {
                log("capture backend: DXGI Desktop Duplication (forced via 'ddapi' arg)");
                return SourceKind::Dda {
                    capture: cap,
                    primed: None,
                }
                .into();
            }
            let (mut probe, mut dbg) = probe_dda(&mut cap);
            // Desktop Duplication that delivered only black right after the
            // Pier's temporary mode change (`ChangeDisplaySettingsEx`) can be
            // a duplication of the desktop mid-mode-set; a fresh one, taken
            // once the change settled, may show the desktop. Retried once, and
            // only then: a visible frame still has to prove DDA before it is
            // chosen, the normal path does not wait, and an output that never
            // delivers or a secure-desktop wait goes to WGC as before.
            if reprobe_black_dda(&probe, secure_desktop_waited) {
                log(&format!(
                    "DXGI delivered only black desktop images in {:.1}s (new={} black_probe={}) — \
                     re-creating the duplication once in case a display mode change was \
                     settling",
                    DDA_PROBE.as_secs_f64(),
                    dbg.0,
                    probe.black_frames()
                ));
                drop(cap);
                std::thread::sleep(DDA_REPROBE_SETTLE);
                match Capture::new(selector, device_flags) {
                    Ok(fresh) => {
                        cap = fresh;
                        let (second, second_dbg) = probe_dda(&mut cap);
                        probe = second;
                        dbg = second_dbg;
                    }
                    Err(error) => {
                        log(&format!(
                            "DXGI re-creation failed ({error:?}) — falling back to WGC"
                        ));
                        return build_wgc(
                            selector,
                            cursor_mode,
                            wide_capture,
                            hdr_required,
                            device_flags,
                        );
                    }
                }
            }
            match probe {
                DdaProbe::Visible(texture) => {
                    log(&format!(
                        "capture backend: DXGI Desktop Duplication (delivered new={} \
                         cursor={} visible_probe=true)",
                        dbg.0, dbg.2
                    ));
                    return SourceKind::Dda {
                        capture: cap,
                        primed: Some(texture),
                    }
                    .into();
                }
                DdaProbe::Unverified(texture, error) => {
                    log(&format!(
                        "DDA probe visibility check unavailable ({error}); accepting \
                         delivered desktop image"
                    ));
                    return SourceKind::Dda {
                        capture: cap,
                        primed: Some(texture),
                    }
                    .into();
                }
                DdaProbe::NotVisible { black_frames } => {
                    log(&format!(
                        "DXGI delivered no visible desktop images in {:.1}s (headless vGPU/RDP, \
                         inactive secondary, or zero-filled DDA?) — falling back to WGC (new={} \
                         black_probe={} timeouts={} cursor_only={})",
                        DDA_PROBE.as_secs_f64(),
                        dbg.0,
                        black_frames,
                        dbg.1,
                        dbg.2
                    ));
                }
            }
            drop(cap);
            build_wgc(
                selector,
                cursor_mode,
                wide_capture,
                hdr_required,
                device_flags,
            )
        }
        Err(e) => {
            log(&format!("DXGI init failed ({e:?}) — falling back to WGC"));
            // Still refused after the wait. Name the input desktop, because
            // otherwise the Deck shows black with no reason anywhere.
            if e.code() == E_ACCESSDENIED {
                log(&format!(
                    "DXGI Desktop Duplication still refused after {} s; input desktop: {}",
                    SECURE_DESKTOP_WAIT.as_secs(),
                    input_desktop_state()
                ));
            }
            build_wgc(
                selector,
                cursor_mode,
                wide_capture,
                hdr_required,
                device_flags,
            )
        }
    }
}

/// How long Desktop Duplication is given to deliver a visible desktop image
/// before capture settles for WGC.
#[cfg(feature = "nvenc")]
const DDA_PROBE: std::time::Duration = std::time::Duration::from_millis(1500);

/// The pause before the one re-created duplication of a desktop that showed
/// only black ([`reprobe_black_dda`]).
#[cfg(feature = "nvenc")]
const DDA_REPROBE_SETTLE: std::time::Duration = std::time::Duration::from_millis(250);

/// What a Desktop Duplication probe saw.
#[cfg(feature = "nvenc")]
enum DdaProbe {
    /// A frame with visible content: DDA proved itself.
    Visible(ID3D11Texture2D),
    /// A frame whose content could not be checked.
    Unverified(ID3D11Texture2D, String),
    /// No visible frame in [`DDA_PROBE`]: none, or only black ones.
    NotVisible { black_frames: u64 },
}

#[cfg(feature = "nvenc")]
impl DdaProbe {
    const fn black_frames(&self) -> u64 {
        match self {
            Self::NotVisible { black_frames } => *black_frames,
            Self::Visible(_) | Self::Unverified(..) => 0,
        }
    }
}

/// Probes a duplication for [`DDA_PROBE`]: the first frame with visible
/// content proves it, black frames do not.
#[cfg(feature = "nvenc")]
unsafe fn probe_dda(cap: &mut Capture) -> (DdaProbe, (u64, u64, u64)) {
    let device = cap.device().clone();
    let context = cap.context().clone();
    let mut primed = None;
    let mut retain_error = None;
    let mut black_frames = 0u64;
    let mut dbg = (0u64, 0u64, 0u64);
    let start = Instant::now();
    while start.elapsed() < DDA_PROBE {
        let _ = cap.acquire_into(50, &mut dbg, None, |texture| {
            match retain_texture(&device, &context, texture) {
                Ok(texture) => primed = Some(texture),
                Err(error) => retain_error = Some(error),
            }
        });
        if let Some(error) = retain_error.take() {
            log(&format!("failed to retain DDA probe frame: {error:?}"));
            break;
        }
        if let Some(texture) = primed.take() {
            match texture_has_visible_bgra_rgb(&device, &context, &texture) {
                Ok(true) => return (DdaProbe::Visible(texture), dbg),
                Ok(false) => black_frames += 1,
                Err(error) => return (DdaProbe::Unverified(texture, error), dbg),
            }
        }
    }
    (DdaProbe::NotVisible { black_frames }, dbg)
}

/// Whether a probe that found no visible frame earns one more on a fresh
/// duplication: only when it delivered frames and every one was black (a
/// desktop mid-mode-set), never after the secure-desktop wait has already
/// spent the READY budget, and never for an output that delivered nothing.
#[cfg(feature = "nvenc")]
const fn reprobe_black_dda(probe: &DdaProbe, secure_desktop_waited: bool) -> bool {
    !secure_desktop_waited && probe.black_frames() > 0
}

/// How long a refused Desktop Duplication is retried before capture settles
/// for WGC. Kept well inside the agent's ten-second READY budget.
/// How often a still desktop is re-sent, matching the Linux NVENC path.
#[cfg(feature = "nvenc")]
const IDLE_KEEPALIVE: std::time::Duration = std::time::Duration::from_secs(1);

#[cfg(feature = "nvenc")]
const SECURE_DESKTOP_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Which desktop is receiving input, as far as this session can tell.
///
/// The secure desktop (lock screen, sign-in screen, UAC prompt) belongs to
/// Winlogon and cannot be opened from a user's session, so failing to open the
/// input desktop is itself the evidence.
#[cfg(feature = "nvenc")]
fn input_desktop_state() -> String {
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, DESKTOP_CONTROL_FLAGS,
        DESKTOP_READOBJECTS, UOI_NAME,
    };
    // SAFETY: the handle is closed before returning; the name buffer outlives
    // the call and its byte length is passed.
    unsafe {
        let desktop = match OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) {
            Ok(desktop) => desktop,
            Err(error) => {
                return format!(
                    "not accessible from this session ({error}): the secure desktop is showing \
                     ({})",
                    secure_desktop_owner()
                );
            }
        };
        let mut name = [0u16; 64];
        let mut needed = 0u32;
        let read = GetUserObjectInformationW(
            windows::Win32::Foundation::HANDLE(desktop.0),
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            std::mem::size_of_val(&name) as u32,
            Some(&mut needed),
        );
        let _ = CloseDesktop(desktop);
        match read {
            Ok(()) => {
                let end = name
                    .iter()
                    .position(|&unit| unit == 0)
                    .unwrap_or(name.len());
                String::from_utf16_lossy(&name[..end])
            }
            Err(error) => format!("open but unnamed ({error})"),
        }
    }
}

/// Which secure-desktop screen this session is showing, from the process that
/// draws it: `consent.exe` is a UAC prompt, `LogonUI.exe` the lock or sign-in
/// screen. Both run in the session they cover.
#[cfg(feature = "nvenc")]
fn secure_desktop_owner() -> String {
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows::Win32::System::Threading::GetCurrentProcessId;

    // SAFETY: the snapshot handle is closed below; the entry is a correctly
    // sized out-parameter for each call.
    unsafe {
        let mut own_session = 0u32;
        if ProcessIdToSessionId(GetCurrentProcessId(), &mut own_session).is_err() {
            return "lock screen, sign-in screen or a UAC prompt".to_string();
        }
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return "lock screen, sign-in screen or a UAC prompt".to_string();
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut uac = false;
        let mut logon_ui = false;
        let mut more = Process32FirstW(snapshot, &mut entry).is_ok();
        while more {
            let end = entry
                .szExeFile
                .iter()
                .position(|&unit| unit == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
            let mut session = u32::MAX;
            if ProcessIdToSessionId(entry.th32ProcessID, &mut session).is_ok()
                && session == own_session
            {
                uac |= name.eq_ignore_ascii_case("consent.exe");
                logon_ui |= name.eq_ignore_ascii_case("LogonUI.exe");
            }
            more = Process32NextW(snapshot, &mut entry).is_ok();
        }
        let _ = windows::Win32::Foundation::CloseHandle(snapshot);
        match (uac, logon_ui) {
            (true, _) => {
                "a UAC prompt (consent.exe) is waiting for an answer in this session".into()
            }
            (false, true) => {
                "the lock or sign-in screen (LogonUI.exe) is up in this session".into()
            }
            (false, false) => {
                "neither a UAC prompt nor the lock screen was found in this session".into()
            }
        }
    }
}

#[cfg(feature = "nvenc")]
unsafe fn build_wgc(
    selector: &OutputSelector<'_>,
    cursor_mode: crate::CursorCaptureMode,
    wide_capture: bool,
    hdr_required: bool,
    device_flags: D3D11_CREATE_DEVICE_FLAG,
) -> Source {
    let found = match Capture::find_output_device(selector, device_flags) {
        Ok(found) => found,
        Err(e) => {
            log(&format!("WGC device init failed: {e:?}"));
            std::process::exit(2);
        }
    };
    log(&format!(
        "WGC bound {} -> adapter {} ({:?})",
        selector.describe(),
        found.adapter_index,
        found.adapter_name
    ));
    let output_colour = match found.output1.cast::<IDXGIOutput6>() {
        Ok(output) => match output.GetDesc1() {
            Ok(desc) => {
                log(&format!(
                    "WGC output colour: bits_per_color={} color_space={:?} min_luminance={} \
                     max_luminance={} max_full_frame_luminance={}",
                    desc.BitsPerColor,
                    desc.ColorSpace,
                    desc.MinLuminance,
                    desc.MaxLuminance,
                    desc.MaxFullFrameLuminance
                ));
                Some(desc.ColorSpace)
            }
            Err(error) => {
                log(&format!("WGC output colour query failed: {error:?}"));
                None
            }
        },
        Err(error) => {
            log(&format!(
                "WGC output has no IDXGIOutput6 colour state: {error:?}"
            ));
            None
        }
    };
    if hdr_required && output_colour != Some(DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020) {
        log(&format!(
            "ERROR: HDR capture requires DXGI RGB_FULL_G2084_NONE_P2020 output, got \
             {output_colour:?}"
        ));
        std::process::exit(2);
    }
    match crate::wgc::WgcCapture::from_device(
        found.device,
        found.context,
        found.monitor,
        cursor_mode,
        wide_capture,
    ) {
        Ok(w) => SourceKind::Wgc(w).into(),
        Err(e) => {
            log(&format!("WGC init failed: {e:?}"));
            if wide_capture {
                // Ten-bit needs this FP16 scRGB surface; the parent names
                // the display as the reason it refuses Grading or HDR.
                let _ = crate::announce_unavailable(
                    arcen_media::video::EncoderBackend::NativeNvenc,
                    arcen_media::video::BackendUnavailableReason::UnsupportedDisplay,
                );
            }
            std::process::exit(2);
        }
    }
}

/// Stage 2: fused DXGI capture + NVENC D3D11 zero-copy encode. Paces at the
/// target fps, re-encoding the last staged frame when the desktop is static
/// (small P-frames) so the stream never stalls. Writes **length-prefixed**
/// access units to stdout — each AU is `[u32 LE byte-length][Annex-B bytes]`.
/// The Python parent (`capenc_backend._read_stream_lp`) reads the 4-byte
/// length then exactly that many bytes, so one AU maps to exactly one wire
/// frame regardless of how the OS pipe chunks the reads. This replaces the
/// old raw-Annex-B + start-code-splitter contract, whose "short read = AU
/// boundary" heuristic mis-fired on Windows' small unbuffered pipe reads and
/// split a single large keyframe across many WebSocket messages (the decoder
/// then saw truncated NALs and stalled on a black frame).
#[cfg(feature = "nvenc")]
#[allow(clippy::too_many_arguments)]
unsafe fn create_nvenc_encoder(
    cap: &Source,
    codec: &str,
    color: crate::ColorSpec,
    intent: arcen_media::EncodeIntent,
    priority: arcen_media::video::MotionPriority,
    qp_map_policy: crate::qp_map::QpMapPolicy,
    fps: u32,
    max_bitrate_bps: Option<u32>,
) -> Result<crate::nvenc::Encoder, crate::nvenc::NvencInitError> {
    let sdr_white = hdr_sdr_white(cap, color);
    let source = if cap.is_wide() {
        // From the pool that was actually created, so staging and conversion
        // follow the concrete source format rather than the request. The
        // white is read first: the conversion is built with it, once.
        crate::nvenc::EncoderSource::Scrgb {
            sdr_white_nits: sdr_white.map(|white| white.nits),
        }
    } else {
        crate::nvenc::EncoderSource::Bgra8
    };
    let encoder = crate::nvenc::Encoder::new(
        cap.device(),
        cap.context(),
        cap.width(),
        cap.height(),
        codec,
        color,
        intent,
        priority,
        qp_map_policy,
        fps,
        max_bitrate_bps,
        arcen_media::video::KeyframePolicy::ON_DEMAND_ONLY,
        source,
    )?;
    if let (Some(white), Some(conversion)) = (sdr_white, encoder.wide_conversion()) {
        // What the encoder's own conversion does with the white, which its
        // shader, its CPU path and the exact tiles all run.
        let gain = conversion.white_gain();
        log(&format!(
            "HDR SDR white: host {:.0} nits (level {}) placed at {:.0} nits in the video and \
             the exact tiles, linear gain {gain:.3}",
            white.nits,
            white.level,
            white.nits * f64::from(gain)
        ));
    }
    Ok(encoder)
}

/// Where Windows composes the desktop's SDR white on an HDR output.
#[cfg(feature = "nvenc")]
#[derive(Clone, Copy)]
struct HdrSdrWhite {
    level: u32,
    nits: f64,
}

/// Reads where Windows composes SDR content on the captured HDR output, so
/// the encoder can place it at 203 nits.
///
/// Windows composes SDR content in scRGB at the output's SDR white level,
/// set by its "SDR content brightness" slider: 240 nits by default, measured
/// on the lab. The macOS Pier places the same content at BT.2408's 203 nits,
/// and a Deck should see one host's desktop as bright as another's. An
/// unreadable level leaves the frame as composed, and says so. `None` for
/// anything but an FP16 HDR capture.
#[cfg(feature = "nvenc")]
unsafe fn hdr_sdr_white(cap: &Source, color: crate::ColorSpec) -> Option<HdrSdrWhite> {
    if color.transfer != arcen_media::TransferCharacteristics::Pq || !cap.is_wide() {
        return None;
    }
    let SourceKind::Wgc(wgc) = &cap.kind else {
        return None;
    };
    match sdr_white_level(wgc.monitor()) {
        Ok(level) => {
            let Some(nits) = arcen_media::video::pq_white::windows_sdr_white_level_nits(level)
            else {
                log("HDR SDR white: Windows reported level 0; frame left as composed");
                return None;
            };
            Some(HdrSdrWhite { level, nits })
        }
        Err(error) => {
            log(&format!(
                "HDR SDR white: level unreadable ({error}); frame left as composed"
            ));
            None
        }
    }
}

/// The SDR white level Windows composes `monitor` at, as
/// `DISPLAYCONFIG_SDR_WHITE_LEVEL` states it (1000 = 80 nits).
///
/// The monitor's GDI device name is matched to an active display path's
/// source, and that path's target is asked.
#[cfg(feature = "nvenc")]
unsafe fn sdr_white_level(monitor: HMONITOR) -> Result<u32, String> {
    use windows::Win32::Devices::Display::{
        DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
        DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
        DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SDR_WHITE_LEVEL,
        DISPLAYCONFIG_SOURCE_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
    };
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if !GetMonitorInfoW(monitor, (&raw mut info).cast::<MONITORINFO>()).as_bool() {
        return Err("GetMonitorInfoW failed".to_string());
    }
    let device = decode_wide_z(&info.szDevice);

    let (mut path_count, mut mode_count) = (0u32, 0u32);
    let status =
        GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count);
    if status.is_err() {
        return Err(format!("GetDisplayConfigBufferSizes: {status:?}"));
    }
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
    let status = QueryDisplayConfig(
        QDC_ONLY_ACTIVE_PATHS,
        &mut path_count,
        paths.as_mut_ptr(),
        &mut mode_count,
        modes.as_mut_ptr(),
        None,
    );
    if status.is_err() {
        return Err(format!("QueryDisplayConfig: {status:?}"));
    }
    paths.truncate(path_count as usize);
    for path in &paths {
        let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
        source.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
        source.header.size = std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
        source.header.adapterId = path.sourceInfo.adapterId;
        source.header.id = path.sourceInfo.id;
        if DisplayConfigGetDeviceInfo(&mut source.header) != 0 {
            continue;
        }
        if !decode_wide_z(&source.viewGdiDeviceName).eq_ignore_ascii_case(&device) {
            continue;
        }
        let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL::default();
        white.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL;
        white.header.size = std::mem::size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32;
        white.header.adapterId = path.targetInfo.adapterId;
        white.header.id = path.targetInfo.id;
        let status = DisplayConfigGetDeviceInfo(&mut white.header);
        return if status == 0 {
            Ok(white.SDRWhiteLevel)
        } else {
            Err(format!("GET_SDR_WHITE_LEVEL status {status} for {device}"))
        };
    }
    Err(format!("no active display path for {device}"))
}

/// How the live NVENC loop writes its output, and whether it refines.
#[cfg(feature = "nvenc")]
struct OutputFraming {
    framed: bool,
    framed_v2: bool,
    refine: Option<arcen_media::refine::CapencRefineArgs>,
}

#[cfg(feature = "nvenc")]
unsafe fn run_encode(
    mut cap: Source,
    mut encoder: crate::nvenc::Encoder,
    codec: &str,
    fps: u32,
    color: crate::ColorSpec,
    output: OutputFraming,
    cursor_mode: crate::CursorCaptureMode,
) -> i32 {
    let OutputFraming {
        framed,
        framed_v2,
        refine: refine_args,
    } = output;
    log(&format!(
        "NVENC ready: {}x{} codec={} chroma={:?} depth={:?} range={:?} matrix={:?} \
         primaries={:?} transfer={:?} capture_format={}",
        cap.width(),
        cap.height(),
        codec,
        color.chroma,
        color.bit_depth,
        color.range,
        color.matrix,
        color.primaries,
        color.transfer,
        if cap.is_wide() {
            "R16G16B16A16Float"
        } else {
            "B8G8R8A8UIntNormalized"
        }
    ));
    // Captured before the loop borrows `cap` mutably; the variant cannot
    // change once the source is built.
    let announced_capture = cap.capture_backend();
    let announced_conversion = encoder.conversion_backend();
    let qp_damage_source = cap.qp_damage_source();
    // Exact still image (ADR 0016), only with `refine=on` on an FP16 capture.
    let mut refine = match refine_args {
        None => None,
        Some(args) if !cap.is_wide() => {
            log(&format!(
                "lossless refinement off: the capture is not FP16 (scope {:?})",
                args.scope
            ));
            None
        }
        Some(args) => {
            let dirty_regions = qp_damage_source == crate::nvenc::QpDamageSource::WgcDirtyRegions;
            let (width, height) = (cap.width(), cap.height());
            match crate::win_refine::WinRefine::start(
                &args,
                color,
                &mut encoder,
                width,
                height,
                dirty_regions,
            ) {
                Ok(mut refine) => {
                    // The floor until the Pier's link budget sets the rate.
                    refine.runtime.cap_rate(encoder.average_bitrate_bps());
                    log(&format!(
                        "lossless refinement on: scope={:?} still_ms={} max_mbps={}",
                        args.scope, args.still_ms, args.max_mbps
                    ));
                    Some(refine)
                }
                Err(error) => {
                    log(&format!("lossless refinement off: {error}"));
                    None
                }
            }
        }
    };
    let refine_uses_regions = refine
        .as_ref()
        .is_some_and(crate::win_refine::WinRefine::needs_dirty_regions);
    let refine_blocks = (cap.width() as usize).div_ceil(arcen_media::refine::BLOCK)
        * (cap.height() as usize).div_ceil(arcen_media::refine::BLOCK);
    let qp_uses_damage = matches!(
        qp_damage_source,
        crate::nvenc::QpDamageSource::DxgiRects | crate::nvenc::QpDamageSource::WgcDirtyRegions
    );
    let mut qp_external_damage = match qp_damage_source {
        _ if refine_uses_regions => {
            match arcen_keel::ExternalDamage::new(cap.width() as usize, cap.height() as usize) {
                Ok(damage) => Some(damage),
                Err(error) => {
                    log(&format!(
                        "lossless refinement dirty regions unavailable: {error}"
                    ));
                    None
                }
            }
        }
        crate::nvenc::QpDamageSource::DxgiRects | crate::nvenc::QpDamageSource::WgcDirtyRegions => {
            match arcen_keel::ExternalDamage::new(cap.width() as usize, cap.height() as usize) {
                Ok(damage) => Some(damage),
                Err(error) => {
                    log(&format!(
                        "QP map external damage disabled: capture size rejected by Keel ({error})"
                    ));
                    None
                }
            }
        }
        crate::nvenc::QpDamageSource::CpuHash | crate::nvenc::QpDamageSource::None => None,
    };
    log(&format!(
        "capture path selected: capture={} conversion_backend={}",
        announced_capture.ready_token(),
        announced_conversion.media().ready_token()
    ));
    // The exact same `color` this run's `Encoder` was constructed with (see
    // `create_nvenc_encoder`'s caller) — never a separately re-derived
    // `ColorSpec::legacy(...)` — so the READY line this builds and the
    // stream the encoder actually produces cannot disagree.
    let ready_plan = match crate::resolved_media_plan(
        arcen_media::video::EncoderBackend::NativeNvenc,
        codec,
        color,
        cap.width(),
        cap.height(),
        fps,
        cursor_mode,
    ) {
        Ok(plan) => plan,
        Err(error) => {
            log(&error);
            return 4;
        }
    };

    let control = crate::spawn_control_thread("NVENC");

    let mut stdout = std::io::stdout();
    let mut target_dt = crate::frame_interval_from_fps(fps);
    let started = Instant::now();
    let mut next = Instant::now();
    let mut first = true; // first encoded picture is a forced IDR
    let mut have_frame = false;
    let mut have_latest = false;
    // A published frame that has not yet been submitted for encode. The
    // current slot still holds it, because `write_idx` only advances inside
    // `Encoder::encode`.
    let mut fresh_pending = false;
    let mut announced_black = false;

    let mut dbg = (0u64, 0u64, 0u64); // new, timeout, cursor-only
    let mut sec = Instant::now();
    let mut enc_count = 0u64;
    let mut enc_ms_sum = 0.0f64;
    let mut enc_ms_max = 0.0f64;
    let mut stage_count = 0u64;
    let mut stage_ms_sum = 0.0f64;
    let mut stage_ms_max = 0.0f64;
    let mut dxgi_copy_ms_sum = 0.0f64;
    let mut dxgi_copy_ms_max = 0.0f64;
    let mut readback_ms_sum = 0.0f64;
    let mut readback_ms_max = 0.0f64;
    let mut conversion_ms_sum = 0.0f64;
    let mut conversion_ms_max = 0.0f64;
    let mut mirror_ms_sum = 0.0f64;
    let mut mirror_ms_max = 0.0f64;
    // Encode submissions bucketed by the frame action that produced them.
    //
    // `avg_encode_ms` mixes a freshly captured and converted frame with a
    // republished still frame and a blank startup submission, which are three
    // different costs. They are kept separate here so a hardware run can tell
    // "encoding hard motion got slower" from "the ring is idling", and the
    // legacy aggregate is still emitted unchanged for compatibility.
    let mut fresh_encode_count = 0u64;
    let mut fresh_encode_ms_sum = 0.0f64;
    let mut fresh_encode_ms_max = 0.0f64;
    let mut restaged_encode_count = 0u64;
    let mut restaged_encode_ms_sum = 0.0f64;
    let mut restaged_encode_ms_max = 0.0f64;
    let mut blank_encode_count = 0u64;
    let mut blank_encode_ms_sum = 0.0f64;
    let mut blank_encode_ms_max = 0.0f64;
    // Cost of the `latest -> next input slot` republish itself, which is a
    // whole-frame host memcpy and not part of any encode call.
    let mut restage_ms_sum = 0.0f64;
    let mut restage_ms_max = 0.0f64;
    let mut restage_copied = 0u64;
    let mut restage_skipped = 0u64;
    let mut restage_unavailable = 0u64;
    let mut raw_superseded_sum = 0u64;
    let mut dda_behind_sum = 0u64;
    let mut bytes_sum = 0u64;
    let mut encode_submitted = 0u64;
    let mut encode_skipped_no_new = 0u64;
    let mut ready_announced = false;
    let mut stream_truth = crate::StreamTruthLog::new(codec);
    // Keel decides when a submission is worth making, exactly as on Linux:
    // on a new frame, on a requested keyframe, once more to flush NVENC's
    // output queue, and otherwise once a second. Re-encoding an unchanged
    // desktop at the full frame rate spent the whole bitrate on nothing.
    let mut submission_gate = arcen_keel::SubmissionGate::new(IDLE_KEEPALIVE);
    let mut last_emit = Instant::now();
    // A wide (FP16) capture is landed when it arrives and converted only when
    // a submission is due, for the newest landing: a desktop that redraws
    // faster than the stream's rate costs one conversion per submitted
    // frame, not one per redraw (#717 R4-16). Eight-bit capture is a GPU copy
    // into the encoder's input and keeps its own path.
    let convert_at_submission = encoder.converts_at_submission();
    let mut wide_conversion = arcen_keel::ConvertAtSubmission::new();
    // Publishes the staged capture into the encoder's input: converts it
    // (wide) or maps and converts it (CPU path), with its stage timings. A
    // failed publish ends the encode, as a frame that did not convert must
    // never be announced.
    macro_rules! publish_staged {
        ($copy_ms:expr) => {{
            let publish_started = Instant::now();
            let published = match refine.as_mut() {
                Some(refine) => {
                    encoder.convert_and_publish_staging_observed(&mut |bytes, pitch| {
                        refine.observe_mapped(bytes, pitch);
                    })
                }
                None => encoder.convert_and_publish_staging(),
            };
            let stage_ms = $copy_ms + publish_started.elapsed().as_secs_f64() * 1000.0;
            stage_count += 1;
            stage_ms_sum += stage_ms;
            stage_ms_max = stage_ms_max.max(stage_ms);
            match published {
                Ok(()) => {
                    let timing = encoder.stage_timing();
                    dxgi_copy_ms_sum += timing.copy_ms;
                    dxgi_copy_ms_max = dxgi_copy_ms_max.max(timing.copy_ms);
                    readback_ms_sum += timing.readback_ms;
                    readback_ms_max = readback_ms_max.max(timing.readback_ms);
                    conversion_ms_sum += timing.conversion_ms;
                    conversion_ms_max = conversion_ms_max.max(timing.conversion_ms);
                    mirror_ms_sum += timing.mirror_ms;
                    mirror_ms_max = mirror_ms_max.max(timing.mirror_ms);
                    have_latest = true;
                }
                Err(e) => {
                    // A failed publish must not announce a new frame: the ring
                    // keeps republishing the last frame that did convert.
                    log(&format!("stage failed: {e}"));
                    return 3;
                }
            }
        }};
    }

    while !control.stop_requested() {
        if let Some(refine) = refine.as_mut() {
            // The GPU path's bounded readback, then finished tiles and
            // digests. Neither waits; at the top of the loop so an idle
            // iteration that skips its submission still drains them.
            match refine.poll(&mut encoder) {
                // Invalidations no capture will carry: submit now.
                Ok(true) => submission_gate.note_frame(),
                Ok(false) => {}
                Err(error) => {
                    log(&format!("lossless refinement readback failed: {error}"));
                    return 3;
                }
            }
            if refine.runtime.pump(&mut stdout).is_err() {
                return 0;
            }
        }
        // Drain toward the newest frame (short timeout keeps the pace tight and
        // capture latency low). Only the GPU CopyResource runs while the DXGI
        // frame is held; the CPU Map, colour conversion, NVENC write and
        // mirror copy all run after ReleaseFrame, so Desktop Duplication can
        // accumulate the next frame while this one is still being converted.
        let mut copy_error = None;
        let mut copy_ms = 0.0f64;
        if let Some(damage) = qp_external_damage.as_mut() {
            damage.reset();
        }
        let new_frame = match cap.acquire_into(2, &mut dbg, qp_external_damage.as_mut(), |tex| {
            let copy_started = Instant::now();
            let copied = encoder.copy_acquired_texture(tex);
            copy_ms = copy_started.elapsed().as_secs_f64() * 1000.0;
            if let Err(e) = copied {
                copy_error = Some(e);
            }
        }) {
            Ok(new_frame) => new_frame,
            Err(e) => {
                log(&format!("acquire error: {e:?}"));
                return 3;
            }
        };
        raw_superseded_sum = raw_superseded_sum.saturating_add(cap.take_raw_frames_superseded());
        dda_behind_sum = dda_behind_sum.saturating_add(cap.take_frames_behind());
        if let Some(e) = copy_error {
            log(&format!("stage failed: {e}"));
            return 3;
        }
        if new_frame && qp_uses_damage {
            if let Some(damage) = qp_external_damage.as_ref() {
                if let Err(error) = encoder.observe_external_damage(damage.damage_map()) {
                    crate::debug_log(&error);
                    encoder.clear_qp_observation();
                }
            }
        }
        // The DXGI frame is released by this point.
        if new_frame {
            if let Some(refine) = refine.as_mut() {
                // The GPU path's damage for this frame, before it is encoded.
                let regions: Vec<usize> = if refine_uses_regions {
                    match qp_external_damage.as_ref() {
                        Some(damage) => damage.damage_map().dirty_blocks().collect(),
                        // No accumulator: every block is suspect.
                        None => (0..refine_blocks).collect(),
                    }
                } else {
                    Vec::new()
                };
                if let Err(error) = refine.new_gpu_frame(&mut encoder, regions.into_iter()) {
                    log(&format!("lossless refinement readback failed: {error}"));
                    return 3;
                }
            }
            if convert_at_submission {
                // Landed; converted when the next submission is due.
                wide_conversion.note_capture();
            } else {
                publish_staged!(copy_ms);
            }
            have_frame = true;
            submission_gate.note_frame();
            // The encode deadline is usually still in the future when
            // a capture lands: the loop polls DXGI every ~2 ms while
            // the ring only submits every ~33 ms. Without carrying
            // this across iterations, a genuinely fresh frame would be
            // classified as a restage simply because the poll that
            // happened to coincide with the deadline was empty, and
            // `avg_fresh_encode_ms` would measure almost nothing.
            fresh_pending = true;
        }
        // Serve-black-until-content parity with the Python capture backend:
        // if no desktop present arrives within the grace window (headless VM,
        // display waking up), start encoding the blank input texture anyway so
        // the client always gets a stream. Real content takes over the moment
        // DXGI delivers a frame.
        if !have_frame && started.elapsed().as_millis() >= 1000 {
            have_frame = true;
            announced_black = true;
            submission_gate.note_frame();
            log("no desktop frame after 1s — streaming blank frames until content arrives");
        }

        let now = Instant::now();
        if now >= next {
            let idr_pending = control.idr_pending();
            let Some(submission) = submission_gate.decision(idr_pending, last_emit.elapsed())
            else {
                encode_skipped_no_new += 1;
                next += target_dt;
                if next < now {
                    next = now + target_dt;
                }
                continue;
            };
            if convert_at_submission && wide_conversion.take_for_submission() {
                // The newest landed capture, converted for this submission.
                publish_staged!(0.0);
            }
            let action = choose_frame_action(new_frame || fresh_pending, have_latest, have_frame);
            match action {
                FrameAction::NewFrameStaged | FrameAction::SubmitBlank => {}
                FrameAction::RestageLatest => {
                    let restage_started = Instant::now();
                    let restaged = encoder.restage_latest();
                    let restage_ms = restage_started.elapsed().as_secs_f64() * 1000.0;
                    restage_ms_sum += restage_ms;
                    restage_ms_max = restage_ms_max.max(restage_ms);
                    match restaged {
                        Ok(outcome) => {
                            match outcome {
                                crate::nvenc::RestageOutcome::Copied => restage_copied += 1,
                                // The slot already held exactly this frame, so
                                // the whole-frame copy was skipped. Counted
                                // separately: it means less memory traffic on
                                // a static desktop, never that a new frame was
                                // captured.
                                crate::nvenc::RestageOutcome::AlreadyCurrent => {
                                    restage_skipped += 1;
                                }
                                crate::nvenc::RestageOutcome::NoLatest => {}
                            }
                            if !outcome.is_staged() {
                                // The frame policy only asks for a restage
                                // once a frame has been published, so this is
                                // a disagreement between the loop and the
                                // encoder, not an ordinary idle frame. The
                                // slot is submitted unchanged, exactly as
                                // before, but the condition is counted instead
                                // of being invisible.
                                restage_unavailable += 1;
                            }
                        }
                        Err(e) => {
                            log(&format!("restage latest failed: {e}"));
                            return 3;
                        }
                    }
                }
                FrameAction::SkipNoNew => {
                    encode_skipped_no_new += 1;
                    next += target_dt;
                    if next < now {
                        next = now + target_dt;
                    }
                    continue;
                }
            }
            if announced_black && dbg.0 > 0 {
                announced_black = false;
                log("live desktop content flowing");
            }
            // Consume only the request observed before the cadence decision;
            // one racing in later stays pending for the next submission.
            let requested_idr = idr_pending && control.take_idr();
            let force = first || requested_idr;
            if requested_idr && !first {
                log("consuming IDR request");
                // A requested keyframe is a recovery: refinement starts a
                // new generation behind its barrier (ADR 0016 R3).
                if let Some(refine) = refine.as_mut() {
                    refine.runtime.recovery();
                }
            }
            if let Some(fps) = control.take_framerate_fps() {
                target_dt = crate::frame_interval_from_fps(fps);
                if let Err(error) = encoder.reconfigure_framerate(fps) {
                    crate::log(&format!("live framerate reconfigure failed: {error}"));
                }
            }
            if let Some(bps) = control.take_bitrate_bps() {
                if let Err(error) = encoder.reconfigure_bitrate(bps) {
                    crate::log(&format!("live bitrate reconfigure failed: {error}"));
                }
                // The refinement floor until the link budget's first rate.
                if let Some(refine) = refine.as_mut() {
                    refine.runtime.cap_rate(bps);
                }
            }
            if let Some((bps, hold)) = control.take_refine_rate() {
                // The Pier's link budget (ADR 0016 R6).
                if let Some(refine) = refine.as_mut() {
                    refine.runtime.set_link_rate(bps, hold);
                }
            }
            if let Some(refine) = refine.as_mut() {
                if control.take_refine_reset() {
                    log("lossless refinement: the Deck asked to start over");
                    refine.runtime.reset_request();
                }
                if let Some(enabled) = control.take_refine_enabled() {
                    log(&format!(
                        "lossless refinement: the Deck set enabled={enabled}"
                    ));
                    refine.runtime.set_enabled(enabled);
                }
            }
            let t0 = Instant::now();
            encode_submitted += 1;
            let encoded = encoder.encode(force);
            // Timed once, for every submission, and attributed to the action
            // that produced it — including submissions NVENC accepted without
            // returning an access unit, which the legacy aggregate below never
            // counted at all.
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            // The slot has been submitted, so whatever it held is no longer
            // pending regardless of how the submission went.
            fresh_pending = false;
            match action {
                FrameAction::NewFrameStaged => {
                    fresh_encode_count += 1;
                    fresh_encode_ms_sum += ms;
                    fresh_encode_ms_max = fresh_encode_ms_max.max(ms);
                }
                FrameAction::RestageLatest => {
                    restaged_encode_count += 1;
                    restaged_encode_ms_sum += ms;
                    restaged_encode_ms_max = restaged_encode_ms_max.max(ms);
                }
                FrameAction::SubmitBlank => {
                    blank_encode_count += 1;
                    blank_encode_ms_sum += ms;
                    blank_encode_ms_max = blank_encode_ms_max.max(ms);
                }
                // `continue`d above; kept exhaustive so a new action cannot
                // silently fall out of the split.
                FrameAction::SkipNoNew => {}
            }
            match encoded {
                Ok(out) => {
                    first = false; // the forced IDR rode on the submitted frame
                    submission_gate.on_submitted(submission, out.is_some());
                    last_emit = now;
                    if let Some(au) = out {
                        stream_truth.observe(&au);
                        if !ready_announced {
                            if au.is_empty()
                                || au.len() > crate::MAX_ACCESS_UNIT_BYTES
                                || crate::announce_ready_from_with_conversion(
                                    ready_plan,
                                    Some(announced_capture),
                                    Some(announced_conversion.media()),
                                )
                                .is_err()
                            {
                                log("could not emit READY after first in-memory NVENC access unit");
                                return 5;
                            }
                            ready_announced = true;
                        }
                        // Parent gone / pipe closed -> exit cleanly.
                        let written = match refine.as_mut() {
                            Some(refine) => refine
                                .runtime
                                .before_access_unit(&mut stdout)
                                .and_then(|()| {
                                    crate::validate_access_unit(&au, true)?;
                                    arcen_media::capenc_stream::write_record(
                                        &mut stdout,
                                        arcen_media::capenc_stream::CapencRecordKind::AccessUnit,
                                        &au,
                                    )
                                }),
                            // framed-v2 was asked for: every access unit is
                            // a tagged record, refined or not.
                            None => crate::write_access_unit_as_requested(
                                &mut stdout,
                                &au,
                                framed,
                                framed_v2,
                            ),
                        };
                        if written.is_err() {
                            return 0;
                        }
                        enc_count += 1;
                        enc_ms_sum += ms;
                        if ms > enc_ms_max {
                            enc_ms_max = ms;
                        }
                        bytes_sum += au.len() as u64;
                    }
                }
                Err(e) => {
                    log(&format!("encode error: {e}"));
                    return 5;
                }
            }
            next += target_dt;
            if next < now {
                next = now + target_dt; // we fell behind; resync the schedule
            }
        }

        if sec.elapsed().as_secs_f64() >= 1.0 {
            let qp_stats = encoder.take_qp_map_stats();
            let avg = if enc_count > 0 {
                enc_ms_sum / enc_count as f64
            } else {
                0.0
            };
            let stage_avg = if stage_count > 0 {
                stage_ms_sum / stage_count as f64
            } else {
                0.0
            };
            let readback_avg = if stage_count > 0 {
                readback_ms_sum / stage_count as f64
            } else {
                0.0
            };
            let copy_avg = if stage_count > 0 {
                dxgi_copy_ms_sum / stage_count as f64
            } else {
                0.0
            };
            let conversion_avg = if stage_count > 0 {
                conversion_ms_sum / stage_count as f64
            } else {
                0.0
            };
            let mirror_avg = if stage_count > 0 {
                mirror_ms_sum / stage_count as f64
            } else {
                0.0
            };
            let mean = |sum: f64, count: u64| if count > 0 { sum / count as f64 } else { 0.0 };
            log(&format!(
                "enc_fps={} cap_fps={} avg_stage_ms={:.2} max_stage_ms={:.2} \
                 avg_copy_ms={:.2} max_copy_ms={:.2} \
                 avg_readback_ms={:.2} max_readback_ms={:.2} avg_conversion_ms={:.2} \
                 max_conversion_ms={:.2} avg_mirror_ms={:.2} max_mirror_ms={:.2} \
                 avg_encode_ms={:.2} max_encode_ms={:.2} \
                 fresh_encode_count={} avg_fresh_encode_ms={:.2} max_fresh_encode_ms={:.2} \
                 restaged_encode_count={} avg_restaged_encode_ms={:.2} \
                 max_restaged_encode_ms={:.2} blank_encode_count={} \
                 avg_blank_encode_ms={:.2} max_blank_encode_ms={:.2} \
                 avg_restage_ms={:.2} max_restage_ms={:.2} \
                 restage_copied={} restage_skipped={} restage_unavailable={} kbps={} \
                 capture_new={} capture_empty={} raw_superseded={} encode_submitted={} \
                 encode_skipped_no_new={} timeout={} cursor_only={} pointer_updates={} \
                 capture_behind={} want_idr={} busy_ms={}",
                enc_count,
                dbg.0,
                stage_avg,
                stage_ms_max,
                copy_avg,
                dxgi_copy_ms_max,
                readback_avg,
                readback_ms_max,
                conversion_avg,
                conversion_ms_max,
                mirror_avg,
                mirror_ms_max,
                avg,
                enc_ms_max,
                fresh_encode_count,
                mean(fresh_encode_ms_sum, fresh_encode_count),
                fresh_encode_ms_max,
                restaged_encode_count,
                mean(restaged_encode_ms_sum, restaged_encode_count),
                restaged_encode_ms_max,
                blank_encode_count,
                mean(blank_encode_ms_sum, blank_encode_count),
                blank_encode_ms_max,
                mean(restage_ms_sum, restaged_encode_count),
                restage_ms_max,
                restage_copied,
                restage_skipped,
                restage_unavailable,
                bytes_sum * 8 / 1000,
                dbg.0,
                dbg.1 + dbg.2,
                raw_superseded_sum,
                encode_submitted,
                encode_skipped_no_new,
                dbg.1,
                dbg.2,
                cap.take_pointer_updates(),
                // Frames the source produced while the loop was away
                // encoding: the frame-rate governor's evidence that the
                // source outpaced the encoder.
                raw_superseded_sum.saturating_add(dda_behind_sum),
                control.idr_pending(),
                // The loop's working time: staging and conversion of every
                // captured frame, restages and every encode submission. The
                // frame-rate governor's proof that the encoder, not the
                // capture cadence, kept the rate down.
                crate::busy_ms(&[
                    stage_ms_sum,
                    restage_ms_sum,
                    fresh_encode_ms_sum,
                    restaged_encode_ms_sum,
                    blank_encode_ms_sum,
                ]),
            ));
            if convert_at_submission {
                // A line of its own, like refinement's below: the Pier
                // parses the stats line above into fixed fields.
                let counts = wide_conversion.take_counts();
                log(&format!(
                    "wide conversion stats: conversions={} capture_unconverted={}",
                    counts.converted, counts.superseded
                ));
            }
            // A line of its own: the Pier parses the stats line above into
            // fixed fields, and refinement's would be lost in it.
            if let Some(refine) = refine.as_mut() {
                log(&format!(
                    "lossless refinement stats:{}",
                    refine.log_fields()
                ));
            }
            crate::debug_log(&format!(
                "QP map stats: biased_maps={} neutral_maps={} mean_dirty_blocks={:.4}",
                qp_stats.biased_maps,
                qp_stats.neutral_maps,
                qp_stats.mean_dirty_fraction()
            ));
            enc_count = 0;
            enc_ms_sum = 0.0;
            enc_ms_max = 0.0;
            stage_count = 0;
            stage_ms_sum = 0.0;
            stage_ms_max = 0.0;
            dxgi_copy_ms_sum = 0.0;
            dxgi_copy_ms_max = 0.0;
            readback_ms_sum = 0.0;
            readback_ms_max = 0.0;
            conversion_ms_sum = 0.0;
            conversion_ms_max = 0.0;
            mirror_ms_sum = 0.0;
            mirror_ms_max = 0.0;
            fresh_encode_count = 0;
            fresh_encode_ms_sum = 0.0;
            fresh_encode_ms_max = 0.0;
            restaged_encode_count = 0;
            restaged_encode_ms_sum = 0.0;
            restaged_encode_ms_max = 0.0;
            blank_encode_count = 0;
            blank_encode_ms_sum = 0.0;
            blank_encode_ms_max = 0.0;
            restage_ms_sum = 0.0;
            restage_ms_max = 0.0;
            restage_copied = 0;
            restage_skipped = 0;
            restage_unavailable = 0;
            raw_superseded_sum = 0;
            dda_behind_sum = 0;
            bytes_sum = 0;
            encode_submitted = 0;
            encode_skipped_no_new = 0;
            dbg = (0, 0, 0);
            sec = Instant::now();
        }
    }
    log("NVENC control closed; dropping encoder before exit");
    0
}

/// Best-effort GPU name for `capenc probe-matrix`'s `environments[].host.gpu`
/// field: the first NVIDIA adapter's description if one exists, else the
/// first adapter of any vendor. Enumeration only — no device is created —
/// so this needs no `nvenc`/`mf` feature and is available even in the
/// default build, unlike an actual encoder trial.
unsafe fn first_adapter_description() -> Option<String> {
    let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
    let mut first_any: Option<String> = None;
    let mut index = 0u32;
    loop {
        let adapter: IDXGIAdapter = match factory.EnumAdapters(index) {
            Ok(adapter) => adapter,
            Err(_) => break,
        };
        index += 1;
        let Ok(description) = adapter.GetDesc() else {
            continue;
        };
        let name: String = description
            .Description
            .iter()
            .take_while(|&&character| character != 0)
            .map(|&character| char::from_u32(u32::from(character)).unwrap_or('?'))
            .collect();
        if description.VendorId == 0x10de {
            return Some(name);
        }
        first_any.get_or_insert(name);
    }
    first_any
}

/// NVENC encode hot-path self-test. Feeds NVENC a synthetic BGRA texture that
/// moves each frame (via a CPU staging texture -> CopyResource into the
/// registered input, mirroring the real DXGI->input copy), so we can validate
/// the encode + measure `stage+encode` ms and bitrate on real hardware WITHOUT
/// a live desktop (which a headless VM can't reliably present). This is the
/// number that justifies the Rust path (target: stage+encode <= 6 ms at 4K).
/// Build a D3D11 device on the exact selected output's adapter without opening
/// Desktop Duplication. Admission encoding therefore cannot silently borrow
/// another NVIDIA adapter.
#[cfg(feature = "nvenc")]
unsafe fn create_encode_device(
    selector: &OutputSelector<'_>,
) -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    let found = Capture::find_output_device(selector, CAPTURE_DEVICE_FLAGS)?;
    if found.vendor_id != 0x10de {
        return Err(windows::core::Error::new(
            E_ACCESSDENIED,
            format!(
                "selected adapter {:?} is not NVIDIA and cannot host NVENC",
                found.adapter_name
            ),
        ));
    }
    log(&format!(
        "synthetic encode device bound to {} -> adapter {} ({:?})",
        selector.describe(),
        found.adapter_index,
        found.adapter_name
    ));
    Ok((found.device, found.context))
}

/// Preserve the standalone headless self-test contract: it diagnoses the first
/// usable NVIDIA adapter without requiring an attached desktop output.
#[cfg(feature = "nvenc")]
pub(crate) unsafe fn create_headless_selftest_device(
) -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
    let mut adapter_index = 0u32;
    let mut last_error = None;
    loop {
        let adapter: IDXGIAdapter = match factory.EnumAdapters(adapter_index) {
            Ok(adapter) => adapter,
            Err(_) => break,
        };
        adapter_index += 1;
        let description = match adapter.GetDesc() {
            Ok(description) => description,
            Err(error) => {
                last_error = Some(error);
                continue;
            }
        };
        if description.VendorId != 0x10de {
            continue;
        }

        let mut device = None;
        let mut context = None;
        match D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            None,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        ) {
            Ok(()) => {
                if let (Some(device), Some(context)) = (device, context) {
                    let name: String = description
                        .Description
                        .iter()
                        .take_while(|&&character| character != 0)
                        .map(|&character| char::from_u32(character as u32).unwrap_or('?'))
                        .collect();
                    log(&format!(
                        "selftest device on NVIDIA adapter {} ({name})",
                        adapter_index - 1
                    ));
                    return Ok((device, context));
                }
                last_error = Some(windows::core::Error::new(
                    E_ACCESSDENIED,
                    "D3D11 returned no selftest device or context",
                ));
            }
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        windows::core::Error::new(E_ACCESSDENIED, "no NVIDIA adapter found for NVENC selftest")
    }))
}

#[cfg(feature = "nvenc")]
#[allow(clippy::too_many_arguments)]
unsafe fn run_selftest(
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    codec: &str,
    w: u32,
    h: u32,
    color: crate::ColorSpec,
    qp_map_policy: crate::qp_map::QpMapPolicy,
    framed: bool,
) -> i32 {
    use std::time::Duration;

    let vector_device = device.clone();
    let vector_context = context.clone();
    let vector_result = std::thread::Builder::new()
        .name("arcen-wide-shader-selftest".to_string())
        .stack_size(16 * 1024 * 1024)
        .spawn(move || unsafe {
            crate::nvenc::wide_shader_vector_selftest(&vector_device, &vector_context)
        })
        .map_err(|error| format!("spawn shader vector selftest: {error}"))
        .and_then(|handle| {
            handle
                .join()
                .map_err(|_| "shader vector selftest panicked".to_string())
                .and_then(|result| result)
        });
    match vector_result {
        Ok(errors) => log(&format!(
            "FP16 shader vectors: sdr_max_code_error={} srgb_max_code_error={} \
             hdr_max_code_error={} hdr_240_white_max_code_error={}",
            errors.sdr, errors.srgb, errors.hdr, errors.hdr_white
        )),
        Err(error) => log(&format!("FP16 shader vectors unavailable: {error}")),
    }

    let wide_source = color.bit_depth == arcen_media::BitDepth::Ten
        && color.chroma == arcen_media::ChromaSubsampling::Yuv444;
    let mut encoder = match crate::nvenc::Encoder::new(
        &device,
        &context,
        w,
        h,
        codec,
        color,
        // The selftest answers "does this format initialise and encode?", not
        // "how good does it look", so it uses the shipped default rather than
        // whatever a session happened to request.
        arcen_media::EncodeIntent::default(),
        arcen_media::video::MotionPriority::Detail,
        qp_map_policy,
        60,
        None,
        arcen_media::video::KeyframePolicy::ON_DEMAND_ONLY,
        if wide_source {
            // Windows' default SDR white, so an HDR selftest's live shader
            // check below runs a white gain other than 1.
            crate::nvenc::EncoderSource::Scrgb {
                sdr_white_nits: (color.transfer == arcen_media::TransferCharacteristics::Pq)
                    .then_some(240.0),
            }
        } else {
            crate::nvenc::EncoderSource::Bgra8
        },
    ) {
        Ok(e) => e,
        Err(e) => {
            log(&format!("NVENC init failed: {e}"));
            return 4;
        }
    };
    log(&format!(
        "NVENC selftest: {w}x{h} codec={codec} chroma={:?} depth={:?} range={:?} matrix={:?} \
         (synthetic content)",
        color.chroma, color.bit_depth, color.range, color.matrix
    ));
    match encoder.wide_shader_vector_error() {
        Ok(Some(error)) => log(&format!(
            "live FP16 shader vectors: max_code_error={error} (the encoder's own shader against \
             its conversion)"
        )),
        Ok(None) => {}
        Err(error) => log(&format!("live FP16 shader vectors unavailable: {error}")),
    }

    // CPU-writable staging texture; mutate it each frame then CopyResource into
    // the encoder's registered input (same GPU copy the live path does).
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: if wide_source {
            DXGI_FORMAT_R16G16B16A16_FLOAT
        } else {
            DXGI_FORMAT_B8G8R8A8_UNORM
        },
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
    };
    let mut staging: Option<ID3D11Texture2D> = None;
    if let Err(e) = device.CreateTexture2D(&desc, None, Some(&mut staging)) {
        log(&format!("CreateTexture2D(staging): {e:?}"));
        return 6;
    }
    let staging = staging.expect("staging texture");
    let staging_res: ID3D11Resource = staging.cast().expect("staging as resource");

    let mut stdout = std::io::stdout();
    let mut target_dt = Duration::from_micros(16_666); // cap at 60 fps
    let mut next = Instant::now();
    let mut frame: u32 = 0;
    let mut sec = Instant::now();
    let (mut cnt, mut ms_sum, mut ms_max, mut bytes) = (0u64, 0.0f64, 0.0f64, 0u64);
    let mut stream_truth = crate::StreamTruthLog::new(codec);

    loop {
        // Paint synthetic moving content into the staging texture.
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        if context
            .Map(&staging_res, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))
            .is_ok()
        {
            // Realistic desktop model: a STATIC gradient background (encodes to
            // near-zero residual after the first frame) plus one moving block —
            // like a cursor/window dragging over a mostly-static UI. Set
            // CAPENC_FULLCHURN=1 to force worst-case full-frame churn instead.
            let full_churn = std::env::var_os("CAPENC_FULLCHURN").is_some();
            let base = mapped.pData as *mut u8;
            let pitch = mapped.RowPitch as usize;
            let (bw, bh) = (320usize, 320usize);
            let bx = ((frame * 7) as usize) % (w as usize - bw);
            let by = ((frame * 3) as usize) % (h as usize - bh);
            for y in 0..h as usize {
                let in_block_y = y >= by && y < by + bh;
                if wide_source {
                    let row = base.add(y * pitch) as *mut u16;
                    let rs = std::slice::from_raw_parts_mut(row, w as usize * 4);
                    for x in 0..w as usize {
                        let pixel = &mut rs[x * 4..x * 4 + 4];
                        let (r, g, b) = if in_block_y && x >= bx && x < bx + bw {
                            (1.0, 1.0, 1.0)
                        } else {
                            let r = ((x as f32 / w.max(1) as f32)
                                + if full_churn {
                                    frame as f32 / 255.0
                                } else {
                                    0.0
                                })
                            .fract();
                            let g = y as f32 / h.max(1) as f32;
                            let b = ((x ^ y) & 0xff) as f32 / 255.0;
                            (r, g, b)
                        };
                        pixel[0] = crate::nvenc::f32_to_half_bits(r);
                        pixel[1] = crate::nvenc::f32_to_half_bits(g);
                        pixel[2] = crate::nvenc::f32_to_half_bits(b);
                        pixel[3] = crate::nvenc::f32_to_half_bits(1.0);
                    }
                } else {
                    let row = base.add(y * pitch) as *mut u32;
                    let rs = std::slice::from_raw_parts_mut(row, w as usize);
                    let g = if full_churn {
                        ((y as u32 + frame) & 0xFF) << 8
                    } else {
                        ((y as u32) & 0xFF) << 8
                    };
                    for (x, pixel) in rs.iter_mut().enumerate() {
                        if in_block_y && x >= bx && x < bx + bw {
                            *pixel = 0xFFFF_FFFF; // bright moving block
                            continue;
                        }
                        let b = if full_churn {
                            (x as u32 + frame) & 0xFF
                        } else {
                            (x as u32) & 0xFF
                        };
                        let r = ((x as u32 ^ y as u32) & 0xFF) << 16;
                        *pixel = 0xFF00_0000 | r | g | b;
                    }
                }
            }
            context.Unmap(&staging_res, 0);
        }

        // Hot-path under test: GPU copy into the registered input + NVENC encode.
        let t0 = Instant::now();
        if let Err(e) = encoder.stage(&staging) {
            log(&format!("stage: {e}"));
            return 7;
        }
        match encoder.encode(frame == 0) {
            Ok(out) => {
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                if let Some(au) = out {
                    stream_truth.observe(&au);
                    if crate::write_access_unit(&mut stdout, &au, framed).is_err() {
                        return 0;
                    }
                    cnt += 1;
                    ms_sum += ms;
                    if ms > ms_max {
                        ms_max = ms;
                    }
                    bytes += au.len() as u64;
                }
            }
            Err(e) => {
                log(&format!("encode: {e}"));
                return 5;
            }
        }
        frame = frame.wrapping_add(1);

        if sec.elapsed().as_secs_f64() >= 1.0 {
            let avg = if cnt > 0 { ms_sum / cnt as f64 } else { 0.0 };
            log(&format!(
                "SELFTEST enc/s={cnt} stage+encode avg_ms={avg:.2} max_ms={ms_max:.2} mbps={:.1}",
                (bytes * 8) as f64 / 1_000_000.0
            ));
            cnt = 0;
            ms_sum = 0.0;
            ms_max = 0.0;
            bytes = 0;
            sec = Instant::now();
        }

        // Pace to <= 60 fps so enc/s reflects a sustainable rate.
        let now = Instant::now();
        if now < next {
            std::thread::sleep(next - now);
        }
        next += target_dt;
        if next < now {
            next = now + target_dt;
        }
    }
}

#[cfg(feature = "nvenc")]
unsafe fn run_admission_probe(
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    codec: &str,
    color: crate::ColorSpec,
    qp_map_policy: crate::qp_map::QpMapPolicy,
    fps: u32,
    options: &crate::admission_probe::AdmissionProbeOptions,
) -> i32 {
    let mut encoder = match crate::nvenc::Encoder::new(
        &device,
        &context,
        options.width,
        options.height,
        codec,
        color,
        // An admission probe asks whether the format initialises at all.
        arcen_media::EncodeIntent::default(),
        arcen_media::video::MotionPriority::Detail,
        qp_map_policy,
        fps,
        None,
        arcen_media::video::KeyframePolicy::ON_DEMAND_ONLY,
        crate::nvenc::EncoderSource::Bgra8,
    ) {
        Ok(encoder) => encoder,
        Err(error) => {
            log(&format!("admission probe NVENC init failed: {error}"));
            return 4;
        }
    };
    let desc = D3D11_TEXTURE2D_DESC {
        Width: options.width,
        Height: options.height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
    };
    let mut staging = None;
    if let Err(error) = device.CreateTexture2D(&desc, None, Some(&mut staging)) {
        log(&format!(
            "admission probe CreateTexture2D(staging): {error:?}"
        ));
        return 6;
    }
    let staging = staging.expect("admission staging texture");
    let staging_resource: ID3D11Resource = staging.cast().expect("admission staging resource");
    let mut frame = 0u32;
    let result =
        crate::admission_probe::run_probe_loop(options, std::io::stdout().lock(), |input| {
            frame = frame.wrapping_add(1);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context
                .Map(&staging_resource, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))
                .map_err(|error| format!("admission probe map: {error:?}"))?;
            let changed_rows = if input.kind == arcen_media::RepresentativeFrameKind::FullMotion {
                options.height as usize
            } else {
                (options.height as usize)
                    .saturating_mul(usize::from(input.dirty_ratio.basis_points()))
                    .div_ceil(10_000)
                    .max(1)
            };
            let pitch = mapped.RowPitch as usize;
            let width = options.width as usize;
            let base = mapped.pData.cast::<u8>();
            for y in 0..changed_rows {
                let row = std::slice::from_raw_parts_mut(base.add(y * pitch).cast::<u32>(), width);
                for (x, pixel) in row.iter_mut().enumerate() {
                    *pixel = 0xff00_0000
                        | ((frame.wrapping_add(x as u32) & 0xff) << 16)
                        | ((frame.wrapping_add(y as u32) & 0xff) << 8)
                        | (frame & 0xff);
                }
            }
            context.Unmap(&staging_resource, 0);
            let started = Instant::now();
            encoder
                .stage(&staging)
                .map_err(|error| format!("admission probe stage: {error}"))?;
            let output = encoder
                .encode(input.force_idr)
                .map_err(|error| format!("admission probe encode: {error}"))?;
            Ok(crate::admission_probe::ProbeEncodeResult {
                encode_latency: started.elapsed(),
                delivered: output.is_some(),
            })
        });
    match result {
        Ok(()) => 0,
        Err(error) => {
            log(&format!("admission probe failed: {error}"));
            5
        }
    }
}

/// Stage 1: capture-only measurement loop (no NVENC feature). Proves the DXGI
/// path delivers live textures; reports new/timeout/cursor-only + fps.
#[cfg(not(feature = "nvenc"))]
fn run_capture_only(mut cap: Capture) -> ! {
    let mut frames = 0u64;
    let mut last_fmt = None;
    let mut last = Instant::now();
    let mut dbg = (0u64, 0u64, 0u64); // new, timeout, cursor-only
    loop {
        match unsafe { cap.acquire(1000, &mut dbg) } {
            Ok(Some(tex)) => {
                let mut desc: D3D11_TEXTURE2D_DESC = Default::default();
                unsafe { tex.GetDesc(&mut desc) };
                frames += 1;
                last_fmt = Some((desc.Format, desc.Width, desc.Height));
            }
            Ok(None) => {}
            Err(e) => {
                log(&format!("acquire error: {e:?}"));
                std::process::exit(3);
            }
        }
        if last.elapsed().as_secs_f64() >= 1.0 {
            log(&format!(
                "new={} timeout={} cursor_only={} total_frames={} last_fmt={:?}",
                dbg.0, dbg.1, dbg.2, frames, last_fmt
            ));
            dbg = (0, 0, 0);
            last = Instant::now();
        }
    }
}

/// Enumerate every DXGI adapter + output, report AttachedToDesktop /
/// DesktopCoordinates, and for each desktop-attached output build a device on
/// its OWN adapter, duplicate, and poll AcquireNextFrame for ~2s to see whether
/// that specific head actually DELIVERS frames. Diagnostic for headless / vGPU
/// hosts where DuplicateOutput succeeds but AcquireNextFrame times out forever.
unsafe fn enum_and_probe() {
    let factory: IDXGIFactory1 = match CreateDXGIFactory1() {
        Ok(f) => f,
        Err(e) => {
            log(&format!("enumouts: CreateDXGIFactory1 failed: {e:?}"));
            return;
        }
    };
    let mut ai = 0u32;
    loop {
        let adapter: IDXGIAdapter = match factory.EnumAdapters(ai) {
            Ok(a) => a,
            Err(_) => break,
        };
        let adesc = adapter.GetDesc().unwrap_or_default();
        let aname = String::from_utf16_lossy(&adesc.Description)
            .trim_end_matches('\u{0}')
            .to_string();
        log(&format!(
            "adapter {ai}: '{aname}' vendor=0x{:04X} device=0x{:04X}",
            adesc.VendorId, adesc.DeviceId
        ));
        let mut oi = 0u32;
        loop {
            let output = match adapter.EnumOutputs(oi) {
                Ok(o) => o,
                Err(_) => break,
            };
            let odesc = match output.GetDesc() {
                Ok(d) => d,
                Err(e) => {
                    log(&format!("  output {oi}: GetDesc failed: {e:?}"));
                    oi += 1;
                    continue;
                }
            };
            let r = odesc.DesktopCoordinates;
            let attached = odesc.AttachedToDesktop.as_bool();
            log(&format!(
                "  output {oi}: attached={attached} rect=({},{})-({},{}) rot={}",
                r.left, r.top, r.right, r.bottom, odesc.Rotation.0
            ));
            oi += 1;
            if !attached {
                continue;
            }
            let output1: IDXGIOutput1 = match output.cast() {
                Ok(o) => o,
                Err(e) => {
                    log(&format!("    cast IDXGIOutput1 failed: {e:?}"));
                    continue;
                }
            };
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            if let Err(e) = D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            ) {
                log(&format!("    D3D11CreateDevice failed: {e:?}"));
                continue;
            }
            let device = device.unwrap();
            let dupl = match output1.DuplicateOutput(&device) {
                Ok(d) => d,
                Err(e) => {
                    log(&format!("    DuplicateOutput failed: {e:?}"));
                    continue;
                }
            };
            let (mut new_n, mut to_n, mut cur_n) = (0u64, 0u64, 0u64);
            let start = Instant::now();
            while start.elapsed().as_secs_f64() < 2.0 {
                let mut info: DXGI_OUTDUPL_FRAME_INFO = Default::default();
                let mut resource: Option<IDXGIResource> = None;
                match dupl.AcquireNextFrame(200, &mut info, &mut resource) {
                    Ok(()) => {
                        if info.AccumulatedFrames > 0 || info.LastPresentTime != 0 {
                            new_n += 1;
                        } else {
                            cur_n += 1;
                        }
                        let _ = dupl.ReleaseFrame();
                    }
                    Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => to_n += 1,
                    Err(e) => {
                        log(&format!("    AcquireNextFrame error: {e:?}"));
                        break;
                    }
                }
            }
            log(&format!(
                "    PROBE 2s: new={new_n} cursor_only={cur_n} timeout={to_n} -> {}",
                if new_n > 0 {
                    "DELIVERS FRAMES"
                } else {
                    "NO FRAMES"
                }
            ));
        }
        ai += 1;
    }
    log("enumouts: done");
}

/// Fixed geometry for every `capenc probe-matrix` trial. The matrix probes
/// *whether a combination initialises*, not performance at a particular
/// resolution, so a modest, fast-to-encode size keeps an 11-row matrix (two
/// backends each) a few seconds of wall time rather than minutes.
const PROBE_WIDTH: u32 = 1920;
const PROBE_HEIGHT: u32 = 1080;

/// The `ColorSpec` one probe-matrix row resolves to, via the *exact* same
/// `crate::requested_color` function every real run entry point now calls —
/// not `ColorSpec::from_variant(row)` directly. Bypassing `requested_color`
/// here would mean the probe could report a row as `ok` when the real
/// argv-parsing path it is meant to stand in for was never actually
/// exercised; routing through it here means a bug in that shared resolution
/// function shows up as a probe-matrix failure too, not only in a live run.
/// `row.id()` always round-trips through `VideoVariant::from_id` (enforced
/// by `arcen_media::video::variant`'s own tests), so this cannot fail.
fn variant_color(row: arcen_media::video::VideoVariant) -> crate::ColorSpec {
    crate::requested_color(&[format!("variant={}", row.id())], false)
        .expect("a PROBE_MATRIX row's own id always round-trips")
}

/// `capenc probe-matrix [--output <path>]`: walks every row of
/// `arcen_media::video::PROBE_MATRIX`, attempts a real encoder
/// initialisation (NVENC, plus Media Foundation where compiled in) for each,
/// and prints (or writes) the JSON report `crate::probe_matrix` renders. See
/// that module's doc for the full output contract and rationale — this
/// function only supplies the real, GPU-touching per-backend trials, kept
/// out of `probe_matrix.rs` so that module stays unit-testable without a
/// device.
///
/// Never fails the whole run because one row could not initialise — a
/// failing row is itself the finding — so this returns `0` once every row
/// has been attempted; only an unwritable `--output` path exits non-zero.
fn run_probe_matrix_subcommand(args: &[String]) -> i32 {
    // `--roundtrip-pattern`/`--roundtrip-output-dir`: see `probe_matrix.rs`'s
    // module doc. Parsed up front so a typo'd pattern token or a
    // half-given pair of flags is reported and exits non-zero rather than
    // silently skipping the round-trip sources the caller asked for.
    let roundtrip = match crate::probe_matrix::parse_roundtrip_request(args) {
        Ok(roundtrip) => roundtrip,
        Err(error) => {
            log(&format!("probe-matrix: {error}"));
            return 2;
        }
    };

    let host = crate::probe_matrix::HostInfo {
        os: std::env::consts::OS.to_string(),
        gpu: unsafe { first_adapter_description() }.unwrap_or_default(),
        driver_version: String::new(),
        nvenc_generation: String::new(),
    };
    let environment = crate::probe_matrix::EnvironmentInfo::new(host);

    // The trial device (or, without the `nvenc` feature, a unit placeholder
    // `nvenc_attempt_for_row`'s other definition ignores) is created once and
    // reused across every row: only the NVENC *session* — `Encoder::new`,
    // called fresh per row below — needs to be independent per trial.
    #[cfg(feature = "nvenc")]
    let nvenc_device = unsafe { create_headless_selftest_device() };
    #[cfg(feature = "nvenc")]
    if let Err(error) = &nvenc_device {
        log(&format!(
            "probe-matrix: no NVIDIA adapter available for NVENC trials: {error:?}"
        ));
    }
    #[cfg(not(feature = "nvenc"))]
    let nvenc_device = ();

    if let Some(request) = &roundtrip {
        log(&format!(
            "probe-matrix: also writing round-trip sources for pattern `{}` to {} (NVENC only \
             -- see write_roundtrip_bitstream_for_row's doc)",
            request.pattern.token(),
            request.output_dir.display(),
        ));
    }

    let report = crate::probe_matrix::build_report(environment, |row| {
        let nvenc_outcome = nvenc_attempt_for_row(&nvenc_device, row);
        if let Some(request) = &roundtrip {
            if let Err(error) = write_roundtrip_bitstream_for_row(&nvenc_device, row, request) {
                log(&format!(
                    "probe-matrix: round-trip source for `{}` was not written: {error}",
                    row.id()
                ));
            }
        }
        vec![("NVENC", nvenc_outcome), ("MF", mf_attempt_for_row(row))]
    });

    let json = report.render();
    match crate::probe_matrix::output_path_from_args(args) {
        Some(path) => match std::fs::write(&path, &json) {
            Ok(()) => {
                println!("probe-matrix: wrote {}", path.display());
                0
            }
            Err(error) => {
                log(&format!(
                    "probe-matrix: failed to write {}: {error}",
                    path.display()
                ));
                2
            }
        },
        None => {
            println!("{json}");
            0
        }
    }
}

/// One backend's real trial for one row, with the `nvenc` feature compiled
/// in: a fresh `Encoder::new` per row (see the module doc on `PixelFormat`
/// for why this is never a reconfigure of a shared session), classified via
/// `NvencInitError::unavailable_reason` into the three outcomes
/// `crate::probe_matrix` understands, then (on success) a short measurement
/// burst via `run_probe_burst`.
#[cfg(feature = "nvenc")]
fn nvenc_attempt_for_row(
    device: &windows::core::Result<(ID3D11Device, ID3D11DeviceContext)>,
    row: arcen_media::video::VideoVariant,
) -> crate::probe_matrix::EncoderAttemptOutcome {
    use crate::probe_matrix::EncoderAttemptOutcome;

    let (device, context) = match device {
        Ok(pair) => pair,
        Err(error) => {
            return EncoderAttemptOutcome::Failed {
                detail: format!("no NVIDIA adapter available for a trial device: {error:?}"),
            };
        }
    };
    let codec_token = row.video.codec.token();
    let color = variant_color(row);
    let mut encoder = match unsafe {
        crate::nvenc::Encoder::new(
            device,
            context,
            PROBE_WIDTH,
            PROBE_HEIGHT,
            codec_token,
            color,
            // The matrix probes which colour formats encode, not how well.
            arcen_media::EncodeIntent::default(),
            arcen_media::video::MotionPriority::Detail,
            crate::qp_map::QpMapPolicy::Off,
            60,
            None,
            arcen_media::video::KeyframePolicy::ON_DEMAND_ONLY,
            crate::nvenc::EncoderSource::Bgra8,
        )
    } {
        Ok(encoder) => encoder,
        Err(error) => {
            let detail = error.to_string();
            return match error.unavailable_reason() {
                Some(arcen_media::video::BackendUnavailableReason::UnsupportedConfiguration) => {
                    EncoderAttemptOutcome::Unsupported { detail }
                }
                _ => EncoderAttemptOutcome::Failed { detail },
            };
        }
    };
    match unsafe { run_probe_burst(device, context, &mut encoder) } {
        Ok(burst) => EncoderAttemptOutcome::Ok {
            sustained_fps: Some(burst.fps),
            bitrate_mbps: Some(burst.bitrate_mbps),
            note: burst.note,
        },
        // `NvEncInitializeEncoder` itself already succeeded by this point —
        // that is the finding this subcommand exists to make, so a burst
        // failure downgrades only the measurement, never the verdict.
        Err(error) => EncoderAttemptOutcome::Ok {
            sustained_fps: None,
            bitrate_mbps: None,
            note: format!("init succeeded but the measurement burst failed: {error}"),
        },
    }
}

/// Without the `nvenc` feature there is no encoder to trial at all.
#[cfg(not(feature = "nvenc"))]
fn nvenc_attempt_for_row(
    _device: &(),
    _row: arcen_media::video::VideoVariant,
) -> crate::probe_matrix::EncoderAttemptOutcome {
    crate::probe_matrix::EncoderAttemptOutcome::NotCompiled {
        detail: "capenc was built without --features nvenc".to_string(),
    }
}

/// One post-init measurement burst's results: real, measured (not
/// requested) fps and bitrate over a short synthetic run, plus whatever else
/// is worth keeping in `notes` (see `run_probe_burst`).
#[cfg(feature = "nvenc")]
struct ProbeBurst {
    fps: f64,
    bitrate_mbps: f64,
    note: String,
}

/// Frames submitted per row's measurement burst: comfortably more than
/// `nvenc.rs`'s two-deep pipeline (`DEPTH`), so "no access unit produced" is
/// a real finding about the row rather than an artefact of a burst too short
/// to drain the pipeline.
#[cfg(feature = "nvenc")]
const PROBE_BURST_FRAMES: u32 = 32;

/// Feeds `encoder` a `PROBE_BURST_FRAMES`-frame synthetic burst as fast as
/// possible (not real-time-paced — see the returned note) and measures the
/// resulting fps/bitrate, mirroring `run_selftest`'s own synthetic-content
/// approach (a CPU-writable staging texture, painted then handed to
/// `Encoder::stage`) but bounded instead of run forever.
#[cfg(feature = "nvenc")]
unsafe fn run_probe_burst(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    encoder: &mut crate::nvenc::Encoder,
) -> Result<ProbeBurst, String> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: PROBE_WIDTH,
        Height: PROBE_HEIGHT,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
    };
    let mut staging: Option<ID3D11Texture2D> = None;
    device
        .CreateTexture2D(&desc, None, Some(&mut staging))
        .map_err(|error| format!("probe burst CreateTexture2D(staging): {error:?}"))?;
    let staging = staging.ok_or_else(|| "probe burst staging texture null".to_string())?;
    let staging_res: ID3D11Resource = staging
        .cast()
        .map_err(|error| format!("probe burst staging as resource: {error:?}"))?;

    let mut produced_frames = 0u32;
    let mut produced_bytes = 0u64;
    let mut first_au_frame = None;
    let start = Instant::now();
    for frame in 0..PROBE_BURST_FRAMES {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        if context
            .Map(&staging_res, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))
            .is_ok()
        {
            // Cheap synthetic content: a moving gradient. Enough for a real
            // encode + a non-trivial (non all-zero) access unit; the actual
            // pixels are irrelevant to the finding this burst measures.
            let base = mapped.pData.cast::<u8>();
            let pitch = mapped.RowPitch as usize;
            for y in 0..PROBE_HEIGHT as usize {
                let row_ptr = base.add(y * pitch).cast::<u32>();
                let row_pixels = std::slice::from_raw_parts_mut(row_ptr, PROBE_WIDTH as usize);
                for (x, pixel) in row_pixels.iter_mut().enumerate() {
                    let moves = ((x as u32 + frame * 4) & 0xFF) << 8;
                    let vertical = (y as u32 & 0xFF) << 16;
                    *pixel = 0xFF00_0000 | vertical | moves | ((x as u32 ^ y as u32) & 0xFF);
                }
            }
            context.Unmap(&staging_res, 0);
        }

        encoder
            .stage(&staging)
            .map_err(|error| format!("probe burst stage: {error}"))?;
        if let Some(access_unit) = encoder
            .encode(frame == 0)
            .map_err(|error| format!("probe burst encode: {error}"))?
        {
            produced_frames += 1;
            produced_bytes += access_unit.len() as u64;
            first_au_frame.get_or_insert(frame);
        }
    }
    let elapsed = start.elapsed().as_secs_f64().max(f64::EPSILON);
    let fps = f64::from(produced_frames) / elapsed;
    let bitrate_mbps = (produced_bytes as f64 * 8.0 / 1_000_000.0) / elapsed;
    let note = match first_au_frame {
        Some(index) => format!(
            "first access unit at burst frame {index}; {produced_frames}/{PROBE_BURST_FRAMES} \
             frames produced an access unit over a {PROBE_BURST_FRAMES}-frame back-to-back burst \
             at {PROBE_WIDTH}x{PROBE_HEIGHT} (measured, not real-time-paced -- not a sustained \
             playback figure)"
        ),
        None => format!(
            "encoder accepted every frame but produced no access unit within a \
             {PROBE_BURST_FRAMES}-frame burst"
        ),
    };
    Ok(ProbeBurst {
        fps,
        bitrate_mbps,
        note,
    })
}

/// Writes one row's real round-trip colour source: encodes `request.pattern`
/// through a fresh NVENC session for `row`'s format and writes the resulting
/// bitstream (plus the shared metadata file) via
/// `crate::probe_matrix::write_roundtrip_outputs`.
///
/// NVENC only, deliberately: this is the encoder the product's colour work
/// targets (`hevc-444-10-full-bt709`, the row this whole harness exists to
/// measure, has no Media Foundation path at all), and folding MF in too
/// would double the surface here for a codec (H.264) the round-trip
/// harness does not need to prove. Rows this harness doesn't cover (H.264,
/// and AV1 -- which now has a real NVENC encode path, see `nvenc.rs`, but
/// is not the row this harness exists to prove) are refused with the same
/// message shape `probe_one_row` uses for a codec with no encoder at all.
///
/// # Errors
///
/// Returns a description of whatever step failed (no adapter, encoder
/// init, encode, or the final file write) rather than panicking -- the
/// caller logs this and continues with the next row, exactly like every
/// other per-row trial in this module.
#[cfg(feature = "nvenc")]
fn write_roundtrip_bitstream_for_row(
    device: &windows::core::Result<(ID3D11Device, ID3D11DeviceContext)>,
    row: arcen_media::video::VideoVariant,
    request: &crate::probe_matrix::RoundtripRequest,
) -> Result<(), String> {
    if !matches!(
        row.video.codec,
        arcen_media::VideoCodec::H264 | arcen_media::VideoCodec::H265
    ) {
        return Err(format!(
            "{:?} is not a row this round-trip harness proves (scoped to the HEVC 4:4:4 \
             10-bit flagship row); see write_roundtrip_bitstream_for_row's doc",
            row.video.codec
        ));
    }
    let (device, context) = device
        .as_ref()
        .map_err(|error| format!("no NVIDIA adapter available for a trial device: {error:?}"))?;
    let codec_token = row.video.codec.token();
    let color = variant_color(row);
    let mut encoder = unsafe {
        crate::nvenc::Encoder::new(
            device,
            context,
            PROBE_WIDTH,
            PROBE_HEIGHT,
            codec_token,
            color,
            // The matrix probes which colour formats encode, not how well.
            arcen_media::EncodeIntent::default(),
            arcen_media::video::MotionPriority::Detail,
            crate::qp_map::QpMapPolicy::Off,
            60,
            None,
            arcen_media::video::KeyframePolicy::ON_DEMAND_ONLY,
            crate::nvenc::EncoderSource::Bgra8,
        )
    }
    .map_err(|error| format!("Encoder::new: {error}"))?;
    let bitstream = unsafe {
        encode_pattern_frame(
            device,
            context,
            &mut encoder,
            request.pattern,
            PROBE_WIDTH,
            PROBE_HEIGHT,
        )
    }?;
    crate::probe_matrix::write_roundtrip_outputs(
        request,
        PROBE_WIDTH,
        PROBE_HEIGHT,
        row,
        &bitstream,
    )
    .map_err(|error| format!("writing round-trip outputs: {error}"))
}

/// Without the `nvenc` feature there is no encoder to produce a round-trip
/// source with at all.
#[cfg(not(feature = "nvenc"))]
fn write_roundtrip_bitstream_for_row(
    _device: &(),
    _row: arcen_media::video::VideoVariant,
    _request: &crate::probe_matrix::RoundtripRequest,
) -> Result<(), String> {
    Err(
        "capenc was built without --features nvenc, so no real encoder is available to \
         produce a round-trip source"
            .to_string(),
    )
}

/// Encodes one deterministic [`arcen_media::test_pattern::TestPattern`]
/// frame through `encoder` as a real trial and returns the first coded
/// access unit produced.
///
/// `TestPattern` is a pure function of `(column, row, width, height)` (see
/// that module's doc), so only this access unit -- never the reference
/// pixels themselves -- needs to reach the Deck side: it regenerates the
/// identical reference locally from the pattern token and geometry recorded
/// in `roundtrip-meta.json`.
///
/// Every submission forces an IDR. Content is identical frame to frame, so
/// there is no meaningful inter-frame prediction to exercise here, and
/// forcing every frame keeps whichever access unit comes back self-contained
/// (parameter sets plus one complete intra picture) regardless of which
/// submission the encoder's internal pipeline latency happens to flush it
/// on -- mirroring [`run_probe_burst`]'s staging-texture technique, but
/// painting the chosen pattern instead of a synthetic gradient, and
/// stopping as soon as one access unit is produced rather than measuring a
/// whole burst.
///
/// # Errors
///
/// Returns a description of whatever D3D11/NVENC call failed, or (if no
/// access unit was produced within [`ROUNDTRIP_MAX_ATTEMPTS`] submissions) a
/// description of that too.
#[cfg(feature = "nvenc")]
unsafe fn encode_pattern_frame(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    encoder: &mut crate::nvenc::Encoder,
    pattern: arcen_media::test_pattern::TestPattern,
    width: u32,
    height: u32,
) -> Result<Vec<u8>, String> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
    };
    let mut staging: Option<ID3D11Texture2D> = None;
    device
        .CreateTexture2D(&desc, None, Some(&mut staging))
        .map_err(|error| format!("round-trip CreateTexture2D(staging): {error:?}"))?;
    let staging = staging.ok_or_else(|| "round-trip staging texture null".to_string())?;
    let staging_res: ID3D11Resource = staging
        .cast()
        .map_err(|error| format!("round-trip staging as resource: {error:?}"))?;

    // Rendered once: `TestPattern` is a pure function, so the same BGRA
    // bytes are re-uploaded verbatim on every attempt below, matching the
    // BGRA byte order `DXGI_FORMAT_B8G8R8A8_UNORM` expects exactly (`[b, g,
    // r, a]` per pixel), so no conversion is needed before upload.
    let pixels = pattern.render_bgra(width as usize, height as usize);
    let row_bytes = width as usize * 4;

    for _attempt in 0..ROUNDTRIP_MAX_ATTEMPTS {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context
            .Map(&staging_res, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))
            .map_err(|error| format!("round-trip Map: {error:?}"))?;
        let base = mapped.pData.cast::<u8>();
        let pitch = mapped.RowPitch as usize;
        for y in 0..height as usize {
            let row_ptr = base.add(y * pitch);
            let src = &pixels[y * row_bytes..(y + 1) * row_bytes];
            std::ptr::copy_nonoverlapping(src.as_ptr(), row_ptr, src.len());
        }
        context.Unmap(&staging_res, 0);

        encoder
            .stage(&staging)
            .map_err(|error| format!("round-trip stage: {error}"))?;
        // Force an IDR on every submission -- see this function's doc.
        if let Some(access_unit) = encoder
            .encode(true)
            .map_err(|error| format!("round-trip encode: {error}"))?
        {
            return Ok(access_unit);
        }
    }
    Err(format!(
        "encoder accepted every frame but produced no access unit within \
         {ROUNDTRIP_MAX_ATTEMPTS} attempts"
    ))
}

/// Comfortably more than `nvenc.rs`'s two-deep pipeline (`DEPTH`), same
/// reasoning as [`PROBE_BURST_FRAMES`]: "no access unit produced" should be
/// a real finding about a row, not an artefact of giving up too early.
#[cfg(feature = "nvenc")]
const ROUNDTRIP_MAX_ATTEMPTS: u32 = 8;

/// The Media Foundation hardware encoder's (Alpha) real trial for one row:
/// an encode on the first output's adapter, proven by the stream's own SPS.
#[cfg(feature = "mf-hw")]
fn mf_attempt_for_row(
    row: arcen_media::video::VideoVariant,
) -> crate::probe_matrix::EncoderAttemptOutcome {
    crate::win_mf_hw::probe_matrix_attempt(row, variant_color(row), PROBE_WIDTH, PROBE_HEIGHT)
}

/// Without the `mf-hw` feature there is no Media Foundation encoder to trial.
#[cfg(not(feature = "mf-hw"))]
fn mf_attempt_for_row(
    _row: arcen_media::video::VideoVariant,
) -> crate::probe_matrix::EncoderAttemptOutcome {
    crate::probe_matrix::EncoderAttemptOutcome::NotCompiled {
        detail: "capenc was built without --features mf-hw".to_string(),
    }
}

pub fn run() -> ! {
    run_with_args(std::env::args().collect())
}

/// Entry point for the multi-call host, which has already stripped its own
/// dispatcher token.
///
/// Taking the vector rather than re-reading the environment is load-bearing:
/// the arguments here are positional, so re-reading `std::env::args()` would
/// leave the `capenc` subcommand at index 1 and shift every positional
/// argument by one. The visible symptom is not an argument error but a codec
/// read as the output index.
pub fn run_with_args(args: Vec<String>) -> ! {
    #[cfg(any(feature = "nvenc", feature = "software-h264"))]
    crate::even_pad::enable_from_args(&args);
    if args.iter().any(|a| a == "color-probe") {
        // Research diagnostic: does this host deliver >8bpc from Desktop
        // Duplication at all? See docs/architecture/color-fidelity.md.
        let enable_hdr = args.iter().any(|a| a == "--enable-hdr");
        let disable_hdr = args.iter().any(|a| a == "--disable-hdr");
        let wgc_only = args.iter().any(|a| a == "--wgc-only");
        unsafe { crate::win_color_probe::run_with(enable_hdr, disable_hdr, wgc_only) };
        std::process::exit(0);
    }
    if args.iter().any(|a| a == "enumouts") {
        unsafe { enum_and_probe() };
        std::process::exit(0);
    }
    if args.iter().any(|a| a == "probe-matrix") {
        std::process::exit(run_probe_matrix_subcommand(&args));
    }
    let output_index: u32 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let cursor_mode = match crate::cursor_mode_from_args(&args) {
        Ok(mode) => mode,
        Err(error) => {
            log(error);
            std::process::exit(2);
        }
    };

    // Encoder selection may appear anywhere in argv. Product auto tries NVENC
    // first and then source-built OpenH264; `mf` remains a standalone
    // comparison feature only.
    let encoder_choice = args
        .iter()
        .find_map(|a| a.strip_prefix("encoder="))
        .unwrap_or("auto")
        .to_ascii_lowercase();
    // `adapter=<substring>`/`adapter-output=<index>`/`device=<name>` pick a
    // specific DXGI adapter/output. The pier threads these from a freshly
    // re-resolved stable `(adapter LUID, target)` binding on every backend —
    // DDA, the in-process WGC fallback, and the software paths — so a
    // display re-enumeration can never silently bind the wrong physical
    // output just because `output_index`'s positional ordinal shifted. See
    // `OutputSelector`.
    let adapter_hint = args
        .iter()
        .find_map(|a| a.strip_prefix("adapter="))
        .map(|s| s.to_string());
    let adapter_output_index = args
        .iter()
        .find_map(|a| a.strip_prefix("adapter-output="))
        .and_then(|s| s.parse().ok());
    let device_name = args
        .iter()
        .find_map(|a| a.strip_prefix("device="))
        .map(|s| s.to_string());
    let selector = OutputSelector {
        global_output_index: output_index,
        adapter_hint: adapter_hint.as_deref(),
        adapter_output_index,
        device_name: device_name.as_deref(),
    };
    // Logged unconditionally (every backend below re-derives its own
    // resolution from `selector`, but an `mf`-only build never reaches the
    // `nvenc`-gated call sites that would otherwise be `selector`'s only
    // reader) so the parent's pre-READY diagnostics always show exactly what
    // this child was asked to bind, even before backend-specific resolution
    // runs.
    log(&format!(
        "capenc: requested output selector: {}",
        selector.describe()
    ));
    // `bitrate=<kbps>` overrides the default software-encoder CBR bitrate.
    #[cfg(feature = "software-h264")]
    let bitrate_kbps: u32 = args
        .iter()
        .find_map(|a| a.strip_prefix("bitrate="))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    // argv[2] = codec ("h264" | "h265").
    #[cfg(any(feature = "nvenc", feature = "software-h264"))]
    let codec = args.get(2).cloned().unwrap_or_else(|| "h264".to_string());
    #[cfg(feature = "nvenc")]
    let fps_arg = args.get(3).filter(|value| value.as_str() != "selftest");
    #[cfg(feature = "nvenc")]
    let fps = fps_arg
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(60);
    // For software H.264, the same argv[3] fps position applies; without one
    // it starts at 30 fps (the Pier always passes its served rate, and its
    // frame-rate governor lowers it to what the CPU encodes).
    #[cfg(feature = "software-h264")]
    let software_fps: u32 = args
        .get(3)
        .filter(|value| value.as_str() != "selftest")
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(30);
    #[cfg(any(feature = "nvenc", feature = "software-h264"))]
    let yuv444 = args.iter().any(|value| value == "yuv444");
    // The single resolved colour contract for this run: an explicit
    // `variant=<id>` wins over the legacy `yuv444` token, and it is this one
    // value — never a separately re-derived `ColorSpec::legacy(...)` — that
    // must reach both the encoder init below and `resolved_media_plan`'s
    // READY line, or the two can silently disagree about what was actually
    // requested. See `crate::requested_color`.
    #[cfg(any(feature = "nvenc", feature = "software-h264"))]
    let color = match crate::requested_color(&args, yuv444) {
        Ok(color) => color,
        Err(error) => {
            log(&format!("invalid variant: {error}"));
            std::process::exit(2);
        }
    };
    let intent = match crate::requested_intent(&args) {
        Ok(intent) => intent,
        Err(error) => {
            log(&format!("invalid intent: {error}"));
            std::process::exit(2);
        }
    };
    let priority = match crate::requested_motion_priority(&args) {
        Ok(priority) => priority,
        Err(error) => {
            log(&format!("invalid priority: {error}"));
            std::process::exit(2);
        }
    };
    let qp_map_policy = match crate::requested_qp_map(&args) {
        Ok(policy) => policy,
        Err(error) => {
            log(&format!("invalid qp-map: {error}"));
            std::process::exit(2);
        }
    };
    let max_bitrate_bps = match crate::requested_encoder_max_bitrate_bps(&args) {
        Ok(max_bitrate_bps) => max_bitrate_bps,
        Err(error) => {
            log(&format!("invalid max-bitrate: {error}"));
            std::process::exit(2);
        }
    };
    let framed = crate::framed_output_from_args(&args);
    let admission_probe = match crate::admission_probe::options_from_args(&args) {
        Ok(options) => options,
        Err(error) => {
            log(&format!("invalid admission probe: {error}"));
            std::process::exit(2);
        }
    };
    #[cfg(feature = "nvenc")]
    let selftest_index = args.iter().position(|value| value == "selftest");
    #[cfg(feature = "nvenc")]
    let selftest = selftest_index.is_some();
    #[cfg(feature = "nvenc")]
    let (st_w, st_h) = selftest_index
        .and_then(|index| args.get(index + 1))
        .and_then(|s| {
            let (a, b) = s.split_once('x')?;
            Some((a.parse().ok()?, b.parse().ok()?))
        })
        .unwrap_or((3840u32, 2160u32));

    log(&format!(
        "capenc: encoder-select={} (compiled: nvenc={} mf-hw={} software-h264={})",
        encoder_choice,
        cfg!(feature = "nvenc"),
        cfg!(feature = "mf-hw"),
        cfg!(feature = "software-h264"),
    ));
    // Echo the argument vector as received. Positional arguments plus a
    // multi-call dispatcher that strips a subcommand make an off-by-one both
    // easy to introduce and invisible in every other log line.
    log(&format!("capenc: argv={args:?}"));

    // framed-v2 and exact still image (ADR 0016) are written only by the
    // live FP16 NVENC path; every other path refuses them before capture.
    let framed_v2 = args
        .iter()
        .any(|arg| arg == arcen_media::capenc_stream::FRAMED_OUTPUT_V2);
    let refine_args = match arcen_media::refine::capenc_refine_args(&args) {
        Ok(refine) => refine,
        Err(error) => {
            log(&format!("ERROR: {error}"));
            std::process::exit(2);
        }
    };
    #[cfg(feature = "nvenc")]
    let wide_live = color.bit_depth != arcen_media::BitDepth::Eight
        && !selftest
        && admission_probe.is_none()
        && (encoder_choice == "auto" || encoder_choice == "nvenc");
    #[cfg(not(feature = "nvenc"))]
    let wide_live = false;
    if !wide_live {
        // The shared software loop writes framed-v2 and serves the canvas
        // (ADR 0028) when it is asked for by name; every other path refuses
        // both before capture.
        crate::refuse_unsupported_output(
            &args,
            if encoder_choice == "software-h264" {
                arcen_media::capenc_stream::CapencRoute::Software
            } else {
                arcen_media::capenc_stream::CapencRoute::Windows
            },
        );
    }

    // Portable OpenH264 is both the explicit software backend and the product
    // auto fallback.
    #[cfg(feature = "software-h264")]
    if encoder_choice == "software-h264" {
        if !codec.eq_ignore_ascii_case("h264")
            || color.chroma != arcen_media::ChromaSubsampling::Yuv420
            || color.bit_depth != arcen_media::BitDepth::Eight
        {
            log("OpenH264 software encoding requires h264 + yuv420 8-bit");
            std::process::exit(2);
        }
        let canvas = match arcen_media::canvas::serve::CanvasCapencArgs::from_args(&args) {
            Ok(canvas) => canvas,
            Err(error) => {
                log(&format!("ERROR: {error}"));
                std::process::exit(2);
            }
        };
        let options = crate::win_mf::OpenH264RunOpts {
            output_index,
            fps: software_fps,
            bitrate_kbps,
            framed,
            framed_v2,
            canvas,
            adapter_hint: adapter_hint.clone(),
            adapter_output_index,
            device_name: device_name.clone(),
            cursor_mode,
            color,
        };
        if let Some(probe) = admission_probe.as_ref() {
            std::process::exit(crate::win_mf::run_openh264_admission_probe(options, probe));
        }
        crate::win_mf::run_openh264(options);
    }

    // Keep the (virtual) display AWAKE. On a headless VM/vGPU host Windows
    // sleeps the idle display, which SUSPENDS DWM composition -> DXGI Desktop
    // Duplication times out forever. ES_CONTINUOUS holds the request for the
    // process lifetime; ES_DISPLAY_REQUIRED keeps the monitor powered so DWM
    // keeps compositing. This is what makes headless capture work WITHOUT a
    // third-party virtual-display driver on cards that already expose a
    // virtual head (Quadro/GRID vGPU).
    unsafe {
        SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
    }
    log("display keep-awake armed (ES_DISPLAY_REQUIRED|ES_CONTINUOUS)");

    // Media Foundation hardware (Alpha): a vendor's hardware encoder MFT.
    // The Pier selects it (after NVENC, before OpenH264) only once its
    // admission probe, `mf-hw-admit=WxH`, has proven an encode.
    #[cfg(feature = "mf-hw")]
    if encoder_choice == "mf-hw" {
        let Some(codec) = arcen_media::VideoCodec::from_token(&codec.to_ascii_lowercase()) else {
            log(&format!(
                "Media Foundation hardware: unknown codec {codec:?}"
            ));
            std::process::exit(2);
        };
        if let Some(admit) = args.iter().find_map(|arg| arg.strip_prefix("mf-hw-admit=")) {
            let Some((width, height)) = admit
                .split_once('x')
                .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))
                .filter(|(w, h)| {
                    *w >= 16 && *h >= 16 && w.is_multiple_of(2) && h.is_multiple_of(2)
                })
            else {
                log(&format!("invalid mf-hw-admit geometry {admit:?}"));
                std::process::exit(2);
            };
            let codecs = match args
                .iter()
                .find_map(|arg| arg.strip_prefix("mf-hw-codecs="))
            {
                Some(list) => {
                    let parsed: Option<Vec<_>> = list
                        .split(',')
                        .map(arcen_media::VideoCodec::from_token)
                        .collect();
                    let Some(parsed) = parsed.filter(|codecs| !codecs.is_empty()) else {
                        log(&format!("invalid mf-hw-codecs {list:?}"));
                        std::process::exit(2);
                    };
                    parsed
                }
                None => vec![codec],
            };
            std::process::exit(crate::win_mf_hw::run_admission(
                &crate::win_mf_hw::AdmitOpts {
                    selector: &selector,
                    codecs,
                    width,
                    height,
                    fps,
                    color,
                },
            ));
        }
        std::process::exit(crate::win_mf_hw::run(&crate::win_mf_hw::RunOpts {
            selector: &selector,
            codec,
            fps,
            color,
            cursor_mode,
            framed,
            force_wgc: args.iter().any(|a| a == "wgc"),
            force_dda: args.iter().any(|a| a == "ddapi"),
            intent,
            priority,
            max_bitrate_bps,
        }));
    }

    #[cfg(feature = "nvenc")]
    if let Some(options) = admission_probe.as_ref() {
        if encoder_choice != "nvenc" {
            log("admission probe requires a concrete encoder selection");
            std::process::exit(2);
        }
        let (device, context) = match unsafe { create_encode_device(&selector) } {
            Ok(device) => device,
            Err(error) => {
                log(&format!("admission probe device init failed: {error:?}"));
                std::process::exit(2);
            }
        };
        let code = unsafe {
            run_admission_probe(device, context, &codec, color, qp_map_policy, fps, options)
        };
        std::process::exit(code);
    }

    // Selftest short-circuit: validate the NVENC hot-path with synthetic content
    // and NO desktop, so it runs on a headless / session-0 context (e.g. over
    // SSH) where Desktop Duplication is unavailable. Must run BEFORE Capture::new.
    #[cfg(feature = "nvenc")]
    if selftest {
        let (device, context) = match unsafe { create_headless_selftest_device() } {
            Ok(dc) => dc,
            Err(e) => {
                log(&format!("selftest device init failed: {e:?}"));
                std::process::exit(2);
            }
        };
        let code = unsafe {
            run_selftest(
                device,
                context,
                &codec,
                st_w,
                st_h,
                color,
                qp_map_policy,
                framed,
            )
        };
        std::process::exit(code);
    }

    // ---- Live capture path ----
    // NVENC build: bind capability checks to the adapter that owns the selected
    // output. A globally installed NVIDIA runtime must never make `auto` choose
    // NVENC for an Intel/AMD/VMware desktop.
    #[cfg(feature = "nvenc")]
    {
        if encoder_choice == "auto" || encoder_choice == "nvenc" {
            // Explicit `nvenc` fails closed at every rung; `auto` degrades to
            // the software fallback instead of exiting, because auto's whole job is
            // to keep the session alive on whatever the adapter can do.
            let selected_vendor =
                match unsafe { Capture::find_output_device(&selector, CAPTURE_DEVICE_FLAGS) } {
                    Ok(found) => {
                        log(&format!(
                            "selected capture target: {} -> adapter {} ({:?}) vendor=0x{:04x}",
                            selector.describe(),
                            found.adapter_index,
                            found.adapter_name,
                            found.vendor_id
                        ));
                        found.vendor_id
                    }
                    Err(error) => {
                        log(&format!("selected output adapter probe failed: {error:?}"));
                        std::process::exit(2);
                    }
                };
            let can_try_nvenc = selected_vendor == 0x10de;
            if can_try_nvenc {
                let force_wgc = args.iter().any(|a| a == "wgc");
                let force_dda = args.iter().any(|a| a == "ddapi");
                // Every stream above 8-bit needs an FP16 WGC source; otherwise
                // an 8-bit BGRA desktop would merely be repacked into a deeper
                // container. HDR additionally requires proof that DWM is
                // compositing the selected output as PQ/BT.2020.
                //
                // An HDR *request* is not an HDR *desktop*. The EDID
                // makes Windows offer HDR; only `advancedColorEnabled`
                // makes DWM composite in FP16 scRGB. Enable it here, read
                // it back, and if it did not engage, stop claiming PQ --
                // a wide pool over an SDR desktop signalled as PQ tells the
                // Deck to tone-map SDR against a 1000-nit curve, which is
                // worse than never asking for HDR at all.
                let wide_capture = wide_capture_required(color.bit_depth);
                let hdr_required = hdr_output_required(color.transfer);
                let source = unsafe {
                    select_source(
                        &selector,
                        force_wgc,
                        force_dda,
                        cursor_mode,
                        wide_capture,
                        hdr_required,
                        CAPTURE_DEVICE_FLAGS,
                    )
                };
                match unsafe {
                    create_nvenc_encoder(
                        &source,
                        &codec,
                        color,
                        intent,
                        priority,
                        qp_map_policy,
                        fps,
                        max_bitrate_bps,
                    )
                } {
                    Ok(mut encoder) => unsafe {
                        // Construction truthfully records whether this selected
                        // policy received a DELTA-capability trial. Engagement
                        // additionally needs the concrete capture format.
                        if qp_map_policy.submits_map() {
                            let damage_source = if encoder.prefers_cpu_qp_damage() {
                                crate::nvenc::QpDamageSource::CpuHash
                            } else {
                                source.qp_damage_source()
                            };
                            let engaged = encoder.enable_qp_map(
                                qp_map_policy,
                                arcen_media::video::QpBias::default(),
                                arcen_media::VideoCodec::from_token(&codec)
                                    .unwrap_or(arcen_media::VideoCodec::H264),
                                damage_source,
                            );
                            let reason = if engaged {
                                ""
                            } else if matches!(damage_source, crate::nvenc::QpDamageSource::None) {
                                " reason=no_damage_source"
                            } else {
                                " reason=qp_map_unavailable"
                            };
                            log(&format!(
                                "QP map policy={} engaged={engaged} damage_source={}{}",
                                qp_map_policy.token(),
                                damage_source.token(),
                                reason
                            ));
                        }
                        let code = run_encode(
                            source,
                            encoder,
                            &codec,
                            fps,
                            color,
                            OutputFraming {
                                framed,
                                framed_v2,
                                refine: refine_args,
                            },
                            cursor_mode,
                        );
                        std::process::exit(code);
                    },
                    Err(error) => {
                        log(&format!("NVENC init failed: {error}"));
                        if !error.allows_software_fallback() {
                            std::process::exit(4);
                        }
                        let Some(reason) = error.unavailable_reason() else {
                            log("NVENC fallback classification lost its typed reason");
                            std::process::exit(4);
                        };
                        // A pinned NVENC has no fallback, but the parent still
                        // names the typed cause in its refusal.
                        let _ = crate::announce_unavailable(
                            arcen_media::video::EncoderBackend::NativeNvenc,
                            reason,
                        );
                        if encoder_choice == "nvenc" {
                            std::process::exit(4);
                        }
                        log(
                            "auto: parent must retarget display geometry before the OpenH264 fallback",
                        );
                        drop(source);
                        std::process::exit(6);
                    }
                }
            } else {
                log(&format!(
                    "NVENC unavailable on selected non-NVIDIA adapter vendor=0x{selected_vendor:04x}",
                ));
                if encoder_choice == "nvenc" {
                    std::process::exit(6);
                }
            }

            if !codec.eq_ignore_ascii_case("h264")
                || color.chroma != arcen_media::ChromaSubsampling::Yuv420
                || color.bit_depth != arcen_media::BitDepth::Eight
            {
                log(
                    "auto cannot fall back to OpenH264: software fallback requires h264 + yuv420 8-bit",
                );
                std::process::exit(6);
            }
            #[cfg(feature = "software-h264")]
            {
                log("falling back to source-built OpenH264");
                crate::win_mf::run_openh264(crate::win_mf::OpenH264RunOpts {
                    output_index,
                    fps: software_fps,
                    bitrate_kbps,
                    framed,
                    framed_v2: false,
                    canvas: None,
                    adapter_hint: adapter_hint.clone(),
                    adapter_output_index,
                    device_name: device_name.clone(),
                    cursor_mode,
                    color,
                });
            }
            #[cfg(not(feature = "software-h264"))]
            {
                log("no compatible fallback compiled — exiting");
                std::process::exit(6);
            }
        } else {
            log(&format!("unknown encoder selection: {encoder_choice:?}"));
            std::process::exit(2);
        }
    }

    // Capture-only build (no NVENC): DXGI Desktop Duplication measurement loop
    // (retained for the historical Linux-first CI target) or software fallback.
    #[cfg(not(feature = "nvenc"))]
    {
        #[cfg(feature = "software-h264")]
        {
            if encoder_choice != "auto" {
                log(&format!("unknown encoder selection: {encoder_choice:?}"));
                std::process::exit(2);
            }
            if !codec.eq_ignore_ascii_case("h264")
                || color.chroma != arcen_media::ChromaSubsampling::Yuv420
                || color.bit_depth != arcen_media::BitDepth::Eight
            {
                log("OpenH264 software encoding requires h264 + yuv420 8-bit");
                std::process::exit(2);
            }
            crate::win_mf::run_openh264(crate::win_mf::OpenH264RunOpts {
                output_index,
                fps: software_fps,
                bitrate_kbps,
                framed,
                framed_v2: false,
                canvas: None,
                adapter_hint,
                adapter_output_index,
                device_name,
                cursor_mode,
                color,
            });
        }
        #[cfg(not(feature = "software-h264"))]
        {
            // A build with no encoder only measures capture: an encoder
            // request (the removed Media Foundation software path's `mf`
            // among them) or an admission probe would otherwise wait forever.
            if encoder_choice != "auto" || admission_probe.is_some() {
                log(&format!(
                    "this capenc build has no encoder for {encoder_choice:?} or admission probes"
                ));
                std::process::exit(2);
            }
            let cap = match unsafe { Capture::new(&selector, CAPTURE_DEVICE_FLAGS) } {
                Ok(c) => c,
                Err(e) => {
                    log(&format!("init failed: {e:?} (session 0 cannot capture)"));
                    std::process::exit(2);
                }
            };
            log(&format!(
                "DXGI ready: {}x{} {}",
                cap.width,
                cap.height,
                selector.describe()
            ));
            run_capture_only(cap)
        }
    }
}

#[cfg(test)]
mod selector_tests {
    //! Pure-logic tests for `OutputSelector`/`resolve_selector`: no live DXGI
    //! adapter is needed since `OutputCandidate` is plain data, matching this
    //! crate's actual enumeration output field-for-field.
    #[cfg(feature = "nvenc")]
    use super::{hdr_output_required, wgc_requirement, wide_capture_required};
    use super::{resolve_selector, OutputCandidate, OutputSelector, SelectorResolution};

    fn candidate(
        attached_global_index: u32,
        adapter_name: &str,
        local_index: u32,
        device_name: &str,
    ) -> OutputCandidate {
        OutputCandidate {
            attached_global_index,
            adapter_name: adapter_name.to_string(),
            local_index,
            device_name: device_name.to_string(),
        }
    }

    fn legacy_selector(global_output_index: u32) -> OutputSelector<'static> {
        OutputSelector {
            global_output_index,
            adapter_hint: None,
            adapter_output_index: None,
            device_name: None,
        }
    }

    #[cfg(feature = "nvenc")]
    #[test]
    fn only_an_all_black_dda_probe_earns_one_reprobe() {
        use super::{reprobe_black_dda, DdaProbe};
        // Field: 19 black frames right after a temporary mode change.
        let black = DdaProbe::NotVisible { black_frames: 19 };
        assert!(reprobe_black_dda(&black, false));
        // The secure-desktop wait already spent the READY budget.
        assert!(!reprobe_black_dda(&black, true));
        // An output that delivered nothing (headless, inactive) goes to WGC.
        assert!(!reprobe_black_dda(
            &DdaProbe::NotVisible { black_frames: 0 },
            false
        ));
    }

    #[cfg(feature = "nvenc")]
    #[test]
    fn wide_capture_always_requires_wgc_even_with_a_local_cursor() {
        assert_eq!(
            wgc_requirement(false, crate::CursorCaptureMode::Local, true),
            Some("capture backend: WGC (required by FP16 wide capture)")
        );
        assert!(wgc_requirement(false, crate::CursorCaptureMode::Local, false).is_none());
    }

    #[cfg(feature = "nvenc")]
    #[test]
    fn ten_bit_sdr_needs_wide_capture_but_not_hdr_output_state() {
        assert!(wide_capture_required(arcen_media::BitDepth::Ten));
        assert!(!hdr_output_required(
            arcen_media::TransferCharacteristics::Bt709
        ));
    }

    #[cfg(feature = "nvenc")]
    #[test]
    fn pq_needs_both_wide_capture_and_hdr_output_state() {
        assert!(wide_capture_required(arcen_media::BitDepth::Ten));
        assert!(hdr_output_required(
            arcen_media::TransferCharacteristics::Pq
        ));
    }

    #[test]
    fn legacy_output_index_path_is_unchanged_when_no_explicit_selector_is_given() {
        let candidates = vec![
            candidate(0, "NVIDIA GeForce RTX 4090", 0, r"\\.\DISPLAY1"),
            candidate(1, "NVIDIA GeForce RTX 4090", 1, r"\\.\DISPLAY2"),
        ];
        assert_eq!(
            resolve_selector(&legacy_selector(0), &candidates),
            SelectorResolution::Resolved(0)
        );
        assert_eq!(
            resolve_selector(&legacy_selector(1), &candidates),
            SelectorResolution::Resolved(1)
        );
        // Out-of-range global index fails closed rather than clamping/wrapping.
        assert_eq!(
            resolve_selector(&legacy_selector(2), &candidates),
            SelectorResolution::Missing
        );
    }

    #[test]
    fn resolves_a_non_contiguous_attached_global_index() {
        // Attached global indices are assigned only to desktop-attached
        // outputs, so an inactive output between two active ones does not
        // reserve a slot — 0, 1, 2 here may correspond to non-contiguous
        // adapter-local output numbering upstream, but the exposed global
        // index itself is exactly what the pier's fresh inventory expects to
        // match by when no explicit selector narrows further.
        let candidates = vec![
            candidate(0, "Adapter A", 0, r"\\.\DISPLAY1"),
            candidate(1, "Adapter A", 2, r"\\.\DISPLAY3"),
            candidate(2, "Adapter B", 0, r"\\.\DISPLAY4"),
        ];
        assert_eq!(
            resolve_selector(&legacy_selector(1), &candidates),
            SelectorResolution::Resolved(1)
        );
        assert_eq!(candidates[1], candidate(1, "Adapter A", 2, r"\\.\DISPLAY3"));
    }

    #[test]
    fn resolves_correctly_across_identically_named_adapters_using_device_name() {
        // Two physically distinct adapters sharing a model string: an
        // adapter-name-only selector would be ambiguous, but `device=`
        // (the globally unique `\\.\DISPLAYn` string) disambiguates.
        let candidates = vec![
            candidate(0, "NVIDIA GeForce RTX 4090", 0, r"\\.\DISPLAY1"),
            candidate(1, "NVIDIA GeForce RTX 4090", 0, r"\\.\DISPLAY2"),
        ];
        let selector = OutputSelector {
            global_output_index: 0,
            adapter_hint: Some("NVIDIA GeForce RTX 4090"),
            adapter_output_index: Some(0),
            device_name: Some(r"\\.\DISPLAY2"),
        };
        assert_eq!(
            resolve_selector(&selector, &candidates),
            SelectorResolution::Resolved(1)
        );
    }

    #[test]
    fn device_name_alone_resolves_uniquely_without_an_adapter_hint() {
        let candidates = vec![
            candidate(0, "NVIDIA GeForce RTX 4090", 0, r"\\.\DISPLAY1"),
            candidate(1, "AMD Radeon Pro W6800", 0, r"\\.\DISPLAY2"),
        ];
        let selector = OutputSelector {
            global_output_index: 0,
            adapter_hint: None,
            adapter_output_index: None,
            device_name: Some(r"\\.\DISPLAY2"),
        };
        assert_eq!(
            resolve_selector(&selector, &candidates),
            SelectorResolution::Resolved(1)
        );
    }

    #[test]
    fn fails_ambiguous_when_adapter_name_and_local_index_match_two_candidates_with_no_device_name()
    {
        // Same model name, same adapter-local output index, on two distinct
        // physical adapters — a real (if unusual) multi-GPU shape. With no
        // `device=` to disambiguate, this must fail closed, never silently
        // pick the first match.
        let candidates = vec![
            candidate(0, "NVIDIA GeForce RTX 4090", 0, r"\\.\DISPLAY1"),
            candidate(1, "NVIDIA GeForce RTX 4090", 0, r"\\.\DISPLAY2"),
        ];
        let selector = OutputSelector {
            global_output_index: 0,
            adapter_hint: Some("NVIDIA GeForce RTX 4090"),
            adapter_output_index: Some(0),
            device_name: None,
        };
        assert_eq!(
            resolve_selector(&selector, &candidates),
            SelectorResolution::Ambiguous(2)
        );
    }

    #[test]
    fn fails_closed_when_the_explicit_selector_matches_no_candidate() {
        let candidates = vec![candidate(0, "NVIDIA GeForce RTX 4090", 0, r"\\.\DISPLAY1")];
        let selector = OutputSelector {
            global_output_index: 0,
            adapter_hint: Some("NVIDIA GeForce RTX 4090"),
            adapter_output_index: Some(0),
            device_name: Some(r"\\.\DISPLAY9"),
        };
        assert_eq!(
            resolve_selector(&selector, &candidates),
            SelectorResolution::Missing
        );
    }

    #[test]
    fn re_enumeration_after_unplug_fails_closed_instead_of_reusing_a_stale_index() {
        // Simulates the child re-enumerating (as it always does, once per
        // process start/restart) between the pier's earlier probe and this
        // spawn: the previously bound output is gone from the fresh list.
        let selector = OutputSelector {
            global_output_index: 0,
            adapter_hint: Some("NVIDIA GeForce RTX 4090"),
            adapter_output_index: Some(1),
            device_name: Some(r"\\.\DISPLAY2"),
        };
        let before_unplug = vec![
            candidate(0, "NVIDIA GeForce RTX 4090", 0, r"\\.\DISPLAY1"),
            candidate(1, "NVIDIA GeForce RTX 4090", 1, r"\\.\DISPLAY2"),
        ];
        assert_eq!(
            resolve_selector(&selector, &before_unplug),
            SelectorResolution::Resolved(1)
        );
        let after_unplug = vec![candidate(0, "NVIDIA GeForce RTX 4090", 0, r"\\.\DISPLAY1")];
        assert_eq!(
            resolve_selector(&selector, &after_unplug),
            SelectorResolution::Missing
        );
    }

    #[test]
    fn re_enumeration_after_replug_resolves_the_new_current_index_not_the_stale_one() {
        // The bound monitor comes back attached to a different adapter-local
        // output number (and thus a different global index) after replugging
        // — the fresh enumeration must be trusted, never a cached position.
        let selector = OutputSelector {
            global_output_index: 0,
            adapter_hint: Some("NVIDIA GeForce RTX 4090"),
            adapter_output_index: None,
            device_name: Some(r"\\.\DISPLAY2"),
        };
        let before = vec![
            candidate(0, "NVIDIA GeForce RTX 4090", 0, r"\\.\DISPLAY1"),
            candidate(1, "NVIDIA GeForce RTX 4090", 1, r"\\.\DISPLAY2"),
        ];
        assert_eq!(
            resolve_selector(&selector, &before),
            SelectorResolution::Resolved(1)
        );
        let after_replug = vec![
            candidate(0, "NVIDIA GeForce RTX 4090", 2, r"\\.\DISPLAY2"),
            candidate(1, "NVIDIA GeForce RTX 4090", 0, r"\\.\DISPLAY1"),
        ];
        assert_eq!(
            resolve_selector(&selector, &after_replug),
            SelectorResolution::Resolved(0)
        );
    }

    #[test]
    fn has_explicit_selector_is_false_only_when_every_field_is_none() {
        assert!(!legacy_selector(0).has_explicit_selector());
        assert!(OutputSelector {
            global_output_index: 0,
            adapter_hint: Some("x"),
            adapter_output_index: None,
            device_name: None,
        }
        .has_explicit_selector());
        assert!(OutputSelector {
            global_output_index: 0,
            adapter_hint: None,
            adapter_output_index: Some(1),
            device_name: None,
        }
        .has_explicit_selector());
        assert!(OutputSelector {
            global_output_index: 0,
            adapter_hint: None,
            adapter_output_index: None,
            device_name: Some("x"),
        }
        .has_explicit_selector());
    }

    #[test]
    fn describe_reports_output_index_only_for_the_legacy_shape() {
        assert_eq!(legacy_selector(3).describe(), "output_index=3");
        let explicit = OutputSelector {
            global_output_index: 3,
            adapter_hint: Some("NVIDIA GeForce RTX 4090"),
            adapter_output_index: Some(1),
            device_name: Some(r"\\.\DISPLAY2"),
        };
        assert_eq!(
            explicit.describe(),
            r"adapter=NVIDIA GeForce RTX 4090 adapter-output=1 device=\\.\DISPLAY2"
        );
    }

    #[cfg(feature = "nvenc")]
    #[test]
    fn dda_probe_rejects_uniform_black_samples() {
        let pixels = vec![0u8; 4 * 4 * 4];
        assert!(!super::bgra_sample_has_visible_rgb(&pixels, 4 * 4, 4, 4, 4).expect("valid sample"));
    }

    #[cfg(feature = "nvenc")]
    #[test]
    fn dda_probe_samples_the_full_surface_for_visible_content() {
        let mut pixels = vec![0u8; 8 * 8 * 4];
        let bottom_right = ((7 * 8) + 7) * 4;
        pixels[bottom_right + 1] = 0x80;
        assert!(super::bgra_sample_has_visible_rgb(&pixels, 8 * 4, 8, 8, 8).expect("valid sample"));
    }
}
