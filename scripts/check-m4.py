#!/usr/bin/env python3
"""Exercise the M4 features without using a login session, real audio or either host bus."""
import io
import json
import os
from pathlib import Path
import re
import shutil
import signal
import socket
import subprocess as sp
import tempfile
import time
import tomllib

from PIL import Image

ROOT = Path(__file__).resolve().parents[1]
BIN = ROOT / 'target/release'


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def until(check, label, seconds=6):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        value = check()
        if value:
            return value
        time.sleep(0.08)
    raise RuntimeError('timeout: ' + label)


def stop(child):
    if child.poll() is None:
        child.terminate()
        try:
            child.wait(timeout=3)
        except sp.TimeoutExpired:
            child.kill()
            child.wait(timeout=3)


def idle_check(pid):
    proc = Path('/proc') / str(pid)
    def ticks():
        fields = (proc / 'stat').read_text().rsplit(')', 1)[1].split()
        return int(fields[11]) + int(fields[12])

    start = time.monotonic()
    initial = ticks()
    time.sleep(60)
    cpu = 100 * (ticks() - initial) / os.sysconf('SC_CLK_TCK') / (time.monotonic() - start)
    mem = {k: int(v) for k, v in re.findall(r'^(Rss|Pss):\s+(\d+)', (proc / 'smaps_rollup').read_text(), re.M)}
    require('nvidia' not in (proc / 'maps').read_text().lower(), 'NVIDIA mapping')
    print(f"Private 60 s idle: RSS={mem['Rss']/1024:.2f} MiB PSS={mem['Pss']/1024:.2f} MiB CPU={cpu:.4f}% NVIDIA maps=0")
    require(cpu < 0.2 and mem['Rss'] < 120 * 1024, 'idle budget exceeded')


def test(work, children):
    require(re.fullmatch(r'[/a-zA-Z0-9._-]+', str(work)) and len(str(work)) < 78, 'unsafe or long TMPDIR')
    source = ROOT / 'config'
    plain = (source / 'config.toml').read_text()
    require(not tomllib.loads(plain).get('widgets'), 'remove local widget definitions before testing')
    dev_text = (source / 'dev-umbriel.toml').read_text()
    dev_config = tomllib.loads(dev_text)
    require(dev_config['general']['autostart'] == [] and 'include' not in dev_config,
            'refusing dev config with autostart or includes')
    for subdir in ['bin', 'cache', 'state', 'home', 'config', 'runtime', 'data']:
        (work / subdir).mkdir(mode=0o700)
    rt = work / 'runtime'
    config = work / 'config' / 'rusti'
    config.mkdir()
    node = next((p for p in Path('/dev/dri').glob('renderD*')
                 if (Path('/sys/class/drm') / p.name / 'device/vendor').read_text().strip() != '0x10de'), None)
    require(node, 'no non-NVIDIA render node')
    bus = f'unix:path={rt}/bus'
    env = dict(PATH=f'{work}/bin:{BIN}:/usr/bin', HOME=str(work/'home'), TMPDIR=str(work),
               LANG='C.UTF-8', XDG_RUNTIME_DIR=str(rt), XDG_DATA_HOME=str(work/'data'),
               XDG_CACHE_HOME=str(work/'cache'), XDG_STATE_HOME=str(work/'state'),
               XDG_CONFIG_HOME=str(work/'config'), RUSTI_CONFIG_DIR=str(config),
               RUSTI_CONTROL_SOCKET=str(rt/'ctl'), RUSTI_RENDERER='cairo', GTK_A11Y='none',
               NO_AT_BRIDGE='1', GDK_BACKEND='wayland', WLR_BACKENDS='headless',
               WLR_LIBINPUT_NO_DEVICES='1', WLR_RENDER_DRM_DEVICE=str(node),
               DBUS_SESSION_BUS_ADDRESS=bus, DBUS_SYSTEM_BUS_ADDRESS=bus)

    def run(*args, success=True):
        p = sp.run(args, cwd=work, env=env, capture_output=True, timeout=5)
        require((p.returncode == 0) == success, f'{args[0]}: {p.returncode}: {p.stderr[:320]!r}')
        return p.stdout

    def start(name, *args):
        with (work / (name + '.log')).open('wb') as log:
            child = sp.Popen(args, cwd=work, env=env, stdin=sp.DEVNULL, stdout=log, stderr=log)
        children.append(child)
        return child

    def ctl(*args, **kwargs):
        return run(BIN/'rustictl', *args, **kwargs)

    (work/'bus.conf').write_text(f'''<busconfig><type>session</type><listen>{bus}</listen>
        <auth>EXTERNAL</auth><policy context="default"><allow send_destination="*"/>
        <allow receive_sender="*"/><allow own="*"/></policy></busconfig>''')
    start('bus', 'dbus-daemon', '--nofork', '--config-file=bus.conf')
    until((rt/'bus').is_socket, 'private bus')
    fake = work/'bin/pactl'
    fake.write_text('''#!/bin/sh
case "$1" in
subscribe) echo $$ > "$TMPDIR/audio.pid"; exec sleep 300;;
--format=json) echo '[]';;
get-default-sink) echo stub;;
get-source-mute) echo 'Mute: no';;
*) exit 1;;
esac
''')
    fake.chmod(0o700)
    require(shutil.which('pactl', path=env['PATH']) == str(fake), 'audio isolation failed')
    for name in ['theme.toml', 'style.css']:
        shutil.copyfile(source/name, config/name)
    seeded = plain.replace('start = ["clock",', 'start = ["widget:inbox", "widget:feed", "clock",', 1)
    (config/'config.toml').write_text(seeded + '''
[widgets.inbox]
[widgets.feed]
command = ["feed"]
stream = true
''')
    feed = work/'bin/feed'
    feed.write_text('''#!/bin/sh
echo $$ > "$TMPDIR/feed.pid"
echo '{"text":"OK","class":"stream"}'
exec sleep 300
''')
    feed.chmod(0o700)
    with (config/'style.css').open('a') as style:
        style.write('''
.rusti-bar .custom-widget.state-probe { background-color: #ed1687; }
.rusti-bar .custom-widget.state-stream { background-color: #16ed87; }
''')
    dev = work / 'dev-umbriel.toml'
    dev.write_text(dev_text)
    start('umbriel', 'umbriel', '-c', dev)
    sock = until(lambda: next((s for s in rt.glob('umbriel-wayland-*.sock') if s.is_socket()), None), 'private IPC')
    display = sock.stem.removeprefix('umbriel-')
    require((rt/display).is_socket(), 'no private display')
    env.update(UMBRIEL_SOCKET=str(sock), WAYLAND_DISPLAY=display)
    outputs = json.loads(run('umbriel', 'outputs', '--json'))
    require(len(outputs) == 1 and outputs[0]['name'].startswith('HEADLESS-'), 'expected one virtual output')
    daemon = start('rustid', BIN/'rustid')
    until((rt/'ctl').is_socket, 'private rustid socket')
    until(lambda: (work/'feed.pid').is_file() and (work/'audio.pid').is_file(), 'fixture processes')
    feed_proc, audio_proc = [Path('/proc')/str(int((work/(name+'.pid')).read_text())) for name in ('feed','audio')]
    for proc in (feed_proc, audio_proc):
        require(f'XDG_RUNTIME_DIR={rt}'.encode() in (proc/'environ').read_bytes().split(b'\0'), 'non-private helper')

    def geometry(*, initial=False):
        bars = [l for l in json.loads(run('umbriel', 'layers', '--json')) if l['namespace']=='rusti-bar' and l['mapped']]
        if not bars:
            return False
        # GTK can map its initial 200 px surface one frame before the configured size.
        if initial and len(bars) == 1 and bars[0]['w'] == 200 and bars[0]['exclusive_zone'] == 36:
            return False
        require(len(bars) == 1 and bars[0]['w'] == bars[0]['exclusive_zone'] == 36, f'bad bar: {bars}')
        return True

    def rendered(visible):
        raw = run('grim', '-o', outputs[0]['name'], '-')
        img = Image.open(io.BytesIO(raw)).convert('RGB')
        colors = img.crop((0,0,36,img.height)).getcolors(36*img.height)
        counts = {rgb: n for n, rgb in colors or []}
        return (counts.get((237,22,135),0)>20) == visible and counts.get((22,237,135),0)>20

    until(lambda: geometry(initial=True), 'initial 36 px bar')
    until(lambda: rendered(False), 'streamed widget visible')
    payload = json.dumps(dict(text='W'*256, percent=100, icon='mail-unread-symbolic', tooltip='private fixture', **{'class':'probe'}))
    ctl('widget','set','inbox',payload)
    until(lambda: rendered(True), 'pushed widget visible')
    require(geometry(), 'missing bar after widget update')
    # Send directly to the private daemon so the CLI cannot mask protocol errors.
    for message in [dict(data={"text":"bad"}, command=["test"]),
                    dict(data=["bad", "", "", "", None, True]), dict(data={"percent": 101})]:
        request = dict(cmd="widget-set", id="inbox", **message)
        with socket.socket(socket.AF_UNIX) as client:
            client.settimeout(3)
            client.connect(str(rt/'ctl'))
            client.sendall(json.dumps(request).encode() + b'\n')
            with client.makefile('rb') as reply:
                require(json.loads(reply.readline(8192))['status'] == 'err', 'accepted invalid widget wire data')
    ctl('widget','set','unknown',payload,success=False)
    ctl('widget','set','inbox','{"percent":101}',success=False)
    ctl('reload')
    until(lambda: rendered(True), 'preserved push after reload')
    require(int((work/'feed.pid').read_text()) == int(feed_proc.name), 'restarted unchanged stream')
    require(b'private fixture' not in ctl('status','--json'), 'payload leaked through status')
    ctl('widget','set','inbox','{"visible":false}')
    until(lambda: rendered(False), 'hidden widget')
    ctl('theme','export')
    palette = config/'umbriel-colors.toml'
    colors = tomllib.loads(palette.read_text())['colors']
    require(colors['border']['focused'] == '#7aa2f7ff', 'wrong theme')
    (config/'include-test.toml').write_text('[include]\nfiles = ["umbriel-colors.toml"]\n')
    result = json.loads(run('umbriel','config','validate','--json','-c', config/'include-test.toml'))
    require(result['valid'] and not result['diagnostics'], f'bad include: {result}')
    # Validate the opt-in greeter template with the real export. Never run it.
    staged = config / 'umbriel.toml'
    shutil.copyfile(ROOT / 'session/umbriel.toml', staged)
    result = json.loads(run('umbriel', 'config', 'validate', '--json', '-c', staged))
    require(result['valid'] and not result['diagnostics'], f'bad standalone config: {result}')
    print('Standalone config with generated colors: valid, no diagnostics')
    # A dismissal must release the backdrop and logical state immediately.
    # Reopen while the old window may still be animating, then outlive its timer.
    def mapped(namespace):
        return [layer for layer in json.loads(run('umbriel', 'layers', '--json'))
                if layer['mapped'] and layer['namespace'] == namespace]

    for surface, namespace, field in [('control-center', 'rusti-popup', 'control_center_open'),
                                      ('launcher', 'rusti-launcher', 'launcher_mode')]:
        for _ in range(2):
            ctl('toggle', surface)
            until(lambda: mapped(namespace), surface + ' map')
            time.sleep(.25)
            require(len(mapped(namespace)) == 1 and len(mapped('rusti-popup-backdrop')) == 1,
                    surface + ' stale dismissal or duplicate window')
            require(json.loads(ctl('status','--json'))[field], surface + ' did not open')
            ctl('toggle', surface)
            require(not json.loads(ctl('status','--json')).get(field), surface + ' still open')
            until(lambda: not mapped('rusti-popup-backdrop'), 'backdrop dismissal')
        until(lambda: not mapped(namespace), surface + ' unmap')
    ctl('widget','set','inbox','{"text":"3","class":"probe"}')
    until(lambda: rendered(True), 'pushed widget restored before idle')
    require(geometry(), 'missing bar before idle')
    idle_check(daemon.pid)
    require(feed_proc.exists() and audio_proc.exists(), 'fixture died during idle')
    (config/'config.toml').write_text(plain)
    ctl('reload')  # unregister both widgets
    until(lambda: not feed_proc.exists(), 'stream not reaped')
    ctl('widget','set','inbox',payload,success=False)
    require(geometry(), 'missing bar after reload')
    status = json.loads(ctl('status','--json'))
    require(status['last_error'] is None, 'daemon error')
    require('nvidia' not in Path(f'/proc/{daemon.pid}/maps').read_text().lower(), 'NVIDIA mapping')
    print('M4: push, stream, pixels, 36 px bar + zone, raw IPC rejection, reload, hide, stream teardown, theme include: OK')
    require(audio_proc.exists(), 'audio fixture exited prematurely')
    ctl('quit')
    require(daemon.wait(timeout=5) == 0 and not (rt/'ctl').exists(), 'unclean shutdown')
    until(lambda: not audio_proc.exists(), 'audio fixture not reaped')
    require(not re.search('Gtk-WARNING|Gtk-CRITICAL|Gdk-|GLib-|panicked at', (work/'rustid.log').read_text()), 'GTK or runtime diagnostic')


def main():
    def interrupted(*_):
        raise SystemExit('interrupted')
    for sig in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, interrupted)
    with tempfile.TemporaryDirectory(prefix='rusti-m4-') as name:
        work = Path(name).resolve()
        children = []
        try:
            test(work, children)
        except Exception:
            for log in work.glob('*.log'):
                print(log.name, log.read_text(errors='replace')[-1200:])
            raise
        finally:
            for child in reversed(children):
                stop(child)
    print('PASS: M4 private desktop (not a login test)')


if __name__ == '__main__':
    main()
