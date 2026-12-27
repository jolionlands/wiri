# Stage both download formats from exactly the same native build.
[CmdletBinding()]
param(
    [Parameter(Mandatory=$true)][string]$Bin,
    [Parameter(Mandatory=$true)][string]$Out,
    [Parameter(Mandatory=$true)][string]$Tag,
    [Parameter(Mandatory=$true)][string]$Target,
    [Parameter(Mandatory=$true)][string]$BuildCommit,
    [Parameter(Mandatory=$true)][string]$Compiler
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if ($BuildCommit -cnotmatch '\A[0-9a-f]{40}\z') { throw 'A native release requires the full commit ID.' }
$version = (Get-Item -LiteralPath (Join-Path $Bin 'wiri.exe')).VersionInfo.ProductVersion
if ($version -cnotmatch '\A\d+\.\d+\.\d+\z') { throw 'Missing numeric Wiri product version.' }
if ($Tag -cmatch '\Av\d+\.\d+\.\d+\z' -and $Tag -cne "v$version") {
    throw "Release tag $Tag does not match Wiri version $version."
}

function Assert-ReleaseFile([string]$Path, [switch]$Binary) {
    # Check the uncompressed Windows payload, including UTF-16 strings, before
    # it goes into either download. Never log a matched path.
    $bytes = [IO.File]::ReadAllBytes((Get-Item -LiteralPath $Path).FullName)
    $text = [Text.Encoding]::UTF8.GetString($bytes).Replace([string][char]0, '').Replace('\', '/')
    foreach ($prefix in $env:USERPROFILE, $env:GITHUB_WORKSPACE, $env:RUNNER_TEMP) {
        if ($prefix -and $text.IndexOf($prefix.Replace('\','/'), [StringComparison]::OrdinalIgnoreCase) -ge 0) {
            throw "Builder path in $([IO.Path]::GetFileName($Path)). Check the build's path remapping."
        }
    }
    if ($Binary -and !$text.Contains($BuildCommit.Substring(0,7))) {
        throw "Unexpected source revision in $([IO.Path]::GetFileName($Path))."
    }
}
foreach ($name in 'wiri.exe', 'wiri-ctl.exe', 'wiri-settings.exe') {
    $info = (Get-Item -LiteralPath (Join-Path $Bin $name)).VersionInfo
    if ($info.ProductVersion -cne $version -or $info.OriginalFilename -cne $name) {
        throw "Unexpected product version or file identity for $name."
    }
    Assert-ReleaseFile -Path (Join-Path $Bin $name) -Binary
}
foreach ($name in 'README.md', 'LICENSE', 'resources/default_config.kdl', 'docs/WINDOWS-SETUP.md') {
    Assert-ReleaseFile -Path (Join-Path "$PSScriptRoot/../.." $name)
}
# The portable packager checks tag syntax, PE headers and target before using
# any caller-provided text in an output filename.
$portable = & "$PSScriptRoot/package-release.ps1" -Bin $Bin -Out $Out -Tag $Tag -Target $Target
$build = & "$PSScriptRoot/../package-windows.ps1" -Bin $Bin -Out (Join-Path $Out 'setup-build') -Target $Target -Version $version -BuildCommit $BuildCommit -Compiler $Compiler
$manifest = Get-Content -LiteralPath $build.Manifest -Raw | ConvertFrom-Json
if ($manifest.fixture -or $manifest.build_commit -cne $BuildCommit -or $manifest.target -cne $Target -or $manifest.version -cne $version) {
    throw 'Installer manifest does not describe this release.'
}
$setup = Join-Path (Split-Path -Parent $portable.Zip) "wiri-${Tag}-${Target}-setup.exe"
Copy-Item -LiteralPath $build.Setup -Destination $setup -Force
Assert-ReleaseFile -Path $build.Manifest
Assert-ReleaseFile -Path $setup
$hash = (Get-FileHash -LiteralPath $setup -Algorithm SHA256).Hash.ToLowerInvariant()
if ((Get-Content -LiteralPath $build.Sha256 -Raw).Trim() -cne "$hash  $([IO.Path]::GetFileName($build.Setup))") {
    throw 'Installer failed its copy check.'
}
[IO.File]::WriteAllText("$setup.sha256", "$hash  $([IO.Path]::GetFileName($setup))" + [char]10, [Text.UTF8Encoding]::new($false))
[pscustomobject]@{ Zip = $portable.Zip; Setup = $setup; Manifest = $build.Manifest }
