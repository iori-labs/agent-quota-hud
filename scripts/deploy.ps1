# Deploy and restart Agent Quota HUD into %LOCALAPPDATA%\AgentQuotaHUD\bin
param([switch]$Build)
$ErrorActionPreference = 'Stop'

$repoRoot = Split-Path -Parent $PSScriptRoot
if ($Build) {
    Push-Location $repoRoot
    try {
        cargo build --release
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    } finally {
        Pop-Location
    }
}

$srcExe = Join-Path $repoRoot 'target\release\AgentQuotaHUD.exe'
if (-not (Test-Path -LiteralPath $srcExe)) {
    throw "Release binary not found: $srcExe (run with -Build or cargo build --release first)"
}

$dstDir = Join-Path $env:LOCALAPPDATA 'AgentQuotaHUD\bin'
$dstExe = Join-Path $dstDir 'AgentQuotaHUD.exe'
New-Item -ItemType Directory -Force -Path $dstDir | Out-Null

Get-Process AgentQuotaHUD -ErrorAction SilentlyContinue | ForEach-Object {
    $_.CloseMainWindow() | Out-Null
    if (-not $_.WaitForExit(1500)) { $_ | Stop-Process -Force }
}
Start-Sleep -Milliseconds 250

Copy-Item -LiteralPath $srcExe -Destination $dstExe -Force
explorer.exe $dstExe
Start-Sleep -Seconds 1
Get-Process AgentQuotaHUD -ErrorAction SilentlyContinue | ForEach-Object { "Running PID=$($_.Id) Path=$($_.Path)" }
Write-Output "Deployed and started: $dstExe"
