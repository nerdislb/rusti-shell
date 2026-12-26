#!/usr/bin/python3 -I
"""Exercise rusti-version on synthetic pairs under a temporary unprivileged prefix."""
from pathlib import Path
import fcntl
import hashlib
import json
import os
import shlex
import subprocess as sp
import tempfile
import unittest

SOURCE = Path(__file__).with_name("rusti-version")
A, B, C = "0.3.0-beta.1-A", "0.3.0-beta.1-B", "0.3.0-beta.1-C"


def fixture(root):
    # Only the disposable copy accepts the test user's files. The installed
    # administrator tool has no prefix or owner override.
    assert os.geteuid() != 0
    script = root / "rusti-version"
    source = SOURCE.read_text()
    old = 'ROOT = Path("/usr/local/lib/rusti/desktop")\nOWNER = 0'
    assert old in source
    script.write_text(source.replace(old, f'ROOT = Path({str(root)!r})\nOWNER = {os.geteuid()}'))
    script.chmod(0o700)
    (root / "releases").mkdir()
    return script


class Versions(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.script = fixture(self.root)
        for name in (A, B, C):
            folder = self.root / "releases" / name
            folder.mkdir()
            manifest = ""
            for file in ("rustid", "rustictl"):
                path = folder / file
                data = f"synthetic {name} {file}".encode()
                path.write_bytes(data)
                path.chmod(0o755)
                manifest += f"{hashlib.sha256(data).hexdigest()}  {file}\n"
            (folder / "SHA256SUMS").write_text(manifest)
        self.call("select", A)
        self.link = self.root / "current"

    def call(self, *args, ok=True):
        proc = sp.run([self.script, *args], env={"HOME": str(self.root)}, timeout=5,
                      capture_output=True, text=True)
        self.assertEqual(proc.returncode == 0, ok, (args, proc.stderr))
        self.assertNotIn("Traceback", proc.stderr)
        return proc.stdout

    def state(self):
        data = json.loads(self.call("status", "--json"))
        self.assertIsNone(data["running"])
        return data["selected"], data["previous"]

    def staging(self):
        stage = SOURCE.with_name("rusti-stage").read_text()
        prefix = "root=/usr/local/lib/rusti/desktop"
        self.assertEqual(stage.count(prefix), 1)
        self.assertEqual(stage.count("$EUID = 0"), 1)
        stage = stage.replace(prefix, "root=" + shlex.quote(str(self.root)))
        stage = stage.replace("$EUID = 0", f"$EUID = {os.geteuid()}")
        return ["/bin/bash", "-c", stage, "stage-copy"]

    def test_stage_refuses_links_and_cleans_failed_copy(self):
        build = self.root / "build"
        build.mkdir()
        (build / "rustid").write_text("fixture")
        (build / "rustid").chmod(0o755)
        sentinel = self.root / ".stage-unrelated"
        sentinel.mkdir()
        cmd = self.staging() + ["1-failure", build]
        for linked in (False, True):
            if linked:
                (build / "rustictl").symlink_to(build / "rustid")
            self.assertNotEqual(sp.run(cmd, timeout=5).returncode, 0)
            self.assertEqual(list(self.root.glob(".stage-*")), [sentinel])
            self.assertFalse((self.root / "releases/1-failure").exists())
            self.assertEqual(self.state(), (A, None))

    def test_staging_waits_for_selection_then_rechecks_destination(self):
        fd = os.open(self.root, os.O_DIRECTORY)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX)
            cmd = self.staging() + ["1-pair", self.root / "releases" / B]
            with sp.Popen(cmd) as child:
                try:
                    with self.assertRaises(sp.TimeoutExpired):
                        child.wait(timeout=.2)
                    target = self.root / "releases/1-pair"
                    target.mkdir()
                finally:
                    fcntl.flock(fd, fcntl.LOCK_UN)
                self.assertNotEqual(child.wait(timeout=5), 0)
                self.assertEqual(list(target.iterdir()), [])
                self.assertEqual(list(self.root.glob(".stage-*")), [])
        finally:
            os.close(fd)

    def test_stage_select_and_verify_desktop_pair(self):
        build, bins = self.root / "build", self.root / "bin"
        build.mkdir()
        bins.mkdir()
        name = "0.3.0-beta.1-desktop"
        for binary in ("rustid", "rustictl"):
            exe = build / binary
            exe.write_text("#!/bin/sh\necho fixture\n")
            exe.chmod(0o755)
            (bins / binary).symlink_to(self.link / binary)
        (bins / "rusti-session").write_text("separate helper")
        sp.run(self.staging() + [name, build], check=True, timeout=5)
        self.assertEqual(self.state(), (A, None))
        self.call("select", name)
        cmd = ["/bin/bash", SOURCE.with_name("verify-rusti-install.sh"), "--offline",
               "--root", self.root, "--bin-dir", bins, "--expected-release", name]

        def verify(*args):
            return sp.run(cmd + list(args), capture_output=True, timeout=5, text=True)

        self.assertNotEqual(verify().returncode, 0)  # strict session layout
        checked = verify("--desktop-pair")
        self.assertEqual(checked.returncode, 0, checked.stderr)
        self.assertIn("desktop pair only", checked.stdout)
        (self.link / "rustid").write_text("changed")
        self.assertIn("SHA256SUMS verification failed", verify("--desktop-pair").stderr)
        (self.link / "rusti-session").write_text("mixed layout")
        self.assertIn("session helper in a desktop pair", verify("--desktop-pair").stderr)

    def test_roundtrip(self):
        self.assertEqual(self.state(), (A, None))
        self.call("rollback", ok=False)
        self.assertIn("configuration compatibility", self.call("select", B, "--dry-run"))
        self.assertEqual(self.state(), (A, None))
        self.call("select", B, "--expect", A)
        self.call("select", B)
        self.assertIn("enable previews", self.call("rollback", "--dry-run"))
        self.assertEqual(self.state(), (B, A))
        self.assertIn("default lock command", self.call("rollback", "--target", A, "--expect", B))
        self.assertEqual(self.state(), (A, B))
        self.call("rollback", "--target", A, "--expect", B, ok=False)
        self.call("rollback")
        self.assertEqual(self.state(), (B, A))
        self.assertIn(f"{B} selected", self.call("list"))

    def test_mismatch_and_stale_dialog(self):
        self.call("select", B)
        self.call("select", C, "--expect", A, ok=False)
        self.call("rollback", "--target", C, ok=False)
        self.call("select", "../releases/" + C, ok=False)
        self.assertEqual(self.state(), (B, A))

    def test_bad_fallback(self):
        self.call("select", B)
        for file in ("rustid", "rustictl", "SHA256SUMS"):
            path = self.root / "releases" / A / file
            original = path.read_bytes()
            path.write_bytes(b"X" + original[1:])
            self.call("rollback", ok=False)
            self.call("rollback", "--dry-run", ok=False)
            self.assertEqual(self.state(), (B, A))
            self.assertIn("error", json.loads(self.call("status", "--json"))["builds"][A])
            path.write_bytes(original)

    def test_untrusted_files(self):
        path = self.root / "releases" / B / "rustid"
        for mode in [0o777, 0o644]:
            path.chmod(mode)
            self.call("select", B, ok=False)
        original = path.rename(self.root / "outside")
        original.chmod(0o755)
        path.symlink_to(original)
        self.call("select", B, ok=False)
        self.assertEqual(self.state(), (A, None))

    def test_damaged_current_allows_recovery(self):
        self.call("select", B)
        (self.link / "rustid").unlink()
        self.call("rollback")
        self.assertEqual(self.state(), (A, None))

    def test_damaged_record(self):
        self.call("select", B)
        record = self.root / "history" / B
        record.write_text("../outside")
        self.call("rollback", ok=False)
        self.assertEqual(self.state(), (B, None))
        record.unlink()
        record.symlink_to(self.root / "outside")
        self.call("rollback", ok=False)
        self.assertEqual(self.state(), (B, None))

    def test_interrupted_switch(self):
        self.call("select", B)
        source = self.script.read_text()
        self.script.write_text(source.replace('os.replace(link, ROOT / "current")',
                                              'raise OSError("interrupted")'))
        self.call("select", C, ok=False)
        self.assertEqual(self.state(), (B, A))
        self.script.write_text(source)
        self.call("rollback")
        self.assertEqual(self.state(), (A, B))

    def test_concurrent_choices(self):
        procs = [sp.Popen([self.script, "select", name, "--expect", A],
                          stdout=sp.DEVNULL, stderr=sp.DEVNULL) for name in (B, C)]
        self.assertEqual(sorted(p.wait(timeout=5) for p in procs), [0, 1])
        self.assertIn(self.state(), [(B, A), (C, A)])


if __name__ == "__main__":
    unittest.main(verbosity=2)
