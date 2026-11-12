# Native Settings

Open **Wiri Settings** from Start, run `wiri-settings.exe`, or click Wiri's tray icon. Settings runs only while its window is open and does not start the manager automatically. Use **Start Wiri** when ready. **Stop Wiri** requests graceful shutdown and confirms the known process has exited.

The default config is `%APPDATA%\wiri\config.kdl`. A normal first launch creates the bundled default only when this implicit path is missing. `--config <file>`, `WIRI_CONFIG`, and `NIRI_CONFIG` retain the daemon's lookup order; a missing explicit path is diagnosed and never silently created. Validation and preview commands do not create configs.

The pages cover:

- **Home:** current status, Start/Stop, startup, quick configuration links and a compact guide to the saved shortcuts. The complete reference is on Input & shortcuts; build/config identity and paths are on Diagnostics.
- **Layout:** gaps, column sizes, borders, focus rings and animations, with units and ranges.
- **Input & shortcuts:** modifiers, mouse focus and pointer behavior; stage additions or explicit replacements for the listed common actions. Advanced action arguments stay in KDL.
- **Applications:** create executable-name rules, or select a root rule and choose **Edit selected rule** for opening mode, an existing named workspace and width. The rule's matching conditions and advanced content remain intact. The KDL editor is available for advanced changes. Included rules remain in their source files. Match preview uses the latest manager snapshot.
- **Displays & workspaces:** supported global workspace defaults and observed displays/workspaces. Gap and width defaults are on Layout; named workspace and per-display authoring uses advanced config. Windows controls resolution and refresh rate.
- **Diagnostics:** located validation errors and warnings, build/config/log paths, backup location and the official release link. Updates are manual; this build does not contain an automatic updater.

Page navigation retains drafts. **Stage** queues a shortcut or rule; **Save changes** validates and commits all staged page changes together. Stage an unfinished shortcut or rule form before saving or selecting a different rule. **Revert** discards all drafts and reloads disk. Closing offers Save, Discard or Cancel for pending edits, including unstaged forms. Tab navigation scrolls focused controls into view. Wiri's normal shortcuts and fallback registrations pause while Settings owns the foreground, including its dialogs.

Settings follows the Windows app light/dark preference and accent color, including its titlebar, navigation, buttons, fields and dropdown arrows. Appearance changes refresh the window while retaining drafts and scroll position. Windows high-contrast colors take priority. This changes Settings' appearance; the window manager's configurable border/focus-ring colors remain part of your configuration.

Saves preserve source comments, advanced settings, rule order and user includes. Scalar changes use immutable same-directory include parts; app rules stay editable in the root. Each changed root has a preimage `.bak`. Keep generated `.kdl` parts with the config. Files accumulate until manually reviewed; no automatic compaction is performed. A changed root or included file rejects Save and retains the draft. As with an optimistic file transaction, an editor that replaces the root by rename in the tiny gap after the last fingerprint check can still race with replacement.

Startup is per user and always targets the matching daemon with the selected config. An entry belonging to another executable/config or an unreadable registry value is preserved and diagnosed. If running build/config identity differs, Settings can save disk changes but refuses control of that instance. A save reports disk success separately from confirmed reload; an invalid reload leaves Wiri's previous good config active. If configuration saves but a combined startup change fails, the status reports both the startup failure and skipped manager reload.

For developers, `wiri-settings --validate --config <file>` is read-only. `--self-test <new-directory>` exercises real controls using isolated fixtures. `--render <file.bmp> --config <file> --page 0 --dpi 192 --theme dark` captures only the preview's own window offscreen. `--theme system` is the normal default; `light` and `dark` permit comparison without changing Windows settings. High contrast still takes priority. The DPI argument is an authored preview scale, not proof of physical mixed-monitor behavior. See the implementation plan's verification record and the private-desktop qualification script for lifecycle evidence.
