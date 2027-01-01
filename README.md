# Codey

![Codey, a coding agent for your terminal](./thumbnail.png)

A fast terminal coding agent, written in Rust. Codey reads, edits and tests code in your
project, as an interactive terminal app (TUI) or as a one-shot command. It works with
OpenRouter, OpenAI, and other APIs that are compatible with OpenAI's chat completions.

- [Features](#features)
- [Quick start](#quick-start)
- [Usage](#usage)
- [Guide](#guide): [permissions](#permissions), [undo](#undo-and-diff),
  [side questions](#side-questions), [compaction](#compaction), [skills](#skills),
  [subagents](#subagents), [sessions](#sessions), [AGENTS.md](#project-instructions-agentsmd)
- [Configuration](#configuration)
- [System design](#system-design)
- [Security and privacy](#security-and-privacy)
- [Known limitations](#known-limitations)
- [Development](#development)

## Features

| | |
| --- | --- |
| **Interactive TUI** | Live answers, tool calls with diffs, permission prompts, and a subagent pane |
| **Headless mode** | `codey "your task"` runs one task and exits |
| **Tools** | List, read, write, edit and search files, and run shell commands |
| **Permissions** | Three modes, and "allow for this session" rules |
| **Undo** | `/undo` reverts the file changes of a turn, and `/diff` shows them. Your own git repository is never written to |
| **Parallel reads** | The model can ask for several tools at once. Those that only read run at the same time |
| **Subagents** | Explorer, coder, reviewer and tester. A coder works in its own copy of the project |
| **Side questions** | `/btw` asks something while a run goes on |
| **Compaction** | Long conversations are shortened before they exceed the model's context window |
| **Skills** | `/review` and `/test-fix` are built in, and you can add your own |
| **Sessions** | Conversations are saved as JSON files, and you can switch between them |

## Quick start

You need:

- Rust 1.89 or newer, to build Codey
- `git`, for `/undo`, `/diff` and the coder's own copy. Codey runs without it, but then
  these don't work
- `sh`, for shell commands
- an API key

```sh
git clone https://github.com/codesbyjit/codey.git
cd codey
cargo build --release
install -Dm755 target/release/codey ~/.local/bin/codey   # or any directory in your PATH

codey setup          # asks for provider, API key, model, URL and confirmation mode
cd your-project
codey
```

Codey has been tested on Linux only.

> The model you enter in `codey setup` isn't used yet. New sessions start with
> `openrouter/free`; change it with `/model <name>` in the TUI.
> See [Known limitations](#known-limitations).

## Usage

```sh
codey                       # start the TUI
codey "refactor main.rs"    # run one task and exit
codey /test-fix             # run the project's checks and fix what fails
codey "/review src"         # review files, a commit or a range
codey /diff                 # show what the last turn changed in this directory
codey /undo                 # revert it
codey setup                 # configure the provider and the key
codey --help
codey --version
```

**Headless mode never asks for permission, whatever the confirmation mode**, because nobody
is there to answer. It can edit files and run any command. It prints the tool names and the
answer to stdout, and everything else, such as tool results and progress, to stderr. The
answer comes in one piece at the end. Each headless task starts a new session, which is saved
if the task succeeds.

Of the slash commands, only `/undo`, `/diff` and skills work headless. The others are refused.

### Commands in the TUI

| Command | What it does | During a run |
| --- | --- | --- |
| `/help` | Show or hide the help | yes |
| `/btw <question>` | Ask something on the side | yes |
| `/cancel` | Stop the run or `/compact`, or drop a `/btw` question | yes |
| `/new` | Start a new session | |
| `/sessions` | List the sessions | yes |
| `/session <n>` | Switch to a session by its number | |
| `/prev`, `/next` | Switch to the session before or after this one | |
| `/model [name]` | Show or change the session's model | |
| `/context` | Show how full the context window is | yes |
| `/compact` | Shorten the conversation now | |
| `/clear` | Remove all messages from the session | |
| `/undo [force]` | Revert the file changes of the last turn | |
| `/diff` | Show the file changes of the last turn | |
| `/review [fix] [target]` | Review changes or files | |
| `/test-fix [command or target]` | Run the checks and fix what fails | |
| `/<skill> [text]` | Run any other skill | |
| `/skills`, `/agents`, `/tools`, `/mcp` | List what is available | yes |
| `/quit`, `/exit` | Exit | yes |

What can't be used during a run stays in the input line, so you can press Enter again
when the run is done.

### Keys

| Key | Action |
| --- | --- |
| `Enter` | Submit |
| `Up` / `Down` | Go through earlier prompts; scroll a permission prompt |
| `PageUp` / `PageDown` | Scroll |
| `Ctrl-L` / `Esc` | Clear the input line; `Esc` also closes the help |
| `y` or `Enter` / `a` / `n` or `Esc` | At a permission prompt: allow once / allow for this session / deny |
| `Ctrl-C` | Cancel the run, stop `/compact`, or drop a `/btw` question. If there is none of these, exit |

A permission prompt takes an answer only after you have stopped typing for a second, so a
prompt that appears while you type isn't answered by accident.

## Guide

### Permissions

`confirmation_mode` decides when the TUI asks before it runs a tool:

| Call | `manual` (default) | `auto-safe` | `auto-all` |
| --- | --- | --- | --- |
| Read inside the workspace | runs | runs | runs |
| Write inside the workspace | asks | runs | runs |
| Shell command | asks | asks | runs |
| Any path outside the workspace, reads included | asks | asks | runs |
| External (MCP) tool | asks | asks | runs |

"Allow for this session" is narrow, and is forgotten when Codey exits. It covers:

- **Shell command:** exactly this command
- **Write:** this tool, anywhere in this workspace. Each `coder` works in a copy, which is a
  workspace of its own, so it asks again.
- **Path outside the workspace:** this tool, on exactly this path
- **External tool:** every call of this tool

The older mode names still work: `always` and `dangerous` mean `manual`, and `never` means
`auto-all`. An unknown name means `manual`.

### Undo and diff

A turn is one message from you and everything that Codey does in response. Codey takes a
snapshot of the workspace before and after each turn.

- Repeating `/undo` goes back one turn at a time, whichever session the turn was in.
- If a file changed again after the turn, `/undo` refuses and names it. `/undo force`
  reverts it anyway, and says which commit holds what it replaced.
- In the TUI, the model is told about an undo, so it doesn't count on edits that are gone.
- Cancelled turns can be undone too.
- The last 50 turns are kept in `.codey/history/`. Delete that directory to drop them all.

`/undo` doesn't cover:

- files outside the workspace
- ignored files that a shell command changed. Those that the file tools changed are covered
- nested git repositories, submodules and empty directories
- permissions of deleted files, other than the executable bit

Codey names what it left alone when it can tell. Only `.gitignore` files count as ignore
rules, so files that are ignored in another way are copied into the history. Without `git`,
and in your home directory or above it, turns run but can't be undone.

### Side questions

`/btw <question>` asks the model something without stopping the run. It sees the session and
the progress of the run so far. It has no tools, so it can't read files or change anything.
The answer is only shown on the screen: the run doesn't see it, and it isn't saved.

You can ask one question at a time. A pending one survives the end or the cancelling of the
run, and is dropped when you clear or switch the session.

### Compaction

Codey compacts a conversation by itself when the next request would fill `compact_percent` of
`context_window`. That also works in headless mode and in subagents. `/compact` does it at once.

What stays:

- your current request and the latest messages, word for word. Only if the newest messages
  are too long together, they are cut in the middle
- your earlier requests, shortened
- the list of files that the file tools read or changed
- a summary of decisions and findings, written by the model. If the model gives none, Codey
  says so and compacts without it

The rest is removed from the session for good, but stays on the screen until you leave the
session.

> Set `context_window` to what your model really has. If it is set higher, requests fail
> before Codey compacts anything.

### Skills

A skill is a set of instructions for the model. `/<name> text` starts a run with it, in the
TUI and as `codey "/<name> text"`. Two are built in:

- **`/review`** reviews the uncommitted changes, or the files, directory, commit or range that
  you name, and lists problems by severity. It is told to change nothing. `/review fix` also
  fixes what it found.
- **`/test-fix`** runs the check command you name, or the project's usual one, fixes the cause
  of the failures, and runs it again, up to 3 times. It is told never to weaken a test.

These limits are instructions, and a model can ignore them. `/undo` reverts the edits.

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

Without `invoke-only: true`, a skill is also loaded when your request contains its name or
one of the longer words of its description. If several skills have the same name, the project's
wins, then yours, then the built-in one. Commands win over skills.

### Subagents

The model can hand a part of the work to a subagent. A subagent has its own conversation, and
only its answer goes back to the main one.

| Subagent | Tools | Where it works |
| --- | --- | --- |
| `explorer` | read, list, search | the workspace |
| `reviewer` | read, list, search | the workspace |
| `coder` | read, list, search, write, edit | its own copy, merged when it succeeds |
| `tester` | read, list, search, shell | the workspace, while no other subagent writes to it |

Any of them can be started as read-only, and then it gets only the reading tools. Subagents
can't start others.

While they work, a pane shows the task, status, estimated tokens and latest activity of each.
`/agents` lists those of the current session, with their session files.

When a coder's work can't be merged completely:

- A file that also changed in your workspace in the same place stays as you have it. So does a
  file that the copy didn't have, such as an ignored `.env`.
- The coder's other changes are merged, but then nothing is deleted.
- Codey names the files and prints the `git` command that shows the coder's version. The
  changes of a coder that failed or was cancelled are kept in the same way.

Merged changes belong to the turn, so `/undo` and `/diff` cover them.

### Sessions

Codey saves each conversation as a JSON file and goes on with the one you used last. `/new`
starts another. A run that you cancel isn't added to the session, but the files that it changed
stay changed until you use `/undo`.

### Project instructions: AGENTS.md

Codey adds `AGENTS.md` to the system prompt, from the workspace and all directories above it,
the outermost first. Together they are cut at 8,000 bytes.

## Configuration

`codey setup` writes `~/.config/codey/config.toml` on Linux:

```toml
provider = "openrouter"
api_key = "sk-or-..."
model = "openrouter/free"
base_url = "https://openrouter.ai/api/v1/chat/completions"
context_window = 500000
compact_percent = 80
confirmation_mode = "manual"
```

| Field | Environment variable | Name in `.env` | Default | Meaning |
| --- | --- | --- | --- | --- |
| `provider` | `CODEY_PROVIDER` | `PROVIDER` | `openrouter` | `openrouter`, `openai` or `anthropic` (see [limitations](#known-limitations)) |
| `api_key` | `CODEY_API_KEY` | `API_KEY` | none | Your key |
| `model` | `CODEY_MODEL` | `MODEL_NAME` | `openrouter/free` | Not used yet (see [limitations](#known-limitations)) |
| `base_url` | `CODEY_BASE_URL` | `API_URL` | OpenRouter | The full URL for chat completions |
| `context_window` | `CODEY_CONTEXT_WINDOW` | `CONTEXT_WINDOW` | `500000` | Size of the model's context window, in tokens |
| `compact_percent` | `CODEY_COMPACT_PERCENT` | `COMPACT_PERCENT` | `80` | How full it may get before Codey compacts, from 10 to 95 |
| `confirmation_mode` | `CODEY_CONFIRMATION_MODE` | `CONFIRMATION_MODE` | `manual` | `manual`, `auto-safe` or `auto-all` |
| `workspace` | `CODEY_WORKSPACE` | `WORKSPACE` | current directory | Where to look for AGENTS.md and skills. Tools always work in the current directory |

If a setting has several values, the first of these wins:

1. the environment variable
2. the `.env` file in the current directory, then those in the directories above it. Both
   names work there
3. `config.toml`
4. the default

### Where Codey keeps files

| Path on Linux | Content |
| --- | --- |
| `~/.config/codey/config.toml` | Configuration, with your API key |
| `~/.config/codey/skills/` | Your skills |
| `~/.local/share/codey/sessions/` | Sessions, one JSON file each |
| `~/.local/share/codey/subagents/<session id>/` | Sessions of the subagents |
| `<project>/.codey/skills/` | The project's skills |
| `<project>/.codey/history/` | Snapshots for `/undo`, and the coders' copies. Git ignores it |

Codey follows `XDG_CONFIG_HOME` and `XDG_DATA_HOME`.

## System design

### Overview

Codey is one program. The user interface, the agent loop, the tools and the model connection
are separate parts, and the loop doesn't know which interface it runs under.

```mermaid
flowchart TB
    user([You])

    subgraph ui["User interface"]
        tui["TUI<br/>src/tui"]
        headless["Headless<br/>src/main.rs"]
    end

    subgraph agent["Agent: src/agent"]
        loop["Agent loop<br/>loop_.rs"]
        approval["Approval policy<br/>approval.rs"]
        compact["Compaction<br/>compact.rs"]
        sub["Subagents<br/>subagent.rs"]
        checkpoint["Checkpoints<br/>checkpoint.rs"]
        session["Session<br/>session.rs"]
        side["Side questions<br/>side_query.rs"]
    end

    provider["Provider<br/>src/provider"]
    tools["Tools<br/>src/tools"]
    model[("Model API")]
    files[("Your files")]
    shadow[("Shadow git repo<br/>.codey/history")]
    json[("Session files<br/>JSON")]

    user --> tui & headless
    tui & headless -->|start a run| loop
    loop -.->|AgentEvent| tui & headless
    tui -->|/btw| side
    tui & headless -->|start and end of a turn| checkpoint

    loop --> approval
    loop --> compact
    loop --> provider
    loop --> tools
    loop -->|delegate| sub
    sub -->|own loop| loop
    loop --> session

    side --> provider
    compact --> provider
    provider <--> model
    tools --> files
    checkpoint --> shadow
    checkpoint --> files
    session --> json
```

Rules that the design keeps:

- **The TUI thread never does the work of the model or the tools.** Runs, `/undo`, `/diff`,
  `/compact` and `/btw` work in the background, so the screen stays responsive.
- **The loop talks to the interface only through `AgentEvent`s**, sent over a channel. The TUI
  turns them into screen content, and headless mode prints them.
- **Nothing is stored in a database.** Sessions are JSON files and snapshots are git objects, so
  you can read both without Codey.

### Modules

| Module | Responsibility |
| --- | --- |
| `src/main.rs` | Command line, `codey setup`, headless runs |
| `src/config/` | Configuration from file, `.env` and environment |
| `src/provider/` | HTTP and streaming, and reading the model's replies |
| `src/tools/` | The `Tool` trait, the registry, and the built-in tools |
| `src/agent/loop_.rs` | The agent loop, batches, asking for approval |
| `src/agent/approval.rs` | When to ask, and the rules for a session |
| `src/agent/checkpoint.rs` | Snapshots, `/undo`, `/diff` |
| `src/agent/checkpoint/copy.rs` | Copies for coders, and merging them |
| `src/agent/confine.rs` | Keeps a coder's tools inside its copy |
| `src/agent/subagent.rs` | Definitions of the subagents, and running them |
| `src/agent/context.rs`, `compact.rs` | Messages, token estimates, compaction |
| `src/agent/session.rs`, `src/storage/` | Sessions, and saving them |
| `src/agent/side_query.rs` | One model call without tools, for `/btw` and for summaries |
| `src/agent/prompt.rs`, `instructions.rs`, `skills.rs` | The system prompt, AGENTS.md, skills |
| `src/mcp/` | MCP configuration and adapter. It doesn't connect to servers yet |
| `src/tui/` | State, drawing, keys, slash commands |

### What happens in a turn

```mermaid
sequenceDiagram
    actor U as You
    participant I as TUI or headless
    participant C as Checkpoints
    participant L as Agent loop
    participant M as Model
    participant T as Tools

    U->>I: request
    I->>C: take the start snapshot
    I->>L: run with a copy of the session
    loop at most 16 steps
        L->>L: compact if the context is nearly full
        L->>M: system prompt and messages
        M-->>L: reply, streamed
        alt tool calls
            opt approval needed, TUI only
                L->>I: PermissionRequest
                I->>U: prompt
                U-->>I: once, session or deny
                I-->>L: reply
            end
            L->>T: run the calls
            T-->>L: one result for each call, in order
        else final answer
            L-->>I: Finished
        end
    end
    I->>C: take the end snapshot
    I->>I: save the session
```

A step is one reply of the model. Tools can run in the first 15 steps. The 16th request tells the
model to give its final answer; if it asks for another tool instead, the run ends with an error.

### The model protocol

Codey doesn't use the tool-calling feature of the API, because support for it differs between
models, and free ones in particular. Instead, the system prompt describes the tools, and the model
replies with JSON in plain text:

```json
{"type": "tool", "tool": "read_file", "arguments": {"path": "src/main.rs"}}
```

```json
{"type": "tools", "calls": [
  {"tool": "read_file", "arguments": {"path": "src/main.rs"}},
  {"tool": "search_files", "arguments": {"pattern": "fn main"}}
]}
```

```json
{"type": "final", "content": "the answer"}
```

- **Reading is forgiving.** `parse_decision` also accepts JSON in code fences or within other text,
  several XML styles, and plain prose, which counts as the final answer.
- **Made-up results are cut off.** Models sometimes invent a tool result and go on from there.
  Calls count as one batch only if nothing stands between them. What follows is dropped.
- **Results go back as `user` messages.** Without native tool calls there is no `tool_call_id`,
  and some APIs reject a `tool` message that lacks one. The session file still says `tool`.
- **Answers are shown live.** `StreamingAnswerExtractor` picks the text of the answer out of the
  growing JSON, and keeps tool calls off the screen.

### Running tools

One reply can have up to 8 calls. Calls that only read and stand next to each other form a group
and run at the same time, 4 at most. Every other call runs alone.

```mermaid
flowchart LR
    reply["Reply with calls<br/>read, read, edit, test"] --> g1
    subgraph g1["Group: at the same time"]
        r1[read]
        r2[read]
    end
    g1 --> w[edit alone]
    w -->|succeeded| t[test alone]
    w -->|failed or denied| skip["skip the rest,<br/>and tell the model"]
```

- Each call gets exactly one result, and the results are in the order of the calls.
- If a write or a command fails or is denied, the rest is skipped, because it may depend on it.
  For a command, any exit code other than 0 counts as a failure.
- Reads run on threads of their own. Everything else runs in the run's own task, so after you cancel,
  no file tool goes on writing. A cancelled command is killed, but programs that it started may live on.

| Built-in tool | Limits |
| --- | --- |
| `list_files` | One directory, not its subdirectories |
| `read_file` | Text in UTF-8. Of files over 200,000 bytes, only the beginning |
| `search_files` | Regular expressions, 200 matches, files up to 5 MB. Ignored files are searched too |
| `write_file`, `edit_file` | `edit_file` replaces an exact piece of text |
| `run_command` | `sh -c`, 5 minutes unless the model sets another limit |
| `delegate_subagent` | Only for the main agent |

### Checkpoints

Snapshots are commits in a second git repository, the shadow repository. Its work tree is your
project, but its data is in `.codey/history/`:

```
.codey/history/
  git/       the shadow repository
  turns/     a record for each turn: label, commits, what couldn't be covered
  copies/    the copies that coders work in
  lock       lets one process or thread in at a time
```

- **Your repository is left alone.** Codey doesn't write to your `.git`, and its own git calls shut
  out your git configuration and `GIT_*` variables. File contents are stored byte for byte.
- **Ignored files are not in snapshots**, because `node_modules` or `target/` would make them huge.
  So the file tools save the old state of a file before they change it, and `/undo` can restore an
  ignored file that was edited. It never touches one whose old state it doesn't know.
- **Crashes are covered.** If Codey is killed during a turn, the end snapshot is taken when the
  next turn starts, or at the next `/undo` or `/diff`.

### Subagents that write

```mermaid
flowchart TB
    start["delegate_subagent"] --> q{"Can it write?"}
    q -->|"no: explorer, reviewer, read_only"| ro["Work in the workspace<br/>with reading tools only"]
    q -->|coder| copy["Own copy of the workspace,<br/>from a snapshot"]
    q -->|tester| lease["Wait for the lease,<br/>then work in the workspace"]
    copy --> ok{"Succeeded?"}
    ok -->|no| keep["Keep the changes as a ref<br/>in the shadow repository"]
    ok -->|yes| merge["Merge under the lease"]
    merge --> each{"For each file"}
    each -->|only the coder changed it| take[Take it over]
    each -->|changed in different places| both[Merge the text]
    each -->|anything else| conflict["Conflict: leave yours,<br/>keep the coder's version"]
```

- **The lease** is a lock for each workspace. Only one subagent at a time may write to it, and
  merging needs it too. It works within one Codey process.
- **A tester has no copy**, because tests need ignored files such as `node_modules` and `target/`,
  which a copy doesn't have.
- **A coder can't leave its copy.** `Confine` follows each path as the file system does, links
  included. Paths into your workspace lead to the copy instead, and writes to other places are
  refused.
- Without a checkpoint of the turn, for example without `git`, there can be no copy. Then the coder
  works in the workspace, under the lease, and Codey says so.
- At most 8 subagents work at the same time. In one reply, only read-only ones run side by side, 4
  at most.

### Context and compaction

Before each request, Codey estimates the size of the system prompt and the messages, at about 4
characters for each token. At `context_window × compact_percent`, by default 400,000 tokens, it
compacts.

```mermaid
flowchart LR
    subgraph before["Before"]
        o["Older messages"] --- r1["Current request"] --- n1["Latest messages"]
    end
    subgraph after["After"]
        d["Digest:<br/>earlier requests, files,<br/>notes, summary"] --- r2["Current request"] --- n2["Latest messages"]
    end
    before --> after
```

The model writes only the summary in the digest. Requests, files and notes are copied from the
session, so they can't be made up, and they stay even if the model fails. The session changes only
at the very end, so stopping `/compact` leaves it as it was.

### When something goes wrong

| What happens | What Codey does |
| --- | --- |
| The model's first reply is empty or unusable | Asks once more, then ends the run with an error |
| The API returns an error | Ends the run and shows the error |
| A tool fails | Gives the error to the model, which can try something else |
| You cancel | Stops the run, takes the end snapshot, and keeps unmerged work of coders |
| Codey is killed | At the next turn, finishes the snapshot and saves what is in leftover copies |
| The session can't be saved | Says so once and goes on |

## Security and privacy

- **The modes ask, but they aren't a sandbox.** An approved command can do whatever your user
  account can. Headless mode and `auto-all` don't ask at all, so use them where you could afford to
  lose the files, or in a container.
- **Your code goes to the model's provider.** File contents, command output and AGENTS.md are part of
  the requests.
- **Keys and contents are stored as plain text:** the API key in `config.toml`, and file contents in
  the sessions and in `.codey/history/`. On Linux and macOS, only your account can open the history
  directory.
- **Never commit keys.** This repository ignores `.env` files. Check that your project does too.

## Known limitations

- **The configured model is ignored.** `model` and `CODEY_MODEL` have no effect. New sessions, and
  so all headless tasks, use `openrouter/free`. In the TUI, `/model <name>` changes the model of the
  current session, and Codey remembers it with the session.
- **`anthropic` doesn't work as a provider.** Codey only speaks the OpenAI format. To use Claude
  models, go through OpenRouter.
- **MCP servers aren't connected.** Codey reads their configuration, but calling their tools returns
  an error.
- **Some answers may be cut off on the screen.** If a model answers in plain text instead of JSON, the
  live display can stop at the first `{` or code block. The session file has the whole answer.
- **Sessions aren't tied to a project.** The TUI goes on with the last session, even if it came from
  another directory. Use `/new` when you switch projects.
- **Token counts are estimates,** and can be off for code or for languages other than English.
- **Two Codey processes in one directory** don't know about each other's subagents, so they can write
  at the same time.

## Development

```sh
cargo test                     # needs git, but no network and no API key
cargo clippy --all-targets     # must have no warnings
cargo fmt --check
cargo build --release
```

To try the whole program without a real model, set `CODEY_API_KEY` to any value and point
`CODEY_BASE_URL` at a local server that streams chat completions. Set `XDG_CONFIG_HOME` and
`XDG_DATA_HOME` to a temporary directory, so that your own configuration and sessions aren't used.

To add something:

| What | How |
| --- | --- |
| Tool | Implement `tools::Tool` and register it in `builtin_registry()`. Add it to `classify` in `approval.rs`, or it counts as network access |
| Provider | Implement `provider::Provider` and add it to `create_provider` |
| Slash command | Add it to `handle_command` in `tui/commands.rs` |
| Subagent | Add it to `builtin_subagents` in `agent/subagent.rs` |
| Skill | Add a `SKILL.md`; no code is needed |

[`AGENTS.md`](./AGENTS.md) has the details, and [`CLAUDE.md`](./CLAUDE.md) explains behavior that
spans several files.

## License

[MIT](./LICENSE)
