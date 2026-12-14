//! Native Liquid Glass lenses for the interactive controls (seek/settings
//! slider, switch knob, segmented tabs), using the `controls/glass/runtime.ts`
//! shader and analytic springs of `bilalgursen/liquid-glass` (commit
//! `240f035`, MIT) on Slint's OpenGL rendering thread.
//!
//! Each lens refracts the control's own geometry (track / tab well, rasterized
//! at the control's real size), and only the instance being touched shows it.
//! Static surfaces (sidebar, search, dock, menus, toasts, buttons) are vector
//! glass in Slint: Slint cannot hand us what it drew beneath an element, so a
//! shader there could only bend a stand-in image, not the real page content.
//!
//! Cost model:
//! - Zero ticks, zero GL passes, and zero redraws at rest; no readback.
//! - `reduce-motion` snaps all springs to targets in 0 frames.
//! - `low-effects` skips all GL passes and releases the lens textures.
//! - Fullscreen `overlay-idle` MPO bypass suspends all glass rendering.

pub mod gl;
pub mod physics;
pub mod shaders;

use std::cell::RefCell;
use std::time::Instant;

use slint::{ComponentHandle, Image, RenderingState, Weak};

use crate::{GlassState, MainWindow, Ts};
use gl::{rasterize_tabs_well_bottom_up, rasterize_track_bottom_up, ControlDrawParams, LiquidGlassGl};
use physics::{
    pressed_lens, quantize_light_aim, saturate, scale_optics, springs, step_spring, Spring,
    DESIGN_HEIGHT, SLIDER_LENS_H, SLIDER_LENS_W, SLIDER_OPTICS, SLIDER_PRESS_LEAD, SLIDER_REST_H,
    SLIDER_REST_W, SLIDER_TRACK_UNITS, SWITCH_KNOB_H, SWITCH_KNOB_W, SWITCH_LENS_SCALE,
    SWITCH_TRACK_H, SWITCH_TRACK_W, TABS_TRAVEL_H, TABS_TRAVEL_W,
};

struct SliderSim {
    value: Spring,
    press: Spring,
    stretch: f32,
    target: f32,
    pressed: bool,
    width_px: f32,
    dirty: bool,
}

impl Default for SliderSim {
    fn default() -> Self {
        Self {
            value: Spring::new(0.0),
            press: Spring::new(0.0),
            stretch: 0.0,
            target: 0.0,
            pressed: false,
            width_px: 360.0,
            dirty: false,
        }
    }
}

struct SwitchSim {
    pos: Spring,
    press: Spring,
    on: bool,
    pressed: bool,
    dirty: bool,
}

impl Default for SwitchSim {
    fn default() -> Self {
        Self {
            pos: Spring::new(0.0),
            press: Spring::new(0.0),
            on: false,
            pressed: false,
            dirty: false,
        }
    }
}

struct TabsSim {
    pos: Spring,
    travel: Spring,
    index: usize,
    count: usize,
    width_px: f32,
    dirty: bool,
}

impl Default for TabsSim {
    fn default() -> Self {
        Self {
            pos: Spring::new(0.0),
            travel: Spring::new(0.0),
            index: 0,
            count: 2,
            width_px: 220.0,
            dirty: true,
        }
    }
}

struct Controller {
    gl: Option<LiquidGlassGl>,
    ui: Option<Weak<MainWindow>>,
    last_tick: Option<Instant>,
    dark: bool,
    low_effects: bool,
    reduce_motion: bool,
    overlay_bypass: bool,
    cursor_aim: i32,
    light_dir: [f32; 2],
    light_mix: f32,
    release_pending: bool,
    slider: SliderSim,
    switch_sim: SwitchSim,
    tabs: TabsSim,
    scratch_buf: Vec<u8>,
}

impl Default for Controller {
    fn default() -> Self {
        Self {
            gl: None,
            ui: None,
            last_tick: None,
            dark: true,
            low_effects: false,
            reduce_motion: false,
            overlay_bypass: false,
            cursor_aim: -180,
            light_dir: [0.0, -1.0],
            light_mix: 0.0,
            release_pending: false,
            slider: SliderSim::default(),
            switch_sim: SwitchSim::default(),
            tabs: TabsSim::default(),
            scratch_buf: Vec::new(),
        }
    }
}

thread_local! {
    static CTRL: RefCell<Controller> = RefCell::new(Controller::default());
}

fn wake_springs() {
    CTRL.with(|cell| {
        let mut c = cell.borrow_mut();
        if c.last_tick.is_none() {
            c.last_tick = Some(Instant::now());
            if let Some(ui) = c.ui.as_ref().and_then(Weak::upgrade) {
                ui.window().request_redraw();
            }
        }
    });
}

impl Controller {
    // One step per rendered frame. Dirty textures can outlive motion (e.g. GL
    // unavailable or bypassed) and must never keep the frame loop alive.
    fn advance(&mut self, now: Instant) {
        let Some(previous) = self.last_tick else { return };
        let dt = (now - previous).as_secs_f32().min(1.0 / 30.0);
        let c = self;
        let reduced = c.reduce_motion || c.low_effects;
        let mut moving = false;

        // 1. Seek Slider drag-to-lens spring (RangeSlider.tsx exact physics)
        let press_target = if c.slider.pressed { 1.0 } else { 0.0 };
        let slider_target = c.slider.target;
        if reduced {
            c.slider.value.snap(slider_target);
            c.slider.press.snap(press_target);
            c.slider.stretch = 0.0;
        } else {
            let m_val = step_spring(
                &mut c.slider.value,
                slider_target,
                physics::SpringParams { omega: 30.0, zeta: 1.0 },
                dt,
            );
            let unit = (12.0 / SLIDER_TRACK_UNITS).max(0.1);
            let length = (c.slider.width_px / unit).max(1.0);
            let speed = c.slider.value.v * length;
            let target_stretch = (speed * 3e-5 * 3.0).clamp(-0.04, 0.04);
            c.slider.stretch += (target_stretch - c.slider.stretch) * (dt * 18.0).min(1.0);
            let m_press = step_spring(&mut c.slider.press, press_target, springs::PRESS, dt);
            if m_val || m_press || c.slider.stretch.abs() > 1e-4 {
                c.slider.dirty = true;
                moving = true;
            }
        }

        // 2. Switch knob-to-lens spring (Switch.tsx exact physics)
        let sw_target = if c.switch_sim.on { 1.0 } else { 0.0 };
        let sw_pressed = c.switch_sim.pressed;
        if reduced {
            c.switch_sim.pos.snap(sw_target);
            c.switch_sim.press.snap(if sw_pressed { 1.0 } else { 0.0 });
        } else {
            let travelling = (c.switch_sim.pos.x - sw_target).abs() > 0.08;
            let m_pos = step_spring(&mut c.switch_sim.pos, sw_target, springs::SWITCH_KNOB, dt);
            let m_press = step_spring(
                &mut c.switch_sim.press,
                if sw_pressed || travelling { 1.0 } else { 0.0 },
                springs::PRESS,
                dt,
            );
            if m_pos || m_press {
                c.switch_sim.dirty = true;
                moving = true;
            }
        }

        // 3. Tabs sliding glass lens spring (GlassLens.tsx exact physics)
        let tab_target = c.tabs.index as f32;
        if reduced {
            c.tabs.pos.snap(tab_target);
            c.tabs.travel.snap(0.0);
        } else {
            let m_pos = step_spring(&mut c.tabs.pos, tab_target, springs::SLIDE, dt);
            let travel_target = if (c.tabs.pos.x - tab_target).abs() > 0.03 { 1.0 } else { 0.0 };
            let m_tr = step_spring(&mut c.tabs.travel, travel_target, springs::PRESS, dt);
            if m_pos || m_tr {
                c.tabs.dirty = true;
                moving = true;
            }
        }

        c.last_tick = moving.then_some(now);

        // Push lightweight spring scalars to Slint `GlassState`
        if let Some(ui) = c.ui.as_ref().and_then(|w| w.upgrade()) {
            let gs = ui.global::<GlassState>();
            gs.set_slider_press(c.slider.press.x);
            gs.set_slider_val(c.slider.value.x);
            gs.set_tabs_pos(c.tabs.pos.x);
            gs.set_tabs_travel(c.tabs.travel.x);
            gs.set_switch_pos(c.switch_sim.pos.x);
            gs.set_switch_press(c.switch_sim.press.x);
        }
    }
}

/// Wire Slint `GlassState` callbacks into the native Liquid Glass spring & GL engine.
pub fn wire(ui: &MainWindow) {
    let ts = ui.global::<Ts>();
    let dark = ts.get_dark();
    let low_effects = ts.get_low_effects();
    let reduce_motion = ts.get_reduce_motion();

    CTRL.with(|cell| {
        let mut c = cell.borrow_mut();
        c.ui = Some(ui.as_weak());
        c.dark = dark;
        c.low_effects = low_effects;
        c.reduce_motion = reduce_motion;
    });
    crate::win::set_reduce_motion(low_effects || reduce_motion);

    let gs = ui.global::<GlassState>();

    gs.on_slider_input(|frac, pressed, width_px| {
        CTRL.with(|cell| {
            let mut c = cell.borrow_mut();
            c.slider.target = saturate(frac);
            c.slider.pressed = pressed;
            if width_px > 20.0 {
                c.slider.width_px = width_px;
            }
            c.slider.dirty = true;
        });
        wake_springs();
    });

    gs.on_switch_input(|on, pressed| {
        CTRL.with(|cell| {
            let mut c = cell.borrow_mut();
            c.switch_sim.on = on;
            c.switch_sim.pressed = pressed;
            c.switch_sim.dirty = true;
        });
        wake_springs();
    });

    gs.on_tabs_select(|idx, count, width_px| {
        CTRL.with(|cell| {
            let mut c = cell.borrow_mut();
            c.tabs.index = idx.max(0) as usize;
            c.tabs.count = count.max(2) as usize;
            if width_px > 40.0 {
                c.tabs.width_px = width_px;
            }
            c.tabs.dirty = true;
        });
        wake_springs();
    });

    gs.on_pointer_move(|dx, dy| {
        CTRL.with(|cell| {
            let mut c = cell.borrow_mut();
            if c.low_effects || c.overlay_bypass {
                return;
            }
            let (aim, dir) = quantize_light_aim(dx, dy, c.cursor_aim);
            if aim != c.cursor_aim || c.light_mix < 0.99 {
                c.cursor_aim = aim;
                c.light_dir = dir;
                c.light_mix = 1.0;
            }
        });
    });
}

/// Notify glass controller of theme / accessibility / mode changes.
pub fn sync_environment(dark: bool, low_effects: bool, reduce_motion: bool, overlay_bypass: bool) {
    crate::win::set_reduce_motion(low_effects || reduce_motion);
    let mut should_wake = false;
    CTRL.with(|cell| {
        let mut c = cell.borrow_mut();
        if c.dark != dark {
            c.dark = dark;
            c.tabs.dirty = true;
            c.switch_sim.dirty = true;
            should_wake = true;
        }
        if c.low_effects != low_effects {
            c.low_effects = low_effects;
            c.release_pending |= low_effects;
            should_wake = true;
        }
        if c.reduce_motion != reduce_motion {
            c.reduce_motion = reduce_motion;
            should_wake |= c.last_tick.is_some();
        }
        c.overlay_bypass = overlay_bypass;
    });
    if should_wake {
        wake_springs();
    }
}

/// Called from Slint's `Window::set_rendering_notifier` on every GL lifecycle event.
pub fn on_rendering_state(
    state: &RenderingState,
    graphics_api: &slint::GraphicsAPI<'_>,
    ui_weak: &Weak<MainWindow>,
) {
    match state {
        RenderingState::RenderingSetup => {
            if let slint::GraphicsAPI::NativeOpenGL { get_proc_address } = graphics_api {
                match unsafe { LiquidGlassGl::new(|name| get_proc_address(name)) } {
                    Ok(engine) => {
                        CTRL.with(|cell| {
                            let mut c = cell.borrow_mut();
                            c.gl = Some(engine);
                            c.tabs.dirty = true;
                            c.switch_sim.dirty = true;
                        });
                        if let Some(ui) = ui_weak.upgrade() {
                            ui.global::<GlassState>().set_gl_ready(true);
                        }
                        tracing::info!("native Liquid Glass GLSL engine initialized");
                        wake_springs();
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "native Liquid Glass GL init failed; falling back to flat glass");
                    }
                }
            }
        }
        RenderingState::BeforeRendering => {
            let Some(ui) = ui_weak.upgrade() else { return };
            let dpr = ui.window().scale_factor().clamp(1.0, 2.0);
            let ts = ui.global::<Ts>();
            let dark = ts.get_dark();
            let low = ts.get_low_effects();

            CTRL.with(|cell| {
                let mut c = cell.borrow_mut();
                c.advance(Instant::now());
                if c.dark != dark {
                    c.dark = dark;
                    c.tabs.dirty = true;
                    c.switch_sim.dirty = true;
                }
                c.low_effects = low;
                // Nothing to draw: leave the GL context untouched this frame.
                let busy = c.release_pending || low || c.slider.dirty || c.switch_sim.dirty || c.tabs.dirty;
                if !busy {
                    if let Some(g) = c.gl.as_mut() {
                        g.sweep_graveyard();
                    }
                    return;
                }

                let Some(mut gl_engine) = c.gl.take() else { return };
                gl_engine.sweep_graveyard();

                let gs = ui.global::<GlassState>();

                if c.release_pending || low {
                    if c.release_pending {
                        c.release_pending = false;
                        // Clear Slint references BEFORE queueing deletion so femtovg never samples freed IDs.
                        gs.set_tabs_tex(Image::default());
                        gs.set_slider_tex(Image::default());
                        gs.set_switch_tex(Image::default());
                        gl_engine.release_targets();
                    }
                    if low {
                        c.slider.dirty = false;
                        c.switch_sim.dirty = false;
                        c.tabs.dirty = false;
                        c.gl = Some(gl_engine);
                        return;
                    }
                }

                // Skip all GL passes while fullscreen MPO bypass is active.
                if c.overlay_bypass {
                    c.gl = Some(gl_engine);
                    return;
                }

                let surface = if dark { [0.055, 0.059, 0.067] } else { [0.957, 0.953, 0.941] };
                let accent = if dark { [0.91, 0.49, 0.29] } else { [0.76, 0.31, 0.12] };

                // --- 1. Tabs sliding clear glass lens (`controls/glass/runtime.ts` + `glass-lens.tsx`) ---
                if c.tabs.dirty {
                    c.tabs.dirty = false;
                    let tw = ((c.tabs.width_px.clamp(140.0, 520.0) * dpr).round() as u32).max(140);
                    let th = (44.0 * dpr).round() as u32;
                    let pad = 4.0 * dpr;
                    let well = if dark { [1.0, 1.0, 1.0, 0.08] } else { [0.0, 0.0, 0.0, 0.055] };
                    let tick = if dark { [1.0, 1.0, 1.0, 0.18] } else { [0.0, 0.0, 0.0, 0.14] };
                    let tabs_count = c.tabs.count;
                    rasterize_tabs_well_bottom_up(
                        &mut c.scratch_buf,
                        tw,
                        th,
                        pad,
                        tabs_count,
                        well,
                        tick,
                    );
                    let unit = (32.0 / 80.0) * 1.0; // OPTION_UNITS = 80
                    let count = c.tabs.count.max(1) as f32;
                    let inner_w_css = (c.tabs.width_px - 8.0).max(40.0);
                    let item_w = inner_w_css / count;
                    let travel = saturate(c.tabs.travel.x);
                    let optics = scale_optics(SLIDER_OPTICS, (80.0 * 1.35) / DESIGN_HEIGHT);
                    let rest_w_u = item_w / unit;
                    let rest_h_u = 30.0 / unit;
                    let lens = pressed_lens(
                        travel,
                        (rest_w_u, rest_h_u),
                        (rest_w_u * (1.0 + TABS_TRAVEL_W), rest_h_u * (1.0 + TABS_TRAVEL_H)),
                        0.85,
                        optics,
                    );
                    let cx_css = 4.0 + (c.tabs.pos.x + 0.5) * item_w;
                    let cy_css = 22.0;
                    if let Some(img) = gl_engine.render_control(
                        "tabs",
                        &ControlDrawParams {
                            width: tw,
                            height: th,
                            unit,
                            dpr,
                            center: [cx_css / unit, cy_css / unit],
                            stretch: [1.0, 1.0],
                            half: [lens.hx, lens.hy],
                            radius: lens.radius,
                            bevel: lens.bevel,
                            refract: lens.refract,
                            shift: [0.0, 0.0],
                            mag: 0.08 * travel,
                            disp: lens.disp,
                            blur_c: lens.blur_center,
                            blur_e: lens.blur_edge,
                            surface,
                            top_refl: lens.top_refl,
                            frost_center: if dark { [0.22, 0.23, 0.26] } else { [1.0, 1.0, 1.0] },
                            frost_edge: if dark { [0.16, 0.17, 0.20] } else { [0.92, 0.93, 0.95] },
                            frost: lens.frost,
                            inner: lens.inner,
                            light_dir: c.light_dir,
                            light_mix: c.light_mix,
                            rim: lens.rim,
                            caustic: lens.caustic,
                            pointer_light: [0.0; 4],
                            lens_on: 1.0,
                            fg_hide: 0.0,
                            sh_soft: lens.shadow_softness,
                            sh_off: lens.shadow_offset,
                            sh_op: lens.shadow_opacity,
                        },
                        &c.scratch_buf,
                    ) {
                        gs.set_tabs_tex(img);
                    }
                }

                // --- 2. Interactive Slider real GLSL glass lens (`RangeSlider.tsx` verbatim!) ---
                if c.slider.dirty && (c.slider.pressed || c.slider.press.x > 0.005) {
                    c.slider.dirty = false;
                    // The seek bar is ~1700 px wide at 1080p: a 900 px cap (and a 1200 px
                    // texture) stretched the lens sideways into a blurred oval. Draw at
                    // the real width; one 54 px-high strip stays small.
                    let css_w = c.slider.width_px.clamp(180.0, 3840.0);
                    let unit = 8.0 / SLIDER_TRACK_UNITS; // `sm` track height = 8px (0.25 px/unit)
                    let margin_x = 40.0 * unit;
                    let total_w_css = css_w + 2.0 * margin_x;
                    let total_h_css = 54.0;
                    let tw = (total_w_css * dpr).round().min(4096.0) as u32;
                    let th = (total_h_css * dpr).round() as u32;
                    let scale_x = (tw as f32) / total_w_css;
                    let scale_y = (th as f32) / total_h_css;
                    let track_x_px = margin_x * scale_x;
                    let track_len_px = css_w * scale_x;
                    let fill_end_px = track_x_px + saturate(c.slider.value.x) * track_len_px;
                    let track_cy_px = total_h_css * 0.5 * scale_y;
                    let track_h_px = 5.0 * scale_y;
                    rasterize_track_bottom_up(
                        &mut c.scratch_buf,
                        tw,
                        th,
                        track_x_px,
                        track_cy_px,
                        track_len_px,
                        track_h_px,
                        fill_end_px,
                        1.0,
                        [1.0, 1.0, 1.0, 0.24],
                        [accent[0], accent[1], accent[2], 1.0],
                    );

                    let lens = pressed_lens(
                        c.slider.press.x,
                        (SLIDER_REST_W, SLIDER_REST_H),
                        (SLIDER_LENS_W, SLIDER_LENS_H),
                        1.0,
                        SLIDER_OPTICS,
                    );
                    let pc = saturate(c.slider.press.x);
                    let length_u = css_w / unit;
                    let inset = lens.hx * (1.0 - 0.44 * pc);
                    let gx = (c.slider.value.x * length_u - SLIDER_PRESS_LEAD * pc)
                        .clamp(inset, (length_u - inset).max(inset));
                    let center_x_u = 40.0 + gx;
                    let center_y_u = (total_h_css * 0.5) / unit;
                    if let Some(img) = gl_engine.render_control(
                        "slider",
                        &ControlDrawParams {
                            width: tw,
                            height: th,
                            unit: unit * (scale_x / dpr),
                            dpr,
                            center: [center_x_u, center_y_u],
                            stretch: [1.0 + c.slider.stretch.abs(), 1.0 - c.slider.stretch.abs() * 0.45],
                            half: [lens.hx, lens.hy],
                            radius: lens.radius,
                            bevel: lens.bevel,
                            refract: lens.refract,
                            shift: [c.slider.stretch * -60.0, 0.0],
                            mag: 0.14 * pc,
                            disp: lens.disp,
                            blur_c: lens.blur_center,
                            blur_e: lens.blur_edge,
                            surface: [0.09, 0.10, 0.12],
                            top_refl: lens.top_refl,
                            frost_center: [1.0, 1.0, 1.0],
                            frost_edge: [0.91, 0.92, 0.94],
                            frost: lens.frost,
                            inner: lens.inner,
                            light_dir: c.light_dir,
                            light_mix: c.light_mix,
                            rim: lens.rim,
                            caustic: lens.caustic,
                            pointer_light: [0.0, 0.0, 90.0, pc * 0.16],
                            lens_on: 1.0,
                            fg_hide: 0.0,
                            sh_soft: lens.shadow_softness,
                            sh_off: lens.shadow_offset,
                            sh_op: lens.shadow_opacity,
                        },
                        &c.scratch_buf,
                    ) {
                        gs.set_slider_tex(img);
                    }
                } else if c.slider.dirty {
                    c.slider.dirty = false;
                }

                // --- 3. Switch real GLSL glass lens (`Switch.tsx` verbatim!) ---
                if c.switch_sim.dirty {
                    c.switch_sim.dirty = false;
                    let unit = 22.0 / SWITCH_TRACK_H; // sm = 22px height
                    let margin_x = 34.0;
                    let margin_y = 26.0;
                    let total_w_css = (SWITCH_TRACK_W + margin_x * 2.0) * unit;
                    let total_h_css = (SWITCH_TRACK_H + margin_y * 2.0) * unit;
                    let tw = (total_w_css * dpr).round() as u32;
                    let th = (total_h_css * dpr).round() as u32;
                    let track_x = margin_x * unit * dpr;
                    let track_len = SWITCH_TRACK_W * unit * dpr;
                    let track_h = SWITCH_TRACK_H * unit * dpr;
                    let track_cy = (margin_y + SWITCH_TRACK_H * 0.5) * unit * dpr;
                    let sw_pos_x = c.switch_sim.pos.x;
                    rasterize_track_bottom_up(
                        &mut c.scratch_buf,
                        tw,
                        th,
                        track_x,
                        track_cy,
                        track_len,
                        track_h,
                        track_x + track_len,
                        saturate(sw_pos_x),
                        if dark { [0.22, 0.23, 0.26, 1.0] } else { [0.78, 0.78, 0.80, 1.0] },
                        [accent[0], accent[1], accent[2], 1.0],
                    );
                    let pad = (SWITCH_TRACK_H - SWITCH_KNOB_H) * 0.5;
                    let travel = SWITCH_TRACK_W - SWITCH_KNOB_W - pad * 2.0;
                    let k = (SWITCH_KNOB_H * SWITCH_LENS_SCALE) / DESIGN_HEIGHT;
                    let mut optics = scale_optics(SLIDER_OPTICS, k);
                    optics.refraction = 26.0;
                    optics.corner_radius = 999.0;
                    let lens = pressed_lens(
                        c.switch_sim.press.x,
                        (SWITCH_KNOB_W, SWITCH_KNOB_H),
                        (SWITCH_KNOB_W * SWITCH_LENS_SCALE, SWITCH_KNOB_H * SWITCH_LENS_SCALE),
                        1.0,
                        optics,
                    );
                    let cx_u = margin_x + pad + SWITCH_KNOB_W * 0.5 + c.switch_sim.pos.x * travel;
                    let cy_u = margin_y + SWITCH_TRACK_H * 0.5;
                    if let Some(img) = gl_engine.render_control(
                        "switch",
                        &ControlDrawParams {
                            width: tw,
                            height: th,
                            unit,
                            dpr,
                            center: [cx_u, cy_u],
                            stretch: [1.0, 1.0],
                            half: [lens.hx, lens.hy],
                            radius: lens.radius,
                            bevel: lens.bevel,
                            refract: lens.refract,
                            shift: [0.0, 0.0],
                            mag: lens.mag,
                            disp: lens.disp,
                            blur_c: lens.blur_center,
                            blur_e: lens.blur_edge,
                            surface,
                            top_refl: lens.top_refl,
                            frost_center: [1.0, 1.0, 1.0],
                            frost_edge: [0.91, 0.92, 0.94],
                            frost: lens.frost,
                            inner: lens.inner,
                            light_dir: c.light_dir,
                            light_mix: c.light_mix,
                            rim: lens.rim,
                            caustic: lens.caustic,
                            pointer_light: [0.0; 4],
                            lens_on: 1.0,
                            fg_hide: 0.0,
                            sh_soft: lens.shadow_softness,
                            sh_off: lens.shadow_offset,
                            sh_op: lens.shadow_opacity,
                        },
                        &c.scratch_buf,
                    ) {
                        gs.set_switch_tex(img);
                    }
                }

                c.gl = Some(gl_engine);
            });
        }
        RenderingState::AfterRendering => {
            if CTRL.with(|cell| cell.borrow().last_tick.is_some()) {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.window().request_redraw();
                }
            }
        }
        RenderingState::RenderingTeardown => {
            // Do NOT mutate Slint properties synchronously inside `RenderingTeardown`:
            // winit holds a mutable borrow on `WinitWindowAdapter` during `suspend()`,
            // so `Property::set` -> `request_redraw()` would re-entrantly panic.
            CTRL.with(|cell| {
                let mut c = cell.borrow_mut();
                c.last_tick = None;
                if let Some(engine) = c.gl.take() {
                    engine.teardown();
                }
            });
            let ui_w = ui_weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_w.upgrade() {
                    let gs = ui.global::<GlassState>();
                    gs.set_gl_ready(false);
                    gs.set_tabs_tex(Image::default());
                    gs.set_slider_tex(Image::default());
                    gs.set_switch_tex(Image::default());
                }
            });
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn springs_settle_without_waiting_for_gl_at_high_refresh_rates() {
        for hz in [60, 120, 144, 165, 240] {
            let mut c = Controller::default();
            let start = Instant::now();
            c.last_tick = Some(start);
            c.slider.target = 0.75;
            c.switch_sim.on = true;
            c.tabs.index = 1;
            for frame in 1..=2 * hz {
                c.advance(start + std::time::Duration::from_secs_f64(frame as f64 / hz as f64));
                if c.last_tick.is_none() {
                    break;
                }
            }
            assert!(c.last_tick.is_none());
            assert_eq!(c.slider.value.x, 0.75);
            assert_eq!(c.switch_sim.pos.x, 1.0);
            assert_eq!(c.tabs.pos.x, 1.0);
            assert_eq!(c.tabs.travel.x, 0.0);
        }
    }

    #[test]
    fn low_effects_cancels_in_flight_motion_without_another_wakeup() {
        let mut c = Controller::default();
        let now = Instant::now();
        c.last_tick = Some(now);
        c.tabs.index = 1;
        c.slider.target = 0.5;
        c.advance(now + std::time::Duration::from_millis(8));
        assert!(c.last_tick.is_some());
        assert!((0.0..0.5).contains(&c.slider.value.x));
        c.low_effects = true;
        c.advance(now + std::time::Duration::from_millis(16));
        assert_eq!(c.slider.value.x, 0.5);
        assert_eq!(c.tabs.pos.x, 1.0);
        assert!(c.last_tick.is_none());
    }

    #[test]
    fn reduced_motion_settles_on_first_frame_even_during_bypass() {
        let mut c = Controller::default();
        let now = Instant::now();
        c.last_tick = Some(now);
        c.reduce_motion = true;
        c.overlay_bypass = true;
        c.slider.pressed = true;
        c.advance(now);
        assert_eq!(c.slider.press.x, 1.0);
        assert!(c.last_tick.is_none());
    }

    #[test]
    fn slider_lens_grows_when_pressed_and_track_rasterizer_paints_pixels() {
        let rest = pressed_lens(
            0.0,
            (SLIDER_REST_W, SLIDER_REST_H),
            (SLIDER_LENS_W, SLIDER_LENS_H),
            1.0,
            SLIDER_OPTICS,
        );
        let held = pressed_lens(
            1.0,
            (SLIDER_REST_W, SLIDER_REST_H),
            (SLIDER_LENS_W, SLIDER_LENS_H),
            1.0,
            SLIDER_OPTICS,
        );
        assert!(held.hx / rest.hx > 1.7);
        assert!(held.hy / rest.hy > 1.7);

        let mut buf = Vec::new();
        rasterize_track_bottom_up(
            &mut buf,
            64,
            24,
            8.0,
            12.0,
            48.0,
            6.0,
            36.0,
            1.0,
            [1.0, 1.0, 1.0, 0.25],
            [0.9, 0.5, 0.3, 1.0],
        );
        assert_eq!(buf.len(), 64 * 24 * 4);
        assert!(buf.chunks_exact(4).any(|px| px[3] > 200));
    }
}