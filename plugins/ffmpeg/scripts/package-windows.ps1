# 打包 Windows 图形组件：构建 shim → 复制到 plugins/ffmpeg/<platform> → 写 manifest 哈希。
#
# 前置：feature `ffmpeg` 需要 FFmpeg 开发库（pkg-config 或 FFMPEG_DIR）。
# 没有开发库时也可以先打包 stub（-Features ""），主程序会自动走 CPU。
param(
    [string]$Features = "ffmpeg",
    [string]$Platform = "windows-x86_64",
    [string]$Backend = "ffmpeg-d3d11va",
    [switch]$NoBuild
)

$ErrorActionPreference = "Stop"
$root = Resolve-Path (Join-Path $PSScriptRoot "..\..\..")
Push-Location $root
try {
    if (-not $NoBuild) {
        if ($Features) {
            cargo build -p jsh-gfx-ffmpeg --features $Features --release
        } else {
            cargo build -p jsh-gfx-ffmpeg --release
        }
        if ($LASTEXITCODE -ne 0) { throw "cargo build 失败：$LASTEXITCODE" }
    }

    $src = Join-Path $root "target\release\jsh_gfx_ffmpeg.dll"
    if (-not (Test-Path $src)) { throw "找不到产物: $src（先构建）" }
    $destDir = Join-Path $root "plugins\ffmpeg\$Platform"
    New-Item -ItemType Directory -Force -Path $destDir | Out-Null
    $dest = Join-Path $destDir "jsh_gfx_ffmpeg.dll"
    Copy-Item $src $dest -Force

    $hash = (Get-FileHash $dest -Algorithm SHA256).Hash.ToLowerInvariant()
    $manifestPath = Join-Path $root "plugins\ffmpeg\manifest.json"
    $components = @{}
    if (Test-Path $manifestPath) {
        $old = Get-Content $manifestPath -Raw | ConvertFrom-Json
        if ($old.components) {
            foreach ($p in $old.components.PSObject.Properties) {
                $components[$p.Name] = [ordered]@{
                    sha256  = $p.Value.sha256
                    backend = $p.Value.backend
                }
            }
        }
    }
    $components[$Platform] = [ordered]@{ sha256 = $hash; backend = $Backend }
    [ordered]@{ abiVersion = 1; components = $components } |
        ConvertTo-Json -Depth 5 |
        Set-Content $manifestPath -Encoding utf8

    Write-Output "已打包 $dest"
    Write-Output "sha256=$hash"
    Write-Output "manifest=$manifestPath"
}
finally {
    Pop-Location
}
