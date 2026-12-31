# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

@AGENTS.md

AGENTS.md, imported above, covers the module layout, the agent loop, and how to add tools, providers, commands, skills, and subagents. This file adds commands, behavior that spans several files, and the places where the code doesn't do what AGENTS.md or README.md says.

## Commands

```sh
cargo clippy --all-targets      # currently zero warnings
cargo fmt --check               # currently clean, default rustfmt settings
cargo test                      # needs `git`, but no network or API key
cargo test --lib                # all but the tests in main.rs
cargo test --lib tools::        # one module
cargo test --lib provider::tests::parses_invoke_xml -- --exact    # one test
cargo run                       # TUI
cargo run -- "your task"        # headless, one task
```

Both run modes need an API key from `codey setup`, a `.env` file, or `CODEY_API_KEY`. `cargo run -- /undo` and `cargo run -- /diff` don't.

To run the whole loop without a real model, set `CODEY_API_KEY` to any value and point `CODEY_BASE_URL` at a local server that answers POSTs with `data: {"choices":[{"delta":{"content":"..."}}]}` lines. Set `XDG_CONFIG_HOME` and `XDG_DATA_HOME` to a temporary directory so the developer's real config and sessions aren't touched.

## Behavior that spans several files

**The model protocol is plain text.** `build_body` (`provider/openrouter.rs`) never sends `req.tools`. The model learns about tools only from the system prompt, and replies with JSON text that `parse_decision` (`provider/mod.rs`) decodes: one call, `{"type":"tools","calls":[...]}` for several, or a final answer. Three places have to change together when the reply format changes:

1. `base_persona()` in `agent/prompt.rs` tells the model which format to use.
2. The `try_*` chain in `parse_decision` decodes it. Order matters: JSON is tried before XML, except that batches in markup come before single JSON objects, which may be in their arguments. Besides the formats AGENTS.md lists, it accepts `<invoke>`, `<tool_use>`, and `<|tool_call_start|>name(arg='x')<|tool_call_end|>`.
3. `StreamingAnswerExtractor` keeps calls out of the live answer: `CALL_MARKERS` lists the markup, `CALL_KINDS` and `BATCH_KINDS` the values of `type`, and only the outermost object's `content` is shown.

**A batch ends where something else comes between the calls.** Models invent results and go on with calls based on them. So blocks of markup, JSON objects, and fences count as one batch only if nothing but space (or a comma) separates them, and whatever follows the first other text is dropped. In an explicit list (`calls`, or a bare JSON array) every element is a call. One that can't be read becomes a `ToolRequest` with a `problem`, which the model gets as that call's result.

**Read-only calls run on blocking threads, all others in the run's own task** (`Calls` in `agent/loop_.rs`). The file tools block, so `read` uses `spawn_blocking`, which needs the registry in an `Arc`. A write stays in the task: aborting it on cancel must leave nothing running that changes files after the end snapshot. `subagent::is_read_only_call` decides by name, so a new read-only tool has to be added to `READ_ONLY_TOOLS`. The limit of 4 is for each group of each run, so a subagent's reads never wait for the place that the subagent takes. Approval for a group is asked before it starts, and for any other call right before it runs. For `run_command`, a non-zero exit code also skips the rest of the batch, though the result isn't marked as an error.

**The system prompt is assembled in two places.** `run_headless` (`main.rs`) and `submit_input` (`tui/mod.rs`) each combine the tool definitions, `delegate_definition()`, AGENTS.md, and skills in a `prepare_run` of its own, so change both. Subagents get a shorter prompt from `system_prompt` (`agent/subagent.rs`), with their workspace and tool names but no argument schemas, AGENTS.md, or skills.

**An invoked skill lives for one run.** `/name text` puts the skill's text in that run's system prompt only, so `skills::for_input` adds the skill's description to the user's message, which is what the session and compaction keep. Commands win over skills with the same name; `is_command` (`tui/commands.rs`) decides. The retry limits in `/review` and `/test-fix` are only instructions to the model. The one enforced limit is `MAX_ITERATIONS`, which both files state as a number. The last request carries a note, not saved in the session, that asks for the final answer; if the model still asks for a tool, it isn't run, and the run ends in an error.

**Tools differ by mode.** Only the TUI calls `register_mcp_tools`. Headless runs and subagents use `builtin_registry()` alone.

**`AgentEvent` has two consumers.** `handle_event` (`tui/mod.rs`) and `Printer` (`main.rs`) both match every variant, so a new one doesn't compile until both handle it. Subagents share their parent's channel, but `run_subagent` wraps each event of theirs in `AgentEvent::Subagent` with their ID. Headless prints those to stderr, marked `[coder-3f2a9c]`; stdout gets only the main agent's tools and answer. A `ToolResult` carries the ID of its `ToolCall`, and several calls may come before their results.

**Subagents that write never share a working tree.** `run_subagent` picks one of three ways. Read-only ones (`explorer`, `reviewer`, or any with `read_only: true`; see `subagent::is_read_only`) work in the workspace and just lack the other tools. A `coder` gets a `WorkCopy` (`agent/checkpoint/copy.rs`): a checkout in `.codey/history/copies/` of a snapshot taken for it, without ignored files. `tester` needs those files, so it works in the workspace and holds its `lease`, as does a coder that can't get a copy (no git, home directory, no checkpoint of the turn). Merging takes the lease too. While a copy is in use, it is the `Session`'s workspace, and `Confine::arguments` (`agent/confine.rs`) rewrites every path before approval and execution: paths into the main workspace lead to the copy, and writes to anywhere else are refused. A tool that such a subagent may use has to be added there.

**A merge never overwrites what it doesn't know.** `WorkCopy::merge` compares the copy's base, its result, and the file on disk, so ignored files count too. Changes in different places of a text file are merged; anything else that differs is a conflict and stays as it is in the workspace. The other files are still merged, but nothing is deleted if there is any conflict. The result is committed first as `refs/codey/<turn>/<subagent id>`, and that ref stays if anything wasn't merged, the subagent failed, or the run was cancelled. It goes when the turn is pruned (50 turns). Merged files go through `record_write_in`, so `/undo` covers them. A crash leaves the copy behind, and `recover` saves and removes it when the next turn starts.

**Tool calls are recorded only in the heading of their result.** Sessions hold user messages, tool results, and final answers. A result starts with ``Tool `read_file` {"path":"a.rs"} result:`` (or `failed:`), written by `add_tool_result` and read back by `recorded_call` (`agent/context.rs`). Long arguments are shortened or left out. Results saved by older versions have no arguments.

**Compaction replaces old messages with a `Digest`** (`agent/compact.rs`). The digest is a field of the session file, and its text is also the first message, so whoever reads `messages()` sees it. Messages with role `user` that Codey writes itself start with `NOTE_PREFIX`; `is_request` tells them from real requests, which decides what the current request is. `compact` changes the session only at the end, so it can be aborted. The newest messages, all that were added since the last request, are never removed, only cut if they are too long together; `AutoCompactor` counts them, so `run_if_due` must be called once before each request. The summary call goes through `side_query::ask`, whose deltas nobody hears, so it never shows up as an answer.

**One policy decides when to ask permission.** `decide` (`agent/approval.rs`) takes the mode, the session's allow rules, and the call; `Tool::requires_confirmation` and `is_dangerous` (`tools/shell.rs`) no longer affect prompts. `manual` (the default) asks for every write, shell command, and network call, plus anything outside the workspace, reads included; `auto-safe` drops the prompt for writes inside the workspace; `auto-all` never asks. `classify` matches built-in tools by name and must read path arguments as the tools do; any other registered tool counts as network. Allow rules live in memory in a handle that a `Session`'s clones and subagents share; the one for writes names the workspace, so it doesn't carry over to a coder's copy. Headless mode never asks, so `cargo run -- "..."` from this directory can edit this repo or run any command unprompted. The policy only prompts: tools themselves aren't confined to the workspace.

**Checkpoints sit outside the loop.** `submit_input` and `run_headless` both call `checkpoint::begin_turn` and `end_turn` around `run_agent`, on `Session::workspace()`. Cancelling aborts the task, so dropping the `Turn` takes the end snapshot on another thread; after a crash, the next turn, `/undo`, or `/diff` takes it. A snapshot can't see ignored files, so each turn records which paths it couldn't see at the start, and undo never deletes or overwrites one of those unless `before_write` saved its earlier state. All git calls go through `Store::run`, which shuts out the user's git configuration and `GIT_*` variables. Running Codey in this repo creates `.codey/history/` here.

**The TUI stays usable during a run.** `app.sessions.current()` is then the state from before the run, and `finish_run` overwrites it (as `collect_compaction` does after `/compact`), so nothing may change it meanwhile; that is what `ALLOWED_WHILE_BUSY` (`tui/commands.rs`) is for. `/btw` therefore adds the entries since `run_start` to the session's messages. `cancel_run` replaces the event channel, so a cancelled run can't reach the next one. Because people type during runs, a permission prompt takes no answer until typing has paused for a second (`TypingGuard`, `tui/input.rs`); until then keys go to the input line.

## Where the code differs from the docs

Checked by running the binary at commit b1cad86. Delete an entry when you fix it.

- **`model` / `CODEY_MODEL` is ignored.** `Session::new()` hardcodes `DEFAULT_MODEL`, and the loop sends `session.model()`. Only `/model` in the TUI changes it.
- **`workspace` only affects where AGENTS.md and skills are looked up.** Tools run in the current directory, from `Session::workspace()`.
- **`provider = "anthropic"` doesn't work with its default URL.** `create_provider` returns the same OpenAI-style client for every provider name, and that client can't use the Messages API that `default_base_url_for("anthropic")` points to. Changing the URL to Anthropic's OpenAI-compatible endpoint (`https://api.anthropic.com/v1/chat/completions`) isn't enough: Claude 4.7 and later reject a `temperature` below 1, and `run_agent` always sends 0.2 (from Anthropic's docs, not tested against the live API).
- **Headless mode doesn't stream.** It prints the answer once, when the run finishes.
- **An empty model response is retried only on the first step of a run**, because `attempt` in `run_agent` is never reset.

## Repository notes

- Keep AGENTS.md under 8,000 bytes (about 7,700 now). Codey puts it in its own system prompt and cuts it at that size with `String::truncate`, which panics if the cut lands inside a multi-byte character such as `→`. AGENTS.md files in parent directories count toward the same limit.
- `docs/` is gitignored, although one design spec in it is tracked, so new files there won't show up in `git status`.
