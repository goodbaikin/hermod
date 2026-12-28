"""Drive a real Chromium through its extension, the client and the core.

  cargo build --release && python3 core/tests/browser.py CHROMIUM [--visible]

Google Chrome will not do: it takes no extensions from the command line.
"""
import http.server
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

from crash import Model, Setup, results

EXTENSION = Path(__file__).resolve().parents[2] / 'client/extension'
PORT = 18799  # not the usual one, which a client on this machine may have

MAIN = """<!doctype html><title>Main page</title><h1>Orders</h1><p>There are <b>3</b> orders.</p>
<ul><li>first</li><li>second</li></ul><table><tr><th>Name<th>Price<tr><td>Tea<td>300</table>
<a href="/slow">Details</a> <a href="/other" target="_blank">In a new tab</a>
<form onsubmit="event.preventDefault(); say('sent ' + who.value)"><label>Your name <input id=who value=old></label></form>
<label><input type=checkbox onchange="say('checked ' + this.checked)"> I agree</label>
<select aria-label=Size onchange="say('size ' + value)"><option>Small<option>Large</select>
<input type=date aria-label=Day onchange="say('day ' + value)"><input type=password aria-label=Secret value=hunter2>
<div contenteditable aria-label=Notes role=textbox oninput="say('notes ' + innerText)">draft</div>
<button onclick="setTimeout(() => say('added later'), 200)">Add</button>
<button onclick="alert('Careful'); say('after the alert')">Warn</button>
<button onclick="say(confirm('Delete it?') ? 'deleted' : 'kept')">Delete</button>
<div style="position:relative;width:200px"><button onclick="say('hidden one')">Covered</button><div id=cover style="position:absolute;inset:0;background:#eee">Cookies?</div></div>
<my-box></my-box><iframe srcdoc="<button onclick='this.textContent=`pressed`'>Inside</button>"></iframe>
<div style="height:3000px"></div><button onclick="say('far down')">Bottom</button><div id=log></div>
<script>const say = t => log.append(Object.assign(document.createElement('p'), {textContent: t}));
customElements.define('my-box', class extends HTMLElement { connectedCallback() { this.attachShadow({mode: 'open'}).innerHTML = '<button>In the shadow</button>'; this.shadowRoot.firstChild.onclick = () => say('shadow') } })</script>"""


class Site(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path.startswith('/slow'):
            time.sleep(2)
        body = {'/': MAIN, '/long': '<title>Long</title>' + ''.join(f'<p>line {n}</p>' for n in range(4000))}.get(self.path, f'<title>Other</title><p>This is {self.path}')
        self.send_response(200)
        self.send_header('Content-Type', 'text/html; charset=utf-8')
        self.end_headers()
        self.wfile.write(body.encode())

    def log_message(self, *a):
        pass


def test(s, site):
    def do(action, **a):
        chat = s.start_chat([[('browser', {'action': action, **a})]])
        return results(s.wait(chat, 60))[0]

    until = time.time() + 20
    while 'no tab is shared' not in (got := do('tabs')):
        assert 'not connected' in got and time.time() < until, got
        time.sleep(.3)

    assert 'This is /slow' in do('open', url=site + 'slow')
    assert 'ERR_CONNECTION_REFUSED' in do('open', url='http://127.0.0.1:18798/')
    assert len(do('tabs').splitlines()) == 1
    page = do('open', url=site)
    print(page)
    tab = int(re.match(r'tab (\d+): Main page', page)[1])
    number = lambda name: int(re.search(rf'\[(\d+) \w+ "{name}"', page)[1])
    for part in ('# Orders', 'There are 3 orders.', '- first\n- second', '| Tea | 300', 'link "Details" -> /slow]', '= "old"', 'In the shadow', 'Inside'):
        assert part in page, part
    assert 'hunter2' not in page
    assert f'tab {tab}: Main page' in do('tabs')

    def click(name, **a):
        return do('click', tab=tab, element=number(name), **a)

    assert '[new on the page]\nadded later' in (got := click('Add')), got
    assert (got := click('Warn')) and '[the page showed: Careful]' in got and 'after the alert' in got, got
    assert (got := click('Delete')) and 'Delete it? (answered no' in got and 'kept' in got, got
    assert (got := click('Delete', accept=True)) and 'answered yes' in got and 'deleted' in got, got
    assert (got := click('Covered')) and 'got the click: <div id=cover> Cookies?' in got and 'hidden one' not in got, got
    assert 'checked true' in click('I agree')
    assert 'shadow' in click('In the shadow')
    assert 'pressed' in click('Inside')
    assert 'far down' in click('Bottom')
    write = lambda name, text, **a: do('type', tab=tab, element=number(name), text=text, **a)
    assert 'sent 山田' in write('Your name', '山田', submit=True)
    assert 'size Large' in write('Size', 'Large')
    assert 'there are: Small, Large' in write('Size', 'Huge')
    assert 'day 2027-01-02' in write('Day', '2027-01-02')
    assert 'notes new text' in write('Notes', 'new text')
    assert 'nothing can be typed' in write('Add', 'x')
    assert '[1,2]' in do('eval', tab=tab, script='const a = await Promise.resolve([1, 2]); a')
    assert 'ReferenceError' in do('eval', tab=tab, script='nope()')
    print('all kinds of elements, dialogs and scripts')

    chat = s.start_chat([[('browser', {'action': 'picture', 'tab': tab})]])
    shown, = [p for i in s.wait(chat, 60) for p in i['item'].get('pictures', [])]
    picture = s.raw(f'/api/pictures/{shown}')
    assert picture.startswith(b'\xff\xd8\xff') and Model.last[-1]['content'][1]['image_url']['url'].startswith('data:image/jpeg;base64,')
    file = s.node_home / 'a.jpg'
    file.write_bytes(picture)
    chat = s.start_chat([[('read_file', {'path': str(file)})]])
    got = s.wait(chat, 10)
    assert results(got) == ['[image/jpeg]'] and s.raw(f"/api/pictures/{got[2]['item']['pictures'][0]}") == picture
    print('a picture of a tab, and one from a file')

    got = click('In a new tab')
    other = int(re.search(r'\[a new tab opened\] tab (\d+): ', got)[1])
    assert 'This is /other' in do('read', tab=other)
    do('close', tab=other)
    assert 'not shared' in do('read', tab=other)
    print('a tab that a click opened')

    t = time.time()
    got = click('Details')
    assert 'This is /slow' in got and time.time() - t > 2, got
    assert 'not on the page any more' in click('Add')
    print('a link to a slow page is waited for')

    chat = s.start_chat([[('browser', {'action': 'goto', 'tab': tab, 'url': site + 'slow2'})]])
    time.sleep(.8)
    s.core.kill()
    s.core.wait()
    time.sleep(3)
    s.start_core()
    assert 'This is /slow2' in results(s.wait(chat, 20))[0]
    print('the core was killed while a page loaded: the page came afterwards')

    first = do('goto', tab=tab, url=site + 'long')
    rest = do('read', tab=tab, offset=int(re.search(r'read on with offset (\d+)', first)[1]))
    assert 'line 0\n' in first and 'line 3000' not in first and rest.splitlines()[1].strip(), rest[:200]
    assert 'only http' in do('goto', tab=tab, url='file:///etc/passwd')
    assert 'ERR_CONNECTION_REFUSED' in do('goto', tab=tab, url='http://127.0.0.1:18798/')
    print('long pages in parts, and what cannot be opened')

    # A browser of its own, which the user does not see.
    page = do('open', url=site, own=True)
    tab = int(re.match(r'tab (-\d+): Main page', page)[1])
    assert '# Orders' in page and 'link "Details" -> /slow]' in page
    assert '[new on the page]\nadded later' in (got := click('Add')), got
    assert (got := click('Delete', accept=True)) and 'deleted' in got, got
    assert 'sent 山田' in write('Your name', '山田', submit=True)
    got = click('In a new tab')
    other = int(re.search(r'\[a new tab opened\] tab (-\d+): ', got)[1])
    assert 'This is /other' in do('read', tab=other)
    assert f'tab {tab}: Main page' in (got := do('tabs')) and f'tab {other}: ' in got
    do('close', tab=other)
    assert 'there is no tab' in do('read', tab=other)
    chat = s.start_chat([[('web_extract', {'url': site + 'long', 'offset': 20000})]])  # there is no Blood Browser
    assert (got := results(s.wait(chat, 60))[0]).startswith('[read with a browser on box]') and 'line 0\n' not in got and 'line 3999' in got, got[:300]
    s.stop_node()
    time.sleep(1)  # its helpers end by themselves
    left = subprocess.run(['pgrep', '-af', r'^\S*chrome .*user-data-dir=\S*hermod-browser-'], capture_output=True, text=True).stdout
    assert not left, left
    s.start_node()
    print('a browser of its own')


if __name__ == '__main__':
    site = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Site)
    threading.Thread(target=site.serve_forever, daemon=True).start()
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as d:
        s = Setup(Path(d), blood_browser=['not-there'])
        yaml = s.node_home / 'client.yaml'
        yaml.write_text(re.sub(r'browser_port: \d+', f'browser_port: {PORT}', yaml.read_text()) + f'own_browser: [{sys.argv[1]}, --no-sandbox]\n')
        extension = Path(d, 'extension')
        shutil.copytree(EXTENSION, extension)
        script = extension / 'background.js'
        script.write_text(script.read_text().replace('18793', str(PORT)))
        chrome = subprocess.Popen([sys.argv[1], *([] if '--visible' in sys.argv else ['--headless=new']), '--no-sandbox', '--no-first-run', f'--user-data-dir={d}/profile', f'--load-extension={extension}', 'about:blank'],
                                  stdout=s.log, stderr=s.log)
        try:
            s.start_core()
            s.start_node()
            test(s, f'http://127.0.0.1:{site.server_port}/')
        except BaseException:
            s.log.flush()
            print(''.join(Path(d, 'log').read_text().splitlines(True)[-25:]))
            raise
        finally:
            chrome.terminate()
            chrome.wait()
            s.close()
