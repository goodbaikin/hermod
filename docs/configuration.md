# Configuration

## The core: `~/.hermod/hermod.yaml`

It is read once, at the start, and checked as a whole: an unknown field or a model without a provider stops the core
with a message that says where. `hermod-core --home DIR` uses another folder than `~/.hermod`.

All that there is, with what is used when it is left out:

```yaml
listen: "0.0.0.0:8643"          # for clients and user interfaces alike
timezone: Asia/Tokyo            # yours, for schedules and dates. That of the machine, unless given
max_restarts: 5                 # a chat that sees so many starts of the core in a row without progress is paused

providers:                      # the names are yours
  openrouter:
    type: openai                # any OpenAI-compatible Chat Completions API
    base_url: "https://openrouter.ai/api/v1"
    key: "secret:openrouter"    # a name in secrets.yaml. Not needed by every server
    pictures: true              # false for models that take none
    context: 131072             # tokens. Asked of the provider, unless given
  claude:
    type: claude_code           # a Claude plan, through the official Claude Code
    command: claude
    config_dir: ~/.claude       # where its login is. The usual place, unless given
  chatgpt:
    type: codex                 # a ChatGPT plan

defaults:
  model: "claude/claude-opus-5-6[1m]"        # provider/model
  effort: high                               # low, medium, high, xhigh or max. The model's own way, unless given
  title_model: openrouter/anthropic/claude-haiku-5.5   # names chats by what they are about. They keep the start of
                                             # their first message as title, unless given
  compression:
    model: openrouter/anthropic/claude-haiku-5.5   # writes the summaries. The model of the chat, unless given
    threshold: 0.8                           # of what the model can read
  goals:
    model: openrouter/anthropic/claude-haiku-5.5   # judges goals. The one for summaries, unless given
    max_rounds: 20                           # replies until it asks you
  subagents:
    max_running: 4                           # of one chat at the same time
    max_depth: 1                             # 1: agents start no agents. 0: there are none

profiles:                       # `default` must be there
  default:
    node: laptop                # where its chats work, unless told otherwise
    model: openrouter/anthropic/claude-haiku-5.5   # `defaults.model`, unless given
    effort: low
    memory_bank: mine           # its bank in the long memory. None, unless given
    skills: [~/work/skills]     # folders with skills only it has

skills: [~/skills]              # folders with skills for all profiles

memory:                         # the long memory, a Hindsight server
  url: "http://127.0.0.1:8888"
  key: "secret:hindsight"       # if it wants one

digest:                         # puts what was learned in chats into the long memory
  model: openrouter/deepseek/deepseek-v4.1-flash-1214
  idle_hours: 2                 # after the last message
  daily_budget_usd: 0.5         # as far as the provider tells its prices, which OpenRouter does; a Claude plan counts at API prices

search:
  use: [xng, blood_browser]     # asked in this order until one has results
  xng_url: "http://127.0.0.1:8080"   # SearXNG, with the format json turned on, or a server that answers like it
  xng_engines: [bing]           # only these engines of it. Its usual ones, if empty

blood_browser: [blood-browser]  # the program that reads pages, with arguments that come before its own
```

`~/.hermod/secrets.yaml`, mode 0600, holds the keys by name: `openrouter: sk-…`.

### Models

A model is written `provider/model`: what comes after the first slash goes to the provider as it is.

- **OpenAI-compatible.** For OpenRouter, Claude models are asked to use their cache.
- **Claude plan.** Install [Claude Code](https://code.claude.com) where the core runs and sign in with
  `claude auth login`. Hermod runs that program, unmodified, for one reply at a time, without its own tools, and does not
  read your login. Models are named like `claude/claude-haiku-5-5`, or `claude/haiku`
  for the latest; `claude/claude-opus-5-6[1m]` has the window of a million tokens. Hermod
  is not made or endorsed by Anthropic. Its request passes through a relay on your own machine, which lets one request
  through and moves a cache marker; the sign-in is Claude Code's own. The token of that sign-in
  passes through the relay, which does not store it. Anthropic forbids developers to intermediate such tokens, so **this
  may be against its terms**, and Anthropic may act on it without notice. Use only your own plan, for yourself, and read
  Anthropic's [terms](https://code.claude.com/docs/en/legal-and-compliance) first: they decide whether this is all right
  for you, and may change. With an API key, use OpenRouter or another provider instead. Run `core/tests/claude.py` after updating Claude Code.
- **ChatGPT plan.** Run `hermod-core login codex` and enter the code it shows on the page it names. The login is
  Hermod's own and is kept in `~/.hermod/codex.json`. The API behind it is not a public one and may change.

When a plan has reached its limit, the chat is paused and says when it can go on.

### Reading the web

`web_search` and `web_extract` use [Blood Browser](https://github.com/context-dot-dev/blood-browser), a browser without a
window that needs little memory. Put its program on the `PATH` of the core, or name it. It is young and had no security
audit, so keep it away from your files. A container does that:

```yaml
blood_browser: [docker, run, --rm, ghcr.io/context-dot-dev/blood-browser]
```

`blood_browser` as a source of `search` reads the result pages of Yahoo! JAPAN and Bing. Where a page asks for a CAPTCHA,
Hermod does not try to get around it, and leaves that page alone for ten minutes. Mind the terms of the sites. A page
that Blood Browser cannot read is opened with the own browser of a node, if one has it.

## A profile's files

```text
~/.hermod/skills/                     skills of all profiles
~/.hermod/profiles/default/
  instructions.md                     what every chat is told first, in your words
  memory.md, user.md                  short notes, separated by lines with only §
  skills/                             skills of this profile; new ones go here
```

All are optional. A chat gets the instructions, the notes and the names and descriptions of the skills when it begins,
and keeps them as they were then: a change reaches the next chat. The models change notes and skills with their tools
`memory` and `skill_manage`; you can edit the files at any time.

A skill is a folder with a `SKILL.md`, in the form that Claude Code and Hermes use too:

```markdown
---
name: baking
description: Use when baking bread. Covers our oven.
---
1. …
```

Folders are searched four levels deep. Of two skills with the same name, that of the profile wins.

## A node: `~/.hermod/client/client.yaml`

`hermod-client join` writes it. Only the owner of that machine changes it; the core cannot.

```yaml
core: "192.0.2.1:8643"
fingerprint: 0123…              # of the core
allow: [terminal, files, browser]    # also: desktop, audio
notes: "MSBuild is in C:/BuildTools. The repositories are in D:/src."
browser_port: 18793             # for the extension; 0 turns it off
own_browser: [chromium]         # with arguments. Chromium, Chrome or Edge is found by itself
desktop_driver: cua-driver
projects:                       # settings for language servers, by folder
  ~/work/app:
    python: { analysis: { extraPaths: [src] } }
```

| `allow` | |
|---|---|
| `terminal` | Commands, Python programs, interactive terminals, and checks after edits |
| `files` | Reading, writing and searching files |
| `browser` | Tabs you share, and the node's own browser |
| `desktop` | The windows of the machine |
| `audio` | Recording, by a user interface only |

`notes` are told to every chat that begins while the node is connected. Use them for what only this machine has.

After an edit the client reports the problems that are new, if the language server is installed on the node:
`rust-analyzer`, `roslyn-language-server`, `pyright-langserver`, `tsrs` or `gopls`. PowerShell scripts are checked by
PowerShell itself.
