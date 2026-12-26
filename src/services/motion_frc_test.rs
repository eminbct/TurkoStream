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

const WIDTH: usize = 1920;
const HEIGHT: usize = 1080;
const FRAME_BYTES: usize = WIDTH * HEIGHT;
const SRC_FPS: u32 = 24;
const DURATION_SECS: u32 = 4;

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

fn decode_png_dir_to_gray(png_dir: &Path) -> Result<Vec<Vec<u8>>, String> {
    let mut names: Vec<String> = std::fs::read_dir(png_dir)
        .map_err(|e| format!("read_dir {}: {e}", png_dir.display()))?
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with(".png"))
        .collect();
    names.sort();
    if names.is_empty() {
        return Err(format!("no PNG files written to {}", png_dir.display()));
    }

    let first_stem = names[0].trim_end_matches(".png");
    let width_digits = first_stem.len();
    let start_num: u32 = first_stem
        .parse()
        .map_err(|_| format!("unexpected PNG filename {}", names[0]))?;
    let pattern = png_dir
        .join(format!("%0{width_digits}d.png"))
        .to_string_lossy()
        .into_owned();

    let raw = run_ffmpeg(&[
        "-v",
        "error",
        "-start_number",
        &start_num.to_string(),
        "-i",
        &pattern,
        "-pix_fmt",
        "gray",
        "-f",
        "rawvideo",
        "-",
    ])?;

    let count = raw.len() / FRAME_BYTES;
    if count == 0 || raw.len() % FRAME_BYTES != 0 {
        return Err(format!(
            "unexpected raw gray byte count {} (expected multiple of {FRAME_BYTES})",
            raw.len()
        ));
    }
    Ok(raw.chunks_exact(FRAME_BYTES).map(|c| c.to_vec()).collect())
}

fn capture_vo_image(
    video: &Path,
    out_dir: &Path,
    hwdec: &str,
    vf: &str,
) -> Result<(Vec<Vec<u8>>, Vec<String>), String> {
    let logs = play_to_png(video, out_dir, hwdec, vf)?;
    let frames = decode_png_dir_to_gray(out_dir)
        .map_err(|e| format!("{e}; logs:\n{}", logs.join("\n")))?;
    Ok((frames, logs))
}

#[test]
#[ignore = "Vulkan, RIFE, FFmpeg and libmpv"]
fn rife_vulkan_double_rate() {
    assert!(crate::mpv::ffi::init_vapoursynth_env());
    let dir = TempDirGuard::new();
    let video = dir.path().join("motion.mkv");
    run_ffmpeg(&["-v","error","-f","lavfi","-i","testsrc2=size=640x360:rate=24:duration=1",
        "-c:v","libx264","-preset","ultrafast",video.to_str().unwrap()]).unwrap();
    let script = dir.path().join("rife.vpy");
    let dll = crate::mpv::ffi::rife_path().expect("verified RIFE assets");
    std::fs::write(&script, motion::rife_script(&dll, 24., Quality::Balanced, None)).unwrap();
    let output = dir.path().join("frames");
    let logs = play_to_png(&video, &output, "auto-copy", &motion::svp_vf_string(script.to_str().unwrap())).unwrap();
    let mut frames: Vec<_> = std::fs::read_dir(output).unwrap().map(|f| f.unwrap().path()).collect();
    frames.sort();
    assert!((46..=49).contains(&frames.len()), "frames={} {logs:?}", frames.len());
    let unique = frames.windows(3).step_by(2).filter(|f| {
        let mid = std::fs::read(&f[1]).unwrap();
        mid != std::fs::read(&f[0]).unwrap() && mid != std::fs::read(&f[2]).unwrap()
    }).count();
    assert!(unique >= 18, "only {unique} distinct intermediate frames");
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
        ("video-sync", "desync"),
        ("untimed", "yes"),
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

fn mse(a: &[u8], b: &[u8]) -> f64 {
    debug_assert_eq!(a.len(), b.len());
    let sum: u64 = a
        .iter()
        .zip(b.iter())
        .map(|(&x, &y)| {
            let d = x as i64 - y as i64;
            (d * d) as u64
        })
        .sum();
    sum as f64 / a.len() as f64
}

fn psnr(a: &[u8], b: &[u8]) -> f64 {
    let m = mse(a, b);
    if m <= 1e-12 {
        99.99
    } else {
        10.0 * ((255.0 * 255.0) / m).log10()
    }
}

fn median(vals: &mut [f64]) -> f64 {
    assert!(!vals.is_empty());
    vals.sort_by(|a, b| a.total_cmp(b));
    let mid = vals.len() / 2;
    if vals.len() % 2 == 1 {
        vals[mid]
    } else {
        0.5 * (vals[mid - 1] + vals[mid])
    }
}

struct Metrics {
    frames: usize,
    offset: isize,
    synth_count: usize,
    med_interp: f64,
    med_dup: f64,
    med_blend: f64,
    dup_ratio: f64,
    even_med_psnr: f64,
}

/// Generate lossless 120 fps master, then derive exact 60 fps ground truth `gt60.mp4`
/// (every 2nd frame) and exact 24 fps source `src24_for60.mp4` (every 5th frame).
/// Both share bit-identical anchor frames every 5 output frames (every 2 source frames).
fn generate_clips_24_to_60(dir: &Path) -> Result<(PathBuf, PathBuf), String> {
    let master_path = dir.join("master120.mp4");
    let gt_path = dir.join("gt60.mp4");
    let src_path = dir.join("src24_for60.mp4");
    let master_str = master_path.to_string_lossy().into_owned();
    let gt_str = gt_path.to_string_lossy().into_owned();
    let src_str = src_path.to_string_lossy().into_owned();
    let master_fps = 120u32;
    let master_frames = (master_fps * DURATION_SECS) as usize; // 480

    let fc_master = format!(
        "testsrc2=size={WIDTH}x{HEIGHT}:rate={master_fps}:duration=1,trim=end_frame=1,loop=-1:size=1:start=0,setpts=N/{master_fps}/TB[bg];\
         testsrc=size=320x320:rate={master_fps}:duration=1,trim=end_frame=1,loop=-1:size=1:start=0,setpts=N/{master_fps}/TB[obj];\
         [bg][obj]overlay=x='mod(n*5,1600)':y=380:eof_action=repeat,trim=end_frame={master_frames},setpts=N/{master_fps}/TB"
    );
    run_ffmpeg(&[
        "-y", "-v", "error", "-filter_complex", &fc_master,
        "-r", "120", "-c:v", "libx264", "-qp", "0", "-preset", "ultrafast", "-pix_fmt", "yuv420p",
        &master_str,
    ])?;

    run_ffmpeg(&[
        "-y", "-v", "error", "-i", &master_str,
        "-vf", "select='not(mod(n,2))',setpts=N/60/TB",
        "-r", "60", "-c:v", "libx264", "-qp", "0", "-preset", "ultrafast", "-pix_fmt", "yuv420p",
        &gt_str,
    ])?;

    run_ffmpeg(&[
        "-y", "-v", "error", "-i", &master_str,
        "-vf", &format!("select='not(mod(n,5))',setpts=N/{SRC_FPS}/TB"),
        "-r", "24", "-c:v", "libx264", "-qp", "0", "-preset", "ultrafast", "-pix_fmt", "yuv420p",
        &src_str,
    ])?;

    Ok((gt_path, src_path))
}

fn evaluate_fractional(gt: &[Vec<u8>], src: &[Vec<u8>], out: &[Vec<u8>], anchor_mod: usize) -> Metrics {
    let n_out = out.len();
    let n_gt = gt.len();
    assert!(n_out > 20, "too few output frames: {n_out}");

    let start_k = 10usize;
    let end_k = n_out - 10;

    let mut best_offset = 0isize;
    let mut best_mse = f64::INFINITY;
    for offset in -10isize..=10isize {
        let mut sum_mse = 0.0;
        let mut count = 0usize;
        for k in start_k..end_k {
            let g = k as isize + offset;
            if g >= 0 && (g as usize) < n_gt && (g as usize) % anchor_mod == 0 {
                sum_mse += mse(&out[k], &gt[g as usize]);
                count += 1;
            }
        }
        if count > 0 {
            let avg = sum_mse / count as f64;
            if avg < best_mse {
                best_mse = avg;
                best_offset = offset;
            }
        }
    }

    let mut even_psnrs = Vec::new();
    let mut interp_psnrs = Vec::new();
    let mut dup_psnrs = Vec::new();
    let mut blend_psnrs = Vec::new();
    let mut dup_count = 0usize;
    let mut blend_buf = vec![0u8; FRAME_BYTES];

    for k in start_k..end_k {
        let g = k as isize + best_offset;
        if g < 0 || (g as usize) >= n_gt {
            continue;
        }
        let gi = g as usize;
        if gi % anchor_mod == 0 {
            even_psnrs.push(psnr(&out[k], &gt[gi]));
            continue;
        }
        if k == 0 || k + 1 >= n_out {
            continue;
        }
        // Map 60 fps index `gi` to bracketing 24 fps source frames (ratio 2/5).
        let src_pos = (gi as f64) * 2.0 / 5.0;
        let s0 = src_pos.floor() as usize;
        let s1 = s0 + 1;
        if s1 >= src.len() {
            continue;
        }
        let alpha = src_pos - s0 as f64;
        let src_a = &src[s0];
        let src_b = &src[s1];
        for ((dst, &p), &n) in blend_buf.iter_mut().zip(src_a.iter()).zip(src_b.iter()) {
            *dst = ((1.0 - alpha) * p as f64 + alpha * n as f64).round().clamp(0.0, 255.0) as u8;
        }
        let nearest_src = if alpha < 0.5 { src_a } else { src_b };
        let curr = &out[k];
        interp_psnrs.push(psnr(curr, &gt[gi]));
        dup_psnrs.push(psnr(nearest_src, &gt[gi]));
        blend_psnrs.push(psnr(&blend_buf, &gt[gi]));
        if psnr(curr, &out[k - 1]) > 48.0 {
            dup_count += 1;
        }
    }

    let synth_count = interp_psnrs.len();
    assert!(synth_count > 20, "too few synthesized frames aligned: {synth_count}");

    Metrics {
        frames: n_out,
        offset: best_offset,
        synth_count,
        med_interp: median(&mut interp_psnrs),
        med_dup: median(&mut dup_psnrs),
        med_blend: median(&mut blend_psnrs),
        dup_ratio: dup_count as f64 / synth_count as f64,
        even_med_psnr: median(&mut even_psnrs),
    }
}

#[test]
#[ignore = "needs portable media/vapoursynth + open-svpflow, ffmpeg on PATH, and libmpv-2.dll"]
fn open_svpflow_synthesizes_real_frames() {
    if !has_ffmpeg() {
        eprintln!("SKIP: ffmpeg not found on PATH");
        return;
    }
    assert!(
        crate::mpv::ffi::init_vapoursynth_env(),
        "portable VapourSynth + Open-SVPFlow runtime not verified under media/vapoursynth/"
    );

    let tmp = TempDirGuard::new();
    let (gt_path, src_path) = generate_clips_24_to_60(tmp.path()).expect("generate 24->60 clips");

    let rate60 = motion::SvpRate { num: 60, den: 1, abs: true };
    let vpy_path = tmp.path().join("open_svpflow_60.vpy");
    std::fs::write(&vpy_path, motion::svp_script(Quality::Balanced, rate60, None)).expect("write vpy");
    let svp_vf = motion::svp_vf_string(&vpy_path.to_string_lossy());

    let svp_dir = tmp.path().join("svp60");
    let t0 = Instant::now();
    let (svp_frames, logs) = capture_vo_image(&src_path, &svp_dir, "auto-copy", &svp_vf)
        .expect("capture open-svpflow 24->60 via libmpv");
    let svp_wall = t0.elapsed().as_secs_f64();

    let vs_err = logs
        .iter()
        .any(|l| (l.contains("vapoursynth") || l.contains("vf/error")) && l.contains("/error]"));
    assert!(!vs_err, "VapourSynth reported errors:\n{}", logs.join("\n"));

    let gt_dir = tmp.path().join("gt60");
    let (gt_frames, _) = capture_vo_image(&gt_path, &gt_dir, "auto-copy", "")
        .expect("capture 60 fps ground truth");

    let src_dir = tmp.path().join("src24");
    let (src_frames, _) = capture_vo_image(&src_path, &src_dir, "auto-copy", "")
        .expect("capture 24 fps source");

    let m = evaluate_fractional(&gt_frames, &src_frames, &svp_frames, 5);
    println!(
        "{:<14} {:>6} {:>10} {:>10} {:>10} {:>9} {:>8} {:>6} {:>9}",
        "backend", "frames", "psnr_int", "psnr_dup", "psnr_bld", "dup_ratio", "wall_s", "off", "anc_psnr"
    );
    println!(
        "{:<14} {:>6} {:>10.2} {:>10.2} {:>10.2} {:>9.3} {:>8.2} {:>6} {:>9.2}",
        "open-svpflow",
        m.frames,
        m.med_interp,
        m.med_dup,
        m.med_blend,
        m.dup_ratio,
        svp_wall,
        m.offset,
        m.even_med_psnr
    );

    let expected_out = 60 * DURATION_SECS as usize; // 240
    let diff = (m.frames as isize - expected_out as isize).unsigned_abs();
    assert!(
        diff <= 5,
        "output frame count {} not within ±5 of 60 fps ({expected_out})",
        m.frames
    );
    assert!(
        m.med_interp >= m.med_dup + 3.0,
        "median PSNR(interp) {:.2} dB < median PSNR(dup) {:.2} dB + 3 dB (synth_count={})",
        m.med_interp,
        m.med_dup,
        m.synth_count
    );
    assert!(
        m.med_interp >= m.med_blend + 2.0,
        "median PSNR(interp) {:.2} dB < median PSNR(blend) {:.2} dB + 2 dB (synth_count={})",
        m.med_interp,
        m.med_blend,
        m.synth_count
    );
    assert!(m.dup_ratio < 0.2, "dup_ratio {:.3} >= 0.2", m.dup_ratio);

    // Live hwdec switching check: auto-safe -> auto-copy -> vf add -> vf remove -> auto-safe.
    let player = MpvPlayer::headless_for_test(&[("vo", "null"), ("hwdec", "auto-safe"), ("idle", "yes")])
        .expect("headless player for live hwdec check");
    assert_eq!(player.get_property_string("hwdec").as_deref().ok(), Some("auto-safe"));
    player.set::<&str>("hwdec", "auto-copy").expect("switch hwdec to auto-copy");
    assert_eq!(player.get_property_string("hwdec").as_deref().ok(), Some("auto-copy"));
    player
        .command(&["vf", "add", &format!("@kmotion:{svp_vf}")])
        .expect("vf add @kmotion vapoursynth");
    assert!(player.get_property_string("vf").unwrap_or_default().contains("kmotion"));
    player.command(&["vf", "remove", "@kmotion"]).expect("vf remove @kmotion");
    player.set::<&str>("hwdec", "auto-safe").expect("restore hwdec to auto-safe");
    assert_eq!(player.get_property_string("hwdec").as_deref().ok(), Some("auto-safe"));
}

/// Real-world regression: 1920x804 10-bit HEVC 23.976 fps, `Quality::Quality`,
/// 60 fps absolute rate, with the process DLL search path restricted the way
/// the app restricts it. Must produce ~60 fps of frames and no VapourSynth error.
#[test]
#[ignore = "needs portable media/vapoursynth + open-svpflow, ffmpeg with libx265 on PATH, and libmpv-2.dll"]
fn open_svpflow_quality_hevc10_804p_60fps() {
    if !has_ffmpeg() {
        eprintln!("SKIP: ffmpeg not found on PATH");
        return;
    }
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn SetDefaultDllDirectories(flags: u32) -> i32;
        }
        const LOAD_LIBRARY_SEARCH_DEFAULT_DIRS: u32 = 0x0000_1000;
        // SAFETY: plain Win32 call, no pointers.
        assert_ne!(unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_DEFAULT_DIRS) }, 0);
    }
    assert!(crate::mpv::ffi::init_vapoursynth_env(), "portable VapourSynth runtime not verified");

    let tmp = TempDirGuard::new();
    let clip = tmp.path().join("hevc10_804p.mp4");
    let clip_s = clip.to_string_lossy().into_owned();
    run_ffmpeg(&[
        "-y", "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=1920x804:rate=24000/1001:duration=4",
        "-c:v", "libx265", "-preset", "ultrafast", "-x265-params", "log-level=error",
        "-pix_fmt", "yuv420p10le", &clip_s,
    ])
    .expect("generate 1920x804 10-bit HEVC clip");

    let rate60 = motion::SvpRate { num: 60, den: 1, abs: true };
    let vpy = tmp.path().join("quality_60.vpy");
    let mut script = motion::svp_script(Quality::Quality, rate60, None);
    // Bisect aid: KMOTION_TEST_REPL="from=>to;from=>to" rewrites the script.
    if let Ok(spec) = std::env::var("KMOTION_TEST_REPL") {
        for pair in spec.split(';').filter(|p| !p.is_empty()) {
            let (from, to) = pair.split_once("=>").expect("from=>to");
            assert!(script.contains(from), "script lacks {from}");
            script = script.replace(from, to);
        }
    }
    println!("{script}");
    std::fs::write(&vpy, script).expect("write vpy");
    let vf = motion::svp_vf_string(&vpy.to_string_lossy());
    // container_fps is not set by mpv's vf_vapoursynth: the script's fallback
    // (24000/1001) must carry the 23.976 source.
    let out = tmp.path().join("q60");
    let logs = play_to_png(&clip, &out, "auto-copy", &vf).expect("play Quality 60 fps");
    let vs_err = logs.iter().any(|l| {
        (l.contains("vapoursynth") || l.contains("user_filter_wrapper") || l.contains("kmotion")) && (l.contains("/error]") || l.contains("/fatal]"))
    });
    assert!(!vs_err, "VapourSynth reported errors:\n{}", logs.join("\n"));
    let frames = std::fs::read_dir(&out).expect("outdir").filter(|e| e.as_ref().is_ok_and(|e| e.path().extension().is_some_and(|x| x == "png"))).count();
    println!("quality 804p hevc10: {frames} frames in 4 s clip (expected ~240)");
    assert!(frames.abs_diff(240) <= 6, "frame count {frames} not ~60 fps x 4 s");
}

/// Live A/V A/B: 23.976 fps 10-bit HEVC 1920x804 + AAC through Open-SVPFlow 2×
/// with display-resample on a real VO and WASAPI (volume 0): 5 consecutive
/// seeks, then `KMOTION_AV_SECS` (default 30) s of playback. Prints one `AVTEST` line.
/// Env: `KMOTION_AV_FD` (hr-seek-framedrop, default "yes"), `KMOTION_AV_FRAMES`
/// ("b:c", default "2:2"), `KMOTION_AV_THREADS` / `KMOTION_AV_CACHE` (vpy core
/// settings), `KMOTION_AV_VO`, `KMOTION_AV_CLIP`. Use `KMOTION_AV_RIFE=1`
/// for a 24000/1001 source and `KMOTION_AV_CLOCK` for clock comparisons.
#[test]
#[ignore = "needs portable VapourSynth + Open-SVPFlow, ffmpeg (libx265, aac), a GPU window and libmpv-2.dll; real-time"]
fn open_svpflow_av_sync_live() {
    assert!(has_ffmpeg(), "ffmpeg missing");
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn SetDefaultDllDirectories(flags: u32) -> i32;
        }
        assert_ne!(unsafe { SetDefaultDllDirectories(0x0000_1000) }, 0);
    }
    assert!(crate::mpv::ffi::init_vapoursynth_env(), "portable VapourSynth runtime not verified");
    let env = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_owned());
    let secs: f64 = env("KMOTION_AV_SECS", "30").parse().unwrap_or(30.0);
    let fd = env("KMOTION_AV_FD", "yes");
    let frames = env("KMOTION_AV_FRAMES", "2:2");
    let (threads, cache) = (env("KMOTION_AV_THREADS", ""), env("KMOTION_AV_CACHE", ""));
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
    let rife = env("KMOTION_AV_RIFE", "") == "1";
    let clock = env("KMOTION_AV_CLOCK", if rife { "audio" } else { "display-resample" });
    let mut script = if rife {
        motion::rife_script(&crate::mpv::ffi::rife_path().expect("RIFE assets"), 24000. / 1001., Quality::Performance, None)
    } else {
        motion::svp_script(Quality::Balanced, motion::SvpRate { num: 2, den: 1, abs: false }, None)
    };
    let mut pre = String::new();
    if !threads.is_empty() {
        pre += &format!("core.num_threads = {threads}\n");
    }
    if !cache.is_empty() {
        pre += &format!("core.max_cache_size = {cache}\n");
    }
    script = script.replacen("core = vs.core\n", &format!("core = vs.core\n{pre}"), 1);
    let vpy = tmp.path().join("av_x2.vpy");
    std::fs::write(&vpy, script).expect("vpy");
    let (b, c) = frames.split_once(':').expect("b:c");
    let vf_s = motion::svp_vf_string(&vpy.to_string_lossy())
        .replace("buffered-frames=2:concurrent-frames=2", &format!("buffered-frames={b}:concurrent-frames={c}"));
    let vf = format!("@kmotion:{vf_s}");

    let m = MpvPlayer::headless_for_test(&[
        ("vo", &vo), ("ao", "wasapi"), ("volume", "0"), ("aid", "auto"), ("hwdec", "auto-copy"),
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
    m.command(&["vf", "add", &vf]).expect("vf add");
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
    let (mut all, mut steady, mut fps) = (vec![], vec![], vec![]);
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
    println!(
        "AVTEST fd={fd} frames={frames} threads={threads:?} cache={cache:?} all[min={amin:.4} max={amax:.4}] steady[min={smin:.4} max={smax:.4} last={slast:.4} n={}] fps={fps_avg:.3} steady_delayed={d_steady} steady_mistimed={mm_steady} total_delayed={} total_mistimed={} drops={} underrun_logs={underruns} restarts={restarts}",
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
