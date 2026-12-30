<#
TurkoStream NVIDIA Motion testi (paket içinde çalışır).

  .\run-test.ps1                    # uygulamayı aç; ayarları yap, kapat
  .\run-test.ps1 -Video "D:\film.mkv"   # videoyu doğrudan aç

Profil bu klasördeki test-profile içinde tutulur; bilgisayardaki başka
TurkoStream verisine dokunulmaz. Sonunda yalnız Motion satırlarından kısa
bir özet (tani-ozet.txt) yazılır; ham günlük silinir. Özette URL, dosya yolu
veya kullanıcı adı bulunmaz.
#>
param([string]$Video = '')
$ErrorActionPreference = 'Stop'
$here = $PSScriptRoot
$exe = Join-Path $here 'TurkoStream.exe'
$profileDir = Join-Path $here 'test-profile'
$data = Join-Path $profileDir 'data'; $conf = Join-Path $profileDir 'config'
New-Item -ItemType Directory -Force $data, $conf | Out-Null
$raw = Join-Path $profileDir ("raw-{0}.log" -f $PID)

$env:TURKOSTREAM_DATA = $data
$env:TURKOSTREAM_CONFIG = $conf
$env:TURKOSTREAM_LOG = 'debug'
$opts = @{ FilePath = $exe; RedirectStandardError = $raw; Wait = $true; PassThru = $true }
if ($Video) { $opts.ArgumentList = '"{0}"' -f (Resolve-Path -LiteralPath $Video).Path }
Write-Host 'Uygulama açılıyor. Test bitince uygulamayı kapatın.'
$p = Start-Process @opts

function Clean([string]$s) {
  $s = $s -replace 'https?://\S+', '<url>'
  $s = $s -replace '[A-Za-z]:\\[^\s"]*', '<yol>'
  $s = $s -replace '\\\\[^\s"]+', '<yol>'
  if ($env:USERNAME) { $s = $s -replace [Regex]::Escape($env:USERNAME), '<kullanıcı>' }
  $s
}
function After([string]$line, [string]$msg) { if ($line) { Clean ($line.Substring($line.IndexOf($msg) + $msg.Length).Trim()) } else { '' } }
function Field([string]$line, [string]$name) {
  if ($line -match "\b$name=(""[^""]*""|\S+)") { $Matches[1].Trim('"') } else { '' }
}

$lines = @()
if (Test-Path $raw) { $lines = Get-Content -LiteralPath $raw | Where-Object { $_ -match 'motion: ' } }
Remove-Item -LiteralPath $raw -ErrorAction SilentlyContinue

$gpu = Get-CimInstance Win32_VideoController | ForEach-Object { "{0} (sürücü {1})" -f $_.Name, $_.DriverVersion }
$platform = $lines | Where-Object { $_ -match 'motion: platform' } | Select-Object -Last 1
$probe = $lines | Where-Object { $_ -match 'motion: nvidia probe' } | Select-Object -Last 1
$on = $lines | Where-Object { $_ -match 'motion: on' } | Select-Object -Last 1
$verified = $lines | Where-Object { $_ -match 'motion: verified' } | Select-Object -Last 1
$ticks = @($lines | Where-Object { $_ -match 'motion: tick' })
$drops = $ticks | ForEach-Object { [int](Field $_ 'dropped') } | Measure-Object -Maximum
$outs = $ticks | ForEach-Object { [double](Field $_ 'out_fps') } | Where-Object { $_ -gt 0 }
$fails = $lines | Where-Object { $_ -match 'WARN|ERROR|not started|motion: off|refused|failed|disabling|cannot keep up' } | Select-Object -Last 6

$backend = if ($on -and (Field $on 'filter') -match 'fruc_vulkan') { 'NVIDIA Optical Flow · Vulkan' }
  elseif ($on -and (Field $on 'filter') -match 'amf') { 'AMD AMF FRC' }
  elseif ($on) { 'diğer' } else { 'Motion devrede değil' }
$sum = @(
  "TurkoStream NVIDIA Motion tanı özeti  $(Get-Date -Format 'yyyy-MM-dd HH:mm')",
  "Çıkış kodu       : $($p.ExitCode)",
  "GPU              : $($gpu -join ' | ')",
  "Platform         : $(if ($platform) { After $platform 'motion: platform' } else { '—' })",
  "NVIDIA probu     : $(if ($probe) { After $probe 'motion: nvidia probe' } else { 'çalışmadı (Motion + NVIDIA seçeneği açık değil ya da NVIDIA GPU yok)' })",
  "Backend          : $backend",
  "Aktif filtre     : $(if ($on) { Clean (Field $on 'filter') } else { '—' })",
  "Kaynak FPS       : $(if ($on) { Field $on 'src_fps' } else { '—' })",
  "Çıkış FPS        : $(if ($verified) { (Field $verified 'out_fps') + ' (doğrulandı)' } elseif ($outs) { '{0:N3} (son ölçüm)' -f ($outs | Select-Object -Last 1) } else { '—' })",
  "Düşen kare (max) : $(if ($ticks) { $drops.Maximum } else { '—' })",
  "Hata/neden       :"
) + ($fails | ForEach-Object { '  ' + (Clean ($_ -replace '^\S+\s+', '')) })
$out = Join-Path $here 'tani-ozet.txt'
$sum | Set-Content -Encoding utf8 $out
$sum | ForEach-Object { Write-Host $_ }
Write-Host "`nÖzet: $out  (bunu gönderin)"
