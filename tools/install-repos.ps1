# Hedef PC: temiz catalog.db'yi kopyalar ya da repos.json'u mevcut catalog.db'ye INSERT OR IGNORE ile birlestirir.
param([string]$Dest = (Join-Path $env:LOCALAPPDATA 'TurkoStream'))
$ErrorActionPreference = 'Stop'
$here = $PSScriptRoot
New-Item -ItemType Directory $Dest -Force | Out-Null
$db = Join-Path $Dest 'catalog.db'
if (!(Test-Path $db)) { Copy-Item (Join-Path $here 'catalog.db') $db; exit 0 }

# Python gerektirmez: birlestirici (crates/merge-repos) paketle birlikte gelir.
$tool = Join-Path $here 'merge-repos.exe'
if (!(Test-Path $tool)) { throw "Eksik: $tool" }
& $tool $db (Join-Path $here 'repos.json')
exit $LASTEXITCODE
