#!/usr/bin/python3 -I
"""Headless Desk recovery tests. Only synthetic XDG files, apps and Umbriel state."""
import json
import os
from pathlib import Path
import runpy
import subprocess as sp
import tempfile
import time
import unittest


HERE = Path(__file__).parent.resolve()


class Recovery(unittest.TestCase):
    desk = None

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        home = Path(tmp.name).resolve()
        os.environ.update(HOME=str(home), RUSTI_CONFIG_DIR=str(home), XDG_STATE_HOME=str(home),
                          DBUS_SESSION_BUS_ADDRESS="disabled:", DBUS_SYSTEM_BUS_ADDRESS="disabled:")
        self.state = home / "rusti"
        self.state.mkdir(mode=0o700)
        # Register the GTK type only once, then redirect each case to fresh state.
        if self.desk is None:
            type(self).desk = runpy.run_path(str(HERE/"rusti-desk"))["capture_session"].__globals__
        self.d = self.desk
        self.d.update(HOME=home, STATE=self.state, CONF=home)
        self.spaces = [dict(id="w1", name="1", index=1, output="eDP-1", named=False,
                            window_count=3, focused=True),
                       dict(id="w2", name="Atlas", index=1, output="DP-1", named=True,
                            window_count=1, focused=False)]
        self.windows = [dict(workspace="w1", app_id=app, title="Private", pid=5321)
                        for app in ("notes", "notes", "org.rusti.Desk")]
        self.windows.append(dict(workspace="w2", app_id="editor"))
        self.config = home / "config.toml"
        self.config.write_text('[[launcher.projects]]\nname="Atlas"\nworkspace="Atlas"\n'
                               'command=["editor","private argument"]\n')
        self.file = self.state / self.d["SESSIONS"]
        self.calls = []
        self.d.update(run=self.run_argv, session_apps=lambda: {"notes": {"notes"}},
                      resolve_session_app=lambda index, app: ([app, app, "a"*64], self))

    def launch(self, argv, context):
        assert argv == [] and context is None
        self.calls.append("launch")
        return True

    def run_argv(self, argv, timeout=4):
        if argv in (["umbriel", "workspaces", "--json"], ["umbriel", "windows", "--json"]):
            return json.dumps(self.spaces if argv[1] == "workspaces" else self.windows).encode()
        self.calls.append(argv)
        return b""

    def record(self):
        self.d["capture_session"]()
        return self.d["session_history"]()[0]

    def empty(self):
        self.windows = []
        for ws in self.spaces:
            ws["window_count"] = 0

    def test_preview_and_repeat(self):
        row = self.record()
        self.record()
        assert len(self.d["session_history"]()) == 1
        assert self.file.stat().st_mode & 0o777 == 0o600
        for secret in ("Private", "5321", "editor", "private argument", "org.rusti.Desk"):
            assert secret not in self.file.read_text()
        self.empty()
        app, project = row["spaces"]
        plans = self.d["inspect_session"](row)
        assert not self.calls
        resume = self.d["resume_space"]
        resume(row, app, plans[0])
        assert self.calls == [["umbriel", "msg", "workspace-switch", "--index", "1",
                               "--output", "eDP-1"], "launch"]
        self.windows.append(dict(workspace="w2", app_id="notes"))
        self.spaces[1]["window_count"] = 1
        with self.assertRaises(self.d["Stale"]):
            resume(row, app, plans[0])
        resume(row, app, self.d["inspect_session"](row)[0])
        assert self.calls.count("launch") == 1
        resume(row, project, plans[1])
        assert self.calls[-1] == ["rustictl", "open-space", "--expect", project["project"], "--", "Atlas"]

    def test_ambiguous_running_window_does_not_count_or_launch(self):
        row = self.record()
        self.empty()
        index = {"notes":{"notes"}, "alpha":{"alpha","notes"}}
        self.d["session_apps"] = lambda: index
        missing = self.d["inspect_session"](row)[0]
        self.windows.append(dict(workspace="w1",app_id="alpha"))
        self.spaces[0]["window_count"] = 1
        assert "Ambiguous" in self.d["inspect_session"](row)[0]
        with self.assertRaises(self.d["Stale"]):
            self.d["resume_space"](row, row["spaces"][0], missing)
        assert not self.calls
        self.windows.append(dict(workspace="w1",app_id="notes"))
        self.spaces[0]["window_count"] = 2
        assert "Already running" in self.d["inspect_session"](row)[0][1]

    def test_duplicate_names_do_not_hide_unique_targets(self):
        self.empty()
        self.spaces.extend(dict(self.spaces[1], name="Scratch", id=i) for i in ("m1","m2"))
        snapshot = self.d["desktop_state"]()
        assert snapshot["Atlas"][0]=="w2" and not snapshot["Scratch"]
        assert "Scratch" in self.d["capture_session"]()
        saved, = self.d["session_history"]()[0]["spaces"]
        assert saved["name"]=="Atlas"

    def test_dash_project_uses_checked_open_space_only(self):
        self.empty()
        self.d["add_project"]("-Test",str(self.config.parent),["Editor"])
        self.spaces[1]["name"]="-Test"
        row=self.record()
        target, = row["spaces"]
        plan, = self.d["inspect_session"](row)
        self.d["resume_space"](row, target, plan)
        assert self.calls == [["rustictl","open-space","--expect",target["project"],"--","-Test"]]
        self.d["save"](self.d["PROJECTS"], [])
        with self.assertRaises(self.d["Stale"]):
            self.d["resume_space"](row, target, plan)
        assert len(self.calls)==1

    def test_stale_resume_can_retry_but_double_launch_stays_blocked(self):
        from types import SimpleNamespace
        row = self.record()
        self.empty()
        target, _ = row["spaces"]
        plan, _ = self.d["inspect_session"](row)
        warnings = []
        ui = SimpleNamespace(resuming={},note=SimpleNamespace(set_label=warnings.append),
                             confirm_recovery=lambda title,text,action,start:start())
        confirm = self.d["Desk"].confirm_resume
        with self.assertRaises(self.d["Stale"]):
            confirm(ui, row, target, ("old",*plan[1:]))
        assert not self.calls and not ui.resuming
        from unittest.mock import patch
        def unavailable():
            raise OSError("Temporary IPC failure")
        with patch.dict(self.d, workspace_snapshot=unavailable):
            with self.assertRaises(OSError):
                confirm(ui, row, target, plan)
        assert not self.calls and not ui.resuming
        confirm(ui, row, target, plan)
        confirm(ui, row, target, plan)
        assert self.calls.count("launch")==1 and "already requested" in warnings[0]

    def test_stale_selection_never_switches(self):
        row = self.record()
        self.empty()
        app, project = row["spaces"]
        plans = self.d["inspect_session"](row)
        resume = self.d["resume_space"]
        stale = self.d["Stale"]
        for key, value in (("named", True), ("output", "DP-8"), ("id", "replacement")):
            before = self.spaces[0][key]
            self.spaces[0][key] = value
            with self.assertRaises(stale):
                resume(row, app, plans[0])
            self.spaces[0][key] = before
        self.spaces.append(dict(self.spaces[1], id="w3"))
        with self.assertRaises(stale):
            resume(row, project, plans[1])
        self.spaces.pop()
        self.config.write_text(self.config.read_text().replace("private argument", "changed"))
        with self.assertRaises(stale):
            resume(row, project, plans[1])
        self.d["resolve_session_app"] = lambda *_: (["notes", "notes", "b"*64], self)
        with self.assertRaises(stale):
            resume(row, app, plans[0])
        self.d["forget_session"](row)
        with self.assertRaises(stale):
            resume(row, app, plans[0])
        assert not self.calls

    def test_removed_app_renamed_workspace_and_missing_display(self):
        row = self.record()
        self.empty()
        app, project = row["spaces"]
        plans = self.d["inspect_session"](row)
        self.d["resolve_session_app"] = lambda *_: None
        self.spaces[1]["name"] = "Renamed"
        for target, old in zip((app, project), plans):
            with self.assertRaises(self.d["Stale"]):
                self.d["resume_space"](row, target, old)
        new = self.d["inspect_session"](row)
        assert "unavailable" in new[0] and "Create" in new[1][1]
        self.spaces.pop(0)
        assert "display unavailable" in self.d["inspect_session"](row)[0]
        assert not self.calls

    def test_moved_project_folder_never_launches(self):
        folder = self.config.parent / "Atlas"
        folder.mkdir()
        self.config.write_text(self.config.read_text() + f'path="{folder}"\n')
        row = self.record()
        self.empty()
        saved = self.d["inspect_session"](row)[1]
        moved = folder.rename(folder.with_name("Moved"))
        for _ in range(2):
            assert "folder" in self.d["inspect_session"](row)[1]
            with self.assertRaises(self.d["Stale"]):
                self.d["resume_space"](row, row["spaces"][1], saved)
            if not folder.exists():
                folder.symlink_to(moved)
        assert not self.calls

    def test_duplicate_launch_targets_cannot_be_loaded(self):
        row = self.record()
        row["spaces"][0]["apps"] *= 2
        row["id"] = self.d["fingerprint"]("session-1", row["time"], row["spaces"])
        self.file.write_text(json.dumps([row]))
        with self.assertRaises(self.d["Stale"]):
            self.d["session_history"]()
        assert not self.calls

    def test_focus_changed_before_launch(self):
        row = self.record()
        self.empty()
        plan = self.d["inspect_session"](row)[0]
        self.spaces[0]["focused"] = False
        msg = self.d["resume_space"](row, row["spaces"][0], plan)
        assert "Stopped" in msg and "launch" not in self.calls

    def test_damaged_snapshot_and_permissions(self):
        self.record()
        contents = self.file.read_bytes()
        self.file.chmod(0o644)
        with self.assertRaises(ValueError):
            self.record()
        self.file.chmod(0o600)
        self.file.write_bytes(contents.replace(b"notes", b"other"))
        with self.assertRaises(self.d["Stale"]):
            self.record()
        assert self.file.read_bytes() != contents and not self.calls

    def test_bounds_and_empty_desktop(self):
        for i in range(10):
            self.spaces[1]["name"] = f"Space{i}"
            self.record()
        assert len(self.d["session_history"]()) == 8
        self.empty()
        self.spaces.pop()
        previous = self.file.read_bytes()
        with self.assertRaises(self.d["Stale"]):
            self.record()
        assert self.file.read_bytes() == previous

    def test_restore_only_reloads_after_success(self):
        def fail(argv, **kwargs):
            self.calls.append(argv)
            raise sp.CalledProcessError(1, argv, stderr=b"Refresh Recovery.")
        self.d["run"] = fail
        with self.assertRaises(self.d["Stale"]):
            self.d["restore_setting"]({"id":"a"*64}, "b"*64, "bar.opacity")
        assert len(self.calls) == 1 and self.calls[0][:3] == ["rustictl", "recovery", "restore"]


def check_private(work, run, start, ctl, stop, until, env):
    """Called only by the isolated geometry harness with its own desktop and buses."""
    assert env["WLR_BACKENDS"] == "headless" and env["HOME"] == str(work/"home")
    assert env["RUSTI_CONTROL_SOCKET"] == str(work/"runtime/ctl")
    config = work / "config/rusti/config.toml"

    def history():
        return json.loads(ctl("recovery", "list"))

    until(lambda: history()["entries"], "initial automatic settings backup")
    original = history()
    assert len(original["entries"]) == 1 and original["entries"][0]["kind"] == "auto"
    edited = config.read_text().replace("width = 36", "width = 48")
    config.write_text(edited)
    until(lambda: len(history()["entries"]) == 2, "settings backup on successful reload")
    current = history()
    ctl("reload")
    time.sleep(.4)
    assert len(history()["entries"]) == 2
    ctl("recovery", "restore", "bar.width", "--snapshot", original["entries"][0]["id"],
        "--expect", current["revision"])
    until(lambda: history()["entries"][0]["values"]["bar.width"] == 36, "restore")
    assert history()["entries"][1]["kind"] == "before"
    assert config.read_text() == edited.replace("width = 48", "width = 36")
    print("Recovery: automatic, deduplicated and reversible settings history OK")

    settings = config.read_bytes()
    stale = history()["history_revision"]
    manual = json.loads(ctl("recovery", "save"))["entries"][0]
    review = history()
    ctl("recovery", "clear", "--include-manual", "--expect-history", stale, success=False)
    assert history() == review
    ctl("recovery", "clear", "--expect-history", review["history_revision"])
    assert history()["entries"] == [manual]
    ctl("recovery", "forget", "--snapshot", manual["id"], "--expect-history",
        history()["history_revision"])
    assert history()["entries"] == []
    ctl("recovery", "save")
    ctl("recovery", "clear", "--expect-history", history()["history_revision"], "--include-manual")
    assert history()["entries"] == [] and config.read_bytes() == settings
    print("Recovery: protected manual, stale cleanup, single deletion and full clear OK")

    def helper(*args):
        # A newly launched application can inherit stdout. Do not wait for EOF.
        with (work/"recovery.log").open("ab") as log:
            sp.run(["/usr/bin/python3", "-I", "-c", """
import runpy, sys
d = runpy.run_path(sys.argv[1])
if len(sys.argv) == 2:
    d["capture_session"]()
else:
    row = d["session_history"]()[0]
    i = next(i for i, s in enumerate(row["spaces"]) if (s["name"] or "1") == sys.argv[2])
    plan = d["inspect_session"](row)[i]
    if len(sys.argv) == 4:
        assert isinstance(plan, str) and sys.argv[3] in plan, plan
        raise SystemExit(0)
    assert isinstance(plan, tuple), plan
    result = d["resume_space"](row, row["spaces"][i], plan)
    assert result.startswith("Workspace opened."), result
""", HERE/"rusti-desk", *args], env=env, cwd=work, stdout=log, stderr=log,
                   timeout=15, check=True)

    def windows():
        return json.loads(run("umbriel", "windows", "--json"))

    def spaces():
        return json.loads(run("umbriel", "workspaces", "--json"))

    def client(app):
        return next((w for w in windows() if w["app_id"] == app), None)

    project = work / "studio-project"
    project.mkdir()
    config.write_text(config.read_text() + f'\n[[launcher.projects]]\nname="Atlas"\npath="{project}"\n'
                      'workspace="Atlas"\ncommand=["foot","-a","project-editor","sleep","60"]\n')
    ctl("reload")
    for app in ("studio", "notes"):
        (work/f"data/applications/{app}.desktop").write_text(
            f"[Desktop Entry]\nType=Application\nName={app}\nExec=foot -a {app} sleep 60\n")
    cases = (("studio", "1"), ("project-editor", "Atlas"), ("notes", "Writing"))
    clients = []
    for app, name in cases:
        if name != "1":
            run("umbriel", "msg", "workspace-switch", name, "--create")
        clients.append(start(app, "foot", "-a", app, "-T", "private title", "sleep", "60"))
        until(lambda: client(app), app)
    helper()
    helper()
    stored = (work/"state/rusti/desk-sessions.json").read_text()
    assert len(json.loads(stored)) == 1
    assert not any(word in stored for word in ["private", "sleep", "foot", "project-editor", str(work)])
    run("umbriel", "msg", "workspace-switch", "--index", "1")
    until(lambda: any(w["focused"] and w["name"] == "1" for w in spaces()), "active first workspace")
    for process in clients:
        stop(process)
    until(lambda: not windows(), "close synthetic clients")
    app_file = work / "data/applications/studio.desktop"
    removed = app_file.rename(work / "removed.desktop")
    moved = project.rename(work / "moved-project")
    helper("1", "unavailable")
    helper("Atlas", "folder missing")
    assert not windows()
    removed.rename(app_file)
    moved.rename(project)
    print("Recovery: missing app and moved project blocked on isolated desktop OK")
    for app, name in cases:
        helper(name)
        until(lambda: client(app), "resume " + app)
        assert client(app)["workspace"] == next(w["id"] for w in spaces() if w["name"] == name)
    for _, name in reversed(cases):
        helper(name)
    time.sleep(.6)
    assert len(windows()) == 3
    ctl("doctor")
    print("Recovery: three workspaces, two installed apps, one project, no duplicates on repeat OK")


if __name__ == "__main__":
    unittest.main()
