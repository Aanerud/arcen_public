// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

#![allow(
    clippy::cast_lossless,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::doc_markdown,
    clippy::missing_errors_doc,
    clippy::must_use_candidate
)]

const EDID_LEN: usize = 128;
const DETAILED_TIMING_OFFSET: usize = 54;
const DESCRIPTOR_LEN: usize = 18;
const CVT_RB_HORIZONTAL_BLANK: u32 = 160;
const CVT_RB_HORIZONTAL_FRONT_PORCH: u32 = 48;
const CVT_RB_HORIZONTAL_SYNC: u32 = 32;
const CVT_RB_MIN_VERTICAL_BLANK_US: f64 = 460.0;
const CVT_RB_VERTICAL_FRONT_PORCH: u32 = 3;
const MAX_DTD_VALUE: u32 = 4095;
const MAX_DTD_PIXEL_CLOCK_10_KHZ: u32 = u16::MAX as u32;
/// DisplayID Type I sizes are 16-bit fields holding the value minus one.
const MAX_DISPLAYID_VALUE: u32 = 65_536;
/// 10 GHz, the top of the range Windows documents for the Type I pixel
/// clock (`DISPLAYID_DETAILED_TIMING_TYPE_I`), well inside its 24 bits.
const MAX_DISPLAYID_PIXEL_CLOCK_10_KHZ: u32 = 1_000_000;
/// EDID extension tag of a DisplayID section.
const DISPLAYID_EXTENSION_TAG: u8 = 0x70;
/// DisplayID 1.2, the version the 5K and ultrawide monitors that rely on
/// this block carry; Linux (`drm_displayid`) and Windows (`d3dkmdt.h`) read
/// its Type I timing.
const DISPLAYID_VERSION: u8 = 0x12;
/// DisplayID 1.x data block tag of Type I detailed timings.
const DISPLAYID_TYPE_I_TIMING_TAG: u8 = 0x03;
/// Bytes of one Type I detailed timing.
const DISPLAYID_TYPE_I_TIMING_LEN: usize = 20;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EdidRequest {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub width_mm: f32,
    pub height_mm: f32,
    pub scale: f32,
    pub product_id: u16,
    pub serial: u32,
    /// What the client display this EDID stands for can show. Its gamut
    /// becomes the base block's chromaticity, and its HDR luminance the
    /// HDR10 extension's; `None` keeps sRGB and the reference HDR10 grade.
    pub color: Option<arcen_media::display_color::DisplayColor>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DetailedTiming {
    pub width: u32,
    pub height: u32,
    pub refresh_millihz: u32,
    pub pixel_clock_10_khz: u32,
    pub horizontal_blank: u32,
    pub horizontal_front_porch: u32,
    pub horizontal_sync: u32,
    pub vertical_blank: u32,
    pub vertical_front_porch: u32,
    pub vertical_sync: u32,
}

impl DetailedTiming {
    fn horizontal_total(self) -> u32 {
        self.width + self.horizontal_blank
    }

    fn horizontal_khz(self) -> u32 {
        let pixel_clock_hz = self.pixel_clock_10_khz as u64 * 10_000;
        ((pixel_clock_hz + self.horizontal_total() as u64 / 2)
            / self.horizontal_total() as u64
            / 1000) as u32
    }
}

/// EDID manufacturer ID for the display Arcen synthesizes.
///
/// This is deliberately **not** `TRG`, which earlier builds inherited from the
/// predecessor codebase. `TRG` is not in the UEFI Forum PNP registry, so it was
/// never anyone's to use, and sharing it put Arcen's virtual monitor in the same
/// `DISPLAY\TRG*` namespace as the predecessor's — on a host that has both, the
/// two are indistinguishable in the PnP tree and in `Get-PnpDevice -Class
/// Monitor`.
///
/// `ARN` is likewise unregistered: the UEFI Forum sunset new three-letter PNP ID
/// assignments at the end of 2024, so no new one can be obtained. Release/Security
/// owns any change here, and should confirm against the published PNP ID list
/// that this code is unassigned before general availability.
const MANUFACTURER_ID: [u8; 3] = *b"ARN";

/// The packed manufacturer ID (bytes 8..10, big-endian) of every display
/// Arcen synthesizes.
pub const EDID_MANUFACTURER_ID: u16 = manufacturer_id(MANUFACTURER_ID);

/// The monitor name descriptor of an Arcen display.
pub const MONITOR_NAME: &str = "Arcen";

/// The packed manufacturer ID (bytes 8..10) an EDID names; `None` for one
/// too short to carry it.
#[must_use]
pub fn manufacturer(edid: &[u8]) -> Option<u16> {
    edid.get(8..10)
        .map(|bytes| u16::from_be_bytes([bytes[0], bytes[1]]))
}

/// Whether an EDID is one Arcen synthesized ([`EDID_MANUFACTURER_ID`]).
#[must_use]
pub fn is_arcen(edid: &[u8]) -> bool {
    manufacturer(edid) == Some(EDID_MANUFACTURER_ID)
}

/// Whether an EDID declares HDR10: a CTA-861 extension whose HDR Static
/// Metadata Data Block (extended tag 0x06) lists SMPTE ST 2084 (PQ), the bit
/// Windows reads to offer HDR on an output. A base block alone, a truncated
/// extension or a malformed block collection declares nothing.
#[must_use]
pub fn declares_hdr10(edid: &[u8]) -> bool {
    edid.chunks_exact(EDID_LEN)
        .skip(1)
        .filter(|block| block[0] == 0x02)
        .any(|ext| {
            let end = usize::from(ext[2]).min(EDID_LEN - 1);
            let mut offset = 4usize;
            while offset < end {
                let header = ext[offset];
                let len = usize::from(header & 0x1f);
                let payload = ext.get(offset + 1..offset + 1 + len);
                if let Some(payload) = payload
                    && header >> 5 == 7
                    && payload.first() == Some(&0x06)
                    && payload.get(1).is_some_and(|eotf| eotf & 0x04 != 0)
                {
                    return true;
                }
                offset += 1 + len;
            }
            false
        })
}

pub fn generate(request: EdidRequest) -> Result<[u8; EDID_LEN], String> {
    generate_named(request, MONITOR_NAME)
}

/// [`generate`] with a provider's own monitor name (up to 12 characters are
/// kept), for a provider that recognises its displays by name.
pub fn generate_named(request: EdidRequest, monitor_name: &str) -> Result<[u8; EDID_LEN], String> {
    ArcenEdid::resolve(request, ArcenEdidKind::Sdr).base_only(monitor_name)
}

/// Which of Arcen's EDIDs an [`ArcenEdid`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArcenEdidKind {
    /// [`generate_extended`]'s: a base block, with a DisplayID extension
    /// when the base block cannot describe the mode.
    Sdr,
    /// [`generate_hdr10`]'s: a base block and a CTA-861 HDR10 extension.
    Hdr10,
}

/// Every value an Arcen EDID's bytes follow from: an [`EdidRequest`]
/// resolved to what the generator writes, so the privileged half of a Pier
/// can be asked for a display by these values and make the bytes itself
/// (`edid_provisioning::decide_edid_write`), never take them from the asker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArcenEdid {
    pub kind: ArcenEdidKind,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    /// Physical size, as [`physical_size_mm`] resolves it (1..=4095).
    pub width_mm: u32,
    pub height_mm: u32,
    pub product_id: u16,
    pub serial: u32,
    /// The base block's chromaticity.
    pub primaries: arcen_media::ColorPrimaries,
    /// [`ArcenEdidKind::Hdr10`] only: the CTA-861 peak, frame-average and
    /// minimum luminance codes known, in that order (one to three); empty
    /// for [`ArcenEdidKind::Sdr`].
    pub hdr_luminance_codes: Vec<u8>,
}

impl ArcenEdid {
    /// The EDID [`generate_extended`] (`Sdr`) or [`generate_hdr10`]
    /// (`Hdr10`) makes of `request`.
    #[must_use]
    pub fn resolve(request: EdidRequest, kind: ArcenEdidKind) -> Self {
        let (width_mm, height_mm) = physical_size_mm(request);
        Self {
            kind,
            width: request.width,
            height: request.height,
            refresh_hz: request.refresh_hz,
            width_mm,
            height_mm,
            product_id: request.product_id,
            serial: request.serial,
            primaries: request.color.map_or(
                arcen_media::ColorPrimaries::Bt709,
                arcen_media::display_color::DisplayColor::gamut,
            ),
            hdr_luminance_codes: match kind {
                ArcenEdidKind::Sdr => Vec::new(),
                ArcenEdidKind::Hdr10 => hdr_luminance_codes(request.color),
            },
        }
    }

    /// The EDID's bytes, or why the generator cannot make them.
    pub fn generate(&self) -> Result<Vec<u8>, String> {
        match self.kind {
            ArcenEdidKind::Sdr => self.extended(),
            ArcenEdidKind::Hdr10 => self.hdr10().map(|edid| edid.to_vec()),
        }
    }

    /// The values `edid` was generated from, when it is exactly what
    /// [`ArcenEdid::generate`] makes of them; `None` for any other EDID.
    #[must_use]
    pub fn parse(edid: &[u8]) -> Option<Self> {
        let kind = match edid.len() {
            EDID_LEN => ArcenEdidKind::Sdr,
            EDID_DISPLAYID_LEN if edid[EDID_LEN] == DISPLAYID_EXTENSION_TAG => ArcenEdidKind::Sdr,
            EDID_HDR10_LEN if edid[EDID_LEN] == 0x02 => ArcenEdidKind::Hdr10,
            _ => return None,
        };
        if !is_arcen(edid) {
            return None;
        }
        let dtd = &edid[DETAILED_TIMING_OFFSET..DETAILED_TIMING_OFFSET + DESCRIPTOR_LEN];
        let (width, height, refresh_millihz) = if let Some(timing) = displayid_timings(edid)
            .into_iter()
            .find(|timing| timing.preferred)
        {
            (
                timing.width,
                timing.height,
                u64::from(timing.refresh_millihz()),
            )
        } else {
            let width = u32::from(dtd[2]) | ((u32::from(dtd[4]) & 0xf0) << 4);
            let height = u32::from(dtd[5]) | ((u32::from(dtd[7]) & 0xf0) << 4);
            let horizontal_blank = u32::from(dtd[3]) | ((u32::from(dtd[4]) & 0x0f) << 8);
            let vertical_blank = u32::from(dtd[6]) | ((u32::from(dtd[7]) & 0x0f) << 8);
            let total = u64::from(width + horizontal_blank) * u64::from(height + vertical_blank);
            let clock = u64::from(u16::from_le_bytes([dtd[0], dtd[1]]));
            (width, height, (clock * 10_000_000).checked_div(total)?)
        };
        let primaries = [
            arcen_media::ColorPrimaries::Bt709,
            arcen_media::ColorPrimaries::DisplayP3,
            arcen_media::ColorPrimaries::Bt2020,
        ]
        .into_iter()
        .find(|primaries| {
            let mut encoded = [0u8; EDID_LEN];
            encode_chromaticity(&mut encoded, *primaries);
            encoded[25..35] == edid[25..35]
        })?;
        let hdr_luminance_codes = match kind {
            ArcenEdidKind::Sdr => Vec::new(),
            ArcenEdidKind::Hdr10 => {
                let ext = &edid[EDID_LEN..];
                let payload = usize::from(ext[27] & 0x1f);
                ext.get(31..28 + payload.max(3))?.to_vec()
            }
        };
        let candidate = |refresh_hz: u32| Self {
            kind,
            width,
            height,
            refresh_hz,
            width_mm: u32::from(dtd[12]) | ((u32::from(dtd[14]) >> 4) << 8),
            height_mm: u32::from(dtd[13]) | ((u32::from(dtd[14]) & 0x0f) << 8),
            product_id: u16::from_le_bytes([edid[10], edid[11]]),
            serial: u32::from_le_bytes([edid[12], edid[13], edid[14], edid[15]]),
            primaries,
            hdr_luminance_codes: hdr_luminance_codes.clone(),
        };
        // CVT-RB rounds its pixel clock up, so the timing runs a little above
        // the refresh it was made for; the regeneration decides.
        let nearest = u32::try_from((refresh_millihz + 500) / 1000).ok()?;
        [nearest, nearest.saturating_sub(1), nearest + 1]
            .into_iter()
            .filter(|refresh_hz| *refresh_hz > 0)
            .map(candidate)
            .find(|spec| spec.generate().is_ok_and(|bytes| bytes == edid))
    }

    /// A generator request that resolves back to these values.
    fn request(&self) -> EdidRequest {
        EdidRequest {
            width: self.width,
            height: self.height,
            refresh_hz: self.refresh_hz,
            width_mm: self.width_mm as f32,
            height_mm: self.height_mm as f32,
            scale: 1.0,
            product_id: self.product_id,
            serial: self.serial,
            color: None,
        }
    }

    fn base_only(&self, monitor_name: &str) -> Result<[u8; EDID_LEN], String> {
        let timing = cvt_reduced_blanking(self.width, self.height, self.refresh_hz)?;
        let mut edid = self.base_block(timing, monitor_name)?;
        encode_range_descriptor(&mut edid[90..108], &[timing]);
        edid[127] = checksum(&edid[..127]);
        validate(&edid, self.width, self.height)?;
        Ok(edid)
    }

    fn extended(&self) -> Result<Vec<u8>, String> {
        if self.kind != ArcenEdidKind::Sdr {
            return Err("an SDR EDID carries no HDR10 extension".to_string());
        }
        if cvt_reduced_blanking(self.width, self.height, self.refresh_hz).is_ok() {
            return self.base_only(MONITOR_NAME).map(|edid| edid.to_vec());
        }
        let timing = cvt_reduced_blanking_displayid(self.width, self.height, self.refresh_hz)?;
        let fallback = base_block_fallback(timing.width, timing.height, self.refresh_hz)?;
        let mut base = self.base_block(fallback, MONITOR_NAME)?;
        encode_range_descriptor(&mut base[90..108], &[fallback, timing]);
        base[126] = 1;
        base[127] = checksum(&base[..127]);
        let mut edid = Vec::with_capacity(EDID_DISPLAYID_LEN);
        edid.extend_from_slice(&base);
        edid.extend_from_slice(&displayid_extension(timing));
        validate_extended(&edid, self.width, self.height)?;
        Ok(edid)
    }

    /// The base block with `preferred` as its detailed timing, the monitor
    /// name and the serial; the range descriptor (bytes 90..108) and the
    /// checksum are left to the caller.
    fn base_block(
        &self,
        preferred: DetailedTiming,
        monitor_name: &str,
    ) -> Result<[u8; EDID_LEN], String> {
        let width_mm = self.width_mm;
        let height_mm = self.height_mm;
        if !(1..=MAX_DTD_VALUE).contains(&width_mm) || !(1..=MAX_DTD_VALUE).contains(&height_mm) {
            return Err(format!(
                "physical size {width_mm}x{height_mm} mm is outside 1..={MAX_DTD_VALUE} mm"
            ));
        }
        let expected_codes = match self.kind {
            ArcenEdidKind::Sdr => 0..=0,
            ArcenEdidKind::Hdr10 => 1..=3,
        };
        if !expected_codes.contains(&self.hdr_luminance_codes.len()) {
            return Err(format!(
                "{} HDR luminance codes do not fit a {:?} EDID",
                self.hdr_luminance_codes.len(),
                self.kind
            ));
        }
        let request = self.request();
        let mut edid = [0u8; EDID_LEN];

        edid[..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
        edid[8..10].copy_from_slice(&EDID_MANUFACTURER_ID.to_be_bytes());
        edid[10..12].copy_from_slice(&request.product_id.to_le_bytes());
        edid[12..16].copy_from_slice(&request.serial.to_le_bytes());
        edid[16] = 1;
        edid[17] = 36; // 2026 - 1990
        edid[18] = 1;
        edid[19] = 4;
        edid[20] = 0x80;
        edid[21] = ((width_mm + 5) / 10).min(u8::MAX as u32) as u8;
        edid[22] = ((height_mm + 5) / 10).min(u8::MAX as u32) as u8;
        edid[23] = 120; // gamma 2.20
        // RGB 4:4:4 and YCbCr 4:4:4, preferred timing is native; bit 0 clear:
        // not continuous-frequency, so the range descriptor is optional.
        edid[24] = 0x0a;
        encode_chromaticity(&mut edid, self.primaries);
        edid[35] = 0;
        edid[36] = 0;
        edid[37] = 0;
        for standard_timing in edid[38..54].chunks_exact_mut(2) {
            standard_timing.copy_from_slice(&[0x01, 0x01]);
        }

        encode_detailed_timing(
            &mut edid[DETAILED_TIMING_OFFSET..DETAILED_TIMING_OFFSET + DESCRIPTOR_LEN],
            preferred,
            width_mm,
            height_mm,
        )?;
        encode_text_descriptor(&mut edid[72..90], 0xfc, monitor_name);
        encode_text_descriptor(
            &mut edid[108..126],
            0xff,
            &format!("{:08X}", request.serial),
        );
        edid[126] = 0;
        Ok(edid)
    }
}

/// Checks the parts of a base block every Arcen EDID shares: its length, the
/// fixed header and its checksum.
fn validate_base_block(edid: &[u8]) -> Result<(), String> {
    if edid.len() != EDID_LEN {
        return Err(format!(
            "EDID base block must be {EDID_LEN} bytes, got {}",
            edid.len()
        ));
    }
    if edid[..8] != [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00] {
        return Err("EDID header is invalid".to_string());
    }
    if edid.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte)) != 0 {
        return Err("EDID checksum is invalid".to_string());
    }
    Ok(())
}

pub fn validate(edid: &[u8], expected_width: u32, expected_height: u32) -> Result<(), String> {
    validate_base_block(edid)?;
    let dtd = &edid[DETAILED_TIMING_OFFSET..DETAILED_TIMING_OFFSET + DESCRIPTOR_LEN];
    let width = dtd[2] as u32 | (((dtd[4] >> 4) as u32) << 8);
    let height = dtd[5] as u32 | (((dtd[7] >> 4) as u32) << 8);
    if width != expected_width || height != expected_height {
        return Err(format!(
            "EDID preferred timing is {width}x{height}, expected {expected_width}x{expected_height}"
        ));
    }
    let pixel_clock = u16::from_le_bytes([dtd[0], dtd[1]]);
    if pixel_clock == 0 {
        return Err("EDID preferred timing has a zero pixel clock".to_string());
    }
    Ok(())
}

/// Length of an EDID whose DisplayID extension carries the preferred mode.
pub const EDID_DISPLAYID_LEN: usize = 256;

/// An SDR EDID for any size a DisplayID timing holds.
///
/// A mode the base block's detailed timing can describe gets exactly
/// [`generate`]'s 128 bytes. A larger one (wider or taller than 4095 pixels,
/// or past a 655.35 MHz pixel clock, such as 5120x2880 at 60 Hz) gets 256
/// bytes: a base block whose detailed timing is a describable fallback at
/// the same aspect (2560x1440 for 5K), and one DisplayID 1.2 extension whose
/// Type I timing is the requested mode, marked preferred. A sink that
/// ignores DisplayID still has a valid mode, the fallback. HDR10 needs the
/// CTA-861 extension in the same 256 bytes NvAPI carries, so an HDR10
/// display stays within [`generate_hdr10`]'s limits.
pub fn generate_extended(request: EdidRequest) -> Result<Vec<u8>, String> {
    ArcenEdid::resolve(request, ArcenEdidKind::Sdr).extended()
}

/// [`validate`] for what [`generate_extended`] writes: a base block alone,
/// or a base block and a DisplayID extension whose preferred Type I timing
/// is the expected mode.
pub fn validate_extended(
    edid: &[u8],
    expected_width: u32,
    expected_height: u32,
) -> Result<(), String> {
    if edid.len() == EDID_LEN {
        return validate(edid, expected_width, expected_height);
    }
    if edid.len() != EDID_DISPLAYID_LEN {
        return Err(format!(
            "an extended EDID must be {EDID_LEN} or {EDID_DISPLAYID_LEN} bytes, got {}",
            edid.len()
        ));
    }
    let (base, ext) = edid.split_at(EDID_LEN);
    validate_base_block(base)?;
    if base[126] != 1 {
        return Err("EDID base block must declare exactly one extension".to_string());
    }
    if base[DETAILED_TIMING_OFFSET] == 0 && base[DETAILED_TIMING_OFFSET + 1] == 0 {
        return Err("EDID fallback timing has a zero pixel clock".to_string());
    }
    if ext[0] != DISPLAYID_EXTENSION_TAG {
        return Err("EDID extension is not a DisplayID section".to_string());
    }
    if ext.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte)) != 0 {
        return Err("DisplayID extension block checksum is invalid".to_string());
    }
    let section_end = 5 + usize::from(ext[2]);
    if section_end > EDID_LEN - 2 {
        return Err("DisplayID section overruns its extension block".to_string());
    }
    if ext[1..=section_end]
        .iter()
        .fold(0u8, |sum, byte| sum.wrapping_add(*byte))
        != 0
    {
        return Err("DisplayID section checksum is invalid".to_string());
    }
    let timing = displayid_timings(edid)
        .into_iter()
        .find(|timing| timing.preferred)
        .ok_or_else(|| "DisplayID extension has no preferred detailed timing".to_string())?;
    if (timing.width, timing.height) != (expected_width, expected_height) {
        return Err(format!(
            "DisplayID preferred timing is {}x{}, expected {expected_width}x{expected_height}",
            timing.width, timing.height
        ));
    }
    if timing.pixel_clock_10_khz < 100 {
        return Err("DisplayID preferred timing has a pixel clock below 1 MHz".to_string());
    }
    Ok(())
}

/// The preferred mode an EDID describes: the DisplayID Type I timing marked
/// preferred (else the first) when an extension carries one, otherwise the
/// base block's first detailed timing. Reads without trusting the length or
/// the checksums.
#[must_use]
pub fn preferred_size(edid: &[u8]) -> Option<(u32, u32)> {
    let timings = displayid_timings(edid);
    if let Some(timing) = timings
        .iter()
        .find(|timing| timing.preferred)
        .or_else(|| timings.first())
    {
        return Some((timing.width, timing.height));
    }
    let dtd = edid.get(DETAILED_TIMING_OFFSET..DETAILED_TIMING_OFFSET + DESCRIPTOR_LEN)?;
    if dtd[0] == 0 && dtd[1] == 0 {
        return None;
    }
    Some((
        u32::from(dtd[2]) | ((u32::from(dtd[4]) & 0xf0) << 4),
        u32::from(dtd[5]) | ((u32::from(dtd[7]) & 0xf0) << 4),
    ))
}

/// The largest describable mode at the same aspect: the requested size
/// divided by the smallest whole factor whose timing the base block holds.
fn base_block_fallback(width: u32, height: u32, refresh_hz: u32) -> Result<DetailedTiming, String> {
    (2..=16u32)
        .find_map(|divisor| {
            let fallback_width = ((width + divisor / 2) / divisor).max(1);
            let fallback_height = ((height + divisor / 2) / divisor).max(1);
            cvt_reduced_blanking(fallback_width, fallback_height, refresh_hz).ok()
        })
        .ok_or_else(|| {
            format!(
                "no fallback mode for {width}x{height} at {refresh_hz} Hz fits the EDID base block"
            )
        })
}

/// One DisplayID section holding one Type I detailed timing, `timing`,
/// marked preferred.
fn displayid_extension(timing: DetailedTiming) -> [u8; EDID_LEN] {
    let mut ext = [0u8; EDID_LEN];
    ext[0] = DISPLAYID_EXTENSION_TAG;
    ext[1] = DISPLAYID_VERSION;
    // Section payload: one data block, its 3-byte header and one timing.
    ext[2] = (3 + DISPLAYID_TYPE_I_TIMING_LEN) as u8;
    ext[3] = 0x00; // product type: extension section
    ext[4] = 0x00; // no further DisplayID sections
    ext[5] = DISPLAYID_TYPE_I_TIMING_TAG;
    ext[6] = 0x00; // block revision
    ext[7] = DISPLAYID_TYPE_I_TIMING_LEN as u8;
    encode_displayid_type_i(&mut ext[8..8 + DISPLAYID_TYPE_I_TIMING_LEN], timing);
    // The section checksum follows the payload and makes bytes 1 through
    // itself sum to zero (Linux `validate_displayid`).
    let section_end = 5 + usize::from(ext[2]);
    ext[section_end] = checksum(&ext[1..section_end]);
    ext[127] = checksum(&ext[..127]);
    ext
}

/// A Type I detailed timing (Linux `struct displayid_detailed_timings_1`,
/// Windows `DISPLAYID_DETAILED_TIMING_TYPE_I`): every field the value minus
/// one, sync polarity in bit 15 of each sync offset.
fn encode_displayid_type_i(bytes: &mut [u8], timing: DetailedTiming) {
    let minus_one = |value: u32| (value.saturating_sub(1).min(0xffff) as u16).to_le_bytes();
    let clock = timing.pixel_clock_10_khz.saturating_sub(1).to_le_bytes();
    bytes[0..3].copy_from_slice(&clock[..3]);
    // Preferred, progressive, no stereo, and the aspect code.
    bytes[3] = 0x80 | displayid_aspect_code(timing.width, timing.height);
    bytes[4..6].copy_from_slice(&minus_one(timing.width));
    bytes[6..8].copy_from_slice(&minus_one(timing.horizontal_blank));
    let mut horizontal_offset = minus_one(timing.horizontal_front_porch);
    // Positive horizontal sync, negative vertical, as the base block's CVT-RB.
    horizontal_offset[1] |= 0x80;
    bytes[8..10].copy_from_slice(&horizontal_offset);
    bytes[10..12].copy_from_slice(&minus_one(timing.horizontal_sync));
    bytes[12..14].copy_from_slice(&minus_one(timing.height));
    bytes[14..16].copy_from_slice(&minus_one(timing.vertical_blank));
    bytes[16..18].copy_from_slice(&minus_one(timing.vertical_front_porch));
    bytes[18..20].copy_from_slice(&minus_one(timing.vertical_sync));
}

/// DisplayID 1.x aspect-ratio code of an exact ratio; 8 (undefined: read
/// the active sizes) for any other.
fn displayid_aspect_code(width: u32, height: u32) -> u8 {
    const RATIOS: [(u64, u64, u8); 8] = [
        (1, 1, 0),
        (5, 4, 1),
        (4, 3, 2),
        (15, 9, 3),
        (16, 9, 4),
        (16, 10, 5),
        (64, 27, 6),
        (256, 135, 7),
    ];
    RATIOS
        .iter()
        .find(|(ratio_width, ratio_height, _)| {
            u64::from(width) * ratio_height == u64::from(height) * ratio_width
        })
        .map_or(8, |(_, _, code)| *code)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DisplayIdTiming {
    width: u32,
    height: u32,
    pixel_clock_10_khz: u32,
    horizontal_blank: u32,
    vertical_blank: u32,
    preferred: bool,
}

impl DisplayIdTiming {
    fn refresh_millihz(self) -> u32 {
        let total = u64::from(self.width + self.horizontal_blank)
            * u64::from(self.height + self.vertical_blank);
        (u64::from(self.pixel_clock_10_khz) * 10_000_000)
            .checked_div(total)
            .map_or(0, |millihz| millihz.min(u64::from(u32::MAX)) as u32)
    }
}

/// Every Type I detailed timing in an EDID's DisplayID extensions, read
/// with bounds checks only.
fn displayid_timings(edid: &[u8]) -> Vec<DisplayIdTiming> {
    let mut timings = Vec::new();
    for ext in edid
        .chunks_exact(EDID_LEN)
        .skip(1)
        .filter(|block| block[0] == DISPLAYID_EXTENSION_TAG)
    {
        let section_end = (5 + usize::from(ext[2])).min(EDID_LEN - 1);
        let mut offset = 5usize;
        while offset + 3 <= section_end {
            let tag = ext[offset];
            let payload_start = offset + 3;
            let payload_end = payload_start + usize::from(ext[offset + 2]);
            if payload_end > section_end {
                break;
            }
            if tag == DISPLAYID_TYPE_I_TIMING_TAG {
                timings.extend(
                    ext[payload_start..payload_end]
                        .chunks_exact(DISPLAYID_TYPE_I_TIMING_LEN)
                        .map(|bytes| DisplayIdTiming {
                            pixel_clock_10_khz: u32::from_le_bytes([
                                bytes[0], bytes[1], bytes[2], 0,
                            ]) + 1,
                            preferred: bytes[3] & 0x80 != 0,
                            width: u32::from(u16::from_le_bytes([bytes[4], bytes[5]])) + 1,
                            horizontal_blank: u32::from(u16::from_le_bytes([bytes[6], bytes[7]]))
                                + 1,
                            height: u32::from(u16::from_le_bytes([bytes[12], bytes[13]])) + 1,
                            vertical_blank: u32::from(u16::from_le_bytes([bytes[14], bytes[15]]))
                                + 1,
                        }),
                );
            }
            offset = payload_end;
        }
    }
    timings
}

/// A range descriptor covering every timing in `timings`, with the EDID 1.4
/// +255 offsets (byte 4) for a rate past 255. When a timing is past what any
/// range descriptor states ([`range_descriptor_holds`]; 5120x2880 at 240 Hz
/// needs 4.1 GHz and 777 kHz), a dummy descriptor (tag 0x10) takes its
/// place: an Arcen EDID is not continuous-frequency (byte 24 bit 0), so
/// EDID 1.4 does not require range limits, and stating ones below the
/// preferred timing would declare that mode out of range.
fn encode_range_descriptor(descriptor: &mut [u8], timings: &[DetailedTiming]) {
    fn rates(min: u32, max: u32) -> (u8, u8, u8) {
        let max_offset = max > 255;
        let min_offset = max_offset && min > 255;
        let flags = match (max_offset, min_offset) {
            (false, _) => 0b00,
            (true, false) => 0b10,
            (true, true) => 0b11,
        };
        let encode =
            |value: u32, offset: bool| (if offset { value - 255 } else { value }).min(255) as u8;
        (encode(min, min_offset), encode(max, max_offset), flags)
    }

    descriptor.fill(0);
    if !timings.iter().copied().all(range_descriptor_holds) {
        descriptor[3] = 0x10;
        return;
    }
    descriptor[..5].copy_from_slice(&[0, 0, 0, 0xfd, 0]);
    let refresh = timings
        .iter()
        .map(|timing| timing.refresh_millihz.div_ceil(1000));
    let (refresh_low, refresh_high, refresh_flags) = rates(
        refresh.clone().min().unwrap_or(0).saturating_sub(5),
        refresh.max().unwrap_or(0).saturating_add(5),
    );
    let khz = timings.iter().map(|timing| timing.horizontal_khz());
    let (line_low, line_high, line_flags) = rates(
        khz.clone().min().unwrap_or(0).saturating_sub(5),
        khz.max().unwrap_or(0).saturating_add(5),
    );
    descriptor[4] = (line_flags << 2) | refresh_flags;
    descriptor[5] = refresh_low;
    descriptor[6] = refresh_high;
    descriptor[7] = line_low;
    descriptor[8] = line_high;
    descriptor[9] = timings
        .iter()
        .map(|timing| timing.pixel_clock_10_khz.div_ceil(1000))
        .max()
        .unwrap_or(0)
        .min(255) as u8;
    descriptor[10] = 0x04; // CVT support, as the base generator
}

pub fn cvt_reduced_blanking(
    width: u32,
    height: u32,
    refresh_hz: u32,
) -> Result<DetailedTiming, String> {
    cvt_reduced_blanking_within(width, height, refresh_hz, DTD_FORMAT)
}

/// [`cvt_reduced_blanking`] within what a DisplayID Type I detailed timing
/// holds: 16-bit active and blanking sizes and a pixel clock up to the
/// 10 GHz Windows documents for the 24-bit field
/// (`DISPLAYID_DETAILED_TIMING_TYPE_I`). The base block cannot describe
/// such a mode; [`generate_extended`] writes it in a DisplayID extension.
pub fn cvt_reduced_blanking_displayid(
    width: u32,
    height: u32,
    refresh_hz: u32,
) -> Result<DetailedTiming, String> {
    cvt_reduced_blanking_within(width, height, refresh_hz, DISPLAYID_FORMAT)
}

/// What one detailed-timing format holds, and how its limits are named.
#[derive(Clone, Copy, Debug)]
struct TimingFormat {
    max_value: u32,
    max_pixel_clock_10_khz: u32,
    size_limit: &'static str,
    blank_limit: &'static str,
    clock_limit: &'static str,
}

const DTD_FORMAT: TimingFormat = TimingFormat {
    max_value: MAX_DTD_VALUE,
    max_pixel_clock_10_khz: MAX_DTD_PIXEL_CLOCK_10_KHZ,
    size_limit: "EDID 1.4 detailed-timing 12-bit limit",
    blank_limit: "EDID limits",
    clock_limit: "EDID 1.4 limits",
};

const DISPLAYID_FORMAT: TimingFormat = TimingFormat {
    max_value: MAX_DISPLAYID_VALUE,
    max_pixel_clock_10_khz: MAX_DISPLAYID_PIXEL_CLOCK_10_KHZ,
    size_limit: "DisplayID detailed-timing 16-bit limit",
    blank_limit: "DisplayID limits",
    clock_limit: "DisplayID limits",
};

fn cvt_reduced_blanking_within(
    width: u32,
    height: u32,
    refresh_hz: u32,
    format: TimingFormat,
) -> Result<DetailedTiming, String> {
    if width == 0 || height == 0 || refresh_hz == 0 {
        return Err("timing dimensions and refresh must be non-zero".to_string());
    }
    if width > format.max_value || height > format.max_value {
        return Err(format!(
            "{width}x{height} exceeds the {} (at most {} pixels a side)",
            format.size_limit, format.max_value
        ));
    }

    let vertical_sync = cvt_vertical_sync(width, height);
    let frame_period_us = 1_000_000.0 / refresh_hz as f64;
    let estimated_line_us = (frame_period_us - CVT_RB_MIN_VERTICAL_BLANK_US) / height as f64;
    if estimated_line_us <= 0.0 {
        return Err("requested refresh leaves no time for active scanout".to_string());
    }
    let minimum_vertical_blank = (CVT_RB_MIN_VERTICAL_BLANK_US / estimated_line_us).ceil() as u32;
    let vertical_blank = minimum_vertical_blank.max(
        CVT_RB_VERTICAL_FRONT_PORCH
            .saturating_add(vertical_sync)
            .saturating_add(6),
    );
    if vertical_blank > format.max_value {
        return Err(format!(
            "calculated vertical blanking exceeds {}",
            format.blank_limit
        ));
    }

    let horizontal_total = width + CVT_RB_HORIZONTAL_BLANK;
    let vertical_total = height + vertical_blank;
    let ideal_clock_mhz =
        horizontal_total as f64 * vertical_total as f64 * refresh_hz as f64 / 1_000_000.0;
    let pixel_clock_10_khz = (ideal_clock_mhz * 100.0).ceil().min(u32::MAX as f64) as u32;
    if pixel_clock_10_khz > format.max_pixel_clock_10_khz {
        return Err(format!(
            "calculated {:.2}MHz pixel clock exceeds {} (at most {:.2}MHz)",
            pixel_clock_10_khz as f64 / 100.0,
            format.clock_limit,
            format.max_pixel_clock_10_khz as f64 / 100.0
        ));
    }
    let refresh_millihz = ((pixel_clock_10_khz as u64 * 10_000 * 1000)
        / (horizontal_total as u64 * vertical_total as u64)) as u32;

    let timing = DetailedTiming {
        width,
        height,
        refresh_millihz,
        pixel_clock_10_khz,
        horizontal_blank: CVT_RB_HORIZONTAL_BLANK,
        horizontal_front_porch: CVT_RB_HORIZONTAL_FRONT_PORCH,
        horizontal_sync: CVT_RB_HORIZONTAL_SYNC,
        vertical_blank,
        vertical_front_porch: CVT_RB_VERTICAL_FRONT_PORCH,
        vertical_sync,
    };
    Ok(timing)
}

/// The most an EDID 1.4 range descriptor states: a rate byte plus the
/// +255 offset (Hz or kHz), and a pixel clock byte in 10 MHz steps.
const MAX_RANGE_RATE: u32 = 255 + 255;
const MAX_RANGE_PIXEL_CLOCK_10_MHZ: u32 = 255;

/// Whether an EDID range descriptor can state maxima at or above `timing`.
fn range_descriptor_holds(timing: DetailedTiming) -> bool {
    timing.refresh_millihz.div_ceil(1000) <= MAX_RANGE_RATE
        && timing.horizontal_khz() <= MAX_RANGE_RATE
        && timing.pixel_clock_10_khz.div_ceil(1000) <= MAX_RANGE_PIXEL_CLOCK_10_MHZ
}

pub fn physical_size_mm(request: EdidRequest) -> (u32, u32) {
    let scale = if request.scale.is_finite() && request.scale > 0.0 {
        request.scale
    } else {
        1.0
    };
    let fallback_width = request.width as f32 * 25.4 / (96.0 * scale);
    let fallback_height = request.height as f32 * 25.4 / (96.0 * scale);
    let width = if request.width_mm.is_finite() && request.width_mm > 0.0 {
        request.width_mm
    } else {
        fallback_width
    };
    let height = if request.height_mm.is_finite() && request.height_mm > 0.0 {
        request.height_mm
    } else {
        fallback_height
    };
    (
        width.round().clamp(1.0, MAX_DTD_VALUE as f32) as u32,
        height.round().clamp(1.0, MAX_DTD_VALUE as f32) as u32,
    )
}

fn cvt_vertical_sync(width: u32, height: u32) -> u32 {
    let aspect = width as f64 / height as f64;
    [
        (4.0 / 3.0, 4),
        (16.0 / 9.0, 5),
        (16.0 / 10.0, 6),
        (5.0 / 4.0, 7),
        (15.0 / 9.0, 7),
    ]
    .into_iter()
    .min_by(|(left, _), (right, _)| (aspect - left).abs().total_cmp(&(aspect - right).abs()))
    .filter(|(candidate, _)| (aspect - candidate).abs() < 0.025)
    .map_or(10, |(_, sync)| sync)
}

const fn manufacturer_id(code: [u8; 3]) -> u16 {
    const fn letter(byte: u8) -> u16 {
        (byte.to_ascii_uppercase().saturating_sub(b'@') & 0x1f) as u16
    }
    (letter(code[0]) << 10) | (letter(code[1]) << 5) | letter(code[2])
}

/// Red, green, blue and white CIE 1931 xy chromaticities of a gamut.
fn chromaticities(primaries: arcen_media::ColorPrimaries) -> [(f64, f64); 4] {
    const D65: (f64, f64) = (0.3127, 0.3290);
    match primaries {
        arcen_media::ColorPrimaries::Bt709 => [(0.640, 0.330), (0.300, 0.600), (0.150, 0.060), D65],
        arcen_media::ColorPrimaries::DisplayP3 => {
            [(0.680, 0.320), (0.265, 0.690), (0.150, 0.060), D65]
        }
        arcen_media::ColorPrimaries::Bt2020 => {
            [(0.708, 0.292), (0.170, 0.797), (0.131, 0.046), D65]
        }
    }
}

/// Writes bytes 25..35: each coordinate as a ten-bit binary fraction, the
/// two low bits of each packed into bytes 25 and 26.
fn encode_chromaticity(edid: &mut [u8; EDID_LEN], primaries: arcen_media::ColorPrimaries) {
    let codes: Vec<u16> = chromaticities(primaries)
        .iter()
        .flat_map(|&(x, y)| [x, y])
        .map(|value| (value * 1024.0).round().clamp(0.0, 1023.0) as u16)
        .collect();
    let low = |pair: &[u16]| {
        pair.iter()
            .fold(0u8, |byte, code| (byte << 2) | (*code & 0b11) as u8)
    };
    edid[25] = low(&codes[0..4]);
    edid[26] = low(&codes[4..8]);
    for (index, code) in codes.iter().enumerate() {
        edid[27 + index] = (code >> 2) as u8;
    }
}

fn encode_detailed_timing(
    descriptor: &mut [u8],
    timing: DetailedTiming,
    width_mm: u32,
    height_mm: u32,
) -> Result<(), String> {
    let h_back_porch = timing
        .horizontal_blank
        .checked_sub(timing.horizontal_front_porch + timing.horizontal_sync)
        .ok_or_else(|| "horizontal porch exceeds blanking".to_string())?;
    let v_back_porch = timing
        .vertical_blank
        .checked_sub(timing.vertical_front_porch + timing.vertical_sync)
        .ok_or_else(|| "vertical porch exceeds blanking".to_string())?;
    if h_back_porch == 0 || v_back_porch == 0 {
        return Err("timing requires non-zero back porches".to_string());
    }
    descriptor.fill(0);
    descriptor[0..2].copy_from_slice(&(timing.pixel_clock_10_khz as u16).to_le_bytes());
    descriptor[2] = timing.width as u8;
    descriptor[3] = timing.horizontal_blank as u8;
    descriptor[4] =
        (((timing.width >> 8) & 0x0f) << 4 | ((timing.horizontal_blank >> 8) & 0x0f)) as u8;
    descriptor[5] = timing.height as u8;
    descriptor[6] = timing.vertical_blank as u8;
    descriptor[7] =
        (((timing.height >> 8) & 0x0f) << 4 | ((timing.vertical_blank >> 8) & 0x0f)) as u8;
    descriptor[8] = timing.horizontal_front_porch as u8;
    descriptor[9] = timing.horizontal_sync as u8;
    descriptor[10] =
        ((timing.vertical_front_porch & 0x0f) << 4 | (timing.vertical_sync & 0x0f)) as u8;
    descriptor[11] = ((((timing.horizontal_front_porch >> 8) & 0x03) << 6)
        | (((timing.horizontal_sync >> 8) & 0x03) << 4)
        | (((timing.vertical_front_porch >> 4) & 0x03) << 2)
        | ((timing.vertical_sync >> 4) & 0x03)) as u8;
    descriptor[12] = width_mm as u8;
    descriptor[13] = height_mm as u8;
    descriptor[14] = ((((width_mm >> 8) & 0x0f) << 4) | ((height_mm >> 8) & 0x0f)) as u8;
    descriptor[17] = 0x1a; // digital separate sync, positive H / negative V
    Ok(())
}

fn encode_text_descriptor(descriptor: &mut [u8], tag: u8, value: &str) {
    descriptor.fill(b' ');
    descriptor[..5].copy_from_slice(&[0, 0, 0, tag, 0]);
    let bytes = value.as_bytes();
    let length = bytes.len().min(12);
    descriptor[5..5 + length].copy_from_slice(&bytes[..length]);
    descriptor[5 + length] = b'\n';
}

fn checksum(bytes: &[u8]) -> u8 {
    0u8.wrapping_sub(bytes.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(width: u32, height: u32) -> EdidRequest {
        EdidRequest {
            width,
            height,
            refresh_hz: 60,
            width_mm: 345.0,
            height_mm: 224.0,
            scale: 2.0,
            product_id: 0x2338,
            serial: 0x3600_2338,
            color: None,
        }
    }

    #[test]
    fn identifies_the_display_as_arcen_not_the_predecessor_namespace() {
        let edid = generate(request(2560, 1440)).unwrap();
        // Windows derives DISPLAY\<XXXNNNN> from these two bytes, so sharing the
        // predecessor's `TRG` made Arcen's monitor indistinguishable from it.
        assert_eq!(
            u16::from_be_bytes([edid[8], edid[9]]),
            manufacturer_id(*b"ARN"),
            "manufacturer id must be Arcen's"
        );
        assert_ne!(
            u16::from_be_bytes([edid[8], edid[9]]),
            manufacturer_id(*b"TRG"),
            "must not reuse the predecessor's manufacturer id"
        );
        // The human-readable descriptor already said Arcen; keep it that way.
        assert!(
            edid[72..90].windows(5).any(|window| window == b"Arcen"),
            "monitor name descriptor must name Arcen"
        );
    }

    #[test]
    fn generates_valid_arbitrary_client_edid() {
        let edid = generate(request(3600, 2338)).unwrap();
        validate(&edid, 3600, 2338).unwrap();
        assert_eq!(
            edid.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte)),
            0
        );
        assert_eq!((edid[21], edid[22]), (35, 22));
    }

    #[test]
    fn encodes_requested_timing_with_bounded_refresh_error() {
        let timing = cvt_reduced_blanking(3600, 2338, 60).unwrap();
        assert_eq!((timing.width, timing.height), (3600, 2338));
        assert!(timing.refresh_millihz.abs_diff(60_000) <= 5);
        assert!(timing.pixel_clock_10_khz > 0);
        assert_eq!(timing.horizontal_blank, 160);
    }

    #[test]
    fn derives_physical_size_from_retina_scale_when_unknown() {
        let mut value = request(3600, 2338);
        value.width_mm = 0.0;
        value.height_mm = 0.0;
        let edid = generate(value).unwrap();
        assert_eq!((edid[21], edid[22]), (48, 31));
    }

    /// The synthesized physical size is the *only* channel by which a
    /// requested scale reaches Windows: Windows divides the current mode by
    /// the EDID's physical size to get DPI, then recommends a scale from it.
    ///
    /// Every multi-monitor path used to pass `scale: 1.0`, which produces a
    /// display declaring exactly 96 DPI — so Windows recommended 100% no
    /// matter what the client asked for. Measured on pier-windows.example.internal as 200%
    /// requested and 100% applied.
    #[test]
    fn implied_dpi_follows_the_requested_scale_not_a_hardcoded_96() {
        // Physical size lands in EDID bytes 21/22 in whole centimetres, so
        // recover DPI from the centimetre value the generator actually wrote.
        let implied_dpi = |scale: f32| {
            let mut value = request(1920, 1080);
            value.width_mm = 0.0;
            value.height_mm = 0.0;
            value.scale = scale;
            let edid = generate(value).unwrap();
            f64::from(1920) / (f64::from(edid[21]) * 10.0 / 25.4)
        };

        let at_100 = implied_dpi(1.0);
        assert!(
            (at_100 - 96.0).abs() < 2.0,
            "100% must imply ~96 DPI, got {at_100}",
        );

        // The regression that mattered: 200% must imply ~192 DPI so Windows
        // recommends 200%, not 96 DPI / 100%.
        let at_200 = implied_dpi(2.0);
        assert!(
            (at_200 - 192.0).abs() < 4.0,
            "200% must imply ~192 DPI so Windows recommends 200%, got {at_200}",
        );
        assert!(
            at_200 > at_100 * 1.8,
            "a doubled scale must roughly double implied DPI: {at_100} -> {at_200}",
        );
    }

    #[test]
    fn rejects_modes_that_base_edid_cannot_represent() {
        let error = generate(request(7680, 4320)).unwrap_err();
        assert_eq!(
            error,
            "7680x4320 exceeds the EDID 1.4 detailed-timing 12-bit limit (at most 4095 pixels \
             a side)"
        );
        let error = cvt_reduced_blanking(3600, 2338, 120).unwrap_err();
        assert!(
            error.ends_with("pixel clock exceeds EDID 1.4 limits (at most 655.35MHz)"),
            "{error}"
        );
    }

    #[test]
    fn validation_detects_checksum_and_timing_corruption() {
        let mut edid = generate(request(3600, 2338)).unwrap();
        edid[20] ^= 1;
        assert!(
            validate(&edid, 3600, 2338)
                .unwrap_err()
                .contains("checksum")
        );

        let mut edid = generate(request(3600, 2338)).unwrap();
        edid[DETAILED_TIMING_OFFSET + 2] = 0;
        edid[127] = checksum(&edid[..127]);
        assert!(
            validate(&edid, 3600, 2338)
                .unwrap_err()
                .contains("preferred timing")
        );
    }

    #[test]
    fn a_5k_display_is_described_by_a_displayid_extension() {
        let edid = generate_extended(request(5120, 2880)).unwrap();
        assert_eq!(edid.len(), EDID_DISPLAYID_LEN);
        validate_extended(&edid, 5120, 2880).unwrap();
        for block in edid.chunks_exact(EDID_LEN) {
            assert_eq!(block.iter().fold(0u8, |sum, b| sum.wrapping_add(*b)), 0);
        }
        assert_eq!(edid[126], 1, "one extension");
        assert_eq!(edid[EDID_LEN], DISPLAYID_EXTENSION_TAG);
        // The base block keeps a mode any sink can show, at the same aspect.
        validate(&edid[..EDID_LEN], 2560, 1440).unwrap();
        assert_eq!(preferred_size(&edid[..EDID_LEN]), Some((2560, 1440)));
        // The DisplayID timing is the requested CVT-RB mode, preferred.
        let expected = cvt_reduced_blanking_displayid(5120, 2880, 60).unwrap();
        let timings = displayid_timings(&edid);
        assert_eq!(
            timings,
            vec![DisplayIdTiming {
                width: 5120,
                height: 2880,
                pixel_clock_10_khz: expected.pixel_clock_10_khz,
                horizontal_blank: expected.horizontal_blank,
                vertical_blank: expected.vertical_blank,
                preferred: true,
            }]
        );
        assert_eq!(edid[EDID_LEN + 8 + 3] & 0x0f, 4, "16:9 aspect code");
        assert_eq!(preferred_size(&edid), Some((5120, 2880)));
        // The range descriptor covers both modes.
        let range = &edid[90..108];
        assert_eq!(range[3], 0xfd);
        assert!(u32::from(range[8]) >= expected.horizontal_khz());
        assert!(
            u32::from(range[7])
                <= cvt_reduced_blanking(2560, 1440, 60)
                    .unwrap()
                    .horizontal_khz()
        );
        assert!(u32::from(range[9]) * 1000 >= expected.pixel_clock_10_khz);
    }

    #[test]
    fn a_mode_the_base_block_describes_keeps_its_128_bytes() {
        let edid = generate_extended(request(3600, 2338)).unwrap();
        assert_eq!(edid, generate(request(3600, 2338)).unwrap().to_vec());
        assert_eq!(preferred_size(&edid), Some((3600, 2338)));
        validate_extended(&edid, 3600, 2338).unwrap();
    }

    #[test]
    fn a_damaged_displayid_section_is_refused() {
        let mut edid = generate_extended(request(5120, 2880)).unwrap();
        edid[EDID_LEN + 12] ^= 1;
        edid[EDID_LEN + 127] = checksum(&edid[EDID_LEN..EDID_LEN + 127]);
        assert!(
            validate_extended(&edid, 5120, 2880)
                .unwrap_err()
                .contains("section checksum")
        );
        assert!(
            cvt_reduced_blanking_displayid(70_000, 100, 60)
                .unwrap_err()
                .contains("DisplayID detailed-timing 16-bit limit")
        );
    }

    /// Maxima the base block's range descriptor states: refresh (Hz), line
    /// rate (kHz) and pixel clock (10 kHz units), with the +255 offsets.
    fn stated_maxima(edid: &[u8]) -> (u32, u32, u32) {
        let range = &edid[90..108];
        assert_eq!(range[3], 0xfd, "range descriptor");
        let offset = |bit: u8| if range[4] & bit != 0 { 255 } else { 0 };
        (
            u32::from(range[6]) + offset(0b0010),
            u32::from(range[8]) + offset(0b1000),
            u32::from(range[9]) * 1000,
        )
    }

    /// N-09: no Arcen EDID carries a preferred timing above the maxima its
    /// own range descriptor states, at a high refresh in the base block
    /// (line rates past 255 kHz) or in a DisplayID extension.
    #[test]
    fn the_range_descriptor_states_maxima_at_or_above_the_preferred_timing() {
        for (width, height, refresh_hz) in [
            (1920, 1080, 240),
            (1280, 720, 300),
            (800, 600, 500),
            (5120, 2880, 60),
            (5120, 2880, 144),
            (7680, 4320, 60),
        ] {
            let edid = generate_extended(EdidRequest {
                refresh_hz,
                ..request(width, height)
            })
            .unwrap();
            let timing = cvt_reduced_blanking(width, height, refresh_hz)
                .or_else(|_| cvt_reduced_blanking_displayid(width, height, refresh_hz))
                .unwrap();
            let (refresh_limit, line_limit, clock_limit) = stated_maxima(&edid);
            let mode = format!("{width}x{height}@{refresh_hz}");
            assert!(
                refresh_limit * 1000 >= timing.refresh_millihz,
                "{mode}: {refresh_limit} Hz"
            );
            assert!(
                line_limit >= timing.horizontal_khz(),
                "{mode}: {line_limit} kHz"
            );
            assert!(
                clock_limit >= timing.pixel_clock_10_khz,
                "{mode}: {clock_limit}"
            );
        }
    }

    /// N-09, R-02: a mode past what any range descriptor states (5120x2880
    /// at 240 Hz needs 4.1 GHz and 777 kHz; 3840x2160 at 240 Hz and
    /// 2560x1440 at 360 Hz pass 510 kHz) is still admitted, and written
    /// without range limits rather than with maxima below its own timing.
    /// Only a mode no timing format holds is refused.
    #[test]
    fn a_mode_past_what_a_range_descriptor_states_is_written_without_one() {
        for (width, height, refresh_hz) in [(5120, 2880, 240), (3840, 2160, 240), (2560, 1440, 360)]
        {
            let mode = format!("{width}x{height}@{refresh_hz}");
            cvt_reduced_blanking_displayid(width, height, refresh_hz).expect(&mode);
            let edid = generate_extended(EdidRequest {
                refresh_hz,
                ..request(width, height)
            })
            .expect(&mode);
            validate_extended(&edid, width, height).expect(&mode);
            assert_eq!(preferred_size(&edid), Some((width, height)), "{mode}");
            assert_eq!(edid[24] & 0x01, 0, "{mode}: not continuous-frequency");
            for descriptor in edid[54..126].chunks_exact(DESCRIPTOR_LEN) {
                assert_ne!(descriptor[..4], [0, 0, 0, 0xfd], "{mode}: no range limits");
            }
            assert_eq!(
                &edid[90..95],
                &[0, 0, 0, 0x10, 0],
                "{mode}: dummy descriptor"
            );
        }
        let edid = generate(EdidRequest {
            refresh_hz: 600,
            ..request(640, 480)
        })
        .unwrap();
        assert_eq!(&edid[90..95], &[0, 0, 0, 0x10, 0], "a base-block mode too");
        assert!(
            cvt_reduced_blanking_displayid(7680, 4320, 480)
                .unwrap_err()
                .contains("exceeds DisplayID limits")
        );
    }

    /// N-02: what the agent generated, the broker can be asked for by value
    /// and makes byte for byte; anything else is not an Arcen display.
    #[test]
    fn an_arcen_edid_parses_to_the_values_that_regenerate_it() {
        use arcen_media::display_color::{DisplayColor, DisplayColorMsg, DisplayGamutMsg};
        let colors = [
            None,
            Some(DisplayColor::from_msg(&DisplayColorMsg {
                gamut: DisplayGamutMsg::DisplayP3,
                hdr_headroom: 16.0,
                ..Default::default()
            })),
            Some(DisplayColor::from_msg(&DisplayColorMsg {
                gamut: DisplayGamutMsg::Bt2020,
                hdr_headroom: 10.0,
                peak_nits: Some(1000.0),
                max_frame_average_nits: Some(400.0),
                min_nits: Some(0.005),
            })),
        ];
        for color in colors {
            for (width, height, refresh_hz) in [
                (2560, 1440, 60),
                (3456, 2234, 120),
                (1920, 1080, 240),
                (5120, 2880, 60),
                (5120, 2880, 240),
                (1280, 720, 24),
            ] {
                let request = EdidRequest {
                    refresh_hz,
                    color,
                    width_mm: 345.4,
                    ..request(width, height)
                };
                for kind in [ArcenEdidKind::Sdr, ArcenEdidKind::Hdr10] {
                    let resolved = ArcenEdid::resolve(request, kind);
                    let Ok(bytes) = resolved.generate() else {
                        continue;
                    };
                    let expected = match kind {
                        ArcenEdidKind::Sdr => generate_extended(request).unwrap(),
                        ArcenEdidKind::Hdr10 => generate_hdr10(request).unwrap().to_vec(),
                    };
                    assert_eq!(bytes, expected);
                    assert_eq!(
                        ArcenEdid::parse(&bytes),
                        Some(resolved),
                        "{width}x{height}@{refresh_hz} {kind:?}"
                    );
                }
            }
        }

        let base = request(2560, 1440);
        let named = generate_named(base, "Other").unwrap();
        assert_eq!(ArcenEdid::parse(&named), None, "another monitor name");
        let mut damaged = generate(base).unwrap();
        damaged[21] ^= 1;
        damaged[127] = checksum(&damaged[..127]);
        assert_eq!(ArcenEdid::parse(&damaged), None, "a changed byte");
        let mut foreign = generate(base).unwrap();
        foreign[8..10].copy_from_slice(&[0x10, 0xac]);
        foreign[127] = checksum(&foreign[..127]);
        assert_eq!(ArcenEdid::parse(&foreign), None, "another manufacturer");
        assert_eq!(ArcenEdid::parse(&[]), None);
    }
}

// ---------------------------------------------------------------------------
// HDR10 signalling
// ---------------------------------------------------------------------------

/// Length of a full EDID carrying one extension block.
pub const EDID_HDR10_LEN: usize = 256;

/// Video Input Definition for a 10-bit digital HDMI sink.
///
/// The base block ships `0x80`, which says "digital" and leaves colour bit
/// depth *undefined*. An undefined depth is why nothing downstream can decide
/// the sink is capable of more than eight bits. Bits 6..4 carry the depth code
/// (`0b011` = 10 bpc) and bits 3..0 the interface (`0b0010` = HDMI-a).
///
/// NVIDIA reports GRID's virtual connector as HDMI, but an EDID without an
/// HDMI VSDB is classified as a DVI PC display and the control panel exposes
/// only 8 bpc. The base interface and CTA HDMI blocks must agree.
const VIDEO_INPUT_10BPC_HDMI: u8 = 0x80 | (0b011 << 4) | 0b0010;

/// The maximum TMDS character rate both HDMI blocks of the HDR10 EDID
/// declare, in MHz.
pub const HDR10_MAX_TMDS_CHARACTER_RATE_MHZ: u32 = 550;

/// Whether `timing` fits the link the HDR10 EDID declares at ten bits per
/// component.
///
/// HDMI deep colour raises the TMDS character rate to pixel clock × bpc / 8,
/// so a 10-bit RGB mode needs 1.25× its pixel clock. A mode past the declared
/// ceiling is still offered as an 8-bit SDR mode, but the driver cannot carry
/// it at 10 bpc and Windows never engages HDR on it (measured on a GRID host:
/// 3600x2260@60, 524.5 MHz → 655.6 MHz, stayed SDR with HDR switched on).
#[must_use]
pub fn hdr10_link_fits(timing: DetailedTiming) -> bool {
    let character_rate_10_khz = u64::from(timing.pixel_clock_10_khz) * 10 / 8;
    character_rate_10_khz <= u64::from(HDR10_MAX_TMDS_CHARACTER_RATE_MHZ) * 100
}

/// The refresh an HDR10 display of `width`x`height` can run at.
///
/// Keeps `requested_hz` when its 10-bit timing fits the declared link.
/// Otherwise steps down through whole multiples of `stream_fps` (so a paced
/// stream still samples every frame evenly), never below `stream_fps`
/// itself. An error means no refresh at or above the stream rate fits: the
/// caller must refuse HDR at this size before touching any display, rather
/// than wait for an HDR state Windows will never publish.
pub fn hdr10_refresh_hz(
    width: u32,
    height: u32,
    requested_hz: u32,
    stream_fps: u32,
) -> Result<u32, String> {
    let stream_fps = stream_fps.max(1);
    let candidates = std::iter::once(requested_hz).chain(
        (1..=requested_hz / stream_fps)
            .rev()
            .map(|multiple| multiple * stream_fps)
            .filter(|hz| *hz < requested_hz),
    );
    let mut last_error = None;
    for refresh_hz in candidates {
        match cvt_reduced_blanking(width, height, refresh_hz) {
            Ok(timing) if hdr10_link_fits(timing) => return Ok(refresh_hz),
            Ok(timing) => {
                last_error = Some(format!(
                    "{width}x{height}@{refresh_hz} needs {:.1} MHz at 10 bpc, above the \
                     {HDR10_MAX_TMDS_CHARACTER_RATE_MHZ} MHz HDR10 link",
                    f64::from(timing.pixel_clock_10_khz) * 1.25 / 100.0
                ));
            }
            Err(error) => last_error = Some(error),
        }
    }
    Err(format!(
        "HDR10 cannot be shown at {width}x{height} at or above {stream_fps} Hz: {}",
        last_error.unwrap_or_else(|| "no refresh was requested".to_string())
    ))
}

/// Build a 256-byte EDID that advertises HDR10, from the ordinary base block.
///
/// Why this exists: capture bit depth is decided by what the *desktop* is
/// composited at, and Windows only composites wide when an output carries
/// Advanced Color. An output only offers Advanced Color when its EDID says the
/// sink can receive it. The 128-byte base block cannot say that at all —
/// HDR10 is signalled by a CTA-861 extension block, which by definition lives
/// in a second 128 bytes.
///
/// The CTA data-block collection carries the complete sink claim:
///
/// - **Colorimetry** (extended tag 0x05) declaring BT.2020 RGB and YCC.
/// - **HDR Static Metadata** (extended tag 0x06) declaring SMPTE ST 2084 (PQ),
///   which is the electro-optical transfer function HDR10 *is*, plus Static
///   Metadata Type 1.
/// - **HDMI VSDB** declaring HDMI identity and 30-bit deep-colour support.
/// - **HDMI Forum VSDB** declaring SCDC and a 550 MHz character-rate ceiling.
/// - **Video Capability** declaring selectable RGB/YCC quantization.
///
/// This only makes the offer. Whether Windows accepts it, and whether the
/// resulting frames carry more than eight bits of real information rather than
/// SDR content widened into a float buffer, are separate questions — the second
/// is what `capenc color-probe` measures.
pub fn generate_hdr10(request: EdidRequest) -> Result<[u8; EDID_HDR10_LEN], String> {
    ArcenEdid::resolve(request, ArcenEdidKind::Hdr10).hdr10()
}

impl ArcenEdid {
    fn hdr10(&self) -> Result<[u8; EDID_HDR10_LEN], String> {
        if self.kind != ArcenEdidKind::Hdr10 {
            return Err("an SDR EDID carries no HDR10 extension".to_string());
        }
        let timing = cvt_reduced_blanking(self.width, self.height, self.refresh_hz)?;
        if !hdr10_link_fits(timing) {
            return Err(format!(
                "{}x{}@{} needs {:.1} MHz at 10 bpc, above the \
                 {HDR10_MAX_TMDS_CHARACTER_RATE_MHZ} MHz HDR10 link; choose the refresh with \
                 hdr10_refresh_hz",
                self.width,
                self.height,
                self.refresh_hz,
                f64::from(timing.pixel_clock_10_khz) * 1.25 / 100.0
            ));
        }
        let base = self.base_only(MONITOR_NAME)?;
        let mut edid = [0u8; EDID_HDR10_LEN];
        edid[..EDID_LEN].copy_from_slice(&base);

        // Say the sink is 10-bit, not merely digital.
        edid[20] = VIDEO_INPUT_10BPC_HDMI;
        // One extension block follows, and the base checksum must be redone
        // because both of those bytes changed.
        edid[126] = 1;
        edid[127] = checksum(&edid[..127]);

        let ext = &mut edid[EDID_LEN..];
        ext[0] = 0x02; // CTA-861 extension
        ext[1] = 0x03; // revision 3
        // No native DTDs, no audio, RGB only.
        ext[3] = 0x00;

        // HDMI Licensing Administrator VSDB, OUI 0x000c03 (least-significant
        // byte first on the wire). Physical address 0.0.0.0, 30-bit deep colour,
        // and a 550 MHz maximum TMDS clock. The deep-colour bit is the distinction
        // NVIDIA Control Panel uses between this HDMI sink and a DVI-class sink.
        ext[4] = (3 << 5) | 7;
        ext[5..8].copy_from_slice(&[0x03, 0x0c, 0x00]);
        ext[8..10].copy_from_slice(&[0x00, 0x00]);
        ext[10] = 0x10; // DC_30: 10 bpc / 30-bit deep colour.
        ext[11] = (HDR10_MAX_TMDS_CHARACTER_RATE_MHZ / 5) as u8; // 5 MHz units.

        // Colorimetry Data Block: BT.2020 RGB and YCC.
        ext[12] = (7 << 5) | 3;
        ext[13] = 0x05;
        ext[14] = 0xc0;
        ext[15] = 0x00;

        // HDMI Forum VSDB, OUI 0xc45dd8. Version 1, 550 MHz maximum character
        // rate, SCDC present. This is the compact block used by working HDR
        // virtual-display EDIDs and prevents modern HDMI capability from being
        // inferred from the legacy VSDB alone.
        ext[16] = (3 << 5) | 7;
        ext[17..20].copy_from_slice(&[0xd8, 0x5d, 0xc4]);
        ext[20..24].copy_from_slice(&[
            0x01,
            (HDR10_MAX_TMDS_CHARACTER_RATE_MHZ / 5) as u8,
            0x80,
            0x00,
        ]);

        // Video Capability Data Block. RGB and YCC quantization ranges are
        // selectable; the remaining scan-behaviour bits mirror a proven HDR
        // monitor profile rather than leaving range handling undefined.
        ext[24] = (7 << 5) | 2;
        ext[25] = 0x00;
        ext[26] = 0xcb;

        // HDR Static Metadata Data Block, last because its length follows what
        // is known of the display's luminance.
        //
        // Supported EOTFs: bit0 traditional SDR gamma, bit2 SMPTE ST 2084. Bit 2 is
        // the one Windows reads to decide an output can carry HDR10; bit 0 keeps
        // the sink usable as an ordinary SDR display, which it must remain.
        let luminance = &self.hdr_luminance_codes;
        let payload = 3 + luminance.len();
        ext[27] = (7 << 5) | payload as u8;
        ext[28] = 0x06; // extended tag: HDR static metadata
        ext[29] = 0x05;
        ext[30] = 0x01; // Static Metadata Type 1
        ext[31..31 + luminance.len()].copy_from_slice(luminance);
        // There are no CTA detailed timings, so this points immediately after
        // the data block collection.
        ext[2] = (31 + luminance.len()) as u8;

        ext[127] = checksum(&ext[..127]);
        Ok(edid)
    }
}

/// The reference HDR10 grade, used when a client states nothing about its
/// display: approximately 1000-nit peak, 400-nit max-frame average and
/// 0.005-nit minimum.
const REFERENCE_HDR10_LUMINANCE_CODES: [u8; 3] = [138, 96, 6];

/// CTA-861 HDR static metadata luminance codes for a display.
///
/// Only what is known is written: the block's length says how many of peak,
/// frame average and minimum follow, in that order. A known minimum with no
/// known frame average carries the peak as the average, the conservative
/// claim, because the format has no "unknown" code for a middle value.
fn hdr_luminance_codes(color: Option<arcen_media::display_color::DisplayColor>) -> Vec<u8> {
    use arcen_media::display_color::Luminance;

    let Some(color) = color else {
        return REFERENCE_HDR10_LUMINANCE_CODES.to_vec();
    };
    let Some(luminance) = color.hdr_luminance() else {
        return REFERENCE_HDR10_LUMINANCE_CODES.to_vec();
    };
    let Some(peak_nits) = luminance.peak.nits() else {
        return REFERENCE_HDR10_LUMINANCE_CODES.to_vec();
    };
    let peak = cta_max_luminance_code(peak_nits);
    let mut codes = vec![peak];
    match (luminance.frame_average, luminance.min) {
        (Luminance::Unknown, Luminance::Unknown) => {}
        (average, Luminance::Unknown) => {
            let Some(average) = average.nits() else {
                return REFERENCE_HDR10_LUMINANCE_CODES.to_vec();
            };
            codes.push(cta_max_luminance_code(average));
        }
        (average, minimum) => {
            let Some(minimum) = minimum.nits() else {
                return REFERENCE_HDR10_LUMINANCE_CODES.to_vec();
            };
            codes.push(average.nits().map_or(peak, cta_max_luminance_code));
            codes.push(cta_min_luminance_code(minimum, peak));
        }
    }
    codes
}

/// CTA-861 max (and max frame-average) luminance code: `50 * 2^(code/32)`.
fn cta_max_luminance_code(nits: f32) -> u8 {
    (32.0 * (f64::from(nits) / 50.0).log2())
        .round()
        .clamp(0.0, 255.0) as u8
}

/// CTA-861 min luminance code: `max * (code/255)^2 / 100`, against the max
/// luminance its code actually decodes to.
fn cta_min_luminance_code(nits: f32, max_code: u8) -> u8 {
    let max = 50.0 * 2f64.powf(f64::from(max_code) / 32.0);
    (255.0 * (f64::from(nits) * 100.0 / max).sqrt())
        .round()
        .clamp(0.0, 255.0) as u8
}

#[cfg(test)]
mod hdr10_tests {
    use super::*;

    fn request() -> EdidRequest {
        EdidRequest {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            width_mm: 600.0,
            height_mm: 340.0,
            scale: 1.0,
            product_id: 1,
            serial: 0x1234_5678,
            color: None,
        }
    }

    /// The payload of the CTA data block with extended tag `tag`.
    fn extended_block(ext: &[u8], tag: u8) -> &[u8] {
        data_blocks(ext)
            .find(|block| block[0] >> 5 == 7 && block[1] == tag)
            .map(|block| &block[2..])
            .expect("extended data block present")
    }

    /// The payload after the OUI of the vendor-specific block for `oui`.
    fn vendor_block(ext: &[u8], oui: [u8; 3]) -> &[u8] {
        data_blocks(ext)
            .find(|block| block[0] >> 5 == 3 && block[1..4] == oui)
            .map(|block| &block[4..])
            .expect("vendor-specific block present")
    }

    fn data_blocks(ext: &[u8]) -> impl Iterator<Item = &[u8]> {
        let end = usize::from(ext[2]);
        let mut offset = 4usize;
        std::iter::from_fn(move || {
            if offset >= end {
                return None;
            }
            let len = 1 + usize::from(ext[offset] & 0x1f);
            let block = &ext[offset..offset + len];
            offset += len;
            Some(block)
        })
    }

    fn with_color(msg: arcen_media::display_color::DisplayColorMsg) -> EdidRequest {
        EdidRequest {
            color: Some(arcen_media::display_color::DisplayColor::from_msg(&msg)),
            ..request()
        }
    }

    /// Both blocks must checksum, or the sink is ignored outright rather than
    /// treated as SDR — a malformed EDID is worse than a conservative one.
    #[test]
    fn both_blocks_checksum() {
        let edid = generate_hdr10(request()).expect("hdr10 edid");
        assert_eq!(
            edid[..EDID_LEN].iter().fold(0u8, |a, b| a.wrapping_add(*b)),
            0,
            "base block checksum"
        );
        assert_eq!(
            edid[EDID_LEN..].iter().fold(0u8, |a, b| a.wrapping_add(*b)),
            0,
            "extension block checksum"
        );
    }

    /// The whole point: an undefined colour depth cannot advertise anything.
    #[test]
    fn the_base_block_declares_ten_bits_per_component() {
        let edid = generate_hdr10(request()).expect("hdr10 edid");
        assert_eq!(edid[20] & 0x80, 0x80, "must remain a digital input");
        assert_eq!((edid[20] >> 4) & 0b111, 0b011, "10 bpc");
        assert_eq!(edid[20] & 0x0f, 0b0010, "HDMI-a interface");
        // The plain generator must be left alone: SDR outputs still use it.
        assert_eq!(generate(request()).expect("base")[20], 0x80);
    }

    /// What a display's EDID says decides whether Windows may still offer
    /// HDR on it, so the reader must agree with the writer and refuse to
    /// read HDR out of an SDR or a damaged EDID.
    #[test]
    fn an_edid_declares_hdr10_only_with_the_st_2084_bit() {
        let hdr = generate_hdr10(request()).expect("hdr10 edid");
        let sdr = generate(request()).expect("base");
        assert!(declares_hdr10(&hdr));
        assert!(!declares_hdr10(&sdr));
        assert!(is_arcen(&hdr) && is_arcen(&sdr));

        let mut pq_off = hdr;
        let at = EDID_LEN + 29;
        assert_eq!(pq_off[at - 1], 0x06, "HDR static metadata tag");
        pq_off[at] &= !0x04;
        assert!(!declares_hdr10(&pq_off));
        assert!(
            !declares_hdr10(&hdr[..EDID_LEN + 20]),
            "truncated extension"
        );

        let mut other = sdr;
        other[8..10].copy_from_slice(&[0x10, 0xac]);
        assert!(!is_arcen(&other));
        assert_eq!(manufacturer(&[0; 4]), None);
    }

    #[test]
    fn one_extension_block_is_declared_and_present() {
        let edid = generate_hdr10(request()).expect("hdr10 edid");
        assert_eq!(edid[126], 1, "extension count");
        assert_eq!(edid[EDID_LEN], 0x02, "CTA-861 extension tag");
        assert_eq!(edid[EDID_LEN + 1], 0x03, "CTA revision 3");
    }

    /// Windows decides an output can carry HDR10 from the ST 2084 bit. If this
    /// regresses the EDID still looks valid and HDR silently never appears,
    /// which is the failure mode worth a dedicated test.
    #[test]
    fn the_hdr_block_declares_smpte_st_2084() {
        let edid = generate_hdr10(request()).expect("hdr10 edid");
        let hdr = extended_block(&edid[EDID_LEN..], 0x06);
        assert_eq!(hdr[0] & 0x04, 0x04, "SMPTE ST 2084 (PQ) must be declared");
        assert_eq!(
            hdr[0] & 0x01,
            0x01,
            "the sink must remain usable as plain SDR"
        );
        assert_eq!(hdr[1] & 0x01, 0x01, "static metadata type 1");
        assert_eq!(
            &hdr[2..],
            &[138, 96, 6],
            "a client that states nothing gets the reference HDR10 grade"
        );
    }

    /// The Deck's display, not a fixed grade: an XDR panel (P3, headroom 16)
    /// is a 1,600-nit P3 sink, and nothing macOS does not state is claimed.
    #[test]
    fn an_xdr_deck_display_becomes_a_1600_nit_p3_sink() {
        let edid = generate_hdr10(with_color(arcen_media::display_color::DisplayColorMsg {
            gamut: arcen_media::display_color::DisplayGamutMsg::DisplayP3,
            hdr_headroom: 16.0,
            ..Default::default()
        }))
        .expect("hdr10 edid");
        let hdr = extended_block(&edid[EDID_LEN..], 0x06);
        assert_eq!(
            hdr.len(),
            3,
            "peak only: no frame average or minimum is invented"
        );
        let peak = 50.0 * 2f64.powf(f64::from(hdr[2]) / 32.0);
        assert!((peak - 1600.0).abs() < 30.0, "decodes to {peak:.0} nits");
        let red_x = (u16::from(edid[27]) << 2) | u16::from(edid[25] >> 6);
        assert_eq!(red_x, 696, "P3 red x 0.680 in the base block");
    }

    /// The generic encoder writes exactly the sRGB bytes every earlier build
    /// shipped, so an SDR client's EDID does not change.
    #[test]
    fn srgb_chromaticity_is_byte_for_byte_what_it_was() {
        let edid = generate(request()).expect("base");
        assert_eq!(
            &edid[25..35],
            &[0xee, 0x91, 0xa3, 0x54, 0x4c, 0x99, 0x26, 0x0f, 0x50, 0x54]
        );
    }

    #[test]
    fn stated_luminance_fills_every_code_it_can() {
        let edid = generate_hdr10(with_color(arcen_media::display_color::DisplayColorMsg {
            gamut: arcen_media::display_color::DisplayGamutMsg::Bt2020,
            hdr_headroom: 10.0,
            peak_nits: Some(1000.0),
            max_frame_average_nits: Some(400.0),
            min_nits: Some(0.005),
        }))
        .expect("hdr10 edid");
        assert_eq!(&extended_block(&edid[EDID_LEN..], 0x06)[2..], &[138, 96, 6]);
        let minimum_only =
            generate_hdr10(with_color(arcen_media::display_color::DisplayColorMsg {
                peak_nits: Some(1000.0),
                min_nits: Some(0.005),
                hdr_headroom: 10.0,
                ..Default::default()
            }))
            .expect("hdr10 edid");
        assert_eq!(
            &extended_block(&minimum_only[EDID_LEN..], 0x06)[2..],
            &[138, 138, 6],
            "an unknown average carries the peak, the conservative claim"
        );
    }

    #[test]
    fn the_colorimetry_block_declares_bt2020() {
        let edid = generate_hdr10(request()).expect("hdr10 edid");
        let colorimetry = extended_block(&edid[EDID_LEN..], 0x05);
        assert_eq!(colorimetry[0] & 0x80, 0x80, "BT.2020 RGB");
    }

    #[test]
    fn hdmi_blocks_declare_identity_deep_colour_and_scdc() {
        let edid = generate_hdr10(request()).expect("hdr10 edid");
        let ext = &edid[EDID_LEN..];
        let hdmi = vendor_block(ext, [0x03, 0x0c, 0x00]);
        assert_eq!(hdmi[2] & 0x10, 0x10, "30-bit deep colour");
        let forum = vendor_block(ext, [0xd8, 0x5d, 0xc4]);
        assert_eq!(forum[2] & 0x80, 0x80, "SCDC present");
    }

    /// The data blocks must end exactly where the descriptor offset says, or a
    /// parser reads padding as a malformed block.
    #[test]
    fn the_descriptor_offset_matches_the_data_blocks_written() {
        let edid = generate_hdr10(request()).expect("hdr10 edid");
        let ext = &edid[EDID_LEN..];
        let mut offset = 4usize;
        while offset < ext[2] as usize {
            offset += 1 + usize::from(ext[offset] & 0x1f);
        }
        assert_eq!(ext[2] as usize, offset, "DTD offset must follow the blocks");
    }

    /// It must still be the display that was asked for.
    #[test]
    fn the_base_block_still_validates_for_its_geometry() {
        let edid = generate_hdr10(request()).expect("hdr10 edid");
        validate(&edid[..EDID_LEN], 1920, 1080).expect("base block still valid");
    }

    /// NVAPI carries 256 bytes; anything larger cannot be applied.
    #[test]
    fn the_result_fits_the_nvapi_edid_buffer() {
        assert_eq!(EDID_HDR10_LEN, 256);
    }

    #[test]
    fn a_retina_hdr10_display_steps_down_to_a_refresh_its_link_can_carry() {
        // 3600x2260@60 needs 524.5 MHz, 655.6 MHz at 10 bpc: past the 550 MHz
        // the EDID declares, so Windows offered it only as SDR.
        let at_60 = cvt_reduced_blanking(3600, 2260, 60).unwrap();
        assert!(!hdr10_link_fits(at_60));
        let mut retina = request();
        (retina.width, retina.height) = (3600, 2260);
        let error = generate_hdr10(retina).unwrap_err();
        assert!(error.contains("10 bpc"), "{error}");

        assert_eq!(hdr10_refresh_hz(3600, 2260, 60, 30), Ok(30));
        retina.refresh_hz = 30;
        let edid = generate_hdr10(retina).unwrap();
        validate(&edid[..EDID_LEN], 3600, 2260).unwrap();
        // A ProMotion request walks the multiples of the stream rate.
        assert_eq!(hdr10_refresh_hz(3600, 2260, 120, 30), Ok(30));
        assert_eq!(hdr10_refresh_hz(3200, 2000, 120, 30), Ok(60));
    }

    #[test]
    fn a_mode_whose_link_fits_keeps_its_refresh() {
        assert_eq!(hdr10_refresh_hz(1800, 1130, 60, 30), Ok(60));
        assert_eq!(hdr10_refresh_hz(1800, 1130, 120, 30), Ok(120));
        assert_eq!(hdr10_refresh_hz(3024, 1964, 60, 30), Ok(60));
        // A refresh below the stream rate is never raised.
        assert_eq!(hdr10_refresh_hz(3600, 2260, 24, 30), Ok(24));
    }

    #[test]
    fn a_size_no_stream_rate_refresh_can_carry_is_refused() {
        let error = hdr10_refresh_hz(4095, 4095, 60, 30).unwrap_err();
        assert!(error.contains("4095x4095"), "{error}");
        assert!(hdr10_refresh_hz(7680, 4320, 60, 30).is_err());
    }

    #[test]
    fn both_hdmi_blocks_declare_the_link_the_refresh_rule_assumes() {
        let edid = generate_hdr10(request()).unwrap();
        let ext = &edid[EDID_LEN..];
        let code = (HDR10_MAX_TMDS_CHARACTER_RATE_MHZ / 5) as u8;
        assert_eq!(vendor_block(ext, [0x03, 0x0c, 0x00])[3], code);
        assert_eq!(vendor_block(ext, [0xd8, 0x5d, 0xc4])[1], code);
    }
}
