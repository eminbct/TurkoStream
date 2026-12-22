# Restore the optional Windows x64 RIFE runtime outside VS auto-loading.
param([ValidateSet('fast','debug','release','source')][string]$Profile = 'source')
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$repo = 'https://github.com/styler00dollar/VapourSynth-RIFE-ncnn-Vulkan'
$raw = 'https://raw.githubusercontent.com/styler00dollar/VapourSynth-RIFE-ncnn-Vulkan/c3ec6aabc07c8fa37a4f58d7fed9e2ad1fc1b13f'
$model = 'models/rife-v4.25-lite_ensembleFalse'
$base = 'media/vapoursynth/rife'
$assets = @(
    @('rife.dll', "$repo/releases/download/r9_mod_v33/librife_windows_x86-64.dll", '36a25b471be88e6f915320c818022dc8657dd9beac22a8c3158bd7f4260cc410'),
    @("$model/flownet.bin", "$raw/$model/flownet.bin", '350a15e464bea5ad378e06c0fb43996e90a0d35653d5a6ef6bc980d832538fb7'),
    @("$model/flownet.param", "$raw/$model/flownet.param", 'f750ec6723f05a800c8fb07ac0bf3537e741b6ff7fe61b3894e407bd10373a63')
)
foreach ($asset in $assets) {
    $name, $url, $expected = $asset
    $source = Join-Path "$root/$base" $name
    if (!(Test-Path -LiteralPath $source) -or (Get-FileHash -LiteralPath $source).Hash -ne $expected) {
        $tmp = New-TemporaryFile
        try {
            Invoke-WebRequest -Uri $url -OutFile $tmp.FullName
            if ((Get-FileHash -LiteralPath $tmp.FullName).Hash -ne $expected) { throw "Invalid RIFE file $name" }
            New-Item -ItemType Directory -Force -Path (Split-Path $source) | Out-Null
            Copy-Item -LiteralPath $tmp.FullName -Destination $source
        } finally { Remove-Item -LiteralPath $tmp.FullName -Force }
    }
    if ($Profile -ne 'source') {
        $dest = Join-Path "$root/target/$Profile/$base" $name
        New-Item -ItemType Directory -Force -Path (Split-Path $dest) | Out-Null
        Copy-Item -LiteralPath $source -Destination $dest
        if ((Get-FileHash -LiteralPath $dest).Hash -ne $expected) { throw "RIFE copy failed $name" }
    }
}
