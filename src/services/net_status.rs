//! Whether this device is offline, as far as the home page cares.
//!
//! Windows says so itself (`NetworkInformation`) and reports each change; no
//! server and no name is ever asked for it. An answer that did come over the
//! network outweighs what Windows believes, until its next change.

use std::sync::{Mutex, OnceLock};

/// What the system says about the connection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Level {
    /// Not asked yet, or no answer to go by: never a reason to be offline.
    #[default]
    Unknown,
    /// No connection at all.
    None,
    /// A network without, or with only some, access to the internet.
    Limited,
    Internet,
}

#[derive(Debug, Default)]
struct Net {
    level: Level,
    /// The home page got nothing over this connection.
    failed: bool,
    /// Something did answer over this connection.
    answered: bool,
}

impl Net {
    const fn new() -> Self {
        Self { level: Level::Unknown, failed: false, answered: false }
    }

    const fn offline(&self) -> bool {
        !self.answered
            && match self.level {
                Level::None => true,
                Level::Limited => self.failed,
                Level::Unknown | Level::Internet => false,
            }
    }

    fn system(&mut self, level: Level) {
        if self.level == level { return; }
        // A limited network right after none is no proof of being back.
        self.failed = self.offline();
        self.level = level;
        self.answered = false;
    }

    const fn home_failed(&mut self) {
        self.failed = true;
    }

    const fn answered(&mut self) {
        self.answered = true;
        self.failed = false;
    }
}

type Tell = Box<dyn Fn(bool) + Send + Sync>;

static NET: Mutex<Net> = Mutex::new(Net::new());
static TELL: OnceLock<Tell> = OnceLock::new();

fn change(by_system: bool, f: impl FnOnce(&mut Net)) {
    let changed = {
        let mut net = NET.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = net.offline();
        f(&mut net);
        before != net.offline()
    };
    if changed {
        if let Some(tell) = TELL.get() { tell(by_system); }
    }
}

pub fn offline() -> bool {
    NET.lock().unwrap_or_else(std::sync::PoisonError::into_inner).offline()
}

/// The home page is complete and nothing on it came from the network.
pub fn home_failed() {
    change(false, Net::home_failed);
}

/// A server answered. Not for answers that may come from a cache.
pub fn answered() {
    change(false, Net::answered);
}

/// Follow the system's connection from now on. `tell` hears each time `offline`
/// changed, and whether the system (true) or an answer brought it about. It is
/// called from any thread. Blocks briefly: not for the UI thread.
pub fn start(tell: impl Fn(bool) + Send + Sync + 'static) {
    if TELL.set(Box::new(tell)).is_err() { return; }
    watch();
}

#[cfg(windows)]
fn watch() {
    use windows::Networking::Connectivity::{NetworkInformation, NetworkStatusChangedEventHandler};
    // Subscribed for the life of the program, before the first look, so no
    // change is missed in between.
    let on_change = NetworkStatusChangedEventHandler::new(|_| {
        change(true, |net| net.system(level()));
        Ok(())
    });
    if let Err(e) = NetworkInformation::NetworkStatusChanged(&on_change) {
        // Without changes an "offline" could never end.
        tracing::warn!("network status is not followed: {e}");
        return;
    }
    change(true, |net| net.system(level()));
}

#[cfg(windows)]
fn level() -> Level {
    use windows::Networking::Connectivity::{NetworkConnectivityLevel, NetworkInformation};
    let profile = match NetworkInformation::GetInternetConnectionProfile() {
        Ok(p) => p,
        // No profile comes as an error without an error code.
        Err(e) if e.code().is_ok() => return Level::None,
        Err(_) => return Level::Unknown,
    };
    match profile.GetNetworkConnectivityLevel() {
        Ok(NetworkConnectivityLevel::None) => Level::None,
        Ok(NetworkConnectivityLevel::LocalAccess | NetworkConnectivityLevel::ConstrainedInternetAccess) => Level::Limited,
        Ok(NetworkConnectivityLevel::InternetAccess) => Level::Internet,
        _ => Level::Unknown,
    }
}

#[cfg(not(windows))]
fn watch() {}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(level: Level) -> Net {
        Net { level, ..Net::default() }
    }

    #[test]
    fn only_a_missing_connection_is_offline_at_once() {
        assert!(at(Level::None).offline());
        for level in [Level::Unknown, Level::Limited, Level::Internet] {
            assert!(!at(level).offline(), "{level:?}");
        }
    }

    #[test]
    fn a_limited_network_is_offline_once_the_home_page_fails_too() {
        let mut net = at(Level::Limited);
        net.home_failed();
        assert!(net.offline());
        // With internet access the servers are at fault, not the connection.
        let mut net = at(Level::Internet);
        net.home_failed();
        assert!(!net.offline());
    }

    #[test]
    fn an_answer_outweighs_the_system_until_its_next_change() {
        let mut net = at(Level::None);
        net.answered();
        assert!(!net.offline());
        net.system(Level::None);
        assert!(!net.offline(), "the same report again is no change");
        net.system(Level::Limited);
        net.system(Level::None);
        assert!(net.offline());
    }

    #[test]
    fn it_ends_once_on_the_way_back() {
        let mut net = at(Level::None);
        net.system(Level::Limited);
        assert!(net.offline(), "not back yet");
        net.system(Level::Internet);
        assert!(!net.offline());
        // A later limited network starts anew.
        net.system(Level::Limited);
        assert!(!net.offline());
    }
}
