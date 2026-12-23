#!/usr/bin/python3 -I
"""Offline verification of staged install, update, running-exe checks and rollback.

Exercises the exact versioned release layout and scripts/verify-rusti-install.sh
entirely inside a disposable temporary directory without touching the host.
"""

from pathlib import Path
import hashlib
import os
import shutil
import stat
import subprocess
import sys
import tempfile
import time
import unittest

REPO_ROOT = Path(__file__).resolve().parent.parent
VERIFIER = REPO_ROOT / "scripts" / "verify-rusti-install.sh"


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def atomic_symlink(target: Path | str, link_path: Path) -> None:
    tmp_link = link_path.with_name(f".{link_path.name}.tmp.{os.getpid()}")
    if tmp_link.exists() or tmp_link.is_symlink():
        tmp_link.unlink()
    tmp_link.symlink_to(target)
    os.replace(tmp_link, link_path)


def host_user_rustid_pids() -> list[int]:
    uid = os.getuid()
    found = []
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        try:
            if entry.stat().st_uid != uid:
                continue
            comm = (entry / "comm").read_text(encoding="utf-8", errors="ignore").strip()
            if comm == "rustid":
                found.append(int(entry.name))
        except OSError:
            continue
    return found


class InstallUpdateRollbackTest(unittest.TestCase):
    def setUp(self):
        # Include a space in the temp prefix to exercise shell quoting throughout.
        self.tmp = Path(self.enterContext(tempfile.TemporaryDirectory(prefix="rusti install test ")))
        self.root = self.tmp / "opt" / "rusti"
        self.releases = self.root / "releases"
        self.backups = self.root / "backups"
        self.bin_dir = self.tmp / "bin"
        self.config_dir = self.tmp / "config" / "rusti"
        self.state_dir = self.tmp / "state" / "rusti"
        for d in (self.releases, self.backups, self.bin_dir, self.config_dir, self.state_dir):
            d.mkdir(parents=True, exist_ok=True)

        # Use two real, non-multicall ELF executables so copying them to `rustid`
        # produces genuine `/proc/<pid>/exe` paths and distinct SHA-256 digests
        # on both GNU coreutils and Ubuntu 26.04's multicall rust-coreutils.
        self.py_bin = Path(sys.executable).resolve()
        self.bash_bin = Path(shutil.which("bash") or "/bin/bash").resolve()
        self.assertTrue(self.py_bin.is_file(), "python3 binary required for ELF /proc/<pid>/exe test")
        self.assertTrue(self.bash_bin.is_file(), "bash binary required for distinct ELF binary test")
        self.assertNotEqual(
            sha256_file(self.py_bin),
            sha256_file(self.bash_bin),
            "python3 and bash must have distinct SHA-256 digests",
        )
        self.procs: list[subprocess.Popen] = []

    def tearDown(self):
        for proc in self.procs:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=3)
            if proc.stdin is not None:
                try:
                    proc.stdin.close()
                except OSError:
                    pass

    def stage_release(
        self,
        name: str,
        version: str,
        daemon_src: Path,
        *,
        doctor_ok: bool = True,
        doctor_exit: int | None = None,
        version_exit: int = 0,
        expected_socket: str | None = None,
    ) -> Path:
        rel_dir = self.releases / name
        rel_dir.mkdir(parents=True, exist_ok=False)

        rustid_dst = rel_dir / "rustid"
        shutil.copy2(daemon_src, rustid_dst)
        rustid_dst.chmod(0o755)

        rustictl_dst = rel_dir / "rustictl"
        doctor_json = (
            '{"ok":true,"checks":{"daemon":"ok","outputs":"ok","config":"ok","notifications":"ok"}}'
            if doctor_ok
            else '{"ok":false,"checks":{"daemon":"ok","outputs":"ok","config":"error","notifications":"ok"}}'
        )
        code = (0 if doctor_ok else 1) if doctor_exit is None else doctor_exit
        socket_check = ""
        if expected_socket is not None:
            socket_check = f'[[ "$got_sock" == {expected_socket!r} ]] || exit 3\n'
        rustictl_dst.write_text(
            "#!/bin/bash\n"
            "set -euo pipefail\n"
            'got_sock=""\n'
            'if [[ "${1:-}" == --socket=* ]]; then got_sock=${1#--socket=}; shift; fi\n'
            'if [[ "${1:-}" == "--socket" ]]; then got_sock=${2:-}; shift 2; fi\n'
            'case "${1:-}" in\n'
            f'  --version) printf "rustictl {version}\\n"; exit {version_exit} ;;\n'
            f'  doctor) {socket_check}printf \'{doctor_json}\\n\'; exit {code} ;;\n'
            '  *) exit 2 ;;\n'
            'esac\n',
            encoding="utf-8",
        )
        rustictl_dst.chmod(0o755)

        sums = (
            f"{sha256_file(rustid_dst)}  rustid\n"
            f"{sha256_file(rustictl_dst)}  rustictl\n"
        )
        (rel_dir / "SHA256SUMS").write_text(sums, encoding="utf-8")
        return rel_dir

    def activate_release(self, name: str, *, relative_current: bool = True) -> None:
        target: Path | str = f"releases/{name}" if relative_current else (self.releases / name)
        atomic_symlink(target, self.root / "current")
        for binary in ("rustid", "rustictl"):
            atomic_symlink(self.root / "current" / binary, self.bin_dir / binary)

    def spawn_daemon(self, mode: str) -> subprocess.Popen:
        if mode == "python":
            proc = subprocess.Popen(
                [str(self.bin_dir / "rustid"), "-I", "-c", "import time; time.sleep(60)"],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                env=self.clean_env(),
            )
        elif mode == "bash":
            proc = subprocess.Popen(
                [str(self.bin_dir / "rustid"), "-c", "read -r _"],
                stdin=subprocess.PIPE,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                env=self.clean_env(),
            )
        else:
            raise ValueError(mode)
        self.procs.append(proc)
        deadline = time.monotonic() + 2.0
        while time.monotonic() < deadline:
            if proc.poll() is not None:
                self.fail(f"daemon PID {proc.pid} exited prematurely with code {proc.returncode}")
            try:
                exe = os.readlink(f"/proc/{proc.pid}/exe")
                if exe.endswith("/rustid"):
                    return proc
            except OSError:
                pass
            time.sleep(0.02)
        self.fail(f"daemon PID {proc.pid} did not exec rustid in time")

    def stop_daemon(self, proc: subprocess.Popen) -> None:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(timeout=3)

    def clean_env(self, *, include_home: bool = True) -> dict[str, str]:
        env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "LC_ALL": "C",
        }
        if include_home:
            env["HOME"] = str(self.tmp)
        return env

    def run_verifier(
        self,
        *args: str,
        include_root: bool = True,
        include_home: bool = True,
    ) -> subprocess.CompletedProcess:
        cmd = [str(VERIFIER)]
        if include_root:
            cmd.extend(["--root", str(self.root), "--bin-dir", str(self.bin_dir)])
        cmd.extend(args)
        return subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            check=False,
            env=self.clean_env(include_home=include_home),
            timeout=30,
        )

    def test_script_is_executable_valid_bash_and_help_works_without_home(self):
        mode = VERIFIER.stat().st_mode
        self.assertTrue(mode & stat.S_IXUSR, "verify-rusti-install.sh must be executable")
        syntax = subprocess.run(["bash", "-n", str(VERIFIER)], capture_output=True, text=True, timeout=10)
        self.assertEqual(syntax.returncode, 0, syntax.stderr)

        help_res = self.run_verifier("--help", include_root=False, include_home=False)
        self.assertEqual(help_res.returncode, 0, help_res.stderr)
        self.assertIn("Usage: verify-rusti-install.sh", help_res.stdout)

        # Explicit --root and --bin-dir must also work with HOME unset.
        self.stage_release("v0.1.0", "0.1.0", self.py_bin)
        self.activate_release("v0.1.0")
        no_home = self.run_verifier("--expected-release", "v0.1.0", "--offline", include_home=False)
        self.assertEqual(no_home.returncode, 0, no_home.stderr)

    def test_full_install_update_stale_detection_and_rollback_lifecycle(self):
        # 1. Clean installation of Release A (v0.1.1) with relative current symlink + socket forwarding.
        sock_path = str(self.tmp / "rusti wayland-0.sock")
        (self.config_dir / "config.toml").write_text("[bar]\nwidth = 36\n", encoding="utf-8")
        (self.state_dir / "launcher.json").write_text('{"apps":{}}\n', encoding="utf-8")
        self.stage_release("v0.1.1", "0.1.1", self.py_bin, expected_socket=sock_path)
        self.activate_release("v0.1.1", relative_current=True)

        # Offline check passes before starting the daemon.
        res = self.run_verifier("--expected-release", "v0.1.1", "--offline")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("release=v0.1.1", res.stdout)
        self.assertIn('version="rustictl 0.1.1"', res.stdout)

        # Start Release A daemon and verify BOTH installed files and running /proc/<pid>/exe + doctor.
        proc_v1 = self.spawn_daemon("python")
        res = self.run_verifier(
            "--expected-release", "v0.1.1", "--pid", str(proc_v1.pid), "--socket", sock_path
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn(f"running=ok (pid={proc_v1.pid})", res.stdout)

        # 2. Pre-update backup of config and state, then full update to Release B (v0.2.0).
        backup_dir = self.backups / "pre-v0.2.0"
        shutil.copytree(self.config_dir, backup_dir / "config")
        shutil.copytree(self.state_dir, backup_dir / "state")
        (self.state_dir / "launcher.json").write_text('{"new":true}')
        (self.state_dir / "new-only").touch()
        (self.config_dir / "config.toml").write_text(
            "[bar]\nwidth = 36\n[v2_only]\nenabled = true\n", encoding="utf-8"
        )
        self.stage_release("v0.2.0", "0.2.0", self.bash_bin)
        self.activate_release("v0.2.0", relative_current=True)

        # Crucial check: files on disk are v0.2.0, but proc_v1 is STILL executing v0.1.1!
        stale = self.run_verifier("--expected-release", "v0.2.0", "--pid", str(proc_v1.pid))
        self.assertNotEqual(stale.returncode, 0, "verifier must catch stale running executable after update")
        self.assertIn("does not match active release 'v0.2.0'", stale.stderr)

        # Restart rustid onto v0.2.0; verifier now succeeds for v0.2.0.
        self.stop_daemon(proc_v1)
        proc_v2 = self.spawn_daemon("bash")
        res = self.run_verifier("--expected-release", "v0.2.0", "--pid", str(proc_v2.pid))
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("release=v0.2.0", res.stdout)
        self.assertIn('version="rustictl 0.2.0"', res.stdout)
        self.assertIn(f"running=ok (pid={proc_v2.pid})", res.stdout)

        # 3. Full rollback (downgrade) back to v0.1.1 + staged config/state restore.
        self.activate_release("v0.1.1", relative_current=True)
        cfg_restore = self.config_dir.with_name("rusti.restore")
        cfg_prev = self.config_dir.with_name("rusti.pre-rollback")
        shutil.copytree(backup_dir / "config", cfg_restore)
        self.config_dir.rename(cfg_prev)
        cfg_restore.rename(self.config_dir)
        state_restore = self.state_dir.with_name("rusti.restore")
        shutil.copytree(backup_dir / "state", state_restore)
        self.state_dir.rename(self.state_dir.with_name("rusti.pre-rollback"))
        state_restore.rename(self.state_dir)
        self.assertEqual((self.state_dir / "launcher.json").read_text(), '{"apps":{}}\n')
        self.assertFalse((self.state_dir / "new-only").exists())
        self.assertEqual(
            (self.config_dir / "config.toml").read_text(encoding="utf-8"),
            "[bar]\nwidth = 36\n",
        )

        # Before restart, proc_v2 is stale relative to rolled-back v0.1.1 -> MUST fail.
        stale_rb = self.run_verifier(
            "--expected-release", "v0.1.1", "--pid", str(proc_v2.pid), "--socket", sock_path
        )
        self.assertNotEqual(stale_rb.returncode, 0, "verifier must catch stale running executable after rollback")

        # Restart onto rolled-back v0.1.1 -> verifier passes cleanly!
        self.stop_daemon(proc_v2)
        proc_v1_after = self.spawn_daemon("python")
        res = self.run_verifier(
            "--expected-release", "v0.1.1", "--pid", str(proc_v1_after.pid), "--socket", sock_path
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("release=v0.1.1", res.stdout)
        self.assertIn(f"running=ok (pid={proc_v1_after.pid})", res.stdout)

    def test_normalizes_install_root_but_requires_links_through_current(self):
        rel = self.stage_release("a", "1", self.py_bin)
        self.activate_release("a")
        for root in (str(self.root.relative_to(self.tmp)), f"{self.root}/"):
            for source in ("--root", "RUSTI_INSTALL_ROOT"):
                with self.subTest(root=root, source=source):
                    cmd = [str(VERIFIER), "--offline", "--bin-dir", str(self.bin_dir)]
                    env = self.clean_env()
                    if source == "--root":
                        cmd.extend(["--root", root])
                    else:
                        env[source] = root
                    for target in (self.root / "current", rel):
                        atomic_symlink(target / "rustid", self.bin_dir / "rustid")
                        result = subprocess.run(
                            cmd, cwd=self.tmp, env=env, capture_output=True, text=True, timeout=30
                        )
                        if target == rel:
                            self.assertNotEqual(result.returncode, 0)
                            self.assertIn("absolute path through current", result.stderr)
                        else:
                            self.assertEqual(result.returncode, 0, result.stderr)

    def test_rejects_extra_manifest_entries_and_links_bypassing_current(self):
        rel = self.stage_release("a", "0.1.1", self.py_bin)
        self.activate_release("a")
        sums = rel / "SHA256SUMS"
        original = sums.read_text()
        for extra in (original.splitlines(True)[0], f"{sha256_file(self.py_bin)}  {self.py_bin}\n"):
            with self.subTest(extra=extra):
                sums.write_text(original + extra)
                self.assertNotEqual(self.run_verifier("--offline").returncode, 0)
        sums.write_text(original)
        atomic_symlink(rel / "rustid", self.bin_dir / "rustid")
        self.assertNotEqual(self.run_verifier("--offline").returncode, 0)

    def test_doctor_requires_a_real_json_parser(self):
        from unittest.mock import patch

        rel = self.stage_release("a", "1", self.py_bin)
        self.activate_release("a")
        cli = rel / "rustictl"
        cli.write_text(cli.read_text().replace('{"ok":true', '{"ok":false,"nested":{"ok":true}'))
        self.manifest(rel, ("rustid", "rustictl"))
        pid = str(self.spawn_daemon("python").pid)
        tools = self.tmp / "tools"
        tools.mkdir()
        for tool in ("readlink", "timeout", "sha256sum", "cmp", "awk"):
            (tools / tool).symlink_to(shutil.which(tool))
        with patch.dict(os.environ, PATH=str(tools)):
            offline = self.run_verifier("--pid", pid, "--no-doctor")
            self.assertEqual(offline.returncode, 0, offline.stderr)
            result = self.run_verifier("--pid", pid)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("jq", result.stderr)

    def manifest(self, rel, names):
        (rel / "SHA256SUMS").write_text("".join(
            f"{sha256_file(rel / name)}  {name}\n" for name in names
        ))

    def test_rejects_switch_during_verification(self):
        rel = self.stage_release("a", "1", self.py_bin)
        self.stage_release("b", "2", self.bash_bin)
        self.activate_release("a")
        cli = rel / "rustictl"
        cli.write_text(cli.read_text().replace('got_sock=""',
            'ln -sfnT releases/b "$HOME/opt/rusti/current"'))
        self.manifest(rel, ("rustid", "rustictl"))
        result = self.run_verifier("--offline", "--expected-release", "a")
        self.assertEqual((self.root / "current").resolve(), self.releases / "b")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("changed", result.stderr)

    def test_binary_only_release_rejects_either_session_entry(self):
        self.stage_release("a", "1", self.py_bin)
        self.activate_release("a")
        for name in ("rusti-session", "rusti-session-action"):
            entry = self.bin_dir / name
            for dangling in (False, True):
                with self.subTest(name=name, dangling=dangling):
                    if dangling:
                        entry.symlink_to(self.root / "current" / name)
                    else:
                        entry.touch()
                    result = self.run_verifier("--offline")
                    entry.unlink()
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn("active release 'a': rusti-session", result.stderr)
        clean = self.run_verifier("--offline")
        self.assertEqual(clean.returncode, 0, clean.stderr)

    def test_full_session_requires_both_helpers_and_links(self):
        rel = self.stage_release("a", "1", self.py_bin)
        self.activate_release("a")
        helpers = ("rusti-session", "rusti-session-action")
        for name in helpers:
            shutil.copy2(rel / "rustictl", rel / name)
            (self.bin_dir / name).symlink_to(self.root / "current" / name)
        self.manifest(rel, ("rustid", "rustictl", *helpers))
        result = self.run_verifier("--offline")
        self.assertEqual(result.returncode, 0, result.stderr)

        # Switching only current leaves both session entry points dangling.
        self.stage_release("b", "2", self.bash_bin)
        atomic_symlink("releases/b", self.root / "current")
        switched = self.run_verifier("--offline")
        self.assertNotEqual(switched.returncode, 0)
        self.assertIn("active release 'b': rusti-session", switched.stderr)
        atomic_symlink("releases/a", self.root / "current")

        (self.bin_dir / helpers[0]).unlink()
        self.assertNotEqual(self.run_verifier("--offline").returncode, 0)
        (self.bin_dir / helpers[0]).symlink_to(self.root / "current" / helpers[0])
        (rel / helpers[1]).write_text("changed")
        self.assertNotEqual(self.run_verifier("--offline").returncode, 0)
        (rel / helpers[1]).unlink()
        self.assertNotEqual(self.run_verifier("--offline").returncode, 0)

    def test_auto_pid_discovery_single_zero_and_multiple(self):
        self.stage_release("v0.1.1", "0.1.1", self.py_bin)
        self.activate_release("v0.1.1")

        # Always test multi-PID rejection regardless of host state (>= 2 user rustid processes).
        p1 = self.spawn_daemon("python")
        p2 = self.spawn_daemon("python")
        multi = self.run_verifier("--expected-release", "v0.1.1", "--no-doctor")
        self.assertNotEqual(multi.returncode, 0, "auto-discovery must reject multiple rustid PIDs")
        self.assertIn("multiple running rustid processes", multi.stderr)
        self.stop_daemon(p2)

        # Single-PID and 0-PID auto-discovery require no unrelated host rustid running.
        if len(host_user_rustid_pids()) == 1:
            single = self.run_verifier("--expected-release", "v0.1.1")
            self.assertEqual(single.returncode, 0, single.stderr)
            self.assertIn(f"running=ok (pid={p1.pid})", single.stdout)

            self.stop_daemon(p1)
            none_running = self.run_verifier("--expected-release", "v0.1.1")
            self.assertNotEqual(none_running.returncode, 0, "auto-discovery must fail when no rustid runs")
            self.assertIn("no running rustid process", none_running.stderr)
        else:
            self.stop_daemon(p1)

    def test_detects_deleted_running_binary_and_stale_bin_symlink(self):
        rel = self.stage_release("v0.1.1", "0.1.1", self.py_bin)
        self.activate_release("v0.1.1")
        proc = self.spawn_daemon("python")

        # In-place unlink + copy leaves `/proc/<pid>/exe` ending with ` (deleted)`.
        rustid_path = rel / "rustid"
        rustid_path.unlink()
        shutil.copy2(self.py_bin, rustid_path)
        rustid_path.chmod(0o755)
        deleted = self.run_verifier("--expected-release", "v0.1.1", "--pid", str(proc.pid))
        self.assertNotEqual(deleted.returncode, 0, "verifier must reject unlinked/overwritten running binary")
        self.assertIn("unlinked/overwritten", deleted.stderr)
        self.assertNotIn(str(self.tmp), deleted.stderr, "error message should not leak host path")
        self.stop_daemon(proc)

        # Direct copied binary in bin_dir instead of symlink must be rejected.
        (self.bin_dir / "rustid").unlink()
        shutil.copy2(rel / "rustid", self.bin_dir / "rustid")
        non_link = self.run_verifier("--expected-release", "v0.1.1", "--offline")
        self.assertNotEqual(non_link.returncode, 0)
        self.assertIn("expected symlink", non_link.stderr)

        # Symlink in bin_dir pointing directly to stale release while current moved to v0.2.0.
        self.stage_release("v0.2.0", "0.2.0", self.bash_bin)
        atomic_symlink("releases/v0.2.0", self.root / "current")
        atomic_symlink(self.releases / "v0.1.1" / "rustid", self.bin_dir / "rustid")
        atomic_symlink(self.root / "current" / "rustictl", self.bin_dir / "rustictl")
        stale_link = self.run_verifier("--expected-release", "v0.2.0", "--offline")
        self.assertNotEqual(stale_link.returncode, 0)
        self.assertIn("does not resolve to active release 'v0.2.0'", stale_link.stderr)

    def test_detects_sha256sums_failures_and_layout_escapes(self):
        rel = self.stage_release("v0.1.1", "0.1.1", self.py_bin)
        self.activate_release("v0.1.1")

        # 1. Tampered binary fails SHA256SUMS.
        orig_ctl = (rel / "rustictl").read_text(encoding="utf-8")
        (rel / "rustictl").write_text("#!/bin/sh\necho tampered\n", encoding="utf-8")
        (rel / "rustictl").chmod(0o755)
        res = self.run_verifier("--expected-release", "v0.1.1", "--offline")
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("SHA256SUMS verification failed", res.stderr)
        (rel / "rustictl").write_text(orig_ctl, encoding="utf-8")
        (rel / "rustictl").chmod(0o755)

        # 2. SHA256SUMS missing an entry for rustictl (even though remaining line is valid).
        orig_sums = (rel / "SHA256SUMS").read_text(encoding="utf-8")
        only_rustid = "\n".join(line for line in orig_sums.splitlines() if line.endswith("rustid")) + "\n"
        (rel / "SHA256SUMS").write_text(only_rustid, encoding="utf-8")
        res = self.run_verifier("--expected-release", "v0.1.1", "--offline")
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("SHA256SUMS verification failed", res.stderr)

        # 3. Malformed extra line in SHA256SUMS rejected.
        (rel / "SHA256SUMS").write_text(orig_sums + "not a checksum line\n", encoding="utf-8")
        res = self.run_verifier("--expected-release", "v0.1.1", "--offline")
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("SHA256SUMS verification failed", res.stderr)

        # 4. Symlinked SHA256SUMS rejected.
        outside_sums = self.tmp / "outside.sums"
        outside_sums.write_text(orig_sums, encoding="utf-8")
        (rel / "SHA256SUMS").unlink()
        (rel / "SHA256SUMS").symlink_to(outside_sums)
        res = self.run_verifier("--expected-release", "v0.1.1", "--offline")
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("missing readable SHA256SUMS", res.stderr)
        (rel / "SHA256SUMS").unlink()
        (rel / "SHA256SUMS").write_text(orig_sums, encoding="utf-8")

        # 5. Layout escapes: broken current, escaping outside releases/, pointing to releases/ itself,
        #    nested subdir, non-symlink current, and symlinked releases/.
        outside_dir = self.tmp / "outside"
        outside_dir.mkdir()
        nested_dir = rel / "nested"
        nested_dir.mkdir()
        for bad_target in (self.releases / "missing", outside_dir, self.releases, nested_dir):
            atomic_symlink(bad_target, self.root / "current")
            res = self.run_verifier("--offline")
            self.assertNotEqual(res.returncode, 0, f"bad current target {bad_target} must fail")

        (self.root / "current").unlink()
        (self.root / "current").mkdir()
        res = self.run_verifier("--offline")
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("missing current release symlink", res.stderr)
        (self.root / "current").rmdir()

        real_releases = self.tmp / "real-releases"
        self.releases.rename(real_releases)
        self.releases.symlink_to(real_releases)
        atomic_symlink("releases/v0.1.1", self.root / "current")
        res = self.run_verifier("--offline")
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("releases directory", res.stderr)

    def test_detects_version_failure_doctor_false_exit_zero_and_invalid_flags(self):
        # 1. `rustictl --version` printing stdout and exiting non-zero MUST fail (not masked by || true).
        self.stage_release("v0.1.1", "0.1.1", self.py_bin, version_exit=1)
        self.activate_release("v0.1.1")
        bad_ver = self.run_verifier("--expected-release", "v0.1.1", "--offline")
        self.assertNotEqual(bad_ver.returncode, 0)
        self.assertIn("--version failed", bad_ver.stderr)

        # 2. `rustictl doctor --json` returning exit 0 with {"ok":false} MUST still fail JSON validation.
        self.stage_release("v0.1.2", "0.1.2", self.bash_bin, doctor_ok=False, doctor_exit=0)
        self.activate_release("v0.1.2")
        proc = self.spawn_daemon("bash")
        bad_json = self.run_verifier("--expected-release", "v0.1.2", "--pid", str(proc.pid))
        self.assertNotEqual(bad_json.returncode, 0)
        self.assertIn("unhealthy daemon", bad_json.stderr)

        # With --no-doctor, installed + running executable check passes.
        no_doc = self.run_verifier(
            "--expected-release", "v0.1.2", "--pid", str(proc.pid), "--no-doctor"
        )
        self.assertEqual(no_doc.returncode, 0, no_doc.stderr)

        # 3. Empty flag values, path traversal, and conflicting options are rejected.
        for bad_args in (
            ("--expected-release", "", "--offline"),
            ("--expected-release", "../escape", "--offline"),
            ("--pid", ""),
            ("--socket", "", "--pid", str(proc.pid)),
            ("--offline", "--pid", str(proc.pid)),
            ("--expected-release", "v0.1.1", "--offline"),
        ):
            res = self.run_verifier(*bad_args)
            self.assertNotEqual(res.returncode, 0, f"expected failure for args {bad_args}")


if __name__ == "__main__":
    unittest.main(verbosity=2)
