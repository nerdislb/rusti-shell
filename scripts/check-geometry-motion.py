#!/usr/bin/env python3
"""Verify 36 px bar geometry, immediate input release on close, reduced motion,
rapid reopening, and post-animation idle CPU in an isolated environment.

Never touches the host desktop session, host audio, or either host D-Bus.

Use `--fixtures-only` on hosts without Umbriel to verify default profile geometry,
non-widening CSS rules, finite motion keyframes, and GTK4 CSS parsing offline.
"""
import argparse
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import signal
import socket
import struct
import subprocess as sp
import sys
import tempfile
import time
import tomllib

ROOT = Path(__file__).resolve().parents[1]
BIN = ROOT / "target/release"


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def until(check, label, seconds=6.0, poll=0.04):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        value = check()
        if value:
            return value
        time.sleep(poll)
    raise RuntimeError(f"timeout: {label}")


def stop(child):
    if child.poll() is None:
        child.terminate()
        try:
            child.wait(timeout=3)
        except sp.TimeoutExpired:
            child.kill()
            child.wait(timeout=3)


def unescape_rust_string(raw: str) -> str:
    unwrapped = re.sub(r"\\\n[ \t]*", "", raw)
    return unwrapped.replace("\\n", "\n").replace('\\"', '"')


def extract_rust_str_const(source: str, name: str) -> str:
    m = re.search(rf'pub const {re.escape(name)}:\s*&str\s*=\s*"((?:[^"\\]|\\.)*)";', source, re.S)
    require(m is not None, f"{name} constant not found")
    return unescape_rust_string(m.group(1))


def verify_fixtures_only():
    # 1. Default profile keeps bar width strictly at 36 logical px and bounded motion config.
    cfg = tomllib.loads((ROOT / "config/config.toml").read_text(encoding="utf-8"))
    require(not cfg.get("widgets"), "remove local [widgets] definitions from config/config.toml")
    require(cfg.get("bar", {}).get("width") == 36, f"expected bar.width == 36, got {cfg.get('bar')}")
    anim = cfg.get("animations", {})
    require(isinstance(anim.get("enabled"), bool), "missing animations.enabled")
    require(100 <= int(anim.get("duration_ms", -1)) <= 200, f"duration_ms out of 100..=200: {anim}")
    require(0 <= int(anim.get("intensity", -1)) <= 100, f"unbounded intensity: {anim}")

    # 2. Neither DEFAULT_BAR_CSS nor config/style.css adds outer horizontal borders widening the bar.
    css_rs = (ROOT / "crates/rusti-ui/src/css.rs").read_text(encoding="utf-8")
    default_bar_css = extract_rust_str_const(css_rs, "DEFAULT_BAR_CSS")
    style_css = (ROOT / "config/style.css").read_text(encoding="utf-8")
    palette_css = (ROOT / "crates/rusti-ui/src/launcher/palette.css").read_text(encoding="utf-8")
    access_css = (ROOT / "crates/rusti-ui/src/access.css").read_text(encoding="utf-8")
    for label, text in (("DEFAULT_BAR_CSS", default_bar_css), ("config/style.css", style_css)):
        require(
            "border-right:" not in text and "border-left:" not in text,
            f"{label} must use inset box-shadow instead of outer horizontal borders",
        )

    # 3. Motion CSS template (including separate OSD keyframes) never animates layout geometry or loops infinitely.
    motion_rs = (ROOT / "crates/rusti-ui/src/motion.rs").read_text(encoding="utf-8")
    m = re.search(r'r#"(\s*@keyframes rusti-panel-in.*?)"#', motion_rs, re.S)
    require(m is not None, "motion CSS template not found in motion.rs")
    motion_tpl = m.group(1)
    osd_m = re.search(r'let osd = format!\(\s*"((?:[^"\\]|\\.)*)"\s*\);', motion_rs, re.S)
    require(osd_m is not None, "OSD keyframes template not found in motion.rs")
    osd_tpl = osd_m.group(1)
    for label, text in (("motion_tpl", motion_tpl), ("osd_tpl", osd_tpl)):
        for forbidden in ("width:", "min-width:", "max-width:", "margin", "padding", "border-width", "infinite"):
            require(forbidden not in text, f"forbidden property `{forbidden}` in {label}")
    require(
        ".rusti-bar .workspace.urgent {{ transition: none; }}" in motion_tpl,
        "urgent workspace rule must suppress transition",
    )

    # 4. Validate combined CSS with both motion disabled and motion enabled via GTK4 CssProvider.
    import gi

    gi.require_version("Gtk", "4.0")
    from gi.repository import Gtk

    theme = tomllib.loads((ROOT / "config/theme.toml").read_text(encoding="utf-8"))
    tokens = "\n".join(
        f"@define-color rusti_{key} {theme[key]};"
        for key in ("bg", "surface", "surface_hover", "fg", "muted", "accent", "warning", "error", "border")
    )
    bar_opacity = float(cfg.get("bar", {}).get("opacity", 0.75))
    require("alpha(@rusti_bg, 0.750)" in default_bar_css, "missing bar opacity placeholder")
    rendered_defaults = default_bar_css.replace(
        "alpha(@rusti_bg, 0.750)", f"alpha(@rusti_bg, {bar_opacity:.3f})", 1
    )
    rendered_osd = osd_tpl.replace("{{", "{").replace("}}", "}").replace("{lift}", "12.0").replace("{alpha}", "0.15")
    rendered_motion = (
        motion_tpl.replace("{{", "{")
        .replace("}}", "}")
        .replace("{osd}", rendered_osd)
        .replace("{ms}", "150")
        .replace("{radius_ms}", "150")
        .replace("{out}", "120")
        .replace("{slide}", "18.0")
        .replace("{lift}", "12.0")
        .replace("{alpha}", "0.15")
        .replace("{rise}", "10.0")
        .replace("{hover}", "1.1")
        .replace("{nudge}", "1.5")
        .replace("{lift_icon}", "2.5")
        .replace("{label_y}", "5.0")
        .replace("{label_alpha}", "0.4")
        .replace("{tap}", "50")
        .replace("{press}", "0.93")
    )
    for mode, extra in (("reduced-motion", ""), ("motion-enabled", rendered_motion)):
        combined = f"{tokens}\n\n{rendered_defaults}\n{palette_css}\n{access_css}\n{style_css}\n{extra}\n"
        provider = Gtk.CssProvider()
        errors = []
        provider.connect("parsing-error", lambda _p, _s, err: errors.append(str(err)))
        provider.load_from_string(combined)
        require(not errors, f"GTK4 CSS parse errors ({mode}): {errors}")

    print("Geometry, input-release, and reduced-motion offline fixtures: OK")


def recv_exact(sock: socket.socket, count: int) -> bytes:
    chunks = bytearray()
    while len(chunks) < count:
        part = sock.recv(count - len(chunks))
        if not part:
            raise RuntimeError(f"unexpected EOF on Wayland socket (expected {count} bytes, got {len(chunks)})")
        chunks.extend(part)
    return bytes(chunks)


def read_wl_event(sock: socket.socket):
    obj, header = struct.unpack("II", recv_exact(sock, 8))
    opcode = header & 0xFFFF
    msg_size = header >> 16
    require(msg_size >= 8, f"invalid Wayland message size {msg_size}")
    payload = recv_exact(sock, msg_size - 8) if msg_size > 8 else b""
    if obj == 1 and opcode == 0:
        err_obj, err_code, slen = struct.unpack_from("III", payload, 0)
        msg = payload[12 : 12 + max(0, slen - 1)].decode("utf-8", errors="replace")
        raise RuntimeError(f"Wayland protocol error on obj={err_obj} code={err_code}: {msg}")
    return obj, opcode, payload


class VirtualPointer:
    def __init__(self, rt: Path, wayland_display: str, compositor_pid: int, width: int, height: int):
        self.width = width
        self.height = height
        self.sock = None
        self._sync_id = 6
        try:
            self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            self.sock.settimeout(3)
            self.sock.connect(str(rt / wayland_display))
            peer = struct.unpack("3i", self.sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
            require(peer[:2] == (compositor_pid, os.getuid()), "unexpected Wayland compositor peer")
            self._wire(1, 1, self._args(2))
            self._wire(1, 0, self._args(3))
            ptr_mgr = None
            while True:
                obj, opcode, data = read_wl_event(self.sock)
                if obj == 3:
                    break
                if obj == 2 and opcode == 0 and data[8:].startswith(b"zwlr_virtual_pointer_manager_v1\0"):
                    ptr_mgr = data[:-4] + self._args(1, 4)
            require(ptr_mgr is not None, "headless Umbriel missing zwlr_virtual_pointer_manager_v1")
            self._wire(2, 0, ptr_mgr)
            self._wire(4, 0, self._args(0, 5))
            self.roundtrip()
            # Brief pause for rustid to process wl_seat.capabilities and bind wl_pointer.
            time.sleep(0.15)
        except Exception:
            self.close()
            raise

    def _wire(self, oid, op, payload=b""):
        assert self.sock is not None
        self.sock.sendall(struct.pack("II", oid, op + ((8 + len(payload)) << 16)) + payload)

    @staticmethod
    def _args(*vals):
        return struct.pack("I" * len(vals), *vals)

    @staticmethod
    def _now():
        return int(time.monotonic() * 1000) & 0xFFFFFFFF

    def roundtrip(self):
        assert self.sock is not None
        cb = self._sync_id
        self._sync_id += 1
        self._wire(1, 0, self._args(cb))
        while True:
            obj, _op, _data = read_wl_event(self.sock)
            if obj == cb:
                break

    def click(self, x: int, y: int, hold: float = 0.015, *, button: int = 272):
        self._wire(5, 1, self._args(self._now(), x, y, self.width, self.height))
        self._wire(5, 4)
        time.sleep(hold)
        for down in (1, 0):
            self._wire(5, 2, self._args(self._now(), button, down))
            self._wire(5, 4)
            time.sleep(hold)
        self.roundtrip()

    def close(self):
        if self.sock is not None:
            try:
                self.sock.close()
            finally:
                self.sock = None


def find_non_nvidia_render_node():
    for path in sorted(Path("/dev/dri").glob("renderD*")):
        vendor_file = Path("/sys/class/drm") / path.name / "device/vendor"
        if not vendor_file.is_file():
            continue
        try:
            if vendor_file.read_text(encoding="utf-8").strip() != "0x10de":
                return path
        except OSError:
            continue
    return None


def set_motion_config(plain: str, enabled: bool, duration_ms: int = 150, intensity: int = 100) -> str:
    enabled_str = "true" if enabled else "false"
    out = re.sub(
        r"(\[animations\][^\[]*?)enabled\s*=\s*(?:true|false)",
        rf"\1enabled = {enabled_str}",
        plain,
        count=1,
        flags=re.S,
    )
    out = re.sub(
        r"(\[animations\][^\[]*?)duration_ms\s*=\s*\d+",
        rf"\1duration_ms = {duration_ms}",
        out,
        count=1,
        flags=re.S,
    )
    out = re.sub(
        r"(\[animations\][^\[]*?)intensity\s*=\s*\d+",
        rf"\1intensity = {intensity}",
        out,
        count=1,
        flags=re.S,
    )
    checked = tomllib.loads(out)
    require(
        checked["animations"]["enabled"] is enabled
        and checked["animations"]["duration_ms"] == duration_ms
        and checked["animations"]["intensity"] == intensity,
        f"failed to update [animations] to enabled={enabled}, duration_ms={duration_ms}, intensity={intensity}",
    )
    return out


def idle_cpu_check(pid: int, seconds: int):
    proc = Path("/proc") / str(pid)

    def ticks():
        fields = (proc / "stat").read_text(encoding="utf-8").rsplit(")", 1)[1].split()
        return int(fields[11]) + int(fields[12])

    start = time.monotonic()
    initial = ticks()
    time.sleep(seconds)
    cpu = 100.0 * (ticks() - initial) / os.sysconf("SC_CLK_TCK") / (time.monotonic() - start)
    mem = {
        k: int(v)
        for k, v in re.findall(
            r"^(Rss|Pss):\s+(\d+)", (proc / "smaps_rollup").read_text(encoding="utf-8"), re.M
        )
    }
    require("nvidia" not in (proc / "maps").read_text(encoding="utf-8").lower(), "NVIDIA mapping")
    print(f"Post-animation {seconds}s idle: RSS={mem['Rss']/1024:.2f} MiB PSS={mem['Pss']/1024:.2f} MiB CPU={cpu:.4f}%")
    require(cpu < 0.2 and mem["Rss"] < 120 * 1024, f"idle budget exceeded: cpu={cpu:.4f}% rss={mem['Rss']}")


def window_rect_overlap(a: dict, b: dict):
    """Return center (x, y) of the overlap between layer `a` and window `b`, or None."""
    ax, ay, aw, ah = int(a["x"]), int(a["y"]), int(a["w"]), int(a["h"])
    bx = int(b.get("x", b.get("geometry", {}).get("x", 0)))
    by = int(b.get("y", b.get("geometry", {}).get("y", 0)))
    bw = int(b.get("w", b.get("width", b.get("geometry", {}).get("width", 0))))
    bh = int(b.get("h", b.get("height", b.get("geometry", {}).get("height", 0))))
    if bw <= 0 or bh <= 0:
        return None
    x0 = max(ax, bx)
    y0 = max(ay, by)
    x1 = min(ax + aw, bx + bw)
    y1 = min(ay + ah, by + bh)
    if x1 - x0 < 8 or y1 - y0 < 8:
        return None
    return ((x0 + x1) // 2, (y0 + y1) // 2)


def check_profiles(work, run, start, ctl, mapped):
    """Use only the harness's private display, control socket and D-Bus."""
    def status():
        return json.loads(ctl("status", "--json"))

    def check(count, visible, quiet, private):
        def ready():
            report = status()
            desktop = report["desktop"]
            return (desktop["active_profiles"] == count and desktop["bar_visible"] == visible
                    and report["dnd_active"] == quiet and desktop["calendar_private"] == private
                    and len(mapped("rusti-bar")) == int(visible))
        until(ready, f"profile state {(count, visible, quiet, private)}")

    rules = [
        dict(app="match-game", enabled=True, background=False, hide_bar=True,
             quiet=True, awake=False, private=False),
        dict(app="match-live", enabled=True, background=True, hide_bar=False,
             quiet=True, awake=True, private=True),
    ]
    state = work / "state/rusti"
    state.mkdir(mode=0o700, exist_ok=True)
    file = state / "desk-profiles.json"
    file.write_text(json.dumps(rules))
    file.chmod(0o600)
    ctl("reload-profiles")
    check(0, True, False, False)
    ctl("toggle", "dnd")
    check(0, True, True, False)
    game = start("game", "foot", "-a", "match-game", "sleep", "180")
    check(1, False, True, False)
    ctl("toggle", "bar")
    check(1, True, True, False)
    run("notify-send", "Synthetic focus test")
    editor = start("editor", "foot", "-a", "match-game-editor", "sleep", "180")
    check(0, True, True, False)
    ctl("toggle", "dnd")
    check(0, True, False, False)
    stop(editor)
    check(1, False, True, False)
    live = start("live", "foot", "-a", "match-live", "sleep", "180")
    check(1, True, True, True)
    stop(live)
    check(1, False, True, False)
    ctl("toggle", "dnd")
    check(1, False, False, False)
    ctl("focus", "on")
    check(1, False, True, True)
    ctl("focus", "off")
    check(1, False, False, False)
    game.kill()
    game.wait(timeout=4)
    check(0, True, False, False)
    require(not mapped("rusti-notification") and status()["notification_unread"] == 1, "replayed toast")
    live = start("live2", "foot", "-a", "match-live", "sleep", "180")
    check(1, True, True, True)
    game = start("game2", "foot", "-a", "match-game", "sleep", "180")
    check(2, False, True, True)
    require(status()["desktop"]["awake_requested"], "missing idle request")
    file.write_text("invalid")
    ctl("reload-profiles", success=False)
    check(2, False, True, True)
    ctl("reload")
    require(status()["desktop"]["profiles_error"], "invalid file should remain visible")
    check(2, False, True, True)
    file.write_text("[]")
    ctl("reload-profiles")
    check(0, True, False, False)
    require(not status()["desktop"]["awake_requested"], "stale idle request")
    require(not status()["desktop"]["profiles_error"], "profile reload did not recover")
    stop(game)
    stop(live)
    print("Apps, overlap, manual overrides, crash, private clock, invalid reload and unread history OK", flush=True)
    ctl("focus", "on", "--minutes", "25")
    check(0, True, True, True)
    ctl("toggle", "focus")
    check(0, True, False, False)
    ctl("focus", "on", "--minutes", "1")
    check(0, True, True, True)
    until(lambda: not status()["desktop"]["focus"], "one-minute expiration", seconds=65, poll=.5)
    check(0, True, False, False)
    ctl("doctor")
    print("Focus start, cancellation and timed expiry OK")


def run_full_compositor_check(work: Path, children: list, idle_secs: int, profiles=False, previews=False, recovery=False, accessibility=False, focus_cycles=0):
    require(
        re.fullmatch(r"[/a-zA-Z0-9._-]+", str(work)) and len(str(work)) < 64,
        f"unsafe or long TMPDIR: {work}",
    )
    require((BIN / "rustid").is_file() and (BIN / "rustictl").is_file(), "build release binaries first: cargo build --release")

    source = ROOT / "config"
    plain = (source / "config.toml").read_text(encoding="utf-8")
    require(not tomllib.loads(plain).get("widgets"), "remove local widget definitions before testing")
    dev_text = (source / "dev-umbriel.toml").read_text(encoding="utf-8")
    dev_cfg_data = tomllib.loads(dev_text)
    require(
        dev_cfg_data["general"]["autostart"] == [] and "include" not in dev_cfg_data,
        "refusing dev config with autostart or includes",
    )

    for subdir in ("bin", "cache", "state", "home", "config/rusti", "runtime", "data/applications", "xdg-data"):
        (work / subdir).mkdir(parents=True, mode=0o700, exist_ok=True)
    rt = work / "runtime"
    cfg_dir = work / "config/rusti"

    for shared_name in ("icons", "glib-2.0", "mime", "glycin-loaders"):
        src_shared = Path("/usr/share") / shared_name
        if src_shared.exists():
            os.symlink(src_shared, work / "xdg-data" / shared_name)
    for name, icon in (("Notes", "accessories-text-editor"), ("Terminal", "utilities-terminal")):
        (work / "data/applications" / f"{name.lower()}.desktop").write_text(
            f"[Desktop Entry]\nType=Application\nName={name}\nExec=true\nIcon={icon}\n",
            encoding="utf-8",
        )

    node = find_non_nvidia_render_node()
    require(node is not None, "no non-NVIDIA DRM render node found")

    bus_addr = f"unix:path={rt / 'bus'}"
    env = {
        "PATH": f"{work / 'bin'}:{BIN}:/usr/bin:/bin",
        "HOME": str(work / "home"),
        "TMPDIR": str(work),
        "LANG": "C.UTF-8",
        "XDG_RUNTIME_DIR": str(rt),
        "XDG_DATA_HOME": str(work / "data"),
        "XDG_DATA_DIRS": str(work / "xdg-data"),
        "XDG_CACHE_HOME": str(work / "cache"),
        "XDG_STATE_HOME": str(work / "state"),
        "XDG_CONFIG_HOME": str(work / "config"),
        "RUSTI_CONFIG_DIR": str(cfg_dir),
        "RUSTI_CONTROL_SOCKET": str(rt / "ctl"),
        "RUSTI_RENDERER": "cairo",
        "GTK_A11Y": "none",
        "NO_AT_BRIDGE": "1",
        "GDK_BACKEND": "wayland",
        "WLR_BACKENDS": "headless",
        "WLR_LIBINPUT_NO_DEVICES": "1",
        "WLR_RENDER_DRM_DEVICE": str(node),
        "DBUS_SESSION_BUS_ADDRESS": bus_addr,
        "DBUS_SYSTEM_BUS_ADDRESS": bus_addr,
    }
    require(shutil.which("foot", path=env["PATH"]), "foot is required for focus and immediate input-release checks")

    def run(*args, success=True):
        proc = sp.run(args, cwd=work, env=env, capture_output=True, timeout=5)
        require((proc.returncode == 0) == success, f"{args[0]}: rc={proc.returncode} stderr={proc.stderr[:320]!r}")
        return proc.stdout

    def start(name, *args):
        with (work / f"{name}.log").open("wb") as log:
            child = sp.Popen(args, cwd=work, env=env, stdin=sp.DEVNULL, stdout=log, stderr=log)
        children.append(child)
        return child

    def ctl(*args, **kwargs):
        return run(BIN / "rustictl", *args, **kwargs)

    (work / "bus.conf").write_text(
        f"""<busconfig><type>session</type><listen>{bus_addr}</listen>
<auth>EXTERNAL</auth><policy context="default"><allow send_destination="*"/>
<allow receive_sender="*"/><allow own="*"/></policy></busconfig>""",
        encoding="utf-8",
    )
    start("bus", "dbus-daemon", "--nofork", f"--config-file={work / 'bus.conf'}")
    until(lambda: (rt / "bus").is_socket(), "private bus")

    if accessibility:
        import runpy
        access = runpy.run_path(str(ROOT / "scripts/check-accessibility.py"))
        access["prepare"](work, env, start, until)

    audio_pid_path = work / "audio.pid"
    fake_pactl = work / "bin/pactl"
    output_fixture = access["OUTPUT_FIXTURE"] if accessibility else "  --format=json) echo '[]' ;;"
    fake_pactl.write_text(
        f"""#!/bin/sh
case "${{1:-}}" in
  subscribe)
    printf '%s\\n' "$$" > {shlex.quote(str(audio_pid_path))}.tmp.$$
    mv -f {shlex.quote(str(audio_pid_path))}.tmp.$$ {shlex.quote(str(audio_pid_path))}
    exec sleep 300
    ;;
{output_fixture}
  get-default-sink) printf 'stub\\n' ;;
  get-source-mute) printf 'Mute: no\\n' ;;
  *) exit 1 ;;
esac
""",
        encoding="utf-8",
    )
    fake_pactl.chmod(0o700)
    require(shutil.which("pactl", path=env["PATH"]) == str(fake_pactl), "audio isolation failed")

    for name in ("theme.toml", "style.css"):
        shutil.copyfile(source / name, cfg_dir / name)
    # Use 200 ms primary / 160 ms exit (valid within 100..=200) for deterministic mid-exit probes.
    (cfg_dir / "config.toml").write_text(set_motion_config(plain, True, duration_ms=200, intensity=100), encoding="utf-8")

    # Use dwindle layout so two side-by-side foot clients sit predictably at left and right halves.
    test_umbriel = re.sub(r'mode\s*=\s*"scrolling"', 'mode = "dwindle"', dev_text, count=1)
    require(tomllib.loads(test_umbriel)["layout"]["mode"] == "dwindle", "failed to switch dev-umbriel layout to dwindle")
    if previews or accessibility or profiles:
        import runpy
        test = runpy.run_path(str(ROOT / "scripts/check-window-previews.py"))
        env["XDG_SESSION_ID"] = "test"
        start("login", "python3", "-I", "-c", test["LOGIN"])
        until(lambda: (work / "login.ready").exists(), "private login1")
    if previews:
        # Keep all share state local. Feed only synthetic PipeWire graph changes.
        stream = work / "test-pipewire.json"
        stream.write_text("[]\n")
        fake_pw = work / "bin/pw-dump"
        fake_pw.write_text(f"#!/bin/sh\nexec tail -n +1 -s .05 -f {shlex.quote(str(stream))}\n")
        fake_pw.chmod(0o700)
        require(shutil.which("pw-dump", path=env["PATH"]) == str(fake_pw), "privacy isolation failed")
        (work / "data/applications/studio.desktop").write_text(
            "[Desktop Entry]\nType=Application\nName=Studio\nExec=true\nIcon=applications-graphics\n"
        )
        test_umbriel += '\n[[window_rule]]\nmatch.app_id = "^private-app$"\nblock_capture = true\n'
        plain = re.sub(r'^pinned = .*$', 'pinned = []', plain, flags=re.MULTILINE)
        (cfg_dir / "config.toml").write_text(plain.replace('profile = "custom"', 'profile = "ink"'))
        with (cfg_dir / "style.css").open("a") as out:
            out.write((source / "ink-evolution.css").read_text())
    dev_cfg = work / "dev-umbriel.toml"
    dev_cfg.write_text(test_umbriel, encoding="utf-8")

    compositor = start("umbriel", "umbriel", "-c", dev_cfg)
    sock = until(lambda: next((s for s in rt.glob("umbriel-wayland-*.sock") if s.is_socket()), None), "Umbriel IPC")
    display = sock.stem.removeprefix("umbriel-")
    require((rt / display).is_socket(), "missing Wayland display")
    env.update(UMBRIEL_SOCKET=str(sock), WAYLAND_DISPLAY=display)

    outputs = json.loads(run("umbriel", "outputs", "--json"))
    require(len(outputs) == 1 and outputs[0]["name"].startswith("HEADLESS-"), "expected one virtual output")
    logical = outputs[0].get("logical_size") or {}
    out_w = int(logical.get("width") or outputs[0].get("width", 1280))
    out_h = int(logical.get("height") or outputs[0].get("height", 720))

    vptr = None
    clients = []
    try:
        vptr = VirtualPointer(rt, display, compositor.pid, out_w, out_h)
        if previews:
            test["check_startup"](work, cfg_dir, start, BIN, ctl, until, require)
            audio_pid_path.unlink(missing_ok=True)
        daemon = start("rustid", BIN / "rustid")
        until(lambda: (rt / "ctl").is_socket(), "private rustid socket")
        until(audio_pid_path.is_file, "private pactl fixture")
        audio_proc = Path("/proc") / str(int(audio_pid_path.read_text(encoding="utf-8").strip()))
        require(
            f"XDG_RUNTIME_DIR={rt}".encode() in (audio_proc / "environ").read_bytes().split(b"\0"),
            "non-private audio fixture process",
        )

        def mapped(namespace):
            return [
                layer
                for layer in json.loads(run("umbriel", "layers", "--json"))
                if layer["mapped"] and layer["namespace"] == namespace
            ]

        def assert_bar_36(stage: str):
            bars = mapped("rusti-bar")
            require(
                len(bars) == 1
                and bars[0]["x"] == 0
                and bars[0]["w"] == 36
                and bars[0]["exclusive_zone"] == 36
                and bars[0]["h"] == out_h,
                f"bar geometry regression at {stage}: {bars}",
            )

        def windows_list():
            return json.loads(run("umbriel", "windows", "--json"))

        def focused_window_title():
            for win in windows_list():
                if win.get("focused"):
                    return win.get("title")
            return None

        def active_workspace_index():
            for ws in json.loads(run("umbriel", "workspaces", "--json")):
                if ws.get("focused"):
                    return ws.get("index", ws.get("id"))
            return None

        until(lambda: len(mapped("rusti-bar")) == 1, "initial bar")
        if previews:
            test["check"](work, run, start, ctl, mapped, vptr, daemon, until, require, env, compositor)
            ctl("quit")
            require(daemon.wait(timeout=5) == 0, "shell did not stop cleanly")
            return
        assert_bar_36("initial startup")

        if accessibility:
            access["check"](work, run, start, ctl, mapped, daemon, until, require, env, compositor, focus_cycles)
            ctl("quit")
            require(daemon.wait(timeout=5) == 0, "shell did not stop cleanly")
            return

        if recovery:
            import runpy
            recovery_test = runpy.run_path(str(ROOT / "scripts/check-recovery.py"))["check_private"]
            recovery_test(work, run, start, ctl, stop, until, env)
            ctl("quit")
            require(daemon.wait(timeout=5) == 0, "shell did not stop cleanly")
            return

        if profiles:
            check_profiles(work, run, start, ctl, mapped)
            ctl("quit")
            require(daemon.wait(timeout=5) == 0, "shell did not stop cleanly")
            return

        # 1. Focus and workspace changes preserve exact 36 px bar & exclusive zone.
        for title in ("LeftWin", "RightWin"):
            client = sp.Popen(
                ["foot", "-T", title, "-a", title.lower(), "sleep", "90"],
                cwd=work,
                env=env,
                stdin=sp.DEVNULL,
                stdout=sp.DEVNULL,
                stderr=sp.DEVNULL,
            )
            clients.append(client)
            until(lambda t=title: focused_window_title() == t, f"focus {title}")
            assert_bar_36(f"after opening {title}")

        # 2. Immediate pointer & keyboard input release during 160 ms exit animations (Control Center AND Launcher).
        # A quick close can land on either side of the next Wayland frame.
        # Repeat without pausing before close so the first frame is tested.
        release_cases = (
            ("control-center", "rusti-popup", "control_center_open", ("toggle", "control-center")),
            ("launcher", "rusti-launcher", "launcher_mode", ("toggle", "launcher", "--mode", "apps")),
        )
        for surface, namespace, status_field, toggle_args in release_cases * 3:
            if focused_window_title() != "RightWin":
                run("umbriel", "msg", "window-focus-right")
            until(lambda: focused_window_title() == "RightWin", f"focus RightWin before {surface} release test")
            left_win = next((w for w in windows_list() if w.get("title") == "LeftWin"), None)
            require(left_win is not None, "LeftWin disappeared")

            ctl(*toggle_args)
            layers = until(lambda ns=namespace: mapped(ns), f"{surface} map for input-release test")
            until(lambda: len(mapped("rusti-popup-backdrop")) == 1, f"{surface} backdrop map")
            panel = layers[0]
            require(panel["w"] > 0 and panel["h"] > 0, f"invalid {surface} bounds: {panel}")
            overlap = window_rect_overlap(panel, left_win)
            click_pt = overlap if overlap is not None else (int(panel["x"] + panel["w"] // 4), int(panel["y"] + panel["h"] // 2))
            assert_bar_36(f"{surface} open")

            # Close and immediately assert backdrop gone while exiting panel is STILL mapped mid-fade,
            # then click directly on the fading panel over LeftWin so focus switches immediately.
            ctl(*toggle_args)
            until(lambda: not mapped("rusti-popup-backdrop"), f"{surface} backdrop immediate release", seconds=1.0, poll=0.01)
            require(
                len(mapped(namespace)) == 1,
                f"{surface} already unmapped before mid-exit click test (exit finished too early to verify click-through)",
            )
            vptr.click(click_pt[0], click_pt[1], hold=0.01)
            until(
                lambda: focused_window_title() == "LeftWin",
                f"click through exiting {surface} panel must focus LeftWin immediately",
                seconds=1.5,
                poll=0.01,
            )
            require(not json.loads(ctl("status", "--json")).get(status_field), f"{surface} logical state stayed open")
            until(lambda ns=namespace: not mapped(ns), f"{surface} exit tail finish")
            assert_bar_36(f"after immediate input release on {surface}")

        # Focus switches between tiled clients + workspace switches (positional arguments select names, not indices).
        run("umbriel", "msg", "window-focus-right")
        until(lambda: focused_window_title() == "RightWin", "focus RightWin")
        assert_bar_36("after window-focus-right")

        run("umbriel", "msg", "window-focus-left")
        until(lambda: focused_window_title() == "LeftWin", "focus LeftWin")
        assert_bar_36("after window-focus-left")

        run("umbriel", "msg", "workspace-switch", "--index", "2")
        until(lambda: active_workspace_index() == 2, "workspace-switch 2")
        assert_bar_36("after workspace-switch 2")

        run("umbriel", "msg", "workspace-switch", "--index", "1")
        until(lambda: active_workspace_index() == 1, "workspace-switch 1")
        assert_bar_36("after workspace-switch 1")

        # 3. Rapid open/close/reopen sequences proven to occur mid-exit (superseding 160 ms exit tail).
        for surface, namespace, status_field, toggle_args in (
            ("control-center", "rusti-popup", "control_center_open", ("toggle", "control-center")),
            ("launcher", "rusti-launcher", "launcher_mode", ("toggle", "launcher", "--mode", "apps")),
        ):
            ctl(*toggle_args)
            until(lambda ns=namespace: len(mapped(ns)) == 1, f"{surface} open #1")
            until(lambda: len(mapped("rusti-popup-backdrop")) == 1, f"{surface} backdrop #1")
            ctl(*toggle_args)
            until(lambda: not mapped("rusti-popup-backdrop"), f"{surface} backdrop release #1", seconds=1.0, poll=0.01)
            require(len(mapped(namespace)) == 1, f"{surface} exit finished before rapid reopen could run mid-exit")
            ctl(*toggle_args)
            time.sleep(0.28)  # Outlive the superseded 160 ms exit timer.
            require(
                len(mapped(namespace)) == 1 and len(mapped("rusti-popup-backdrop")) == 1,
                f"{surface} reopened mid-exit was closed by stale exit timer or duplicated",
            )
            require(bool(json.loads(ctl("status", "--json")).get(status_field)), f"{surface} state lost after reopen")
            assert_bar_36(f"rapid reopen {surface}")
            ctl(*toggle_args)
            until(lambda ns=namespace: not mapped(ns) and not mapped("rusti-popup-backdrop"), f"{surface} final close")
            assert_bar_36(f"after closing {surface}")

        # Calendar rapid reopen mid-exit (wait for backdrop before closing; assert still leaving before reopen).
        vptr.click(18, 28, hold=0.01)
        cal_layers = until(lambda: mapped("rusti-popup"), "calendar open #1")
        until(lambda: len(mapped("rusti-popup-backdrop")) == 1, "calendar backdrop #1")
        require(cal_layers[0]["y"] < 100, f"expected top-anchored calendar: {cal_layers}")
        vptr.click(out_w - 80, out_h // 2, hold=0.01)
        until(lambda: not mapped("rusti-popup-backdrop"), "calendar backdrop release", seconds=1.0, poll=0.01)
        require(len(mapped("rusti-popup")) == 1, "calendar exit finished before rapid reopen could run mid-exit")
        vptr.click(18, 28, hold=0.01)
        time.sleep(0.28)
        require(len(mapped("rusti-popup")) == 1 and len(mapped("rusti-popup-backdrop")) == 1, "calendar rapid reopen failed")
        vptr.click(out_w - 80, out_h // 2, hold=0.01)
        until(lambda: not mapped("rusti-popup") and not mapped("rusti-popup-backdrop"), "calendar final close")
        assert_bar_36("after calendar rapid reopen")

        # 4. Reduced motion (`enabled = false`, `intensity = 0`) + live reloads: prove strictly instant close (< 90 ms).
        for label, enabled, duration_ms, intensity in (
            ("reduced-motion enabled=false", False, 200, 100),
            ("reduced-motion intensity=0", True, 200, 0),
            ("motion restored", True, 150, 100),
        ):
            (cfg_dir / "config.toml").write_text(
                set_motion_config(plain, enabled, duration_ms=duration_ms, intensity=intensity),
                encoding="utf-8",
            )
            ctl("reload")
            time.sleep(0.10)
            assert_bar_36(f"reload ({label})")
            reduced = (not enabled) or (intensity == 0)
            for surface, namespace, toggle_args in (
                ("control-center", "rusti-popup", ("toggle", "control-center")),
                ("launcher", "rusti-launcher", ("toggle", "launcher", "--mode", "apps")),
            ):
                ctl(*toggle_args)
                until(lambda ns=namespace: len(mapped(ns)) == 1, f"{surface} open ({label})")
                until(lambda: len(mapped("rusti-popup-backdrop")) == 1, f"{surface} backdrop ({label})")
                t0 = time.monotonic()
                ctl(*toggle_args)
                until(lambda ns=namespace: not mapped(ns), f"{surface} close ({label})", seconds=2.0, poll=0.01)
                elapsed = time.monotonic() - t0
                if reduced:
                    # Exit duration would be 160 ms if motion were still running; instant destroy finishes well under 90 ms.
                    require(
                        elapsed < 0.09,
                        f"{surface} took {elapsed*1000:.1f} ms under {label}; expected instant close without exit tail",
                    )
                until(lambda: not mapped("rusti-popup-backdrop"), f"{surface} backdrop clear ({label})", seconds=1.0, poll=0.01)
                assert_bar_36(f"{surface} cycle ({label})")

        # Close test clients and verify post-animation idle CPU budget (< 0.2%).
        for client in clients:
            stop(client)
        clients.clear()

        for ns in ("rusti-popup", "rusti-popup-backdrop", "rusti-launcher", "rusti-osd", "rusti-notification"):
            until(lambda n=ns: not mapped(n), f"no lingering {ns} before idle")
        time.sleep(1.5)
        idle_cpu_check(daemon.pid, idle_secs)
        assert_bar_36("after post-animation idle")

        status = json.loads(ctl("status", "--json"))
        require(status["last_error"] is None, f"daemon reported error: {status}")
        require(audio_proc.exists(), "private pactl subscribe child exited prematurely")

        ctl("quit")
        require(daemon.wait(timeout=5) == 0 and not (rt / "ctl").exists(), "unclean rustid shutdown")
        until(lambda: not audio_proc.exists(), "private pactl subscribe child not reaped")
        log_text = (work / "rustid.log").read_text(encoding="utf-8")
        require(
            not re.search(r"Gtk-WARNING|Gtk-CRITICAL|Gdk-|GLib-|panicked at", log_text),
            f"GTK or runtime diagnostic in rustid.log:\n{log_text[-800:]}",
        )
        print("Geometry, immediate input release, reduced motion, rapid reopen, and idle CPU check: OK")
    finally:
        for client in reversed(clients):
            stop(client)
        if vptr is not None:
            vptr.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--fixtures-only",
        action="store_true",
        help="Verify 36 px default profile, non-widening CSS, finite motion rules, and GTK4 parsing without Umbriel.",
    )
    parser.add_argument(
        "--idle-secs",
        type=int,
        default=30,
        help="Post-animation idle CPU sampling duration in seconds (default: 30, minimum: 15).",
    )
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--profiles", action="store_true", help="Test application rules and timed focus on the private output.")
    modes.add_argument("--accessibility", action="store_true", help="Keyboard and private AT-SPI checks for the bar, popups and Desk.")
    modes.add_argument("--recovery", action="store_true", help="Test settings and session recovery on a private output.")
    modes.add_argument("--previews", action="store_true", help="Test live window previews on an isolated Ink desktop.")
    parser.add_argument("--focus-cycles", type=int, default=0,
                        help="After --accessibility, type into the previous app after each surface closes (1–100 cycles).")
    args = parser.parse_args()
    if args.focus_cycles and (not args.accessibility or args.fixtures_only or not 1 <= args.focus_cycles <= 100):
        parser.error("--focus-cycles requires --accessibility and a count from 1 to 100")

    def interrupted(*_):
        raise SystemExit("interrupted")

    for sig in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, interrupted)

    if args.fixtures_only:
        verify_fixtures_only()
        return

    with tempfile.TemporaryDirectory(prefix="rg-") as name:
        work = Path(name).resolve()
        children = []
        try:
            run_full_compositor_check(work, children, max(15, args.idle_secs), args.profiles, args.previews, args.recovery, args.accessibility, args.focus_cycles)
        except Exception:
            for log in sorted(work.glob("*.log")):
                print(f"--- {log.name} ---", file=sys.stderr)
                print(log.read_text(encoding="utf-8", errors="replace")[-1200:], file=sys.stderr)
            raise
        finally:
            for child in reversed(children):
                stop(child)


if __name__ == "__main__":
    main()
