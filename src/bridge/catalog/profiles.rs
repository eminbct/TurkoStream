//! Local profiles: who is watching. History, favourites and language choices are
//! kept per profile; plugins, addons and their keys belong to the device.
use super::{
    clear_home_rows, load_avatar, load_home, main_target, metadata, push_episodes, refresh_continue, refresh_history, refresh_library,
    AppState, Arc, ComponentHandle, Ctx, HashSet, History, HistorySender, Image, MainWindow, Model, ModelRc, MpvState, Rc, SharedString,
    Shell, VecModel, FAVS, POSTER_INDEX,
};
use crate::catalog::database::{DEFAULT_PROFILE, DEFAULT_PROFILE_NAME};
use crate::catalog::models::Profile;
use crate::error::LogErr;
use crate::services::settings::ProfileSettings;
use crate::ProfileItem;

/// More than anyone needs, and still one page of the picker.
const MOST: usize = 12;

fn rgb(hex: &str) -> u32 {
    hex.strip_prefix('#').and_then(|h| u32::from_str_radix(h, 16).ok()).unwrap_or(0x0071_57d9) & 0x00ff_ffff
}

fn hex(rgb: u32) -> String {
    format!("#{:06X}", rgb & 0x00ff_ffff)
}

const fn colour(rgb: u32) -> slint::Color {
    let [_, r, g, b] = rgb.to_be_bytes();
    slint::Color::from_rgb_u8(r, g, b)
}

fn initial(name: &str) -> SharedString {
    name.chars().next().unwrap_or('M').to_uppercase().to_string().into()
}

/// A name fit to show: one line, at most 40 characters.
fn clean(name: &str) -> String {
    name.trim().chars().filter(|c| !c.is_control()).take(40).collect()
}

/// Opens the profile used last, before anything of the catalogue is shown.
pub(super) fn start(ctx: &Ctx, app: &Arc<AppState>, ui: &MainWindow) {
    let (id, own) = app.with(|s, _| (s.active_profile_id.clone(), s.profile.clone())).unwrap_or_default();
    if id.is_empty() && own != ProfileSettings::default() {
        // The name and colour given before there were profiles to choose from.
        let rows = ctx.db.profiles().unwrap_or_default();
        if let Some(p) = rows.into_iter().find(|p| p.id == DEFAULT_PROFILE && p.name == DEFAULT_PROFILE_NAME) {
            ctx.db.save_profile(&Profile { name: own.name, avatar_color: hex(own.avatar_color), ..p }).log_err("name the default profile");
        }
    }
    match ctx.db.use_profile(&id) {
        Ok(p) => {
            metadata::kids::set(p.kids);
            adopt(app, &p);
            show(ui, app);
            list(ctx, ui);
        }
        Err(e) => tracing::warn!(error = %e, "profiles: the default profile could not be opened"),
    }
}

/// Makes `p` the profile the settings speak of.
fn adopt(app: &Arc<AppState>, p: &Profile) {
    let _ = app.with(|s, _| {
        s.use_profile(&p.id);
        s.profile.name.clone_from(&p.name);
        s.profile.avatar_color = rgb(&p.avatar_color);
    });
    crate::bridge::persist::save_debounced(app);
}

/// The round button at the top right.
pub(super) fn show(ui: &MainWindow, app: &Arc<AppState>) {
    let Ok(p) = app.with(|s, _| s.profile.clone()) else { return };
    let sh = ui.global::<Shell>();
    sh.set_profile_color(colour(p.avatar_color));
    sh.set_profile_initial(initial(&p.name));
    sh.set_profile_name(p.name.into());
    sh.set_avatar_error(false);
    if let Some(path) = p.avatar_path {
        load_avatar(ui.as_weak(), app.clone(), Some(path));
    } else {
        sh.set_has_avatar(false);
        sh.set_profile_image(Image::default());
    }
}

fn list(ctx: &Ctx, ui: &MainWindow) {
    let active = ctx.db.active_profile();
    let rows: Vec<ProfileItem> = ctx
        .db
        .profiles()
        .unwrap_or_default()
        .into_iter()
        .map(|p| ProfileItem {
            initial: initial(&p.name),
            color: colour(rgb(&p.avatar_color)),
            kids: p.kids,
            active: p.id == active,
            fixed: p.id == DEFAULT_PROFILE,
            name: p.name.into(),
            id: p.id.into(),
        })
        .collect();
    let sh = ui.global::<Shell>();
    sh.set_kids(metadata::kids::on());
    crate::bridge::party::on_profile(ui);
    sh.set_profiles_full(rows.len() >= MOST);
    sh.set_profiles(ModelRc::new(VecModel::from(rows)));
}

/// `p` is now in use: everything that shows a history or a favourite follows.
/// `favourites`: the media ids `p` likes.
pub(super) fn entered(ctx: &Arc<Ctx>, app: &Arc<AppState>, mpv: &MpvState, ui: &MainWindow, p: &Profile, favourites: HashSet<String>) {
    adopt(app, p);
    show(ui, app);
    let kids = metadata::kids::on() != p.kids;
    metadata::kids::set(p.kids);
    list(ctx, ui);
    FAVS.with(|f| *f.borrow_mut() = favourites);
    repaint_favourites(ctx, ui);
    // The languages of this profile, for the next file.
    crate::bridge::settings::push_settings(ui, app);
    crate::bridge::settings::apply_languages(app, mpv);
    refresh_library(ctx, ui);
    let sh = ui.global::<Shell>();
    if !ctx.st().detail.item.url.is_empty() {
        // The next episode opens where this profile left it.
        ctx.st().warm = None;
        refresh_history(ctx);
        let d = ctx.st().detail.clone();
        sh.set_d_play_label(main_target(&d).1.into());
        push_episodes(ui, &d, -1);
    }
    if kids {
        // Nothing of the other home page stays.
        ctx.st().hero_key = None;
        clear_home_rows(&sh);
        sh.set_home_state(1);
        sh.set_hero_show(false);
        sh.set_hero_pending(true);
        load_home(ctx, &ui.as_weak(), sh.get_home_recs());
        sh.set_ranked(ModelRc::default());
        sh.set_popular(ModelRc::default());
        sh.set_featured(ModelRc::default());
        sh.set_explore_tick(sh.get_explore_tick() + 1);
    } else {
        refresh_continue(ctx, &ui.as_weak());
    }
}

fn repaint_favourites(ctx: &Ctx, ui: &MainWindow) {
    let sh = ui.global::<Shell>();
    let likes = |key: i32| ctx.item(key).is_some_and(|it| FAVS.with(|f| f.borrow().contains(&it.url)));
    let rows: Vec<_> = POSTER_INDEX.with(|idx| idx.borrow().values().cloned().collect());
    for (weak, i, key) in rows {
        let Some(m) = weak.upgrade() else { continue };
        let Some(mut c) = m.row_data(i) else { continue };
        let on = likes(key);
        if c.key == key && c.fav != on {
            c.fav = on;
            m.set_row_data(i, c);
        }
    }
    sh.set_hero_fav(likes(sh.get_hero_key()));
    let url = ctx.st().detail.item.url.clone();
    sh.set_d_fav(FAVS.with(|f| f.borrow().contains(&url)));
}

/// Adds a profile (`id` empty) or changes one. Returns the id saved.
fn save(ctx: &Ctx, id: &str, name: &str, avatar_color: String, kids: bool) -> Result<String, &'static str> {
    let name = clean(name);
    if name.is_empty() {
        return Err("Profile bir ad verin");
    }
    let all = ctx.db.profiles().unwrap_or_default();
    if all.iter().any(|p| p.id != id && p.name.to_lowercase() == name.to_lowercase()) {
        return Err("Bu adda bir profil var");
    }
    let p = match all.iter().find(|p| p.id == id) {
        Some(old) => Profile { name, avatar_color, kids, ..old.clone() },
        None if all.len() >= MOST => return Err("En çok 12 profil olabilir"),
        None => {
            let now = chrono::Utc::now();
            Profile { id: format!("p{}", now.timestamp_millis()), name, avatar_color, kids, created_at: now.timestamp() }
        }
    };
    ctx.db.save_profile(&p).map_err(|_| "Profil kaydedilemedi")?;
    Ok(p.id)
}

pub(super) fn wire(ctx: &Arc<Ctx>, app: &Arc<AppState>, mpv: &Arc<MpvState>, ui: &MainWindow, history: &HistorySender) {
    let sh = ui.global::<Shell>();
    let switch = {
        let (app, mpv, history) = (app.clone(), mpv.clone(), history.clone());
        Rc::new(move |id: String| { let _ = history.send(History::Profile(id, app.clone(), mpv.clone())); })
    };
    sh.on_use_profile({
        let (ctx, switch) = (ctx.clone(), switch.clone());
        move |id| {
            if id != ctx.db.active_profile().as_str() {
                switch(id.into());
            }
        }
    });
    sh.on_save_profile({
        let (ctx, w, switch) = (ctx.clone(), ui.as_weak(), switch.clone());
        move |id, name, color, kids| {
            let Some(ui) = w.upgrade() else { return false };
            let new = id.is_empty();
            match save(&ctx, &id, &name, hex(color.as_argb_encoded()), kids) {
                Ok(id) => {
                    // A new profile is what its maker wants to use next; the one
                    // in use shows its new name, colour and home page.
                    if new || id == ctx.db.active_profile() {
                        switch(id);
                    } else {
                        list(&ctx, &ui);
                    }
                    true
                }
                Err(why) => {
                    ui.global::<Shell>().set_toast(why.into());
                    false
                }
            }
        }
    });
    sh.on_delete_profile({
        let (ctx, app, w) = (ctx.clone(), app.clone(), ui.as_weak());
        move |id| {
            let Some(ui) = w.upgrade() else { return };
            let active = id == ctx.db.active_profile().as_str();
            if ctx.db.delete_profile(&id).is_err() {
                ui.global::<Shell>().set_toast("Profil silinemedi".into());
                return;
            }
            if active {
                switch(DEFAULT_PROFILE.into());
            } else {
                list(&ctx, &ui);
            }
            let _ = app.with(|s, _| s.profile_prefs.remove(id.as_str()));
            crate::bridge::persist::save_debounced(&app);
        }
    });
    sh.on_choose_avatar({
        let (w, app) = (ui.as_weak(), app.clone());
        move || load_avatar(w.clone(), app.clone(), None)
    });
    sh.on_clear_avatar({
        let (w, app) = (ui.as_weak(), app.clone());
        move || {
            let _ = app.with(|s, _| s.profile.avatar_path = None);
            crate::bridge::persist::save_debounced(&app);
            if let Some(ui) = w.upgrade() { show(&ui, &app); }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colours_go_to_text_and_back() {
        assert_eq!(hex(0xff71_57d9), "#7157D9");
        assert_eq!(rgb("#7157D9"), 0x0071_57d9);
        assert_eq!(rgb("bozuk"), 0x0071_57d9);
    }

    #[test]
    fn profile_names_are_one_short_line() {
        assert_eq!(clean("  Ada\n\u{7}  "), "Ada");
        assert_eq!(clean(&"ş".repeat(60)).chars().count(), 40);
        assert_eq!(initial("ışık"), "I");
    }
}
