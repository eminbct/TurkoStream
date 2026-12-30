//! What is being watched, independent of who serves it.

use serde::{Deserialize, Serialize};

/// One film or episode. Every field that is not known stays empty; nothing is
/// guessed from a title.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaIdentity {
    /// `tt` and digits.
    pub imdb_id: Option<String>,
    /// Digits only.
    pub tmdb_id: Option<String>,
    pub title: String,
    pub original_title: Option<String>,
    pub year: Option<u32>,
    pub series: bool,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    /// The release's file name, as the source states it.
    pub release_filename: Option<String>,
}

impl MediaIdentity {
    /// Reads a Stremio video id: `tt0944947`, `tt0944947:1:2`, `tmdb:1399` or
    /// `tmdb:1399:1:2`. Other id families (`kitsu:`, `mal:`) number episodes
    /// without a season, so they are not turned into one.
    #[must_use]
    pub fn from_video_id(kind: &str, id: &str) -> Option<Self> {
        let mut parts = id.trim().split(':');
        let first = parts.next()?;
        let mut out = Self { series: kind == "series", ..Self::default() };
        if first.eq_ignore_ascii_case("tmdb") {
            out.tmdb_id = Some(tmdb(parts.next()?)?);
        } else {
            out.imdb_id = Some(imdb(first)?);
        }
        match (parts.next(), parts.next(), parts.next()) {
            (None, ..) => {}
            (Some(s), Some(e), None) => {
                out.season = Some(s.parse().ok()?);
                out.episode = Some(e.parse().ok()?);
                out.series = true;
            }
            _ => return None,
        }
        Some(out)
    }

    /// The id to ask Stremio addons with. IMDb first: every stream addon knows
    /// it. A series without a season and episode has none.
    #[must_use]
    pub fn video_id(&self) -> Option<String> {
        let base = match (&self.imdb_id, &self.tmdb_id) {
            (Some(i), _) => imdb(i)?,
            (None, Some(t)) => format!("tmdb:{}", tmdb(t)?),
            (None, None) => return None,
        };
        match (self.series, self.season, self.episode) {
            (false, ..) => Some(base),
            (true, Some(s), Some(e)) => Some(format!("{base}:{s}:{e}")),
            _ => None,
        }
    }

    /// The Stremio content type of [`Self::video_id`].
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        if self.series { "series" } else { "movie" }
    }
}

/// A well-formed IMDb title id.
#[must_use]
pub fn imdb(s: &str) -> Option<String> {
    let s = s.trim();
    let digits = s.strip_prefix("tt")?;
    ((5..=10).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())).then(|| s.to_owned())
}

/// A well-formed TMDB id.
#[must_use]
pub fn tmdb(s: &str) -> Option<String> {
    let s = s.trim();
    (!s.is_empty() && s.len() <= 12 && s != "0" && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_ids_round_trip() {
        for (kind, id) in [("movie", "tt1254207"), ("series", "tt0944947:1:2"), ("series", "tt0944947:0:3"), ("movie", "tmdb:27205"), ("series", "tmdb:1399:8:6")] {
            let m = MediaIdentity::from_video_id(kind, id).unwrap();
            assert_eq!(m.video_id().as_deref(), Some(id));
            assert_eq!(m.kind(), kind);
        }
    }

    #[test]
    fn a_series_page_has_no_video_id() {
        let m = MediaIdentity::from_video_id("series", "tt0944947").unwrap();
        assert!(m.series && m.video_id().is_none());
    }

    #[test]
    fn malformed_and_foreign_ids_are_refused() {
        for id in ["", "tt", "ttabc1234", "tt12345678901", "tt0944947:1", "tt0944947:1:2:3", "tt0944947:a:2", "tmdb:", "tmdb:0", "tmdb:12a", "kitsu:7442:1", "yt_id:abc", "tt0944947/../x"] {
            assert_eq!(MediaIdentity::from_video_id("series", id), None, "{id}");
        }
        let bad = MediaIdentity { imdb_id: Some("tt1/../../x".into()), ..Default::default() };
        assert_eq!(bad.video_id(), None);
    }
}
