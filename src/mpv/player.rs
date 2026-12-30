use std::ffi::{c_void, CStr, CString};
use std::os::raw::{c_char, c_int};
use std::ptr;
use std::sync::Arc;


use super::ffi::MpvFfi;
use super::types::{MpvEvent, MPV_FORMAT_DOUBLE, MPV_FORMAT_FLAG, MPV_FORMAT_INT64};
use crate::error::{LogErr, MpvError};

type MpvHandle = *mut c_void;

/// Hardware decoding: `auto-safe` everywhere, which prefers the zero-copy
/// interops — D3D11VA on Windows, VAAPI on Intel/AMD, NVDEC on NVIDIA — and
/// never moves a frame through system memory when it does not have to. mpv
/// falls back on its own when no interop loads, so this is safe on a machine
/// with no usable GPU decoder.
///
/// Windows used to be `auto-copy-safe` here, copying every decoded frame back
/// to system memory and up again. That was not a Windows limitation but a
/// consequence of the old video path: the render API borrowed the UI's context,
/// which Slint creates as GLES, and mpv's DX↔GL interop is not exposed on a
/// GLES context. Now that mpv owns its window it picks its own context and the
/// copy is gone.
const HWDEC: &str = "auto-safe";

/// Safe wrapper around a libmpv instance.
pub struct MpvPlayer {
    pub(crate) refresh: std::sync::Mutex<crate::services::video::Refresh>,
    pub(crate) dumps: crate::services::smartskip::dumps::Dumps,
    ffi: Arc<MpvFfi>,
    handle: MpvHandle,
}

// mpv API is thread-safe: commands/properties from any thread,
// mpv_wait_event from one dedicated thread.
unsafe impl Send for MpvPlayer {}
unsafe impl Sync for MpvPlayer {}

/// Default browser-like User-Agent for HTTP streams when the plugin does not
/// supply its own `User-Agent` header.
pub(crate) const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

impl MpvPlayer {
    /// Create the mpv instance, wired to whichever video path this platform uses.
    ///
    /// Windows hands over `video_window`, the HWND of the host window, and mpv
    /// opens its own child inside it with the ordinary `vo=gpu`: it decodes,
    /// scales and presents on its own thread, against its own swap chain, and
    /// the UI never repaints for a video frame. Zero-copy hardware decoding
    /// comes with it, because mpv is on a context it chose rather than borrowing
    /// the UI's.
    ///
    /// Everywhere else `video_window` is `None` and the render API is used
    /// instead (`vo=libmpv`, see `crate::video_render`): mpv draws into the
    /// framebuffer under the Slint UI, which costs the UI a repaint per frame
    /// but is the only path Wayland offers.
    pub fn new(video_window: Option<i64>) -> Result<Self, MpvError> {
        Self::with_device(MpvFfi::init()?, video_window, None)
    }

    pub(crate) fn with_device(library: Arc<MpvFfi>, video_window: Option<i64>, adapter: Option<&str>) -> Result<Self, MpvError> {
        let ffi = library.as_ref();
        let handle = unsafe { (ffi.create)() };
        if handle.is_null() {
            return Err(MpvError::api(-1, "mpv_create returned null"));
        }


        // Pre-init options — mpv only reads these before `mpv_initialize`.
        //
        // `wid` first and by itself, because it is the one option here that is
        // not a string: it decides whether mpv owns a window at all, and every
        // option below reads differently depending on the answer.
        if let Some(hwnd) = video_window {
            if let Err(error) = Self::set_option_raw(ffi, handle, "wid", MPV_FORMAT_INT64, (&raw const hwnd).cast()) {
                unsafe { (ffi.terminate_destroy)(handle) };
                return Err(error);
            }
        }
        for (k, v) in [
            ("load-scripts", "no"),
            ("ytdl", "no"),
            // With a window of its own mpv uses its normal output; without one,
            // the render API needs the embeddable `libmpv` vo.
            //
            // `gpu-next` first, and not only for what libplacebo brings to the
            // picture — better scaling, HDR tone mapping, Dolby Vision. It is
            // also cheaper here, measured: 0.02 of a core against 0.13 for
            // `gpu` on 4K, and 0.05 against 0.07 on 1080p.
            //
            // The list is mpv's own fallback syntax. The shipped libmpv has
            // `gpu-next`, but an unknown vo is a hard failure at
            // `mpv_initialize`, and a player that will not start is a poor
            // trade for a renderer that is merely better.
            ("vo", if video_window.is_some() { "gpu-next,gpu" } else { "libmpv" }),
            // Keep the compiled shaders between runs.
            //
            // libplacebo builds them on first use, and with nowhere to put them
            // it builds them again on every launch — measured, 1.3 seconds
            // between the file being handed to mpv and the first frame
            // appearing, against 0.26 for the same file in the WebView build.
            // The cost is paid once and the picture is unchanged.
            //
            // `yes` alone persists nothing for libmpv: with no config dir mpv
            // logs `cache path: '' -> '-'` and keeps the cache in memory only,
            // so the folder below is what makes it survive a restart. It also
            // takes the compile stalls out of Vision profile switches (720p
            // fullscreen, dropped frames per switch: 10/7/2 without, 3/0/1 warm).
            ("gpu-shader-cache", "yes"),
            ("hls-bitrate", "max"),
            ("cache", "yes"),
            ("demuxer-max-bytes", &crate::bridge::playback::FORWARD_BUFFER.to_string()),
            ("demuxer-readahead-secs", crate::bridge::playback::READAHEAD_S),
            ("cache-secs", crate::bridge::playback::READAHEAD_S),
            ("demuxer-mkv-subtitle-preroll", "yes"),
            ("demuxer-mkv-subtitle-preroll-secs", "2"),
            ("stream-buffer-size", "1MiB"),
            ("network-timeout", "15"),
            ("stream-lavf-o", "reconnect=1,reconnect_streamed=1,reconnect_delay_max=5,multiple_requests=1"),
            ("user-agent", DEFAULT_USER_AGENT),
        ] {
            Self::set_option_string_raw(ffi, handle, k, v);
        }
        let cache = crate::brand::data_dir().join("shader-cache");
        if std::fs::create_dir_all(&cache).is_ok() {
            Self::set_option_string_raw(ffi, handle, "gpu-shader-cache-dir", &cache.to_string_lossy());
        }

        // Frame timing, and only where mpv owns a window.
        //
        // Left at the default (`video-sync=audio`), mpv times frames off the
        // audio clock and the vo presents each one at the next vsync it happens
        // to land on: 24fps content on a 60Hz screen then gets shown 3
        // refreshes, 2 refreshes, 3, 2 — the uneven cadence that reads as
        // judder on a slow pan. `display-resample` instead locks the video
        // clock to the display's refresh and resamples the audio to match, and
        // `interpolation` + `tscale=oversample` blend across what is left.
        //
        // All three stand on mpv knowing when the display flips. In a window of
        // its own it is told by the swap chain, like any player. Under the
        // render API it is told only what `crate::video_render` reports from
        // inside Slint's rendering notifier, and that is not a vsync: measured
        // under GNOME on a 60Hz screen, mpv settled on 57.5Hz and then spent
        // the difference dropping and mistiming frames — 11 dropped and 22
        // mistimed in twenty seconds of 4K, over one hitch a second, with or
        // without interpolation. Timed off the audio clock the same clip drops
        // and mistimes nothing. A cadence that is only 3:2 plays; one that
        // stumbles every second does not.
        // `video-sync=display-resample` locks playback to the display's refresh
        // and resamples audio to match. `interpolation` starts off and is
        // switched on dynamically by `bridge::video::sync_interpolation` only
        // when the display refresh is not an integer multiple of the video fps
        // (e.g. 24p on 60 Hz), avoiding temporal blending overhead and VRAM
        // ring-buffer cost on 120/144/240 Hz displays.
        if video_window.is_some() {
            for (k, v) in [
                // Explicitly request DXGI flip-model swapchain (required for
                // Windows MPO / Independent Flip when the fullscreen overlay is cloaked).
                #[cfg(windows)]
                ("d3d11-flip", "yes"),
                ("video-sync", "display-resample"),
                ("interpolation", "no"),
                ("tscale", "oversample"),
                // The scaler under every Vision profile. `scale` is the one that
                // differs from mpv's default; the rest are pinned so a libmpv
                // update cannot move them.
                ("scale", "ewa_lanczossharp"),
                // Unset it follows `scale`, and polar chroma is no better than
                // this one while it takes 4K from 0.69 to 1.02 ms a frame.
                ("cscale", "lanczos"),
                ("dscale", "hermite"),
                ("correct-downscaling", "yes"),
                ("linear-downscaling", "yes"),
            ] {
                Self::set_option_string_raw(ffi, handle, k, v);
            }
            for (k, v) in crate::services::video::ab_mpv_options() {
                Self::set_option_string_raw(ffi, handle, k, v);
            }
        }

        if let Some(name) = adapter {
            if !Self::set_option_string_raw(ffi, handle, "gpu-api", "d3d11")
                || !Self::set_option_string_raw(ffi, handle, "d3d11-adapter", name)
            {
                unsafe { (ffi.terminate_destroy)(handle) };
                return Err(MpvError::api(-1, "D3D11 adapter"));
            }
        }
        let rc = unsafe { (ffi.initialize)(handle) };
        if rc < 0 {
            unsafe { (ffi.terminate_destroy)(handle) };
            return Err(MpvError::api(rc, "mpv_initialize"));
        }

        let player = Self { handle, ffi: library, refresh: Default::default(), dumps: Default::default() };

        // Post-init configuration. These exist in every libmpv build, and a
        // failure here means the instance is not the one this player expects.
        player.set::<&str>("hwdec", HWDEC)?;
        player.set::<&str>("osd-level", "0")?;
        player.set::<&str>("keep-open", "yes")?;
        player.set::<&str>("idle", "yes")?;
        player.set::<&str>("input-default-bindings", "no")?;
        player.set::<&str>("input-vo-keyboard", "no")?;
        player.set::<&str>("sub-auto", "fuzzy")?;
        // mpv does not verify TLS peers unless told to (its default is `no`):
        // measured, a self-signed host was read without complaint.
        player.set::<&str>("tls-verify", "yes")?;

        // The on-screen controller is a Lua script belonging to mpv's own
        // player, so a libmpv built without the cplayer — which is how some
        // distributions and the Flatpak ship it — has no `osc` option to reject.
        // Turning it off is still right wherever it exists, but a build that
        // could never have drawn one is no reason to refuse to start.
        player.set::<&str>("osc", "no").log_err("disable mpv on-screen controller");


        Ok(player)
    }

    /// A second, windowless instance for seek-bar previews (thumbfast's idea,
    /// in-process): no audio, no subtitles, no output, software decoding on two
    /// threads so the main player's GPU decoder and cores are left alone,
    /// keyframe-only seeks, a demuxer cache of 1 MiB and no read-ahead. It keeps
    /// one connection and the container index between previews, where an
    /// ffmpeg child paid ~2 s process start and the index read on every one.
    pub fn new_thumbnailer() -> Result<Self, MpvError> {
        Self::headless(&[("vd-lavc-fast", "yes"), ("vd-lavc-skiploopfilter", "all"), ("sws-scaler", "fast-bilinear")])
    }

    /// The headless player for Audio Fusion's frame fingerprints: the
    /// thumbnailer's without its picture shortcuts. `vd-lavc-fast` and
    /// `skiploopfilter=all` change the decoded pixels (no in-loop deblocking),
    /// so its features would differ from the live, standard decode (1.3).
    /// `hls-bitrate=min`: the 16×16 grey fingerprint needs no 1080p variant
    /// (RecTV: 36 s of reference took 38 s at the top variant, matching
    /// 15 ms); a progressive file has one rendition and is unaffected.
    pub fn new_fingerprint_reader() -> Result<Self, MpvError> {
        Self::headless(&Self::FINGERPRINT_OPTS)
    }

    // With video-sync=desync libmpv still clocks untimed output at 1x.
    // "audio" with aid=no lets untimed drain every frame without a clock.
    // The headless base has no cache and no read-ahead (the thumbnailer's
    // single-frame reads): a reference range decoded untimed then waited on
    // every HLS segment request in turn. A bounded 16 MiB read-ahead keeps
    // the next segments in flight; 4 decode threads for the 1-2 low-variant
    // ranges. The UA is the main player's (a libmpv UA is refused by some
    // CDNs); a source's own UA replaces it (`fusion_visual::RefReader`).
    pub(crate) const FINGERPRINT_OPTS: [(&'static str, &'static str); 11] = [
        ("video-sync", "audio"),
        ("framedrop", "no"),
        ("vd-lavc-fast", "no"),
        ("vd-lavc-skiploopfilter", "default"),
        ("hls-bitrate", "min"),
        ("cache", "yes"),
        ("demuxer-max-bytes", "16MiB"),
        ("demuxer-readahead-secs", "20"),
        ("vd-lavc-threads", "4"),
        ("user-agent", DEFAULT_USER_AGENT),
        // A dropped connection resumes instead of failing the whole range.
        ("stream-lavf-o", "reconnect=1,reconnect_streamed=1,reconnect_delay_max=2,multiple_requests=1"),
    ];

    #[cfg(test)]
    pub(crate) fn headless_for_test(opts: &[(&str, &str)]) -> Result<Self, MpvError> {
        Self::headless(opts)
    }

    pub(crate) fn headless(picture: &[(&str, &str)]) -> Result<Self, MpvError> {
        Self::headless_with(MpvFfi::init()?, picture)
    }

    pub(crate) fn headless_with(library: Arc<MpvFfi>, picture: &[(&str, &str)]) -> Result<Self, MpvError> {
        let ffi = library.as_ref();
        let handle = unsafe { (ffi.create)() };
        if handle.is_null() {
            return Err(MpvError::api(-1, "mpv_create returned null"));
        }
        for (k, v) in [
            ("config", "no"),
            ("load-scripts", "no"),
            ("ytdl", "no"),
            ("vo", "null"),
            ("ao", "null"),
            ("aid", "no"),
            ("sid", "no"),
            ("hwdec", "no"),
            ("vd-lavc-threads", "2"),
            ("video-sync", "desync"),
            ("hr-seek", "no"),
            ("cache", "no"),
            ("demuxer-max-bytes", "1MiB"),
            ("demuxer-max-back-bytes", "0"),
            ("demuxer-readahead-secs", "0"),
            ("pause", "yes"),
            ("idle", "yes"),
            ("keep-open", "always"),
            ("network-timeout", "10"),
            ("tls-verify", "yes"),
            ("input-default-bindings", "no"),
            ("osc", "no"),
        ]
        .iter()
        .chain(picture)
        {
            Self::set_option_string_raw(ffi, handle, k, v);
        }
        let rc = unsafe { (ffi.initialize)(handle) };
        if rc < 0 {
            unsafe { (ffi.terminate_destroy)(handle) };
            return Err(MpvError::api(rc, "mpv_initialize"));
        }
        Ok(Self { handle, ffi: library, refresh: Default::default(), dumps: Default::default() })
    }

    /// The current video frame after the filter chain (`screenshot-raw video`),
    /// swizzled directly from mpv's BGR0 buffer into an RGBA pixel buffer in
    /// one pass (no intermediate `Vec<u8>` copy).
    pub fn screenshot_raw_rgba(&self) -> Result<slint::SharedPixelBuffer<slint::Rgba8Pixel>, MpvError> {
        use super::types::{MpvNode, MPV_FORMAT_BYTE_ARRAY, MPV_FORMAT_NODE_MAP, MPV_FORMAT_STRING};
        let ffi = &self.ffi;
        let args = [c"screenshot-raw".as_ptr(), c"video".as_ptr(), ptr::null()];
        let mut node = std::mem::MaybeUninit::<MpvNode>::zeroed();
        let rc = unsafe { (ffi.command_ret)(self.handle, args.as_ptr(), node.as_mut_ptr()) };
        if rc < 0 {
            return Err(MpvError::api(rc, "screenshot-raw"));
        }
        let mut node = unsafe { node.assume_init() };
        let (mut w, mut h, mut stride, mut fmt, mut data) = (0i64, 0i64, 0i64, String::new(), None::<&[u8]>);
        if node.format == MPV_FORMAT_NODE_MAP {
            // SAFETY: a node map from mpv: `num` keys and values, valid until
            // `free_node_contents` below.
            unsafe {
                let list = &*node.u.list;
                for i in 0..list.num.max(0) as usize {
                    let k = CStr::from_ptr(*list.keys.add(i)).to_string_lossy();
                    let v = &*list.values.add(i);
                    match (k.as_ref(), v.format) {
                        ("w", MPV_FORMAT_INT64) => w = v.u.int64,
                        ("h", MPV_FORMAT_INT64) => h = v.u.int64,
                        ("stride", MPV_FORMAT_INT64) => stride = v.u.int64,
                        ("format", MPV_FORMAT_STRING) => fmt = CStr::from_ptr(v.u.string).to_string_lossy().into_owned(),
                        ("data", MPV_FORMAT_BYTE_ARRAY) => data = Some(std::slice::from_raw_parts((*v.u.ba).data.cast::<u8>(), (*v.u.ba).size)),
                        _ => {}
                    }
                }
            }
        }
        let out = match data {
            Some(d) if fmt == "bgr0" && w > 0 && h > 0 && stride >= w * 4 && d.len() as i64 >= stride * h => {
                let (wu, hu, stride) = (w as usize, h as usize, stride as usize);
                let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(w as u32, h as u32);
                let dst = buf.make_mut_bytes();
                for (row_idx, row) in d.chunks(stride).take(hu).enumerate() {
                    let src_row = &row[..wu * 4];
                    let dst_row = &mut dst[row_idx * wu * 4..(row_idx + 1) * wu * 4];
                    for (s, t) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                        t[0] = s[2];
                        t[1] = s[1];
                        t[2] = s[0];
                        t[3] = 255;
                    }
                }
                Ok(buf)
            }
            _ => Err(MpvError::api(-1, &format!("screenshot-raw: unusable frame {w}x{h} stride {stride} {fmt}"))),
        };
        unsafe { (ffi.free_node_contents)(&raw mut node) };
        out
    }

    /// GPU time `(per source frame, per redraw)`, without the `map frame`
    /// hwdec upload pass. GPU Motion's search runs once per source frame too.
    pub fn vo_passes_ms(&self) -> Option<(f64, f64)> {
        let [fresh, redraw, motion] = self.vo_pass_lists()?;
        Some((fresh? + motion.unwrap_or_default(), redraw.unwrap_or_default()))
    }

    /// GPU time of libplacebo's motion search for the last frame. `None` when
    /// it did not run: the proof that GPU Motion works.
    pub fn vo_motion_ms(&self) -> Option<f64> {
        self.vo_pass_lists()?[2]
    }

    /// `fresh`, `redraw` and `motion` of `vo-passes` in ms, `None` for an empty
    /// one, read via `MPV_FORMAT_NODE` (avoiding JSON formatting inside libmpv
    /// and JSON parsing in Rust).
    fn vo_pass_lists(&self) -> Option<[Option<f64>; 3]> {
        use super::types::{MpvNode, MPV_FORMAT_NODE, MPV_FORMAT_NODE_ARRAY, MPV_FORMAT_NODE_MAP, MPV_FORMAT_STRING};
        let ffi = &self.ffi;
        let mut node = std::mem::MaybeUninit::<MpvNode>::zeroed();
        let rc = unsafe { (ffi.get_property)(self.handle, c"vo-passes".as_ptr(), MPV_FORMAT_NODE, node.as_mut_ptr().cast()) };
        if rc < 0 {
            return None;
        }
        let mut node = unsafe { node.assume_init() };
        let sum_passes = |arr: &MpvNode, skip_map: bool| -> (usize, f64) {
            if arr.format != MPV_FORMAT_NODE_ARRAY {
                return (0, 0.0);
            }
            // SAFETY: `arr.u.list` is valid until `free_node_contents`.
            let list = unsafe { &*arr.u.list };
            let count = list.num.max(0) as usize;
            let mut total_ns = 0.0;
            for i in 0..count {
                let item = unsafe { &*list.values.add(i) };
                if item.format != MPV_FORMAT_NODE_MAP {
                    continue;
                }
                let map = unsafe { &*item.u.list };
                let mut skip = false;
                let mut avg = 0.0;
                for j in 0..map.num.max(0) as usize {
                    let k = unsafe { CStr::from_ptr(*map.keys.add(j)) }.to_bytes();
                    let v = unsafe { &*map.values.add(j) };
                    if skip_map && k == b"desc" && v.format == MPV_FORMAT_STRING {
                        let ptr = unsafe { v.u.string };
                        if !ptr.is_null() && unsafe { CStr::from_ptr(ptr) }.to_bytes().starts_with(b"map frame") {
                            skip = true;
                            break;
                        }
                    } else if k == b"avg" {
                        avg = match v.format {
                            MPV_FORMAT_INT64 => (unsafe { v.u.int64 }) as f64,
                            MPV_FORMAT_DOUBLE => unsafe { v.u.double_ },
                            _ => 0.0,
                        };
                    }
                }
                if !skip {
                    total_ns += avg;
                }
            }
            (count, total_ns)
        };
        let mut result = None;
        if node.format == MPV_FORMAT_NODE_MAP {
            let top = unsafe { &*node.u.list };
            let mut fresh = (0usize, 0.0);
            let mut redraw = (0usize, 0.0);
            let mut motion = (0usize, 0.0);
            for i in 0..top.num.max(0) as usize {
                let k = unsafe { CStr::from_ptr(*top.keys.add(i)) }.to_bytes();
                let v = unsafe { &*top.values.add(i) };
                if k == b"fresh" {
                    fresh = sum_passes(v, true);
                } else if k == b"redraw" {
                    redraw = sum_passes(v, false);
                } else if k == b"motion" {
                    motion = sum_passes(v, false);
                }
            }
            result = Some([fresh, redraw, motion].map(|(n, ns)| (n > 0).then_some(ns / 1e6)));
        }
        unsafe { (ffi.free_node_contents)(&raw mut node) };
        result
    }

    /// Pass descriptions (`vo-passes` `fresh[*].desc`) from the last rendered
    /// frame: proves which libplacebo user shaders actually executed (passed
    /// `//!WHEN` and opened cleanly) with zero pixel readback.
    pub fn vo_passes_descs(&self) -> Option<Vec<String>> {
        use super::types::{MpvNode, MPV_FORMAT_NODE, MPV_FORMAT_NODE_ARRAY, MPV_FORMAT_NODE_MAP, MPV_FORMAT_STRING};
        let ffi = &self.ffi;
        let mut node = std::mem::MaybeUninit::<MpvNode>::zeroed();
        let rc = unsafe { (ffi.get_property)(self.handle, c"vo-passes".as_ptr(), MPV_FORMAT_NODE, node.as_mut_ptr().cast()) };
        if rc < 0 {
            return None;
        }
        let mut node = unsafe { node.assume_init() };
        let mut out = None;
        if node.format == MPV_FORMAT_NODE_MAP {
            let top = unsafe { &*node.u.list };
            for i in 0..top.num.max(0) as usize {
                let k = unsafe { CStr::from_ptr(*top.keys.add(i)) }.to_bytes();
                if k != b"fresh" {
                    continue;
                }
                let arr = unsafe { &*top.values.add(i) };
                if arr.format != MPV_FORMAT_NODE_ARRAY {
                    break;
                }
                let list = unsafe { &*arr.u.list };
                let count = list.num.max(0) as usize;
                let mut descs = Vec::with_capacity(count);
                for j in 0..count {
                    let item = unsafe { &*list.values.add(j) };
                    if item.format != MPV_FORMAT_NODE_MAP {
                        continue;
                    }
                    let map = unsafe { &*item.u.list };
                    for m in 0..map.num.max(0) as usize {
                        let mk = unsafe { CStr::from_ptr(*map.keys.add(m)) }.to_bytes();
                        let mv = unsafe { &*map.values.add(m) };
                        if mk == b"desc" && mv.format == MPV_FORMAT_STRING {
                            let ptr = unsafe { mv.u.string };
                            if !ptr.is_null() {
                                descs.push(unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned());
                            }
                            break;
                        }
                    }
                }
                out = Some(descs);
                break;
            }
        }
        unsafe { (ffi.free_node_contents)(&raw mut node) };
        out
    }

    /// The raw `mpv_handle`, needed to create the render context. Valid for the
    /// player's lifetime; the render context must be freed before the player.
    #[cfg(unix)]
    pub const fn raw_handle(&self) -> *mut c_void {
        self.handle
    }

    /// Send a command to mpv (e.g. `["loadfile", "/path/to/file"]`).
    pub fn command(&self, args: &[&str]) -> Result<(), MpvError> {
        let ffi = &self.ffi;
        let c_args: Vec<CString> = args.iter().map(|s| CString::new(*s).map_err(MpvError::from)).collect::<Result<_, _>>()?;
        let mut ptrs: Vec<*const c_char> = c_args.iter().map(|s| s.as_ptr()).collect();
        ptrs.push(ptr::null());

        let rc = unsafe { (ffi.command)(self.handle, ptrs.as_ptr()) };
        if rc < 0 {
            return Err(MpvError::api(rc, &format!("command {}", crate::error::redact_command(args))));
        }
        Ok(())
    }

    /// Observe a property for changes (delivered via `wait_event`).
    pub fn observe_property(&self, name: &str, userdata: u64, format: c_int) -> Result<(), MpvError> {
        let ffi = &self.ffi;
        let c_name = CString::new(name)?;
        let rc = unsafe { (ffi.observe_property)(self.handle, userdata, c_name.as_ptr(), format) };
        if rc < 0 {
            return Err(MpvError::api(rc, &format!("observe_property({name})")));
        }
        Ok(())
    }

    /// Receive mpv's log messages at `level` and above as events ("no" stops them).
    pub fn request_log_messages(&self, level: &str) -> Result<(), MpvError> {
        let ffi = &self.ffi;
        let c_level = CString::new(level)?;
        let rc = unsafe { (ffi.request_log_messages)(self.handle, c_level.as_ptr()) };
        if rc < 0 {
            return Err(MpvError::api(rc, &format!("request_log_messages({level})")));
        }
        Ok(())
    }

    /// Block until the next event (with timeout in seconds; `< 0` waits forever).
    pub fn wait_event(&self, timeout: f64) -> &MpvEvent {
        let ffi = &self.ffi;
        unsafe { &*(ffi.wait_event)(self.handle, timeout) }
    }

    /// Stop at hook `name` until `hook_continue`; delivered as `MPV_EVENT_HOOK`.
    pub fn hook_add(&self, name: &str) -> Result<(), MpvError> {
        let c_name = CString::new(name)?;
        let rc = unsafe { (self.ffi.hook_add)(self.handle, 0, c_name.as_ptr(), 50) };
        if rc < 0 {
            return Err(MpvError::api(rc, &format!("hook_add({name})")));
        }
        Ok(())
    }

    /// Let the core go on after a hook. It waits until this is called.
    pub fn hook_continue(&self, id: u64) {
        let rc = unsafe { (self.ffi.hook_continue)(self.handle, id) };
        if rc < 0 {
            tracing::warn!(rc, "mpv hook_continue failed");
        }
    }

    /// Interrupt a sleeping `wait_event` call (e.g. when AB-loop is armed).
    pub fn wakeup(&self) {
        unsafe { (self.ffi.wakeup)(self.handle) };
    }

    /// Get a typed property from mpv.
    pub fn get<T: MpvProperty>(&self, name: &str) -> Result<T, MpvError> {
        T::get_from(&self.ffi, self.handle, name)
    }

    /// Set a typed property on mpv.
    pub fn set<T: MpvProperty>(&self, name: &str, value: T) -> Result<(), MpvError> {
        T::set_on(&self.ffi, self.handle, name, value)
    }

    /// Get a property as string (convenience for reading any property).
    pub fn get_property_string(&self, name: &str) -> Result<String, MpvError> {
        let ffi = &self.ffi;
        let c_name = CString::new(name)?;
        let ptr = unsafe { (ffi.get_property_string)(self.handle, c_name.as_ptr()) };
        if ptr.is_null() {
            return Err(MpvError::api(-1, &format!("null string for '{name}'")));
        }
        let s = unsafe { CStr::from_ptr(ptr).to_string_lossy().into_owned() };
        unsafe { (ffi.free)(ptr.cast::<c_void>()) };
        Ok(s)
    }

    /// Read a string property and parse it into `T`, falling back to `default`
    /// on null or parse failure. Covers the many numeric/`count` properties mpv
    /// only exposes as strings.
    pub fn get_num<T: std::str::FromStr>(&self, name: &str, default: T) -> T {
        self.get_property_string(name).ok().and_then(|s| s.parse().ok()).unwrap_or(default)
    }

    // --- Private helpers for pre-init options ---

    /// Set a pre-init option that is not a string.
    ///
    /// Only `wid` needs this — mpv reads the window handle as an int64 and
    /// refuses it in any other form — and unlike the string setter below, a
    /// failure here is fatal rather than logged: without the handle mpv opens a
    /// second window of its own, which is a visibly broken player rather than
    /// one missing a refinement.
    fn set_option_raw(
        ffi: &MpvFfi,
        handle: MpvHandle,
        name: &str,
        format: c_int,
        data: *const c_void,
    ) -> Result<(), MpvError> {
        let c_name = CString::new(name)?;
        // SAFETY: `data` points at a live value of the type `format` names, and
        // mpv copies it during the call.
        let rc = unsafe { (ffi.set_option)(handle, c_name.as_ptr(), format, data) };
        if rc < 0 {
            return Err(MpvError::api(rc, &format!("set_option({name})")));
        }
        Ok(())
    }

    /// Set a pre-init option, complaining if mpv would not take it.
    ///
    /// The complaint is the point. mpv rejects an option it does not know, or a
    /// value outside the ones it accepts, by returning a code and changing
    /// nothing — and a player whose frame timing silently stayed on the default
    /// looks exactly like a player whose frame timing is wrong for some deeper
    /// reason. `video-sync` spent this project's whole life set to a value mpv
    /// does not have.
    fn set_option_string_raw(ffi: &MpvFfi, handle: MpvHandle, name: &str, value: &str) -> bool {
        let (Ok(k), Ok(v)) = (CString::new(name), CString::new(value)) else { return false };
        let rc = unsafe { (ffi.set_option_string)(handle, k.as_ptr(), v.as_ptr()) };
        if rc < 0 {
            tracing::warn!(code = rc, "mpv refused the option {name}={value}");
        }
        rc >= 0
    }
}

impl Drop for MpvPlayer {
    fn drop(&mut self) {
        unsafe { (self.ffi.terminate_destroy)(self.handle) };
    }
}

// ---------------------------------------------------------------------------
// Typed property trait — compile-time type-safe mpv property access
// ---------------------------------------------------------------------------

/// Trait for types that can be read/written as mpv properties.
pub trait MpvProperty: Sized {
    fn get_from(ffi: &MpvFfi, handle: MpvHandle, name: &str) -> Result<Self, MpvError>;
    fn set_on(ffi: &MpvFfi, handle: MpvHandle, name: &str, value: Self) -> Result<(), MpvError>;
}

impl MpvProperty for f64 {
    fn get_from(ffi: &MpvFfi, handle: MpvHandle, name: &str) -> Result<Self, MpvError> {
        let c_name = CString::new(name)?;
        let mut val: Self = 0.0;
        let rc = unsafe { (ffi.get_property)(handle, c_name.as_ptr(), MPV_FORMAT_DOUBLE, (&raw mut val).cast::<c_void>()) };
        if rc < 0 {
            return Err(MpvError::api(rc, name));
        }
        Ok(val)
    }

    fn set_on(ffi: &MpvFfi, handle: MpvHandle, name: &str, value: Self) -> Result<(), MpvError> {
        let c_name = CString::new(name)?;
        let rc = unsafe { (ffi.set_property)(handle, c_name.as_ptr(), MPV_FORMAT_DOUBLE, (&raw const value).cast::<c_void>()) };
        if rc < 0 {
            return Err(MpvError::api(rc, name));
        }
        Ok(())
    }
}

impl MpvProperty for i64 {
    fn get_from(ffi: &MpvFfi, handle: MpvHandle, name: &str) -> Result<Self, MpvError> {
        let c_name = CString::new(name)?;
        let mut val: Self = 0;
        let rc = unsafe { (ffi.get_property)(handle, c_name.as_ptr(), MPV_FORMAT_INT64, (&raw mut val).cast::<c_void>()) };
        if rc < 0 {
            return Err(MpvError::api(rc, name));
        }
        Ok(val)
    }

    fn set_on(ffi: &MpvFfi, handle: MpvHandle, name: &str, value: Self) -> Result<(), MpvError> {
        let c_name = CString::new(name)?;
        let rc = unsafe { (ffi.set_property)(handle, c_name.as_ptr(), MPV_FORMAT_INT64, (&raw const value).cast::<c_void>()) };
        if rc < 0 {
            return Err(MpvError::api(rc, name));
        }
        Ok(())
    }
}

impl MpvProperty for bool {
    fn get_from(ffi: &MpvFfi, handle: MpvHandle, name: &str) -> Result<Self, MpvError> {
        let c_name = CString::new(name)?;
        let mut val: c_int = 0;
        let rc = unsafe { (ffi.get_property)(handle, c_name.as_ptr(), MPV_FORMAT_FLAG, (&raw mut val).cast::<c_void>()) };
        if rc < 0 {
            return Err(MpvError::api(rc, name));
        }
        Ok(val != 0)
    }

    fn set_on(ffi: &MpvFfi, handle: MpvHandle, name: &str, value: Self) -> Result<(), MpvError> {
        let c_name = CString::new(name)?;
        let flag: c_int = i32::from(value);
        let rc = unsafe { (ffi.set_property)(handle, c_name.as_ptr(), MPV_FORMAT_FLAG, (&raw const flag).cast::<c_void>()) };
        if rc < 0 {
            return Err(MpvError::api(rc, name));
        }
        Ok(())
    }
}

/// String properties use `set_property_string` / `get_property_string`.
impl MpvProperty for &str {
    fn get_from(_ffi: &MpvFfi, _handle: MpvHandle, _name: &str) -> Result<Self, MpvError> {
        // Can't return &str from FFI — use player.get_property_string() instead.
        Err(MpvError::api(-1, "use get_property_string for string reads"))
    }

    fn set_on(ffi: &MpvFfi, handle: MpvHandle, name: &str, value: Self) -> Result<(), MpvError> {
        let c_name = CString::new(name)?;
        let c_value = CString::new(value)?;
        let rc = unsafe { (ffi.set_property_string)(handle, c_name.as_ptr(), c_value.as_ptr()) };
        if rc < 0 {
            return Err(MpvError::api(rc, name));
        }
        Ok(())
    }
}
