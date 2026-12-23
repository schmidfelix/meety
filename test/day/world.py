"""What day.py, hex.py and claude.py share: the steered clock, and the state of the stand-in for Hex."""
import datetime, fcntl, json, os, struct, time

REPO = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
DIR = os.environ['DAY_DIR']
CLOCK, HEX, STATE = DIR + '/clock', DIR + '/hex/meetings', DIR + '/state.json'


def offsets():
    return struct.unpack('qq', open(CLOCK, 'rb').read(16))


def ms():
    return int(time.time() * 1000 + offsets()[0] / 1e6)


def jump(seconds, asleep=False):
    """Uptime stands still while the Mac is asleep."""
    wall, up = offsets()
    with open(CLOCK, 'r+b') as f:
        f.write(struct.pack('qq', wall + int(seconds * 1e9), up if asleep else up + int(seconds * 1e9)))


def day_time():
    return datetime.datetime.fromtimestamp(ms() / 1000)


def at(hhmm, day=0):
    hour, minute = map(int, hhmm.split(':'))
    d = day_time().replace(hour=hour, minute=minute, second=0, microsecond=0) + datetime.timedelta(days=day)
    return int(d.timestamp() * 1000)


def write(path, value):
    with open(path + '.new', 'w') as f:
        json.dump(value, f, ensure_ascii=False)
    os.utime(path + '.new', (ms() / 1000, ms() / 1000))
    os.rename(path + '.new', path)


def log(kind, text):
    line = f'{day_time():%a %H:%M:%S}  {kind:8} {text}'
    with open(DIR + '/log', 'a') as f:
        f.write(line + '\n')


class State:
    """The state of Hex, locked: `with State() as s`."""

    def __enter__(self):
        self.lock = open(STATE + '.lock', 'w')
        fcntl.flock(self.lock, fcntl.LOCK_EX)
        self.state = json.load(open(STATE))
        return self.state

    def __exit__(self, *_):
        write(STATE, self.state)
        self.lock.close()


def new_id(start_ms):
    return f'{datetime.datetime.fromtimestamp(start_ms / 1000):%Y%m%d-%H%M%S}'


def manifest(id, **changes):
    path = f'{HEX}/{id}/manifest.json'
    m = json.load(open(path)) if os.path.exists(path) else dict(schema_version=1, id=id)
    if changes:
        m.update(changes)
        write(path, m)
    return m


def spoken(i, source, text):
    line = dict(source=source, start_ms=i * 10_000 + 1000, end_ms=i * 10_000 + 9000, text=text)
    return json.dumps(line, ensure_ascii=False) + '\n'
