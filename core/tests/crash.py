"""Kill the core, the connection and the node while a chat works, and check that nothing is lost or done twice.

  cargo build --release && python3 core/tests/crash.py [SEED]
"""
import base64
import http.client
import http.server
import json
import os
import random
import signal
import socket
import sqlite3
import ssl
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

BUILT = Path(__file__).resolve().parents[2] / 'target/release'
CORE, CLIENT = BUILT / 'hermod-core', BUILT / 'hermod-client'


class Model(http.server.BaseHTTPRequestHandler):
    """Answers from the history alone, slowly enough to be killed in the middle."""
    plan = []
    requests = 0
    last = None
    broken = 0
    limit = 12_000  # tokens
    summaries = 0
    refused = 0

    def do_POST(self):
        history = json.loads(self.rfile.read(int(self.headers['Content-Length'])))['messages']
        if history[0]['content'].startswith('You summarise'):
            Model.summaries += 1
            assert len(history) == 2 and '<chat>' in history[1]['content']
            return self.answer(f'SUMMARY-{Model.summaries}')
        Model.requests += 1
        if sum(len(json.dumps(m, ensure_ascii=False)) for m in history) / 4 > Model.limit:
            Model.refused += 1
            self.send_response(400)
            self.end_headers()
            return self.wfile.write(b'{"error": {"message": "This endpoint\'s maximum context length is exceeded"}}')
        Model.last = history
        asked = [m for m in history if m['role'] == 'assistant']
        for m in asked:  # what a real API rejects
            ids = [c['id'] for c in m.get('tool_calls', [])]
            at = history.index(m)
            assert [x.get('tool_call_id') for x in history[at + 1:at + 1 + len(ids)]] == ids, 'results do not follow their calls'
        # By the last call, not by their number: a summary takes some away.
        done = 1 + int(asked[-1]['tool_calls'][0]['id'].split('_')[1]) if asked and asked[-1].get('tool_calls') else len(asked)
        self.answer(Model.plan[done] if done < len(Model.plan) else 'All done.', done)

    def answer(self, step, done=0):
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        try:
            if isinstance(step, str):
                for word in step.split(' '):
                    self.chunk({'content': word + ' '})
            else:
                for n, (name, arguments) in enumerate(step):
                    text = json.dumps(arguments)
                    self.chunk({'tool_calls': [{'index': n, 'id': f'call_{done}_{n}', 'function': {'name': name, 'arguments': ''}}]})
                    for part in (text[:9], text[9:]):
                        self.chunk({'tool_calls': [{'index': n, 'function': {'arguments': part}}]})
            self.chunk({}, 'stop' if isinstance(step, str) else 'tool_calls')
            self.wfile.write(b'data: [DONE]\n\n')
        except OSError:
            Model.broken += 1

    def chunk(self, delta, finish=None):
        self.wfile.write(b'data: ' + json.dumps({'choices': [{'delta': delta, 'finish_reason': finish}]}).encode() + b'\n\n')
        self.wfile.flush()
        time.sleep(.03)

    def log_message(self, *_):
        pass


class Setup:
    def __init__(self, folder, model=None, **more):
        self.home, self.node_home, self.ui = folder / 'core', folder / 'node', folder / 'ui'
        self.home.mkdir()
        model = http.server.ThreadingHTTPServer(('127.0.0.1', 0), model or Model)
        threading.Thread(target=model.serve_forever, daemon=True).start()
        self.port = 20000 + random.randrange(20000)
        self.config = self.home / 'hermod.yaml'
        self.config.write_text(json.dumps({
            'max_restarts': 1000,
            'listen': f'127.0.0.1:{self.port}', 'defaults': {'model': 'fake/model'}, 'profiles': {'default': {'node': 'box'}},
            'providers': {'fake': {'type': 'openai', 'context': 12_000, 'base_url': f'http://127.0.0.1:{model.server_port}/v1'}}, **more}))
        core = self.run('fingerprint').strip()
        for role, name, home in (('node', 'box', self.node_home), ('ui', 'ui', self.ui)):
            # The UI needs a key too, and the client can make one.
            mine = subprocess.run([CLIENT, '--home', home, 'join', f'127.0.0.1:{self.port}', core], check=True, capture_output=True, text=True).stdout
            self.run('trust', role, name, mine.strip())
        self.tls = ssl.create_default_context(cafile=self.home / 'core.crt')
        self.tls.check_hostname = False
        self.tls.load_cert_chain(self.ui / 'client.crt', self.ui / 'client.key')
        self.log = (folder / 'log').open('w')
        self.core = self.node = None

    def run(self, *a):
        return subprocess.run([CORE, '--home', self.home, *a], check=True, capture_output=True, text=True).stdout

    def start_core(self):
        self.core = subprocess.Popen([CORE, '--home', self.home, 'serve'], stdout=self.log, stderr=self.log)

    def stop_node(self):
        self.node.terminate()
        self.node.wait()

    def raw(self, path):
        c = http.client.HTTPSConnection('127.0.0.1', self.port, context=self.tls, timeout=10)
        c.request('GET', path)
        r = c.getresponse()
        assert r.status == 200, r.status
        return r.read()

    def start_node(self):
        self.node = subprocess.Popen([CLIENT, '--home', self.node_home, 'run'], stdout=self.log, stderr=self.log)

    def api(self, method, path, body=None, status=None):
        while True:
            try:
                c = http.client.HTTPSConnection('127.0.0.1', self.port, context=self.tls, timeout=10)
                c.request(method, path, body if body is None or isinstance(body, bytes) else json.dumps(body), {'Content-Type': 'application/json'})
                r = c.getresponse()
                data = r.read()
                assert r.status == status if status else r.status < 300, (r.status, data)
                return json.loads(data) if data else None
            except (OSError, http.client.HTTPException):
                time.sleep(.05)

    def system_of(self, chat):
        return {'role': 'system', 'content': sqlite3.connect(self.home / 'hermod.db').execute('SELECT system FROM sessions WHERE id = ?', [chat]).fetchone()[0]}

    def wait(self, chat, seconds, state='idle'):
        until = time.time() + seconds
        while time.time() < until:
            got = self.api('GET', f'/api/sessions/{chat}')
            if got['state'] == state:
                return self.api('GET', f'/api/sessions/{chat}/items')
            time.sleep(.1)
        raise AssertionError(f'not {state} after {seconds}s: {got} {self.api("GET", f"/api/sessions/{chat}/items")[-2:]}')

    def start_chat(self, plan):
        Model.plan = plan
        chat = self.api('POST', '/api/sessions', {})['id']
        self.api('POST', f'/api/sessions/{chat}/messages', {'text': 'go'})
        return chat

    def close(self):
        for p in (self.core, self.node):
            if p and p.poll() is None:
                p.kill()
                p.wait()


class Follower(threading.Thread):
    """A UI: follows one chat, connects again whenever it is cut off, and keeps what it was told."""

    def __init__(self, s, chat):
        super().__init__(daemon=True)
        self.s, self.chat, self.items, self.last, self.text, self.output, self.connections, self.live = s, chat, {}, 0, '', {}, 0, 0
        self.start()

    def run(self):
        while True:
            try:
                c = http.client.HTTPSConnection('127.0.0.1', self.s.port, context=self.s.tls, timeout=30)
                c.request('GET', f'/api/sessions/{self.chat}/events', headers={'Last-Event-ID': str(self.last)})
                r, kind = c.getresponse(), None
                assert r.status == 200, r.read()
                self.connections += 1
                for line in r:
                    name, _, value = line.decode().rstrip('\n').partition(': ')
                    if name == 'event':
                        kind = value
                    elif name == 'data':
                        self.take(kind, json.loads(value))
            except (OSError, http.client.HTTPException):
                time.sleep(.05)

    def take(self, kind, d):
        if kind == 'now':
            self.text, self.output = d['text'], d['outputs']
        elif kind == 'text':
            self.text += d['text']
            self.live += 1
        elif kind == 'restart':
            self.text = ''
        elif kind == 'output':
            self.output[d['call_id']] = self.output.get(d['call_id'], '') + d['text']
            self.live += 1
        elif kind == 'item':
            item = d['item']
            if d['id'] not in self.items and item['kind'] == 'assistant':
                assert item['text'].startswith(self.text), (item['text'], self.text)
            if d['id'] not in self.items and item['kind'] == 'tool_result':
                shown = self.output.pop(item['call_id'], '')
                assert item['content'].startswith(shown), (item['content'], shown)
            if item['kind'] == 'assistant':
                self.text = ''
            self.items[d['id']], self.last = item, max(self.last, d['id'])


def results(got):
    return [i['item']['content'] for i in got if i['item']['kind'] == 'tool_result']


def mark(folder, name, seconds):
    return ('terminal', {'command': f'echo start-{name} >> {folder}/marks; for i in 1 2 3 4; do echo {name}$i; sleep {seconds / 4}; done; echo end-{name} >> {folder}/marks'})


def core_killed_over_and_over(s, folder):
    names = [f's{i}' for i in range(12)]
    chat = s.start_chat([[mark(folder, n, random.uniform(.1, 1.5))] for n in names[:4]] + [[mark(folder, n, random.uniform(.2, 2)) for n in names[4:9]]] \
        + [[('write_file', {'path': f'{folder}/w', 'content': 'x\n'})], [('read_file', {'path': f'{folder}/w'})]] + [[mark(folder, n, .5)] for n in names[9:]])
    ui = Follower(s, chat)
    kills = 0
    while s.api('GET', f'/api/sessions/{chat}')['state'] != 'idle':
        time.sleep(random.uniform(.05, 1.2))
        s.core.send_signal(signal.SIGKILL)
        s.core.wait()
        kills += 1
        s.start_core()
        assert kills < 200
    got = s.wait(chat, 5)
    marks = Path(folder, 'marks').read_text().split()
    assert sorted(marks) == sorted([f'{e}-{n}' for n in names for e in ('start', 'end')]), marks
    out = results(got)
    for n in names:
        assert out.count(''.join(f'{n}{i}\n' for i in range(1, 5))) == 1, (n, out)
    assert '[lines 1-1 of 1]\nx\n' in out, out
    kinds = [i['item']['kind'] for i in got]
    assert kinds.count('assistant') == len(Model.plan) + 1 and kinds.count('tool_result') == len(names) + 2 and 'notice' not in kinds, kinds
    print(f'core killed {kills} times: {len(names)} commands each ran once, all output complete, {Model.requests} model calls for {len(Model.plan) + 1} replies')
    until = time.time() + 5
    while ui.items != {i['id']: i['item'] for i in got} and time.time() < until:
        time.sleep(.05)
    assert ui.items == {i['id']: i['item'] for i in got}
    assert ui.live and not ui.text and not ui.output, (ui.live, ui.text, ui.output)
    print(f'a UI that followed all of it ({ui.connections} connections, {ui.live} live pieces) has the same history')


def core_down_while_the_command_ends(s, folder):
    Path(folder, 'marks').unlink()
    chat = s.start_chat([[mark(folder, 'away', 1)]])
    while not Path(folder, 'marks').exists():
        time.sleep(.02)
    s.core.kill()
    s.core.wait()
    time.sleep(2)
    assert Path(folder, 'marks').read_text() == 'start-away\nend-away\n'
    s.start_core()
    assert results(s.wait(chat, 20)) == ['away1\naway2\naway3\naway4\n']
    print('command that ended while the core was down: result delivered afterwards')


def node_killed(s, folder):
    Path(folder, 'marks').unlink()
    chat = s.start_chat([[mark(folder, 'lost', 3)]])
    while not Path(folder, 'marks').exists():
        time.sleep(.02)
    s.node.kill()
    s.node.wait()
    s.start_node()
    out = results(s.wait(chat, 30))
    assert len(out) == 1 and 'result unknown' in out[0], out
    time.sleep(3)
    assert Path(folder, 'marks').read_text().count('start-lost') == 1
    print('node killed: reported as unknown, not run again')


def stopped_by_the_user(s, folder):
    chat = s.start_chat([[('terminal', {'command': 'echo here; exec sleep 95.4'})]])
    while subprocess.run(['pgrep', '-fx', 'sleep 95.4'], capture_output=True).returncode:
        time.sleep(.05)
    s.api('POST', f'/api/sessions/{chat}/stop')
    got = s.wait(chat, 10)
    assert results(got) == ['here\n[stopped by the user]'], results(got)
    assert subprocess.run(['pgrep', '-fx', 'sleep 95.4'], capture_output=True).returncode
    s.api('POST', f'/api/sessions/{chat}/messages', {'text': 'go on'})
    assert s.wait(chat, 10)[-1]['item']['text'] == 'All done. '
    print('stop: the command was killed, and the chat went on with the next message')


def core_that_dies_on_one_chat(s, folder):
    chat = s.start_chat([[('terminal', {'command': 'sleep 8'})]])
    time.sleep(1)
    s.config.write_text(s.config.read_text().replace('1000', '5'))
    for _ in range(6):
        s.core.kill()
        s.core.wait()
        s.start_core()
        s.api('GET', '/api/status')
    assert 'Paused' in s.wait(chat, 5, 'paused')[-1]['item']['text']
    assert s.api('POST', f'/api/sessions/{chat}/resume') == {'resumed': True}
    assert results(s.wait(chat, 20)) == ['[no output]']
    print('no progress in 5 restarts: paused, and the finished command was still collected afterwards')


class WebSocket:
    """Just enough of one for terminals and recordings."""

    def __init__(self, s, path):
        self.sock = s.tls.wrap_socket(socket.create_connection(('127.0.0.1', s.port), 10))
        self.sock.sendall(f'GET /api/nodes/box/{path} HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n'
                          'Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n'.encode())
        self.file = self.sock.makefile('rb')
        assert b' 101 ' in self.file.readline()
        while self.file.readline() != b'\r\n':
            pass
        self.seen = ''

    def send(self, data, binary=True):
        data = data.encode()
        self.sock.sendall(bytes([0x82 if binary else 0x81, 0x80 | len(data), 0, 0, 0, 0]) + data)

    def frame(self):
        kind, size = self.file.read(2)
        size = int.from_bytes(self.file.read(2)) if size == 126 else int.from_bytes(self.file.read(8)) if size == 127 else size
        return kind & 15, self.file.read(size)

    def until(self, text):
        while text not in self.seen:
            self.seen += self.frame()[1].decode(errors='replace')


def a_terminal(s, folder):
    a = WebSocket(s, 'terminals/one?columns=120&rows=30')
    a.send('cd /; X=kept; echo ready-$((1+1))\n')
    a.until('ready-2')
    s.core.kill()
    s.core.wait()
    s.start_core()
    s.api('GET', '/api/status')
    while not s.api('GET', '/api/status')['nodes']:
        time.sleep(.05)
    b = WebSocket(s, 'terminals/one?columns=120&rows=30')
    b.until('ready-2')
    b.send('{"columns": 77, "rows": 20}', binary=False)
    b.send('echo $X-$PWD-$(tput cols)\n')
    b.until('kept-/-77')
    b.send('exit 3\n')
    b.until('{"ended":3}')
    print('terminal: the same shell and screen after the core was killed')


def a_chat_longer_than_the_model_can_read(s, folder):
    Path(folder, 'marks').unlink()
    line = 'x' * 100
    chat = s.start_chat([[('terminal', {'command': f"cd '{folder}'; echo {n} >> marks; for i in $(seq 20); do echo {line}; done"})] for n in range(40)])
    ui, kills = Follower(s, chat), 0
    while s.api('GET', f'/api/sessions/{chat}')['state'] != 'idle':
        time.sleep(random.uniform(.5, 1.5))
        s.core.kill()
        s.core.wait()
        s.start_core()
        kills += 1
    got = s.wait(chat, 30)
    kinds = [i['item']['kind'] for i in got]
    assert Path(folder, 'marks').read_text().split() == [str(n) for n in range(40)]
    assert got[-1]['item']['text'].strip() == 'All done.' and kinds.count('tool_result') == 40 and not Model.refused
    assert kinds.count('summary') >= 2 and Model.last[1]['content'] == 'go' and f'SUMMARY-' in Model.last[2]['content'], Model.last[:3]
    until = time.time() + 5
    while ui.items != {i['id']: i['item'] for i in got} and time.time() < until:
        time.sleep(.05)
    assert ui.items == {i['id']: i['item'] for i in got}

    # A model that takes less than it is said to.
    before, Model.limit = kinds.count('summary'), 5_000
    s.api('POST', f'/api/sessions/{chat}/messages', {'text': 'and more'})
    got = s.wait(chat, 30)
    more = [i['item']['kind'] for i in got].count('summary') - before
    assert Model.refused in (1, 2) and more > 1 and got[-1]['item']['text'].strip() == 'All done.', (Model.refused, more)
    Model.limit = 12_000
    print(f'a chat of three times what the model can read: {before} summaries, core killed {kills} times, 40 commands once each; and {more} more for a model that takes less than it says, which refused {Model.refused} time(s)')


def background_commands(s, folder):
    told = lambda: json.dumps(Model.last, ensure_ascii=False)
    file = Path(folder, 'in-order')
    chat = s.start_chat([[('terminal', {'command': f"echo begun; while [ ! -e '{folder}/go' ]; do sleep .1; done; echo {{1..3}}; echo ran >> '{file}'", 'background': True})]])
    got = s.wait(chat, 10)
    assert results(got)[0].startswith('[started in the background as ')
    job, = s.api('GET', f'/api/sessions/{chat}/jobs')
    while 'begun' not in s.api('GET', f"/api/jobs/{job['call_id']}")['output']:
        time.sleep(.05)

    # It ends while neither the core runs nor the node is connected.
    s.core.kill()
    s.core.wait()
    Path(folder, 'go').touch()
    time.sleep(1)
    assert file.read_text() == 'ran\n'
    s.start_core()
    until = time.time() + 15
    while not (got := s.api('GET', f'/api/sessions/{chat}/items'))[-1]['item'].get('text', '').startswith('All done') or got[-2]['item']['kind'] != 'job':
        assert time.time() < until, got
        time.sleep(.1)
    assert got[-2]['item']['content'].endswith('begun\n1 2 3\nran'.replace('\nran', '\n')) and 'This is not from the user' in told()
    assert s.api('GET', f'/api/sessions/{chat}/jobs') == [] and file.read_text() == 'ran\n'

    # The model looks at one and stops it, and is not told of that again.
    Path(folder, 'go').unlink()
    chat = s.start_chat([[('terminal', {'command': 'echo up; exec sleep 97.5', 'background': True})], [('terminal', {'command': 'sleep .5'})], [('jobs', {'action': 'list'})], [('jobs', {'action': 'stop', 'id': 'nope'})]])
    got = results(s.wait(chat, 15))
    name = got[0].split(' as ')[1].split('.')[0]
    assert got[2].startswith(f'{name} on box, for ') and 'exec sleep 97.5' in got[2] and 'no command nope' in got[3], got
    chat2 = s.start_chat([[('jobs', {'action': 'output', 'id': name})]])
    assert 'no command' in results(s.wait(chat2, 10))[0]  # another chat's
    s.api('POST', f"/api/jobs/{s.api('GET', f'/api/sessions/{chat}/jobs')[0]['call_id']}/stop")
    until = time.time() + 10
    while (got := s.api('GET', f'/api/sessions/{chat}/items'))[-2]['item']['kind'] != 'job':
        assert time.time() < until, got
        time.sleep(.1)
    assert 'stopped by the user' in got[-2]['item']['content'] and subprocess.run(['pgrep', '-f', 'sleep 97.5']).returncode == 1

    # An edit and a test of it, asked for at once.
    chat = s.start_chat([[('terminal', {'command': f"sleep .5; cat '{file}'"}), ('write_file', {'path': str(file), 'content': 'new\n'}), ('terminal', {'command': f"cat '{file}'"})]])
    got = {i['item']['call_id']: i['item']['content'] for i in s.wait(chat, 10) if i['item']['kind'] == 'tool_result'}
    calls = [c['id'] for c in s.api('GET', f'/api/sessions/{chat}/items')[1]['item']['calls']]
    assert [got[c].split('\n')[0] for c in calls] == ['ran', f'M {file}', 'new'], got
    print('background: told of the end, though the core was away then; seen and stopped; calls that change files keep their order')


def for_a_ui(s, folder):
    chat = s.start_chat([[('terminal', {'command': 'echo one'})]])
    s.wait(chat, 10)
    png = base64.b64decode('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==')
    seen = s.api('POST', f'/api/sessions/{chat}/pictures', png, 201)['id']
    s.api('POST', f'/api/sessions/{chat}/pictures', b'nonsense', 400)
    s.api('POST', f'/api/sessions/{chat}/messages', {'text': 'look', 'pictures': ['nope']}, 400)
    s.api('POST', f'/api/sessions/{chat}/messages', {'text': 'look', 'pictures': [seen]})
    got = s.wait(chat, 10)
    assert got[-2]['item'] == {'kind': 'user', 'text': 'look', 'pictures': [seen]}
    assert Model.last[-1]['content'][0]['image_url']['url'].startswith('data:image/png;base64,iVBOR') and Model.last[-1]['content'][1]['text'] == 'look'

    ids = [i['id'] for i in got]
    assert [i['id'] for i in s.api('GET', f'/api/sessions/{chat}/items?limit=2&before={ids[-1]}')] == ids[-3:-1]
    s.api('POST', f'/api/sessions/{chat}/fork', {'item': ids[0]}, 400)
    fork = s.api('POST', f'/api/sessions/{chat}/fork', {'item': ids[3], 'title': 'another way'}, 201)
    assert [i['item']['kind'] for i in s.api('GET', f"/api/sessions/{fork['id']}/items")] == ['user', 'assistant', 'tool_result', 'assistant'] and fork['title'] == 'another way' and fork['state'] == 'idle'
    s.api('POST', f"/api/sessions/{fork['id']}/messages", {'text': 'on'})
    s.wait(fork['id'], 10)
    assert Model.last[0] == s.system_of(chat) and len(s.api('GET', f'/api/sessions/{chat}/items')) == len(ids)
    assert s.api('POST', f'/api/sessions/{chat}/ask', {'text': 'by the way?'})['text'].strip() == 'All done.' and 'by the way?' in Model.last[-1]['content']
    assert len(s.api('GET', f'/api/sessions/{chat}/items')) == len(ids)
    fill = s.api('GET', f'/api/sessions/{chat}/context')
    assert fill['size'] == 12_000 and 0 < fill['used'] < 12_000
    hit, = s.api('GET', f'/api/search?session={chat}&q=look')
    assert (hit['item_id'], hit['kind']) == (ids[-2], 'user')
    assert any(u['session_id'] == chat and u['replies'] == 3 and u['model'] == 'fake/model' for u in s.api('GET', '/api/usage?days=1'))
    assert s.api('GET', '/api/models')[0]['provider'] == 'fake' and s.api('GET', '/api/limits') == []
    assert s.api('POST', '/api/sessions', {'digest': False}, 201)['digest'] is False

    # Who watches all chats hears of a question.
    chat = s.start_chat([[('clarify', {'question': 'which?'})]])
    until = time.time() + 10
    while not s.api('GET', f'/api/sessions/{chat}')['asking']:
        assert time.time() < until
        time.sleep(.05)
    call = s.api('GET', f'/api/sessions/{chat}/items')[-1]['item']['calls'][0]['id']
    s.api('POST', f'/api/calls/{call}/answer', {'text': 'this'})
    s.wait(chat, 10)
    assert not s.api('GET', f'/api/sessions/{chat}')['asking']
    print('for a UI: pictures, forks, asides, pages of the history, usage and open questions')


def the_rest_of_the_api(s, folder):
    def refused(status, *a):
        try:
            s.api(*a)
        except AssertionError as e:
            assert e.args[0][0] == status and json.loads(e.args[0][1])['error'], e
        else:
            raise AssertionError(f'{a} was not refused')

    chat = s.start_chat([[('terminal', {'command': 'echo begun; sleep 1; echo 値'})]])
    for _ in range(2):  # sent twice by a UI that saw no answer
        s.api('POST', f'/api/sessions/{chat}/messages', {'text': '設定を確認', 'key': 'k1'})
    refused(409, 'DELETE', f'/api/sessions/{chat}')
    got = s.wait(chat, 10)
    assert [i['item']['text'] for i in got if i['item']['kind'] == 'user'] == ['go', '設定を確認']
    assert s.api('PATCH', f'/api/sessions/{chat}', {'title': 'A title'})['title'] == 'A title'
    assert s.api('GET', '/api/sessions?limit=1')[0]['id'] == chat
    hit, = s.api('GET', '/api/search?q=%E8%A8%AD%E5%AE%9A')
    assert (hit['session_id'], hit['title'], hit['text']) == (chat, 'A title', '設定を確認')
    refused(400, 'PATCH', f'/api/sessions/{chat}', {'model': 'nope/x'})
    refused(422, 'POST', '/api/sessions', {'colour': 'red'})
    refused(404, 'GET', '/api/sessions/none/items')
    refused(404, 'GET', '/api/none')
    s.api('DELETE', f'/api/sessions/{chat}')
    refused(404, 'GET', f'/api/sessions/{chat}')
    assert s.api('GET', '/api/search?q=%E8%A8%AD%E5%AE%9A') == []

    box, = s.api('GET', '/api/nodes')
    assert box['name'] == 'box' and box['connected']
    refused(409, 'POST', '/api/nodes', {'name': 'box', 'fingerprint': '0' * 64})
    chat = s.start_chat([[('terminal', {'command': 'for i in 1 2 3 4 5 6; do echo $i; sleep .5; done'})]])
    ui = Follower(s, chat)
    while not ui.output:
        time.sleep(.05)
    s.api('DELETE', '/api/nodes/box')
    time.sleep(.5)
    seen = dict(ui.output)
    time.sleep(1.5)
    assert ui.output == seen and s.api('GET', '/api/status')['nodes'] == []
    s.api('POST', '/api/nodes', {'name': 'box', 'fingerprint': box['fingerprint']})
    assert results(s.wait(chat, 10)) == ['1\n2\n3\n4\n5\n6\n']
    print('api: messages once, search, delete, errors; a removed node is cut off at once and goes on when trusted again')


if __name__ == '__main__':
    random.seed(int(sys.argv[1]) if len(sys.argv) > 1 else 1)
    with tempfile.TemporaryDirectory() as d:
        s = Setup(Path(d))
        try:
            s.start_core()
            s.start_node()
            for test in (core_killed_over_and_over, core_down_while_the_command_ends, node_killed, stopped_by_the_user, a_terminal, a_chat_longer_than_the_model_can_read, background_commands, for_a_ui, the_rest_of_the_api, core_that_dies_on_one_chat):
                test(s, d)
        except BaseException:
            s.log.flush()
            print(''.join(Path(d, 'log').read_text().splitlines(True)[-40:]))
            raise
        finally:
            s.close()
