//! What TorBox answers, and how it fails.

use serde_json::Value;

use crate::json::{flag, list, text, whole};
use crate::stremio::info_hash;
use crate::SourceError;

/// None of these holds a link, the API key or text written by the server.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TorBoxError {
    /// The request itself failed. `RateLimited` is the per-minute limit.
    #[error(transparent)]
    Source(#[from] SourceError),
    #[error("TorBox anahtarı geçersiz")]
    BadKey,
    #[error("TorBox planı buna izin vermiyor")]
    Plan,
    /// A daily, monthly or simultaneous use limit of the account.
    #[error("TorBox hesabının kullanım sınırı doldu")]
    Quota { retry_after: Option<u64> },
    #[error("içerik TorBox önbelleğinde değil")]
    NotCached,
    #[error("içerik TorBox kütüphanesinde bulunamadı")]
    NotFound,
    #[error("dosya bu TorBox planı için çok büyük")]
    TooLarge,
    /// The torrent is broken, or not accepted.
    #[error("TorBox bu kaynağı kabul etmedi")]
    Refused,
    #[error("TorBox şu anda hizmet veremiyor")]
    Unavailable,
    /// Any other error code, for the log.
    #[error("TorBox hata döndürdü ({0})")]
    Other(String),
    #[error("kaynakta oynatılabilir video yok")]
    NoVideo,
    #[error("istenen bölüm bu kaynakta yok")]
    NoEpisode,
}

impl TorBoxError {
    /// By TorBox's own error code: one HTTP status covers several causes.
    pub(super) fn from_code(code: &str, status: u16, retry_after: Option<u64>) -> Self {
        match code {
            "NO_AUTH" | "BAD_TOKEN" | "AUTH_ERROR" => Self::BadKey,
            "PLAN_RESTRICTED_FEATURE" | "UPGRADE_REQUIRED" => Self::Plan,
            "RATE_LIMIT_EXCEEDED" => SourceError::RateLimited { retry_after }.into(),
            "MONTHLY_LIMIT" | "COOLDOWN_LIMIT" | "ACTIVE_LIMIT" | "DOWNLOAD_LIMIT_REACHED" | "DAILY_BANDWIDTH_LIMIT_EXCEEDED" | "AIRLOCK_LIMIT_REACHED" => Self::Quota { retry_after },
            "DOWNLOAD_NOT_CACHED" => Self::NotCached,
            "ITEM_NOT_FOUND" | "NOT_OWNER" => Self::NotFound,
            "DOWNLOAD_TOO_LARGE" => Self::TooLarge,
            "BOZO_TORRENT" | "BOZO_NZB" | "INVALID_HASH" | "ITEM_NOT_ALLOWED" | "UNSUPPORTED_SITE" | "URL_NOT_ALLOWED" => Self::Refused,
            "DATABASE_ERROR" | "DOWNLOAD_SERVER_ERROR" | "DOWNLOAD_METADATA_ERROR" | "STORAGE_ERROR" | "AUTH_UNAVAILABLE" | "NO_SERVERS_AVAILABLE_ERROR" | "DOWNLOAD_SERVER_OFFLINE"
            | "LINK_OFFLINE" | "TEMPORARILY_DISABLED" => Self::Unavailable,
            // Only a code is repeated; anything else could echo the request.
            c if !c.is_empty() && c.len() <= 48 && c.bytes().all(|b| b.is_ascii_uppercase() || b == b'_') => Self::Other(c.to_owned()),
            _ => Self::from_status(status, retry_after),
        }
    }

    pub(super) fn from_status(status: u16, retry_after: Option<u64>) -> Self {
        match status {
            401 => Self::BadKey,
            429 => SourceError::RateLimited { retry_after }.into(),
            200..=299 => SourceError::BadResponse.into(),
            s => SourceError::Status(s).into(),
        }
    }
}

/// The three libraries of an account.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Torrent,
    Usenet,
    Web,
}

impl Kind {
    pub const ALL: [Self; 3] = [Self::Torrent, Self::Usenet, Self::Web];

    pub(super) fn path(self) -> &'static str {
        match self {
            Self::Torrent => "torrents",
            Self::Usenet => "usenet",
            Self::Web => "webdl",
        }
    }

    pub(super) fn id_field(self) -> &'static str {
        match self {
            Self::Torrent => "torrent_id",
            Self::Usenet => "usenet_id",
            Self::Web => "web_id",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plan {
    Free,
    Essential,
    Pro,
    Standard,
    /// A plan newer than this build.
    Other,
}

/// The account's plan. Its e-mail address and other personal fields are not
/// read at all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub plan: Plan,
    pub subscribed: bool,
    /// ISO 8601, as sent.
    pub expires_at: Option<String>,
    pub cooldown_until: Option<String>,
}

impl Account {
    pub(super) fn read(v: &Value) -> Option<Self> {
        let plan = match whole(v, "plan")? {
            0 => Plan::Free,
            1 => Plan::Essential,
            2 => Plan::Pro,
            3 => Plan::Standard,
            _ => Plan::Other,
        };
        Some(Self { plan, subscribed: flag(v, "is_subscribed"), expires_at: text(v, "premium_expires_at"), cooldown_until: text(v, "cooldown_until") })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct File {
    pub id: u64,
    /// Path inside the item, `/` between folders.
    pub name: String,
    pub size: u64,
    pub mime: Option<String>,
    /// OpenSubtitles hash, when TorBox worked it out.
    pub video_hash: Option<String>,
}

impl File {
    fn read(v: &Value) -> Option<Self> {
        // TorBox found malware in it: it is not offered at all.
        if flag(v, "infected") {
            return None;
        }
        Some(Self {
            id: whole(v, "id")?,
            name: text(v, "name").or_else(|| text(v, "short_name"))?,
            size: whole(v, "size").unwrap_or(0),
            mime: text(v, "mimetype"),
            video_hash: text(v, "opensubtitles_hash"),
        })
    }

    fn read_all(v: &Value) -> Vec<Self> {
        list(v, "files").iter().filter_map(Self::read).collect()
    }
}

/// One entry of a library.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub kind: Kind,
    pub id: u64,
    pub hash: Option<String>,
    pub name: String,
    pub size: u64,
    /// TorBox holds the files and can serve them.
    pub ready: bool,
    /// Empty until it is ready.
    pub files: Vec<File>,
}

impl Item {
    pub(super) fn read(kind: Kind, v: &Value) -> Option<Self> {
        Some(Self {
            kind,
            id: whole(v, "id")?,
            hash: text(v, "hash").map(|h| h.to_ascii_lowercase()),
            name: text(v, "name").unwrap_or_default(),
            size: whole(v, "size").unwrap_or(0),
            ready: flag(v, "download_present"),
            files: File::read_all(v),
        })
    }
}

/// A torrent TorBox already holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cached {
    /// Lower case.
    pub hash: String,
    pub name: String,
    pub size: u64,
    pub files: Vec<File>,
}

impl Cached {
    pub(super) fn read(v: &Value) -> Option<Self> {
        Some(Self { hash: info_hash(&text(v, "hash")?)?, name: text(v, "name").unwrap_or_default(), size: whole(v, "size").unwrap_or(0), files: File::read_all(v) })
    }
}
