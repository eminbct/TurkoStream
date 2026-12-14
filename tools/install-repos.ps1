# Hedef PC: temiz catalog.db'yi kopyalar ya da repos.json'u mevcut catalog.db'ye INSERT OR IGNORE ile birlestirir.
param([string]$Dest = (Join-Path $env:LOCALAPPDATA 'TurkoStream'))
$ErrorActionPreference = 'Stop'
$here = $PSScriptRoot
New-Item -ItemType Directory $Dest -Force | Out-Null
$db = Join-Path $Dest 'catalog.db'
if (!(Test-Path $db)) { Copy-Item (Join-Path $here 'catalog.db') $db; exit 0 }

$py = @("$env:LOCALAPPDATA\Programs\TurkoStream\media\vapoursynth\python.exe") + @(Get-Command python.exe -ErrorAction SilentlyContinue | ForEach-Object Source) |
      Where-Object { $_ -and (Test-Path $_) } | Select-Object -First 1
if (!$py) {  # birlestirecek SQLite araci yok: depolar sonraki kurulumda iceri aktarilsin diye birakilir
  Copy-Item (Join-Path $here 'repos.json') (Join-Path $Dest 'repos-import.json') -Force
  exit 0
}
$script = Join-Path $env:TEMP 'ts-merge-repos.py'
@'
import json, sqlite3, sys
d = json.load(open(sys.argv[2], encoding='utf-8'))
c = sqlite3.connect(sys.argv[1], timeout=15)
c.execute('create table if not exists repositories (url TEXT PRIMARY KEY, name TEXT NOT NULL, manifest_json TEXT NOT NULL, icon_url TEXT, plugin_count INTEGER DEFAULT 0, added_at INTEGER NOT NULL)')
cols = d['columns']
c.executemany('insert or ignore into repositories (%s) values (%s)' % (','.join(cols), ','.join('?' * len(cols))), d['rows'])
c.commit(); c.close()
'@ | Set-Content $script -Encoding ascii
& $py -I $script $db (Join-Path $here 'repos.json')
Remove-Item $script -Force -ErrorAction SilentlyContinue
exit $LASTEXITCODE
