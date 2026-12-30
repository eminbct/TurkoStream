# Builds engine/kasmayanstream-compat.jar (javaagent: Android-compatible regex handling) and,
# with -Test, runs the regression test with and without the agent.
# -Engine: the engine folder to build into (default: <repo>/engine).
param([switch]$Test, [string]$Engine)
$ErrorActionPreference = "Stop"
$root = Split-Path $PSScriptRoot
$src = Join-Path $PSScriptRoot "compat-agent"
$engine = if ($Engine) { $Engine } else { Join-Path $root "engine" }
$out = Join-Path $root ".work/compat-build"
$jdk = if ($env:JAVA_HOME) { Join-Path $env:JAVA_HOME "bin" } else { Split-Path (Get-Command javac).Source }
Remove-Item -Recurse -Force $out -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$out/classes", "$out/test" | Out-Null
$asm = Join-Path $engine "asm-9.10.1.jar"
& "$jdk/javac.exe" -encoding UTF-8 --release 17 -cp "$asm;$engine/jackson-core-2.13.1.jar;$engine/jackson-databind-2.13.1.jar;$engine/android-stubs.jar;$engine/app-shims.jar;$engine/kotlin-stdlib-2.4.0.jar;$engine/kotlinx-coroutines-core-jvm-1.11.0.jar" -d "$out/classes" (Get-ChildItem "$src/src" -Recurse -Filter *.java).FullName
if ($LASTEXITCODE) { throw "javac" }
"Premain-Class: kasmayanstream.compat.Agent`n" | Set-Content -Encoding ascii "$out/manifest.txt"
& "$jdk/jar.exe" --create --file (Join-Path $engine "kasmayanstream-compat.jar") --manifest "$out/manifest.txt" -C "$out/classes" .
if ($LASTEXITCODE) { throw "jar" }
# The jar must inherit engine/'s ACL (the sandbox grant lives there); a copied or
# protected DACL hides it from the AppContainer JVM.
& icacls (Join-Path $engine "kasmayanstream-compat.jar") /reset /Q | Out-Null
if ($LASTEXITCODE) { throw "icacls reset" }
# Keep profile copies in step so fast/dev runs never load a stale agent
# (only when building into the repo engine/, which is the copy source).
$jarPath = Join-Path $engine "kasmayanstream-compat.jar"
if ((Resolve-Path $engine).Path -eq (Resolve-Path (Join-Path $root "engine")).Path) {
    foreach ($p in "fast", "debug") {
        $dst = Join-Path $root "target/$p/engine"
        if (-not (Test-Path $dst)) { continue }
        Copy-Item -Force $jarPath (Join-Path $dst "kasmayanstream-compat.jar")
        & icacls (Join-Path $dst "kasmayanstream-compat.jar") /reset /Q | Out-Null
        if ($LASTEXITCODE) { throw "icacls reset ($p)" }
        Write-Host "compat jar -> target/$p/engine"
    }
}
if ($Test) {
    $cp = "$out/test;$out/classes;$engine/*"
    & "$jdk/javac.exe" -encoding UTF-8 -cp $cp -d "$out/test" "$src/test/RegexCompatTest.java" "$src/test/JsonCompatTest.java" "$src/test/StableCompatTest.java" "$src/test/AudioTracksTest.java" "$src/test/SettingsTest.java" "$src/test/JsoupRegexTest.java" "$src/test/FileCompatTest.java" "$src/test/OkHttpCompatTest.java" "$src/test/LinkStreamTest.java"
    if ($LASTEXITCODE) { throw "javac test" }
    $bad = 0
    foreach ($t in "RegexCompatTest", "JsonCompatTest", "StableCompatTest", "AudioTracksTest", "SettingsTest", "JsoupRegexTest", "FileCompatTest", "OkHttpCompatTest", "LinkStreamTest") {
        Write-Host "== $t : agent açık =="
        & "$jdk/java.exe" "-javaagent:$engine/kasmayanstream-compat.jar" -cp $cp $t
        if ($LASTEXITCODE) { $bad = 1 }
        Write-Host "== $t : agent kapalı (bug'ın yeniden üretimi; başarısız olması beklenir) =="
        & "$jdk/java.exe" -cp $cp $t
    }
    if ($bad) { exit 1 }
}
exit 0
