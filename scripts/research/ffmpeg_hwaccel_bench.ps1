# H.264 decode benchmark for the graphics-path research (research only).
#
# Generates 720p/1080p H.264 clips locally and measures software decode vs
# D3D11VA hardware decode with and without a download to system memory.
#
# Run (PowerShell 7):
#   pwsh -File scripts/research/ffmpeg_hwaccel_bench.ps1
#
# Requires ffmpeg in PATH. The local test machine used:
#   ffmpeg 9.0.1-full_build (gyan.dev), Intel Core Ultra 9 275HX,
#   RTX 5070 Laptop + Intel iGPU, Windows 11.
#
# Notes:
# * `-f null -` with `-hwaccel_output_format d3d11` keeps frames on the GPU,
#   so it measures decode only. Adding `-vf hwdownload,...` measures the
#   decode + transfer path that a CPU compositor needs.
# * utime is process CPU time; for hardware decode it can be lower than wall
#   time because work happens on the GPU.

$ErrorActionPreference = "Stop"
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
$clipDir = Join-Path $here "clips"
New-Item -ItemType Directory -Force -Path $clipDir | Out-Null

function Ensure-Clip([string]$name, [string]$size, [string]$pixFmt, [string]$profile) {
    $path = Join-Path $clipDir $name
    if (Test-Path $path) { return $path }
    $ffargs = @(
        "-hide_banner", "-loglevel", "error", "-y",
        "-f", "lavfi", "-i", "testsrc2=size=$size`:rate=30",
        "-t", "3", "-c:v", "libx264", "-preset", "veryfast", "-crf", "23",
        "-pix_fmt", $pixFmt
    )
    if ($profile) { $ffargs += @("-profile:v", $profile) }
    $ffargs += @($path)
    & ffmpeg @ffargs
    if ($LASTEXITCODE -ne 0) { throw "failed to generate $name" }
    return $path
}

function Measure-Ffmpeg([string]$label, [string[]]$ffargs, [int]$frames) {
    $samples = @()
    for ($i = 0; $i -lt 3; $i++) {
        $out = & ffmpeg -hide_banner -benchmark -nostats @ffargs 2>&1
        $line = ($out | Select-String -Pattern "bench: utime=").Line
        if (-not $line) { throw "no benchmark line for $label`n$($out | Select-Object -Last 5)" }
        $m = [regex]::Match($line, "utime=([0-9.]+)s")
        if (-not $m.Success) { throw "cannot parse utime for $label" }
        $samples += [double]$m.Groups[1].Value
    }
    $samples = $samples | Sort-Object
    $median = $samples[[int][Math]::Floor($samples.Count / 2)]
    [pscustomobject]@{
        Label = $label
        CpuSec = [Math]::Round($median, 3)
        MsPerFrame = [Math]::Round(($median * 1000.0) / $frames, 2)
        Fps = [Math]::Round($frames / $median, 1)
    }
}

$clip720 = Ensure-Clip "testsrc2_720p420.mp4" "1280x720" "yuv420p" ""
$clip1080 = Ensure-Clip "testsrc2_1080p420.mp4" "1920x1080" "yuv420p" ""
$clip444 = Ensure-Clip "testsrc2_1080p444.mp4" "1920x1080" "yuv444p" "high444"

$frames = 90
$rows = @()

$rows += Measure-Ffmpeg "720p420 CPU 1 thread" @("-threads", "1", "-i", $clip720, "-f", "null", "-") $frames
$rows += Measure-Ffmpeg "720p420 CPU default" @("-i", $clip720, "-f", "null", "-") $frames
$rows += Measure-Ffmpeg "720p420 D3D11VA decode-only" @("-hwaccel", "d3d11va", "-hwaccel_output_format", "d3d11", "-i", $clip720, "-f", "null", "-") $frames
$rows += Measure-Ffmpeg "720p420 D3D11VA + hwdownload NV12" @("-hwaccel", "d3d11va", "-hwaccel_output_format", "d3d11", "-i", $clip720, "-vf", "hwdownload,format=nv12", "-f", "null", "-") $frames

$rows += Measure-Ffmpeg "1080p420 CPU 1 thread" @("-threads", "1", "-i", $clip1080, "-f", "null", "-") $frames
$rows += Measure-Ffmpeg "1080p420 CPU default" @("-i", $clip1080, "-f", "null", "-") $frames
$rows += Measure-Ffmpeg "1080p420 D3D11VA decode-only" @("-hwaccel", "d3d11va", "-hwaccel_output_format", "d3d11", "-i", $clip1080, "-f", "null", "-") $frames
$rows += Measure-Ffmpeg "1080p420 D3D11VA + hwdownload NV12" @("-hwaccel", "d3d11va", "-hwaccel_output_format", "d3d11", "-i", $clip1080, "-vf", "hwdownload,format=nv12", "-f", "null", "-") $frames
$rows += Measure-Ffmpeg "1080p420 D3D11VA + hwdownload + BGRA" @("-hwaccel", "d3d11va", "-hwaccel_output_format", "d3d11", "-i", $clip1080, "-vf", "hwdownload,format=nv12,format=bgra", "-f", "null", "-") $frames

$rows += Measure-Ffmpeg "1080p444 CPU 1 thread" @("-threads", "1", "-i", $clip444, "-f", "null", "-") $frames
$rows += Measure-Ffmpeg "1080p444 CPU default" @("-i", $clip444, "-f", "null", "-") $frames
$rows += Measure-Ffmpeg "1080p444 D3D11VA decode-only" @("-hwaccel", "d3d11va", "-hwaccel_output_format", "d3d11", "-i", $clip444, "-f", "null", "-") $frames

$rows | Format-Table -AutoSize
$rows | Export-Csv -NoTypeInformation -Path (Join-Path $here "ffmpeg_hwaccel_bench.csv")

# AVC444 is two 4:2:0 pictures per frame. The 1080p420 row roughly models one
# view, so double its decode-only / download cost for an AVC444 estimate.
