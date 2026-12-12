# Colour probe matrix: running it end to end

> Measuring feel and latency with the real Deck window instead? See
> [`realscreen.md`](realscreen.md).
>
> Rendering the user manual's Deck screenshots? See
> [`deck-manual-screenshots.md`](deck-manual-screenshots.md).

How to run the colour probe matrix: the measurement behind Arcen's grading
and VFX colour work (4:4:4 chroma, 10-bit depth, full-range colour,
negotiated end to end). Read
[`../architecture/color-fidelity.md`](../architecture/color-fidelity.md)
first for the design and the rationale — this document only covers how to
run the matrix and record findings, and does not repeat the design doc. Host
config keys (`video.bit_depth`, `video.color_range`, `video.color_matrix`,
`video.variant`, `video.color_policy`) are listed in the
[configuration reference](../operations/config-reference.md), and the policy
is explained in
[`../operations/pier-administration.md`](../operations/pier-administration.md)
under "Colour fidelity policy" — link there rather than duplicating. To
check a live session from the Deck instead, use the
[colour check](../operations/colour-check.md).

## Why the matrix exists

Arcen resolves uncertainty in this work by measurement, not by design. Several questions have no authoritative answer in
any vendor document:

- Does macOS VideoToolbox decode HEVC Rext at 10 bits, and in hardware, or
  only in software (or not at all)?
- Does the full-range VUI flag actually survive host encode → wire → Apple
  decode, or does a decoder quietly assume limited range?
- Does VideoToolbox decode H.264 High 4:4:4 Predictive at all? Apple
  publishes nothing on this.
- Can a GBR identity-matrix stream survive `CoreVideo`, which has no
  identity/GBR matrix constant to describe it with?

Arcen ships HEVC 4:4:4 **8-bit**, which proves Rext decode works at 8 bits
and narrows the real unknown to depth, range and matrix, not Rext as a whole.

Each question is a row in `PROBE_MATRIX`
(`shared/media/src/video/variant.rs`, one comment per row saying what it
answers), run on real hardware. A row that **fails** is a
recorded finding. A row left **untested** is an assumption, which is exactly
what this matrix exists to eliminate.

## The tools

- `arcen-capenc probe-matrix` walks every row, initialises the real encoder,
  writes a host JSON report, and can write one deterministic Annex-B
  round-trip source per encodable row.
- `arcen-deck probe-matrix` reads those sources, creates real VideoToolbox
  sessions (including one that requires hardware), records the delivered
  `CVPixelBuffer` format and extensions, and computes the end-to-end pattern
  error.
- `variant=<id>` reaches the real Windows and Linux encoder constructors.
  The shared `VideoConfig` carries `bit_depth`, `color_range`, `color_matrix`,
  `color_policy` and `variant`, and the Windows service passes the same
  fields to its session agent.

What the matrix cannot yet cover:

- 4:2:2: the vendored NVENC bindings and the BGRA conversion have no
  NV16/P210 path, whatever the GPU.
- AV1: neither the host dispatcher nor the Deck's parameter-set harness
  handles the AV1 rows, although `arcen-media` has a standalone `rav1e`
  wrapper.
- Merging the host and Deck reports is a manual step. Keep result files
  outside the repository unless they are sanitised for publication.

## Smoke tools

### Credentials

Automated Deck smokes accept `--credentials-stdin`. Standard input must contain
exactly two non-empty UTF-8 lines: username, then password. The flag cannot be
combined with `--username`, `--password`, or `--password-file`. This keeps both
values out of process arguments and evidence transcripts:

```sh
printf '%s\n%s\n' "$ARCEN_TEST_USERNAME" "$ARCEN_TEST_PASSWORD" |
  arcen-deck media-smoke HOST 18444 --credentials-stdin --pin-sha256 FINGERPRINT
```

Do not replace the explicit trust option with
`--insecure-skip-verify` outside an isolated test network.

`media-smoke --video-only` skips only the completion requirement for an audio
packet. Use it when validating video on a deliberately silent source; it does
not disable host audio and must not be used as evidence that audio passed.

Without `--video-only` the smoke completes only after one audio packet. A
Pier may send no audio while nothing plays — a Windows Pier sends none, because
WASAPI loopback delivers no packets for a silent endpoint — so against an idle
desktop the smoke runs to its timeout while video keeps arriving, and the
timeout report says so. To prove audio, play sound in the host session for the
whole run. The smoke prints only the first decoded frame; set
`ARCEN_MEDIA_SMOKE_STATS=PATH` to record every packet.

`input-smoke --text STRING` (repeatable) sends each string as committed text
(`text_commit`), the way the Deck sends its input method's commits, after
checking that the host advertises `text_commit`. It prints the host's
`text_commit_unicode` truth, the `host_keymap` it reports (layouts, active
layout, number of positions), and every `text_commit_result` with the refused
characters as code points (never the text itself). Pair it with an
application in the session that logs what it receives to prove delivery.
The Linux Pier's `ei_text` client has its own proof against libei's
`eis-demo-server` (libei ≥ 1.6, which prints each `utf8` it receives): start
the server with `--socketpath=PATH`, then run
`ARCEN_EIS_DEMO_SOCKET=PATH cargo test -p arcen-pier-linux --features
wayland-provider --lib -- --ignored libei_demo_server`.

### Pipelines and colour

`media-smoke` and `multi-monitor-smoke` take `--pipeline auto|speed|grading|hdr`
and ask for that preset exactly as the Deck app does; a multi-monitor run
with Grading or HDR asks for 4:4:4 on every display. Each run prints what it
asked for and what the Pier serves, with the Pier's reason for any
difference:

```text
pipeline requested=hdr served=grading degraded=true reason=hdr_display_unsupported detail="…"
```

A degraded pipeline is reported, not failed. Add `--require-served-pipeline`
to fail any run the Pier does not serve as requested, for example an HDR
qualification. It refuses an explicit video axis (`--codec`, `--max-fps`,
`--transfer` and the like), which turns the request into custom axes with no
pipeline. Every run fails when the Pier's hello states a served Grading
or HDR pipeline without that preset's colour (depth, chroma, range, matrix,
primaries, transfer), when Auto or Speed states an HDR transfer, or when a
decoded frame's depth, range or matrix differs from the hello. Without
`--pipeline` the smoke asks for its own fixed axes and reports
`requested=custom`.

### Multi-monitor smoke

`multi-monitor-smoke` asks for the Deck's displays, or the layout in
`--monitor-fixture PATH` (for example
[`two-display-fixture.json`](../../clients/macos/tests/data/two-display-fixture.json)),
with Match My Layout and passes only when
every requested display is served, every served display decodes video, and
pen or pointer input reaches each of the first two regions. A Pier that keeps
its own layout, or has fewer monitors, fails the run by default and the
error names the omitted displays. `--accept-host-layout` (or
`ARCEN_MULTI_MONITOR_SMOKE_HOST_LAYOUT=1`) accepts the Pier's layout: the
omitted displays are printed with the Pier's reason (`host_layout_kept`,
`host_max_monitors=N` or `unstated`), and every display it does serve must
still decode. A served display the Deck did not ask for always fails.

```sh
printf '%s\n%s\n' "$ARCEN_TEST_USERNAME" "$ARCEN_TEST_PASSWORD" |
  ARCEN_MEDIA_SMOKE_SECONDS=15 ARCEN_AUDIO_SINK=discard \
  arcen-deck multi-monitor-smoke HOST 18444 --credentials-stdin \
    --pin-sha256 FINGERPRINT --monitor-fixture two-display-fixture.json \
    --pipeline hdr --require-served-pipeline
```

Synthetic layouts need no screens on the Deck. Each fixture below is in
[`clients/macos/tests/data/`](../../clients/macos/tests/data/); run it with
the installed Deck, without `--accept-host-layout`, against a Pier that
offers at least that many monitors:

| Fixture | Layout |
| --- | --- |
| `fixture-16x9-9x16.json` | 2560×1440 primary, 1692×3008 portrait to its right |
| `fixture-9x16-16x9-16x9.json` | Portrait left, 16:9 primary at 120 Hz, 16:9 right (#968) |
| `fixture-16x9-9x16-16x9.json` | Portrait in the middle |
| `fixture-9x16-primary.json` | Portrait primary between two 16:9 screens |
| `fixture-4-mixed.json` | Four screens: two 16:9, two 9:16 |
| `fixture-4-landscape.json` | Four 1920×1080 screens in a row |
| `fixture-mixed-scale.json` | Retina 2× 16:9 primary, 1× 9:16 secondary |
| `fixture-rotated.json` | Native portrait primary, a 16:9 panel at `rotation_degrees: 90` |

```sh
DECK="/Applications/Arcen Deck.app/Contents/MacOS/arcen-deck"
FIXTURES=clients/macos/tests/data
for fixture in fixture-16x9-9x16 fixture-9x16-16x9-16x9 fixture-4-mixed; do
  printf '%s\n%s\n' "$ARCEN_TEST_USERNAME" "$ARCEN_TEST_PASSWORD" |
    ARCEN_MEDIA_SMOKE_SECONDS=15 ARCEN_AUDIO_SINK=discard \
    "$DECK" multi-monitor-smoke 203.0.113.10 18444 --credentials-stdin \
      --pin-sha256 FINGERPRINT --monitor-fixture "$FIXTURES/$fixture.json"
done
```

A pass means every screen was served at its exact size and orientation,
decoded, and took input. On a Windows Pier, check the session agent's log
for each screen's pairing (`NVIDIA headless monitor paired with the output
provisioned for it` on NVIDIA headless hosts) and that it does not say
`Windows set the session displays differently from the plan`.

`media-smoke` can drive the clipboard:

- `ARCEN_MEDIA_SMOKE_CLIPBOARD_SEND=a.txt,b.png` offers each file as the
  Deck's clipboard once video decodes, one every
  `ARCEN_MEDIA_SMOKE_CLIPBOARD_EVERY` seconds (default 3). A `.png` file is
  sent as an image; any other file as UTF-8 text.
- Each host item that arrives is printed as
  `clipboard-received sequence=… kind=… bytes=… matches=<file>|none`.
  `matches` names the `ARCEN_MEDIA_SMOKE_CLIPBOARD_EXPECT` file it equals.
  Content is never printed.

## Prerequisites

**Host** (produces the encoded stream):

- Windows or Linux with an NVIDIA GPU. HEVC 4:4:4 10-bit (the target format,
  `hevc-444-10-full-bt709`) is expected to encode from Turing onward.
  `hevc-422-10-full-bt709` needs a Blackwell (RTX 50-series) GPU; expect
  `NvEncInitializeEncoder` to fail below that (see [What to expect](#what-to-expect)).
- Build the capture/encode engine with the features that match the codec
  paths you intend to exercise. The real feature names, read from
  `hosts/capenc/Cargo.toml`:
  - `nvenc` — native NVENC (Windows and Linux). Required for every non-AV1
    row.
  - `mf` — standalone Windows Media Foundation comparison path; not compiled
    into the shipped Pier.
  - `software-h264` — shipped portable OpenH264 path (enables
    `arcen-media/software-h264-source` in the shared crate).
  - There is **no** `software-av1`/`software-av1-source` feature on
    `arcen-capenc`. `arcen-media`'s own `software-av1-source` feature (which
    gates the real `rav1e` wrapper) exists but is not exposed through
    capenc, so it cannot be built into a host binary (see [The tools](#the-tools)).
  - Build the engine directly:
    `cargo build --release -p arcen-capenc --features nvenc,mf` (Windows) or
    `cargo build --release -p arcen-capenc --features nvenc,software-h264`
    (Linux).
  - The Piers (`arcen-pier-windows`, `arcen-pier-linux`) bake `nvenc`
    (+`mf`/`software-h264`) into their own `arcen-capenc` dependency
    unconditionally — no separate feature flag to pass.

**Client** (decodes and reports):

- A Mac with VideoToolbox: `Arcen Deck` for Apple silicon or `Arcen Deck
  Intel` (Intel Macs decode some rows in software and never offer AV1).
  Which macOS versions/chips actually hardware-decode which rows is
  precisely what this matrix measures — do not assume, run it.
- Build with the default-off `dev-tools` feature (`clients/macos/Cargo.toml`)
  to get the `probe-matrix` subcommand and the settings variant picker's
  underlying support:
  `cargo build --release -p arcen-deck-macos --features dev-tools`
  (`rust-version = "1.89"` in that crate's `Cargo.toml`; build on macOS with
  Xcode command line tools for the `objc2`/`videotoolbox`/`core-graphics`
  bindings).

## Running the matrix end to end

1. **Build the host engine** on the NVENC machine, as above.
2. **Run the host matrix**, producing both the JSON report and deterministic
   round-trip files:
   ```
   arcen-capenc probe-matrix --output host-findings.json \
     --roundtrip-pattern grey_ramp --roundtrip-output-dir parameter-sets/
   ```
3. **Copy the captured files to the Mac** into one directory, for example
   `parameter-sets/`, one file per variant id (`hevc-444-10-full-bt709.hevc`,
   `h264-444-8-full-bt709.h264`, ...).
4. **Run the Deck side** against that directory:
   ```
   arcen-deck probe-matrix --parameter-sets parameter-sets/ --output deck-findings.json
   ```
   (macOS, `dev-tools` build; see [Driving a single row](#driving-a-single-row-interactively)
   for what this does and does not cover.)
5. **Merge the two halves by hand** into a copy of the template
   [`color-matrix-results.json`](color-matrix-results.json):
   - Copy `deck-findings.json`'s `environments[0]` block into the copy's
     `environments` array, one block per machine that runs the matrix.
     Fill in that entry's `host` object
     (`os`, `gpu`, `driver_version`, `nvenc_generation`) by hand — the Deck
     always emits `host: null` there, because it cannot observe the host
     machine.
   - For each row, copy the Deck's `decode`/`hardware_decode`/
     `delivered_pixel_format`/`color_extensions_attached`/`notes` fields
     into the matching row.
   - Copy `encoder_init`/`encoder_error` and measured burst rates from
     `host-findings.json`.
   - Add free-text visual observations; numeric round-trip fields are produced
     automatically when the host metadata and Deck reference pattern agree.
6. **Keep the results with the code that produced them.** Publish a results
   file only once it is sanitised: no host names, addresses or serials.

## Driving a single row interactively

Two independent surfaces exist. Neither requires the Pier.

### Host: `arcen-capenc variant=<id>`

The engine's full argv contract, from `hosts/capenc/src/lib.rs`:

```
arcen-capenc <output_index> <codec> [fps] [yuv444] [framed-v1] [selftest [WxH]]
```

`<codec>` is exactly `h264` or `h265` (not `hevc`) — it selects which NVENC
GUID gets initialised and must match the row's codec component. `variant=`
and `cursor=<local|host>` may appear anywhere in the argument list; they are
matched by prefix, not by position. `output_index` selects which display
output to capture (`0` = first/primary).

To attempt one row against a synthetic test pattern (no live desktop needed,
useful for a quick pass since it does not depend on what is currently on
screen) and capture it to a file the Deck can read:

```
arcen-capenc 0 h265 30 yuv444 variant=hevc-444-10-full-bt709 selftest 1920x1080 > hevc-444-10-full-bt709.hevc
```

Let it run for a couple of seconds (it loops forever, like the live path,
until interrupted) then stop it (Ctrl+C) once you have several access
units. **Do not add `framed-v1`** to a capture you intend to feed to
`arcen-deck probe-matrix` — that switches stdout to length-prefixed records
for the Pier's internal pipe, not the raw Annex-B the Deck's parser expects.
For an H.264 row, drop `yuv444` when the row's chroma is not 4:4:4 and set
`<codec>` to `h264`, for example:

```
arcen-capenc 0 h264 30 variant=h264-444-8-full-bt709 selftest 1920x1080 > h264-444-8-full-bt709.h264
```

To attempt the row against the real desktop instead of `selftest`, drop the
`selftest 1920x1080` tokens; `output_index` then selects a real attached
output and capture requires an actual desktop session.

`variant=` overrides the legacy codec and chroma tokens and reaches the real
Windows and Linux encoder constructors. Watch stderr: encoder
construction failure logs a line containing `NVENC init failed: <reason>`
and the process exits with status `4` when `nvenc` is the effective encoder
choice; that exit code and log line together are `encoder_init: failed` plus
`encoder_error` for the results file.

Add `encoder=nvenc` to force NVENC specifically (rejecting a software
fallback) when you want a clean pass/fail signal for one row rather than a
silent fallback to another backend.

### Deck: the settings variant picker

Deck → Settings → Color Fidelity → **"Variant (testing)"** combo box lists
every `PROBE_MATRIX` row (`clients/macos/src/ui/app.rs`) and pins the exact
variant the Deck requests when it next connects, bypassing the preset and
Advanced overrides. This is the live, negotiated path (as opposed to
`probe-matrix`'s offline decode of a pre-captured file). The active host plan
still starts before the initial `quality_settings` exchange, so the client
request alone does not recreate a mismatched encoder: configure the host
`video.variant`/colour policy to the row being tested, restart the service,
and verify the PID changed before trusting a live result.

## Measuring colour accuracy end to end

The probe halves can additionally carry a known test pattern through a **real**
encode and decode, so the recorded error is the one a colourist would actually
see rather than a theoretical figure.

Host — encode the pattern per row and write the bitstreams out:

```
capenc probe-matrix --roundtrip-pattern grey_ramp \
                    --roundtrip-output-dir roundtrip/
```

That writes one bitstream per variant id into `roundtrip/`, plus a shared
`roundtrip-meta.json` recording the pattern and geometry. Copy the directory to
the Mac alongside the parameter sets.

Deck — decode and compare against the locally regenerated reference:

```
arcen-deck probe-matrix --parameter-sets parameter-sets/ \
                        --reference-pattern grey_ramp \
                        --output deck-findings.json
```

The pattern is **generated from a pure function** in `arcen-media`, so the Deck
reproduces the reference pixels exactly without the host transferring an image.
If the `--reference-pattern` flag disagrees with `roundtrip-meta.json`, the
measurement is disabled with an explicit note rather than reporting a
meaningless number.

Valid pattern tokens: `grey_ramp`, `shadow_highlight_wedge`,
`saturated_primaries`, `chroma_detail`, `full_gamut_noise`. Each targets a
different failure mode — see `TestPattern::exposes()` in
`shared/media/src/test_pattern.rs`. Run more than one: `chroma_detail` is the
only one that meaningfully exercises subsampling, and
`shadow_highlight_wedge` is the only one that exposes range clipping.

### Read the two error figures correctly

`roundtrip_max_error` and `roundtrip_mean_error` in a results file are
**end-to-end**: they include codec quantisation loss. They are *not* the same
as the pure colour-conversion error asserted in `arcen-media`'s unit tests,
which is exactly **0** for 10-bit full range and never 0 for 8-bit limited
range.

So a non-zero end-to-end error at 10-bit full range does **not** contradict the
"numerically lossless" claim — it means the codec quantised, which any lossy
encode does. What would contradict the claim is the *pure* figure regressing,
and that is guarded by CI rather than by a hardware run.

The mean is reported alongside the max because a mean hides a single wrong
pixel on a matte edge, which is precisely the defect that matters here.

## Filling in a results file

Every row starts `untested`. Use the file's own `field_reference` block as
the source of truth for the value vocabulary; the summary below just orients
you:

| Field | Meaning |
| --- | --- |
| `encoder_init` | `ok \| failed \| unsupported \| untested`. Whether a real `NvEncInitializeEncoder` (or equivalent) attempt succeeded for this exact combination. |
| `encoder_error` | The exact error string when `encoder_init` is `failed`, else `null`. |
| `decode` | `ok \| failed \| unsupported \| untested`. Whether a real `VTDecompressionSession` accepted and decoded the stream. |
| `hardware_decode` | `true \| false \| null`, from `kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder`. |
| `delivered_pixel_format` | The `CVPixelBuffer` FourCC actually delivered, e.g. `xf44`. |
| `color_extensions_attached` | What `CMFormatDescriptionGetExtensions()` reported, so inferred-vs-set colour can be compared. |
| `roundtrip_max_error` | Per-channel max error of the injected deterministic test pattern, 0-255 scale; 0 means exact. Deck computes it automatically when `--reference-pattern` agrees with `roundtrip-meta.json` and the decoded geometry. |
| `sustained_fps` / `bitrate_mbps` | Measured, not requested. When `arcen-deck probe-matrix` reports these, they measure feeding a static file's access units back-to-back as fast as possible, not real-time playback — the tool's own `notes` says so on every row where it reports a rate. |
| `notes` | Free text. |

Two rules matter more than the mechanics:

- **A row that FAILS is a finding to record, not an error to hide.** Leave
  it in the file with `encoder_init`/`decode` set to `failed` and the exact
  error text. Deleting or skipping a failing row throws away the answer to
  the question that row existed to ask.
- **A row left `untested` is an assumption.** That is exactly what this
  matrix exists to eliminate, so an `untested` row after a matrix run is
  itself worth a note explaining why (no hardware for it, or blocked on a
  feature).

Free-text observations — banding, crushed blacks, a colour cast, chroma
fringing on text — are as valuable as the numeric fields. A colourist's eye
catches a one-code drift a numeric round-trip check might miss if the
comparison methodology is not exact.

## What to expect

So a real failure is distinguishable from an already-known one:

- `hevc-422-10-full-bt709` needs a Blackwell (RTX 50-series) GPU. Expect
  `encoder_init: failed` on Turing/Ampere/Ada — that is the row doing its
  job, not a bug.
- The AV1 rows need `rav1e` in a host binary, which no host has yet (see
  [The tools](#the-tools)): expect `untested`. Even then, do not expect interactive performance from them: `rav1e` measures
  **~3.1 fps at 1080p and ~0.67 fps at 4K** (4:4:4 10-bit, fastest preset,
  low latency, 6 threads — see `color-fidelity.md`'s "The software tier is
  not interactive"). These two rows are correctness checks, never
  performance ones.
- `h264-444-8-full-bt709` is **expected** to fail on the client — Apple
  documents nothing about whether VideoToolbox decodes H.264 High 4:4:4
  Predictive at all. A `decode: failed` result here is the finding the row
  exists to produce, not a bug to chase.
- `hevc-444-12-*` is deliberately **not a row** in `PROBE_MATRIX`. It is
  rejected as incoherent (`VideoVariant::from_id` returns
  `VariantIdError::Incoherent`) because no encoder Arcen has can produce
  12-bit HEVC — NVENC's `NV_ENC_BIT_DEPTH` defines only 8 and 10 at any
  chroma subsampling. Do not add it back expecting it to work; 12-bit exists
  only through the AV1/`rav1e` software tier.
- `hevc-444-10-full-identity` (the GBR/identity row): the more likely
  outcome is that it decodes but with **wrong colour**, since `CoreVideo`
  has no identity matrix constant to describe it with truthfully. Wrong
  colour here is itself the finding — record exactly what colour it
  produced instead of only pass/fail.

## Known constraints that will otherwise look like bugs

- **NVENC has no 12-bit mode at any chroma subsampling.** This is a hardware
  ceiling (`NV_ENC_BIT_DEPTH` defines only 8 and 10), not a missing code
  path — 12-bit is AV1/`rav1e`-only, everywhere in the product.
- **NVENC does not expose AV1 4:4:4.** It advertises only
  `NV_ENC_AV1_PROFILE_MAIN_GUID`, which is 4:2:0. AV1 4:4:4 is software-only
  for the same hardware-ceiling reason.
- **`CoreVideo` has no identity/GBR matrix constant.** There is no Apple API
  call that can correctly describe an identity-matrix stream; the identity
  row exists specifically to measure what happens anyway, not because a
  correct path is expected to exist.

## Windowed multi-monitor test mode

A Deck with one screen, Mac or Windows PC, can exercise the real multi-monitor
wire/session path against a real Pier. Build the Deck with `dev-tools`
(`cargo build --release -p arcen-deck-macos --features dev-tools`, or
`-p arcen-deck-windows --features dev-tools` on Windows) and set:

```sh
ARCEN_DECK_WINDOWED_MONITORS=2   # 2, 3 or 4 monitors of one size, two per row
ARCEN_DECK_WINDOWED_MONITOR_SIZE=1920x1080   # optional WxH, default 1920x1080
ARCEN_DECK_WINDOWED_MONITORS=field   # 2560x1600 primary at 0,0 + 1920x1200 at -1920,400
ARCEN_DECK_WINDOWED_MONITORS='2560x1600@0,0*;1200x1920@2560,0:r90'   # any layout
```

A layout list gives each monitor as `WxH@X,Y[:rDEG][:HZ][*]`, separated by
`;`: its size as seen on the desk, its place (negative offsets allowed), an
optional clockwise rotation (90, 180, 270; a quarter-turned monitor is given in
its portrait size), an optional refresh in Hz, and `*` on the primary (the first
monitor without one; the primary is requested first). The synthesis is shared by both Decks
(`arcen_deck_core::multi_window::simulated_layout`, `dev-tools`); the windows
are arranged on the one display as the layout is on the desk.

`ARCEN_DECK_TIMELINE=off` turns the multi-monitor timeline's holding off for an
A/B skew measurement ([ADR 0026](../adr/0026-one-timeline-for-every-monitor.md));
the Deck log's `multi-monitor timeline` lines report the skew either way.

The Deck sends a synthetic requested local layout with those monitors to the
Pier, so host virtual-display provisioning, per-monitor streams/decoders, region
input routing, resize/focus, and teardown all use the normal live-session path.
Only presentation differs: each negotiated monitor opens as a decorated,
resizable, non-fullscreen window tiled on one local display (on Windows, on the
primary display). Production builds do not compile this mode; the macOS and
Windows release packaging both refuse a Deck binary carrying the `dev-tools`
marker, and an unset or invalid env var leaves normal
`MultiWindowPlan` invariants unchanged (including rejecting two production
fullscreen windows on the same local display).

To build a Developer ID-signed local test bundle without writing to `dist/`:

```sh
ARCEN_DECK_OUTPUT_DIR=build/deck-windowed \
ARCEN_DECK_FEATURES=dev-tools \
ARCEN_CODESIGN_IDENTITY="Developer ID Application: Example Team (TEAMID)" \
ARCEN_PROVISIONING_PROFILE=/path/to/profile.provisionprofile \
  packaging/macos/build-deck-app.sh --developer-id-sign
```
