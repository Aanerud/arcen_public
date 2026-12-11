# Audio Input Architecture

Audio Input is an opt-in microphone-v1 subprotocol on the unchanged global
protocol v3. It applies only to direct macOS Deck connections to Linux,
Windows and macOS Piers; the macOS Pier offers it on single-display sessions
only.

Deck advertises microphone-v1 only after the user enables its launch-only local
toggle. Microphone consent is never restored from persisted settings, so every
process launch requires a fresh opt-in.
The Pier advertises only when operator policy is enabled and its host backend is
actually available. After authentication, both peers negotiate Opus or explicit
fixed-rate PCM fallback and a nonzero attachment generation. Opus carries an
Opus bitrate tier; PCM carries `bitrate: off` plus an additive exact
`pcm_bitrate_kbps: 768`, so the wire never labels PCM with an Opus ceiling.
Microphone bytes use the
dedicated sequenced `AudioUpstream` frame; the existing host-to-client `Audio`
frame is unchanged. Any absent capability, policy refusal, invalid generation,
malformed payload, or unnegotiated upstream frame is rejected.

`arcen-media` owns deterministic, I/O-free post-decode behavior: 48 kHz mono
signed 16-bit PCM, 20 ms/960-sample frames, a ten-frame fixed store, three-frame
target, wrapping sequence/timestamp checks, duplicate and late drop, and exact
silence underflow. Generation, ordering, and payload bounds are classified
before stateful decode; only a successful decode commits ordering. Opus state
and output storage are reused, and decoder scratch, jitter slots, and PCM
buffers are zeroed on failure, reset, and drop. Binary and serde
contracts remain in `arcen-protocol`; unsafe native device work remains in its
platform owner.

Each Pier drives that behaviour through one receiver,
`arcen_media::audio::microphone_ingress::MicIngress` (feature `audio-opus`).
The Pier binds a negotiated stream to the nonzero generation its native owner
authorized (`ActiveMic::from_binding`, which proves equality only), and the
receiver then parses, decodes and queues each wire frame, produces exactly one
20 ms frame per tick (exact silence when nothing is queued) and offers it once
to the Pier's sink, wiping its scratch afterwards. The sink answers with a
shared outcome (queued, or a full-queue drop that is counted and never
replayed) or a shared fault (timed out, unavailable, removed, binding lost,
unsafe cleanup) carrying the Pier's own native error. The driver-backed
macOS and Windows sinks report in one shared vocabulary,
`MicrophoneDeviceError`, which `MicIngress::tick_device` classifies. Only the first terminal
fault of an attachment is counted, whether it comes from a write or from
teardown. `begin_stop` closes the receiver to further frames and ticks, wipes
queued audio and asks the sink for its single clear with the pre-clear queue
depth. The receiver owns no clock, thread, device, token or credential:
publication into the operating system, its deadlines, and the proof that
teardown completed stay with each Pier, because each must prove a different
owner can hear the audio. Every Pier uses the receiver. The macOS Pier starts
it before opening its HAL sender, so a refused stream never admits a session
to the hub. The Linux Pier runs it in the per-user helper. Every Pier uses
its strict form (`ingest_strict`): an implausible ordering jump stops the
microphone without decoding the frame or rebasing the order.

A Pier that stops the microphone while the session goes on (an ordering
jump, a failed virtual microphone or helper, or an exhausted microphone
lane, `PierMicrophoneStop`) tears its sink down once and tells the Deck with
a disabled `microphone_stream_result`, which every Deck that has a
microphone honours by retiring its capture. `microphone_stream_stop` is the
Deck's message to the Pier: a Pier checks it against the generation it
negotiated (`MicrophoneStreamStopMsg::is_valid_for`), stops the microphone
for a valid one and ends the session for any other. A Deck also honours a
valid stop for the generation it is capturing or starting, which older
Linux Piers sent instead of the result. Video, input and the rest of the
session are untouched either way.

Before forwarding a frame to the helper, the Linux network service checks it
with the decode-free `MicrophonePreflight`, which keeps its own ordering
anchor; the helper checks every frame again.

Deck uses AVAudioEngine after the host enables the stream and macOS grants
permission. Capture startup is cancellable and does not block transport keepalives.
The capture callback validates channel layout and stride, normalizes to the fixed
format, stamps capture-clock sequence/timestamp before queueing, and uses a
bounded two-frame drop-oldest queue so capture loss remains visible as a
sequence gap. A session-lifetime cancellation latch is checked before startup,
result installation, callback publication, and every socket write. Disable,
disconnect, or generation replacement synchronously sets that latch, cancels and
joins pending startup, stops the engine before network close under one close
deadline, clears scratch buffers, and removes the visible mic-active state.
Missing that deadline terminates Deck fail closed rather than detaching capture
into a live process.
Engine/device/permission/progress failures close capture and send a typed,
generation-bound microphone-v1 stop control so the Pier immediately withdraws
publication without ending an otherwise healthy session.

For headless verification, `media-smoke --microphone-tone` replaces capture
with `arcen_deck_core::microphone::tone::ToneMicrophone`: a 1 kHz sine at
about −12 dBFS, delivered as v1 frames on the 20 ms capture clock with the
same sequence, timestamp, stop and finish behaviour as a capture. It opens no
device, asks for no permission and records nothing, so a Pier's microphone
endpoint can be read back and checked for exactly that tone. Only the smoke
command can select it; the Deck's window and settings cannot.

The read-back is each Pier's `probe-microphone` (`arcen-pier` on Linux and
Windows, `arcen-pier-macos` on macOS): it records the Arcen Microphone endpoint
the way a recording application does, in the served user's session (on Linux,
`parec` on the helper's `arcen_microphone_<generation>` pipe source in that
user's audio server; it loads, unloads and selects nothing), and hands the
samples to the shared `arcen_media::audio::tone_check`. That check splits the
recording into 20 ms blocks and counts silence, the tone (its bin carries at
least 80% of the block's energy) and other sound; one result line and the
exit status (0 heard, 3 silent, 4 other sound, 2 no recording) are the same on
every Pier. On macOS the recording process needs the Microphone permission,
without which the device reads as silence.

Linux runs authenticated per-user recovery whenever the session lease and user
environment become available, including policy-off, legacy-client, and backend
failure paths. A cryptographically random nonzero generation prevents restart
replay. Before any mutation the helper journals exact module/source/FIFO intent,
then creates a generation-specific `module-pipe-source`, records the prior
default, and feeds only prevalidated bounded frames. Cleanup restores the
default, verifies the exact module arguments before unload, and removes the FIFO
through staged retryable cleanup. FIFO writes remain nonblocking and
deadline-bounded; every `pactl` call is time-bounded and reaped, and forced
shutdown terminates the helper process group. Failed or forced cleanup retains
the journal until restoration is verified. Arguments are passed directly to
`pactl`; no shell is involved. A rejected ordering discontinuity never rebases
the ingress anchor; it terminates that negotiated microphone stream and sends a
typed failure so capture cannot remain silently wedged.


macOS Pier uses a first-party Core Audio HAL `AudioServerPlugIn` bundle installed at `/Library/Audio/Plug-Ins/HAL/ArcenMicrophone.driver`. The bundle declares `AudioServerPlugIn_MachServices` for `tech.arcen.microphone`, which is the Apple-documented sandbox escape hatch for AudioServerPlugIns that need to communicate with another process. The Pier LaunchDaemon owns that Mach service; the driver connects from coreaudiod, registers a receive port, and then consumes fixed-size decoded PCM messages forwarded by the daemon. The service authenticates Mach senders from audit trailers by resolving the full `audit_token_t` through the Security framework and checking the Pier or Agent Helper designated requirement (`pier.arcen.tech` / `pier.arcen.tech.agent`, Arcen Team ID) rather than re-checking a mutable PID path. Debug builds may accept the current build's designated requirement for local development, but installed release builds do not. A side-effect-free probe reports driver readiness; only explicit session admission mints a token bound to the sender audit identity and generation, and clear revokes that token while the sender drains queued frames before acknowledging shutdown. The driver exposes one always-visible input-only `Arcen Microphone` device, 48 kHz mono Float32, and its realtime `ReadInput` path only drains an allocation-free SPSC atomic ring, returning exact silence on underrun. Protocol parsing, jitter ordering, Opus decode, and generation binding remain shared/Pier-side; Core Audio code only transports already-decoded PCM into the host audio stack.

Windows safe Rust binds inbound decode and playout to WTS ID, binary SID, and a
monotonic generation. The independently authored kernel contract defines a
fixed ten-frame ring with oldest-drop overrun, exact-silence underrun, secure
clearing, and stale/cross-session rejection. A capture-only PortCls adapter
registers topology and fixed-format WaveRT filters, owns cyclic-buffer position
and aligned notification behavior on a bounded interrupt-time catch-up timeline,
emits silence on underrun, and synchronously zeros every active stream on stop,
power loss, and surprise removal. Each capture stream snapshots the originating
create IRP's documented requestor WTS session. Shared-mode capture is opened by
the Windows audio engine, so the driver does not incorrectly compare that
service process's primary SID with the interactive user. The trusted feeder
binding still carries the host-validated WTS/SID/generation identity. Readers
run silent while unbound, reject another WTS session, and adopt a newer
generation only for the same WTS session; mismatches receive silence without
draining audio. A service-SID-only control device validates
exact buffered IOCTL layouts, binds one file context to WTS/SID/generation, and
zeroes every stale or consumed frame. The host uses a two-frame mailbox and one
absolute lifecycle deadline for its overlapped-I/O worker; stop bypasses queued
audio and joins before attachment exit. If a driver operation cannot be
cancelled and reaped safely, cleanup is fatal to the owning session-agent
process, so that process cannot bind another attachment around live kernel I/O.

Windows exposes no supported public default-endpoint setter. Arcen therefore
does not own, mutate, journal, or restore recording roles. The installed
`Arcen Microphone` endpoint remains selectable in Windows and per-application
audio settings; the user, operator, or recording application chooses it.
Endpoint availability is reported from the fail-closed driver control probe,
not inferred from or presented as default-role ownership.
