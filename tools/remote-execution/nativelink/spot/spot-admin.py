"""Usage on headcrash: python3 - {enable|disable|quarantined|quarantine|release|drain|undrain|workers} [HOST] [WORKER_ID]"""
import json, os, sys, urllib.parse, urllib.request

if len(sys.argv) < 2:
    sys.exit(__doc__)
action = sys.argv[1]
host = sys.argv[2] if len(sys.argv) > 2 else ''
with open(os.path.expanduser('~/nativelink-macos-hub/hub.env')) as f:
    env = dict(line.strip().split('=', 1) for line in f if '=' in line and not line.startswith('#'))
base = f"http://{env['NL_HUB_ADMIN_LISTEN']}/admin/scheduler/MAIN_SCHEDULER"
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

def post(path):
    opener.open(urllib.request.Request(base + path, data=b'', method='POST'), timeout=10).read()

def get_workers():
    with opener.open(base + '/workers', timeout=10) as r:
        return json.load(r)

def spot_worker():
    if not host:
        sys.exit(__doc__)
    rows = get_workers()
    found = [w for w in rows if (w.get('platform_properties') or {}).get('worker-host') == host]
    if len(found) != 1:
        sys.exit(f'Expected 1 registered worker for {host}, got {len(found)}')
    props = found[0]['platform_properties']
    if props.get('worker_tier') != 'spot' or props.get('OSFamily') != 'linux' or 'local_only' in props:
        sys.exit(f'{host} is not registered as a Linux Spot worker: {props}')
    # The hub omits is_quarantined when it is false.
    return found[0]['id'], found[0].get('is_quarantined', False)

if action == 'workers':
    print(json.dumps(get_workers()))
elif action == 'disable':
    post('/set_spot_spillover/0')
    print('SPOT_SPILLOVER_OFF')
elif action == 'quarantine':
    if not host:
        sys.exit(__doc__)
    post(f'/set_spot_quarantine/{host}/1')
    print('SPOT_QUARANTINED', host)
elif action in ('drain', 'undrain'):
    wid, _ = spot_worker()
    if len(sys.argv) == 4 and sys.argv[3] != wid:
        sys.exit(f'{host} is registered as {wid}, not {sys.argv[3]}')
    flag = '1' if action == 'drain' else '0'
    post(f'/set_drain_worker/{urllib.parse.quote(wid, safe="")}/{flag}')
    print('SPOT_DRAINING' if action == 'drain' else 'SPOT_UNDRAINED', wid)
elif action in ('enable', 'quarantined', 'release'):
    wid, held = spot_worker()
    if not held:
        sys.exit(f'{host} is not quarantined; refusing to {action}')
    if action == 'enable':
        post('/set_spot_spillover/1')
        print('SPOT_SPILLOVER_ON')
    elif action == 'quarantined':
        print(wid)
    else:
        if len(sys.argv) != 4 or sys.argv[3] != wid:
            sys.exit(f'{host} reconnected as {wid} since the probe; probe it again')
        post(f'/set_spot_quarantine/{host}/0')
        now, held = spot_worker()
        if now != wid or held:
            post(f'/set_spot_quarantine/{host}/1')
            sys.exit(f'{host} changed during release; quarantined again')
        print('SPOT_QUARANTINE_RELEASED', wid)
else:
    sys.exit(__doc__)
