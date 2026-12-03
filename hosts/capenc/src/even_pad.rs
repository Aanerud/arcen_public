// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Pads an odd-sized capture to the even picture 4:2:0 video needs (#499).
//!
//! The Windows Pier serves Match My Layout on a panel whose own mode is a
//! line short of the Deck's display (2560x1439 for a 2560x1440 Deck
//! display): the desktop runs at the panel's mode, unscaled, and this
//! engine, asked with `pad=even`, copies each captured picture into a
//! picture one column or row larger whose extra line stays black (shared
//! `StreamPadding::to_even`). Every desktop pixel keeps its place; nothing
//! is scaled. Without `pad=even` a capture is encoded as it is.

use std::sync::atomic::{AtomicBool, Ordering};

use arcen_media::StreamPadding;
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM,
    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};

use crate::log;

/// The argument that asks for padding.
pub(crate) const ARG: &str = "pad=even";

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Turns padding on for this process when `args` ask for it.
pub(crate) fn enable_from_args(args: &[String]) {
    if args.iter().any(|arg| arg == ARG) {
        ENABLED.store(true, Ordering::Release);
        log("odd-sized captures are padded to an even picture with black lines (pad=even)");
    }
}

fn enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

/// The picture a capture of `width` by `height` is encoded as.
pub(crate) fn stream_size(width: u32, height: u32) -> (u32, u32) {
    if enabled() {
        StreamPadding::to_even(width, height).padded(width, height)
    } else {
        (width, height)
    }
}

fn bytes_per_pixel(format: DXGI_FORMAT) -> Option<u32> {
    match format {
        DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_R10G10B10A2_UNORM => Some(4),
        DXGI_FORMAT_R16G16B16A16_FLOAT => Some(8),
        _ => None,
    }
}

/// The black picture a capture is copied into.
pub(crate) struct EvenPad {
    padded: Option<(ID3D11Texture2D, DXGI_FORMAT, u32, u32)>,
    refused: bool,
}

impl EvenPad {
    pub(crate) const fn new() -> Self {
        Self {
            padded: None,
            refused: false,
        }
    }

    /// Hands `texture` to `on_new`: as it is, or, when padding is on and it
    /// is odd-sized, copied into the top-left of a black even picture.
    ///
    /// # Safety
    ///
    /// `device` and `context` are the capture's own, used on this thread,
    /// and `texture` is one of theirs.
    pub(crate) unsafe fn stage(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        texture: &ID3D11Texture2D,
        on_new: &mut dyn FnMut(&ID3D11Texture2D),
    ) {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: a live texture and a writable description.
        unsafe { texture.GetDesc(&mut desc) };
        let padding = StreamPadding::to_even(desc.Width, desc.Height);
        if !enabled() || padding.is_none() {
            on_new(texture);
            return;
        }
        let (width, height) = padding.padded(desc.Width, desc.Height);
        let fits = self
            .padded
            .as_ref()
            .is_some_and(|(_, format, have_width, have_height)| {
                *format == desc.Format && (*have_width, *have_height) == (width, height)
            });
        if !fits {
            // SAFETY: as this function's.
            match unsafe { black_picture(device, desc.Format, width, height) } {
                Ok(picture) => {
                    log(&format!(
                        "capture {}x{} is streamed as {width}x{height}: {} black column(s) and \
                         {} black row(s) added at the right and bottom, nothing scaled",
                        desc.Width, desc.Height, padding.columns, padding.rows
                    ));
                    self.padded = Some((picture, desc.Format, width, height));
                }
                Err(error) => {
                    if !self.refused {
                        self.refused = true;
                        log(&format!(
                            "capture {}x{} cannot be padded to {width}x{height}: {error}; it is \
                             encoded as it is",
                            desc.Width, desc.Height
                        ));
                    }
                    on_new(texture);
                    return;
                }
            }
        }
        let Some((picture, ..)) = self.padded.as_ref() else {
            on_new(texture);
            return;
        };
        let (Ok(source), Ok(target)) = (
            texture.cast::<ID3D11Resource>(),
            picture.cast::<ID3D11Resource>(),
        ) else {
            on_new(texture);
            return;
        };
        let region = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: desc.Width,
            bottom: desc.Height,
            back: 1,
        };
        // SAFETY: both resources are live on this context; the box lies
        // inside the source and its copy inside the larger target.
        unsafe { context.CopySubresourceRegion(&target, 0, 0, 0, 0, &source, 0, Some(&region)) };
        on_new(picture);
    }
}

/// A black picture of `format`, `width` by `height`.
///
/// # Safety
///
/// `device` is live.
unsafe fn black_picture(
    device: &ID3D11Device,
    format: DXGI_FORMAT,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D, String> {
    let bytes_per_pixel =
        bytes_per_pixel(format).ok_or_else(|| format!("unsupported format {format:?}"))?;
    let pitch = width * bytes_per_pixel;
    let zeros = vec![0_u8; pitch as usize * height as usize];
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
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
    let initial = D3D11_SUBRESOURCE_DATA {
        pSysMem: zeros.as_ptr().cast(),
        SysMemPitch: pitch,
        SysMemSlicePitch: 0,
    };
    let mut picture = None;
    // SAFETY: the description and the zeroed rows outlive the call.
    unsafe { device.CreateTexture2D(&desc, Some(&initial), Some(&mut picture)) }
        .map_err(|error| format!("CreateTexture2D: {error}"))?;
    picture.ok_or_else(|| "CreateTexture2D returned no texture".to_string())
}
