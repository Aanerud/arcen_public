#!/bin/bash
# SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
# Copyright (C) 2026 TUTTIFRUTTI AS
# Removes Arcen Pier, the way an administrator expects: everything it
# installed, in every session, and then proof that nothing is left running.
#
#   sudo "/Applications/Arcen Pier.app/Contents/Resources/uninstall.sh" [--purge]
#
# By default the host identity, configuration and logs are kept, so a
# reinstall presents the same certificate every Deck already pinned. Deleting
# it is a security decision, made with --purge, which also removes the _arcen
# service account.
set -u

HERE="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=packaging/macos/pier/common.sh
. "$HERE/common.sh"

PURGE=""
for argument in "$@"; do
  case "$argument" in
    --purge) PURGE="yes" ;;
    -h|--help)
      sed -n '2,11p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *) echo "unknown argument: $argument" >&2; exit 2 ;;
  esac
done

if [ "$(id -u)" -ne 0 ]; then
  echo "run with sudo" >&2
  exit 1
fi


arcen_log "stopping the service and every session's agent"
arcen_stop_service_and_agents

arcen_log "reconciling legacy timezone helper state"
arcen_stop_legacy_timezone_helper
arcen_restore_legacy_timezone_journal || exit 1
arcen_stop_everything
arcen_log "if an Agent Helper was forcibly killed before restoring TZ, that TZ can remain only until that user logs out"

arcen_log "removing launchd definitions, PAM policy and log rotation"
rm -f "$ARCEN_SERVICE_PLIST" "$ARCEN_AGENT_PLIST" \
  "$ARCEN_LEGACY_SERVICE_PLIST" "$ARCEN_LEGACY_AGENT_PLIST" "$ARCEN_LEGACY_TZ_HELPER_PLIST" \
  "$ARCEN_PAM" "$ARCEN_NEWSYSLOG"
# Once more without the definitions: a session that started in between (a user
# signing in) loaded the agent from a plist that is now gone, and nothing can
# load it again.
arcen_stop_everything
# A launchctl that cannot address the login window's session leaves its agent
# loaded, and launchd restarts whatever is killed. With nobody signed in, a
# new login window ends that session and starts one without the agent.
if [ -n "$(arcen_loaded_jobs)" ] || pgrep -f "$(arcen_process_pattern)" >/dev/null 2>&1; then
  if arcen_restart_login_window; then
    arcen_log "nobody is logged in; restarted the login window to end its agent"
    arcen_stop_everything
  fi
fi
rm -f /tmp/arcen-pier.out.log /tmp/arcen-pier.err.log
rm -rf "$ARCEN_RUN" "$ARCEN_TZ_SOCKET_DIR"
rm -rf "$ARCEN_MICROPHONE_DRIVER"
arcen_restart_coreaudiod

if /usr/libexec/ApplicationFirewall/socketfilterfw --getglobalstate 2>/dev/null | grep -q "enabled"; then
  /usr/libexec/ApplicationFirewall/socketfilterfw --remove "$ARCEN_PIER_BIN" >/dev/null 2>&1 || true
fi

# Privacy approvals outlive the apps: a later install found them already
# switched on and looked as if it had granted them itself. tccutil only knows
# bundles Launch Services has registered, so this runs while the apps are
# still installed, in the system database and in every local user's own.
if [ -n "$PURGE" ]; then
  arcen_log "forgetting the privacy approvals given to Arcen"
  LSREGISTER=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
  for app in "$ARCEN_PIER_APP" "$ARCEN_AGENT_APP" "$ARCEN_LEGACY_AGENT_APP"; do
    [ -d "$app" ] && "$LSREGISTER" -f "$app" >/dev/null 2>&1 || true
  done
  for bundle in $ARCEN_TCC_BUNDLES; do
    /usr/bin/tccutil reset All "$bundle" >/dev/null 2>&1 || true
  done
  for user in $(dscl . -list /Users UniqueID | awk '$2 >= 500 { print $1 }'); do
    uid="$(id -u "$user" 2>/dev/null)" || continue
    for bundle in $ARCEN_TCC_BUNDLES; do
      /bin/launchctl asuser "$uid" /usr/bin/sudo -u "$user" /usr/bin/tccutil reset All "$bundle" \
        >/dev/null 2>&1 || true
    done
  done
fi

arcen_log "removing the applications"
# This script lives inside the Pier bundle. Removing the bundle while it runs
# is safe: bash already holds the file open.
rm -rf "$ARCEN_PIER_APP" "$ARCEN_AGENT_APP" \
  "$ARCEN_PIER_APP.prev" "$ARCEN_PIER_APP.prev2" \
  "$ARCEN_AGENT_APP.prev" "$ARCEN_AGENT_APP.prev2" \
  "$ARCEN_LEGACY_AGENT_APP" "$ARCEN_LEGACY_AGENT_APP.prev" "$ARCEN_LEGACY_AGENT_APP.prev2"
pkgutil --forget pier.arcen.tech >/dev/null 2>&1 || true

if [ -n "$PURGE" ]; then
  arcen_log "purging the host identity, configuration, logs and service account"
  rm -rf "$ARCEN_SUPPORT" "$(dirname "$ARCEN_LOGS")"
  if dscl . -read "/Users/$ARCEN_ACCOUNT" >/dev/null 2>&1; then
    dscl . -delete "/Users/$ARCEN_ACCOUNT" || arcen_log "could not delete user $ARCEN_ACCOUNT" >&2
  fi
  if dscl . -read "/Groups/$ARCEN_ACCOUNT" >/dev/null 2>&1; then
    dscl . -delete "/Groups/$ARCEN_ACCOUNT" || arcen_log "could not delete group $ARCEN_ACCOUNT" >&2
  fi
fi

# --- Check -------------------------------------------------------------------
LEFT=0
LOADED="$(arcen_loaded_jobs)"
if [ -n "$LOADED" ]; then
  arcen_log "still loaded in launchd:" >&2
  echo "$LOADED" >&2
  LEFT=1
fi
if pgrep -f "$(arcen_process_pattern)" >/dev/null 2>&1; then
  arcen_log "still running:" >&2
  pgrep -lf "$(arcen_process_pattern)" >&2
  LEFT=1
fi
if arcen_port_in_use; then
  arcen_log "something is still bound to UDP $ARCEN_PORT:" >&2
  /usr/sbin/lsof -nP -iUDP:"$ARCEN_PORT" >&2
  LEFT=1
fi
if arcen_microphone_driver_process_running; then
  arcen_log "Core Audio is still hosting the microphone driver:" >&2
  pgrep -lf 'ArcenMicrophone[.]driver' >&2
  LEFT=1
fi
for path in "$ARCEN_PIER_APP" "$ARCEN_AGENT_APP" "$ARCEN_LEGACY_AGENT_APP" \
  "$ARCEN_SERVICE_PLIST" "$ARCEN_LEGACY_TZ_HELPER_PLIST" "$ARCEN_AGENT_PLIST" \
  "$ARCEN_RUN" "$ARCEN_TZ_SOCKET_DIR" "$ARCEN_PAM" "$ARCEN_NEWSYSLOG" \
  "$ARCEN_MICROPHONE_DRIVER"; do
  if [ -e "$path" ]; then
    arcen_log "not removed: $path" >&2
    LEFT=1
  fi
done
if [ "$LEFT" -ne 0 ]; then
  arcen_log "removal is incomplete" >&2
  exit 1
fi

arcen_log "removed"
if [ -z "$PURGE" ]; then
  echo "Kept: $ARCEN_SUPPORT (host identity and configuration), $ARCEN_LOGS,"
  echo "      and the $ARCEN_ACCOUNT account. Run again with --purge to remove them."
fi
if [ -z "$PURGE" ]; then
  echo "Privacy approvals (Screen Recording, Accessibility) are kept too; --purge forgets them."
fi
exit 0
