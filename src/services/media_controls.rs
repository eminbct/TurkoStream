//! What is playing, as other programs may see it, and the system media
//! controls (Windows SMTC: media keys, headset buttons, the volume flyout).
//!
//! Everything that leaves the player goes through `MediaMetadata::new`: a clean
//! title and a poster from a public catalog. Stream addresses, file paths,
//! addon and plugin names have no field here at all.

use std::path::PathBuf;

/// What the player shows when a title cannot be told to others.
pub const GENERIC_TITLE: &str = "Video";

/// Posters on these hosts need no key and say nothing about the user.
const PUBLIC_POSTERS: [&str; 4] = ["image.tmdb.org", "images.metahub.space", "live.metahub.space", "episodes.metahub.space"];

/// `url` without its query, when it is a poster anyone may load.
pub fn public_poster(url: &str) -> Option<String> {
    let bare = url.split(['?', '#']).next()?;
    // An `@` or a port in the authority never equals a listed host.
    let (host, path) = bare.strip_prefix("https://")?.split_once('/')?;
    let plain = path.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'-' | b'_' | b','));
    (PUBLIC_POSTERS.contains(&host) && !path.is_empty() && plain).then(|| bare.to_owned())
}

/// A title others may read: nothing that looks like an address, a path or a key.
pub fn clean_title(raw: &str) -> String {
    let t = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let low = t.to_lowercase();
    let drive = t.as_bytes().get(1) == Some(&b':') && t.as_bytes().get(2).is_some_and(|b| matches!(b, b'\\' | b'/'));
    let secret = ["://", "token=", "api_key", "apikey", "signature=", "manifest.json", "bearer "].iter().any(|k| low.contains(k));
    if t.is_empty() || drive || secret || t.contains('\\') || t.starts_with('/') || turkostream_sources::redact(&t) != t {
        return GENERIC_TITLE.into();
    }
    t.chars().take(120).collect()
}

/// The title of a file on this computer: its name, without the release tags.
pub fn local_title(path: &str) -> String {
    if path.contains("://") { return GENERIC_TITLE.into(); }
    let name = path.rsplit(['/', '\\']).next().unwrap_or_default();
    let stem = name.rsplit_once('.').map_or(name, |(s, ext)| if !s.is_empty() && ext.len() <= 5 { s } else { name });
    let spaced = if stem.contains(' ') { stem.to_owned() } else { stem.replace(['.', '_'], " ") };
    let t = turkostream_sources::media_id::parse_title(&spaced).name;
    clean_title(if t.trim().is_empty() { &spaced } else { &t })
}

/// One film or episode.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MediaMetadata {
    pub title: String,
    /// "S01 · B03" or "Film"; empty for a file without either.
    pub subtitle: String,
    pub is_series: bool,
    pub duration_s: f64,
    /// Public address (`public_poster`), the only one that may leave this computer.
    pub poster_url: Option<String>,
    /// The same picture in the image cache, for the system's own flyout.
    pub poster_file: Option<PathBuf>,
}

impl MediaMetadata {
    /// `episode`: season and number, for a series.
    pub fn new(title: &str, series: bool, episode: Option<(i64, i64)>, poster: &str, poster_file: Option<PathBuf>, duration_s: f64) -> Self {
        let subtitle = match episode {
            Some((s, e)) if series && s > 0 && e > 0 => format!("S{s:02} · B{e:02}"),
            Some((_, e)) if series && e > 0 => format!("Bölüm {e}"),
            _ if series => "Dizi".into(),
            _ => "Film".into(),
        };
        Self {
            title: clean_title(title),
            subtitle,
            is_series: series,
            duration_s: if duration_s.is_finite() { duration_s.max(0.0) } else { 0.0 },
            poster_url: public_poster(poster),
            poster_file,
        }
    }

    /// A file on this computer.
    pub fn local(path: &str, duration_s: f64) -> Self {
        Self { title: local_title(path), subtitle: String::new(), ..Self::new("", false, None, "", None, duration_s) }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MediaPlaybackState {
    Playing,
    Paused,
    #[default]
    Stopped,
}

/// Sent on play, pause, seek and file changes only: the position in between is
/// counted by whoever shows it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NowPlaying {
    pub meta: Option<MediaMetadata>,
    pub state: MediaPlaybackState,
    pub position_s: f64,
    pub speed: f64,
    pub can_next: bool,
    pub can_prev: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MediaCommand {
    Play,
    Pause,
    /// Windows sends play and pause apart; other systems have one key.
    #[allow(dead_code)]
    Toggle,
    Stop,
    Next,
    Previous,
    Seek(f64),
}

/// What a command does in the player as it stands.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    SetPause(bool),
    TogglePause,
    Close,
    NextEpisode,
    PrevEpisode,
    NextFile,
    PrevFile,
    SeekTo(f64),
}

/// `None`: nothing plays or there is nowhere to go; a stray key does nothing.
pub fn action(cmd: MediaCommand, now: &NowPlaying, catalog: bool) -> Option<Action> {
    let meta = now.meta.as_ref().filter(|_| now.state != MediaPlaybackState::Stopped)?;
    Some(match cmd {
        MediaCommand::Play => Action::SetPause(false),
        MediaCommand::Pause => Action::SetPause(true),
        MediaCommand::Toggle => Action::TogglePause,
        MediaCommand::Stop => Action::Close,
        MediaCommand::Next if now.can_next => if catalog { Action::NextEpisode } else { Action::NextFile },
        MediaCommand::Previous if now.can_prev => if catalog { Action::PrevEpisode } else { Action::PrevFile },
        MediaCommand::Seek(t) if t.is_finite() && t >= 0.0 && (meta.duration_s <= 0.0 || t <= meta.duration_s) => Action::SeekTo(t),
        // Nowhere to go.
        MediaCommand::Next | MediaCommand::Previous | MediaCommand::Seek(_) => return None,
    })
}

/// The system's media controls. `publish` never waits.
pub trait MediaControls {
    fn publish(&self, now: &NowPlaying);
}

/// The controls of this system for the window `window`, or `None` where there
/// are none. `on` runs on a thread of the system.
pub fn system(window: isize, on: impl Fn(MediaCommand) + Send + Sync + 'static) -> Option<Box<dyn MediaControls>> {
    #[cfg(windows)]
    {
        smtc::Smtc::start(window, on).map(|s| Box::new(s) as Box<dyn MediaControls>)
    }
    #[cfg(not(windows))]
    {
        let _ = (window, on);
        None
    }
}

#[cfg(windows)]
mod smtc {
    use std::path::Path;
    use std::sync::{mpsc, Arc};

    use windows::core::{Result, HSTRING};
    use windows::Foundation::{TimeSpan, TypedEventHandler, Uri};
    use windows::Media::{
        MediaPlaybackStatus, MediaPlaybackType, PlaybackPositionChangeRequestedEventArgs, SystemMediaTransportControls as Controls,
        SystemMediaTransportControlsButton as Button, SystemMediaTransportControlsButtonPressedEventArgs, SystemMediaTransportControlsTimelineProperties,
    };
    use windows::Storage::Streams::{DataWriter, InMemoryRandomAccessStream, RandomAccessStreamReference};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::WinRT::ISystemMediaTransportControlsInterop;

    use super::{MediaCommand, MediaControls, MediaMetadata, MediaPlaybackState, NowPlaying};

    /// Larger pictures than a poster needs are not read.
    const POSTER_MAX: u64 = 8 << 20;

    /// A thread of its own: the picture is read from disk and the shell answers
    /// in its own time. It sleeps until something changes.
    pub struct Smtc(mpsc::Sender<NowPlaying>);

    impl Smtc {
        pub fn start(window: isize, on: impl Fn(MediaCommand) + Send + Sync + 'static) -> Option<Self> {
            let (tx, rx) = mpsc::channel::<NowPlaying>();
            std::thread::Builder::new()
                .name("media-controls".into())
                .spawn(move || {
                    let c = match open(window, on) {
                        Ok(c) => c,
                        Err(e) => return tracing::warn!(code = e.code().0, "media controls unavailable"),
                    };
                    tracing::info!("media controls ready");
                    let mut shown = None;
                    while let Ok(first) = rx.recv() {
                        let now = rx.try_iter().last().unwrap_or(first);
                        if let Err(e) = show(&c, &now, &mut shown) { tracing::warn!(code = e.code().0, "media controls"); }
                    }
                })
                .ok()?;
            Some(Self(tx))
        }
    }

    impl MediaControls for Smtc {
        fn publish(&self, now: &NowPlaying) {
            let _ = self.0.send(now.clone());
        }
    }

    fn open(window: isize, on: impl Fn(MediaCommand) + Send + Sync + 'static) -> Result<Controls> {
        let interop = windows::core::factory::<Controls, ISystemMediaTransportControlsInterop>()?;
        // SAFETY: the host window lives as long as the process.
        let c: Controls = unsafe { interop.GetForWindow(HWND(window as *mut core::ffi::c_void)) }?;
        let on = Arc::new(on);
        let press = on.clone();
        c.ButtonPressed(&TypedEventHandler::<Controls, SystemMediaTransportControlsButtonPressedEventArgs>::new(move |_, args| {
            let Some(args) = args.as_ref() else { return Ok(()) };
            match args.Button()? {
                Button::Play => press(MediaCommand::Play),
                Button::Pause => press(MediaCommand::Pause),
                Button::Stop => press(MediaCommand::Stop),
                Button::Next => press(MediaCommand::Next),
                Button::Previous => press(MediaCommand::Previous),
                _ => {}
            }
            Ok(())
        }))?;
        c.PlaybackPositionChangeRequested(&TypedEventHandler::<Controls, PlaybackPositionChangeRequestedEventArgs>::new(move |_, args| {
            if let Some(args) = args.as_ref() { on(MediaCommand::Seek(args.RequestedPlaybackPosition()?.Duration as f64 / 1e7)); }
            Ok(())
        }))?;
        c.SetIsEnabled(false)?;
        Ok(c)
    }

    fn show(c: &Controls, now: &NowPlaying, shown: &mut Option<MediaMetadata>) -> Result<()> {
        let Some(meta) = now.meta.as_ref().filter(|_| now.state != MediaPlaybackState::Stopped) else {
            *shown = None;
            c.SetPlaybackStatus(MediaPlaybackStatus::Closed)?;
            let up = c.DisplayUpdater()?;
            up.ClearAll()?;
            up.Update()?;
            return c.SetIsEnabled(false);
        };
        c.SetIsEnabled(true)?;
        c.SetIsPlayEnabled(true)?;
        c.SetIsPauseEnabled(true)?;
        c.SetIsStopEnabled(true)?;
        c.SetIsNextEnabled(now.can_next)?;
        c.SetIsPreviousEnabled(now.can_prev)?;
        if shown.as_ref() != Some(meta) {
            let up = c.DisplayUpdater()?;
            up.ClearAll()?;
            up.SetType(MediaPlaybackType::Video)?;
            let v = up.VideoProperties()?;
            v.SetTitle(&HSTRING::from(&meta.title))?;
            v.SetSubtitle(&HSTRING::from(&meta.subtitle))?;
            // A picture that cannot be read leaves the title without one.
            let file = meta.poster_file.as_deref().and_then(|p| thumbnail(p).ok());
            let art = file.or_else(|| meta.poster_url.as_ref().and_then(|u| RandomAccessStreamReference::CreateFromUri(&Uri::CreateUri(&HSTRING::from(u)).ok()?).ok()));
            if let Some(art) = art { up.SetThumbnail(&art)?; }
            up.Update()?;
            *shown = Some(meta.clone());
        }
        let span = |s: f64| TimeSpan { Duration: (s.max(0.0) * 1e7) as i64 };
        if meta.duration_s > 0.0 {
            let t = SystemMediaTransportControlsTimelineProperties::new()?;
            t.SetStartTime(span(0.0))?;
            t.SetMinSeekTime(span(0.0))?;
            t.SetEndTime(span(meta.duration_s))?;
            t.SetMaxSeekTime(span(meta.duration_s))?;
            t.SetPosition(span(now.position_s.min(meta.duration_s)))?;
            c.UpdateTimelineProperties(&t)?;
        }
        c.SetPlaybackRate(if now.speed > 0.0 { now.speed } else { 1.0 })?;
        c.SetPlaybackStatus(if now.state == MediaPlaybackState::Playing { MediaPlaybackStatus::Playing } else { MediaPlaybackStatus::Paused })
    }

    /// The bytes and not the path: the shell never learns where they lie.
    fn thumbnail(path: &Path) -> std::result::Result<RandomAccessStreamReference, Box<dyn std::error::Error>> {
        if std::fs::metadata(path)?.len() > POSTER_MAX { return Err("too large".into()); }
        let bytes = std::fs::read(path)?;
        image::guess_format(&bytes)?;
        let stream = InMemoryRandomAccessStream::new()?;
        let w = DataWriter::CreateDataWriter(&stream)?;
        w.WriteBytes(&bytes)?;
        w.StoreAsync()?.get()?;
        w.DetachStream()?;
        stream.Seek(0)?;
        Ok(RandomAccessStreamReference::CreateFromStream(&stream)?)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Asks Windows itself; needs a desktop session.
        #[test]
        #[ignore = "real Windows media session"]
        fn smtc_live() {
            use windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager as Manager;
            use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, WINDOW_EX_STYLE, WS_OVERLAPPED};
            // SAFETY: a plain hidden window of a system class, gone with the test process.
            let hwnd = unsafe { CreateWindowExW(WINDOW_EX_STYLE(0), windows::core::w!("STATIC"), windows::core::w!("smtc"), WS_OVERLAPPED, 0, 0, 10, 10, None, None, None, None) }.unwrap();
            let (tx, rx) = mpsc::channel();
            let tx = std::sync::Mutex::new(tx);
            let s = Smtc::start(hwnd.0 as isize, move |c| tx.lock().unwrap().send(c).unwrap()).unwrap();
            let dir = std::env::temp_dir().join(format!("turkostream-smtc-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let pic = dir.join("p");
            image::RgbImage::from_pixel(60, 90, image::Rgb([200, 20, 20])).save_with_format(&pic, image::ImageFormat::Png).unwrap();
            let title = "TurkoStream SMTC denemesi";
            let meta = MediaMetadata::new(title, true, Some((1, 2)), "", Some(pic), 1200.0);
            s.publish(&NowPlaying { meta: Some(meta), state: MediaPlaybackState::Playing, position_s: 60.0, speed: 1.0, can_next: true, can_prev: false });
            let pump = |ms: u64| {
                use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, PeekMessageW, MSG, PM_REMOVE};
                let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
                while std::time::Instant::now() < end {
                    let mut m = MSG::default();
                    // SAFETY: `m` is a valid out-parameter on this thread.
                    while unsafe { PeekMessageW(&raw mut m, None, 0, 0, PM_REMOVE) }.as_bool() { unsafe { DispatchMessageW(&raw const m) }; }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            };
            pump(1500);
            let sessions = Manager::RequestAsync().unwrap().get().unwrap().GetSessions().unwrap();
            let ours = sessions.into_iter().find(|x| x.TryGetMediaPropertiesAsync().and_then(|a| a.get()).and_then(|p| p.Title()).is_ok_and(|t| t == title));
            let ours = ours.expect("Windows lists the session");
            let props = ours.TryGetMediaPropertiesAsync().unwrap().get().unwrap();
            assert_eq!(props.Subtitle().unwrap(), "S01 · B02");
            assert!(props.Thumbnail().is_ok(), "poster");
            let controls = ours.GetPlaybackInfo().unwrap().Controls().unwrap();
            assert!(controls.IsNextEnabled().unwrap() && !controls.IsPreviousEnabled().unwrap());
            assert_eq!(ours.GetTimelineProperties().unwrap().EndTime().unwrap().Duration, 12_000_000_000);
            assert!(ours.TryPauseAsync().unwrap().get().unwrap());
            assert!(ours.TrySkipNextAsync().unwrap().get().unwrap());
            assert!(ours.TryChangePlaybackPositionAsync(300 * 10_000_000).unwrap().get().unwrap());
            pump(500);
            let got: Vec<_> = rx.try_iter().collect();
            assert_eq!(got, [MediaCommand::Pause, MediaCommand::Next, MediaCommand::Seek(300.0)]);
            s.publish(&NowPlaying::default());
            pump(500);
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn playing(can_next: bool, can_prev: bool) -> NowPlaying {
        NowPlaying { meta: Some(MediaMetadata::new("Dexter", true, Some((1, 1)), "", None, 3000.0)), state: MediaPlaybackState::Playing, position_s: 10.0, speed: 1.0, can_next, can_prev }
    }

    #[test]
    fn only_public_posters_get_out() {
        assert_eq!(public_poster("https://image.tmdb.org/t/p/w500/abc.jpg").as_deref(), Some("https://image.tmdb.org/t/p/w500/abc.jpg"));
        assert_eq!(public_poster("https://images.metahub.space/poster/medium/tt0111161/img?api_key=SIR#x").as_deref(), Some("https://images.metahub.space/poster/medium/tt0111161/img"));
        for bad in [
            "http://image.tmdb.org/t/p/w500/abc.jpg",
            "https://api.ratingposterdb.com/SIR/imdb/poster-default/tt1.jpg?api_key=SIR",
            "https://user:SIR@image.tmdb.org/a.jpg",
            "https://image.tmdb.org.evil.io/a.jpg",
            "https://image.tmdb.org:8443/a.jpg",
            "https://evil.io/https://image.tmdb.org/a.jpg",
            "https://image.tmdb.org/a.jpg%0d%0aX: y",
            "https://image.tmdb.org/",
            r"C:\Users\emin\poster.jpg",
            "",
        ] {
            assert_eq!(public_poster(bad), None, "{bad}");
        }
    }

    #[test]
    fn titles_carry_no_address_path_or_key() {
        for ok in ["Dexter: Resurrection", "Face/Off", "9-1-1", "Çalıkuşu", "2:22"] { assert_eq!(clean_title(ok), ok); }
        for bad in [
            "https://cdn.torbox.app/dl?token=SIR", "video.mkv?token=SIR", r"C:\Users\emin\film.mkv", "/home/emin/film.mkv", r"\\nas\film.mkv",
            "https://h.io/SIR/manifest.json", "x?api_key=SIR", "", "   ",
        ] {
            assert_eq!(clean_title(bad), GENERIC_TITLE, "{bad}");
        }
        assert_eq!(clean_title(&"a".repeat(500)).chars().count(), 120);
        assert_eq!(local_title(r"C:\Users\emin\Videos\The.Matrix.1999.1080p.BluRay.x264.mkv"), "The Matrix");
        assert_eq!(local_title(r"D:\Tatil videosu.mp4"), "Tatil videosu");
        assert_eq!(local_title("https://cdn.torbox.app/dl/film.mkv?token=SIR"), GENERIC_TITLE);
    }

    #[test]
    fn a_whole_snapshot_hides_secrets() {
        let m = MediaMetadata::new("Dizi", true, Some((2, 5)), "https://api.ratingposterdb.com/SIR/tt1.jpg?api_key=SIR", None, f64::NAN);
        assert_eq!((m.subtitle.as_str(), m.duration_s, m.poster_url.as_deref()), ("S02 · B05", 0.0, None));
        let l = MediaMetadata::local(r"C:\Users\emin\Videos\Film.2024.mkv", 10.0);
        let text = format!("{m:?}{l:?}");
        for s in ["SIR", "emin", "ratingposterdb", "Users"] { assert!(!text.contains(s), "{s}: {text}"); }
        assert_eq!(MediaMetadata::new("F", false, None, "", None, 1.0).subtitle, "Film");
        assert_eq!(MediaMetadata::new("D", true, Some((0, 7)), "", None, 1.0).subtitle, "Bölüm 7");
    }

    #[test]
    fn commands_become_player_actions() {
        use MediaCommand as C;
        let all = playing(true, true);
        for (cmd, catalog, want) in [
            (C::Play, true, Action::SetPause(false)),
            (C::Pause, true, Action::SetPause(true)),
            (C::Toggle, true, Action::TogglePause),
            (C::Stop, true, Action::Close),
            (C::Next, true, Action::NextEpisode),
            (C::Previous, true, Action::PrevEpisode),
            (C::Next, false, Action::NextFile),
            (C::Previous, false, Action::PrevFile),
            (C::Seek(42.0), true, Action::SeekTo(42.0)),
        ] {
            assert_eq!(action(cmd, &all, catalog), Some(want), "{cmd:?}");
        }
        assert_eq!((action(C::Next, &playing(false, true), true), action(C::Previous, &playing(true, false), true)), (None, None));
        for t in [f64::NAN, -1.0, 9999.0] { assert_eq!(action(C::Seek(t), &all, true), None); }
        for cmd in [C::Play, C::Toggle, C::Stop, C::Next, C::Seek(1.0)] {
            assert_eq!(action(cmd, &NowPlaying::default(), true), None, "boşta {cmd:?}");
            assert_eq!(action(cmd, &NowPlaying { state: MediaPlaybackState::Stopped, ..all.clone() }, true), None);
        }
    }
}
