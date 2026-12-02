# Checks the formatting, builds, tests and lints Anything. Run before every commit:
#   powershell -ExecutionPolicy Bypass -File scripts\test.ps1
# Exits non-zero on the first failure. The tests only touch temporary folders (and this PC's
# own \\localhost share for the SMB tests); they never stop or change a running Anything.
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path -Parent $PSScriptRoot)
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    $env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
}
# Build output outside the source folder (which may be synced, e.g. by OneDrive), unless the
# environment says otherwise (the release workflow does).
if (-not $env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR = Join-Path $env:USERPROFILE '.cache\anything_target' }

# In a GitHub workflow, failures are also reported as annotations: the run's summary page shows
# them, and unlike the log they can be read without signing in.
$onGitHub = $env:GITHUB_ACTIONS -eq 'true'

function Invoke-Step([string]$title, [scriptblock]$cmd) {
    Write-Host "== $title" -ForegroundColor Cyan
    $t = [Diagnostics.Stopwatch]::StartNew()
    & $cmd
    if ($LASTEXITCODE -ne 0) {
        Write-Host "FAILED: $title (exit $LASTEXITCODE)" -ForegroundColor Red
        if ($onGitHub) { Write-Host "::error title=scripts\test.ps1::$title failed (exit $LASTEXITCODE)" }
        exit $LASTEXITCODE
    }
    Write-Host ("   ok ({0:n1} s)" -f $t.Elapsed.TotalSeconds) -ForegroundColor Green
}

Invoke-Step 'formatting (cargo fmt)' { cargo fmt --check }
Invoke-Step 'build (release)' { cargo build --release --quiet }
Invoke-Step 'third-party notices up to date' { & powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot 'notices.ps1') -Check }
Invoke-Step 'unit tests' {
    cargo test --release --quiet | Tee-Object -Variable out
    if ($LASTEXITCODE -ne 0 -and $onGitHub) {
        # One annotation per failed test, with the place it panicked.
        $lines = @($out | ForEach-Object { "$_" })
        for ($i = 0; $i -lt $lines.Count; $i++) {
            if ($lines[$i] -match '^---- (\S+) stdout ----$') {
                $name = $Matches[1]
                $where = $lines[($i + 1)..([Math]::Min($i + 3, $lines.Count - 1))] | Where-Object { $_ -match 'panicked at' } | Select-Object -First 1
                Write-Host "::error title=Test failed::$name $where"
            }
        }
    }
}
Invoke-Step 'clippy (warnings are errors)' { cargo clippy --release --all-targets --quiet -- -D warnings }
# The setup is left out above (it needs --features setup and the programs to embed): check it
# against the release build from the first step, so a change that breaks it shows up here and
# not only when release.ps1 builds a release.
$env:ANY_PAYLOAD_DIR = Join-Path (cargo metadata --format-version 1 --no-deps | ConvertFrom-Json).target_directory 'release'
Invoke-Step 'clippy: setup' { cargo clippy --release --features setup --bin Anything-Setup --quiet -- -D warnings }
Remove-Item Env:\ANY_PAYLOAD_DIR
Write-Host 'All checks passed.' -ForegroundColor Green
