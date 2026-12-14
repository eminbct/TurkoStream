# TurkoStream kurulum paketi: staging + Inno Setup. Önce release derlemesi yapılmış olmalı.
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
Set-Location $root
$ver   = (Select-String -Path (Join-Path $root 'Cargo.toml') -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1).Matches[0].Groups[1].Value
if (!$ver) { throw 'Cargo.toml sürümü okunamadı' }
$stage = Join-Path $root 'target\dist-stage'
$rel   = Join-Path $root 'target\release'
$jre   = Join-Path $root 'target\jre-min'

foreach ($f in "$rel\TurkoStream.exe", "$rel\ac-launch.exe") { if (!(Test-Path $f)) { throw "Eksik: $f" } }
if (!(Test-Path "$jre\bin\java.exe")) {
  & jlink --add-modules java.base,java.instrument,java.logging,java.sql,java.xml,java.naming,java.net.http,java.management,java.desktop,java.prefs,java.scripting,java.security.jgss,java.security.sasl,jdk.crypto.ec,jdk.crypto.cryptoki,jdk.unsupported,jdk.httpserver,jdk.zipfs,jdk.localedata,jdk.charsets,jdk.naming.dns --strip-debug --no-header-files --no-man-pages --compress zip-6 --output $jre
  if ($LASTEXITCODE) { throw 'jlink başarısız' }
}

if (Test-Path $stage) { Remove-Item $stage -Recurse -Force }
New-Item -ItemType Directory $stage | Out-Null
Copy-Item "$rel\TurkoStream.exe", "$rel\ac-launch.exe" $stage
Copy-Item 'binaries\libmpv-2.dll', 'binaries\ffmpeg.exe', 'THIRD_PARTY.md', 'LICENSE' $stage
Copy-Item 'licenses' "$stage\licenses" -Recurse
Copy-Item $jre "$stage\jre" -Recurse
Copy-Item 'engine' "$stage\engine" -Recurse
New-Item -ItemType Directory "$stage\media" | Out-Null
& robocopy 'media\vapoursynth' "$stage\media\vapoursynth" /E /XD __pycache__ /NFL /NDL /NJH /NJS /NP | Out-Null
if ($LASTEXITCODE -ge 8) { throw 'robocopy başarısız' }

$iscc = @("$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe", "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe", "$env:ProgramFiles\Inno Setup 6\ISCC.exe") | Where-Object { Test-Path $_ } | Select-Object -First 1
if (!$iscc) { throw 'ISCC.exe yok: winget install --id JRSoftware.InnoSetup -e' }
& $iscc "/DAppVersion=$ver" 'installer\turkostream.iss'
if ($LASTEXITCODE) { throw 'ISCC başarısız' }

# Güncelleme paketi: yalnızca Setup.exe + latest.json (SHA-256 zorunlu doğrulama).
New-Item -ItemType Directory -Force dist | Out-Null
$setup = "dist\TurkoStream-$ver-Setup.exe"
if (Test-Path 'dist\TurkoStream.exe') { Remove-Item 'dist\TurkoStream.exe' -Force }
$sha = (Get-FileHash $setup -Algorithm SHA256).Hash.ToLower()
$feed = [ordered]@{
  version   = $ver
  platforms = [ordered]@{ 'windows-x86_64' = [ordered]@{
    url    = "https://github.com/eminbct/TurkoStream/releases/download/v$ver/TurkoStream-$ver-Setup.exe"
    sha256 = $sha } }
}
[IO.File]::WriteAllText((Join-Path $root 'dist\latest.json'), ($feed | ConvertTo-Json -Depth 5), (New-Object Text.UTF8Encoding $false))
foreach ($f in "dist\TurkoStream-$ver-Setup.exe", 'dist\latest.json') {
  Get-Item $f | ForEach-Object { '{0} {1:N1} MB' -f $_.FullName, ($_.Length/1MB) }
}
