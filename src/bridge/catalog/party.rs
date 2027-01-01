//! The catalog's side of a lobby: what the open title is to the others, and
//! opening a title another member named.
//!
//! A member plays the host's own link when it is one anybody may open. When
//! that does not work here (many are bound to one address), the same `.cs3`
//! plugin is asked for the same title from this computer.

use std::cell::Cell;

use turkostream_party::{LoadMedia, Offer, Refused, SharedPublicSource};
use turkostream_sources::MediaIdentity;

use super::{
    begin_playing, dedupe_links, detail_from, discover, downloads, history_of, json, link_labels, link_ok, link_url, main_target, pipeline, push_episodes, query_for, remote, runtime, s, set_pending_resume,
    source_choice, sources, subfiles, ui_do, AppState, Arc, ComponentHandle, Ctx, Detail, Duration, Ep, HashMap, Item, MainWindow, MpvState, Ordering, Playing, Shell, SubItem, Value, CTX, OPEN_GUARD, PREP_GEN,
};

/// Stands for a plugin that is not known.
const NAME: &str = "Birlikte İzle";
/// The plugin's answer for a title it was asked to find.
const FIND_WAIT: Duration = Duration::from_secs(60);

thread_local! {
    /// The title (its number in the lobby) that was already looked up here.
    static LOOKED_UP: Cell<Option<u64>> = const { Cell::new(None) };
    static LOOKUP_TURN: Cell<Option<u64>> = const { Cell::new(None) };
}

fn valid_playing(d: &Detail, p: &Playing) -> bool {
    p.detail_ep < d.eps.len() && p.current < p.links.len() && !p.url.is_empty()
}

fn media_of(d: &Detail, i: usize) -> LoadMedia {
    if let Some(m) = &d.shared { return LoadMedia { source: None, ..(**m).clone() }; }
    let id = d.identity(i);
    let num = |n: Option<i64>| n.filter(|_| d.series).and_then(|n| u32::try_from(n).ok());
    let (season, episode) = (num(id.season), num(id.episode));
    LoadMedia {
        gen: 0,
        title: d.player_labels(i).0,
        identity: MediaIdentity {
            imdb_id: d.ids.imdb.clone(),
            tmdb_id: d.ids.tmdb.clone(),
            title: id.title,
            original_title: Some(d.original_title.clone()).filter(|t| !t.is_empty()),
            year: id.year.and_then(|y| u32::try_from(y).ok()),
            series: d.series,
            season,
            episode,
            release_filename: None,
        },
        season,
        episode,
        source: None,
        start_pos_s: 0.0,
    }
}

/// The catalog title in the player.
pub(in crate::bridge) fn current() -> Option<LoadMedia> {
    let st = CTX.get()?.st();
    let p = st.playing.as_ref()?;
    valid_playing(&st.detail, p).then(|| media_of(&st.detail, p.detail_ep))
}

/// Announce only after selection and the exact same safety check as at
/// first frame. Reading history does not consume mpv's pending resume.
pub(in crate::bridge) fn preparing() -> Option<LoadMedia> {
    let st = CTX.get()?.st();
    let p = st.playing.as_ref()?;
    let d = &st.detail;
    if !valid_playing(d, p) { return None; }
    let l = p.links.get(p.current)?;
    let source = shareable(d, l, &p.url, crate::services::fusion::is_private(&p.url)).ok()?;
    let at = d.history.get(&d.ep_key(p.detail_ep)).filter(|h| !h.0 && h.1 > 15_000 && (h.2 <= 0 || (h.1 as f64) < h.2 as f64 * 0.95)).map_or(0.0, |h| h.1 as f64 / 1000.);
    Some(LoadMedia { source: Some(source), start_pos_s: at, ..media_of(d, p.detail_ep) })
}

/// The link in the player, as far as others may have it.
pub(in crate::bridge) fn source() -> Result<SharedPublicSource, String> {
    let none = || "Bu dosya lobiyle paylaşılamaz.".to_owned();
    let st = CTX.get().ok_or_else(none)?.st();
    let p = st.playing.as_ref().filter(|p| valid_playing(&st.detail, p)).ok_or_else(none)?;
    let l = p.links.get(p.current).ok_or_else(none)?;
    shareable(&st.detail, l, &p.url, crate::services::fusion::is_private(&p.url))
}

fn shareable(d: &Detail, l: &Value, url: &str, private: bool) -> Result<SharedPublicSource, String> {
    if d.offline { return Err("İndirilen dosya lobiyle paylaşılamaz. Bölümü çevrim içi bir kaynaktan açın.".into()); }
    if d.item.kind == "NSFW" { return Err("Bu içerik lobiyle paylaşılmaz.".into()); }
    let own = d.item.provider.as_str();
    let plugin = |n: &&str| !n.is_empty() && *n != discover::NAME && *n != NAME && !remote::names().iter().any(|r| r == n);
    let provider = discover::via(l).or(Some(own)).filter(plugin);
    let mut headers: Vec<(String, String)> = l["headers"].as_object().into_iter().flatten().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned()))).collect();
    if let Some(r) = l["referer"].as_str().filter(|r| !r.is_empty()) { headers.push(("Referer".into(), r.to_owned())); }
    let offer = Offer {
        url,
        headers: &headers,
        // An addon's links are the user's own, unless it has no settings at all.
        private: (private || sources::is_lazy(l)) && l["open"] != true,
        provider,
        page: Some(d.item.url.as_str()).filter(|u| provider == Some(own) && !u.is_empty()),
    };
    SharedPublicSource::try_new(&offer).or_else(|e| match e {
        // The others look it up with the plugin themselves.
        Refused::Key | Refused::Local | Refused::Address if provider.is_some() => SharedPublicSource::provider_only(&offer),
        e => Err(e),
    }).map_err(|e| e.to_string())
}

fn detail_of(m: &LoadMedia) -> Detail {
    let num = |n: Option<u32>| n.map_or(0, i64::from);
    let (season, ep) = (num(m.season), num(m.episode));
    let id = &m.identity;
    let source = m.source.as_ref();
    let provider = source.and_then(|s| s.provider()).unwrap_or(NAME);
    let title = if m.title.is_empty() { id.title.clone() } else { m.title.clone() };
    let eps = vec![Ep { season, num: ep, name: String::new(), data: String::new(), desc: String::new(), meta: String::new(), still: String::new() }];
    let year = id.year.and_then(|y| i32::try_from(y).ok());
    Detail {
        item: Item {
            provider: provider.to_owned(),
            url: source.and_then(|s| s.page()).unwrap_or_default().to_owned(),
            title: title.clone(),
            year: year.map(i64::from),
            kind: if id.series { "TvSeries" } else { "Movie" }.into(),
            ..Item::default()
        },
        original_title: id.original_title.clone().unwrap_or_default(),
        canon: crate::bridge::media_id::parse_title(if id.title.is_empty() { &title } else { &id.title }),
        title,
        series: id.series,
        seasons: super::episodes::seasons(&eps),
        eps: eps.into(),
        ids: crate::services::smartskip::online::Ids { imdb: id.imdb_id.clone(), tmdb: id.tmdb_id.clone(), ..Default::default() }.sanitized(),
        year,
        shared: Some(Arc::new(m.clone())),
        ..Detail::default()
    }
}

/// The host's link, in the shape of a provider's.
fn link_of(m: &LoadMedia) -> Option<Value> {
    let s = m.source.as_ref()?;
    let headers: serde_json::Map<_, _> = s.headers().into_iter().map(|(k, v)| (k.to_owned(), Value::from(v))).collect();
    Some(json!({ "name": NAME, "source": s.provider().unwrap_or(NAME), "url": s.url()?, "headers": headers })).filter(link_ok)
}

/// Stops whatever is being opened, so that nothing comes in between later.
fn quiet(ctx: &Ctx, ui: &MainWindow) -> u64 {
    // A notice about the previous title must not follow a lobby source change.
    ui.global::<crate::PlayerState>().set_party_action_msg(slint::SharedString::default());
    LOOKUP_TURN.set(None);
    OPEN_GUARD.with(slint::Timer::stop);
    let turn = PREP_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let tasks = {
        let mut st = ctx.st();
        st.resolving = false;
        st.warm = None;
        [st.play_task.take(), st.late_task.take(), st.preload_task.take()]
    };
    for t in tasks.into_iter().flatten() { t.abort(); }
    super::dub_next::stop();
    let sh = ui.global::<Shell>();
    sh.set_p_prep(false);
    sh.set_d_resolving(false);
    sh.set_autonext_show(false);
    turn
}

/// Opens the lobby's title at `at` seconds, whatever was open before.
pub(in crate::bridge) fn open(ui: &MainWindow, mpv: &Arc<MpvState>, app: &Arc<AppState>, m: &LoadMedia, at: f64) -> Result<(), String> {
    let ctx = CTX.get().ok_or("Katalog hazır değil.")?;
    if !crate::bridge::party::following(m) { return Err("Lobideki içerik değişti.".into()); }
    if m.source.is_none() { return Err("Lider bu içerik için paylaşılabilir bir kaynak göndermedi.".into()); }
    let direct = link_of(m);
    if direct.is_none() && m.source.as_ref().and_then(|s| s.provider()).is_none() {
        return Err("Bağlantı bu bilgisayarda açılamıyor.".into());
    }
    quiet(ctx, ui);
    super::leave_playing(ctx, mpv);
    LOOKED_UP.set(None);
    let mut d = detail_of(m);
    d.history = history_of(ctx, &d.item.url, &d.title);
    downloads::stand_in(ctx, d.clone());
    ui.global::<Shell>().set_d_series(d.series);
    if let Some(l) = direct {
        play(ctx, ui, mpv, app, d, vec![l], Vec::new(), at);
        Ok(())
    } else if look_up(ui, mpv, app, at) {
        let sh = ui.global::<Shell>();
        let (title, sub) = d.player_labels(0);
        sh.set_p_title(title.into());
        sh.set_p_sub(sub.into());
        sh.set_p_prep(!ui.get_has_file());
        Ok(())
    } else {
        downloads::restore(ctx);
        Err("Bağlantı bu bilgisayarda açılamıyor.".into())
    }
}

#[allow(clippy::too_many_arguments)]
fn play(ctx: &Arc<Ctx>, ui: &MainWindow, mpv: &Arc<MpvState>, app: &Arc<AppState>, mut d: Detail, links: Vec<Value>, subs: Vec<SubItem>, at: f64) {
    if d.eps.is_empty() || links.is_empty() {
        crate::bridge::party::unopened(ui, "Bu bölüm için açılabilir bir kaynak bulunamadı.");
        return;
    }
    let labels = link_labels(app, &d, &links);
    let mut order = source_choice::ranked(app, &d, 0, &links, &labels);
    order.retain(|&i| i < links.len());
    let current = order.first().copied().unwrap_or(0);
    let p = Playing {
        detail_ep: 0, url: link_url(&links[current]), failed: vec![false; links.len()], links, subs, current, labels, retries: 0, verified: HashMap::new(), seek_ok: HashMap::new(),
        last_family: None, start_order: order, show: d.title.clone(), profile: ctx.db.active_profile(),
    };
    // The lobby says where to go on, not this computer's own history.
    d.history.clear();
    set_pending_resume(if at.is_finite() { at.clamp(0., 1e6) } else { 0. });
    begin_playing(ctx, ui, mpv, app, &d, p, String::new(), pipeline::Times::play());
}

/// Whether the player holds a title the lobby opened.
pub(super) fn here(ctx: &Ctx) -> bool {
    ctx.st().detail.shared.is_some()
}

/// Whether the title can be opened again without the lobby.
pub(super) fn can_return(st: &super::St) -> bool {
    let i = &st.detail.item;
    !i.url.is_empty() && st.providers.iter().flatten().any(|p| p.name == i.provider)
}

/// Back from the player: the page underneath is the user's own again.
pub(super) fn left(ctx: &Arc<Ctx>, ui: &MainWindow) {
    cancel_lookup(ui);
    LOOKED_UP.set(None);
    downloads::restore(ctx);
    let sh = ui.global::<Shell>();
    if sh.get_page() != "detail" { return; }
    // A page the lobby's title interrupted never got its answer.
    if sh.get_d_loading() || ctx.st().detail.eps.is_empty() {
        sh.set_page("home".into());
        return;
    }
    let d = ctx.st().detail.clone();
    sh.set_d_series(d.series);
    sh.set_d_play_label(main_target(&d).1.into());
    push_episodes(ui, &d, -1);
}

/// Cancel only the lookup that still owns the current catalog generation.
pub(in crate::bridge) fn cancel_lookup(ui: &MainWindow) {
    let Some(turn) = LOOKUP_TURN.take() else { return };
    let Some(ctx) = CTX.get() else { return };
    if PREP_GEN.load(Ordering::SeqCst) != turn || !here(ctx) { return; }
    quiet(ctx, ui);
    LOOKED_UP.set(None);
    ui.global::<Shell>().set_p_loading(false);
    ui.set_controls_visible(true);
    downloads::restore(ctx);
}

fn same_lookup(d: &Detail, expected: &LoadMedia, generation: u64, current: u64) -> bool {
    generation == current && d.shared.as_ref().is_some_and(|m| m.gen == expected.gen && m.same(expected))
}

/// Try the same plugin once for this title when the host link cannot play.
pub(super) fn look_up(ui: &MainWindow, mpv: &Arc<MpvState>, app: &Arc<AppState>, at: f64) -> bool {
    let Some(ctx) = CTX.get() else { return false };
    let (d, detail_gen) = { let st = ctx.st(); (st.detail.clone(), st.detail_gen) };
    let Some(m) = d.shared.clone() else { return false };
    if !crate::bridge::party::following(&m) { return false; }
    let Some(name) = m.source.as_ref().and_then(|s| s.provider()).map(str::to_owned) else { return false };
    if LOOKED_UP.replace(Some(m.gen)) == Some(m.gen) { return false; }
    let turn = quiet(ctx, ui);
    LOOKUP_TURN.set(Some(turn));
    crate::bridge::playback::notify(ui, format!("Liderin bağlantısı burada açılmadı. {name} ile aranıyor…"));
    let (weak, c, mpv, app) = (ui.as_weak(), ctx.clone(), mpv.clone(), app.clone());
    let task = runtime().spawn(async move {
        let _hold = c.engine.hold();
        let found = tokio::time::timeout(FIND_WAIT, find(&c, &name, &d)).await.unwrap_or_else(|_| Err(format!("{name} zamanında yanıt vermedi.")));
        ui_do(&weak, move |ui| {
            if PREP_GEN.load(Ordering::SeqCst) != turn || LOOKUP_TURN.get() != Some(turn) { return; }
            LOOKUP_TURN.set(None);
            let current = {
                let st = c.st();
                same_lookup(&st.detail, &m, detail_gen, st.detail_gen)
            };
            if !current || !crate::bridge::party::following(&m) { return; }
            ui.global::<Shell>().set_p_prep(false);
            match found {
                Ok((links, subs)) => play(&c, ui, &mpv, &app, d, links, subs, crate::bridge::party::position().unwrap_or(at)),
                Err(e) => {
                    ui.global::<Shell>().set_p_loading(false);
                    ui.set_controls_visible(true);
                    crate::bridge::party::unopened(ui, &e);
                }
            }
        });
    });
    ctx.st().play_task = Some(task.abort_handle());
    true
}

/// What the plugin has for the title: on the page the host had open, else by
/// searching for it.
async fn find(ctx: &Arc<Ctx>, name: &str, d: &Detail) -> Result<(Vec<Value>, Vec<SubItem>), String> {
    let p = ctx.prov(name).await.ok_or_else(|| format!("Bu içerik burada yalnızca {name} eklentisiyle açılır ve eklenti kurulu değil."))?;
    let good = |v: &Value| -> Vec<Value> {
        let all = v["links"].as_array().into_iter().flatten();
        dedupe_links(all.filter(|l| link_ok(l) && !sources::is_lazy(l) && source_choice::matches_episode(d, 0, l)).cloned().collect())
    };
    let mut answer = Value::Null;
    if !d.item.url.is_empty() {
        if let Some(data) = pipeline::detail(ctx, &p, &d.item.url).await.ok().and_then(|v| episode_in(&detail_from(ctx, &d.item, &v), d)) {
            answer = pipeline::links(ctx, &p, &data).start_links(link_ok).await.unwrap_or_default();
        }
    }
    let mut links = good(&answer);
    if links.is_empty() {
        answer = discover::ask_at(ctx, &p, query_for(d, 0)).await;
        links = good(&answer);
    }
    if links.is_empty() { return Err(format!("{name} bu içerik için açılabilir bir bağlantı bulamadı.")); }
    tracing::info!(links = links.len(), "party: found with the own plugin");
    Ok((links, subfiles::parse_subs(answer.get("subtitles"))))
}

/// What the page plays for the episode (or the film) the lobby is at.
fn episode_in(page: &Detail, want: &Detail) -> Option<String> {
    if page.series != want.series || want.eps.is_empty() { return None; }
    let id = want.identity(0);
    let i = (0..page.eps.len()).find(|&i| !page.series || { let x = page.identity(i); (x.season, x.episode) == (id.season, id.episode) })?;
    Some(s(&json!({ "data": page.eps[i].data }), "data")).filter(|d| !d.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn series(provider: &str) -> Detail {
        let ep = |n| Ep { season: 2, num: n, name: String::new(), data: format!("d{n}"), desc: String::new(), meta: String::new(), still: String::new() };
        Detail {
            item: Item { provider: provider.into(), url: "https://site.example/dizi/x".into(), kind: "TvSeries".into(), ..Item::default() },
            title: "Örnek Dizi".into(),
            series: true,
            eps: vec![ep(4), ep(5)].into(),
            year: Some(2021),
            ..Detail::default()
        }
    }

    #[test]
    fn party_shares_a_plugin_link_with_its_harmless_headers() {
        let d = series("Eklenti");
        let l = json!({ "url": "https://cdn.example/v.m3u8", "headers": { "User-Agent": "UA" }, "referer": "https://site.example/" });
        let s = shareable(&d, &l, "https://cdn.example/v.m3u8", false).unwrap();
        assert_eq!((s.provider(), s.page(), s.url()), (Some("Eklenti"), Some("https://site.example/dizi/x"), Some("https://cdn.example/v.m3u8")));
        assert_eq!(s.headers(), [("Referer", "https://site.example/"), ("User-Agent", "UA")]);
    }

    #[test]
    fn party_never_shares_what_belongs_to_an_account() {
        let url = "https://cdn.example/v.mkv";
        let gate = Refused::Private.to_string();
        let d = series(remote::STREMIO);
        assert_eq!(shareable(&d, &json!({ "url": url }), url, true).unwrap_err(), gate, "anahtarlı eklenti");
        assert_eq!(shareable(&d, &json!({ "url": url, "lazy":"private" }), url, false).unwrap_err(), gate);
        assert!(shareable(&d, &json!({ "url": url, "open": true }), url, true).is_ok_and(|s| s.provider().is_none() && s.page().is_none()), "ayarsız eklenti");
        let tb = "https://store-1.tb-cdn.io/x/v.mkv";
        assert_eq!(shareable(&d, &json!({ "url": tb, "open": true }), tb, true).unwrap_err(), gate, "TorBox adresi");
        assert!(shareable(&Detail { offline: true, ..series("Eklenti") }, &json!({}), "C:/v.mkv", false).is_err());
        let mut adult = series("Eklenti");
        adult.item.kind = "NSFW".into();
        assert!(shareable(&adult, &json!({ "url": url }), url, false).is_err());
    }

    /// A signed or cookie-bound link stays here; the plugin's name goes out.
    #[test]
    fn party_names_only_the_plugin_for_a_bound_link() {
        let d = series("Eklenti");
        for (l, url) in [
            (json!({ "headers": { "Cookie": "a=b" } }), "https://cdn.example/v.mkv"),
            (json!({}), "https://cdn.example/v.mkv?token=abc"),
            (json!({}), "https://cdn.example/v.mkv?X-Amz-Credential=a&X-Amz-Signature=b"),
            (json!({}), "https://cdn.example/v.m3u8?hdnts=exp=1~acl=/*~hmac=ab"),
            (json!({}), "https://cdn.example/exp=1~hmac=ab/v.m3u8"),
            (json!({ "referer": "https://site.example/e?sig=abc" }), "https://cdn.example/v.mkv"),
            (json!({}), "http://127.0.0.1:9000/v.mkv"),
        ] {
            let s = shareable(&d, &l, url, false).unwrap();
            assert_eq!((s.provider(), s.url(), s.headers().len()), (Some("Eklenti"), None, 0), "{url}");
        }
        // Found through Keşfet: the plugin behind it, without a page of its own.
        let s = shareable(&series(discover::NAME), &json!({ "via": "Başka", "headers": { "Cookie": "a" } }), "https://cdn.example/v.mkv", false).unwrap();
        assert_eq!((s.provider(), s.page()), (Some("Başka"), None));
        assert!(shareable(&series(discover::NAME), &json!({}), "https://cdn.example/v.mkv?token=abc", false).is_err());
    }

    fn playing(detail_ep: usize) -> Playing {
        Playing {
            detail_ep, url: "https://cdn.example/v.mkv".into(), links: vec![json!({ "url": "https://cdn.example/v.mkv" })], subs: vec![], current: 0, labels: vec![None], failed: vec![false], retries: 0,
            verified: HashMap::new(), seek_ok: HashMap::new(), last_family: None, start_order: vec![0], show: String::new(), profile: "P".into(),
        }
    }

    /// Joining from episode 30 of a series: the lobby's title has one episode,
    /// and the index of the old one must not be looked up in it.
    #[test]
    fn party_lookup_must_still_own_the_detail_and_episode() {
        let d = series("Eklenti");
        let m = LoadMedia { gen: 4, ..media_of(&d, 0) };
        let active = detail_of(&m);
        assert!(same_lookup(&active, &m, 8, 8));
        assert!(!same_lookup(&active, &m, 8, 9));
        assert!(!same_lookup(&d, &m, 8, 8));
        assert!(!same_lookup(&active, &LoadMedia { gen: 3, ..m }, 8, 8));
        assert!(!same_lookup(&active, &LoadMedia { gen: 4, ..media_of(&d, 1) }, 8, 8));
        assert!(valid_playing(&active, &playing(0)));
        assert!(!valid_playing(&active, &playing(29)));
        let mut invalid = playing(0);
        invalid.links.clear();
        assert!(!valid_playing(&active, &invalid));
        invalid.current = usize::MAX;
        assert!(!valid_playing(&active, &invalid));
    }

    #[test]
    fn party_title_never_meets_the_old_episode_index() {
        let mut long = series("Eklenti");
        long.eps = (1..=30).map(|n| Ep { season: 1, num: n, name: format!("Bölüm {n}"), data: String::new(), desc: String::new(), meta: String::new(), still: String::new() }).collect();
        let lobby = detail_of(&LoadMedia { gen: 1, source: Some(shareable(&series("Eklenti"), &json!({}), "https://cdn.example/v.m3u8", false).unwrap()), ..media_of(&series("Eklenti"), 1) });
        let mut st = super::super::St::default();
        st.put_playing(&long, playing(29));
        let (profile, row) = super::super::progress_row(&st, 600.0, 1200.0, false).expect("the old episode is kept");
        assert_eq!((profile.as_str(), row.season_num, row.episode_num, row.episode_name.as_deref()), ("P", Some(1), Some(30), Some("Bölüm 30")));

        let gen = st.detail_gen;
        let before = st.swap_detail(lobby.clone());
        assert_eq!((before.eps.len(), st.detail_gen), (30, gen + 1));
        assert!(st.playing.is_none(), "the episode went with its title");
        assert!(super::super::progress_row(&st, 600.0, 1200.0, false).is_none(), "a late timer finds nothing");

        // Even with a stale index beside the new title nothing is read past its end.
        st.playing = Some(playing(29));
        assert!(super::super::progress_row(&st, 600.0, 1200.0, true).is_none());
        assert_eq!((st.detail.ep_key(29), st.detail.identity(29).episode), ((0, 0), None));
        let _ = (st.detail.ep_label(29), st.detail.player_labels(29), media_of(&st.detail, 29), super::super::skip_ctx(&st.detail, 29, "u"));

        // The next title and its episode go in together.
        st.put_playing(&lobby, playing(0));
        assert_eq!((st.detail.ep_key(0), st.playing.as_ref().map(|p| p.detail_ep)), ((2, 5), Some(0)));
        let gen = st.detail_gen;
        st.put_playing(&long, playing(29));
        assert_eq!((st.detail.eps.len(), st.detail_gen, st.playing.as_ref().map(|p| p.detail_ep)), (30, gen + 1, Some(29)));
        st.put_playing(&long, playing(3));
        assert_eq!(st.detail_gen, gen + 1, "the same title stays as it is");
    }

    #[test]
    fn party_title_survives_the_trip() {
        let d = series("Eklenti");
        let source = shareable(&d, &json!({}), "https://cdn.example/v.m3u8", false).unwrap();
        let sent = LoadMedia { gen: 3, source: Some(source), ..media_of(&d, 1) };
        assert_eq!((sent.season, sent.episode, sent.identity.year), (Some(2), Some(5), Some(2021)));
        let there = detail_of(&sent);
        assert_eq!(there.ep_key(0), (2, 5));
        assert_eq!(there.player_labels(0), d.player_labels(1));
        assert!(media_of(&there, 0).same(&sent) && !media_of(&d, 0).same(&sent));
        assert_eq!(episode_in(&d, &there).as_deref(), Some("d5"), "aynı bölüm eklentinin sayfasında");
        let l = link_of(&sent).unwrap();
        assert_eq!(link_url(&l), "https://cdn.example/v.m3u8");
    }
}
