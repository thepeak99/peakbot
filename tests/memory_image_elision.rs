//! Persistence contract for the image-payload elision fix (W1/W2).
//!
//! `Conversation::Message::ToolResult` carries the `ImageRef`s that let an
//! elided row keep its picture; the `StateManager` seams elide only rows
//! outside the orchestrator's live context. These tests go through the public
//! APIs (`StateManager`, `FileStorage`, serde JSON), independent of the
//! private `ChatMessage` seams.

use peakbot::image_cache::{self, ImageRef};
use peakbot::state::StateManager;
use peakbot::ui::app_state::{AppState, ChatMessage, MessageSource};
use peakbot::{Conversation, ConversationStorage, FileStorage};
use serde_json::{Value, json};
use std::sync::Arc;
use tempfile::TempDir;
use uuid::Uuid;

const VIEW_IMAGE: &str = "view_image";
const NOTICE_PREFIX: &str = "[image not retained in the transcript: ";

fn spill_png(tag: &str) -> ImageRef {
    let bytes = format!("peakbot-memory-elision-{tag}-{}", Uuid::new_v4()).into_bytes();
    image_cache::spill(
        &bytes,
        rig_core::completion::message::ImageMediaType::PNG,
        &format!("{tag}.png"),
    )
    .expect("spill must succeed into the real cache")
}

fn remove_cache_entry(id: &str) {
    if let Some(p) = image_cache::path_for(id) {
        let _ = std::fs::remove_file(p);
    } else {
        let _ = std::fs::remove_file(image_cache::dir().join(id));
    }
}

fn base64_encode(bytes: &[u8]) -> String {
    base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes)
}

fn image_result(image_ref: &ImageRef, data: &str) -> String {
    json!({ "type": "image", "data": data, "mimeType": "image/png",
            "image_ref": image_ref })
    .to_string()
}

/// A manager with one fresh conversation plus its id and storage dir.
fn fixture(name: &str) -> (TempDir, Arc<StateManager>, Uuid) {
    let dir = TempDir::new().unwrap();
    let storage: Arc<dyn ConversationStorage> =
        Arc::new(FileStorage::new(dir.path().to_path_buf()).unwrap());
    let sm = StateManager::new_arc_with_storage(storage);
    sm.create_conversation(name.into(), "p".into(), "m".into(), String::new());
    let id = sm.get_current_conversation_id().expect("conversation id");
    (dir, sm, id)
}

fn tool_result_row<'a>(state: &'a AppState, call_id: &str) -> &'a ChatMessage {
    state
        .chat
        .messages
        .iter()
        .find(|m| m.call_id.as_deref() == Some(call_id) && m.tool_result.is_some())
        .expect("tool result row")
}

fn disk_json(dir: &TempDir, id: Uuid) -> Value {
    let text = std::fs::read_to_string(dir.path().join(format!("{id}.json")))
        .expect("persisted conversation file");
    serde_json::from_str(&text).expect("persisted JSON parses")
}

fn persisted_row<'a>(conv: &'a Value, call_id: &str) -> &'a Value {
    conv["messages"]
        .as_array()
        .expect("messages array")
        .iter()
        .find(|m| m["role"] == "ToolResult" && m["call_id"] == call_id)
        .expect("persisted ToolResult")
}

/// Inject the persisted `images` field (and `compacted`) into the single
/// ToolResult row of a serialized conversation, exercising `#[serde(default)]`.
fn inject_images(value: &mut Value, images: &[ImageRef], compacted: bool) {
    let msg = value["messages"]
        .as_array_mut()
        .expect("messages array")
        .iter_mut()
        .find(|m| m["role"] == "ToolResult")
        .expect("a ToolResult row");
    msg["compacted"] = json!(compacted);
    msg["images"] = serde_json::to_value(images).expect("ImageRef serializes");
}

#[test]
fn subagent_view_image_add_is_elided_in_state_and_on_disk_with_ref() {
    let (dir, sm, id) = fixture("sub");
    let r = spill_png("subagent");
    let payload = image_result(&r, &"A".repeat(2_000_000));
    sm.add_tool_result(
        MessageSource::SubAgent {
            role: "mid".to_string(),
        },
        VIEW_IMAGE.to_string(),
        r#"{"path":"subagent.png"}"#.to_string(),
        payload,
        Some("img-1".to_string()),
    );

    let state = sm.get_state();
    let row = tool_result_row(&state, "img-1");
    assert!(
        row.tool_result.as_ref().is_some_and(|s| s.len() < 512),
        "a sub-agent view_image row must be elided before broadcast"
    );
    assert_eq!(row.images, vec![r.clone()]);

    // Rows reach disk at a persistence boundary; snapshot explicitly here.
    sm.save_conversation().expect("save conversation");
    let disk = disk_json(&dir, id);
    let persisted = persisted_row(&disk, "img-1");
    let raw_marker = "A".repeat(10_000);
    assert!(
        !disk.to_string().contains(raw_marker.as_str()),
        "the persisted file must not contain the raw base64 payload"
    );
    assert!(
        persisted["result"].as_str().unwrap_or_default().len() < 512,
        "the persisted row must be the elided notice"
    );
    assert_eq!(persisted["images"][0]["id"], json!(r.id));

    remove_cache_entry(&r.id);
}

#[test]
fn live_orchestrator_view_image_stays_raw_and_persists_its_ref_across_reload() {
    let (dir, sm, id) = fixture("live");
    let r = spill_png("live");
    let payload = image_result(&r, &"A".repeat(2_000_000));
    sm.add_tool_call(
        MessageSource::Human,
        None,
        VIEW_IMAGE.to_string(),
        r#"{"path":"live.png"}"#.to_string(),
        Some("img-live".to_string()),
    );
    sm.add_tool_result(
        MessageSource::Human,
        VIEW_IMAGE.to_string(),
        r#"{"path":"live.png"}"#.to_string(),
        payload.clone(),
        Some("img-live".to_string()),
    );

    let state = sm.get_state();
    let row = tool_result_row(&state, "img-live");
    assert_eq!(
        row.tool_result.as_deref(),
        Some(payload.as_str()),
        "a live orchestrator row keeps its payload"
    );
    assert_eq!(row.images, vec![r.clone()]);

    // Rows reach disk at a persistence boundary; snapshot explicitly here.
    sm.save_conversation().expect("save conversation");
    let disk = disk_json(&dir, id);
    let persisted = persisted_row(&disk, "img-live");
    assert_eq!(
        persisted["result"].as_str(),
        Some(payload.as_str()),
        "the live row must persist raw"
    );
    assert_eq!(persisted["images"][0]["id"], json!(r.id));

    // Fresh manager: reload restores the ref AND the raw payload (no elision).
    let storage: Arc<dyn ConversationStorage> =
        Arc::new(FileStorage::new(dir.path().to_path_buf()).unwrap());
    let sm2 = StateManager::new_arc_with_storage(storage);
    sm2.load_conversation(id).expect("reload");
    let loaded_state = sm2.get_state();
    let loaded = tool_result_row(&loaded_state, "img-live");
    assert_eq!(
        loaded.tool_result.as_deref(),
        Some(payload.as_str()),
        "a live row must survive reload byte-identical"
    );
    assert_eq!(loaded.images, vec![r.clone()]);

    sm2.add_user_message("describe it".to_string());
    let wire_has_image = sm2.get_agent_history().iter().any(|m| match m {
        rig_core::completion::message::Message::User { content } => content.iter().any(|c| {
            matches!(c, rig_core::completion::message::UserContent::ToolResult(tr)
                if matches!(tr.content.first(),
                    rig_core::completion::message::ToolResultContent::Image(_)))
        }),
        _ => false,
    });
    assert!(
        wire_has_image,
        "the live row must still reconstruct as an image on the wire after reload"
    );

    remove_cache_entry(&r.id);
}

#[test]
fn persisted_image_refs_roundtrip_through_file_storage_and_empty_images_is_omitted() {
    // A non-empty `images` array survives FileStorage save/load.
    let dir = TempDir::new().unwrap();
    let storage = FileStorage::new(dir.path().to_path_buf()).unwrap();
    let r = spill_png("roundtrip");
    let mut conv = Conversation::new("roundtrip".into(), "p".into(), "m".into(), String::new());
    conv.add_user_message("look".into());
    conv.add_tool_result(
        VIEW_IMAGE.into(),
        r#"{"path":"roundtrip.png"}"#.into(),
        image_result(&r, &base64_encode(b"roundtrip payload")),
        Some("img-rt".into()),
    );
    let mut value = serde_json::to_value(&conv).expect("serialize");
    inject_images(&mut value, std::slice::from_ref(&r), false);
    let conv: Conversation = serde_json::from_value(value).expect("injected JSON parses");
    storage.save(&conv).expect("save");
    let loaded = storage.load(conv.id).expect("load");
    let loaded_value = serde_json::to_value(&loaded).expect("ser");
    assert_eq!(
        persisted_row(&loaded_value, "img-rt")["images"][0]["id"],
        json!(r.id),
        "a non-empty images array must survive FileStorage save/load"
    );
    remove_cache_entry(&r.id);

    // An empty `images` Vec omits the key and round-trips byte-identically.
    let mut conv = Conversation::new("empty".into(), "p".into(), "m".into(), String::new());
    conv.add_user_message("look".into());
    conv.add_tool_result(
        "bash".into(),
        r#"{"command":"ls"}"#.into(),
        "file1.txt".into(),
        Some("bash-1".into()),
    );
    conv.add_tool_result(
        VIEW_IMAGE.into(),
        r#"{"path":"no-ref.png"}"#.into(),
        r#"{"type":"image","data":"AAAA","mimeType":"image/png"}"#.into(),
        Some("img-empty".into()),
    );

    let json = serde_json::to_string(&conv).expect("serialize");
    assert!(
        !json.contains("\"images\""),
        "an empty images Vec must not add an `images` key; got: {json}"
    );
    let parsed: Conversation = serde_json::from_str(&json).expect("legacy-shaped JSON parses");
    assert_eq!(
        serde_json::to_string(&parsed).expect("reserialize"),
        json,
        "a conversation without image refs must round-trip byte-identically"
    );
}

#[test]
fn load_elides_nonlive_rows_without_saving_or_bumping_history_epoch() {
    let dir = TempDir::new().unwrap();
    let storage = FileStorage::new(dir.path().to_path_buf()).unwrap();
    let r = spill_png("load");
    let mut conv = Conversation::new("load".into(), "p".into(), "m".into(), String::new());
    conv.history_epoch = 42;
    conv.add_user_message("look".into());
    conv.add_tool_result(
        VIEW_IMAGE.into(),
        r#"{"path":"load.png"}"#.into(),
        image_result(&r, &"A".repeat(2_000_000)),
        Some("img-load".into()),
    );

    let mut value = serde_json::to_value(&conv).expect("serialize");
    inject_images(&mut value, std::slice::from_ref(&r), true);
    let id = conv.id;
    let path = storage.storage_dir().join(format!("{id}.json"));
    std::fs::write(
        &path,
        serde_json::to_vec_pretty(&value).expect("pretty JSON"),
    )
    .expect("write conversation");
    let before = std::fs::read(&path).expect("read before load");

    let sm = StateManager::new_arc_with_storage(Arc::new(storage));
    sm.load_conversation(id).expect("load");

    let loaded_state = sm.get_state();
    let row = tool_result_row(&loaded_state, "img-load");
    assert!(
        row.tool_result
            .as_deref()
            .is_some_and(|s| s.starts_with(NOTICE_PREFIX) && s.len() < 512),
        "a non-live row whose persisted ref resolves must be elided on load"
    );
    assert_eq!(row.images, vec![r.clone()]);

    assert_eq!(
        std::fs::read(&path).expect("read after load"),
        before,
        "load must never auto-save the conversation"
    );
    assert_eq!(
        sm.get_current_conversation()
            .expect("current")
            .history_epoch,
        42,
        "load must not bump history_epoch"
    );
    assert_eq!(
        sm.get_state().history_epoch,
        42,
        "the AppState mirror must carry the loaded epoch"
    );

    remove_cache_entry(&r.id);
}
