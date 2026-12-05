#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
# Copyright (C) 2026 TUTTIFRUTTI AS
# Builds the macOS Pier installer package.
#
# Usage:
#   packaging/macos/build-pier-pkg.sh [--identity "Developer ID Application: ..."]
#                                     [--installer-identity "Developer ID Installer: ..."]
#                                     [--with-virtual-hid --provisioning-profile FILE]
#
# Produces `dist/macos/ArcenPier-<version>.pkg`, meant to be opened with
# Installer.app on the Mac it installs. The command-line `installer` is refused
# unless ARCEN_ALLOW_COMMAND_LINE_INSTALL=1 is set; see pier/distribution.xml.
#
# What it installs
# ----------------
# Two processes, the same split the Linux and Windows Piers use:
#
# * the network service, a LaunchDaemon running as the unprivileged `_arcen`
#   account from boot. It owns UDP 18444, the TLS key and admission, and has
#   no desktop. It is why the host stays reachable when nobody is logged in
#   and when users switch.
# * the desktop agent, a LaunchAgent that launchd starts in every graphical
#   session as that session's user. It captures, injects input, reads the
#   pasteboard and taps audio — the things macOS only allows inside a session
#   and only grants to a bundle identity — and holds no key and no port.
#
# The service hands each admitted Deck to the agent of the session on the
# console over a local socket and relays the stream.
#
# The install scripts live in packaging/macos/pier/ as ordinary files so they
# can be read, linted and tested; nothing here is generated from a heredoc.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"
OUT="${ARCEN_MACOS_OUT:-$REPO/dist/macos}"
SCRATCH="${ARCEN_BUILD_SCRATCH:-$REPO/.arcen-build}/macos-pkg.$$"
rm -rf "$SCRATCH"
mkdir -p "$SCRATCH"
APP="$OUT/Arcen Pier.app"
IDENTITY=""
INSTALLER_IDENTITY=""
NOTARY_PROFILE=""
PROVISIONING_PROFILE=""
WITH_VIRTUAL_HID=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --identity) shift; IDENTITY="${1:-}" ;;
    --installer-identity) shift; INSTALLER_IDENTITY="${1:-}" ;;
    --notary-profile) shift; NOTARY_PROFILE="${1:-}" ;;
    --provisioning-profile) shift; PROVISIONING_PROFILE="${1:-}" ;;
    --with-virtual-hid) WITH_VIRTUAL_HID=1 ;;
    *) echo "error: unknown argument: $1" >&2; exit 2 ;;
  esac
  shift
done

VERSION="$(awk -F'"' '/^version = /{print $2; exit}' "$REPO/Cargo.toml")"
[[ -n "$VERSION" ]] || { echo "error: could not read the workspace version" >&2; exit 1; }

echo "==> building the Pier application bundle"
APP_ARGS=()
[[ -n "$IDENTITY" ]] && APP_ARGS+=(--identity "$IDENTITY")
# Not passed down: the applications are notarized below, after this script
# has added their resources and re-sealed them. A ticket for the bundle the
# app script produced would not match the one that ships.
(( WITH_VIRTUAL_HID )) && APP_ARGS+=(--with-virtual-hid)
[[ -n "$PROVISIONING_PROFILE" ]] && APP_ARGS+=(--provisioning-profile "$PROVISIONING_PROFILE")
# bash 3.2 is the newest bash macOS ships, and there `"${arr[@]}"` on an empty
# array is an unbound-variable error under `set -u`. An unsigned build passes
# no arguments, so the default invocation is exactly the case that fails.
ARCEN_MACOS_OUT="$OUT" ARCEN_BUILD_SCRATCH="${ARCEN_BUILD_SCRATCH:-$REPO/.arcen-build}" "$HERE/build-pier-app.sh" ${APP_ARGS[@]+"${APP_ARGS[@]}"}
[[ -d "$APP" ]] || { echo "error: $APP was not produced" >&2; exit 1; }

ROOT="$SCRATCH/root"
SCRIPTS="$SCRATCH/scripts"
mkdir -p "$ROOT" "$SCRIPTS"
trap 'rm -rf "$ROOT" "$SCRIPTS"' EXIT
PIER_SCRIPTS="$HERE/pier"
for file in common.sh preinstall postinstall uninstall.sh newsyslog.conf \
            distribution.xml welcome.html conclusion.html; do
  [[ -f "$PIER_SCRIPTS/$file" ]] || { echo "error: missing $PIER_SCRIPTS/$file" >&2; exit 1; }
done
for file in common.sh preinstall postinstall uninstall.sh; do
  bash -n "$PIER_SCRIPTS/$file" || { echo "error: $file does not parse" >&2; exit 1; }
done

mkdir -p "$ROOT/Applications" "$ROOT/Library/PrivilegedHelperTools" \
  "$ROOT/Library/LaunchAgents" "$ROOT/Library/LaunchDaemons" \
  "$ROOT/Library/Audio/Plug-Ins/HAL/ArcenMicrophone.driver/Contents/MacOS" \
  "$ROOT/private/etc/pam.d" "$ROOT/private/etc/newsyslog.d"
# COPYFILE_DISABLE stops macOS writing AppleDouble "._" sidecars for extended
# attributes. Without it the package installs a shadow file beside every real
# one, which is visible to anyone who looks and is the kind of detail that
# makes an installer look unfinished.
COPYFILE_DISABLE=1 cp -R "$APP" "$ROOT/Applications/"
# The helper is its own bundle, not nested in the Pier, so TCC credits the
# helper's identity instead of walking up to a container. It is a background
# component, so it goes with the other privileged helpers, not /Applications.
COPYFILE_DISABLE=1 cp -R "$OUT/Arcen Agent Helper.app" "$ROOT/Library/PrivilegedHelperTools/"

# Build and stage the HAL input driver. It is a CFPlugIn bundle loaded by coreaudiod.
echo "==> cargo build --locked --release -p arcen-microphone-driver"
( cd "$REPO" && cargo build --locked --release -p arcen-microphone-driver )
DRIVER_SRC="$REPO/hosts/macos/microphone-driver/ArcenMicrophone.driver"
DRIVER_DST="$ROOT/Library/Audio/Plug-Ins/HAL/ArcenMicrophone.driver"
COPYFILE_DISABLE=1 cp -R "$DRIVER_SRC/Contents" "$DRIVER_DST/"
TARGET_DIR="${CARGO_TARGET_DIR:-$REPO/target}"
cp "$TARGET_DIR/release/libarcen_microphone_driver.dylib" "$DRIVER_DST/Contents/MacOS/ArcenMicrophone"
chmod 755 "$DRIVER_DST/Contents/MacOS/ArcenMicrophone"
chmod 644 "$DRIVER_DST/Contents/Info.plist"
# The driver's Info.plist is a source file, not generated like the two apps'.
# A version that lags the package's would put two versions in one receipt.
for key in CFBundleShortVersionString CFBundleVersion; do
  DRIVER_VERSION="$(plutil -extract "$key" raw "$DRIVER_DST/Contents/Info.plist")"
  [[ "$DRIVER_VERSION" == "$VERSION" ]] || {
    echo "error: $DRIVER_SRC/Contents/Info.plist has $key $DRIVER_VERSION, the workspace is $VERSION" >&2
    exit 1
  }
done

cp "$HERE/pam/arcen" "$ROOT/private/etc/pam.d/arcen"
chmod 644 "$ROOT/private/etc/pam.d/arcen"
cp "$PIER_SCRIPTS/newsyslog.conf" "$ROOT/private/etc/newsyslog.d/pier.arcen.tech.conf"
chmod 644 "$ROOT/private/etc/newsyslog.d/pier.arcen.tech.conf"

# The launchd definitions come from the binary being packaged, rendered by the
# same code its tests check. A copy typed into this script is how a label, a
# path or an argument drifts from what the program expects.
PIER_BIN="$APP/Contents/MacOS/arcen-pier-macos"
"$PIER_BIN" launchd-plist daemon > "$ROOT/Library/LaunchDaemons/pier.arcen.tech.service.plist"
"$PIER_BIN" launchd-plist agent > "$ROOT/Library/LaunchAgents/pier.arcen.tech.agent.plist"
for plist in "$ROOT/Library/LaunchDaemons/pier.arcen.tech.service.plist" \
             "$ROOT/Library/LaunchAgents/pier.arcen.tech.agent.plist"; do
  plutil -lint "$plist" >/dev/null || { echo "error: $plist is malformed" >&2; exit 1; }
  chmod 644 "$plist"
done

cp "$PIER_SCRIPTS/common.sh" "$PIER_SCRIPTS/preinstall" "$PIER_SCRIPTS/postinstall" "$SCRIPTS/"
chmod 755 "$SCRIPTS/preinstall" "$SCRIPTS/postinstall"
chmod 644 "$SCRIPTS/common.sh"

# One source of truth for the shipped configuration: the template file, copied
# into the bundle, which postinstall installs only when none exists.
CONFIG_TEMPLATE="$HERE/arcen-pier.json"
[[ -f "$CONFIG_TEMPLATE" ]] || { echo "missing configuration template: $CONFIG_TEMPLATE" >&2; exit 1; }
RESOURCES="$ROOT/Applications/Arcen Pier.app/Contents/Resources"
mkdir -p "$RESOURCES"
plutil -convert xml1 -o /dev/null "$CONFIG_TEMPLATE" || { echo "error: $CONFIG_TEMPLATE is not JSON" >&2; exit 1; }
cp "$CONFIG_TEMPLATE" "$RESOURCES/pier.json"
chmod 644 "$RESOURCES/pier.json"

# The uninstaller ships inside the bundle so it cannot go missing.
cp "$PIER_SCRIPTS/uninstall.sh" "$PIER_SCRIPTS/common.sh" "$RESOURCES/"
chmod 755 "$RESOURCES/uninstall.sh"
chmod 644 "$RESOURCES/common.sh"

# Anything shipping in a release artefact carries its notices. The app build
# put them in the bundle; refuse a payload whose copies are missing or differ
# from the source being packaged.
for notice in LICENSE LICENSE-EXCEPTION.md NOTICE TRADEMARKS.md legal/THIRD_PARTY_NOTICES.md; do
  cmp -s "$REPO/$notice" "$RESOURCES/$(basename "$notice")" || {
    echo "error: the payload's $(basename "$notice") is missing or differs from $notice" >&2
    exit 1
  }
done

# Strip extended attributes before sealing. `pkgbuild` encodes any xattr it
# finds as an AppleDouble entry in the payload, so a tree carrying quarantine
# or Finder metadata produces a "._" companion for every file. Clearing them
# first is what removes the companions; deleting the companions afterwards
# does not, because they are generated at packaging time rather than copied.
# It cannot clear `com.apple.provenance`, which macOS 26 puts on every file
# this build writes; strip_appledouble.py drops those companions after
# pkgbuild.
#
# This runs before signing, because the seal has to cover the tree as it will
# actually ship.
xattr -cr "$ROOT" 2>/dev/null || true

# Re-sign the bundle: adding the uninstaller after signing broke the seal.
if [[ -n "$IDENTITY" ]]; then
  codesign --force --options runtime --timestamp --identifier pier.arcen.tech.agent \
    --sign "$IDENTITY" "$ROOT/Library/PrivilegedHelperTools/Arcen Agent Helper.app"
  codesign --force --options runtime --timestamp --identifier tech.arcen.microphone.driver \
    --sign "$IDENTITY" "$ROOT/Library/Audio/Plug-Ins/HAL/ArcenMicrophone.driver"
  # The Pier's entitlements and embedded profile were set by the app build.
  # Re-sealing without preserving them strips the entitlement, and the
  # profile left behind no longer matches the signature.
  codesign --force --options runtime --timestamp --identifier pier.arcen.tech \
    --preserve-metadata=entitlements \
    --sign "$IDENTITY" "$ROOT/Applications/Arcen Pier.app"
fi

# Notarize the applications exactly as they will ship. Stapled, so a Mac with
# no route to Apple can still verify them. This is not ceremony: macOS honours
# a restricted entitlement such as virtual HID only on notarized Developer ID
# code, and refuses it with nothing more than "failed MACF" otherwise.
if [[ -n "$NOTARY_PROFILE" ]]; then
  [[ -n "$IDENTITY" ]] || { echo "error: notarization requires --identity" >&2; exit 2; }
  NOTARY_DIR="$SCRATCH/notary"
  rm -rf "$NOTARY_DIR"
  mkdir -p "$NOTARY_DIR"
  NOTARY_ZIP="$NOTARY_DIR/ArcenPierApps.zip"
  # Both bundles in one submission, wherever the payload puts them.
  mkdir "$NOTARY_DIR/apps"
  ditto "$ROOT/Applications/Arcen Pier.app" "$NOTARY_DIR/apps/Arcen Pier.app"
  ditto "$ROOT/Library/PrivilegedHelperTools/Arcen Agent Helper.app" \
    "$NOTARY_DIR/apps/Arcen Agent Helper.app"
  ditto -c -k --keepParent "$NOTARY_DIR/apps" "$NOTARY_ZIP"
  echo "==> notarizing the applications (this waits for Apple)"
  xcrun notarytool submit "$NOTARY_ZIP" --keychain-profile "$NOTARY_PROFILE" --wait
  for app in "$ROOT/Applications/Arcen Pier.app" "$ROOT/Library/PrivilegedHelperTools/Arcen Agent Helper.app"; do
    xcrun stapler staple "$app"
    spctl --assess --type exec -vv "$app" 2>&1 | sed 's/^/    /'
  done
  rm -rf "$NOTARY_DIR"
fi

mkdir -p "$OUT"
PKG="$OUT/ArcenPier-$VERSION.pkg"
rm -f "$PKG"

find "$ROOT" -name '.DS_Store' -delete

# How Installer treats each bundle. By default it is relocatable: Installer
# looks for an existing copy with the same identifier anywhere on the disk and
# "upgrades" that instead, and a renamed backup such as "Arcen Pier.app.prev"
# is exactly such a copy. And by default it is version-checked: Installer
# skips it when the copy on disk is newer, so an older package installed to
# roll back exits 0, writes the older receipt, and leaves the newer Pier
# running. Both are turned off; every bundle replaces whatever is on disk.
COMPONENTS="$SCRIPTS.components.plist"
pkgbuild --analyze --root "$ROOT" "$COMPONENTS" >/dev/null
python3 "$HERE/installer_bundles.py" pin "$COMPONENTS"
trap 'rm -rf "$ROOT" "$SCRIPTS" "$COMPONENTS"' EXIT

# What postinstall checks is on disk once Installer is done: every payload
# file, after signing, notarization and stapling, exactly as it ships.
( cd "$ROOT" && find . -type f -print0 | LC_ALL=C sort -z | xargs -0 shasum -a 256 ) \
  > "$SCRIPTS/payload.sha256"
chmod 644 "$SCRIPTS/payload.sha256"
[[ -s "$SCRIPTS/payload.sha256" ]] || { echo "error: the payload manifest is empty" >&2; exit 1; }

echo "==> building $PKG"
PRODUCT="$SCRATCH/product"
rm -rf "$PRODUCT"
mkdir -p "$PRODUCT"
trap 'rm -rf "$ROOT" "$SCRIPTS" "$COMPONENTS" "$PRODUCT"' EXIT
COMPONENT_PKG="pier.arcen.tech.pkg"
pkgbuild \
  --root "$ROOT" \
  --component-plist "$COMPONENTS" \
  --scripts "$SCRIPTS" \
  --identifier pier.arcen.tech \
  --version "$VERSION" \
  --install-location / \
  --ownership recommended \
  "$PRODUCT/$COMPONENT_PKG" >/dev/null

# pkgbuild writes a "._" AppleDouble companion for every file and directory
# that still carries an extended attribute, and on macOS 26 every file this
# build wrote carries `com.apple.provenance`, which nothing can remove. The
# helper drops companions that hold only that attribute, fixes the Bom and
# file count to match, and refuses anything that carries real content.
python3 "$HERE/strip_appledouble.py" "$PRODUCT/$COMPONENT_PKG"

# The component is wrapped in a product archive, which is what Installer.app
# opens. It exists for its installation check: the package is meant to be
# installed on the Mac itself, by the person who approves its privacy
# permissions, and the check refuses the command-line `installer` unless the
# administrator asks for it explicitly (see pier/distribution.xml). A check in
# preinstall cannot do this. Measured on the lab Mac: the scripts do not see
# the caller's environment, and a failing script only tells Terminal that the
# install failed, not why.
#
# The architectures and minimum macOS version come from what was just built,
# so the installer refuses a Mac the binaries cannot run on before it installs
# anything.
ARCHITECTURES="$(lipo -archs "$APP/Contents/MacOS/arcen-pier-macos" | tr ' ' ',')"
MINIMUM="$(plutil -extract LSMinimumSystemVersion raw "$APP/Contents/Info.plist")"
[[ -n "$ARCHITECTURES" && -n "$MINIMUM" ]] || {
  echo "error: could not read the Pier's architectures or minimum macOS version" >&2
  exit 1
}
mkdir -p "$PRODUCT/resources"
cp "$PIER_SCRIPTS/welcome.html" "$PIER_SCRIPTS/conclusion.html" "$PRODUCT/resources/"
sed -e "s/@VERSION@/$VERSION/g" \
    -e "s/@COMPONENT@/$COMPONENT_PKG/g" \
    -e "s/@HOST_ARCHITECTURES@/$ARCHITECTURES/g" \
    -e "s/@MINIMUM_SYSTEM_VERSION@/$MINIMUM/g" \
    "$PIER_SCRIPTS/distribution.xml" > "$PRODUCT/distribution.xml"
if grep -q '@[A-Z_]*@' "$PRODUCT/distribution.xml"; then
  echo "error: distribution.xml still has an unfilled placeholder" >&2
  exit 1
fi
xmllint --noout "$PRODUCT/distribution.xml" || { echo "error: distribution.xml is malformed" >&2; exit 1; }
productbuild \
  --distribution "$PRODUCT/distribution.xml" \
  --resources "$PRODUCT/resources" \
  --package-path "$PRODUCT" \
  "$PKG.unsigned" >/dev/null

if [[ -n "$INSTALLER_IDENTITY" ]]; then
  productsign --sign "$INSTALLER_IDENTITY" "$PKG.unsigned" "$PKG"
  rm -f "$PKG.unsigned"
  echo "==> signed with $INSTALLER_IDENTITY"
else
  mv "$PKG.unsigned" "$PKG"
  echo "==> UNSIGNED PACKAGE."
  echo "    Distributing this needs a 'Developer ID Installer' certificate,"
  echo "    which is a different certificate from 'Developer ID Application'."
  echo "    Without it Gatekeeper refuses the package on any other Mac."
fi

python3 "$HERE/strip_appledouble.py" --check "$PKG" || {
  echo "error: $PKG has AppleDouble (._) entries" >&2
  exit 1
}
python3 "$HERE/installer_bundles.py" check "$PKG" || {
  echo "error: $PKG would keep a newer or relocated bundle instead of installing its own" >&2
  exit 1
}

# The package is notarized separately from the application inside it. Both
# are needed: Gatekeeper checks the package when it is opened, and the app
# when it is launched. Notarizing only the payload leaves a package that is
# refused before its contents are ever examined.
if [[ -n "$NOTARY_PROFILE" ]]; then
  if [[ -z "$INSTALLER_IDENTITY" ]]; then
    echo "==> skipping package notarization: Apple will not notarize an unsigned package" >&2
  else
    echo "==> notarizing the package"
    xcrun notarytool submit "$PKG" --keychain-profile "$NOTARY_PROFILE" --wait
    xcrun stapler staple "$PKG"
    spctl --assess --type install -vv "$PKG" 2>&1 | sed 's/^/    /'
  fi
fi

echo "==> done: $PKG"
pkgutil --check-signature "$PKG" 2>&1 | head -3 || true
