param(
    [Parameter(Mandatory=$true)][string]$DaemonImage,
    [Parameter(Mandatory=$true)][string]$EvidenceRoot
)
$ErrorActionPreference = 'Stop'
if (Test-Path -LiteralPath $EvidenceRoot) { throw 'Use a new fixture directory.' }
$root = (New-Item -ItemType Directory -Path $EvidenceRoot).FullName
$image = (Get-Item -LiteralPath $DaemonImage).FullName
$fixture = Join-Path $root 'witness.exe'
Add-Type -TypeDefinition ([IO.File]::ReadAllText("$PSScriptRoot/private-desktop.cs")) -ReferencedAssemblies 'System.Drawing','System.Core'
Add-Type -TypeDefinition ([IO.File]::ReadAllText("$PSScriptRoot/private-desktop-witness.cs")) -OutputAssembly $fixture -OutputType WindowsApplication
$id = [Guid]::NewGuid().ToString('N')
$pipe = '\\.\pipe\wiri_islands_placement_' + $id
$config = Join-Path $root 'config.kdl'
$environment = @{
    WIRI_PIPE = $pipe
    WIRI_CONFIG = $config
    NIRI_CONFIG = $null
    APPDATA = (New-Item -ItemType Directory "$root/roaming").FullName
    LOCALAPPDATA = (New-Item -ItemType Directory "$root/local").FullName
    WIRI_SNAPSHOT_DIR = "$root/snapshots"
}
$session = [WiriNativeDesktop]::new($id, @($image, $fixture))
$windows = @()
$daemon = $null
$report = [ordered]@{ daemon_sha256 = (Get-FileHash -LiteralPath $image).Hash }

function Write-Config([int]$Gap) {
    [IO.File]::WriteAllLines($config, [string[]]@("layout { gaps $Gap; }",'animations { off; }','binds { }'))
}
function Wait-Until([scriptblock]$Condition, [string]$Failure) {
    $timer = [Diagnostics.Stopwatch]::StartNew()
    do {
        if (& $Condition) { return }
        Start-Sleep -Milliseconds 40
    } while ($timer.ElapsedMilliseconds -lt 8500)
    throw $Failure
}
function New-Witness([string]$Class, [string[]]$Arguments) {
    $process = $session.Launch($fixture, $Arguments, $environment)
    Wait-Until { $session.FindWindow($process, $Class) -ne [IntPtr]::Zero } "Owned $Class was missing."
    [pscustomobject]@{ process = $process; window = $session.FindWindow($process, $Class) }
}
function Request([string]$Type, [hashtable]$Fields = @{}) {
    $request = @{type = $Type}
    if ($Fields.Count) { $request.data = $Fields }
    $reply = [WiriNativeDesktop]::Request($pipe, $daemon.Id, ($request | ConvertTo-Json -Compress)) | ConvertFrom-Json
    if (!$reply.success) { throw "The private daemon rejected $Type ($($reply.error))." }
    $reply.result
}
function Find-Tile($Witness) {
    (Request 'windows').windows | Where-Object { $_.id -eq $Witness.window.ToInt64() }
}
function Bounds($Witness) { $session.Edges($Witness.window) -join ',' }
function Visible($Witness) { $session.FindWindow($Witness.process, 'WiriLifecycleWitness') -eq $Witness.window }
function Hide-ForProbe($Witness) {
    $session.HideWindow($Witness.window)
    Wait-Until { !(Visible $Witness) } 'The owned HWND did not become hidden.'
}
function Slot($Tile) { "$($Tile.workspace_id)/" + ($Tile.layout.pos_in_scrolling_layout -join ',') }
function Arrange([int]$Gap) {
    $before = Bounds $peer
    Write-Config $Gap
    $null = Request 'reload_config'
    Wait-Until { (Bounds $peer) -ne $before } 'The ordinary peer did not receive the changed layout.'
}

try {
    Write-Config 8
    $source = New-Witness 'WiriLifecycleWitness' @()
    $windows += $source
    $session.ParkSource($source.window)
    $peer = New-Witness 'WiriLifecycleWitness' @()
    $windows += $peer
    $shell = New-Witness 'Progman' @('--wallpaper-host')
    $windows += $shell
    $daemon = $session.Launch($image, @('--config',$config,'--no-autostart','--no-startup-overlay','--no-tray'), $environment)
    Wait-Until { try { (Find-Tile $peer) -ne $null } catch { $false } } 'The daemon did not tile the private peer.'
    $report.new_bound_excluded = $null -eq (Find-Tile $source)
    # Let the normal 6 x 750 ms startup reconciliation fall idle. Removing
    # the property itself sends no WinEvent.
    Start-Sleep -Seconds 5
    $session.ReleaseSource($source.window)
    Wait-Until { (Find-Tile $source) -ne $null -and $session.Edges($source.window)[0] -gt -5000 } 'A released new source did not acquire a tile.'
    # Hold the left tile so the peer must actually move from column two to
    # column one. No vacant column can satisfy this check.
    if ((Find-Tile $source).layout.pos_in_scrolling_layout[0] -gt (Find-Tile $peer).layout.pos_in_scrolling_layout[0]) {
        $source, $peer = $peer, $source
    }
    $originalSlot = Slot (Find-Tile $source)
    $report.slot_before = $originalSlot
    $report.peer_slot_before = Slot (Find-Tile $peer)
    $report.peer_before = Bounds $peer
    $activations = $session.Activations($source.window)
    $session.ParkSource($source.window)
    $report.parked = Bounds $source
    Arrange 48
    $report.after_arrange = Bounds $source
    $report.peer_after = Bounds $peer
    $report.held_count = @((Request 'windows').windows).Count
    $report.peer_slot_alone = Slot (Find-Tile $peer)
    $report.park_held = $report.parked -eq $report.after_arrange -and $null -eq (Find-Tile $source)
    $report.held_activations = $session.Activations($source.window) - $activations
    $null = Request 'switch_workspace' @{ id = 2 }
    $workspace = @((Request 'workspaces').workspaces | Where-Object is_focused)[0]
    if (!$workspace -or $workspace.idx -ne 2) { throw 'The private daemon could not select workspace 2.' }
    $session.ReleaseSource($source.window)
    Wait-Until { (Find-Tile $source) -ne $null } 'Previously admitted game did not return after property removal.'
    $report.release_preserved_workspace = @((Request 'workspaces').workspaces | Where-Object is_focused)[0].id -eq $workspace.id
    $report.slot_after = Slot (Find-Tile $source)
    $report.peer_slot_after = Slot (Find-Tile $peer)
    $null = Request 'switch_workspace' @{ id = 1 }
    Wait-Until { $session.Edges($source.window)[0] -gt -5000 } 'The released source did not return to the visible strip.'
    $style = $session.AttachWallpaper($source.window, $shell.window)
    $child = Bounds $source
    Arrange 20
    $report.wallpaper_held = $child -eq (Bounds $source) -and $null -eq (Find-Tile $source)
    $session.DetachWallpaper($source.window, $style)
    Wait-Until { (Find-Tile $source) -ne $null } 'The native wallpaper did not return to its tile.'
    $report.native_slot_after = Slot (Find-Tile $source)

    # Keep the source parked while Windows hides the ordinary selected tile behind
    # Wiri's cache. Both recovery paths must show the peer on this same workspace.
    $null = Request 'focus_window' @{ window_hwnd = $peer.window.ToInt64() }
    $null = Request 'save_snapshot' @{ name = 'active' }
    $session.ParkSource($source.window)
    Wait-Until { $null -eq (Find-Tile $source) } 'The source was not held.'
    $activationCount = $session.Activations($source.window)
    $parkedBounds = Bounds $source
    Hide-ForProbe $peer
    $null = Request 'load_snapshot' @{ name = 'active' }
    Start-Sleep -Milliseconds 350
    $report.snapshot_revealed_peer = Visible $peer
    if ($report.snapshot_revealed_peer) { Hide-ForProbe $peer }
    $null = Request 'focus_window' @{ window_hwnd = $peer.window.ToInt64() }
    Start-Sleep -Milliseconds 350
    $report.focus_revealed_peer = Visible $peer
    $report.recovery_preserved_source = (Bounds $source) -eq $parkedBounds -and
        ($session.Activations($source.window) -eq $activationCount) -and ($null -eq (Find-Tile $source)) -and
        (Find-Tile $peer).layout.pos_in_scrolling_layout[0] -eq 1
} finally {
    if ($daemon -and $daemon.Alive) {
        try { $null = Request 'quit'; $null = $daemon.Wait(4000) } catch { Write-Warning $_ }
    }
    foreach ($window in $windows) {
        if ($window.process.Alive) { $session.CloseWindow($window.window); $null = $window.process.Wait(4000) }
    }
    $session.Dispose()
    $report.forced_cleanup = @($session.ForcedCleanup)
    $report | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath "$root/result.json"
    $report | ConvertTo-Json -Compress
}
if (!$report.new_bound_excluded -or !$report.park_held -or !$report.wallpaper_held -or
    $report.held_count -ne 1 -or $report.peer_slot_alone -notmatch '/1,1$' -or
    $report.peer_slot_before -notmatch '/2,1$' -or $report.held_activations -ne 0 -or
    !$report.release_preserved_workspace -or
    $originalSlot -ne $report.slot_after -or $originalSlot -ne $report.native_slot_after -or
    $report.peer_slot_before -ne $report.peer_slot_after -or $report.forced_cleanup.Count -or
    !$report.snapshot_revealed_peer -or !$report.focus_revealed_peer -or !$report.recovery_preserved_source) {
    throw 'Private wallpaper placement or slot restoration failed.'
}
