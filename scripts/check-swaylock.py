#!/usr/bin/env python3
"""Prove the appearance preset loads on a disposable, headless Wayland seat."""
import json
import os
from pathlib import Path
import re
import select
import socket
import struct
import subprocess as sp
import tempfile
import time
import tomllib

ROOT = Path(__file__).resolve().parents[1]


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def check(work):
    config = ROOT / "config/dev-umbriel.toml"
    dev = tomllib.loads(config.read_text())
    require(dev["general"]["autostart"] == [] and "include" not in dev, "unsafe fixture")
    env = dict(PATH="/usr/bin", HOME=str(work), XDG_CONFIG_HOME=str(work / "config"),
               XDG_RUNTIME_DIR=str(work), WLR_BACKENDS="headless", WLR_LIBINPUT_NO_DEVICES="1",
               DBUS_SYSTEM_BUS_ADDRESS="disabled:", DBUS_SESSION_BUS_ADDRESS="disabled:")
    preset = ROOT / "config/swaylock.conf"
    target = work / "config/swaylock/config"
    target.parent.mkdir(parents=True)
    target.write_bytes(preset.read_bytes())
    with sp.Popen(["/usr/bin/umbriel", "-c", config], env=env, cwd=work,
                  stdin=sp.DEVNULL, stdout=sp.DEVNULL, stderr=sp.DEVNULL) as compositor:
        try:
            deadline = time.monotonic() + 6
            while not list(work.glob("umbriel-wayland-*.sock")):
                require(compositor.poll() is None and time.monotonic() < deadline, "no private compositor")
                time.sleep(.05)
            ipc, = work.glob("umbriel-wayland-*.sock")
            display = ipc.stem.removeprefix("umbriel-")
            require(re.fullmatch(r"wayland-\d+", display), "invalid private display")
            for path in (work / display, ipc):
                with socket.socket(socket.AF_UNIX) as sock:
                    sock.settimeout(2)
                    sock.connect(str(path))
                    pid, uid, _ = struct.unpack("3i", sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
                    require(pid == compositor.pid and uid == os.getuid(), "unexpected socket peer")
            env.update(WAYLAND_DISPLAY=display, UMBRIEL_SOCKET=str(ipc))
            outputs = json.loads(sp.check_output(["/usr/bin/umbriel", "outputs", "--json"],
                                                 env=env, cwd=work, timeout=4))
            require(len(outputs) == 1 and outputs[0]["name"].startswith("HEADLESS-"), "not headless")
            with tempfile.TemporaryFile(dir=work) as log:
                read, write = os.pipe()
                try:
                    with sp.Popen(["/usr/bin/swaylock", "--debug", "--ready-fd", str(write)],
                                  pass_fds=(write,), cwd=work, env=env, stdin=sp.DEVNULL,
                                  stdout=log, stderr=log) as locker:
                        try:
                            require(select.select([read], [], [], 5)[0] and os.read(read, 1) == b"\n"
                                    and locker.poll() is None, "no lock acknowledgement")
                            log.seek(0)
                            text = log.read().decode(errors="replace")
                            require("111520" in text and "9bbcf1" in text, "Mist & Ink colors not loaded")
                        finally:
                            locker.kill()
                            locker.wait(timeout=4)
                finally:
                    os.close(read)
                    os.close(write)
        finally:
            compositor.kill()
            compositor.wait(timeout=4)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="lock-") as name:
        check(Path(name).resolve())
    print("Swaylock: private preset and readiness OK (no authentication attempted)")
