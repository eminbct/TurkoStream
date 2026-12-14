//! Single-episode segment signals from ASS/SRT subtitles: styles (OP/ED/Recap/
//! Preview/Lyrics), multilingual text cues (Turkish, English, Japanese), and
//! spoken-dialogue density for post-credits and false-skip vetoes.
//!
//! Reads external `.ass`/`.ssa`/`.srt` files directly from disk (no ffmpeg, no
//! network) or already-parsed `SubEntry` lists. Never invents auto-skip
//! certainty on its own: every candidate starts at `Confidence::Medium` (manual
//! button) unless corroborated by an independent source in `segment::merge`.

use std::path::Path;

use super::local::{head_window, tail_window};
use super::segment::{Confidence, Kind, Segment, Source};
use crate::services::subtitle_extract::{extract_from_ass, extract_from_srt, SubEntry};

/// Load an external local `.srt`/`.ass`/`.ssa` subtitle file without spawning
/// ffmpeg. Remote URLs and image subtitles are ignored.
#[must_use]
pub fn load_external(path: &str) -> Option<Vec<SubEntry>> {
    if path.is_empty() || path.contains("://") || path.starts_with("\\\\") || path.starts_with("//") {
        return None;
    }
    let p = Path::new(path);
    if !p.is_file() {
        return None;
    }
    let ext = p.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "ass" | "ssa" => extract_from_ass(path).ok(),
        "srt" => extract_from_srt(path).ok(),
        _ => None,
    }
}

/// Fold Turkish/accented Latin letters to lowercase ASCII for cue matching.
fn fold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars().flat_map(char::to_lowercase) {
        let c = match c {
            'ı' | 'i' | 'î' | 'ï' | 'í' | 'ì' => 'i',
            'ş' => 's',
            'ğ' => 'g',
            'ü' | 'û' | 'ú' | 'ù' => 'u',
            'ö' | 'ô' | 'ó' | 'ò' => 'o',
            'ç' => 'c',
            'â' | 'á' | 'à' | 'ä' => 'a',
            'é' | 'è' | 'ê' | 'ë' => 'e',
            other => other,
        };
        out.push(c);
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StyleTag {
    Intro,
    Outro,
    Recap,
    Preview,
    Song,
    Sign,
    Dialogue,
}

fn classify_style(style: &str, text: &str) -> StyleTag {
    let s = fold(style);
    let tokens: Vec<&str> = s.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    let has = |w: &str| tokens.contains(&w);
    if has("op") || has("opening") || has("intro") || s.contains("opening") || s.starts_with("op_") || s.starts_with("op-") || s.contains("opromaji") || s.contains("oplyrics") {
        return StyleTag::Intro;
    }
    if has("ed") || has("ending") || has("outro") || has("credits") || has("credit") || s.contains("ending") || s.contains("jenerik") || s.starts_with("ed_") || s.starts_with("ed-") || s.contains("edromaji") || s.contains("edlyrics") {
        return StyleTag::Outro;
    }
    if has("recap") || s.contains("previously") || s.contains("ozet") {
        return StyleTag::Recap;
    }
    if has("preview") || has("next") || has("jikai") || s.contains("fragman") {
        return StyleTag::Preview;
    }
    if has("song") || has("songs") || has("lyrics") || has("lyric") || has("romaji") || has("karaoke") || has("insert") || text.contains('♪') || text.contains('♫') {
        return StyleTag::Song;
    }
    if has("sign") || has("signs") || has("title") || has("titles") || has("caption") || has("screen") || has("note") {
        return StyleTag::Sign;
    }
    StyleTag::Dialogue
}

fn is_recap_cue(text: &str) -> bool {
    let f = fold(text);
    [
        "onceki bolum",
        "gecen bolum",
        "daha once",
        "hatirlayalim",
        "previously on",
        "last time on",
        "last week on",
        "so far on",
        "recap",
    ]
    .iter()
    .any(|p| f.contains(p))
        || text.contains("これまでの")
        || text.contains("前回の")
}

fn is_preview_cue(text: &str) -> bool {
    let f = fold(text);
    [
        "gelecek bolum",
        "sonraki bolum",
        "yeni bolum",
        "fragman",
        "next time on",
        "on the next",
        "next episode",
        "coming up next",
        "preview",
    ]
    .iter()
    .any(|p| f.contains(p))
        || text.contains("次回")
        || text.contains("次週")
}

fn is_credits_cue(text: &str) -> bool {
    let f = fold(text);
    [
        "ceviri:",
        "altyazi:",
        "senkron:",
        "duzenleme:",
        "subtitles by",
        "translated by",
        "captions by",
        "sync and corrections",
    ]
    .iter()
    .any(|p| f.contains(p))
}

/// Group consecutive intervals whose gap is at most `max_gap` seconds.
fn group_spans(mut spans: Vec<(f64, f64)>, max_gap: f64) -> Vec<(f64, f64)> {
    spans.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut out: Vec<(f64, f64)> = Vec::new();
    for (a, b) in spans {
        if b <= a {
            continue;
        }
        match out.last_mut() {
            Some(last) if a <= last.1 + max_gap => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// Fraction of `[start, end]` covered by normal spoken dialogue (excluding song
/// lyrics, OP/ED/credits styles, signs, and translator credits). High dialogue
/// density vetoes false credits and detects post-credits scenes.
#[must_use]
pub fn dialogue_ratio(entries: &[SubEntry], start: f64, end: f64) -> f64 {
    if end <= start || entries.is_empty() {
        return 0.0;
    }
    let mut spans = Vec::new();
    for e in entries {
        let a = (e.start_ms as f64 / 1000.0).max(start);
        let b = (e.end_ms as f64 / 1000.0).min(end);
        if b <= a {
            continue;
        }
        if classify_style(&e.style, &e.text) == StyleTag::Dialogue && !is_credits_cue(&e.text) {
            spans.push((a, b));
        }
    }
    let merged = group_spans(spans, 0.2);
    let covered: f64 = merged.iter().map(|(a, b)| b - a).sum();
    (covered / (end - start)).clamp(0.0, 1.0)
}

/// Earliest time at or after `from` where sustained spoken dialogue returns
/// (at least `min_lines` normal dialogue lines spanning `>= 3 s` inside a 15 s
/// window): protects post-credits scenes.
#[must_use]
pub fn dialogue_after(entries: &[SubEntry], from: f64) -> Option<f64> {
    let spoken: Vec<(f64, f64)> = entries
        .iter()
        .filter_map(|e| {
            let a = e.start_ms as f64 / 1000.0;
            let b = e.end_ms as f64 / 1000.0;
            (a >= from && b > a && classify_style(&e.style, &e.text) == StyleTag::Dialogue && !is_credits_cue(&e.text) && !is_preview_cue(&e.text)).then_some((a, b))
        })
        .collect();
    for (i, &(t0, _)) in spoken.iter().enumerate() {
        let mut count = 0usize;
        let mut total = 0.0;
        for &(a, b) in &spoken[i..] {
            if a > t0 + 15.0 {
                break;
            }
            count += 1;
            total += (b - a).min(5.0);
        }
        if count >= 2 && total >= 3.0 {
            return Some(t0);
        }
    }
    None
}

/// Detect intro, recap, outro, and preview candidates from subtitle styles and
/// cues alone.
#[must_use]
pub fn detect(entries: &[SubEntry], duration: f64, content: &str, version: &str) -> Vec<Segment> {
    if entries.is_empty() || duration < 60.0 {
        return Vec::new();
    }
    let (_, head_end) = head_window(duration);
    let (tail_start, _) = tail_window(duration);
    let mk = |kind, start: f64, end: f64, explicit_end: bool| Segment {
        kind,
        start: start.max(0.0),
        end: end.min(duration),
        source: Source::Subtitle,
        confidence: Confidence::Medium,
        content: content.to_owned(),
        version: version.to_owned(),
        duration,
        audio: String::new(),
        duration_checked: true,
        explicit_end,
    };

    let mut op_spans = Vec::new();
    let mut ed_spans = Vec::new();
    let mut song_head = Vec::new();
    let mut song_tail = Vec::new();
    let mut recap_style = Vec::new();
    let mut preview_style = Vec::new();
    let mut recap_cue: Option<f64> = None;
    let mut preview_cue: Option<f64> = None;

    for e in entries {
        let a = e.start_ms as f64 / 1000.0;
        let b = (e.end_ms as f64 / 1000.0).max(a + 0.5);
        let tag = classify_style(&e.style, &e.text);
        match tag {
            StyleTag::Intro if a < head_end => op_spans.push((a, b)),
            StyleTag::Outro if a >= tail_start => ed_spans.push((a, b)),
            StyleTag::Recap if a < head_end => recap_style.push((a, b)),
            StyleTag::Preview if a >= tail_start => preview_style.push((a, b)),
            StyleTag::Song => {
                if a < head_end {
                    song_head.push((a, b));
                }
                if a >= tail_start {
                    song_tail.push((a, b));
                }
            }
            _ => {}
        }
        if a < head_end.min(420.0) && recap_cue.is_none() && is_recap_cue(&e.text) {
            recap_cue = Some(a);
        }
        if a >= tail_start && preview_cue.is_none() && is_preview_cue(&e.text) {
            preview_cue = Some(a);
        }
    }

    let mut out = Vec::new();

    // Intro: explicit OP style first, else sustained song/lyrics block in head.
    let pick_song = |spans: Vec<(f64, f64)>, min_len: f64, max_len: f64| -> Option<(f64, f64)> {
        group_spans(spans, 14.0)
            .into_iter()
            .filter(|(a, b)| (min_len..=max_len).contains(&(b - a)))
            .max_by(|a, b| (a.1 - a.0).total_cmp(&(b.1 - b.0)))
    };
    let intro_span = pick_song(op_spans, 15.0, 180.0).or_else(|| pick_song(song_head, 25.0, 150.0));
    if let Some((s, e)) = intro_span {
        // Reject if heavy spoken dialogue overlaps the song span (background song in a dialogue scene).
        if dialogue_ratio(entries, s, e) < 0.25 {
            out.push(mk(Kind::Intro, s, e, true));
        }
    }

    // Recap: explicit Recap style, or multilingual cue bounded by intro / gap.
    if let Some((s, e)) = group_spans(recap_style, 8.0).into_iter().find(|(a, b)| (b - a) >= 8.0 && (b - a) <= 600.0) {
        out.push(mk(Kind::Recap, s, e, true));
    } else if let Some(rs) = recap_cue {
        let limit = intro_span.map_or((rs + 300.0).min(head_end), |(is, _)| is);
        // Find where the recap cues settle into a clean break (>= 4 s gap) before `limit`.
        let mut end = None;
        let mut prev_end = rs;
        for e in entries {
            let a = e.start_ms as f64 / 1000.0;
            let b = e.end_ms as f64 / 1000.0;
            if a < rs || a >= limit {
                continue;
            }
            if a - prev_end >= 4.0 && prev_end - rs >= 15.0 {
                end = Some(prev_end);
                break;
            }
            prev_end = prev_end.max(b);
        }
        let recap_end = end.or_else(|| intro_span.filter(|(is, _)| *is > rs + 10.0 && *is - rs <= 600.0).map(|(is, _)| is));
        if let Some(re) = recap_end {
            out.push(mk(Kind::Recap, rs, re, true));
        }
    }

    // Preview: explicit Preview style or cue in tail.
    let preview_span = group_spans(preview_style, 8.0)
        .into_iter()
        .find(|(a, b)| (b - a) >= 5.0 && (b - a) <= 180.0)
        .or_else(|| preview_cue.filter(|&ps| duration - ps >= 5.0 && duration - ps <= 180.0).map(|ps| (ps, duration)));
    if let Some((ps, pe)) = preview_span {
        out.push(mk(Kind::Preview, ps, pe, true));
    }

    // Outro: explicit ED/Credits style, or sustained tail song block.
    let outro_span = pick_song(ed_spans, 15.0, 300.0).or_else(|| pick_song(song_tail, 25.0, 180.0));
    if let Some((s, mut e)) = outro_span {
        if let Some((ps, _)) = preview_span {
            if ps > s + 10.0 && ps < e {
                e = ps;
            }
        }
        if dialogue_ratio(entries, s, e) < 0.25 {
            out.push(mk(Kind::Outro, s, e, true));
            if let Some(post) = dialogue_after(entries, e + 2.0) {
                let is_preview = preview_span.is_some_and(|(ps, _)| (post - ps).abs() <= 5.0 || post >= ps);
                if !is_preview {
                    out.push(mk(Kind::PostCredits, post, duration, false));
                }
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sub(a: f64, b: f64, style: &str, text: &str) -> SubEntry {
        SubEntry { start_ms: (a * 1000.0) as u64, end_ms: (b * 1000.0) as u64, style: style.into(), text: text.into() }
    }

    #[test]
    fn ass_anime_op_ed_and_preview_detected() {
        let mut entries = vec![sub(5.0, 12.0, "Default", "Cold open dialogue.")];
        // 90 s OP from 60 to 150
        for i in 0..10 {
            let t = 60.0 + f64::from(i) * 9.0;
            entries.push(sub(t, t + 5.0, "OP_Romaji", "Opening lyric line"));
        }
        entries.push(sub(200.0, 205.0, "Default", "Main story line."));
        // 90 s ED from 1260 to 1350
        for i in 0..10 {
            let t = 1260.0 + f64::from(i) * 9.0;
            entries.push(sub(t, t + 5.0, "ED_Lyrics", "Ending lyric line"));
        }
        // Preview 1355..1380
        entries.push(sub(1355.0, 1362.0, "Default", "Next time on Hero Academia..."));
        entries.push(sub(1365.0, 1378.0, "Default", "Don't miss it!"));

        let segs = detect(&entries, 1400.0, "c", "v");
        let intro = segs.iter().find(|s| s.kind == Kind::Intro).expect("intro");
        assert!((intro.start - 60.0).abs() < 1.0 && (intro.end - 146.0).abs() < 5.0);
        assert_eq!(intro.confidence, Confidence::Medium);
        let outro = segs.iter().find(|s| s.kind == Kind::Outro).expect("outro");
        assert!((outro.start - 1260.0).abs() < 1.0);
        let prev = segs.iter().find(|s| s.kind == Kind::Preview).expect("preview");
        assert!((prev.start - 1355.0).abs() < 1.0);
        assert!(segs.iter().all(|s| s.kind != Kind::PostCredits), "preview is not post-credits");
    }

    #[test]
    fn turkish_recap_and_post_credits_dialogue_protection() {
        let entries = vec![
            sub(2.0, 6.0, "Default", "Önceki bölümde neler oldu..."),
            sub(8.0, 14.0, "Default", "Bunu asla unutmayacağım!"),
            sub(16.0, 24.0, "Default", "Gerçek ortaya çıkacak."),
            // Gap of 6 s -> recap ends at 24 s
            sub(30.0, 35.0, "Default", "Yeni sahne başlıyor."),
            // Tail song (ED) 1200..1290
            sub(1200.0, 1230.0, "Default", "♪ Kapanış şarkısı ♪"),
            sub(1235.0, 1290.0, "Default", "♪ Devam eden nakarat ♪"),
            // Post-credits spoken dialogue
            sub(1310.0, 1314.0, "Default", "Henüz bitmedi."),
            sub(1316.0, 1320.0, "Default", "Sana bir şey göstermeliyim."),
        ];
        let segs = detect(&entries, 1350.0, "c", "v");
        let recap = segs.iter().find(|s| s.kind == Kind::Recap).expect("recap");
        assert!((recap.start - 2.0).abs() < 0.5 && (recap.end - 24.0).abs() < 0.5);
        assert!(segs.iter().any(|s| s.kind == Kind::Outro));
        let post = segs.iter().find(|s| s.kind == Kind::PostCredits).expect("post-credits");
        assert!((post.start - 1310.0).abs() < 0.5);
    }

    #[test]
    fn dialogue_vetoes_false_song_intro() {
        let entries = vec![
            sub(50.0, 90.0, "Song", "♪ Background music ♪"),
            sub(52.0, 65.0, "Default", "Heavy spoken dialogue over music."),
            sub(67.0, 82.0, "Default", "More spoken dialogue."),
        ];
        assert!(dialogue_ratio(&entries, 50.0, 90.0) > 0.5);
        let segs = detect(&entries, 1400.0, "c", "v");
        assert!(segs.iter().all(|s| s.kind != Kind::Intro));
    }
}
