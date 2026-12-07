<#
.SYNOPSIS
    Build larp.exe natively on Windows x64 (and optionally create a standalone dist package).

.EXAMPLE
    .\build-windows.ps1
    .\build-windows.ps1 -TargetCpu x86-64-v3 -Package
    .\build-windows.ps1 -TargetCpu znver3 -Package
#>
[CmdletBinding()]
param(
    [ValidateSet("x86-64-v3", "native", "znver2", "znver3", "znver4", "znver5", "haswell", "skylake", "alderlake")]
    [string]$TargetCpu = "x86-64-v3",
    [switch]$Package
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $MyInvocation.MyCommand.Path
Set-Location $RepoRoot

Write-Host "==> Building larp.exe for Windows x64 (target-cpu=$TargetCpu)..." -ForegroundColor Cyan

$env:RUSTFLAGS = "-C target-cpu=$TargetCpu"
cargo build --release -p larp

$ExePath = Join-Path $RepoRoot "target\release\larp.exe"
if (-not (Test-Path $ExePath)) {
    throw "Expected binary not found at $ExePath"
}

$SizeMB = [math]::Round((Get-Item $ExePath).Length / 1MB, 2)
Write-Host "==> Built: $ExePath ($SizeMB MB)" -ForegroundColor Green

if ($Package) {
    $DistDir = Join-Path $RepoRoot "dist\larp-win64-$TargetCpu"
    New-Item -ItemType Directory -Force -Path $DistDir | Out-Null
    Copy-Item -Force $ExePath (Join-Path $DistDir "larp.exe")

    if (Test-Path (Join-Path $RepoRoot "LICENSE")) {
        Copy-Item -Force (Join-Path $RepoRoot "LICENSE") (Join-Path $DistDir "LICENSE")
    }

    $PlayBat = @"
@echo off
setlocal
REM Edit GAME_EXE below to point to your unpacked title executable.
set "GAME_EXE=C:\Games\YourTitle\game_scarlett_master.exe"
set "FSR_FG_VER=4"
set "LARP_DENORMALS=flush"
set "LARP_SKIP_EMPTY_LISTS=1"

if not exist "%GAME_EXE%" (
    echo Please edit play.bat and set GAME_EXE to your unpacked game executable.
    pause
    exit /b 1
)

"%~dp0larp.exe" run "%GAME_EXE%" --execute %*
"@
    Set-Content -Path (Join-Path $DistDir "play.bat") -Value $PlayBat -Encoding ASCII
    Write-Host "==> Packaged standalone folder: $DistDir" -ForegroundColor Green
}
