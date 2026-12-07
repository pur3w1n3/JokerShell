# JokerShell exit regression check
#
# Verifies that closing the main window really terminates the process:
#   1. start app.exe (debug or release)
#   2. click the custom titlebar "关闭" (X) button through UI Automation
#      (falls back to posting WM_CLOSE, which is the Alt+F4 / system path)
#   3. assert the process exits within -TimeoutSeconds with exit code 0
#
# Usage (build first with embedded assets so no dev server is needed):
#   cargo build -p app --features custom-protocol
#   powershell -ExecutionPolicy Bypass -File scripts/check_exit.ps1
#   powershell -ExecutionPolicy Bypass -File scripts/check_exit.ps1 -Exe target\release\app.exe
param(
    [string]$Exe = "target\debug\app.exe",
    [int]$TimeoutSeconds = 3
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

if (-not (Test-Path $Exe)) {
    throw "app.exe not found: $Exe (build first: cargo build -p app --features custom-protocol)"
}
$Exe = (Resolve-Path $Exe).Path

Add-Type -Namespace JshExit -Name Native -MemberDefinition @'
[DllImport("user32.dll")] public static extern bool PostMessage(IntPtr hWnd, uint Msg, IntPtr wParam, IntPtr lParam);
[DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hWnd);
'@
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes

$p = Start-Process -FilePath $Exe -PassThru
try {
    # Wait until the webview window is up and visible (it starts hidden and is
    # shown after the page finished loading, so JS close handlers are registered).
    $deadline = (Get-Date).AddSeconds(30)
    while ((Get-Date) -lt $deadline) {
        Start-Sleep -Milliseconds 250
        $p.Refresh()
        if ($p.HasExited) { throw "app exited before the window appeared (exit $($p.ExitCode))" }
        if ($p.MainWindowHandle -ne [IntPtr]::Zero -and
            [JshExit.Native]::IsWindowVisible($p.MainWindowHandle)) { break }
    }
    if ($p.MainWindowHandle -eq [IntPtr]::Zero) { throw "main window did not appear within 30s" }
    # The titlebar X and the JS close-requested listener only exist after the
    # first React render. Closing earlier races the WebView and the window may
    # never process the request (observed flaky on a loaded machine), so retry
    # the UI Automation search for a while instead of one fixed sleep.
    $path = "WM_CLOSE"
    $clicked = $false
    $closeName = [string]([char]0x5173) + [char]0x95ED
    $deadline = (Get-Date).AddSeconds(10)
    while (-not $clicked -and (Get-Date) -lt $deadline) {
        Start-Sleep -Milliseconds 500
        try {
            $rootEl = [System.Windows.Automation.AutomationElement]::RootElement
            $cond = New-Object System.Windows.Automation.PropertyCondition(
                [System.Windows.Automation.AutomationElement]::ProcessIdProperty, $p.Id)
            $wins = $rootEl.FindAll([System.Windows.Automation.TreeScope]::Children, $cond)
            foreach ($win in $wins) {
                $all = $win.FindAll(
                    [System.Windows.Automation.TreeScope]::Descendants,
                    [System.Windows.Automation.Condition]::TrueCondition)
                $hit = $null
                foreach ($el in $all) {
                    if ($el.Current.ControlType -eq [System.Windows.Automation.ControlType]::Button -and
                        $el.Current.Name -eq $closeName) {
                        $hit = $el
                        break
                    }
                }
                if ($hit) {
                    $hit.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
                    $path = "titlebar-X"
                    $clicked = $true
                    break
                }
            }
        } catch {
            # UI Automation unavailable: fall back to WM_CLOSE below.
            break
        }
    }
    if (-not $clicked) {
        $p.Refresh()
        [JshExit.Native]::PostMessage($p.MainWindowHandle, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero) | Out-Null
    }

    $started = Get-Date
    $deadline = $started.AddSeconds($TimeoutSeconds)
    $reposts = 0
    while ((Get-Date) -lt $deadline) {
        Start-Sleep -Milliseconds 100
        $p.Refresh()
        if ($p.HasExited) { break }
        # A close request posted while the WebView was still initializing can be
        # swallowed; re-post the same request once per second (idempotent).
        if (-not $clicked -and $reposts -lt $TimeoutSeconds -and
            ((Get-Date) - $started).TotalSeconds -ge ($reposts + 1)) {
            $reposts += 1
            [JshExit.Native]::PostMessage($p.MainWindowHandle, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero) | Out-Null
        }
    }
    $elapsed = ((Get-Date) - $started).TotalSeconds
    if (-not $p.HasExited) {
        throw "process $($p.Id) still alive $($TimeoutSeconds)s after $path"
    }
    if ($p.ExitCode -ne 0) { throw "unexpected exit code: $($p.ExitCode)" }
    Write-Output ("PASS: process exited via {0} in {1:N2}s (code 0)" -f $path, $elapsed)
} finally {
    $p.Refresh()
    if (-not $p.HasExited) {
        Stop-Process -Id $p.Id -Force
        Write-Output "cleanup: killed process $($p.Id)"
    }
}
