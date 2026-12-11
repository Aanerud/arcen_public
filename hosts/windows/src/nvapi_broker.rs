// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! NvAPI EDID writes for an unelevated session agent (#765, #711 R4-06).
//!
//! `NvAPI_GPU_SetEDID` requires administrator rights (`nvapi.h`), and the
//! session agent runs with the signed-in user's filtered token, an
//! administrator's as much as a standard account's. So the agent asks the
//! broker, which runs as LocalSystem, over a pipe pair of its own (never the
//! Deck's stream): one JSON line per request naming the display (NvAPI
//! display id, output id, adapter LUID) and a typed write, one line back.
//!
//! The write is a clear, an Arcen display by value (size, refresh, physical
//! size, identity, colour: `arcen_outputs::edid::ArcenEdid`), whose bytes
//! the broker generates itself, or the restore of the display's own EDID,
//! which the broker writes only when it is exactly what it read before this
//! agent's first write. The agent never hands the broker other bytes to
//! write: its client turns the EDID it means into one of those requests
//! (`ArcenEdid::parse`, which proves the values regenerate it byte for
//! byte). The broker re-reads the display from NvAPI, applies the shared
//! `arcen_outputs::edid_provisioning::decide_edid_write` (a GPU that permits
//! EDID writes, and one of those three), writes, and answers.
//! Nothing else NvAPI does for the agent (reads, topology, custom timings)
//! moves: the agent's own journals and rollbacks keep calling
//! `NvapiDriver::set_edid`, which comes here when the agent has the pipe.
//! A rollback the agent cannot finish leaves its display journal for the
//! LocalSystem console restore (`restore_displays_as_system`), which writes
//! NvAPI directly.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};

use arcen_outputs::edid::{ArcenEdid, ArcenEdidKind};
use arcen_outputs::edid_provisioning::EdidWrite;

use crate::nvapi::AdapterLuid;

/// Version of the request below; a broker refuses another. Version 2 (N-02)
/// replaced version 1's raw bytes with a typed write; the agent and the
/// broker are one binary, so no version 1 peer remains.
const EDID_WRITE_VERSION: u16 = 2;
/// Longest line either side sends, newline included: 256 EDID bytes are
/// 512 hex characters, the rest a few short fields.
const MAX_LINE_BYTES: usize = 4096;
/// What `NV_EDID` carries.
const MAX_EDID_BYTES: usize = 256;

/// One EDID write the agent asks the broker for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EdidWriteRequest {
    pub version: u16,
    pub display_id: u32,
    pub output_id: u32,
    #[serde(with = "crate::nvapi::AdapterLuidSerde")]
    pub adapter_luid: AdapterLuid,
    pub write: EdidWireWrite,
}

/// The write an [`EdidWriteRequest`] asks for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum EdidWireWrite {
    /// Remove what the agent added.
    Clear,
    /// An Arcen display; the broker generates its bytes.
    Generate(GeneratedDisplay),
    /// The display's own EDID, as lowercase hex, written back only when it
    /// is exactly what the broker read before the agent's first write.
    Restore { edid_hex: String },
}

/// The values of one Arcen display (`ArcenEdid`), on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GeneratedDisplay {
    pub hdr10: bool,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub width_mm: u32,
    pub height_mm: u32,
    pub product_id: u16,
    pub serial: u32,
    pub primaries: arcen_media::ColorPrimaries,
    pub hdr_luminance_codes: Vec<u8>,
}

impl From<ArcenEdid> for GeneratedDisplay {
    fn from(display: ArcenEdid) -> Self {
        Self {
            hdr10: display.kind == ArcenEdidKind::Hdr10,
            width: display.width,
            height: display.height,
            refresh_hz: display.refresh_hz,
            width_mm: display.width_mm,
            height_mm: display.height_mm,
            product_id: display.product_id,
            serial: display.serial,
            primaries: display.primaries,
            hdr_luminance_codes: display.hdr_luminance_codes,
        }
    }
}

impl From<GeneratedDisplay> for ArcenEdid {
    fn from(display: GeneratedDisplay) -> Self {
        Self {
            kind: if display.hdr10 {
                ArcenEdidKind::Hdr10
            } else {
                ArcenEdidKind::Sdr
            },
            width: display.width,
            height: display.height,
            refresh_hz: display.refresh_hz,
            width_mm: display.width_mm,
            height_mm: display.height_mm,
            product_id: display.product_id,
            serial: display.serial,
            primaries: display.primaries,
            hdr_luminance_codes: display.hdr_luminance_codes,
        }
    }
}

impl EdidWireWrite {
    /// The request for writing `edid` (empty: clears): an Arcen display by
    /// value when `edid` is exactly one the shared generator makes, else
    /// the restore of the display's own EDID.
    fn for_edid(edid: &[u8]) -> Self {
        if edid.is_empty() {
            return Self::Clear;
        }
        ArcenEdid::parse(edid).map_or_else(
            || Self::Restore {
                edid_hex: encode_hex(edid),
            },
            |display| Self::Generate(display.into()),
        )
    }
}

/// A request's write, decoded for the shared decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DecodedWrite {
    Clear,
    Generate(ArcenEdid),
    Restore(Vec<u8>),
}

impl DecodedWrite {
    fn decode(write: &EdidWireWrite) -> Result<Self, String> {
        Ok(match write {
            EdidWireWrite::Clear => Self::Clear,
            EdidWireWrite::Generate(display) => Self::Generate(display.clone().into()),
            EdidWireWrite::Restore { edid_hex } => {
                let edid = decode_hex(edid_hex)?;
                if edid.is_empty() {
                    return Err("a restore names no EDID; ask for a clear".to_string());
                }
                Self::Restore(edid)
            }
        })
    }

    pub(crate) fn as_write(&self) -> EdidWrite<'_> {
        match self {
            Self::Clear => EdidWrite::Clear,
            Self::Generate(display) => EdidWrite::Generate(display),
            Self::Restore(edid) => EdidWrite::Restore(edid),
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::Clear => "clear",
            Self::Generate(_) => "generate",
            Self::Restore(_) => "restore",
        }
    }
}

/// The broker's answer to one [`EdidWriteRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub(crate) enum EdidWriteAnswer {
    /// NvAPI accepted the write.
    Written,
    /// The broker would not make this write (a shared
    /// `EdidWriteRefusal` token, or why the request is not one it reads).
    Refused { reason: String },
    /// The broker tried and NvAPI failed.
    Failed { error: String },
}

fn encode_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut text, byte| {
            let _ = write!(text, "{byte:02x}");
            text
        })
}

fn decode_hex(text: &str) -> Result<Vec<u8>, String> {
    if !text.len().is_multiple_of(2) || text.len() > MAX_EDID_BYTES * 2 {
        return Err("edid_hex must be at most 256 whole bytes".to_string());
    }
    (0..text.len())
        .step_by(2)
        .map(|index| {
            text.get(index..index + 2)
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
                .ok_or_else(|| "edid_hex is not hexadecimal".to_string())
        })
        .collect()
}

/// One line, at most [`MAX_LINE_BYTES`]; `None` at the end of the stream.
fn read_line_bounded(reader: &mut impl BufRead) -> Result<Option<String>, String> {
    let mut line = Vec::new();
    let read = reader
        .by_ref()
        .take(MAX_LINE_BYTES as u64)
        .read_until(b'\n', &mut line)
        .map_err(|error| format!("read the EDID write channel: {error}"))?;
    if read == 0 {
        return Ok(None);
    }
    if line.pop() != Some(b'\n') {
        return Err(format!(
            "an EDID write line was longer than {MAX_LINE_BYTES} bytes or cut off"
        ));
    }
    String::from_utf8(line)
        .map(Some)
        .map_err(|_| "an EDID write line is not UTF-8".to_string())
}

fn write_line(writer: &mut impl Write, value: &impl Serialize) -> Result<(), String> {
    let mut text = serde_json::to_string(value)
        .map_err(|error| format!("serialize an EDID write line: {error}"))?;
    text.push('\n');
    writer
        .write_all(text.as_bytes())
        .and_then(|()| writer.flush())
        .map_err(|error| format!("write the EDID write channel: {error}"))
}

struct AgentClient {
    reader: BufReader<std::fs::File>,
    writer: std::fs::File,
}

static AGENT_CLIENT: OnceLock<Mutex<AgentClient>> = OnceLock::new();

/// Takes the agent's end of the EDID write channel the broker passed in
/// (`--nvapi-edid-read`, `--nvapi-edid-write`). From then on every
/// `NvapiDriver::set_edid` in this process goes through the broker.
#[cfg(windows)]
pub(crate) fn install_agent_client(read_handle: isize, write_handle: isize) -> Result<(), String> {
    use std::os::windows::io::FromRawHandle;

    if read_handle == 0 || read_handle == -1 || write_handle == 0 || write_handle == -1 {
        return Err("session agent received an invalid EDID write channel handle".to_string());
    }
    // SAFETY: CreateProcessAsUser inherited exactly these two uniquely-owned
    // pipe handles into this process. Each value is consumed once and the
    // resulting Files close them on drop.
    let reader = unsafe { std::fs::File::from_raw_handle(read_handle as _) };
    // SAFETY: same ownership contract as the read handle above.
    let writer = unsafe { std::fs::File::from_raw_handle(write_handle as _) };
    AGENT_CLIENT
        .set(Mutex::new(AgentClient {
            reader: BufReader::new(reader),
            writer,
        }))
        .map_err(|_| "the EDID write channel is already installed".to_string())
}

/// Writes `edid` (empty: clears) to one display through the broker, or
/// `None` when this process has no EDID write channel (the broker itself, an
/// operator's command, the console restore), which writes NvAPI directly.
pub(crate) fn write_edid_through_broker(
    display_id: u32,
    output_id: u32,
    adapter_luid: AdapterLuid,
    edid: &[u8],
) -> Option<Result<(), String>> {
    let client = AGENT_CLIENT.get()?;
    Some((|| {
        let mut client = client
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let request = EdidWriteRequest {
            version: EDID_WRITE_VERSION,
            display_id,
            output_id,
            adapter_luid,
            write: EdidWireWrite::for_edid(edid),
        };
        write_line(&mut client.writer, &request)?;
        let line = read_line_bounded(&mut client.reader)?
            .ok_or_else(|| "the Pier service closed the EDID write channel".to_string())?;
        match serde_json::from_str::<EdidWriteAnswer>(&line)
            .map_err(|error| format!("decode the EDID write answer: {error}"))?
        {
            EdidWriteAnswer::Written => Ok(()),
            EdidWriteAnswer::Refused { reason } => Err(format!(
                "the Pier service refused the EDID write to display 0x{display_id:08x}: {reason}"
            )),
            EdidWriteAnswer::Failed { error } => Err(format!(
                "NvAPI_GPU_SetEDID through the Pier service failed: {error}"
            )),
        }
    })())
}

/// Serves one agent's EDID write channel until the agent closes it. Runs on
/// a thread of its own in the broker; `serve_one` makes each write.
pub(crate) fn serve<R: Read, W: Write>(
    reader: R,
    mut writer: W,
    session_log_id: &arcen_telemetry::CorrelationId,
    mut serve_one: impl FnMut(&EdidWriteRequest, &DecodedWrite, &mut WriteHistory) -> EdidWriteAnswer,
) {
    let mut reader = BufReader::new(reader);
    let mut history = WriteHistory::default();
    loop {
        let line = match read_line_bounded(&mut reader) {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(error) => {
                tracing::warn!(
                    target: crate::logging::DISPLAY,
                    sid = %session_log_id,
                    %error,
                    "the session agent's EDID write channel is closed on a bad line"
                );
                break;
            }
        };
        let answer = match serde_json::from_str::<EdidWriteRequest>(&line) {
            Err(error) => EdidWriteAnswer::Refused {
                reason: format!("malformed request: {error}"),
            },
            Ok(request) if request.version != EDID_WRITE_VERSION => EdidWriteAnswer::Refused {
                reason: format!(
                    "request version {} is not {EDID_WRITE_VERSION}",
                    request.version
                ),
            },
            Ok(request) => match DecodedWrite::decode(&request.write) {
                Err(reason) => EdidWriteAnswer::Refused { reason },
                Ok(write) => {
                    let answer = serve_one(&request, &write, &mut history);
                    tracing::info!(
                        target: crate::logging::DISPLAY,
                        sid = %session_log_id,
                        display_id = format_args!("0x{:08x}", request.display_id),
                        output_id = format_args!("0x{:08x}", request.output_id),
                        write = write.kind(),
                        answer = ?answer,
                        "EDID write asked by the session agent"
                    );
                    answer
                }
            },
        };
        if write_line(&mut writer, &answer).is_err() {
            break;
        }
    }
}

/// What the broker read from each display before the agent's first write to
/// it: the one EDID it will write back as a restore.
#[derive(Debug, Default)]
pub(crate) struct WriteHistory {
    originals: BTreeMap<u32, Option<Vec<u8>>>,
}

impl WriteHistory {
    /// The display's EDID before this agent's first write: the recorded one,
    /// or `current` when nothing was written yet.
    fn original<'a>(&'a self, display_id: u32, current: Option<&'a [u8]>) -> Option<&'a [u8]> {
        self.originals
            .get(&display_id)
            .map_or(current, Option::as_deref)
    }

    fn record(&mut self, display_id: u32, current: Option<Vec<u8>>) {
        self.originals.entry(display_id).or_insert(current);
    }
}

/// Decides and makes one EDID write as the broker: the display must be
/// the NvAPI display of the named GPU at the named output, read again now,
/// and the write one the shared rule allows, whose bytes it decides.
#[cfg(windows)]
pub(crate) fn write_as_service(
    request: &EdidWriteRequest,
    write: &DecodedWrite,
    history: &mut WriteHistory,
) -> EdidWriteAnswer {
    use crate::nvapi::NvapiDriver as _;

    let refused = |reason: String| EdidWriteAnswer::Refused { reason };
    let report = match crate::nvapi_inventory::inventory() {
        Ok(report) => report,
        Err(error) => {
            return EdidWriteAnswer::Failed {
                error: format!("read the NVIDIA displays: {error}"),
            }
        }
    };
    let Some(provisioning) =
        crate::nvapi_headless::edid_provisioning_at(&report, request.adapter_luid)
    else {
        return refused("no NVIDIA GPU has that adapter LUID".to_string());
    };
    let known = report
        .gpus
        .iter()
        .filter(|gpu| gpu.adapter_luid == Some(request.adapter_luid))
        .flat_map(|gpu| gpu.displays.iter())
        .any(|display| {
            display.display_id == request.display_id && display.output_id == Some(request.output_id)
        });
    if !known {
        return refused("the display is not that GPU's at that output".to_string());
    }
    let mut driver = match crate::nvapi::Nvapi::load() {
        Ok(driver) => driver,
        Err(error) => return EdidWriteAnswer::Failed { error },
    };
    let mapping = match driver.map_headless_display_id(request.display_id, request.adapter_luid) {
        Ok(mapping) if mapping.output_id == request.output_id => mapping,
        Ok(_) => return refused("the display changed output".to_string()),
        Err(error) => return EdidWriteAnswer::Failed { error },
    };
    let current = match driver.get_edid(mapping) {
        Ok(current) => current,
        Err(error) => return EdidWriteAnswer::Failed { error },
    };
    let edid = match arcen_outputs::edid_provisioning::decide_edid_write(
        &provisioning,
        write.as_write(),
        history.original(request.display_id, current.as_deref()),
        MAX_EDID_BYTES,
    ) {
        Ok(edid) => edid,
        Err(refusal) => return refused(refusal.token().to_string()),
    };
    history.record(request.display_id, current);
    match driver.set_edid(mapping, &edid) {
        Ok(()) => EdidWriteAnswer::Written,
        Err(error) => EdidWriteAnswer::Failed { error },
    }
}

#[cfg(not(windows))]
pub(crate) fn write_as_service(
    _request: &EdidWriteRequest,
    _write: &DecodedWrite,
    _history: &mut WriteHistory,
) -> EdidWriteAnswer {
    EdidWriteAnswer::Failed {
        error: "NvAPI is only available on Windows".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(write: EdidWireWrite) -> EdidWriteRequest {
        EdidWriteRequest {
            version: EDID_WRITE_VERSION,
            display_id: 0x8206_1081,
            output_id: 0x400,
            adapter_luid: AdapterLuid {
                low_part: 7,
                high_part: 0,
            },
            write,
        }
    }

    fn lines(text: &str) -> String {
        text.lines()
            .map(|line| format!("{line}\n"))
            .collect::<String>()
    }

    fn display_request() -> arcen_outputs::edid::EdidRequest {
        arcen_outputs::edid::EdidRequest {
            width: 2560,
            height: 1600,
            refresh_hz: 60,
            width_mm: 0.0,
            height_mm: 0.0,
            scale: 2.0,
            product_id: 0x2338,
            serial: 0x3600_2338,
            color: Some(arcen_media::display_color::DisplayColor::from_msg(
                &arcen_media::display_color::DisplayColorMsg {
                    gamut: arcen_media::display_color::DisplayGamutMsg::DisplayP3,
                    hdr_headroom: 16.0,
                    ..Default::default()
                },
            )),
        }
    }

    #[test]
    fn edid_bytes_cross_as_hex_and_oversize_or_odd_hex_is_refused() {
        let bytes = [0x00, 0xff, 0x10, 0xac];
        assert_eq!(encode_hex(&bytes), "00ff10ac");
        assert_eq!(decode_hex("00ff10ac"), Ok(bytes.to_vec()));
        assert_eq!(decode_hex(""), Ok(Vec::new()));
        assert!(decode_hex("0").is_err());
        assert!(decode_hex("zz").is_err());
        assert!(decode_hex(&"00".repeat(MAX_EDID_BYTES + 1)).is_err());
    }

    /// N-02: the agent asks for an Arcen display by value, and the broker's
    /// own generation of it, after the pipe, is the agent's EDID byte for
    /// byte; any other EDID can only be asked for as a restore.
    #[test]
    fn the_agent_asks_for_an_arcen_display_by_value_and_anything_else_as_a_restore() {
        assert_eq!(EdidWireWrite::for_edid(&[]), EdidWireWrite::Clear);
        for edid in [
            arcen_outputs::edid::generate_hdr10(display_request())
                .expect("hdr")
                .to_vec(),
            arcen_outputs::edid::generate_extended(display_request()).expect("sdr"),
            arcen_outputs::edid::generate_extended(arcen_outputs::edid::EdidRequest {
                width: 5120,
                height: 2880,
                ..display_request()
            })
            .expect("5k"),
        ] {
            let write = EdidWireWrite::for_edid(&edid);
            assert!(matches!(write, EdidWireWrite::Generate(_)), "{write:?}");
            let line = serde_json::to_string(&request(write)).unwrap();
            assert!(!line.contains("edid_hex"), "no bytes cross: {line}");
            let received: EdidWriteRequest = serde_json::from_str(&line).unwrap();
            let DecodedWrite::Generate(display) = DecodedWrite::decode(&received.write).unwrap()
            else {
                panic!("a generate request");
            };
            assert_eq!(display.generate().unwrap(), edid);
        }

        let mut monitor = arcen_outputs::edid::generate(display_request()).expect("edid");
        monitor[8..10].copy_from_slice(&[0x10, 0xac]);
        assert_eq!(
            EdidWireWrite::for_edid(&monitor),
            EdidWireWrite::Restore {
                edid_hex: encode_hex(&monitor)
            }
        );
        assert_eq!(
            DecodedWrite::decode(&EdidWireWrite::Restore {
                edid_hex: String::new()
            }),
            Err("a restore names no EDID; ask for a clear".to_string())
        );
    }

    #[test]
    fn the_broker_answers_each_line_and_refuses_what_it_cannot_read() {
        let good = serde_json::to_string(&request(EdidWireWrite::Clear)).unwrap();
        let mut old = request(EdidWireWrite::Clear);
        old.version = 1;
        let old = serde_json::to_string(&old).unwrap();
        let bytes = format!(
            r#"{{"version":{EDID_WRITE_VERSION},"display_id":1,"output_id":1,"adapter_luid":{{"low_part":7,"high_part":0}},"edid_hex":"00"}}"#
        );
        let input = lines(&format!("{good}\nnot json\n{old}\n{bytes}\n"));
        let mut output = Vec::new();
        let mut served = Vec::new();
        serve(
            input.as_bytes(),
            &mut output,
            &arcen_telemetry::CorrelationId::new("edid-write-test").expect("correlation"),
            |request, write, _| {
                served.push((request.display_id, write.clone()));
                EdidWriteAnswer::Written
            },
        );
        assert_eq!(served, vec![(0x8206_1081, DecodedWrite::Clear)]);
        let answers = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<EdidWriteAnswer>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(answers.len(), 4);
        assert_eq!(answers[0], EdidWriteAnswer::Written);
        assert!(
            matches!(&answers[1], EdidWriteAnswer::Refused { reason } if reason.starts_with("malformed"))
        );
        assert!(
            matches!(&answers[2], EdidWriteAnswer::Refused { reason } if reason.contains("version 1"))
        );
        assert!(
            matches!(&answers[3], EdidWriteAnswer::Refused { reason } if reason.starts_with("malformed")),
            "raw bytes are not a request: {:?}",
            answers[3]
        );
    }

    #[test]
    fn an_overlong_line_ends_the_channel() {
        let input = format!("{}\n", "x".repeat(MAX_LINE_BYTES + 10));
        let mut output = Vec::new();
        serve(
            input.as_bytes(),
            &mut output,
            &arcen_telemetry::CorrelationId::new("edid-write-test").expect("correlation"),
            |_, _, _| EdidWriteAnswer::Written,
        );
        assert!(output.is_empty());
    }

    #[test]
    fn the_original_is_what_the_display_carried_before_the_first_write() {
        let mut history = WriteHistory::default();
        let own = vec![1, 2, 3];
        assert_eq!(
            history.original(5, Some(own.as_slice())),
            Some(own.as_slice())
        );
        history.record(5, Some(own.clone()));
        history.record(5, Some(vec![9]));
        assert_eq!(history.original(5, Some(&[9][..])), Some(own.as_slice()));
        history.record(6, None);
        assert_eq!(history.original(6, Some(&[9][..])), None);
    }
}
