# JokerShell packaging script (stage 6): build release single binary and create dist folder.
# Usage: powershell -ExecutionPolicy Bypass -File scripts/package.ps1
$ErrorActionPreference = "Stop"
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

Write-Output "=== building frontend ==="
# 前端资源会被 tauri 在编译期嵌入二进制：先构建 ui/dist，避免打包进旧界面。
if (-not (Test-Path "ui\node_modules")) {
    npm --prefix ui ci
    if ($LASTEXITCODE -ne 0) { throw "frontend dependency install failed" }
}
npm --prefix ui run build
if ($LASTEXITCODE -ne 0) { throw "frontend build failed" }

Write-Output "=== building release ==="
cargo build --release -p app --features custom-protocol
if ($LASTEXITCODE -ne 0) { throw "release build failed" }

$dist = Join-Path $root "dist"
$exe = Join-Path $root "target\release\app.exe"
New-Item -ItemType Directory -Force -Path $dist | Out-Null
Copy-Item -Force $exe (Join-Path $dist "jokershell.exe")

Write-Output "=== size and memory measurement ==="
$size = (Get-Item $exe).Length / 1MB
Write-Output ("binary size: {0:N2} MB (target < 40MB)" -f $size)

$proc = Start-Process -FilePath $exe -PassThru
Start-Sleep -Seconds 3
if (-not $proc.HasExited) {
    $proc.Refresh()
    $ws = $proc.WorkingSet64 / 1MB
    Write-Output ("resident memory (WorkingSet): {0:N2} MB (target < 120MB)" -f $ws)
    $proc.Kill()
    $proc.WaitForExit()
} else {
    Write-Output "process exited early; skip memory measurement"
}

Write-Output "=== dist contents ==="
Get-ChildItem $dist | Select-Object Name, Length | Format-Table -AutoSize
Write-Output "=== PACKAGE DONE ==="
