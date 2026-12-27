# Troubleshooting

A grab-bag of issues you may hit and how to recover.

## Startup

### "Another wiri instance is already running"

The IPC named pipe at `\\.\pipe\wiri_control_<user>_<session>` is held by another
process.  The name carries the user and the session, so the other instance is one
of your own, in the same session.  If you're sure wiri isn't running, the pipe may
be orphaned. Either:

```pwsh
wiri-ctl quit         # graceful shutdown of the other instance
# or
Get-Process wiri | Stop-Process
```

Then start wiri again.  The name of the pipe wiri listens on is in the log
(`IPC server starting on \\.\pipe\...`); `WIRI_PIPE` names another one.

### Startup seems stuck

If Windows takes more than two seconds to register window event hooks, Wiri
logs the pending operation and keeps waiting. For example, range `0x800B-0x800B`
tracks window location changes. Allow up to five minutes for the whole set
of hooks to register. The log includes the time each call took. If startup
stops, look for `Wiri stopped` and its cause before trying again.

### Where is wiri's log?

`wiri.exe` is a GUI-subsystem program: it has no console of its own, and
starting it from Explorer, the Run key or a shell opens no extra window.  Its
log is `%LOCALAPPDATA%\wiri\wiri.log`; the file is rotated at 4 MB and the
previous log is kept as `wiri.log.1`.  `RUST_LOG` and `-v` change the level
as before.

If Wiri disappears, search both files for `panic on`. A Rust panic records the
build, thread, source location and message before Wiri tries to restore the
desktop. A caught panic can also leave a record. A forced process termination
cannot run the panic hook. Check messages for private data before sharing them.

To watch the log live, start wiri from a shell with `-v`: it attaches to that
shell's console and shows the log there as well (closing that console then
stops wiri).  `wiri.exe -v 2> out.log` redirects it to a file instead.  A plain
`wiri` never attaches to a console.

### wiri was killed and some windows disappeared

Windows on other workspaces are hidden, and windows scrolled out of view are
parked below the screen.  If wiri is killed or crashes meanwhile, they stay
that way until wiri runs again.  Every hide is recorded in
`%LOCALAPPDATA%\wiri\hidden.json` (with the process id and window class, so a
recycled window handle is never touched).  Just start wiri again: it shows
those windows before it enumerates the desktop and tiles everything.
`wiri-ctl quit`, the tray menu and a panic do the same on the way out.  The same
file also records where every managed window was before wiri first moved it, and
a restarted wiri takes that over for the windows that are still there: `quit`
after a kill or a crash puts them back in their real places.  A window whose
place is not known and that an earlier killed wiri left off-screen is moved back
onto the work area (several of them cascaded, not stacked).

With `layout { hide-method "cloak" }` the windows of other workspaces are not hidden
but cloaked (still in the taskbar and Alt+Tab, not drawn).  If wiri is killed meanwhile
they stay cloaked; `hidden.json` marks them, and starting wiri again uncloaks them
before it enumerates the desktop.  If Windows does not offer the shell interfaces
cloaking needs, the log says "does not offer the shell interfaces" once and the
windows are hidden the plain way.

### Known hotkey conflicts on Windows

Windows reserves a handful of chords for the OS itself or its GPU/accessibility
stack.  `RegisterHotKey` may "succeed" but the OS still intercepts the
keystroke before wiri sees it, so the binding silently never fires.  The
common offenders:

| Chord                  | Captured by                                  |
|------------------------|----------------------------------------------|
| `Ctrl+Alt+Tab`         | Windows task switcher (accessibility); wiri's `focus-previous` is ``Ctrl+Alt+` `` instead |
| `Ctrl+Alt+Arrows`      | Intel HD Graphics + AMD Radeon rotation hotkeys (driver-level — wiri can't take them back) |
| `Win+anything`         | Windows shell reserves the Win modifier      |
| `Win+L`                | Lock workstation (unconditional)             |
| `Win+Shift+S`          | Snipping tool screenshot                     |
| `Win+D`                | Show desktop                                 |
| `Ctrl+Esc`             | Open Start menu                              |
| `Ctrl+Shift+Esc`       | Open Task Manager                            |

If a binding doesn't fire:

1. Run `wiri-ctl test-bindings` to confirm the daemon actually registered it
   (entries listed there survived `RegisterHotKey`; absent ones were rejected
   by Windows up front).
2. If the binding is listed but the chord still doesn't fire, suspect a system
   capture from the table above.  Rebind to a free chord in `config.kdl`.
3. For Ctrl+Alt+Arrows: open *Intel Graphics Control Panel → Options → Hot Keys*
   and disable rotation hotkeys (or, for Radeon, use *Radeon Settings → Hotkeys*).
   wiri logs a warning at startup when it detects either GPU stack on x86_64.

The default config (`resources/default_config.kdl`) uses `Ctrl+Alt+Space` and
`Escape` for the overview toggle rather than `Ctrl+Alt+Tab` for exactly this
reason.  `Escape` leaves overview (and resize mode) through wiri's low-level
keyboard hook, which sees the key without taking it away from the focused
application; it is deliberately *not* registered with `RegisterHotKey`, because
a registered `Escape` would be swallowed in every application.  For the same
reason it is not listed by `wiri-ctl test-bindings`.

### How to verify wiri received your keypress

Two tools help isolate "didn't fire" issues:

1. **`wiri-ctl test-bindings`** lists the active bindings, including the
   modifier mask, virtual key and action. With the low-level hook running,
   a binding can appear here even if its fallback registration failed.

2. **Dispatch log** — restart wiri with
   `RUST_LOG=wiri::backend::message_loop=trace .\wiri.exe -v 2>wiri.log`.
   Look for `KEYHOOK ->` when the low-level hook dispatches an action and
   `HOTKEY id=` when Windows delivers it through the fallback. Both appear
   in `%LOCALAPPDATA%\wiri\wiri.log`.

### A remapped shortcut fires twice

Wiri accepts shortcuts from remappers such as kanata. If the hook sees a
physical and an injected copy of the same held shortcut within 5 ms, it
consumes both and dispatches one action. Releasing and pressing again still
counts as a new press. Repeats from one source keep the binding's normal
repeat and cooldown settings.

If an action still runs twice, compare the two dispatch lines described above.
Include their timestamps, whether the remapper started first, and just the
affected mapping and bind in a report. Redact private paths, window titles and
command arguments. There is no need to share the full log or config.

### Hotkeys don't fire on ARM64

Check the startup log for `FAIL hotkey` and error 1409. It means Windows
already has a registration for that chord. On ARM64, as on x64, Wiri
requests `MOD_NOREPEAT` for fallback registrations with `repeat=false`.

Common conflicting tools: AutoHotkey scripts, Windows accessibility shortcuts,
PowerToys Always-On-Top.

### Config "watcher could not start"

`notify` failed to install its file-system watcher. wiri continues with the
config it loaded at startup; hot-reload is just disabled. Run with `-v` to see
the underlying OS error. Common causes:

- The config directory was removed after wiri started.
- The drive doesn't support change notifications (some network mounts).

A `wiri-ctl reload-config` still works.

### "wiri: config error" balloon, or my changes are not applied

The config file has an error, so wiri did not apply it (at startup it uses its defaults; after an edit the
previous config stays).  The balloon, the log (`%LOCALAPPDATA%\wiri\wiri.log`) and
`wiri-ctl validate-config` all say where: `...\config.kdl:12:5: error: unknown option 'gapz' in 'layout'
(did you mean 'gaps'?)` is line 12, column 5.  Fix the line and save; wiri re-reads the file about 200 ms
after the last change.  Typical causes:

- A misspelled option, section or action name (the message suggests the closest one).
- A Windows path in a string that does not start like a path: `spawn-sh "echo hi > C:\x.txt"` has the
  escape `\x`; write `\\` or use a raw string `r#"echo hi > C:\x.txt"#`.
- A `{` or a string that was never closed (the error points at the opening one).

A *warning* does not stop the file from loading: it says what wiri ignores (a niri option wiri does not
have, a bind that cannot work on Windows).  `wiri-ctl validate-config` lists them.

## Window behaviour

### A window keeps respawning at the wrong size

Some apps fight `SetWindowPos`. wiri retries up to three times; after the third
failure the window is auto-floated and stays where the app puts it. Look for
log lines like `auto-floated <hwnd> after 3 SetWindowPos failures`. Add a
window rule to make this explicit:

```kdl
window-rule {
    match app-id="^ProblemApp"
    open-floating true
}
```

### A UWP / Windows Terminal window goes blank after tiling

The `strip_frame_for_tiling` call removes Win32 frames, and a handful of apps
(Windows Terminal is the canonical example) won't repaint until they receive a
DWM frame extension. Enable shadow rendering, which also triggers a repaint:

```kdl
layout {
    shadow-enable true
}
```

### Columns are narrower than expected, or windows overlap

In the default `column-width-mode "proportional"` the screen is shared by at
most `max-visible-columns` columns (default 3): one window fills the screen,
two get halves, three get thirds, and further windows scroll in at a third.
`max-visible-columns 0` restores the old behaviour (every window gets an equal
share, down to `column-width / 2`).  Resize one column with
`wiri-ctl set-column-width 1/2` (`1/3`, `2/3`, `full`, `cycle`, `50%`, ...).

Some applications refuse to get narrower than a minimum width: Windows Terminal
needs about 460 px, while three columns on a 1366 px display are about 430 px
wide, so a terminal overlaps its neighbour.  Use `max-visible-columns 2` on
small displays.

### Borders aren't coloured on Windows 10

Coloured borders use `DWMWA_BORDER_COLOR`, which was added in Windows 11 build
22000. On Windows 10 wiri falls back to a wider visual gap for the focused
window — it still distinguishes focus, just less elegantly.

### Anti-cheat games (Valorant, Apex, etc.) crash on launch

The `WH_MOUSE_LL` global mouse hook trips kernel-mode anti-cheat. Quit wiri
before launching, or run wiri without the mouse hook:

```pwsh
.\wiri.exe --no-mouse-hook   # if the flag exists in your build
```

(If the flag isn't there yet, comment out the `start_mouse_hook(...)` call in
`src/main.rs` and rebuild — it's two lines.)

## IPC

### `wiri-ctl ...` says "wiri server busy or not running"

The pipe is unreachable. Either wiri isn't running, or the pipe wait timed out
under heavy IPC load. Bump the timeout:

```pwsh
wiri-ctl --timeout 30 state
```

If wiri *is* running, look for a deadlock — check `wiri-ctl state` for
suspicious `failed_position` entries or zero monitors.

### `wiri-ctl ...` says "wiri is busy"

wiri answers every request within 1.5 s.  This message means the engine lock
was still held after that time, typically because a layout pass is waiting on
an unresponsive window.  The request stays queued and takes effect when the
lock is free; repeat the command.  `%LOCALAPPDATA%\wiri\wiri.log` has a
`replying 'busy'` line each time it happens.

### JSON output instead of formatted text

Add `--json` if you wanted that, omit it if you didn't. Default is
human-formatted; `--json` is the explicit machine-readable opt-in.

## Build & development

### `cargo build` fails with "linker `link.exe` not found"

You need either the Microsoft Build Tools (with the Windows 10 SDK + the C++
build tools workload) or the `windows-msvc` toolchain installed via
`rustup target add aarch64-pc-windows-msvc`. The bundled `link.bat` is a
one-off `lld-link` wrapper for the original author's setup; it's not used by
`cargo build` and is gitignored.

### `--version` doesn't show the git commit hash

The `build.rs` script reads `git rev-parse --short HEAD`. If you're building
from a tarball (not a git checkout) it'll silently produce just the crate
version. If you're in a git checkout and still don't see the hash, the build
script cache is stale — delete `target/release/build/wiri-*` and rebuild.

## Reporting bugs

Open an issue at <https://github.com/jolionlands/wiri/issues> with:

- Windows version (`winver`)
- wiri version output (`wiri --version`)
- The full output of `wiri-ctl list-monitors`
- A minimal config that reproduces the issue
- The tail of `%LOCALAPPDATA%\wiri\wiri.log`
