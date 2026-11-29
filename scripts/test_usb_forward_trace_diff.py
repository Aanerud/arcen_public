# SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
# Copyright (C) 2026 TUTTIFRUTTI AS

"""Tests for scripts/usb-forward-trace-diff.py."""

import importlib.util
import io
import json
import sys
import tempfile
import unittest
import zipfile
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "usb-forward-trace-diff.py"
SPEC = importlib.util.spec_from_file_location("usb_forward_trace_diff", SCRIPT)
diff = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = diff
SPEC.loader.exec_module(diff)


def urb(side, seq, phase, data="-", status="-", length=8, lat="-", gen=7):
    direction = "deck_to_pier" if phase == "complete" else "pier_to_deck"
    return (
        f"usb.forward.urb side={side} route={'vhci' if side == 'pier' else 'iousbhost'} gen={gen} "
        f"seq={seq} dir={direction} phase={phase} vid=056a pid=0374 iface=0 ep=0x81 "
        f"xfer=interrupt setup=- status={status} len={length} lat_us={lat} data={data} trunc=0"
    )


def summary(side, submits=2, completions=2, bytes_d2p=16, gen=7, max_in_flight=1, seconds=3):
    return (
        f"usb.forward.summary side={side} route=x gen={gen} vid=056a pid=0374 submits={submits} "
        f"cancels=0 completions={completions} reports_p2d=0 reports_d2p=2 bytes_p2d=0 "
        f"bytes_d2p={bytes_d2p} drops_p2d=0 drops_d2p=0 unmatched=0 errors=0 stalls=0 "
        f"in_flight=0 max_in_flight={max_in_flight} max_lat_us=0 max_in_hold_us=900 untracked=0 "
        f'trace_dropped=0 seconds={seconds} reason="the session ended"'
    )


def deck_text(lines):
    """The Deck's text log: one tracing line per record."""
    return "".join(f"2026-11-28T18:00:00.000Z DEBUG arcen::hid: {line}\n" for line in lines)


def pier_jsonl(lines):
    """The Pier's canonical JSON Lines log; a line that is already JSON is
    written as it is."""
    return "".join(
        (line if line.startswith("{") else json.dumps({"schema_version": 1, "target": "arcen::hid", "message": line}))
        + "\n"
        for line in lines
    )


def healthy(side):
    return [
        urb(side, 1, "submit"),
        urb(side, 1, "complete", data="01020304", status="success", lat="900"),
        urb(side, 2, "submit"),
        urb(side, 2, "complete", data="05060708", status="success"),
        "pen.button side=%s path=x button=right pressed=1 lost=0" % side,
        "pen.button side=%s path=x button=right pressed=0 lost=0" % side,
        summary(side),
    ]


class TraceDiffTests(unittest.TestCase):
    def run_diff(self, deck, pier, *flags):
        with tempfile.TemporaryDirectory() as folder:
            deck_path = Path(folder) / "arcen-client.log"
            pier_path = Path(folder) / "pier.jsonl"
            deck_path.write_text(deck_text(deck))
            pier_path.write_text(pier_jsonl(pier))
            out, err = io.StringIO(), io.StringIO()
            with redirect_stdout(out), redirect_stderr(err):
                status = diff.main([str(deck_path), str(pier_path), *flags])
            return status, out.getvalue(), err.getvalue()

    def test_identical_traffic_matches_frame_for_frame(self):
        status, out, _ = self.run_diff(healthy("deck"), healthy("pier"))
        self.assertEqual(status, 0, out)
        self.assertIn("gen=7: MATCH", out)
        self.assertIn("matched 4, mismatched 0, missing 0, extra 0", out)
        self.assertIn("counters: equal on both sides", out)
        self.assertIn("same counts", out)

    def test_a_frame_lost_on_the_way_is_missing_and_a_stray_one_is_extra(self):
        pier = healthy("pier")
        pier.remove(urb("pier", 2, "complete", data="05060708", status="success"))
        deck = healthy("deck") + [urb("deck", 9, "submit")]
        status, out, _ = self.run_diff(deck, pier, "--json")
        self.assertEqual(status, 1)
        frames = json.loads(out)["attachments"][0]["frames"]
        self.assertEqual(
            frames["missing"],
            [{"seq": "2", "phase": "complete", "dir": "deck_to_pier", "logged_by": "deck"}],
        )
        self.assertEqual(
            frames["extra"],
            [{"seq": "9", "phase": "submit", "dir": "pier_to_deck", "logged_by": "deck"}],
        )

    def test_different_contents_are_mismatched_and_latency_is_ignored(self):
        pier = healthy("pier")
        pier[1] = urb("pier", 1, "complete", data="ffff0304", status="success", lat="2500")
        status, out, _ = self.run_diff(healthy("deck"), pier, "--json")
        self.assertEqual(status, 1)
        mismatched = json.loads(out)["attachments"][0]["frames"]["mismatched"]
        self.assertEqual(
            mismatched,
            [{"seq": "1", "phase": "complete", "fields": {"data": {"deck": "01020304", "pier": "ffff0304"}}}],
        )

    def test_level_2_bundles_compare_the_counters(self):
        deck = [summary("deck")]
        pier = [summary("pier", completions=1, bytes_d2p=8)]
        status, out, _ = self.run_diff(deck, pier)
        self.assertEqual(status, 1)
        self.assertIn("counter completions: deck 2, pier 1", out)
        self.assertIn("counter bytes_d2p: deck 16, pier 8", out)
        self.assertNotIn("max_in_hold_us", out)

    def test_a_second_answer_to_one_urb_is_matched_by_occurrence(self):
        def raced(side):
            return [
                urb(side, 3, "submit"),
                urb(side, 3, "cancel"),
                urb(side, 3, "complete", data="aa", status="success", length=1),
                urb(side, 3, "complete", status="cancelled", length=0),
            ]

        status, out, _ = self.run_diff(raced("deck"), raced("pier"))
        self.assertIn("matched 4", out)
        self.assertIn("no detach summary from the deck and the pier", out)
        self.assertEqual(status, 0)

    def test_support_bundles_are_read_and_an_empty_side_is_refused(self):
        with tempfile.TemporaryDirectory() as folder:
            bundle = Path(folder) / "arcen-deck-support.zip"
            with zipfile.ZipFile(bundle, "w") as archive:
                archive.writestr("logs/arcen-client.log.2026-11-28", deck_text(healthy("deck")))
                archive.writestr("manifest.json", "{}")
            pier = Path(folder) / "pier.jsonl"
            pier.write_text(pier_jsonl(healthy("pier")))
            empty = Path(folder) / "empty.log"
            empty.write_text("nothing here\n")
            out = io.StringIO()
            with redirect_stdout(out):
                self.assertEqual(diff.main([str(bundle), str(pier)]), 0)
            with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
                self.assertEqual(diff.main([str(empty), str(pier)]), 2)

    def test_a_quoted_reason_is_one_field(self):
        record = diff.parse_line(
            'usb.forward.detached side=pier route=vhci gen=7 vid=056a pid=0374 reason="the Deck left"',
            "x",
        )
        self.assertEqual(record.fields["reason"], "the Deck left")
        self.assertEqual(record.fields["gen"], "7")

    def test_max_in_flight_is_per_side_and_not_compared(self):
        deck = healthy("deck")
        pier = healthy("pier")
        pier[-1] = summary("pier", max_in_flight=2)
        status, out, _ = self.run_diff(deck, pier, "--json")
        self.assertEqual(status, 0, out)
        per_side = json.loads(out)["attachments"][0]["summaries"]["per_side"]
        self.assertEqual((per_side["deck"]["max_in_flight"], per_side["pier"]["max_in_flight"]), ("1", "2"))

    def test_an_attachment_logged_on_one_side_only_differs(self):
        deck = healthy("deck") + [urb("deck", 1, "submit", gen=8), summary("deck", gen=8)]
        status, out, _ = self.run_diff(deck, healthy("pier"), "--json")
        self.assertEqual(status, 1)
        reports = {report["generation"]: report for report in json.loads(out)["attachments"]}
        self.assertIsNone(reports["7"]["only_on"])
        self.assertEqual(reports["8"]["only_on"], "deck")
        status, _, _ = self.run_diff(deck, healthy("pier"), "--gen", "8")
        self.assertEqual(status, 1)
        status, _, _ = self.run_diff(deck, healthy("pier"), "--gen", "7")
        self.assertEqual(status, 0)

    def test_a_generation_neither_side_logged_fails(self):
        status, _, err = self.run_diff(healthy("deck"), healthy("pier"), "--gen", "99")
        self.assertEqual(status, 1)
        self.assertIn("gen=99", err)

    def test_malformed_lines_are_skipped_and_counted(self):
        pier = healthy("pier") + [
            json.dumps({"fields": ["usb.forward.urb side=pier gen=7 seq=5 phase=submit"]}),
            summary("pier", gen=7).replace("completions=2", "completions=two"),
            urb("pier", "x", "submit"),
        ]
        status, out, _ = self.run_diff(healthy("deck"), pier, "--json")
        result = json.loads(out)
        self.assertEqual(status, 0, out)
        self.assertEqual(result["malformed"], {"deck": 0, "pier": 3})
        status, out, _ = self.run_diff(healthy("deck"), pier)
        self.assertIn("skipped 3 malformed record line(s) in the pier's input", out)

    def test_pen_edges_do_not_gate_a_single_attachment(self):
        deck = healthy("deck") + ["pen.button side=deck path=x button=middle pressed=1 lost=0"]
        status, out, _ = self.run_diff(deck, healthy("pier"))
        self.assertEqual(status, 1)
        self.assertIn("counts differ", out)
        status, out, _ = self.run_diff(deck, healthy("pier"), "--gen", "7")
        self.assertEqual(status, 0, out)
        self.assertIn("informational", out)

    def test_the_result_does_not_depend_on_the_order_of_the_input(self):
        def lines(side):
            return healthy(side) + [
                urb(side, 3, "submit"),
                urb(side, 3, "cancel"),
                urb(side, 3, "complete", data="aa", status="success", length=1),
                urb(side, 3, "complete", status="cancelled", length=0),
                summary(side, gen=7, seconds=1, completions=1),
            ]

        deck, pier = lines("deck"), lines("pier")
        pier[-3], pier[-2] = pier[-2], pier[-3]
        forward = self.run_diff(deck, pier, "--json")
        backward = self.run_diff(list(reversed(deck)), list(reversed(pier)), "--json")
        self.assertEqual(forward, backward)
        self.assertEqual(forward[0], 0, forward[1])
        self.assertIn('"matched": 8', forward[1])


if __name__ == "__main__":
    unittest.main()
