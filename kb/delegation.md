# Delegation — Profiles, Agents, Subagents

**last_updated:** 2026-12-01
**confidence:** verified
**source_of_truth:** `src/config/resolve.rs`, `src/config/named.rs`, `src/selection.rs`, `src/pipeline/`, `src/state/pause.rs`

---

## Summary

A conversation runs exactly one resolved `(profile, agent)` pair. The pair is persisted on the conversation and locked after the first turn. An agent may declare subagents; if it does, the `delegate` tool is registered and can run one sub-agent to completion on a fresh context. Sub-agent turns are isolated from the orchestrator's wire context by a single lane filter. This file covers selection, the delegate contract, the isolation invariant, and pause/stop semantics across the boundary.

---

## One `(profile, agent)` per conversation

- The pair lives in `Selection` (profile, agent, subagent model overrides) and is persisted on the conversation
- Locked after the first turn (flipping `delegate` or the profile mid-conversation would desync the tool list from wire history)
- `/profile <name>` and `/agent <name>` are **first-turn only**; the name is the **rest of the line** (spaces work) and is case-sensitive
- `/new` keeps the current selection; a fresh session starts at the first profile's first agent
- `--profile <name>` pins a global profile: every conversation runs under it, `/profile` is refused, repo files are ignored

---

## `/cd` rebinding

`/cd <dir>` starts a fresh conversation bound for the target tree:
- If the target has repo profiles, you land on its first profile's first agent, unless you are already on one of them (kept, re-read)
- Without repo profiles, your profile is kept, or you get the first profile if it is not configured there
- The model follows the new agent; subagent model overrides reset when the agent changes
- An `ℹ Switched to …` line says so; the bind rolls back on failure

---

## Config shape and validation

An agent declares:
- `model:` — required alias (the **starting** model)
- `persona:` — optional; absent = built-in persona
- `prompt:` — optional → `# Instructions`
- `core_guidance: true|false` — default true
- `skills:`, `agents_md:`, `env:` — optional
- `subagents:` — optional ordered map; non-empty ⇒ `delegate` registered

Validation: names match `^[A-Za-z0-9_ .-]{1,64}$`; the subagent name `orchestrator` is reserved; `core_guidance: false` requires a persona; a subagent `persona` is an error; a subagent `prompt` is required; a subagent whose model alias equals the agent's inherits the orchestrator's effective model.

---

## The delegate tool

`delegate(role, task, parent_task_id)` runs one sub-agent to completion on a **fresh context** and returns one string:
- Exists iff the agent declares non-empty `subagents:` — never filterable, never nested
- Validates the parent todo id
- Builds a lean preamble (`role.prompt` + env block + filtered skills + background snapshot + optional `agents.md`)
- Builds the sub-agent with the same `ToolEnv` minus `delegate`
- Runs under `general.timeouts.delegate_secs` (default 7200s) with pause-aware time
- Sequential by construction; no parallel mode; a sub-agent has no memory of prior delegations
- On completion, the sub-agent's last ≤10 earlier assistant messages are saved to `<temp>/peakbot/delegate_{role}_{pid}_{counter}.txt`; a one-line pointer is appended to the result

---

## Effective subagent model

Override > inherited orchestrator model (when the alias equals the agent's) > configured subagent model. A subagent that inherits its agent's model follows `/model` switches; an explicit subagent model override is stored in `Selection.subagent_models`.

---

## Sub-agent tools and MCP caveat

Sub-agents get the same tools as the agent they belong to, **minus `delegate`**, including the profile's MCP tools through shared process-wide handles. Stateful MCP servers see the main agent's calls and every delegation on one connection; delegation is sequential, so the calls never interleave, but a server with per-connection session state does not get per-subagent isolation.

---

## The isolation invariant

Three views are pulled apart:
1. **Display transcript** — the agent's turns and every sub-agent's turns, tagged `MessageSource::SubAgent { role }` (rendered `🧩 <role>`)
2. **Agent wire context** — its own turns + each delegate ToolCall/result string; **never** sub-agent internals
3. **Sub-agent wire context** — role prompt + one task + its own tool round-trips; discarded after the call

The load-bearing guarantee: sub-agent turns are filtered out of the agent's wire history by a single lane filter in `get_agent_history` (`msg.source.is_orchestrator_lane()`). Regression test: `get_agent_history_excludes_sub_agent_lane_keeps_background`.

Orchestrator reply rows: each orchestrator response becomes at most one Agent row — the hook writes the row for a response that carried tool calls; the turn loop writes the final reply (a blank final writes nothing). The wire replays rows grouped by `response_id`. An empty final reply succeeds when the turn already has a prose row; otherwise it is re-requested once, then a `⚠` system row is shown.

---

## Pause and resume

- Cooperative gate, **sub-agent only**: the sub-agent finishes the step it is on, then parks before its next LLM call or tool dispatch
- Parked time never counts against `delegate_secs`
- Ollama sub-agents are hookless and not pausable
- `/pause`/`/resume` (or Ctrl+P in TUI) toggle it
- Stop aborts a paused sub-agent (the parked wait is part of the turn future)

---

## Stop across the boundary

Stop during a delegation aborts the **whole turn** — sub-agent and orchestrator unwind together, mid-tool: dropping the turn future unwinds the in-flight delegation and its sub-tool. The in-flight `delegate` call is persisted as `INTERRUPTED`, quoting the sub-agent's last message. Any tool call with no recorded result reaches the model as `INTERRUPTED` at the wire boundary (`sanitize_tool_pairs`).

---

## Retries

Transient wire errors in a sub-agent are retried in place and resume from the last completed step (the retry replays the failed request from the hook's history snapshot), so finished tool calls never re-run. Only consecutive failures without progress count toward `retry.max_retries`; a completed step resets the budget. The status line shows `<role>: retrying (n/max) in Xs — resuming from step K` while backing off.

---

## Known Behaviour / Constraints

- **Selection locks after the first turn:** `/profile` and `/agent` are refused thereafter; `/new` keeps the selection.
- **Sub-agents have fresh context:** everything a sub-agent needs must be in the `task`; no memory of prior delegations.
- **MCP is shared, not isolated:** sequential delegation means calls never interleave, but stateful servers see all lanes on one connection.
- **Pause is cooperative:** a sub-agent finishes the current step before parking; Ollama sub-agents are not pausable.

---

## Open Questions

- ❓ **OI-06 — Does PR #354 (file sandbox v1) change the "no sandbox" statement for sub-agents?** — Sub-agents currently share the parent's host filesystem access; a profile-aware write policy would change that. → `project/open-issues.md#oi-06`

---

## Reference Docs

- `src/config/resolve.rs` — profile/agent/subagent resolution, inheritance
- `src/config/named.rs` — name validation
- `src/selection.rs` — `/profile`/`/agent` command semantics
- `src/pipeline/delegate_tool.rs` — delegate tool, preamble, loop
- `src/pipeline/handoff.rs` — `INTERRUPTED` handoff summary
- `src/pipeline/sub_agent_messages.rs` — ≤10 message save
- `src/state/pause.rs` — `PauseGate`
- `src/ui/app_state.rs:1062+` — `MessageSource`, `is_orchestrator_lane`
- `src/state/state_manager.rs:2752` — `get_agent_history`
- `tests/scenarios/pipeline_tests.rs`, `tests/scenarios/cross_agent_bg_visibility_tests.rs`
- `examples/agent-team/`, `examples/agent-dev-team/`

---

## Changelog

- 2026-12-01: Initial creation, verified at `019720f5aee8f8d26b64640b2241714d5d4f4d00` — selection, config shape, delegate contract, model inheritance, isolation invariant, pause/stop, retries.
