#!/usr/bin/env python3
"""The licenses of all crates in the programs, for those who get them without the source.

  python3 tools/licenses.py TARGET PACKAGE... > THIRD-PARTY.txt
"""
import json
import re
import subprocess
import sys
from pathlib import Path

target, *roots = sys.argv[1:]
data = json.loads(subprocess.check_output(['cargo', 'metadata', '--format-version', '1', '--locked', '--filter-platform', target]))
packages = {p['id']: p for p in data['packages']}
needs = {n['id']: [d['pkg'] for d in n['deps'] if any(k['kind'] is None for k in d['dep_kinds'])] for n in data['resolve']['nodes']}
todo = [i for i, p in packages.items() if p['name'] in roots and p['source'] is None]
seen = set()
while todo:
    if (i := todo.pop()) not in seen:
        seen.add(i)
        todo += needs[i]


def texts(p):
    return sorted(f for f in Path(p['manifest_path']).parent.rglob('*') if f.is_file() and re.match(r'(?i)(licen[sc]e|copying|notice|copyright)', f.name) and f.suffix not in ('.rs', '.py'))


print('Hermod contains these works of others.')
for p in sorted((packages[i] for i in seen if packages[i]['source']), key=lambda p: p['name']):
    print(f"\n{'=' * 80}\n{p['name']} {p['version']}: {p['license'] or 'see below'}\n{p['repository'] or ''}")
    of = p
    if not texts(p):
        print(f"[no license file in the package; authors: {', '.join(p['authors']) or 'not named'}]")
        # Another package from the same place, with the same license, has it.
        of = next((o for o in packages.values() if o['repository'] == p['repository'] and o['license'] == p['license'] and texts(o)), p)
        if of is not p:
            print(f"[this is the one of {of['name']}, from the same repository]")
    for f in texts(of):
        print(f"\n--- {f.relative_to(Path(of['manifest_path']).parent)}\n{f.read_text(errors='replace').strip()}")
