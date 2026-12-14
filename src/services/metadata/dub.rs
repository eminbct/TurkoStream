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
}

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

    async fn fetch_wikidata(&self, imdb: &str) -> Option<Titles> {
        if !valid_imdb(imdb) {
            return None;
        }
        let _permit = LIMIT.acquire().await.ok()?;
        let client = CLIENT.as_ref()?;
        let sparql = format!(
            r#"SELECT ?l WHERE {{ ?i wdt:P345 "{imdb}"; rdfs:label ?l. FILTER(LANG(?l) = "tr") }} LIMIT 1"#
        );
        let mut response = client
            .get("https://query.wikidata.org/sparql")
            .query(&[("format", "json"), ("query", sparql.as_str())])
            .header(
                reqwest::header::USER_AGENT,
                "TurkoStream/0.2 (desktop media player)",
            )
            .header(reqwest::header::ACCEPT, "application/sparql-results+json")
            .timeout(Duration::from_millis(2500))
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?;
        let mut buf = Vec::new();
        while let Some(chunk) = response.chunk().await.ok()? {
            if buf.len() + chunk.len() > 1_000_000 {
                return None;
            }
            buf.extend_from_slice(&chunk);
        }
        let data: Value = serde_json::from_slice(&buf).ok()?;
        let local = parse_wikidata_label(&data)?;
        Some(Titles {
            id: String::new(),
            local,
            original: self.title.to_owned(),
            year: self.year,
        })
    }

    async fn fetch(&self) -> Option<Titles> {
        if let Some(titles) = self.fetch_tmdb().await {
            return Some(titles);
        }
        let imdb = self.imdb.filter(|id| valid_imdb(id))?;
        self.fetch_wikidata(imdb).await
    }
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

type Cell = Arc<OnceCell<(Instant, Option<Titles>)>>;
static CACHE: Mutex<VecDeque<(String, Cell)>> = Mutex::new(VecDeque::new());

async fn shared(key: String, fetch: impl Future<Output = Option<Titles>>) -> Option<Titles> {
    let cell = {
        let mut cache = CACHE.lock().ok()?;
        cache.retain(|(_, c)| {
            c.get().is_none_or(|(at, result)| {
                at.elapsed() < Duration::from_secs(if result.is_some() { 3600 } else { 90 })
            })
        });
        if let Some((_, c)) = cache.iter().find(|(k, _)| k == &key) {
            c.clone()
        } else {
            if cache.len() >= 64 {
                let i = cache.iter().position(|(_, c)| Arc::strong_count(c) == 1)?;
                cache.remove(i);
            }
            let cell = Arc::new(OnceCell::new());
            cache.push_back((key, cell.clone()));
            cell
        }
    };
    // The last cancelled waiter drops the HTTP future. A later caller can retry.
    cell.get_or_init(|| async {
        let result = tokio::time::timeout(Duration::from_secs(5), fetch)
            .await
            .ok()
            .flatten();
        (Instant::now(), result)
    })
    .await
    .1
    .clone()
}

pub(crate) async fn lookup(
    title: &str,
    year: Option<i32>,
    series: bool,
    tmdb: Option<&str>,
    imdb: Option<&str>,
) -> Option<Titles> {
    if !valid(title) {
        return None;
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
    shared(key, work.fetch()).await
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
                None
            })
        };
        tokio::join!(get(), get());
        get().await;
        assert_eq!(n.load(Ordering::Relaxed), 1);
        let cancelled = shared("cancel".into(), std::future::pending());
        tokio::select! { biased; _ = cancelled => panic!(), _ = tokio::task::yield_now() => () }
        assert!(shared("cancel".into(), async { None }).await.is_none());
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
}
