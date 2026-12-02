# State and Persistence

**last_updated:** 2026-12-01
**confidence:** verified
**source_of_truth:** `src/state/state_manager.rs`, `src/storage/file_storage.rs`, `src/conversation.rs`, `src/ui/web/registry.rs`

---

## Summary

`StateManager` is the single source of truth for chat, todos, session stats, context usage, UI preferences, pause state, and the open-turn source. It broadcasts state changes to subscribers through a bounded channel (capacity 64). Persistence is turn-boundary snapshots via the single primitive `flush_conversation(skip_if_empty)`, not a save on every event. This file documents the persistence boundary table (what triggers a save and when), durability semantics, on-disk format, sticky web sessions, and reaping.

---

## The persistence boundary table

| Event | Save? | Behavior |
|---|---|---|
| Opening user message | Yes | `persist_opening_user_turn` → `flush_conversation(false)`; stamps a provisional title so the chat appears in the list |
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

- `skip_if_empty=true` (lifecycle boundaries): a chat with no non-System messages is not saved
- `skip_if_empty=false` (explicit saves): saves regardless of content
- System-only chats count as empty (skip)
- There is **no** dirty flag, timer, debounce clock, async writer, or append log

---

## Durability semantics (be precise)

- It is a **snapshot at an instant**, not a barrier on the event channel: rows the async event pump appends *after* `end_turn`'s snapshot land at the **next** boundary (`late_rows_persist_at_next_boundary` test)
- Retry is possible only while the live rows survive: a later boundary snapshots the whole current state again, so a turn-boundary failure can be made good by the next one
- Clear/swap/teardown boundaries are **last-chance** writes — after the clear or swap the outgoing rows are gone, so a failure there is unrecoverable
- A hard kill loses everything since the last successful snapshot; a clean quit persists the in-flight turn at teardown (`release-notes/current.md`)
- Failure reporting: `⚠ Failed to save …` system row, retry at next boundary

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

- **Snapshot, not barrier:** late event-pump rows land at the next boundary; a hard kill loses since the last successful snapshot.
- **No event-by-event writes:** `persist_current` is not current; one coalesced write per turn boundary.
- **Delete does not pre-flush:** the caller is discarding the conversation, so pending rows die with it.
- **`auto_save: false` disables storage entirely:** no conversation files are written.
- **Same-id `/load` refusal:** a failed flush keeps the live rows and reports the error instead of "Loaded".

---

## Reference Docs

- `src/state/state_manager.rs` — `StateManager`, `flush_conversation`, `save_conversation`, `reset_conversation_state`, `delete_conversation`, `load_conversation`, `begin_turn`, `end_turn`
- `src/storage/file_storage.rs` — file I/O, tmp+rename
- `src/conversation.rs` — on-disk schema, `history_epoch`
- `src/ui/web/registry.rs` — sticky session registry, reaping
- `tests/turn_boundary_persistence.rs` — 22 boundary tests
- `tests/scenarios/persistence_tests.rs`
- `docs/memory-optimization-tracker.md` — design history (T12–T16 superseded)

---

## Changelog

- 2026-12-01: Initial creation, verified at `019720f5aee8f8d26b64640b2241714d5d4f4d00` — persistence boundary table, `flush_conversation`, durability, on-disk format, `/load` preflight, sticky sessions, reaping.
