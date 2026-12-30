//! Staying together without being noticed.

/// Below this nobody can tell.
const NEAR_S: f64 = 0.18;
/// Above this, changing the speed would take too long.
const FAR_S: f64 = 2.0;
const FASTER: f64 = 1.03;
const SLOWER: f64 = 0.97;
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
    match drift_s.abs() {
        d if d < NEAR_S => Correction::Speed(1.0),
        d if d <= FAR_S => Correction::Speed(if drift_s < 0.0 { FASTER } else { SLOWER }),
        // NaN too: a position nobody knows is not worth keeping.
        _ => Correction::Seek,
    }
}

/// [`correction`], with rest between two seeks. On a line too slow to hold the
/// place, every further seek waits twice as long.
#[derive(Debug, Clone, Default)]
pub struct Follower {
    seek_at: Option<u64>,
    cool_ms: u64,
}

impl Follower {
    pub fn step(&mut self, drift_s: f64, now_ms: u64) -> Correction {
        let c = correction(drift_s);
        if c != Correction::Seek {
            if c == Correction::Speed(1.0) {
                self.cool_ms = 0;
            }
            return c;
        }
        if self.seek_at.is_some_and(|t| now_ms.saturating_sub(t) < self.cool_ms) {
            return Correction::Speed(1.0);
        }
        self.sought(now_ms);
        c
    }

    /// The player was sent somewhere for another reason: wait for that as well.
    pub fn sought(&mut self, now_ms: u64) {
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
        for (drift, want) in [(0.0, 1.0), (0.10, 1.0), (-0.10, 1.0), (0.179, 1.0), (-0.18, 1.03), (0.18, 0.97), (-0.50, 1.03), (0.50, 0.97), (-2.0, 1.03), (2.0, 0.97), (3.5, 0.0), (-3.5, 0.0), (f64::NAN, 0.0)] {
            assert!((speed(drift) - want).abs() < 1e-9, "{drift}");
        }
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
