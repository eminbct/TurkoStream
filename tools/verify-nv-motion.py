"""Windows libmpv FRUC probe. Uses ffmpeg only to encode a local fixture."""
import argparse
import ctypes as c
import os
from pathlib import Path
import subprocess
import tempfile
import time
import uuid

ROOT = Path(__file__).resolve().parents[1]
GRAPH = b"@kmotion:lavfi=[fruc_vulkan=fps=source_fps*2]"


class Event(c.Structure):
    _fields_ = [("id", c.c_int), ("error", c.c_int), ("reply", c.c_uint64), ("data", c.c_void_p)]


class Message(c.Structure):
    _fields_ = [("prefix", c.c_char_p), ("level", c.c_char_p), ("text", c.c_char_p)]


def run(dll, clip, device):
    lib = c.CDLL(str(dll.resolve(strict=True)))
    ptr, string, integer = c.c_void_p, c.c_char_p, c.c_int

    def api(name, result, *args):
        fn = getattr(lib, "mpv_" + name)
        fn.argtypes, fn.restype = args, result
        return fn

    create = api("create", ptr)
    option = api("set_option_string", integer, ptr, string, string)
    init = api("initialize", integer, ptr)
    logs = api("request_log_messages", integer, ptr, string)
    command = api("command", integer, ptr, c.POINTER(string))
    wait = api("wait_event", c.POINTER(Event), ptr, c.c_double)
    prop = api("get_property_string", ptr, ptr, string)
    free = api("free", None, ptr)
    destroy = api("terminate_destroy", None, ptr)
    h = create()
    if not h:
        return "libmpv creation failed"

    def get(key):
        p = prop(h, key)
        if not p:
            return b""
        try:
            return c.string_at(p)
        finally:
            free(p)

    try:
        opts = {"config": "no", "load-scripts": "no", "ytdl": "no", "audio": "no",
                "sub-auto": "no", "vo": "null", "hwdec": "no", "terminal": "no"}
        if device:
            opts.update({"vo": "gpu-next", "gpu-api": "vulkan", "hwdec": "vulkan",
                         "vulkan-device": str(device), "window-minimized": "yes"})
        for k, v in opts.items():
            if option(h, k.encode(), v.encode()) < 0:
                return "unsupported option " + k
        if init(h) < 0 or logs(h, b"warn") < 0:
            return "libmpv initialization failed"
        print(get(b"mpv-version").decode(), "FFmpeg", get(b"ffmpeg-version").decode())
        if command(h, (string * 3)(b"loadfile", os.fsencode(clip), None)) < 0:
            return "local fixture rejected"
        end = time.monotonic() + 7
        added = rejected = False
        samples = []
        while time.monotonic() < end:
            ev = wait(h, 0.1).contents
            if ev.id == 2:
                line = c.cast(ev.data, c.POINTER(Message)).contents.text.lower()
                if b"fruc_vulkan" in line and (b"no such filter" in line or b"not found" in line):
                    return "fruc_vulkan missing from loaded libmpv"
                if b"disabling filter kmotion" in line:
                    return "graph disabled by libmpv"
            elif rejected and ev.id == 0:
                return "graph rejected"
            elif ev.id in (1, 7):
                break
            elif ev.id == 8:
                if command(h, (string * 4)(b"vf", b"add", GRAPH, None)) < 0:
                    rejected = True
                added = True
            elif added and device and ev.id == 0:
                if (get(b"hwdec-current") == b"vulkan" and get(b"current-vo") == b"gpu-next"
                        and get(b"video-params/pixelformat") == b"vulkan"
                        and get(b"video-out-params/pixelformat") == b"vulkan"
                        and get(b"video-params/hw-pixelformat") == b"nv12"
                        and get(b"video-out-params/hw-pixelformat") == b"nv12"
                        and b"fruc_vulkan" in get(b"vf")):
                    fps = float(get(b"estimated-vf-fps") or 0)
                    src = float(get(b"container-fps") or 0)
                    if abs(src - 24) < 0.01 and abs(fps - src * 2) < 0.2:
                        samples.append(fps)
                        if len(samples) == 5:
                            print("Vulkan NV12, 24 ->", round(fps, 3), "fps; cadence and pixels unverified")
                            return None
                        continue
                samples.clear()
        return "no Vulkan UUID selected" if not device else "Vulkan path or 2x rate not verified"
    finally:
        destroy(h)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dll", type=Path, default=ROOT / "target/fast/libmpv-2.dll")
    parser.add_argument("--uuid", type=uuid.UUID, help="explicit NVIDIA Vulkan device UUID")
    args = parser.parse_args()
    folder = ROOT / "target/nv-motion"
    folder.mkdir(exist_ok=True, parents=True)
    clip = folder / "probe.mp4"
    with tempfile.TemporaryDirectory(dir=folder) as tmp:
        os.environ.update(TURKOSTREAM_DATA=tmp, TURKOSTREAM_CONFIG=tmp)
        if not clip.exists():
            generated = Path(tmp) / "clip.mp4"
            subprocess.run(["ffmpeg", "-v", "error", "-f", "lavfi", "-i",
                            "testsrc2=size=1280x720:rate=24:duration=6", "-c:v", "libx264",
                            "-preset", "veryfast", "-pix_fmt", "yuv420p", str(generated)],
                           check=True, timeout=30)
            generated.rename(clip)
        reason = run(args.dll, clip, args.uuid)
        if reason:
            print("INACTIVE:", reason)
            return 2
        return 0


if __name__ == "__main__":
    raise SystemExit(main())

