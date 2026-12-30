use std::ffi::CStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::mpv::player::MpvPlayer;
use crate::mpv::types::{
    MpvEventEndFile, MpvEventLogMessage, MPV_END_FILE_REASON_ERROR, MPV_EVENT_END_FILE,
    MPV_EVENT_LOG_MESSAGE, MPV_EVENT_PLAYBACK_RESTART, MPV_EVENT_SHUTDOWN,
};
use crate::services::motion::{self, Quality};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "kasmayanstream-frc-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis())
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn has_ffmpeg() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn run_ffmpeg(args: &[&str]) -> Result<Vec<u8>, String> {
    let out = Command::new("ffmpeg")
        .args(args)
        .output()
        .map_err(|e| format!("failed to spawn ffmpeg: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("ffmpeg failed ({}): {stderr}", out.status));
    }
    Ok(out.stdout)
}

fn read_log_event(ev: &crate::mpv::types::MpvEvent) -> Option<String> {
    if ev.event_id != MPV_EVENT_LOG_MESSAGE || ev.data.is_null() {
        return None;
    }
    // SAFETY: mpv populates `ev.data` with `MpvEventLogMessage` for `MPV_EVENT_LOG_MESSAGE`.
    let msg = unsafe { &*(ev.data.cast::<MpvEventLogMessage>()) };
    let prefix = if msg.prefix.is_null() {
        ""
    } else {
        unsafe { CStr::from_ptr(msg.prefix) }.to_str().unwrap_or("")
    };
    let level = if msg.level.is_null() {
        ""
    } else {
        unsafe { CStr::from_ptr(msg.level) }.to_str().unwrap_or("")
    };
    let text = if msg.text.is_null() {
        ""
    } else {
        unsafe { CStr::from_ptr(msg.text) }.to_str().unwrap_or("").trim_end()
    };
    Some(format!("[{prefix}/{level}] {text}"))
}

/// The filter the app adds, with the verified files beside the test exe.
fn rife_vf(q: Quality, fit: Option<motion::Fit>, share: bool) -> String {
    let files = crate::mpv::ffi::rife_files().expect("verified media/rife beside the test exe");
    motion::rife_vf_string(&files.dll, &files.model, motion::rife_level(q, 1080), fit, share)
}

#[test]
#[ignore = "Vulkan, RIFE, FFmpeg and libmpv"]
fn rife_vulkan_double_rate() {
    let dir = TempDirGuard::new();
    let video = dir.path().join("motion.mkv");
    run_ffmpeg(&["-v","error","-f","lavfi","-i","testsrc2=size=640x360:rate=24:duration=6",
        "-c:v","libx264","-preset","ultrafast",video.to_str().unwrap()]).unwrap();
    let output = dir.path().join("frames");
    let logs = play_to_png(&video, &output, "auto-copy", &rife_vf(Quality::Balanced, None, false)).unwrap();
    let mut frames: Vec<_> = std::fs::read_dir(output).unwrap().map(|f| f.unwrap().path()).collect();
    frames.sort();
    // The film's frames go on alone until the driver has the network ready.
    assert!(frames.len() > 200, "frames={} {logs:?}", frames.len());
    let frames = frames.split_off(frames.len() - 49);
    let unique = frames.windows(3).step_by(2).filter(|f| {
        let mid = std::fs::read(&f[1]).unwrap();
        mid != std::fs::read(&f[0]).unwrap() && mid != std::fs::read(&f[2]).unwrap()
    }).count();
    println!("frames={} new={unique}", frames.len());
    assert!(unique >= 18, "only {unique} distinct intermediate frames");
}

/// HDR10 through both ways RIFE gets a 4K film to the screen's size: the same
/// signal (PQ, BT.2020, mastering display, light levels) and the same picture
/// as without a filter, on a frame of the film and on a new one.
#[test]
#[ignore = "Vulkan, RIFE, FFmpeg (libx265), a GPU window and libmpv"]
fn rife_keeps_hdr10() {
    const SIGNAL: [&str; 9] = ["gamma", "primaries", "colormatrix", "colorlevels", "max-luma", "min-luma", "max-cll", "max-fall", "sig-peak"];
    let dir = TempDirGuard::new();
    let video = dir.path().join("hdr10.mkv");
    run_ffmpeg(&["-v", "error", "-f", "lavfi", "-i", "testsrc2=size=3840x2160:rate=24:duration=1",
        "-vf", "scale=out_color_matrix=bt2020nc:out_range=tv,format=yuv420p10le,setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc:range=tv",
        "-c:v", "libx265", "-preset", "ultrafast", "-crf", "12",
        "-x265-params", "log-level=error:hdr10=1:colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:max-cll=1000,400:master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)L(10000000,1)",
        video.to_str().unwrap()]).unwrap();
    let fit = motion::Fit { w: 1920, h: 1080, scale: 0.5 };
    let shots = |name: &str, hwdec: &str, vf: &str| {
        let m = MpvPlayer::headless_for_test(&[
            ("vo", "gpu-next"), ("gpu-api", "d3d11"), ("force-window", "yes"), ("geometry", "640x360"), ("ao", "null"),
            ("hwdec", hwdec), ("vf", vf), ("pause", if vf.contains("rife=") { "no" } else { "yes" }), ("loop-file", "inf"), ("keep-open", "yes"), ("screenshot-high-bit-depth", "yes"),
        ]).expect("mpv");
        m.command(&["loadfile", video.to_str().unwrap()]).unwrap();
        let until = |what: &str, done: &dyn Fn() -> bool| {
            let start = Instant::now();
            while !done() {
                assert!(start.elapsed() < Duration::from_secs(30), "{name}: {what}");
                let _ = m.wait_event(0.05);
            }
        };
        let gamma = || m.get_property_string("video-out-params/gamma").unwrap_or_default();
        until("no picture", &|| !gamma().is_empty() && m.get::<f64>("time-pos").is_ok());
        if vf.contains("rife=") {
            // The first new frames come when the driver has the network ready.
            until("RIFE does not work", &|| m.get_property_string("vf-metadata/kmotion").ok()
                .and_then(|v| motion::RifeStatus::parse(&v)).is_some_and(|s| s.state == "working" && s.made > 0));
            m.set("pause", true).unwrap();
            m.command(&["seek", "0", "absolute+exact"]).unwrap();
            until("not at the start", &|| !m.get::<bool>("seeking").unwrap_or(true) && m.get::<f64>("time-pos").is_ok_and(|t| t < 0.01));
        }
        assert_eq!(m.get_property_string("hwdec-current").unwrap(), hwdec, "{name}");
        if vf.contains("rife=") {
            let status = motion::RifeStatus::parse(&m.get_property_string("vf-metadata/kmotion").unwrap()).unwrap();
            assert_eq!(status.hw_shared, vf.contains("share-memory=yes"), "{name}: {status:?}");
        }
        let signal = SIGNAL.map(|k| (k, m.get_property_string(&format!("video-out-params/{k}")).unwrap_or_default()));
        let shot = |n: u32| {
            let file = dir.path().join(format!("{name}-{n}.png"));
            m.command(&["screenshot-to-file", file.to_str().unwrap(), "video"]).unwrap();
            file
        };
        let first = shot(0);
        let at = m.get::<f64>("time-pos").unwrap();
        m.command(&["frame-step"]).unwrap();
        until("no second picture", &|| m.get::<f64>("time-pos").is_ok_and(|t| t > at + 0.01));
        let step = m.get::<f64>("time-pos").unwrap() - at;
        (signal, first, shot(1), step)
    };
    let psnr = |size: &str, a: &Path, b: &Path| -> f64 {
        let out = Command::new("ffmpeg").args(["-i", a.to_str().unwrap(), "-i", b.to_str().unwrap(), "-lavfi",
            &format!("[0]scale={size}[a];[1]scale={size}[b];[a][b]psnr"), "-f", "null", "-"]).output().unwrap();
        let text = String::from_utf8_lossy(&out.stderr).into_owned();
        // The worst channel: a shifted colour shows there.
        let line = text.lines().find(|l| l.contains("PSNR")).unwrap_or_else(|| panic!("{text}"));
        ["r:", "g:", "b:"].iter().filter_map(|k| line.split(' ').find_map(|w| w.strip_prefix(k)))
            .map(|v| if v == "inf" { 99.0 } else { v.parse().unwrap() }).fold(f64::MAX, f64::min)
    };
    // Averages of 20x20 pixels: colours without the sharpness of the scaler.
    let colour = |a: &Path, b: &Path| psnr("96:54:flags=area", a, b);
    let same_size = |a: &Path, b: &Path| psnr("1920:1080", a, b);
    let gpu_scale = format!("d3d11vpp=scale={}", fit.scale);
    let (film, film_0, _, _) = shots("film", "d3d11va", "");
    assert_eq!(film[0].1, "pq", "{film:?}");
    assert_eq!(film[1].1, "bt.2020", "{film:?}");
    // The same way through memory without RIFE (a texture is sampled a little
    // differently: 67 dB).
    let (_, scaled_0, scaled_1, _) = shots("scaled", "d3d11va", &format!("{gpu_scale},format=yuv420p10"));
    // And as the P010 texture RIFE shares.
    let (_, texture_0, _, _) = shots("texture", "d3d11va", &gpu_scale);
    // The picture moves: a new frame between two is nearer to both than they are.
    let moved = colour(&scaled_0, &scaled_1);
    for (name, hwdec, vf) in [
        ("shared", "d3d11va", format!("{gpu_scale},@kmotion:{}", rife_vf(Quality::Balanced, None, true))),
        ("gpu", "d3d11va", format!("{gpu_scale},@kmotion:{}", rife_vf(Quality::Balanced, None, false))),
        ("copy", "d3d11va-copy", format!("@kmotion:{}", rife_vf(Quality::Balanced, Some(fit), false))),
    ] {
        let (signal, first, second, step) = shots(name, hwdec, &vf);
        assert_eq!(signal, film, "{name}");
        assert!((step - 1.0 / 48.0).abs() < 0.002, "{name}: {step}");
        let kept = colour(&film_0, &first);
        let made = colour(&scaled_0, &second).min(colour(&scaled_1, &second));
        let (before, after) = (same_size(&first, &second), same_size(&scaled_1, &second));
        println!("{name}: colours {kept:.1} dB in the film's frame, {made:.1} dB in the new one ({moved:.1} dB between its neighbours), which is {before:.1} / {after:.1} dB from its neighbours");
        assert!(kept > 38.0 && made > moved, "{name}: colours {kept} {made} {moved}");
        assert!(before < 60.0 && after < 60.0, "{name}: no new frame, {before} {after}");
        if name != "copy" {
            // Shared frames differ a little after `d3d11vpp` only (68 dB, an average
            // of 0.03 of a 10-bit step); without it they are the film's, bit for bit.
            let (reference, limit) = if name == "shared" { (&texture_0, 60.0) } else { (&scaled_0, 98.0) };
            let film = same_size(reference, &first);
            println!("{name}: {film:.1} dB between the film's frame with and without RIFE");
            assert!(film > limit, "{name}: RIFE changed a frame of the film, {film}");
        }
    }
}

/// Plays `video` into `out_dir` as PNGs (any resolution) and returns mpv's logs.
fn play_to_png(video: &Path, out_dir: &Path, hwdec: &str, vf: &str) -> Result<Vec<String>, String> {
    if out_dir.exists() {
        let _ = std::fs::remove_dir_all(out_dir);
    }
    std::fs::create_dir_all(out_dir).map_err(|e| format!("mkdir {}: {e}", out_dir.display()))?;

    let out_str = out_dir.to_string_lossy().into_owned();
    let vid_str = video.to_string_lossy().into_owned();

    let player = MpvPlayer::headless_for_test(&[
        ("vo", "image"),
        ("vo-image-format", "png"),
        ("vo-image-outdir", &out_str),
        ("hwdec", hwdec),
        ("pause", "no"),
        ("keep-open", "no"),
        ("idle", "yes"),
        ("vf", vf),
    ])
    .map_err(|e| format!("headless_for_test failed: {e}"))?;

    let _ = player.request_log_messages("warn");
    player
        .command(&["loadfile", &vid_str])
        .map_err(|e| format!("loadfile failed: {e}"))?;

    let mut logs = Vec::new();
    let mut end_error: Option<String> = None;
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut finished = false;

    while Instant::now() < deadline {
        let ev = player.wait_event(0.1);
        match ev.event_id {
            MPV_EVENT_LOG_MESSAGE => {
                if let Some(line) = read_log_event(ev) {
                    logs.push(line);
                }
            }
            MPV_EVENT_END_FILE => {
                if !ev.data.is_null() {
                    let ef = unsafe { &*(ev.data.cast::<MpvEventEndFile>()) };
                    if ef.reason == MPV_END_FILE_REASON_ERROR {
                        end_error = Some(format!("END_FILE error code {}", ef.error));
                    }
                }
                finished = true;
                break;
            }
            MPV_EVENT_SHUTDOWN => {
                finished = true;
                break;
            }
            _ => {}
        }
    }

    drop(player);

    if !finished {
        return Err(format!("mpv timed out after 120s; logs:\n{}", logs.join("\n")));
    }
    if let Some(err) = end_error {
        return Err(format!("{err}; logs:\n{}", logs.join("\n")));
    }

    Ok(logs)
}

/// Live A/V run: 23.976 fps 1920x804 + AAC on a real VO and WASAPI (volume 0):
/// 5 consecutive seeks, then `KMOTION_AV_SECS` (default 30) s of playback.
/// Prints one `AVTEST` line.
/// Env: `KMOTION_AV_ENGINE` ("gpu", the default, or "rife"), `KMOTION_AV_SET`
/// ("option=value;..." written after the engine is on), `KMOTION_AV_FD`
/// (hr-seek-framedrop), `KMOTION_AV_VO`, `KMOTION_AV_CLIP`, `KMOTION_AV_CLOCK`.
#[test]
#[ignore = "needs ffmpeg (libx265, aac), a GPU window and libmpv-2.dll; real-time"]
fn motion_av_sync_live() {
    assert!(has_ffmpeg(), "ffmpeg missing");
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn SetDefaultDllDirectories(flags: u32) -> i32;
        }
        assert_ne!(unsafe { SetDefaultDllDirectories(0x0000_1000) }, 0);
    }
    let env = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_owned());
    let secs: f64 = env("KMOTION_AV_SECS", "30").parse().unwrap_or(30.0);
    let fd = env("KMOTION_AV_FD", "yes");
    let vo = env("KMOTION_AV_VO", "gpu-next");

    let tmp = TempDirGuard::new();
    let clip = std::env::var("KMOTION_AV_CLIP").map(PathBuf::from).unwrap_or_else(|_| tmp.path().join("av.mp4"));
    if !clip.exists() {
        let c = clip.to_string_lossy().into_owned();
        run_ffmpeg(&[
            "-y", "-v", "error",
            "-f", "lavfi", "-i", "testsrc2=size=1920x804:rate=24000/1001:duration=90",
            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=90",
            "-c:v", "libx265", "-preset", "ultrafast", "-x265-params", "log-level=error", "-pix_fmt", "yuv420p10le",
            "-c:a", "aac", "-shortest", &c,
        ])
        .expect("generate av clip");
    }
    let rife = env("KMOTION_AV_ENGINE", "gpu") == "rife";
    let clock = env("KMOTION_AV_CLOCK", if rife { "audio" } else { "display-resample" });
    let m = MpvPlayer::headless_for_test(&[
        ("vo", &vo), ("ao", "wasapi"), ("volume", "0"), ("aid", "auto"), ("hwdec", "auto-safe"),
        ("video-sync", &clock), ("interpolation", "no"), ("hr-seek", if rife { "no" } else { "yes" }), ("hr-seek-framedrop", &fd),
        ("pause", "no"), ("keep-open", "yes"),
    ])
    .expect("mpv");
    let _ = m.request_log_messages("warn");
    m.command(&["loadfile", &clip.to_string_lossy()]).expect("loadfile");
    let start = Instant::now();
    let mut underruns = 0u32;
    let mut restarts = 0u32;
    let mut pump = |m: &MpvPlayer, t: f64| {
        let ev = m.wait_event(t);
        match ev.event_id {
            MPV_EVENT_LOG_MESSAGE => {
                if let Some(l) = read_log_event(ev) {
                    let l = l.to_lowercase();
                    if l.contains("underrun") || l.contains("audio device") || l.contains("drop") && l.contains("audio") {
                        underruns += 1;
                    }
                }
            }
            MPV_EVENT_PLAYBACK_RESTART => restarts += 1,
            _ => {}
        }
    };
    while start.elapsed() < Duration::from_secs(20) && m.get::<f64>("time-pos").unwrap_or(0.0) < 0.5 {
        pump(&m, 0.1);
    }
    if rife {
        m.command(&["vf", "add", &format!("@kmotion:{}", rife_vf(Quality::Performance, None, motion::rife_shares()))]).expect("vf add");
    } else {
        for (k, v) in motion::gpu_motion_options(Quality::Balanced) {
            m.set::<&str>(k, v).expect(k);
        }
        for (k, v, _) in motion::gpu_motion_pacing() {
            m.set::<&str>(k, v).expect(k);
        }
        m.set::<&str>("interpolation", "motion").expect("interpolation");
    }
    let set = env("KMOTION_AV_SET", "");
    for (k, v) in set.split(';').filter_map(|kv| kv.split_once('=')) {
        m.set::<&str>(k, v).expect(k);
    }
    for _ in 0..20 {
        pump(&m, 0.1);
    }
    let base = |k: &str| m.get::<i64>(k).unwrap_or(0);
    // mpv resets its counters at seeks. Sum positive deltas per playback segment.
    let counts = || [base("vo-delayed-frame-count"), base("mistimed-frame-count"), base("frame-drop-count")];
    let mut previous = counts();
    let mut totals = [0_i64; 3];
    let offs = ["8", "-5", "10", "-8", "6"];
    let t0 = Instant::now();
    let mut done = 0usize;
    let mut last_seek = 0.0f64;
    let mut pts_gap = Vec::new();
    let (mut all, mut steady, mut fps, mut jitters) = (vec![], vec![], vec![], vec![]);
    let (mut d_steady, mut mm_steady) = (0i64, 0i64);
    let (mut snap_d, mut snap_mm) = (None, None);
    while t0.elapsed().as_secs_f64() < 3.0 * offs.len() as f64 + secs {
        pump(&m, 0.05);
        let sample = counts();
        for i in 0..3 {
            totals[i] += if sample[i] >= previous[i] { sample[i] - previous[i] } else { sample[i] };
        }
        previous = sample;
        let t = t0.elapsed().as_secs_f64();
        if done < offs.len() && t >= 3.0 * done as f64 + 1.0 {
            m.command(&["seek", offs[done], "relative"]).expect("seek");
            done += 1;
            last_seek = t;
        }
        if m.get::<bool>("seeking").unwrap_or(false) || m.get::<bool>("pause").unwrap_or(false) {
            continue;
        }
        if let Ok(av) = m.get::<f64>("avsync") {
            all.push(av);
            if done == offs.len() && t - last_seek > 4.0 {
                if let (Ok(a), Ok(v)) = (m.get::<f64>("audio-pts"), m.get::<f64>("time-pos")) {
                    pts_gap.push((a - v).abs());
                }
                if snap_d.is_none() {
                    snap_d = Some(base("vo-delayed-frame-count"));
                    snap_mm = Some(base("mistimed-frame-count"));
                }
                steady.push(av);
                jitters.extend(m.get::<f64>("vsync-jitter").ok());
                if let Ok(f) = m.get::<f64>("estimated-vf-fps") {
                    fps.push(f);
                }
            }
        }
    }
    if let (Some(a), Some(bm)) = (snap_d, snap_mm) {
        d_steady = base("vo-delayed-frame-count") - a;
        mm_steady = base("mistimed-frame-count") - bm;
    }
    let stat = |v: &[f64]| {
        let mn = v.iter().copied().fold(f64::INFINITY, f64::min);
        let mx = v.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        (mn, mx, v.last().copied().unwrap_or(f64::NAN))
    };
    let (smin, smax, slast) = stat(&steady);
    let (amin, amax, _) = stat(&all);
    let fps_avg = fps.iter().sum::<f64>() / fps.len().max(1) as f64;
    // How far each frame's time on screen is from the display's own step.
    let jitter = jitters.iter().sum::<f64>() / jitters.len().max(1) as f64;
    println!(
        "AVTEST engine={} set={set:?} clock={clock} fd={fd} jitter={jitter:.5} all[min={amin:.4} max={amax:.4}] steady[min={smin:.4} max={smax:.4} last={slast:.4} n={}] fps={fps_avg:.3} steady_delayed={d_steady} steady_mistimed={mm_steady} total_delayed={} total_mistimed={} drops={} underrun_logs={underruns} restarts={restarts}",
        if rife { "rife" } else { "gpu" },
        steady.len(),
        totals[0], totals[1], totals[2],
    );
    assert!(!steady.is_empty(), "no steady-state avsync samples");
    if rife {
        assert!(pts_gap.len() >= 20, "missing independent audio timestamps");
        pts_gap.sort_by(f64::total_cmp);
        let p95 = pts_gap[pts_gap.len() * 95 / 100];
        println!("AVTEST audio-pts vs time-pos p95={p95:.4} max={:.4} samples={}", pts_gap.last().unwrap(), pts_gap.len());
        assert!(p95 < 0.080, "audio timestamps diverged");
        assert!((fps_avg - 48000. / 1001.).abs() < 0.5, "RIFE failed to double");
        assert!(smin >= -0.08 && smax <= 0.08, "sustained A/V drift");
    }
}
