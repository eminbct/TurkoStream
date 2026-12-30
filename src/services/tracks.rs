use std::sync::atomic::{AtomicI64, Ordering};

use serde::Deserialize;

use crate::error::{LogErr, MpvError};
use crate::mpv::player::MpvPlayer;

/// One entry of mpv's `track-list`, deserialised straight from its JSON.
///
/// `title`, `lang` and `external-filename` are absent rather than empty when a
/// track does not carry them, hence `default` on each; `selected` and
/// `external` arrive as real JSON booleans, not the "yes" the per-field string
/// reads returned. Every other key mpv emits (`src-id`, `demux-*`,
/// `metadata`, …) is ignored.
#[derive(Clone, Deserialize)]
pub struct TrackInfo {
    pub id: i64,
    #[serde(rename = "type")]
    pub track_type: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub lang: String,
    #[serde(default)]
    pub selected: bool,
    #[serde(default)]
    pub forced: bool,
    #[serde(default)]
    pub external: bool,
    #[serde(default, rename = "external-filename")]
    pub external_filename: String,
    #[serde(default)]
    pub codec: String,
    /// Audio only: mpv's layout name ("stereo", "5.1(side)") and channel count.
    #[serde(default, rename = "demux-channels")]
    pub channels: String,
    #[serde(default, rename = "demux-channel-count")]
    pub channel_count: i64,
    /// The stream's index inside its file (ffmpeg's `0:<i>`).
    #[serde(default, rename = "ff-index")]
    pub ff_index: Option<i64>,
}

/// Parse mpv's `track-list` JSON. Split out so the shape can be tested against
/// real mpv output without an mpv instance.
fn parse_track_list(json: &str) -> Vec<TrackInfo> {
    match serde_json::from_str(json) {
        Ok(tracks) => tracks,
        Err(e) => {
            // An empty panel with nothing in the log is the worst outcome: the
            // shape mpv sends is what this parser is pinned to, so if it ever
            // changes the reason has to be visible.
            tracing::warn!(error = %e, "track-list: could not be parsed");
            Vec::new()
        }
    }
}

/// Whether selecting a subtitle track should issue a zero-offset seek
/// (`seek 0 relative+exact`) to flush/preroll demuxer subtitle packets.
fn needs_demuxer_refresh_seek(embedded: bool, remote: bool, seekable: bool) -> bool {
    embedded && remote && seekable
}

/// The track the user sees as the second subtitle (`secondary-sid`), 0 for
/// none. While set, the hidden pins of `bridge::subtitle::live` leave that mpv
/// slot alone (`bridge::subtitle::dual`).
static USER_SECONDARY: AtomicI64 = AtomicI64::new(0);

pub(crate) fn user_secondary() -> Option<i64> {
    Some(USER_SECONDARY.load(Ordering::SeqCst)).filter(|id| *id > 0)
}

/// Returns the track that was shown before.
pub(crate) fn set_user_secondary(id: Option<i64>) -> Option<i64> {
    Some(USER_SECONDARY.swap(id.unwrap_or(0), Ordering::SeqCst)).filter(|id| *id > 0)
}

// mpv marks both sid and secondary-sid selected. Only sid owns the UI,
// replacement checks and manual sync. Demuxer pins use the explicit ids.
pub(crate) fn primary_subtitle(tracks: &mut [TrackInfo], sid: Option<i64>) {
    for track in tracks.iter_mut().filter(|t| t.track_type == "sub") {
        track.selected = sid == Some(track.id);
    }
}

pub struct TracksService;

impl TrackInfo {
    pub fn forced_only(&self) -> bool {
        self.forced || [&self.title, &self.lang].iter().any(|v| {
            v.to_lowercase().split(|c: char| !c.is_alphanumeric())
                .any(|w| matches!(w, "forced" | "signs" | "zorunlu" | "songs" | "song" | "lyrics" | "karaoke" | "şarkı" | "işaretler" | "yorum" | "commentary"))
        })
    }
}

impl TracksService {
    /// mpv serialises node-typed properties as JSON when they are read as a
    /// string, so the whole list arrives in a single FFI round-trip. Reading it
    /// field by field cost 8 calls per track — 161 for a 20-track file — each
    /// allocating a `CString` going in, a `strdup` inside mpv and a `String`
    /// coming back out, and `get_all` runs on every panel open and every track
    /// change.
    pub fn get_all(mpv: &MpvPlayer) -> Vec<TrackInfo> {
        let mut tracks = mpv.get_property_string("track-list")
            .map(|json| parse_track_list(&json))
            .unwrap_or_default();
        if tracks.iter().any(|t| t.track_type == "sub") {
            primary_subtitle(&mut tracks, mpv.get::<i64>("sid").ok());
        }
        tracks
    }

    pub fn select_subtitle(mpv: &MpvPlayer, id: i64) -> Result<(), MpvError> {
        if id < 0 {
            mpv.set::<&str>("sid", "no")
        } else {
            if mpv.get::<i64>("secondary-sid").ok() == Some(id) {
                let _ = mpv.set::<&str>("secondary-sid", "no");
                if user_secondary() == Some(id) {
                    set_user_secondary(None);
                }
            }
            mpv.set::<&str>("sid", &id.to_string())?;
            mpv.set::<&str>("sub-visibility", "yes")?;
            Self::refresh_after_pick(mpv, id);
            Ok(())
        }
    }

    /// A remote embedded subtitle that was just selected has no packets before
    /// the read position: have mpv read them.
    pub fn refresh_after_pick(mpv: &MpvPlayer, id: i64) {
        let embedded = Self::get_all(mpv)
            .iter()
            .any(|t| t.track_type == "sub" && t.id == id && !t.external);
        let remote = mpv.get::<bool>("demuxer-via-network").unwrap_or(false);
        let seekable = mpv.get::<bool>("seekable").unwrap_or(false);
        if needs_demuxer_refresh_seek(embedded, remote, seekable) {
            crate::bridge::motion::note_seek();
            mpv.command(&["seek", "0", "relative+exact"])
                .log_err("refresh embedded subtitle demuxer");
        }
    }

    pub fn select_audio(mpv: &MpvPlayer, id: i64) -> Result<(), MpvError> {
        mpv.set::<&str>("aid", &id.to_string())
    }

    pub fn load_subtitle(mpv: &MpvPlayer, path: &str) -> Result<(), MpvError> {
        mpv.command(&["sub-add", path, "select"])?;
        mpv.set::<&str>("sub-visibility", "yes")
    }

    pub fn set_subtitle_delay(mpv: &MpvPlayer, seconds: f64) -> Result<(), MpvError> {
        mpv.set("sub-delay", seconds)
    }

    /// `seconds` is the user's delay; Vision's filter latency is taken off on top.
    pub fn set_audio_delay(mpv: &MpvPlayer, seconds: f64) -> Result<(), MpvError> {
        mpv.set("audio-delay", crate::services::fusion::mpv_delay(seconds, crate::services::vision::audio_compensation(), crate::services::fusion::fusion_delay()))
    }

    pub fn set_sub_style(mpv: &MpvPlayer, style: &SubStyle) -> Result<(), MpvError> {
        mpv.set::<&str>("sub-font", &style.font)?;
        mpv.set("sub-font-size", f64::from(style.size))?;
        mpv.set::<&str>("sub-color", &style.color)?;
        mpv.set::<&str>("sub-border-color", &style.border_color)?;
        mpv.set("sub-border-size", f64::from(style.border_size))?;
        mpv.set("sub-pos", f64::from(style.position))?;
        mpv.set::<&str>("sub-bold", if style.bold { "yes" } else { "no" })?;
        // A plain black drop shadow (offset in pixels; 0 = off). Cheap — mpv
        // rasterizes it only when the subtitle text changes, not per frame.
        mpv.set("sub-shadow-offset", f64::from(style.shadow))?;
        mpv.set::<&str>("sub-shadow-color", "#000000")?;
        Ok(())
    }
}

#[derive(Clone)]
pub struct SubStyle {
    pub font: String,
    pub size: u32,
    pub color: String,
    pub border_color: String,
    pub border_size: u32,
    pub position: u32,
    pub bold: bool,
    pub shadow: u32,
}

#[cfg(test)]
mod tests {
    use super::parse_track_list;

    /// Real `track-list` output from libmpv, captured from a Matroska file
    /// muxed with one video track, two audio tracks (one titled, one not) and
    /// two subtitle tracks. Trimmed only of the keys this parser ignores.
    const REAL: &str = r#"[
      {"id":1,"type":"video","src-id":1,"image":false,"default":false,"external":false,
       "selected":true,"ff-index":0,"decoder":"h264","codec":"h264"},
      {"id":1,"type":"audio","src-id":2,"title":"Japanese 5.1","lang":"jpn","default":true,
       "external":false,"selected":true,"ff-index":1,"codec":"aac"},
      {"id":2,"type":"audio","src-id":3,"lang":"eng","default":false,"external":false,
       "selected":false,"ff-index":2,"codec":"aac"},
      {"id":1,"type":"sub","src-id":4,"title":"Forced","lang":"por","default":true,
       "external":false,"selected":true,"ff-index":3,"codec":"subrip"},
      {"id":2,"type":"sub","src-id":5,"lang":"eng","default":false,"external":false,
       "selected":false,"ff-index":4,"codec":"subrip"}
    ]"#;

    #[test]
    fn reads_every_track_from_real_mpv_output() {
        let tracks = parse_track_list(REAL);
        assert_eq!(tracks.len(), 5);
        let types: Vec<&str> = tracks.iter().map(|t| t.track_type.as_str()).collect();
        assert_eq!(types, ["video", "audio", "audio", "sub", "sub"]);
        // mpv numbers ids per type, which is what `aid`/`sid` expect.
        assert_eq!(tracks[1].id, 1);
        assert_eq!(tracks[2].id, 2);
    }

    #[test]
    fn absent_title_and_lang_read_as_empty_rather_than_failing() {
        // mpv omits these keys entirely instead of sending empty strings.
        let tracks = parse_track_list(REAL);
        assert_eq!(tracks[0].title, "");
        assert_eq!(tracks[0].lang, "");
        assert_eq!(tracks[1].title, "Japanese 5.1");
        assert_eq!(tracks[2].lang, "eng");
    }

    #[test]
    fn selection_and_external_are_json_booleans() {
        // Read field by field these came back as the string "yes"; in the JSON
        // they are real booleans, and reading them as strings would be wrong.
        let tracks = parse_track_list(REAL);
        assert!(tracks[1].selected);
        assert!(!tracks[2].selected);
        assert!(tracks.iter().all(|t| !t.external));
        assert!(tracks.iter().all(|t| t.external_filename.is_empty()));
    }

    #[test]
    fn op12_hidden_source_never_marks_two_subtitles() {
        let mut tracks = parse_track_list(REAL);
        tracks[4].selected = true;
        tracks[4].external = true;
        let id = tracks[4].id;
        for sid in [Some(id), None, Some(tracks[3].id)] {
            super::primary_subtitle(&mut tracks, sid);
            assert_eq!(tracks.iter().filter(|t| t.track_type == "sub" && t.selected)
                .map(|t| t.id).collect::<Vec<_>>(), sid.into_iter().collect::<Vec<_>>());
            assert!(tracks[1].selected);
        }
    }

    #[test]
    #[ignore = "requires libmpv and visual-main.mkv in isolated TEMP"]
    fn op12_libmpv_hidden_secondary_survives_translation_replacement() {
        use super::{MpvPlayer, TracksService};
        let m = MpvPlayer::headless_for_test(&[]).unwrap();
        let video = std::env::temp_dir().join("visual-main.mkv");
        assert!(video.is_file());
        m.command(&["loadfile", video.to_str().unwrap()]).unwrap();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while m.wait_event(0.05).event_id != crate::mpv::types::MPV_EVENT_FILE_LOADED {
            assert!(std::time::Instant::now() < until);
        }
        let dir = std::env::temp_dir().join(format!("ts-sids-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let add = |name: &str| {
            let path = dir.join(name);
            std::fs::write(&path, "1\n00:00:00,000 --> 00:00:04,000\nTest\n").unwrap();
            m.command(&["sub-add", path.to_str().unwrap(), "auto"]).unwrap();
            TracksService::get_all(&m).into_iter().find(|t| t.external_filename.ends_with(name)).unwrap().id
        };
        let source = add("source.srt");
        let first = add("first.srt");
        TracksService::select_subtitle(&m, first).unwrap();
        m.set::<&str>("secondary-sub-visibility", "no").unwrap();
        m.set::<&str>("secondary-sid", &source.to_string()).unwrap();
        let selected = || TracksService::get_all(&m).into_iter().filter(|t| t.track_type=="sub" && t.selected)
            .map(|t| t.id).collect::<Vec<_>>();
        assert_eq!(selected(), [first]);
        let next = add("translation.srt");
        TracksService::select_subtitle(&m, next).unwrap();
        m.command(&["sub-remove", &first.to_string()]).unwrap();
        assert_eq!(selected(), [next]);
        assert_eq!(m.get::<i64>("secondary-sid").ok(), Some(source));
        assert!(!m.get::<bool>("secondary-sub-visibility").unwrap());
        TracksService::select_subtitle(&m, -1).unwrap();
        assert!(selected().is_empty());
        drop(m);
        for name in ["source.srt", "first.srt", "translation.srt"] { std::fs::remove_file(dir.join(name)).unwrap(); }
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn an_added_external_subtitle_carries_its_filename() {
        let tracks = parse_track_list(
            r#"[{"id":3,"type":"sub","external":true,"selected":true,
                 "external-filename":"C:\\videos\\movie.pt.srt","codec":"subrip"}]"#,
        );
        assert_eq!(tracks.len(), 1);
        assert!(tracks[0].external);
        assert_eq!(tracks[0].external_filename, r"C:\videos\movie.pt.srt");
    }

    #[test]
    fn nothing_playing_yields_no_tracks() {
        assert!(parse_track_list("[]").is_empty());
    }

    #[test]
    fn malformed_output_yields_no_tracks_instead_of_panicking() {
        assert!(parse_track_list("not json").is_empty());
        assert!(parse_track_list(r#"[{"type":"sub"}]"#).is_empty(), "id is required");
    }

    #[test]
    fn demuxer_refresh_seek_only_for_embedded_remote_seekable() {
        use super::needs_demuxer_refresh_seek;
        assert!(needs_demuxer_refresh_seek(true, true, true));
        assert!(!needs_demuxer_refresh_seek(false, true, true));
        assert!(!needs_demuxer_refresh_seek(true, false, true));
        assert!(!needs_demuxer_refresh_seek(true, true, false));
        assert!(!needs_demuxer_refresh_seek(false, false, false));
    }
}
