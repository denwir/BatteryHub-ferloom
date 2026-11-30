# Builds BatteryHub and writes the release files (the only files users download) to release\:
#   release\BatteryHub-Taskbar-Setup-v1.0.exe
#   release\SHA256SUMS.txt
# cargo prints progress on stderr, so failures are detected through exit codes.
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot

$version = (Get-Content VERSION -Raw).Trim()
if ($version -notmatch '^(0|[1-9][0-9]*)(\.(0|[1-9][0-9]*)){1,3}$' -or
    ($version.Split('.') | Where-Object { $_ -as [uint16] -eq $null })) {
    throw 'VERSION must contain two to four unsigned 16-bit version components'
}
$parts = $version.Split('.')
while ($parts.Count -gt 2 -and $parts[-1] -eq '0') { $parts = $parts[0..($parts.Count - 2)] }
$label = 'v' + ($parts -join '.')

# Fail before publishing any release files if the build's trusted key and signer differ.
$publicKey = (Get-Content release-signing.pub -Raw).Trim()
Add-Type -AssemblyName System.Core
$key = [System.Security.Cryptography.CngKey]::Open('BatteryHub Release Signing')
$blob = $key.Export([System.Security.Cryptography.CngKeyBlobFormat]::EccPublicBlob)
if ($blob.Length -ne 72) { throw 'Expected an ECDSA P-256 signing key' }
$signingPublicKey = -join ($blob[8..71] | ForEach-Object { $_.ToString('x2') })
if ($publicKey -ne $signingPublicKey) { throw 'The signing key does not match release-signing.pub' }
$ecdsa = New-Object System.Security.Cryptography.ECDsaCng $key
$ecdsa.HashAlgorithm = [System.Security.Cryptography.CngAlgorithm]::Sha256

# MSVC link.exe fails (LNK1104) when the build path gets close to MAX_PATH; build elsewhere then.
if (-not $env:CARGO_TARGET_DIR -and $PSScriptRoot.Length -gt 100) {
    $env:CARGO_TARGET_DIR = Join-Path $env:TEMP 'batteryhub-target'
}

cargo build --release --bins
if ($LASTEXITCODE) { throw 'cargo build failed' }

$target = (cargo metadata --format-version 1 --no-deps | ConvertFrom-Json).target_directory
$release = Join-Path $target 'release'

$env:BH_PAYLOAD_DIR = $release
cargo build --release --manifest-path installer\Cargo.toml
if ($LASTEXITCODE) { throw 'setup build failed' }

# The setup is its own cargo project, so it may build into a different target directory.
$setupTarget = (cargo metadata --format-version 1 --no-deps --manifest-path installer\Cargo.toml | ConvertFrom-Json).target_directory
$setupRelease = Join-Path $setupTarget 'release'

$setupName = "BatteryHub-Taskbar-Setup-$label.exe"
$setupPath = Join-Path $setupRelease 'BatteryHub-Taskbar-Setup.exe'
$checksum = '{0}  {1}' -f (Get-FileHash $setupPath -Algorithm SHA256).Hash.ToLowerInvariant(), $setupName
$sums = [Text.Encoding]::ASCII.GetBytes("# BatteryHub-Taskbar $version`r`n$checksum`r`n")
$sig = $ecdsa.SignData($sums)
if (-not $ecdsa.VerifyData($sums, $sig)) { throw 'signature check failed' }
$hex = -join ($sig | ForEach-Object { $_.ToString('x2') })
$null = New-Item -ItemType Directory -Path release -Force
Copy-Item $setupPath (Join-Path release $setupName) -Force
[IO.File]::WriteAllBytes((Join-Path $PWD 'release\SHA256SUMS.txt'), $sums)
[IO.File]::WriteAllText((Join-Path $PWD 'release\SHA256SUMS.txt.sig'), $hex + "`n")
Get-ChildItem release | ForEach-Object { '{0,-40} {1,8:N0} KB' -f $_.Name, ($_.Length / 1KB) }
