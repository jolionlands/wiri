# CI and release plumbing

## CI (`.github/workflows/ci.yml`)

- **format**: one `cargo fmt --all -- --check`, before spending Windows runner time.
- **build**: native x64 on `windows-latest`, native ARM64 on `windows-11-arm`.
  Both verify the runner architecture and Rust host, then check all targets with
  `-D warnings`, test, and build release binaries, with locked dependencies and
  two Cargo workers. Each tests tray restart on a private desktop with the built
  binary. Identical `RUSTFLAGS` across check/test/build avoid flag-induced rebuilds.
- **live**: experimental, `continue-on-error`, weekly on `main` (Monday 07:30 UTC)
  and on manual CI dispatch, never on pull requests. On hosted runners a few gates
  depend on the image (no default terminal, the desktop's own windows around
  fullscreen), so it failed on every PR and took about an hour. Downloads the
  matching build job's binaries instead of compiling again. Uses Windows
  PowerShell 5.1/.NET Framework (the harness embeds C# WinForms code). Artifacts
  are uploaded even on failure or a desktop skip.

`Swatinem/rust-cache` caches the Cargo registry/git sources and target directory,
including OS/toolchain/lockfile inputs. Each native build has its own target key;
CI saves on main only (PRs can restore); release jobs reuse those matching native
caches read-only. Live jobs have no Cargo work to cache.
A new push cancels a pull request's older run; every commit on `main` keeps its
own run. One architecture failing does not cancel the other architecture's
diagnostics.

## Tray restart on an isolated desktop

Run this smoke test from Windows PowerShell 5.1 with a fresh evidence directory.
It copies the daemon, builds three test windows and uses a separate desktop,
config, log and IPC pipe. It never switches desktops or sends global input.

```powershell
cargo build --locked --release --bin wiri
.\scripts\ci\test-tray-restart.ps1 `
    -DaemonImage .\target\release\wiri.exe `
    -EvidenceRoot (Join-Path $env:TEMP ("wiri-restart-" + [guid]::NewGuid()))
```

The fixture posts the right-click notification to Wiri's tray window and
selects the real popup commands. It checks that a missing executable leaves
the original process responsive, then restarts twice and quits. The result
file records process IDs, layout and visibility, startup command count and
any forced cleanup. A private desktop has no Explorer notification area, so
the test cannot check the icon's appearance or Explorer delivering the click.

A replacement must have the expected parent ID, a creation time within that
parent's lifetime and the same executable path. An older process can retain a
recycled parent ID. The fixture excludes it using a query-only handle.

## Repository settings

- `main` is protected: changes arrive through pull requests, and the
  **Formatting** and both **Native build & test** checks must pass. Administrators
  can still push in an emergency.
- Merged pull-request branches are deleted automatically.
- Dependabot (`.github/dependabot.yml`) opens one grouped PR a week for workflow
  actions and one a month for minor/patch Cargo updates, plus security updates.

### Runner availability and GUI support

Checked with `curl.exe` against current GitHub sources:

- [Hosted runner reference](https://docs.github.com/en/actions/reference/runners/github-hosted-runners)
  and its [public/private runner table](https://github.com/github/docs/blob/main/data/reusables/actions/supported-github-runners.md)
  list **`windows-11-arm`**, ARM64, including free standard runners for public
  repositories. It is not a self-hosted or larger-runner label.
- [x64 image inventory](https://github.com/actions/runner-images/blob/main/images/windows/Windows2025-Readme.md)
  and [ARM64 inventory](https://github.com/actions/runner-images/blob/main/images/windows/Windows11-VS2026-Arm64-Readme.md)
  list the .NET/desktop runtimes and PowerShell tools. Windows Terminal is not a
  documented installed dependency; probe `wt.exe` instead of assuming it exists.
- [Runner image maintainers' desktop/foreground investigation](https://github.com/actions/runner-images/issues/14049#issuecomment-5217338266)
  confirms **interactive desktops on both images**, including ARM64 `WinSta0`.
  ARM64 can nevertheless refuse `SetForegroundWindow`; this is not proof of a
  headless session. Wiri's real foreground/hotkey assertions remain enabled and
  may expose this limitation. Do not paper over their failures as software skips.
  [Reports of ARM privacy/OOBE and other foreground windows](https://github.com/actions/runner-images/issues/14069)
  also make clear that a clean desktop/input environment is not guaranteed.

An installed desktop stack is not a guarantee of an unlocked, accessible input
session on every allocated VM. `live-ci.ps1` checks UserInteractive, nonzero
session, matching Default input/thread desktops and screen capture before
starting anything. If unavailable, it records `status: skipped` and the reason;
**a skip is not a live-test pass**. It never unlocks/logs in via RDP or schedules
an interactive task. Run mode refuses non-GitHub/self-hosted machines and any
pre-existing wiri process. Config and runtime data are isolated inside the
checkout's `.scratch/live-profile`.

With **`WIRI_LIVE_CI=1` only**, a missing `wt.exe` skips just the explicit H2
Windows Terminal spawn, records its gate as `null` and explains it in `ci_skips`.
All other spawn tests and cmd.exe console phases B/F/H9 still run (classic
console coverage is not Windows Terminal minimum-width coverage). Normal laptop
runs retain the original requirements and summary format. CI also fails fast on
unexpected PowerShell errors. The adapter requires every declared summary field,
checks typed boolean/count gates and step exit codes, and rejects undocumented
nulls/skips. Informational timing maxima are not new performance budgets. Fixture
checks run in the native build jobs without desktop automation. No ffmpeg is
needed: CI runs `live-test.ps1`, not the optional video recorder.

Evidence artifact contents:

- `.live/summary.json`: full completed gate summary plus CI status/failures, or
  an explicit skip/error result; `running` means an interrupted/incomplete run.
  `passed-with-skips` means all executed gates passed but WT coverage was skipped.
- `.live/ci-preflight.json`: desktop/software probe details.
- `.live/harness/`: screenshots, logs, step outputs and the original harness
  summary/DONE marker when the test ran. No screenshots are invented for skips.

Local fixtures and read-only capability check (neither starts wiri, opens test
windows or injects keys):

```powershell
powershell -NoProfile -File scripts/ci/test-live-summary.ps1
powershell -NoProfile -File scripts/ci/live-ci.ps1 -ProbeOnly -Out .scratch/live-probe
```

Do not run the full desktop harness on a shared build host just to validate CI.

## Draft releases (`.github/workflows/release.yml`)

- **resolve**: on a `v*` tag push, or manual dispatch with an existing `v*` tag,
  validates a filename-safe exact tag before checkout and resolves its commit SHA.
  A manual input cannot select a branch. Tags must include these CI helpers.
- **build**: native x64 and ARM64 jobs verify the runner architecture and Rust host,
  use separate Cargo caches and identical warning-denying flags, check all targets,
  run native release tests, and build all three release EXEs. Packaging fixture tests
  run without executing their synthetic PE files. `package-release.ps1` verifies
  each real EXE's PE machine type, then puts
  `wiri.exe`, `wiri-ctl.exe`, `wiri-settings.exe`, `default_config.kdl`, `README.md` and `LICENSE` (when
  present) at the ZIP root. Fixed entry ordering/timestamps make repeated packaging
  of the same bytes reproducible under the same runtime; Rust builds are not promised
  to be reproducible.
  The same files feed the per-user installer. Packaging checks the embedded
  commit and version in each EXE and scans for builder paths, including UTF-16.
  The portable Inno Setup compiler
  and its download must match the hashes and signer pinned in
  `packaging/windows/inno-toolchain.json`. On a disposable hosted runner,
  `test-native-setup.ps1` installs the actual package, compares its contents with
  the ZIP, checks both Start Menu links and startup state, verifies removal
  and records the two tested SHA-256 digests in the job log.
  The ARM64 job also runs the isolated `test-windows-setup.ps1` scenarios for
  migration, repair, upgrades, conflicting files and preserving user data.
- **publish** recomputes SHA-256 for both ZIPs and both installers from the
  downloaded bytes and attaches `wiri-<tag>-<target>.zip`,
  `wiri-<tag>-<target>-setup.exe`, all four `.sha256` files and a combined
  `SHA256SUMS` to a **draft** release. Only this job has `contents: write`.
  It checks that the tag has not moved and refuses to change a published release.
  Reruns replace only these named draft assets; uploads for one tag are serialized.

The release workflow never publishes automatically. Pull requests that change
packaging inputs rehearse the native builds against the PR merge commit using
a synthetic tag name. The upload step and draft job are disabled on PRs.

Cutting a release:

1. A pull request sets `version` in `Cargo.toml` (and the `wiri` entry in
   `Cargo.lock`), turns `## [Unreleased]` in `CHANGELOG.md` into
   `## [X.Y.Z] — YYYY-MM-DD` above a new empty `[Unreleased]`, and updates the
   compare links at the end of the changelog.
2. After it is merged, tag the merge commit: `git tag -a vX.Y.Z -m "Wiri X.Y.Z"`
   and `git push origin vX.Y.Z`. The tag push starts this workflow.
3. Check both architectures' installers, ZIP contents, individual checksums and
   `SHA256SUMS` against the hashes from the native jobs, then publish the draft with
   `gh release edit vX.Y.Z --draft=false`.

Packaging validation uses only local fixtures (no Rust build or executable
launch):

```powershell
powershell -NoProfile -File scripts/ci/test-package-release.ps1
```

## Validation before pushing

Parse workflow YAML and run `actionlint .github/workflows/*.yml` if available.
Use Windows PowerShell's `System.Management.Automation.Language.Parser` to parse
helpers and inline PowerShell steps without executing them. Keep downloaded
validators, fixtures and evidence under git-ignored `.scratch/`.

Only GitHub can validate runner allocation, native ARM execution, cache hits,
artifact transfers, release-token permissions and actual hosted GUI gates. After
pushing, inspect both native jobs, the live summary/skip notes and screenshots,
and a disposable draft release from both a `v*` tag and manual dispatch. Do not
publish it until the ZIPs, installer results, architectures and SHA256SUMS have
been checked.
