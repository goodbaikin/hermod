# Design notes

Why Hermod is the way it is: what was decided, what was measured, and what was left out. How it works is in
[Architecture](docs/architecture.md), how to use it in the [README](README.md).

## Aim

Hermod is a rewrite, in Rust, of the parts of [Hermes Agent](https://github.com/NousResearch/hermes-agent) that one person
needs: the loop with its tools, a client for each machine, agents, background work, schedules, memory, and an API.

Left out on purpose: a user interface, Discord, Slack and the like, a board of tasks, a store of plugins with updates,
several users, and MCP for now.

To keep it from growing, there are limits. When one comes near, the design is looked at again before anything is added.

| | Limit | Measured, December 2026 |
|---|---|---|
| Code of core and client | 20,000 lines | about 9,000 |
| Memory when idle | 100 MB | core 15 MB, client 11 MB |
| Memory with 30 chats running 240 commands at once | none | core 37 MB, client 12 MB |
| All tests, without compiling | 1 minute | **missed**: `cargo test` takes 3 s, `crash.py` about 50 s, `alone.py` about 30 s, and those with a browser, a screen or sound some minutes more |

## Decisions

| | |
|---|---|
| Repositories | `core` and `client` in one. User interfaces live elsewhere and use the API |
| Database | SQLite. Profiles are a column, not tables of their own |
| Between core and nodes | gRPC, over a connection the node opens |
| Trust | A private key for each core, node and user interface. No API keys between them |
| Approval of commands | None. Each node's owner limits it in a file on that node |
| When the core dies | Commands, chats and goals go on |
| Results of schedules | Told through the API only |
| Old chats | Taken over with `tools/import_hermes.py` |
| Search | SearXNG or a server like it first, Blood Browser second. Not the search built into Claude Code |

## Nodes and calls

There is one set of tools for all machines. In Hermes, local and remote work had tools of their own, such as `terminal` and
`node_exec`. Here the node comes from the argument `node`, else from the chat, else from the profile. If that node is
away, the call fails; it never runs somewhere else instead.

Things only one machine has, such as MSBuild, are not tools. They are described in the `notes` of its `client.yaml`, which
a chat is told when it begins. The list of tools never changes within a chat.

What the client does differently from the one it replaces:

- A changed file keeps its encoding (UTF-8, UTF-16, Shift_JIS), its BOM and its line ends.
- Patches are matched line by line. Small differences in spaces and quotes are forgiven, but lines that are not to change
  stay as they are in the file. If one part does not fit, nothing is changed and the most similar place is shown.
- Lines that are in a file more than once are taken in the order of the patch, as its parts follow the file. Where that
  does not settle it, the patch is refused.
- After an edit, only problems which that edit brought are reported. If a language server is not ready within 20 seconds,
  the edit is answered first and its problems come with the next one.
- Language servers can run code of the project, so there are no checks on a node without `terminal`.

## The loop

Everything that wakes a chat goes through one inbox: messages, the end of a background command, news from agents,
schedules. That saves a mechanism for each. The idea is from DeepSeek Harness.

Calls of one reply run side by side, but `patch`, `write_file`, `browser` and `desktop` wait for those before them. Real
models do ask for an edit and its test in one reply.

If the core died while a model was answering, the answer is asked for again. What was written until then is dropped, and
paid for twice.

The crash test killed the core 153 times in 11 runs. All 132 commands ran exactly once, with their whole output.

### Summaries

The loop and the summaries of Hermes are some 38,000 lines of Python. They were not ported; these rules were kept:

- A chat is summarised at 80 % of what the model can read. What a request takes is what the provider said for the last one,
  plus an estimate of what came since.
- The first request stays, and up to 30 entries at the end, at most 20 % of the window.
- If a summary fails, the chat goes on as it is, and it is tried again after 60, 300 and 900 seconds.
- If the provider refuses a request for its length, less and less is kept, up to four times.

The history itself is never deleted. Only what the model is sent changes.

## Agents

An agent is an ordinary chat with a parent: the same loop, the same tables. Four at a time and one level deep is where it
starts. With `worktree` each gets a git worktree and a branch, as in Orca, and the parent merges. Agents do not talk to
each other.

## Models

**Claude Code** runs as a part that gives one reply: its own tools are off, and it is stopped after the reply. Hermod runs the
tools and keeps the history. Three things were needed:

- A relay in the core lets one request through for each reply, so `claude` cannot repeat it by itself.
- Replies are stored with their signatures and sent back unchanged.
- `claude` puts its cache marker behind a note that differs each time, so a chat would never be read from the cache. The
  relay moves the marker to the end of the last reply, and leaves the text alone. In a chat of 13 calls, 24,213 of the 28,563
  tokens of the last request then came from the cache.

`claude` also adds a note with the email address of the account after the newest message, and has no setting against it.
Behind the output of a tool, models took it for an attack. The core gives `claude` a small mod, which is its own way to
be extended, that leaves the note out. The relay could cut it out as well, but it is to go, and leaves the text alone.
`core/tests/claude.py` fails when an update of `claude` brings the note back.

Hermod does not read the login. Anthropic's [terms](https://code.claude.com/docs/en/legal-and-compliance), read on
2026-12-28, let people sign in to the unmodified program with their own plan, and forbid developers to route requests through
plans on behalf of their users, or to collect, store or intermediate their credentials or session tokens. The relay stores
nothing and runs only on the user's own machine, but the token of the login does pass through it, so it may well fall under
that. The plan is to do without the relay. Until then the documentation says so, and users have to decide.

**Codex** uses an API that is not public and may change. Hermod has a login of its own and says that it is `hermod`. So
far it was tested against a fake server only.

## The web

Tried in December 2026, from one address:

| | |
|---|---|
| SearXNG as it comes | Its four engines failed with CAPTCHAs, limits and timeouts: no result |
| SearXNG with Bing alone | Ten results for two of four searches, none for the others |
| Lightpanda on Yahoo! JAPAN, Google and Bing | Results for all nine searches, in 0.6 to 1.7 s |
| Lightpanda on Brave | Limited after seven searches |
| Lightpanda on DuckDuckGo | CAPTCHA |
| Lightpanda on seven ordinary pages | All read, in 0.7 to 1.7 s |
| Main text of 78 pages read in earlier chats, against Chromium | Lightpanda 86 % on average, below half on 9 pages; Blood Browser 0.1.12 97 %, below half on 2 |
| Blood Browser on Yahoo! JAPAN and Bing, without scripts | Results for all six searches |

So Blood Browser reads the pages. With scripts it often loses the results of Bing, whose scripts hide them, so result
pages are read without. A server for searches and the result pages are used in the order the settings give, until one
has a result. Google is left out: its links are encoded and cannot be read from the page. A CAPTCHA is never worked
around. When nothing was found, the model is told which sources failed and why, or it could not tell "nothing there"
from "could not look". One result is enough to stop, even a poor one: for "tokio select", Bing through SearXNG gave only
pages about a Japanese band.

Pages that need a login are used in tabs the user shares through the extension. For others, a node starts a browser of its
own with an empty profile.

## Memory

[Hindsight](https://github.com/vectorize-io/hindsight) stayed. A lighter one in Rust would have meant moving some 9,200
memories and checking the quality again, for no clear gain. All that knows Hindsight is in one module.

A cheap model reads a chat two hours after its last message, only what is new and only what was said, and keeps a few facts.
It stops for the day at a set price. Schedules, agents and chats made with `digest: false` are left out.

## Storage

| | |
|---|---|
| Most writes seen in a second, over all profiles of the old system | 482 |
| SQLite with 32 writers, WAL, `synchronous=NORMAL`, 4 KB | 13,900 commits a second, 99 % within 5.7 ms |
| The same with `synchronous=FULL` | 700 commits a second, 99 % within 5 ms |

Nearly all waiting is for models. A server for the database would add work and gain nothing. For cores on several
machines it would have to be PostgreSQL.

Of the 3.5 GB of the old database, 2.3 GB were the index for searching. Here only what the user and the assistant said is
indexed. Nearly a thousand chats took 560 MB after the import, with long output shortened.

## Security

In the old system the pages, the API and all nodes shared one API key, which was also part of addresses, on connections
without encryption. One leak opened every machine. Now each side has a key of its own that never leaves its machine, and
TLS 1.3 checks both. Tested and refused: an unknown key, no key, another certificate of the core, the key of a user interface
used as a node, and the key of a node used for the API.

A node with `terminal` can do whatever its user can; limits on files would be no protection there. So the choice is which
kinds of calls a node allows, and under which user it runs. For work that needs an administrator on Windows, set up a second
node and start it only when needed.

## Looked at, and what was taken

| | Taken | Not taken |
|---|---|---|
| DeepSeek Harness | The inbox, a history that only grows | Everything as a plugin |
| T3 Code | Store first, act afterwards | A screen for many agents |
| Orca | A folder for each agent | The desktop app |
| Moltis | Keys and joining of nodes | Itself: 270,000 lines |
| nanocode | Nodes that connect to the core, long output kept apart | Itself: young, with a TLS of its own |

## Open

- Codex with a real login.
- Recording with a real microphone in a real room. So far it was virtual devices.
- Bringing windows to the front on Windows, which failed while the screen was disconnected.
- MCP and extensions.
