//! Answers written by hand after the documented shape of the six addons
//! TurkoStream targets. No network.

use serde_json::{json, Value};
use turkostream_sources::stremio::{AddonUrl, Cache, Manifest, Meta, Origin, Streams};
use turkostream_sources::SourceError;

const HASH: &str = "AABBCCDDEEFF00112233445566778899AABBCCDD";

fn at(url: &str) -> AddonUrl {
    AddonUrl::parse(url).unwrap()
}

fn streams(url: &str, v: Value) -> Streams {
    Streams::read(&v, &at(url))
}

#[test]
fn cinemeta_manifest_and_series() {
    let a = at("https://v3-cinemeta.strem.io/manifest.json");
    let m = Manifest::read(
        &json!({
            "id": "com.linvo.cinemeta", "version": "3.0.14", "name": "Cinemeta", "description": "The official addon",
            "resources": ["catalog", "meta", "addon_catalog"], "types": ["movie", "series"], "idPrefixes": ["tt"],
            "catalogs": [
                { "type": "movie", "id": "top", "name": "Popular", "genres": ["Action"],
                  "extra": [{ "name": "genre", "options": ["Action"] }, { "name": "search" }, { "name": "skip" }],
                  "extraSupported": ["search", "genre", "skip"] },
                { "type": "movie", "id": "year", "genres": ["2026"], "extraSupported": ["genre", "skip"], "extraRequired": ["genre"] },
                { "type": "series", "id": "find", "extra": [{ "name": "search", "isRequired": true }] },
                { "id": "no type" }, null
            ],
            "behaviorHints": { "newEpisodeNotifications": true }
        }),
        &a,
    )
    .unwrap();
    assert!(m.serves("meta", "series", "tt0944947") && !m.serves("meta", "series", "kitsu:1") && !m.serves("stream", "movie", "tt1"));
    assert!(m.serves("catalog", "movie", "top") && !m.serves("catalog", "series", "top"));
    assert_eq!(m.catalogs.len(), 3);
    let [top, year, find] = [&m.catalogs[0], &m.catalogs[1], &m.catalogs[2]];
    assert!(top.browsable() && top.searchable() && top.extra.len() == 3);
    assert!(!year.browsable() && !year.searchable() && year.extra[0].options == ["2026"] && year.name == "year");
    assert!(!find.browsable() && find.searchable());

    let meta = Meta::read(
        &json!({
            "id": "tt0944947", "type": "series", "name": "Game of Thrones", "releaseInfo": "2011–2019", "imdbRating": "9.2",
            "poster": "https://images.metahub.space/poster/small/tt0944947/img", "logo": null, "genres": ["Drama"], "runtime": "57 min",
            "videos": [
                { "id": "tt0944947:1:2", "name": "The Kingsroad", "season": 1, "number": 2, "episode": 2, "firstAired": "2011-04-25T01:00:00.000Z" },
                { "id": "tt0944947:0:1", "title": "Special", "season": 0, "episode": "1", "streams": [{ "url": "https://cdn.example.org/a.mp4" }] },
                { "name": "no id" }
            ]
        }),
        &a,
    )
    .unwrap();
    assert_eq!((meta.preview.year, meta.preview.logo, meta.videos.len()), (Some(2011), None, 2));
    assert_eq!((meta.videos[0].title.as_str(), meta.videos[0].season, meta.videos[0].episode), ("The Kingsroad", Some(1), Some(2)));
    assert!(meta.videos[0].streams.is_none() && meta.videos[1].streams.as_ref().unwrap().streams.len() == 1);
}

#[test]
fn manifest_resource_rules() {
    let a = at("https://a.example.org");
    let read = |resources: Value, prefixes: Value| Manifest::read(&json!({ "id": "x", "name": "X", "version": 1, "types": ["movie"], "resources": resources, "idPrefixes": prefixes }), &a).unwrap();
    // The long form does not inherit the manifest's prefixes.
    let m = read(json!([{ "name": "stream", "types": ["series"] }, "subtitles"]), json!(["tt"]));
    assert!(m.serves("stream", "series", "kitsu:1:1") && !m.serves("stream", "movie", "tt1"));
    assert!(m.serves("subtitles", "movie", "tt1") && !m.serves("subtitles", "movie", "kitsu:1"));
    for open in [json!(null), json!([])] {
        assert!(read(json!(["stream"]), open).serves("stream", "movie", "anything"));
    }
    for bad in [json!([]), json!({ "id": "x", "name": "X" }), json!({ "err": "no" }), json!("text")] {
        assert_eq!(Manifest::read(&bad, &a), Err(SourceError::BadResponse));
    }
}

#[test]
fn torrentio_debrid_and_plain() {
    let s = streams(
        "https://torrentio.strem.fun/providers=yts,eztv|torbox=key-12345678/manifest.json",
        json!([
            { "name": "[TB+] Torrentio\n4k DV | HDR", "title": "Film.2024.2160p.mkv\n👤 12 💾 20 GB ⚙️ YTS",
              "url": "https://torrentio.strem.fun/resolve/torbox/key-12345678/aabb/null/0/Film.mkv",
              "behaviorHints": { "bingeGroup": "torrentio|4k", "filename": "Film.2024.2160p.mkv", "videoSize": 21474836480u64 } },
            { "name": "[TB download] Torrentio\n1080p", "title": "x", "url": "https://torrentio.strem.fun/resolve/torbox/k/b/null/1/x.mkv" },
            { "name": "Torrentio\nTB error", "title": "Invalid TorBox ApiKey/Token!", "url": "https://torrentio.strem.fun/videos/failed_access_v2.mp4" },
            { "name": "Torrentio\n1080p", "title": "y", "infoHash": HASH, "fileIdx": 0, "sources": ["tracker:udp://t.example.org:80", "dht:x"] },
            { "name": "Torrentio\n720p", "title": "z", "infoHash": "short" }
        ]),
    );
    assert_eq!((s.streams.len(), s.notices.len(), s.skipped), (3, 1, 1));
    assert_eq!(s.streams.iter().map(|x| x.cache).collect::<Vec<_>>(), [Cache::Ready, Cache::Missing, Cache::Unknown]);
    assert!(s.streams[0].description.contains("👤 12"));
    assert_eq!(s.streams[0].hints.video_size, Some(21_474_836_480));
    let Origin::Torrent { info_hash, file_idx, sources } = &s.streams[2].origin else { panic!() };
    assert_eq!((info_hash.as_str(), *file_idx, sources.len()), (HASH.to_lowercase().as_str(), Some(0), 2));
    assert!(s.notices[0].text.contains("Invalid TorBox"));
}

#[test]
fn comet_rows_and_notices() {
    let s = streams(
        "https://comet.example.org/eyJkZWJyaWQiOiJ0b3Jib3gifQ==/manifest.json",
        json!([
            { "name": "[TB⚡] Comet 2160p", "description": "📄 A.mkv", "url": "https://comet.example.org/eyJk/playback/aa/0/1/1/2" },
            { "name": "[TB⬇️] Comet 1080p", "description": "📄 B.mkv", "url": "https://comet.example.org/eyJk/playback/bb/0/1/1/2" },
            { "name": "[P2P🧲] Comet 720p", "description": "C", "infoHash": HASH, "fileIdx": 3 },
            { "name": "[TB🔄] Comet Sync", "description": "Sync debrid account library now.", "url": "https://comet.example.org/eyJk/debrid-sync/0" },
            { "name": "[⚠️] Comet", "description": "Unable to get metadata.", "url": "https://comet.feels.legal" },
            { "name": "[🔄] Comet", "description": "Scraping in progress", "url": "https://comet.feels.legal" }
        ]),
    );
    assert_eq!((s.streams.len(), s.notices.len(), s.skipped), (3, 3, 0));
    assert_eq!(s.streams.iter().map(|x| x.cache).collect::<Vec<_>>(), [Cache::Ready, Cache::Missing, Cache::Unknown]);
}

#[test]
fn mediafusion_rows_and_headers() {
    let s = streams(
        "https://mediafusion.example.org/D-abcdef/manifest.json",
        json!([
            { "name": "MediaFusion 🧲 TB ⚡️ 4K", "description": "🎨 HDR10", "url": "https://mediafusion.example.org/playback/x",
              "behaviorHints": { "notWebReady": true, "filename": "dir/Show.S01E02.mkv", "videoSize": "123",
                "proxyHeaders": { "request": { "User-Agent": "X/1", "Authorization": "Bearer abc", "Host": "evil", "Range": "bytes=0-", "Bad\nName": "v", "X-Split": "a\r\nB: c", "X-Num": 5 },
                                  "response": { "Content-Type": "video/mp4" } } } },
            { "name": "MediaFusion TB ⏳ 1080p", "url": "https://mediafusion.example.org/playback/y" },
            { "name": "MediaFusion", "description": "Invalid configuration", "url": "https://mediafusion.example.org/static/exceptions/invalid_config.mp4" }
        ]),
    );
    assert_eq!((s.streams.len(), s.notices.len()), (2, 1));
    assert_eq!((s.streams[0].cache, s.streams[1].cache), (Cache::Ready, Cache::Missing));
    let h = &s.streams[0].hints;
    assert_eq!((h.filename.as_deref(), h.video_size, h.not_web_ready), (Some("Show.S01E02.mkv"), Some(123), true));
    let mut names: Vec<_> = h.request_headers.iter().map(|(k, _)| k.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["Authorization", "User-Agent"]);
    assert_eq!(h.response_headers[0].1.expose(), "video/mp4");
}

#[test]
fn aiostreams_with_and_without_stream_data() {
    let s = streams(
        "https://aio.example.org/stremio/0b1c2d3e-0000-4000-8000-000000000001/ENCRYPTEDPASSWORD1/manifest.json",
        json!([
            { "name": "⚡ custom", "description": "d", "url": "https://aio.example.org/api/v1/debrid/playback/e30/a/b/f.mkv" },
            { "name": "custom", "url": "https://aio.example.org/p/1", "streamData": { "type": "debrid", "service": { "id": "torbox", "cached": false } } },
            { "name": "⏳ template", "url": "https://aio.example.org/p/2", "streamData": { "type": "debrid", "service": { "id": "torbox", "cached": true } } },
            { "name": "[❌] Comet", "description": "HTTP 500", "externalUrl": "https://github.com/Viren070/AIOStreams", "streamData": { "type": "error" } },
            { "name": "📊 Stats", "description": "12 streams", "externalUrl": "https://github.com/Viren070/AIOStreams", "streamData": { "type": "statistic" } },
            { "name": "yt", "ytId": "abc" }, { "name": "web", "externalUrl": "https://x.example.org/a" },
            { "name": "nzb", "nzbUrl": "https://n.example.org/a.nzb", "servers": ["nntps://u:p@n.example.org:563/4"] },
            { "name": "local", "url": "http://127.0.0.1:11470/x" }, { "name": "odd", "url": "javascript:alert(1)" }, null, 7
        ]),
    );
    assert_eq!((s.streams.len(), s.notices.len(), s.skipped), (3, 2, 7));
    assert_eq!(s.streams.iter().map(|x| x.cache).collect::<Vec<_>>(), [Cache::Ready, Cache::Missing, Cache::Ready]);
}

#[test]
fn magnet_links_are_torrents() {
    let s = streams("https://a.example.org", json!([{ "url": format!("magnet:?xt=urn:btih:{HASH}&dn=x&tr=udp%3A%2F%2Ft.example.org%3A80") }, { "url": "magnet:?dn=x" }]));
    assert_eq!((s.streams.len(), s.skipped), (1, 1));
    let Origin::Torrent { sources, .. } = &s.streams[0].origin else { panic!() };
    assert_eq!(sources[0].expose(), "tracker:udp://t.example.org:80");
}

/// Everything an addon answer turns into may be logged with `{:?}`, stored or
/// shown; none of it may give the address, a link or a header value away.
#[test]
fn keys_do_not_survive_in_anything_visible() {
    const KEY: &str = "sk-55aa55aa55aa";
    let a = at(&format!("https://user:{KEY}@t.example.org/providers=yts,eztv|torbox={KEY}/manifest.json?token={KEY}"));
    let m = Manifest::read(
        &json!({
            "id": "x", "version": KEY, "name": format!("X {KEY}"), "description": format!("open https://t.example.org/a,b|torbox={KEY}/configure now"),
            "logo": format!("https://t.example.org/{KEY}/logo.png"), "types": ["movie"], "resources": ["stream"],
            "catalogs": [{ "type": "movie", "id": "c", "name": format!("C {KEY}") }]
        }),
        &a,
    )
    .unwrap();
    let s = Streams::read(
        &json!([
            { "name": format!("X {KEY}"), "description": format!("see stremio://t.example.org/{KEY}/x"), "url": format!("https://t.example.org/resolve/{KEY}/a.mkv"),
              "subtitles": [{ "id": "1", "lang": "tur", "url": format!("https://t.example.org/{KEY}.srt") }],
              "behaviorHints": { "proxyHeaders": { "request": { "Authorization": KEY } } } },
            { "infoHash": HASH, "sources": [format!("tracker:https://t.example.org/{KEY}/announce")] },
            { "name": "[❌] X", "description": format!("GET https://t.example.org/{KEY} failed") }
        ]),
        &a,
    );
    assert_eq!((s.streams.len(), s.notices.len(), s.streams[0].subtitles.len()), (2, 1, 1));
    let seen = format!("{a:?} {} {m:?} {} {s:?} {:?}", a.host(), serde_json::to_string(&m).unwrap(), a.manifest_address());
    assert!(!seen.contains(KEY), "{seen}");
    assert!(a.manifest_address().expose().contains(KEY));
}
