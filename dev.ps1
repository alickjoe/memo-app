# Memo App - One-click dev environment launcher (Rust backend + Electron)
# Usage: .\dev.ps1 [-BackendOnly] [-FrontendOnly] [-Release]
param(
    [switch]$BackendOnly,
    [switch]$FrontendOnly,
    [switch]$Release
)

$ErrorActionPreference = "Continue"
$root = Split-Path -Parent $MyInvocation.MyCommand.Path
$manifest = "$root\backend\Cargo.toml"
$profileDir = if ($Release) { "release" } else { "debug" }
$backendExe = "$root\backend\target\$profileDir\backend.exe"

# ========== 1. Ensure Rust toolchain ==========
if (-not $FrontendOnly) {
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        Write-Error "cargo not found. Install Rust from https://rustup.rs (MSVC toolchain) and reopen the terminal."
        exit 1
    }
    Write-Host "[OK]  $(cargo --version)" -ForegroundColor DarkGray

    # ========== 2. Build backend ==========
    Write-Host "[...] Building Rust backend ($profileDir)..." -ForegroundColor Yellow
    if ($Release) {
        cargo build --release --manifest-path $manifest
    } else {
        cargo build --manifest-path $manifest
    }
    if ($LASTEXITCODE -ne 0) {
        Write-Error "Backend build failed."
        exit 1
    }
    Write-Host "[OK]  Backend built: $backendExe" -ForegroundColor Green

    # ========== 3. Start Backend ==========
    Write-Host "[...] Starting Rust backend (http://127.0.0.1:8765)" -ForegroundColor Cyan
    $env:BACKEND_PORT = "8765"
    Start-Process -FilePath $backendExe -NoNewWindow
    Start-Sleep -Seconds 1
}

# ========== 4. Start Frontend ==========
if (-not $BackendOnly) {
    if (Test-Path "$root\node_modules") {
        Write-Host "[...] Starting Electron dev server" -ForegroundColor Cyan
        npm --prefix "$root" run dev
    } else {
        Write-Warning "node_modules not found. Run: npm install"
    }
}
