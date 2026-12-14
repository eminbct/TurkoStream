<#
NVIDIA Motion test paketi: tek komut, taşınabilir klasör + zip.

  tools\package-nv-test.ps1                       # target\release exe + target\nv-cand aday libmpv
  tools\package-nv-test.ps1 -Fetch                # aday libmpv'yi sabit sürüm/SHA256 ile indir
  tools\package-nv-test.ps1 -Exe target\fast\TurkoStream.exe

libmpv'de fruc_vulkan / VK_NV_optical_flow / maintenance9 yoksa veya sistem dışı
bir bağımlılığı eksikse paket ÜRETİLMEZ (çıkış 2). Kullanıcı verisi, çerez,
anahtar, eklenti, veritabanı pakete girmez: yalnız beyaz listedeki dosyalar
kopyalanır ve sonunda liste dışı dosya varsa paket iptal edilir.
Uygulama derlemez; var olan exe'yi kullanır. Çalışan DLL'lere dokunmaz.
#>
param(
  [string]$Exe = '',
  [string]$Mpv = '',
  [string]$Out = '',
  [switch]$Fetch
)
$ErrorActionPreference = 'Stop'
$Root = Split-Path $PSScriptRoot -Parent
if (-not $Exe) { $Exe = Join-Path $Root 'target\release\TurkoStream.exe' }
if (-not $Out) { $Out = Join-Path $Root 'target\nv-test-package' }

# Sabit aday: zhongfly/mpv-winbuild (shinchiro tarifi), GPL libmpv, nonfree yok.
$Pin = @{
  Tag     = '2026-12-12-55de5f1627'
  Asset   = 'mpv-dev-x86_64-20261212-git-55de5f1627.7z'
  Archive = '2bc6418a5201f668391d779c120caa53437ae2784f90aa3dd325befb61bf203a'
  Dll     = '38b4344d7884fa64dfcfa96f98bc3d2a0f58b37f49f3788bcfce7b937a7c10d1'
  Mpv     = 'mpv v0.42.0-275-g55de5f162 (mpv-player/mpv 55de5f1627c4a1b308fb08d420a34d09798a34ec)'
  FFmpeg  = 'FFmpeg N-129927-g09108af8f'
}
$CandDir = Join-Path $Root 'target\nv-cand\zhongfly-20261212'
if (-not $Mpv) { $Mpv = Join-Path $CandDir 'extract\libmpv-2.dll' }

function Fail([string]$msg) { Write-Host "PAKET YOK: $msg" -ForegroundColor Red; exit 2 }
function Hash([string]$p) { (Get-FileHash -Algorithm SHA256 -LiteralPath $p).Hash.ToLowerInvariant() }

if ($Fetch -and -not (Test-Path $Mpv)) {
  New-Item -ItemType Directory -Force $CandDir | Out-Null
  $arc = Join-Path $CandDir $Pin.Asset
  if (-not (Test-Path $arc)) {
    $url = "https://github.com/zhongfly/mpv-winbuild/releases/download/$($Pin.Tag)/$($Pin.Asset)"
    Invoke-WebRequest -Uri $url -OutFile $arc -UseBasicParsing
  }
  if ((Hash $arc) -ne $Pin.Archive) { Remove-Item -LiteralPath $arc; Fail 'arşiv SHA256 uyuşmadı (sürüm 30 günde silinir; yeni aday için manifesti güncelleyin)' }
  $sevenZip = (Get-Command 7z -ErrorAction SilentlyContinue).Source
  if (-not $sevenZip) { Fail '7z bulunamadı (arşivi açmak için)' }
  & $sevenZip x -y "-o$(Join-Path $CandDir 'extract')" $arc | Out-Null
}

foreach ($p in $Exe, $Mpv) { if (-not (Test-Path -LiteralPath $p)) { Fail "dosya yok: $p" } }

# --- 1. libmpv statik doğrulama ----------------------------------------------
$bytes = [IO.File]::ReadAllBytes($Mpv)
$text = [Text.Encoding]::ASCII.GetString($bytes)
foreach ($need in 'fruc_vulkan', 'VK_NV_optical_flow', 'VK_KHR_maintenance9', 'd3d11va', 'h264_amf') {
  if (-not $text.Contains($need)) { Fail "libmpv içinde '$need' yok: NVIDIA-hazır paket üretilmez" }
}
$mpvHash = Hash $Mpv
if ($mpvHash -ne $Pin.Dll) { Write-Host "UYARI: libmpv sabit adaydan farklı ($mpvHash); manifest buna göre yazılacak." -ForegroundColor Yellow }

# --- 2. PE içe aktarma: sistem dışı bağımlılık -------------------------------
function Get-PeImports([string]$path) {
  $d = [IO.File]::ReadAllBytes($path)
  $pe = [BitConverter]::ToInt32($d, 0x3c)
  $nsec = [BitConverter]::ToUInt16($d, $pe + 6)
  $optsz = [BitConverter]::ToUInt16($d, $pe + 20)
  $opt = $pe + 24
  $dd = $opt + $(if ([BitConverter]::ToUInt16($d, $opt) -eq 0x20b) { 112 } else { 96 })
  $rva = [BitConverter]::ToUInt32($d, $dd + 8)
  $secs = 0..($nsec - 1) | ForEach-Object {
    $o = $opt + $optsz + $_ * 40
    [pscustomobject]@{ Va = [BitConverter]::ToUInt32($d, $o + 12); Vs = [BitConverter]::ToUInt32($d, $o + 8); Raw = [BitConverter]::ToUInt32($d, $o + 20) }
  }
  $off = { param($r) foreach ($s in $secs) { if ($r -ge $s.Va -and $r -lt $s.Va + [Math]::Max($s.Vs, 1)) { return [int]($r - $s.Va + $s.Raw) } } }
  $o = & $off $rva; $names = @()
  while ($true) {
    $n = [BitConverter]::ToUInt32($d, $o + 12); if ($n -eq 0) { break }
    $p = & $off $n; $e = [Array]::IndexOf($d, [byte]0, $p)
    $names += [Text.Encoding]::ASCII.GetString($d, $p, $e - $p).ToLowerInvariant(); $o += 20
  }
  $names | Sort-Object -Unique
}
# vulkan-1.dll GPU sürücüsüyle gelir; vcruntime140 pakete eklenir.
$bundled = @('libmpv-2.dll', 'vcruntime140.dll', 'vcruntime140_1.dll')
$fromDriver = @('vulkan-1.dll')
$sys32 = [Environment]::GetFolderPath('System')
function Test-Deps([string]$path) {
  foreach ($dll in Get-PeImports $path) {
    if ($dll -like 'api-ms-win-*' -or $bundled -contains $dll -or $fromDriver -contains $dll) { continue }
    if (-not (Test-Path (Join-Path $sys32 $dll))) { Fail "$([IO.Path]::GetFileName($path)) bağımlılığı Windows'ta yok: $dll" }
  }
}
Test-Deps $Exe; Test-Deps $Mpv
$exeDeps = Get-PeImports $Exe

# --- 3. Yardımcı ikililer ----------------------------------------------------
$exeDir = Split-Path $Exe -Parent
$ffmpeg = @((Join-Path $exeDir 'ffmpeg.exe'), (Join-Path $Root 'binaries\ffmpeg.exe')) | Where-Object { Test-Path $_ } | Select-Object -First 1
if ($ffmpeg) {
  $cfg = (& $ffmpeg -hide_banner -version 2>&1 | Out-String)
  if ($cfg -match 'enable-nonfree') { Fail 'ffmpeg.exe nonfree derleme' }
}
$acLaunch = Join-Path $exeDir 'ac-launch.exe'
$vcr = @()
foreach ($dll in 'vcruntime140.dll', 'vcruntime140_1.dll') {
  if ($exeDeps -notcontains $dll) { continue }
  $vsw = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
  $src = $null
  if (Test-Path $vsw) {
    $vs = & $vsw -latest -products * -property installationPath
    if ($vs) { $src = Get-ChildItem -Path (Join-Path $vs 'VC\Redist\MSVC') -Recurse -Filter $dll -ErrorAction SilentlyContinue | Where-Object { $_.FullName -match '\\x64\\Microsoft\.VC\d+\.CRT\\' } | Select-Object -First 1 -ExpandProperty FullName }
  }
  if (-not $src) { $src = Join-Path $sys32 $dll }
  if (-not (Test-Path $src)) { Fail "$dll bulunamadı" }
  $vcr += $src
}

# --- 4. Paket ----------------------------------------------------------------
if (Test-Path $Out) { Remove-Item -LiteralPath $Out -Recurse -Force }
New-Item -ItemType Directory -Force $Out | Out-Null
Copy-Item -LiteralPath $Exe -Destination (Join-Path $Out 'TurkoStream.exe')
Copy-Item -LiteralPath $Mpv -Destination (Join-Path $Out 'libmpv-2.dll')
if ($ffmpeg) { Copy-Item -LiteralPath $ffmpeg -Destination (Join-Path $Out 'ffmpeg.exe') }
if (Test-Path $acLaunch) { Copy-Item -LiteralPath $acLaunch -Destination (Join-Path $Out 'ac-launch.exe') }
foreach ($v in $vcr) { Copy-Item -LiteralPath $v -Destination $Out }
$lic = Join-Path $Out 'licenses'; New-Item -ItemType Directory $lic | Out-Null
foreach ($f in 'LICENSE', 'LICENSE-VAYOU-MIT', 'THIRD_PARTY.md') { Copy-Item -LiteralPath (Join-Path $Root $f) -Destination $lic }
Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'nv-test\run-test.ps1') -Destination $Out
Copy-Item -LiteralPath (Join-Path $Root 'docs\NVIDIA_TEST_TR.md') -Destination (Join-Path $Out 'OKU-BENI.md')

@"
TurkoStream NVIDIA Motion test paketi — dağıtım notu

TurkoStream GPL-3.0 (licenses\LICENSE); Slint/vayou-slint parçaları MIT
(licenses\LICENSE-VAYOU-MIT); alınan kodlar licenses\THIRD_PARTY.md.

libmpv-2.dll — GPL (GPLv2+ libmpv, GPLv3 uyumlu FFmpeg derlemesi), nonfree yok.
  Derleme: github.com/zhongfly/mpv-winbuild, sürüm $($Pin.Tag) (shinchiro/mpv-winbuild-cmake tarifi)
  $($Pin.Mpv)
  $($Pin.FFmpeg) (fruc_vulkan içerir)
  Kaynak: github.com/mpv-player/mpv, git.ffmpeg.org/ffmpeg.git ve derleme deposundaki paket listesi.
ffmpeg.exe — gyan.dev FFmpeg full_build, GPLv3 (--enable-gpl --enable-version3), nonfree yok. Kaynak: ffmpeg.org.
vcruntime140*.dll — Microsoft Visual C++ yeniden dağıtılabilir çalışma zamanı.
NVIDIA SDK/NvFRUC veya başka bir NVIDIA ikilisi içermez; optik akış sürücünün Vulkan
VK_NV_optical_flow uzantısından gelir.
"@ | Set-Content -Encoding utf8 (Join-Path $lic 'NOTICE.txt')

# --- 5. Beyaz liste denetimi (kişisel veri sızmasın) -------------------------
$allowed = @('TurkoStream.exe', 'libmpv-2.dll', 'ffmpeg.exe', 'ac-launch.exe', 'vcruntime140.dll', 'vcruntime140_1.dll',
  'run-test.ps1', 'OKU-BENI.md', 'LICENSE', 'LICENSE-VAYOU-MIT', 'THIRD_PARTY.md', 'NOTICE.txt')
$extra = Get-ChildItem -LiteralPath $Out -Recurse -File | Where-Object { $allowed -notcontains $_.Name }
if ($extra) { Remove-Item -LiteralPath $Out -Recurse -Force; Fail ("beyaz liste dışı dosya: " + ($extra.Name -join ', ')) }

$manifest = Get-ChildItem -LiteralPath $Out -Recurse -File | Sort-Object FullName | ForEach-Object {
  '{0}  {1}' -f (Hash $_.FullName), $_.FullName.Substring($Out.Length + 1)
}
$head = @("NVIDIA-hazır (statik): libmpv fruc_vulkan + VK_NV_optical_flow + maintenance9 içeriyor.",
  "Gerçek GPU'da doğrulama run-test.ps1 ile yapılır.", "Oluşturma: $(Get-Date -Format 'yyyy-MM-dd HH:mm')", "")
($head + $manifest) | Set-Content -Encoding utf8 (Join-Path $Out 'SHA256SUMS.txt')

$zip = "$Out.zip"
if (Test-Path $zip) { Remove-Item -LiteralPath $zip }
Compress-Archive -Path (Join-Path $Out '*') -DestinationPath $zip
Write-Host "Paket: $Out"
Write-Host "Zip:   $zip  ($([Math]::Round((Get-Item $zip).Length / 1MB, 1)) MB)"
Write-Host "libmpv SHA256: $mpvHash"
