# Builds and packages the Cargo.toml version of Midulive for Windows:
#
#   dist\Midulive-X.Y.Z-windows-x64.zip         the app
#   dist\Midulive-X.Y.Z-windows-x64.zip.sha256  its checksum
#
# Upload both to the GitHub release; scripts\install.ps1 installs from there.

$ErrorActionPreference = 'Stop'

function Get-Sha256($path) {
    $stream = [IO.File]::OpenRead($path)
    try { -join ([Security.Cryptography.SHA256]::Create().ComputeHash($stream) | ForEach-Object { $_.ToString('x2') }) }
    finally { $stream.Dispose() }
}

Set-Location (Split-Path $PSScriptRoot)

$version = (Select-String -Path Cargo.toml -Pattern '^version = "(.*)"' | Select-Object -First 1).Matches[0].Groups[1].Value
$name = "Midulive-$version-windows-x64.zip"

# Without a built-in Client ID, each user has to paste their own in Settings.
if (-not $env:MIDULIVE_TWITCH_CLIENT_ID -and -not ((Test-Path .env.local) -and (Select-String -Path .env.local -Pattern '^MIDULIVE_TWITCH_CLIENT_ID=.+' -Quiet))) {
    Write-Warning 'MIDULIVE_TWITCH_CLIENT_ID is not set: Twitch sign-in will ask for a Client ID in Settings.'
}

cargo build --release --locked
if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }

$stage = Join-Path dist 'windows'
if (Test-Path $stage) { Remove-Item $stage -Recurse -Force }
New-Item -ItemType Directory $stage -Force | Out-Null
Copy-Item target\release\midulive.exe, LICENSE, NOTICE.md, THIRD_PARTY_LICENSES.md $stage

$zip = Join-Path dist $name
Remove-Item $zip, "$zip.sha256" -ErrorAction SilentlyContinue
Compress-Archive -Path (Join-Path $stage '*') -DestinationPath $zip
Remove-Item $stage -Recurse -Force

# Same format as `shasum -a 256`: checksum, two spaces, file name.
$hash = Get-Sha256 (Resolve-Path $zip).Path
[IO.File]::WriteAllText((Resolve-Path "$zip").Path + '.sha256', "$hash  $name`n")

Write-Host "Package: $zip"
