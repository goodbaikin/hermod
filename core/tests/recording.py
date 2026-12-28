"""Record from virtual audio devices in a container, through the client and the core.

  cargo build --release && python3 core/tests/recording.py [--wine]

With --wine it is the client for Windows, built by client/test-windows.sh, that records. A voice goes to a virtual microphone; "a video" plays on a virtual speaker, whose sound the microphone hears too.
"""
import json
import math
import random
import re
import socket
import struct
import subprocess
import sys
import tempfile
import time
import wave
from pathlib import Path

from crash import CLIENT, Setup, WebSocket

WINE = '--wine' in sys.argv
NAME = 'hermod-recording-test' + '-wine' * WINE
if WINE:
    CLIENT = CLIENT.parents[1] / 'x86_64-pc-windows-gnullvm/release/hermod-client.exe'
DOCKERFILE = """FROM ubuntu:26.04
RUN apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends pulseaudio pulseaudio-utils procps PACKAGES >/dev/null
ENV WINEDEBUG=-all WINEPREFIX=/wine
RUN [ -z "PACKAGES" ] || (wineboot -i; while pgrep wineserver; do sleep 1; done)
"""
START = """export XDG_RUNTIME_DIR=/tmp/run PULSE_SERVER=unix:/tmp/sound; mkdir -p -m 700 $XDG_RUNTIME_DIR
pulseaudio --system=false --exit-idle-time=-1 -n -L 'module-native-protocol-unix socket=/tmp/sound auth-anonymous=1' -L 'module-null-sink sink_name=speaker rate=48000' -L 'module-null-sink sink_name=air' \\
  -L 'module-remap-source master=air.monitor source_name=mic' -L 'module-loopback source=speaker.monitor sink=air latency_msec=60' &
sleep 2
pactl set-default-sink speaker; pactl set-default-source mic
pactl set-sink-input-volume "$(pactl list short sink-inputs | head -1 | cut -f1)" 25%
RUN --home /home/node run & sleep infinity
"""


def sound(path, parts, seed):
    """Noise shaped like syllables: (seconds, level)."""
    r = random.Random(seed)
    data = bytearray()
    for seconds, level in parts:
        for _ in range(round(seconds * 5)):
            on = level * (1 if r.random() > .3 else .1)
            data += b''.join(struct.pack('<h', int(max(-1, min(1, r.gauss(0, on))) * 32767)) for _ in range(3200))
    with wave.open(str(path), 'wb') as w:
        w.setparams((1, 2, 16000, 0, 'NONE', ''))
        w.writeframes(data)


def level(pcm):
    s = struct.unpack(f'<{len(pcm) // 2}h', pcm)
    return math.sqrt(sum(x * x for x in s) / max(1, len(s))) / 32768


class Recording(WebSocket):
    def __init__(self, s, name, sources, have=0):
        super().__init__(s, f'recordings/{name}?sources={sources}&have={have}')
        self.sock.settimeout(30)

    def next(self):
        """An utterance as (about, audio, played), or a state; None at the end."""
        while True:
            kind, data = self.frame()
            if kind == 8:
                return None
            if kind == 1:
                about = json.loads(data)
                assert 'error' not in about, about
                if 'utterance' not in about:
                    return about
                sound = self.frame()[1]
                assert len(sound) == about['audio'] + about['played']
                return about, sound[:about['audio']], sound[about['audio']:]

    def utterance(self):
        while not isinstance(got := self.next(), tuple):
            assert got, 'the recording ended'
        return got

    def say(self, **what):
        self.send(json.dumps(what), binary=False)


def play(file, device):
    return subprocess.Popen(['docker', 'exec', '-e', 'PULSE_SERVER=unix:/tmp/sound', NAME, 'paplay', f'--device={device}', f'/test/{file}'])


def test(s):
    while not (node := s.api('GET', '/api/nodes')[0])['connected']:
        time.sleep(.1)
    assert node['os'] == ('windows' if WINE else 'linux') and 'audio' in node['allow'], node

    r = Recording(s, 'a', 'microphone')
    assert r.next() == {'recording': True, 'talking': False, 'problem': ''}
    time.sleep(1)
    play('voice.wav', 'air')
    about, audio, played = r.utterance()
    assert about['utterance'] == 1 and about['source'] == 'microphone' and not played
    assert 2.5 < len(audio) / 32000 < 5 and .02 < level(audio) < .2, (len(audio) / 32000, level(audio))
    print(f'the voice: {len(audio) / 32000:.1f} s')

    # Not confirmed, so it comes again, though the core was killed in between.
    s.core.kill()
    s.core.wait()
    s.start_core()
    while not s.api('GET', '/api/status')['nodes']:
        time.sleep(.1)
    r = Recording(s, 'a', 'microphone')
    assert r.utterance() == (about, audio, played)
    r.say(have=1)
    print('the same utterance after the core was killed')

    # The microphone hears the video, but nobody talks.
    video = play('video.wav', 'speaker')
    time.sleep(12)
    play('voice.wav', 'air')
    about, audio, played = r.utterance()
    talked = time.time()
    assert about['utterance'] in (2, 3) and played and level(played) > .02, about
    heard = about['utterance'] - 1
    video.wait()
    r.say(stop=True)
    while got := r.next():
        if isinstance(got, tuple):
            heard += 1
            about = got[0]
        elif not got['recording']:
            r.say(have=about['utterance'])
    print(f'a voice over 24 s of video: {heard} utterance(s)')
    assert heard <= 3

    r = Recording(s, 'b', 'microphone,output')
    play('voice.wav', 'speaker')
    about, audio, played = r.utterance()
    assert about['source'] == 'output' and not played and .02 < level(audio) < .2
    print('what the machine plays, as an utterance of its own')

    def closed_after():
        streams = lambda: subprocess.run(['docker', 'exec', NAME, 'sh', '-c', 'PULSE_SERVER=unix:/tmp/sound pactl list source-outputs | grep -cE "application.process.binary = .(parec|pacat|wine)"'], capture_output=True, text=True).stdout.strip()
        assert streams() == '2'
        t = time.time()
        while streams() != '0':
            assert time.time() - t < 150
            time.sleep(1)
        return time.time() - t

    r.sock.shutdown(socket.SHUT_RDWR)
    assert 55 < (t := closed_after()) < 70, t
    print(f'nobody listens any more: the microphone is closed after {t:.0f} s')

    r = Recording(s, 'c', 'microphone,output')
    r.next()
    assert 95 < (t := closed_after()) < 130, t  # its UI is connected but does not even answer a ping
    print(f'a UI that hangs: after {t:.0f} s')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as d:
        d = Path(d)
        s = Setup(d)
        folder = d / 'test'
        folder.mkdir()
        (folder / 'Dockerfile').write_text(DOCKERFILE.replace('PACKAGES', 'wine' * WINE))
        (folder / 'start.sh').write_text(START.replace('RUN', 'wine /client' if WINE else '/client'))
        sound(folder / 'voice.wav', [(2.4, .06)], 1)
        sound(folder / 'video.wav', [(24, .08)], 2)
        yaml = s.node_home / 'client.yaml'
        yaml.write_text(re.sub(r'browser_port: \d+', 'browser_port: 0', yaml.read_text()).replace('- terminal\n', '- terminal\n- audio\n'))
        subprocess.run(['docker', 'build', '-q', '-t', NAME, folder], check=True, stdout=s.log, stderr=s.log)
        s.start_core()
        subprocess.run(['docker', 'run', '-d', '--rm', '--name', NAME, '--network', 'host', '-v', f'{folder}:/test:ro', '-v', f'{CLIENT}:/client:ro', '-v', f'{s.node_home}:/home/node', NAME, 'bash', '/test/start.sh'], check=True, stdout=s.log)
        try:
            test(s)
        except BaseException:
            s.log.flush()
            print(''.join((d / 'log').read_text().splitlines(True)[-15:]))
            print(subprocess.run(['docker', 'logs', '--tail', '25', NAME], capture_output=True, text=True).stderr)
            raise
        finally:
            subprocess.run(['docker', 'exec', NAME, 'chmod', '-R', 'a+rwX', '/home/node'], stderr=subprocess.DEVNULL)
            subprocess.run(['docker', 'kill', NAME], stdout=subprocess.DEVNULL)
            s.close()
