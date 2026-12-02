# Tool Catalog and Gates

**last_updated:** 2026-12-01
**confidence:** verified
**source_of_truth:** `src/tools/`, `src/providers/mod.rs`, `src/bg_processes.rs`, `src/line_buffer.rs`

---

## Summary

PeakBot has 18 host built-ins and 11 Local built-ins (exact lists are pinned in tests). `add_builtin_tools` in `src/providers/mod.rs` is the single registration seam: it builds every built-in in order, wraps each in `PurposeGate` then `TimeBudget`, and applies the profile's `tools:` filter. `delegate` is appended after built-ins, only when the agent has subagents. Sub-agents get the same tool set minus `delegate`. MCP tools are appended separately.

---

## The built-in tool lists

**Host edition (18):** `bash`, `bash_bg`, `doc_index`, `doc_search`, `fetch_page`, `fetch_url`, `file_create`, `file_insert`, `file_read`, `file_str_replace`, `list_directory`, `pdf_read`, `powershell`, `powershell_bg`, `think`, `todo`, `view_image`, `web_search`.

**Local edition (11):** `fetch_page`, `fetch_url`, `think`, `todo`, `web_search`, `file_create`, `file_str_replace`, `file_insert`, `file_read`, `pdf_read`, `list_directory`.

Exactly **one shell + bg tool pair** is registered per detected shell: Bash hosts get `bash` + `bash_bg`; PowerShell hosts get `powershell` + `powershell_bg`. They are never both registered. The wire name is per-shell (`ShellKind::bg_tool_name`). `tools:` filter names are per-shell — `disabled: [bash_bg]` does not disable `powershell_bg`.

---

## Registration pipeline (`add_builtin_tools`)

Order in `src/providers/mod.rs:527-657`:
1. Six file tools: `file_create`, `file_str_replace`, `file_insert`, `file_read`, `pdf_read`, `list_directory`
2. Fetch: `fetch_url`, `fetch_page`
3. `todo`, `think`
4. Detected shell's bg + shell tool (or neither if no shell detected)
5. `web_search` iff `general.search` is set
6. `doc_index`, `doc_search` iff the profile has a `vector_db:`
7. `view_image` iff the caller's model has vision support
8. Profile `tools:` filter applied (NameFilter: `enabled`, `only`, `disabled`)
9. `delegate` appended iff non-empty `subagents:` (never filterable)
10. MCP tools appended via `prepare_mcp_tools`

The names come from `builtin_tool_names(env, shell, view_image)` — the single source of truth shared by the real build and pure name projections.

---

## PurposeGate

Every tool (built-in and MCP) is wrapped in `PurposeGate`:
- Schema injection: adds a required `purpose` string property ("One-line statement of what this call is for.")
- Stripped before the inner call (synthetic field; strict MCP servers may reject unknown params)
- Soft nudge, never a hard error: missing/blank `purpose` never blocks; a one-line reminder is appended to the result
- A tool's own `purpose` wins: if the inner tool already declares it, the gate does nothing

Two ungated exceptions: `think` (its `thought` IS the payload) and `todo` (task text already carries the plan).

---

## TimeBudget

Every tool is wrapped in `TimeBudget`: wall-clock ceiling + panic boundary.

| Tool | Budget | Notes |
|---|---|---|
| Most tools | `tool_secs` (default 1800) | Returns `⏱ TIMEOUT: …` as a normal tool result |
| `bash`/`powershell` | `max(tool_secs, 7500)` | Above their own 7200s clamp so their message wins |
| `delegate` | `delegate_secs + 300` | Above the loop's own budget for the handoff |
| Panic in tool | Caught | Returned as `💥 PANIC: …` — turn continues |

`delegate` has pause-aware time: parked time (sub-agent paused) is excluded from the budget.

---

## Per-tool contracts

| Tool | File | Contract |
|---|---|---|
| `bash`/`powershell` | `bash.rs`/`powershell.rs` | Shell execution with timeout (30s default, 7200s max); output truncated to last ~50k, full saved under `<temp>/peakbot/` |
| `bash_bg`/`powershell_bg` | `shell_bg.rs` | Long-running PTY processes (start/stop/list/send_line); synthetic `[bg output]` turns; per-process cooldown |
| `file_create` | `file_edit/` | Create new file; fails if exists; auto-creates parent dirs |
| `file_str_replace` | `file_edit/` | Replace exact text; whitespace-flexible fallback; ambiguous matches refused unless `replace_all` |
| `file_insert` | `file_edit/` | Insert at line (0 = beginning) |
| `file_read` | `file_read.rs` | Read with optional line ranges |
| `pdf_read` | `pdf_read.rs` | PDF → text/markdown (`pdf_oxide`), page ranges, 50k char cap |
| `list_directory` | `list_directory.rs` | Listing with optional recursion (max depth 3) |
| `fetch_url` | `fetch_url.rs` | HTTP GET (POST only with `allow_post`), raw body; 20 headers, 50k cap, 30s timeout, no retries |
| `fetch_page` | `fetch_page.rs` | Fetch web page → clean Markdown; 3 retries, 403 browser-UA retry, 35s timeout, 50k cap |
| `web_search` | `search.rs` | SearXNG-based search; needs `general.search:` config; 20 results, 50k cap |
| `think` | `think.rs` | Reasoning scratchpad |
| `todo` | `todo.rs` | Todo list management |
| `doc_index`/`doc_search` | `doc_index.rs`/`doc_search.rs` | Semantic vector store; registered only when profile has `vector_db:` |
| `view_image` | `view_image.rs` | Load local image into vision context; Anthropic transport only; 5 MiB base64 cap |
| `delegate` | `pipeline/delegate_tool.rs` | Run one sub-agent to completion; sequential; never nested |

---

## Output truncation

Built-in tools truncate at 50k characters for the model-facing result, save the full output under `<temp>/peakbot/` and report the path. Line-based tail default is 100 lines (`bash`). The background-process capture ring defaults to 200 lines per process (`capture_output_lines: 0` disables capture).

---

## Workspace confinement (Local edition)

Host builds use `Workspace::Open(session_cwd)` (no checks). Local builds use `Workspace::Confined(sm)` with these rules:
- Read boundary: `<uploads>/<convo>/` (can read attachments anywhere in the conversation folder)
- Write boundary: `<uploads>/<convo>/work/` (can only write under `work/`)
- Relative paths join onto `work/`
- Paths are canonicalized; `..` past the last existing component is rejected
- Component-by-component comparison (not prefix)
- Refusal messages are model-facing and exact

---

## Background processes

- Spawned via `portable-pty` under the detected shell
- Per-process ring buffer (default capture 200 lines); `capture_output_lines: 0` disables capture
- Per-process `cooldown_secs` (default 60) paces output injection; `cooldown_secs: 0` = real-time
- Process exits always bypass the cooldown
- `/new`, `/model`, `/cd`, `/load` kill all bg processes; the registry is in-memory only
- `MessageSource::Background { proc_ids }` tags the synthetic user message

---

## Sub-agent tool set

Sub-agents get the same tools as their parent agent, **minus `delegate`** (no nested delegation) — including the profile's MCP tools through shared process-wide handles. Fresh todo list; isolated bash env (`env:` never leaks). No sandbox — a sub-agent can write and run bash.

---

## Tool errors

Tool errors are returned to the model as tool results (the model self-corrects). Unknown tool calls are handled by `sanitize_tool_pairs` (answered as `INTERRUPTED`). A tool's own `purpose` field wins; the PurposeGate does not inject a second one.

---

## Known Behaviour / Constraints

- **Every tool is gated and budgeted:** `PurposeGate` then `TimeBudget`; only `think` and `todo` skip the gate.
- **Shell pair is per-shell:** `disabled: [bash_bg]` does not disable `powershell_bg`; the two are separate wire names.
- **`delegate` is not filterable:** naming it in `tools:` is a config error.
- **Targets are in-memory only:** background processes do not survive a restart or a session verb.

---

## Open Questions

- ❓ **OI-06 — Does PR #354 (file sandbox v1) change the "no sandbox" claim for host tools?** — Until it merges, host file tools operate on the real filesystem; the only confinement is `Workspace::Confined` in the Local edition. → `project/open-issues.md#oi-06`

---

## Reference Docs

- `src/providers/mod.rs:527-657` — `add_builtin_tools` registration pipeline
- `src/tools/env.rs` — `builtin_tool_names`, `delegate_enabled`
- `src/tools/purpose_gate.rs` — PurposeGate wrapping
- `src/tools/time_budget.rs` — TimeBudget wrapping, `budget_for`, `SHELL_FLOOR`, `SALVAGE_MARGIN`
- `src/tools/workspace.rs` — `Workspace::Open` vs `Workspace::Confined`
- `src/bg_processes.rs` — bg process registry
- `src/line_buffer.rs` — PTY output ring buffer
- `src/config/mod.rs` — `BUILTIN_TOOL_NAMES` constants
- `tests/scenarios/pipeline_tests.rs` — delegation isolation
- `tests/scenarios/cross_agent_bg_visibility_tests.rs` — bg visibility across agents

---

## Changelog

- 2026-12-01: Initial creation, verified at `019720f5aee8f8d26b64640b2241714d5d4f4d00` — host 18 / Local 11 lists, registration pipeline, PurposeGate, TimeBudget, per-tool contracts, workspace confinement, bg processes.