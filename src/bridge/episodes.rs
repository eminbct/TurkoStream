//! Episode list of a series as the provider's `load` answer gives it: parsing,
//! season order, the numbering used for history, and episode-to-episode moves.
//!
//! Pure (no UI, no engine) so the whole chain is unit-tested. Nothing is
//! invented: a season the provider did not list is never added, it is only
//! reported (`missing_seasons`) so the UI can say the gap is the provider's.

use std::collections::HashMap;

use serde_json::Value;

/// Season of an episode that has no season number while others in the same
/// answer do. When no episode has one, all of them are season 1 (as before, so
/// existing watch history keeps matching).
pub const NO_SEASON: i64 = -1;

#[derive(Clone, Debug, PartialEq)]
pub struct Ep {
    pub season: i64,
    /// Number shown and stored in history: the provider's, else the position
    /// within the season (1-based).
    pub num: i64,
    pub name: String,
    pub data: String,
    pub desc: String,
    pub meta: String,
    /// Episode still (`posterUrl`), for the next-episode card.
    pub still: String,
}

fn text(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string()
}

/// `date` is epoch milliseconds from the engine (a string from some providers).
fn date_of(e: &Value) -> String {
    match e.get("date") {
        Some(Value::Number(n)) => n
            .as_i64()
            .filter(|ms| *ms > 0)
            .and_then(chrono::DateTime::from_timestamp_millis)
            .map(|d| d.format("%Y-%m-%d").to_string())
            .unwrap_or_default(),
        Some(Value::String(s)) => s.trim().chars().take(10).collect(),
        _ => String::new(),
    }
}

/// Order of seasons: regular seasons ascending, then specials (0), then
/// episodes without a season.
pub fn season_rank(s: i64) -> (u8, i64) {
    match s {
        s if s > 0 => (0, s),
        0 => (1, 0),
        s => (2, s),
    }
}

/// Episodes of a `load` answer, sorted by season (see `season_rank`) and
/// number. Entries without `data` (nothing to play) are dropped.
pub fn parse(d: &Value) -> Vec<Ep> {
    let Some(arr) = d.get("episodes").and_then(Value::as_array) else { return Vec::new() };
    // Universal identity (`media_id`): a number missing (or 0) comes from the
    // episode's own name ("Episode 2", "S01E02"), a season from the series
    // title ("… Season 3 1080p", a season-per-card provider).
    let title_season = crate::bridge::media_id::parse_title(&text(d, "name")).season.filter(|s| *s > 0);
    let given = |e: &Value, k: &str| e.get(k).and_then(Value::as_i64).filter(|n| *n > 0 || (k == "season" && *n == 0));
    let any_season = arr.iter().any(|e| given(e, "season").is_some());
    let mut raw: Vec<(i64, Option<i64>, bool, Ep)> = arr
        .iter()
        .filter_map(|e| {
            let data = text(e, "data");
            if data.is_empty() {
                return None;
            }
            let name = text(e, "name");
            let (name_s, name_e) = crate::bridge::media_id::episode_numbers(&name);
            let season = given(e, "season")
                .or(name_s)
                .or(if any_season { None } else { title_season })
                .unwrap_or(if any_season { NO_SEASON } else { 1 });
            let mut meta = Vec::new();
            let date = date_of(e);
            if !date.is_empty() {
                meta.push(date);
            }
            if let Some(r) = e.get("runTime").and_then(Value::as_i64).filter(|r| *r > 0) {
                meta.push(format!("{r} dk"));
            }
            if let Some(score) = e.get("score").or_else(|| e.get("rating")).and_then(Value::as_f64) {
                let score = if score > 100.0 { score / 1000.0 } else if score > 10.0 { score / 10.0 } else { score };
                if score > 0.0 && score <= 10.0 { meta.push(format!("★ {score:.1}")); }
            }
            let own = given(e, "episode");
            let num = own.or(name_e);
            Some((season, num, own.is_none() && num.is_some(), Ep { season, num: 0, name, data, desc: text(e, "description"), meta: meta.join(" · "), still: ["posterUrl", "still", "thumbnail"].iter().map(|k| text(e, k)).find(|u| u.starts_with("https://") || u.starts_with("http://")).unwrap_or_default() }))
        })
        .collect();
    // Numbers read from names are trusted only when they are distinct within
    // their season ("Episode 1-2" packs, sizes): else that season keeps the
    // provider's order.
    let mut seen: HashMap<(i64, i64), usize> = HashMap::new();
    for (s, n, _, _) in &raw {
        if let Some(n) = n {
            *seen.entry((*s, *n)).or_default() += 1;
        }
    }
    let bad: Vec<i64> = raw.iter().filter(|(s, n, from_name, _)| *from_name && n.is_some_and(|n| seen[&(*s, n)] > 1)).map(|(s, ..)| *s).collect();
    for (s, n, from_name, _) in &mut raw {
        if *from_name && bad.contains(s) {
            *n = None;
        }
    }
    // Stable: unnumbered episodes keep the provider's order, after numbered ones.
    raw.sort_by_key(|(s, n, ..)| (season_rank(*s), n.unwrap_or(i64::MAX)));
    let mut out: Vec<Ep> = Vec::with_capacity(raw.len());
    let mut in_season = 0usize;
    for (s, n, _, mut e) in raw {
        if out.last().is_none_or(|p| p.season != s) {
            in_season = 0;
        }
        e.num = n.unwrap_or(in_season as i64 + 1);
        in_season += 1;
        out.push(e);
    }
    out
}

/// Distinct seasons, in list order.
pub fn seasons(eps: &[Ep]) -> Vec<i64> {
    let mut v: Vec<i64> = Vec::new();
    for e in eps {
        if v.last() != Some(&e.season) {
            v.push(e.season);
        }
    }
    v
}

pub fn season_names(d: &Value) -> HashMap<i64, String> {
    d.get("seasonNames")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|x| {
                    let s = x.get("season")?.as_i64()?;
                    let n = x.get("name")?.as_str()?.trim();
                    (!n.is_empty()).then(|| (s, n.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn season_label(s: i64, names: &HashMap<i64, String>) -> String {
    names.get(&s).cloned().unwrap_or_else(|| match s {
        0 => "Özel".into(),
        NO_SEASON => "Diğer".into(),
        s => format!("{s}. Sezon"),
    })
}

/// Regular seasons (1..max) the provider did not list. A gap means the
/// provider's list is incomplete; it is reported, never filled in.
pub fn missing_seasons(seasons: &[i64]) -> Vec<i64> {
    let regular: Vec<i64> = seasons.iter().copied().filter(|s| *s > 0).collect();
    let Some(max) = regular.iter().copied().max() else { return Vec::new() };
    // A provider listing only "season 2023" style numbers has no gaps to report.
    if max > 100 {
        return Vec::new();
    }
    (1..max).filter(|s| !regular.contains(s)).collect()
}

/// How many episodes the show has: specials (season 0) are extras next to
/// regular seasons and are not counted, but a list of nothing else is.
pub fn episode_count(eps: &[Ep]) -> usize {
    match eps.iter().filter(|e| e.season != 0).count() {
        0 => eps.len(),
        n => n,
    }
}

/// Episodes reached by next/previous from `i`. Regular seasons form one run
/// (the last episode of a season leads to the first of the next); specials and
/// season-less episodes only move within their own group, so the series finale
/// does not roll on into specials.
fn same_run(a: i64, b: i64) -> bool {
    (a > 0 && b > 0) || a == b
}

pub fn next(eps: &[Ep], i: usize) -> Option<usize> {
    let cur = eps.get(i)?;
    eps.get(i + 1).filter(|n| same_run(cur.season, n.season)).map(|_| i + 1)
}

pub fn prev(eps: &[Ep], i: usize) -> Option<usize> {
    let cur = eps.get(i)?;
    let p = i.checked_sub(1)?;
    eps.get(p).filter(|n| same_run(cur.season, n.season)).map(|_| p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ep(season: Option<i64>, n: Option<i64>, data: &str) -> Value {
        json!({ "name": format!("{data}"), "season": season, "episode": n, "data": data })
    }

    /// Four regular seasons, specials, out-of-order input as providers send it.
    fn four_seasons() -> Value {
        let mut v = Vec::new();
        for s in [3, 1, 4, 2] {
            for n in (1..=(s + 2)).rev() {
                v.push(ep(Some(s), Some(n), &format!("s{s}e{n}")));
            }
        }
        v.push(ep(Some(0), Some(1), "special1"));
        v.push(ep(Some(10), Some(1), "s10e1"));
        json!({ "episodes": v, "seasonNames": [{ "season": 1, "name": "Birinci Sezon" }, { "season": 2, "name": "" }] })
    }

    #[test]
    fn keeps_every_season_sorted_numerically() {
        let eps = parse(&four_seasons());
        assert_eq!(eps.len(), 3 + 4 + 5 + 6 + 1 + 1);
        // 10 after 4 (numeric, not lexical); specials after regular seasons.
        assert_eq!(seasons(&eps), vec![1, 2, 3, 4, 10, 0]);
        let s3: Vec<i64> = eps.iter().filter(|e| e.season == 3).map(|e| e.num).collect();
        assert_eq!(s3, vec![1, 2, 3, 4, 5]);
        assert_eq!(eps[0].data, "s1e1");
    }

    #[test]
    fn labels_and_gaps() {
        let d = four_seasons();
        let names = season_names(&d);
        assert_eq!(season_label(1, &names), "Birinci Sezon");
        assert_eq!(season_label(2, &names), "2. Sezon", "empty provider name falls back");
        assert_eq!(season_label(0, &names), "Özel");
        assert_eq!(season_label(NO_SEASON, &names), "Diğer");
        assert_eq!(missing_seasons(&seasons(&parse(&d))), vec![5, 6, 7, 8, 9]);
        assert!(missing_seasons(&[1, 2, 3, 4]).is_empty());
        assert_eq!(missing_seasons(&[2, 3]), vec![1]);
        assert!(missing_seasons(&[2019, 2020]).is_empty());
        assert!(missing_seasons(&[]).is_empty());
    }

    #[test]
    fn specials_are_not_counted_as_episodes() {
        let list = |seasons: &[i64]| -> Vec<Ep> {
            let v: Vec<_> = seasons.iter().enumerate().map(|(i, s)| json!({ "season": s, "episode": i + 1, "data": i.to_string() })).collect();
            parse(&json!({ "episodes": v }))
        };
        assert_eq!(episode_count(&list(&[0, 0, 1, 1, 2])), 3);
        assert_eq!(episode_count(&list(&[0, 0])), 2);
        assert_eq!(episode_count(&[]), 0);
    }

    #[test]
    fn next_crosses_seasons_but_stops_at_finale() {
        let eps = parse(&four_seasons());
        let idx = |d: &str| eps.iter().position(|e| e.data == d).unwrap();
        assert_eq!(next(&eps, idx("s1e3")), Some(idx("s2e1")), "season 1 → season 2");
        assert_eq!(next(&eps, idx("s3e5")), Some(idx("s4e1")));
        assert_eq!(prev(&eps, idx("s2e1")), Some(idx("s1e3")));
        assert_eq!(prev(&eps, 0), None);
        // s10e1 is the last regular episode: it must not roll into specials.
        assert_eq!(next(&eps, idx("s10e1")), None);
        assert_eq!(prev(&eps, idx("special1")), None);
        assert_eq!(next(&eps, idx("special1")), None);
        assert_eq!(next(&eps, eps.len()), None);
    }

    #[test]
    fn episodes_without_season() {
        // None has a season: all are season 1, numbered by position.
        let d = json!({ "episodes": [ep(None, None, "a"), ep(None, None, "b"), ep(None, Some(7), "c")] });
        let eps = parse(&d);
        assert_eq!(seasons(&eps), vec![1]);
        assert_eq!(eps.iter().map(|e| (e.data.as_str(), e.num)).collect::<Vec<_>>(), vec![("c", 7), ("a", 2), ("b", 3)]);
        // Mixed: the season-less one goes to its own group, last.
        let d = json!({ "episodes": [ep(None, Some(1), "x"), ep(Some(2), Some(1), "s2"), ep(Some(1), Some(1), "s1")] });
        let eps = parse(&d);
        assert_eq!(seasons(&eps), vec![1, 2, NO_SEASON]);
        assert_eq!(next(&eps, 1), None, "season 2 does not roll into the season-less group");
    }

    #[test]
    fn still_and_score_keep_episode_identity() {
        let v = json!({"episodes":[{"season":2, "episode":3, "data":"x", "rating":8300,
            "posterUrl":"file:///invalid", "thumbnail":"https://example.org/3.jpg"}]});
        let ep = parse(&v).pop().unwrap();
        assert_eq!((ep.season,ep.num), (2,3));
        assert_eq!(ep.meta, "★ 8.3");
        assert_eq!(ep.still, "https://example.org/3.jpg");
    }

    #[test]
    fn drops_unplayable_and_formats_meta() {
        let d = json!({ "episodes": [
            { "season": 1, "episode": 1, "data": "", "name": "no data" },
            { "season": 1, "episode": 2, "data": "d", "date": 1_736_002_800_000_i64, "runTime": 42 },
        ]});
        let eps = parse(&d);
        assert_eq!(eps.len(), 1);
        assert_eq!(eps[0].meta, "2025-01-04 · 42 dk");
        assert!(parse(&json!({})).is_empty());
    }

    #[test]
    fn season_card_without_numbers_takes_identity_from_names() {
        let d = json!({
            "name": "Game of Thrones (2011) Season 3 1080p WEB-DL",
            "episodes": [
                { "name": "Episode 2 - 1.2GB", "data": "b" },
                { "name": "Episode 1 - 1.1GB", "data": "a", "season": null, "episode": 0 },
                { "name": "1.3GB", "data": "c" }
            ]
        });
        let eps = parse(&d);
        let got: Vec<(i64, i64, &str)> = eps.iter().map(|e| (e.season, e.num, e.data.as_str())).collect();
        assert_eq!(got, vec![(3, 1, "a"), (3, 2, "b"), (3, 3, "c")]);
        // Duplicate numbers from names: the provider's order instead.
        let d = json!({ "episodes": [{ "name": "Episode 1 720p", "data": "x" }, { "name": "Episode 1 1080p", "data": "y" }] });
        let eps = parse(&d);
        let got: Vec<(i64, &str)> = eps.iter().map(|e| (e.num, e.data.as_str())).collect();
        assert_eq!(got, vec![(1, "x"), (2, "y")]);
    }
}
