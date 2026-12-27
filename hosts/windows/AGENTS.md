# Windows Host Ownership

**Owner role:** Windows Host

> **Earned differences.** The public release (`scripts/ci/public-baseline.toml`)
> is the baseline; review every change against it. A bug fix here is a Fix: at
> most 30 product-code lines in 3 files, no contract change (signature, return
> meaning, ordering, timeout, spawn, `Drop`), with evidence, a test and the
> platform build run. Anything larger stops until the maintainers agree. Rules:
> root `AGENTS.md`, "Earned differences"; check: `scripts/ci/check-fix-budget.py`.
> A user's report is handled as root `AGENTS.md`, "When a user reports a
> problem", says.

Own Windows capture, input injection, machine authentication integration, host
session lifecycle, and Windows host packaging coordination in this path.

Validate on Windows/MSVC with
`cargo build --locked --release -p arcen-pier-windows
-p arcen-credential-provider`, then run affected crate tests and the root
shared-crate test and strict Clippy gates. There is no single-platform
`--workspace` build. The Credential Provider is logon-path security-critical;
production artifacts require Authenticode signing.

Runtime settings live in `%ProgramData%\Arcen\pier.json`; its common schema is
identical to Linux `/etc/arcen/pier.json`, with Windows-only values under
`platform`.

## Capture and HDR pipeline boundaries

- Auto/Speed are the eight-bit path: probe DDA for real desktop images and
  otherwise use WGC BGRA8. Host cursor authority requires WGC.
- Every ten-bit contract requires a concrete WGC
  `R16G16B16A16Float` scRGB pool. Never fall back to BGRA8 and keep claiming a
  ten-bit stream.
- Grading and HDR are separate conversions over that FP16 source. Grading
  clamps to SDR reference range and re-encodes with the sRGB curve DWM
  linearised with, so the stream keeps the desktop's code values and is
  tagged `srgb` (VUI 13) for a Deck that claims `srgb_transfer`
  (`arcen_media::video::serve_sdr_desktop`, decided in
  `HostConfig::apply_initial_video_request`); an older Deck keeps the
  BT.709 OETF and tag. HDR converts linear scRGB to absolute BT.2020/PQ
  using 80-nit Windows reference white.
- One conversion per stream: the shared `ScrgbConversion` is built once,
  before the encoder, and the GPU shader's constant buffer
  (`ScrgbConversion::shader_params`), the CPU conversion and the exact
  tiles all read it. Never copy a colour value into the shader from
  anywhere else, and never change the conversion after the encoder is
  built: a new value needs a new encoder. Through 0.21.4 the shader was
  built before the white was known, and the video sat at 240 nits around
  203-nit exact tiles.
- HDR places the desktop's SDR white at BT.2408's 203 nits, as every Pier
  does: capenc reads the captured output's `DISPLAYCONFIG_SDR_WHITE_LEVEL`
  (Windows composes SDR there; 240 nits by default) before it builds the
  encoder, and `ScrgbPqTransform::new` rescales in linear light, keeping
  highlights in proportion. capenc logs `HDR SDR white: host N nits ...`
  from the encoder's own conversion, and `wide FP16 shader constants: ...`
  read back from the GPU.
- The broker serves every attachment on isolated QUIC lanes (ADR 0014,
  protocol v5): it grants the attachment before relaying anything the agent
  says, keeps control on the control lane and hands every other agent
  message to the shared `arcen_transport::quic::PierLaneRelay` (video,
  audio, cursor and bulk each on their own lane; a full video backlog drops
  and asks the agent for a keyframe; audio never falls back onto another
  lane). Deck input, microphone and bulk lanes come back to the agent in
  order. Do not reintroduce a single Deck stream.
- Frames in flight: once the agent is streaming, the broker reports every
  video frame the relay released (`ServiceMessage::VideoReleased` from
  `PierLaneRelay::video_released`, a running count per attachment); the
  agent's `OutboundVideoMux` keeps at most one unreleased
  (`arcen_media::video::RelayedVideoWindow`: handed over minus released, never
  reset, one extra frame per quiet second), so a slow path
  holds frames in its per-monitor shared queues under
  `video_backlog_budget`, and the frame router and the capenc reader wait for
  room instead of dropping (the shared `OutboundVideoRecord::room_wait`: a
  canvas frame until there is room, ADR 0028 §7). Never let frames pile up in the relay again, and
  never block the agent socket for video: audio, cursor and control share it.
  The agent's environment is the signed-in user's (`CreateEnvironmentBlock`
  without inheritance): a service setting the agent must honour, such as
  `ARCEN_VIDEO_BACKLOG=legacy`, crosses in `AgentStart`.
- A Grading, HDR or colour-fidelity refusal leads with the shared
  `FidelityRefusal` code of its cause (`coded_fidelity_refusal`): pass the
  NVENC `UNAVAILABLE` reason, or the reason Auto resolved to OpenH264, to
  `apply_software_h264_backend_after`; never return the bare software
  sentence when the GPU's cause is known.
- Bitrate starts at the shared `link_capped_average_bitrate_bps` (capenc
  `rate_control_sizing`); 22.9 Mbps uncapped HDR made sessions sluggish and
  starved audio on a long-haul link. The shared controller then moves it live:
  Auto/Speed climb to the shape budget on a clear path and past it, up to
  `PROVEN_PATH_HEADROOM` times, only with per-interval delivery evidence.
- FP16 scRGB conversion uses up to 16 threads (14.6 ms at 1800x1130 on the
  lab EPYC; 8 threads capped HDR at 22.7 fps). GPU conversion is the durable fix.
- The HDR EDID carries the Deck display's own gamut and luminance
  (`ClientMonitor.color` through `arcen_outputs::edid`); the fixed reference
  grade is only for a Deck that reports nothing.
- The HDR EDID declares a 550 MHz HDMI link; a 10-bit mode needs 1.25× its
  pixel clock. A mode past that is offered as SDR only and Windows never
  activates HDR on it (3600x2260@60 stayed `mode=sdr` with HDR switched on
  until the broker killed the agent). Size HDR displays with the shared
  `arcen_outputs::edid::hdr10_refresh_hz` (single display: lower the refresh
  to a multiple of the HDR stream rate; multi-monitor: refuse), never by
  waiting longer.
- Every wait in the agent's setup is bounded by the shared
  `arcen_session::setup_budget` (25 s from the start packet, 5 s short of the
  broker's 30 s readiness wait, via `session::AGENT_SETUP`). A wait that
  reaches it rolls back and refuses with a typed code
  (`HdrSetupRefusal`, documented in `docs/operations/error-codes.md`); never
  let a setup wait outlast the broker, which terminates the agent and leaves
  the crash watchdog to restore the display. The one way to lengthen both
  limits is a shared `SetupExtension`, claimed once when the setup really
  does its work again (a multi-display re-plan): the agent extends
  `AGENT_SETUP` and sends `windows_session_agent_setup_extension`, the
  broker's `ReadinessWait` grants the same 15 s, never past
  `AGENT_READY_CEILING` (45 s), and both log it. A broker whose wait runs
  out tells the Deck why (`ReadinessWait::timed_out_reason`). Never raise
  the base wait to make a slow setup fit: remove the serial work instead
  (#609: the per-display capture engines start together,
  `start_all_concurrently_or_rollback`).
- A session display whose own EDID claims no HDR (an SDR monitor, a dummy
  plug) and whose EDID Arcen did not write never becomes HDR: after the
  shared `HDR_SUPPORT_SETTLE` the agent stops waiting and serves the HDR
  request as Grading (`hdr_request_as_grading`), and the Deck is told why
  (`served_pipeline` reason `hdr_display_unsupported`). Only a display Arcen
  gave an HDR identity (shared `DisplayIdentity::may_gain_hdr`: an HDR EDID
  from the single-display NVAPI exact path or NVIDIA headless, or an IddCx
  display) keeps the full wait and `hdr_not_activated`. The multi-display
  NVAPI exact path writes an SDR EDID, which counts as the display's own.
  Degrade, never fail.
- A session every display of which encodes in software (OpenH264: by
  `video.encoder`, Auto without a GPU encoder, or a runtime fallback) tells
  the Deck why a named Auto or Speed request is served as Software:
  `served_pipeline` and every display's applied plan carry the shared
  `AdmissionReason::software_encoder_only`, ahead of
  `hdr_display_unsupported`, whose remedy (`HDR_DISPLAY_UNSUPPORTED_DETAIL`)
  only it carries (`served_downgrade_reason`, #767).
- What the broker reads before sign-in for the multi-monitor offer (the
  physical outputs, IddCx readiness) goes through the shared
  `arcen_session::preauth_snapshot` (`preauth_read::PreauthRead`): one read
  at a time on a blocking worker, shared by every sign-in meanwhile, never
  holding a prompt past its wait. Never probe per connection on the async
  thread, and never read Media Foundation or the firmware for it
  (`ProbeDepth::Outputs`).
- HDR additionally requires the final HDR EDID/topology, Windows 11
  `activeColorMode=HDR`, and DXGI
  `RGB_FULL_G2084_NONE_P2020` on the exact session-bound display target.
  Never count or mutate unrelated active outputs.
- A planned path keeps the timing and desktop image Windows had only when
  they show the planned source one to one (shared
  `windows_topology::retarget_path`): a timing of the planned size with a
  scaled image (Windows showing a 1280x720 desktop on a display it keeps at
  1920x1080, #620) gets a one-to-one image under that timing; anything else
  is left to Windows (`SDC_ALLOW_CHANGES`). Keeping a scaled image under a
  resized source is refused with `ERROR_INVALID_PARAMETER` (87).
- Match My Layout on a fixed-mode output is exact within one line (shared
  `windows_topology::exact_within_one_line`, #499): an output whose own
  mode is a column or row short of the Deck's display at the same refresh
  (2560x1439 for 2560x1440) is driven at that mode, its desktop unscaled,
  and every multi-monitor capture is padded to even with black lines
  (`WindowsMonitorPlan::stream_size`, capenc `pad=even`, shared
  `StreamPadding`). The hello publishes the stream and names the padding
  (`stream_padded_to_even`); region input maps the padding onto the last
  desktop line. Never scale a desktop to the Deck's size instead.
- Serve the displays Windows owns, physical, dummy plug, IddCx virtual or any
  mix (ADR 0008 amendment 2026-12-05, shared
  `arcen_outputs::windows_served_outputs`). A planned output's identity is
  its display path: the adapter LUID Windows' display configuration gives
  the target (`gpu_probe` `target_adapter_luid`; an IddCx display's path
  belongs to its indirect display adapter, not the GPU DXGI lists it under,
  #606) plus the target id, and the monitor's device path, by which the
  preflight rebinds a plan after the adapter restarts, taking the paths'
  current `\\.\DISPLAYn` names and DXGI ordinals (`with_current_selectors`)
  before Advanced Color or the window-layout record reads them. Never bind by
  `\\.\DISPLAYn`, an output ordinal or an adapter description. After the
  change the desktop is read back (`read_back`) and the session built from
  what Windows set; a stale plan, a refused apply or an unservable reading
  is planned again once (`replan_after`, `acquire_multi_replanning`), a
  failed NVIDIA synthesized timing once at the modes the displays list, and
  only with `REPLAN_SETUP_RESERVE` of the setup budget left, counted with
  the re-plan's `SetupExtension`. A rollback restores the pre-change
  topology on the paths Windows lists now (`bind_restore_targets`): a
  display whose adapter restarted is restored by its monitor's device path,
  so the failed attempt is planned again (#613); a display that is gone is
  never applied, and that rollback fails with the journal kept and no
  re-plan. A virtual GPU's heads (NVAPI
  virtualization mode VGX) never take a synthesized timing
  (`nvapi_headless::synthesized_timing_permitted`): they are planned at the
  modes they list. Every pipeline,
  admission check and hello size is the padded stream
  (`WindowsMonitorPlan::stream_size`), never the odd desktop (#605). While
  streaming, every health tick reads the session displays back, applies
  the layout again once per change and proves the colour state as the setup
  does (`keep_session_displays`, `colour_held_after_reapply`).
- Switching a session display's HDR state can make Windows lay the desktop
  out again and turn back on a display the multi-display plan turned off
  (the desk's own). After the colour step the agent reads the desktop back
  (shared `windows_topology::topology_drift`), applies the bound plan once
  more (`drift_response`), and proves the colour state held by adapter LUID
  and target id, since `\\.\DISPLAYn` names can change. Never start input or
  capture on a desktop the plan does not describe.
- The agent samples the desktop Windows composed (`composed_desktop.rs`,
  GDI sample of each monitor; shared `arcen_outputs::composed_desktop`,
  #553) just before the session changes a display (`PendingBaseline`, read
  before an earlier session's journal is replayed, since that replay is a
  display change too) and again once the displays are set, before capture
  starts, and around its own restore as it leaves (`watch_after_restore`,
  `restore_budget`). Black means at least 99 % of samples at zero on every
  monitor, never merely dark. Only a desktop lit before and black for the
  whole `BLACK_SETTLE` after, with Explorer running, is nudged:
  `WM_DISPLAYCHANGE` to every top-level window, then, still black after
  `AFTER_NOTIFY`, a repaint of Explorer's desktop and taskbar windows and
  the current wallpaper set again for the session only
  (`SPI_SETDESKWALLPAPER` with `SPIF_SENDCHANGE`, never
  `SPIF_UPDATEINIFILE`); it is logged as an `error` and recorded as
  `SHELL_DESKTOP_BLACK` (2006). One already black before is acted on only
  when nothing but the shell has the foreground and the shell is set to draw
  a wallpaper whose own pixels are lit where it covers the desktop (decoded
  with WIC and sampled as the desktop is; placed by `IDesktopWallpaper`,
  one picture on every monitor, a fitted or centred one only with a
  background colour that agrees, a filled one, or one spanned over a single
  monitor, judged only by the centred crop the monitors show, and unknown
  on monitors of different shapes or a span over several; shared
  `ShellBackground::of_wallpaper`, `WallpaperPlacement::visible_part`) or
  a colour that is not black (shared
  `Baseline::Stuck`: a shell an earlier change left black); a black
  wallpaper, one that cannot be examined or whose placement is not known,
  or a black full-screen app never is. The baseline read is waited for at
  most `BASELINE_READ_DEADLINE`, then it is unknown. A restore samples the
  desktop just before it and reads the wallpaper only after the displays
  are back (`restore_then_baseline`). A lit desktop costs one monitor's sample on
  each side. Never loosen "black" to dark, never act without a lit or stuck
  baseline, never restart Explorer from the Pier (it holds the user's file
  operations), and keep the watch inside `AGENT_SETUP`.
- One writer of the session's displays at a time (#553, shared
  `display_authority`, `display_authority.rs`): the agent's apply (from
  before the journal replay to the end of the initial media setup, an
  encoder fallback's retarget and every setup rollback included), its
  restore (with the restore watch), a live resize and its rollback, a
  layout put back while streaming (`hold_applied_plan`), every lease and
  Advanced Color rollback on Drop (`DisplayAuthority::while_held_in`), the
  crash watchdog's replay and `restore-display` (the service's LocalSystem
  replay) all take the named mutex `Local\ArcenDisplayTopology` in the
  session. A change that belongs to a hold's own transaction joins it with
  a guard of its own, which keeps the hold alive until that change ends;
  belonging is never inferred from being in the same process: a change
  joins only the `Transaction` it was handed (a lease, the Advanced Color
  guard and the headless preparation keep the one they were made in) or
  the one its thread runs in (`Transaction::scope`), and every other change
  waits for the mutex. A hold whose guards are all gone is never joined
  again. A headless EDID restore is attempted once: a failure leaves its
  journal to the watchdog or the next session. A replay on a bounded worker owns the guard itself
  (`holding_authority`), so a replay past its deadline keeps it until it
  ends. A killed holder leaves it abandoned and the next writer takes it
  with a warning; a writer that cannot get it within `Writer::longest_wait`
  (the apply also within `AGENT_SETUP`) goes on without it and says so,
  except the crash watchdog, which then changes and removes nothing.
  Never change a session's displays from a new process without taking it,
  and release it (not merely drop it) before a process exits. The desktop
  is judged again when the fallback served another mode than the one
  watched.
- Every display journal carries the generation of the agent process that
  armed it (`recovery::session_generation`), and that process's watchdogs
  get it on their command line (`--generation`). The journal path is
  shared, so a watchdog replays, or removes, only a journal of its own
  generation, judged under the authority before every attempt (shared
  `WatchedJournal::may_change`): the next session's journal is never undone
  by a watchdog that woke late. A journal it cannot read, any journal
  when it could not take the authority, and every journal for a watchdog
  given no generation, is left to the next session's or the service's
  replay.
- A Deck that enumerated no display is served the host's desktop at the
  size read under the apply's authority, taken before that read and after
  an earlier session's journal is replayed (`ApplyPrologue`), so the encoder
  admission and the plan use the size the apply keeps, never the mode an
  earlier session left. When the authority cannot be taken, that session is
  refused before anything is read (shared `ApplyBasis::may_go_on`). A
  display change of that setup before its apply (the output-selection
  recovery) runs in the prologue's hold (`ApplyPrologue::authority_for_change`),
  never waiting for the mutex its own holder thread owns.
- A lease's rollback runs under the authority whenever it has anything to
  put back, a UI scale step on an unchanged mode included
  (`DisplayTransaction::has_rollback`).
- Every display read of the setup is bounded (`signed_in_display_read`;
  `optional_display_read` for one the session can do without, such as the
  displays before the session, their EDIDs, EDID eligibility and the private
  desk's virtual output). The desk privacy proofs (input hook, dark desk)
  are bounded too (`bounded_desk_proof`): one that does not finish gives its
  own refusal (shared `DeskProof::unfinished`) through the desk privacy
  refusal. The hide set is read the same way (`detach_desk_for_privacy`,
  shared `desk_detach`): a read that does not finish detaches nothing,
  because the detach would run on the same hung display stack, and is a
  `desk_detach_failed` shortfall.
- A required desk privacy refusal never runs the display rollback on the
  executor (`refuse_required_desk_privacy`): a blocking worker owns the
  lease, the Advanced Color guard and the authority and restores them, and
  the refusal waits for it as the shared `refusal_rollback_wait` decides (not
  at all once a setup read hung, at most `REFUSAL_ROLLBACK_GRACE` otherwise,
  since Windows refuses display changes once the session is locked). Then it
  locks the session, releases the desk's input and tells the Deck.
- Keep pre-provision NVIDIA EDID recovery armed for the complete display lease
  and restore it after normal attachment teardown. A remote request must not
  leave persistent display identity or HDR state behind.
- The session agent never runs elevated, for any account (#765): it gets the
  signed-in user's own token, never the elevated linked token. Its one call
  that needs an administrator, `NvAPI_GPU_SetEDID`, goes to the broker over
  the agent's EDID write channel (`nvapi_broker`, `--nvapi-edid-read` and
  `--nvapi-edid-write`), which re-reads the display and writes only what the
  shared `edid_provisioning::decide_edid_write` allows: a clear, an Arcen
  display it generates itself from the typed values asked for
  (`edid::ArcenEdid`), or exactly the display's own EDID read before the
  agent's first write. The agent never sends bytes to be written, except
  that restore. Never widen that channel to other NvAPI calls, or to raw
  EDID bytes, without the same shared decision.
- An SDR NVIDIA headless display larger than an EDID base block describes
  (5K) gets a DisplayID extension (shared `edid::generate_extended`; the base
  block keeps a half-size fallback; past what a range descriptor states,
  510 Hz, 510 kHz or 2.55 GHz, such as 5K at 240 Hz, the EDID carries no
  range limits rather than limits below its own mode, N-09); an HDR10
  display keeps the base block's
  limit, since its CTA-861 extension fills the 256 bytes NvAPI carries
  (`nvapi_headless::describable`, GAP-084).
- Each NVIDIA headless monitor is planned onto the display whose EDID was
  written for it, by identity (#968): `prepare_provisioning` returns the
  display id per contract, the session names each output's display id from
  its `\\.\DISPLAYn` (`nvapi_headless::provisioned_bindings`) and binds the
  inventory (`PhysicalOutputInventory::with_bindings`). Never pair them by
  list position: DXGI order is not NVIDIA output-id order. Three such
  displays get a 60 s setup budget and four get 90 s, which the broker and
  the agent each decide from the start packet (shared
  `SetupBudget::for_plan`). On a vGPU guest every head without its own EDID
  is a spare, even one the GRID driver reports physically connected
  (`keeps_its_own_edid`); its rollback is settled once it is inactive with
  no EDID again. Each Match My
  Layout step runs `within_setup!`, so a step that runs out is refused by
  name (`SetupOverrun`) before the broker stops waiting.
- One Match My Layout monitor whose capenc engine exits is restarted alone
  (#685): its route reports the end with its run, the shared
  `MonitorRestarts` decides, the replacement starts beside the attachment
  loop (`multi_monitor_capenc::start_replacement`) on the same spec and is
  refused unless its `monitor_binding` is unchanged, and the monitor's queue
  resumes from the replacement's startup IDR (`adopt_monitor_replacement`).
  A spent budget ends every monitor together.
- On disconnect, atomically close and discard outbound video queues before
  joining the writer so buffered frames cannot consume the reconnect window.
- Local cursor: `cursor_watcher.rs` reads the desktop's cursor bitmaps only
  for a Deck that declared `cursor_image_v1`, hands them to the shared
  `arcen_input::cursor::HostCursor` and sends `CursorUpdate` records with the
  image always inline; the broker's lane relay owns the lane cache
  (`arcen_protocol::cursor::CursorRecordRelay`). Never send an agent record
  without its image, and never strip images in the agent. No cursor while
  Windows withholds it itself (`CURSOR_SUPPRESSED`, or no mouse) is Keep,
  never Hidden: `GetCursorInfo` reads an application's hide the same way
  there, and hiding the Deck's pointer on it left a Pier without a mouse
  pointerless after one click (PD-052).

- Disconnect locks (ADR 0025): the broker's `hand_back_session` runs after
  the agent exits, in `console_session::DETACH_STEPS_OUTPUTS_FIRST` order
  (the agent restores displays and input first, because a locked session's
  processes may not change its displays), then `lock_session`
  (`arcen-pier lock-session` as the user, `LockWorkStation`; disconnect from
  the console if it will not lock), then the speakers. Whether to lock is the
  shared `Departure::locks_session`: never on a same-account takeover
  (`OwnerCommand::TakenOver`, displaced incumbent) or a changed session.
  Keep every relay exit setting its `Departure`. A display journal the
  agent and its watchdog could not replay (the Deck left while the secure
  desktop held the input, #459: Windows refuses the session's processes
  `SetDisplayConfig`) is replayed before the lock by
  `restore_displays_as_system` (`console_recovery::restore_behind_lock`,
  LocalSystem). A same-account sign-in that waited for the hand-back and
  finds its session locked unlocks it through the Credential Provider with
  its own credential (`settle_taken_over_session`), as a sign-in to a
  locked session does; it is refused only when the session changed hands.
  A sign-in that binds the account's session unlocked while a secure
  desktop has its input (Ctrl+Alt+Del, UAC, sign-in UI; shared
  `DepartureScreen::locks_before_join`, read with `read_departure_screen`
  once the display permit is held) locks it first and enters it at the lock
  screen the same way (`enter_off_secure_desktop`, #543); it never starts an
  agent on a secure desktop, where Windows refuses its displays.
  A first-login or unlock that fails after its credential was dispatched to
  the Credential Provider (`first_login_may_still_complete`: an
  unacknowledged push, `SessionTimeout`, `SessionProbe`; never a refusal
  before dispatch or a provider that did not arm) watches the account's
  session for `FAILED_FIRST_LOGIN_GUARD` and locks it once if Windows
  completes the sign-in after all (`guard_failed_first_login`). Every new
  sign-in of the account cancels that watch before it binds
  (`cancel_failed_sign_in_watches`), so a retry is never locked under it;
  a sign-in that ends without binding hands the paused watch to the
  account's newest sign-in still running, and only the last one re-arms it
  for the rest of its time (`CancelledSignInWatches`). A watch a failure
  starts while another sign-in of the account still runs is registered
  paused, never live (`start_watch`). A sign-in commits (drops its
  session's watches) and stops counting as running only once its agent
  runs, never at the bind, so a join refused before its agent leaves the
  watch to lock the session. From then until its `hand_back_session` the
  session is served (`ServedSession`): no watch of the account goes live
  on it (#489). A late failure's watch is held for it instead, and goes
  live for the rest of its time when the last attachment serving the
  session is handed back (the hand-back's lock does nothing to a session
  already locked that Windows unlocks afterwards); a new attachment that
  binds the session drops it.
- Lock first when the desk must not see the session (shared
  `console_session::hand_back_order`): under `privacy.desk = "required"`,
  for a session already locked, or while any secure input desktop has its
  input (UAC, Ctrl+Alt+Del, sign-in UI: `DepartureScreen::SecureDesktop`,
  read by the service from the session's `LogonUI`/`consent` processes,
  `read_departure_screen`; #529),
  `lock_before_agent_exit` detaches the agent
  (it stays, the desk dark and its input hooked) and locks before the agent
  exits; a refused lock follows the shared `lock_wait` (`WaitingDesk::Required`
  never gives the desk back; the slot says why through
  `set_lock_refused`). The displays the locked session cannot restore are
  replayed by `console_recovery::restore_behind_lock` (`restore-display
  --console`, LocalSystem on the secure desktop). An agent off its own
  desktop as it exits (`secure_desktop::own_screen`: locked, or a secure
  desktop has the input) never tries a restore Windows refuses: it leaves
  its journals armed (`leave_to_service`; its watchdog likewise,
  `RestoreOutcome::LeftToService`) without a `DISPLAY_RESTORE_FAILED`. On a
  secure desktop over the unlocked session (shared `DeskExit::LockThenLeave`)
  it first locks the session itself (`leave_desk`: lock, displays, then the
  desk, #545), holding the dark desk and its hooks
  (`DESK_EXIT_LOCK_BUDGET`), and so does the watchdog. A hand-back that finds
  a journal while the session reads off its own desktop locks first and
  replays it behind the lock, without the journal wait (#529). The service
  never trusts, follows or deletes a file in the user-writable `runtime`
  folder for this; it reads only WTS and the session's processes.
  A stop or shutdown asks once.
  The agent's attachments run in one block (`attachments`): on every way out
  (`?`, a desk-watch refusal, a closed broker channel) a lock-first agent runs
  `hold_desk_until_locked` (`windows_session::lock_own_session`, shared
  `lock_wait`) before it restores the desk or shuts the hooks; and a hand-back
  whose agent had already gone keeps asking under `required`
  (`keep_locking_required`). The agent keeps its broker channel through
  that exit (`hold_desk_reporting`): it reports
  `AgentAttachmentState::HoldsDesk` and answers the detach, so the broker
  holds and locks as for any lock-first hand-back. Under `required` the
  broker never ends an agent that did not confirm the desk before the
  session locks (shared `lock_wait::agent_end`, `lock_before_ending_agent`);
  only a stop or a shutdown ends it first (#585).
- Direct resume (#625): the authority is the shared
  `arcen_session::resume_registry` (feature `resume-registry`): process key,
  bindings, slot, decision matrix, the password sign-in hold
  (`keep_for_fresh_sign_in`) and the checked takeover (`detached_owner`,
  `retire_detached`, no retired-holder record). `resume.rs` keeps only the
  QUIC session socket, the owner mailbox (`OwnerMailbox`, the registry's
  `OwnerRoute`) and the Windows-only hand-off and takeover
  (`WindowsResumeRegistry`). Never add a key, slot or resume decision there;
  `scripts/ci/shared-contracts.toml` forbids a host key or slot.
- A lost transport's hold (`relay_resumable_client_and_agent`) runs the shared
  `held_lock::HOLD_STEPS`: detach the agent, lock the session, then watch it
  with `observe_held` (locked or not, still the Deck's). A resume of a locked
  held session is refused with `HeldResume::SignInAgain` (code `unsupported`)
  and the hold continues for the password sign-in, which unlocks through the
  credential provider and takes the hold over. A held agent skips the hook
  canary while its own session is locked (`held_lock::DeskInputProof`).
  The broker's detach can reach the agent before the Deck's `client_hello`
  or `quality_settings` (the Deck left during the handshake, and its hello
  will never come). The agent's handshake reader
  (`recv_attachment_handshake`) therefore applies it at once: the
  attachment ends held, exactly as a detach while streaming does. It passes
  over the lane relay's own `key_reset_modifiers` and `request_full_frame`
  (shared `arcen_transport::quic::moot_before_streaming`), which a lane
  that ends before the hello sends. Never let a broker or relay record fail
  the handshake, and never keep it waiting for a hello.
- A broker that dies while attached (ADR 0025 §4, shared
  `console_session::owner_death`): `owner_guard::OwnerGuard` is armed for
  every attachment and released only after `hand_back_session`. It starts
  `arcen-pier session-guard` (LocalSystem, session 0, outside the agent's
  job, a pipe only the broker writes), which on a closed pipe waits for the
  display watchdog and then locks the exact session (WTS id, logon id, SID);
  and it writes `recovery\deck-attachment.record` (session, logon, a boot id
  from a volatile key under the service's registry key, SID), which a
  starting broker locks first (`recover_at_start`, before the speakers and
  displays). Never lock a session a record or guard does not name exactly,
  and never release a guard before the hand-back.
- Windows shutting down or restarting (shared `arcen_session::host_shutdown`):
  the service accepts PRESHUTDOWN (and SHUTDOWN) as `StopCause::HostShutdown`.
  The installer sets the service's preshutdown timeout to `SHUTDOWN_GRANT`
  on every install and upgrade (`set_preshutdown_timeout`, read back), and
  `INSTALL.md` does the same for the manual path; the service never writes
  its own configuration. `run_host` then drains within `DEPARTURE_BUDGET`, the hand-back neither
  waits for the display journal (replayed at the next start) nor for a lock
  Windows overtakes by signing the session out, and `SERVICE_STOP` says
  `host_shutdown`. Windows ends the agent as it signs the session out,
  before any service hears of the shutdown: its hidden top-level window
  (`session_end.rs`; a message-only window is not told, and a process that
  loads user32 gets no console logoff event) writes `SESSION_END`
  (`signed_out` or `host_shutdown`) on `WM_ENDSESSION`. The shared
  `SessionTally` keeps it to one end record per session.
- A secure prompt (UAC on `winsta0\Winlogon`) in an unlocked session
  reaches the Deck through `secure_desktop.rs` (ADR 0025 §16, PD-047): the
  broker starts `arcen-pier secure-desktop --agent-pid N` as LocalSystem in
  the agent's session for the agent's life. It publishes the input desktop
  and lock state in a read-only feed (`Local\ArcenSecureDesktop-<agent
  pid>`), copies the secure desktop into it with GDI while a prompt is up
  (capenc's `secure_feed.rs` encodes it for DDA and WGC sources), replays
  the input `Injector::send` could not inject (pipe
  `arcen-secure-desktop-<agent pid>`, only from that agent's process id,
  only records the shared `BridgeRecord` accepts), and holds the desk's
  input there when the agent's desk hooks do. Every decision is the shared
  `console_session::secure_prompt`. Windows' own sign-in UI on the
  secure desktop (`LogonUI.exe` without `consent.exe`, each counted only
  from System32 and as `LocalSystem`, shared `secure_desktop_ui`) is
  `PromptPhase::SignIn` until the session has reached its own desktop (a
  sign-in completing: never copied, replayed or named to the Deck, the desk
  held as for a prompt; the broker passes `--signed-in` for an
  `existing_session` join and every restart, `bridge_signed_in`), and
  `PromptPhase::WindowsSecurity` after
  (Ctrl+Alt+Del: served and answered as a prompt, without the prompt
  notice) (#502). Readers (capenc's and the agent's
  `arcen_capenc::LiveFeed`) trust a feed only while its heartbeat moves and
  let it go after `FEED_STALE_MS`; the broker restarts a bridge that ends
  while its agent lives. Never read the feed or write the pipe without the
  `LocalSystem` owner check, never write the header outside its sequence
  lock, never replay on a locked (or unreadable) session, and never let
  capenc give up its stream on `ACCESS_LOST` to the secure desktop. The
  agent names the prompt to the Deck (`health_stats.host_notice`), counts
  refused input once per episode instead of warning per event, and capenc
  keys the return to the desktop.
- `audio.local_playback` is the broker's endpoint-mute lease
  (`local_playback.rs`, shared `local_playback::endpoint_*`): every active
  render endpoint muted (loopback still carries the mix), journalled in
  `recovery\local-playback.json` before each mute, re-asserted each second,
  undone only for what it muted, recovered at service start.

Escalate shared API or protocol changes to Shared/Architecture; authentication,
privilege, GPU, signing, packaging, and release changes to Release/Security.

## Reaching a Windows Pier

Install prefix: `C:\Program Files\Arcen\Pier\arcen-pier.exe`.
Service: `ArcenPier`. Runtime config: `%ProgramData%\Arcen\pier.json`.

Do not record real hostnames, IP addresses, or credentials in this repository —
it is public. Note that on a domain-joined host the local administrative account
is often **not** `Administrator`; guessing through account names risks a
lockout, so confirm the account out of band.

```powershell
Get-Service ArcenPier
Restart-Service ArcenPier -Force
Get-NetUDPEndpoint -LocalPort 18444 | Format-List LocalAddress,LocalPort,OwningProcess
qwinsta            # who owns the console, and in what state
```

### Read `qwinsta` before blaming the Pier

A refusal reading `Remote sign-in is unavailable: another account is actively
using the physical console.` is
[`docs/architecture/windows-console-policy.md`](../../docs/architecture/windows-console-policy.md)
behaving correctly, not a fault: another account holds the console, and **a
locked console still counts as Active**. Restarting `ArcenPier` will not change
it. Either connect as the account `qwinsta` shows owning the console, or sign
that account out.

### The installer and the documented manual path must stay in step

`hosts/windows/INSTALL.md` hardens ACLs with SIDs (`icacls /setowner
'*S-1-5-32-544'`, SID-based `/grant:r`) and has done so from the start, so the
documented manual install has always worked on a localized Windows.

The `install-arcen-pier.exe` written later granted to `Administrators` and
`Users` **by name** in its very first commit, and never
worked on a non-English Windows at all. It was not a regression — the two paths
simply diverged, and every machine that exercised the binary (including CI's
`windows-latest`) is English, so nothing caught it for four
weeks.

When changing one path's privilege or ACL handling, check the other.

### The session's layout (`host_keymap`)

A Deck that types committed text is told what the foreground window's
keyboard layout types at each printable position, at attach and on every
change (`keymap_watcher.rs`: `GetKeyboardLayout` of the foreground thread,
the user's default input language while no window has the keyboard,
`ToUnicodeEx` with the keyboard state untouched on the shared `set1_position`
scan codes, read every second). Positions, validation, layout names (KLID,
variants through `Keyboard Layouts\<KLID>\Layout Id`) and when a notice is
due are the shared `arcen_input::text::host_layout` contract every Pier uses.

### Pens: Windows Ink only, no Wintab (ADR 0017); Native tablet without a driver (ADR 0023)
Pens reach Windows through Windows Ink only: `PenInjector` in `src/input.rs`
(`CreateSyntheticPointerDevice` / `InjectSyntheticPointerInput`). Do not add a
`wintab32.dll`, DLL injection, or an emulated tablet maker's device.

Native tablet (`wacom_usb_bridge` on the wire, a legacy name for the
vendor-neutral mode) needs no driver here: the Pier publishes no device
(`HidPublishPolicy::Nothing`), reads the bridged pen itself with the shared
readers and injects every sample through the same `PenInjector` (ADR 0023
amendment). It is offered exactly when the session's Windows Ink pen device
exists (`usb_hard_v1`, `usb_tablet_bridge`). Everything but the injection is
shared: authorization, the attachment, the Deck's wording and the host
pointer are `arcen_input::bridged_pen` (`NativeTabletAttachment`), the USB
host driver and readers `arcen_usb_bridge::HostPenBridge`; the Pier's part is
`negotiate_native_tablet` / `start_native_tablet` / `send_native_tablet_output`
in `src/session.rs`. The pen lands only in the agent's own session
(`InjectSyntheticPointerInput` delivers to the calling session's input desktop;
the secure desktop refuses it), and the broker ends the attachment when the
session stops being the bound, unlocked one. Never add a virtual USB host
controller, VHF or UDE driver of Arcen's own: ADR 0012 records that route as
not taken.

### USB HID device forwarding: usbip-win2 (ADR 0030)

Admitted HID devices other than tablets are played with the shared USB/IP
server to usbip-win2, which the Pier installer installs
(`src/usb_forward/`). The agent owns the loopback endpoint, the gate and the
node proof; the service runs every `usbip.exe` command (the controller is
administrators-only) and detaches every lease when the attachment ends.
The service does not trust the agent, which runs as the user: it attaches
only a loopback listener of the agent's own process, re-checks the console
and lock itself, reads the live controller DACL, runs the shared
`windows_usbip::refuse_nodes` on every attached device, takes hub ports
only from `usbip.exe`, and journals its leases (`recovery/usbip-leases.json`)
so a restart stops their reconnects. The agent is created at High
integrity, with the extension-point mitigation policy and a descriptor
that denies its own user write, thread, handle and DACL rights; unreadable
nodes are refused (fail closed). The agent's environment is the user's:
never build a path the agent runs or loads from an environment variable
(use `system_paths`), and never let it pass an inheritable handle on.
Every decision is `arcen_usb_bridge` (`device_lifecycle`, `windows_usbip`,
`UsbipUrbBridge`, `admit_forwarded_device` with `ForwardRoute::WindowsUsbip`).
Never attach before `windows_usbip::check_before_attach`, never pass an
input report before `prove_nodes`, never use a persistent attach, and stop
the driver's reconnects (`attach -x`) on every way out. Lab proof:
`arcen-pier usb-forward-lab` (feature `usb-forward-lab`).

## Pairing and status (ADR 0033, #1051)

The Pier adds only storage and wiring for pairing (the paired-peers file in
`session.rs`, `FileStore`) and the `paired-peers` admin command; the decisions
and the token book are shared (`arcen_session::paired_status`). Pairing on
first sign-in (#1051) is one Pier, one broker; changing brokers needs
`paired-peers revoke-all`. A status query never claims a session, displaces a
user or disturbs one. Say "broker" or "paired peer" everywhere.

## The Deck's displays are the desktop

- One display or several, on every GPU and policy, every other display is
  off while a Deck is attached (ADR 0025 §6, ED-0020). A single display goes
  through `display::acquire_deck_desktop`: the exact desktop, else the
  closest mode, then `own_desktop`. Only deskside protection still refuses
  a desktop that is not exact.
- Find a display made for a Deck by its identity
  (`wait_for_provisioned_outputs`, shared `deck_desktop::made_outputs_ready`).
  Never wait for, or refuse on, how many outputs the host has: a second
  monitor or a virtual machine's basic display made every sign-in fail
  (#1100).
- Turning displays off renumbers the rest, at the start and at a resize.
  After the lease, look the output up through `applied_output_selector`, never the index from before it.
- A display that cannot be turned off is named to the Deck
  (`DisplayReport::host_displays_left_on`), never only logged.
- After a lease, a resize or its rollback the report is what Windows shows
  now, never a stored copy. A resize may stay beside a host display only when
  the Deck was already told of one (the hello): there is no notice later.
