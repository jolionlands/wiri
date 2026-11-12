# Wiri Native Settings Implementation Plan

> **For agentic workers:** Execute the approved design task by task. Use test-driven-development and verification-before-completion. Independent config-document and installer work may run under dispatching-parallel-agents, with one owner per file; the lead owns integration, native UI, review and installation.

**Goal:** Install Wiri as a discoverable Windows application with a functional native settings window and recoverable per-user setup.

**Architecture:** Add an on-demand GUI-subsystem `wiri-settings` companion in the existing Rust crate. Reuse production KDL validation and named-pipe IPC; separate source-preserving config transactions, native UI/controller, and installer packaging. Keep startup disabled and never launch tiling as an installation side effect.

**Tech Stack:** Existing Rust/windows 0.58, Win32 common controls, existing tokio IPC. Inno Setup for the per-user setup UI, as a build-only tool; no new installed UI runtime.

**Spec:** `docs/superpowers/specs/2026-11-11-native-settings-design.md` (approved by owner).

## Global Constraints

- Preserve original KDL/comments/includes, all unrelated source edits, user windows and terminals.
- Default app location `%LOCALAPPDATA%\Programs\Wiri`; data stays in existing Roaming/Local AppData locations.
- Startup initially reflects the existing disabled state; settings startup must not start tiling.
- Standard-user integrity, no service or administrative scheduled task.
- Source baseline `e5dc95bd64dc4a317ba15491fa349ef2b76f9ea1`; leave existing dirty and multi-monitor worktrees intact.
- Use `tty:true, login:false` for command execution, hidden launch for owned background helpers, and PID-specific cleanup only.
- No automatic updater, publisher signing claim, or public release is implied; provide a functional official-release link.
- Root owns shared `Cargo.toml`, `src/lib.rs`, `src/settings/mod.rs`, daemon/tray integration and build orchestration. Delegated config and installer owners must not edit those files or installed state.

## Review Focus

- Included configuration changes between load and save must reject stale drafts without overwriting anything (Task 1).
- Existing non-UI KDL, custom rules, literal Windows paths, CRLF and Unicode must survive a settings save (Task 1).
- A running daemon with a different config/build must be diagnosed before control/reload; a stopped daemon must remain stopped on save/open (Task 2).
- Compact/high-DPI layouts and keyboard-only users must reach Save/Revert and all fields without losing drafts (Task 3).
- Existing PATH/startup values and user data must survive setup/repair/uninstall; no console popup or unintended WM activation (Task 4).

### Task 1: Source-preserving configuration transactions

**Owner:** config agent. **Files:** `src/settings/document.rs` and its unit tests only.

**Consumes:** existing `config::decode::{decode_file,decode_text,read_config_text}`, production KDL parser and Config.
**Produces:** `SettingsDocument::load(&Path) -> anyhow::Result<Self>`; public `path: PathBuf`, `config: Config`; `save_fragment(&mut self, &str) -> Result<()>`; `root_rules(&self) -> Result<Vec<RuleSource>>`; `replace_root_rule(&mut self, usize, &str) -> Result<()>`. `RuleSource` exposes `ordinal`, `raw`, `summary`. Save appends only intentional overrides to a bounded managed section or appends a new valid fragment, preserves original bytes outside owned edits, validates the real effective config, checks loaded root/include fingerprints, backs up the preimage, atomically replaces the target, and refreshes the loaded state. Rule replacement targets only the selected root rule and validates the full result; included advanced rules remain explicitly editable at their source rather than being flattened.

- [x] Add failing real-file tests for preserved custom text/CRLF/Unicode, effective reload of changed layout/input values, stale root and included-file rejection, invalid fragment rejection with unchanged bytes, and selected rule replacement preserving adjacent rules.
- [x] Run tests against missing/minimal implementation; retain RED evidence.
- [x] Implement the transaction API using same-directory staging and Windows atomic replace. Validate includes relative to the original config directory; no typed-Config rewrite.
- [x] Run targeted document tests and formatting. Root runs the whole suite after integration. Commit only owned files.

### Task 2: Controller, runtime identity and tray entry

**Owner:** lead. **Files:** `src/settings/controller.rs`, `src/settings/mod.rs`, `src/lib.rs`, `src/bin/settings.rs`, `src/main.rs`, `src/hooks/tray.rs`, `src/hooks/startup.rs`, `src/ipc/messages.rs`, `src/ipc/server.rs`, `Cargo.toml`.

**Consumes:** Task 1 and existing `IpcClient::send_raw`, pipe path, startup manager. **Produces:** bounded off-UI-thread runtime requests, observed daemon/config/build identity, explicit start/graceful stop/reload, and explicit daemon-path startup registration; tray launches app-relative settings without a shell/console.

- [x] Add failing tests for explicit startup executable targeting, request framing/timeouts and identity/config mismatch gating. Inspect actual current IPC handlers before choosing the smallest compatible identity response.
- [x] Implement `wiri-settings` GUI entry with `--config`, offline validation/self-test/render modes, and a native error path. Do not launch daemon on open.
- [x] Add optional configuration identity to the daemon's existing diagnostics/state response or a new read-only request; keep old IPC compatible. Stop/reload only the matching current-user/session daemon. Launch daemon with explicit config and no terminal.
- [x] Add Settings tray item and make own-settings windows unmanaged in the WM's production admission filter. Keep existing tray commands.
- [x] Run controller/IPC/startup tests and daemon regressions. Commit owned files.

### Task 3: Native settings pages and actual UI verification

**Owner:** lead. **Files:** `src/settings/ui.rs`, `src/settings/fields.rs`, `src/settings/render.rs` as needed.

**Consumes:** Task 1 transactions and Task 2 runtime controller. **Produces:** a real Win32 settings window with Home, Layout, Input & shortcuts, Applications, Displays & workspaces, Diagnostics.

- [x] Add focused tests for finite/ranged field conversion, duplicate shortcut validation, draft retention and selected-rule validation. Use actual production decoder results as the observable settings contract.
- [x] Implement field descriptions/units and draft projection from effective Config; generate fragments only for changed settings. Retain drafts across page changes; Revert reloads saved values, Save reports on-disk and runtime outcomes separately.
- [x] Build functional pages: Home lifecycle/startup and quick-start; layout gaps/width/border/focus/animations; input modifier/focus/delay/warp/help and common shortcut editor; selected root-rule native editor and common-rule creation; observed displays/workspaces and supported default configuration; validation/log/config/release actions in Diagnostics.
- [x] Use native labelled/tabbable controls, DPI-aware sizing, scrollable content and persistent Save/Revert/status area. Handle close-with-drafts, external conflicts, invalid config and unavailable daemon without discarding edits.
- [x] Render and inspect the actual native window at 96/192 DPI and compact bounds using an owned/private desktop or offscreen capture. Exercise real page selection, field editing, Save/Revert and resulting fixture files. No owner WM activation in UI tests.
- [x] Run full Rust suite, all-target checks, formatting and applicable packaging tests. Commit owned files.

### Task 4: Per-user setup, migration and release packaging

**Owner:** installer agent. **Files:** `packaging/windows/wiri.iss`, `scripts/package-windows.ps1`, related fixture tests/docs; optional `src/bin/install_helper.rs` and `src/settings/install.rs` if needed (tell lead exact module/bin registration). No shared Cargo/lib edits by agent.

**Consumes:** release `wiri.exe`, `wiri-ctl.exe`, `wiri-settings.exe`, package identity. **Produces:** real interactive `WiriSetup.exe`, per-user Install/Repair/Uninstall, Start Menu entries, Installed Apps metadata, a reversible single-install CLI migration and exact installation inventory.

- [x] Research official Inno Setup compiler/distribution; download only official, verify publisher/checksum evidence, isolate build tools in task scratch. A compiler is a build dependency, not a user app runtime.
- [x] Write/run failing behavior-level fixture checks for package composition, config-preserving upgrade/removal, spaces/Unicode paths, and preservation of unrelated PATH/startup entries. Configuration-only script declarations do not need mirror tests.
- [x] Implement setup at `%LOCALAPPDATA%\Programs\Wiri`, `PrivilegesRequired=lowest`, architecture-specific package, version identity, menu entries and uninstaller. No default launch/autostart. Only package-owned files may be removed; never recursively delete AppData config/data.
- [x] Support migration from the two `.local\bin` images using backups and one canonical executable/PATH strategy; decline unknown existing-file replacements. Preserve CLI usability and startup's enabled/disabled state, redirecting only a verified Wiri-owned startup target.
- [x] Build/test setup/repair/uninstall against owned temporary destinations and a test HKCU subtree or safe fixture profile. Agent must not migrate/install on the owner's actual account; lead handles the reviewed final installation.
- [x] Commit only owned files and report exact compiler path, build command, safeguards and any untested OS operations.

### Task 5: Review, package qualification and local installation

**Owner:** lead. **Files:** final docs, setup receipts, project wiki as appropriate.

- [x] Integrate independent changes; run actual ARM64 build, formatting, all-target checks, full Rust suite and setup fixture checks. Verify package identities and actual native renders.
- [x] Dispatch a fresh whole-change reviewer with spec, plan, diff, test evidence and Review Focus. Fix material findings with reproduction checks and rerun affected qualification.
- [x] Back up installed binaries, config/includes and app-owned registration preimages. Reconfirm hashes/startup/live state before migration; abort stale assumptions, preserve concurrent edits.
- [x] Install the reviewed per-user package without launching tiling, validate config/CLI, shortcuts/Installed Apps and Settings launch. Recheck config data and unrelated registration preimages. Keep backup and recoverable installer receipt.
- [x] Save source commits and report installed app/settings locations, how to open/configure, actual test results and any material remaining limitations. No push/merge/publication unless separately authorized.
