#!/usr/bin/env python3
"""Verify popup, calendar, and launcher background blur and no-blur fallback contrast.

Never touches the host desktop session, host audio, or either host D-Bus.

Use `--fixtures-only` on hosts without Umbriel to verify layer-rule regex matching,
native GTK 4.24+ panel-only CSS targeting, WCAG fallback contrast on contrasting
backgrounds without blur, and GTK4 CSS parser cleanliness offline.
"""
import argparse
import io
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
import threading
import time
import tomllib

ROOT = Path(__file__).resolve().parents[1]
BIN = ROOT / "target/release"


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def until(check, label, seconds=6.0):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        value = check()
        if value:
            return value
        time.sleep(0.05)
    raise RuntimeError(f"timeout: {label}")


def stop(child):
    if child.poll() is None:
        child.terminate()
        try:
            child.wait(timeout=3)
        except sp.TimeoutExpired:
            child.kill()
            child.wait(timeout=3)


def parse_hex_rgb(raw: str):
    cleaned = raw.strip().lstrip("#")
    require(len(cleaned) == 6, f"expected 6-digit hex color, got {raw!r}")
    return (
        int(cleaned[0:2], 16) / 255.0,
        int(cleaned[2:4], 16) / 255.0,
        int(cleaned[4:6], 16) / 255.0,
    )


def blend_over(fg, alpha: float, bg):
    return tuple(fg[i] * alpha + bg[i] * (1.0 - alpha) for i in range(3))


def mix_rgb(a, b, amount: float):
    return tuple(a[i] * (1.0 - amount) + b[i] * amount for i in range(3))


def relative_luminance(rgb):
    def lin(c):
        return c / 12.92 if c <= 0.03928 else ((c + 0.055) / 1.055) ** 2.4

    return 0.2126 * lin(rgb[0]) + 0.7152 * lin(rgb[1]) + 0.0722 * lin(rgb[2])


def wcag_contrast(a, b) -> float:
    la = relative_luminance(a)
    lb = relative_luminance(b)
    hi, lo = (la, lb) if la >= lb else (lb, la)
    return (hi + 0.05) / (lo + 0.05)


def extract_rule_alpha(css: str, selector: str, token: str) -> float:
    idx = css.find(selector)
    require(idx >= 0, f"missing selector {selector!r}")
    end = css.find("}", idx)
    require(end > idx, f"unterminated block for {selector!r}")
    block = css[idx:end]
    m = re.search(rf"alpha\(\s*{re.escape(token)}\s*,\s*([0-9]+(?:\.[0-9]+)?)\s*\)", block)
    require(m is not None, f"missing alpha({token}, ...) in {selector!r}")
    return float(m.group(1))


def unescape_rust_string(raw: str) -> str:
    # Handle Rust line continuations (`\` + newline + leading horizontal whitespace)
    # and standard `\n` / `\"` escapes used in CSS constants.
    unwrapped = re.sub(r"\\\n[ \t]*", "", raw)
    return unwrapped.replace("\\n", "\n").replace('\\"', '"')


def extract_rust_str_const(source: str, name: str) -> str:
    m = re.search(rf'pub const {re.escape(name)}:\s*&str\s*=\s*"((?:[^"\\]|\\.)*)";', source, re.S)
    require(m is not None, f"{name} constant not found in css.rs")
    return unescape_rust_string(m.group(1))


def evaluate_layer_blur(rules: list, namespace: str):
    blur = None
    for rule in rules:
        pattern = rule.get("match", {}).get("namespace")
        if pattern and re.search(pattern, namespace):
            if "blur" in rule:
                blur = bool(rule["blur"])
    return blur


def verify_fixtures_only():
    # 1. Verify Umbriel layer_rule configs enable blur only on panels and disable backdrop blur.
    for rel in ("config/dev-umbriel.toml", "session/umbriel.toml"):
        cfg = tomllib.loads((ROOT / rel).read_text(encoding="utf-8"))
        require(cfg.get("appearance", {}).get("blur", {}).get("enabled") is True, f"{rel}: blur disabled")
        rules = cfg.get("layer_rule", [])
        for ns in ("rusti-bar", "rusti-popup", "rusti-launcher", "rusti-osd", "rusti-notification"):
            require(
                evaluate_layer_blur(rules, ns) is True,
                f"{rel}: expected blur=true for namespace {ns}",
            )
        require(
            evaluate_layer_blur(rules, "rusti-popup-backdrop") is False,
            f"{rel}: expected blur=false for rusti-popup-backdrop",
        )

    # 2. Verify native GTK 4.24+ CSS blur block targets visible panels only, never the backdrop.
    css_rs = (ROOT / "crates/rusti-ui/src/css.rs").read_text(encoding="utf-8")
    default_bar_css = extract_rust_str_const(css_rs, "DEFAULT_BAR_CSS")
    blur_block = extract_rust_str_const(css_rs, "NATIVE_BLUR_CSS")
    for expected in (
        ".rusti-bar .bar-root { backdrop-filter: blur(12px); }",
        ".rusti-popup { backdrop-filter: blur(12px); }",
        ".rusti-launcher .palette { backdrop-filter: blur(12px); }",
        ".rusti-osd { backdrop-filter: blur(12px); }",
        ".rusti-notification .notification-card { backdrop-filter: blur(12px); }",
    ):
        require(expected in blur_block, f"missing {expected!r} in NATIVE_BLUR_CSS")
    for forbidden in (
        ".rusti-popup-backdrop",
        ".rusti-control-center",
        ".rusti-calendar",
        ".rusti-osd-surface",
        ".rusti-launcher {",
        ".rusti-notification {",
    ):
        require(forbidden not in blur_block, f"forbidden selector {forbidden!r} in NATIVE_BLUR_CSS")

    # 3. Verify WCAG fallback contrast on contrasting white & black backgrounds without blur.
    theme = tomllib.loads((ROOT / "config/theme.toml").read_text(encoding="utf-8"))
    app_cfg = tomllib.loads((ROOT / "config/config.toml").read_text(encoding="utf-8"))
    bar_opacity = float(app_cfg.get("bar", {}).get("opacity", 0.75))
    bg = parse_hex_rgb(theme["bg"])
    surface = parse_hex_rgb(theme["surface"])
    fg = parse_hex_rgb(theme["fg"])
    muted = parse_hex_rgb(theme["muted"])
    accent = parse_hex_rgb(theme["accent"])
    launcher_sec = mix_rgb(muted, fg, 0.26)

    style_css = (ROOT / "config/style.css").read_text(encoding="utf-8")
    palette_css = (ROOT / "crates/rusti-ui/src/launcher/palette.css").read_text(encoding="utf-8")
    overview_css = (ROOT / "crates/rusti-ui/src/popup/overview.css").read_text(encoding="utf-8")
    overview_alpha = extract_rule_alpha(overview_css, ".rusti-control-center .rusti-popup {",
                                        "mix(@rusti_bg, @rusti_accent, 0.035)")
    artist_alpha = extract_rule_alpha(overview_css, ".rusti-control-center .cc-player .cc-media-artist {", "@rusti_fg")
    popup_alpha = extract_rule_alpha(style_css, ".rusti-popup {", "@rusti_surface")
    cc_section_alpha = extract_rule_alpha(
        default_bar_css, ".rusti-control-center .cc-section {", "@rusti_surface"
    )
    launcher_alpha = extract_rule_alpha(palette_css, ".rusti-launcher .palette {", "@rusti_surface")
    require(0.84 <= launcher_alpha <= 0.94, f"launcher alpha out of balanced range: {launcher_alpha}")
    cc_stacked_alpha = 1.0 - (1.0 - popup_alpha) * (1.0 - cc_section_alpha)
    require(cc_stacked_alpha <= 0.95, f"Control Center stacked card opacity too high for blur: {cc_stacked_alpha:.3f}")
    require(
        ".rusti-launcher .source { min-height: 31px; font-size: 13px; color: mix(@rusti_muted, @rusti_fg, 0.26);"
        in palette_css,
        "launcher .source tabs must use mixed readable foreground contrast",
    )

    for bg_name, backing in (("white", (1.0, 1.0, 1.0)), ("black", (0.0, 0.0, 0.0))):
        popup_panel = blend_over(surface, popup_alpha, backing)
        cc_section_panel = blend_over(surface, cc_section_alpha, popup_panel)
        launcher_panel = blend_over(surface, launcher_alpha, backing)
        overview = blend_over(mix_rgb(bg, accent, 0.035), overview_alpha, backing)
        card = blend_over(accent, 0.10, overview)
        require(wcag_contrast(fg, overview) >= 7.0, f"overview text contrast failed over {bg_name}")
        require(wcag_contrast(blend_over(fg, artist_alpha, card), card) >= 4.5,
                f"artist contrast failed over {bg_name}")
        bar_panel = blend_over(bg, bar_opacity, backing)
        require(wcag_contrast(fg, popup_panel) >= 7.0, f"popup fg contrast failed over {bg_name}")
        require(wcag_contrast(accent, popup_panel) >= 4.5, f"popup accent contrast failed over {bg_name}")
        require(wcag_contrast(fg, cc_section_panel) >= 7.0, f"cc-section fg contrast failed over {bg_name}")
        require(wcag_contrast(muted, cc_section_panel) >= 4.5, f"cc-section muted contrast failed over {bg_name}")
        require(wcag_contrast(fg, launcher_panel) >= 7.0, f"launcher fg contrast failed over {bg_name}")
        require(
            wcag_contrast(launcher_sec, launcher_panel) >= 4.5,
            f"launcher .source/.secondary contrast failed over {bg_name}",
        )
        require(wcag_contrast(fg, bar_panel) >= 6.0, f"bar fg contrast failed over {bg_name}")

    # 4. Validate full CSS cascade (exact runtime order: tokens -> DEFAULT_BAR_CSS -> palette -> overview -> blur -> style.css).
    import gi

    gi.require_version("Gtk", "4.0")
    from gi.repository import Gtk

    tokens = "\n".join(
        f"@define-color rusti_{key} {theme[key]};"
        for key in ("bg", "surface", "surface_hover", "fg", "muted", "accent", "warning", "error", "border")
    )
    require("alpha(@rusti_bg, 0.750)" in default_bar_css, "missing default bar opacity placeholder")
    rendered_defaults = default_bar_css.replace(
        "alpha(@rusti_bg, 0.750)", f"alpha(@rusti_bg, {bar_opacity:.3f})", 1
    )
    blur_section = f"\n{blur_block}\n" if Gtk.get_minor_version() >= 24 else "\n"
    combined = f"{tokens}\n\n{rendered_defaults}\n{palette_css}\n{overview_css}{blur_section}\n{style_css}\n"
    provider = Gtk.CssProvider()
    errors = []
    provider.connect("parsing-error", lambda _p, _s, err: errors.append(str(err)))
    provider.load_from_string(combined)
    require(not errors, f"GTK4 CSS parse errors: {errors}")
    print(
        f"Popup blur offline fixtures (layer rules, GTK 4.{Gtk.get_minor_version()} CSS, white/black fallback contrast): OK"
    )


def wl_string(text: str) -> bytes:
    raw = text.encode("utf-8") + b"\x00"
    pad = (-len(raw)) % 4
    return struct.pack("I", len(raw)) + raw + (b"\x00" * pad)


def recv_exact(sock: socket.socket, count: int) -> bytes:
    """Read exactly `count` bytes directly from `sock` without prefetch buffering."""
    chunks = bytearray()
    while len(chunks) < count:
        part = sock.recv(count - len(chunks))
        if not part:
            raise RuntimeError(f"unexpected EOF on Wayland socket (expected {count} bytes, got {len(chunks)})")
        chunks.extend(part)
    return bytes(chunks)


def read_wl_event(sock: socket.socket):
    """Read one framed Wayland event `(obj_id, opcode, payload)` and raise on `wl_display.error`."""
    obj, header = struct.unpack("II", recv_exact(sock, 8))
    opcode = header & 0xFFFF
    msg_size = header >> 16
    require(msg_size >= 8, f"invalid Wayland message size {msg_size} for obj={obj} op={opcode}")
    payload = recv_exact(sock, msg_size - 8) if msg_size > 8 else b""
    if obj == 1 and opcode == 0:
        err_obj, err_code, slen = struct.unpack_from("III", payload, 0)
        msg = payload[12 : 12 + max(0, slen - 1)].decode("utf-8", errors="replace")
        raise RuntimeError(f"Wayland protocol error on obj={err_obj} code={err_code}: {msg}")
    return obj, opcode, payload


def write_all_fd(fd: int, data: bytes):
    view = memoryview(data)
    while view:
        written = os.write(fd, view)
        require(written > 0, "short zero-byte write to wl_shm memfd")
        view = view[written:]


class CheckerboardBackground:
    """Isolated Layer::Background checkerboard (16x16 black/white tiles) via raw wl_shm + layer-shell."""

    def __init__(self, rt: Path, wayland_display: str, compositor_pid: int, width: int, height: int):
        self.width = width
        self.height = height
        self.sock = None
        self._stop = threading.Event()
        self._thread = None
        self._fd = None
        try:
            self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            self.sock.settimeout(3)
            self.sock.connect(str(rt / wayland_display))
            peer = struct.unpack("3i", self.sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
            require(peer[:2] == (compositor_pid, os.getuid()), "unexpected Wayland compositor peer for background")
            self._setup()
        except Exception:
            self.close()
            raise

    def _wire(self, oid: int, op: int, payload: bytes = b""):
        assert self.sock is not None
        self.sock.sendall(struct.pack("II", oid, op + ((8 + len(payload)) << 16)) + payload)

    @staticmethod
    def _args(*vals):
        return struct.pack("I" * len(vals), *vals)

    def _setup(self):
        assert self.sock is not None
        self._wire(1, 1, self._args(2))  # wl_display.get_registry(2)
        self._wire(1, 0, self._args(3))  # wl_display.sync(3)
        globals_found = {}
        while True:
            obj, opcode, data = read_wl_event(self.sock)
            if obj == 3:
                break
            if obj == 2 and opcode == 0:
                name, slen = struct.unpack_from("II", data, 0)
                iface = data[8 : 8 + max(0, slen - 1)].decode("utf-8", errors="replace")
                version = struct.unpack_from("I", data, len(data) - 4)[0]
                globals_found[iface] = (name, version)

        for iface in ("wl_compositor", "wl_shm", "zwlr_layer_shell_v1"):
            require(iface in globals_found, f"missing Wayland global {iface}")

        def bind(iface, oid, max_ver):
            name, ver = globals_found[iface]
            self._wire(2, 0, struct.pack("I", name) + wl_string(iface) + struct.pack("II", min(ver, max_ver), oid))

        bind("wl_compositor", 4, 4)
        bind("wl_shm", 5, 1)
        bind("zwlr_layer_shell_v1", 6, 1)

        self._wire(4, 0, self._args(7))  # wl_compositor.create_surface(7)
        # zwlr_layer_shell_v1.get_layer_surface(id=8, surface=7, output=0, layer=BACKGROUND(0), ns="rusti-blur-bg")
        self._wire(6, 0, struct.pack("IIII", 8, 7, 0, 0) + wl_string("rusti-blur-bg"))
        self._wire(8, 0, struct.pack("II", self.width, self.height))  # set_size
        self._wire(8, 1, struct.pack("I", 15))  # set_anchor(top|bottom|left|right)
        self._wire(8, 2, struct.pack("i", -1))  # set_exclusive_zone(-1)
        self._wire(7, 6)  # wl_surface.commit (initial empty commit to trigger configure)

        while True:
            obj, opcode, data = read_wl_event(self.sock)
            if obj == 8 and opcode == 0:
                serial, cfg_w, cfg_h = struct.unpack_from("III", data, 0)
                if cfg_w > 0:
                    self.width = cfg_w
                if cfg_h > 0:
                    self.height = cfg_h
                self._wire(8, 6, struct.pack("I", serial))  # ack_configure
                break

        stride = self.width * 4
        size = stride * self.height
        self._fd = os.memfd_create("rusti-blur-checkerboard")
        black = b"\x00\x00\x00\xff"
        white = b"\xff\xff\xff\xff"
        row_a = b"".join((white if (x // 16) % 2 == 0 else black) for x in range(self.width))
        row_b = b"".join((black if (x // 16) % 2 == 0 else white) for x in range(self.width))
        buf = bytearray()
        for y in range(self.height):
            buf.extend(row_a if (y // 16) % 2 == 0 else row_b)
        write_all_fd(self._fd, bytes(buf))
        os.lseek(self._fd, 0, os.SEEK_SET)

        # wl_shm.create_pool(id=9, fd, size)
        payload = struct.pack("Ii", 9, size)
        header = struct.pack("II", 5, 0 + ((8 + len(payload)) << 16))
        self.sock.sendmsg(
            [header + payload],
            [(socket.SOL_SOCKET, socket.SCM_RIGHTS, struct.pack("i", self._fd))],
        )
        # wl_shm_pool.create_buffer(id=10, offset=0, w, h, stride, XRGB8888=1)
        self._wire(9, 0, struct.pack("IiiiiI", 10, 0, self.width, self.height, stride, 1))
        self._wire(7, 1, struct.pack("Iii", 10, 0, 0))  # wl_surface.attach
        self._wire(7, 2, struct.pack("iiii", 0, 0, self.width, self.height))  # wl_surface.damage
        self._wire(7, 6)  # wl_surface.commit
        self._wire(1, 0, self._args(11))  # sync so compositor processes the committed frame
        while True:
            obj, _opcode, _data = read_wl_event(self.sock)
            if obj == 11:
                break

        self.sock.settimeout(0.2)
        self._thread = threading.Thread(target=self._drain, daemon=True)
        self._thread.start()

    def _drain(self):
        assert self.sock is not None
        while not self._stop.is_set():
            try:
                data = self.sock.recv(4096)
                if not data:
                    break
            except socket.timeout:
                continue
            except OSError:
                break

    def close(self):
        self._stop.set()
        if self.sock is not None:
            try:
                self.sock.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
        if self._thread is not None:
            self._thread.join(timeout=1)
            self._thread = None
        if self.sock is not None:
            try:
                self.sock.close()
            finally:
                self.sock = None
        if self._fd is not None:
            try:
                os.close(self._fd)
            finally:
                self._fd = None


class VirtualPointer:
    def __init__(self, rt: Path, wayland_display: str, compositor_pid: int, width: int, height: int):
        self.width = width
        self.height = height
        self.sock = None
        try:
            self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            self.sock.settimeout(3)
            self.sock.connect(str(rt / wayland_display))
            peer = struct.unpack("3i", self.sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
            require(peer[:2] == (compositor_pid, os.getuid()), "unexpected Wayland compositor peer for pointer")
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
            time.sleep(0.2)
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

    def click(self, x: int, y: int, button=272):
        self._wire(5, 1, self._args(self._now(), x, y, self.width, self.height))
        self._wire(5, 4)
        time.sleep(0.06)
        for down in (1, 0):
            self._wire(5, 2, self._args(self._now(), button, down))
            self._wire(5, 4)
            time.sleep(0.06)

    def close(self):
        if self.sock is not None:
            try:
                self.sock.close()
            finally:
                self.sock = None


def signed_seam_contrast(img, box) -> float:
    """Measure parity-signed luminance step across 16 px checkerboard seams inside `box`.

    Foreground UI text, icons, and card borders are uncorrelated with the checkerboard
    tile parity and cancel out in expectation, isolating true background transmission
    and blur softening.
    """
    crop = img.crop(box).convert("L")
    px = crop.load()
    w, h = crop.size
    x0, y0, _, _ = box
    diffs = []
    for x in range(w - 1):
        gx = x0 + x
        if gx % 16 == 15:
            col = gx // 16
            for y in range(0, h, 2):
                row = (y0 + y) // 16
                # White tile has (col + row) % 2 == 0, adjacent right tile is black (+1 sign).
                sign = 1 if (col + row) % 2 == 0 else -1
                diffs.append(sign * (px[x, y] - px[x + 1, y]))
    for y in range(h - 1):
        gy = y0 + y
        if gy % 16 == 15:
            row = gy // 16
            for x in range(0, w, 2):
                col = (x0 + x) // 16
                sign = 1 if (col + row) % 2 == 0 else -1
                diffs.append(sign * (px[x, y] - px[x, y + 1]))
    return sum(diffs) / len(diffs) if diffs else 0.0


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


def configure_static_test_toml(plain: str) -> str:
    parsed = tomllib.loads(plain)
    require(not parsed.get("widgets"), "remove local widget definitions before testing")
    out = re.sub(
        r"(\[animations\][^\[]*?)enabled\s*=\s*true",
        r"\1enabled = false",
        plain,
        count=1,
        flags=re.S,
    )
    checked = tomllib.loads(out)
    require(checked["animations"]["enabled"] is False, "failed to disable animations for deterministic capture")
    return out


def run_pass(work: Path, children: list, blur_enabled: bool, out_dir: Path) -> dict:
    from PIL import Image

    tag = "blur-on" if blur_enabled else "blur-off"
    sub = work / tag
    for subdir in ("bin", "cache", "state", "home", "config/rusti", "runtime", "data/applications", "xdg-data"):
        (sub / subdir).mkdir(parents=True, mode=0o700, exist_ok=True)
    rt = sub / "runtime"
    cfg_dir = sub / "config/rusti"

    # Preserve GTK4 icon themes and GSettings schemas without exposing host /usr/share/applications.
    for shared_name in ("icons", "glib-2.0", "mime", "glycin-loaders"):
        src_shared = Path("/usr/share") / shared_name
        if src_shared.exists():
            os.symlink(src_shared, sub / "xdg-data" / shared_name)

    # Populate synthetic desktop entries so launcher captures are sanitized and deterministic.
    for name, icon in (
        ("Calendar", "x-office-calendar"),
        ("Files", "folder"),
        ("Notes", "accessories-text-editor"),
        ("Terminal", "utilities-terminal"),
    ):
        (sub / "data/applications" / f"{name.lower()}.desktop").write_text(
            f"[Desktop Entry]\nType=Application\nName={name}\nExec=true\nIcon={icon}\n",
            encoding="utf-8",
        )

    source = ROOT / "config"
    plain = (source / "config.toml").read_text(encoding="utf-8")
    dev_text = (source / "dev-umbriel.toml").read_text(encoding="utf-8")
    dev_cfg_data = tomllib.loads(dev_text)
    require(
        dev_cfg_data["general"]["autostart"] == [] and "include" not in dev_cfg_data,
        "refusing dev config with autostart or includes",
    )

    node = find_non_nvidia_render_node()
    require(node is not None, "no non-NVIDIA DRM render node found")

    bus_addr = f"unix:path={rt / 'bus'}"
    env = {
        "PATH": f"{sub / 'bin'}:{BIN}:/usr/bin:/bin",
        "HOME": str(sub / "home"),
        "TMPDIR": str(sub),
        "LANG": "C.UTF-8",
        "XDG_RUNTIME_DIR": str(rt),
        "XDG_DATA_HOME": str(sub / "data"),
        "XDG_DATA_DIRS": str(sub / "xdg-data"),
        "XDG_CACHE_HOME": str(sub / "cache"),
        "XDG_STATE_HOME": str(sub / "state"),
        "XDG_CONFIG_HOME": str(sub / "config"),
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

    def run(*args, success=True):
        proc = sp.run(args, cwd=sub, env=env, capture_output=True, timeout=5)
        require((proc.returncode == 0) == success, f"{args[0]}: rc={proc.returncode} stderr={proc.stderr[:320]!r}")
        return proc.stdout

    def start(name, *args):
        with (sub / f"{name}.log").open("wb") as log:
            child = sp.Popen(args, cwd=sub, env=env, stdin=sp.DEVNULL, stdout=log, stderr=log)
        children.append(child)
        return child

    def ctl(*args, **kwargs):
        return run(BIN / "rustictl", *args, **kwargs)

    (sub / "bus.conf").write_text(
        f"""<busconfig><type>session</type><listen>{bus_addr}</listen>
<auth>EXTERNAL</auth><policy context="default"><allow send_destination="*"/>
<allow receive_sender="*"/><allow own="*"/></policy></busconfig>""",
        encoding="utf-8",
    )
    start("bus", "dbus-daemon", "--nofork", f"--config-file={sub / 'bus.conf'}")
    until(lambda: (rt / "bus").is_socket(), f"{tag}: private bus")

    audio_pid_path = sub / "audio.pid"
    fake_pactl = sub / "bin/pactl"
    fake_pactl.write_text(
        f"""#!/bin/sh
case "${{1:-}}" in
  subscribe)
    printf '%s\\n' "$$" > {shlex.quote(str(audio_pid_path))}.tmp.$$
    mv -f {shlex.quote(str(audio_pid_path))}.tmp.$$ {shlex.quote(str(audio_pid_path))}
    exec sleep 300
    ;;
  --format=json) printf '[]\\n' ;;
  get-default-sink) printf 'stub\\n' ;;
  get-source-mute) printf 'Mute: no\\n' ;;
  *) exit 1 ;;
esac
""",
        encoding="utf-8",
    )
    fake_pactl.chmod(0o700)
    require(shutil.which("pactl", path=env["PATH"]) == str(fake_pactl), f"{tag}: audio isolation failed")

    for name in ("theme.toml", "style.css"):
        shutil.copyfile(source / name, cfg_dir / name)
    (cfg_dir / "config.toml").write_text(configure_static_test_toml(plain), encoding="utf-8")

    pass_umbriel_text = dev_text
    if not blur_enabled:
        pass_umbriel_text = re.sub(
            r"(\[appearance\.blur\][^\[]*?)enabled\s*=\s*true",
            r"\1enabled = false",
            pass_umbriel_text,
            count=1,
            flags=re.S,
        )
        require(tomllib.loads(pass_umbriel_text)["appearance"]["blur"]["enabled"] is False, "failed to disable blur")
    dev_cfg = sub / "dev-umbriel.toml"
    dev_cfg.write_text(pass_umbriel_text, encoding="utf-8")

    compositor = start("umbriel", "umbriel", "-c", dev_cfg)
    sock = until(lambda: next((s for s in rt.glob("umbriel-wayland-*.sock") if s.is_socket()), None), f"{tag}: Umbriel IPC")
    display = sock.stem.removeprefix("umbriel-")
    require((rt / display).is_socket(), f"{tag}: missing Wayland socket")
    env.update(UMBRIEL_SOCKET=str(sock), WAYLAND_DISPLAY=display)

    outputs = json.loads(run("umbriel", "outputs", "--json"))
    require(len(outputs) == 1 and outputs[0]["name"].startswith("HEADLESS-"), f"{tag}: expected virtual output")
    output_name = outputs[0]["name"]
    logical = outputs[0].get("logical_size") or {}
    out_w = int(logical.get("width") or outputs[0].get("width", 1280))
    out_h = int(logical.get("height") or outputs[0].get("height", 720))

    bg = None
    vptr = None
    try:
        bg = CheckerboardBackground(rt, display, compositor.pid, out_w, out_h)
        vptr = VirtualPointer(rt, display, compositor.pid, out_w, out_h)
        daemon = start("rustid", BIN / "rustid")
        until(lambda: (rt / "ctl").is_socket(), f"{tag}: private rustid socket")
        until(audio_pid_path.is_file, f"{tag}: private pactl fixture")
        audio_proc = Path("/proc") / str(int(audio_pid_path.read_text(encoding="utf-8").strip()))

        def mapped(namespace):
            return [
                layer
                for layer in json.loads(run("umbriel", "layers", "--json"))
                if layer["mapped"] and layer["namespace"] == namespace
            ]

        def require_full_backdrop(label: str):
            bds = until(lambda: mapped("rusti-popup-backdrop"), f"{tag}: {label} backdrop")
            require(
                len(bds) == 1 and (bds[0]["x"], bds[0]["y"], bds[0]["w"], bds[0]["h"]) == (0, 0, out_w, out_h),
                f"{tag}: bad {label} backdrop bounds: {bds}",
            )

        def capture(name: str):
            raw = run("grim", "-o", output_name, "-")
            (out_dir / f"{tag}-{name}.png").write_bytes(raw)
            img = Image.open(io.BytesIO(raw)).convert("RGB")
            require(img.size == (out_w, out_h), f"{tag}: capture scale mismatch {img.size} != {(out_w, out_h)}")
            return img

        bars = until(lambda: mapped("rusti-bar"), f"{tag}: initial bar")
        require(len(bars) == 1 and bars[0]["w"] == bars[0]["exclusive_zone"] == 36, f"{tag}: bad bar: {bars}")
        time.sleep(0.20)

        # Unobstructed checkerboard region on right side of output (covered only by backdrop when popups open).
        backdrop_box = (out_w - 200, 120, out_w - 40, 280)
        bar_img = capture("bar")
        baseline_backdrop_seam = signed_seam_contrast(bar_img, backdrop_box)
        require(
            baseline_backdrop_seam > 200.0,
            f"{tag}: checkerboard not rendered cleanly ({baseline_backdrop_seam:.1f})",
        )

        metrics = {
            "baseline_backdrop_seam": baseline_backdrop_seam,
            "bar_seam": signed_seam_contrast(bar_img, (2, 80, 34, out_h - 80)),
        }

        # Control Center
        ctl("toggle", "control-center")
        until(lambda: len(mapped("rusti-popup")) == 1, f"{tag}: control-center map")
        require_full_backdrop("control-center")
        time.sleep(0.20)
        cc_layers = mapped("rusti-popup")
        require(len(cc_layers) == 1 and cc_layers[0]["w"] > 0 and cc_layers[0]["h"] > 0, f"{tag}: bad CC bounds")
        cc = cc_layers[0]
        cc_img = capture("control-center")
        cc_backdrop_seam = signed_seam_contrast(cc_img, backdrop_box)
        require(
            abs(cc_backdrop_seam - baseline_backdrop_seam) <= 2.5,
            f"{tag}: control-center dismissal backdrop blurred background ({cc_backdrop_seam:.1f} vs {baseline_backdrop_seam:.1f})",
        )
        metrics["control_center_seam"] = signed_seam_contrast(
            cc_img, (cc["x"] + 8, cc["y"] + 8, cc["x"] + cc["w"] - 8, cc["y"] + cc["h"] - 8)
        )
        ctl("toggle", "control-center")
        until(lambda: not mapped("rusti-popup") and not mapped("rusti-popup-backdrop"), f"{tag}: control-center unmap")

        # Calendar (opened by clicking the top-left clock button on the 36 px bar)
        vptr.click(18, 28)
        until(lambda: len(mapped("rusti-popup")) == 1, f"{tag}: calendar map")
        require_full_backdrop("calendar")
        time.sleep(0.20)
        cal_layers = mapped("rusti-popup")
        require(
            len(cal_layers) == 1 and cal_layers[0]["w"] > 0 and cal_layers[0]["h"] > 0 and cal_layers[0]["y"] < 100,
            f"{tag}: expected top-anchored calendar popup, got {cal_layers}",
        )
        cal = cal_layers[0]
        cal_img = capture("calendar")
        cal_backdrop_seam = signed_seam_contrast(cal_img, backdrop_box)
        require(
            abs(cal_backdrop_seam - baseline_backdrop_seam) <= 2.5,
            f"{tag}: calendar dismissal backdrop blurred background ({cal_backdrop_seam:.1f} vs {baseline_backdrop_seam:.1f})",
        )
        metrics["calendar_seam"] = signed_seam_contrast(
            cal_img, (cal["x"] + 8, cal["y"] + 8, cal["x"] + cal["w"] - 8, cal["y"] + cal["h"] - 8)
        )
        vptr.click(out_w - 80, out_h // 2)
        until(lambda: not mapped("rusti-popup") and not mapped("rusti-popup-backdrop"), f"{tag}: calendar unmap")

        # Launcher
        ctl("toggle", "launcher", "--mode", "apps")
        until(lambda: len(mapped("rusti-launcher")) == 1, f"{tag}: launcher map")
        require_full_backdrop("launcher")
        time.sleep(0.20)
        ln_layers = mapped("rusti-launcher")
        require(len(ln_layers) == 1 and ln_layers[0]["w"] > 0 and ln_layers[0]["h"] > 0, f"{tag}: bad launcher bounds")
        ln = ln_layers[0]
        ln_img = capture("launcher")
        ln_backdrop_seam = signed_seam_contrast(ln_img, backdrop_box)
        require(
            abs(ln_backdrop_seam - baseline_backdrop_seam) <= 2.5,
            f"{tag}: launcher dismissal backdrop blurred background ({ln_backdrop_seam:.1f} vs {baseline_backdrop_seam:.1f})",
        )
        metrics["launcher_seam"] = signed_seam_contrast(
            ln_img, (ln["x"] + 8, ln["y"] + 8, ln["x"] + ln["w"] - 8, ln["y"] + ln["h"] - 8)
        )
        ctl("toggle", "launcher", "--mode", "apps")
        until(lambda: not mapped("rusti-launcher") and not mapped("rusti-popup-backdrop"), f"{tag}: launcher unmap")

        ctl("quit")
        require(daemon.wait(timeout=5) == 0 and not (rt / "ctl").exists(), f"{tag}: unclean rustid shutdown")
        until(lambda: not audio_proc.exists(), f"{tag}: private pactl child not reaped")
        log_text = (sub / "rustid.log").read_text(encoding="utf-8")
        require(
            not re.search(r"Gtk-WARNING|Gtk-CRITICAL|Gdk-|GLib-|panicked at", log_text),
            f"{tag}: GTK or runtime diagnostic in rustid.log:\n{log_text[-800:]}",
        )
        return metrics
    finally:
        if vptr is not None:
            vptr.close()
        if bg is not None:
            bg.close()
        for child in reversed(children):
            stop(child)
        children.clear()


def run_full_compositor_check(work: Path, children: list, allow_no_native_blur: bool):
    require(
        re.fullmatch(r"[/a-zA-Z0-9._-]+", str(work)) and len(str(work)) < 64,
        f"unsafe or long TMPDIR for isolated sockets: {work}",
    )
    require((BIN / "rustid").is_file() and (BIN / "rustictl").is_file(), "build release binaries first: cargo build --release")

    import gi

    gi.require_version("Gtk", "4.0")
    from gi.repository import Gtk

    gtk_minor = Gtk.get_minor_version()
    out_dir = ROOT / "target/check-popup-blur"
    out_dir.mkdir(parents=True, exist_ok=True)

    on_metrics = run_pass(work, children, blur_enabled=True, out_dir=out_dir)
    off_metrics = run_pass(work, children, blur_enabled=False, out_dir=out_dir)

    print(f"Measured signed checkerboard seam contrast (GTK 4.{gtk_minor}; lower = stronger blur):")
    for key in ("bar_seam", "control_center_seam", "calendar_seam", "launcher_seam"):
        print(f"  {key:22s}: blur-off={off_metrics[key]:6.2f}  blur-on={on_metrics[key]:6.2f}")

    # Every translucent panel must transmit the contrasting checkerboard when blur is off.
    for key in ("bar_seam", "control_center_seam", "calendar_seam", "launcher_seam"):
        require(
            off_metrics[key] > 2.0,
            f"{key} showed no translucent checkerboard transmission with blur off ({off_metrics[key]:.2f})",
        )

    if gtk_minor >= 24:
        for key in ("bar_seam", "control_center_seam", "calendar_seam", "launcher_seam"):
            require(
                on_metrics[key] < off_metrics[key] * 0.75,
                f"{key} did not soften under blur-on ({on_metrics[key]:.2f} vs blur-off {off_metrics[key]:.2f})",
            )
    elif not allow_no_native_blur:
        raise RuntimeError(
            f"GTK 4.{gtk_minor} lacks native backdrop-filter blur (requires GTK 4.24+); "
            "re-run on GTK 4.24+ or pass --allow-no-native-blur to verify unblurred backdrop/fallback only"
        )

    print(f"Sanitized comparison captures saved under {out_dir}")
    print("Popup blur full compositor check (bar, control center, calendar, launcher, unblurred backdrop): OK")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--fixtures-only",
        action="store_true",
        help="Verify Umbriel layer rules, native GTK4 blur CSS, and no-blur WCAG contrast without starting Umbriel.",
    )
    parser.add_argument(
        "--allow-no-native-blur",
        action="store_true",
        help="Allow full compositor run on GTK < 4.24 to verify fallback/unblurred backdrop without native blur assertions.",
    )
    args = parser.parse_args()

    def interrupted(*_):
        raise SystemExit("interrupted")

    for sig in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, interrupted)

    if args.fixtures_only:
        verify_fixtures_only()
        return

    with tempfile.TemporaryDirectory(prefix="rb-") as name:
        work = Path(name).resolve()
        children = []
        try:
            run_full_compositor_check(work, children, args.allow_no_native_blur)
        except Exception:
            for log in sorted(work.rglob("*.log")):
                print(f"--- {log.relative_to(work)} ---", file=sys.stderr)
                print(log.read_text(encoding="utf-8", errors="replace")[-1200:], file=sys.stderr)
            raise
        finally:
            for child in reversed(children):
                stop(child)


if __name__ == "__main__":
    main()
