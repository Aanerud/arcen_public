#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
# Copyright (C) 2026 TUTTIFRUTTI AS

set -euo pipefail

SCRIPT_DIRECTORY="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DEPLOY="$SCRIPT_DIRECTORY/deploy-pier.sh"
PREFLIGHT="$SCRIPT_DIRECTORY/deploy-pier-preflight.sh"
WORK="$SCRIPT_DIRECTORY/.deploy-pier-test-$$"
FAKE_BIN="$WORK/bin"
SSH_LOG="$WORK/ssh.log"
SYSTEMCTL_LOG="$WORK/systemctl.log"
RM_LOG="$WORK/rm.log"
UNIT_STATE="$WORK/unit.state"

cleanup() {
  rm -rf "$WORK"
}
trap cleanup EXIT
mkdir -p "$FAKE_BIN"

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

cat >"$FAKE_BIN/rsync" <<'EOF'
#!/usr/bin/env bash
# Read the file list, as rsync does, so the sender is not cut off.
cat >/dev/null
EOF
cat >"$FAKE_BIN/ssh" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$SSH_LOG"
# Runs the remote script here, against the fake commands, when asked.
if [[ "${ARCEN_TEST_RUN_REMOTE:-0}" == 1 ]]; then
  exec bash -c "${*: -1}"
fi
exit 0
EOF
cat >"$FAKE_BIN/systemctl" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$SYSTEMCTL_LOG"
case "$1" in
  show)
    if [[ -s "$UNIT_STATE" ]]; then
      read -r active pid <"$UNIT_STATE"
      printf 'LoadState=loaded\nActiveState=%s\nMainPID=%s\n' "$active" "$pid"
    else
      printf 'LoadState=not-found\nActiveState=inactive\nMainPID=0\n'
    fi
    ;;
  stop)
    if [[ "${ARCEN_TEST_STOP_STICKS:-0}" == 1 ]]; then
      exit 1
    fi
    printf 'inactive 0\n' >"$UNIT_STATE"
    ;;
esac
exit 0
EOF
cat >"$FAKE_BIN/rm" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$RM_LOG"
EOF
cat >"$FAKE_BIN/rmdir" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF
cat >"$FAKE_BIN/semodule" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF
cat >"$FAKE_BIN/sleep" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF
cat >"$FAKE_BIN/ss" <<'EOF'
#!/usr/bin/env bash
if [[ "$*" == *-lunp* ]]; then
  printf 'UNCONN 0 0 0.0.0.0:18444 0.0.0.0:* users:(("arcen-pier",pid=1,fd=2))\n'
fi
if [[ "${ARCEN_TEST_LEGACY_TCP:-0}" == 1 && "$*" == *-ltnp* ]]; then
  printf 'LISTEN 0 128 0.0.0.0:18443 0.0.0.0:* users:(("arcen-pier",pid=1,fd=1))\n'
fi
EOF
cat >"$FAKE_BIN/arcen-pier" <<'EOF'
#!/usr/bin/env bash
test "$1" = "validate-config"
EOF
chmod +x "$FAKE_BIN"/*
export SSH_LOG SYSTEMCTL_LOG RM_LOG UNIT_STATE

: >"$SSH_LOG"
PATH="$FAKE_BIN:$PATH" HOST=root@example KEY="$WORK/key" \
  bash "$DEPLOY" >"$WORK/default.out" 2>"$WORK/default.err"
if grep -q -- '--features' "$SSH_LOG"; then
  fail "deployment unexpectedly enabled extra Cargo features"
fi

: >"$SSH_LOG"
if PATH="$FAKE_BIN:$PATH" HOST=root@example KEY="$WORK/key" \
  bash "$DEPLOY" --unknown >"$WORK/unknown.out" 2>"$WORK/unknown.err"; then
  fail "unknown deployment argument was accepted"
fi
grep -q 'unknown argument: --unknown' "$WORK/unknown.err" ||
  fail "unknown deployment argument was not explained"
[[ ! -s "$SSH_LOG" ]] || fail "unknown argument reached SSH"

: >"$SYSTEMCTL_LOG"
PATH="$FAKE_BIN:$PATH" \
  bash "$PREFLIGHT" "$FAKE_BIN/arcen-pier" >"$WORK/valid.out" 2>"$WORK/valid.err"
grep -q '^is-active arcen-pier.service$' "$SYSTEMCTL_LOG" ||
  fail "preflight did not verify service health"

: >"$SYSTEMCTL_LOG"
if ARCEN_TEST_LEGACY_TCP=1 PATH="$FAKE_BIN:$PATH" \
  bash "$PREFLIGHT" "$FAKE_BIN/arcen-pier" \
    >"$WORK/legacy-tcp.out" 2>"$WORK/legacy-tcp.err"; then
  fail "preflight accepted a legacy WSS TCP listener"
fi
grep -q 'legacy WSS TCP port 18443 is still listening' "$WORK/legacy-tcp.err" ||
  fail "legacy WSS listener failure was not explained"

: >"$SSH_LOG"
PATH="$FAKE_BIN:$PATH" HOST=root@example KEY="$WORK/key" \
  bash "$DEPLOY" >"$WORK/install.out" 2>"$WORK/install.err"
grep -q 'install -m 0644 packaging/linux/arcen-pier.tmpfiles /etc/tmpfiles.d/arcen-pier.conf' \
  "$SSH_LOG" || fail "deployment did not install the tmpfiles rule"

: >"$SSH_LOG"
PATH="$FAKE_BIN:$PATH" HOST=root@example KEY="$WORK/key" \
  bash "$DEPLOY" --uninstall >"$WORK/uninstall.out" 2>"$WORK/uninstall.err"
for removed in /etc/tmpfiles.d/arcen-pier.conf /etc/logrotate.d/arcen-pier \
  /etc/systemd/system/arcen-pier.service /opt/arcen/bin/arcen-pier; do
  grep -qF "rm -f $removed" "$SSH_LOG" || fail "uninstall did not remove $removed"
done
grep -q 'systemctl stop arcen-pier.service' "$SSH_LOG" ||
  fail "uninstall did not stop the service"
if grep -qE 'rm -[a-z]*r[a-z]* .*/etc/arcen|cargo build' "$SSH_LOG"; then
  fail "uninstall removed configuration or built the Pier"
fi

# A running service that stops is disabled, then its files go.
printf 'active 4242\n' >"$UNIT_STATE"
: >"$SYSTEMCTL_LOG"
: >"$RM_LOG"
ARCEN_TEST_RUN_REMOTE=1 PATH="$FAKE_BIN:$PATH" HOST=root@example KEY="$WORK/key" \
  bash "$DEPLOY" --uninstall >"$WORK/stopped.out" 2>"$WORK/stopped.err" ||
  fail "uninstall of a service that stopped failed: $(cat "$WORK/stopped.err")"
grep -q '^stop arcen-pier.service$' "$SYSTEMCTL_LOG" || fail "the service was not stopped"
grep -qF -- '-f /opt/arcen/bin/arcen-pier' "$RM_LOG" ||
  fail "the stopped service's files were not removed"

# A service that does not stop keeps everything, and the uninstall fails.
printf 'active 4242\n' >"$UNIT_STATE"
: >"$SYSTEMCTL_LOG"
: >"$RM_LOG"
if ARCEN_TEST_RUN_REMOTE=1 ARCEN_TEST_STOP_STICKS=1 PATH="$FAKE_BIN:$PATH" \
  HOST=root@example KEY="$WORK/key" \
  bash "$DEPLOY" --uninstall >"$WORK/sticks.out" 2>"$WORK/sticks.err"; then
  fail "uninstall succeeded while the service still ran"
fi
[[ ! -s "$RM_LOG" ]] || fail "uninstall removed files while the service still ran"
grep -q 'still active (main process 4242); nothing was removed' "$WORK/sticks.err" ||
  fail "a service that did not stop was not explained"
if grep -q '^disable' "$SYSTEMCTL_LOG"; then
  fail "a service that did not stop was disabled"
fi

# An already uninstalled unit is not stopped again, and nothing fails.
rm -f "$UNIT_STATE"
: >"$SYSTEMCTL_LOG"
ARCEN_TEST_RUN_REMOTE=1 PATH="$FAKE_BIN:$PATH" HOST=root@example KEY="$WORK/key" \
  bash "$DEPLOY" --uninstall >"$WORK/absent.out" 2>"$WORK/absent.err" ||
  fail "uninstall of an absent unit failed: $(cat "$WORK/absent.err")"
if grep -qE '^(stop|disable)' "$SYSTEMCTL_LOG"; then
  fail "an absent unit was stopped or disabled"
fi

# Site configuration is kept on update unless replacement is asked for.
: >"$SSH_LOG"
PATH="$FAKE_BIN:$PATH" HOST=root@example KEY="$WORK/key" \
  bash "$DEPLOY" >"$WORK/update.out" 2>"$WORK/update.err"
grep -q 'REPLACE_CONFIG=0' "$SSH_LOG" || fail "an update replaces site configuration"
grep -q 'install_site_file packaging/linux/arcen-pier.json /etc/arcen/pier.json 0640' \
  "$SSH_LOG" || fail "pier.json is not installed only as site configuration"
grep -q 'install_site_file packaging/linux/arcen-xorg.conf /etc/arcen/xorg.conf 0644' \
  "$SSH_LOG" || fail "xorg.conf is not installed only as site configuration"
if grep -qE 'install -m [0-7]+ packaging/linux/arcen-(pier.json|xorg.conf)' "$SSH_LOG"; then
  fail "site configuration is installed unconditionally"
fi
: >"$SSH_LOG"
PATH="$FAKE_BIN:$PATH" HOST=root@example KEY="$WORK/key" \
  bash "$DEPLOY" --replace-config >"$WORK/replace.out" 2>"$WORK/replace.err"
grep -q 'REPLACE_CONFIG=1' "$SSH_LOG" || fail "--replace-config did not reach the host"
if PATH="$FAKE_BIN:$PATH" HOST=root@example KEY="$WORK/key" \
  bash "$DEPLOY" --uninstall --replace-config >"$WORK/both.out" 2>"$WORK/both.err"; then
  fail "--replace-config was accepted with --uninstall"
fi

echo "deploy-pier tests passed"
