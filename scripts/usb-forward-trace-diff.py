#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
# Copyright (C) 2026 TUTTIFRUTTI AS

"""Compare a Deck's and a Pier's USB forwarding records.

Each argument is a log file, a folder of logs, or a support bundle (.zip).
The records are the `usb.forward.*` lines both sides write
(`arcen_telemetry::usb_forward`); they read the same in a text log, a JSON
Lines log and a bundle.

At Level 3 every URB frame is matched by attachment generation and wire
sequence number. A frame the sender logged and the receiver did not is
missing; one the receiver logged and the sender did not is extra; one both
logged with different contents is mismatched. At Level 2 and up the detach
summaries' counters are compared.

An attachment one side logged and the other did not is a difference. Pen
button edges carry no attachment, so they are compared as counts per button
and gate the result only when every attachment is compared (no `--gen`).
Lines that look like records but cannot be read are skipped and counted.
The result does not depend on the order of the input lines.

Exit status: 0 when everything matches, 1 when something differs (or
`--gen` names an attachment neither side logged), 2 when a side has no USB
forwarding records.

    scripts/usb-forward-trace-diff.py deck-bundle.zip pier-bundle.zip
    scripts/usb-forward-trace-diff.py --gen 1234 --json deck.log pier.jsonl
"""

from __future__ import annotations

import argparse
import json
import re
import sys
import zipfile
from collections import defaultdict
from dataclasses import dataclass, field
from pathlib import Path
from typing import Iterable, Iterator

RECORD = re.compile(
    r'(?P<event>usb\.forward\.[a-z0-9_]+|pen\.button)(?P<rest>(?: [a-z0-9_]+=(?:"[^"]*"|\S*))*)'
)
TOKEN = re.compile(r' ([a-z0-9_]+)=("[^"]*"|\S*)')
TEXT_SUFFIXES = (".log", ".jsonl", ".json", ".txt")
MAX_MEMBER_BYTES = 256 * 1024 * 1024

# Fields of a frame record that must be equal on both sides. Latency is
# measured on each side and differs by the network and the relay.
COMPARED = ("dir", "phase", "iface", "ep", "xfer", "setup", "status", "len", "data", "trunc")
# Summary counters that must be equal on both sides (`ForwardCounters`).
# The latencies, `max_in_flight` (each side's own window: the Pier's always
# contains the Deck's) and `trace_dropped` are per side.
COUNTERS = (
    "submits",
    "cancels",
    "completions",
    "reports_p2d",
    "reports_d2p",
    "bytes_p2d",
    "bytes_d2p",
    "drops_p2d",
    "drops_d2p",
    "unmatched",
    "errors",
    "stalls",
    "in_flight",
    "untracked",
)
PER_SIDE = ("max_in_flight", "max_lat_us", "max_in_hold_us", "trace_dropped")
SENDER = {"pier_to_deck": "pier", "deck_to_pier": "deck"}
MALFORMED = object()


@dataclass
class Record:
    event: str
    fields: dict[str, str]
    source: str


@dataclass
class Side:
    name: str
    records: list[Record] = field(default_factory=list)
    malformed: int = 0

    def of(self, event: str) -> list[Record]:
        return [record for record in self.records if record.event == event]


def _is_number(value: str | None) -> bool:
    return value is not None and value.isdigit()


def _valid(record: Record) -> bool:
    fields = record.fields
    if record.event == "usb.forward.urb":
        return _is_number(fields.get("gen")) and _is_number(fields.get("seq"))
    if record.event == "usb.forward.summary":
        return _is_number(fields.get("gen")) and all(
            _is_number(fields.get(name)) for name in COUNTERS + PER_SIDE if name in fields or name in COUNTERS
        )
    return True


def parse_line(line: str, source: str):
    """The USB forwarding record a log line carries, `None` when it carries
    none, or `MALFORMED` when it looks like one but cannot be read."""
    text = line
    stripped = line.strip()
    if stripped.startswith("{"):
        try:
            document = json.loads(stripped)
        except ValueError:
            document = None
        if isinstance(document, dict):
            message = document.get("message")
            if not isinstance(message, str):
                fields = document.get("fields")
                if fields is not None and not isinstance(fields, dict):
                    return MALFORMED if RECORD.search(stripped) else None
                message = fields.get("message") if isinstance(fields, dict) else None
            if isinstance(message, str):
                text = message
    match = RECORD.search(text)
    if not match:
        return None
    fields = {}
    for key, value in TOKEN.findall(match.group("rest")):
        fields[key] = value[1:-1] if value.startswith('"') else value
    record = Record(match.group("event"), fields, source)
    return record if _valid(record) else MALFORMED


def _lines_of(path: Path) -> Iterator[tuple[str, str]]:
    if path.is_dir():
        for child in sorted(path.rglob("*")):
            if child.is_file():
                yield from _lines_of(child)
        return
    if zipfile.is_zipfile(path):
        with zipfile.ZipFile(path) as archive:
            for member in archive.infolist():
                if member.is_dir() or member.file_size > MAX_MEMBER_BYTES:
                    continue
                name = member.filename
                if not name.lower().endswith(TEXT_SUFFIXES) and ".log" not in name.lower():
                    continue
                with archive.open(member) as handle:
                    for raw in handle:
                        yield raw.decode("utf-8", "replace"), f"{path.name}:{name}"
        return
    with path.open("r", encoding="utf-8", errors="replace") as handle:
        for line in handle:
            yield line, path.name


def load(name: str, paths: Iterable[Path]) -> Side:
    side = Side(name)
    for path in paths:
        for line, source in _lines_of(path):
            record = parse_line(line, source)
            if record is MALFORMED:
                side.malformed += 1
            elif record is not None:
                side.records.append(record)
    return side


def _generations_of(side: Side) -> set[str]:
    return {
        record.fields["gen"]
        for record in side.records
        if record.event in ("usb.forward.urb", "usb.forward.summary")
    }


def generations(deck: Side, pier: Side) -> list[str]:
    """Every attachment either side logged, in order."""
    return sorted(_generations_of(deck) | _generations_of(pier), key=int)


def _frames(side: Side, generation: str) -> dict[tuple[str, str], list[tuple]]:
    """Frame records of one attachment by (seq, phase), each as the sorted
    tuple of its compared fields: a URB answered twice has two."""
    frames: dict[tuple[str, str], list[tuple]] = defaultdict(list)
    for record in side.of("usb.forward.urb"):
        if record.fields["gen"] != generation:
            continue
        key = (record.fields["seq"], record.fields.get("phase", "?"))
        frames[key].append(tuple(record.fields.get(name) for name in COMPARED))
    for values in frames.values():
        values.sort(key=lambda value: tuple("" if item is None else item for item in value))
    return frames


def _summary(side: Side, generation: str) -> Record | None:
    """The detach summary of one attachment; of several, deterministically
    the one written last (longest-running, then most frames)."""
    found = [record for record in side.of("usb.forward.summary") if record.fields["gen"] == generation]
    if not found:
        return None

    def rank(record: Record) -> tuple:
        fields = record.fields
        return (
            int(fields.get("seconds", "0") or 0) if _is_number(fields.get("seconds")) else 0,
            int(fields["completions"]),
            int(fields["submits"]),
            sorted(fields.items()),
        )

    return max(found, key=rank)


def compare(deck: Side, pier: Side, generation: str) -> dict:
    """The comparison of one attachment."""
    deck_frames = _frames(deck, generation)
    pier_frames = _frames(pier, generation)
    matched, mismatched, missing, extra = 0, [], [], []
    for key in sorted(set(deck_frames) | set(pier_frames), key=lambda key: (int(key[0]), key[1])):
        at_deck = list(deck_frames.get(key, []))
        at_pier = list(pier_frames.get(key, []))
        for value in list(at_deck):
            if value in at_pier:
                at_deck.remove(value)
                at_pier.remove(value)
                matched += 1
        entry = {"seq": key[0], "phase": key[1]}
        for deck_value, pier_value in zip(at_deck, at_pier):
            differences = {
                name: {"deck": deck_value[index], "pier": pier_value[index]}
                for index, name in enumerate(COMPARED)
                if deck_value[index] != pier_value[index]
            }
            mismatched.append({**entry, "fields": differences})
        common = min(len(at_deck), len(at_pier))
        for logged_by, rest in (("deck", at_deck[common:]), ("pier", at_pier[common:])):
            for value in rest:
                direction = value[COMPARED.index("dir")] or "?"
                item = {**entry, "dir": direction, "logged_by": logged_by}
                # Sent and never received is missing; received and never sent is extra.
                (missing if SENDER.get(direction) == logged_by else extra).append(item)

    counters = {}
    deck_summary, pier_summary = _summary(deck, generation), _summary(pier, generation)
    if deck_summary and pier_summary:
        for name in COUNTERS:
            deck_value = deck_summary.fields[name]
            pier_value = pier_summary.fields[name]
            if deck_value != pier_value:
                counters[name] = {"deck": deck_value, "pier": pier_value}
    per_side = {
        side: {name: summary.fields.get(name) for name in PER_SIDE}
        for side, summary in (("deck", deck_summary), ("pier", pier_summary))
        if summary is not None
    }
    deck_seen = generation in _generations_of(deck)
    pier_seen = generation in _generations_of(pier)
    only_on = None if deck_seen == pier_seen else ("deck" if deck_seen else "pier")
    return {
        "generation": generation,
        "only_on": only_on,
        "frames": {
            "deck": sum(len(values) for values in deck_frames.values()),
            "pier": sum(len(values) for values in pier_frames.values()),
            "matched": matched,
            "mismatched": mismatched,
            "missing": missing,
            "extra": extra,
        },
        "summaries": {
            "deck": deck_summary is not None,
            "pier": pier_summary is not None,
            "differing_counters": counters,
            "per_side": per_side,
        },
    }


def pen_edges(side: Side) -> dict[str, int]:
    """Pen button edges as counts per `button:pressed`."""
    counts: dict[str, int] = defaultdict(int)
    for record in side.of("pen.button"):
        counts[f"{record.fields.get('button', '?')}:{record.fields.get('pressed', '?')}"] += 1
    return dict(sorted(counts.items()))


def report_ok(report: dict) -> bool:
    frames = report["frames"]
    summaries = report["summaries"]
    return (
        report["only_on"] is None
        and not frames["mismatched"]
        and not frames["missing"]
        and not frames["extra"]
        and not summaries["differing_counters"]
        and summaries["deck"] == summaries["pier"]
    )


def render(result: dict) -> str:
    out = []
    for report in result["attachments"]:
        frames = report["frames"]
        verdict = "MATCH" if report_ok(report) else "DIFFER"
        out.append(f"attachment gen={report['generation']}: {verdict}")
        if report["only_on"]:
            out.append(f"  logged by the {report['only_on']} only")
        out.append(
            f"  frames: deck {frames['deck']}, pier {frames['pier']}, matched {frames['matched']}, "
            f"mismatched {len(frames['mismatched'])}, missing {len(frames['missing'])}, "
            f"extra {len(frames['extra'])}"
        )
        for label in ("missing", "extra"):
            for entry in frames[label][:20]:
                out.append(
                    f"    {label}: seq={entry['seq']} phase={entry['phase']} dir={entry['dir']} "
                    f"(logged by the {entry['logged_by']} only)"
                )
        for entry in frames["mismatched"][:20]:
            details = ", ".join(
                f"{name} deck={values['deck']} pier={values['pier']}" for name, values in entry["fields"].items()
            )
            out.append(f"    mismatched: seq={entry['seq']} phase={entry['phase']}: {details}")
        summaries = report["summaries"]
        if summaries["deck"] and summaries["pier"]:
            if summaries["differing_counters"]:
                for name, values in summaries["differing_counters"].items():
                    out.append(f"  counter {name}: deck {values['deck']}, pier {values['pier']}")
            else:
                out.append("  counters: equal on both sides")
        else:
            missing = [side for side in ("deck", "pier") if not summaries[side]]
            out.append(f"  counters: no detach summary from the {' and the '.join(missing)}")
        for side, values in summaries["per_side"].items():
            dropped = values.get("trace_dropped")
            if _is_number(dropped) and int(dropped) > 0:
                out.append(
                    f"  note: the {side}'s log dropped {dropped} Level 3 records; a missing frame on "
                    "that side may be a log drop, not a lost frame"
                )
    pens = result["pen_edges"]
    if pens["deck"] or pens["pier"]:
        same = pens["deck"] == pens["pier"]
        scope = "" if pens["gates"] else " (not tied to an attachment; informational)"
        out.append(
            f"pen button edges: deck {sum(pens['deck'].values())}, pier {sum(pens['pier'].values())}, "
            f"{'same counts' if same else 'counts differ'}{scope}"
        )
    for side, count in result["malformed"].items():
        if count:
            out.append(f"skipped {count} malformed record line(s) in the {side}'s input")
    return "\n".join(out)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("deck", type=Path, help="the Deck's log, log folder or support bundle")
    parser.add_argument("pier", type=Path, help="the Pier's log, log folder or support bundle")
    parser.add_argument("--gen", help="compare only this attachment generation")
    parser.add_argument("--json", action="store_true", help="print the comparison as JSON")
    args = parser.parse_args(argv)

    deck, pier = load("deck", [args.deck]), load("pier", [args.pier])
    for side in (deck, pier):
        if not side.records:
            print(f"no USB forwarding records in the {side.name}'s input", file=sys.stderr)
            return 2
    known = generations(deck, pier)
    if args.gen is not None:
        if args.gen not in known:
            print(f"neither side logged an attachment with gen={args.gen}", file=sys.stderr)
            return 1
        selected = [args.gen]
    else:
        selected = known
    if not selected:
        print("neither side logged a frame or a detach summary", file=sys.stderr)
        return 1
    reports = [compare(deck, pier, generation) for generation in selected]
    pens = {"deck": pen_edges(deck), "pier": pen_edges(pier), "gates": args.gen is None}
    ok = all(report_ok(report) for report in reports) and (
        not pens["gates"] or pens["deck"] == pens["pier"]
    )
    result = {
        "ok": ok,
        "attachments": reports,
        "pen_edges": pens,
        "malformed": {"deck": deck.malformed, "pier": pier.malformed},
    }
    print(json.dumps(result, indent=2) if args.json else render(result))
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
