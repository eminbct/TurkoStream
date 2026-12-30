//! Universal media identity: the clean work name, season, episode and year of
//! whatever a plugin calls an item, so Audio Fusion, SmartSkip and the
//! subtitle search ask about the work and not about a release label.
//!
//! Plugins differ: some give one card per season ("Game of Thrones (2011)
//! Season 1 1080p WEB-DL") with episodes named "Episode 2 - 1.2GB" and no
//! numbers, others tag titles with "[Dual Audio]" or "S01-S08". The rules here
//! are generic (no plugin or title names) and pure, so they are unit-tested.

/// Clean identity of a series/film title.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Title {
    /// Work name without release labels ("Game of Thrones").
    pub name: String,
    /// The one season the title is about ("Season 2", "S02", "2. Sezon");
    /// `None` for ranges ("S01-S08", "Season 1-8") or none at all.
    pub season: Option<i64>,
    pub year: Option<i32>,
}

/// Canonical identity of one episode (or a film: no season/episode).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Canonical {
    pub title: String,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub year: Option<i32>,
}

/// Release words that never belong to a work's name; a title is cut at the
/// first one after its first word ("Web Therapy" keeps its first word).
const TAGS: &[&str] = &[
    "1080p", "720p", "480p", "360p", "2160p", "4k", "uhd", "fhd", "hd", "hdr", "hdr10", "dv", "sdr", "10bit", "8bit", "dual", "multi", "audio", "web",
    "webdl", "web-dl", "webrip", "bluray", "blu-ray", "brrip", "bdrip", "hdrip", "dvdrip", "hdtv", "x264", "x265", "h264", "h265", "hevc", "avc", "aac",
    "ddp", "dd5", "atmos", "esub", "esubs", "msubs", "complete", "season", "seasons", "sezon", "series", "hindi", "english", "eng", "tamil",
    "telugu", "org", "amzn", "nf", "dsnp", "hmax", "remux", "proper", "repack", "izle", "dublaj", "altyazılı", "altyazili",
];

fn is_year(t: &str) -> Option<i32> {
    (t.len() == 4).then(|| t.parse::<i32>().ok()).flatten().filter(|y| (1900..=2100).contains(y))
}

fn num(t: &str) -> Option<i64> {
    (!t.is_empty() && t.len() <= 4 && t.bytes().all(|b| b.is_ascii_digit())).then(|| t.parse().ok()).flatten()
}

/// `s02` → 2; `s01-s08` / `s01-08` → range (`None` season, still a label).
fn season_token(t: &str) -> Option<Option<i64>> {
    let rest = t.strip_prefix('s')?;
    if let Some((a, b)) = rest.split_once('-') {
        let b = b.strip_prefix('s').unwrap_or(b);
        return (num(a).is_some() && num(b).is_some()).then_some(None);
    }
    num(rest).map(Some)
}

/// `s01e02` / `1x02` → (season, episode).
fn se_token(t: &str) -> Option<(i64, i64)> {
    if let Some(rest) = t.strip_prefix('s') {
        let (a, b) = rest.split_once('e')?;
        let b = b.split(|c: char| !c.is_ascii_digit()).next().unwrap_or("");
        return Some((num(a)?, num(b)?));
    }
    let (a, b) = t.split_once('x')?;
    Some((num(a)?, num(b)?))
}

/// Lowercased words (letters/digits and `-`), separators split out.
fn words(s: &str) -> Vec<String> {
    s.split(|c: char| !(c.is_alphanumeric() || c == '-' || c == '.'))
        .map(|w| w.trim_matches('-').trim_start_matches('.').to_lowercase())
        .filter(|w| !w.is_empty())
        .collect()
}

/// A number word "1." / "1" ahead of "sezon"/"bölüm" ("2. Sezon").
fn lead_num(w: &str) -> Option<i64> {
    num(w.trim_end_matches('.'))
}

/// The clean identity of a series/film title.
pub fn parse_title(raw: &str) -> Title {
    let mut year = None;
    let mut season: Option<i64> = None;
    let mut ranged = false;
    // Bracketed groups are labels; one holding a year gives the year.
    let mut kept = String::with_capacity(raw.len());
    let mut depth = 0u32;
    let mut group = String::new();
    for c in raw.chars() {
        match c {
            '(' | '[' | '{' => {
                depth += 1;
                group.clear();
            }
            ')' | ']' | '}' if depth > 0 => {
                depth -= 1;
                for w in words(&group) {
                    if year.is_none() {
                        year = is_year(&w);
                    }
                }
                kept.push(' ');
            }
            c if depth > 0 => group.push(c),
            c => kept.push(c),
        }
    }
    // Original-cased words, split like `words`, to rebuild the name.
    let orig: Vec<&str> = kept.split_whitespace().collect();
    let low: Vec<String> = orig.iter().map(|w| w.to_lowercase()).collect();
    let bare = |w: &str| w.trim_matches(|c: char| !c.is_alphanumeric()).to_string();
    let mut cut = orig.len();
    for i in 1..low.len() {
        let w = bare(&low[i]);
        let next = low.get(i + 1).map(|n| bare(n)).unwrap_or_default();
        let next_is_label = TAGS.contains(&next.as_str()) || season_token(&next).is_some() || se_token(&next).is_some();
        let hit = if matches!(w.as_str(), "season" | "sezon") {
            // "Season 1", "Season 1-8", or "2. Sezon" (number before).
            if let Some(n) = num(&next) {
                season = Some(n);
            } else if next.split_once('-').is_some_and(|(a, b)| num(a).is_some() && num(b).is_some()) {
                ranged = true;
            } else if let Some(n) = lead_num(&low[i - 1]) {
                season = Some(n);
                cut = cut.min(i - 1);
            }
            true
        } else if let Some(s) = season_token(&w) {
            match s {
                Some(n) => season = season.or(Some(n)),
                None => ranged = true,
            }
            true
        } else if let Some((s, _)) = se_token(&w) {
            season = season.or(Some(s));
            true
        } else if let Some(y) = is_year(&w) {
            // A bare year only ends the name when labels follow it
            // ("Dune 2021 1080p"), never "Blade Runner 2049".
            if next_is_label || next.is_empty() && i + 1 < low.len() {
                year = year.or(Some(y));
                true
            } else {
                false
            }
        } else {
            TAGS.contains(&w.as_str())
        };
        if hit {
            cut = cut.min(i);
            break;
        }
    }
    // Labels after the cut still say the season/year ("… Season 2 (2019)").
    for (i, w) in low.iter().enumerate().skip(cut) {
        let w = bare(w);
        if year.is_none() {
            year = is_year(&w);
        }
        if season.is_none() && !ranged {
            if matches!(w.as_str(), "season" | "sezon") {
                season = low.get(i + 1).and_then(|n| num(&bare(n)));
            } else if let Some(Some(n)) = season_token(&w) {
                season = Some(n);
            }
        }
    }
    if ranged {
        season = None;
    }
    let name = orig[..cut].join(" ");
    let name = name.trim_matches(|c: char| c.is_whitespace() || matches!(c, '-' | ':' | '|' | '–' | '—' | ',' | '.' | '_')).to_string();
    let name = if name.is_empty() { raw.trim().to_string() } else { name };
    Title { name, season: season.filter(|s| *s >= 0 && *s < 1000), year }
}

/// (season, episode) an episode's own name states: `S01E02`, `1x02`,
/// `Episode 2`, `Ep 02`, `Ep.2`, `E02`, `Bölüm 2`, `2. Bölüm`, and a
/// `Season 3` / `3. Sezon` alongside.
pub fn episode_numbers(name: &str) -> (Option<i64>, Option<i64>) {
    let w = words(name);
    let mut season = None;
    let mut ep = None;
    for (i, t) in w.iter().enumerate() {
        let next = w.get(i + 1).map(String::as_str).unwrap_or("");
        let prev = i.checked_sub(1).map(|p| w[p].as_str()).unwrap_or("");
        if let Some((s, e)) = se_token(t) {
            return (Some(s), Some(e));
        }
        let n = |w: &str| num(w.trim_end_matches('.'));
        // "2. Bölüm" / "3. Sezon": a dotted number before the word wins.
        let lead = (prev.ends_with('.')).then(|| n(prev)).flatten();
        match t.trim_end_matches('.') {
            "episode" | "ep" | "eps" | "bölüm" | "bolum" | "part" if ep.is_none() => {
                ep = if matches!(t.trim_end_matches('.'), "bölüm" | "bolum") { lead.or_else(|| n(next)) } else { n(next) };
            }
            "season" | "sezon" if season.is_none() => {
                season = if t.starts_with("sezon") { lead.or_else(|| n(next)) } else { n(next) };
            }
            _ => {
                // "ep02", "ep.7", "e02", "episode02"
                for p in ["episode", "ep", "e"] {
                    if ep.is_none() {
                        if let Some(v) = t.strip_prefix(p).and_then(|r| n(r.trim_start_matches('.'))) {
                            ep = Some(v);
                        }
                    }
                }
            }
        }
    }
    (season, ep)
}

/// The episode's canonical identity. Provider numbers win; a missing (`None`
/// or 0) one comes from the episode's name, then the series title's season,
/// then the 1-based position in the list.
pub fn canonical_identity(series_title: &str, year: Option<i32>, season: Option<i64>, episode: Option<i64>, ep_name: &str, position: Option<usize>) -> Canonical {
    let t = parse_title(series_title);
    let (ns, ne) = episode_numbers(ep_name);
    let season = season.filter(|s| *s > 0).or(ns).or(t.season).or(position.map(|_| 1));
    let episode = episode.filter(|e| *e > 0).or(ne).or(position.map(|p| p as i64 + 1));
    Canonical { title: t.name, season, episode, year: year.or(t.year) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_card_titles_give_the_work() {
        let t = parse_title("Game of Thrones (2011) Season 1 1080p WEB-DL");
        assert_eq!(t, Title { name: "Game of Thrones".into(), season: Some(1), year: Some(2011) });
        assert_eq!(parse_title("Game of Thrones (2011) Season 1-8 1080p Dual Audio WEB-DL").season, None);
        assert_eq!(parse_title("Game of Thrones S01-S08 720p").season, None);
        let t = parse_title("Breaking Bad S02 Complete [Hindi-English] 720p");
        assert_eq!((t.name.as_str(), t.season), ("Breaking Bad", Some(2)));
        let t = parse_title("Dark 2. Sezon");
        assert_eq!((t.name.as_str(), t.season), ("Dark", Some(2)));
        let t = parse_title("The Office: Season 3 [4K] {WEB-DL}");
        assert_eq!((t.name.as_str(), t.season, t.year), ("The Office", Some(3), None));
        assert_eq!(parse_title("Dune 2021 1080p BluRay").name, "Dune");
        assert_eq!(parse_title("Dune 2021 1080p BluRay").year, Some(2021));
    }

    #[test]
    fn plain_titles_are_left_alone() {
        assert_eq!(parse_title("Blade Runner 2049"), Title { name: "Blade Runner 2049".into(), season: None, year: None });
        assert_eq!(parse_title("1917").name, "1917");
        assert_eq!(parse_title("Web Therapy").name, "Web Therapy");
        assert_eq!(parse_title("Mission: Impossible").name, "Mission: Impossible");
        assert_eq!(parse_title("Kırmızı Oda").name, "Kırmızı Oda");
    }

    #[test]
    fn episode_names_give_numbers() {
        assert_eq!(episode_numbers("Episode 2 - 1.2GB"), (None, Some(2)));
        assert_eq!(episode_numbers("S01E02 - Pilot"), (Some(1), Some(2)));
        assert_eq!(episode_numbers("1x02"), (Some(1), Some(2)));
        assert_eq!(episode_numbers("Ep 02"), (None, Some(2)));
        assert_eq!(episode_numbers("Ep.7 [720p]"), (None, Some(7)));
        assert_eq!(episode_numbers("E05"), (None, Some(5)));
        assert_eq!(episode_numbers("Bölüm 2"), (None, Some(2)));
        assert_eq!(episode_numbers("3. Sezon 4. Bölüm"), (Some(3), Some(4)));
        assert_eq!(episode_numbers("The Kingsroad"), (None, None));
        assert_eq!(episode_numbers("1080p 1.2GB"), (None, None));
    }

    #[test]
    fn season_card_episode_gets_canonical_identity() {
        let c = canonical_identity("Game of Thrones (2011) Season 1 1080p WEB-DL", None, None, None, "Episode 2 - 1.2GB", None);
        assert_eq!(c, Canonical { title: "Game of Thrones".into(), season: Some(1), episode: Some(2), year: Some(2011) });
        // Zero = unknown; position fills last.
        let c = canonical_identity("Show Season 3 720p", None, Some(0), Some(0), "1.4GB", Some(4));
        assert_eq!((c.season, c.episode), (Some(3), Some(5)));
        // Provider numbers win.
        let c = canonical_identity("Show", Some(2020), Some(2), Some(7), "Episode 1", Some(0));
        assert_eq!((c.season, c.episode, c.year), (Some(2), Some(7), Some(2020)));
        // A film: nothing invented.
        let c = canonical_identity("Dune (2021) 1080p", None, None, None, "", None);
        assert_eq!((c.title.as_str(), c.season, c.episode, c.year), ("Dune", None, None, Some(2021)));
    }
}
