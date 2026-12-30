# Called by verify-motion.ps1 -PresentMon <PresentMon 2.x exe> [-Monitor 2] [-Mode off]
# Fullscreen controls use the same binary and scene with -ResampleControl.
param($Exe, $PresentMon, [int]$Monitor, $Mode, [switch]$ResampleControl, [switch]$Windowed)
$ErrorActionPreference = 'Stop'
if (Get-Process cargo,rustc,link,lld-link,cl -ErrorAction SilentlyContinue) { throw 'Build active' }
if (!$PresentMon -or !(Test-Path -LiteralPath $PresentMon -PathType Leaf)) {
    Write-Warning 'PresentMon unavailable. Use trace=yes and Media Info for local playback diagnostics.'
    return
}
$pm = (Get-Item -LiteralPath $PresentMon).FullName
$screen = [Windows.Forms.Screen]::AllScreens[$Monitor]
if (!$screen -or $Monitor -lt 0) { throw 'Monitor index unavailable' }
$dir = Join-Path $PSScriptRoot "../target/motion/$(Get-Date -Format yyyyMMdd-HHmmss-fff)-$PID"
New-Item -ItemType Directory "$dir/profile","$dir/config" | Out-Null
$dir = (Get-Item $dir).FullName
$dir
$engine = if ($env:KS_MEASURE_ENGINE) { $env:KS_MEASURE_ENGINE } else { 'rife' }
$quality = if ($env:KS_MEASURE_QUALITY) { $env:KS_MEASURE_QUALITY } else { 'auto' }
$duration = if ($env:KS_MEASURE_DURATION) { [int]$env:KS_MEASURE_DURATION } else { 14 }
$hevc804 = $env:KS_MEASURE_FIXTURE -eq 'hevc10_804'
$winStart = if ($duration -ge 20) { 5 } else { 3 }
$winEnd = $duration - 1
$clipSec = if ($duration -ge 20) { [Math]::Round(($duration + 8) * 1001 / 1000.0, 3) } else { 20.02 }

if ($hevc804) {
    $cacheClip = Join-Path (Split-Path $dir -Parent) "pan-1920x804-hevc10-${duration}s.mp4"
    if (!(Test-Path -LiteralPath $cacheClip -PathType Leaf)) {
        $pan = "testsrc2=3840x804:rate=24000/1001,trim=end_frame=1,loop=loop=-1:size=1:start=0,setpts=N/(24000/1001*TB),crop=1920:804:x='8*mod(n,240)':y=0,negate=enable='gte(n,240)'"
        & ffmpeg -hide_banner -loglevel error -y -f lavfi -i $pan -f lavfi -i 'anullsrc=r=48000:cl=stereo' -t $clipSec -c:v libx265 -preset fast -crf 18 -pix_fmt yuv420p10le -c:a aac $cacheClip
        if ($LASTEXITCODE) { throw 'HEVC10 804p fixture generation failed' }
    }
    $clip = $cacheClip
} elseif ($env:KS_MEASURE_FIXTURE -eq 'uhd') {
    $clip = "$dir/uhd.mp4"
    & ffmpeg -hide_banner -loglevel error -f lavfi -i 'testsrc2=3840x2160:rate=24000/1001' -f lavfi -i 'anullsrc=r=48000:cl=stereo' -t $clipSec -c:v libx264 -preset ultrafast -crf 22 -c:a aac $clip
    if ($LASTEXITCODE) { throw 'UHD fixture generation failed' }
} else {
    $clip = "$dir/pan.mp4"
    # One frozen texture moving eight pixels per frame. Hard cut at 10.010 s.
    $pan = "testsrc2=3840x1080:rate=24000/1001,trim=end_frame=1,loop=loop=-1:size=1:start=0,setpts=N/(24000/1001*TB),crop=1920:1080:x='8*mod(n,240)':y=0,negate=enable='gte(n,240)'"
    & ffmpeg -hide_banner -loglevel error -f lavfi -i $pan -f lavfi -i 'anullsrc=r=48000:cl=stereo' -t $clipSec -c:v libx264 -preset veryfast -crf 16 -pix_fmt yuv420p -c:a aac $clip
    if ($LASTEXITCODE) { throw 'Fixture generation failed' }
}
@{
    volume=50; speed=1; remember_position=$false; auto_play=$true
    motion=@{mode=$Mode; quality=$quality}
    window=@{x=$screen.Bounds.X+160; y=$screen.Bounds.Y+100; width=1440; height=810; fullscreen=!$Windowed}
} | ConvertTo-Json | Set-Content "$dir/config/config.json" -Encoding UTF8
$oldLog = $env:TURKOSTREAM_LOG
$oldAB = $env:TURKOSTREAM_MOTION_AB
try {
    $env:TURKOSTREAM_LOG = 'debug'
    $abParts = @('sample=yes')
    if ($oldAB) { $abParts += $oldAB }
    if ($engine -eq 'gpu') { $abParts += 'motion.engine=gpu' } # the spare engine
    if ($ResampleControl) { $abParts += 'vsync=display-resample' }
    $env:TURKOSTREAM_MOTION_AB = ($abParts -join ';')
    $launch = & "$PSScriptRoot/run-isolated.ps1" -Dir $dir -Exe $Exe -LocalClip $clip
} finally {
    $env:TURKOSTREAM_LOG = $oldLog
    $env:TURKOSTREAM_MOTION_AB = $oldAB
}
if ("$launch" -notmatch 'pid=(\d+)') { throw 'Isolated startup failed' }
$app = Get-Process -Id $Matches[1]
try {
    Start-Sleep -Seconds 3
    $app.Refresh()
    $video = [MotionCheck]::GetWindow($app.MainWindowHandle, 5) # GW_CHILD
    $ui = [MotionCheck]::GetWindow($app.MainWindowHandle, 6) # GW_ENABLEDPOPUP
    foreach ($h in $video,$ui) {
        $owner = 0
        [void][MotionCheck]::GetWindowThreadProcessId($h, [ref]$owner)
        if ($owner -ne $app.Id -or $h -eq $app.MainWindowHandle) { throw 'Unexpected playback window' }
    }
    $actual = [Windows.Forms.Screen]::FromHandle($video).DeviceName
    if ($actual -ne $screen.DeviceName) { throw "Wrong screen $actual" }
    $start = [DateTime]::UtcNow
    "pid=$($app.Id) video=$video overlay=$ui screen=$actual utc=$($start.ToString('o'))" |
        Set-Content "$dir/run.txt"
    $capture = Start-Process $pm -WindowStyle Hidden -PassThru -WorkingDirectory $dir -RedirectStandardError "$dir/pm.err" -ArgumentList "--session_name KSMotion$PID --v1_metrics --process_id $($app.Id) --timed $duration --terminate_after_timed --no_console_stats --output_file trace.csv"
    $pmHandle = $capture.Handle
    $pmFailed = $false
    Start-Sleep -Milliseconds 700
    if ($capture.HasExited) {
        $pmErr = if (Test-Path "$dir/pm.err") { (Get-Content "$dir/pm.err" | Where-Object { $_ -match '^error:' } | Select-Object -First 1) } else { '' }
        $pmFailed = $true
        "presentmon_error=$pmErr (exit=$($capture.ExitCode))" | Add-Content "$dir/run.txt"
        Write-Warning "PresentMon exited early ($pmErr); continuing ${duration}s app-log capture without PresentMon CSV."
        $deadline = $start.AddSeconds($duration)
        while ([DateTime]::UtcNow -lt $deadline -and !$app.HasExited) {
            Start-Sleep -Milliseconds 950
        }
    } else {
        while (!$capture.WaitForExit(950)) {
            $engines = Get-CimInstance Win32_PerfFormattedData_GPUPerformanceCounters_GPUEngine -Filter "Name LIKE 'pid_$($app.Id)_%'" |
                Where-Object Name -like "pid_$($app.Id)_*"
            $peak = ($engines | Measure-Object UtilizationPercentage -Maximum).Maximum
            "$([DateTime]::UtcNow.ToString('o')) peak_engine_pct=$peak" | Add-Content "$dir/run.txt"
        }
        if ($capture.ExitCode) { throw "PresentMon failed, see $dir/pm.err" }
    }
} finally {
    if (!$app.HasExited) { [void]$app.CloseMainWindow(); [void]$app.WaitForExit(3000) }
}
$log = Get-Content "$dir/motion.log"
$steady = @($log | Where-Object {
    if ($_ -match 'motion sample:|decoder in use:') {
        $elapsed = ([DateTimeOffset]::Parse(($_ -split ' ')[0]).UtcDateTime - $start).TotalSeconds
        $elapsed -ge $winStart -and $elapsed -lt $winEnd
    }
})
$states = @($steady | Where-Object { $_ -match 'motion sample:' })
if ($states.Count -lt 8) { throw "Short sample in $dir" }
$state = $states[-1]
$decodes = @($steady | Where-Object { $_ -match 'decoder in use:' })
$decode = $decodes[-1]
if ($state -notmatch 'source=23\.976\d* mode=(\S+)' -or $decode -notmatch 'fps=([\d.]+).*display=([\d.]+)') { throw "Missing counters in $dir" }
$fps = [double]$Matches[1]
$hz = [double]$Matches[2]
$expected = if ($Mode -eq 'off') { 24000/1001 } else { 48000/1001 }
if ($hz -le 1) { throw 'Missing display refresh rate' }
# mpv reports mistimed frames only when syncing to the display.
if ($decodes.Count -lt 8 -or ($decodes -match ' (dropped|delayed|sync|display)=\?') -or
    ($decodes -match ' mistimed=\? .*sync=yes ') -or
    ($states -match ' (decoder_drop|seeking|cache|pause|speed)=\?')) { throw 'Missing steady-state counters' }
if ($states -match 'seeking=yes|cache=yes|pause=yes') { throw "Interrupted playback in $dir" }
$drift = foreach ($s in $states) {
    if ($s -notmatch ' av=(-?[\d.]+) ') { throw 'A/V sync unavailable' }
    [Math]::Abs([double]$Matches[1] * 1000)
}
"max_sampled_av_ms=$([Math]::Round(($drift | Measure-Object -Maximum).Maximum, 3))"
if ($decodes[0] -match 'dropped=(\d+) delayed=(\d+) mistimed=(\d+)') {
    $d0 = [int]$Matches[1]; $l0 = [int]$Matches[2]; $m0 = [int]$Matches[3]
    if ($decode -match 'dropped=(\d+) delayed=(\d+) mistimed=(\d+)') {
        "steady_delta dropped=$([int]$Matches[1]-$d0) delayed=$([int]$Matches[2]-$l0) mistimed=$([int]$Matches[3]-$m0) totals=($($Matches[1])/$($Matches[2])/$($Matches[3]))"
    }
} elseif ($decodes[0] -match 'dropped=(\d+) delayed=(\d+) mistimed=\? sync=no ') {
    $d0 = [int]$Matches[1]; $l0 = [int]$Matches[2]
    if ($decode -match 'dropped=(\d+) delayed=(\d+) mistimed=\? sync=no ') {
        "steady_delta dropped=$([int]$Matches[1]-$d0) delayed=$([int]$Matches[2]-$l0) mistimed=n/a"
    }
}
$states[0]
$decodes[0]
$state
$decode
if ($pmFailed -or !(Test-Path "$dir/trace.csv")) {
    "presentmon=unavailable (see $dir/pm.err)"
    if ([Math]::Abs($fps - $expected) -gt 0.1) { Write-Warning "Unexpected output $fps fps on $hz Hz" }
    return
}
# PM v1 has no HWND column. Require both owned windows above and keep each
# runtime/chain separate. A display-sync redraw is not a new source frame.
$rows = Import-Csv "$dir/trace.csv" | Where-Object {
    $_.ProcessID -eq $app.Id -and [double]$_.TimeInSeconds -ge $winStart -and [double]$_.TimeInSeconds -lt $winEnd
}
$videoChains = @($rows | Where-Object Runtime -eq DXGI | Group-Object SwapChainAddress)
if ($videoChains.Count -ne 1 -or !$videoChains[0].Name) { throw 'Missing or ambiguous DXGI video swapchain' }
$videoModes = @($videoChains[0].Group | Group-Object PresentMode)
if ($videoModes.Count -eq 0 -or !$videoModes[0].Name) { throw 'Missing video PresentMode' }
if ($videoModes.Count -gt 1) { Write-Warning "Video PresentMode changed: $(($videoModes | ForEach-Object { "$($_.Name)=$($_.Count)" }) -join ', ')" }
"video_pid=$($app.Id) DXGI=$($videoChains[0].Name) mode=$($videoModes[0].Name) displayed presents only, content uniqueness unknown"
foreach ($chain in ($rows | Group-Object Runtime,SwapChainAddress)) {
    $modes = @($chain.Group | Group-Object PresentMode)
    if ($modes.Count -gt 1) { Write-Warning "Presentation mode changed. Exclude this run from steady comparisons." }
    $modes | ForEach-Object { "$($_.Name) presents=$($_.Count)" }
    $missed = @($chain.Group | Where-Object { $_.Dropped -ne '0' }).Count
    $ms = @($chain.Group | Where-Object { $_.Dropped -eq '0' -and [double]$_.msBetweenDisplayChange -gt 0 } |
        ForEach-Object { [double]$_.msBetweenDisplayChange })
    if (!$ms.Count) {
        if ($chain.Group[0].Runtime -eq 'DXGI') { throw "Nothing displayed on $($chain.Name)" }
        "$($chain.Name) displayed=0/$($chain.Count) missed=$missed"
        continue
    }
    $sorted = @($ms | Sort-Object)
    $p95 = $sorted[[Math]::Ceiling($ms.Count * 0.95)-1]
    $p99 = $sorted[[Math]::Ceiling($ms.Count * 0.99)-1]
    $mbp = @($chain.Group | Where-Object { [double]$_.msBetweenPresents -gt 0 } | ForEach-Object { [double]$_.msBetweenPresents } | Sort-Object)
    $mbpStr = if ($mbp.Count) {
        $mp50 = [Math]::Round($mbp[[Math]::Ceiling($mbp.Count/2)-1], 3)
        $mp95 = [Math]::Round($mbp[[Math]::Ceiling($mbp.Count*0.95)-1], 3)
        $mp99 = [Math]::Round($mbp[[Math]::Ceiling($mbp.Count*0.99)-1], 3)
        $off10 = @($mbp | Where-Object { $_ -lt 18.747 -or $_ -gt 22.913 }).Count
        $off10Pct = [Math]::Round(100.0 * $off10 / $mbp.Count, 2)
        "mbp_p50=$mp50 mbp_p95=$mp95 mbp_p99=$mp99 off5_10pct=$off10Pct%"
    } else { "" }
    $cadence = 'UI'
    if ($chain.Group[0].Runtime -eq 'DXGI') {
        if ($fps -le 0) { throw 'Missing video rate' }
        $redraw = $decode -match 'sync=yes '
        foreach ($d in $decodes) {
            if ($d -notmatch 'display=([\d.]+)' -or [Math]::Abs([double]$Matches[1] - $hz) -gt 1 -or
                (($d -match 'sync=yes ') -ne $redraw)) { throw 'Display clock changed' }
        }
        $ratio = if ($redraw) { 1.0 } else { $hz / $fps }
        $outside = $off5 = $run = $longest = 0
        foreach ($t in $ms) {
            $ticks = [Math]::Round($t * $hz / 1000)
            if ($ticks -ne 5) { $off5++ }
            if ($ticks -lt [Math]::Floor($ratio) -or $ticks -gt [Math]::Ceiling($ratio)) { $outside++ }
            if ($ticks -gt [Math]::Ceiling($ratio)) { $run++ } else { $run = 0 }
            $longest = [Math]::Max($longest, $run)
        }
        $off5Pct = [Math]::Round(100.0 * $off5 / $ms.Count, 2)
        $outPct = [Math]::Round(100.0 * $outside / $ms.Count, 2)
        $cadence = "display_sync=$redraw off5=$off5 ($off5Pct%) outside=$outside ($outPct%) longest_late=$longest missed=$missed"
    }
    "$($chain.Name) displayed=$($ms.Count)/$($chain.Count) p50=$($sorted[[Math]::Ceiling($ms.Count/2)-1]) p95=$p95 p99=$p99 max=$($sorted[-1]) ms $mbpStr $cadence"
}
if ([Math]::Abs($fps - $expected) -gt 0.1) { throw "Unexpected output $fps fps on $hz Hz" }
