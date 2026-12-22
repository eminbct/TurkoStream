"""Run from repo root with media/vapoursynth/python.exe tools/verify-rife-timing.py."""

import json
import re
from fractions import Fraction
from pathlib import Path

import vapoursynth as vs


def main():
    root = Path.cwd()
    src = (root / "src" / "services" / "motion.rs").read_text(encoding="utf-8")
    m = re.search(r'pub fn rife_script\b.*?format!\(r#"(.*?)"#\)', src, re.S)
    assert m, "rife_script raw string not found"

    dll = root / "media" / "vapoursynth" / "rife" / "rife.dll"
    assert dll.is_file(), "RIFE DLL not found under media/vapoursynth/rife"
    path_json = json.dumps(str(dll))
    fps = 24000 / 1001

    template = (
        m.group(1)
        .replace("{path}", path_json)
        .replace("{fps}", repr(fps))
    )
    check(template.replace("{width}", "1280"), 1920, 1080, vs.YUV420P8, 1)
    check(template.replace("{width}", "960"), 3840, 2160, vs.YUV420P10, 4)


def check(script, width, height, fmt, scale):
    core = vs.core
    dark = core.std.BlankClip(
        width=width, height=height, format=fmt, length=1, color=[16*scale, 128*scale, 128*scale]
    )
    bright = core.std.BlankClip(
        width=width, height=height, format=fmt, length=1, color=[235*scale, 128*scale, 128*scale]
    )
    # Alternating hard cuts and same-frame pairs: D, B, B, D, D, B
    clip = core.std.Splice([dark, bright, bright, dark, dark, bright])
    # Rounded nominal, longer intervals on both branches, MKV cadence, invalid duration.
    durations = [(41708, 1000000), (2002, 24000), (2002, 24000), (41, 1000), (42, 1000), (0, 1)]
    clip = core.std.Splice([
        core.std.SetFrameProps(clip[i], _DurationNum=num, _DurationDen=den)
        for i, (num, den) in enumerate(durations)
    ])

    ns = {'video_in': clip}
    exec(compile(script, 'rife_script', 'exec'), ns)
    out = vs.get_output(0).clip

    expected_count = clip.num_frames * 2
    assert out.num_frames == expected_count, (
        f"expected {expected_count} frames, got {out.num_frames}"
    )

    for i, f in enumerate(out.frames(prefetch=4)):
        expected_dur = Fraction(1001, 48000) if i // 2 in (0, 5) else Fraction(*durations[i // 2]) / 2
        dur = Fraction(f.props["_DurationNum"], f.props["_DurationDen"])
        assert dur == expected_dur, (
            f"frame {i} duration {dur} != {expected_dur}"
        )
        if i % 2 == 0 or i in (1, 5, 9):
            orig = clip.get_frame(i // 2)
            for p in range(orig.format.num_planes):
                assert bytes(f[p]) == bytes(orig[p]), (
                    f"original or scene-cut frame {i} plane {p} is not bit-exact"
                )

    print(f"OK: {width}x{height}, {out.num_frames} frames, source timing preserved, originals bit-exact")


if __name__ == "__main__":
    main()
