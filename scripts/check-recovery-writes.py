#!/usr/bin/python3 -I
"""Inject ENOSPC and hard stops into an isolated release CLI. Linux, strace only."""
import json
import os
from pathlib import Path
import re
import signal
import subprocess as sp
import tempfile


CLI = Path(__file__).resolve().parents[1] / "target/release/rustictl"
ORIGINAL = '[bar]\nwidth=44 # current\nopacity=0.85\n[services]\nlock_command="fixture-private"\n'
RESTORED = ORIGINAL.replace("width=44", "width=36")
TRACE = "write,fsync,rename,renameat,renameat2"


def check(kind, at=0, syscall=None):
    with tempfile.TemporaryDirectory() as name:
        work = Path(name)
        config = work / "config.toml"
        env = dict(PATH=os.defpath, HOME=name, RUSTI_CONFIG_DIR=name,
                   XDG_STATE_HOME=str(work / "state"), RUSTI_CONTROL_SOCKET=str(work / "offline"),
                   DBUS_SESSION_BUS_ADDRESS="disabled:", DBUS_SYSTEM_BUS_ADDRESS="disabled:")

        def ctl(*args):
            return json.loads(sp.check_output([CLI, "recovery", *args], env=env, timeout=5))

        config.write_text(RESTORED)
        snapshot = ctl("save")["entries"][0]["id"]
        config.write_text(ORIGINAL)
        current = ctl("list")
        trace = work / "trace"
        command = ["strace", "-qq", "-e", "trace=" + TRACE, "-o", trace]
        if syscall:
            # For a crash, suppress the next operation and kill the process there.
            fault = "error=ENOSPC" if kind == "full" else "error=EIO:signal=SIGKILL"
            command += ["-e", f"inject={syscall[0]}:{fault}:when={syscall[1]}"]
        result = sp.run([*command, CLI, "recovery", "restore", "bar.width", "--snapshot",
                         snapshot, "--expect", current["revision"]], env=env, capture_output=True,
                        timeout=10)
        log = trace.read_text()
        if kind == "baseline":
            assert result.returncode == 0, result.stderr
        elif kind == "full":
            assert "ENOSPC" in log and "INJECTED" in log and result.returncode != 0, log
            if at == 8:
                assert b"Settings replaced" in result.stderr
        else:
            assert result.returncode == -signal.SIGKILL and "SIGKILL" in log, log

        # A fresh process reads only committed filenames. A full config file
        # and a usable Before entry must survive every post-rename failure.
        completed = at - 1 if syscall else 8
        after = ctl("list")
        assert after["entries"][-1]["id"] == snapshot
        assert "fixture-private" not in json.dumps(after)
        assert config.read_text() == (RESTORED if completed >= 7 else ORIGINAL), (kind, at, log)
        if completed >= 3:
            before = after["entries"][0]
            assert before["kind"] == "before" and before["values"]["bar.width"] == 44
            if completed >= 7:
                ctl("restore", "bar.width", "--snapshot", before["id"], "--expect", after["revision"])
                assert config.read_text() == ORIGINAL
        else:
            assert after == current
        return re.findall(r"^(\w+)\(", log, re.M)


if __name__ == "__main__":
    calls = check("baseline")
    # Two temp files, each written, synced, renamed and directory-synced.
    # The final write reports success to stdout. Fail if the sequence changes.
    assert [("rename" if c.startswith("rename") else c) for c in calls] == [
        "write", "fsync", "rename", "fsync"] * 2 + ["write"], calls
    for i, call in enumerate(calls, start=1):
        site = call, calls[:i].count(call)
        if i <= 8:
            check("full", i, site)
        if i > 1:
            check("kill", i, site)
    print("Recovery: 8 simulated disk-full failures and 8 hard stops, including reopen and undo OK")
