#!/bin/bash
# SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
# Copyright (C) 2026 TUTTIFRUTTI AS
# Shared by the Pier's preinstall, postinstall and uninstaller.
#
# Sourced, never run. Every name the three scripts agree on lives here once, so
# an uninstaller cannot forget a label an installer added.

ARCEN_ACCOUNT="_arcen"
ARCEN_ACCOUNT_REALNAME="Arcen Pier service"

ARCEN_SERVICE_LABEL="pier.arcen.tech.service"
ARCEN_AGENT_LABEL="pier.arcen.tech.agent"
ARCEN_SERVICE_PLIST="/Library/LaunchDaemons/pier.arcen.tech.service.plist"
ARCEN_LEGACY_TZ_HELPER_LABEL="pier.arcen.tech.timezone-helper"
ARCEN_LEGACY_TZ_HELPER_PLIST="/Library/LaunchDaemons/pier.arcen.tech.timezone-helper.plist"
ARCEN_AGENT_PLIST="/Library/LaunchAgents/pier.arcen.tech.agent.plist"
# What earlier builds installed. Upgrades and uninstalls remove all of it.
ARCEN_LEGACY_AGENT_LABEL="pier.arcen.tech"
ARCEN_LEGACY_AGENT_PLIST="/Library/LaunchAgents/pier.arcen.tech.plist"
ARCEN_LEGACY_SERVICE_LABEL="com.arcen.pier"
ARCEN_LEGACY_SERVICE_PLIST="/Library/LaunchDaemons/com.arcen.pier.plist"
ARCEN_PIER_APP="/Applications/Arcen Pier.app"
# The helper is a background component, so it lives with other privileged
# helpers rather than in /Applications, where it looked like a second app.
ARCEN_AGENT_APP="/Library/PrivilegedHelperTools/Arcen Agent Helper.app"
ARCEN_LEGACY_AGENT_APP="/Applications/Arcen Agent Helper.app"
ARCEN_PIER_BIN="$ARCEN_PIER_APP/Contents/MacOS/arcen-pier-macos"
ARCEN_AGENT_BIN="$ARCEN_AGENT_APP/Contents/MacOS/arcen-agent-helper"

ARCEN_SUPPORT="/Library/Application Support/Arcen"
ARCEN_TLS="$ARCEN_SUPPORT/tls"
ARCEN_RUN="$ARCEN_SUPPORT/run"
ARCEN_RECOVERY="$ARCEN_SUPPORT/recovery"
ARCEN_LEGACY_TZ_JOURNAL="$ARCEN_RECOVERY/timezone-recovery.json"
ARCEN_TZ_SOCKET_DIR="$ARCEN_SUPPORT/timezone"
ARCEN_CONFIG="$ARCEN_SUPPORT/pier.json"
ARCEN_LOGS="/Library/Logs/Arcen/Pier"
ARCEN_PAM="/etc/pam.d/arcen"
ARCEN_NEWSYSLOG="/etc/newsyslog.d/pier.arcen.tech.conf"
ARCEN_MICROPHONE_DRIVER="/Library/Audio/Plug-Ins/HAL/ArcenMicrophone.driver"
ARCEN_PORT=18444
# The bundle identifiers Arcen asks privacy approvals for.
ARCEN_TCC_BUNDLES="pier.arcen.tech pier.arcen.tech.agent"

arcen_log() {
  echo "Arcen Pier: $*"
}

# The uid of every graphical session, the login window's included.
#
# loginwindow runs once per session as that session's user, so this finds
# every user an agent may be running for — not only whoever is at the screen.
# Stopping only the console user's agent is how an earlier uninstaller left a
# listener running in a Fast User Switching session after saying it had
# removed everything.
arcen_gui_uids() {
  ps -axo uid=,comm= | awk '$2 ~ /\/loginwindow$|^loginwindow$/ { print $1 }' | sort -un
}

# The login window is a launchd session of its own, and it is not `gui/0`:
# launchd names that domain `loginwindow` (`launchctl procinfo` on its agent
# reads `domain = loginwindow/<pid of loginwindow>`, and `launchctl print
# loginwindow/<label>` reaches the job; macOS 26.7). The agent's
# `LimitLoadToSessionType LoginWindow` puts it there, with `KeepAlive`. Booting
# out only `gui/<uid>` left that job loaded, so killing its process made launchd
# start it again from the deleted bundle and the uninstaller reported it as
# still running (#518).
ARCEN_LOGINWINDOW_DOMAIN="loginwindow"

# Whether launchd has a login-window session: nobody signed in at the console,
# or the login window shown over Fast User Switching. Needs root.
arcen_loginwindow_session() {
  launchctl print "$ARCEN_LOGINWINDOW_DOMAIN" >/dev/null 2>&1
}

# Whether root itself is signed in at the GUI (the root account enabled and
# used). Its session is `gui/0`; the login window's session never is, so at the
# login window this domain does not exist.
arcen_root_gui_session() {
  launchctl print gui/0 >/dev/null 2>&1
}

# Whether nobody is signed in at all: the console belongs to the login window,
# no graphical session is anybody's, and root has none either. Only then is
# restarting the login window harmless; with a session behind it, it is never
# done.
arcen_nobody_signed_in() {
  local uid
  [ "$(stat -f%Su /dev/console 2>/dev/null)" = "root" ] || return 1
  for uid in $(arcen_gui_uids); do
    [ "$uid" -eq 0 ] || return 1
  done
  ! arcen_root_gui_session
}

# Stops a job and never disables it. `launchctl disable` persists in launchd's
# own database, outlives the plist and the uninstall, and makes the next
# install's bootstrap fail with an error that names neither.
arcen_bootout() {
  launchctl bootout "$1" >/dev/null 2>&1 || true
}

# Every launchd target an Arcen job, current or legacy, can be loaded as.
arcen_job_targets() {
  local uid label
  for uid in $(arcen_gui_uids); do
    # Root's loginwindow is normally the login window's session, which has no
    # gui/0; it is root's own only when root is signed in.
    [ "$uid" -eq 0 ] && ! arcen_root_gui_session && continue
    for label in "$ARCEN_AGENT_LABEL" "$ARCEN_LEGACY_AGENT_LABEL"; do
      echo "gui/$uid/$label"
    done
  done
  for label in "$ARCEN_AGENT_LABEL" "$ARCEN_LEGACY_AGENT_LABEL"; do
    echo "$ARCEN_LOGINWINDOW_DOMAIN/$label"
  done
  for label in "$ARCEN_SERVICE_LABEL" "$ARCEN_LEGACY_SERVICE_LABEL" "$ARCEN_LEGACY_TZ_HELPER_LABEL"; do
    echo "system/$label"
  done
}

# Every Arcen job launchd still has loaded, in any domain. Empty when none is.
#
# Asked twice: by the targets above, and from launchd's own dump of every
# domain, which needs no way to address a domain. A job left in the login
# window's session by a launchctl that cannot name it, or waiting to respawn
# a program that is gone, appears there as `loginwindow/<pid>/<label>`.
arcen_loaded_jobs() {
  local target
  {
    while IFS= read -r target; do
      launchctl print "$target" >/dev/null 2>&1 && echo "$target"
    done < <(arcen_job_targets)
    launchctl dumpstate 2>/dev/null | awk -v labels="$ARCEN_AGENT_LABEL $ARCEN_LEGACY_AGENT_LABEL \
$ARCEN_SERVICE_LABEL $ARCEN_LEGACY_SERVICE_LABEL $ARCEN_LEGACY_TZ_HELPER_LABEL" '
      BEGIN { split(labels, list, " "); for (i in list) arcen[list[i]] = 1 }
      /^[^ \t]+ = \{$/ { n = split($1, part, "/"); if (n > 1 && (part[n] in arcen)) print $1 }'
  } | sort -u
  return 0
}

arcen_stop_service_and_agents() {
  local uid
  for uid in $(arcen_gui_uids); do
    [ "$uid" -eq 0 ] && ! arcen_root_gui_session && continue
    arcen_bootout "gui/$uid/$ARCEN_AGENT_LABEL"
    arcen_bootout "gui/$uid/$ARCEN_LEGACY_AGENT_LABEL"
  done
  arcen_bootout "$ARCEN_LOGINWINDOW_DOMAIN/$ARCEN_AGENT_LABEL"
  arcen_bootout "$ARCEN_LOGINWINDOW_DOMAIN/$ARCEN_LEGACY_AGENT_LABEL"
  arcen_bootout "system/$ARCEN_SERVICE_LABEL"
  arcen_bootout "system/$ARCEN_LEGACY_SERVICE_LABEL"
}

# Restarts the login window, which ends its launchd session and every job in
# it; the new session loads whatever /Library/LaunchAgents then holds. Only
# when nobody is signed in: there is nothing to lose then, and never otherwise.
# Only root's loginwindow is signalled (a signed-in user's runs as that user),
# and the question is asked again just before the signal, so a sign-in in
# between is not ended. Returns once the old loginwindow is gone (at most 10 s).
arcen_restart_login_window() {
  local old pid _
  arcen_nobody_signed_in || return 1
  old="$(pgrep -U 0 -x loginwindow 2>/dev/null | tr '\n' ' ')"
  [ -n "$old" ] || return 1
  arcen_nobody_signed_in || return 1
  for pid in $old; do kill "$pid" 2>/dev/null || true; done
  for pid in $old; do
    for _ in $(seq 1 20); do
      kill -0 "$pid" 2>/dev/null || break
      sleep 0.5
    done
  done
  return 0
}

# Stops every Arcen job in every domain, current and legacy.
arcen_stop_everything() {
  arcen_stop_service_and_agents
  arcen_bootout "system/$ARCEN_LEGACY_TZ_HELPER_LABEL"
  # A process launchd no longer supervises is still a process. Wait briefly,
  # then make sure: an old agent holding UDP 18444 is what made every new one
  # crash-loop on bind.
  local _ pid
  for _ in 1 2 3 4 5; do
    pgrep -f "$(arcen_process_pattern)" >/dev/null 2>&1 || return 0
    sleep 1
  done
  for pid in $(pgrep -f "$(arcen_process_pattern)" 2>/dev/null || true); do
    kill "$pid" >/dev/null 2>&1 || true
  done
  for _ in 1 2 3 4 5; do
    pgrep -f "$(arcen_process_pattern)" >/dev/null 2>&1 || return 0
    sleep 1
  done
  for pid in $(pgrep -f "$(arcen_process_pattern)" 2>/dev/null || true); do
    kill -9 "$pid" >/dev/null 2>&1 || true
  done
  for _ in 1 2 3; do
    pgrep -f "$(arcen_process_pattern)" >/dev/null 2>&1 || return 0
    sleep 1
  done
}

# Matches a process whose program *is* an Arcen binary, not one whose command
# line merely mentions it. Unanchored, `pkill -f` also killed the shell that
# ran the installer over SSH — its own command line named the Pier's path —
# and would take out an administrator's `tail` of a log the same way.
arcen_process_pattern() {
  printf '^(%s|%s)( |$)' "$ARCEN_AGENT_BIN" "$ARCEN_PIER_BIN"
}

# Whether anything is still bound to the Pier's port.
arcen_port_in_use() {
  /usr/sbin/lsof -nP -iUDP:"$ARCEN_PORT" >/dev/null 2>&1
}

# The SHA-256 of every file the package lays down, relative to /. The package
# build writes it into the scripts beside this file.
ARCEN_PAYLOAD_MANIFEST="payload.sha256"

# Prints every file of the payload that is not on disk as the package carries
# it, and fails if there is one. Installer's own word is not enough: it skips
# a bundle it is told to version-check when the copy on disk is newer, exits 0
# and writes this package's receipt anyway, so an older Pier installed over a
# newer one used to leave the newer one running and say it had rolled back.
arcen_payload_mismatches() {
  local manifest="$1" root="${2:-/}" out
  if [ ! -f "$manifest" ]; then
    echo "$manifest (the list of what this package installs) is missing"
    return 1
  fi
  out="$(cd "$root" && shasum -a 256 -c "$manifest" 2>/dev/null)" && return 0
  out="$(printf '%s\n' "$out" | sed -n 's|^\./|/|; s|: FAILED.*$||p')"
  [ -n "$out" ] || out="$manifest could not be checked"
  printf '%s\n' "$out"
  return 1
}


arcen_plutil_raw() {
  local key="$1"
  local file="$2"
  /usr/bin/plutil -extract "$key" raw -o - "$file" 2>/dev/null
}

arcen_valid_zone() {
  local zone="$1"
  case "$zone" in
    ""|/*|*..*|*//*|posix/*|*/posix/*|right/*|*/right/*) return 1 ;;
    *[!ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_+/-]*) return 1 ;;
  esac
  [ -f "/usr/share/zoneinfo/$zone" ]
}

arcen_current_system_timezone() {
  /usr/sbin/systemsetup -gettimezone 2>/dev/null | /usr/bin/sed 's/^Time Zone: //'
}

arcen_stop_legacy_timezone_helper() {
  arcen_bootout "system/$ARCEN_LEGACY_TZ_HELPER_LABEL"
  local _
  for _ in 1 2 3 4 5; do
    if ! pgrep -f "^$ARCEN_PIER_BIN timezone-helper( |$)" >/dev/null 2>&1; then
      return 0
    fi
    sleep 1
  done
  return 0
}

arcen_restore_legacy_timezone_journal() {
  [ -f "$ARCEN_LEGACY_TZ_JOURNAL" ] || return 0
  [ ! -L "$ARCEN_LEGACY_TZ_JOURNAL" ] || { arcen_log "refusing symlink legacy timezone journal" >&2; return 1; }
  local original target current
  original="$(arcen_plutil_raw original.iana "$ARCEN_LEGACY_TZ_JOURNAL" 2>/dev/null || true)"
  target="$(arcen_plutil_raw target.iana "$ARCEN_LEGACY_TZ_JOURNAL" 2>/dev/null || true)"
  [ -f "$ARCEN_LEGACY_TZ_JOURNAL" ] || return 0
  arcen_valid_zone "$original" || { arcen_log "legacy timezone journal has no usable original zone" >&2; return 1; }
  current="$(arcen_current_system_timezone || true)"
  if [ -n "$target" ] && [ -n "$current" ] && [ "$current" != "$target" ]; then
    rm -f "$ARCEN_LEGACY_TZ_JOURNAL"
    return 0
  fi
  /usr/sbin/systemsetup -settimezone "$original" >/dev/null || return 1
  rm -f "$ARCEN_LEGACY_TZ_JOURNAL"
}

arcen_microphone_driver_process_running() {
  pgrep -f 'ArcenMicrophone[.]driver' >/dev/null 2>&1
}

# Restarts Core Audio and returns once the new instance serves. With
# --expect-driver it also waits until Core Audio publishes the Arcen
# microphone device, which it does only after loading the HAL plug-ins.
#
# Returning while Core Audio was still restarting is the likeliest cause of a
# login-window agent that refused every session after an install until the Mac
# restarted: launchd started it at once, and every tap it created was then
# unknown to Core Audio ('!obj'), so it could not prove the mute.
arcen_restart_coreaudiod() {
  local old pid _
  old="$(pgrep -x coreaudiod 2>/dev/null | tr '\n' ' ')"
  # Under SIP, launchctl kickstart is not enough to evict AudioServerPlugIn
  # host processes. root may signal coreaudiod; launchd respawns it and reloads
  # the HAL driver set.
  /usr/bin/killall coreaudiod >/dev/null 2>&1 \
    || /bin/launchctl kickstart -k system/com.apple.audio.coreaudiod >/dev/null 2>&1 \
    || true
  # The signalled instance has to be gone first: right after the signal,
  # pgrep still finds it exiting.
  for pid in $old; do
    for _ in $(seq 1 20); do
      kill -0 "$pid" 2>/dev/null || break
      sleep 0.5
    done
  done
  # launchd starts it again on demand. A fresh process asks each time, so the
  # question itself never holds a connection opened mid-restart.
  if [ "${1:-}" = "--expect-driver" ] && [ -x "$ARCEN_PIER_BIN" ]; then
    for _ in $(seq 1 30); do
      "$ARCEN_PIER_BIN" core-audio-ready >/dev/null 2>&1 && return 0
      sleep 1
    done
    arcen_log "Core Audio did not publish the Arcen microphone within 30 s; continuing"
    return 0
  fi
  for _ in 1 2 3 4 5; do
    pgrep -x coreaudiod >/dev/null 2>&1 && return 0
    sleep 1
  done
  return 0
}
