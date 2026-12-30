//! The desktop's interface text, on Linux: the face every other window on the
//! screen is drawn in, and how large.
//!
//! The interface was drawn beside Windows' own text, Segoe UI at 9 pt — 12 px
//! at 96 dpi, which is what almost every size in the `.slint` files is. GNOME
//! draws its interface at 11 pt, nearly 15 px, so the same window read as a
//! smaller one than everything around it, and in Cantarell, which GNOME stopped
//! using as its interface face in 48. The display scale was never the problem:
//! winit follows Wayland's fractional scale on its own, and the window was
//! exactly the size the desktop asked for. What differed was the text that
//! size was chosen beside.
//!
//! Both come from the XDG Settings portal, the one place a desktop publishes
//! them that also answers inside a Flatpak, and both are followed while the
//! player runs rather than read once: a change to the interface font or to
//! "Large Text" reaches this window when it reaches the others.

use std::sync::mpsc;
use std::time::Duration;

use ashpd::desktop::settings::Settings;
use futures_util::StreamExt;

/// The desktop text the interface was sized beside: Segoe UI at 9 pt, 12 px.
const DRAWN_BESIDE: f32 = 12.0;

/// Where GNOME keeps both keys, and the namespace the portal serves them from.
const NAMESPACE: &str = "org.gnome.desktop.interface";

/// How long startup waits for the portal before drawing the first frame.
///
/// It answers in a few milliseconds when it is running. A session without one
/// is the case this bounds: the call would otherwise wait out D-Bus activation,
/// and a player that takes seconds to open is worse than one that opens at the
/// old size and corrects itself when the answer lands.
const STARTUP_BUDGET: Duration = Duration::from_millis(250);

/// The desktop's interface text, as this window should use it.
#[derive(Clone)]
pub struct Text {
    /// The face to draw in, `None` where the desktop does not say.
    pub family: Option<String>,
    /// How much larger than drawn to show the whole window, from 1 to 2.
    ///
    /// Never below 1: nothing here is set under twelve, and a desktop with
    /// smaller text is no reason to draw below the range the sizes were chosen
    /// for. Never above 2, where the window's minimum size stops fitting on a
    /// common screen.
    pub zoom: f32,
}

/// Start following the desktop's interface text, returning it as it stands.
///
/// `on_change` is called from the runtime with every answer, the first one
/// included — and so is called at least once whenever the portal answers at
/// all. The same first answer is also returned here if it arrives within
/// `STARTUP_BUDGET`, which is what lets the first frame be drawn at the right
/// size instead of one frame later; a late one is still delivered, through
/// `on_change`, and applying it twice is harmless.
pub fn follow(on_change: impl Fn(Text) + Send + Sync + 'static) -> Option<Text> {
    let (first, startup) = mpsc::sync_channel(1);
    crate::bridge::runtime().spawn(async move {
        let Ok(settings) = Settings::new().await else { return };
        let text = read(&settings).await;
        let _ = first.try_send(text.clone());
        on_change(text);

        let Ok(mut changes) = settings.receive_setting_changed().await else { return };
        while let Some(setting) = changes.next().await {
            if setting.namespace() == NAMESPACE
                && matches!(setting.key(), "font-name" | "text-scaling-factor")
            {
                on_change(read(&settings).await);
            }
        }
    });
    startup.recv_timeout(STARTUP_BUDGET).ok()
}

/// Read both keys and turn them into what this window needs.
async fn read(settings: &Settings<'_>) -> Text {
    let described: Option<String> = settings.read(NAMESPACE, "font-name").await.ok();
    // "Large Text" in accessibility settings. A key beside the font rather than
    // inside it: GNOME multiplies every size it draws by this, so a desktop
    // with it on and the font at 11 is showing text larger than 11.
    let scaling = settings
        .read::<f64>(NAMESPACE, "text-scaling-factor")
        .await
        .map_or(1.0, |f| f as f32);
    let (family, px) = described.as_deref().map_or((None, None), parse);
    Text {
        family,
        zoom: (px.unwrap_or(DRAWN_BESIDE) * scaling / DRAWN_BESIDE).clamp(1.0, 2.0),
    }
}

/// A Pango font description — `Family [Style] Size` — as its family and its
/// size in logical pixels: points at 96 dpi, or pixels where it says `px`.
///
/// Only a trailing size is taken off. A style word left in the family is a
/// face nothing matches and the toolkit falls back from, but the words a style
/// may be written with are a list nobody has finished, and dropping one that
/// was part of a name ("Noto Sans Light" is a family) breaks the common case to
/// serve the rare one.
fn parse(described: &str) -> (Option<String>, Option<f32>) {
    let described = described.trim();
    let size = |word: &str| -> Option<f32> {
        let px = match word.strip_suffix("px") {
            Some(px) => px.parse::<f32>().ok()?,
            None => word.parse::<f32>().ok()? * 96.0 / 72.0,
        };
        (px > 0.0).then_some(px)
    };
    let (name, px) = match described.rsplit_once(' ') {
        Some((name, last)) => match size(last) {
            Some(px) => (name, Some(px)),
            None => (described, None),
        },
        None => (described, None),
    };
    ((!name.is_empty()).then(|| name.to_owned()), px)
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn a_size_is_points_at_ninety_six_dpi() {
        let (family, px) = parse("Adwaita Sans 11");
        assert_eq!(family.as_deref(), Some("Adwaita Sans"));
        assert!((px.unwrap() - 14.666_667).abs() < 1e-4);
    }

    #[test]
    fn a_pixel_size_is_taken_as_written() {
        assert_eq!(parse("Inter 16px").1, Some(16.0));
    }

    #[test]
    fn a_name_without_a_size_keeps_every_word() {
        assert_eq!(parse("Noto Sans Light"), (Some("Noto Sans Light".into()), None));
    }

    #[test]
    fn nothing_described_is_nothing() {
        assert_eq!(parse("  "), (None, None));
    }
}
