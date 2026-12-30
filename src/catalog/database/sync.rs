//! What of the catalogue is synced: profiles, history and favourites of every
//! profile, read at once and written back in one transaction.

use std::collections::BTreeMap;

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use turkostream_sync::{split_watched, watched_key, Kind, Local, ProfileRecord, SyncSnapshot, WatchEntry, WatchlistEntry, SEP, TOMBSTONE_DAYS};

use super::{Database, DEFAULT_PROFILE};
use crate::bridge::catalog::home_cache::sensitive;

/// Step 3. When something was deleted, or changed without a time of its own, is
/// noted by the file itself, so no code that writes these tables has to know.
/// `OR REPLACE` is no use here: the `ON CONFLICT` of the writing statement would
/// take its place.
pub(super) const STEP: &str = "
    CREATE TABLE sync_marks (
        kind TEXT NOT NULL,
        key TEXT NOT NULL,
        at INTEGER NOT NULL,
        PRIMARY KEY (kind, key)
    ) WITHOUT ROWID;
    CREATE TRIGGER sync_history_delete AFTER DELETE ON watch_history BEGIN
        DELETE FROM sync_marks WHERE kind = 'watched' AND key = OLD.profile_id || char(31) || OLD.media_id || char(31) || COALESCE(OLD.season_num, '') || char(31) || COALESCE(OLD.episode_num, '');
        INSERT INTO sync_marks VALUES ('watched', OLD.profile_id || char(31) || OLD.media_id || char(31) || COALESCE(OLD.season_num, '') || char(31) || COALESCE(OLD.episode_num, ''),
            CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER));
    END;
    CREATE TRIGGER sync_watchlist_insert AFTER INSERT ON watchlist BEGIN
        DELETE FROM sync_marks WHERE kind = 'watchlist' AND key = NEW.profile_id || char(31) || NEW.media_id;
        INSERT INTO sync_marks VALUES ('watchlist', NEW.profile_id || char(31) || NEW.media_id,
            CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER));
    END;
    CREATE TRIGGER sync_watchlist_update AFTER UPDATE ON watchlist BEGIN
        DELETE FROM sync_marks WHERE kind = 'watchlist' AND key = NEW.profile_id || char(31) || NEW.media_id;
        INSERT INTO sync_marks VALUES ('watchlist', NEW.profile_id || char(31) || NEW.media_id,
            CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER));
    END;
    CREATE TRIGGER sync_watchlist_delete AFTER DELETE ON watchlist BEGIN
        DELETE FROM sync_marks WHERE kind = 'watchlist' AND key = OLD.profile_id || char(31) || OLD.media_id;
        INSERT INTO sync_marks VALUES ('watchlist', OLD.profile_id || char(31) || OLD.media_id,
            CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER));
    END;
    CREATE TRIGGER sync_profile_insert AFTER INSERT ON profiles BEGIN
        DELETE FROM sync_marks WHERE kind = 'profile' AND key = NEW.id;
        INSERT INTO sync_marks VALUES ('profile', NEW.id,
            CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER));
    END;
    CREATE TRIGGER sync_profile_update AFTER UPDATE ON profiles BEGIN
        DELETE FROM sync_marks WHERE kind = 'profile' AND key = NEW.id;
        INSERT INTO sync_marks VALUES ('profile', NEW.id,
            CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER));
    END;
    CREATE TRIGGER sync_profile_delete AFTER DELETE ON profiles BEGIN
        DELETE FROM sync_marks WHERE kind = 'profile' AND key = OLD.id;
        INSERT INTO sync_marks VALUES ('profile', OLD.id,
            CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER));
    END;
    PRAGMA user_version = 3;
";

/// Drops the marks nobody can need any more.
pub(super) fn prune(conn: &Connection) {
    let before = chrono::Utc::now().timestamp_millis() - TOMBSTONE_DAYS * 86_400_000;
    let _ = conn.execute("DELETE FROM sync_marks WHERE at < ?1", [before]);
}

/// A picture's address, unless it may hold a key or a signature.
fn public(poster: Option<String>) -> Option<String> {
    poster.filter(|p| !sensitive(p))
}

fn read(conn: &Connection) -> rusqlite::Result<Local> {
    let mut out = Local::default();
    let mut stmt = conn.prepare("SELECT id, name, avatar_color, kids, created_at FROM profiles")?;
    let rows = stmt.query_map([], |r| {
        Ok((r.get(0)?, ProfileRecord { name: r.get(1)?, avatar_color: r.get(2)?, kids: r.get::<_, i64>(3)? != 0, created_at: r.get(4)? }))
    })?;
    out.profiles = rows.collect::<rusqlite::Result<_>>()?;
    // A film can have several rows (its episode is NULL, which is never a
    // duplicate to SQLite); the latest one is read last and stays.
    let mut stmt = conn.prepare(
        "SELECT profile_id, media_id, season_num, episode_num, provider_id, title, poster_url, episode_name,
                position_ms, duration_ms, last_watched_at, is_completed FROM watch_history ORDER BY last_watched_at, id",
    )?;
    let rows = stmt.query_map([], |r| {
        let (profile, media): (String, String) = (r.get(0)?, r.get(1)?);
        Ok((watched_key(&profile, &media, r.get(2)?, r.get(3)?), WatchEntry {
            provider_id: r.get(4)?,
            title: r.get(5)?,
            poster_url: public(r.get(6)?),
            episode_name: r.get(7)?,
            position_ms: r.get(8)?,
            duration_ms: r.get(9)?,
            last_watched_at: r.get(10)?,
            is_completed: r.get::<_, Option<i64>>(11)?.unwrap_or(0) != 0,
        }))
    })?;
    out.watch_history = rows.collect::<rusqlite::Result<_>>()?;
    let mut stmt = conn.prepare(
        "SELECT profile_id, media_id, provider_id, title, poster_url, tv_type, status, score, added_at FROM watchlist",
    )?;
    let rows = stmt.query_map([], |r| {
        let (profile, media): (String, String) = (r.get(0)?, r.get(1)?);
        Ok((format!("{profile}{SEP}{media}"), WatchlistEntry {
            provider_id: r.get(2)?,
            title: r.get(3)?,
            poster_url: public(r.get(4)?),
            tv_type: r.get(5)?,
            status: r.get(6)?,
            score: r.get(7)?,
            added_at: r.get(8)?,
        }))
    })?;
    out.watchlist = rows.collect::<rusqlite::Result<_>>()?;
    Ok(out)
}

fn is_colour(c: &str) -> bool {
    c.len() == 7 && c.starts_with('#') && c[1..].bytes().all(|b| b.is_ascii_hexdigit())
}

impl Database {
    /// Profiles, history and favourites of everyone, and when they changed.
    pub fn sync_read(&self) -> Result<(Local, BTreeMap<(Kind, String), i64>)> {
        let conn = self.conn.lock().unwrap();
        let local = read(&conn)?;
        let mut stmt = conn.prepare("SELECT kind, key, at FROM sync_marks")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))?;
        let mut marks = BTreeMap::new();
        for row in rows {
            let (kind, key, at) = row?;
            let kind = match kind.as_str() {
                "watched" => Kind::Watched,
                "watchlist" => Kind::Watchlist,
                "profile" => Kind::Profile,
                _ => continue,
            };
            marks.insert((kind, key), at);
        }
        Ok((local, marks))
    }

    /// Takes in the profiles, history and favourites of `merged`, all or nothing.
    /// `before` is what [`Self::sync_read`] gave when the sync began: what changed
    /// since stays as the user left it. Says whether anything was written.
    pub fn sync_write(&self, merged: &SyncSnapshot, before: &Local) -> Result<bool> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let now = read(&tx)?;
        let mut wrote = false;
        for (id, e) in &merged.profiles {
            let (is, was) = (now.profiles.get(id), before.profiles.get(id));
            if is != was || is == e.v.as_ref() {
                continue;
            }
            match &e.v {
                Some(p) if !id.trim().is_empty() && !p.name.trim().is_empty() && is_colour(&p.avatar_color) => {
                    tx.execute(
                        "INSERT INTO profiles (id, name, avatar_color, kids, created_at) VALUES (?1, ?2, ?3, ?4, ?5)
                         ON CONFLICT(id) DO UPDATE SET name = excluded.name, avatar_color = excluded.avatar_color,
                            kids = excluded.kids, created_at = excluded.created_at",
                        params![id, p.name.trim(), p.avatar_color, i64::from(p.kids), p.created_at],
                    )?;
                }
                None if id != DEFAULT_PROFILE => {
                    tx.execute("DELETE FROM watch_history WHERE profile_id = ?1", [id])?;
                    tx.execute("DELETE FROM watchlist WHERE profile_id = ?1", [id])?;
                    tx.execute("DELETE FROM profiles WHERE id = ?1", [id])?;
                }
                _ => continue,
            }
            wrote = true;
        }
        let known = |profile: &str| {
            tx.query_row("SELECT 1 FROM profiles WHERE id = ?1", [profile], |_| Ok(())).optional().map(|x| x.is_some())
        };
        for (key, e) in &merged.watch_history {
            let is = now.watch_history.get(key);
            if is != before.watch_history.get(key) || is == e.v.as_ref() {
                continue;
            }
            let Some((profile, media, season, episode)) = split_watched(key) else { continue };
            if !known(profile)? {
                continue;
            }
            // Not every picture is sent, so one this device has is kept.
            let poster: Option<String> = tx
                .query_row(
                    "SELECT poster_url FROM watch_history WHERE profile_id = ?1 AND media_id = ?2 AND season_num IS ?3 AND episode_num IS ?4
                     ORDER BY last_watched_at DESC",
                    params![profile, media, season, episode],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            tx.execute(
                "DELETE FROM watch_history WHERE profile_id = ?1 AND media_id = ?2 AND season_num IS ?3 AND episode_num IS ?4",
                params![profile, media, season, episode],
            )?;
            if let Some(w) = &e.v {
                tx.execute(
                    "INSERT INTO watch_history (profile_id, media_id, season_num, episode_num, provider_id, title, poster_url,
                        episode_name, position_ms, duration_ms, last_watched_at, is_completed)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                    params![
                        profile, media, season, episode, w.provider_id, w.title, w.poster_url.as_ref().or(poster.as_ref()),
                        w.episode_name, w.position_ms, w.duration_ms, w.last_watched_at, i64::from(w.is_completed),
                    ],
                )?;
            }
            wrote = true;
        }
        for (key, e) in &merged.watchlist {
            let is = now.watchlist.get(key);
            if is != before.watchlist.get(key) || is == e.v.as_ref() {
                continue;
            }
            let Some((profile, media)) = key.split_once(SEP) else { continue };
            if !known(profile)? {
                continue;
            }
            match &e.v {
                Some(l) => tx.execute(
                    "INSERT INTO watchlist (profile_id, media_id, provider_id, title, poster_url, tv_type, status, score, added_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                     ON CONFLICT(profile_id, media_id) DO UPDATE SET provider_id = excluded.provider_id, title = excluded.title,
                        poster_url = COALESCE(excluded.poster_url, watchlist.poster_url), tv_type = excluded.tv_type,
                        status = excluded.status, score = excluded.score, added_at = excluded.added_at",
                    params![profile, media, l.provider_id, l.title, l.poster_url, l.tv_type, l.status, l.score, l.added_at],
                )?,
                None => tx.execute("DELETE FROM watchlist WHERE profile_id = ?1 AND media_id = ?2", params![profile, media])?,
            };
            wrote = true;
        }
        tx.commit()?;
        Ok(wrote)
    }
}

#[cfg(test)]
mod tests {
    use turkostream_sync::{State, Times};

    use super::*;
    use crate::catalog::models::{Profile, WatchHistoryItem, WatchlistItem};

    fn watched(media: &str, episode: Option<i32>, position_ms: i64, at: i64) -> WatchHistoryItem {
        WatchHistoryItem {
            id: None,
            media_id: media.into(),
            provider_id: "p".into(),
            title: media.to_uppercase(),
            poster_url: None,
            episode_num: episode,
            season_num: episode.map(|_| 1),
            episode_name: None,
            position_ms,
            duration_ms: 100_000,
            last_watched_at: at,
            is_completed: false,
        }
    }

    fn liked(media: &str) -> WatchlistItem {
        WatchlistItem {
            id: None,
            media_id: media.into(),
            provider_id: "p".into(),
            title: media.to_uppercase(),
            poster_url: Some("https://image.tmdb.org/p.jpg".into()),
            tv_type: "Movie".into(),
            status: "favorite".into(),
            score: Some(7.5),
            added_at: 5,
        }
    }

    /// A device: its file and what it remembers of the vault.
    struct Device(Database, State);

    impl Device {
        fn new() -> Self {
            Self(Database::in_memory().unwrap(), State::default())
        }

        fn sync(&mut self, vault: &mut SyncSnapshot, first: i64) {
            let (before, marks) = self.0.sync_read().unwrap();
            let now = chrono::Utc::now().timestamp_millis();
            *vault = vault.merge(&self.1.collect(&before, &Times { now, first, marks }));
            self.0.sync_write(vault, &before).unwrap();
            let after = self.0.sync_read().unwrap().0;
            self.1 = State::settled(1, vault.clone(), &before, &after);
        }
    }

    #[test]
    fn two_catalogues_end_up_the_same() {
        let (mut a, mut b, mut vault) = (Device::new(), Device::new(), SyncSnapshot::default());
        let now = chrono::Utc::now().timestamp();
        let kids = Profile { id: "k".into(), name: "Çocuk".into(), avatar_color: "#2563A8".into(), kids: true, created_at: 10 };
        a.0.save_profile(&kids).unwrap();
        a.0.save_watch_progress(&watched("dizi", Some(1), 50, now - 100)).unwrap();
        a.0.save_watch_progress_for("k", &watched("film", None, 9, now - 90)).unwrap();
        a.0.set_watchlist_item(&liked("a")).unwrap();
        b.0.save_watch_progress(&watched("dizi", Some(1), 70, now - 50)).unwrap();
        b.0.save_watch_progress(&watched("dizi", Some(2), 5, now - 40)).unwrap();
        b.0.set_watchlist_item(&liked("b")).unwrap();
        a.sync(&mut vault, now * 1000);
        b.sync(&mut vault, 1);
        a.sync(&mut vault, 1);
        let same = |a: &Device, b: &Device| assert_eq!(a.0.sync_read().unwrap().0.watch_history, b.0.sync_read().unwrap().0.watch_history);
        same(&a, &b);
        let (la, lb) = (a.0.sync_read().unwrap().0, b.0.sync_read().unwrap().0);
        assert_eq!((la.profiles.len(), la.watch_history.len(), la.watchlist.len()), (2, 3, 2));
        assert_eq!(la.watchlist, lb.watchlist);
        assert_eq!(la.watch_history[&watched_key("default", "dizi", Some(1), Some(1))].position_ms, 70);

        // Liked again with another status: the mark of the first time gives way.
        a.0.set_watchlist_item(&WatchlistItem { status: "completed".into(), ..liked("a") }).unwrap();
        // Removed on one device, removed on the other; the rest stays.
        a.0.remove_from_watchlist("b").unwrap();
        a.0.remove_watch_history_item("dizi").unwrap();
        b.0.delete_profile("k").unwrap();
        a.sync(&mut vault, 1);
        b.sync(&mut vault, 1);
        a.sync(&mut vault, 1);
        same(&a, &b);
        let la = a.0.sync_read().unwrap().0;
        assert_eq!((la.profiles.len(), la.watch_history.len(), la.watchlist.len()), (1, 0, 1));
        assert_eq!(b.0.sync_read().unwrap().0.watchlist, la.watchlist);
        assert_eq!(la.watchlist["default\u{1f}a"].status, "completed");

        // Watched again after the deletion: it is back everywhere, once.
        b.0.save_watch_progress(&watched("dizi", Some(1), 5, now + 5)).unwrap();
        b.sync(&mut vault, 1);
        a.sync(&mut vault, 1);
        same(&a, &b);
        assert_eq!(a.0.get_watch_history(9).unwrap().len(), 1);
    }

    #[test]
    fn a_change_made_while_syncing_is_kept() {
        let db = Database::in_memory().unwrap();
        db.save_watch_progress(&watched("film", None, 10, 100)).unwrap();
        let (before, _) = db.sync_read().unwrap();
        let mut merged = State::default().collect(&before, &Times { now: 1_000_000, first: 1, ..Times::default() });
        for e in merged.watch_history.values_mut() {
            e.v.as_mut().unwrap().position_ms = 500;
        }
        // The film went on playing meanwhile.
        db.remove_watch_history_item("film").unwrap();
        db.save_watch_progress(&watched("film", None, 20, 200)).unwrap();
        assert!(!db.sync_write(&merged, &before).unwrap());
        assert_eq!(db.get_watch_history(9).unwrap()[0].position_ms, 20);
        // Nothing meanwhile: taken in, without a second row for the film.
        let (before, _) = db.sync_read().unwrap();
        assert!(db.sync_write(&merged, &before).unwrap());
        let rows = db.get_watch_history(9).unwrap();
        assert_eq!((rows.len(), rows[0].position_ms), (1, 500));
        assert!(!db.sync_write(&merged, &db.sync_read().unwrap().0).unwrap());
    }

    #[test]
    fn the_default_profile_and_odd_records_are_refused() {
        let db = Database::in_memory().unwrap();
        let (before, _) = db.sync_read().unwrap();
        let mut merged = SyncSnapshot::default();
        merged.profiles.insert(DEFAULT_PROFILE.into(), turkostream_sync::Lww { at: 9, v: None });
        merged.profiles.insert("x".into(), turkostream_sync::Lww { at: 9, v: Some(ProfileRecord { name: " ".into(), avatar_color: "#2563A8".into(), ..ProfileRecord::default() }) });
        merged.profiles.insert("y".into(), turkostream_sync::Lww { at: 9, v: Some(ProfileRecord { name: "Y".into(), avatar_color: "#ığ12".into(), ..ProfileRecord::default() }) });
        merged.watchlist.insert(format!("nobody{SEP}m"), turkostream_sync::Lww { at: 9, v: Some(WatchlistEntry::default()) });
        merged.watch_history.insert("broken".into(), turkostream_sync::Lww { at: 9, v: Some(WatchEntry::default()) });
        assert!(!db.sync_write(&merged, &before).unwrap());
        assert_eq!(db.sync_read().unwrap().0, before);
    }
}
