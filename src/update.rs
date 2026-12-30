//! Self-update. The app checks a small JSON feed published with each GitHub
//! release and, when a newer build exists, downloads it, verifies its SHA-256
//! digest against the feed and installs it. On Windows the download is the
//! release's `TurkoStream-<ver>-Setup.exe`, which is run silently over the
//! current install directory (so the DLLs and engine files update together);
//! on Unix the single binary is swapped in place. The download is only accepted
//! from this repository's release URLs over HTTPS, and a file whose digest is
//! missing or does not match is never run.

use std::sync::OnceLock;

use crate::error::LogErr;

/// GitHub `owner/repo` that publishes TurkoStream releases.
const REPO: &str = "eminbct/TurkoStream";

/// The key this build looks up in the feed's `platforms` map. A build only ever
/// updates itself from its own platform's entry, so a feed carrying just one
/// platform reads as "no update" for the others rather than as a broken feed.
const PLATFORM_KEY: &str = if cfg!(windows) { "windows-x86_64" } else { "linux-x86_64" };

/// Name for the downloaded file while it is staged in the temp directory.
/// Windows refuses to execute an extension-less file; Unix has no such rule
/// and an `.exe` there would just be a lie.
#[cfg(windows)]
const STAGED_NAME: &str = "turkostream-setup-update.exe";
#[cfg(unix)]
const STAGED_NAME: &str = "turkostream-update";

/// The release feed: a small JSON manifest uploaded with each GitHub release.
/// Schema: `{ version, platforms: { "windows-x86_64": { url, sha256 } } }`, where
/// `sha256` is the lowercase hex SHA-256 of the file at `url` (the Setup.exe on
/// Windows).
const UPDATE_FEED: &str = "https://github.com/eminbct/TurkoStream/releases/latest/download/latest.json";

/// The only URL prefix a binary may be downloaded from.
const DOWNLOAD_PREFIX: &str = "https://github.com/eminbct/TurkoStream/releases/download/";

/// A newer release: version, the new binary's URL and its SHA-256 digest —
/// all that's needed to download, verify and swap it in.
#[derive(Clone)]
pub struct UpdateInfo {
    pub version: String,
    url: String,
    sha256: String,
}

fn client() -> Result<&'static reqwest::Client, String> {
    Ok(crate::util::http::client())
}

/// `(major, minor, patch)` from a `v1.2.3`-ish tag, ignoring pre-release/build.
fn semver(v: &str) -> (u32, u32, u32) {
    let mut it = v.trim().trim_start_matches('v').split(['.', '-', '+']);
    let mut next = || it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    (next(), next(), next())
}

/// Check the release feed; `Some(UpdateInfo)` when a newer build is published.
/// Async — drive it on a worker runtime.
pub async fn check() -> Result<Option<UpdateInfo>, String> {
    let resp = client()?.get(UPDATE_FEED).send().await.map_err(|e| format!("Güncelleme sunucusuna ulaşılamadı: {e}"))?;
    // No release (or no feed asset) published yet → nothing newer than us.
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !resp.status().is_success() {
        return Err(format!("Güncelleme sunucusu HTTP {} döndürdü", resp.status().as_u16()));
    }
    let json: serde_json::Value = resp.json().await.map_err(|e| format!("Güncelleme bilgisi okunamadı: {e}"))?;
    parse_feed(&json, &running_version())
}

/// The version compared with the feed. Debug builds can pretend to be older, to
/// exercise the update path against the real feed.
fn running_version() -> String {
    #[cfg(debug_assertions)]
    if let Ok(v) = std::env::var("TURKOSTREAM_FAKE_VERSION") {
        return v;
    }
    env!("CARGO_PKG_VERSION").to_owned()
}

/// Pick this platform's entry from the feed; `None` when it is not newer than
/// `current`. A newer entry with a bad URL or digest is an error, never skipped.
fn parse_feed(json: &serde_json::Value, current: &str) -> Result<Option<UpdateInfo>, String> {
    let version = json.get("version").and_then(|v| v.as_str()).ok_or("Güncelleme bilgisinde sürüm yok")?;
    if semver(version) <= semver(current) {
        return Ok(None);
    }
    let plat = json
        .pointer(&format!("/platforms/{PLATFORM_KEY}"))
        .ok_or_else(|| format!("Güncelleme bilgisinde {PLATFORM_KEY} girdisi yok"))?;
    let url = plat.get("url").and_then(|v| v.as_str()).ok_or("Güncelleme bilgisinde indirme adresi yok")?;
    check_url(url)?;
    let sha256 = plat.get("sha256").and_then(|v| v.as_str()).ok_or("Güncelleme bilgisinde SHA-256 özeti yok; kurulum reddedildi")?;
    let sha256 = sha256.trim().to_ascii_lowercase();
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Güncellemedeki SHA-256 özeti geçersiz; kurulum reddedildi".into());
    }
    Ok(Some(UpdateInfo { version: version.to_owned(), url: url.to_owned(), sha256 }))
}

/// Accept only HTTPS release downloads of this repository. The prefix ends in a
/// slash and the remainder must not escape it, so look-alike hosts or paths
/// (`github.com.evil.io`, `..` segments) are refused.
fn check_url(url: &str) -> Result<(), String> {
    let rest = url.strip_prefix(DOWNLOAD_PREFIX).ok_or("İndirme adresi resmi TurkoStream sürüm deposu dışında; reddedildi")?;
    if rest.is_empty() || rest.contains("..") || rest.contains('\\') || rest.contains('@') {
        return Err("İndirme adresi geçersiz; reddedildi".into());
    }
    Ok(())
}

/// A redirect target is trusted only if it is GitHub's own release CDN.
fn check_final_host(url: &reqwest::Url) -> Result<(), String> {
    let host = url.host_str().unwrap_or("");
    let ok = url.scheme() == "https"
        && (host == "github.com" || host.ends_with(".githubusercontent.com"));
    if ok { Ok(()) } else { Err("İndirme beklenmeyen bir sunucuya yönlendirildi; reddedildi".into()) }
}

/// Download the new binary, verify its SHA-256 digest against the feed, and
/// swap it in for the running executable in place. The caller then relaunches
/// and exits so the new image takes over. `progress` gets the whole percentage,
/// once per change. Async — drive it on a worker runtime.
pub async fn download_and_apply(info: &UpdateInfo, progress: impl Fn(u8)) -> Result<(), String> {
    check_url(&info.url)?;
    let resp = client()?
        .get(&info.url)
        // The shared client gives a whole request 30 s; the installer is over
        // 200 MB. `fetch_to` bounds each silent stretch instead.
        .timeout(DOWNLOAD_LIMIT)
        .send().await.map_err(|e| format!("İndirme başarısız: {e}"))?
        .error_for_status().map_err(|e| format!("İndirme başarısız: {e}"))?;
    check_final_host(resp.url())?;
    let staged = std::env::temp_dir().join(STAGED_NAME);
    if let Err(e) = fetch_to(resp, &staged, &info.sha256, progress).await {
        let _ = std::fs::remove_file(&staged);
        return Err(e);
    }
    #[cfg(windows)]
    {
        // The installer runs on relaunch(); remember which digest it must still have.
        *STAGED_SHA256.lock().unwrap_or_else(|e| e.into_inner()) = Some(info.sha256.clone());
        Ok(())
    }
    #[cfg(unix)]
    {
        let swapped = self_replace::self_replace(&staged).map_err(|e| describe_replace_error(&e));
        // A failed swap should not leave a verified binary in the temp directory.
        let _ = std::fs::remove_file(&staged);
        swapped
    }
}

/// Longest a whole download may take, and longest it may stay silent.
const DOWNLOAD_LIMIT: std::time::Duration = std::time::Duration::from_secs(3 * 3600);
const STALL_LIMIT: std::time::Duration = std::time::Duration::from_secs(45);

/// Stream the body to `path`, hashing on the way: the installer never sits in
/// memory. An incomplete or altered file is an error; the caller removes it.
async fn fetch_to(mut resp: reqwest::Response, path: &std::path::Path, sha256: &str, progress: impl Fn(u8)) -> Result<(), String> {
    use sha2::{Digest, Sha256};
    use tokio::io::AsyncWriteExt;
    let write_err = |e: std::io::Error| format!("Güncelleme dosyası yazılamadı: {e}");
    let total = resp.content_length().unwrap_or(0);
    let mut file = tokio::io::BufWriter::with_capacity(1 << 20, tokio::fs::File::create(path).await.map_err(write_err)?);
    let (mut hash, mut got, mut shown) = (Sha256::new(), 0u64, 0u8);
    loop {
        let chunk = tokio::time::timeout(STALL_LIMIT, resp.chunk()).await
            .map_err(|_| "İndirme durdu; bağlantıyı denetleyip yeniden deneyin".to_owned())?
            .map_err(|e| format!("İndirme başarısız: {e}"))?;
        let Some(chunk) = chunk else { break };
        hash.update(&chunk);
        file.write_all(&chunk).await.map_err(write_err)?;
        got += chunk.len() as u64;
        let pct = (got * 100).checked_div(total).unwrap_or(0).min(100) as u8;
        if pct != shown {
            shown = pct;
            progress(pct);
        }
    }
    file.flush().await.map_err(write_err)?;
    matches_digest(hash, sha256)
}

/// Drop the installer an earlier update left behind. A recent file is left
/// alone: another window may be downloading it, or Setup still running from it.
pub fn clean_staged() {
    let staged = std::env::temp_dir().join(STAGED_NAME);
    let old = std::fs::metadata(&staged).and_then(|m| m.modified()).ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age > DOWNLOAD_LIMIT);
    if old { std::fs::remove_file(&staged).log_err("remove old update installer"); }
}

/// Digest of the staged Setup.exe, set once it has been downloaded and verified.
#[cfg(windows)]
static STAGED_SHA256: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Arguments for the silent in-place installer run: keeps the user's install
/// directory and has Setup close the running app's files.
#[cfg(any(windows, test))]
fn installer_args(install_dir: &std::path::Path) -> Vec<String> {
    vec![
        "/SILENT".into(),
        "/SUPPRESSMSGBOXES".into(),
        "/NORESTART".into(),
        "/CLOSEAPPLICATIONS".into(),
        format!("/DIR=\"{}\"", install_dir.display()),
    ]
}

/// How this build is installed, as the token the About page switches on:
/// `"self"`, `"flatpak"`, `"portable"` or `"managed"`.
///
/// Offering an update that cannot be applied is worse than offering none: the
/// user clicks, waits out a download, and is handed an error about their own
/// filesystem that they can do nothing with. `describe_replace_error` still
/// explains a swap that fails for some other reason — this is what keeps the
/// button from being drawn when the swap could never have worked at all.
///
/// Answered once and remembered: a running binary does not move, and the probe
/// below touches the filesystem, which is not worth repeating every time the
/// panel opens.
pub fn install_kind() -> &'static str {
    static KIND: OnceLock<&'static str> = OnceLock::new();
    KIND.get_or_init(|| {
        // A Flatpak sandbox mounts its own metadata at the root. The app lives
        // in a read-only `/app` there and updating it belongs to the runtime —
        // the user runs `flatpak update`, or their software centre does it.
        if std::path::Path::new("/.flatpak-info").exists() {
            return "flatpak";
        }
        // The Windows update runs Setup over this directory. A copy Setup did
        // not put there (a build folder, an unpacked archive) must not become
        // an install behind the user's back.
        #[cfg(windows)]
        if !std::env::current_exe().is_ok_and(|exe| exe.with_file_name("unins000.exe").is_file()) {
            return "portable";
        }
        // Everything else reduces to one question: can this process create a
        // file in the directory holding the binary? That is precisely what
        // `self_replace` needs, since it stages the replacement there before
        // renaming it over. Asking the filesystem beats matching path prefixes,
        // which would misjudge both a user-owned /opt install and a root-owned
        // ~/.local/bin.
        std::env::current_exe().map_or("managed", |exe| {
            if exe_dir_accepts_new_files(&exe) { "self" } else { "managed" }
        })
    })
}

/// Whether a new file can be created beside `exe`.
fn exe_dir_accepts_new_files(exe: &std::path::Path) -> bool {
    let Some(dir) = exe.parent() else { return false };
    // The pid keeps two instances probing at the same moment off one name.
    let probe = dir.join(format!(".turkostream-write-probe-{}", std::process::id()));
    std::fs::File::create(&probe).is_ok_and(|_| {
        std::fs::remove_file(&probe).log_err("remove update write probe");
        true
    })
}

/// Turn a failed in-place swap into something the user can act on.
///
/// The Windows installer is per-user and its directory is writable, so a denial
/// there is unusual. On Unix the binary is as likely to sit under `/usr`, owned
/// by root and managed by a package — where no retry will ever succeed and the
/// honest answer is to say so and point at the release page.
#[cfg(unix)]
fn describe_replace_error(e: &std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::PermissionDenied {
        return "Çalışan uygulama dosyasını değiştirme izni yok; yeni sürümü sürüm sayfasından elle indirin".to_owned();
    }
    format!("Uygulama dosyası değiştirilemedi: {e}")
}

/// Reject a file whose SHA-256 digest does not match the feed's.
#[cfg(any(windows, test))]
fn verify_file(path: &std::path::Path, expected_hex: &str) -> Result<(), String> {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    std::fs::File::open(path)
        .and_then(|mut f| std::io::copy(&mut f, &mut hash))
        .map_err(|e| format!("Güncelleme dosyası okunamadı: {e}"))?;
    matches_digest(hash, expected_hex)
}

fn matches_digest(hash: sha2::Sha256, expected_hex: &str) -> Result<(), String> {
    use sha2::Digest;
    let got: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if got.eq_ignore_ascii_case(expected_hex) {
        Ok(())
    } else {
        Err("İndirilen dosyanın SHA-256 özeti eşleşmiyor; kurulum reddedildi".to_owned())
    }
}

/// Hand over to the new build and let the caller quit the current one.
/// Windows: run the verified, staged Setup.exe silently over the current
/// install directory (Setup relaunches the app when it finishes). Unix: the
/// binary was already swapped, so just start it again.
pub fn relaunch() {
    let Ok(exe) = std::env::current_exe() else { return };
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        let staged = std::env::temp_dir().join(STAGED_NAME);
        let expected = STAGED_SHA256.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let intact = expected.is_some_and(|want| verify_file(&staged, &want).is_ok());
        // With a pretended version the real Setup must not touch this machine.
        #[cfg(debug_assertions)]
        let staged = std::env::var_os("TURKOSTREAM_FAKE_SETUP").map_or(staged, Into::into);
        if intact {
            if let Some(dir) = exe.parent() {
                let mut cmd = std::process::Command::new(&staged);
                for a in installer_args(dir) {
                    cmd.raw_arg(a);
                }
                cmd.creation_flags(DETACHED_PROCESS);
                if cmd.spawn().is_ok() {
                    return;
                }
            }
        }
        // No usable installer: never run an unverified file — just reopen the app.
        let _ = std::process::Command::new(exe).creation_flags(DETACHED_PROCESS).spawn();
    }
    #[cfg(unix)]
    {
        let _ = std::process::Command::new(exe).spawn();
    }
}

/// Open the releases page in the default browser (no console window). Offered as
/// a fallback when the in-app update can't be applied.
pub fn open_release_page() {
    open_in_browser(&format!("https://github.com/{REPO}/releases"));
}

/// Where a person gets a free TMDB key.
pub fn open_tmdb_key_page() {
    open_in_browser("https://www.themoviedb.org/settings/api");
}

/// Where a person makes the Discord application their presence runs under.
pub fn open_discord_apps_page() {
    open_in_browser("https://discord.com/developers/applications");
}

/// Only for the app's own fixed addresses: the text goes through `cmd`.
fn open_in_browser(url: &str) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("cmd")
            .args(["/c", "start", "", url])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    // The freedesktop way in: whatever the session set as the browser. Present
    // on every desktop that ships a portal, which the file dialog already needs.
    #[cfg(unix)]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const URL: &str = "https://github.com/eminbct/TurkoStream/releases/download/v9.0.0/TurkoStream-9.0.0-Setup.exe";
    const H: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    fn feed(version: &str, url: &str, sha: serde_json::Value) -> serde_json::Value {
        json!({"version": version, "platforms": {PLATFORM_KEY: {"url": url, "sha256": sha}}})
    }

    #[test]
    fn url_must_be_official_release() {
        assert!(check_url(URL).is_ok());
        assert!(check_url("http://github.com/eminbct/TurkoStream/releases/download/v1/a.exe").is_err());
        assert!(check_url("https://github.com.evil.io/eminbct/TurkoStream/releases/download/v1/a.exe").is_err());
        assert!(check_url("https://github.com/other/Repo/releases/download/v1/a.exe").is_err());
        assert!(check_url("https://github.com/eminbct/TurkoStream/releases/download/../../x").is_err());
        assert!(check_url(DOWNLOAD_PREFIX).is_err());
    }

    #[test]
    fn redirect_host_is_restricted() {
        let ok = reqwest::Url::parse("https://release-assets.githubusercontent.com/x").unwrap();
        let bad = reqwest::Url::parse("https://evil.example/x").unwrap();
        let http = reqwest::Url::parse("http://github.com/x").unwrap();
        assert!(check_final_host(&ok).is_ok());
        assert!(check_final_host(&bad).is_err());
        assert!(check_final_host(&http).is_err());
    }

    #[test]
    fn feed_requires_valid_digest_and_newer_version() {
        assert!(parse_feed(&feed("0.2.1", URL, json!(H)), "0.2.1").unwrap().is_none());
        let info = parse_feed(&feed("v0.3.0", URL, json!(H)), "0.2.1").unwrap().unwrap();
        assert_eq!(info.version, "v0.3.0");
        assert!(parse_feed(&feed("0.3.0", URL, json!(null)), "0.2.1").is_err());
        assert!(parse_feed(&feed("0.3.0", URL, json!("abc")), "0.2.1").is_err());
        assert!(parse_feed(&feed("0.3.0", "https://evil.io/a.exe", json!(H)), "0.2.1").is_err());
    }

    #[test]
    fn installer_args_keep_install_dir_and_close_apps() {
        let a = installer_args(std::path::Path::new(r"C:\Users\x y\TurkoStream"));
        assert!(a.contains(&"/SILENT".to_owned()));
        assert!(a.contains(&"/CLOSEAPPLICATIONS".to_owned()));
        assert!(a.contains(&"/NORESTART".to_owned()));
        assert!(a.contains(&"/SUPPRESSMSGBOXES".to_owned()));
        assert_eq!(a.last().unwrap(), r#"/DIR="C:\Users\x y\TurkoStream""#);
    }

    #[test]
    fn sha256_mismatch_is_rejected() {
        let p = std::env::temp_dir().join(format!("ts-update-digest-{}", std::process::id()));
        std::fs::write(&p, b"").unwrap();
        // SHA-256 of the empty input.
        assert!(verify_file(&p, H).is_ok());
        std::fs::write(&p, b"x").unwrap();
        assert!(verify_file(&p, H).is_err());
        std::fs::remove_file(&p).unwrap();
        assert!(verify_file(&p, H).is_err());
    }

    /// The body is streamed to disk with rising progress, and a cut or altered
    /// one is refused.
    #[test]
    fn download_streams_verifies_and_reports() {
        use sha2::{Digest, Sha256};
        use std::io::{Read, Write};
        let body: Vec<u8> = (0..300_000u32).map(|i| i as u8).collect();
        let good: String = Sha256::digest(&body).iter().map(|b| format!("{b:02x}")).collect();
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", l.local_addr().unwrap());
        let sent = body.clone();
        let server = std::thread::spawn(move || {
            for part in [sent.len(), sent.len(), 1000] {
                let (mut s, _) = l.accept().unwrap();
                let _ = s.read(&mut [0u8; 2048]);
                let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", sent.len());
                let _ = s.write_all(&sent[..part]);
            }
        });
        let p = std::env::temp_dir().join(format!("ts-update-fetch-{}", std::process::id()));
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let c = reqwest::Client::builder().no_proxy().build().unwrap();
            let seen = std::cell::RefCell::new(Vec::new());
            fetch_to(c.get(&url).send().await.unwrap(), &p, &good, |x| seen.borrow_mut().push(x)).await.unwrap();
            assert_eq!(std::fs::read(&p).unwrap(), body);
            assert_eq!(seen.borrow().last(), Some(&100));
            assert!(seen.borrow().windows(2).all(|w| w[0] < w[1]));
            assert!(fetch_to(c.get(&url).send().await.unwrap(), &p, H, |_| {}).await.is_err(), "wrong digest");
            assert!(fetch_to(c.get(&url).send().await.unwrap(), &p, &good, |_| {}).await.is_err(), "cut body");
        });
        server.join().unwrap();
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn parses_versions_ignoring_prefix_and_suffix() {
        assert_eq!(semver("v1.2.3"), (1, 2, 3));
        assert_eq!(semver("1.2.3"), (1, 2, 3));
        // Pre-release / build metadata is dropped at the first separator.
        assert_eq!(semver("v2.0.0-rc1"), (2, 0, 0));
        assert_eq!(semver("1.4.0+build7"), (1, 4, 0));
        // Missing components default to zero; garbage parses as 0.0.0.
        assert_eq!(semver("v2"), (2, 0, 0));
        assert_eq!(semver("garbage"), (0, 0, 0));
    }

    #[test]
    fn newer_versions_compare_greater() {
        assert!(semver("v1.0.1") > semver("v1.0.0"));
        assert!(semver("v1.2.0") > semver("v1.1.9"));
        assert!(semver("v2.0.0") > semver("v1.9.9"));
        assert!(semver("v1.0.0") <= semver("v1.0.0"));
    }
}
