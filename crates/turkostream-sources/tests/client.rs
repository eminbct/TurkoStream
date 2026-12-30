//! The client against a server on this machine.

mod common;

use std::time::Duration;

use turkostream_sources::stremio::{AddonClient, AddonUrl, Limits, SubtitleQuery};
use turkostream_sources::{Secret, SourceError};

use common::{empty, ok, serve};

const KEY: &str = "sk-55aa55aa55aa";

fn addon(port: u16) -> AddonUrl {
    AddonUrl::parse(&format!("http://127.0.0.1:{port}/providers=a,b|torbox={KEY}/manifest.json")).unwrap()
}

fn client() -> AddonClient {
    AddonClient::new(Limits { total: Duration::from_millis(700), body: 4096, redirects: 2, ..Limits::default() }).unwrap()
}

#[tokio::test]
async fn every_resource_uses_the_protocol_path() {
    let (port, seen) = serve(|path| {
        ok(match path {
            p if p.ends_with("/manifest.json") => r#"{"id":"x","name":"X","version":"1.0.0","types":["movie"],"resources":["stream"],"catalogs":[]}"#,
            p if p.contains("/catalog/") => r#"{"metas":[{"id":"tt1254207","type":"movie","name":"A"},{"id":"broken"}]}"#,
            p if p.contains("/meta/") => r#"{"meta":{"id":"tt1254207","type":"movie","name":"A"}}"#,
            p if p.contains("/stream/") => r#"{"streams":[{"url":"https://cdn.example.org/a.mkv"}],"cacheMaxAge":60}"#,
            _ => r#"{"subtitles":[{"id":"1","url":"https://s.example.org/1.srt","lang":"tur"}]}"#,
        })
    });
    let (c, a) = (client(), addon(port));
    assert_eq!(c.manifest(&a).await.unwrap().name, "X");
    assert_eq!(c.catalog(&a, "movie", "top", &[("search", "kış uykusu & x"), ("skip", "")]).await.unwrap().len(), 1);
    assert_eq!(c.meta(&a, "movie", "tt1254207").await.unwrap().unwrap().preview.name, "A");
    assert_eq!(c.streams(&a, "series", "tt0944947:1:2").await.unwrap().streams.len(), 1);
    let q = SubtitleQuery { video_size: Some(42), filename: Some("A b.mkv".into()), video_hash: None };
    assert_eq!(c.subtitles(&a, "movie", "tt1254207", &q).await.unwrap()[0].lang, "tur");
    let base = format!("/providers=a,b|torbox={KEY}");
    let paths: Vec<String> = seen.lock().unwrap().iter().map(|r| r.split(' ').nth(1).unwrap().strip_prefix(&base).unwrap().to_owned()).collect();
    assert_eq!(
        paths,
        [
            "/manifest.json",
            "/catalog/movie/top/search=k%C4%B1%C5%9F%20uykusu%20%26%20x.json",
            "/meta/movie/tt1254207.json",
            "/stream/series/tt0944947%3A1%3A2.json",
            "/subtitles/movie/tt1254207/videoSize=42&filename=A%20b.mkv.json",
        ]
    );
}

#[tokio::test]
async fn failures_are_told_apart_and_hold_no_address() {
    let big = "x".repeat(5000);
    let chunked = format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{big}");
    let (port, _) = serve(move |path| match path.rsplit('/').next().unwrap_or_default() {
        "busy.json" => empty("429 Too Many Requests", "Retry-After: 12\r\n"),
        "down.json" => empty("503 Service Unavailable", ""),
        "gone.json" => empty("404 Not Found", ""),
        "big.json" => ok(&big),
        "endless.json" => chunked.clone(),
        "page.json" => ok("<html>"),
        "list.json" => ok("[]"),
        "nothing.json" => ok(r#"{"streams":null}"#),
        "slow.json" => {
            std::thread::sleep(Duration::from_millis(1200));
            ok("{}")
        }
        _ => ok(r#"{"streams":{}}"#),
    });
    let (c, a) = (client(), addon(port));
    let mut errors = Vec::new();
    for (id, want) in [
        ("busy", SourceError::RateLimited { retry_after: Some(12) }),
        ("down", SourceError::Status(503)),
        ("big", SourceError::TooLarge),
        ("endless", SourceError::TooLarge),
        ("page", SourceError::BadResponse),
        ("list", SourceError::BadResponse),
        ("shape", SourceError::BadResponse),
    ] {
        let e = c.streams(&a, "movie", id).await.unwrap_err();
        assert_eq!(e, want, "{id}");
        errors.push(e);
    }
    assert!(c.streams(&a, "movie", "nothing").await.unwrap().streams.is_empty());
    assert!(c.meta(&a, "movie", "gone").await.unwrap().is_none());
    errors.push(c.streams(&a, "movie", "slow").await.unwrap_err());
    assert_eq!(errors.last(), Some(&SourceError::Timeout));
    // A port nothing listens on.
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let refused = AddonClient::new(Limits::default()).unwrap().manifest(&addon(closed)).await.unwrap_err();
    assert!(matches!(refused, SourceError::Connect(_)), "{refused:?}");
    errors.push(refused);
    for e in errors {
        let seen = format!("{e} {e:?}");
        assert!(!seen.contains(KEY) && !seen.contains("torbox") && !seen.contains("://"), "{seen}");
    }
}

#[tokio::test]
async fn redirects_are_bounded_and_carry_no_referer() {
    let (target, seen) = serve(|path| if path == "/loop" { empty("302 Found", "Location: /loop\r\n") } else { ok(r#"{"streams":[]}"#) });
    let (port, _) = serve(move |path| {
        let to = match path.rsplit('/').next().unwrap_or_default() {
            "moved.json" => format!("http://127.0.0.1:{target}/new"),
            "loop.json" => format!("http://127.0.0.1:{target}/loop"),
            _ => "http://example.org/x".to_owned(),
        };
        empty("302 Found", &format!("Location: {to}\r\n"))
    });
    let (c, a) = (client(), addon(port));
    assert!(c.streams(&a, "movie", "moved").await.is_ok());
    let first = seen.lock().unwrap()[0].to_lowercase();
    assert!(first.contains("get /new ") && !first.contains("referer") && !first.contains(KEY), "{first}");
    assert_eq!(c.streams(&a, "movie", "loop").await.unwrap_err(), SourceError::Redirect);
    assert!(seen.lock().unwrap().len() <= 4);
    // Never followed: plain http to the internet.
    assert_eq!(c.streams(&a, "movie", "out").await.unwrap_err(), SourceError::Redirect);
}

/// Public addons that need no account. Run by hand:
/// `cargo test -p turkostream-sources --test client -- --ignored`
#[tokio::test]
#[ignore = "needs the internet"]
async fn live_public_addons() {
    let c = AddonClient::new(Limits::default()).unwrap();
    let cinemeta = AddonUrl::parse("stremio://v3-cinemeta.strem.io/manifest.json").unwrap();
    let m = c.manifest(&cinemeta).await.unwrap();
    println!("{} {} katalog={}", m.name, m.version, m.catalogs.len());
    assert!(m.serves("meta", "movie", "tt0063350"));
    let found = c.catalog(&cinemeta, "movie", "top", &[("search", "night of the living dead")]).await.unwrap();
    assert!(found.iter().any(|f| f.id == "tt0063350"), "{found:?}");
    let series = c.meta(&cinemeta, "series", "tt0944947").await.unwrap().unwrap();
    assert!(series.videos.iter().any(|v| v.id == "tt0944947:1:2" && v.season == Some(1) && v.episode == Some(2)));
    let subs = AddonUrl::parse("https://opensubtitles-v3.strem.io").unwrap();
    let m = c.manifest(&subs).await.unwrap();
    println!("{} {}", m.name, m.version);
    assert!(m.serves("subtitles", "movie", "tt0063350"));
    let list = c.subtitles(&subs, "movie", "tt0063350", &SubtitleQuery::default()).await.unwrap();
    println!("altyazı={}", list.len());
    assert!(!list.is_empty());
}

#[tokio::test]
async fn a_link_is_followed_to_the_file_with_one_request() {
    let (cdn, at_cdn) = serve(|_| "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/7000000000\r\nContent-Length: 1\r\nConnection: close\r\n\r\nx".into());
    let (port, seen) = serve(move |path| match path.rsplit('/').next().unwrap_or_default() {
        "film" => empty("302 Found", &format!("Location: http://127.0.0.1:{cdn}/f.mkv?e=1\r\n")),
        "wait" => empty("302 Found", "Location: /static/downloading.mp4\r\n"),
        "gone" => empty("410 Gone", ""),
        _ => ok("clip"),
    });
    let c = client();
    let link = |name: &str| Secret::new(format!("http://127.0.0.1:{port}/{KEY}/{name}"));
    let headers = [("Authorization".to_owned(), Secret::new("Bearer x1")), ("X-Client".to_owned(), Secret::new("a"))];
    let o = c.open(&link("film"), &headers).await.unwrap();
    assert_eq!(o.url.expose(), format!("http://127.0.0.1:{cdn}/f.mkv?e=1"));
    assert!(o.seekable && o.moved);
    assert!(!format!("{o:?}").contains("f.mkv"));
    assert_eq!((seen.lock().unwrap().len(), at_cdn.lock().unwrap().len()), (1, 1));
    let first = seen.lock().unwrap()[0].to_ascii_lowercase();
    let second = at_cdn.lock().unwrap()[0].to_ascii_lowercase();
    assert!(first.contains("range: bytes=0-0") && first.contains("bearer x1"));
    assert!(second.contains("x-client: a") && !second.contains("bearer") && !second.contains("referer"));

    assert_eq!(c.open(&link("wait"), &[]).await.unwrap_err(), SourceError::Placeholder);
    assert_eq!(c.open(&link("gone"), &[]).await.unwrap_err(), SourceError::Status(410));
    let plain = c.open(&link("static/a.mp4"), &[]).await.unwrap();
    assert!(!plain.seekable && !plain.moved);
}
