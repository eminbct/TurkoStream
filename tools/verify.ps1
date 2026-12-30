<#
Canlı doğrulama: mevcut TURKOSTREAM_DEMO kancasını (src/bridge/catalog.rs `demo`) izole veri profiliyle
çalıştırır, demo günlüğünü + uygulama günlüğünü (TURKOSTREAM_LOG=info) değerlendirir.
Çıkış kodu: 0 PASS, 1 FAIL, 2 INCONCLUSIVE, 3 kullanım/ortam hatası.

  tools\verify.ps1 -Test play                         # normal oynatma
  tools\verify.ps1 -Test seek   -Src pixeldrain       # +60 sn ileri sarma
  tools\verify.ps1 -Test buffering -Src pixeldrain    # +120 sn, önbellek yeniden dolumu
  tools\verify.ps1 -Test failover -Src workers        # istenen kaynak düşmeli, yedek sağlıklı oynamalı
  tools\verify.ps1 -Test fusion                       # Fusion verdict'i (aday yoksa INCONCLUSIVE)
  tools\verify.ps1 -SubShiftMs 4000 -SubSync auto     # TR altyazı bul + bilinen kaymayı otomatik senkron geri almalı
  tools\verify.ps1 -SubShiftMs 4000 -SubSync manual   # aynısı, Senkronla düğmesinin yolu (otomatik senkron kapalı)
  tools\verify.ps1 -EvalOnly <klasör>                 # var olan demo.log/app.log'u değerlendir
#>
param(
  [ValidateSet('play', 'seek', 'buffering', 'failover', 'fusion')][string]$Test = 'play',
  [string]$Query = 'Game of Thrones',   # kurulu eklentilerde aranır (boş repo URL'si)
  [int]$Episode = 1, [int]$Season = 1,
  [string]$Provider = '',               # arama sonucunda tercih edilen eklenti adı alt dizgesi
  [int]$SeasonNum = 0, [int]$EpNum = 0,   # doğrulanan gerçek sezon/bölüm numarası (0 = kontrol yok); -Season/-Episode liste indeksidir
  [string]$Quality = '', [string]$HostName = '',
  [string]$Src = '',                    # kaynak adı/ayrıntı alt dizgesi (istenen kaynak)
  [int]$Hold = 0, [int]$Seek = 0,       # 0 = teste göre varsayılan
  [int]$TimeoutSec = 300,
  [int]$MaxDropped = 50,
  [string]$Exe = '', [int]$FusionHold = 0, [switch]$FusionNext, [switch]$FusionThree, [int]$SubShiftMs = 0, [ValidateSet('', 'auto', 'manual')][string]$SubSync = '', [switch]$NoTranslate, [switch]$NoBuild, [string]$EvalOnly = ''
)
$ErrorActionPreference = 'Stop'
$Root = Split-Path -Parent $PSScriptRoot
$Exp = @{ Query = $Query; Provider = $Provider; SeasonNum = $SeasonNum; EpNum = $EpNum; Quality = $Quality; Host = $HostName }

function Read-Lines($p) { if (Test-Path $p) { @(Get-Content -LiteralPath $p -Encoding UTF8) } else { @() } }
function Num($s) { $d = 0.0; if ([double]::TryParse("$s", [Globalization.NumberStyles]::Float, [Globalization.CultureInfo]::InvariantCulture, [ref]$d)) { $d } else { $null } }

# --- Değerlendirici: saf fonksiyon, canlı bağımlılığı yok -------------------------------------------
function Invoke-Evaluate([string[]]$Demo, [string[]]$App, [string]$Test, [int]$Seek = 60, [int]$MaxDropped = 50, [bool]$TimedOut = $false, [hashtable]$Exp = @{}) {
  $Query = [string]$Exp.Query; $Provider = [string]$Exp.Provider
  $fail = New-Object Collections.Generic.List[string]
  $inc = New-Object Collections.Generic.List[string]
  $info = [ordered]@{}
  if ($Demo.Count -eq 0) { return [pscustomobject]@{ Verdict = 'INCONCLUSIVE'; Reasons = @('demo günlüğü yok/boş'); Info = $info } }

  # Durum satırları (bölüm geçişlerine göre segmentlenir)
  $stateList = New-Object Collections.Generic.List[object]
  $seekLines = New-Object Collections.Generic.List[int]
  $epIdx = 0; $epLabel = ''; $epHasStates = $false; $lastRound = -1
  for ($i = 0; $i -lt $Demo.Count; $i++) {
    $line = $Demo[$i]
    if ($line -match '^\[next\]\s') {
      if ($epHasStates) { $epIdx++; $epHasStates = $false }
      $epLabel = ''
      continue
    }
    if ($line -match '^now=(.*?)(?:\s*\||$)') {
      $lbl = $Matches[1].Trim()
      if ($epHasStates -and $lbl -and $lbl -ne $epLabel) { $epIdx++; $epHasStates = $false }
      if ($lbl) { $epLabel = $lbl }
      continue
    }
    if ($line -match '^fusion-trigger round=(\d+):(?:\s*now=(.*?)(?:\s*\||$))?') {
      $rn = [int]$Matches[1]
      $lbl = if ($Matches[2]) { $Matches[2].Trim() } else { '' }
      if ($epHasStates -and $rn -gt 0 -and ($lastRound -lt 0 -or $rn -gt $lastRound)) {
        $epIdx++; $epLabel = $lbl; $epHasStates = $false
      } elseif (-not $epHasStates -and $lbl -and -not $epLabel) {
        $epLabel = $lbl
      }
      if ($rn -gt $lastRound) { $lastRound = $rn }
      continue
    }
    if ($line -match '^seek \+') { $seekLines.Add($i); continue }
    if ($line -match '^\[\s*(\d+)s\]\s+t\+\s+(.*)$') {
      $kv = @{}; foreach ($m in [regex]::Matches($Matches[2], '(\S+?)=(\S*)')) { $kv[$m.Groups[1].Value] = $m.Groups[2].Value }
      $stateList.Add([pscustomobject]@{ Line = $i; Episode = $epIdx; EpLabel = $epLabel; Tag = [int]$Matches[1]; Pts = (Num $kv['pts']); Pfc = $kv['paused-for-cache']; Host = $kv['host']; Seekable = $kv['seekable']; Dropped = (Num $kv['dropped']); Cache = (Num $kv['cache-duration']) })
      $epHasStates = $true
    }
  }
  $states = $stateList.ToArray()
  $done = [bool]($Demo -contains 'DONE')
  $setupFail = $Demo | Where-Object { $_ -match '^(no results|no match|plugin not in list|bad TURKOSTREAM_DEMO)' } | Select-Object -First 1
  if ($setupFail) { $inc.Add("kurulum: $setupFail (kaynağa ulaşılamadı)") }
  if ($TimedOut) { $inc.Add('zaman aşımı') } elseif (-not $done) { $inc.Add('demo DONE yazmadı (eksik günlük)') }

  $ok = $null; $opv = ''
  # Açılan içerik sorguyla eşleşmeli (arama sırası başlığa göre değil); aksi hâlde test hedefi bulunamadı
  foreach ($l in $Demo) { $m = [regex]::Match($l, '^open key -?\d+: Some\(\("(.*?)", ".*?", "(.*?)"\)'); if ($m.Success) { $ok = $m.Groups[1].Value; $opv = $m.Groups[2].Value; break } }
  if ($Query) {
    if ($ok -eq $null) { $inc.Add('açılan içerik günlükte yok') }
    elseif ($ok.ToLowerInvariant() -notlike ('*' + $Query.ToLowerInvariant() + '*')) { $inc.Add("içerik bulunamadı: aranan '$Query', açılan '$ok'") }
  }

  if ($Provider -and $opv) {
    $pw = $Provider.ToLowerInvariant(); $ok1 = $opv.ToLowerInvariant(); $ok2 = ($opv -replace ' @\w+$', '').ToLowerInvariant()
    if ($pw -ne $ok1 -and $pw -ne $ok2) { $inc.Add("eklenti eşleşmedi: istenen '$Provider', açılan '$opv'") }
  } elseif ($Provider -and -not $opv) { $inc.Add('açılan eklenti günlükte yok') }
  $pk = $null; foreach ($l in $Demo) { $m = [regex]::Match($l, '^picked: season="(.*?)" ep-num=(-?\d+)'); if ($m.Success) { $pk = $m; break } }
  if ($Exp.EpNum -or $Exp.SeasonNum) {
    if (-not $pk) { $inc.Add('seçilen sezon/bölüm günlükte yok') }
    else {
      $sn = [regex]::Match($pk.Groups[1].Value, '\d+').Value
      if ($Exp.EpNum -and [int]$pk.Groups[2].Value -ne [int]$Exp.EpNum) { $inc.Add("bölüm eşleşmedi: istenen $($Exp.EpNum), seçilen $($pk.Groups[2].Value)") }
      if ($Exp.SeasonNum -and $sn -ne [string]$Exp.SeasonNum) { $inc.Add("sezon eşleşmedi: istenen $($Exp.SeasonNum), seçilen '$($pk.Groups[1].Value)'") }
    }
  }

  # İstenen vs. oynatılan kaynak
  $list = @{}; $lq = @{}
  $inList = $false
  foreach ($l in $Demo) {
    if ($l -match '^source list:') { $inList = $true; continue }
    if ($inList -and $l -match '^\s+(\d+):(.*?) \| (.*?) \| (.*?)( \*)?$') { $list[[int]$Matches[1]] = ($Matches[2] + ' / ' + $Matches[3]).Trim(); $lq[[int]$Matches[1]] = $Matches[4]; if ($Matches[5]) { $cur = [int]$Matches[1] } }
    elseif ($inList -and $l -notmatch '^\s') { $inList = $false }
  }
  $pick = $Demo | Where-Object { $_ -match "^pick source '.*' -> (-?\d+)" } | Select-Object -First 1
  $req = $null
  if ($pick -and $pick -match '-> (-?\d+)') { $req = [int]$Matches[1] }
  if ($req -eq $null -and $cur -ne $null) { $req = $cur }
  if ($pick -and $req -lt 0) { $inc.Add('istenen kaynak listede yok (eşleşme bulunamadı)'); $req = $null }
  $fo = @($App | Where-Object { $_ -match 'source failover' } | ForEach-Object { if ($_ -match 'from=(\d+)\s+to=(\S+)') { [pscustomobject]@{ From = [int]$Matches[1]; To = $Matches[2] } } })
  $played = $req
  if ($fo.Count -gt 0) { if ($fo[-1].To -match 'Some\((\d+)\)') { $played = [int]$Matches[1] } else { $played = $null } }
  $nm = { param($i) if ($i -eq $null) { 'yok' } elseif ($list.ContainsKey($i)) { "$i`:$($list[$i])" } else { "$i" } }
  $info['requested'] = & $nm $req
  $info['played'] = & $nm $played
  $info['failovers'] = $fo.Count
  if ($Exp.Quality -and $played -ne $null -and $lq.ContainsKey($played) -and $lq[$played].ToLowerInvariant() -notlike ('*' + ([string]$Exp.Quality).ToLowerInvariant() + '*')) { $inc.Add("kalite eşleşmedi: istenen '$($Exp.Quality)', oynatılan '$($lq[$played])'") }
  $hosts = @($states | Where-Object { $_.Host -and $_.Host -ne '-' } | ForEach-Object { $_.Host })
  $info['host'] = if ($hosts.Count) { $hosts[-1] } else { 'yok' }
  if ($Exp.Host -and $hosts.Count -and ($hosts[-1].ToLowerInvariant() -notlike ('*' + ([string]$Exp.Host).ToLowerInvariant() + '*'))) { $inc.Add("host eşleşmedi: istenen '$($Exp.Host)', oynatılan '$($hosts[-1])'") }
  $fellBack = ($fo.Count -gt 0)

  # İlk kare / PTS (bölüm bazlı)
  $withPts = @($states | Where-Object { $_.Pts -ne $null })
  $epReports = New-Object Collections.Generic.List[object]
  if ($states.Count -eq 0) { $inc.Add('hiç durum satırı yok (oynatma başlamadı veya hold kısa)') }
  elseif ($withPts.Count -eq 0) { $fail.Add('ilk kare yok: pts hiç ilerlemedi/boş') }
  else {
    $epGroups = @($states | Group-Object -Property Episode | Sort-Object { [int]$_.Name })
    $multiEp = ($epGroups.Count -gt 1)
    $firstTags = New-Object Collections.Generic.List[string]
    $ptsSummaries = New-Object Collections.Generic.List[string]
    for ($e = 0; $e -lt $epGroups.Count; $e++) {
      $eg = @($epGroups[$e].Group)
      $egPts = @($eg | Where-Object { $_.Pts -ne $null })
      $lblItem = $eg | Where-Object { $_.EpLabel } | Select-Object -First 1
      $lbl = if ($lblItem) { $lblItem.EpLabel } else { '' }
      $epTag = if ($lbl) { $lbl } else { "bölüm $($e + 1)" }
      if ($egPts.Count -eq 0) {
        $firstTags.Add('-')
        $ptsSummaries.Add('yok')
        $fail.Add($(if ($multiEp) { "ilk kare yok ($epTag): pts hiç ilerlemedi/boş" } else { 'ilk kare yok: pts hiç ilerlemedi/boş' }))
        $epReports.Add([ordered]@{ episode = ($e + 1); label = $lbl; first_pts_tag = $null; pts = $null; span = 0; advance = $null; monotonic = $false; samples = $eg.Count })
        continue
      }
      $firstTags.Add("$($egPts[0].Tag)s")
      $span = $egPts[-1].Tag - $egPts[0].Tag
      $adv = $egPts[-1].Pts - $egPts[0].Pts
      $ptsStr = ('{0:N1}->{1:N1}' -f $egPts[0].Pts, $egPts[-1].Pts)
      $ptsSummaries.Add($ptsStr)
      $mono = $true
      for ($k = 1; $k -lt $egPts.Count; $k++) {
        $prevLine = $egPts[$k - 1].Line; $currLine = $egPts[$k].Line
        $hasSeekBetween = $false
        foreach ($s in $seekLines) { if ($s -gt $prevLine -and $s -lt $currLine) { $hasSeekBetween = $true; break } }
        if (-not $hasSeekBetween -and $egPts[$k].Pts -lt $egPts[$k - 1].Pts - 0.5) { $mono = $false; break }
      }
      if (-not $mono) {
        $fail.Add($(if ($multiEp) { "PTS geriye gitti (seek dışı, $epTag)" } else { 'PTS geriye gitti (seek dışı)' }))
      }
      if ($Test -ne 'seek' -and $Test -ne 'buffering') {
        if ($span -ge 5 -and $adv -lt 0.5 * $span) {
          $fail.Add($(if ($multiEp) { ('PTS ilerlemedi ({0}): +{1:N1}s / {2}s' -f $epTag, $adv, $span) } else { ('PTS ilerlemedi: +{0:N1}s / {1}s' -f $adv, $span) }))
        }
      }
      $epReports.Add([ordered]@{ episode = ($e + 1); label = $lbl; first_pts_tag = "$($egPts[0].Tag)s"; pts = $ptsStr; span = $span; advance = [math]::Round($adv, 2); monotonic = $mono; samples = $egPts.Count })
    }
    $info['first_pts_tag'] = ($firstTags -join ' | ')
    $info['pts'] = ($ptsSummaries -join ' | ')
    if ($multiEp) { $info['pts_episodes'] = $epReports.Count }
  }
  # Önbellek duraklaması
  $pfc = @($states | Where-Object { $_.Pfc -eq 'yes' })
  $info['paused_for_cache_lines'] = $pfc.Count
  if ($states.Count -gt 0 -and $states[-1].Pfc -eq 'yes') { $fail.Add('oynatma sonunda hâlâ önbellek bekliyor (paused-for-cache=yes)') }
  elseif ($pfc.Count -ge 2) { $fail.Add("$($pfc.Count) durum satırında önbellek duraklaması") }
  # Düşen kare (mpv son özet; yoksa durum satırı)
  $dr = $Demo | Where-Object { $_ -match '^mpv (frame-drop-count|decoder-frame-drop-count) = (\d+)' } | ForEach-Object { [int]$Matches[2] }
  $dTotal = if ($dr) { ($dr | Measure-Object -Sum).Sum } elseif ($states.Count -gt 0 -and $states[-1].Dropped -ne $null) { $states[-1].Dropped } else { $null }
  $info['dropped'] = if ($dTotal -ne $null) { $dTotal } else { 'yok' }
  if ($dTotal -ne $null -and $dTotal -gt $MaxDropped) { $fail.Add("düşen kare $dTotal > $MaxDropped") }
  elseif ($dTotal -eq $null -and $done) { $inc.Add('düşen kare değeri günlükte yok') }

  # Seek sonucu
  if ($Test -in 'seek', 'buffering') {
    $sl = $Demo | Where-Object { $_ -match '^seek \+(\d+(\.\d+)?) s' } | Select-Object -First 1
    if (-not $sl) { $inc.Add('seek günlüğü yok (hold çok kısa veya oynatma erken bitti)') }
    else {
      $n = Num ([regex]::Match($sl, '\+(\d+(\.\d+)?)').Groups[1].Value)
      $si = [array]::IndexOf($Demo, $sl)
      $b = @($withPts | Where-Object { $_.Line -lt $si }) | Select-Object -Last 1
      $a = @($withPts | Where-Object { $_.Line -gt $si })
      if (-not $b -or $a.Count -lt 2) { $inc.Add('seek öncesi/sonrası yeterli durum satırı yok') }
      elseif ($b.Seekable -eq 'no') { $inc.Add('kaynak seekable=no: seek tampona kırpılır, ölçülemez') }
      else {
        # Beklenen konum: seek öncesi pts + istenen + geçen süre; tolerans max(5 sn, %10) (anahtar kare/önbellek)
        $tol = [math]::Max(5.0, 0.1 * $n)
        $worst = 0.0
        foreach ($x in $a) { $e = [math]::Abs($x.Pts - ($b.Pts + $n + ($x.Tag - $b.Tag))); if ($e -gt $worst) { $worst = $e } }
        $info['seek'] = ('hedef +{0:N0}s, en kötü sapma {1:N1}s (tol {2:N1}s)' -f $n, $worst, $tol)
        if ($worst -gt $tol) { $fail.Add(('seek hedef konuma inmedi: sapma {0:N1}s > {1:N1}s' -f $worst, $tol)) }
        if ($a[-1].Pts -le $a[0].Pts) { $fail.Add('seek sonrası PTS ilerlemiyor') }
      }
    }
  }

  # Kaynak failover: yedek asıl kaynağın başarısı sayılmaz
  if ($fellBack) {
    if ($Test -eq 'failover') {
      # Geçiş öncesi kaynak = istenen olmalı; sonrası farklı ve sağlıklı oynamalı
      if ($req -ne $null -and $fo[0].From -ne $req) { $inc.Add("failover istenen kaynaktan başlamadı (from=$($fo[0].From), istenen=$req)") }
      elseif ($played -eq $null -or $played -eq $req) { $inc.Add('failover sonrası farklı kaynak yok') }
      elseif ($withPts.Count -eq 0) { $inc.Add('failover sonrası oynatma görülmedi') }
      elseif ($fail.Count -eq 0) { $info['note'] = "failover: $($info['requested']) -> $($info['played']) (istenen kaynak başarılı sayılmaz)" }
    } else { $fail.Add("istenen kaynak düştü, yedekle oynatıldı (requested=$($info['requested']) played=$($info['played']))") }
  } elseif ($Test -eq 'failover') { $inc.Add('failover tetiklenmedi (kaynak düşmedi; test uygulanamadı)') }
  if ($fo.Count -eq 0 -and $App.Count -eq 0 -and $Test -in 'failover', 'fusion') { $inc.Add('uygulama günlüğü yok') }

  # Fusion: tetik + baÅŸlangÄ±Ã§ kanÄ±tÄ± + Ã¶lÃ§Ã¼mler (tetik yoksa/Fusion baÅŸlamadÄ±ysa PASS yok)
  if ($Test -eq 'fusion') {
    $trig = @($Demo | Where-Object { $_ -match '^fusion-trigger round=\d+: now=' })
    $trigNo = @($Demo | Where-Object { $_ -match '^fusion-trigger round=\d+: NOT sent' })
    $want = if ($FusionThree) { 3 } elseif ($FusionNext) { 2 } else { 1 }
    $info['triggers'] = "$($trig.Count)/$want"
    if ($trig.Count -lt $want) { $fail.Add("Fusion tetiklenmedi ($($trig.Count)/$want tetik; $($trigNo.Count) gÃ¶nderilemedi)") }
    $started = @($App | Where-Object { $_ -match 'fusion: (searching other plugins|candidate|session timing|visual capture on)' })
    $fx = @($App | Where-Object { $_ -match 'fusion: candidate( |$)' -and $_ -match 'verdict=' })
    if ($started.Count -eq 0) { $fail.Add('Fusion baÅŸlamadÄ±: uygulama gÃ¼nlÃ¼ÄŸÃ¼nde fusion satÄ±rÄ± yok') }
    elseif ($fx.Count -eq 0) { $inc.Add('Fusion baÅŸladÄ± ama aday/verdict yok') }
    else {
      $v = [regex]::Match($fx[-1], 'verdict=(\w+)').Groups[1].Value; $info['fusion'] = $v
      $locks = @($App | Where-Object { $_ -match 'visual sync outcome=Lock ' }).Count
      if ($v -eq 'Verified') { } elseif ($v -eq 'Visual' -and $locks -ge $want) { } elseif ($v -eq 'Visual') { $inc.Add("Fusion verdict=Visual, Lock $locks/$want") } elseif ($v -eq 'Inconclusive') { $inc.Add('Fusion verdict=Inconclusive') } else { $fail.Add("Fusion verdict=$v") }
    }
    $ts = { param($l) try { [datetime]::Parse(($l -split ' ')[0], [Globalization.CultureInfo]::InvariantCulture, 'RoundtripKind') } catch { $null } }
    $srch = @($App | Where-Object { $_ -match 'fusion: searching other plugins' }); $capOn = @($App | Where-Object { $_ -match 'fusion: visual capture on' })
    if ($srch.Count -and $capOn.Count) { $info['capture_after_search_s'] = [math]::Round(((& $ts $capOn[0]) - (& $ts $srch[0])).TotalSeconds, 2) }
    $info['early_ms'] = (@($App | ForEach-Object { if ($_ -match 'early provisional apply ms=(\d+)') { $Matches[1] } }) -join ',')
    $info['session'] = (@($App | ForEach-Object { if ($_ -match 'session timing total_ms=(\d+) discovery_ms=(\d+).*?(?:net|ffmpeg)_bytes=(\d+)') { "total=$($Matches[1]) disc=$($Matches[2]) ffmpeg=$([math]::Round([double]$Matches[3]/1MB,1))MB" } }) -join ' | ')
    $timed = @($App | Where-Object { $_ -match 'session timing .*aid_ms=\d+ .*first_play_ms=\d+' })
    if ($timed.Count) {
      $info['stages_ms'] = @($timed | ForEach-Object {
        ([regex]::Matches($_, '(?:first_found|first_tr|first_lock|aid|first_play|verified)_ms=\d+').Value -join ' ')
      }) -join ' | '
      $playing = @($timed | Where-Object { $_ -match 'first_play_ms=[1-9]\d*\b' -and $_ -match 'found=true\b' })
      if ($playing.Count -lt $want) { $inc.Add("Fusion ses saati ve kalıcı seçim doğrulanamadı ($($playing.Count)/$want)") }
    }
    $info['cache_hit'] = "$(@($App | Where-Object { $_ -match 'provider searched.*cache_hit=true' }).Count)/$(@($App | Where-Object { $_ -match 'provider searched' }).Count)"
    $info['sync'] = (@($App | ForEach-Object { if ($_ -match 'visual sync outcome=(\w+) \{ offset: (-?[\d.]+)') { "$($Matches[1])@$([math]::Round([double]$Matches[2],3))" } }) -join ',')
    $info['rollback'] = @($App | Where-Object { $_ -match 'provisional selection rolled back|switch did not take|özgün sese dönüldü|contradict' }).Count
    $info['discovery_stopped'] = @($App | Where-Object { $_ -match 'dub (?:verified|playing), stopping remaining discovery' }).Count
  }  $verdict = if ($fail.Count) { 'FAIL' } elseif ($inc.Count) { 'INCONCLUSIVE' } else { 'PASS' }
  $reqO = [ordered]@{ query = $Query; provider = $Provider; season_num = $Exp.SeasonNum; episode_num = $Exp.EpNum; host = $Exp.Host; quality = $Exp.Quality; source_index = $req; source = (& $nm $req) }
  $actO = [ordered]@{ opened_title = $ok; opened_provider = $opv; picked = $(if ($pk) { $pk.Value } else { $null }); source_index = $played; source = (& $nm $played); quality = $(if ($played -ne $null -and $lq.ContainsKey($played)) { $lq[$played] } else { $null }); host = $info['host']; failover_from = $(if ($fo.Count) { $fo[0].From } else { $null }) }
  [pscustomobject]@{ Verdict = $verdict; Reasons = @($fail + $inc); Info = $info; Requested = $reqO; Actual = $actO; Episodes = $epReports.ToArray() }
}

function Write-Report($r, $dir) {
  Write-Host ("{0}  {1}" -f $r.Verdict, (($r.Info.GetEnumerator() | ForEach-Object { "$($_.Key)=$($_.Value)" }) -join ' '))
  foreach ($x in $r.Reasons) { Write-Host "  - $x" }
  if ($dir) { Write-Host "  log: $dir" }
  switch ($r.Verdict) { 'PASS' { 0 } 'FAIL' { 1 } default { 2 } }
}

# Yalnız bu testin başlattığı süreç ağacı (JVM motoru, FFmpeg, uygulama): PID soy ağacı; ada göre öldürme yok
function Stop-Tree([int]$RootPid) {
  $all = @(Get-CimInstance Win32_Process | Select-Object ProcessId, ParentProcessId)
  $ids = New-Object Collections.Generic.List[int]; $ids.Add($RootPid)
  for ($i = 0; $i -lt $ids.Count; $i++) { foreach ($c in $all) { if ($c.ParentProcessId -eq $ids[$i] -and -not $ids.Contains([int]$c.ProcessId)) { $ids.Add([int]$c.ProcessId) } } }
  foreach ($id in $ids) { Stop-Process -Id $id -Force -ErrorAction SilentlyContinue }
  Start-Sleep -Milliseconds 500
  $left = @($ids | Where-Object { Get-Process -Id $_ -ErrorAction SilentlyContinue })
  [pscustomobject]@{ Killed = $ids.Count - $left.Count; Left = $left.Count }
}

function Protect-Log([string]$p) {
  if (-not (Test-Path $p)) { return }
  $t = $null
  foreach ($try in 1..10) { try { $t = [IO.File]::ReadAllText($p); break } catch { Start-Sleep -Milliseconds 500 } }
  if ($null -eq $t) { Write-Host "uyarı: $p temizlenemedi (kilitli)"; return }
  $t = [regex]::Replace($t, '(?i)https?://[^\s"''<>]+', '<url>')
  $t = [regex]::Replace($t, '(?i)\b(authorization|cookie|token|sig|signature|key|password|apikey)\b(["'']?\s*[=:]\s*)[^\s,;&"'']+', '$1$2<redacted>')
  [IO.File]::WriteAllText($p, $t)
}

# --- İzole profil ------------------------------------------------------------------------------------
# Claude Code (MSIX masaüstü uygulaması) içinden başlayan süreçler %LOCALAPPDATA%/%APPDATA%'yı
# Packages\Claude_*\LocalCache katmanıyla birleşik görür; gölge dosyalar gerçeklerini gizler
# (2026-12-06 catalog.db bölünmesi). Kaynak bu yüzden sanallaştırmasız yoldan (\\localhost\X$) okunur.
function Get-RealPath([string]$p) {
  if (-not $env:CLAUDECODE -or $p -notmatch '^([A-Za-z]):\\(.*)$') { return $p }
  $unc = "\\localhost\$($Matches[1])`$\$($Matches[2])"
  if (Test-Path -LiteralPath $unc) { return $unc }
  throw "sanallaştırmasız yol okunamadı: $unc (Claude oturumunda gerçek veri birleşik görünümden okunmaz)"
}

# Her çalıştırmaya benzersiz DATA/CONFIG: gerçek veriden yalnız okunur, kopyaya yazılır.
function New-IsolatedProfile([string]$Dir) {
  $real = Get-RealPath (Join-Path $env:LOCALAPPDATA 'TurkoStream')
  $cfgSrc = Get-RealPath (Join-Path $env:APPDATA 'TurkoStream\config.json')
  $data = Join-Path $Dir 'profile'; $conf = Join-Path $Dir 'config'
  if ((Test-Path $data) -or (Test-Path $conf)) { throw "profil zaten var: $Dir" }
  New-Item -ItemType Directory -Force $data, $conf | Out-Null
  foreach ($n in 'plugins', 'engine') { if (Test-Path (Join-Path $real $n)) { Copy-Item (Join-Path $real $n) $data -Recurse -Force } }
  # catalog.db yalnız WAL'ıyla birlikte tutarlıdır (uygulama kapalıyken)
  foreach ($n in 'catalog.db', 'catalog.db-wal') { if (Test-Path (Join-Path $real $n)) { Copy-Item (Join-Path $real $n) $data -Force } }
  if (Test-Path $cfgSrc) { Copy-Item $cfgSrc $conf -Force }
  [pscustomobject]@{ Data = $data; Config = $conf; CfgSrc = $cfgSrc }
}

# --- Ana akış ----------------------------------------------------------------------------------------
if ($MyInvocation.InvocationName -eq '.') { return }   # dot-source: yalnız fonksiyonlar (selftest)

if ($EvalOnly) {
  $r = Invoke-Evaluate (Read-Lines (Join-Path $EvalOnly 'demo.log')) (Read-Lines (Join-Path $EvalOnly 'app.log')) $Test $(if ($Seek) { $Seek } else { 60 }) $MaxDropped $false $Exp
  exit (Write-Report $r $EvalOnly)
}

if (-not $Exe) { $Exe = Join-Path $Root 'target\fast\TurkoStream.exe' }
if (-not (Test-Path $Exe)) { Write-Host "exe yok: $Exe (cargo build --profile fast)"; exit 3 }
if (Get-Process TurkoStream -ErrorAction SilentlyContinue) { Write-Host 'TurkoStream zaten çalışıyor; kapatın.'; exit 3 }

# Güncel fast exe varsa derleme yok
$newest = Get-ChildItem (Join-Path $Root 'src'), (Join-Path $Root 'ui'), (Join-Path $Root 'crates') -Recurse -File -Include *.rs, *.slint -ErrorAction SilentlyContinue | Sort-Object LastWriteTime | Select-Object -Last 1
if ($newest -and $newest.LastWriteTime -gt (Get-Item $Exe).LastWriteTime) {
  if ($NoBuild) { Write-Host "uyarı: exe kaynaktan eski ($($newest.Name)); -NoBuild"; if ((Get-Item (Join-Path $Root 'src\brand.rs')).LastWriteTime -gt (Get-Item $Exe).LastWriteTime) { Write-Host 'exe TURKOSTREAM_CONFIG izolasyonunu desteklemiyor; durduruldu'; exit 3 } }
  elseif (Get-Process rustc, cargo, link -ErrorAction SilentlyContinue) { Write-Host 'başka derleme çalışıyor; -NoBuild ile eski exe kullanın'; exit 3 }
  else { Write-Host 'exe eski: cargo build --profile fast'; Push-Location $Root; & cargo build --profile fast; $rc = $LASTEXITCODE; Pop-Location; if ($rc) { exit 3 } }
}

$def = @{ play = @(30, 0); seek = @(45, 60); buffering = @(60, 120); failover = @(40, 0); fusion = @(75, 0) }[$Test]
$hold = if ($Hold) { $Hold } else { $def[0] }
if ($Test -eq 'fusion' -and -not $FusionHold) { $FusionHold = 90 }
$seekS = if ($Seek) { $Seek } else { $def[1] }

# İzole profil: kurulu eklentiler/katalog kopyalanır, gerçek veri klasörüne yazılmaz
$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$out = Join-Path $Root "target\verify\$stamp-$PID-$Test"
$iso = New-IsolatedProfile $out
$prof = $iso.Data; $cfgIso = $iso.Config; $cfg = $iso.CfgSrc   # gerçek config: yalnız değişmediği doğrulanır
$cfgHash = if (Test-Path $cfg) { (Get-FileHash $cfg).Hash } else { '' }
# -SubSync: yalnız izole config kopyasında TR altyazı bulma (+ auto için otomatik senkron) açılır
if ($SubSync) {
  $cj = Join-Path $cfgIso 'config.json'
  $c = if (Test-Path $cj) { Get-Content $cj -Raw -Encoding UTF8 | ConvertFrom-Json } else { [pscustomobject]@{} }
  if (-not $c.smart_sub) { $c | Add-Member -Force smart_sub ([pscustomobject]@{}) }
  $c.smart_sub | Add-Member -Force auto_find_tr $true
  $c.smart_sub | Add-Member -Force auto_sync ($SubSync -eq 'auto')
  if ($NoTranslate) { $c.smart_sub | Add-Member -Force auto_translate_embedded $false }   # indirilen altyazının yolu
  $c | Add-Member -Force remembered_sub_lang ''   # 'off' koordinatörü hiç başlatmaz
  [IO.File]::WriteAllText($cj, ($c | ConvertTo-Json -Depth 20), (New-Object Text.UTF8Encoding $false))
}

$demoLog = Join-Path $out 'demo.log'; $appLog = Join-Path $out 'app.log'
$env:TURKOSTREAM_DATA = $prof
$env:TURKOSTREAM_CONFIG = $cfgIso                     # ayarlar da izole (src/brand.rs)
$env:TURKOSTREAM_LOG = 'info'
$env:TURKOSTREAM_DEMO = "|x|$Query|$Episode|$Season"   # parts[0] boş = profildeki kurulu eklentiler
$env:TURKOSTREAM_DEMO_LOG = $demoLog
$env:TURKOSTREAM_DEMO_HOLD = "$hold"
if ($Provider) { $env:TURKOSTREAM_DEMO_PROVIDER = $Provider }
if ($Test -eq 'fusion') { $env:TURKOSTREAM_DEMO_FUSION = "$FusionHold"; if ($FusionNext -or $FusionThree) { $env:TURKOSTREAM_DEMO_FUSION_NEXT = '1' }; if ($FusionThree) { $env:TURKOSTREAM_DEMO_FUSION_THREE = '1' } }
if ($EpNum) { $env:TURKOSTREAM_DEMO_EPNUM = "$EpNum" }
if ($Quality) { $env:TURKOSTREAM_DEMO_QUALITY = $Quality }
if ($Src) { $env:TURKOSTREAM_DEMO_SRC = $Src } else { Remove-Item Env:TURKOSTREAM_DEMO_SRC -ErrorAction SilentlyContinue }
if ($SubShiftMs) { $env:TURKOSTREAM_DEMO_SUB_SHIFT_MS = "$SubShiftMs"; $env:TURKOSTREAM_DEMO_SUB_DUMP = (Join-Path $out "subdump") } else { Remove-Item Env:TURKOSTREAM_DEMO_SUB_SHIFT_MS -ErrorAction SilentlyContinue }
if ($SubSync -eq 'manual') { $env:TURKOSTREAM_DEMO_SUB_MANUAL = '1' } else { Remove-Item Env:TURKOSTREAM_DEMO_SUB_MANUAL -ErrorAction SilentlyContinue }
if ($seekS) { $env:TURKOSTREAM_DEMO_SEEK = "$seekS" } else { Remove-Item Env:TURKOSTREAM_DEMO_SEEK -ErrorAction SilentlyContinue }

$p = Start-Process -FilePath $Exe -WorkingDirectory (Split-Path $Exe) -RedirectStandardError $appLog -RedirectStandardOutput (Join-Path $out 'stdout.log') -PassThru
$t0 = Get-Date; $timedOut = $false
try { while ($true) {
  Start-Sleep -Seconds 2
  if ($p.HasExited) { break }
  $dl = Read-Lines $demoLog
  if ($dl -contains 'DONE') { Start-Sleep -Seconds 2; break }
  if ($dl | Where-Object { $_ -match '^(no results|no match|plugin not in list|bad TURKOSTREAM_DEMO)' }) { Start-Sleep -Seconds 2; break }   # demo erken bıraktı
  if (((Get-Date) - $t0).TotalSeconds -gt $TimeoutSec) { $timedOut = $true; break }
} } finally { $tree = Stop-Tree $p.Id }
if ($tree.Left) { Write-Host "uyarı: $($tree.Left) test süreci kapanmadı" }
Remove-Item Env:TURKOSTREAM_* -ErrorAction SilentlyContinue

# Gerçek ayar dosyası değiştiyse: geri yükleme YOK, ortam hatası (izolasyon delindi)
$cfgBroken = ($cfgHash -ne '') -and (Test-Path $cfg) -and ((Get-FileHash $cfg).Hash -ne $cfgHash)
Protect-Log $demoLog; Protect-Log $appLog; Protect-Log (Join-Path $out 'stdout.log')
Remove-Item $prof, $cfgIso -Recurse -Force -ErrorAction SilentlyContinue

if ($cfgBroken) { Write-Host 'HATA: gerçek config.json değişti (izolasyon delindi); sonuç geçersiz, geri yüklenmedi'; exit 3 }
$r = Invoke-Evaluate (Read-Lines $demoLog) (Read-Lines $appLog) $Test $seekS $MaxDropped $timedOut $Exp
$r.Info['test'] = $Test
$r | ConvertTo-Json -Depth 4 | Set-Content (Join-Path $out 'result.json') -Encoding UTF8
exit (Write-Report $r $out)
