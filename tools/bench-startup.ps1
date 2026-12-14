<#
Katalog açılış ölçümü (izole profil). Her exe için: soğuk (taze profil kopyası) + N sıcak (aynı profil) koşu.
Uygulama günlüğünden perf satırlarını okur: window shown, first frame, plugins loaded, home complete, hero chosen.
  powershell -File tools\bench-startup.ps1 -Exes "target\fast\TurkoStream.exe,target\baseline-4a5d128\TurkoStream.exe" -Runs 2
Gerçek veri yalnız okunur; gerçek config hash'i değişirse sonuç geçersiz sayılır.
#>
param([string]$Exes = 'target\fast\TurkoStream.exe', [int]$Runs = 2, [int]$HoldSec = 22)
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot\verify.ps1"
if (Get-Process TurkoStream -ErrorAction SilentlyContinue) { Write-Host 'TurkoStream zaten çalışıyor; kapatın.'; exit 3 }

function Get-Perf([string]$log) {
  $r = @{}
  foreach ($l in (Read-Lines $log)) {
    $l = $l -replace '\x1b\[[0-9;]*m', ''
    foreach ($k in 'startup -> window shown', 'startup -> first frame', 'plugins loaded', 'home complete', 'hero chosen') {
      if (-not $r.ContainsKey($k) -and $l.Contains("perf: $k") -and $l -match '\bms=(\d+)') { $r[$k] = [int]$Matches[1] }
    }
  }
  $r
}

$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$rows = @()
foreach ($e in ($Exes -split ',')) {
  $exePath = (Resolve-Path (Join-Path $Root $e.Trim())).Path
  $dir = Join-Path $Root "target\bench\$stamp-$(Split-Path (Split-Path $exePath) -Leaf)"
  $iso = New-IsolatedProfile $dir
  $cfgHash = if (Test-Path $iso.CfgSrc) { (Get-FileHash $iso.CfgSrc).Hash } else { '' }
  for ($i = 0; $i -le $Runs; $i++) {
    $log = Join-Path $dir "app-$i.log"
    $env:TURKOSTREAM_DATA = $iso.Data; $env:TURKOSTREAM_CONFIG = $iso.Config; $env:TURKOSTREAM_LOG = 'info'
    $p = Start-Process -FilePath $exePath -WorkingDirectory (Split-Path $exePath) -RedirectStandardError $log -RedirectStandardOutput (Join-Path $dir "out-$i.log") -PassThru
    Remove-Item Env:TURKOSTREAM_* -ErrorAction SilentlyContinue
    Start-Sleep -Seconds $HoldSec
    $null = Stop-Tree $p.Id
    Start-Sleep -Seconds 2
    Protect-Log $log
    $perf = Get-Perf $log
    $rows += [pscustomobject]@{ exe = (Split-Path (Split-Path $exePath) -Leaf); run = $(if ($i) { "warm$i" } else { 'cold' }); window = $perf['startup -> window shown']; frame = $perf['startup -> first frame']; plugins = $perf['plugins loaded']; home = $perf['home complete']; hero = $perf['hero chosen'] }
  }
  if ($cfgHash -and (Get-FileHash $iso.CfgSrc).Hash -ne $cfgHash) { Write-Host 'HATA: gerçek config değişti; sonuç geçersiz'; exit 3 }
  Remove-Item $iso.Data, $iso.Config -Recurse -Force -ErrorAction SilentlyContinue
}
$rows | Format-Table -AutoSize | Out-String -Width 200
