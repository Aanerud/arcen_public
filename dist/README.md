# Release artefacts

This directory is where release binaries are assembled by hand before being
attached to a GitHub release. Only this file is tracked; the binaries never are.

## Layout

A finished release leaves exactly this, for the current version only:

| Path | Holds |
| --- | --- |
| `dist/README.md` | This file (the only tracked file) |
| `dist/SHA256SUMS.txt` | A copy of the current release's checksums |
| `dist/linux/` | `install-arcen-pier-<version>-linux-x86_64`, copied back from the Linux build host |
| `dist/windows/` | `install-arcen-pier-<version>-windows-x64.exe`, and the Windows Deck's `Arcen-Deck-<version>-windows-x64.msi` with its `build-manifest.json` as `windows-deck-build-manifest.json`, copied back from the Windows build host |
| `dist/macos/` | `ArcenPier-<version>.pkg`, `Arcen-Deck-<version>-macOS.zip`, `Arcen-Deck-Intel-<version>-macOS.zip`, and `Arcen Deck.app` (Apple silicon) unzipped from the release zip for hand testing |
| `dist/releases/<version>/` | Exactly the files attached to that GitHub release, flat, plus `SHA256SUMS.txt` and the `rustc -Vv` of each build machine (`rustc-macos.txt`, `rustc-linux.txt`, `rustc-windows.txt`) |

The platform directories are working output and are overwritten by the next
build; build scripts may leave other bundles there (`Arcen Deck Intel.app`,
`Arcen Pier.app`, `Arcen Agent Helper.app`), which are removed once the
release is assembled. A release directory is written once, from one source
identity, and is never mixed with another version. Earlier versions are not
kept here: once a version is published on GitHub, its release directory is
deleted, and a superseded unpublished build is deleted outright. Nothing else
belongs here: signing profiles and keys live outside the repository (see
[`docs/operations/macos-signing.md`](../docs/operations/macos-signing.md) and
[`docs/operations/windows-signing.md`](../docs/operations/windows-signing.md)).

There is one Pier installer per host OS (a single-file installer for Linux and
Windows, an installer package for macOS) and one Deck archive per Mac
architecture: `Arcen Deck.app` for Apple silicon and `Arcen Deck Intel.app` for
Intel, built from the same source; and one Windows Deck MSI for Windows 11
and Windows 10 22H2, x64, whose USB support (Native tablet) is a feature of the same MSI; the
separate USB component MSI is retired. Auto, Speed,
Grading, and HDR support are built into those same artifacts; there is no HDR
add-on or separate fidelity package. The Linux Pier binary contains both the
NvFBC eight-bit and XShm ten-bit paths. The Windows Pier binary contains the
eight-bit DDA/WGC, FP16 Grading, and verified FP16 HDR paths. Each Deck archive
contains both ordinary SDR presentation and the dedicated ten-bit Metal layer.
Native tablet is built into the same artefacts too: the Linux Pier (enabled
on a host with `install-arcen-pier-<version>-linux-x86_64 --native-tablet`),
the macOS Pier (offered when it is signed `--with-virtual-hid`), and each Deck
archive, whose embedded USB helper captures with IOUSBHost.

Build them with:

| Artefact | How |
| --- | --- |
| `install-arcen-pier-<version>-linux-x86_64` | On a Linux host: `cargo build --locked --release -p arcen-pier-linux --features wayland-provider` (see `packaging/linux/installer/README.md`), and `cargo build --locked --release -p arcen-pam-greeter`, then `ARCEN_PIER_BINARY=target/release/arcen-pier ARCEN_PAM_GREETER=target/release/libpam_arcen_greeter.so cargo build --locked --release -p arcen-pier-linux-installer`; copy `target/release/install-arcen-pier` to `dist/linux/` |
| `install-arcen-pier-<version>-windows-x64.exe` | On a Windows host: `hosts\windows\build.cmd`, which enters the MSVC environment itself and produces `target\arcen-windows-x64\install-arcen-pier.exe`; copy it to `dist/windows/` |
| `ArcenPier-<version>.pkg` | On macOS: `packaging/macos/build-pier-pkg.sh --identity "Developer ID Application: …" --installer-identity "Developer ID Installer: …" --with-virtual-hid --provisioning-profile <file> --notary-profile <profile>`, which signs the app and package, notarises, staples and writes `dist/macos/ArcenPier-<version>.pkg`. The macOS Pier is a preview, not yet a supported host release (see [Features and status](../docs/features.md#what-works-today)). |
| `Arcen-Deck-<version>-macOS.zip` | On the Apple-silicon release Mac: `packaging/macos/build-deck-app.sh --arch arm64 --release`, which signs, notarises, staples and writes `dist/macos/Arcen-Deck-<version>-macOS.zip` (`Arcen Deck.app`) |
| `Arcen-Deck-<version>-windows-x64.msi` | On a Windows x64 host: `packaging\windows-deck\build.ps1 -OutputDirectory … -CargoTargetDirectory … -ToolsDirectory … -BuildId <id> -SourceRevision <full commit> -SourceTreeState clean` (see `packaging/windows-deck/README.md`), which writes `Arcen Deck.msi`, `SHA256SUMS.txt` and `build-manifest.json`; it must say `release_candidate: true`. Copy them to `dist/windows/` under the versioned name (GitHub turns spaces in asset names into dots) |
| `Arcen-Deck-Intel-<version>-macOS.zip` | On the same Mac: `packaging/macos/build-deck-app.sh --arch x86_64 --release`, which cross-compiles for `x86_64-apple-darwin` (`rustup target add x86_64-apple-darwin` once), signs, notarises, staples and writes `dist/macos/Arcen-Deck-Intel-<version>-macOS.zip` (`Arcen Deck Intel.app`) |

All of them must be built from the same source identity and build ID, with the
toolchain pinned in `rust-toolchain.toml`. A deliberately uncommitted candidate
must say `-dirty`; it must not pretend to be the clean HEAD commit. Record
`rustc -Vv` from each machine in the release notes: three artefacts of one
version built by three different compilers is not a release, it is three
releases.

## Checksums

Regenerate after every rebuild, inside the release directory:

```sh
cd dist/releases/<version> && shasum -a 256 install-arcen-pier-* ArcenPier-*.pkg Arcen-Deck-*.zip Arcen-Deck-*.msi > SHA256SUMS.txt
```

Publish `SHA256SUMS.txt` alongside the binaries so a downloader can verify what
they got.

## Signing

The Windows installers, and the programs inside them, are signed by TUTTIFRUTTI
AS (`docs/operations/windows-signing.md`). SmartScreen can still warn about a
new release until it has seen enough downloads. The Linux installer is **not
signed**: the checksum is how you verify it.

The macOS Deck **must** be signed with a Developer ID identity, notarised and
stapled before it is given to anyone. An unsigned or un-notarised bundle opens
as *"Arcen Deck.app is damaged and can't be opened"* (or *"Arcen Deck Intel.app …"*) on any machine but the one
that built it, which looks like corruption rather than a missing signature.
`packaging/macos/build-deck-app.sh --release` requires
`ARCEN_PROVISIONING_PROFILE`, `ARCEN_CODESIGN_IDENTITY` and
`ARCEN_NOTARY_KEYCHAIN_PROFILE`; see
[`docs/operations/macos-signing.md`](../docs/operations/macos-signing.md).

The macOS Pier package follows the same rule, and more strictly: its app
carries the virtual-HID entitlement, which only takes effect with the matching
provisioning profile embedded, and Gatekeeper refuses an unnotarised package
outright. Check it before attaching it:
`pkgutil --check-signature dist/releases/<version>/ArcenPier-<version>.pkg` and
`spctl --assess --type install -v dist/releases/<version>/ArcenPier-<version>.pkg`.

The Windows Pier installer and the Windows Deck MSI **must** be Authenticode-signed
by TUTTIFRUTTI AS and timestamped. Sign the inner binaries before they are
packaged, and the installer and MSI after; see
[`docs/operations/windows-signing.md`](../docs/operations/windows-signing.md).
Check on Windows before attaching:
`Get-AuthenticodeSignature <file>` must report `Valid`, signer `CN=TUTTIFRUTTI AS…`,
and a timestamp.

## Before attaching anything to a release

- `scripts/ci/check-publication-hygiene.sh` passes.
- Every macOS artefact is signed, notarised and stapled, and every Windows `.exe` and `.msi`
  is Authenticode-signed and timestamped. `SHA256SUMS.txt` was written **after** signing.
- Every artefact was rebuilt from the tagged commit — not carried over from a
  previous build. A binary that predates a fix silently ships the bug.
- The embedded build identity matches across all artifacts and truthfully
  says whether the source was dirty.
- Each Deck bundle reports the right version and architecture:
  `plutil -extract CFBundleShortVersionString raw "dist/macos/Arcen Deck.app/Contents/Info.plist"`
  and `lipo -archs "dist/macos/Arcen Deck.app/Contents/MacOS/arcen-deck"` (`arm64`);
  the same for `Arcen Deck Intel.app` (`x86_64`).
- Each binary's `--version` prints the AGPL notice and the source URL.
