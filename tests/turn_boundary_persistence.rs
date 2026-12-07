//! Turn-boundary persistence tests for issue #249.
//!
//! These tests capture the approved design: keep the existing atomic full-JSON
//! FileStorage snapshots; exactly one immediate save on the conversation's
//! first user message (stamping the provisional title); on the orchestrator
//! lane exactly one checkpoint per tool call and per tool result (sub-agent
//! rows never checkpoint); prose/user/system rows add no saves; one flush at
//! each turn boundary (`end_turn`) and each lifecycle boundary (every
//! reset/swap verb through `reset_conversation_state`, `/load`, compaction,
//! teardown). Failure recovery: a failed save leaves memory intact and warns;
//! a later boundary retries the full snapshot only while the live rows
//! survive — clear, swap and teardown boundaries are last-chance writes.
//!
//! A "real turn" is opened with `begin_turn`; `end_turn` with no open turn is a
//! command backstop and must not write (see `no_open_turn_end_turn_saves_zero`).
//!
//! These tests use CountingStorage and CountingFailingStorage (defined below)
//! to instrument save frequency. They are written against the public
//! StateManager and ConversationStorage APIs.

#![cfg(test)]

use peakbot::storage::InMemoryStorage;
use peakbot::{ConversationStorage, StateManager};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use uuid::Uuid;

// ─── Test-only storage instrumentation ─────────────────────────────────────────

/// Storage that wraps InMemoryStorage and counts save calls.
struct CountingStorage {
    inner: Arc<InMemoryStorage>,
    save_count: AtomicU64,
}

impl CountingStorage {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(InMemoryStorage::new()),
            save_count: AtomicU64::new(0),
        })
    }

    fn save_count(&self) -> u64 {
        self.save_count.load(Ordering::SeqCst)
    }

    fn reset_count(&self) {
        self.save_count.store(0, Ordering::SeqCst);
    }
}

impl ConversationStorage for CountingStorage {
    fn save(&self, conversation: &peakbot::Conversation) -> anyhow::Result<()> {
        self.save_count.fetch_add(1, Ordering::SeqCst);
        self.inner.save(conversation)
    }

    fn load(&self, id: Uuid) -> anyhow::Result<peakbot::Conversation> {
        self.inner.load(id)
    }

    fn list(&self) -> anyhow::Result<Vec<peakbot::ConversationSummary>> {
        self.inner.list()
    }

    fn delete(&self, id: Uuid) -> anyhow::Result<()> {
        self.inner.delete(id)
    }

    fn exists(&self, id: Uuid) -> bool {
        self.inner.exists(id)
    }
}

/// Storage that fails the first N saves, then succeeds. `save_count` counts
/// every save call; `fail_count` counts only the calls that actually failed.
struct CountingFailingStorage {
    inner: Arc<InMemoryStorage>,
    save_count: AtomicU64,
    fail_count: AtomicU64,
    fail_times: u64,
}

impl CountingFailingStorage {
    fn new(fail_times: u64) -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(InMemoryStorage::new()),
            save_count: AtomicU64::new(0),
            fail_count: AtomicU64::new(0),
            fail_times,
        })
    }

    fn save_count(&self) -> u64 {
        self.save_count.load(Ordering::SeqCst)
    }

    fn fail_count(&self) -> u64 {
        self.fail_count.load(Ordering::SeqCst)
    }
}

impl ConversationStorage for CountingFailingStorage {
    fn save(&self, conversation: &peakbot::Conversation) -> anyhow::Result<()> {
        self.save_count.fetch_add(1, Ordering::SeqCst);
        let failures = self.fail_count.load(Ordering::SeqCst);
        if failures < self.fail_times {
            self.fail_count.fetch_add(1, Ordering::SeqCst);
            Err(anyhow::anyhow!(
                "simulated save failure (attempt {failures})"
            ))
        } else {
            self.inner.save(conversation)
        }
    }

    fn load(&self, id: Uuid) -> anyhow::Result<peakbot::Conversation> {
        self.inner.load(id)
    }

    fn list(&self) -> anyhow::Result<Vec<peakbot::ConversationSummary>> {
        self.inner.list()
    }

    fn delete(&self, id: Uuid) -> anyhow::Result<()> {
        self.inner.delete(id)
    }

    fn exists(&self, id: Uuid) -> bool {
        self.inner.exists(id)
    }
}

/// Storage whose saves succeed until `fail_saves()` is called, so a test can
/// set up a healthy conversation and then fail exactly one boundary write.
struct ToggleFailingStorage {
    inner: Arc<InMemoryStorage>,
    fail: std::sync::atomic::AtomicBool,
}

impl ToggleFailingStorage {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(InMemoryStorage::new()),
            fail: std::sync::atomic::AtomicBool::new(false),
        })
    }

    fn fail_saves(&self) {
        self.fail.store(true, Ordering::SeqCst);
    }
}

impl ConversationStorage for ToggleFailingStorage {
    fn save(&self, conversation: &peakbot::Conversation) -> anyhow::Result<()> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(anyhow::anyhow!("simulated save failure"));
        }
        self.inner.save(conversation)
    }

    fn load(&self, id: Uuid) -> anyhow::Result<peakbot::Conversation> {
        self.inner.load(id)
    }

    fn list(&self) -> anyhow::Result<Vec<peakbot::ConversationSummary>> {
        self.inner.list()
    }

    fn delete(&self, id: Uuid) -> anyhow::Result<()> {
        self.inner.delete(id)
    }

    fn exists(&self, id: Uuid) -> bool {
        self.inner.exists(id)
    }
}

// ─── Small test helpers ─────────────────────────────────────────────────────────

/// The content of a persisted conversation's first row — enough to tell two
/// conversations' transcripts apart in a wrong-id write assertion.
fn first_row_content(conv: &peakbot::Conversation) -> Option<&str> {
    match conv.messages.first()? {
        peakbot::ConversationMessage::User { content, .. }
        | peakbot::ConversationMessage::Assistant { content, .. }
        | peakbot::ConversationMessage::Summary { content, .. } => Some(content.as_str()),
        peakbot::ConversationMessage::ToolCall { .. }
        | peakbot::ConversationMessage::ToolResult { .. } => None,
    }
}

// ─── Test 1: first user message saves immediately ────────────────────────────────

/// The conversation's first user message triggers exactly one immediate save
/// (which also stamps the provisional title). This is retained for list
/// visibility, per the design.
#[test]
fn first_user_message_saves_immediately() {
    let storage = CountingStorage::new();
    let sm = StateManager::new_arc_with_storage(storage.clone());

    sm.create_conversation(
        "Test".to_string(),
        "openrouter".to_string(),
        "anthropic/claude-3.7-sonnet".to_string(),
        "/tmp".to_string(),
    );

    // User sends first message: triggers exactly one save (stamps provisional title).
    sm.add_user_message("Hello, this is the first message".to_string());

    assert_eq!(
        storage.save_count(),
        1,
        "first user message must trigger exactly one save (stamps provisional title)"
    );
}

// ─── Test 2: subsequent user messages save zero until end_turn ──────────────────

/// After the first user message, additional user messages (in the same turn)
/// do NOT trigger saves. Only the turn boundary does.
#[test]
fn subsequent_user_messages_save_zero_until_end_turn() {
    let storage = CountingStorage::new();
    let sm = StateManager::new_arc_with_storage(storage.clone());

    sm.create_conversation(
        "Test".to_string(),
        "openrouter".to_string(),
        "anthropic/claude-3.7-sonnet".to_string(),
        "/tmp".to_string(),
    );

    // First user message: saves once (provisional title).
    sm.add_user_message("First user message".to_string());
    assert_eq!(storage.save_count(), 1);

    // Reset counter for the rest of the turn.
    storage.reset_count();

    // Additional user messages (same turn, e.g., edits): zero saves.
    // NOTE: In production, a user can only send one message per turn, but
    // the design calls for no per-event saves after the first. We test this
    // by adding multiple messages before end_turn.
    sm.add_user_message("Second user message (edit)".to_string());
    sm.add_user_message("Third user message (edit)".to_string());

    assert_eq!(
        storage.save_count(),
        0,
        "subsequent user messages must save zero times until end_turn"
    );
}

// ─── Test 3: prose saves zero; orchestrator tool rows checkpoint ─────────────

/// Assistant prose, user rows and System rows do NOT trigger saves. On the
/// orchestrator lane a tool call and its result each checkpoint exactly once —
/// one full snapshot per row, before `end_turn` — so the counts below are the
/// call's and the result's checkpoints, never the prose.
#[test]
fn prose_rows_save_zero_and_orchestrator_tool_rows_checkpoint() {
    let storage = CountingStorage::new();
    let sm = StateManager::new_arc_with_storage(storage.clone());

    sm.create_conversation(
        "Test".to_string(),
        "openrouter".to_string(),
        "anthropic/claude-3.7-sonnet".to_string(),
        "/tmp".to_string(),
    );

    // First user message: saves once.
    sm.add_user_message("User asks a question".to_string());
    storage.reset_count();

    // Assistant response: zero saves.
    sm.add_assistant_message("Assistant answers".to_string());
    assert_eq!(
        storage.save_count(),
        0,
        "assistant message must save zero times"
    );

    // Tool call: exactly one checkpoint.
    sm.add_tool_call(
        peakbot::ui::app_state::MessageSource::Human,
        None,
        "think".to_string(),
        r#"{"thought": "thinking..."}"#.to_string(),
        None,
    );
    assert_eq!(
        storage.save_count(),
        1,
        "an orchestrator tool call must checkpoint exactly once"
    );

    // Tool result: exactly one checkpoint.
    sm.add_tool_result(
        peakbot::ui::app_state::MessageSource::Human,
        "think".to_string(),
        r#"{"thought": "thinking..."}"#.to_string(),
        "Thought complete".to_string(),
        None,
    );
    assert_eq!(
        storage.save_count(),
        2,
        "an orchestrator tool result must checkpoint exactly once"
    );

    // Another assistant message: zero saves.
    sm.add_assistant_message("Final answer from assistant".to_string());
    assert_eq!(
        storage.save_count(),
        2,
        "assistant prose after the tool pair must save zero times"
    );
}

// ─── Test 4: end_turn saves exactly once ─────────────────────────────────────────

/// Each real turn boundary (end_turn) triggers exactly one save, regardless
/// of how many events occurred during the turn.
#[test]
fn end_turn_saves_exactly_once() {
    let storage = CountingStorage::new();
    let sm = StateManager::new_arc_with_storage(storage.clone());

    sm.create_conversation(
        "Test".to_string(),
        "openrouter".to_string(),
        "anthropic/claude-3.7-sonnet".to_string(),
        "/tmp".to_string(),
    );

    // First user message: saves once (provisional title).
    sm.add_user_message("Hello".to_string());
    storage.reset_count();

    // Multiple events during the turn.
    sm.add_assistant_message("Hi there!".to_string());
    sm.add_assistant_message("How can I help?".to_string());

    // End the turn: exactly one save.
    sm.begin_turn(peakbot::notify::TurnSource::User);
    sm.end_turn(peakbot::notify::TurnOutcome::Ok);

    assert_eq!(
        storage.save_count(),
        1,
        "end_turn must save exactly once for the entire turn, regardless of event count"
    );
}

// ─── Test 5: no-open-turn end_turn saves zero ───────────────────────────────────

/// Calling end_turn when no turn was open (no open_turn) saves zero times,
/// even with deferred pending rows that would otherwise be flushed by an
/// open_turn guard removal.
#[test]
fn no_open_turn_end_turn_saves_zero() {
    let storage = CountingStorage::new();
    let sm = StateManager::new_arc_with_storage(storage.clone());

    sm.create_conversation(
        "Test".to_string(),
        "openrouter".to_string(),
        "anthropic/claude-3.7-sonnet".to_string(),
        "/tmp".to_string(),
    );

    // Make the conversation non-empty with a deferred pending row so that
    // if the open_turn guard is removed, end_turn's flush_conversation would
    // actually save something.
    sm.add_user_message("User message".to_string());
    storage.reset_count();
    sm.add_assistant_message("Assistant reply".to_string());

    // No begin_turn, just end_turn directly. Must save zero times —
    // the conversation is not empty, so this can't pass by skip_if_empty.
    sm.end_turn(peakbot::notify::TurnOutcome::Ok);

    assert_eq!(
        storage.save_count(),
        0,
        "end_turn with no open turn must save zero times even with non-empty conversation"
    );
}

// ─── Test 6: final state after end_turn contains complete turn ──────────────────

/// After end_turn saves, the persisted conversation must contain the complete
/// turn (all messages from the turn), and exactly one save occurred at the
/// boundary.
#[test]
fn final_state_after_end_turn_contains_complete_turn() {
    let storage = CountingStorage::new();
    let sm = StateManager::new_arc_with_storage(storage.clone());

    sm.create_conversation(
        "Test".to_string(),
        "openrouter".to_string(),
        "anthropic/claude-3.7-sonnet".to_string(),
        "/tmp".to_string(),
    );

    // First user message (creates conversation, saves once).
    sm.add_user_message("Hello".to_string());
    storage.reset_count();

    // Complete a turn.
    sm.add_assistant_message("Hi!".to_string());
    sm.begin_turn(peakbot::notify::TurnSource::User);
    sm.end_turn(peakbot::notify::TurnOutcome::Ok);

    // Exactly one boundary save.
    assert_eq!(
        storage.save_count(),
        1,
        "end_turn must save exactly once for the turn"
    );

    // Reload from storage to verify complete persistence.
    let id = sm
        .get_current_conversation_id()
        .expect("conversation must exist");
    let conv = storage
        .load(id)
        .expect("conversation must be loadable from storage");
    assert_eq!(
        conv.messages.len(),
        2,
        "persisted conversation must contain both user and assistant messages"
    );
}

// ─── Test 7: prose turns save once; tool rows add checkpoints ───────────────────

/// Prose-only turns save exactly once at their boundary. A turn that carries
/// orchestrator tool rows additionally checkpoints once per call and once per
/// result, so turn 3's total is boundary + call + result.
#[test]
fn prose_turns_save_once_and_tool_turns_add_one_checkpoint_per_tool_row() {
    let storage = CountingStorage::new();
    let sm = StateManager::new_arc_with_storage(storage.clone());

    sm.create_conversation(
        "Test".to_string(),
        "openrouter".to_string(),
        "anthropic/claude-3.7-sonnet".to_string(),
        "/tmp".to_string(),
    );

    // Turn 1.
    sm.add_user_message("First turn user".to_string());
    storage.reset_count();
    sm.add_assistant_message("First turn assistant".to_string());
    sm.begin_turn(peakbot::notify::TurnSource::User);
    sm.end_turn(peakbot::notify::TurnOutcome::Ok);
    let turn1_saves = storage.save_count();
    assert_eq!(turn1_saves, 1, "turn 1 must save exactly once");

    // Turn 2.
    storage.reset_count();
    sm.add_user_message("Second turn user".to_string());
    sm.add_assistant_message("Second turn assistant".to_string());
    sm.begin_turn(peakbot::notify::TurnSource::User);
    sm.end_turn(peakbot::notify::TurnOutcome::Ok);
    let turn2_saves = storage.save_count();
    assert_eq!(turn2_saves, 1, "turn 2 must save exactly once");

    // Turn 3 with tool calls.
    storage.reset_count();
    sm.add_user_message("Third turn user".to_string());
    sm.add_assistant_message("Tool call response".to_string());
    sm.add_tool_call(
        peakbot::ui::app_state::MessageSource::Human,
        None,
        "think".to_string(),
        "{}".to_string(),
        None,
    );
    sm.add_tool_result(
        peakbot::ui::app_state::MessageSource::Human,
        "think".to_string(),
        "{}".to_string(),
        "Result".to_string(),
        None,
    );
    sm.add_assistant_message("Final response".to_string());
    sm.begin_turn(peakbot::notify::TurnSource::User);
    sm.end_turn(peakbot::notify::TurnOutcome::Ok);
    let turn3_saves = storage.save_count();
    assert_eq!(
        turn3_saves, 3,
        "turn 3 saves once for the tool call, once for the tool result, and once at end_turn"
    );
}

// ─── Test 8: failed save retries at next boundary ──────────────────────────────

/// If a save fails at a boundary, in-memory state is preserved and the next
/// boundary saves the complete snapshot (including all prior unsaved events).
///
/// This test uses count snapshots to distinguish old vs new behavior:
/// - Old: many save attempts (one per event), many failures, eventually succeeds
/// - New: exactly 2 save attempts (first user message + end_turn), 1 failure, 1 success
#[test]
fn failed_save_retries_at_next_boundary() {
    // Fails once, then succeeds.
    let storage = CountingFailingStorage::new(1);
    let sm = StateManager::new_arc_with_storage(storage.clone());

    sm.create_conversation(
        "Test".to_string(),
        "openrouter".to_string(),
        "anthropic/claude-3.7-sonnet".to_string(),
        "/tmp".to_string(),
    );

    // First user message: creates conversation, saves once (fails).
    sm.add_user_message("First user message".to_string());
    assert_eq!(
        storage.save_count(),
        1,
        "first user message must attempt one save"
    );
    assert_eq!(storage.fail_count(), 1, "first save attempt must fail");

    // Memory is intact and the failure is visible: the user row survives, and
    // a System warning says the snapshot is not durable (locked save-failure
    // contract). The warning is a presentation row, never persisted.
    let messages = sm.get_state().chat.messages;
    assert!(
        messages
            .iter()
            .any(|m| m.role == peakbot::ui::app_state::MessageRole::User
                && m.content == "First user message"),
        "in-memory user row must survive a failed save"
    );
    assert!(
        messages
            .iter()
            .any(|m| m.role == peakbot::ui::app_state::MessageRole::System
                && m.content.contains("Failed to save")),
        "a failed save must be visible in the live chat"
    );

    // Turn completes. The boundary retries the full snapshot.
    sm.add_assistant_message("Assistant response".to_string());
    sm.begin_turn(peakbot::notify::TurnSource::User);
    sm.end_turn(peakbot::notify::TurnOutcome::Ok);

    // Exactly 2 save attempts: first (failed) at user message, second (success) at end_turn.
    assert_eq!(
        storage.save_count(),
        2,
        "exactly 2 save attempts: first user message + end_turn"
    );
    assert_eq!(storage.fail_count(), 1, "exactly 1 failed save attempt");

    // The persisted conversation must contain the complete turn.
    let id = sm
        .get_current_conversation_id()
        .expect("conversation must exist");
    let conv = storage
        .load(id)
        .expect("conversation must be loadable after successful save");
    assert_eq!(
        conv.messages.len(),
        2,
        "after successful save, conversation must contain the complete turn"
    );
}

// ─── Test 9: interrupted repair adds no checkpoint of its own ──────────────────

/// An orchestrator tool call checkpoints on its own, so the bare call is
/// durable before any repair. `close_interrupted_tool_call` is a mutation-only
/// repair: it adds no save, so the repaired result lands at the subsequent real
/// `end_turn` (or controlled teardown flush). Until then the on-disk snapshot
/// holds the dangling call, which is exactly what the crash-recovery path
/// (`sanitize_tool_pairs`) answers with an INTERRUPTED result.
#[test]
fn interrupted_repair_adds_no_checkpoint_of_its_own() {
    let storage = CountingStorage::new();
    let sm = StateManager::new_arc_with_storage(storage.clone());

    sm.create_conversation(
        "Test".to_string(),
        "openrouter".to_string(),
        "anthropic/claude-3.7-sonnet".to_string(),
        "/tmp".to_string(),
    );

    sm.add_user_message("User asks".to_string());
    storage.reset_count();

    // Simulate an interrupted tool call: the call itself checkpoints.
    sm.add_tool_call(
        peakbot::ui::app_state::MessageSource::Human,
        None,
        "bash".to_string(),
        r#"{"command": "echo hello"}"#.to_string(),
        Some("call-1".to_string()),
    );
    assert_eq!(
        storage.save_count(),
        1,
        "an orchestrator tool call must checkpoint exactly once"
    );

    assert!(
        sm.close_interrupted_tool_call(),
        "the repair must report that it appended a row"
    );
    assert_eq!(
        storage.save_count(),
        1,
        "interrupted repair must add no save of its own"
    );

    // The durable snapshot at this instant holds the call and no answer.
    let id = sm
        .get_current_conversation_id()
        .expect("conversation must exist");
    let dangling = storage.load(id).expect("the call checkpoint loads");
    assert!(
        dangling
            .messages
            .iter()
            .any(|m| matches!(m, peakbot::ConversationMessage::ToolCall { .. })),
        "the dangling orchestrator call must be durable before the repair"
    );
    assert!(
        !dangling
            .messages
            .iter()
            .any(|m| matches!(m, peakbot::ConversationMessage::ToolResult { .. })),
        "the repair must not be durable until the next boundary"
    );

    // Now end the turn: one boundary save carrying the repaired pair.
    sm.begin_turn(peakbot::notify::TurnSource::User);
    sm.end_turn(peakbot::notify::TurnOutcome::Stopped);
    assert_eq!(
        storage.save_count(),
        2,
        "end_turn after interrupted repair must save exactly once"
    );
}

// ─── Test 10: reset_conversation_state flushes before clear ────────────────────

/// reset_conversation_state must flush outgoing state to the current conversation
/// BEFORE clearing the chat. After reset, reloading the old conversation ID
/// retains every row and its prior history_epoch.
#[test]
fn reset_conversation_flushes_outgoing_state_before_clear() {
    let storage = CountingStorage::new();
    let sm = StateManager::new_arc_with_storage(storage.clone());

    sm.create_conversation(
        "Test".to_string(),
        "openrouter".to_string(),
        "anthropic/claude-3.7-sonnet".to_string(),
        "/tmp".to_string(),
    );

    // Add a user message (triggers save with provisional title).
    sm.add_user_message("First message".to_string());
    let original_id = sm
        .get_current_conversation_id()
        .expect("conversation must exist");
    let original_epoch = sm.get_state().history_epoch;
    storage.reset_count();

    // Add an assistant message (no save yet under new design).
    sm.add_assistant_message("Assistant reply".to_string());
    assert_eq!(
        storage.save_count(),
        0,
        "assistant message must save zero times"
    );

    // Call reset_conversation_state - should flush pending content first.
    sm.reset_conversation_state();

    // After reset, chat is empty.
    assert!(
        sm.get_state().chat.messages.is_empty(),
        "reset must clear chat"
    );

    // Reload the old conversation by ID to verify it was saved.
    sm.load_conversation(original_id).expect("must reload");
    let conv = sm
        .get_current_conversation()
        .expect("conversation must exist");
    assert_eq!(
        conv.messages.len(),
        2,
        "old conversation must retain both messages after reload"
    );

    // Verify history_epoch is preserved (not bumped by the reset/save).
    assert_eq!(
        sm.get_state().history_epoch,
        original_epoch,
        "history_epoch must be preserved across reset/reload"
    );
}

// ─── Test 11: load target failure saves nothing ─────────────────────────────────

/// If loading a different conversation fails, the outgoing conversation's
/// pending turn content is NOT saved. No partial-state teardown.
#[test]
fn load_target_failure_saves_nothing() {
    let storage = CountingStorage::new();
    let sm = StateManager::new_arc_with_storage(storage.clone());

    sm.create_conversation(
        "Test".to_string(),
        "openrouter".to_string(),
        "anthropic/claude-3.7-sonnet".to_string(),
        "/tmp".to_string(),
    );

    // Add a user message (triggers save with provisional title).
    sm.add_user_message("First message".to_string());
    storage.reset_count();

    // Add an assistant message (no save yet under new design).
    sm.add_assistant_message("Assistant reply".to_string());
    assert_eq!(
        storage.save_count(),
        0,
        "assistant message must save zero times"
    );

    // Try to load a non-existent conversation (fails).
    let non_existent = Uuid::new_v4();
    let result = sm.load_conversation(non_existent);
    assert!(
        result.is_err(),
        "loading non-existent conversation must fail"
    );

    // Verify that the outgoing conversation was NOT saved.
    assert_eq!(
        storage.save_count(),
        0,
        "load target failure must save zero times"
    );
}

// ─── Test 12: late orchestrator tool result checkpoints immediately ────────────

/// A tool row added after a successful boundary save (e.g. an async tool
/// result arriving after `end_turn`) checkpoints immediately when it is on the
/// orchestrator lane — it must not wait for another turn boundary to become
/// durable.
#[test]
fn late_orchestrator_tool_result_checkpoints_immediately() {
    let storage = CountingStorage::new();
    let sm = StateManager::new_arc_with_storage(storage.clone());

    sm.create_conversation(
        "Test".to_string(),
        "openrouter".to_string(),
        "anthropic/claude-3.7-sonnet".to_string(),
        "/tmp".to_string(),
    );

    // Add a user message (triggers save with provisional title).
    sm.add_user_message("First message".to_string());
    storage.reset_count();

    // The orchestrator call checkpoints on its own.
    sm.add_tool_call(
        peakbot::ui::app_state::MessageSource::Human,
        None,
        "think".to_string(),
        "{}".to_string(),
        Some("call-1".to_string()),
    );
    assert_eq!(storage.save_count(), 1, "tool call must checkpoint once");
    storage.reset_count();

    // End the turn (saves once).
    sm.begin_turn(peakbot::notify::TurnSource::User);
    sm.end_turn(peakbot::notify::TurnOutcome::Ok);
    assert_eq!(storage.save_count(), 1, "end_turn must save once");
    storage.reset_count();

    // A late tool result (simulates the async result arriving after the turn
    // ended) checkpoints immediately, before any further boundary.
    sm.add_tool_result(
        peakbot::ui::app_state::MessageSource::Human,
        "think".to_string(),
        "{}".to_string(),
        "Late result".to_string(),
        Some("call-1".to_string()),
    );
    assert_eq!(
        storage.save_count(),
        1,
        "a late orchestrator tool result must checkpoint immediately"
    );

    // No second turn boundary was taken: the late row is already durable.
    let id = sm
        .get_current_conversation_id()
        .expect("conversation must exist");
    let conv = storage.load(id).expect("conversation must be loadable");
    assert!(
        conv.messages.iter().any(|m| matches!(
            m,
            peakbot::ConversationMessage::ToolResult { result, .. }
                if result.contains("Late result")
        )),
        "the checkpoint must persist the late tool result"
    );
}

// ─── Test 13: real controller loop checkpoints tool rows and the boundary ──────

/// The real `AgentRunner::run_loop` (not a hand-driven `DynAgent`): one user
/// turn with a tool call saves the call's checkpoint, the result's checkpoint,
/// and the end-of-turn boundary — three full snapshots — and, because
/// `end_turn` flushes before publishing, the snapshot is already re-loadable
/// when the `TurnEnd` arrives.
#[tokio::test(flavor = "multi_thread")]
async fn full_turn_events_persist_with_tool_checkpoints() {
    use peakbot::config::UploadsConfig;
    use peakbot::mock::MockResponse;
    use peakbot::notify::{TurnEnd, turn_end_channel};
    use peakbot::{
        AgentRunner, ProviderConfig, ProviderType, ResolvedModel, SkillRegistry, UiAction,
    };

    const CONFIG_YAML: &str = r#"
providers:
  - name: openrouter
    type: openrouter
    api_key: sk-test
    models:
      - { name: anthropic/claude-3.7-sonnet, alias: sonnet }
general:
  context:
    enabled: false
profiles:
  dev:
    agents:
      solo:
        model: sonnet
"#;

    let storage = CountingStorage::new();
    let storage_iface: Arc<dyn ConversationStorage> = storage.clone();
    let turn_tx = turn_end_channel();
    let mut turn_rx = turn_tx.subscribe();
    let uploads = peakbot::attachments::UploadStore::new(
        tempfile::tempdir().expect("uploads tempdir").keep(),
        UploadsConfig::default(),
    );
    let sm = StateManager::new_arc_for_session(Some(storage_iface), uploads, Some(turn_tx));

    // Seed a non-opening conversation: the turn under test must not hit the
    // opening-message save, so every save counted below is the boundary one.
    sm.create_conversation(
        "Test".to_string(),
        "mock".to_string(),
        "mock-model".to_string(),
        "/tmp".to_string(),
    );
    sm.add_user_message("seed".to_string());
    sm.add_assistant_message("seed reply".to_string());
    storage.reset_count();

    let config = Arc::new(
        peakbot::Config::parse(
            peakbot::config::resolve::Source {
                path: std::path::Path::new("/global/config.yaml"),
                text: CONFIG_YAML,
            },
            None,
            &peakbot::config::resolve::ParseCtx { known_skills: &[] },
        )
        .expect("fixture config must parse"),
    );
    let resolved = ResolvedModel {
        alias: "mock".to_string(),
        model_name: "mock-model".to_string(),
        provider_name: "mock".to_string(),
        provider_kind: ProviderType::OpenRouter,
        provider_config: ProviderConfig::default(),
        context_size: 100_000,
    };

    let (agent, info, events, hook, model) =
        peakbot::create_mock_agent("test prompt", 10, sm.clone()).expect("mock agent builds");
    // A tool call plus its prose, then the post-tool final response.
    model.add_response(MockResponse::tool_call_with_follow_up(
        "think",
        serde_json::json!({"thought": "thinking about this..."}),
        "Let me think about that.",
    ));
    model.add_response(MockResponse::text("Final answer after thinking."));

    let mut runner = AgentRunner::new(
        agent,
        config,
        info,
        SkillRegistry::default(),
        Some(events),
        Some(sm.clone()),
        hook,
        &resolved,
    )
    .expect("runner builds");
    let (action_tx, action_rx) = tokio::sync::mpsc::unbounded_channel::<UiAction>();
    let handle = tokio::spawn(async move { runner.run_loop(action_rx).await });

    let convo = sm.get_current_conversation_id().expect("seed conversation");
    action_tx
        .send(UiAction::SendMessage {
            text: "Please think and answer my question.".to_string(),
            attachments: Vec::new(),
        })
        .expect("action channel open");

    let event: TurnEnd = tokio::time::timeout(std::time::Duration::from_secs(15), turn_rx.recv())
        .await
        .expect("the turn ends within 15s")
        .expect("the turn-end feed stays open");
    assert_eq!(event.convo, convo);
    assert_eq!(event.outcome, peakbot::notify::TurnOutcome::Ok);

    // Flush-before-publish: the on-disk snapshot already carries the whole
    // turn at the instant the event is delivered.
    let snapshot = storage
        .load(convo)
        .expect("a successful boundary snapshot is re-loadable before TurnEnd");
    assert!(
        snapshot
            .messages
            .iter()
            .any(|m| matches!(m, peakbot::ConversationMessage::ToolCall { .. })),
        "the reloaded snapshot must contain the tool call"
    );
    assert!(
        snapshot
            .messages
            .iter()
            .any(|m| matches!(m, peakbot::ConversationMessage::ToolResult { .. })),
        "the reloaded snapshot must contain the tool result"
    );

    // One snapshot for the tool call, one for the tool result, one at the
    // turn boundary — no per-event writes beyond the orchestrator tool rows.
    assert_eq!(
        storage.save_count(),
        3,
        "the real run loop saves the call checkpoint, the result checkpoint, and the turn boundary"
    );

    drop(action_tx);
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    handle.abort();
    let _ = handle.await;
}

// ─── Test 14: delete current does not pre-flush ─────────────────────────────────

/// Deleting the current conversation does not pre-flush pending turn content.
/// The deleted file is removed as-is (with only the first user message save).
#[test]
fn delete_current_does_not_pre_flush() {
    let storage = CountingStorage::new();
    let sm = StateManager::new_arc_with_storage(storage.clone());

    sm.create_conversation(
        "Test".to_string(),
        "openrouter".to_string(),
        "anthropic/claude-3.7-sonnet".to_string(),
        "/tmp".to_string(),
    );

    // Add a user message (triggers save with provisional title).
    sm.add_user_message("First message".to_string());
    let original_id = sm
        .get_current_conversation_id()
        .expect("conversation must exist");
    storage.reset_count();

    // Add an assistant message (no save yet under new design).
    sm.add_assistant_message("Assistant reply".to_string());
    assert_eq!(
        storage.save_count(),
        0,
        "assistant message must save zero times"
    );

    // Delete the current conversation.
    sm.delete_conversation(original_id)
        .expect("delete must succeed");

    // Verify that the outgoing conversation was NOT pre-flushed.
    assert_eq!(
        storage.save_count(),
        0,
        "delete must save zero times (no pre-flush)"
    );
}

// ─── Test 15: save_conversation persists the full snapshot ─────────────────────

/// Explicit save (e.g. `/save`) writes one more full snapshot on top of the
/// orchestrator tool checkpoints. The checkpoints do not make the explicit
/// save incremental: after it every row is durable.
#[test]
fn explicit_save_persists_all_rows_after_tool_checkpoints() {
    let storage = CountingStorage::new();
    let sm = StateManager::new_arc_with_storage(storage.clone());

    sm.create_conversation(
        "Test".to_string(),
        "openrouter".to_string(),
        "anthropic/claude-3.7-sonnet".to_string(),
        "/tmp".to_string(),
    );

    // Add a user message (triggers save with provisional title).
    sm.add_user_message("First message".to_string());
    storage.reset_count();

    // Add multiple events (no save under new design).
    sm.add_assistant_message("Assistant reply".to_string());
    sm.add_tool_call(
        peakbot::ui::app_state::MessageSource::Human,
        None,
        "think".to_string(),
        "{}".to_string(),
        None,
    );
    sm.add_tool_result(
        peakbot::ui::app_state::MessageSource::Human,
        "think".to_string(),
        "{}".to_string(),
        "Result".to_string(),
        None,
    );
    // The orchestrator tool call and result each checkpoint.
    assert_eq!(
        storage.save_count(),
        2,
        "the tool call and its result must each checkpoint"
    );

    // Explicit save: one more full snapshot.
    sm.save_conversation().expect("save conversation");
    assert_eq!(
        storage.save_count(),
        3,
        "explicit save must write exactly one additional snapshot"
    );

    // Verify all rows are persisted.
    let id = sm
        .get_current_conversation_id()
        .expect("conversation must exist");
    let conv = storage
        .load(id)
        .expect("conversation must be loadable after explicit save");
    assert_eq!(
        conv.messages.len(),
        4,
        "the explicit save must persist every row, not just the latest event"
    );
}

// ─── Test 16: boundary save failure warns and the next boundary retries ────────

/// A failed `end_turn` flush keeps the turn in memory and tells the user it is
/// not durable; the next boundary snapshots the whole current state (including
/// the rows that failed to land). No retry loop inside `end_turn` itself.
#[test]
fn end_turn_save_failure_warns_and_next_boundary_retries() {
    // Attempt 1 = opening message (fails), attempt 2 = first end_turn (fails),
    // attempt 3 = next end_turn (succeeds).
    let storage = CountingFailingStorage::new(2);
    let sm = StateManager::new_arc_with_storage(storage.clone());

    sm.create_conversation(
        "Test".to_string(),
        "openrouter".to_string(),
        "anthropic/claude-3.7-sonnet".to_string(),
        "/tmp".to_string(),
    );
    sm.add_user_message("First turn user".to_string());
    sm.add_assistant_message("First turn assistant".to_string());
    sm.begin_turn(peakbot::notify::TurnSource::User);
    sm.end_turn(peakbot::notify::TurnOutcome::Ok);

    assert_eq!(
        storage.save_count(),
        2,
        "opening save + one boundary attempt"
    );
    assert_eq!(storage.fail_count(), 2, "both attempts failed");
    let messages = sm.get_state().chat.messages;
    assert!(
        messages
            .iter()
            .any(|m| m.role == peakbot::ui::app_state::MessageRole::System
                && m.content.contains("Failed to save this conversation")),
        "a failed boundary save must be visible in the live chat"
    );
    assert!(
        messages
            .iter()
            .any(|m| m.role == peakbot::ui::app_state::MessageRole::Agent
                && m.content == "First turn assistant"),
        "the turn stays in memory after a failed save"
    );

    // Second turn: the boundary retries the full snapshot, including turn 1.
    sm.add_user_message("Second turn user".to_string());
    sm.add_assistant_message("Second turn assistant".to_string());
    sm.begin_turn(peakbot::notify::TurnSource::User);
    sm.end_turn(peakbot::notify::TurnOutcome::Ok);
    assert_eq!(storage.save_count(), 3, "second boundary is the retry");
    assert_eq!(storage.fail_count(), 2, "the retry succeeded");

    let id = sm.get_current_conversation_id().expect("conversation");
    let persisted = storage.load(id).expect("the retried snapshot is durable");
    assert_eq!(
        persisted.messages.len(),
        4,
        "the retried snapshot must carry both turns"
    );
}

// ─── Test 17: pre-swap flush failure survives into the loaded chat ─────────────

/// `load_conversation` flushes the outgoing conversation before swapping. A
/// failed pre-swap flush must not be silently erased by the swap — the warning
/// lands in the loaded chat and the target file is untouched.
#[test]
fn load_pre_swap_failure_warns_in_loaded_chat() {
    // Attempt 1 = opening message (fails), attempt 2 = pre-swap flush (fails).
    let storage = CountingFailingStorage::new(2);

    // Seed the load target directly in the inner store (the counting `save`
    // would fail, and the target is not under test here).
    let mut target = peakbot::Conversation::new(
        "Target".to_string(),
        "openrouter".to_string(),
        "anthropic/claude-3.7-sonnet".to_string(),
        "/tmp".to_string(),
    );
    target.add_user_message("target message".to_string());
    storage.inner.save(&target).expect("seed target");

    let sm = StateManager::new_arc_with_storage(storage.clone());
    sm.create_conversation(
        "Outgoing".to_string(),
        "openrouter".to_string(),
        "anthropic/claude-3.7-sonnet".to_string(),
        "/tmp".to_string(),
    );
    sm.add_user_message("outgoing message".to_string());
    sm.add_assistant_message("outgoing reply".to_string());

    sm.load_conversation(target.id).expect("target loads");

    let messages = sm.get_state().chat.messages;
    assert!(
        messages
            .iter()
            .any(|m| m.role == peakbot::ui::app_state::MessageRole::User
                && m.content == "target message"),
        "the target conversation must be loaded"
    );
    assert!(
        messages
            .iter()
            .any(|m| m.role == peakbot::ui::app_state::MessageRole::System
                && m.content
                    .contains("Failed to save the previous conversation")),
        "the pre-swap flush failure must survive the swap as a visible warning"
    );

    // The target on disk is untouched by the failed outgoing flush.
    let on_disk = storage.load(target.id).expect("target still loads");
    assert_eq!(
        on_disk.messages.len(),
        1,
        "the failed flush must not write the outgoing conversation over the target"
    );
}

// ─── Test 18: cross-conversation load flushes outgoing ──────────────────────────

/// Loading a different conversation flushes the outgoing conversation's
/// deferred content first. The outgoing rows land on disk, the target's
/// content stays intact and active, and exactly one save occurs (the outgoing
/// flush). Must catch flush-after-swap or wrong-id writes: a flush that runs
/// after the swap writes the outgoing chat into the target's slot.
#[test]
fn load_cross_conversation_flushes_outgoing_first() {
    let storage = CountingStorage::new();
    let sm = StateManager::new_arc_with_storage(storage.clone());

    // Conversation A: a complete persisted turn, retired via the real `/new`
    // path so the chat is cleared and A's rows are already durable.
    sm.create_conversation(
        "A".to_string(),
        "openrouter".to_string(),
        "anthropic/claude-3.7-sonnet".to_string(),
        "/tmp".to_string(),
    );
    sm.add_user_message("A: user message".to_string());
    let a_id = sm
        .get_current_conversation_id()
        .expect("conversation A must exist");
    sm.add_assistant_message("A: assistant reply".to_string());
    sm.reset_conversation_state();

    // Conversation B: its own turn, ending with a deferred pending row.
    sm.create_conversation(
        "B".to_string(),
        "openrouter".to_string(),
        "anthropic/claude-3.7-sonnet".to_string(),
        "/tmp".to_string(),
    );
    sm.add_user_message("B: user message".to_string());
    let b_id = sm
        .get_current_conversation_id()
        .expect("conversation B must exist");
    sm.add_assistant_message("B: assistant reply".to_string());
    storage.reset_count();

    // Load A — flush B's pending rows, then swap.
    sm.load_conversation(a_id).expect("must load A");

    assert_eq!(
        storage.save_count(),
        1,
        "loading a different conversation must flush the outgoing conversation once"
    );

    // The outgoing conversation carries every row it had, deferred one included.
    let b_on_disk = storage
        .load(b_id)
        .expect("outgoing conversation must be loadable");
    assert_eq!(
        b_on_disk.messages.len(),
        2,
        "the outgoing conversation's deferred row must be on disk after the flush"
    );
    assert_eq!(
        first_row_content(&b_on_disk),
        Some("B: user message"),
        "the outgoing flush must write B's rows, not the target's"
    );

    // The target is active with its own content — untouched by the flush.
    let a_active = sm
        .get_current_conversation()
        .expect("conversation A must be active after load");
    assert_eq!(
        a_active.messages.len(),
        2,
        "the target conversation must load with its own persisted rows"
    );
    assert_eq!(
        first_row_content(&a_active),
        Some("A: user message"),
        "the flush must not write the outgoing conversation over the target"
    );
}

// ─── Test 19: compaction persists immediately without explicit save ────────────

/// Compaction flushes its plan immediately (`flush_conversation(false)`) rather
/// than waiting for the turn boundary. Reload from storage must show the
/// compacted history AND the re-minted `history_epoch`, with no
/// `save_conversation` call after the compaction.
///
/// `TestRunner::new_with_context` is the public seam that installs the
/// `ContextManager` the way production does (mock summarizer, 1k window,
/// `keep_recent` 3); no turn is run, so every save counted is compaction's own.
#[tokio::test]
async fn compaction_persists_immediately_without_explicit_save() {
    use peakbot::TestRunner;
    use peakbot::config::ContextConfig;
    use peakbot::mock::MockResponse;

    let storage = CountingStorage::new();
    let sm = StateManager::new_arc_with_storage(storage.clone());

    // Enough rows that compaction has something to discard.
    sm.create_conversation(
        "Test".to_string(),
        "openrouter".to_string(),
        "anthropic/claude-3.7-sonnet".to_string(),
        "/tmp".to_string(),
    );
    sm.add_user_message("First user message".to_string());
    let conv_id = sm
        .get_current_conversation_id()
        .expect("conversation must exist");
    for i in 0..8 {
        sm.add_assistant_message(format!("Assistant reply {i}"));
        sm.add_user_message(format!("User follow-up {i}"));
    }
    let epoch_before = sm
        .get_current_conversation()
        .expect("conversation must exist")
        .history_epoch;

    let (agent, _info, _events, hook, _model) =
        peakbot::create_mock_agent("test prompt", 10, sm.clone()).expect("mock agent builds");
    let runner = TestRunner::new_with_context(
        agent,
        sm.clone(),
        hook,
        "test prompt".to_string(),
        ContextConfig {
            threshold: 0.5,
            keep_recent: 3,
            enabled: true,
            compaction_model: None,
        },
        1_000,
    );
    runner
        .compaction_mock
        .as_ref()
        .expect("TestRunner installs a mock summarizer")
        .add_response(MockResponse::text("Summary of earlier messages."));

    storage.reset_count();

    // Compaction only. No save_conversation anywhere after this point.
    sm.force_compact().await;

    assert_eq!(
        storage.save_count(),
        1,
        "compaction must flush immediately (flush_conversation(false))"
    );

    let on_disk = storage
        .load(conv_id)
        .expect("compacted conversation must be loadable");
    assert!(
        on_disk
            .messages
            .iter()
            .any(|m| matches!(m, peakbot::ConversationMessage::Summary { .. })),
        "the reloaded conversation must contain a Summary row on disk"
    );
    // A fresh epoch is minted per compaction (a new u53, not an increment),
    // so the claim is "changed, and equal to the live value".
    assert_ne!(
        on_disk.history_epoch, epoch_before,
        "the reloaded conversation must carry a re-minted history_epoch on disk"
    );
    assert_eq!(
        on_disk.history_epoch,
        sm.get_state().history_epoch,
        "the persisted history_epoch must equal the live post-compaction epoch"
    );
}

// ─── Test 20: same-id /load flush failure refuses the reload ───────────────────

/// `/load` of the conversation already open is a no-op reload. If the outgoing
/// flush fails, the load is refused: `load_conversation` reports the failure
/// and returns the flush error, so the caller cannot announce a load that did
/// not happen. Nothing was swapped — the live rows are the only copy and stay
/// intact.
#[test]
fn same_id_load_flush_failure_returns_err_and_keeps_live_rows() {
    let storage = ToggleFailingStorage::new();
    let sm = StateManager::new_arc_with_storage(storage.clone());

    sm.create_conversation(
        "Current".to_string(),
        "openrouter".to_string(),
        "anthropic/claude-3.7-sonnet".to_string(),
        "/tmp".to_string(),
    );
    sm.add_user_message("live user message".to_string());
    sm.add_assistant_message("live reply".to_string());
    let id = sm
        .get_current_conversation_id()
        .expect("a current conversation exists");

    storage.fail_saves();

    let err = sm
        .load_conversation(id)
        .expect_err("a refused same-id reload must not report success");
    assert!(
        err.to_string().contains("simulated save failure"),
        "the load must surface the flush error, got: {err}"
    );

    // No swap happened: same conversation, live rows preserved.
    assert_eq!(sm.get_current_conversation_id(), Some(id));
    let messages = sm.get_state().chat.messages;
    assert!(
        messages.iter().any(|m| m.content == "live user message"),
        "the live user row must survive a refused reload"
    );
    assert!(
        messages.iter().any(|m| m.content == "live reply"),
        "the live reply must survive a refused reload"
    );
    // The failure is reported in the live chat, not swallowed.
    assert!(
        messages
            .iter()
            .any(|m| m.role == peakbot::ui::app_state::MessageRole::System
                && m.content
                    .contains("Failed to save the previous conversation")),
        "the refused reload must warn about the failed flush"
    );
}

// ─── Test 21: /rename survives a save failure ──────────────────────────────────

/// `/rename` is a completed in-memory rename even when the save fails. The
/// Result stays Ok — only a missing current conversation makes a rename fail —
/// so the new title stays, the AppState mirror shows it, and the save failure
/// is a visible warning instead of a bogus `Failed to rename`.
#[test]
fn rename_save_failure_keeps_new_title_and_returns_ok() {
    let storage = ToggleFailingStorage::new();
    let sm = StateManager::new_arc_with_storage(storage.clone());

    sm.create_conversation(
        "Original".to_string(),
        "openrouter".to_string(),
        "anthropic/claude-3.7-sonnet".to_string(),
        "/tmp".to_string(),
    );
    sm.add_user_message("hello".to_string());

    storage.fail_saves();

    sm.rename_conversation("New Name".to_string())
        .expect("a failed save must not fail a completed rename");

    assert_eq!(
        sm.get_current_conversation()
            .expect("conversation exists")
            .title
            .as_deref(),
        Some("New Name"),
        "the in-memory title must stay renamed"
    );
    assert_eq!(
        sm.get_state().conversation.expect("mirror exists").name,
        "New Name",
        "the live AppState mirror must show the new name"
    );
    assert!(
        sm.get_state().chat.messages.iter().any(|m| {
            m.role == peakbot::ui::app_state::MessageRole::System
                && m.content.contains("Failed to save")
        }),
        "the save failure must be reported as a warning"
    );
}
