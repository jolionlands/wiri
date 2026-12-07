# Native Settings delivery evidence

Host: a Windows ARM64 laptop. Work began 2026-11-11 local time.
Source is isolated in branch `feat/native-settings-20261111`, based on
`e5dc95bd64dc4a317ba15491fa349ef2b76f9ea1`. The original dirty checkout and the
separate multi-monitor worktree were left intact.

The evidence directory stayed on that machine (`%USERPROFILE%\tmp\wiri-first-class-20261111`).

## Verified before release packaging

- `cargo test --all-targets --locked -j2`: 2,350 library tests, 1 daemon CLI test
  and 24 controller CLI tests passed; 2 library tests intentionally ignored.
  See `final-tests.log`.
- `cargo fmt --all -- --check` and `git diff --check` passed.
- Native `wiri-settings --self-test <new-directory>` passed 14 behavior groups
  using actual Win32 controls and isolated fixture files. It covers drafts,
  validation, Save/Revert, include conflicts, explicit shortcut replacement,
  common rule editing with advanced content retained, mixed-page saves and
  unfinished-form/selection protection. See `ui-workflow-green-1/result.json`.
- Viewed actual own-window captures for Home, Layout, Applications and invalid
  Diagnostics, plus authored 96/192 DPI and compact layouts. Fields below the
  fold are reachable by scrolling and keyboard focus reveal.
- Installer fixtures passed 17 scenarios, including Unicode/spaces, migration,
  repair, upgrade and uninstall, unknown-file refusals and preservation of
  unrelated PATH/startup values. Evidence is under the worktree's
  `.scratch/windows-setup-*`; see `docs/WINDOWS-SETUP.md` for reproduction.
- Native installer Welcome, destination and Ready pages were exercised without
  installing. Review identified overly broad process cleanup in an earlier
  preview helper. The corrected helper was rerun, recording only its retained
  launcher and verified Inno child. Earlier preview runs did not record every
  adopted process identity, so their cleanup cannot be retrospectively audited.
- A separate fresh-context whole-change source review found no remaining
  Critical or Important code defects after corrections. Final release and
  private-desktop results are recorded below when run.

`cargo clippy --all-targets -- -D warnings` encountered existing lint debt in
the baseline repository; this is not a clean strict-Clippy claim. The two new
startup decoder suggestions were corrected. Final ordinary
`cargo clippy --all-targets --locked -j2` passed with 174 library-test warnings
(including 111 duplicates), with none attributed to the new Settings modules.
See `final-clippy-ordinary.log`.

After retaining located decoder warnings and clarifying partial-save reporting,
`final-tests-2.log` records 2,351 library, 1 daemon CLI and 24 controller CLI tests
passed, with 2 library tests ignored. Formatting and diff checks passed again.
The fresh reviewer reread these deltas and reported no remaining findings.

## Qualification boundaries

Authored DPI captures are not a physical mixed-monitor transition test. Native
private-desktop lifecycle qualification does not switch the owner's desktop.
The harness starts an explicitly owned daemon and exercises Settings' native
Stop control; the Settings Start button is covered by controller tests rather
than a real desktop launch. No test intentionally starts tiling on the owner's
active desktop.

Generated scalar include parts and preimage backups are retained rather than
automatically compacted. A competing root replacement by rename can still race
in the narrow interval after the final fingerprint check and before atomic
replacement; ordinary stale root/include edits are rejected.

This is an unsigned local build. No push, merge, public release, automatic
updater or publisher signing is implied.

## Release qualification and installation

The first `d05c147` release candidate exposed a real native close regression:
WM_CLOSE retained a mutable state borrow across synchronous DestroyWindow, so
the nested WM_DESTROY could not post WM_QUIT. The window disappeared while its
process remained alive. The private-desktop harness reproduced this twice
before any daemon was started (`private-desktop-release-2` and `-3`); cleanup
used only retained Settings/witness handles. Real PATH/startup stayed unchanged.
The fix releases borrows before default processing, modal prompting and
destruction, posts quit without requiring state, and establishes cleanup before
fallible initialization. Native regressions cover direct/caption close and a
worker reply during the close question. All 17 native behavior groups passed
in `ui-reentry-green-3/result.json`; actual captures include common-rule controls
and located warnings. A separate self-test assertion was corrected to respect the
production decoder's case normalization, using a valid unlisted `Meta` alias.
The `d05c147` installer is superseded and must not be used for delivery.

Pending final release build, private desktop qualification and authorized local
installation. Do not treat the pre-package results as an installation receipt.
