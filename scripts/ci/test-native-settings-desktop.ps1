[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$Bin,
    [Parameter(Mandatory = $true)][string]$BaselineConfig,
    [Parameter(Mandatory = $true)][string]$ReloadConfig,
    [Parameter(Mandatory = $true)][string]$ExpectedVersion,
    [string]$EvidenceRoot,
    [hashtable]$FixtureEnvironment = @{}
)

# Run only with a reviewed, matching daemon/settings pair and standalone fixture
# configurations. This creates a desktop but never switches the input desktop.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
function Assert([bool]$Condition, [string]$Message) {
    if (-not $Condition) { throw $Message }
}
function Normalize-Path([string]$Path) {
    return [IO.Path]::GetFullPath($Path.Replace('\\?\', '')).TrimEnd('\').ToLowerInvariant()
}
function Snapshot-Value([string]$KeyPath, [string]$Name) {
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($KeyPath)
    try {
        if ($null -eq $key -or $Name -notin $key.GetValueNames()) { return 'absent' }
        return ($key.GetValueKind($Name).ToString() + ':' +
            $key.GetValue($Name, $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames))
    } finally { if ($null -ne $key) { $key.Dispose() } }
}

$Bin = (Get-Item -LiteralPath $Bin).FullName
$BaselineConfig = (Get-Item -LiteralPath $BaselineConfig).FullName
$ReloadConfig = (Get-Item -LiteralPath $ReloadConfig).FullName
$daemonPath = (Get-Item -LiteralPath (Join-Path $Bin 'wiri.exe')).FullName
$settingsPath = (Get-Item -LiteralPath (Join-Path $Bin 'wiri-settings.exe')).FullName
$id = [Guid]::NewGuid().ToString('N')
if (-not $EvidenceRoot) {
    $EvidenceRoot = Join-Path ([IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..'))) ('.scratch\native-settings-desktop-' + $id)
}
$root = [IO.Path]::GetFullPath($EvidenceRoot)
Assert (-not (Test-Path -LiteralPath $root)) 'EvidenceRoot must be a new, owned directory.'
Assert (-not ('WiriNativeDesktop' -as [type])) 'Use a fresh PowerShell process for each qualification.'

$nativeSource = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'private-desktop.cs'))
Add-Type -ReferencedAssemblies System.Drawing -TypeDefinition $nativeSource

$userPipe = [WiriNativeDesktop]::UserPipe()
Assert ([WiriNativeDesktop]::PipeAbsent($userPipe)) 'An actual user/session daemon pipe exists. Nothing was started or stopped.'
if (-not [string]::IsNullOrWhiteSpace($env:WIRI_PIPE)) {
    Assert ([WiriNativeDesktop]::PipeAbsent($env:WIRI_PIPE.Trim())) 'The inherited daemon pipe exists. Nothing was started or stopped.'
}
$pipe = '\\.\pipe\wiri_settings_desktop_' + $id
Assert ([WiriNativeDesktop]::PipeAbsent($pipe)) 'The unique fixture pipe unexpectedly exists.'
New-Item -ItemType Directory -Path $root | Out-Null
[IO.File]::WriteAllText((Join-Path $root '.wiri-native-desktop-fixture'), $id)
New-Item -ItemType Directory -Path (Join-Path $root 'Local'), (Join-Path $root 'Roaming') | Out-Null
$config = Join-Path $root 'config.kdl'
$reload = Join-Path $root 'reload.kdl'
[IO.File]::Copy($BaselineConfig, $config)
[IO.File]::Copy($ReloadConfig, $reload)
Assert ((Get-FileHash -LiteralPath $config).Hash -ne (Get-FileHash -LiteralPath $reload).Hash) 'Baseline and reload fixture configurations must differ.'
$environment = @{}
foreach ($entry in $FixtureEnvironment.GetEnumerator()) { $environment[$entry.Key] = [string]$entry.Value }
$environment['WIRI_PIPE'] = $pipe
$environment['WIRI_CONFIG'] = $config
$environment['NIRI_CONFIG'] = $config
$environment['APPDATA'] = Join-Path $root 'Roaming'
$environment['LOCALAPPDATA'] = Join-Path $root 'Local'
$pathBefore = Snapshot-Value 'Environment' 'Path'
$startupBefore = Snapshot-Value 'Software\Microsoft\Windows\CurrentVersion\Run' 'Wiri'

# This executable is only a lifecycle witness. It has a real top-level Win32
# window on the private desktop and does not load Wiri or any owner document.
$witnessSource = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'private-desktop-witness.cs'))
$witnessPath = Join-Path $root 'witness.exe'
Add-Type -TypeDefinition $witnessSource -OutputAssembly $witnessPath -OutputType WindowsApplication

function Wait-Window($Session, $Process, [string]$Class) {
    $watch = [Diagnostics.Stopwatch]::StartNew()
    while ($watch.ElapsedMilliseconds -lt 15000) {
        $window = $Session.FindWindow($Process, $Class)
        if ($window -ne [IntPtr]::Zero) { return $window }
        Start-Sleep -Milliseconds 100
    }
    throw "Owned $Class window was not created on the private desktop."
}
function Read-Status($Process) {
    Assert ($Process.Alive) 'The explicit fixture daemon already exited.'
    $reply = [WiriNativeDesktop]::Request($pipe, $Process.Id, '{"type":"settings_status"}') | ConvertFrom-Json
    Assert ($reply.success -eq $true) 'The fixture daemon rejected SettingsStatus.'
    $identity = $reply.result
    Assert ($identity.pid -eq $Process.Id) 'SettingsStatus PID does not match the owned process and OS pipe owner.'
    Assert ($identity.version -ceq $ExpectedVersion) "Unexpected daemon version: $($identity.version)"
    Assert ((Normalize-Path $identity.executable) -ceq (Normalize-Path $daemonPath)) 'SettingsStatus executable does not match the explicit fixture daemon.'
    Assert ((Normalize-Path $identity.config_path) -ceq (Normalize-Path $config)) 'SettingsStatus did not report the explicit fixture config.'
    Assert (-not $identity.config_failed) "The fixture config failed: $($identity.config_error)"
    return $identity
}
function Wait-Status($Process, [long]$AfterRevision = -1) {
    $watch = [Diagnostics.Stopwatch]::StartNew(); $problem = ''
    while ($watch.ElapsedMilliseconds -lt 15000) {
        try {
            $identity = Read-Status $Process
            if ([long]$identity.config_revision -gt $AfterRevision) { return $identity }
        } catch { $problem = $_.Exception.Message }
        Assert ($Process.Alive) "Owned fixture daemon exited before valid status. $problem"
        Start-Sleep -Milliseconds 100
    }
    throw "No matching SettingsStatus/reload generation was observed. $problem"
}
function Save-SettingsState($Session, [IntPtr]$Window, [string]$Name, [scriptblock]$Accept) {
    $Session.Navigate($Window, 5)
    $Session.Refresh($Window)
    $watch = [Diagnostics.Stopwatch]::StartNew()
    do {
        $text = $Session.Text($Window)
        if (& $Accept $text) {
            [IO.File]::WriteAllText((Join-Path $root ($Name + '.txt')), $text)
            $Session.Capture($Window, (Join-Path $root ($Name + '.png')))
            return
        }
        Start-Sleep -Milliseconds 100
    } while ($watch.ElapsedMilliseconds -lt 15000)
    [IO.File]::WriteAllText((Join-Path $root ($Name + '-unexpected.txt')), $text)
    throw "Native Settings did not show the expected $Name state."
}
function Assert-NoChildren($Session) {
    $unexpected = @($Session.DiscoverUnexpectedChildren())
    Assert ($unexpected.Count -eq 0) ('Unexpected fixture child processes: ' + ($unexpected -join ', '))
}

$session = $null; $daemon = $null; $settings = $null; $witness = $null; $firstSettings = $null
$result = [ordered]@{
    passed = $false; private_desktop_never_switched = $true; fixture_pipe = $pipe
    actual_user_pipe = $userPipe; expected_version = $ExpectedVersion; config = $config
    daemon = $daemonPath; settings = $settingsPath
    daemon_sha256 = (Get-FileHash -LiteralPath $daemonPath).Hash
    settings_sha256 = (Get-FileHash -LiteralPath $settingsPath).Hash
    baseline_sha256 = (Get-FileHash -LiteralPath $config).Hash
    reload_sha256 = (Get-FileHash -LiteralPath $reload).Hash
    observed = @(); forced_cleanup = @(); error = $null
}
try {
    $session = [WiriNativeDesktop]::new($id, @($daemonPath, $settingsPath, $witnessPath))
    $result['desktop'] = $session.Name
    foreach ($fixture in @($config, $reload)) {
        $validation = $session.Launch($daemonPath, @('--config', $fixture, 'validate'), $environment)
        Assert ($validation.Wait(15000)) 'Owned offline config validation timed out.'
        Assert ($validation.ExitCode -eq 0) "Fixture config did not pass Wiri validation: $fixture"
    }
    $witness = $session.Launch($witnessPath, @(), $environment)
    $witnessWindow = Wait-Window $session $witness 'WiriLifecycleWitness'
    $session.Capture($witnessWindow, (Join-Path $root '00-witness-before.png'))

    # First launch uses only the fixture APPDATA. Null override entries remove
    # inherited selectors, rather than leaving an empty environment variable.
    $firstEnvironment = $environment.Clone()
    $firstEnvironment['WIRI_CONFIG'] = $null
    $firstEnvironment['NIRI_CONFIG'] = $null
    $defaultConfig = Join-Path $root 'Roaming\wiri\config.kdl'
    Assert (-not (Test-Path -LiteralPath $defaultConfig)) 'The first-launch fixture default config already exists.'
    $firstSettings = $session.Launch($settingsPath, @(), $firstEnvironment)
    $firstWindow = Wait-Window $session $firstSettings 'WiriSettingsWindow'
    Save-SettingsState $session $firstWindow '00-first-launch-settings' { param($text) $text.Contains('Wiri is stopped.') -and $text.Contains($ExpectedVersion) -and $text.Contains($defaultConfig) }
    Assert (Test-Path -LiteralPath $defaultConfig -PathType Leaf) 'First launch did not create the fixture default config.'
    $validation = $session.Launch($daemonPath, @('--config', $defaultConfig, 'validate'), $firstEnvironment)
    Assert ($validation.Wait(15000)) 'Owned first-launch default validation timed out.'
    Assert ($validation.ExitCode -eq 0) 'The generated first-launch config did not pass the real Wiri validator.'
    Start-Sleep -Milliseconds 750
    Assert ([WiriNativeDesktop]::PipeAbsent($pipe)) 'First launch unexpectedly started a fixture daemon.'
    Assert ([WiriNativeDesktop]::PipeAbsent($userPipe)) 'An actual user/session daemon appeared; it will not be controlled.'
    Assert-NoChildren $session
    $result['first_launch_settings_pid'] = $firstSettings.Id
    $result['first_launch_config'] = $defaultConfig
    $result['first_launch_config_sha256'] = (Get-FileHash -LiteralPath $defaultConfig).Hash
    $session.CloseWindow($firstWindow)
    $firstExited = $firstSettings.Wait(10000)
    $result['first_launch_process_exited_after_close'] = $firstExited
    $result['first_launch_window_exists_after_close'] = $session.WindowExists($firstSettings, $firstWindow)
    Assert ($firstExited) 'First-launch Settings did not exit after closing its window.'
    Assert ($firstSettings.ExitCode -eq 0) 'First-launch Settings did not exit cleanly.'
    $result.observed += 'First launch without config selectors created a valid fixture Roaming config and left both daemon pipes absent; closing its window ended its process.'

    $settings = $session.Launch($settingsPath, @('--config', $config), $environment)
    $settingsWindow = Wait-Window $session $settings 'WiriSettingsWindow'
    Save-SettingsState $session $settingsWindow '01-settings-stopped' { param($text) $text.Contains('Wiri is stopped.') -and $text.Contains($ExpectedVersion) -and $text.Contains($settingsPath) -and $text.Contains($config) }
    Start-Sleep -Milliseconds 750
    Assert ([WiriNativeDesktop]::PipeAbsent($pipe)) 'Opening Settings unexpectedly started a fixture daemon.'
    Assert ([WiriNativeDesktop]::PipeAbsent($userPipe)) 'An actual user/session daemon appeared; it will not be controlled.'
    Assert-NoChildren $session
    $result.observed += 'Opening native Settings showed the matching build and left both daemon pipes absent.'

    # No startup programs, help overlay or tray are allowed in this test.
    $daemon = $session.Launch($daemonPath, @('--config', $config, '--no-autostart', '--no-startup-overlay', '--no-tray'), $environment)
    $result['daemon_pid'] = $daemon.Id
    $result['settings_pid'] = $settings.Id
    $result['witness_pid'] = $witness.Id
    $running = Wait-Status $daemon 0
    $running | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath (Join-Path $root '02-running-status.json') -Encoding UTF8
    Save-SettingsState $session $settingsWindow '02-settings-running' { param($text) $text.Contains("Process $($daemon.Id)") -and $text.Contains($daemonPath) -and $text.Contains($config) -and $text.Contains($ExpectedVersion) }
    $censusWatch = [Diagnostics.Stopwatch]::StartNew()
    do {
        $census = [WiriNativeDesktop]::Request($pipe, $daemon.Id, '{"type":"windows"}') | ConvertFrom-Json
        Assert ($census.success -eq $true) 'The owned daemon rejected the window census.'
        $managed = @($census.result.windows)
        Assert (@($managed | Where-Object { $_.pid -ne $witness.Id }).Count -eq 0) 'The private daemon managed a window outside the owned witness.'
        $witnessManaged = @($managed | Where-Object { $_.pid -eq $witness.Id -and $_.id -eq $witnessWindow.ToInt64() }).Count -eq 1
        if (-not $witnessManaged) { Start-Sleep -Milliseconds 100 }
    } while (-not $witnessManaged -and $censusWatch.ElapsedMilliseconds -lt 10000)
    $census | ConvertTo-Json -Depth 12 | Set-Content -LiteralPath (Join-Path $root '02-managed-windows.json') -Encoding UTF8
    Assert ($witnessManaged) 'The daemon did not manage the actual witness window on the private desktop.'
    Assert-NoChildren $session
    $result.observed += 'The explicit private desktop daemon reported the expected OS PID, executable, build and config; Settings displayed it. Only the witness was managed; Settings was excluded.'

    $stagedConfig = Join-Path $root 'reload-staged.kdl'
    [IO.File]::WriteAllBytes($stagedConfig, [IO.File]::ReadAllBytes($reload))
    [IO.File]::Replace($stagedConfig, $config, (Join-Path $root 'config.before-reload.kdl'))
    $beforeReload = Read-Status $daemon
    $reloadReply = [WiriNativeDesktop]::Request($pipe, $daemon.Id, '{"type":"reload_config"}') | ConvertFrom-Json
    Assert ($reloadReply.success -eq $true) 'The owned daemon rejected the explicit IPC reload.'
    $reloaded = Wait-Status $daemon ([long]$beforeReload.config_revision)
    $result['revision_before_reload'] = $beforeReload.config_revision
    $result['revision_after_reload'] = $reloaded.config_revision
    $reloaded | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath (Join-Path $root '03-reloaded-status.json') -Encoding UTF8
    Save-SettingsState $session $settingsWindow '03-settings-reloaded' { param($text) $text.Contains("Process $($daemon.Id)") -and $text.Contains($daemonPath) -and $text.Contains($config) }
    $result.observed += 'An OS-owner-checked IPC reload accepted the changed fixture config and advanced config_revision.'

    $session.Navigate($settingsWindow, 0)
    $session.Refresh($settingsWindow)
    $stopWatch = [Diagnostics.Stopwatch]::StartNew()
    $stopClicked = $false
    do {
        $null = Read-Status $daemon
        $stopClicked = $session.TryClickStop($settingsWindow)
        if (-not $stopClicked) { Start-Sleep -Milliseconds 100 }
    } while (-not $stopClicked -and $stopWatch.ElapsedMilliseconds -lt 15000)
    Assert ($stopClicked) 'The native Home Stop Wiri button did not become enabled for the matching owned daemon.'
    $result['stop_method'] = 'native Home Stop Wiri button and production controller'
    $daemonExitedAfterStop = $daemon.Wait(15000)
    $result['daemon_exited_after_native_stop'] = $daemonExitedAfterStop
    if (-not $daemonExitedAfterStop) {
        # Preserve the failed Home/controller state before finally's guarded
        # Quit fallback changes it. Captures still target only the owned HWND.
        try {
            [IO.File]::WriteAllText((Join-Path $root '04-native-stop-failed.txt'), $session.Text($settingsWindow))
            $session.Capture($settingsWindow, (Join-Path $root '04-native-stop-failed.png'))
        } catch { $result['stop_failure_capture_error'] = $_.Exception.ToString() }
        try {
            Read-Status $daemon | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath (Join-Path $root '04-native-stop-failed-status.json') -Encoding UTF8
        } catch { $result['stop_failure_status_error'] = $_.Exception.ToString() }
    }
    Assert ($daemonExitedAfterStop) 'The owned daemon did not exit after clicking native Stop Wiri.'
    Assert ($daemon.ExitCode -eq 0) "The owned daemon exited with $($daemon.ExitCode)."
    $stopWatch.Restart()
    do {
        $stopText = $session.Text($settingsWindow)
        $stopConfirmed = $stopText.Contains('Wiri stopped. Your application windows remain open.')
        if (-not $stopConfirmed) { Start-Sleep -Milliseconds 100 }
    } while (-not $stopConfirmed -and $stopWatch.ElapsedMilliseconds -lt 15000)
    [IO.File]::WriteAllText((Join-Path $root '04-native-stop-controller.txt'), $stopText)
    $session.Capture($settingsWindow, (Join-Path $root '04-native-stop-controller.png'))
    Assert ($stopConfirmed) 'The native Stop controller did not report observed graceful process exit.'
    Assert ([WiriNativeDesktop]::PipeAbsent($pipe)) 'The fixture pipe remained after graceful daemon exit.'
    Assert ($witness.Alive) 'The owned witness application exited when the manager stopped.'
    Assert (($session.FindWindow($witness, 'WiriLifecycleWitness')) -ne [IntPtr]::Zero) 'The witness application window did not survive manager shutdown.'
    $session.Capture($witnessWindow, (Join-Path $root '04-witness-after-stop.png'))
    Save-SettingsState $session $settingsWindow '04-settings-stopped-again' { param($text) $text.Contains('Wiri is stopped.') }
    Assert-NoChildren $session
    $result.observed += 'The real native Stop Wiri button/controller observed graceful daemon exit; the fixture pipe disappeared and the managed witness application and its window stayed alive.'

    $session.CloseWindow($settingsWindow)
    $settingsExited = $settings.Wait(10000)
    $result['settings_process_exited_after_close'] = $settingsExited
    $result['settings_window_exists_after_close'] = $session.WindowExists($settings, $settingsWindow)
    Assert ($settingsExited) 'Native Settings did not exit after closing its window.'
    Assert ($settings.ExitCode -eq 0) "Native Settings exited with $($settings.ExitCode)."
    Assert ([WiriNativeDesktop]::PipeAbsent($pipe)) 'Closing Settings unexpectedly created a fixture daemon.'
    $session.CloseWindow($witnessWindow)
    Assert ($witness.Wait(5000)) 'The owned witness did not close normally.'
    Assert ($witness.ExitCode -eq 0) 'The owned witness did not exit cleanly.'
    Assert-NoChildren $session
    $result.observed += 'Closing native Settings ended its process; the witness also closed normally.'
    $result.passed = $true
} catch {
    $result.error = $_.Exception.ToString()
    throw
} finally {
    # If qualification failed, try graceful shutdown only after rechecking our
    # exact daemon identity and OS pipe owner. Never address the actual user pipe.
    if ($null -ne $daemon -and $daemon.Alive) {
        try {
            $null = Read-Status $daemon
            $null = [WiriNativeDesktop]::Request($pipe, $daemon.Id, '{"type":"quit"}')
            $null = $daemon.Wait(3000)
        } catch { }
    }
    if ($null -ne $session) {
        $session.Dispose()
        $result.forced_cleanup = @($session.ForcedCleanup)
        $session.OwnershipAudit | Set-Content -LiteralPath (Join-Path $root 'ownership-processes.txt') -Encoding UTF8
        if ($result.forced_cleanup.Count -ne 0) { $result.passed = $false }
    }
    try {
        $pathUnchanged = (Snapshot-Value 'Environment' 'Path') -ceq $pathBefore
        $startupUnchanged = (Snapshot-Value 'Software\Microsoft\Windows\CurrentVersion\Run' 'Wiri') -ceq $startupBefore
        $result['actual_user_path_unchanged'] = $pathUnchanged
        $result['actual_user_startup_unchanged'] = $startupUnchanged
        $result['actual_user_pipe_absent_after'] = [WiriNativeDesktop]::PipeAbsent($userPipe)
        $result['daemon_image_unchanged'] = (Get-FileHash -LiteralPath $daemonPath).Hash -ceq $result.daemon_sha256
        $result['settings_image_unchanged'] = (Get-FileHash -LiteralPath $settingsPath).Hash -ceq $result.settings_sha256
        if (-not $pathUnchanged -or -not $startupUnchanged -or -not $result.actual_user_pipe_absent_after -or
            -not $result.daemon_image_unchanged -or -not $result.settings_image_unchanged) { $result.passed = $false }
    } catch {
        $result.passed = $false
        $result['preservation_error'] = $_.Exception.ToString()
    }
    $result | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath (Join-Path $root 'result.json') -Encoding UTF8
}
Assert ($result.passed) "Private desktop qualification did not pass; see $root\result.json"
Write-Output ("PASS: native Settings lifecycle on a never-switched private desktop. Evidence: " + $root)
