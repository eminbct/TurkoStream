use super::*;

fn plugin(name: &str, lang: &str) -> Prov {
    Prov { name: name.into(), engine: name.into(), path: PathBuf::from(format!("{name}.cs3")), lang: lang.into(), repo: "Depo".into(), ..prov() }
}

fn with(source: Choice, view: View, order: Order) -> Discover {
    Discover(Mutex::new(Chosen { view, order, source, works: HashMap::new() }))
}

#[test]
fn the_order_decides_which_side_is_asked_first() {
    let (all, plugins) = (Step::Addons(None), Step::Plugins(None));
    let auto = |order, a, p| plan(&Choice::Auto, order, a, p);
    for order in [Order::Auto, Order::Stremio] {
        assert_eq!(auto(order, true, true), [all.clone(), plugins.clone()]);
    }
    assert_eq!(auto(Order::CloudStream, true, true), [plugins.clone(), all.clone()]);
    for order in [Order::Auto, Order::Stremio, Order::CloudStream] {
        assert_eq!(auto(order, false, true), std::slice::from_ref(&plugins), "Stremio yoksa doğrudan .cs3");
        assert_eq!(auto(order, true, false), std::slice::from_ref(&all));
        assert!(auto(order, false, false).is_empty());
        // The user's own pick scans nothing else.
        assert_eq!(plan(&Choice::Addon("a".into()), order, true, true), [Step::Addons(Some("a".into()))]);
        assert_eq!(plan(&Choice::Plugin("P".into()), order, true, true), [Step::Plugins(Some("P".into()))]);
    }
}

#[test]
fn a_picked_side_falls_back_to_the_other_one() {
    let (all, plugins) = (Step::Addons(None), Step::Plugins(None));
    for order in [Order::Auto, Order::Stremio, Order::CloudStream] {
        assert_eq!(plan(&Choice::Addons, order, true, true), [all.clone(), plugins.clone()]);
        assert_eq!(plan(&Choice::Plugins, order, true, true), [plugins.clone(), all.clone()]);
        for side in [Choice::Addons, Choice::Plugins] {
            assert_eq!(plan(&side, order, true, false), std::slice::from_ref(&all));
            assert_eq!(plan(&side, order, false, true), std::slice::from_ref(&plugins));
            assert!(plan(&side, order, false, false).is_empty());
        }
    }
}

#[test]
fn links_that_do_not_open_send_the_groups_to_the_other_side_once() {
    let (st, cs) = (json!({ "via": remote::STREMIO }), json!({ "via": "DiziPal" }));
    for side in [Choice::Auto, Choice::Addons, Choice::Plugins] {
        assert_eq!(other_side(&side, std::slice::from_ref(&st)), Some(Choice::Plugins));
        assert_eq!(other_side(&side, std::slice::from_ref(&cs)), Some(Choice::Addons));
        assert_eq!(other_side(&side, &[st.clone(), cs.clone()]), None, "iki taraf da denendi");
        assert_eq!(other_side(&side, &[]), None);
    }
    for one in [Choice::Addon("a".into()), Choice::Plugin("P".into())] {
        assert_eq!(other_side(&one, std::slice::from_ref(&st)), None, "tek kaynak seçimi başka yere gitmez");
    }
}

#[test]
fn saved_choices_read_back_and_unknown_ones_are_automatic() {
    for c in [Choice::Auto, Choice::Addon("t.addon:x".into()), Choice::Plugin("Dizi: Pal".into()), Choice::Addons, Choice::Plugins] {
        assert_eq!(Choice::of(&c.id()), c);
    }
    for bad in ["addon:", "cs3:", "başka", "x:y", ":"] {
        assert_eq!(Choice::of(bad), Choice::Auto, "{bad}");
    }
    assert_eq!((named(&VIEWS, ""), named(&ORDERS, "?")), (View::Discover, Order::Auto));
    assert_eq!((at(&VIEWS, 2), at(&VIEWS, 9), at(&ORDERS, -1)), (View::Stremio, View::Discover, Order::Auto));
    for (i, (v, id)) in VIEWS.into_iter().enumerate() {
        assert_eq!((place(&VIEWS, v), named(&VIEWS, id)), ((i as i32, id), v));
    }
}

#[test]
fn addresses_of_titles_are_checked() {
    assert_eq!(parse("discover:series:tmdb:1399"), Some((true, "tmdb:1399")));
    assert_eq!(parse("discover:movie:tt0111161"), Some((false, "tt0111161")));
    for bad in ["discover:movie:", "discover:tv:tt0111161", "discover:movie:tmdb:x/../y", "stremio:movie:tt0111161", "discover:movie:kitsu:1"] {
        assert_eq!(parse(bad), None, "{bad}");
    }
}

#[test]
fn a_choice_holds_for_every_title() {
    let ask = |source: Choice, order: Order, data: &str| {
        let mut v = json!({ "data": data });
        with(source, View::Discover, order).ask(&mut v);
        (v["source"].as_str().unwrap().to_owned(), v["order"].as_str().unwrap().to_owned())
    };
    for data in ["discover:series:tt0944947:1:1", "discover:series:tt0903747:8:6", "discover:movie:tt0111161"] {
        assert_eq!(ask(Choice::Plugin("DiziPal".into()), Order::Auto, data), ("cs3:DiziPal".into(), "auto".into()));
        // The addons alone go in the user's own order.
        assert_eq!(ask(Choice::Addons, Order::Auto, data), ("addons".into(), "stremio".into()));
    }
    // It outlives a restart, and settings written before it still open.
    let mut saved = serde_json::to_value(crate::services::settings::PlayerSettings { discover_source: "addon:t.addon".into(), ..Default::default() }).unwrap();
    let read = |v: &Value| Choice::of(&serde_json::from_value::<crate::services::settings::PlayerSettings>(v.clone()).unwrap().discover_source);
    assert_eq!(read(&saved), Choice::Addon("t.addon".into()));
    saved.as_object_mut().unwrap().remove("discover_source");
    saved["title_sources"] = json!({ "discover:movie:tt0111161": "cs3:DiziPal" });
    assert_eq!(read(&saved), Choice::Auto);
}

#[test]
fn a_source_that_is_gone_counts_as_automatic() {
    let addons = [("t.addon".to_owned(), "Torrentio".to_owned())];
    let on = HashSet::from(["DiziPal".to_owned()]);
    let now = |c: Choice| settled(c, &addons, Some(&on));
    for c in [Choice::Auto, Choice::Addons, Choice::Plugins, Choice::Addon("t.addon".into()), Choice::Plugin("DiziPal".into())] {
        assert_eq!(now(c.clone()), c);
    }
    assert_eq!(now(Choice::Addon("başka".into())), Choice::Auto);
    assert_eq!(now(Choice::Plugin("Başka".into())), Choice::Auto);
    assert_eq!(settled(Choice::Plugin("DiziPal".into()), &addons, None), Choice::Auto);
}

#[test]
fn the_button_names_the_choice() {
    let addons = [("t.addon".to_owned(), "Torrentio".to_owned())];
    let name = |c: Choice| named_choice(&c, &addons);
    assert_eq!(name(Choice::Auto), "Otomatik");
    assert_eq!(name(Choice::Addons), "Stremio Eklentileri");
    assert_eq!(name(Choice::Plugins), "CloudStream Eklentileri");
    assert_eq!(name(Choice::Addon("t.addon".into())), "Torrentio");
    assert_eq!(name(Choice::Addon("başka".into())), "Otomatik");
    assert_eq!(name(Choice::Plugin("DiziPal".into())), "DiziPal");
}

#[test]
fn each_view_draws_from_its_own_providers() {
    let sel = Some(vec!["DiziPal".to_owned(), remote::STREMIO.to_owned()]);
    let scope = |v| with(Choice::Auto, v, Order::Auto).scope(sel.as_deref());
    assert_eq!(scope(View::Discover), Some(vec![NAME.to_owned()]));
    assert_eq!(scope(View::Stremio), Some(remote::names().to_vec()));
    assert_eq!(scope(View::CloudStream), Some(vec!["DiziPal".to_owned()]));
    let cloud = with(Choice::Auto, View::CloudStream, Order::Auto);
    assert_eq!(cloud.scope(None), None);
    assert_eq!(cloud.scope(Some(&remote::names())), None, "a Stremio-only choice leaves the defaults");
    assert_eq!(cloud.scope(Some(&[])), Some(vec![]), "an emptied page stays empty");
    assert!(handles(&prov()) && !handles(&plugin("DiziPal", "tr")));
    assert!(named_prov(NAME).is_some() && named_prov("DiziPal").is_none());
}

fn thrones() -> Title {
    let ep = |season, number| showcase::Episode { season, number, name: format!("Bölüm {number}"), ..Default::default() };
    Title {
        record: metadata::Record { id: "1399".into(), title: "Taht Oyunları".into(), original: "Game of Thrones".into(), year: 2011, plot: "Özet".into(), ..Default::default() },
        imdb: "tt0944947".into(),
        tmdb: "1399".into(),
        episodes: vec![ep(1, 1), ep(1, 2), ep(2, 1)],
        ..Default::default()
    }
}

#[test]
fn a_title_carries_its_exact_ids_to_every_episode() {
    let url = "discover:series:tmdb:1399";
    let v = detail(url, true, "tmdb:1399", &thrones());
    let ids = sync_ids(&v);
    assert_eq!((ids.imdb.as_deref(), ids.tmdb.as_deref()), (Some("tt0944947"), Some("1399")));
    let eps = episodes::parse(&v);
    assert_eq!(eps.iter().map(|e| (e.season, e.num, e.data.as_str())).collect::<Vec<_>>(), [
        (1, 1, "discover:series:tt0944947:1:1"),
        (1, 2, "discover:series:tt0944947:1:2"),
        (2, 1, "discover:series:tt0944947:2:1"),
    ]);
    // Without an IMDb id the page's own id is kept.
    let film = Title { imdb: String::new(), episodes: Vec::new(), ..thrones() };
    assert_eq!(detail("u", false, "tmdb:7", &film)["dataUrl"], "discover:movie:tmdb:7");
}

#[test]
fn cards_of_the_shelves_open_the_same_page() {
    let r = thrones().record;
    let v = page(&[Shelf { name: "Trend", titles: vec![(true, r)] }]);
    let card = &v["sections"][0]["items"][0];
    assert_eq!((card["name"].as_str(), card["type"].as_str()), (Some("Taht Oyunları"), Some("TvSeries")));
    assert!(parse(card["url"].as_str().unwrap()).unwrap().0);
}

fn episode(season: i64, episode: i64) -> DubQuery {
    DubQuery { provider: String::new(), title: "Taht Oyunları".into(), alts: vec![], year: None, series: true, anime: false, season, episode, ids: crate::services::smartskip::online::Ids::default() }
}

/// A catalog in a folder of its own; the user's data is never opened.
fn catalog(name: &str) -> (Arc<Ctx>, PathBuf) {
    let dir = std::env::temp_dir().join(format!("ts-discover-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    (Ctx::at(&dir).unwrap(), dir)
}

#[tokio::test]
async fn playing_asks_every_enabled_plugin_whatever_the_search_page_hides() {
    let (ctx, dir) = catalog("queue");
    let typed = |name: &str, types: &[&str]| Prov { types: types.iter().map(|t| (*t).into()).collect(), ..plugin(name, "tr") };
    let mut all: Vec<Prov> = (0..15).map(|i| typed(&format!("P{i:02}"), &["TvSeries"])).collect();
    all.extend([typed("Belirsiz", &["Others"]), typed("Bos", &[]), typed("Asya", &["AsianDrama"]), typed("Film", &["Movie"]), typed("Canli", &["Live"]), typed("Muzik", &["Music", "NSFW"])]);
    {
        let mut st = ctx.st();
        st.search_off = all.iter().map(|p| p.name.clone()).collect();
        st.providers = Some(all);
        st.providers_dirty = false;
    }
    let q = episode(1, 3);
    ctx.discover.note_work(&dub_work_key(&q), "Belirsiz");
    let queue = Queue::all(&ctx, &q).await;
    let names: Vec<&str> = queue.waiting.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names.len(), 18, "{names:?}");
    assert_eq!(names[0], "Belirsiz", "it played this work before");
    assert_eq!(names[17], "Asya", "not its first kind, so it is asked last");
    assert!(names.contains(&"Bos") && !names.contains(&"Film") && !names.contains(&"Canli") && !names.contains(&"Muzik"));
    drop(ctx);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_new_episode_is_looked_up_again() {
    let q = episode(1, 3);
    let work = format!("test-new-episode-{}", std::process::id());
    let p = plugin("YeniBolum", "tr");
    let old = CachedShow { item_title: "Taht Oyunları".into(), url: "https://example.org/dizi".into(), episodes: vec![(1, 1, "a".into()), (1, 2, "b".into())] };
    dub_show_cache().lock().unwrap().put(&p.name, &work, vec![old], Instant::now());
    let asked = Asked { q, work, names: tokio::sync::OnceCell::default(), won: OnceLock::new(), settled: tokio::sync::Notify::default(), found: Arc::default() };
    assert_eq!(asked.known(&p), None);
    // The page may not have it yet: what is known stays.
    let failed = |_: &'static str, _: Value| std::future::ready(Err::<Value, String>("yok".into()));
    assert_eq!(asked.renewed(&p, &failed).await, None);
    let calls = AtomicUsize::new(0);
    let call = |method: &'static str, v: Value| {
        calls.fetch_add(1, Ordering::Relaxed);
        assert_eq!((method, v["url"].as_str()), ("load", Some("https://example.org/dizi")));
        let ep = |n: i64, d: &str| json!({ "name": format!("Bölüm {n}"), "season": 1, "episode": n, "data": d });
        std::future::ready(Ok::<Value, String>(json!({ "name": "Taht Oyunları", "type": "TvSeries", "episodes": [ep(1, "a"), ep(2, "b"), ep(3, "c")] })))
    };
    assert_eq!(asked.renewed(&p, &call).await.as_deref(), Some("c"));
    assert_eq!(asked.known(&p).as_deref(), Some("c"), "the next look needs no request");
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

#[test]
fn the_asked_episode_is_taken_not_a_neighbour() {
    let shows = [CachedShow { item_title: "Game of Thrones".into(), url: String::new(), episodes: vec![(1, 1, "a".into()), (1, 2, "b".into())] }];
    let mut q = episode(1, 2);
    assert_eq!(data_in(&shows, &q).as_deref(), Some("b"));
    q.episode = 3;
    assert_eq!(data_in(&shows, &q), None);
}

#[test]
fn plugins_seen_working_fast_come_first() {
    let mut l = [plugin("Yavas", "en"), plugin("Yeni", "en"), plugin("YeniTr", "tr"), plugin("Hizli", "en"), plugin("Bozuk", "tr")];
    let perf = HashMap::from([
        ("Hizli".to_owned(), DubProvPerf { verified_wins: 2, avg_lock_ms: Some(1), ..Default::default() }),
        ("Yavas".to_owned(), DubProvPerf { verified_wins: 2, avg_lock_ms: Some(u64::MAX), ..Default::default() }),
        ("Bozuk".to_owned(), DubProvPerf { retry_after: Some(Instant::now() + Duration::from_secs(60)), ..Default::default() }),
    ]);
    let names = |l: &[Prov]| l.iter().map(|p| p.name.clone()).collect::<Vec<_>>();
    fastest_first(&mut l, &perf, None);
    assert_eq!(names(&l), ["Hizli", "Yavas", "YeniTr", "Yeni", "Bozuk"]);
    fastest_first(&mut l, &perf, Some("Yeni"));
    assert_eq!(names(&l), ["Yeni", "Hizli", "Yavas", "YeniTr", "Bozuk"]);
}

#[test]
fn the_source_list_names_every_side_and_marks_one() {
    let rows = offered(vec![("t.addon".into(), "Deneme".into())], vec![plugin("DiziPal", "tr")], &Choice::Plugin("DiziPal".into()));
    assert_eq!(rows.iter().map(|r| (r.key.as_str(), r.selected)).collect::<Vec<_>>(), [("", false), ("addons", false), ("plugins", false), ("addon:t.addon", false), ("cs3:DiziPal", true)]);
    assert_eq!(rows[..3].iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["Otomatik", "Stremio Eklentileri", "CloudStream Eklentileri"]);
    assert!(rows[4].sub.contains("Depo"));
}

#[test]
fn a_link_names_where_it_came_from() {
    assert_eq!(via(&json!({ "via": "DiziPal" })), Some("DiziPal"));
    assert_eq!(via(&json!({ "via": "" })), None);
    assert_eq!(via(&json!({})), None);
}
