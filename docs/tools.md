# Tools

What a chat can use. Tools of a node take `node`; without it they run on the node of the chat. A chat's tools do not
change while it lives.

## On a node

| Tool | |
|---|---|
| `terminal` | A shell command: bash, or PowerShell on Windows. `background` lets it run on; the chat is told when it ends |
| `execute_code` | A Python program |
| `read_file` | Text in most encodings, and pictures |
| `write_file`, `patch` | Keep the encoding and line ends of a file, and report new problems the edit made |
| `search_files` | By content or by name |
| `browser` | Tabs you share, and tabs in a browser of the node's own (`own`). Pages are text, with a number at everything that can be used |
| `desktop` | Windows: a picture, the elements with numbers, clicks and keys |

## In the core

| Tool | |
|---|---|
| `jobs` | Background commands: list, output, stop |
| `web_search`, `web_extract` | Searching, and reading a page as Markdown |
| `agent_spawn`, `agent_send`, `agent_list`, `agent_stop` | Other assistants, each a chat of its own |
| `schedule` | Something to do later or again and again |
| `clarify` | A question to you. The chat waits, however long it takes |
| `todo` | The steps of longer work, shown to you |
| `session_search` | What was said in earlier chats of the profile |
| `skills_list`, `skill_view`, `skill_manage` | Skills |
| `memory` | The short notes that every chat gets |
| `recall`, `retain`, `reflect` | The long memory, if the profile has a bank |
| `node_list` | The machines, and what each allows |

## Agents

An agent sees nothing of the chat that started it. It gets a task, and may get another model, node, folder or a choice
of tools. The one who started it goes on meanwhile, and is told the agent's last message when it ends. Both can write to
each other at any time, and an agent that has ended goes on where it was when it is written to. With `worktree` it gets
a git worktree on a branch of its own. Stopping a chat stops its agents.

## Goals

A user interface can give a chat a goal. After each reply another model judges whether it is reached. If not, the chat is
told what is missing and goes on. It ends when the goal is reached, when only you can help, after `max_rounds` replies, or
when you stop it. While commands run in the background or agents work, nothing is judged.

## Schedules

`when` is five fields of cron, in your time zone, a time such as `2026-12-28 09:30`, or a time from now such as `+90m`.
Each run is a chat of its own: a task for a model, or a command without one. What was due while the core was away is made
up for once. A run is left out if the one before has not ended.

## Memory

Three things last beyond a chat, from small to large:

1. **Notes** (`memory.md`, `user.md`): a few lines that every chat gets, 2,200 and 1,375 characters at most.
2. **Skills**: how to do a kind of work. Chats see the names and read what they need.
3. **The long memory**: a [Hindsight](https://github.com/vectorize-io/hindsight) server, searched with `recall`. With
   `digest`, a cheap model reads each chat once nobody uses it any more and keeps the few facts worth keeping.
