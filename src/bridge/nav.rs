//! Moving the focus with the arrow keys and a gamepad.
//!
//! Slint walks the focus in tree order with Tab only. Here the next item is
//! picked by where it lies on screen: every focus scope and text field in the
//! window (or in the layer marked by a `FocusTrap`) is a candidate, the closest
//! one in the pressed direction wins, and the lists around it scroll it in.
//! Nothing is watched or cached: the tree is walked once per key press.

use std::cell::RefCell;
use std::sync::Arc;
use std::time::Duration;

use i_slint_core::item_tree::{ItemRc, ItemWeak};
use i_slint_core::items::{AccessibleRole, Clip, Flickable, FocusReason, FocusScope, ScrollBehavior, TextInput};
use i_slint_core::window::WindowInner;
use slint::platform::{Key, WindowEvent};
use slint::winit_030::winit::keyboard::{Key as WinitKey, NamedKey};
use slint::{ComponentHandle, LogicalPosition};

use crate::services::gamepad::{Action, Dir};
use crate::state::MpvState;
use crate::{MainWindow, Nav, Shell, Ts};

/// Where an item lies in the window, in logical pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Area {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl Area {
    fn of(item: &ItemRc) -> Self {
        let g = item.geometry();
        let at = item.map_to_window(g.origin);
        Self { x: at.x, y: at.y, w: g.size.width, h: g.size.height }
    }

    fn meets(&self, o: &Self) -> bool {
        self.x < o.x + o.w && o.x < self.x + self.w && self.y < o.y + o.h && o.y < self.y + self.h
    }

    /// How far `to` lies ahead in `dir` and to the side of it, or `None` when it
    /// is not in that direction.
    fn towards(&self, to: &Self, dir: Dir) -> Option<f32> {
        // Along the movement, then across it: (start, length) of both.
        let (from, next, from_side, next_side) = match dir {
            Dir::Up | Dir::Down => ((self.y, self.h), (to.y, to.h), (self.x, self.w), (to.x, to.w)),
            Dir::Left | Dir::Right => ((self.x, self.w), (to.x, to.w), (self.y, self.h), (to.y, to.h)),
        };
        // Rings and pills overlap by a few pixels, so the middle decides too.
        let ahead = match dir {
            Dir::Down | Dir::Right => next.0 - (from.0 + from.1),
            Dir::Up | Dir::Left => from.0 - (next.0 + next.1),
        };
        let slack = from.1.min(next.1) / 2.0;
        if ahead < -slack {
            return None;
        }
        let gap = (next_side.0 - (from_side.0 + from_side.1)).max(from_side.0 - (next_side.0 + next_side.1));
        // Sideways stays on the same row.
        if matches!(dir, Dir::Left | Dir::Right) && gap > -4.0 {
            return None;
        }
        let middle = ((next_side.0 + next_side.1 / 2.0) - (from_side.0 + from_side.1 / 2.0)).abs();
        let start = (next_side.0 - from_side.0).abs();
        Some(middle.min(start).mul_add(0.1, gap.max(0.0).mul_add(2.0, ahead.max(0.0))))
    }
}

/// The closest of `areas` in the pressed direction.
fn closest(from: &Area, dir: Dir, areas: impl Iterator<Item = (usize, Area)>) -> Option<usize> {
    areas
        .filter_map(|(i, to)| from.towards(&to, dir).map(|cost| (i, cost)))
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(i, _)| i)
}

/// Something the focus can rest on.
struct Spot {
    item: ItemRc,
    area: Area,
    /// The clipping layers around it, outermost first, as indices in `Map::layers`.
    within: Vec<usize>,
}

/// A clipping element or a list that scrolls.
struct Layer {
    item: ItemRc,
    area: Area,
    scrolls: bool,
}

#[derive(Default)]
struct Map {
    window: Area,
    spots: Vec<Spot>,
    layers: Vec<Layer>,
    /// The element holding the topmost `FocusTrap`.
    trap: Option<ItemRc>,
}

impl Map {
    fn of(ui: &MainWindow) -> Option<Self> {
        let root = ItemRc::new_root(WindowInner::from_pub(ui.window()).try_component()?);
        let mut map = Self { window: Area::of(&root), ..Self::default() };
        map.walk(&root, &mut Vec::new());
        // Inside a trap nothing else in the window exists.
        if let Some(trap) = map.trap.take() {
            let mut inner = Self { window: map.window, ..Self::default() };
            inner.walk(&trap, &mut Vec::new());
            inner.trap = Some(trap);
            return Some(inner);
        }
        Some(map)
    }

    fn walk(&mut self, parent: &ItemRc, within: &mut Vec<usize>) {
        let mut next = parent.first_child();
        while let Some(item) = next {
            next = item.next_sibling();
            let depth = within.len();
            if let Some(clip) = item.downcast::<Clip>() {
                let clip = clip.as_pin_ref();
                if clip.clip() {
                    // `visible: false` clips everything away.
                    if clip.is_visibility_clip() {
                        continue;
                    }
                    self.enter(&item, false, within);
                }
            } else if item.downcast::<Flickable>().is_some() {
                self.enter(&item, true, within);
            } else if let Some(scope) = item.downcast::<FocusScope>() {
                let scope = scope.as_pin_ref();
                if scope.enabled() {
                    if scope.focus_on_tab_navigation() {
                        self.add(&item, within);
                    } else if !scope.focus_on_click() && item.geometry().size.width == 0.0 {
                        self.trap = Some(parent.clone());
                    }
                }
            } else if item.downcast::<TextInput>().is_some_and(|t| t.as_pin_ref().enabled()) {
                self.add(&item, within);
            }
            self.walk(&item, within);
            within.truncate(depth);
        }
    }

    fn enter(&mut self, item: &ItemRc, scrolls: bool, within: &mut Vec<usize>) {
        within.push(self.layers.len());
        self.layers.push(Layer { item: item.clone(), area: Area::of(item), scrolls });
    }

    fn add(&mut self, item: &ItemRc, within: &[usize]) {
        let area = Area::of(item);
        // The scopes that only catch shortcuts span the whole window.
        let whole = area.w >= self.window.w * 0.9 && area.h >= self.window.h * 0.9;
        if !whole && area.w > 1.0 && area.h > 1.0 {
            self.spots.push(Spot { item: item.clone(), area, within: within.to_vec() });
        }
    }

    /// Whether the spot can be seen, apart from what its first `known` layers hide.
    fn seen(&self, spot: &Spot, known: usize) -> bool {
        spot.within[known..].iter().all(|&l| self.layers[l].area.meets(&spot.area))
            && (known > 0 || self.window.meets(&spot.area))
    }

    fn focused(&self, ui: &MainWindow) -> Option<usize> {
        let item = focus_item(ui)?;
        self.spots.iter().position(|s| s.item == item)
    }

    /// The middle of the lowest row: play and pause in the control bar.
    fn bar(&self) -> Option<usize> {
        let centre = |i: usize| {
            let a = self.spots[i].area;
            (a.w.mul_add(0.5, a.x), a.h.mul_add(0.5, a.y))
        };
        let seen = || (0..self.spots.len()).filter(|&i| self.seen(&self.spots[i], 0));
        let lowest = seen().map(|i| centre(i).1).fold(f32::MIN, f32::max);
        let middle = self.window.w.mul_add(0.5, self.window.x);
        seen()
            .filter(|&i| lowest - centre(i).1 < 24.0)
            .min_by(|&a, &b| (centre(a).0 - middle).abs().total_cmp(&(centre(b).0 - middle).abs()))
    }

    /// Where to start when nothing has the focus: the top left item, below the
    /// title of a panel or the bar over the pages when there is one.
    fn first(&self, content_only: bool) -> Option<usize> {
        let top = self.trap.as_ref().map_or(68.0, |t| Area::of(t).y + 44.0);
        let pick = |below: f32| {
            (0..self.spots.len())
                .filter(|&i| self.spots[i].area.y >= below && self.seen(&self.spots[i], 0))
                .min_by(|&a, &b| {
                    let (a, b) = (self.spots[a].area, self.spots[b].area);
                    a.x.mul_add(0.2, a.y).total_cmp(&b.x.mul_add(0.2, b.y))
                })
        };
        pick(top).or_else(|| if content_only { None } else { pick(f32::MIN) })
    }
}

fn focus_item(ui: &MainWindow) -> Option<ItemRc> {
    let item = WindowInner::from_pub(ui.window()).focus_item.borrow().upgrade()?;
    Some(item)
}

fn popup_open(ui: &MainWindow) -> bool {
    !WindowInner::from_pub(ui.window()).active_popups().is_empty()
}

/// Something lies over the video and takes the arrows from the player.
fn overlay(ui: &MainWindow) -> bool {
    !ui.get_active_panel().is_empty() || ui.get_ctx_show() || ui.get_url_show() || ui.get_cp_show() || ui.global::<Shell>().get_party_show()
}

/// Without a focused item no key reaches the shortcuts either.
fn keep_focus(ui: &MainWindow) {
    if focus_item(ui).is_none() {
        ui.invoke_take_keys();
    }
}

thread_local! {
    /// The last focused item of each page, for coming back to it.
    static LAST: RefCell<Vec<(String, ItemWeak)>> = const { RefCell::new(Vec::new()) };
}

fn remember(ui: &MainWindow, map: &Map, spot: usize) {
    let page = ui.global::<Shell>().get_page().to_string();
    // Another title may lie behind the same page.
    if ui.get_has_file() || map.trap.is_some() || page == "detail" {
        return;
    }
    let item = map.spots[spot].item.downgrade();
    LAST.with_borrow_mut(|last| match last.iter_mut().find(|(p, _)| *p == page) {
        Some(entry) => entry.1 = item,
        None => last.push((page, item)),
    });
}

fn remembered(ui: &MainWindow, map: &Map) -> Option<usize> {
    if ui.get_has_file() || map.trap.is_some() {
        return None;
    }
    let page = ui.global::<Shell>().get_page();
    let item = LAST.with_borrow(|last| last.iter().find(|(p, _)| *p == page.as_str()).and_then(|(_, i)| i.upgrade()))?;
    map.spots.iter().position(|s| s.item == item)
}

fn focus(ui: &MainWindow, map: &Map, spot: usize) {
    ui.global::<Nav>().set_shown(true);
    remember(ui, map, spot);
    reveal(ui, map, spot);
    WindowInner::from_pub(ui.window()).set_focus_item(&map.spots[spot].item, true, FocusReason::TabNavigation);
}

fn motion(ui: &MainWindow) -> ScrollBehavior {
    if ui.global::<Ts>().get_effects_off() { ScrollBehavior::Instant } else { ScrollBehavior::Smooth }
}

/// How far a list has to move so that `item` lies inside `view` with room around it.
fn shift(item: (f32, f32), view: (f32, f32), before: f32, after: f32) -> f32 {
    let (start, end) = (item.0 - before, item.0 + item.1 + after);
    if start < view.0 || end - start > view.1 {
        start - view.0
    } else if end > view.0 + view.1 {
        end - (view.0 + view.1)
    } else {
        0.0
    }
}

/// Scrolls the lists around the spot, innermost first.
fn reveal(ui: &MainWindow, map: &Map, spot: usize) {
    let spot = &map.spots[spot];
    let mut area = spot.area;
    for layer in spot.within.iter().rev().map(|&l| &map.layers[l]).filter(|l| l.scrolls) {
        let Some(list) = layer.item.downcast::<Flickable>() else { continue };
        let list = list.as_pin_ref();
        let (x, y) = (list.content_x().get(), list.content_y().get());
        let (w, h) = (list.content_width().get(), list.content_height().get());
        // The bar over the pages covers their top.
        let above = if map.trap.is_none() && !ui.get_has_file() && layer.area.y < 60.0 { 84.0 - layer.area.y } else { 16.0 };
        let dy = shift((area.y, area.h), (layer.area.y, layer.area.h), above, 24.0);
        let dx = shift((area.x, area.w), (layer.area.x, layer.area.w), 24.0, 24.0);
        let to_x = (-x + dx).clamp(0.0, (w - layer.area.w).max(0.0));
        let to_y = (-y + dy).clamp(0.0, (h - layer.area.h).max(0.0));
        area.x -= to_x + x;
        area.y -= to_y + y;
        if (to_x + x).abs() > 0.5 || (to_y + y).abs() > 0.5 {
            list.scroll_to(&layer.item, LogicalPosition::new(to_x, to_y), motion(ui));
        }
    }
}

/// Moves the list by most of its height when it holds more in that direction.
fn scroll(layer: &Layer, dir: Dir) -> bool {
    let Some(list) = layer.item.downcast::<Flickable>() else { return false };
    let list = list.as_pin_ref();
    let (x, y) = (-list.content_x().get(), -list.content_y().get());
    let (room_x, room_y) = (
        (list.content_width().get() - layer.area.w).max(0.0),
        (list.content_height().get() - layer.area.h).max(0.0),
    );
    let (to_x, to_y) = match dir {
        Dir::Up => (x, layer.area.h.mul_add(-0.7, y).max(0.0)),
        Dir::Down => (x, layer.area.h.mul_add(0.7, y).min(room_y)),
        Dir::Left => (layer.area.w.mul_add(-0.7, x).max(0.0), y),
        Dir::Right => (layer.area.w.mul_add(0.7, x).min(room_x), y),
    };
    if (to_x - x).abs() < 1.0 && (to_y - y).abs() < 1.0 {
        return false;
    }
    // At once: rows of a long list exist only where the list is.
    list.scroll_to(&layer.item, LogicalPosition::new(to_x, to_y), ScrollBehavior::Instant);
    true
}

/// The next spot from `from`, looking first in the innermost list around it.
/// `Err(true)` when a list scrolled instead.
fn look(map: &Map, from: usize, dir: Dir) -> Result<usize, bool> {
    let here = &map.spots[from];
    for known in (0..=here.within.len()).rev() {
        let around = &here.within[..known];
        let areas = map.spots.iter().enumerate().filter(|(i, s)| {
            *i != from && s.within.starts_with(around) && map.seen(s, known)
        });
        if let Some(next) = closest(&here.area, dir, areas.map(|(i, s)| (i, s.area))) {
            return Ok(next);
        }
        if let Some(layer) = around.last().map(|&l| &map.layers[l]).filter(|l| l.scrolls) {
            if scroll(layer, dir) {
                return Err(true);
            }
        }
    }
    Err(false)
}

/// One step with an arrow key or the pad. `false` leaves the key to whatever has
/// the focus: the player's shortcuts, a popup, a slider or the text cursor.
fn step(ui: &MainWindow, dir: Dir, pad: bool) -> bool {
    if popup_open(ui) || ui.get_closing() || ui.global::<Shell>().get_p_prep() {
        return false;
    }
    let playing = ui.get_has_file();
    let sideways = matches!(dir, Dir::Left | Dir::Right);
    if playing && !overlay(ui) {
        let hidden = !ui.get_controls_visible();
        ui.invoke_wake_controls();
        if hidden && pad && !sideways {
            // The bar has to be on screen before anything in it can take the focus.
            let ui = ui.as_weak();
            slint::Timer::single_shot(Duration::from_millis(60), move || {
                if let Some(ui) = ui.upgrade().filter(|ui| ui.get_has_file() && ui.get_controls_visible() && !overlay(ui)) {
                    step(&ui, dir, true);
                }
            });
            return true;
        }
    }
    let Some(map) = Map::of(ui) else { return false };
    let Some(from) = map.focused(ui) else {
        if playing && !overlay(ui) {
            // Seeking and volume stay on the arrows; the pad reaches the bar with up and down.
            return match map.bar() {
                Some(spot) if pad && !sideways => {
                    focus(ui, &map, spot);
                    true
                }
                _ => false,
            };
        }
        // The home page turns its slides with left and right.
        if sideways && !playing && map.trap.is_none() && ui.global::<Shell>().get_page() == "home" {
            return false;
        }
        if let Some(spot) = remembered(ui, &map).or_else(|| map.first(false)) {
            focus(ui, &map, spot);
        }
        return true;
    };
    let item = &map.spots[from].item;
    if sideways && keeps_sideways(item, dir) {
        return false;
    }
    match look(&map, from, dir) {
        Ok(next) => focus(ui, &map, next),
        Err(true) => {
            ui.global::<Nav>().set_shown(true);
            // The rows that came into view are laid out by now.
            let ui = ui.as_weak();
            slint::Timer::single_shot(Duration::from_millis(16), move || {
                let Some(ui) = ui.upgrade() else { return };
                let Some(map) = Map::of(&ui) else { return };
                if let Some(Ok(next)) = map.focused(&ui).map(|from| look_near(&map, from, dir)) {
                    focus(&ui, &map, next);
                }
            });
        }
        Err(false) => ui.global::<Nav>().set_shown(true),
    }
    true
}

/// `look` without scrolling any further.
fn look_near(map: &Map, from: usize, dir: Dir) -> Result<usize, ()> {
    let here = &map.spots[from];
    (1..=here.within.len())
        .rev()
        .find_map(|known| {
            let areas = map.spots.iter().enumerate().filter(|(i, s)| {
                *i != from && s.within.starts_with(&here.within[..known]) && map.seen(s, known)
            });
            closest(&here.area, dir, areas.map(|(i, s)| (i, s.area)))
        })
        .ok_or(())
}

/// Left and right belong to a slider, and to a text field until its cursor is at the edge.
fn keeps_sideways(item: &ItemRc, dir: Dir) -> bool {
    if let Some(text) = item.downcast::<TextInput>() {
        let text = text.as_pin_ref();
        let at = usize::try_from(text.cursor_position_byte_offset()).unwrap_or(0);
        return if dir == Dir::Left { at > 0 } else { at < text.text().len() };
    }
    let parent = item.parent_item(i_slint_core::item_tree::ParentItemTraversalMode::StopAtPopups);
    [Some(item.clone()), parent].into_iter().flatten().any(|i| i.accessible_role() == AccessibleRole::Slider)
}

/// After a page or a panel opened with the ring showing, the focus goes into it.
fn settle(ui: &MainWindow) {
    if !ui.global::<Nav>().get_shown() {
        return;
    }
    for wait in [180, 900] {
        let ui = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(wait), move || {
            let Some(ui) = ui.upgrade() else { return };
            if !ui.global::<Nav>().get_shown() || popup_open(&ui) || (ui.get_has_file() && !overlay(&ui)) {
                return;
            }
            let Some(map) = Map::of(&ui) else { return };
            if map.focused(&ui).is_none() {
                if let Some(spot) = remembered(&ui, &map).or_else(|| map.first(true)) {
                    focus(&ui, &map, spot);
                }
            }
        });
    }
}

/// Escape: out of the control bar, or back to the scope that closes the panel.
fn leave(ui: &MainWindow) -> bool {
    settle(ui);
    if !ui.get_has_file() {
        keep_focus(ui);
        return false;
    }
    let inside = !overlay(ui) && Map::of(ui).is_some_and(|m| m.focused(ui).is_some());
    ui.invoke_take_keys();
    inside
}

/// A key press before Slint sees it. `true` when it moved the focus.
pub(crate) fn key(ui: &MainWindow, key: &WinitKey, plain: bool) -> bool {
    if !ui.get_rebinding_action().is_empty() {
        ui.invoke_take_keys();
        return false;
    }
    let dir = match key {
        WinitKey::Named(NamedKey::ArrowUp) => Dir::Up,
        WinitKey::Named(NamedKey::ArrowDown) => Dir::Down,
        WinitKey::Named(NamedKey::ArrowLeft) => Dir::Left,
        WinitKey::Named(NamedKey::ArrowRight) => Dir::Right,
        WinitKey::Named(NamedKey::Escape) if !popup_open(ui) => return leave(ui),
        WinitKey::Named(NamedKey::Tab) => {
            ui.global::<Nav>().set_shown(true);
            // The arrows seek during playback, so Tab is the keyboard's way into the bar.
            let outside = ui.get_has_file() && !popup_open(ui) && !overlay(ui) && Map::of(ui).is_some_and(|m| m.focused(ui).is_none());
            if outside {
                return step(ui, Dir::Down, true);
            }
            keep_focus(ui);
            return false;
        }
        WinitKey::Named(NamedKey::Enter) => {
            keep_focus(ui);
            settle(ui);
            return false;
        }
        // A letter on a focused button is still the player's shortcut.
        WinitKey::Character(_) if ui.get_has_file() => {
            if focus_item(ui).is_none_or(|i| i.downcast::<TextInput>().is_none()) {
                ui.invoke_take_keys();
            }
            return false;
        }
        _ => {
            keep_focus(ui);
            return false;
        }
    };
    if !plain {
        keep_focus(ui);
        return false;
    }
    let taken = step(ui, dir, false);
    if !taken {
        keep_focus(ui);
    }
    taken
}

/// Sends a key through the window as if it was typed.
fn press(ui: &MainWindow, key: Key) {
    let text: slint::SharedString = key.into();
    for event in [WindowEvent::KeyPressed { text: text.clone() }, WindowEvent::KeyReleased { text }] {
        if let Err(e) = ui.window().dispatch_event_with_result(event) {
            tracing::debug!("gamepad: key not delivered: {e}");
        }
    }
}

/// What a gamepad button does on the surface that is showing.
pub(crate) fn pad(ui: &MainWindow, action: Action, mpv: &Arc<MpvState>) {
    // Only the way out while the links of a title are being fetched.
    if ui.global::<Shell>().get_p_prep() {
        if action == Action::Back {
            press(ui, Key::Escape);
        }
        return;
    }
    let playing = ui.get_has_file();
    match action {
        Action::Move(dir) => {
            if !step(ui, dir, true) {
                keep_focus(ui);
                press(ui, match dir {
                    Dir::Up => Key::UpArrow,
                    Dir::Down => Key::DownArrow,
                    Dir::Left => Key::LeftArrow,
                    Dir::Right => Key::RightArrow,
                });
            }
        }
        Action::Select => {
            if popup_open(ui) {
                press(ui, Key::Return);
            } else if let Some(map) = Map::of(ui) {
                if map.focused(ui).is_some() {
                    ui.global::<Nav>().set_shown(true);
                    press(ui, Key::Return);
                    settle(ui);
                } else if playing && !overlay(ui) {
                    if !super::smartskip::primary(ui, mpv) {
                        ui.invoke_toggle_pause();
                    }
                } else if let Some(spot) = remembered(ui, &map).or_else(|| map.first(false)) {
                    focus(ui, &map, spot);
                }
            }
        }
        Action::Back => {
            ui.global::<Nav>().set_shown(true);
            if popup_open(ui) {
                press(ui, Key::Escape);
            } else if !leave(ui) {
                if playing && !overlay(ui) {
                    ui.global::<Shell>().invoke_player_back();
                } else {
                    press(ui, Key::Escape);
                }
            }
        }
        Action::Previous | Action::Next => {
            let forward = action == Action::Next;
            if playing {
                if let Ok(mpv) = mpv.get() {
                    super::playback::seek_by(ui, mpv, if forward { 10.0 } else { -10.0 });
                }
            } else {
                ui.global::<Nav>().set_shown(true);
                ui.invoke_step_tab(if forward { 1 } else { -1 });
                settle(ui);
            }
        }
        Action::Panel => {
            if playing {
                ui.global::<Nav>().set_shown(true);
                ui.invoke_wake_controls();
                ui.invoke_toggle_panel("sub".into());
                settle(ui);
            }
        }
        Action::Search => {
            ui.global::<Nav>().set_shown(true);
            super::keys::open_search(ui);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(x: f32, y: f32, w: f32, h: f32) -> Area {
        Area { x, y, w, h }
    }

    fn next(from: Area, dir: Dir, all: &[Area]) -> Option<usize> {
        closest(&from, dir, all.iter().copied().enumerate())
    }

    #[test]
    fn a_shelf_moves_to_its_neighbour_and_the_row_below() {
        let card = at(200.0, 300.0, 170.0, 300.0);
        let all = [
            at(12.0, 300.0, 170.0, 300.0),
            at(388.0, 300.0, 170.0, 300.0),
            at(576.0, 300.0, 170.0, 300.0),
            at(210.0, 700.0, 170.0, 300.0),
            at(1200.0, 620.0, 90.0, 30.0),
        ];
        assert_eq!(next(card, Dir::Left, &all), Some(0));
        assert_eq!(next(card, Dir::Right, &all), Some(1));
        assert_eq!(next(card, Dir::Down, &all), Some(3), "a small button far to the side does not win");
        assert_eq!(next(card, Dir::Up, &all), None);
    }

    #[test]
    fn sideways_never_leaves_the_row() {
        let button = at(100.0, 100.0, 80.0, 40.0);
        let all = [at(300.0, 200.0, 80.0, 40.0), at(20.0, 0.0, 60.0, 40.0)];
        assert_eq!(next(button, Dir::Right, &all), None);
        assert_eq!(next(button, Dir::Left, &all), None);
        assert_eq!(next(button, Dir::Down, &all), Some(0));
        assert_eq!(next(button, Dir::Up, &all), Some(1));
    }

    #[test]
    fn a_list_moves_only_as_far_as_the_item_needs() {
        // Inside with room: stays.
        assert_eq!(shift((300.0, 100.0), (0.0, 800.0), 84.0, 24.0), 0.0);
        // Under the bar at the top, then past the bottom.
        assert_eq!(shift((40.0, 100.0), (0.0, 800.0), 84.0, 24.0), -44.0);
        assert_eq!(shift((750.0, 100.0), (0.0, 800.0), 84.0, 24.0), 74.0);
        // Taller than the view: its top is what shows.
        assert_eq!(shift((500.0, 900.0), (0.0, 800.0), 84.0, 24.0), 416.0);
    }
}
