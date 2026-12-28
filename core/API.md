# API

For anyone who writes a user interface. It is the only way in; Hermod brings no UI of its own.

## Connecting

One port (`listen` in `hermod.yaml`), HTTP/1.1 over TLS 1.3. There are no tokens. Both sides are known by their keys:

- **You** present a self-signed certificate. Its SHA-256 fingerprint must have been allowed with
  `hermod-core trust ui NAME FINGERPRINT`. Any key type works; Ed25519 is what Hermod uses itself.
- **The core** has a self-signed certificate too, `~/.hermod/core.crt`. Accept that one and no other. Compare the
  certificate or its fingerprint, not the host name.

Keep the key on a server of yours; a browser cannot use it. Whoever holds it can run commands on every node.

```sh
openssl req -x509 -newkey ed25519 -nodes -days 36500 -subj /CN=my-ui -keyout ui.key -out ui.crt
hermod-core trust ui my-ui "$(openssl x509 -in ui.crt -outform der | sha256sum | cut -d' ' -f1)"
curl --cert ui.crt --key ui.key --cacert ~/.hermod/core.crt --connect-to hermod-core:8643:CORE_HOST:8643 \
  https://hermod-core:8643/api/status
```

Bodies are JSON. Errors have a fitting status and `{"error": "what is wrong"}`. Unknown fields are errors. Times are
seconds since 1970.

## Chats

| | |
|---|---|
| `GET /api/sessions?profile=&before=&limit=` | Newest first. `before`: the `updated` of the last one you have. `profile` is `default` unless given, `limit` 50 |
| `POST /api/sessions` | `{profile?, title?, model?, node?, effort?, workdir?, digest?}`; the profile decides what is left out. `workdir` is where commands run and relative paths start. `"digest": false` keeps the chat out of the long memory, unless the model itself keeps something |
| `GET /api/sessions/{id}` | |
| `PATCH /api/sessions/{id}` | `{title?, model?, node?, effort?}`. `effort` is `low`, `medium`, `high`, `xhigh`, `max`, or empty for the model's own way. A model counts from the next model call, a node from the next tool call the model makes |
| `DELETE /api/sessions/{id}` | 409 while it is at work |
| `POST /api/sessions/{id}/messages` | `{text, pictures?, key?}`. `pictures` are ids from the next line, and then `text` may be empty. At any time: a chat at work gets it before its next model call. Sending the same `key` again does nothing, so a request without an answer can be repeated |
| `POST /api/sessions/{id}/pictures` | The body is a PNG, JPEG, GIF or WebP of up to 10 MB: `{id}`, for a message to this chat. Models look at no more than some 1,500 pixels a side, so make it smaller first |
| `POST /api/sessions/{id}/fork` | `{item, title?}`: a new chat with the history up to that entry, a reply without calls. The old one stays as it is |
| `POST /api/sessions/{id}/ask` | `{text}`: a question about the chat, answered as `{text}` from what is in it. Nothing is added to it, and it may be at work. 502 with the reason if there is no answer |
| `GET /api/sessions/{id}/context` | `{used, size}`: tokens in the chat, and how many its model reads |
| `POST /api/sessions/{id}/stop` | Ends running commands and the reply being written |
| `POST /api/sessions/{id}/resume` | Goes on with a paused chat without a new message |
| `GET /api/sessions/{id}/items?after=&before=&limit=` | The history between those ids, oldest first. With `limit`, the last so many of it |
| `GET /api/sessions/{id}/jobs` | Background commands that are running: `[{call_id, session_id, node, command, created}]` |
| `GET /api/jobs/{call_id}` | One of them, with its recent `output` |
| `POST /api/jobs/{call_id}/stop` | The model is told. Stopping the chat leaves them running |
| `PUT /api/sessions/{id}/goal` | `{text}`. The chat works until that is reached. Also starts a paused goal again. `DELETE` drops the goal, not the work under way |
| `GET /api/sessions/{id}/agents` | The chats it started. They are in no other list |
| `POST /api/calls/{call_id}/answer` | `{text}`, for a call to `clarify` without a result; 404 when it no longer waits. Its arguments are `{question, choices?}`. A message to the chat instead ends the question too |
| `GET /api/search?q=&profile=&session=&limit=` | Messages and replies that have all the words, in a profile or in one chat: `[{session_id, title, item_id, kind, text}]` |

A chat is

```json
{"id": "…", "profile_id": "default", "title": null, "model": "openrouter/…", "node": "laptop", "effort": null,
 "state": "idle", "kind": "chat", "parent": null, "schedule_id": null, "workdir": "", "tools": null,
 "goal": null, "todo": null, "digest": true, "asking": false, "created": 1798387200.1, "updated": 1798387260.5}
```

`kind` is `chat`, `agent` (with its `parent`), `schedule`, or `command`: a scheduled command, without a model. A chat
without a title gets one from its first message, and with `title_model` in `hermod.yaml` a better one after a reply, unless
it was renamed. `goal` is
`{"text": "…", "state": "active", "rounds": 2, "max_rounds": 20, "reason": "…"}`, and its state `active`, `reached` or
`paused`. `todo` is what the model keeps with its tool: `[{"content": "…", "status": "in_progress"}]`.

`asking` is true while the model waits for an answer; the question is its last call to `clarify`.

`state` is `idle`, `running`, `stopping`, or `paused`: it gave up, and its last item says why. A message or `resume`
makes it go on.

The history only grows. Each entry is `{"id": 17, "created": …, "item": …}` with one of these items:

```json
{"kind": "user", "text": "…", "pictures": ["…"]}
{"kind": "assistant", "text": "…", "reasoning": "…", "usage": {},
 "calls": [{"id": "…", "model_id": "…", "name": "terminal", "arguments": "{\"command\": \"ls\"}"}]}
{"kind": "tool_result", "call_id": "…", "content": "…", "pictures": ["…"]}
{"kind": "job", "call_id": "…", "content": "…"}
{"kind": "agent", "session_id": "…", "content": "…"}
{"kind": "goal", "text": "…"}
{"kind": "summary", "text": "…", "from": 42}
{"kind": "notice", "text": "Stopped."}
```

`pictures` is left out when there are none. `GET /api/pictures/{id}` gives one, as PNG, JPEG, GIF or WebP; it never
changes.

`usage` has `model`, and `prompt_tokens`, `completion_tokens`, `prompt_tokens_details.cached_tokens` and `cost` as far as the
provider tells them. An assistant's `native`, if there is one, is the reply as its provider wants it back. Leave it alone.

`arguments` is text as the model wrote it, and may not be valid JSON. Results come in the order the calls end. A
`job` is the end of a background command. An `agent` is a message from an agent, or to it from the one who started it.
A `goal` is what the chat was told to go on with. A `summary` stands for all entries before `from` when the model reads the
chat; they stay in the history. A notice is for the user; the model does not see it.

## Following a chat

`GET /api/sessions/{id}/events` is a stream of
[server-sent events](https://html.spec.whatwg.org/multipage/server-sent-events.html). First comes every item after
`Last-Event-ID` (or `?after=`), then `now`, then whatever happens.

| Event | Data | |
|---|---|---|
| `item` | `{id, item}` | A new entry of the history. `id` is also the event id |
| `now` | `{state, text, reasoning, outputs, waiting}` | Once per connection: the reply so far, the recent output of each running call by `call_id`, and messages not yet delivered |
| `text`, `reasoning` | `{text}` | More of the reply |
| `restart` | `{}` | The reply is being asked for again. Drop its text and reasoning |
| `output` | `{call_id, text}` | More output of a running command |
| `waiting` | `{item}` | A message was accepted and will be delivered |
| `state` | `{state}` | |
| `title` | `{title}` | |
| `compacting` | `{}` | The start of the chat is being summarised, which takes a while |
| `judging` | `{}` | It is judged whether the goal is reached |
| `goal` | `{goal}` | |
| `todo` | `{todo}` | |
| `asking` | `{asking}` | It waits for an answer, or no longer |
| `agent` | `{session_id}` | It started an agent |
| `deleted` | `{}` | |

To always show the right thing:

1. Keep items by id. The same one may come twice.
2. An `assistant` item is the finished reply: drop the text you collected. A `tool_result` does the same for the
   output of its call.
3. `now` replaces all text, output and waiting messages you have. A `user` item takes its place among the waiting ones.
4. When the connection ends, connect again with the last event id. It ends when the core restarts, and when you read
   too slowly.

`GET /api/events` gives `state`, `title`, `asking` and `deleted` of all chats, each with `session_id`. It has no history: after
connecting, read the list of chats.

## Schedules

| | |
|---|---|
| `GET /api/schedules?profile=` | Of one profile, or all |
| `POST /api/schedules` | `{plan, task, command?, profile?, title?, node?, model?, workdir?}`. `plan` is five fields of cron, a time such as `2026-12-28 09:30`, or a time from now such as `+90m`. With `"command": true`, `task` is a shell command |
| `POST /api/schedules/{id}/run` | Now, besides its times: `{session_id}`. 409 while a run is at work |
| `DELETE /api/schedules/{id}` | |

A schedule also has `next`, null when it is over, `last` with `last_session`, and `skipped`, when it was due but the run
before had not ended. Each run is a chat; its `state` events tell when it starts and ends.

## Models and what they take

| | |
|---|---|
| `GET /api/models` | `[{provider, models: [{id, context}], problem?}]`. A chat's `model` is `provider/id`. Asked of the providers each time, so keep it for a while |
| `GET /api/limits` | How far plans are used up, as their last replies said: `[{provider, at, windows: [{minutes, used, resets}]}]`, with `used` from 0 to 1. Empty after a start of the core until something was asked |
| `GET /api/usage?days=30` | What replies took, by day, chat and model: `[{day, session_id, profile_id, kind, model, title, replies, prompt_tokens, cached_tokens, completion_tokens, cost}]`. `prompt_tokens` include the cached ones. `cost` is in US dollars. For a Claude plan it is what the API would have charged, for a ChatGPT plan 0 |

## Nodes

| | |
|---|---|
| `GET /api/profiles` | `[{name, node, model}]` |
| `GET /api/nodes` | `[{name, fingerprint, connected, os, version, allow}]`; the last three only while it is connected. `allow` has some of `terminal`, `files`, `browser`, `desktop` and `audio` |
| `POST /api/nodes` | `{name, fingerprint}`; the fingerprint is what `hermod-client join` prints. Show both to the user before you send them |
| `DELETE /api/nodes/{name}` | Cuts the node off at once |
| `GET /api/audit?node=&before=&limit=` | What was done on nodes, newest first: `[{id, call_id, session_id, node, name, arguments, created, ended}]`. `before` is an `id`. It stays when a chat is deleted |
| `GET /api/status` | `{version, nodes}` with the names of the connected nodes |

`GET /api/nodes/{name}/terminals/{id}?columns=&rows=&cwd=` is a WebSocket to an interactive terminal. You choose the
`id`; the first use starts the terminal, a later one finds it as it was, with its recent output. It goes on without
you until its shell ends, you close it, or nobody has looked for 12 hours.

- Binary frames are what is typed and what is shown.
- You may send the texts `{"columns": 120, "rows": 40}` and `{"close": true}`.
- The last frame is the text `{"ended": 0}` with the exit code, or `{"error": "…"}`.

`GET /api/nodes/{name}/recordings/{id}?sources=microphone,output&have=` is a WebSocket to a recording of the
microphone, of what the machine plays (`output`), or both. You choose the `id`; the first use starts the recording, in
place of any other on that machine, and a later one finds it.

- Each utterance comes as a text `{"utterance": 3, "source": "microphone", "audio": 96000, "played": 0}` and then a
  binary frame of `audio` + `played` bytes: 16 kHz, one channel, 16 bits, little-endian. An utterance is at most 20 s
  long.
- `played` is what the machine played while somebody spoke into the microphone, if anything. If both transcribe to the
  same words, it was an echo.
- Send `{"have": 3}` once you have made something of all utterances up to that number. Until then the machine keeps
  them, and sends them again when you connect again. Give the last number as `have` when you do.
- `{"recording": true, "talking": false, "problem": ""}` comes at the start and whenever it changes. `talking` is about
  the output if you record it, else about the microphone. A `problem`, such as an unplugged device, can go away again.
- Send `{"stop": true}` to end the recording. The utterances you do not have yet still come. The connection closes
  after you have confirmed the last one. Send it again if you had to connect again meanwhile.
- `{"error": "…"}` is the last frame if it cannot record.

A recording that nobody is connected to ends after a minute. Answer pings, as every WebSocket library does by itself:
a UI that does not for 45 s counts as gone.
