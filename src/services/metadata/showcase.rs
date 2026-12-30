//! Rows and titles of the "Keşfet" home page: TMDB in Turkish when a key is
//! known, else Cinemeta, which asks for none.
use super::*;

pub struct Shelf {
    pub name: &'static str,
    /// Whether it is a series, and the title.
    pub titles: Vec<(bool, Record)>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Episode {
    pub season: i64,
    pub number: i64,
    pub name: String,
    pub plot: String,
    pub date: String,
    pub still: String,
}

/// Everything the detail page shows of one title.
#[derive(Debug, Default)]
pub struct Title {
    pub record: Record,
    pub imdb: String,
    pub tmdb: String,
    pub minutes: i64,
    pub anime: bool,
    /// `Some(true)`: more episodes are to come.
    pub ongoing: Option<bool>,
    pub episodes: Vec<Episode>,
}

pub fn has_key() -> bool {
    SEALED.lock().is_ok_and(|k| !k.is_empty())
}

pub fn is_imdb(id: &str) -> bool {
    id.strip_prefix("tt").is_some_and(|n| (5..=12).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The id of a listed title, as `title` takes it.
pub fn key(r: &Record) -> String {
    if is_imdb(&r.id) { r.id.clone() } else { format!("tmdb:{}", r.id) }
}

fn today() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

/// Out by `today`; an unknown date is of something not announced yet.
fn released(date: &str, today: &str) -> bool {
    date.get(..10).is_some_and(|d| d <= today)
}

fn in_turn(films: Vec<Record>, series: Vec<Record>) -> Vec<(bool, Record)> {
    let (mut films, mut series) = (films.into_iter(), series.into_iter());
    let mut out = Vec::new();
    loop {
        let (f, s) = (films.next(), series.next());
        if f.is_none() && s.is_none() { return out; }
        out.extend(f.map(|r| (false, r)));
        out.extend(s.map(|r| (true, r)));
    }
}

/// Cinemeta has no trend list; its titles of the year are named as such.
async fn cine_new(kind: &str) -> Option<Vec<Record>> {
    // The first weeks of a year have too few titles of their own.
    let year = (chrono::Utc::now() - chrono::Duration::days(60)).format("%Y").to_string();
    cached(format!("new:{kind}:{year}"), true, async {
        let v = request(&format!("https://cinemeta-catalogs.strem.io/year/catalog/{kind}/year/genre={year}.json"), &[], None).await?;
        let today = today();
        let list: Vec<_> = rows(v.get("metas")?).filter(|v| released(&text(&v["released"]), &today)).map(cine).take(30).collect();
        (!list.is_empty()).then_some(list)
    })
    .await
}

pub async fn shelves() -> Vec<Shelf> {
    let clean = |list: Option<Vec<Record>>| -> Vec<Record> {
        list.unwrap_or_default().into_iter().filter(|r| !r.id.is_empty() && !r.title.is_empty() && !r.poster.is_empty()).collect()
    };
    let popular = |series: bool| async move {
        if kids::on() { return kids::list(series, false, 0, true).await; }
        match tm_list(series, false, "", "popular").await {
            Some(l) => Some(l),
            None => cine_list(if series { "series" } else { "movie" }, false, "").await,
        }
    };
    let first = async {
        if kids::on() {
            let (films, series) = tokio::join!(kids::list(false, false, 0, false), kids::list(true, false, 0, false));
            return Shelf { name: "Çocuklar için", titles: in_turn(clean(films), clean(series)) };
        }
        let (films, series) = tokio::join!(tm_list(false, false, "", "week"), tm_list(true, false, "", "week"));
        if films.is_some() || series.is_some() {
            return Shelf { name: "Trend", titles: in_turn(clean(films), clean(series)) };
        }
        let (films, series) = tokio::join!(cine_new("movie"), cine_new("series"));
        Shelf { name: "Yeni Yapımlar", titles: in_turn(clean(films), clean(series)) }
    };
    let (first, films, series) = tokio::join!(first, popular(false), popular(true));
    [
        first,
        Shelf { name: "Popüler Filmler", titles: clean(films).into_iter().map(|r| (false, r)).collect() },
        Shelf { name: "Popüler Diziler", titles: clean(series).into_iter().map(|r| (true, r)).collect() },
    ]
    .into_iter()
    .filter(|s| !s.titles.is_empty())
    .collect()
}

/// `id`: `tmdb:<number>` or `tt…` (see `key`).
pub async fn title(series: bool, id: &str) -> Option<Title> {
    if has_key() {
        let number = match id.strip_prefix("tmdb:") {
            Some(n) => n.parse().ok(),
            None => tm_number(series, id).await,
        };
        if let Some(n) = number {
            if let Some(mut t) = tm_title(series, n).await {
                // Not every title has a Turkish text on TMDB.
                if t.record.plot.is_empty() && is_imdb(&t.imdb) {
                    if let Some(c) = cine_title(series, &t.imdb).await { t.record.plot = c.record.plot; }
                }
                return Some(t);
            }
        }
    }
    if is_imdb(id) { cine_title(series, id).await } else { None }
}

async fn tm_number(series: bool, imdb: &str) -> Option<u64> {
    if !is_imdb(imdb) { return None; }
    let v = request(&format!("{TMDB}/find/{imdb}"), &[("external_source", "imdb_id")], None).await?;
    let found = rows(&v[if series { "tv_results" } else { "movie_results" }]).next()?["id"].as_u64();
    found
}

/// Seasons TMDB adds to one answer.
const SEASONS_AT_ONCE: usize = 20;

async fn tm_title(series: bool, id: u64) -> Option<Title> {
    let kind = if series { "tv" } else { "movie" };
    let v = request(
        &format!("{TMDB}/{kind}/{id}"),
        &[("language", "tr-TR"), ("append_to_response", "external_ids,images,credits,similar"), ("include_image_language", "tr,en,null")],
        None,
    )
    .await?;
    let mut t = tm_shown(&v, series);
    if t.record.title.is_empty() { return None; }
    if series {
        let url = format!("{TMDB}/tv/{id}");
        t.episodes = tm_all_episodes(&tm_seasons(&v), &today(), |part| {
            let url = url.clone();
            async move { request(&url, &[("language", "tr-TR"), ("append_to_response", &part)], None).await }
        })
        .await?;
    }
    Some(t)
}

/// The numbered seasons that have episodes; season 0 holds the specials.
fn tm_seasons(v: &Value) -> Vec<i64> {
    rows(&v["seasons"])
        .filter(|s| s["episode_count"].as_i64().unwrap_or(0) > 0)
        .filter_map(|s| s["season_number"].as_i64())
        .filter(|n| *n > 0)
        .collect()
}

/// A part that fails leaves the others; `None` when none of them came.
async fn tm_all_episodes<F, R>(seasons: &[i64], today: &str, ask: F) -> Option<Vec<Episode>>
where F: Fn(String) -> R, R: std::future::Future<Output = Option<Value>> {
    let (mut out, mut came) = (Vec::new(), seasons.is_empty());
    for part in seasons.chunks(SEASONS_AT_ONCE) {
        let names = part.iter().map(|n| format!("season/{n}")).collect::<Vec<_>>().join(",");
        let Some(v) = ask(names).await else {
            tracing::info!(first = part[0], "showcase: a part of the seasons did not come");
            continue;
        };
        came = true;
        out.extend(tm_episodes(&v, part, today));
    }
    came.then_some(out)
}

fn tm_shown(v: &Value, series: bool) -> Title {
    let imdb = text(&v["external_ids"]["imdb_id"]).or_text(&v["imdb_id"]);
    Title {
        record: tm(v, series),
        imdb: if is_imdb(&imdb) { imdb } else { String::new() },
        tmdb: v["id"].as_u64().map(|n| n.to_string()).unwrap_or_default(),
        minutes: v["runtime"].as_i64().or_else(|| v["episode_run_time"][0].as_i64()).unwrap_or(0),
        anime: v["original_language"] == "ja" && rows(&v["genres"]).any(|g| g["id"] == 16),
        ongoing: match v["status"].as_str() {
            Some("Returning Series" | "In Production") => Some(true),
            Some("Ended" | "Canceled") => Some(false),
            _ => None,
        },
        episodes: Vec::new(),
    }
}

fn tm_episodes(v: &Value, seasons: &[i64], today: &str) -> Vec<Episode> {
    seasons
        .iter()
        .flat_map(|n| rows(&v[format!("season/{n}")]["episodes"]).map(move |e| (*n, e)))
        .filter_map(|(season, e)| {
            let date = text(&e["air_date"]);
            released(&date, today).then_some(())?;
            Some(Episode {
                season,
                number: e["episode_number"].as_i64()?,
                name: text(&e["name"]),
                plot: text(&e["overview"]),
                date,
                still: tm_image(&e["still_path"], 780),
            })
        })
        .collect()
}

async fn cine_title(series: bool, imdb: &str) -> Option<Title> {
    let kind = if series { "series" } else { "movie" };
    let v = request(&format!("https://cinemeta-live.strem.io/meta/{kind}/{imdb}.json"), &[], None).await?;
    let t = cine_shown(v.get("meta")?, imdb, &today());
    (!t.record.title.is_empty()).then_some(t)
}

fn cine_shown(v: &Value, imdb: &str, today: &str) -> Title {
    let digits = |s: String| s.chars().skip_while(|c| !c.is_ascii_digit()).take_while(char::is_ascii_digit).collect::<String>();
    Title {
        record: cine(v),
        imdb: imdb.to_owned(),
        tmdb: v["moviedb_id"].as_u64().map(|n| n.to_string()).unwrap_or_default(),
        minutes: digits(text(&v["runtime"])).parse().unwrap_or(0),
        episodes: rows(&v["videos"])
            .filter_map(|e| {
                let date = text(&e["released"]).or_text(&e["firstAired"]);
                released(&date, today).then_some(())?;
                Some(Episode {
                    season: e["season"].as_i64()?,
                    number: e["episode"].as_i64().or_else(|| e["number"].as_i64())?,
                    name: text(&e["name"]).or_text(&e["title"]),
                    plot: text(&e["overview"]).or_text(&e["description"]),
                    date: date.get(..10).unwrap_or_default().to_owned(),
                    still: public_image(&e["thumbnail"]),
                })
            })
            .collect(),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tmdb_series_keeps_its_ids_and_only_aired_episodes() {
        let v = json!({
            "id": 1399, "name": "Taht Oyunları", "original_name": "Game of Thrones", "first_air_date": "2011-04-17",
            "original_language": "en", "status": "Ended", "episode_run_time": [55], "genres": [{ "id": 18, "name": "Dram" }],
            "external_ids": { "imdb_id": "tt0944947" }, "overview": "Özet",
            "season/1": { "episodes": [
                { "episode_number": 1, "name": "Kış Geliyor", "air_date": "2011-04-17", "still_path": "/a.jpg" },
                { "episode_number": 2, "name": "Sonraki", "air_date": "2999-01-01" },
                { "episode_number": 3, "name": "Tarihsiz", "air_date": null }
            ] }
        });
        let t = tm_shown(&v, true);
        assert_eq!((t.imdb.as_str(), t.tmdb.as_str(), t.minutes, t.anime, t.ongoing), ("tt0944947", "1399", 55, false, Some(false)));
        assert_eq!((t.record.title.as_str(), t.record.original.as_str(), t.record.year), ("Taht Oyunları", "Game of Thrones", 2011));
        assert_eq!(key(&t.record), "tmdb:1399");
        let eps = tm_episodes(&v, &[1, 2], "2026-12-29");
        assert_eq!(eps.len(), 1);
        assert_eq!((eps[0].season, eps[0].number, eps[0].name.as_str()), (1, 1, "Kış Geliyor"));
        assert_eq!(eps[0].still, "https://image.tmdb.org/t/p/w780/a.jpg");
    }

    #[tokio::test]
    async fn specials_stay_out_and_a_failed_part_keeps_the_other_seasons() {
        let mut list = vec![json!({ "season_number": 0, "episode_count": 9 }), json!({ "season_number": 99, "episode_count": 0 })];
        list.extend((1..=25).map(|n| json!({ "season_number": n, "episode_count": 1 })));
        let seasons = tm_seasons(&json!({ "seasons": list }));
        assert_eq!(seasons, (1..=25).collect::<Vec<_>>());
        let answer = |part: String, bad: &str| {
            let failed = part.split(',').any(|p| p == bad);
            let v: serde_json::Map<String, Value> = part.split(',')
                .map(|p| (p.to_owned(), json!({ "episodes": [{ "episode_number": 1, "air_date": "2011-04-17" }] }))).collect();
            std::future::ready((!failed).then_some(Value::Object(v)))
        };
        let count = |bad: &'static str| tm_all_episodes(&seasons, "2026-12-29", move |p| answer(p, bad));
        assert_eq!(count("").await.unwrap().len(), 25);
        assert_eq!(count("season/21").await.unwrap().iter().map(|e| e.season).collect::<Vec<_>>(), (1..=20).collect::<Vec<_>>());
        assert_eq!(count("season/1").await.unwrap().len(), 5);
        assert!(tm_all_episodes(&seasons, "2026-12-29", |_| std::future::ready(None)).await.is_none());
    }

    #[test]
    fn cinemeta_answers_in_the_same_shape() {
        let v = json!({
            "id": "tt0944947", "name": "Game of Thrones", "releaseInfo": "2011-2019", "runtime": "57 min", "moviedb_id": 1399,
            "videos": [
                { "season": 1, "episode": 1, "name": "Winter Is Coming", "released": "2011-04-18T01:00:00.000Z", "overview": "…" },
                { "season": 9, "number": 1, "name": "Later", "released": "2999-04-18T01:00:00.000Z" }
            ]
        });
        let t = cine_shown(&v, "tt0944947", "2026-12-29");
        assert_eq!((t.minutes, t.tmdb.as_str(), t.episodes.len()), (57, "1399", 1));
        assert_eq!(t.episodes[0].date, "2011-04-18");
        assert_eq!(key(&t.record), "tt0944947");
    }

    #[test]
    fn films_and_series_take_turns() {
        let r = |id: &str| Record { id: id.into(), ..Default::default() };
        let mixed: Vec<String> = in_turn(vec![r("a"), r("b"), r("c")], vec![r("x")]).into_iter().map(|(_, r)| r.id).collect();
        assert_eq!(mixed, ["a", "x", "b", "c"]);
        assert!(is_imdb("tt0944947") && !is_imdb("tt1/../x") && !is_imdb("1399"));
        assert!(!released("", "2026-12-29") && released("2026-12-29", "2026-12-29"));
    }
}
