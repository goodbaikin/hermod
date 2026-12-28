"""Talk to a real Claude through the `claude` that is signed in here. Do this again when Claude Code was updated.

  cargo build --release && python3 core/tests/claude.py [MODEL]

It uses a little of the limits of the plan.
"""
import http.server
import json
import sys
import tempfile
import threading
import time
from pathlib import Path

from crash import Follower, Setup

MODEL = sys.argv[1] if len(sys.argv) > 1 else 'claude-haiku-5-5'


class Recorder(http.server.BaseHTTPRequestHandler):
    """Keeps what `claude` would send, and refuses it."""
    sent = []

    def do_POST(self):
        Recorder.sent.append(self.rfile.read(int(self.headers['Content-Length'])).decode())
        self.send_response(400)
        self.end_headers()
        self.wfile.write(b'{"type": "error", "error": {"type": "invalid_request_error", "message": "recorded"}}')

    def log_message(self, *_):
        pass


def test(s, work):
    def chat(text, **a):
        id = s.api('POST', '/api/sessions', {'model': f'claude/{MODEL}', 'effort': 'low', **a})['id']
        return id, say(id, text)

    def say(id, text):
        s.api('POST', f'/api/sessions/{id}/messages', {'text': text})

    def replies(got):
        return [i['item'] for i in got if i['item']['kind'] == 'assistant']

    file = work / 'calc.py'
    file.write_text('def add(a, b):\n    return a - b\n')
    id, _ = chat(f'add in {file} is wrong. Correct it, check with python3 that add(2, 3) is right, and answer with the result only.')
    ui = Follower(s, id)
    got = s.wait(id, 180)
    assert 'a + b' in file.read_text() and '5' in got[-1]['item']['text'] and ui.live, got[-1]
    say(id, 'Now run `uname -s` and `nproc` with the terminal, as two calls at once, and tell me both.')
    got = s.wait(id, 120)
    assert max(len(r['calls']) for r in replies(got)) >= 2 and 'Linux' in got[-1]['item']['text']
    print('an edit and a check of it; two calls at once')

    for n in range(8):
        (work / f'p{n}.txt').write_text(' '.join(f'word{n}-{k}' for k in range(400)) + (f'\nNext: p{n + 1}.txt' if n < 7 else '\nThe end. The password is "akatsuki".'))
    id, _ = chat(f'Read {work}/p0.txt with read_file, then the file named in its last line, and so on, one at a time. At the end, answer with the password only.')
    got = s.wait(id, 240)
    used = [(r['usage']['prompt_tokens'], r['usage']['prompt_tokens_details']['cached_tokens']) for r in replies(got)]
    assert 'akatsuki' in got[-1]['item']['text'] and used[-1][1] > used[-1][0] * .7, used
    print(f'the past is read from the cache: {used[-1][1]} of {used[-1][0]} tokens in the last request')
    costs = [r['usage']['cost'] for r in replies(got)]
    assert all(c > 0 for c in costs) and any(r['cost'] >= sum(costs) * .999 for r in s.api('GET', '/api/usage?days=1') if r['session_id'] == id), costs
    print(f'what it would cost through the API: ${sum(costs):.4f}')

    id, _ = chat('Run `sleep 4; echo finished` with the terminal and answer with its output.')
    time.sleep(4)
    s.core.kill()
    s.core.wait()
    s.start_core()
    assert 'finished' in s.wait(id, 120)[-1]['item']['text']
    id, _ = chat('Write out the numbers from 1 to 300 in words.')
    time.sleep(4)
    t = time.time()
    s.api('POST', f'/api/sessions/{id}/stop')
    assert s.wait(id, 20)[-1]['item'] == {'kind': 'notice', 'text': 'Stopped.'} and time.time() - t < 3
    print('the core was killed meanwhile; a reply was stopped')

    id, _ = chat('x', model='claude/claude-nonexistent-9')
    assert 'claude-nonexistent-9' in s.wait(id, 60, 'paused')[-1]['item']['text']
    print('a model that does not exist is named')

    id, _ = chat('Is my address in here?', model=f'recorded/{MODEL}')
    s.wait(id, 60, 'paused')
    sent = [r for r in Recorder.sent if 'Is my address in here?' in r]
    assert sent and not any('userEmail' in r or 'email address is' in r for r in sent), 'claude sends the email address of the account again'
    print('the email address of the account is not sent')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory() as d:
        s = Setup(Path(d))
        config = json.loads(s.config.read_text())
        config['providers']['claude'] = {'type': 'claude_code'}
        recorder = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Recorder)
        threading.Thread(target=recorder.serve_forever, daemon=True).start()
        recorded = Path(d, 'recorded')
        recorded.write_text(f'#!/bin/sh\nANTHROPIC_BASE_URL=http://127.0.0.1:{recorder.server_port} exec claude "$@"\n')
        recorded.chmod(0o755)
        config['providers']['recorded'] = {'type': 'claude_code', 'command': str(recorded)}
        s.config.write_text(json.dumps(config))
        work = Path(d, 'work')
        (work / '.git').mkdir(parents=True)
        try:
            s.start_core()
            s.start_node()
            test(s, work)
        except BaseException:
            s.log.flush()
            print(''.join(Path(d, 'log').read_text().splitlines(True)[-20:]))
            raise
        finally:
            s.close()
