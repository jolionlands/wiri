# Wiri as a first-class Windows app

Date: 2026-11-11. Status: approved, implemented and installed locally. The subsequent system-theme and compact-Home request is specified in `2026-11-11-system-theme-home.md`; qualification and installation evidence is in `docs/NATIVE-SETTINGS-VERIFICATION.md`.

## Intent

Make the existing Wiri window manager easy to find, install, configure, diagnose, and remove on the owner's Windows laptop. Follow the reference app's native settings and Save/Revert behavior, and the reference launcher's clear separation between release delivery and runtime settings. Preserve Wiri's small background footprint.

The owner asked for a first-class setup and configuration UI and authorized implementation with “do it.” The native Rust approach and delivery boundaries below were implemented in an isolated worktree.

## Pre-migration installation audit

These paths describe the verified original installation. The delivered app is now at `%LOCALAPPDATA%\Programs\Wiri`, with Start Menu and Installed Apps registration; the existing Roaming configuration stays in place.

- Host: windows-arm-host, Windows ARM64. Both installed PE binaries are ARM64.
- Daemon: `%USERPROFILE%\.local\bin\wiri.exe`.
- CLI: `%USERPROFILE%\.local\bin\wiri-ctl.exe`.
- Both report `0.1.0 (commit 8159b8f)`.
- Config: `%APPDATA%\wiri\config.kdl`. The installed offline validator accepts it.
- Log: `%LOCALAPPDATA%\wiri\wiri.log`.
- Wiri was stopped at inspection. No Wiri Run-key value, named scheduled task, Start Menu shortcut, or Installed Apps record was found in the inspected per-user/system locations.
- Source repository: `%USERPROFILE%\Development\tools\WM\wiri`. Its main checkout contains substantial existing uncommitted edits and must be preserved.
- Existing worktree: `.claude\worktrees\wiri-shine`, branch `wiri/multimon-20261031`, HEAD `032973e`, with unrelated untracked files. Cached `origin/main` is `e5dc95b`.
- Proposed source decision: branch the setup/settings work from verified upstream main (currently cached `e5dc95b`, a descendant of installed `8159b8f`), in a separate workspace. Leave the dirty checkout and unmerged multi-monitor branch intact. Incorporating that branch is separate work; the settings delivery does not imply it has shipped. If upstream advances before implementation, inspect that delta before choosing the pinned baseline.

`INSTALLATION-AUDIT.json` holds timestamped local paths, installed hashes, and readback-verified inventory. Older July wiki claims that Wiri is uninstalled are superseded by these local observations. October test-laptop-only execution notes predate local November 4 daemon logs. Documentation's `--register-startup` examples disagree with the source's `--register-autostart`; correct the documentation when implementing setup.

## Approaches

1. **Native Windows app in the Rust repository — recommended.** Add `wiri-settings.exe` with real Windows controls, separate from the daemon. Reuse the existing windows crate, decoder, config search rules and named-pipe client. No continuously running web server or browser engine. Native UI implementation takes more care, especially keyboard navigation and DPI handling.
2. **WebView settings app.** Easier to style and extend visually, but adds a UI runtime, bridge, packaging and update surface. Prefer only if the owner prioritizes a custom interface over the existing lightweight native approach.
3. **Tray and packaging only.** Smaller delivery, but opening a config file still does not fulfill everyday configuration through a UI.

## Recommended first delivery

Deliver one usable native application and installation path, rather than a visual shell with inactive controls.

### Setup and discovery

- A versioned ARM64 package for this laptop, with x64 packaging supported from the same source.
- A normal per-user setup window, requiring no administrator privileges. Default app location: `%LOCALAPPDATA%\Programs\Wiri`; data stays in its existing Roaming/Local AppData locations.
- Start Menu entries for Wiri and Wiri Settings; an Installed Apps entry with repair/removal. Starting Settings alone must not start tiling.
- Optional Start with Windows, initially reflecting the user's existing disabled state. The settings controller must register the daemon path, not its own `current_exe`.
- Preserve existing config and includes. Back up the two installed binaries and affected app-owned registration values before migrating from `.local\bin`. Keep CLI compatibility using a single deliberate PATH/launcher strategy, without leaving a second competing daemon installation.
- Use a well-established installer or an owned native setup helper. Exact installer technology is left to implementation research; acceptance requires a real interactive setup, upgrade, and removal path, with no terminal popup.

### Settings window

- **Home:** observed running/stopped state, version/build, active paths, Start Wiri, Stop Wiri, startup checkbox, and a quick-start guide showing actual shortcuts. Stop uses graceful IPC and must not close applications. Clearly show connection or version mismatch errors.
- **Layout:** inner/outer gaps, default column width/preset, border and focus-ring visibility/width/color, and animation enable/speed settings supported by the decoder. Present each setting's unit and accepted range.
- **Input:** modifier choice, focus follows mouse, focus delay, pointer warp, startup hotkey help, and the effective shortcut reference. For the first delivery, include an editor for a documented set of common actions with duplicate/chord validation; full arbitrary action authoring remains an advanced-config workflow.
- **Applications:** list existing window rules and let the user create/edit common match rules for floating, opening workspace, and width. Match preview uses observed window metadata. Preserve advanced rule content the UI does not own; show an explicit Open advanced config action for unsupported fields.
- **Displays and workspaces:** show observed output/workspace state, let users configure the existing supported gap/width and workspace defaults, and explain unavailable display capabilities. First delivery must not claim to change Windows resolution, refresh rate, or virtual-desktop behavior beyond Wiri's existing APIs.
- **Diagnostics and About:** version/build identity, config validation messages with file/line/column, log/config folder buttons, and release/download links. An unavailable daemon is a useful stopped state, not a modal-error loop.

Exact widget composition and the final supported field list are builder decisions bounded by the production decoder and existing IPC. Unsupported controls must not be presented as functional. Any proposed reduction from the concrete pages above should be surfaced before implementation.

### Save and Revert

- Retain unsaved page drafts while navigating. Save changes validates the complete effective configuration, then writes only the intended change and reports its actual result. Revert reloads saved values. Closing with unsaved edits gives a clear choice.
- Retain comments, unknown/advanced blocks, rule ordering, and include behavior. Use the current parser/source positions for targeted edits, or a clearly delimited final UI-owned override section only where its semantics are proven. Do not serialize a default-filled typed Config over the user's document.
- Protect against external edits between load and save. A conflict keeps the draft and asks the user to reload/reconcile; it must not silently overwrite a text editor's work.
- Use same-directory staged writes and atomic replacement with a preimage backup. Validate with the actual decoder and original include base before activation; included-file changes must be considered in the conflict check.
- If Wiri is running, distinguish Saved on disk from Successfully reloaded. Existing last-good-config behavior remains in force. If stopped, saving must not start it.

### Tray integration

- Add Settings to the existing tray, and use a convenient discoverable click action without removing access to current commands.
- Launch the matching companion through an explicit app-relative path. Ensure Wiri does not tile or hotkey-capture its own settings window in ways that prevent configuration.
- The controller opens on demand; closing it leaves only the existing daemon running. No new periodic background polling when the UI is closed.

## Updates

The initial app exposes installed build identity and an official release link/manual update path. the reference launcher is an architectural reference, not an existing Wiri updater to enable. Automatic updates require a separately qualified download, publisher trust, staged replacement, normal shutdown, startup verification and rollback flow. Release signing/distribution credentials are not currently established by this inspection. Do not represent a remote checksum alone as publisher authentication or ship a nonfunctional Check for updates control.

## Constraints and boundaries

- Preserve existing user windows, terminals, other desktop tools, and all unrelated source changes. Track and clean up only owned test processes/windows.
- Opening settings/setup previews must not start the manager or reorganize the owner's desktop. Run any tiling/lifecycle test on an isolated desktop or the established test-laptop test host until a live-owner run is explicitly within the agreed scope.
- Standard user integrity is the default. No administrative scheduled task, uiAccess bypass, service, or unsolicited UAC flow.
- Keep existing KDL, config lookup precedence and pipe protocol compatible. Diagnose a daemon using a different explicit config path instead of silently editing a different file.
- Use the reference app as a behavior/design reference; no unrelated game or launcher changes.
- Use local source and verified installed state as evidence. Do not overwrite the dirty checkout or assume historical wiki paths are current.

## Acceptance and verification

1. Fresh setup, repair, upgrade and uninstall succeed in owned test destinations with spaces/non-ASCII paths; existing config/includes and unrelated Run/PATH/shortcut entries remain exact. Removal preserves user data unless the user explicitly selects deletion.
2. The actual ARM64 settings window renders correctly at 96 and 192 DPI and compact dimensions. Inspect real renders; exercise keyboard focus, labels and navigation, page draft retention, Save, Revert and conflict/error feedback.
3. Targeted production-code tests cover config preservation, included-file conflicts, validation failures, atomic-write failures, correct startup target, and stopped/running/version-mismatched IPC behavior. Avoid tests that merely duplicate widget wiring.
4. In an owned desktop/session, verify settings startup does not launch the daemon, tray Settings opens the matching companion, successful reload is observed, graceful stop leaves application windows intact, and closing the UI removes its resources.
5. Run required formatting/build checks and relevant existing Rust tests on the qualified host. Report precisely which desktop/hardware scenarios were actually exercised; source tests do not establish live WM parity.
6. Record the final package/component hashes, backup locations, installed path, startup state and config preservation result before claiming installation complete.

## Review status

A fresh Windows/Rust builder review identified two planning questions: native versus WebView selection, and the source baseline. The baseline is now an explicit proposed builder decision above. Native versus WebView remains the pending owner preference; no other blocking product question was identified.

This proposal is a concrete recommendation awaiting the owner's direction and design approval. No product code, dependencies, startup values, installed images or user config have been changed. Implementation planning follows approval. Once the approach is accepted, move the approved design into the isolated repository's `docs/superpowers/specs/` directory and commit it there before implementation planning.

Owner approval: 2026-11-11, 'do it'; the follow-up confirms Wiri has also been used on this laptop. Native approach and implementation are authorized. Source baseline verified against origin HEAD: e5dc95bd64dc4a317ba15491fa349ef2b76f9ea1.
