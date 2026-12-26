//! Turkish titles for Fusion only. Never relax the catalogue's same_title check.
use super::*;
use std::sync::Arc;
use tokio::sync::OnceCell;

#[derive(Clone, Debug)]
pub(crate) struct Titles {
    pub id: String,
    pub local: String,
    pub original: String,
    pub year: i64,
    /// Empty when the source gave none.
    pub imdb: String,
}

/// No source could answer (network, rate limit): not the same as "no Turkish
/// name", never remembered as one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Unavailable;

type Answer = Result<Option<Titles>, Unavailable>;

const JUSTWATCH: &str = "https://apis.justwatch.com/graphql";
const JUSTWATCH_QUERY: &str = r#"query S($q:String!){popularTitles(country:TR,first:8,filter:{searchQuery:$q}){edges{node{objectType content(country:TR,language:"tr"){title originalTitle originalReleaseYear externalIds{imdbId tmdbId}} en:content(country:US,language:"en"){title}}}}}"#;
/// Wikidata is asked only when the first source has not answered by then.
const HEDGE: Duration = Duration::from_millis(700);
/// Once a source says "same name in Turkish", the others get this much more.
const SECOND_OPINION: Duration = Duration::from_millis(1200);
/// All sources with their repeats; a slow line needs more than one round trip.
const TOTAL: Duration = Duration::from_secs(16);

pub(crate) fn fold(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .map(|c| if c == 'ı' { 'i' } else { c })
        .filter(|c| *c != '\u{307}')
        .collect()
}

pub(crate) fn valid(name: &str) -> bool {
    name.len() <= 240
        && !name.contains(['?', '/', '\\'])
        && !name.chars().any(char::is_control)
        && !fold(name).is_empty()
}

struct Work<'a> {
    title: &'a str,
    year: i64,
    series: bool,
    tmdb: Option<&'a str>,
    imdb: Option<&'a str>,
}

impl Work<'_> {
    fn select(&self, records: &[Record]) -> Option<Titles> {
        let mut matches = records.iter().filter(|r| {
            r.id.parse::<u64>().is_ok_and(|id| id > 0)
                && self.tmdb.is_none_or(|id| id == r.id)
                && (1880..=2200).contains(&r.year)
                && (self.year == 0 || r.year.abs_diff(self.year) <= 1)
                && valid(&r.title)
                && valid(&r.original)
                && (self.tmdb.is_some()
                    || self.imdb.is_some()
                    || (self.year > 0 && normalized(self.title) == normalized(&r.original)))
        });
        let r = matches.next()?;
        if matches
            .any(|other| other.id != r.id || other.title != r.title || other.original != r.original)
        {
            return None;
        }
        Some(Titles {
            id: r.id.clone(),
            local: r.title.clone(),
            original: r.original.clone(),
            year: r.year,
            imdb: self.imdb.unwrap_or_default().to_owned(),
        })
    }

    fn parse(&self, data: &Value) -> Option<Titles> {
        let kind = if self.series { "tv" } else { "movie" };
        let list = if self.tmdb.is_some() {
            if let Some(imdb) = self.imdb {
                if data["external_ids"]["imdb_id"].as_str() != Some(imdb) {
                    return None;
                }
            }
            std::slice::from_ref(data)
        } else if self.imdb.is_some() {
            data[format!("{kind}_results")].as_array()?.as_slice()
        } else {
            data["results"].as_array()?.as_slice()
        };
        let mut records = Vec::new();
        for v in list {
            if !v["media_type"].is_null() && v["media_type"] != kind {
                continue;
            }
            let mut r = tm(v, self.series);
            if r.title.is_empty() || fold(&r.title) == fold(&r.original) {
                let key = if self.series { "name" } else { "title" };
                if let Some(local) = rows(&v["translations"]["translations"])
                    .filter(|t| t["iso_639_1"] == "tr" && t["iso_3166_1"] == "TR")
                    .map(|t| text(&t["data"][key]))
                    .find(|s| valid(s))
                {
                    r.title = local;
                }
            }
            records.push(r);
        }
        self.select(&records)
    }

    async fn fetch_tmdb(&self) -> Option<Titles> {
        let kind = if self.series { "tv" } else { "movie" };
        let year_str = self.year.to_string();
        let mut params = vec![("language", "tr-TR")];
        let path = if let Some(id) = self.tmdb {
            if self.imdb.is_none() {
                if let Some(hit) = cached(format!("tm:{kind}:{id}"), false, async { None })
                    .await
                    .and_then(|rs| self.select(&rs))
                {
                    if fold(&hit.local) != fold(&hit.original) {
                        return Some(hit);
                    }
                }
            }
            params.push(("append_to_response", "external_ids,translations"));
            format!("{kind}/{id}")
        } else if let Some(id) = self.imdb {
            params.push(("external_source", "imdb_id"));
            format!("find/{id}")
        } else {
            if self.year <= 0 {
                return None;
            }
            if let Some(records) =
                cached(format!("tm:{kind}:{}", self.title), true, async { None }).await
            {
                if records.first().is_some_and(|r| r.complete_search) {
                    return self.select(&records);
                }
            }
            params.push(("query", self.title));
            params.push((
                if self.series {
                    "first_air_date_year"
                } else {
                    // `year` matches any release date (regional ones too),
                    // looser than `primary_release_year` for the ±1 tolerance.
                    "year"
                },
                year_str.as_str(),
            ));
            format!("search/{kind}")
        };
        if SEALED.lock().ok()?.is_empty() {
            return None;
        }
        self.parse(&request(&format!("{TMDB}/{path}"), &params, None).await?)
    }

    /// JustWatch's Turkish catalogue: the local title with its original,
    /// English title, year and ids in one answer, found by name alone.
    fn parse_justwatch(&self, names: &[String], data: &Value) -> Option<Titles> {
        let kind = if self.series { "SHOW" } else { "MOVIE" };
        let mut hits: Vec<(bool, Titles)> = Vec::new();
        for node in rows(&data["data"]["popularTitles"]["edges"]).map(|e| &e["node"]) {
            let c = &node["content"];
            let (local, native, english) = (text(&c["title"]), text(&c["originalTitle"]), text(&node["en"]["title"]));
            let (year, imdb, tmdb) = (
                c["originalReleaseYear"].as_i64().unwrap_or(0),
                text(&c["externalIds"]["imdbId"]),
                text(&c["externalIds"]["tmdbId"]),
            );
            if node["objectType"] != kind || !valid(&local) {
                continue;
            }
            // A known id decides, both ways; the name and year only without one.
            let conflict = |ours: Option<&str>, theirs: &str| ours.is_some_and(|o| !theirs.is_empty() && o != theirs);
            let agree = |ours: Option<&str>, theirs: &str| ours.is_some_and(|o| o == theirs);
            if conflict(self.imdb, &imdb) || conflict(self.tmdb, &tmdb) {
                continue;
            }
            let by_id = agree(self.imdb, &imdb) || agree(self.tmdb, &tmdb);
            let by_name = self.year > 0
                && year.abs_diff(self.year) <= 1
                && [&local, &native, &english].iter().any(|t| {
                    let t = normalized(t);
                    !t.is_empty() && names.iter().any(|n| normalized(n) == t)
                });
            if !by_id && !by_name {
                continue;
            }
            // The other name worth searching: English, or the native one in
            // Latin letters when the Turkish catalogue keeps the English name
            // ("Attack on Titan" / "Shingeki no Kyojin").
            let latin = native.chars().filter(|c| c.is_alphabetic()).all(|c| c < '\u{250}');
            let original = if valid(&english) && fold(&english) != fold(&local) {
                english
            } else if valid(&native) && latin {
                native
            } else {
                local.clone()
            };
            hits.push((by_id, Titles {
                id: if tmdb.parse::<u64>().is_ok_and(|n| n > 0) { tmdb } else { String::new() },
                local,
                original,
                year: if self.year > 0 { self.year } else { year },
                imdb: if valid_imdb(&imdb) { imdb } else { String::new() },
            }));
        }
        if let Some(i) = hits.iter().position(|(by_id, _)| *by_id) {
            return Some(hits.swap_remove(i).1);
        }
        // Two works with this name and year: no guess.
        (hits.len() == 1).then(|| hits.remove(0).1)
    }

    async fn fetch_justwatch(&self) -> Answer {
        let names = crate::services::smartskip::online::title_variants(self.title, None).0;
        let mut asked = vec![self.title.trim().to_owned()];
        // A bilingual or noisy name: its cleaned parts, one after the other.
        asked.extend(names.iter().filter(|n| normalized(n) != normalized(self.title)).take(2).cloned());
        for name in &asked {
            let body = json!({"query": JUSTWATCH_QUERY, "variables": {"q": name}});
            let data = ask(|c| c.post(JUSTWATCH).json(&body)).await?;
            if !data["data"]["popularTitles"]["edges"].is_array() {
                return Err(Unavailable);
            }
            if let Some(t) = self.parse_justwatch(&asked, &data) {
                return Ok(Some(t));
            }
        }
        Ok(None)
    }

    /// Wikidata by IMDb id: the ordinary API, then the query service (which
    /// is cut to one request a minute for everybody during its outages).
    async fn fetch_wikidata(&self, imdb: &str) -> Answer {
        let found = |local: String| Titles {
            id: String::new(),
            local,
            original: self.title.to_owned(),
            year: self.year,
            imdb: imdb.to_owned(),
        };
        let search = format!("haswbstatement:P345={imdb}");
        let params = [
            ("action", "query"), ("format", "json"), ("generator", "search"), ("prop", "entityterms"),
            ("wbetterms", "label"), ("wbetlanguage", "tr"), ("gsrlimit", "2"), ("gsrsearch", search.as_str()),
        ];
        if let Ok(data) = ask(|c| c.get("https://www.wikidata.org/w/api.php").query(&params)).await {
            if data["error"].is_null() {
                return Ok(parse_wikidata_terms(&data).map(found));
            }
        }
        let sparql = format!(
            r#"SELECT ?l WHERE {{ ?i wdt:P345 "{imdb}"; rdfs:label ?l. FILTER(LANG(?l) = "tr") }} LIMIT 1"#
        );
        let data = ask(|c| {
            c.get("https://query.wikidata.org/sparql")
                .query(&[("format", "json"), ("query", sparql.as_str())])
        })
        .await?;
        Ok(parse_wikidata_label(&data).map(found))
    }

    async fn fetch(&self) -> Answer {
        let tmdb = async { Ok(self.fetch_tmdb().await) };
        let wikidata = async {
            let Some(imdb) = self.imdb.filter(|id| valid_imdb(id)) else { return Ok(None) };
            tokio::time::sleep(HEDGE).await;
            self.fetch_wikidata(imdb).await
        };
        first_local(tmdb, self.fetch_justwatch(), wikidata).await
    }
}

/// All sources side by side: the first one with a Turkish name of its own
/// wins. "The same name" is kept while the others get a short second opinion.
async fn first_local(
    a: impl Future<Output = Answer>,
    b: impl Future<Output = Answer>,
    c: impl Future<Output = Answer>,
) -> Answer {
    tokio::pin!(a, b, c);
    let mut open = [true; 3];
    let (mut same, mut failed) = (None::<Titles>, false);
    let second = tokio::time::sleep(TOTAL);
    tokio::pin!(second);
    while open.contains(&true) {
        let answer = tokio::select! {
            r = &mut a, if open[0] => { open[0] = false; r }
            r = &mut b, if open[1] => { open[1] = false; r }
            r = &mut c, if open[2] => { open[2] = false; r }
            () = &mut second => { failed = true; break }
        };
        match answer {
            Ok(Some(t)) if fold(&t.local) != fold(&t.original) => return Ok(Some(t)),
            Ok(Some(t)) => {
                if same.is_none() {
                    same = Some(t);
                    second.as_mut().reset(tokio::time::Instant::now() + SECOND_OPINION);
                }
            }
            Ok(None) => {}
            Err(Unavailable) => failed = true,
        }
    }
    match same {
        Some(t) => Ok(Some(t)),
        None if failed => Err(Unavailable),
        None => Ok(None),
    }
}

/// One small public JSON answer, asked once more after a failure (the second
/// time with more room: a slow line, not a missing title). Only the title or
/// the public id leaves the device.
async fn ask(build: impl Fn(&Client) -> reqwest::RequestBuilder) -> Result<Value, Unavailable> {
    let client = CLIENT.as_ref().ok_or(Unavailable)?;
    for secs in [5, 9] {
        let once = async {
            let mut response = build(client)
                .header(reqwest::header::USER_AGENT, "TurkoStream/0.2 (desktop media player)")
                .header(reqwest::header::ACCEPT, "application/json")
                .timeout(Duration::from_secs(secs))
                .send()
                .await
                .map_err(|_| true)?;
            // Refused or limited: asking again at once only makes it worse.
            if response.status().is_client_error() {
                return Err(false);
            }
            if !response.status().is_success() {
                return Err(true);
            }
            let mut buf = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|_| true)? {
                if buf.len() + chunk.len() > 1_000_000 {
                    return Err(false);
                }
                buf.extend_from_slice(&chunk);
            }
            serde_json::from_slice(&buf).map_err(|_| false)
        };
        match once.await {
            Ok(v) => return Ok(v),
            Err(false) => break,
            Err(true) => tokio::time::sleep(Duration::from_millis(300)).await,
        }
    }
    Err(Unavailable)
}

fn parse_wikidata_terms(data: &Value) -> Option<String> {
    let label = |p: &Value| {
        let l = p["entityterms"]["label"][0].as_str()?.trim();
        valid(l).then(|| l.to_owned())
    };
    data["query"]["pages"].as_object()?.values().find_map(label)
}

fn valid_imdb(id: &str) -> bool {
    let Some(digits) = id.strip_prefix("tt") else {
        return false;
    };
    (7..=9).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
}

fn parse_wikidata_label(data: &Value) -> Option<String> {
    let binding = data["results"]["bindings"].as_array()?.first()?.get("l")?;
    if binding
        .get("xml:lang")
        .and_then(Value::as_str)
        .is_some_and(|l| !l.eq_ignore_ascii_case("tr"))
    {
        return None;
    }
    let label = binding.get("value")?.as_str()?.trim();
    valid(label).then(|| label.to_owned())
}

type Cell = Arc<OnceCell<(Instant, Answer)>>;
static CACHE: Mutex<VecDeque<(String, Cell)>> = Mutex::new(VecDeque::new());

fn keep(answer: &Answer) -> Duration {
    Duration::from_secs(match answer {
        Ok(Some(_)) => 3600,
        Ok(None) => 90,
        // Only so that providers asking together do not repeat a dead request.
        Err(Unavailable) => 4,
    })
}

async fn shared(key: String, fetch: impl Future<Output = Answer>) -> Answer {
    let cell = {
        let mut cache = CACHE.lock().map_err(|_| Unavailable)?;
        cache.retain(|(_, c)| c.get().is_none_or(|(at, result)| at.elapsed() < keep(result)));
        if let Some((_, c)) = cache.iter().find(|(k, _)| k == &key) {
            c.clone()
        } else {
            if cache.len() >= 64 {
                let i = cache.iter().position(|(_, c)| Arc::strong_count(c) == 1).ok_or(Unavailable)?;
                cache.remove(i);
            }
            let cell = Arc::new(OnceCell::new());
            cache.push_back((key, cell.clone()));
            cell
        }
    };
    // The last cancelled waiter drops the HTTP future. A later caller can retry.
    cell.get_or_init(|| async { (Instant::now(), fetch.await) }).await.1.clone()
}

/// Found names stay on disk for three days: a bad line later costs nothing.
async fn stored(key: &str, fetch: impl Future<Output = Answer>) -> Answer {
    let mut answer = Ok(None);
    let slot = &mut answer;
    let hit = cached(format!("dub-title:{key}"), false, async move {
        *slot = fetch.await;
        let t = slot.as_ref().ok()?.as_ref()?;
        Some(vec![Record {
            id: t.id.clone(), title: t.local.clone(), original: t.original.clone(), year: t.year, imdb: t.imdb.clone(),
            ..Record::default()
        }])
    })
    .await;
    match hit.and_then(|r| r.into_iter().next()) {
        Some(r) if valid(&r.title) => Ok(Some(Titles { id: r.id, local: r.title, original: r.original, year: r.year, imdb: r.imdb })),
        _ => answer,
    }
}

pub(crate) async fn lookup(
    title: &str,
    year: Option<i32>,
    series: bool,
    tmdb: Option<&str>,
    imdb: Option<&str>,
) -> Answer {
    if !valid(title) {
        return Ok(None);
    }
    let year = i64::from(year.unwrap_or_default());
    let work = Work {
        title,
        year,
        series,
        tmdb,
        imdb,
    };
    let name = if tmdb.is_none() && imdb.is_none() {
        normalized(title)
    } else {
        String::new()
    };
    let key = digest(&format!("tr-TR:{series}:{tmdb:?}:{imdb:?}:{year}:{name}"));
    shared(key.clone(), stored(&key, work.fetch())).await
}

#[cfg(test)]
pub(crate) fn fixture(series: bool, name: &str, year: i64, data: &Value) -> Option<Titles> {
    let work = Work {
        title: name,
        year,
        series,
        tmdb: Some("123"),
        imdb: None,
    };
    let record = tm(data, series);
    assert!(!same_title(name, year, &record.title, record.year));
    work.parse(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dub_identity_guards() {
        let movie = json!({"id":123,"title":"Amerikan Pastası","original_title":"American Pie","release_date":"1999-07-09"});
        let mut work = Work {
            title: "American Pie",
            year: 1999,
            series: false,
            tmdb: None,
            imdb: None,
        };
        let search = |items: Value| json!({"total_pages":1,"results":items});
        assert_eq!(
            work.parse(&search(json!([movie]))).unwrap().local,
            "Amerikan Pastası"
        );
        let mut other = movie.clone();
        other["id"] = json!(124);
        assert!(work.parse(&search(json!([movie, other]))).is_none());
        work.title = "American Pie 2";
        assert!(work.parse(&search(json!([movie]))).is_none());
        work.title = "American Pie";
        work.imdb = Some("tt0123456");
        assert!(work.parse(&json!({"tv_results":[movie]})).is_none());
        assert!(work.parse(&json!({"movie_results":[movie]})).is_some());
        work.tmdb = Some("123");
        assert!(work.parse(&movie).is_none());
        work.imdb = None;
        assert!(work.parse(&other).is_none());
        assert!(work.parse(&json!({"id":123,"title":true})).is_none());
        work.series = true;
        assert!(work.parse(&movie).is_none());
        assert_eq!(fold("I.İ-ı!i"), "iiii");
    }

    #[tokio::test]
    async fn dub_shared_request_and_negative_cache() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let n = AtomicUsize::new(0);
        let get = || {
            shared("fixture".into(), async {
                n.fetch_add(1, Ordering::Relaxed);
                tokio::task::yield_now().await;
                Ok(None)
            })
        };
        let _ = tokio::join!(get(), get());
        let _ = get().await;
        assert_eq!(n.load(Ordering::Relaxed), 1);
        let cancelled = shared("cancel".into(), std::future::pending());
        tokio::select! { biased; _ = cancelled => panic!(), _ = tokio::task::yield_now() => () }
        assert_eq!(shared("cancel".into(), async { Err(Unavailable) }).await.err(), Some(Unavailable));
    }

    #[test]
    fn dub_accepts_multipage_and_year_tolerance() {
        let movie = json!({"id":123,"title":"Amerikan Pastası","original_title":"American Pie","release_date":"1999-07-09"});
        let mut work = Work {
            title: "American Pie",
            year: 1999,
            series: false,
            tmdb: None,
            imdb: None,
        };
        let multi = json!({"total_pages":5,"results":[movie]});
        assert_eq!(work.parse(&multi).unwrap().local, "Amerikan Pastası");
        work.year = 2000;
        assert_eq!(work.parse(&multi).unwrap().local, "Amerikan Pastası");
        work.year = 2001;
        assert!(work.parse(&multi).is_none());
    }

    #[test]
    fn dub_wikidata_json_parse_and_imdb_validation() {
        let sparql = json!({
            "head": { "vars": ["l"] },
            "results": {
                "bindings": [
                    {
                        "l": {
                            "xml:lang": "tr",
                            "type": "literal",
                            "value": "Örümcek-Adam: Eve Dönüş Yok"
                        }
                    }
                ]
            }
        });
        assert_eq!(
            parse_wikidata_label(&sparql).as_deref(),
            Some("Örümcek-Adam: Eve Dönüş Yok")
        );
        assert!(parse_wikidata_label(&json!({"results":{"bindings":[]}})).is_none());
        assert!(valid_imdb("tt10872600"));
        assert!(valid_imdb("tt1234567"));
        assert!(valid_imdb("tt123456789"));
        assert!(!valid_imdb("tt12"));
        assert!(!valid_imdb("tt12345678901"));
        assert!(!valid_imdb("nm1234567"));
        assert!(!valid_imdb("tt1234567\" } UNION { ?x ?y ?z"));
    }

    fn named(local: &str, original: &str) -> Titles {
        Titles { id: "1".into(), local: local.into(), original: original.into(), year: 2000, imdb: String::new() }
    }

    #[tokio::test]
    async fn dub_sources_race_and_failure_is_not_a_miss() {
        let after = |ms: u64, a: Answer| async move { tokio::time::sleep(Duration::from_millis(ms)).await; a };
        // A dead source does not hide the one that answers.
        let r = first_local(after(1, Err(Unavailable)), after(60, Ok(Some(named("Başlangıç", "Inception")))), after(2, Ok(None))).await;
        assert_eq!(r.unwrap().unwrap().local, "Başlangıç");
        // "Same name" waits briefly for a real Turkish one, not for a hung source.
        let r = first_local(after(1, Ok(Some(named("Dexter", "Dexter")))), after(200, Ok(Some(named("Kara", "Dexter")))), after(2, Ok(None))).await;
        assert_eq!(r.unwrap().unwrap().local, "Kara");
        let t = Instant::now();
        let r = first_local(after(1, Ok(Some(named("Dexter", "Dexter")))), std::future::pending(), std::future::pending()).await;
        assert_eq!(r.unwrap().unwrap().local, "Dexter");
        assert!(t.elapsed() < Duration::from_secs(2));
        // Nobody answered: unavailable. Everybody said no: a real miss.
        assert_eq!(first_local(after(1, Ok(None)), after(1, Err(Unavailable)), after(1, Ok(None))).await.err(), Some(Unavailable));
        assert!(first_local(after(1, Ok(None)), after(1, Ok(None)), after(1, Ok(None))).await.unwrap().is_none());
        assert!(keep(&Err(Unavailable)) < keep(&Ok(None)));
    }

    #[test]
    fn dub_justwatch_identity() {
        let node = |kind: &str, tr: &str, orig: &str, en: &str, year: i64, imdb: &str, tmdb: &str| json!({"node":{"objectType":kind,
            "content":{"title":tr,"originalTitle":orig,"originalReleaseYear":year,"externalIds":{"imdbId":imdb,"tmdbId":tmdb}},"en":{"title":en}}});
        let data = |n: Vec<Value>| json!({"data":{"popularTitles":{"edges":n}}});
        let work = |title: &'static str, year, series, imdb| Work { title, year, series, tmdb: None, imdb };
        let parse = |w: &Work, d: &Value| w.parse_justwatch(&[w.title.to_owned()], d);
        let alone = data(vec![
            node("MOVIE", "Evde Tek Başına 2", "Home Alone 2", "Home Alone 2", 1992, "tt0104431", "772"),
            node("SHOW", "Evde Tek", "Home Alone", "Home Alone", 1990, "tt9999999", "9"),
            node("MOVIE", "Evde Tek Başına", "Home Alone", "Home Alone", 1990, "tt0099785", "771"),
        ]);
        let t = parse(&work("Home Alone", 1990, false, None), &alone).unwrap();
        assert_eq!((t.local.as_str(), t.id.as_str(), t.imdb.as_str()), ("Evde Tek Başına", "771", "tt0099785"));
        // Another year, an unknown year or another id: nothing is guessed.
        assert!(parse(&work("Home Alone", 2005, false, None), &alone).is_none());
        assert!(parse(&work("Home Alone", 0, false, None), &alone).is_none());
        assert!(parse(&work("Home Alone", 1990, false, Some("tt0000001")), &alone).is_none());
        // The id decides without name or year.
        assert_eq!(parse(&work("Kevin", 0, false, Some("tt0099785")), &alone).unwrap().local, "Evde Tek Başına");
        // Two works of the same name and year.
        let twins = data(vec![node("MOVIE", "Sapık", "Hope", "Hope", 2020, "tt1000001", "1"), node("MOVIE", "Umut", "Hope", "Hope", 2020, "tt1000002", "2")]);
        assert!(parse(&work("Hope", 2020, false, None), &twins).is_none());
        // The Turkish catalogue keeps the English name: the romaji is the other query.
        let anime = data(vec![node("SHOW", "Attack on Titan", "Shingeki no Kyojin", "Attack on Titan", 2013, "tt2560140", "1429")]);
        assert_eq!(parse(&work("Attack on Titan", 2013, true, None), &anime).unwrap().original, "Shingeki no Kyojin");
        let native = data(vec![node("SHOW", "One Piece", "ワンピース", "One Piece", 1999, "tt0388629", "37854")]);
        assert_eq!(parse(&work("One Piece", 1999, true, None), &native).unwrap().original, "One Piece");
        assert_eq!(parse_wikidata_terms(&json!({"query":{"pages":{"1":{"entityterms":{"label":["Kara Şövalye"]}}}}})).as_deref(), Some("Kara Şövalye"));
        assert!(parse_wikidata_terms(&json!({"batchcomplete":""})).is_none());
    }

    /// Network: TURKOSTREAM_NET_TESTS=1, `--ignored`.
    #[tokio::test]
    #[ignore = "network"]
    async fn dub_titles_live() {
        for (title, year, series, want) in [
            ("Home Alone", 1990, false, "Evde Tek Başına"), ("The Polar Express", 2004, false, "Kutup Ekspresi"),
            ("The Vampire Diaries", 2009, true, "Vampir Günlükleri"), ("Supernatural", 2005, true, "Doğaüstü"),
            ("Avengers: Endgame", 2019, false, "Avengers: Son Oyun"),
        ] {
            let w = Work { title, year, series, tmdb: None, imdb: None };
            let t = Instant::now();
            let got = w.fetch().await;
            println!("{title}: {got:?} {} ms", t.elapsed().as_millis());
            assert_eq!(got.unwrap().unwrap().local, want);
        }
        let w = Work { title: "x", year: 2008, series: false, tmdb: None, imdb: Some("tt0468569") };
        println!("wikidata: {:?}", w.fetch_wikidata("tt0468569").await);
    }
}
