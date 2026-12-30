# Restore media/rife: the engine and the network behind libmpv's rife filter.
param([ValidateSet('fast','debug','release','source')][string]$Profile = 'source')
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
# rife.dll: our own build, from the release that also has its libmpv-2.dll.
# A new release means a new hash here and in src/mpv/ffi.rs.
$release = 'https://github.com/eminbct/turkostream-media-build/releases/download/v2026.12.30-rife-d3d11-v1'
# The network: upstream's release.
$package = 'rife.cpp-0.2.1-mpv-windows-x64'
$url = "https://github.com/playeriv65/rife.cpp/releases/download/v0.2.1/$package.zip"
$packageHash = 'fe205fdcece8cb4a74034a360a9ef5e8afd10bea4f24c9a6caf1ab3dc951545b'
$base = 'media/rife'
$dll = 'rife.dll'
$model = 'models/rife-4.25.lite-exits.gguf'
$hashes = @{
    $dll = 'ab9ea3ecdd3b4f7f03dc2b6ee52be1e6bb3ccf05696906d28825ee980afc9861'
    $model = '272865839c49405985e58851e9ffaf49024c0d9509e14db5138dbd6403c9befb'
}

function Test-Asset($path, $expected) {
    (Test-Path -LiteralPath $path) -and (Get-FileHash -LiteralPath $path).Hash -eq $expected
}

function Install-Asset($file, $dir, $name) {
    if (!(Test-Asset $file $hashes[$name])) { throw "Invalid RIFE file $name" }
    New-Item -ItemType Directory -Force -Path (Split-Path "$dir/$name") | Out-Null
    Copy-Item -LiteralPath $file -Destination "$dir/$name"
    if (!(Test-Asset "$dir/$name" $hashes[$name])) { throw "RIFE copy failed $name" }
}

$missing = @($dll, $model | Where-Object { !(Test-Asset "$root/$base/$_" $hashes[$_]) })
if ($missing) {
    $tmp = Join-Path ([IO.Path]::GetTempPath()) "rife-$([guid]::NewGuid())"
    New-Item -ItemType Directory -Path $tmp | Out-Null
    try {
        if ($missing -contains $dll) {
            Invoke-WebRequest -Uri "$release/$dll" -OutFile "$tmp/$dll" -UseBasicParsing
            Install-Asset "$tmp/$dll" "$root/$base" $dll
        }
        if ($missing -contains $model) {
            Invoke-WebRequest -Uri $url -OutFile "$tmp/$package.zip" -UseBasicParsing
            if (!(Test-Asset "$tmp/$package.zip" $packageHash)) { throw "Invalid RIFE package $package" }
            Expand-Archive -LiteralPath "$tmp/$package.zip" -DestinationPath "$tmp/out"
            Install-Asset "$tmp/out/$package/$model" "$root/$base" $model
        }
    } finally { Remove-Item -LiteralPath $tmp -Recurse -Force }
}

if ($Profile -ne 'source') {
    foreach ($name in $dll, $model) { Install-Asset "$root/$base/$name" "$root/target/$Profile/$base" $name }
}
