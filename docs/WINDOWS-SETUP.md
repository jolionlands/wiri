# Windows setup

Download the file ending in `-setup.exe` from [Wiri releases](https://github.com/jolionlands/wiri/releases).
Choose `x86_64` for x64 or `aarch64` for Windows on ARM. The installer and
portable ZIP are unsigned. Compare the SHA-256 of your download with its
matching `.sha256` file or the release's `SHA256SUMS` before running it.

Wiri installs for the current user at `%LOCALAPPDATA%\Programs\Wiri`. Open
**Wiri Settings** from Start to configure it. Open **Wiri** only when you want
to start window management. Setup and repair do not start the daemon or enable
Start with Windows. No administrator rights or additional UI runtime are required.

Configuration stays at its existing location (normally `%APPDATA%\wiri`), and
logs stay under `%LOCALAPPDATA%\wiri`. Setup never recursively removes either
location. The bundled default configuration is an example under the application
directory, not a replacement for your settings.

Setup backs up verified older Wiri executables from `%USERPROFILE%\.local\bin`,
then removes those two competing executables. It adds the canonical application
directory to the current user's PATH without removing other entries or changing
the registry value kind. Open a new terminal for the PATH change. Existing
terminals can use the full path to `wiri-ctl.exe`. An existing enabled Wiri Run
entry is redirected only when its executable is verified as Wiri-owned; arguments
and registry kind are preserved. Disabled startup stays disabled. Unknown existing
images or startup targets make setup stop before migration.
Unknown or modified shortcuts and setup metadata also stop replacement. A
registered installation must be repaired at its existing location; uninstall it
before changing directories.

**Repair:** use Wiri's Modify action in Installed Apps, or rerun the retained
`WiriSetup.exe` in the recovery folder. Repair restores missing package files and
refuses to replace modified files whose bytes no longer match the installation
receipt. Uninstall removes package-owned files, its PATH entry and a Run entry
that still targets the installed daemon. It preserves configuration, logs,
snapshots, unknown files and recovery backups.

Recovery folders under `%LOCALAPPDATA%\wiri\setup-recovery` contain the setup
executable, exact PATH/startup preimages, a raw byte/type snapshot of the existing
Installed Apps values, and previous package files/shortcuts. Keep them until you
have validated the new version. They are intentionally retained after removal.
Do not run both the recovered and installed daemon. For rollback, uninstall the
new application, copy the backed-up executables back to their recorded original
locations, and restore only the recorded Wiri-owned startup value if it was
enabled. The recorded PATH preimage is evidence; merge any later unrelated PATH
changes instead of overwriting them.

## Build

Build the three release binaries for a single target, then package them:

```powershell
$env:CARGO_TARGET_DIR = 'C:\path\to\target'
cargo build --release --target aarch64-pc-windows-msvc --bins -j2
.\scripts\package-windows.ps1 -Bin "$env:CARGO_TARGET_DIR\aarch64-pc-windows-msvc\release" `
  -Out .\.scratch\packages -Target aarch64-pc-windows-msvc -Version 0.3.1 `
  -BuildCommit (git rev-parse HEAD) -Compiler 'C:\path\to\Inno Setup\ISCC.exe'
```

Use `x86_64-pc-windows-msvc` for x64. Every component's PE architecture is checked.
The output includes the actual installer, SHA-256 and a JSON component inventory
with source commit, product version and target. A local build stays unsigned.
The release workflow uses the same packager and tests the installed files,
Start Menu links and uninstall on each native Windows runner.

Obtain Inno Setup only from its [official downloads](https://jrsoftware.org/isdl.php).
Verify a valid Authenticode signature with publisher **Pyrsys B.V.** using the
[official verification instructions](https://jrsoftware.org/isdl-verify.php).
Its own installer supports `/PORTABLE=1 /CURRENTUSER /NOICONS /TASKS=""` and an
explicit `/DIR=...`, keeping the build tool outside the application installation.
See the [portable-mode documentation](https://jrsoftware.org/ishelp/topic_technotes.htm).
The compiler is a build dependency; it is never bundled with Wiri.
The qualified compiler's download/signature evidence is recorded in
`packaging/windows/inno-toolchain.json`.

## Isolated qualification

```powershell
.\scripts\ci\test-windows-setup.ps1 -Compiler 'C:\path\to\Inno Setup\ISCC.exe'
```

This creates deliberately non-runnable PE fixtures. It builds and runs a distinct
fixture installer with a unique Installed Apps ID, Start Menu group and HKCU
`Software\Wiri\InstallerFixtures\<id>` registry subtree. The fixture compiler
binds all migration, recovery and application paths to a newly owned marker
directory. Production installers do not accept fixture redirection parameters.
The test retains filesystem evidence under `.scratch\windows-setup-<id>` and
checks that the actual account PATH and Wiri startup value remain exact.
The private-desktop preview additionally exercises the native Welcome, destination
and Ready pages with their actual Next buttons, captures only those setup windows
using `PrintWindow`, and closes only the processes it started. It never clicks
Install or switches the owner's desktop:

```powershell
.\scripts\ci\test-windows-setup-preview.ps1 -SetupPath '<fixture setup exe>' -FixtureRoot '<its marked fixture root>'
```

The local packager names the installer `WiriSetup-<version>-<arch>-<commit>.exe`.
Release downloads use `wiri-v<version>-<target>-setup.exe`. Double-click the
installer for interactive setup. For an unattended installation, verify the
file first. This example uses the ARM64 release.

```powershell
& .\wiri-v0.3.1-aarch64-pc-windows-msvc-setup.exe /CURRENTUSER /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /SP- /LOG="C:\path\setup.log"
```

The same flags apply to repair; add `/REPAIR`. Use the Installed Apps removal
action for uninstall. Setup never offers a post-install daemon launch. Fixture
tests exercise real registry APIs under their dedicated branch; production
`HKCU\Environment` and the actual `Run` entry are deliberately left untouched
until the final installation is reviewed.
