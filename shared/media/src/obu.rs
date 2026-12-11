// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! AV1 "Low Overhead Bitstream Format" (OBU) parsing, scoped to exactly
//! what `av1C` (the AV1 Codec Configuration Box's
//! `AV1CodecConfigurationRecord`) and `CMVideoFormatDescriptionCreate`
//! need: locating a Sequence Header OBU within a Temporal Unit and reading
//! out of it `seq_profile`/`seq_level_idx[0]`/`seq_tier[0]`/the
//! colour-config bits/the coded dimensions. No unsafe, no FFI -- purely a
//! byte-oriented parser, testable without any Apple API.
//!
//! AV1 does not use H.264/HEVC-style VPS/SPS/PPS parameter sets, and the
//! vendored `apple-cf`/`videotoolbox` bindings this codebase uses expose no
//! `CMVideoFormatDescriptionCreateFromAV1ParameterSets`-equivalent (grep
//! confirms no such symbol in either crate). `VideoToolbox` instead expects
//! an `av1C` box supplied through the format description's
//! `SampleDescriptionExtensionAtoms` extension -- see
//! `platform::make_av1_format_description`, which this module feeds.
//!
//! Every field, bit width and branch below is transcribed directly from
//! the normative syntax tables in AOMediaCodec/av1-spec
//! `06.bitstream.syntax.md` (`sequence_header_obu()`/`color_config()`/
//! `obu_header()`/`open_bitstream_unit()`) and AOMediaCodec/av1-spec
//! `04.conventions.md` (the `f(n)`/`leb128()` descriptors and their exact
//! bit-parsing algorithms), cross-checked against
//! AOMediaCodec/av1-spec `03.symbols.md` for the two named constants used
//! in a control-flow decision (`SELECT_SCREEN_CONTENT_TOOLS` /
//! `SELECT_INTEGER_MV`, both `2`, hence both always non-zero) and
//! AOMediaCodec/av1-spec `07.bitstream.semantics.md` for the `obu_type`
//! numeric table. The `av1C` byte layout is transcribed from
//! AOMediaCodec/av1-isobmff `index.bs` section 2.3.3
//! (`AV1CodecConfigurationRecord`) and independently cross-checked against
//! three shipping decoders that build this same `VideoToolbox`
//! `av1C`/`SampleDescriptionExtensionAtoms` extension: Chromium's
//! `media/gpu/mac/vt_config_util.mm`, Firefox's
//! `dom/media/platforms/apple/AppleVTDecoder.cpp`, and the from-scratch
//! Swift implementation in `alvr-org/alvr-visionos`'s
//! `ALVRClient/AV1Parser.swift` (which independently arrives at the exact
//! same bit-packing this module uses).
//!
//! One documented gap: `timing_info_present_flag == 1` is rejected rather
//! than parsed (`timing_info()`/`decoder_model_info()`/
//! `operating_parameters_info()` are not implemented). This is irrelevant
//! to a live, low-latency remote-desktop stream with no container-level
//! timing model -- AV1-in-ISOBMFF itself recommends
//! `timing_info_present_flag` be `0` for exactly this reason ("The
//! presentation times of AV1 samples are given by the ISOBMFF
//! structures").

/// Big-endian, MSB-first bit reader for AV1's `f(n)` syntax elements
/// (av1-spec `04.conventions.md`: "Unsigned n-bit number appearing
/// directly in the bitstream. The bits are read from high to low
/// order.").
struct BitReader<'a> {
    bytes: &'a [u8],
    byte_pos: usize,
    /// Next bit to read within `bytes[byte_pos]`, MSB-first, 0..=7.
    bit_pos: u8,
}

impl<'a> BitReader<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            byte_pos: 0,
            bit_pos: 0,
        }
    }

    fn read_bit(&mut self) -> Result<bool, String> {
        let byte = *self
            .bytes
            .get(self.byte_pos)
            .ok_or_else(|| "AV1 sequence header OBU is truncated".to_string())?;
        let bit = (byte >> (7 - self.bit_pos)) & 1 != 0;
        self.bit_pos += 1;
        if self.bit_pos == 8 {
            self.bit_pos = 0;
            self.byte_pos += 1;
        }
        Ok(bit)
    }

    /// `f(n)`: the next `n_bits`, most-significant-bit-first.
    fn f(&mut self, n_bits: u32) -> Result<u32, String> {
        debug_assert!(n_bits <= 32);
        let mut value = 0u32;
        for _ in 0..n_bits {
            value = (value << 1) | u32::from(self.read_bit()?);
        }
        Ok(value)
    }

    /// `f(n)` for `n <= 8`, as a byte.
    fn f_u8(&mut self, n_bits: u32) -> Result<u8, String> {
        u8::try_from(self.f(n_bits.min(8))?).map_err(|_| "AV1 field wider than a byte".to_string())
    }
}

/// `leb128()` (av1-spec `04.conventions.md`): up to 8 little-endian
/// base-128 bytes, continuation flagged by each byte's most
/// significant bit. Returns `(value, bytes_consumed)`.
fn read_leb128(bytes: &[u8]) -> Result<(u64, usize), String> {
    let mut value: u64 = 0;
    for (i, byte) in bytes.iter().copied().enumerate().take(8) {
        value |= u64::from(byte & 0x7f) << (i * 7);
        if byte & 0x80 == 0 {
            return Ok((value, i + 1));
        }
    }
    Err("AV1 leb128 does not terminate within 8 bytes".to_string())
}

/// `obu_type` (av1-spec `07.bitstream.semantics.md`'s numeric table).
/// Only [`ObuType::SequenceHeader`] is acted on here; every other kind
/// is passed through unmodified as part of the sample payload (see
/// `platform::decode_av1`) -- AV1 tolerates, and this codebase relies
/// on, `VideoToolbox` seeing whatever real mix of OBUs the encoder
/// produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObuType {
    SequenceHeader,
    TemporalDelimiter,
    FrameHeader,
    TileGroup,
    Metadata,
    Frame,
    RedundantFrameHeader,
    TileList,
    Padding,
    Reserved(u8),
}

const fn obu_type_from_bits(bits: u8) -> ObuType {
    match bits {
        1 => ObuType::SequenceHeader,
        2 => ObuType::TemporalDelimiter,
        3 => ObuType::FrameHeader,
        4 => ObuType::TileGroup,
        5 => ObuType::Metadata,
        6 => ObuType::Frame,
        7 => ObuType::RedundantFrameHeader,
        8 => ObuType::TileList,
        15 => ObuType::Padding,
        other => ObuType::Reserved(other),
    }
}

/// One parsed `open_bitstream_unit()` (av1-spec
/// `06.bitstream.syntax.md`): `obu_type` plus the byte ranges of the
/// whole OBU (header + `obu_size` leb128, if present, + payload) and
/// just its payload, both borrowed from the input so a Sequence Header
/// OBU can be re-embedded byte-for-byte into `av1C`'s `configOBUs` --
/// copying the real bytes makes "the values in configOBUs match the
/// `AV1CodecConfigurationRecord`" (av1-isobmff `index.bs`) a byte
/// identity, not a hope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Obu<'a> {
    pub obu_type: ObuType,
    pub whole: &'a [u8],
    pub payload: &'a [u8],
}

/// Most OBUs one Temporal Unit may carry (#715, R5-05): a temporal
/// delimiter, a sequence header, frame headers, metadata and one tile group
/// per tile at most (level 6.3 allows 128 tiles in a frame), far below
/// this. It bounds the per-OBU work a single wire frame can demand.
pub const MAX_OBUS_PER_TEMPORAL_UNIT: usize = 4096;

/// Walks a "Low Overhead Bitstream Format" byte buffer (av1-spec's own
/// "Low overhead bitstream format" section; av1-isobmff `index.bs`'s
/// "AV1 Sample Format": one Temporal Unit's worth of concatenated
/// OBUs) into individual OBUs.
///
/// Every OBU must set `obu_has_size_field`, except optionally the last
/// one in the buffer, whose size then defaults to "the rest of the
/// buffer" -- both are explicitly sanctioned by av1-isobmff's "AV1
/// Sample Format" section. `obu_extension_flag` (temporal/spatial layer
/// id) is skipped, not interpreted: Arcen has no scalable/multi-layer
/// AV1 use case.
///
/// # Errors
///
/// Returns `Err` for `obu_forbidden_bit` set, a header or `obu_size`
/// that runs past the end of `data`, or a claimed payload length that
/// would too.
pub fn parse_obus(data: &[u8]) -> Result<Vec<Obu<'_>>, String> {
    let mut obus = Vec::new();
    let mut offset = 0usize;
    while offset < data.len() {
        // Counted while walking: an OBU can be two bytes, so a long Temporal
        // Unit of empty ones would otherwise cost far more than its bytes.
        if obus.len() == MAX_OBUS_PER_TEMPORAL_UNIT {
            return Err(format!(
                "AV1 Temporal Unit carries more than {MAX_OBUS_PER_TEMPORAL_UNIT} OBUs"
            ));
        }
        let header_byte = data[offset];
        if header_byte & 0x80 != 0 {
            return Err(format!(
                "AV1 OBU at offset {offset} has obu_forbidden_bit set"
            ));
        }
        let obu_type = obu_type_from_bits((header_byte >> 3) & 0x0f);
        let extension_flag = (header_byte >> 2) & 1 != 0;
        let has_size_field = (header_byte >> 1) & 1 != 0;
        let header_len = if extension_flag { 2 } else { 1 };
        if offset + header_len > data.len() {
            return Err(format!(
                "AV1 OBU at offset {offset} is truncated in its header"
            ));
        }
        let (payload_len, size_field_len) = if has_size_field {
            let (size, consumed) = read_leb128(&data[offset + header_len..])?;
            let size =
                usize::try_from(size).map_err(|_| "AV1 obu_size overflows usize".to_string())?;
            (size, consumed)
        } else {
            (data.len() - offset - header_len, 0)
        };
        let payload_start = offset + header_len + size_field_len;
        let payload_end = payload_start
            .checked_add(payload_len)
            .ok_or_else(|| "AV1 OBU payload length overflow".to_string())?;
        if payload_end > data.len() {
            return Err(format!(
                "AV1 OBU at offset {offset} claims {payload_len} payload bytes but only {} \
                 remain",
                data.len() - payload_start
            ));
        }
        obus.push(Obu {
            obu_type,
            whole: &data[offset..payload_end],
            payload: &data[payload_start..payload_end],
        });
        if !has_size_field {
            // Sanctioned only for the last OBU in a sample (av1-isobmff
            // `index.bs`: "it is assumed to fill the remainder of the
            // sample"), so `payload_end` is already `data.len()` here --
            // there is nothing left to walk.
            break;
        }
        offset = payload_end;
    }
    Ok(obus)
}

/// The `av1C` (`AV1CodecConfigurationRecord`, av1-isobmff `index.bs`
/// section 2.3.3) fields, plus the coded dimensions
/// `CMVideoFormatDescriptionCreate` needs, extracted from a Sequence
/// Header OBU's payload (av1-spec `sequence_header_obu()`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SequenceHeaderFields {
    pub seq_profile: u8,
    pub seq_level_idx_0: u8,
    pub seq_tier_0: u8,
    pub high_bitdepth: bool,
    pub twelve_bit: bool,
    pub monochrome: bool,
    pub chroma_subsampling_x: u8,
    pub chroma_subsampling_y: u8,
    pub chroma_sample_position: u8,
    pub max_frame_width: u32,
    pub max_frame_height: u32,
    /// What a frame header's syntax up to `frame_size()` depends on.
    pub frame_header: FrameHeaderSyntax,
}

/// The sequence header values a frame header is read with, up to its
/// `frame_size()` (av1-spec `uncompressed_header()`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameHeaderSyntax {
    pub reduced_still_picture_header: bool,
    /// `frame_width_bits_minus_1 + 1`.
    pub frame_width_bits: u8,
    /// `frame_height_bits_minus_1 + 1`.
    pub frame_height_bits: u8,
    pub frame_id_numbers_present: bool,
    /// `delta_frame_id_length_minus_2 + 2`.
    pub delta_frame_id_length: u8,
    /// `idLen`: `additional_frame_id_length_minus_1 +
    /// delta_frame_id_length_minus_2 + 3`.
    pub frame_id_length: u8,
    /// 0, 1, or `SELECT_SCREEN_CONTENT_TOOLS` (2).
    pub seq_force_screen_content_tools: u8,
    /// 0, 1, or `SELECT_INTEGER_MV` (2).
    pub seq_force_integer_mv: u8,
    pub enable_order_hint: bool,
    /// `OrderHintBits`: `order_hint_bits_minus_1 + 1`, or 0.
    pub order_hint_bits: u8,
}

/// The size a frame header gives its frame (#715, R5-18).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameHeaderSize {
    /// `show_existing_frame`: a frame already decoded is shown again.
    ShowExisting,
    /// No `frame_size_override_flag`: the sequence header's `max_frame_*`.
    SequenceMaximum,
    /// `found_ref`: the size of a reference frame, itself admitted.
    FromReference,
    /// An explicit `frame_width_minus_1 + 1` x `frame_height_minus_1 + 1`.
    Explicit { width: u32, height: u32 },
}

/// Reads a frame header OBU payload (`OBU_FRAME_HEADER`, `OBU_FRAME`,
/// `OBU_REDUNDANT_FRAME_HEADER`) up to its `frame_size()`, with the values of
/// the sequence header in force, and says what size the frame is (#715,
/// R5-18). A decoder sizes a frame by its own header; only a conforming
/// frame is within `max_frame_*`, and a Deck admits a stream by those.
///
/// Sequence headers with `timing_info_present_flag` are refused by
/// [`parse_sequence_header`], so no decoder model fields
/// (`temporal_point_info`, `buffer_removal_time`) occur here.
///
/// # Errors
///
/// A header that ends before its size is read.
pub fn frame_header_size(
    payload: &[u8],
    sequence: &SequenceHeaderFields,
) -> Result<FrameHeaderSize, String> {
    const KEY_FRAME: u32 = 0;
    const INTRA_ONLY_FRAME: u32 = 2;
    const SWITCH_FRAME: u32 = 3;
    const ALL_FRAMES: u32 = 0xff;
    let syntax = &sequence.frame_header;
    let truncated = |_| "AV1 frame header is truncated before its frame size".to_string();
    let mut r = BitReader::new(payload);
    let (frame_type, show_frame, error_resilient_mode) = if syntax.reduced_still_picture_header {
        (KEY_FRAME, true, true)
    } else {
        if r.f(1).map_err(truncated)? != 0 {
            return Ok(FrameHeaderSize::ShowExisting);
        }
        let frame_type = r.f(2).map_err(truncated)?;
        let show_frame = r.f(1).map_err(truncated)? != 0;
        if !show_frame {
            let _showable_frame = r.f(1).map_err(truncated)?;
        }
        let error_resilient_mode =
            if frame_type == SWITCH_FRAME || (frame_type == KEY_FRAME && show_frame) {
                true
            } else {
                r.f(1).map_err(truncated)? != 0
            };
        (frame_type, show_frame, error_resilient_mode)
    };
    let frame_is_intra = frame_type == KEY_FRAME || frame_type == INTRA_ONLY_FRAME;
    let _disable_cdf_update = r.f(1).map_err(truncated)?;
    let allow_screen_content_tools = if syntax.seq_force_screen_content_tools == 2 {
        r.f(1).map_err(truncated)?
    } else {
        u32::from(syntax.seq_force_screen_content_tools)
    };
    if allow_screen_content_tools != 0 && syntax.seq_force_integer_mv == 2 {
        let _force_integer_mv = r.f(1).map_err(truncated)?;
    }
    if syntax.frame_id_numbers_present {
        let _current_frame_id = r.f(u32::from(syntax.frame_id_length)).map_err(truncated)?;
    }
    let frame_size_override_flag = if frame_type == SWITCH_FRAME {
        true
    } else if syntax.reduced_still_picture_header {
        false
    } else {
        r.f(1).map_err(truncated)? != 0
    };
    let _order_hint = r.f(u32::from(syntax.order_hint_bits)).map_err(truncated)?;
    if !(frame_is_intra || error_resilient_mode) {
        let _primary_ref_frame = r.f(3).map_err(truncated)?;
    }
    let refresh_frame_flags =
        if frame_type == SWITCH_FRAME || (frame_type == KEY_FRAME && show_frame) {
            ALL_FRAMES
        } else {
            r.f(8).map_err(truncated)?
        };
    if (!frame_is_intra || refresh_frame_flags != ALL_FRAMES)
        && error_resilient_mode
        && syntax.enable_order_hint
    {
        for _ in 0..8 {
            let _ref_order_hint = r.f(u32::from(syntax.order_hint_bits)).map_err(truncated)?;
        }
    }
    if frame_is_intra {
        return frame_size(&mut r, frame_size_override_flag, syntax);
    }
    let frame_refs_short_signaling = syntax.enable_order_hint && r.f(1).map_err(truncated)? != 0;
    if frame_refs_short_signaling {
        let _last_frame_idx = r.f(3).map_err(truncated)?;
        let _gold_frame_idx = r.f(3).map_err(truncated)?;
    }
    for _ in 0..7 {
        if !frame_refs_short_signaling {
            let _ref_frame_idx = r.f(3).map_err(truncated)?;
        }
        if syntax.frame_id_numbers_present {
            let _delta_frame_id_minus_1 = r
                .f(u32::from(syntax.delta_frame_id_length))
                .map_err(truncated)?;
        }
    }
    if frame_size_override_flag && !error_resilient_mode {
        // frame_size_with_refs(): a found reference gives its own size.
        for _ in 0..7 {
            if r.f(1).map_err(truncated)? != 0 {
                return Ok(FrameHeaderSize::FromReference);
            }
        }
    }
    frame_size(&mut r, frame_size_override_flag, syntax)
}

/// `frame_size()`: the sequence maximum, or an explicit size when overridden.
fn frame_size(
    r: &mut BitReader<'_>,
    frame_size_override_flag: bool,
    syntax: &FrameHeaderSyntax,
) -> Result<FrameHeaderSize, String> {
    if !frame_size_override_flag {
        return Ok(FrameHeaderSize::SequenceMaximum);
    }
    let truncated = |_| "AV1 frame header is truncated before its frame size".to_string();
    let width = r.f(u32::from(syntax.frame_width_bits)).map_err(truncated)? + 1;
    let height = r
        .f(u32::from(syntax.frame_height_bits))
        .map_err(truncated)?
        + 1;
    Ok(FrameHeaderSize::Explicit { width, height })
}

/// Whether every frame header in a Temporal Unit stays within the sequence
/// header's `max_frame_*`, which the Deck admitted (#715, R5-18). A frame
/// larger than that violates the specification and is refused, as is a
/// header that cannot be read up to its size, and a frame header that comes
/// before the unit's first sequence header: `sequence` is the unit's own,
/// so a frame header before it would be read with that syntax while a
/// decoder still reads it with the sequence header before. A sequence
/// header repeated after a frame is allowed (av1-spec §7.5); every one in
/// the unit is bit-identical, which the caller checks.
///
/// # Errors
///
/// Which frame header failed, and why.
pub fn admit_frame_headers(
    obus: &[Obu<'_>],
    sequence: &SequenceHeaderFields,
) -> Result<(), String> {
    let mut frame_header_seen = false;
    let mut sequence_header_seen = false;
    for obu in obus {
        match obu.obu_type {
            ObuType::SequenceHeader => {
                if frame_header_seen && !sequence_header_seen {
                    return Err(
                        "an AV1 frame header comes before the first sequence header \
                                in its Temporal Unit"
                            .to_string(),
                    );
                }
                sequence_header_seen = true;
                continue;
            }
            ObuType::FrameHeader | ObuType::Frame | ObuType::RedundantFrameHeader => {
                frame_header_seen = true;
            }
            _ => continue,
        }
        if let FrameHeaderSize::Explicit { width, height } =
            frame_header_size(obu.payload, sequence)?
        {
            if width > sequence.max_frame_width || height > sequence.max_frame_height {
                return Err(format!(
                    "an AV1 frame header codes a {width}x{height} frame, larger than its \
                     sequence header's {}x{}",
                    sequence.max_frame_width, sequence.max_frame_height
                ));
            }
        }
    }
    Ok(())
}

/// Parses a Sequence Header OBU payload (av1-spec
/// `06.bitstream.syntax.md`'s `sequence_header_obu()`/`color_config()`),
/// stopping as soon as every [`SequenceHeaderFields`] value has been
/// read -- `separate_uv_delta_q`, `film_grain_params_present` and
/// anything after them are never consulted, so they are never read
/// either (bit-reading is strictly sequential, so it is always correct
/// to stop once the fields a caller needs have all been read in the
/// exact order/width the spec lays out, which every field below is).
///
/// # Errors
///
/// Returns `Err` for a truncated buffer, or for
/// `timing_info_present_flag == 1` (see this module's doc).
#[allow(clippy::similar_names, clippy::too_many_lines)]
pub fn parse_sequence_header(payload: &[u8]) -> Result<SequenceHeaderFields, String> {
    let mut r = BitReader::new(payload);
    let seq_profile = r.f_u8(3)?;
    let _still_picture = r.f(1)?;
    let reduced_still_picture_header = r.f(1)? != 0;

    let mut seq_level_idx_0 = 0u8;
    let mut seq_tier_0 = 0u8;
    if reduced_still_picture_header {
        seq_level_idx_0 = r.f_u8(5)?;
        // seq_tier[0] = 0 (av1-spec).
    } else {
        let timing_info_present_flag = r.f(1)? != 0;
        if timing_info_present_flag {
            return Err("AV1 sequence header has timing_info_present_flag=1; \
                 timing_info()/decoder_model_info()/operating_parameters_info() are not \
                 implemented by this parser (irrelevant to a live remote-desktop stream \
                 with no container-level timing model)"
                .to_string());
        }
        // decoder_model_info_present_flag = 0 is forced by the spec
        // whenever timing_info_present_flag == 0 (the only case
        // supported above), so decoder_model_present_for_this_op[i] is
        // always 0 below and operating_parameters_info() is never
        // present -- no bits to read for it.
        let initial_display_delay_present_flag = r.f(1)? != 0;
        let operating_points_cnt_minus_1 = r.f(5)?;
        for i in 0..=operating_points_cnt_minus_1 {
            let _operating_point_idc = r.f(12)?;
            let seq_level_idx = r.f_u8(5)?;
            let seq_tier = if seq_level_idx > 7 { r.f_u8(1)? } else { 0 };
            if i == 0 {
                seq_level_idx_0 = seq_level_idx;
                seq_tier_0 = seq_tier;
            }
            if initial_display_delay_present_flag {
                let present_for_this_op = r.f(1)? != 0;
                if present_for_this_op {
                    let _initial_display_delay_minus_1 = r.f(4)?;
                }
            }
        }
    }

    let frame_width_bits_minus_1 = r.f(4)?;
    let frame_height_bits_minus_1 = r.f(4)?;
    let max_frame_width = r.f(frame_width_bits_minus_1 + 1)? + 1;
    let max_frame_height = r.f(frame_height_bits_minus_1 + 1)? + 1;

    let frame_id_numbers_present_flag = if reduced_still_picture_header {
        false
    } else {
        r.f(1)? != 0
    };
    let mut frame_header = FrameHeaderSyntax {
        reduced_still_picture_header,
        frame_width_bits: u8::try_from(frame_width_bits_minus_1 + 1).unwrap_or(u8::MAX),
        frame_height_bits: u8::try_from(frame_height_bits_minus_1 + 1).unwrap_or(u8::MAX),
        frame_id_numbers_present: frame_id_numbers_present_flag,
        seq_force_screen_content_tools: 2,
        seq_force_integer_mv: 2,
        ..FrameHeaderSyntax::default()
    };
    if frame_id_numbers_present_flag {
        let delta_frame_id_length_minus_2 = r.f_u8(4)?;
        let additional_frame_id_length_minus_1 = r.f_u8(3)?;
        frame_header.delta_frame_id_length = delta_frame_id_length_minus_2 + 2;
        frame_header.frame_id_length =
            additional_frame_id_length_minus_1 + delta_frame_id_length_minus_2 + 3;
    }

    let _use_128x128_superblock = r.f(1)?;
    let _enable_filter_intra = r.f(1)?;
    let _enable_intra_edge_filter = r.f(1)?;

    if !reduced_still_picture_header {
        let _enable_interintra_compound = r.f(1)?;
        let _enable_masked_compound = r.f(1)?;
        let _enable_warped_motion = r.f(1)?;
        let _enable_dual_filter = r.f(1)?;
        let enable_order_hint = r.f(1)? != 0;
        frame_header.enable_order_hint = enable_order_hint;
        if enable_order_hint {
            let _enable_jnt_comp = r.f(1)?;
            let _enable_ref_frame_mvs = r.f(1)?;
        }
        let seq_choose_screen_content_tools = r.f(1)? != 0;
        // SELECT_SCREEN_CONTENT_TOOLS = 2 (av1-spec `03.symbols.md`):
        // always non-zero, so only whether the *explicit* value read
        // below is zero matters to the next `if`.
        let seq_force_screen_content_tools = if seq_choose_screen_content_tools {
            2
        } else {
            r.f(1)?
        };
        frame_header.seq_force_screen_content_tools =
            u8::try_from(seq_force_screen_content_tools).unwrap_or(2);
        if seq_force_screen_content_tools > 0 {
            let seq_choose_integer_mv = r.f(1)? != 0;
            if !seq_choose_integer_mv {
                frame_header.seq_force_integer_mv = r.f_u8(1)?;
            }
        }
        if enable_order_hint {
            frame_header.order_hint_bits = r.f_u8(3)? + 1;
        }
    }

    let _enable_superres = r.f(1)?;
    let _enable_cdef = r.f(1)?;
    let _enable_restoration = r.f(1)?;

    // color_config() (av1-spec `06.bitstream.syntax.md`).
    let high_bitdepth = r.f(1)? != 0;
    let (twelve_bit, bit_depth) = if seq_profile == 2 && high_bitdepth {
        let twelve_bit = r.f(1)? != 0;
        (twelve_bit, if twelve_bit { 12 } else { 10 })
    } else {
        (false, if high_bitdepth { 10 } else { 8 })
    };
    let monochrome = if seq_profile == 1 {
        false
    } else {
        r.f(1)? != 0
    };
    let color_description_present_flag = r.f(1)? != 0;
    let (color_primaries, transfer_characteristics, matrix_coefficients) =
        if color_description_present_flag {
            (r.f(8)?, r.f(8)?, r.f(8)?)
        } else {
            (2, 2, 2) // CP_UNSPECIFIED, TC_UNSPECIFIED, MC_UNSPECIFIED.
        };

    let (chroma_subsampling_x, chroma_subsampling_y, chroma_sample_position) = if monochrome {
        let _color_range = r.f(1)?;
        (1u8, 1u8, 0u8) // CSP_UNKNOWN.
    } else if color_primaries == 1 && transfer_characteristics == 13 && matrix_coefficients == 0 {
        // CP_BT_709 && TC_SRGB && MC_IDENTITY: implied full-range,
        // unsubsampled 4:4:4 (av1-spec `color_config()`).
        (0u8, 0u8, 0u8)
    } else {
        let _color_range = r.f(1)?;
        let (subsampling_x, subsampling_y) = match seq_profile {
            0 => (1u8, 1u8),
            1 => (0u8, 0u8),
            _ if bit_depth == 12 => {
                let subsampling_x = r.f_u8(1)?;
                let subsampling_y = if subsampling_x != 0 { r.f_u8(1)? } else { 0 };
                (subsampling_x, subsampling_y)
            }
            _ => (1u8, 0u8),
        };
        let chroma_sample_position = if subsampling_x != 0 && subsampling_y != 0 {
            r.f_u8(2)?
        } else {
            0
        };
        (subsampling_x, subsampling_y, chroma_sample_position)
    };

    Ok(SequenceHeaderFields {
        seq_profile,
        seq_level_idx_0,
        seq_tier_0,
        high_bitdepth,
        twelve_bit,
        monochrome,
        chroma_subsampling_x,
        chroma_subsampling_y,
        chroma_sample_position,
        max_frame_width,
        max_frame_height,
        frame_header,
    })
}

/// Builds the `av1C` box payload (`AV1CodecConfigurationRecord`,
/// av1-isobmff `index.bs` section 2.3.3): a fixed 4-byte header
/// followed verbatim by `sequence_header_obu` (the complete OBU --
/// header, `obu_size`, and payload -- exactly as it appeared on the
/// wire, per [`Obu::whole`]). `initial_presentation_delay_present` is
/// always signalled `0`: Arcen has no pre-buffered decode schedule to
/// describe (a live low-latency stream has no use for it), matching
/// the field's own semantics (a hint for how many samples to buffer
/// before starting presentation).
///
/// Matches the approach independently taken by Chromium, Firefox,
/// `WebKit` and the ALVR/Moonlight community `VideoToolbox` AV1 clients
/// (see this module's doc): `configOBUs` is the real OBU bytes, not a
/// re-serialisation of them.
#[must_use]
pub fn build_av1c(fields: &SequenceHeaderFields, sequence_header_obu: &[u8]) -> Vec<u8> {
    let mut record = Vec::with_capacity(4 + sequence_header_obu.len());
    // marker(1)=1, version(7)=1.
    record.push(0x80 | 0x01);
    // seq_profile(3), seq_level_idx_0(5).
    record.push((fields.seq_profile << 5) | (fields.seq_level_idx_0 & 0x1f));
    // seq_tier_0(1), high_bitdepth(1), twelve_bit(1), monochrome(1),
    // chroma_subsampling_x(1), chroma_subsampling_y(1),
    // chroma_sample_position(2).
    record.push(
        ((fields.seq_tier_0 & 1) << 7)
            | (u8::from(fields.high_bitdepth) << 6)
            | (u8::from(fields.twelve_bit) << 5)
            | (u8::from(fields.monochrome) << 4)
            | ((fields.chroma_subsampling_x & 1) << 3)
            | ((fields.chroma_subsampling_y & 1) << 2)
            | (fields.chroma_sample_position & 0x03),
    );
    // reserved(3)=0, initial_presentation_delay_present(1)=0,
    // reserved(4)=0.
    record.push(0x00);
    record.extend_from_slice(sequence_header_obu);
    record
}

/// Renders a short `kind:length` summary of `obus`, for logging --
/// mirrors `summarize_nals`'s role for the Annex-B pipeline.
#[must_use]
pub fn summarize(obus: &[Obu<'_>]) -> String {
    let parts = obus
        .iter()
        .take(SUMMARIZED_UNITS)
        .map(|obu| {
            let kind: std::borrow::Cow<'static, str> = match obu.obu_type {
                ObuType::SequenceHeader => "seq_header".into(),
                ObuType::TemporalDelimiter => "temporal_delimiter".into(),
                ObuType::FrameHeader => "frame_header".into(),
                ObuType::TileGroup => "tile_group".into(),
                ObuType::Metadata => "metadata".into(),
                ObuType::Frame => "frame".into(),
                ObuType::RedundantFrameHeader => "redundant_frame_header".into(),
                ObuType::TileList => "tile_list".into(),
                ObuType::Padding => "padding".into(),
                ObuType::Reserved(value) => format!("reserved({value})").into(),
            };
            format!("{kind}:{}", obu.whole.len())
        })
        .collect::<Vec<_>>()
        .join(",");
    match obus.len().checked_sub(SUMMARIZED_UNITS) {
        Some(more) if more > 0 => format!("obus=[{parts},+{more} more]"),
        _ => format!("obus=[{parts}]"),
    }
}

/// How many units a diagnostic summary names before it only counts the rest.
pub const SUMMARIZED_UNITS: usize = 16;

#[cfg(test)]
mod tests {
    use crate::obu as av1;

    #[test]
    fn parses_a_temporal_delimiter_then_a_sequence_header_obu() {
        // Hand-computed bytes (see inline comments for the exact bit
        // layout), independent of any writer: this exercises the OBU
        // framing layer itself (`av1::parse_obus`), not the
        // sequence-header field parser exercised by the round-trip tests
        // below.
        //
        // Temporal delimiter: obu_forbidden_bit=0, obu_type=2
        // (OBU_TEMPORAL_DELIMITER), obu_extension_flag=0,
        // obu_has_size_field=1, obu_reserved_1bit=0
        //   -> 0_0010_0_1_0 = 0x12; obu_size = leb128(0) = 0x00 (zero
        //   payload bytes -- av1-spec: "the temporal delimiter has an
        //   empty payload").
        // Sequence header: obu_type=1 (OBU_SEQUENCE_HEADER), otherwise
        // identical framing bits -> 0_0001_0_1_0 = 0x0A; obu_size =
        // leb128(1) = 0x01; one payload byte 0xAB (arbitrary content --
        // this test only checks OBU framing, not field decoding).
        let bytes = [0x12, 0x00, 0x0A, 0x01, 0xAB];
        let obus = av1::parse_obus(&bytes).expect("well-formed OBU stream");
        assert_eq!(obus.len(), 2);
        assert_eq!(obus[0].obu_type, av1::ObuType::TemporalDelimiter);
        assert_eq!(obus[0].whole, &bytes[0..2]);
        assert!(obus[0].payload.is_empty());
        assert_eq!(obus[1].obu_type, av1::ObuType::SequenceHeader);
        assert_eq!(obus[1].whole, &bytes[2..5]);
        assert_eq!(obus[1].payload, &[0xAB]);
        assert_eq!(
            av1::summarize(&obus),
            "obus=[temporal_delimiter:2,seq_header:3]"
        );
    }

    #[test]
    fn last_obu_may_omit_its_size_field_and_fills_the_remainder() {
        // Frame OBU (type 6) with obu_has_size_field=0: obu_forbidden_bit=0,
        // obu_type=0110, obu_extension_flag=0, obu_has_size_field=0,
        // obu_reserved_1bit=0 -> 0_0110_0_0_0 = 0x30. Per av1-isobmff's "AV1
        // Sample Format", this is only permitted for the last OBU in a
        // sample, whose payload then fills the rest of the buffer.
        let bytes = [0x30, 0xAB, 0xCD];
        let obus = av1::parse_obus(&bytes).expect("well-formed OBU stream");
        assert_eq!(obus.len(), 1);
        assert_eq!(obus[0].obu_type, av1::ObuType::Frame);
        assert_eq!(obus[0].payload, &[0xAB, 0xCD]);
    }

    #[test]
    fn parse_obus_rejects_forbidden_bit_and_truncation() {
        assert!(av1::parse_obus(&[0x80]).is_err(), "obu_forbidden_bit set");
        assert!(av1::parse_obus(&[]).unwrap().is_empty());
        // obu_has_size_field=1 but the leb128 byte is missing entirely.
        assert!(av1::parse_obus(&[0x0A]).is_err());
        // obu_size (5) claims more payload than the 1 byte that remains.
        assert!(av1::parse_obus(&[0x0A, 0x05, 0xAB]).is_err());
    }

    /// A Temporal Unit of two-byte empty OBUs is refused once it passes the
    /// OBU limit (#715, R5-05); one at the limit still parses, and a
    /// diagnostic summary names only the first few.
    #[test]
    fn a_temporal_unit_of_too_many_obus_is_refused() {
        // obu_type=15 (padding), obu_has_size_field=1, obu_size=0.
        let unit_of = |count: usize| [0x7A, 0x00].repeat(count);
        let at_limit = unit_of(av1::MAX_OBUS_PER_TEMPORAL_UNIT);
        let obus = av1::parse_obus(&at_limit).expect("at the limit");
        assert_eq!(obus.len(), av1::MAX_OBUS_PER_TEMPORAL_UNIT);
        assert!(av1::parse_obus(&unit_of(av1::MAX_OBUS_PER_TEMPORAL_UNIT + 1)).is_err());
        let summary = av1::summarize(&obus);
        assert!(summary.ends_with(",+4080 more]"), "{summary}");
        assert!(summary.len() < 400, "{summary}");
    }

    /// Big-endian, MSB-first bit writer mirroring [`av1`]'s private
    /// `BitReader`, test-only: builds synthetic Sequence Header OBU
    /// payloads to verify `av1::parse_sequence_header` extracts the exact
    /// fields that were written. Each test below writes every syntax
    /// element inline, in the exact order/width given by
    /// AOMediaCodec/av1-spec `06.bitstream.syntax.md`'s
    /// `sequence_header_obu()`/`color_config()` (the same tables
    /// `parse_sequence_header`'s own doc cites), rather than going through
    /// a shared "spec to bits" helper -- so a bug in one is not masked by
    /// the same bug in the other.
    #[derive(Default)]
    struct TestBitWriter {
        bytes: Vec<u8>,
        partial: u8,
        bit_pos: u8,
    }

    impl TestBitWriter {
        fn write_bit(&mut self, bit: bool) {
            self.partial = (self.partial << 1) | u8::from(bit);
            self.bit_pos += 1;
            if self.bit_pos == 8 {
                self.bytes.push(self.partial);
                self.partial = 0;
                self.bit_pos = 0;
            }
        }

        /// `f(n)`: writes the low `n_bits` of `value`, most-significant-bit-first.
        fn f(&mut self, value: u32, n_bits: u32) {
            for i in (0..n_bits).rev() {
                self.write_bit((value >> i) & 1 != 0);
            }
        }

        /// Zero-pads to the next byte boundary and returns the bytes.
        fn into_bytes(mut self) -> Vec<u8> {
            while self.bit_pos != 0 {
                self.write_bit(false);
            }
            self.bytes
        }
    }

    #[test]
    fn parses_a_reduced_still_picture_sequence_header_with_default_color_description() {
        let mut w = TestBitWriter::default();
        w.f(0, 3); // seq_profile = 0 (Main)
        w.f(1, 1); // still_picture = 1
        w.f(1, 1); // reduced_still_picture_header = 1
        w.f(4, 5); // seq_level_idx[0] = 4 (seq_tier[0] forced 0)
        // reduced_still_picture_header skips timing/operating-point/frame-id fields entirely.
        w.f(10, 4); // frame_width_bits_minus_1 = 10 (n = 11 bits)
        w.f(10, 4); // frame_height_bits_minus_1 = 10 (n = 11 bits)
        w.f(1919, 11); // max_frame_width_minus_1 = 1919 -> width = 1920
        w.f(1079, 11); // max_frame_height_minus_1 = 1079 -> height = 1080
        // frame_id_numbers_present_flag is forced 0 by reduced_still_picture_header (not written).
        w.f(0, 1); // use_128x128_superblock
        w.f(0, 1); // enable_filter_intra
        w.f(0, 1); // enable_intra_edge_filter
        // reduced_still_picture_header skips the enable_interintra_compound..order_hint_bits block.
        w.f(0, 1); // enable_superres
        w.f(0, 1); // enable_cdef
        w.f(0, 1); // enable_restoration
        // color_config():
        w.f(0, 1); // high_bitdepth = 0 (8-bit)
        // seq_profile != 2, so no twelve_bit read.
        w.f(0, 1); // mono_chrome = 0 (seq_profile != 1, so this bit is read)
        w.f(0, 1); // color_description_present_flag = 0 -> CP/TC/MC default to UNSPECIFIED(2)
        // Not the BT.709/sRGB/Identity shortcut (primaries default to 2, not 1) -> general branch:
        w.f(1, 1); // color_range = 1 (value irrelevant to this parser)
        // seq_profile == 0 -> subsampling_x = subsampling_y = 1 (not read from the bitstream).
        w.f(2, 2); // chroma_sample_position = 2 (subsampling_x && subsampling_y are both 1, so this IS read)
        let payload = w.into_bytes();

        let fields = av1::parse_sequence_header(&payload).expect("valid payload");
        assert_eq!(fields.seq_profile, 0);
        assert_eq!(fields.seq_level_idx_0, 4);
        assert_eq!(fields.seq_tier_0, 0);
        assert!(!fields.high_bitdepth);
        assert!(!fields.twelve_bit);
        assert!(!fields.monochrome);
        assert_eq!(fields.chroma_subsampling_x, 1);
        assert_eq!(fields.chroma_subsampling_y, 1);
        assert_eq!(fields.chroma_sample_position, 2);
        assert_eq!(fields.max_frame_width, 1920);
        assert_eq!(fields.max_frame_height, 1080);
        assert_eq!(
            (
                fields.frame_header.frame_width_bits,
                fields.frame_header.frame_height_bits
            ),
            (11, 11)
        );
        assert!(fields.frame_header.reduced_still_picture_header);
    }

    #[test]
    fn parses_a_non_reduced_sequence_header_with_two_operating_points_and_explicit_color_description()
     {
        let mut w = TestBitWriter::default();
        w.f(1, 3); // seq_profile = 1 (High)
        w.f(0, 1); // still_picture = 0
        w.f(0, 1); // reduced_still_picture_header = 0
        w.f(0, 1); // timing_info_present_flag = 0
        w.f(0, 1); // initial_display_delay_present_flag = 0
        w.f(1, 5); // operating_points_cnt_minus_1 = 1 (two operating points)
        // operating point 0:
        w.f(0, 12); // operating_point_idc[0]
        w.f(8, 5); // seq_level_idx[0] = 8 (> 7, so seq_tier[0] is read)
        w.f(1, 1); // seq_tier[0] = 1 (High tier)
        // decoder_model_info_present_flag is forced 0, so operating_parameters_info() never
        // appears; initial_display_delay_present_flag == 0, so nothing more for this point.
        // operating point 1:
        w.f(0, 12); // operating_point_idc[1]
        w.f(4, 5); // seq_level_idx[1] = 4 (<= 7, seq_tier[1] = 0, not read)
        w.f(11, 4); // frame_width_bits_minus_1 = 11 (n = 12 bits)
        w.f(11, 4); // frame_height_bits_minus_1 = 11 (n = 12 bits)
        w.f(3839, 12); // max_frame_width_minus_1 = 3839 -> width = 3840
        w.f(2159, 12); // max_frame_height_minus_1 = 2159 -> height = 2160
        w.f(0, 1); // frame_id_numbers_present_flag = 0 (explicitly read; not reduced)
        w.f(1, 1); // use_128x128_superblock
        w.f(1, 1); // enable_filter_intra
        w.f(0, 1); // enable_intra_edge_filter
        // Not reduced -> the full block:
        w.f(0, 1); // enable_interintra_compound
        w.f(0, 1); // enable_masked_compound
        w.f(0, 1); // enable_warped_motion
        w.f(0, 1); // enable_dual_filter
        w.f(1, 1); // enable_order_hint = 1
        w.f(0, 1); // enable_jnt_comp
        w.f(0, 1); // enable_ref_frame_mvs
        w.f(1, 1); // seq_choose_screen_content_tools = 1 -> SELECT (2), no explicit bit
        w.f(1, 1); // seq_choose_integer_mv = 1 -> SELECT, no explicit bit (read because 2 > 0)
        w.f(2, 3); // order_hint_bits_minus_1 = 2 (enable_order_hint == 1)
        w.f(1, 1); // enable_superres
        w.f(1, 1); // enable_cdef
        w.f(1, 1); // enable_restoration
        // color_config():
        w.f(1, 1); // high_bitdepth = 1
        // seq_profile == 1, not 2, so no twelve_bit read even though high_bitdepth is set.
        // seq_profile == 1 -> mono_chrome is NOT read (forced 0).
        w.f(1, 1); // color_description_present_flag = 1
        w.f(9, 8); // color_primaries = 9 (BT.2020)
        w.f(16, 8); // transfer_characteristics = 16 (PQ)
        w.f(9, 8); // matrix_coefficients = 9 (BT.2020 NCL)
        // Not the BT.709/sRGB/Identity shortcut (primaries=9) -> general branch:
        w.f(1, 1); // color_range = 1
        // seq_profile == 1 -> subsampling_x = subsampling_y = 0 (not read); both zero -> no
        // chroma_sample_position read either.
        let payload = w.into_bytes();

        let fields = av1::parse_sequence_header(&payload).expect("valid payload");
        assert_eq!(fields.seq_profile, 1);
        assert_eq!(fields.seq_level_idx_0, 8);
        assert_eq!(fields.seq_tier_0, 1);
        assert!(fields.high_bitdepth);
        assert!(!fields.twelve_bit);
        assert!(!fields.monochrome);
        assert_eq!(fields.chroma_subsampling_x, 0);
        assert_eq!(fields.chroma_subsampling_y, 0);
        assert_eq!(fields.chroma_sample_position, 0);
        assert_eq!(fields.max_frame_width, 3840);
        assert_eq!(fields.max_frame_height, 2160);
    }

    #[test]
    fn parses_a_monochrome_sequence_header() {
        let mut w = TestBitWriter::default();
        w.f(0, 3); // seq_profile = 0
        w.f(1, 1); // still_picture = 1
        w.f(1, 1); // reduced_still_picture_header = 1
        w.f(0, 5); // seq_level_idx[0] = 0
        w.f(5, 4); // frame_width_bits_minus_1 = 5 (n = 6 bits)
        w.f(5, 4); // frame_height_bits_minus_1 = 5 (n = 6 bits)
        w.f(63, 6); // max_frame_width_minus_1 = 63 -> width = 64
        w.f(63, 6); // max_frame_height_minus_1 = 63 -> height = 64
        w.f(0, 1); // use_128x128_superblock
        w.f(0, 1); // enable_filter_intra
        w.f(0, 1); // enable_intra_edge_filter
        w.f(0, 1); // enable_superres
        w.f(0, 1); // enable_cdef
        w.f(0, 1); // enable_restoration
        // color_config():
        w.f(0, 1); // high_bitdepth = 0
        w.f(1, 1); // mono_chrome = 1 (seq_profile != 1, so this bit is read)
        w.f(0, 1); // color_description_present_flag = 0
        // mono_chrome branch reads exactly one more bit (color_range) then returns:
        w.f(1, 1); // color_range (value irrelevant to this parser)
        let payload = w.into_bytes();

        let fields = av1::parse_sequence_header(&payload).expect("valid payload");
        assert!(fields.monochrome);
        assert_eq!(fields.chroma_subsampling_x, 1);
        assert_eq!(fields.chroma_subsampling_y, 1);
        assert_eq!(fields.chroma_sample_position, 0);
        assert_eq!(fields.max_frame_width, 64);
        assert_eq!(fields.max_frame_height, 64);
    }

    #[test]
    fn rejects_timing_info_present_flag() {
        let mut w = TestBitWriter::default();
        w.f(0, 3); // seq_profile
        w.f(0, 1); // still_picture
        w.f(0, 1); // reduced_still_picture_header = 0
        w.f(1, 1); // timing_info_present_flag = 1
        let payload = w.into_bytes();
        let error = av1::parse_sequence_header(&payload).expect_err("must reject timing info");
        assert!(error.contains("timing_info_present_flag"));
    }

    #[test]
    fn parse_sequence_header_rejects_a_truncated_payload() {
        assert!(av1::parse_sequence_header(&[]).is_err());
        // Eight bits is nowhere near enough for even the reduced branch.
        assert!(av1::parse_sequence_header(&[0x00]).is_err());
    }

    #[test]
    fn build_av1c_packs_the_header_bytes_exactly_per_the_isobmff_spec() {
        // AOMediaCodec/av1-isobmff `index.bs` section 2.3.3
        // (`AV1CodecConfigurationRecord`): marker(1)=1,version(7)=1 ->
        // 0x81; seq_profile(3)=0,seq_level_idx_0(5)=4 -> 0b000_00100 =
        // 0x04; seq_tier_0(1)=0,high_bitdepth(1)=0,twelve_bit(1)=0,
        // monochrome(1)=0,ss_x(1)=1,ss_y(1)=1,csp(2)=0b00 ->
        // 0b0_0_0_0_1_1_00 = 0x0C; reserved/no-delay byte -> 0x00.
        let fields = av1::SequenceHeaderFields {
            seq_profile: 0,
            seq_level_idx_0: 4,
            seq_tier_0: 0,
            high_bitdepth: false,
            twelve_bit: false,
            monochrome: false,
            chroma_subsampling_x: 1,
            chroma_subsampling_y: 1,
            chroma_sample_position: 0,
            max_frame_width: 1920,
            max_frame_height: 1080,
            frame_header: av1::FrameHeaderSyntax::default(),
        };
        let sequence_header_obu = [0xAA, 0xBB, 0xCC];
        let record = av1::build_av1c(&fields, &sequence_header_obu);
        assert_eq!(record, vec![0x81, 0x04, 0x0C, 0x00, 0xAA, 0xBB, 0xCC]);
    }

    #[test]
    fn build_av1c_packs_a_second_field_combination_correctly() {
        // seq_profile(3)=2,seq_level_idx_0(5)=31 -> 0b010_11111 = 0x5F;
        // seq_tier_0(1)=1,high_bitdepth(1)=1,twelve_bit(1)=0,
        // monochrome(1)=1,ss_x(1)=1,ss_y(1)=1,csp(2)=0b11 ->
        // 0b1_1_0_1_1_1_11 = 0xDF.
        let fields = av1::SequenceHeaderFields {
            seq_profile: 2,
            seq_level_idx_0: 31,
            seq_tier_0: 1,
            high_bitdepth: true,
            twelve_bit: false,
            monochrome: true,
            chroma_subsampling_x: 1,
            chroma_subsampling_y: 1,
            chroma_sample_position: 3,
            max_frame_width: 64,
            max_frame_height: 64,
            frame_header: av1::FrameHeaderSyntax::default(),
        };
        let sequence_header_obu = [0x01, 0x02];
        let record = av1::build_av1c(&fields, &sequence_header_obu);
        assert_eq!(record, vec![0x81, 0x5F, 0xDF, 0x00, 0x01, 0x02]);
        // configOBUs is the input slice, byte-for-byte, never re-serialised.
        assert_eq!(&record[4..], &sequence_header_obu);
    }

    /// A non-reduced sequence header payload: profile 0, one operating point,
    /// `bits`-bit size fields, `width` x `height`, order hints of 7 bits,
    /// screen content tools chosen per frame, 8-bit 4:2:0.
    fn full_sequence_header(width: u32, height: u32, bits: u32) -> Vec<u8> {
        let mut w = TestBitWriter::default();
        w.f(0, 3); // seq_profile
        w.f(0, 1); // still_picture
        w.f(0, 1); // reduced_still_picture_header
        w.f(0, 1); // timing_info_present_flag
        w.f(0, 1); // initial_display_delay_present_flag
        w.f(0, 5); // operating_points_cnt_minus_1
        w.f(0, 12); // operating_point_idc[0]
        w.f(4, 5); // seq_level_idx[0]
        w.f(bits - 1, 4); // frame_width_bits_minus_1
        w.f(bits - 1, 4); // frame_height_bits_minus_1
        w.f(width - 1, bits);
        w.f(height - 1, bits);
        w.f(0, 1); // frame_id_numbers_present_flag
        w.f(0, 3); // 128x128 superblock, filter intra, intra edge filter
        w.f(0, 4); // interintra, masked, warped, dual filter
        w.f(1, 1); // enable_order_hint
        w.f(0, 2); // jnt_comp, ref_frame_mvs
        w.f(1, 1); // seq_choose_screen_content_tools (SELECT)
        w.f(1, 1); // seq_choose_integer_mv (SELECT)
        w.f(6, 3); // order_hint_bits_minus_1 (7 bits)
        w.f(0, 3); // superres, cdef, restoration
        w.f(0, 1); // high_bitdepth
        w.f(0, 1); // mono_chrome
        w.f(0, 1); // color_description_present_flag
        w.f(0, 1); // color_range
        w.f(0, 2); // chroma_sample_position
        w.into_bytes()
    }

    /// A shown key frame's header, with an explicit size when `size` is set.
    fn key_frame_header(bits: u32, size: Option<(u32, u32)>) -> Vec<u8> {
        let mut w = TestBitWriter::default();
        w.f(0, 1); // show_existing_frame
        w.f(0, 2); // frame_type = KEY_FRAME
        w.f(1, 1); // show_frame (error_resilient_mode implied)
        w.f(0, 1); // disable_cdf_update
        w.f(0, 1); // allow_screen_content_tools
        w.f(u32::from(size.is_some()), 1); // frame_size_override_flag
        w.f(0, 7); // order_hint
        if let Some((width, height)) = size {
            w.f(width - 1, bits);
            w.f(height - 1, bits);
        }
        w.f(0, 8); // what follows (render_size and on), not read
        w.into_bytes()
    }

    /// An inter frame's header with a size override: a found reference, or
    /// an explicit size.
    fn inter_frame_header(bits: u32, size: Option<(u32, u32)>) -> Vec<u8> {
        let mut w = TestBitWriter::default();
        w.f(0, 1); // show_existing_frame
        w.f(1, 2); // frame_type = INTER_FRAME
        w.f(1, 1); // show_frame
        w.f(0, 1); // error_resilient_mode
        w.f(0, 1); // disable_cdf_update
        w.f(0, 1); // allow_screen_content_tools
        w.f(1, 1); // frame_size_override_flag
        w.f(3, 7); // order_hint
        w.f(0, 3); // primary_ref_frame
        w.f(1, 8); // refresh_frame_flags
        w.f(0, 1); // frame_refs_short_signaling
        for _ in 0..7 {
            w.f(0, 3); // ref_frame_idx
        }
        match size {
            None => w.f(1, 1), // found_ref
            Some((width, height)) => {
                for _ in 0..7 {
                    w.f(0, 1); // found_ref = 0
                }
                w.f(width - 1, bits);
                w.f(height - 1, bits);
            }
        }
        w.f(0, 8);
        w.into_bytes()
    }

    fn obu(obu_type: u8, payload: &[u8]) -> Vec<u8> {
        let mut bytes = vec![(obu_type << 3) | 0x02, u8::try_from(payload.len()).unwrap()];
        bytes.extend_from_slice(payload);
        bytes
    }

    #[test]
    fn a_frame_header_is_read_up_to_its_size() {
        let sequence = av1::parse_sequence_header(&full_sequence_header(1920, 1080, 16)).unwrap();
        assert_eq!(sequence.frame_header.order_hint_bits, 7);
        let size = |payload: &[u8]| av1::frame_header_size(payload, &sequence);
        assert_eq!(
            size(&key_frame_header(16, None)),
            Ok(av1::FrameHeaderSize::SequenceMaximum)
        );
        assert_eq!(
            size(&key_frame_header(16, Some((1280, 720)))),
            Ok(av1::FrameHeaderSize::Explicit {
                width: 1280,
                height: 720
            })
        );
        assert_eq!(
            size(&inter_frame_header(16, None)),
            Ok(av1::FrameHeaderSize::FromReference)
        );
        assert_eq!(
            size(&inter_frame_header(16, Some((16384, 16384)))),
            Ok(av1::FrameHeaderSize::Explicit {
                width: 16384,
                height: 16384
            })
        );
        assert_eq!(size(&[0x80]), Ok(av1::FrameHeaderSize::ShowExisting));
    }

    /// Sixteen-bit size fields are what Intel's encoder writes for every
    /// stream: a 1080p sequence with no override is admitted; a frame that
    /// overrides its size past the sequence's maximum is refused, key or
    /// inter; an 8K stream and a resize within its maximum are admitted; a
    /// header cut short is refused.
    #[test]
    fn a_frame_larger_than_its_sequence_header_is_refused() {
        let fhd = av1::parse_sequence_header(&full_sequence_header(1920, 1080, 16)).unwrap();
        let unit = |payloads: &[Vec<u8>]| payloads.concat();
        let admit = |bytes: &[u8], sequence: &av1::SequenceHeaderFields| {
            av1::admit_frame_headers(&av1::parse_obus(bytes).unwrap(), sequence)
        };
        assert_eq!(
            admit(&unit(&[obu(6, &key_frame_header(16, None))]), &fhd),
            Ok(())
        );
        let attack = admit(
            &unit(&[obu(6, &key_frame_header(16, Some((16384, 16384))))]),
            &fhd,
        );
        assert!(attack.unwrap_err().contains("16384x16384"));
        let attack = admit(
            &unit(&[obu(3, &inter_frame_header(16, Some((1921, 1080))))]),
            &fhd,
        );
        assert!(attack.is_err());
        assert_eq!(
            admit(&unit(&[obu(3, &inter_frame_header(16, None))]), &fhd),
            Ok(())
        );

        let uhd8k = av1::parse_sequence_header(&full_sequence_header(7680, 4320, 13)).unwrap();
        assert_eq!(
            admit(&unit(&[obu(6, &key_frame_header(13, None))]), &uhd8k),
            Ok(())
        );
        assert_eq!(
            admit(
                &unit(&[obu(6, &key_frame_header(13, Some((7680, 4320))))]),
                &uhd8k
            ),
            Ok(())
        );
        assert_eq!(
            admit(
                &unit(&[obu(3, &inter_frame_header(13, Some((3840, 2160))))]),
                &uhd8k
            ),
            Ok(())
        );

        // Cut inside the explicit size.
        let cut = &key_frame_header(16, Some((1280, 720)))[..3];
        assert!(
            av1::frame_header_size(cut, &fhd)
                .unwrap_err()
                .contains("truncated")
        );
    }

    /// A frame header before the unit's sequence header would be admitted
    /// under that header's syntax while a decoder reads it under the one
    /// before: the unit is refused, whatever the frame says.
    #[test]
    fn a_frame_header_before_its_first_sequence_header_is_refused() {
        let sequence_header = full_sequence_header(1280, 720, 16);
        let fields = av1::parse_sequence_header(&sequence_header).unwrap();
        let frame = obu(6, &key_frame_header(16, Some((1280, 720))));
        let admit =
            |bytes: &[u8]| av1::admit_frame_headers(&av1::parse_obus(bytes).unwrap(), &fields);
        assert_eq!(
            admit(&[obu(1, &sequence_header), frame.clone()].concat()),
            Ok(())
        );
        // A sequence header repeated after a frame (av1-spec §7.5).
        assert_eq!(
            admit(
                &[
                    obu(1, &sequence_header),
                    frame.clone(),
                    obu(1, &sequence_header),
                    frame.clone()
                ]
                .concat()
            ),
            Ok(())
        );
        for frame_header in [
            frame,
            obu(3, &key_frame_header(16, None)),
            obu(7, &key_frame_header(16, None)),
        ] {
            let refused = admit(&[frame_header, obu(1, &sequence_header)].concat());
            assert!(
                refused
                    .unwrap_err()
                    .contains("before the first sequence header")
            );
        }
    }
}
