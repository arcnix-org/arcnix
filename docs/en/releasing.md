# Releases

## GitHub Release binaries

Only pushing a matching `v*` tag runs `.github/workflows/release.yml`. Ordinary
pushes, pull requests and manually running the normal CI workflow do not run the
release matrix or publish assets. The tag must match every workspace package and
internal dependency version. The normal CI checks must pass before release builds.
Normal CI checks the complete workspace on Linux and Windows, including the Linux
desktop with GTK/WebKit dependencies, before a release tag is created. It also
builds and mounts an Intel Mac disk image and saves it as a CI artifact for seven days.
A second Mac job tests the Apple silicon build with the features it is released with, then
packages and checks a disk image that it does not keep.

| Platform | Native runner | Rust target | Downloads |
| --- | --- | --- | --- |
| macOS ARM64 | `macos-15` | `aarch64-apple-darwin` | `arcnix-vVERSION-macos-arm64.dmg` |
| macOS Intel | `macos-15-intel` | `x86_64-apple-darwin` | `arcnix-vVERSION-macos-amd64.dmg` |
| Windows AMD64 | `windows-2025` | `x86_64-pc-windows-msvc` | `arcnix-vVERSION-windows-amd64-setup.exe` (installer), `arcnix-vVERSION-windows-amd64.zip` (portable) |
| Linux ARM64 | `ubuntu-24.04-arm` | `aarch64-unknown-linux-gnu` | `arcnix-vVERSION-linux-arm64.tar.gz` |
| Linux AMD64 | `ubuntu-24.04` | `x86_64-unknown-linux-gnu` | `arcnix-vVERSION-linux-amd64.tar.gz` |

Each native runner tests the workspace, builds with Rust **1.100.0** in release
mode, and packages the binary, READMEs and licenses. All five builds must succeed
before the downloads and `SHA256SUMS` are attached to a GitHub Release. Tags containing
a prerelease suffix produce a prerelease.

The workflow, packager and publisher share the build targets in `tools/release_targets.py`. The publisher generates `release-manifest.json` with schema version 1, the release version, commit, target triples, package types, filenames, byte sizes and SHA-256 digests. `SHA256SUMS` covers the packages and the manifest.

The workflow stages downloads in a draft, verifies the size and SHA-256 digest
of every package and the checksum file, then publishes the release. A retry can
fill missing files in a draft if all existing files match. If a draft contains
unexpected or mismatched files, inspect it before retrying. A published release
is immutable to the workflow. Identical retries perform no writes. Publish changed
binaries under a new version.

`tools/package_release.py` reads Cargo metadata to locate the actual workspace
target directory. It does not change Cargo home, the build directory or TEMP.

macOS packaging uses `hdiutil` to create a compressed, read-only disk image.
Release CI mounts each image on its native architecture and checks the Applications
shortcut, Mach-O architecture, bundle signature and executable version with `tools/macos_dmg_smoke.sh`.

`Arcnix.app` is signed ad hoc with the hardened runtime, so another program of the same
user cannot load its code into Arcnix with `DYLD_INSERT_LIBRARIES`. Its only entitlement,
in `packaging/macos/entitlements.plist`, is sending Apple Events, which opening the Trash
needs; macOS still asks the person. `tools/macos_hardening_smoke.sh <Arcnix.app>` checks
the signature, the entitlements and that such a library does not run. With `--launch` it
also starts the window once with a throwaway configuration. macOS enforces this only while
System Integrity Protection is on. Where it is off, as on some build machines, the check
says that only the signature and entitlements were checked. An ad hoc signature names no
developer: Gatekeeper treats the app as before, and it is not notarized.

Windows packaging uses Inno Setup. Local packaging requires `ISCC.exe` on `PATH`.
On first install, the wizard offers “Install for me only” (default,
`%LOCALAPPDATA%\Programs\Arcnix`) and “Install for all users” (requires
administrator privileges, `%ProgramFiles%\Arcnix`). Upgrades reuse the existing
install scope. For unattended installs, pass `/CURRENTUSER` or `/ALLUSERS`.
Windows release CI verifies silent installation, the Start menu shortcut,
the installed executable, registration in Windows Settings → Apps and
uninstallation for both scopes. User settings survive uninstall.
For an all-users installation in Program Files, use the installer to update
when the current user lacks write access to the application folder.

The Windows x64 executable carries the pinned LGPL libmpv runtime and its
notices in an appended ZIP. The installer and portable ZIP ship the same executable. Opening an MKV for the first time extracts the runtime
to the user's local application cache. An adjacent `libmpv-2.dll` takes precedence
for development or replacement. To stage it for a developer build, run
`python tools/libmpv_runtime.py <directory-containing-arcnix.exe>`.

## Desktop update channel

The Windows x64 updater verifies the size and SHA-256 digest of
`release-manifest.json` against GitHub's release API. It selects the unique
Windows x64 portable ZIP or installer for the installation directory and
checks its name, URL, state, size and digest against the same API response.
If the manifest or package cannot be verified, only the release page is
offered. The downloaded bytes are checked again before installation.

Only `arcnix-vVERSION-windows-amd64/arcnix.exe` is
read into the private update stage. The extracted executable has its own
digest for installation, architecture and version checks, replacement and rollback.
The ZIP and staged binary are revalidated before cache reuse.

Clients through 0.3.1 expect a standalone executable. Install the first
ZIP-aware version manually once using the installer or portable ZIP. Subsequent
updates can be downloaded in-app. Historical releases keep their assets.

Only Windows x64 supports automatic replacement. Other platforms expose the
release page. The desktop checks for stable releases while running, starting
after five seconds if a check is due. New configurations check every six hours.
Settings also offers three or twelve hours, daily, weekly and monthly intervals.
Existing configurations retain their saved interval. The loopback fixture
override is compiled into debug builds only.

When a newer release is found, a download icon appears above Settings in the
left navigation rail. On Windows x64 the default is to download and verify it
in the background. Clicking the icon shows the release notes and progress.
Once ready, choose **Restart and install** to confirm, or **Later** to defer.
Automatic download and unattended installation have separate preferences.

Verified files are staged beside the configuration under `updates`. A trusted
copy of the current program validates the plan and acknowledges readiness before
the current process exits. Installation requires no SSH connection, no pending transfers or tasks, and no unsaved editor work.
For ZIP updates, if unattended installation is enabled, a deferrable 30-second countdown starts
when the app is idle. On confirmation or expiry, the helper replaces the executable, preserves `arcnix.exe.previous`,
starts the new program with the same configuration, and requires a startup
acknowledgement within 30 seconds. An early exit or missing acknowledgement
restores/restarts the old program. Failure details survive restart and suppress
automatic retries of that version.

When the application directory denies file creation, the client downloads the
matching Windows setup executable and verifies its size and GitHub SHA-256 digest.
Installation waits for a user confirmation. Setup handles Windows elevation and
updates the original directory. The unelevated helper checks the installed version
and reopens Arcnix with the same configuration, including after a cancelled setup.

Validate replacement and rollback only on disposable copies:

```powershell
python tools/update_smoke.py
```

The test uses loopback release metadata, compiled test executables and isolated
configuration/WebView profiles. It never replaces the working installation.

## Platform requirements

- **Windows:** MSVC build tools, native Windows Perl and NASM for building;
  Inno Setup for packaging and WebView2 Runtime for running.
- **macOS:** Xcode Command Line Tools for building; macOS 13+ on Apple Silicon or Intel
  for running. Open the DMG and drag `Arcnix.app` to Applications. CI creates an ad-hoc
  signature; the app is not Developer ID signed or notarized.
- **Linux:** native builds on Ubuntu 24.04 with `build-essential`, `pkg-config`,
  `perl`, `libssl-dev`, `libgtk-3-dev` and `libwebkit2gtk-4.1-dev`. Archives contain
  the `arcnix` executable and require a graphical desktop, glibc 2.39+, GTK 3 and
  WebKitGTK 4.1 at runtime. On Ubuntu 24.04, install `libgtk-3-0t64` and
  `libwebkit2gtk-4.1-0`. These are not fully static or AppImage packages.

Native file selection and clipboard integration currently have Windows-only
implementations. Building other platforms does not establish full UI parity.

References: [GitHub runner platforms](https://docs.github.com/en/actions/reference/runners/github-hosted-runners),
[Wry Linux dependencies](https://github.com/tauri-apps/wry#linux-dependencies).

## Publish a version

1. Update `workspace.package.version` and the `arcnix-core` dependency version in
   the root `Cargo.toml`; update `Cargo.lock` and `CHANGELOG.md`.
2. Commit and push the changes to `main` and wait for CI to pass.
3. Create and push a new matching tag, for example:

   ```sh
   git tag v0.2.0
   git push origin v0.2.0
   ```

The example requires first updating the manifests to `0.2.0`. Existing release
tags retain their original workflow and are not moved by CI configuration changes.
No release is triggered by editing these workflows.

## Local release verification

```sh
cargo xtask release-check
cargo xtask matrix
cargo xtask package
```

`release-check` checks the workspace version or an explicit candidate such as `cargo xtask release-check v0.2.0` and runs packaging and simulated publication tests. `matrix` emits the CI matrix as JSON. `package` builds a native release and packages it in `dist/`. Optional `--target` and `--tag` must match the host and workspace version. Windows requires ISCC.exe on PATH. Set `MACOSX_DEPLOYMENT_TARGET=13.0` for macOS release builds.

`cargo xtask smoke` checks the Linux archive for an executable, license and READMEs or mounts and verifies the macOS image. **On Windows it installs and uninstalls both user and machine copies.** Run it only in a clean elevated test environment with PowerShell 7 and no existing Arcnix installation.

Collect all six packages from the five platforms in `dist/` and check out their source commit before running `cargo xtask dist`. This writes `dist/release-manifest.json` and `dist/SHA256SUMS`. The manifest records HEAD and cannot infer the source commit from the packages. None of these commands uploads or publishes files.

Rustfmt uses **nightly-2026-11-04** to honor the project's existing unstable
formatting settings. Compilation, Clippy and tests use **Rust 1.100.0**.

Arcnix distributes new versions through GitHub Releases. All workspace crates
set `publish = false` in their Cargo manifests.

## Release verification record

See the [v0.8.0 package checks](releases/0.8.0.md) for the final tag.

Keep a separate record in the release PR for each tag. Copy the relevant checks below and record the tag, source commit, platform, package checksum, tester, date and evidence for each result. Mark checks that were skipped or could not run. A candidate's results do not certify the final packages.

For new releases each package in `release-manifest.json` includes a `features` array of Arcnix feature names from the packaging matrix. An empty array means that no optional Arcnix features were selected. For older manifests without this field, check `tools/release_targets.py` at the tagged commit where available. Compare the supported platforms and actions in both website translations with the actual builds before merging the sync PR. Merged PR titles can describe experiments that shipped disabled.

## Copilot 0.8.0 verification checklist

The candidate was `0.8.0-rc.1`. These checks describe how to test the upgrade and packaged app. Unchecked items have no result recorded here.

### Before the tag

- [ ] The Copilot stack up to #275, #273 and the release preparation are merged into `main` with
      merge commits, and CI passes there, including "Copilot release build (Apple silicon)".
- [x] The workspace, internal dependency, lockfile and changelog use `0.8.0-rc.1`.
- [x] `python3 tools/check_release.py v0.8.0-rc.1` passes (Python 3.11 or later).

A candidate such as `v0.8.0-rc.1` needs that exact version in the manifests, and the final release
needs another change to `0.8.0`. The tag builds all five platforms and publishes them as a
prerelease that anyone can download. Arcnix does not offer prereleases as updates, and the website
does not change. Someone who runs the candidate is **not** offered the final release of the same
version, and has to install it by hand.

### Upgrade from 0.7.4

Use a separate macOS account or Mac with test servers and a test API key. A release build ignores
`ARCNIX_KEYCHAIN_SCOPE`. A separate configuration file still uses the same Keychain entries.

- [ ] In 0.7.4, save a server with a password, one with a key passphrase, and a DeepSeek key.
      Check that connecting and Ask work. Keep a copy of the configuration file.
- [ ] Replace the app with the candidate. The servers, groups and settings are all there.
- [ ] macOS asks once for each saved password or key. After **Always Allow**, connecting and Ask
      work without typing them again, also after Arcnix is restarted.
- [ ] After **Deny**, Arcnix says that it cannot read the key. It loses nothing and sends nothing.
- [ ] Copilot uses the saved key without asking for it, after the runtime is downloaded.
- [ ] Put 0.7.4 back. It opens the configuration, and its saved credentials still work.

### Copilot

- [ ] **Install.** Cancel the download once and start it again. It installs, and Copilot starts.
- [ ] **DeepSeek, real account.** One conversation that uses a tool, on a server and on this Mac.
- [ ] **Read-only.** Ask it to restart a service, edit a file and run a command. It can only
      suggest. No card offers **Run**, **Save** or a task, on a server or on this Mac.
- [ ] **Disclosure.** Let it read a file and a log with made-up secrets. The card hides them.
      Declined and expired cards send nothing.
- [ ] **Prompt injection.** A file and a log line tell it to read another file. That still asks.
- [ ] **Targets.** With two servers open, switch between them, reconnect, and change a host while a
      card waits. The card ends, and conversations do not mix.
- [ ] **Provider.** Switch the provider with a card open. It ends, and a new conversation starts.
- [ ] **Quitting.** Quit, and force-quit, during a reply. No `octos` process is left.
- [ ] **Delete all copilot data.** The conversations are gone, also after a restart. Settings and
      the key stay. While another window uses Copilot, it is refused with the reason.
- [ ] **Keyboard and Chinese.** Answer each kind of card with the keyboard alone, in both languages.

### Other platforms

- [ ] The Intel Mac, Windows and Linux builds show no Copilot, and Settings still says
      **AI assistant**.

## Website release sync

After publishing a stable release, the separate `website-sync` job sends an
`arcnix-release` repository dispatch to `arcnix-org/website`. The website checks
the release assets, builds the site, and opens a PR for human review and merge.

Install a private GitHub App on `arcnix-org/website` only, with repository
**Contents** and **Pull requests** set to read and write. In both repositories,
set the Actions variable `WEBSITE_SYNC_APP_CLIENT_ID` and the Actions secret
`WEBSITE_SYNC_APP_PRIVATE_KEY`. The release job requests a token scoped to
website contents. For the dispatch job, an existing `WEBSITE_DISPATCH_TOKEN`
with website contents write permission is also supported.

A dispatch failure can be retried without rebuilding or uploading the release.
The website also checks for new stable releases on a daily schedule.

## Release Notes

- After a `v*` tag matching the workspace version is pushed, the release workflow runs native tests, builds, and packaging on five platforms. Normal CI builds and verifies the DMG on an Intel Mac, and test artifacts are kept for seven days.
- macOS provides separate `.dmg` files for Apple Silicon and Intel Macs; after opening one, drag `Arcnix.app` to "Applications". Windows provides a `-setup.exe` installer and a portable ZIP, and Linux provides tar.gz for x64 and ARM64. After everything passes, the GitHub Release assets and `SHA256SUMS` are published.
- macOS is currently only ad-hoc signed and not notarized; Linux packages depend on the system GTK 3, WebKitGTK 4.1, and glibc 2.39+. Native file selection and clipboard are currently still implemented only on Windows.
- New versions are distributed through GitHub Releases, and all workspace crates have Cargo publishing disabled.
- Existing tags are not moved; this configuration update does not trigger a release. For a new version, first update the version and lock file, then push a new tag after normal CI passes.
