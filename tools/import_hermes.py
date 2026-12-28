#!/usr/bin/env python3
"""Take the chats of Hermes Agent over into Hermod.

  python3 tools/import_hermes.py [--from ~/.hermes] [--to ~/.hermod] [--profile OLD=NEW]... [--only ID]... [--again] [--map FILE]

Hermes is only read. Chats keep their ids, times and titles, and can go on: they get the node and the model of their
profile. Those of a profile that Hermod does not have go to `default`. Run it again to fetch what is new; with --again,
chats that went on in Hermes are taken over anew, unless they went on in Hermod too. The core may run meanwhile.

Output of tools is cut to 20,000 characters, so keep the old state.db if you want all of it. Imported chats count as
read by the long memory. --map writes which old message became which entry.
"""
import argparse
import json
import re
import sqlite3
import sys
from pathlib import Path

LONGEST = 20_000
KINDS = {'cron': 'schedule', 'subagent': 'agent', 'meeting-assist': 'chat', **dict.fromkeys(['webui', 'web', 'cli', 'tui', 'local', 'api_server', 'telegram', 'discord', 'slack'], 'chat')}
SUMMARY = ('[CONTEXT COMPACTION', '[PRIOR CONTEXT')
NOISE = ('[Your active task list was preserved', "You've reached the maximum number of tool-calling")


def cut(text):
    if len(text) <= LONGEST:
        return text
    return f'{text[:LONGEST // 2]}\n[{len(text) - LONGEST} characters are left out here]\n{text[-LONGEST // 2:]}'


def result(text):
    """What a tool said, without the JSON around it."""
    try:
        d = json.loads(text)
    except ValueError:
        return cut(text)
    if not isinstance(d, dict):
        return cut(text)
    said = next((d[k] for k in ('output', 'content', 'result', 'diff') if isinstance(d.get(k), str)), None)
    if said is None:
        return cut(json.dumps(d, ensure_ascii=False))
    if d.get('error'):
        said += f"\n[failed] {d['error']}"
    elif d.get('exit_code'):
        said += f"\n[exit code {d['exit_code']}]"
    return cut(said)


def said_by_user(m):
    """A user message as an entry; Hermes also put its own notes there."""
    text = m['content'] or ''
    if text.startswith(NOISE) or not text.strip():
        return None
    if text.startswith('[Continuing toward your standing goal]'):
        return {'kind': 'goal', 'text': text}
    if text.startswith('[OUT-OF-BAND USER MESSAGE'):
        text = re.sub(r'^\[OUT-OF-BAND USER MESSAGE[^\]]*\]\n|\n?\[/OUT-OF-BAND USER MESSAGE\]\s*$', '', text)
    if done := re.match(r'\[IMPORTANT: Background process \S+ .*?exit code (-?\d+)\)\.?\nCommand: (.*?)\n(?:Output:\n)?(.*?)\]?\s*$', text, re.S):
        return {'kind': 'job', 'call_id': m['uid'], 'content': cut(f'$ {done[2]}\n{done[3]}\n[exit code {done[1]}]')}
    if m['display_kind'] in ('process_complete', 'async_delegation_complete'):
        return {'kind': 'job', 'call_id': m['uid'], 'content': cut(text)}
    return {'kind': 'user', 'text': text}


def calls_of(m):
    try:
        return [c for c in json.loads(m['tool_calls'] or '[]') if isinstance(c, dict) and c.get('function')]
    except ValueError:
        return []


def history(rows):
    """The messages in order, each once and in its longest form, and the summary that stands for those before it.

    When Hermes summarised a chat, it copied what it kept: the old rows stay as `compacted` or as neither that nor
    `active`, and tool output in the copies is shorter. What is neither and has no copy was rewound."""
    for m in rows:
        m['calls'], m['uid'] = calls_of(m), f"{m['session_id']}-{m['id']}"
        m['summary'] = bool(m['_compressed_summary']) or (m['content'] or '').startswith(SUMMARY)
    if not any(m['compacted'] or m['summary'] for m in rows):
        return [m for m in rows if m['active']], None, set()

    def key(m):
        if m['role'] == 'tool':
            return 'tool', m['tool_call_id'], m['timestamp']
        return m['role'], m['timestamp'], (m['calls'][0].get('id') if m['calls'] else (m['content'] or '')[:200])

    alive = {key(m) for m in rows if (m['active'] or m['compacted']) and not m['summary']}
    merged = {(m['role'], m['timestamp']) for m in rows if m['summary']}  # a summary may have been put before a reply
    groups = {}
    for m in rows:
        if not m['summary'] and (key(m) in alive or (m['role'], m['timestamp']) in merged):
            groups.setdefault(key(m), []).append(m)
    out = [max(g, key=lambda m: len(m['content'] or '')) | {'id': g[0]['id'], 'same': {m['id'] for m in g}} for g in groups.values()]
    out.sort(key=lambda m: m['id'])
    last = next((m for m in reversed(rows) if m['summary'] and m['active']), None)
    after = {key(m) for m in rows if last and m['active'] and not m['summary'] and m['id'] > last['id']}
    return out, last and last['content'], after and {id(m) for m in out if key(m) in after}


def entries(rows):
    """(message, entry) in the order Hermod wants: every call has exactly one result, right after its reply."""
    messages, summary, after = history(rows)
    results = {}
    for m in messages:
        if m['role'] == 'tool':
            results.setdefault(m['tool_call_id'], []).append(m)
    for m in messages:
        if summary and id(m) in after and m['role'] != 'tool':
            yield m, {'kind': 'summary', 'text': summary}
            summary = None
        if m['display_kind'] == 'hidden' or m['role'] not in ('user', 'assistant'):
            continue
        if m['role'] == 'user':
            if entry := said_by_user(m):
                yield m, entry
            continue
        if m['display_kind'] == 'failed_turn':
            yield m, {'kind': 'notice', 'text': m['content'] or 'Failed.'}
            continue
        calls = [{'id': f"{m['uid']}-{n}", 'model_id': re.sub(r'[^A-Za-z0-9_-]', '_', str(c.get('id') or n))[:64], 'name': re.sub(r'[^A-Za-z0-9_-]', '_', c['function'].get('name') or 'unknown')[:64],
                  'arguments': arguments(c['function'].get('arguments'))} for n, c in enumerate(m['calls'])]
        if not calls and not (m['content'] or '').strip():
            continue
        yield m, {'kind': 'assistant', 'text': m['content'] or '', 'reasoning': cut(m['reasoning'] or m['reasoning_content'] or ''), 'calls': calls, 'usage': {'model': m['model']}}
        for mine, c in zip(calls, m['calls']):
            waiting = results.get(c.get('id')) or []
            answer = next((x for x in waiting if x['id'] > m['id']), None)
            if answer:
                waiting.remove(answer)
            yield answer or m, {'kind': 'tool_result', 'call_id': mine['id'], 'content': result(answer['content'] or '') if answer else '[result unknown] It was not recorded.'}


def arguments(a):
    """Always a JSON object, as providers want it."""
    try:
        return json.dumps(d, ensure_ascii=False) if isinstance(d := json.loads(a) if isinstance(a, str) else a, dict) else '{}'
    except ValueError:
        return json.dumps({'text': a}, ensure_ascii=False)


def read(path, profile):
    """The chats of one state.db: (row, messages)."""
    db = sqlite3.connect(f'file:{path}?mode=ro', uri=True)
    db.row_factory = sqlite3.Row
    db.execute('BEGIN')
    for s in db.execute('SELECT * FROM sessions ORDER BY started_at').fetchall():
        s = dict(s)
        if s['source'] in KINDS:
            s['of'] = profile or s.get('profile') or s.get('profile_name') or 'default'
            yield s, lambda id=s['id'], model=s['model']: [dict(m) | {'model': model} for m in db.execute('SELECT * FROM messages WHERE session_id = ? ORDER BY id', [id])]


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument('--from', dest='source', type=Path, default=Path.home() / '.hermes')
    p.add_argument('--to', type=Path, default=Path.home() / '.hermod')
    p.add_argument('--profile', action='append', default=[])
    p.add_argument('--only', action='append', default=[])
    p.add_argument('--again', action='store_true')
    p.add_argument('--map', type=Path)
    a = p.parse_args()
    try:
        import yaml
        config = yaml.safe_load((a.to / 'hermod.yaml').read_text())
    except ImportError:
        sys.exit('PyYAML is missing: pip install pyyaml')
    profiles, names = config['profiles'], dict(x.split('=', 1) for x in a.profile)
    new = sqlite3.connect(a.to / 'hermod.db', timeout=60, isolation_level=None)
    new.execute('PRAGMA foreign_keys = ON')
    sources = [(a.source / 'state.db', None), *((d / 'state.db', d.name) for d in sorted((a.source / 'profiles').glob('*')))]
    count, where = {'chats': 0, 'entries': 0, 'known': 0, 'empty': 0}, {}
    for path, profile in sources:
        if not path.exists():
            continue
        for s, messages in read(path, profile):
            if a.only and s['id'] not in a.only:
                continue
            old = new.execute('SELECT updated, (SELECT max(id) FROM items WHERE session_id = sessions.id), (SELECT upto FROM digests WHERE session_id = sessions.id), state FROM sessions WHERE id = ?', [s['id']]).fetchone()
            rows = None
            if old:
                # Everything in it came from here, and Hermes has more by now.
                rows = messages() if a.again and old[1] == old[2] and old[3] == 'idle' else []
                if not rows or max((m['timestamp'] for m, _ in entries(rows)), default=0) <= old[0]:
                    count['known'] += 1
                    continue
            made = list(entries(rows or messages()))
            if not any(e['kind'] in ('user', 'assistant') for _, e in made):
                count['empty'] += 1
                continue
            name = names.get(s['of'], s['of'])
            name = name if name in profiles else 'default'
            kind = KINDS[s['source']]
            first = next((e['text'] for _, e in made if e['kind'] == 'user'), '')
            title = s['title'] or ' '.join(first.split())[:60] or None
            new.execute('BEGIN IMMEDIATE')
            if old:
                new.execute('DELETE FROM said WHERE rowid IN (SELECT id FROM items WHERE session_id = ?)', [s['id']])
                new.execute('DELETE FROM items WHERE session_id = ?', [s['id']])
                new.execute('UPDATE sessions SET title = ?, updated = ? WHERE id = ?', [title, max(m['timestamp'] for m, _ in made), s['id']])
            else:
                parent = s['parent_session_id'] if kind == 'agent' else None
                if parent and not new.execute('SELECT 1 FROM sessions WHERE id = ?', [parent]).fetchone():
                    parent = None
                q = profiles[name] or {}
                new.execute('INSERT INTO sessions(id, profile_id, title, model, effort, node, system, kind, parent, depth, silent, digest, created, updated) VALUES(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 1, ?, ?, ?)',
                            [s['id'], name, title, q.get('model') or config['defaults']['model'], q.get('effort') or config['defaults'].get('effort'), q['node'], '', kind, parent, int(kind == 'agent'),
                             int(s['source'] != 'meeting-assist'), s['started_at'], max(m['timestamp'] for m, _ in made)])
            ids, last = {}, 0
            for m, e in made:
                if e['kind'] == 'summary':  # it stands for all before the next entry
                    e['from'] = new.execute("SELECT seq + 2 FROM sqlite_sequence WHERE name = 'items'").fetchone()[0]
                last = new.execute('INSERT INTO items(session_id, body, created) VALUES(?, ?, ?)', [s['id'], json.dumps(e, ensure_ascii=False), m['timestamp']]).lastrowid
                if e['kind'] in ('user', 'assistant') and e['text']:
                    new.execute('INSERT INTO said(rowid, text) VALUES(?, ?)', [last, e['text']])
                if e['kind'] != 'summary':
                    ids.update(dict.fromkeys(m.get('same', {m['id']}), last))
            new.execute('INSERT OR REPLACE INTO digests(session_id, upto) VALUES(?, ?)', [s['id'], last])
            new.execute('COMMIT')
            where[s['id']] = ids
            count['chats'] += 1
            count['entries'] += len(made)
    if a.map:
        a.map.write_text(json.dumps(where))
    print(', '.join(f'{v} {k}' for k, v in count.items()))


if __name__ == '__main__':
    main()
