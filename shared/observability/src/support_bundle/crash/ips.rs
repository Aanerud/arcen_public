// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The projection of an Apple diagnostic report (`.ips`) a Pier's bundle may
//! carry (GAP-040).
//!
//! The report is untrusted text: its file name proves nothing, and any field
//! can hold what the program was handling. So nothing in it is copied. A
//! report is accepted only when it names the executable that was matched by
//! file name too (`app_name`, `procName`, the file name of `procPath`), and
//! the document that is written is built from fixed categories only:
//!
//! - versions, codes and times, each read through its own strict grammar and
//!   dropped when it does not match;
//! - the exception and signal as members of a fixed list, the exception
//!   subtype as one upper-case identifier (the address after it is dropped);
//! - thread and frame positions as integers: image index and image offset;
//! - each referenced image as index, UUID, architecture and a file name of
//!   a restricted alphabet.
//!
//! No symbol, message, path, register, address, process or account
//! identifier is carried. A stack is attributed unambiguously even when it is
//! cut: the faulting thread and any thread marked triggered are always kept,
//! every thread and frame keeps its original position, and the totals say
//! what was left out.

use serde_json::{Map, Value, json};

/// The schema of a projected report, `schema` in the document.
pub const PIER_CRASH_REPORT_SCHEMA: &str = "arcen-pier-crash-report-v2";

const MAX_THREADS: usize = 32;
const MAX_FRAMES_PER_THREAD: usize = 128;
const MAX_IMAGES: usize = 256;
/// The largest `imageOffset` taken as an offset into an image.
const MAX_IMAGE_OFFSET: u64 = 1 << 40;

const EXCEPTION_TYPES: &[&str] = &[
    "EXC_BAD_ACCESS",
    "EXC_BAD_INSTRUCTION",
    "EXC_ARITHMETIC",
    "EXC_EMULATION",
    "EXC_SOFTWARE",
    "EXC_BREAKPOINT",
    "EXC_SYSCALL",
    "EXC_MACH_SYSCALL",
    "EXC_RPC_ALERT",
    "EXC_CRASH",
    "EXC_RESOURCE",
    "EXC_GUARD",
    "EXC_CORPSE_NOTIFY",
];
const SIGNALS: &[&str] = &[
    "SIGABRT", "SIGSEGV", "SIGBUS", "SIGILL", "SIGFPE", "SIGTRAP", "SIGKILL", "SIGQUIT", "SIGSYS",
    "SIGPIPE", "SIGTERM",
];
const CPU_TYPES: &[&str] = &["ARM-64", "ARM-64E", "X86-64"];
const ARCHITECTURES: &[&str] = &["arm64", "arm64e", "x86_64", "x86_64h"];
const RELEASE_TYPES: &[&str] = &["User", "Beta", "Internal"];

/// Why a report was not turned into a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrashReportRefusal {
    /// Not UTF-8 text.
    NotText,
    /// Not the two JSON objects of an `.ips` report (header line, body).
    NotAnIpsReport,
    /// A well-formed report of another program, or one that does not agree
    /// with itself about which: its file name is not evidence.
    ProductMismatch,
    /// A field this projection must read has the wrong shape, or a frame
    /// names an image the report does not list.
    Malformed,
    /// More distinct images are referenced than a document names.
    TooManyImages,
    /// No stack frame survives: there is nothing to attribute.
    NoUsefulData,
}

/// Projects an Apple diagnostic report of the program `executable`.
///
/// # Errors
///
/// [`CrashReportRefusal`] when `bytes` is not an `.ips` report of
/// `executable`, is malformed, or leaves no stack.
pub fn sanitize_diagnostic_report(
    bytes: &[u8],
    executable: &str,
) -> Result<Value, CrashReportRefusal> {
    let text = std::str::from_utf8(bytes).map_err(|_| CrashReportRefusal::NotText)?;
    let (header, body) = text
        .split_once('\n')
        .ok_or(CrashReportRefusal::NotAnIpsReport)?;
    let (Ok(Value::Object(header)), Ok(Value::Object(body))) = (
        serde_json::from_str::<Value>(header),
        serde_json::from_str::<Value>(body),
    ) else {
        return Err(CrashReportRefusal::NotAnIpsReport);
    };
    if !belongs_to(&header, &body, executable) {
        return Err(CrashReportRefusal::ProductMismatch);
    }
    let stacks = stacks(&body)?;
    let mut document = Map::new();
    document.insert("schema".to_owned(), json!(PIER_CRASH_REPORT_SCHEMA));
    document.insert("source_format".to_owned(), json!("apple-ips"));
    document.insert("product".to_owned(), json!(executable));
    document.insert("header".to_owned(), Value::Object(header_fields(&header)));
    let mut out = body_fields(&body);
    out.extend(stacks);
    document.insert("body".to_owned(), Value::Object(out));
    Ok(Value::Object(document))
}

/// The report names `executable` as its program everywhere it names one.
fn belongs_to(header: &Map<String, Value>, body: &Map<String, Value>, executable: &str) -> bool {
    fn named<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
        map.get(key).and_then(Value::as_str)
    }
    if named(header, "app_name") != Some(executable) || named(body, "procName") != Some(executable)
    {
        return false;
    }
    // A path that is present must end in the same name.
    match body.get("procPath") {
        None => true,
        Some(path) => path
            .as_str()
            .and_then(|path| path.rsplit(['/', '\\']).next())
            .is_some_and(|leaf| leaf == executable),
    }
}

fn header_fields(header: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    keep(&mut out, "app_version", header, is_version);
    keep(&mut out, "build_version", header, is_version);
    keep(&mut out, "bug_type", header, is_bug_type);
    keep(&mut out, "os_version", header, is_os_version);
    keep(&mut out, "timestamp", header, is_timestamp);
    out
}

fn body_fields(body: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    keep(&mut out, "captureTime", body, is_timestamp);
    keep(&mut out, "cpuType", body, |text| CPU_TYPES.contains(&text));
    if let Some(Value::Object(version)) = body.get("osVersion") {
        let mut kept = Map::new();
        keep(&mut kept, "train", version, is_os_version);
        keep(&mut kept, "build", version, is_build_number);
        keep(&mut kept, "releaseType", version, |text| {
            RELEASE_TYPES.contains(&text)
        });
        out.insert("osVersion".to_owned(), Value::Object(kept));
    }
    if let Some(Value::Object(exception)) = body.get("exception") {
        let mut kept = Map::new();
        keep(&mut kept, "type", exception, |text| {
            EXCEPTION_TYPES.contains(&text)
        });
        keep(&mut kept, "signal", exception, |text| {
            SIGNALS.contains(&text)
        });
        // `KERN_INVALID_ADDRESS at 0x…`: the name stays, the address goes.
        if let Some(name) = exception
            .get("subtype")
            .and_then(Value::as_str)
            .and_then(|subtype| subtype.split(' ').next())
            .filter(|name| is_identifier(name))
        {
            kept.insert("subtype".to_owned(), json!(name));
        }
        out.insert("exception".to_owned(), Value::Object(kept));
    }
    if let Some(Value::Object(termination)) = body.get("termination") {
        let mut kept = Map::new();
        keep(&mut kept, "namespace", termination, is_identifier);
        if let Some(code) = termination.get("code").and_then(Value::as_i64) {
            kept.insert("code".to_owned(), json!(code));
        }
        out.insert("termination".to_owned(), Value::Object(kept));
    }
    out
}

/// The threads, the last exception backtrace and the images they use.
fn stacks(body: &Map<String, Value>) -> Result<Map<String, Value>, CrashReportRefusal> {
    let threads = body
        .get("threads")
        .and_then(Value::as_array)
        .ok_or(CrashReportRefusal::Malformed)?;
    let images = match body.get("usedImages") {
        None => &[][..],
        Some(Value::Array(images)) => images.as_slice(),
        Some(_) => return Err(CrashReportRefusal::Malformed),
    };
    let faulting = match body.get("faultingThread") {
        None => None,
        Some(value) => Some(
            value
                .as_u64()
                .and_then(|index| usize::try_from(index).ok())
                .filter(|index| *index < threads.len())
                .ok_or(CrashReportRefusal::Malformed)?,
        ),
    };
    let mut referenced = std::collections::BTreeSet::new();
    let mut projected = Vec::new();
    let mut included = threads_to_keep(threads, faulting)?;
    included.sort_unstable();
    for index in &included {
        projected.push(thread(
            *index,
            &threads[*index],
            images.len(),
            &mut referenced,
        )?);
    }
    let mut out = Map::new();
    if let Some(faulting) = faulting {
        out.insert("faultingThread".to_owned(), json!(faulting));
    }
    out.insert("threads_total".to_owned(), json!(threads.len()));
    out.insert("threads_included".to_owned(), json!(included.len()));
    out.insert("threads".to_owned(), Value::Array(projected));
    if let Some(frames) = body.get("lastExceptionBacktrace") {
        let frames = frames.as_array().ok_or(CrashReportRefusal::Malformed)?;
        let (kept, total) = frame_list(frames, images.len(), &mut referenced)?;
        out.insert(
            "lastExceptionBacktrace".to_owned(),
            json!({ "frames_total": total, "frames": kept }),
        );
    }
    if !has_frames(&out) {
        return Err(CrashReportRefusal::NoUsefulData);
    }
    if referenced.len() > MAX_IMAGES {
        return Err(CrashReportRefusal::TooManyImages);
    }
    let listed: Vec<Value> = referenced
        .iter()
        .map(|index| image(*index, &images[*index]))
        .collect();
    out.insert("usedImages".to_owned(), Value::Array(listed));
    Ok(out)
}

/// Positions of the threads to keep: the faulting one and every thread
/// marked triggered first, then the others in order, up to the cap.
fn threads_to_keep(
    threads: &[Value],
    faulting: Option<usize>,
) -> Result<Vec<usize>, CrashReportRefusal> {
    // Every thread is checked, so a malformed one is refused, not skipped.
    let mut triggered = Vec::new();
    for (index, thread) in threads.iter().enumerate() {
        let thread = thread.as_object().ok_or(CrashReportRefusal::Malformed)?;
        match thread.get("triggered") {
            None | Some(Value::Bool(false)) => {}
            Some(Value::Bool(true)) => triggered.push(index),
            Some(_) => return Err(CrashReportRefusal::Malformed),
        }
    }
    let mut chosen: Vec<usize> = faulting.into_iter().collect();
    chosen.extend(
        triggered
            .into_iter()
            .filter(|index| Some(*index) != faulting),
    );
    chosen.truncate(MAX_THREADS);
    for index in 0..threads.len() {
        if chosen.len() >= MAX_THREADS {
            break;
        }
        if !chosen.contains(&index) {
            chosen.push(index);
        }
    }
    Ok(chosen)
}

fn thread(
    index: usize,
    thread: &Value,
    image_count: usize,
    referenced: &mut std::collections::BTreeSet<usize>,
) -> Result<Value, CrashReportRefusal> {
    let thread = thread.as_object().ok_or(CrashReportRefusal::Malformed)?;
    let frames = match thread.get("frames") {
        None => &[][..],
        Some(Value::Array(frames)) => frames.as_slice(),
        Some(_) => return Err(CrashReportRefusal::Malformed),
    };
    let (kept, total) = frame_list(frames, image_count, referenced)?;
    Ok(json!({
        "index": index,
        "triggered": thread.get("triggered").and_then(Value::as_bool).unwrap_or(false),
        "frames_total": total,
        "frames": kept,
    }))
}

/// The innermost frames up to the cap, as image index and offset, and how
/// many the stack had. A frame is read in full even beyond the cap so that
/// a malformed one is refused, not skipped.
fn frame_list(
    frames: &[Value],
    image_count: usize,
    referenced: &mut std::collections::BTreeSet<usize>,
) -> Result<(Vec<Value>, usize), CrashReportRefusal> {
    let mut kept = Vec::new();
    for frame in frames {
        let frame = frame.as_object().ok_or(CrashReportRefusal::Malformed)?;
        let index = frame
            .get("imageIndex")
            .and_then(Value::as_u64)
            .and_then(|index| usize::try_from(index).ok())
            .filter(|index| *index < image_count)
            .ok_or(CrashReportRefusal::Malformed)?;
        let offset = frame
            .get("imageOffset")
            .and_then(Value::as_u64)
            .filter(|offset| *offset <= MAX_IMAGE_OFFSET)
            .ok_or(CrashReportRefusal::Malformed)?;
        if kept.len() < MAX_FRAMES_PER_THREAD {
            referenced.insert(index);
            kept.push(json!({ "imageIndex": index, "imageOffset": offset }));
        }
    }
    Ok((kept, frames.len()))
}

fn has_frames(stacks: &Map<String, Value>) -> bool {
    let listed = |value: Option<&Value>| {
        value
            .and_then(|value| value.get("frames"))
            .and_then(Value::as_array)
            .is_some_and(|frames| !frames.is_empty())
    };
    stacks
        .get("threads")
        .and_then(Value::as_array)
        .is_some_and(|threads| threads.iter().any(|thread| listed(Some(thread))))
        || listed(stacks.get("lastExceptionBacktrace"))
}

fn image(index: usize, image: &Value) -> Value {
    let mut out = Map::new();
    out.insert("index".to_owned(), json!(index));
    if let Some(image) = image.as_object() {
        keep(&mut out, "uuid", image, is_uuid);
        keep(&mut out, "arch", image, |text| {
            ARCHITECTURES.contains(&text)
        });
        // The file name only; the path names the account that installed it.
        if let Some(name) = image
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| is_file_name(name))
        {
            out.insert("name".to_owned(), json!(name));
        }
    }
    Value::Object(out)
}

/// Copies `key` from `source` when it is a string `valid` accepts.
fn keep(
    out: &mut Map<String, Value>,
    key: &str,
    source: &Map<String, Value>,
    valid: impl Fn(&str) -> bool,
) {
    if let Some(text) = source
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| valid(text))
    {
        out.insert(key.to_owned(), json!(text));
    }
}

fn is_bug_type(text: &str) -> bool {
    (1..=4).contains(&text.len()) && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// Up to four dot-separated numbers: `7`, `0.24.1`, `26.1`.
fn is_version(text: &str) -> bool {
    text.split('.').count() <= 4
        && text
            .split('.')
            .all(|part| (1..=9).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit()))
}

/// An Apple build number: `25B78`, `25A5349a`.
fn is_build_number(text: &str) -> bool {
    let bytes = text.as_bytes();
    let lead = bytes
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    let rest = &bytes[lead..];
    let Some((letter, tail)) = rest.split_first() else {
        return false;
    };
    let digits = tail.iter().take_while(|byte| byte.is_ascii_digit()).count();
    let suffix = &tail[digits..];
    (1..=3).contains(&lead)
        && letter.is_ascii_uppercase()
        && (1..=5).contains(&digits)
        && (suffix.is_empty() || (suffix.len() == 1 && suffix[0].is_ascii_lowercase()))
}

/// `macOS 26.1` or `macOS 26.1 (25B78)`.
fn is_os_version(text: &str) -> bool {
    let Some(rest) = text.strip_prefix("macOS ") else {
        return false;
    };
    let (version, build) = match rest.split_once(' ') {
        None => (rest, None),
        Some((version, build)) => (version, Some(build)),
    };
    let numeric = !version.is_empty()
        && version.len() <= 16
        && version
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.');
    numeric
        && build.is_none_or(|build| {
            build
                .strip_prefix('(')
                .and_then(|build| build.strip_suffix(')'))
                .is_some_and(is_build_number)
        })
}

/// `2026-01-02 03:04:05.0000 +0100`: date, time with an optional fraction,
/// and a numeric zone, in exactly that shape.
fn is_timestamp(text: &str) -> bool {
    let bytes = text.as_bytes();
    let digits = |range: std::ops::Range<usize>| {
        bytes
            .get(range)
            .is_some_and(|part| part.iter().all(u8::is_ascii_digit))
    };
    let separator = |at: usize, expected: u8| bytes.get(at) == Some(&expected);
    if !(digits(0..4)
        && separator(4, b'-')
        && digits(5..7)
        && separator(7, b'-')
        && digits(8..10)
        && separator(10, b' ')
        && digits(11..13)
        && separator(13, b':')
        && digits(14..16)
        && separator(16, b':')
        && digits(17..19))
    {
        return false;
    }
    let mut at = 19;
    if separator(at, b'.') {
        let start = at + 1;
        at = start;
        while bytes.get(at).is_some_and(u8::is_ascii_digit) {
            at += 1;
        }
        if at == start || at - start > 9 {
            return false;
        }
    }
    separator(at, b' ')
        && matches!(bytes.get(at + 1), Some(b'+' | b'-'))
        && digits(at + 2..at + 6)
        && bytes.len() == at + 6
}

/// An upper-case identifier: `KERN_INVALID_ADDRESS`, `SIGNAL`.
fn is_identifier(text: &str) -> bool {
    (2..=48).contains(&text.len())
        && text
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_uppercase())
        && text
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
}

fn is_uuid(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(at, byte)| match at {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

/// A library or executable file name: no path, no space, bounded.
fn is_file_name(text: &str) -> bool {
    (1..=64).contains(&text.len())
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'+'))
}
