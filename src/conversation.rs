//! Conversation persistence - data structures for storing conversation history.

use std::collections::BTreeMap;

use crate::ui::app_state::MessageSource;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Metadata about a conversation (stats, etc.)
///
/// Token + cost fields use `#[serde(default)]` so conversations saved before
/// stats persistence existed (only `message_count`) still deserialize cleanly
/// — they just come back with zeros, which is the right answer for them.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationMetadata {
    /// Number of messages in the conversation
    #[serde(default)]
    pub message_count: usize,
    /// Input tokens from the last request (mirrors SessionStats — overwritten,
    /// not accumulated; doubles as the live context-size indicator on resume)
    #[serde(default)]
    pub total_input_tokens: u64,
    /// Output tokens from the last request (mirrors SessionStats — overwritten)
    #[serde(default)]
    pub total_output_tokens: u64,
    /// Cumulative number of API calls across the conversation
    #[serde(default)]
    pub total_api_calls: u64,
    /// Cumulative cost in USD across the conversation
    #[serde(default)]
    pub total_cost: f64,
    /// Per-lane stats snapshot (orchestrator + sub-agent roles). `#[serde(default)]`
    /// so pre-pipeline files load with an empty breakdown — the right answer for
    /// them. Every field accumulates over the conversation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lanes: Vec<LaneMetadata>,
    /// Orchestrator-lane input tokens of the last orchestrator request — kept
    /// lane-scoped on disk so a sub-agent turn persisted mid-delegation can't
    /// blind the context meter on /load. `None` for pre-fix files; the load
    /// path falls back to `total_input_tokens` in that case.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_orchestrator_input_tokens: Option<u64>,
}

/// One persisted per-lane stats bucket. Serializable mirror of the hooks'
/// `LaneStats`, kept in the metadata layer so persistence has no dependency on
/// the non-serde runtime type.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LaneMetadata {
    pub lane: String,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub api_calls: u64,
    #[serde(default)]
    pub cost: f64,
}

impl Default for ConversationMetadata {
    fn default() -> Self {
        Self {
            message_count: 0,
            total_input_tokens: 0,
            total_output_tokens: 0,
            total_api_calls: 0,
            total_cost: 0.0,
            lanes: Vec::new(),
            last_orchestrator_input_tokens: None,
        }
    }
}

/// A message in the conversation history.
///
/// `compacted` marks a message that compaction hid from the LLM in a
/// prior session; persisted so a reload restores the compacted state
/// instead of resurrecting the full history (#59). `serde(default)`
/// keeps pre-compaction files loading as `false`.
///
/// `source` records the producing lane (orchestrator vs a pipeline
/// `SubAgent { role }`, or a `bash_bg` `Background` turn). It mirrors
/// `ChatMessage::source` byte-for-byte: `#[serde(default,
/// skip_serializing_if = "MessageSource::is_human")]` so every
/// pre-lane file loads as `Human` and Human turns stay byte-identical
/// on disk. `Summary` carries no source — a compaction summary is
/// always an orchestrator artefact.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "role")]
pub enum Message {
    /// User message
    User {
        /// Message content
        content: String,
        /// File attachments — references to immutable stored files (see
        /// `crate::attachments`). `#[serde(default)]` keeps pre-uploads
        /// files loading; the skip keeps text-only rows byte-identical on
        /// disk (the `persist_byte_identical` contract).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<crate::attachments::Attachment>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        compacted: bool,
        #[serde(default, skip_serializing_if = "MessageSource::is_human")]
        source: MessageSource,
        /// Timestamp when message was sent
        timestamp: DateTime<Utc>,
    },
    /// Assistant (AI) message
    Assistant {
        /// Message content
        content: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        compacted: bool,
        #[serde(default, skip_serializing_if = "MessageSource::is_human")]
        source: MessageSource,
        /// Lossless Anthropic-style thinking blocks captured with this
        /// assistant turn. Replayed verbatim at the wire boundary by
        /// `StateManager::get_agent_history`. Pre-existing conversation
        /// files (no `thinking` key) deserialise to `vec![]`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        thinking: Vec<crate::reasoning::ThinkingBlock>,
        /// Timestamp when message was generated
        timestamp: DateTime<Utc>,
        /// The model response that produced this row — mirrors
        /// [`crate::ui::app_state::ChatMessage::response_id`]. `None` for
        /// every pre-existing file; such rows never replay reasoning.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response_id: Option<u64>,
    },
    /// Tool invocation (captures what the model asked the tool to do)
    ToolCall {
        /// Name of the tool being called
        tool_name: String,
        /// Arguments passed to the tool (JSON string)
        arguments: String,
        /// Tool call ID for correlating calls with results
        #[serde(skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        compacted: bool,
        #[serde(default, skip_serializing_if = "MessageSource::is_human")]
        source: MessageSource,
        /// Lossless Anthropic-style thinking blocks captured with the response
        /// that requested this tool call — mirrors [`Message::Assistant`], and
        /// is what makes reasoning survive `/load` on tool-call turns. Absent
        /// in pre-existing files → `vec![]`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        thinking: Vec<crate::reasoning::ThinkingBlock>,
        /// Timestamp when tool was called
        timestamp: DateTime<Utc>,
        /// The model response that requested this tool call — mirrors
        /// [`crate::ui::app_state::ChatMessage::response_id`]. `None` for
        /// every pre-existing file; such rows never replay reasoning.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response_id: Option<u64>,
    },
    /// Tool execution result
    ToolResult {
        /// Name of the tool that was executed
        tool_name: String,
        /// Arguments that were passed to the tool
        arguments: String,
        /// Tool execution result (or error message)
        result: String,
        /// Tool call ID for correlating calls with results
        #[serde(skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        compacted: bool,
        #[serde(default, skip_serializing_if = "MessageSource::is_human")]
        source: MessageSource,
        /// Image refs this result produced (view_image). Persists so a
        /// reloaded row can show the picture even when the base64
        /// payload is elided.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<crate::image_cache::ImageRef>,
        /// Timestamp when tool was executed
        timestamp: DateTime<Utc>,
    },
    /// Compaction summary inserted at the boundary; the live stand-in for
    /// the hidden region, never `compacted` itself.
    Summary {
        /// The summary text produced by the compaction model
        content: String,
        /// Timestamp when the summary was generated
        timestamp: DateTime<Utc>,
    },
}

impl Message {
    /// Create a new user message
    pub fn user(content: String) -> Self {
        Message::User {
            content,
            attachments: Vec::new(),
            compacted: false,
            source: MessageSource::Human,
            timestamp: Utc::now(),
        }
    }

    /// Create a new assistant message
    pub fn assistant(content: String) -> Self {
        Message::Assistant {
            content,
            compacted: false,
            source: MessageSource::Human,
            thinking: Vec::new(),
            timestamp: Utc::now(),
            response_id: None,
        }
    }

    /// Create a new assistant message carrying captured thinking blocks.
    pub fn assistant_with_thinking(
        content: String,
        thinking: Vec<crate::reasoning::ThinkingBlock>,
    ) -> Self {
        Message::Assistant {
            content,
            compacted: false,
            source: MessageSource::Human,
            thinking,
            timestamp: Utc::now(),
            response_id: None,
        }
    }

    /// Create a new tool call message
    ///
    /// Thinking blocks are attached by `sync_to_conversation` (which builds the
    /// variant directly); callers of this constructor have none to give.
    pub fn tool_call(tool_name: String, arguments: String, call_id: Option<String>) -> Self {
        Message::ToolCall {
            tool_name,
            arguments,
            call_id,
            compacted: false,
            source: MessageSource::Human,
            thinking: Vec::new(),
            timestamp: Utc::now(),
            response_id: None,
        }
    }

    /// Create a new tool result message
    pub fn tool_result(
        tool_name: String,
        arguments: String,
        result: String,
        call_id: Option<String>,
    ) -> Self {
        // Derive refs from the payload exactly like `ChatMessage::tool_result`:
        // a fresh `view_image` result carries its `image_ref` on the wire.
        let images = if tool_name == crate::tools::view_image::NAME {
            crate::tools::view_image::image_ref_from_output(&result)
                .into_iter()
                .collect()
        } else {
            Vec::new()
        };
        Message::ToolResult {
            tool_name,
            arguments,
            result,
            call_id,
            compacted: false,
            source: MessageSource::Human,
            images,
            timestamp: Utc::now(),
        }
    }

    /// Get the content of the message
    pub fn content(&self) -> &str {
        match self {
            Message::User { content, .. } => content,
            Message::Assistant { content, .. } => content,
            Message::Summary { content, .. } => content,
            Message::ToolResult { result, .. } => result,
            Message::ToolCall { .. } => "",
        }
    }
}

/// Largest integer JavaScript can represent exactly. The epoch crosses the
/// wire as a JSON number and is compared by the SPA, so a full `u64` would be
/// silently rounded and every cursor would fail validation.
pub(crate) const MAX_JS_SAFE_EPOCH: u64 = (1u64 << 53) - 1;

/// A non-zero, JS-safe lineage token. Random (`uuid` v4) rather than a counter
/// so two conversations created on different devices can never collide.
fn fresh_history_epoch() -> u64 {
    loop {
        let epoch = (Uuid::new_v4().as_u128() as u64) & MAX_JS_SAFE_EPOCH;
        if epoch != 0 {
            return epoch;
        }
    }
}

/// A complete conversation with metadata.
///
/// **Stable identity:** `(provider_name, model)` is the persisted
/// re-activation key for `/load`. Aliases are mutable user handles in
/// `config.yaml` and are deliberately NOT stored — the wire identity
/// is what was actually sent to the API and is what survives config
/// renames. See [`crate::config::ModelRegistry::find_by_wire_id`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Conversation {
    /// Unique identifier for this conversation
    pub id: Uuid,
    /// Durable lineage token for delta cursors. Minted fresh on create and
    /// replaced on every wholesale message rewrite (compaction, clear, load
    /// adopts the loaded one). Normal appends never change it. `0` is the
    /// legacy-file default and can never be minted.
    #[serde(default)]
    pub history_epoch: u64,
    /// Human-readable name for the conversation (set at creation time)
    pub name: String,
    /// Auto-generated short title for the conversation (set after first response).
    /// Displayed in /conversations listing. `None` until generated.
    #[serde(default)]
    pub title: Option<String>,
    /// True while `title` is the local, LLM-free title derived from the
    /// conversation's opening message. Means exactly: an LLM-generated title
    /// is still owed. Cleared for good by the LLM upgrade and by /rename.
    #[serde(default)]
    pub title_provisional: bool,
    /// When the conversation was created
    pub created_at: DateTime<Utc>,
    /// When the conversation was last updated
    pub updated_at: DateTime<Utc>,
    /// Message history
    pub messages: Vec<Message>,
    /// Provider name (informational handle from the providers list,
    /// e.g. `"openrouter"`, `"patchnotes"`). Together with `model`,
    /// forms the wire-id pair used by `/load` to re-activate the
    /// model. Defaults to empty for pre-v5 files; those then fail
    /// `find_by_wire_id` and surface as `⚠ unavailable`.
    #[serde(default)]
    pub provider_name: String,
    /// Wire id of the model used (e.g. `anthropic/claude-3.7-sonnet`).
    pub model: String,
    /// Working directory this conversation was rooted in. A third axis
    /// of conversation identity alongside `(provider_name, model)`:
    /// `/cd` rewrites it, `/load` re-activates it (best-effort — a path
    /// that no longer exists is skipped with a warning). Defaults to
    /// empty for pre-cwd files, which then simply don't chdir on load.
    #[serde(default)]
    pub cwd: String,
    /// Additional metadata (token count, cost, etc.)
    pub metadata: ConversationMetadata,
    /// Todo list persisted with this conversation
    #[serde(default)]
    pub todos: crate::tools::todo::TodoList,
    /// The agent (within `profile`) this conversation is bound to. Pre-0.24
    /// files stored the pipeline name under `pipeline`; the alias loads it as
    /// the agent name (migration names each pipeline's agent after it), and a
    /// new save always writes `agent`. The legacy `subagents_enabled` key is
    /// ignored on load.
    #[serde(default, alias = "pipeline", skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// The config profile this conversation runs under. Same lifecycle as
    /// `agent`: chosen before the first turn, carried over by `/new`,
    /// re-applied by `/load`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Subagent model overrides of the bound agent, by ALIAS (subagent →
    /// alias). Same lifecycle as `agent`/`profile`. Absent = none (pre-
    /// feature files and conversations without overrides are byte-identical
    /// to before).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub subagent_models: BTreeMap<String, String>,
}

impl Conversation {
    /// Create a new conversation with the given name, the active model's
    /// full wire identity, and the directory this conversation is rooted in.
    ///
    /// Both `provider_name` and `model` are required: together they form
    /// the stable key `/load` uses to re-activate the right model. The
    /// alias the user sees is *not* persisted — it's UI sugar that can
    /// be renamed in `config.yaml` without breaking saved conversations.
    ///
    /// `cwd` is the directory tree this conversation is bound to. It is
    /// the caller's responsibility to pass the value the session will
    /// actually operate in (the per-session `session_cwd`, or for `/cd`
    /// the new target). The conversation is persisted 1:1 with this path
    /// — `/load` reapplies it as the session's working tree.
    pub fn new(name: String, provider_name: String, model: String, cwd: String) -> Self {
        let now = Utc::now();
        Conversation {
            id: Uuid::new_v4(),
            history_epoch: fresh_history_epoch(),
            name,
            title: None,
            title_provisional: false,
            created_at: now,
            updated_at: now,
            messages: Vec::new(),
            provider_name,
            model,
            cwd,
            metadata: ConversationMetadata::default(),
            todos: crate::tools::todo::TodoList::new(),
            agent: None,
            profile: None,
            subagent_models: BTreeMap::new(),
        }
    }

    /// Add a user message to the conversation
    pub fn add_user_message(&mut self, content: String) {
        self.messages.push(Message::user(content));
        self.metadata.message_count = self.messages.len();
        self.updated_at = Utc::now();
    }

    /// Add a user message carrying file attachments (references to stored
    /// files — see `crate::attachments`).
    pub fn add_user_message_with_attachments(
        &mut self,
        content: String,
        attachments: Vec<crate::attachments::Attachment>,
    ) {
        self.messages.push(Message::User {
            content,
            attachments,
            compacted: false,
            source: MessageSource::Human,
            timestamp: Utc::now(),
        });
        self.metadata.message_count = self.messages.len();
        self.updated_at = Utc::now();
    }

    /// Add an assistant message to the conversation
    pub fn add_assistant_message(&mut self, content: String) {
        self.messages.push(Message::assistant(content));
        self.metadata.message_count = self.messages.len();
        self.updated_at = Utc::now();
    }

    /// Add an assistant message carrying captured thinking blocks.
    pub fn add_assistant_message_with_thinking(
        &mut self,
        content: String,
        thinking: Vec<crate::reasoning::ThinkingBlock>,
    ) {
        self.messages
            .push(Message::assistant_with_thinking(content, thinking));
        self.metadata.message_count = self.messages.len();
        self.updated_at = Utc::now();
    }

    /// Add a tool call to the conversation
    pub fn add_tool_call(&mut self, tool_name: String, arguments: String, call_id: Option<String>) {
        self.messages
            .push(Message::tool_call(tool_name, arguments, call_id));
        self.metadata.message_count = self.messages.len();
        self.updated_at = Utc::now();
    }

    /// Add a tool result to the conversation
    pub fn add_tool_result(
        &mut self,
        tool_name: String,
        arguments: String,
        result: String,
        call_id: Option<String>,
    ) {
        self.messages
            .push(Message::tool_result(tool_name, arguments, result, call_id));
        self.metadata.message_count = self.messages.len();
        self.updated_at = Utc::now();
    }

    /// Rename the conversation
    pub fn rename(&mut self, name: String) {
        self.name = name;
        self.updated_at = Utc::now();
    }

    /// Break lineage after a wholesale message rewrite. Always lands a value
    /// different from the current one, so a pre-rewrite cursor can never
    /// validate against the rewritten history.
    pub(crate) fn bump_history_epoch(&mut self) {
        let previous = self.history_epoch;
        loop {
            let next = fresh_history_epoch();
            if next != previous {
                self.history_epoch = next;
                return;
            }
        }
    }

    /// Stamp the LLM-free opening-message title. No-op if a title already exists.
    pub fn set_provisional_title(&mut self, title: String) {
        if self.title.is_some() {
            return;
        }
        self.title = Some(title);
        self.title_provisional = true;
        self.updated_at = Utc::now();
    }

    /// Stamp the final title (LLM upgrade or /rename). Overwrites anything present
    /// and clears provisional-ness. Caller owns length policy.
    pub fn set_definitive_title(&mut self, title: String) {
        self.title = Some(title);
        self.title_provisional = false;
        self.updated_at = Utc::now();
    }

    /// Is an LLM-generated title still owed? `title.is_none() || title_provisional`
    pub fn needs_definitive_title(&self) -> bool {
        self.title.is_none() || self.title_provisional
    }
}

/// Summary of a conversation (for listing)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationSummary {
    /// Unique identifier
    pub id: Uuid,
    /// Display name (title if generated, otherwise the creation timestamp name).
    /// Used for rendering in /conversations listing.
    pub name: String,
    /// Auto-generated short title. `None` until first response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Creation timestamp
    pub created_at: DateTime<Utc>,
    /// When the conversation was last updated
    pub updated_at: DateTime<Utc>,
    /// Number of messages
    pub message_count: usize,
    /// Provider name (informational handle, e.g. `"openrouter"`).
    /// Pre-v5 files default to empty; rendered as `(unknown)` in
    /// `/conversations` listings.
    #[serde(default)]
    pub provider_name: String,
    /// Wire id of the model used (e.g. `anthropic/claude-3.7-sonnet`).
    pub model: String,
    /// Working directory the conversation was rooted in; `""` for files
    /// written before `cwd` existed.
    ///
    /// Deliberately **not** `#[serde(default)]`, unlike `Conversation::cwd`.
    /// A conversation file is the source of truth and must survive a schema
    /// gap; `index.json` is a derived cache, so a pre-cwd index *should*
    /// fail to parse — `read_index` folds that into `None` and `list()`
    /// rebuilds. The absent default is the migration.
    pub cwd: String,
    /// The config profile this conversation is bound to; `None` for legacy
    /// profile-less conversations. `#[serde(default)]` because pre-feature
    /// index entries lack it (the INDEX_VERSION bump forces a one-time
    /// rebuild anyway).
    #[serde(default)]
    pub profile: Option<String>,
}

impl From<&Conversation> for ConversationSummary {
    fn from(conv: &Conversation) -> Self {
        ConversationSummary {
            id: conv.id,
            // Show title if generated, otherwise fall back to the creation name
            name: conv.title.clone().unwrap_or_else(|| conv.name.clone()),
            title: conv.title.clone(),
            created_at: conv.created_at,
            updated_at: conv.updated_at,
            message_count: conv.metadata.message_count,
            provider_name: conv.provider_name.clone(),
            model: conv.model.clone(),
            cwd: conv.cwd.clone(),
            profile: conv.profile.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_conversation_creation() {
        let conv = Conversation::new(
            "Test".to_string(),
            "openrouter".to_string(),
            "claude-3".to_string(),
            String::new(),
        );
        assert_eq!(conv.name, "Test");
        assert_eq!(conv.provider_name, "openrouter");
        assert_eq!(conv.model, "claude-3");
        assert!(conv.messages.is_empty());
    }

    #[test]
    fn test_add_messages() {
        let mut conv = Conversation::new(
            "Test".to_string(),
            "openrouter".to_string(),
            "claude-3".to_string(),
            String::new(),
        );

        conv.add_user_message("Hello".to_string());
        assert_eq!(conv.messages.len(), 1);

        conv.add_assistant_message("Hi there!".to_string());
        assert_eq!(conv.messages.len(), 2);

        conv.add_tool_result(
            "bash".to_string(),
            r#"{"command": "ls"}"#.to_string(),
            "output".to_string(),
            Some("call_1".to_string()),
        );
        assert_eq!(conv.messages.len(), 3);
        assert_eq!(conv.metadata.message_count, 3);

        // Test adding a tool call
        conv.add_tool_call(
            "file_read".to_string(),
            r#"{"path": "/test/file.txt"}"#.to_string(),
            Some("call_2".to_string()),
        );
        assert_eq!(conv.messages.len(), 4);
    }

    #[test]
    fn test_serialization() {
        let mut conv = Conversation::new(
            "Test".to_string(),
            "openrouter".to_string(),
            "claude-3".to_string(),
            String::new(),
        );
        conv.add_user_message("Hello".to_string());
        conv.add_assistant_message("Hi!".to_string());

        let json = serde_json::to_string(&conv).unwrap();
        let loaded: Conversation = serde_json::from_str(&json).unwrap();

        assert_eq!(loaded.id, conv.id);
        assert_eq!(loaded.name, conv.name);
        assert_eq!(loaded.provider_name, "openrouter");
        assert_eq!(loaded.messages.len(), 2);
    }

    #[test]
    fn test_serialization_with_tool_calls() {
        let mut conv = Conversation::new(
            "Test".to_string(),
            "openrouter".to_string(),
            "claude-3".to_string(),
            String::new(),
        );
        conv.add_user_message("List files".to_string());
        conv.add_tool_call(
            "bash".to_string(),
            r#"{"command":"ls"}"#.to_string(),
            Some("call_1".to_string()),
        );
        conv.add_tool_result(
            "bash".to_string(),
            r#"{"command":"ls"}"#.to_string(),
            "file1.txt\nfile2.txt".to_string(),
            Some("call_1".to_string()),
        );
        conv.add_assistant_message("Here are the files.".to_string());

        let json = serde_json::to_string_pretty(&conv).unwrap();
        let loaded: Conversation = serde_json::from_str(&json).unwrap();

        assert_eq!(loaded.messages.len(), 4);

        // Verify tool call roundtrip
        match &loaded.messages[1] {
            Message::ToolCall {
                tool_name,
                arguments,
                call_id,
                ..
            } => {
                assert_eq!(tool_name, "bash");
                assert_eq!(arguments, r#"{"command":"ls"}"#);
                assert_eq!(call_id.as_deref(), Some("call_1"));
            }
            other => panic!("Expected ToolCall, got {:?}", other),
        }

        // Verify tool result roundtrip
        match &loaded.messages[2] {
            Message::ToolResult {
                tool_name,
                arguments,
                result,
                call_id,
                ..
            } => {
                assert_eq!(tool_name, "bash");
                assert_eq!(arguments, r#"{"command":"ls"}"#);
                assert_eq!(result, "file1.txt\nfile2.txt");
                assert_eq!(call_id.as_deref(), Some("call_1"));
            }
            other => panic!("Expected ToolResult, got {:?}", other),
        }
    }

    /// Verify backward compatibility: JSON without call_id fields still deserializes
    #[test]
    fn test_backward_compat_no_call_id() {
        let json = r#"{
            "id": "10da8b9d-f242-4786-9c75-c3fbc2530f1f",
            "name": "Test",
            "created_at": "2026-04-14T09:14:07Z",
            "updated_at": "2026-04-14T09:15:41Z",
            "messages": [
                {"role": "ToolCall", "tool_name": "bash", "arguments": "{}", "timestamp": "2026-04-14T09:15:41Z"},
                {"role": "ToolResult", "tool_name": "bash", "arguments": "{}", "result": "ok", "timestamp": "2026-04-14T09:15:41Z"}
            ],
            "model": "test",
            "metadata": {"message_count": 2}
        }"#;

        let conv: Conversation = serde_json::from_str(json).unwrap();
        assert_eq!(conv.messages.len(), 2);

        match &conv.messages[0] {
            Message::ToolCall { call_id, .. } => assert!(call_id.is_none()),
            other => panic!("Expected ToolCall, got {:?}", other),
        }
        match &conv.messages[1] {
            Message::ToolResult { call_id, .. } => assert!(call_id.is_none()),
            other => panic!("Expected ToolResult, got {:?}", other),
        }
    }

    // === v5: wire-id (provider_name, model) persistence ===============

    /// Pre-v5 conversation files don't have `provider_name` in their
    /// top-level fields. Loading them must default `provider_name` to
    /// the empty string — `/load` then fails the wire-id lookup with
    /// the canonical `Model 'x/y' not available.` diagnostic rather
    /// than guessing a model.
    #[test]
    fn pre_v5_file_without_provider_name_loads_with_empty_provider() {
        let json = r#"{
            "id": "10da8b9d-f242-4786-9c75-c3fbc2530f1f",
            "name": "Old convo",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
            "messages": [],
            "model": "anthropic/claude-3.7-sonnet",
            "metadata": {"message_count": 0}
        }"#;
        let conv: Conversation = serde_json::from_str(json).unwrap();
        assert_eq!(conv.provider_name, "");
        assert_eq!(conv.model, "anthropic/claude-3.7-sonnet");
    }

    /// Pre-cwd conversation files have no `cwd` field. Loading them
    /// must default it to the empty string — `/load` then simply skips
    /// the chdir and stays in the current tree rather than failing.
    #[test]
    fn pre_cwd_file_without_cwd_loads_with_empty_cwd() {
        let json = r#"{
            "id": "10da8b9d-f242-4786-9c75-c3fbc2530f1f",
            "name": "Old convo",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
            "messages": [],
            "provider_name": "openrouter",
            "model": "anthropic/claude-3.7-sonnet",
            "metadata": {"message_count": 0}
        }"#;
        let conv: Conversation = serde_json::from_str(json).unwrap();
        assert_eq!(conv.cwd, "");
    }

    /// `Conversation::new` persists the caller's `cwd` argument
    /// (`cwd` is an explicit constructor parameter, not an implicit
    /// `std::env::current_dir()` read). The persisted value round-trips
    /// through serde without loss, and a value different from the
    /// process cwd is preserved verbatim — proving the constructor does
    /// not silently re-read the process cwd.
    #[test]
    fn new_conversation_persists_cwd() {
        let explicit = "/this/path/was/passed/explicitly/by/the/caller";
        let conv = Conversation::new(
            "Test".into(),
            "openrouter".into(),
            "m".into(),
            explicit.into(),
        );
        assert_eq!(conv.cwd, explicit);

        let json = serde_json::to_string(&conv).unwrap();
        let parsed: Conversation = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.cwd, explicit);
    }

    /// New conversations carry both `provider_name` and `model` —
    /// the wire-id pair `/load` uses for re-activation. Round-trip
    /// through serde without loss.
    #[test]
    fn new_conversation_persists_provider_name_and_model() {
        let conv = Conversation::new(
            "Test".into(),
            "openrouter".into(),
            "anthropic/claude-3.7-sonnet".into(),
            String::new(),
        );
        let json = serde_json::to_string(&conv).unwrap();
        let parsed: Conversation = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.provider_name, "openrouter");
        assert_eq!(parsed.model, "anthropic/claude-3.7-sonnet");
    }

    /// The serialized JSON must NOT contain a `model_alias` field —
    /// aliases are mutable and don't belong on disk. Negative test
    /// guarding against accidental re-introduction.
    #[test]
    fn serialized_metadata_has_no_model_alias_field() {
        let conv = Conversation::new(
            "Test".into(),
            "openrouter".into(),
            "anthropic/claude-3.7-sonnet".into(),
            String::new(),
        );
        let json = serde_json::to_string(&conv).unwrap();
        assert!(
            !json.contains("model_alias"),
            "alias must not be persisted; got: {json}"
        );
    }

    // ── legacy conversation-global pipeline_enabled marker ─────────────────

    /// `pipeline_enabled` was a dead stamp on saved conversations: written at
    /// save time from the session's config availability, never read back to
    /// drive anything. Removed by the multi-pipeline work (plan § 9 Stage 0b)
    /// in favour of the one live fact, `pipeline`.
    ///
    /// Conversations already on disk still carry the key — as does the
    /// per-conversation `subagents_enabled` opt-in the pipeline selection
    /// replaced. `Conversation` has no `deny_unknown_fields`, so serde must
    /// simply ignore both — an existing file keeps loading, with every other
    /// field intact.
    #[test]
    fn legacy_pipeline_enabled_key_is_ignored_on_load() {
        let legacy = r#"{
            "id": "00000000-0000-0000-0000-000000000000",
            "name": "old",
            "created_at": "2020-01-01T00:00:00Z",
            "updated_at": "2020-01-01T00:00:00Z",
            "messages": [],
            "provider_name": "openrouter",
            "model": "anthropic/claude-3.7-sonnet",
            "metadata": {},
            "pipeline_enabled": true,
            "subagents_enabled": true
        }"#;

        let parsed: Conversation =
            serde_json::from_str(legacy).expect("a legacy file with pipeline_enabled must load");

        // The unknown keys are dropped silently; the rest of the document is
        // unharmed — that's the whole contract.
        assert_eq!(parsed.name, "old");
        assert_eq!(parsed.model, "anthropic/claude-3.7-sonnet");
        assert_eq!(
            parsed.provider_name, "openrouter",
            "neighbouring fields must survive the ignored keys"
        );
    }

    // ── per-lane stats metadata ────────────────────────────────────────────

    #[test]
    fn metadata_lanes_roundtrip_and_default_empty() {
        // Fresh metadata has no lanes and omits the field from JSON entirely.
        let empty = ConversationMetadata::default();
        assert!(empty.lanes.is_empty());
        let json = serde_json::to_string(&empty).unwrap();
        assert!(
            !json.contains("lanes"),
            "empty lanes must be skipped from JSON; got: {json}"
        );

        // Populated lanes survive a round-trip.
        let meta = ConversationMetadata {
            lanes: vec![
                LaneMetadata {
                    lane: "orchestrator".into(),
                    input_tokens: 100,
                    output_tokens: 20,
                    api_calls: 3,
                    cost: 0.01,
                },
                LaneMetadata {
                    lane: "reviewer".into(),
                    input_tokens: 500,
                    output_tokens: 40,
                    api_calls: 5,
                    cost: 0.05,
                },
            ],
            ..Default::default()
        };
        let json = serde_json::to_string(&meta).unwrap();
        let parsed: ConversationMetadata = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.lanes.len(), 2);
        assert_eq!(parsed.lanes[1].lane, "reviewer");
        assert_eq!(parsed.lanes[1].input_tokens, 500);
        assert_eq!(parsed.lanes[1].api_calls, 5);

        // A JSON with no `lanes` key loads with an empty breakdown.
        let legacy = r#"{"message_count":1,"total_input_tokens":10}"#;
        let parsed: ConversationMetadata = serde_json::from_str(legacy).unwrap();
        assert!(parsed.lanes.is_empty());
    }

    #[test]
    fn pre_existing_file_without_optional_fields_loads_with_defaults() {
        // A minimal pre-existing document: none of the fields added after v1
        // are present. Every one of them must fall back to its serde default
        // rather than failing the load (least astonishment — old convos had no
        // cwd, no todos, and no pipeline).
        let json = r#"{
            "id": "00000000-0000-0000-0000-000000000000",
            "name": "old",
            "created_at": "2020-01-01T00:00:00Z",
            "updated_at": "2020-01-01T00:00:00Z",
            "messages": [],
            "model": "anthropic/claude-3.7-sonnet",
            "metadata": {}
        }"#;
        let parsed: Conversation = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.cwd, "");
        assert!(parsed.provider_name.is_empty());
        assert!(parsed.todos.list().is_empty());
        assert!(parsed.agent.is_none());
    }

    // === v5: conversation title ====================

    /// Conversation starts with no title.
    #[test]
    fn new_conversation_has_no_title() {
        let conv = Conversation::new(
            "Conversation 2026-05-18".into(),
            "openrouter".into(),
            "claude-3.7-sonnet".into(),
            String::new(),
        );
        assert!(conv.title.is_none());
        assert!(conv.needs_definitive_title());
    }

    /// A fresh conversation owes a definitive title: no title yet and not
    /// provisional.
    #[test]
    fn new_conversation_needs_definitive_title() {
        let conv = Conversation::new(
            "Conversation 2026-05-18".into(),
            "openrouter".into(),
            "claude-3.7-sonnet".into(),
            String::new(),
        );
        assert!(conv.title.is_none());
        assert!(!conv.title_provisional);
        assert!(conv.needs_definitive_title());
    }

    /// set_provisional_title stamps the LLM-free opening-message title:
    /// title set, flag true, still owes a definitive title, updated_at bumped.
    #[test]
    fn set_provisional_title_marks_provisional() {
        let mut conv = Conversation::new(
            "Conversation 2026-05-18".into(),
            "openrouter".into(),
            "claude-3.7-sonnet".into(),
            String::new(),
        );
        let before = conv.updated_at;
        conv.set_provisional_title("Fix the sudo bug".into());
        assert_eq!(conv.title.as_deref(), Some("Fix the sudo bug"));
        assert!(conv.title_provisional);
        assert!(conv.needs_definitive_title());
        assert!(conv.updated_at >= before);
    }

    /// A provisional call is a no-op once any title exists: after a
    /// definitive title, a provisional call leaves title AND flag untouched.
    #[test]
    fn set_provisional_title_does_not_overwrite_existing_title() {
        let mut conv = Conversation::new(
            "Conversation 2026-05-18".into(),
            "openrouter".into(),
            "claude-3.7-sonnet".into(),
            String::new(),
        );
        conv.set_definitive_title("Definitive name".into());
        assert_eq!(conv.title.as_deref(), Some("Definitive name"));
        assert!(!conv.title_provisional);

        conv.set_provisional_title("Should be ignored".into());
        assert_eq!(conv.title.as_deref(), Some("Definitive name"));
        assert!(!conv.title_provisional);
        assert!(!conv.needs_definitive_title());
    }

    /// set_definitive_title upgrades a provisional title: new text, flag
    /// cleared, no longer owes a definitive title.
    #[test]
    fn set_definitive_title_clears_provisional() {
        let mut conv = Conversation::new(
            "Conversation 2026-05-18".into(),
            "openrouter".into(),
            "claude-3.7-sonnet".into(),
            String::new(),
        );
        conv.set_provisional_title("Opening message text".into());
        assert!(conv.title_provisional);

        conv.set_definitive_title("Sudo Bug Fix".into());
        assert_eq!(conv.title.as_deref(), Some("Sudo Bug Fix"));
        assert!(!conv.title_provisional);
        assert!(!conv.needs_definitive_title());
    }

    /// set_definitive_title overwrites an existing definitive title —
    /// /rename-over-LLM-title semantics survive.
    #[test]
    fn set_definitive_title_overwrites_definitive() {
        let mut conv = Conversation::new(
            "Conversation 2026-05-18".into(),
            "openrouter".into(),
            "claude-3.7-sonnet".into(),
            String::new(),
        );
        conv.set_definitive_title("LLM generated title".into());
        assert_eq!(conv.title.as_deref(), Some("LLM generated title"));

        conv.set_definitive_title("My Renamed Conversation".into());
        assert_eq!(conv.title.as_deref(), Some("My Renamed Conversation"));
        assert!(!conv.title_provisional);
        assert!(!conv.needs_definitive_title());
    }

    /// The definitive setter has no length guard: a 200-char /rename is
    /// stored verbatim (length policy lives at the boundary, not here).
    #[test]
    fn set_definitive_title_accepts_long_user_text() {
        let mut conv = Conversation::new(
            "Conversation 2026-05-18".into(),
            "openrouter".into(),
            "claude-3.7-sonnet".into(),
            String::new(),
        );
        let long = "R".repeat(200);
        conv.set_definitive_title(long.clone());
        assert_eq!(conv.title.as_deref(), Some(long.as_str()));
        assert!(!conv.title_provisional);
    }

    /// Legacy on-disk file: it carries `title` but no `title_provisional`
    /// key. `#[serde(default)]` must default the flag to false, so a
    /// legacy titled conversation is definitive and never regenerated.
    #[test]
    fn legacy_json_with_title_and_no_flag_is_definitive() {
        let mut conv = Conversation::new(
            "Conversation 2026-05-18".into(),
            "openrouter".into(),
            "claude-3.7-sonnet".into(),
            String::new(),
        );
        conv.set_definitive_title("Old Title".into());
        let mut value: serde_json::Value = serde_json::to_value(&conv).unwrap();
        // Simulate a legacy file: drop the flag key, keep the title.
        value.as_object_mut().unwrap().remove("title_provisional");
        let legacy = value.to_string();
        let loaded: Conversation = serde_json::from_str(&legacy).unwrap();
        assert_eq!(loaded.title.as_deref(), Some("Old Title"));
        assert!(!loaded.title_provisional);
        assert!(!loaded.needs_definitive_title());
    }

    /// Legacy on-disk file with no `title` key at all: the title stays
    /// None, so a definitive title is still owed.
    #[test]
    fn legacy_json_without_title_needs_definitive() {
        let conv = Conversation::new(
            "Conversation 2026-05-18".into(),
            "openrouter".into(),
            "claude-3.7-sonnet".into(),
            String::new(),
        );
        let mut value: serde_json::Value = serde_json::to_value(&conv).unwrap();
        // Simulate a legacy file: drop the title (and flag) keys.
        value.as_object_mut().unwrap().remove("title");
        value.as_object_mut().unwrap().remove("title_provisional");
        let legacy = value.to_string();
        let loaded: Conversation = serde_json::from_str(&legacy).unwrap();
        assert!(loaded.title.is_none());
        assert!(loaded.needs_definitive_title());
    }

    /// The provisional flag survives a real serialize → deserialize round-trip.
    #[test]
    fn title_provisional_roundtrips_through_json() {
        let mut conv = Conversation::new(
            "Conversation 2026-05-18".into(),
            "openrouter".into(),
            "claude-3.7-sonnet".into(),
            String::new(),
        );
        conv.set_provisional_title("Opening message text".into());
        assert!(conv.title_provisional);
        let json = serde_json::to_string(&conv).unwrap();
        let loaded: Conversation = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.title.as_deref(), Some("Opening message text"));
        assert!(loaded.title_provisional);
        assert!(loaded.needs_definitive_title());
    }

    /// ConversationSummary.from uses title for name, falls back to conv.name.
    #[test]
    fn conversation_summary_shows_title_when_present() {
        let mut conv = Conversation::new(
            "Conversation 2026-05-18 10:00".into(),
            "openrouter".into(),
            "claude-3.7-sonnet".into(),
            String::new(),
        );
        conv.set_definitive_title("Fix sudo bug".into());
        let summary = ConversationSummary::from(&conv);
        assert_eq!(summary.name, "Fix sudo bug");
        assert_eq!(summary.title.as_deref(), Some("Fix sudo bug"));
    }

    // ── recent_dirs: ConversationSummary carries cwd (feature under test) ──
    //
    // `ConversationSummary` does not have a `cwd` field yet — this is a
    // REQUIRED field per the locked design (deliberately no
    // `#[serde(default)]`, so a pre-cwd index.json fails to parse and
    // `FileStorage::list()` rebuilds it). This test references
    // `summary.cwd`, which does not exist on the struct today, so it must
    // fail to COMPILE until the field is added.
    /// `ConversationSummary::from` carries the conversation's `cwd` through
    /// verbatim — the summary is used to drive the recent-dirs picker, so a
    /// dropped cwd there would silently break the feature.
    #[test]
    fn summary_from_conversation_carries_cwd() {
        let known_cwd = "/some/known/project/tree";
        let conv = Conversation::new(
            "Test".into(),
            "openrouter".into(),
            "claude-3.7-sonnet".into(),
            known_cwd.into(),
        );
        let summary = ConversationSummary::from(&conv);
        assert_eq!(summary.cwd, known_cwd);
    }

    /// ConversationSummary.from falls back to conv.name when title is absent.
    #[test]
    fn conversation_summary_falls_back_to_name() {
        let conv = Conversation::new(
            "Conversation 2026-05-18 10:00".into(),
            "openrouter".into(),
            "claude-3.7-sonnet".into(),
            String::new(),
        );
        let summary = ConversationSummary::from(&conv);
        assert_eq!(summary.name, "Conversation 2026-05-18 10:00");
        assert!(summary.title.is_none());
    }

    /// Title round-trips through serde (new conversation → JSON → loaded).
    #[test]
    fn title_roundtrips_through_json() {
        let mut conv = Conversation::new(
            "Test".into(),
            "openrouter".into(),
            "claude-3.7-sonnet".into(),
            String::new(),
        );
        conv.set_definitive_title("Rust async patterns".into());
        let json = serde_json::to_string(&conv).unwrap();
        let loaded: Conversation = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.title.as_deref(), Some("Rust async patterns"));
    }

    /// Pre-v5 conversation JSON (no title field) deserializes cleanly.
    #[test]
    fn pre_v5_conversation_without_title_deserializes() {
        let json = r#"{
            "id": "10da8b9d-f242-4786-9c75-c3fbc2530f1f",
            "name": "Old convo",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
            "messages": [],
            "model": "anthropic/claude-3.7-sonnet",
            "metadata": {"message_count": 0}
        }"#;
        let conv: Conversation = serde_json::from_str(json).unwrap();
        assert!(conv.title.is_none());
        assert_eq!(conv.name, "Old convo");
    }

    // === issue #59: compaction persistence ============================

    /// The `compacted` flag and `Summary` variant round-trip through serde.
    #[test]
    fn compacted_flag_and_summary_roundtrip() {
        let mut conv = Conversation::new("t".into(), "prov".into(), "model".into(), String::new());
        let mut old = Message::user("old".into());
        if let Message::User {
            ref mut compacted, ..
        } = old
        {
            *compacted = true;
        }
        conv.messages.push(old);
        conv.messages.push(Message::Summary {
            content: "summary text".into(),
            timestamp: Utc::now(),
        });
        conv.messages.push(Message::user("recent".into()));

        let json = serde_json::to_string(&conv).unwrap();
        let loaded: Conversation = serde_json::from_str(&json).unwrap();

        assert!(matches!(
            loaded.messages[0],
            Message::User {
                compacted: true,
                ..
            }
        ));
        assert!(matches!(loaded.messages[1], Message::Summary { .. }));
        assert!(matches!(
            loaded.messages[2],
            Message::User {
                compacted: false,
                ..
            }
        ));
    }

    /// Pre-compaction files (no `compacted` field) load as `compacted = false`.
    #[test]
    fn pre_compaction_file_defaults_compacted_to_false() {
        let json = r#"{
            "id": "10da8b9d-f242-4786-9c75-c3fbc2530f1f",
            "name": "Old convo",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
            "messages": [
                {"role": "User", "content": "hi", "timestamp": "2026-01-01T00:00:00Z"}
            ],
            "model": "m",
            "metadata": {"message_count": 1}
        }"#;
        let conv: Conversation = serde_json::from_str(json).unwrap();
        assert!(matches!(
            conv.messages[0],
            Message::User {
                compacted: false,
                ..
            }
        ));
    }

    /// A non-compacted message must NOT emit a `compacted` key (skip_serializing_if).
    #[test]
    fn uncompacted_message_omits_compacted_key() {
        let conv = {
            let mut c = Conversation::new("t".into(), "prov".into(), "model".into(), String::new());
            c.add_user_message("hi".into());
            c
        };
        let json = serde_json::to_string(&conv).unwrap();
        assert!(
            !json.contains("compacted"),
            "uncompacted messages must not write the flag; got: {json}"
        );
    }

    // ── message source (lane) persistence ──────────────────────────────

    /// A message's `source` lane survives the REAL serialize→deserialize
    /// round-trip: a `SubAgent { role }` assistant turn and a `Background`
    /// user turn come back tagged, not collapsed to `Human`. Exercises the
    /// actual serde path (not a hand-built intermediate), per the
    /// "symmetric persist/restore audited together" rule.
    #[test]
    fn message_source_lane_roundtrips_through_json() {
        let mut conv = Conversation::new("t".into(), "prov".into(), "model".into(), String::new());
        conv.messages.push(Message::Assistant {
            content: "reviewed".into(),
            compacted: false,
            source: MessageSource::SubAgent {
                role: "reviewer".into(),
            },
            thinking: Vec::new(),
            timestamp: Utc::now(),
            response_id: None,
        });
        conv.messages.push(Message::User {
            content: "[bg output]".into(),
            attachments: Vec::new(),
            compacted: false,
            source: MessageSource::Background {
                proc_ids: vec![3, 7],
            },
            timestamp: Utc::now(),
        });

        let json = serde_json::to_string(&conv).unwrap();
        let loaded: Conversation = serde_json::from_str(&json).unwrap();

        match &loaded.messages[0] {
            Message::Assistant { source, .. } => assert_eq!(
                source,
                &MessageSource::SubAgent {
                    role: "reviewer".into()
                }
            ),
            other => panic!("expected Assistant, got {other:?}"),
        }
        match &loaded.messages[1] {
            Message::User { source, .. } => {
                assert_eq!(
                    source,
                    &MessageSource::Background {
                        proc_ids: vec![3, 7]
                    }
                )
            }
            other => panic!("expected User, got {other:?}"),
        }
    }

    /// A `Human`-lane message must NOT write a `source`/`kind` key — Human is
    /// the default and is skipped, keeping pre-lane files byte-identical and
    /// avoiding schema churn on the 99% of turns that are orchestrator turns.
    #[test]
    fn human_source_omits_key() {
        let mut conv = Conversation::new("t".into(), "prov".into(), "model".into(), String::new());
        conv.add_user_message("hi".into());
        let json = serde_json::to_string(&conv).unwrap();
        assert!(
            !json.contains("\"kind\""),
            "Human-lane messages must not write a source key; got: {json}"
        );
    }

    /// Pre-lane conversation files (no `source` field) load as `Human` via
    /// `#[serde(default)]` — so all 1807 existing on-disk conversations
    /// deserialize cleanly and render on the orchestrator lane.
    #[test]
    fn pre_lane_file_defaults_source_to_human() {
        let json = r#"{
            "id": "10da8b9d-f242-4786-9c75-c3fbc2530f1f",
            "name": "Old convo",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
            "messages": [
                {"role": "Assistant", "content": "hi", "timestamp": "2026-01-01T00:00:00Z"}
            ],
            "model": "m",
            "metadata": {"message_count": 1}
        }"#;
        let conv: Conversation = serde_json::from_str(json).unwrap();
        match &conv.messages[0] {
            Message::Assistant { source, .. } => assert_eq!(source, &MessageSource::Human),
            other => panic!("expected Assistant, got {other:?}"),
        }
    }

    // ── per-conversation agent selection ─────────────────────────────────────
    //
    // `agent` (with `profile`) is the persisted `(profile, agent)` the session
    // re-binds to on resume / `/load`. Pre-0.24 files stored the pipeline name
    // under `pipeline`; the serde alias loads it as `agent`.

    /// `agent` defaults to `None`, round-trips under the key `agent`, and an
    /// old `pipeline` key loads into it.
    #[test]
    fn agent_field_round_trips_and_loads_legacy_pipeline_key() {
        let mut conv = Conversation::new(
            "Test".into(),
            "openrouter".into(),
            "anthropic/claude-3.7-sonnet".into(),
            String::new(),
        );
        assert_eq!(conv.agent, None);

        conv.agent = Some("web-team".into());
        let json = serde_json::to_string(&conv).expect("serializes");
        assert!(
            json.contains("\"agent\":\"web-team\"") && !json.contains("\"pipeline\""),
            "JSON must carry `agent`, never `pipeline`; got: {json}"
        );
        let parsed: Conversation = serde_json::from_str(&json).expect("parses back");
        assert_eq!(parsed.agent.as_deref(), Some("web-team"));

        let legacy = json.replace("\"agent\"", "\"pipeline\"");
        let parsed: Conversation = serde_json::from_str(&legacy).expect("legacy key loads");
        assert_eq!(parsed.agent.as_deref(), Some("web-team"));

        // Pre-existing files with neither key default to None.
        let legacy_no_pipeline = r#"{
            "id": "00000000-0000-0000-0000-000000000000",
            "name": "old",
            "created_at": "2020-01-01T00:00:00Z",
            "updated_at": "2020-01-01T00:00:00Z",
            "messages": [],
            "provider_name": "openrouter",
            "model": "anthropic/claude-3.7-sonnet",
            "metadata": {}
        }"#;
        let parsed: Conversation = serde_json::from_str(legacy_no_pipeline).unwrap();
        assert_eq!(parsed.agent, None);
    }

    /// A legacy `subagents_enabled: true` key is ignored on load — it never
    /// auto-selects an agent.
    #[test]
    fn legacy_subagents_enabled_does_not_auto_select_an_agent() {
        let legacy = r#"{
            "id": "00000000-0000-0000-0000-000000000000",
            "name": "old",
            "created_at": "2020-01-01T00:00:00Z",
            "updated_at": "2020-01-01T00:00:00Z",
            "messages": [],
            "provider_name": "openrouter",
            "model": "anthropic/claude-3.7-sonnet",
            "metadata": {},
            "subagents_enabled": true
        }"#;
        let conv: Conversation = serde_json::from_str(legacy)
            .expect("legacy JSON must parse; subagents_enabled key is ignored");
        assert_eq!(conv.agent, None);
    }

    // ── per-conversation profile (Layer C, RED) ─────────────────────────────
    //
    // C1: `Conversation.profile: Option<String>` with `#[serde(default)]` —
    // the persisted truth for the runtime per-conversation profile
    // selection, mirroring `Conversation.pipeline` (the one nullable fact
    // the session verbs derive the effective config from). Old conversation
    // files without the field must load as `None`.
    //
    // Compile-RED until the field exists (E0599).

    /// A fresh conversation has no profile — `None` is the baseline, exactly
    /// like `pipeline`.
    #[test]
    fn new_conversation_has_no_profile() {
        let conv = Conversation::new(
            "Test".into(),
            "openrouter".into(),
            "claude-3".into(),
            String::new(),
        );
        assert!(conv.profile.is_none());
    }

    /// The profile round-trips through serde without loss.
    #[test]
    fn profile_roundtrips_through_json() {
        let mut conv = Conversation::new(
            "Test".into(),
            "openrouter".into(),
            "claude-3".into(),
            String::new(),
        );
        conv.profile = Some("web".to_string());

        let json = serde_json::to_string(&conv).unwrap();
        let parsed: Conversation = serde_json::from_str(&json).unwrap();
        assert_eq!(
            parsed.profile.as_deref(),
            Some("web"),
            "the profile must survive a serialize → deserialize round-trip"
        );
    }

    /// A conversation file written before the field existed (no `profile`
    /// key) loads as `None` — `#[serde(default)]` is the migration.
    /// Neighbouring fields stay intact.
    #[test]
    fn old_conversation_json_without_profile_field_loads_as_none() {
        let json = r#"{
            "id": "00000000-0000-0000-0000-000000000000",
            "name": "old",
            "created_at": "2020-01-01T00:00:00Z",
            "updated_at": "2020-01-01T00:00:00Z",
            "messages": [],
            "provider_name": "openrouter",
            "model": "anthropic/claude-3.7-sonnet",
            "metadata": {}
        }"#;
        let parsed: Conversation =
            serde_json::from_str(json).expect("a pre-profile conversation file must load");
        assert!(
            parsed.profile.is_none(),
            "absent `profile` key must default to None"
        );
        assert_eq!(parsed.name, "old");
        assert_eq!(parsed.model, "anthropic/claude-3.7-sonnet");
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// RED tests (selection-models plan §9.1, items 16–18): the `subagent_models`
// persistence field — alias map, absent-when-empty.
// ─────────────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod subagent_models_tests {
    use std::collections::BTreeMap;

    use super::Conversation;

    fn conv() -> Conversation {
        Conversation::new(
            "c".into(),
            "anthropic".into(),
            "claude-sonnet-5".into(),
            "/work".into(),
        )
    }

    /// A fresh conversation serializes WITHOUT the `subagent_models` key —
    /// pre-feature files and override-free conversations stay byte-identical.
    #[test]
    fn subagent_models_omitted_when_empty() {
        let v = serde_json::to_value(conv()).expect("serializes");
        assert!(
            v.get("subagent_models").is_none(),
            "empty map must be omitted from the JSON; got: {v}"
        );
    }

    /// Set → serialize → deserialize: the alias map round-trips intact.
    #[test]
    fn subagent_models_round_trip() {
        let mut c = conv();
        let mut map = BTreeMap::new();
        map.insert("tester".to_string(), "opus".to_string());
        c.subagent_models = map.clone();

        let json = serde_json::to_string(&c).expect("serializes");
        let back: Conversation = serde_json::from_str(&json).expect("deserializes");
        assert_eq!(back.subagent_models, map, "the alias map round-trips");
    }

    /// A file written before the feature (no `subagent_models` key) loads
    /// with an empty map.
    #[test]
    fn old_file_without_subagent_models_loads_empty() {
        let c = conv();
        let mut v = serde_json::to_value(&c).expect("serializes");
        v.as_object_mut().expect("object").remove("subagent_models");
        let back: Conversation = serde_json::from_value(v).expect("old file parses");
        assert!(back.subagent_models.is_empty(), "absent key = no overrides");
    }
}
