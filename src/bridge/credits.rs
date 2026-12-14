//! Credits / next-episode card.
//!
//! Where the credits start is taken from, in this order, and only from what the
//! stream itself says:
//!
//! 1. **Provider metadata** — a CloudStream `ExtractorLink` carries no
//!    intro/outro times and the engine forwards none, so there is nothing to read
//!    today. When a provider ever supplies marks, a `Source` variant for them
//!    goes in front of the chapters; nothing is invented for it meanwhile.
//! 2. **mpv's chapter list** — a chapter whose *title* says it is the credits
//!    ("Outro", "Ending", "Credits", "ED", "Kapanış", "Jenerik"…). Never a
//!    position or a count of chapters.
//! 3. Otherwise **no mark**: the card is only a *suggestion* in the last
//!    seconds of the file (`min(60 s, 15 %)`), shown without a countdown, so the
//!    player never leaves a file early on a guess.
//!
//! Skipping ahead automatically (the 5 s countdown) needs a reliable mark *and*
//! nothing worth watching after it; an outro chapter followed by more chapters
//! (a post-credits scene, a next-episode preview) gets the manual card only.
//! Heavier detection (audio silence / black frames / fingerprinting a repeated
//! outro across episodes) would need a second pass over the stream and is left
//! to the technical report in `docs/CREDITS_DETECTION.md`.
//!
//! The decision is a handful of comparisons per time update; no thread, timer
//! or decoder exists for it.

use std::cell::RefCell;

use slint::{ComponentHandle, Model};

use crate::{MainWindow, Shell};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Chapter,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Mark {
    pub start: f64,
    pub end: f64,
    /// Nothing but the credits follows: ending the file early loses nothing.
    pub nothing_after: bool,
    pub source: Source,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Hide,
    /// Card with "Şimdi izle" only; the user decides.
    Manual,
    /// Card with a 5 s countdown into the next episode.
    Countdown,
}

fn is_credits_title(title: &str) -> bool {
    let t = title.to_lowercase();
    let words: Vec<&str> = t.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    t.contains("credit") || t.contains("outro") || t.contains("jenerik") || t.contains("kapan") || words.iter().any(|w| matches!(*w, "ending" | "ed" | "end" | "epilogue"))
}

/// Whether a chapter title names a next-episode preview (`Preview`, `Fragman`,
/// `Gelecek Bölüm`, `Next Time`, `Jikai`).
#[must_use]
pub fn is_preview_title(title: &str) -> bool {
    let t = title.to_lowercase();
    let words: Vec<&str> = t.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    t.contains("preview")
        || t.contains("fragman")
        || t.contains("gelecek bölüm")
        || t.contains("gelecek bolum")
        || t.contains("sonraki bölüm")
        || t.contains("sonraki bolum")
        || t.contains("next episode")
        || t.contains("next time")
        || words.iter().any(|w| matches!(*w, "jikai" | "trailer" | "teaser"))
}

/// A preview chapter starting at or after `after` (typically credits end).
#[must_use]
pub fn preview_from_chapters(chapters: &[(f64, String)], after: f64, duration: f64) -> Option<(f64, f64)> {
    if duration <= 0.0 {
        return None;
    }
    let (i, (start, _)) = chapters.iter().enumerate().find(|(_, (t, n))| *t >= after - 1.0 && is_preview_title(n))?;
    let end = chapters.get(i + 1).map_or(duration, |(t, _)| *t);
    (end > *start + 3.0).then_some((*start, end))
}

/// The credits chapter among `(start, title)` pairs sorted by time.
pub fn from_chapters(chapters: &[(f64, String)], duration: f64) -> Option<Mark> {
    if duration <= 0.0 {
        return None;
    }
    // The first such chapter in the second half. Taking the first keeps a
    // "Post-credits scene" after the credits from being read as the credits
    // themselves (which would let the countdown cut the scene off); an "Ending"
    // in the first half is more likely an episode-internal title.
    let (i, (start, _)) = chapters.iter().enumerate().find(|(_, (t, n))| *t >= duration * 0.5 && is_credits_title(n))?;
    let end = chapters.get(i + 1).map_or(duration, |(t, _)| *t);
    Some(Mark { start: *start, end, nothing_after: end >= duration - 20.0, source: Source::Chapter })
}

/// What the card should do at time `t`.
pub fn decide(mark: Option<&Mark>, t: f64, duration: f64, auto_next: bool) -> Action {
    if duration <= 0.0 || t < 0.0 {
        return Action::Hide;
    }
    if let Some(m) = mark {
        if t >= m.start && t < m.end - 0.5 {
            return if auto_next && m.nothing_after { Action::Countdown } else { Action::Manual };
        }
        return Action::Hide;
    }
    let window = (duration * 0.15).min(60.0);
    let left = duration - t;
    if duration >= 120.0 && left > 0.0 && left <= window { Action::Manual } else { Action::Hide }
}

#[derive(Default)]
struct State {
    mark: Option<Mark>,
    chapters_seen: Option<usize>,
    shown: Option<Action>,
    dismissed: bool,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

/// A new file: forget the previous episode's mark and dismissal.
pub fn reset() {
    STATE.with(|s| *s.borrow_mut() = State::default());
}

pub fn dismiss() {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        s.dismissed = true;
        s.shown = None;
    });
}

pub(super) fn next_at() -> Option<f64> {
    STATE.with_borrow(|s| s.mark.as_ref().filter(|m| !s.dismissed && m.nothing_after).map(|m| m.start))
}

pub fn dismissed() -> bool {
    STATE.with(|s| s.borrow().dismissed)
}

/// Time update from mpv (UI thread).
pub fn on_time(ui: &MainWindow, t: f64) {
    let sh = ui.global::<Shell>();
    if !sh.get_credits_card() || !sh.get_p_catalog() || !sh.get_p_has_next() {
        return;
    }
    let dur = ui.get_duration() as f64;
    if dur <= 0.0 {
        return;
    }
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let n = ui.get_chapters().row_count();
        if s.chapters_seen != Some(n) {
            let ch: Vec<(f64, String)> = ui.get_chapters().iter().map(|c| (c.time as f64, c.title.to_string())).collect();
            s.mark = from_chapters(&ch, dur);
            s.chapters_seen = Some(n);
        }
        let want = if s.dismissed { Action::Hide } else { decide(s.mark.as_ref(), t, dur, sh.get_auto_next()) };
        let now = if want == Action::Hide { None } else { Some(want) };
        if s.shown == now {
            return;
        }
        s.shown = now;
        match want {
            Action::Hide => sh.set_autonext_show(false),
            Action::Manual => {
                sh.set_autonext_count(false);
                sh.set_autonext_show(true);
            }
            Action::Countdown => {
                sh.set_autonext_count(true);
                sh.set_autonext_secs(5);
                sh.set_autonext_show(true);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ch(v: &[(f64, &str)]) -> Vec<(f64, String)> {
        v.iter().map(|(t, n)| (*t, n.to_string())).collect()
    }

    #[test]
    fn mark_comes_from_a_chapter_titled_as_credits_only() {
        let c = ch(&[(0.0, "Prologue"), (90.0, "Opening"), (1300.0, "Ending")]);
        let m = from_chapters(&c, 1400.0).unwrap();
        assert_eq!((m.start, m.end, m.nothing_after, m.source), (1300.0, 1400.0, true, Source::Chapter));
        // Titles that say nothing, however many chapters, are no mark.
        assert!(from_chapters(&ch(&[(0.0, "Chapter 1"), (700.0, "Chapter 2"), (1300.0, "Chapter 3")]), 1400.0).is_none());
        // "Ending" in the first half is not trusted.
        assert!(from_chapters(&ch(&[(0.0, "Intro"), (300.0, "Ending")]), 1400.0).is_none());
        assert!(from_chapters(&c, 0.0).is_none());
    }

    #[test]
    fn credits_followed_by_more_content_never_auto_advance() {
        // Credits, then a post-credits scene.
        let c = ch(&[(0.0, "Episode"), (1200.0, "Credits"), (1320.0, "Post-credits scene")]);
        let m = from_chapters(&c, 1400.0).unwrap();
        assert!(!m.nothing_after);
        assert_eq!(decide(Some(&m), 1250.0, 1400.0, true), Action::Manual);
        assert_eq!(decide(Some(&m), 1330.0, 1400.0, true), Action::Hide, "past the credits: card goes");
        // Preview chapters are recognised separately from post-credits scenes.
        let p = ch(&[(0.0, "Episode"), (1200.0, "Ending"), (1320.0, "Gelecek Bölüm Fragman")]);
        assert_eq!(preview_from_chapters(&p, 1320.0, 1400.0), Some((1320.0, 1400.0)));
        assert_eq!(preview_from_chapters(&c, 1320.0, 1400.0), None);
    }

    #[test]
    fn countdown_needs_a_reliable_mark_and_the_setting() {
        let m = Mark { start: 1300.0, end: 1400.0, nothing_after: true, source: Source::Chapter };
        assert_eq!(decide(Some(&m), 1299.0, 1400.0, true), Action::Hide);
        assert_eq!(decide(Some(&m), 1300.0, 1400.0, true), Action::Countdown);
        assert_eq!(decide(Some(&m), 1300.0, 1400.0, false), Action::Manual);
    }

    #[test]
    fn without_a_mark_only_a_manual_suggestion_in_the_tail() {
        // 24 min file: the tail window is 60 s.
        assert_eq!(decide(None, 1000.0, 1440.0, true), Action::Hide);
        assert_eq!(decide(None, 1379.0, 1440.0, true), Action::Hide);
        assert_eq!(decide(None, 1381.0, 1440.0, true), Action::Manual, "never a countdown on a guess");
        // 5 min short: 15 % = 45 s.
        assert_eq!(decide(None, 250.0, 300.0, true), Action::Hide);
        assert_eq!(decide(None, 260.0, 300.0, true), Action::Manual);
        // Under 2 min nothing is suggested at all.
        assert_eq!(decide(None, 100.0, 110.0, true), Action::Hide);
    }
}
