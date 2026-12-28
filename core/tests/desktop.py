"""Use the windows of a virtual screen in a container, through cua-driver, the client and the core.

  cargo build --release && python3 core/tests/desktop.py FOLDER_OF_CUA_DRIVER
"""
import base64
import re
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from crash import Model, Setup, results

NAME = 'hermod-desktop-test'
DOCKERFILE = """FROM ubuntu:24.04
RUN apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \\
  xvfb openbox dbus-x11 at-spi2-core python3-gi gir1.2-gtk-3.0 fonts-noto-cjk libxtst6 libxi6 libxfixes3 libxrandr2 libxkbcommon0 ca-certificates >/dev/null
"""
APP = """import gi
gi.require_version('Gtk', '3.0')
from gi.repository import Gtk
w = Gtk.Window(title='Orders')
w.set_default_size(500, 400)
b = Gtk.VBox(spacing=6)
w.add(b)
log = Gtk.Label(label='nothing yet')
name = Gtk.Entry(text='old')
name.get_accessible().set_name('Your name')
name.connect('activate', lambda _: log.set_text('sent ' + name.get_text()))
add = Gtk.Button(label='Add')
add.connect('clicked', lambda _: log.set_text('added'))
rows = Gtk.ScrolledWindow(vexpand=True)
inner = Gtk.VBox()
for i in range(60):
    inner.add(Gtk.Label(label=f'row {i}'))
rows.add(inner)
rows.get_vadjustment().connect('value-changed', lambda a: log.set_text('scrolled'))
for x in (name, add, log, rows):
    b.pack_start(x, x is rows, x is rows, 0)
w.show_all()
Gtk.main()
"""
START = """export DISPLAY=:9 LANG=C.UTF-8 PATH=/cua:$PATH CUA_DRIVER_RS_TELEMETRY_ENABLED=0
Xvfb :9 -screen 0 1280x800x24 & sleep 1
eval $(dbus-launch --sh-syntax)
export -p > /env
/usr/libexec/at-spi-bus-launcher --launch-immediately & openbox & sleep 1
python3 /test/app.py & cua-driver serve & sleep infinity
"""


def test(s):
    def do(action, **a):
        chat = s.start_chat([[('desktop', {'action': action, **a})]])
        got = s.wait(chat, 60)
        shown = [p for i in got for p in i['item'].get('pictures', [])]
        return results(got)[0], shown

    until = time.time() + 30
    while 'Orders' not in (got := do('windows')[0]):
        assert time.time() < until, got
        time.sleep(1)
    window = int(re.search(r'window (\d+): Orders', got)[1])
    text, shown = do('look', window=window)
    print(text)
    number = lambda name: re.search(rf'\[(\w+:\d+)\] [\w ]+ "{name}"', text)[1]
    assert 'nothing yet' in text and len(shown) == 1

    # The model gets the picture itself, after the result.
    result, picture = Model.last[-2:]
    assert result['role'] == 'tool' and result['content'].endswith('[its picture follows]') and picture['role'] == 'user', Model.last[-2:]
    sent = base64.b64decode(picture['content'][1]['image_url']['url'].split(',')[1])
    assert sent.startswith(b'\x89PNG') and sent == s.raw(f'/api/pictures/{shown[0]}')

    old = number('Add')
    text, _ = do('click', window=window, element=old)
    assert '"added"' in text, text
    assert 'stale' in do('click', window=window, element=old)[0]
    x, y = map(int, re.search(r'"Your name".* @\((\d+),(\d+)\)', text).groups())
    do('click', window=window, x=x, y=y)
    do('key', window=window, key='Control+a')
    do('type', window=window, text='山田 x')
    text, _ = do('key', window=window, key='Enter')
    assert 'sent 山田 x' in text, text
    text, _ = do('scroll', window=window, direction='down', amount=5, x=200, y=300)
    assert '"scrolled"' in text, text
    assert 'there is no window 5' in do('look', window=5)[0]
    print('windows, elements, places, keys, Japanese text, scrolling; the picture reached the model')

    s.stop_node()
    yaml.write_text(yaml.read_text().replace('- desktop\n', ''))
    s.start_node()
    assert 'does not allow Desktop' in do('look', window=window)[0]
    print('not without the permission of the machine')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory() as d:
        d = Path(d)
        s = Setup(d)
        folder = d / 'test'
        folder.mkdir()
        (folder / 'Dockerfile').write_text(DOCKERFILE)
        (folder / 'app.py').write_text(APP)
        (folder / 'start.sh').write_text(START)
        subprocess.run(['docker', 'build', '-q', '-t', NAME, folder], check=True, stdout=s.log, stderr=s.log)
        subprocess.run(['docker', 'run', '-d', '--rm', '--name', NAME, '-v', f'{folder}:/test:ro', '-v', f'{Path(sys.argv[1]).resolve()}:/cua:ro', NAME, 'bash', '/test/start.sh'], check=True, stdout=s.log)
        driver = d / 'driver'
        driver.write_text(f'#!/bin/bash\nexec docker exec {NAME} bash -c \'. /env; exec cua-driver "$@"\' x "$@"\n')
        driver.chmod(0o755)
        yaml = s.node_home / 'client.yaml'
        yaml.write_text(re.sub(r'desktop_driver: .*', f'desktop_driver: {driver}', re.sub(r'browser_port: \d+', 'browser_port: 0', yaml.read_text())).replace('- terminal\n', '- terminal\n- desktop\n'))
        try:
            s.start_core()
            s.start_node()
            test(s)
        except BaseException:
            s.log.flush()
            print(''.join((d / 'log').read_text().splitlines(True)[-25:]))
            raise
        finally:
            subprocess.run(['docker', 'kill', NAME], stdout=subprocess.DEVNULL)
            s.close()
