//! Lean keyless machine translation for text subtitles (timing is never touched).
//!
//! Edge keyless JSON batch (primary, exact 1:1 alignment) with a Google
//! `clients5`/`gtx` fallback and a circuit breaker. TLS verification is the
//! `util::client()` default. Adapted from the pre-`ec0fe1f` `translate.rs`
//! (project code). Phrase cache entries are scoped to the source language.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::watch;

use crate::services::subtitle_extract::SubDoc;

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const MEM_CACHE_CAP: usize = 512;
const BATCH_LINES: usize = 96;
const PARALLEL: usize = 4;
const HEDGE_AFTER: Duration = Duration::from_millis(2500);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TranslationProgress {
    pub done: usize,
    pub total: usize,
}

static PROGRESS: std::sync::LazyLock<watch::Sender<TranslationProgress>> =
    std::sync::LazyLock::new(|| watch::channel(TranslationProgress::default()).0);

pub(crate) fn subscribe_progress() -> watch::Receiver<TranslationProgress> {
    PROGRESS.subscribe()
}

pub(crate) fn report_progress(done: usize, total: usize) {
    PROGRESS.send_replace(TranslationProgress { done, total });
}

const BATCH_BYTES: usize = 3500;

struct BoundedCache {
    map: HashMap<(String, String), String>,
    order: VecDeque<(String, String)>,
}

static CACHE: OnceLock<Mutex<BoundedCache>> = OnceLock::new();

fn cache() -> &'static Mutex<BoundedCache> {
    CACHE.get_or_init(|| {
        Mutex::new(BoundedCache {
            map: HashMap::new(),
            order: VecDeque::new(),
        })
    })
}

fn cache_get(k: &(String, String)) -> Option<String> {
    cache().lock().ok().and_then(|c| c.map.get(k).cloned())
}

fn cache_put(k: (String, String), v: String) {
    if let Ok(mut c) = cache().lock() {
        if c.map.insert(k.clone(), v).is_none() {
            c.order.push_back(k);
            while c.order.len() > MEM_CACHE_CAP {
                if let Some(old) = c.order.pop_front() {
                    c.map.remove(&old);
                }
            }
        }
    }
}

fn client() -> &'static reqwest::Client {
    crate::util::http::client()
}

// --- Edge (primary, short-lived JWT auth) -----------------------------------

const EDGE_AUTH_URL: &str = "https://edge.microsoft.com/translate/auth";
const EDGE_TRANSLATE_URL: &str = "https://edge.microsoft.com/translate/translatetext";
const EDGE_TOKEN_FALLBACK_TTL_SECS: u64 = 8 * 60;
const GOOGLE_CONCURRENCY: usize = 3;

struct EdgeToken {
    token: String,
    expires_at: u64,
}

static EDGE_TOKEN: OnceLock<Mutex<Option<EdgeToken>>> = OnceLock::new();
static EDGE_AUTH_OFF_UNTIL: AtomicU64 = AtomicU64::new(0);

fn edge_token_cache() -> &'static Mutex<Option<EdgeToken>> {
    EDGE_TOKEN.get_or_init(|| Mutex::new(None))
}

fn decode_base64url(input: &str) -> Option<Vec<u8>> {
    let mut buf = 0u32;
    let mut bits = 0u8;
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            b'=' | b'\r' | b'\n' | b' ' => continue,
            _ => return None,
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

fn jwt_exp(token: &str) -> Option<u64> {
    let payload = token.split('.').nth(1)?;
    let bytes = decode_base64url(payload)?;
    let val: Value = serde_json::from_slice(&bytes).ok()?;
    val.get("exp").and_then(Value::as_u64)
}

pub(crate) async fn prefetch_token() {
    if !edge_open() {
        let _ = fetch_edge_token(None).await;
    }
}

async fn fetch_edge_token(rejected: Option<&str>) -> Result<String, String> {
    static AUTH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = AUTH.lock().await;
    let now = unix_now();
    {
        if let Ok(guard) = edge_token_cache().lock() {
            if let Some(cached) = guard.as_ref() {
                if cached.expires_at > now && Some(cached.token.as_str()) != rejected {
                    return Ok(cached.token.clone());
                }
            }
        }
        // A failed auth is not retried on every group.
        if EDGE_AUTH_OFF_UNTIL.load(Ordering::Relaxed) > now {
            return Err("edge auth cooling down".into());
        }
    }
    let fail = |e: String| {
        EDGE_AUTH_OFF_UNTIL.store(unix_now() + 600, Ordering::Relaxed);
        e
    };
    let resp = client()
        .get(EDGE_AUTH_URL)
        .header(reqwest::header::USER_AGENT, UA)
        .timeout(Duration::from_secs(3))
        .send()
        .await
        .map_err(|e| fail(format!("edge auth: {}", e.without_url())))?;
    if !resp.status().is_success() {
        return Err(fail(format!("edge auth HTTP {}", resp.status().as_u16())));
    }
    let token = resp
        .text()
        .await
        .map_err(|e| format!("edge auth body: {}", e.without_url()))?
        .trim()
        .to_string();
    if token.is_empty() {
        return Err("edge auth empty token".into());
    }
    let expires_at = jwt_exp(&token)
        .map(|exp| exp.saturating_sub(30))
        .filter(|&exp| exp > unix_now())
        .unwrap_or_else(|| unix_now() + EDGE_TOKEN_FALLBACK_TTL_SECS);
    if let Ok(mut guard) = edge_token_cache().lock() {
        *guard = Some(EdgeToken {
            token: token.clone(),
            expires_at,
        });
    }
    Ok(token)
}

fn edge_request(client: &reqwest::Client, sl: &str, tl: &str) -> reqwest::RequestBuilder {
    let req = client.post(EDGE_TRANSLATE_URL)
        .header(reqwest::header::USER_AGENT, UA)
        .query(&[("to", tl), ("isEnterpriseClient", "false")]);
    // Edge auto-detects when "from" is absent.
    if sl == "auto" { req } else { req.query(&[("from", sl)]) }
}

async fn translate_batch_edge_once(
    lines: &[String],
    tl: &str,
    sl: &str,
    token: Option<&str>,
) -> Result<Vec<String>, (u16, String)> {
    let mut req = edge_request(client(), sl, tl);
    if let Some(token) = token {
        req = req.bearer_auth(token);
    }
    let resp = req
        .timeout(Duration::from_secs(8))
        .json(lines)
        .send()
        .await
        .map_err(|e| (0, e.without_url().to_string()))?;
    let status = resp.status().as_u16();
    if !resp.status().is_success() {
        return Err((status, format!("HTTP {status}")));
    }
    let body: Value = resp
        .json()
        .await
        .map_err(|e| (0, format!("edge parse: {}", e.without_url())))?;
    let arr = body
        .as_array()
        .ok_or_else(|| (0, "edge response not array".to_string()))?;
    if arr.len() != lines.len() {
        return Err((
            0,
            format!("edge count mismatch: {} vs {}", arr.len(), lines.len()),
        ));
    }
    arr.iter()
        .map(|i| {
            if i.pointer("/translations/0/to").and_then(Value::as_str) != Some(tl) {
                return Err((0, "wrong translation language".into()));
            }
            i.pointer("/translations/0/text")
                .and_then(Value::as_str)
                .map(|t| t.trim().to_string())
                .ok_or_else(|| (0, "edge missing text".to_string()))
        })
        .collect()
}

async fn translate_batch_edge(lines: &[String], tl: &str, sl: &str) -> Result<Vec<String>, String> {
    // The auth endpoint is optional: it answered 404 on 2026-12-13 while
    // translatetext accepted unauthenticated requests. Bearer only when issued.
    // Prefetch runs alongside extraction. Never queue the urgent request
    // behind a slow optional auth endpoint. A 401 still refreshes below.
    let token = edge_token_cache().lock().ok().and_then(|cached| {
        cached.as_ref().filter(|t| t.expires_at > unix_now()).map(|t| t.token.clone())
    });
    match translate_batch_edge_once(lines, tl, sl, token.as_deref()).await {
        Ok(v) => Ok(v),
        Err((401, e)) => {
            let refreshed = fetch_edge_token(token.as_deref()).await.map_err(|_| e)?;
            translate_batch_edge_once(lines, tl, sl, Some(&refreshed))
                .await
                .map_err(|(_, e)| e)
        }
        Err((_, e)) => Err(e),
    }
}

// --- Circuit breaker --------------------------------------------------------

static EDGE_OFF_UNTIL: AtomicU64 = AtomicU64::new(0);

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn edge_open() -> bool {
    EDGE_OFF_UNTIL.load(Ordering::Relaxed) > unix_now()
}

fn edge_trip_secs(err: &str) -> u64 {
    if err.contains("HTTP 401") || err.contains("HTTP 403") {
        15 * 60
    } else if err.contains("HTTP 429") {
        120
    } else {
        30
    }
}

// --- Google fallback --------------------------------------------------------

async fn with_backoff<F, Fut>(mut send: F) -> Result<reqwest::Response, String>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = reqwest::Result<reqwest::Response>>,
{
    let mut last = None;
    for delay in [0u64, 350] {
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        match send().await {
            Ok(r) if matches!(r.status().as_u16(), 429 | 403 | 503) => last = Some(r.status()),
            Ok(r) if !r.status().is_success() => return Err(format!("HTTP {}", r.status())),
            Ok(r) => return Ok(r),
            Err(e) => return Err(e.without_url().to_string()),
        }
    }
    Err(last.map_or_else(
        || "rate-limited".into(),
        |s| format!("rate-limited (HTTP {s})"),
    ))
}

fn google_request(client: &reqwest::Client, sl: &str, tl: &str, client_id: &str, text: &str) -> reqwest::RequestBuilder {
    client
        .get("https://translate.googleapis.com/translate_a/single")
        .header(reqwest::header::USER_AGENT, UA)
        .timeout(Duration::from_secs(6))
        .query(&[
            ("client", client_id),
            ("sl", sl),
            ("tl", tl),
            ("dt", "t"),
            ("q", text),
        ])
}

async fn google_single_endpoint(text: &str, tl: &str, sl: &str, client_id: &str) -> Result<String, String> {
    let resp = with_backoff(|| google_request(client(), sl, tl, client_id, text).send()).await?;
    let body: Value = resp.json().await.map_err(|e| e.without_url().to_string())?;
    let out: String = body
        .get(0)
        .and_then(Value::as_array)
        .map_or_else(String::new, |segs| {
            segs.iter()
                .filter_map(|s| s.get(0).and_then(Value::as_str))
                .collect()
        });
    if out.is_empty() {
        return Err(format!("empty {client_id} response"));
    }
    Ok(out)
}

async fn google_one(text: &str, tl: &str, sl: &str) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(String::new());
    }
    match google_single_endpoint(text, tl, sl, "gtx").await {
        Ok(out) => Ok(out),
        Err(_) => google_single_endpoint(text, tl, sl, "clients5").await,
    }
}

async fn translate_batch_google(
    lines: &[String],
    tl: &str,
    sl: &str,
    singles: &AtomicU64,
) -> Result<Vec<String>, String> {
    if lines.is_empty() {
        return Ok(Vec::new());
    }
    // Preserve the small single-line rescue budget. A numbered batch must
    // come back with every index exactly once before we can trust it.
    if lines.len() > 1 && lines.iter().all(|s| parse_numbered_prefix(s).is_some()) {
        static FALLBACK: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
        let _permit = FALLBACK.acquire().await;
        let text = lines.join("\n");
        if google_request(client(), sl, tl, "gtx", &text).build()
            .map_or(true, |r| r.url().as_str().len() > 7800) {
            return Err("batch limit".into());
        }
        let out = google_one(&text, tl, sl).await?;
        let result: Vec<_> = out.lines().map(str::to_owned).collect();
        if result.len() != lines.len() || result.iter().any(|s| parse_numbered_prefix(s).is_none())
            || resolve_translated_lines(&result, lines.len()).iter().any(Option::is_none)
        {
            return Err("batch limit".into());
        }
        return Ok(result);
    }
    // One request per line keeps alignment exact; the budget counts requests.
    let n = lines.len() as u64;
    singles
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |b| b.checked_sub(n))
        .map_err(|_| "single request budget")?;
    let mut out = vec![String::new(); lines.len()];
    let mut ok_count = 0usize;
    let mut last_err = String::from("google translate failed");
    for (chunk_idx, chunk) in lines.chunks(GOOGLE_CONCURRENCY).enumerate() {
        let base = chunk_idx * GOOGLE_CONCURRENCY;
        let mut set = tokio::task::JoinSet::new();
        for (offset, line) in chunk.iter().enumerate() {
            let line = line.clone();
            let tl = tl.to_string();
            let sl = sl.to_owned();
            set.spawn(async move {
                static REQUESTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(GOOGLE_CONCURRENCY);
                let _permit = REQUESTS.acquire().await;
                (base + offset, google_one(&line, &tl, &sl).await)
            });
        }
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok((idx, Ok(text))) => {
                    out[idx] = text.trim().to_string();
                    ok_count += 1;
                }
                Ok((_, Err(e))) => last_err = e,
                Err(e) => last_err = e.to_string(),
            }
        }
    }
    // A missing line must not become an empty cue: the caller retries the group.
    if ok_count != lines.len() {
        return Err(last_err);
    }
    Ok(out)
}

async fn translate_with_fallback<E, EFut, G, GFut>(
    lines: &[String],
    edge_cooling_down: bool,
    edge: E,
    google: G,
) -> (Result<Vec<String>, String>, Option<u64>)
where
    E: FnOnce() -> EFut,
    EFut: Future<Output = Result<Vec<String>, String>>,
    G: FnOnce() -> GFut,
    GFut: Future<Output = Result<Vec<String>, String>>,
{
    if lines.is_empty() {
        return (Ok(Vec::new()), None);
    }
    let mut tripped = None;
    if !edge_cooling_down {
        match edge().await {
            Ok(v) if v.len() == lines.len() => return (Ok(v), None),
            Ok(v) => {
                let err = format!("edge count mismatch: {} vs {}", v.len(), lines.len());
                tripped = Some(edge_trip_secs(&err));
            }
            // Too much for one request says nothing against the service: the
            // caller sends it in halves.
            Err(e) if lines.len() > 1 && over_limit(&e) => return (Err(e), None),
            Err(e) => {
                tripped = Some(edge_trip_secs(&e));
            }
        }
    }
    (google().await, tripped)
}

async fn hedged_edge(lines: &[String], tl: &str, sl: &str) -> Result<Vec<String>, String> {
    let first = translate_batch_edge(lines, tl, sl);
    tokio::pin!(first);
    let result = tokio::select! {
        r = &mut first => r,
        () = tokio::time::sleep(HEDGE_AFTER), if !edge_open() => {
            // A sibling may have received 429 while this timer was running.
            if edge_open() { return first.await; }
            let backup = translate_batch_edge(lines, tl, sl);
            tokio::pin!(backup);
            tokio::select! {
                r = &mut first => match r {
                    Err(ref e) if !over_limit(e) && !e.contains("HTTP 429") => backup.await,
                    r => r,
                },
                r = &mut backup => match r {
                    Err(ref e) if !over_limit(e) && !e.contains("HTTP 429") => first.await,
                    r => r,
                },
            }
        }
    };
    if let Err(e) = &result {
        if e.contains("HTTP 429") {
            EDGE_OFF_UNTIL.fetch_max(unix_now() + edge_trip_secs(e), Ordering::Relaxed);
        }
    }
    result
}

/// Translates lines 1:1 (Edge first, Google when Edge fails or is cooling down).
async fn translate_batch_free_mt(
    lines: &[String],
    tl: &str,
    sl: &str,
    singles: &AtomicU64,
) -> Result<Vec<String>, String> {
    let (res, tripped) = translate_with_fallback(
        lines,
        edge_open(),
        || hedged_edge(lines, tl, sl),
        || translate_batch_google(lines, tl, sl, singles),
    )
    .await;
    if let Some(secs) = tripped {
        EDGE_OFF_UNTIL.fetch_max(unix_now() + secs, Ordering::Relaxed);
        tracing::warn!(
            cooldown_s = secs,
            "translate: edge failed, using Google MT for a while"
        );
    }
    res
}

// --- Document pipeline ------------------------------------------------------

// One JSON string, including its quotes and one array separator.
fn line_bytes(text: &str) -> usize {
    text.bytes().fold(3, |n, b| n + match b {
        b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 8 | 12 => 2,
        0..=31 => 6,
        _ => 1,
    })
}

/// Index batches over the translatable cues (bounded by line count and UTF-8 bytes).
pub(crate) fn plan_batches(texts: &[(usize, &str)]) -> Vec<Vec<usize>> {
    let (mut out, mut cur, mut bytes) = (Vec::new(), Vec::new(), 1usize);
    for (n, (_, t)) in texts.iter().enumerate() {
        let cost = line_bytes(t);
        if !cur.is_empty() && (cur.len() >= BATCH_LINES || bytes + cost > BATCH_BYTES) {
            out.push(std::mem::take(&mut cur));
            bytes = 1;
        }
        cur.push(n);
        bytes += cost;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

pub(crate) async fn translate_doc_with<F, Fut>(
    doc: &mut SubDoc,
    group: &[usize],
    lang: &str,
    mut cancel: watch::Receiver<bool>,
    send: F,
) -> Result<(), String>
where
    F: FnMut(Vec<String>) -> Fut,
    Fut: Future<Output = Result<Vec<String>, String>>,
{
    if *cancel.borrow() {
        return Err(String::new());
    }
    tokio::select! {
        biased;
        _=cancel.changed()=>Err(String::new()),
        r=translate_groups(doc,group,lang,send,group.len() > 6, None)=>r,
    }
}

/// Parse flexible numbered prefixes: `[1]`, `(1)`, `1.`, `1)`.
pub(crate) fn parse_numbered_prefix(s: &str) -> Option<(usize, &str)> {
    let s = s.trim();
    if let Some(rest) = s.strip_prefix('[') {
        let close = rest.find(']')?;
        let digits = &rest[..close];
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            let n: usize = digits.parse().ok()?;
            if n > 0 {
                return Some((n, rest[close + 1..].trim()));
            }
        }
    } else if let Some(rest) = s.strip_prefix('(') {
        let close = rest.find(')')?;
        let digits = &rest[..close];
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            let n: usize = digits.parse().ok()?;
            if n > 0 {
                return Some((n, rest[close + 1..].trim()));
            }
        }
    } else {
        let digit_end = s.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digit_end > 0 {
            let after = &s[digit_end..];
            if let Some(rest) = after.strip_prefix('.').or_else(|| after.strip_prefix(')')) {
                if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                    let n: usize = s[..digit_end].parse().ok()?;
                    if n > 0 {
                        return Some((n, rest.trim()));
                    }
                }
            }
        }
    }
    None
}

fn is_valid_translated_line(text: &str) -> bool {
    !text.is_empty()
        && !text.contains(['\r', '\n', '{', '}', '<', '>'])
        && !text.contains("\\N")
}

fn resolve_translated_lines(result: &[String], expected: usize) -> Vec<Option<String>> {
    let mut resolved: Vec<Option<String>> = vec![None; expected];
    let exact_count = result.len() == expected;
    for (i, raw) in result.iter().enumerate() {
        let trimmed = raw.trim();
        if let Some((num, text)) = parse_numbered_prefix(trimmed) {
            if num >= 1 && num <= expected {
                if is_valid_translated_line(text) && resolved[num - 1].is_none() {
                    resolved[num - 1] = Some(text.to_string());
                }
                continue;
            }
        }
        if exact_count && is_valid_translated_line(trimmed) && resolved[i].is_none() {
            resolved[i] = Some(trimmed.to_string());
        }
    }
    resolved
}

/// The service refused the request for its size.
fn over_limit(err: &str) -> bool {
    ["batch limit", "HTTP 400", "HTTP 413"].iter().any(|e| err.contains(e))
}

/// Keep formatting tokens, breaks and speaker labels out of MT. A numbered
/// prefix catches reordered, merged and missing responses before caching.
///
/// One cue can hold many phrases (line breaks, tags), so what is sent at once
/// is bounded by the phrases, not by the cues. `doc` changes only when all of
/// it is answered; after a failure the answered part comes from the cache.
#[cfg(test)]
pub(crate) async fn translate_group<F, Fut>(
    doc: &mut SubDoc,
    ids: &[usize],
    lang: &str,
    send: F,
) -> Result<(), String>
where
    F: FnMut(Vec<String>) -> Fut,
    Fut: Future<Output = Result<Vec<String>, String>>,
{
    translate_groups(doc, ids, lang, send, false, None).await
}

fn speaker(line: &str) -> bool {
    line.starts_with(['-', '–', '—']) || line.split_once(':').is_some_and(|(name, _)|
        !name.is_empty() && name.len() <= 32 && name.chars().all(|c| c.is_alphabetic() || c == ' '))
}

fn unfinished(text: &str) -> bool {
    !text.ends_with(['.', '!', '?', '…', '"', '”', '。', '？', '！'])
}

fn join_cue(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if !out.is_empty() {
            let previous = out.rsplit('\n').next().unwrap_or_default();
            let keep_break = speaker(line) || !unfinished(previous)
                || (speaker(previous) && line.starts_with(char::is_uppercase))
                || line.starts_with("<t") || previous.ends_with('>');
            out.push(if keep_break { '\n' } else { ' ' });
        }
        out.push_str(line);
    }
    out
}

// Split only at a word boundary. The original speaker and markup slots never
// move between cues, even when the translator reorders the words.
fn split_near(text: &str, ratio: f64) -> Option<(&str, &str)> {
    split_reserving(text, ratio, 1)
}

fn split_reserving(text: &str, ratio: f64, following: usize) -> Option<(&str, &str)> {
    // Reserve one word for each later cue when Turkish has enough words.
    let boundaries = text.split_whitespace().count().saturating_sub(following).max(1);
    let target = (text.chars().count() as f64 * ratio).round() as usize;
    let (_, (i, _)) = text.char_indices().enumerate()
        .filter(|(_, (_, c))| *c == ' ')
        .take(boundaries)
        .min_by_key(|(n, _)| n.abs_diff(target))?;
    Some((text[..i].trim_end(), text[i..].trim_start()))
}

fn balanced(text: String) -> String {
    if text.chars().count() > 42 && !text.contains(['\n', '<']) && !speaker(&text) {
        if let Some((left, right)) = split_near(&text, 0.5) {
            return format!("{left}\n{right}");
        }
    }
    text
}

async fn translate_groups<F, Fut>(
    doc: &mut SubDoc,
    ids: &[usize],
    lang: &str,
    mut send: F,
    parallel: bool,
    updates: Option<&tokio::sync::mpsc::Sender<SubDoc>>,
) -> Result<(), String>
where
    F: FnMut(Vec<String>) -> Fut,
    Fut: Future<Output = Result<Vec<String>, String>>,
{
    let mut parts = Vec::<String>::new();
    let mut slots = Vec::new();
    let mut ranges = Vec::new();
    let mut ids = ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    let mut groups = Vec::new();
    let mut remaining = ids.iter().copied().peekable();
    while let Some(idx) = remaining.next() {
        let start = parts.len();
        let cue = &doc.cues[idx];
        let mut joined = join_cue(&cue.anchor.translatable);
        let plain = |s: &str| !s.is_empty() && !speaker(s) && !s.contains(['<', '\n', '\u{a0}'])
            && s.chars().count() <= 48 && s.chars().any(char::is_alphabetic);
        let mut weights = vec![joined.chars().count()];
        if plain(&joined) {
            while weights.len() < 4 && unfinished(&joined) {
                let Some(&next) = remaining.peek() else { break };
                if next != idx + weights.len() { break; }
                let end = doc.cues[next - 1].end_ms;
                let other = &doc.cues[next];
                let tail = join_cue(&other.anchor.translatable);
                if !plain(&tail) || !(end..=end.saturating_add(750)).contains(&other.start_ms) {
                    break;
                }
                remaining.next();
                weights.push(tail.chars().count());
                joined.push(' ');
                joined.push_str(&tail);
            }
        }
        groups.push((idx, weights));
        let mut rest = joined.as_str();
        while !rest.is_empty() {
            if rest.starts_with(['<', '\n', '\u{a0}']) {
                let n = if rest.starts_with('<') {
                    rest.find('>').map_or(1, |i| i + 1)
                } else {
                    rest.chars().next().unwrap().len_utf8()
                };
                parts.push(rest[..n].into());
                rest = &rest[n..];
                continue;
            }
            let n = rest.find(['<', '\n', '\u{a0}']).unwrap_or(rest.len());
            let raw = &rest[..n];
            rest = &rest[n..];
            let mut phrase = raw.trim_start_matches([' ', '-', '–', '—']).trim_end();
            if let Some((speaker, line)) = phrase.split_once(':') {
                if speaker.len() <= 32
                    && !line.trim().is_empty()
                    && speaker.chars().all(|ch| ch.is_alphabetic() || ch == ' ')
                {
                    phrase = line.trim();
                }
            }
            if phrase.is_empty() || !phrase.chars().any(char::is_alphabetic) {
                parts.push(raw.into());
                continue;
            }
            let at = phrase.as_ptr() as usize - raw.as_ptr() as usize;
            parts.push(raw[..at].into());
            let key = (phrase.to_string(), format!("{lang}:tr:v3"));
            if let Some(hit) = cache_get(&key) {
                parts.push(hit);
            } else {
                slots.push((parts.len(), key));
                parts.push(String::new());
            }
            parts.push(raw[at + phrase.len()..].into());
        }
        ranges.push(start..parts.len());
    }
    // The widest number a line can get counts with it.
    let prefix = format!("[{BATCH_LINES}] ");
    slots.retain(|(slot, key)| {
        let fits = 1 + prefix.len() + line_bytes(&key.0) <= BATCH_BYTES;
        if !fits {
            parts[*slot].clone_from(&key.0);
        }
        fits
    });
    let mut pending_slots = vec![false; parts.len()];
    for &(slot, _) in &slots { pending_slots[slot] = true; }
    let mut unique = HashMap::with_capacity(slots.len());
    let mut copies = HashMap::<usize, Vec<usize>>::new();
    slots.retain(|(slot, key)| {
        let first = *unique.entry(key.0.clone()).or_insert(*slot);
        copies.entry(first).or_default().push(*slot);
        first == *slot
    });
    let lines: Vec<String> = slots.iter().map(|(_, k)| format!("{prefix}{}", k.0)).collect();
    let view: Vec<_> = lines.iter().map(String::as_str).enumerate().collect();
    let mut queue: VecDeque<_> = plan_batches(&view).into_iter()
        .map(|batch| batch.into_iter().map(|i| slots[i].clone()).collect::<Vec<_>>())
        .collect();
    let mut any = queue.is_empty();
    let mut requests = Vec::with_capacity(PARALLEL);
    let mut last = tokio::time::Instant::now();
    let mut dirty = false;
    let mut ready = vec![true; doc.cues.len()];
    let total = doc.cues.iter().filter(|c| c.anchor.should_translate).count();
    while !queue.is_empty() || !requests.is_empty() {
        let limit = if !parallel { 1 } else if updates.is_some() && edge_open() { 2 } else { PARALLEL };
        while requests.len() < limit {
            let Some(group) = queue.pop_front() else { break };
            let lines = group.iter().enumerate().map(|(i, (_, k))| format!("[{}] {}", i + 1, k.0)).collect();
            requests.push((group, Box::pin(send(lines))));
        }
        // Refill the first free slot without waiting for the slowest request.
        let next_reply = std::future::poll_fn(|cx| {
            for (i, (_, request)) in requests.iter_mut().enumerate() {
                if let std::task::Poll::Ready(result) = request.as_mut().poll(cx) {
                    return std::task::Poll::Ready((i, result));
                }
            }
            std::task::Poll::Pending
        });
        let (i, reply) = tokio::select! {
            result = next_reply => result,
            () = async { tokio::time::sleep_until(last + Duration::from_millis(500)).await }, if dirty => {
                // Flush even when the last outstanding request is a straggler.
                if let Some(tx) = updates {
                    let mut flags = ready.iter().copied();
                    let mut snapshot = doc.subset(|_| flags.next().unwrap_or(false));
                    let mut removed = 0;
                    for ((idx, weights), range) in groups.iter().zip(&ranges) {
                        if ready[*idx] {
                            distribute(&mut snapshot, *idx - removed, weights, &parts[range.clone()].concat());
                        } else {
                            removed += weights.len();
                        }
                    }
                    let _ = tx.try_send(snapshot);
                }
                dirty = false;
                last = tokio::time::Instant::now();
                continue;
            }
        };
        let (mut group, _) = requests.swap_remove(i);
        let result = match reply {
            Ok(v) => v,
            Err(e) if group.len() > 1 && over_limit(&e) => {
                let rest = group.split_off(group.len() / 2);
                queue.push_front(rest);
                queue.push_front(group);
                continue;
            }
            Err(e) => return Err(e),
        };
        let resolved = resolve_translated_lines(&result, group.len());
        let good = resolved.iter().any(Option::is_some);
        if !good && group.len() > 1 { return Err("invalid translation".into()); }
        any |= good;
        for ((slot, key), maybe) in group.into_iter().zip(resolved) {
            let text = if let Some(text) = maybe {
                cache_put(key, text.clone());
                text
            } else {
                key.0
            };
            for &at in &copies[&slot] { parts[at].clone_from(&text); }
        }
        if updates.is_some() {
            let pending = |r: &std::ops::Range<usize>| r.clone().any(|i| pending_slots[i] && parts[i].is_empty());
            for ((idx, weights), range) in groups.iter().zip(&ranges) {
                ready[*idx..*idx + weights.len()].fill(!pending(range));
            }
            let done = total - ready.iter().filter(|&&v| !v).count();
            report_progress(done, total);
            dirty = done < total;
        }
    }
    if !any { return Err("invalid translation".into()); }
    for ((idx, weights), r) in groups.into_iter().zip(ranges) {
        distribute(doc, idx, &weights, &parts[r].concat());
    }
    Ok(())
}

fn distribute(doc: &mut SubDoc, idx: usize, weights: &[usize], mut text: &str) {
    let mut total = weights.iter().sum::<usize>();
    for (offset, &weight) in weights.iter().enumerate() {
        let part = if offset + 1 == weights.len() {
            text
        } else if let Some((left, right)) = split_reserving(text, weight as f64 / total as f64, weights.len() - offset - 1) {
            text = right;
            left
        } else {
            // A single Turkish word can span multiple intervals.
            text
        };
        doc.cues[idx + offset].text = balanced(part.to_owned());
        total -= weight;
    }
}

pub(crate) async fn translate_remaining(
    doc: &mut SubDoc, ids: &[usize], lang: &str, mut cancel: watch::Receiver<bool>,
    singles: &AtomicU64, updates: tokio::sync::mpsc::Sender<SubDoc>,
) -> Result<(), String> {
    if *cancel.borrow() { return Err(String::new()); }
    tokio::select! {
        biased;
        _ = cancel.changed() => Err(String::new()),
        result = translate_groups(doc, ids, lang, |v| batch_from(v, singles, lang), true, Some(&updates)) => result,
    }
}

pub(crate) async fn batch(lines: Vec<String>, singles: &AtomicU64) -> Result<Vec<String>, String> {
    batch_from(lines, singles, "auto").await
}

pub(crate) fn source_language(lang: &str) -> String {
    crate::util::lang_code(lang)
        .filter(|code| code.bytes().all(|b| b.is_ascii_lowercase()))
        .unwrap_or_else(|| "auto".into())
}

pub(crate) async fn batch_from(lines: Vec<String>, singles: &AtomicU64, lang: &str) -> Result<Vec<String>, String> {
    let sl = source_language(lang);
    if lines.iter().any(|line| parse_numbered_prefix(line).is_none()) {
        return translate_batch_free_mt(&lines, "tr", &sl, singles).await;
    }
    let dir = crate::bridge::subfiles::cache_dir().join("auto_tr_trans");
    let paths = lines.iter().map(|line| {
        let text = parse_numbered_prefix(line).map_or(line.as_str(), |(_, t)| t);
        phrase_path(&dir, &sl, text)
    }).collect::<Vec<_>>();
    let (paths, mut hits) = tokio::task::spawn_blocking(move || {
        let hits = paths.iter().map(|p| read_phrase(p)).collect::<Vec<_>>();
        (paths, hits)
    }).await.map_err(|_| "cache read")?;
    let mut missing = Vec::new();
    let mut request = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if hits[i].is_none() {
            missing.push(i);
            let text = parse_numbered_prefix(line).map_or(line.as_str(), |(_, t)| t);
            request.push(format!("[{}] {text}", missing.len()));
        }
    }
    if !request.is_empty() {
        let result = translate_batch_free_mt(&request, "tr", &sl, singles).await?;
        let mut writes = Vec::new();
        for (idx, value) in missing.into_iter().zip(resolve_translated_lines(&result, request.len())) {
            if let Some(text) = value {
                writes.push((paths[idx].clone(), text.clone()));
                hits[idx] = Some(text);
            }
        }
        tokio::task::spawn_blocking(move || {
            for (path, text) in writes { write_phrase(&path, &text); }
        });
    }
    Ok(hits.into_iter().enumerate().map(|(i, text)|
        format!("[{}] {}", i + 1, text.unwrap_or_default())).collect())
}

fn phrase_path(dir: &std::path::Path, sl: &str, text: &str) -> std::path::PathBuf {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("mt3\0{sl}\0tr\0{text}").as_bytes());
    dir.join(format!("{digest:x}.mt"))
}

fn read_phrase(path: &std::path::Path) -> Option<String> {
    if path.metadata().ok()?.len() > 16_384 { return None; }
    std::fs::read_to_string(path).ok().filter(|s| is_valid_translated_line(s))
}

fn write_phrase(path: &std::path::Path, text: &str) {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    if !is_valid_translated_line(text) { return; }
    let Some(parent) = path.parent() else { return };
    if std::fs::create_dir_all(parent).is_err() { return; }
    let tmp = path.with_extension(format!("{}.{}.part", std::process::id(), SERIAL.fetch_add(1, Ordering::Relaxed)));
    if std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, path)).is_err() {
        let _ = std::fs::remove_file(tmp);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ASS: &str = "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize\nStyle: Default,Arial,20\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:03.50,Default,,0,0,0,,{\\an8\\pos(640,120)}Hello {\\i1}world{\\i0}\nDialogue: 0,0:00:04.00,0:00:05.00,Default,,0,0,0,,{\\p1}m 0 0 l 10 10{\\p0}\nDialogue: 0,0:00:06.00,0:00:07.25,Default,,0,0,0,,Bye\\Nnow\n";

    fn fake(lines: Vec<String>) -> std::future::Ready<Result<Vec<String>, String>> {
        std::future::ready(Ok(lines
            .iter()
            .map(|l| {
                l.replace("Hello", "Merhaba")
                    .replace("world", "dünya")
                    .replace("Bye", "Hoşça kal")
            })
            .collect()))
    }

    #[test]
    fn ass_translation_keeps_tags_and_timing() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let mut doc = SubDoc::parse_str(ASS, Some("ass")).unwrap();
        let before: Vec<(u64, u64)> = doc.cues.iter().map(|c| (c.start_ms, c.end_ms)).collect();
        let (_tx, rx) = watch::channel(false);
        rt.block_on(translate_doc_with(&mut doc, &[0, 2], "en", rx, fake))
            .unwrap();
        let after: Vec<(u64, u64)> = doc.cues.iter().map(|c| (c.start_ms, c.end_ms)).collect();
        assert_eq!(before, after);
        let out = doc.render();
        assert!(out.contains("{\\an8\\pos(640,120)}"), "{out}");
        assert!(
            out.contains("Merhaba") && out.contains("dünya") && out.contains("Hoşça kal"),
            "{out}"
        );
        assert!(
            out.contains("{\\p1}m 0 0 l 10 10{\\p0}"),
            "drawing kept verbatim: {out}"
        );
        assert!(out.contains("0:00:01.00,0:00:03.50"), "{out}");
        assert!(out.contains("0:00:06.00,0:00:07.25"), "{out}");
    }

    #[test]
    fn cancellation_stops_before_writing() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let mut doc = SubDoc::parse_str(ASS, Some("ass")).unwrap();
        let (tx, rx) = watch::channel(false);
        tx.send(true).unwrap();
        let r = rt.block_on(translate_doc_with(&mut doc, &[0, 2], "en", rx, fake));
        assert_eq!(r, Err(String::new()));
        assert!(!doc.render().contains("Merhaba"));
    }

    #[tokio::test]
    async fn source_language_reaches_both_request_builders() {
        let client = reqwest::Client::new();
        for (lang, edge, google) in [("eng", Some("en"), "en"), ("und", None, "auto")] {
            let sl = source_language(lang);
            let a = edge_request(&client, &sl, "tr").build().unwrap();
            let b = google_request(&client, &sl, "tr", "gtx", "No.").build().unwrap();
            let query = |r: &reqwest::Request, key: &str| r.url().query_pairs()
                .find(|(k, _)| k.as_ref() == key).map(|(_, v)| v.into_owned());
            assert_eq!(query(&a, "from").as_deref(), edge);
            assert_eq!(query(&b, "sl").as_deref(), Some(google));
        }
    }

    #[test]
    fn language_and_sentence_boundaries() {
        assert_eq!(source_language("eng"), "en");
        assert_eq!(source_language("en-US"), "en");
        assert_eq!(source_language("und"), "auto");
        assert_eq!(source_language(""), "auto");
        assert_eq!(join_cue("If you really\nwant to leave."), "If you really want to leave.");
        assert_eq!(join_cue("- No.\n  - Wait!"), "- No.\n- Wait!");
        assert_eq!(join_cue("- I know\n- you do"), "- I know\n- you do");
        assert_eq!(balanced("Bir iki üç dört beş altı yedi sekiz dokuz on".into()).lines().count(), 2);
    }

    #[tokio::test]
    async fn ass_and_srt_markup_survive_joined_lines() {
        let ass = ASS.replace("Bye\\Nnow", "{\\an8}{\\i1}Stay\\Nwith me.{\\i0}");
        let srt = "1\n00:00:01,000 --> 00:00:02,000\n<i><b>Stay\nwith me.</b></i>\n";
        for (fmt, body, idx, expected) in [
            ("ass", ass.as_str(), 2, "{\\an8}{\\i1}Benimle kal.{\\i0}"),
            ("srt", srt, 0, "<i><b>Benimle kal.</b></i>"),
        ] {
            let mut doc = SubDoc::parse_str(body, Some(fmt)).unwrap();
            translate_group(&mut doc, &[idx], fmt, |lines| async move {
                assert_eq!(lines, ["[1] Stay with me."]);
                Ok(vec!["[1] Benimle kal.".into()])
            }).await.unwrap();
            assert!(doc.render().contains(expected));
        }
    }

    #[tokio::test]
    async fn connected_cues_keep_both_intervals_and_speakers() {
        let mut doc = SubDoc::parse_str("1\n00:00:01,000 --> 00:00:02,000\nIf you\nwant\n\n2\n00:00:02,100 --> 00:00:03,000\nto go.\n\n3\n00:00:03,100 --> 00:00:04,000\n- No!\n- Wait!\n", None).unwrap();
        translate_group(&mut doc, &[2, 0, 1], "context-test", |lines| async move {
            assert_eq!(lines, ["[1] If you want to go.", "[2] No!", "[3] Wait!"]);
            Ok(vec!["[1] Gitmek istiyorsan.".into(), "[2] Hayır!".into(), "[3] Bekle!".into()])
        }).await.unwrap();
        assert_eq!(doc.cues.len(), 3);
        assert_eq!((doc.cues[0].end_ms, doc.cues[1].start_ms), (2000, 2100));
        assert_eq!(doc.cues[0].text, "Gitmek");
        assert_eq!(doc.cues[1].text, "istiyorsan.");
        assert_eq!(doc.cues[2].text, "- Hayır!\n- Bekle!");
    }

    #[allow(clippy::format_collect)]
    #[tokio::test]
    async fn parallel_batches_deduplicate_and_commit_in_order_after_reverse_completion() {
        let count = BATCH_LINES * 4;
        let raw: String = (0..count * 2).map(|i| {
            let m = i / 60;
            let s = i % 60;
            format!("{}\n00:{m:02}:{s:02},000 --> 00:{m:02}:{s:02},900\nParallel {}.\n\n", i + 1, i % count)
        }).collect();
        let mut doc = SubDoc::parse_str(&raw, None).unwrap();
        let ids = (0..doc.cues.len()).collect::<Vec<_>>();
        let mut calls = 0;
        let (_tx, rx) = watch::channel(false);
        let barrier = tokio::sync::Barrier::new(4);
        translate_doc_with(&mut doc, &ids, "parallel-test", rx, |lines| {
            assert!((80..=100).contains(&lines.len()));
            calls += 1;
            let (n, gate) = (calls, &barrier);
            async move {
                tokio::time::timeout(Duration::from_secs(2), gate.wait()).await.unwrap();
                tokio::time::sleep(Duration::from_millis(4-n)).await;
                Ok(lines.into_iter().map(|s| s.replace("Parallel", "Sıra")).collect())
            }
        }).await.unwrap();
        assert_eq!(calls, 4);
        for (i, cue) in doc.cues.iter().enumerate() {
            assert_eq!(cue.text, format!("Sıra {}.", i % count));
        }
    }

    #[tokio::test]
    async fn three_ass_cues_keep_position_tags_while_sharing_a_sentence() {
        let mut raw = ASS.split("Dialogue:").next().unwrap().to_owned();
        for (i, piece) in ["If you ever want to see", "your daughter again,", "do what I say."].iter().enumerate() {
            raw.push_str(&format!("Dialogue: 0,0:00:0{i}.00,0:00:0{i}.90,Default,,0,0,0,,{{\\an8}}{piece}\n"));
        }
        let mut doc = SubDoc::parse_str(&raw, Some("ass")).unwrap();
        translate_group(&mut doc, &[0, 1, 2], "three-ass", |lines| async move {
            assert_eq!(lines, ["[1] If you ever want to see your daughter again, do what I say."]);
            Ok(vec!["[1] Kızını tekrar görmek istiyorsan dediğimi yap.".into()])
        }).await.unwrap();
        assert_eq!(doc.render().matches("{\\an8}").count(), 3);
        assert_eq!(doc.cues.iter().map(|c| c.text.as_str()).collect::<Vec<_>>().join(" "),
            "Kızını tekrar görmek istiyorsan dediğimi yap.");
    }

    #[tokio::test]
    async fn four_fragments_keep_intervals_and_stop_at_a_new_speaker_or_pause() {
        let mut doc = SubDoc::parse_str(concat!(
            "1\n00:00:01,000 --> 00:00:02,000\nIf you ever\n\n",
            "2\n00:00:02,100 --> 00:00:03,000\nWant to see\n\n",
            "3\n00:00:03,100 --> 00:00:04,000\nyour daughter\n\n",
            "4\n00:00:04,100 --> 00:00:05,000\nagain,\n\n",
            "5\n00:00:05,100 --> 00:00:06,000\nPlease\n\n",
            "6\n00:00:06,100 --> 00:00:07,000\n- Stop\n\n",
            "7\n00:00:07,100 --> 00:00:08,000\nWait\n\n",
            "8\n00:00:10,100 --> 00:00:11,000\nhere.\n"
        ), None).unwrap();
        let times = |d: &SubDoc| d.cues.iter().map(|c| (c.start_ms, c.end_ms)).collect::<Vec<_>>();
        let before = times(&doc);
        translate_group(&mut doc, &(0..8).collect::<Vec<_>>(), "four-test", |lines| async move {
            assert_eq!(lines, ["[1] If you ever Want to see your daughter again,", "[2] Please",
                "[3] Stop", "[4] Wait", "[5] here."]);
            Ok(vec!["[1] Kızını bir daha görmek istiyorsan,".into(), "[2] Lütfen".into(),
                "[3] Dur".into(), "[4] Bekle".into(), "[5] burada.".into()])
        }).await.unwrap();
        assert_eq!(times(&doc), before);
        assert_eq!(doc.cues[5].text, "- Dur");
        assert_eq!(doc.cues[..4].iter().map(|c| c.text.as_str()).collect::<Vec<_>>().join(" "),
            "Kızını bir daha görmek istiyorsan,");
    }

    #[test]
    fn persisted_phrases_are_content_and_language_scoped() {
        let dir = std::env::temp_dir().join(format!("ts-mt3-{}-{}", std::process::id(), unix_now()));
        let path = phrase_path(&dir, "en", "Wait.");
        write_phrase(&path, "Bekle.");
        assert_eq!(read_phrase(&path).as_deref(), Some("Bekle."));
        assert!(read_phrase(&phrase_path(&dir, "de", "Wait.")).is_none());
        assert!(read_phrase(&phrase_path(&dir, "en", "Stay.")).is_none());
        std::fs::write(&path, "<b>bad</b>").unwrap();
        assert!(read_phrase(&path).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn batches_are_bounded() {
        let long = "x".repeat(2000);
        let t: Vec<(usize, &str)> = vec![(0, &long), (1, &long), (2, "a")];
        assert_eq!(plan_batches(&t), vec![vec![0], vec![1, 2]]);
        let many: Vec<(usize, &str)> = (0..=BATCH_LINES * 2).map(|i| (i, "a")).collect();
        assert_eq!(plan_batches(&many).len(), 3);
        let escaped = "ü\"\\".repeat(500);
        assert_eq!(1 + line_bytes(&escaped), serde_json::to_vec(&[&escaped]).unwrap().len());
        assert_eq!(plan_batches(&[(0, &escaped), (1, &escaped)]).len(), 2);
    }

    /// 45 cues of three lines each (SRT and ASS): 135 phrases in one group.
    fn many_lines(tag: &str, ass: bool) -> SubDoc {
        use std::fmt::Write as _;
        let mut out = if ass { ASS.split("Dialogue:").next().unwrap().to_owned() } else { String::new() };
        for i in 0..45 {
            let (m, s) = (i / 60, i % 60);
            let _ = if ass {
                writeln!(out, "Dialogue: 0,0:{m:02}:{s:02}.00,0:{m:02}:{s:02}.90,Default,,0,0,0,,{{\\an8}}{tag} one {i}\\N{{\\i1}}{tag} two {i}{{\\i0}}\\N{tag} three {i}")
            } else {
                write!(out, "{}\n00:{m:02}:{s:02},000 --> 00:{m:02}:{s:02},900\n{tag} one {i}\n<i>{tag} two {i}</i>\n{tag} three {i}\n\n", i + 1)
            };
        }
        SubDoc::parse_str(&out, Some(if ass { "ass" } else { "srt" })).unwrap()
    }

    #[tokio::test]
    async fn cues_of_many_lines_are_sent_in_bounded_parts() {
        for (tag, ass) in [("Srtword", false), ("Assword", true)] {
            let mut doc = many_lines(tag, ass);
            let ids: Vec<usize> = (0..45).collect();
            let mut sent = Vec::new();
            translate_group(&mut doc, &ids, "many-test", |lines| {
                sent.push(lines.len());
                assert!(lines.iter().map(String::len).sum::<usize>() <= BATCH_BYTES);
                std::future::ready(Ok(lines.iter().map(|l| l.replace(tag, "Çeviri")).collect()))
            })
            .await
            .unwrap();
            assert!(sent.iter().all(|n| *n <= BATCH_LINES), "{sent:?}");
            assert_eq!(sent.iter().sum::<usize>(), 135);
            let out = doc.render();
            assert!(!out.contains(tag), "{out}");
            assert!(out.contains("Çeviri one 0") && out.contains("Çeviri three 44"), "{out}");
            assert_eq!(out.contains("{\\i1}Çeviri two 44{\\i0}"), ass);
        }
    }

    #[tokio::test]
    async fn a_refused_size_is_sent_in_halves_and_a_broken_line_changes_nothing() {
        let mut doc = many_lines("Halfword", false);
        let ids: Vec<usize> = (0..45).collect();
        let mut sent = Vec::new();
        translate_group(&mut doc, &ids, "half-test", |lines| {
            sent.push(lines.len());
            std::future::ready(if lines.len() > 12 { Err("HTTP 413".to_owned()) } else { Ok(lines.iter().map(|l| l.replace("Halfword", "Yarım")).collect()) })
        })
        .await
        .unwrap();
        assert_eq!(sent.iter().filter(|n| **n <= 12).sum::<usize>(), 135, "{sent:?}");
        assert!(!doc.render().contains("Halfword"));

        // Another failure is not a matter of size: asked once, nothing written.
        let mut doc = many_lines("Offword", false);
        let (before, mut asked) = (doc.render(), 0);
        let r = translate_group(&mut doc, &ids, "off-test", |_| { asked += 1; std::future::ready(Err("HTTP 503".to_owned())) }).await;
        assert_eq!((r, asked), (Err("HTTP 503".to_owned()), 1));
        assert_eq!(doc.render(), before);
    }

    #[tokio::test]
    async fn a_refused_size_does_not_rest_the_service() {
        let two = ["a".to_owned(), "b".to_owned()];
        let (r, trip) = translate_with_fallback(&two, false, || async { Err("HTTP 413".into()) }, || async { panic!("not Google's turn") }).await;
        assert_eq!((r, trip), (Err("HTTP 413".to_owned()), None));
        let (r, trip) = translate_with_fallback(&two[..1], false, || async { Err("HTTP 400".into()) }, || async { Ok(vec!["a".into()]) }).await;
        assert_eq!((r, trip), (Ok(vec!["a".to_owned()]), Some(30)));
    }

    #[test]
    fn edge_failures_open_the_circuit() {
        assert_eq!(edge_trip_secs("HTTP 403"), 900);
        assert_eq!(edge_trip_secs("HTTP 429"), 120);
        assert_eq!(edge_trip_secs("edge parse: x"), 30);
    }

    #[test]
    fn jwt_exp_is_parsed_from_base64url_payload() {
        // payload: {"exp":1893456000} -> eyJleHAiOjE4OTM0NTYwMDB9
        let fake_jwt = "eyJhbGciOiJIUzI1NiJ9.eyJleHAiOjE4OTM0NTYwMDB9.sig";
        assert_eq!(jwt_exp(fake_jwt), Some(1_893_456_000));
        assert_eq!(jwt_exp("not-a-jwt"), None);
    }

    #[test]
    fn flexible_prefix_parsing_and_partial_recovery() {
        assert_eq!(parse_numbered_prefix("[1] Merhaba"), Some((1, "Merhaba")));
        assert_eq!(parse_numbered_prefix("(2) Dünya"), Some((2, "Dünya")));
        assert_eq!(parse_numbered_prefix("3. Selam"), Some((3, "Selam")));
        assert_eq!(parse_numbered_prefix("4) Hoşça kal"), Some((4, "Hoşça kal")));
        assert_eq!(parse_numbered_prefix("1.5 saat"), None);
        assert_eq!(parse_numbered_prefix("Merhaba"), None);

        // Mixed formats + 1:1 unprefixed fallback when count matches
        let mixed = vec![
            "[1] Bir".to_string(),
            "(2) İki".to_string(),
            "3. Üç".to_string(),
            "Dört".to_string(),
        ];
        assert_eq!(
            resolve_translated_lines(&mixed, 4),
            vec![
                Some("Bir".into()),
                Some("İki".into()),
                Some("Üç".into()),
                Some("Dört".into()),
            ]
        );

        // Missing line: keeps valid line, leaves missing slot as None (original kept in translate_group)
        let missing = vec!["1) Yalnız ilk".to_string()];
        assert_eq!(
            resolve_translated_lines(&missing, 2),
            vec![Some("Yalnız ilk".into()), None]
        );

        // Single broken line inside translate_group does not discard the whole group
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let mut doc = SubDoc::parse_str(
            "1\n00:00:01,000 --> 00:00:02,000\nAlpha line.\nBeta line\n",
            None,
        )
        .unwrap();
        rt.block_on(translate_group(&mut doc, &[0], "flex-test", |_| async {
            Ok(vec!["(1) Alfa satır".to_string(), "2. <b>bozuk</b>".to_string()])
        }))
        .unwrap();
        let rendered = doc.render();
        assert!(rendered.contains("Alfa satır"), "{rendered}");
        assert!(rendered.contains("Beta line"), "broken line must keep original: {rendered}");
    }

    #[test]
    fn edge_to_google_fallback_without_network() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let lines = vec!["Hello".to_string(), "World".to_string()];

        // 1. Edge succeeds -> Google is never called
        let (res, trip) = rt.block_on(translate_with_fallback(
            &lines,
            false,
            || async { Ok(vec!["Merhaba".into(), "Dünya".into()]) },
            || async { panic!("google must not be called when edge succeeds") },
        ));
        assert_eq!(res.unwrap(), vec!["Merhaba", "Dünya"]);
        assert_eq!(trip, None);

        // 2. Edge fails with 401 -> falls back to Google and trips circuit for 900s
        let (res, trip) = rt.block_on(translate_with_fallback(
            &lines,
            false,
            || async { Err("HTTP 401".into()) },
            || async { Ok(vec!["Merhaba".into(), "Dünya".into()]) },
        ));
        assert_eq!(res.unwrap(), vec!["Merhaba", "Dünya"]);
        assert_eq!(trip, Some(900));

        // 3. Edge cooling down -> skips Edge, calls Google directly
        let (res, trip) = rt.block_on(translate_with_fallback(
            &lines,
            true,
            || async { panic!("edge must be skipped during cooldown") },
            || async { Ok(vec!["Merhaba".into(), "Dünya".into()]) },
        ));
        assert_eq!(res.unwrap(), vec!["Merhaba", "Dünya"]);
        assert_eq!(trip, None);

        // 4. Both fail -> returns Google error + Edge trip duration
        let (res, trip) = rt.block_on(translate_with_fallback(
            &lines,
            false,
            || async { Err("HTTP 429".into()) },
            || async { Err("google rate-limited".into()) },
        ));
        assert!(res.is_err());
        assert_eq!(trip, Some(120));
    }

    #[test]
    #[ignore = "live network test: Edge auth+translate and Google fallback"]
    fn live_edge_auth_and_google_fallback_hello_world() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let input = vec!["Hello world".to_string()];

        let edge_res = rt
            .block_on(translate_batch_edge(&input, "tr", "en"))
            .expect("Edge translate (Bearer when auth issues one) must succeed");
        assert_eq!(edge_res.len(), 1);
        let edge_tr = edge_res[0].to_lowercase();
        assert!(
            edge_tr.contains("merhaba") || edge_tr.contains("dünya") || edge_tr.contains("selam"),
            "unexpected Edge TR output: {edge_res:?}"
        );

        let budget = AtomicU64::new(4);
        let google_res = rt
            .block_on(translate_batch_google(&input, "tr", "en", &budget))
            .expect("Google fallback must succeed");
        assert_eq!(google_res.len(), 1);
        let google_tr = google_res[0].to_lowercase();
        assert!(
            google_tr.contains("merhaba")
                || google_tr.contains("dünya")
                || google_tr.contains("selam"),
            "unexpected Google TR output: {google_res:?}"
        );
    }
}
