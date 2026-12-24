"""Stands in for Hex: `run` writes what is said and finishes transcripts, anything else is the `hex` CLI."""
import shutil, sys, time
from world import *

TALK = [
    ('system', 'Guten Morgen, schön dass wir uns sprechen.'),
    ('system', 'Der Umzug auf den neuen Server ist damit beschlossen.'),
    ('microphone', 'Das Budget liegt bei zwölftausendvierhundert Euro.'),
    ('microphone', 'Ich schicke das Angebot bis Freitag.'),
    ('system', 'Ben hier, ich liefere die Zugangsdaten bis Mittwoch.'),
    ('microphone', 'Wunderbar, dann prüfen wir das Hosting.'),
]
MUTE = 'labs.meeting_microphone_mute'


def go_on(s):
    if id := s['recording']:
        elapsed = ms() - manifest(id)['created_at_ms']
        path = f'{HEX}/{id}/transcript.rolling.ndjson'
        with open(path, 'a') as f:
            while (s['said'] + 1) * 10_000 <= elapsed:
                source, text = TALK[s['said'] % len(TALK)]
                if s['talk'] and not (s['muted'] and source == 'microphone'):
                    f.write(spoken(s['said'], source, f'{text} {s["said"]}.'))
                s['said'] += 1
            f.write(json.dumps({'covered_ms': {'system': elapsed, 'microphone': elapsed}}) + '\n')
        os.utime(path, (ms() / 1000, ms() / 1000))
    if (id := s['transcribing']) and ms() >= s['done_at']:
        lines = [l for l in open(f'{HEX}/{id}/transcript.rolling.ndjson') if '"text"' in l]
        s['transcribing'] = None
        if lines:
            open(f'{HEX}/{id}/transcript.ndjson', 'w').writelines(lines)
            manifest(id, status='complete')
        else:
            shutil.rmtree(f'{HEX}/{id}')
        log('HEX', f'done with {id}')


def record(s, title):
    if s['recording']:
        return dict(status='done', changed=False, id=s['recording'])
    if s['transcribing']:
        return dict(status='error', code='busy', message='still transcribing')
    id = new_id(ms())
    os.makedirs(f'{HEX}/{id}')
    open(f'{HEX}/{id}/transcript.rolling.ndjson', 'w').close()
    source = 'user' if title else 'default'
    manifest(id, status='recording', title=title or 'Meeting', title_source=source, created_at_ms=ms())
    s.update(recording=id, muted=False, said=0)
    return dict(status='done', changed=True, id=id)


def stop(s, id):
    if s['recording'] != id:
        return dict(status='error', code='meeting-mismatch' if s['recording'] else 'not-recording', message='')
    manifest(id, status='transcribing', ended_at_ms=ms(), duration_ms=ms() - manifest(id)['created_at_ms'])
    s.update(recording=None, transcribing=id, done_at=ms() + s['takes'] * 1000)
    return dict(status='done', changed=True)


def command(s, args):
    option = lambda name: next((a.split('=', 1)[1] for a in args if a.startswith(name + '=')), None)
    if args[0] != 'status' and args[:2] not in (['settings', 'get'], ['settings', 'list']):
        log('HEX', ' '.join(args))
    if args[:2] == ['meetings', 'record']:
        return record(s, option('--title'))
    if args[:2] == ['meetings', 'stop']:
        return stop(s, option('--id'))
    if args[0] == 'meetings' and args[1] in ('mute', 'unmute'):
        if not s['settings'].get(MUTE):
            return dict(status='error', code='disabled', message='off')
        s['muted'] = args[1] == 'mute'
        return dict(status='done', changed=True)
    if args[:2] == ['settings', 'get']:
        return dict(status='settings', settings=[{'value': s['settings'].get(args[2], False)}])
    if args[:2] == ['settings', 'list']:
        return dict(status='settings', settings=[
            dict(key=k, value=v, available=True, writable=True) for k, v in s['settings'].items()])
    if args[:2] == ['settings', 'set']:
        s['settings'][args[2]] = {'true': True, 'false': False}.get(args[3], args[3])
        return dict(status='done')
    if args[0] == 'status':
        state = next((k for k in ('recording', 'transcribing') if s[k]), None)
        meeting = {'state': state, 'id': s[state]} if state else {'state': 'idle'}
        if s['settings'].get(MUTE):
            meeting['microphone_muted'] = s['muted']
        return dict(status='ok', features={'meetings': True}, meeting=meeting)
    return dict(status='ok')


args = [a for a in sys.argv[1:] if a != '--json']
if args == ['run']:
    while os.path.exists(DIR):
        with State() as s:
            go_on(s)
        time.sleep(1)
elif args[-1] == '--help':
    print('usage')
else:
    with State() as s:
        answer = command(s, args)
    print(json.dumps(dict(version=6, **answer)))
    sys.exit(answer['status'] == 'error')
