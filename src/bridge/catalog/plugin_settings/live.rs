//! OP07.2 live checks with the real engine and real extensions (`#[ignore]`d).
//!
//! Run by a harness that prepares an isolated profile, never the user's:
//! `TURKOSTREAM_DATA` (a scratch folder whose `plugins/` holds the `.cs3`
//! files), `TURKOSTREAM_TEST_EXE_DIR` (a built profile folder with
//! `ac-launch.exe` and `engine/`), and for Jellyfin `TURKOSTREAM_TEST_TRUSTSTORE`
//! (the mock's CA) and `KS_MOCK` (its https URL). The mock runs in the same
//! AppContainer as the engine (ac-launch), the only loopback it allows.

use super::*;

fn items(v: &Value) -> Vec<Value> {
    v.get("items").and_then(Value::as_array).cloned().unwrap_or_default()
}

fn profile() -> PathBuf {
    let d = PathBuf::from(std::env::var_os("TURKOSTREAM_DATA").expect("TURKOSTREAM_DATA: scratch profile"));
    let user = dirs::data_local_dir().map(|l| l.join("TurkoStream"));
    assert!(user.as_deref() != Some(d.as_path()), "never the user's profile");
    d
}

fn inst(ctx: &Ctx, name: &str) -> Inst {
    ctx.installed().into_iter().find(|i| i.rec.name == name).unwrap_or_else(|| panic!("{name} not installed in the test profile"))
}

fn target(prov: &str, path: &Path, extra: Value) -> Value {
    let mut v = json!({ "provider": prov, "plugin": path.to_string_lossy() });
    for (k, x) in extra.as_object().cloned().unwrap_or_default() {
        v[k] = x;
    }
    v
}

fn set(fields: &mut [NField], key: &str, f: impl FnOnce(&mut NField)) {
    f(fields.iter_mut().find(|x| x.key == key).unwrap_or_else(|| panic!("no field {key}")));
}

/// Jellyfin: NeedsConfig before, native form, saved secrets off disk,
/// search/load/loadLinks against the TLS mock, and the same after a restart.
#[test]
#[ignore]
fn jellyfin_settings_mock() {
    let data = profile();
    let mock = std::env::var("KS_MOCK").expect("KS_MOCK");
    runtime().block_on(async {
        let ctx = Ctx::new().unwrap();
        let jf = inst(&ctx, "Jellyfin");
        let path = jf.path.clone();
        assert_eq!(schema_for(&jf.rec.name), Some(Schema::Jellyfin));

        let before = ctx.engine.call(Some(&path), "search", target("Jellyfin", &path, json!({ "query": "Kasmayan", "page": 1 }))).await;
        println!("unconfigured search: {before:?}");
        let e = before.expect_err("an unconfigured server must fail");
        assert!(e.to_lowercase().contains("not configured") || e.to_lowercase().contains("credentials"), "{e}");

        // Its own screen is Compose: the engine reports that, the app falls back.
        let open = ctx.engine.open_settings(&path).await;
        println!("openSettings: {:?}", open.as_ref().map(|x| (x.0, x.1)));
        assert!(open.as_ref().err().is_some_and(|e| e.contains(NO_SCREEN)), "Compose settings must fail explicitly");

        let (mut fields, stored, _) = load_native(&ctx, Schema::Jellyfin, &path, &jf.rec.key).await.unwrap();
        set(&mut fields, "url", |f| f.value = mock.clone());
        set(&mut fields, "username", |f| f.value = "demo".into());
        set(&mut fields, "password", |f| f.value = "s3cret-pw".into());
        let plan = plan_save(Schema::Jellyfin, &fields, &stored, None).unwrap();
        apply_save(&ctx, &path, &jf.rec.key, plan).await.unwrap();

        let prefs = std::fs::read_to_string(data.join("engine/shared_prefs/Jellyfin.properties")).unwrap();
        assert!(prefs.contains("127.0.0.1") && !prefs.contains("s3cret-pw"), "url kept, password off disk");
        let store = std::fs::read_to_string(data.join(STORE_FILE)).unwrap();
        assert!(!store.contains("s3cret-pw"), "secret sealed");

        let play = |ctx: Arc<Ctx>, path: PathBuf| async move {
            let r = ctx.engine.call(Some(&path), "search", target("Jellyfin", &path, json!({ "query": "Kasmayan", "page": 1 }))).await.expect("search");
            let item = items(&r).into_iter().next().expect("one search result");
            assert_eq!(s(&item, "name"), "Kasmayan Test Film");
            let l = ctx.engine.call(Some(&path), "load", target("Jellyfin", &path, json!({ "url": s(&item, "url") }))).await.expect("load");
            let data = health::links_data(&l, &s(&item, "url")).expect("links data");
            let links = ctx.engine.call(Some(&path), "loadLinks", target("Jellyfin", &path, json!({ "data": data }))).await.expect("loadLinks");
            let url = links.get("links").and_then(Value::as_array).and_then(|a| a.first()).map(|x| s(x, "url")).expect("a link");
            assert!(url.contains("/Videos/m1/stream"), "{url}");
            url
        };
        let url = play(ctx.clone(), path.clone()).await;
        println!("stream (before restart): {}", url.split('?').next().unwrap_or(""));
        ctx.engine.shutdown().await;

        // App restart: a new context, kept secrets pushed again (start-up sync).
        let ctx2 = Ctx::new().unwrap();
        sync(&ctx2);
        let (f2, st2, _) = load_native(&ctx2, Schema::Jellyfin, &path, &jf.rec.key).await.unwrap();
        assert_eq!(f2.iter().find(|f| f.key == "url").unwrap().value, mock.trim_end_matches('/'));
        assert!(st2.contains_key("password"), "secret restored from the sealed store");
        let url2 = play(ctx2.clone(), path.clone()).await;
        std::fs::write(data.join("stream_url.txt"), &url2).unwrap();
        println!("stream (after restart) written for the sandboxed fetch");
        ctx2.engine.shutdown().await;
    });
}

/// Ultima: NeedsConfig before, catalog/provider choice, combined catalog,
/// dependencies loaded first after a restart.
#[test]
#[ignore]
fn ultima_settings_catalog() {
    let data = profile();
    runtime().block_on(async {
        let ctx = Ctx::new().unwrap();
        let ul = inst(&ctx, "Ultima");
        let path = ul.path.clone();
        let main = |ctx: Arc<Ctx>, path: PathBuf| async move {
            let t = std::time::Instant::now();
            let r = ctx.engine.call(Some(&path), "mainPage", target("Ultima", &path, json!({ "page": 1 }))).await;
            println!("Ultima mainPage {} ms", t.elapsed().as_millis());
            r
        };
        let r0 = main(ctx.clone(), path.clone()).await;
        println!("unconfigured: {}", r0.as_ref().map_or_else(|e| e.clone(), |v| v.to_string().chars().take(300).collect()));
        let err = match &r0 {
            Ok(v) => health::section_error_for_tests(v).unwrap_or_default(),
            Err(e) => e.clone(),
        };
        assert_eq!(health::cause_for_tests(&err), Some(health::Health::NeedsConfig), "{err}");

        let open = ctx.engine.open_settings(&path).await;
        assert!(open.as_ref().err().is_some_and(|e| e.contains(NO_SCREEN)), "Compose settings must fail explicitly: {:?}", open.as_ref().map(|x| x.1));

        let (mut fields, stored, d) = load_native(&ctx, Schema::Ultima, &path, &ul.rec.key).await.unwrap();
        let d = d.unwrap();
        println!("providers: {:?}", d.providers.iter().map(|(p, s)| (p.clone(), s.len())).collect::<Vec<_>>());
        assert!(d.providers.len() >= 2, "two provider plugins listed");
        // First two sections of each provider, and search on every provider.
        let mut chosen = 0;
        for (p, secs) in &d.providers {
            for (_, data, _) in secs.iter().take(2) {
                set(&mut fields, &format!("sec\u{1f}{p}\u{1f}{data}"), |f| f.on = true);
                chosen += 1;
            }
            set(&mut fields, &format!("search\u{1f}{p}"), |f| f.on = true);
        }
        set(&mut fields, "sectionTimeoutSec", |f| f.value = "20".into());
        let plan = plan_save(Schema::Ultima, &fields, &stored, Some(&d)).unwrap();
        let deps = plan.2.clone().unwrap();
        let owners: HashSet<&String> = d.owner.values().collect();
        assert_eq!(deps.len(), owners.len(), "one dependency per provider plugin");
        apply_save(&ctx, &path, &ul.rec.key, plan).await.unwrap();

        let check = |v: &Value| {
            let secs = v.get("sections").and_then(Value::as_array).cloned().unwrap_or_default();
            let ok = secs.iter().filter(|x| !items(x).is_empty()).count();
            let failed: Vec<String> = secs.iter().filter_map(|x| x.get("error").and_then(Value::as_str)).map(|e| e.chars().take(80).collect()).collect();
            println!("sections {} · with items {} · failed {:?}", secs.len(), ok, failed);
            ok
        };
        let r1 = main(ctx.clone(), path.clone()).await.expect("configured mainPage");
        let ok1 = check(&r1);
        assert!(ok1 >= 1, "the combined catalog shows at least one section ({chosen} chosen)");
        ctx.engine.shutdown().await;

        // Restart: the dependencies come from plugin_settings.json, the choice from Ultima's own prefs.
        let ctx2 = Ctx::new().unwrap();
        sync(&ctx2);
        let r2 = main(ctx2.clone(), path.clone()).await.expect("mainPage after restart");
        assert!(check(&r2) >= 1, "catalog survives the restart");
        let saved = std::fs::read_to_string(data.join("engine/shared_prefs/rebuild_preference.properties")).unwrap();
        assert!(saved.contains(ULTIMA_LIST), "choice on disk");
        ctx2.engine.shutdown().await;
    });
}

/// A standard extension (its own engine screen) through the shared bridge:
/// rows appear (an expandable section opens), a switch flipped and saved
/// there is kept across an engine restart, then put back.
#[test]
#[ignore]
fn standard_extension_engine_screen() {
    let _ = profile();
    let name = std::env::var("KS_THIRD").unwrap_or_else(|_| "CineStream".into());
    type Rx = tokio::sync::broadcast::Receiver<crate::engine::EngineEvent>;
    async fn next(rx: &mut Rx, cid: u64, session: i64, kind: &str) -> Value {
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(20), rx.recv()).await.expect("event").expect("event stream");
            if ev.conn == cid && ev.session == Some(session) && ev.kind == kind {
                return ev.body;
            }
        }
    }
    fn rows_of(body: &Value) -> Vec<PRow> {
        let w = body.get("windows").and_then(Value::as_array).cloned().unwrap_or_default();
        flatten(&w, &HashMap::new()).2
    }
    fn switch(rows: &[PRow]) -> Option<PRow> {
        rows.iter().find(|r| (r.kind == "switch" || r.kind == "check") && r.enabled).cloned()
    }
    /// Opens the screen; with no switch on it, opens `section` (or the first
    /// expandable row) and returns the rows then shown.
    async fn reach(ctx: &Arc<Ctx>, path: &Path, section: Option<&str>) -> (u64, i64, Rx, Value, Vec<PRow>, Option<String>) {
        let (cid, session, mut rx) = ctx.engine.open_settings(path).await.expect("openSettings");
        let first = next(&mut rx, cid, session, "ui").await;
        let rows = rows_of(&first);
        assert!(!rows.is_empty());
        if section.is_none() && switch(&rows).is_some() {
            return (cid, session, rx, first, rows, None);
        }
        let link = rows.iter().find(|r| r.kind == "link" && section.is_none_or(|s| r.label == s)).cloned().expect("an expandable row");
        ctx.engine.call_on(cid, "uiAction", json!({ "session": session, "node": link.id, "action": "click" })).await.unwrap();
        let second = next(&mut rx, cid, session, "ui").await;
        let rows = rows_of(&second);
        (cid, session, rx, second, rows, Some(link.label.to_string()))
    }
    /// Flips `sw` to `on`, then saves with the screen's own Save button
    /// (or a non-forced close) and waits for the window to go.
    async fn apply(ctx: &Arc<Ctx>, cid: u64, session: i64, rx: &mut Rx, tree: &Value, rows: &[PRow], sw: &PRow, on: bool) -> Value {
        // As the app does: a toggle standing for its tappable row clicks the row.
        let (action, value) = if tree.to_string().contains(&format!("\"id\":{},\"kind\":\"switch\"", sw.id)) || tree.to_string().contains(&format!("\"id\":{},\"kind\":\"checkbox\"", sw.id)) { ("check", json!(on)) } else { ("click", Value::Null) };
        ctx.engine.call_on(cid, "uiAction", json!({ "session": session, "node": sw.id, "action": action, "value": value })).await.unwrap();
        match rows.iter().find(|r| r.kind == "button" && r.label.eq_ignore_ascii_case("save")) {
            Some(b) => {
                ctx.engine.call_on(cid, "uiAction", json!({ "session": session, "node": b.id, "action": "click" })).await.unwrap();
            }
            None => {
                ctx.engine.call_on(cid, "closeUi", json!({ "session": session, "force": false })).await.unwrap();
            }
        }
        next(rx, cid, session, "uiClosed").await
    }
    runtime().block_on(async {
        let ctx = Ctx::new().unwrap();
        let p = inst(&ctx, &name);
        let (cid, session, mut rx, tree, rows, section) = reach(&ctx, &p.path, None).await;
        println!("{name}: section {section:?}, {} rows: {:?}", rows.len(), rows.iter().take(14).map(|r| format!("{}:{}", r.kind, r.label)).collect::<Vec<_>>());
        let sw = switch(&rows).expect("a switch on the screen or in its first section");
        let label = sw.label.to_string();
        let closed = apply(&ctx, cid, session, &mut rx, &tree, &rows, &sw, !sw.checked).await;
        println!("uiClosed: {closed}");
        assert!(closed.get("actions").and_then(Value::as_i64).unwrap_or(0) >= 1);
        ctx.engine.shutdown().await;

        let ctx2 = Ctx::new().unwrap();
        let (cid2, session2, mut rx2, tree2, rows2, _) = reach(&ctx2, &p.path, section.as_deref()).await;
        let again = rows2.iter().find(|r| r.label == label && r.kind == sw.kind).cloned().expect("same switch");
        println!("'{label}' (node {}): {} -> {}", sw.id, sw.checked, again.checked);
        assert_eq!(again.checked, !sw.checked, "kept across restart");
        // Put it back.
        apply(&ctx2, cid2, session2, &mut rx2, &tree2, &rows2, &again, sw.checked).await;
        ctx2.engine.shutdown().await;
    });
}
