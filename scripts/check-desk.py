#!/usr/bin/python3 -I
"""Exercise the desk on synthetic data only. --gtk requires a private test display."""
import sys
from unittest.mock import patch
from types import SimpleNamespace
import os
import runpy
import tempfile
import time
import json
from pathlib import Path
from datetime import date

here=Path(__file__).resolve().parent
with tempfile.TemporaryDirectory() as tmp:
    root=Path(tmp).resolve()
    os.environ.update(HOME=str(root), XDG_STATE_HOME=str(root), RUSTI_CONFIG_DIR=str(root))
    state=root/"rusti"
    state.mkdir(mode=0o700)
    env=runpy.run_path(str(here/"rusti-desk"))
    read,save,load=map(env.get,["read","save","load"])
    source=b'[keybinds]\n"Mod+Ctrl+L" = { action = "spawn rustictl toggle launcher" } # keep\n"Mod+T" = { action = "spawn foot" }\n'
    path=root/"umbriel.toml"
    path.write_bytes(source)
    def rejected(call):
        try:
            call()
        except (ValueError,OSError):
            return
        raise AssertionError("invalid input accepted")
    change=env["rebind"]
    assert change(source,"Mod+Ctrl+L","Alt+O")==source.replace(b'Mod+Ctrl+L',b'Alt+O')
    rejected(lambda:change(source,'Mod+Ctrl+L','Mod+T'))
    rejected(lambda:change(source,'Mod+T','Mod+W'))
    rejected(lambda:change(source,'Mod+Ctrl+L','Ctrl+K"'))
    rejected(lambda:env['atomic'](path,b"override",b"old"))
    assert path.read_bytes()==source
    add=env["add_project"]
    add("Demo",tmp,["Editor","Files"])
    rejected(lambda:add("Demo",tmp,["Editor"]))
    rejected(lambda:add("Shell",tmp,["bash"]))
    projects = env["PROJECTS"]
    shown, = load(projects)
    forget = env["forget_project"]
    for changed in ([[shown[0],tmp,["Editor"]]], [[shown[0],"/elsewhere",shown[2]]], [shown,shown]):
        save(projects, changed)
        rejected(lambda: forget(shown))
        assert load(projects) == changed
    save(projects, [shown])
    forget(shown)
    assert not load(projects)
    save(projects, [shown])
    assert (state/env['PROJECTS']).stat().st_mode&0o777==0o600
    (state/"link").symlink_to(path)
    rejected(lambda:read(state/"link"))
    backup=env["backup_switch_config"]
    assert backup() is None
    future=b"[dock]\nlive_previews = false\n[control_center]\nfuture_layout = true\n"
    config=root/"config.toml"
    theme=root/"theme.toml"
    config.write_bytes(future)
    theme.write_bytes(b"# test theme\n")
    saved=backup()
    assert saved.parent==state and saved.stat().st_mode & 0o777==0o700
    assert read(saved/"config.toml")==future and read(saved/"theme.toml")==theme.read_bytes()
    config.write_bytes(b"# updated\n")
    assert backup()!=saved and read(saved/"config.toml")==future
    config.unlink()
    config.symlink_to(path)
    rejected(backup)
    config.unlink()
    theme.unlink()
    item=[60,'One']
    save(env["INBOX"],[item])
    env["resolve_reminder"](item,10,now=74)
    assert load(env["SCHEDULE"])==[[720,'One']] and load(env["INBOX"])==[]
    rejected(lambda:env["resolve_reminder"](item,10))
    save(env["INBOX"],[item])
    save(env["SCHEDULE"],[[n*60,str(n)] for n in range(64)])
    rejected(lambda:env["resolve_reminder"](item,10))
    assert load(env["INBOX"])==[item]
    save(env["SCHEDULE"],[])
    # Restart after every committed write, including a failure just before inbox replacement.
    for stop in (1, 2, 3):
        save(env["INBOX"],[item])
        save(env["SCHEDULE"],[])
        save(env["SNOOZES"],{})
        writes = []
        def interrupt(name, rows):
            save(name, rows)
            writes.append(name)
            if len(writes) == stop:
                raise OSError("interrupted")
        with patch.dict(save.__globals__, save=interrupt):
            rejected(lambda:env["resolve_reminder"](item,10,now=120))
        def restarted(original,minutes,now):
            import subprocess
            subprocess.run([sys.executable, "-I", "-c",
                "import json,runpy,sys; runpy.run_path(sys.argv[1])['resolve_reminder'](*json.loads(sys.argv[2]))",
                str(here/"rusti-desk"), json.dumps([original, minutes, now])], check=True, timeout=10)
        if load(env["INBOX"]):
            restarted(item,10,now=180)
        assert load(env["SCHEDULE"])==[[780,"One"]] and not load(env["INBOX"])
    save(env["SNOOZES"],{})
    second = [120, "One"]
    save(env["INBOX"], [item,second])
    save(env["SCHEDULE"], [])
    for original in (item, second):
        restarted(original,10,now=180)
    assert load(env["SCHEDULE"])==[[840,"One"], [900,"One"]]
    save(env["SCHEDULE"], [])
    # Unfinished work with another title must not delay a new reminder.
    other = [120, "Two"]
    save(env["INBOX"], [item,other])
    save(env["SNOOZES"], {env["fingerprint"](item):780})
    restarted(other,10,now=120)
    assert load(env["SCHEDULE"])==[[780,"Two"]]
    save(env["SCHEDULE"], [])
    later = [780,"One"]
    save(env["INBOX"], [item,later])
    save(env["SNOOZES"], {env["fingerprint"](item):780})
    restarted(item,10,now=840)
    assert load(env["INBOX"])==[later] and not load(env["SCHEDULE"])
    save(env["INBOX"], [])
    env["options"](quick=["Agents","Projects"])
    env["options"](city="")
    assert load(env["OPTIONS"],{})["quick"]==["Agents","Projects"]
    spaces = env["space_rows"]({"spaces":[{"id":"s0","name":"Empty","tabs":[]},
        {"id":"s2","name":"Demo","tabs":[{"name":"Tests","terminals":[
            {"app":"omp","status":"idle","terminal":"t2"},
            {"app":"Claude","status":"blocked","terminal":"t3"},
            {"app":"Codex","status":"working","terminal":"--bad"},
            {"terminal":"t4"}]}]}]})
    assert [s[2] for s in spaces]==["s2","s0"]
    assert [r[3] for r in spaces[0][3]]==["t3","t2"]
    assert spaces[0][3][0][2]=="Waiting for you"
    focus=env["focus_herdr"]
    original=focus.__globals__["run"]
    calls=[]
    wid="0abcdef0123456789abcdef012345678"
    def fake_run(argv,timeout=4):
        calls.append(argv)
        if argv[1]=="ls":
            return b'{"spaces":[{"id":"s2","tabs":[{"terminals":[{"terminal":"t3"}]}]}]}'
        return json.dumps([{"app_id":"herdr-app","id":wid}]).encode()
    try:
        focus.__globals__["run"]=fake_run
        focus("herdr-app","herdr-app","t3",verify=lambda _:None)
        assert [c for c in calls if c[1] in ("do","msg")]==[["herdr-app","do","agent.focus","--terminal","t3"],
                            ["umbriel","msg","window-focus",wid]]
        focus("herdr-app","herdr-app","s2",True,verify=lambda _:None)
        assert calls[-3]==["herdr-app","do","space.select","--id","s2"]
        rejected(lambda:focus("herdr-app","unavailable","t3",verify=lambda _:None))
        assert calls[-1]==["umbriel","windows","--json"]
    finally:
        focus.__globals__["run"]=original
    # Never infer a project association from a fuzzy search result or the first live group.
    config = root/"config.toml"
    config.write_text('[[launcher.projects]]\nname="Atlas"\npath="/srv/Atlas"\n'
                      'workspace="Atlas desk"\ncommand=["/usr/bin/foot","--title","private"]\n'
                      'apps=[["code","."]]\n[[launcher.projects]]\nname="Plain"\ncommand=["foot"]\n')
    catalog, conflicts = env["space_catalog"]()
    assert not conflicts and set(catalog)=={"Demo","Atlas desk"}
    assert catalog["Atlas desk"][:3] == ("Atlas","/srv/Atlas",("foot","code"))
    rejected(lambda:add("Demo2",tmp,["arbitrary"]))
    rejected(lambda:env["open_project"]("demo",catalog["Demo"]))
    config.write_text(config.read_text().replace('workspace="Atlas desk"','workspace="Demo"'))
    assert env["space_catalog"]() == ({},{"Demo"})
    config.write_text(config.read_text().replace('workspace="Demo"','workspace="Atlas"'))
    rejected(lambda:add("Atlas",tmp,["Editor"]))
    config.write_text(config.read_text().replace('workspace="Atlas"','workspace="Atlas desk"'))
    demo=catalog["Demo"]
    get_context,set_context=env["get_context"],env["set_context"]
    ctx=set_context("Demo",demo,{},note="Review changes")
    assert get_context("Demo",demo)==ctx
    assert (state/env["CONTEXTS"]).stat().st_mode & 0o777==0o600
    assert not get_context("Atlas desk",catalog["Atlas desk"])
    assert not get_context("Demo",("Demo","/different",demo[2]))
    rejected(lambda:set_context("Demo",demo,{},note="Stale write"))
    rejected(lambda:set_context("Demo",demo,ctx,note="x"*361))
    rejected(lambda:set_context("Demo",demo,ctx,note="x\ny"))
    git=root/".git"
    git.mkdir()
    (git/"HEAD").write_text("ref: refs/heads/work/desk\n")
    assert env["project_branch"](tmp)=="work/desk"
    (git/"HEAD").unlink()
    (git/"HEAD").symlink_to(path)
    assert env["project_branch"](tmp) is None
    local=env["local_groups"]
    term={"app":"Tool","name":"Review","terminal":"t3","status":"working"}
    data={"id":"project1","folder":tmp,"name":"Other","tabs":[{"terminals":[term]}]}
    other={"id":"project2","folder":"/wrong","name":"Demo"}
    groups=local({"spaces":[data,other,{**data,"machine":"remote","id":"server"}]})
    assert len(groups)==2
    link=env["linked_group"]
    first=groups[0][0]
    assert link(groups,"Demo",tmp,None,catalog)[0]==first
    assert not link(groups[1:],"Demo",tmp,None,catalog)
    assert not link(groups,"Demo",tmp,None,{**catalog,"Duplicate":demo})
    assert not link(groups,"Demo",tmp,"off",catalog)
    assert link(groups,"Demo",tmp,groups[1][0],catalog)==groups[1]
    assert not link(groups,"Demo",tmp,["project1","renamed",tmp],catalog)
    assert not link(groups+[groups[0]],"Demo",tmp,None,catalog)
    rejected(lambda:local({"spaces":[data,data]}))
    assert link(local({"spaces":[{**other,"folder":""}]}),"Demo",tmp,None,catalog)
    # Separate complete canonical paths, never prefixes or missing directories.
    base = root/"p"
    base.mkdir()
    folder = base/"app"
    alias = base/"alias"
    alt = base/"app-alt"
    repo = base/"repo"
    import subprocess
    git_env = dict(HOME=tmp, PATH="/usr/bin:/bin", GIT_CONFIG_NOSYSTEM="1",
                   GIT_CONFIG_GLOBAL=os.devnull, GIT_TERMINAL_PROMPT="0")
    def git_cmd(*args):
        subprocess.run(["git","-c","core.hooksPath=/dev/null","-c","core.fsmonitor=false",*args],
                       env=git_env, cwd=base, capture_output=True, check=True, timeout=5)
    git_cmd("init","-q","--template=",str(repo))
    git_cmd("-C",str(repo),"worktree","add","--orphan","-b","one",str(folder))
    git_cmd("-C",str(repo),"worktree","add","--orphan","-b","two",str(alt))
    sentinel = base/"executed"
    bad_hook = base/"monitor"
    bad_hook.write_text('#!/bin/sh\ntouch "' + str(sentinel) + '"\n')
    bad_hook.chmod(0o700)
    git_cmd("-C",str(repo),"config","core.fsmonitor",str(bad_hook))
    alias.symlink_to(folder, target_is_directory=True)
    (folder/"nested").mkdir()
    assert env["project_branch"](folder)=="one"
    assert env["project_branch"](alias)=="one"
    assert env["project_branch"](alt)=="two"
    assert not sentinel.exists()
    cat={"Demo":("Demo",str(folder)), "Other":("Other",str(alt))}
    def make_groups(*dirs):
        return local({"spaces":[{**data,"id":f"s{i}","name":"Demo","folder":str(d)}
                                for i,d in enumerate(dirs)]})
    group=link(make_groups(alt,alias),"Demo",str(folder),None,cat)
    assert group and group[0][0]=="s1"
    for dirs in [(alt,), (folder/"nested",), (folder,alias), (base/"unmounted",), ("","")]:
        assert link(make_groups(*dirs),"Demo",str(folder),None,cat) is None
    assert not link(make_groups(""),"Demo",str(base/"unmounted"),None,cat)
    assert not link(make_groups(folder),"Demo",str(folder),None,{**cat,"Alias":("Alias",str(alias))})
    assert link(make_groups(""),"Demo",str(folder),None,cat)
    # A pointer to another real worktree cannot borrow its HEAD.
    forged = base/"fake"
    forged.mkdir()
    (forged/".git").write_bytes((folder/".git").read_bytes())
    assert env["project_branch"](forged) is None
    import threading
    gate=threading.Event()
    real_reader=env["read_branch"]
    try:
        focus.__globals__["read_branch"]=lambda _:gate.wait(2)
        assert env["project_branch"](folder,timeout=.02) is None
        assert env["project_branch"](folder,timeout=.02) is None
    finally:
        gate.set()
        focus.__globals__["read_branch"]=real_reader
    print("Spaces: two Git worktrees, aliases, nested/similar folders, missing mount, ambiguous groups and timeout: OK")
    ctx=set_context("Demo",demo,ctx,link=first)
    assert get_context("Demo",demo)["note"]=="Review changes"
    glob=focus.__globals__
    orig=glob["agent_snapshot"]
    calls.clear()
    live = {"workspace":"w1", "app_id":"herdr-app", "id":wid, "pid":321, "title":"One"}
    latest = data.copy()
    def mock(argv,timeout=4):
        calls.append(argv)
        if argv[1]=="workspaces":
            return b'[{"id":"w1","name":"Demo","named":true,"focused":true}]'
        if argv[1]=="ls":
            return json.dumps({"spaces":[latest]}).encode()
        return json.dumps([live,{"workspace":"w1","app_id":"wrong","id":"--bad"}]).encode()
    try:
        glob["run"]=mock
        glob["agent_snapshot"]=lambda parse:({},("herdr-app","herdr-app",parse({"spaces":[data]})))
        jump=env["jump_agent"]
        terminal = groups[0][1][0][3:]
        jump("Demo",demo,first,terminal)
        assert [c for c in calls if c[1] in ("do","msg")]==[
            ["herdr-app","do","agent.focus","--terminal","t3"],["umbriel","msg","window-focus",wid]]
        calls.clear()
        rejected(lambda:jump("Demo",demo,first,("t3","Other")))
        for replacement in [
            {**data,"folder":str(alt)}, {**data,"name":"Renamed"}, {**data,"tabs":[]},
            {**data,"tabs":[{"terminals":[{**term,"name":"Changed"}]}]},
            {**data,"tabs":[{"terminals":[{**term,"pane":"new"}]}]},
            {**data,"tabs":[{"terminals":[term,term]}]},
        ]:
            latest = replacement
            rejected(lambda:jump("Demo",demo,first,terminal))
        assert not any(c[1] in ("do","msg") for c in calls)
        # Identical human-readable names are not terminal identities.
        twin={**term, "terminal":"t4"}
        latest={**data,"tabs":[{"terminals":[twin]}]}
        rejected(lambda:jump("Demo",demo,first,terminal))
        assert not any(c[1] in ("do","msg") for c in calls)
        latest={**data,"tabs":[{"terminals":[twin,term]}]}
        jump("Demo",demo,first,terminal)
        assert [c for c in calls if c[1]=="do"]==[["herdr-app","do","agent.focus","--terminal","t3"]]
        calls.clear()
        # Same labels after UI clipping, different full identity.
        def long_agent(last):
            return {**data,"tabs":[{"terminals":[{**term,"name":"x"*52+last}]}]}
        old=local({"spaces":[long_agent("a")]})[0][1][0]
        latest=long_agent("b")
        assert old[1]==local({"spaces":[latest]})[0][1][0][1]
        rejected(lambda:jump("Demo",demo,first,old[3:]))
        calls.clear()
        data["name"]="Renamed"
        rejected(lambda:jump("Demo",demo,first))
        assert not calls
        glob["agent_snapshot"]=lambda parse:(None,None)
        rejected(lambda:jump("Demo",demo,first))
        desktop,offline=env["read_space"]()
        assert offline is None and len(desktop["Demo"][2])==1
        viewed=desktop["Demo"][2][0]
        rejected(lambda:env["jump_window"]("Demo",demo,"w2",viewed))
        for field,new in [("app_id","other"),("pid",999),("title","New"),("workspace","w2")]:
            value=live[field]
            live[field]=new
            rejected(lambda:env["jump_window"]("Demo",demo,"w1",viewed))
            live[field]=value
        assert all("window-focus" not in a for a in calls)
        env["jump_window"]("Demo",demo,"w1",viewed)
        assert calls[-1]==["umbriel","msg","window-focus",wid]
        env["open_project"]("Atlas desk",catalog["Atlas desk"])
        assert calls[-1]==["rustictl","open-space","--expect",catalog["Atlas desk"][3],"--","Atlas desk"]
        assert "private" not in repr(calls[-1])
        old=config.read_text()
        config.write_text(old.replace('"private"', '"changed"'))
        calls.clear()
        rejected(lambda:env["open_project"]("Atlas desk",catalog["Atlas desk"]))
        assert not calls
        config.write_text(old)
        print("Spaces: reused agent and window IDs, duplicate terminals, hidden arguments and stale project rejected: OK")
    finally:
        glob["agent_snapshot"]=orig
        glob["run"]=original
    assert "t3" not in (state/env["CONTEXTS"]).read_text()
    print("Spaces: project isolation, local notes, branch, offline, links and stale focus targets: OK")
    rules = json.loads((here.parent / "config/desktop-profiles.json").read_bytes())
    validate = env["validate_rules"]
    assert validate(rules) == rules
    rejected(lambda: validate(rules + [dict(rules[0], app="MPV")]))
    rejected(lambda: validate([dict(rules[0], app="mpv*")]))
    rejected(lambda: validate([dict(rules[0], awake=False)]))
    rejected(lambda: validate([dict(rules[0], enabled=1)]))
    rejected(lambda: validate([dict(rules[0], command="unsafe")]))
    rejected(lambda: validate([dict(rules[0], app=str(n)) for n in range(65)]))
    store = env["write_rules"]
    calls.clear()
    def mock_profiles(argv):
        calls.append(argv)
        if argv == ["umbriel", "windows", "--json"]:
            return b'[{"app_id":"Demo","title":"ignored"},{"app_id":"Demo"},{"app_id":"*"}]'
        assert argv == ["rustictl", "reload-profiles"]
        return b""
    try:
        store.__globals__["run"] = mock_profiles
        assert env["window_ids"]() == ["Demo"]
        assert "applied" in store([], rules)
        rejected(lambda: store([], []))
        assert load(env["PROFILES"]) == rules
        assert (state / env["PROFILES"]).stat().st_mode & 0o777 == 0o600
        assert calls == [["umbriel","windows","--json"], ["rustictl","reload-profiles"]]
    finally:
        store.__globals__["run"] = original
    print("Desk application profiles, validation, private writes and conflicting edits: OK")
    print("Desk agent groups, priority, invalid targets, focus routing and missing window: OK")
    today=date(2026,1,1)
    assert env['agenda_today']([1,[["Team",[["2026-01-01","2026-01-02","Review"],
                              ["2025-12-31","2026-01-01","Yesterday"]]]]],today)==[("All day","Review")]
    save("desk-snippets.json",[["Signature","Example"]])
    save("desk-tasks.json",["Example"])
    print("Desk storage, permissions, snooze, shortcuts, tasks, calendar and projects: OK")
    key = env["TASKS"]
    def cli(*args, success=True):
        result = subprocess.run([sys.executable, "-I", here/"rusti-desk", *args], timeout=6,
                                env={k:os.environ[k] for k in ("PATH","HOME","XDG_STATE_HOME","RUSTI_CONFIG_DIR")},
                                capture_output=True, text=True)
        assert result.returncode == 0 if success else result.returncode in (1, 2), result.stderr
        assert "Traceback" not in result.stderr
        return result.stdout if success else result.stderr
    note = root/"a note $(false).md"
    note.write_text("Test note 712\n")
    folder = root/"Folder with spaces"
    folder.mkdir()
    title = 'Review "plan" $(touch unexpected) & wait'
    args = ("--add-task", title, "--project", "North", "--folder", str(folder), "--context", str(note))
    cli(*args)
    tasks = load(key)
    assert tasks[0] == "Example" and tasks[1]["title"] == title
    assert (state/key).stat().st_mode & 0o777 == 0o600
    assert "already exists" in cli("--add-task", " example ", success=False)
    assert "already exists" in cli("--add-task", title.upper(), "--project", "north", success=False)
    with env["locked"]():
        assert "busy" in cli("--add-task", "Locked", success=False)
        assert "busy" in cli("--list-tasks", success=False)
    for options in [("--folder", "."), ("--folder", str(note)), ("--context", "relative"),
                    ("--context", str(root/"missing")), ("--context", str(state/"link"))]:
        cli("--add-task", "Invalid", *options, success=False)
    assert load(key) == tasks
    cli("--add-task", title, "--project", "South")
    cli("--add-task", "Another", "--project", "NORTH")
    assert "Test note 712" not in cli("--list-tasks")
    listed = json.loads(cli("--list-tasks", "--json"))
    assert [t["project"] for t in listed] == ["North", "NORTH", "South", ""]
    assert listed[-1]["title"] == "Example" and listed[0] == tasks[1]
    token = env["fingerprint"](tasks[1])
    assert env["current_task"](token) == listed[0]
    save(key, ["Example", dict(tasks[1], folder=str(root))])
    rejected(lambda:env["current_task"](token))
    save(key, tasks)
    command = root/"desk-task-agent.json"
    command.write_text('["./from-project"]')
    command.chmod(0o600)
    rejected(env["task_agent"])
    agent = root/"test-agent.py"
    agent.write_text("""import json, sys, pathlib
data=json.loads(sys.stdin.read().split('\\n',1)[1])
assert 'note' in data and len(sys.argv)==1
print('briefing\\033]0;title\\007\\nready')
""")
    command.write_text(json.dumps([sys.executable, "-I", str(agent)]))
    text = env["task_reply"](env["task_agent"](), listed[0], env["task_note"](listed[0]), [])
    assert text == "briefing]0;title\nready"
    assert not (folder/"unexpected").exists()
    print("Tasks: headless CLI, old rows, grouping, permissions, lock, stale targets and safe text: OK")
    if '--gtk' in sys.argv:
        assert os.environ.get('WLR_BACKENDS')=='headless' and 'RUSTI_CONTROL_SOCKET' in os.environ
        app=env["Desk"]()
        assert app.register(None)
        app.activate()
        for name in app.pages:
            app.go(name)
            assert not app.note.get_label(),(name,app.note.get_label())
            assert app.body.get_first_child()
            for _ in range(16):
                env["GLib"].MainContext.default().iteration(False)
        # No authorization request or real system selection in this test.
        info = {"running": {"name": "1-A", "rustid": "a"*64},
                "selected": "1-B", "previous": "1-A", "warning": None,
                "builds": {"1-A": {"rustid": "a"*64}, "1-B": {"rustid": "b"*64}}}
        app.version_info=lambda:info
        def descendants(widget):
            yield widget
            child=widget.get_first_child()
            while child is not None:
                yield from descendants(child)
                child=child.get_next_sibling()
        def navigate(argument, page):
            # Test the executable too. Calling the handler directly misses
            # arguments dropped between the process and Gio.Application.
            with subprocess.Popen([sys.executable, "-I", here/"rusti-desk", argument]) as remote:
                end = time.monotonic() + 5
                while remote.poll() is None and time.monotonic() < end:
                    env["GLib"].MainContext.default().iteration(False)
                    time.sleep(.005)
                if remote.poll() is None:
                    remote.terminate()
                assert remote.wait(timeout=2) == 0 and app.page == page, (argument, app.page)
        def widget(kind, check):
            return next(w for w in descendants(app.body) if isinstance(w, kind) and check(w))
        Gtk = env["Gtk"]
        inbox=state/env["INBOX"]
        previous_inbox=inbox.read_bytes()
        inbox.write_text("invalid")
        app.go("Today")
        assert widget(Gtk.Label, lambda w: "Reminder inbox unavailable" in w.get_text())
        assert widget(Gtk.Label, lambda w: "Today's agenda" in w.get_text())
        assert inbox.read_text()=="invalid"
        inbox.write_bytes(previous_inbox)
        # A failed poll must invalidate stale actions and schedule exactly one
        # retry on the same page. Exercise the real asynchronous task handler.
        original_path=os.environ["PATH"]
        fake=root/"rustictl"
        marker=root/"first-poll"
        fake.write_text(f"""#!/usr/bin/python3 -I
from pathlib import Path
m=Path({str(marker)!r})
if not m.exists():
    m.touch()
    raise SystemExit(1)
print('{{"agents":{{"blocked":3,"error":0,"finished":0,"working":0,"idle":0}}}}')
""")
        fake.chmod(0o700)
        try:
            os.environ["PATH"]=f"{root}:{original_path}"
            app.go("Agents")
            for expected in ("Retrying", "3 waiting"):
                end=time.monotonic()+8
                while time.monotonic()<end:
                    env["GLib"].MainContext.default().iteration(False)
                    if any(isinstance(w,Gtk.Label) and expected in w.get_text() for w in descendants(app.body)):
                        break
                    time.sleep(.005)
                else:
                    raise AssertionError("Missing agent status: "+expected)
            assert not app.note.get_label()
            print("Agents: retry and recovery after rustictl failure: OK")
        finally:
            os.environ["PATH"]=original_path
        app.task=lambda worker, accept:accept(worker())
        navigate("--tasks", "Tasks")
        assert widget(Gtk.Label, lambda w: w.get_text() == "North  ·  1")
        widget(Gtk.Expander, lambda w: True).set_expanded(True)
        controls = [w for w in descendants(app.body) if isinstance(w, Gtk.Entry)]
        Gdk = env["Gdk"]
        controls[0].set_text("Draft")
        controls[0].grab_focus()
        assert not app.key(None, Gdk.KEY_F6, 0, Gdk.ModifierType.CONTROL_MASK)
        assert app.key(None, Gdk.KEY_F6, 0, 0) and app.win.get_focus() == app.nav["Tasks"]
        assert app.key(None, Gdk.KEY_F6, 0, Gdk.ModifierType.SHIFT_MASK)
        assert app.win.get_focus().is_ancestor(controls[0]) and controls[0].get_text() == "Draft"
        assert app.key(None, Gdk.KEY_F6, 0, 0)
        app.go("Shortcuts")
        assert app.key(None, Gdk.KEY_F6, 0, 0)
        assert app.win.get_focus() == app.refresh_button
        app.go("Tasks")
        widget(Gtk.Expander, lambda w: True).set_expanded(True)
        controls = [w for w in descendants(app.body) if isinstance(w, Gtk.Entry)]
        print("Desk: F6 restores draft focus, ignores modifiers and drops stale targets OK")
        for field, value in zip(controls, ("From Desk","West",str(folder),str(note)), strict=True):
            field.set_text(value)
        controls[0].emit("activate")
        assert load(key)[-1]["project"] == "West"
        widget(Gtk.Button, lambda w: w.get_label() == "Done").emit("clicked")
        assert load(key) == ["Example", dict(tasks[1], title="From Desk", project="West")]
        def open_button():
            return widget(Gtk.Button, lambda w: str(note) in (w.get_tooltip_text() or ""))
        selected = open_button()
        save(key, tasks)
        selected.emit("clicked")
        assert "changed" in app.note.get_label() and not app.task_windows
        app.go("Today")
        note.rename(root/"moved.md")
        open_button().emit("clicked")
        assert "context file" in app.note.get_label() and not app.task_windows
        (root/"moved.md").rename(note)
        calls = []
        class Window:
            def wait(self):
                return 0
        original_popen = subprocess.Popen
        try:
            subprocess.Popen = lambda *a, **kw: calls.append((a, kw)) or Window()
            open_button().emit("clicked")
            app.go("Tasks")
            open_button().emit("clicked")
        finally:
            subprocess.Popen = original_popen
        assert len(calls) == 1 and calls[0][1]["cwd"] == folder
        argv = calls[0][0][0]
        assert argv[-2:] == ["--task-session", token] and title not in argv and str(note) not in argv
        assert load(key) == tasks
        print("Tasks: GTK add, explicit Done, changed row, missing note and double activation: OK")
        class Request:
            def __init__(self, value):
                self.value = value
            def get_arguments(self):
                return ["rusti-desk", "--space=" + self.value]
        def field():
            return next(w for w in descendants(app.body) if isinstance(w,env["Gtk"].Entry))
        navigate("--space=Demo", "Spaces")
        assert field().get_text()=="Review changes"
        field().set_text("Draft")
        app.do_command_line(Request("Atlas desk"))
        assert app.space_key=="Atlas desk" and not field().get_text()
        app.do_command_line(Request("Demo"))
        assert field().get_text()=="Draft" and get_context("Demo",demo)["note"]=="Review changes"
        field().emit("activate")
        assert get_context("Demo",demo)["note"]=="Draft"
        app.do_command_line(Request("Gone"))
        assert not any(isinstance(w,env["Gtk"].Entry) for w in descendants(app.body))
        print("Spaces: GTK direct navigation, stale names and per-project drafts: OK")
        # Render the real agent rows, including their accessible descriptions,
        # and run a second poll without contacting a live agent or desktop.
        def agent_rows(count, linked):
            ticks, descriptions = [], []
            group = ["g1","Demo",""]
            rows = [(1, f"Agent {i}", "working", str(i), "rev") for i in range(count)]
            desktop = {"Demo": ("w1", True, [("win","Editor","id")])}
            queue = SimpleNamespace(idle_add=lambda fn:fn(),
                                    timeout_add_seconds=lambda dt,fn:ticks.append((dt,fn)))
            def describe(button, title):
                if button.get_label()=="Open":
                    descriptions.append(title)
                return env["describe"](button, title)
            app.space_key = "Demo"
            with patch.dict(glob, GLib=queue, describe=describe,
                            get_context=lambda *_:{"link":group if linked else None},
                            read_space=lambda:(desktop,[(group,rows)])):
                app.go("Spaces")
                delay, tick = ticks.pop()
                assert delay==4
                tick()
                buttons = [w.get_label() for w in descendants(app.body) if isinstance(w,Gtk.Button)]
                assert descriptions==[r[1] for r in rows] and buttons.count("Open")==count
                assert "Apply" in buttons and "Focus" in buttons and len(ticks)==1
        for linked in (False,True):
            for count in range(3):
                agent_rows(count,linked)
        print("Spaces: zero, one and two agents, automatic/linked, descriptions and refresh: OK")

        def version_labels():
            app.go("Versions")
            assert not app.note.get_label(), app.note.get_label()
            return [w.get_label() for w in descendants(app.body) if isinstance(w,env["Gtk"].Label)]
        labels=version_labels()
        assert "Running now" in labels and "Next start" in labels and "Roll back…" in labels
        assert "Build  " + "a"*12 in labels and "Build  " + "b"*12 in labels
        info["builds"]["1-A"]={"error":"checksum mismatch"}
        labels=version_labels()
        assert "Roll back…" not in labels and "Unavailable · integrity check failed" in labels
        # Exercise both deep links and the actual confirmation path with synthetic data.
        globals_ = env["recovery_cli"].__globals__
        saved = {"id":"a"*64, "time":1700000000000, "kind":"manual", "values":{"bar.width":36}}
        latest = dict(saved, id="c"*64, kind="auto", time=1700000001000, values={"bar.width":42})
        calls = []
        def recovery(*args):
            calls.append(args)
            if args[0] in ("clear", "forget"):
                return {"removed":1}
            return {"entries":[latest, saved], "current":{"bar.width":42}, "revision":"b"*64,
                    "limit":32, "automatic":True, "history_revision":"d"*64, "manual_limit":30}
        globals_["recovery_cli"] = recovery
        def wait_until(check):
            end = time.monotonic() + 4
            while time.monotonic() < end:
                env["GLib"].MainContext.default().iteration(False)
                if check():
                    return
                time.sleep(.005)
            raise AssertionError("Recovery page did not update")
        navigate("--sessions", "Recovery")
        assert app.recovery_view == "sessions"
        navigate("--recovery", "Recovery")
        wait_until(lambda: any(isinstance(w, Gtk.Button) and w.get_label() == "Restore…"
                               for w in descendants(app.body)))
        assert widget(Gtk.DropDown, lambda w: w.get_selected() == 1) is not None
        button = widget(Gtk.Button, lambda w: w.get_label() == "Restore…")
        button.emit("clicked")
        wait_until(lambda: len(app.win.get_toplevels()) > 1)
        dialog = next(w for w in app.win.get_toplevels() if w.get_transient_for() == app.win)
        assert not any(args[0]=="restore" for args in calls)
        cancel = next(w for w in descendants(dialog) if isinstance(w,Gtk.Button) and w.get_label()=="Cancel")
        cancel.emit("clicked")
        wait_until(lambda: not dialog.get_visible())
        assert not any(args[0]=="restore" for args in calls)
        widget(Gtk.Button, lambda w:w.get_label()=="Back up now").emit("clicked")
        wait_until(lambda: not app.recovery_pending and ("save",) in calls)
        print("Recovery: two deep links, restore dialog, cancellation and manual backup OK")
        def click_dialog(button_name, choice, double=False):
            button = widget(Gtk.Button, lambda w: w.get_label() == button_name)
            button.emit("clicked")
            if double:
                button.emit("clicked")
            def dialogs():
                return [w for w in app.win.get_toplevels()
                        if w.get_transient_for() == app.win and w.get_visible()]
            wait_until(dialogs)
            assert len(dialogs()) == 1
            dialog = dialogs()[0]
            target = next(w for w in descendants(dialog) if isinstance(w, Gtk.Button)
                          and w.get_label() == choice)
            target.emit("clicked")
            wait_until(lambda: not dialog.get_visible() and not app.recovery_pending)
        click_dialog("Clear history…", "Cancel")
        assert not any(c[0] == "clear" for c in calls)
        click_dialog("Clear history…", "Keep manual")
        assert ("clear", "--expect-history", "d"*64) in calls
        click_dialog("Clear history…", "Delete all")
        assert ("clear", "--include-manual", "--expect-history", "d"*64) in calls
        click_dialog("Delete backup…", "Delete")
        assert ("forget", "--snapshot", saved["id"], "--expect-history", "d"*64) in calls
        print("Recovery: cancel, keep manual, delete all and delete one OK")

        launches = []
        sample = {"time":1700000000000, "spaces":[{"name":"Atlas"}]}
        def dispatch(row, space, plan, before_request):
            before_request()
            launches.append((row, space, plan))
            return "Workspace opened."
        globals_.update(session_history=lambda: [sample], inspect_session=lambda row: [(1,"Atlas",())],
                        resume_space=dispatch)
        # Allow async page loading and the real GTK dialog. Only the launch is synthetic.
        del app.task
        navigate("--sessions", "Recovery")
        def reviewed():
            return any(isinstance(w, Gtk.Button) and w.get_label()=="Review…"
                       for w in descendants(app.body))
        wait_until(reviewed)
        click_dialog("Review…", "Resume", double=True)
        wait_until(reviewed)
        widget(Gtk.Button, lambda w: w.get_label()=="Review…").emit("clicked")
        assert len(launches) == 1 and "already requested" in app.note.get_label()
        print("Recovery: double activation and repeat while the app opens made one request OK")
        app.win.close()
        print("Desk: all GTK views, running and selected builds, blocked rollback: OK")
