//! One short-lived, next-episode-only handoff. No mpv state is changed
//! before a real playback session has validated the two resources again.
use super::*;
use crate::bridge::catalog::DubLink;
use crate::services::stream_caps::fusion_version;

type Version = (u64, u64);

struct Picture {
    main: HttpCtx,
    version: Version,
    duration: f64,
    video: u32,
    report: VisualReport,
}

pub(crate) struct Prepared {
    link: DubLink,
    until: Instant,
    probe: Option<(HttpCtx, Version, sync::ProbeInfo)>,
    picture: Option<Picture>,
    rendition: bool,
}

pub(crate) fn lifetime(url: &str) -> Duration {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut ttl = 240;
    if let Ok(u) = reqwest::Url::parse(url) {
        for (k, v) in u.query_pairs() {
            if matches!(k.to_ascii_lowercase().as_str(), "expires" | "expire" | "exp" | "e") {
                if let Ok(mut stamp) = v.parse::<u64>() {
                    if stamp >= 1_000_000_000_000 {
                        stamp /= 1000;
                    }
                    if stamp >= 1_000_000_000 {
                        ttl = ttl.min(stamp.saturating_sub(now).saturating_sub(20));
                    }
                }
            }
        }
    }
    Duration::from_secs(ttl)
}

impl Prepared {
    pub(crate) fn new(link: DubLink) -> Self {
        Self {
            until: Instant::now() + lifetime(&link.ctx.url),
            link,
            probe: None,
            picture: None,
            rendition: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn probe_only(&mut self) {
        assert!(self.probe.is_some());
        self.picture = None;
    }

    #[cfg(test)]
    pub(crate) fn expire(&mut self) {
        self.until = Instant::now();
    }

    pub(crate) fn valid(&self) -> bool {
        Instant::now() < self.until
    }
    pub(crate) fn expires(&self) -> Instant {
        self.until
    }

    /// Only the previous episode's offset is borrowed, as a search centre.
    /// No background audio or video scans when the main selection isn't known.
    pub(crate) async fn warm(&mut self, main: HttpCtx, hint: f64, end: Instant) {
        if !self.valid() || !self.link.ctx.is_http() || !main.is_http() {
            return;
        }
        let (mut ctx, ok) = checked(&main, self.link.ctx.clone());
        if ok.is_err() || ctx.url == main.url {
            return;
        }
        let start = Instant::now();
        let reads = sync::Reads::default();
        // A closed media playlist needs no second HLS master inspection.
        let mut stamp = reads.version(&ctx, end).await;
        if stamp.is_none() {
            let Some(child) = reads.light_src(&ctx, end).await else { return };
            stamp = reads.version(&child, end).await;
            if stamp.is_none() {
                return;
            }
            self.until = self.until.min(Instant::now() + lifetime(&child.url));
            // Preserve the provider's raw headers. The foreground session
            // re-derives its own effective credentials in checked().
            self.link.ctx.url = child.url.clone();
            self.rendition = true;
            self.link.label = Some("Türkçe Dublaj".into());
            self.link.track = true;
            ctx = child;
        }
        let Some(version) = stamp else { return };
        let connected = start.elapsed().as_millis() as u64;
        let source = Source { ctx: ctx.clone(), stream: None };
        let can_prepare = !self.rendition && !sync::stalled(&main)
            && !sync::stalled(&ctx) && !sync::hls_master_candidate(&main);
        // Save the probe immediately, even if handoff interrupts main validation.
        let main_version = async {
            if can_prepare { fusion_version(&main).await } else { None }
        };
        tokio::pin!(main_version);
        let mut validated = None;
        let probe = reads.probe(&source, end);
        tokio::pin!(probe);
        let info = tokio::select! {
            result = &mut probe => result,
            mv = &mut main_version => {
                validated = Some(mv);
                probe.await
            }
        };
        let Ok(info) = info else { return };
        let mut tur = info.audio.iter().filter(|a| a.lang.as_deref().is_some_and(fu::turkish_tag));
        let chosen = tur.next().filter(|_| tur.next().is_none()).or_else(|| {
            let [track] = info.audio.as_slice() else { return None };
            let lang = Lang::of(track.lang.as_deref().unwrap_or(""), "");
            (!matches!(lang, Lang::Tagged(_)) && self.link.lang().identifies_untagged(&track.title, true)).then_some(track)
        });
        let muxed = chosen.is_some_and(|a| info.muxed.contains(&a.index));
        let duration = info.duration;
        tracing::info!(
            connect_ms = connected,
            probe_ms = reads.cost().probe_ms,
            tr = chosen.is_some(),
            muxed,
            bytes = reads.cost().bytes,
            "fusion: episode probe"
        );
        if info.sample.is_none() {
            return;
        }
        // A completed, single-program VOD playlist is rehashed on use.
        // Do not guess the mux relationship of a master or a live window.
        let vod = version.0 == 0 && info.programs.len() <= 1 && reads.cost().bytes <= 4 * 1024 * 1024;
        let estimate = if vod {
            28.0 * 1024.0 * 1024.0
        } else {
            version.0 as f64 * 52.0 / duration
        };
        self.probe = Some((ctx.clone(), version, info));
        if !muxed
            || duration < 120.0
            || (version.0 == 0 && !vod)
            || !self.valid()
            || sync::stalled(&main)
            || sync::stalled(&ctx)
            || sync::hls_master_candidate(&main)
        {
            return;
        }
        let mv = match validated { Some(v) => v, None => main_version.await };
        let Some(mv) = mv.filter(|v| v.0 > 0) else {
            return;
        };
        // At most two small pairs. Do not pre-read a heavy 4K source.
        if !prefill_budget(true, true, false, Some(mv.0 as f64), duration)
            || mv.0 as f64 * 32.0 / duration + estimate > 56.0 * 1024.0 * 1024.0
        {
            return;
        }
        let on = Arc::new(AtomicBool::new(true));
        let _stop = StopReference(on.clone());
        let end = end.min(self.until);
        let main = main.clone();
        self.picture = tokio::task::spawn_blocking(move || {
            let alive = || on.load(Ordering::SeqCst) && Instant::now() < end;
            let read = |src: &HttpCtx, a: f64, b: f64| {
                let cap = Mutex::new(Capture::default());
                let stats = fv::read_reference(src, &[(a, b)], &[], &cap, &alive, end, |_| {}).ok()?;
                let c = cap.into_inner().ok()?;
                let (first, last) = c.span()?;
                if stats.overflow || first < a - 0.01 || first > a + 0.12 || last > b + 0.1 || last - first < VIS_FIRST {
                    return None;
                }
                let frames = c.frames();
                let period = visual::period(&frames.iter().map(|f| f.pts).collect::<Vec<_>>()).ok()?;
                (c.lost(period) == 0).then_some((frames, stats))
            };
            let t = Instant::now();
            let at = 8.0_f64.max(7.0 - hint);
            let (a, first) = read(&main, at, at + 16.0)?;
            let video = first.video?;
            let d = first.duration?;
            if !d.is_finite() || d < 120.0 || (d + hint - duration).abs() > 10.0 {
                return None;
            }
            let far = 0.88 * d - 16.0;
            if far - (at + 16.0) < REMOTE.max(0.4 * d) {
                return None;
            }
            let (b, refs) = read(&ctx, at + hint - HINT_SPAN, at + hint + 16.0 + HINT_SPAN)?;
            let tc = Instant::now();
            let outcome = visual::analyse(&a, &b, &visual::Params::default()).0;
            let mut match_ms = tc.elapsed().as_millis() as u64;
            let visual::Outcome::Lock { offset, windows, .. } = outcome else {
                return None;
            };
            if windows < 2 || far + offset < 4.0 {
                return None;
            }
            let (a, m) = read(&main, far, far + 16.0)?;
            let (b, c) = read(&ctx, far + offset - 4.0, far + offset + 20.0)?;
            if m.video != Some(video) || refs.video.is_none() || c.video != refs.video {
                return None;
            }
            let tc = Instant::now();
            let remote = visual::analyse(&a, &b, &visual::Params::default()).0;
            match_ms += tc.elapsed().as_millis() as u64;
            if !matches!(remote, visual::Outcome::Lock { offset: v, .. } if (v-offset).abs() <= VIS_AGREE) {
                return None;
            }
            let wall_ms = t.elapsed().as_millis() as u64;
            tracing::info!(
                wall_ms,
                match_ms,
                ref_ms = first.ms + refs.ms + m.ms + c.ms,
                "fusion: episode pictures"
            );
            Some(Picture {
                main,
                version: mv,
                duration: d,
                video,
                report: VisualReport {
                    outcome,
                    remote: Some(remote),
                    captured: Instant::now(),
                    why: None,
                    p0: at,
                    live_s: 16.0,
                    live_lost: 0,
                    refs,
                    net_mb: None,
                    match_ms,
                    wall_ms,
                    held_ms: 0,
                },
            })
        })
        .await
        .ok()
        .flatten();
    }
}

pub(super) struct Reuse {
    pub report: Option<VisualReport>,
    pub probed: bool,
}

pub(super) async fn try_ready(job: &Job, ready: Prepared, alternatives: &tokio::sync::Notify) -> bool {
    if !ready.valid() {
        return false;
    }
    Stages::mark(&job.stages.found, job.t0);
    let wait = Instant::now();
    // A thin playback buffer blocks remote reads, not local observations.
    // Start the existing capture now, without starting a network prefill.
    if !job.seekable && !map_held(&job.main.ctx, &ready.link.ctx, job.duration)
        && ready.picture.is_none()
        && job.video.is_some()
        && !ready.link.track
        && ready.probe.as_ref().is_none_or(|(_, _, p)| p.video)
        && (job.prefix || buffering(&job.mpv_state, job.gen))
    {
        let (ms, gen, slot) = (job.mpv_state.clone(), job.gen, job.live_capture.clone());
        let prefix = job.prefix.then(|| job.main.ctx.clone());
        let end = job.end;
        ui_do(&job.w, gen, move |_| {
            if let Ok(mut g) = slot.lock() {
                if g.is_none() {
                    *g = fv::start(&ms, gen).ok();
                }
                if let (Some(s), Some(main)) = (g.as_ref(), prefix) {
                    prefix::start(s, &ms, main, gen, end);
                }
            }
        });
    }
    if !job.reads.flowing(job.end).await || !ready.valid() {
        return false;
    }
    let start = Instant::now();
    let buffer_ms = wait.elapsed().as_millis() as u64;
    let lang = ready.link.lang();
    let (ctx, isolation) = checked(&job.main.ctx, ready.link.ctx);
    if isolation.is_err() || ctx.url == job.main.ctx.url {
        return false;
    }
    let mut report = None;
    let mut reused = false;
    if let Some((old, version, info)) = ready.probe.filter(|(old, _, _)| old == &ctx) {
        let proof = ready.picture.filter(|p| {
            p.main == job.main.ctx
                && job.video == Some(p.video)
                && (p.duration - job.duration).abs() < 0.1
                && job.mpv_state.get().is_ok_and(|m| fv::chain(m).is_ok())
        });
        let end = (Instant::now() + Duration::from_millis(1500)).min(job.end).min(ready.until);
        // A slow main must not discard an independently validated dub probe.
        // Only the picture proof depends on the main version. Stop waiting
        // for it as soon as the dub version invalidates the cached probe.
        let needs_main = proof.is_some();
        let main_stamp = async {
            if !needs_main { return None; }
            tokio::time::timeout_at(end.into(), fusion_version(&job.main.ctx)).await.ok().flatten()
        };
        let dub_stamp = tokio::time::timeout_at(end.into(), job.reads.version(&old, end));
        tokio::pin!(main_stamp, dub_stamp);
        let mut checked_main = None;
        let v = tokio::select! {
            v = &mut dub_stamp => v,
            m = &mut main_stamp => { checked_main = Some(m); dub_stamp.await }
        };
        if v.ok().flatten() == Some(version) {
            let m = match checked_main { Some(m) => m, None => main_stamp.await };
            job.reads.seed_probe(&ctx, info);
            reused = true;
            report = proof.filter(|p| Some(p.version) == m).map(|p| p.report);
        }
    }
    if (ready.rendition && !reused) || Instant::now() >= ready.until {
        return false;
    }
    tracing::info!(
        buffer_ms,
        probe_hit = reused,
        sync_hit = report.is_some(),
        validate_ms = start.elapsed().as_millis() as u64,
        "fusion: episode reuse"
    );
    let cand = Candidate {
        origin: Origin::OtherProvider,
        isolation,
        lang,
        title: ready.link.title,
        ctx,
        audio_only: ready.link.track,
        seek_ok: None,
        failed: false,
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    let c = cand.clone();
    ui_do(&job.w, job.gen, move |ui| {
        let row = S.with_borrow_mut(|s| {
            s.rows.push(Row::new(c, "Dublaj bulundu"));
            s.rows.len() - 1
        });
        refresh_rows(ui);
        let _ = tx.send(row);
    });
    let Ok(row) = rx.await else { return false };
    // A validated picture or cached map keeps exclusive priority. A link
    // or probe alone may still need the entire analysis window.
    let partial = report.is_none() && !map_held(&job.main.ctx, &cand.ctx, job.duration);
    let attempt = check(
        job,
        row,
        cand,
        &ready.link.provider,
        "Ses eşleştiriliyor".into(),
        Some(Reuse { report, probed: reused }),
    );
    tokio::pin!(attempt);
    if partial {
        tokio::select! {
            biased;
            done = &mut attempt => return done,
            _ = tokio::time::sleep(Duration::from_millis(350)) => {
                if VERIFYING.load(Ordering::SeqCst) != job.gen { alternatives.notify_one(); }
            }
        }
    }
    attempt.await
}

#[test]
fn episode_expired_links_are_never_claimed() {
    assert!(lifetime("https://example.invalid/a?exp=1600000000").is_zero());
    assert!(lifetime("https://example.invalid/a?expires=1600000000000").is_zero());
    assert_eq!(lifetime("https://example.invalid/a"), Duration::from_secs(240));
}
