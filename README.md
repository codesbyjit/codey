# Codey

A fast terminal coding agent that helps you understand, edit, and test code. Codey
runs in your terminal as an interactive TUI or a one-shot headless command, and it
talks to an OpenRouter-compatible model.

## Features

- **Interactive TUI** with live streaming answers, tool-call blocks with diffs,
  permission prompts, and a token-usage indicator.
- **Headless mode** — `codey "your task"` streams the answer to stdout and saves
  the session.
- **Tool use** — list/read/write/edit files, search the codebase, and run shell
  commands, with a choice of when to ask for confirmation in the TUI.
- **Side questions** — `/btw <question>` asks about a run while it goes on.
- **Sessions** — persistent conversation history you can switch between
  (`/new`, `/sessions`, `/session`, `/prev`, `/next`, `/clear`).
- **Compaction** — when a conversation nears the end of the model's context window, or
  on `/compact`, its older part is replaced by a summary.
- **Undo** — `/undo` reverts the file changes of the last turn, and `/diff` shows them.
- **Skills & AGENTS.md** — repository instructions and skills are discovered
  automatically and injected into the system prompt.
- **Review and test-fix** — `/review` looks for problems in your changes, and `/test-fix`
  runs the project's checks and fixes what fails.
- **Subagents** — delegate exploration, coding, review and testing to specialized
  subagents, and watch them in a pane.
- **Provider abstraction** — OpenRouter by default; swap in other
  OpenAI-compatible or Anthropic providers via a single trait.

## Install

```sh
cargo build --release
# the binary is at target/release/codey
```

## Setup

```sh
codey setup
```

This writes `~/.config/codey/config.toml` with your provider, API key, model, and
preferences. A `.env` file in the project (or any parent directory) is also read
and supports `API_KEY`, `MODEL_NAME`, `API_URL`, `PROVIDER`, `CONTEXT_WINDOW`,
`COMPACT_PERCENT`, `CONFIRMATION_MODE`, and `WORKSPACE` (mapped to the canonical `CODEY_*` env vars).

Environment variables override the saved config:

```sh
export CODEY_API_KEY=sk-or-...
export CODEY_MODEL=openrouter/free
```

> Secrets are never hardcoded. The `.env` file is gitignored.

## Usage

```sh
codey                 # launch the interactive TUI
codey "refactor main.rs"   # run a single task and exit
codey setup          # configure providers and keys
codey /test-fix      # run the checks and fix what fails
codey "/review src"  # review files, a commit or a range
codey /diff          # show what the last turn changed in this directory
codey /undo          # revert it
codey --help         # show help
codey --version      # show version
```

### TUI keys

| Key | Action |
| --- | --- |
| `Enter` | submit prompt |
| `Ctrl-C` | cancel a running agent, also at a permission prompt / stop `/compact` / drop a pending `/btw` / quit when idle |
| `Ctrl-L` | clear the input line |
| `PageUp` / `PageDn` | scroll the conversation |
| `y` / `a` / `n` | permission prompt: allow once / allow for this session / deny, once you have stopped typing for a second |
| `/help` | show available commands |

### Slash commands

`/help` `/btw <question>` `/cancel` `/new` `/sessions` `/session <n>` `/prev` `/next` `/model [name]`
`/context` `/compact` `/clear` `/undo [force]` `/diff` `/skills` `/agents` `/tools` `/mcp` `/quit`
`/review [fix] [target]` `/test-fix [command or target]` `/<skill> [text]`

While Codey works or compacts, commands that change or switch the session, and `/undo`
and `/diff`, are refused. Other text waits in the input line until you press Enter after the run.

### Skills

A skill is a set of instructions for the model. `/<name> text` starts a run with that
skill, in the TUI and as `codey "/<name> text"`. `/skills` lists them. Two are built in:

- `/review` reviews the uncommitted changes, or the files, directory, commit or range you
  name, and reports problems by severity. It is told to change nothing, unless you write
  `/review fix`: then it also fixes what it found.
- `/test-fix` runs the check command you name, or the project's usual one, fixes the cause
  of the failures, and runs it again, up to 3 times. It is told never to weaken a test.

These limits are instructions, and a model can ignore them; `/undo` reverts the edits. Only
the limit of 16 steps for each run is enforced. A step is one reply of the model, which can
have several tool calls.

To add a skill, write `.codey/skills/<name>/SKILL.md` in the project, or
`~/.config/codey/skills/<name>/SKILL.md` for all projects:

```markdown
---
name: deploy
description: Ship a release
invoke-only: true
---
What the model should do, step by step.
```

Without `invoke-only: true`, a skill is also loaded when its name or a longer word of its
description occurs in your request. Of skills with the same name, the project's wins, then
yours, then the built-in one. Commands win over skills.

### Side questions

`/btw <question>` asks the model something without stopping the run. It sees the session
and the run's progress so far, but it has no tools, so it can't read files or change
anything. The answer is only shown on screen: the run doesn't see it and it isn't saved.
You can ask one question at a time. A pending one survives the end or the cancelling of
the run, and is dropped when you clear or switch the session. `/btw` works only in the TUI.

### Subagents

Codey can hand a part of the work to a subagent: `explorer` and `reviewer` only read,
`coder` changes files, and `tester` runs commands. While they work, a pane shows the task,
status, estimated tokens and latest activity of each. `/agents` lists those of the current
session and where their own session files are.

- A `coder` works in its own copy of the workspace, in `.codey/history/copies/`, which has
  everything but the files that git ignores. When it succeeds, its changes are merged and
  belong to the turn, so `/undo` and `/diff` cover them.
- If a file also changed in the workspace in the same place, or the workspace has a file of
  that name that the copy lacked, such as `.env`, yours stays as it is. The coder's other
  changes are merged, but then it deletes nothing. Codey names the files and the `git`
  command that shows the coder's version.
- The changes of a coder that failed or was cancelled are kept in the same way, as long as
  the turn is kept.
- A `tester` works in the workspace itself, one at a time. So does a `coder` if there is no
  checkpoint of the turn; Codey says so.

### Compaction

Codey compacts a conversation by itself, in the TUI, headless and in subagents, when the
next request would fill `compact_percent` of `context_window`. `/compact` does it at once.
What stays:

- your current request and the latest messages, word for word
- your earlier requests, shortened, and the list of files read or changed with the file tools
- a summary of decisions and findings, written by the model. If the model gives none,
  Codey says so and compacts without it.

The rest is removed from the session for good, but stays on screen until you leave it.
`Ctrl-C` or `/cancel` stops `/compact` and leaves the session as it was.

Set `context_window` to what your model really has. If it is larger than that, requests
fail before Codey compacts anything.

### Undo

A turn is one message from you and everything Codey does in response. Codey uses `git`
to snapshot the workspace before and after each turn, in a separate repository at
`.codey/history/`. It never writes to your own repository, and `git status` doesn't
show the history. The last 50 turns are kept; delete the directory to drop them all.

- Repeating `/undo` goes back one turn at a time, whichever session the turn was in.
- If a file changed again after the turn, `/undo` refuses and names it. `/undo force`
  reverts it anyway, and says which commit holds what it replaced.
- Without `git`, and in your home directory or above it, turns run but can't be undone.

`/undo` doesn't cover files outside the workspace, ignored files changed by shell
commands (those changed by the file tools are covered), nested git repositories and
submodules, empty directories, or permissions other than the exec bit on files that
were deleted. It names what it left alone when it can tell. Only `.gitignore` files
count as ignore rules, so files ignored in other ways are copied into the history.

## How it works

1. Your prompt and the system prompt (persona + tool definitions + AGENTS.md +
   skills) are sent to the model.
2. The model returns a **tool call** (`{"type":"tool",...}`), up to 8 of them
   (`{"type":"tools","calls":[...]}`), or a **final answer** (`{"type":"final",...}`).
   Codey is tolerant: it also understands Claude-style XML tool calls and plain prose.
   Calls that only read run at the same time, up to 4 at once. All others run alone and in
   order, and if one fails or is denied, those after it are skipped.
3. Tool results are observed, and the loop continues until a final answer.
4. The conversation is saved as a JSON session on disk. The TUI goes on with the one that
   was used last.

## Configuration

| Field | Default | Meaning |
| --- | --- | --- |
| `provider` | `openrouter` | `openrouter`, `openai`, or `anthropic` |
| `api_key` | — | your provider key |
| `model` | `openrouter/free` | model identifier |
| `base_url` | OpenRouter chat completions | API endpoint |
| `context_window` | `500000` | size of the model's context window in tokens |
| `compact_percent` | `80` | how full it may get before Codey compacts, from 10 to 95 |
| `workspace` | current dir | root the agent operates in |
| `confirmation_mode` | `manual` | when the TUI asks first: `manual`, `auto-safe`, or `auto-all` |

### Confirmation modes

- `manual` asks before every write, shell command, and network call, and before
  touching any path outside the workspace, reads included.
- `auto-safe` is the same, but writes inside the workspace don't ask.
- `auto-all` never asks.

External (MCP) tools count as network calls. The older names still work: `always` and
`dangerous` mean `manual`, and `never` means `auto-all`. Unknown names mean `manual`.

"Allow for this session" covers only that exact command, that tool inside the
workspace, that tool on that exact outside path, or that external tool. It is
forgotten when Codey exits. For writes it covers one workspace, so each `coder`, whose
workspace is a copy, asks again.

**Headless mode (`codey "your task"`) never asks, whatever the mode**, because nobody
is there to answer. It can edit files and run any command unprompted, also in `/review` and
`/test-fix`. Of the slash commands only `/undo`, `/diff` and skills work there; the others
are refused, not run as a task.

## Development

```sh
cargo check
cargo test
cargo clippy --all-targets
cargo build --release
```

See [`AGENTS.md`](./AGENTS.md) for the architecture and how to extend Codey with
new tools, providers, commands, skills, and subagents.
