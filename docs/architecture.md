# Architecture

```text
user interfaces ──(TLS, keys)── hermod-core ── models
                                  │   ├── SQLite, one file
                                  │   └── Hindsight, search, Blood Browser
                                  │
                                  └──(TLS, keys, gRPC)─┬─ hermod-client on this machine
                                                       └─ hermod-client on others
```

The clients open the connections, so nodes need no open port. Over such a connection the core is the caller: it calls
the gRPC service in [`node.proto`](../core/proto/node.proto), which the client serves.

## The loop

A chat is a row in the database, a history that only grows, an inbox and its open calls. The loop in `engine.rs` looks
at those and does the next thing they ask for:

1. Open calls? Run them, store the results, look again.
2. Stopping? Say so and rest.
3. Move the inbox into the history.
4. Is the last entry a reply? Then rest; or, with a goal, have it judged.
5. Is the history near the limit of the model? Add a summary, look again.
6. Ask the model, store the reply together with the calls it opens, look again.

Every step starts from what is stored and ends by storing something. So there is no code for recovery: after a crash
the loop runs, as it does after any step. All that wakes a chat comes through the inbox: messages of the user, the end of
a background command, the last words of an agent, the next step to a goal, a schedule.

## Once, not twice

A command must not run twice because a connection or a process died.

- The core stores a call, under an id that is never used again, before it sends it.
- The client writes that id to its disk before it starts the command. An id it knows is never started again; whoever asks
  for it gets the same output and the same result.
- The client keeps the result until the core says that it is stored.
- If the client itself dies, the result is *unknown*. The model is told that, and nothing is tried again.

Tools that run in the core are made again after a crash if that does no harm. For those that make something, the id of
the call is the id of what they make, so a second time changes nothing. Changing notes and skills is neither; there the
model is told that the result is unknown.

A chat that is at work each time the core dies may be the cause. After five starts without progress it is paused.

## What models are sent

Providers read an unchanged beginning of a request from their cache, for a fraction of the price. So the system prompt and
the tools of a chat are fixed when it begins, and the history is only added to. Exceptions are rare and in large steps:

- Near the limit, a summary takes the place of all but the first request and the last entries. The history itself stays.
- Pictures are sent for the last five to eight, and leave in groups of four.

Calls of one reply run side by side, except those that change files or use the browser or the screen: they wait for those
before them, for models ask for an edit and a test of it at once.

`claude.rs` runs the official `claude` once for each reply, without tools of its own. Its request goes through a relay in
the core that lets one pass, so it cannot try things by itself, and moves the mark for the cache to where the next request will be
the same. `codex.rs` speaks the Responses API. Both keep the reply as the provider signed it and send it back unchanged.

## The code

| `core/src` | |
|---|---|
| `engine` | The loop, background commands, goals, titles |
| `store` | SQLite. All state changes are transactions here |
| `nodes` | Connections of clients, and calls across them |
| `tools` | The tools, and how calls become requests to a node |
| `local` | Tools that run in the core; schedules; the digest |
| `provider`, `claude`, `codex` | The models |
| `compact` | What to summarise, and what the model gets to see |
| `prompt`, `skills` | What a chat is told first; notes and skills |
| `memory`, `web`, `when` | Hindsight; search and pages; time and cron |
| `server`, `api`, `config` | TLS and keys; the API; `hermod.yaml` |

| `client/src` | |
|---|---|
| `calls` | Each call once, with its result kept |
| `exec`, `terminal` | Commands; interactive terminals |
| `text`, `patch`, `search`, `picture` | Files |
| `lsp` | Problems after an edit |
| `browser`, `own` | Tabs through the extension; a browser of its own |
| `desktop`, `audio` | Windows; recording |
| `link`, `tray` | The connection; the icon on Windows |

## Limits it keeps to

20,000 lines for both programs, and 100 MB of memory for an idle core. If something new would break them, the design
is wrong.

There are no plugins and no MCP. For one user and few machines, a skill and a command do what they would.
