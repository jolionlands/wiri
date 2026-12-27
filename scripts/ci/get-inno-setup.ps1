# Extract the pinned compiler into a fresh, job-owned tools directory.
[CmdletBinding()]
param(
    [Parameter(Mandatory=$true)][string]$Out,
    [string]$OfflineAsset
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$pin = Get-Content -LiteralPath "$PSScriptRoot/../../packaging/windows/inno-toolchain.json" -Raw | ConvertFrom-Json
$root = (New-Item -ItemType Directory -Path $Out).FullName
$asset = Join-Path $root 'inno-setup.exe'
$tools = Join-Path $root 'compiler'

function Assert-CompilerFile([string]$Path, [string]$Sha256) {
    if ($Sha256 -cnotmatch '^[0-9a-f]{64}$' -or (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash -ine $Sha256) {
        throw "Wrong SHA-256 for $([IO.Path]::GetFileName($Path))"
    }
    $signature = Get-AuthenticodeSignature -LiteralPath $Path
    if ($signature.Status -ne 'Valid' -or $signature.SignerCertificate.Thumbprint -ine $pin.signer_thumbprint) {
        throw "Unexpected Inno Setup signature for $([IO.Path]::GetFileName($Path))"
    }
}

if ($OfflineAsset) {
    Copy-Item -LiteralPath $OfflineAsset -Destination $asset
} else {
    $version = $pin.version
    $tag = $version.Replace('.', '_')
    if ($pin.official_asset -cne "https://github.com/jrsoftware/issrc/releases/download/is-$tag/innosetup-$version-x64.exe") {
        throw 'Unexpected Inno Setup download location.'
    }
    Invoke-WebRequest -UseBasicParsing -Uri $pin.official_asset -OutFile $asset
}
Assert-CompilerFile $asset $pin.sha256
$flags = '/PORTABLE=1 /CURRENTUSER /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /SP- /NOICONS /TASKS="" /DIR="' + $tools + '"'
$process = Start-Process -FilePath $asset -ArgumentList $flags -WindowStyle Hidden -PassThru -Wait
if ($process.ExitCode -ne 0) { throw "Inno Setup extraction failed ($($process.ExitCode))." }
$compiler = Join-Path $tools 'ISCC.exe'
Assert-CompilerFile $compiler $pin.compiler_sha256
$compiler
