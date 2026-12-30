//! Product name, environment-variable aliases and the one-time carry-over of
//! data from the app's earlier names (Vayou, KasmayanStream).
//!
//! Migration only ever *copies* out of the old folders: they stay exactly as
//! they were and running it again is harmless. A marker file records a clean
//! pass so later launches skip the walk.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const NAME: &str = "TurkoStream";
/// Written into a destination after a clean pass.
const MARKER: &str = ".migrated-turkostream-v1";
/// Written into a destination before the first copy: a pass that failed part
/// way resumes into the same folder instead of setting it aside again.
const IN_PROGRESS: &str = ".migrating-turkostream-v1";

/// Read an environment variable under its current name, falling back to the
/// names earlier builds used. The fallbacks are temporary: drop them once
/// nobody's scripts still set the old spelling.
pub fn env(current: &str, legacy: &[&str]) -> Option<OsString> {
    if let Some(v) = std::env::var_os(current) {
        return Some(v);
    }
    legacy.iter().find_map(|k| {
        let v = std::env::var_os(k)?;
        tracing::warn!("{k} is deprecated; use {current}");
        Some(v)
    })
}

fn data_env() -> Option<OsString> {
    env("TURKOSTREAM_DATA", &["KASMAYANSTREAM_DATA"])
}

fn config_env() -> Option<OsString> {
    env("TURKOSTREAM_CONFIG", &["KASMAYANSTREAM_CONFIG"])
}

/// `%LOCALAPPDATA%\TurkoStream` unless `TURKOSTREAM_DATA` (or its old name)
/// points elsewhere.
pub fn data_dir() -> PathBuf {
    data_env()
        .map(PathBuf::from)
        .or_else(|| dirs::data_local_dir().map(|d| d.join(NAME)))
        .unwrap_or_else(|| PathBuf::from("TurkoStream-data"))
}

/// `%APPDATA%\TurkoStream`: the settings file lives here, unless
/// `TURKOSTREAM_CONFIG` (or its old name) points elsewhere (tools/verify.ps1
/// isolation).
pub fn config_dir() -> PathBuf {
    if let Some(d) = config_env() {
        return PathBuf::from(d);
    }
    dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join(NAME)
}

/// A process started from a Claude Code session on Windows runs inside the
/// desktop app's MSIX container, which overlays `%LOCALAPPDATA%`/`%APPDATA%`
/// with its own `LocalCache`. Opening the real catalog from there split it:
/// the container wrote a shadow `catalog.db` while the `-wal` stayed real, and
/// two main files then shared one WAL (2026-12-06 corruption). So inside such
/// a session the app only runs on explicit, separate data and config folders.
pub fn agent_isolation_error() -> Option<String> {
    agent_isolation_check(std::env::var_os("CLAUDECODE").is_some(), data_env().is_some(), config_env().is_some())
}

/// An explicit data or config directory (tests, isolated runs): such a
/// profile must not write machine-wide state like HKCU file associations.
#[cfg(all(windows, not(debug_assertions)))]
pub fn isolated_profile() -> bool {
    data_env().is_some() || config_env().is_some()
}

fn agent_isolation_check(agent: bool, data: bool, config: bool) -> Option<String> {
    (agent && !(data && config)).then(|| {
        "started from a Claude Code session without TURKOSTREAM_DATA and TURKOSTREAM_CONFIG: \
         refusing to open the user's real data through the app container's virtualized AppData \
         (use tools/run-isolated.ps1 or tools/verify.ps1)"
            .to_string()
    })
}

/// Copy what the old names left behind into the new locations. Call before
/// anything reads settings or the catalog.
pub fn migrate_legacy() {
    // An explicit data directory is the user's own choice, not a legacy one.
    if data_env().is_none() {
        if let Some(local) = dirs::data_local_dir() {
            carry(&[local.join("KasmayanStream")], &local.join(NAME), &["tmp"]);
        }
    }
    // Same for an explicit config directory: an isolated profile must not
    // inherit the user's old settings file.
    if config_env().is_none() {
        if let Some(cfg) = dirs::config_dir() {
            carry(&[cfg.join("KasmayanStream"), cfg.join("Vayou")], &cfg.join(NAME), &[]);
        }
    }
}

/// Copy the first existing folder of `sources` (newest name first) into `to`.
///
/// `to` may already hold data from a still older build under the same name
/// (TurkoStream → KasmayanStream → TurkoStream): that data predates the
/// source, and merging file by file would pair a stale `catalog.db` with the
/// source's `catalog.db-wal`. Such a folder is renamed aside, not merged and
/// not deleted.
fn carry(sources: &[PathBuf], to: &Path, skip_dirs: &[&str]) {
    if to.join(MARKER).exists() {
        return;
    }
    let Some(from) = sources.iter().find(|s| s.is_dir()) else { return };
    if !to.join(IN_PROGRESS).exists() && has_entries(to) {
        let aside = aside_name(to);
        if let Err(e) = fs::rename(to, &aside) {
            // Never copy into stale data; retry on the next launch.
            tracing::warn!(dir = %to.display(), "migration: cannot set the older folder aside: {e}");
            return;
        }
        tracing::info!(from = %to.display(), to = %aside.display(), "migration: older data set aside");
    }
    if let Err(e) = fs::create_dir_all(to).and_then(|()| fs::write(to.join(IN_PROGRESS), b"")) {
        tracing::warn!(dir = %to.display(), "migration: {e}");
        return;
    }
    let mut failed = 0usize;
    let copied = copy_missing(from, to, skip_dirs, &mut failed);
    tracing::info!(from = %from.display(), to = %to.display(), copied, failed, "migrated data from the previous app name");
    if failed == 0 && fs::write(to.join(MARKER), b"").is_ok() {
        let _ = fs::remove_file(to.join(IN_PROGRESS));
    }
}

fn has_entries(dir: &Path) -> bool {
    fs::read_dir(dir).is_ok_and(|mut e| e.next().is_some())
}

/// `<to>.pre-kasmayan-<secs>`, unique next to `to`.
fn aside_name(to: &Path) -> PathBuf {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let base = format!("{}.pre-kasmayan-{secs}", to.file_name().unwrap_or_default().to_string_lossy());
    let mut p = to.with_file_name(&base);
    let mut n = 1;
    while p.exists() {
        p = to.with_file_name(format!("{base}-{n}"));
        n += 1;
    }
    p
}

/// Recursively copy files that do not exist at the destination yet.
fn copy_missing(from: &Path, to: &Path, skip_dirs: &[&str], failed: &mut usize) -> usize {
    if let Err(e) = fs::create_dir_all(to) {
        tracing::warn!(dir = %to.display(), "migration: {e}");
        *failed += 1;
        return 0;
    }
    let Ok(entries) = fs::read_dir(from) else {
        *failed += 1;
        return 0;
    };
    let mut copied = 0;
    for entry in entries.flatten() {
        let (src, name) = (entry.path(), entry.file_name());
        let dst = to.join(&name);
        let Ok(kind) = entry.file_type() else {
            *failed += 1;
            continue;
        };
        if kind.is_dir() {
            if skip_dirs.iter().any(|d| name.to_string_lossy().eq_ignore_ascii_case(d)) {
                continue;
            }
            copied += copy_missing(&src, &dst, skip_dirs, failed);
        } else if kind.is_file() && !dst.exists() {
            // The old build's own markers say nothing about this folder.
            let n = name.to_string_lossy();
            if n.starts_with(".migrated-") || n.starts_with(".migrating-") {
                continue;
            }
            match copy_file(&src, &dst) {
                Ok(()) => copied += 1,
                Err(e) => {
                    tracing::warn!(file = %src.display(), "migration: {e}");
                    *failed += 1;
                }
            }
        }
    }
    copied
}

/// Copy through a temporary name so a crash never leaves a half-written file
/// that the next pass would mistake for a finished one.
fn copy_file(src: &Path, dst: &Path) -> io::Result<()> {
    let mut tmp = dst.as_os_str().to_owned();
    tmp.push(".migrating");
    let tmp = PathBuf::from(tmp);
    fs::copy(src, &tmp)?;
    fs::rename(&tmp, dst)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ts-brand-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn asides(root: &Path) -> Vec<PathBuf> {
        fs::read_dir(root)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.file_name().unwrap().to_string_lossy().contains(".pre-kasmayan-"))
            .collect()
    }

    #[test]
    fn copies_into_fresh_folder_and_is_repeatable() {
        let root = scratch("copy");
        let (old, new) = (root.join("KasmayanStream"), root.join("TurkoStream"));
        fs::create_dir_all(old.join("plugins")).unwrap();
        fs::create_dir_all(old.join("tmp")).unwrap();
        fs::write(old.join("catalog.db"), b"old-db").unwrap();
        fs::write(old.join("catalog.db-wal"), b"old-wal").unwrap();
        fs::write(old.join(".migrated-v1"), b"").unwrap();
        fs::write(old.join("plugins").join("a.cs3"), b"plugin").unwrap();
        fs::write(old.join("tmp").join("junk"), b"x").unwrap();

        carry(std::slice::from_ref(&old), &new, &["tmp"]);
        assert_eq!(fs::read(new.join("catalog.db")).unwrap(), b"old-db");
        assert_eq!(fs::read(new.join("catalog.db-wal")).unwrap(), b"old-wal");
        assert_eq!(fs::read(new.join("plugins").join("a.cs3")).unwrap(), b"plugin");
        assert!(!new.join("tmp").exists());
        assert!(!new.join(".migrated-v1").exists());
        assert!(new.join(MARKER).exists());
        assert!(!new.join(IN_PROGRESS).exists());
        assert!(asides(&root).is_empty());
        assert_eq!(fs::read(old.join("catalog.db")).unwrap(), b"old-db", "source untouched");
        assert!(old.join("tmp").join("junk").exists(), "source untouched");

        // The marker stops later passes, even with the source edited and the
        // destination now in use.
        fs::write(old.join("later.txt"), b"later").unwrap();
        fs::write(new.join("catalog.db"), b"new-db").unwrap();
        carry(std::slice::from_ref(&old), &new, &["tmp"]);
        assert!(!new.join("later.txt").exists());
        assert_eq!(fs::read(new.join("catalog.db")).unwrap(), b"new-db");
        assert!(asides(&root).is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn older_data_under_the_new_name_is_set_aside_not_merged() {
        let root = scratch("stale");
        let (old, new) = (root.join("KasmayanStream"), root.join("TurkoStream"));
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("catalog.db"), b"current-db").unwrap();
        fs::write(old.join("catalog.db-wal"), b"current-wal").unwrap();
        fs::create_dir_all(new.join("plugins")).unwrap();
        fs::write(new.join("catalog.db"), b"stale-db").unwrap();
        fs::write(new.join("plugins").join("old.cs3"), b"stale-plugin").unwrap();

        carry(std::slice::from_ref(&old), &new, &["tmp"]);
        assert_eq!(fs::read(new.join("catalog.db")).unwrap(), b"current-db", "db and wal come from one source");
        assert_eq!(fs::read(new.join("catalog.db-wal")).unwrap(), b"current-wal");
        assert!(!new.join("plugins").join("old.cs3").exists());
        let aside = asides(&root);
        assert_eq!(aside.len(), 1);
        assert_eq!(fs::read(aside[0].join("catalog.db")).unwrap(), b"stale-db", "older data kept");
        assert_eq!(fs::read(aside[0].join("plugins").join("old.cs3")).unwrap(), b"stale-plugin");
        assert_eq!(fs::read(old.join("catalog.db")).unwrap(), b"current-db", "source untouched");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn interrupted_pass_resumes_without_setting_aside_again() {
        let root = scratch("resume");
        let (old, new) = (root.join("KasmayanStream"), root.join("TurkoStream"));
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("a"), b"a").unwrap();
        fs::write(old.join("b"), b"b").unwrap();
        fs::create_dir_all(&new).unwrap();
        fs::write(new.join(IN_PROGRESS), b"").unwrap();
        fs::write(new.join("a"), b"a").unwrap();

        carry(std::slice::from_ref(&old), &new, &[]);
        assert!(asides(&root).is_empty());
        assert_eq!(fs::read(new.join("b")).unwrap(), b"b");
        assert!(new.join(MARKER).exists());
        assert!(!new.join(IN_PROGRESS).exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn first_existing_source_wins() {
        let root = scratch("order");
        let (kas, vayou, new) = (root.join("KasmayanStream"), root.join("Vayou"), root.join("TurkoStream"));
        fs::create_dir_all(&vayou).unwrap();
        fs::write(vayou.join("config.json"), b"vayou").unwrap();
        carry(&[kas.clone(), vayou.clone()], &new, &[]);
        assert_eq!(fs::read(new.join("config.json")).unwrap(), b"vayou");

        let new2 = root.join("TurkoStream2");
        fs::create_dir_all(&kas).unwrap();
        fs::write(kas.join("config.json"), b"kasmayan").unwrap();
        carry(&[kas, vayou], &new2, &[]);
        assert_eq!(fs::read(new2.join("config.json")).unwrap(), b"kasmayan");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_source_is_a_no_op() {
        let root = scratch("none");
        fs::create_dir_all(root.join("new")).unwrap();
        fs::write(root.join("new").join("catalog.db"), b"own").unwrap();
        carry(&[root.join("absent")], &root.join("new"), &[]);
        assert_eq!(fs::read(root.join("new").join("catalog.db")).unwrap(), b"own");
        assert!(!root.join("new").join(MARKER).exists());
        assert!(asides(&root).is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn agent_sessions_need_both_isolated_folders() {
        assert!(agent_isolation_check(true, false, false).is_some());
        assert!(agent_isolation_check(true, true, false).is_some());
        assert!(agent_isolation_check(true, false, true).is_some());
        assert!(agent_isolation_check(true, true, true).is_none());
        // Outside an agent session nothing changes for the user.
        assert!(agent_isolation_check(false, false, false).is_none());
    }
}
