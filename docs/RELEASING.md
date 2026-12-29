# Releasing Cairn

This is the procedure, not a description of one release. It exists because the
build directory can reach tens of gigabytes and because an artifact that lives
only on one machine is not a release.

## What is source and what is cache

- `crates/`, `dist/runtime/`, `extensions/`, `installer/` are source. Back them up.
- `target/` is a cache. Deleting it costs build time, never data.
- `dist/release/` is a convenience copy of published installers. GitHub Releases
  is the copy that matters; a file here that is not on GitHub is the only copy
  and therefore a risk.
- `dist/Cairn.exe` is the local working binary, not a release.

## Before a release

1. Bump the version in `Cargo.toml` (`[workspace.package].version`) and keep
   `scripts/build-release.ps1` reading it from there.
2. `cargo test --workspace` must pass. Do not publish a build whose tests failed.
3. Build with `powershell -ExecutionPolicy Bypass -File scripts\build-release.ps1`.
   The script sets `CARGO_INCREMENTAL=0` for the build (see below).
4. Smoke-test the binary you are about to ship, not an older `dist/Cairn.exe`.

## After changing the toolchain or profile flags

Run once per such change, for both profiles:

```powershell
cargo clean -p cairn-app
cargo clean -p cairn-app --release
```

`cargo clean -p` only cleans the default (dev) profile; without the second
command the release copies — the ones an installer is built from — stay behind.
Measured here: 2.3 GiB for dev and another 269 MiB for release.

Cargo writes each unit's output under `target/<profile>/build/<package>/<hash>/out`
and hardlinks the newest one to the final artifact. The hash changes when the
toolchain, the profile overrides or build-script inputs change, and the old
directory is not collected. `clean -p cairn-app` drops this package's copies
without touching the dependency cache. On a machine that has switched between
GNU and MSVC, LTO and no LTO, or different shader paths, this can be several
gigabytes.

If the whole tree has grown far beyond that, `cargo clean` reclaims everything
and the next build is cold; it is the honest option when the cause is unknown.

## Release-only machines

Set `CARGO_INCREMENTAL=0`. Incremental state only helps repeated development
builds; on a build box it accumulates in `target/debug/incremental` and is never
read. `scripts/build-release.ps1` sets it, and the macOS workflow sets it for
the runner.

## Publishing

- Windows: build, then attach `dist/release/Cairn-<version>-windows-x64-setup.exe`,
  `Cairn-<version>-windows-x64-portable.zip` and `SHA256SUMS.txt` to the GitHub
  release. `make_latest` only for a stable version.
- macOS: push a `v<version>-macos.N` tag for a standalone prerelease, or run the
  `macOS` workflow with `release_tag=v<version>` and `prerelease=false` to attach
  the arm64 DMG and its checksum to an existing stable release. The workflow
  builds on `macos-15-intel` (cross-compiling arm64), signs with a Developer ID
  certificate and notarises when the Apple secrets are configured, and falls back
  to ad-hoc signing otherwise; it wraps the bundle in a drag-to-install DMG,
  verifies the image, and uploads the DMG.
- A build produced by CI alone is not verified: say so in the notes, as the
  macOS release notes do.
- Never hand out an artifact that exists only on this machine. If it is worth
  keeping, publish it; if it is not, delete it.

## Code signing and notarization

Both release pipelines sign when the repository secrets exist and keep producing
unsigned (macOS: ad-hoc) artifacts when they do not. Signing is therefore
opt-in per repository, not a hard CI dependency.

### Windows (`release-windows` and `nightly`)

`scripts/package-windows.ps1` signs `dist\Cairn.exe` (and any `extensions\*.dll`)
before the portable zip is staged, and signs the finished Inno Setup installer
after ISCC writes it, then recomputes `SHA256SUMS.txt`. It uses `signtool.exe`
from the Windows SDK (available on `windows-latest`) with SHA-256 file digest and
an RFC 3161 timestamp.

| secret / variable | meaning |
|---|---|
| `WINDOWS_CERT_PFX_BASE64` | base64 of a `.pfx` containing the code-signing certificate and private key (required to enable signing) |
| `WINDOWS_CERT_PASSWORD` | password for that `.pfx` |
| `CAIRN_TIMESTAMP_URL` (repository variable, optional) | timestamp authority; defaults to `http://timestamp.digicert.com` |

For a local signed build, point `CAIRN_SIGN_PFX` at a `.pfx` file and set
`WINDOWS_CERT_PASSWORD` instead of the base64 secret. The script fails if signing
was requested and `signtool` is missing, or if `Get-AuthenticodeSignature` does
not report `Valid`. When the secret is present the workflows also verify the
signature of both artifacts before publishing. Without the secret the previous
unsigned bytes are published and a warning is written to the log.

### macOS (`macOS` workflow)

Required secrets for a signed and notarised build:

| secret | meaning |
|---|---|
| `MACOS_CERT_P12_BASE64` | base64 of a `.p12` containing the **Developer ID Application** certificate and key |
| `MACOS_CERT_PASSWORD` | password for that `.p12` |
| `MACOS_SIGN_IDENTITY` (optional) | exact identity name; discovered from the imported keychain when empty |
| `MACOS_NOTARY_APPLE_ID` + `MACOS_NOTARY_TEAM_ID` + `MACOS_NOTARY_PASSWORD` | Apple ID, team ID and an app-specific password for `notarytool` |
| `MACOS_NOTARY_PROFILE` (optional alternative) | a `notarytool` keychain profile created with `xcrun notarytool store-credentials` |

The workflow imports the certificate into a temporary keychain, then
`scripts/package-macos.sh` signs the nested Python runtime Mach-O files, the main
executable and the bundle with hardened runtime, signs the DMG, submits it to
`xcrun notarytool submit --wait`, and runs `xcrun stapler staple` on both the DMG
and the bundle. The script prints which mode it used. Without the certificate
secret it ad-hoc signs exactly as before; with a certificate but no notary
credentials it signs and exits successfully while printing that the DMG is not
notarised. The `.github/macos-release-notes.md` included on new macOS releases
describes both outcomes.

## Nightly builds

The `nightly` workflow (`.github/workflows/nightly.yml`) builds the Windows x64
distribution every day at 03:00 Asia/Shanghai (19:00 UTC) from the latest
`main`, and can also be dispatched by hand. It runs the release build on a
hosted runner, stages the bundled AI runtime with
`scripts/package-windows.ps1`, and publishes the portable zip, the installer
and `SHA256SUMS.txt` as a **prerelease** under the moving `nightly` tag. Each
run replaces the assets of that tag, so the tag always names the newest
nightly; the previous assets are not kept. The notes record the commit the
build came from, and the same files are kept as a workflow artifact for 14
days.

A nightly is built by CI alone and is not smoke-tested by a person. It is not a
release: do not treat it as a stable version or point users at it instead of a
numbered release. To check a change before it is merged, dispatch the workflow
on the branch; to test packaging without waiting for 03:00, dispatch it by
hand.

The build step ends by running `scripts/verify-windows-exe.ps1` (also called by
`scripts/build-release.ps1`). It checks the executable embeds the Common
Controls v6 manifest required by `gpui-pre-windows`'s `TaskDialogIndirect`
import, runs `Cairn.exe --version` with a timeout, and compares the version
with `Cargo.toml`. On a loader failure it prints the exit code in hex and
whether `icuuc.dll` and `icu.dll` exist in `System32`. Without the manifest the
MSVC binary binds legacy `comctl32.dll` and exits `0xC0000139` before `main`;
MinGW's CRT supplies its own default manifest, MSVC does not. Publishing the
moving `nightly` release is restricted to `refs/heads/main`, so a branch
dispatch verifies packaging without replacing the published assets.

## Pruning `dist/release`

After the versions to be removed are published:

```powershell
powershell -ExecutionPolicy Bypass -File scripts\prune-releases.ps1 -WhatIf
powershell -ExecutionPolicy Bypass -File scripts\prune-releases.ps1
```

**Local retention is exactly one release: the newest.** Any previous version,
stable or beta, is deleted after the new one is published. The script groups
both flat `Cairn-<version>-...` files and `v<version>/` directories, keeps the
newest version by file time and removes the rest. `-PruneOld` on
`scripts/build-release.ps1` runs the same step after packaging. A version
directory carries its own `SHA256SUMS.txt`; the root checksum is rebuilt for
any remaining flat files or removed with them.

## Beta policy

A beta build has exactly two acceptable states:

1. **Published** as a prerelease, with its installers attached; or
2. **Retired**: no installers kept, and the retirement recorded. A tag may stay
   as a history marker; it must not be the only thing that ever existed.

A beta is never kept only in someone's `dist/` directory, and never handed out
from there. Pending-verification builds use prerelease numbering, never the
stable number.

`v0.1.4-beta.1` through `v0.1.4-beta.8` are **retired**. They were built during
0.1.4 development, never published (the repository has the tags but no releases
and no assets), and their installers were deleted on 2026-12-06. Do not
distribute them; build a new version instead.

`v0.1.4-beta.9` is **published** as a prerelease (2026-12-07): Windows x64 setup,
portable zip and `SHA256SUMS.txt`. `v0.1.5-beta.1` through `v0.1.5-beta.10` were
published the same way, on the 0.1.5 line.

`v0.1.5` is the stable release for that line and carries Windows x64 plus the
macOS arm64 zip; the macOS workflow uploaded the arm64 asset to the existing
release. `v0.1.6-beta.1` through `v0.1.6-beta.5` are published prereleases on
the next line. Their tags and the published assets are the copies that matter.

`v0.1.6` is the stable release for the 0.1.6 line (2026-12-20): Windows x64
setup, portable zip and `SHA256SUMS.txt`, plus the macOS arm64 DMG and
`SHA256SUMS-macos.txt` uploaded by the macOS workflow.

`v0.1.7-beta.1` is the first published prerelease on the 0.1.7 line
(2026-12-22): Windows x64 setup, portable zip and `SHA256SUMS.txt`, plus the
macOS arm64 DMG and `SHA256SUMS-macos.txt` from the macOS workflow. It is for
verification, not a stable release.

`v0.1.7-beta.2` is the second published prerelease on the 0.1.7 line
(2026-12-23): Windows x64 setup, portable zip and `SHA256SUMS.txt`, plus the
macOS arm64 DMG and `SHA256SUMS-macos.txt` from the macOS workflow. It carries
the AI drawer responsiveness and resize fix, slow exec credential plugin
diagnostics, the MSVC Common Controls v6 manifest, and the `verify-windows-exe.ps1`
startup gate. It is for verification, not a stable release.

`v0.1.7-beta.3` is the third published prerelease on the 0.1.7 line
(2026-12-24): Windows x64 setup, portable zip and `SHA256SUMS.txt`, plus the
macOS arm64 DMG and `SHA256SUMS-macos.txt` from the macOS workflow. It closes
the investigation loop: per-container terminals and switching, ephemeral debug
containers, privileged node shells, and a native SPDY/3.1 fallback when
WebSocket exec is refused. It is for verification, not a stable release.

`v0.1.7-beta.4` is the fourth published prerelease on the 0.1.7 line
(2026-12-25): Windows x64 setup, portable zip and `SHA256SUMS.txt`, plus the
macOS arm64 DMG and `SHA256SUMS-macos.txt` from the macOS workflow. It makes
the Pod debug scope choice effective (ephemeral container vs disposable
namespace debug pod) with debug-session cleanup, adds mouse text selection and
copy for terminals and the AI transcript, replays reasoning with its recorded
cadence while the assistant thinks, and bundles `deepseek-harness-sdk`
`0.3.0rc2`. It is for verification, not a stable release.

`v0.1.7` is the stable release for the 0.1.7 line (2026-12-25): Windows x64
setup, portable zip and `SHA256SUMS.txt`, plus the macOS arm64 DMG and
`SHA256SUMS-macos.txt`. It promotes the 0.1.7-beta.1 through 0.1.7-beta.4 work:
the Pod debug scope choice (ephemeral container vs disposable namespace debug
pod) and cleanup action, mouse text selection and copy in terminals and the AI
transcript, paced reasoning replay while the assistant thinks, the
DeepSeek Harness SDK `0.3.0rc2` upgrade, SPDY/3.1 exec fallback, node shell,
per-container terminals, AI drawer resize, slow exec credential diagnostics and
the Windows Common Controls v6 manifest.

`v0.1.8-beta.1` is the first published prerelease on the 0.1.8 line
(2026-12-27): Windows x64 setup, portable zip and `SHA256SUMS.txt` built by
the tag-triggered `release-windows` workflow, plus the macOS arm64 DMG and
`SHA256SUMS-macos.txt` from the macOS workflow. It adds a DPAPI-encrypted
backup for the BYOK key, an assistant History drawer that reopens and resumes
past DSH sessions, terminal font zoom, one-click copy of filtered logs, and
`insecure-skip-tls-verify` support, and removes the unused shared selection
handle from the detail drawer. It is for verification, not a stable release.

`v0.1.8-beta.2` is the second published prerelease on the 0.1.8 line
(2026-12-29): Windows x64 setup, portable zip and `SHA256SUMS.txt` built by
the tag-triggered `release-windows` workflow, plus the macOS arm64 DMG and
`SHA256SUMS-macos.txt` from the macOS workflow. It turns the assistant into a
diagnostic copilot: six host-run read-only tools (`logs`, `events`, `get`,
`list`, `metrics`, `related`) with tool cards, bounded automatic rounds and
four diagnostic presets, plus `apply` (manifest diff before confirmation),
`rollback`, `cordon`, `uncordon` and `drain` as additional two-click actions.
It also adds the in-app update check with SHA-256-verified downloads (stable
and beta channels, Settings → Updates, status-bar chip), the first-run
onboarding panel for an empty kubeconfig, and optional Authenticode /
Developer ID signing and notarization hooks for the release pipelines.
It is for verification, not a stable release.

## Checklist

- [ ] version bumped, tests pass
- [ ] `cargo clean -p cairn-app` if the toolchain or profile changed
- [ ] release build succeeds
- [ ] smoke-tested the exact binary being shipped
- [ ] assets attached to a GitHub release (or the build retired)
- [ ] `SHA256SUMS` matches the uploaded files
- [ ] `prune-releases.ps1 -WhatIf` reviewed, then pruned to the newest only
