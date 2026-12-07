//! Genuine process-death recovery for orchestrator tool-event checkpoints.
//!
//! A child process drives a real `StateManager` over a real `FileStorage` in a
//! tempdir and then calls `std::process::abort()` — no graceful teardown, no
//! `end_turn`, no flush on the way out. The parents reload the surviving file
//! and assert what the locked checkpoint contract guarantees:
//!
//! - after an orchestrator call is checkpointed, the call survives and the
//!   wire boundary answers it with the existing INTERRUPTED / unrecorded-result
//!   warning (side effects caveat included);
//! - after the result is checkpointed, both the call and the real result
//!   survive without any later boundary;
//! - sub-agent-only rows added after the last checkpoint may be lost while the
//!   already-checkpointed orchestrator rows survive.
//!
//! Pattern follows `tests/arena_cap.rs`: non-ignored parents spawn this test
//! binary as a child; the child-only test is `#[ignore]` so a direct run skips
//! it. No network, provider or external binary is involved.

#![cfg(all(feature = "host", unix))]

use peakbot::ui::app_state::MessageSource;
use peakbot::{Conversation, ConversationMessage, ConversationStorage, FileStorage, StateManager};
use std::path::Path;
use std::process::{Command, Output};
use tempfile::TempDir;

const CHILD_ENV: &str = "PEAKBOT_CHECKPOINT_CRASH_CHILD";
const MODE_ENV: &str = "PEAKBOT_CHECKPOINT_CRASH_MODE";
const DIR_ENV: &str = "PEAKBOT_CHECKPOINT_CRASH_DIR";
const CHILD_TEST: &str = "orchestrator_checkpoint_crash_child";

const ORCHESTRATOR_CALL_ID: &str = "call-orchestrator-1";
const SUB_PROSE_MARKER: &str = "SUBAGENT-ONLY-PROSE";
const SUB_RESULT_MARKER: &str = "SUBAGENT-ONLY-RESULT";
const REPORT_MARKER: &str = "DELEGATE-REPORT-SURVIVED";

fn run_child(mode: &str) -> (TempDir, Output) {
    let dir = TempDir::new().expect("child tempdir");
    let output = Command::new(std::env::current_exe().expect("test binary path"))
        .args([
            CHILD_TEST,
            "--exact",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_ENV, "1")
        .env(MODE_ENV, mode)
        .env(DIR_ENV, dir.path())
        .output()
        .expect("spawn the crash child process");

    assert!(
        !output.status.success(),
        "the `{mode}` child must die via abort, not exit cleanly; status: {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    (dir, output)
}

/// Reload the single conversation left behind by the child: a fresh
/// `StateManager` + `FileStorage` over the same directory, exactly what a
/// restart sees.
fn reload(dir: &Path) -> (std::sync::Arc<StateManager>, Conversation) {
    let storage = std::sync::Arc::new(
        FileStorage::new(dir.to_path_buf()).expect("reopen the child's storage dir"),
    );
    let summaries = storage.list().expect("list the surviving conversations");
    assert_eq!(
        summaries.len(),
        1,
        "the child must leave exactly one conversation behind, got {summaries:?}"
    );
    let id = summaries[0].id;

    let sm = StateManager::new_arc_with_storage(storage);
    sm.load_conversation(id)
        .expect("the surviving file must load after restart");
    let conv = sm
        .get_current_conversation()
        .expect("the reloaded conversation must be current");
    (sm, conv)
}

fn persisted_tool_results(conv: &Conversation) -> Vec<&ConversationMessage> {
    conv.messages
        .iter()
        .filter(|m| matches!(m, ConversationMessage::ToolResult { .. }))
        .collect()
}

fn persisted_has_text(conv: &Conversation, needle: &str) -> bool {
    conv.messages.iter().any(|m| match m {
        ConversationMessage::User { content, .. }
        | ConversationMessage::Assistant { content, .. }
        | ConversationMessage::Summary { content, .. } => content.contains(needle),
        ConversationMessage::ToolCall { arguments, .. } => arguments.contains(needle),
        ConversationMessage::ToolResult { result, .. } => result.contains(needle),
    })
}

fn persisted_call_ids(conv: &Conversation) -> Vec<Option<&str>> {
    conv.messages
        .iter()
        .filter_map(|m| match m {
            ConversationMessage::ToolCall { call_id, .. } => Some(call_id.as_deref()),
            _ => None,
        })
        .collect()
}

fn persisted_has_sub_agent_source(conv: &Conversation) -> bool {
    conv.messages.iter().any(|m| match m {
        ConversationMessage::User { source, .. }
        | ConversationMessage::Assistant { source, .. }
        | ConversationMessage::ToolCall { source, .. }
        | ConversationMessage::ToolResult { source, .. } => {
            matches!(source, MessageSource::SubAgent { .. })
        }
        ConversationMessage::Summary { .. } => false,
    })
}

/// The text of the wire ToolResult answering `call_id`, if the rebuilt history
/// carries one.
fn wire_tool_result_text(
    history: &[rig_core::completion::message::Message],
    call_id: &str,
) -> Option<String> {
    use rig_core::completion::message::{Message as RigMessage, ToolResultContent, UserContent};

    for message in history {
        let RigMessage::User { content } = message else {
            continue;
        };
        for part in content.iter() {
            let UserContent::ToolResult(result) = part else {
                continue;
            };
            if result.id != call_id {
                continue;
            }
            for content in result.content.iter() {
                if let ToolResultContent::Text(text) = content {
                    return Some(text.text.clone());
                }
            }
        }
    }
    None
}

// ─── Parent tests ─────────────────────────────────────────────────────────────

#[test]
fn abort_after_orchestrator_call_reloads_call_and_wire_answers_interrupted() {
    let (dir, _output) = run_child("call");
    let (sm, conv) = reload(dir.path());

    assert_eq!(
        persisted_call_ids(&conv),
        vec![Some(ORCHESTRATOR_CALL_ID)],
        "the orchestrator call checkpoint must survive a hard abort"
    );
    assert!(
        persisted_has_text(&conv, "opening message"),
        "the checkpoint must be the full snapshot, carrying the pre-existing rows too"
    );
    assert!(
        persisted_tool_results(&conv).is_empty(),
        "no result was ever recorded, so none may appear on disk"
    );

    let history = sm.get_agent_history();
    let answer = wire_tool_result_text(&history, ORCHESTRATOR_CALL_ID)
        .expect("the wire boundary must answer the orphaned call");
    assert!(
        answer.starts_with("INTERRUPTED: no result was recorded"),
        "the orphaned call must be answered with the UNRECORDED_RESULT warning, got: {answer}"
    );
    assert!(
        answer.contains("side effects may have happened"),
        "the INTERRUPTED warning must carry the side-effect caveat, got: {answer}"
    );
}

#[test]
fn abort_after_orchestrator_result_reloads_call_and_real_report_without_a_boundary() {
    let (dir, _output) = run_child("result");
    let (sm, conv) = reload(dir.path());

    assert_eq!(
        persisted_call_ids(&conv),
        vec![Some(ORCHESTRATOR_CALL_ID)],
        "the call checkpoint must survive a hard abort"
    );
    let results = persisted_tool_results(&conv);
    assert_eq!(
        results.len(),
        1,
        "the result checkpoint must survive a hard abort"
    );
    match results[0] {
        ConversationMessage::ToolResult {
            call_id, result, ..
        } => {
            assert_eq!(call_id.as_deref(), Some(ORCHESTRATOR_CALL_ID));
            assert!(
                result.contains(REPORT_MARKER),
                "the real delegate report must survive, got: {result}"
            );
        }
        other => panic!("expected a persisted ToolResult, got {other:?}"),
    }

    let history = sm.get_agent_history();
    let answer = wire_tool_result_text(&history, ORCHESTRATOR_CALL_ID)
        .expect("the wire must carry the recorded result");
    assert!(
        answer.contains(REPORT_MARKER),
        "the wire must carry the real result, not an INTERRUPTED synthesis, got: {answer}"
    );
    assert!(
        !answer.contains("no result was recorded"),
        "a recorded result must not be replaced by the INTERRUPTED warning"
    );
}

#[test]
fn abort_after_sub_agent_rows_loses_only_rows_added_after_the_last_checkpoint() {
    let (dir, _output) = run_child("subagent_only");
    let (_sm, conv) = reload(dir.path());

    assert_eq!(
        persisted_call_ids(&conv),
        vec![Some(ORCHESTRATOR_CALL_ID)],
        "the last orchestrator checkpoint must survive the abort"
    );
    assert!(
        !persisted_has_text(&conv, SUB_PROSE_MARKER)
            && !persisted_has_text(&conv, SUB_RESULT_MARKER),
        "sub-agent-only rows added after the last checkpoint are the accepted loss"
    );
    assert!(
        !persisted_has_sub_agent_source(&conv),
        "no sub-agent row may reach the durable snapshot before an orchestrator checkpoint"
    );
}

// ─── Child fixture ───────────────────────────────────────────────────────────

/// Spawned only by the parents above. Drives the real `StateManager` and
/// aborts; asserts nothing after the abort, so the parent owns verification.
#[test]
#[ignore = "spawned out-of-process by the non-ignored orchestrator checkpoint crash parents"]
fn orchestrator_checkpoint_crash_child() {
    assert_eq!(
        std::env::var(CHILD_ENV).as_deref(),
        Ok("1"),
        "this test is a child-process fixture"
    );
    let mode = std::env::var(MODE_ENV).expect("child mode");
    let dir = std::env::var(DIR_ENV).expect("child storage dir");

    let storage: std::sync::Arc<dyn ConversationStorage> = std::sync::Arc::new(
        FileStorage::new(std::path::PathBuf::from(dir)).expect("child storage"),
    );
    let sm = StateManager::new_arc_with_storage(storage);
    sm.create_conversation(
        "Crash fixture".to_string(),
        "openrouter".to_string(),
        "anthropic/claude-3.7-sonnet".to_string(),
        "/tmp".to_string(),
    );
    // The opening user message is the baseline snapshot: it must survive every
    // abort even if the checkpoint under test never lands.
    sm.add_user_message("opening message".to_string());

    let delegate_args = r#"{"role":"researcher","task":"find the answer"}"#.to_string();
    sm.add_tool_call(
        MessageSource::Human,
        None,
        "delegate".to_string(),
        delegate_args.clone(),
        Some(ORCHESTRATOR_CALL_ID.to_string()),
    );

    match mode.as_str() {
        "call" => {
            // The call checkpoint is the last write before the abort.
        }
        "result" => {
            sm.add_tool_result(
                MessageSource::Human,
                "delegate".to_string(),
                delegate_args,
                format!("the sub-agent reported: {REPORT_MARKER}"),
                Some(ORCHESTRATOR_CALL_ID.to_string()),
            );
        }
        "subagent_only" => {
            let role = MessageSource::SubAgent {
                role: "researcher".to_string(),
            };
            sm.add_assistant_message_sourced(role.clone(), SUB_PROSE_MARKER.to_string());
            sm.add_tool_call(
                role.clone(),
                None,
                "think".to_string(),
                "{}".to_string(),
                Some("sub-call-1".to_string()),
            );
            sm.add_tool_result(
                role,
                "think".to_string(),
                "{}".to_string(),
                SUB_RESULT_MARKER.to_string(),
                Some("sub-call-1".to_string()),
            );
        }
        other => panic!("unknown child mode `{other}`"),
    }

    // Hard process death: no end_turn, no teardown flush, no destructors.
    std::process::abort();
}
