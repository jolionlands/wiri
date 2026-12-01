[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$Compiler,
    [string]$EvidenceRoot
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$repo = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..'))
$packager = Join-Path $repo 'scripts\package-windows.ps1'

function Assert([bool]$Condition, [string]$Message) {
    if (-not $Condition) { throw $Message }
}
function Assert-Throws([scriptblock]$Action, [string]$Pattern) {
    try { & $Action | Out-Null } catch {
        if ($_.Exception.Message -notmatch $Pattern) { throw }
        return
    }
    throw "Expected failure matching: $Pattern"
}
function New-PeFixture([string]$Path, [uint16]$Machine, [byte]$Marker) {
    # Inert PE metadata: enough for Windows Shell to create a .lnk rather than a DOS .pif.
    # No section table or entry point is provided and these files are never executed.
    $bytes = [byte[]]::new(0x200)
    $bytes[0] = 0x4d; $bytes[1] = 0x5a
    [BitConverter]::GetBytes([int]0x80).CopyTo($bytes, 0x3c)
    $bytes[0x80] = 0x50; $bytes[0x81] = 0x45
    [BitConverter]::GetBytes($Machine).CopyTo($bytes, 0x84)
    [BitConverter]::GetBytes([uint16]0xf0).CopyTo($bytes, 0x94)
    [BitConverter]::GetBytes([uint16]0x22).CopyTo($bytes, 0x96)
    [BitConverter]::GetBytes([uint16]0x20b).CopyTo($bytes, 0x98)
    [BitConverter]::GetBytes([uint16]2).CopyTo($bytes, 0xdc)
    $bytes[0x1ff] = $Marker
    [IO.File]::WriteAllBytes($Path, $bytes)
}
function Hash([string]$Path) { (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant() }
function Snapshot-Value([Microsoft.Win32.RegistryKey]$Key, [string]$Name) {
    if ($null -eq $Key -or $Name -notin $Key.GetValueNames()) { return 'absent' }
    return ($Key.GetValueKind($Name).ToString() + ':' + $Key.GetValue($Name, $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames))
}
function Read-Ini([string]$Path) {
    $sections = @{}; $section = ''
    foreach ($line in [IO.File]::ReadAllLines($Path)) {
        if ($line -match '^\[([^]]+)\]$') { $section = $Matches[1]; $sections[$section] = @{} }
        elseif ($line.Contains('=') -and $section) {
            $index = $line.IndexOf('='); $sections[$section][$line.Substring(0, $index)] = $line.Substring($index + 1)
        }
    }
    return $sections
}
function Decode-Name([string]$Hex) {
    $result = ''
    for ($i = 0; $i -lt $Hex.Length; $i += 4) { $result += [char][Convert]::ToUInt16($Hex.Substring($i, 4), 16) }
    return $result
}
function Run-Setup([string]$Exe, [string[]]$SetupArgs, [string]$Log, [bool]$Success = $true) {
    $allArgs = @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', '/SP-', ('/LOG="' + $Log + '"')) + $SetupArgs
    $process = Start-Process -FilePath $Exe -ArgumentList $allArgs -WindowStyle Hidden -PassThru
    $ownedHandle = $process.Handle
    if (-not $process.WaitForExit(45000)) {
        # This process was started by this invocation; no existing terminals or apps are touched.
        Stop-Process -Id $process.Id -Force
        throw "Owned fixture installer timed out; see $Log"
    }
    if ($Success) { Assert ($process.ExitCode -eq 0) "Setup failed with $($process.ExitCode); see $Log" }
    else { Assert ($process.ExitCode -ne 0) "Unsafe setup unexpectedly succeeded; see $Log" }
}

# This assertion is the initial RED gate: the package feature must exist before it can pass.
Assert (Test-Path -LiteralPath $packager -PathType Leaf) 'Windows setup packaging is not implemented.'
$id = [Guid]::NewGuid().ToString('N')
if (-not $EvidenceRoot) { $EvidenceRoot = Join-Path $repo ('.scratch\windows-setup-' + $id) }
$root = [IO.Path]::GetFullPath($EvidenceRoot)
Assert (-not (Test-Path -LiteralPath $root)) 'EvidenceRoot must be a new, owned directory.'
New-Item -ItemType Directory -Path $root | Out-Null
[IO.File]::WriteAllText((Join-Path $root '.wiri-setup-fixture'), $id)
$regPath = 'Software\Wiri\InstallerFixtures\' + $id
$realEnvironment = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment')
$realRun = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Software\Microsoft\Windows\CurrentVersion\Run')
$realPathBefore = Snapshot-Value $realEnvironment 'Path'
$realStartupBefore = Snapshot-Value $realRun 'wiri'
$realEnvironment.Close(); if ($realRun) { $realRun.Close() }
$menu = Join-Path ([Environment]::GetFolderPath('Programs')) ('Wiri Setup Test ' + $id)
$key = $null
try {
    $bin = Join-Path $root 'binaries'
    $legacy = Join-Path $root 'legacy bin'
    $out = Join-Path $root 'packages'
    $unicode = [string][char]0x65e5 + [char]0x672c
    $app = Join-Path $root ('Programs\Wiri caf' + [char]0xe9 + ' ' + $unicode)
    $data = Join-Path $root 'Roaming\wiri'
    foreach ($dir in @($bin, $legacy, $data)) { New-Item -ItemType Directory -Path $dir -Force | Out-Null }
    foreach ($name in @('wiri.exe', 'wiri-ctl.exe', 'wiri-settings.exe')) { New-PeFixture (Join-Path $bin $name) 0xAA64 2 }
    foreach ($name in @('wiri.exe', 'wiri-ctl.exe')) { New-PeFixture (Join-Path $legacy $name) 0xAA64 1 }
    $legacyDaemonHash = Hash (Join-Path $legacy 'wiri.exe')
    $legacyCtlHash = Hash (Join-Path $legacy 'wiri-ctl.exe')
    $config = Join-Path $data 'config.kdl'
    $include = Join-Path $data 'custom.kdl'
    [IO.File]::WriteAllText($config, "// Keep comments and Unicode $unicode`r`ninclude `"custom.kdl`"`r`n")
    [IO.File]::WriteAllText($include, "// untouched included rules`r`n")
    $configHash = Hash $config; $includeHash = Hash $include
    $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($regPath + '\Environment')
    $pathBefore = '%USERPROFILE%\tools;;C:\Other Tools;'
    $key.SetValue('Path', $pathBefore, [Microsoft.Win32.RegistryValueKind]::ExpandString)
    $key.Close()
    $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($regPath + '\Run')
    $key.SetValue('OtherApp', '"C:\Keep\other.exe" --unchanged', [Microsoft.Win32.RegistryValueKind]::String)
    $key.Close(); $key = $null

    $packageArgs = @{ Bin = $bin; Out = $out; Version = '0.2.0'; BuildCommit = '1234567890abcdef'; Target = 'aarch64-pc-windows-msvc'; Compiler = $Compiler; FixtureRoot = $root; FixtureId = $id; FixtureLegacyBin = $legacy }
    $package = & $packager @packageArgs
    Assert (Test-Path -LiteralPath $package.Setup -PathType Leaf) 'Package did not create a real setup executable.'
    Assert ((Get-Item -LiteralPath $package.Setup).Length -gt 100000) 'Setup is not a complete installer.'
    $manifest = Get-Content -LiteralPath $package.Manifest -Raw | ConvertFrom-Json
    Assert ($manifest.version -ceq '0.2.0') 'Wrong product version.'
    Assert ($manifest.build_commit -ceq '1234567890abcdef') 'Missing source identity.'
    Assert ($manifest.target -ceq 'aarch64-pc-windows-msvc') 'Wrong target identity.'
    Assert (@($manifest.files | Where-Object { $_.name -like '*.exe' }).Count -eq 3) 'Setup must contain daemon, CLI and settings.'
    Assert ((Get-Content -LiteralPath $package.Sha256 -Raw).StartsWith((Hash $package.Setup))) 'Setup checksum mismatch.'
    foreach ($name in @('wiri.exe', 'wiri-ctl.exe', 'wiri-settings.exe')) {
        Assert (@($manifest.files | Where-Object { $_.name -ceq $name -and $_.sha256 -ceq (Hash (Join-Path $bin $name)) }).Count -eq 1) "Missing payload hash: $name"
    }
    $upgradeBin = Join-Path $root 'upgrade binaries'
    New-Item -ItemType Directory -Path $upgradeBin | Out-Null
    foreach ($name in @('wiri.exe', 'wiri-ctl.exe', 'wiri-settings.exe')) { New-PeFixture (Join-Path $upgradeBin $name) 0xAA64 4 }
    $upgradeArgs = $packageArgs.Clone(); $upgradeArgs.Bin = $upgradeBin; $upgradeArgs.Version = '0.2.1'; $upgradeArgs.BuildCommit = 'fedcba0987654321'
    $upgrade = & $packager @upgradeArgs
    $sameVersionBin = Join-Path $root 'same version new commit binaries'
    New-Item -ItemType Directory -Path $sameVersionBin | Out-Null
    foreach ($name in @('wiri.exe', 'wiri-ctl.exe', 'wiri-settings.exe')) { New-PeFixture (Join-Path $sameVersionBin $name) 0xAA64 3 }
    $sameVersionArgs = $packageArgs.Clone(); $sameVersionArgs.Bin = $sameVersionBin; $sameVersionArgs.BuildCommit = 'abcdef1234567890'
    $sameVersion = & $packager @sameVersionArgs

    $setupArgs = @(('/DIR="' + $app + '"'))
    $uninstaller = Join-Path $app '.setup\unins000.exe'
    $appsKeyPath = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\Wiri.Setup.Test.' + $id + '_is1'
    $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($appsKeyPath)
    $key.SetValue('InstallLocation', (Join-Path $root 'previous install'), [Microsoft.Win32.RegistryValueKind]::String)
    $key.Close(); $key = $null
    Run-Setup $package.Setup $setupArgs (Join-Path $root 'different-install-location.log') $false
    Assert (-not (Test-Path -LiteralPath (Join-Path $app 'wiri.exe'))) 'Setup created a competing installation at a second directory.'
    [Microsoft.Win32.Registry]::CurrentUser.DeleteSubKeyTree($appsKeyPath, $false)
    New-Item -ItemType Directory -Path $menu -Force | Out-Null
    $foreignShortcut = Join-Path $menu 'Wiri.lnk'
    [IO.File]::WriteAllText($foreignShortcut, 'unrelated pre-existing shortcut')
    Run-Setup $package.Setup $setupArgs (Join-Path $root 'unknown-shortcut.log') $false
    Assert ([IO.File]::ReadAllText($foreignShortcut) -ceq 'unrelated pre-existing shortcut') 'Setup replaced an unrelated Start Menu shortcut.'
    Remove-Item -LiteralPath $foreignShortcut
    [IO.File]::WriteAllText((Join-Path $menu 'keep-menu-item.txt'), 'unrelated menu item')
    New-Item -ItemType Directory -Path (Join-Path $app '.setup') -Force | Out-Null
    $foreignMetadata = Join-Path $app '.setup\keep.txt'
    [IO.File]::WriteAllText($foreignMetadata, 'unrelated setup metadata')
    Run-Setup $package.Setup $setupArgs (Join-Path $root 'unknown-metadata.log') $false
    Assert ([IO.File]::ReadAllText($foreignMetadata) -ceq 'unrelated setup metadata') 'Setup replaced an unrelated metadata directory.'
    Remove-Item -LiteralPath $foreignMetadata
    [IO.Directory]::Delete((Join-Path $app '.setup'), $false)
    Run-Setup $package.Setup $setupArgs (Join-Path $root 'install.log')
    foreach ($name in @('wiri.exe', 'wiri-ctl.exe', 'wiri-settings.exe')) {
        Assert ((Hash (Join-Path $app $name)) -ceq (Hash (Join-Path $bin $name))) "Wrong installed bytes: $name"
    }
    Assert (-not (Test-Path -LiteralPath (Join-Path $legacy 'wiri.exe'))) 'Competing legacy daemon remains.'
    Assert (-not (Test-Path -LiteralPath (Join-Path $legacy 'wiri-ctl.exe'))) 'Competing legacy CLI remains.'
    $recoveryDirs = @(Get-ChildItem -LiteralPath (Join-Path $root 'recovery') -Directory)
    Assert ($recoveryDirs.Count -eq 1) 'Expected a recovery directory.'
    $recovery = $recoveryDirs[0].FullName
    Assert ((Hash (Join-Path $recovery 'legacy\wiri.exe')) -ceq $legacyDaemonHash) 'Missing original daemon backup.'
    Assert ((Hash (Join-Path $recovery 'legacy\wiri-ctl.exe')) -ceq $legacyCtlHash) 'Missing original CLI backup.'
    Assert ((Hash (Join-Path $recovery 'WiriSetup.exe')) -ceq (Hash $package.Setup)) 'Recoverable setup copy differs.'
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($regPath + '\Environment')
    Assert ($key.GetValueKind('Path') -eq [Microsoft.Win32.RegistryValueKind]::ExpandString) 'PATH type was changed.'
    Assert ($key.GetValue('Path', $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames) -ceq ($pathBefore + $app)) 'Unrelated PATH entries or delimiters changed.'
    $key.Close()
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($regPath + '\Run')
    Assert ($null -eq $key.GetValue('wiri')) 'Disabled startup was enabled.'
    Assert ($key.GetValue('OtherApp') -ceq '"C:\Keep\other.exe" --unchanged') 'Unrelated startup changed.'
    $key.Close(); $key = $null
    Assert (Test-Path -LiteralPath (Join-Path $menu 'Wiri.lnk')) 'Daemon Start Menu entry missing.'
    Assert (Test-Path -LiteralPath (Join-Path $menu 'Wiri Settings.lnk')) 'Settings Start Menu entry missing.'
    Assert ((Hash $config) -ceq $configHash -and (Hash $include) -ceq $includeHash) 'Setup changed configuration.'
    $uninstaller = Join-Path $app '.setup\unins000.exe'
    Assert (Test-Path -LiteralPath $uninstaller) 'Uninstaller missing.'
    $installedKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Software\Microsoft\Windows\CurrentVersion\Uninstall\Wiri.Setup.Test.' + $id + '_is1')
    Assert ($null -ne $installedKey) 'Installed Apps entry missing.'
    Assert ($installedKey.GetValue('DisplayVersion') -ceq '0.2.0') 'Installed Apps version mismatch.'
    Assert ($installedKey.GetValue('ModifyPath').Contains('WiriSetup.exe')) 'Installed Apps Repair entry missing.'
    $installedKey.Close()
    $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($appsKeyPath)
    $key.SetValue('FixturePreimage', [byte[]]@(0, 1, 255), [Microsoft.Win32.RegistryValueKind]::Binary)
    $key.SetValue('FixtureString', $unicode, [Microsoft.Win32.RegistryValueKind]::ExpandString)
    $key.Close(); $key = $null
    $pathAfterPreRepair = $pathBefore + $app + ';C:\Before Repair'
    $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($regPath + '\Environment')
    $key.SetValue('Path', $pathAfterPreRepair, [Microsoft.Win32.RegistryValueKind]::ExpandString)
    $key.Close(); $key = $null

    # Repair a missing file using the retained package, preserving unknown app-local data.
    [IO.File]::WriteAllText((Join-Path $app 'keep-user-file.txt'), 'keep exact bytes')
    Remove-Item -LiteralPath (Join-Path $app 'wiri-settings.exe')
    Run-Setup (Join-Path $recovery 'WiriSetup.exe') ($setupArgs + '/REPAIR') (Join-Path $root 'repair.log')
    Assert ((Hash (Join-Path $app 'wiri-settings.exe')) -ceq (Hash (Join-Path $bin 'wiri-settings.exe'))) 'Repair failed to restore settings.'
    Assert ([IO.File]::ReadAllText((Join-Path $app 'keep-user-file.txt')) -ceq 'keep exact bytes') 'Repair deleted unknown files.'
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($regPath + '\Environment')
    Assert ($key.GetValue('Path', $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames) -ceq $pathAfterPreRepair) 'Repair duplicated the canonical PATH entry or lost a prior unrelated PATH edit.'
    $key.Close(); $key = $null
    $repairRecovery = Get-ChildItem -LiteralPath (Join-Path $root 'recovery') -Directory | Sort-Object LastWriteTime -Descending | Select-Object -First 1
    $registrationBackup = Join-Path $repairRecovery.FullName 'installed-apps.ini'
    Assert (Test-Path -LiteralPath $registrationBackup -PathType Leaf) 'Repair did not back up app-owned Installed Apps registration values.'
    $registrationPreimages = Read-Ini $registrationBackup
    $binaryBackup = @($registrationPreimages.Values | Where-Object { $_.ContainsKey('name.utf16hex') -and (Decode-Name $_['name.utf16hex']) -ceq 'FixturePreimage' })
    Assert ($binaryBackup.Count -eq 1 -and $binaryBackup[0]['kind'] -ceq '3' -and $binaryBackup[0]['bytes.hex'] -ceq '0001ff') 'Registration backup did not preserve exact binary value bytes/type.'
    $stringBackup = @($registrationPreimages.Values | Where-Object { $_.ContainsKey('name.utf16hex') -and (Decode-Name $_['name.utf16hex']) -ceq 'FixtureString' })
    $expectedStringBytes = -join ([Text.Encoding]::Unicode.GetBytes($unicode + [char]0) | ForEach-Object { $_.ToString('x2') })
    Assert ($stringBackup.Count -eq 1 -and $stringBackup[0]['kind'] -ceq '2' -and $stringBackup[0]['bytes.hex'] -ceq $expectedStringBytes) 'Registration backup did not preserve exact Unicode value bytes/type.'

    Run-Setup $sameVersion.Setup $setupArgs (Join-Path $root 'same-version-new-commit-upgrade.log')
    foreach ($name in @('wiri.exe', 'wiri-ctl.exe', 'wiri-settings.exe')) {
        Assert ((Hash (Join-Path $app $name)) -ceq (Hash (Join-Path $sameVersionBin $name))) "Same-version upgrade failed to replace owned bytes: $name"
    }
    $sameVersionInstalled = Get-Content -LiteralPath (Join-Path $app '.setup\package.json') -Raw | ConvertFrom-Json
    Assert ($sameVersionInstalled.version -ceq '0.2.0' -and $sameVersionInstalled.build_commit -ceq 'abcdef1234567890') 'Same-version upgrade lost the new source identity.'
    $sameVersionReceipt = Read-Ini (Join-Path $app '.setup\installed.ini')
    Assert ($sameVersionReceipt['package']['build_commit'] -ceq 'abcdef1234567890') 'Same-version receipt retained the previous source commit.'
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($appsKeyPath)
    Assert ($key.GetValue('DisplayVersion') -ceq '0.2.0') 'Same-version upgrade changed the product version.'
    $key.Close(); $key = $null
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($regPath + '\Environment')
    Assert ($key.GetValueKind('Path') -eq [Microsoft.Win32.RegistryValueKind]::ExpandString -and $key.GetValue('Path', $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames) -ceq $pathAfterPreRepair) 'Same-version upgrade changed PATH bytes/type or duplicated the application entry.'
    $key.Close(); $key = $null
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($regPath + '\Run')
    Assert ($null -eq $key.GetValue('wiri') -and $key.GetValue('OtherApp') -ceq '"C:\Keep\other.exe" --unchanged') 'Same-version upgrade changed startup registrations.'
    $key.Close(); $key = $null
    Assert ((Hash $config) -ceq $configHash -and (Hash $include) -ceq $includeHash) 'Same-version upgrade changed configuration.'

    [IO.File]::WriteAllText((Join-Path $app 'wiri-settings.exe'), 'user-modified packaged image')
    Run-Setup $upgrade.Setup $setupArgs (Join-Path $root 'modified-payload.log') $false
    Assert ([IO.File]::ReadAllText((Join-Path $app 'wiri-settings.exe')) -ceq 'user-modified packaged image') 'Upgrade overwrote a modified package file.'
    Copy-Item -LiteralPath (Join-Path $sameVersionBin 'wiri-settings.exe') -Destination (Join-Path $app 'wiri-settings.exe') -Force
    Run-Setup $upgrade.Setup $setupArgs (Join-Path $root 'upgrade.log')
    foreach ($name in @('wiri.exe', 'wiri-ctl.exe', 'wiri-settings.exe')) {
        Assert ((Hash (Join-Path $app $name)) -ceq (Hash (Join-Path $upgradeBin $name))) "Upgrade failed to replace owned bytes: $name"
    }
    Assert ((Hash $config) -ceq $configHash -and (Hash $include) -ceq $includeHash) 'Upgrade changed configuration.'
    [IO.File]::WriteAllText((Join-Path $app 'WINDOWS-SETUP.md'), 'user-edited package documentation')

    Run-Setup $uninstaller @() (Join-Path $root 'uninstall.log')
    Assert (-not (Test-Path -LiteralPath (Join-Path $app 'wiri.exe'))) 'Uninstall left the packaged daemon.'
    Assert ([IO.File]::ReadAllText((Join-Path $app 'keep-user-file.txt')) -ceq 'keep exact bytes') 'Uninstall deleted user files.'
    Assert ([IO.File]::ReadAllText((Join-Path $app 'WINDOWS-SETUP.md')) -ceq 'user-edited package documentation') 'Uninstall deleted a modified package file.'
    Remove-Item -LiteralPath (Join-Path $app 'WINDOWS-SETUP.md')
    Assert ((Hash $config) -ceq $configHash -and (Hash $include) -ceq $includeHash) 'Uninstall changed configuration.'
    Assert (Test-Path -LiteralPath (Join-Path $recovery 'legacy\wiri.exe')) 'Uninstall removed recovery backups.'
    Assert ([IO.File]::ReadAllText((Join-Path $menu 'keep-menu-item.txt')) -ceq 'unrelated menu item') 'Uninstall removed unrelated menu content.'
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($regPath + '\Environment')
    Assert ($key.GetValue('Path', $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames) -ceq ($pathBefore + 'C:\Before Repair')) 'Uninstall lost an unrelated PATH edit made before repair or upgrade.'
    $key.Close(); $key = $null

    # Refuse an unknown legacy image before making app or registration changes.
    [IO.File]::WriteAllText((Join-Path $legacy 'wiri.exe'), 'unknown executable -- preserve')
    Run-Setup $package.Setup $setupArgs (Join-Path $root 'unknown-legacy.log') $false
    Assert ([IO.File]::ReadAllText((Join-Path $legacy 'wiri.exe')) -ceq 'unknown executable -- preserve') 'Unknown legacy image changed.'
    Assert (-not (Test-Path -LiteralPath (Join-Path $app 'wiri.exe'))) 'Unknown legacy rejection wrote payload files.'
    Remove-Item -LiteralPath (Join-Path $legacy 'wiri.exe')

    # An enabled owned startup preserves arguments and registry kind while targeting the canonical daemon.
    foreach ($name in @('wiri.exe', 'wiri-ctl.exe')) { Copy-Item -LiteralPath (Join-Path $recovery ('legacy\' + $name)) -Destination (Join-Path $legacy $name) }
    [IO.File]::WriteAllText((Join-Path $app 'wiri.exe'), 'unknown destination image')
    Run-Setup $package.Setup $setupArgs (Join-Path $root 'unknown-destination.log') $false
    Assert ([IO.File]::ReadAllText((Join-Path $app 'wiri.exe')) -ceq 'unknown destination image') 'Unknown destination file changed.'
    Assert ((Hash (Join-Path $legacy 'wiri.exe')) -ceq $legacyDaemonHash) 'Rejected destination migrated legacy bytes.'
    Remove-Item -LiteralPath (Join-Path $app 'wiri.exe')
    $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($regPath + '\Run')
    $key.SetValue('wiri', '"C:\Unknown\other.exe" --keep', [Microsoft.Win32.RegistryValueKind]::String)
    $key.Close(); $key = $null
    Run-Setup $package.Setup $setupArgs (Join-Path $root 'unknown-startup.log') $false
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($regPath + '\Run')
    Assert ($key.GetValue('wiri') -ceq '"C:\Unknown\other.exe" --keep') 'Unknown startup target changed.'
    $key.Close(); $key = $null
    $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($regPath + '\Environment')
    $key.SetValue('Path', $pathBefore, [Microsoft.Win32.RegistryValueKind]::String)
    $key.Close(); $key = $null
    $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($regPath + '\Run')
    $key.SetValue('wiri', ('"' + (Join-Path $legacy 'wiri.exe') + '" --config "' + $config + '"'), [Microsoft.Win32.RegistryValueKind]::ExpandString)
    $key.Close(); $key = $null
    Run-Setup $package.Setup $setupArgs (Join-Path $root 'enabled-startup.log')
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($regPath + '\Run')
    Assert ($key.GetValue('wiri', $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames) -ceq ('"' + (Join-Path $app 'wiri.exe') + '" --config "' + $config + '"')) 'Startup target or arguments were not migrated.'
    Assert ($key.GetValueKind('wiri') -eq [Microsoft.Win32.RegistryValueKind]::ExpandString) 'Startup registry kind changed.'
    $key.Close(); $key = $null
    $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($regPath + '\Environment')
    Assert ($key.GetValueKind('Path') -eq [Microsoft.Win32.RegistryValueKind]::String) 'REG_SZ PATH kind was changed.'
    $key.SetValue('Path', ($pathBefore + $app + ';C:\New Tools'), [Microsoft.Win32.RegistryValueKind]::String)
    $key.Close(); $key = $null
    Run-Setup $uninstaller @() (Join-Path $root 'enabled-uninstall.log')
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($regPath + '\Run')
    Assert ($null -eq $key.GetValue('wiri')) 'Uninstall left an owned broken startup target.'
    Assert ($key.GetValue('OtherApp') -ceq '"C:\Keep\other.exe" --unchanged') 'Uninstall changed unrelated startup.'
    $key.Close(); $key = $null
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($regPath + '\Environment')
    Assert ($key.GetValue('Path') -ceq ($pathBefore + 'C:\New Tools')) ('Uninstall lost a later unrelated PATH edit. Actual: ' + $key.GetValue('Path'))
    Assert ($key.GetValueKind('Path') -eq [Microsoft.Win32.RegistryValueKind]::String) 'Uninstall changed REG_SZ PATH kind.'
    $key.Close(); $key = $null

    # The same source builds an x64 package and rejects mixed component architectures.
    foreach ($name in @('wiri.exe', 'wiri-ctl.exe')) { Copy-Item -LiteralPath (Join-Path $recovery ('legacy\' + $name)) -Destination (Join-Path $legacy $name) }
    foreach ($name in @('wiri.exe', 'wiri-ctl.exe', 'wiri-settings.exe')) { New-PeFixture (Join-Path $bin $name) 0x8664 3 }
    $x64Args = $packageArgs.Clone(); $x64Args.Target = 'x86_64-pc-windows-msvc'
    $x64 = & $packager @x64Args
    Assert (Test-Path -LiteralPath $x64.Setup) 'x64 package build failed.'
    New-PeFixture (Join-Path $bin 'wiri-settings.exe') 0xAA64 3
    Assert-Throws { & $packager @x64Args } 'PE machine'
    $summary = [ordered]@{ fixture_id = $id; root = $root; passed = $true; scenarios = @('ARM64 package', 'x64 package', 'mixed-PE rejection', 'spaces/Unicode install', 'exact manifest hashes', 'legacy migration/backups', 'PATH REG_SZ/REG_EXPAND_SZ preservation', 'later PATH edit preserved on removal', 'disabled startup preservation', 'enabled startup migration', 'repair from retained installer', 'same-version/new-commit upgrade', '0.2.0 to 0.2.1 upgrade', 'raw Installed Apps byte/type backups', 'unknown legacy/destination/startup/shortcut/metadata refusal', 'second installation directory refused', 'modified payload refusal/preservation', 'uninstall preserves configuration/user files/backups'); production_registration_mutations = $false }
} finally {
    if ($key) { $key.Close() }
    if (Get-Variable uninstaller -ErrorAction SilentlyContinue) {
        if (Test-Path -LiteralPath ([IO.Path]::ChangeExtension($uninstaller, '.dat')) -PathType Leaf) { Run-Setup $uninstaller @() (Join-Path $root 'cleanup-uninstall.log') }
    }
    $currentEnvironment = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment')
    $currentRun = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Software\Microsoft\Windows\CurrentVersion\Run')
    $realPathAfter = Snapshot-Value $currentEnvironment 'Path'
    $realStartupAfter = Snapshot-Value $currentRun 'wiri'
    $currentEnvironment.Close(); if ($currentRun) { $currentRun.Close() }
    Assert ($realPathBefore -ceq $realPathAfter) 'PRODUCTION USER PATH WAS CHANGED.'
    Assert ($realStartupBefore -ceq $realStartupAfter) 'PRODUCTION WIRI STARTUP WAS CHANGED.'
    # Preserve logs, recovery bytes and fixture evidence. The test owns exactly this registry branch.
    [Microsoft.Win32.Registry]::CurrentUser.DeleteSubKeyTree($regPath, $false)
    $menuKeepFile = Join-Path $menu 'keep-menu-item.txt'
    if ((Test-Path -LiteralPath $menuKeepFile -PathType Leaf) -and [IO.File]::ReadAllText($menuKeepFile) -ceq 'unrelated menu item') { Remove-Item -LiteralPath $menuKeepFile }
    if ((Test-Path -LiteralPath $menu -PathType Container) -and @(Get-ChildItem -LiteralPath $menu -Force).Count -eq 0) { [IO.Directory]::Delete($menu, $false) }
}
$summary | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath (Join-Path $root 'result.json') -Encoding UTF8
[pscustomobject]$summary
