//! SmartSkip: intro/recap/outro detection from several independent sources
//! (user corrections, chapters, online skip databases, local audio
//! fingerprints), merged by confidence and driven on media time.
//!
//! Nothing here touches the player directly: `segment::Flow` turns segments +
//! playback time into a view and a command, the bridge executes them.

pub mod audio;
pub mod fingerprint;
pub mod local;
pub mod online;
pub mod refine;
pub mod segment;
pub mod store;
pub mod stream;
pub(crate) mod dumps;
pub mod subtitle;
pub mod visual;
pub mod vsig;

use serde::{Deserialize, Serialize};

/// The SmartSkip page of Settings. `auto_next` stays in `PlayerSettings`
/// (older builds already persist it there).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SmartSkipSettings {
    /// Master switch: off = no panel, no worker, no online query.
    pub enabled: bool,
    /// Skip a high-confidence intro/recap after the countdown.
    pub auto_intro: bool,
    /// Intro/recap countdown in seconds: 3, 5 or 10.
    pub countdown_secs: u32,
    /// Never auto-skip the intro of a season's first episode.
    pub watch_first_intro: bool,
    /// Ask the online skip databases (sends ids, season/episode, duration;
    /// the title, to find an IMDb id, when the plugin gives no ids).
    pub online: bool,
    /// Fingerprint local files and buffered stream audio; learn from repeats.
    pub local: bool,
    /// Go to the next episode after the countdown when the credits are
    /// certain and nothing follows them. A field of its own (older configs
    /// get the default, nothing else they set changes).
    pub auto_next: bool,
    /// Next-episode countdown at the credits: 3, 4, 5 or 10 s. Its own field,
    /// so the intro countdown keeps what the user chose.
    pub outro_countdown_secs: u32,
}

impl Default for SmartSkipSettings {
    fn default() -> Self {
        Self { enabled: true, auto_intro: true, countdown_secs: 5, watch_first_intro: false, online: true, local: true, auto_next: true, outro_countdown_secs: 4 }
    }
}

impl SmartSkipSettings {
    /// The countdown, snapped to the offered choices.
    #[must_use]
    pub const fn countdown(&self) -> u32 {
        match self.countdown_secs {
            0..=3 => 3,
            4..=7 => 5,
            _ => 10,
        }
    }

    /// The next-episode countdown, snapped to the offered choices.
    #[must_use]
    pub const fn outro_countdown(&self) -> u32 {
        match self.outro_countdown_secs {
            0..=3 => 3,
            4 => 4,
            5..=7 => 5,
            _ => 10,
        }
    }
}
