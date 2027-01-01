//! Staying together without being noticed.

const NEAR_S: f64 = 0.060;
const ENGAGE_S: f64 = 0.100;
const FAR_S: f64 = 0.750;
/// A seek needs time to land before it can be judged.
const COOL_MS: u64 = 3_000;
const COOL_MAX_MS: u64 = 48_000;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Correction {
    /// Play this many times as fast as the lobby does.
    Speed(f64),
    /// Jump to the lobby's position.
    Seek,
}

/// `drift_s` is this player's position less the lobby's: negative when behind.
#[must_use]
pub fn correction(drift_s: f64) -> Correction {
    let d = drift_s.abs();
    if !d.is_finite() || d > FAR_S {
        return Correction::Seek;
    }
    if d < ENGAGE_S {
        return Correction::Speed(1.0);
    }
    let limit = if d < 0.300 { 0.04 } else { 0.08 };
    Correction::Speed((1.0 - 0.15 * drift_s).clamp(1.0 - limit, 1.0 + limit))
}

/// [`correction`], with rest between two seeks. On a line too slow to hold the
/// place, every further seek waits twice as long.
#[derive(Debug, Clone, Default)]
pub struct Follower {
    seek_at: Option<u64>,
    cool_ms: u64,
    correcting: bool,
}

impl Follower {
    /// A pause, stall or seek ends proportional correction, but must not
    /// clear the cooldown while a previously requested seek is landing.
    pub fn stop_correction(&mut self) {
        self.correcting = false;
    }

    pub fn step(&mut self, drift_s: f64, now_ms: u64) -> Correction {
        self.correcting = drift_s.abs() >= ENGAGE_S || (self.correcting && drift_s.abs() >= NEAR_S);
        let c = if self.correcting && drift_s.abs() < ENGAGE_S {
            Correction::Speed(1.0 - 0.15 * drift_s)
        } else { correction(drift_s) };
        if c != Correction::Seek {
            if c == Correction::Speed(1.0) {
                self.cool_ms = 0;
            }
            return c;
        }
        if self.seek_at.is_some_and(|t| now_ms.saturating_sub(t) < self.cool_ms) {
            self.stop_correction();
            return Correction::Speed(1.0);
        }
        self.sought(now_ms);
        c
    }

    /// The player was sent somewhere for another reason: wait for that as well.
    pub fn sought(&mut self, now_ms: u64) {
        self.correcting = false;
        self.seek_at = Some(now_ms);
        self.cool_ms = (self.cool_ms * 2).clamp(COOL_MS, COOL_MAX_MS);
    }
}

#[cfg(test)]
mod tests {
    use super::{correction, Correction, Follower};

    #[test]
    fn small_differences_are_made_up_by_speed() {
        let speed = |d| match correction(d) {
            Correction::Speed(s) => s,
            Correction::Seek => 0.0,
        };
        for (drift, want) in
            [(0.0, 1.0), (0.099, 1.0), (0.10, 0.985), (-0.2, 1.03), (0.299, 0.96), (0.300, 0.955), (-0.50, 1.075), (0.75, 0.92), (-0.75, 1.08), (0.751, 0.0), (f64::NAN, 0.0)]
        {
            assert!((speed(drift) - want).abs() < 1e-9, "{drift}");
        }
    }

    #[test]
    fn hysteresis_does_not_toggle_at_one_tenth() {
        let mut f = Follower::default();
        assert_eq!(f.step(0.080, 0), Correction::Speed(1.0));
        f.step(0.18, 100);
        assert_eq!(f.step(0.080, 200), Correction::Speed(0.988));
        assert_eq!(f.step(0.059, 300), Correction::Speed(1.0));
        assert_eq!(f.step(0.080, 400), Correction::Speed(1.0));
    }

    #[test]
    fn interruption_clears_hysteresis_but_keeps_seek_cooldown() {
        let mut f = Follower::default();
        f.sought(0);
        f.step(0.30, 100);
        f.stop_correction();
        assert_eq!(f.step(2., 200), Correction::Speed(1.));
        f.stop_correction();
        assert_eq!(f.step(0.08, 300), Correction::Speed(1.));
    }

    #[test]
    fn a_seek_is_given_time_to_land() {
        let mut f = Follower::default();
        assert_eq!(f.step(-3.5, 1_000), Correction::Seek);
        assert_eq!(f.step(-3.0, 3_900), Correction::Speed(1.0));
        assert_eq!(f.step(-3.0, 4_000), Correction::Seek);
        // The second one did not help either: twice the rest.
        assert_eq!(f.step(-3.0, 9_900), Correction::Speed(1.0));
        assert_eq!(f.step(-3.0, 10_000), Correction::Seek);
        assert_eq!(f.step(0.05, 11_000), Correction::Speed(1.0));
        assert_eq!(f.step(5.0, 11_100), Correction::Seek, "together again: the rest starts over");
        assert_eq!(f.step(5.0, 14_100), Correction::Seek);
    }

    #[test]
    fn half_a_second_is_gone_within_twenty() {
        let (mut f, mut drift, mut at) = (Follower::default(), -0.5, 0);
        while correction(drift) != Correction::Speed(1.0) {
            let Correction::Speed(s) = f.step(drift, at) else { panic!("seek") };
            drift += s - 1.0;
            at += 1_000;
        }
        assert!(at <= 20_000, "{at}");
    }
}
