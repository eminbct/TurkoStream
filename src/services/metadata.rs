//! Public catalogue metadata. Cache normalized records only. Authentication
//! is attached at the transport boundary, never to a cache key or diagnostic.
use crate::bridge::catalog::plugin_settings::seal;
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::future::Future;
use std::{
    collections::VecDeque,
    path::Path,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant, SystemTime},
};

pub(crate) mod dub;
pub(crate) mod kids;
pub(crate) mod showcase;

const CINE: &str = "https://v3-cinemeta.strem.io";
const TMDB: &str = "https://api.themoviedb.org/3";
const ANIME: &str = "https://graphql.anilist.co";
static CLIENT: LazyLock<Option<Client>> = LazyLock::new(|| {
    Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(6))
        .build()
        .ok()
});
static LIMIT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
static SEALED: Mutex<Vec<u8>> = Mutex::new(Vec::new());

pub fn configure(blob: Vec<u8>) {
    *SEALED.lock().unwrap_or_else(|e| e.into_inner()) = blob;
}
pub fn protect(input: &str) -> Option<Vec<u8>> {
    let key = input
        .trim()
        .strip_prefix("Bearer ")
        .unwrap_or(input.trim())
        .trim();
    if key.is_empty() {
        return Some(vec![]);
    }
    if !valid_key(key) {
        return None;
    }
    seal::seal(key.as_bytes())
}
fn valid_key(k: &str) -> bool {
    (k.len() == 32 && k.bytes().all(|b| b.is_ascii_hexdigit()))
        || (k.len() <= 4096
            && k.split('.').count() == 3
            && k.split('.').all(|x| {
                !x.is_empty()
                    && x.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            }))
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Record {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub original: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub imdb: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub complete_search: bool,
    pub year: i64,
    pub poster: String,
    pub backdrop: String,
    pub logo: String,
    pub rating: String,
    pub genres: Vec<String>,
    pub plot: String,
    // Set after reading the tr-TR detail, before merging Cinemeta.
    #[serde(skip)]
    pub localized_plot: bool,
    pub cast: Vec<String>,
    pub crew: Vec<String>,
    pub similar: Vec<String>,
    pub stills: Vec<(i32, i32, String)>,
}
impl Record {
    pub fn still(&self, season: i32, episode: i32) -> Option<&str> {
        self.stills
            .iter()
            .find(|(s, e, _)| (*s, *e) == (season, episode))
            .map(|x| x.2.as_str())
    }
}
fn normalized(t: &str) -> String {
    t.to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}
fn same_title(a: &str, year: i64, b: &str, other: i64) -> bool {
    year > 0
        && other > 0
        && year.abs_diff(other) <= 1
        && !normalized(a).is_empty()
        && normalized(a) == normalized(b)
}
fn text(v: &Value) -> String {
    let s = v.as_str().unwrap_or("").trim();
    if s.contains("://") || s.to_ascii_lowercase().contains("bearer ") {
        String::new()
    } else {
        s.chars().take(1800).collect()
    }
}
fn public_image(v: &Value) -> String {
    let Some(url) = v.as_str().and_then(|x| Url::parse(x).ok()) else {
        return String::new();
    };
    let host = url.host_str().unwrap_or_default();
    if url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && [
            "metahub.space",
            "strem.io",
            "anilist.co",
            "tmdb.org",
            "media-imdb.com",
            "media-amazon.com",
            "thetvdb.com",
        ]
        .iter()
        .any(|d| host == *d || host.ends_with(&format!(".{d}")))
    {
        url.to_string()
    } else {
        String::new()
    }
}
fn rows(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}
fn names(v: &Value, k: &str) -> Vec<String> {
    rows(v)
        .map(|r| text(if k.is_empty() { r } else { &r[k] }))
        .filter(|s| !s.is_empty())
        .take(20)
        .collect()
}
fn year(v: &Value) -> i64 {
    v.as_i64()
        .or_else(|| v.as_str()?.get(..4)?.parse().ok())
        .unwrap_or_default()
}
fn cine(v: &Value) -> Record {
    Record {
        id: text(&v["imdb_id"]).or_text(&v["id"]),
        title: text(&v["name"]),
        year: year(&v["releaseInfo"]).max(year(&v["year"])),
        poster: public_image(&v["poster"]),
        backdrop: public_image(&v["background"]),
        logo: public_image(&v["logo"]),
        rating: text(&v["imdbRating"]),
        genres: names(&v["genres"], ""),
        plot: text(&v["description"]),
        cast: names(&v["cast"], ""),
        crew: names(&v["credits_crew"], "name"),
        similar: names(&v["similar"], "name"),
        stills: rows(&v["videos"])
            .filter_map(|ep| {
                let image = public_image(&ep["thumbnail"]);
                if image.is_empty() {
                    return None;
                }
                Some((
                    ep["season"].as_i64()? as i32,
                    ep["episode"].as_i64()? as i32,
                    image,
                ))
            })
            .take(3000)
            .collect(),
        ..Default::default()
    }
}
trait Fallback {
    fn or_text(self, v: &Value) -> String;
}
impl Fallback for String {
    fn or_text(self, v: &Value) -> String {
        if self.is_empty() {
            text(v)
        } else {
            self
        }
    }
}
fn tm_image(v: &Value, size: u16) -> String {
    let Some(file) = v.as_str().and_then(|s| s.strip_prefix('/')) else {
        return String::new();
    };
    if !file
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        || file.contains("..")
    {
        return String::new();
    }
    let file = file
        .strip_suffix(".svg")
        .map(|f| format!("{f}.png"))
        .unwrap_or_else(|| file.to_owned());
    format!("https://image.tmdb.org/t/p/w{size}/{file}")
}
fn logo(v: &Value) -> String {
    rows(v)
        .filter_map(|r| {
            let rank = match r.get("iso_639_1")? {
                Value::Null => 2,
                x if x == "tr" => 0,
                x if x == "en" => 1,
                _ => return None,
            };
            let url = tm_image(&r["file_path"], 500);
            (!url.is_empty()).then_some((rank, url))
        })
        .min_by_key(|r| r.0)
        .map(|r| r.1)
        .unwrap_or_default()
}
fn tm(v: &Value, series: bool) -> Record {
    let field = if series { "name" } else { "title" };
    Record {
        id: v["id"].as_u64().map(|x| x.to_string()).unwrap_or_default(),
        title: text(&v[field]),
        original: text(&v[if series { "original_name" } else { "original_title" }]),
        year: year(
            &v[if series {
                "first_air_date"
            } else {
                "release_date"
            }],
        ),
        rating: v["vote_average"]
            .as_f64()
            .filter(|r| *r > 0.)
            .map(|r| format!("{r:.1}"))
            .unwrap_or_default(),
        plot: text(&v["overview"]),
        genres: names(&v["genres"], "name"),
        cast: names(&v["credits"]["cast"], "name"),
        crew: names(&v["credits"]["crew"], "name"),
        similar: names(&v["similar"]["results"], field),
        poster: tm_image(
            &v["poster_path"],
            if v["credits"].is_null() { 342 } else { 500 },
        ),
        backdrop: tm_image(&v["backdrop_path"], 1280),
        logo: logo(&v["images"]["logos"]),
        ..Default::default()
    }
}

type Entries = VecDeque<(String, Instant, Vec<Record>)>;
static RAM: Mutex<Entries> = Mutex::new(VecDeque::new());
static DISK: Mutex<()> = Mutex::new(());
fn digest(key: &str) -> String {
    format!("{:x}", Sha256::digest(key.as_bytes()))
}
fn remember(id: String, data: Vec<Record>) {
    let mut cache = RAM.lock().unwrap_or_else(|e| e.into_inner());
    cache.retain(|(k, _, _)| k != &id);
    cache.push_front((id, Instant::now(), data));
    cache.truncate(80);
}
fn store(dir: &Path, id: &str, data: &[Record]) -> Option<()> {
    let _lock = DISK.lock().ok()?;
    let bytes = serde_json::to_vec(data).ok()?;
    if bytes.len() > 4_000_000 {
        return None;
    }
    std::fs::create_dir_all(dir).ok()?;
    let tmp = dir.join(format!("{id}.part"));
    std::fs::write(&tmp, bytes).ok()?;
    std::fs::rename(tmp, dir.join(format!("{id}.json"))).ok()?;
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let stem = p.file_stem()?.to_str()?;
            if p.extension()? != "json"
                || stem.len() != 64
                || !stem.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return None;
            }
            Some((e.metadata().ok()?.modified().ok()?, p))
        })
        .collect();
    files.sort_unstable_by_key(|x| std::cmp::Reverse(x.0));
    for (_, p) in files.into_iter().skip(500) {
        let _ = std::fs::remove_file(p);
    }
    Some(())
}
async fn cached<F: Future<Output = Option<Vec<Record>>>>(
    key: String,
    list: bool,
    fetch: F,
) -> Option<Vec<Record>> {
    let id = digest(&key);
    {
        let mut ram = RAM.lock().ok()?;
        ram.retain(|(_, at, _)| at.elapsed() < Duration::from_secs(6 * 3600));
        if let Some(i) = ram.iter().position(|x| x.0 == id) {
            let hit = ram.remove(i)?;
            let result = hit.2.clone();
            ram.push_front(hit);
            return Some(result);
        }
    }
    let dir = crate::brand::data_dir().join("cache/meta");
    let file = dir.join(format!("{id}.json"));
    let ttl = if list { 86400 } else { 259200 };
    let disk = tokio::task::spawn_blocking(move || {
        let info = file.metadata().ok()?;
        if info.len() > 4_000_000
            || SystemTime::now()
                .duration_since(info.modified().ok()?)
                .ok()?
                .as_secs()
                >= ttl
        {
            return None;
        }
        serde_json::from_slice::<Vec<Record>>(&std::fs::read(file).ok()?).ok()
    })
    .await
    .ok()
    .flatten();
    let data = if let Some(hit) = disk {
        hit
    } else {
        let values = fetch.await?;
        let (name, copy) = (id.clone(), values.clone());
        let _ = tokio::task::spawn_blocking(move || store(&dir, &name, &copy)).await;
        values
    };
    remember(id, data.clone());
    Some(data)
}

async fn request(url: &str, query: &[(&str, &str)], body: Option<Value>) -> Option<Value> {
    let _permit = LIMIT.acquire().await.ok()?;
    let client = CLIENT.as_ref()?;
    let mut req = if let Some(b) = body {
        client.post(url).json(&b)
    } else {
        client.get(url).query(query)
    };
    let mut secret = None;
    if url.starts_with("https://api.themoviedb.org/3/") {
        let key = String::from_utf8(seal::open(&SEALED.lock().ok()?)?).ok()?;
        if !valid_key(&key) {
            return None;
        }
        req = if key.contains('.') {
            req.bearer_auth(&key)
        } else {
            req.query(&[("api_key", &key)])
        };
        secret = Some(key);
    }
    let mut response = req.send().await.ok()?.error_for_status().ok()?;
    let mut buf = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if buf.len() + chunk.len() > 8_000_000 {
            return None;
        }
        buf.extend_from_slice(&chunk);
    }
    let value: Value = serde_json::from_slice(&buf).ok()?;
    if secret.is_some_and(|k| value.to_string().contains(&k)) {
        return None;
    }
    Some(value)
}

// The genre names also match Cinemeta and AniList's English labels.
const GENRES: &[(&str, &str, &str)] = &[
    ("", "", ""),
    ("Action", "28", "10759"),
    ("Comedy", "35", "35"),
    ("Drama", "18", "18"),
    ("Animation", "16", "16"),
    ("Mystery", "9648", "9648"),
    ("Sci-Fi", "878", "10765"),
    ("Adventure", "12", "10759"),
];

fn matches_region(v: &Value) -> bool {
    v["country"]
        .as_str()
        .unwrap_or_default()
        .split(',')
        .any(|s| matches!(s.trim(), "Turkey" | "Türkiye" | "TR"))
}

async fn cine_list(kind: &str, local: bool, genre: &str) -> Option<Vec<Record>> {
    cached(format!("catalog:{kind}:{local}:{genre}"), true, async {
        let suffix = if genre.is_empty() {
            "top.json".to_string()
        } else {
            format!("top/genre={genre}.json")
        };
        let v = request(
            &format!("https://cinemeta-catalogs.strem.io/top/catalog/{kind}/{suffix}"),
            &[],
            None,
        )
        .await?;
        let mut list: Vec<_> = rows(v.get("metas")?)
            .filter(|v| !local || matches_region(v))
            .map(cine)
            .take(30)
            .collect();
        // Global top lists often contain no Turkish productions. Supplement with
        // a small selection, checking region and genre against live metadata.
        if local && list.len() < 10 {
            let ids = if kind == "series" {
                [
                    "tt1534360",
                    "tt1831164",
                    "tt4320258",
                    "tt3671754",
                    "tt6478318",
                    "tt7920978",
                    "tt13675832",
                    "tt10075318",
                    "tt11301642",
                    "tt7668518",
                ]
            } else {
                [
                    "tt0476735",
                    "tt0384116",
                    "tt0270053",
                    "tt1827487",
                    "tt2758880",
                    "tt10431500",
                    "tt1233381",
                    "tt1668191",
                    "tt0182060",
                    "tt0252487",
                ]
            };
            let mut jobs = tokio::task::JoinSet::new();
            for id in ids {
                let path = format!("https://cinemeta-live.strem.io/meta/{kind}/{id}.json");
                jobs.spawn(async move {
                    let data = request(&path, &[], None).await?;
                    let v = data.get("meta")?;
                    matches_region(v).then(|| cine(v))
                });
            }
            while let Some(result) = jobs.join_next().await {
                if let Ok(Some(r)) = result {
                    if (genre.is_empty() || r.genres.iter().any(|g| g == genre))
                        && !list.iter().any(|x| x.id == r.id)
                    {
                        list.push(r)
                    }
                }
            }
        }
        (!list.is_empty()).then_some(list)
    })
    .await
}

async fn anime_list(popular: bool, genre: &str) -> Option<Vec<Record>> {
    const QUERY: &str = "query($sort:[MediaSort],$genre:String) {
        Page(page:1,perPage:24) {
            media(type:ANIME,sort:$sort,genre:$genre,isAdult:false) {
                title { english romaji } seasonYear coverImage { extraLarge large }
                bannerImage genres averageScore
            }
        }
    }";
    cached(format!("ani:{popular}:{genre}"), true, async {
        let sort = if popular {
            "POPULARITY_DESC"
        } else {
            "TRENDING_DESC"
        };
        let body = json!({"query": QUERY, "variables": {
            "sort": [sort], "genre": (!genre.is_empty()).then_some(genre)
        }});
        let data = request(ANIME, &[], Some(body)).await?;
        Some(
            rows(data["data"]["Page"].get("media")?)
                .map(|v| {
                    let cover = &v["coverImage"];
                    let poster = public_image(&cover["extraLarge"]);
                    Record {
                        title: text(&v["title"]["english"]).or_text(&v["title"]["romaji"]),
                        year: year(&v["seasonYear"]),
                        poster: if poster.is_empty() {
                            public_image(&cover["large"])
                        } else {
                            poster
                        },
                        backdrop: public_image(&v["bannerImage"]),
                        genres: names(&v["genres"], ""),
                        rating: v["averageScore"]
                            .as_f64()
                            .map(|n| format!("{:.1}", n / 10.))
                            .unwrap_or_default(),
                        ..Default::default()
                    }
                })
                .collect(),
        )
    })
    .await
}

async fn tm_list(series: bool, local: bool, genre: &str, window: &str) -> Option<Vec<Record>> {
    if SEALED.lock().ok()?.is_empty() {
        return None;
    }
    let kind = if series { "tv" } else { "movie" };
    cached(
        format!("browse:{kind}:{local}:{genre}:{window}"),
        true,
        async {
            let mut query = vec![("language", "tr-TR")];
            let path = if window == "popular" {
                if local {
                    query.push(("with_origin_country", "TR"));
                }
                if !genre.is_empty() {
                    query.push(("with_genres", genre));
                }
                if query.len() == 1 {
                    format!("{kind}/popular")
                } else {
                    format!("discover/{kind}")
                }
            } else {
                format!("trending/{kind}/{window}")
            };
            let v = request(&format!("{TMDB}/{path}"), &query, None).await?;
            let list: Vec<_> = rows(v.get("results")?)
                .filter(|v| {
                    window == "popular"
                        || ((!local
                            || v["original_language"] == "tr"
                            || rows(&v["origin_country"]).any(|x| x == "TR"))
                            && (genre.is_empty()
                                || rows(&v["genre_ids"]).any(|x| x.as_u64() == genre.parse().ok())))
                })
                .map(|v| tm(v, series))
                .collect();
            (!list.is_empty()).then_some(list)
        },
    )
    .await
}

/// An empty ranking signals a popularity fallback, never a fabricated time window.
pub async fn explore(
    kind: &str,
    local: bool,
    genre: usize,
    week: bool,
) -> (Vec<Record>, Vec<Record>) {
    let &(name, movie, tv) = GENRES.get(genre).unwrap_or(&GENRES[0]);
    let (rank, pop) = if kids::on() {
        if kind == "anime" {
            tokio::join!(kids::anime(genre, false), kids::anime(genre, true))
        } else {
            let series = kind == "series";
            tokio::join!(kids::list(series, local, genre, false), kids::list(series, local, genre, true))
        }
    } else if kind == "anime" {
        tokio::join!(anime_list(false, name), anime_list(true, name))
    } else {
        let series = kind == "series";
        let id = if series { tv } else { movie };
        let (rank, pop) = tokio::join!(
            tm_list(series, local, id, if week { "week" } else { "day" }),
            tm_list(series, local, id, "popular")
        );
        (
            rank,
            match pop {
                Some(p) => Some(p),
                None => cine_list(kind, local, name).await,
            },
        )
    };
    let clean = |list: Option<Vec<Record>>| {
        list.unwrap_or_default()
            .into_iter()
            .filter(|r| !r.title.is_empty() && !r.poster.is_empty())
            .collect()
    };
    (clean(rank), clean(pop))
}

/// The trending response lacks logos. Reuse a matching detail without a lookup.
pub async fn cached_tm_logo(series: bool, id: &str) -> Option<String> {
    let kind = if series { "tv" } else { "movie" };
    let number = id.parse::<u64>().ok()?;
    let r = cached(format!("tm:{kind}:{number}"), false, async { None }).await?.pop()?;
    (r.id == id && !r.logo.is_empty()).then_some(r.logo)
}

pub async fn discover(kind: &str) -> Option<Vec<Record>> {
    match kind {
        "anime" if kids::on() => kids::anime(0, false).await,
        "series" | "movie" if kids::on() => kids::list(kind == "series", false, 0, false).await,
        "anime" => anime_list(false, "").await,
        "series" | "movie" => cine_list(kind, false, "").await,
        _ => None,
    }
}

async fn cinemeta(title: &str, y: i64, series: bool, imdb: Option<&str>) -> Option<Record> {
    let kind = if series { "series" } else { "movie" };
    let id = if let Some(id) = imdb {
        id.to_owned()
    } else {
        if y <= 0 {
            return None;
        }
        let list = cached(format!("cine:{kind}:{title}"), true, async {
            let mut url = Url::parse(&format!("{CINE}/catalog/{kind}/top")).ok()?;
            url.path_segments_mut()
                .ok()?
                .push(&format!("search={title}.json"));
            let data = request(url.as_str(), &[], None).await?;
            Some(rows(data.get("metas")?).take(40).map(cine).collect())
        })
        .await?;
        list.into_iter()
            .find(|r| same_title(title, y, &r.title, r.year))?
            .id
    };
    let n = id.strip_prefix("tt")?;
    if !(5..=12).contains(&n.len()) || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let r = cached(format!("cine:{kind}:{id}"), false, async {
        let data = request(&format!("https://cinemeta-live.strem.io/meta/{kind}/{id}.json"), &[], None).await?;
        Some(vec![cine(data.get("meta")?)])
    })
    .await?
    .pop()?;
    (r.id == id && same_title(title, y, &r.title, r.year)).then_some(r)
}
async fn tmdb(
    title: &str,
    y: i64,
    series: bool,
    known: Option<&str>,
    season: Option<i32>,
) -> Option<Record> {
    if SEALED.lock().ok()?.is_empty() {
        return None;
    }
    let kind = if series { "tv" } else { "movie" };
    let id = if let Some(id) = known {
        id.parse::<u64>().ok()?
    } else {
        if y <= 0 {
            return None;
        }
        let list = cached(format!("tm:{kind}:{title}"), true, async {
            let data = request(
                &format!("{TMDB}/search/{kind}"),
                &[("query", title), ("language", "tr-TR")],
                None,
            )
            .await?;
            let complete_search = data["total_pages"].as_u64() == Some(1);
            Some(rows(data.get("results")?).map(|v| Record {
                complete_search, ..tm(v, series)
            }).collect())
        })
        .await?;
        list.into_iter()
            .find(|r| same_title(title, y, &r.title, r.year))?
            .id
            .parse()
            .ok()?
    };
    let mut r = cached(format!("tm:{kind}:{id}"), false, async {
        let data = request(
            &format!("{TMDB}/{kind}/{id}"),
            &[
                ("language", "tr-TR"),
                ("append_to_response", "images,credits,similar"),
                ("include_image_language", "tr,en,null"),
            ],
            None,
        )
        .await?;
        Some(vec![tm(&data, series)])
    })
    .await?
    .pop()?;
    if r.id != id.to_string() || !same_title(title, y, &r.title, r.year) {
        return None;
    }
    if let Some(s) = season.filter(|s| series && *s >= 0) {
        if let Some(mut records) = cached(format!("season:{id}:{s}"), false, async {
            let v = request(
                &format!("{TMDB}/tv/{id}/season/{s}"),
                &[("language", "tr-TR")],
                None,
            )
            .await?;
            let stills = rows(v.get("episodes")?)
                .filter_map(|e| {
                    let path = tm_image(&e["still_path"], 780);
                    if path.is_empty() {
                        return None;
                    }
                    Some((s, e["episode_number"].as_i64()? as i32, path))
                })
                .collect();
            Some(vec![Record {
                stills,
                ..Default::default()
            }])
        })
        .await
        {
            if let Some(season) = records.pop() {
                r.stills = season.stills
            }
        }
    }
    Some(r)
}
pub async fn lookup(
    title: &str,
    y: i64,
    series: bool,
    imdb: Option<&str>,
    tm: Option<&str>,
    season: Option<i32>,
) -> Option<Record> {
    if y <= 0
        || title.len() > 240
        || title.contains("://")
        || title.contains('?')
        || normalized(title).is_empty()
    {
        return None;
    }
    let (primary, fallback) = tokio::join!(
        tmdb(title, y, series, tm, season),
        cinemeta(title, y, series, imdb)
    );
    let Some(mut r) = primary else {
        return fallback;
    };
    r.localized_plot = !r.plot.trim().is_empty();
    if let Some(other) = fallback {
        if r.logo.is_empty() {
            r.logo = other.logo
        }
        if r.backdrop.is_empty() {
            r.backdrop = other.backdrop
        }
        if r.plot.is_empty() {
            r.plot = other.plot
        }
        if r.cast.is_empty() { r.cast = other.cast; }
        if r.crew.is_empty() { r.crew = other.crew; }
        if r.similar.is_empty() { r.similar = other.similar; }
        r.stills.extend(other.stills);
    }
    Some(r)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn region_requires_exact_country() {
        assert!(matches_region(&json!({"country":"Germany, Türkiye"})));
        assert!(!matches_region(
            &json!({"country":"United States","language":"Turkish"})
        ));
    }
    #[test]
    fn same_title_rejects_sequels_remakes_and_missing_year() {
        assert!(same_title("Dune: Part Two", 2024, "Dune Part Two", 2023));
        assert!(!same_title("Dune", 2021, "Dune Part Two", 2021));
        assert!(!same_title("Dune", 2021, "Dune", 1984));
        assert!(!same_title("Dune", 0, "Dune", 2021));
    }
    #[test]
    fn logo_language_and_png() {
        let mut logos = json!([{"iso_639_1":null,"file_path":"/base.png"},{"iso_639_1":"en","file_path":"/en.png"},{"iso_639_1":"tr","file_path":"/tr.svg"}]);
        for name in ["tr", "en", "base"] {
            assert_eq!(
                logo(&logos),
                format!("https://image.tmdb.org/t/p/w500/{name}.png")
            );
            logos.as_array_mut().unwrap().pop();
        }
    }
    #[cfg(windows)]
    #[test]
    fn key_is_sealed_and_invalid_input_is_rejected() {
        let secret = "a".repeat(32);
        let sealed = protect(&secret).unwrap();
        assert_ne!(sealed, secret.as_bytes());
        assert_eq!(seal::open(&sealed).unwrap(), secret.as_bytes());
        assert!(protect("bad input").is_none());
        assert!(protect("").unwrap().is_empty());
    }

    #[test]
    fn cinemeta_episode_and_artwork_filter() {
        let record = cine(&json!({"name":"Test","releaseInfo":"2008–2013",
            "background":"https://images.metahub.space/bg.jpg?token=private",
            "videos":[{"episode":2,"season":1,"thumbnail":"https://episodes.metahub.space/a.jpg"}]}));
        assert_eq!(record.year, 2008);
        assert_eq!(
            record.still(1, 2),
            Some("https://episodes.metahub.space/a.jpg")
        );
        assert_eq!(record.still(2, 1), None);
        assert!(record.backdrop.is_empty());
    }

    #[test]
    fn metadata_cache_excludes_credentials() {
        let dir = std::env::temp_dir().join(format!(
            "ks-meta-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let fake = "synthetic-secret";
        let v = json!({"title":"Test","api_key":fake,"poster_path":"/p.png?api_key=synthetic-secret","credits":{"cast":[{"name":"Test","token":fake}]}});
        let id = digest("tm:movie:1");
        store(&dir, &id, &[tm(&v, false)]).unwrap();
        let bytes = std::fs::read_to_string(dir.join(format!("{id}.json"))).unwrap();
        assert!(!bytes.contains(fake) && !bytes.contains("api_key"));
        assert_eq!(id.len(), 64);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
