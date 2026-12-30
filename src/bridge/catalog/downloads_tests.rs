//! The queue from the chosen link to the finished file, against a local server.

use super::*;
use std::io::{Read, Write};
use std::sync::atomic::AtomicU32;

const SECRET: &str = "GIZLI-ANAHTAR";

/// A new folder of this test's own.
fn dir(tag: &str) -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let d = std::env::temp_dir().join(format!("ts_dlq_{tag}_{}_{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Serves `file` with ranges, at most `chunk` bytes a connection (then it breaks).
/// The first byte of every request is kept.
fn serve(file: Vec<u8>, chunk: usize) -> (String, Arc<Mutex<Vec<usize>>>) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let asked: Arc<Mutex<Vec<usize>>> = Arc::default();
    let log = asked.clone();
    std::thread::spawn(move || {
        for c in l.incoming() {
            let Ok(mut c) = c else { continue };
            let (mut raw, mut b) = (Vec::new(), [0u8; 1024]);
            while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                match c.read(&mut b) { Ok(n) if n > 0 => raw.extend_from_slice(&b[..n]), _ => break }
            }
            let text = String::from_utf8_lossy(&raw).to_ascii_lowercase();
            if text.contains("/gone") { let _ = c.write_all(b"HTTP/1.1 404 X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"); continue; }
            let at: usize = text.split("range: bytes=").nth(1).and_then(|r| r.split('-').next()?.parse().ok()).unwrap_or(0);
            lock(&log).push(at);
            let n = file.len();
            let _ = c.write_all(format!("HTTP/1.1 206 X\r\nContent-Type: video/mp4\r\nContent-Range: bytes {at}-{}/{n}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", n - 1, n - at).as_bytes());
            let _ = c.write_all(&file[at.min(n)..(at + chunk).min(n)]);
        }
    });
    (base, asked)
}

/// 6 s of picture with an English sound.
fn clip(d: &Path) -> Vec<u8> {
    let ff = crate::services::subtitle_extract::find_ffmpeg_cached().expect("ffmpeg");
    let out = d.join("clip.mp4");
    let ok = std::process::Command::new(ff)
        .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=s=320x180:r=24:d=6", "-f", "lavfi", "-i", "sine=440:d=6", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac", "-metadata:s:a:0", "language=eng", "-movflags", "+faststart"])
        .arg(&out).status().unwrap();
    assert!(ok.success());
    std::fs::read(out).unwrap()
}

fn queue(d: &Path) -> Arc<Queue> {
    let app = Arc::new(AppState::default());
    app.with(|s, _| *s = crate::services::settings::PlayerSettings { download_dir: d.join("Videolar").to_string_lossy().into_owned(), ..Default::default() }).unwrap();
    Arc::new(Queue {
        ctx: Ctx::at(&d.join("data")).unwrap(),
        app,
        mpv: Arc::default(),
        w: Weak::default(),
        list: Mutex::default(),
        net: Arc::new(Semaphore::new(FETCHES)),
        work: Arc::new(Semaphore::new(WORKERS)),
        free: Mutex::default(),
        draft: AtomicU64::new(0),
    })
}

fn series(n: i64) -> Detail {
    let eps: Vec<Ep> = (1..=n).map(|num| Ep { season: 1, num, name: format!("Ad {num}"), data: format!("https://site.example/{num}?token={SECRET}"), desc: String::new(), meta: String::new(), still: String::new() }).collect();
    Detail {
        item: Item { provider: "Deneme".into(), url: "https://site.example/dizi".into(), title: "Dizi".into(), ..Item::default() },
        title: "Dizi".into(),
        poster: format!("https://img.example/a.jpg?token={SECRET}"),
        series: true,
        seasons: vec![1],
        eps: eps.into(),
        ..Detail::default()
    }
}

fn link(url: &str) -> Value {
    serde_json::json!({ "name": "Deneme 1080p", "url": url, "quality": 1080, "headers": { "Authorization": format!("Bearer {SECRET}") } })
}

#[test]
fn a_link_without_its_address_is_opened_first() {
    let mut l = serde_json::json!({ "lazy": "k1", "url": "lazy:k1" });
    assert!(unopened(&l));
    l["url"] = "https://cdn.example/film.mkv".into();
    assert!(!unopened(&l));
    assert!(!unopened(&link("https://cdn.example/film.mkv")));
}

async fn until(q: &Arc<Queue>, e: &Arc<Entry>, what: &str) {
    for _ in 0..600 {
        if e.st().rec.status == what { return; }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let st = e.st();
    panic!("not {what}: {} {:?} (free line: {})", st.rec.status, st.rec.error_message, q.network_free());
}

/// The table's row, once the write that is under way is through.
async fn stored(q: &Arc<Queue>, id: &str, status: &str) -> DownloadDbRecord {
    for _ in 0..100 {
        if let Some(r) = q.ctx.db.get_all_downloads().unwrap().into_iter().find(|r| r.id == id && r.status == status) { return r; }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{id} was not stored as {status}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_download_without_a_dub_is_finished_and_keeps_no_secret() {
    let d = dir("nodub");
    let (base, _) = serve(clip(&d), usize::MAX / 2);
    let q = queue(&d);
    let ask = Asked { link: Some((link(&format!("{base}/v.mp4?token={SECRET}")), 0)), dub: true, ..Asked::default() };
    assert_eq!(q.add(&series(2), &[0], &ask), "İndirme sırasına alındı · Dizi · S1 · B1");
    assert_eq!(q.add(&series(2), &[0], &Asked::default()), "Zaten indirilenler arasında");
    let e = lock(&q.list)[0].clone();
    until(&q, &e, "done").await;
    let row = stored(&q, &e.id, "done").await;
    let file = d.join("Videolar").join("Dizi").join("Dizi S01E01.mkv");
    assert_eq!(Path::new(&row.file_path), file);
    assert_eq!(row.total_bytes, std::fs::metadata(&file).unwrap().len());
    let made = dl::inspect(&file).await.unwrap();
    assert!(made.matroska && made.of("audio").count() == 1);
    assert!(!d.join("Videolar").join(PARTS).exists(), "nothing of the work is left");
    {
        let st = e.st();
        assert_eq!((badge(&st, false), st.job.dub), (("Hazır".to_owned(), 1), Extra::Missing));
        assert!(note(&st).contains("Dublaj bulunamadı"));
        assert!(st.hot.is_none());
    }
    // Neither the row nor the file it is in knows a key or the video's address.
    let text = format!("{row:?}");
    for word in [SECRET, "token=", "Bearer", base.as_str(), "127.0.0.1"] { assert!(!text.contains(word), "{word} in {text}"); }
    let data = d.join("data");
    for f in ["catalog.db", "catalog.db-wal"].map(|f| data.join(f)).iter().filter(|f| f.is_file()) {
        let raw = std::fs::read(f).unwrap();
        assert!(!raw.windows(SECRET.len()).any(|w| w == SECRET.as_bytes()), "{}", f.display());
    }
    // As the next start sees it.
    let again = load(q.ctx.db.get_all_downloads().unwrap());
    assert_eq!((again.len(), again[0].st().job == e.st().job), (1, true));
    q.remove(&e, true);
    for _ in 0..100 {
        if !file.exists() && q.ctx.db.get_all_downloads().unwrap().is_empty() { break; }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!file.exists() && !file.parent().unwrap().exists());
    assert!(q.ctx.db.get_all_downloads().unwrap().is_empty() && lock(&q.list).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_download_goes_on_and_a_cancelled_one_leaves_nothing() {
    let d = dir("pause");
    let video = clip(&d);
    let (base, asked) = serve(video.clone(), video.len() / 4 + 1);
    let q = queue(&d);
    let ask = Asked { link: Some((link(&format!("{base}/v.mp4")), 0)), ..Asked::default() };
    q.add(&series(1), &[0], &ask);
    let e = lock(&q.list)[0].clone();
    let part = e.dir().join("video.part");
    for _ in 0..200 {
        if std::fs::metadata(&part).is_ok_and(|m| m.len() > 0) { break; }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    q.pause(&e);
    stored(&q, &e.id, "paused").await;
    drop(e.busy.lock().await);
    let kept = std::fs::metadata(&part).unwrap().len();
    assert!(kept > 0 && kept < video.len() as u64, "{kept}");
    let before = lock(&asked).len();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(lock(&asked).len(), before, "nothing is asked for while paused");
    q.resume(&e);
    until(&q, &e, "done").await;
    assert_eq!(lock(&asked)[before] as u64, kept);
    // Its file gone, the same episode may be fetched again.
    let saved = PathBuf::from(e.st().rec.file_path.clone());
    assert_eq!(q.add(&series(1), &[0], &ask), "Zaten indirilenler arasında");
    std::fs::remove_file(&saved).unwrap();
    assert!(q.add(&series(1), &[0], &ask).starts_with("İndirme sırasına alındı"));
    let e = lock(&q.list)[0].clone();
    until(&q, &e, "done").await;
    assert!(saved.is_file());

    // A refused address with no other source: the reason stays, without the address.
    let bad = Asked { link: Some((link(&format!("{base}/gone?token={SECRET}")), 0)), ..Asked::default() };
    let mut film = series(1);
    film.item.url = "https://site.example/baska".into();
    q.add(&film, &[0], &bad);
    let e = lock(&q.list)[0].clone();
    until(&q, &e, "failed").await;
    let row = stored(&q, &e.id, "failed").await;
    assert!(row.error_message.as_ref().is_some_and(|m| !m.contains("token") && !m.contains("http")), "{:?}", row.error_message);
    let work = e.dir();
    assert!(work.is_dir());
    q.remove(&e, false);
    for _ in 0..100 {
        if !work.exists() { break; }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!work.exists());
    assert_eq!(q.ctx.db.get_all_downloads().unwrap().len(), 1);
}

/// Answers with what `f(path, first byte asked for)` gives, head and body.
fn answers(f: impl Fn(&str, usize) -> Vec<u8> + Send + 'static) -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for c in l.incoming() {
            let Ok(mut c) = c else { continue };
            let (mut raw, mut b) = (Vec::new(), [0u8; 1024]);
            while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                match c.read(&mut b) { Ok(n) if n > 0 => raw.extend_from_slice(&b[..n]), _ => break }
            }
            let text = String::from_utf8_lossy(&raw).into_owned();
            let at = text.to_ascii_lowercase().split("range: bytes=").nth(1).and_then(|r| r.split('-').next()?.parse().ok()).unwrap_or(0);
            let _ = c.write_all(&f(text.split(' ').nth(1).unwrap_or_default(), at));
        }
    });
    base
}

fn whole(kind: &str, body: &[u8]) -> Vec<u8> {
    [format!("HTTP/1.1 200 X\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes(), body].concat()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copied_stream_keeps_its_length_for_the_dub_and_the_subtitle() {
    let d = dir("hls");
    clip(&d);
    let hls = d.join("hls");
    std::fs::create_dir_all(&hls).unwrap();
    let ff = crate::services::subtitle_extract::find_ffmpeg_cached().unwrap();
    assert!(std::process::Command::new(ff).args(["-v", "error", "-y", "-i"]).arg(d.join("clip.mp4"))
        .args(["-c", "copy", "-f", "hls", "-hls_time", "2", "-hls_playlist_type", "vod", "-hls_segment_type", "fmp4"]).arg("i.m3u8").current_dir(&hls).status().unwrap().success());
    let base = answers(move |p, _| match std::fs::read(hls.join(p.trim_start_matches('/'))) {
        Ok(b) => whole(if p.ends_with("m3u8") { "application/vnd.apple.mpegurl" } else { "video/mp4" }, &b),
        Err(_) => b"HTTP/1.1 404 X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
    });
    let yes = || true;
    let ctl = Control { alive: &yes, may: &yes, progress: &|_| {} };
    let l = link(&format!("{base}/i.m3u8"));
    let copy = d.join("copy.mkv");
    let secs = dl::copy_stream(&Source { ctx: candidate_ctx(&l).unwrap(), stream: None }, false, &copy, &ctl).await.unwrap();
    assert!((secs - 6.).abs() < 0.5, "{secs}");
    assert_eq!(dl::inspect(&copy).await.unwrap().duration, None, "what the file itself says");
    assert_eq!(look(&copy, Some(secs)).await.unwrap().duration, Some(secs));

    let q = queue(&d);
    q.add(&series(1), &[0], &Asked { link: Some((l, 0)), dub: true, ..Asked::default() });
    let e = lock(&q.list)[0].clone();
    until(&q, &e, "done").await;
    let kept = e.st().job.secs.unwrap();
    assert!((kept - 6.).abs() < 0.5, "{kept}");
    // Also after a restart.
    assert_eq!(serde_json::from_str::<Job>(&stored(&q, &e.id, "done").await.job_json.unwrap()).unwrap().secs, Some(kept));
}

/// An addon's own address that expires halfway: the addon is asked for its list
/// again and the same file goes on from where it stopped.
#[tokio::test(flavor = "multi_thread")]
async fn an_addons_expired_address_is_asked_for_again() {
    let d = dir("addon");
    let film = clip(&d);
    let (n, half) = (film.len(), film.len() / 2);
    let host: Arc<OnceLock<String>> = Arc::default();
    let (me, lists) = (host.clone(), Arc::new(AtomicU32::new(0)));
    let asked: Arc<Mutex<Vec<(String, usize)>>> = Arc::default();
    let (log, listed) = (asked.clone(), lists.clone());
    let video = film.clone();
    let base = answers(move |p, at| {
        let json = |v: Value| whole("application/json", v.to_string().as_bytes());
        if p.ends_with("/manifest.json") {
            return json(serde_json::json!({ "id": "t.addon", "version": "1.0.0", "name": "Deneme", "resources": ["stream", "meta"], "types": ["movie"], "idPrefixes": ["tt"], "catalogs": [] }));
        }
        if p.contains("/meta/") { return json(serde_json::json!({ "meta": { "id": "tt0111161", "type": "movie", "name": "Film" } })); }
        if p.contains("/stream/") {
            let k = listed.fetch_add(1, Ordering::SeqCst) + 1;
            let one = |file: &str, name: &str| serde_json::json!({ "name": "Deneme 1080p", "url": format!("{}/{file}/{k}", me.get().unwrap()), "behaviorHints": { "filename": name } });
            return json(serde_json::json!({ "streams": [one("other", "Film.2024.1080p.OTHER.mp4"), one("film", "Film.2024.1080p.mp4")] }));
        }
        lock(&log).push((p.to_owned(), at));
        // Each address ends with the first download that uses it.
        if !p.starts_with("/film/") || (p == "/film/1" && at > 0) { return b"HTTP/1.1 403 X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(); }
        let end = if p == "/film/1" { half } else { n };
        [format!("HTTP/1.1 206 X\r\nContent-Type: video/mp4\r\nContent-Range: bytes {at}-{}/{n}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", n - 1, n - at).as_bytes(), &video[at..end.max(at)]].concat()
    });
    host.set(base.clone()).unwrap();
    let q = queue(&d);
    q.ctx.remote.add_addon(&format!("{base}/manifest.json")).await.unwrap();
    let url = "stremio:movie:tt0111161";
    let list = q.ctx.remote.clone().stremio_links(url, None, false, Arc::default()).await.unwrap();
    let chosen = list["links"].as_array().unwrap().iter().find(|l| !s(l, "name").contains("OTHER")).unwrap().clone();
    let of = Detail {
        item: Item { provider: crate::bridge::catalog::remote::STREMIO.into(), url: url.into(), title: "Film".into(), ..Item::default() },
        title: "Film".into(),
        eps: vec![Ep { season: 0, num: 0, name: String::new(), data: url.into(), desc: String::new(), meta: String::new(), still: String::new() }].into(),
        ..Detail::default()
    };
    q.add(&of, &[0], &Asked { link: Some((chosen, 0)), ..Asked::default() });
    let e = lock(&q.list)[0].clone();
    until(&q, &e, "done").await;
    assert_eq!(lists.load(Ordering::SeqCst), 2, "one new list");
    let asked = lock(&asked).clone();
    assert!(asked.iter().all(|(p, _)| p.starts_with("/film/")), "{asked:?}");
    assert_eq!(asked.last().unwrap(), &("/film/2".to_owned(), half), "{asked:?}");
    let made = dl::inspect(Path::new(&e.st().rec.file_path.clone())).await.unwrap();
    assert!(made.duration.is_some_and(|t| (t - 6.).abs() < 0.5), "{:?}", made.duration);
}

#[test]
fn only_the_same_file_goes_on_with_the_bytes() {
    let l = |name: &str, size: Value, hash: Value| serde_json::json!({ "lazy": "k", "url": "lazy:k", "source": "Deneme", "quality": 1080, "name": name, "size": size, "videoHash": hash });
    let none = Value::Null;
    let old = l("Film.mkv", 700.into(), "aa".into());
    assert_eq!(likeness(&old, &l("Baska ad.mkv", none.clone(), "aa".into())), Some(0));
    assert_eq!(likeness(&old, &l("Film.mkv", 700.into(), "bb".into())), None);
    assert_eq!(likeness(&old, &l("Film.mkv", 700.into(), none.clone())), Some(1));
    assert_eq!(likeness(&old, &l("Film.mkv", 701.into(), none.clone())), None);
    assert_eq!(likeness(&old, &l("Film.mkv", none.clone(), none.clone())), Some(2));
    assert_eq!(likeness(&old, &l("Film 12 kisi", 700.into(), none.clone())), Some(3));
    assert_eq!(likeness(&old, &l("Baska.mkv", none.clone(), none.clone())), None);
    let mut other = old.clone();
    other["source"] = "Diger".into();
    assert_eq!(likeness(&old, &other), None);
    other = old.clone();
    other["quality"] = 720.into();
    assert_eq!(likeness(&old, &other), None);
}

#[test]
fn rows_of_the_table_come_back_as_they_can_go_on() {
    let rec = |id: &str, status: &str, job: Option<&str>| DownloadDbRecord { id: id.into(), status: status.into(), job_json: job.map(str::to_owned), ..blank() };
    let rows = vec![rec("a", "video", Some(r#"{"v":1,"dub":"bulunamadı"}"#)), rec("b", "paused", Some("{}")), rec("c", "done", Some("{}")), rec("old", "done", None), rec("bad", "done", Some("x"))];
    let list = load(rows);
    let got: Vec<_> = list.iter().map(|e| (e.id.clone(), e.st().rec.status.clone())).collect();
    assert_eq!(got, [("a", "queued"), ("b", "paused"), ("c", "done")].map(|(a, b)| (a.to_owned(), b.to_owned())));
    assert_eq!(list[0].st().job.dub, Extra::Missing);
}

fn blank() -> DownloadDbRecord {
    DownloadDbRecord {
        id: String::new(), parent_id: String::new(), source_api: String::new(), media_title: String::new(), episode_title: None, season_num: None, episode_num: None,
        tv_type: String::new(), poster_url: None, file_path: String::new(), total_bytes: 0, downloaded_bytes: 0, status: String::new(), error_message: None, job_json: None,
        created_at: 0, completed_at: None,
    }
}

#[test]
fn the_row_names_the_stage_and_what_is_in_the_file() {
    let e = Entry::new(DownloadDbRecord { status: "video".into(), total_bytes: 2_000_000_000, downloaded_bytes: 840_000_000, ..blank() }, Job { height: 2160, ..Job::default() });
    let mut st = e.st();
    st.part = Some(0.42);
    assert_eq!(badge(&st, false).0, "İndiriliyor %42");
    assert_eq!(badge(&st, true).0, "Duraklatıldı %42");
    assert!(note(&st).starts_with("4K  ·  "));
    st.part = None;
    for (s, t) in [("dub", "Dublaj eşitleniyor"), ("sub", "Altyazı eşitleniyor"), ("mux", "Paketleniyor"), ("queued", "Sırada"), ("failed", "Hata")] {
        s.clone_into(&mut st.rec.status);
        assert_eq!(badge(&st, false).0, t);
    }
    "done".clone_into(&mut st.rec.status);
    (st.job.dub, st.job.sub) = (Extra::Ready, Extra::InFile);
    assert_eq!(badge(&st, false).0, "Hazır (TR Dublaj · TR Altyazı)");
}

#[test]
fn the_same_source_is_found_again_before_a_similar_one() {
    let l = |url: &str, name: &str, q: i64| serde_json::json!({ "url": url, "name": name, "quality": q });
    let chosen = l("https://a.example/1.mkv", "A 1080p", 1080);
    let pick = Pick::of(&chosen);
    assert_eq!(pick.distance(&chosen), 0);
    assert!(pick.distance(&l("https://b.example/2.mkv", "B 1080p", 1080)) < pick.distance(&l("https://a.example/3.mkv", "A 720p", 720)));
    assert!(!serde_json::to_string(&pick).unwrap().contains("example"));
    assert!(streamed(&l("https://a.example/x/index.m3u8?t=1", "", 0)));
    assert!(streamed(&serde_json::json!({ "url": "https://a.example/x", "type": "M3U8" })));
    assert!(!streamed(&l("https://a.example/x.mp4?next=.m3u8", "", 0)));
}
