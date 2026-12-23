"""Stands in for the `claude` CLI with fixed answers, and keeps every request in `claude/`."""
import re, sys
from world import *

SUMMARY = """TITLE: {title}
SEARCH: Probe

### Ergebnisse
{notes}- Der Umzug auf den neuen Server ist beschlossen ⟦2⟧

### To-dos
- [ ] Ich: Angebot bis Freitag schicken ⟦4⟧
"""
STEPS = [
    dict(kind='mail', to=[1], subject='Nächste Schritte', body='Hallo,\n\nder Umzug ist beschlossen.', lines=[2]),
    {'kind': 'block', 'title': 'Angebot schreiben', 'minutes': 90, 'from': None, 'until': None, 'lines': [4]},
]
KINDS = [
    ('folders', 'You suggest folders'),
    ('steps', 'You look at the notes and the transcript of one finished'),
    ('briefing', 'You prepare one person'),
    ('summary', 'Output only the notes'),
]


def say(value):
    print(json.dumps(value, ensure_ascii=False), flush=True)


args = sys.argv[1:]
if args[:2] == ['auth', 'status']:
    print('{"loggedIn": true, "email": "me@example.org"}')
    sys.exit()
asked = sys.stdin.read()
if '"mcp_status"' in asked:
    sys.exit()
system = args[args.index('--system-prompt') + 1] if '--system-prompt' in args else ''
kind = next((k for k, words in KINDS if words in system), 'chat')
number = len(os.listdir(DIR + '/claude'))
with open(f'{DIR}/claude/{number:03}-{kind}.txt', 'w') as f:
    f.write(json.dumps(args, ensure_ascii=False) + '\n' + asked)
log('CLAUDE', kind)
if os.path.exists(DIR + '/offline'):
    say({'type': 'result', 'subtype': 'error', 'is_error': True, 'result': 'API Error: Unable to connect (ENOTFOUND)'})
    sys.exit(1)
title = re.search(r'Calendar title: *(.+)', asked)
notes = ''.join(f'- {n}\n' for n in dict.fromkeys(re.findall(r'\{\{N\d+\}\}', asked)))
answer = {
    'folders': '[]',
    'steps': json.dumps(STEPS, ensure_ascii=False),
    'briefing': '[{"text": "Du hast das Angebot zugesagt.", "from": [1]}]',
    'summary': SUMMARY.format(title=title[1] if title else 'Gespräch', notes=notes),
    'chat': 'Ben liefert die Zugangsdaten bis Mittwoch [00:41].',
}[kind]
say({'type': 'system', 'subtype': 'init'})
say({'type': 'stream_event', 'event': {'delta': {'type': 'text_delta', 'text': answer}}})
say({'type': 'result', 'subtype': 'success', 'is_error': False, 'result': answer})
