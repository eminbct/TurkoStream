// TurkoStream: taken from Cloudstream-Desktop-App (Rust Edition) src-tauri/src/database.rs @4ebc128.
// Use permitted per docs/PERMISSIONS.md; modifications are listed in THIRD_PARTY.md.
use super::models::{PluginManifest, Profile, RepositoryEntry, RepositoryManifest, SearchHistoryItem, WatchHistoryItem, WatchlistItem};
use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

mod sync;

/// One installed plugin file, keyed by its repo-scoped plugin key.
#[derive(Debug, Clone, Default)]
pub struct InstalledRecord {
    pub key: String,
    pub name: String,
    pub internal_name: String,
    pub version: i32,
    pub repo_url: String,
    pub repo_id: String,
    /// File name inside the plugins directory.
    pub file: String,
    pub enabled: bool,
    pub installed_at: i64,
    /// Engine provider name → provider key (persisted so keys stay stable).
    pub provider_keys: std::collections::BTreeMap<String, String>,
    pub sha256: String,
    /// Cached engine `plugin_info` JSON (`providers`, `hasSettings`, ...) valid while `info_sig` matches.
    pub info_json: Option<String>,
    /// File signature (`len:mtime_ns:sha256`) matching `info_json`.
    pub info_sig: Option<String>,
}

/// One installed Stremio addon. Its address holds the user's keys and is not
/// here: it is sealed in `source_secrets`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StremioAddon {
    pub id: String,
    pub name: String,
    pub host: String,
    pub manifest_json: String,
    pub enabled: bool,
    pub refreshed_at: i64,
}

/// The profile every installation has. It cannot be deleted.
pub const DEFAULT_PROFILE: &str = "default";
/// Name of the default profile until the user gives it one.
pub const DEFAULT_PROFILE_NAME: &str = "Varsayılan";

#[derive(Clone)]
pub struct Database {
    conn: Arc<Mutex<Connection>>,
    /// Whose history and favourites are read and written.
    profile: Arc<Mutex<String>>,
}

impl Database {
    pub fn new(db_path: PathBuf) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(&db_path)?;
        let _ = conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA temp_store = MEMORY;
            PRAGMA busy_timeout = 5000;
            PRAGMA cache_size = -4000;
            ",
        );
        keep_v1_copy(&conn, &db_path);
        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
            profile: Arc::new(Mutex::new(DEFAULT_PROFILE.into())),
        };
        db.init_tables()?;
        Ok(db)
    }

    pub fn in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
            profile: Arc::new(Mutex::new(DEFAULT_PROFILE.into())),
        };
        db.init_tables()?;
        Ok(db)
    }

    fn init_tables(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS watch_history (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                media_id TEXT NOT NULL,
                provider_id TEXT NOT NULL,
                title TEXT NOT NULL,
                poster_url TEXT,
                episode_num INTEGER,
                season_num INTEGER,
                episode_name TEXT,
                position_ms INTEGER NOT NULL,
                duration_ms INTEGER NOT NULL,
                last_watched_at INTEGER NOT NULL,
                is_completed INTEGER DEFAULT 0,
                UNIQUE(media_id, episode_num, season_num)
            );

            CREATE TABLE IF NOT EXISTS watchlist (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                media_id TEXT NOT NULL UNIQUE,
                provider_id TEXT NOT NULL,
                title TEXT NOT NULL,
                poster_url TEXT,
                tv_type TEXT NOT NULL,
                status TEXT NOT NULL,
                score REAL,
                added_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS repositories (
                url TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                manifest_json TEXT NOT NULL,
                icon_url TEXT,
                plugin_count INTEGER DEFAULT 0,
                added_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS installed_plugins (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                version INTEGER NOT NULL,
                repo_url TEXT NOT NULL,
                file_path TEXT NOT NULL,
                is_enabled INTEGER DEFAULT 1,
                installed_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS search_history (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                search_text TEXT NOT NULL,
                searched_at INTEGER NOT NULL,
                types TEXT NOT NULL,
                key TEXT NOT NULL UNIQUE
            );

            CREATE TABLE IF NOT EXISTS app_settings (
                key TEXT PRIMARY KEY,
                value_json TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS downloads (
                id TEXT PRIMARY KEY,
                parent_id TEXT NOT NULL,
                url TEXT NOT NULL,
                source_api TEXT NOT NULL,
                media_title TEXT NOT NULL,
                episode_title TEXT,
                season_num INTEGER,
                episode_num INTEGER,
                tv_type TEXT NOT NULL,
                poster_url TEXT,
                file_path TEXT NOT NULL,
                total_bytes INTEGER DEFAULT 0,
                downloaded_bytes INTEGER DEFAULT 0,
                status TEXT NOT NULL,
                error_message TEXT,
                headers_json TEXT,
                created_at INTEGER NOT NULL,
                completed_at INTEGER
            );
            ",
        )?;

        // Safe migration for older tables
        let _ = conn.execute("ALTER TABLE repositories ADD COLUMN icon_url TEXT", []);
        let _ = conn.execute("ALTER TABLE repositories ADD COLUMN plugin_count INTEGER DEFAULT 0", []);
        // v2: persist custom request headers so resume can replay them
        let _ = conn.execute("ALTER TABLE downloads ADD COLUMN headers_json TEXT", []);
        // Offline downloads: the job, without any address or key in it.
        let _ = conn.execute("ALTER TABLE downloads ADD COLUMN job_json TEXT", []);
        // TurkoStream: repo-scoped plugin identity (see catalog::identity).
        let _ = conn.execute("ALTER TABLE installed_plugins ADD COLUMN internal_name TEXT", []);
        let _ = conn.execute("ALTER TABLE installed_plugins ADD COLUMN repo_id TEXT", []);
        let _ = conn.execute("ALTER TABLE installed_plugins ADD COLUMN provider_keys TEXT", []);
        let _ = conn.execute("ALTER TABLE installed_plugins ADD COLUMN sha256 TEXT", []);
        let _ = conn.execute("ALTER TABLE installed_plugins ADD COLUMN info_json TEXT", []);
        let _ = conn.execute("ALTER TABLE installed_plugins ADD COLUMN info_sig TEXT", []);
        drop(conn);
        self.migrate()?;
        let _ = self.conn.lock().unwrap().execute_batch(
            "
            CREATE INDEX IF NOT EXISTS idx_history_profile_last ON watch_history(profile_id, last_watched_at DESC);
            CREATE INDEX IF NOT EXISTS idx_history_profile_title ON watch_history(profile_id, LOWER(title));
            CREATE INDEX IF NOT EXISTS idx_watchlist_profile_added ON watchlist(profile_id, added_at DESC);
            ",
        );
        Ok(())
    }

    /// Numbered schema steps, each applied once and whole. A build from before
    /// step 2 cannot save progress into a newer file: `catalog-v1.db`, written
    /// beside it before that step, is what such a build can go back to.
    fn migrate(&self) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        // The write lock comes first, so two processes cannot both apply a step.
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let version: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version < 1 {
            // An addon's address holds the user's keys, so it is not here: it
            // lives encrypted in `source_secrets`, and `host` is what is shown.
            tx.execute_batch(
                "
                CREATE TABLE IF NOT EXISTS stremio_addons (
                    id TEXT PRIMARY KEY,
                    manifest_id TEXT NOT NULL,
                    name TEXT NOT NULL,
                    version TEXT NOT NULL,
                    host TEXT NOT NULL,
                    manifest_json TEXT NOT NULL,
                    enabled INTEGER NOT NULL DEFAULT 1,
                    position INTEGER NOT NULL DEFAULT 0,
                    added_at INTEGER NOT NULL,
                    refreshed_at INTEGER NOT NULL
                );

                CREATE TABLE IF NOT EXISTS source_secrets (
                    key TEXT PRIMARY KEY,
                    sealed BLOB NOT NULL
                );

                PRAGMA user_version = 1;
                ",
            )?;
        }
        if version < 2 {
            // SQLite cannot change a UNIQUE rule in place, so both tables are
            // written anew. Row ids stay as they were.
            let rows = |sql: &str| tx.query_row(sql, [], |r| r.get::<_, i64>(0));
            let before = (rows("SELECT COUNT(*) FROM watch_history")?, rows("SELECT COUNT(*) FROM watchlist")?);
            tx.execute_batch(
                "
                CREATE TABLE profiles (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    avatar_color TEXT NOT NULL,
                    kids INTEGER NOT NULL DEFAULT 0,
                    created_at INTEGER NOT NULL
                );

                CREATE TABLE watch_history_v2 (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    profile_id TEXT NOT NULL DEFAULT 'default',
                    media_id TEXT NOT NULL,
                    provider_id TEXT NOT NULL,
                    title TEXT NOT NULL,
                    poster_url TEXT,
                    episode_num INTEGER,
                    season_num INTEGER,
                    episode_name TEXT,
                    position_ms INTEGER NOT NULL,
                    duration_ms INTEGER NOT NULL,
                    last_watched_at INTEGER NOT NULL,
                    is_completed INTEGER DEFAULT 0,
                    UNIQUE(profile_id, media_id, episode_num, season_num)
                );
                INSERT INTO watch_history_v2 (id, media_id, provider_id, title, poster_url, episode_num, season_num,
                        episode_name, position_ms, duration_ms, last_watched_at, is_completed)
                    SELECT id, media_id, provider_id, title, poster_url, episode_num, season_num,
                        episode_name, position_ms, duration_ms, last_watched_at, is_completed FROM watch_history;

                CREATE TABLE watchlist_v2 (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    profile_id TEXT NOT NULL DEFAULT 'default',
                    media_id TEXT NOT NULL,
                    provider_id TEXT NOT NULL,
                    title TEXT NOT NULL,
                    poster_url TEXT,
                    tv_type TEXT NOT NULL,
                    status TEXT NOT NULL,
                    score REAL,
                    added_at INTEGER NOT NULL,
                    UNIQUE(profile_id, media_id)
                );
                INSERT INTO watchlist_v2 (id, media_id, provider_id, title, poster_url, tv_type, status, score, added_at)
                    SELECT id, media_id, provider_id, title, poster_url, tv_type, status, score, added_at FROM watchlist;
                ",
            )?;
            let after = (rows("SELECT COUNT(*) FROM watch_history_v2")?, rows("SELECT COUNT(*) FROM watchlist_v2")?);
            // Leaving here undoes the whole step.
            anyhow::ensure!(before == after, "profile migration copied {after:?} of {before:?} rows");
            tx.execute(
                "INSERT INTO profiles (id, name, avatar_color, kids, created_at) VALUES (?1, ?2, '#7157D9', 0, ?3)",
                params![DEFAULT_PROFILE, DEFAULT_PROFILE_NAME, chrono::Utc::now().timestamp()],
            )?;
            tx.execute_batch(
                "
                DROP TABLE watch_history;
                ALTER TABLE watch_history_v2 RENAME TO watch_history;
                DROP TABLE watchlist;
                ALTER TABLE watchlist_v2 RENAME TO watchlist;
                PRAGMA user_version = 2;
                ",
            )?;
        }
        if version < 3 {
            tx.execute_batch(sync::STEP)?;
        }
        sync::prune(&tx);
        tx.commit()?;
        Ok(())
    }

    /// The profile whose history and favourites are in use.
    pub fn active_profile(&self) -> String {
        self.profile.lock().unwrap().clone()
    }

    /// Switches to `id`. A profile that no longer exists falls back to the default
    /// one. Returns the one now in use.
    pub fn use_profile(&self, id: &str) -> Result<Profile> {
        let all = self.profiles()?;
        let chosen = all.iter().find(|p| p.id == id).or_else(|| all.iter().find(|p| p.id == DEFAULT_PROFILE)).cloned();
        let chosen = chosen.ok_or_else(|| anyhow::anyhow!("no default profile"))?;
        self.profile.lock().unwrap().clone_from(&chosen.id);
        Ok(chosen)
    }

    /// Every profile, the default one first, then oldest first.
    pub fn profiles(&self) -> Result<Vec<Profile>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, name, avatar_color, kids, created_at FROM profiles ORDER BY id <> 'default', created_at, id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(Profile { id: r.get(0)?, name: r.get(1)?, avatar_color: r.get(2)?, kids: r.get::<_, i64>(3)? != 0, created_at: r.get(4)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Adds a profile or changes the name, colour and kids mode of one.
    pub fn save_profile(&self, p: &Profile) -> Result<()> {
        anyhow::ensure!(!p.id.trim().is_empty() && !p.name.trim().is_empty(), "a profile needs an id and a name");
        self.conn.lock().unwrap().execute(
            "INSERT INTO profiles (id, name, avatar_color, kids, created_at) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET name = excluded.name, avatar_color = excluded.avatar_color, kids = excluded.kids",
            params![p.id, p.name.trim(), p.avatar_color, i64::from(p.kids), p.created_at],
        )?;
        Ok(())
    }

    /// Deletes a profile with its history and favourites. The default one stays.
    pub fn delete_profile(&self, id: &str) -> Result<()> {
        anyhow::ensure!(id != DEFAULT_PROFILE, "the default profile cannot be deleted");
        {
            let mut conn = self.conn.lock().unwrap();
            let tx = conn.transaction()?;
            tx.execute("DELETE FROM watch_history WHERE profile_id = ?1", params![id])?;
            tx.execute("DELETE FROM watchlist WHERE profile_id = ?1", params![id])?;
            tx.execute("DELETE FROM profiles WHERE id = ?1", params![id])?;
            tx.commit()?;
        }
        let mut active = self.profile.lock().unwrap();
        if *active == id {
            *active = DEFAULT_PROFILE.into();
        }
        Ok(())
    }

    pub fn save_watch_progress(&self, item: &WatchHistoryItem) -> Result<()> {
        self.save_watch_progress_for(&self.active_profile(), item)
    }

    /// Saves for `profile`, whichever is in use now: a video belongs to whoever
    /// started it. Nothing is saved for a profile deleted since.
    pub fn save_watch_progress_for(&self, profile: &str, item: &WatchHistoryItem) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "
            INSERT INTO watch_history (
                media_id, provider_id, title, poster_url, episode_num, season_num,
                episode_name, position_ms, duration_ms, last_watched_at, is_completed, profile_id
            ) SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12
                WHERE EXISTS (SELECT 1 FROM profiles WHERE id = ?12)
            ON CONFLICT(profile_id, media_id, episode_num, season_num) DO UPDATE SET
                position_ms = excluded.position_ms,
                duration_ms = excluded.duration_ms,
                last_watched_at = excluded.last_watched_at,
                is_completed = excluded.is_completed,
                poster_url = COALESCE(excluded.poster_url, watch_history.poster_url),
                title = excluded.title
            ",
            params![
                item.media_id,
                item.provider_id,
                item.title,
                item.poster_url,
                item.episode_num,
                item.season_num,
                item.episode_name,
                item.position_ms,
                item.duration_ms,
                item.last_watched_at,
                if item.is_completed { 1 } else { 0 },
                profile,
            ],
        )?;
        Ok(())
    }

    pub fn get_watch_history(&self, limit: usize) -> Result<Vec<WatchHistoryItem>> {
        let profile = self.active_profile();
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, media_id, provider_id, title, poster_url, episode_num, season_num,
                    episode_name, position_ms, duration_ms, last_watched_at, is_completed
             FROM watch_history
             WHERE profile_id = ?2
             ORDER BY last_watched_at DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64, profile], |row| {
            Ok(WatchHistoryItem {
                id: Some(row.get(0)?),
                media_id: row.get(1)?,
                provider_id: row.get(2)?,
                title: row.get(3)?,
                poster_url: row.get(4)?,
                episode_num: row.get(5)?,
                season_num: row.get(6)?,
                episode_name: row.get(7)?,
                position_ms: row.get(8)?,
                duration_ms: row.get(9)?,
                last_watched_at: row.get(10)?,
                is_completed: row.get::<_, i64>(11)? == 1,
            })
        })?;

        let mut list = Vec::new();
        for r in rows {
            list.push(r?);
        }
        Ok(list)
    }

    pub fn get_progress_for_media(&self, media_id: &str) -> Result<Option<WatchHistoryItem>> {
        let profile = self.active_profile();
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, media_id, provider_id, title, poster_url, episode_num, season_num,
                    episode_name, position_ms, duration_ms, last_watched_at, is_completed
             FROM watch_history
             WHERE profile_id = ?2 AND media_id = ?1
             ORDER BY last_watched_at DESC
             LIMIT 1",
        )?;
        let mut rows = stmt.query_map(params![media_id, profile], |row| {
            Ok(WatchHistoryItem {
                id: Some(row.get(0)?),
                media_id: row.get(1)?,
                provider_id: row.get(2)?,
                title: row.get(3)?,
                poster_url: row.get(4)?,
                episode_num: row.get(5)?,
                season_num: row.get(6)?,
                episode_name: row.get(7)?,
                position_ms: row.get(8)?,
                duration_ms: row.get(9)?,
                last_watched_at: row.get(10)?,
                is_completed: row.get::<_, i64>(11)? == 1,
            })
        })?;

        if let Some(first) = rows.next() {
            Ok(Some(first?))
        } else {
            Ok(None)
        }
    }

    pub fn get_media_watch_history(&self, media_id: &str, title: Option<&str>) -> Result<Vec<WatchHistoryItem>> {
        let profile = self.active_profile();
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, media_id, provider_id, title, poster_url, episode_num, season_num,
                    episode_name, position_ms, duration_ms, last_watched_at, is_completed
             FROM watch_history
             WHERE profile_id = ?3
               AND (media_id = ?1 OR (?2 IS NOT NULL AND LOWER(title) = LOWER(?2)))
             ORDER BY season_num ASC, episode_num ASC",
        )?;
        let rows = stmt.query_map(params![media_id, title, profile], |row| {
            Ok(WatchHistoryItem {
                id: Some(row.get(0)?),
                media_id: row.get(1)?,
                provider_id: row.get(2)?,
                title: row.get(3)?,
                poster_url: row.get(4)?,
                episode_num: row.get(5)?,
                season_num: row.get(6)?,
                episode_name: row.get(7)?,
                position_ms: row.get(8)?,
                duration_ms: row.get(9)?,
                last_watched_at: row.get(10)?,
                is_completed: row.get::<_, i64>(11)? == 1,
            })
        })?;

        let mut list = Vec::new();
        for r in rows {
            list.push(r?);
        }
        Ok(list)
    }

    pub fn get_watchlist(&self) -> Result<Vec<WatchlistItem>> {
        let profile = self.active_profile();
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, media_id, provider_id, title, poster_url, tv_type, status, score, added_at
             FROM watchlist
             WHERE profile_id = ?1
             ORDER BY added_at DESC",
        )?;
        let rows = stmt.query_map(params![profile], |row| {
            Ok(WatchlistItem {
                id: Some(row.get(0)?),
                media_id: row.get(1)?,
                provider_id: row.get(2)?,
                title: row.get(3)?,
                poster_url: row.get(4)?,
                tv_type: row.get(5)?,
                status: row.get(6)?,
                score: row.get(7)?,
                added_at: row.get(8)?,
            })
        })?;

        let mut list = Vec::new();
        for r in rows {
            list.push(r?);
        }
        Ok(list)
    }

    pub fn set_watchlist_item(&self, item: &WatchlistItem) -> Result<()> {
        let profile = self.active_profile();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "
            INSERT INTO watchlist (media_id, provider_id, title, poster_url, tv_type, status, score, added_at, profile_id)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
            ON CONFLICT(profile_id, media_id) DO UPDATE SET
                status = excluded.status,
                score = excluded.score,
                poster_url = COALESCE(excluded.poster_url, watchlist.poster_url)
            ",
            params![
                item.media_id,
                item.provider_id,
                item.title,
                item.poster_url,
                item.tv_type,
                item.status,
                item.score,
                item.added_at,
                profile,
            ],
        )?;
        Ok(())
    }

    pub fn remove_from_watchlist(&self, media_id: &str) -> Result<()> {
        let profile = self.active_profile();
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM watchlist WHERE profile_id = ?2 AND media_id = ?1", params![media_id, profile])?;
        Ok(())
    }

    pub fn clear_watch_history(&self) -> Result<()> {
        let profile = self.active_profile();
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM watch_history WHERE profile_id = ?1", params![profile])?;
        Ok(())
    }

    pub fn remove_watch_history_item(&self, media_id: &str) -> Result<()> {
        let profile = self.active_profile();
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM watch_history WHERE profile_id = ?2 AND media_id = ?1", params![media_id, profile])?;
        Ok(())
    }

    pub fn save_repository(&self, repo: &RepositoryEntry, manifest_json: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "
            INSERT INTO repositories (url, name, manifest_json, icon_url, plugin_count, added_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            ON CONFLICT(url) DO UPDATE SET
                name = excluded.name,
                manifest_json = excluded.manifest_json,
                icon_url = excluded.icon_url,
                plugin_count = excluded.plugin_count,
                added_at = excluded.added_at
            ",
            params![
                repo.url,
                repo.name,
                manifest_json,
                repo.icon_url,
                repo.plugin_count as i64,
                repo.added_at,
            ],
        )?;
        Ok(())
    }

    pub fn get_repositories(&self) -> Result<Vec<RepositoryEntry>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT url, name, icon_url, plugin_count, added_at FROM repositories 
             ORDER BY CASE WHEN url LIKE '%nehal-CloudStream%' THEN 0 ELSE 1 END, added_at DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            let count: i64 = row.get(3).unwrap_or(0);
            let url: String = row.get(0)?;
            let is_default = url.trim().eq_ignore_ascii_case("https://raw.githubusercontent.com/nehalDIU/nehal-CloudStream/master/repo.json")
                || url.contains("nehalDIU/nehal-CloudStream")
                || url.contains("nehal-CloudStream");
            Ok(RepositoryEntry {
                url,
                name: row.get(1)?,
                icon_url: row.get(2)?,
                manifest_version: Some(1),
                plugin_count: count as usize,
                added_at: row.get(4)?,
                is_default: Some(is_default),
            })
        })?;

        let mut list = Vec::new();
        for r in rows {
            list.push(r?);
        }
        Ok(list)
    }

    /// Manifests of every repository, with the repository row they belong to.
    pub fn get_repository_manifests(&self) -> Result<Vec<(RepositoryEntry, RepositoryManifest)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT url, name, icon_url, plugin_count, added_at, manifest_json FROM repositories
             ORDER BY CASE WHEN url LIKE '%nehal-CloudStream%' THEN 0 ELSE 1 END, added_at DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            let count: i64 = row.get(3).unwrap_or(0);
            let url: String = row.get(0)?;
            let is_default = url.trim().eq_ignore_ascii_case("https://raw.githubusercontent.com/nehalDIU/nehal-CloudStream/master/repo.json")
                || url.contains("nehalDIU/nehal-CloudStream")
                || url.contains("nehal-CloudStream");
            let entry = RepositoryEntry {
                url,
                name: row.get(1)?,
                icon_url: row.get(2)?,
                manifest_version: Some(1),
                plugin_count: count as usize,
                added_at: row.get(4)?,
                is_default: Some(is_default),
            };
            let json: String = row.get(5)?;
            Ok((entry, json))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (entry, json) = row?;
            if let Ok(m) = serde_json::from_str::<RepositoryManifest>(&json) {
                out.push((entry, m));
            }
        }
        Ok(out)
    }

    /// Copy of the whole database (consistent snapshot), for a migration to fall back on.
    pub fn snapshot_to(&self, dest: &std::path::Path) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let d = dest.to_string_lossy().replace('\'', "''");
        conn.execute_batch(&format!("VACUUM INTO '{d}'"))?;
        Ok(())
    }

    /// A value of `source_secrets`, still encrypted (`services::secret_store`).
    pub fn source_secret(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.query_row("SELECT sealed FROM source_secrets WHERE key = ?1", [key], |r| r.get(0)).optional()?)
    }

    pub fn set_source_secret(&self, key: &str, sealed: &[u8]) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("INSERT INTO source_secrets (key, sealed) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET sealed = excluded.sealed", params![key, sealed])?;
        Ok(())
    }

    pub fn delete_source_secret(&self, key: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM source_secrets WHERE key = ?1", [key])?;
        Ok(())
    }

    /// Installed Stremio addons, in the user's order.
    pub fn stremio_addons(&self) -> Result<Vec<StremioAddon>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT id, name, host, manifest_json, enabled, refreshed_at FROM stremio_addons ORDER BY position, added_at, id")?;
        let rows = stmt.query_map([], |r| {
            Ok(StremioAddon { id: r.get(0)?, name: r.get(1)?, host: r.get(2)?, manifest_json: r.get(3)?, enabled: r.get::<_, i64>(4)? != 0, refreshed_at: r.get(5)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Adds an addon at the end, or refreshes one that is there: its place and
    /// whether it is on stay as the user left them.
    pub fn save_stremio_addon(&self, a: &StremioAddon, manifest_id: &str, version: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO stremio_addons (id, manifest_id, name, version, host, manifest_json, enabled, position, added_at, refreshed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, (SELECT COALESCE(MAX(position), -1) + 1 FROM stremio_addons), ?8, ?8)
             ON CONFLICT(id) DO UPDATE SET manifest_id = excluded.manifest_id, name = excluded.name, version = excluded.version,
                host = excluded.host, manifest_json = excluded.manifest_json, refreshed_at = excluded.refreshed_at",
            params![a.id, manifest_id, a.name, version, a.host, a.manifest_json, a.enabled as i64, a.refreshed_at],
        )?;
        Ok(())
    }

    pub fn set_stremio_addon_enabled(&self, id: &str, enabled: bool) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("UPDATE stremio_addons SET enabled = ?2 WHERE id = ?1", params![id, enabled as i64])?;
        Ok(())
    }

    /// Stores the order of `ids`, all of it or none.
    pub fn order_stremio_addons(&self, ids: &[String]) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        for (i, id) in ids.iter().enumerate() {
            tx.execute("UPDATE stremio_addons SET position = ?2 WHERE id = ?1", params![id, i as i64])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The addon and its sealed address go together.
    pub fn delete_stremio_addon(&self, id: &str, secret: &str) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM source_secrets WHERE key = ?1", [secret])?;
        tx.execute("DELETE FROM stremio_addons WHERE id = ?1", [id])?;
        tx.commit()?;
        Ok(())
    }

    pub fn installed_records(&self) -> Result<Vec<InstalledRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, name, version, repo_url, file_path, is_enabled, installed_at,
                    internal_name, repo_id, provider_keys, sha256, info_json, info_sig
             FROM installed_plugins ORDER BY installed_at, id",
        )?;
        let rows = stmt.query_map([], |r| {
            let keys: Option<String> = r.get(9)?;
            Ok(InstalledRecord {
                key: r.get(0)?,
                name: r.get(1)?,
                version: r.get(2)?,
                repo_url: r.get(3)?,
                file: r.get(4)?,
                enabled: r.get::<_, i64>(5).unwrap_or(1) != 0,
                installed_at: r.get(6)?,
                internal_name: r.get::<_, Option<String>>(7)?.unwrap_or_default(),
                repo_id: r.get::<_, Option<String>>(8)?.unwrap_or_default(),
                provider_keys: keys.and_then(|k| serde_json::from_str(&k).ok()).unwrap_or_default(),
                sha256: r.get::<_, Option<String>>(10)?.unwrap_or_default(),
                info_json: r.get::<_, Option<String>>(11)?,
                info_sig: r.get::<_, Option<String>>(12)?,
            })
        })?;
        Ok(rows.flatten().collect())
    }

    /// Insert or update by plugin key; never touches another key's row.
    pub fn upsert_installed(&self, rec: &InstalledRecord) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO installed_plugins
                (id, name, version, repo_url, file_path, is_enabled, installed_at, internal_name, repo_id, provider_keys, sha256, info_json, info_sig)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(id) DO UPDATE SET
                name = excluded.name, version = excluded.version, repo_url = excluded.repo_url,
                file_path = excluded.file_path, is_enabled = excluded.is_enabled,
                internal_name = excluded.internal_name, repo_id = excluded.repo_id,
                provider_keys = excluded.provider_keys, sha256 = excluded.sha256,
                info_json = excluded.info_json, info_sig = excluded.info_sig",
            params![
                rec.key,
                rec.name,
                rec.version,
                rec.repo_url,
                rec.file,
                rec.enabled as i64,
                rec.installed_at,
                rec.internal_name,
                rec.repo_id,
                serde_json::to_string(&rec.provider_keys).unwrap_or_else(|_| "{}".into()),
                rec.sha256,
                rec.info_json,
                rec.info_sig,
            ],
        )?;
        Ok(())
    }

    /// Only the provider-name → key map of one plugin; every other column
    /// (the `plugin_info` cache above all) stays as stored.
    pub fn update_provider_keys(&self, key: &str, provider_keys: &std::collections::BTreeMap<String, String>) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE installed_plugins SET provider_keys = ?2 WHERE id = ?1",
            params![key, serde_json::to_string(provider_keys).unwrap_or_else(|_| "{}".into())],
        )?;
        Ok(())
    }

    pub fn save_plugin_info(&self, key: &str, info_json: &str, info_sig: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE installed_plugins SET info_json = ?2, info_sig = ?3 WHERE id = ?1",
            params![key, info_json, info_sig],
        )?;
        Ok(())
    }

    pub fn clear_plugin_info(&self, key: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE installed_plugins SET info_json = NULL, info_sig = NULL WHERE id = ?1",
            params![key],
        )?;
        Ok(())
    }

    pub fn delete_installed(&self, key: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM installed_plugins WHERE id = ?1", params![key])?;
        Ok(())
    }

    pub fn delete_installed_batch(&self, keys: &[String]) -> Result<usize> {
        if keys.is_empty() {
            return Ok(0);
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let mut deleted = 0usize;
        {
            let mut stmt = tx.prepare("DELETE FROM installed_plugins WHERE id = ?1")?;
            for key in keys {
                deleted += stmt.execute(params![key])?;
            }
        }
        tx.commit()?;
        Ok(deleted)
    }

    pub fn set_installed_enabled(&self, key: &str, enabled: bool) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("UPDATE installed_plugins SET is_enabled = ?2 WHERE id = ?1", params![key, enabled as i64])?;
        Ok(())
    }

    pub fn delete_repository(&self, url: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM repositories WHERE url = ?1", params![url])?;
        Ok(())
    }

    pub fn delete_all_repositories(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM repositories", [])?;
        Ok(())
    }

    pub fn get_repository_manifest_json(&self, url: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT manifest_json FROM repositories WHERE url = ?1")?;
        let mut rows = stmt.query_map(params![url], |row| row.get::<_, String>(0))?;
        if let Some(r) = rows.next() {
            Ok(Some(r?))
        } else {
            Ok(None)
        }
    }

    pub fn get_all_repository_manifest_jsons(&self) -> Result<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT manifest_json FROM repositories")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut list = Vec::new();
        for r in rows {
            if let Ok(s) = r {
                list.push(s);
            }
        }
        Ok(list)
    }

    pub fn get_all_repository_plugins(&self) -> Result<Vec<PluginManifest>> {
        let jsons = self.get_all_repository_manifest_jsons()?;
        let mut all_plugins = Vec::new();
        for json_str in jsons {
            if let Ok(manifest) = serde_json::from_str::<RepositoryManifest>(&json_str) {
                all_plugins.extend(manifest.plugins);
            }
        }
        Ok(all_plugins)
    }

    pub fn add_search_history(&self, item: &SearchHistoryItem) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let types_json = serde_json::to_string(&item.types).unwrap_or_else(|_| "[]".to_string());
        conn.execute(
            "
            INSERT INTO search_history (search_text, searched_at, types, key)
            VALUES (?1, ?2, ?3, ?4)
            ON CONFLICT(key) DO UPDATE SET
                searched_at = excluded.searched_at,
                types = excluded.types;
            ",
            params![item.search_text, item.searched_at, types_json, item.key],
        )?;
        Ok(())
    }

    pub fn get_search_history(&self, limit: usize) -> Result<Vec<SearchHistoryItem>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "
            SELECT id, search_text, searched_at, types, key
            FROM search_history
            ORDER BY searched_at DESC
            LIMIT ?1
            ",
        )?;

        let rows = stmt.query_map(params![limit as i64], |row| {
            let id: i64 = row.get(0)?;
            let search_text: String = row.get(1)?;
            let searched_at: i64 = row.get(2)?;
            let types_str: String = row.get(3)?;
            let key: String = row.get(4)?;

            let types = serde_json::from_str(&types_str).unwrap_or_default();

            Ok(SearchHistoryItem {
                id: Some(id),
                search_text,
                searched_at,
                types,
                key,
            })
        })?;

        let mut list = Vec::new();
        for r in rows {
            list.push(r?);
        }
        Ok(list)
    }

    pub fn remove_search_history_item(&self, key: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM search_history WHERE key = ?1", params![key])?;
        Ok(())
    }

    pub fn clear_search_history(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM search_history", [])?;
        Ok(())
    }

    /// Adds a download or writes what changed about it. The address it is fetched
    /// from and its headers are never stored: they carry access keys, and are asked
    /// for again from the source when needed.
    pub fn upsert_download(&self, item: &DownloadDbRecord) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "
            INSERT INTO downloads (
                id, parent_id, url, source_api, media_title, episode_title,
                season_num, episode_num, tv_type, poster_url, file_path,
                total_bytes, downloaded_bytes, status, error_message, job_json,
                created_at, completed_at
            ) VALUES (?1, ?2, '', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
            ON CONFLICT(id) DO UPDATE SET
                url = '',
                headers_json = NULL,
                file_path = excluded.file_path,
                total_bytes = excluded.total_bytes,
                downloaded_bytes = excluded.downloaded_bytes,
                status = excluded.status,
                error_message = excluded.error_message,
                job_json = excluded.job_json,
                completed_at = excluded.completed_at
            ",
            params![
                item.id,
                item.parent_id,
                item.source_api,
                item.media_title,
                item.episode_title,
                item.season_num,
                item.episode_num,
                item.tv_type,
                item.poster_url,
                item.file_path,
                item.total_bytes.cast_signed(),
                item.downloaded_bytes.cast_signed(),
                item.status,
                item.error_message,
                item.job_json,
                item.created_at,
                item.completed_at
            ],
        )?;
        Ok(())
    }

    /// Every download, the newest first.
    pub fn get_all_downloads(&self) -> Result<Vec<DownloadDbRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, parent_id, source_api, media_title, episode_title,
                    season_num, episode_num, tv_type, poster_url, file_path,
                    total_bytes, downloaded_bytes, status, error_message, job_json,
                    created_at, completed_at
             FROM downloads
             ORDER BY created_at DESC, season_num, episode_num",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(DownloadDbRecord {
                id: row.get(0)?,
                parent_id: row.get(1)?,
                source_api: row.get(2)?,
                media_title: row.get(3)?,
                episode_title: row.get(4)?,
                season_num: row.get(5)?,
                episode_num: row.get(6)?,
                tv_type: row.get(7)?,
                poster_url: row.get(8)?,
                file_path: row.get(9)?,
                total_bytes: row.get::<_, i64>(10)?.max(0).cast_unsigned(),
                downloaded_bytes: row.get::<_, i64>(11)?.max(0).cast_unsigned(),
                status: row.get(12)?,
                error_message: row.get(13)?,
                job_json: row.get(14)?,
                created_at: row.get(15)?,
                completed_at: row.get(16)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn delete_download(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM downloads WHERE id = ?1", params![id])?;
        Ok(())
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DownloadDbRecord {
    pub id: String,
    pub parent_id: String,
    pub source_api: String,
    pub media_title: String,
    pub episode_title: Option<String>,
    pub season_num: Option<i32>,
    pub episode_num: Option<i32>,
    pub tv_type: String,
    pub poster_url: Option<String>,
    pub file_path: String,
    pub total_bytes: u64,
    pub downloaded_bytes: u64,
    pub status: String,
    pub error_message: Option<String>,
    /// What to fetch, the choices made and how far each stage is, as JSON.
    pub job_json: Option<String>,
    pub created_at: i64,
    pub completed_at: Option<i64>,
}

/// Before step 2 rewrites the history and favourites of an existing file, a copy
/// of the file is left beside it. Failing to is no reason not to open: the step
/// itself is all or nothing.
fn keep_v1_copy(conn: &Connection, path: &std::path::Path) {
    let one = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap_or(0);
    let copy = path.with_file_name("catalog-v1.db");
    if one("PRAGMA user_version") >= 2 || copy.exists() {
        return;
    }
    // Asked one by one: a very old file may have only one of the tables.
    if one("SELECT COUNT(*) FROM watch_history") + one("SELECT COUNT(*) FROM watchlist") == 0 {
        return;
    }
    if let Err(e) = conn.execute("VACUUM INTO ?1", params![copy.to_string_lossy()]) {
        eprintln!("[catalog] no copy of the old catalogue: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ts-{name}-{}-{}", std::process::id(), chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn seen(media: &str, episode: Option<i32>, position_ms: i64) -> WatchHistoryItem {
        WatchHistoryItem {
            id: None,
            media_id: media.into(),
            provider_id: "p".into(),
            title: format!("T {media}"),
            poster_url: None,
            episode_num: episode,
            season_num: episode.map(|_| 1),
            episode_name: None,
            position_ms,
            duration_ms: 100_000,
            last_watched_at: position_ms,
            is_completed: false,
        }
    }

    fn liked(media: &str) -> WatchlistItem {
        WatchlistItem {
            id: None,
            media_id: media.into(),
            provider_id: "p".into(),
            title: format!("T {media}"),
            poster_url: None,
            tv_type: "Movie".into(),
            status: "favorite".into(),
            score: None,
            added_at: 1,
        }
    }

    fn profile(id: &str) -> Profile {
        Profile { id: id.into(), name: id.to_uppercase(), avatar_color: "#2563A8".into(), kids: false, created_at: 10 }
    }

    /// A real v1 file: every history and favourite row comes through with its id
    /// and values, now owned by the default profile.
    #[test]
    fn profiles_step_keeps_every_row_of_a_v1_file() {
        let dir = temp("db-v2");
        let path = dir.join("catalog.db");
        {
            let old = Connection::open(&path).unwrap();
            old.execute_batch(
                "
                CREATE TABLE watch_history (id INTEGER PRIMARY KEY AUTOINCREMENT, media_id TEXT NOT NULL, provider_id TEXT NOT NULL,
                    title TEXT NOT NULL, poster_url TEXT, episode_num INTEGER, season_num INTEGER, episode_name TEXT,
                    position_ms INTEGER NOT NULL, duration_ms INTEGER NOT NULL, last_watched_at INTEGER NOT NULL,
                    is_completed INTEGER DEFAULT 0, UNIQUE(media_id, episode_num, season_num));
                CREATE TABLE watchlist (id INTEGER PRIMARY KEY AUTOINCREMENT, media_id TEXT NOT NULL UNIQUE, provider_id TEXT NOT NULL,
                    title TEXT NOT NULL, poster_url TEXT, tv_type TEXT NOT NULL, status TEXT NOT NULL, score REAL, added_at INTEGER NOT NULL);
                PRAGMA user_version = 1;
                ",
            )
            .unwrap();
            for i in 0..500 {
                // One film in five has no episode number.
                let episode = (i % 5 != 0).then_some(i % 5);
                old.execute(
                    "INSERT INTO watch_history (media_id, provider_id, title, poster_url, episode_num, season_num, episode_name, position_ms, duration_ms, last_watched_at, is_completed)
                     VALUES (?1, 'p', ?2, 'https://i.example/a.jpg', ?3, ?4, 'Bölüm', ?5, 90000, ?6, ?7)",
                    params![format!("m{}", i / 5), format!("Başlık {}", i / 5), episode, episode.map(|_| 1), i * 10, 1000 + i, i % 2],
                )
                .unwrap();
            }
            for i in 0..80 {
                old.execute(
                    "INSERT INTO watchlist (media_id, provider_id, title, tv_type, status, score, added_at) VALUES (?1, 'p', 'F', 'Movie', 'favorite', 7.5, ?2)",
                    params![format!("m{i}"), i],
                )
                .unwrap();
            }
            old.execute("DELETE FROM watch_history WHERE id = 7", []).unwrap();
        }
        let dump = |conn: &Connection, sql: &str| -> Vec<String> {
            let mut stmt = conn.prepare(sql).unwrap();
            let n = stmt.column_count();
            stmt.query_map([], |r| Ok((0..n).map(|i| format!("{:?}|", r.get_ref(i).unwrap())).collect())).unwrap().map(Result::unwrap).collect()
        };
        let history = "SELECT id, media_id, provider_id, title, poster_url, episode_num, season_num, episode_name, position_ms, duration_ms, last_watched_at, is_completed FROM watch_history ORDER BY id";
        let favourites = "SELECT id, media_id, provider_id, title, poster_url, tv_type, status, score, added_at FROM watchlist ORDER BY id";
        let (h, f) = {
            let old = Connection::open(&path).unwrap();
            (dump(&old, history), dump(&old, favourites))
        };
        assert_eq!((h.len(), f.len()), (499, 80));
        for _ in 0..2 {
            let db = Database::new(path.clone()).unwrap();
            {
                let conn = db.conn.lock().unwrap();
                assert_eq!(conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).unwrap(), 3);
                assert_eq!(dump(&conn, history), h);
                assert_eq!(dump(&conn, favourites), f);
            }
            assert_eq!(db.get_watch_history(1000).unwrap().len(), 499);
            assert_eq!(db.get_watchlist().unwrap().len(), 80);
            let all = db.profiles().unwrap();
            assert_eq!(all.iter().map(|p| (p.id.as_str(), p.name.as_str())).collect::<Vec<_>>(), [(DEFAULT_PROFILE, DEFAULT_PROFILE_NAME)]);
        }
        // The copy an older build can open is still a v1 file.
        let copy = Connection::open(dir.join("catalog-v1.db")).unwrap();
        assert_eq!(copy.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
        assert_eq!(dump(&copy, history), h);
        drop(copy);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn profiles_keep_separate_progress_and_favourites() {
        let db = Database::in_memory().unwrap();
        db.save_profile(&profile("p2")).unwrap();
        db.save_watch_progress(&seen("m", Some(1), 1_000)).unwrap();
        db.set_watchlist_item(&liked("m")).unwrap();
        db.set_watchlist_item(&liked("only-default")).unwrap();

        assert_eq!(db.use_profile("p2").unwrap().id, "p2");
        assert!(db.get_watch_history(10).unwrap().is_empty());
        assert!(db.get_watchlist().unwrap().is_empty());
        db.save_watch_progress(&seen("m", Some(1), 70_000)).unwrap();
        db.set_watchlist_item(&liked("m")).unwrap();
        assert_eq!(db.get_progress_for_media("m").unwrap().unwrap().position_ms, 70_000);
        assert_eq!(db.get_media_watch_history("m", Some("T m")).unwrap().len(), 1);
        // A video started before the switch still belongs to who started it.
        db.save_watch_progress_for(DEFAULT_PROFILE, &seen("m", Some(1), 2_000)).unwrap();
        assert_eq!(db.get_progress_for_media("m").unwrap().unwrap().position_ms, 70_000);
        db.remove_from_watchlist("m").unwrap();
        db.clear_watch_history().unwrap();

        db.use_profile(DEFAULT_PROFILE).unwrap();
        assert_eq!(db.get_progress_for_media("m").unwrap().unwrap().position_ms, 2_000);
        assert_eq!(db.get_watchlist().unwrap().len(), 2);
    }

    #[test]
    fn default_profile_cannot_be_deleted_and_others_take_their_rows_along() {
        let db = Database::in_memory().unwrap();
        db.save_watch_progress(&seen("m", None, 5)).unwrap();
        assert!(db.delete_profile(DEFAULT_PROFILE).is_err());
        assert_eq!(db.profiles().unwrap().len(), 1);

        db.save_profile(&profile("p2")).unwrap();
        db.use_profile("p2").unwrap();
        db.save_watch_progress(&seen("m", None, 9)).unwrap();
        db.set_watchlist_item(&liked("m")).unwrap();
        db.delete_profile("p2").unwrap();
        assert_eq!(db.active_profile(), DEFAULT_PROFILE);
        assert_eq!(db.get_watch_history(10).unwrap().iter().map(|h| h.position_ms).collect::<Vec<_>>(), [5]);
        // Late progress of a deleted profile leaves nothing behind.
        db.save_watch_progress_for("p2", &seen("m", Some(1), 9)).unwrap();
        let left = |sql: &str| db.conn.lock().unwrap().query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(left("SELECT COUNT(*) FROM watch_history WHERE profile_id = 'p2'"), 0);
        assert_eq!(left("SELECT COUNT(*) FROM watchlist"), 0);
        assert_eq!(db.use_profile("p2").unwrap().id, DEFAULT_PROFILE, "an unknown profile opens the default one");
    }

    #[test]
    fn editing_a_profile_keeps_its_age() {
        let db = Database::in_memory().unwrap();
        db.save_profile(&profile("p2")).unwrap();
        db.save_profile(&Profile { name: " Çocuk ".into(), kids: true, created_at: 99, ..profile("p2") }).unwrap();
        let p = db.profiles().unwrap().pop().unwrap();
        assert_eq!((p.name.as_str(), p.kids, p.created_at), ("Çocuk", true, 10));
        assert!(db.save_profile(&Profile { name: "  ".into(), ..profile("p3") }).is_err());
    }

    #[test]
    fn test_database_watch_progress() {
        let db = Database::in_memory().unwrap();

        let item = WatchHistoryItem {
            id: None,
            media_id: "test-movie-1".to_string(),
            provider_id: "NetMirror".to_string(),
            title: "Test Movie".to_string(),
            poster_url: Some("http://example.com/poster.jpg".to_string()),
            episode_num: None,
            season_num: None,
            episode_name: None,
            position_ms: 45000,
            duration_ms: 120000,
            last_watched_at: 1700000000,
            is_completed: false,
        };

        db.save_watch_progress(&item).unwrap();

        let fetched = db.get_progress_for_media("test-movie-1").unwrap();
        assert!(fetched.is_some());
        let f = fetched.unwrap();
        assert_eq!(f.title, "Test Movie");
        assert_eq!(f.position_ms, 45000);
        assert_eq!(f.duration_ms, 120000);

        let list = db.get_watch_history(10).unwrap();
        assert_eq!(list.len(), 1);
    }

    #[test]
    fn stremio_addons_keep_their_order_and_state() {
        let db = Database::in_memory().unwrap();
        let addon = |id: &str, at| StremioAddon { id: id.into(), name: id.to_uppercase(), host: "h.io".into(), manifest_json: "{}".into(), enabled: true, refreshed_at: at };
        let ids = || db.stremio_addons().unwrap().into_iter().map(|a| a.id).collect::<Vec<_>>();
        for id in ["a", "b", "c"] {
            db.save_stremio_addon(&addon(id, 1), "m", "1.0").unwrap();
            db.set_source_secret(&format!("addon:{id}"), b"x").unwrap();
        }
        assert_eq!(ids(), ["a", "b", "c"]);
        db.order_stremio_addons(&["c".into(), "a".into(), "b".into()]).unwrap();
        db.set_stremio_addon_enabled("a", false).unwrap();
        // A refresh changes neither the place nor the switch.
        db.save_stremio_addon(&StremioAddon { name: "Yeni".into(), ..addon("a", 9) }, "m", "2.0").unwrap();
        assert_eq!(ids(), ["c", "a", "b"]);
        let a = db.stremio_addons().unwrap().remove(1);
        assert_eq!((a.name.as_str(), a.enabled, a.refreshed_at), ("Yeni", false, 9));
        db.delete_stremio_addon("c", "addon:c").unwrap();
        assert_eq!(ids(), ["a", "b"]);
        assert_eq!(db.source_secret("addon:c").unwrap(), None);
        assert!(db.source_secret("addon:a").unwrap().is_some());
        db.save_stremio_addon(&addon("d", 1), "m", "1.0").unwrap();
        assert_eq!(ids(), ["a", "b", "d"]);
    }

    #[test]
    fn test_repository_manifests_single_query() {
        let db = Database::in_memory().unwrap();
        let repo = RepositoryEntry {
            url: "https://example.com/repo.json".to_string(),
            name: "Example".to_string(),
            icon_url: None,
            manifest_version: Some(1),
            plugin_count: 1,
            added_at: 1700000000,
            is_default: Some(false),
        };
        let manifest = r#"{"name":"Example","url":"https://example.com/repo.json","manifest_version":1,"plugins":[]}"#;
        db.save_repository(&repo, manifest).unwrap();
        let manifests = db.get_repository_manifests().unwrap();
        assert_eq!(manifests.len(), 1);
        assert_eq!(manifests[0].0.url, repo.url);
        assert_eq!(manifests[0].1.name, "Example");
        assert!(manifests[0].1.plugins.is_empty());
    }

    #[test]
    fn test_plugin_info_cache_round_trip() {
        let db = Database::in_memory().unwrap();
        let rec = InstalledRecord {
            key: "repo:demo".into(),
            name: "Demo".into(),
            internal_name: "Demo".into(),
            version: 1,
            repo_url: "https://example.com/repo.json".into(),
            repo_id: "repo".into(),
            file: "Demo.cs3".into(),
            enabled: true,
            installed_at: 100,
            provider_keys: Default::default(),
            sha256: "abc".into(),
            info_json: None,
            info_sig: None,
        };
        db.upsert_installed(&rec).unwrap();
        db.save_plugin_info("repo:demo", r#"{"providers":[{"name":"Demo"}]}"#, "123:456:abc").unwrap();
        let rows = db.installed_records().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].info_sig.as_deref(), Some("123:456:abc"));
        assert!(rows[0].info_json.as_deref().unwrap().contains("Demo"));
        db.clear_plugin_info("repo:demo").unwrap();
        let rows = db.installed_records().unwrap();
        assert!(rows[0].info_json.is_none());
        assert!(rows[0].info_sig.is_none());
    }

    #[test]
    fn test_delete_installed_batch() {
        let dir = std::env::temp_dir().join(format!(
            "ts-db-batch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let db = Database::new(dir.join("catalog.db")).unwrap();
        let make = |k: &str| InstalledRecord {
            key: k.into(),
            name: k.into(),
            internal_name: k.into(),
            version: 1,
            repo_url: "https://example.com/repo.json".into(),
            repo_id: "repo".into(),
            file: format!("{k}.cs3"),
            enabled: true,
            installed_at: 100,
            provider_keys: Default::default(),
            sha256: "abc".into(),
            info_json: None,
            info_sig: None,
        };
        for k in ["repo:a", "repo:b", "repo:c"] {
            db.upsert_installed(&make(k)).unwrap();
        }
        assert_eq!(db.delete_installed_batch(&[]).unwrap(), 0);
        let removed = db
            .delete_installed_batch(&["repo:a".to_string(), "repo:c".to_string()])
            .unwrap();
        assert_eq!(removed, 2);
        let left = db.installed_records().unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].key, "repo:b");
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file from before numbered steps keeps its rows and gains the new
    /// tables; opening it again changes nothing.
    #[test]
    fn older_files_are_migrated_once_and_keep_their_rows() {
        let dir = std::env::temp_dir().join(format!(
            "ts-db-migrate-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("catalog.db");
        {
            let old = Connection::open(&path).unwrap();
            old.execute_batch(
                "
                CREATE TABLE installed_plugins (id TEXT PRIMARY KEY, name TEXT NOT NULL, version INTEGER NOT NULL, repo_url TEXT NOT NULL,
                    file_path TEXT NOT NULL, is_enabled INTEGER DEFAULT 1, installed_at INTEGER NOT NULL);
                INSERT INTO installed_plugins VALUES ('p', 'P', 3, 'https://example.com/r.json', 'p.cs3', 1, 100);
                CREATE TABLE watchlist (id INTEGER PRIMARY KEY AUTOINCREMENT, media_id TEXT NOT NULL UNIQUE, provider_id TEXT NOT NULL,
                    title TEXT NOT NULL, poster_url TEXT, tv_type TEXT NOT NULL, status TEXT NOT NULL, score REAL, added_at INTEGER NOT NULL);
                INSERT INTO watchlist (media_id, provider_id, title, tv_type, status, added_at) VALUES ('m', 'x', 'Film', 'Movie', 'Watching', 5);
                ",
            )
            .unwrap();
        }
        let count = |db: &Database, sql: &str| db.conn.lock().unwrap().query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        for pass in 0..2 {
            let db = Database::new(path.clone()).unwrap();
            assert_eq!(count(&db, "PRAGMA user_version"), 3);
            assert_eq!(count(&db, "SELECT COUNT(*) FROM watchlist WHERE title = 'Film'"), 1);
            assert_eq!(count(&db, "SELECT version FROM installed_plugins WHERE id = 'p'"), 3);
            assert_eq!(count(&db, "SELECT COUNT(*) FROM source_secrets"), pass);
            if pass == 0 {
                db.conn.lock().unwrap().execute("INSERT INTO source_secrets VALUES ('k', x'00')", []).unwrap();
            }
        }
        // A file from a newer build is opened as it is.
        Connection::open(&path).unwrap().execute_batch("PRAGMA user_version = 9").unwrap();
        assert_eq!(count(&Database::new(path.clone()).unwrap(), "PRAGMA user_version"), 9);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn downloads_table_keeps_the_job_and_no_address() {
        let dir = std::env::temp_dir().join(format!("ts_db_downloads_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("catalog.db");
        {
            // A row an older build left, with an address and headers in it.
            let db = Database::new(path.clone()).unwrap();
            db.conn.lock().unwrap().execute(
                "INSERT INTO downloads (id, parent_id, url, source_api, media_title, tv_type, file_path, status, headers_json, created_at)
                 VALUES ('a', 'm', 'https://cdn.example/x?token=GIZLI', 'p', 'Film', 'Movie', 'eski', 'paused', '{\"Cookie\":\"GIZLI\"}', 1)", []).unwrap();
        }
        let db = Database::new(path.clone()).unwrap();
        let mut r = db.get_all_downloads().unwrap().remove(0);
        assert_eq!((r.status.as_str(), r.job_json.as_deref(), r.total_bytes), ("paused", None, 0));
        r.file_path = "yeni".into();
        r.job_json = Some("{}".into());
        r.total_bytes = 5_000_000_000;
        db.upsert_download(&r).unwrap();
        let back = db.get_all_downloads().unwrap().remove(0);
        assert_eq!((back.file_path.as_str(), back.job_json.as_deref(), back.total_bytes), ("yeni", Some("{}"), 5_000_000_000));
        let kept: (String, Option<String>) = db.conn.lock().unwrap()
            .query_row("SELECT url, headers_json FROM downloads", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(kept, (String::new(), None));
        db.delete_download("a").unwrap();
        assert!(db.get_all_downloads().unwrap().is_empty());
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
