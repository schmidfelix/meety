"""A whole day of work with Meety: no window, a steered clock, made-up meetings, and stand-ins for Hex, calendar, Claude
and sound. See the README. Prints what happened when, with every capsule, and stops at the first thing that is wrong."""
import os, shutil, signal, socket, subprocess, tempfile, threading, time

os.environ.setdefault('DAY_DIR', tempfile.mkdtemp(prefix='meety-day-'))
from world import *

HERE = os.path.dirname(os.path.abspath(__file__))
SOCKET = DIR + '/s'
SECRET = 'GEHEIMNIS'
running = []


# The app

class App:
    def __init__(self):
        env = {k: os.environ[k] for k in ('USER', 'TMPDIR', 'LANG', 'PATH') if k in os.environ}
        env.update(HOME=DIR + '/home', DYLD_INSERT_LIBRARIES=DIR + '/clock.dylib', DAY_CLOCK=CLOCK,
                   MEETY_DATA_DIR=DIR + '/data', MEETY_HEX_DIR=HEX, MEETY_HEX_CLI=DIR + '/hex-cli',
                   MEETY_TEST_CALENDAR=DIR + '/calendar.json', MEETY_TEST_OPEN=DIR + '/opened',
                   MEETY_TEST_AUDIO=DIR + '/audio.json', MEETY_TEST_LOGIN=DIR + '/login',
                   MEETY_TEST_REMINDERS='granted')
        if os.path.exists(SOCKET):
            os.remove(SOCKET)
        program = [REPO + '/target/debug/meety', '--realtime', '--inspect-socket', SOCKET, '--size', '1180x760']
        errors = open(DIR + '/errors', 'a')
        self.process = subprocess.Popen(program, env=env, stdout=errors, stderr=errors)
        running.append(self.process)
        log('APP', 'started')
        while not os.path.exists(SOCKET):
            assert self.process.poll() is None, 'Meety does not start, see ' + DIR + '/errors'
            time.sleep(.1)

    def crash(self):
        self.process.send_signal(signal.SIGKILL)
        self.process.wait()
        log('APP', 'crashed')

    def call(self, method, **params):
        # A connection each: the jumping clock lets idle ones run out.
        with socket.socket(socket.AF_UNIX) as s:
            s.connect(SOCKET)
            f = s.makefile('rw')
            f.write(json.dumps(dict(jsonrpc='2.0', id=1, method=method, params=params)) + '\n')
            f.flush()
            answer = json.loads(f.readline())
        if 'error' in answer:
            raise RuntimeError(answer['error'])
        return answer['result']

    def elements(self, window):
        return self.call('tree', window=window)['tree']['elements']

    def capsule(self):
        """What the overlay says, `None` if it is not there."""
        if not next(w['shown'] for w in self.call('windows')['windows'] if w['key'] == 'recording'):
            return None
        return self.text('recording')

    def text(self, window='main'):
        words = []
        for e in self.elements(window):
            if min(e.get('opacity', 1), e.get('layerOpacity', 1)) < .05:
                continue
            for k in ('text', 'label', 'value'):
                if isinstance(e.get(k), str) and e[k].strip() and e[k].strip() not in words[-2:]:
                    words.append(e[k].strip())
        return ' | '.join(words)

    def input(self, window, **event):
        self.call('input', window=window, events=[event])

    def click(self, label, window='main', twice=False):
        """The first element with this key, label or text, else with it as a part."""
        def center():
            of = lambda e: [e[k] for k in ('key', 'label', 'text') if isinstance(e.get(k), str)]
            there = [(of(e), e['rect']) for e in self.elements(window) if e['rect'][2] > 0]
            found = [r for names, r in there if label in names] or [r for names, r in there if label in ' '.join(names)]
            assert found, f'no "{label}" in: {self.text(window)}'
            x, y, w, h = found[0]
            return dict(x=x + w / 2, y=y + h / 2)
        self.input(window, type='move', **center())
        # Rows of the capsule take no click for half a second.
        time.sleep(.8 if window == 'recording' else .15)
        for _ in range(2 if twice else 1):
            at = center()
            self.input(window, type='down', **at)
            time.sleep(.05)
            self.input(window, type='up', **at)
            time.sleep(.6)
        log('CLICK', label)

    def key(self, name, **mods):
        self.input('main', type='key', name=name, **mods)
        time.sleep(.4)

    def write(self, text):
        self.input('main', type='type', text=text, every=0)
        time.sleep(1)

    def notes(self, text):
        self.call('action', revision=self.call('tree', window='main')['revision'], key='summary', action='focus')
        self.key('ArrowDown', cmd=True)
        self.write(text)


def watch(app):
    """Logs whatever the capsule says, without the times in it."""
    last = None
    while running:
        try:
            now = app[0].capsule()
        except (OSError, ValueError, RuntimeError):
            continue
        plain = now and ' | '.join(w for w in now.split(' | ') if not any(c.isdigit() for c in w))
        if plain != last:
            log('CAPSULE', plain or '(gone)')
            last = plain
        time.sleep(.4)


# The day

def go(seconds, step=10):
    """Lets time pass. Meety's threads have to keep up, and steps above 15 s look like sleep."""
    while seconds > 0:
        jump(min(step, seconds))
        seconds -= step
        time.sleep(.35)


def until(hhmm):
    go((at(hhmm) - ms()) / 1000)


def wait(what, seconds=240, step=1.6):
    """Until `what` is true, in steps small enough for whatever is measured in seconds."""
    for _ in range(int(seconds / step)):
        if value := what():
            return value
        go(step, step)
    raise AssertionError(f'waited in vain. Window: {app[0].text()}\nCapsule: {app[0].capsule()}')


def says(*words, window='main'):
    def look():
        text = app[0].text() if window == 'main' else app[0].capsule() or ''
        return all(w in text for w in words)
    return look


def asks(*words):
    return says(*words, window='recording')


def hex_state(**changes):
    with State() as s:
        s.update(changes)


def in_call(on):
    """The browser has microphone and sound, and somebody speaks."""
    browser = [dict(app='net.imput.helium.helper', input=True, output=True)] if on else []
    write(DIR + '/audio.json', [dict(app='anomaly.hex', input=True, output=False)] + browser)
    hex_state(talk=on)


def requests():
    return [open(f'{DIR}/claude/{n}').read() for n in sorted(os.listdir(DIR + '/claude'))]


def past(day, hhmm, title):
    start = at(hhmm, day)
    os.makedirs(f'{HEX}/{new_id(start)}')
    with open(f'{HEX}/{new_id(start)}/transcript.ndjson', 'w') as f:
        for i in range(30):
            f.write(spoken(i, ('system', 'microphone')[i % 2], f'Das Angebot für den Umzug kommt bis Freitag, Teil {i}.'))
    manifest(new_id(start), status='complete', title=title, title_source='user', created_at_ms=start,
             ended_at_ms=start + 1_800_000, duration_ms=1_800_000)


def event(id, title, start, end, day=0, link=True):
    person = lambda name, me: dict(name=name, email=f'{name.lower()}@example.org', is_me=me, reply='Accepted')
    return dict(id=id, series=title, title=title, start_ms=at(start, day), end_ms=at(end, day), all_day=False,
                canceled=False, attendees=[person('Mia', True), person('Ben', False)], calendar='Work',
                link=f'https://meet.google.com/{id}' if link else None)


def set_up():
    for path in ('data', 'claude', 'hex/meetings', 'home/.local/bin'):
        os.makedirs(f'{DIR}/{path}')
    for script, name in (('hex', 'hex-cli'), ('claude', 'home/.local/bin/claude')):
        with open(f'{DIR}/{name}', 'w') as f:
            f.write(f'#!/bin/sh\nDAY_DIR="{DIR}" exec /usr/bin/python3 "{HERE}/{script}.py" "$@"\n')
        os.chmod(f'{DIR}/{name}', 0o755)
    subprocess.run(['cc', '-dynamiclib', '-o', DIR + '/clock.dylib', HERE + '/clock.c'], check=True)
    with open(CLOCK, 'wb') as f:
        f.write(bytes(16))
    # A Wednesday.
    jump(datetime.datetime(2027, 1, 13, 7, 10).timestamp() - time.time(), asleep=True)
    settings = {'meetings.calendar.connected': True, 'meetings.calendar.remind': True,
                'meetings.show_recording_indicator': True, 'meetings.enabled': False, 'meetings.retention': None,
                'meetings.audio_retention': None, 'labs.meeting_microphone_mute': False}
    write(STATE, dict(recording=None, transcribing=None, said=0, muted=False, talk=True, takes=60, settings=settings))
    in_call(False)
    with open(DIR + '/login', 'w') as f:
        f.write('off')
    past(-7, '09:01', 'Nordwind')
    past(-1, '14:00', 'Hosting')
    write(DIR + '/calendar.json', [
        event('nw-before', 'Nordwind', '09:00', '09:30', day=-7),
        event('nw', 'Nordwind', '09:00', '09:30'),
        event('sw', 'Südwind', '09:30', '10:00'),
        event('raum', 'Raumplanung', '10:30', '11:00', link=False),
        event('pers', 'Personalgespräch', '11:30', '12:00'),
        event('host', 'Hosting', '14:00', '14:30'),
        event('morgen', 'Nordwind', '09:00', '09:30', day=1),
    ])


def morning():
    a = app[0]
    wait(says('Welcome to Meety', 'Hex records your calls'))
    a.click('setup-next')
    wait(says('Notes you can check', 'only once you agree'))
    a.click('setup-next')
    wait(says('Who writes the summaries?', 'Transcripts are sent to Anthropic.'))
    a.click('setup-next')
    wait(says('Set up Hex', 'Record meetings'))
    before = json.load(open(STATE))['settings']
    assert before['meetings.show_recording_indicator'] and before['meetings.calendar.remind'], 'nobody has agreed yet'
    a.click('setup-apply')
    wait(says('All set'))
    after = json.load(open(STATE))['settings']
    assert after['meetings.enabled'] and after['meetings.retention'] == 'forever'
    assert not after['meetings.show_recording_indicator'] and not after['meetings.calendar.remind']
    a.click('setup-leave')
    wait(says('Until you decide, nothing is sent'))
    assert not requests(), 'nothing goes to an AI before the user allows it'
    a.click('first-all')
    wait(says('Upcoming', 'Du hast das Angebot zugesagt.'), 900)
    a.click('Nordwind')
    a.notes('Budget ansprechen')
    until('08:58')
    wait(asks('Nordwind', 'Join & record'))


def first_call():
    a = app[0]
    in_call(True)
    a.click('Join & record', 'recording')
    assert 'meet.google.com/nw' in open(DIR + '/opened').read()
    go(90)
    assert 'Budget ansprechen' in a.text(), 'the notes are those from before'
    a.key('d', cmd=True)
    assert 'Marked at' in a.text()
    a.click('Ask about this meeting')
    a.write('Was hat Ben zugesagt?')
    a.key('Enter')
    wait(says('bis Mittwoch.', '0:41'))
    until('09:28')
    wait(asks('Next call', 'This recording goes on'))
    in_call(False)
    hex_state(takes=200)
    wait(asks('Call seems over'))
    wait(asks('Südwind', 'Join & record'))


def next_call_while_hex_is_busy():
    a = app[0]
    in_call(True)
    a.click('Join & record', 'recording')
    wait(asks('Waiting for Hex', 'Not recording yet'))
    # Writing somewhere else meanwhile.
    a.click('All meetings')
    a.click('Raumplanung')
    a.notes('Welcher Raum')
    wait(lambda: 'Waiting' not in (a.capsule() or ''), 400)
    a.write(' ist frei?')
    assert 'Welcher Raum ist frei?' in a.text(), 'the page stays'
    hex_state(takes=60)
    a.click('All meetings')
    wait(says('2 next steps'))
    a.click('Nordwind')
    wait(says('Budget ansprechen'))
    a.click('Earlier chats')
    a.click('Was hat Ben')
    wait(says('bis Mittwoch.', '0:41'))
    assert 'older transcript' not in a.text(), 'the reference from the call still leads somewhere'
    until('10:00')
    a.click('capsule', 'recording')
    a.click('stop', 'recording', twice=True)
    in_call(False)
    wait(asks('Summary ready'), 400)


def next_steps():
    a = app[0]
    a.click('Summary ready', 'recording')
    wait(says('Angebot schreiben', 'Review'))
    a.click('Add “Angebot')
    wait(says('Added to Work'))
    a.click('Dismiss “Nächste')
    wait(says('Dismissed the suggestion.'))
    a.key('z', cmd=True)
    wait(says('Review “Nächste'))
    assert a.text().count('Added to Work') == 1, 'an old notice does not come back'
    a.click('Review “Nächste')
    wait(says('Open in Mail'))
    a.click('Open in Mail')
    wait(says('Opened as a draft'))


def around_a_table():
    a = app[0]
    until('10:28')
    wait(asks('Raumplanung', 'no link'))
    hex_state(talk=True)
    a.click('Record', 'recording')
    until('10:57')
    hex_state(talk=False)
    until('11:06')
    wait(asks('Call seems over'), 400)
    assert 'Nothing heard' not in a.capsule(), 'one silence is told once'
    wait(lambda: a.capsule() is None)


def never_for_claude():
    a = app[0]
    a.click('All meetings')
    a.click('Personalgespräch')
    a.click('More')
    a.click('Never send to the AI')
    a.notes(SECRET)
    until('11:28')
    wait(asks('Personalgespräch'))
    in_call(True)
    a.click('Join & record', 'recording')
    until('11:58')
    in_call(False)
    wait(lambda: a.capsule() is None, 600)
    wait(says('Not sent to the AI'), 400)


def without_a_network():
    a = app[0]
    log('MAC', 'asleep')
    jump(at('13:50') / 1000 - ms() / 1000, asleep=True)
    log('MAC', 'awake')
    until('13:58')
    wait(asks('Hosting'))
    open(DIR + '/offline', 'w').close()
    log('NETWORK', 'gone')
    in_call(True)
    a.click('Join & record', 'recording')
    go(60)
    a.notes('Kurz vor dem Absturz')
    a.crash()
    jump(60)
    app[0] = a = App()
    wait(asks('Show the recording'))
    a.click('Hosting')
    wait(says('Kurz vor dem Absturz'))
    until('14:29')
    in_call(False)
    wait(lambda: a.capsule() is None, 600)
    wait(says('Meety will try again by itself'), 400)
    os.remove(DIR + '/offline')
    log('NETWORK', 'back')
    go(900)
    wait(says('Der Umzug auf den neuen Server'))


def evening_and_morning():
    a = app[0]
    a.key('Escape')
    a.click('All meetings')
    a.key('f', cmd=True)
    a.write('Absturz')
    wait(says('In meetings', 'Hosting'))
    a.key('Escape')
    a.key('Escape')
    until('17:00')
    log('MAC', 'asleep')
    jump(at('08:59', 1) / 1000 - ms() / 1000, asleep=True)
    log('MAC', 'awake')
    wait(asks('Nordwind', 'Join & record'), 15)
    wait(says('Upcoming'), 15)


app = []
try:
    set_up()
    env = dict(os.environ, DAY_DIR=DIR)
    running.append(subprocess.Popen(['/usr/bin/python3', HERE + '/hex.py', 'run'], env=env))
    app.append(App())
    threading.Thread(target=watch, args=(app,), daemon=True).start()
    for part in (morning, first_call, next_call_while_hex_is_busy, next_steps, around_a_table, never_for_claude,
                 without_a_network, evening_and_morning):
        log('DAY', part.__name__.replace('_', ' '))
        part()
        # The title is as private as the rest.
        leaks = [r for r in requests() if SECRET in r or 'Personalgespräch' in r]
        assert not leaks, 'sent to an AI although it never should be'
    log('DAY', 'all as it should be')
finally:
    for process in running:
        process.kill()
    running.clear()
    print(open(DIR + '/log').read() + 'More in ' + DIR)
