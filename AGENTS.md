# AGENTS.md — Codey

Codey is a Rust terminal coding agent (TUI + headless) built on Tokio and Ratatui.

## Directory structure

```
src/
  main.rs              CLI dispatch, `codey setup`, headless runs; uses the `codey` lib crate.
  lib.rs               Library crate root; re-exports the public API.
  config/mod.rs        Config loading/saving, env + .env overrides, confirmation modes.
  provider/
    types.rs           ChatMessage, FinishDecision, ToolRequest, StreamDelta, ProviderError.
    mod.rs             Provider trait, create_provider, parse_decision, StreamingAnswerExtractor.
    openrouter.rs      OpenRouter / OpenAI-compatible HTTP + SSE streaming.
  tools/
    mod.rs             Tool trait, ToolContext, resolve_path, schema, builtin_registry.
    registry.rs        ToolRegistry: register/execute.
    filesystem.rs      list_files, read_file, write_file (with diff), edit_file (with diff).
    search.rs          regex search_files over the workspace.
    shell.rs           async run_command with timeout, kill_on_drop, danger heuristic.
  agent/
    mod.rs             AgentEvent and SubagentEvent, MAX_ITERATIONS, DELEGATE_TOOL.
    approval.rs        Approval policy: decide() from mode, session allow rules, and tool call.
    loop_.rs           The agent loop: stream → decide → tools/subagents → repeat.
    checkpoint.rs      Per-turn snapshots in a shadow git repo; undo() and diff().
    checkpoint/copy.rs Workspace copies for subagents, and merging them back.
    confine.rs         Keeps tool paths inside such a copy.
    compact.rs         Compaction: digest of old messages, AutoCompactor, `/compact`.
    context.rs         Conversation, token estimation, Limits, recorded tool calls.
    side_query.rs      `/btw`: one model call without tools, outside any session.
    session.rs         Session (JSON persistence, workspace) and SessionManager.
    prompt.rs          build_system_prompt + base_persona (the Claude-like system prompt).
    skills.rs          Skill discovery, `/name text`, and loading for a request (for_input).
    instructions.rs    AGENTS.md upward discovery.
    subagent.rs        Built-in subagents, delegate_subagent, run_subagent, writer lease.
  storage/mod.rs       Where session files are; save/load/list.
  mcp/mod.rs           MCP config loading + tool adapter scaffold (transport not wired).
  tui/
    mod.rs             App state, event loop, handle_event, submit_input, cancel_run.
    ui.rs              Rendering: messages, subagent pane, input, status, help, permission.
    input.rs           Keyboard handling (Enter, Ctrl-C, scroll, history, permission y/a/n).
    commands.rs        Slash command handling.
docs/superpowers/specs/  Design specs (e.g. the Claude-like agent design).
```

## Execution flow

```
user ─▶ context ─▶ model ─▶ decision
                       ├─ final  → return answer
                       └─ tools  → execute / delegate → context → model → …
```

- `agent::run_agent` (loop_.rs) is the heart. It runs on a background Tokio task and
  communicates only through an `EventSink` (`UnboundedSender<AgentEvent>`).
- The TUI (`tui/mod.rs`) drains `AgentEvent`s between frames and turns them into
  conversation entries.
- The run works on a clone of the `Session`, which comes back through an `mpsc`
  channel and is stored with `SessionManager::replace_current`.

## TUI flow

1. `run()` loads config, builds the provider + registry, and enters `app_loop`.
2. Each frame draws, drains agent events, and reads keyboard input.
3. `submit_input` clones the current `Session`, spawns the agent task, and stores a
   `result_rx` to collect the updated session on completion.
4. Live answer text is appended to the entry at `answer_index`, which need not be the
   last one. Tool results find their entry by call ID (`open_calls`).
5. `/btw` runs `side_query::ask` on its own task. The answer is only shown; it never
   enters a session, and switching sessions drops it.

## Agent loop details

- **Streaming**: `StreamingAnswerExtractor` pulls the growing answer out of the
  model's JSON text protocol, so that it shows live.
- **Decision parsing** (`parse_decision`) is forgiving: strict JSON, fenced ```json,
  first `{...}` object, XML `<tool_call>`, loose JSON, and plain prose (final).
- **Batches**: a reply can have up to 8 calls and is one step. Neighboring read-only calls
  run in parallel, 4 at a time; all others run alone. If one of those fails or is denied,
  the rest is skipped. Each call gets one result, in call order.
- **Permissions**: `approval::decide` applies `confirmation_mode` (`manual`,
  `auto-safe`, `auto-all`) and the session's allow rules. If it says ask, the loop
  sends a `PermissionRequest`; the TUI queues them and answers `y` (once), `a` (for
  this session), or `n`. Headless mode never asks, whatever the mode.
- **Checkpoints**: the callers of `run_agent` wrap each turn in `begin_turn` /
  `end_turn`, which snapshot the workspace into `.codey/history/git`. File tools call
  `before_write` first, because snapshots skip ignored files. The user's own `.git`
  is never written to.
- **Subagents**: `delegate_subagent` calls `run_subagent`. Its events come wrapped in
  `AgentEvent::Subagent`, and its session is saved under `subagents/<parent id>/`. A
  `coder` works in a copy of the workspace that is merged when it succeeds; conflicting
  files are left alone and kept in the shadow repo. Others that can write hold the
  workspace's lease. At most 8 run at once, and they can't delegate.
- **Context**: before each request, `AutoCompactor` compacts the session if system
  prompt and messages reach `compact_percent` of `context_window`. A `Digest`
  replaces the old messages; only its summary is written by the model.
- **Limits**: a run has `MAX_ITERATIONS` steps; the last request asks for the answer. An
  empty model response is retried once.

## Config & secrets

- Config: `~/.config/codey/config.toml` (never commit secrets).
- `.env` (project or any parent dir) is mapped to `CODEY_*` env vars; explicit ones win.
- **Never hardcode API keys.**

## How to extend

- **Add a tool**: implement `tools::Tool` and register it in
  `builtin_registry()` (tools/mod.rs). If it writes files, call
  `checkpoint::before_write` first. Also add the name to `classify` in
  agent/approval.rs, or its calls are treated as network access.
- **Add a provider**: implement `provider::Provider` and add a branch in
  `create_provider`. Reuse `parse_decision` / `StreamingAnswerExtractor`.
- **Add a slash command**: add an arm in `tui/commands.rs::handle_command`. It is
  refused during a run unless it is also in `ALLOWED_WHILE_BUSY`.
- **Add a skill**: drop a `SKILL.md` (with optional YAML frontmatter) under
  `.codey/skills/<name>/` or `~/.config/codey/skills/<name>/`. `/<name> text` runs it.
  Unless it says `invoke-only: true`, words from its description load it too. The
  built-in `/review` and `/test-fix` are compiled in from `.codey/skills/`.
- **Add a subagent**: add a `SubagentDef` in `agent/subagent.rs::builtin_subagents`.
  Its tools decide how it works: only reading, in a copy, or with a shell.

## Invariants

- The TUI thread never performs model/tool work directly.
- The agent loop communicates only via `AgentEvent`.
- Sessions persist as JSON and are recoverable on restart.
- No database is used for local persistence.
- `cargo check` / `cargo test` / `cargo clippy` must stay clean.

## Testing

- Unit tests live next to the code they cover.
- Run `cargo test`, `cargo clippy --all-targets`, and a manual `codey "task"`.
- MCP transport is a scaffold: the tool adapter is wired, but connects to no server.
