//! Opt-in Windows catalog diagnostics. AfterRendering measures Slint, not presentation.
use std::{cell::RefCell, time::{Duration, Instant}};

#[derive(Default)]
struct Sample {
    moved: bool,
    navigation: Option<Instant>,
    first_us: Option<u64>,
    last: Option<Instant>,
    intervals: Vec<u64>,
    writes: usize,
    total: usize,
    peak: usize,
}

thread_local! {
    static SAMPLE: RefCell<Sample> = RefCell::default();
    static END: slint::Timer = slint::Timer::default();
}

// Start at Slint's page-change notification, not at the physical input.
pub fn page_changed() {
    finish();
    SAMPLE.with(|s| s.borrow_mut().navigation = Some(Instant::now()));
    END.with(|t| t.start(slint::TimerMode::SingleShot, Duration::from_millis(350), finish));
}

pub fn moved() {
    if SAMPLE.with(|s| s.borrow().navigation.is_some()) { return; }
    SAMPLE.with(|s| s.borrow_mut().moved = true);
    END.with(|t| t.start(slint::TimerMode::SingleShot, Duration::from_millis(180), finish));
}

pub fn poster_write() {
    SAMPLE.with(|s| {
        let mut s = s.borrow_mut();
        if s.moved || s.last.is_some() || s.navigation.is_some() { s.writes += 1; }
    });
}

pub fn rendered(playing: bool) {
    SAMPLE.with(|s| {
        let mut s = s.borrow_mut();
        if !s.moved && s.navigation.is_none() && s.last.is_none() { return; }
        if playing {
            *s = Sample::default();
            return;
        }
        if s.navigation.is_none() && !std::mem::take(&mut s.moved) { return; }
        let now = Instant::now();
        if let Some(start) = s.navigation {
            s.first_us.get_or_insert((now - start).as_micros() as u64);
        }
        if let Some(last) = s.last.replace(now) {
            if s.intervals.len() >= 2048 { return; }
            s.intervals.push((now - last).as_micros() as u64);
        }
        s.total += s.writes;
        s.peak = s.peak.max(s.writes);
        s.writes = 0;
    });
}

fn finish() {
    let mut s = SAMPLE.with(|s| s.take());
    let n = s.intervals.len();
    if n == 0 {
        if let Some(first_us) = s.first_us {
            tracing::info!(first_us, intervals = 0, "catalog navigation: Slint AfterRendering");
        }
        return;
    }
    s.intervals.sort_unstable();
    let percentile = |p: usize| s.intervals[(n * p).div_ceil(100) - 1];
    tracing::info!(navigation = s.navigation.is_some(), first_us = ?s.first_us, intervals = n, p50_us = percentile(50), p95_us = percentile(95),
        p99_us = percentile(99), over_12ms = s.intervals.iter().filter(|&&v| v > 12000).count(),
        poster_rows = s.total, peak_rows = s.peak, "catalog UI: Slint AfterRendering");
}
