# Signing Windows builds

For anyone who signs a Windows build of the Pier or the Deck. This page gives
the procedure. Like [macOS signing](macos-signing.md), it holds no account,
profile, tenant or subscription identifier; see
[Keep the private values out of the repository](#keep-the-private-values-out-of-the-repository).

## Why this matters

Windows runs an unsigned installer, but the UAC prompt shows **"Unknown
publisher"** and SmartScreen warns that *"Windows protected your PC"*. An
Authenticode signature from TUTTIFRUTTI AS replaces that with **Verified
publisher: TUTTIFRUTTI AS**. It also lets an administrator tell an official
build from any other build; see
[Telling an official build apart](versioning-and-releases.md#telling-an-official-build-apart).

SmartScreen *reputation* still builds up over the first downloads of a new
file or publisher. A valid signature from the same publisher, build after
build, is what lets that reputation accumulate.

Before publishing anything, check what you have on Windows:

```powershell
Get-AuthenticodeSignature .\install-arcen-pier-<version>-windows-x64.exe |
  Format-List Status, SignerCertificate, TimeStamperCertificate
```

| Output | Meaning |
| --- | --- |
| `Status : NotSigned` | Local only. **Do not release.** |
| `Status : Valid`, signer not TUTTIFRUTTI AS | Wrong identity. **Do not release.** |
| `Status : Valid`, `CN=TUTTIFRUTTI AS…`, `TimeStamperCertificate` present | Releasable. |

## How Arcen signs: Azure Artifact Signing

Official Windows builds are signed with **Azure Artifact Signing** (formerly
Trusted Signing). It uses an organisation identity validated for TUTTIFRUTTI AS
and a **Public Trust** certificate profile. A *Private Trust* profile does not
remove the SmartScreen warning.

A signature is made like this:

1. For each signing session, Microsoft issues a short-lived code-signing
   certificate, valid for about three days. There is no `.pfx` file, hardware
   token or yearly renewal to manage.
2. The signing tool hashes the file **locally** and sends only the digest to
   the signing account's regional endpoint, which returns the signature. The
   file never leaves the signing machine.
3. Microsoft's timestamp authority (`http://timestamp.acs.microsoft.com`) adds
   an **RFC 3161 timestamp**. The timestamp keeps the signature valid after the
   short-lived certificate expires. **Never sign without a timestamp.**

The release owner's own sign-in (`az login`) provides a short-lived Azure token
that authorises the signing. No client secret or service principal is involved.

## Release procedure

Sign on the release Mac with [Jsign](https://ebourg.github.io/jsign/)
(`brew install jsign`, Apache-2.0). Jsign signs PE files (`.exe`, `.dll`), plus
`.msi`, `.cab` and `.cat` files, from macOS. On Windows, the equivalent is
`signtool.exe` with Microsoft's Artifact Signing client library.

Every input comes from the environment; none is stored in the repository:

```sh
export ARCEN_WIN_SIGNING_TENANT="<tenant-id>"
export ARCEN_WIN_SIGNING_ENDPOINT="<region>.codesigning.azure.net"
export ARCEN_WIN_SIGNING_ALIAS="<signing-account>/<certificate-profile>"

az login --tenant "$ARCEN_WIN_SIGNING_TENANT"      # once; tokens refresh

TOKEN="$(az account get-access-token --tenant "$ARCEN_WIN_SIGNING_TENANT" \
          --resource https://codesigning.azure.net --query accessToken -o tsv)"
jsign --storetype TRUSTEDSIGNING \
      --keystore "$ARCEN_WIN_SIGNING_ENDPOINT" \
      --storepass "$TOKEN" \
      --alias "$ARCEN_WIN_SIGNING_ALIAS" \
      --tsaurl http://timestamp.acs.microsoft.com --tsmode RFC3161 \
      --alg SHA-256 \
      FILE...
unset TOKEN
```

### What to sign, and in which order

Signing changes a file's bytes, so the order matters:

1. **Sign the inner binaries first**, before they go into an installer or MSI:
   `arcen-pier.exe`, `arcen-capenc.exe`, the credential provider DLL, the USB
   service and the Deck executable. LogonUI loads the credential provider on
   the sign-in screen, so it matters most.
2. **Build the containers**: the Pier installer
   (`install-arcen-pier-<version>-windows-x64.exe`) and the Deck MSI.
3. **Sign the containers**: the installer `.exe` and the `.msi`.
4. **Verify** (below), and only **then** write `SHA256SUMS.txt`. A checksum
   taken before signing is wrong.

We do **not** sign kernel-mode drivers (`.sys`) this way. The USB/IP client is
third-party and arrives already signed by its upstream (see
[Windows installer](windows-installer.md#usb-device-forwarding-usbip-win2)).
The microphone driver follows its own signed-package procedure in
[Audio input](audio-input.md).

### Signing the inner binaries during the build

The build scripts sign the inner binaries for you when
`ARCEN_WINDOWS_SIGN_CMD` names a command. It is optional: with the variable
unset, builds stay unsigned exactly as before, so anyone can build from source.

- `packaging/windows/sign-hook.ps1` runs the command once per file, with the
  file's full path appended as the last argument, then requires a `Valid`,
  timestamped signature on the result. Any failure stops the build.
- `hosts/windows/build.cmd` calls it for `arcen-pier.exe` and
  `arcen_credential_provider.dll` before the Pier installer embeds them.
  `arcen-capenc` is linked into `arcen-pier.exe`, so that one signature covers it.
- `packaging/windows-deck/build.ps1` calls it for `arcen-deck.exe`,
  `arcen-usb-service.exe` and `arcen-usb-prepare.exe` before the MSI is built.

The hook signs inner binaries only. Sign the installer `.exe` and the `.msi`
afterwards (step 3). The command comes from the environment and never holds a
secret in the repository, for example a script that signs the file with the
tool above, or hands it to the release Mac.

### Where this sits in a release

Every release signs Windows alongside macOS signing and notarisation:

| Platform | Inner code | Container | Verify on |
| --- | --- | --- | --- |
| macOS | `codesign` (hardened runtime, timestamp) | notarise and staple the `.app` / `.pkg` | the Mac: `spctl` |
| Windows | Jsign with Artifact Signing (timestamp) | sign the installer `.exe` and the `.msi` | Windows: `Get-AuthenticodeSignature` |

A release cannot be published until both rows are done. Record each
platform's signing result in the release record; see
[Versioning and releases](versioning-and-releases.md).

## Verifying a release artefact

Verify **on Windows** (the authoritative check), against the exact bytes you
will publish.
`packaging/windows/verify-signatures.ps1` does it for a whole directory:

```powershell
powershell -File packaging\windows\verify-signatures.ps1 -Directory .\dist
```

It requires `Valid`, `CN=TUTTIFRUTTI AS` and a timestamp on every `.exe`,
`.dll` and `.msi`, including the files inside each MSI (extracted with an
administrative image) and the executables embedded in the Pier installer. The
pinned third-party usbip-win2 installer inside the Pier installer keeps its
upstream signature and is accepted as such. It exits 1 on any failure. By hand:

```powershell
Get-ChildItem .\dist\*.exe, .\dist\*.msi | ForEach-Object {
  $s = Get-AuthenticodeSignature $_.FullName
  '{0}  {1}  {2}  timestamped={3}' -f $_.Name, $s.Status,
    $s.SignerCertificate.Subject, ($null -ne $s.TimeStamperCertificate)
}
```

Every line must read `Valid`, with the signer
`CN=TUTTIFRUTTI AS, O=TUTTIFRUTTI AS, L=Oslo, C=NO` and `timestamped=True`.
Then install the signed build on a lab host and check four things:
- the UAC prompt shows **Verified publisher: TUTTIFRUTTI AS**;
- the Pier still works;
- the credential provider still works at the sign-in screen;
- uninstalling still works.

**On macOS**, `osslsigncode verify -in FILE` (`brew install osslsigncode`)
shows the signer and the timestamp. It **always** reports
`Timestamp Server Signature verification: failed`, because its CA bundle has
no Microsoft timestamp root. That line is not a real failure; confirm the
signature on Windows.

## Troubleshooting

| Symptom | Fix |
| --- | --- |
| no token, or an `AADSTS…` error | run `az login --tenant <tenant-id>` |
| `403 Forbidden` from the endpoint | the signing user lacks the *Artifact Signing Certificate Profile Signer* role on the account, or the endpoint region or the alias is wrong (the alias is case-sensitive) |
| `Unable to locate a Java Runtime` | use Homebrew's `jsign` command, which brings its own Java runtime, instead of `java -jar` |
| `Get-AuthenticodeSignature` cannot be loaded during the build (`sign-hook.ps1`, `verify-signatures.ps1`) | the build was started from PowerShell 7, whose module path Windows PowerShell cannot use; start it from Windows PowerShell, or set `$env:PSModulePath` to the machine value first |
| `Status : HashMismatch` | the file changed after signing; sign last, and take checksums after signing |

## Keep the private values out of the repository

Nothing that can be used to sign belongs in this repository. The repository is
public, and `scripts/ci/check-publication-hygiene.sh` fails on key material.

| Item | Where to keep it |
| --- | --- |
| Azure tenant and subscription IDs | a secure store of your choice |
| Signing account name, certificate profile name, endpoint region | a secure store of your choice |
| Identity-validation ID | the Azure portal only |
| Access token | memory only; never write it to disk or a log |

The signing account is billed monthly from the day it is created. Deleting
its resource group stops the cost. Access is granted by Azure role assignments
on the account:
- *Identity Verifier*, to validate the organisation;
- *Certificate Profile Signer*, to sign.

## If you are not signing

An unsigned Windows build is fine for your own use. If you publish one, say so
in the release notes. Users will see "Unknown publisher" and a SmartScreen
prompt (*More info → Run anyway*). TUTTIFRUTTI AS publishes the signed builds;
anyone may also build the Pier and the Deck from source.
