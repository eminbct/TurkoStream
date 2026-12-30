//! What is synced, and how two versions of it become one.
//!
//! The device's own tables know nothing about syncing. [`State`] remembers what
//! the vault held after the last sync and what the device itself showed then, so
//! a change or a deletion made since is found by comparing.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Between the parts of a key: `profile␟media␟season␟episode`.
pub const SEP: char = '\u{1f}';
/// A deletion is told for this long; a device away for longer may bring the
/// record back.
pub const TOMBSTONE_DAYS: i64 = 90;
/// Learned dub offsets worth carrying around, the newest ones.
const MOST_OFFSETS: usize = 256;
/// Raised when an older build could no longer read a snapshot correctly.
pub(crate) const FORMAT: u32 = 1;

/// A value and when it was last changed, in milliseconds. No value: deleted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lww<T> {
    pub at: i64,
    #[serde(default = "none", skip_serializing_if = "Option::is_none")]
    pub v: Option<T>,
}

const fn none<T>() -> Option<T> {
    None
}

/// Text that `Debug` hides; it is only ever written inside the encrypted envelope
/// or sealed by the system.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Hidden(pub String);

impl fmt::Debug for Hidden {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Hidden(gizli)")
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProfileRecord {
    pub name: String,
    pub avatar_color: String,
    pub kids: bool,
    pub created_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WatchEntry {
    pub provider_id: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poster_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode_name: Option<String>,
    pub position_ms: i64,
    pub duration_ms: i64,
    /// Seconds.
    pub last_watched_at: i64,
    pub is_completed: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WatchlistEntry {
    pub provider_id: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poster_url: Option<String>,
    pub tv_type: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    /// Seconds.
    pub added_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AddonRecord {
    pub name: String,
    pub host: String,
    pub enabled: bool,
    /// Only an address without anything of the user's in it. One that holds
    /// settings or keys travels as a secret, and only when that is turned on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<Hidden>,
}

/// The kinds of record, as `Times` names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    Profile,
    Watched,
    Watchlist,
    Addon,
    Repo,
    Preference,
    DubOffset,
    Secret,
}

/// What a device holds now, without any times.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Local {
    pub profiles: BTreeMap<String, ProfileRecord>,
    pub watch_history: BTreeMap<String, WatchEntry>,
    pub watchlist: BTreeMap<String, WatchlistEntry>,
    pub addons: BTreeMap<String, AddonRecord>,
    /// Address → name.
    pub cs3_repos: BTreeMap<String, String>,
    pub preferences: BTreeMap<String, Value>,
    /// Series and dub provider → milliseconds.
    pub dub_offsets: BTreeMap<String, i64>,
    pub secrets: BTreeMap<String, Hidden>,
}

/// Everything in the vault.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncSnapshot {
    pub format: u32,
    pub profiles: BTreeMap<String, Lww<ProfileRecord>>,
    pub watch_history: BTreeMap<String, Lww<WatchEntry>>,
    pub watchlist: BTreeMap<String, Lww<WatchlistEntry>>,
    pub addons: BTreeMap<String, Lww<AddonRecord>>,
    pub cs3_repos: BTreeMap<String, Lww<String>>,
    pub preferences: BTreeMap<String, Lww<Value>>,
    pub dub_offsets: BTreeMap<String, Lww<i64>>,
    pub secrets: BTreeMap<String, Lww<Hidden>>,
}

/// When things changed, as far as the device knows.
#[derive(Debug, Clone, Default)]
pub struct Times {
    pub now: i64,
    /// For a record the vault does not know and nothing dates. A device that
    /// joins a vault says 1, so what is already there wins over its defaults.
    pub first: i64,
    pub marks: BTreeMap<(Kind, String), i64>,
}

/// What this device knew after its last sync.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// The vault's revision; 0 before the first sync.
    pub rev: u64,
    pub merged: SyncSnapshot,
    /// What the device showed once it had taken `merged` in. A record of
    /// `merged` missing here could not be taken in: it is not a deletion.
    pub seen: Local,
}

/// The key of a watched film or episode. Season and episode are 0 for a film.
#[must_use]
pub fn watched_key(profile: &str, media: &str, season: Option<i32>, episode: Option<i32>) -> String {
    let n = |n: Option<i32>| n.map(|n| n.to_string()).unwrap_or_default();
    format!("{profile}{SEP}{media}{SEP}{}{SEP}{}", n(season), n(episode))
}

/// Profile, media, season and episode of a key made by [`watched_key`].
#[must_use]
pub fn split_watched(key: &str) -> Option<(&str, &str, Option<i32>, Option<i32>)> {
    let (rest, episode) = key.rsplit_once(SEP)?;
    let (rest, season) = rest.rsplit_once(SEP)?;
    let (profile, media) = rest.split_once(SEP)?;
    let n = |t: &str| if t.is_empty() { Some(None) } else { t.parse().ok().map(Some) };
    Some((profile, media, n(season)?, n(episode)?))
}

/// The device's `own` order with the entries of `known` it does not have left
/// where they were, so a device missing an addon does not move it.
#[must_use]
pub fn order_with_missing(own: &[String], known: &[String]) -> Vec<String> {
    let mine: BTreeSet<&String> = own.iter().collect();
    let shared: Vec<&String> = known.iter().filter(|k| mine.contains(k)).collect();
    if shared.iter().copied().eq(own.iter()) {
        return known.to_vec();
    }
    own.iter().chain(known.iter().filter(|k| !mine.contains(k))).cloned().collect()
}

/// A total order, so merging gives the same result whichever way round: the
/// later change, then a value over a deletion, then the text of the value.
fn newer<T: Serialize>(a: &Lww<T>, b: &Lww<T>) -> bool {
    let text = |x: &Lww<T>| serde_json::to_string(&x.v).unwrap_or_default();
    (a.at, a.v.is_some()).cmp(&(b.at, b.v.is_some())).then_with(|| text(a).cmp(&text(b))).is_gt()
}

fn join<T: Clone + Serialize>(a: &BTreeMap<String, Lww<T>>, b: &BTreeMap<String, Lww<T>>) -> BTreeMap<String, Lww<T>> {
    let mut out = a.clone();
    for (k, theirs) in b {
        match out.get(k) {
            Some(ours) if !newer(theirs, ours) => {}
            _ => { out.insert(k.clone(), theirs.clone()); }
        }
    }
    out
}

/// Records of one kind: those that differ from what was last seen get a new time.
/// `when` picks it from the value, the device's mark and whether the vault does
/// not know the record.
fn changes<T: Clone + PartialEq>(
    kind: Kind,
    now: &BTreeMap<String, T>,
    seen: &BTreeMap<String, T>,
    merged: &BTreeMap<String, Lww<T>>,
    times: &Times,
    when: impl Fn(Option<&T>, Option<i64>, bool) -> Option<i64>,
) -> BTreeMap<String, Lww<T>> {
    let mut out = merged.clone();
    let mut put = |k: &String, v: Option<&T>| {
        let old = merged.get(k).map(|e| e.at);
        let mark = times.marks.get(&(kind, k.clone())).copied();
        let at = when(v, mark, old.is_none()).unwrap_or(if old.is_none() { times.first } else { times.now });
        // Later than what it replaces, even when the other device's clock is ahead.
        let at = at.min(times.now).max(old.map_or(i64::MIN, |t| t.saturating_add(1)));
        out.insert(k.clone(), Lww { at, v: v.cloned() });
    };
    for (k, v) in now {
        if seen.get(k) != Some(v) {
            put(k, Some(v));
        }
    }
    // The cache of offsets forgets by itself; that says nothing.
    if kind != Kind::DubOffset {
        for k in seen.keys().filter(|k| !now.contains_key(*k)) {
            put(k, None);
        }
    }
    out
}

/// What counts as seen after a sync. `before` was sent, `after` is on the device now.
fn settle<T: Clone + PartialEq>(before: &BTreeMap<String, T>, after: &BTreeMap<String, T>, merged: &BTreeMap<String, Lww<T>>) -> BTreeMap<String, T> {
    let keys: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    keys.into_iter()
        .filter_map(|k| {
            let (was, is) = (before.get(k), after.get(k));
            let told = is == was || (is.is_some() && merged.get(k).and_then(|e| e.v.as_ref()) == is)
                || (is.is_none() && merged.get(k).is_some_and(|e| e.v.is_none()));
            // Changed while the sync ran: still to be told.
            Some((k.clone(), if told { is } else { was }?.clone()))
        })
        .collect()
}

impl State {
    /// The vault as this device would have it.
    #[must_use]
    pub fn collect(&self, now: &Local, times: &Times) -> SyncSnapshot {
        let (s, m) = (&self.seen, &self.merged);
        SyncSnapshot {
            format: FORMAT,
            profiles: changes(Kind::Profile, &now.profiles, &s.profiles, &m.profiles, times, |_, mark, _| mark),
            watch_history: changes(Kind::Watched, &now.watch_history, &s.watch_history, &m.watch_history, times, |w, mark, _| w.map(|w| w.last_watched_at.saturating_mul(1000)).or(mark)),
            watchlist: changes(Kind::Watchlist, &now.watchlist, &s.watchlist, &m.watchlist, times, |w, mark, new| mark.or_else(|| w.filter(|_| new).map(|w| w.added_at.saturating_mul(1000)))),
            addons: changes(Kind::Addon, &now.addons, &s.addons, &m.addons, times, |_, mark, _| mark),
            cs3_repos: changes(Kind::Repo, &now.cs3_repos, &s.cs3_repos, &m.cs3_repos, times, |_, mark, _| mark),
            preferences: changes(Kind::Preference, &now.preferences, &s.preferences, &m.preferences, times, |_, mark, _| mark),
            dub_offsets: changes(Kind::DubOffset, &now.dub_offsets, &s.dub_offsets, &m.dub_offsets, times, |_, _, _| Some(times.now)),
            secrets: changes(Kind::Secret, &now.secrets, &s.secrets, &m.secrets, times, |_, mark, _| mark),
        }
    }

    /// Remembers a finished sync. `before` is what was collected, `after` what the
    /// device shows once `merged` was taken in.
    #[must_use]
    pub fn settled(rev: u64, merged: SyncSnapshot, before: &Local, after: &Local) -> Self {
        let seen = Local {
            profiles: settle(&before.profiles, &after.profiles, &merged.profiles),
            watch_history: settle(&before.watch_history, &after.watch_history, &merged.watch_history),
            watchlist: settle(&before.watchlist, &after.watchlist, &merged.watchlist),
            addons: settle(&before.addons, &after.addons, &merged.addons),
            cs3_repos: settle(&before.cs3_repos, &after.cs3_repos, &merged.cs3_repos),
            preferences: settle(&before.preferences, &after.preferences, &merged.preferences),
            dub_offsets: settle(&before.dub_offsets, &after.dub_offsets, &merged.dub_offsets),
            secrets: settle(&before.secrets, &after.secrets, &merged.secrets),
        };
        Self { rev, merged, seen }
    }
}

impl SyncSnapshot {
    /// Both sides' records, the later one of each. Order and repetition do not matter.
    #[must_use]
    pub fn merge(&self, other: &Self) -> Self {
        Self {
            format: self.format.max(other.format),
            profiles: join(&self.profiles, &other.profiles),
            watch_history: join(&self.watch_history, &other.watch_history),
            watchlist: join(&self.watchlist, &other.watchlist),
            addons: join(&self.addons, &other.addons),
            cs3_repos: join(&self.cs3_repos, &other.cs3_repos),
            preferences: join(&self.preferences, &other.preferences),
            dub_offsets: join(&self.dub_offsets, &other.dub_offsets),
            secrets: join(&self.secrets, &other.secrets),
        }
    }

    /// Forgets deletions older than [`TOMBSTONE_DAYS`] and all but the newest offsets.
    pub fn prune(&mut self, now: i64) {
        fn old<T>(m: &mut BTreeMap<String, Lww<T>>, before: i64) {
            m.retain(|_, e| e.v.is_some() || e.at >= before);
        }
        let before = now - TOMBSTONE_DAYS * 86_400_000;
        old(&mut self.profiles, before);
        old(&mut self.watch_history, before);
        old(&mut self.watchlist, before);
        old(&mut self.addons, before);
        old(&mut self.cs3_repos, before);
        old(&mut self.preferences, before);
        old(&mut self.dub_offsets, before);
        old(&mut self.secrets, before);
        if self.dub_offsets.len() > MOST_OFFSETS {
            let mut by_age: Vec<(i64, String)> = self.dub_offsets.iter().map(|(k, e)| (e.at, k.clone())).collect();
            by_age.sort_unstable();
            for (_, k) in &by_age[..by_age.len() - MOST_OFFSETS] {
                self.dub_offsets.remove(k);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{order_with_missing, split_watched, watched_key, Hidden, Kind, Local, Lww, ProfileRecord, State, SyncSnapshot, Times, WatchEntry, WatchlistEntry, MOST_OFFSETS};
    use serde_json::json;

    const DAY: i64 = 86_400_000;
    const T: i64 = 20_000 * DAY;

    fn seen(title: &str, pos: i64, at_ms: i64) -> WatchEntry {
        WatchEntry { title: title.into(), position_ms: pos, duration_ms: 100, last_watched_at: at_ms / 1000, ..WatchEntry::default() }
    }

    fn times(now: i64) -> Times {
        Times { now, first: now, ..Times::default() }
    }

    /// One device: its tables and what it remembers.
    #[derive(Default)]
    struct Device {
        has: Local,
        state: State,
    }

    impl Device {
        /// A sync with nothing in the way: takes every record in.
        fn sync(&mut self, vault: &mut SyncSnapshot, t: &Times) {
            let before = self.has.clone();
            let mut m = self.state.collect(&before, t).merge(vault);
            m.prune(t.now);
            fn live<T: Clone>(m: &std::collections::BTreeMap<String, Lww<T>>) -> std::collections::BTreeMap<String, T> {
                m.iter().filter_map(|(k, e)| Some((k.clone(), e.v.clone()?))).collect()
            }
            self.has = Local {
                profiles: live(&m.profiles),
                watch_history: live(&m.watch_history),
                watchlist: live(&m.watchlist),
                addons: live(&m.addons),
                cs3_repos: live(&m.cs3_repos),
                preferences: live(&m.preferences),
                dub_offsets: live(&m.dub_offsets),
                secrets: live(&m.secrets),
            };
            *vault = m.clone();
            self.state = State::settled(self.state.rev + 1, m, &before, &self.has);
        }
    }

    #[test]
    fn two_offline_devices_lose_nothing() {
        let (mut a, mut b, mut vault) = (Device::default(), Device::default(), SyncSnapshot::default());
        let film = |m: &str| watched_key("default", m, Some(0), Some(0));
        a.has.profiles.insert("default".into(), ProfileRecord { name: "Ada".into(), ..ProfileRecord::default() });
        a.has.watch_history.insert(film("dune"), seen("Dune", 10, T));
        a.has.watchlist.insert("default\u{1f}heat".into(), WatchlistEntry { title: "Heat".into(), added_at: T / 1000, ..WatchlistEntry::default() });
        a.has.watchlist.insert("default\u{1f}ran".into(), WatchlistEntry { title: "Ran".into(), added_at: T / 1000, ..WatchlistEntry::default() });
        a.sync(&mut vault, &times(T));
        b.has.profiles.insert("default".into(), ProfileRecord { name: "Varsayılan".into(), ..ProfileRecord::default() });
        b.has.watch_history.insert(film("alien"), seen("Alien", 5, T - DAY));
        b.sync(&mut vault, &Times { now: T + 1, first: 1, ..Times::default() });
        assert_eq!(b.has.profiles["default"].name, "Ada", "the vault's name wins over a new device's default");
        assert_eq!(b.has.watch_history.len(), 2);

        // Both offline. A goes on with Dune, unlikes Heat and adds a profile;
        // B watches less of Dune but later, likes Akira and changes a setting.
        a.has.watch_history.insert(film("dune"), seen("Dune", 60, T + DAY));
        a.has.watchlist.remove("default\u{1f}heat");
        a.has.profiles.insert("p1".into(), ProfileRecord { name: "Çocuk".into(), kids: true, ..ProfileRecord::default() });
        b.has.watch_history.insert(film("dune"), seen("Dune", 40, T + 2 * DAY));
        b.has.watchlist.insert("default\u{1f}akira".into(), WatchlistEntry { title: "Akira".into(), added_at: T / 1000, ..WatchlistEntry::default() });
        b.has.preferences.insert("home_view".into(), json!("plugins"));
        a.sync(&mut vault, &times(T + 3 * DAY));
        b.sync(&mut vault, &times(T + 3 * DAY + 5));
        a.sync(&mut vault, &times(T + 3 * DAY + 9));
        assert_eq!(a.has, b.has);
        assert_eq!(a.has.watch_history[&film("dune")].position_ms, 40, "the later one");
        assert!(a.has.watch_history.contains_key(&film("alien")));
        assert_eq!(a.has.watchlist.keys().collect::<Vec<_>>(), ["default\u{1f}akira", "default\u{1f}ran"]);
        assert!(a.has.profiles["p1"].kids);
        assert_eq!(a.has.preferences["home_view"], json!("plugins"));
        // Nothing left to say.
        assert_eq!(a.state.collect(&a.has, &times(T + 9 * DAY)), vault);
    }

    #[test]
    fn a_deletion_travels_with_its_real_time() {
        let (mut a, mut b, mut vault) = (Device::default(), Device::default(), SyncSnapshot::default());
        let k = "default\u{1f}heat".to_owned();
        let heat = |status: &str| WatchlistEntry { title: "Heat".into(), status: status.into(), added_at: T / 1000, ..WatchlistEntry::default() };
        a.has.watchlist.insert(k.clone(), heat("watching"));
        a.sync(&mut vault, &times(T));
        b.sync(&mut vault, &times(T));
        // A deleted it on day 1 but is online on day 5; B changed it on day 3.
        a.has.watchlist.clear();
        b.has.watchlist.insert(k.clone(), heat("completed"));
        b.sync(&mut vault, &times(T + 3 * DAY));
        let mut t = times(T + 5 * DAY);
        t.marks.insert((Kind::Watchlist, k.clone()), T + DAY);
        a.sync(&mut vault, &t);
        assert_eq!(a.has.watchlist[&k].status, "completed", "the change came after the deletion");
        // Without anything later the deletion holds, for 90 days.
        a.has.watchlist.clear();
        a.sync(&mut vault, &times(T + 6 * DAY));
        b.sync(&mut vault, &times(T + 7 * DAY));
        assert!(b.has.watchlist.is_empty());
        assert!(vault.watchlist[&k].v.is_none());
        b.sync(&mut vault, &times(T + 97 * DAY));
        assert!(vault.watchlist.is_empty(), "the tombstone is cleaned up");
    }

    #[test]
    fn merging_does_not_depend_on_the_order() {
        let snap = |at: i64, v: Option<i64>| SyncSnapshot { dub_offsets: [("k".to_owned(), Lww { at, v })].into(), ..SyncSnapshot::default() };
        let all = [snap(1, Some(5)), snap(2, None), snap(2, Some(3)), snap(2, Some(4)), SyncSnapshot::default()];
        for a in &all {
            assert_eq!(&a.merge(a), a);
            for b in &all {
                assert_eq!(a.merge(b), b.merge(a));
                for c in &all {
                    assert_eq!(a.merge(b).merge(c), a.merge(&b.merge(c)));
                }
            }
        }
        assert_eq!(all[1].merge(&all[2]), all[2], "nothing is lost on a tie");
    }

    #[test]
    fn what_a_device_could_not_take_in_is_not_deleted() {
        let mut a = Device::default();
        let mut vault = SyncSnapshot::default();
        a.has.cs3_repos.insert("https://r.example/repo.json".into(), "Depo".into());
        a.has.secrets.insert("torbox".into(), Hidden("k".into()));
        a.sync(&mut vault, &times(T));
        // B is offline for the repository's server and does not take keys.
        let b = State::settled(1, vault.clone(), &Local::default(), &Local::default());
        assert_eq!(b.collect(&Local::default(), &times(T + 1)), vault);
        // A stops sharing its key; C keeps its own copy and does not bring it back.
        let c = Local { secrets: a.has.secrets.clone(), cs3_repos: a.has.cs3_repos.clone(), ..Local::default() };
        a.has.secrets.clear();
        a.sync(&mut vault, &times(T + 2));
        assert!(vault.secrets["torbox"].v.is_none());
        let c_state = State::settled(2, vault.clone(), &c, &c);
        assert_eq!(c_state.collect(&c, &times(T + 3)), vault);
        // Changing it is news again.
        let mut c2 = c;
        c2.secrets.insert("torbox".into(), Hidden("k2".into()));
        assert_eq!(c_state.collect(&c2, &times(T + 3)).secrets["torbox"].v, Some(Hidden("k2".into())));
        assert_eq!(format!("{:?}", c2.secrets), r#"{"torbox": Hidden(gizli)}"#);
    }

    #[test]
    fn a_change_made_while_syncing_is_told_next_time() {
        let k = watched_key("default", "dune", None, None);
        let one = |p| Local { watch_history: [(k.clone(), seen("Dune", p, T + p * 1000))].into(), ..Local::default() };
        let before = one(1);
        let merged = State::default().collect(&before, &times(T + DAY));
        let st = State::settled(1, merged, &before, &one(2));
        assert_eq!(st.collect(&one(2), &times(T + DAY)).watch_history[&k].v.as_ref().map(|w| w.position_ms), Some(2));
        let st = State::settled(1, st.merged, &before, &Local::default());
        assert!(st.collect(&Local::default(), &times(T + DAY)).watch_history[&k].v.is_none(), "deleted meanwhile");
    }

    #[test]
    fn a_clock_ahead_does_not_win_for_ever() {
        let k = "home_view".to_owned();
        let ahead = SyncSnapshot { preferences: [(k.clone(), Lww { at: T + 900 * DAY, v: Some(json!("a")) })].into(), ..SyncSnapshot::default() };
        let has = |v: &str| Local { preferences: [(k.clone(), json!(v))].into(), ..Local::default() };
        let st = State::settled(1, ahead.clone(), &Local::default(), &has("a"));
        assert_eq!(st.collect(&has("b"), &times(T)).merge(&ahead).preferences[&k].v, Some(json!("b")));
    }

    #[test]
    fn keys_and_orders() {
        for (s, e) in [(Some(1), Some(12)), (None, None), (Some(0), None)] {
            let k = watched_key("p1", "https://x/a?b=1", s, e);
            assert_eq!(split_watched(&k), Some(("p1", "https://x/a?b=1", s, e)));
        }
        assert_eq!(split_watched("p1\u{1f}m\u{1f}x\u{1f}1"), None);
        assert_eq!(split_watched("p1"), None);
        let v = |t: &str| t.split(' ').filter(|x| !x.is_empty()).map(str::to_owned).collect::<Vec<_>>();
        assert_eq!(order_with_missing(&v("a c"), &v("a x c")), v("a x c"));
        assert_eq!(order_with_missing(&v("c a"), &v("a x c")), v("c a x"));
        assert_eq!(order_with_missing(&v("a b"), &v("")), v("a b"));
        let mut s = SyncSnapshot { dub_offsets: (0..300).map(|i| (format!("{i}"), Lww { at: i, v: Some(i) })).collect(), ..SyncSnapshot::default() };
        s.prune(T);
        assert_eq!(s.dub_offsets.len(), MOST_OFFSETS);
        assert!(s.dub_offsets.contains_key("299") && !s.dub_offsets.contains_key("0"));
    }
}
