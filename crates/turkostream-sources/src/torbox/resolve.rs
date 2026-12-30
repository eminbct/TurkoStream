//! From a torrent hash or a library entry to an address the player can open.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::client::TorBox;
use super::select::{choose, Want};
use super::types::{File, Kind, TorBoxError};
use crate::stremio::info_hash;
use crate::Secret;

/// TorBox promises that a link can be opened for an hour. A link is not handed
/// out near the end of that.
const LIFETIME: Duration = Duration::from_secs(45 * 60);

/// What to open.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Source {
    /// From an addon: a torrent and what to look for in it.
    Torrent { hash: String, want: Want },
    /// A file the user picked in the library.
    Library { kind: Kind, item: u64, file: File },
}

/// An address that plays now. It holds the account's key and is never written
/// to disk, a log or the screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Playable {
    pub url: Secret,
    pub file: File,
    pub kind: Kind,
    pub item: u64,
}

type Outcome = Result<Playable, TorBoxError>;

/// The last answer for one source. The lock is held while asking, so callers
/// that come meanwhile wait for the same answer.
type Slot = Arc<tokio::sync::Mutex<Option<(Instant, Outcome)>>>;

pub struct Resolver {
    api: TorBox,
    lifetime: Duration,
    slots: Mutex<HashMap<Source, Slot>>,
}

impl Resolver {
    #[must_use]
    pub fn new(api: TorBox) -> Self {
        Self::with_lifetime(api, LIFETIME)
    }

    /// Links are asked for again after `lifetime`.
    #[must_use]
    pub fn with_lifetime(api: TorBox, lifetime: Duration) -> Self {
        Self { api, lifetime, slots: Mutex::default() }
    }

    #[must_use]
    pub fn api(&self) -> &TorBox {
        &self.api
    }

    /// The address of `source`. A torrent TorBox does not hold is `NotCached`
    /// and stays out of the account.
    ///
    /// # Errors
    /// See [`TorBoxError`].
    pub async fn resolve(&self, source: &Source) -> Outcome {
        self.run(source, None).await
    }

    /// A new address after the server refused `dead` (401, 403 or 410). When
    /// several readers find that out at once, one asks and all get its answer.
    /// The caller tries this once per failure.
    ///
    /// # Errors
    /// See [`TorBoxError`].
    pub async fn renew(&self, source: &Source, dead: &Playable) -> Outcome {
        self.run(source, Some(dead)).await
    }

    async fn run(&self, source: &Source, dead: Option<&Playable>) -> Outcome {
        let asked = Instant::now();
        let slot = self.slot(source);
        let mut last = slot.lock().await;
        if let Some((at, outcome)) = &*last {
            let good = match outcome {
                Ok(p) => at.elapsed() < self.lifetime && dead.is_none_or(|d| d.url != p.url),
                // A failure is shared with those who were already waiting; a
                // later request tries again.
                Err(_) => *at >= asked,
            };
            if good {
                return outcome.clone();
            }
        }
        let outcome = match dead {
            // The item is known, only its address is spent.
            Some(d) => match self.open(d.kind, d.item, &d.file).await {
                Err(TorBoxError::NotFound | TorBoxError::NotCached) => self.ask(source).await,
                other => other,
            },
            None => self.ask(source).await,
        };
        *last = Some((Instant::now(), outcome.clone()));
        outcome
    }

    fn slot(&self, source: &Source) -> Slot {
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        // Spent answers go when nobody is using them.
        slots.retain(|_, s| Arc::strong_count(s) > 1 || s.try_lock().is_ok_and(|l| l.as_ref().is_some_and(|(at, o)| o.is_ok() && at.elapsed() < self.lifetime)));
        slots.entry(source.clone()).or_default().clone()
    }

    async fn ask(&self, source: &Source) -> Outcome {
        let (hash, want) = match source {
            Source::Library { kind, item, file } => return self.open(*kind, *item, file).await,
            Source::Torrent { hash, want } => (info_hash(hash).ok_or(TorBoxError::Refused)?, want),
        };
        // Asked first, so that a torrent without the episode is not added.
        let cached = self.api.cached(&[&hash], true).await?.remove(&hash).ok_or(TorBoxError::NotCached)?;
        if !cached.files.is_empty() {
            choose(&cached.files, want)?;
        }
        let item = self.api.add_cached(&hash).await?;
        if !item.ready {
            return Err(TorBoxError::NotCached);
        }
        self.open(item.kind, item.id, choose(&item.files, want)?).await
    }

    async fn open(&self, kind: Kind, item: u64, file: &File) -> Outcome {
        let url = self.api.link(kind, item, file.id).await?;
        Ok(Playable { url, file: file.clone(), kind, item })
    }
}
