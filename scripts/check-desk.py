#!/usr/bin/python3 -I
"""Exercise the desk on synthetic data only. --gtk requires a private test display."""
import sys
import os
import runpy
import tempfile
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
    assert len(load(env['PROJECTS']))==1
    assert (state/env['PROJECTS']).stat().st_mode&0o777==0o600
    (state/"link").symlink_to(path)
    rejected(lambda:read(state/"link"))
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
    env["options"](quick=["Agents","Projects"])
    env["options"](city="")
    assert load(env["OPTIONS"],{})["quick"]==["Agents","Projects"]
    today=date(2026,1,1)
    assert env['agenda_today']([1,[["Team",[["2026-01-01","2026-01-02","Review"],
                              ["2025-12-31","2026-01-01","Yesterday"]]]]],today)==[("All day","Review")]
    save("desk-snippets.json",[["Signature","Example"]])
    save("desk-tasks.json",["Example"])
    print("Desk storage, permissions, snooze, shortcuts, tasks, calendar and projects: OK")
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
        app.win.close()
        print("Desk: all six GTK views built on a private display")
