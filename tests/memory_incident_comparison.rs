//! Manual, ignored comparison harness for the 2026-11-27 memory incident.
//!
//! Run with:
//!   PEAKBOT_INCIDENT_TRANSCRIPT=/var/home/exe/peakbot-mem-cmp/incident.json \
//!   PEAKBOT_INCIDENT_OUTPUT=/var/home/exe/peakbot-mem-cmp/comparison.json \
//!   cargo test --test memory_incident_comparison -- --ignored --nocapture
//!
//! Loads the transcript through the real public load path (which may spill
//! healed legacy refs into the normal image cache) and reports input/output
//! sizes plus elision/ref deltas. No allocator statistics, no app boot.

use peakbot::image_cache;
use peakbot::state::StateManager;
use peakbot::ui::app_state::MessageRole;
use peakbot::{Conversation, ConversationMessage, ConversationStorage, FileStorage};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;

const NOTICE_PREFIX: &str = "[image not retained in the transcript: ";

#[derive(Default)]
struct Stats {
    rows: usize,
    tool_result_bytes: usize,
    view_image_bytes: usize,
    view_image_rows: usize,
    elided_rows: usize,
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn content_hash(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

#[test]
#[ignore = "manual incident comparison; set PEAKBOT_INCIDENT_TRANSCRIPT"]
fn incident_transcript_before_after_payload_comparison() {
    let Ok(input_path) = std::env::var("PEAKBOT_INCIDENT_TRANSCRIPT") else {
        eprintln!("PEAKBOT_INCIDENT_TRANSCRIPT unset — nothing to compare");
        return;
    };
    let input_path = std::path::PathBuf::from(input_path);
    let input_bytes = std::fs::read(&input_path).expect("read incident transcript");
    let input_sha256 = sha256_hex(&input_bytes);
    let input_size = input_bytes.len();

    let input: Conversation =
        serde_json::from_slice(&input_bytes).expect("incident transcript parses as Conversation");
    let id = input.id;
    let input_epoch = input.history_epoch;

    let mut input_stats = Stats::default();
    let mut input_results: HashMap<String, u64> = HashMap::new();
    for message in &input.messages {
        input_stats.rows += 1;
        let ConversationMessage::ToolResult {
            tool_name,
            result,
            call_id,
            ..
        } = message
        else {
            continue;
        };
        input_stats.tool_result_bytes += result.len();
        if tool_name == "view_image" {
            input_stats.view_image_rows += 1;
            input_stats.view_image_bytes += result.len();
        }
        if result.starts_with(NOTICE_PREFIX) {
            input_stats.elided_rows += 1;
        }
        if let Some(call_id) = call_id {
            input_results.insert(call_id.clone(), content_hash(result));
        }
    }
    drop(input);

    let dir = tempfile::tempdir().expect("temp storage");
    let storage = FileStorage::new(dir.path().to_path_buf()).expect("file storage");
    let conversation_path = storage.storage_dir().join(format!("{id}.json"));
    std::fs::write(&conversation_path, &input_bytes).expect("stage the transcript");
    drop(input_bytes);

    let storage: Arc<dyn ConversationStorage> = Arc::new(storage);
    let sm = StateManager::new_arc_with_storage(storage);
    sm.load_conversation(id).expect("load incident transcript");
    let state = sm.get_state();

    let mut output_stats = Stats::default();
    let mut rows_without_refs_after = 0usize;
    let mut rows_with_unresolved_refs_after = 0usize;
    let mut raw_payload_changed_rows = 0usize;
    let mut non_image_changes = 0usize;
    for message in &state.chat.messages {
        if message.role != MessageRole::ToolResult {
            continue;
        }
        let Some(tool_result) = message.tool_result.as_deref() else {
            continue;
        };
        output_stats.rows += 1;
        output_stats.tool_result_bytes += tool_result.len();
        if tool_result.starts_with(NOTICE_PREFIX) {
            output_stats.elided_rows += 1;
        }
        let is_view_image = message.tool_name.as_deref() == Some("view_image");
        if is_view_image {
            output_stats.view_image_rows += 1;
            output_stats.view_image_bytes += tool_result.len();
            if message.images.is_empty() {
                rows_without_refs_after += 1;
            }
            // A retained ref that does not resolve to a cache file proves the
            // row's raw payload is the only copy — must stay 0 after load.
            if message
                .images
                .iter()
                .any(|r| image_cache::path_for(&r.id).is_none())
            {
                rows_with_unresolved_refs_after += 1;
            }
        }
        if let Some(call_id) = &message.call_id
            && input_results
                .get(call_id)
                .is_some_and(|before| *before != content_hash(tool_result))
        {
            raw_payload_changed_rows += 1;
            if !is_view_image {
                non_image_changes += 1;
            }
        }
    }

    // Deterministic fingerprint over the *displayed* `(call_id, content)` of
    // every view_image row, read from the loaded AppState (post-load). Sorted
    // so a baseline report and a fixed report compare directly; display is
    // never inferred from the raw persisted JSON.
    let mut view_image_display: Vec<(String, String)> = state
        .chat
        .messages
        .iter()
        .filter(|m| m.tool_name.as_deref() == Some("view_image"))
        .map(|m| (m.call_id.clone().unwrap_or_default(), m.content.clone()))
        .collect();
    view_image_display.sort();
    let display_fingerprint = sha256_hex(
        &serde_json::to_vec(&view_image_display).expect("serialize view_image display rows"),
    );

    let output_chat_bytes = serde_json::to_vec(&state.chat)
        .expect("serialize AppState chat")
        .len();
    let persisted_after = std::fs::read(&conversation_path).expect("read persisted transcript");
    let persisted_file_unchanged = sha256_hex(&persisted_after) == input_sha256;
    let report = json!({
        "input_path": input_path.display().to_string(),
        "input_sha256": input_sha256,
        "input_bytes": input_size,
        "appstate_chat_bytes_after_load": output_chat_bytes,
        "input_messages": input_stats.rows,
        "output_tool_result_rows": output_stats.rows,
        "input_tool_result_bytes": input_stats.tool_result_bytes,
        "output_tool_result_bytes": output_stats.tool_result_bytes,
        "input_view_image_rows": input_stats.view_image_rows,
        "output_view_image_rows": output_stats.view_image_rows,
        "input_view_image_bytes": input_stats.view_image_bytes,
        "output_view_image_bytes": output_stats.view_image_bytes,
        "input_elided_rows": input_stats.elided_rows,
        "output_elided_rows": output_stats.elided_rows,
        "rows_without_refs_after": rows_without_refs_after,
        "rows_with_unresolved_refs_after": rows_with_unresolved_refs_after,
        "raw_payload_changed_rows": raw_payload_changed_rows,
        "non_image_changes": non_image_changes,
        "display_fingerprint": display_fingerprint,
        "history_epoch_before": input_epoch,
        "history_epoch_after": state.history_epoch,
        "persisted_file_unchanged": persisted_file_unchanged,
        "persisted_file_bytes": persisted_after.len(),
    });

    let output_path = std::env::var("PEAKBOT_INCIDENT_OUTPUT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| input_path.with_file_name("comparison.json"));
    std::fs::write(
        &output_path,
        serde_json::to_vec_pretty(&report).expect("serialize comparison"),
    )
    .expect("write comparison JSON");
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
}
