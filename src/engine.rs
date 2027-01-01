//! Bridge to the SkyStream `.cs3` engine (JVM, stdio JSON-lines RPC).
//!
//! The JVM is started lazily on the first call, always through `ac-launch`
//! (AppContainer sandbox), and shut down after `IDLE` without calls. If the
//! sandbox cannot start the engine is NOT started: there is no unrestricted
//! fallback. The only degradation `ac-launch` reports is a missing mitigation
//! policy; it is recorded in `Engine::degraded` and logged.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{broadcast, oneshot, Mutex, Notify, Semaphore};

const IDLE_CATALOG: Duration = Duration::from_secs(120);
/// Shorter idle shutdown while video playback is active (Deep Sleep): frees
/// ~120+ MB JVM RAM once initial link resolution / Fusion / preload finish.
const IDLE_PLAYING: Duration = Duration::from_secs(90);
const CALL_TIMEOUT: Duration = Duration::from_secs(60);
/// A `loadPlugin` without an answer by then is taken as hung (StreamPlay stalled
/// ~127 s and then took the JVM down). The JVM is killed: a timeout alone leaves
/// the stuck load running, holding memory and the other plugins' calls.
pub const LOAD_TIMEOUT: Duration = Duration::from_secs(45);
/// The same for a plugin whose providers are not known yet: its first load
/// also converts the file, next to other conversions after an import.
pub const COLD_LOAD_TIMEOUT: Duration = Duration::from_secs(90);
/// Matches the engine's Dex2Jar `converting = Semaphore(2)`.
const LOAD_PERMITS: usize = 2;
/// Disjoint RPC id base for engine-side `webReply` declines (never collides with `next_id`).
const WEB_REPLY_ID_BASE: u64 = 1 << 62;
/// Id of every `kasCancel`; nobody waits for its answer.
const CANCEL_ID: u64 = WEB_REPLY_ID_BASE - 1;
/// Error prefix for every call ended by the engine process going away.
const DEAD: &str = "motor kapandı";
/// Any stdout line longer than this is dropped (its tail is skipped unread):
/// one runaway line must not grow the app's memory without bound.
const MAX_LINE: usize = 32 << 20;
/// A UI event (an extension's screen) larger than this, deeper than
/// `MAX_UI_DEPTH` or with more than `MAX_UI_NODES` values is refused: the app
/// gets an `uiRejected` event for its session instead of the tree.
const MAX_UI_EVENT: usize = 512 << 10;
const MAX_UI_DEPTH: usize = 48;
const MAX_UI_NODES: usize = 20_000;

/// Told of each link (`false`) or subtitle (`true`) of a running `loadLinks`
/// as the plugin finds it, ahead of the final answer that holds them all.
/// Called on the stdout reader: it must only store and wake.
pub type LinkSink = Arc<dyn Fn(bool, Value) + Send + Sync>;

struct Waiter {
    answer: oneshot::Sender<Result<Value, String>>,
    links: Option<LinkSink>,
}

type Pending = Arc<StdMutex<HashMap<u64, Waiter>>>;
/// Calls the engine can stop (`kasCancel`, compat agent `LinkStream`): long
/// provider work nobody may be waiting for any more.
const CANCELLABLE: [&str; 4] = ["loadLinks", "search", "load", "mainPage"];
/// Open UI sessions per engine process (`conn id → session ids`), kept from the
/// event stream itself so a screen shown before its RPC answer is counted too.
type Sessions = Arc<StdMutex<HashMap<u64, HashSet<i64>>>>;

/// A line from the engine without `id`: something it tells the app unasked
/// (`ui`, `uiClosed`, `restartRequested`…). `conn` is the engine process it
/// came from; session ids are only unique within one.
#[derive(Clone, Debug)]
pub struct EngineEvent {
    pub conn: u64,
    pub kind: String,
    pub session: Option<i64>,
    pub plugin: Option<String>,
    pub body: Value,
}

/// An RPC waiting for its answer. Dropping it (answer, timeout, write error,
/// caller gone) removes the pending entry and ends the in-flight count; one
/// given up on is stopped in the engine too (`cancel`).
struct Ticket {
    id: u64,
    pending: Pending,
    inflight: Arc<AtomicUsize>,
    cancel: Option<Arc<Mutex<Option<ChildStdin>>>>,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let waiting = self.pending.lock().unwrap().remove(&self.id).is_some();
        self.inflight.fetch_sub(1, Ordering::SeqCst);
        let Some(stdin) = self.cancel.take().filter(|_| waiting) else { return };
        let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
        let line = format!("{}\n", json!({ "id": CANCEL_ID, "method": "kasCancel", "params": { "tag": self.id } }));
        rt.spawn(async move {
            let _ = write_line(&stdin, line.as_bytes()).await;
        });
    }
}

type Answer = oneshot::Receiver<Result<Value, String>>;

struct Conn {
    /// Distinguishes engine processes, so a late answer is never stored in, and
    /// a kill never hits, a newer one.
    id: u64,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    child: Child,
    pending: Pending,
    alive: Arc<AtomicBool>,
    /// Plugin path → the engine's `loadPlugin` answer (its providers, version…).
    loaded: HashMap<PathBuf, Value>,
    /// Plugins whose `prefill` this process already has.
    prefilled: HashSet<PathBuf>,
}

pub struct Engine {
    data_dir: PathBuf,
    plugins_dir: PathBuf,
    conn: Mutex<Option<Conn>>,
    next_id: AtomicU64,
    epoch: Instant,
    last_used_ms: AtomicU64,
    conn_ids: AtomicU64,
    /// Plugins whose load hung the engine, with the file's mtime then: not loaded
    /// again this session unless the file changes (update).
    hung: StdMutex<HashMap<PathBuf, Option<SystemTime>>>,
    /// First loads (`plugin_info_cold`) in progress. While there are any, every
    /// load gets the longer limit: one waiting behind a conversion must not end it.
    cold: AtomicUsize,
    /// `ac-launch` started the child without the process-mitigation policy.
    pub degraded: Arc<AtomicBool>,
    events: broadcast::Sender<EngineEvent>,
    /// RPCs sent and not yet answered (or given up on).
    inflight: Arc<AtomicUsize>,
    /// Explicit activity leases (Fusion discovery, preload, health scan) that
    /// keep Deep Sleep from stopping the JVM between sequential RPCs.
    holds: Arc<AtomicUsize>,
    /// True while video playback is running: enables shorter `IDLE_PLAYING` Deep Sleep.
    playing: AtomicBool,
    idle_wake: Arc<Notify>,
    idle_running: Arc<AtomicBool>,
    sessions: Sessions,
    /// One load at a time per plugin: concurrent callers wait for the first.
    loading: StdMutex<HashMap<PathBuf, Arc<Mutex<()>>>>,
    /// Caps concurrent `loadPlugin` RPCs to match Dex2Jar's conversion semaphore.
    load_sem: Arc<Semaphore>,
    /// Per plugin: `kasPrefsPut` params given to each engine process before
    /// the plugin loads there (its secrets, which never reach the prefs file).
    prefill: StdMutex<HashMap<PathBuf, Value>>,
    /// Per plugin: plugins loaded before it (an aggregator's chosen sources).
    deps: StdMutex<HashMap<PathBuf, Vec<PathBuf>>>,
    /// `loadPlugin` RPCs sent and not yet settled: engine id and send time.
    sent_loads: StdMutex<HashMap<PathBuf, (u64, Instant)>>,
}

/// The load most likely holding the engine's load lock in engine `cid`: the
/// earliest one sent there that has not settled.
fn stuck_load(sent: &HashMap<PathBuf, (u64, Instant)>, cid: u64) -> Option<PathBuf> {
    sent.iter().filter(|(_, (c, _))| *c == cid).min_by_key(|(_, (_, t))| *t).map(|(p, _)| p.clone())
}

/// RAII lease preventing Deep Sleep while a multi-step engine workflow
/// (Fusion discovery, episode preload, health scan) is active.
pub struct EngineHold {
    holds: Arc<AtomicUsize>,
    wake: Arc<Notify>,
}

impl Drop for EngineHold {
    fn drop(&mut self) {
        if self.holds.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.wake.notify_one();
        }
    }
}

/// Where the engine files live; resolved once per session (outside tests).
#[derive(Clone)]
struct Paths {
    launcher: PathBuf,
    java: PathBuf,
    bundled_jre: Option<PathBuf>,
    engine_dir: PathBuf,
}

fn exe_dir() -> PathBuf {
    // Live tests run from target/*/deps: they point at a built profile folder.
    #[cfg(test)]
    if let Some(d) = std::env::var_os("TURKOSTREAM_TEST_EXE_DIR") {
        return PathBuf::from(d);
    }
    std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)).unwrap_or_default()
}

fn find_java(ed: &Path) -> Option<(PathBuf, Option<PathBuf>)> {
    if let Some(p) = crate::brand::env("TURKOSTREAM_JAVA", &["KASMAYANSTREAM_JAVA"]) {
        return Some((PathBuf::from(p), None));
    }
    // Prefer a bundled jlink JRE next to the executable when present (zero PATH scan).
    let jre = ed.join("jre");
    let bundled = jre.join("bin").join("java.exe");
    if bundled.is_file() {
        return Some((bundled, Some(jre)));
    }
    if let Some(h) = std::env::var_os("JAVA_HOME") {
        let p = PathBuf::from(h).join("bin").join("java.exe");
        if p.is_file() {
            return Some((p, None));
        }
    }
    std::env::var_os("PATH")?
        .to_string_lossy()
        .split(';')
        .map(|d| PathBuf::from(d).join("java.exe"))
        .find(|p| p.is_file())
        .map(|p| (p, None))
}

fn resolve_uncached() -> Result<Paths, String> {
    let ed = exe_dir();
    let launcher = ed.join("ac-launch.exe");
    if !launcher.is_file() {
        return Err(format!("ac-launch.exe bulunamadı ({}): eklenti motoru sandbox olmadan başlatılmaz", launcher.display()));
    }
    let (java, bundled_jre) = find_java(&ed).ok_or("JDK 17+ bulunamadı (JAVA_HOME veya PATH)")?;
    let engine_dir = [ed.join("engine"), ed.join("..").join("..").join("engine")]
        .into_iter()
        .find(|p| p.join("engine-jvm.jar").is_file())
        .ok_or("engine/ dizini bulunamadı (tools/prepare.ps1 çalıştırın)")?;
    if !engine_dir.join("kasmayanstream-compat.jar").is_file() {
        return Err("engine/kasmayanstream-compat.jar yok (tools/build-compat-agent.ps1 çalıştırın)".into());
    }
    let canon = |p: PathBuf| p.canonicalize().map(|c| PathBuf::from(c.to_string_lossy().trim_start_matches(r"\\?\"))).unwrap_or(p);
    Ok(Paths { launcher: canon(launcher), java: canon(java), bundled_jre: bundled_jre.map(canon), engine_dir: canon(engine_dir) })
}

fn resolve() -> Result<Paths, String> {
    #[cfg(not(test))]
    {
        static CACHED: std::sync::OnceLock<Paths> = std::sync::OnceLock::new();
        if let Some(p) = CACHED.get() {
            return Ok(p.clone());
        }
        let p = resolve_uncached()?;
        let _ = CACHED.set(p.clone());
        Ok(p)
    }
    #[cfg(test)]
    {
        resolve_uncached()
    }
}

/// Reads one line, replacing invalid UTF-8. `lines()` would error on a stray
/// non-UTF-8 byte and stop draining, which blocks the child on a full pipe.
/// A line over `MAX_LINE` comes back empty (its bytes are read and dropped).
async fn read_line_lossy<R: tokio::io::AsyncBufRead + Unpin>(rd: &mut R) -> Option<String> {
    let mut buf = Vec::new();
    let mut over = false;
    loop {
        let chunk = match rd.fill_buf().await {
            Ok(c) if c.is_empty() => return (!buf.is_empty() || over).then(|| line_of(&buf, over)),
            Ok(c) => c,
            Err(_) => return None,
        };
        let (take, end) = match chunk.iter().position(|&b| b == b'\n') {
            Some(i) => (i + 1, true),
            None => (chunk.len(), false),
        };
        if !over && buf.len() + take <= MAX_LINE {
            buf.extend_from_slice(&chunk[..take]);
        } else if !over {
            over = true;
            buf = Vec::new();
            tracing::warn!("engine: line over {} MB dropped", MAX_LINE >> 20);
        }
        rd.consume(take);
        if end {
            return Some(line_of(&buf, over));
        }
    }
}

fn line_of(buf: &[u8], over: bool) -> String {
    if over { String::new() } else { String::from_utf8_lossy(buf).trim_end_matches(['\r', '\n']).to_string() }
}

impl Engine {
    pub fn new(app_data: &Path) -> Arc<Self> {
        let data_dir = app_data.join("engine");
        let _ = std::fs::create_dir_all(data_dir.join("tmp"));
        let plugins_dir = app_data.join("plugins");
        let _ = std::fs::create_dir_all(&plugins_dir);
        Arc::new(Self {
            data_dir,
            plugins_dir,
            conn: Mutex::new(None),
            next_id: AtomicU64::new(1),
            epoch: Instant::now(),
            last_used_ms: AtomicU64::new(0),
            conn_ids: AtomicU64::new(0),
            hung: StdMutex::default(),
            cold: AtomicUsize::new(0),
            degraded: Arc::new(AtomicBool::new(false)),
            events: broadcast::channel(256).0,
            inflight: Arc::default(),
            holds: Arc::default(),
            playing: AtomicBool::new(false),
            idle_wake: Arc::new(Notify::new()),
            idle_running: Arc::new(AtomicBool::new(false)),
            sessions: Arc::default(),
            loading: StdMutex::default(),
            load_sem: Arc::new(Semaphore::new(LOAD_PERMITS)),
            prefill: StdMutex::default(),
            deps: StdMutex::default(),
            sent_loads: StdMutex::default(),
        })
    }

    fn spawn(&self) -> Result<Conn, String> {
        let p = resolve()?;
        let data = self.data_dir.to_string_lossy().replace('\\', "/");
        let tmp = format!("{data}/tmp");
        let plugins = self.plugins_dir.to_string_lossy().replace('\\', "/");
        let eng = p.engine_dir.to_string_lossy().replace('\\', "/");
        // Only the three granted paths and TEMP/TMP reach the child; ac-launch
        // builds a minimal environment itself (no personal variables).
        let mut cmd = Command::new(&p.launcher);
        // Test-only: run a single-file Java stub that speaks the engine protocol
        // instead of the real engine (still inside the sandbox).
        let test_engine = crate::brand::env("TURKOSTREAM_TEST_ENGINE", &["KASMAYANSTREAM_TEST_ENGINE"]).map(PathBuf::from);
        cmd.args(["--ro", &eng, "--ro", &plugins, "--rw", &data, "--env", &format!("TEMP={tmp}"), "--env", &format!("TMP={tmp}")]);
        // The javaagent is granted on its own as well: a jar with a protected
        // DACL (no inheritance) does not get the grant set on `engine/`, and the
        // JVM then dies before the protocol starts (empty catalog, 1041a37).
        let agent = format!("{eng}/kasmayanstream-compat.jar");
        cmd.args(["--ro", &agent]);
        if let Some(jre) = &p.bundled_jre {
            cmd.args(["--ro", &jre.to_string_lossy().replace('\\', "/")]);
        }
        if let Some(t) = &test_engine {
            cmd.args(["--ro", &t.parent().unwrap_or(Path::new(".")).to_string_lossy().replace('\\', "/")]);
        }
        // Test-only: trust a test CA (PKCS12, password `changeit`) so a local
        // HTTPS mock can stand in for a server. Verification stays on: the
        // store replaces which roots are trusted, not whether they are checked.
        // Compiled into test builds only: a release build always uses the JDK's roots.
        #[cfg(not(test))]
        let trust: Option<String> = None;
        #[cfg(test)]
        let trust = crate::brand::env("TURKOSTREAM_TEST_TRUSTSTORE", &["KASMAYANSTREAM_TEST_TRUSTSTORE"]).map(|t| t.to_string_lossy().replace('\\', "/"));
        if let Some(t) = &trust {
            cmd.args(["--ro", t.rsplit_once('/').map_or(".", |(d, _)| d)]);
        }
        cmd.arg("--").arg(&p.java);
        if let Some(t) = &trust {
            cmd.args([format!("-Djavax.net.ssl.trustStore={t}"), "-Djavax.net.ssl.trustStoreType=PKCS12".into(), "-Djavax.net.ssl.trustStorePassword=changeit".into()]);
        }
        if let Some(t) = &test_engine {
            cmd.args(["-XX:-UsePerfData", &format!("-Djava.io.tmpdir={tmp}")]).arg(t);
        } else {
            // The agent gives plugin regexes Android-like (non-recursive) behaviour; see
            // tools/compat-agent. Without it Android-valid patterns overflow the JVM stack.
            // Heap cap + SerialGC: the default G1 sizing (1/4 of RAM) failed to commit
            // memory under low commit headroom (Windows error 1455) during cold plugin
            // conversion; measured cold load of 4 plugins 3.4 s with these flags.
            // C1 only: plugin calls are short I/O-bound bursts and the engine idles
            // out after two minutes, so C2 compiled code rarely paid back its compile
            // time. Measured (7 plugins, search+detail+loadLinks): JVM CPU 4.6-4.9 s
            // -> 2.3-2.5 s, JVM RAM -5 %, plugin load 1.23 -> 1.05 s. Bytecode
            // verification is untouched. (AppCDS was tried and dropped: dumping
            // with the compat agent needs diagnostic-only VM flags.)
            // A/B measured (JDK 21, 4 real plugins, warm/cold):
            // `-Xms32m -Xmx1024m -XX:+UseSerialGC -XX:MinHeapFreeRatio=20 -XX:MaxHeapFreeRatio=40 -XX:MaxMetaspaceSize=192m`
            // vs baseline `-Xmx1536m -XX:+UseSerialGC`: warm RSS 220 -> 118 MB (-46%),
            // warm private commit 591 -> 114 MB (-81%), warm load 1397 -> 1179 ms (-16%).
            // Bytecode verification and AppContainer isolation remain untouched.
            cmd.args([
                // G1/C2 dropped back to the measured SerialGC + C1 profile (multi-plugin load bursts crashed under the job memory cap).
                "-Xms64m",
                // 768m starved cold .cs3 conversion: after a repo update re-converts
                // many plugins, the heap hit OutOfMemoryError, loads stalled past
                // LOAD_TIMEOUT (plugins flagged hung/"Bozuk") and classes failed with
                // NoClassDefFoundError. Measured, 32 real plugins, cold cache:
                // serial at 768m peak WS 902 MB (at the cap); all at once at 768m OOM,
                // at 1536m 32/32 in 70 s, peak WS 1666 MB (< 2560 MB job cap).
                // Warm load of the same 32: peak WS ~150 MB at 768m/1024m/1536m, so
                // the higher cap costs nothing at idle (heap shrinks via the ratios).
                "-Xmx1536m",
                "-XX:+UseSerialGC",
                "-XX:TieredStopAtLevel=1",
                "-XX:MaxMetaspaceSize=320m",
                "-XX:MinHeapFreeRatio=10",
                "-XX:MaxHeapFreeRatio=30",
                "-Xss2m",
                "-XX:-UsePerfData",
                &format!("-Djava.io.tmpdir={tmp}"),
                &format!("-javaagent:{agent}"),
                "-cp",
                &format!("{eng}/*"),
                "dev.akash.cs3engine.jvm.MainKt",
                "--stdio",
                &data,
            ]);
        }
        cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let mut child = cmd.spawn().map_err(|e| format!("ac-launch başlatılamadı: {e}"))?;
        let stdin = Arc::new(Mutex::new(Some(child.stdin.take().ok_or("stdin")?)));
        let stdout = child.stdout.take().ok_or("stdout")?;
        let stderr = child.stderr.take().ok_or("stderr")?;

        let pending: Pending = Arc::default();
        let errbuf: Arc<StdMutex<String>> = Arc::default();
        let alive = Arc::new(AtomicBool::new(true));

        let cid = self.conn_ids.fetch_add(1, Ordering::SeqCst);
        let (pd, al, eb) = (pending.clone(), alive.clone(), errbuf.clone());
        let (events, sessions, stdin_wr) = (self.events.clone(), self.sessions.clone(), stdin.clone());
        tokio::spawn(async move {
            let mut rd = BufReader::new(stdout);
            let mut reply_id = WEB_REPLY_ID_BASE;
            while let Some(line) = read_line_lossy(&mut rd).await {
                let Ok(mut v) = serde_json::from_str::<Value>(&line) else { continue };
                let Some(id) = v.get("id").and_then(Value::as_u64) else {
                    if let Some((tag, sub, item)) = found_link(&mut v) {
                        let sink = pd.lock().unwrap().get(&tag).and_then(|w| w.links.clone());
                        if let Some(sink) = sink { sink(sub, item); }
                        continue;
                    }
                    if let Some(params) = web_decline(&v) {
                        let op = v.get("op").and_then(Value::as_str).unwrap_or("");
                        let host = v.get("url").and_then(Value::as_str).and_then(url_host);
                        tracing::info!(op, host, "webRequest declined: no embedded browser");
                        let rid = reply_id;
                        reply_id += 1;
                        let reply = format!("{}\n", json!({ "id": rid, "method": "webReply", "params": params }));
                        // Written aside: a full stdin pipe must not stall this stdout reader.
                        let w = stdin_wr.clone();
                        tokio::spawn(async move {
                            let _ = write_line(&w, reply.as_bytes()).await;
                        });
                    }
                    if let Some(ev) = event(cid, v, line.len()) {
                        track(&sessions, &ev);
                        let _ = events.send(ev);
                    }
                    continue;
                };
                let res = match v.get("error") {
                    Some(e) if !e.is_null() => Err(e.get("message").and_then(Value::as_str).map_or_else(|| e.to_string(), str::to_string)),
                    _ => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
                };
                if let Some(w) = pd.lock().unwrap().remove(&id) {
                    let _ = w.answer.send(res);
                }
            }
            al.store(false, Ordering::SeqCst);
            // Its screens went with it.
            if let Some(open) = sessions.lock().unwrap().remove(&cid) {
                for s in open {
                    let _ = events.send(EngineEvent { conn: cid, kind: "uiClosed".into(), session: Some(s), plugin: None, body: json!({ "event": "uiClosed", "session": s, "reason": "engine" }) });
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await; // let stderr drain
            let why = eb.lock().unwrap().clone();
            for (_, w) in pd.lock().unwrap().drain() {
                let _ = w.answer.send(Err(format!("{DEAD}: {}", why.trim())));
            }
        });

        let (degraded, eb) = (self.degraded.clone(), errbuf);
        tokio::spawn(async move {
            let mut rd = BufReader::new(stderr);
            while let Some(line) = read_line_lossy(&mut rd).await {
                {
                    let mut b = eb.lock().unwrap();
                    if b.len() < 1500 {
                        b.push_str(&line);
                        b.push('\n');
                    }
                }
                if line.contains("mitigation policy olmadan") {
                    degraded.store(true, Ordering::SeqCst);
                    tracing::warn!("sandbox: process-mitigation policy uygulanamadı (AppContainer aktif): {line}");
                } else if line.starts_with("[ac-launch]") {
                    tracing::warn!("{line}");
                }
            }
        });

        Ok(Conn { id: cid, stdin, child, pending, alive, loaded: HashMap::new(), prefilled: HashSet::new() })
    }

    fn touch(&self) {
        self.last_used_ms.store(self.epoch.elapsed().as_millis() as u64, Ordering::SeqCst);
    }

    /// The running engine, started if there is none.
    fn live<'a>(self: &Arc<Self>, guard: &'a mut Option<Conn>) -> Result<&'a mut Conn, String> {
        if guard.as_ref().is_none_or(|c| !c.alive.load(Ordering::SeqCst)) {
            *guard = Some(self.spawn()?);
            self.schedule_idle();
        }
        Ok(guard.as_mut().unwrap())
    }

    /// One RPC. Starts the JVM if needed; `plugin` (if any) is loaded first.
    pub async fn call(self: &Arc<Self>, plugin: Option<&Path>, method: &str, params: Value) -> Result<Value, String> {
        self.call_with(plugin, method, params, None).await
    }

    /// [`Self::call`], with `links` told of each link as it is found.
    pub async fn call_with(self: &Arc<Self>, plugin: Option<&Path>, method: &str, params: Value, links: Option<LinkSink>) -> Result<Value, String> {
        self.touch();
        let mut tries = 0;
        let (_ticket, rx) = loop {
            if let Some(pl) = plugin {
                self.ensure_loaded(pl).await?;
            }
            let mut guard = self.conn.lock().await;
            let conn = self.live(&mut guard)?;
            // The engine may have restarted since the load (another plugin hung).
            if plugin.is_none_or(|pl| conn.loaded.contains_key(pl)) {
                break self.send_with(conn, method, params, links).await?;
            }
            tries += 1;
            if tries == 2 {
                return Err(format!("{DEAD}: yeniden başlatıldı"));
            }
        };
        let out = Self::wait(rx, CALL_TIMEOUT + Duration::from_secs(30)).await;
        self.touch();
        out
    }

    async fn wait(rx: Answer, limit: Duration) -> Result<Value, String> {
        tokio::time::timeout(limit, rx)
            .await
            .map_err(|_| "motor zaman aşımı".to_string())?
            .map_err(|_| "motor yanıt vermedi".to_string())?
    }

    /// One RPC to engine process `cid` only: a UI session lives in one
    /// process, so after a restart its actions must fail, not reach another.
    pub async fn call_on(self: &Arc<Self>, cid: u64, method: &str, params: Value) -> Result<Value, String> {
        self.call_on_with(cid, method, params, None).await
    }

    pub async fn call_on_with(self: &Arc<Self>, cid: u64, method: &str, params: Value, links: Option<LinkSink>) -> Result<Value, String> {
        self.touch();
        let (_ticket, rx) = {
            let mut guard = self.conn.lock().await;
            let conn = guard.as_mut().filter(|c| c.id == cid && c.alive.load(Ordering::SeqCst)).ok_or_else(|| format!("{DEAD}: oturum kapandı"))?;
            self.send_with(conn, method, params, links).await?
        };
        let out = Self::wait(rx, CALL_TIMEOUT).await;
        self.touch();
        out
    }

    /// Engine events from now on. Subscribe before the RPC whose events you
    /// want: the engine may send them before its answer.
    pub fn subscribe(&self) -> broadcast::Receiver<EngineEvent> {
        self.events.subscribe()
    }

    /// The running engine process's id, if any.
    pub async fn current_conn(&self) -> Option<u64> {
        self.conn.lock().await.as_ref().filter(|c| c.alive.load(Ordering::SeqCst)).map(|c| c.id)
    }

    /// Opens `plugin`'s own settings screen. Returns the engine process, the
    /// session and the event stream subscribed before the request, so the
    /// first `ui` event (often ahead of the answer) is not missed.
    pub async fn open_settings(self: &Arc<Self>, plugin: &Path) -> Result<(u64, i64, broadcast::Receiver<EngineEvent>), String> {
        self.ensure_loaded(plugin).await?;
        let cid = self.current_conn().await.ok_or_else(|| format!("{DEAD}: yeniden başlatıldı"))?;
        let rx = self.subscribe();
        let r = self.call_on(cid, "openSettings", json!({ "path": plugin.to_string_lossy() })).await?;
        let session = r.get("session").and_then(Value::as_i64).ok_or("motor oturum numarası vermedi")?;
        Ok((cid, session, rx))
    }

    /// Whether `pl` is loaded in the running engine right now.
    pub async fn is_loaded(&self, pl: &Path) -> bool {
        self.conn.lock().await.as_ref().is_some_and(|c| c.alive.load(Ordering::SeqCst) && c.loaded.contains_key(pl))
    }

    /// Drops `pl` from the running engine (its providers and instances), so
    /// the next call loads it afresh: after its settings changed.
    pub async fn unload(self: &Arc<Self>, pl: &Path) -> Result<(), String> {
        self.unload_with_limit(pl, CALL_TIMEOUT).await
    }

    pub async fn unload_probe(self: &Arc<Self>, pl: &Path) -> Result<(), String> {
        self.unload_with_limit(pl, Duration::from_secs(4)).await
    }

    async fn unload_with_limit(self: &Arc<Self>, pl: &Path, limit: Duration) -> Result<(), String> {
        let Some(cid) = self.current_conn().await else { return Ok(()) };
        if !self.conn.lock().await.as_ref().is_some_and(|c| c.loaded.contains_key(pl)) {
            return Ok(());
        }
        // A late unload can still execute in the JVM. Invalidate the Rust
        // entry on timeout as well, but only on the original connection.
        let r = tokio::time::timeout(limit, self.call_on(cid, "unloadPlugin", json!({ "path": pl.to_string_lossy() })))
            .await.unwrap_or_else(|_| Err("motor zaman aşımı".to_owned()));
        if let Some(c) = self.conn.lock().await.as_mut().filter(|c| c.id == cid) {
            c.loaded.remove(pl);
        }
        r.map(|_| ())
    }

    /// Preferences `pl` is given in every engine process before it loads
    /// (`kasPrefsPut` params; `None` drops them).
    pub fn set_prefill(&self, pl: &Path, params: Option<Value>) {
        let mut m = self.prefill.lock().unwrap();
        match params {
            Some(p) => m.insert(pl.to_path_buf(), p),
            None => m.remove(pl),
        };
    }

    /// Plugins loaded before `pl` (whose providers it uses); empty drops them.
    pub fn set_deps(&self, pl: &Path, deps: Vec<PathBuf>) {
        let mut m = self.deps.lock().unwrap();
        if deps.is_empty() {
            m.remove(pl);
        } else {
            m.insert(pl.to_path_buf(), deps);
        }
    }

    /// Loads `pl`'s dependencies, then `pl`. A dependency that fails to load
    /// is logged and skipped: the plugin then works with what is there.
    async fn ensure_loaded(self: &Arc<Self>, pl: &Path) -> Result<(), String> {
        let deps = self.deps.lock().unwrap().get(pl).cloned().unwrap_or_default();
        let deps: Vec<PathBuf> = deps.into_iter().filter(|d| d.as_path() != pl).collect();
        let me = self.clone();
        for (d, r) in run_parallel(deps, move |d| {
            let me = me.clone();
            async move { me.load_one(&d).await }
        })
        .await
        {
            if let Err(e) = r {
                tracing::warn!(plugin = %pl.display(), dep = %d.display(), "dependency not loaded: {e}");
            }
        }
        self.load_one(pl).await
    }

    /// Loads `pl` into the running engine unless it is there. A load that does
    /// not answer within `load_limit` kills the engine and marks the plugin
    /// hung; a load ended by the engine dying (often another plugin's doing) is
    /// tried once more in a fresh engine.
    async fn load_one(self: &Arc<Self>, pl: &Path) -> Result<(), String> {
        // Warm requests must not queue behind unrelated cold loads. The
        // caller rechecks the connection and plugin at dispatch.
        if self.is_loaded(pl).await { return Ok(()); }
        let gate = self.loading.lock().unwrap().entry(pl.to_path_buf()).or_default().clone();
        let _one = gate.lock().await;
        let mut last = String::new();
        for _ in 0..2 {
            if self.is_hung(pl) {
                return Err("eklenti önceki yüklemede motoru kilitledi; bu oturumda devre dışı".into());
            }
            // Its preferences first, answered before the load starts (the
            // engine may run requests in parallel).
            let pre = self.prefill.lock().unwrap().get(pl).cloned();
            if let Some(p) = pre {
                let (cid, _t, rx) = {
                    let mut guard = self.conn.lock().await;
                    let conn = self.live(&mut guard)?;
                    if conn.loaded.contains_key(pl) {
                        return Ok(());
                    }
                    if conn.prefilled.contains(pl) {
                        (conn.id, None, None)
                    } else {
                        let (t, rx) = self.send(conn, "kasPrefsPut", p).await?;
                        (conn.id, Some(t), Some(rx))
                    }
                };
                if let Some(rx) = rx {
                    match Self::wait(rx, Duration::from_secs(15)).await {
                        Ok(_) => {
                            if let Some(c) = self.conn.lock().await.as_mut().filter(|c| c.id == cid) {
                                c.prefilled.insert(pl.to_path_buf());
                            }
                        }
                        Err(e) if e.starts_with(DEAD) => {
                            last = e;
                            continue;
                        }
                        Err(e) => return Err(format!("eklenti ayarları motora verilemedi: {e}")),
                    }
                }
            }
            enum LoadStep {
                AlreadyLoaded,
                Retry(String),
                Loaded(u64, Value),
                Err(String),
            }
            let mut sent_cid = None;
            let limit = self.load_limit();
            let step = gated(&self.load_sem, limit, async {
                let (cid, _ticket, rx) = {
                    let mut guard = self.conn.lock().await;
                    let conn = match self.live(&mut guard) {
                        Ok(c) => c,
                        Err(e) => return LoadStep::Err(e),
                    };
                    if conn.loaded.contains_key(pl) {
                        return LoadStep::AlreadyLoaded;
                    }
                    if self.prefill.lock().unwrap().contains_key(pl) && !conn.prefilled.contains(pl) {
                        return LoadStep::Retry(format!("{DEAD}: yeniden başlatıldı"));
                    }
                    match self.send(conn, "loadPlugin", json!({ "path": pl.to_string_lossy() })).await {
                        Ok((t, rx)) => (conn.id, t, rx),
                        Err(e) => return LoadStep::Err(e),
                    }
                };
                self.sent_loads.lock().unwrap().insert(pl.to_path_buf(), (cid, Instant::now()));
                sent_cid = Some(cid);
                match rx.await {
                    Ok(Ok(info)) => LoadStep::Loaded(cid, info),
                    Ok(Err(e)) if e.starts_with(DEAD) => LoadStep::Retry(e),
                    Ok(Err(e)) => LoadStep::Err(e),
                    Err(_) => LoadStep::Retry("motor yanıt vermedi".into()),
                }
            })
            .await;
            if step.is_ok() {
                self.sent_loads.lock().unwrap().remove(pl);
            }
            match step {
                Ok(LoadStep::AlreadyLoaded) => return Ok(()),
                Ok(LoadStep::Loaded(cid, info)) => {
                    let mut guard = self.conn.lock().await;
                    if let Some(c) = guard.as_mut().filter(|c| c.id == cid) {
                        c.loaded.insert(pl.to_path_buf(), info);
                        return Ok(());
                    }
                    last = format!("{DEAD}: yeniden başlatıldı");
                }
                Ok(LoadStep::Retry(e)) => last = e,
                Ok(LoadStep::Err(e)) => return Err(e),
                // Never sent (engine busy/locked): not this plugin's fault.
                Err(_) if sent_cid.is_none() => last = "motor yanıt vermedi".into(),
                Err(_) => {
                    // The engine registers plugins one at a time under one lock, so a
                    // load sent after a stuck one times out with it. Blame only the
                    // earliest load still waiting in this engine; the rest retry.
                    let cid = sent_cid.unwrap_or_default();
                    let culprit = {
                        let mut sent = self.sent_loads.lock().unwrap();
                        let c = stuck_load(&sent, cid).unwrap_or_else(|| pl.to_path_buf());
                        sent.remove(pl);
                        c
                    };
                    self.hung.lock().unwrap().insert(culprit.clone(), mtime(&culprit));
                    self.kill(cid).await;
                    if culprit != pl {
                        tracing::warn!(plugin = %pl.display(), stuck = %culprit.display(), "plugin load waited behind a hung load: retrying in a fresh engine");
                        last = format!("{DEAD}: başka bir eklenti motoru kilitledi");
                        continue;
                    }
                    tracing::warn!(plugin = %pl.display(), "plugin load hung ({} s): engine killed, plugin disabled for this session", limit.as_secs());
                    return Err(format!("eklenti {} sn içinde yüklenmedi; motor yeniden başlatıldı", limit.as_secs()));
                }
            }
        }
        Err(last)
    }

    fn is_hung(&self, pl: &Path) -> bool {
        self.hung.lock().unwrap().get(pl).is_some_and(|t| *t == mtime(pl))
    }

    /// Lets a plugin that once hung be loaded again: a machine busy with an
    /// import looks the same as a plugin that never answers. Callers ask for
    /// one more try, never in a loop.
    pub fn forget_hung(&self, pl: &Path) {
        self.hung.lock().unwrap().remove(pl);
    }

    fn load_limit(&self) -> Duration {
        if self.cold.load(Ordering::SeqCst) > 0 { COLD_LOAD_TIMEOUT } else { LOAD_TIMEOUT }
    }

    /// Kills engine process `cid` if it is still the current one.
    async fn kill(&self, cid: u64) {
        let mut guard = self.conn.lock().await;
        if guard.as_ref().is_some_and(|c| c.id == cid) {
            let mut c = guard.take().unwrap();
            drop(guard);
            // ac-launch's job object (KILL_ON_JOB_CLOSE) takes the JVM with it.
            let _ = c.child.kill().await;
        }
    }

    /// Loads `plugin` if needed and returns the engine's own answer for it:
    /// every provider that plugin registered, including ones another plugin
    /// shadows by name (the global `providers` list cannot show those).
    pub async fn plugin_info(self: &Arc<Self>, plugin: &Path) -> Result<Value, String> {
        self.touch();
        self.ensure_loaded(plugin).await?;
        self.touch();
        let guard = self.conn.lock().await;
        guard.as_ref().and_then(|c| c.loaded.get(plugin).cloned()).ok_or_else(|| "eklenti yüklenemedi".to_string())
    }

    /// `plugin_info` for a plugin that may never have loaded before.
    pub async fn plugin_info_cold(self: &Arc<Self>, plugin: &Path) -> Result<Value, String> {
        struct Cold<'a>(&'a AtomicUsize);
        impl Drop for Cold<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        self.cold.fetch_add(1, Ordering::SeqCst);
        let _cold = Cold(&self.cold);
        self.plugin_info(plugin).await
    }

    async fn send(&self, conn: &mut Conn, method: &str, params: Value) -> Result<(Ticket, Answer), String> {
        self.send_with(conn, method, params, None).await
    }

    async fn send_with(&self, conn: &mut Conn, method: &str, mut params: Value, links: Option<LinkSink>) -> Result<(Ticket, Answer), String> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (answer, rx) = oneshot::channel();
        let cancel = CANCELLABLE.contains(&method).then(|| conn.stdin.clone());
        if cancel.is_some() && params.is_object() { params["kasTag"] = json!(id); }
        conn.pending.lock().unwrap().insert(id, Waiter { answer, links });
        self.inflight.fetch_add(1, Ordering::SeqCst);
        // From here on the ticket's drop undoes both, also on a write error.
        let ticket = Ticket { id, pending: conn.pending.clone(), inflight: self.inflight.clone(), cancel };
        let line = format!("{}\n", json!({ "id": id, "method": method, "params": params }));
        write_line(&conn.stdin, line.as_bytes()).await?;
        Ok((ticket, rx))
    }

    /// Fusion may not expand aggregator dependencies. Pin subsequent RPCs
    /// to the JVM whose per-provider metadata passed the language gate.
    pub(crate) async fn fusion_plugin(self: &Arc<Self>, path: &Path) -> Option<(u64, Value)> {
        if self.deps.lock().ok()?.get(path).is_some_and(|deps| deps.iter().any(|d| d != path)) {
            return None;
        }
        self.touch();
        self.load_one(path).await.ok()?;
        let guard = self.conn.lock().await;
        let conn = guard.as_ref()?;
        Some((conn.id, conn.loaded.get(path)?.clone()))
    }

    /// Keep Deep Sleep from stopping the JVM while a multi-step workflow runs.
    pub fn hold(&self) -> EngineHold {
        self.holds.fetch_add(1, Ordering::SeqCst);
        self.touch();
        EngineHold { holds: self.holds.clone(), wake: self.idle_wake.clone() }
    }

    /// Notify the engine whether video playback is currently active. Active
    /// playback uses `IDLE_PLAYING` (Deep Sleep) once all RPCs/holds finish.
    pub fn set_playing(&self, playing: bool) {
        if self.playing.swap(playing, Ordering::SeqCst) != playing {
            self.idle_wake.notify_one();
        }
    }

    fn idle_limit(&self) -> Duration {
        if self.playing.load(Ordering::Relaxed) { IDLE_PLAYING } else { IDLE_CATALOG }
    }

    /// Whether the engine is doing something the app waits on: an RPC without
    /// answer, an explicit workflow lease, or an extension screen open.
    fn busy(&self) -> bool {
        self.inflight.load(Ordering::SeqCst) > 0
            || self.holds.load(Ordering::SeqCst) > 0
            || self.sessions.lock().unwrap().values().any(|s| !s.is_empty())
    }

    /// Stop the JVM once it has been idle for `idle_limit()` (at most one
    /// sleeping task while the JVM is alive; zero background tasks when asleep).
    fn schedule_idle(self: &Arc<Self>) {
        if self.idle_running.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            self.idle_wake.notify_one();
            return;
        }
        let me = self.clone();
        tokio::spawn(async move {
            loop {
                let alive = me.conn.lock().await.as_ref().is_some_and(|c| c.alive.load(Ordering::SeqCst));
                if !alive {
                    me.idle_running.store(false, Ordering::SeqCst);
                    return;
                }
                let limit = me.idle_limit();
                let last = Duration::from_millis(me.last_used_ms.load(Ordering::SeqCst));
                let idle = me.epoch.elapsed().saturating_sub(last);
                if me.busy() {
                    tokio::select! {
                        () = me.idle_wake.notified() => {}
                        () = tokio::time::sleep(limit) => {}
                    }
                    continue;
                }
                if idle >= limit {
                    tracing::info!(playing = me.playing.load(Ordering::Relaxed), idle_s = idle.as_secs(), "engine: idle shutdown (deep sleep)");
                    me.shutdown().await;
                    me.idle_running.store(false, Ordering::SeqCst);
                    return;
                }
                tokio::select! {
                    () = me.idle_wake.notified() => {}
                    () = tokio::time::sleep(limit - idle) => {}
                }
            }
        });
    }

    pub async fn shutdown(&self) {
        self.shutdown_bounded(Duration::from_secs(6)).await;
    }

    /// Cleanly closes stdin so the JVM exits on EOF; kills `ac-launch` (and its
    /// Job Object) if it does not exit within `wait`.
    pub async fn shutdown_bounded(&self, wait: Duration) {
        if let Some(mut c) = self.conn.lock().await.take() {
            c.stdin.lock().await.take(); // engine exits on stdin EOF
            if tokio::time::timeout(wait, c.child.wait()).await.is_err() {
                let _ = c.child.kill().await;
            }
        }
    }
}

/// Writes one complete JSON-RPC line atomically under the shared stdin lock.
async fn write_line(stdin: &Mutex<Option<ChildStdin>>, line: &[u8]) -> Result<(), String> {
    let mut guard = stdin.lock().await;
    let Some(w) = guard.as_mut() else {
        return Err(format!("{DEAD}: stdin kapalı"));
    };
    w.write_all(line).await.map_err(|e| format!("{DEAD}: {e}"))?;
    w.flush().await.map_err(|e| format!("{DEAD}: {e}"))
}

/// Acquires a permit from `sem`, then runs `fut` under `limit` while holding the
/// permit. The timeout clock starts only after the permit is acquired.
async fn gated<T>(
    sem: &Semaphore,
    limit: Duration,
    fut: impl std::future::Future<Output = T>,
) -> Result<T, tokio::time::error::Elapsed> {
    let _permit = sem.acquire().await.expect("load semaphore closed");
    tokio::time::timeout(limit, fut).await
}

/// A `kasLink` / `kasSub` line: the call it belongs to, whether it is a
/// subtitle, and the item as the final answer will hold it.
fn found_link(v: &mut Value) -> Option<(u64, bool, Value)> {
    let sub = match v.get("event")?.as_str()? {
        "kasLink" => false,
        "kasSub" => true,
        _ => return None,
    };
    Some((v.get("tag")?.as_u64()?, sub, v.get_mut("item")?.take()))
}

/// Returns `webReply` params to immediately decline an engine `webRequest` event
/// that expects a reply (no embedded browser in TurkoStream).
fn web_decline(v: &Value) -> Option<Value> {
    if v.get("event").and_then(Value::as_str) != Some("webRequest") {
        return None;
    }
    let op = v.get("op").and_then(Value::as_str)?;
    if !matches!(op, "solve" | "fetch" | "resolve" | "eval") {
        return None;
    }
    let rid = v.get("rid").and_then(Value::as_u64)?;
    Some(json!({ "rid": rid }))
}

/// Extracts only the host portion of a URL so logs never record paths, queries,
/// or credentials.
fn url_host(url: &str) -> Option<&str> {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let auth = rest.split(['/', '?', '#']).next()?;
    let host_port = auth.rsplit_once('@').map_or(auth, |(_, h)| h);
    let host = if host_port.starts_with('[') {
        host_port.split(']').next().map(|h| &h[1..])
    } else {
        Some(host_port.split(':').next().unwrap_or(host_port))
    }?;
    (!host.is_empty()).then_some(host)
}

/// An id-less engine line as an event; `None` if it is not one. UI trees over
/// the limits become `uiRejected` for their session (the app shows the error
/// and closes it) instead of reaching the UI.
fn event(conn: u64, v: Value, len: usize) -> Option<EngineEvent> {
    let kind = v.get("event")?.as_str()?.to_string();
    let session = v.get("session").and_then(Value::as_i64);
    let plugin = v.get("plugin").and_then(Value::as_str).map(str::to_string);
    if kind == "ui" {
        let mut nodes = 0;
        let why = if len > MAX_UI_EVENT {
            Some(format!("ekran verisi çok büyük ({} KB > {} KB)", len >> 10, MAX_UI_EVENT >> 10))
        } else if !within(&v, 0, &mut nodes) {
            Some(format!("ekran ağacı çok derin veya büyük (derinlik ≤ {MAX_UI_DEPTH}, öğe ≤ {MAX_UI_NODES})"))
        } else {
            None
        };
        if let Some(why) = why {
            return Some(EngineEvent { conn, kind: "uiRejected".into(), session, plugin, body: json!({ "event": "uiRejected", "session": session, "error": why }) });
        }
    }
    Some(EngineEvent { conn, kind, session, plugin, body: v })
}

fn within(v: &Value, depth: usize, nodes: &mut usize) -> bool {
    *nodes += 1;
    if depth > MAX_UI_DEPTH || *nodes > MAX_UI_NODES {
        return false;
    }
    match v {
        Value::Array(a) => a.iter().all(|x| within(x, depth + 1, nodes)),
        Value::Object(o) => o.values().all(|x| within(x, depth + 1, nodes)),
        _ => true,
    }
}

/// Keeps the open-session set in step with the events.
fn track(sessions: &Sessions, ev: &EngineEvent) {
    let Some(s) = ev.session else { return };
    let mut all = sessions.lock().unwrap();
    match ev.kind.as_str() {
        "ui" | "uiOpened" => {
            all.entry(ev.conn).or_default().insert(s);
        }
        "uiClosed" => {
            if let Some(set) = all.get_mut(&ev.conn) {
                set.remove(&s);
            }
        }
        _ => {}
    }
}

fn mtime(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

/// Runs `f` for every item concurrently; results come back in input order.
async fn run_parallel<F, Fut>(items: Vec<PathBuf>, f: F) -> Vec<(PathBuf, Result<(), String>)>
where
    F: Fn(PathBuf) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>> + Send + 'static,
{
    let mut set = tokio::task::JoinSet::new();
    for (i, it) in items.iter().enumerate() {
        let fut = f(it.clone());
        set.spawn(async move { (i, fut.await) });
    }
    let mut res: Vec<Option<Result<(), String>>> = items.iter().map(|_| None).collect();
    while let Some(j) = set.join_next().await {
        match j {
            Ok((i, r)) => res[i] = Some(r),
            Err(e) => tracing::warn!("dependency load task failed: {e}"),
        }
    }
    items
        .into_iter()
        .zip(res)
        .map(|(p, r)| (p, r.unwrap_or_else(|| Err("yükleme görevi çöktü".into()))))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn deps_load_in_parallel() {
        let items: Vec<PathBuf> = (0..4).map(|i| PathBuf::from(format!("d{i}.cs3"))).collect();
        let t = std::time::Instant::now();
        let out = run_parallel(items, |p| async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            if p.to_string_lossy() == "d2.cs3" { Err("x".into()) } else { Ok(()) }
        })
        .await;
        assert!(t.elapsed() < Duration::from_millis(500), "seri çalıştı: {:?}", t.elapsed());
        assert_eq!(out.len(), 4);
        assert_eq!(out[2].0, PathBuf::from("d2.cs3"));
        assert!(out[2].1.is_err() && out[0].1.is_ok());
    }

    #[test]
    fn events_carry_conn_session_plugin() {
        let v = json!({ "event": "ui", "session": 7, "plugin": "a.cs3", "windows": [{ "id": "w1", "root": { "id": 1, "kind": "column" } }] });
        let ev = event(3, v, 100).unwrap();
        assert_eq!((ev.conn, ev.kind.as_str(), ev.session, ev.plugin.as_deref()), (3, "ui", Some(7), Some("a.cs3")));
        assert!(event(3, json!({ "id": 1 }), 10).is_none());
    }

    #[test]
    fn oversized_or_deep_ui_is_rejected() {
        let big = event(1, json!({ "event": "ui", "session": 2 }), MAX_UI_EVENT + 1).unwrap();
        assert_eq!(big.kind, "uiRejected");
        assert_eq!(big.session, Some(2));
        let mut deep = json!({ "id": 1 });
        for _ in 0..MAX_UI_DEPTH {
            deep = json!({ "id": 1, "children": [deep] });
        }
        let ev = event(1, json!({ "event": "ui", "session": 2, "windows": [deep] }), 1000).unwrap();
        assert_eq!(ev.kind, "uiRejected");
        // Non-UI events are not limited by the tree checks.
        assert_eq!(event(1, json!({ "event": "toast", "text": "x" }), MAX_UI_EVENT + 1).unwrap().kind, "toast");
    }

    #[test]
    fn sessions_follow_events() {
        let s: Sessions = Arc::default();
        let ev = |kind: &str, conn, session| EngineEvent { conn, kind: kind.into(), session: Some(session), plugin: None, body: Value::Null };
        track(&s, &ev("ui", 1, 5));
        track(&s, &ev("ui", 2, 5));
        track(&s, &ev("uiClosed", 1, 5));
        assert!(s.lock().unwrap()[&1].is_empty());
        assert!(s.lock().unwrap()[&2].contains(&5), "same session number in another engine process stays open");
    }

    #[test]
    fn found_links_are_told_from_ui_events() {
        let mut v = json!({ "event": "kasSub", "tag": 7, "item": { "lang": "tr" } });
        assert_eq!(found_link(&mut v), Some((7, true, json!({ "lang": "tr" }))));
        let mut v = json!({ "event": "kasLink", "tag": 8, "item": { "url": "u" } });
        assert_eq!(found_link(&mut v), Some((8, false, json!({ "url": "u" }))));
        assert_eq!(found_link(&mut json!({ "event": "ui", "session": 1 })), None);
        assert_eq!(found_link(&mut json!({ "event": "kasLink", "item": {} })), None);
    }

    #[test]
    fn ticket_drop_clears_pending_and_inflight() {
        let pending: Pending = Arc::default();
        let inflight = Arc::new(AtomicUsize::new(1));
        let (tx, _rx) = oneshot::channel();
        pending.lock().unwrap().insert(9, Waiter { answer: tx, links: None });
        drop(Ticket { id: 9, pending: pending.clone(), inflight: inflight.clone(), cancel: None });
        assert!(pending.lock().unwrap().is_empty());
        assert_eq!(inflight.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn busy_while_rpc_or_session_open() {
        let dir = std::env::temp_dir().join(format!("ks-engine-test-{}", std::process::id()));
        let e = Engine::new(&dir);
        assert!(!e.busy());
        e.inflight.fetch_add(1, Ordering::SeqCst);
        assert!(e.busy());
        e.inflight.fetch_sub(1, Ordering::SeqCst);
        e.sessions.lock().unwrap().entry(1).or_default().insert(4);
        assert!(e.busy());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn long_lines_are_dropped_not_buffered() {
        let mut data = vec![b'x'; MAX_LINE + 10];
        data.extend_from_slice(b"\n{\"id\":1}\n");
        let mut rd = BufReader::new(&data[..]);
        assert_eq!(read_line_lossy(&mut rd).await.as_deref(), Some(""));
        assert_eq!(read_line_lossy(&mut rd).await.as_deref(), Some("{\"id\":1}"));
        assert_eq!(read_line_lossy(&mut rd).await, None);
    }

    #[tokio::test]
    async fn playback_aware_idle_limit_and_hold_protection() {
        let dir = std::env::temp_dir().join(format!("ks-engine-ds-{}", std::process::id()));
        let e = Engine::new(&dir);
        assert_eq!(e.idle_limit(), IDLE_CATALOG);
        e.set_playing(true);
        assert_eq!(e.idle_limit(), IDLE_PLAYING);
        {
            let _h = e.hold();
            assert!(e.busy(), "active hold must prevent Deep Sleep");
        }
        assert!(!e.busy(), "dropping hold releases Deep Sleep guard");
        e.set_playing(false);
        assert_eq!(e.idle_limit(), IDLE_CATALOG);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn gated_caps_concurrency_and_starts_timeout_after_permit() {
        let sem = Arc::new(Semaphore::new(2));
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let mut set = tokio::task::JoinSet::new();
        for _ in 0..3 {
            let (sem, active, max_active) = (sem.clone(), active.clone(), max_active.clone());
            set.spawn(async move {
                gated(&sem, Duration::from_millis(240), async {
                    let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                    max_active.fetch_max(cur, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                })
                .await
            });
        }
        while let Some(res) = set.join_next().await {
            assert!(res.unwrap().is_ok(), "queued task must not time out before acquiring permit");
        }
        assert_eq!(max_active.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn gated_returns_elapsed_when_future_exceeds_limit() {
        let sem = Semaphore::new(2);
        let res = gated(&sem, Duration::from_millis(30), tokio::time::sleep(Duration::from_millis(150))).await;
        assert!(res.is_err());
    }

    #[test]
    fn web_decline_handles_ops_events_and_missing_rid() {
        for (i, op) in ["solve", "fetch", "resolve", "eval"].into_iter().enumerate() {
            let rid = (i as u64) + 10;
            let got = web_decline(&json!({ "event": "webRequest", "rid": rid, "op": op }));
            assert_eq!(got, Some(json!({ "rid": rid })), "op {op} must be declined");
        }
        for op in ["page", "navigate", "closePage"] {
            assert!(web_decline(&json!({ "event": "webRequest", "rid": 1, "op": op })).is_none());
        }
        assert!(web_decline(&json!({ "event": "ui", "rid": 1, "op": "solve" })).is_none());
        assert!(web_decline(&json!({ "event": "webRequest", "op": "solve" })).is_none());
    }

    #[tokio::test]
    async fn a_hung_plugin_gets_another_try_and_a_first_load_more_time() {
        let dir = std::env::temp_dir().join(format!("ts-engine-hung-{}", std::process::id()));
        let engine = Engine::new(&dir);
        let pl = dir.join("plugins").join("a.cs3");
        std::fs::write(&pl, b"x").unwrap();
        engine.hung.lock().unwrap().insert(pl.clone(), mtime(&pl));
        assert!(engine.is_hung(&pl));
        engine.forget_hung(&pl);
        assert!(!engine.is_hung(&pl));

        assert_eq!(engine.load_limit(), LOAD_TIMEOUT);
        engine.cold.fetch_add(1, Ordering::SeqCst);
        assert_eq!(engine.load_limit(), COLD_LOAD_TIMEOUT);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn stuck_load_blames_earliest_pending_in_same_engine() {
        let t = Instant::now();
        let mut sent = HashMap::new();
        sent.insert(PathBuf::from("b"), (1, t + Duration::from_millis(5)));
        sent.insert(PathBuf::from("a"), (1, t));
        sent.insert(PathBuf::from("old"), (0, t - Duration::from_secs(1)));
        assert_eq!(stuck_load(&sent, 1), Some(PathBuf::from("a")));
        sent.remove(Path::new("a"));
        assert_eq!(stuck_load(&sent, 1), Some(PathBuf::from("b")));
        assert_eq!(stuck_load(&sent, 2), None);
    }
}
