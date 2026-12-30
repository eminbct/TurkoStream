//! Catalogue entries, title pages and subtitle lists.

use serde_json::Value;

use super::stream::Streams;
use super::{address, AddonUrl};
use crate::json::{list, small, strings, text};
use crate::Secret;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MetaPreview {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub poster: Option<String>,
    pub background: Option<String>,
    pub logo: Option<String>,
    pub description: String,
    /// The first year of `releaseInfo` or `released`.
    pub year: Option<u32>,
    pub rating: Option<String>,
    pub genres: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Meta {
    pub preview: MetaPreview,
    pub runtime: Option<String>,
    pub cast: Vec<String>,
    pub videos: Vec<Video>,
    /// The video to open straight away, when the addon names one.
    pub default_video: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Video {
    pub id: String,
    pub title: String,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub released: Option<String>,
    pub thumbnail: Option<String>,
    pub overview: String,
    /// Links that came with the page. When present, no other addon is asked.
    pub streams: Option<Streams>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Subtitle {
    pub id: String,
    pub url: Secret,
    /// As the addon states it: ISO 639-2, 639-1 or free text.
    pub lang: String,
    pub label: Option<String>,
}

impl MetaPreview {
    #[must_use]
    pub fn read(v: &Value, from: &AddonUrl) -> Option<Self> {
        let year = |key| text(v, key).and_then(|t| t.get(..4)?.parse().ok()).filter(|y| (1870..2200).contains(y));
        Some(Self {
            id: text(v, "id")?,
            kind: text(v, "type")?,
            name: from.clean(&text(v, "name")?),
            poster: image(v, "poster", from),
            background: image(v, "background", from),
            logo: image(v, "logo", from),
            description: text(v, "description").map(|t| from.clean(&t)).unwrap_or_default(),
            year: year("releaseInfo").or_else(|| year("year")).or_else(|| year("released")),
            rating: text(v, "imdbRating"),
            genres: strings(v, "genres").or_else(|| strings(v, "genre")).unwrap_or_default(),
        })
    }
}

impl Meta {
    #[must_use]
    pub fn read(v: &Value, from: &AddonUrl) -> Option<Self> {
        Some(Self {
            preview: MetaPreview::read(v, from)?,
            runtime: text(v, "runtime"),
            cast: strings(v, "cast").unwrap_or_default(),
            videos: list(v, "videos").iter().filter_map(|e| Video::read(e, from)).collect(),
            default_video: v.get("behaviorHints").and_then(|h| text(h, "defaultVideoId")),
        })
    }
}

impl Video {
    fn read(v: &Value, from: &AddonUrl) -> Option<Self> {
        Some(Self {
            id: text(v, "id")?,
            title: text(v, "title").or_else(|| text(v, "name")).map(|t| from.clean(&t)).unwrap_or_default(),
            season: small(v, "season"),
            episode: small(v, "episode").or_else(|| small(v, "number")),
            released: text(v, "released").or_else(|| text(v, "firstAired")),
            thumbnail: image(v, "thumbnail", from),
            overview: text(v, "overview").or_else(|| text(v, "description")).map(|t| from.clean(&t)).unwrap_or_default(),
            streams: v.get("streams").filter(|s| s.is_array()).map(|s| Streams::read(s, from)),
        })
    }
}

/// `subtitles` of an answer or of a stream. Unreachable links are dropped.
#[must_use]
pub fn subtitles(v: &Value, from: &AddonUrl) -> Vec<Subtitle> {
    list(v, "subtitles")
        .iter()
        .filter_map(|s| {
            let url = text(s, "url")?;
            link(&url, from)?;
            Some(Subtitle { id: text(s, "id").unwrap_or_default(), lang: text(s, "lang")?, label: text(s, "label").map(|l| from.clean(&l)), url: Secret::new(url) })
        })
        .collect()
}

/// A picture address, under the same rule as media links.
pub(super) fn image(v: &Value, key: &str, from: &AddonUrl) -> Option<String> {
    text(v, key).filter(|u| link(u, from).is_some())
}

/// A media link this machine may follow. A public addon does not get to point
/// at the local network (`http://127.0.0.1:11470` is Stremio's own server).
pub(super) fn link(url: &str, from: &AddonUrl) -> Option<reqwest::Url> {
    let url = reqwest::Url::parse(url).ok()?;
    (matches!(url.scheme(), "http" | "https") && (from.is_local() || !address::is_local(&url))).then_some(url)
}
