use super::*;

fn lock(offset: f64) -> visual::Outcome {
    visual::Outcome::Lock {
        offset,
        windows: 4,
        span: 6.0,
        s1: 0.02,
        margin: 0.4,
    }
}

#[test]
fn visual_policy_requires_independence_identity_and_consistent_anchors() {
    let mut rep = VisualReport {
        captured: Instant::now(),
        outcome: lock(-3.0),
        remote: None,
        why: None,
        p0: 20.0,
        live_s: 16.0,
        live_lost: 0,
        refs: Default::default(),
        net_mb: None,
        match_ms: 0,
        wall_ms: 0,
        held_ms: 0,
    };
    let audio = Outcome {
        pick: Some(Default::default()),
        n_audio: 1,
        lang: Lang::of("tur", ""),
        audio_only: false,
        verdict: Verdict::Inconclusive,
        note: String::new(),
        auto: true,
        anchors: vec![],
        local: None, identified: true, speed_ready: false,
        tempo: None, cache_key: None,
        gates: String::new(),
    };
    let mut local = audio.clone();
    reconcile(&mut local, &rep, true, 600.0);
    assert!(local.auto && matches!(local.verdict, Verdict::Visual { .. }) && !local.verdict.verified());
    cache_put(1001, None, local.verdict);
    assert!(cache_get(1001).is_none());
    rep.remote = Some(lock(-3.01));
    let mut distant = audio.clone();
    reconcile(&mut distant, &rep, true, 600.0);
    assert!(distant.auto && distant.verdict.verified());
    for remote in [None, Some(lock(-3.01))] {
        rep.remote = remote;
        let mut unidentified = audio.clone();
        reconcile(&mut unidentified, &rep, false, 600.0);
        assert!(!unidentified.auto && !unidentified.verdict.verified());
    }
    for remote in [
        lock(3.0),
        visual::Outcome::Unsupported("kayma".into()),
    ] {
        rep.remote = Some(remote);
        let mut wrong = audio.clone();
        reconcile(&mut wrong, &rep, true, 600.0);
        assert!(!wrong.auto && !wrong.verdict.verified());
    }
    // Non-contradicting remote Open keeps a clean same-speed local lock playing
    // (unverified, uncached), while rate-mismatch locks still require confirmation.
    rep.remote = Some(visual::Outcome::Open("belirsiz"));
    let mut unconfirmed = audio.clone();
    reconcile(&mut unconfirmed, &rep, true, 600.0);
    assert!(unconfirmed.auto && !unconfirmed.verdict.verified());
    rep.refs.verify_rate = true;
    let mut rate_unconfirmed = audio.clone();
    reconcile(&mut rate_unconfirmed, &rep, true, 600.0);
    rep.refs.verify_rate = false;
    assert!(!rate_unconfirmed.auto && !rate_unconfirmed.verdict.verified());
    rep.remote = Some(lock(-3.0));
    let mut pal = audio.clone();
    pal.pick.as_mut().unwrap().channels = 2;
    rep.refs.tempo = Some(1001./960.);
    reconcile(&mut pal, &rep, true, 600.);
    assert!(pal.auto && pal.verdict.verified() && pal.tempo == rep.refs.tempo);
    assert!(pal.cache_key.is_none());
    rep.refs.tempo = None;
    let mut contradictory = audio.clone();
    contradictory.anchors = vec![(21.0, 3.0), (200.0, -3.0), (500.0, -3.0)];
    reconcile(&mut contradictory, &rep, true, 600.0);
    assert!(!contradictory.auto && !contradictory.verdict.verified());
    for verdict in [Verdict::OtherEdit, Verdict::Tempo { rate: 1.04, offset: None }, Verdict::SameAudio] {
        let mut rejected = audio.clone();
        rejected.verdict = verdict.clone();
        reconcile(&mut rejected, &rep, true, 600.0);
        assert!(!rejected.auto && rejected.verdict == verdict);
    }
}

/// Operation 05 final: the picture alone may play the dub provisionally
/// (every gate passed); the audio that arrives later either confirms it or
/// rolls it back, never silently.
#[test]
fn provisional_picture_lock_and_late_audio_contradiction() {
    let rep = VisualReport {
        captured: Instant::now(),
        outcome: lock(-2.920),
        remote: None,
        why: None,
        p0: 300.0,
        live_s: 14.0,
        live_lost: 0,
        refs: Default::default(),
        net_mb: None,
        match_ms: 0,
        wall_ms: 0,
        held_ms: 0,
    };
    let base = Outcome {
        pick: Some(Default::default()),
        n_audio: 1,
        lang: Lang::of("", "Türkçe Dublaj"),
        audio_only: false,
        verdict: Verdict::NotFound,
        note: String::new(),
        auto: true,
        anchors: vec![],
        local: None, identified: true, speed_ready: false,
        tempo: None, cache_key: None,
        gates: String::new(),
    };
    // Early: clean same-speed local visual lock with all gates passed plays automatically.
    let mut early = base.clone();
    reconcile(&mut early, &rep, true, 2400.0);
    assert!(early.auto && !contradiction(&early.verdict));
    assert_eq!(early.verdict, Verdict::Visual { offset: -2.920, windows: 4, span: 6.0 });
    // Timeline gate failed: never automatic, however good the picture.
    let mut apart = base.clone();
    reconcile(&mut apart, &rep, false, 2400.0);
    assert!(!apart.auto);
    // Language gate failed (auto false): manual only.
    let mut unnamed = base.clone();
    unnamed.auto = false;
    reconcile(&mut unnamed, &rep, true, 2400.0);
    assert!(!unnamed.auto && !unnamed.verdict.verified());
    // Late audio agreeing: kept (and verified once independent).
    let mut agree = base.clone();
    agree.verdict = Verdict::Verified { offset: -2.925, matched: 3, max_error: 0.02 };
    agree.anchors = vec![(100.0, -2.925), (900.0, -2.92), (1800.0, -2.915)];
    reconcile(&mut agree, &rep, true, 2400.0);
    assert!(agree.auto && agree.verdict.verified() && !contradiction(&agree.verdict));
    // Late audio contradicting: a definite contradiction → rollback.
    let mut other = base.clone();
    other.verdict = Verdict::Verified { offset: -1.0, matched: 3, max_error: 0.02 };
    reconcile(&mut other, &rep, true, 2400.0);
    assert!(!other.auto && contradiction(&other.verdict));
    for v in [Verdict::SameAudio, Verdict::Tempo { rate: 1.04, offset: None }, Verdict::OtherEdit] {
        let mut late = base.clone();
        late.verdict = v;
        reconcile(&mut late, &rep, true, 2400.0);
        assert!(!late.auto && contradiction(&late.verdict));
    }
    // No contradiction: clean same-speed local visual lock stays automatic.
    for v in [Verdict::NotFound, Verdict::Inconclusive] {
        let mut late = base.clone();
        late.verdict = v;
        reconcile(&mut late, &rep, true, 2400.0);
        assert!(late.auto && !contradiction(&late.verdict), "{:?}", late.verdict);
    }
}

#[test]
fn verified_cache_separates_header_contexts() {
    let main = HttpCtx::from_pairs("https://video.example/main", [], None);
    let a = HttpCtx::from_pairs("https://dub.example/stream", [], None);
    let b = HttpCtx::from_pairs(&a.url, [], Some("https://other.example/"));
    let key = cache_key(&main, &a, 150.0);
    let v = Verdict::Verified {
        offset: -3.0,
        matched: 2,
        max_error: 0.0,
    };
    cache_put(key, None, v.clone());
    assert_eq!(cache_get(key), Some(v));
    assert!(cache_get(cache_key(&main, &b, 150.0)).is_none());
}

/// A silent, tagged dub leaves the visual path as the only sync evidence.
/// Both files are generated from the existing 80 s visual probe fixture.
#[cfg(windows)]
#[test]
#[ignore = "needs libmpv, ffmpeg, TURKOSTREAM_VS_FX and an isolated TEMP"]
fn visual_playback_provisional_verified_cache_and_rollback() {
    use slint::winit_030::winit::{event_loop::EventLoop, platform::windows::EventLoopBuilderExtWindows};
    use std::rc::Rc;
    let dir = std::env::temp_dir();
    let main = dir.join("visual-main.mkv");
    let dub = dir.join("visual-dub.mkv");
    let fx = std::path::PathBuf::from(std::env::var_os("TURKOSTREAM_VS_FX").unwrap()).join("v1080.mkv");
    let ff = crate::services::subtitle_extract::find_ffmpeg_cached().unwrap();
    let encode = |args: &[&str]| {
        assert!(std::process::Command::new(&ff)
            .args(["-nostdin", "-v", "error", "-y"])
            .args(args)
            .status()
            .unwrap()
            .success())
    };
    if !main.exists() {
        encode(&[
            "-stream_loop",
            "1",
            "-i",
            fx.to_str().unwrap(),
            "-f",
            "lavfi",
            "-i",
            "anullsrc=r=48000:cl=stereo",
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-c:v",
            "copy",
            "-c:a",
            "aac",
            "-shortest",
            "-metadata:s:a:0",
            "language=eng",
            main.to_str().unwrap(),
        ]);
    }
    if !dub.exists() {
        encode(&[
            "-ss",
            "3.003",
            "-i",
            main.to_str().unwrap(),
            "-map",
            "0:v",
            "-map",
            "0:a",
            "-vf",
            "scale=-2:480",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            "24",
            "-threads",
            "3",
            "-c:a",
            "aac",
            "-metadata:s:a:0",
            "language=tur",
            dub.to_str().unwrap(),
        ]);
    }
    let dub2 = dir.join("visual-dub2.mkv");
    if !dub2.exists() {
        std::fs::copy(&dub, &dub2).unwrap();
    }
    let mut builder = EventLoop::with_user_event();
    builder.with_any_thread(true);
    slint::BackendSelector::new()
        .with_winit_event_loop_builder(builder)
        .select()
        .unwrap();
    let ui = MainWindow::new().unwrap();
    let ms = Arc::new(MpvState::default());
    ms.init(MpvPlayer::new(None).unwrap()).unwrap();
    let m = ms.get().unwrap();
    for (k, v) in [("vo", "null"), ("ao", "null"), ("hwdec", "no")] {
        m.set::<&str>(k, v).unwrap();
    }
    let main = main.to_str().unwrap().replace('\\', "/");
    let server = crate::services::fusion::live::Server::start(dir.clone());
    let dub = server.url("visual-dub.mkv");
    let dub2 = server.url("visual-dub2.mkv");
    m.command(&["loadfile", &main, "replace", "0", "start=18"]).unwrap();
    let t = Instant::now();
    while m.get_num::<f64>("time-pos", 0.0) < 18.0 {
        m.wait_event(0.05);
        assert!(t.elapsed() < Duration::from_secs(10));
    }
    let orig = m.get::<i64>("aid").unwrap();
    m.set("audio-delay", 0.125_f64).unwrap();
    on_file_loaded(&ui, &ms);
    let main = HttpCtx::from_pairs(&main, [], None);
    let cand = |url: &str| Candidate {
        origin: Origin::LocalFile,
        ctx: HttpCtx::from_pairs(url, [], None),
        title: "Fixture".into(),
        lang: Lang::Unknown,
        audio_only: false,
        seek_ok: Some(false),
        failed: false,
        isolation: Ok(()),
    };
    S.with(|s| s.borrow_mut().rows.push(Row::new(cand(&dub), "")));
    let duration = m.get::<f64>("duration").unwrap();
    let started = Rc::new(std::cell::Cell::new(Instant::now()));
    // Exercise the live-only path: local prefill can finish before the
    // pause/seek injections, which would leave both behaviours untested.
    run_at(&ui, &ms, main.clone(), duration, vec![0], None, Instant::now(), false);
    let result = Rc::new(RefCell::new(Vec::new()));
    let records = result.clone();
    let timer = slint::Timer::default();
    let player = ms.clone();
    let (w, ms) = (ui.as_weak(), ms.clone());
    let mut stage = 0;
    // Stage 0: paused 12 s while the picture is captured (0 → 1 → 2).
    let mut pause = 0;
    // A clean same-speed local lock may play, but must remain provisional
    // during the remote check. The check can finish between timer ticks.
    let mut provisional_ok = true;
    let restored = move |m: &MpvPlayer| m.get::<i64>("aid").ok() == Some(orig)
        && (m.get_num::<f64>("audio-delay", 0.0) - 0.125).abs() < 0.001
        && !TracksService::get_all(m).iter().any(|t| t.external);
    let clock = started.clone();
    let restart = move |ui: &MainWindow, ms: &Arc<MpvState>, rows: Vec<usize>, at: Option<&str>| {
        if let Some(at) = at {
            ms.get().unwrap().command(&["seek", at, "absolute+exact"]).unwrap();
        }
        clock.set(Instant::now());
        run_at(ui, ms, main.clone(), duration, rows, None, Instant::now(), false);
    };
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(100), move || {
        let ui = w.upgrade().unwrap();
        let m = ms.get().unwrap();
        if t.elapsed() > Duration::from_secs(300) {
            let _ = slint::quit_event_loop();
            return;
        }
        let elapsed = started.get().elapsed();
        let (v, note, running) = S.with(|s| {
            let s = s.borrow();
            (s.rows[0].verdict.clone(), s.rows[0].note.clone(), s.task.is_some())
        });
        let active = ui.global::<Shell>().get_fu_active() && m.get::<i64>("aid").ok() != Some(orig);
        if stage == 0 {
            if pause == 0 && elapsed > Duration::from_secs(4) && m.get_property_string("vf").unwrap_or_default().contains("ksfp") {
                m.set("pause", true).unwrap();
                pause = 1;
            } else if pause == 1 && elapsed > Duration::from_secs(16) {
                m.set("pause", false).unwrap();
                pause = 2;
            }
        }
        if stage == 1 && active && running && !v.as_ref().is_some_and(|v| v.verified()) {
            provisional_ok &= matches!(v, Some(Verdict::Visual { offset, .. }) if (offset + 3.003).abs() < 0.06)
                && S.with_borrow(|s| s.rows[0].pending)
                && (m.get_num::<f64>("audio-delay", 0.0) - 3.128).abs() < 0.06;
        }
        if stage == 7 && pause == 2 && elapsed > Duration::from_secs(3) && m.get_property_string("vf").unwrap_or_default().contains("ksfp") {
            // Less than the evidence floor remains after the jump. A
            // valid restart must not splice in the pre-seek fingerprints.
            m.command(&["seek", "156", "absolute+exact"]).unwrap();
            pause = 3;
        }
        if ui.global::<Shell>().get_fu_state() == PREPARING || running {
            if stage == 3 && ui.global::<Shell>().get_fu_active() {
                let aid = m.get::<i64>("aid").unwrap();
                m.command(&["audio-remove", &aid.to_string()]).unwrap();
                stage = 4;
            }
            return;
        }
        if stage == 4 {
            let rolled_back = !ui.global::<Shell>().get_fu_active()
                && ui.global::<Shell>().get_fu_status().as_str() == "Özgün sese dönüldü"
                && restored(m);
            println!("stage 4: rolled back {rolled_back} · {}", ui.global::<Shell>().get_fu_status());
            records.borrow_mut().push(rolled_back);
            restart(&ui, &ms, vec![0], None);
            cancel(&ui);
            stage = 5;
            return;
        }
        if stage == 5 {
            records.borrow_mut().push(S.with(|s| s.borrow().task.is_none())
                && !ui.global::<Shell>().get_fu_active() && !m.get_property_string("vf").unwrap_or_default().contains("ksfp"));
            // A refused switch (row 0, cached) lets the search go on to row 1.
            S.with(|s| {
                let mut s = s.borrow_mut();
                s.rows[0].cand.isolation = Err(crate::services::fusion::Refusal::Scheme);
                let mut next = cand(&dub2);
                next.seek_ok = Some(true);
                s.rows.push(Row::new(next, ""));
            });
            stage = 6;
            restart(&ui, &ms, vec![0, 1], Some("30"));
            return;
        }
        let delay = m.get_num::<f64>("audio-delay", 0.0);
        let clean = !m.get_property_string("vf").unwrap_or_default().contains("ksfp");
        if stage == 6 {
            let row = S.with(|s| s.borrow().applied.as_ref().map(|a| a.row));
            let (v1, n0) = S.with(|s| (s.borrow().rows[1].verdict.clone(), s.borrow().rows[0].verdict.clone()));
            println!("stage 6: applied row {row:?} {v1:?} (row 0 {n0:?}) active {active} delay {delay} {} ms", elapsed.as_millis());
            records.borrow_mut().push(row == Some(1) && active && clean && (delay - 3.128).abs() < 0.06);
            original(&ui, &ms);
            records.borrow_mut().push(restored(m));
            // Stage 7 must exercise a new capture. Stage 6 now stores a
            // verified result, which would otherwise bypass the seek.
            *CACHE.lock().unwrap() = None;
            S.with_borrow_mut(|s| s.rows[1].verdict = None);
            stage = 7;
            pause = 2;
            restart(&ui, &ms, vec![1], Some("30"));
            return;
        }
        if stage == 7 {
            let applied = S.with(|s| s.borrow().applied.is_some());
            let v1 = S.with(|s| s.borrow().rows[1].verdict.clone());
            println!("stage 7: seek sent {} · applied {applied} active {active} {v1:?} · {}", pause == 3, ui.global::<Shell>().get_fu_status());
            records.borrow_mut().push(pause == 3 && !applied && !active && clean && restored(m) && !matches!(v1, Some(Verdict::Visual { .. } | Verdict::Verified { .. })));
            let _ = slint::quit_event_loop();
            return;
        }
        let cached = note.contains("önbellekten · ses izi");
        if stage == 0 {
            let requests = server.take();
            let bytes: u64 = requests.iter().filter(|r| r.path == "visual-dub.mkv").map(|r| r.bytes).sum();
            println!("first switch settled: {} ms, candidate {bytes} bytes, paused {}", elapsed.as_millis(), pause == 2);
        }
        original(&ui, &ms);
        println!("stage {stage}: {v:?} active {active} delay {delay} clean {clean} restored {} cached {cached} {} ms {note}", restored(m), elapsed.as_millis());
        let expected = match stage {
            0 => matches!(v, Some(Verdict::Visual { offset, .. }) if (offset + 3.003).abs() < 0.06)
                && pause == 2 && !S.with_borrow(|s| s.rows[0].pending),
            1 => v.is_some_and(|v| v.verified()) && provisional_ok,
            _ => v.is_some_and(|v| v.verified()),
        };
        let selection_ok = active && (delay - 3.128).abs() < 0.06;
        records.borrow_mut().push(expected && selection_ok && clean && restored(m) && cached == (stage == 2));
        stage += 1;
        if !active && stage != 1 {
            let _ = slint::quit_event_loop();
            return;
        }
        S.with(|s| {
            let mut s = s.borrow_mut();
            s.rows[0].cand.seek_ok = Some(true);
            s.rows[0].verdict = None;
        });
        restart(&ui, &ms, vec![0], Some("106"));
    });
    slint::run_event_loop_until_quit().unwrap();
    assert_eq!(*result.borrow(), vec![true; 8]);

    // Simulate a playlist item that inherited headers without a matching
    // StreamSpec. A stale empty context would wrongly authorize other origins.
    let m = player.get().unwrap();
    m.command(&["change-list", "http-header-fields", "append", "X-Fixture: retained"]).unwrap();
    on_file_loaded(&ui, &player);
    assert!(S.with(|s| s.borrow().main.is_none()));
    m.command(&["change-list", "http-header-fields", "clr", ""]).unwrap();
    on_file_loaded(&ui, &player);
    assert!(S.with(|s| s.borrow().main.is_some()));
}

/// First switch and candidate traffic on the remote-check path (no cache),
/// three runs; the files come from the test above (same TEMP).
#[cfg(windows)]
#[test]
#[ignore = "measurement: needs libmpv, ffmpeg and the files of the test above"]
fn visual_first_switch_cost() {
    let _ = tracing_subscriber::fmt().with_ansi(false).with_max_level(tracing::Level::INFO).try_init();
    use slint::winit_030::winit::{event_loop::EventLoop, platform::windows::EventLoopBuilderExtWindows};
    use std::rc::Rc;
    let dir = std::env::temp_dir();
    let main = dir.join("visual-main.mkv");
    assert!(main.exists() && dir.join("visual-dub.mkv").exists());
    let mut builder = EventLoop::with_user_event();
    builder.with_any_thread(true);
    slint::BackendSelector::new().with_winit_event_loop_builder(builder).select().unwrap();
    let ui = MainWindow::new().unwrap();
    let ms = Arc::new(MpvState::default());
    ms.init(MpvPlayer::new(None).unwrap()).unwrap();
    let m = ms.get().unwrap();
    for (k, v) in [("vo", "null"), ("ao", "null"), ("hwdec", "no")] {
        m.set::<&str>(k, v).unwrap();
    }
    let main = main.to_str().unwrap().replace('\\', "/");
    let server = Rc::new(crate::services::fusion::live::Server::start(dir.clone()));
    let dub = server.url("visual-dub.mkv");
    m.command(&["loadfile", &main, "replace", "0", "start=106"]).unwrap();
    let t = Instant::now();
    while m.get_num::<f64>("time-pos", 0.0) < 106.0 {
        m.wait_event(0.05);
        assert!(t.elapsed() < Duration::from_secs(10));
    }
    let orig = m.get::<i64>("aid").unwrap();
    on_file_loaded(&ui, &ms);
    let main = HttpCtx::from_pairs(&main, [], None);
    let cand = Candidate { origin: Origin::LocalFile, ctx: HttpCtx::from_pairs(&dub, [], None), title: "Fixture".into(), lang: Lang::Unknown, audio_only: false, seek_ok: Some(true), failed: false, isolation: Ok(()) };
    S.with(|s| s.borrow_mut().rows.push(Row::new(cand, "")));
    let duration = m.get::<f64>("duration").unwrap();
    let go = {
        let (main, ms) = (main.clone(), ms.clone());
        move |ui: &MainWindow| {
            if let Ok(mut c) = CACHE.lock() { *c = None; }
            S.with(|s| s.borrow_mut().rows[0].verdict = None);
            ms.get().unwrap().command(&["seek", "106", "absolute+exact"]).unwrap();
            run(ui, &ms, main.clone(), duration, vec![0], None);
        }
    };
    let bytes = |server: &crate::services::fusion::live::Server| -> u64 { server.take().iter().filter(|r| r.path == "visual-dub.mkv").map(|r| r.bytes).sum() };
    server.take();
    let mut start = Instant::now();
    let results = Rc::new(std::cell::RefCell::new(Vec::new()));
    let observed = results.clone();
    go(&ui);
    let (mut first, mut sum, mut done) = (None, 0u64, 0);
    let (mut previous, mut advancing) = (None::<(i64, f64)>, None);
    let timer = slint::Timer::default();
    let (w, ms2, srv) = (ui.as_weak(), ms.clone(), server.clone());
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(50), move || {
        let ui = w.upgrade().unwrap();
        let m = ms2.get().unwrap();
        if t.elapsed() > Duration::from_secs(240) { let _ = slint::quit_event_loop(); return; }
        sum += bytes(&srv);
        let now = m.get::<i64>("aid").ok().filter(|&id| id != orig)
            .zip(m.get::<f64>("audio-pts").ok());
        if advancing.is_none() && previous.zip(now).is_some_and(|((a,p),(b,q))| a == b && q > p + 0.005) {
            advancing = Some(start.elapsed().as_millis());
        }
        previous = now;
        if first.is_none() && ui.global::<Shell>().get_fu_active() && m.get::<i64>("aid").ok() != Some(orig) {
            first = Some((start.elapsed().as_millis(), sum));
        }
        if ui.global::<Shell>().get_fu_state() == PREPARING || S.with(|s| s.borrow().task.is_some()) { return; }
        let v = S.with(|s| s.borrow().rows[0].verdict.clone());
        println!("audio_progress_ms={advancing:?} drops={} buffer={:.2}", m.get_num::<u64>("frame-drop-count",0), m.get_num::<f64>("demuxer-cache-duration",0.0));
        observed.borrow_mut().push(first.is_some() && S.with_borrow(|s| {
            s.applied.as_ref().is_some_and(|a| a.on && a.manual == (done == 3)
                && Some(a.offset) == s.rows[0].offset() && Some(a.aid) == m.get::<i64>("aid").ok())
        }));
        (previous, advancing) = (None, None);
        println!("run {done}: first switch {:?} ms / {:?} bytes · settled {} ms / {sum} bytes · {v:?}", first.map(|f| f.0), first.map(|f| f.1), start.elapsed().as_millis());
        original(&ui, &ms2);
        done += 1;
        if done == 4 { let _ = slint::quit_event_loop(); return; }
        (first, sum, start) = (None, 0, Instant::now());
        if done == 3 {
            cancel(&ui);
            apply_when_free(ui.as_weak(), ms2.clone(), 0, CUR_GEN.load(Ordering::SeqCst), 0);
        } else {
            go(&ui);
        }
    });
    slint::run_event_loop_until_quit().unwrap();
    assert_eq!(&*results.borrow(), &[true; 4], "three automatic switches then one manual switch");
}

/// Three distinct HTTP episodes with known offsets. The provider is replaced
/// by a resolved link, so this measures only the media + switch path.
#[cfg(windows)]
#[test]
#[ignore = "needs libmpv, ffmpeg and OP10.1.1 media m1..3 and d1..3 in TEMP"]
fn fusion_episode_switch() {
    let _ = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .try_init();
    use crate::mpv::types::MPV_EVENT_PLAYBACK_RESTART;
    use slint::winit_030::winit::{event_loop::EventLoop, platform::windows::EventLoopBuilderExtWindows};
    let dir = std::env::temp_dir();
    assert!(dir.join("d3.mkv").is_file());
    assert!(crate::bridge::catalog::app_data_dir().starts_with(&dir));
    let server = crate::services::fusion::live::Server::start(dir);
    let mut builder = EventLoop::with_user_event();
    builder.with_any_thread(true);
    slint::BackendSelector::new()
        .with_winit_event_loop_builder(builder)
        .select()
        .unwrap();
    let ui = MainWindow::new().unwrap();
    let ms = Arc::new(MpvState::default());
    ms.init(MpvPlayer::new(None).unwrap()).unwrap();
    let m = ms.get().unwrap();
    for (k, v) in [("vo", "null"), ("ao", "null"), ("hwdec", "no")] {
        m.set::<&str>(k, v).unwrap();
    }
    let mode = std::env::var("KS_EP_CASE").unwrap_or_else(|_| "A".into());
    assert!(matches!(mode.as_str(), "A" | "B" | "C" | "D" | "E" | "U" | "N" | "P"));
    let mut flight = None;
    let mut prepared_bytes = 0;
    let mut ep = 1;
    let mut loaded = false;
    let mut first = None;
    let mut open = None;
    let mut stalls = 0;
    let mut start = Instant::now();
    let timer = slint::Timer::default();
    let w = ui.as_weak();
    let results = std::rc::Rc::new(RefCell::new(Vec::new()));
    let out = results.clone();
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(15), move || {
        let ui = w.upgrade().unwrap();
        let m = ms.get().unwrap();
        if open.is_none() {
            let main = HttpCtx::from_pairs(&server.url(&format!("m{ep}.mkv")), [], None);
            let dub = HttpCtx::from_pairs(&server.url(&format!("d{ep}.mkv")), [], None);
            let cand = Candidate { origin: Origin::OtherProvider, ctx: dub, title: "Fixture".into(), lang: Lang::Unknown, audio_only: false, seek_ok: Some(true), isolation: Ok(()), failed: false };
            if mode == "E" {
                let link = || crate::bridge::catalog::DubLink { provider:"Fixture".into(), title:"Dublaj".into(),
                    ctx:cand.ctx.clone(), label:None, track:false };
                if ep > 1 {
                    if start.elapsed().as_secs() > 40 { let _ = slint::quit_event_loop(); return; }
                    if !dub_next::fixture_tick(&ms, (ep-1) as usize, main.clone(), link()) { return; }
                }
                dub_next::fixture_open(&ms, ep, &main, link());
            } else if flight.is_none() && mode != "A" {
                server.take();
                let link = crate::bridge::catalog::DubLink { provider:"Fixture".into(), title:"Dublaj".into(),
                    ctx:cand.ctx.clone(), label:None, track:false };
                flight = Some(dub_next::Flight::fixture(ep, link, main.clone(), mode.clone()));
            }
            if matches!(mode.as_str(), "C" | "P") && !flight.as_ref().unwrap().complete() { return; }
            prepared_bytes = server.take().iter().map(|r| r.bytes).sum::<u64>();
            loaded = false;
            start = Instant::now();
            m.command(&["loadfile", &main.url]).unwrap();
            open = Some((main, cand));
        }
        if start.elapsed().as_secs() > 64 { let _ = slint::quit_event_loop(); return; }
        if first.is_none() {
            loop {
                let e = m.wait_event(0.0);
                if e.event_id == 0 { return; }
                if e.event_id == crate::mpv::types::MPV_EVENT_FILE_LOADED { loaded = true; }
                if loaded && e.event_id == MPV_EVENT_PLAYBACK_RESTART { break; }
            }
            first = Some(start.elapsed().as_millis());
            on_file_loaded(&ui, &ms);
            if mode == "E" {
                dub_next::first_frame(&ui, &ms);
                return;
            }
            let (main,cand) = open.as_ref().unwrap();
            S.with(|s| s.borrow_mut().rows.push(Row::new(cand.clone(), "")));
            let rows = if matches!(mode.as_str(), "C" | "B" | "U" | "N" | "P") { vec![] } else { vec![0] };
            run_episode(&ui, &ms, main.clone(), m.get::<f64>("duration").unwrap(), rows, None,
                start, mode != "N", flight.take());
        }
        if m.get::<bool>("paused-for-cache").unwrap_or(false) { stalls += 1; }
        if analysing() { return; }
        let (played, verified, offset) = S.with(|s| {
            let s = s.borrow();
            let Some((at, timing)) = s.timing.as_ref() else { return (0, 0, None) };
            let ms = |t: &AtomicU64| match t.load(Ordering::Relaxed) {
                0 => 0,
                value => value + at.duration_since(start).as_millis() as u64,
            };
            (ms(&timing.played), ms(&timing.verified), s.applied.as_ref().filter(|a| a.on).map(|a| a.offset))
        });
        let frame = first.take().unwrap();
        let bytes: u64 = server.take().iter().map(|r| r.bytes).sum();
        let drops = m.get_num::<i64>("frame-drop-count",0) + m.get_num::<i64>("decoder-frame-drop-count",0);
        println!("episode={ep} frame={frame} played={played} verified={verified} offset={offset:?} bytes={bytes} prep_bytes={prepared_bytes} drops={drops} stalled_samples={stalls}");
        let sequential = matches!(mode.as_str(), "U" | "N");
        if sequential { assert!(!m.get::<bool>("seekable").unwrap_or(true)); }
        out.borrow_mut().push(played > frame as u64 && (if sequential { verified == 0 } else { verified >= frame as u64 }) && offset.is_some_and(|v| (v - (ep-1) as f64 * 1.001).abs() < 0.060));
        if mode == "C" || (mode == "E" && ep > 1) {
            if !S.with_borrow(|s| s.rows.last().is_some_and(|r| r.note.contains("önceden doğrulanan"))) {
                let _ = slint::quit_event_loop();
                return;
            }
        }
        if mode == "E" && ep < 3 {
            m.command(&["seek","105","absolute"]).unwrap();
            start = Instant::now();
        } else { original(&ui, &ms); }
        while m.wait_event(0.0).event_id != 0 {}
        open = None;
        stalls = 0;
        ep += 1;
        if ep > 3 { let _ = slint::quit_event_loop(); }
    });
    slint::run_event_loop_until_quit().unwrap();
    assert_eq!(&*results.borrow(), &[true; 3]);
}

fn pal_report(remote: Option<visual::Outcome>) -> VisualReport {
    let mut refs = fv::RefStats::default();
    refs.tempo = Some(25.0 / (24000.0 / 1001.0));
    refs.verify_rate = true;
    VisualReport {
        captured: Instant::now(),
        outcome: visual::Outcome::Lock { offset: 0.080, windows: 3, span: 4.0, s1: 0.05, margin: 0.4 },
        remote,
        why: None,
        p0: 120.0,
        live_s: 9.0,
        live_lost: 0,
        refs,
        net_mb: None,
        match_ms: 0,
        wall_ms: 0,
        held_ms: 0,
    }
}

fn dub_outcome() -> Outcome {
    Outcome {
        pick: Some(sync::AudioInfo { index: 1, lang: Some("tur".into()), channels: 2, codec: "aac".into(), title: String::new() }),
        n_audio: 1,
        lang: Lang::of("tur", "Türkçe Dublaj"),
        audio_only: false,
        verdict: Verdict::Inconclusive,
        note: String::new(),
        auto: true,
        anchors: vec![],
        local: None, identified: true, speed_ready: false,
        tempo: None,
        cache_key: None,
        gates: String::new(),
    }
}

/// Hata 2 (MoviesDrives 4K GoT S01E04): a PAL lock (×1.043, +0.080 s, three
/// windows in 4 s) whose far proof is missing stays manual, but with its
/// rate and offset it is playable by hand through the speed bridge; with the
/// far picture agreeing it is verified and automatic as before.
#[test]
fn pal_lock_without_far_proof_is_manually_applicable_with_rate_and_offset() {
    let rate = 25.0 / (24000.0 / 1001.0);
    for remote in [None, Some(visual::Outcome::Open("görüntü yetersiz"))] {
        let mut o = dub_outcome();
        reconcile(&mut o, &pal_report(remote), true, 3300.0);
        assert!(!o.auto, "never automatic without the far proof");
        assert_eq!(o.verdict, Verdict::Tempo { rate, offset: Some(0.080) });
        assert_eq!(o.tempo, Some(rate));
        assert!(o.cache_key.is_none() && contradiction(&o.verdict));
        let cand = Candidate { origin: Origin::OtherProvider, isolation: Ok(()), ctx: HttpCtx::from_pairs("https://dub.example/a.m3u8", [], None),
            title: "DiziBol".into(), lang: Lang::of("", "Türkçe Dublaj"), audio_only: false, seek_ok: Some(true), failed: false };
        let mut r = Row::new(cand, "");
        r.pick = o.pick.clone();
        (r.tempo, r.verdict) = (o.tempo, Some(o.verdict.clone()));
        assert!(r.can_apply() && r.offset() == Some(0.080));
        assert!(o.verdict.text().contains("elle uygulanabilir"));
    }
    // The audio found the speed first (offset in its own clock): the
    // picture's measured rate and offset make it playable by hand.
    let mut heard = dub_outcome();
    heard.verdict = Verdict::Tempo { rate: 0.959, offset: None };
    reconcile(&mut heard, &pal_report(None), true, 3300.0);
    assert!(!heard.auto && heard.verdict == Verdict::Tempo { rate, offset: Some(0.080) } && heard.tempo == Some(rate));
    // Far picture agreeing on the main clock: verified, automatic, speed set.
    let mut far = dub_outcome();
    reconcile(&mut far, &pal_report(Some(lock(0.100))), true, 3300.0);
    assert!(far.auto && far.verdict.verified() && far.tempo == Some(rate));
    // A far picture elsewhere is no proof: manual, never verified.
    let mut apart = dub_outcome();
    reconcile(&mut apart, &pal_report(Some(lock(2.0))), true, 3300.0);
    assert!(!apart.auto && !apart.verdict.verified());
}

/// A 25 fps dub of a 23.976 fps video (×0.959): the sound and the picture
/// both measured it, so it plays by itself, but only when no same-speed dub
/// does. A random speed, a missing offset, an unidentified track or a
/// contradiction never does.
#[test]
fn a_standard_speed_dub_is_the_automatic_fallback() {
    let rate = 24000.0 / 1001.0 / 25.0;
    let offset = 0.080;
    let row = |rate: f64, heard: Verdict, anchors: Vec<(f64, f64)>, identified: bool, remote: Option<visual::Outcome>| {
        let mut rep = pal_report(remote);
        rep.refs.tempo = Some(rate);
        let mut o = Outcome { verdict: heard, anchors, auto: false, identified, ..dub_outcome() };
        reconcile(&mut o, &rep, true, 3300.0);
        assert!(!o.auto && o.cache_key.is_none(), "never ahead of a same-speed dub, never remembered");
        let cand = Candidate { origin: Origin::OtherProvider, isolation: Ok(()), ctx: HttpCtx::from_pairs("https://dub.example/a.m3u8", [], None),
            title: "Dub".into(), lang: Lang::of("", "Türkçe Dublaj"), audio_only: false, seek_ok: Some(true), failed: false };
        let mut r = Row::new(cand, "");
        (r.pick, r.tempo, r.speed_ready, r.verdict) = (o.pick, o.tempo, o.speed_ready, Some(o.verdict));
        r
    };
    // The sound's anchor for video second `t` on the picture's map.
    let on = |t: f64, rate: f64| (t, (t + offset).mul_add(rate, -t));
    let heard = |rate| Verdict::Tempo { rate, offset: None };
    let good = || row(rate, heard(23.976 / 25.0), vec![on(300.0, rate), on(1500.0, rate), on(2900.0, rate)], true, None);
    let ready = good();
    assert_eq!(ready.verdict, Some(Verdict::Tempo { rate, offset: Some(offset) }));
    assert_eq!(row_badge(ready.verdict.as_ref(), ready.speed_fallback(), false, false, ""), ("Hız uyarlandı (×0.959)".into(), 1));
    assert_eq!(speed_fallback(&[good()], false, &[]), Some(0));
    assert_eq!(speed_fallback(&[good()], true, &[]), None, "a same-speed dub plays");
    assert_eq!(speed_fallback(&[good(), good()], false, &[0]), Some(1), "the next one after a failed switch");
    // One agreeing anchor without a speed of its own is the sound's measure too.
    assert!(row(rate, Verdict::Inconclusive, vec![on(300.0, rate)], true, None).speed_fallback());
    // One stray among agreeing anchors is no contradiction.
    assert!(row(rate, heard(rate), vec![on(300.0, rate), on(1500.0, rate), (2000.0, 9.0)], true, None).speed_fallback());
    let anchors = |rate| vec![on(300.0, rate), on(1500.0, rate), on(2900.0, rate)];
    for (why, r) in [
        ("random speed", row(0.82, heard(0.82), anchors(0.82), true, None)),
        ("film 24 against 23.976", row(24.0 / 23.976, heard(24.0 / 23.976), anchors(24.0 / 23.976), true, None)),
        ("unidentified track", row(rate, heard(rate), anchors(rate), false, None)),
        ("the sound heard another speed", row(rate, heard(1.0 / rate), anchors(rate), true, None)),
        ("the sound sits elsewhere", row(rate, heard(rate), vec![(300.0, 5.0), (1500.0, 9.0), on(2900.0, rate)], true, None)),
        ("the far picture is elsewhere", row(rate, heard(rate), anchors(rate), true, Some(lock(2.0)))),
        ("picture alone", row(rate, Verdict::Inconclusive, vec![], true, None)),
    ] {
        assert_eq!(speed_fallback(&[r], false, &[]), None, "{why}");
    }
    let mut unknown = good();
    unknown.verdict = Some(heard(rate));
    assert_eq!(speed_fallback(&[unknown], false, &[]), None, "no offset");
}

/// The main video's far scene is decoded once for all candidates; a failed
/// read is not kept, and a waiter leaves at its own deadline.
#[test]
fn the_far_main_scene_is_read_once() {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    let _in = rt.enter();
    let far = FarMain::default();
    let end = Instant::now() + Duration::from_secs(5);
    let reads = std::cell::Cell::new(0);
    let read = |ok: bool| { reads.set(reads.get() + 1); ok.then(Vec::new) };
    assert!(far.get(100.0, end, || read(false)).is_none());
    let first = far.get(100.0, end, || read(true)).unwrap();
    let again = far.get(100.0, end, || read(true)).unwrap();
    assert!(Arc::ptr_eq(&first, &again));
    assert_eq!(reads.get(), 2, "the failure was read again, the scene was not");
    assert!(far.get(200.0, end, || read(true)).is_some());
    assert_eq!(reads.get(), 3, "another place is another scene");
}

/// Hata 3 (Spider-Man 4K, DiziBol −0.626 s, 4 windows in 6 s): a clean
/// same-speed local lock plays before the far check; any gate missing waits.
#[test]
fn clean_local_lock_switches_before_the_remote_check() {
    let rep = VisualReport {
        captured: Instant::now(),
        outcome: lock(-0.626),
        remote: None,
        why: None,
        p0: 40.0,
        live_s: 9.0,
        live_lost: 0,
        refs: Default::default(),
        net_mb: None,
        match_ms: 0,
        wall_ms: 0,
        held_ms: 0,
    };
    let base = dub_outcome();
    let e = provisional(&base, &rep, true, 8100.0, "bekliyor").expect("plays at once");
    assert!(e.auto && e.verdict == Verdict::Visual { offset: -0.626, windows: 4, span: 6.0 });
    assert!(e.local.is_some(), "position checked at the switch");
    assert!(!contradiction(&e.verdict));
    // Every gate is required.
    assert!(provisional(&base, &rep, false, 8100.0, "").is_none(), "timeline gate");
    let mut manual = base.clone();
    manual.auto = false;
    assert!(provisional(&manual, &rep, true, 8100.0, "").is_none(), "language gate");
    for f in [
        |r: &mut VisualReport| r.refs.overflow = true,
        |r: &mut VisualReport| r.refs.verify_rate = true,
        |r: &mut VisualReport| r.refs.tempo = Some(25.0 / 24.0),
        |r: &mut VisualReport| r.outcome = visual::Outcome::Open("yetersiz kanıt"),
    ] {
        let mut r = rep.clone();
        f(&mut r);
        assert!(provisional(&base, &r, true, 8100.0, "").is_none());
    }
    // The far picture arriving later: agreeing keeps it (verified), a lock
    // elsewhere is a real contradiction (rolled back).
    let mut r = rep.clone();
    r.remote = Some(lock(-0.630));
    let mut late = base.clone();
    reconcile(&mut late, &r, true, 8100.0);
    assert!(late.auto && late.verdict.verified());
    r.remote = Some(lock(3.0));
    let mut late = base.clone();
    reconcile(&mut late, &r, true, 8100.0);
    assert!(!late.auto && contradiction(&late.verdict));
    // Unconfirmed (open) far window: the provisional switch stands.
    r.remote = Some(visual::Outcome::Open("görüntü yetersiz"));
    let mut late = base.clone();
    reconcile(&mut late, &r, true, 8100.0);
    assert!(late.auto && !contradiction(&late.verdict));
}
