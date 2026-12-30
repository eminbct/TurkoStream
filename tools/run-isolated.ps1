<#
Uygulamayı (varsayılan target\fast) benzersiz, izole DATA/CONFIG ile başlatır: görsel/elle doğrulama için.
Gerçek veri yalnız okunur (Claude oturumunda sanallaştırmasız yoldan, bkz. verify.ps1 Get-RealPath).

  tools\run-isolated.ps1                 # gerçek eklenti/katalog/ayar kopyasıyla
  tools\run-isolated.ps1 -Fresh          # boş profil (ilk açılış davranışı)
  tools\run-isolated.ps1 -Dir <klasör>   # var olan izole profili yeniden aç (ör. "sonraki açılış" testi)
  tools\run-isolated.ps1 -Fresh -LocalClip <mp4>  # yerel ölçüm, izole klasörde motion.log

Çıktı: PID ve profil yolu. Süreci yalnız bu PID ile kapatın.
#>
param([string]$Exe = '', [switch]$Fresh, [string]$Dir = '', [string]$LocalClip = '')
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot\verify.ps1" -Exe $Exe
if (-not $Exe) { $Exe = Join-Path $Root 'target\fast\TurkoStream.exe' }
if (-not (Test-Path $Exe)) { Write-Host "exe yok: $Exe"; exit 3 }

if ($LocalClip -and !$Dir) { $Fresh = $true }
if ($Dir) {
  $data = Join-Path $Dir 'profile'; $conf = Join-Path $Dir 'config'
  if (-not (Test-Path $data) -or -not (Test-Path $conf)) { Write-Host "izole profil değil: $Dir"; exit 3 }
} else {
  $Dir = Join-Path $Root ("target\run\{0}-{1}" -f (Get-Date -Format 'yyyyMMdd-HHmmss'), $PID)
  if ($Fresh) {
    $data = Join-Path $Dir 'profile'; $conf = Join-Path $Dir 'config'
    New-Item -ItemType Directory -Force $data, $conf | Out-Null
  } else {
    $iso = New-IsolatedProfile $Dir; $data = $iso.Data; $conf = $iso.Config
  }
}

$options = @{}
if ($LocalClip) {
  $clip = Get-Item -LiteralPath $LocalClip
  if ($clip -isnot [IO.FileInfo] -or $clip.Extension -ne '.mp4') { throw 'Local MP4 required' }
  $options.ArgumentList = '"{0}"' -f $clip.FullName
  $options.RedirectStandardError = Join-Path $Dir 'motion.log'
}
$oldData = $env:TURKOSTREAM_DATA
$oldConfig = $env:TURKOSTREAM_CONFIG
try {
  $env:TURKOSTREAM_DATA = $data
  $env:TURKOSTREAM_CONFIG = $conf
  $p = Start-Process -FilePath $Exe -WorkingDirectory (Split-Path $Exe) -PassThru @options
} finally {
  $env:TURKOSTREAM_DATA = $oldData
  $env:TURKOSTREAM_CONFIG = $oldConfig
}
"pid=$($p.Id) dir=$Dir"
