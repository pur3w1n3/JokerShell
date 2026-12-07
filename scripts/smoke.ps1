# JokerShell end-to-end smoke script (stages 0-6)
# Usage: powershell -ExecutionPolicy Bypass -File scripts/smoke.ps1
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

function Invoke-Check([string]$label, [string]$cmd) {
    Write-Output "=== $label ==="
    $output = Invoke-Expression $cmd 2>&1 | Out-String
    $code = $LASTEXITCODE
    Write-Output ($output -split "`n" | Select-String "test result:|Finished|error\[|error:" | Select-Object -First 8)
    if ($code -ne 0) { throw "$label failed (exit $code)" }
}

Invoke-Check "1. cargo fmt --check" "cargo fmt --all -- --check"
Invoke-Check "2. cargo clippy -D warnings" "cargo clippy --workspace --all-targets -- -D warnings"
Invoke-Check "3. cargo test --workspace" "cargo test --workspace"
Invoke-Check "4. rdp legacy feature" "cargo test -p jsh-rdp --features legacy-rdp"
Invoke-Check "5. credential zero-plaintext audit" "cargo test -p jsh-store --test zero_plaintext_audit"
Invoke-Check "6. VNC wire I/O test" "cargo test -p jsh-vnc --test rfb_wire"
Invoke-Check "7. RDP IronRDP wire I/O test" "cargo test -p jsh-rdp --test rdp_nego_wire"
Invoke-Check "8. visual assets integrity" "cargo test -p app --test visual_assets"

Write-Output "=== 9. end-to-end self-check ==="
$exe = "$root\target\debug\app.exe"
foreach ($mode in @("--smoke", "--frame-smoke")) {
    $out = "$root\_smoke_out.txt"
    $err = "$root\_smoke_err.txt"
    $p = Start-Process -FilePath $exe -ArgumentList $mode -PassThru -RedirectStandardError $err -RedirectStandardOutput $out
    $p | Wait-Process -Timeout 25 -ErrorAction SilentlyContinue
    if (-not $p.HasExited) { $p.Kill() }
    $line = Get-Content $out | Select-String "SMOKE_RESULT|FRAME_SMOKE_RESULT"
    Write-Output ("mode={0} exit={1} {2}" -f $mode, $p.ExitCode, $line)
    if ($p.ExitCode -ne 0) { throw "self-check failed: $mode" }
}

Write-Output "=== ALL SMOKE CHECKS PASSED ==="
