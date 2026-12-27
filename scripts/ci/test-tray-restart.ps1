param(
    [Parameter(Mandatory=$true)][string]$DaemonImage,
    [Parameter(Mandatory=$true)][string]$EvidenceRoot
)
# Windows PowerShell 5.1. All input is posted to owned private-desktop windows.
$ErrorActionPreference = 'Stop'
$root = (New-Item -ItemType Directory -Path $EvidenceRoot).FullName
$image = Join-Path $root 'wiri.exe'
Copy-Item -LiteralPath $DaemonImage -Destination $image
$witness = Join-Path $root 'witness.exe'
$code = [IO.File]::ReadAllText("$PSScriptRoot/private-desktop.cs") + [Environment]::NewLine +
    [IO.File]::ReadAllText("$PSScriptRoot/private-desktop-tray.cs")
Add-Type -TypeDefinition $code -ReferencedAssemblies 'System.Drawing','System.Core'
if ([WiriNativeDesktop]::WithinParentLifetime(100, 0, 99) -or
    [WiriNativeDesktop]::WithinParentLifetime(100, 120, 121) -or
    ![WiriNativeDesktop]::WithinParentLifetime(100, 0, 101) -or
    ![WiriNativeDesktop]::WithinParentLifetime(100, 120, 110)) {
    throw 'Process ownership must reject a stale parent ID and admit a replacement born before exit.'
}
Add-Type -TypeDefinition ([IO.File]::ReadAllText("$PSScriptRoot/private-desktop-witness.cs")) -OutputAssembly $witness -OutputType WindowsApplication

$id = [Guid]::NewGuid().ToString('N')
$pipe = '\\.\pipe\wiri_restart_' + $id
$first = Join-Path $root 'original.kdl'
$active = Join-Path $root 'selected config.kdl'
$marker = Join-Path $root 'startup.txt'
$environment = @{
    WIRI_PIPE = $pipe
    WIRI_CONFIG = $first
    WIRI_RESTART_PARENT = $null
    WIRI_TRAY_TEST_MARKER = $marker
    NIRI_CONFIG = $null
    APPDATA = (New-Item -ItemType Directory "$root/roaming").FullName
    LOCALAPPDATA = (New-Item -ItemType Directory "$root/local").FullName
    WIRI_SNAPSHOT_DIR = "$root/snapshots"
}
foreach ($path in $first, $active) {
    [IO.File]::WriteAllLines($path, [string[]]@(
        'layout { gaps 8; }', 'animations { off; }', 'binds { }',
        'spawn-sh-at-startup "echo started>>\"%WIRI_TRAY_TEST_MARKER%\""'
    ))
}
$session = [WiriNativeDesktop]::new($id, @($image, $witness))
$windows = @()
$daemon = $null
$report = [ordered]@{ sha256 = (Get-FileHash -LiteralPath $image).Hash; daemons = @(); restart_ms = @() }

function Wait-Condition([scriptblock]$Check, [string]$Failure) {
    $timer = [Diagnostics.Stopwatch]::StartNew()
    do {
        if (& $Check) { return }
        Start-Sleep -Milliseconds 25
    } while ($timer.ElapsedMilliseconds -lt 15000)
    throw $Failure
}
function Request([string]$Type, [hashtable]$Fields = @{}) {
    $message = @{type=$Type}
    if ($Fields.Count) { $message.data = $Fields }
    $json = $message | ConvertTo-Json -Compress
    $reply = [WiriNativeDesktop]::Request($pipe, $daemon.Id, $json) | ConvertFrom-Json
    if (!$reply.success) { throw "Request $Type failed ($($reply.error))" }
    $reply.result
}
function Wait-Ready {
    Wait-Condition {
        try { (Request 'settings_status').pid -eq $daemon.Id } catch { $false }
    } 'The expected process did not take the private pipe.'
    $report.daemons += $daemon.Id
}
function Read-Layout {
    $workspaces = (Request 'workspaces').workspaces
    $tiles = (Request 'windows').windows
    $state = foreach ($window in $windows) {
        $tile = $tiles | Where-Object id -eq $window.handle.ToInt64()
        if (!$tile) { throw 'A fixture window is missing from Wiri.' }
        $ws = $workspaces | Where-Object id -eq $tile.workspace_id
        [ordered]@{
            id = $tile.id
            workspace = $ws.idx
            name = $ws.name
            active = $ws.is_focused
            slot = $tile.layout.pos_in_scrolling_layout
            fullscreen = $tile.is_fullscreen
            floating = $tile.is_floating
            visible = $session.FindWindow($window.process,'WiriLifecycleWitness') -eq $window.handle
        }
    }
    $state | ConvertTo-Json -Depth 4 -Compress
}

try {
    # A GUI process has no stderr. Fail before desktop ownership and verify
    # the top-level error (including its cause) reaches the real file logger.
    $invalid = $environment.Clone()
    $invalid.WIRI_RESTART_PARENT = 'invalid'
    $failed = $session.Launch($image, @(), $invalid)
    if (!$failed.Wait(15000) -or $failed.ExitCode -eq 0) { throw 'Malformed restart was accepted.' }
    if (!(Select-String -LiteralPath "$root/local/wiri/wiri.log" -Pattern 'Wiri stopped: Restart failed: .+' -Quiet)) {
        throw 'Startup failed without logging the cause.'
    }
    $report.startup_failure_logged = $true

    foreach ($number in 1..3) {
        $process = $session.Launch($witness, @(), $environment)
        Wait-Condition { $session.FindWindow($process,'WiriLifecycleWitness') -ne [IntPtr]::Zero } 'No fixture window.'
        $windows += [pscustomobject]@{process=$process; handle=$session.FindWindow($process,'WiriLifecycleWitness')}
    }
    $daemon = $session.Launch($image, @('--config',$first,'--no-startup-overlay'), $environment)
    Wait-Ready
    Wait-Condition { (Test-Path -LiteralPath $marker) -and @((Request 'windows').windows).Count -eq 3 } 'Initial startup failed.'
    $null = Request 'run_action' @{ name = 'load-config-file'; args = @($active) }
    Wait-Condition { (Request 'settings_status').config_path -eq $active } 'Cannot change the active config.'
    $hwnd = $windows[0].handle.ToInt64()
    $floating = $windows[1].handle.ToInt64()
    $null = Request 'run_action' @{ name = 'move-window-to-floating'; args = @('--id', [string]$floating) }
    $null = Request 'run_action' @{ name = 'move-window-to-workspace'; args = @('--window-id', [string]$hwnd, '2') }
    $null = Request 'switch_workspace' @{id=2}
    $null = Request 'run_action' @{ name = 'set-workspace-name'; args = @('Second') }
    $null = Request 'focus_window' @{window_hwnd=$hwnd}
    $null = Request 'run_action' @{ name = 'fullscreen-window'; args = @('--id', [string]$hwnd) }
    Wait-Condition {
        $s = Read-Layout | ConvertFrom-Json
        $s[0].active -and $s[0].workspace -eq 2 -and $s[0].name -eq 'Second' -and
            $s[0].fullscreen -and $s[0].visible -and $s[1].floating -and !$s[1].visible -and !$s[2].visible
    } 'The two-workspace fixture did not settle.'
    $before = Read-Layout
    $report.before = @($before | ConvertFrom-Json | ForEach-Object { $_ })

    # Only the fixture's copy is renamed. Simulate an unavailable replacement
    # and require the original process to keep serving its entire layout.
    $blocked = Join-Path $root 'restart-blocked.exe'
    Rename-Item -LiteralPath $image -NewName 'restart-blocked.exe'
    try {
        $session.ChooseTrayItem($daemon, 'Restart Wiri')
        Wait-Condition {
            Select-String -LiteralPath "$root/local/wiri/wiri.log" -SimpleMatch 'Tray: restart failed, keeping this session' -Quiet
        } 'The failed launch did not leave the original daemon running.'
        if ((Request 'settings_status').pid -ne $daemon.Id -or (Read-Layout) -ne $before) {
            throw 'Launch failure changed the running session.'
        }
        $report.failed_launch_preserved = $true
    } finally {
        Rename-Item -LiteralPath $blocked -NewName 'wiri.exe'
    }
    foreach ($attempt in 1..2) {
        $handoff = [Diagnostics.Stopwatch]::StartNew()
        $session.ChooseTrayItem($daemon, 'Restart Wiri')
        if (!$daemon.Wait(15000) -or $daemon.ExitCode -ne 0) { throw 'The old daemon did not exit cleanly.' }
        $timer = [Diagnostics.Stopwatch]::StartNew()
        do {
            $next = $session.Replacement($daemon)
            if (!$next) { Start-Sleep -Milliseconds 10 }
        } while (!$next -and $timer.ElapsedMilliseconds -lt 15000)
        if (!$next) { throw 'No owned replacement was launched.' }
        $daemon = $next
        Wait-Ready
        if ((Request 'settings_status').config_path -ne $active) { throw 'Restart lost the selected config.' }
        Wait-Condition { (Read-Layout) -eq $before } 'Restart changed workspace, tile, fullscreen or visibility state.'
        $report.restart_ms += $handoff.ElapsedMilliseconds
        $report["after$attempt"] = @(Read-Layout | ConvertFrom-Json | ForEach-Object { $_ })
    }
    $session.ChooseTrayItem($daemon, 'Quit Wiri')
    if (!$daemon.Wait(5000) -or $daemon.ExitCode -ne 0) { throw 'Tray Quit did not exit cleanly.' }
    $report.startup_count = @(Get-Content -LiteralPath $marker).Count
    if ($report.startup_count -ne 1) { throw 'The startup command did not run exactly once.' }
    if (![WiriNativeDesktop]::PipeAbsent($pipe)) { throw 'The private pipe is still being served.' }
    foreach ($window in $windows) {
        Wait-Condition { $session.FindWindow($window.process,'WiriLifecycleWitness') -eq $window.handle } 'Quit left a hidden window.'
    }
} catch {
    if ($daemon -and $daemon.Alive) {
        try { $report.last_layout = Read-Layout | ConvertFrom-Json } catch { Write-Warning $_ }
    }
    throw
} finally {
    if ($daemon -and $daemon.Alive) {
        try { $null = Request 'quit'; $null = $daemon.Wait(4000) } catch { Write-Warning $_ }
    }
    foreach ($window in $windows) {
        if ($session.WindowExists($window.process, $window.handle)) {
            $session.CloseWindow($window.handle)
            $null = $window.process.Wait(2000)
        }
    }
    $session.Dispose()
    $report.cleanup = @($session.ForcedCleanup)
    $report | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath "$root/result.json" -Encoding UTF8
}
if ($report.cleanup.Count) { throw 'A fixture process needed forced cleanup.' }
Write-Output 'Failed launch, two tray restarts and Quit passed on a private desktop.'
