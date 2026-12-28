<p align="center">
  <img src="docs/images/hermod.png" width="140" alt="A white horse with a blue mane, the Hermod icon">
</p>

<h1 align="center">Hermod</h1>

<p align="center">
  Your own AI agent, on all your machines, in 15 MB of memory.
</p>

Ask for something, and Hermod does it: runs the commands, edits the files, uses the browser, and tells you when it is
done. It works on the server in the closet and on the Windows PC next door in the same chat. Close the
laptop, or restart the core in the middle: the work goes on where it was.

```text
You     The backup on the NAS failed. Fix it, then try the restore on my PC.
Hermod  [nas] reads the log: the disk was full
        [nas] edits backup.sh, so that old copies go after a week
        [nas] runs the backup in the background
        ... 40 minutes later ...
        [pc]  restores it to a test folder and compares
        Fixed. The backup ran, and the restore matches.
```

## Small on purpose

| | |
|---|---|
| **15 MB** | of memory for the core when idle. 21 MB with a thousand chats in its database |
| **10 MB** | for the client on each machine |
| **2 files** | of 17 and 13 MB. No Python, no Node, no Docker, no database server |
| **0.1 s** | until it is up |
| **9,000 lines** | of Rust. You can read all of it |

It fits on the smallest server you have, and you will not notice it on your PC. Measured on Linux, x86-64; a browser or
a language server that it starts comes on top.

## What you get

- **All your machines in one chat.** Linux and Windows. They connect to the core by themselves, so nothing needs an open
  port except the core.
- **Nothing gets lost.** Kill the core in the middle of a build: the build goes on, the result arrives later, and no
  command runs twice. The tests do exactly that, over and over.
- **It works while you do something else.** Long commands in the background, helpers that work side by side on their own
  branches, goals it follows until they are reached, and schedules such as "every morning at nine".
- **The browser you are signed in with.** Share a tab with one click, and take it back with another.
- **It remembers.** Short notes, skills it can write itself, and if you like a long memory with
  [Hindsight](https://github.com/vectorize-io/hindsight).
- **Any model.** OpenRouter, vLLM, llama.cpp and everything else that speaks the OpenAI API. It can also run your own
  signed-in [Claude Code or Codex plan](docs/configuration.md#models).
- **Your keys stay yours.** Machines know each other by private keys over TLS. No account, no cloud, no telemetry.

## Before you start

- **It does not ask before it runs a command.** What it may do on a machine is set in a file on that machine. Run it as an
  ordinary user, and read [Security](docs/running.md#security).
- **There is no window to click in.** Hermod is the engine, with an [API](core/API.md) for the page, app or script you
  like. The quick start below talks to it from a shell.
- **It is for one person**, and it is young: things may still change.

## Quick start

You need a key for a model, here from OpenRouter, and the two programs. For Linux on x86-64, with glibc 2.35 or newer
(Ubuntu 22.04, Debian 12):

```sh
curl -L https://github.com/goodbaikin/hermod/releases/latest/download/hermod-x86_64-linux.tar.gz | tar xz
sudo install hermod-x86_64-linux/hermod-core hermod-x86_64-linux/hermod-client /usr/local/bin/
```

For a Windows machine there is the client, in `hermod-client-x86_64-windows.zip` of the
[latest release](https://github.com/goodbaikin/hermod/releases/latest); [Running](docs/running.md#windows) says how to
install it. To build it all yourself, get [Rust](https://rustup.rs) and run `cargo build --release`.

**1. Say which model to use.** Write `~/.hermod/hermod.yaml`:

```yaml
providers:
  openrouter: { type: openai, base_url: "https://openrouter.ai/api/v1", key: "secret:openrouter" }
defaults: { model: "openrouter/anthropic/claude-haiku-5.5" }
profiles: { default: { node: laptop } }
```

and `~/.hermod/secrets.yaml`, for your eyes only (`chmod 600`):

```yaml
openrouter: YOUR_KEY
```

**2. Start the core, and let a machine join.** It can be the same one.

```sh
hermod-core fingerprint                                     # of the core
hermod-core serve

hermod-client join CORE_HOST:8643 CORE_FINGERPRINT          # on the machine to work on; prints its own fingerprint
hermod-core trust node laptop CLIENT_FINGERPRINT            # back where the core runs
hermod-client run                                           # on the machine again
```

**3. Talk to it.** A key of your own stands for you:

```sh
openssl req -x509 -newkey ed25519 -nodes -days 36500 -subj /CN=me -keyout ui.key -out ui.crt
hermod-core trust ui me "$(openssl x509 -in ui.crt -outform der | sha256sum | cut -d' ' -f1)"
api() { curl -s --cert ui.crt --key ui.key --cacert ~/.hermod/core.crt --connect-to hermod-core:8643:127.0.0.1:8643 \
  -H 'Content-Type: application/json' "https://hermod-core:8643/api$1" "${@:2}"; }

id=$(api /sessions -d '{}' | jq -r .id)
api /sessions/$id/messages -d '{"text": "What machine is this?"}'
api /sessions/$id/events -N                                 # follow it
```

To keep it running, see [Running](docs/running.md): services, Windows, your browser, backup.

### Coming from Hermes Agent?

Skills work as they are, and your chats come along with their dates and titles, ready to go on:

```sh
pip install pyyaml
python3 tools/import_hermes.py      # reads ~/.hermes, writes ~/.hermod
```

## Documentation

| | |
|---|---|
| [Configuration](docs/configuration.md) | Models, profiles, skills, notes, and what a machine allows |
| [Running](docs/running.md) | Services, Windows, browser, desktop, security, backup |
| [Tools](docs/tools.md) | What it can do |
| [API](core/API.md) | For writing your own page, app or bot |
| [Architecture](docs/architecture.md) | How it works, and why it survives |
| [Design notes](DESIGN.md) | What was decided, measured and left out |

## Tests

```sh
cargo test --release                             # seconds
python3 core/tests/crash.py                      # kills the core and the client while chats run
python3 core/tests/alone.py                      # agents, goals, schedules and memory, killed again and again
python3 core/tests/browser.py CHROMIUM           # drives a real browser
python3 core/tests/desktop.py CUA_DRIVER_FOLDER  # uses windows, in a container
python3 core/tests/recording.py [--wine]         # records from virtual devices, in a container
python3 core/tests/claude.py                     # talks to a real Claude, on your plan
client/test-windows.sh HOST                      # the client's tests on a Windows machine, over ssh
```

`crash.py` and `alone.py` take a seed. All need the release build and nothing but Python's standard library.

## License

[MIT](LICENSE). Parts of the client and some prompts were ported from
[Hermes Agent](https://github.com/NousResearch/hermes-agent), which is under the same license. Hermod is not connected
with Anthropic, OpenAI or Nous Research.
