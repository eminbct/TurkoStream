//! SmartSkip's one segment model, and how candidates from different sources
//! become the segments the player acts on.
//!
//! Every source (learned records, chapters, the online databases, local audio
//! fingerprints) produces the same [`Segment`]. [`merge`] never averages
//! sources: it picks the strongest candidate per kind, upgrades it only when an
//! independent source agrees, and downgrades it when a credible source
//! disagrees. Only a [`Confidence::High`] segment may skip or advance on its
//! own; anything less is a button the user presses.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Kind {
    Intro,
    Recap,
    Outro,
    Preview,
    PostCredits,
}

impl Kind {
    pub const ALL: [Kind; 5] = [Kind::Intro, Kind::Recap, Kind::Outro, Kind::Preview, Kind::PostCredits];

    /// Kinds the skip panel offers (the outro is the next-episode card).
    pub fn is_skip(self) -> bool {
        matches!(self, Kind::Intro | Kind::Recap)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Confidence {
    Low,
    Medium,
    High,
}

impl Confidence {
    fn up(self) -> Self {
        match self {
            Self::Low => Self::Medium,
            _ => Self::High,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Source {
    /// The user confirmed this segment on this exact episode and version.
    User,
    /// A High segment remembered from an earlier play of the same version.
    Learned,
    /// mpv chapter titled as the segment.
    Chapter,
    SkipDb,
    IntroDb,
    TheIntroDb,
    AniSkip,
    /// Repeated audio found across local episodes.
    Fingerprint,
    /// Repeated picture sequence found across episodes (`vsig`), any dub.
    VisualFingerprint,
    /// Single-episode subtitle cues/styles (`subtitle`).
    Subtitle,
    /// Single-episode audio/visual structure (`audio`).
    AudioVisual,
    /// Credits seen in the picture of this episode alone (`visual`).
    Visual,
    /// Where the user, by pressing skip, approved the intro/recap on earlier
    /// episodes of this series (`store::template_for`). Another episode's
    /// seconds say nothing about this one (late cold opens, recaps of other
    /// lengths): only a hint for how far to listen, never a candidate.
    /// `merge` drops it; it backs nothing and is never shown or acted on.
    Template,
}

impl Source {
    /// Whose coordinates win when sources agree (higher first). Order follows
    /// the lookup order: learned → chapters → online → local fingerprints.
    pub fn priority(self) -> u8 {
        match self {
            Self::User => 10,
            Self::Learned => 9,
            Self::Chapter => 8,
            Self::SkipDb => 7,
            Self::AniSkip => 6,
            Self::IntroDb => 5,
            Self::TheIntroDb => 4,
            Self::Subtitle => 3,
            Self::Fingerprint | Self::VisualFingerprint => 2,
            Self::AudioVisual | Self::Visual => 1,
            Self::Template => 0,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::User => "kullanıcı",
            Self::Learned => "öğrenilmiş",
            Self::Chapter => "bölüm işareti",
            Self::SkipDb => "SkipDB",
            Self::IntroDb => "IntroDB",
            Self::TheIntroDb => "TheIntroDB",
            Self::AniSkip => "AniSkip",
            Self::Subtitle => "altyazı",
            Self::Fingerprint => "ses parmak izi",
            Self::VisualFingerprint => "görüntü parmak izi",
            Self::AudioVisual => "ses/görüntü",
            Self::Visual => "görsel jenerik",
            Self::Template => "dizi şablonu",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Segment {
    pub kind: Kind,
    pub start: f64,
    pub end: f64,
    pub source: Source,
    pub confidence: Confidence,
    /// What was played (`catalog:<provider>|<url>|s<season>e<ep>` or
    /// `file:<name>|<size>`): segments never cross episodes.
    pub content: String,
    /// Which cut/encode of it: the stream duration in whole seconds plus the
    /// provider host or file size, see `session::Identity::version`.
    pub version: String,
    /// The stream duration the segment was found for (seconds).
    pub duration: f64,
    /// Audio identity the segment depends on (`lang=tur`); empty when it does
    /// not depend on audio (chapters, online databases).
    pub audio: String,
    /// The source compared the stream's duration with its own (SkipDB exact,
    /// AniSkip episode length, local analysis, chapters of this file).
    pub duration_checked: bool,
    /// The end was given, not implied as "to the end of the file".
    pub explicit_end: bool,
}

impl Segment {
    /// Key that identifies this segment within one play session.
    pub fn key(&self) -> (Kind, i64) {
        (self.kind, (self.start * 10.0).round() as i64)
    }
}

/// Whether `s` can be what it says it is in a stream of `duration` seconds.
/// Nonsense (an "intro" at the 40th minute, credits that end before they
/// start) is dropped before any merging.
pub fn plausible(s: &Segment, duration: f64) -> bool {
    if !(s.start.is_finite() && s.end.is_finite()) || s.start < 0.0 || duration <= 0.0 {
        return false;
    }
    let end = s.end.min(duration);
    let len = end - s.start;
    // Another cut of the same episode may run a few seconds longer (a
    // database that is not told our duration); more than the 15 s SkipDB
    // still calls "shifted" means another version.
    if len < 3.0 || s.end > duration + 15.0 {
        return false;
    }
    match s.kind {
        // Long Turkish dramas (> 60 min) can carry 5–10 min recaps; intros stay <= 5 min.
        Kind::Intro => len <= 300.0 && s.start <= (duration * 0.4).max(60.0),
        Kind::Recap => len <= (if duration >= 3600.0 { 600.0 } else { 300.0 }) && s.start <= (duration * 0.4).max(60.0),
        Kind::Preview => len <= 300.0 && s.start >= duration * 0.5,
        // Feature film credits may run 10+ minutes.
        Kind::Outro => len <= 900.0 && s.start >= duration * 0.5,
        Kind::PostCredits => s.start >= duration * 0.5,
    }
}

/// How long an online intro may be, and how much of the episode it may reach into.
const ONLINE_INTRO: std::ops::RangeInclusive<f64> = 15.0..=180.0;
const ONLINE_INTRO_BY: f64 = 0.5;

/// Whether an intro from an online database has an intro's shape in an episode
/// of `duration` seconds: 15 to 180 s long and over within the first half.
#[must_use]
pub fn online_intro_fits(s: &Segment, duration: f64) -> bool {
    ONLINE_INTRO.contains(&(s.end - s.start)) && s.start >= 0.0 && s.end <= duration * ONLINE_INTRO_BY
}

/// Whether `s` may be offered with nothing else behind it. Music in one
/// episode's own sound is no proof of an opening: a long scene with a score
/// looks the same. A database answer that nothing ties to this cut (`Low`) is
/// not either. Both only back or bound an intro that another source found.
fn stands_alone(s: &Segment) -> bool {
    match (s.kind, s.source) {
        (Kind::Intro, Source::AudioVisual) => false,
        (Kind::Intro, Source::SkipDb | Source::IntroDb | Source::TheIntroDb | Source::AniSkip) => s.confidence > Confidence::Low,
        _ => true,
    }
}

fn agree(a: &Segment, b: &Segment) -> bool {
    let start_ok = (a.start - b.start).abs() <= 3.0;
    // An implied end ("to the end") says nothing about where it ends.
    let end_ok = !(a.explicit_end && b.explicit_end) || (a.end - b.end).abs() <= 3.0;
    start_ok && end_ok
}

/// Whether `o` says part of what acting on `best` would skip is not `kind`
/// (beyond the 3 s both sources may be off by).
///
/// - intro/recap: the skip runs from about `best.start` to `best.end`; `o`
///   starting later or ending earlier puts story inside it.
/// - outro: the advance comes a few seconds after `best.start`; `o` starting
///   later puts story before it. Where the credits end is the
///   "nothing after" question, judged separately.
fn threatens(best: &Segment, o: &Segment) -> bool {
    match best.kind {
        Kind::Intro | Kind::Recap => o.start > best.start + 3.0 || o.end < best.end - 3.0,
        Kind::Outro => o.start > best.start + 3.0,
        Kind::Preview | Kind::PostCredits => !agree(best, o),
    }
}

/// A credits start this much later than the chosen one, from a source that
/// is not outweighed, keeps the card manual (minutes of story may follow).
const OUTRO_FAR: f64 = 30.0;

/// One segment per kind out of every candidate for one stream.
///
/// Every source is a candidate, weighed by its evidence: its own confidence,
/// independent sources that agree with it, and whether it checked this cut's
/// duration. A disagreement caps the confidence (manual only) unless the
/// disagreeing source is outweighed: the chosen segment is backed by another
/// source while the dissenter stands alone with a weaker claim. Where a
/// segment starts or ends is never taken over from a lone dissenter, and an
/// intro whose credible ends disagree, with nothing in the audio settling it
/// (`refine` runs before this), never skips on its own: skipping to either end
/// would either land inside the opening or skip story; it stays a manual
/// button (Medium) ending at the earliest credible end.
pub fn merge(cands: &[Segment], duration: f64) -> Vec<Segment> {
    let mut out = Vec::new();
    for kind in Kind::ALL {
        let v: Vec<Segment> = cands
            .iter()
            .filter(|s| s.kind == kind && s.source != Source::Template && plausible(s, duration))
            .cloned()
            .map(|mut s| {
                s.end = s.end.min(duration);
                s
            })
            .collect();
        // Without a source that stands alone there is no segment. With one, a
        // guess counts only where it touches it; elsewhere it is about
        // something else and may not cast doubt either.
        let (sure, guesses): (Vec<Segment>, Vec<Segment>) = v.into_iter().partition(stands_alone);
        if sure.is_empty() {
            continue;
        }
        let touches = |g: &Segment| sure.iter().any(|s| g.start < s.end && s.start < g.end);
        let v: Vec<Segment> = guesses.into_iter().filter(touches).chain(sure.iter().cloned()).collect();
        // At equal confidence, a candidate other sources independently agree
        // with beats a lone one, whatever their order of priority.
        let support = |s: &Segment| {
            let mut by: Vec<Source> = Vec::new();
            // Credits: a scan of this file whose end is only implied (coarse
            // or unfinished) neither backs nor is backed; agreeing on where
            // credits start proves nothing about the last minutes, so the
            // pair must not turn a guess into an automatic advance.
            let implied = |x: &Segment| kind == Kind::Outro && !x.explicit_end && matches!(x.source, Source::Visual | Source::AudioVisual | Source::Subtitle);
            for o in v.iter().filter(|o| o.source != s.source && agree(s, o) && !implied(s) && !implied(o)) {
                if !by.contains(&o.source) {
                    by.push(o.source);
                }
            }
            by.len()
        };
        let mut v: Vec<(usize, Segment)> = v.iter().map(|s| (support(s), s.clone())).collect();
        // What a candidate is worth with its backing: two databases that agree
        // weigh as much as one sure source, and more once it stands alone.
        let eff = |n: usize, s: &Segment| if n > 0 { s.confidence.up() } else { s.confidence };
        // Credits keep the plain order: a sure earlier start is no less safe.
        let weight = |n: usize, s: &Segment| if kind.is_skip() { eff(n, s) } else { s.confidence };
        v.sort_by(|(na, a), (nb, b)| {
            (b.source == Source::User)
                .cmp(&(a.source == Source::User))
                .then(stands_alone(b).cmp(&stands_alone(a)))
                .then(weight(*nb, b).cmp(&weight(*na, a)))
                .then(nb.cmp(na))
                .then(b.confidence.cmp(&a.confidence))
                .then(b.duration_checked.cmp(&a.duration_checked))
                .then(b.source.priority().cmp(&a.source.priority()))
        });
        let (best_support, mut best) = v[0].clone();
        let v: Vec<(usize, Segment)> = v.into_iter().skip(1).collect();
        if best.source == Source::User {
            out.push(best);
            continue;
        }
        let supported = best_support > 0;
        let eff = eff(best_support, &best);
        // A lone dissenter: the chosen segment has independent backing (or is
        // this file's own chapter/learned record), the dissenter has none and
        // did not check this cut.
        let own = matches!(best.source, Source::Chapter | Source::Learned);
        let lone = |n: usize, o: &Segment| (supported || own) && n == 0 && !o.duration_checked;
        let other = |o: &Segment| o.source != best.source;
        // Only a disagreement that makes the automatic action unsafe caps the
        // confidence: a credible source that says part of what we would skip
        // is story. Credits that start earlier elsewhere leave our advance
        // inside what both call credits. Credits a source puts far later cap
        // it too, even from a weak source, unless that source is a lone one
        // against backed credits: the rule alone does not decide.
        let far = |n: usize, o: &Segment| kind == Kind::Outro && o.start > best.start + OUTRO_FAR && !(o.confidence == Confidence::Low && lone(n, o));
        // Repeated audio/picture covers only what the compared episodes share,
        // so its end is a lower bound. Against two independent sources that
        // agree on both bounds (and whose start it confirms) an earlier end
        // is no evidence of story.
        let partial = |o: &Segment| {
            matches!(kind, Kind::Intro | Kind::Recap)
                && matches!(o.source, Source::Learned | Source::Fingerprint | Source::VisualFingerprint)
                && supported
                && best.explicit_end
                && (o.start - best.start).abs() <= 3.0
                && o.end < best.end
                && v.iter().any(|(_, x)| other(x) && x.source != o.source && x.explicit_end && agree(&best, x))
        };
        let contested = v.iter().any(|(n, o)| other(o) && !partial(o) && ((o.confidence >= Confidence::Medium && threatens(&best, o)) || far(*n, o)));
        // Intro/recap: credible ends that disagree around the same start,
        // unless the dissenter is a lone, weaker voice against backed ends.
        let ends_conflict = matches!(kind, Kind::Intro | Kind::Recap)
            && best.explicit_end
            && v.iter().any(|(n, o)| {
                other(o)
                    && !partial(o)
                    && o.confidence >= Confidence::Medium
                    && o.explicit_end
                    && (o.start - best.start).abs() <= 3.0
                    && (o.end - best.end).abs() > 3.0
                    && !(lone(*n, o) && o.confidence < eff)
            });
        if ends_conflict {
            // Kept as a button, never automatic, ending at the earliest
            // credible end: a press may land inside the opening but never
            // skips story.
            let earliest = v
                .iter()
                .filter(|(_, o)| other(o) && o.confidence >= Confidence::Medium && o.explicit_end && (o.start - best.start).abs() <= 3.0)
                .map(|(_, o)| o.end)
                .fold(best.end, f64::min);
            tracing::info!(kind = kind.label(), start = best.start, end = earliest, "smartskip: intro ends disagree, nothing settles it; manual button only");
            best.end = earliest;
            best.confidence = Confidence::Medium;
            out.push(best);
            continue;
        }
        if supported {
            best.confidence = best.confidence.up();
            // An agreeing source that checked the duration vouches for this version.
            best.duration_checked |= v.iter().any(|(_, o)| agree(&best, o) && o.duration_checked);
            best.explicit_end |= v.iter().any(|(_, o)| agree(&best, o) && o.explicit_end && (o.end - best.end).abs() <= 3.0);
        }
        if contested {
            best.confidence = best.confidence.min(Confidence::Medium);
        }
        out.push(best);
    }
    settle_head(&mut out);
    out
}

/// How much of the shorter-or-longer pair must be common for an intro and a
/// recap to be two names of one stretch (overlap / union).
const SAME_STRETCH: f64 = 0.6;
/// A leftover shorter than this after trimming is no segment of its own.
const MIN_LEFTOVER: f64 = 5.0;

/// One name per stretch of the head. Sources are merged per kind, so a
/// database that files the opening under "recap" would survive next to the
/// real intro: the button says "özeti atla" over the opening, and once the
/// intro is skipped the rest of the "recap" is offered (or skipped) again.
///
/// - Nearly the same stretch: only the better-evidenced name stays; at equal
///   evidence it is the intro (most episodes have one, few have a recap).
/// - Partly common: the surer one (then the shorter, more specific one) keeps
///   its bounds, the other keeps only what lies outside it.
fn settle_head(out: &mut Vec<Segment>) {
    let (Some(i), Some(r)) = (out.iter().position(|s| s.kind == Kind::Intro), out.iter().position(|s| s.kind == Kind::Recap)) else { return };
    let (a, b) = (&out[i], &out[r]);
    let common = a.end.min(b.end) - a.start.max(b.start);
    if common <= 0.0 {
        return;
    }
    let rank = |s: &Segment| (s.source == Source::User, s.confidence);
    if common / (a.end.max(b.end) - a.start.min(b.start)) >= SAME_STRETCH {
        let drop = if rank(b) > rank(a) { i } else { r };
        tracing::info!(kept = out[i + r - drop].kind.label(), dropped = out[drop].kind.label(), start = out[drop].start, end = out[drop].end, "smartskip: one stretch under two names");
        out.remove(drop);
        return;
    }
    let len = |s: &Segment| s.end - s.start;
    let recap_keeps = rank(b).cmp(&rank(a)).then(len(a).total_cmp(&len(b))).is_gt();
    let (keep, cut) = if recap_keeps { (r, i) } else { (i, r) };
    let (ks, ke, kc) = (out[keep].start, out[keep].end, out[keep].confidence);
    let c = &mut out[cut];
    if ks - c.start >= c.end - ke {
        c.end = ks;
        c.explicit_end = true;
    } else {
        c.start = ke;
    }
    // One of its bounds is now the other segment's: no surer than that.
    c.confidence = c.confidence.min(kc);
    if len(c) < MIN_LEFTOVER {
        out.remove(cut);
    }
}

/// Whether nothing worth watching follows the outro, so advancing early loses
/// nothing. Only evidence counts: an end that reaches the end of the file and
/// was given by a source that checked this version, and no known post-credits
/// scene. A merely implied end (the database only knows where credits begin)
/// does not prove the last minutes are empty.
pub fn nothing_after(segs: &[Segment], duration: f64) -> bool {
    let Some(o) = segs.iter().find(|s| s.kind == Kind::Outro) else { return false };
    if segs.iter().any(|s| s.kind == Kind::PostCredits && s.start >= o.start) {
        return false;
    }
    // A verified preview straight after the credits extends them.
    let tail = segs
        .iter()
        .find(|s| s.kind == Kind::Preview && s.start >= o.end - 3.0 && s.start <= o.end + 3.0 && s.duration_checked && s.explicit_end)
        .map_or(o.end, |p| p.end);
    let reaches = tail >= duration - 3.0;
    rest_evidence(o) && reaches
}

/// Why acting on the credits automatically would be unsafe, or `None`.
/// Separate from where the credits start: that is the confidence.
#[must_use]
pub fn rest_doubt(segs: &[Segment], duration: f64) -> Option<&'static str> {
    let o = segs.iter().find(|s| s.kind == Kind::Outro)?;
    if segs.iter().any(|s| s.kind == Kind::PostCredits && s.start >= o.start) {
        return Some("jenerik sonrası sahne bildirildi");
    }
    if !nothing_after(segs, duration) {
        return Some(if rest_evidence(o) { "jenerik dosya bitmeden bitiyor (ardında sahne olabilir)" } else { "jeneriğin sona kadar sürdüğü doğrulanmadı" });
    }
    None
}

/// The credits' end is a fact about this file: the user or its chapters said
/// so, or a source that checked this cut gave it explicitly. Agreement of
/// unverified databases (merge made them High) says where the credits are in
/// *some* cut, not that this file has nothing after them.
fn rest_evidence(o: &Segment) -> bool {
    matches!(o.source, Source::Chapter | Source::User | Source::Learned) || (o.explicit_end && o.duration_checked)
}

/// Diagnostics: how far the chosen segment's start and end are backed by the
/// other candidates of its kind (judged separately).
#[must_use]
pub fn bounds_note(cands: &[Segment], best: &Segment) -> String {
    let others: Vec<&Segment> = cands.iter().filter(|c| c.kind == best.kind && c.source != best.source).collect();
    let own = matches!(best.source, Source::User | Source::Chapter | Source::Learned);
    let judge = |ok: Vec<&str>, bad: Vec<String>| -> String {
        let mut v = if own {
            format!("{} verdi", best.source.label())
        } else if ok.is_empty() {
            "tek kaynak".to_owned()
        } else {
            format!("{} ile uyumlu", ok.join(", "))
        };
        if !bad.is_empty() {
            v.push_str(&format!("; çelişki: {}", bad.join(", ")));
        }
        v
    };
    let start = judge(
        others.iter().filter(|o| (o.start - best.start).abs() <= 3.0).map(|o| o.source.label()).collect(),
        others.iter().filter(|o| (o.start - best.start).abs() > 3.0).map(|o| format!("{} {}", o.source.label(), clock(o.start))).collect(),
    );
    let end = if best.explicit_end {
        judge(
            others.iter().filter(|o| o.explicit_end && (o.end - best.end).abs() <= 3.0).map(|o| o.source.label()).collect(),
            others.iter().filter(|o| o.explicit_end && (o.end - best.end).abs() > 3.0).map(|o| format!("{} {}", o.source.label(), clock(o.end))).collect(),
        )
    } else {
        "verilmedi (dosya sonu varsayıldı)".to_owned()
    };
    format!("başlangıç: {start} · bitiş: {end}")
}

/// `m:ss` / `h:mm:ss`.
#[must_use]
pub fn clock(t: f64) -> String {
    let t = t.max(0.0).round() as u64;
    let (h, m, s) = (t / 3600, t / 60 % 60, t % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

impl Kind {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Intro => "İntro",
            Self::Recap => "Özet",
            Self::Outro => "Jenerik",
            Self::Preview => "Fragman",
            Self::PostCredits => "Jenerik sonrası",
        }
    }
}

impl Confidence {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Low => "düşük",
            Self::Medium => "orta",
            Self::High => "yüksek",
        }
    }
}

// ───────────────────────────── play flow ─────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FlowCfg {
    pub auto_intro: bool,
    pub auto_next: bool,
    /// Intro/recap countdown (s): 3, 5 or 10.
    pub countdown: f64,
    /// Next-episode countdown at the credits (s): 3, 4, 5 or 10.
    pub outro_countdown: f64,
    /// The episode is the first of its season and the user watches those intros.
    pub first_of_season_watch: bool,
    /// There is a next episode/file to go to.
    pub has_next: bool,
}

/// What the panel shows.
#[derive(Clone, Debug, PartialEq)]
pub enum View {
    Hidden,
    /// Skip panel for an intro/recap. `secs` counts down when automatic.
    Skip { kind: Kind, secs: Option<u32>, frac: f32 },
    /// "Undo" chip right after a skip.
    Undo,
    /// Next-episode card at the credits.
    Next { secs: Option<u32>, frac: f32 },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cmd {
    None,
    Seek(f64),
    NextEpisode,
}

/// What a press of the skip button (or Enter) came to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Manual {
    /// Nothing to skip at this time.
    Nothing,
    Go(Cmd),
    /// The skip target is outside what the stream can serve now.
    Unreachable(f64),
}

#[derive(Clone, Copy, Debug)]
struct Active {
    key: (Kind, i64),
    armed_at: f64,
    deadline: Option<f64>,
}

/// The skip/next state machine of one play session, driven by media time.
///
/// Counting in media time rather than wall time is what makes a pause or a
/// buffering stall hold the countdown: neither moves `time-pos`. A jump in time
/// that SmartSkip did not cause is a seek, and cancels what was running.
#[derive(Debug)]
pub struct Flow {
    segs: Vec<Segment>,
    duration: f64,
    cfg: FlowCfg,
    nothing_after: bool,
    active: Option<Active>,
    /// Countdown cancelled (or undone) for these segments: never re-armed.
    cancelled: Vec<(Kind, i64)>,
    /// "Watch" pressed: hidden until playback leaves the segment.
    hidden: Option<(Kind, i64)>,
    /// Undo target and the media time the chip lasts until.
    undo: Option<(f64, f64, (Kind, i64))>,
    /// A seek SmartSkip itself issued, to tell it apart from the user's.
    expect: Option<f64>,
    last_t: Option<f64>,
    advanced: bool,
    /// Head segments already skipped (kind, start, end): a later refinement of
    /// the same intro (other bounds, other key) or a landing just short of its
    /// end never brings the button back. Cleared by a user seek before it.
    skipped: Vec<(Kind, f64, f64)>,
}

/// How long the "Atlandı" chip stays after a skip (media seconds after landing).
pub const UNDO_SECS: f64 = 2.0;

impl Flow {
    pub fn new(segs: Vec<Segment>, duration: f64, cfg: FlowCfg) -> Self {
        let nothing_after = nothing_after(&segs, duration);
        Self { segs, duration, cfg, nothing_after, active: None, cancelled: Vec::new(), hidden: None, undo: None, expect: None, last_t: None, advanced: false, skipped: Vec::new() }
    }

    /// New segments (an online answer or an analysis arrived). What the user
    /// already cancelled stays cancelled.
    pub fn set_segments(&mut self, segs: Vec<Segment>, duration: f64) {
        self.nothing_after = nothing_after(&segs, duration);
        self.segs = segs;
        self.duration = duration;
        // Re-arm with the new data unless a countdown is visibly running.
        if self.active.is_some_and(|a| a.deadline.is_none()) {
            self.active = None;
        }
    }

    pub fn set_cfg(&mut self, cfg: FlowCfg) {
        self.cfg = cfg;
    }

    pub fn segments(&self) -> &[Segment] {
        &self.segs
    }

    /// SmartSkip already started the next episode.
    pub fn advanced(&self) -> bool {
        self.advanced
    }

    fn current(&self, t: f64) -> Option<&Segment> {
        self.segs.iter().find(|s| {
            let usable = s.kind.is_skip() || (s.kind == Kind::Outro && self.cfg.has_next);
            usable && t >= s.start && t < s.end - 0.5 && !self.was_skipped(s)
        })
    }

    /// The same part of the episode was already skipped: any refinement of it,
    /// or the same stretch arriving later under the other name (a database
    /// answering "recap" after the intro was skipped).
    fn was_skipped(&self, s: &Segment) -> bool {
        self.skipped.iter().any(|&(k, a, b)| {
            let common = s.end.min(b) - s.start.max(a);
            common > 0.0 && (k == s.kind || common >= (s.end - s.start) * 0.5)
        })
    }

    /// Why the segment playing at `t` is a button only (diagnostics), or
    /// `None` when it counts down / nothing plays.
    #[must_use]
    pub fn manual_reason(&self, t: f64) -> Option<&'static str> {
        let s = self.current(t)?;
        if self.cancelled.contains(&s.key()) {
            return Some("kullanıcı iptal etti");
        }
        if s.confidence != Confidence::High {
            return Some("güven yeterli değil (tek kaynak ya da kaynaklar çelişiyor)");
        }
        match s.kind {
            Kind::Intro | Kind::Recap if !self.cfg.auto_intro => Some("otomatik atlama kapalı"),
            Kind::Intro if self.cfg.first_of_season_watch => Some("sezonun ilk bölümü: intro izleniyor"),
            Kind::Outro if !self.cfg.auto_next => Some("otomatik sonraki bölüm kapalı"),
            Kind::Outro if !self.nothing_after => rest_doubt(&self.segs, self.duration).or(Some("jenerik sonrası belirsiz")),
            _ => None,
        }
    }

    fn auto_for(&self, s: &Segment) -> bool {
        if s.confidence != Confidence::High || self.cancelled.contains(&s.key()) {
            return false;
        }
        match s.kind {
            Kind::Intro | Kind::Recap => self.cfg.auto_intro && !(s.kind == Kind::Intro && self.cfg.first_of_season_watch),
            Kind::Outro => self.cfg.auto_next && self.nothing_after,
            _ => false,
        }
    }

    /// Time update. Returns what to show and what to do.
    #[cfg(test)]
    pub fn on_time(&mut self, t: f64) -> (View, Cmd) {
        self.on_time_reach(t, &|_| true)
    }

    /// [`Flow::on_time`] for a stream that cannot always serve a jump: an
    /// automatic skip whose target `reachable` says no (buffer-only stream,
    /// target not buffered yet) holds at the end of its countdown as a button
    /// and fires once the target is reachable, inside the segment. Never a
    /// half skip to the buffer's edge, never the seek-limit banner.
    pub fn on_time_reach(&mut self, t: f64, reachable: &dyn Fn(f64) -> bool) -> (View, Cmd) {
        if self.advanced {
            return (View::Hidden, Cmd::None);
        }
        let jumped = self.last_t.is_some_and(|l| (t - l).abs() > 1.5);
        self.last_t = Some(t);
        if jumped {
            match self.expect.take() {
                // Our own skip landed: the chip lasts from here.
                Some(e) if (t - e).abs() <= 2.0 => {
                    if let Some(u) = self.undo.as_mut() { u.1 = t + UNDO_SECS; }
                }
                _ => self.on_user_seek(t),
            }
        }
        let Some(seg) = self.current(t).cloned() else {
            self.active = None;
            self.hidden = None;
            if let Some((_, until, _)) = self.undo {
                if t < until {
                    return (View::Undo, Cmd::None);
                }
                self.undo = None;
            }
            return (View::Hidden, Cmd::None);
        };
        let key = seg.key();
        if self.hidden == Some(key) {
            return (View::Hidden, Cmd::None);
        }
        if self.active.is_none_or(|a| a.key != key) {
            // A countdown never outlasts the segment: it ends at least a second
            // before the segment does, and under two seconds is no countdown.
            let room = seg.end - t - 1.0;
            let len = if seg.kind == Kind::Outro { self.cfg.outro_countdown } else { self.cfg.countdown };
            let n = len.min(room);
            let deadline = (self.auto_for(&seg) && n >= 2.0).then_some(t + n);
            self.active = Some(Active { key, armed_at: t, deadline });
        }
        let a = self.active.expect("armed above");
        match a.deadline {
            Some(d) if t >= d && seg.kind != Kind::Outro && !reachable(seg.end) => (self.view_for(&seg, None, 1.0), Cmd::None),
            Some(d) if t >= d => self.fire(&seg, t),
            Some(d) => {
                let left = (d - t).max(0.0);
                let frac = (1.0 - left / (d - a.armed_at).max(0.001)) as f32;
                let secs = Some(left.ceil() as u32);
                (self.view_for(&seg, secs, frac), Cmd::None)
            }
            None => (self.view_for(&seg, None, 0.0), Cmd::None),
        }
    }

    fn view_for(&self, s: &Segment, secs: Option<u32>, frac: f32) -> View {
        if s.kind == Kind::Outro { View::Next { secs, frac } } else { View::Skip { kind: s.kind, secs, frac } }
    }

    fn fire(&mut self, s: &Segment, t: f64) -> (View, Cmd) {
        self.active = None;
        if s.kind == Kind::Outro {
            self.advanced = true;
            return (View::Hidden, Cmd::NextEpisode);
        }
        self.expect = Some(s.end);
        self.undo = Some((t, s.end + UNDO_SECS, s.key()));
        self.skipped.push((s.kind, s.start, s.end));
        (View::Undo, Cmd::Seek(s.end))
    }

    fn on_user_seek(&mut self, t: f64) {
        // Back before a skipped part: the user may want it offered again.
        self.skipped.retain(|&(_, a, _)| t >= a - 0.5);
        if let Some(a) = self.active.take() {
            if a.deadline.is_some() {
                self.cancelled.push(a.key);
            }
        }
        self.hidden = None;
        self.undo = None;
    }

    /// The segment the visible button belongs to: the armed one, else the one
    /// playing at `t`. Tolerant at both edges: the UI clock is `f32`
    /// (60.1 reads 60.0999…) and the button stays up into the last half second
    /// that `current` excludes; a press there must still skip (5.4).
    pub fn pressed(&self, t: f64) -> Option<Segment> {
        if let Some(a) = self.active {
            if let Some(s) = self.segs.iter().find(|s| s.key() == a.key && t >= s.start - 0.5 && t < s.end) {
                return Some(s.clone());
            }
        }
        if let Some(s) = self.current(t) {
            return Some(s.clone());
        }
        self.segs
            .iter()
            .find(|s| {
                let usable = s.kind.is_skip() || (s.kind == Kind::Outro && self.cfg.has_next);
                usable && t >= s.start - 0.5 && t < s.end
            })
            .cloned()
    }

    /// The primary button: skip now / next episode now. A skip whose target the
    /// stream cannot serve now does not fire (the countdown, undo and button
    /// stay as they were) and says where it wanted to go, so the caller can tell
    /// the user and offer a source that can (5.1).
    pub fn skip_now(&mut self, t: f64, reachable: &dyn Fn(f64) -> bool) -> Manual {
        let Some(s) = self.pressed(t) else { return Manual::Nothing };
        if s.kind != Kind::Outro && !reachable(s.end) {
            return Manual::Unreachable(s.end);
        }
        Manual::Go(self.fire(&s, t).1)
    }

    /// The skip just fired could not be served (its target is not reachable
    /// now): nothing to undo, no own seek to expect. The segment stays armed at
    /// its passed deadline, so it holds as a button and fires once reachable
    /// (as `on_time_reach` does) instead of starting a new countdown.
    pub fn refused(&mut self) {
        if let Some((at, _, key)) = self.undo.take() {
            // Only an automatic segment keeps its deadline: a manual one
            // must never fire on its own later.
            let auto = self.segs.iter().find(|s| s.key() == key).is_some_and(|s| self.auto_for(s));
            self.active = Some(Active { key, armed_at: at, deadline: auto.then_some(at) });
            self.skipped.retain(|&(k, a, _)| (k, (a * 10.0).round() as i64) != key);
        }
        self.expect = None;
    }

    /// Where an undo would go now, without taking it.
    pub fn undo_target(&self) -> Option<f64> {
        self.undo.map(|(back, _, _)| back)
    }

    /// "Watch the intro / credits": no countdown for this segment again.
    pub fn watch(&mut self, t: f64) {
        if let Some(s) = self.current(t) {
            let k = s.key();
            self.cancelled.push(k);
            self.hidden = Some(k);
        }
        self.active = None;
    }

    /// Undo the last skip: back to where it was, and that segment never
    /// auto-skips again in this session. Returns the segment that was undone.
    pub fn undo(&mut self) -> (Cmd, Option<(Kind, i64)>) {
        let Some((back, _, key)) = self.undo.take() else { return (Cmd::None, None) };
        self.cancelled.push(key);
        self.hidden = Some(key);
        self.active = None;
        self.expect = Some(back);
        (Cmd::Seek(back), Some(key))
    }

    /// The natural end of file arrived: SmartSkip must not start the next
    /// episode a second time.
    pub fn mark_advanced(&mut self) {
        self.advanced = true;
    }

    pub fn duration(&self) -> f64 {
        self.duration
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(kind: Kind, start: f64, end: f64, source: Source, confidence: Confidence) -> Segment {
        Segment {
            kind,
            start,
            end,
            source,
            confidence,
            content: "c".into(),
            version: "v".into(),
            duration: 1400.0,
            audio: String::new(),
            duration_checked: matches!(source, Source::SkipDb | Source::Chapter | Source::Fingerprint),
            explicit_end: true,
        }
    }

    /// Plays from `a` to `b` in 0.1 s steps (the ~15 Hz time-pos stream), stopping
    /// at the first command. Returns the time it stopped at and the last result.
    fn run(f: &mut Flow, a: f64, b: f64) -> (f64, (View, Cmd)) {
        let (a10, b10) = ((a * 10.0).round() as i64, (b * 10.0).round() as i64);
        let mut last = (0.0, (View::Hidden, Cmd::None));
        for i in a10..=b10 {
            let t = i as f64 / 10.0;
            last = (t, f.on_time(t));
            if last.1 .1 != Cmd::None {
                break;
            }
        }
        last
    }

    fn cfg() -> FlowCfg {
        FlowCfg { auto_intro: true, auto_next: true, countdown: 5.0, outro_countdown: 4.0, first_of_season_watch: false, has_next: true }
    }

    /// A 114 minute Turkish episode without subtitles or earlier episodes:
    /// two minutes of score at 17:36 are not an opening.
    #[test]
    fn music_in_one_episode_is_no_intro_by_itself() {
        use Confidence::{High, Low, Medium};
        let d = 6840.0;
        let music = seg(Kind::Intro, 1056.0, 1180.0, Source::AudioVisual, Medium);
        assert!(plausible(&music, d), "only its source rules it out");
        assert!(merge(std::slice::from_ref(&music), d).is_empty());
        let mut f = Flow::new(merge(std::slice::from_ref(&music), d), d, cfg());
        assert_eq!(run(&mut f, 1050.0, 1190.0).1, (View::Hidden, Cmd::None));
        // An answer nothing ties to this cut does not turn it into one.
        let loose = seg(Kind::Intro, 1057.0, 1181.0, Source::IntroDb, Low);
        assert!(merge(&[music.clone(), loose], d).is_empty());
        // The real opening is untouched by it, and is still found by each of these.
        for (source, confidence) in [(Source::Chapter, High), (Source::Fingerprint, High), (Source::VisualFingerprint, Medium), (Source::Learned, High), (Source::User, High), (Source::SkipDb, High), (Source::IntroDb, Medium)] {
            let real = seg(Kind::Intro, 60.0, 150.0, source, confidence);
            assert_eq!(merge(&[music.clone(), real.clone()], d), merge(std::slice::from_ref(&real), d), "{source:?}");
            assert_eq!(merge(&[real], d).len(), 1, "{source:?}");
        }
    }

    /// Music that matches an intro another source found still backs it, and
    /// never replaces its bounds.
    #[test]
    fn music_backs_an_intro_found_elsewhere() {
        let d = 2700.0;
        let music = seg(Kind::Intro, 61.0, 151.0, Source::AudioVisual, Confidence::Medium);
        let found = seg(Kind::Intro, 60.0, 150.0, Source::VisualFingerprint, Confidence::Medium);
        let m = merge(&[music, found], d);
        assert_eq!((m[0].source, m[0].start, m[0].end, m[0].confidence), (Source::VisualFingerprint, 60.0, 150.0, Confidence::High));
    }

    #[test]
    fn online_intros_need_an_intros_shape() {
        let fits = |a: f64, b: f64, d: f64| online_intro_fits(&seg(Kind::Intro, a, b, Source::SkipDb, Confidence::High), d);
        assert!(fits(0.0, 15.0, 2700.0) && fits(60.0, 240.0, 2700.0) && fits(1200.0, 1290.0, 2700.0));
        assert!(!fits(0.0, 14.0, 2700.0), "too short");
        assert!(!fits(60.0, 241.0, 2700.0), "too long");
        assert!(!fits(1300.0, 1390.0, 2700.0), "reaches into the second half");
        assert!(!fits(60.0, 150.0, 200.0), "longer than this file allows");
    }

    /// Real cases (Game of Thrones): the opening came as "Özet" from one
    /// source and as intro from the others.
    #[test]
    fn one_stretch_has_one_name() {
        use Confidence::{High, Medium};
        for (intro, recap) in [((5.56, 114.6), (0.0, 103.8)), ((6.0, 105.0), (0.0, 82.5)), ((0.0, 110.2), (17.0, 107.0)), ((4.3, 48.4), (0.079, 51.6))] {
            for (ci, cr, want) in [(High, High, Kind::Intro), (High, Medium, Kind::Intro), (Medium, Medium, Kind::Intro), (Medium, High, Kind::Recap)] {
                let m = merge(&[seg(Kind::Intro, intro.0, intro.1, Source::IntroDb, ci), seg(Kind::Recap, recap.0, recap.1, Source::SkipDb, cr)], 3300.0);
                assert_eq!(m.iter().map(|s| s.kind).collect::<Vec<_>>(), [want], "{intro:?} {recap:?} {ci:?} {cr:?}");
            }
        }
    }

    #[test]
    fn a_recap_before_the_intro_stays_and_does_not_reach_into_it() {
        use Confidence::{High, Medium};
        // Separate: untouched.
        let m = merge(&[seg(Kind::Recap, 0.0, 24.1, Source::SkipDb, High), seg(Kind::Intro, 195.8, 302.5, Source::IntroDb, High)], 3300.0);
        assert_eq!(m.len(), 2);
        // "Recap" that also covers the opening is cut at the intro.
        let m = merge(&[seg(Kind::Recap, 0.0, 160.0, Source::SkipDb, High), seg(Kind::Intro, 90.0, 160.0, Source::IntroDb, High)], 3300.0);
        assert_eq!(m.iter().map(|s| (s.kind, s.start, s.end)).collect::<Vec<_>>(), [(Kind::Intro, 90.0, 160.0), (Kind::Recap, 0.0, 90.0)]);
        // An unsure intro never moves a sure recap, and the other way round.
        let m = merge(&[seg(Kind::Recap, 0.0, 60.0, Source::SkipDb, High), seg(Kind::Intro, 40.0, 140.0, Source::IntroDb, Medium)], 3300.0);
        assert_eq!(m.iter().map(|s| (s.kind, s.start, s.end, s.confidence)).collect::<Vec<_>>(), [(Kind::Intro, 60.0, 140.0, Medium), (Kind::Recap, 0.0, 60.0, High)]);
    }

    /// The other name arriving after the skip must not skip or offer again.
    #[test]
    fn a_late_second_name_never_skips_twice() {
        let mut f = Flow::new(vec![seg(Kind::Intro, 5.0, 105.0, Source::IntroDb, Confidence::High)], 3300.0, cfg());
        assert_eq!(run(&mut f, 0.0, 60.0).1 .1, Cmd::Seek(105.0));
        f.set_segments(vec![seg(Kind::Recap, 0.0, 118.0, Source::SkipDb, Confidence::High)], 3300.0);
        let (_, last) = run(&mut f, 105.0, 118.0);
        assert_eq!(last, (View::Hidden, Cmd::None));
        // A real intro after a skipped recap still works.
        let mut f = Flow::new(vec![seg(Kind::Recap, 0.0, 60.0, Source::SkipDb, Confidence::High), seg(Kind::Intro, 60.0, 150.0, Source::SkipDb, Confidence::High)], 3300.0, cfg());
        assert_eq!(run(&mut f, 0.0, 30.0).1 .1, Cmd::Seek(60.0));
        assert_eq!(run(&mut f, 60.0, 90.0).1 .1, Cmd::Seek(150.0));
    }

    /// A fingerprint that caught only the first half of the opening does not
    /// make the skip land in the middle of it when two databases agree.
    #[test]
    fn a_partial_fingerprint_does_not_shorten_an_agreed_intro() {
        for src in [Source::Fingerprint, Source::Learned] {
            let m = merge(
                &[
                    seg(Kind::Intro, 4.3, 48.4, src, Confidence::High),
                    seg(Kind::Intro, 6.0, 109.0, Source::IntroDb, Confidence::Medium),
                    seg(Kind::Intro, 5.5, 108.0, Source::TheIntroDb, Confidence::Medium),
                ],
                3300.0,
            );
            assert_eq!((m[0].start, m[0].end, m[0].confidence), (6.0, 109.0, Confidence::High), "{src:?}");
        }
        // One database alone proves nothing: the earlier end, as a button.
        let m = merge(&[seg(Kind::Intro, 4.3, 48.4, Source::Fingerprint, Confidence::High), seg(Kind::Intro, 6.0, 109.0, Source::IntroDb, Confidence::Medium)], 3300.0);
        assert_eq!(m[0].end, 48.4);
    }

    #[test]
    fn auto_skip_waits_for_a_reachable_target_never_half_skips() {
        let mut f = Flow::new(vec![seg(Kind::Intro, 60.0, 150.0, Source::SkipDb, Confidence::High)], 1400.0, cfg());
        // Countdown ends at 65; the target 150 is not buffered: hold as a button.
        let mut cached_to = 100.0;
        let mut last = (View::Hidden, Cmd::None);
        for i in 600..=800 {
            let t = f64::from(i) / 10.0;
            let reach = |x: f64| x <= cached_to;
            last = f.on_time_reach(t, &reach);
            assert_eq!(last.1, Cmd::None, "no seek before the target is buffered (t={t})");
        }
        assert!(matches!(last.0, View::Skip { secs: None, .. }), "a button, not a countdown at 0");
        // The buffer reaches the target: the skip goes to its real end.
        cached_to = 200.0;
        let reach = |x: f64| x <= cached_to;
        assert_eq!(f.on_time_reach(80.1, &reach).1, Cmd::Seek(150.0));
        // A refused skip leaves nothing to undo.
        let mut g = Flow::new(vec![seg(Kind::Intro, 60.0, 150.0, Source::SkipDb, Confidence::Medium)], 1400.0, cfg());
        let _ = g.on_time(61.0);
        assert_eq!(g.skip_now(61.0, &|_| true), Manual::Go(Cmd::Seek(150.0)));
        g.refused();
        assert!(!matches!(g.on_time(61.1).0, View::Undo));
    }

    /// 5.1: a manual press on a buffer-only stream whose target is not
    /// buffered does not fire: it reports the target, keeps the button, and
    /// never restarts a countdown (the old path fired, then `refused` dropped
    /// the armed state and a fresh 5 s countdown began).
    #[test]
    fn manual_skip_to_unbuffered_target_reports_and_keeps_state() {
        let mut f = Flow::new(vec![seg(Kind::Intro, 60.0, 150.0, Source::SkipDb, Confidence::Medium)], 1400.0, cfg());
        let no = |x: f64| x <= 100.0;
        assert!(matches!(f.on_time_reach(61.0, &no).0, View::Skip { secs: None, .. }));
        assert_eq!(f.skip_now(61.5, &no), Manual::Unreachable(150.0));
        let v = f.on_time_reach(62.0, &no);
        assert_eq!(v.1, Cmd::None);
        assert!(matches!(v.0, View::Skip { secs: None, .. }), "still a manual button, no new countdown: {v:?}");
        // Reachable later: the press works.
        assert_eq!(f.skip_now(70.0, &|_| true), Manual::Go(Cmd::Seek(150.0)));

        // Auto skip refused at exec (race): stays armed past its deadline,
        // holds as a button, fires once reachable — no second countdown.
        let mut a = Flow::new(vec![seg(Kind::Intro, 60.0, 150.0, Source::SkipDb, Confidence::High)], 1400.0, cfg());
        let mut fired = None;
        for i in 600..=700 {
            let t = f64::from(i) / 10.0;
            if let (_, Cmd::Seek(x)) = a.on_time_reach(t, &|_| true) {
                fired = Some((t, x));
                break;
            }
        }
        let (t0, _) = fired.expect("auto skip fired");
        a.refused();
        let v = a.on_time_reach(t0 + 0.1, &no);
        assert_eq!(v, (View::Skip { kind: Kind::Intro, secs: None, frac: 1.0 }, Cmd::None));
        assert_eq!(a.on_time_reach(t0 + 0.2, &|_| true).1, Cmd::Seek(150.0));
    }

    /// 5.4: `f32` UI time and the last half second of the segment still skip.
    #[test]
    fn manual_skip_tolerates_f32_clock_and_segment_tail() {
        let mut f = Flow::new(vec![seg(Kind::Intro, 60.1, 150.0, Source::SkipDb, Confidence::Medium)], 1400.0, cfg());
        let t32 = f64::from(60.1_f32 - 0.000_01);
        assert!(t32 < 60.1);
        assert_eq!(f.skip_now(t32, &|_| true), Manual::Go(Cmd::Seek(150.0)));
        let mut g = Flow::new(vec![seg(Kind::Intro, 60.0, 150.0, Source::SkipDb, Confidence::Medium)], 1400.0, cfg());
        let _ = g.on_time(149.0);
        assert_eq!(g.skip_now(149.7, &|_| true), Manual::Go(Cmd::Seek(150.0)));
        assert_eq!(g.skip_now(151.0, &|_| true), Manual::Nothing);
    }

    #[test]
    fn implausible_segments_are_dropped() {
        let d = 1400.0;
        assert!(plausible(&seg(Kind::Intro, 60.0, 150.0, Source::SkipDb, Confidence::High), d));
        assert!(!plausible(&seg(Kind::Intro, 900.0, 990.0, Source::SkipDb, Confidence::High), d), "intro in the second half");
        assert!(!plausible(&seg(Kind::Intro, 10.0, 11.0, Source::SkipDb, Confidence::High), d), "too short");
        assert!(!plausible(&seg(Kind::Outro, 1300.0, 1500.0, Source::SkipDb, Confidence::High), d), "past the end: wrong version");
        assert!(!plausible(&seg(Kind::Outro, 200.0, 260.0, Source::SkipDb, Confidence::High), d), "credits in the first half");
    }

    #[test]
    fn coarse_picture_never_lifts_audio_credits_to_automatic() {
        let d = 1400.0;
        let audio = seg(Kind::Outro, 1300.0, 1400.0, Source::AudioVisual, Confidence::Medium);
        let coarse = Segment { explicit_end: false, ..seg(Kind::Outro, 1301.0, 1400.0, Source::Visual, Confidence::Medium) };
        let m = merge(&[audio.clone(), coarse.clone()], d);
        assert!(!nothing_after(&m, d), "{m:?}");
        let m = merge(&[coarse, audio.clone()], d);
        assert!(!nothing_after(&m, d), "{m:?}");
        assert!(m.iter().all(|x| x.confidence < Confidence::High), "{m:?}");
        // A densely checked picture (explicit end) is independent evidence.
        let dense = seg(Kind::Outro, 1301.0, 1400.0, Source::Visual, Confidence::Medium);
        let m = merge(&[audio, dense], d);
        assert_eq!(m.iter().find(|x| x.kind == Kind::Outro).unwrap().confidence, Confidence::High);
    }

    #[test]
    fn agreement_upgrades_conflict_downgrades() {
        let d = 1400.0;
        let a = seg(Kind::Intro, 60.0, 150.0, Source::IntroDb, Confidence::Medium);
        let b = seg(Kind::Intro, 61.0, 149.0, Source::TheIntroDb, Confidence::Medium);
        let m = merge(&[a.clone(), b], d);
        assert_eq!(m[0].confidence, Confidence::High, "two sources agree");
        assert_eq!(m[0].source, Source::IntroDb, "coordinates of the higher-priority source, not an average");
        let c = seg(Kind::Intro, 200.0, 290.0, Source::TheIntroDb, Confidence::Medium);
        let m = merge(&[seg(Kind::Intro, 60.0, 150.0, Source::SkipDb, Confidence::High), c], d);
        assert_eq!(m[0].confidence, Confidence::Medium, "a credible conflict means manual only");
        // Same source twice is not independent support.
        let m = merge(&[a.clone(), Segment { start: 60.5, ..a.clone() }], d);
        assert_eq!(m[0].confidence, Confidence::Medium);
        // The user's own record always wins.
        let u = seg(Kind::Intro, 70.0, 140.0, Source::User, Confidence::High);
        let m = merge(&[seg(Kind::Intro, 60.0, 150.0, Source::SkipDb, Confidence::High), u.clone()], d);
        assert_eq!(m[0], u);
        // Two sources that agree beat a lone higher-priority one at the same
        // confidence (live GoT S1E1: SkipDB 3624 vs IntroDB 3631.5 and
        // TheIntroDB 3630.3 — the real credits start at ~3630).
        let d = 3695.0;
        let lone = seg(Kind::Outro, 3623.8, 3695.0, Source::SkipDb, Confidence::Medium);
        let i = seg(Kind::Outro, 3631.5, 3699.5, Source::IntroDb, Confidence::Medium);
        let t = Segment { explicit_end: false, ..seg(Kind::Outro, 3630.3, 3695.0, Source::TheIntroDb, Confidence::Medium) };
        let m = merge(&[lone.clone(), i, t], d);
        assert_eq!((m[0].source, m[0].start), (Source::IntroDb, 3631.5));
        assert_eq!(m[0].confidence, Confidence::High, "credits starting earlier elsewhere make advancing at 3631.5 no less safe");
        // Confidence still comes first.
        let hi = Segment { confidence: Confidence::High, ..lone };
        let i = seg(Kind::Outro, 3631.5, 3699.5, Source::IntroDb, Confidence::Medium);
        let t = seg(Kind::Outro, 3630.3, 3695.0, Source::TheIntroDb, Confidence::Medium);
        assert_eq!(merge(&[hi, i, t], d)[0].source, Source::SkipDb);
    }

    #[test]
    fn series_template_is_never_automatic_nor_support() {
        let d = 1400.0;
        let tpl = seg(Kind::Intro, 60.0, 150.0, Source::Template, Confidence::Medium);
        // Another episode's seconds alone: no button, no skip (E2).
        assert!(merge(&[tpl.clone()], d).is_empty(), "a lone template is nothing");
        // A template agreeing with one source does not make two independent sources.
        let a = seg(Kind::Intro, 61.0, 149.0, Source::IntroDb, Confidence::Medium);
        let m = merge(&[tpl.clone(), a.clone()], d);
        assert!(m.iter().all(|x| x.confidence < Confidence::High), "{m:?}");
        let m = merge(&[a.clone(), tpl.clone()], d);
        assert!(m.iter().all(|x| x.confidence < Confidence::High), "{m:?}");
        // Real evidence keeps its own bounds over the template's.
        let hi = seg(Kind::Intro, 70.0, 140.0, Source::SkipDb, Confidence::High);
        let m = merge(&[tpl, hi.clone()], d);
        assert_eq!((m[0].source, m[0].start), (Source::SkipDb, 70.0));
    }

    /// E2: the previous episode's intro at 0:10 says nothing about this
    /// episode's at 3:40 or 8:00; this file's own match wins, and a wrong
    /// online intro elsewhere keeps it from skipping on its own.
    #[test]
    fn this_episode_evidence_beats_templates_and_wrong_online_data() {
        let d = 2700.0;
        let tpl = seg(Kind::Intro, 10.0, 100.0, Source::Template, Confidence::Medium);
        for at in [10.0, 220.0, 480.0] {
            let fp = seg(Kind::Intro, at, at + 90.0, Source::Fingerprint, Confidence::High);
            let m = merge(&[tpl.clone(), fp], d);
            assert_eq!((m.len(), m[0].source, m[0].start, m[0].confidence), (1, Source::Fingerprint, at, Confidence::High), "intro at {at}");
        }
        // No intro in this episode: the template alone gives nothing.
        assert!(merge(&[tpl.clone()], d).iter().all(|s| s.kind != Kind::Intro));
        // Wrong online data (intro at 0:30) against this file's 8:00 match:
        // the match is kept, the conflict caps it to a manual button.
        let fp = seg(Kind::Intro, 480.0, 570.0, Source::Fingerprint, Confidence::High);
        let wrong = seg(Kind::Intro, 30.0, 120.0, Source::SkipDb, Confidence::Medium);
        let m = merge(&[wrong.clone(), fp.clone(), tpl.clone()], d);
        assert_eq!((m[0].source, m[0].start), (Source::Fingerprint, 480.0));
        assert_eq!(m[0].confidence, Confidence::Medium, "conflict = manual");
        // Wrong online data alone stays a button: never automatic.
        let m = merge(&[wrong], d);
        assert_eq!(m[0].confidence, Confidence::Medium);
    }

    #[test]
    fn conflicting_intro_ends_offer_no_skip() {
        let d = 1400.0;
        // Kept as a manual button (>3 s apart), at the earliest end: never automatic, never a story skip.
        let manual = |m: &[Segment], end: f64| m.iter().any(|s| s.kind == Kind::Intro && s.confidence == Confidence::Medium && s.end == end);
        let long = seg(Kind::Intro, 60.0, 150.0, Source::SkipDb, Confidence::High);
        // Neither end is backed: skipping to 120 may land inside the opening,
        // to 150 may skip story.
        let short = seg(Kind::Intro, 61.0, 120.0, Source::TheIntroDb, Confidence::Medium);
        assert!(manual(&merge(&[long.clone(), short.clone()], d), 120.0), "button only, no story skip");
        let longer = seg(Kind::Intro, 60.5, 170.0, Source::TheIntroDb, Confidence::Medium);
        assert!(manual(&merge(&[long.clone(), longer.clone()], d), 150.0));
        let mut f = Flow::new(merge(&[long.clone(), short.clone()], d), d, cfg());
        assert!(matches!(f.on_time(65.0).0, View::Skip { secs: None, .. }), "the button survives the conflict");
        assert_eq!(run(&mut f, 65.0, 119.0).1 .1, Cmd::None, "never automatic");
        // A low-confidence or implied end is no evidence.
        let weak = seg(Kind::Intro, 61.0, 120.0, Source::TheIntroDb, Confidence::Low);
        assert_eq!(merge(&[long.clone(), weak], d)[0].end, 150.0);
        let implied = Segment { explicit_end: false, ..seg(Kind::Intro, 61.0, 120.0, Source::TheIntroDb, Confidence::Medium) };
        assert_eq!(merge(&[long.clone(), implied], d)[0].end, 150.0);
        // Two independent sources against a lone, weaker one: the agreed end
        // stands; a shorter dissenter still keeps it manual.
        let agree = seg(Kind::Intro, 60.5, 149.0, Source::IntroDb, Confidence::Medium);
        let m = merge(&[long.clone(), agree.clone(), longer], d);
        assert_eq!((m[0].end, m[0].confidence), (150.0, Confidence::High));
        let m = merge(&[long, agree, short], d);
        assert_eq!((m[0].end, m[0].confidence), (150.0, Confidence::Medium));
    }

    #[test]
    fn a_far_later_credits_start_blocks_an_early_one() {
        // A database that checked this cut puts the credits minutes before
        // two others: the story in between is never skipped automatically.
        let d = 2555.0;
        let mut early = seg(Kind::Outro, 2176.9, 2552.1, Source::SkipDb, Confidence::High);
        early.duration_checked = true;
        let late = seg(Kind::Outro, 2519.0, 2552.0, Source::IntroDb, Confidence::Low);
        let m = merge(&[early.clone(), late.clone()], d);
        let o = m.iter().find(|s| s.kind == Kind::Outro).unwrap();
        assert!(o.confidence < Confidence::High, "no countdown on contested credits");
        assert!((o.start - 2176.9).abs() < 0.1, "a later start from one source is not adopted as the truth");
        // A few seconds apart from a weak source changes nothing.
        let near = seg(Kind::Outro, 2190.0, 2552.0, Source::IntroDb, Confidence::Low);
        let m = merge(&[early.clone(), near], d);
        let o = m.iter().find(|s| s.kind == Kind::Outro).unwrap();
        assert_eq!((o.start, o.confidence), (2176.9, Confidence::High));
        // The 30 s rule does not decide alone: backed credits (a second
        // source agrees) are not capped by a lone weak late start...
        let twin = seg(Kind::Outro, 2178.0, 2552.0, Source::TheIntroDb, Confidence::Medium);
        let m = merge(&[early.clone(), twin.clone(), late.clone()], d);
        assert_eq!(m[0].confidence, Confidence::High);
        // ...but a credible one (Medium) still keeps the card manual.
        let late_med = Segment { confidence: Confidence::Medium, ..late };
        assert_eq!(merge(&[early, twin, late_med], d)[0].confidence, Confidence::Medium);
    }

    #[test]
    fn nothing_after_needs_evidence() {
        let d = 1400.0;
        let o = seg(Kind::Outro, 1340.0, 1400.0, Source::SkipDb, Confidence::High);
        assert!(nothing_after(&[o.clone()], d));
        // Credits end early: a post-credits scene may follow.
        assert!(!nothing_after(&[Segment { end: 1370.0, ..o.clone() }], d));
        // An implied end proves nothing about the last minutes.
        assert!(!nothing_after(&[Segment { explicit_end: false, ..o.clone() }], d));
        // Unverified version.
        assert!(!nothing_after(&[Segment { duration_checked: false, source: Source::TheIntroDb, confidence: Confidence::Medium, ..o.clone() }], d));
        // Unverified version: independent sources agreeing (merge made it
        // High) still does not prove this file ends with the credits.
        assert!(!nothing_after(&[Segment { duration_checked: false, source: Source::IntroDb, ..o.clone() }], d));
        // The user's own mark on this file does.
        assert!(nothing_after(&[Segment { duration_checked: false, source: Source::User, ..o.clone() }], d));
        // A known post-credits scene.
        assert!(!nothing_after(&[o.clone(), seg(Kind::PostCredits, 1390.0, 1400.0, Source::IntroDb, Confidence::Medium)], d));
    }

    #[test]
    fn intro_countdown_skips_after_five_media_seconds() {
        let s = seg(Kind::Intro, 60.0, 150.0, Source::SkipDb, Confidence::High);
        let mut f = Flow::new(vec![s], 1400.0, cfg());
        assert_eq!(f.on_time(59.0).0, View::Hidden);
        assert!(matches!(f.on_time(60.2).0, View::Skip { secs: Some(5), .. }));
        assert!(matches!(run(&mut f, 60.3, 62.0).1 .0, View::Skip { secs: Some(4), .. }));
        // Paused / buffering: media time stays, so does the countdown.
        for _ in 0..10 {
            assert!(matches!(f.on_time(62.0).0, View::Skip { secs: Some(4), .. }));
        }
        let (t, r) = run(&mut f, 62.1, 66.0);
        assert_eq!(r, (View::Undo, Cmd::Seek(150.0)));
        assert!((t - 65.2).abs() < 0.05, "fired at {t}");
        // Our own seek is not a user seek; the undo chip stays a few seconds.
        assert_eq!(f.on_time(150.1).0, View::Undo);
        assert_eq!(f.on_time(150.0 + UNDO_SECS + 0.1).0, View::Hidden);
    }

    #[test]
    fn skipped_intro_never_comes_back_after_refined_bounds_or_short_landing() {
        let s = seg(Kind::Intro, 60.0, 150.0, Source::SkipDb, Confidence::High);
        let mut f = Flow::new(vec![s], 1400.0, cfg());
        let (_, r) = run(&mut f, 60.0, 66.0);
        assert_eq!(r.1, Cmd::Seek(150.0));
        // Lands a little short of the end (keyframe), then a refinement moves the end later.
        assert_eq!(f.on_time(148.6).0, View::Undo);
        f.set_segments(vec![seg(Kind::Intro, 61.0, 156.0, Source::Fingerprint, Confidence::High)], 1400.0);
        assert_eq!(f.on_time(148.7).0, View::Undo);
        assert_eq!(f.on_time(148.6 + UNDO_SECS + 0.1).0, View::Hidden, "chip goes after ~2 s");
        for i in 0..60 {
            assert_eq!(f.on_time(151.0 + f64::from(i) * 0.1).0, View::Hidden);
        }
        // The user seeks back before the intro: it is offered again.
        assert!(matches!(f.on_time(30.0).0, View::Hidden));
        assert!(matches!(f.on_time(61.5).0, View::Skip { .. }));
    }

    #[test]
    fn undo_goes_back_and_never_reskips() {
        let s = seg(Kind::Intro, 60.0, 150.0, Source::SkipDb, Confidence::High);
        let mut f = Flow::new(vec![s], 1400.0, cfg());
        let (fired, r) = run(&mut f, 60.0, 70.0);
        assert_eq!(r.1, Cmd::Seek(150.0));
        f.on_time(150.0);
        let (cmd, key) = f.undo();
        assert_eq!(cmd, Cmd::Seek(fired));
        assert!(key.is_some());
        // Playing on through the intro: no panel, no second skip.
        for t in (65..150).map(f64::from) {
            assert_eq!(f.on_time(t), (View::Hidden, Cmd::None), "t={t}");
        }
    }

    #[test]
    fn watch_and_user_seek_cancel_for_good() {
        let s = seg(Kind::Intro, 60.0, 150.0, Source::SkipDb, Confidence::High);
        let mut f = Flow::new(vec![s.clone()], 1400.0, cfg());
        f.on_time(60.0);
        f.watch(61.0);
        assert_eq!(f.on_time(61.1).0, View::Hidden);
        // A seek inside the intro brings the button back, never the countdown.
        assert!(matches!(f.on_time(100.0).0, View::Skip { secs: None, .. }));
        // Leaving and coming back: a manual button, never a countdown again.
        f.on_time(10.0);
        assert!(matches!(f.on_time(60.0).0, View::Skip { secs: None, .. }));

        let mut f = Flow::new(vec![s], 1400.0, cfg());
        f.on_time(60.0);
        assert!(matches!(f.on_time(61.0).0, View::Skip { secs: Some(_), .. }));
        // The user seeks within the intro: the countdown is cancelled.
        assert!(matches!(f.on_time(80.0).0, View::Skip { secs: None, .. }));
        assert_eq!(f.on_time(85.0).1, Cmd::None);
    }

    #[test]
    fn countdown_never_outlasts_the_segment() {
        let s = seg(Kind::Intro, 60.0, 150.0, Source::SkipDb, Confidence::High);
        let mut f = Flow::new(vec![s], 1400.0, FlowCfg { countdown: 10.0, ..cfg() });
        // Entering with 4 s left: a 3 s countdown.
        assert!(matches!(f.on_time(146.0).0, View::Skip { secs: Some(3), .. }));
        let mut f = Flow::new(vec![seg(Kind::Intro, 60.0, 150.0, Source::SkipDb, Confidence::High)], 1400.0, cfg());
        // Under two seconds of room: no countdown at all.
        assert!(matches!(f.on_time(148.0).0, View::Skip { secs: None, .. }));
    }

    #[test]
    fn medium_and_settings_mean_manual() {
        let s = seg(Kind::Intro, 60.0, 150.0, Source::IntroDb, Confidence::Medium);
        let mut f = Flow::new(vec![s], 1400.0, cfg());
        assert!(matches!(f.on_time(60.0).0, View::Skip { secs: None, .. }));
        let s = seg(Kind::Intro, 60.0, 150.0, Source::SkipDb, Confidence::High);
        let mut f = Flow::new(vec![s.clone()], 1400.0, FlowCfg { auto_intro: false, ..cfg() });
        assert!(matches!(f.on_time(60.0).0, View::Skip { secs: None, .. }));
        let mut f = Flow::new(vec![s], 1400.0, FlowCfg { first_of_season_watch: true, ..cfg() });
        assert!(matches!(f.on_time(60.0).0, View::Skip { secs: None, .. }));
    }

    #[test]
    fn outro_auto_next_only_with_evidence_and_only_once() {
        let o = seg(Kind::Outro, 1340.0, 1400.0, Source::SkipDb, Confidence::High);
        let mut f = Flow::new(vec![o.clone()], 1400.0, cfg());
        assert!(matches!(f.on_time(1340.0).0, View::Next { secs: Some(4), .. }));
        let (t, r) = run(&mut f, 1340.1, 1346.0);
        assert_eq!(r.1, Cmd::NextEpisode);
        assert!((t - 1344.0).abs() < 0.05, "4 s outro countdown, fired at {t}");
        assert!(f.advanced());
        assert_eq!(run(&mut f, 1346.0, 1399.0).1, (View::Hidden, Cmd::None), "never twice");

        // Credits that end before the file does: post-credits scene → manual.
        let mut f = Flow::new(vec![Segment { end: 1370.0, ..o.clone() }], 1400.0, cfg());
        assert!(matches!(f.on_time(1340.0).0, View::Next { secs: None, .. }));
        assert_eq!(run(&mut f, 1340.1, 1369.0).1 .1, Cmd::None);
        assert_eq!(run(&mut f, 1369.1, 1399.0).1 .0, View::Hidden, "the scene after the credits plays");

        // auto-next off, or no next episode.
        let mut f = Flow::new(vec![o.clone()], 1400.0, FlowCfg { auto_next: false, ..cfg() });
        assert!(matches!(f.on_time(1340.0).0, View::Next { secs: None, .. }));
        let mut f = Flow::new(vec![o], 1400.0, FlowCfg { has_next: false, ..cfg() });
        assert_eq!(f.on_time(1340.0).0, View::Hidden);
    }

    #[test]
    fn eof_after_auto_next_is_not_a_second_advance() {
        let o = seg(Kind::Outro, 1340.0, 1400.0, Source::SkipDb, Confidence::High);
        let mut f = Flow::new(vec![o], 1400.0, cfg());
        f.on_time(1340.0);
        assert_eq!(f.skip_now(1341.0, &|_| false), Manual::Go(Cmd::NextEpisode), "next episode needs no seek target");
        assert!(f.advanced(), "the EOF handler reads this and stays quiet");
    }

    #[test]
    fn new_data_does_not_restart_a_cancelled_countdown() {
        let s = seg(Kind::Intro, 60.0, 150.0, Source::SkipDb, Confidence::High);
        let mut f = Flow::new(vec![s.clone()], 1400.0, cfg());
        f.on_time(60.0);
        f.on_time(61.0);
        f.on_time(90.0); // user seek cancels
        f.set_segments(vec![s], 1400.0);
        assert!(matches!(f.on_time(90.2).0, View::Skip { secs: None, .. }));
    }
    /// The three live GoT S1E1 answers (duration 3695): SkipDB shifted outro
    /// 3623.8 (end filled in), IntroDB 3631.5–3699.5, TheIntroDB 3630.3–null.
    fn got_outro() -> Vec<Segment> {
        let d = 3695.0;
        let mk = |source, start: f64, end: f64, checked, explicit| Segment {
            duration: d,
            duration_checked: checked,
            explicit_end: explicit,
            ..seg(Kind::Outro, start, end, source, Confidence::Medium)
        };
        vec![
            mk(Source::SkipDb, 3623.8, 3695.0, true, false),
            mk(Source::IntroDb, 3631.5, 3699.5, false, true),
            mk(Source::TheIntroDb, 3630.3, 3695.0, false, false),
        ]
    }

    #[test]
    fn unverified_db_agreement_keeps_real_credits_manual() {
        // GoT S1: IntroDb + TheIntroDb agree (High), but neither checked this
        // cut and SkipDb (checked) starts 7.7 s off. Where the credits start
        // is known; that nothing follows them in *this* file is not.
        let d = 3695.0;
        let m = merge(&got_outro(), d);
        let o = m.iter().find(|s| s.kind == Kind::Outro).unwrap();
        assert_eq!((o.source, o.start, o.confidence), (Source::IntroDb, 3631.5, Confidence::High));
        assert!(!o.duration_checked);
        assert!(!nothing_after(&m, d));
        let mut f = Flow::new(m, d, cfg());
        assert_eq!(f.on_time(3631.0).0, View::Hidden);
        assert!(matches!(f.on_time(3631.5).0, View::Next { secs: None, .. }), "a button, no countdown");
        assert!(f.manual_reason(3631.6).is_some());
        assert_eq!(run(&mut f, 3631.6, 3694.0).1 .1, Cmd::None, "never advances by itself");
        assert!(!f.advanced());
    }

    #[test]
    fn credits_starting_later_elsewhere_keep_the_card_manual() {
        let d = 3695.0;
        let mut c = got_outro();
        c.push(Segment { duration: d, ..seg(Kind::Outro, 3660.0, 3695.0, Source::AniSkip, Confidence::Medium) });
        let m = merge(&c, d);
        assert_eq!(m[0].confidence, Confidence::Medium);
        let mut f = Flow::new(m, d, cfg());
        assert!(matches!(f.on_time(3631.5).0, View::Next { secs: None, .. }));
        assert!(f.manual_reason(3632.0).is_some());
        assert_eq!(run(&mut f, 3631.6, 3694.0).1 .1, Cmd::None);
    }

    #[test]
    fn lone_unverified_credits_say_why_they_are_manual() {
        let d = 3695.0;
        let lone = vec![got_outro()[1].clone()];
        let m = merge(&lone, d);
        let mut f = Flow::new(m, d, cfg());
        assert!(matches!(f.on_time(3631.5).0, View::Next { secs: None, .. }));
        assert!(f.manual_reason(3632.0).unwrap().contains("güven"));
        // High but the credits end before the file does.
        let o = Segment { end: 3660.0, ..seg(Kind::Outro, 3600.0, 3660.0, Source::SkipDb, Confidence::High) };
        let f = Flow::new(vec![o], d, cfg());
        assert!(f.manual_reason(3610.0).unwrap().contains("sahne"));
    }

    #[test]
    fn conflicting_intro_ends_are_never_automatic() {
        // Live GoT S1E1: SkipDB 443.6–457.2 (shifted), TheIntroDB 446.15–545.2.
        let d = 3695.0;
        let a = Segment { duration: d, ..seg(Kind::Intro, 443.6, 457.2, Source::SkipDb, Confidence::Medium) };
        let b = Segment { duration: d, duration_checked: false, ..seg(Kind::Intro, 446.15, 545.184, Source::TheIntroDb, Confidence::Medium) };
        let m = merge(&[a.clone(), b.clone()], d);
        assert_eq!((m.len(), m[0].confidence, m[0].end), (1, Confidence::Medium, 457.2), "neither end is confirmed: a button, not an automatic jump");
        let mut f = Flow::new(m, d, cfg());
        assert!(matches!(f.on_time(447.0).0, View::Skip { secs: None, .. }));
        assert_eq!(run(&mut f, 447.0, 457.0).1 .1, Cmd::None);
        // Still unsettled when one of them is High.
        let hi = Segment { confidence: Confidence::High, ..b };
        assert_eq!(merge(&[hi, a], d)[0].confidence, Confidence::Medium);
    }

    #[test]
    fn outro_countdown_holds_on_pause_and_cancels_on_seek() {
        let o = seg(Kind::Outro, 1340.0, 1400.0, Source::SkipDb, Confidence::High);
        let mut f = Flow::new(vec![o.clone()], 1400.0, FlowCfg { countdown: 10.0, ..cfg() });
        assert!(matches!(f.on_time(1340.0).0, View::Next { secs: Some(4), .. }), "the intro setting does not apply");
        run(&mut f, 1340.1, 1342.0);
        for _ in 0..30 {
            assert_eq!(f.on_time(1342.0).1, Cmd::None, "paused/buffering");
        }
        let (t, r) = run(&mut f, 1342.1, 1350.0);
        assert_eq!(r.1, Cmd::NextEpisode);
        assert!((t - 1344.0).abs() < 0.05);
        // A seek inside the credits cancels for good; the card stays manual.
        let mut f = Flow::new(vec![o], 1400.0, cfg());
        run(&mut f, 1340.0, 1341.0);
        assert!(matches!(f.on_time(1360.0).0, View::Next { secs: None, .. }));
        assert_eq!(run(&mut f, 1360.1, 1399.0).1 .1, Cmd::None);
        assert_eq!(f.manual_reason(1370.0), Some("kullanıcı iptal etti"));
    }
}
