#!/usr/bin/env python3
"""Exercise Ink on two isolated Sway headless outputs. Requires sway, swaymsg,
dbus-daemon, notify-send and release binaries. No host sockets are inherited.
"""
import json
import os
import re
import runpy
import shutil
import socket
import subprocess as sp
import tempfile
import time
from pathlib import Path

root = Path(__file__).resolve().parents[1]
VirtualPointer = runpy.run_path(str(root / 'scripts/check-geometry-motion.py'))['VirtualPointer']
if not __debug__:
    raise RuntimeError("Run without -O")
for dependency in ("sway", "swaymsg", "dbus-daemon", "notify-send"):
    if not shutil.which(dependency):
        raise SystemExit(f"Docking test requires {dependency} on PATH.")


def inspect_layers(log, expected, calendar):
    names, layers, sizes = {}, {}, {}
    assert not re.search(r'CRITICAL|panicked|Gdk-ERROR', log)
    for line in log.splitlines():
        if match := re.search(r'wl_output#(\d+)\.name\("HEADLESS-(\d+)"', line):
            names[match[1]] = int(match[2])
        if match := re.search(r'get_layer_surface.*?surface_v1#(\d+), .*?wl_output#(\d+), \d+, "(rusti-[^"]+)"', line):
            layers[match[1]] = match[2], match[3]
            assert match[3] != "rusti-notification", "unexpected banner"
        if match := re.search(r'layer_surface_v1#(\d+)\.set_size\((\d+),', line):
            sizes[match[1]] = int(match[2])
        if match := re.search(r'layer_surface_v1#(\d+)\.destroy', line):
            layers.pop(match[1], None)
            sizes.pop(match[1], None)
    bars = sorted((names[out], sizes[key]) for key, (out, kind) in layers.items() if kind == 'rusti-bar')
    assert bars == [(n, 36) for n in expected], bars
    for kind in ('rusti-popup', 'rusti-popup-backdrop'):
        hosts = [names[out] for out, layer in layers.values() if layer == kind]
        assert hosts == ([] if calendar is None else [calendar]), (kind, hosts, calendar)


with tempfile.TemporaryDirectory(prefix='dock-') as tmp:
    t = Path(tmp)
    bus = 'unix:path=' + tmp + '/bus'
    env = dict(HOME=tmp, XDG_RUNTIME_DIR=tmp, XDG_CONFIG_HOME=tmp, PATH='/usr/bin',
               WLR_BACKENDS='headless', WLR_RENDERER='pixman', WLR_HEADLESS_OUTPUTS='1',
               GDK_BACKEND='wayland', GTK_A11Y='none', RUSTI_RENDERER='cairo',
               RUSTI_CONTROL_SOCKET=tmp+'/ctl', DBUS_SESSION_BUS_ADDRESS=bus,
               DBUS_SYSTEM_BUS_ADDRESS=bus, LANG='C.UTF-8')
    children = []

    def run(*args):
        return sp.check_output(args, env=env, timeout=6, text=True)

    def start(*args):
        with (t / (Path(args[0]).name + '.log')).open('w') as log:
            children.append(sp.Popen(args, env=env, stdout=sp.DEVNULL, stderr=log))
        time.sleep(.45)
        assert children[-1].poll() is None, args[0]

    def ctl(*args):
        return run(root / 'target/release/rustictl', *args)

    def check(expected, calendar=None, command=None):
        if command:
            assert all(item['success'] for item in json.loads(run(swaymsg, '-r', command)))
        time.sleep(.5)
        status = dict(row.split(': ', 1) for row in ctl('status').splitlines())
        assert sorted(status['outputs'].split(', ')) == ['HEADLESS-'+str(n) for n in expected], status
        assert status['notification count'] == status['notification unread'] == '29', status
        assert status['notification toasts'] == '0' and status['last error'] == 'none', status
        inspect_layers((t / 'rustid.log').read_text(), expected, calendar)
        print(command or 'clock', expected, calendar, 'OK')

    swaymsg = shutil.which('swaymsg')
    ipc = socket.socket(socket.AF_UNIX)
    try:
        (t/'conf').write_text('output * mode 1280x800\nseat seat0 fallback true\n')
        (t/'bus.conf').write_text(f'<busconfig><type>session</type><listen>{bus}</listen>'
            '<auth>EXTERNAL</auth><policy context="default"><allow send_destination="*"/>'
            '<allow receive_sender="*"/><allow own="*"/></policy></busconfig>')
        start('dbus-daemon', '--nofork', '--config-file='+tmp+'/bus.conf')
        start(shutil.which('sway'), '-c', tmp+'/conf')
        env.update(SWAYSOCK=str(next(t.glob('sway-ipc*.sock'))), WAYLAND_DISPLAY=next(t.glob('wayland-?')).name)
        ptr = VirtualPointer(t, env['WAYLAND_DISPLAY'], children[-1].pid, 1280, 800)
        shutil.copytree(root/'config', t/'rusti')
        cfg = t/'rusti/config.toml'
        cfg.write_text(cfg.read_text().replace('profile = "custom"', 'profile = "ink"'))
        shutil.copyfile(root/'config/ink-evolution.css', t/'rusti/style.css')
        # Feed only synthetic window IDs to the private Sway seat.
        env["UMBRIEL_SOCKET"] = tmp + "/umbriel.sock"
        ipc.bind(env["UMBRIEL_SOCKET"])
        ipc.listen()
        ipc.settimeout(4)
        env['WAYLAND_DEBUG'] = 'client'
        start(root/'target/release/rustid')
        del env['WAYLAND_DEBUG']
        time.sleep(.6)
        ctl('toggle', 'dnd')
        time.sleep(.25)
        for i in range(29):
            run('notify-send', 'Dock test '+str(i))
        ctl('toggle', 'dnd')
        check([1])
        ptr.click(22, 28)
        check([1], 1)
        check([1, 2], 1, 'create_output')
        check([2], None, 'output HEADLESS-1 disable')
        ptr.click(22, 28)
        check([2], 2)
        check([1, 2], 2, 'output HEADLESS-1 enable')
        check([1], None, 'output HEADLESS-2 disable')
        check([1, 2], None, 'output HEADLESS-2 enable')
        ptr.width = 2560
        ptr.click(1302, 28)
        check([1, 2], 2)
        check([2], 2, 'output HEADLESS-1 disable')
        check([1, 2], 2, 'output HEADLESS-1 enable')
        check([1], None, 'output HEADLESS-2 disable')
        ptr.width = 1280
        ptr.click(22, 28)
        check([1], 1)
        ptr.click(900, 600)
        check([1, 2], None, 'output HEADLESS-2 enable')
        ptr.width = 2560
        cfg.write_text(re.sub(r'^pinned = .*$', 'pinned = []', cfg.read_text(), flags=re.M)
                       .replace('start = ["clock",', 'start = ["widget:probe", "clock",')
                       + '\n[widgets.probe]\n')
        ctl('reload')
        ctl('widget', 'set', 'probe', '{"text":"42","panel":{"title":"Probe"}}')
        with ipc.accept()[0] as stream:
            stream.settimeout(3)
            with stream.makefile('rb') as reader:
                assert json.loads(reader.readline())['cmd'] == 'subscribe'
            rows = [dict(id=str(n)*32, title=f"Test {n}", app_id="probe") for n in (1, 2)]
            stream.sendall((json.dumps(dict(event="windows", data=rows))+"\n").encode())
            time.sleep(.6)
            for button in (273, 272):
                ptr.click(22, 20)
                check([1, 2], 1)
                before = (t / 'rustid.log').read_text().count('.get_popup(')
                ptr.click(1302, 400, button=button)
                check([1, 2])
                assert (t / 'rustid.log').read_text().count('.get_popup(') > before, button
                ptr.click(2000, 500)
                time.sleep(.4)
            print("Widget on A closed by dock menu and window picker on B OK")
        ptr.close()
        ctl('quit')
        assert children[-1].wait(timeout=4) == 0
    finally:
        ipc.close()
        for child in reversed(children):
            if child.poll() is None:
                child.terminate()
            child.wait(timeout=4)
