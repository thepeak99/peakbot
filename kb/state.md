# State and Persistence

**last_updated:** 2026-12-07
**confidence:** verified
**source_of_truth:** `src/state/state_manager.rs`, `src/storage/file_storage.rs`, `src/conversation.rs`, `src/ui/web/registry.rs`

---

## Summary

`StateManager` is the single source of truth for chat, todos, session stats, context usage, UI preferences, pause state, and the open-turn source. It broadcasts state changes to subscribers through a bounded channel (capacity 64). Persistence is turn-boundary full snapshots via the single primitive `flush_conversation(skip_if_empty)`, plus immediate per-row checkpoints for orchestrator ToolCall and ToolResult rows — sub-agent and prose rows trigger no save of their own, so there is no save on every event. This file documents the persistence boundary table (what triggers a save and when), durability semantics, on-disk format, sticky web sessions, and reaping.

---

## The persistence boundary table

| Event | Save? | Behavior |
|---|---|---|
| Opening user message | Yes | `persist_opening_user_turn` → `flush_conversation(false)`; stamps a provisional title so the chat appears in the list |
| Orchestrator ToolCall / ToolResult row | Yes (checkpoint) | `add_tool_call` / `add_tool_result` → `flush_conversation(true)` (skip_if_empty) — a full snapshot the moment the async pump records the row; best-effort, failure logs only, next boundary retries the full snapshot |
| Sub-agent row (call, result or prose) | No | Never triggers a save; appears in the next full snapshot — `end_turn`, a later orchestrator checkpoint, or an explicit save |
| Explicit `/save` | Yes | `save_conversation()` = `flush_conversation(false)` |
| `end_turn(outcome)` | Yes (if turn open) | `flush_conversation(true)` after `open_turn.take()`, before `set_running(false)` and the `TurnEnd` event. If no turn was open, no flush. |
| Compaction | Yes | `flush_conversation(false)` immediately after applying compaction (an explicit lifecycle save, not waiting for a boundary) |
| Title upgrade / rename | Yes | `save_conversation()`; rename reports a save failure as a warning, never "Failed to rename" |
| `/new`, `/model`, `/cd` | Yes (last-chance) | `reset_conversation_state()` → `flush_conversation(true)` **before** `clear_chat`, then reports failure after the clear so the warning survives |
| `/load` | Target read first | `load_conversation(id)` reads target, flushes outgoing conversation; a same-id load whose flush fails is refused (error returned, live rows kept); a cross-id load reports the failure after the swap (last-chance) |
| Controlled teardown | Conditional | Flushes iff `repaired || is_running()`; an idle teardown writes nothing |
| Background synthetic turn | Yes | `begin_turn(Background)` … `end_turn(result)` — same boundary as a user turn; persists `MessageSource::Background` rows |
| Delete | No | The caller is discarding the conversation; pending rows die with it |

**The key invariant:** `flush_conversation(skip_if_empty)` decides emptiness from the **live chat before projecting** (so a skipped boundary mutates nothing). It then calls `sync_to_conversation()` (projects chat + stats + todos), takes the `current_conversation` lock, and calls `storage.save`. Errors are returned, not swallowed — boundary callers log and surface a `⚠ Failed to save …` system row.

---

## `flush_conversation` details

```rust
pub(crate) fn flush_conversation(&self, skip_if_empty: bool) -> anyhow::Result<()>
```

- `skip_if_empty=true` (lifecycle boundaries and orchestrator tool checkpoints): a chat with no non-System messages is not saved
- `skip_if_empty=false` (explicit saves): saves regardless of content
- A single `persist` mutex serialises every save path — checkpoint flushes and the `/load` swap region — so concurrent flushes and swaps cannot deadlock, race temp+rename writes, or project one conversation's rows into another's file (watchdog: `tests/orchestrator_checkpoints.rs`)
- System-only chats count as empty (skip)
- There is **no** dirty flag, timer, debounce clock, async writer, or append log

---

## Durability semantics (be precise)

- The `end_turn` save is still a **snapshot at an instant**, not a barrier on the event channel: rows the async pump appends *after* it land at the **next** boundary — except rows on the orchestrator ToolCall/ToolResult lane, which checkpoint immediately on arrival and do not wait for the boundary (`late_orchestrator_tool_result_checkpoints_immediately` test)
- Retry is possible only while the live rows survive: a later boundary snapshots the whole current state again, so a failed save — boundary or checkpoint — can be made good by the next one
- Clear/swap/teardown boundaries are **last-chance** writes — after the clear or swap the outgoing rows are gone, so a failure there is unrecoverable
- A hard kill loses only the rows since the last successful snapshot that were never checkpointed (prose, user, system and sub-agent rows); orchestrator tool rows checkpoint as they arrive, so a mid-turn kill loses no tool call or result. A clean quit persists the in-flight turn at teardown (`release-notes/current.md`)
- Failure reporting: boundary save failures surface a `⚠ Failed to save …` system row; checkpoint failures log only. Either way the next boundary retries the full snapshot while the live rows survive

---

## On-disk conversation format

- One `<uuid>.json` file per conversation in `<storage_dir>/conversations/`
- An `index.json` summary cache is derived and rebuilt on drift
- Saves write a `.tmp.<uuid>.json` then atomically rename
- Schema fields: id, name/title, model, provider_name, history_epoch, messages, metadata (tokens/cost/lanes/todo/cwd/selection), timestamps
- `history_epoch` is a fresh random 53-bit value, bumped on compaction/history replacement/clear, capped at JS-safe `2^53-1`

Storage dir defaults to `<data_local>/peakbot/conversations`. `general.conversation.auto_save: false` means no storage at all.

---

## `/load` preflight

`/load` pre-flights the saved wire id `(provider_name, model)` before any teardown, refusing an unavailable model. This ensures the current conversation survives a rejected load with no partial-state teardown. Pre-v5 files (which never wrote `provider_name`) return `("", model)`; the wire-id lookup tolerates this.

---

## Sticky web sessions and reaping

- A conversation is addressed as `?convo=<uuid>`; the first `attach` binds the socket, the server replies `attached {convo}` so the client can write the id into the URL
- The session is bound to the conversation, **not** the socket: reconnects and multiple tabs share it; the session survives socket loss
- The registry: `attach(want)` shares a live session on that conversation, resumes a persisted one, or mints fresh; `detach` decrements; `kill` is refused while `is_running()`
- Reaper: removes only fully quiescent sessions — no sockets AND agent idle AND no live background children — that have been idle for `session_ttl_secs` (default 600). Reaper tick: `reaper_tick_secs` (default 60). A running agent or live bg child never expires, even with no sockets.

---

## Known Behaviour / Constraints

- **Snapshot, not barrier:** late event-pump rows that are not orchestrator tool rows land at the next boundary; a hard kill loses only the non-checkpointed rows since the last successful snapshot.
- **Checkpointed tool rows, not one coalesced write per turn:** orchestrator ToolCall and ToolResult rows each trigger a `flush_conversation(true)` (skip_if_empty) snapshot on arrival — a tool-heavy turn writes one snapshot per tool row plus the boundary; sub-agent and prose rows trigger no save of their own.
- **Delete does not pre-flush:** the caller is discarding the conversation, so pending rows die with it.
- **`auto_save: false` disables storage entirely:** no conversation files are written.
- **Same-id `/load` refusal:** a failed flush keeps the live rows and reports the error instead of "Loaded".

---

## Reference Docs

- `src/state/state_manager.rs` — `StateManager`, `flush_conversation`, `save_conversation`, `reset_conversation_state`, `delete_conversation`, `load_conversation`, `begin_turn`, `end_turn`
- `src/storage/file_storage.rs` — file I/O, tmp+rename
- `src/conversation.rs` — on-disk schema, `history_epoch`
- `src/ui/web/registry.rs` — sticky session registry, reaping
- `tests/turn_boundary_persistence.rs` — 21 boundary tests
- `tests/orchestrator_checkpoints.rs` — orchestrator tool-checkpoint contract plus the load/swap serialization watchdog (15 tests)
- `tests/scenarios/persistence_tests.rs`
- `docs/memory-optimization-tracker.md` — design history (T12–T16 superseded)

---

## Changelog

- 2026-12-01: Initial creation, verified at `019720f5aee8f8d26b64640b2241714d5d4f4d00` — persistence boundary table, `flush_conversation`, durability, on-disk format, `/load` preflight, sticky sessions, reaping.
- 2026-12-07: Orchestrator tool checkpoints — `add_tool_call` / `add_tool_result` on the orchestrator lane call `flush_conversation(true)` (skip_if_empty) when the row arrives; sub-agent rows never trigger a save but appear in later full snapshots; a `persist` mutex serialises checkpoints with the load/swap region (deadlock watchdog). Boundary table, `flush_conversation` details, durability and known behaviour updated to match.
