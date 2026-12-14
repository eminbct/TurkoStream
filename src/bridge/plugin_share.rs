//! Pure export/import serialization and validation for `.turkostream` plugin share files.
//!
//! Only repository metadata (name + sanitized HTTPS URL) and installed plugin
//! identifiers (sanitized repo URL, internal name, display name, enabled flag)
//! are ever written — never cookies, API keys, plugin settings/secrets, DPAPI
//! blobs, watch history, or signed media URLs.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::catalog::database::InstalledRecord;
use crate::catalog::models::RepositoryEntry;

pub const FORMAT: &str = "turkostream-plugins";
pub const VERSION: u32 = 1;
pub const MAX_IMPORT_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_REPOS: usize = 50;
pub const MAX_PLUGINS: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportFile {
    pub format: String,
    pub version: u32,
    pub exported_at: String,
    pub repos: Vec<ExportRepo>,
    pub plugins: Vec<ExportPlugin>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportRepo {
    pub name: String,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportPlugin {
    pub repo_url: String,
    pub internal_name: String,
    pub name: String,
    pub enabled: bool,
}

/// Normalize and validate a repository URL for sharing.
///
/// Only `https://` URLs with a non-empty host are accepted. Any userinfo,
/// query string, or fragment is stripped so tokens/credentials never leak.
pub fn sanitize_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    // Literal `https://<host>` only: the URL parser would read `https:///x` or
    // `https:\\x` as a host, which is not what the file says.
    let rest = trimmed.get(..8).filter(|s| s.eq_ignore_ascii_case("https://")).map(|_| &trimmed[8..])?;
    if rest.starts_with(['/', '\\']) {
        return None;
    }
    let mut url = reqwest::Url::parse(trimmed).ok()?;
    if url.scheme() != "https" {
        return None;
    }
    let host = url.host_str()?;
    if host.trim().is_empty() {
        return None;
    }
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    Some(url.to_string())
}

/// Build a v1 `.turkostream` export payload from stored repositories and installed plugins.
pub fn build_export(repos: &[RepositoryEntry], plugins: &[InstalledRecord]) -> ExportFile {
    let mut seen_repos = HashSet::new();
    let mut out_repos = Vec::new();
    for r in repos {
        if let Some(clean_url) = sanitize_url(&r.url) {
            if seen_repos.insert(clean_url.clone()) {
                out_repos.push(ExportRepo {
                    name: r.name.clone(),
                    url: clean_url,
                });
            }
        }
    }

    let mut out_plugins = Vec::new();
    for p in plugins {
        let Some(clean_repo_url) = sanitize_url(&p.repo_url) else {
            continue;
        };
        let internal_name = if p.internal_name.trim().is_empty() {
            p.name.clone()
        } else {
            p.internal_name.clone()
        };
        if internal_name.trim().is_empty() {
            continue;
        }
        out_plugins.push(ExportPlugin {
            repo_url: clean_repo_url,
            internal_name,
            name: p.name.clone(),
            enabled: p.enabled,
        });
    }

    ExportFile {
        format: FORMAT.to_string(),
        version: VERSION,
        exported_at: chrono::Utc::now().to_rfc3339(),
        repos: out_repos,
        plugins: out_plugins,
    }
}

/// Parse and validate `.turkostream` JSON bytes, returning the sanitized file and
/// the number of invalid/skipped repo or plugin entries.
pub fn parse_import_with_skipped(bytes: &[u8]) -> Result<(ExportFile, usize), String> {
    if bytes.len() > MAX_IMPORT_BYTES {
        return Err("Dosya 2 MB sınırını aşıyor.".into());
    }
    let raw: ExportFile =
        serde_json::from_slice(bytes).map_err(|e| format!("Geçersiz JSON biçimi: {e}"))?;

    if raw.format != FORMAT {
        return Err(format!("Geçersiz dosya biçimi: '{}'.", raw.format));
    }
    if raw.version != VERSION {
        return Err(format!("Desteklenmeyen dosya sürümü: {}.", raw.version));
    }
    if raw.repos.len() > MAX_REPOS {
        return Err(format!("Depo sayısı sınırı ({MAX_REPOS}) aşıldı."));
    }
    if raw.plugins.len() > MAX_PLUGINS {
        return Err(format!("Eklenti sayısı sınırı ({MAX_PLUGINS}) aşıldı."));
    }

    let mut skipped = 0usize;
    let mut seen_repos = HashSet::new();
    let mut repos = Vec::with_capacity(raw.repos.len());
    for r in raw.repos {
        match sanitize_url(&r.url) {
            Some(clean_url) => {
                if seen_repos.insert(clean_url.clone()) {
                    repos.push(ExportRepo {
                        name: r.name,
                        url: clean_url,
                    });
                }
            }
            None => skipped += 1,
        }
    }

    let mut plugins = Vec::with_capacity(raw.plugins.len());
    for p in raw.plugins {
        let Some(clean_repo_url) = sanitize_url(&p.repo_url) else {
            skipped += 1;
            continue;
        };
        let internal_name = if p.internal_name.trim().is_empty() {
            p.name.trim().to_string()
        } else {
            p.internal_name.trim().to_string()
        };
        if internal_name.is_empty() {
            skipped += 1;
            continue;
        }
        let name = if p.name.trim().is_empty() {
            internal_name.clone()
        } else {
            p.name
        };
        plugins.push(ExportPlugin {
            repo_url: clean_repo_url,
            internal_name,
            name,
            enabled: p.enabled,
        });
    }

    Ok((
        ExportFile {
            format: raw.format,
            version: raw.version,
            exported_at: raw.exported_at,
            repos,
            plugins,
        },
        skipped,
    ))
}

/// Parse and validate `.turkostream` JSON bytes.
#[cfg_attr(not(test), allow(dead_code))]
pub fn parse_import(bytes: &[u8]) -> Result<ExportFile, String> {
    parse_import_with_skipped(bytes).map(|(file, _)| file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_repo(name: &str, url: &str) -> RepositoryEntry {
        RepositoryEntry {
            name: name.into(),
            url: url.into(),
            icon_url: Some("https://cdn.example.com/icon.png".into()),
            manifest_version: Some(1),
            plugin_count: 2,
            added_at: 1700000000,
            is_default: Some(false),
        }
    }

    fn sample_plugin(repo_url: &str, internal: &str, name: &str, enabled: bool) -> InstalledRecord {
        InstalledRecord {
            key: format!("r:{internal}"),
            name: name.into(),
            internal_name: internal.into(),
            version: 3,
            repo_url: repo_url.into(),
            repo_id: "r".into(),
            file: format!("{internal}.cs3"),
            enabled,
            installed_at: 1700000001,
            provider_keys: Default::default(),
            sha256: "deadbeef".into(),
            info_json: None,
            info_sig: None,
        }
    }

    #[test]
    fn round_trip_export_json_parse_import() {
        let repos = vec![
            sample_repo("Ana Depo", "https://example.com/repo.json"),
            sample_repo("İkinci", "https://sub.example.org/cs3/index.json"),
        ];
        let plugins = vec![
            sample_plugin("https://example.com/repo.json", "AlphaPlugin", "Alpha", true),
            sample_plugin("https://sub.example.org/cs3/index.json", "BetaPlugin", "Beta", false),
        ];

        let exported = build_export(&repos, &plugins);
        let bytes = serde_json::to_vec(&exported).expect("serialize export");
        let parsed = parse_import(&bytes).expect("parse export");
        assert_eq!(exported, parsed);
        assert_eq!(parsed.format, FORMAT);
        assert_eq!(parsed.version, VERSION);
        assert_eq!(parsed.repos.len(), 2);
        assert_eq!(parsed.plugins.len(), 2);
    }

    #[test]
    fn sanitize_url_rules() {
        assert_eq!(sanitize_url("http://example.com/repo.json"), None);
        assert_eq!(sanitize_url("javascript:alert(1)"), None);
        assert_eq!(sanitize_url("file:///C:/secret.json"), None);
        assert_eq!(sanitize_url("https:///only-path"), None);
        assert_eq!(sanitize_url("https://"), None);
        assert_eq!(sanitize_url(""), None);
        assert_eq!(
            sanitize_url("https://u:p@x.com/a?token=1#f"),
            Some("https://x.com/a".to_string())
        );
    }

    #[test]
    fn export_json_strips_query_fragment_and_userinfo() {
        let repos = vec![sample_repo(
            "Gizli Depo",
            "https://user:secretpass@example.com/repo.json?api_key=12345#frag",
        )];
        let plugins = vec![sample_plugin(
            "https://user:secretpass@example.com/repo.json?token=xyz#hash",
            "DemoInternal",
            "Demo",
            true,
        )];

        let exported = build_export(&repos, &plugins);
        let json = serde_json::to_string(&exported).expect("serialize");
        assert!(!json.contains("user:secretpass"), "userinfo leaked: {json}");
        assert!(!json.contains("api_key"), "query leaked: {json}");
        assert!(!json.contains("token=xyz"), "query leaked: {json}");
        assert!(!json.contains('#'), "fragment leaked: {json}");
        assert!(!json.contains('?'), "query mark leaked: {json}");
        assert!(json.contains("https://example.com/repo.json"));
    }

    #[test]
    fn parse_import_rejects_invalid_and_oversized() {
        // Wrong format
        let bad_fmt = br#"{"format":"other","version":1,"exported_at":"2026-01-01T00:00:00Z","repos":[],"plugins":[]}"#;
        assert!(parse_import(bad_fmt).is_err());

        // Wrong version
        let bad_ver = br#"{"format":"turkostream-plugins","version":2,"exported_at":"2026-01-01T00:00:00Z","repos":[],"plugins":[]}"#;
        assert!(parse_import(bad_ver).is_err());

        // 51 repos
        let too_many_repos = ExportFile {
            format: FORMAT.into(),
            version: VERSION,
            exported_at: "2026-01-01T00:00:00Z".into(),
            repos: (0..51)
                .map(|i| ExportRepo {
                    name: format!("R{i}"),
                    url: format!("https://example.com/r{i}.json"),
                })
                .collect(),
            plugins: vec![],
        };
        let bytes = serde_json::to_vec(&too_many_repos).unwrap();
        assert!(parse_import(&bytes).is_err());

        // 501 plugins
        let too_many_plugins = ExportFile {
            format: FORMAT.into(),
            version: VERSION,
            exported_at: "2026-01-01T00:00:00Z".into(),
            repos: vec![],
            plugins: (0..501)
                .map(|i| ExportPlugin {
                    repo_url: "https://example.com/r.json".into(),
                    internal_name: format!("P{i}"),
                    name: format!("Plugin {i}"),
                    enabled: true,
                })
                .collect(),
        };
        let bytes = serde_json::to_vec(&too_many_plugins).unwrap();
        assert!(parse_import(&bytes).is_err());

        // > 2 MB input
        let oversized = vec![b' '; MAX_IMPORT_BYTES + 1];
        assert!(parse_import(&oversized).is_err());

        // Forward compatibility: unknown fields are accepted, invalid repo URLs are skipped & counted.
        let forward_compat = br#"{
            "format": "turkostream-plugins",
            "version": 1,
            "exported_at": "2026-01-01T00:00:00Z",
            "future_field": true,
            "repos": [
                {"name": "Bad", "url": "http://insecure.example.com/repo.json"},
                {"name": "Good", "url": "https://u:p@good.example.com/repo.json?q=1#h", "extra": 42}
            ],
            "plugins": [
                {"repo_url": "file:///bad", "internal_name": "X", "name": "X", "enabled": true}
            ]
        }"#;
        let (parsed, skipped) = parse_import_with_skipped(forward_compat).expect("forward compat");
        assert_eq!(skipped, 2);
        assert_eq!(parsed.repos.len(), 1);
        assert_eq!(parsed.repos[0].url, "https://good.example.com/repo.json");
        assert!(parsed.plugins.is_empty());
    }
}
