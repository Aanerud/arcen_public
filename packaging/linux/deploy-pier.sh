#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
# Copyright (C) 2026 TUTTIFRUTTI AS
# Deploy Arcen Pier (Linux) to a workstation host over SSH.
#
# Builds on the target box (needs its GPU + NVENC), installs the binaries under
# /opt/arcen/bin/, prepares TLS, and
# installs the arcen-pier systemd unit and starts QUIC on UDP 18444.
#
# Usage: HOST=root@<your-pier-host> packaging/linux/deploy-pier.sh
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: HOST=user@ip packaging/linux/deploy-pier.sh [--replace-config | --uninstall]

      --replace-config       Replace an existing /etc/arcen/pier.json and
                             /etc/arcen/xorg.conf with the packaged defaults,
                             after a copy of each that keeps owner and mode.
                             Without it, existing files are kept.
      --uninstall            Stop the service, prove it stopped, and remove
                             what this script installed (binaries, unit,
                             logrotate and tmpfiles rules, notices, SELinux
                             module). /etc/arcen, /var/lib/arcen and
                             /var/log/arcen are kept. A service that does not
                             stop refuses the uninstall with nothing removed.
  -h, --help                 Show this help.
EOF
}

UNINSTALL=0
REPLACE_CONFIG=0
while (($#)); do
  case "$1" in
    -h | --help)
      usage
      exit 0
      ;;
    --uninstall)
      UNINSTALL=1
      ;;
    --replace-config)
      REPLACE_CONFIG=1
      ;;
    *)
      echo "deploy-pier.sh: unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
  shift
done

if ((UNINSTALL && REPLACE_CONFIG)); then
  echo "deploy-pier.sh: --replace-config does not apply to --uninstall" >&2
  usage >&2
  exit 2
fi

HOST="${HOST:?set HOST=user@ip}"
KEY="${KEY:-$HOME/.ssh/id_ecdsa}"
REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
SSH="ssh -i $KEY -o BatchMode=yes"

if ((UNINSTALL)); then
  echo "==> uninstall Arcen Pier from $HOST (configuration, state and logs kept)"
  $SSH "$HOST" 'set -e
    # Nothing is removed until the service is proven stopped: a running
    # Pier would keep serving from files and a unit that are gone.
    pier_state() {
      systemctl show arcen-pier.service -p LoadState -p ActiveState -p MainPID
    }
    state_value() {
      printf "%s\n" "$state" | sed -n "s/^$1=//p"
    }
    if ! state="$(pier_state)"; then
      echo "Cannot read arcen-pier.service from systemd; nothing was removed." >&2
      exit 1
    fi
    if [ "$(state_value LoadState)" != not-found ] ||
       [ "$(state_value ActiveState)" != inactive ] ||
       [ "$(state_value MainPID)" != 0 ]; then
      systemctl stop arcen-pier.service ||
        echo "warning: systemctl stop arcen-pier.service failed" >&2
      if ! state="$(pier_state)"; then
        echo "Cannot read arcen-pier.service from systemd; nothing was removed." >&2
        exit 1
      fi
      case "$(state_value ActiveState)" in
        inactive | failed) stopped=1 ;;
        *) stopped=0 ;;
      esac
      if [ "$stopped" != 1 ] || [ "$(state_value MainPID)" != 0 ]; then
        echo "arcen-pier.service is still $(state_value ActiveState) (main process $(state_value MainPID)); nothing was removed." >&2
        echo "Stop it (systemctl stop arcen-pier.service; journalctl -u arcen-pier.service says why it did not) and run the uninstall again." >&2
        exit 1
      fi
      if [ -e /etc/systemd/system/arcen-pier.service ]; then
        systemctl disable arcen-pier.service
      fi
    fi
    rm -f /etc/systemd/system/arcen-pier.service
    rm -f /etc/logrotate.d/arcen-pier
    rm -f /etc/tmpfiles.d/arcen-pier.conf
    rm -f /opt/arcen/bin/arcen-pier /opt/arcen/bin/arcen-new-host-cert
    rm -f /usr/share/doc/arcen/THIRD_PARTY_NOTICES.md
    if [ -e /sys/fs/selinux/enforce ] && semodule -l | grep -qx arcen; then
      semodule -r arcen
    fi
    rm -f /usr/share/arcen/selinux/arcen.cil
    rmdir /opt/arcen/bin /opt/arcen /usr/share/doc/arcen /usr/share/arcen/selinux /usr/share/arcen 2>/dev/null || true
    systemctl daemon-reload'
  echo "==> done. Arcen Pier removed from $HOST"
  exit 0
fi

echo "==> rsync source → $HOST:/root/arcen/"
# Only the git source allowlist (tracked files and new files git does not
# ignore) is copied; ignored local material stays on this machine.
git -C "$REPO" ls-files -co --exclude-standard |
  rsync -az -e "$SSH" --files-from=- "$REPO/" "$HOST:/root/arcen/"

echo "==> build fused Pier on $HOST"
$SSH "$HOST" 'export PATH=$HOME/.cargo/bin:$PATH; cd /root/arcen &&
  command -v c++ >/dev/null &&
  c++ --version &&
  command -v nasm >/dev/null &&
  nasm -v &&
  command -v readelf >/dev/null &&
  bash scripts/verify-opusic-source.sh &&
  cargo build --locked --release -p arcen-pier-linux &&
  bash scripts/verify-openh264-assembly.sh target/release &&
  pier_dynamic="$(readelf -d target/release/arcen-pier)" &&
  ! printf "%s\n" "$pier_dynamic" | grep -F "Shared library: [libopus.so" &&
  ! printf "%s\n" "$pier_dynamic" | grep -Ei "Shared library: \[(lib)?openh264" &&
  ! find target/release -maxdepth 2 -type f \
     \( -iname "libopenh264*.so*" -o -iname "libopenh264*.a" -o -iname "openh264*.dll" \) \
    -print -quit | grep -q . &&
  python3 scripts/verify_quic_product_binary.py target/release/arcen-pier &&
  target/release/arcen-pier validate-config --config packaging/linux/arcen-pier.json'

echo "==> install binaries + TLS helper + logging policy + unit"
$SSH "$HOST" 'set -e; cd /root/arcen; REPLACE_CONFIG='"$REPLACE_CONFIG"'
  mkdir -p /opt/arcen/bin /usr/share/doc/arcen /etc/arcen
  command -v openssl >/dev/null
  command -v flock >/dev/null
  if [ -s /etc/arcen/host.crt ] &&
     ! openssl x509 -in /etc/arcen/host.crt -noout -ext subjectAltName 2>/dev/null |
       grep -Eq "DNS:|IP Address:"; then
    echo "Existing certificate has no DNS/IP SAN and cannot start this Pier release." >&2
    echo "Enterprise: replace it with a SAN-bearing CA-issued pair before upgrade." >&2
    echo "Legacy Arcen SMB same-key renewal:" >&2
    echo "  packaging/linux/new-host-cert.sh --renew --adopt-legacy --directory /etc/arcen" >&2
    exit 1
  fi
  # A kept site configuration must suit this build before anything changes.
  if [ "$REPLACE_CONFIG" != 1 ] && [ -e /etc/arcen/pier.json ] &&
     ! target/release/arcen-pier validate-config --config /etc/arcen/pier.json; then
    echo "The kept /etc/arcen/pier.json does not validate with this build; nothing was installed." >&2
    echo "Fix it, migrate it with the Linux installer, or pass --replace-config." >&2
    exit 1
  fi
  # Site configuration: defaults only on a first install or on request,
  # after a copy that keeps its owner and mode.
  install_site_file() {
    if [ -e "$2" ] && [ "$REPLACE_CONFIG" != 1 ]; then
      echo "kept existing $2"
      return
    fi
    if [ -e "$2" ]; then
      backup="$2.before-deploy-$(date +%Y%m%d%H%M%S)"
      cp -p "$2" "$backup"
      echo "replaced $2; previous copy: $backup"
    fi
    install -m "$3" "$1" "$2"
  }
  install -m 0755 target/release/arcen-pier /opt/arcen/bin/arcen-pier
  install -m 0755 packaging/linux/new-host-cert.sh /opt/arcen/bin/arcen-new-host-cert
  /opt/arcen/bin/arcen-new-host-cert --directory /etc/arcen
  # Persistent single-head NVIDIA Xorg template for the dedicated-Xorg session model.
  mkdir -p /var/log/arcen
  install -d -m 0700 /var/lib/arcen/support
  chmod 0750 /var/log/arcen
  install_site_file packaging/linux/arcen-xorg.conf /etc/arcen/xorg.conf 0644
  install_site_file packaging/linux/arcen-pier.json /etc/arcen/pier.json 0640
  rm -f /etc/arcen/logging.json
  /opt/arcen/bin/arcen-pier validate-config --config /etc/arcen/pier.json
  install -m 0644 packaging/linux/arcen-pier.logrotate /etc/logrotate.d/arcen-pier
  install -m 0644 packaging/linux/arcen-pier.tmpfiles /etc/tmpfiles.d/arcen-pier.conf
  install -m 0644 packaging/linux/arcen-pier.service /etc/systemd/system/arcen-pier.service
  install -m 0644 legal/THIRD_PARTY_NOTICES.md /usr/share/doc/arcen/THIRD_PARTY_NOTICES.md
  # SELinux hosts: the launcher may enter the user'"'"'s PAM context only with
  # Arcen'"'"'s policy module (docs/security/linux-selinux.md).
  if [ -e /sys/fs/selinux/enforce ]; then
    install -d -m 0755 /usr/share/arcen/selinux
    install -m 0644 packaging/linux/selinux/arcen.cil /usr/share/arcen/selinux/arcen.cil
    semodule -i /usr/share/arcen/selinux/arcen.cil
    semodule -l | grep -qx arcen
  fi
  command -v logrotate >/dev/null
  logrotate --debug /etc/logrotate.d/arcen-pier >/dev/null
  systemctl daemon-reload
  systemctl enable arcen-pier.service
  systemctl restart arcen-pier.service
  bash packaging/linux/deploy-pier-preflight.sh /opt/arcen/bin/arcen-pier'

echo "==> done. Arcen Pier live on $HOST (QUIC 18444/udp)"
