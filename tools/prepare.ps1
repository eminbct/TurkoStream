# Copies the SkyStream engine jars next to the build (GPL-3.0, see THIRD_PARTY.md)
# and the libmpv/ffmpeg binaries TurkoStream expects into binaries/.
param([string]$MpvDll, [string]$FfmpegExe)
$root = Split-Path $PSScriptRoot
$src = Join-Path $root "references/skystream/packages/cs3_engine/assets/engine"
Copy-Item -Recurse -Force $src (Join-Path $root "engine")
New-Item -ItemType Directory -Force (Join-Path $root "binaries") | Out-Null
if ($MpvDll) { Copy-Item -Force $MpvDll (Join-Path $root "binaries/libmpv-2.dll") }
if ($FfmpegExe) { Copy-Item -Force $FfmpegExe (Join-Path $root "binaries/ffmpeg.exe") }
# Also syncs the fresh compat jar into target/{fast,debug}/engine when those exist.
& (Join-Path $PSScriptRoot "build-compat-agent.ps1")
