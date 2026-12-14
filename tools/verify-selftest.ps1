# Değerlendirici testi: örnek günlükler tools\verify-fixtures\<ad>\ ; beklenen: ad öneki (pass-/fail-/inconclusive-).
. "$PSScriptRoot\verify.ps1"
$Fx = Join-Path $PSScriptRoot 'verify-fixtures'
$testOf = @{
  'pass-seek' = 'seek'; 'fail-seek' = 'seek'; 'fail-seek-half' = 'seek'
  'pass-failover' = 'failover'; 'inconclusive-failover-wrongfrom' = 'failover'
  'pass-fusion' = 'fusion'; 'fail-fusion-not-started' = 'fusion'
  'pass-fusion-next' = 'fusion'; 'fail-fusion-next-backward' = 'fusion'
  'fail-fusion-next-stuck' = 'fusion'; 'fail-fusion-next-ep2-no-pts' = 'fusion'
}
$reasonOf = @{
  'fail-pts-backward' = '^PTS geriye gitti \(seek dışı\)$'
  'fail-fusion-next-backward' = 'PTS geriye gitti \(seek dışı, S1 · B3 — Lord Snow\)'
  'fail-fusion-next-stuck' = 'PTS ilerlemedi \(S1 · B3 — Lord Snow\):'
  'fail-fusion-next-ep2-no-pts' = 'ilk kare yok \(S1 · B3 — Lord Snow\):'
}
$expOf = @{
  'pass-play' = @{ Query = 'Game of Thrones' }; 'inconclusive-wrongtitle' = @{ Query = 'Oppenheimer' }
  'pass-provider-key' = @{ Query = 'Game of Thrones'; Provider = 'Dizi @abcd1234'; SeasonNum = 1; EpNum = 2; Host = 'h.example'; Quality = '1080' }
  'inconclusive-wrongprovider' = @{ Provider = 'FourKHDHub' }; 'inconclusive-samename-otherrepo' = @{ Provider = 'Dizi @ffff0000' }
  'inconclusive-wrongseason' = @{ SeasonNum = 1 }; 'inconclusive-wrongepisode' = @{ EpNum = 2 }
  'inconclusive-wronghost' = @{ Host = 'cdn.other' }; 'inconclusive-wrongquality' = @{ Quality = '2160' }
}
$bad = 0
foreach ($d in Get-ChildItem $Fx -Directory) {
  $t = if ($testOf[$d.Name]) { $testOf[$d.Name] } else { 'play' }
  $r = Invoke-Evaluate (Read-Lines "$($d.FullName)\demo.log") (Read-Lines "$($d.FullName)\app.log") $t 60 50 $false $(if ($expOf[$d.Name]) { $expOf[$d.Name] } else { @{} })
  $want = ($d.Name -split '-')[0].ToUpperInvariant()
  $ok = $r.Verdict -eq $want
  if ($ok -and $reasonOf.ContainsKey($d.Name)) {
    $ok = [bool]($r.Reasons | Where-Object { $_ -match $reasonOf[$d.Name] })
  }
  if ($ok -and $d.Name -eq 'pass-fusion-next') {
    $ok = ($r.Episodes.Count -eq 2) -and ($r.Info['pts'] -like '* | *') -and ($r.Info['pts_episodes'] -eq 2)
  }
  if (-not $ok) { $bad++ }
  '{0,-5} {1,-30} got={2,-12} {3}' -f $(if ($ok) { 'ok' } else { 'BAD' }), $d.Name, $r.Verdict, ($r.Reasons -join '; ')
}
# A provisional aid alone or a rolled-back switch must not pass.
foreach ($case in @(@(0, 'true', 'INCONCLUSIVE'), @(1320, 'false', 'INCONCLUSIVE'), @(1320, 'true', 'PASS'))) {
  $app = @(Read-Lines "$Fx\pass-fusion\app.log") + "fusion: session timing total_ms=2500 discovery_ms=80 first_found_ms=80 first_tr_ms=260 first_lock_ms=1100 aid_ms=1200 verified_ms=1900 first_play_ms=$($case[0]) ffmpeg_bytes=1024 found=$($case[1])"
  $r = Invoke-Evaluate (Read-Lines "$Fx\pass-fusion\demo.log") $app 'fusion' 60 50 $false @{}
  if ($r.Verdict -ne $case[2] -or $r.Info.stages_ms -notmatch "first_play_ms=$($case[0])") { $bad++ }
  "fusion clock=$($case[0]) kept=$($case[1]) got=$($r.Verdict)"
}
# Süreç temizliği: yalnız test ağacı ölür, yabancı süreç yaşar
$stranger = Start-Process powershell -ArgumentList '-NoProfile', '-Command', 'Start-Sleep 60' -PassThru -WindowStyle Hidden
$parent = Start-Process powershell -ArgumentList '-NoProfile', '-Command', "Start-Process ping -ArgumentList '-n','60','127.0.0.1' -WindowStyle Hidden; Start-Sleep 60" -PassThru -WindowStyle Hidden
Start-Sleep -Seconds 3
$res = Stop-Tree $parent.Id
$kids = $res.Killed
$okTree = ($kids -ge 2) -and ($res.Left -eq 0) -and -not (Get-Process -Id $parent.Id -ErrorAction SilentlyContinue)
$okStranger = [bool](Get-Process -Id $stranger.Id -ErrorAction SilentlyContinue)
Stop-Process -Id $stranger.Id -Force -ErrorAction SilentlyContinue
'{0,-5} stop-tree killed={1} left={2} stranger-alive={3}' -f $(if ($okTree -and $okStranger) { 'ok' } else { 'BAD' }), $kids, $res.Left, $okStranger
if (-not ($okTree -and $okStranger)) { $bad++ }
exit $bad
