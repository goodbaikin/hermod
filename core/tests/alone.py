"""What goes on without the user: agents, goals, schedules and the memory, while the core is killed again and again.

  cargo build --release && python3 core/tests/alone.py [SEED]
"""
import base64
import http.server
import json
import random
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
from datetime import datetime, timedelta, timezone
from pathlib import Path

from crash import Model, Setup, results

SCRIPTS = {}  # model name -> what it does, given the history


class Actors(Model):
    systems = {}
    tools = {}

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        history = body['messages']
        Actors.systems[body['model']] = history[0]['content']
        Actors.tools[body['model']] = [t['function']['name'] for t in body.get('tools', [])]
        self.answer(SCRIPTS[body['model']](history), len(history))


class Memory(http.server.BaseHTTPRequestHandler):
    kept = {}

    def do_POST(self):
        bank, what = self.path.split('/banks/')[1].split('/', 1)
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        if what == 'memories':
            for i in body['items']:
                Memory.kept[bank, i['document_id']] = i
        out = {'memories': {'success': True}, 'memories/recall': {'results': [{'id': '1', 'text': f"known about {body.get('query')}", 'mentioned_at': '2026-12-01T00:00:00Z'}]}, 'reflect': {'text': 'thought about it'}}[what]
        self.send_response(200)
        self.end_headers()
        self.wfile.write(json.dumps(out).encode())

    def log_message(self, *_):
        pass


class ChatGPT(http.server.BaseHTTPRequestHandler):
    """Signs in, lets the login end soon, and answers as Codex' API does."""
    asked, refreshed, polled, limit = [], [], 0, False

    @staticmethod
    def token(n, seconds):
        part = lambda v: base64.urlsafe_b64encode(json.dumps(v).encode()).decode().rstrip('=')
        return f"{part({'alg': 'none'})}.{part({'n': n, 'exp': time.time() + seconds, 'https://api.openai.com/auth': {'chatgpt_account_id': 'acct'}})}.x"

    def reply(self, body, status=200, kind='application/json'):
        self.send_response(status)
        self.send_header('Content-Type', kind)
        self.end_headers()
        self.wfile.write(body if isinstance(body, bytes) else json.dumps(body).encode())

    def do_GET(self):
        assert self.path.startswith('/codex/models?client_version=') and self.headers['ChatGPT-Account-ID'] == 'acct'
        self.reply({'models': [{'slug': 'gpt', 'context_window': 9000}]})

    def do_POST(self):
        raw = self.rfile.read(int(self.headers['Content-Length'])).decode()
        if self.path.endswith('/usercode'):
            return self.reply({'user_code': 'ABCD-1234', 'device_auth_id': 'd', 'interval': '0'})
        if self.path.endswith('/deviceauth/token'):
            ChatGPT.polled += 1
            return self.reply({'authorization_code': 'c', 'code_verifier': 'v'} if ChatGPT.polled > 2 else {}, 200 if ChatGPT.polled > 2 else 403)
        if self.path == '/oauth/token':
            form = urllib.parse.parse_qs(raw)
            if form['grant_type'] == ['authorization_code']:
                return self.reply({'access_token': self.token(0, 60), 'refresh_token': 'r0'})
            ChatGPT.refreshed.append(form['refresh_token'][0])
            n = len(ChatGPT.refreshed)
            return self.reply({'access_token': self.token(n, 3600), 'refresh_token': f'r{n}'})
        body = json.loads(raw)
        ChatGPT.asked.append(body)
        n = json.loads(base64.urlsafe_b64decode(self.headers['Authorization'].split('.')[1] + '=='))['n']
        if n < 2:  # not as good as it says it is
            return self.reply({'detail': 'expired'}, 401)
        if ChatGPT.limit:
            return self.reply({'error': {'type': 'usage_limit_reached', 'resets_at': 1798400000}}, 429)
        thought = {'type': 'reasoning', 'id': 'rs_1', 'encrypted_content': 'secret', 'summary': [{'type': 'summary_text', 'text': 'I think'}]}
        done = body['input'][-1]['type'] == 'function_call_output'
        item = {'type': 'message', 'id': 'm', 'role': 'assistant', 'content': [{'type': 'output_text', 'text': 'It said ' + body['input'][-1]['output']}]} if done else \
            {'type': 'function_call', 'id': 'f', 'call_id': 'call_1', 'name': 'terminal', 'arguments': '{"command": "echo hello"}'}
        events = [{'type': 'response.reasoning_summary_text.delta', 'delta': 'I think'}, {'type': 'response.output_item.done', 'item': thought}, {'type': 'response.output_item.done', 'item': item},
                  {'type': 'response.completed', 'response': {'usage': {'input_tokens': 10, 'output_tokens': 2, 'input_tokens_details': {'cached_tokens': 4}}}}]
        self.reply(''.join(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n" for e in events).encode(), kind='text/event-stream')

    log_message = Memory.log_message


def said(history, role='user'):
    return [m['content'] for m in history if m['role'] == role]


def until(what, seconds=20):
    end = time.time() + seconds
    while not (got := what()):
        assert time.time() < end, 'that did not happen in time'
        time.sleep(.05)
    return got


def killing(s, done, least=2):
    """Kill the core at random moments until `done`."""
    kills, end = 0, time.time() + 60
    while kills < least or not done():
        assert time.time() < end, 'it never came to an end'
        time.sleep(random.uniform(.15, .9))
        s.core.kill()
        s.core.wait()
        s.start_core()
        kills += 1
        time.sleep(random.uniform(.1, .5))
    return kills


def chat(s, model, text, **more):
    id = s.api('POST', '/api/sessions', {'model': f'fake/{model}', **more})['id']
    s.api('POST', f'/api/sessions/{id}/messages', {'text': text})
    return id


def state(s, id):
    return s.api('GET', f'/api/sessions/{id}')['state']


def items(s, id, kind=None):
    return [i['item'] for i in s.api('GET', f'/api/sessions/{id}/items') if kind in (None, i['item']['kind'])]


def agents(s, folder):
    log, repo = folder / 'log', folder / 'repo'
    subprocess.run(f'git init -q {repo} && cd {repo} && git -c user.name=a -c user.email=a@b commit -q --allow-empty -m x', shell=True, check=True)

    def boss(h):
        calls = [c['function']['name'] for m in h if m['role'] == 'assistant' for c in m.get('tool_calls', [])]
        told = [t for t in said(h) if t.startswith('[From agent')]
        if not calls:
            return [('agent_spawn', {'task': 'one', 'model': 'fake/worker'}), ('agent_spawn', {'task': 'two', 'model': 'fake/worker', 'worktree': True, 'workdir': str(repo)})]
        if len(calls) == 2:
            return [('terminal', {'command': f'echo boss >> {log}'})]
        asked = [t for t in told if 'which way?' in t]
        if asked and 'agent_send' not in calls:
            return [('agent_send', {'agent': asked[0].split()[2].rstrip('.'), 'text': 'left'})]
        return f"heard {len([t for t in told if 'result of' in t])}"

    def worker(h):
        task = said(h)[0].split('\n')[0]
        n = sum(m['role'] == 'assistant' for m in h)
        if n < 3:
            return [('terminal', {'command': f'sleep .2; echo {task}-{n} >> {log}; git rev-parse --abbrev-ref HEAD 2>/dev/null; true'})]
        if task == 'one' and n == 3:
            return [('agent_send', {'text': 'which way?'})]
        if task == 'one' and 'left' not in said(h):
            return 'I wait for an answer.'
        return f'result of {task}'

    SCRIPTS.update(boss=boss, worker=worker)
    id = chat(s, 'boss', 'go')
    kills = killing(s, lambda: state(s, id) == 'idle' and items(s, id)[-1].get('text', '').strip() == 'heard 2')
    lines = log.read_text().split()
    assert sorted(lines) == sorted(['boss', *(f'{t}-{n}' for t in ('one', 'two') for n in range(3))]), lines
    told = [i['content'].strip() for i in items(s, id, 'agent')]
    # Whether it had to wait depends on how soon the answer came.
    assert sorted(t for t in told if t != 'I wait for an answer.') == ['result of one', 'result of two', 'which way?'] and len(told) <= 4, told
    one, two = sorted(s.api('GET', f'/api/sessions/{id}/agents'), key=lambda a: a['title'])
    assert (one['kind'], one['parent'], two['workdir']) == ('agent', id, f"{repo}-{two['id'][:8]}")
    assert results(s.api('GET', f"/api/sessions/{two['id']}/items"))[0].strip() == f"hermod/{two['id'][:8]}"
    assert 'agent_spawn' not in Actors.tools['worker'] and 'agent_send' in Actors.tools['worker'] and 'agent_spawn' in Actors.tools['boss']
    assert id in [c['id'] for c in s.api('GET', '/api/sessions')] and one['id'] not in [c['id'] for c in s.api('GET', '/api/sessions')]
    print(f'agents: two worked beside their boss, one asked and was answered; core killed {kills} times, each command and each message once')

    # Stopping one stops those that work for it, and they do not wake it again.
    SCRIPTS.update(boss=lambda h: 'waiting' if len(h) > 2 else [('agent_spawn', {'task': 'long', 'model': 'fake/worker', 'tools': ['mcp__hermod__terminal']})], worker=lambda h: [('terminal', {'command': 'exec sleep 96.5'})])
    id = chat(s, 'boss', 'go')
    until(lambda: subprocess.run(['pgrep', '-f', 'sleep 96.5'], capture_output=True).returncode == 0)
    until(lambda: state(s, id) == 'idle')
    child, = s.api('GET', f'/api/sessions/{id}/agents')
    s.api('POST', f'/api/sessions/{id}/stop')
    until(lambda: state(s, child['id']) == 'idle')
    time.sleep(.3)
    assert subprocess.run(['pgrep', '-f', 'sleep 96.5'], capture_output=True).returncode == 1 and state(s, id) == 'idle' and not items(s, id, 'agent')
    s.api('DELETE', f'/api/sessions/{id}', status=204)
    s.api('GET', f"/api/sessions/{child['id']}", status=404)
    print('agents: stopped and deleted with the chat that started them')


def goals(s, folder):
    log = folder / 'goal-log'
    verdicts = []

    def worker(h):
        rounds = 1 + sum('It is not reached yet' in t for t in said(h))
        if h[-1]['role'] == 'user' and 'command has ended' not in h[-1]['content']:
            return [('terminal', {'command': f'sleep .4; echo {rounds} >> {log}', 'background': rounds == 2})]
        return f'did {rounds}'

    def judge(h):
        reply = said(h)[0].split('<reply>')[1]
        verdicts.append(reply.split()[1])
        return 'Well: {"state": "%s", "reason": "it is so"}' % ('reached' if 'did 3' in reply else 'more')

    SCRIPTS.update(goalie=worker, judge=judge)
    id = s.api('POST', '/api/sessions', {'model': 'fake/goalie'})['id']
    s.api('PUT', f'/api/sessions/{id}/goal', {'text': 'count to three'})
    kills = killing(s, lambda: s.api('GET', f'/api/sessions/{id}')['goal']['state'] == 'reached')
    until(lambda: state(s, id) == 'idle')
    goal = s.api('GET', f'/api/sessions/{id}')['goal']
    assert log.read_text().split() == ['1', '2', '3'] and goal['rounds'] == 3 and len(items(s, id, 'goal')) == 2, (log.read_text(), goal)
    assert items(s, id, 'notice')[-1]['text'] == 'Goal reached: it is so'
    # Round two ran in the background: its first reply came before the end of that, and was not judged.
    assert len(items(s, id, 'job')) == 1 and sum(i['kind'] == 'assistant' and i['text'].strip() == 'did 2' for i in items(s, id)) == 2
    print(f'goal: reached after three rounds, one of them in the background; core killed {kills} times')

    SCRIPTS['judge'] = lambda h: '{"state": "blocked", "reason": "needs a key"}'
    SCRIPTS['goalie'] = lambda h: 'I need a key'
    s.api('PUT', f'/api/sessions/{id}/goal', {'text': 'open the door'})
    until(lambda: s.api('GET', f'/api/sessions/{id}')['goal']['state'] == 'paused')
    until(lambda: state(s, id) == 'idle')
    assert 'needs a key' in items(s, id, 'notice')[-1]['text']


def titles(s, folder):
    asked, go = [], threading.Event()

    def namer(h):
        asked.append(said(h)[0])
        go.wait(10)
        return 'Sure: {"title": "Baking bread"}'

    title = lambda id: s.api('GET', f'/api/sessions/{id}')['title']
    SCRIPTS.update(baker=lambda h: 'Use flour.', namer=namer)
    # The core dies while the title is made; the next reply is another chance.
    id = chat(s, 'baker', 'how do I bake?\nI have an oven')
    until(lambda: asked)
    assert state(s, id) == 'idle' and title(id) == 'how do I bake?' and 'I have an oven' in asked[0] and 'Use flour.' in asked[0]
    s.core.kill()
    s.core.wait()
    s.start_core()
    go.set()
    s.api('POST', f'/api/sessions/{id}/messages', {'text': 'and then?'})
    until(lambda: title(id) == 'Baking bread')
    until(lambda: state(s, id) == 'idle')
    # Once it has one, it is not asked for again.
    n = len(asked)
    s.api('POST', f'/api/sessions/{id}/messages', {'text': 'thanks'})
    until(lambda: len(items(s, id, 'assistant')) == 3 and state(s, id) == 'idle')
    time.sleep(.3)
    assert len(asked) == n
    # What the user calls it meanwhile stays.
    go.clear()
    id = chat(s, 'baker', 'how do I bake?')
    until(lambda: len(asked) > n)
    s.api('PATCH', f'/api/sessions/{id}', {'title': 'mine'})
    go.set()
    time.sleep(.5)
    assert title(id) == 'mine'
    SCRIPTS['namer'] = lambda h: '{}'
    print('titles: made after a reply, again after a crash, and never in place of one from the user')


def questions(s, folder):
    SCRIPTS['asker'] = lambda h: f"you said {h[-1]['content']}" if h[-1]['role'] != 'user' or len(h) > 2 else [('clarify', {'question': 'Red or blue?', 'choices': ['red', 'blue']})]
    id = chat(s, 'asker', 'go')
    call = until(lambda: next((i['calls'][0] for i in items(s, id, 'assistant')), None))
    s.core.kill()
    s.core.wait()
    s.start_core()
    time.sleep(.5)
    assert state(s, id) == 'running'
    s.api('POST', f"/api/calls/{call['id']}/answer", {'text': 'blue'}, status=204)
    until(lambda: state(s, id) == 'idle')
    assert items(s, id)[-1]['text'].strip() == 'you said blue'
    s.api('POST', f"/api/calls/{call['id']}/answer", {'text': 'red'}, status=404)
    id = chat(s, 'asker', 'go')
    until(lambda: items(s, id, 'assistant'))
    s.api('POST', f'/api/sessions/{id}/messages', {'text': 'neither, green'})
    until(lambda: state(s, id) == 'idle')
    assert items(s, id)[-1]['text'].strip() == 'you said neither, green' and 'wrote a message instead' in items(s, id, 'tool_result')[0]['content']
    print('question: waited through a crash; answered, and passed over by a message')


def schedules(s, folder):
    log = folder / 'schedule-log'
    soon = lambda n: (datetime.now(timezone.utc) + timedelta(seconds=n)).isoformat()
    SCRIPTS['clerk'] = lambda h: 'planned' if h[-1]['role'] == 'tool' else [('schedule', {'action': 'add', 'when': soon(1.5), 'task': 'write', 'model': 'fake/writer', 'title': 'by the model'})]
    SCRIPTS['writer'] = lambda h: 'written' if h[-1]['role'] == 'tool' else [('terminal', {'command': f'echo model >> {log}'})]
    chat(s, 'clerk', 'go')
    until(lambda: s.api('GET', '/api/schedules'))
    s.api('POST', '/api/schedules', {'plan': soon(2), 'task': f'echo command >> {log}; echo shown', 'command': True}, status=201)
    s.api('POST', '/api/schedules', {'plan': 'at noon', 'task': 'x'}, status=400)
    s.core.kill()
    s.core.wait()
    time.sleep(3)  # both are due while nobody is there
    s.start_core()
    until(lambda: log.exists() and sorted(log.read_text().split()) == ['command', 'model'])
    kills = killing(s, lambda: all(c['state'] == 'idle' for c in s.api('GET', '/api/sessions')))
    assert sorted(log.read_text().split()) == ['command', 'model']
    model, command = s.api('GET', '/api/schedules')
    assert model['next'] is None and model['title'] == 'by the model' and items(s, model['last_session'])[-1]['text'].strip() == 'written'
    ran = s.api('GET', f"/api/sessions/{command['last_session']}")
    assert (ran['kind'], items(s, ran['id'])[-1]['content'].strip()) == ('command', 'shown')
    again = s.api('POST', f"/api/schedules/{command['id']}/run")['session_id']
    until(lambda: state(s, again) == 'idle')
    assert log.read_text().split().count('command') == 2
    for one in (model, command):
        s.api('DELETE', f"/api/schedules/{one['id']}", status=204)
    print(f'schedules: made up for once after the core was away; core killed {kills} times')


def knowledge(s, folder):
    head = '---\nname: baking\ndescription: Use when baking bread.\n---\nFold it.'
    steps = [[('memory', {'action': 'add', 'target': 'user', 'text': 'Likes rye.'}), ('skill_manage', {'action': 'create', 'name': 'baking', 'content': head})],
             [('recall', {'query': 'bread'}), ('retain', {'text': 'The oven is slow.'}), ('todo', {'todos': [{'content': 'bake', 'status': 'done'}]}), ('node_list', {}), ('session_search', {'query': 'oven temperature'})],
             [('skill_view', {'name': 'baking'}), ('reflect', {'query': 'why'}), ('execute_code', {'code': 'import os\nprint(sum(range(5)), os.getcwd())'})]]
    SCRIPTS['baker'] = lambda h: steps[n] if (n := sum(m['role'] == 'assistant' for m in h)) < len(steps) else 'baked. ' + 'The oven needs ten more minutes than any recipe says. ' * 10
    SCRIPTS['digester'] = lambda h: '```json\n{"facts": ["The oven needs ten more minutes."]}\n```'
    id = chat(s, 'baker', 'What is the right oven temperature?', workdir=str(folder))
    until(lambda: state(s, id) == 'idle')
    answers = {i['call_id']: i['content'] for i in items(s, id, 'tool_result')}
    got = {c['name']: answers[c['id']] for i in items(s, id, 'assistant') for c in i['calls']}
    assert '- known about bread (2026-12-01)' in got['recall'] and got['reflect'] == 'thought about it' and 'Fold it.' in got['skill_view'] and '- box: linux' in got['node_list'] and 'right oven' in got['session_search'], got
    assert got['execute_code'] == f'10 {folder}\n', got
    assert s.api('GET', f'/api/sessions/{id}')['todo'] == [{'content': 'bake', 'status': 'done'}]
    id = chat(s, 'baker', 'again')
    until(lambda: state(s, id) == 'idle')
    system = Actors.systems['baker']
    assert '- Likes rye.' in system and '- baking: Use when baking bread.' in system and 'box: linux, allows' in system, system

    until(lambda: any(k[1].startswith('digest-') for k in Memory.kept), 30)
    fact = next(v for k, v in Memory.kept.items() if k[1].startswith('digest-'))
    assert fact['strategy'] == 'digest' and fact['content'] == 'The oven needs ten more minutes.' and any(v['content'] == 'The oven is slow.' for v in Memory.kept.values())
    digests = lambda: [k for k in Memory.kept if k[1].startswith('digest-')]
    until(lambda: len(digests()) == 2, 30)  # the other long chat too
    s.core.kill()
    s.core.wait()
    s.start_core()
    time.sleep(4)
    assert len(digests()) == 2, 'digested twice'
    seen = s.api('GET', '/api/audit?node=box&limit=1000')
    assert len(seen) == len({a['call_id'] for a in seen}) > 8 and any('schedule-log' in a['arguments'] and a['ended'] for a in seen)
    print('knowledge: notes and a skill reached the next chat; the memory was asked and fed; every command is on record')


def a_chatgpt_plan(s, folder):
    assert 'ABCD-1234' in (told := s.run('login', 'codex')) and told.strip().endswith('Signed in.')
    kept = s.home / 'codex.json'
    assert kept.stat().st_mode & 0o777 == 0o600
    id = s.api('POST', '/api/sessions', {'model': 'codex/gpt', 'effort': 'high'})['id']
    s.api('POST', f'/api/sessions/{id}/messages', {'text': 'go'})
    until(lambda: state(s, id) == 'idle')
    got = items(s, id)
    assert got[-1]['text'] == 'It said hello\n' and got[-1]['reasoning'] == 'I think' and got[-1]['usage']['prompt_tokens_details']['cached_tokens'] == 4, got
    # The first token was about to end, the second was refused though it looked good.
    assert ChatGPT.refreshed == ['r0', 'r1'] and json.loads(kept.read_text())['refresh_token'] == 'r2'
    last = ChatGPT.asked[-1]
    assert [i['type'] for i in last['input']] == ['message', 'reasoning', 'function_call', 'function_call_output'] and last['input'][1]['encrypted_content'] == 'secret' and 'id' not in last['input'][1]
    assert last['store'] is False and last['reasoning'] == {'summary': 'auto', 'effort': 'high'} and last['prompt_cache_key'] == ChatGPT.asked[0]['prompt_cache_key']
    ChatGPT.limit = True
    s.api('POST', f'/api/sessions/{id}/messages', {'text': 'more'})
    until(lambda: state(s, id) == 'paused')
    assert 'free again at 2026-12-2' in items(s, id)[-1]['text']
    print('a ChatGPT plan: signed in, renewed twice, thoughts sent back, and a limit that is named')


if __name__ == '__main__':
    seed = int(sys.argv[1]) if len(sys.argv) > 1 else random.randrange(1000)
    print('seed', seed)
    random.seed(seed)
    memory = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Memory)
    threading.Thread(target=memory.serve_forever, daemon=True).start()
    chatgpt = http.server.ThreadingHTTPServer(('127.0.0.1', 0), ChatGPT)
    threading.Thread(target=chatgpt.serve_forever, daemon=True).start()
    with tempfile.TemporaryDirectory() as d:
        s = Setup(Path(d), Actors, memory={'url': f'http://127.0.0.1:{memory.server_port}'}, digest={'model': 'fake/digester', 'idle_hours': .001},
                  defaults={'model': 'fake/writer', 'title_model': 'fake/namer', 'goals': {'model': 'fake/judge'}}, profiles={'default': {'node': 'box', 'memory_bank': 'mine'}})
        config = json.loads(s.config.read_text())
        config['providers']['codex'] = {'type': 'codex', 'base_url': f'http://127.0.0.1:{chatgpt.server_port}/codex', 'auth_url': f'http://127.0.0.1:{chatgpt.server_port}'}
        s.config.write_text(json.dumps(config))
        s.log = (Path(d) / 'log-core').open('w')
        SCRIPTS['digester'] = lambda h: '{"facts": []}'
        SCRIPTS['namer'] = lambda h: '{}'
        try:
            s.start_core()
            s.start_node()
            for test in (agents, goals, titles, questions, schedules, knowledge, a_chatgpt_plan):
                test(s, Path(d))
        except BaseException:
            s.log.flush()
            print(''.join((Path(d) / 'log-core').read_text().splitlines(True)[-25:]))
            raise
        finally:
            s.close()
