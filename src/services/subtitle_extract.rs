//! Lossless subtitle decoding, parsing, tag anchoring, HLS-VTT stitching,
//! time-transform, and FFmpeg embedded-track extraction.
//!
//! Code-page tables (`Windows-1254` Turkish + 8 Windows code pages) and
//! HLS-VTT `X-TIMESTAMP-MAP` 33-bit wrap logic are adapted from
//! `references/skystream` (GPL-3.0; see `THIRD_PARTY.md`).

use std::fmt::Write;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::services::fusion::HttpCtx;

/// `CREATE_NO_WINDOW` flag — keeps ffmpeg from flashing a console window when
/// invoked from a windowed app.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// `BELOW_NORMAL_PRIORITY_CLASS`. Demotes ffmpeg below playback I/O & CPU.
#[cfg(windows)]
const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;

/// Probe limits passed to every ffmpeg invocation.
const PROBE_FLAGS: &[&str] = &["-probesize", "50M", "-analyzeduration", "5000000"];

fn timeout_for_size(bytes: u64) -> Duration {
    const FLOOR_S: u64 = 30;
    const CEILING_S: u64 = 600;
    const BYTES_PER_SECOND: u64 = 50 * 1024 * 1024;
    Duration::from_secs((bytes / BYTES_PER_SECOND).clamp(FLOOR_S, CEILING_S))
}

fn source_size(path: &str) -> u64 {
    if path.starts_with("http://") || path.starts_with("https://") {
        // Remote streams have unknown local size; give a reasonable streaming budget.
        return 3 * 1024 * 1024 * 1024;
    }
    std::fs::metadata(path).map_or(0, |m| m.len())
}

pub(crate) fn cmd(program: &str) -> Command {
    let mut c = Command::new(program);
    #[cfg(windows)]
    c.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
    #[cfg(unix)]
    unsafe {
        c.pre_exec(|| {
            demote_self();
            Ok(())
        });
    }
    c
}

#[cfg(unix)]
fn demote_self() {
    const NICE_STEPS: libc::c_int = 5;
    unsafe { libc::nice(NICE_STEPS) };
    #[cfg(target_os = "linux")]
    {
        const IOPRIO_WHO_PROCESS: libc::c_long = 1;
        const IOPRIO_CLASS_BEST_EFFORT: libc::c_long = 2;
        const IOPRIO_CLASS_SHIFT: libc::c_long = 13;
        const LOWEST_BAND: libc::c_long = 7;
        let prio = (IOPRIO_CLASS_BEST_EFFORT << IOPRIO_CLASS_SHIFT) | LOWEST_BAND;
        unsafe { libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, 0, prio) };
    }
}

/// Build isolated HTTP input arguments for ffmpeg. Only called for HTTP(S) URLs
/// (local files fail on `-reconnect` with "Option reconnect not found").
/// No `-reconnect_streamed`: a playlist without a length would loop forever.
fn http_input_args(ctx: &HttpCtx) -> Vec<String> {
    if !ctx.is_http() {
        return Vec::new();
    }
    let mut out: Vec<String> = [
        "-protocol_whitelist",
        "http,https,tls,tcp,crypto",
        "-extension_picky",
        "0",
        "-rw_timeout",
        "15000000",
        "-reconnect",
        "1",
        "-reconnect_delay_max",
        "3",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    if ctx.url.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://")) {
        out.push("-tls_verify".into());
        out.push("1".into());
    }
    let mut hdr = String::new();
    let has_ua = ctx.headers.keys().any(|k| k.eq_ignore_ascii_case("user-agent"));
    for (k, v) in &ctx.headers {
        if k.contains('\r') || k.contains('\n') || v.contains('\r') || v.contains('\n') {
            continue;
        }
        if k.eq_ignore_ascii_case("user-agent") {
            out.push("-user_agent".into());
            out.push(v.clone());
        } else if k.eq_ignore_ascii_case("referer") {
            out.push("-referer".into());
            out.push(v.clone());
        } else {
            let _ = write!(hdr, "{k}: {v}\r\n");
        }
    }
    if !has_ua {
        out.push("-user_agent".into());
        out.push(crate::mpv::player::DEFAULT_USER_AGENT.into());
    }
    if !hdr.is_empty() {
        out.push("-headers".into());
        out.push(hdr);
    }
    out
}

const STDERR_LOG_TAIL_BYTES: usize = 512;

/// Redact URLs (keeping only scheme + host), cookies, Authorization/Bearer tokens,
/// and sensitive query/key=value parameters from ffmpeg stderr, keeping at most
/// the last 512 UTF-8 bytes.
fn redact_ffmpeg_stderr(raw: &str) -> String {
    let mut s = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let rest = &raw[i..];
        let lower_prefix = rest.get(..8).unwrap_or(rest).to_ascii_lowercase();
        if lower_prefix.starts_with("https://") || lower_prefix.starts_with("http://") {
            let scheme_len = if lower_prefix.starts_with("https://") { 8 } else { 7 };
            let end = rest
                .find(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '<' | '>' | ')'))
                .unwrap_or(rest.len());
            let url = &rest[..end];
            let host = crate::services::stream_caps::host_of(url);
            s.push_str(&rest[..scheme_len]);
            s.push_str(&host);
            s.push_str("/<redacted>");
            i += end;
            continue;
        }
        if let Some(ch) = rest.chars().next() {
            s.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    // Redact sensitive headers (Cookie, Set-Cookie, Authorization, Proxy-Authorization).
    let mut out = String::with_capacity(s.len());
    for (idx, line) in s.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let mut cur = line.to_string();
        for header in ["proxy-authorization:", "authorization:", "set-cookie:", "cookie:"] {
            let low = cur.to_ascii_lowercase();
            if let Some(pos) = low.find(header) {
                let keep_end = pos + header.len();
                cur.replace_range(keep_end.., " <redacted>");
            }
        }
        // Redact Bearer/Basic tokens anywhere in the line.
        for scheme in ["bearer ", "basic "] {
            let mut search_from = 0;
            while search_from < cur.len() {
                let low = cur[search_from..].to_ascii_lowercase();
                let Some(rel) = low.find(scheme) else { break };
                let val_start = search_from + rel + scheme.len();
                let val_end = cur[val_start..]
                    .find(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | ',' | ';' | ')'))
                    .map_or(cur.len(), |off| val_start + off);
                cur.replace_range(val_start..val_end, "<redacted>");
                search_from = val_start + "<redacted>".len();
            }
        }
        // Redact sensitive key=value pairs (token=, sig=, auth=, key=, secret=, session=, password=, cookie=, jwt=, hdnts=).
        for key in [
            "signature=",
            "password=",
            "session=",
            "passwd=",
            "secret=",
            "cookie=",
            "token=",
            "hdnts=",
            "auth=",
            "sig=",
            "key=",
            "jwt=",
        ] {
            let mut search_from = 0;
            while search_from < cur.len() {
                let low = cur[search_from..].to_ascii_lowercase();
                let Some(rel) = low.find(key) else { break };
                let abs = search_from + rel;
                let prev_ok = abs == 0
                    || cur[..abs]
                        .chars()
                        .next_back()
                        .is_some_and(|c| !c.is_ascii_alphanumeric() && c != '_');
                let val_start = abs + key.len();
                if !prev_ok {
                    search_from = val_start;
                    continue;
                }
                let val_end = cur[val_start..]
                    .find(|c: char| c.is_whitespace() || matches!(c, '&' | ';' | '\'' | '"' | ',' | ')' | '#'))
                    .map_or(cur.len(), |off| val_start + off);
                cur.replace_range(val_start..val_end, "<redacted>");
                search_from = val_start + "<redacted>".len();
            }
        }
        out.push_str(&cur);
    }

    let trimmed = out.trim();
    if trimmed.len() <= STDERR_LOG_TAIL_BYTES {
        return trimmed.to_owned();
    }
    let mut start = trimmed.len() - STDERR_LOG_TAIL_BYTES;
    while start < trimmed.len() && !trimmed.is_char_boundary(start) {
        start += 1;
    }
    trimmed[start..].to_owned()
}

/// Extract container `start: <seconds>` from ffmpeg stderr (`Duration: ..., start: S`).
fn parse_ffmpeg_container_start(stderr: &str) -> Option<f64> {
    stderr
        .lines()
        .find(|l| l.trim_start().starts_with("Duration: "))
        .and_then(|l| l.split(", start: ").nth(1))
        .and_then(|r| r.split(',').next())
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
}

async fn read_stderr_tail(mut stderr: tokio::process::ChildStderr, keep_bytes: usize) -> String {
    let mut tail: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stderr.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                tail.extend_from_slice(&chunk[..n]);
                if tail.len() > keep_bytes * 2 {
                    let drain = tail.len() - keep_bytes;
                    tail.drain(..drain);
                }
            }
        }
    }
    if tail.len() > keep_bytes {
        let drain = tail.len() - keep_bytes;
        tail.drain(..drain);
    }
    String::from_utf8_lossy(&tail).into_owned()
}

/// Run ffmpeg with timeout, `kill_on_drop(true)`, optional isolated HTTP context,
/// and cooperative cancellation channel.
async fn run_ffmpeg_with_ctx(
    args: &[String],
    source: &str,
    http: Option<&HttpCtx>,
    cancel: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<Vec<u8>, String> {
    run_ffmpeg_inner(args, source, http, cancel).await.map(|(buf, _)| buf)
}

async fn run_ffmpeg_inner(
    args: &[String],
    source: &str,
    http: Option<&HttpCtx>,
    mut cancel: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<(Vec<u8>, Option<f64>), String> {
    let ffmpeg = find_ffmpeg_cached().ok_or("ffmpeg not found")?;
    let started = std::time::Instant::now();
    let mut c = cmd(&ffmpeg);
    c.kill_on_drop(true);
    if args.iter().any(|v| v == "-copyts") {
        c.args(["-probesize", "10485760", "-analyzeduration", "2000000"]);
    } else { c.args(PROBE_FLAGS); }
    let input = crate::services::fusion::for_child(&HttpCtx { url: source.to_owned(), headers: http.map(|h| h.headers.clone()).unwrap_or_default() });
    if http.is_some() {
        c.args(http_input_args(&input));
    }
    let mut child = c
        .args(args.iter().map(|a| if a == source { &input.url } else { a }))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("ffmpeg spawn failed: {e}"))?;

    let stdout = child.stdout.take().ok_or("no stdout")?;
    let stderr = child.stderr.take().ok_or("no stderr")?;
    let mut buf = Vec::new();
    let read_fut = async {
        let stdout_fut = async {
            stdout.take(16 * 1024 * 1024 + 1).read_to_end(&mut buf).await.map_err(|e| format!("read failed: {e}"))?;
            if buf.len() > 16 * 1024 * 1024 { return Err("subtitle limit".into()); }
            Ok::<(), String>(())
        };
        let (out_res, err_tail) = tokio::join!(stdout_fut, read_stderr_tail(stderr, 4096));
        out_res?;
        let container_start = parse_ffmpeg_container_start(&err_tail);
        if !child.wait().await.is_ok_and(|status| status.success()) {
            let redacted = redact_ffmpeg_stderr(&err_tail);
            if !redacted.is_empty() {
                tracing::warn!(
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    stderr = %redacted,
                    "ffmpeg: subtitle extraction failed"
                );
            }
            return Err("subtitle extraction failed".into());
        }
        if !err_tail.is_empty() {
            let redacted = redact_ffmpeg_stderr(&err_tail);
            if !redacted.is_empty() {
                tracing::debug!(
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    stderr = %redacted,
                    "ffmpeg: subtitle stderr"
                );
            }
        }
        Ok::<(Vec<u8>, Option<f64>), String>((buf, container_start))
    };
    let budget = timeout_for_size(source_size(source));
    let res = if let Some(ref mut rx) = cancel {
        tokio::select! {
            r = tokio::time::timeout(budget, read_fut) => Some(r),
            _ = rx.changed() => {
                let _ = child.kill().await;
                None
            }
        }
    } else {
        Some(tokio::time::timeout(budget, read_fut).await)
    };
    match res {
        None => Err(String::new()), // cancelled cleanly
        Some(Ok(Ok(ok))) => Ok(ok),
        Some(Ok(Err(e))) => {
            tracing::warn!(elapsed_ms = started.elapsed().as_millis() as u64, error = %e, "ffmpeg: read error");
            Err(e)
        }
        Some(Err(_)) => {
            let _ = child.kill().await;
            tracing::warn!(elapsed_ms = started.elapsed().as_millis() as u64, "ffmpeg: timed out");
            Err("ffmpeg timed out — the file may be unreadable or the subtitle codec unsupported".into())
        }
    }
}

// ---------------------------------------------------------------------------
// Character encoding detection & Turkish Windows-1254 / mojibake repair
// ---------------------------------------------------------------------------

/// Windows-1254 (Turkish) 0x80..=0xFF mapping (adapted from `references/skystream`
/// `subtitle_code_pages.dart`, GPL-3.0).
const CP1254: [char; 128] = [
    '\u{20AC}', '\u{FFFD}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{FFFD}', '\u{FFFD}', '\u{FFFD}',
    '\u{FFFD}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{FFFD}', '\u{FFFD}', '\u{0178}',
    '\u{00A0}', '\u{00A1}', '\u{00A2}', '\u{00A3}', '\u{00A4}', '\u{00A5}', '\u{00A6}', '\u{00A7}',
    '\u{00A8}', '\u{00A9}', '\u{00AA}', '\u{00AB}', '\u{00AC}', '\u{00AD}', '\u{00AE}', '\u{00AF}',
    '\u{00B0}', '\u{00B1}', '\u{00B2}', '\u{00B3}', '\u{00B4}', '\u{00B5}', '\u{00B6}', '\u{00B7}',
    '\u{00B8}', '\u{00B9}', '\u{00BA}', '\u{00BB}', '\u{00BC}', '\u{00BD}', '\u{00BE}', '\u{00BF}',
    '\u{00C0}', '\u{00C1}', '\u{00C2}', '\u{00C3}', '\u{00C4}', '\u{00C5}', '\u{00C6}', '\u{00C7}',
    '\u{00C8}', '\u{00C9}', '\u{00CA}', '\u{00CB}', '\u{00CC}', '\u{00CD}', '\u{00CE}', '\u{00CF}',
    '\u{011E}', '\u{00D1}', '\u{00D2}', '\u{00D3}', '\u{00D4}', '\u{00D5}', '\u{00D6}', '\u{00D7}',
    '\u{00D8}', '\u{00D9}', '\u{00DA}', '\u{00DB}', '\u{00DC}', '\u{0130}', '\u{015E}', '\u{00DF}',
    '\u{00E0}', '\u{00E1}', '\u{00E2}', '\u{00E3}', '\u{00E4}', '\u{00E5}', '\u{00E6}', '\u{00E7}',
    '\u{00E8}', '\u{00E9}', '\u{00EA}', '\u{00EB}', '\u{00EC}', '\u{00ED}', '\u{00EE}', '\u{00EF}',
    '\u{011F}', '\u{00F1}', '\u{00F2}', '\u{00F3}', '\u{00F4}', '\u{00F5}', '\u{00F6}', '\u{00F7}',
    '\u{00F8}', '\u{00F9}', '\u{00FA}', '\u{00FB}', '\u{00FC}', '\u{0131}', '\u{015F}', '\u{00FF}',
];

/// Windows-1252 (Western) 0x80..=0xFF mapping.
const CP1252: [char; 128] = [
    '\u{20AC}', '\u{FFFD}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{FFFD}', '\u{017D}', '\u{FFFD}',
    '\u{FFFD}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{FFFD}', '\u{017E}', '\u{0178}',
    '\u{00A0}', '\u{00A1}', '\u{00A2}', '\u{00A3}', '\u{00A4}', '\u{00A5}', '\u{00A6}', '\u{00A7}',
    '\u{00A8}', '\u{00A9}', '\u{00AA}', '\u{00AB}', '\u{00AC}', '\u{00AD}', '\u{00AE}', '\u{00AF}',
    '\u{00B0}', '\u{00B1}', '\u{00B2}', '\u{00B3}', '\u{00B4}', '\u{00B5}', '\u{00B6}', '\u{00B7}',
    '\u{00B8}', '\u{00B9}', '\u{00BA}', '\u{00BB}', '\u{00BC}', '\u{00BD}', '\u{00BE}', '\u{00BF}',
    '\u{00C0}', '\u{00C1}', '\u{00C2}', '\u{00C3}', '\u{00C4}', '\u{00C5}', '\u{00C6}', '\u{00C7}',
    '\u{00C8}', '\u{00C9}', '\u{00CA}', '\u{00CB}', '\u{00CC}', '\u{00CD}', '\u{00CE}', '\u{00CF}',
    '\u{00D0}', '\u{00D1}', '\u{00D2}', '\u{00D3}', '\u{00D4}', '\u{00D5}', '\u{00D6}', '\u{00D7}',
    '\u{00D8}', '\u{00D9}', '\u{00DA}', '\u{00DB}', '\u{00DC}', '\u{00DD}', '\u{00DE}', '\u{00DF}',
    '\u{00E0}', '\u{00E1}', '\u{00E2}', '\u{00E3}', '\u{00E4}', '\u{00E5}', '\u{00E6}', '\u{00E7}',
    '\u{00E8}', '\u{00E9}', '\u{00EA}', '\u{00EB}', '\u{00EC}', '\u{00ED}', '\u{00EE}', '\u{00EF}',
    '\u{00F0}', '\u{00F1}', '\u{00F2}', '\u{00F3}', '\u{00F4}', '\u{00F5}', '\u{00F6}', '\u{00F7}',
    '\u{00F8}', '\u{00F9}', '\u{00FA}', '\u{00FB}', '\u{00FC}', '\u{00FD}', '\u{00FE}', '\u{00FF}',
];

/// Windows-1251 (Cyrillic) 0x80..=0xFF mapping.
const CP1251: [char; 128] = [
    '\u{0402}', '\u{0403}', '\u{201A}', '\u{0453}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{20AC}', '\u{2030}', '\u{0409}', '\u{2039}', '\u{040A}', '\u{040C}', '\u{040B}', '\u{040F}',
    '\u{0452}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{FFFD}', '\u{2122}', '\u{0459}', '\u{203A}', '\u{045A}', '\u{045C}', '\u{045B}', '\u{045F}',
    '\u{00A0}', '\u{040E}', '\u{045E}', '\u{0408}', '\u{00A4}', '\u{0490}', '\u{00A6}', '\u{00A7}',
    '\u{0401}', '\u{00A9}', '\u{0404}', '\u{00AB}', '\u{00AC}', '\u{00AD}', '\u{00AE}', '\u{0407}',
    '\u{00B0}', '\u{00B1}', '\u{0406}', '\u{0456}', '\u{0491}', '\u{00B5}', '\u{00B6}', '\u{00B7}',
    '\u{0451}', '\u{2116}', '\u{0454}', '\u{00BB}', '\u{0458}', '\u{0405}', '\u{0455}', '\u{0457}',
    '\u{0410}', '\u{0411}', '\u{0412}', '\u{0413}', '\u{0414}', '\u{0415}', '\u{0416}', '\u{0417}',
    '\u{0418}', '\u{0419}', '\u{041A}', '\u{041B}', '\u{041C}', '\u{041D}', '\u{041E}', '\u{041F}',
    '\u{0420}', '\u{0421}', '\u{0422}', '\u{0423}', '\u{0424}', '\u{0425}', '\u{0426}', '\u{0427}',
    '\u{0428}', '\u{0429}', '\u{042A}', '\u{042B}', '\u{042C}', '\u{042D}', '\u{042E}', '\u{042F}',
    '\u{0430}', '\u{0431}', '\u{0432}', '\u{0433}', '\u{0434}', '\u{0435}', '\u{0436}', '\u{0437}',
    '\u{0438}', '\u{0439}', '\u{043A}', '\u{043B}', '\u{043C}', '\u{043D}', '\u{043E}', '\u{043F}',
    '\u{0440}', '\u{0441}', '\u{0442}', '\u{0443}', '\u{0444}', '\u{0445}', '\u{0446}', '\u{0447}',
    '\u{0448}', '\u{0449}', '\u{044A}', '\u{044B}', '\u{044C}', '\u{044D}', '\u{044E}', '\u{044F}',
];

/// Windows-1250 (Central European) 0x80..=0xFF mapping.
const CP1250: [char; 128] = [
    '\u{20AC}', '\u{FFFD}', '\u{201A}', '\u{FFFD}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{FFFD}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{015A}', '\u{0164}', '\u{017D}', '\u{0179}',
    '\u{FFFD}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{FFFD}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{015B}', '\u{0165}', '\u{017E}', '\u{017A}',
    '\u{00A0}', '\u{02C7}', '\u{02D8}', '\u{0141}', '\u{00A4}', '\u{0104}', '\u{00A6}', '\u{00A7}',
    '\u{00A8}', '\u{00A9}', '\u{015E}', '\u{00AB}', '\u{00AC}', '\u{00AD}', '\u{00AE}', '\u{017B}',
    '\u{00B0}', '\u{00B1}', '\u{02DB}', '\u{0142}', '\u{00B4}', '\u{00B5}', '\u{00B6}', '\u{00B7}',
    '\u{00B8}', '\u{0105}', '\u{015F}', '\u{00BB}', '\u{013D}', '\u{02DD}', '\u{013E}', '\u{017C}',
    '\u{0154}', '\u{00C1}', '\u{00C2}', '\u{0102}', '\u{00C4}', '\u{0139}', '\u{0106}', '\u{00C7}',
    '\u{010C}', '\u{00C9}', '\u{0118}', '\u{00CB}', '\u{011A}', '\u{00CD}', '\u{00CE}', '\u{010E}',
    '\u{0110}', '\u{0143}', '\u{0147}', '\u{00D3}', '\u{00D4}', '\u{0150}', '\u{00D6}', '\u{00D7}',
    '\u{0158}', '\u{016E}', '\u{00DA}', '\u{0170}', '\u{00DC}', '\u{00DD}', '\u{0162}', '\u{00DF}',
    '\u{0155}', '\u{00E1}', '\u{00E2}', '\u{0103}', '\u{00E4}', '\u{013A}', '\u{0107}', '\u{00E7}',
    '\u{010D}', '\u{00E9}', '\u{0119}', '\u{00EB}', '\u{011B}', '\u{00ED}', '\u{00EE}', '\u{010F}',
    '\u{0111}', '\u{0144}', '\u{0148}', '\u{00F3}', '\u{00F4}', '\u{0151}', '\u{00F6}', '\u{00F7}',
    '\u{0159}', '\u{016F}', '\u{00FA}', '\u{0171}', '\u{00FC}', '\u{00FD}', '\u{0163}', '\u{02D9}',
];

fn decode_codepage(bytes: &[u8], table: &[char; 128]) -> String {
    let mut s = String::with_capacity(bytes.len() + bytes.len() / 8);
    for &b in bytes {
        if b < 0x80 {
            s.push(b as char);
        } else {
            s.push(table[(b - 0x80) as usize]);
        }
    }
    s
}

fn decode_utf16(bytes: &[u8], big_endian: bool) -> String {
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let u = if big_endian { u16::from_be_bytes([pair[0], pair[1]]) } else { u16::from_le_bytes([pair[0], pair[1]]) };
        units.push(u);
    }
    String::from_utf16_lossy(&units)
}

/// Repairs double-encoded UTF-8 mojibake frequently seen in Turkish subtitles
/// (`Ã§→ç`, `Ä±→ı`, `ÅŸ→ş`, `ÄŸ→ğ`, `Ã¶→ö`, `Ã¼→ü`, `Ä°→İ`, `Åž→Ş`, `Äž→Ğ`).
pub fn repair_turkish_mojibake(s: &str) -> String {
    const MARKERS: &[&str] = &["Ä±", "ÅŸ", "ÄŸ", "Ã§", "Ã¶", "Ã¼", "Ä°", "Åž", "Äž", "Ã‡", "Ã–", "Ãœ"];
    let hits: usize = MARKERS.iter().map(|m| s.matches(m).count()).sum();
    if hits < 3 {
        return s.to_string();
    }
    s.replace("Ä±", "ı")
        .replace("ÅŸ", "ş")
        .replace("ÄŸ", "ğ")
        .replace("Ã§", "ç")
        .replace("Ã¶", "ö")
        .replace("Ã¼", "ü")
        .replace("Ä°", "İ")
        .replace("Åž", "Ş")
        .replace("Äž", "Ğ")
        .replace("Ã‡", "Ç")
        .replace("Ã–", "Ö")
        .replace("Ãœ", "Ü")
}

/// Decodes raw subtitle bytes to clean UTF-8.
///
/// Priority:
/// 1. UTF-8 / UTF-16 BOM
/// 2. Strict UTF-8 (+ Turkish double-encoding mojibake repair)
/// 3. Explicit `encoding_hint` (from settings: `cp1254`, `iso-8859-9`, `cp1252`, `cp1251`, `cp1250`, etc.)
/// 4. Heuristic Turkish (`Windows-1254`) vs Western (`Windows-1252`) detection:
///    bytes `0xFD (ı)`, `0xFE (ş)`, `0xF0 (ğ)`, `0xDD (İ)`, `0xDE (Ş)`, `0xD0 (Ğ)`
///    are rare Icelandic/Eth/Thorn letters in Western text (`ý/þ/ð`) but very common in Turkish.
pub fn decode_subtitle_bytes(bytes: &[u8], encoding_hint: &str, prefer_turkish: bool) -> String {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return repair_turkish_mojibake(&String::from_utf8_lossy(&bytes[3..]));
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        return decode_utf16(&bytes[2..], false);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        return decode_utf16(&bytes[2..], true);
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        return repair_turkish_mojibake(s);
    }
    let hint = encoding_hint.trim().to_ascii_lowercase();
    let table: &[char; 128] = match hint.as_str() {
        "cp1254" | "windows-1254" | "iso-8859-9" | "latin5" | "turkish" => &CP1254,
        "cp1252" | "windows-1252" | "iso-8859-1" => &CP1252,
        "cp1251" | "windows-1251" => &CP1251,
        "cp1250" | "windows-1250" | "iso-8859-2" => &CP1250,
        _ => {
            // Heuristic: count Turkish-exclusive CP1254 codepoints vs Western-typical bytes.
            let tr_exclusive = bytes.iter().filter(|&&b| matches!(b, 0xD0 | 0xDD | 0xDE | 0xF0 | 0xFD | 0xFE)).count();
            let tr_shared = bytes.iter().filter(|&&b| matches!(b, 0xC7 | 0xD6 | 0xDC | 0xE7 | 0xF6 | 0xFC)).count();
            let west_accent = bytes.iter().filter(|&&b| matches!(b, 0xE0 | 0xE1 | 0xE8 | 0xE9 | 0xEA | 0xED | 0xF1 | 0xF3 | 0xFA)).count();
            if prefer_turkish || (tr_exclusive >= 2 && tr_exclusive + tr_shared >= west_accent) {
                &CP1254
            } else {
                &CP1252
            }
        }
    };
    decode_codepage(bytes, table)
}

/// Checks whether a decoded Turkish subtitle looks genuinely Turkish (not mojibake).
pub fn looks_healthy_turkish(text: &str) -> bool {
    let bad = text.matches('\u{FFFD}').count()
        + text.matches('ð').count()
        + text.matches('þ').count()
        + text.matches('ý').count();
    bad <= 2
}

// ---------------------------------------------------------------------------
// Tag Anchoring & Safe Markup Preservation
// ---------------------------------------------------------------------------

/// A cue's text decomposed into immutable leading structural tags (e.g.
/// `{\an8\pos(640,120)\fad(200,200)}`), placeholder-indexed inline formatting
/// tags (`<t0>...</t1>`), and clean translatable text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AnchoredText {
    /// Leading ASS/SRT structural override block preserved verbatim at the start.
    pub lead_tags: String,
    /// Ordered list of inline markup tags replaced by `<t0>`, `<t1>`, ... in `plain_with_tokens`.
    pub inline_tags: Vec<String>,
    /// Text sent to translation (uses `\n` for line breaks; optional `<tN>` inline placeholders).
    pub translatable: String,
    /// Clean plain text without any placeholders (used by simple MT or fallback).
    pub plain: String,
    /// False for vector drawings (`\p1`..`\p9`) or tag-only effect lines that must NOT be translated.
    pub should_translate: bool,
    /// Original raw text (returned verbatim when `should_translate == false`).
    pub raw: String,
}

/// Returns true if the ASS override block (without outer `{}`) contains a vector drawing command `\p1`..`\p9`.
fn is_drawing_override(block: &str) -> bool {
    let bytes = block.as_bytes();
    for i in 0..bytes.len().saturating_sub(2) {
        if bytes[i] == b'\\' && bytes[i + 1] == b'p' && bytes[i + 2].is_ascii_digit() && bytes[i + 2] != b'0' {
            // Make sure it isn't `\pos` or `\pbo`.
            let next_alpha = bytes.get(i + 2).is_some_and(u8::is_ascii_alphabetic);
            if !next_alpha {
                return true;
            }
        }
    }
    false
}

/// Matches ONLY recognized SRT/VTT HTML-like markup tags so literal dialogue like
/// `"x < 5"` or `"<3"` is NEVER truncated (fixes bug #4).
fn match_known_html_tag(s: &str) -> Option<usize> {
    if !s.starts_with('<') {
        return None;
    }
    let end = s.find('>')?;
    let inner = s[1..end].trim();
    if inner.is_empty() {
        return None;
    }
    let name_part = inner.strip_prefix('/').unwrap_or(inner);
    let name: String = name_part
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase();
    let known = matches!(name.as_str(), "i" | "b" | "u" | "s" | "font" | "c" | "v" | "ruby" | "rt" | "lang");
    known.then_some(end + 1)
}

/// Decomposes raw cue text (ASS, SRT, or VTT) into structural prefix tags,
/// inline formatting tags, and clean translatable text.
pub fn anchor_markup(raw: &str, is_ass: bool) -> AnchoredText {
    let mut out = AnchoredText {
        raw: raw.to_string(),
        should_translate: true,
        ..Default::default()
    };

    // Detect ASS vector drawing lines (\p1..\p9): keep verbatim, never translate!
    if is_ass {
        let mut rest = raw;
        while let Some(a) = rest.find('{') {
            if let Some(b) = rest[a + 1..].find('}') {
                let block = &rest[a + 1..a + 1 + b];
                if is_drawing_override(block) {
                    out.should_translate = false;
                    return out;
                }
                rest = &rest[a + 1 + b + 1..];
            } else {
                break;
            }
        }
    }

    // 1. Peel leading ASS override blocks (`{\an8\pos(...)\fad(...)}`) verbatim.
    let mut idx = 0usize;
    let bytes = raw.as_bytes();
    while idx < bytes.len() && bytes[idx] == b'{' {
        if let Some(rel_end) = raw[idx..].find('}') {
            out.lead_tags.push_str(&raw[idx..idx + rel_end + 1]);
            idx += rel_end + 1;
        } else {
            break;
        }
    }

    // 2. Scan the remainder for inline `{...}` or known `<tag>` markup.
    let body = &raw[idx..];
    let mut i = 0usize;
    let mut with_tokens = String::with_capacity(body.len());
    let mut plain = String::with_capacity(body.len());
    while i < body.len() {
        let rem = &body[i..];
        if rem.starts_with('{') {
            if let Some(rel_end) = rem.find('}') {
                let tag = &rem[..=rel_end];
                let token_id = out.inline_tags.len();
                out.inline_tags.push(tag.to_string());
                let _ = write!(with_tokens, "<t{token_id}>");
                i += rel_end + 1;
                continue;
            }
        }
        if !is_ass && rem.starts_with('<') {
            if let Some(len) = match_known_html_tag(rem) {
                let tag = &rem[..len];
                let token_id = out.inline_tags.len();
                out.inline_tags.push(tag.to_string());
                let _ = write!(with_tokens, "<t{token_id}>");
                i += len;
                continue;
            }
        }
        if is_ass && (rem.starts_with("\\N") || rem.starts_with("\\n")) {
            with_tokens.push('\n');
            plain.push('\n');
            i += 2;
            continue;
        }
        if is_ass && rem.starts_with("\\h") {
            with_tokens.push('\u{00A0}');
            plain.push('\u{00A0}');
            i += 2;
            continue;
        }
        let ch = rem.chars().next().unwrap();
        with_tokens.push(ch);
        plain.push(ch);
        i += ch.len_utf8();
    }

    out.translatable = with_tokens.trim().to_string();
    out.plain = plain.trim().to_string();
    if out.plain.is_empty() {
        out.should_translate = false;
    }
    out
}

/// Reassembles translated text with preserved structural prefix & inline tags.
/// If placeholders `<tN>` were damaged or dropped by the translator, falls back
/// safely to preserving `lead_tags` + stripping stray placeholder fragments so
/// broken braces/tags never leak on screen.
pub fn restore_markup(anchor: &AnchoredText, translated: &str, is_ass: bool) -> String {
    if !anchor.should_translate {
        return anchor.raw.clone();
    }
    let mut body = translated.trim().to_string();
    if !anchor.inline_tags.is_empty() {
        let all_present = (0..anchor.inline_tags.len()).all(|k| body.contains(&format!("<t{k}>")));
        if all_present {
            for (k, tag) in anchor.inline_tags.iter().enumerate() {
                body = body.replace(&format!("<t{k}>"), tag);
            }
        } else {
            // Strip any stray `<tN>` placeholders safely while keeping `lead_tags` intact.
            for k in 0..anchor.inline_tags.len() {
                body = body.replace(&format!("<t{k}>"), "");
            }
        }
    }
    if is_ass {
        body = body.replace("\r\n", "\n").replace('\n', "\\N").replace('\u{00A0}', "\\h");
    }
    if anchor.lead_tags.is_empty() {
        body
    } else {
        format!("{}{}", anchor.lead_tags, body)
    }
}

/// Legacy helper retained for unit-test compatibility; now preserves literal `<`
/// (e.g. `x < 5`, `<3`) and drops `\p1..\p9` vector drawings.
#[cfg(test)]
fn strip_tags(text: &str) -> String {
    let a = anchor_markup(text, text.contains('{') || text.contains("\\N") || text.contains("\\p"));
    if !a.should_translate {
        return String::new();
    }
    a.plain
}

// ---------------------------------------------------------------------------
// Lossless Subtitle Document AST (ASS / SRT / VTT)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubFormat {
    Ass,
    Srt,
    Vtt,
}

impl SubFormat {
    pub fn ext(self) -> &'static str {
        match self {
            Self::Ass => "ass",
            Self::Srt => "srt",
            Self::Vtt => "vtt",
        }
    }
}

/// One translatable cue with full metadata & lossless markup anchors.
#[derive(Clone, Debug)]
pub struct SubCue {
    pub start_ms: u64,
    pub end_ms: u64,
    /// Clean plain text (or placeholder-bearing text during translation).
    pub text: String,
    /// ASS Style name (`"Default"` for SRT/VTT).
    pub style: String,
    /// Lossless markup anchor for restoring `{\pos}`, `{\an8}`, `{\i1}`, `<i>`, etc.
    pub anchor: AnchoredText,
    /// VTT cue settings after end timestamp (e.g. `align:start line:10%`).
    pub vtt_settings: String,
    /// Optional VTT cue identifier line before timestamps.
    pub vtt_id: String,
}

#[derive(Clone, Debug)]
enum AssRecord {
    /// Any header, style, comment, font, graphic, or blank line preserved verbatim.
    Raw(String),
    /// A `Dialogue:` event linked to `cues[cue_idx]`, preserving its exact column layout.
    Dialogue {
        cue_idx: usize,
        fields: Vec<String>,
        start_col: usize,
        end_col: usize,
        text_col: usize,
    },
}

/// Complete lossless subtitle document that round-trips ASS, SRT, and WebVTT
/// without losing headers, styles, actors, margins, effects, drawings, or cue settings.
#[derive(Clone, Debug)]
pub struct SubDoc {
    pub format: SubFormat,
    pub cues: Vec<SubCue>,
    ass_records: Vec<AssRecord>,
    vtt_header: String,
}

impl SubDoc {
    /// Detect format from content & optional filename/extension, decode bytes cleanly,
    /// and parse losslessly.
    pub fn parse_bytes(bytes: &[u8], ext_hint: Option<&str>, encoding_hint: &str, prefer_turkish: bool) -> Result<Self, String> {
        let text = decode_subtitle_bytes(bytes, encoding_hint, prefer_turkish);
        Self::parse_str(&text, ext_hint)
    }

    pub fn parse_str(content: &str, ext_hint: Option<&str>) -> Result<Self, String> {
        let norm = content.trim_start_matches('\u{FEFF}').replace("\r\n", "\n").replace('\r', "\n");
        let trimmed = norm.trim_start();
        let is_vtt = trimmed.starts_with("WEBVTT")
            || ext_hint.is_some_and(|e| e.eq_ignore_ascii_case("vtt"));
        let is_ass = trimmed.contains("[Script Info]")
            || trimmed.contains("[Events]")
            || trimmed.contains("[V4+ Styles]")
            || trimmed.contains("[V4 Styles]")
            || ext_hint.is_some_and(|e| e.eq_ignore_ascii_case("ass") || e.eq_ignore_ascii_case("ssa"));

        if is_ass && !trimmed.starts_with("WEBVTT") {
            parse_ass_doc(&norm)
        } else if is_vtt {
            parse_vtt_doc(&norm)
        } else {
            parse_srt_doc(&norm)
        }
    }

    /// Keep the original ASS event layout even for sparse, out-of-order batches.
    pub(crate) fn subset(&self, mut keep: impl FnMut(&SubCue) -> bool) -> Self {
        let mut out = self.clone();
        let mut indices = Vec::with_capacity(self.cues.len());
        let mut next = 0;
        out.cues.retain(|c| {
            let yes = keep(c);
            indices.push(yes.then_some(next));
            if yes { next += 1; }
            yes
        });
        out.ass_records.retain_mut(|record| match record {
            AssRecord::Raw(_) => true,
            AssRecord::Dialogue { cue_idx, .. } => {
                if let Some(i) = indices[*cue_idx] { *cue_idx = i; true } else { false }
            }
        });
        out
    }

    /// Merge a newer translated window into this cumulative document.
    pub(crate) fn merge_window(&mut self, newer: &SubDoc) {
        if self.format != newer.format {
            *self = newer.clone();
            return;
        }
        let replace_keys: std::collections::HashSet<(u64, u64)> =
            newer.cues.iter().map(|c| (c.start_ms, c.end_ms)).collect();
        let mut indices = Vec::with_capacity(self.cues.len());
        let mut next = 0usize;
        self.cues.retain(|c| {
            let keep = !replace_keys.contains(&(c.start_ms, c.end_ms));
            indices.push(keep.then_some(next));
            if keep {
                next += 1;
            }
            keep
        });
        if self.format == SubFormat::Ass {
            self.ass_records.retain_mut(|record| match record {
                AssRecord::Raw(_) => true,
                AssRecord::Dialogue { cue_idx, .. } => {
                    if let Some(i) = indices[*cue_idx] {
                        *cue_idx = i;
                        true
                    } else {
                        false
                    }
                }
            });
        }
        let base = self.cues.len();
        self.cues.extend(newer.cues.iter().cloned());
        if self.format == SubFormat::Ass {
            for rec in &newer.ass_records {
                if let AssRecord::Dialogue {
                    cue_idx,
                    fields,
                    start_col,
                    end_col,
                    text_col,
                } = rec
                {
                    self.ass_records.push(AssRecord::Dialogue {
                        cue_idx: base + *cue_idx,
                        fields: fields.clone(),
                        start_col: *start_col,
                        end_col: *end_col,
                        text_col: *text_col,
                    });
                }
            }
        }
        let n = self.cues.len();
        let mut order: Vec<usize> = (0..n).collect();
        order.sort_by_key(|&i| self.cues[i].start_ms);
        let mut inv = vec![0usize; n];
        for (new_idx, &old_idx) in order.iter().enumerate() {
            inv[old_idx] = new_idx;
        }
        let old_cues = std::mem::take(&mut self.cues);
        let mut slots: Vec<Option<SubCue>> = old_cues.into_iter().map(Some).collect();
        self.cues = order
            .into_iter()
            .map(|old_idx| slots[old_idx].take().unwrap())
            .collect();
        if self.format == SubFormat::Ass {
            for rec in &mut self.ass_records {
                if let AssRecord::Dialogue { cue_idx, .. } = rec {
                    *cue_idx = inv[*cue_idx];
                }
            }
        }
    }

    /// Apply a lossless time transformation `f(ms) -> new_ms` to every cue.
    pub fn transform_times<F>(&mut self, mut f: F)
    where
        F: FnMut(u64) -> u64,
    {
        for c in &mut self.cues {
            let ns = f(c.start_ms);
            let ne = f(c.end_ms).max(ns.saturating_add(100));
            c.start_ms = ns;
            c.end_ms = ne;
        }
    }

    /// Apply a constant offset (seconds) and optional FPS rate (`t_out = rate * t_in + offset`).
    pub fn apply_affine(&mut self, rate: f64, offset_s: f64) {
        self.transform_times(|ms| {
            let s = (ms as f64 / 1000.0) * rate + offset_s;
            (s.max(0.0) * 1000.0).round() as u64
        });
    }

    /// Serialize back to UTF-8 text preserving ALL headers, styles, actors, drawings, and tags.
    pub fn render(&self) -> String {
        match self.format {
            SubFormat::Ass => self.render_ass(),
            SubFormat::Srt => self.render_srt(),
            SubFormat::Vtt => self.render_vtt(),
        }
    }

    fn render_ass(&self) -> String {
        let mut out = String::with_capacity(self.ass_records.len() * 80);
        for rec in &self.ass_records {
            match rec {
                AssRecord::Raw(line) => {
                    out.push_str(line);
                    out.push('\n');
                }
                AssRecord::Dialogue { cue_idx, fields, start_col, end_col, text_col } => {
                    let cue = &self.cues[*cue_idx];
                    let restored = restore_markup(&cue.anchor, &cue.text, true);
                    out.push_str("Dialogue: ");
                    for (col, val) in fields.iter().enumerate() {
                        if col > 0 {
                            out.push(',');
                        }
                        if col == *start_col {
                            out.push_str(&ms_to_ass(cue.start_ms));
                        } else if col == *end_col {
                            out.push_str(&ms_to_ass(cue.end_ms));
                        } else if col == *text_col {
                            out.push_str(&restored);
                        } else {
                            out.push_str(val);
                        }
                    }
                    out.push('\n');
                }
            }
        }
        out
    }

    fn render_srt(&self) -> String {
        let mut out = String::with_capacity(self.cues.len() * 90);
        for (i, c) in self.cues.iter().enumerate() {
            let restored = restore_markup(&c.anchor, &c.text, false);
            let _ = writeln!(out, "{}\n{} --> {}\n{}\n", i + 1, ms_to_srt(c.start_ms), ms_to_srt(c.end_ms), restored);
        }
        out
    }

    fn render_vtt(&self) -> String {
        let mut out = String::with_capacity(self.vtt_header.len() + self.cues.len() * 96);
        if self.vtt_header.trim().is_empty() {
            out.push_str("WEBVTT\n\n");
        } else {
            out.push_str(&self.vtt_header);
            if !out.ends_with("\n\n") {
                if !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push('\n');
            }
        }
        for c in &self.cues {
            if !c.vtt_id.is_empty() {
                out.push_str(&c.vtt_id);
                out.push('\n');
            }
            let restored = restore_markup(&c.anchor, &c.text, false);
            if c.vtt_settings.is_empty() {
                let _ = writeln!(out, "{} --> {}\n{}\n", ms_to_vtt(c.start_ms), ms_to_vtt(c.end_ms), restored);
            } else {
                let _ = writeln!(out, "{} --> {} {}\n{}\n", ms_to_vtt(c.start_ms), ms_to_vtt(c.end_ms), c.vtt_settings, restored);
            }
        }
        out
    }

    /// Write atomically (`.part` + rename) so `mpv sub-reload` never reads a half-written file.
    pub fn write_atomic(&self, path: &std::path::Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("mkdir failed: {e}"))?;
        }
        let content = self.render();
        static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let tmp = path.with_extension(format!("{}.{}.part", std::process::id(), SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        std::fs::write(&tmp, content.as_bytes()).map_err(|e| { let _ = std::fs::remove_file(&tmp); format!("write temp failed: {e}") })?;
        // `rename` replaces the target (MoveFileExW REPLACE_EXISTING on Windows),
        // so a reader never sees a half-written file. A reader holding the file
        // without delete sharing can block it briefly: retry, never write in place.
        let mut last = None;
        for i in 0..5 {
            match std::fs::rename(&tmp, path) {
                Ok(()) => return Ok(()),
                Err(e) => last = Some(e),
            }
            std::thread::sleep(std::time::Duration::from_millis(20 << i));
        }
        let _ = std::fs::remove_file(&tmp);
        Err(format!("replace failed: {}", last.map(|e| e.to_string()).unwrap_or_default()))
    }
}

fn parse_ass_doc(content: &str) -> Result<SubDoc, String> {
    const DEFAULT_FORMAT: &[&str] = &["layer", "start", "end", "style", "name", "marginl", "marginr", "marginv", "effect", "text"];
    let mut format: Vec<String> = DEFAULT_FORMAT.iter().map(|s| (*s).to_string()).collect();
    let mut in_events = false;
    let mut records = Vec::new();
    let mut cues = Vec::new();

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_events = trimmed.eq_ignore_ascii_case("[events]");
            records.push(AssRecord::Raw(line.to_string()));
            continue;
        }
        if in_events {
            if let Some(rest) = trimmed.strip_prefix("Format:").or_else(|| trimmed.strip_prefix("format:")) {
                let cols: Vec<String> = rest.split(',').map(|s| s.trim().to_ascii_lowercase()).collect();
                if cols.len() >= 4 {
                    format = cols;
                }
                records.push(AssRecord::Raw(line.to_string()));
                continue;
            }
            if let Some(rest) = line.strip_prefix("Dialogue:") {
                let n = format.len();
                let parts: Vec<String> = rest.trim_start().splitn(n, ',').map(str::to_string).collect();
                if parts.len() == n {
                    let col = |name: &str| format.iter().position(|c| c == name);
                    let start_col = col("start").unwrap_or(1);
                    let end_col = col("end").unwrap_or(2);
                    let style_col = col("style").unwrap_or(3);
                    let text_col = col("text").unwrap_or(n - 1);
                    let start_ms = ass_time_to_ms(parts[start_col].trim());
                    let end_ms = ass_time_to_ms(parts[end_col].trim());
                    let raw_text = &parts[text_col];
                    let anchor = anchor_markup(raw_text, true);
                    let cue_idx = cues.len();
                    cues.push(SubCue {
                        start_ms,
                        end_ms,
                        text: if anchor.inline_tags.is_empty() { anchor.plain.clone() } else { anchor.translatable.clone() },
                        style: parts[style_col].trim().to_string(),
                        anchor,
                        vtt_settings: String::new(),
                        vtt_id: String::new(),
                    });
                    records.push(AssRecord::Dialogue { cue_idx, fields: parts, start_col, end_col, text_col });
                    continue;
                }
            }
        }
        records.push(AssRecord::Raw(line.to_string()));
    }
    Ok(SubDoc { format: SubFormat::Ass, cues, ass_records: records, vtt_header: String::new() })
}

fn parse_timing_line(line: &str) -> Option<(u64, u64, String)> {
    let (a, rest) = line.split_once("-->")?;
    let start = flexible_time_to_ms(a.trim())?;
    let rest = rest.trim();
    let mut parts = rest.splitn(2, char::is_whitespace);
    let end_tok = parts.next()?;
    let end = flexible_time_to_ms(end_tok)?;
    let settings = parts.next().map(|s| s.trim().to_string()).unwrap_or_default();
    Some((start, end, settings))
}

fn parse_cue_blocks(lines: &[&str], start_idx: usize) -> Vec<SubCue> {
    let mut cues = Vec::new();
    let mut i = start_idx;
    while i < lines.len() {
        let cur = lines[i].trim();
        if cur.is_empty() {
            i += 1;
            continue;
        }
        // Skip VTT NOTE / STYLE / REGION blocks.
        if cur.starts_with("NOTE") || cur.starts_with("STYLE") || cur.starts_with("REGION") {
            i += 1;
            while i < lines.len() && !lines[i].trim().is_empty() {
                i += 1;
            }
            continue;
        }
        let (vtt_id, timing) = if let Some(t) = parse_timing_line(cur) {
            i += 1;
            (String::new(), t)
        } else if i + 1 < lines.len() {
            if let Some(t) = parse_timing_line(lines[i + 1].trim()) {
                let id = cur.to_string();
                i += 2;
                (id, t)
            } else {
                i += 1;
                continue;
            }
        } else {
            i += 1;
            continue;
        };

        let mut text_lines = Vec::new();
        while i < lines.len() {
            let l = lines[i].trim();
            if l.is_empty() || parse_timing_line(l).is_some() {
                break;
            }
            // Handle SRT files that omit blank line between cues (numeric counter + next line timing).
            if l.chars().all(|c| c.is_ascii_digit()) && i + 1 < lines.len() && parse_timing_line(lines[i + 1].trim()).is_some() {
                break;
            }
            text_lines.push(l);
            i += 1;
        }
        if text_lines.is_empty() || timing.1 <= timing.0 {
            continue;
        }
        let raw = text_lines.join("\n");
        let anchor = anchor_markup(&raw, false);
        let text = if anchor.inline_tags.is_empty() { anchor.plain.clone() } else { anchor.translatable.clone() };
        cues.push(SubCue {
            start_ms: timing.0,
            end_ms: timing.1,
            text,
            style: "Default".into(),
            anchor,
            vtt_settings: timing.2,
            vtt_id,
        });
    }
    cues
}

fn parse_srt_doc(content: &str) -> Result<SubDoc, String> {
    let lines: Vec<&str> = content.lines().collect();
    let cues = parse_cue_blocks(&lines, 0);
    Ok(SubDoc { format: SubFormat::Srt, cues, ass_records: Vec::new(), vtt_header: String::new() })
}

fn parse_vtt_doc(content: &str) -> Result<SubDoc, String> {
    let lines: Vec<&str> = content.lines().collect();
    let mut header = String::new();
    let mut i = 0usize;
    if lines.first().is_some_and(|l| l.trim_start().starts_with("WEBVTT")) {
        header.push_str(lines[0]);
        header.push('\n');
        i = 1;
        while i < lines.len() {
            let l = lines[i].trim();
            if l.is_empty() || parse_timing_line(l).is_some() {
                break;
            }
            header.push_str(lines[i]);
            header.push('\n');
            i += 1;
        }
    }
    let cues = parse_cue_blocks(&lines, i);
    Ok(SubDoc { format: SubFormat::Vtt, cues, ass_records: Vec::new(), vtt_header: header })
}

// ---------------------------------------------------------------------------
// HLS WebVTT Playlist (`#EXTM3U` + `X-TIMESTAMP-MAP`) Stitching
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct HlsSubSegment {
    pub url: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub reset: bool,
}

/// Parses an HLS media subtitle playlist (`#EXTM3U`) into segment URLs.
/// Returns `None` if `text` is not an HLS subtitle media playlist (or is a master playlist).
pub fn parse_hls_sub_playlist(text: &str, base_url: &str) -> Option<Vec<HlsSubSegment>> {
    let trimmed = text.trim_start_matches('\u{FEFF}').trim_start();
    if !trimmed.starts_with("#EXTM3U") {
        return None;
    }
    let base = reqwest::Url::parse(base_url).ok()?;
    let mut segments = Vec::new();

    let (mut at,mut pending,mut reset)=(0.0f64,None,false);
    for raw in trimmed.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(d)=line.strip_prefix("#EXTINF:") {
            pending=Some(d.split(',').next()?.trim().parse::<f64>().ok().filter(|v|v.is_finite() && *v>0.)?);
        }
        if line=="#EXT-X-DISCONTINUITY" {reset=true;}
        if line.starts_with("#EXT-X-STREAM-INF:") || line.starts_with("#EXT-X-BYTERANGE") || (line.starts_with("#EXT-X-KEY") && !line.contains("METHOD=NONE")) {
            return None;
        }
        if !line.starts_with('#') {
            let start_ms=(at*1000.).round() as u64;
            at+=pending.take()?;
            segments.push(HlsSubSegment { url: base.join(line).ok()?.to_string(), start_ms,
                end_ms:(at*1000.).round() as u64, reset });
            reset=false;
        }
    }
    (!segments.is_empty()).then_some(segments)
}

#[derive(Clone, Copy, Debug)]
struct VttTimestampMap {
    mpeg_ts: i64,
    local_ms: i64,
}

impl VttTimestampMap {
    fn parse(vtt: &str) -> Option<Self> {
        for line in vtt.lines().take(12) {
            let l = line.trim();
            if let Some(rest) = l.strip_prefix("X-TIMESTAMP-MAP=") {
                let (mut mpeg_ts, mut local_ms) = (None, 0i64);
                for part in rest.split(',') {
                    let Some((k, v)) = part.split_once(':') else { continue };
                    match k.trim().to_ascii_uppercase().as_str() {
                        "MPEGTS" => mpeg_ts = v.trim().parse::<i64>().ok().filter(|n| (0..1i64<<33).contains(n)),
                        "LOCAL" => local_ms = flexible_time_to_ms(v.trim()).unwrap_or(0) as i64,
                        _ => {}
                    }
                }
                return mpeg_ts.map(|m| Self { mpeg_ts: m, local_ms });
            }
        }
        None
    }

    /// 33-bit 90 kHz MPEG-2 timestamp wrap-around offset relative to `reference`.
    fn offset_ms_from(self, reference: Self) -> i64 {
        const WRAP: i64 = 1i64 << 33;
        let mut ticks = self.mpeg_ts - reference.mpeg_ts;
        if ticks > WRAP / 2 {
            ticks -= WRAP;
        } else if ticks < -WRAP / 2 {
            ticks += WRAP;
        }
        (ticks / 90) - (self.local_ms - reference.local_ms)
    }
}

/// `KEY=VALUE,KEY="quoted, value"` attribute list of an HLS tag.
pub(crate) fn hls_attrs(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = s;
    while !rest.is_empty() {
        let Some((k, after)) = rest.split_once('=') else { break };
        let (v, next) = if let Some(q) = after.strip_prefix('"') {
            match q.split_once('"') {
                Some((v, n)) => (v, n.strip_prefix(',').unwrap_or(n)),
                None => (q, ""),
            }
        } else {
            after.split_once(',').unwrap_or((after, ""))
        };
        out.push((k.trim().to_ascii_uppercase(), v.to_string()));
        rest = next;
    }
    out
}

/// The WebVTT subtitle rendition of an HLS master playlist that belongs to
/// the same presentation as the video: one `SUBTITLES` group shared by every
/// variant (several groups: which one plays is unknown, `None`), not forced,
/// `DEFAULT=YES` first, transcription (SDH) last. Its language does not
/// matter: only the timing is used.
pub fn pick_hls_sub_rendition(master: &str, base_url: &str) -> Option<String> {
    let text = master.trim_start_matches('\u{FEFF}').trim_start();
    if !text.starts_with("#EXTM3U") {
        return None;
    }
    let mut groups = std::collections::BTreeSet::new();
    let mut variants = 0usize;
    let mut renditions: Vec<Vec<(String, String)>> = Vec::new();
    for l in text.lines().map(str::trim) {
        if let Some(a) = l.strip_prefix("#EXT-X-STREAM-INF:") {
            variants += 1;
            groups.insert(hls_attrs(a).into_iter().find(|(k, _)| k == "SUBTITLES").map(|(_, v)| v));
        } else if let Some(a) = l.strip_prefix("#EXT-X-MEDIA:") {
            let a = hls_attrs(a);
            if a.iter().any(|(k, v)| k == "TYPE" && v == "SUBTITLES") {
                renditions.push(a);
            }
        }
    }
    if variants == 0 || groups.len() != 1 {
        return None;
    }
    let group = groups.into_iter().next().flatten()?;
    let get = |a: &[(String, String)], key: &str| a.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone()).unwrap_or_default();
    let uri = renditions
        .iter()
        .filter(|a| get(a, "GROUP-ID") == group && !get(a, "URI").is_empty() && !get(a, "FORCED").eq_ignore_ascii_case("YES"))
        .min_by_key(|a| (get(a, "CHARACTERISTICS").contains("transcribes-spoken-dialog"), !get(a, "DEFAULT").eq_ignore_ascii_case("YES")))
        .map(|a| get(a, "URI"))?;
    reqwest::Url::parse(base_url).ok()?.join(&uri).ok().map(|u| u.to_string())
}

/// One media segment of a subtitle playlist on the playlist's timeline.
#[derive(Clone, Debug, PartialEq)]
pub struct HlsTimedSegment {
    pub url: String,
    pub start_s: f64,
    pub dur_s: f64,
}

/// A complete (VOD) subtitle media playlist with its timeline. `None`: a
/// master or live playlist, a discontinuity (the timeline breaks), a segment
/// without `#EXTINF`, or byte ranges / encryption.
pub fn parse_hls_sub_timeline(text: &str, base_url: &str) -> Option<Vec<HlsTimedSegment>> {
    let text = text.trim_start_matches('\u{FEFF}').trim_start();
    if !text.starts_with("#EXTM3U") {
        return None;
    }
    let base = reqwest::Url::parse(base_url).ok()?;
    let (mut out, mut at, mut pending, mut ended) = (Vec::new(), 0.0f64, None::<f64>, false);
    for l in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if l.starts_with("#EXT-X-STREAM-INF") || l.starts_with("#EXT-X-DISCONTINUITY") || l.starts_with("#EXT-X-BYTERANGE") || (l.starts_with("#EXT-X-KEY") && !l.contains("METHOD=NONE")) {
            return None;
        }
        if let Some(d) = l.strip_prefix("#EXTINF:") {
            pending = Some(d.split(',').next()?.trim().parse::<f64>().ok().filter(|d| d.is_finite() && *d > 0.0)?);
        } else if l == "#EXT-X-ENDLIST" {
            ended = true;
        } else if !l.starts_with('#') {
            let dur = pending.take()?;
            out.push(HlsTimedSegment { url: base.join(l).ok()?.to_string(), start_s: at, dur_s: dur });
            at += dur;
        }
    }
    (ended && !out.is_empty()).then_some(out)
}

/// Cues of sampled WebVTT segments placed on the playlist timeline, which is
/// the player's (VOD, no discontinuity). Two time bases are tried:
/// cue times as they stand (one `X-TIMESTAMP-MAP` for the whole
/// presentation), or segment-relative times (each segment's map anchors its
/// local time to its own start). A base counts only when ≥ 90 % of the cues
/// fall in their segment (±1 s); both fitting with different answers, or
/// neither: `None` (ambiguous time base, no reference).
pub fn hls_vtt_reference(segments: &[(HlsTimedSegment, String)]) -> Option<SubDoc> {
    struct Seg { start: f64, end: f64, map: Option<VttTimestampMap>, cues: Vec<SubCue> }
    let segs: Vec<Seg> = segments
        .iter()
        .filter_map(|(s, text)| {
            let doc = SubDoc::parse_str(text, Some("vtt")).ok()?;
            Some(Seg { start: s.start_s, end: s.start_s + s.dur_s, map: VttTimestampMap::parse(text), cues: doc.cues })
        })
        .collect();
    let total: usize = segs.iter().map(|s| s.cues.len()).sum();
    if total < 10 {
        return None;
    }
    let fits = |shift: &dyn Fn(&Seg) -> Option<f64>| -> Option<Vec<(f64, f64, usize, usize)>> {
        let mut placed = Vec::with_capacity(total);
        let mut inside = 0usize;
        for (si, s) in segs.iter().enumerate() {
            let d = shift(s)?;
            for (ci, c) in s.cues.iter().enumerate() {
                let (a, b) = (c.start_ms as f64 / 1000.0 + d, c.end_ms as f64 / 1000.0 + d);
                if b >= s.start - 1.0 && a <= s.end + 1.0 {
                    inside += 1;
                }
                placed.push((a, b, si, ci));
            }
        }
        (inside * 10 >= total * 9).then_some(placed)
    };
    let as_is = fits(&|_| Some(0.0));
    // Segment-relative: local 0 of segment i at MPEGTS_i, which sits at the
    // segment's start plus one presentation-wide PTS origin `p0`.
    let origin = |s: &Seg| s.map.map(|m| m.mpeg_ts as f64 / 90_000.0 - m.local_ms as f64 / 1000.0 - s.start);
    let mut p0s: Vec<f64> = segs.iter().map(origin).collect::<Option<Vec<f64>>>().unwrap_or_default();
    p0s.sort_by(f64::total_cmp);
    let relative = (!p0s.is_empty() && p0s[p0s.len() - 1] - p0s[0] <= 0.5)
        .then(|| p0s[p0s.len() / 2])
        .and_then(|p0| fits(&|s: &Seg| s.map.map(|m| m.mpeg_ts as f64 / 90_000.0 - m.local_ms as f64 / 1000.0 - p0)));
    let placed = match (as_is, relative) {
        (Some(a), Some(r)) => {
            if a.iter().zip(&r).any(|(x, y)| (x.0 - y.0).abs() > 0.1) {
                return None;
            }
            a
        }
        (Some(a), None) => a,
        (None, Some(r)) => r,
        (None, None) => return None,
    };
    let mut seen = std::collections::HashSet::new();
    let mut cues: Vec<SubCue> = Vec::with_capacity(placed.len());
    for (a, b, si, ci) in placed {
        let mut c = segs[si].cues[ci].clone();
        c.start_ms = (a.max(0.0) * 1000.0).round() as u64;
        c.end_ms = (b.max(0.0) * 1000.0).round() as u64;
        if seen.insert((c.start_ms, c.end_ms, c.anchor.plain.clone())) {
            cues.push(c);
        }
    }
    cues.sort_by_key(|c| c.start_ms);
    Some(SubDoc { format: SubFormat::Vtt, cues, ass_records: Vec::new(), vtt_header: "WEBVTT\n".into() })
}

/// Stitches multiple HLS WebVTT segments into one deduplicated `SubDoc`.
pub fn join_hls_vtt_segments(segments:&[HlsSubSegment], texts:&[String]) -> Option<SubDoc> {
    if segments.len()!=texts.len() { return None; }
    let mut reference=None;
    let mut base=0i64;
    let mut seen=std::collections::HashSet::new();
    let mut cues=Vec::new();
    for (seg,text) in segments.iter().zip(texts) {
        if seg.reset {
            reference=None;
            base=seg.start_ms as i64;
        }
        let map=VttTimestampMap::parse(text);
        if map.is_none() && text.contains("X-TIMESTAMP-MAP") { return None; }
        let shift=if let Some(m)=map {
            base+m.offset_ms_from(*reference.get_or_insert(m))
        } else { base };
        if !text.trim_start_matches('\u{feff}').trim_start().starts_with("WEBVTT") {return None;}
        if !text.contains("-->") {continue;}
        let doc=SubDoc::parse_str(text,Some("vtt")).ok()?;
        for mut cue in doc.cues {
            let fits=|offset:i64| cue.end_ms as i64+offset >= seg.start_ms as i64-1000
                && cue.start_ms as i64+offset <= seg.end_ms as i64+1000;
            let delta=if fits(shift) {shift} else if fits(0) {0}
                else if map.is_none() && fits(seg.start_ms as i64) {seg.start_ms as i64}
                else {return None};
            cue.start_ms=(cue.start_ms as i64+delta).max(0) as u64;
            cue.end_ms=(cue.end_ms as i64+delta).max(0) as u64;
            if seen.insert((cue.start_ms,cue.end_ms,cue.anchor.plain.clone())) {cues.push(cue);}
        }
    }
    cues.sort_by_key(|c|c.start_ms);
    (!cues.is_empty()).then_some(SubDoc{format:SubFormat::Vtt,cues,ass_records:Vec::new(),vtt_header:"WEBVTT\n".into()})
}

// ---------------------------------------------------------------------------
// High-Level File Parsing Entry Point
// ---------------------------------------------------------------------------

/// Extract an embedded subtitle track into a lossless `SubDoc` using `ff_index`
/// (exact stream index in ffmpeg, fixing bug #11) and isolated HTTP headers (fixing bug #2).
pub async fn extract_doc_from_video(
    path: &str,
    _mpv_track_id: i64,
    ff_index: Option<i64>,
    is_ass: bool,
    http: Option<&HttpCtx>,
    cancel: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<SubDoc, String> {
    let map = match ff_index {
        Some(idx) if idx >= 0 => format!("0:{idx}"),
        _ => return Err("ff-index unavailable".into()),
    };
    let fmt = if is_ass { "ass" } else { "srt" };
    let args = vec![
        "-i".into(),
        path.into(),
        "-map".into(),
        map,
        "-f".into(),
        fmt.into(),
        "-".into(),
    ];
    let bytes = run_ffmpeg_with_ctx(&args, path, http, cancel).await?;
    if bytes.is_empty() {
        return Err("No subtitle data extracted".into());
    }
    SubDoc::parse_bytes(&bytes, Some(fmt), "", false)
}

fn window_plan(codec: &str, fmt: &str) -> (bool, &'static str, &'static str) {
    let codec = codec.trim().to_ascii_lowercase();
    let fmt = fmt.trim().to_ascii_lowercase();
    let (muxer, parse_fmt) = match fmt.as_str() {
        "ass" | "ssa" => ("ass", "ass"),
        "webvtt" | "vtt" => ("webvtt", "vtt"),
        _ => ("srt", "srt"),
    };
    match codec.as_str() {
        "subrip" | "srt" => (muxer == "srt", muxer, parse_fmt),
        "ass" | "ssa" => (muxer == "ass", muxer, parse_fmt),
        "webvtt" | "vtt" => (muxer == "webvtt", muxer, parse_fmt),
        _ => (false, "srt", "srt"),
    }
}

fn sanitize_window_err(err: &str, path: &str) -> String {
    let cleaned = if path.is_empty() { err.to_owned() } else { err.replace(path, "<src>") };
    cleaned.chars().take(200).collect()
}

/// Input duration bounds demux even on long silent stretches. Preserve media
/// PTS relative to the original input start, never add the seek offset again.
pub(crate) async fn window(path: &str, index: i64, codec: &str, fmt: &str, start: f64, len: f64,
    http: Option<&HttpCtx>, cancel: tokio::sync::watch::Receiver<bool>) -> Option<SubDoc> {
    if index < 0 || !(0.0..=150.0).contains(&len) || len == 0.0 { return None; }
    if let Some(ctx) = http.filter(|c| c.is_http()) {
        if crate::services::stream_caps::file_options(&ctx.url).is_some() {
            tracing::debug!(
                host = %crate::services::stream_caps::host_of(&ctx.url),
                "subtitle window: skipping open-range ffmpeg HTTP read for bounded transport"
            );
            return None;
        }
    }
    // An input `-t` bounds a subtitle stream only when it is stream-copied:
    // re-encoded (srt→srt) ffmpeg 9.1 reads to EOF unless output `-t` is also
    // set. Stream-copy is tried only when the codec family matches the muxer;
    // other text codecs (mov_text, text, …) go straight to `-f srt` re-encode.
    let (copy_allowed, muxer, parse_fmt) = window_plan(codec, fmt);
    let attempts: &[bool] = if copy_allowed { &[true, false] } else { &[false] };
    let mut b = None;
    for &copy in attempts {
        let mut args: Vec<String> = vec![
            "-copyts".into(),
            "-start_at_zero".into(),
            "-ss".into(),
            format!("{start:.3}"),
            "-t".into(),
            format!("{len:.3}"),
            "-i".into(),
            path.into(),
            "-vn".into(),
            "-an".into(),
            "-dn".into(),
            "-map".into(),
            format!("0:{index}"),
        ];
        if copy {
            args.extend(["-c:s".into(), "copy".into()]);
        } else {
            // With `-copyts`, output `-t` compares against original PTS (dropping
            // everything past `len`), so output `-to` (start + len) bounds re-encode.
            args.extend(["-to".into(), format!("{:.3}", start + len)]);
        }
        args.extend(["-f".into(), muxer.into(), "-".into()]);
        let started = std::time::Instant::now();
        match run_ffmpeg_with_ctx(&args, path, http, Some(cancel.clone())).await {
            Ok(v) => {
                b = Some(v);
                break;
            }
            Err(e) => {
                if *cancel.borrow() { return None; }
                let short_err = sanitize_window_err(&e, path);
                tracing::warn!(
                    codec,
                    fmt = muxer,
                    copy,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    error = %short_err,
                    "subtitle window extract failed"
                );
            }
        }
    }
    let d = SubDoc::parse_bytes(&b?, Some(parse_fmt), "", false).ok()?;
    window_cues(d, start, len)
}

/// Cues of an extraction that overlap the window. When ffmpeg succeeds with
/// zero cues (silent/action stretch), returns `Some` empty `SubDoc` so the
/// translation loop advances instead of failing. If a seek past 5 s yields
/// only 0-based cues within `len + 5 s` (e.g. re-encoded timestamps reset to 0),
/// shift them by `start` before filtering; other wrong time bases still reject.
fn window_cues(mut d: SubDoc, start: f64, len: f64) -> Option<SubDoc> {
    if d.cues.is_empty() {
        return Some(d);
    }
    let (a, b) = ((start * 1000.0) as u64, ((start + len + 1.) * 1000.) as u64);
    let in_range = |c: &SubCue| c.end_ms >= a && c.start_ms <= b;
    if start > 5.0
        && !d.cues.iter().any(in_range)
        && d.cues.iter().map(|c| c.end_ms).max().unwrap_or(0) as f64 <= (len + 5.0) * 1000.0
    {
        let shift_ms = (start * 1000.0).round() as u64;
        d.transform_times(|ms| ms.saturating_add(shift_ms));
    }
    let d = d.subset(in_range);
    (!d.cues.is_empty()).then_some(d)
}

/// Normalize a cache-dump `SubDoc` to clip-relative timestamps `[0, len + 1 s]`
/// so the caller's `apply_affine(1., start)` places cues accurately on the
/// media timeline.
///
/// - All cues fit `[0, len + 1 s]` only -> clip-relative, kept as-is.
/// - All cues fit `[start - 1 s, start + len + 1 s]` only -> absolute MKV PTS,
///   shifted by `-start`.
/// - Both fit (`start > 0.05 s`, e.g. early playback near `2..27 s`): use the
///   dumped MKV container `start_time` when known (`<= 0.5 s` with `start > 2 s`
///   means rebased clip-relative); when ambiguous, prefer the `-copyts`
///   absolute-timestamp assumption (shifted by `-start`).
/// - Neither fits (mixed / out-of-range) -> `None` (fail closed).
#[cfg(test)]
fn normalize_dump_doc(d: SubDoc, start: f64, len: f64) -> Option<SubDoc> {
    normalize_dump_doc_with_start(d, start, len, None)
}

fn normalize_dump_doc_with_start(
    d: SubDoc,
    start: f64,
    len: f64,
    container_start_s: Option<f64>,
) -> Option<SubDoc> {
    if d.cues.is_empty() || !start.is_finite() || start < 0.0 || !len.is_finite() || len <= 0.0 {
        return None;
    }
    let rel_max_ms = ((len + 1.0) * 1000.0).round() as u64;
    let abs_min_ms = ((start - 1.0).max(0.0) * 1000.0).round() as u64;
    let abs_max_ms = ((start + len + 1.0) * 1000.0).round() as u64;
    let fits_rel = d.cues.iter().all(|c| c.start_ms <= rel_max_ms);
    if start <= 0.05 {
        return fits_rel.then_some(d);
    }
    // Pre-window cues from GOP keyframe rewind (up to 30 s before `start`) are
    // dropped before checking absolute bounds; cues ending before `abs_min_ms`
    // are ignored as long as they still belong to the rewind span.
    let gop_min_ms = ((start - 30.0).max(0.0) * 1000.0).round() as u64;
    let all_within_gop = d.cues.iter().all(|c| c.start_ms >= gop_min_ms);
    let kept_abs: Vec<&SubCue> = d.cues.iter().filter(|c| c.end_ms >= abs_min_ms).collect();
    let fits_abs = all_within_gop
        && !kept_abs.is_empty()
        && kept_abs.iter().all(|c| c.start_ms <= abs_max_ms);
    let shift_abs = |d: SubDoc| {
        let mut d = d.subset(|c| c.end_ms >= abs_min_ms);
        let shift_ms = (start * 1000.0).round() as u64;
        d.transform_times(|ms| ms.saturating_sub(shift_ms));
        Some(d)
    };
    match (fits_rel, fits_abs) {
        (true, false) => Some(d),
        (false, true) => shift_abs(d),
        (true, true) => {
            // `dump_text` invokes ffmpeg with `-copyts`, preserving the dump's
            // playback timestamps. A container starting near 0 is rebased only
            // when an absolute dump could not start there: its first keyframe
            // lies at most `GOP_REWIND_S` before `start`. Within that span a
            // start near 0 is the file's own start (absolute), and keeping
            // the cues as clip-relative would shift them twice (+start).
            const GOP_REWIND_S: f64 = 30.0;
            let container_rebased =
                container_start_s.is_some_and(|cs| cs <= 0.5 && start > GOP_REWIND_S + 0.5);
            if container_rebased {
                Some(d)
            } else {
                shift_abs(d)
            }
        }
        (false, false) => None,
    }
}

pub(crate) fn local_dump_path(path: &std::path::Path) -> bool {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        path.is_absolute() && matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
    }
    #[cfg(not(windows))]
    {
        path.is_absolute() && !path.as_os_str().to_string_lossy().starts_with("//")
    }
}

/// Accept only smartskip::stream::dump_window output. In particular, a
/// "file" protocol allowlist alone would still admit Windows network paths.
fn local_cache_list(list: &str, contents: &str) -> bool {
    use std::path::Path;
    let path = Path::new(list);
    let Some(dir) = path.parent() else { return false };
    if !local_dump_path(path) || !path.ends_with("list.ffconcat") {
        return false;
    }
    let mut lines = contents.lines();
    if lines.next() != Some("ffconcat version 1.0") { return false; }
    let mut n = 0;
    while let Some(line) = lines.next() {
        let Some(file) = line.strip_prefix("file '").and_then(|s| s.strip_suffix('\'')) else { return false };
        if Path::new(file) != dir.join(format!("p{n:03}.mkv")) { return false; }
        for name in ["inpoint ", "outpoint "] {
            if !lines.next().and_then(|s| s.strip_prefix(name)).and_then(|s| s.parse::<f64>().ok())
                .is_some_and(|x| x.is_finite() && x >= 0.) { return false; }
        }
        n += 1;
    }
    n > 0
}

const CACHE_PROTOCOLS: &[&str] = &["-protocol_whitelist", "file"];

/// Decode a local mpv dump only. Keep the packet clock across keyframe
/// preroll and pieces. No HTTP context, manifest input or URL fallback.
pub(crate) async fn cache_pcm_16k(list: &str, audio: usize, len: f64, center: bool, highpass: bool) -> Option<Vec<f32>> {
    if !(0.0..=30.0).contains(&len) || !local_dump_path(std::path::Path::new(list)) { return None; }
    let contents = tokio::fs::read_to_string(list).await.ok()?;
    if !local_cache_list(list, &contents) { return None; }
    let ffmpeg = tokio::task::spawn_blocking(find_ffmpeg_cached).await.ok()??;
    let mut filter = crate::services::smartskip::fingerprint::TIMELINE.to_owned();
    if center { filter.push_str(",pan=mono|c0=FC"); }
    if highpass { filter.push_str(",highpass=f=200:p=1"); }
    let mut c = cmd(&ffmpeg);
    c.kill_on_drop(true)
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-copyts"])
        .args(CACHE_PROTOCOLS)
        .args(["-f", "concat", "-safe", "0", "-i", list, "-map", &format!("0:a:{audio}")])
        .args(["-af", &filter, "-ac", "1", "-ar", "16000", "-t", &format!("{len:.3}"),
            "-threads", "1", "-f", "f32le", "pipe:1"])
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    let out = tokio::time::timeout(Duration::from_secs(12), c.output()).await.ok()?.ok()?;
    let count = (len * 16_000.).round() as usize;
    if !out.status.success() || out.stdout.len() / 4 + 800 < count { return None; }
    let mut pcm: Vec<_> = out.stdout.as_chunks::<4>().0.iter().take(count)
        .map(|b| f32::from_le_bytes(*b)).collect();
    if pcm.is_empty() || !pcm.iter().all(|v| v.is_finite()) { return None; }
    pcm.resize(count, 0.0);
    Some(pcm)
}

#[test]
fn cache_pcm_rejects_remote_and_non_dump_inputs() {
    let dir = if cfg!(windows) { "C:/cache" } else { "/cache" };
    let list = format!("{dir}/list.ffconcat");
    let body = |file: &str| format!("ffconcat version 1.0\nfile '{file}'\ninpoint 0\noutpoint 24\n");
    let good = body(&format!("{dir}/p000.mkv"));
    assert!(local_cache_list(&list, &good));
    assert_eq!(CACHE_PROTOCOLS, &["-protocol_whitelist", "file"]);
    for remote in ["https://invalid.example/a.m3u8", "//host/share/p000.mkv", r"\\host\share\p000.mkv", "file:other.mkv"] {
        assert!(!local_cache_list(remote, &good));
        assert!(!local_cache_list(&list, &body(remote)));
    }
    assert!(!local_cache_list(&list, &(good + "option protocol_whitelist http\n")));
}

fn dump_text_args(path: &str, fmt: &str, sub_ordinal: usize) -> Vec<String> {
    vec![
        "-copyts".into(),
        "-i".into(),
        path.to_string(),
        "-vn".into(),
        "-an".into(),
        "-dn".into(),
        "-map".into(),
        format!("0:s:{sub_ordinal}"),
        "-f".into(),
        if fmt == "vtt" { "webvtt" } else { fmt }.into(),
        "-".into(),
    ]
}

/// mpv rebases a cache recording to the earliest retained packet, which
/// can precede the requested boundary by a GOP or a subtitle preroll.
/// Audio stops at the requested end to within one packet. Unlike the
/// container duration it is unaffected by trailing video and long cues.
fn audio_preroll(crc: &[u8], start: f64, len: f64) -> Option<f64> {
    let lines = std::str::from_utf8(crc).ok()?;
    // A dump declares every audio track of the file and holds packets of the
    // selected one only, which need not be the first.
    let stream_of = |l: &str| l.split(',').next().and_then(|v| v.trim().parse::<usize>().ok());
    let packets = || lines.lines().rev().filter(|l| !l.starts_with('#'));
    let stream = packets().find_map(stream_of)?;
    let head = format!("#tb {stream}: ");
    let tb = lines.lines().find_map(|l| l.strip_prefix(head.as_str()))?;
    let (n, d) = tb.trim().split_once('/')?;
    let unit = n.parse::<f64>().ok()? / d.parse::<f64>().ok()?;
    let mut pts = packets().filter(|l| stream_of(l) == Some(stream)).filter_map(|l| {
        Some(l.split(',').nth(2)?.trim().parse::<f64>().ok()? * unit)
    });
    let last = pts.next()?;
    let step = last - pts.next()?;
    if !(0.001..=0.1).contains(&step) { return None; }
    // Last packet starts at or just after the endpoint.
    let pre = last - step / 2. - len;
    (-0.08..=start.min(30.) + 0.08).contains(&pre).then_some(pre.clamp(0., start))
}

#[test]
fn op13_rebased_audio_clock() {
    let crc = b"#tb 0: 1/1000\n0,19379,19379,21\n0,19400,19400,21";
    assert!((audio_preroll(crc, 12.4, 18.).unwrap() - 1.4).abs() < 0.02);
    assert!(audio_preroll(crc, 0., 18.).is_none());
    assert!(audio_preroll(crc, 12.4, 25.).is_none());
}

/// Two tracks declared, packets only for the second (a dual-audio release).
#[test]
fn preroll_comes_from_the_audio_track_with_packets() {
    let crc = b"#tb 0: 1/48000\n#tb 1: 1/1000\n1,19379,19379,21\n1,19400,19400,21";
    assert!((audio_preroll(crc, 12.4, 18.).unwrap() - 1.4).abs() < 0.02);
}

/// Extract subtitle stream `0:s:{sub_ordinal}` from a remuxed mpv cache dump
/// and normalize its timestamps to clip-relative `[0, len + 1 s]`.
pub(crate) async fn dump_text(
    p: &std::path::Path,
    fmt: &str,
    start: f64,
    len: f64,
    sub_ordinal: usize,
    cancel: tokio::sync::watch::Receiver<bool>,
) -> Option<SubDoc> {
    let path = p.to_string_lossy();
    let args = dump_text_args(&path, fmt, sub_ordinal);
    let (b, container_start) = run_ffmpeg_inner(&args, &path, None, Some(cancel.clone())).await.ok()?;
    let d = SubDoc::parse_bytes(&b, Some(fmt), "", false).ok()?;
    // The stream was in the dump and ffmpeg read it: no cue here is a silent
    // stretch (or packets cached only from a later point), not a failure.
    if d.cues.is_empty() {
        return Some(d);
    }
    if start > 0.05 && !*cancel.borrow() {
        let probe = ["-v", "error", "-copyts", "-i", &path, "-map", "0:a", "-c", "copy", "-f", "framecrc", "-"]
            .map(str::to_owned);
        if let Ok((crc, _)) = run_ffmpeg_inner(&probe, &path, None, Some(cancel)).await {
            if let Some(pre) = audio_preroll(&crc, start, len) {
                let mut corrected = d.subset(|c| c.end_ms as f64 > pre*1000.
                    && (c.start_ms as f64) < (pre + len)*1000.);
                corrected.apply_affine(1., -pre);
                return Some(corrected);
            }
        }
    }
    // With external Fusion audio there may be no audio packets. Preserve
    // rebased preroll so the player can match overlapping dialogue or the
    // currently visible source cue, including in the first 30 seconds.
    if container_start.is_some_and(|v| v.abs() < 0.05)
        && d.cues.iter().all(|c| c.start_ms as f64 <= (len + 30.) * 1000.)
    {
        return Some(d);
    }
    normalize_dump_doc_with_start(d, start, len, container_start)
}

/// Parse any external subtitle file (`.ass`, `.ssa`, `.srt`, `.vtt`) into a lossless `SubDoc`.
pub fn extract_doc_from_file(path: &str, encoding_hint: &str, prefer_turkish: bool) -> Result<SubDoc, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("Cannot read: {e}"))?;
    let ext = std::path::Path::new(path).extension().and_then(|e| e.to_str());
    SubDoc::parse_bytes(&bytes, ext, encoding_hint, prefer_turkish)
}

/// Flat subtitle entry used by SmartSkip subtitle heuristics.
#[derive(Clone)]
pub struct SubEntry {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
    pub style: String,
}

pub fn extract_from_srt(path: &str) -> Result<Vec<SubEntry>, String> {
    let doc = extract_doc_from_file(path, "", false)?;
    Ok(doc.cues.into_iter().filter(|c| c.anchor.should_translate).map(|c| SubEntry { start_ms: c.start_ms, end_ms: c.end_ms, text: c.anchor.plain, style: c.style }).collect())
}

pub fn extract_from_ass(path: &str) -> Result<Vec<SubEntry>, String> {
    let doc = extract_doc_from_file(path, "", false)?;
    Ok(doc.cues.into_iter().filter(|c| c.anchor.should_translate).map(|c| SubEntry { start_ms: c.start_ms, end_ms: c.end_ms, text: c.anchor.plain, style: c.style }).collect())
}

// --- Timestamp & internal helpers ---

/// Parses `HH:MM:SS,mmm`, `HH:MM:SS.mmm`, `MM:SS.mmm`, or `H:MM:SS.cc`.
pub fn flexible_time_to_ms(t: &str) -> Option<u64> {
    let t = t.trim().replace(',', ".");
    let p: Vec<&str> = t.split(':').collect();
    let (h, m, s_part) = match p.len() {
        3 => (p[0].parse::<u64>().ok()?, p[1].parse::<u64>().ok()?, p[2]),
        2 => (0u64, p[0].parse::<u64>().ok()?, p[1]),
        _ => return None,
    };
    let (s, ms): (u64, u64) = match s_part.split_once('.') {
        Some((s, f)) => {
            let digits: String = f.chars().take_while(char::is_ascii_digit).take(3).collect();
            let ms = match digits.len() {
                0 => 0,
                1 => digits.parse::<u64>().ok()? * 100,
                2 => digits.parse::<u64>().ok()? * 10,
                _ => digits.parse::<u64>().ok()?,
            };
            (s.parse().ok()?, ms)
        }
        None => (s_part.parse().ok()?, 0),
    };
    Some(h * 3_600_000 + m * 60_000 + s * 1000 + ms)
}

#[cfg(test)]
fn srt_time_to_ms(t: &str) -> Option<u64> {
    let t = t.replace(',', ".");
    let p: Vec<&str> = t.split(':').collect();
    if p.len() != 3 {
        return None;
    }
    flexible_time_to_ms(&t)
}

fn ass_time_to_ms(t: &str) -> u64 {
    let p: Vec<&str> = t.split(':').collect();
    if p.len() != 3 {
        return 0;
    }
    let h: u64 = p[0].parse().unwrap_or(0);
    let m: u64 = p[1].parse().unwrap_or(0);
    let (s, cs) = match p[2].split_once('.') {
        Some((s, f)) => (s.parse().unwrap_or(0u64), f.parse().unwrap_or(0u64)),
        None => (p[2].parse().unwrap_or(0), 0),
    };
    h * 3_600_000 + m * 60_000 + s * 1000 + cs * 10
}

pub fn ms_to_ass(ms: u64) -> String {
    format!("{}:{:02}:{:02}.{:02}", ms / 3_600_000, (ms % 3_600_000) / 60_000, (ms % 60_000) / 1000, (ms % 1000) / 10)
}

pub fn ms_to_srt(ms: u64) -> String {
    format!("{:02}:{:02}:{:02},{:03}", ms / 3_600_000, (ms % 3_600_000) / 60_000, (ms % 60_000) / 1000, ms % 1000)
}

pub fn ms_to_vtt(ms: u64) -> String {
    format!("{:02}:{:02}:{:02}.{:03}", ms / 3_600_000, (ms % 3_600_000) / 60_000, (ms % 60_000) / 1000, ms % 1000)
}

fn find_ffmpeg() -> Option<String> {
    #[cfg(windows)]
    use std::path::Path;

    #[cfg(windows)]
    if let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(std::path::Path::to_path_buf)) {
        for sub in ["", "binaries"] {
            let p = dir.join(sub).join("ffmpeg.exe");
            if p.exists() {
                return Some(p.to_string_lossy().into());
            }
        }
    }
    if ffmpeg_on_path() {
        return Some("ffmpeg".into());
    }
    #[cfg(windows)]
    for base in ["C:/ffmpeg/bin", "C:/Program Files/ffmpeg/bin"] {
        let p = format!("{base}/ffmpeg.exe");
        if Path::new(&p).exists() {
            return Some(p);
        }
    }
    None
}

pub(crate) fn find_ffmpeg_cached() -> Option<String> {
    static P: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    P.get_or_init(find_ffmpeg).clone()
}

fn ffmpeg_on_path() -> bool {
    let mut c = std::process::Command::new("ffmpeg");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c.arg("-version").output().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_keeps_overlapping_cues_and_rejects_a_wrong_time_base() {
        let srt = b"1\n00:00:06,000 --> 00:00:09,000\nA\n\n2\n00:01:21,000 --> 00:01:24,000\nB\n\n3\n00:03:48,000 --> 00:03:51,000\nC\n\n";
        let d = SubDoc::parse_bytes(srt, Some("srt"), "", false).unwrap();
        let w = window_cues(d.clone(), 82., 125.).unwrap();
        assert_eq!(w.cues.iter().map(|c| c.anchor.plain.as_str()).collect::<Vec<_>>(), ["B"]);
        assert!(window_cues(d, 300., 60.).is_none());
    }

    #[test]
    fn window_plan_matches_text_codec_families_only() {
        assert_eq!(window_plan("subrip", "srt"), (true, "srt", "srt"));
        assert_eq!(window_plan("SRT", "srt"), (true, "srt", "srt"));
        assert_eq!(window_plan("ass", "ass"), (true, "ass", "ass"));
        assert_eq!(window_plan("ssa", "ass"), (true, "ass", "ass"));
        assert_eq!(window_plan("webvtt", "vtt"), (true, "webvtt", "vtt"));
        assert_eq!(window_plan("vtt", "webvtt"), (true, "webvtt", "vtt"));
        assert_eq!(window_plan("subrip", "ass"), (false, "ass", "ass"));
        assert_eq!(window_plan("mov_text", "srt"), (false, "srt", "srt"));
        assert_eq!(window_plan("mov_text", "ass"), (false, "srt", "srt"));
        assert_eq!(window_plan("text", "vtt"), (false, "srt", "srt"));
    }

    #[test]
    fn window_cues_shifts_zero_based_and_keeps_absolute() {
        // (i) Absolute cues in [90s, 130s] are preserved as-is.
        let abs = SubDoc::parse_str("1\n00:01:30,000 --> 00:01:32,000\nAbs1\n\n2\n00:01:45,000 --> 00:01:48,000\nAbs2\n", Some("srt")).unwrap();
        let w = window_cues(abs, 90.0, 40.0).unwrap();
        assert_eq!(w.cues.len(), 2);
        assert_eq!(w.cues[0].start_ms, 90_000);
        assert_eq!(w.cues[1].start_ms, 105_000);

        // (ii) Zero-based cues for start=90, len=40 are shifted by +90 s.
        let rel = SubDoc::parse_str("1\n00:00:00,500 --> 00:00:02,500\nRel1\n\n2\n00:00:10,000 --> 00:00:12,000\nRel2\n", Some("srt")).unwrap();
        let w = window_cues(rel, 90.0, 40.0).unwrap();
        assert_eq!(w.cues.len(), 2);
        assert_eq!((w.cues[0].start_ms, w.cues[0].end_ms), (90_500, 92_500));
        assert_eq!((w.cues[1].start_ms, w.cues[1].end_ms), (100_000, 102_000));

        // (iii) No shift when start <= 5 s.
        let early = SubDoc::parse_str("1\n00:00:00,500 --> 00:00:02,000\nEarly\n", Some("srt")).unwrap();
        assert!(window_cues(early, 4.0, 40.0).is_none());

        // (iv) Out-of-range absolute cues are rejected.
        let far = SubDoc::parse_str("1\n00:03:20,000 --> 00:03:22,000\nFar\n", Some("srt")).unwrap();
        assert!(window_cues(far, 90.0, 40.0).is_none());
    }

    #[tokio::test]
    async fn window_extracts_from_real_mkv_copy_and_reencode() {
        let Some(ffmpeg) = find_ffmpeg_cached() else {
            eprintln!("skipping window_extracts_from_real_mkv_copy_and_reencode: ffmpeg not found");
            return;
        };
        let dir = std::env::temp_dir().join(format!("ks-subwin-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let srt_path = dir.join("subs.srt");
        let mkv_path = dir.join("test.mkv");

        let mut srt = String::new();
        for n in 0..18u64 {
            let s = n * 10_000;
            let e = s + 2_000;
            let _ = writeln!(srt, "{}\n{} --> {}\ncue {n}\n", n + 1, ms_to_srt(s), ms_to_srt(e));
        }
        std::fs::write(&srt_path, srt).unwrap();

        let mut built = false;
        for vcodec in [&["libx264", "-preset", "ultrafast"][..], &["mpeg4"][..]] {
            let mut c = std::process::Command::new(&ffmpeg);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                c.creation_flags(CREATE_NO_WINDOW);
            }
            c.args(["-y", "-f", "lavfi", "-i", "color=c=black:s=64x64:d=180:r=5", "-i"])
                .arg(&srt_path)
                .args(["-map", "0", "-map", "1", "-c:v"])
                .args(vcodec)
                .args(["-c:s", "srt"])
                .arg(&mkv_path)
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            if c.status().is_ok_and(|s| s.success()) && mkv_path.exists() {
                built = true;
                break;
            }
        }
        if !built {
            let _ = std::fs::remove_dir_all(&dir);
            eprintln!("skipping window_extracts_from_real_mkv_copy_and_reencode: ffmpeg could not create test.mkv");
            return;
        }

        let mkv_str = mkv_path.to_string_lossy().to_string();
        let (_tx, cancel_rx) = tokio::sync::watch::channel(false);

        for (label, codec) in [("copy", "subrip"), ("reencode", "mov_text")] {
            let doc = window(&mkv_str, 1, codec, "srt", 90.0, 40.0, None, cancel_rx.clone())
                .await
                .unwrap_or_else(|| panic!("{label} path returned None"));
            assert!(!doc.cues.is_empty(), "{label}: cues empty");
            for c in &doc.cues {
                assert!(c.end_ms >= 90_000 && c.start_ms <= 131_000, "{label}: cue out of range: {}-{}", c.start_ms, c.end_ms);
            }
            assert!(
                doc.cues[0].start_ms.abs_diff(90_000) <= 500,
                "{label}: first cue start_ms={} expected ~90000",
                doc.cues[0].start_ms
            );
            let texts: Vec<&str> = doc.cues.iter().map(|c| c.anchor.plain.as_str()).collect();
            assert!(texts.contains(&"cue 9"), "{label}: missing cue 9 in {texts:?}");
            assert!(texts.contains(&"cue 10"), "{label}: missing cue 10 in {texts:?}");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn srt_time_parsing() {
        assert_eq!(srt_time_to_ms("00:01:02,500"), Some(62_500));
        assert_eq!(srt_time_to_ms("01:00:00,000"), Some(3_600_000));
        assert_eq!(srt_time_to_ms("00:00:01"), Some(1_000));
        assert_eq!(srt_time_to_ms("00:00:03,4"), Some(3_400));
        assert_eq!(srt_time_to_ms("00:00:00,05"), Some(50));
        assert_eq!(srt_time_to_ms("bad"), None);
        assert_eq!(srt_time_to_ms("00:01"), None);
        // Flexible VTT MM:SS.mmm without hours
        assert_eq!(flexible_time_to_ms("01:02.500"), Some(62_500));
    }

    #[test]
    fn ass_time_parsing_uses_centiseconds() {
        assert_eq!(ass_time_to_ms("0:00:01.50"), 1_500);
        assert_eq!(ass_time_to_ms("0:00:01.5"), 1_050);
        assert_eq!(ass_time_to_ms("1:02:03.00"), 3_723_000);
        assert_eq!(ass_time_to_ms("nope"), 0);
    }

    #[test]
    fn time_formatting_round_trips() {
        assert_eq!(ms_to_srt(62_500), "00:01:02,500");
        assert_eq!(srt_time_to_ms(&ms_to_srt(62_500)), Some(62_500));
        assert_eq!(ms_to_ass(1_500), "0:00:01.50");
        assert_eq!(ass_time_to_ms(&ms_to_ass(1_500)), 1_500);
    }

    #[test]
    fn strip_tags_preserves_literal_less_than_and_drops_drawings() {
        assert_eq!(strip_tags("{\\i1}Hello{\\i0}"), "Hello");
        assert_eq!(strip_tags("<i>Hi</i>"), "Hi");
        assert_eq!(strip_tags("Line1\\NLine2"), "Line1\nLine2");
        assert_eq!(strip_tags("{\\p1}m 0 0 l 1 1{\\p0}"), "");
        // Bug #4 fix: `<` in dialogue must NOT truncate the rest of the cue!
        assert_eq!(strip_tags("x < 5 and I <3 you"), "x < 5 and I <3 you");
    }

    #[test]
    fn lossless_ass_round_trip_preserves_tags_actors_layers_and_drawings() {
        let ass = "[Script Info]\nTitle: Test\n[V4+ Styles]\nFormat: Name, Fontname\nStyle: Default,Inter\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nComment: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,note\nDialogue: 2,0:00:01.00,0:00:03.00,Sign,Arya,10,20,30,Banner,{\\an8\\pos(640,120)}Hello {\\i1}world{\\i0}\nDialogue: 1,0:00:03.00,0:00:04.00,Draw,,0,0,0,,{\\p1}m 0 0 l 10 10{\\p0}\n";
        let mut doc = SubDoc::parse_str(ass, Some("ass")).unwrap();
        assert_eq!(doc.format, SubFormat::Ass);
        assert_eq!(doc.cues.len(), 2);
        assert!(doc.cues[0].anchor.should_translate);
        assert!(!doc.cues[1].anchor.should_translate, "vector drawing skipped from translation");
        assert_eq!(doc.cues[0].anchor.lead_tags, "{\\an8\\pos(640,120)}");
        assert_eq!(doc.cues[0].text, "Hello <t0>world<t1>");

        // Simulate translation preserving placeholders
        doc.cues[0].text = "Merhaba <t0>dünya<t1>".into();
        let out = doc.render();
        assert!(out.contains("Comment: 0,0:00:00.00"));
        assert!(out.contains("Dialogue: 2,0:00:01.00,0:00:03.00,Sign,Arya,10,20,30,Banner,{\\an8\\pos(640,120)}Merhaba {\\i1}dünya{\\i0}"));
        assert!(out.contains("Dialogue: 1,0:00:03.00,0:00:04.00,Draw,,0,0,0,,{\\p1}m 0 0 l 10 10{\\p0}"));
    }

    #[test]
    fn lossless_vtt_parses_short_timestamps_settings_and_no_cue_id() {
        let vtt = "WEBVTT\n\nNOTE ignore me\n\n00:01.200 --> 00:03.500 align:start line:10%\n<i>Wait</i> — x < 5\n\ncue-2\n01:02:03.400 --> 01:02:05.000\nSecond line\n";
        let mut doc = SubDoc::parse_str(vtt, Some("vtt")).unwrap();
        assert_eq!(doc.format, SubFormat::Vtt);
        assert_eq!(doc.cues.len(), 2);
        assert_eq!(doc.cues[0].start_ms, 1_200);
        assert_eq!(doc.cues[0].vtt_settings, "align:start line:10%");
        assert_eq!(doc.cues[0].text, "<t0>Wait<t1> — x < 5");
        doc.cues[0].text = "<t0>Bekle<t1> — x < 5".into();
        let rendered = doc.render();
        assert!(rendered.starts_with("WEBVTT"));
        assert!(rendered.contains("00:00:01.200 --> 00:00:03.500 align:start line:10%\n<i>Bekle</i> — x < 5"));
    }

    #[test]
    fn turkish_cp1254_and_mojibake_decode_cleanly() {
        // "Şimdi değil, ışık" in Windows-1254: Ş=0xDE, ğ=0xF0, ı=0xFD, ş=0xFE
        let raw_cp1254: &[u8] = &[0xDE, b'i', b'm', b'd', b'i', b' ', b'd', b'e', 0xF0, b'i', b'l', b',', b' ', 0xFD, 0xFE, 0xFD, b'k'];
        let decoded = decode_subtitle_bytes(raw_cp1254, "", false);
        assert_eq!(decoded, "Şimdi değil, ışık");
        assert!(looks_healthy_turkish(&decoded));

        // Double-encoded UTF-8 mojibake
        let mojibake = "Ä±ÅŸÄŸÃ§Ã¶Ã¼";
        assert_eq!(repair_turkish_mojibake(mojibake), "ışğçöü");
    }

    #[test]
    fn hls_vtt_playlist_and_timestamp_map_stitch() {
        let m3u8 = "#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXTINF:10.0,\nseg0.vtt\n#EXTINF:10.0,\nseg1.vtt\n";
        let segs = parse_hls_sub_playlist(m3u8, "https://cdn.example/subs/index.m3u8").unwrap();
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[1].url, "https://cdn.example/subs/seg1.vtt");

        let s0 = "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:90000,LOCAL:00:00:00.000\n\n00:01.000 --> 00:02.000\nFirst\n".to_string();
        let s1 = "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:990000,LOCAL:00:00:00.000\n\n00:01.000 --> 00:02.000\nSecond\n".to_string();
        let doc = join_hls_vtt_segments(&segs,&[s0.clone(), s1]).unwrap();
        let mut reset=segs.clone();
        reset[1].reset=true;
        let joined=join_hls_vtt_segments(&reset,&[s0.clone(),s0]).unwrap();
        assert_eq!(joined.cues[1].start_ms,11_000);
        assert_eq!(doc.cues.len(), 2);
        assert_eq!(doc.cues[0].start_ms, 1_000);
        assert_eq!(doc.cues[1].start_ms, 11_000);
    }

    #[test]
    fn affine_time_transform_scales_pal_to_ntsc_losslessly() {
        let srt = "1\n00:10:00,000 --> 00:10:02,000\nHello\n";
        let mut doc = SubDoc::parse_str(srt, Some("srt")).unwrap();
        doc.apply_affine(25.0 / 23.976, 1.5);
        // 600s * (25/23.976) + 1.5 = 627.126...s
        assert!((doc.cues[0].start_ms as i64 - 627_126).abs() <= 5);
    }

    fn ts(s: f64) -> String {
        let ms = (s * 1000.0).round() as u64;
        format!("{:02}:{:02}:{:02}.{:03}", ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000)
    }

    /// A WebVTT segment: `map` as (MPEGTS seconds, LOCAL seconds), cues at `times`.
    fn vtt(map: Option<(f64, f64)>, times: &[f64]) -> String {
        let mut out = String::from("WEBVTT\n");
        if let Some((m, l)) = map {
            out += &format!("X-TIMESTAMP-MAP=MPEGTS:{},LOCAL:{}\n", (m * 90_000.0).round() as u64, ts(l));
        }
        for t in times {
            out += &format!("\n{} --> {}\nline at {t}\n", ts(*t), ts(t + 1.5));
        }
        out
    }

    fn seg(i: usize) -> HlsTimedSegment {
        HlsTimedSegment { url: format!("https://cdn.example/s{i}.vtt"), start_s: 10.0 * i as f64, dur_s: 10.0 }
    }

    #[test]
    fn hls_rendition_is_the_single_shared_group() {
        let base = "https://cdn.example/v/master.m3u8";
        let master = "#EXTM3U\n\
            #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"Forced\",FORCED=YES,URI=\"f.m3u8\"\n\
            #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"SDH\",DEFAULT=YES,CHARACTERISTICS=\"public.accessibility.transcribes-spoken-dialog\",URI=\"sdh.m3u8\"\n\
            #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",URI=\"en/subs.m3u8\"\n\
            #EXT-X-STREAM-INF:BANDWIDTH=1,SUBTITLES=\"subs\"\nlow.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=2,SUBTITLES=\"subs\"\nhigh.m3u8\n";
        assert_eq!(pick_hls_sub_rendition(master, base).as_deref(), Some("https://cdn.example/v/en/subs.m3u8"));
        let with_default = master.replace("NAME=\"English\",", "NAME=\"English\",DEFAULT=YES,").replace("NAME=\"English\"", "NAME=\"Eng\"");
        let with_default = with_default.replace("URI=\"en/subs.m3u8\"", "URI=\"en/subs.m3u8\"\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"Deutsch\",URI=\"de.m3u8\"");
        assert_eq!(pick_hls_sub_rendition(&with_default, base).as_deref(), Some("https://cdn.example/v/en/subs.m3u8"));
        // Two groups: which one plays is unknown.
        let two = master.replace("BANDWIDTH=2,SUBTITLES=\"subs\"", "BANDWIDTH=2,SUBTITLES=\"other\"");
        assert_eq!(pick_hls_sub_rendition(&two, base), None);
        // A variant without subtitles: unknown too.
        let none = master.replace("BANDWIDTH=2,SUBTITLES=\"subs\"", "BANDWIDTH=2");
        assert_eq!(pick_hls_sub_rendition(&none, base), None);
        assert_eq!(pick_hls_sub_rendition("#EXTM3U\n#EXTINF:10,\na.vtt\n", base), None);
    }

    #[test]
    fn hls_timeline_needs_a_complete_unbroken_vod() {
        let base = "https://cdn.example/v/en/subs.m3u8";
        let vod = "#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXTINF:10.0,\na.vtt\n#EXTINF:9.5,\n/abs/b.vtt\n#EXTINF:10,\nc.vtt\n#EXT-X-ENDLIST\n";
        let tl = parse_hls_sub_timeline(vod, base).unwrap();
        assert_eq!(tl.len(), 3);
        assert_eq!((tl[1].url.as_str(), tl[1].start_s), ("https://cdn.example/abs/b.vtt", 10.0));
        assert!((tl[2].start_s - 19.5).abs() < 1e-9);
        assert_eq!(parse_hls_sub_timeline(&vod.replace("#EXT-X-ENDLIST\n", ""), base), None, "live");
        assert_eq!(parse_hls_sub_timeline(&vod.replace("#EXTINF:9.5,\n", "#EXT-X-DISCONTINUITY\n#EXTINF:9.5,\n"), base), None, "discontinuity");
        assert_eq!(parse_hls_sub_timeline(&vod.replace("#EXTINF:9.5,\n", ""), base), None, "no EXTINF");
        assert_eq!(parse_hls_sub_timeline(&vod.replace("#EXT-X-TARGETDURATION:10", "#EXT-X-KEY:METHOD=AES-128,URI=\"k\""), base), None, "encrypted");
    }

    #[test]
    fn hls_vtt_time_base_is_checked_against_segments() {
        // One presentation-wide map: cue times as they stand.
        let abs: Vec<(HlsTimedSegment, String)> =
            (0..4).map(|i| (seg(i), vtt(Some((10.0, 0.0)), &[10.0 * i as f64 + 1.0, 10.0 * i as f64 + 4.0, 10.0 * i as f64 + 7.0]))).collect();
        let doc = hls_vtt_reference(&abs).unwrap();
        assert_eq!(doc.cues.len(), 12);
        assert_eq!(doc.cues[3].start_ms, 11_000);
        // Segment-relative: each map anchors local 0 at its segment start.
        let rel: Vec<(HlsTimedSegment, String)> = (0..4).map(|i| (seg(i), vtt(Some((10.0 + 10.0 * i as f64, 0.0)), &[1.0, 4.0, 7.0]))).collect();
        let doc = hls_vtt_reference(&rel).unwrap();
        assert_eq!(doc.cues.iter().map(|c| c.start_ms).collect::<Vec<_>>()[..4], [1_000, 4_000, 7_000, 11_000]);
        // Cues repeated across segments are kept once.
        let mut dup = abs.clone();
        dup.push((seg(4), vtt(Some((10.0, 0.0)), &[37.0, 41.0, 44.0])));
        assert_eq!(hls_vtt_reference(&dup).unwrap().cues.len(), 14);
        // Both bases fit one long segment with different answers: ambiguous.
        let one = vec![(
            HlsTimedSegment { url: "https://cdn.example/s.vtt".into(), start_s: 5.0, dur_s: 32.0 },
            vtt(Some((40.0, 0.0)), &(0..12).map(|k| 5.5 + 2.0 * k as f64).collect::<Vec<_>>()),
        )];
        assert!(hls_vtt_reference(&one).is_none());
        // Cues nowhere near their segments under either base: no reference.
        let off: Vec<(HlsTimedSegment, String)> = (0..4).map(|i| (seg(i), vtt(Some((10.0, 0.0)), &[300.0 + i as f64, 304.0, 308.0]))).collect();
        assert!(hls_vtt_reference(&off).is_none());
        // Too few cues to judge.
        assert!(hls_vtt_reference(&abs[..2]).is_none());
    }

    #[test]
    fn http_input_args_sets_reconnect_tls_and_splits_ua_referer() {
        let https_ctx = HttpCtx::from_pairs(
            "https://cdn.example/video.mkv",
            [
                ("User-Agent".into(), "CustomUA/1.0".into()),
                ("Referer".into(), "https://site.example/watch".into()),
                ("X-Custom".into(), "ok-val".into()),
                ("X-Bad".into(), "bad\r\nInjected: 1".into()),
            ],
            None,
        );
        let args = http_input_args(&https_ctx);
        assert!(args.windows(2).any(|w| w == ["-protocol_whitelist", "http,https,tls,tcp,crypto"]));
        assert!(args.windows(2).any(|w| w == ["-extension_picky", "0"]));
        assert!(args.windows(2).any(|w| w == ["-rw_timeout", "15000000"]));
        assert!(args.windows(2).any(|w| w == ["-reconnect", "1"]));
        assert!(!args.iter().any(|a| a == "-reconnect_streamed"));
        assert!(args.windows(2).any(|w| w == ["-reconnect_delay_max", "3"]));
        assert!(args.windows(2).any(|w| w == ["-tls_verify", "1"]));
        assert!(args.windows(2).any(|w| w == ["-user_agent", "CustomUA/1.0"]));
        assert!(args.windows(2).any(|w| w == ["-referer", "https://site.example/watch"]));
        let hdr_pos = args.iter().position(|a| a == "-headers").expect("-headers");
        let hdr_val = &args[hdr_pos + 1];
        assert!(hdr_val.contains("x-custom: ok-val\r\n"), "{hdr_val}");
        assert!(!hdr_val.to_ascii_lowercase().contains("user-agent"), "{hdr_val}");
        assert!(!hdr_val.to_ascii_lowercase().contains("referer"), "{hdr_val}");
        assert!(!hdr_val.contains("x-bad") && !hdr_val.contains("Injected"), "{hdr_val}");

        // Plain HTTP: no -tls_verify; protocol_whitelist + extension_picky set; CRLF in UA/Referer dropped.
        let mut http_ctx = HttpCtx::from_pairs("http://cdn.example/video.mkv", [], None);
        http_ctx.headers.insert("user-agent".into(), "Bad\nUA".into());
        http_ctx.headers.insert("referer".into(), "https://bad\r/ref".into());
        let http_args = http_input_args(&http_ctx);
        assert!(http_args.windows(2).any(|w| w == ["-protocol_whitelist", "http,https,tls,tcp,crypto"]));
        assert!(http_args.windows(2).any(|w| w == ["-extension_picky", "0"]));
        assert!(!http_args.iter().any(|a| a == "-tls_verify"));
        assert!(!http_args.iter().any(|a| a == "-user_agent" || a == "-referer" || a == "-headers"));

        // Local file: no HTTP flags.
        let local_ctx = HttpCtx::from_pairs("C:/videos/movie.mkv", [], None);
        assert!(http_input_args(&local_ctx).is_empty());
    }

    #[test]
    fn window_cues_allows_empty_silent_window_and_still_rejects_wrong_time_base() {
        let empty = SubDoc::parse_bytes(b"", Some("srt"), "", false).unwrap();
        let w = window_cues(empty, 300.0, 125.0).expect("empty window should advance");
        assert!(w.cues.is_empty());

        // Cues present but outside [600, 725] and not a 0-based (<= len + 5 s) reset: wrong base.
        let wrong = SubDoc::parse_str("1\n00:05:00,000 --> 00:05:03,000\nWrong\n", Some("srt")).unwrap();
        assert!(window_cues(wrong, 600.0, 125.0).is_none());
    }

    #[test]
    fn normalize_dump_doc_handles_relative_absolute_mixed_and_ambiguous() {
        // Absolute MKV PTS at start=1200s, len=24s -> shifted by -1200s so apply_affine(1., 1200.) matches.
        let abs = SubDoc::parse_str(
            "1\n00:20:02,000 --> 00:20:04,500\nA\n\n2\n00:20:15,000 --> 00:20:18,000\nB\n",
            Some("srt"),
        )
        .unwrap();
        let mut norm = normalize_dump_doc(abs, 1200.0, 24.0).expect("absolute PTS kept");
        assert_eq!((norm.cues[0].start_ms, norm.cues[0].end_ms), (2_000, 4_500));
        assert_eq!((norm.cues[1].start_ms, norm.cues[1].end_ms), (15_000, 18_000));
        norm.apply_affine(1.0, 1200.0);
        assert_eq!((norm.cues[0].start_ms, norm.cues[0].end_ms), (1_202_000, 1_204_500));

        // Clip-relative at start=1200s, len=24s -> kept as-is.
        let rel = SubDoc::parse_str(
            "1\n00:00:02,000 --> 00:00:04,000\nR1\n\n2\n00:00:20,000 --> 00:00:22,000\nR2\n",
            Some("srt"),
        )
        .unwrap();
        let norm_rel = normalize_dump_doc(rel, 1200.0, 24.0).expect("relative kept");
        assert_eq!(norm_rel.cues[0].start_ms, 2_000);
        assert_eq!(norm_rel.cues[1].start_ms, 20_000);

        // start=0s: relative and absolute coincide -> kept as-is.
        let zero = SubDoc::parse_str("1\n00:00:05,000 --> 00:00:07,000\nZ\n", Some("srt")).unwrap();
        assert_eq!(normalize_dump_doc(zero, 0.0, 24.0).unwrap().cues[0].start_ms, 5_000);

        // Mixed (one relative, one absolute) -> rejected.
        let mixed = SubDoc::parse_str(
            "1\n00:00:02,000 --> 00:00:04,000\nM1\n\n2\n00:20:15,000 --> 00:20:18,000\nM2\n",
            Some("srt"),
        )
        .unwrap();
        assert!(normalize_dump_doc(mixed, 1200.0, 24.0).is_none());

        // Out of range -> rejected.
        let far = SubDoc::parse_str("1\n00:10:00,000 --> 00:10:02,000\nFar\n", Some("srt")).unwrap();
        assert!(normalize_dump_doc(far, 1200.0, 24.0).is_none());

        // Ambiguous small start (start=10s <= len+1=25s; cues 12s and 18s fit both [0,25] and [9,35]):
        // prefers -copyts absolute timestamps -> shifted by -10s to 2s and 8s.
        let ambig = SubDoc::parse_str(
            "1\n00:00:12,000 --> 00:00:14,000\nAmbig1\n\n2\n00:00:18,000 --> 00:00:20,000\nAmbig2\n",
            Some("srt"),
        )
        .unwrap();
        let mut norm_ambig = normalize_dump_doc(ambig.clone(), 10.0, 24.0).expect("copyts absolute preferred");
        assert_eq!((norm_ambig.cues[0].start_ms, norm_ambig.cues[1].start_ms), (2_000, 8_000));
        norm_ambig.apply_affine(1.0, 10.0);
        assert_eq!((norm_ambig.cues[0].start_ms, norm_ambig.cues[1].start_ms), (12_000, 18_000));

        // A dump of the file's first GOP starts at 0 and is still absolute:
        // kept clip-relative it would land at start + 12 s after
        // `apply_affine(1, start)` (the +2a double shift).
        let mut norm_first_gop = normalize_dump_doc_with_start(ambig, 10.0, 24.0, Some(0.0)).expect("first GOP dump");
        assert_eq!((norm_first_gop.cues[0].start_ms, norm_first_gop.cues[1].start_ms), (2_000, 8_000));
        norm_first_gop.apply_affine(1.0, 10.0);
        assert_eq!((norm_first_gop.cues[0].start_ms, norm_first_gop.cues[1].start_ms), (12_000, 18_000));

        // Container near 0 although the window starts beyond any GOP rewind:
        // only a rebased dump looks like that, keep clip-relative.
        let late = SubDoc::parse_str(
            "1\n00:00:45,000 --> 00:00:47,000\nL1\n\n2\n00:01:00,000 --> 00:01:02,000\nL2\n",
            Some("srt"),
        )
        .unwrap();
        let rebased = normalize_dump_doc_with_start(late.clone(), 40.0, 91.0, Some(0.0)).expect("rebased container");
        assert_eq!(rebased.cues[0].start_ms, 45_000);
        let mut absolute = normalize_dump_doc_with_start(late, 40.0, 91.0, Some(38.0)).expect("absolute dump");
        assert_eq!(absolute.cues[0].start_ms, 5_000);
        absolute.apply_affine(1.0, 40.0);
        assert_eq!((absolute.cues[0].start_ms, absolute.cues[1].start_ms), (45_000, 60_000));

        // Small start with pre-window cue (2s..4s) + in-window cue (15s..17s):
        // prefers -copyts absolute with GOP rewind -> drops 2s..4s, keeps 15s..17s shifted to 5s..7s.
        let gop_early = SubDoc::parse_str(
            "1\n00:00:02,000 --> 00:00:04,000\nU1\n\n2\n00:00:15,000 --> 00:00:17,000\nU2\n",
            Some("srt"),
        )
        .unwrap();
        let norm_gop = normalize_dump_doc(gop_early, 10.0, 24.0).expect("early GOP rewind");
        assert_eq!(norm_gop.cues.len(), 1);
        assert_eq!((norm_gop.cues[0].start_ms, norm_gop.cues[0].end_ms), (5_000, 7_000));

        let unambig_abs = SubDoc::parse_str(
            "1\n00:00:15,000 --> 00:00:17,000\nU3\n\n2\n00:00:30,000 --> 00:00:32,000\nU4\n",
            Some("srt"),
        )
        .unwrap();
        assert_eq!(normalize_dump_doc(unambig_abs, 10.0, 24.0).unwrap().cues[0].start_ms, 5_000);
    }

    #[test]
    fn normalize_dump_doc_accepts_early_window_near_10s() {
        // near=10s -> start=8s, len=24s; cues at 10s..12s and 20s..22s fit both rel and abs.
        let doc = SubDoc::parse_str(
            "1\n00:00:10,000 --> 00:00:12,000\nEarly1\n\n2\n00:00:20,000 --> 00:00:22,000\nEarly2\n",
            Some("srt"),
        )
        .unwrap();
        let mut norm = normalize_dump_doc_with_start(doc, 8.0, 24.0, Some(7.5))
            .expect("near=10s early window accepted");
        assert_eq!((norm.cues[0].start_ms, norm.cues[0].end_ms), (2_000, 4_000));
        assert_eq!((norm.cues[1].start_ms, norm.cues[1].end_ms), (12_000, 14_000));
        norm.apply_affine(1.0, 8.0);
        assert_eq!((norm.cues[0].start_ms, norm.cues[1].start_ms), (10_000, 20_000));
    }

    #[test]
    fn http_input_args_adds_default_user_agent_when_missing_and_never_duplicates() {
        // Missing User-Agent -> DEFAULT_USER_AGENT injected.
        let no_ua = HttpCtx::from_pairs(
            "https://cdn.example/video.mkv",
            [("Referer".into(), "https://site.example/".into())],
            None,
        );
        let args = http_input_args(&no_ua);
        let ua_vals: Vec<&str> = args
            .windows(2)
            .filter(|w| w[0] == "-user_agent")
            .map(|w| w[1].as_str())
            .collect();
        assert_eq!(ua_vals, vec![crate::mpv::player::DEFAULT_USER_AGENT]);

        // Existing User-Agent (case-insensitive) -> preserved once, no duplicate.
        let with_ua = HttpCtx::from_pairs(
            "https://cdn.example/video.mkv",
            [("USER-AGENT".into(), "CustomPlayer/9.0".into())],
            None,
        );
        let args = http_input_args(&with_ua);
        let ua_vals: Vec<&str> = args
            .windows(2)
            .filter(|w| w[0] == "-user_agent")
            .map(|w| w[1].as_str())
            .collect();
        assert_eq!(ua_vals, vec!["CustomPlayer/9.0"]);
    }

    #[test]
    fn redact_ffmpeg_stderr_strips_secrets_and_caps_512_bytes() {
        let raw = "Opening 'https://user:pass@cdn.example.com/secret/movie.mkv?token=abc123&sig=xyz'\n\
            Authorization: Bearer super_secret_jwt\n\
            Cookie: sid=mysecretcookie; theme=dark\n\
            error with key=privatekey123 and token=tok999";
        let red = redact_ffmpeg_stderr(raw);
        assert!(red.contains("https://cdn.example.com/<redacted>"), "{red}");
        assert!(!red.contains("user:pass"), "{red}");
        assert!(!red.contains("abc123"), "{red}");
        assert!(!red.contains("xyz"), "{red}");
        assert!(!red.contains("super_secret_jwt"), "{red}");
        assert!(!red.contains("mysecretcookie"), "{red}");
        assert!(!red.contains("privatekey123"), "{red}");
        assert!(!red.contains("tok999"), "{red}");

        // Output capped at 512 bytes (tail preserved).
        let long = format!("{}\ntail-marker-end", "x".repeat(900));
        let capped = redact_ffmpeg_stderr(&long);
        assert!(capped.len() <= 512);
        assert!(capped.ends_with("tail-marker-end"));
    }

    #[test]
    fn normalize_dump_doc_drops_pre_window_gop_rewind_cues_and_dump_text_uses_copyts() {
        let doc = SubDoc::parse_str(
            "1\n00:19:55,000 --> 00:19:57,000\nPreGop\n\n2\n00:20:02,000 --> 00:20:04,000\nInWin\n",
            Some("srt"),
        )
        .unwrap();
        let norm = normalize_dump_doc(doc, 1200.0, 24.0).expect("absolute with GOP rewind");
        assert_eq!(norm.cues.len(), 1);
        assert_eq!(norm.cues[0].start_ms, 2_000);
        assert_eq!(norm.cues[0].end_ms, 4_000);

        let args = dump_text_args("dump.mkv", "srt", 0);
        let pos_copyts = args.iter().position(|a| a == "-copyts").expect("-copyts missing");
        let pos_i = args.iter().position(|a| a == "-i").expect("-i missing");
        assert!(pos_copyts < pos_i, "-copyts must precede -i: {args:?}");
    }

    #[test]
    fn merge_window_srt_ass_and_format_change() {
        // SRT: two windows merge, overlapping (start, end) replaced with newer, sorted by start_ms.
        let mut w1 = SubDoc::parse_str(
            "1\n00:00:05,000 --> 00:00:07,000\nEski 1\n\n2\n00:00:20,000 --> 00:00:22,000\nEski 2\n",
            Some("srt"),
        )
        .unwrap();
        let w2 = SubDoc::parse_str(
            "1\n00:00:10,000 --> 00:00:12,000\nYeni Orta\n\n2\n00:00:20,000 --> 00:00:22,000\nYeni 2\n\n3\n00:00:30,000 --> 00:00:32,000\nYeni 3\n",
            Some("srt"),
        )
        .unwrap();
        w1.merge_window(&w2);
        let starts: Vec<u64> = w1.cues.iter().map(|c| c.start_ms).collect();
        let texts: Vec<&str> = w1.cues.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(starts, [5_000, 10_000, 20_000, 30_000]);
        assert_eq!(texts, ["Eski 1", "Yeni Orta", "Yeni 2", "Yeni 3"]);

        // ASS: header/Style preserved, Dialogue count accurate, simultaneous sign+dialog kept, round-trip valid.
        let ass1 = "[Script Info]\nTitle: Win1\n[V4+ Styles]\nStyle: Default,Inter\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:05.00,0:00:07.00,Default,,0,0,0,,İlk\nDialogue: 0,0:00:15.00,0:00:17.00,Default,,0,0,0,,EskiÇakışan\n";
        let ass2 = "[Script Info]\nTitle: Win2\n[V4+ Styles]\nStyle: Other,Arial\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 1,0:00:10.00,0:00:12.00,Sign,,0,0,0,,Tabela\nDialogue: 0,0:00:10.00,0:00:12.00,Default,,0,0,0,,Diyalog\nDialogue: 0,0:00:15.00,0:00:17.00,Default,,0,0,0,,YeniÇakışan\n";
        let mut a1 = SubDoc::parse_str(ass1, Some("ass")).unwrap();
        let a2 = SubDoc::parse_str(ass2, Some("ass")).unwrap();
        a1.merge_window(&a2);
        assert_eq!(a1.cues.len(), 4);
        let rendered = a1.render();
        assert!(rendered.contains("Title: Win1"));
        assert!(rendered.contains("Style: Default,Inter"));
        assert!(!rendered.contains("Title: Win2"));
        assert!(!rendered.contains("Style: Other,Arial"));
        assert_eq!(rendered.lines().filter(|l| l.starts_with("Dialogue:")).count(), 4);
        let reparsed = SubDoc::parse_str(&rendered, Some("ass")).unwrap();
        let reparsed_texts: Vec<&str> = reparsed.cues.iter().map(|c| c.text.as_str()).collect();
        assert!(reparsed_texts.contains(&"İlk"));
        assert!(reparsed_texts.contains(&"Tabela"));
        assert!(reparsed_texts.contains(&"Diyalog"));
        assert!(reparsed_texts.contains(&"YeniÇakışan"));
        assert!(!reparsed_texts.contains(&"EskiÇakışan"));

        // Different format: newer wins.
        a1.merge_window(&w2);
        assert_eq!(a1.format, SubFormat::Srt);
        assert_eq!(a1.cues.len(), w2.cues.len());
    }
}
