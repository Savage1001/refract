#Requires -Version 5.1
param(
    [Parameter(Mandatory)][string] $Application,
    [Parameter(Mandatory)][string] $DependencyHelper,
    [Parameter(Mandatory)][string] $OutputDirectory,
    [switch] $ReleaseAssets,
    [string] $MakeNsis = 'makensis.exe'
)

$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path -LiteralPath "$PSScriptRoot/../..").Path
$version = (Get-Content -LiteralPath "$repo/VERSION" -Raw).Trim()
if ($version -cnotmatch '^(\d+\.\d+\.\d+)(-pre-release-[1-9]\d*)?$') {
    throw 'VERSION must contain a Refract release version.'
}
$env:REFRACT_SETUP_FILE_VERSION = "$($Matches[1]).0"
$isPrerelease = [bool] $Matches[2]
$env:REFRACT_SETUP_VERSION = $version
$env:REFRACT_SETUP_APP = (Resolve-Path -LiteralPath $Application).Path
$env:REFRACT_SETUP_HELPER = (Resolve-Path -LiteralPath $DependencyHelper).Path
# Fail before compiling the installer if the generated Rust crate notices
# are missing; installer.nsi ships this exact file (RF-044).
$crateNotices = Join-Path $repo 'native/licenses/THIRD-PARTY-NOTICES.txt'
if (!(Test-Path -LiteralPath $crateNotices)) { throw "Missing generated crate notices: $crateNotices" }
$output = (New-Item -ItemType Directory -Path $OutputDirectory -Force).FullName
$prefix = if ($ReleaseAssets) { 'Refract-Setup' } else { 'Refract-Native-Setup' }
$installer = "$prefix-$version.exe"
$env:REFRACT_SETUP_OUTPUT = Join-Path $output $installer
$marker = New-TemporaryFile
try {
    [IO.File]::WriteAllText($marker.FullName, "$version" + [char] 10)
    $env:REFRACT_SETUP_MARKER = $marker.FullName
    Push-Location -LiteralPath $PSScriptRoot
    try { & $MakeNsis /V3 installer.nsi }
    finally { Pop-Location }
    if ($LASTEXITCODE -ne 0) { throw "NSIS exited with code $LASTEXITCODE." }
} finally {
    Remove-Item -LiteralPath $marker.FullName
    foreach ($name in 'APP', 'HELPER', 'OUTPUT', 'MARKER', 'VERSION', 'FILE_VERSION') {
        [Environment]::SetEnvironmentVariable("REFRACT_SETUP_$name", $null)
    }
}

if ($ReleaseAssets) {
    $path = Join-Path $output $installer
    $sha256 = (Get-FileHash -Algorithm SHA256 -LiteralPath $path).Hash.ToLowerInvariant()
    [IO.File]::WriteAllText((Join-Path $output "Refract-Native-Setup-$version.$sha256.sha256"),
        "$sha256  $installer" + [char] 10)

    # Earlier installed clients use channel metadata to verify the full installer.
    $algorithm = [Security.Cryptography.SHA512]::Create()
    $stream = [IO.File]::OpenRead($path)
    try { $sha512 = [Convert]::ToBase64String($algorithm.ComputeHash($stream)) }
    finally { $stream.Dispose(); $algorithm.Dispose() }
    $size = (Get-Item -LiteralPath $path).Length
    $channel = if ($isPrerelease) { 'beta' } else { 'latest' }
    $metadata = @"
version: $version
files:
  - url: $installer
    sha512: $sha512
    size: $size
path: $installer
sha512: $sha512
"@
    [IO.File]::WriteAllText((Join-Path $output "$channel.yml"), $metadata)
}
