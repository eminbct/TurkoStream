//! An address with an account key never reaches a command line.

use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::{for_child, is_private, loopback, mark_private, sync, HttpCtx};
use crate::services::subtitle_extract::{cmd, extract_doc_from_video, find_ffmpeg_cached, window};

const KEY: &str = "0f1e2d3c-key-of-the-account";

/// A file server that answers only with the key, by range, `wait` late.
async fn file_server(file: Vec<u8>, wait: Duration) -> (u16, Arc<Mutex<Vec<String>>>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let (log, file) = (seen.clone(), Arc::new(file));
    tokio::spawn(async move {
        while let Ok((mut c, _)) = l.accept().await {
            let (log, file) = (log.clone(), file.clone());
            tokio::spawn(async move {
                let (mut buf, mut b) = (Vec::new(), [0u8; 2048]);
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = c.read(&mut b).await.unwrap_or(0);
                    if n == 0 { return; }
                    buf.extend_from_slice(&b[..n]);
                }
                let head = String::from_utf8_lossy(&buf).into_owned();
                log.lock().unwrap().push(head.clone());
                tokio::time::sleep(wait).await;
                if !head.lines().next().unwrap().contains(&format!("?token={KEY} ")) {
                    let _ = c.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    return;
                }
                // A playlist of two subtitle segments, each with the key as well.
                let text = |b: String| format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}", b.len());
                let small = if head.contains("/subs.m3u8") {
                    Some(text(format!("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:10\n#EXTINF:10,\ns0.vtt?token={KEY}\n#EXTINF:10,\ns1.vtt?token={KEY}\n#EXT-X-ENDLIST\n")))
                } else if head.contains("/s0.vtt") {
                    Some(text("WEBVTT\n\n00:00:05.000 --> 00:00:07.000\nbir\n\n".into()))
                } else if head.contains("/s1.vtt") {
                    Some(text("WEBVTT\n\n00:00:15.000 --> 00:00:17.000\niki\n\n".into()))
                } else {
                    None
                };
                if let Some(s) = small {
                    let _ = c.write_all(s.as_bytes()).await;
                    let _ = c.shutdown().await;
                    return;
                }
                let from: usize = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("range: bytes=").and_then(|r| r.split('-').next()?.parse().ok())).unwrap_or(0);
                let body = &file[from.min(file.len())..];
                let h = format!("HTTP/1.1 206 Partial Content\r\nContent-Type: video/x-matroska\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {from}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", file.len() - 1, file.len(), body.len());
                let _ = c.write_all(h.as_bytes()).await;
                let _ = c.write_all(body).await;
                let _ = c.shutdown().await;
            });
        }
    });
    (port, seen)
}

/// 30 s of tone with a text subtitle.
async fn film() -> Option<Vec<u8>> {
    let ff = find_ffmpeg_cached()?;
    let dir = crate::services::smartskip::stream::TempDir::new("private-test").ok()?;
    let (srt, mkv) = (dir.0.join("s.srt"), dir.0.join("film.mkv"));
    std::fs::write(&srt, "1\n00:00:05,000 --> 00:00:07,000\nbir\n\n2\n00:00:15,000 --> 00:00:17,000\niki\n").ok()?;
    let st = cmd(&ff).args(["-nostdin", "-v", "error", "-f", "lavfi", "-i", "sine=frequency=500:duration=30:sample_rate=48000", "-i"]).arg(&srt)
        .args(["-map", "0", "-map", "1", "-c:a", "aac", "-c:s", "srt"]).arg(&mkv).stdout(Stdio::null()).status().await.ok()?;
    st.success().then(|| std::fs::read(&mkv).ok()).flatten()
}

fn film_at(port: u16) -> HttpCtx {
    HttpCtx::from_pairs(&format!("http://127.0.0.1:{port}/dl/film.mkv?token={KEY}"), [("Authorization".to_owned(), format!("Bearer {KEY}"))], None)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ffmpeg_reads_a_private_address_without_being_told_it() {
    let Some(film) = film().await else { eprintln!("skipping: ffmpeg not found"); return };
    let (port, seen) = file_server(film, Duration::ZERO).await;
    let ctx = film_at(port);
    let src = sync::Source { ctx: ctx.clone(), stream: None };
    // A plugin's signed address: hidden without any account being known.
    assert!(!is_private(&ctx.url) && loopback::owns(&for_child(&ctx).url));
    assert!(!sync::input_args(&src, 0.0, None, true).concat().contains(KEY));

    mark_private(&ctx.url);
    assert!(is_private(&ctx.url) && !is_private("https://cdn.example/a.mkv?token=x"));
    let args = sync::input_args(&src, 3.0, Some(5.0), true);
    assert!(!args.concat().contains(KEY), "neither the address nor a header");
    let child = for_child(&ctx);
    assert!(loopback::owns(&child.url) && child.headers.is_empty() && child.url.ends_with("/film.mkv"));
    assert_eq!(for_child(&ctx), child, "one session for all reads");
    assert_eq!(for_child(&child), child);

    // The readers still get the file: a decode from the middle, a subtitle
    // through its playlist.
    let ff = find_ffmpeg_cached().unwrap();
    let out = cmd(&ff).args(["-v", "error", "-nostdin"]).args(&args).args(["-ac", "1", "-ar", "8000", "-f", "s16le", "pipe:1"]).stdin(Stdio::null()).output().await.unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!((out.stdout.len() as f64 / 16000.0 - 5.0).abs() < 0.1);
    let list = HttpCtx { url: ctx.url.replace("film.mkv", "subs.m3u8"), headers: ctx.headers.clone() };
    let doc = extract_doc_from_video(&list.url, 1, Some(0), false, Some(&list), None).await.unwrap();
    assert_eq!(doc.cues.iter().map(|c| c.anchor.plain.as_str()).collect::<Vec<_>>(), ["bir", "iki"]);
    let seen = seen.lock().unwrap();
    assert!(!seen.is_empty() && seen.iter().all(|h| h.contains(KEY) && h.contains(&format!("Bearer {KEY}"))), "the server gets what it needs");
}

/// What makes an address go to a child through the bridge: a signature in it
/// or a header with a key. Everything else is read directly.
#[test]
fn only_an_address_with_a_secret_takes_the_bridge() {
    let at = |url: &str, h: &[(&str, &str)]| HttpCtx::from_pairs(url, h.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())), None);
    for (url, h) in [
        ("https://signed.example/v.m3u8?sig=GIZLI", &[][..]),
        ("https://signed.example/v.mkv?X-Amz-Signature=GIZLI", &[]),
        ("https://signed.example/hdnts=exp=1~hmac=GIZLI/v.m3u8", &[]),
        ("https://open.example/v.mkv", &[("Cookie", "sid=GIZLI")]),
        ("https://open.example/v.mkv", &[("Authorization", "Bearer GIZLI")]),
    ] {
        let src = sync::Source { ctx: at(url, h), stream: None };
        let child = for_child(&src.ctx);
        assert!(loopback::owns(&child.url) && child.headers.is_empty(), "{url}");
        let args = sync::input_args(&src, 1.0, None, true).concat();
        assert!(!args.contains("GIZLI") && !args.contains(".example"), "{args}");
    }
    let open = at("https://open.example/v.mkv?quality=1080", &[("Referer", "https://site.example/"), ("User-Agent", "UA")]);
    assert_eq!(for_child(&open), open);
    let file = at("C:\\v.mkv?token=1", &[]);
    assert_eq!(for_child(&file), file);
}

/// What Windows shows any other program while the readers run.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs ffmpeg and PowerShell; reads this process's children"]
async fn command_lines_of_running_readers_hold_no_key() {
    let film = film().await.unwrap();
    let (port, _) = file_server(film, Duration::from_secs(3)).await;
    let ctx = film_at(port);
    mark_private(&ctx.url);
    let (_tx, rx) = tokio::sync::watch::channel(false);
    let a = ctx.clone();
    let sub = tokio::spawn(async move { window(&a.url, 1, "subrip", "srt", 10.0, 10.0, Some(&a), rx).await.is_some() });
    let b = sync::Source { ctx, stream: None };
    let audio = tokio::spawn(async move { sync::Reads::default().probe(&b, std::time::Instant::now() + Duration::from_secs(60)).await.is_ok() });
    tokio::time::sleep(Duration::from_millis(500)).await;
    let q = format!("(Get-CimInstance Win32_Process -Filter \"ParentProcessId={} and Name='ffmpeg.exe'\").CommandLine", std::process::id());
    let out = cmd("powershell").args(["-NoProfile", "-Command", &q]).output().await.unwrap();
    let lines = String::from_utf8_lossy(&out.stdout).into_owned();
    let n = lines.matches("http://127.0.0.1:").count();
    println!("ffmpeg command lines with an address: {n}");
    assert!(n >= 2, "{lines}");
    assert!(!lines.contains(KEY));
    assert!(audio.await.unwrap());
    let _ = sub.await;
}
