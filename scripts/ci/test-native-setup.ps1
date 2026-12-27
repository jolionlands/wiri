# Exercise the actual unsigned release installer only on a fresh hosted runner.
[CmdletBinding()]
param(
    [Parameter(Mandatory=$true)][string]$Setup,
    [Parameter(Mandatory=$true)][string]$Zip,
    [Parameter(Mandatory=$true)][string]$Manifest
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -cne 'true' -or $env:WIRI_SETUP_RUNNER -cne 'github-hosted' -or !$env:RUNNER_TEMP) {
    throw 'This test installs Wiri. It requires a disposable GitHub-hosted Windows runner.'
}
$app = Join-Path $env:LOCALAPPDATA 'Programs\Wiri'
$menu = Join-Path ([Environment]::GetFolderPath('Programs')) 'Wiri'
$registration = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Wiri.Native_is1'
$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
function Assert-NoStartup {
    if ((Get-ItemProperty -LiteralPath $runKey -Name 'wiri' -ErrorAction SilentlyContinue) -or
        (Get-Process -Name 'wiri' -ErrorAction SilentlyContinue)) {
        throw 'Unexpected Wiri daemon or startup registration.'
    }
}
foreach ($item in $app, $menu, $registration, "$env:USERPROFILE\.local\bin\wiri.exe",
    "$env:USERPROFILE\.local\bin\wiri-ctl.exe", "$env:APPDATA\wiri", "$env:LOCALAPPDATA\wiri") {
    if (Test-Path -LiteralPath $item) { throw 'Expected a fresh runner without Wiri state.' }
}
Assert-NoStartup
$originalPath = [Environment]::GetEnvironmentVariable('Path', 'User')
$root = (New-Item -ItemType Directory -Path (Join-Path $env:RUNNER_TEMP ("wiri-setup-" + [guid]::NewGuid()))).FullName
Expand-Archive -LiteralPath $Zip -DestinationPath "$root/portable"
$inventory = Get-Content -LiteralPath $Manifest -Raw | ConvertFrom-Json
$expected = @('wiri.exe', 'wiri-ctl.exe', 'wiri-settings.exe', 'README.md', 'LICENSE', 'WINDOWS-SETUP.md', 'examples\default_config.kdl')
if ($inventory.fixture -or @(Compare-Object -CaseSensitive $expected @($inventory.files.name)).Count) {
    throw 'Unexpected release installer inventory.'
}

function Invoke-Setup([string]$Image, [string]$Name) {
    $flags = '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /SP- /LOG="' + (Join-Path $root "$Name.log") + '"'
    $p = Start-Process -FilePath $Image -ArgumentList $flags -WindowStyle Hidden -Wait -PassThru
    if ($p.ExitCode -ne 0) { throw "$Name failed with exit code $($p.ExitCode)." }
}
Invoke-Setup $Setup 'install'
if (!(Test-Path -LiteralPath $registration)) { throw 'Missing per-user Installed Apps registration.' }
if ([Environment]::GetEnvironmentVariable('Path', 'User').Split(';') -notcontains $app) { throw 'Missing user PATH entry.' }
Assert-NoStartup
if ((Get-FileHash -LiteralPath "$app/.setup/package.json").Hash -cne (Get-FileHash -LiteralPath $Manifest).Hash) {
    throw 'Installed package metadata differs from the build.'
}
foreach ($file in $inventory.files) {
    $hash = (Get-FileHash -LiteralPath (Join-Path $app $file.name) -Algorithm SHA256).Hash
    if ($hash -ine $file.sha256) { throw "Installed file differs from its manifest: $($file.name)" }
    $comparison = if ($file.name -eq 'WINDOWS-SETUP.md') {
        Join-Path $PSScriptRoot '../../docs/WINDOWS-SETUP.md'
    } else {
        Join-Path "$root/portable" ([IO.Path]::GetFileName($file.name))
    }
    if ($hash -cne (Get-FileHash -LiteralPath $comparison).Hash) { throw "Payload mismatch for $($file.name)" }
}
$shell = New-Object -ComObject WScript.Shell
$links = @{'Wiri'='wiri.exe'; 'Wiri Settings'='wiri-settings.exe'}
foreach ($name in $links.Keys) {
    $shortcut = Join-Path $menu "$name.lnk"
    if (!(Test-Path -LiteralPath $shortcut) -or $shell.CreateShortcut($shortcut).TargetPath -ine (Join-Path $app $links[$name])) {
        throw "Missing or incorrect Start Menu shortcut for $name."
    }
}

Invoke-Setup "$app/.setup/unins000.exe" 'uninstall'
foreach ($item in $expected) {
    if (Test-Path -LiteralPath (Join-Path $app $item)) { throw "Uninstall left $item behind." }
}
if ((Test-Path -LiteralPath $registration) -or (Test-Path -LiteralPath "$menu/Wiri.lnk") -or
    (Test-Path -LiteralPath "$menu/Wiri Settings.lnk") -or [Environment]::GetEnvironmentVariable('Path','User') -cne $originalPath) {
    throw 'Uninstall did not restore per-user registration, Start Menu or PATH.'
}
Assert-NoStartup
foreach ($asset in $Zip, $Setup) {
    $sha256 = (Get-FileHash -LiteralPath $asset -Algorithm SHA256).Hash.ToLowerInvariant()
    Write-Output "Verified release SHA256 $sha256  $([IO.Path]::GetFileName($asset))"
}
Write-Output 'Verified installed payload against the portable ZIP, Start Menu shortcuts, startup state and uninstall.'
