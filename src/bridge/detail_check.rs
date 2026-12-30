//! Guards the detail page against a provider answering for a different title.
//!
//! A plugin's `load(url)` is trusted to describe the page it was asked about.
//! Some do not: Dizilla's follows the first `/dizi/…` link on the page, which on
//! a series page is a "similar series" card, so "Dark" came back as "Black
//! Mirror". The bridge cannot fix the plugin, but it can refuse to show the
//! wrong content as if it were right.

/// Words providers append to titles that carry no identity.
const NOISE: &[&str] = &[
    "izle", "full", "hd", "fullhd", "dizi", "film", "filmi", "turkce", "dublaj", "altyazili", "sezon", "bolum", "online", "the", "a", "an",
    // Release labels (MoviesDrive and similar): "… 1080p Dual Audio WEB-DL".
    "tr", "sub", "dub", "1080p", "720p", "480p", "2160p", "4k", "dual", "audio", "web", "dl", "webdl", "webrip", "bluray", "hdrip", "season",
    "complete", "altyazi", "turkish", "hindi", "eng",
];

/// Where a release label starts its tail: "Game of Thrones (2011) Season 1-8
/// 1080p …" keeps "Game of Thrones". Never at the first word ("Web Therapy").
const TAIL: &[&str] = &[
    "season", "sezon", "complete", "1080p", "720p", "480p", "2160p", "4k", "dual", "webdl", "webrip", "bluray", "brrip", "hdrip", "x264", "x265", "hevc",
];

/// `s01`, `s01e02`, `1x02`: an episode/season label, not a title word.
fn is_episode_label(t: &str) -> bool {
    let b = t.as_bytes();
    let digits = |s: &[u8]| !s.is_empty() && s.iter().all(u8::is_ascii_digit);
    if let Some(rest) = t.strip_prefix('s') {
        let (a, e) = rest.split_once('e').unwrap_or((rest, "1"));
        return digits(a.as_bytes()) && digits(e.as_bytes());
    }
    b.iter().position(|&c| c == b'x').is_some_and(|i| digits(&b[..i]) && digits(&b[i + 1..]))
}

fn fold(c: char) -> char {
    match c {
        'ı' | 'İ' | 'I' => 'i',
        'ş' | 'Ş' => 's',
        'ğ' | 'Ğ' => 'g',
        'ü' | 'Ü' => 'u',
        'ö' | 'Ö' => 'o',
        'ç' | 'Ç' => 'c',
        c => c.to_lowercase().next().unwrap_or(c),
    }
}

fn is_year(t: &str) -> bool {
    t.len() == 4 && matches!(t.parse::<u32>(), Ok(1900..=2100))
}

/// Identity tokens of a title: folded, punctuation split, a release-label
/// tail (a year or a label after the first word) cut, noise and years dropped.
fn tokens(title: &str) -> Vec<String> {
    let folded: String = title.chars().map(|c| if c.is_alphanumeric() { fold(c) } else { ' ' }).collect();
    let raw: Vec<&str> = folded.split_whitespace().collect();
    let cut = raw.iter().enumerate().skip(1).find(|(_, t)| TAIL.contains(t) || is_year(t) || is_episode_label(t)).map_or(raw.len(), |(i, _)| i);
    let mut head = &raw[..cut];
    // "Dark 1. Sezon": the season's number goes with its label.
    if cut < raw.len() && matches!(raw[cut], "season" | "sezon") {
        while head.len() > 1 && head[head.len() - 1].bytes().all(|b| b.is_ascii_digit()) {
            head = &head[..head.len() - 1];
        }
    }
    head.iter().filter(|t| !NOISE.contains(t) && !is_year(t)).map(|t| (*t).to_string()).collect()
}

/// The year a release title carries ("… (2011) Season 1-8 …"), if any.
pub fn title_year(title: &str) -> Option<i64> {
    let folded: String = title.chars().map(|c| if c.is_alphanumeric() { c } else { ' ' }).collect();
    folded.split_whitespace().skip(1).find(|t| is_year(t)).and_then(|t| t.parse().ok())
}

/// Whether two token lists match directly or after concatenating tokens
/// (compacted form, e.g. "Spider-Man" == "Spiderman" == "Spider Man").
fn tokens_eq(a: &[String], b: &[String]) -> bool {
    if a == b {
        return true;
    }
    if a.is_empty() || b.is_empty() {
        return false;
    }
    a.concat() == b.concat()
}

/// The parts of a two-language title ("Original - Local", "Original | Local",
/// "Original / Local", or "Title (Türkçe Ad)"). `colon` also splits
/// "Original: Local"; only a candidate title is split that way, never the
/// query ("Spider-Man: Brand New Day" must not shrink to "Spider-Man").
fn parts(title: &str, colon: bool) -> Vec<Vec<String>> {
    let mut out = vec![tokens(title)];
    let seps: &[&str] = if colon { &[":", " - ", " | ", " / "] } else { &[" - ", " | ", " / "] };
    for &sep in seps {
        if let Some((a, b)) = title.split_once(sep) {
            out.push(tokens(a));
            out.push(tokens(b));
        }
    }
    let mut offset = 0;
    while let Some(open_rel) = title[offset..].find('(') {
        let open = offset + open_rel;
        let Some(close_rel) = title[open + 1..].find(')') else { break };
        let close = open + 1 + close_rel;
        let inner = tokens(&title[open + 1..close]);
        if !inner.is_empty() {
            let outside = format!("{} {}", &title[..open], &title[close + 1..]);
            out.push(tokens(&outside));
            out.push(inner);
        }
        offset = close + 1;
    }
    out.retain(|t| !t.is_empty());
    out
}

/// Whether one title is the other's half in a two-language title
/// ("Game of Thrones: Taht Oyunları", "Title (Türkçe Ad)"). `a` is the query,
/// `b` the candidate. Only with independent evidence (`verified`: same year or
/// agreeing ids): "The Boys: Diabolical" is a different show with the same prefix.
pub fn bilingual_match(a: &str, b: &str, verified: bool) -> bool {
    if !verified {
        return false;
    }
    let (pa, pb) = (parts(a, false), parts(b, true));
    pa.iter().any(|x| pb.iter().any(|y| tokens_eq(x, y)))
}

/// [`detail_matches`], or a two-language title verified by year/ids.
pub fn detail_matches_verified(req_url: &str, req_title: &str, resp_url: &str, resp_name: &str, verified: bool) -> bool {
    detail_matches(req_url, req_title, resp_url, resp_name) || (!resp_name.trim().is_empty() && bilingual_match(req_title, resp_name, verified))
}

/// Host-less, scheme-less, query-less URL for comparison.
fn norm_url(u: &str) -> String {
    let u = u.trim().to_lowercase();
    let u = u.split(['?', '#']).next().unwrap_or("");
    let u = u.split_once("://").map_or(u, |(_, r)| r);
    let u = u.strip_prefix("www.").unwrap_or(u);
    u.trim_end_matches('/').to_string()
}

fn slug(u: &str) -> String {
    let n = norm_url(u);
    let last = n.rsplit('/').next().unwrap_or("");
    let last = last.rsplit_once('.').map_or(last, |(a, _)| a);
    let toks = tokens(&last.replace(['-', '_'], " "));
    toks.join("-")
}

/// Whether the provider's answer describes what was asked for.
///
/// URL identity wins (same page, or same slug); otherwise the titles must agree
/// once noise words and years are removed. Containment is deliberately not
/// enough: "The Boys" and "The Boys: Diabolical" are different shows. Nothing
/// to compare (no response url and no name) counts as a match, since there is
/// no evidence of a mix-up.
pub fn detail_matches(req_url: &str, req_title: &str, resp_url: &str, resp_name: &str) -> bool {
    if !resp_url.trim().is_empty() {
        let (a, b) = (norm_url(req_url), norm_url(resp_url));
        if a == b {
            return true;
        }
        let (sa, sb) = (slug(req_url), slug(resp_url));
        if !sa.is_empty() && sa == sb {
            return true;
        }
    }
    if resp_name.trim().is_empty() {
        return resp_url.trim().is_empty();
    }
    let (ta, tb) = (tokens(req_title), tokens(resp_name));
    if ta.is_empty() || tb.is_empty() {
        return ta.is_empty() && tb.is_empty();
    }
    tokens_eq(&ta, &tb)
}

#[cfg(test)]
mod tests {
    use super::detail_matches;

    #[test]
    fn same_url_is_a_match_even_with_localised_title() {
        assert!(detail_matches("https://x.tv/dizi/dark-izle", "Dark", "https://x.tv/dizi/dark-izle/", "Karanlık"));
        assert!(detail_matches("https://x.tv/dizi/dark-izle", "Dark", "http://www.x.tv/dizi/dark?x=1", "Dark"));
    }

    #[test]
    fn dizilla_mixups_are_rejected() {
        // Observed with the real plugin: the page was right, the followed link was not.
        assert!(!detail_matches("https://dizilla.to/dizi/dark-izle", "Dark", "https://dizilla.to/dizi/black-mirror", "Black Mirror"));
        assert!(!detail_matches("https://dizilla.to/dizi/the-boys", "The Boys", "https://dizilla.to/dizi/gen-v", "Gen V"));
        assert!(!detail_matches("https://dizilla.to/dizi/gen-v", "Gen V", "https://dizilla.to/dizi/the-boys", "The Boys"));
        assert!(!detail_matches("https://dizilla.to/dizi/breaking-bad", "Breaking Bad", "https://dizilla.to/dizi/better-call-saul", "Better Call Saul"));
    }

    #[test]
    fn related_titles_are_not_conflated() {
        assert!(!detail_matches("https://x.tv/dizi/the-boys", "The Boys", "https://x.tv/dizi/the-boys-diabolical", "The Boys: Diabolical"));
    }

    #[test]
    fn title_noise_and_turkish_letters_are_ignored() {
        assert!(detail_matches("https://x.tv/a/1", "Dark (2017) izle", "https://x.tv/b/2", "DARK"));
        assert!(detail_matches("https://x.tv/a/1", "Kırmızı Oda", "https://x.tv/b/2", "KIRMIZI ODA - Türkçe Dublaj İzle"));
        assert!(detail_matches("https://x.tv/a/1", "The Office", "https://x.tv/b/2", "Office"));
    }

    #[test]
    fn moviesdrive_release_titles_match_the_work() {
        let md = "Game of Thrones (2011) Season 1-8 1080p Dual Audio WEB-DL";
        assert!(detail_matches("", "Game of Thrones", "", md));
        assert!(detail_matches("", "Game of Thrones", "", "Game of Thrones S01 Complete 720p Hindi Eng"));
        assert!(detail_matches("", "Dark", "", "Dark 1. Sezon"));
        assert!(detail_matches("", "Dark", "", "Dark S01E02 TR Dub"));
        assert!(detail_matches("", "Web Therapy", "", "Web Therapy (2011) Season 1"));
        assert_eq!(super::title_year(md), Some(2011));
        // Labels do not merge different works.
        assert!(!detail_matches("", "The Boys", "", "Gen V (2023) Season 1 1080p WEB-DL"));
        assert!(!detail_matches("", "House of the Dragon", "", md));
    }

    #[test]
    fn two_language_titles_match_only_when_verified() {
        use super::{bilingual_match, detail_matches_verified};
        assert!(bilingual_match("Game of Thrones", "Game of Thrones: Taht Oyunları", true));
        assert!(bilingual_match("Game of Thrones", "Game of Thrones (Taht Oyunları)", true));
        assert!(bilingual_match("Taht Oyunları", "Game of Thrones - Taht Oyunları (2011) 1080p", true));
        assert!(!bilingual_match("Game of Thrones", "Game of Thrones (Taht Oyunları)", false), "needs year/ids");
        assert!(!detail_matches_verified("https://x.tv/dizi/the-boys", "The Boys", "https://x.tv/dizi/the-boys-diabolical", "The Boys: Diabolical", false));
        assert!(detail_matches_verified("", "Game of Thrones", "", "Game of Thrones - Taht Oyunları", true));
        assert!(detail_matches_verified("", "Game of Thrones", "", "Game of Thrones: Taht Oyunları", true));
        assert!(!bilingual_match("Game of Thrones", "House of the Dragon - Ejderha Hanedanı", true));
        assert!(!bilingual_match("Game of Thrones", "House of the Dragon: Ejderha Hanedanı", true));
    }

    #[test]
    fn colon_subtitles_and_compacted_forms() {
        use super::detail_matches_verified;
        let q = "Spider-Man: Brand New Day";
        assert!(!detail_matches_verified("", q, "", "Spider-Man: No Way Home", true));
        assert!(!detail_matches_verified("", q, "", "Spider-Man: Homecoming", true));
        assert!(detail_matches_verified("", q, "", "Spider Man Brand New Day", false));
        assert!(detail_matches_verified("", q, "", "Spiderman: Brand New Day", false));
        assert!(detail_matches_verified("", q, "", "Spider-Man: Brand New Day (Örümcek Adam: Yepyeni Bir Gün)", true));
    }

    #[test]
    fn nothing_to_compare_is_not_a_mismatch() {
        assert!(detail_matches("https://x.tv/a/1", "Dark", "", ""));
    }
}
