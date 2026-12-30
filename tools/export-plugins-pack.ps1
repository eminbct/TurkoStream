# TurkoStream eklenti paketi: yalniz .cs3 dosyalari + temiz 'repositories' tablosu. Kaynak salt-okunur.
# Kullanim: tools\export-plugins-pack.ps1 [-Source <klasor>]
param([string]$Source)
$ErrorActionPreference = 'Stop'
$root  = Split-Path $PSScriptRoot -Parent
Set-Location $root
$stage = Join-Path $root 'target\plugin-pack-stage'

if (!$Source) {
  $ts = Join-Path $env:LOCALAPPDATA 'TurkoStream'
  $Source = if (Test-Path (Join-Path $ts '.migrated-turkostream-v1')) { $ts } else { Join-Path $env:LOCALAPPDATA 'KasmayanStream' }
}
if (!(Test-Path "$Source\catalog.db")) { throw "catalog.db yok: $Source" }
Write-Host "Kaynak (salt-okunur): $Source"

if (Test-Path $stage) { Remove-Item $stage -Recurse -Force }
New-Item -ItemType Directory "$stage\plugins" | Out-Null

# 1) yalniz .cs3
$cs3 = Get-ChildItem "$Source\plugins" -Filter *.cs3 -File
foreach ($f in $cs3) { Copy-Item $f.FullName "$stage\plugins\" }

# 2) catalog.db'yi (WAL dahil) gecici kopyadan oku; yalniz repositories tablosunu cikar
$tmp = Join-Path $env:TEMP ("ts-pack-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory $tmp | Out-Null
foreach ($n in 'catalog.db', 'catalog.db-wal', 'catalog.db-shm') { if (Test-Path "$Source\$n") { Copy-Item "$Source\$n" $tmp } }
$py = Join-Path $tmp 'export.py'
@'
import json, sqlite3, sys, os
src, out = sys.argv[1], sys.argv[2]
s = sqlite3.connect(src)
d = sqlite3.connect(os.path.join(out, 'catalog.db'))
# sema: kaynaktaki tum tablolar BOS olusturulur; yalniz repositories dolar
for name, sql in s.execute("select name, sql from sqlite_master where type='table' and name not like 'sqlite_%'").fetchall():
    d.execute(sql)
cols = [r[1] for r in s.execute('pragma table_info(repositories)')]
rows = s.execute('select %s from repositories' % ','.join(cols)).fetchall()
d.executemany('insert into repositories (%s) values (%s)' % (','.join(cols), ','.join('?' * len(cols))), rows)
d.commit()
d.execute('pragma journal_mode=delete'); d.execute('vacuum'); d.close()
json.dump({'columns': cols, 'rows': rows}, open(os.path.join(out, 'repos.json'), 'w', encoding='utf-8'), ensure_ascii=False)
print(len(rows))
'@ | Set-Content $py -Encoding ascii
$n = & python -I $py "$tmp\catalog.db" $stage
if ($LASTEXITCODE) { throw 'export.py basarisiz' }
Remove-Item $tmp -Recurse -Force

Copy-Item (Join-Path $PSScriptRoot 'install-repos.ps1') $stage
$merge = Join-Path $root 'target\release\merge-repos.exe'
if (!(Test-Path $merge)) { throw "Eksik: $merge (cargo build --release -p merge-repos)" }
Copy-Item $merge $stage
# merge-repos.exe VC++ calisma zamanina bagli; hedef PC'de olmayabilir, yaninda gider.
$vcName = 'vcruntime140.dll'
$vcrt = $null
$vsw = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
if (Test-Path $vsw) {
  $vs = & $vsw -latest -products * -property installationPath
  if ($vs) { $vcrt = Get-ChildItem (Join-Path $vs 'VC\Redist\MSVC') -Recurse -Filter $vcName -ErrorAction SilentlyContinue | Where-Object { $_.FullName -match '\\x64\\Microsoft\.VC\d+\.CRT\\' -and $_.FullName -notmatch 'onecore' } | Select-Object -First 1 -ExpandProperty FullName }
}
if (!$vcrt) { $vcrt = Join-Path $env:SystemRoot "System32\$vcName" }
if (!(Test-Path $vcrt)) { throw "$vcName bulunamadi" }
Copy-Item $vcrt $stage

# 3) dogrulama + Inno
$chk = Join-Path $env:TEMP 'ts-pack-check.py'
@'
import sqlite3, sys
c = sqlite3.connect(sys.argv[1])
for (t,) in c.execute("select name from sqlite_master where type='table' and name not like 'sqlite_%'").fetchall():
    print('%s=%d' % (t, c.execute('select count(*) from "%s"' % t).fetchone()[0]))
'@ | Set-Content $chk -Encoding ascii
Write-Host 'Tablo satirlari:'; & python -I $chk "$stage\catalog.db"

$iscc = @("$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe", "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe") | Where-Object { Test-Path $_ } | Select-Object -First 1
if (!$iscc) { throw 'ISCC.exe yok' }
& $iscc 'installer\plugin-pack.iss'
if ($LASTEXITCODE) { throw 'ISCC basarisiz' }
Write-Host ("cs3 sayisi: {0}" -f $cs3.Count)
Get-Item 'dist\TurkoStream-EklentiPaketi.exe' | ForEach-Object { '{0} {1:N1} MB' -f $_.FullName, ($_.Length / 1MB) }
