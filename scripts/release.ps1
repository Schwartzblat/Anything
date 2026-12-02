# Builds a release: tests, release executables, code signing, Anything-Setup.exe and
# the update description (latest.json). Output goes to dist\.
#
#   powershell -ExecutionPolicy Bypass -File scripts\release.ps1 [-BaseUrl https://host/path/] [-UpdateUrl https://host/latest.json] [-SkipTests] [-Notes "text"] [-OutDir folder]
#
# -BaseUrl: where the setup will be published (the folder URL, ending in '/'). latest.json then
#   points to <BaseUrl>Anything-Setup-<version>.exe. Without -BaseUrl no latest.json is made.
# -UpdateUrl: the latest.json address built into the programs as their update_url (the
#   release workflow passes GitHub's "latest release" address). Without it, users have to set
#   update_url= themselves.
#
# Code signing (optional, recommended): set ONE of these in the environment or in signing.env
# next to Cargo.toml (KEY=value lines; never committed):
#   ANY_SIGN_THUMBPRINT=<SHA-1 thumbprint>          a certificate in your certificate store
#   ANY_SIGN_PFX=<path>  ANY_SIGN_PASSWORD=<pwd>    a certificate file
#   ANY_SIGN_DLIB=<Azure.CodeSigning.Dlib.dll path>  ANY_SIGN_METADATA=<metadata.json path>
#                                                   Azure Trusted Signing
#   ANY_SIGN_TIMESTAMP=<RFC 3161 URL>               default http://timestamp.digicert.com
# The program files are signed before they go into the setup, then the setup itself.
param([string]$BaseUrl = "", [string]$UpdateUrl = "", [switch]$SkipTests, [string]$Notes = "", [string]$OutDir = "")
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) { $env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH" }
# Build output outside the source folder (which may be synced, e.g. by OneDrive), unless the
# environment says otherwise (the release workflow does).
if (-not $env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR = Join-Path $env:USERPROFILE '.cache\anything_target' }

function Fail([string]$msg) { Write-Host "FAILED: $msg" -ForegroundColor Red; exit 1 }
function Step([string]$msg) { Write-Host "== $msg" -ForegroundColor Cyan }

if ($UpdateUrl) {
    if (-not $UpdateUrl.StartsWith('https://')) { Fail '-UpdateUrl must start with https://' }
    # Read by the build (config.rs, option_env!): every build below gets it.
    $env:ANY_UPDATE_URL = $UpdateUrl
}

# Settings from signing.env (if present) without overriding the environment.
$envFile = Join-Path $root 'signing.env'
if (Test-Path $envFile) {
    foreach ($line in Get-Content $envFile) {
        if ($line -match '^\s*([A-Z_]+)\s*=\s*(.*)\s*$' -and -not [Environment]::GetEnvironmentVariable($Matches[1])) {
            [Environment]::SetEnvironmentVariable($Matches[1], $Matches[2])
        }
    }
}

$version = (Select-String -Path Cargo.toml -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1).Matches[0].Groups[1].Value
# Where cargo really builds (asked of cargo itself, so stale executables from another folder
# are never packaged).
$target = (cargo metadata --format-version 1 --no-deps | ConvertFrom-Json).target_directory
if (-not $target) { Fail 'cargo metadata' }
$rel = Join-Path $target 'release'
Write-Host "Anything $version"

if (-not $SkipTests) {
    Step 'tests'
    & powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot 'test.ps1')
    if ($LASTEXITCODE -ne 0) { Fail 'tests' }
}

Step 'release build'
cargo build --release --quiet
if ($LASTEXITCODE -ne 0) { Fail 'build' }

# signtool from the newest Windows SDK.
$signtool = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\*\x64\signtool.exe" -ErrorAction SilentlyContinue | Sort-Object FullName | Select-Object -Last 1
$ts = if ($env:ANY_SIGN_TIMESTAMP) { $env:ANY_SIGN_TIMESTAMP } else { 'http://timestamp.digicert.com' }
$signArgs = $null
if ($env:ANY_SIGN_THUMBPRINT) { $signArgs = @('/sha1', $env:ANY_SIGN_THUMBPRINT) }
elseif ($env:ANY_SIGN_PFX) { $signArgs = @('/f', $env:ANY_SIGN_PFX); if ($env:ANY_SIGN_PASSWORD) { $signArgs += @('/p', $env:ANY_SIGN_PASSWORD) } }
elseif ($env:ANY_SIGN_DLIB) { $signArgs = @('/dlib', $env:ANY_SIGN_DLIB, '/dmdf', $env:ANY_SIGN_METADATA) }
function Sign([string]$file) {
    if (-not $signArgs) { return }
    if (-not $signtool) { Fail 'signing is configured but signtool.exe (Windows SDK) was not found' }
    $a = @('sign') + $signArgs + @('/fd', 'sha256', '/tr', $ts, '/td', 'sha256', '/d', 'Anything', $file)
    & $signtool.FullName @a | Out-Host
    if ($LASTEXITCODE -ne 0) {
        # Timestamp servers have hiccups: once more after a pause.
        Start-Sleep -Seconds 5
        & $signtool.FullName @a | Out-Host
        if ($LASTEXITCODE -ne 0) { Fail "signing $file" }
    }
}

Step 'payload'
$payload = Join-Path $target 'payload'
New-Item -ItemType Directory -Force $payload | Out-Null
Copy-Item "$rel\Anything.exe", "$rel\any.exe" $payload -Force
if ($signArgs) { Step 'signing the program files' } else { Write-Host '   (not signed: no signing certificate configured; see the top of this script)' -ForegroundColor Yellow }
Sign "$payload\Anything.exe"
Sign "$payload\any.exe"

Step 'setup'
$env:ANY_PAYLOAD_DIR = $payload
cargo build --release --quiet --features setup --bin Anything-Setup
if ($LASTEXITCODE -ne 0) { Fail 'setup build' }
Remove-Item Env:\ANY_PAYLOAD_DIR

Step 'dist'
$dist = if ($OutDir) { $OutDir } else { Join-Path $root 'dist' }
New-Item -ItemType Directory -Force $dist | Out-Null
$setupName = "Anything-Setup-$version.exe"
$setup = Join-Path $dist $setupName
Copy-Item "$rel\Anything-Setup.exe" $setup -Force
Sign $setup
# Portable copies (no installation; settings next to the exe if a portable.txt is there), loose
# and zipped with the license and the notices that go with them.
Copy-Item "$payload\Anything.exe", "$payload\any.exe" $dist -Force
Copy-Item README.md, THIRD-PARTY-NOTICES.txt $dist -Force
Copy-Item LICENSE (Join-Path $dist 'LICENSE.txt') -Force
$zip = Join-Path $dist "Anything-$version-portable.zip"
Remove-Item $zip -ErrorAction SilentlyContinue
Compress-Archive -Path "$dist\Anything.exe", "$dist\any.exe", "$dist\README.md", "$dist\LICENSE.txt", "$dist\THIRD-PARTY-NOTICES.txt" -DestinationPath $zip

$hash = (Get-FileHash $setup -Algorithm SHA256).Hash.ToLower()
if ($BaseUrl) {
    if (-not $BaseUrl.EndsWith('/')) { $BaseUrl += '/' }
    if (-not $BaseUrl.StartsWith('https://')) { Fail '-BaseUrl must start with https://' }
    $manifest = [ordered]@{ version = $version; url = "$BaseUrl$setupName"; sha256 = $hash; notes = $Notes }
    # UTF-8 without a byte order mark (Set-Content -Encoding utf8 writes one in PowerShell 5).
    [IO.File]::WriteAllText((Join-Path $dist 'latest.json'), ($manifest | ConvertTo-Json -Compress), (New-Object System.Text.UTF8Encoding($false)))
}

Step 'result'
if ($env:ANY_UPDATE_URL) { "Built-in update address: $env:ANY_UPDATE_URL" } else { 'No built-in update address (no -UpdateUrl given).' }
foreach ($f in @($setup, "$dist\Anything.exe", "$dist\any.exe")) {
    $sig = Get-AuthenticodeSignature $f
    $state = if ($sig.SignerCertificate) { "$($sig.Status), signed by $($sig.SignerCertificate.Subject)" } else { 'not signed' }
    "{0,-40} {1,8:N0} KB  {2}" -f (Split-Path $f -Leaf), ((Get-Item $f).Length / 1KB), $state
}
"SHA-256 of the setup: $hash"
if ($BaseUrl) { "latest.json: publish it and the setup at $BaseUrl" } else { "No latest.json (no -BaseUrl given)." }
