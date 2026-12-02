# Runtime — One Turn, End to End

**last_updated:** 2026-12-01
**confidence:** verified
**source_of_truth:** `src/lib.rs` (`process_message_internal`, `run_loop`), `src/hooks/`, `src/context_manager.rs`, `src/state/state_manager.rs`, `src/notify.rs`, `src/system_prompt_*.txt`

---

## Summary

This file documents the behavioral spine: what happens from `UiAction::SendMessage` to `TurnEnd`, why a turn stops or continues, what the model sees, and how sub-agents fit in. A turn is the unit of work that the agent loop processes; it may span multiple LLM calls (Rig's own loop), each carrying tool calls and tool results. The turn ends when the agent produces a final reply, is stopped, compacts, or errors out.

---

## The agent loop (`run_loop`)

`run_loop` receives `UiAction`s from the frontend and queues them to the agent loop task. Key actions: `SendMessage`, `Stop`, `SwitchModel`, `SwitchCwd`, `SelectProfile/Agent`, `Pause/Resume`.

The agent loop runs inside `process_message_internal` for each user message. This is the main agent's turn. A `delegate` tool call spawns a sub-agent that runs its own agent loop (the same `create_provider` + `prompt_with_history` machinery) on a fresh context.

---

## `process_message_internal` — the turn sequence

For a main agent (non-delegation), the sequence is:

1. `begin_turn(source)` records the source (`User` or `Background`) and sets `is_running`
2. Turn-start vector reconcile (repo-anchored store only, non-blocking)
3. Per-turn cancellation token from `StateManager` (`CancellationToken`)
4. Loop: derive history (or one-shot post-compaction override), call `agent.prompt_with_history(prompt, history)` under `tokio::select!` biased with the cancel arm
5. `Ok(response)`: add the final assistant row; if `turn_has_reply()` (prose row present) → return `TurnOutcome::Ok`
6. Empty final reply: nudge once with a wire-only nudge (not shown in transcript); if still empty, add `⚠` system row and return `Ok`
7. `PromptCancelled("compact")`: run `force_compact()`, add system row, rebuild resumption prompt/history, continue
8. `PromptCancelled("stop")`: return `TurnOutcome::Stopped`
9. Transient error: backoff and retry in place (progress resets the budget)
10. Non-transient error: system row, return `TurnOutcome::Error`
11. `end_turn(outcome)` — the persistence and notification boundary

---

## `end_turn` — the exact order at HEAD

The order is load-bearing and verified at `src/state/state_manager.rs:1239-1273`:

1. `open_turn.take()` — if no turn was open, just `set_running(false)` and return (no flush, no event)
2. `flush_conversation(true)` — project live chat into the conversation, save to disk. Failure surfaces a `⚠ Failed to save` system row; the save attempt is made once per turn, not per event
3. `set_running(false)` — state first, so a consumer that reads state after receiving the event sees the turn as ended
4. One `TurnEnd` event published via the turn-end broadcast channel

**Non-streaming completions.** Rig's `agent.prompt` is non-streaming. The model generates the entire response, including tool calls, before PeakBot receives it. This means `general.http.read_timeout_secs` (default 1800) acts as a ceiling on a single generation, not on total turn duration.

---

## Hooks and event channels

`SessionHook` (implements Rig's `PromptHook`) runs before and after every LLM call. It:
- Checks the compaction gate before the wire request (`needs_compaction()` via `StateManager`)
- Parks on the sub-agent pause gate (sub-agents only)
- Checks for stop before the wire request
- Emits `AgentEvent`s (`CompletionRequest`, `CompletionResponse`, `ToolCall`, `ToolResult`) tagged with `MessageSource` (the lane)
- Tracks tokens and cost (OpenRouter models only)

Events flow: `SessionHook` → async channel → `AgentRunner` → `CostTracker` (session stats visible via `/stats`).

---

## Lanes and `MessageSource`

`MessageSource` has three variants:
- `Human` — a real user message or an explicit slash command
- `Background { proc_ids }` — a `[bg output]` synthetic user message (drained from background process output)
- `SubAgent { role }` — a sub-agent's internal turn

The load-bearing isolation predicate is `is_orchestrator_lane()`: true for everything except `SubAgent`. `get_agent_history` filters every row through this, so sub-agent turns never leak into the orchestrator model's context. Background messages count as orchestrator input.

At the wire boundary, `sanitize_tool_pairs` answers any orphan `ToolCall` with `INTERRUPTED` and drops stray `ToolResult` rows.

---

## Context compaction

Config: `general.context` (threshold default 0.8, keep_recent default 5, enabled default true, optional `compaction_model` alias).

- `needs_compaction()` returns false when disabled or `uncompacted_count <= keep_recent`; otherwise uses the last reported input tokens, or a message-count fallback before any token data exists
- Threshold in tokens = `context_size * threshold`
- `auto_detect_context_size` maps model names: Claude 3.x → 200k, GPT-4o/4-turbo → 128k, Gemini-1.5/2.0 → 1M+, else 128k (DEFAULT_CONTEXT_SIZE)
- Compaction is planned (`CompactionPlan`) then executed by `StateManager::apply_compaction`
- The summary is produced by a **tool-free** model call
- The compaction generation stamp (`history_epoch`) prevents stale token readings from moving the context meter

---

## Stop is two-press

First press = graceful stop (finish in-flight tool call, then end turn). Second press = immediate stop (drop the turn's future, killing the wire request, tool call, sub-agent, and foreground PTY child). Background processes are deliberately spared by both presses.

---

## Pause is cooperative and sub-agent-only

`PauseGate::checkpoint` parks only at sub-agent hook boundaries (before the next LLM call or tool dispatch). Parked time is excluded from the delegate deadline. Stop cancels a parked wait. Ollama sub-agents are hookless and not pausable.

---

## Prompt recipes

`build_agent_prompt` composes the main agent's prompt in order:
1. Static head (built-in persona + core tool guidance, or a configured `persona` + core, or `persona` alone under `core_guidance: false`)
2. Memory section (if `profile.memory.enabled` AND `file_create` is registered)
3. Filtered skills (agent's `skills:` filter)
4. Env block (cwd, live time, version, OS, shell)
5. `agents.md` content (if `agents_md:` is true, default for agents, false for sub-agents)
6. `# Instructions` from the agent's `prompt:`

A sub-agent's preamble (`build_sub_agent_preamble`) is deliberately lean: `role.prompt` + env block + filtered skills + a background-process snapshot (only if running) + optional `agents.md`. No persona, core guidance, or memory.

There is **no orchestrator special case**: an agent with subagents still gets the built-in persona.

---

## Turn-end feed (SSE)

`GET /api/notify/stream` is a token-gated SSE stream with one `data:` JSON frame per finished agent turn in **any** conversation this server owns:

```json
{"type":"turn_end","convo":"<uuid>","title":"<string>|null","outcome":"ok"|"error"|"stopped","source":"user"|"background","ts":<unix ms>}
```

No message content. Slash commands emit nothing. Relay remote-profile conversations are reported by their own server. The stream is not a session socket (never attaches, creates, or keeps alive a session). Slow readers drop events; there is no replay.

---

## Background synthetic turns

Background process output is coalesced per-process (default cooldown 60s). Between turns, `StateManager::drain_bg_output_into_synthetic_turn` builds a `[bg output]` block per eligible buffer and runs an agent turn over it, persisted with `MessageSource::Background { proc_ids }`. Process exits always bypass the cooldown. A real user message resets all cooldowns.

---

## Known Behaviour / Constraints

- **Empty final reply:** if the agent returns no prose and no tool calls, the loop nudges once (wire-only). If still empty, a system row is shown and the turn ends with `Ok`. This is by design to avoid infinite loops.
- **Max turns:** `general.agent_max_turns` (default 50) is passed to every provider builder. Exceeded → printed as an error.
- **Compaction preserves last N messages:** default 5, regardless of lane.
- **History strip:** `get_agent_history` strips a *trailing* user message (supplied separately as the prompt), then sanitizes tool pairs.

---

## Reference Docs

- `src/lib.rs:2886+` — `process_message_internal`
- `src/lib.rs:1206` — `run_loop`
- `src/state/state_manager.rs:1239+` — `end_turn`
- `src/hooks/session_hook.rs` — `SessionHook`
- `src/hooks/events.rs` — `AgentEvent` types
- `src/context_manager.rs` — compaction logic and window table
- `src/notify.rs` — `TurnEnd`, `TurnSource`, `TurnOutcome`
- `src/ui/app_state.rs:1062+` — `MessageSource`
- `src/state/state_manager.rs:2752` — `get_agent_history`, lane filter
- `src/tool_use_validator.rs` — `sanitize_tool_pairs`
- `src/system_prompt_*.txt` — built-in persona and core guidance
- `src/bg_processes.rs` — background process management
- Tests: `tests/scenarios/compaction_tests.rs`, `tests/scenarios/context_tests.rs`, `tests/scenarios/stop_tests.rs`, `tests/agent_prompt_tests.rs`, `tests/prompt_persona_tests.rs`, `tests/persona_round_trip_tests.rs`

---

## Changelog

- 2026-12-01: Initial creation, verified at `019720f5aee8f8d26b64640b2241714d5d4f4d00` — turn loop, exact `end_turn` order, hooks, lanes, compaction, prompts, stop/pause, feed, background turns.
