# Build the Rust backend (release) and stage it for electron-builder
# Usage: .\build\build-backend.ps1
# Output: backend-dist\backend.exe + backend-dist\models\*.onnx

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot

Write-Host "=== Building Rust backend ===" -ForegroundColor Cyan
cargo build --release --locked --manifest-path "$root\backend\Cargo.toml"
if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }

$outputDir = Join-Path $root "backend-dist"
if (Test-Path $outputDir) { Remove-Item -Recurse -Force $outputDir }
New-Item -ItemType Directory -Force -Path "$outputDir\models" | Out-Null

Copy-Item "$root\backend\target\release\backend.exe" $outputDir
Copy-Item "$root\backend\models\*.onnx" "$outputDir\models"

Write-Host "=== Rust backend staged: $outputDir ===" -ForegroundColor Green
Get-ChildItem -Recurse $outputDir | Select-Object FullName, Length
