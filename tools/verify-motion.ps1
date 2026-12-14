# Windows interactive smoke test. Post input to the isolated Slint overlay only.
# PrintWindow reads the catalogue, never the video host or another app.
param(
    [string]$Exe = '',
    [string]$PresentMon = '',
    [int]$Monitor = 0,
    [ValidateSet('off','x2','auto')][string]$Mode = 'x2',
    [switch]$ResampleControl,
    [switch]$Windowed
)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing,System.Windows.Forms
if (-not ('MotionCheck' -as [type])) {
    Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class MotionCheck {
    [DllImport("user32")] public static extern IntPtr GetWindow(IntPtr h, int cmd);
    [DllImport("user32")] public static extern int GetWindowThreadProcessId(IntPtr h, out int pid);
    [DllImport("user32")] public static extern int GetDpiForWindow(IntPtr h);
    [DllImport("user32")] public static extern bool GetWindowRect(IntPtr h, int[] rect);
    [DllImport("user32")] public static extern bool GetClientRect(IntPtr h, int[] rect);
    [DllImport("user32")] public static extern bool PostMessage(IntPtr h, int msg, int w, int l);
    [DllImport("user32")] public static extern bool PrintWindow(IntPtr h, IntPtr dc, int flags);
}
"@
}
if ($PresentMon) {
    & "$PSScriptRoot/measure-motion.ps1" -Exe $Exe -PresentMon $PresentMon -Monitor $Monitor -Mode $Mode -ResampleControl:$ResampleControl -Windowed:$Windowed
    return
}
function Invoke-MotionTap($x, $y) {
    $pos = ([int]$y -shl 16) -bor [int]$x
    [void][MotionCheck]::PostMessage($overlay, 512, 0, $pos)
    [void][MotionCheck]::PostMessage($overlay, 513, 1, $pos)
    Start-Sleep -Milliseconds 28
    [void][MotionCheck]::PostMessage($overlay, 514, 0, $pos)
}
function Measure-Popover {
    $dc = $graphics.GetHdc()
    try {
        if (![MotionCheck]::PrintWindow($overlay, $dc, 3)) { throw 'PrintWindow failed' }
    } finally { $graphics.ReleaseHdc($dc) }
    # Sample a fixed grid within the profile card. No screenshots are saved.
    $total = 0
    for ($y = 88; $y -lt 310; $y += 14) {
        for ($x = 35; $x -lt 350; $x += 14) {
            $c = $bitmap.GetPixel([int]($width - $x * $scale), [int]($y * $scale))
            $total += [int]$c.R + $c.G + $c.B
        }
    }
    return $total
}
function Test-Transition($name, $x, $y) {
    $first = Measure-Popover
    Invoke-MotionTap $x $y
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $samples = foreach ($ms in 22,55,85,115,150) {
        $remaining = $ms - $clock.ElapsedMilliseconds
        if ($remaining -gt 0) { Start-Sleep -Milliseconds $remaining }
        Measure-Popover
    }
    Start-Sleep -Milliseconds 300
    $last = Measure-Popover
    if ([Math]::Abs($last - $first) -lt 1000) { throw "$name endpoint did not change" }
    $fractions = $samples | ForEach-Object { ($_ - $first) / ($last - $first) }
    Write-Verbose "$name $fractions"
    $middle = @($fractions | Where-Object { $_ -gt 0.02 -and $_ -lt 0.98 })
    "$name intermediate samples = $($middle.Count)/5"
    if ($middle.Count -lt 2 -or [Math]::Abs($middle[-1] - $middle[0]) -lt 0.05) { throw "$name skipped intermediate frames" }
}
$launch = & "$PSScriptRoot/run-isolated.ps1" -Fresh -Exe $Exe
if ("$launch" -notmatch 'pid=(\d+)') { throw 'Isolated startup failed' }
$app = Get-Process -Id $Matches[1]
$bitmap = $graphics = $parked = $null
try {
    Start-Sleep -Seconds 3
    $app.Refresh()
    $overlay = [MotionCheck]::GetWindow($app.MainWindowHandle, 6) # GW_ENABLEDPOPUP
    $owner = 0
    [void][MotionCheck]::GetWindowThreadProcessId($overlay, [ref]$owner)
    if ($owner -ne $app.Id -or $overlay -eq $app.MainWindowHandle) { throw 'No isolated overlay' }
    $scale = [MotionCheck]::GetDpiForWindow($overlay) / 96.0
    $rect = [int[]]::new(4)
    # The native resize handler consults the real pointer even for posted input.
    # Park it away from all edges and restore only if the user did not move it.
    [void][MotionCheck]::GetWindowRect($overlay, $rect)
    $original = [Windows.Forms.Cursor]::Position
    $parked = [Drawing.Point]::new(($rect[0]+$rect[2])/2, ($rect[1]+$rect[3])/2)
    [Windows.Forms.Cursor]::Position = $parked
    [void][MotionCheck]::GetClientRect($overlay, $rect)
    $width = $rect[2]
    $bitmap = [Drawing.Bitmap]::new($width, $rect[3])
    $graphics = [Drawing.Graphics]::FromImage($bitmap)
    $avatar = $width - 176 * $scale
    $closed = Measure-Popover
    Test-Transition open $avatar (34 * $scale)
    $opened = Measure-Popover
    Test-Transition close ($width / 2) (360 * $scale)
    Invoke-MotionTap $avatar (34 * $scale)
    Start-Sleep -Milliseconds 80
    Invoke-MotionTap ($width / 2) (360 * $scale)
    Start-Sleep -Milliseconds 45
    Invoke-MotionTap $avatar (34 * $scale)
    Start-Sleep -Milliseconds 400
    if ([Math]::Abs((Measure-Popover) - $opened) -gt 0.1 * [Math]::Abs($opened - $closed)) {
        throw 'Rapid reversal did not settle on the open card'
    }
    'Reversal settled'
} finally {
    if ($parked -and [Windows.Forms.Cursor]::Position -eq $parked) { [Windows.Forms.Cursor]::Position = $original }
    if ($graphics) { $graphics.Dispose() }
    if ($bitmap) { $bitmap.Dispose() }
    if (!$app.HasExited) { [void]$app.CloseMainWindow() }
}
