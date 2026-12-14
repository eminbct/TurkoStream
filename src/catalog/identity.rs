//! Stable identities for repositories, plugins and providers.
//!
//! The same plugin name can be listed by several repositories (forks, mirrors).
//! Nothing may be keyed by the name alone:
//!
//! * **repo id**: first 12 hex digits of SHA-256 over the normalised repo URL.
//! * **plugin key**: `<repo id>:<internalName or name, lower case>`; the database
//!   row, the install file name and the update check all use it.
//! * **install file**: `<sanitised name>__<repo id, 8 digits>.cs3`, so two repos'
//!   plugins of one name never share (or overwrite) a file.
//! * **provider key**: what the rest of the app stores as the provider id
//!   (favourites, history, home choice). The first provider to claim a name keeps
//!   the plain name, so data saved before repo-scoping stays valid; a later one
//!   with the same name becomes `<name> @<repo id, 8 digits>`. The choice is
//!   persisted, so uninstalling one never renames another.

use sha2::{Digest, Sha256};
use std::collections::HashSet;

/// Group for installed plugins whose repository is unknown (installed by hand,
/// the repo was removed, or the old install matched several repos).
pub const LOCAL_REPO: &str = "local";
pub const LOCAL_REPO_NAME: &str = "Yerel eklentiler";

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Normal form of a repo URL for identity purposes only (never fetched).
fn normalise_url(url: &str) -> String {
    let u = url.trim().to_ascii_lowercase();
    let u = u.strip_prefix("http://").map(|r| format!("https://{r}")).unwrap_or(u);
    u.trim_end_matches('/').to_string()
}

pub fn repo_id(url: &str) -> String {
    if url == LOCAL_REPO {
        return LOCAL_REPO.to_string();
    }
    hex(&Sha256::digest(normalise_url(url).as_bytes()))[..12].to_string()
}

pub fn plugin_key(repo_id: &str, name: &str) -> String {
    format!("{repo_id}:{}", name.trim().to_lowercase())
}

/// File-name-safe form of a plugin name (letters, digits, `-`, `_`).
pub fn file_stem(name: &str) -> String {
    name.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect()
}

pub fn install_file_name(repo_id: &str, name: &str, ext: &str) -> String {
    format!("{}__{}.{}", file_stem(name), &repo_id[..repo_id.len().min(8)], ext)
}

/// Provider key for `name` given the keys already taken by other providers.
pub fn provider_key(name: &str, repo_id: &str, taken: &HashSet<String>) -> String {
    if !taken.contains(name) {
        return name.to_string();
    }
    let mut k = format!("{name} @{}", &repo_id[..repo_id.len().min(8)]);
    let mut n = 2;
    while taken.contains(&k) {
        k = format!("{name} @{}{n}", &repo_id[..repo_id.len().min(8)]);
        n += 1;
    }
    k
}

/// The name to show for a provider key (drops the ` @<repo>` suffix).
pub fn provider_display(key: &str) -> &str {
    match key.rsplit_once(" @") {
        Some((name, suffix)) if !name.is_empty() && !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_alphanumeric()) => name,
        _ => key,
    }
}

/// Outcome of matching a plugin file found without a database record.
#[derive(Debug, PartialEq, Eq)]
pub enum LegacyMatch {
    /// Exactly one repository lists it (by hash, else by name).
    Repo(String),
    /// Several repositories list it and nothing tells which one it came from.
    Ambiguous,
    None,
}

/// A repository's view of one plugin, for matching.
pub struct Listed<'a> {
    pub repo_url: &'a str,
    pub name: &'a str,
    pub internal_name: Option<&'a str>,
    pub file_hash: Option<&'a str>,
}

/// Decide which repository an already-installed file belongs to. The file hash
/// is exact; names are only trusted when a single repository carries that name.
pub fn match_legacy(file_sha256: &str, file_stem_lc: &str, listed: &[Listed]) -> LegacyMatch {
    let by_hash: Vec<&Listed> = listed
        .iter()
        .filter(|l| l.file_hash.is_some_and(|h| h.trim().trim_start_matches("sha256-").eq_ignore_ascii_case(file_sha256)))
        .collect();
    let pick = |v: Vec<&Listed>| -> Option<LegacyMatch> {
        let mut repos: Vec<&str> = v.iter().map(|l| l.repo_url).collect();
        repos.sort_unstable();
        repos.dedup();
        match repos.len() {
            0 => None,
            1 => Some(LegacyMatch::Repo(repos[0].to_string())),
            _ => Some(LegacyMatch::Ambiguous),
        }
    };
    if let Some(m) = pick(by_hash) {
        return m;
    }
    let by_name: Vec<&Listed> = listed
        .iter()
        .filter(|l| {
            file_stem(l.name).eq_ignore_ascii_case(file_stem_lc)
                || l.name.replace(' ', "_").eq_ignore_ascii_case(file_stem_lc)
                || l.internal_name.is_some_and(|i| file_stem(i).eq_ignore_ascii_case(file_stem_lc))
        })
        .collect();
    pick(by_name).unwrap_or(LegacyMatch::None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_id_ignores_case_scheme_and_trailing_slash() {
        let a = repo_id("https://Example.com/Repo.json");
        assert_eq!(a, repo_id("http://example.com/repo.json/"));
        assert_ne!(a, repo_id("https://example.com/other.json"));
        assert_eq!(a.len(), 12);
    }

    #[test]
    fn same_name_in_two_repos_never_collides() {
        let (a, b) = (repo_id("https://a.example/repo.json"), repo_id("https://b.example/repo.json"));
        assert_ne!(plugin_key(&a, "DiziYou"), plugin_key(&b, "DiziYou"));
        assert_ne!(install_file_name(&a, "DiziYou", "cs3"), install_file_name(&b, "DiziYou", "cs3"));
        assert_eq!(plugin_key(&a, " DiziYou "), plugin_key(&a, "diziyou"));
    }

    #[test]
    fn file_name_cannot_escape() {
        let id = repo_id("https://a.example/r.json");
        let n = install_file_name(&id, "../..\\evil name", "cs3");
        assert!(!n.contains('/') && !n.contains('\\') && !n.contains(".."), "{n}");
    }

    #[test]
    fn first_provider_keeps_plain_name_later_ones_are_suffixed() {
        let mut taken = HashSet::new();
        let first = provider_key("DiziYou", &repo_id("https://a.example/r.json"), &taken);
        assert_eq!(first, "DiziYou");
        taken.insert(first);
        let second = provider_key("DiziYou", &repo_id("https://b.example/r.json"), &taken);
        assert_ne!(second, "DiziYou");
        assert_eq!(provider_display(&second), "DiziYou");
        taken.insert(second.clone());
        // Same repo id prefix claiming the name again still gets a distinct key.
        let third = provider_key("DiziYou", &repo_id("https://b.example/r.json"), &taken);
        assert_ne!(third, second);
        assert_eq!(provider_display("Plain Name"), "Plain Name");
        assert_eq!(provider_display("a @b @c"), "a @b");
    }

    fn l<'a>(repo: &'a str, name: &'a str, hash: Option<&'a str>) -> Listed<'a> {
        Listed { repo_url: repo, name, internal_name: None, file_hash: hash }
    }

    #[test]
    fn legacy_file_matches_by_hash_first() {
        let listed = [l("r1", "DiziYou", Some("sha256-AAAA")), l("r2", "DiziYou", Some("sha256-bbbb"))];
        assert_eq!(match_legacy("bbbb", "diziyou", &listed), LegacyMatch::Repo("r2".into()));
    }

    #[test]
    fn legacy_file_unique_name_match_and_ambiguity() {
        let one = [l("r1", "Dizi You", None), l("r2", "Other", None)];
        assert_eq!(match_legacy("zz", "dizi_you", &one), LegacyMatch::Repo("r1".into()));
        let two = [l("r1", "DiziYou", None), l("r2", "DiziYou", None)];
        assert_eq!(match_legacy("zz", "diziyou", &two), LegacyMatch::Ambiguous);
        assert_eq!(match_legacy("zz", "nothing", &two), LegacyMatch::None);
        // The same repo listing a name twice is still one repo.
        let dup = [l("r1", "DiziYou", None), l("r1", "DiziYou", None)];
        assert_eq!(match_legacy("zz", "diziyou", &dup), LegacyMatch::Repo("r1".into()));
    }
}
