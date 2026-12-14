//! The installed-plugin registry: joins the plugin files on disk with the
//! `installed_plugins` table, and adopts files that have no record yet.
//!
//! Before repo-scoping a plugin was "installed" if a file of its (sanitised) name
//! existed, so the file's repository was never recorded. `sync` adopts such files
//! once: the exact file hash (or a name only one repository lists) says which repo
//! they came from; otherwise they go under the local group. Nothing is renamed,
//! deleted or overwritten by the adoption, and the database is snapshotted first.

use super::database::{Database, InstalledRecord};
use super::identity::{self, LegacyMatch, Listed};
use super::models::PluginManifest;
use super::plugins::PluginManager;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::PathBuf;

#[derive(Clone)]
pub struct Inst {
    pub rec: InstalledRecord,
    pub path: PathBuf,
    /// What the file's own manifest says (icon, description, language, types).
    pub manifest: PluginManifest,
}

fn sha_of(path: &std::path::Path) -> String {
    std::fs::read(path).map(|b| Sha256::digest(&b).iter().map(|x| format!("{x:02x}")).collect()).unwrap_or_default()
}

fn mtime_secs(path: &std::path::Path) -> i64 {
    path.metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs() as i64)
}

/// Files on disk ⨝ database rows. Rows whose file is gone are dropped (the file
/// is the source of truth for "installed"); files without a row are adopted.
pub fn sync(pm: &PluginManager, db: &Database) -> Vec<Inst> {
    let files = pm.list_installed_plugins().unwrap_or_default();
    let mut recs = db.installed_records().unwrap_or_default();
    let file_name = |m: &PluginManifest| -> String {
        std::path::Path::new(&m.plugin_url).file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default()
    };

    for r in recs.clone() {
        if !files.iter().any(|f| file_name(f).eq_ignore_ascii_case(&r.file)) {
            db.delete_installed(&r.key).ok();
            recs.retain(|x| x.key != r.key);
        }
    }

    let orphans: Vec<&PluginManifest> =
        files.iter().filter(|f| !recs.iter().any(|r| r.file.eq_ignore_ascii_case(&file_name(f)))).collect();
    if !orphans.is_empty() {
        let bak = pm.plugins_dir().parent().map(|d| d.join("catalog.db.pre-repo-scope.bak"));
        if let Some(b) = bak.filter(|b| !b.exists()) {
            if let Err(e) = db.snapshot_to(&b) {
                tracing::warn!("catalog snapshot before plugin adoption failed: {e}");
            }
        }
        let manifests = db.get_repository_manifests().unwrap_or_default();
        let listed: Vec<Listed> = manifests
            .iter()
            .flat_map(|(r, m)| {
                m.plugins.iter().map(move |p| Listed {
                    repo_url: r.url.as_str(),
                    name: p.name.as_str(),
                    internal_name: p.internal_name.as_deref(),
                    file_hash: p.file_hash.as_deref(),
                })
            })
            .collect();
        let mut taken: HashSet<String> = recs.iter().map(|r| r.key.clone()).collect();
        let mut oldest_first: Vec<&PluginManifest> = orphans;
        oldest_first.sort_by_key(|f| mtime_secs(std::path::Path::new(&f.plugin_url)));
        for f in oldest_first {
            let path = PathBuf::from(&f.plugin_url);
            let fname = file_name(f);
            let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
            let sha = sha_of(&path);
            let name_in_file = f.internal_name.clone().unwrap_or_else(|| f.name.clone());
            let (repo_url, key_name) = match identity::match_legacy(&sha, &stem, &listed) {
                LegacyMatch::Repo(url) => {
                    let n = listed
                        .iter()
                        .find(|l| l.repo_url == url && (l.name.eq_ignore_ascii_case(&f.name) || l.internal_name.is_some_and(|i| i.eq_ignore_ascii_case(&name_in_file))))
                        .map(|l| l.internal_name.unwrap_or(l.name).to_string())
                        .unwrap_or_else(|| name_in_file.clone());
                    (url, n)
                }
                LegacyMatch::Ambiguous | LegacyMatch::None => (identity::LOCAL_REPO.to_string(), stem.clone()),
            };
            let mut rid = identity::repo_id(&repo_url);
            let mut key = identity::plugin_key(&rid, &key_name);
            let mut repo_url = repo_url;
            if taken.contains(&key) {
                // Two files claim one plugin of one repo: the second stays separate.
                repo_url = identity::LOCAL_REPO.to_string();
                rid = identity::repo_id(&repo_url);
                key = identity::plugin_key(&rid, &stem);
                if taken.contains(&key) {
                    key = identity::plugin_key(&rid, &format!("{stem}-{}", &sha[..sha.len().min(8)]));
                }
            }
            taken.insert(key.clone());
            let rec = InstalledRecord {
                key,
                name: f.name.clone(),
                internal_name: key_name,
                version: f.version,
                repo_url,
                repo_id: rid,
                file: fname,
                enabled: true,
                installed_at: mtime_secs(&path),
                provider_keys: Default::default(),
                sha256: sha,
                info_json: None,
                info_sig: None,
            };
            if db.upsert_installed(&rec).is_ok() {
                recs.push(rec);
            }
        }
        recs.sort_by(|a, b| (a.installed_at, &a.key).cmp(&(b.installed_at, &b.key)));
    }

    recs.into_iter()
        .filter_map(|rec| {
            let m = files.iter().find(|f| file_name(f).eq_ignore_ascii_case(&rec.file))?.clone();
            Some(Inst { path: PathBuf::from(&m.plugin_url), manifest: m, rec })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::models::{RepositoryEntry, RepositoryManifest};
    use std::io::Write;

    fn cs3(dir: &std::path::Path, file: &str, name: &str, version: i32) -> String {
        let p = dir.join(file);
        let f = std::fs::File::create(&p).unwrap();
        let mut z = zip::ZipWriter::new(f);
        z.start_file("manifest.json", zip::write::SimpleFileOptions::default()).unwrap();
        z.write_all(format!(r#"{{"name":"{name}","version":{version}}}"#).as_bytes()).unwrap();
        z.finish().unwrap();
        let b = std::fs::read(&p).unwrap();
        Sha256::digest(&b).iter().map(|x| format!("{x:02x}")).collect()
    }

    fn plugin(name: &str, repo: &str, hash: Option<String>) -> PluginManifest {
        PluginManifest {
            id: String::new(),
            name: name.into(),
            internal_name: Some(name.into()),
            plugin_url: "https://x.example/p.cs3".into(),
            version: 1,
            api_version: 1,
            tv_types: vec![],
            icon_url: None,
            authors: vec![],
            description: None,
            repository_url: Some(repo.into()),
            language: None,
            file_size: None,
            file_hash: hash.map(|h| format!("sha256-{h}")),
            status: None,
        }
    }

    fn save(db: &Database, url: &str, plugins: Vec<PluginManifest>) {
        let m = RepositoryManifest { name: url.into(), url: url.into(), manifest_version: None, icon_url: None, plugins };
        let e = RepositoryEntry { name: url.into(), url: url.into(), icon_url: None, manifest_version: None, plugin_count: m.plugins.len(), added_at: 1, is_default: None };
        db.save_repository(&e, &serde_json::to_string(&m).unwrap()).unwrap();
    }

    #[test]
    fn legacy_files_are_adopted_without_loss_or_guessing() {
        let tmp = std::env::temp_dir().join(format!("ks-reg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let pm = PluginManager::new(tmp.clone());
        let db = Database::in_memory().unwrap();
        let dir = pm.plugins_dir().clone();
        let h = cs3(&dir, "DiziYou.cs3", "DiziYou", 3);
        cs3(&dir, "Both.cs3", "Both", 1);
        cs3(&dir, "OnlyB.cs3", "OnlyB", 2);
        save(&db, "https://a.example/repo.json", vec![plugin("DiziYou", "https://a.example/repo.json", Some(h)), plugin("Both", "https://a.example/repo.json", None)]);
        save(&db, "https://b.example/repo.json", vec![plugin("DiziYou", "https://b.example/repo.json", Some("0".repeat(64))), plugin("Both", "https://b.example/repo.json", None), plugin("OnlyB", "https://b.example/repo.json", None)]);

        let a = sync(&pm, &db);
        assert_eq!(a.len(), 3, "every file is kept");
        let by = |n: &str| a.iter().find(|i| i.rec.file == n).unwrap();
        // The hash says DiziYou.cs3 is repo A's build, even though B lists the same name.
        assert_eq!(by("DiziYou.cs3").rec.repo_url, "https://a.example/repo.json");
        // Two repos list "Both" and nothing tells them apart: not guessed.
        assert_eq!(by("Both.cs3").rec.repo_id, identity::LOCAL_REPO);
        assert_eq!(by("OnlyB.cs3").rec.repo_url, "https://b.example/repo.json");
        let keys: HashSet<_> = a.iter().map(|i| i.rec.key.clone()).collect();
        assert_eq!(keys.len(), 3);
        for i in &a {
            assert!(i.path.exists());
        }
        assert!(tmp.join("catalog.db.pre-repo-scope.bak").exists(), "snapshot taken before adoption");

        // Idempotent: a second pass changes nothing.
        let b = sync(&pm, &db);
        let k2: HashSet<_> = b.iter().map(|i| i.rec.key.clone()).collect();
        assert_eq!(keys, k2);

        // A file deleted outside the app drops its row, not anyone else's.
        std::fs::remove_file(dir.join("OnlyB.cs3")).unwrap();
        assert_eq!(sync(&pm, &db).len(), 2);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
