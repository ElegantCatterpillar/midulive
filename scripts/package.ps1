# Builds and packages the Cargo.toml version of Midulive for Windows:
#
#   dist\Midulive-X.Y.Z-windows-x64.zip         the app
#   dist\Midulive-X.Y.Z-windows-x64.zip.sha256  its checksum
#
# Upload both to the GitHub release; scripts\install.ps1 installs from there.
#
# MIDULIVE_SIGN_THUMBPRINT signs midulive.exe with that code signing certificate
# from the current user's store (a USB token or a cloud certificate such as
# Certum SimplySign shows up there too). MIDULIVE_SIGNTOOL points to signtool.exe
# when it isn't on the PATH or in the Windows SDK; MIDULIVE_SIGN_TIMESTAMP
# changes the timestamp server.

$ErrorActionPreference = 'Stop'

function Get-Sha256($path) {
    $stream = [IO.File]::OpenRead($path)
    try { -join ([Security.Cryptography.SHA256]::Create().ComputeHash($stream) | ForEach-Object { $_.ToString('x2') }) }
    finally { $stream.Dispose() }
}

function Find-SignTool {
    if ($env:MIDULIVE_SIGNTOOL) { return $env:MIDULIVE_SIGNTOOL }
    $onPath = Get-Command signtool.exe -ErrorAction SilentlyContinue
    if ($onPath) { return $onPath.Source }
    $sdk = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\*\x64\signtool.exe" -ErrorAction SilentlyContinue |
        Sort-Object FullName | Select-Object -Last 1
    if ($sdk) { return $sdk.FullName }
    throw 'signtool.exe not found: install the Windows SDK or set MIDULIVE_SIGNTOOL.'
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

# Without rc.exe (or with a non-MSVC toolchain) the build only warns, and Cargo
# can keep reusing that result after the SDK is installed: refuse to package an
# .exe without its icon. 'Midulive' is the ProductName that build.rs embeds.
if ((Get-Item target\release\midulive.exe).VersionInfo.ProductName -ne 'Midulive') {
    throw 'midulive.exe has no icon or version: build with the MSVC toolchain and the Windows SDK (rc.exe), run `cargo clean -p midulive` and package again.'
}

$stage = Join-Path dist 'windows'
if (Test-Path $stage) { Remove-Item $stage -Recurse -Force }
New-Item -ItemType Directory $stage -Force | Out-Null
Copy-Item target\release\midulive.exe, LICENSE, NOTICE.md, THIRD_PARTY_LICENSES.md $stage

$exe = Join-Path $stage 'midulive.exe'
if ($env:MIDULIVE_SIGN_THUMBPRINT) {
    $signtool = Find-SignTool
    $timestamp = if ($env:MIDULIVE_SIGN_TIMESTAMP) { $env:MIDULIVE_SIGN_TIMESTAMP } else { 'http://timestamp.digicert.com' }
    & $signtool sign /sha1 $env:MIDULIVE_SIGN_THUMBPRINT /fd sha256 /tr $timestamp /td sha256 $exe
    if ($LASTEXITCODE -ne 0) { throw 'signtool could not sign midulive.exe' }
    & $signtool verify /pa $exe
    if ($LASTEXITCODE -ne 0) { throw 'the signature of midulive.exe does not verify' }
} else {
    Write-Warning 'MIDULIVE_SIGN_THUMBPRINT is not set: midulive.exe goes unsigned.'
}

$zip = Join-Path dist $name
Remove-Item $zip, "$zip.sha256" -ErrorAction SilentlyContinue
Compress-Archive -Path (Join-Path $stage '*') -DestinationPath $zip
Remove-Item $stage -Recurse -Force

# Same format as `shasum -a 256`: checksum, two spaces, file name.
$hash = Get-Sha256 (Resolve-Path $zip).Path
[IO.File]::WriteAllText((Resolve-Path "$zip").Path + '.sha256', "$hash  $name`n")

Write-Host "Package: $zip"
