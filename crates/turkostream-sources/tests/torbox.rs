//! TorBox against a server on this machine.

mod common;

use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use common::{answer, empty, ok, path, serve_requests};
use turkostream_sources::stremio::Limits;
use turkostream_sources::torbox::{File, Kind, Plan, Resolver, Source, TorBox, TorBoxError, Want};
use turkostream_sources::{redact, Secret, SourceError};

const KEY: &str = "7f3c9a51-55aa-4b1e-9d20-c0ffee123456";
const HASH: &str = "08ada5a7a6183aae1e09d831df6748d566095a10";
/// As the real server words it: the file server wants the API key too.
const LINK: &str = "https://store-01.weur.example.org/dl/cdn-55aa55aa?token=7f3c9a51-55aa-4b1e-9d20-c0ffee123456";

fn limits() -> Limits {
    Limits { total: Duration::from_millis(1500), body: 256 << 10, ..Limits::default() }
}

fn torbox(port: u16) -> TorBox {
    TorBox::at(&format!("http://127.0.0.1:{port}/"), &Secret::new(format!(" {KEY}\n")), limits()).unwrap()
}

fn data(v: &str) -> String {
    ok(&format!(r#"{{"success":true,"error":null,"detail":"ok","data":{v}}}"#))
}

/// An error as TorBox words it. The prose repeats the key on purpose.
fn fail(status: &str, code: &str) -> String {
    answer(status, "Retry-After: 30\r\n", &format!(r#"{{"success":false,"error":"{code}","detail":"token={KEY} Bearer {KEY} refused","data":null}}"#))
}

fn endpoint(request: &str) -> &str {
    path(request).trim_start_matches("/v1/api/").split('?').next().unwrap()
}

fn count(seen: &Mutex<Vec<String>>, name: &str) -> usize {
    seen.lock().unwrap().iter().filter(|r| endpoint(r) == name).count()
}

/// Every log line of this process at the finest level, `log` and `tracing`
/// alike, the way the app collects them.
fn logged() -> &'static Mutex<Vec<u8>> {
    #[derive(Clone)]
    struct Sink;
    impl Write for Sink {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            lines().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    static LINES: Mutex<Vec<u8>> = Mutex::new(Vec::new());
    fn lines() -> MutexGuard<'static, Vec<u8>> {
        LINES.lock().unwrap()
    }
    static ON: OnceLock<()> = OnceLock::new();
    ON.get_or_init(|| tracing_subscriber::fmt().with_max_level(tracing_subscriber::filter::LevelFilter::TRACE).with_writer(|| Sink).init());
    &LINES
}

const FILES: &str = r#"[{"id":3,"name":"Show.S01/Show.S01E02.nfo","short_name":"Show.S01E02.nfo","size":90,"mimetype":"text/plain"},
 {"id":4,"name":"Show.S01/Sample/show.s01e02.sample.mkv","size":80,"mimetype":"video/x-matroska"},
 {"id":5,"name":"Show.S01/Show.S01E01.mkv","size":70,"mimetype":"video/x-matroska"},
 {"id":6,"name":"Show.S01/Show.S01E02.mkv","size":60,"mimetype":"video/x-matroska","opensubtitles_hash":"8e245d9679d31e12"},
 {"id":7,"name":"Show.S01/Show.S01E02.srt","size":95,"mimetype":"application/x-subrip"},
 {"id":8,"name":"Show.S01/Show.S01E02.PROPER.mkv","size":99,"mimetype":"video/x-matroska","infected":true}]"#;

/// A TorBox that holds one season pack.
fn holds_pack(request: &str) -> String {
    match endpoint(request) {
        "torrents/checkcached" => data(&format!(r#"[{{"name":"Show.S01","size":300,"hash":"{HASH}","files":{FILES}}}]"#)),
        "torrents/createtorrent" => data(&format!(r#"{{"hash":"{HASH}","torrent_id":77,"auth_id":"x","details":{{"id":77,"hash":"{HASH}","name":"Show.S01","download_present":true,"files":{FILES}}}}}"#)),
        "torrents/requestdl" => data(&format!("\"{LINK}\"")),
        _ => empty("404 Not Found", ""),
    }
}

fn wanted(episode: u32) -> Source {
    Source::Torrent { hash: HASH.to_uppercase(), want: Want { season: Some(1), episode: Some(episode), ..Want::default() } }
}

#[tokio::test]
async fn a_cached_pack_plays_the_right_episode() {
    let (port, seen) = serve_requests(holds_pack);
    let r = Resolver::new(torbox(port));
    let p = r.resolve(&wanted(2)).await.unwrap();
    assert_eq!((p.url.expose(), p.file.id, p.item, p.kind), (LINK, 6, 77, Kind::Torrent));
    assert_eq!(p.file.video_hash.as_deref(), Some("8e245d9679d31e12"));

    let seen = seen.lock().unwrap();
    let [check, create, link] = &seen[..] else { panic!("{} istek", seen.len()) };
    assert!(check.starts_with("POST ") && check.contains(&format!(r#"{{"hashes":["{HASH}"]}}"#)));
    // Only what TorBox already holds is ever asked for.
    let field = |name: &str, value: &str| assert!(create.contains(&format!("name=\"{name}\"\r\n\r\n{value}\r\n--")), "{name}");
    field("magnet", &format!("magnet:?xt=urn:btih:{HASH}"));
    field("add_only_if_cached", "true");
    field("as_queued", "false");
    field("allow_zip", "false");
    assert!(create.trim_end().ends_with("--"));
    assert!(path(link).contains("torrent_id=77&file_id=6&zip_link=false&redirect=false"));
    // The key is in the query of this one endpoint, and in the header of all.
    for r in seen.iter() {
        assert_eq!(path(r).contains(KEY), endpoint(r) == "torrents/requestdl");
        assert!(r.to_ascii_lowercase().contains(&format!("authorization: bearer {KEY}")));
    }
}

#[tokio::test]
async fn nothing_is_added_when_it_cannot_play() {
    let (port, seen) = serve_requests(|r| match endpoint(r) {
        "torrents/checkcached" => data("[]"),
        _ => holds_pack(r),
    });
    assert_eq!(Resolver::new(torbox(port)).resolve(&wanted(2)).await, Err(TorBoxError::NotCached));
    assert_eq!(seen.lock().unwrap().len(), 1, "yalnız önbellek sorulur");

    // Cached, but the episode is not in it.
    let (port, seen) = serve_requests(holds_pack);
    assert_eq!(Resolver::new(torbox(port)).resolve(&wanted(9)).await, Err(TorBoxError::NoEpisode));
    assert_eq!(seen.lock().unwrap().len(), 1);

    // It left the cache between the two calls.
    let (port, seen) = serve_requests(|r| match endpoint(r) {
        "torrents/createtorrent" => fail("404 Not Found", "DOWNLOAD_NOT_CACHED"),
        _ => holds_pack(r),
    });
    assert_eq!(Resolver::new(torbox(port)).resolve(&wanted(2)).await, Err(TorBoxError::NotCached));
    assert_eq!(count(&seen, "torrents/createtorrent"), 1);
    assert_eq!(count(&seen, "torrents/requestdl"), 0);

    let bad = Source::Torrent { hash: "xyz".into(), want: Want::default() };
    assert_eq!(Resolver::new(torbox(port)).resolve(&bad).await, Err(TorBoxError::Refused));
}

#[tokio::test]
async fn files_that_come_late_and_duplicates_are_looked_up() {
    let item = format!(r#"{{"id":77,"hash":"{HASH}","name":"Show.S01","download_present":true,"files":{FILES}}}"#);
    let one = item.clone();
    let (port, seen) = serve_requests(move |r| match endpoint(r) {
        "torrents/checkcached" => data(&format!(r#"{{"{HASH}":{{"name":"Show.S01","size":300,"hash":"{HASH}"}}}}"#)),
        "torrents/createtorrent" => data(&format!(r#"{{"hash":"{HASH}","torrent_id":77,"details":{{"id":77,"download_present":true,"files":null}}}}"#)),
        "torrents/myitem" => data(&one),
        _ => holds_pack(r),
    });
    assert_eq!(Resolver::new(torbox(port)).resolve(&wanted(2)).await.unwrap().file.id, 6);
    assert_eq!(count(&seen, "torrents/myitem"), 1);

    let (port, _) = serve_requests(move |r| match endpoint(r) {
        "torrents/createtorrent" => fail("409 Conflict", "DUPLICATE_ITEM"),
        "torrents/mylist" => data(&format!("[{item}]")),
        _ => holds_pack(r),
    });
    assert_eq!(Resolver::new(torbox(port)).resolve(&wanted(1)).await.unwrap().file.id, 5);

    // Still being fetched by TorBox: not ready, and no link is asked for.
    let (port, seen) = serve_requests(|r| match endpoint(r) {
        "torrents/createtorrent" => data(r#"{"torrent_id":77}"#),
        "torrents/myitem" => data(r#"{"id":77,"download_present":false,"files":null}"#),
        _ => holds_pack(r),
    });
    assert_eq!(Resolver::new(torbox(port)).resolve(&wanted(2)).await, Err(TorBoxError::NotCached));
    assert_eq!(count(&seen, "torrents/requestdl"), 0);
}

/// The fields and types a real account answered with on 2026-12-29 (values made
/// up), and what the API description allows on top of them.
#[tokio::test]
async fn answers_shaped_like_the_real_ones_are_read() {
    const FILE: &str = r#"{"id":0,"md5":null,"hash":"h","name":"Film.2024/Film.2024.mkv","size":71,"zipped":false,"s3_path":"a/b","infected":false,"mimetype":"video/x-matroska","short_name":"Film.2024.mkv","absolute_path":"/a/b","opensubtitles_hash":"8e245d9679d31e12"}"#;
    let item = |present: bool, files: &str, odd: &str| {
        format!(
            r#"{{"id":77,"auth_id":"a","server":3,"hash":"{HASH}","name":"Film.2024","magnet":null,"size":71,"active":false,"created_at":"2026-12-29T16:00:00Z","updated_at":"2026-12-29T16:00:00Z","download_state":"cached","seeds":0,"peers":0,"progress":1,"download_speed":0,"upload_speed":0,"torrent_file":false,"expires_at":null,"download_present":{present},"files":{files},"download_path":"p","availability":0,"download_finished":true,"tracker":null,"total_uploaded":0,"total_downloaded":0,"cached":true,"owner":"o","seed_torrent":false,"allow_zipped":true,"long_term_seeding":false,"tracker_message":null,"cached_at":"2026-12-29T16:00:00Z","private":false,"alternative_hashes":[],"tags":[],"airlocked":false,{odd}}}"#
        )
    };
    let whole = item(true, &format!("[{FILE}]"), r#""eta":0,"ratio":0"#);
    let (one, details) = (whole.clone(), whole.clone());
    let (port, seen) = serve_requests(move |r| match endpoint(r) {
        "torrents/checkcached" => data(&format!(r#"[{{"name":"Film.2024","size":71,"hash":"{HASH}","files":[{FILE}]}}]"#)),
        "torrents/createtorrent" => data(&format!(r#"{{"hash":"{HASH}","torrent_id":77,"auth_id":"a","details":{details}}}"#)),
        "torrents/mylist" => data(&format!("[{one}]")),
        "torrents/myitem" => data(&one),
        _ => holds_pack(r),
    });
    let t = torbox(port);
    let i = t.item(Kind::Torrent, 77).await.unwrap().unwrap();
    assert_eq!((i.id, i.ready, i.size, i.files.len(), i.files[0].size), (77, true, 71, 1, 71));
    assert_eq!(t.library(Kind::Torrent, true).await.unwrap(), [i]);
    // The address holds the key and has to reach the player whole.
    let film = Source::Torrent { hash: HASH.into(), want: Want::default() };
    let p = Resolver::new(t).resolve(&film).await.unwrap();
    assert_eq!((p.url.expose(), p.file.id), (LINK, 0));
    assert_eq!(count(&seen, "torrents/requestdl"), 1);

    // No value, a fraction or a negative number where a number is usual.
    for (files, odd, ready) in [("null", r#""eta":-1,"ratio":0.25"#, false), ("[]", r#""eta":8640000.5,"ratio":null"#, false), (&*format!("[{}]", FILE.replace("71", "71.0")), r#""eta":null,"ratio":-1"#, true)] {
        let v = item(ready, files, odd);
        let (port, _) = serve_requests(move |_| data(&v));
        let i = torbox(port).item(Kind::Torrent, 77).await.unwrap().unwrap();
        assert_eq!((i.ready, i.files.iter().map(|f| f.size).sum::<u64>()), (ready, if ready { 71 } else { 0 }), "{odd}");
    }
    // Every way to say that nothing is cached.
    for nothing in ["[]", "{}", "null"] {
        let (port, _) = serve_requests(move |_| data(nothing));
        assert!(torbox(port).cached(&[HASH], true).await.unwrap().is_empty(), "{nothing}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requests_for_one_source_are_joined() {
    let slow = |r: &str| {
        std::thread::sleep(Duration::from_millis(60));
        holds_pack(r)
    };
    let (port, seen) = serve_requests(slow);
    let r = Arc::new(Resolver::new(torbox(port)));
    let tasks: Vec<_> = (0..12).map(|_| tokio::spawn({ let r = r.clone(); async move { r.resolve(&wanted(2)).await } })).collect();
    for t in tasks {
        assert_eq!(t.await.unwrap().unwrap().url.expose(), LINK);
    }
    assert_eq!(seen.lock().unwrap().len(), 3);
    // Another episode of the same torrent is another source.
    r.resolve(&wanted(1)).await.unwrap();
    assert_eq!(count(&seen, "torrents/requestdl"), 2);

    // A failure is shared too, but not remembered.
    let (port, seen) = serve_requests(|_| {
        std::thread::sleep(Duration::from_millis(100));
        fail("503 Service Unavailable", "NO_SERVERS_AVAILABLE_ERROR")
    });
    let r = Arc::new(Resolver::new(torbox(port)));
    let tasks: Vec<_> = (0..6).map(|_| tokio::spawn({ let r = r.clone(); async move { r.resolve(&wanted(2)).await } })).collect();
    for t in tasks {
        assert_eq!(t.await.unwrap(), Err(TorBoxError::Unavailable));
    }
    let shared = seen.lock().unwrap().len();
    assert!(shared < 6, "{shared}");
    assert_eq!(r.resolve(&wanted(2)).await, Err(TorBoxError::Unavailable));
    assert_eq!(seen.lock().unwrap().len(), shared + 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_spent_link_is_renewed_once_for_everyone() {
    let n = AtomicUsize::new(0);
    let gone = Arc::new(AtomicUsize::new(0));
    let left = gone.clone();
    let (port, seen) = serve_requests(move |r| match endpoint(r) {
        "torrents/requestdl" if left.load(Ordering::SeqCst) > 0 => {
            left.fetch_sub(1, Ordering::SeqCst);
            fail("404 Not Found", "ITEM_NOT_FOUND")
        }
        "torrents/requestdl" => data(&format!("\"https://cdn.example.org/{}\"", n.fetch_add(1, Ordering::SeqCst))),
        _ => holds_pack(r),
    });
    let r = Arc::new(Resolver::new(torbox(port)));
    let first = r.resolve(&wanted(2)).await.unwrap();
    assert_eq!(r.resolve(&wanted(2)).await.unwrap(), first, "geçerli adres yeniden istenmez");

    let tasks: Vec<_> = (0..5).map(|_| tokio::spawn({ let (r, dead) = (r.clone(), first.clone()); async move { r.renew(&wanted(2), &dead).await } })).collect();
    for t in tasks {
        assert_eq!(t.await.unwrap().unwrap().url.expose(), "https://cdn.example.org/1");
    }
    assert_eq!((count(&seen, "torrents/createtorrent"), count(&seen, "torrents/requestdl")), (1, 2), "yalnız adres yenilenir");

    // Deleted from the library meanwhile: the whole way again.
    gone.store(1, Ordering::SeqCst);
    let second = r.resolve(&wanted(2)).await.unwrap();
    assert_eq!(r.renew(&wanted(2), &second).await.unwrap().url.expose(), "https://cdn.example.org/2");
    assert_eq!(count(&seen, "torrents/createtorrent"), 2);

    // Too old to be handed out.
    let r = Resolver::with_lifetime(torbox(port), Duration::ZERO);
    let a = r.resolve(&wanted(2)).await.unwrap();
    assert_ne!(r.resolve(&wanted(2)).await.unwrap().url, a.url);
}

#[tokio::test]
async fn every_library_is_read_to_the_end() {
    let row = |i: usize| format!(r#"{{"id":{i},"name":"n{i}","size":1,"download_present":true,"files":null}}"#);
    let (port, seen) = serve_requests(move |r| {
        let at = |k: &str| path(r).split(['?', '&']).find_map(|p| p.strip_prefix(k)).unwrap().parse::<usize>().unwrap();
        match endpoint(r) {
            // One row more than asked, as usenet and webdl may answer.
            "usenet/mylist" => {
                let rows: Vec<String> = (at("offset=")..450).take(at("limit=") + 1).map(row).collect();
                data(&format!("[{}]", rows.join(",")))
            }
            // Ignores the offset: must not go on for ever.
            "webdl/mylist" => data(&format!("[{}]", (0..200).map(row).collect::<Vec<_>>().join(","))),
            _ => answer("404 Not Found", "", r#"{"success":true,"error":"ITEM_NOT_FOUND","detail":"none","data":null}"#),
        }
    });
    let t = torbox(port);
    let items = t.library(Kind::Usenet, false).await.unwrap();
    assert_eq!(items.iter().map(|i| i.id).collect::<Vec<_>>(), (0..450).collect::<Vec<_>>());
    assert!(items[0].ready && items[0].files.is_empty() && items[0].kind == Kind::Usenet);
    assert_eq!(count(&seen, "usenet/mylist"), 3);
    assert_eq!(t.library(Kind::Web, true).await.unwrap().len(), 200);
    assert_eq!(count(&seen, "webdl/mylist"), 2);
    assert!(t.library(Kind::Torrent, false).await.unwrap().is_empty());
    assert_eq!(t.item(Kind::Web, 5).await, Ok(None));
}

#[tokio::test]
async fn library_files_use_the_id_field_of_their_kind() {
    let (port, seen) = serve_requests(|_| data(&format!("\"{LINK}\"")));
    let r = Resolver::new(torbox(port));
    for (kind, want) in [(Kind::Torrent, "/v1/api/torrents/requestdl?token={}&torrent_id=9&file_id=2"), (Kind::Usenet, "/v1/api/usenet/requestdl?token={}&usenet_id=9&file_id=2"), (Kind::Web, "/v1/api/webdl/requestdl?token={}&web_id=9&file_id=2")] {
        let source = Source::Library { kind, item: 9, file: File { id: 2, name: "a.mkv".into(), ..File::default() } };
        assert_eq!(r.resolve(&source).await.unwrap().url.expose(), LINK);
        assert!(path(seen.lock().unwrap().last().unwrap()).starts_with(&want.replace("{}", KEY)));
    }
}

#[tokio::test]
async fn many_hashes_go_in_parts() {
    let (port, seen) = serve_requests(|r| {
        let body: serde_json::Value = serde_json::from_str(r.split_once("\r\n\r\n").unwrap().1).unwrap();
        let hashes = body["hashes"].as_array().unwrap();
        assert!(hashes.len() <= 100);
        data(&format!(r#"[{{"hash":{},"name":"a","size":1}}]"#, hashes[0]))
    });
    let hashes: Vec<String> = (0..250).map(|i| format!("{i:040X}")).collect();
    let mut asked: Vec<&str> = hashes.iter().map(String::as_str).collect();
    asked.extend(["bozuk", hashes[0].as_str()]);
    let found = torbox(port).cached(&asked, false).await.unwrap();
    assert_eq!((found.len(), seen.lock().unwrap().len()), (3, 3));
    assert!(found.contains_key(&format!("{:040x}", 0)));
    assert!(torbox(port).cached(&["bozuk"], false).await.unwrap().is_empty());
    assert_eq!(seen.lock().unwrap().len(), 3, "sorulacak bir şey yoksa istek yok");
}

#[tokio::test]
async fn the_account_shows_its_plan_and_no_personal_field() {
    let (port, _) = serve_requests(|_| data(r#"{"id":1,"email":"kisi@example.org","plan":2,"is_subscribed":true,"premium_expires_at":"2027-01-01T00:00:00Z","cooldown_until":null}"#));
    let a = torbox(port).account().await.unwrap();
    assert_eq!((a.plan, a.subscribed, a.expires_at.as_deref(), a.cooldown_until.as_deref()), (Plan::Pro, true, Some("2027-01-01T00:00:00Z"), None));
    assert!(!format!("{a:?}").contains("kisi"));
}

#[test]
fn a_key_never_goes_over_an_open_line() {
    let key = Secret::new(KEY);
    let make = |base: &str, key: &Secret| TorBox::at(base, key, limits()).map(|_| ());
    assert_eq!(make("http://api.torbox.app/", &key), Err(SourceError::Insecure.into()));
    assert_eq!(make("ftp://127.0.0.1/", &key), Err(SourceError::Insecure.into()));
    assert_eq!(make("https://api.torbox.app/", &key), Ok(()));
    for bad in ["", "  ", "a b", "a\r\nX: y", "ş"] {
        assert_eq!(make("https://api.torbox.app/", &Secret::new(bad)), Err(TorBoxError::BadKey));
    }
}

/// Every error code, transport failure and odd answer: told apart, and the key
/// is in no error text, no `Debug` text and no log line.
#[tokio::test]
async fn failures_are_told_apart_and_the_key_stays_out_of_errors_and_logs() {
    use TorBoxError as E;
    let limited = E::Source(SourceError::RateLimited { retry_after: Some(30) });
    let quota = E::Quota { retry_after: Some(30) };
    let cases = [
        ("400 Bad Request", "BAD_REQUEST", E::Other("BAD_REQUEST".into())),
        ("400 Bad Request", "MISSING_REQUIRED_OPTION", E::Other("MISSING_REQUIRED_OPTION".into())),
        ("400 Bad Request", "INVALID_OPTION", E::Other("INVALID_OPTION".into())),
        ("400 Bad Request", "DOWNLOAD_TOO_LARGE", E::TooLarge),
        ("400 Bad Request", "BOZO_TORRENT", E::Refused),
        ("400 Bad Request", "BOZO_NZB", E::Refused),
        ("400 Bad Request", "INVALID_HASH", E::Refused),
        ("400 Bad Request", "UNSUPPORTED_SITE", E::Refused),
        ("400 Bad Request", "URL_NOT_ALLOWED", E::Refused),
        ("401 Unauthorized", "NO_AUTH", E::BadKey),
        ("401 Unauthorized", "BAD_TOKEN", E::BadKey),
        ("403 Forbidden", "AUTH_ERROR", E::BadKey),
        ("403 Forbidden", "PLAN_RESTRICTED_FEATURE", E::Plan),
        ("403 Forbidden", "UPGRADE_REQUIRED", E::Plan),
        ("403 Forbidden", "ITEM_NOT_ALLOWED", E::Refused),
        ("404 Not Found", "ENDPOINT_NOT_FOUND", E::Other("ENDPOINT_NOT_FOUND".into())),
        ("404 Not Found", "ITEM_NOT_FOUND", E::NotFound),
        ("404 Not Found", "DOWNLOAD_NOT_CACHED", E::NotCached),
        ("409 Conflict", "DOWNLOAD_NOT_CACHED", E::NotCached),
        ("409 Conflict", "DUPLICATE_ITEM", E::Other("DUPLICATE_ITEM".into())),
        ("409 Conflict", "NOT_OWNER", E::NotFound),
        ("422 Unprocessable Entity", "VALIDATION_ERROR", E::Other("VALIDATION_ERROR".into())),
        ("429 Too Many Requests", "RATE_LIMIT_EXCEEDED", limited.clone()),
        ("429 Too Many Requests", "MONTHLY_LIMIT", quota.clone()),
        ("429 Too Many Requests", "COOLDOWN_LIMIT", quota.clone()),
        ("429 Too Many Requests", "ACTIVE_LIMIT", quota.clone()),
        ("429 Too Many Requests", "DOWNLOAD_LIMIT_REACHED", quota.clone()),
        ("429 Too Many Requests", "DAILY_BANDWIDTH_LIMIT_EXCEEDED", quota.clone()),
        ("429 Too Many Requests", "AIRLOCK_LIMIT_REACHED", quota),
        ("500 Internal Server Error", "DATABASE_ERROR", E::Unavailable),
        ("500 Internal Server Error", "DOWNLOAD_SERVER_ERROR", E::Unavailable),
        ("500 Internal Server Error", "DOWNLOAD_METADATA_ERROR", E::Unavailable),
        ("500 Internal Server Error", "STORAGE_ERROR", E::Unavailable),
        ("500 Internal Server Error", "UNKNOWN_ERROR", E::Other("UNKNOWN_ERROR".into())),
        ("503 Service Unavailable", "AUTH_UNAVAILABLE", E::Unavailable),
        ("503 Service Unavailable", "NO_SERVERS_AVAILABLE_ERROR", E::Unavailable),
        ("503 Service Unavailable", "DOWNLOAD_SERVER_OFFLINE", E::Unavailable),
        ("503 Service Unavailable", "LINK_OFFLINE", E::Unavailable),
        ("503 Service Unavailable", "TEMPORARILY_DISABLED", E::Unavailable),
        // A server that puts the key where the code belongs.
        ("400 Bad Request", KEY, E::Source(SourceError::Status(400))),
        ("200 OK", "", E::Source(SourceError::BadResponse)),
    ];
    let logs = logged();
    let mut texts = Vec::new();
    let mut check = |got: TorBoxError, want: &TorBoxError, what: &str| {
        assert_eq!(&got, want, "{what}");
        texts.push(format!("{got} {got:?}"));
    };

    for (status, code, want) in &cases {
        let (status, code) = (*status, *code);
        let (port, _) = serve_requests(move |_| fail(status, code));
        // The one request with the key in its address.
        check(torbox(port).link(Kind::Torrent, 1, 2).await.unwrap_err(), want, code);
    }
    let raw: Vec<(String, E)> = vec![
        (empty("401 Unauthorized", ""), E::BadKey),
        (empty("429 Too Many Requests", "Retry-After: 30\r\n"), limited),
        (answer("502 Bad Gateway", "", "<html>"), SourceError::Status(502).into()),
        (answer("422 Unprocessable Entity", "", r#"{"detail":[{"loc":["query","token"]}]}"#), SourceError::Status(422).into()),
        (ok("<html>"), SourceError::BadResponse.into()),
        (ok(&"x".repeat(300 << 10)), SourceError::TooLarge.into()),
        (empty("302 Found", &format!("Location: http://127.0.0.1:1/x?token={KEY}\r\n")), SourceError::Redirect.into()),
        // Links the player must not get: open line, or TorBox's own address
        // for the item in place of the file server's.
        (data(r#""http://cdn.example.org/a.mkv""#), SourceError::BadResponse.into()),
        (data(&format!(r#""https://api.torbox.app/v1/api/torrents/requestdl?token={KEY}&redirect=true""#)), SourceError::BadResponse.into()),
        (data("null"), SourceError::BadResponse.into()),
    ];
    for (response, want) in raw {
        let what = response.lines().next().unwrap().to_owned();
        let (port, _) = serve_requests(move |_| response.clone());
        check(torbox(port).link(Kind::Torrent, 1, 2).await.unwrap_err(), &want, &what);
    }
    let (port, _) = serve_requests(|_| {
        std::thread::sleep(Duration::from_millis(2500));
        String::new()
    });
    check(torbox(port).link(Kind::Torrent, 1, 2).await.unwrap_err(), &SourceError::Timeout.into(), "zaman aşımı");
    // Nobody listens there.
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    // Windows takes two seconds to say so.
    let patient = Limits { total: Duration::from_secs(10), ..limits() };
    let refused = TorBox::at(&format!("http://127.0.0.1:{port}/"), &Secret::new(KEY), patient).unwrap().link(Kind::Torrent, 1, 2).await.unwrap_err();
    assert!(matches!(refused, E::Source(SourceError::Connect(_))), "{refused:?}");
    texts.push(format!("{refused} {refused:?}"));

    // A success has private parts as well.
    let (port, seen) = serve_requests(holds_pack);
    let r = Resolver::new(torbox(port));
    texts.push(format!("{:?} {:?}", r.api(), r.resolve(&wanted(2)).await));
    for t in &texts {
        assert!(!t.contains(KEY) && !t.contains("cdn-55aa55aa") && !t.contains("refused"), "{t}");
    }

    let logs = String::from_utf8_lossy(&logs.lock().unwrap()).into_owned();
    assert!(logs.contains("127.0.0.1"), "günlük yakalanmıyor");
    assert!(!logs.contains(KEY) && !logs.contains("cdn-55aa55aa") && !logs.contains("Show.S01"));
    // An odd answer is named by endpoint, field and type.
    let odd = |want: &str| assert!(logs.lines().any(|l| l.contains("torrents/requestdl") && l.contains(want)), "{want}");
    odd("not JSON: expected value at line 1 column 1");
    odd("unexpected answer: null");
    odd("data: https address");
    odd("data: address of the file");
    odd("{data: null, detail: string, error: string, success: bool}");
    // Should a raw request ever be logged, the filter takes the key out.
    for request in seen.lock().unwrap().iter() {
        assert!(request.contains(KEY));
        assert!(!redact(request).contains(KEY));
    }
}
