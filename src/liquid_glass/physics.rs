//! Analytic spring physics, optical constants, refraction map math, and wave
//! front timeline ported verbatim from `bilalgursen/liquid-glass`
//! (commit `240f035e2157ef829b8855ea11abe10dda4d57c6`, MIT License):
//! - `src/components/liquid-glass/engine.ts`
//! - `src/components/liquid-glass/controls/glass/physics.ts`
//! - `src/components/liquid-glass/controls/glass/draw.ts`
//! - `src/components/liquid-glass/controls/glass/refractionMap.ts`
//! - `src/components/liquid-glass/glass-wave-model.ts` (Distortion Waves, MIT)

#![allow(dead_code)]

use std::f32::consts::PI;

#[derive(Debug, Clone, Copy, Default)]
pub struct Spring {
    pub x: f32,
    pub v: f32,
}

impl Spring {
    pub const fn new(x: f32) -> Self {
        Self { x, v: 0.0 }
    }

    pub const fn snap(&mut self, target: f32) {
        self.x = target;
        self.v = 0.0;
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SpringParams {
    pub omega: f32,
    pub zeta: f32,
}

/// Damped spring toward `target` (`omega` = rad/s, `zeta` = damping ratio;
/// `< 1` bounces, `>= 1` critically damped). Returns `true` while moving.
/// Verbatim port of `stepSpring` in `engine.ts` / `controls/glass/physics.ts`.
pub fn step_spring(s: &mut Spring, target: f32, params: SpringParams, dt: f32) -> bool {
    let dt = dt.clamp(0.0, 1.0 / 20.0);
    let omega = params.omega.max(0.01);
    let zeta = params.zeta.max(0.05);
    let d = s.x - target;
    if zeta > 0.9995 {
        let b = s.v + omega * d;
        let e = (-omega * dt).exp();
        s.x = target + (d + b * dt) * e;
        s.v = (s.v - omega * b * dt) * e;
    } else {
        let wd = omega * (1.0 - zeta * zeta).sqrt();
        let b = (s.v + zeta * omega * d) / wd;
        let e = (-zeta * omega * dt).exp();
        let cos = (wd * dt).cos();
        let sin = (wd * dt).sin();
        let x = (d * cos + b * sin) * e;
        s.x = target + x;
        s.v = e * wd * (b * cos - d * sin) - zeta * omega * x;
    }
    let scale = target.abs().max(1.0);
    let settled = (s.x - target).abs() < 5e-4 * scale && s.v.abs() < 0.005 * scale;
    if settled {
        s.x = target;
        s.v = 0.0;
    }
    !settled
}

/// UI reference springs and original lens presets from `engine.ts` (`SPRINGS`) and `controls/glass/physics.ts`.
pub mod springs {
    use super::SpringParams;

    // Unit mass. Slint's matching period is 2π/√380 ≈ 322 ms.
    pub const UI_STIFFNESS: f32 = 380.0;
    pub const INTERACTION: SpringParams = SpringParams { omega: 19.493_59, zeta: 0.86 };
    pub const SCROLL: SpringParams = SpringParams { omega: INTERACTION.omega, zeta: 1.0 };

    pub const PRESS: SpringParams = SpringParams { omega: 16.0, zeta: 0.6 };
    pub const HOVER_X: SpringParams = SpringParams { omega: 17.0, zeta: 0.42 };
    pub const HOVER_Y: SpringParams = SpringParams { omega: 12.0, zeta: 0.34 };
    pub const DROPLET_OUT: SpringParams = SpringParams { omega: 5.0, zeta: 0.72 };
    pub const DROPLET_IN: SpringParams = SpringParams { omega: 13.0, zeta: 0.7 };
    pub const BUD_BODY: SpringParams = SpringParams { omega: 9.0, zeta: 0.6 };
    pub const BUD_OUT: SpringParams = SpringParams { omega: 10.8, zeta: 0.75 };
    pub const BUD_IN: SpringParams = SpringParams { omega: 31.46, zeta: 1.0 };
    pub const SLIDE: SpringParams = SpringParams { omega: 14.0, zeta: 0.75 };
    pub const DRAG: SpringParams = SpringParams { omega: 40.0, zeta: 0.999 };
    pub const SWITCH_KNOB: SpringParams = SpringParams { omega: 15.0, zeta: 0.7 };
    pub const SIDEBAR: SpringParams = SpringParams { omega: 19.5, zeta: 0.86 };
    pub const MENU_OPEN: SpringParams = SpringParams {
        omega: (2.0 * std::f32::consts::PI) / 0.40,
        zeta: 0.82,
    };
    pub const MENU_CLOSE: SpringParams = SpringParams {
        omega: (2.0 * std::f32::consts::PI) / 0.27,
        zeta: 0.90,
    };
}

/// Exact button hover/press scale constants from `glass-layer.tsx`.
pub const PRESS_SCALE: f32 = 1.08;
pub const HOVER_SCALE: f32 = 1.04;
pub const HOVER_GROW: f32 = 0.08;
pub const MAX_GROW_PX: f32 = 6.0;

/// Exact `GLOW` constants from `engine.ts`.
pub mod glow_cfg {
    pub const AMOUNT: f32 = 3.55;
    pub const STACK: f32 = 3.0;
    pub const SELECT: f32 = 0.45;
    pub const REACH: f32 = 1.65;
    pub const SPREAD: f32 = 3.0;
    pub const HOLD: f32 = 0.2;
    pub const RISE_SPEED: f32 = 60.0;
    pub const FADE_SPEED: f32 = 5.5;
    pub const SPREAD_SPEED: f32 = 5.0;
}

/// Exact `LIGHT` (pointer light) constants from `engine.ts` (Glass HQ 0.0.2, MIT).
pub mod light_cfg {
    pub const STRENGTH: f32 = 0.3;
    pub const STRENGTH_DARK: f32 = 0.16;
    pub const PRESS: f32 = 1.0;
    pub const SIZE: f32 = 0.9;
    pub const SIZE_MIN: f32 = 36.0;
    pub const SIZE_MAX: f32 = 180.0;
    pub const RISE: f32 = 0.24;
    pub const RISE_BOUNCE: f32 = 0.2;
    pub const FADE: f32 = 0.42;
}

/// Exact `PULL` rubber-band constants from `engine.ts`.
pub mod pull_cfg {
    pub const SMALL_UNTIL: f32 = 72.0;
    pub const SMALL_REACH: f32 = 4.0;
    pub const SMALL_REACH_PER_PX: f32 = 0.15;
    pub const REACH: f32 = 3.0;
    pub const REACH_PER_PX: f32 = 0.04;
    pub const REACH_MAX: f32 = 10.0;
    pub const RESISTANCE: f32 = 0.55;
    pub const STRETCH: f32 = 0.5;
    pub const SMALL_STRETCH_MAX: f32 = 0.2;
    pub const STRETCH_MAX: f32 = 0.12;
}

/// Exact `RangeSlider` & `Switch` & `GlassLens` design unit dimensions.
pub const DESIGN_HEIGHT: f32 = 120.0;
pub const SHADER_DPR_REF: f32 = 2.27;
pub const SLIDER_TRACK_UNITS: f32 = 32.0;
pub const SLIDER_REST_W: f32 = 132.0;
pub const SLIDER_REST_H: f32 = 68.0;
pub const SLIDER_LENS_W: f32 = 245.0;
pub const SLIDER_LENS_H: f32 = 120.0;
pub const SLIDER_PRESS_LEAD: f32 = 22.0;

pub const SWITCH_TRACK_W: f32 = 137.0;
pub const SWITCH_TRACK_H: f32 = 60.0;
pub const SWITCH_KNOB_W: f32 = 81.0;
pub const SWITCH_KNOB_H: f32 = 51.0;
pub const SWITCH_LENS_SCALE: f32 = 1.55;

pub const TABS_OPTION_UNITS: f32 = 80.0;
pub const TABS_TRAVEL_W: f32 = 0.12;
pub const TABS_TRAVEL_H: f32 = 0.35;

#[inline]
pub fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

#[inline]
pub fn saturate(v: f32) -> f32 {
    v.clamp(0.0, 1.0)
}

#[inline]
pub fn smoothstep(a: f32, b: f32, x: f32) -> f32 {
    let t = saturate((x - a) / (b - a));
    t * t * (3.0 - 2.0 * t)
}

/// Verbatim port of `rubberBand` from `engine.ts`.
pub fn rubber_band(offset: f32, limit: f32, resistance: f32) -> f32 {
    if !(limit > 0.0) {
        return 0.0;
    }
    offset.signum() * limit * (1.0 - 1.0 / ((offset.abs() * resistance) / limit + 1.0))
}

#[derive(Debug, Clone, Copy)]
pub struct GlassOptics {
    pub refraction: f32,
    pub rest_refraction: f32,
    pub bevel_width: f32,
    pub corner_radius: f32,
    pub magnification: f32,
    pub dispersion: f32,
    pub blur_center: f32,
    pub blur_edge: f32,
    pub frost_blur: f32,
    pub rim_intensity: f32,
    pub top_reflection: f32,
    pub inner_shading: f32,
    pub caustic_strength: f32,
    pub shadow_opacity: f32,
    pub shadow_softness: f32,
    pub shadow_offset: f32,
}

/// Verbatim `sliderOptics` defaults from `controls/glass/physics.ts`.
pub const SLIDER_OPTICS: GlassOptics = GlassOptics {
    refraction: 37.0,
    rest_refraction: 6.0,
    bevel_width: 62.0,
    corner_radius: 126.0,
    magnification: 0.0,
    dispersion: 0.12,
    blur_center: 0.35,
    blur_edge: 2.2,
    frost_blur: 4.0,
    rim_intensity: 0.55,
    top_reflection: 0.3,
    inner_shading: 0.1,
    caustic_strength: 0.08,
    shadow_opacity: 0.12,
    shadow_softness: 34.0,
    shadow_offset: 22.0,
};

/// Verbatim `scaleOptics` from `controls/glass/draw.ts`.
pub fn scale_optics(mut o: GlassOptics, k: f32) -> GlassOptics {
    o.refraction *= k;
    o.rest_refraction *= k;
    o.bevel_width *= k;
    o.shadow_softness *= k;
    o.shadow_offset *= k;
    o
}

#[derive(Debug, Clone, Copy)]
pub struct LensMorph {
    pub hx: f32,
    pub hy: f32,
    pub radius: f32,
    pub bevel: f32,
    pub refract: f32,
    pub mag: f32,
    pub disp: f32,
    pub blur_center: f32,
    pub blur_edge: f32,
    pub frost: f32,
    pub rim: f32,
    pub caustic: f32,
    pub inner: f32,
    pub top_refl: f32,
    pub shadow_opacity: f32,
    pub shadow_softness: f32,
    pub shadow_offset: f32,
}

/// Verbatim port of `pressedLens` from `controls/glass/physics.ts`.
pub fn pressed_lens(
    press: f32,
    rest: (f32, f32),
    lens: (f32, f32),
    frost_at_rest: f32,
    o: GlassOptics,
) -> LensMorph {
    let p = press.clamp(-0.12, 1.15);
    let pc = saturate(press);
    let hx = lerp(rest.0 * 0.5, lens.0 * 0.5, p);
    let hy = lerp(rest.1 * 0.5, lens.1 * 0.5, p);
    let frost = frost_at_rest * (1.0 - pc);
    let clear = 1.0 - frost;
    LensMorph {
        hx,
        hy,
        radius: lerp(rest.1 * 0.5, o.corner_radius, pc).min(hx.min(hy) - 1.0).max(0.5),
        bevel: lerp(rest.1 * 0.42, o.bevel_width, pc).max(2.0),
        refract: lerp(o.rest_refraction, o.refraction, pc) * lerp(0.06, 1.0, clear),
        mag: o.magnification * pc,
        disp: o.dispersion * clear,
        blur_center: lerp(o.blur_center, o.frost_blur, frost),
        blur_edge: lerp(o.blur_edge, o.frost_blur, frost),
        frost,
        rim: o.rim_intensity * lerp(0.04, 1.0, clear),
        caustic: o.caustic_strength * clear,
        inner: o.inner_shading * clear,
        top_refl: o.top_reflection * clear,
        shadow_opacity: o.shadow_opacity * lerp(0.55, 1.0, pc) * clear,
        shadow_softness: o.shadow_softness * lerp(0.6, 1.0, pc),
        shadow_offset: o.shadow_offset * lerp(0.5, 1.0, pc),
    }
}

/// Signed distance to a 2D box, verbatim from `controls/glass/refractionMap.ts`.
pub fn sd_box(px: f32, py: f32, bx: f32, by: f32) -> f32 {
    let dx = px.abs() - bx;
    let dy = py.abs() - by;
    dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0)
}

/// Edge refraction offset field `-dir * strength * ratio^8 * smoothstep(1.5, -0.5, d)`
/// ported from `controls/glass/refractionMap.ts`.
pub fn refraction_offset_rounded(
    px: f32,
    py: f32,
    hx: f32,
    hy: f32,
    radius: f32,
    strength: f32,
    basis_w: f32,
    basis_h: f32,
) -> (f32, f32) {
    let min_half = hx.min(hy).max(1e-3);
    let r = radius.min(min_half);
    let d = sd_box(px, py, hx - r, hy - r) - r;
    let ratio = (1.0 - d.abs() / min_half).clamp(0.0, 1.0);
    let len = px.hypot(py).max(1e-4);
    let k = strength * ratio.min(1.0).powi(8) * smoothstep(1.5, -0.5, d);
    ((-px / len) * k * basis_w, (-py / len) * k * basis_h)
}

/// CSS cubic-bezier solver ported from `glass-wave-model.ts` (`bezierEase`).
pub fn bezier_ease(x1: f32, y1: f32, x2: f32, y2: f32, x: f32) -> f32 {
    if x <= 0.0 {
        return 0.0;
    }
    if x >= 1.0 {
        return 1.0;
    }
    let b = |s: f32, a: f32, c: f32| {
        let r = 1.0 - s;
        3.0 * r * r * s * a + 3.0 * r * s * s * c + s * s * s
    };
    let (mut lo, mut hi) = (0.0f32, 1.0f32);
    for _ in 0..24 {
        let s = 0.5 * (lo + hi);
        if b(s, x1, x2) < x {
            lo = s;
        } else {
            hi = s;
        }
    }
    b(0.5 * (lo + hi), y1, y2)
}

/// Wave front summary from `glass-wave-model.ts` (Distortion Waves, MIT) for
/// toast arrival / page transition timing.
#[derive(Debug, Clone, Copy)]
pub struct WaveFrontSample {
    pub moved: f32,
    pub energy: f32,
    pub rim: f32,
    pub launched: bool,
}

pub fn sample_wave_front(progress: f32) -> WaveFrontSample {
    const ANTICIPATION: f32 = 0.25;
    const TRAVEL: f32 = 2.28;
    const RIM_FADE: f32 = 2.51;
    const LINGER: f32 = -0.35;
    let dur = ANTICIPATION + (TRAVEL * 0.6).max(LINGER + RIM_FADE);
    let t = saturate(progress) * dur;
    let since_launch = t - ANTICIPATION;
    let x = saturate(since_launch / TRAVEL);
    let moved = bezier_ease(0.22, 1.0, 0.36, 1.0, x);
    let settling = 1.0 - smoothstep(0.2, 0.55, x);
    let energy = smoothstep(0.0, 0.05, x) * settling;
    let rim = 0.82 * smoothstep(0.0, 0.1, x) * (1.0 - smoothstep(0.9, 1.0, t / dur));
    WaveFrontSample { moved, energy, rim, launched: since_launch > 0.0 }
}

/// Cursor light direction quantization (half-degree steps, verbatim from `runtime.ts`).
pub fn quantize_light_aim(dx: f32, dy: f32, prev_aim: i32) -> (i32, [f32; 2]) {
    let d = dx.hypot(dy);
    let aim = if d > 0.5 {
        (dy.atan2(dx) * (360.0 / PI)).round() as i32
    } else {
        prev_aim
    };
    let rad = (aim as f32) * (PI / 360.0);
    (aim, [rad.cos(), rad.sin()])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retargeting_preserves_position_and_velocity_then_settles() {
        for params in [springs::INTERACTION, springs::SCROLL, springs::SLIDE] {
            let mut spring = Spring::new(0.0);
            let dt = 1.0 / 240.0;
            for _ in 0..12 {
                step_spring(&mut spring, 1.0, params, dt);
            }
            let before = spring;
            assert!(before.v > 0.0);
            step_spring(&mut spring, -1.0, params, 0.0);
            assert!((spring.x - before.x).abs() < 1e-6);
            assert!((spring.v - before.v).abs() < 1e-5);
            step_spring(&mut spring, -1.0, params, dt);
            assert!(spring.x > before.x, "reversal must carry momentum");
            for _ in 0..480 {
                if !step_spring(&mut spring, -1.0, params, dt) {
                    break;
                }
            }
            assert_eq!((spring.x, spring.v), (-1.0, 0.0));
        }
    }

    #[test]
    fn scroll_accumulates_without_overshoot_at_high_refresh_rates() {
        assert!(springs::SCROLL.omega.mul_add(springs::SCROLL.omega, -springs::UI_STIFFNESS).abs() < 0.001);
        for hz in [60, 120, 144, 165, 240] {
            let mut spring = Spring::new(0.0);
            let mut target = 0.0;
            for frame in 0..2 * hz {
                if frame < 3 {
                    target += 60.0;
                }
                let prev = spring.x;
                step_spring(&mut spring, target, springs::SCROLL, 1.0 / hz as f32);
                assert!((prev..=target).contains(&spring.x));
            }
            assert_eq!((spring.x, spring.v), (180.0, 0.0));
        }
    }

    #[test]
    fn spring_converges_underdamped_and_critical() {
        let mut s_under = Spring::new(0.0);
        let mut overshoot = false;
        let mut steps = 0;
        while step_spring(&mut s_under, 1.0, springs::PRESS, 1.0 / 60.0) && steps < 600 {
            if s_under.x > 1.01 {
                overshoot = true;
            }
            steps += 1;
        }
        assert!(overshoot, "PRESS spring (zeta=0.6) must overshoot like liquid");
        assert_eq!(s_under.x, 1.0);
        assert_eq!(s_under.v, 0.0);
        assert!(steps < 120);

        let mut s_crit = Spring::new(0.0);
        let mut crit_steps = 0;
        while step_spring(&mut s_crit, 100.0, springs::DRAG, 1.0 / 60.0) && crit_steps < 600 {
            assert!(s_crit.x <= 100.5, "DRAG spring must not significantly overshoot");
            crit_steps += 1;
        }
        assert_eq!(s_crit.x, 100.0);
        assert!(crit_steps < 60);
    }

    #[test]
    fn pressed_lens_morphs_from_frosted_pill_to_clear_refraction() {
        let rest = pressed_lens(0.0, (SLIDER_REST_W, SLIDER_REST_H), (SLIDER_LENS_W, SLIDER_LENS_H), 1.0, SLIDER_OPTICS);
        let held = pressed_lens(1.0, (SLIDER_REST_W, SLIDER_REST_H), (SLIDER_LENS_W, SLIDER_LENS_H), 1.0, SLIDER_OPTICS);

        assert!((rest.frost - 1.0).abs() < 1e-5);
        assert!((held.frost - 0.0).abs() < 1e-5);
        assert!(held.hx > rest.hx * 1.5);
        assert!(held.hy > rest.hy * 1.5);
        assert!((held.refract - 37.0).abs() < 1e-4);
        assert!(rest.refract < 1.0);
        assert!((held.disp - 0.12).abs() < 1e-5);
        assert!(rest.shadow_opacity.abs() < 1e-5);
        assert!((held.shadow_opacity - 0.12).abs() < 1e-5);
    }

    #[test]
    fn rubber_band_is_symmetric_and_bounded() {
        let a = rubber_band(50.0, 10.0, pull_cfg::RESISTANCE);
        let b = rubber_band(-50.0, 10.0, pull_cfg::RESISTANCE);
        assert!((a + b).abs() < 1e-5);
        assert!(a > 0.0 && a < 10.0);
        assert!(rubber_band(10_000.0, 10.0, pull_cfg::RESISTANCE) < 10.0);
    }

    #[test]
    fn refraction_map_strongest_near_edge_zero_at_center() {
        let (cx, cy) = refraction_offset_rounded(0.0, 0.0, 50.0, 20.0, 20.0, 0.065, 200.0, 80.0);
        assert!(cx.abs() < 1e-4 && cy.abs() < 1e-4);
        let (ex, _) = refraction_offset_rounded(48.0, 0.0, 50.0, 20.0, 20.0, 0.065, 200.0, 80.0);
        assert!(ex < -1.0, "right edge refracts inward toward center");
    }

    #[test]
    fn wave_front_peaks_and_settles() {
        let s0 = sample_wave_front(0.0);
        let s_mid = sample_wave_front(0.3);
        let s1 = sample_wave_front(1.0);
        assert!(!s0.launched);
        assert!(s_mid.launched && s_mid.energy > 0.0);
        assert!(s1.rim.abs() < 1e-4);
    }
}
