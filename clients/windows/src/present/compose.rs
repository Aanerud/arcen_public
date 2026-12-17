// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! One presented frame: refinement composition (domain guard, overlay
//! writes before the draw, readbacks), the conversion draw, and the
//! presented fence reported once that frame is confirmed on screen
//! (`arcen_deck_core::present::RefineFrameTag` rule 3).

use super::Result;
use super::convert::{ConvertUniform, Converter, OutputKind, RefineDomain, SourcePlanes};
use super::device::Gpu;
use super::handover::SharedReads;
use super::picture::D3d11Picture;
use super::refine::{D3d11RefineOverlay, PendingReadback};
pub use arcen_deck_core::present::RefineFrameTag;
use arcen_deck_core::present::confirmation::{
    PresentConfirmation, PresentStatistics, confirm_present,
};
use arcen_media::refine::compositor::{OverlayWork, composites_over, inside, needs_composite};
use arcen_media::refine::hub::RefineReadbackTicket;
#[cfg(test)]
use arcen_media::refine::hub::{ReadbackRequest, ReadbackResult};
use arcen_media::refine::tile::RefineGrid;
use arcen_media::video::present::{VideoColorContract, VideoUniform};
use std::collections::VecDeque;
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;

/// One frame to draw: the decoder's picture, its colour contract and its
/// Exact still image tag (`None` on the eight-bit path, ADR 0016 R7).
#[derive(Debug, Clone)]
pub struct DecodedFrame {
    pub picture: D3d11Picture,
    pub contract: VideoColorContract,
    pub refine: Option<RefineFrameTag>,
}

impl DecodedFrame {
    /// The frame the media worker handed over.
    #[must_use]
    pub fn from_presentable(
        frame: &arcen_deck_core::present::PresentableFrame<D3d11Picture>,
    ) -> Self {
        Self {
            picture: frame.picture.clone(),
            contract: frame.contract.into(),
            refine: frame.refine.clone(),
        }
    }
}

struct InFlight {
    query: Option<ID3D11Query>,
    present_id: Option<u32>,
    /// When it was presented ([`FrameComposer::submitted`]).
    presented_at: Option<Instant>,
    tag: Option<RefineFrameTag>,
    readbacks: Vec<(PendingReadback, RefineReadbackTicket)>,
    _keep: Vec<ID3D11Texture2D>,
}

pub struct FrameComposer {
    converter: Converter,
    overlay: D3d11RefineOverlay,
    in_flight: VecDeque<InFlight>,
    /// The visible picture, copied out when it cannot be sampled in place.
    scratch: Option<ID3D11Texture2D>,
    /// Pictures from the decoder's own device (`super::handover`).
    reads: SharedReads,
    pub refine_refusals: u64,
    #[cfg(test)]
    pub(super) encode_readback:
        fn(&Gpu, &ID3D11Texture2D, ReadbackRequest) -> Result<PendingReadback>,
    #[cfg(test)]
    pub(super) complete_readback: fn(PendingReadback, &Gpu) -> Result<ReadbackResult>,
}

/// Whether a generation's tiles may be composited over this frame (the
/// shared domain guard).
pub fn refine_matches(
    tag: &RefineFrameTag,
    contract: VideoColorContract,
    source: RefineGrid,
) -> bool {
    composites_over(
        tag.hub.grid(tag.monitor_id),
        tag.hub.contract(tag.monitor_id),
        contract,
        source,
    )
}

impl FrameComposer {
    pub fn new(gpu: &Gpu) -> Result<Self> {
        Ok(Self {
            converter: Converter::new(gpu)?,
            overlay: D3d11RefineOverlay::new(),
            in_flight: VecDeque::new(),
            scratch: None,
            reads: SharedReads::default(),
            refine_refusals: 0,
            #[cfg(test)]
            encode_readback: D3d11RefineOverlay::encode_readback,
            #[cfg(test)]
            complete_readback: PendingReadback::complete,
        })
    }

    /// Draws `frame` into `target` (source-sized). Call [`Self::submitted`]
    /// after the frame was presented (or the target otherwise consumed).
    pub fn draw(
        &mut self,
        gpu: &Gpu,
        frame: &DecodedFrame,
        target: &ID3D11RenderTargetView,
        output: OutputKind,
    ) -> Result<()> {
        // The decoder's work, GPU-side, before anything samples it; a
        // picture from the decoder's own device is opened on this one.
        let picture = self.reads.acquire(gpu, &frame.picture)?;
        let drawn = self.draw_picture(gpu, frame, &picture, target, output);
        // After every draw that read it, failed or not.
        let released = self.reads.release(gpu, &frame.picture);
        drawn.and(released)
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one draw: refinement writes, plane views, uniforms and the pass, in order"
    )]
    fn draw_picture(
        &mut self,
        gpu: &Gpu,
        frame: &DecodedFrame,
        picture: &D3d11Picture,
        target: &ID3D11RenderTargetView,
        output: OutputKind,
    ) -> Result<()> {
        let planes = SourcePlanes::of_picture(gpu, picture, &mut self.scratch)?;
        let uniform = ConvertUniform::new(
            VideoUniform::from_contract(frame.contract, planes.luma_size, planes.chroma_size),
            output,
        );
        let source_grid = RefineGrid {
            width: planes.luma_size.0,
            height: planes.luma_size.1,
        };
        let tag = frame.refine.as_ref().filter(|tag| {
            let ok = refine_matches(tag, frame.contract, source_grid);
            if !ok && tag.hub.grid(tag.monitor_id).is_some() {
                self.refine_refusals += 1;
            }
            ok
        });
        let mut work = OverlayWork::default();
        let (active, mut ticket) = tag.map_or((false, None), |tag| {
            tag.hub
                .compose_tracked(&mut work, tag.monitor_id, tag.fence)
        });
        let domain = tag.and_then(|tag| {
            tag.hub.contract(tag.monitor_id).map(|bytes| {
                if bytes.domain == arcen_protocol::refine::RefineDomain::YCbCr.wire() {
                    RefineDomain::YCbCr
                } else {
                    RefineDomain::Rgb
                }
            })
        });
        // Overlay writes go on this context before the draw that samples
        // them.
        let overlay_view = if tag.is_some() {
            self.overlay.encode_updates(gpu, &work, source_grid)
        } else {
            None
        };
        if let Some(tag) = tag.filter(|_| active && overlay_view.is_none()) {
            tag.hub
                .decoder_reset(tag.monitor_id, "overlay_upload_failed");
        }
        let refined = active && overlay_view.is_some();
        let overlay = match (refined, &overlay_view, domain) {
            (true, Some(view), Some(domain)) => Some((view, domain)),
            _ => None,
        };
        self.converter
            .draw(gpu, &planes, uniform, target, overlay)?;
        let mut readbacks = Vec::new();
        let mut keep: Vec<ID3D11Texture2D> = Vec::new();
        if let Some((view, domain)) = overlay {
            let block_count = source_grid.block_count() as usize;
            for request in std::mem::take(&mut work.readbacks) {
                // Never more than the picture's own blocks (the hub asks
                // for a verdict's blocks; a request beyond that is refused
                // rather than sized from untrusted counts).
                if request.blocks.len() > block_count || !inside(&request.blocks, source_grid) {
                    continue;
                }
                let source = if needs_composite(&request) {
                    if let Some(composite) = keep.first() {
                        // One unscaled composite per frame serves every
                        // level-3 request.
                        composite.clone()
                    } else {
                        // An unscaled composite drawn exactly as the swapchain
                        // was (the codes, never scRGB).
                        let composite = gpu.texture(
                            source_grid.width,
                            source_grid.height,
                            DXGI_FORMAT_R10G10B10A2_UNORM,
                            D3D11_BIND_RENDER_TARGET,
                            None,
                        )?;
                        let rtv = gpu.rtv(&composite)?;
                        self.converter.draw(
                            gpu,
                            &planes,
                            ConvertUniform {
                                output: OutputKind::Codes,
                                ..uniform
                            },
                            &rtv,
                            Some((view, domain)),
                        )?;
                        keep.push(composite.clone());
                        composite
                    }
                } else {
                    match self.overlay.texture() {
                        Some(texture) => texture.clone(),
                        None => continue,
                    }
                };
                #[cfg(not(test))]
                let encode_readback = D3d11RefineOverlay::encode_readback;
                #[cfg(test)]
                let encode_readback = self.encode_readback;
                if let Ok(pending) = encode_readback(gpu, &source, request)
                    && let Some(ticket) = ticket.take()
                {
                    readbacks.push((pending, ticket));
                }
            }
        }
        // A frame drawn but never presented is forgotten, never reported.
        self.abandon_unsubmitted();
        self.in_flight.push_back(InFlight {
            query: None,
            present_id: None,
            presented_at: None,
            tag: tag.cloned(),
            readbacks,
            _keep: keep,
        });
        Ok(())
    }

    /// The frame drawn last was presented as present number `present_id`
    /// (`IDXGISwapChain::GetLastPresentCount`, `None` off a swapchain):
    /// fence it.
    pub fn submitted(&mut self, gpu: &Gpu, present_id: Option<u32>) -> Result<()> {
        if let Some(last) = self.in_flight.back_mut()
            && last.query.is_none()
        {
            let query = gpu.event_query()?;
            unsafe { gpu.context.End(&query) };
            last.query = Some(query);
            last.present_id = present_id;
            last.presented_at = Some(Instant::now());
        }
        Ok(())
    }

    /// Reports frames that reached the screen: `presented`, then their
    /// readbacks. `statistics` reads the swapchain's frame statistics
    /// (`None` off a swapchain, or while DXGI has none); a present they
    /// never reach resolves unconfirmed within the shared deadline
    /// ([`confirm_present`]) instead of holding every later one. Returns
    /// `(confirmed, unconfirmed)` counts.
    pub fn poll(
        &mut self,
        gpu: &Gpu,
        statistics: impl Fn() -> Option<PresentStatistics>,
    ) -> (u64, u64) {
        let mut confirmed = 0;
        let mut unconfirmed = 0;
        let mut reading = None;
        while let Some(front) = self.in_flight.front() {
            let Some(query) = front.query.as_ref() else {
                break;
            };
            if !gpu.query_done(query) {
                break;
            }
            let outcome = match front.present_id {
                Some(id) => confirm_present(
                    *reading.get_or_insert_with(&statistics),
                    id,
                    front.presented_at.map_or(Duration::ZERO, |at| at.elapsed()),
                ),
                None => PresentConfirmation::Unconfirmed,
            };
            match outcome {
                PresentConfirmation::Pending => break,
                PresentConfirmation::Displayed => confirmed += 1,
                PresentConfirmation::Unconfirmed => unconfirmed += 1,
            }
            let Some(done) = self.in_flight.pop_front() else {
                break;
            };
            if let Some(tag) = done.tag {
                tag.hub.presented(tag.monitor_id, tag.fence);
                for (pending, ticket) in done.readbacks {
                    #[cfg(not(test))]
                    let complete_readback = PendingReadback::complete;
                    #[cfg(test)]
                    let complete_readback = self.complete_readback;
                    if let Ok(result) = complete_readback(pending, gpu) {
                        let _ = ticket.complete(&result);
                    }
                }
            }
        }
        (confirmed, unconfirmed)
    }

    /// Forgets the last drawn frame if it was never presented (its present
    /// failed): its fence is never reported and later frames are not held
    /// behind it.
    pub fn abandon_unsubmitted(&mut self) {
        if self
            .in_flight
            .back()
            .is_some_and(|last| last.query.is_none())
        {
            self.in_flight.pop_back();
        }
    }

    /// Forgets frames not yet confirmed (teardown): their fences are never
    /// reported presented.
    pub fn discard(&mut self) {
        self.in_flight.clear();
    }

    pub fn in_flight(&self) -> usize {
        self.in_flight.len()
    }

    /// Teardown: the GPU passed this presenter's reads of decoded pictures
    /// (bounded wait), so the decoder may write them again.
    pub fn finish_reads(&self) {
        self.reads.finish(std::time::Duration::from_millis(200));
    }

    /// Pictures whose decode was still running on the GPU when drawn.
    pub fn take_decode_pending(&mut self) -> u64 {
        self.reads.take_decode_pending()
    }
}

super::opaque_debug!(FrameComposer);
