# FFmpeg 最小 LGPL 构建（Windows / MSYS2 + MinGW 或 MSVC 交叉环境）参考脚本。
#
# 未在本仓库 CI 验证：需要自行准备 FFmpeg 源码、MSYS2 与编译器。
# 产物是动态库（avcodec/avutil 等），供 jsh-gfx-ffmpeg 的 feature `ffmpeg` 链接。
#
# 用法：
#   pwsh plugins/ffmpeg/scripts/build-ffmpeg-lgpl.ps1 -FfmpegSrc E:\src\ffmpeg
param(
    [string]$FfmpegSrc = "E:\src\ffmpeg",
    [string]$Prefix = "$PSScriptRoot\..\..\..\vendor\ffmpeg-lgpl",
    [int]$Jobs = 8
)

$ErrorActionPreference = "Stop"
if (-not (Test-Path (Join-Path $FfmpegSrc "configure"))) {
    throw "FFmpeg 源码不存在: $FfmpegSrc（先 git clone https://git.ffmpeg.org/ffmpeg.git）"
}
New-Item -ItemType Directory -Force -Path $Prefix | Out-Null

Push-Location $FfmpegSrc
try {
    # 只保留 H.264/HEVC 解码 + D3D11VA + 必要组件；显式禁用 GPL。
    $configureArgs = @(
        "./configure",
        "--prefix=$Prefix",
        "--disable-everything",
        "--disable-programs",
        "--disable-doc",
        "--disable-network",
        "--disable-avdevice",
        "--disable-avformat",
        "--disable-avfilter",
        "--disable-swresample",
        "--enable-avcodec",
        "--enable-avutil",
        "--enable-swscale",
        "--enable-shared",
        "--disable-static",
        "--enable-decoder=h264,hevc",
        "--enable-parser=h264,hevc",
        "--enable-d3d11va",
        "--enable-hwaccel=h264_d3d11va,hevc_d3d11va",
        "--disable-gpl",
        "--disable-nonfree",
        "--disable-encoders",
        "--disable-muxers",
        "--disable-demuxers",
        "--disable-protocols",
        "--disable-filters",
        "--disable-bsfs"
    )
    & bash @configureArgs
    if ($LASTEXITCODE -ne 0) { throw "configure 失败：$LASTEXITCODE" }
    & make "-j$Jobs"
    if ($LASTEXITCODE -ne 0) { throw "make 失败：$LASTEXITCODE" }
    & make install
    if ($LASTEXITCODE -ne 0) { throw "make install 失败：$LASTEXITCODE" }
    Write-Output "FFmpeg LGPL 已安装到 $Prefix（把它的 lib/include 加入 PKG_CONFIG_PATH 或 FFMPEG_DIR）"
}
finally {
    Pop-Location
}
