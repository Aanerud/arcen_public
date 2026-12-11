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
ARCEN_LEGACY_OUT_LOG="/tmp/arcen-pier.out.log"
ARCEN_LEGACY_ERR_LOG="/tmp/arcen-pier.err.log"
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
ARCEN_SOCKETFILTERFW="/usr/libexec/ApplicationFirewall/socketfilterfw"
ARCEN_SUDO="/usr/bin/sudo"
ARCEN_STAT="/usr/bin/stat"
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


# Leaves a host whose installed files did not verify with nothing of them
# that can run, as uninstall.sh does but keeping the configuration, the
# identity, the logs and the applications (the operator's evidence):
# - the launchd definitions, current and earlier, so no job starts at the
#   next boot or login, and then every job is stopped again, in case a
#   session loaded the agent in between; if a job is still loaded (a
#   launchctl that cannot address the login window's session) and nobody is
#   signed in, the login window is restarted so KeepAlive cannot start the
#   unverified agent again there, and anything still loaded is reported;
# - the HAL driver, which coreaudiod (root) loads at its next start, and
#   Core Audio restarted without it, asking nothing of the payload;
# - the PAM policy and log rotation, which root reads. Without the policy
#   PAM falls back to `other`, which on macOS denies.
arcen_keep_stopped() {
  rm -f "$ARCEN_SERVICE_PLIST" "$ARCEN_AGENT_PLIST" \
    "$ARCEN_LEGACY_SERVICE_PLIST" "$ARCEN_LEGACY_AGENT_PLIST" "$ARCEN_LEGACY_TZ_HELPER_PLIST" \
    "$ARCEN_PAM" "$ARCEN_NEWSYSLOG"
  arcen_stop_everything
  # As uninstall.sh does: a new login window ends the session holding a job
  # launchctl could not boot out, and starts one without it.
  if [ -n "$(arcen_loaded_jobs)" ] || pgrep -f "$(arcen_process_pattern)" >/dev/null 2>&1; then
    if arcen_restart_login_window; then
      arcen_log "nobody is logged in; restarted the login window to end its agent"
      arcen_stop_everything
    fi
  fi
  local still
  still="$(arcen_loaded_jobs)"
  if [ -n "$still" ]; then
    arcen_log "warning: still loaded, and will run the files that did not verify until" \
      "they are stopped or the Mac restarts:" >&2
    printf '%s\n' "$still" | sed 's/^/    /' >&2
  fi
  rm -rf "$ARCEN_MICROPHONE_DRIVER"
  arcen_restart_coreaudiod
}

# --- A tree a person may once have owned ----------------------------------------
#
# Builds before the service account gave /Library/Application Support/Arcen,
# host key included, to whoever was at the console, and before packages the
# Pier ran as that person. Whatever they left there is untrusted when root
# repairs it: a link, a file with a second name elsewhere (a hard link to a
# system file), an ACL (macOS keeps ACLs across chown and an octal chmod, so
# an old owner's `everyone allow add_file,delete_child,file_inherit` would
# still let them add, remove and read), or a file they still hold open. So
# root never follows a link there (`chown -h`, `chmod -h`), makes each
# directory its own and strips its ACL before reading what is in it, refuses
# anything that is not a plain file with one name, strips every file's ACL,
# and gives every file a person owned a new inode, so a descriptor they kept
# writes only to the unlinked old one. Any refusal or failed change stops the
# install.

ARCEN_OPENSSL="/usr/bin/openssl"
# Most bytes a re-inode copies where it cannot clone (not APFS): above a
# rotated log's 20 MiB, far below anything that could fill a volume.
ARCEN_COPY_CAP_BYTES=$((64 * 1024 * 1024))
# Who the installer's own records must belong to.
ARCEN_ROOT_UID=0

# A file's own attributes, never those of what a link names (BSD stat
# without -L).
arcen_lstat() {
  "$ARCEN_STAT" -f "$1" "$2"
}

# A mode, set on PATH itself and never on what a link names.
arcen_set_mode() {
  chmod -h "$1" "$2"
}

# Removes every ACL entry from PATH itself.
arcen_strip_acl() {
  chmod -h -N "$1"
}

# Whether PATH itself carries an ACL entry (`ls -e` lists them as `N: ...`).
arcen_has_acl() {
  /bin/ls -lde "$1" 2>/dev/null | awk 'NR > 1 && /^ *[0-9]+: / { found = 1 } END { exit !found }'
}

arcen_account_uid() {
  id -u "$ARCEN_ACCOUNT" 2>/dev/null
}

# Whether PATH itself belongs to root or to the service account.
arcen_machine_owned() {
  local uid
  uid="$(arcen_lstat %u "$1")" || return 1
  [ "$uid" = 0 ] || [ "$uid" = "$(arcen_account_uid)" ]
}

# Makes DIR root's alone (root:wheel 700, no ACL), creating it if absent. A
# link or anything but a directory there is refused, never followed. DIR's
# parent must already be root's.
arcen_claim_dir() {
  local dir="$1"
  if [ -L "$dir" ] || { [ -e "$dir" ] && [ ! -d "$dir" ]; }; then
    arcen_log "refusing to continue: $dir is not a plain directory" >&2
    return 1
  fi
  [ -d "$dir" ] || mkdir -m 700 "$dir" || return 1
  chown -h root:wheel "$dir" && arcen_strip_acl "$dir" && arcen_set_mode 700 "$dir"
}

# arcen_claim_dir for DIR and then every directory under it, each claimed
# before what is in it is listed, so nobody can add to a level once it has
# been seen.
arcen_claim_tree() {
  local sub
  arcen_claim_dir "$1" || return 1
  while IFS= read -r -d '' sub; do
    arcen_claim_tree "$sub" || return 1
  done < <(find "$1" -mindepth 1 -maxdepth 1 -type d -print0)
}

# Refuses anything under DIR (claimed by now) that root must not follow or
# alias: a link, a device, pipe or socket, a file with more than one name, and
# a directory unless --directories is given.
arcen_refuse_unexpected_entries() {
  local dir="$1" found
  if [ "${2:-}" = "--directories" ]; then
    found="$(find "$dir" -mindepth 1 \( \( ! -type f ! -type d \) -o \( -type f -links +1 \) \) -print | head -5)"
  else
    found="$(find "$dir" -mindepth 1 \( ! -type f -o -links +1 \) -print | head -5)"
  fi
  [ -z "$found" ] && return 0
  arcen_log "refusing to continue: $dir holds entries the installer will not follow:" >&2
  printf '%s\n' "$found" | sed 's/^/    /' >&2
  return 1
}

# Gives FILE (a plain file with one name, in a directory root already owns)
# OWNER and MODE, and no ACL. A file a person owned (every file, while
# ARCEN_REINODE_ALL is set) is replaced by a copy with a new inode, so nobody
# who held the old one open can write the one in use.
arcen_take_file() {
  local file="$1" owner="$2" mode="$3" fresh size
  if [ -L "$file" ] || [ ! -f "$file" ] || [ "$(arcen_lstat %l "$file")" != 1 ]; then
    arcen_log "refusing to continue: $file is not a plain file with one name" >&2
    return 1
  fi
  arcen_strip_acl "$file" || return 1
  # On an exposed tree every file gets a new inode, a machine's too: an ACL
  # a person once had may have let them open it for writing.
  if [ -n "${ARCEN_REINODE_ALL:-}" ] || ! arcen_machine_owned "$file"; then
    # An APFS clone (`cp -c`) is a new inode that shares the old one's
    # blocks: no data is copied, so a planted sparse file of terabytes
    # costs nothing. Elsewhere the bytes are copied, up to a cap.
    fresh="$(mktemp "$file.arcen-XXXXXX")" || return 1
    rm -f "$fresh" || return 1
    if ! cp -c "$file" "$fresh" 2>/dev/null; then
      rm -f "$fresh"
      size="$(arcen_lstat %z "$file")" || return 1
      if [ "$size" -gt "$ARCEN_COPY_CAP_BYTES" ] 2>/dev/null; then
        arcen_log "refusing to continue: $file is $size bytes, more than the" \
          "$ARCEN_COPY_CAP_BYTES this installer copies; remove it and install again" >&2
        return 1
      fi
      if ! cat "$file" > "$fresh"; then
        rm -f "$fresh"
        return 1
      fi
    fi
    if ! mv -f "$fresh" "$file"; then
      rm -f "$fresh"
      return 1
    fi
  fi
  chown -h "$owner" "$file" && arcen_strip_acl "$file" && arcen_set_mode "$mode" "$file"
}

# Gives DIR, every directory under it, and (arcen_take_file) every file under
# it to OWNER, with DIR_MODE and FILE_MODE and no ACL. Run after
# arcen_claim_tree and arcen_refuse_unexpected_entries.
arcen_take_tree() {
  local dir="$1" owner="$2" dir_mode="$3" file_mode="$4" entry
  while IFS= read -r -d '' entry; do
    if [ -d "$entry" ] && [ ! -L "$entry" ]; then
      chown -h "$owner" "$entry" && arcen_strip_acl "$entry" \
        && arcen_set_mode "$dir_mode" "$entry" || return 1
    else
      arcen_take_file "$entry" "$owner" "$file_mode" || return 1
    fi
  done < <(find "$dir" -mindepth 1 -depth -print0)
  chown -h "$owner" "$dir" && arcen_strip_acl "$dir" && arcen_set_mode "$dir_mode" "$dir"
}

# --- Whether the host key could have been copied (#712, R5-04) -------------------
#
# The installer records the SubjectPublicKeyInfo SHA-256 of every key it
# creates or keeps in a file only root writes, outside the identity
# directory. A later install keeps a key only when the record matches it, or
# when the key was made after the record by the machine itself (an
# administrator's `new-host-cert --new-key`).
ARCEN_IDENTITY_RECORD="$ARCEN_SUPPORT/identity.spki-sha256"
# Written, before anything is re-owned, whenever the key may have been copied,
# and removed only once a new key is in use and recorded: a refused rekey
# must not let the next install, which finds a repaired tree, keep the key.
ARCEN_REKEY_REQUIRED="$ARCEN_SUPPORT/identity.rekey-required"

# Arcen 0.13.0 (2026-09-28T11:41:18Z), the first released package: it created
# the key as `_arcen` with mode 600. Only unreleased branch builds before it
# gave the key to the person at the console, or ran the Pier as them. Used
# only while there is no record, and only as a heuristic: a former owner can
# set a file's birth time.
ARCEN_PRIVATE_KEY_SINCE=1790595678

# The SubjectPublicKeyInfo SHA-256 of a private key file, hex.
arcen_spki_sha256() {
  local digest
  digest="$("$ARCEN_OPENSSL" pkey -in "$1" -pubout -outform DER 2>/dev/null \
    | "$ARCEN_OPENSSL" dgst -sha256 -r 2>/dev/null; exit "${PIPESTATUS[0]}")" || return 1
  digest="${digest%% *}"
  [ "${#digest}" = 64 ] || return 1
  printf '%s\n' "$digest"
}

# The recorded SPKI SHA-256, only from a plain file with one name that root
# owns and nobody else can change.
arcen_recorded_identity() {
  local record="$ARCEN_IDENTITY_RECORD"
  [ -f "$record" ] && [ ! -L "$record" ] || return 1
  [ "$(arcen_lstat %u "$record")" = "$ARCEN_ROOT_UID" ] || return 1
  [ "$(arcen_lstat %l "$record")" = 1 ] || return 1
  case "$(arcen_lstat %Lp "$record")" in *[2367]?|*[2367]) return 1 ;; esac
  ! arcen_has_acl "$record" || return 1
  head -n 1 "$record"
}

# Renames FILE over PATH, never into a directory a link names (BSD mv -h).
arcen_rename_over() {
  mv -fh "$1" "$2"
}

# Makes PATH (in a directory root already owns alone) a root-owned plain file
# holding LINE, atomically. Whatever else is there (a link, a directory, a
# file someone else owns) is removed first, never followed; the result is
# read back.
arcen_write_root_file() {
  local path="$1" line="$2" fresh
  if [ -L "$path" ] || { [ -e "$path" ] && { [ ! -f "$path" ] \
    || [ "$(arcen_lstat %u "$path")" != "$ARCEN_ROOT_UID" ]; }; }; then
    rm -rf "$path" || return 1
  fi
  fresh="$(mktemp "$path.XXXXXX")" || return 1
  if ! printf '%s\n' "$line" > "$fresh" || ! chown -h root:wheel "$fresh" \
    || ! arcen_set_mode 644 "$fresh" || ! arcen_rename_over "$fresh" "$path"; then
    rm -f "$fresh"
    return 1
  fi
  [ -f "$path" ] && [ ! -L "$path" ] && [ "$(head -n 1 "$path")" = "$line" ]
}

# Records the key now in use. ARCEN_SUPPORT must be root's alone.
arcen_record_identity() {
  local key="$ARCEN_TLS/host.key" digest
  [ -f "$key" ] || return 0
  digest="$(arcen_spki_sha256 "$key")" || return 1
  arcen_write_root_file "$ARCEN_IDENTITY_RECORD" "$digest"
}

# Remembers, before the evidence is repaired away, that the key must be
# replaced, and forgets any record of it. While the marker exists the tree is
# exposed, whatever state the key is in: only a rekey the installer itself
# completes (postinstall) or an administrator's explicit acceptance
# (arcen_accept_identity) removes it. While a marker exists, no install infers
# from the key's file, owner, SPKI or birth time that someone else replaced
# it. (Without a marker, arcen_identity_exposure still uses the 0.13.0
# birth-time heuristic once, for a machine-owned key with no record.)
arcen_require_rekey() {
  rm -rf "$ARCEN_IDENTITY_RECORD" || return 1
  [ -f "$ARCEN_REKEY_REQUIRED" ] && [ ! -L "$ARCEN_REKEY_REQUIRED" ] \
    && [ "$(arcen_lstat %u "$ARCEN_REKEY_REQUIRED")" = "$ARCEN_ROOT_UID" ] && return 0
  arcen_write_root_file "$ARCEN_REKEY_REQUIRED" "rekey required: $1"
}

# An administrator's explicit acceptance of the key now in tls, as root, after
# an install refused to replace it (an operator's own pair put in place by
# hand, say): records its SPKI and removes the requirement. Refused unless
# tls and the key are the machine's alone (root or _arcen, no ACL), the key
# is a plain file readable by its owner alone, and no transaction is in
# flight. Run it as documented in hosts/macos/PACKAGING.md.
arcen_accept_identity() {
  local key="$ARCEN_TLS/host.key" path leftover
  [ "$(id -u)" = "$ARCEN_ROOT_UID" ] || { arcen_log "run this as root" >&2; return 1; }
  for path in "$ARCEN_SUPPORT" "$ARCEN_TLS"; do
    if [ ! -d "$path" ] || [ -L "$path" ] || ! arcen_machine_only "$path" >/dev/null; then
      arcen_log "refusing: $path is not the machine's alone" >&2
      return 1
    fi
  done
  if [ ! -f "$key" ] || [ -L "$key" ] || ! arcen_machine_only "$key" >/dev/null \
    || [ "$(arcen_lstat %l "$key")" != 1 ]; then
    arcen_log "refusing: $key is not a plain file only root or $ARCEN_ACCOUNT owns, with no ACL" >&2
    return 1
  fi
  case "$(arcen_lstat %Lp "$key")" in
    *00) ;;
    *) arcen_log "refusing: $key must be readable by its owner alone (mode 600)" >&2; return 1 ;;
  esac
  leftover="$(find "$ARCEN_TLS" -mindepth 1 -maxdepth 1 \( -name .arcen-cert.transaction \
    -o -name '.arcen-cert.backup.*' -o -name '.*.staging' \) -print | head -1)"
  [ -z "$leftover" ] || { arcen_log "refusing: a transaction is in flight ($leftover)" >&2; return 1; }
  arcen_record_identity || return 1
  rm -rf "$ARCEN_REKEY_REQUIRED" || return 1
  arcen_log "accepted the key in $ARCEN_TLS as this host's identity"
}

# Removes everything in the identity directory but the pair and its pins: a
# transaction journal, its backups, staging files and the lock. A former
# owner could have planted a journal and backups that the next provisioning
# run would "recover" into the key it then keeps. The directory must be
# claimed and checked (arcen_claim_tree, arcen_refuse_unexpected_entries).
arcen_purge_identity_leftovers() {
  local file
  while IFS= read -r -d '' file; do
    case "${file##*/}" in
      host.key|host.crt|host.cert-sha256|host.spki-sha256|host.generated-by-arcen) ;;
      *) rm -f "$file" || return 1 ;;
    esac
  done < <(find "$ARCEN_TLS" -mindepth 1 -maxdepth 1 -print0)
}

# Whether PATH itself is a machine's: root's or the service account's, with
# no ACL. Prints why not.
arcen_machine_only() {
  if ! arcen_machine_owned "$1"; then
    echo "$1 belonged to the account with uid $(arcen_lstat %u "$1")"
    return 1
  fi
  if arcen_has_acl "$1"; then
    echo "$1 carried an access control list"
    return 1
  fi
}

# Prints why the host key on disk may have been copied by a person, and
# nothing when it cannot have been. Read before anything is re-owned: the
# repair erases the evidence.
arcen_identity_exposure() {
  local key="$ARCEN_TLS/host.key" path entry mode born recorded actual
  # The tree first, with or without a key: a person who could write it could
  # have planted a transaction for provisioning to "recover".
  for path in "$ARCEN_SUPPORT" "$ARCEN_TLS"; do
    [ -e "$path" ] || [ -L "$path" ] || continue
    arcen_machine_only "$path" || return 0
  done
  if [ -L "$ARCEN_TLS" ]; then
    echo "$ARCEN_TLS is a link"
    return 0
  fi
  if [ -d "$ARCEN_TLS" ]; then
    while IFS= read -r -d '' entry; do
      arcen_machine_only "$entry" || return 0
    done < <(find "$ARCEN_TLS" -mindepth 1 -print0)
  fi
  if [ -e "$ARCEN_REKEY_REQUIRED" ] || [ -L "$ARCEN_REKEY_REQUIRED" ]; then
    echo "an earlier install found the key could have been copied and has not yet replaced it"
    return 0
  fi
  [ -e "$key" ] || [ -L "$key" ] || return 0
  if [ -L "$key" ] || [ ! -f "$key" ]; then
    echo "$key is not a plain file"
    return 0
  fi
  mode="$(arcen_lstat %Lp "$key")"
  case "$mode" in
    *[4567]) echo "$key was readable by every account"; return 0 ;;
  esac
  if recorded="$(arcen_recorded_identity)"; then
    actual="$(arcen_spki_sha256 "$key")" || { echo "$key could not be read as a key"; return 0; }
    [ "$actual" = "$recorded" ] && return 0
    born="$(arcen_lstat %B "$key")"
    case "$born" in
      ""|*[!0-9]*) ;;
      *) [ "$born" -gt "$(arcen_lstat %m "$ARCEN_IDENTITY_RECORD")" ] && return 0 ;;
    esac
    echo "$key is not the key this installer recorded"
    return 0
  fi
  born="$(arcen_lstat %B "$key")"
  case "$born" in
    ""|*[!0-9]*) echo "when $key was created could not be read" ;;
    *) [ "$born" -ge "$ARCEN_PRIVATE_KEY_SINCE" ] \
      || echo "$key was created before Arcen 0.13.0, the first released package; an earlier build let the person at the console read it" ;;
  esac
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
