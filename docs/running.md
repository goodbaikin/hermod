# Running Hermod

## The core

As a systemd user service, `~/.config/systemd/user/hermod-core.service`:

```ini
[Unit]
Description=Hermod core
After=network-online.target

[Service]
ExecStart=%h/.local/bin/hermod-core serve
Restart=always
RestartSec=1

[Install]
WantedBy=default.target
```

```sh
systemctl --user enable --now hermod-core
loginctl enable-linger        # so that it runs while you are not signed in
```

It can be restarted or killed at any time. `HERMOD_LOG=debug` in its environment makes it say more.

## Nodes

The core's own machine needs a client too, if Hermod shall work there. Keep the two services apart, so that a restart
of the core does not stop the commands. `~/.config/systemd/user/hermod-client.service`:

```ini
[Unit]
Description=Hermod client

[Service]
ExecStart=%h/.local/bin/hermod-client run
Restart=always
RestartSec=1

[Install]
WantedBy=default.target
```

A client that stops ends the commands it runs. The models are told that their result is unknown.

To add a node, run `hermod-client join` there and `hermod-core trust node NAME FINGERPRINT` on the core, or
`POST /api/nodes`. Neither fingerprint is a secret, but compare them. `DELETE /api/nodes/NAME` cuts a node off at once.

### Windows

Unpack `hermod-client-x86_64-windows.zip` from the [latest release](https://github.com/goodbaikin/hermod/releases/latest).
The program is not signed, so Windows may warn about it. To build it yourself, do it on Linux with
[llvm-mingw](https://github.com/mstorsjo/llvm-mingw) on the `PATH`:

```sh
rustup target add x86_64-pc-windows-gnullvm
CC_x86_64_pc_windows_gnullvm=x86_64-w64-mingw32-clang CXX_x86_64_pc_windows_gnullvm=x86_64-w64-mingw32-clang++ \
  AR_x86_64_pc_windows_gnullvm=llvm-ar cargo build --release -p hermod-client --target x86_64-pc-windows-gnullvm
```

and put `hermod-client.exe` and [`install.ps1`](../client/windows/install.ps1) into one folder. In that folder, run this in
an administrator's PowerShell:

```powershell
powershell -ExecutionPolicy Bypass -File install.ps1 -Core CORE_HOST:8643 -Fingerprint CORE_FINGERPRINT
```

The client then starts when you sign in, without a window. Its icon by the clock is in colour while it is connected, and
its menu opens the log, restarts and quits. With `-Admin` it runs as administrator. It needs neither Python nor a runtime.

### Your browser

To let Hermod use the browser you are signed in with, open `chrome://extensions`, turn on developer mode and load
`client/extension`, or the folder `extension` of a release. The Hermod button shares the tab in front, and takes it back. Hermod sees only shared tabs and those
it opens itself. The extension talks only to the client on the same machine.

For pages without a login a node starts a browser of its own, with an empty profile and no window: Chromium, Chrome or
Edge, whichever it finds. It ends after 15 minutes without use. If Chromium refuses to start because of its sandbox, as
it does in some containers, name it in `own_browser` with `--no-sandbox`, and know what you give up.

### Windows of a machine

Install [cua-driver](https://github.com/trycua/cua), have `cua-driver serve` running in the user's session, and add
`desktop` to `allow`. `desktop_driver` names the program if it is not on the `PATH`.

### Recording

Add `audio` to `allow`. Windows needs nothing else; Linux needs `parec` and `pactl` of PulseAudio or PipeWire. Only a
user interface can record, through the [API](../core/API.md). The models have no tool for it.

## Security

- **There is no approval of commands.** A model that is wrong, or was misled by a page it read, can do whatever the user
  can under whom the client runs. Run clients as an ordinary user, and allow a node only what it is for. `files` without
  `terminal` is a real difference; `terminal` alone includes all else.
- **Keys, not passwords.** Core, clients and user interfaces each have a private key and know the others by their
  fingerprints, over TLS 1.3. The core answers nobody it does not know. The key of a node cannot use the API.
- **A key of a user interface can do everything**, on every node. Keep it on a server, not in a browser.
- **The keys lie in files** only you can read: `~/.hermod/core.key`, `~/.hermod/client/client.key`,
  `~/.hermod/secrets.yaml` and `~/.hermod/codex.json`.
- **What was done** is on record twice: `GET /api/audit` on the core, also for deleted chats, and `commands.log` beside
  `client.yaml` on each node. Both hold commands as they were given, with any password in them.
- **Text from outside**, such as pages and files, is given to the models as data, and they are told so. That is no
  guarantee.

## Backup and updates

All that the core knows is in `~/.hermod`. While it runs, copy the database with

```sh
sqlite3 ~/.hermod/hermod.db ".backup hermod-backup.db"
```

To update, build, replace the two programs and restart them, in any order. A result that is on its way is delivered
afterwards.
