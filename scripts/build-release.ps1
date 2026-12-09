# Builds a release of Beam for Windows into dist\.
# Fails instead of quietly producing a slow encoder if NASM is missing or broken.
$ErrorActionPreference = "Stop"
Set-Location (Join-Path $PSScriptRoot "..")

# winget installs NASM per-user without always adding it to PATH.
if (-not (Get-Command nasm -ErrorAction SilentlyContinue)) {
    $wingetNasm = Join-Path $env:LOCALAPPDATA "bin\NASM"
    if (Test-Path (Join-Path $wingetNasm "nasm.exe")) { $env:Path += ";$wingetNasm" }
}

$env:BEAM_REQUIRE_NASM = "1"
# OpenH264's build script doesn't notice NASM changes, so always rebuild it.
cargo clean --release -p openh264-sys2
cargo build --release -p beam-app
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

New-Item -ItemType Directory -Force dist | Out-Null
Copy-Item target\release\beam.exe dist\beam.exe -Force
Compress-Archive -Path dist\beam.exe -DestinationPath dist\Beam-Windows-x64.zip -Force
Write-Host "Built dist\beam.exe and dist\Beam-Windows-x64.zip"
