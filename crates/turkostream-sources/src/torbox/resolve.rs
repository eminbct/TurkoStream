//! From a torrent hash or a library entry to an address the player can open.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::client::TorBox;
use super::select::{choose, Want};
use super::types::{Cached, File, Kind, TorBoxError};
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

const META_TTL: Duration = Duration::from_secs(90);
type Availability = HashMap<String, Arc<tokio::sync::Mutex<Option<(Instant, bool)>>>>;
type Files = HashMap<String, (Instant, Cached)>;

pub struct Resolver {
    availability: Mutex<Availability>,
    files: tokio::sync::Mutex<Files>,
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
        Self { api, lifetime, availability: Default::default(), files: Default::default(), slots: Mutex::default() }
    }

    #[must_use]
    pub fn api(&self) -> &TorBox {
        &self.api
    }

    /// Coalesce overlapping addon lists per account, including negative replies.
    /// File lookups have a separate lock so a long list cannot block playback.
    ///
    /// # Errors
    /// Returns the cache service error without retaining it.
    pub async fn available(&self, hashes: &[&str]) -> Result<HashSet<String>, TorBoxError> {
        let mut keys: Vec<_> = hashes.iter().filter_map(|h| info_hash(h)).collect();
        keys.sort_unstable();
        keys.dedup();
        let checks: Vec<_> = {
            let mut cache = self.availability.lock().unwrap_or_else(PoisonError::into_inner);
            if cache.len() + keys.len() > 8192 {
                cache.retain(|_, slot| Arc::strong_count(slot) > 1);
            }
            keys.into_iter()
                .map(|hash| {
                    let slot = cache.entry(hash.clone()).or_default().clone();
                    (hash, slot)
                })
                .collect()
        };
        // Acquire in hash order to avoid cycles. Disjoint lists run in
        // parallel. Cancellation drops the guards, allowing a waiter to retry.
        let mut ready = HashSet::new();
        let mut pending = Vec::new();
        for (hash, slot) in &checks {
            let guard = slot.lock().await;
            if let Some((_, held)) = (*guard).filter(|(at, _)| at.elapsed() < META_TTL) {
                if held {
                    ready.insert(hash.clone());
                }
            } else {
                pending.push((hash.as_str(), guard));
            }
        }
        if !pending.is_empty() {
            let ask: Vec<_> = pending.iter().map(|(h, _)| *h).collect();
            let held = self.api.cached(&ask, false).await?;
            let at = Instant::now();
            for (hash, mut guard) in pending {
                let yes = held.contains_key(hash);
                *guard = Some((at, yes));
                if yes {
                    ready.insert(hash.to_owned());
                }
            }
        }
        Ok(ready)
    }

    /// Metadata only. Never creates an item or requests an address.
    ///
    /// # Errors
    /// Returns the service or episode selection error before adding anything.
    pub async fn inspect(&self, source: &Source) -> Result<Option<File>, TorBoxError> {
        let Source::Torrent { hash, want } = source else { return Ok(None) };
        let hash = info_hash(hash).ok_or(TorBoxError::Refused)?;
        let mut cache = self.files.lock().await;
        cache.retain(|_, (at, _)| at.elapsed() < META_TTL);
        if !cache.contains_key(&hash) {
            let entry = self.api.cached(&[&hash], true).await?.remove(&hash).ok_or(TorBoxError::NotCached)?;
            if entry.files.is_empty() {
                return Ok(None);
            }
            if cache.len() >= 8 {
                cache.clear();
            }
            cache.insert(hash.clone(), (Instant::now(), entry));
        }
        selected(&cache[&hash].1.files, want).cloned().map(Some)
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
        let _ = self.inspect(source).await?;
        let item = self.api.add_cached(&hash).await?;
        if !item.ready {
            return Err(TorBoxError::NotCached);
        }
        self.open(item.kind, item.id, selected(&item.files, want)?).await
    }

    async fn open(&self, kind: Kind, item: u64, file: &File) -> Outcome {
        let url = self.api.link(kind, item, file.id).await?;
        Ok(Playable { url, file: file.clone(), kind, item })
    }
}

/// A filename is only a hint. An exact but wrongly tagged name must not
/// override the requested season and episode in a multi-file release.
fn selected<'a>(files: &'a [File], want: &Want) -> Result<&'a File, TorBoxError> {
    if want.episode.is_some() && want.filename.is_some() {
        let mut by_episode = want.clone();
        by_episode.filename = None;
        let candidate = choose(files, want)?;
        if choose(std::slice::from_ref(candidate), &by_episode).is_err() {
            return Err(TorBoxError::NoEpisode);
        }
    }
    choose(files, want)
}

#[cfg(test)]
mod tests {
    use super::{selected, File, TorBoxError, Want};

    #[test]
    fn exact_filename_cannot_bypass_episode_validation() {
        let files = [File { name: "Show.S01E01.mkv".into(), size: 1 << 30, ..File::default() }];
        let mut want = Want { season: Some(1), episode: Some(2), filename: Some(files[0].name.clone()), file_idx: Some(0) };
        assert_eq!(selected(&files, &want), Err(TorBoxError::NoEpisode));
        want.episode = Some(1);
        assert_eq!(selected(&files, &want), Ok(&files[0]));
    }
}
