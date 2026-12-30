//! A sequential source permits one small read from zero, never a seek.
//! Match its timestamps and frames to actual playback before extending a capture.
use super::*;
use crate::services::smartskip::{dumps, stream};
use visual::Frame;

const PIECE_OVERLAP_S: f64 = 1.5;

fn alignment(live: &[Frame], prefix: &[Frame]) -> Option<f64> {
    let period = visual::period(&live.iter().map(|f| f.pts).collect::<Vec<_>>()).ok()?;
    if live.last()?.pts - live.first()?.pts < 1.0 || live.len() > prefix.len() {
        return None;
    }
    // Same video, decoder output and scaler. Titles, fades or repeated
    // frames cannot be used to guess the prefix's timestamp offset.
    let mut offsets = prefix.windows(live.len()).filter_map(|segment| {
        let delta = live[0].pts - segment[0].pts;
        live.iter()
            .zip(segment)
            .all(|(a, b)| a.f == b.f && (a.pts - b.pts - delta).abs() < 0.003_f64.min(period * 0.2))
            .then_some(delta)
    });
    let delta = offsets.next()?;
    offsets.next().is_none().then_some(delta)
}

/// How the prefix's frames compare with the ones actually played.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Same {
    /// The same pictures at the same times, and at no neighbouring time.
    Yes,
    /// Other pictures at the same times: not what is playing.
    No,
    /// Too few common frames, or a still picture that fits any time.
    Unsure,
}

/// The prefix is the playing URL itself (same video stream and duration), so
/// no offset is searched: only that both decodes put the same picture at the
/// same PTS. A few differing bits are allowed (hardware vs. software decode).
/// A still scene proves nothing until something moves in it.
fn same_playback(live: &[Frame], prefix: &[Frame], period: f64) -> (Same, usize, f64) {
    let near = 0.003_f64.min(period * 0.2);
    let pairs: Vec<(usize, usize)> = live
        .iter()
        .enumerate()
        .filter_map(|(i, f)| {
            let j = prefix.partition_point(|e| e.pts < f.pts - near);
            prefix.get(j).is_some_and(|e| (e.pts - f.pts).abs() <= near).then_some((i, j))
        })
        .collect();
    let (Some(first), Some(last)) = (pairs.first(), pairs.last()) else { return (Same::Unsure, 0, 0.) };
    let n = pairs.len();
    if n < 25 || live[last.0].pts - live[first.0].pts < 1.0 {
        return (Same::Unsure, n, 0.);
    }
    let cost = |shift: isize| {
        let (sum, k) = pairs
            .iter()
            .filter_map(|&(i, j)| Some(visual::ham(&live[i].f, &prefix.get(j.checked_add_signed(shift)?)?.f)))
            .fold((0u64, 0u64), |(s, k), h| (s + u64::from(h), k + 1));
        sum as f64 / k.max(1) as f64
    };
    let at = cost(0);
    let same = if at > 40. {
        Same::No
    } else if at <= 4. && cost(1).min(cost(-1)) > at + 0.5 {
        Same::Yes
    } else {
        Same::Unsure
    };
    (same, n, at)
}

/// mpv's recorder writes Matroska B-frames with their PTS as DTS; FFmpeg
/// refuses the result whatever the output format, so such a dump never
/// yields a reference.
fn dump_decodes(format: &str) -> bool {
    !format.split(',').any(|f| matches!(f.trim(), "mkv" | "matroska" | "webm"))
}

/// Select a cached range around `p0` to dump from mpv's RAM demuxer cache.
/// Independent of bitrate/byte budget and seekability; prefers forward buffer,
/// falls back to backward buffer while still overlapping >= 1.5 s past `p0`.
fn dump_range(p0: f64, ranges: &[(f64, f64)]) -> Option<(f64, f64)> {
    if !p0.is_finite() || p0 < 0.0 {
        return None;
    }
    for &(s, e) in ranges {
        if !s.is_finite() || !e.is_finite() || s < 0.0 || e <= s || p0 < s || p0 > e {
            continue;
        }
        let f_start = s.max((p0 - 1.0).max(0.0));
        let f_end = e.min(p0 + 17.0);
        if f_end - f_start >= VIS_FIRST + 1.0 && f_end >= p0 + 1.5 {
            return Some((f_start, f_end));
        }
        let b_start = s.max((p0 + 2.0 - 17.0).max(0.0));
        let b_end = e.min(p0 + 2.0);
        if b_end - b_start >= VIS_FIRST + 1.0 && b_end >= p0 + 1.5 {
            return Some((b_start, b_end));
        }
    }
    None
}

/// Split `[start, end]` into overlapping pieces ordered from the anchor piece
/// containing `p0` outward so piece 0 always overlaps live playback.
fn dump_plan(start: f64, end: f64, p0: f64, step: f64) -> Vec<(f64, f64)> {
    let mut out: Vec<(f64, f64)> = stream::pieces(start, end, step.max(2.0))
        .into_iter()
        .enumerate()
        .map(|(i, (a, b))| {
            let a = if i > 0 { (a - PIECE_OVERLAP_S).max(start) } else { a };
            (a, b)
        })
        .collect();
    if end - p0 < VIS_FIRST {
        out.reverse();
    }
    if let Some(first) = out.first_mut() {
        first.0 = first.0.min((p0 - 1.0).max(start));
        first.1 = first.1.max((p0 + 2.0).min(end));
    }
    out
}

/// Contiguous >= 1.0 s slice (at least 25 frames, <= `max_len`) from `frames`.
fn anchor_slice(frames: &[Frame], from_pts: Option<f64>, max_len: usize) -> Option<&[Frame]> {
    let start = match from_pts {
        Some(lo) => frames.iter().position(|f| f.pts >= lo)?,
        None => 0,
    };
    let tail = &frames[start..];
    if tail.len() < 25 || max_len < 25 {
        return None;
    }
    let t0 = tail[0].pts;
    let limit = tail.len().min(max_len);
    let end = (25..=limit)
        .find(|&n| tail[n - 1].pts - t0 >= 1.2)
        .or_else(|| (25..=limit).find(|&n| tail[n - 1].pts - t0 >= 1.0))?;
    Some(&tail[..end])
}

/// Find `delta` to add to `next_raw` so it aligns with already-shifted `prev_shifted`.
fn align_adjacent(prev_shifted: &[Frame], next_raw: &[Frame]) -> Option<f64> {
    if let Some(head) = anchor_slice(next_raw, None, prev_shifted.len()) {
        if let Some(d) = alignment(head, prev_shifted) {
            return Some(-d);
        }
    }
    if let Some(head) = anchor_slice(prev_shifted, None, next_raw.len()) {
        if let Some(d) = alignment(head, next_raw) {
            return Some(d);
        }
    }
    None
}

/// Frames of `incoming` with no frame of `existing` (sorted by PTS) within
/// half a period. A dump is stored in milliseconds: its copy of a frame the
/// capture already holds lands a fraction of a millisecond off and would
/// otherwise enter the capture twice.
fn unseen(existing: &[Frame], incoming: &[Frame], period: f64) -> Vec<Frame> {
    let half = period * 0.5;
    incoming
        .iter()
        .filter(|f| {
            let i = existing.partition_point(|e| e.pts < f.pts);
            let near = |j: usize| existing.get(j).is_some_and(|e| (e.pts - f.pts).abs() < half);
            !(near(i) || (i > 0 && near(i - 1)))
        })
        .copied()
        .collect()
}

/// Align the anchor piece to `live_slice` and chain remaining pieces via exact
/// overlap matching. Stops chaining on mismatch; rejects if span < `min_span`.
fn align_dump_pieces(
    live_slice: &[Frame],
    pieces: &[Vec<Frame>],
    min_span: f64,
) -> Option<(Vec<Frame>, f64, usize)> {
    let first = pieces.first()?;
    let delta0 = alignment(live_slice, first)?;
    let period = visual::period(&first.iter().map(|f| f.pts).collect::<Vec<_>>()).ok()?;
    let mut prev: Vec<Frame> = first
        .iter()
        .map(|f| Frame { pts: f.pts + delta0, ..*f })
        .collect();
    let mut cap = Capture::default();
    cap.add(prev.iter().copied());
    let mut aligned = 1usize;
    for piece in &pieces[1..] {
        let Some(delta) = align_adjacent(&prev, piece) else {
            break;
        };
        let shifted: Vec<Frame> = piece
            .iter()
            .map(|f| Frame { pts: f.pts + delta, ..*f })
            .collect();
        cap.add(unseen(&cap.frames(), &shifted, period));
        prev = shifted;
        aligned += 1;
    }
    let (lo, hi) = cap.span()?;
    (hi - lo >= min_span).then(|| (cap.frames(), delta0, aligned))
}

// Keep the existing cap on tight links. Spend at most half the buffered
// headroom above 30 s, and never more than the episode preparation budget.
// For `p0 <= 6.0`, reads from `0.0` (works on sequential sources too).
// For `p0 > 6.0`, requires a seekable source and reads from near `p0`.
fn prefix_range(
    p0: f64,
    seekable: bool,
    rate: f64,
    buffered: f64,
    speed: f64,
    idle: bool,
) -> Option<(f64, f64)> {
    if !p0.is_finite() || p0 < 0. || (p0 > 6.0 && !seekable) {
        return None;
    }
    if !rate.is_finite() || rate <= 0. || !buffered.is_finite() || buffered < 14. {
        return None;
    }
    let read_start = if p0 > 6.0 { (p0 - 1.0).max(0.0) } else { 0.0 };
    let spare = idle || speed >= 1.5 * rate;
    let extra = if spare {
        (buffered - 30.).max(0.) * rate * 0.5
    } else {
        0.
    };
    let bytes = (PREFILL_BYTES + extra).min(56. * 1024. * 1024.);
    // A connection measured well above the stream's own rate reads the same
    // seconds of a high-bitrate file in the same time.
    let end = if speed >= 3. * rate && buffered >= 20. {
        p0 + PREFILL_S
    } else {
        (p0 + PREFILL_S).min(read_start + bytes / rate)
    };
    (end - p0 >= VIS_FIRST + 1.).then_some((read_start, end))
}

/// End of the second read, from [`PREFILL_S`] on.
fn far_end(p0: f64, rate: f64, buffered: f64, speed: f64, idle: bool) -> Option<f64> {
    if !rate.is_finite() || rate <= 0. || buffered < 60. || !(idle || speed >= 5. * rate) { return None; }
    Some((p0 + PREFILL_FAR_S).min(p0 + PREFILL_S + PREFILL_FAR_BYTES / rate))
}

#[cfg(test)]
fn prefix_end(p0: f64, rate: f64, buffered: f64, speed: f64, idle: bool) -> Option<f64> {
    prefix_range(p0, true, rate, buffered, speed, idle).map(|(_, end)| end)
}

/// Dump `[start, end]` from mpv's demuxer cache in small pieces (~8 MiB each),
/// decode each local piece with `fv::read_reference`, and align via `alignment`.
async fn try_dump_cache(
    live: &Arc<fv::Shared>,
    ms: &Arc<MpvState>,
    p0: f64,
    start: f64,
    end: f64,
    byte_rate: f64,
    gen: u64,
    deadline: Instant,
    started: Instant,
) -> Result<(), &'static str> {
    let plan = dump_plan(start, end, p0, stream::piece_secs(byte_rate));
    if plan.is_empty() {
        return Err("empty plan");
    }
    let (live_bg, ms_bg, plan_bg) = (live.clone(), ms.clone(), plan);
    let pieces = tokio::task::spawn_blocking(move || -> Result<Vec<Vec<Frame>>, &'static str> {
        // Held inside the blocking closure so Drop always removes the temp folder.
        let dir = stream::TempDir::new("fusion").map_err(|_| "temp dir")?;
        let epoch = crate::mpv::events::analysis_epoch();
        let budget = reference_budget(&ms_bg, gen);
        let last = std::cell::Cell::new(Instant::now());
        // RAM → temp file: no network bytes, so not the network gate.
        let sustained = || {
            if last.get().elapsed() < Duration::from_millis(250) {
                return true;
            }
            last.set(Instant::now());
            ms_bg.get().is_ok_and(|m| local_dump_gate(m))
        };
        let alive = || {
            CUR_GEN.load(Ordering::SeqCst) == gen
                && live_bg.ended().is_none()
                && budget()
                && sustained()
                && Instant::now() < deadline
        };
        // One reader for every piece (each a local file): no libmpv per piece.
        let reader = fv::RefReader::open(&HttpCtx::default(), &live_bg.scalers).map_err(|_| "read failed")?;
        let mut out = Vec::with_capacity(plan_bg.len());
        for (i, &(a, b)) in plan_bg.iter().enumerate() {
            if !alive() {
                return Err("cancelled");
            }
            let Ok(m) = ms_bg.get() else {
                return Err("no player");
            };
            let covered = m
                .get_property_string("demuxer-cache-state")
                .ok()
                .as_deref()
                .and_then(stream::parse_cache_state)
                .is_some_and(|cs| cs.covers(a, b));
            if !covered {
                return Err("uncached");
            }
            let path = dir.0.join(format!("p{i:03}.mkv"));
            dumps::piece(m, &path, a, b, epoch, false, &alive).map_err(|_| "dump failed")?;
            let cap = Mutex::new(Capture::default());
            let stats = reader.read(
                &path.to_string_lossy(),
                &[(0.0, (b - a) + 30.0)],
                &cap,
                &alive,
                deadline,
                |_| {},
            )
            .map_err(|_| "read failed")?;
            if stats.overflow {
                return Err("overflow");
            }
            if !alive() {
                return Err("cancelled");
            }
            let cap = cap.into_inner().map_err(|_| "lock poisoned")?;
            let frames = cap.frames();
            let period = visual::period(&frames.iter().map(|f| f.pts).collect::<Vec<_>>())
                .map_err(|_| "period")?;
            if cap.lost(period) != 0 {
                return Err("lost frames");
            }
            out.push(frames);
            if i + 1 < plan_bg.len() {
                // Leave mpv's core free between pieces.
                std::thread::sleep(Duration::from_millis(60));
            }
        }
        Ok(out)
    })
    .await
    .map_err(|_| "join error")??;

    while Instant::now() < deadline
        && CUR_GEN.load(Ordering::SeqCst) == gen
        && live.ended().is_none()
    {
        if let Ok(mut cap) = live.cap.lock() {
            let playing = cap.frames();
            if let Some(slice) =
                anchor_slice(&playing, Some((p0 - 0.5).max(0.0)), pieces[0].len())
            {
                let Some((aligned, delta, aligned_pieces)) =
                    align_dump_pieces(slice, &pieces, VIS_FIRST + 1.0)
                else {
                    return Err("alignment failed");
                };
                let Ok(period) = visual::period(&aligned.iter().map(|f| f.pts).collect::<Vec<_>>()) else {
                    return Err("period");
                };
                let added = cap.add(unseen(&playing, &aligned, period));
                tracing::info!(
                    start,
                    end,
                    pieces = aligned_pieces,
                    added,
                    delta,
                    wall_ms = started.elapsed().as_millis() as u64,
                    "fusion: dump-cache main reference"
                );
                return Ok(());
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    Err("deadline")
}

pub(super) fn start(
    live: &Arc<fv::Shared>,
    ms: &Arc<MpvState>,
    main: HttpCtx,
    gen: u64,
    end: Instant,
) {
    let p0 = live.p0.max(0.);
    let seekable = ms.get().is_ok_and(|m| {
        m.get::<bool>("seekable").unwrap_or(false)
            && !m.get::<bool>("partially-seekable").unwrap_or(false)
    });
    if live.prefill.swap(true, Ordering::SeqCst) {
        return;
    }
    let http_allowed = (p0 <= 6.0 || seekable)
        && !sync::hls_master_candidate(&main)
        && !sync::stalled(&main);
    let (live, ms) = (live.clone(), ms.clone());
    let mut deadline = end.min(Instant::now() + Duration::from_secs(14));
    runtime().spawn(async move {
        let started = Instant::now();
        let mut last_budget = None;
        let mut dump_tried = ms.get().is_ok_and(|m| {
            !dump_decodes(&m.get_property_string("file-format").unwrap_or_default())
        });
        let mut retried = false;
        let mut resume = None;
        let mut further = false;
        loop {
            if CUR_GEN.load(Ordering::SeqCst) != gen
                || live.ended().is_some()
                || Instant::now() >= deadline
            {
                return;
            }
            let Ok(m) = ms.get() else { return };
            let cache_state = |m: &crate::mpv::player::MpvPlayer| {
                m.get_property_string("demuxer-cache-state").ok().and_then(|s| stream::parse_cache_state(&s))
            };
            // The dump reads mpv's own cache (0 network bytes): it waits only
            // for a settled player and the range in cache (`try_dump_cache`),
            // not for the network gate the HTTP prefix needs.
            if !dump_tried {
                if !local_dump_gate(m) {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
                let Some(cs) = cache_state(m) else {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    continue;
                };
                    if let Some((d_start, d_end)) = dump_range(p0, &cs.ranges) {
                        dump_tried = true;
                        match try_dump_cache(
                            &live,
                            &ms,
                            p0,
                            d_start,
                            d_end,
                            cs.byte_rate,
                            gen,
                            deadline,
                            started,
                        )
                        .await
                        {
                            Ok(()) => return,
                            Err(reason) => {
                                tracing::info!(
                                    start = d_start,
                                    end = d_end,
                                    reason,
                                    wall_ms = started.elapsed().as_millis() as u64,
                                    "fusion: dump-cache main reference rejected"
                                );
                                if !http_allowed {
                                    return;
                                }
                            }
                        }
                    } else if !http_allowed || started.elapsed() < Duration::from_secs(2) {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        continue;
                    }
                }
                if !http_allowed {
                    return;
                }
                if !crate::bridge::playback::may_read(m, crate::bridge::playback::Helper::Verify) {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
                let Some(cs) = cache_state(m) else {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    continue;
                };
                let duration = m.get_num::<f64>("duration", 0.);
                if duration <= 0. || !duration.is_finite() {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    continue;
                }
                let buffer = m.get_num::<f64>("demuxer-cache-duration", 0.);
                let speed = m.get_num::<f64>("cache-speed", 0.);
                let rate = cs
                    .byte_rate
                    .max(m.get_num::<i64>("file-size", 0) as f64 / duration);
                let mut limit = prefix_range(p0, seekable, rate, buffer, speed, cs.idle);
                if further {
                    let Some(to) = far_end(p0, rate, buffer, speed, cs.idle) else { return };
                    limit = limit.map(|(from, _)| (from, to));
                }
                if limit.is_none() && last_budget.is_none() {
                    tracing::info!(p0, buffer, speed, rate, "fusion: waiting for prefix headroom");
                    last_budget = Some(buffer);
                }
                let Some((read_start, until)) = limit else {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    continue;
                };
                tracing::info!(p0, read_start, buffer, speed, rate, until, "fusion: prefix budget admitted");
                let Ok(video) = m.get_property_string("current-tracks/video/ff-index") else {
                    return;
                };
                let Ok(video) = video.parse::<u32>() else {
                    return;
                };
                // A retry goes on from the last picture handed over.
                let read_start = resume.map_or(read_start, |r: f64| r.max(read_start));
                if until - read_start < 2. { return; }
                let read = Arc::new(Reading::default());
                let (main, live_bg, ms_bg, read_bg) = (main.clone(), live.clone(), ms.clone(), read.clone());
                let mut reading = tokio::task::spawn_blocking(move || {
                    let (live, ms, read) = (live_bg, ms_bg, read_bg);
                    let budget = reference_budget(&ms, gen);
                    let last = std::cell::Cell::new(Instant::now());
                    let sustained = || {
                        if last.get().elapsed() < Duration::from_millis(250) {
                            return true;
                        }
                        last.set(Instant::now());
                        ms.get().is_ok_and(|m| {
                            !m.get::<bool>("seeking").unwrap_or(false)
                                && crate::bridge::playback::may_read(
                                    m,
                                    crate::bridge::playback::Helper::Verify,
                                )
                        })
                    };
                    let alive = || {
                        CUR_GEN.load(Ordering::SeqCst) == gen
                            && live.ended().is_none()
                            && budget()
                            && sustained()
                            && Instant::now() < deadline
                            && !read.refused.load(Ordering::Relaxed)
                    };
                    let same_file = |st: &fv::RefStats| {
                        if st.overflow {
                            Err("overflow")
                        } else if st.video != Some(video) {
                            Err("other video stream")
                        } else if !st.duration.is_some_and(|d| (d - duration).abs() <= 0.1) {
                            Err("other duration")
                        } else {
                            Ok(())
                        }
                    };
                    let stats = fv::read_reference(
                        &main,
                        &[(read_start, until)],
                        &live.scalers,
                        &read.cap,
                        &alive,
                        deadline,
                        |st| read.usable.store(same_file(st).is_ok(), Ordering::Release),
                    )
                    .map_err(|_| if alive() { "read failed" } else { "cut" });
                    let done = stats.and_then(|st| same_file(&st));
                    read.usable.store(done.is_ok() || (done == Err("cut") && read.usable.load(Ordering::Acquire)), Ordering::Release);
                    done
                });
                // Pictures are handed over as they are decoded: the match does
                // not wait for the end of the read, and a cut read keeps them.
                let mut result = None;
                let mut fed = Fed::default();
                while Instant::now() < deadline
                    && CUR_GEN.load(Ordering::SeqCst) == gen
                    && live.ended().is_none()
                {
                    if result.is_none() {
                        tokio::select! {
                            r = &mut reading => result = Some(r.unwrap_or(Err("join error"))),
                            () = tokio::time::sleep(Duration::from_millis(250)) => {}
                        }
                    } else {
                        tokio::time::sleep(Duration::from_millis(150)).await;
                    }
                    if read.usable.load(Ordering::Acquire) {
                        let before = fed.added;
                        let (Ok(part), Ok(mut cap)) = (read.cap.lock().map(|c| c.clone()), live.cap.lock()) else { return };
                        fed.take(&mut cap, &part);
                        if before == 0 && fed.added > 0 {
                            tracing::info!(added = fed.added, common = fed.seen.1, bits = fed.seen.2,
                                wall_ms = started.elapsed().as_millis() as u64, "fusion: prefix confirmed, pictures in use");
                        }
                    }
                    if matches!(fed.seen.0, Same::No) || fed.holes { break; }
                    if result.is_some_and(|r| r.is_err() || fed.seen.0 == Same::Yes) { break; }
                }
                read.refused.store(true, Ordering::Relaxed);
                resume = fed.until.map(|t| t - PIECE_OVERLAP_S).or(resume);
                match result {
                    Some(Ok(())) if fed.seen.0 == Same::Yes => {
                        tracing::info!(
                            added = fed.added,
                            further,
                            wall_ms = started.elapsed().as_millis() as u64,
                            estimated_bytes = (rate * (until - read_start)) as u64,
                            "fusion: sequential main reference"
                        );
                        // Read on only for a match these pictures left open.
                        if further { return; }
                        let wait = end.min(Instant::now() + Duration::from_secs(10));
                        while !live.undecided.load(Ordering::Relaxed) {
                            if Instant::now() >= wait || CUR_GEN.load(Ordering::SeqCst) != gen || live.ended().is_some() { return; }
                            tokio::time::sleep(Duration::from_millis(200)).await;
                        }
                        further = true;
                        retried = true;
                        deadline = end.min(Instant::now() + Duration::from_secs(12));
                        continue;
                    }
                    Some(Err(reason)) => {
                        // The player needed the network for a moment: once more.
                        let again = matches!(reason, "cut" | "read failed") && !retried
                            && deadline.saturating_duration_since(Instant::now()) > Duration::from_secs(5);
                        tracing::info!(
                            reason,
                            again,
                            added = fed.added,
                            wall_ms = started.elapsed().as_millis() as u64,
                            "fusion: prefix incomplete"
                        );
                        if again {
                            retried = true;
                            tokio::time::sleep(Duration::from_millis(500)).await;
                            continue;
                        }
                    }
                    _ => tracing::info!(verdict = ?fed.seen.0, common = fed.seen.1, bits = fed.seen.2, holes = fed.holes,
                        added = fed.added, "fusion: prefix could not confirm current playback"),
                }
                return;
        }
    });
}

/// A prefix being read. `usable`: the file, its video stream and its length
/// are the playing ones and no frame was dropped so far.
#[derive(Default)]
struct Reading {
    cap: Mutex<Capture>,
    usable: AtomicBool,
    refused: AtomicBool,
}

/// What a prefix gave the capture so far.
struct Fed {
    seen: (Same, usize, f64),
    added: usize,
    until: Option<f64>,
    holes: bool,
}

impl Default for Fed {
    fn default() -> Self {
        Self { seen: (Same::Unsure, 0, 0.), added: 0, until: None, holes: false }
    }
}

impl Fed {
    /// Adds the frames of `part` after the last captured one, once `part`
    /// is confirmed to be what is playing. A hole in `part` ends it.
    fn take(&mut self, cap: &mut Capture, part: &Capture) {
        let frames = part.frames();
        let Ok(period) = visual::period(&frames.iter().map(|f| f.pts).collect::<Vec<_>>()) else { return };
        if part.lost(period) != 0 {
            self.holes = true;
            return;
        }
        if self.seen.0 != Same::Yes {
            self.seen = same_playback(&cap.frames(), &frames, period);
            if self.seen.0 != Same::Yes { return; }
        }
        let (Some((_, last)), Some((first, end))) = (cap.span(), part.span()) else { return };
        // Never leaves a gap behind the captured pictures.
        if first > last + period * 1.5 { return; }
        self.added += cap.add(frames.into_iter().filter(|f| f.pts > last + period * 0.5));
        self.until = Some(end.max(last));
    }
}

/// A dump of mpv's demuxer cache reads no network bytes: it needs a settled
/// player (no seek in progress, not stalled on the cache), not network headroom.
fn local_dump_ok(seeking: bool, paused_for_cache: bool) -> bool {
    !seeking && !paused_for_cache
}

fn local_dump_gate(m: &crate::mpv::player::MpvPlayer) -> bool {
    local_dump_ok(m.get::<bool>("seeking").unwrap_or(false), m.get::<bool>("paused-for-cache").unwrap_or(false))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shot(i: usize, picture: u64) -> Frame {
        let mut f = Frame { pts: i as f64 / 24., f: [0; 12], g: None };
        for (k, w) in f.f.iter_mut().enumerate() {
            *w = (picture + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(k as u32 * 5);
        }
        f
    }

    /// Mostly still scene, one cut in it: accepted. Fully still: not yet.
    /// Other pictures, or the same ones a frame late: never.
    #[test]
    fn the_playing_url_is_confirmed_in_a_quiet_scene() {
        let period = 1. / 24.;
        let quiet: Vec<Frame> = (0..240).map(|i| shot(i, u64::from(i >= 40))).collect();
        assert!(alignment(&quiet[..30], &quiet).is_none(), "no unique offset to find");
        assert_eq!(same_playback(&quiet[..30], &quiet, period).0, Same::Unsure);
        assert_eq!(same_playback(&quiet[..60], &quiet, period).0, Same::Yes);
        let mut noisy = quiet[..60].to_vec();
        noisy.iter_mut().for_each(|f| f.f[3] ^= 0b11);
        assert_eq!(same_playback(&noisy, &quiet, period).0, Same::Yes);
        let other: Vec<Frame> = (0..60).map(|i| shot(i, 9)).collect();
        assert_eq!(same_playback(&other, &quiet, period).0, Same::No);
        let late: Vec<Frame> = (0..60).map(|i| shot(i, u64::from(i >= 41))).collect();
        assert_ne!(same_playback(&late, &quiet, period).0, Same::Yes);
        assert_eq!(same_playback(&quiet[..20], &quiet, period).0, Same::Unsure);
    }

    /// Frames are used while the read goes on; a cut read keeps them and a
    /// hole or other pictures add nothing.
    #[test]
    fn a_growing_prefix_is_used_as_it_arrives() {
        let all: Vec<Frame> = (0..400).map(|i| shot(i, (i / 30) as u64)).collect();
        let cap_of = |f: &[Frame]| { let mut c = Capture::default(); c.add(f.iter().copied()); c };
        let mut live = cap_of(&all[..60]);
        let mut fed = Fed::default();
        fed.take(&mut live, &cap_of(&all[..20]));
        assert_eq!((fed.added, live.len()), (0, 60));
        fed.take(&mut live, &cap_of(&all[..120]));
        assert_eq!((fed.added, live.len()), (60, 120));
        fed.take(&mut live, &cap_of(&all[..300]));
        assert_eq!((fed.added, live.len(), live.lost(1. / 24.)), (240, 300, 0));
        // A retry from the last picture goes on without a gap.
        let mut again = Fed::default();
        again.take(&mut live, &cap_of(&all[264..400]));
        assert_eq!((again.added, live.len(), live.lost(1. / 24.)), (100, 400, 0));

        let mut live = cap_of(&all[..60]);
        let mut holed = all[..120].to_vec();
        holed.remove(90);
        let mut fed = Fed::default();
        fed.take(&mut live, &cap_of(&holed));
        assert!(fed.holes && fed.added == 0 && live.len() == 60);
        let other: Vec<Frame> = (0..120).map(|i| shot(i, 99 + (i / 30) as u64)).collect();
        let mut fed = Fed::default();
        fed.take(&mut live, &cap_of(&other));
        assert_eq!((fed.seen.0, fed.added, live.len()), (Same::No, 0, 60));
    }

    #[test]
    fn a_matroska_cache_dump_is_not_tried() {
        for f in ["mkv", "matroska,webm"] { assert!(!dump_decodes(f), "{f}"); }
        for f in ["mov,mp4,m4a,3gp,3g2,mj2", "mpegts", "hls", ""] { assert!(dump_decodes(f), "{f}"); }
    }

    /// A 0-byte local dump waits only for a settled player: no seek, no
    /// cache stall. Network headroom (`Helper::Verify`) is not its gate.
    #[test]
    fn local_dump_gate_ignores_network_budget() {
        assert!(local_dump_ok(false, false));
        assert!(!local_dump_ok(true, false));
        assert!(!local_dump_ok(false, true));
    }

    #[test]
    fn b21_high_bitrate_requires_headroom() {
        let rate = 2.5 * 1024. * 1024.;
        assert_eq!(prefix_end(0., rate, 25., rate, false), None);
        assert_eq!(prefix_end(0., rate, 120., rate, false), None);
        assert_eq!(prefix_end(0., rate, 120., 2. * rate, false), Some(18.));
        assert_eq!(prefix_end(0., rate, 120., 0., true), Some(18.));
        assert_eq!(prefix_end(0., rate * 2., 120., 0., true), None);
        // Remux on a fast line (live, 2026-12-22: 5.8 MB/s stream, 43 MB/s).
        assert_eq!(prefix_end(0., 5.8e6, 34., 43e6, false), Some(18.));
        assert_eq!(prefix_end(0., 5.8e6, 15., 43e6, false), None);
        assert_eq!(prefix_end(0., 5.8e6, 34., 12e6, false), None);
    }

    #[test]
    fn buffered_main_requires_unique_pts_and_identical_video() {
        let mut prefix: Vec<_> = (0..120)
            .map(|i| Frame {
                pts: i as f64 / 24.,
                f: [i; 12],
                g: None,
            })
            .collect();
        let mut live = prefix[16..48].to_vec();
        for f in &mut live {
            f.pts += 82.;
        }
        assert_eq!(alignment(&live, &prefix), Some(82.));
        prefix.copy_within(16..48, 64);
        assert_eq!(alignment(&live, &prefix), None);
        live[4].f[3] ^= 1;
        assert_eq!(alignment(&live, &prefix), None);
    }

    /// An open match reads on only with plenty to spare, within its budget.
    #[test]
    fn a_second_prefix_needs_a_fast_line_and_a_full_buffer() {
        let rate = 2.5 * 1024. * 1024.;
        assert_eq!(far_end(180., rate, 120., 0., true), Some(216.));
        assert_eq!(far_end(0., rate, 60., 5. * rate, false), Some(36.));
        assert_eq!(far_end(0., rate, 59., 9. * rate, true), None);
        assert_eq!(far_end(0., rate, 120., 4. * rate, false), None);
        assert_eq!(far_end(0., 4. * 1024. * 1024., 90., 0., true), Some(36.));
        assert_eq!(far_end(0., 8. * 1024. * 1024., 90., 0., true), Some(30.));
        assert_eq!(far_end(0., 0., 90., 0., true), None);
    }

    #[test]
    fn prefix_allowed_at_any_position_when_seekable_and_buffered() {
        let rate = 2.5 * 1024. * 1024.;
        // p0 = 180 s with seekable source and sufficient headroom: accepted from ~179..198 s.
        assert_eq!(prefix_range(180., true, rate, 120., 2. * rate, false), Some((179., 198.)));
        assert_eq!(prefix_end(180., rate, 120., 0., true), Some(198.));
        // Non-seekable source at p0 > 6 s: rejected (falls back to live 14 s capture).
        assert_eq!(prefix_range(180., false, rate, 120., 2. * rate, false), None);
        // Buffer below 14 s: rejected even when seekable.
        assert_eq!(prefix_range(180., true, rate, 13.5, 2. * rate, true), None);
        // p0 = 0 on non-seekable source: existing sequential opening prefix preserved.
        assert_eq!(prefix_range(0., false, rate, 120., 2. * rate, false), Some((0., 18.)));
    }

    #[test]
    fn dump_range_selects_forward_backward_and_rejects_short_or_out_of_range() {
        // Forward buffer around p0.
        assert_eq!(dump_range(150., &[(100., 200.)]), Some((149., 167.)));
        // Start of stream (p0 = 0).
        assert_eq!(dump_range(0., &[(0., 25.)]), Some((0., 17.)));
        // Backward buffer with >= 1.5 s past p0.
        assert_eq!(dump_range(150., &[(130., 152.)]), Some((135., 152.)));
        // Backward buffer without >= 1.5 s past p0: rejected.
        assert_eq!(dump_range(150., &[(130., 151.)]), None);
        // Under 15 s total: rejected.
        assert_eq!(dump_range(150., &[(149., 163.5)]), None);
        assert_eq!(dump_range(150., &[(138., 152.)]), None);
        // p0 outside cached range, NaN, negative, or empty.
        assert_eq!(dump_range(150., &[(100., 140.)]), None);
        assert_eq!(dump_range(f64::NAN, &[(100., 200.)]), None);
        assert_eq!(dump_range(-1., &[(0., 30.)]), None);
        assert_eq!(dump_range(10., &[]), None);
    }

    #[test]
    fn dump_range_ignores_high_bitrate_and_seekability_caps() {
        for mb_s in [2.5, 6.0] {
            let rate = mb_s * 1024. * 1024.;
            // High bitrate without extra headroom (or non-seekable): HTTP prefix is None.
            assert_eq!(prefix_range(150., true, rate, 20., rate, false), None);
            assert_eq!(prefix_range(150., false, rate, 120., 2. * rate, true), None);
            // Dump-cache uses RAM already buffered by mpv: unaffected by bitrate/seekability.
            assert_eq!(dump_range(150., &[(100., 200.)]), Some((149., 167.)));
        }
    }

    #[test]
    fn rebase_alignment_and_piece_chaining() {
        let fps = 24.0;
        let make = |start_idx: usize, count: usize, pts_base: f64| -> Vec<Frame> {
            (0..count)
                .map(|k| {
                    let id = (start_idx + k) as u64;
                    Frame {
                        pts: pts_base + k as f64 / fps,
                        f: [id, id.wrapping_mul(31), id ^ 0x55AA, 1, 2, 3, 4, 5, 6, 7, 8, 9],
                        g: None,
                    }
                })
                .collect()
        };
        // Real timeline starts at 149.0 s; piece 0 covers 149..159 s (240 frames), rebased to 0.
        // Piece 1 covers 157..167 s (240 frames), rebased to 0 (2 s overlap with piece 0).
        let p0_raw = make(0, 240, 0.0);
        let p1_raw = make(192, 240, 0.0);
        // Live frames: 150.0..151.5 s (frames 24..60 at real PTS 150.0..).
        let live_slice = make(24, 36, 150.0);

        let (merged, delta, count) =
            align_dump_pieces(&live_slice, &[p0_raw.clone(), p1_raw.clone()], VIS_FIRST + 1.0)
                .expect("two overlapping pieces should align and chain");
        assert_eq!(count, 2);
        assert!((delta - 149.0).abs() < 1e-6, "delta={delta}");
        assert!((merged.first().unwrap().pts - 149.0).abs() < 1e-6);
        assert!((merged.last().unwrap().pts - (149.0 + 431.0 / fps)).abs() < 1e-6);
        assert_eq!(merged.len(), 432);

        // Backward order: anchor at piece 1 (157..167 s), chain backward to piece 0 (149..159 s).
        let live_back = make(216, 36, 158.0);
        let (merged_b, delta_b, count_b) =
            align_dump_pieces(&live_back, &[p1_raw, p0_raw.clone()], VIS_FIRST + 1.0)
                .expect("backward chain should align");
        assert_eq!(count_b, 2);
        assert!((delta_b - 157.0).abs() < 1e-6, "delta_b={delta_b}");
        assert!((merged_b.first().unwrap().pts - 149.0).abs() < 1e-6);
        assert_eq!(merged_b.len(), 432);

        // Repeated segment in piece 0 -> ambiguous -> rejected.
        let mut dup = p0_raw;
        dup.copy_within(24..60, 100);
        assert!(align_dump_pieces(&live_slice, &[dup], 5.0).is_none());
    }

    #[test]
    fn millisecond_dump_does_not_duplicate_live_frames() {
        // 23.976 fps live PTS (not on a ms grid); the dump stores ms, rebased to 0.
        let t = |k: usize| 150.0 + k as f64 * 1001.0 / 24000.0;
        let id = |k: usize| { let k = k as u64; [k, k * 7, k ^ 0x3C, 1, 2, 3, 4, 5, 6, 7, 8, 9] };
        let live: Vec<Frame> = (0..48).map(|k| Frame { pts: t(k), f: id(k), g: None }).collect();
        let dump: Vec<Frame> = (0..400).map(|k| Frame { pts: ((t(k) - 150.0) * 1000.0).round() / 1000.0, f: id(k), g: None }).collect();
        let (aligned, _, _) = align_dump_pieces(&live[..30], &[dump], VIS_FIRST + 1.0).expect("ms rounding stays within tolerance");
        let period = 1001.0 / 24000.0;
        let new = unseen(&live, &aligned, period);
        assert_eq!(new.len(), 400 - 48, "only frames after the live capture are added");
        let mut cap = Capture::default();
        cap.add(live.iter().copied());
        cap.add(new);
        assert_eq!(cap.lost(period), 0);
        assert_eq!(cap.len(), 400);
    }
}
