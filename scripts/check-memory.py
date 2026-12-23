#!/usr/bin/env python3
"""Repeat everyday shell actions in a private Umbriel and fail if rustid keeps growing.

An idle sample cannot see slow growth, and RSS alone hides pages the kernel has
swapped out. Every scenario gets a fresh daemon. It is warmed up first, then the
slope of private and shared memory including swap is fitted over the remaining cycles.

The scenario "mixed" rotates through all actions. It shows the footprint of a long
session and has a size limit. A leak in one action is diluted there, so only the
separate scenarios can rule one out.

    check-memory.py [--cycles N] [--only NAME,...] [--json FILE] [--bin DIR]
"""
import argparse
from contextlib import ExitStack
import json
import os
from pathlib import Path
import re
import runpy
import signal
import subprocess as sp
import sys
import tempfile
import time

from PIL import Image

ROOT = Path(__file__).resolve().parents[1]
BIN = ROOT / "target/release"
blur = runpy.run_path(str(ROOT / "scripts/check-popup-blur.py"))
require, until, stop = (blur[key] for key in ("require", "until", "stop"))
SAMPLES = 10
# Fitted growth per cycle after warm-up. A dock leaked on every reload was 3.3.
MAX_KIB_PER_CYCLE = 2.0
MAX_MIXED_MIB = 60
WALLPAPERS = 24

PACTL = """#!/bin/sh
case "$*" in
subscribe) exec /usr/bin/tail -n 0 -f "$TMPDIR/audio.events";;
get-default-sink) echo stub;;
get-source-mute*) echo 'Mute: no';;
'--format=json list sinks') echo '[{"name":"stub","description":"Test","mute":false,"volume":{"mono":{"value":32768,"value_percent":"50%"}}}]';;
'--format=json list sink-inputs') /usr/bin/cat "$TMPDIR/streams.json";;
--format=json*) echo '[]';;
set-sink-volume*) exit 0;;
*) exit 1;;
esac
"""


def memory(pid):
    """Heap and window buffers (memfd), plus swapped heap, in KiB. File pages are reclaimable."""
    text = Path(f"/proc/{pid}/status").read_text()
    fields = {k: int(v) for k, v in re.findall(r"^(RssAnon|RssShmem|VmSwap):\s+(\d+)", text, re.M)}
    return fields["RssAnon"] + fields["RssShmem"] + fields["VmSwap"]


def slope(points):
    """Least-squares KiB per cycle."""
    n = len(points)
    mx = sum(x for x, _ in points) / n
    my = sum(y for _, y in points) / n
    return sum((x - mx) * (y - my) for x, y in points) / sum((x - mx) ** 2 for x, _ in points)


class Desktop:
    def __init__(self, work, cleanup):
        self.work, self.cleanup = work, cleanup
        require(re.fullmatch(r"[/a-zA-Z0-9._-]+", str(work)) and len(str(work)) < 75, "unsafe or long TMPDIR")
        for name in ("bin", "home", "rt", "data/applications", "shared", "cache", "state", "config/rusti",
                     "light/panel", "walls"):
            (work / name).mkdir(mode=0o700, parents=True)
        self.rt = rt = work / "rt"
        cfg = work / "config/rusti"
        for name in ("icons", "glib-2.0", "mime", "glycin-loaders", "applications"):
            (work / "shared" / name).symlink_to(Path("/usr/share") / name)
        for name in ("theme.toml", "style.css"):
            (cfg / name).write_bytes((ROOT / "config" / name).read_bytes())
        (cfg / "config.toml").write_text(
            f'[bar]\nstart = ["widget:probe", "clock", "workspaces"]\n[widgets.probe]\n'
            f'[launcher]\nwallpaper_dir = "{work}/walls"\nwallpaper_command = ["/usr/bin/true"]\n')
        for n in range(WALLPAPERS):
            tint = (n * 9 % 256, n * 31 % 256, n * 57 % 256)
            Image.radial_gradient("L").resize((1920, 1080)).convert("RGB").point(
                [min(255, v // 2 + c // 2) for c in tint for v in range(256)]).save(work / f"walls/{n:02}.png")
        (work / "audio.events").touch()
        (work / "streams.json").write_text("[]")
        for n in range(4):
            Image.new("RGB", (640, 640), (40 * n, 90, 200 - 40 * n)).save(work / f"cover-{n}.png")
        (work / "light/panel/max_brightness").write_text("100")
        (work / "light/panel/brightness").write_text("60")
        for name in ("umbriel", "cliphist"):
            (work / "bin" / name).symlink_to(f"/usr/bin/{name}")
        for name, text in (("pactl", PACTL), ("wl-copy", "#!/bin/sh\nexec /usr/bin/cat >/dev/null\n")):
            (work / "bin" / name).write_text(text)
            (work / "bin" / name).chmod(0o700)
        node = blur["find_non_nvidia_render_node"]()
        require(node, "no non-NVIDIA render node")
        bus = f"unix:path={rt}/bus"
        self.env = dict(
            PATH=str(work / "bin"), HOME=str(work / "home"), TMPDIR=str(work), LANG="C.UTF-8", TZ="UTC0",
            XDG_RUNTIME_DIR=str(rt), XDG_DATA_HOME=str(work / "data"), XDG_DATA_DIRS=str(work / "shared"),
            XDG_CONFIG_HOME=str(work / "config"), XDG_CONFIG_DIRS=str(work / "config"),
            XDG_CACHE_HOME=str(work / "cache"), XDG_STATE_HOME=str(work / "state"), RUSTI_CONFIG_DIR=str(cfg),
            RUSTI_CONTROL_SOCKET=str(rt / "ctl"), RUSTI_RENDERER="cairo", RUSTI_BACKLIGHT_ROOT=str(work / "light"),
            GDK_BACKEND="wayland", GTK_A11Y="none", WLR_BACKENDS="headless", WLR_LIBINPUT_NO_DEVICES="1",
            WLR_RENDER_DRM_DEVICE=str(node), DBUS_SESSION_BUS_ADDRESS=bus, DBUS_SYSTEM_BUS_ADDRESS=bus)
        (work / "bus.conf").write_text(
            f'<busconfig><type>session</type><listen>{bus}</listen><auth>EXTERNAL</auth><policy context="default">'
            '<allow send_destination="*"/><allow receive_sender="*"/><allow own="*"/></policy></busconfig>')
        self.start("bus.log", "/usr/bin/dbus-daemon", "--nofork", "--config-file=bus.conf")
        until((rt / "bus").is_socket, "private bus")
        (work / "umbriel.toml").write_text(
            '[general]\nautostart = []\nxwayland = false\nshow_cheatsheet = false\n'
            '[output.HEADLESS-1]\nmode = "1920x1080@60"\nscale = 1.0\n')
        compositor = self.start("umbriel.log", "/usr/bin/umbriel", "-c", work / "umbriel.toml")
        ipc = until(lambda: next(rt.glob("umbriel-wayland-*.sock"), None), "private Umbriel")
        display = ipc.stem.removeprefix("umbriel-")
        self.env.update(UMBRIEL_SOCKET=str(ipc), WAYLAND_DISPLAY=display)
        self.pointer = blur["VirtualPointer"](rt, display, compositor.pid, 1920, 1080)
        self.cleanup.callback(self.pointer.close)
        for n in range(40):
            sp.run(["/usr/bin/cliphist", "store"], input=f"clip {n} ".encode() * 40, cwd=work, env=self.env,
                   check=True, timeout=5)

    def start(self, name, *args):
        with (self.work / name).open("wb") as log:
            child = sp.Popen(args, env=self.env, cwd=self.work, stdin=sp.DEVNULL, stdout=log, stderr=log)
        self.cleanup.callback(stop, child)
        return child

    def run(self, *args):
        result = sp.run(args, env=self.env, cwd=self.work, stdin=sp.DEVNULL, capture_output=True, timeout=10)
        require(result.returncode == 0, f"{Path(args[0]).name} failed ({result.returncode}): {result.stderr[-200:]!r}")
        return result.stdout

    def ctl(self, *args):
        return self.run(BIN / "rustictl", *args)

    def mapped(self, namespace):
        return any(layer["mapped"] and layer["namespace"] == namespace
                   for layer in json.loads(self.run("/usr/bin/umbriel", "layers", "--json")))

    def daemon(self):
        # No host /run, sysfs, home, devices or network, as in check-control-center.py.
        preload = os.environ.get("RUSTI_MEMORY_PRELOAD")
        extra = ["--ro-bind", preload, "/probe.so", "--setenv", "LD_PRELOAD", "/probe.so"] if preload else []
        for name in ("MALLOC_ARENA_MAX", "GLIBC_TUNABLES"):
            if value := os.environ.get(name):
                extra += ["--setenv", name, value]
        child = self.start(
            "rustid.log", "/usr/bin/bwrap", "--unshare-all", "--as-pid-1", "--die-with-parent",
            "--ro-bind", "/usr", "/usr", "--ro-bind", "/etc/fonts", "/etc/fonts", "--symlink", "usr/lib", "/lib",
            "--symlink", "usr/lib", "/lib64", "--symlink", "usr/bin", "/bin", "--dev", "/dev", "--proc", "/proc",
            "--bind", self.work, self.work, *extra, "--ro-bind", BIN / "rustid", "/rustid", "/rustid")
        until((self.rt / "ctl").is_socket, "sandboxed rustid")
        until(lambda: self.mapped("rusti-bar"), "bar")
        pid = int(Path(f"/proc/{child.pid}/task/{child.pid}/children").read_text().split()[0])
        require(Path(f"/proc/{pid}/exe").samefile(BIN / "rustid"), "unexpected rustid child")
        return child, pid


def popup(desk, namespace, *args, dwell=0.12):
    def cycle(_):
        desk.ctl("toggle", *args)
        until(lambda: desk.mapped(namespace), f"open {args}")
        time.sleep(dwell)
        desk.ctl("toggle", *args)
        until(lambda: not desk.mapped(namespace), f"close {args}")
    return cycle


def scenarios(desk):
    launcher = {f"launcher-{mode}": popup(desk, "rusti-launcher", "launcher", "--mode", mode,
                                          dwell=0.35 if mode == "wallpaper" else 0.12)
                for mode in ("apps", "clipboard", "wallpaper", "emoji")}

    def notify(n):
        desk.run("/usr/bin/notify-send", "-t", "0", "-a", f"App {n % 5}", f"Subject {n}", "Body text " * 12)
        if n % 8 == 7:
            desk.ctl("notification", "clear")

    def osd(n):
        desk.ctl("osd", "brightness-up" if n % 2 else "brightness-down")
        time.sleep(0.05)

    def widget(n):
        desk.ctl("widget", "set", "probe", json.dumps({"text": str(n % 100), "tooltip": f"Value {n}"}))
        time.sleep(0.03)

    def window(_):
        child = sp.Popen(["/usr/bin/foot", "-c", "/dev/null", "/usr/bin/sleep", "60"], env=desk.env, cwd=desk.work,
                         stdin=sp.DEVNULL, stdout=sp.DEVNULL, stderr=sp.DEVNULL)
        try:
            until(lambda: json.loads(desk.run("/usr/bin/umbriel", "windows", "--json")), "window")
            time.sleep(0.1)
        finally:
            stop(child)
        until(lambda: not json.loads(desk.run("/usr/bin/umbriel", "windows", "--json")), "window close")

    def titles(_):
        # Agents and browsers rewrite their title many times a minute.
        script = 'n=0; while [ $n -lt 20 ]; do printf "\\033]2;%s working %s\\007" "$$" "$n"; n=$((n+1)); /usr/bin/sleep .02; done'
        child = sp.Popen(["/usr/bin/foot", "-c", "/dev/null", "/bin/sh", "-c", script], env=desk.env, cwd=desk.work,
                         stdin=sp.DEVNULL, stdout=sp.DEVNULL, stderr=sp.DEVNULL)
        desk.cleanup.callback(stop, child)
        require(child.wait(timeout=10) == 0, "title fixture")

    def reload(_):
        desk.ctl("reload")
        time.sleep(0.05)

    def bar_popup(x, y):
        desk.pointer.click(x, y)
        until(lambda: desk.mapped("rusti-popup"), "bar popup")
        time.sleep(0.12)
        desk.pointer.click(1500, 800)
        until(lambda: not desk.mapped("rusti-popup"), "bar popup dismissal")

    def calendar(_):
        bar_popup(18, 24)

    def dashboard(n):
        sections = [{"title": f"Provider {i}", "meters": [{"label": "Week", "percent": (n + i) % 100}]} for i in range(6)]
        desk.ctl("widget", "set", "probe", json.dumps({"text": "42", "panel": {"title": "Usage", "sections": sections}}))
        time.sleep(0.05)
        bar_popup(18, 16)
        desk.ctl("widget", "set", "probe", '{"visible":false}')
        time.sleep(0.05)

    def accent(n):
        desk.ctl("theme", "from-wallpaper", desk.work / f"walls/{n % WALLPAPERS:02}.png")
        if n % 8 == 7:
            desk.ctl("theme", "restore")

    def audio(n):
        streams = [{"index": i, "sink": 0, "mute": False, "volume": {"mono": {"value": 32768, "value_percent": f"{n % 100}%"}},
                    "properties": {"application.name": f"Player {i}"}} for i in range(n % 6)]
        (desk.work / "streams.json").write_text(json.dumps(streams))
        with (desk.work / "audio.events").open("a") as events:
            events.write("Event 'change' on sink-input #1\nEvent 'change' on sink #0\n")
        time.sleep(0.12)

    def media(n):
        ready = desk.work / "ready"
        ready.unlink(missing_ok=True)
        player = desk.start("player.log", "/usr/bin/python3", "-B", ROOT / "scripts/mock-tray-mpris.py", "--ready-file",
                            "ready", "--cover", (desk.work / f"cover-{n % 4}.png").as_uri())
        until(ready.is_file, "private tray and player")
        desk.ctl("toggle", "control-center")
        until(lambda: desk.mapped("rusti-popup"), "media control center")
        time.sleep(0.3)
        desk.ctl("toggle", "control-center")
        until(lambda: not desk.mapped("rusti-popup"), "media control center dismissal")
        stop(player)

    def outputs(_):
        def bars(count):
            layers = json.loads(desk.run("/usr/bin/umbriel", "layers", "--json"))
            return sum(layer["mapped"] and layer["namespace"] == "rusti-bar" for layer in layers) == count
        desk.run("/usr/bin/umbriel", "output-create", "EXTRA", "1920x1080@60")
        until(lambda: bars(2), "second bar")
        time.sleep(0.1)
        desk.run("/usr/bin/umbriel", "output-destroy", "EXTRA")
        until(lambda: bars(1), "second bar removal")

    actions = {"control-center": popup(desk, "rusti-popup", "control-center"), **launcher, "notifications": notify,
               "osd": osd, "widget": widget, "windows": window, "titles": titles, "reload": reload, "calendar": calendar,
               "dashboard": dashboard, "accent": accent, "audio": audio, "media": media, "outputs": outputs}

    def mixed(n):
        desk.ctl("widget", "set", "probe", '{"visible":false}')
        list(actions.values())[n % len(actions)](n)

    return {"idle": lambda _: time.sleep(0.2), **actions, "mixed": mixed}


def measure(desk, name, action, cycles):
    child, pid = desk.daemon()
    began = time.monotonic()
    warm = max(cycles // 4, 10)
    baseline = memory(pid)
    for n in range(warm):
        action(n)
    points = []
    step = max(cycles // SAMPLES, 1)
    for n in range(cycles):
        if n % step == 0:
            time.sleep(0.4)
            points.append((n, memory(pid)))
        action(n)
    time.sleep(1)
    points.append((cycles, memory(pid)))
    result = dict(scenario=name, start_kib=baseline, warm_kib=points[0][1], end_kib=points[-1][1],
                  kib_per_cycle=round(slope(points), 2), points=points, seconds=round(time.monotonic() - began))
    if os.environ.get("RUSTI_MEMORY_PRELOAD"):
        os.kill(pid, signal.SIGUSR2)
        time.sleep(1)
        result["probe"] = re.findall(r"^PROBE .*", (desk.work / "rustid.log").read_text(errors="replace"), re.M)
        result["trimmed_kib"] = memory(pid)
    desk.ctl("quit")
    require(child.wait(timeout=5) == 0, "unclean shutdown")
    log = (desk.work / "rustid.log").read_text(errors="replace")
    require(not re.search("Gtk-WARNING|Gtk-CRITICAL|GLib-|panicked at", log), "GTK or runtime diagnostic: " + log[-800:])
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--cycles", type=int, default=400)
    parser.add_argument("--only", default="")
    parser.add_argument("--json", type=Path)
    parser.add_argument("--bin", type=Path, default=BIN, help="directory with rustid and rustictl")
    args = parser.parse_args()
    globals()["BIN"] = args.bin.resolve()
    require(args.cycles >= SAMPLES, f"--cycles must be at least {SAMPLES}")
    results = []
    with tempfile.TemporaryDirectory(prefix="mem-", dir=os.environ.get("TMPDIR")) as tmp, ExitStack() as cleanup:
        desk = Desktop(Path(tmp).resolve(), cleanup)
        available = scenarios(desk)
        chosen = [name for name in args.only.split(",") if name] or list(available)
        require(set(chosen) <= set(available), f"choose from {', '.join(available)}")
        for name in chosen:
            result = measure(desk, name, available[name], args.cycles)
            results.append(result)
            print(f"{name:20} {result['start_kib']/1024:6.1f} -> {result['warm_kib']/1024:6.1f} -> "
                  f"{result['end_kib']/1024:6.1f} MiB  {result['kib_per_cycle']:+8.2f} KiB/cycle  "
                  f"({args.cycles} cycles, {result['seconds']} s)", flush=True)
            for line in result.get("probe", []):
                print("    ", line, f"trimmed to {result['trimmed_kib']/1024:.1f} MiB")
            if args.json:
                args.json.write_text(json.dumps(results, indent=1))
    growing = [r["scenario"] for r in results
               if r["scenario"] != "mixed" and r["kib_per_cycle"] > MAX_KIB_PER_CYCLE]
    if growing:
        sys.exit(f"FAIL: memory still grows after warm-up: {', '.join(growing)}")
    large = [r for r in results if r["scenario"] == "mixed" and r["end_kib"] > MAX_MIXED_MIB * 1024]
    if large:
        sys.exit(f"FAIL: mixed use ends above {MAX_MIXED_MIB} MiB")
    print("PASS: no measured scenario grows after warm-up")


def interrupted(*_):
    raise SystemExit("interrupted")


if __name__ == "__main__":
    for sig in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, interrupted)
    main()
