//! The addon list and the TorBox account on the extensions page.
//! Only names, hosts and error texts reach the interface, never an address
//! or a key.

use super::*;
use crate::AddonItem;

pub(super) fn show(ctx: &Ctx, ui: &MainWindow) {
    let sh = ui.global::<Shell>();
    let rows: Vec<AddonItem> = ctx
        .remote
        .addon_rows()
        .into_iter()
        .map(|a| AddonItem { id: a.id.into(), name: a.name.into(), host: a.host.into(), detail: a.detail.into(), enabled: a.enabled, broken: a.broken })
        .collect();
    sh.set_addons(ModelRc::new(VecModel::from(rows)));
    let (on, text) = ctx.remote.torbox_status();
    sh.set_torbox_on(on);
    sh.set_torbox_text(text.into());
}

/// What was read with the old set of addons or accounts is asked again. The
/// home page is rebuilt when it is next opened.
pub(super) fn changed(ctx: &Ctx) {
    let mut st = ctx.st();
    st.detail_cache.clear();
    st.warm = None;
    st.detail_ready = None;
    st.home_stale = true;
}

pub(super) fn wire(ctx: &Arc<Ctx>, ui: &MainWindow) {
    let sh = ui.global::<Shell>();
    show(ctx, ui);
    sh.on_addon_add({
        let (ctx, w) = (ctx.clone(), ui.as_weak());
        move |input| {
            let input = input.trim().to_owned();
            let Some(ui) = w.upgrade().filter(|_| !input.is_empty()) else { return };
            let sh = ui.global::<Shell>();
            if sh.get_addon_busy() { return; }
            sh.set_addon_busy(true);
            sh.set_addon_msg("Eklenti okunuyor…".into());
            let (ctx, w) = (ctx.clone(), w.clone());
            runtime().spawn(async move {
                let r = ctx.remote.add_addon(&input).await;
                if r.is_ok() { changed(&ctx); }
                ui_do(&w, move |ui| {
                    let sh = ui.global::<Shell>();
                    sh.set_addon_busy(false);
                    if r.is_ok() { sh.set_addon_input(SharedString::new()); }
                    sh.set_addon_msg(r.map_or_else(|e| format!("Eklenti eklenemedi: {e}"), |name| format!("“{name}” eklendi.")).into());
                    show(&ctx, ui);
                });
            });
        }
    });
    sh.on_addon_do({
        let (ctx, w) = (ctx.clone(), ui.as_weak());
        move |id, action| {
            let Some(ui) = w.upgrade() else { return };
            let sh = ui.global::<Shell>();
            if action == "refresh" {
                if sh.get_addon_busy() { return; }
                sh.set_addon_busy(true);
                let (ctx, w, id) = (ctx.clone(), w.clone(), id.to_string());
                runtime().spawn(async move {
                    let r = ctx.remote.refresh_addon(&id).await;
                    if r.is_ok() { changed(&ctx); }
                    ui_do(&w, move |ui| {
                        let sh = ui.global::<Shell>();
                        sh.set_addon_busy(false);
                        sh.set_addon_msg(r.map_or_else(|e| format!("Eklenti yenilenemedi: {e}"), |name| format!("“{name}” yenilendi.")).into());
                        show(&ctx, ui);
                    });
                });
                return;
            }
            let r = match action.as_str() {
                "on" => ctx.remote.enable_addon(&id, true),
                "off" => ctx.remote.enable_addon(&id, false),
                "up" => ctx.remote.move_addon(&id, false),
                "down" => ctx.remote.move_addon(&id, true),
                "remove" => ctx.remote.remove_addon(&id),
                other => match other.strip_prefix("move:").and_then(|to| to.parse().ok()) {
                    Some(to) => ctx.remote.place_addon(&id, to),
                    None => return,
                },
            };
            if r.is_ok() { changed(&ctx); }
            sh.set_addon_msg(r.err().map(|e| format!("Değişiklik kaydedilemedi: {e}")).unwrap_or_default().into());
            show(&ctx, &ui);
        }
    });
    sh.on_torbox_save({
        let (ctx, w) = (ctx.clone(), ui.as_weak());
        move |key| {
            let Some(ui) = w.upgrade() else { return };
            let sh = ui.global::<Shell>();
            if sh.get_torbox_busy() { return; }
            if key.trim().is_empty() {
                let r = ctx.remote.disconnect_torbox();
                changed(&ctx);
                show(&ctx, &ui);
                sh.set_torbox_text(r.err().unwrap_or_else(|| "Hesap kaldırıldı, anahtar silindi.".to_owned()).into());
                return;
            }
            sh.set_torbox_busy(true);
            sh.set_torbox_text("Anahtar TorBox'ta doğrulanıyor…".into());
            let (ctx, w, key) = (ctx.clone(), w.clone(), turkostream_sources::Secret::new(key.trim()));
            runtime().spawn(async move {
                let r = ctx.remote.connect_torbox(key.expose()).await;
                if r.is_ok() { changed(&ctx); }
                ui_do(&w, move |ui| {
                    show(&ctx, ui);
                    let sh = ui.global::<Shell>();
                    sh.set_torbox_busy(false);
                    if let Err(e) = r { sh.set_torbox_text(format!("Bağlanamadı: {e}").into()); }
                });
            });
        }
    });
    sh.on_torbox_check({
        let (ctx, w) = (ctx.clone(), ui.as_weak());
        move || {
            let Some(ui) = w.upgrade() else { return };
            let sh = ui.global::<Shell>();
            if sh.get_torbox_busy() || !ctx.remote.torbox_status().0 { return; }
            sh.set_torbox_busy(true);
            let (ctx, w) = (ctx.clone(), w.clone());
            runtime().spawn(async move {
                ctx.remote.check_account().await;
                ui_do(&w, move |ui| {
                    ui.global::<Shell>().set_torbox_busy(false);
                    show(&ctx, ui);
                });
            });
        }
    });
}
