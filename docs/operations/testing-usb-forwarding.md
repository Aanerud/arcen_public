# Testing USB forwarding

How to prove, from the logs alone, that a device's traffic crossed between a
Deck and a Pier one for one: Native tablet today, and the HID devices it
grows to carry. You need both computers' logs from the same session and a
copy of the Arcen source (for `scripts/usb-forward-trace-diff.py`, Python 3.9
or newer).

The records and their levels are listed in
[Monitoring § 8](monitoring.md#8-usb-forwarding-records).

## Before you start: what Level 3 records

**Treat a Level 3 (Debug) log on either computer as a record of everything
typed and pressed.** On every Deck and Pier it writes every pen button press
and every report a forwarded device sends. The macOS Deck also writes every
key it sends, and the Windows Pier every key it types into the session; the
Windows Deck, the Linux Pier and the macOS Pier write no keys today.
Keyboards and mice are never forwarded. Use Level 3 only for the test, then
set both computers back. Level 2 (Info) writes no report contents: it proves
the counts match, not each report.

| Level | What it proves |
| --- | --- |
| 2 Info | The device was admitted and attached, how it ended, and the detach summary: the counts of every frame and byte each way, on each side |
| 3 Debug | Every frame, in hex, by attachment and sequence number, so a missing, extra or changed frame is named |

## 1. Raise the level on both computers

**Deck (macOS and Windows).** Open **Settings › Logs**, set **Log level** to
**Level 3 Debug** (or **Level 2 Info**). It applies at once.

**Pier.** Set `logging.level` to `3` (or `2`) in `pier.json`, then:

| Pier | `pier.json` | Apply |
| --- | --- | --- |
| Linux | `/etc/arcen/pier.json` | `sudo systemctl reload arcen-pier` |
| Windows | `C:\ProgramData\Arcen\pier.json` | `sc.exe control ArcenPier 201` (or `sc.exe control ArcenPier 200` for Level 3 without editing the file) |
| macOS | `/Library/Application Support/Arcen/pier.json` | Restart the service and the agent, with no Deck connected: `sudo launchctl kickstart -k system/pier.arcen.tech.service` and `launchctl kickstart -k gui/$(id -u)/pier.arcen.tech.agent` |

## 2. Run the test

1. Connect the device to the Deck and connect to the Pier with Native tablet.
2. Use the device as you normally would. Press every button and move every
   control a few times. Write down the time of anything that does not work.
3. Disconnect. The detach summary is written when the device detaches, so
   always end the session before you collect the logs.

## 3. Collect both logs

**Deck:** **Settings › Logs › Create support bundle…** The bundle,
`arcen-deck-support-<time>.zip`, holds the Deck's logs.

**Pier:**

| Pier | Collect |
| --- | --- |
| Linux | `sudo arcen-pier support-bundle` (in `/var/lib/arcen/support`) |
| Windows | `& "$env:ProgramFiles\Arcen\Pier\arcen-pier.exe" support-bundle`, elevated (in `%ProgramData%\Arcen\Support`). It includes the session agent's log, where Native tablet writes |
| macOS | Native tablet runs in the user's agent, whose log the Pier bundle does not hold. Signed in as the Deck's user: `ditto -c -k --keepParent ~/Library/Logs/Arcen/Pier pier-user-logs.zip` |

Then set both computers back to the level they had (Level 0 by default).

## 4. Compare them

```sh
scripts/usb-forward-trace-diff.py arcen-deck-support-<time>.zip <pier bundle or logs>
```

Each argument is a log file, a folder of logs or a bundle. The tool reports
each attachment (by its generation number) the two logs share:

- **matched**: frames both sides wrote with the same contents;
- **missing**: frames the sending side wrote and the receiving side did not;
- **extra**: frames the receiving side wrote and the sending side did not;
- **mismatched**: frames both wrote with different contents (the differing
  fields are named);
- **counters**: the detach summaries' counters, which must be equal
  (`max_in_flight`, the latencies and `trace_dropped` are each side's own
  and shown, not compared);
- **an attachment one side logged and the other did not**, which is a
  difference;
- **pen button edges**: whether both sides counted the same presses and
  releases of each button. They are not tied to an attachment, so with
  `--gen` they are shown but do not decide the result.

It exits 0 when everything matches and 1 when anything differs, or when
`--gen N` names an attachment neither log has. `--gen N` compares one
attachment; `--json` prints the comparison for a script. Lines that look like
records but cannot be read are skipped and counted.

A summary with `trace_dropped` above 0 means that side's log fell behind and
skipped some Level 3 records to keep the device running. A frame missing on
that side is then a log gap, not a lost frame; the counters are still exact.
Rerun with fewer controls moving at once, or compare at Level 2.

## What to send

Both bundles (or logs), the time of anything that went wrong, and the diff
tool's output.
