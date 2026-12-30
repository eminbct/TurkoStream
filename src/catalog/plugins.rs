// TurkoStream: taken from Cloudstream-Desktop-App (Rust Edition) src-tauri/src/plugins.rs @4ebc128.
// Use permitted per docs/PERMISSIONS.md; modifications are listed in THIRD_PARTY.md.
use super::models::{PluginManifest, RepositoryManifest};
use anyhow::{anyhow, Result};
use reqwest::Client;
use serde_json::Value;
use std::fs::{self, File};
use std::future::Future;
use std::io::Read;
use std::path::PathBuf;
use zip::ZipArchive;

#[derive(Debug)]
pub struct HashMismatch {
    pub name: String,
    pub expected: String,
    pub got: String,
}

impl std::fmt::Display for HashMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "sha256 mismatch for {} (expected {}, got {})", self.name, self.expected, self.got)
    }
}

impl std::error::Error for HashMismatch {}

fn normalize_file_hash(hash: Option<&str>) -> Option<String> {
    hash.map(|h| h.trim().trim_start_matches("sha256-").to_ascii_lowercase())
}

pub fn verify_file_hash(manifest: &PluginManifest, bytes: &[u8]) -> Result<String> {
    use sha2::{Digest, Sha256};
    let got: String = Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect();
    if let Some(want) = normalize_file_hash(manifest.file_hash.as_deref()) {
        if got != want {
            return Err(anyhow::Error::new(HashMismatch {
                name: manifest.name.clone(),
                expected: want,
                got,
            }));
        }
    }
    Ok(got)
}

pub fn is_hash_mismatch(e: &anyhow::Error) -> bool {
    e.downcast_ref::<HashMismatch>().is_some()
}

pub fn stale_manifest_error(name: &str) -> anyhow::Error {
    anyhow!("{name} kurulamadı: depo sahibi eklentiyi güncellemiş ancak doğrulama özetini (plugins.json) yenilememiş.")
}

pub async fn install_with_manifest_refresh<T, I, IFut, R, RFut>(
    stale: PluginManifest,
    mut install: I,
    refresh: R,
) -> Result<(PluginManifest, T)>
where
    I: FnMut(PluginManifest) -> IFut,
    IFut: Future<Output = Result<T>>,
    R: FnOnce() -> RFut,
    RFut: Future<Output = Result<Option<PluginManifest>>>,
{
    let first_err = match install(stale.clone()).await {
        Ok(v) => return Ok((stale, v)),
        Err(e) if is_hash_mismatch(&e) => e,
        Err(e) => return Err(e),
    };
    let fresh = match refresh().await {
        Ok(Some(m)) => m,
        Ok(None) | Err(_) => return Err(first_err),
    };
    if let (Some(old_h), Some(new_h)) = (
        normalize_file_hash(stale.file_hash.as_deref()),
        normalize_file_hash(fresh.file_hash.as_deref()),
    ) {
        if old_h == new_h {
            return Err(stale_manifest_error(&stale.name));
        }
    }
    match install(fresh.clone()).await {
        Ok(v) => Ok((fresh, v)),
        Err(e) if is_hash_mismatch(&e) => Err(stale_manifest_error(&stale.name)),
        Err(e) => Err(e),
    }
}

#[derive(Clone)]
pub struct PluginManager {
    client: Client,
    plugins_dir: PathBuf,
    /// Parsed manifests of the plugin files, valid while the (name, size,
    /// mtime) stamp of the files is unchanged (install/remove/update change it).
    scan_cache: std::sync::Arc<std::sync::Mutex<Option<(Vec<FileStamp>, Vec<PluginManifest>)>>>,
}

type FileStamp = (PathBuf, u64, Option<std::time::SystemTime>);

/// A Stremio addon's manifest, which no CloudStream repository looks like.
fn is_stremio_manifest(v: &Value) -> bool {
    let list = |k: &str| v.get(k).is_some_and(Value::is_array);
    list("resources") && list("types") && !list("pluginLists") && !list("plugins")
}

impl PluginManager {
    /// TurkoStream: plugins live under the app data dir (not `~/.cloudstream_desktop`);
    /// TLS verification is on (upstream disabled it).
    pub fn new(app_data_dir: PathBuf) -> Self {
        let plugins_dir = app_data_dir.join("plugins");
        let _ = fs::create_dir_all(&plugins_dir);
        Self {
            client: crate::util::http::client().clone(),
            plugins_dir,
            scan_cache: Default::default(),
        }
    }

    fn file_stamps(&self) -> Vec<FileStamp> {
        let mut v: Vec<FileStamp> = fs::read_dir(&self.plugins_dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| matches!(p.extension().and_then(|s| s.to_str()), Some("cs3" | "jar")))
            .map(|p| {
                let m = p.metadata().ok();
                (p, m.as_ref().map_or(0, |m| m.len()), m.and_then(|m| m.modified().ok()))
            })
            .collect();
        v.sort();
        v
    }

    /// Installed plugin manifests; the ZIP scan runs only when a plugin file
    /// was added, removed or changed since the last call.
    pub fn list_installed_plugins(&self) -> Result<Vec<PluginManifest>> {
        self.list_cached(|| self.scan_installed_plugins())
    }

    fn list_cached(&self, scan: impl FnOnce() -> Result<Vec<PluginManifest>>) -> Result<Vec<PluginManifest>> {
        let stamp = self.file_stamps();
        if let Some((s, l)) = self.scan_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref() {
            if *s == stamp {
                return Ok(l.clone());
            }
        }
        let list = scan()?;
        *self.scan_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((stamp, list.clone()));
        Ok(list)
    }

    pub fn plugins_dir(&self) -> &PathBuf {
        &self.plugins_dir
    }

    pub fn normalize_repo_url(url: &str) -> String {
        let mut clean = url.trim().to_string();
        if clean.starts_with('!') {
            clean = format!("https://py.md/{}", &clean[1..]);
        } else if clean.starts_with("cloudstreamrepo://") {
            clean = clean.replace("cloudstreamrepo://", "https://");
        } else if clean.starts_with("https://cs.repo/?") || clean.starts_with("https://cs.repo?") {
            clean = clean.replace("https://cs.repo/?", "https://").replace("https://cs.repo?", "https://");
        } else if clean.starts_with("cs.repo/?") || clean.starts_with("cs.repo?") {
            clean = clean.replace("cs.repo/?", "https://").replace("cs.repo?", "https://");
        }

        // Convert github blob to raw
        if clean.contains("github.com") && clean.contains("/blob/") {
            clean = clean.replace("github.com", "raw.githubusercontent.com").replace("/blob/", "/");
        }

        if !clean.starts_with("http://") && !clean.starts_with("https://") {
            clean = format!("https://{}", clean);
        }

        clean
    }

    pub fn get_repo_candidates(clean_url: &str) -> Vec<String> {
        let mut candidates = Vec::new();
        candidates.push(clean_url.to_string());

        let manifest_names = ["repo.json", "CNC.json", "plugins.json", "CS.json", "Netflix.json"];
        for name in &manifest_names {
            for target in &manifest_names {
                if name != target && clean_url.ends_with(name) {
                    candidates.push(format!("{}{}", &clean_url[..clean_url.len() - name.len()], target));
                }
            }
        }

        let mut branch_variations = Vec::new();
        for c in &candidates {
            if c.contains("/master/") {
                branch_variations.push(c.replace("/master/", "/builds/"));
                branch_variations.push(c.replace("/master/", "/refs/heads/builds/"));
                branch_variations.push(c.replace("/master/", "/main/"));
            }
            if c.contains("/refs/heads/builds/") {
                branch_variations.push(c.replace("/refs/heads/builds/", "/builds/"));
                branch_variations.push(c.replace("/refs/heads/builds/", "/master/"));
            }
            if c.contains("/builds/") {
                branch_variations.push(c.replace("/builds/", "/refs/heads/builds/"));
                branch_variations.push(c.replace("/builds/", "/master/"));
            }
            if c.contains("/main/") {
                branch_variations.push(c.replace("/main/", "/builds/"));
                branch_variations.push(c.replace("/main/", "/master/"));
            }
        }
        candidates.extend(branch_variations);

        if !clean_url.ends_with(".json") && !clean_url.ends_with("/repo") {
            let base = clean_url.trim_end_matches('/');
            for target in &manifest_names {
                candidates.push(format!("{}/{}", base, target));
            }
        }

        let mut seen = std::collections::HashSet::new();
        candidates.retain(|c| seen.insert(c.clone()));

        candidates
    }

    pub async fn fetch_repository(&self, repo_url: &str) -> Result<RepositoryManifest> {
        let clean_url = Self::normalize_repo_url(repo_url);
        let candidates = Self::get_repo_candidates(&clean_url);

        let mut successful_val: Option<(Value, String)> = None;
        let mut last_error = String::new();

        for cand in &candidates {
            match self.client.get(cand).send().await {
                Ok(res) => {
                    let status = res.status();
                    if !status.is_success() {
                        last_error = format!("HTTP {} ({})", status.as_u16(), status.canonical_reason().unwrap_or("Error"));
                        continue;
                    }
                    if let Ok(text) = res.text().await {
                        let trimmed = text.trim();
                        // Ignore HTML responses (e.g. GitHub error pages or repo homepages)
                        if trimmed.starts_with('<') {
                            last_error = "Server returned an HTML page instead of repository JSON".to_string();
                            continue;
                        }
                        match serde_json::from_str::<Value>(trimmed) {
                            Ok(val) => {
                                successful_val = Some((val, cand.clone()));
                                break;
                            }
                            Err(e) => {
                                last_error = format!("JSON parse error: {}", e);
                            }
                        }
                    }
                }
                Err(e) => {
                    last_error = format!("Network error: {}", e.without_url());
                }
            }
        }

        let (val, working_url) = successful_val.ok_or_else(|| {
            // The host is enough: the path may carry a key.
            let host = reqwest::Url::parse(&clean_url).ok().and_then(|u| u.host_str().map(str::to_owned)).unwrap_or_default();
            anyhow!("Could not access repository at {}: {}", host, last_error)
        })?;
        // Its address may hold a debrid key and a repository's is kept as it is.
        if is_stremio_manifest(&val) {
            return Err(anyhow!("Bu bir Stremio eklentisi. Eklentiler > Stremio bölümünden ekleyin."));
        }

        let mut raw_plugin_values = Vec::new();

        // CloudStream repo schema:
        // Case 1: Direct JSON array of plugin objects
        if let Some(arr) = val.as_array() {
            raw_plugin_values.extend(arr.clone());
        }
        // Case 2: Object with pluginLists (array of URLs pointing to plugins.json or inline objects)
        else if let Some(plugin_lists) = val.get("pluginLists").and_then(|v| v.as_array()) {
            for item in plugin_lists {
                if let Some(list_url) = item.as_str() {
                    let normalized_list_url = Self::normalize_repo_url(list_url);
                    if let Ok(resp) = self.client.get(&normalized_list_url).send().await {
                        if resp.status().is_success() {
                            if let Ok(sub_text) = resp.text().await {
                                if let Ok(sub_val) = serde_json::from_str::<Value>(&sub_text) {
                                    if let Some(sub_arr) = sub_val.as_array() {
                                        raw_plugin_values.extend(sub_arr.clone());
                                    }
                                }
                            }
                        }
                    }
                } else if item.is_object() {
                    raw_plugin_values.push(item.clone());
                }
            }
        }
        // Case 3: Object with "plugins" array
        else if let Some(arr) = val.get("plugins").and_then(|v| v.as_array()) {
            raw_plugin_values.extend(arr.clone());
        }

        let repo_name = val
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or_else(|| {
                working_url
                    .split('/')
                    .filter(|s| !s.is_empty())
                    .last()
                    .unwrap_or("CloudStream Repo")
            })
            .to_string();

        let mut plugins = Vec::new();
        let rid = super::identity::repo_id(&working_url);

        for p in raw_plugin_values {
            let name = p
                .get("name")
                .or_else(|| p.get("internalName"))
                .and_then(|v| v.as_str())
                .unwrap_or("Unknown")
                .to_string();

            let internal_name = p.get("internalName").and_then(|v| v.as_str()).map(|s| s.to_string());

            let plugin_url = p
                .get("url")
                .or_else(|| p.get("pluginUrl"))
                .or_else(|| p.get("jarUrl"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            if plugin_url.is_empty() {
                continue;
            }

            let version = p.get("version").and_then(|v| v.as_i64()).unwrap_or(1) as i32;
            let api_version = p.get("apiVersion").and_then(|v| v.as_i64()).unwrap_or(1) as i32;

            let tv_types = p
                .get("tvTypes")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();

            let icon_url = p.get("iconUrl").and_then(|v| v.as_str()).map(|s| s.to_string());
            let description = p.get("description").and_then(|v| v.as_str()).map(|s| s.to_string());
            let language = p.get("language").and_then(|v| v.as_str()).map(|s| s.to_string());
            let file_size = p.get("fileSize").and_then(|v| v.as_i64());
            let file_hash = p.get("fileHash").and_then(|v| v.as_str()).map(|s| s.to_string());

            let authors = p
                .get("authors")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();

            // TurkoStream: repo-scoped id (the same name can live in several repos).
            let id = super::identity::plugin_key(&rid, internal_name.as_deref().unwrap_or(&name));

            plugins.push(PluginManifest {
                id,
                name,
                internal_name,
                plugin_url,
                version,
                api_version,
                tv_types,
                icon_url,
                authors,
                description,
                repository_url: Some(working_url.clone()),
                language,
                file_size,
                file_hash,
                status: Some("available".to_string()),
            });
        }

        // CloudStream repo manifests may carry the repository's own icon.
        let icon_url = val.get("iconUrl").or_else(|| val.get("icon")).and_then(|v| v.as_str()).map(str::to_string);
        Ok(RepositoryManifest {
            name: repo_name,
            url: working_url,
            manifest_version: val.get("manifestVersion").and_then(|v| v.as_i64()).map(|v| v as i32),
            icon_url,
            plugins,
        })
    }

    /// TurkoStream: the file name is repo-scoped (`identity::install_file_name`) so
    /// two repos' plugins of one name never share a file; `target` overrides it for an
    /// update of an already-installed file. The download is size-capped and `fileHash`
    /// (`sha256-<hex>`) is verified before the file is moved into place: a mismatch
    /// leaves what is installed untouched. Returns the path and the file's SHA-256.
    pub async fn install_plugin(&self, manifest: &PluginManifest, target: Option<&str>) -> Result<(PathBuf, String)> {
        let download_url = &manifest.plugin_url;
        let ext = if download_url.ends_with(".jar") { "jar" } else { "cs3" };
        let target_path = match target {
            Some(t) => {
                // Only a plain file name inside the plugins directory.
                if t.contains(['/', '\\'])|| t.starts_with('.') {
                    return Err(anyhow!("invalid plugin file name"));
                }
                self.plugins_dir.join(t)
            }
            None => {
                let name = manifest.internal_name.as_deref().unwrap_or(&manifest.name);
                if super::identity::file_stem(name).trim_matches('_').is_empty() {
                    return Err(anyhow!("invalid plugin name"));
                }
                let rid = super::identity::repo_id(manifest.repository_url.as_deref().unwrap_or(super::identity::LOCAL_REPO));
                self.plugins_dir.join(super::identity::install_file_name(&rid, name, ext))
            }
        };

        const MAX: usize = 64 * 1024 * 1024;
        let mut resp = self.client.get(download_url).send().await?.error_for_status()?;
        if resp.content_length().is_some_and(|n| n > MAX as u64) {
            return Err(anyhow!("plugin too large"));
        }
        // The cap holds while reading: a body without Content-Length is never
        // buffered past it.
        let mut bytes = Vec::with_capacity(resp.content_length().map_or(0, |n| n as usize));
        while let Some(chunk) = resp.chunk().await? {
            if bytes.len() + chunk.len() > MAX {
                return Err(anyhow!("plugin too large"));
            }
            bytes.extend_from_slice(&chunk);
        }
        let got = verify_file_hash(manifest, &bytes)?;
        if ext == "cs3" && ZipArchive::new(std::io::Cursor::new(&bytes[..])).is_err() {
            return Err(anyhow!("{} is not a valid cs3 archive", manifest.name));
        }
        let tmp = target_path.with_extension("part");
        fs::write(&tmp, &bytes)?;
        fs::rename(&tmp, &target_path)?;
        Ok((target_path, got))
    }

    /// Delete one installed plugin file by its bare file name (as recorded at install).
    /// Only a plain name inside the plugins directory is accepted: no separators, no
    /// `..`, no drive or stream syntax, so nothing outside the directory can be named.
    /// (Canonical-path comparison is not used: packaged/virtualised app data can make
    /// a file and its directory resolve to different roots.)
    pub fn delete_file(&self, file_name: &str) -> Result<()> {
        let n = file_name.trim();
        if n.is_empty() || n.starts_with('.') || n.contains(['/', '\\', ':']) || n.contains("..") {
            return Err(anyhow!("refusing to delete {n:?}: not a plain plugin file name"));
        }
        let target = self.plugins_dir.join(n);
        if !target.is_file() {
            return Ok(());
        }
        fs::remove_file(target)?;
        Ok(())
    }

    pub fn install_plugin_from_local_file(&self, source_path_str: &str) -> Result<PathBuf> {
        let src = PathBuf::from(source_path_str);
        if !src.exists() {
            return Err(anyhow!("File does not exist: {}", source_path_str));
        }

        let file_name = src
            .file_name()
            .ok_or_else(|| anyhow!("Invalid file path"))?;
        let target = self.plugins_dir.join(file_name);

        fs::copy(&src, &target)?;
        Ok(target)
    }

    fn scan_installed_plugins(&self) -> Result<Vec<PluginManifest>> {
        let mut list = Vec::new();
        if !self.plugins_dir.exists() {
            return Ok(list);
        }

        for entry in fs::read_dir(&self.plugins_dir)? {
            let entry = entry?;
            let path = entry.path();
            let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
            if ext == "cs3" || ext == "jar" {
                let file_stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("Extension");
                let mut found_manifest = false;

                // Try reading plugin.json / manifest.json via O(1) central-directory lookup
                // before falling back to scanning nested entries.
                if let Ok(file) = File::open(&path) {
                    if let Ok(mut archive) = ZipArchive::new(file) {
                        let mut content = String::new();
                        let mut got = false;
                        for direct in ["plugin.json", "manifest.json"] {
                            if let Ok(mut f) = archive.by_name(direct) {
                                if f.read_to_string(&mut content).is_ok() {
                                    got = true;
                                    break;
                                }
                                content.clear();
                            }
                        }
                        if !got {
                            for i in 0..archive.len() {
                                if let Ok(mut f) = archive.by_index(i) {
                                    if f.name().ends_with("/plugin.json") || f.name().ends_with("/manifest.json") {
                                        if f.read_to_string(&mut content).is_ok() {
                                            got = true;
                                            break;
                                        }
                                        content.clear();
                                    }
                                }
                            }
                        }
                        if got {
                            if let Ok(val) = serde_json::from_str::<Value>(&content) {
                                let name = val
                                    .get("name")
                                    .or_else(|| val.get("internalName"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or(file_stem)
                                    .to_string();
                                let version = val.get("version").and_then(|v| v.as_i64()).unwrap_or(1) as i32;
                                let id = format!("{}_{}", name.to_lowercase().replace(' ', "_"), version);
                                let icon_url = val
                                    .get("iconUrl")
                                    .or_else(|| val.get("icon_url"))
                                    .or_else(|| val.get("icon"))
                                    .and_then(|v| v.as_str())
                                    .map(|s| s.to_string());

                                let tv_types = val
                                    .get("tvTypes")
                                    .and_then(|v| v.as_array())
                                    .map(|arr| {
                                        arr.iter()
                                            .filter_map(|x| x.as_str().map(|s| s.to_string()))
                                            .collect()
                                    })
                                    .unwrap_or_default();

                                list.push(PluginManifest {
                                    id,
                                    name: name.clone(),
                                    internal_name: Some(name),
                                    plugin_url: path.to_string_lossy().to_string(),
                                    version,
                                    api_version: val.get("apiVersion").and_then(|v| v.as_i64()).unwrap_or(1) as i32,
                                    tv_types,
                                    icon_url,
                                    authors: Vec::new(),
                                    description: val.get("description").and_then(|v| v.as_str()).map(|s| s.to_string()),
                                    repository_url: None,
                                    language: val.get("language").and_then(|v| v.as_str()).map(|s| s.to_string()),
                                    file_size: path.metadata().ok().map(|m| m.len() as i64),
                                    file_hash: None,
                                    status: Some("installed".to_string()),
                                });
                                found_manifest = true;
                            }
                        }
                    }
                }

                // If not a readable zip or no plugin.json, list by filename
                if !found_manifest {
                    list.push(PluginManifest {
                        id: file_stem.to_string(),
                        name: file_stem.replace('_', " "),
                        internal_name: Some(file_stem.to_string()),
                        plugin_url: path.to_string_lossy().to_string(),
                        version: 1,
                        api_version: 1,
                        tv_types: vec!["Movie".to_string(), "TvSeries".to_string()],
                        icon_url: None,
                        authors: vec!["Community".to_string()],
                        description: Some("Custom installed CloudStream extension.".to_string()),
                        repository_url: None,
                        language: None,
                        file_size: path.metadata().ok().map(|m| m.len() as i64),
                        file_hash: None,
                        status: Some("installed".to_string()),
                    });
                }
            }
        }
        Ok(list)
    }

    pub fn delete_all_plugins(&self) -> Result<usize> {
        let mut count = 0;
        if self.plugins_dir.exists() {
            for entry in fs::read_dir(&self.plugins_dir)? {
                let entry = entry?;
                let path = entry.path();
                let ext = path
                    .extension()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_lowercase();
                if ext == "cs3" || ext == "jar" {
                    fs::remove_file(&path)?;
                    count += 1;
                }
            }
        }
        Ok(count)
    }
}

#[cfg(test)]
mod delete_tests {
    use super::*;

    #[test]
    fn installed_scan_runs_only_when_plugin_files_change() {
        let tmp = std::env::temp_dir().join(format!("ks-scan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let pm = PluginManager::new(tmp.clone());
        let a = pm.plugins_dir().join("A.cs3");
        fs::write(&a, b"x").unwrap();
        let n = std::cell::Cell::new(0);
        let scan = || {
            n.set(n.get() + 1);
            Ok(Vec::new())
        };
        pm.list_cached(scan).unwrap();
        pm.list_cached(scan).unwrap();
        assert_eq!(n.get(), 1, "unchanged files: one scan");
        fs::write(pm.plugins_dir().join("B.cs3"), b"y").unwrap();
        pm.list_cached(scan).unwrap();
        assert_eq!(n.get(), 2, "added file: rescan");
        fs::write(&a, b"xyz").unwrap();
        pm.list_cached(scan).unwrap();
        assert_eq!(n.get(), 3, "changed file: rescan");
        fs::remove_file(&a).unwrap();
        pm.list_cached(scan).unwrap();
        assert_eq!(n.get(), 4, "removed file: rescan");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn delete_file_removes_only_plain_names_inside_the_plugins_dir() {
        let tmp = std::env::temp_dir().join(format!("ks-del-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let pm = PluginManager::new(tmp.clone());
        let inside = pm.plugins_dir().join("A__12345678.cs3");
        fs::write(&inside, b"x").unwrap();
        let outside = tmp.join("keep.cs3");
        fs::write(&outside, b"x").unwrap();
        for bad in ["..\\keep.cs3", "../keep.cs3", "C:\\x.cs3", ".hidden", "a/b.cs3", ""] {
            assert!(pm.delete_file(bad).is_err(), "{bad}");
        }
        assert!(outside.exists());
        pm.delete_file("A__12345678.cs3").unwrap();
        assert!(!inside.exists());
        let _ = fs::remove_dir_all(&tmp);
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
    }

    fn sample_manifest(hash: Option<String>) -> PluginManifest {
        PluginManifest {
            id: "r1:demo".into(),
            name: "Demo".into(),
            internal_name: Some("Demo".into()),
            plugin_url: "https://example.invalid/demo.cs3".into(),
            version: 1,
            api_version: 1,
            tv_types: vec![],
            icon_url: None,
            authors: vec![],
            description: None,
            repository_url: Some("https://example.invalid/repo.json".into()),
            language: None,
            file_size: None,
            file_hash: hash,
            status: Some("available".into()),
        }
    }

    /// A Stremio address may carry a debrid key: it is not taken for an empty
    /// repository and saved, and no error repeats it.
    #[tokio::test]
    async fn a_stremio_addon_is_not_a_repository_and_its_address_stays_out_of_errors() {
        use std::io::Write;
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", server.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut s in server.incoming().flatten() {
                let mut b = [0; 2048];
                let n = s.read(&mut b).unwrap_or(0);
                let (code, body) = if String::from_utf8_lossy(&b[..n]).contains("/gone/") {
                    ("403 Forbidden", "{}")
                } else {
                    ("200 OK", r#"{"id":"a.b","name":"Addon","version":"1.0.0","resources":["stream"],"types":["movie"],"catalogs":[]}"#)
                };
                let _ = write!(s, "HTTP/1.1 {code}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            }
        });
        let dir = std::env::temp_dir().join(format!("ts-repo-{}-{}", std::process::id(), base.rsplit(':').next().unwrap()));
        let pm = PluginManager::new(dir.clone());
        let refused = |u: String| {
            let pm = &pm;
            async move { pm.fetch_repository(&u).await.unwrap_err().to_string() }
        };
        let e = refused(format!("{base}/realdebrid=SECRETKEY/manifest.json")).await;
        assert!(e.contains("Stremio") && !e.contains("SECRETKEY"), "{e}");
        let e = refused(format!("{base}/gone/SECRETKEY/manifest.json")).await;
        assert!(e.contains("403") && !e.contains("SECRETKEY"), "{e}");
        let e = refused("http://127.0.0.1:1/SECRETKEY/manifest.json".into()).await;
        assert!(!e.contains("SECRETKEY"), "{e}");
        let _ = fs::remove_dir_all(dir);

        for repo in [r#"{"name":"R","pluginLists":["x"]}"#, r#"{"name":"R","plugins":[]}"#, "[]", r#"{"name":"R"}"#] {
            assert!(!is_stremio_manifest(&serde_json::from_str(repo).unwrap()), "{repo}");
        }
    }

    #[tokio::test]
    async fn refresh_recovers_from_stale_manifest_hash_mismatch() {
        let stale = sample_manifest(Some(format!("sha256-{}", sha256_hex(b"eski"))));
        let fresh_hash = format!("sha256-{}", sha256_hex(b"yeni"));
        let mut fresh = sample_manifest(Some(fresh_hash.clone()));
        fresh.version = 2;

        let install_calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let refresh_calls = std::rc::Rc::new(std::cell::Cell::new(0usize));

        let ic = install_calls.clone();
        let rc = refresh_calls.clone();
        let (used, got_sha) = install_with_manifest_refresh(
            stale,
            move |m| {
                let ic = ic.clone();
                async move {
                    ic.set(ic.get() + 1);
                    verify_file_hash(&m, b"yeni")
                }
            },
            move || {
                let rc = rc.clone();
                async move {
                    rc.set(rc.get() + 1);
                    Ok(Some(fresh))
                }
            },
        )
        .await
        .expect("should recover after refresh");

        assert_eq!(used.file_hash.as_deref(), Some(fresh_hash.as_str()));
        assert_eq!(used.version, 2);
        assert_eq!(got_sha, sha256_hex(b"yeni"));
        assert_eq!(refresh_calls.get(), 1);
        assert_eq!(install_calls.get(), 2);
    }

    #[tokio::test]
    async fn refresh_with_still_mismatched_hash_returns_stale_manifest_error() {
        let stale = sample_manifest(Some(format!("sha256-{}", sha256_hex(b"eski"))));
        let fresh = sample_manifest(Some(format!("sha256-{}", sha256_hex(b"baska"))));

        let install_calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let refresh_calls = std::rc::Rc::new(std::cell::Cell::new(0usize));

        let ic = install_calls.clone();
        let rc = refresh_calls.clone();
        let err = install_with_manifest_refresh(
            stale,
            move |m| {
                let ic = ic.clone();
                async move {
                    ic.set(ic.get() + 1);
                    verify_file_hash(&m, b"yeni")
                }
            },
            move || {
                let rc = rc.clone();
                async move {
                    rc.set(rc.get() + 1);
                    Ok(Some(fresh))
                }
            },
        )
        .await
        .unwrap_err();

        assert!(err.to_string().contains("doğrulama özetini (plugins.json) yenilememiş"), "{err}");
        assert_eq!(refresh_calls.get(), 1);
        assert_eq!(install_calls.get(), 2);
    }

    #[tokio::test]
    async fn refresh_with_identical_hash_skips_second_download() {
        let h = format!("sha256-{}", sha256_hex(b"eski"));
        let stale = sample_manifest(Some(h.clone()));
        let fresh = sample_manifest(Some(h));

        let install_calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let refresh_calls = std::rc::Rc::new(std::cell::Cell::new(0usize));

        let ic = install_calls.clone();
        let rc = refresh_calls.clone();
        let err = install_with_manifest_refresh(
            stale,
            move |m| {
                let ic = ic.clone();
                async move {
                    ic.set(ic.get() + 1);
                    verify_file_hash(&m, b"yeni")
                }
            },
            move || {
                let rc = rc.clone();
                async move {
                    rc.set(rc.get() + 1);
                    Ok(Some(fresh))
                }
            },
        )
        .await
        .unwrap_err();

        assert!(err.to_string().contains("doğrulama özetini (plugins.json) yenilememiş"), "{err}");
        assert_eq!(install_calls.get(), 1);
        assert_eq!(refresh_calls.get(), 1);
    }

    #[tokio::test]
    async fn non_mismatch_error_does_not_trigger_refresh() {
        let stale = sample_manifest(Some(format!("sha256-{}", sha256_hex(b"eski"))));
        let refresh_calls = std::rc::Rc::new(std::cell::Cell::new(0usize));

        let rc = refresh_calls.clone();
        let err = install_with_manifest_refresh(
            stale,
            move |_m| async move { Err::<String, _>(anyhow!("HTTP 404")) },
            move || {
                let rc = rc.clone();
                async move {
                    rc.set(rc.get() + 1);
                    Ok(None)
                }
            },
        )
        .await
        .unwrap_err();

        assert_eq!(err.to_string(), "HTTP 404");
        assert_eq!(refresh_calls.get(), 0);
    }
}
