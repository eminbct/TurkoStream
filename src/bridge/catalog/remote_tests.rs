use super::*;
use crate::bridge::catalog::{episodes, open_first, open_link, query_for, source_choice, sources, spec_of, sub_hint, sync_ids, watch_item, Detail, Item, NOT_CACHED};
use crate::bridge::subtitle::SubHint;
use crate::services::fusion::{loopback, HttpCtx};

#[path = "../../../crates/turkostream-sources/tests/common/mod.rs"]
mod http;
use http::{empty, ok, path, serve_requests};

const CONFIG: &str = "cfg-9f8e7d6c5b4a39281706";
const TB_KEY: &str = "tb-key-0123456789abcdef";
const HELD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const ABSENT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const FILES: &str = r#"[{"id":5,"name":"Film/Film.2024.1080p.mkv","short_name":"Film.2024.1080p.mkv","size":70,"mimetype":"video/x-matroska","opensubtitles_hash":"0123456789abcdef"}]"#;
const ADDON_HASH: &str = "8e245d9679d31e12";

type Seen = Arc<Mutex<Vec<String>>>;

fn count(seen: &Seen, part: &str) -> usize {
    seen.lock().unwrap().iter().filter(|r| path(r).contains(part)).count()
}

/// One server that is an addon, the addon's file server and TorBox.
fn world() -> (Seen, String) {
    let port = Arc::new(std::sync::OnceLock::new());
    let me = port.clone();
    let (p, seen) = serve_requests(move |r| {
        let base = format!("http://127.0.0.1:{}", me.get().unwrap());
        let data = |v: &str| ok(&format!(r#"{{"success":true,"error":null,"detail":"ok","data":{v}}}"#));
        let p = path(r);
        if p.ends_with("/manifest.json") {
            return ok(r#"{"id":"t.addon","version":"1.0.0","name":"Deneme","resources":["stream","meta"],"types":["movie","series"],"idPrefixes":["tt"],"catalogs":[]}"#);
        }
        if p.contains("/meta/series/") {
            return ok(r#"{"meta":{"id":"tt0944947","type":"series","name":"Game of Thrones","releaseInfo":"2011-2019","videos":[
                {"id":"tt0944947:0:1","title":"Özel","season":0,"episode":1},{"id":"tt0944947:3:9","title":"The Rains of Castamere","season":3,"episode":9}]}}"#);
        }
        if p.contains("/stream/") {
            return ok(&format!(
                r#"{{"streams":[
                {{"name":"Deneme 1080p","url":"{base}/play/{CONFIG}/gone","behaviorHints":{{"filename":"Film.2024.1080p.REMUX.mkv"}}}},
                {{"name":"Deneme 2160p HDR","url":"{base}/play/{CONFIG}/film","behaviorHints":{{"filename":"Film.2024.2160p.WEB-DL.HDR.mkv","videoSize":13314398618,"videoHash":"{ADDON_HASH}"}}}},
                {{"name":"Torrent 1080p","infoHash":"{HELD}","fileIdx":0,"behaviorHints":{{"filename":"Film.2024.1080p.mkv","videoSize":71,"videoHash":"{ADDON_HASH}"}}}},
                {{"name":"Torrent 720p","infoHash":"{ABSENT}","fileIdx":0,"behaviorHints":{{"filename":"Film.2024.720p.mkv"}}}}]}}"#
            ));
        }
        match p.trim_start_matches("/v1/api/").split('?').next().unwrap() {
            "user/me" => data(r#"{"id":1,"plan":2,"email":"x@example.org"}"#),
            "torrents/checkcached" => data(&format!(r#"[{{"name":"Film","size":70,"hash":"{HELD}","files":{FILES}}}]"#)),
            "torrents/createtorrent" => data(&format!(r#"{{"hash":"{HELD}","torrent_id":7,"details":{{"id":7,"hash":"{HELD}","name":"Film","download_present":true,"files":{FILES}}}}}"#)),
            "torrents/requestdl" => data(&format!("\"{base}/cdn/file.mkv?token={TB_KEY}\"")),
            _ if p.ends_with("/film") => "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/700\r\nContent-Length: 1\r\nConnection: close\r\n\r\nx".into(),
            _ => empty("410 Gone", ""),
        }
    });
    port.set(p).unwrap();
    (seen, format!("http://127.0.0.1:{p}"))
}

async fn ready() -> (Arc<Remote>, Seen, String) {
    let (seen, base) = world();
    let me = Arc::new(Remote::new(Database::in_memory().unwrap()));
    assert_eq!(me.add_addon(&format!("{base}/{CONFIG}/manifest.json")).await.unwrap(), "Deneme");
    let key = Secret::new(TB_KEY);
    me.connect(&key, TorBox::at(&format!("{base}/"), &key, Limits::default()).unwrap()).await.unwrap();
    (me, seen, base)
}

async fn links(me: &Arc<Remote>) -> Vec<Value> {
    let v = me.clone().stremio_links("stremio:movie:tt0111161", None, false, Arc::default()).await.unwrap();
    v["links"].as_array().unwrap().clone()
}

fn named<'a>(l: &'a mut [Value], name: &str) -> &'a mut Value {
    l.iter_mut().find(|l| l["name"].as_str().unwrap().contains(name)).unwrap()
}

/// OpenSubtitles v3 sends every language it has; the player would download all.
#[test]
fn only_the_languages_in_use_are_downloaded() {
    let list = |langs: &[&str]| -> Vec<Subtitle> {
        langs.iter().enumerate().map(|(i, l)| Subtitle { id: i.to_string(), url: Secret::new(format!("https://s.example/{i}")), lang: (*l).to_owned(), label: None }).collect()
    };
    let kept = |list: &[Subtitle], langs: &[String]| -> Vec<String> {
        let found = Found::default();
        add_subs(&found, list, langs);
        found.answer()["subtitles"].as_array().unwrap().iter().map(|s| s["lang"].as_str().unwrap().to_owned()).collect()
    };
    let me = Remote::new(Database::in_memory().unwrap());
    let all = list(&["ron", "tur", "spa", "eng", "Turkish", "pob"]);
    assert_eq!(kept(&all, &me.sub_langs()), ["tur", "eng", "Turkish"]);

    let app = Arc::new(AppState::default());
    app.with(|s, _| { s.preferred_subtitle_lang = "spa".into(); s.remembered_sub_lang = "off".into(); }).unwrap();
    me.follow(&app);
    assert_eq!(kept(&all, &me.sub_langs()), ["tur", "spa", "eng", "Turkish"]);

    assert_eq!(kept(&list(&["tur"; 9]), &me.sub_langs()).len(), SUBS_PER_LANGUAGE);
    assert_eq!(kept(&list(&["ron", "pol", "ron"]), &me.sub_langs()), ["ron", "ron"], "çeviri için ilk dil");
    assert!(kept(&[], &me.sub_langs()).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listing_and_ranking_never_open_a_source() {
    let (me, seen, base) = ready().await;
    let l = links(&me).await;
    assert_eq!(l.len(), 4);
    assert!(l.iter().all(|l| l["rank"] == 0));
    assert_eq!((count(&seen, "/play/"), count(&seen, "createtorrent"), count(&seen, "requestdl")), (0, 0, 0));
    assert_eq!(count(&seen, "checkcached"), 1, "bütün liste için tek istek");

    // What goes to the caches and the interface names no address and no key.
    let text = serde_json::to_string(&l).unwrap();
    assert!(!text.contains(CONFIG) && !text.contains(TB_KEY) && !text.contains(&base) && !text.contains(HELD), "{text}");

    // Even with a real address filled in, none of the checks touches it.
    let open: Vec<Value> = l.iter().cloned().map(|mut l| { l["url"] = format!("{base}/probe.mkv").into(); l }).collect();
    let app = Arc::new(crate::state::AppState::default());
    let d = Detail { title: "Film".into(), ..Default::default() };
    source_choice::ask_rest(&open, 9).await;
    assert_eq!(source_choice::faster(&open, &[0, 1, 2, 3], 0.0).await, None);
    for preload in [false, true] {
        let best = source_choice::prepare(&app, &d, 0, &open, preload, || true).await.unwrap();
        assert!(!sources::not_cached(&open[best]));
    }
    assert_eq!(count(&seen, "/probe"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_is_not_cached_starts_nothing() {
    let (me, seen, _) = ready().await;
    let mut l = links(&me).await;
    let app = Arc::new(crate::state::AppState::default());
    let d = Detail { title: "Film".into(), ..Default::default() };
    let labels = vec![None; l.len()];
    let order = source_choice::ranked(&app, &d, 0, &l, &labels);
    assert_eq!(order.len(), 3);
    assert!(order.iter().all(|&i| !sources::not_cached(&l[i])));
    let rows = sources::order(&l, &labels, &[false; 4], &[None; 4]);
    assert!(sources::not_cached(&l[rows[3].idx]) && rows[3].header == "Önbellekte yok");

    let before = seen.lock().unwrap().len();
    let absent = named(&mut l, "720p");
    assert!(sources::not_cached(absent) && !sources::is_cached(absent));
    assert_eq!(open_link(&me, absent, false).await.unwrap_err().text, NOT_CACHED);
    let mut only = vec![absent.clone()];
    assert_eq!(open_first(&me, &mut only, &mut Vec::new(), &mut [false], || true).await.as_deref(), Some(NOT_CACHED));
    assert_eq!(seen.lock().unwrap().len(), before, "tek istek bile gitmez");
}

/// Nothing that could start: the waiting screen must still be cleared and the
/// reason told, so the playback goes on past the race for a starter.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_list_without_a_starter_does_not_end_the_playback() {
    let (me, _, _) = ready().await;
    let mut all = links(&me).await;
    let mut only = vec![named(&mut all, "720p").clone()];
    let app = Arc::new(crate::state::AppState::default());
    let d = Detail { title: "Film".into(), ..Default::default() };
    assert_eq!(source_choice::prepare(&app, &d, 0, &only, false, || true).await, None);
    assert!(source_choice::went_on(&app, &d, 0, &only, || true, || false).await);
    assert!(source_choice::went_on(&app, &d, 0, &[], || true, || false).await);
    let why = open_first(&me, &mut only, &mut Vec::new(), &mut [false], || true).await;
    assert_eq!(why.as_deref(), Some(NOT_CACHED));
    // Another title was opened: still on to the clearing. Cancelled: the end.
    assert!(source_choice::went_on(&app, &d, 0, &only, || false, || false).await);
    assert!(!source_choice::went_on(&app, &d, 0, &only, || false, || true).await);
}

/// TorBox that answers only while `open`.
fn slow_torbox() -> (Arc<std::sync::atomic::AtomicBool>, Seen, String) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let open = Arc::new(AtomicBool::new(true));
    let gate = open.clone();
    let (port, seen) = serve_requests(move |r| {
        while !gate.load(Ordering::SeqCst) { std::thread::sleep(Duration::from_millis(5)); }
        let data = |v: &str| ok(&format!(r#"{{"success":true,"error":null,"detail":"ok","data":{v}}}"#));
        if path(r).contains("user/me") { return data(r#"{"id":1,"plan":2}"#); }
        if path(r).contains("torrents/mylist") { return data(&format!(r#"[{{"id":7,"hash":"{HELD}","name":"Film","download_present":true,"files":{FILES}}}]"#)); }
        data("[]")
    });
    (open, seen, format!("http://127.0.0.1:{port}/"))
}

async fn asked(seen: &Seen, part: &str, n: usize) {
    for _ in 0..1000 {
        if count(seen, part) >= n { return; }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("{part} was not asked {n} times");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_account_removed_or_chosen_while_a_sync_checks_its_key_stays_so() {
    use std::sync::atomic::Ordering;
    let (open, seen, base) = slow_torbox();
    let me = Arc::new(Remote::new(Database::in_memory().unwrap()));
    let own = |key: &str| { let key = Secret::new(key); let api = TorBox::at(&base, &key, Limits::default()).unwrap(); (key, api) };
    let from_sync = |key: &str, at: u64| { let (me, (key, api)) = (me.clone(), own(key)); tokio::spawn(async move { me.connect_if(&key, api, at).await }) };
    let stored = || me.torbox_key().unwrap().map(|k| k.expose().to_owned());

    // Removed while the key of the sync is being checked.
    open.store(false, Ordering::SeqCst);
    let sync = from_sync("sync-key-1", me.torbox_seen().1);
    asked(&seen, "user/me", 1).await;
    me.disconnect_torbox().unwrap();
    open.store(true, Ordering::SeqCst);
    assert_eq!(sync.await.unwrap(), Ok(false));
    assert!(stored().is_none() && me.resolver().is_none() && me.st().account.is_none());

    // The user's own key wins, whichever is answered first.
    let at = me.torbox_seen().1;
    let (key, api) = own("user-key-1");
    me.connect(&key, api).await.unwrap();
    assert_eq!(from_sync("sync-key-2", at).await.unwrap(), Ok(false));
    assert_eq!(stored().as_deref(), Some("user-key-1"));

    // Undisturbed, the sync connects.
    assert_eq!(from_sync("sync-key-3", me.torbox_seen().1).await.unwrap(), Ok(true));
    assert_eq!(stored().as_deref(), Some("sync-key-3"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_library_of_an_account_that_is_gone_is_not_kept() {
    use std::sync::atomic::Ordering;
    let (open, seen, base) = slow_torbox();
    let me = Arc::new(Remote::new(Database::in_memory().unwrap()));
    let own = |key: &str| { let key = Secret::new(key); let api = TorBox::at(&base, &key, Limits::default()).unwrap(); (key, api) };
    let (key, api) = own("first-key");
    me.connect(&key, api).await.unwrap();
    assert_eq!(me.library().await.unwrap().len(), 1);
    assert!(me.st().library.is_some());

    for removed in [true, false] {
        me.st().library = None;
        let before = count(&seen, "torrents/mylist");
        open.store(false, Ordering::SeqCst);
        let list = tokio::spawn({ let me = me.clone(); async move { me.library().await } });
        asked(&seen, "torrents/mylist", before + 1).await;
        if removed {
            me.disconnect_torbox().unwrap();
            open.store(true, Ordering::SeqCst);
        } else {
            // Another account in its place before the old list arrives.
            let other = Arc::new(Resolver::new(own("third-key").1));
            me.st().resolver = Some(other);
            open.store(true, Ordering::SeqCst);
        }
        assert!(list.await.unwrap().is_err());
        assert!(me.st().library.is_none());
        let (key, api) = own("second-key");
        me.connect(&key, api).await.unwrap();
    }
    assert_eq!(me.library().await.unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_chosen_source_is_opened_and_the_next_one_when_it_fails() {
    let (me, seen, base) = ready().await;
    let mut l = links(&me).await;
    let at = |l: &[Value], n: &str| l.iter().position(|l| l["name"].as_str().unwrap().contains(n)).unwrap();
    let (gone, film) = (at(&l, "REMUX"), at(&l, "2160p"));

    let (mut order, mut failed) = (vec![film, gone], vec![false; l.len()]);
    assert_eq!(open_first(&me, &mut l, &mut order, &mut failed, || true).await, None);
    assert_eq!((order[0], l[film]["url"].as_str().unwrap()), (film, format!("{base}/play/{CONFIG}/film").as_str()));
    assert_eq!((count(&seen, "/play/"), count(&seen, "createtorrent")), (1, 0));

    let mut l = links(&me).await;
    let mut order = vec![gone, film];
    assert_eq!(open_first(&me, &mut l, &mut order, &mut failed, || true).await, None);
    assert!(failed[gone] && order == [film]);
    assert_eq!(count(&seen, "/play/"), 3);

    // A torrent goes through TorBox; a refused address is asked for again
    // without adding the torrent a second time.
    let held = named(&mut l, "Film.2024.1080p.mkv");
    assert!(sources::is_cached(held));
    open_link(&me, held, false).await.map_err(|e| e.text).unwrap();
    assert_eq!(held["url"], format!("{base}/cdn/file.mkv?token={TB_KEY}"));
    open_link(&me, held, true).await.map_err(|e| e.text).unwrap();
    assert_eq!((count(&seen, "createtorrent"), count(&seen, "requestdl")), (1, 2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_order_of_the_addons_is_kept_and_followed() {
    let (me, _, _) = ready().await;
    let (_, second) = world();
    me.add_addon(&format!("{second}/{CONFIG}/manifest.json")).await.unwrap();
    let ids = |me: &Remote| me.addon_rows().into_iter().map(|a| a.id).collect::<Vec<_>>();
    let [a, b] = <[String; 2]>::try_from(ids(&me)).unwrap();
    me.place_addon(&b, 0).unwrap();
    assert_eq!(ids(&me), [b.clone(), a.clone()]);
    assert_eq!(ids(&Remote::new(me.db.clone())), [b.clone(), a.clone()], "yeniden açılışta da");
    // Out of range or in place: nothing changes.
    me.place_addon(&b, 2).unwrap();
    me.place_addon(&b, 0).unwrap();
    me.move_addon(&b, false).unwrap();
    assert_eq!(ids(&me), [b.clone(), a.clone()]);
    me.move_addon(&b, true).unwrap();
    assert_eq!(ids(&me), [a, b]);
    let ranks: HashSet<u64> = links(&me).await.iter().filter_map(|l| l["rank"].as_u64()).collect();
    assert_eq!(ranks, HashSet::from([0, 1]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn addons_and_the_account_can_be_changed_and_removed() {
    let (me, _, base) = ready().await;
    let row = me.addon_rows().remove(0);
    assert_eq!((row.name.as_str(), row.host.starts_with("127.0.0.1"), row.enabled), ("Deneme", true, true));
    assert!(!format!("{row:?}").contains(CONFIG));
    assert!(me.torbox_status().0 && !me.torbox_status().1.contains('@') && !me.torbox_status().1.contains(TB_KEY));

    // Read back from the database: a restart finds both.
    let again = Remote::new(me.db.clone());
    assert_eq!(again.provs().len(), 2);
    // The same address again is a refresh, not a second row.
    me.add_addon(&format!("{base}/{CONFIG}/manifest.json")).await.unwrap();
    me.add_addon(&format!("{base}/other-config-1234567/manifest.json")).await.unwrap();
    let ids = || me.addon_rows().into_iter().map(|r| r.id).collect::<Vec<_>>();
    let before = ids();
    assert_eq!(before.len(), 2);
    me.move_addon(&before[1], false).unwrap();
    assert_eq!(ids(), [before[1].clone(), before[0].clone()]);

    me.enable_addon(&before[0], false).unwrap();
    me.remove_addon(&before[1]).unwrap();
    assert!(me.active().is_empty() && me.addon_rows().len() == 1);
    me.disconnect_torbox().unwrap();
    assert!(!Remote::new(me.db.clone()).torbox_status().0);
}

#[test]
fn a_poster_with_a_key_is_never_kept() {
    let base = AddonUrl::parse(&format!("https://meta.example.org/{CONFIG}/manifest.json")).unwrap();
    let of = |u: &str| art(&base, "tt0111161", "poster", Some(u));
    let public = "https://images.metahub.space/poster/medium/tt0111161/img";
    for keyed in [
        "https://api.ratingposterdb.com/abc/imdb/poster-default/tt0111161.jpg",
        "https://posters.example.org/t0-free-xyz/imdb/tt0111161.jpg",
        "https://posters.example.org/9f8e7d6c5b4a/imdb/tt0111161.jpg",
        "https://posters.example.org/p.jpg?api_key=1",
        &format!("https://meta.example.org/{CONFIG}/poster/tt0111161.jpg"),
    ] {
        assert_eq!(of(keyed), public, "{keyed}");
    }
    for plain in [public, "https://image.tmdb.org/t/p/w500/9cqNxx0GxF0bflZmeSMuL5tnGzr.jpg", "https://m.media-amazon.com/images/M/MV5BNDE3ODcxYzMtY2YzZC00.jpg"] {
        assert_eq!(of(plain), plain);
    }
    // The last gate before the watch history, for every provider.
    let it = Item { poster: "https://p.example.org/x.jpg?token=abc".into(), ..Default::default() };
    assert_eq!(watch_item(&it, "F", "").poster_url, None);
}

#[test]
fn a_series_is_not_left_behind_the_films() {
    let list = |kind: &str, names: &[&str]| -> Vec<Value> {
        names.iter().map(|n| json!({ "url": format!("stremio:{kind}:{n}"), "name": n })).collect()
    };
    let names = |lists, query: &str| -> Vec<String> {
        super::in_turn(lists, query).iter().map(|v| v["url"].as_str().unwrap().trim_start_matches("stremio:").to_owned()).collect()
    };
    let films = list("movie", &["Game of Thrones: The Last Watch", "Purge of Kingdoms", "Game of Thrones: The Story So Far"]);
    let series = list("series", &["Game of Thrones", "House of the Dragon"]);
    assert_eq!(
        names(vec![films, series.clone()], "game of  thrones"),
        [
            "series:Game of Thrones",
            "movie:Game of Thrones: The Last Watch",
            "movie:Purge of Kingdoms",
            "series:House of the Dragon",
            "movie:Game of Thrones: The Story So Far",
        ]
    );
    // The same title from a second addon is shown once; a film and a series
    // with the same id are two titles.
    assert_eq!(names(vec![series.clone(), series], "x").len(), 2);
    assert_eq!(names(vec![list("movie", &["tt1"]), list("series", &["tt1"])], "x").len(), 2);
    assert!(names(vec![vec![], vec![]], "x").is_empty());
}

/// A detail page as `open_detail` keeps it, from the answer to `load`.
fn shown(v: &Value) -> Detail {
    let title = v["name"].as_str().unwrap().to_owned();
    let canon = media_id::parse_title(&title);
    let eps = episodes::parse(v);
    let year = v["year"].as_i64().and_then(|y| i32::try_from(y).ok()).or(canon.year);
    Detail { title, series: !eps.is_empty(), eps: eps.into(), ids: sync_ids(v), year, canon, ..Default::default() }
}

/// The dub search and the subtitle search ask about exactly the episode the
/// addon named, by its IMDb id.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_addon_episode_keeps_its_identity_for_dubs_and_subtitles() {
    let (me, ..) = ready().await;
    let d = shown(&me.stremio_detail("stremio:series:tt0944947").await.unwrap());
    let at = d.eps.iter().position(|e| (e.season, e.num) == (3, 9)).unwrap();
    let q = query_for(&d, at);
    assert_eq!((q.title.as_str(), q.year, q.series, q.season, q.episode), ("Game of Thrones", Some(2011), true, 3, 9));
    assert_eq!(q.ids.imdb.as_deref(), Some("tt0944947"));
    let h = sub_hint(&d, at, SubHint::default());
    assert_eq!((h.query.as_str(), h.imdb_id.as_str(), h.season, h.episode, h.year, h.series), ("Game of Thrones S03E09", "tt0944947", 3, 9, 2011, true));
}

/// TorBox gives file names only: the work, season and episode come from them,
/// and an id is left open rather than guessed (the title lookup fills it).
#[test]
fn a_torbox_file_is_named_for_dubs_and_subtitles() {
    let entry = |name: &str, files: &[&str]| Entry {
        id: 7,
        kind: Library::Torrent,
        name: name.into(),
        files: files.iter().zip(1..).map(|(f, id)| File { id, name: format!("{name}/{f}"), size: 9 << 30, mime: None, video_hash: None }).collect(),
        ready: true,
        size: 0,
        hash: None,
    };
    let pack = entry("Game.of.Thrones.S03.1080p.BluRay.x265-GRP", &["Game.of.Thrones.S03E08.1080p.mkv", "Game.of.Thrones.S03E09.1080p.mkv"]);
    let d = shown(&entry_detail(&pack).unwrap());
    let at = d.eps.iter().position(|e| e.num == 9).unwrap();
    let q = query_for(&d, at);
    assert_eq!((q.title.as_str(), q.series, q.season, q.episode, q.ids.imdb), ("Game of Thrones", true, 3, 9, None));
    assert_eq!(sub_hint(&d, at, SubHint::default()).query, "Game of Thrones S03E09");

    let film = entry("Dune.Part.Two.2024.2160p.UHD.BluRay.REMUX.DV.HDR.HEVC.TrueHD.7.1-GRP", &["Dune.Part.Two.2024.2160p.REMUX.mkv"]);
    let q = query_for(&shown(&entry_detail(&film).unwrap()), 0);
    assert_eq!((q.title.as_str(), q.year, q.series, q.episode), ("Dune Part Two", Some(2024), false, 0));

    // One episode on its own, names with spaces, and a film in parts.
    let named = |name: &str, file: &str| {
        let d = shown(&entry_detail(&entry(name, &[file])).unwrap());
        let q = query_for(&d, 0);
        (q.title, q.series, q.season, q.episode)
    };
    assert_eq!(named("Some_Show_S02E05_720p.mkv", "Some_Show_S02E05_720p.mkv"), ("Some Show".into(), true, 2, 5));
    assert_eq!(named("Mr. Robot S01E02 1080p", "Mr. Robot S01E02.mkv"), ("Mr. Robot".into(), true, 1, 2));
    let film = "Some.Film.Part.1.2023.2160p.mkv";
    assert_eq!(named(film, film), ("Some Film Part 1".into(), false, 0, 0));
}

/// The hash of the very file that plays reaches the subtitle search.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_subtitle_search_gets_the_hash_of_the_chosen_file() {
    let (me, ..) = ready().await;
    let mut l = links(&me).await;
    let d = Detail { title: "Film".into(), ..Default::default() };
    let hint = |l: &Value| sub_hint(&d, 0, spec_of(l, String::new()).sub);
    let h = hint(named(&mut l, "2160p"));
    assert_eq!((h.release.as_str(), h.hash), ("Film.2024.2160p.WEB-DL.HDR.mkv", Some((ADDON_HASH.into(), 13_314_398_618))));
    assert_eq!(hint(named(&mut l, "REMUX")).hash, None, "not told");

    let held = named(&mut l, "Film.2024.1080p.mkv");
    open_link(&me, held, false).await.map_err(|e| e.text).unwrap();
    assert_eq!(hint(held).hash, Some(("0123456789abcdef".into(), 70)), "TorBox knows its own file");
    // An addon's hash of a file of another size is of another file.
    let other = File { id: 1, name: "a.mkv".into(), size: 900, mime: None, video_hash: None };
    let mut l = json!({ "url": "https://h.example/a", "size": 700, "videoHash": ADDON_HASH });
    crate::bridge::catalog::chosen_file(&mut l, &other);
    assert_eq!(hint(&l).hash, None);
}

/// With Audio Fusion on, neither server gets to see what the other one needs:
/// mpv sends the video's headers with every request, the dub's included.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_headers_stay_between_the_video_and_its_own_server() {
    const VIDEO: [(&str, &str); 5] =
        [("Cookie", "sid=video-cookie"), ("Authorization", "Bearer video-token"), ("X-Client-Id", "video-client"), ("Referer", "https://video.example/"), ("Origin", "https://video.example")];
    const DUB: [(&str, &str); 3] = [("Referer", "https://dub.example/"), ("X-Dub-Id", "dub-client"), ("Authorization", "Bearer dub-token")];
    let byte = || "HTTP/1.1 206 Partial Content\r\nContent-Type: video/x-matroska\r\nContent-Range: bytes 0-0/99999999\r\nContent-Length: 1\r\nConnection: close\r\n\r\nx".to_owned();
    let (dub_port, dub_saw) = serve_requests(move |_| byte());
    let port = Arc::new(std::sync::OnceLock::new());
    let own = port.clone();
    let (video_port, video_saw) = serve_requests(move |r| {
        let p = path(r);
        if p.ends_with("/manifest.json") {
            return ok(r#"{"id":"t.addon","version":"1.0.0","name":"Deneme","resources":["stream"],"types":["movie"],"idPrefixes":["tt"],"catalogs":[]}"#);
        }
        if p.contains("/stream/") {
            let headers: serde_json::Map<String, Value> = VIDEO.iter().map(|(k, v)| ((*k).to_owned(), json!(v))).collect();
            let url = format!("http://127.0.0.1:{}/film.mkv", own.get().unwrap());
            return ok(&json!({ "streams": [{ "name": "Deneme 1080p", "url": url, "behaviorHints": { "notWebReady": true, "proxyHeaders": { "request": headers } } }] }).to_string());
        }
        byte()
    });
    port.set(video_port).unwrap();
    let me = Arc::new(Remote::new(Database::in_memory().unwrap()));
    me.add_addon(&format!("http://127.0.0.1:{video_port}/manifest.json")).await.unwrap();
    let mut l = links(&me).await.remove(0);
    open_link(&me, &mut l, false).await.map_err(|e| e.text).unwrap();
    let spec = spec_of(&l, String::new());
    let main = HttpCtx::from_lines(&spec.url, &spec.headers, spec.referer.as_deref());
    for (k, v) in VIDEO {
        assert_eq!(main.header(k), Some(v), "the video itself is played with it");
    }

    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let get = |url: &str, ctx: &HttpCtx| {
        let mut r = http.get(url).header("Range", "bytes=0-0");
        for (k, v) in &ctx.headers {
            r = r.header(k, v);
        }
        r.send()
    };
    let has = |r: &str, v: &str| r.contains(v);
    let dub_url = format!("http://127.0.0.1:{dub_port}/dub.m4a");
    for own in [&DUB[..], &[]] {
        let dub = HttpCtx::from_pairs(&dub_url, own.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())), None);
        dub_saw.lock().unwrap().clear();
        // Probe and analysis: readers of their own, with this context only.
        let (read, verdict) = crate::bridge::fusion::checked(&main, dub);
        assert_eq!(verdict, Ok(()));
        assert!(get(&read.url, &read).await.unwrap().status().is_success());
        // Playback: `audio-add`, asked for with the video's headers.
        let play = crate::bridge::fusion::play_ctx(&main, read).expect("bridge");
        assert!(loopback::owns(&play.url), "never opened by mpv itself");
        assert!(get(&play.url, &main).await.unwrap().status().is_success());
        let saw = dub_saw.lock().unwrap();
        assert_eq!(saw.len(), 2);
        for r in saw.iter() {
            assert!(!VIDEO.iter().any(|(_, v)| has(r, v)) && !r.contains("video"), "{r}");
            assert!(own.iter().all(|(_, v)| has(r, v)), "the dub's own headers: {r}");
        }
    }

    // The other way round, with the video read through the bridge as well.
    loopback::boost::opening(Some(main.clone()));
    loopback::boost::note_ranged(&main.url, 99_999_999);
    let local = loopback::boost::address(&main.url).expect("bridge");
    video_saw.lock().unwrap().clear();
    assert!(get(&local, &main).await.unwrap().status().is_success());
    let saw = video_saw.lock().unwrap();
    assert!(!saw.is_empty());
    for r in saw.iter() {
        assert!(VIDEO.iter().all(|(_, v)| has(r, v)) && !DUB.iter().any(|(_, v)| has(r, v)), "{r}");
    }
}

/// The connected account's own answers, for the types in them. Only reads:
/// nothing is added to the account. Values are never printed.
/// `TURKOSTREAM_DATA=<copy of a profile> cargo test --bin TurkoStream torbox_real_account -- --ignored --nocapture`
#[test]
#[ignore = "a connected TorBox account in a copy of a profile"]
fn torbox_real_account() {
    let data = PathBuf::from(std::env::var_os("TURKOSTREAM_DATA").unwrap());
    assert!(data.join("torbox-live").is_file(), "yalnız işaretlenmiş profil kopyası");
    use tracing_subscriber::prelude::*;
    let filter = tracing_subscriber::filter::Targets::new().with_target("turkostream_sources::torbox", tracing::Level::DEBUG);
    let _ = tracing_subscriber::registry().with(tracing_subscriber::fmt::layer().with_ansi(false).with_filter(filter)).try_init();
    let r = Remote::new(Database::new(data.join("catalog.db")).unwrap());
    let resolver = r.resolver().expect("bağlı hesap yok");
    let api = resolver.api();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        println!("hesap: {:?}", api.account().await.map(|a| (a.plan, a.subscribed)));
        for kind in Library::ALL {
            let items = match api.library(kind, true).await {
                Ok(i) => i,
                Err(e) => {
                    println!("{kind:?} kitaplığı: {e}");
                    continue;
                }
            };
            println!("{kind:?}: {} öğe, {} hazır", items.len(), items.iter().filter(|i| i.ready).count());
            let Some(i) = items.iter().find(|i| i.ready && !i.files.is_empty()) else { continue };
            println!("öğe: {:?}", api.item(kind, i.id).await.map(|i| i.map(|i| (i.ready, i.files.len()))));
            if let Some(h) = i.hash.as_deref().filter(|_| kind == Library::Torrent) {
                println!("önbellek: {:?}", api.cached(&[h], true).await.map(|m| m.values().map(|c| c.files.len()).collect::<Vec<_>>()));
            }
            let link = api.link(kind, i.id, i.files[0].id).await;
            println!("adres: {:?}", link.as_ref().map(|_| "tamam"));
            // One byte, as the player asks for it.
            if let Ok(link) = link {
                let res = reqwest::Client::new().get(link.expose()).header("Range", "bytes=0-0").send().await;
                println!("dosya sunucusu: {:?}", res.map(|r| r.status()).map_err(reqwest::Error::without_url));
            }
        }
    });
}

/// "Keşfet" asks one addon, or all of them in the user's own order.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_addon_can_be_asked_and_its_links_say_so() {
    let (me, _, _) = ready().await;
    let (seen, second) = world();
    me.add_addon(&format!("{second}/{CONFIG}/manifest.json")).await.unwrap();
    let addons = me.stream_addons("movie", "tt0111161");
    assert_eq!(addons.len(), 2);
    assert!(addons.iter().all(|a| a.1 == "Deneme" && !a.0.contains(CONFIG)));
    assert!(me.stream_addons("movie", "tmdb:7").is_empty(), "bu addon yalnız IMDb kimliği tanır");

    let ask = |only: Option<String>, lead: bool| {
        let me = me.clone();
        async move { me.stremio_links("stremio:movie:tt0111161", only.as_deref(), lead, Arc::default()).await.unwrap()["links"].as_array().unwrap().clone() }
    };
    let first = ask(Some(addons[0].0.clone()), false).await;
    assert!(!first.is_empty() && first.iter().all(|l| l["rank"] == 0 && l["via"] == STREMIO && l["lead"] != true));
    assert_eq!(count(&seen, "/stream/"), 0, "öteki addon'a istek gitmez");
    assert!(ask(None, true).await.iter().all(|l| l["lead"] == true));
    assert_eq!(count(&seen, "/stream/"), 1);
}
