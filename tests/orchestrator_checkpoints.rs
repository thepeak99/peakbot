//! Orchestrator-only tool-event checkpoint contract (crash durability).
//!
//! `StateManager::add_tool_call` and `add_tool_result` snapshot the whole
//! conversation through `flush_conversation(true)` **only** for rows on the
//! orchestrator lane. Each orchestrator call and each orchestrator result is
//! therefore durable before `end_turn`; sub-agent rows never trigger a save
//! (though a later orchestrator snapshot includes whatever rows already exist,
//! sub-agent ones included). Prose/user/system rows keep their old behaviour:
//! no new triggers, and every pre-existing boundary save remains.
//!
//! These tests also pin the persistence/load/swap serialization watchdog:
//! concurrent flushes and `/load` swaps must not deadlock, must not produce
//! unparseable files, and must never project one conversation's rows into
//! another conversation's file.

#![cfg(test)]

use peakbot::notify::{TurnOutcome, TurnSource};
use peakbot::storage::InMemoryStorage;
use peakbot::ui::app_state::{MessageRole, MessageSource};
use peakbot::{Conversation, ConversationMessage, ConversationStorage, StateManager};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use uuid::Uuid;

// ─── Test-only storage instrumentation ─────────────────────────────────────────

/// In-memory storage that records every successful `save` snapshot and can
/// fail the next N saves on demand. `saves()` counts successful snapshots;
/// `failed()`/`attempts()` count failed checkpoint attempts.
struct RecordingStorage {
    inner: InMemoryStorage,
    snapshots: Mutex<Vec<Conversation>>,
    fail_next: AtomicU64,
    failed: AtomicU64,
    attempts: AtomicU64,
}

impl RecordingStorage {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: InMemoryStorage::new(),
            snapshots: Mutex::new(Vec::new()),
            fail_next: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            attempts: AtomicU64::new(0),
        })
    }

    fn saves(&self) -> u64 {
        self.snapshots.lock().unwrap().len() as u64
    }

    fn snapshots(&self) -> Vec<Conversation> {
        self.snapshots.lock().unwrap().clone()
    }

    fn last_snapshot(&self) -> Conversation {
        self.snapshots
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("a successful save must produce a snapshot")
    }

    fn reset_snapshots(&self) {
        self.snapshots.lock().unwrap().clear();
        self.attempts.store(0, Ordering::SeqCst);
        self.failed.store(0, Ordering::SeqCst);
    }

    fn fail_next_saves(&self, n: u64) {
        self.fail_next.store(n, Ordering::SeqCst);
    }

    fn failed(&self) -> u64 {
        self.failed.load(Ordering::SeqCst)
    }

    fn attempts(&self) -> u64 {
        self.attempts.load(Ordering::SeqCst)
    }
}

impl ConversationStorage for RecordingStorage {
    fn save(&self, conversation: &Conversation) -> anyhow::Result<()> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        let remaining = self.fail_next.load(Ordering::SeqCst);
        if remaining > 0 {
            self.fail_next.fetch_sub(1, Ordering::SeqCst);
            self.failed.fetch_add(1, Ordering::SeqCst);
            return Err(anyhow::anyhow!("simulated checkpoint save failure"));
        }
        self.inner.save(conversation)?;
        self.snapshots.lock().unwrap().push(conversation.clone());
        Ok(())
    }

    fn load(&self, id: Uuid) -> anyhow::Result<Conversation> {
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

// ─── Fixtures ──────────────────────────────────────────────────────────────────

fn new_manager(storage: Arc<RecordingStorage>) -> Arc<StateManager> {
    let iface: Arc<dyn ConversationStorage> = storage;
    let sm = StateManager::new_arc_with_storage(iface);
    sm.create_conversation(
        "Checkpoint test".to_string(),
        "openrouter".to_string(),
        "anthropic/claude-3.7-sonnet".to_string(),
        "/tmp".to_string(),
    );
    sm
}

/// A manager whose opening user message has already been saved; snapshot
/// counter starts at zero so each test counts only the behaviour under test.
fn seeded_manager(storage: &Arc<RecordingStorage>) -> Arc<StateManager> {
    let sm = new_manager(Arc::clone(storage));
    sm.add_user_message("opening message".to_string());
    storage.reset_snapshots();
    sm
}

fn sub_agent(role: &str) -> MessageSource {
    MessageSource::SubAgent {
        role: role.to_string(),
    }
}

fn contains_text(conv: &Conversation, needle: &str) -> bool {
    conv.messages.iter().any(|m| match m {
        ConversationMessage::User { content, .. }
        | ConversationMessage::Assistant { content, .. }
        | ConversationMessage::Summary { content, .. } => content.contains(needle),
        ConversationMessage::ToolCall { arguments, .. } => arguments.contains(needle),
        ConversationMessage::ToolResult { result, .. } => result.contains(needle),
    })
}

fn tool_call_count(conv: &Conversation) -> usize {
    conv.messages
        .iter()
        .filter(|m| matches!(m, ConversationMessage::ToolCall { .. }))
        .count()
}

fn tool_result_count(conv: &Conversation) -> usize {
    conv.messages
        .iter()
        .filter(|m| matches!(m, ConversationMessage::ToolResult { .. }))
        .count()
}

// ─── Call and result durability before end_turn ────────────────────────────────

#[test]
fn orchestrator_tool_call_checkpoints_one_full_snapshot_before_end_turn() {
    let storage = RecordingStorage::new();
    let sm = seeded_manager(&storage);

    sm.add_tool_call(
        MessageSource::Human,
        Some(1),
        "delegate".to_string(),
        r#"{"role":"researcher","task":"find it"}"#.to_string(),
        Some("call-1".to_string()),
    );

    assert_eq!(
        storage.saves(),
        1,
        "an orchestrator tool call must checkpoint exactly once"
    );
    let snap = storage.last_snapshot();
    assert_eq!(
        snap.messages.len(),
        2,
        "the checkpoint is the full transcript (opening user row + call), not the row alone"
    );
    assert_eq!(
        tool_call_count(&snap),
        1,
        "the call must be in the snapshot"
    );
    assert_eq!(
        tool_result_count(&snap),
        0,
        "no result exists yet at call-checkpoint time"
    );
}

#[test]
fn orchestrator_tool_result_checkpoints_one_full_snapshot_before_end_turn() {
    let storage = RecordingStorage::new();
    let sm = seeded_manager(&storage);

    let args = r#"{"role":"researcher","task":"find it"}"#.to_string();
    sm.add_tool_call(
        MessageSource::Human,
        None,
        "delegate".to_string(),
        args.clone(),
        Some("call-1".to_string()),
    );
    assert_eq!(storage.saves(), 1, "the call checkpoints first");
    storage.reset_snapshots();

    sm.add_tool_result(
        MessageSource::Human,
        "delegate".to_string(),
        args,
        "the researcher's report".to_string(),
        Some("call-1".to_string()),
    );

    assert_eq!(
        storage.saves(),
        1,
        "an orchestrator tool result must checkpoint exactly once"
    );
    let snap = storage.last_snapshot();
    assert_eq!(
        snap.messages.len(),
        3,
        "the result checkpoint is the full transcript (user + call + result)"
    );
    assert_eq!(tool_call_count(&snap), 1);
    assert_eq!(tool_result_count(&snap), 1);
    assert!(
        contains_text(&snap, "the researcher's report"),
        "the persisted result must carry the real tool output"
    );
}

#[test]
fn each_orchestrator_tool_row_causes_exactly_one_snapshot() {
    let storage = RecordingStorage::new();
    let sm = seeded_manager(&storage);

    sm.add_tool_call(
        MessageSource::Human,
        None,
        "think".to_string(),
        "{}".to_string(),
        Some("call-1".to_string()),
    );
    sm.add_tool_result(
        MessageSource::Human,
        "think".to_string(),
        "{}".to_string(),
        "done".to_string(),
        Some("call-1".to_string()),
    );

    let snapshots = storage.snapshots();
    assert_eq!(
        snapshots.len(),
        2,
        "one snapshot for the call, one for the result"
    );
    assert_eq!(
        snapshots[0].messages.len(),
        2,
        "the first snapshot holds the transcript up to the call"
    );
    assert_eq!(
        snapshots[1].messages.len(),
        3,
        "the second snapshot holds the transcript through the result"
    );
}

#[test]
fn prose_before_a_tool_call_hitches_a_ride_on_the_call_snapshot() {
    let storage = RecordingStorage::new();
    let sm = seeded_manager(&storage);

    sm.add_assistant_message("prose before the tool".to_string());
    assert_eq!(
        storage.saves(),
        0,
        "assistant prose must not checkpoint on its own"
    );

    sm.add_tool_call(
        MessageSource::Human,
        None,
        "think".to_string(),
        "{}".to_string(),
        Some("call-1".to_string()),
    );

    assert_eq!(storage.saves(), 1, "the call checkpoints once");
    let snap = storage.last_snapshot();
    assert!(
        contains_text(&snap, "prose before the tool"),
        "the full snapshot must include prose that was deferred before the call"
    );
}

// ─── Sub-agent isolation and later-snapshot inclusion ──────────────────────────

#[test]
fn sub_agent_tool_call_does_not_checkpoint() {
    let storage = RecordingStorage::new();
    let sm = seeded_manager(&storage);

    sm.add_tool_call(
        sub_agent("researcher"),
        None,
        "think".to_string(),
        "{}".to_string(),
        Some("sub-call-1".to_string()),
    );

    assert_eq!(
        storage.saves(),
        0,
        "a sub-agent tool call must never trigger a save"
    );
    assert_eq!(
        storage.attempts(),
        0,
        "a sub-agent row must not even attempt a checkpoint"
    );
}

#[test]
fn sub_agent_tool_result_does_not_checkpoint() {
    let storage = RecordingStorage::new();
    let sm = seeded_manager(&storage);

    sm.add_tool_result(
        sub_agent("researcher"),
        "think".to_string(),
        "{}".to_string(),
        "sub-agent result".to_string(),
        Some("sub-call-1".to_string()),
    );

    assert_eq!(
        storage.saves(),
        0,
        "a sub-agent tool result must never trigger a save"
    );
    assert_eq!(storage.attempts(), 0, "no checkpoint attempt either");
}

#[test]
fn sub_agent_assistant_prose_does_not_checkpoint() {
    let storage = RecordingStorage::new();
    let sm = seeded_manager(&storage);

    sm.add_assistant_message_sourced(sub_agent("researcher"), "sub-agent prose".to_string());

    assert_eq!(
        storage.saves(),
        0,
        "sub-agent assistant prose must never trigger a save"
    );
}

#[test]
fn later_orchestrator_snapshot_includes_earlier_sub_agent_rows() {
    let storage = RecordingStorage::new();
    let sm = seeded_manager(&storage);

    sm.add_assistant_message_sourced(sub_agent("researcher"), "SUB-PROSE".to_string());
    sm.add_tool_call(
        sub_agent("researcher"),
        None,
        "think".to_string(),
        "{}".to_string(),
        Some("sub-call-1".to_string()),
    );
    sm.add_tool_result(
        sub_agent("researcher"),
        "think".to_string(),
        "{}".to_string(),
        "SUB-RESULT".to_string(),
        Some("sub-call-1".to_string()),
    );
    assert_eq!(
        storage.saves(),
        0,
        "no sub-agent row may checkpoint by itself"
    );

    sm.add_tool_call(
        MessageSource::Human,
        None,
        "delegate".to_string(),
        "{}".to_string(),
        Some("call-1".to_string()),
    );

    assert_eq!(storage.saves(), 1, "the orchestrator call checkpoints");
    let snap = storage.last_snapshot();
    assert_eq!(
        snap.messages.len(),
        5,
        "the full snapshot must carry the earlier sub-agent rows along"
    );
    assert!(
        contains_text(&snap, "SUB-PROSE") && contains_text(&snap, "SUB-RESULT"),
        "the later orchestrator snapshot must include earlier sub-agent rows"
    );
    let sub_rows = snap
        .messages
        .iter()
        .filter(|m| match m {
            ConversationMessage::User { source, .. }
            | ConversationMessage::Assistant { source, .. }
            | ConversationMessage::ToolCall { source, .. }
            | ConversationMessage::ToolResult { source, .. } => {
                matches!(source, MessageSource::SubAgent { role } if role == "researcher")
            }
            ConversationMessage::Summary { .. } => false,
        })
        .count();
    assert_eq!(
        sub_rows, 3,
        "the sub-agent lane must survive the snapshot with its source intact"
    );
}

// ─── No new triggers for prose/user/system/background input ───────────────────

#[test]
fn prose_user_and_system_rows_do_not_checkpoint() {
    let storage = RecordingStorage::new();
    let sm = seeded_manager(&storage);

    sm.add_user_message("second user row".to_string());
    sm.add_assistant_message("assistant prose".to_string());
    sm.add_system_message("presentation-only warning".to_string());
    sm.add_user_message_from_background("background input".to_string(), vec![7]);

    assert_eq!(
        storage.saves(),
        0,
        "user, assistant, system and background input rows must not checkpoint"
    );
    assert_eq!(storage.attempts(), 0, "and must not attempt a save");
}

#[test]
fn background_lane_tool_rows_checkpoint_because_they_are_orchestrator_input() {
    let storage = RecordingStorage::new();
    let sm = seeded_manager(&storage);

    // `MessageSource::is_orchestrator_lane` is true for Background (its output
    // is real conversation input the orchestrator must see), so the locked
    // predicate makes its tool rows checkpoint exactly like Human ones.
    sm.add_tool_call(
        MessageSource::Background { proc_ids: vec![7] },
        None,
        "bash".to_string(),
        "{}".to_string(),
        Some("bg-call-1".to_string()),
    );

    assert_eq!(
        storage.saves(),
        1,
        "a Background tool call is on the orchestrator lane and must checkpoint"
    );
}

// ─── Late results and failure handling ────────────────────────────────────────

#[test]
fn late_orchestrator_tool_result_checkpoints_without_another_boundary() {
    let storage = RecordingStorage::new();
    let sm = seeded_manager(&storage);

    sm.add_tool_call(
        MessageSource::Human,
        None,
        "think".to_string(),
        "{}".to_string(),
        Some("call-1".to_string()),
    );
    storage.reset_snapshots();

    sm.begin_turn(TurnSource::User);
    sm.end_turn(TurnOutcome::Ok);
    assert_eq!(storage.saves(), 1, "end_turn writes its boundary");
    storage.reset_snapshots();

    sm.add_tool_result(
        MessageSource::Human,
        "think".to_string(),
        "{}".to_string(),
        "late result".to_string(),
        Some("call-1".to_string()),
    );

    assert_eq!(
        storage.saves(),
        1,
        "a late orchestrator result must checkpoint immediately"
    );
    let snap = storage.last_snapshot();
    assert!(
        contains_text(&snap, "late result"),
        "the late result must be durable without waiting for another boundary"
    );
}

#[test]
fn failed_checkpoint_logs_only_the_turn_continues_and_end_turn_retries() {
    let storage = RecordingStorage::new();
    let sm = seeded_manager(&storage);

    storage.fail_next_saves(1);
    sm.add_tool_call(
        MessageSource::Human,
        None,
        "delegate".to_string(),
        r#"{"role":"researcher","task":"find it"}"#.to_string(),
        Some("call-1".to_string()),
    );

    assert_eq!(
        storage.attempts(),
        1,
        "the tool call must attempt exactly one checkpoint"
    );
    assert_eq!(storage.failed(), 1, "that attempt must fail");
    assert_eq!(
        storage.saves(),
        0,
        "a failed checkpoint must not claim a durable snapshot"
    );

    // Failure is log-only: no user-visible warning row, and the live row stays.
    let live = sm.get_state().chat.messages;
    assert!(
        !live
            .iter()
            .any(|m| m.role == MessageRole::System && m.content.contains("Failed to save")),
        "a checkpoint failure must not add a System warning; only boundaries report"
    );
    assert!(
        live.iter()
            .any(|m| m.role == MessageRole::ToolCall && m.tool_name.as_deref() == Some("delegate")),
        "the tool-call row must survive the failed checkpoint in memory"
    );

    // The turn continues: the next orchestrator call checkpoints normally and
    // its full snapshot carries the previously failed row along.
    sm.add_tool_call(
        MessageSource::Human,
        None,
        "think".to_string(),
        "{}".to_string(),
        Some("call-2".to_string()),
    );
    assert_eq!(
        storage.saves(),
        1,
        "the turn must continue and the next tool call must checkpoint"
    );
    let after_second_call = storage.last_snapshot();
    assert_eq!(
        tool_call_count(&after_second_call),
        2,
        "the successful snapshot must carry the row whose earlier checkpoint failed"
    );

    // The next real boundary retries the whole snapshot and succeeds.
    sm.add_assistant_message("final reply".to_string());
    sm.begin_turn(TurnSource::User);
    sm.end_turn(TurnOutcome::Ok);

    assert_eq!(
        storage.saves(),
        2,
        "end_turn writes one more full snapshot after the failed checkpoint"
    );
    assert_eq!(storage.failed(), 1, "no further checkpoint failed");
    let snap = storage.last_snapshot();
    assert_eq!(tool_call_count(&snap), 2, "the boundary carries both calls");
    assert!(
        contains_text(&snap, "final reply"),
        "the retry carries the rest of the turn"
    );
    assert!(
        !contains_text(&snap, "Failed to save"),
        "a successful retry must not persist any warning text"
    );
    assert!(
        !sm.get_state()
            .chat
            .messages
            .iter()
            .any(|m| m.role == MessageRole::System && m.content.contains("Failed to save")),
        "a checkpoint failure must never surface as a System warning"
    );
}

#[test]
fn orchestrator_tool_turn_saves_exactly_three_snapshots() {
    let storage = RecordingStorage::new();
    let sm = seeded_manager(&storage);

    sm.add_assistant_message("thinking out loud".to_string());
    sm.add_tool_call(
        MessageSource::Human,
        None,
        "think".to_string(),
        "{}".to_string(),
        Some("call-1".to_string()),
    );
    sm.add_assistant_message("after the call".to_string());
    sm.add_tool_result(
        MessageSource::Human,
        "think".to_string(),
        "{}".to_string(),
        "tool output".to_string(),
        Some("call-1".to_string()),
    );
    sm.add_assistant_message("final answer".to_string());
    sm.begin_turn(TurnSource::User);
    sm.end_turn(TurnOutcome::Ok);

    assert_eq!(
        storage.saves(),
        3,
        "exactly the call checkpoint, the result checkpoint, and the end_turn boundary"
    );
    assert_eq!(
        storage.last_snapshot().messages.len(),
        6,
        "the boundary snapshot must hold every row of the turn (user + 3 assistant + call + result)"
    );
}

// ─── Persistence / load / swap serialization watchdog ────────────────────────

const CONCURRENT_ITERATIONS: usize = 60;
const CONCURRENT_FILLER_ROWS: usize = 120;
const WATCHDOG: Duration = Duration::from_secs(30);

fn build_marked_conversation(label: &str) -> Conversation {
    let mut conv = Conversation::new(
        label.to_string(),
        "openrouter".to_string(),
        "anthropic/claude-3.7-sonnet".to_string(),
        "/tmp".to_string(),
    );
    conv.add_user_message(format!("{label}-ONLY-MARKER"));
    for i in 0..CONCURRENT_FILLER_ROWS {
        conv.add_assistant_message(format!("{label}-filler-{i}"));
    }
    conv
}

/// Run one worker to completion, sending its error (if any) back. A panic is
/// converted into an error too, so the parent never blocks on a dropped
/// sender without a diagnosis.
fn spawn_worker<F>(tx: mpsc::Sender<Result<(), String>>, work: F)
where
    F: FnOnce() -> Result<(), String> + Send + 'static,
{
    std::thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
            .unwrap_or_else(|_| Err("worker panicked".to_string()));
        let _ = tx.send(result);
    });
}

fn drain_workers(rx: mpsc::Receiver<Result<(), String>>, count: usize) {
    let deadline = Instant::now() + WATCHDOG;
    for _ in 0..count {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => panic!("{e}"),
            Err(mpsc::RecvTimeoutError::Timeout) => panic!(
                "concurrent persistence watchdog timed out after {:?} — possible lock-order deadlock",
                WATCHDOG
            ),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                panic!("a persistence worker died without reporting (panic or process abort)")
            }
        }
    }
}

fn read_conversation(dir: &std::path::Path, id: Uuid) -> Conversation {
    let path = dir.join(format!("{id}.json"));
    let bytes =
        std::fs::read(&path).unwrap_or_else(|e| panic!("conversation file {id} must exist: {e}"));
    serde_json::from_slice(&bytes)
        .unwrap_or_else(|e| panic!("conversation file {id} must be valid JSON: {e}"))
}

#[test]
fn concurrent_flush_and_load_swaps_do_not_cross_project_conversations() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let storage = Arc::new(peakbot::FileStorage::new(dir.path().to_path_buf()).expect("storage"));

    let conv_a = build_marked_conversation("CONV-A");
    let conv_b = build_marked_conversation("CONV-B");
    storage.save(&conv_a).expect("seed A");
    storage.save(&conv_b).expect("seed B");

    let iface: Arc<dyn ConversationStorage> = storage.clone();
    let sm = StateManager::new_arc_with_storage(iface);
    sm.load_conversation(conv_a.id).expect("open A");

    let (tx, rx) = mpsc::channel();
    let mut workers = 0;

    // Two flushers on one mutex-guarded `flush_conversation` path:
    // `save_conversation` writes the full snapshot (`skip_if_empty = false`),
    // checkpoints pass `skip_if_empty = true`; both take the shared `persist` lock.
    for _ in 0..2 {
        let sm = Arc::clone(&sm);
        let tx = tx.clone();
        workers += 1;
        spawn_worker(tx, move || {
            for _ in 0..CONCURRENT_ITERATIONS {
                sm.save_conversation()
                    .map_err(|e| format!("concurrent save_conversation failed: {e}"))?;
            }
            Ok(())
        });
    }

    // One swapper: repeatedly flushes the outgoing conversation, loads the
    // other, and flushes again — exactly the load/swap critical region.
    {
        let sm = Arc::clone(&sm);
        let tx = tx.clone();
        let (a, b) = (conv_a.id, conv_b.id);
        workers += 1;
        spawn_worker(tx, move || {
            for i in 0..CONCURRENT_ITERATIONS {
                let target = if i % 2 == 0 { b } else { a };
                sm.load_conversation(target)
                    .map_err(|e| format!("concurrent load_conversation failed: {e}"))?;
            }
            Ok(())
        });
    }
    drop(tx);

    drain_workers(rx, workers);

    // Both files must parse and each must hold only its own rows. A flush that
    // projected the outgoing chat into the freshly loaded conversation would
    // leave the other conversation's marker in this file.
    let on_disk_a = read_conversation(dir.path(), conv_a.id);
    let on_disk_b = read_conversation(dir.path(), conv_b.id);

    assert_eq!(on_disk_a.id, conv_a.id, "A's file must keep A's id");
    assert_eq!(on_disk_b.id, conv_b.id, "B's file must keep B's id");
    assert!(
        contains_text(&on_disk_a, "CONV-A-ONLY-MARKER"),
        "A's file must retain A's rows"
    );
    assert!(
        !contains_text(&on_disk_a, "CONV-B"),
        "A's file must never contain B's rows (cross-conversation projection)"
    );
    assert!(
        contains_text(&on_disk_b, "CONV-B-ONLY-MARKER"),
        "B's file must retain B's rows"
    );
    assert!(
        !contains_text(&on_disk_b, "CONV-A"),
        "B's file must never contain A's rows (cross-conversation projection)"
    );
}

#[test]
fn concurrent_flush_and_reset_complete_without_deadlock_or_broken_json() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let storage = Arc::new(peakbot::FileStorage::new(dir.path().to_path_buf()).expect("storage"));

    let conv = build_marked_conversation("RESET-CONV");
    storage.save(&conv).expect("seed");

    let sm = StateManager::new_arc_with_storage(storage.clone());
    sm.load_conversation(conv.id).expect("open");

    let (tx, rx) = mpsc::channel();
    let mut workers = 0;

    for _ in 0..2 {
        let sm = Arc::clone(&sm);
        let tx = tx.clone();
        workers += 1;
        spawn_worker(tx, move || {
            for _ in 0..CONCURRENT_ITERATIONS {
                sm.save_conversation()
                    .map_err(|e| format!("concurrent save_conversation failed: {e}"))?;
            }
            Ok(())
        });
    }
    {
        let sm = Arc::clone(&sm);
        let tx = tx.clone();
        workers += 1;
        spawn_worker(tx, move || {
            for _ in 0..CONCURRENT_ITERATIONS {
                sm.reset_conversation_state();
            }
            Ok(())
        });
    }
    drop(tx);

    drain_workers(rx, workers);

    // A reset may legitimately leave the file empty (the live chat was
    // cleared and a later flush projected that empty state); what it must
    // never do is leave an unparseable file or fail the save.
    let on_disk = read_conversation(dir.path(), conv.id);
    assert_eq!(on_disk.id, conv.id, "the reset conversation keeps its id");
    assert!(
        on_disk.messages.iter().all(|m| match m {
            ConversationMessage::User { content, .. }
            | ConversationMessage::Assistant { content, .. } => {
                content.contains("RESET-CONV")
            }
            ConversationMessage::Summary { .. } => true,
            ConversationMessage::ToolCall { .. } | ConversationMessage::ToolResult { .. } => {
                false
            }
        }),
        "a reset/flush race must never leave foreign rows in this file"
    );
}
