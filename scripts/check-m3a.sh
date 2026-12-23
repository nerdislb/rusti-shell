#!/usr/bin/env bash
# M3a extends the off-screen M2 gate. Never use an inherited desktop connection.
set -euo pipefail
umask 077
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
if (( $# == 0 )); then
    unset DBUS_SESSION_BUS_ADDRESS DBUS_STARTER_ADDRESS DBUS_STARTER_BUS_TYPE WAYLAND_SOCKET
    unset WAYLAND_DISPLAY DISPLAY UMBRIEL_SOCKET RUSTI_CONTROL_SOCKET WLR_RENDER_DRM_DEVICE
    unset PULSE_SERVER PULSE_RUNTIME_PATH PIPEWIRE_REMOTE PIPEWIRE_RUNTIME_DIR
    export RUSTI_CHECK_M3A=1 RUSTI_RENDERER=cairo RUSTI_ALLOW_NVIDIA_DIAG=0
    export SCREENSHOT_PATH="$root/target/check-m3a/control-center.png"
    for tool in notify-send busctl timeout; do command -v "$tool" >/dev/null; done
    # An unconfigured invocation of the internal helper must fail before any client runs.
    if env -i PATH="$PATH" bash "$root/scripts/check-m3a.sh" --scenario 1 1 1280 720 HEADLESS-1 2>/dev/null; then
        echo 'FAIL: unsafe scenario entry point' >&2
        exit 1
    fi
    exec bash "$root/scripts/check-m2.sh"
fi

refuse() { echo 'FAIL: refusing notification probe outside isolated M3a fixture' >&2; exit 1; }
[[ $# == 6 && ( $1 == --scenario || $1 == --released ) ]] || refuse
[[ ${RUSTI_CHECK_M3A:-} == 1 && ${XDG_RUNTIME_DIR:-} == /*/rusti-check-m2.??????/runtime ]] || refuse
rt=$XDG_RUNTIME_DIR
[[ -d $rt && -O $rt && $(realpath -- "$rt") == "$rt" && -z ${WAYLAND_SOCKET:-} ]] || refuse
[[ ${WAYLAND_DISPLAY:-} =~ ^wayland-[0-9]+$ && -S $rt/$WAYLAND_DISPLAY ]] || refuse
[[ ${UMBRIEL_SOCKET:-} == "$rt/umbriel-$WAYLAND_DISPLAY.sock" && -S $UMBRIEL_SOCKET ]] || refuse
[[ ${RUSTI_CONTROL_SOCKET:-} == "$rt/rusti-control.sock" && $6 == HEADLESS-* ]] || refuse
[[ $2 =~ ^[1-9][0-9]*$ && $3 =~ ^[1-9][0-9]*$ && $4 =~ ^[1-9][0-9]*$ && $5 =~ ^[1-9][0-9]*$ ]] || refuse
# Both processes must be direct children of the gate, not desktop lookalikes.
grep -Eq "^PPid:[[:space:]]+$PPID$" "/proc/$3/status" || refuse
[[ $(readlink -f "/proc/$3/exe") == "$(realpath -- "$(command -v umbriel)")" ]] || refuse
grep -Fxzq "XDG_RUNTIME_DIR=$rt" "/proc/$3/environ" || refuse
grep -Fxzq 'WLR_BACKENDS=headless' "/proc/$3/environ" || refuse
address=${DBUS_SESSION_BUS_ADDRESS:-}
[[ $address == "unix:path=$rt/"* && $address != *';'* && $address != *'%'* ]] || refuse
sock=${address#unix:path=}
sock=${sock%%,*}
[[ ${sock%/*} == "$rt" && ${sock##*/} =~ ^dbus-[[:alnum:]]+$ && -S $sock && ! -L $sock ]] || refuse
[[ $address == "unix:path=$sock" || ${address#"unix:path=$sock"} =~ ^,guid=[[:xdigit:]]{32}$ ]] || refuse
name=org.freedesktop.Notifications
bus_query() {
    timeout 3 busctl --address="$address" call org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus "$1" s "$name"
}
if [[ $1 == --released ]]; then
    [[ $(bus_query NameHasOwner) == 'b false' ]] || refuse
    echo '[M3a] Notification name released before bus teardown.'
    exit 0
fi
grep -Eq "^PPid:[[:space:]]+$PPID$" "/proc/$2/status" || refuse
[[ -S $RUSTI_CONTROL_SOCKET && $(readlink -f "/proc/$2/exe") == "$root/target/release/rustid" ]] || refuse
grep -Fxzq "DBUS_SESSION_BUS_ADDRESS=$address" "/proc/$2/environ" || refuse
grep -Fxzq "RUSTI_CONTROL_SOCKET=$RUSTI_CONTROL_SOCKET" "/proc/$2/environ" || refuse
[[ $(bus_query GetConnectionUnixProcessID) == "u $2" ]] || refuse

echo '[M3a] Verified private sockets, headless compositor and notification owner PID.'
python3 -I - "$root" "$2" "$4" "$5" "$6" <<'PY'
import json, os, subprocess as sp, sys, time
from pathlib import Path

root, pid, width, height, output = sys.argv[1:]
ctl = Path(root) / 'target/release/rustictl'
screens = Path(root) / 'target/check-m3a'
screens.mkdir(parents=True, exist_ok=True)

def call(*argv):
    return sp.check_output(argv, timeout=6, text=True).strip()

def verify_owner():
    owner = call('busctl', '--address='+os.environ['DBUS_SESSION_BUS_ADDRESS'], 'call',
                 'org.freedesktop.DBus', '/org/freedesktop/DBus', 'org.freedesktop.DBus',
                 'GetConnectionUnixProcessID', 's', 'org.freedesktop.Notifications')
    if owner != 'u '+pid:
        sys.exit('FAIL: unexpected notification owner')

def check(count, unread, toasts, dnd=False, center=False):
    expected = (True, count, unread, toasts, dnd, center, None)
    deadline = time.monotonic()+5
    while True:
        wire = call(ctl,'status','--json')
        if 'M3a probe' in wire or 'Synthetic message' in wire:
            sys.exit('FAIL: notification leaked into status')
        status = json.loads(wire)
        actual = tuple(status[k] for k in ('notifications_available','notification_count',
                       'notification_unread','notification_toasts','dnd_active','control_center_open','last_error'))
        layers = [l for l in json.loads(call('umbriel','layers','--json')) if l['mapped']]
        banners = [l for l in layers if l['namespace']=='rusti-notification']
        popups = [l for l in layers if l['namespace']=='rusti-popup']
        if (actual == expected and len(banners)==int(bool(toasts)) and len(popups)==int(center)
                and all(l['x']==44 and l['y']>=0 and l['y']+l['h']<=int(height) for l in popups)
                and all(abs(2*l['x']+l['w']-int(width))<=1 and l['y']==16 and l['exclusive_zone']==-1
                        and 0<l['w']<=360 and 0<l['h']<=int(height)-16 for l in banners)):
            return
        if time.monotonic()>=deadline:
            sys.exit(f'FAIL M3a: expected {expected}, got {actual}; banners={banners}, popups={popups}')
        time.sleep(.05)

def send(summary, *flags):
    verify_owner()
    return int(call('notify-send','-p','-a','Rusti','-t','0',*flags,summary,'Synthetic message'))

def screenshot(filename):
    time.sleep(.25)
    call('grim','-o',output,screens/filename)
    if not (screens/filename).read_bytes().startswith(b'\x89PNG\r\n\x1a\n'):
        sys.exit('FAIL: bad screenshot')

check(0,0,0)
first = send('M3a probe')
check(1,1,1)
verify_owner()
replaced = int(call('notify-send','-a','Rusti','-p','-r',str(first),'-t','3000',
                    'Calendar updated','Design review moved to 14:30.'))
if first <= 0 or replaced != first:
    sys.exit('FAIL: replacement ID changed')
check(1,1,1)
check(1,1,0)
call(ctl,'notification','clear')
check(0,0,0)
verify_owner()
with sp.Popen(['notify-send','-a','Files','-t','0','-A','default=Open','-A','folder=Show folder',
               'Export complete','Your report is ready to review.'], stdout=sp.PIPE,text=True) as action:
    try:
        check(1,1,1)
        screenshot('action.png')
        call(ctl,'notification','invoke-latest')
        result = action.communicate(timeout=4)[0].strip()
        if action.returncode or result!='default':
            sys.exit('FAIL: incorrect action key')
    finally:
        if action.poll() is None:
            action.kill()
check(0,0,0)
send('Before quiet time')
check(1,1,1)
call(ctl,'toggle','dnd')
check(1,1,0,True)
send('While quiet')
check(2,2,0,True)
call(ctl,'toggle','control-center')
check(2,2,0,True,True)
screenshot('quiet.png')
call(ctl,'toggle','control-center')
check(2,2,0,True)
call(ctl,'toggle','dnd')
check(2,2,0)
send('After quiet time')
check(3,3,1)
call(ctl,'notification','dismiss-latest')
check(2,2,0)
send('Transient','--transient')
check(2,2,1)
call(ctl,'notification','dismiss-latest')
check(2,2,0)
call(ctl,'notification','clear')
check(0,0,0)
if sp.run([ctl,'notification','invoke-latest'],capture_output=True,timeout=6).returncode==0:
    sys.exit('FAIL: action succeeded with no notifications')
check(0,0,0)
print('[M3a] Replacement, expiry, action, DND, dismiss, transient, clear and status passed.')
PY
