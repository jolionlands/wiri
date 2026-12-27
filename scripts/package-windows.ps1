[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$Bin,
    [Parameter(Mandatory = $true)][string]$Out,
    [Parameter(Mandatory = $true)][string]$Target,
    [Parameter(Mandatory = $true)][string]$Compiler,
    [string]$Version = '0.3.1',
    [Parameter(Mandatory = $true)][string]$BuildCommit,
    [string]$FixtureRoot,
    [string]$FixtureId,
    [string]$FixtureLegacyBin
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$repo = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
$machines = @{ 'aarch64-pc-windows-msvc' = 0xAA64; 'x86_64-pc-windows-msvc' = 0x8664 }
if ($Target -cnotin @($machines.Keys)) { throw "Unsupported target: $Target" }
if ($Version -cnotmatch '\A\d{1,5}\.\d{1,5}\.\d{1,5}(?:\.\d{1,5})?\z') { throw 'Version must be a numeric Windows product version.' }
if (@($Version.Split('.') | Where-Object { [int]$_ -gt 65535 }).Count) { throw 'Version components must be <= 65535.' }
if ($BuildCommit -cnotmatch '\A[0-9a-fA-F]{7,40}\z') { throw 'BuildCommit must be the source Git commit hash.' }
$fixture = -not [string]::IsNullOrEmpty($FixtureRoot)
if ($fixture) {
    $FixtureRoot = (Get-Item -LiteralPath $FixtureRoot).FullName
    if ($FixtureId -cnotmatch '\A[0-9a-f]{32}\z' -or
        -not (Test-Path -LiteralPath (Join-Path $FixtureRoot '.wiri-setup-fixture') -PathType Leaf) -or
        [IO.File]::ReadAllText((Join-Path $FixtureRoot '.wiri-setup-fixture')) -cne $FixtureId) {
        throw 'FixtureRoot must have an owned marker matching FixtureId.'
    }
    $FixtureLegacyBin = (Get-Item -LiteralPath $FixtureLegacyBin).FullName
    if (-not $FixtureLegacyBin.StartsWith($FixtureRoot + '\', [StringComparison]::OrdinalIgnoreCase)) { throw 'Fixture legacy directory must stay inside FixtureRoot.' }
} elseif ($FixtureId -or $FixtureLegacyBin) { throw 'Fixture options require FixtureRoot.' }

function Assert-PeMachine([string]$Path, [int]$Machine) {
    $file = Get-Item -LiteralPath $Path
    if ($file.PSIsContainer -or $file.Length -lt 64) { throw "Invalid PE file: $Path" }
    $reader = [IO.BinaryReader]::new([IO.File]::OpenRead($file.FullName))
    try {
        if ($reader.ReadUInt16() -ne 0x5A4D) { throw "Invalid PE DOS signature: $Path" }
        $reader.BaseStream.Position = 0x3c
        $offset = $reader.ReadInt32()
        if ($offset -lt 64 -or $offset -gt ($reader.BaseStream.Length - 24)) { throw "Invalid PE header: $Path" }
        $reader.BaseStream.Position = $offset
        if ($reader.ReadUInt32() -ne 0x4550) { throw "Invalid PE signature: $Path" }
        if ($reader.ReadUInt16() -ne $Machine) { throw "PE machine does not match ${Target}: $Path" }
    } finally { $reader.Dispose() }
}
function Hash([string]$Path) { (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant() }
function Require-File([string]$Path) {
    $file = Get-Item -LiteralPath $Path
    if ($file.PSIsContainer -or $file.Length -eq 0) { throw "Required nonempty file: $Path" }
    $file.FullName
}

$Bin = (Get-Item -LiteralPath $Bin).FullName
$Compiler = Require-File $Compiler
$files = [ordered]@{
    'wiri.exe' = (Join-Path $Bin 'wiri.exe')
    'wiri-ctl.exe' = (Join-Path $Bin 'wiri-ctl.exe')
    'wiri-settings.exe' = (Join-Path $Bin 'wiri-settings.exe')
    'README.md' = (Join-Path $repo 'README.md')
    'LICENSE' = (Join-Path $repo 'LICENSE')
    'examples\default_config.kdl' = (Join-Path $repo 'resources\default_config.kdl')
    'WINDOWS-SETUP.md' = (Join-Path $repo 'docs\WINDOWS-SETUP.md')
}
foreach ($name in @('wiri.exe', 'wiri-ctl.exe', 'wiri-settings.exe')) { Assert-PeMachine $files[$name] $machines[$Target] }
foreach ($name in @($files.Keys)) { $files[$name] = Require-File $files[$name] }
$Out = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Out)
New-Item -ItemType Directory -Path $Out -Force | Out-Null
$arch = if ($Target -eq 'aarch64-pc-windows-msvc') { 'arm64' } else { 'x64' }
$suffix = if ($fixture) { '-fixture-' + $FixtureId } else { '' }
$base = "WiriSetup-${Version}-${arch}-${BuildCommit}${suffix}"
foreach ($extension in @('.exe', '.exe.sha256', '.manifest.json')) {
    $path = Join-Path $Out ($base + $extension)
    if ((Test-Path -LiteralPath $path) -and -not (Test-Path -LiteralPath $path -PathType Leaf)) { throw "Output is not a file: $path" }
}
$stage = Join-Path $Out ('.setup-stage-' + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $stage | Out-Null
try {
    $inventory = @()
    $ini = @('[package]', 'name=Wiri', ('version=' + $Version), ('build_commit=' + $BuildCommit), ('target=' + $Target), 'schema=1', '', '[files]')
    foreach ($name in $files.Keys) {
        $destination = Join-Path $stage ('payload\' + $name)
        New-Item -ItemType Directory -Path (Split-Path -Parent $destination) -Force | Out-Null
        Copy-Item -LiteralPath $files[$name] -Destination $destination
        $hash = Hash $destination
        $inventory += [ordered]@{ name = $name; bytes = (Get-Item -LiteralPath $destination).Length; sha256 = $hash }
        $ini += "$name=$hash"
    }
    $manifest = [ordered]@{ schema = 1; product = 'Wiri'; version = $Version; build_commit = $BuildCommit; target = $Target; fixture = $fixture; files = $inventory; source = 'https://github.com/jolionlands/wiri'; signing = 'unsigned' }
    $utf8 = [Text.UTF8Encoding]::new($false)
    [IO.File]::WriteAllText((Join-Path $stage 'package.ini'), (($ini -join "`r`n") + "`r`n"), $utf8)
    [IO.File]::WriteAllText((Join-Path $stage 'package.json'), (($manifest | ConvertTo-Json -Depth 6) + "`n"), $utf8)
    $defines = @('/Qp', ('/DStage=' + $stage), ('/DOutputBase=' + $base), ('/DProductVersion=' + $Version), ('/DPackageArch=' + $arch))
    if ($fixture) {
        $defines += @('/DFixture=1', ('/DFixtureRoot=' + $FixtureRoot), ('/DFixtureId=' + $FixtureId), ('/DFixtureLegacy=' + $FixtureLegacyBin), ('/DLegacyDaemonHash=' + (Hash (Join-Path $FixtureLegacyBin 'wiri.exe'))), ('/DLegacyCtlHash=' + (Hash (Join-Path $FixtureLegacyBin 'wiri-ctl.exe'))))
    }
    $compilerArgs = @($defines + (Join-Path $repo 'packaging\windows\wiri.iss') | ForEach-Object { '"' + $_ + '"' })
    $stdout = Join-Path $stage 'compiler.stdout'
    $stderr = Join-Path $stage 'compiler.stderr'
    $process = Start-Process -FilePath $Compiler -ArgumentList $compilerArgs -WindowStyle Hidden -PassThru -RedirectStandardOutput $stdout -RedirectStandardError $stderr
    $ownedHandle = $process.Handle
    if (-not $process.WaitForExit(45000)) { Stop-Process -Id $process.Id -Force; throw 'Owned compiler process timed out.' }
    $compilerLog = [IO.File]::ReadAllText($stdout) + [IO.File]::ReadAllText($stderr)
    Write-Verbose $compilerLog
    if ($process.ExitCode -ne 0) { throw ("Inno Setup compilation failed:`n" + $compilerLog) }
    $setup = Join-Path $Out ($base + '.exe')
    Move-Item -LiteralPath (Join-Path $stage ($base + '.exe')) -Destination $setup -Force
    $manifestPath = Join-Path $Out ($base + '.manifest.json')
    Copy-Item -LiteralPath (Join-Path $stage 'package.json') -Destination $manifestPath -Force
    [IO.File]::WriteAllText(($setup + '.sha256'), ((Hash $setup) + '  ' + [IO.Path]::GetFileName($setup) + "`n"), $utf8)
    [pscustomobject]@{ Setup = $setup; Manifest = $manifestPath; Sha256 = ($setup + '.sha256'); Target = $Target; FixtureId = $FixtureId }
} finally {
    # This invocation owns only its uniquely created staging directory, checked before recursive removal.
    $resolvedStage = [IO.Path]::GetFullPath($stage)
    if (-not $resolvedStage.StartsWith([IO.Path]::GetFullPath($Out).TrimEnd('\') + '\.setup-stage-', [StringComparison]::OrdinalIgnoreCase)) { throw 'Unsafe staging cleanup path.' }
    Remove-Item -LiteralPath $resolvedStage -Recurse -Force
}
