"""Writes THIRD_PARTY_NOTICES.txt: the licenses of everything that is in the app.

    nix develop -c cargo metadata --format-version 1 --locked --filter-platform aarch64-apple-darwin | python3 notices.py
"""
import json, os, re, sys

# All from https://github.com/madsmtm/objc2, published without the text of their license.
MISSING = {'block2', 'objc2', 'objc2-encode', 'objc2-event-kit', 'objc2-foundation'}
NAMES = re.compile(r'licen[sc]e|copying|notice|ofl', re.I)

data = json.load(sys.stdin)
packages = {p['id']: p for p in data['packages']}
nodes = {n['id']: n for n in data['resolve']['nodes']}
linked, todo = set(), [data['resolve']['root']]
while todo:
    if (id := todo.pop()) not in linked:
        linked.add(id)
        todo += [d['pkg'] for d in nodes[id]['deps'] if any(k['kind'] is None for k in d['dep_kinds'])]
linked.remove(data['resolve']['root'])

texts = {}
listed = []
for p in sorted((packages[id] for id in linked), key=lambda p: p['name']):
    name = f"{p['name']} {p['version']}"
    listed.append(f"{name}: {p['license']}, {p['repository'] or ''}".rstrip(', '))
    here = os.path.dirname(p['manifest_path'])
    places = [here, here + '/assets', here + '/assets/math']
    if '/rune' in (p['source'] or ''):
        places.append(os.path.dirname(os.path.dirname(here)))
    files = [f'{d}/{f}' for d in places if os.path.isdir(d) for f in sorted(os.listdir(d))
             if NAMES.search(f) and os.path.isfile(f'{d}/{f}')]
    # Where there is a choice, MIT is the one taken.
    if len(files) > 1 and 'MIT' in p['license'] and any('MIT' in f for f in files):
        files = [f for f in files if 'APACHE' not in f and 'UNLICENSE' not in f and 'COPYING' not in f]
    assert files or p['name'] in MISSING, f'{name} has no license text, add it to MISSING'
    for file in files:
        texts.setdefault(open(file, encoding='utf-8').read().strip(), []).append(name)
missing = [f"{packages[id]['name']} {packages[id]['version']}" for id in linked if packages[id]['name'] in MISSING]
mit = open(os.path.dirname(os.path.abspath(__file__)) + '/LICENSE').read().split('\n\n', 2)[2].strip()
font = 'Nunito Sans (font)'
listed.append(f'{font}: OFL-1.1, https://github.com/Fonthausen/NunitoSans')
texts[open(os.path.dirname(os.path.abspath(__file__)) + '/assets/NunitoSans-OFL.txt').read().strip()] = [font]
texts[f'MIT License\n\nCopyright 2026 Mads Marquart\n\n{mit}'] = sorted(missing)

line = '\n\n' + '-' * 80 + '\n\n'
with open(os.path.dirname(os.path.abspath(__file__)) + '/THIRD_PARTY_NOTICES.txt', 'w') as out:
    out.write('Meety contains the following software.\n\n' + '\n'.join(listed))
    for text, names in texts.items():
        out.write(line + ', '.join(names) + '\n\n' + text)
    out.write('\n')
