"""M3b fixture for RUSTI_CHECK_M3B=1 bash scripts/check-m3a.sh only."""
import json, os, re, socket, struct, subprocess as sp, sys, time, zlib
from pathlib import Path


def require(ok):
    if not ok:
        sys.exit('FAIL: refusing launcher check outside isolated headless fixture')


env = os.environ
root = Path(__file__).resolve().parents[1]
require(env.get('RUSTI_CHECK_M3B') == '1' and env.get('RUSTI_CHECK_M3A') == '1')
work = Path(env['RUSTI_FIXTURE'])
rt = work / 'runtime'
require(work.resolve() == work and re.fullmatch(r'rusti-check-m2\.\w{6}', work.name))
require(str(rt) == env['XDG_RUNTIME_DIR'] and rt.owner() == work.owner())
require(env.get('WAYLAND_SOCKET') is None and re.fullmatch(r'wayland-\d+', env['WAYLAND_DISPLAY']))
require(env['UMBRIEL_SOCKET'] == str(rt / ('umbriel-'+env['WAYLAND_DISPLAY']+'.sock')))
require(env['RUSTI_CONTROL_SOCKET'] == str(rt / 'rusti-control.sock'))
require(env['XDG_DATA_HOME'] == str(work/'share') and env['XDG_DATA_DIRS'] == str(work/'data'))
require(env['PATH'].split(':')[0] == str(work/'bin'))
picture = work/'pictures'/'Blue hills.png'
if sys.argv[1:] == ['prepare']:
    cfg = Path(env['RUSTI_CONFIG_DIR'])/'config.toml'
    require(cfg.resolve().is_relative_to(work))
    cfg.write_text(cfg.read_text().replace('wallpaper_dir = ""', 'wallpaper_dir = '+json.dumps(str(picture.parent)))
                  .replace('wallpaper_command = []', 'wallpaper_command = ["wall-check"]'))
    for name, script in {
        'cliphist': 'case "$1" in\nlist) printf "12\\tPalette fixture\\n8\\tProject notes\\n";;\ndecode) grep -q "^12" && printf "sample";;\nesac',
        'wl-copy': 'cat > "$RUSTI_FIXTURE/copied"',
        'wall-check': 'touch "$RUSTI_FIXTURE/started"; sleep 1; printf "%s" "$1" > "$RUSTI_FIXTURE/applied"',
        'app-check': 'touch "$RUSTI_FIXTURE/launched"',
    }.items():
        path = work/'bin'/name
        path.write_text('#!/bin/sh\nset -eu\n'+script+'\n')
        path.chmod(0o700)
    for name, icon in [('Calendar','x-office-calendar'), ('Files','folder'), ('Notes','accessories-text-editor'),
                       ('Photos','image-x-generic'), ('Terminal','utilities-terminal'), ('Web','web-browser')]:
        (work/'share/applications'/(name.lower()+'.desktop')).write_text(
            f'[Desktop Entry]\nType=Application\nName={name}\nExec=app-check\nIcon={icon}\n')

    def chunk(tag, data):
        return struct.pack('>I',len(data))+tag+data+struct.pack('>I',zlib.crc32(tag+data))
    pixels = b''.join(b'\0'+bytes((40+y//2,90+y//2,150+y//3))*320 for y in range(180))
    picture.write_bytes(b'\x89PNG\r\n\x1a\n'+chunk(b'IHDR',struct.pack('>IIBBBBB',320,180,8,2,0,0,0))
                        +chunk(b'IDAT',zlib.compress(pixels))+chunk(b'IEND',b''))
    sys.exit(0)

compositor, daemon, width, height, output = sys.argv[1:]
for pid, name in [(compositor,'umbriel'), (daemon,'rustid')]:
    require(pid.isdecimal())
    proc = Path('/proc')/pid
    require((proc/'exe').resolve().name == name)
    require(f'PPid:\t{os.getppid()}' in (proc/'status').read_text().splitlines())
    environ = (proc/'environ').read_bytes().split(b'\0')
    require(f'XDG_RUNTIME_DIR={rt}'.encode() in environ)
    require(b'WLR_BACKENDS=headless' in environ if name=='umbriel' else f'RUSTI_FIXTURE={work}'.encode() in environ)

require((width,height,output)==('1280','720','HEADLESS-1'))
sock=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM)
sock.settimeout(3)
sock.connect(os.environ['XDG_RUNTIME_DIR']+'/'+os.environ['WAYLAND_DISPLAY'])
peer=struct.unpack('3i',sock.getsockopt(socket.SOL_SOCKET,socket.SO_PEERCRED,12))
if peer[:2] != (int(compositor),os.getuid()): sys.exit('FAIL compositor PID')
def wire(oid,op,payload=b''):
    sock.sendall(struct.pack('II',oid,op+((8+len(payload))<<16))+payload)
def args(*a):return struct.pack('I'*len(a),*a)
wire(1,1,args(2))
wire(1,0,args(3))
reader=sock.makefile('rb'); glob=keyboard=seat=None
while True:
    obj,h=struct.unpack('II',reader.read(8)); data=reader.read((h>>16)-8)
    if obj==3:break
    if obj==2 and data[8:].startswith(b'zwp_virtual_keyboard_manager_v1\0'):
        keyboard=data[:-4]+args(1,6)
    if obj==2 and data[8:].startswith(b'wl_seat\0'):
        seat=data[:-4]+args(1,7)
    if obj==2 and data[8:].startswith(b'zwlr_virtual_pointer_manager_v1\0'):
        glob=data[:-4]+args(1,4)
if not glob:sys.exit('FAIL no virtual pointer on isolated display')
wire(2,0,glob)
require(keyboard and seat)


def now(): return int(time.monotonic()*1000)&0xffffffff


def setup_input():
    # Only add devices after the overlay maps. The socket peer is the gate's
    # own headless compositor, and no display address is inferred from HOME.
    wire(4,0,args(0,5))
    wire(2,0,keyboard)
    wire(2,0,seat)
    wire(6,0,args(7,8))
    keymap=sp.check_output(['xkbcli','compile-keymap','--layout','us'],timeout=4)+b'\0'
    fd=os.memfd_create('rusti-test-keymap')
    try:
        os.write(fd,keymap)
        os.lseek(fd,0,0)
        sock.sendmsg([args(8,16<<16,1,len(keymap))],[(socket.SOL_SOCKET,socket.SCM_RIGHTS,args(fd))])
    finally:
        os.close(fd)
    wire(8,2,args(0,0,0,0))
    time.sleep(.2)


def keys(*codes):
    for code in codes:
        for down in (1,0):
            wire(8,1,args(now(),code,down))
            time.sleep(.04)


def click(x,y):
    wire(5,1,args(now(),x,y,1280,720));wire(5,4)
    time.sleep(.1)
    for down in (1,0):
        wire(5,2,args(now(),272,down));wire(5,4);time.sleep(.1)
    wire(5,1,args(now(),1100,400,1280,720));wire(5,4)


ctl = root/'target/release/rustictl'
screens = root/'target/check-m3b'
screens.mkdir(exist_ok=True)


def call(*argv):
    return sp.check_output(argv, timeout=6, text=True)


def check(mode):
    deadline = time.monotonic()+4
    while True:
        status = call(ctl,'status','--json')
        require('Palette fixture' not in status and 'Blue hills' not in status)
        mapped = [l for l in json.loads(call('umbriel','layers','--json')) if l['mapped']]
        layers = [l for l in mapped if l['namespace']=='rusti-launcher']
        backdrops = [l for l in mapped if l['namespace']=='rusti-popup-backdrop']
        if (json.loads(status)['launcher_mode']==mode
                and len(layers)==len(backdrops)==int(bool(mode))):
            if not mode:
                return
            l = layers[0]
            if (l['exclusive_zone']==-1 and abs(2*l['x']+l['w']-1280)<=1
                    and abs(2*l['y']+l['h']-720)<=1 and (l['w'],l['h'])==(616,466)):
                time.sleep(.5)
                if mode == 'wallpaper':
                    # Confirm the synthetic blue gradient, not just the panel.
                    sample = sp.check_output(['grim','-t','ppm','-g','810,355 1x1','-'],timeout=4)
                    r,g,b = sample[-3:]
                    if not (b > 145 and b > g > r and b-r > 40):
                        time.sleep(.1)
                        if time.monotonic() > deadline:
                            sys.exit('FAIL M3b: wallpaper preview missing')
                        continue
                call('grim','-o',output,screens/(mode+'.png'))
                return
        if time.monotonic()>deadline:
            sys.exit(f'FAIL M3b: expected {mode}, layers {layers}')
        time.sleep(.05)


def toggle(mode):
    call(ctl,'toggle','launcher','--mode',mode)


call(ctl,'toggle','launcher')
check('apps')
setup_input()
keys(15)  # Tab
check('windows')
keys(46,57)  # c + space
check('clipboard')
keys(1)  # Escape
check(None)
toggle('windows')
check('windows')
toggle('windows')
check(None)
for mode, marker, expected in [('apps','launched',''),('clipboard','copied','sample'),
                               ('wallpaper','applied',str(picture))]:
    toggle(mode)
    check(mode)
    if mode=='apps':
        keys(108,28)  # Down, Enter
    else:
        click(430,257)
    if mode == 'wallpaper':
        deadline = time.monotonic()+2
        while not (work/'started').is_file() and time.monotonic()<deadline:
            time.sleep(.02)
        require((work/'started').is_file())
        keys(1)  # Dismiss mid-apply; the accepted action must still complete.
    check(None)
    deadline = time.monotonic()+3
    while time.monotonic() < deadline:
        if (work/marker).is_file() and (work/marker).read_text() == expected:
            break
        time.sleep(.05)
    else:
        sys.exit('FAIL M3b: missing or incorrect action for '+mode)
deadline = time.monotonic()+3
while sp.run([ctl,'toggle','launcher'],capture_output=True,timeout=4).returncode:
    if time.monotonic()>deadline:
        sys.exit('FAIL M3b: launcher stayed busy')
    time.sleep(.05)
check('apps')
click(1050,320)
check(None)
toggle('apps')
check('apps')
click(1050,320)
check(None)
prefs = Path(env['XDG_STATE_HOME'])/'rusti/launcher.json'
if json.loads(prefs.read_text()) != [{'files':1},str(picture)]:
    sys.exit('FAIL M3b: selection or persisted state')


def wait_window(title):
    deadline=time.monotonic()+4
    while time.monotonic()<deadline:
        if any(w['title']==title and w['focused'] for w in json.loads(call('umbriel','windows','--json'))):
            return
        time.sleep(.05)
    sys.exit('FAIL M3b: expected focus on '+title)


clients=[]
try:
    for title in ('Notes','Terminal'):
        clients.append(sp.Popen(['foot','-T',title,'-a',title.lower(),'sleep','25'],stderr=sp.DEVNULL))
        wait_window(title)
    toggle('windows')
    check('windows')
    keys(49,24,20,28)  # not + Enter selects Notes
    check(None)
    wait_window('Notes')
finally:
    for client in clients:
        client.terminate()
        try:
            client.wait(timeout=4)
        except sp.TimeoutExpired:
            client.kill()
            client.wait()
    sock.close()
print('[M3b] Four sources, keyboard, window focus, private actions, geometry, toggle and outside click passed.')
