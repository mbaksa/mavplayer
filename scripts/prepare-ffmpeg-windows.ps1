# Resolve a shared FFmpeg SDK for Windows validation and release packaging.
# Emit only the resolved SDK path on the success stream.
param([string]$FfmpegDir = $env:FFMPEG_DIR)
$ErrorActionPreference = 'Stop'
if (-not $FfmpegDir) {
    $name = 'ffmpeg-n9.1-latest-win64-gpl-shared-9.1'
    $root = Join-Path (Join-Path $PSScriptRoot '..') 'ffmpeg-build'
    $FfmpegDir = Join-Path $root $name
    if (-not (Test-Path (Join-Path $FfmpegDir 'include\libavcodec\avcodec.h'))) {
        New-Item -ItemType Directory -Force -Path $root | Out-Null
        $archive = Join-Path $root "$name.zip"
        Write-Host ">> downloading FFmpeg ($name)"
        Invoke-WebRequest -Uri "https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/latest/$name.zip" -OutFile $archive
        Expand-Archive -Path $archive -DestinationPath $root -Force
    }
}
$resolved = (Resolve-Path -LiteralPath $FfmpegDir).Path
foreach ($required in @('include\libavcodec\avcodec.h', 'lib', 'bin')) {
    if (-not (Test-Path (Join-Path $resolved $required))) {
        throw "Incomplete FFmpeg SDK: missing $required in $resolved"
    }
}
if (-not (Get-ChildItem (Join-Path $resolved 'bin') -Filter 'avcodec-*.dll' -File)) {
    throw "FFmpeg SDK has no avcodec DLL in $resolved"
}
$resolved
