//! What a child's profile is offered. TMDB is asked only for titles rated for
//! children; Cinemeta, which knows no age rating, only for its "Family" genre.
use super::{cached, cine_list, request, rows, showcase, tm, Record, GENRES, TMDB};
use std::sync::atomic::{AtomicBool, Ordering};

static ON: AtomicBool = AtomicBool::new(false);

pub fn set(on: bool) {
    ON.store(on, Ordering::Relaxed);
}

pub fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

/// Horror, thriller, crime, war and romance are left out even where a family
/// film carries the genre as well.
const FILMS_WITHOUT: &str = "27,53,80,10752,10749";
/// Crime, war, talk shows, soaps, news and reality shows.
const SERIES_WITHOUT: &str = "80,10768,10767,10766,10763,10764";
/// Genres of Cinemeta that rule a title out.
const UNSUITED: [&str; 9] = ["Horror", "Thriller", "Crime", "War", "Romance", "Adult", "Erotic", "Reality-TV", "Talk-Show"];

/// The TMDB question for one list. `genre` is asked on top of the age rule;
/// `origin` is a country code or empty, and "JP" means anime.
fn query(series: bool, origin: &str, genre: &str, popular: bool) -> Vec<(&'static str, String)> {
    let mut q = vec![
        ("language", "tr-TR".to_owned()),
        ("include_adult", "false".into()),
        ("sort_by", if popular { "vote_count.desc" } else { "popularity.desc" }.into()),
    ];
    let mut genres: Vec<&str> = Vec::new();
    if series {
        // TMDB cannot filter series by age rating; "Kids" is its genre for them.
        genres.push("10762");
        q.push(("without_genres", SERIES_WITHOUT.into()));
    } else {
        // Animation alone says nothing about the age: "Family" does.
        genres.push("10751");
        q.push(("without_genres", FILMS_WITHOUT.into()));
        q.push(("certification_country", "US".into()));
        q.push(("certification.lte", "PG".into()));
    }
    if origin == "JP" {
        genres.push("16");
    }
    if !origin.is_empty() {
        q.push(("with_origin_country", origin.into()));
    }
    if !genre.is_empty() && !genres.contains(&genre) {
        genres.push(genre);
    }
    q.push(("with_genres", genres.join(",")));
    q
}

async fn tm_kids(series: bool, origin: &str, genre: &str, popular: bool) -> Option<Vec<Record>> {
    if !showcase::has_key() {
        return None;
    }
    let kind = if series { "tv" } else { "movie" };
    cached(format!("kids:{kind}:{origin}:{genre}:{popular}"), true, async {
        let q = query(series, origin, genre, popular);
        let q: Vec<(&str, &str)> = q.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let v = request(&format!("{TMDB}/discover/{kind}"), &q, None).await?;
        let list: Vec<_> = rows(v.get("results")?).filter(|v| v["adult"] != true).map(|v| tm(v, series)).collect();
        (!list.is_empty()).then_some(list)
    })
    .await
}

/// Neither an unsuited genre nor an unknown one.
fn suited(r: &Record) -> bool {
    r.genres.iter().any(|g| g == "Family") && !r.genres.iter().any(|g| UNSUITED.contains(&g.as_str()))
}

/// `genre`: its place in `GENRES`.
pub(super) async fn list(series: bool, local: bool, genre: usize, popular: bool) -> Option<Vec<Record>> {
    let &(name, movie, tv) = GENRES.get(genre).unwrap_or(&GENRES[0]);
    if let Some(l) = tm_kids(series, if local { "TR" } else { "" }, if series { tv } else { movie }, popular).await {
        return Some(l);
    }
    let list = cine_list(if series { "series" } else { "movie" }, local, "Family").await?;
    Some(list.into_iter().filter(|r| suited(r) && (name.is_empty() || r.genres.iter().any(|g| g == name))).collect())
}

/// AniList has no age rating, so without a TMDB key there is no list.
pub(super) async fn anime(genre: usize, popular: bool) -> Option<Vec<Record>> {
    tm_kids(true, "JP", GENRES.get(genre).unwrap_or(&GENRES[0]).2, popular).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kids_queries_carry_the_age_rule() {
        let get = |q: &[(&str, String)], k: &str| q.iter().find(|x| x.0 == k).map(|x| x.1.clone()).unwrap_or_default();
        let film = query(false, "TR", "28", true);
        assert_eq!(get(&film, "include_adult"), "false");
        assert_eq!((get(&film, "certification_country").as_str(), get(&film, "certification.lte").as_str()), ("US", "PG"));
        assert_eq!(get(&film, "with_genres"), "10751,28", "both genres, not either");
        assert_eq!(get(&film, "with_origin_country"), "TR");
        assert!(get(&film, "without_genres").split(',').any(|g| g == "27"));
        let show = query(true, "", "", false);
        assert_eq!((get(&show, "include_adult").as_str(), get(&show, "with_genres").as_str()), ("false", "10762"));
        let anime = query(true, "JP", "16", false);
        assert_eq!((get(&anime, "with_genres").as_str(), get(&anime, "with_origin_country").as_str()), ("10762,16", "JP"));
    }

    #[test]
    fn kids_need_a_family_title_without_an_unsuited_genre() {
        let r = |g: &[&str]| Record { genres: g.iter().map(|s| (*s).to_owned()).collect(), ..Default::default() };
        assert!(suited(&r(&["Animation", "Family"])));
        assert!(!suited(&r(&["Family", "Horror"])));
        assert!(!suited(&r(&["Animation", "Comedy"])));
        assert!(!suited(&r(&[])));
    }
}
