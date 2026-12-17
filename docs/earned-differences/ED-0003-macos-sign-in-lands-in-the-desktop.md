# ED-0003: a remote-first sign-in on a macOS Pier lands in the desktop

- Status: agreed (orchestrator, owner-requested, 2026-12-11)
- Issue: #965
- Baseline: `v0.24.0`.
  - The macOS Pier's agent is a `RunAtLoad`/`KeepAlive` LaunchAgent with no
    other start (`hosts/macos/src/service.rs`, `agent_plist`). The service
    waits `AGENT_WAIT` (10 s) for it and then refuses the Deck with "no Arcen
    agent running yet" (`hosts/macos/src/relay.rs`, `attach_checking`;
    `shared/session/src/agent_relay.rs`, `RouteRefusal::UserAgentMissing`).
  - Both Decks follow a closed sign-in screen on a fixed schedule: 2.5 s,
    then 2 s, at most five attempts
    (`shared/session/src/login_window_handover.rs`, `MAX_ATTEMPTS`). An
    attempt that lands on a sign-in screen again keeps counting.

## Evidence that the baseline path is the cause

A lab macOS Pier, macOS 26.5.2, v0.24.0 Pier and Deck, 2026-12-11 (unified
log, `log show`, UTC):

```
08:51:38.812 launchd [loginwindow/1947/pier.arcen.tech.agent [50722]:] signaled service: Terminated: 15
08:51:38.848 launchd [gui/501 [100105]:] entering bootstrap mode
08:51:38.848 launchd [gui/501 [100105]:] entering ondemand mode
08:51:38.899 launchd [gui/501 [100105]:] pending spawn, domain in on-demand-only mode: pier.arcen.tech.agent
08:51:38.899 launchd [gui/501 [100105]:] exiting bootstrap mode
08:52:39.038 launchd [gui/501 [100105]:] exiting ondemand mode
08:52:39.062 launchd [gui/501/pier.arcen.tech.agent:] launching: speculative
08:52:39.063 launchd [gui/501/pier.arcen.tech.agent [22997]:] xpcproxy spawned with pid 22997
```

- The LoginWindow agent exited at once (SIGTERM at 08:51:38.812, gone at
  .824), so launchd was not waiting for it.
- The agent does not wait internally: launchd spawned the process itself at
  08:52:39.06.
- launchd parks every speculative (`RunAtLoad`/`KeepAlive`) spawn of a new
  login session's `gui/<uid>` domain while it is in on-demand-only mode, and
  left that mode 60.19 s after entering it. Apple's own agents (`tccd`,
  `controlcenter`, …) and other vendors' agents waited with it; Arcen's was
  one of 41 parked spawns. Upstream projects see the same parking and resolve
  it with an on-demand start (rust-works/omni-dev#1081, NousResearch/hermes-agent#53861).
- Meanwhile the Deck's five attempts, each held 10 s by the service, used about
  60 s and gave up 11 s after the agent arrived. The last attempt met a
  sign-in screen again; by then the agent's hand-over guard
  (`HANDOVER_GUARD`, 20 s from the sign-in) had run out, so that was most
  likely the session's lock screen. It closed, and the hand-over stopped.
- The owner reports the same on earlier builds. Every remote-first sign-in on
  a macOS Pier ends on Home; the user reconnects by hand.

## Minimal fixes tried

- Raising `MAX_ATTEMPTS` alone (a Fix, about 1 line) still leaves a minute of
  "Signing in…", finds a locked session, and does not stop on a definite
  refusal any sooner. It treats the symptom.
- Waking the agent alone (a Repair, about 30 lines) depends on launchd
  honouring a demand event in on-demand-only mode on every macOS release; a
  Deck that gives up after a fixed five attempts is still one slow login away
  from the same failure. Both sides are needed, and together they exceed the
  Repair limit (about 160 product lines, both Decks and the Pier).

## The difference

- **Pier: start the agent on demand.** The agent's LaunchAgent gains
  `LaunchEvents` → `com.apple.notifyd.matching` on
  `pier.arcen.tech.agent.wake` (`service::AGENT_WAKE_NOTIFICATION`). The
  service posts it (`service::wake_agents`, `notify_post(3)`) while a Deck
  waits for the console session's agent (`attach_checking`, every poll
  while `UserAgentMissing`) and while it follows a streamed sign-in
  (`follow_streamed_sign_in`). `RunAtLoad`, `KeepAlive`, the session types
  and the program are unchanged. A running agent is not disturbed.
- **Shared, both Decks: follow a desktop that is starting.**
  `HandoverSchedule::session_ended_as(now, HandoverEnd)`:
  `SignInScreenClosed` and `DesktopStarting` ends are followed until
  `DESKTOP_START_DEADLINE` (180 s from the first end); `Other` ends keep the
  baseline's five attempts. `session_ended(now)` keeps its baseline meaning
  (`Other`). `reconnect_flow::handover_end` classifies a `SessionEnd`;
  `agent_relay::says_desktop_starting` reads the Pier's refusal, whose text is
  now the shared `USER_AGENT_MISSING_REASON` (unchanged on the wire).
  Definite refusals (another account, a wrong password) are still not
  followed (`follows_login_window`, unchanged).
- **The user sees what it waits for.** `render_signing_in` takes its title;
  both shells pass `reconnect_flow::handover_status` ("Signed in — waiting for
  the Mac's desktop to start…"), and on the deadline go Home with
  `handover_gave_up`.
- Contracts that change: `render_signing_in` (one new argument; callers: the
  two Deck shells), `HandoverSchedule` (new method and fields; existing
  callers keep `session_ended`). The agent plist changes; the installer
  writes it from `arcen-pier-macos launchd-plist agent`, as before.
- Unchanged: `HANDOVER_GUARD` (a desktop is never left unlocked to wait; a
  Deck that waits past it signs in at the lock screen), `AGENT_WAIT`, the
  Windows and Linux Piers.

## Baseline pinned first

`a_desktop_that_is_not_ready_is_retried_sooner_then_given_up_on` and
`the_first_reconnect_waits_for_the_desktop_to_appear`
(`login_window_handover`), and
`a_sign_in_screen_is_followed_but_never_into_another_account_s_console`
(`reconnect_flow`) pass unchanged.

## Lab plan

A lab macOS Pier, a signed dev Pier pkg, the Mac Deck CLI: log out, sign in
remotely at the login window, five times. Record the agent's start after
Dock (target under 5 s, from `log show` launchd lines) and that the Deck
lands in the desktop without a manual reconnect. The lab host returns to the
published 0.23.2 afterwards.

## The way back

Revert the change. A field Pier returns to the baseline by installing the
published pkg: the installer rewrites the agent plist without `LaunchEvents`.
