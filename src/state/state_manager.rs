//! State Manager
//!
//! Single source of truth for app state (chat, todos, stats, context).
//! Broadcasts changes to UI subscribers via async channels.

#[cfg(feature = "host")]
use crate::bg_processes::StartParams;
use crate::bg_processes::{BgError, BgRegistry, BgStatus, DrainedBlock};
use crate::context_manager::{CompactionResult, ContextManager};
use crate::conversation::Conversation;
use crate::conversation_title::{generate_conversation_title, provisional_title};
use crate::hooks::session_hook::SessionStats;
use crate::providers::CompactionModel;
use crate::storage::{ConversationStorage, ConversationSummary};
use crate::tools::todo::{TodoList, TodoStatus};
use crate::ui::app_state::{
    AppState, BashPanelState, BashPanelVisibility, BgState, BgSummary, ChatMessage, ChatState,
    ContextState, MessageSource, SessionState, TodoItem, TodoState, WelcomeState,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Channel buffer size for state subscribers.
const STATE_SUBSCRIBER_BUFFER: usize = 64;

/// What a Stop actually killed. Snapshotted at the kill site so the message
/// (rendered in `lib.rs::stop_message`) and the kill are in lock-step — the
/// tally is captured **before** the kill, not derived afterwards, so a stop
/// that races with natural exits still reports the truth.
///
/// #183: `shell: bool` (not a count) because the foreground shell tool is
/// single-call by construction ([`StateManager::set_bash_stdin_tx`] /
/// [`StateManager::clear_bash_stdin_tx`], see `state_manager.rs:2315-2320`);
/// "two concurrent foreground shells" is unrepresentable. Background
/// (`bash_bg`) processes are deliberately spared — they survive Stop and
/// are only killed by the rebuild paths (`/new`, `/model`, `/load`, `/cd`,
/// shutdown).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StopTally {
    /// A foreground shell (`bash` / `powershell`) was mid-call when the stop
    /// landed. The tool is single-call by construction — hence `bool`, not a
    /// count.
    pub shell: bool,
}

/// What one press of Stop did — see [`StateManager::request_stop`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopStep {
    /// Idle, or the turn is already cancelled: nothing happened.
    Noop,
    /// First press: finish the in-flight tool call, then end the turn.
    Graceful,
    /// Second press (or graceful impossible): abort now.
    Immediate(StopTally),
}

/// RAII guard for a running sub-agent, returned by
/// [`StateManager::begin_sub_agent`].
///
/// Holds a `Weak` handle to the `StateManager` so the guard can clear
/// `AppState.sub_agent` back to `None` (and reset the pause gate) when the
/// sub-agent run ends. A `Weak` (not `Arc`) so the guard can never keep a
/// manager alive past its owner.
///
/// Dropping the guard aborts the parked-state watcher (if one was spawned)
/// and calls [`StateManager::end_sub_agent`], so a finished, errored, or
/// stopped sub-agent never leaves a stale slot, a stale pause request, or a
/// live watcher behind.
pub struct SubAgentRunGuard {
    state_manager: Option<Weak<StateManager>>,
    /// Mirrors gate park/unpark onto `AppState.sub_agent.pause` (Pausing →
    /// Paused → Running). `None` when no tokio runtime was available at
    /// `begin_sub_agent` (sync unit tests) — there the pause state only moves
    /// via the explicit `request_pause`/`resume` calls.
    pause_watcher: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for SubAgentRunGuard {
    fn drop(&mut self) {
        // Abort the watcher first so it can't race `end_sub_agent`'s state
        // write (a late upgrade would land after the slot is cleared).
        if let Some(watcher) = self.pause_watcher.take() {
            watcher.abort();
        }
        if let Some(sm) = self.state_manager.take().and_then(|w| w.upgrade()) {
            sm.end_sub_agent();
        }
    }
}

/// Manages AppState and distributes updates to subscribed Views.
/// Owns ContextManager internally; compaction triggers automatically.
pub struct StateManager {
    state: Arc<RwLock<AppState>>,
    todo_list: Arc<Mutex<TodoList>>,
    subscribers: Arc<RwLock<Vec<mpsc::Sender<AppState>>>>,
    stats: Arc<Mutex<SessionStats>>,
    // `RwLock` because the slot is overwritten on `/model` switch (see
    // `lib.rs` rebuild path). `ContextManager` itself is stateless; the lock
    // protects the *slot*, not internal state.
    context_manager: RwLock<Option<ContextManager>>,
    /// Tool-free model for auto-generating conversation titles.
    /// Shares the same provider config as the compaction model; set at
    /// the same time as `init_context_manager`.
    title_model: RwLock<Option<CompactionModel>>,
    self_ref: RwLock<Option<Weak<Self>>>, // For spawning async compaction tasks

    // ── Conversation Persistence ──────────────────────────────────────────────
    storage: Option<Arc<dyn ConversationStorage>>,
    current_conversation: Arc<Mutex<Option<Conversation>>>,
    /// Single-writer gate for `storage` — see [`Self::flush_conversation`].
    /// Leaf lock: acquired before `state`/`current_conversation`, never under.
    persist: Mutex<()>,

    // ── File uploads (file-uploads design §5.5) ──────────────────────────────
    /// Per-conversation upload store. Built at boot from `config.uploads`
    /// (`UploadStore::default_root()`); the root is created lazily, so a
    /// session that never attaches touches no disk. `with_uploads` is the
    /// only override seam (tests inject a tempdir).
    uploads: crate::attachments::UploadStore,

    // ── Vector store (vectors-merge) ─────────────────────────────────────────
    /// The active profile's vector store, handed to the session at build
    /// from `ToolEnv.vector` so the turn loop can reconcile it at the *start*
    /// of every turn (before any doc tool call). `None` ⇒ no doc store for
    /// this session (Local edition, or a profile without `vector:`), and the
    /// turn-start reconcile is a no-op.
    ///
    /// `with_vector` is the injection seam (mirrors `with_uploads`): tests
    /// inject a hermetic store so they can drive the *real* turn loop and
    /// observe reconciliation without booting a profile.
    #[cfg(feature = "host")]
    vector: RwLock<Option<crate::vector::VectorStore>>,

    // ── Background processes (`bash_bg` tool) ────────────────────────────────
    /// Long-running PTY-attached processes spawned by the `bash_bg` tool.
    /// Lock is held only synchronously — never across `.await`. See
    /// `bg_processes.rs` for the lifecycle / drain semantics and
    /// `bash-background.md` for the design.
    bg: Arc<Mutex<BgRegistry>>,

    /// Notification channel: per-process reader threads ping `()` here
    /// whenever fresh output lands (debounced inside the reader). The
    /// agent loop holds the receiving end and translates each ping into
    /// a `QueueMessage::BackgroundOutputReady`. `None` ⇒ no agent loop
    /// attached (e.g. unit tests that exercise `StateManager` directly).
    bg_notify_tx: RwLock<Option<mpsc::UnboundedSender<()>>>,

    // ── Foreground bash stdin forwarding (slice 4) ────────────────────────────
    /// Per-call channel set by the foreground `bash` tool when its PTY
    /// child is spawned and cleared when the child exits. The REPL UI
    /// pushes user-typed lines here; the tool's wait-loop `select!` arm
    /// drains the receiver and writes the bytes (plus `\n`) to the PTY
    /// master. `None` ⇒ no live foreground bash, so
    /// [`Self::try_forward_bash_stdin`] returns [`StdinNotActive`].
    ///
    /// Lifecycle is single-call: the tool sets the slot on spawn and
    /// clears it **before** [`Self::finish_bash_panel`] runs, so a late
    /// UI send during the `Running → Finished` window lands on `None`
    /// and the UI keeps the buffer instead of dropping the typed bytes.
    bash_stdin_tx: RwLock<Option<mpsc::UnboundedSender<String>>>,

    // ── Per-session working directory ─────────────────────────────────────────
    /// The directory every path-aware tool resolves against and every shell
    /// spawns in. Single source of truth for the session's cwd — never mutated
    /// process-globally (no `set_current_dir`). Changed only at session
    /// boundaries (construction, `/cd`, `/load`), after which the agent is
    /// rebuilt so its tools re-snapshot this value.
    session_cwd: RwLock<std::path::PathBuf>,

    // ── Turn cancellation (#183) ─────────────────────────────────────────────
    /// Cancels the in-flight turn by dropping its future — which kills the
    /// foreground PTY child through `PtyHandle::drop` and unwinds any running
    /// sub-agent with it. Replaced with a fresh token by `set_running(true)`,
    /// so a Stop pressed while idle can never poison the next turn.
    /// Lock discipline: taken only synchronously, never across `.await`.
    turn_cancel: RwLock<CancellationToken>,

    // ── Sub-agent pause gate (pause-subagents) ────────────────────────────────
    /// Cooperative pause gate for the currently-running sub-agent. The gate
    /// is shared (Arc) so parked checkpoints, the `StateManager` request
    /// path, and the hook integration all observe the same request flag.
    /// Reset when a sub-agent run ends (guard drop) so a fresh run starts
    /// with no stale pause request.
    pause_gate: Arc<crate::state::pause::PauseGate>,

    // ── Rendering Coalescence ─────────────────────────────────────────────────
    /// Monotonic counter for render coalescence — see `slow-messages.md` §4.4.
    revision: AtomicU64,

    // ── Wire reasoning gate (design §3.4) ─────────────────────────────────
    /// True → `get_agent_history` may emit `Reasoning` content for
    /// Anthropic-captured thinking blocks; false → drops every block,
    /// even on a freshly loaded Anthropic transcript. Set from the
    /// active `ProviderInfo` (`provider == "anthropic" && info.preserve_reasoning`).
    wire_reasoning: RwLock<bool>,

    // ── Display reasoning gate (design §5) ─────────────────────────────────
    /// True → the web snapshot carries thinking text on `ChatMessage` rows;
    /// false (default) → thinking is stripped server-side before any
    /// broadcast to browsers. Signatures are never transmitted regardless.
    display_reasoning: RwLock<bool>,

    // ── Open response slot (design §4 / CONCERN 6) ─────────────────────────
    /// The response currently being materialised into transcript rows.
    /// See [`ResponseSlot`].
    response: RwLock<ResponseSlot>,

    // ── Turn-end feed (notify PR-B) ───────────────────────────────────────────
    /// The process-wide turn-end sender; `None` = notifications disabled, or a
    /// StateManager built outside `create_session` (tests). Fixed for life.
    turn_ends: Option<crate::notify::TurnEndTx>,
    /// `Some(source)` exactly while an agent turn (not a command) is open:
    /// set by `begin_turn`, taken by `end_turn`. Never held across `.await`.
    open_turn: Mutex<Option<crate::notify::TurnSource>>,
}

/// The response currently being materialised into transcript rows.
/// `id` is monotonic per process and never reset (a stale row can then
/// never collide with a live response); `id == 0` means "no response yet".
struct ResponseSlot {
    id: u64,
    thinking: Vec<crate::reasoning::ThinkingBlock>,
}

impl StateManager {
    /// Create a new StateManager wrapped in Arc.
    pub fn new_arc() -> Arc<Self> {
        let sm = Arc::new(Self::new_inner(None));
        *sm.self_ref.write().unwrap() = Some(Arc::downgrade(&sm));
        sm
    }

    /// Create a new StateManager with conversation storage, wrapped in Arc.
    pub fn new_arc_with_storage(storage: Arc<dyn ConversationStorage>) -> Arc<Self> {
        let sm = Arc::new(Self::new_inner(Some(storage)));
        *sm.self_ref.write().unwrap() = Some(Arc::downgrade(&sm));
        sm
    }

    /// Session constructor: optional storage plus the boot upload store,
    /// applied before the `Arc` exists (`with_uploads` consumes `self`).
    pub fn new_arc_for_session(
        storage: Option<Arc<dyn ConversationStorage>>,
        uploads: crate::attachments::UploadStore,
        turn_ends: Option<crate::notify::TurnEndTx>,
    ) -> Arc<Self> {
        let sm = Arc::new(
            Self::new_inner(storage)
                .with_uploads(uploads)
                .with_turn_ends(turn_ends),
        );
        *sm.self_ref.write().unwrap() = Some(Arc::downgrade(&sm));
        sm
    }

    /// Create a bare StateManager (no Arc, no auto-compaction).
    pub fn new() -> Self {
        Self::new_inner(None)
    }

    fn new_inner(storage: Option<Arc<dyn ConversationStorage>>) -> Self {
        Self {
            state: Arc::new(RwLock::new(AppState::new())),
            todo_list: Arc::new(Mutex::new(TodoList::new())),
            subscribers: Arc::new(RwLock::new(Vec::new())),
            stats: Arc::new(Mutex::new(SessionStats::new())),
            context_manager: RwLock::new(None),
            title_model: RwLock::new(None),
            self_ref: RwLock::new(None),
            storage,
            current_conversation: Arc::new(Mutex::new(None)),
            persist: Mutex::new(()),
            // Default root + default limits: `create_session` overrides both
            // from the boot config via `with_uploads` before the first turn.
            uploads: crate::attachments::UploadStore::new(
                crate::attachments::UploadStore::default_root(),
                crate::config::UploadsConfig::default(),
            ),
            #[cfg(feature = "host")]
            vector: RwLock::new(None),
            bg: Arc::new(Mutex::new(BgRegistry::new())),
            bg_notify_tx: RwLock::new(None),
            bash_stdin_tx: RwLock::new(None),
            session_cwd: RwLock::new(std::env::current_dir().unwrap_or_default()),
            // Initial token is fresh (never cancelled). `set_running(true)`
            // re-mints on every turn start (D-D / invariant I1), so the
            // construction-time value is only read until the first turn.
            turn_cancel: RwLock::new(CancellationToken::new()),
            pause_gate: Arc::new(crate::state::pause::PauseGate::new()),
            revision: AtomicU64::new(0),
            // Default `true` — matches `resolve_preserve_reasoning`'s default
            // (design §2.1: "Unset anywhere → `true`: on Anthropic, replaying
            // thinking is what the API wants"). The agent-build paths
            // explicitly set this from `ProviderInfo` after `create_provider`
            // returns; a non-Anthropic provider flips the gate off so a
            // loaded Claude transcript cannot leak signatures onto a
            // foreign wire.
            wire_reasoning: RwLock::new(true),
            // Default `false` — matches `resolve_display_reasoning`'s default
            // (design §5: thinking is invisible by default). Set from
            // `ProviderInfo` at the same sites as `wire_reasoning` so the
            // web snapshot is gated server-side.
            display_reasoning: RwLock::new(false),
            response: RwLock::new(ResponseSlot {
                id: 0,
                thinking: Vec::new(),
            }),
            turn_ends: None,
            open_turn: Mutex::new(None),
        }
    }

    /// Attach the process-wide turn-end sender (builder, like `with_uploads`).
    fn with_turn_ends(mut self, turn_ends: Option<crate::notify::TurnEndTx>) -> Self {
        self.turn_ends = turn_ends;
        self
    }

    /// Override the upload store (tests inject a tempdir root). Also stamps
    /// `AppState.upload_limits` so the web composer's client-side pre-checks
    /// match the store's enforced limits.
    pub fn with_uploads(mut self, store: crate::attachments::UploadStore) -> Self {
        let limits = store.limits();
        self.uploads = store;
        // Scoped so the write guard (which borrows `self.state`) ends
        // before `self` moves out.
        {
            let mut state = self.state.write().unwrap();
            state.upload_limits = limits;
        }
        self
    }

    /// The per-conversation upload store (turn building, ingest, delete).
    pub fn uploads(&self) -> &crate::attachments::UploadStore {
        &self.uploads
    }

    /// Inject the active profile's vector store (builder, mirrors
    /// [`Self::with_uploads`]). Production wires this from `ToolEnv.vector`
    /// at session build; tests inject a hermetic store so the *real* turn loop
    /// can be driven against a tempdir DB without booting a profile.
    #[cfg(feature = "host")]
    #[doc(hidden)]
    pub fn with_vector(mut self, store: crate::vector::VectorStore) -> Self {
        self.vector = RwLock::new(Some(store));
        self
    }

    /// The session's vector store, if any. The turn loop reads this at
    /// the start of every turn to reconcile it before dispatching the prompt;
    /// `None` means the session has no doc store and there is nothing to
    /// reconcile.
    #[cfg(feature = "host")]
    #[doc(hidden)]
    pub fn vector_store(&self) -> Option<crate::vector::VectorStore> {
        self.vector.read().expect("vector lock poisoned").clone()
    }

    /// Update the session's vector store (in-place setter). Called by
    /// the production rebuild paths after a fresh ToolEnv is built — so the
    /// turn loop sees the current store (not a stale one from boot).
    #[cfg(feature = "host")]
    #[doc(hidden)]
    pub fn set_vector(&self, store: Option<crate::vector::VectorStore>) {
        let mut guard = self.vector.write().expect("vector lock poisoned");
        *guard = store;
    }
    /// The current conversation's upload folder, `<uploads_root>/<convo>`:
    /// the root the Local edition's file tools are confined to. `None` when
    /// no conversation is current.
    ///
    /// Read per call, never cached at tool build: `/new`, `/model`, `/cd`
    /// and `/load` mint or switch the conversation after the agent is built.
    pub fn conversation_dir(&self) -> Option<std::path::PathBuf> {
        let convo = self.get_current_conversation_id()?;
        Some(self.uploads.conversation_dir(convo))
    }

    /// Stamp whether the active model accepts image input. Set from
    /// `ProviderInfo.supports_vision` at the same two sites as
    /// `set_wire_reasoning` (boot + rebuild). The turn builder reads it to
    /// decide whether image attachments become image parts; a `false` model
    /// degrades them to path references in the model note.
    pub fn set_supports_vision(&self, on: bool) {
        let mut state = self.state.write().unwrap();
        state.supports_vision = on;
        self.notify_update(&state);
    }

    // ── Context Compaction ──────────────────────────────────────────────────────

    /// Initialize the context manager for automatic compaction.
    pub(crate) fn init_context_manager(&self, cm: ContextManager) {
        // Seed AppState.context so the status bar can render immediately.
        {
            let mut state = self.state.write().unwrap();
            state.context.window_size = cm.context_size() as u64;
            state.context.compaction_enabled = cm.is_enabled();
            state.context.compaction_threshold = cm.threshold_fraction();
        }

        *self.context_manager.write().unwrap() = Some(cm);

        let state = self.state.read().unwrap();
        self.notify_update(&state);
    }

    /// Initialize the tool-free model for auto-generating conversation titles.
    /// Call this right after `init_context_manager` at boot and on `/model` switch.
    pub(crate) fn init_title_model(&self, model: Arc<CompactionModel>) {
        *self.title_model.write().unwrap() = Some((*model).clone());
    }

    /// Get the current title/compaction model (if available). Used by
    /// `agent_loop` to fetch the live model after agent rebuilds (e.g. on
    /// `/model` or a `/profile` / `/agent` switch).
    pub fn get_title_model(&self) -> Option<Arc<CompactionModel>> {
        self.title_model
            .read()
            .unwrap()
            .as_ref()
            .map(|m| Arc::new(m.clone()))
    }

    /// Upgrade the provisional title to the LLM's definitive one.
    ///
    /// Two-phase titling: the opening user message already carries a local
    /// provisional title; this fires the one LLM upgrade once the transcript
    /// has a reply or a second user message (the escape hatch for interrupted
    /// turns). Fire-and-forget — a failure leaves the title provisional, so
    /// the next call retries.
    pub fn maybe_generate_title(&self) {
        // Gate, cheapest first. The id is snapshotted at gate time; the
        // write side re-checks it under the mutex (stale-slot race).
        let (conv_id, needs_title) = {
            let guard = self.current_conversation.lock().unwrap();
            let Some(conv) = guard.as_ref() else {
                return;
            };
            (conv.id, conv.needs_definitive_title())
        };
        if !needs_title {
            return;
        }

        // Check if we have a title model available
        let model = match self.title_model.read().unwrap().as_ref() {
            Some(m) => m.clone(),
            None => return,
        };

        // A StateManager without a live self_ref can never apply the
        // result — don't spend the call.
        let weak = match self.self_ref.read().unwrap().clone() {
            Some(w) => w,
            None => return,
        };

        // Capture messages for the LLM call and verify the transcript can
        // carry a meaningful title: at least one user row, and either a
        // reply or a second user row (the opening message alone never
        // triggers an LLM call).
        let messages: Vec<(String, String)> = {
            let state = self.state.read().unwrap();
            let msgs: Vec<(String, String)> = state
                .chat
                .messages
                .iter()
                .filter(|m| !m.compacted)
                .map(|m| {
                    let role = match m.role {
                        crate::ui::app_state::MessageRole::User => "user",
                        crate::ui::app_state::MessageRole::Agent => "assistant",
                        _ => return ("skip".to_string(), m.content.clone()),
                    };
                    (role.to_string(), m.content.clone())
                })
                .filter(|(role, _)| role != "skip")
                .collect();

            let user_count = msgs.iter().filter(|(r, _)| r == "user").count();
            let has_assistant = msgs.iter().any(|(r, _)| r == "assistant");
            if user_count == 0 || !(has_assistant || user_count >= 2) {
                return;
            }
            msgs
        };

        // Spawn async task — fire and forget, errors logged. Captures only
        // the Weak + id + model: no conversation/storage Arcs, so the write
        // side re-reads the slot fresh under the mutex (both the stale-slot
        // race and the stale-clone-save window are closed).
        tokio::spawn(async move {
            let title = match generate_conversation_title(&messages, &model).await {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!("Failed to generate conversation title: {e}");
                    return;
                }
            };
            if let Some(sm) = weak.upgrade() {
                sm.apply_definitive_title(conv_id, title);
            }
        });
    }

    /// Land a generated title on the conversation it was generated for —
    /// the spawned task's only write path.
    ///
    /// Re-checks under the conversation mutex: the slot may have moved on
    /// (stale id — drop the title) or a definitive title may already have
    /// landed (one-upgrade rule — drop). Persists via a fresh
    /// `save_conversation` only after the guard is dropped (lock discipline
    /// — see `save_conversation`).
    fn apply_definitive_title(&self, conv_id: Uuid, title: String) {
        let landed = {
            let mut guard = self.current_conversation.lock().unwrap();
            let Some(conv) = guard.as_mut() else {
                return;
            };
            if conv.id != conv_id {
                tracing::debug!(
                    "Dropping generated title for stale conversation {conv_id}; slot is now {}",
                    conv.id
                );
                return;
            }
            if !conv.needs_definitive_title() {
                return; // a definitive title already landed
            }
            conv.set_definitive_title(title);
            true
        };
        if landed {
            if let Err(e) = self.save_conversation() {
                // Fire-and-forget title upgrade: the next boundary retries
                // the full snapshot; no user-visible warning for a title.
                tracing::error!("Failed to persist the definitive title: {e}");
            }
            self.mirror_conversation_to_state();
        }
    }

    /// Run compaction: produce a plan, apply it, return the result.
    async fn run_compaction(&self, cm: &ContextManager) -> Option<CompactionResult> {
        let messages = self.get_chat_messages();
        match cm.compact(&messages, &self.uploads).await {
            Ok(plan) => {
                let result = cm.estimate_compaction(&messages, plan.boundary);
                if result.num_discarded > 0 {
                    self.apply_compaction(&plan);
                    // Compaction is an explicit lifecycle save: the plan is
                    // applied to the live transcript, so snapshot immediately
                    // rather than waiting for the turn boundary.
                    if let Err(e) = self.flush_conversation(false) {
                        tracing::error!("Failed to persist after compaction: {}", e);
                    }
                    Some(result)
                } else {
                    None
                }
            }
            Err(e) => {
                tracing::warn!("Context compaction failed: {}", e);
                None
            }
        }
    }

    /// Check if compaction is needed and run it (async).
    ///
    /// Reads the `ContextManager` slot under a brief read guard, clones it
    /// out, drops the guard, and awaits on the clone — the lock is **never**
    /// live across `.await`. See the field-level comment on `context_manager`.
    pub async fn compact_if_needed(&self) -> Option<CompactionResult> {
        let cm_clone = {
            let guard = self.context_manager.read().unwrap();
            let cm = guard.as_ref()?;
            let uncompacted = self.uncompacted_message_count();
            let current_tokens = self.current_input_tokens();
            if !cm.needs_compaction(uncompacted, current_tokens) {
                return None;
            }
            cm.clone()
        };

        self.run_compaction(&cm_clone).await
    }

    /// Force compaction regardless of threshold. Returns the result.
    ///
    /// Same lock discipline as `compact_if_needed`: clone the manager out
    /// before any `.await`.
    pub async fn force_compact(&self) -> Option<CompactionResult> {
        let cm_clone = {
            let guard = self.context_manager.read().unwrap();
            guard.as_ref()?.clone()
        };
        self.run_compaction(&cm_clone).await
    }

    /// Returns `true` iff a compaction *would* fire. The gate
    /// `SessionHook::on_completion_call` consults to terminate the agentic loop.
    /// Returns `false` when no `ContextManager` is initialized.
    pub fn needs_compaction(&self) -> bool {
        let guard = self.context_manager.read().unwrap();
        let Some(cm) = guard.as_ref() else {
            return false;
        };
        cm.needs_compaction(
            self.uncompacted_message_count(),
            self.current_input_tokens(),
        )
    }

    /// Compaction threshold as a fraction (e.g. `0.8`), or `None` when
    /// compaction is disabled or no `ContextManager` is initialized. The
    /// delegate tool sizes each sub-agent's budget against *its own* model's
    /// context size, so it needs the fraction rather than the token count.
    pub fn compaction_threshold(&self) -> Option<f64> {
        let guard = self.context_manager.read().unwrap();
        let cm = guard.as_ref()?;
        cm.is_enabled().then(|| cm.threshold_fraction())
    }

    /// Read the most recent API-reported input-token count.
    /// Returns `0` when no API response has been seen yet — that signals
    /// `ContextManager` to fall back to the message-count heuristic.
    fn current_input_tokens(&self) -> usize {
        self.stats
            .lock()
            .unwrap()
            .last_orchestrator_input_tokens()
            .unwrap_or(0) as usize
    }

    /// Clear the live `last_input_tokens` signal without touching cumulative
    /// cost / API-call bookkeeping. Zeroes the meter and its persisted
    /// fallback; bumps the stats' compaction generation so a late
    /// pre-compaction usage event cannot move the meter.
    pub fn clear_last_input_tokens(&self) {
        self.stats.lock().unwrap().clear_last_input_tokens();
        self.sync_stats_to_ui();
    }

    /// Apply a CompactionPlan: tag old messages as compacted, insert the summary.
    /// Preserves tool calls referenced by tool results in the kept region.
    /// Also clears `last_input_tokens` (loop-guard) — see `mid-compaction.md` § 3.
    fn apply_compaction(&self, plan: &crate::context_manager::CompactionPlan) {
        use crate::context_manager::find_needed_tool_calls_chat;

        let mut state = self.state.write().unwrap();
        let messages = &mut state.chat.messages;

        // The plan was computed from a snapshot taken before the summarizer
        // await; the live vector may have shrunk since. Clamp once, here.
        let boundary = plan.boundary.min(messages.len());

        // Find tool calls before boundary that are needed by results after boundary
        let needed_tc: std::collections::HashSet<usize> =
            find_needed_tool_calls_chat(messages, boundary)
                .into_iter()
                .collect();

        // Tag messages before boundary as compacted, except needed tool calls.
        // Lane-blind and positional: `compacted` means "behind the boundary",
        // not "belongs to a lane".
        for (i, msg) in messages.iter_mut().enumerate().take(boundary) {
            if !needed_tc.contains(&i) {
                msg.compacted = true;
                // Mirror the load policy: elide on the strength of the refs
                // only when every one resolves to a real cache file. An
                // unresolvable ref means the raw payload is the only copy.
                let refs_resolve = !msg.images.is_empty()
                    && msg
                        .images
                        .iter()
                        .all(|r| crate::image_cache::path_for(&r.id).is_some());
                if refs_resolve {
                    msg.elide_binary_payload();
                }
            }
        }

        // INVARIANT: the summary is *prepended* to the surviving wire sequence,
        // never spliced into it — otherwise it lands between a rescued ToolCall
        // and its ToolResult and Anthropic rejects the turn. Derived from the
        // tags written just above, so it cannot drift from them, and it MUST run
        // after them: both index the pre-insert vector, and `insert` shifts
        // every index past it.
        let insert_at = messages[..boundary]
            .iter()
            .position(ChatMessage::is_orchestrator_context)
            .unwrap_or(boundary);
        messages.insert(insert_at, ChatMessage::summary(plan.summary.clone()));
        // `plan.boundary` is meaningless from here on — do not use it.

        // A compaction rewrites the whole wire sequence, so every cursor built
        // from the old base must be rejected. Persisted with the messages by
        // `run_compaction`'s `flush_conversation` immediately after this returns.
        let epoch = {
            let mut guard = self.current_conversation.lock().unwrap();
            guard.as_mut().map(|conv| {
                conv.bump_history_epoch();
                conv.history_epoch
            })
        };
        if let Some(epoch) = epoch {
            state.history_epoch = epoch;
        }

        self.notify_update(&state);
        // Lock order: state → stats. Drop state guard before acquiring stats.
        drop(state);

        // Loop-guard: clear last_input_tokens so needs_compaction() falls through
        // to the message-count fallback. Next on_completion_response overwrites
        // with honest data.
        self.stats.lock().unwrap().clear_last_input_tokens();
        // Sync state.context.current_usage: the meter reads 0 from here until
        // the next orchestrator response reports real usage.
        self.sync_stats_to_ui();
    }

    /// Count of messages in the orchestrator's live context (what the LLM
    /// would see) — see `ChatMessage::is_orchestrator_context`.
    fn uncompacted_message_count(&self) -> usize {
        let state = self.state.read().unwrap();
        state
            .chat
            .messages
            .iter()
            .filter(|m| m.is_orchestrator_context())
            .count()
    }

    /// Get a snapshot of the current chat messages.
    fn get_chat_messages(&self) -> Vec<ChatMessage> {
        let state = self.state.read().unwrap();
        state.chat.messages.clone()
    }

    /// Get a clone of the todo list (read-only snapshot).
    /// All mutations must go through StateManager methods.
    pub fn get_todo_list(&self) -> TodoList {
        self.todo_list.lock().unwrap().clone()
    }

    // ── Stats Operations ────────────────────────────────────────────────────────

    /// Add a request's stats to the session, attributed to the producing lane.
    ///
    /// `source` keys the per-lane breakdown: orchestrator turns bucket under
    /// `"orchestrator"`, a sub-agent's under its role. The flat grand totals
    /// accumulate regardless of lane.
    ///
    /// `generation` is the compaction generation stamped on the event at
    /// hook time (the freshness fact). A stale stamp — the event of a
    /// pre-compaction request landing after the compaction — books tokens
    /// and cost but cannot move the orchestrator meter.
    pub fn add_request(
        &self,
        source: &MessageSource,
        input: u64,
        output: u64,
        cost: f64,
        generation: u64,
    ) {
        {
            let mut stats = self.stats.lock().unwrap();
            stats.add_request(source.lane_label(), input, output, cost, generation);
        }
        // Sync to UI
        self.sync_stats_to_ui();
    }

    /// The stats' compaction generation — the stamp a live usage event must
    /// carry to move the orchestrator meter (see [`Self::add_request`]).
    pub fn compaction_generation(&self) -> u64 {
        self.stats.lock().unwrap().compaction_generation()
    }

    /// Get a clone of the current stats
    pub fn get_stats(&self) -> SessionStats {
        self.stats.lock().unwrap().clone()
    }

    /// Get the raw stats Arc for consumers that need direct access
    pub fn stats_arc(&self) -> Arc<Mutex<SessionStats>> {
        self.stats.clone()
    }

    /// Reset all statistics
    pub fn reset_stats(&self) {
        self.stats.lock().unwrap().reset();
        self.sync_stats_to_ui();
    }

    /// Sync stats to AppState. Lock order: stats → state (load-bearing — see
    /// `add_request_and_flush_conversation_do_not_deadlock` regression test).
    pub(crate) fn sync_stats_to_ui(&self) {
        // Snapshot under stats lock, release before acquiring state.write.
        let (input, output, calls, cost, last_input, lanes) = {
            let stats = self.stats.lock().unwrap();
            (
                stats.total_input_tokens,
                stats.total_output_tokens,
                stats.total_api_calls,
                stats.total_cost,
                // Read the orchestrator's last input tokens — the same signal the
                // compaction gate uses. Sub-agent turns must not move this meter.
                stats.last_orchestrator_input_tokens().unwrap_or(0),
                stats.lanes_sorted(),
            )
        };

        let mut state = self.state.write().unwrap();
        state.stats.total_input_tokens = input;
        state.stats.total_output_tokens = output;
        state.stats.total_api_calls = calls;
        state.stats.total_cost = cost;
        // Scoped so the borrows end before `state.stats.lanes` is assigned.
        // Both models are DERIVED: the orchestrator's from `model_alias` (kept
        // current by every rebuild), a subagent's from the bound agent's
        // subagent roster in the catalogue. Nothing is stored twice.
        let rows: Vec<crate::ui::app_state::LaneStat> = {
            let active_alias = &state.stats.model_alias;
            let subagents: Vec<(String, String)> = state
                .catalog
                .iter()
                .find(|p| p.name == state.selection.profile)
                .and_then(|p| p.agents.iter().find(|a| a.name == state.selection.agent))
                .map(|a| {
                    a.subagents
                        .iter()
                        .map(|s| (s.name.clone(), s.model.clone()))
                        .collect()
                })
                .unwrap_or_default();
            lanes
                .into_iter()
                .map(|(lane, s)| crate::ui::app_state::LaneStat {
                    model: if lane == crate::ui::app_state::ORCHESTRATOR_LANE {
                        active_alias.clone()
                    } else {
                        subagents
                            .iter()
                            .find(|(role, _)| role == &lane)
                            .map(|(_, alias)| alias.clone())
                            .unwrap_or_default()
                    },
                    lane,
                    input_tokens: s.input_tokens,
                    output_tokens: s.output_tokens,
                    api_calls: s.api_calls,
                    cost: s.cost,
                })
                .collect()
        };
        state.stats.lanes = rows;
        state.context.current_usage = last_input;
        self.notify_update(&state);
    }

    // ── Todo Operations ────────────────────────────────────────────────────────

    /// Add a new todo item (returns result indicating if new or already existed)
    pub fn add_todo(&self, task: String) -> String {
        let was_empty = {
            let list = self.todo_list.lock().unwrap();
            list.list().is_empty()
        };

        let (msg, is_new) = {
            let mut list = self.todo_list.lock().unwrap();
            let before = list.list().len();
            let msg = list.add_one(task);
            (msg, list.list().len() > before)
        };

        self.sync_todo_to_ui();

        // Auto-show todo panel when first task is added
        if was_empty && is_new {
            self.show_todo_panel();
        }

        msg
    }

    /// Add multiple todo items
    /// Returns results for all tasks (both new and existing)
    pub fn add_todos(&self, tasks: Vec<String>) -> String {
        if tasks.is_empty() {
            return "No tasks provided.".to_string();
        }

        let was_empty = {
            let list = self.todo_list.lock().unwrap();
            list.list().is_empty()
        };

        let (msg, added_any) = {
            let mut list = self.todo_list.lock().unwrap();
            let before = list.list().len();
            let msg = list.add_batch(tasks);
            (msg, list.list().len() > before)
        };
        self.sync_todo_to_ui();

        // Auto-show todo panel when first tasks are added to empty list
        if was_empty && added_any {
            self.show_todo_panel();
        }

        msg
    }

    /// Update todo item status
    pub fn update_todo_status(&self, id: usize, status: TodoStatus) -> String {
        let (msg, existed) = {
            let mut list = self.todo_list.lock().unwrap();
            let existed = list.get(id).is_some();
            (list.update_one(id, status), existed)
        };
        if existed {
            self.sync_todo_to_ui();
        }
        msg
    }

    /// Remove a todo item
    pub fn remove_todo(&self, id: usize) -> String {
        let (msg, existed) = {
            let mut list = self.todo_list.lock().unwrap();
            let existed = list.get(id).is_some();
            (list.remove_one(id), existed)
        };
        if existed {
            self.sync_todo_to_ui();
        }
        msg
    }

    /// List all todo items
    pub fn list_todos(&self) -> String {
        self.todo_list.lock().unwrap().render()
    }

    /// Clear finished todo items (completed and cancelled)
    pub fn clear_completed_todos(&self) -> String {
        let msg = { self.todo_list.lock().unwrap().clear_finished() };
        self.sync_todo_to_ui();
        msg
    }

    /// Wipe the entire todo list and resync the UI view.
    ///
    /// Unlike `clear_completed_todos`, this drops *every* task regardless of
    /// status — used by reset-style commands (e.g. `/new`) where the todo
    /// list is conceptually scoped to the conversation that's about to be
    /// retired. Replaces the inner `TodoList` outright so the id counter
    /// also resets to 1, mirroring the "empty list ⇒ ids restart" contract
    /// already provided by `TodoList::clear_completed`.
    pub fn clear_all_todos(&self) {
        {
            let mut list = self.todo_list.lock().unwrap();
            *list = TodoList::new();
        }
        self.sync_todo_to_ui();
    }

    /// Sync todo list to UI state. Lock order: `todo_list` → `state`
    /// (load-bearing — `todo_list` is a leaf; see
    /// `update_todo_and_flush_conversation_do_not_deadlock`). Snapshots under
    /// the `todo_list` lock and releases it before acquiring `state.write`,
    /// mirroring `sync_stats_to_ui`.
    fn sync_todo_to_ui(&self) {
        let items: Vec<TodoItem> = {
            let list = self.todo_list.lock().unwrap();
            list.list().iter().map(TodoItem::from).collect()
        };

        let mut state = self.state.write().unwrap();
        state.todo.items = items;
        self.notify_update(&state);
    }

    // ── Todo Visibility ──────────────────────────────────────────────────────

    /// Get current todo visibility state
    pub fn is_todo_panel_visible(&self) -> bool {
        self.state.read().unwrap().todo.visible
    }

    /// Show the todo panel
    pub fn show_todo_panel(&self) {
        let mut state = self.state.write().unwrap();
        state.todo.visible = true;
        self.notify_update(&state);
    }

    /// Hide the todo panel
    pub fn hide_todo_panel(&self) {
        let mut state = self.state.write().unwrap();
        state.todo.visible = false;
        self.notify_update(&state);
    }

    /// Toggle todo panel visibility
    pub fn toggle_todo_panel(&self) {
        let mut state = self.state.write().unwrap();
        state.todo.visible = !state.todo.visible;
        self.notify_update(&state);
    }

    /// Get current state snapshot
    pub fn get_state(&self) -> AppState {
        self.state.read().unwrap().clone()
    }

    /// Set the welcome banner state (called once at startup by main.rs)
    pub fn set_welcome(&self, welcome: WelcomeState) {
        let mut state = self.state.write().unwrap();
        state.welcome = Some(welcome);
        // Don't broadcast — welcome is set once before the View subscribes.
        // But still bump the revision so the first render after startup
        // sees a non-zero value and doesn't skip itself.
        self.revision.fetch_add(1, Ordering::Release);
    }

    /// Refresh the welcome banner's model-scoped fields after a `/model`
    /// switch or `/load` rebuild. Only provider/model/max_tokens and cost
    /// tracking (OpenRouter-only) change across a model swap — the rest
    /// (tool counts, skills) is session-wide. Broadcasts so live Views (web
    /// banner) re-render; no-op if the welcome banner was never set.
    pub fn update_welcome_for_model(
        &self,
        provider_name: String,
        model: String,
        max_tokens: usize,
        cost_tracking_enabled: bool,
    ) {
        let mut state = self.state.write().unwrap();
        if let Some(w) = state.welcome.as_mut() {
            w.provider_name = provider_name;
            w.model = model;
            w.max_tokens = max_tokens;
            w.cost_tracking_enabled = cost_tracking_enabled;
            self.notify_update(&state);
        }
    }

    /// Refresh the welcome banner's cwd after a `/cd`. Broadcasts so live
    /// Views (status bar, web banner) reflect the new directory; no-op if
    /// the welcome banner was never set.
    pub fn update_welcome_cwd(&self, cwd: std::path::PathBuf) {
        let mut state = self.state.write().unwrap();
        if let Some(w) = state.welcome.as_mut() {
            w.cwd = cwd;
            self.notify_update(&state);
        }
    }

    /// Mark the next broadcast as final (called before final agent response)
    pub fn set_final_broadcast(&self, final_flag: bool) {
        let mut state = self.state.write().unwrap();
        state.is_final = final_flag;
    }

    /// Subscribe to state updates. Returns an async stream (mpsc::Receiver) that
    /// yields AppState on every change. The sender is automatically removed when
    /// the receiver is dropped.
    ///
    /// # Example
    /// ```rust,ignore
    /// let mut state_rx = state_manager.subscribe();
    /// while let Some(state) = state_rx.recv().await {
    ///     // render state
    /// }
    /// ```
    pub fn subscribe(&self) -> mpsc::Receiver<AppState> {
        let (sender, receiver) = mpsc::channel(STATE_SUBSCRIBER_BUFFER);
        // Acquire the state read lock and hold it through the entire
        // registration: clone → strip → initial try_send → subscribers
        // push. A concurrent mutation must either complete before we clone
        // (and its notification reaches no one yet — we send the snapshot
        // directly) or it waits until after we've pushed, in which case
        // its notify_update broadcast will include this subscriber. This
        // closes the pre-existing clone→push gap.
        //
        // Lock order is consistent across the module:
        //   state (read) → display_reasoning (read) → subscribers (write)
        let state_guard = self.state.read().unwrap();
        let mut current = state_guard.clone();
        self.strip_thinking_from_app_state(&mut current);
        let _ = sender.try_send(current);
        self.subscribers.write().unwrap().push(sender);
        drop(state_guard);
        receiver
    }

    /// Update chat messages — called by Controller after agent response
    fn update_chat(&self, message: ChatMessage) {
        let mut state = self.state.write().unwrap();
        state.chat.add_message(message);
        self.notify_update(&state);
    }

    /// Clear all chat messages
    pub fn clear_chat(&self) {
        let mut state = self.state.write().unwrap();
        // Clearing is a wholesale removal: break lineage so a cursor for the
        // pre-clear transcript cannot validate against the empty one. This is
        // in-memory only; every caller resets onto a fresh conversation
        // (`/new`, `/model`, `/cd`, delete), and persisting here would wipe
        // the old conversation's on-disk history.
        let epoch = {
            let mut guard = self.current_conversation.lock().unwrap();
            guard.as_mut().map(|conv| {
                conv.bump_history_epoch();
                conv.history_epoch
            })
        };
        state.chat.clear();
        state.history_epoch = epoch.unwrap_or(0);
        self.notify_update(&state);
    }

    /// Reset every piece of conversation-scoped state to a fresh-chat
    /// baseline: chat history, session stats, todo list, background
    /// processes, and the foreground bash panel.
    ///
    /// This is the single source of truth for "start fresh" — every reset/swap
    /// verb (`/new`, `/model`, `/cd`, …) calls it, so a new surface added here
    /// (a future panel, a counter) can never be forgotten by one of them.
    /// It deliberately does NOT create the new conversation or emit the
    /// announcement banner — those differ per command (name, wire id,
    /// wording) and stay at the call site.
    ///
    /// The outgoing conversation is flushed **before** `clear_chat` erases the
    /// only copy of its rows. This is a **last-chance** write: unlike a turn
    /// boundary, nothing can retry those rows after the clear, so a failure
    /// here is unrecoverable. It is reported after the clear, so the warning
    /// lands in the fresh chat instead of vanishing with the old one.
    ///
    /// `clear_bg` is idempotent on an empty registry, so callers that
    /// must kill bg earlier for ordering reasons (e.g. `/cd` before its
    /// session-cwd flip on `state_manager.session_cwd`) may still call
    /// this safely.
    pub fn reset_conversation_state(&self) {
        let flush_error = self.flush_conversation(true).err();
        self.clear_chat();
        self.reset_stats();
        self.clear_all_todos();
        self.clear_bg();
        self.reset_bash_panel();
        if let Some(e) = flush_error {
            self.report_save_failure("the previous conversation", &e);
        }
    }

    /// Set whether a slash command (not an agent turn) is running.
    /// Broadcasts like `set_running` — the web focus view needs the frame.
    /// Deliberately does NOT touch `is_running` / the cancel token: a
    /// command is not a turn, and Stop mid-command must behave exactly as
    /// before. Callers pair it with `set_running` through the one seam in
    /// `lib.rs` (`mark_command_running`) so the two flags can't desync.
    pub fn set_command_running(&self, running: bool) {
        let mut state = self.state.write().unwrap();
        state.command_running = running;
        self.notify_update(&state);
    }

    /// Set whether the agent is currently running (processing a message).
    ///
    /// Stamps `run_started_at = Some(Instant::now())` when starting, and clears
    /// both the start-time and `status_message` when stopping. The `workin-baby`
    /// TUI indicator keys off these fields — do not split the state.
    ///
    /// **#183**: also re-mints the per-turn cancellation token on every
    /// `true` write, so a Stop that fires while idle cannot poison the next
    /// turn (design D-D, invariant I1). The re-mint happens *before* the
    /// `state` guard is taken (the two locks are never nested), so an
    /// observer that sees `is_running == true` can never read the prior
    /// turn's token — the run-mode stop driver relies on that ordering.
    ///
    /// Turns go through `begin_turn`/`end_turn`; this is the raw flag
    /// (commands, tests) and never publishes a turn-end event.
    pub fn set_running(&self, running: bool) {
        if running {
            // Mint before the state write so `is_running == true` can never
            // expose the prior turn's token to a concurrent Stop.
            *self.turn_cancel.write().unwrap() = CancellationToken::new();
        }
        {
            let mut state = self.state.write().unwrap();
            state.is_running = running;
            // A graceful stop belongs to one turn; never carry it into the next.
            state.stop_pending = false;
            state.run_started_at = if running {
                Some(std::time::Instant::now())
            } else {
                None
            };
            if !running {
                state.status_message = None;
            }
            self.notify_update(&state);
        }
    }

    /// Check if the agent is currently running
    pub fn is_running(&self) -> bool {
        self.state.read().unwrap().is_running
    }

    /// Open an agent turn: records its source, then `set_running(true)`.
    /// Only the controller calls this; commands use `set_running` directly.
    pub fn begin_turn(&self, source: crate::notify::TurnSource) {
        // Record before the flag flips (I2): a reader that sees
        // `is_running` can never observe a running turn without a source.
        *self.open_turn.lock().unwrap() = Some(source);
        self.set_running(true);
    }

    /// Close the open turn: flush the transcript, `set_running(false)`, then
    /// publish one `TurnEnd` iff a turn was begun.
    ///
    /// Order is load-bearing: taking `open_turn` first keeps a command backstop
    /// (a panic with no turn open) from writing anything; the flush runs before
    /// the event so a consumer that reloads the conversation on receipt sees
    /// the complete turn. This boundary makes **one** save attempt — it is the
    /// turn's one coalesced write, not the turn's only save (the opening user
    /// message, compaction, and a title/rename write on their own boundaries).
    /// The snapshot is whole, so rows left unsaved earlier in the turn ride
    /// along; rows the async event pump adds *after* this snapshot ride only
    /// on the next boundary — orchestrator tool rows excepted, they
    /// checkpoint at append (`add_tool_call` / `add_tool_result`). `end_turn`
    /// is a snapshot at an instant, not a barrier on the event channel.
    pub fn end_turn(&self, outcome: crate::notify::TurnOutcome) {
        let Some(source) = self.open_turn.lock().unwrap().take() else {
            // No turn was open (command backstop): never flush, but still
            // clear the flag the command set.
            self.set_running(false);
            return;
        };
        if let Err(e) = self.flush_conversation(true) {
            self.report_save_failure("this conversation", &e);
        }
        // I2: state first — a consumer that reacts by reading state (e.g.
        // `GET /api/conversations` `running`) sees the turn ended by the
        // time the event arrives.
        self.set_running(false);
        let Some(tx) = self.turn_ends.clone() else {
            return;
        };
        // One `current_conversation` lock for the `(id, title)` pair — the
        // full-conversation clone is not needed here.
        let (convo, title) = {
            let guard = self.current_conversation.lock().unwrap();
            match guard.as_ref() {
                Some(conv) => (conv.id, conv.title.clone()),
                None => return,
            }
        };
        // `Err` = no receivers (TUI/stdio, no SSE client) — fine by design.
        let _ = tx.send(crate::notify::TurnEnd {
            convo,
            title,
            outcome,
            source,
            ts: chrono::Utc::now().timestamp_millis(),
        });
    }

    /// The current turn's cancellation token. Cancelling it ⇒ the turn's
    /// future is dropped at the next poll, which unwinds the in-flight
    /// provider HTTP request, the in-flight tool call, the in-flight
    /// sub-agent, and — via `PtyHandle::drop` — the foreground PTY child.
    /// Cloning is cheap (Arc-backed). Replaced with a fresh token by
    /// [`Self::set_running`] on every `true` write (design D-D), so a Stop
    /// pressed while idle cannot poison the next turn.
    pub fn turn_cancel_token(&self) -> CancellationToken {
        self.turn_cancel.read().unwrap().clone()
    }

    // ── Sub-agent pause (pause-subagents) ─────────────────────────────────────

    /// The cooperative pause gate for the currently-running sub-agent.
    ///
    /// Shared (`Arc`) so the hook integration's checkpoints and the
    /// `request_pause`/`resume` paths observe the same request flag.
    /// Tests and the agent loop use this to inspect `is_pause_requested`.
    pub fn pause_gate(&self) -> Arc<crate::state::pause::PauseGate> {
        self.pause_gate.clone()
    }

    /// Mark a sub-agent as running and return a guard that clears the slot
    /// (and resets the gate) when the run ends.
    ///
    /// Sets `AppState.sub_agent` to `Some { role, pausable, pause: Running }`
    /// and notifies subscribers. The returned guard is the *sole* owner of
    /// the slot's lifetime: dropping it (sub-agent finished, errored, or was
    /// stopped) clears `sub_agent` to `None` and resets the pause gate so a
    /// fresh run starts clean.
    pub fn begin_sub_agent(&self, role: &str, pausable: bool) -> SubAgentRunGuard {
        // A fresh run starts with no stale pause request or parked clock.
        self.pause_gate.reset();
        {
            let mut state = self.state.write().unwrap();
            state.sub_agent = Some(crate::ui::app_state::SubAgentRun {
                role: role.to_string(),
                pausable,
                pause: crate::ui::app_state::PauseState::Running,
            });
            self.notify_update(&state);
        }
        // The guard holds a `Weak` so it can clear the slot on drop without
        // keeping the manager alive. A bare `StateManager::new()` (no
        // `self_ref`) yields a guard whose drop is a no-op — fine for the
        // state-only paths; production always uses `new_arc`.
        let weak = self.self_ref.read().unwrap().clone();
        // Mirror actual park/unpark onto the UI (Pausing → Paused → Running)
        // so the status can show `Paused`, not just `Pausing`. Spawned only
        // when a runtime exists — sync unit tests have none, and there the
        // pause state moves via `request_pause`/`resume` directly.
        let pause_watcher = match (tokio::runtime::Handle::try_current(), weak.clone()) {
            (Ok(handle), Some(sm_weak)) => {
                let gate = self.pause_gate.clone();
                Some(handle.spawn(async move {
                    let mut rx = gate.subscribe_parked();
                    while rx.changed().await.is_ok() {
                        let parked = *rx.borrow_and_update();
                        if let Some(sm) = sm_weak.upgrade() {
                            sm.set_sub_agent_pause(parked);
                        }
                    }
                }))
            }
            _ => None,
        };
        SubAgentRunGuard {
            state_manager: weak,
            pause_watcher,
        }
    }

    /// Request the currently-running sub-agent pause at its next checkpoint.
    ///
    /// No-op if no sub-agent is running or it is not pausable. Otherwise
    /// sets `AppState.sub_agent.pause` to `Pausing` and calls
    /// [`PauseGate::request_pause`]. Idempotent.
    pub fn request_pause(&self) {
        let mut state = self.state.write().unwrap();
        let Some(run) = state.sub_agent.as_mut() else {
            return; // no sub-agent running
        };
        if !run.pausable {
            return; // not pausable — ignore
        }
        if run.pause != crate::ui::app_state::PauseState::Running {
            return; // already pausing or paused — idempotent
        }
        run.pause = crate::ui::app_state::PauseState::Pausing;
        let snapshot = state.clone();
        drop(state);
        self.pause_gate.request_pause();
        self.notify_update(&snapshot);
    }

    /// Resume a paused (or pausing) sub-agent.
    ///
    /// No-op if no sub-agent is running. Otherwise calls
    /// [`PauseGate::resume`] and sets `AppState.sub_agent.pause` to
    /// `Running`. Idempotent.
    pub fn resume(&self) {
        let mut state = self.state.write().unwrap();
        let Some(run) = state.sub_agent.as_mut() else {
            return; // no sub-agent running
        };
        if run.pause == crate::ui::app_state::PauseState::Running {
            return; // already running — idempotent
        }
        run.pause = crate::ui::app_state::PauseState::Running;
        let snapshot = state.clone();
        drop(state);
        self.pause_gate.resume();
        self.notify_update(&snapshot);
    }

    /// Clear the sub-agent slot and reset the pause gate. Called by
    /// [`SubAgentRunGuard::drop`]. Idempotent.
    fn end_sub_agent(&self) {
        let mut state = self.state.write().unwrap();
        state.sub_agent = None;
        let snapshot = state.clone();
        drop(state);
        self.pause_gate.reset();
        self.notify_update(&snapshot);
    }

    /// Move the running sub-agent's pause state on an actual gate park/unpark:
    /// park takes `Pausing` → `Paused`, unpark takes `Paused` → `Running`.
    /// Called by the parked watcher spawned in [`Self::begin_sub_agent`];
    /// no-op (no broadcast) when the slot is empty or the transition doesn't
    /// apply.
    fn set_sub_agent_pause(&self, parked: bool) {
        let mut state = self.state.write().unwrap();
        let Some(run) = state.sub_agent.as_mut() else {
            return;
        };
        let changed = match (parked, run.pause) {
            (true, crate::ui::app_state::PauseState::Pausing) => {
                run.pause = crate::ui::app_state::PauseState::Paused;
                true
            }
            (false, crate::ui::app_state::PauseState::Paused) => {
                run.pause = crate::ui::app_state::PauseState::Running;
                true
            }
            _ => false,
        };
        if changed {
            self.notify_update(&state);
        }
    }

    /// Signal the UI to quit on its next tick (the `/exit` command path).
    ///
    /// Bypasses the Ctrl+C confirmation dialog — `/exit` is an explicit,
    /// unconditional request. Idempotent: calling twice is harmless.
    /// Notifies subscribers so the View's skip-idle-tick guard wakes up
    /// and observes the flag.
    pub fn request_exit(&self) {
        let mut state = self.state.write().unwrap();
        state.exit_requested = true;
        self.notify_update(&state);
    }

    /// Whether an exit has been requested (Views read this each tick).
    pub fn exit_requested(&self) -> bool {
        self.state.read().unwrap().exit_requested
    }

    /// Update chat state entirely
    pub fn update_chat_state(&self, chat_state: ChatState) {
        let mut state = self.state.write().unwrap();
        state.chat = chat_state;
        self.notify_update(&state);
    }

    /// Update TODO state — syncs with core TodoList
    pub fn update_todo(&self, todo_list: &TodoList) {
        let items: Vec<TodoItem> = todo_list.list().iter().map(TodoItem::from).collect();

        let mut state = self.state.write().unwrap();
        state.todo.items = items;
        self.notify_update(&state);
    }

    /// Update TODO state entirely
    pub fn update_todo_state(&self, todo_state: TodoState) {
        let mut state = self.state.write().unwrap();
        state.todo = todo_state;
        self.notify_update(&state);
    }

    /// Update session state entirely
    pub fn update_session_state(&self, session_state: SessionState) {
        let mut state = self.state.write().unwrap();
        state.stats = session_state;
        self.notify_update(&state);
    }

    /// Set the model name in stats
    pub fn set_model(&self, model: String) {
        let mut state = self.state.write().unwrap();
        state.stats.model = model;
        self.notify_update(&state);
    }

    /// Set the active provider name (informational handle from the
    /// providers list — `"openrouter"`, `"patchnotes"`, etc.).
    /// Together with `set_model`, stamps the wire-id pair onto
    /// AppState. Used at boot and on `/model` switch.
    pub fn set_provider_name(&self, provider_name: String) {
        let mut state = self.state.write().unwrap();
        state.stats.provider_name = provider_name;
        self.notify_update(&state);
    }

    /// Get the current provider name (empty string if unset).
    pub fn get_provider_name(&self) -> String {
        self.state.read().unwrap().stats.provider_name.clone()
    }

    /// Get the current model wire id (empty string if unset).
    pub fn get_model(&self) -> String {
        self.state.read().unwrap().stats.model.clone()
    }

    /// Set the active model alias (display-only — the user-facing
    /// handle from [`crate::config::ModelRegistry`]). Status bar reads
    /// this; persistence does NOT — saved conversations carry
    /// `(provider_name, model)` instead. Updating the alias has zero
    /// effect on what gets written to disk.
    pub fn set_model_alias(&self, alias: String) {
        let mut state = self.state.write().unwrap();
        state.stats.model_alias = alias;
        self.notify_update(&state);
    }

    /// Get the current display alias (empty string if unset).
    pub fn get_model_alias(&self) -> String {
        self.state.read().unwrap().stats.model_alias.clone()
    }

    /// Update context state
    pub fn update_context(&self, context_state: ContextState) {
        let mut state = self.state.write().unwrap();
        state.context = context_state;
        self.notify_update(&state);
    }

    /// Set agent status message (e.g., "Compacting...", "Stopped")
    pub fn set_status(&self, message: Option<String>) {
        let mut state = self.state.write().unwrap();
        state.status_message = message;
        self.notify_update(&state);
    }

    /// Increment the queued-input counter (event loop, on enqueue).
    ///
    /// Drives the `⏳ N queued` status-bar hint. See `make-flow-great-again.md`.
    pub fn increment_pending_input(&self) {
        let mut state = self.state.write().unwrap();
        state.pending_input_count = state.pending_input_count.saturating_add(1);
        self.notify_update(&state);
    }

    /// Decrement the queued-input counter (agent loop, on dequeue).
    pub fn decrement_pending_input(&self) {
        let mut state = self.state.write().unwrap();
        state.pending_input_count = state.pending_input_count.saturating_sub(1);
        self.notify_update(&state);
    }

    /// Force the queued-input counter to a given value.
    ///
    /// Used by the event loop on `/stop` to zero the count immediately so the
    /// status bar updates the moment the user requests the stop, even though
    /// the agent loop will dispose of the queued items shortly after.
    pub fn set_pending_input_count(&self, n: usize) {
        let mut state = self.state.write().unwrap();
        state.pending_input_count = n;
        self.notify_update(&state);
    }

    /// Add a system message to the chat
    pub fn add_system_message(&self, content: String) {
        let msg = ChatMessage::system(content);
        self.update_chat(msg);
    }

    /// Broadcast current state to all subscribers.
    /// Removes dead subscribers (receivers that have been dropped).
    fn notify_update(&self, state: &AppState) {
        // Bump the revision before cloning/dispatching so any thread that
        // reads `revision()` between a mutation and the broadcast sees the
        // new value. Every mutation path in this file goes through
        // `notify_update`, so this is the single source of truth.
        self.revision.fetch_add(1, Ordering::Release);

        // Headless optimization: if no one is listening, skip the whole
        // AppState clone/strip/send dance — it was wasted CPU. The TUI and
        // other in-process consumers still see the change via revision(),
        // and a new subscriber will get a current snapshot on subscribe.
        if self.subscribers.read().unwrap().is_empty() {
            return;
        }

        let mut state = state.clone();
        self.strip_thinking_from_app_state(&mut state);
        let mut dead = Vec::new();
        let mut subs = self.subscribers.write().unwrap();
        for (i, sender) in subs.iter().enumerate() {
            // Use try_send to avoid blocking — if the buffer is full, skip this subscriber
            if sender.try_send(state.clone()).is_err() {
                dead.push(i);
            }
        }
        // Remove dead subscribers in reverse order
        for i in dead.into_iter().rev() {
            subs.remove(i);
        }
    }

    /// Server-side gate for `display_reasoning` (design §5). When the gate
    /// is closed, clears every `ChatMessage.thinking` vector on the
    /// provided `AppState` clone so the broadcast snapshot contains no
    /// thinking field (the custom serializer skips empty vecs). The
    /// persisted state and the LLM wire are untouched.
    fn strip_thinking_from_app_state(&self, state: &mut AppState) {
        let display_reasoning = *self.display_reasoning.read().unwrap();
        if !display_reasoning {
            for msg in &mut state.chat.messages {
                msg.thinking.clear();
            }
        }
    }

    /// Current state revision — monotonically increasing counter bumped on
    /// every mutation. Views compare this against their last-rendered value
    /// to decide whether a redraw is necessary.
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    /// Get a clone of the internal state Arc
    pub fn state_arc(&self) -> Arc<RwLock<AppState>> {
        self.state.clone()
    }

    /// Update the entire state — used when multiple fields have been modified
    pub fn update_state(&self, new_state: AppState) {
        let mut state = self.state.write().unwrap();
        *state = new_state;
        self.notify_update(&state);
    }

    // ── Conversation Management ────────────────────────────────────────────────

    /// Create a new conversation with the active model's full wire
    /// identity and the directory it is rooted in, and set it as current.
    ///
    /// `(provider_name, model)` is the persisted re-activation key for
    /// `/load` — see [`Conversation::new`]. Boot, `/new`, and `/model`
    /// switch all funnel through here so saved files always carry the
    /// stable wire id.
    ///
    /// `cwd` is the directory tree this conversation is bound to —
    /// the per-session `session_cwd` for normal mints, or the new
    /// target for `/cd`. The conversation is persisted 1:1 with this
    /// path; `/load` reapplies it.
    pub fn create_conversation(
        &self,
        name: String,
        provider_name: String,
        model: String,
        cwd: String,
    ) {
        // Snapshot the selection under the state lock and release it *before*
        // locking the conversation — never hold both guards together (plan §4).
        // `/new` mints on the current selection: the `(profile, agent)` pair
        // and its subagent overrides survive persistence/reload (I-3: the
        // live mirror must keep agreeing with the current conversation, or
        // the rebuild seam loses the bound).
        let selection = self.state.read().unwrap().selection.clone();
        let mut conv = Conversation::new(name, provider_name, model, cwd);
        conv.agent = (!selection.agent.is_empty()).then(|| selection.agent.clone());
        conv.profile = (!selection.profile.is_empty()).then(|| selection.profile.clone());
        conv.subagent_models = selection.subagent_models.clone();
        *self.current_conversation.lock().unwrap() = Some(conv);
        self.mirror_conversation_to_state();
    }

    /// Publish the profile catalogue (`Config::parse`'s `Catalog` projected
    /// into the §8.7 wire shape, repo first). Stamped at session build and
    /// after every reload; "no profiles configured" is an empty vec, never a
    /// separate flag.
    pub fn set_catalog(&self, catalog: Vec<crate::config::resolve::ProfileInfo>) {
        let mut state = self.state.write().unwrap();
        state.catalog = catalog;
        self.notify_update(&state);
    }

    /// The `(profile, agent)` this conversation is bound to. Reads the live
    /// `AppState` mirror — the same value [`Self::set_selection`] writes.
    pub fn selection(&self) -> crate::config::resolve::Selection {
        self.state.read().unwrap().selection.clone()
    }

    /// Whether the current conversation has had a real turn (any user or agent
    /// message). System banners don't count — a fresh session showing only a
    /// welcome/warning is still "not started". This is the lock signal for the
    /// selection: mutable before the first turn, frozen after.
    pub fn conversation_has_turns(&self) -> bool {
        use crate::ui::app_state::MessageRole;
        self.state
            .read()
            .unwrap()
            .chat
            .messages
            .iter()
            .any(|m| matches!(m.role, MessageRole::User | MessageRole::Agent))
    }

    /// Record the selection: onto the current conversation (persisted on the
    /// next save) and into the live `AppState`. The caller owns the
    /// lock-after-first-turn rule, the boot `--profile` pin and the agent
    /// rebuild — this only records the fact.
    ///
    /// **Lock rule:** the conversation guard is taken and released before the
    /// state guard. Holding both would invert the `state → current_conversation`
    /// order the persist path uses and deadlock (see
    /// `set_selection_and_flush_conversation_do_not_deadlock`).
    pub fn set_selection(&self, selection: crate::config::resolve::Selection) {
        if let Some(conv) = self.current_conversation.lock().unwrap().as_mut() {
            conv.agent = Some(selection.agent.clone());
            conv.profile = Some(selection.profile.clone());
            conv.subagent_models = selection.subagent_models.clone();
        }
        let mut state = self.state.write().unwrap();
        state.selection = selection;
        self.notify_update(&state);
    }

    /// Stamp the tabs the client should render under this session's active
    /// profile (now the bound profile's `tabs`) into the live `AppState`.
    /// Called at session build and after every successful config reload; a
    /// call REPLACES the previous set wholesale (no merge), so a re-stamp
    /// never leaves a stale profile's tab set behind.
    pub fn set_visible_tabs(&self, visible_tabs: Vec<String>) {
        let mut state = self.state.write().unwrap();
        state.visible_tabs = visible_tabs;
        self.notify_update(&state);
    }

    /// Stamp whether this session runs under a boot `--profile` pin. The
    /// pin is fixed for the process lifetime, so session build is the only
    /// caller; the wire derives `settings_available = !profile_pinned`.
    pub fn set_profile_pinned(&self, pinned: bool) {
        let mut state = self.state.write().unwrap();
        state.profile_pinned = pinned;
        self.notify_update(&state);
    }

    /// Re-stamp the current conversation's wire identity `(provider_name,
    /// model)`. Used when a profile/agent selection swaps the
    /// conversation's model in place: the conversation keeps its id
    /// (sticky `?convo=`) but its persisted re-activation key must
    /// follow the model it actually runs on.
    pub fn set_conversation_wire_id(&self, provider_name: String, model: String) {
        if let Some(conv) = self.current_conversation.lock().unwrap().as_mut() {
            conv.provider_name = provider_name;
            conv.model = model;
        }
        self.mirror_conversation_to_state();
    }

    /// Mirror the current conversation's identity into `AppState.conversation`
    /// so Views (the web UI) can read the live conversation id — the sticky
    /// `?convo=` URL binding depends on it. Derived truth, refreshed at every
    /// identity/title change (create / load / provisional title / rename).
    /// `None` when no conversation is set.
    ///
    /// Only eager fields are mirrored: message rows and metadata are
    /// flush-time projections of `AppState.chat`, so a count or timestamp
    /// here would go stale between boundaries.
    fn mirror_conversation_to_state(&self) {
        let current = self.current_conversation.lock().unwrap().as_ref().map(|c| {
            let cs = crate::ui::app_state::ConversationState::new(
                c.id.to_string(),
                c.title.clone().unwrap_or_else(|| c.name.clone()),
                c.model.clone(),
            );
            (cs, c.history_epoch)
        });
        let (meta, history_epoch) = current.map(|(m, e)| (Some(m), e)).unwrap_or((None, 0));
        let mut state = self.state.write().unwrap();
        state.conversation = meta;
        state.history_epoch = history_epoch;
        self.notify_update(&state);
    }

    /// Mint the boot conversation from the active wire id, but only if none
    /// is current. Idempotent — a no-op once a conversation exists, so a
    /// pre-created (or resumed) session suppresses it. `model_fallback`
    /// covers callers that never stamped a model (test harnesses).
    ///
    /// `cwd` is the per-session `session_cwd` the caller has already
    /// resolved (resume → saved cwd, or boot cwd). It is persisted into
    /// the conversation 1:1 — `/load` re-applies it on the next session.
    /// Mandatory `&Path` (no `Option`): the caller's job to know the
    /// session's cwd by the time this fires.
    pub fn ensure_boot_conversation(&self, cwd: &std::path::Path, model_fallback: &str) {
        if self.has_current_conversation() {
            return;
        }
        let name = format!(
            "Conversation {}",
            chrono::Local::now().format("%Y-%m-%d %H:%M")
        );
        let provider_name = self.get_provider_name();
        let model = {
            let m = self.get_model();
            if m.is_empty() {
                model_fallback.to_string()
            } else {
                m
            }
        };
        self.create_conversation(
            name,
            provider_name,
            model,
            cwd.to_string_lossy().into_owned(),
        );
    }

    /// List all saved conversations
    pub fn list_conversations(&self) -> Option<Vec<ConversationSummary>> {
        self.storage.as_ref().and_then(|s| s.list().ok())
    }

    /// Load a conversation by ID into current.
    ///
    /// Target first, then flush: a failed load leaves the outgoing
    /// conversation's live rows untouched and unsaved (no partial-state
    /// teardown), while a successful load snapshots the outgoing chat before
    /// `sync_from_conversation` overwrites it.
    ///
    /// Failure handling is deliberately asymmetric:
    ///
    /// - **same id** (`/load` on the conversation already open — a no-op
    ///   reload): requires the outgoing flush to succeed, then re-reads and
    ///   swaps that snapshot in (the first read predates the flush), so
    ///   `/load <current>` restores the durable transcript and epoch instead of
    ///   rolling the live chat back. A failed flush refuses the reload and
    ///   returns the flush error: nothing was swapped, the live rows are still
    ///   the only copy, a later boundary can retry them, and the caller cannot
    ///   announce a load that did not happen.
    /// - **different id**: a failed flush is reported *after* the swap so the
    ///   warning survives in the loaded chat, and the load proceeds to the
    ///   target. The swap drops the outgoing rows from memory, so that flush
    ///   was the last chance for them — a failure there is unrecoverable.
    pub fn load_conversation(&self, id: Uuid) -> anyhow::Result<()> {
        if let Some(ref storage) = self.storage {
            // Held for the whole load: the pre-load flush, the swap and
            // `sync_from_conversation` are one writer, so no concurrent flush
            // can invert the locks or project the outgoing chat into `conv`.
            let _persist = self.persist.lock().unwrap();
            let conv = storage.load(id)?;
            let flush_error = self.flush_conversation_locked(true).err();
            let conv = if self.get_current_conversation_id() == Some(id) {
                if let Some(e) = flush_error {
                    // Refusing the reload keeps the live rows; return the error
                    // so `/load` reports a failure instead of "Loaded".
                    self.report_save_failure("the previous conversation", &e);
                    return Err(e);
                }
                storage.load(id)?
            } else {
                conv
            };
            *self.current_conversation.lock().unwrap() = Some(conv);
            self.sync_from_conversation();
            // Restore the saved selection so a resumed conversation rebuilds
            // on its bound and the Agents panel shows the right row. A name
            // that is no longer configured is dropped by the caller
            // (`resolve_saved_selection`), not here.
            let restored = self
                .current_conversation
                .lock()
                .unwrap()
                .as_ref()
                .map(|c| crate::config::resolve::Selection {
                    agent: c.agent.clone().unwrap_or_default(),
                    profile: c.profile.clone().unwrap_or_default(),
                    subagent_models: c.subagent_models.clone(),
                })
                .unwrap_or_default();
            {
                let mut state = self.state.write().unwrap();
                state.selection = restored;
            }
            // Background processes are scoped to the conversation they
            // were spawned in. Loading a different conversation severs
            // that context. See `bash-background.md` edge-case table.
            {
                let mut reg = self.bg.lock().unwrap();
                reg.clear();
            }
            self.update_bg_state();
            // Foreground bash panel is also conversation-scoped — a
            // load is a fresh conversation, restore (state, visibility)
            // to defaults so a stale Finished frame (or a lingering
            // ClosedByUser override) doesn't bleed across.
            self.reset_bash_panel();
            // Publish the loaded conversation's identity so the web URL
            // binding (`?convo=`) reflects the resumed conversation.
            self.mirror_conversation_to_state();
            if let Some(e) = flush_error {
                self.report_save_failure("the previous conversation", &e);
            }
        }
        Ok(())
    }

    /// Peek at a saved conversation's wire identity
    /// `(provider_name, model)` without loading it into the current
    /// slot. Used by `/load` for the pre-flight availability check —
    /// the current conversation must survive a rejected load with no
    /// partial-state teardown. Pre-v5 files (which never wrote
    /// `provider_name`) return `("", model)`; the wire-id lookup
    /// then misses cleanly and `/load` emits the canonical
    /// `Model 'x/y' not available.` diagnostic.
    pub fn peek_conversation_wire_id(&self, id: Uuid) -> anyhow::Result<(String, String)> {
        let storage = self
            .storage
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("conversation storage is not configured"))?;
        let conv = storage.load(id)?;
        Ok((conv.provider_name, conv.model))
    }

    /// Peek at a saved conversation's persisted selection `(profile, agent)`
    /// without loading it. Used by `create_session` on the resume path to
    /// build the boot agent on the right bound *before* the conversation is
    /// loaded. Pre-selection files return `None`.
    pub fn peek_conversation_selection(
        &self,
        id: Uuid,
    ) -> anyhow::Result<Option<crate::config::resolve::Selection>> {
        let storage = self
            .storage
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("conversation storage is not configured"))?;
        let conv = storage.load(id)?;
        let (agent, profile) = (conv.agent, conv.profile);
        match (agent, profile) {
            (None, None) => Ok(None),
            (agent, profile) => Ok(Some(crate::config::resolve::Selection {
                agent: agent.unwrap_or_default(),
                profile: profile.unwrap_or_default(),
                subagent_models: conv.subagent_models,
            })),
        }
    }

    /// Peek at a saved conversation's persisted `cwd` without loading
    /// it. Used by `create_session` to resolve the per-session
    /// `session_cwd` on the resume path — the conversation is loaded
    /// only *after* the agent is built, so tools snapshot the right
    /// value. Pre-cwd files return `""`; the caller treats that as
    /// "no saved cwd" and falls back to the boot cwd.
    pub fn peek_conversation_cwd(&self, id: Uuid) -> anyhow::Result<String> {
        let storage = self
            .storage
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("conversation storage is not configured"))?;
        Ok(storage.load(id)?.cwd)
    }

    /// Get the current conversation ID
    pub fn get_current_conversation_id(&self) -> Option<Uuid> {
        self.current_conversation
            .lock()
            .unwrap()
            .as_ref()
            .map(|c| c.id)
    }

    /// Get the current conversation
    pub fn get_current_conversation(&self) -> Option<Conversation> {
        self.current_conversation.lock().unwrap().clone()
    }

    /// Check if there is a current conversation
    pub fn has_current_conversation(&self) -> bool {
        self.current_conversation.lock().unwrap().is_some()
    }

    /// Clear the current conversation
    pub fn clear_current_conversation(&self) {
        *self.current_conversation.lock().unwrap() = None;
    }

    /// Save the current conversation to storage — the explicit `/save` path
    /// (and the title / rename writers). Returns the storage error instead of
    /// swallowing it so a caller can tell the user the snapshot is not durable.
    ///
    /// Lock discipline lives in [`Self::flush_conversation`]: sync first, then
    /// lock; never call `sync_to_conversation` under `current_conversation`.
    pub fn save_conversation(&self) -> anyhow::Result<()> {
        self.flush_conversation(false)
    }

    /// The single persistence primitive: project the live `AppState` (chat,
    /// stats, todos) into `current_conversation`, then `storage.save`.
    ///
    /// `skip_if_empty` is for lifecycle boundaries (`end_turn`, `/load`, and
    /// every reset/swap verb through [`Self::reset_conversation_state`], plus
    /// teardown): a conversation with no message rows is not worth a file, so
    /// a never-used conversation stays off disk. Explicit saves pass `false`.
    ///
    /// Errors are returned, not swallowed — boundary callers log *and* surface
    /// a System warning while a chat is live. There is no retry loop, and retry
    /// is only possible while the live rows survive: a later boundary snapshots
    /// the whole current state again, so a turn-boundary failure can be made
    /// good by the next one. Clearing/swapping/teardown boundaries
    /// ([`Self::reset_conversation_state`], a cross-id `/load`, controlled
    /// teardown) are **last-chance** writes — after the clear or swap the
    /// outgoing rows are gone, so a failure there is unrecoverable.
    ///
    /// Takes `persist` for the whole body: two writers interleaving would
    /// deadlock (`state.read` → conv vs `sync_from_conversation`'s conv →
    /// `state.write`) and race `save`'s per-conversation temp path + rename.
    pub(crate) fn flush_conversation(&self, skip_if_empty: bool) -> anyhow::Result<()> {
        let _persist = self.persist.lock().unwrap();
        self.flush_conversation_locked(skip_if_empty)
    }

    /// [`Self::flush_conversation`] with `persist` already held by the caller
    /// (`load_conversation` flushes inside its own guarded swap region).
    fn flush_conversation_locked(&self, skip_if_empty: bool) -> anyhow::Result<()> {
        // Decide emptiness from the live chat BEFORE projecting: syncing an
        // empty chat into `current_conversation` would clobber the rows of a
        // conversation that was just flushed and cleared (the `/new` → reload
        // path), and a skipped boundary must not mutate the projection.
        if skip_if_empty
            && !self
                .state
                .read()
                .unwrap()
                .chat
                .messages
                .iter()
                .any(|m| m.role != crate::ui::app_state::MessageRole::System)
        {
            return Ok(());
        }
        // Sync chat + stats into the conversation BEFORE taking the lock
        // (`std::sync::Mutex` is non-reentrant; sync re-locks it).
        self.sync_to_conversation();
        let guard = self.current_conversation.lock().unwrap();
        let Some(conv) = guard.as_ref() else {
            return Ok(());
        };
        let Some(storage) = self.storage.as_ref() else {
            return Ok(());
        };
        storage.save(conv)
    }

    /// Report a failed persistence attempt: a log line for the operator and a
    /// System row for the user. The row is presentation-only (System rows are
    /// never synced), so it cannot become part of the snapshot. Borrows the
    /// error so a caller that also returns it does not lose the message.
    fn report_save_failure(&self, what: &str, e: &anyhow::Error) {
        tracing::error!("Failed to save {what}: {e}");
        self.add_system_message(format!("⚠ Failed to save {what}: {e}"));
    }

    /// Delete a conversation by ID
    pub fn delete_conversation(&self, id: Uuid) -> anyhow::Result<()> {
        if let Some(ref storage) = self.storage {
            // If deleting current conversation, clear it. No pre-flush: the
            // caller is discarding the conversation, so pending rows die with
            // it rather than being written on the way out.
            if self.get_current_conversation_id() == Some(id) {
                self.clear_current_conversation();
                self.clear_chat();
            }
            storage.delete(id)?;
            // Bytes die with the conversation (best-effort; a failure here
            // must not fail the delete that already succeeded).
            self.uploads.remove_conversation(id);
            Ok(())
        } else {
            Err(anyhow::anyhow!("Storage not configured"))
        }
    }

    /// Export a conversation by ID in the specified format (json or markdown)
    pub fn export_conversation(&self, id: Uuid, format: &str) -> anyhow::Result<String> {
        if let Some(ref storage) = self.storage {
            let conv = storage.load(id)?;
            match format {
                "markdown" | "md" => self.export_markdown(&conv),
                "json" => self.export_json(&conv),
                _ => Err(anyhow::anyhow!(
                    "Unknown format '{}'. Use 'json' or 'markdown'.",
                    format
                )),
            }
        } else {
            Err(anyhow::anyhow!("Storage not configured"))
        }
    }

    /// Export conversation as markdown
    fn export_markdown(&self, conv: &Conversation) -> anyhow::Result<String> {
        use crate::conversation::Message as ConvMsg;

        let mut output = format!("# {}\n\n", conv.name);
        output.push_str(&format!("**Model:** {}\n", conv.model));
        output.push_str(&format!(
            "**Created:** {}\n\n",
            conv.created_at.format("%Y-%m-%d %H:%M:%S")
        ));

        for msg in &conv.messages {
            match msg {
                ConvMsg::User { content, .. } => {
                    output.push_str(&format!("## User\n\n{}\n\n", content));
                }
                ConvMsg::Assistant { content, .. } => {
                    output.push_str(&format!("## Assistant\n\n{}\n\n", content));
                }
                ConvMsg::ToolCall {
                    tool_name,
                    arguments,
                    ..
                } => {
                    output.push_str(&format!(
                        "### Tool Call: {}\n\n```json\n{}\n```\n\n",
                        tool_name, arguments
                    ));
                }
                ConvMsg::ToolResult {
                    tool_name, result, ..
                } => {
                    output.push_str(&format!("### Tool Result: {}\n\n{}\n\n", tool_name, result));
                }
                ConvMsg::Summary { content, .. } => {
                    output.push_str(&format!("## Summary\n\n{}\n\n", content));
                }
            }
        }

        Ok(output)
    }

    /// Export conversation as JSON
    fn export_json(&self, conv: &Conversation) -> anyhow::Result<String> {
        serde_json::to_string_pretty(conv)
            .map_err(|e| anyhow::anyhow!("JSON serialization failed: {}", e))
    }

    /// Rename the current conversation by setting its display title.
    ///
    /// Sets the `title` field (which takes precedence in the `/conversations`
    /// listing) rather than the creation `name`, so the change is immediately
    /// visible, and `/rename` is terminal: a definitive title, so the LLM
    /// upgrade can never overwrite the user's name.
    ///
    /// Returns `Err` only when there is nothing to rename (no current
    /// conversation). The rename itself is already complete in memory once
    /// the title is set, so a failed save is reported as a warning via
    /// [`Self::report_save_failure`] — never as a failed rename, and the new
    /// title stays.
    pub fn rename_conversation(&self, name: String) -> anyhow::Result<()> {
        {
            let mut guard = self.current_conversation.lock().unwrap();
            if let Some(ref mut conv) = *guard {
                conv.set_definitive_title(name);
            } else {
                return Err(anyhow::anyhow!("No current conversation"));
            }
            drop(guard);
        }
        if let Err(e) = self.save_conversation() {
            self.report_save_failure("the renamed conversation", &e);
        }
        self.mirror_conversation_to_state();
        Ok(())
    }

    /// Clear chat history and current conversation
    pub fn clear_history(&self) {
        self.clear_current_conversation();
        self.clear_chat();
    }

    /// Sync chat state from current conversation (on load). Takes conv →
    /// `state.write`, the reverse of `sync_to_conversation`; that inversion is
    /// contained only because every caller holds `persist`, which a flush
    /// cannot share.
    fn sync_from_conversation(&self) {
        let conv_guard = self.current_conversation.lock().unwrap();
        if let Some(ref conv) = *conv_guard {
            let messages = crate::ui::app_state::chat_messages_from_conversation(conv);

            // Resume response ids ABOVE everything the loaded transcript
            // already used. Restarting from the in-memory counter would let a
            // fresh response mint an id a persisted row already carries, and
            // the rebuild helper would then splice two unrelated groups into
            // one wire bundle — the original 400 in a new shape.
            let persisted_high_water = messages
                .iter()
                .filter_map(|m| m.response_id)
                .max()
                .unwrap_or(0);
            {
                let mut slot = self.response.write().unwrap();
                slot.id = slot.id.max(persisted_high_water);
            }

            // Restore persisted session stats *before* dropping the conv guard
            // so we don't race with a concurrent save.
            self.stats.lock().unwrap().restore(
                conv.metadata.total_input_tokens,
                conv.metadata.total_output_tokens,
                conv.metadata.total_api_calls,
                conv.metadata.total_cost,
            );
            // total_input_tokens is lane-blind — when a sub-agent turn
            // persisted mid-delegation, restore() seeded the orchestrator
            // gate from it. Override with the lane-scoped field if present;
            // legacy files (None) keep the total_input_tokens fallback for free.
            if let Some(v) = conv.metadata.last_orchestrator_input_tokens {
                self.stats
                    .lock()
                    .unwrap()
                    .restore_orchestrator_input_tokens(v);
            }
            // Rehydrate the per-lane breakdown so the Session panel can scope to
            // a sub-agent on resume instead of reading zeros.
            self.stats
                .lock()
                .unwrap()
                .restore_lanes(conv.metadata.lanes.iter().map(|l| {
                    (
                        l.lane.clone(),
                        crate::hooks::LaneStats {
                            input_tokens: l.input_tokens,
                            output_tokens: l.output_tokens,
                            api_calls: l.api_calls,
                            cost: l.cost,
                        },
                    )
                }));

            // Restore persisted todo list
            *self.todo_list.lock().unwrap() = conv.todos.clone();

            let mut state = self.state.write().unwrap();
            state.chat.messages = messages;
            drop(state);
            drop(conv_guard);
            // Push the restored stats into AppState so the status bar reflects
            // the loaded conversation instead of the previous session's totals.
            self.sync_stats_to_ui();
            // Push restored todos into AppState so the UI panel reflects them.
            self.sync_todo_to_ui();
            // Auto-show todo panel when loaded conversation has todos
            if !self.todo_list.lock().unwrap().list().is_empty() {
                self.show_todo_panel();
            }
        }
    }

    /// Sync chat state to current conversation (before save)
    fn sync_to_conversation(&self) {
        let state = self.state.read().unwrap();
        if let Some(ref mut conv) = *self.current_conversation.lock().unwrap() {
            use crate::conversation::Message as ConvMsg;
            use crate::ui::app_state::MessageRole;

            conv.messages = state
                .chat
                .messages
                .iter()
                .filter_map(|msg| match msg.role {
                    MessageRole::User => Some(ConvMsg::User {
                        content: msg.content.clone(),
                        attachments: msg.attachments.clone(),
                        compacted: msg.compacted,
                        source: msg.source.clone(),
                        timestamp: msg.timestamp.with_timezone(&chrono::Utc),
                    }),
                    MessageRole::Agent => Some(ConvMsg::Assistant {
                        content: msg.content.clone(),
                        compacted: msg.compacted,
                        source: msg.source.clone(),
                        thinking: msg.thinking.clone(),
                        timestamp: msg.timestamp.with_timezone(&chrono::Utc),
                        response_id: msg.response_id,
                    }),
                    MessageRole::ToolCall => {
                        let tool_name = msg.tool_name.clone()?;
                        let arguments = msg.tool_args.clone().unwrap_or_default();
                        Some(ConvMsg::ToolCall {
                            tool_name,
                            arguments,
                            call_id: msg.call_id.clone(),
                            compacted: msg.compacted,
                            source: msg.source.clone(),
                            thinking: msg.thinking.clone(),
                            timestamp: msg.timestamp.with_timezone(&chrono::Utc),
                            response_id: msg.response_id,
                        })
                    }
                    MessageRole::ToolResult => {
                        let tool_name = msg.tool_name.clone()?;
                        let arguments = msg.tool_args.clone().unwrap_or_default();
                        let result = msg.tool_result.clone().unwrap_or_default();
                        Some(ConvMsg::ToolResult {
                            tool_name,
                            arguments,
                            result,
                            call_id: msg.call_id.clone(),
                            compacted: msg.compacted,
                            source: msg.source.clone(),
                            images: msg.images.clone(),
                            timestamp: msg.timestamp.with_timezone(&chrono::Utc),
                        })
                    }
                    MessageRole::Summary => Some(ConvMsg::Summary {
                        content: msg.content.clone(),
                        timestamp: msg.timestamp.with_timezone(&chrono::Utc),
                    }),
                    MessageRole::System => None,
                })
                .collect();
            conv.metadata.message_count = conv.messages.len();
            // Snapshot live SessionStats into metadata so /load on a future
            // session can hydrate the status bar from the saved JSON.
            let stats = self.stats.lock().unwrap();
            conv.metadata.total_input_tokens = stats.total_input_tokens;
            conv.metadata.total_output_tokens = stats.total_output_tokens;
            conv.metadata.total_api_calls = stats.total_api_calls;
            conv.metadata.total_cost = stats.total_cost;
            // Lane-scoped orchestrator signal must round-trip independently
            // from total_input_tokens — that field is lane-blind and gets
            // overwritten by a sub-agent's last request mid-delegation.
            conv.metadata.last_orchestrator_input_tokens = stats.last_orchestrator_input_tokens();
            conv.metadata.lanes = stats
                .lanes_sorted()
                .into_iter()
                .map(|(lane, s)| crate::conversation::LaneMetadata {
                    lane,
                    input_tokens: s.input_tokens,
                    output_tokens: s.output_tokens,
                    api_calls: s.api_calls,
                    cost: s.cost,
                })
                .collect();
            drop(stats);
            // Snapshot todo list so /load restores it on a future session.
            conv.todos = self.todo_list.lock().unwrap().clone();
            conv.updated_at = chrono::Utc::now();
        }
    }

    /// Save a conversation's **opening** user message — the one kick that
    /// gives a fresh conversation a file (and a provisional title) in the
    /// list before its first turn ends. `messages` is the persisted
    /// projection, so an empty one marks the opening message; every later
    /// mutation is deferred to the turn boundary.
    ///
    /// Mirrors into `AppState` only when a title stamp landed, so the
    /// broadcast carries the fresh name.
    fn persist_opening_user_turn(&self, mut provisional: Option<String>) {
        let stamped = {
            let mut guard = self.current_conversation.lock().unwrap();
            let Some(conv) = guard.as_mut() else {
                return;
            };
            if !conv.messages.is_empty() {
                return;
            }
            match (conv.title.is_none(), provisional.take()) {
                (true, Some(text)) => {
                    conv.set_provisional_title(text);
                    true
                }
                _ => false,
            }
        };
        if let Err(e) = self.flush_conversation(false) {
            self.report_save_failure("this conversation", &e);
        }
        if stamped {
            self.mirror_conversation_to_state();
        }
    }

    // ── Message Methods (turn-boundary persistence) ─────────────────────────────

    /// Add a user message to chat. The conversation's opening message also
    /// saves immediately (provisional title + list visibility); every later
    /// row waits for the turn boundary.
    ///
    /// Compaction is **NOT** triggered here. The `SessionHook::on_completion_call`
    /// gate (mid-loop) is the right boundary — it fires immediately before
    /// every wire request, including the first one of a new prompt, so this
    /// site doesn't need its own check. See `mid-compaction.md` § 3 Step 4.
    pub fn add_user_message(&self, content: String) {
        self.reset_turn_state();
        // Derive the provisional title before `content` moves into the row.
        let provisional = provisional_title(&content);
        let msg = ChatMessage::user(content);
        self.update_chat(msg);
        self.persist_opening_user_turn(provisional);
    }

    /// Add a synthetic user message produced by the `bash_bg` drain seam.
    /// Persisted with `MessageSource::Background { proc_ids }` so the
    /// renderer can style the row and the transcript records which
    /// background processes contributed. Written to disk at the turn boundary.
    pub fn add_user_message_from_background(&self, content: String, proc_ids: Vec<u32>) {
        self.reset_turn_state();
        let msg = ChatMessage::user_from_background(content, proc_ids);
        self.update_chat(msg);
    }

    /// Add a user message carrying file attachments.
    ///
    /// Same persistence behaviour as [`add_user_message`]; compaction is not
    /// triggered here (handled at the wire boundary by `SessionHook`).
    pub fn add_user_message_with_attachments(
        &self,
        content: String,
        attachments: Vec<crate::attachments::Attachment>,
    ) {
        self.reset_turn_state();
        // Image-only turns derive no title (blank text ⇒ None).
        let provisional = provisional_title(&content);
        let msg = ChatMessage::user_with_attachments(content, attachments);
        self.update_chat(msg);
        self.persist_opening_user_turn(provisional);
    }

    /// One place builds the assistant ChatMessage, so a new field can never be
    /// forgotten by half the callers. On the orchestrator lane the row is
    /// stamped with the open response and adopts that response's staged
    /// thinking blocks, avoiding a separate empty-content row (CONCERN 6).
    fn push_assistant(
        &self,
        source: MessageSource,
        content: String,
        thinking: Vec<crate::reasoning::ThinkingBlock>,
    ) {
        let is_orchestrator = source.is_orchestrator_lane();
        let mut msg = ChatMessage::agent(content).with_source(source);
        if is_orchestrator {
            // The open response is the single source of truth here: the
            // `thinking` argument is IGNORED on this lane. Blocks handed in
            // by a caller carry no response group, and a group-less block
            // replayed at the wire seam is the Anthropic 400.
            let id = self.current_response_id();
            msg.response_id = id;
            msg.thinking = id.map(|i| self.claim_thinking(i)).unwrap_or_default();
        } else {
            // Sub-agent lane: its blocks ride on its own row and it must not
            // consume the orchestrator's open response.
            msg.thinking = thinking;
        }
        self.update_chat(msg);
    }

    /// Reset per-turn state at a user-turn boundary. (Was `begin_turn`; renamed
    /// so the name is free for the public turn-lifecycle method.)
    fn reset_turn_state(&self) {
        self.clear_response_thinking();
    }

    /// Add an assistant message to chat.
    ///
    /// A blank reply is not a message: trim-empty content pushes no row, so
    /// the transcript never holds a blank orchestrator Agent row.
    ///
    /// Compaction is **NOT** triggered here — see [`add_user_message`].
    pub fn add_assistant_message(&self, content: String) {
        if content.trim().is_empty() {
            return;
        }
        self.push_assistant(MessageSource::Human, content, Vec::new());
    }

    /// True iff the current turn — the rows after the last User row on the
    /// orchestrator lane — already has an Agent row. The reply test the
    /// empty-final nudge consults: a blank final answer after a tool-call
    /// response's prose row is a finished turn, not an empty one.
    pub fn turn_has_reply(&self) -> bool {
        use crate::ui::app_state::MessageRole;

        let state = self.state.read().unwrap();
        state
            .chat
            .messages
            .iter()
            .rev()
            .filter(|m| m.source.is_orchestrator_lane())
            .take_while(|m| m.role != MessageRole::User)
            .any(|m| m.role == MessageRole::Agent)
    }

    /// Add an assistant message tagged with the producing lane.
    ///
    /// Orchestrator-lane rows are owned by the hook (responses that carried
    /// tool calls) and the turn loop (the final reply) — never by the event
    /// path. This seam exists for the **sub-agent** lane: its prose has no
    /// other return path (its final text becomes the `delegate` ToolResult),
    /// so `process_event_for_ui` calls this with the `SubAgent { role }`
    /// lane for sub-agent `CompletionResponse`s, surfacing that prose on its
    /// own `🧩 role` lane. Persistence keeps the lane on the serialized
    /// message; the row reaches disk at the turn boundary.
    pub fn add_assistant_message_sourced(&self, source: MessageSource, content: String) {
        self.push_assistant(source, content, Vec::new());
    }

    /// Add an assistant message that carries captured Anthropic thinking
    /// blocks alongside its prose. Blocks are stored losslessly on the
    /// `ChatMessage` so `get_agent_history` can replay them into the same
    /// rig `Message::Assistant` as a `ToolCall`, per Anthropic's tool-loop
    /// contract.
    ///
    /// **Non-orchestrator lanes only**: on the orchestrator lane the blocks
    /// come from the open response ([`Self::begin_response`]) and this
    /// argument is ignored.
    pub fn add_assistant_message_with_thinking(
        &self,
        source: MessageSource,
        content: String,
        thinking: Vec<crate::reasoning::ThinkingBlock>,
    ) {
        self.push_assistant(source, content, thinking);
    }

    /// Provider-gate bool set from `ProviderInfo.preserve_reasoning && provider == "anthropic"`.
    ///
    /// `get_agent_history` consults this when assembling the rig wire —
    /// false drops `Reasoning` content from any rebuild, true lets the
    /// captured blocks through. Lives on StateManager because the
    /// rebuild helper is the only seam that needs to know, and because
    /// `/model` rebuilds need a stable place to thread it (every test
    /// path exercises this directly).
    pub fn set_wire_reasoning(&self, on: bool) {
        *self.wire_reasoning.write().unwrap() = on;
    }

    /// Display-gate bool set from `ProviderInfo.display_reasoning`.
    ///
    /// When false (the default), every web snapshot broadcast strips
    /// `ChatMessage.thinking` from the cloned `AppState` before it
    /// reaches subscribers. Signatures are never transmitted either way.
    pub fn set_display_reasoning(&self, on: bool) {
        *self.display_reasoning.write().unwrap() = on;
    }

    /// Open a new model response and stage the thinking blocks it produced.
    ///
    /// Called synchronously from `SessionHook::on_completion_response` for
    /// EVERY orchestrator response. The hook stages the blocks only when the
    /// response produces a transcript row — it speaks, or it carries a tool
    /// call (whose row it writes itself) — and passes an empty vec
    /// otherwise, so a row-less response's blocks can never leak onto a
    /// later row. Either way the call is what matters: the returned id is
    /// the only record of where one response ends and the next begins, and a
    /// response that emitted no thinking still has to close the previous
    /// one's group. Rig awaits that hook inline and `prompt_with_history`
    /// returns only afterwards, so the next `push_assistant`/`add_tool_call`
    /// is guaranteed to see what this opened.
    ///
    /// Replaces the staged blocks rather than appending — a non-empty slot
    /// here always means a consumer was skipped, and accumulating would
    /// splice one response's reasoning onto another's row.
    pub fn begin_response(&self, thinking: Vec<crate::reasoning::ThinkingBlock>) -> u64 {
        let mut slot = self.response.write().unwrap();
        if !slot.thinking.is_empty() {
            tracing::warn!(
                dropped = slot.thinking.len(),
                "overwriting staged thinking blocks — a consumer row was skipped"
            );
        }
        // Monotonic and never reset: a row holding a stale id can then never
        // collide with a live response (see `claim_thinking`).
        slot.id += 1;
        slot.thinking = thinking;
        slot.id
    }

    /// The id of the response currently open, or `None` if no response has
    /// been opened yet on this process (`id == 0`).
    pub fn current_response_id(&self) -> Option<u64> {
        let id = self.response.read().unwrap().id;
        (id != 0).then_some(id)
    }

    /// Drain the staged blocks **iff** they belong to response `id`.
    ///
    /// A row that claims a response which is no longer open gets nothing and
    /// leaves the slot alone — otherwise a late-arriving row would steal the
    /// *next* response's reasoning and replay it in front of tool calls it
    /// was never generated with (the Anthropic 400 this whole mechanism
    /// exists to prevent).
    fn claim_thinking(&self, id: u64) -> Vec<crate::reasoning::ThinkingBlock> {
        let mut slot = self.response.write().unwrap();
        if slot.id != id {
            tracing::debug!(
                claimed = id,
                open = slot.id,
                "stale response claim — thinking blocks left with the open response"
            );
            return Vec::new();
        }
        std::mem::take(&mut slot.thinking)
    }

    /// Drop the open response's blocks without closing the response.
    /// Never touches `id`: the id is a boundary marker, and rewinding it
    /// would let a later row collide with an already-materialised group.
    fn clear_response_thinking(&self) {
        self.response.write().unwrap().thinking.clear();
    }

    /// Add a tool call message to chat. An orchestrator-lane call checkpoints
    /// itself to disk immediately — crash durability: a killed turn loses no
    /// tool call. Prose rows keep the turn-boundary save.
    ///
    /// `source` tags the producing lane: [`MessageSource::Human`] for the
    /// orchestrator, [`MessageSource::SubAgent`] for a sub-agent's turn (so
    /// the renderer labels it and `get_agent_history` filters it out of the
    /// orchestrator wire context).
    ///
    /// `response_id` is the response that requested this call, captured at
    /// hook time and carried on `AgentEvent::ToolCall`. On the orchestrator
    /// lane it is stamped onto the row and used to claim that response's
    /// thinking blocks; off-lane rows never carry either (a sub-agent's
    /// reasoning rides on its own lane and must not enter the
    /// orchestrator's response groups).
    pub fn add_tool_call(
        &self,
        source: MessageSource,
        response_id: Option<u64>,
        tool_name: String,
        args: String,
        call_id: Option<String>,
    ) {
        let is_orchestrator = source.is_orchestrator_lane();
        let mut msg = ChatMessage::tool_call(&tool_name, &args, call_id).with_source(source);
        if is_orchestrator {
            msg.response_id = response_id;
            msg.thinking = response_id
                .map(|id| self.claim_thinking(id))
                .unwrap_or_default();
        }
        self.update_chat(msg);
        // Checkpoint so the call survives a crash mid-tool; best-effort — a
        // failure only logs, the next boundary retries the whole snapshot.
        if is_orchestrator && let Err(e) = self.flush_conversation(true) {
            tracing::error!("checkpoint failed after tool call: {e}");
        }
    }

    /// Add a tool result message to chat. An orchestrator-lane result
    /// checkpoints itself to disk immediately, mirroring [`Self::add_tool_call`].
    ///
    /// `source` tags the producing lane (see [`Self::add_tool_call`]).
    pub fn add_tool_result(
        &self,
        source: MessageSource,
        tool_name: String,
        args: String,
        result: String,
        call_id: Option<String>,
    ) {
        let is_orchestrator = source.is_orchestrator_lane();
        let mut msg =
            ChatMessage::tool_result(&tool_name, &args, &result, call_id).with_source(source);
        // A sub-agent row is already outside the orchestrator's live context:
        // elide the base64 now, before it reaches AppState/broadcast/disk. The
        // guard leaves live orchestrator rows raw; the ref survives either way.
        msg.elide_binary_payload();
        self.update_chat(msg);
        // Checkpoint so the result survives a crash before the next boundary;
        // best-effort — a failure only logs.
        if is_orchestrator && let Err(e) = self.flush_conversation(true) {
            tracing::error!("checkpoint failed after tool result: {e}");
        }
    }

    /// Answer the orchestrator lane's in-flight call left behind by a turn
    /// that was dropped mid-tool. The dropped turn's future killed the
    /// in-flight tool, but the transcript still holds the unanswered
    /// `ToolCall` — left bare, the wire 400s and the model is lied to.
    ///
    /// No-op unless the orchestrator lane's **tail** is a `ToolCall` (rig
    /// tool concurrency is 1, so only the tail can be unanswered). After
    /// the answer lands the tail is a `ToolResult`, so a second call is a
    /// no-op. For a `delegate` call, the sub-agent's last non-blank assistant
    /// message is quoted from the live transcript.
    ///
    /// Mutation only — returns `true` when a row was repaired. Persistence
    /// belongs to the caller's boundary: the Stop cancel arm returns
    /// `Stopped` for `end_turn(Stopped)`; the panic backstop flushes at
    /// `end_turn(Error)`; controlled teardown flushes after the abort. There
    /// is no repair on `/load` or at the next turn — a dangling call in a
    /// loaded transcript is covered by `sanitize_tool_pairs` at the wire
    /// boundary.
    pub fn close_interrupted_tool_call(&self) -> bool {
        use crate::ui::app_state::MessageRole;

        // One write-lock section: find, build, append and notify under the
        // same guard so the event-processor task can't interleave a late
        // row between the check and the append.
        {
            let mut state = self.state.write().unwrap();
            let Some(i) = state
                .chat
                .messages
                .iter()
                .rposition(|m| m.source.is_orchestrator_lane())
            else {
                return false;
            };
            let Some(call) = state.chat.messages.get(i) else {
                return false;
            };
            if call.role != MessageRole::ToolCall {
                return false;
            }
            // Every row after the lane tail is a sub-agent row by
            // construction; quote the last one that said anything, so the
            // orchestrator can tell "finished" from "mid-step".
            let quote = state
                .chat
                .messages
                .iter()
                .skip(i + 1)
                .rev()
                .find(|m| {
                    m.role == MessageRole::Agent
                        && matches!(m.source, MessageSource::SubAgent { .. })
                        && !m.content.trim().is_empty()
                })
                .map(|m| {
                    let MessageSource::SubAgent { role } = &m.source else {
                        unreachable!("every row after the lane tail is sub-agent")
                    };
                    (role.clone(), m.content.clone())
                });
            let tool = call.tool_name.clone().unwrap_or_default();
            let mut text = format!(
                "INTERRUPTED: the turn was stopped before `{tool}` returned. \
                 Its side effects may have happened; check before redoing."
            );
            if let Some((role, content)) = quote {
                text.push_str(&format!(
                    "\n\nLast message from sub-agent `{role}` before the stop:\n{content}"
                ));
            }
            let row = crate::tool_use_validator::interrupted_result(call, &text);
            state.chat.add_message(row);
            self.notify_update(&state);
            true
        }
    }

    // ── History Conversion for Agent ───────────────────────────────────────────

    /// The wire boundary's live filter: the orchestrator's live context
    /// (`is_orchestrator_context`) minus System rows — those are
    /// presentation-only and must never reach the model.
    fn is_wire_row(m: &crate::ui::app_state::ChatMessage) -> bool {
        m.is_orchestrator_context() && m.role != crate::ui::app_state::MessageRole::System
    }

    /// Convert chat messages to rig_core::Message for agent history.
    /// Produces proper rig message types:
    /// - User → `Message::User` with text content
    /// - Agent → `Message::Assistant` with text content
    /// - ToolCall → `Message::Assistant` with `AssistantContent::ToolCall`
    /// - ToolResult → `Message::User` with `UserContent::ToolResult`
    ///
    /// System messages are skipped.
    ///
    /// The trailing user message is excluded from the returned history because
    /// rig's `prompt_with_history(msg, history)` appends `msg` as the current
    /// user turn. Since `add_user_message()` is called before this method in
    /// the production flow, including it here would send the same message to
    /// the model twice.
    ///
    /// Messages are run through [`sanitize_tool_pairs`] first: this is the wire
    /// boundary, and an unpaired `ToolCall` here is a hard provider error, not
    /// a display glitch. The validator answers such a call with an
    /// `INTERRUPTED` result rather than dropping it.
    ///
    /// [`sanitize_tool_pairs`]: crate::tool_use_validator::sanitize_tool_pairs
    pub fn get_agent_history(&self) -> Vec<rig_core::completion::message::Message> {
        use crate::ui::app_state::MessageRole;

        let state = self.state.read().unwrap();

        // If the very last message of the orchestrator's live context is a User
        // message, exclude it. It will be supplied separately as the prompt
        // argument to prompt_with_history() (or by the post-compaction
        // resumption path), so including it here would duplicate the current
        // turn. Only exclude it when it's truly trailing — if there are
        // assistant/tool messages after it, it's part of the conversation
        // history and must be kept. This applies even after compaction:
        // `build_current_turn_message` already returns the latest non-compacted
        // user message as the prompt, and `build_resumption_from_tail`
        // supplies the last live message itself.
        let last_live = state
            .chat
            .messages
            .iter()
            .enumerate()
            .rev()
            .find(|(_, msg)| Self::is_wire_row(msg));
        let skip_last_idx = last_live
            .filter(|(_, msg)| msg.role == MessageRole::User)
            .map(|(i, _)| i);

        let live: Vec<&crate::ui::app_state::ChatMessage> = state
            .chat
            .messages
            .iter()
            .enumerate()
            // Isolation boundary: a sub-agent's internal turns live in the
            // transcript (for display + persistence) but must NEVER enter the
            // orchestrator model's context, and neither may System rows.
            // `is_wire_row` is the single definition of this set — see also
            // `uncompacted_message_count`, `ContextManager::compact`,
            // `build_resumption_from_tail`.
            .filter(|(_, msg)| Self::is_wire_row(msg))
            .filter(|(i, _)| Some(*i) != skip_last_idx)
            .map(|(_, msg)| msg)
            .collect();

        // Last stop before the wire: concurrent appends (the bg drain seam vs.
        // the event-processor task) can split a ToolCall/ToolResult pair, and
        // every provider 400s on that — permanently, for the rest of the
        // conversation. Answering the orphan here self-heals instead.
        let sanitized = crate::tool_use_validator::sanitize_tool_pairs(live);

        // Read the cross-provider wire gate (design §3.4). When off, no
        // ThinkingBlock survives the rebuild — even a Claude-transcript
        // loaded under a non-Anthropic provider. The capture seam already
        // prevents fresh captures outside Anthropic, so this guards
        // `/load` on a foreign provider.
        let wire_reasoning = *self.wire_reasoning.read().unwrap();
        let supports_vision = state.supports_vision;

        Self::convert_history_to_rig(&sanitized, wire_reasoning, supports_vision, self.uploads())
    }

    /// Convert ONE chat row to a rig message (the compaction-resumption
    /// prompt seam).
    ///
    /// Never emits `Reasoning`: one row is not a response, and replaying its
    /// blocks alone would split a response's thinking from the tool_uses it
    /// was generated with. [`Self::convert_history_to_rig`] is the only
    /// constructor of `AssistantContent::Reasoning`.
    ///
    /// Returns `None` for a System row: the `is_wire_row` filter excludes
    /// them from every caller — this arm is a defensive skip, not a panic.
    fn last_msg_to_rig(
        msg: &crate::ui::app_state::ChatMessage,
        supports_vision: bool,
        store: &crate::attachments::UploadStore,
    ) -> Option<rig_core::completion::message::Message> {
        use crate::ui::app_state::MessageRole;
        use rig_core::completion::message::{
            AssistantContent, Message as RigMessage, Text, ToolCall, ToolFunction, ToolResult,
            ToolResultContent, UserContent,
        };
        use rig_core::one_or_many::OneOrMany;
        let rig_message = match msg.role {
            MessageRole::User => RigMessage::User {
                content: user_content_from_chat_message(msg, supports_vision, store),
            },
            MessageRole::Agent => RigMessage::Assistant {
                id: None,
                content: OneOrMany::one(AssistantContent::Text(Text::new(msg.content.clone()))),
            },
            MessageRole::ToolCall => {
                let tool_name = match msg.tool_name.as_deref() {
                    Some(n) => n,
                    None => {
                        return Some(RigMessage::Assistant {
                            id: None,
                            content: OneOrMany::one(AssistantContent::Text(Text::new(
                                msg.content.clone(),
                            ))),
                        });
                    }
                };
                let args_str = msg.tool_args.as_deref().unwrap_or("{}");
                let arguments = serde_json::from_str(args_str)
                    .unwrap_or(serde_json::Value::Object(serde_json::Map::new()));
                let call_id = msg.call_id.clone().unwrap_or_else(|| tool_name.to_string());
                RigMessage::Assistant {
                    id: None,
                    content: OneOrMany::one(AssistantContent::ToolCall(ToolCall::new(
                        call_id,
                        ToolFunction::new(tool_name.to_string(), arguments),
                    ))),
                }
            }
            MessageRole::ToolResult => {
                let tool_name = match msg.tool_name.as_deref() {
                    Some(n) => n,
                    None => {
                        return Some(RigMessage::User {
                            content: OneOrMany::one(UserContent::Text(Text::new(
                                msg.content.clone(),
                            ))),
                        });
                    }
                };
                let result_text = msg.tool_result.as_deref().unwrap_or("");
                let call_id = msg.call_id.clone().unwrap_or_else(|| tool_name.to_string());
                RigMessage::User {
                    content: OneOrMany::one(UserContent::ToolResult(ToolResult {
                        id: call_id,
                        call_id: None,
                        content: ToolResultContent::from_tool_output(result_text),
                    })),
                }
            }
            MessageRole::Summary => RigMessage::User {
                content: OneOrMany::one(UserContent::Text(Text::new(format!(
                    "[Conversation summary] {}",
                    msg.content
                )))),
            },
            // Defensive: `is_wire_row` excludes System rows upstream.
            MessageRole::System => return None,
        };
        Some(rig_message)
    }

    /// Convert a sanitised chat slice into the rig wire array.
    ///
    /// An `Agent|ToolCall|ToolResult` run is first split into **segments**:
    /// maximal contiguous slices whose `Agent`/`ToolCall` rows share the same
    /// `response_id` (`ToolResult` rows join whichever segment is open). A run
    /// spans as many model responses as the tool loop took, and Anthropic
    /// verifies a thinking block's signature against the response it was
    /// issued with — replaying three responses' blocks in front of five
    /// tool_uses is a 400. The boundary cannot be inferred from row
    /// adjacency (rig's tool concurrency is 1, so rows are always
    /// `TC,TR,TC,TR…`), which is exactly why it is recorded.
    ///
    /// Each segment then converts in one of two shapes:
    ///   - **Segment with a `response_id`** (every row this process wrote):
    ///     ONE `RigMessage::Assistant` whose content order is
    ///     `[Reasoning…, Text?, ToolCall…]` — the response as the model
    ///     produced it, byte-identical, never split or rejoined — followed by
    ///     one `RigMessage::User` per `ToolResult` of that segment. The
    ///     Assistant message is omitted when nothing survives (no blocks, no
    ///     text, no calls — a blank legacy row).
    ///   - **Segment without one** (legacy transcript, row appended with no
    ///     response open): the legacy one-message-per-row shape, unchanged.
    ///
    /// Blocks are dropped (collapsing the first case's `Reasoning…` to empty)
    /// when `wire_reasoning == false` — so a foreign provider running a
    /// Claude transcript cannot 400 — and when the segment's `response_id`
    /// is `None`, because a block whose response group is unknown has nothing
    /// to anchor its signature to.
    ///
    /// This is the ONLY constructor of `AssistantContent::Reasoning`; see
    /// [`Self::last_msg_to_rig`] for why the single-row converter never
    /// emits one.
    fn convert_history_to_rig(
        sanitized: &[crate::ui::app_state::ChatMessage],
        wire_reasoning: bool,
        supports_vision: bool,
        store: &crate::attachments::UploadStore,
    ) -> Vec<rig_core::completion::message::Message> {
        use crate::ui::app_state::MessageRole;
        use rig_core::completion::message::{
            Message as RigMessage, Text, ToolResult, ToolResultContent, UserContent,
        };
        use rig_core::one_or_many::OneOrMany;

        let mut out: Vec<RigMessage> = Vec::new();
        let mut i = 0;
        while i < sanitized.len() {
            let msg = &sanitized[i];
            match msg.role {
                MessageRole::User => {
                    out.push(RigMessage::User {
                        content: user_content_from_chat_message(msg, supports_vision, store),
                    });
                    i += 1;
                }
                MessageRole::Summary => {
                    out.push(RigMessage::User {
                        content: OneOrMany::one(UserContent::Text(Text::new(format!(
                            "[Conversation summary] {}",
                            msg.content
                        )))),
                    });
                    i += 1;
                }
                MessageRole::System => {
                    // Defensive: `is_wire_row` excludes System rows upstream.
                    i += 1;
                }
                MessageRole::Agent | MessageRole::ToolCall => {
                    let run_start = i;
                    let mut j = i;
                    while j < sanitized.len() {
                        match sanitized[j].role {
                            MessageRole::Agent
                            | MessageRole::ToolCall
                            | MessageRole::ToolResult => j += 1,
                            _ => break,
                        }
                    }
                    let run = &sanitized[run_start..j];

                    // Split the run into per-response segments BEFORE
                    // emitting anything. A contiguous run spans as many model
                    // responses as the tool loop took, and each response's
                    // thinking blocks are signed against the tool_uses of
                    // THAT response only. `run[seg_start]` is always an
                    // Agent/ToolCall row (the run starts with one, and a
                    // segment only ever ends on one).
                    let mut seg_start = 0;
                    while seg_start < run.len() {
                        let key = run[seg_start].response_id;
                        let mut seg_end = seg_start + 1;
                        while seg_end < run.len() {
                            let m = &run[seg_end];
                            // ToolResults carry no response of their own —
                            // they join whichever segment is open.
                            if m.role == MessageRole::ToolResult || m.response_id == key {
                                seg_end += 1;
                            } else {
                                break;
                            }
                        }
                        Self::push_response_segment_to_rig(
                            &mut out,
                            &run[seg_start..seg_end],
                            key,
                            wire_reasoning,
                        );
                        seg_start = seg_end;
                    }

                    i = j;
                }
                MessageRole::ToolResult => {
                    let tool_name = match msg.tool_name.as_deref() {
                        Some(n) => n,
                        None => {
                            i += 1;
                            continue;
                        }
                    };
                    let result_text = msg.tool_result.as_deref().unwrap_or("");
                    let call_id = msg.call_id.clone().unwrap_or_else(|| tool_name.to_string());
                    out.push(RigMessage::User {
                        content: OneOrMany::one(UserContent::ToolResult(ToolResult {
                            id: call_id,
                            call_id: None,
                            content: ToolResultContent::from_tool_output(result_text),
                        })),
                    });
                    i += 1;
                }
            }
        }
        out
    }

    /// Emit ONE response segment: the rows of a single model response (plus
    /// the ToolResults that came back for it) in transcript order.
    ///
    /// `key` is the segment's `response_id`. `Some` — the rows know their
    /// response — coalesces into ONE Assistant message (the response as the
    /// model produced it); `None` (legacy transcript, row appended with no
    /// response open) keeps the legacy one-message-per-row shape and never
    /// replays reasoning, because a signature with no group is exactly what
    /// Anthropic rejects.
    fn push_response_segment_to_rig(
        out: &mut Vec<rig_core::completion::message::Message>,
        segment: &[crate::ui::app_state::ChatMessage],
        key: Option<u64>,
        wire_reasoning: bool,
    ) {
        use crate::ui::app_state::{ChatMessage, MessageRole};
        use rig_core::completion::message::{
            AssistantContent, Message as RigMessage, Reasoning, Text, ToolCall, ToolFunction,
            ToolResult, ToolResultContent, UserContent,
        };
        use rig_core::one_or_many::OneOrMany;

        let agent_row = segment.iter().find(|m| m.role == MessageRole::Agent);
        let tool_call_rows: Vec<&ChatMessage> = segment
            .iter()
            .filter(|m| m.role == MessageRole::ToolCall)
            .collect();
        let tool_result_rows: Vec<&ChatMessage> = segment
            .iter()
            .filter(|m| m.role == MessageRole::ToolResult)
            .collect();

        let blocks: Vec<crate::reasoning::ThinkingBlock> = segment
            .iter()
            .flat_map(|m| m.thinking.iter().cloned())
            .collect();
        let blocks_kept: Vec<crate::reasoning::ThinkingBlock> = if wire_reasoning && key.is_some() {
            blocks
                .into_iter()
                .filter(|b| match b {
                    crate::reasoning::ThinkingBlock::Thinking { signature, .. } => {
                        !signature.is_empty()
                    }
                    crate::reasoning::ThinkingBlock::Redacted { .. } => true,
                })
                .collect()
        } else {
            Vec::new()
        };

        if key.is_none() {
            // Legacy per-row shape: the rows don't know which response
            // produced them, so there is nothing to coalesce — one message
            // per row, the legacy single-message-per-ChatMessage output.
            // ToolResults are emitted inline to keep transcript order.
            for m in segment {
                match m.role {
                    MessageRole::Agent => {
                        out.push(RigMessage::Assistant {
                            id: None,
                            content: OneOrMany::one(AssistantContent::Text(Text::new(
                                m.content.clone(),
                            ))),
                        });
                    }
                    MessageRole::ToolCall => {
                        let Some(tool_name) = m.tool_name.as_deref() else {
                            continue;
                        };
                        let args_str = m.tool_args.as_deref().unwrap_or("{}");
                        let arguments = serde_json::from_str(args_str)
                            .unwrap_or(serde_json::Value::Object(serde_json::Map::new()));
                        let call_id = m.call_id.clone().unwrap_or_else(|| tool_name.to_string());
                        out.push(RigMessage::Assistant {
                            id: None,
                            content: OneOrMany::one(AssistantContent::ToolCall(ToolCall::new(
                                call_id,
                                ToolFunction::new(tool_name.to_string(), arguments),
                            ))),
                        });
                    }
                    MessageRole::ToolResult => {
                        let Some(tool_name) = m.tool_name.as_deref() else {
                            continue;
                        };
                        let result_text = m.tool_result.as_deref().unwrap_or("");
                        let call_id = m.call_id.clone().unwrap_or_else(|| tool_name.to_string());
                        out.push(RigMessage::User {
                            content: OneOrMany::one(UserContent::ToolResult(ToolResult {
                                id: call_id,
                                call_id: None,
                                content: ToolResultContent::from_tool_output(result_text),
                            })),
                        });
                    }
                    _ => {}
                }
            }
        } else {
            let mut content: Vec<AssistantContent> = Vec::new();
            for b in &blocks_kept {
                match b {
                    crate::reasoning::ThinkingBlock::Thinking { text, signature } => {
                        content.push(AssistantContent::Reasoning(Reasoning::new_with_signature(
                            text,
                            Some(signature.clone()),
                        )));
                    }
                    crate::reasoning::ThinkingBlock::Redacted { data } => {
                        content.push(AssistantContent::Reasoning(Reasoning::redacted(
                            data.clone(),
                        )));
                    }
                }
            }
            if let Some(agent) = agent_row
                && !agent.content.trim().is_empty()
            {
                content.push(AssistantContent::Text(Text::new(agent.content.clone())));
            }
            for tc in &tool_call_rows {
                let Some(tool_name) = tc.tool_name.as_deref() else {
                    continue;
                };
                let args_str = tc.tool_args.as_deref().unwrap_or("{}");
                let arguments = serde_json::from_str(args_str)
                    .unwrap_or(serde_json::Value::Object(serde_json::Map::new()));
                let call_id = tc.call_id.clone().unwrap_or_else(|| tool_name.to_string());
                content.push(AssistantContent::ToolCall(ToolCall::new(
                    call_id,
                    ToolFunction::new(tool_name.to_string(), arguments),
                )));
            }
            // A blank legacy row leaves nothing to say — never emit an
            // empty Assistant message.
            if !content.is_empty() {
                out.push(RigMessage::Assistant {
                    id: None,
                    content: OneOrMany::many(content).expect("non-empty: checked above"),
                });
            }

            // The response's ToolResults stay as separate `Message::User`
            // entries — only the response's own content is coalesced.
            for tr in &tool_result_rows {
                let Some(tool_name) = tr.tool_name.as_deref() else {
                    continue;
                };
                let result_text = tr.tool_result.as_deref().unwrap_or("");
                let call_id = tr.call_id.clone().unwrap_or_else(|| tool_name.to_string());
                out.push(RigMessage::User {
                    content: OneOrMany::one(UserContent::ToolResult(ToolResult {
                        id: call_id,
                        call_id: None,
                        content: ToolResultContent::from_tool_output(result_text),
                    })),
                });
            }
        }
    }

    /// Build the `rig_core::Message` representing the current user turn — the one
    /// that gets passed as the `prompt` argument to
    /// `DynAgent::prompt_with_history`, alongside the history returned by
    /// [`get_agent_history`].
    ///
    /// Uses the last non-compacted user message as the source:
    /// - text only → plain `Message::User` with a single text part
    /// - attachments present → multimodal `Message::User` with
    ///   `OneOrMany::many([Image*, Text])`
    ///
    /// Returns `None` only if there is no user message in the chat history —
    /// which shouldn't happen in the production dispatch flow, where
    /// `add_user_message(_with_attachments)` is called before this.
    pub fn build_current_turn_message(&self) -> Option<rig_core::completion::message::Message> {
        use crate::ui::app_state::MessageRole;
        use rig_core::completion::message::Message as RigMessage;

        let state = self.state.read().unwrap();
        let last_user = state
            .chat
            .messages
            .iter()
            .rev()
            .find(|m| m.is_orchestrator_context() && m.role == MessageRole::User)?;
        let supports_vision = state.supports_vision;

        Some(RigMessage::User {
            content: user_content_from_chat_message(last_user, supports_vision, self.uploads()),
        })
    }

    /// Build the next wire attempt — prompt and history together — from the
    /// live transcript's tail. Used both to resume after mid-action
    /// compaction and to re-derive a retry attempt after a tool round-trip.
    ///
    /// This is distinct from `build_current_turn_message` + `get_agent_history`
    /// because those methods are designed for **initial dispatch** (fresh user
    /// turns), where the trailing User is always the current turn.
    ///
    /// After a mid-action interruption, the state looks like:
    ///
    /// ```text
    /// [User, Agent, ToolCall, ToolResult]  ← interruption happens here
    /// ```
    ///
    /// The resumption prompt should be the **last live message** (e.g. the
    /// ToolResult), and history should be everything before it
    /// ([User, Agent, ToolCall]).
    ///
    /// Sanitized with [`sanitize_tool_pairs`] over the **full live sequence,
    /// including the tail, before splitting** — never over the head slice
    /// alone. Sanitizing the head alone would answer the tail's call with a
    /// synthetic result and then duplicate it with the real one — a
    /// guaranteed hard 400 on the single most common shape here.
    ///
    /// Returns `None` when there is no resumption needed — empty conversation
    /// or fresh turn. In that case the caller falls back to the normal
    /// `build_current_turn_message` / `get_agent_history` path.
    ///
    /// [`sanitize_tool_pairs`]: crate::tool_use_validator::sanitize_tool_pairs
    pub fn build_resumption_from_tail(
        &self,
    ) -> Option<(
        rig_core::completion::message::Message,
        Vec<rig_core::completion::message::Message>,
    )> {
        let state = self.state.read().unwrap();
        let messages = &state.chat.messages;

        let live: Vec<&crate::ui::app_state::ChatMessage> =
            messages.iter().filter(|m| Self::is_wire_row(m)).collect();
        let sanitized = crate::tool_use_validator::sanitize_tool_pairs(live);
        let (tail, head) = sanitized.split_last()?;

        // If there's only one live message, it's a fresh turn — not a
        // mid-action resumption. Return None so the caller uses the normal
        // path.
        if head.is_empty() {
            return None;
        }

        // ── Build history (design §6.1 mirror): the same helper as
        // `get_agent_history` so a post-compaction resume replays survivors'
        // thinking blocks in the same thinking-first wire order — the
        // one place where forgetting the change produces a live 400.
        let wire_reasoning = *self.wire_reasoning.read().unwrap();
        let supports_vision = state.supports_vision;
        let history =
            Self::convert_history_to_rig(head, wire_reasoning, supports_vision, self.uploads());

        // ── Build prompt: the last message converted to a rig Message ───────
        // Mirror the pre-change shape — for a single message at the tail of
        // the transcript, the resumption helper keeps it as a one-element
        // rig message regardless of whether it carries thinking.
        let Some(prompt) = Self::last_msg_to_rig(tail, supports_vision, self.uploads()) else {
            // A System tail never reaches here (is_wire_row) — nothing to
            // resume from.
            return None;
        };

        Some((prompt, history))
    }

    // ── Background processes (`bash_bg`) ────────────────────────────────────

    /// Attach a notification sender for background-process reader pings.
    /// Called once by the agent loop at startup, and again after any
    /// rebuild that spawns a fresh receiver (`/model`).
    pub fn attach_bg_notify(&self, tx: mpsc::UnboundedSender<()>) {
        *self.bg_notify_tx.write().unwrap() = Some(tx);
    }

    /// Detach the notification sender (used on shutdown — readers
    /// outliving the agent loop must not push onto a closed channel).
    pub fn detach_bg_notify(&self) {
        *self.bg_notify_tx.write().unwrap() = None;
    }

    /// The session's working directory — the single source of truth that
    /// path-aware tools resolve against and shells spawn in. Cloned per read
    /// (tools snapshot it at agent-build time; reads are rare).
    pub fn session_cwd(&self) -> std::path::PathBuf {
        self.session_cwd.read().unwrap().clone()
    }

    /// Replace the session's working directory. Called only at session
    /// boundaries (construction, `/cd`, `/load`); the caller rebuilds the
    /// agent afterwards so its tools re-snapshot the new value. Never mutates
    /// the process-global cwd.
    pub fn set_session_cwd(&self, cwd: std::path::PathBuf) {
        *self.session_cwd.write().unwrap() = cwd;
    }

    /// Spawn a new background process. Returns the [`BgListEntry`] for
    /// the freshly-registered process (id, pid, etc.) so callers can
    /// surface it to the model immediately.
    #[cfg(feature = "host")]
    pub fn start_bg(
        &self,
        params: StartParams,
    ) -> Result<crate::bg_processes::BgListEntry, BgError> {
        // Snapshot the sender out of the lock before crossing into the
        // registry — registry::start drops a cloned sender into the
        // reader thread.
        let tx = {
            let guard = self.bg_notify_tx.read().unwrap();
            guard.clone()
        };
        let Some(tx) = tx else {
            return Err(BgError::Spawn(
                "bg notify channel not attached (agent loop not ready)".into(),
            ));
        };
        let entry = {
            let mut reg = self.bg.lock().unwrap();
            reg.start(params, tx)?
        };
        self.update_bg_state();
        Ok(entry)
    }

    /// Stop and remove a background process. Returns `(exit_code,
    /// final_buffer_lines)` so the tool can surface the tail to the LLM
    /// once.
    pub fn stop_bg(&self, id: u32) -> Result<(i32, Vec<String>), BgError> {
        let out = {
            let mut reg = self.bg.lock().unwrap();
            reg.stop(id)?
        };
        self.update_bg_state();
        Ok(out)
    }

    /// Send a line of input to a running background process.
    pub fn send_bg_line(&self, id: u32, line: String) -> Result<usize, BgError> {
        let mut reg = self.bg.lock().unwrap();
        reg.send_line(id, line)
    }

    /// Snapshot the registry for the `list` verb / `/bg` slash command.
    pub fn list_bg(&self) -> Vec<crate::bg_processes::BgListEntry> {
        let reg = self.bg.lock().unwrap();
        reg.list()
    }

    /// Number of bg PTY children still running under this session. Feeds the
    /// web reaper's quiescence check (#158): a session with a live bg child
    /// is "working" and must not be reaped even with no sockets attached.
    pub fn bg_running_count(&self) -> usize {
        self.bg.lock().unwrap().running_count()
    }

    /// Kill every background process (called on `/new`, `/model`, `/load`
    /// rebuild paths). Idempotent — empty registry is a no-op.
    pub fn clear_bg(&self) {
        {
            let mut reg = self.bg.lock().unwrap();
            reg.clear();
        }
        self.update_bg_state();
    }

    /// Kill what the current turn owns and report what died.
    ///
    /// Steps (in order — order matters because the cancel must precede the
    /// state-reset so a tool mid-await observes the cancelled token first):
    /// 1. snapshot `shell = state.bash_panel.is_running()` — captured
    ///    **before** the kill so the rendered message and the kill are in
    ///    lock-step;
    /// 2. `self.turn_cancel.read().unwrap().cancel()` — drops the turn's
    ///    future at its next poll, unwinding the wire request, the tool call,
    ///    the sub-agent, and — via `PtyHandle::drop` — the foreground PTY
    ///    child (design §0.1 / T7 keystone);
    /// 3. `self.clear_bash_stdin_tx()` then `self.reset_bash_panel()` —
    ///    both idempotent.
    ///
    /// Background (`bash_bg`) processes are deliberately spared: Stop does
    /// not touch them. The rebuild paths (`/new`, `/model`, `/load`, `/cd`,
    /// shutdown) call [`StateManager::clear_bg`] directly.
    ///
    /// Idempotent: a second call kills nothing and returns
    /// `StopTally::default()` (the cancel of an already-cancelled token is a
    /// no-op, the cleared-stdin and reset-panel are no-ops on their
    /// already-cleaned-up states).
    pub fn stop_turn_processes(&self) -> StopTally {
        let shell = self.state.read().unwrap().bash_panel.is_running();
        self.turn_cancel.read().unwrap().cancel();
        self.clear_bash_stdin_tx();
        self.reset_bash_panel();
        StopTally { shell }
    }

    /// One press of Stop. Idle or already-aborted → `Noop`; the first press
    /// arms `stop_pending` (`Graceful`); a second press — or a first press no
    /// hook would honour — aborts via [`Self::stop_turn_processes`]. The abort
    /// runs after the state lock drops (it takes the lock itself), so callers
    /// serialise presses — the controller's `pending_stop` cell does.
    pub fn request_stop(&self) -> StopStep {
        {
            let mut state = self.state.write().unwrap();
            // Lock order state → turn_cancel; nothing nests them the other way.
            if !state.is_running || self.turn_cancel.read().unwrap().is_cancelled() {
                return StopStep::Noop;
            }
            let graceful = !state.stop_pending && Self::graceful_possible(&state);
            state.stop_pending = graceful;
            self.notify_update(&state);
            if graceful {
                return StopStep::Graceful;
            }
        }
        StopStep::Immediate(self.stop_turn_processes())
    }

    /// Whether a graceful stop has been requested for the running turn.
    pub fn stop_pending(&self) -> bool {
        self.state.read().unwrap().stop_pending
    }

    /// Whether a hook will see `stop_pending` at its next boundary. Ollama is
    /// hookless (`DynAgent::Ollama` carries `()`), a Pausing/Paused sub-agent
    /// parks before the orchestrator hook runs again, and a slash command has
    /// no hook boundary at all — so the first press must abort for all three.
    fn graceful_possible(state: &AppState) -> bool {
        state.stats.provider_name != "ollama"
            && !state.command_running
            && state
                .sub_agent
                .as_ref()
                .is_none_or(|r| r.pause == crate::ui::app_state::PauseState::Running)
    }

    /// Clear all per-process bg cooldowns so the next drain flushes every
    /// buffered line. Called by the agent loop whenever a real user
    /// message is dequeued — engaging the agent is a natural point to
    /// surface accumulated background output.
    pub fn reset_bg_cooldowns(&self) {
        let mut reg = self.bg.lock().unwrap();
        reg.reset_cooldowns();
    }

    /// Earliest instant at which a background process waiting out its
    /// cooldown becomes eligible to inject. `None` when nothing is
    /// pending. The agent loop arms a flush wakeup on this so a buffer
    /// that goes quiet mid-cooldown still flushes when its window expires.
    pub fn next_bg_poke_deadline(&self) -> Option<std::time::Instant> {
        let reg = self.bg.lock().unwrap();
        reg.next_poke_deadline(std::time::Instant::now())
    }

    /// Drain every eligible bg buffer into a single synthetic-turn
    /// payload. Returns `None` when nothing was drained (all buffers
    /// clean, or every dirty process is still inside its cooldown window).
    ///
    /// Side effects (inside the registry):
    /// - eligible ring buffers cleared,
    /// - exited processes removed,
    /// - contributing processes' cooldown timers stamped.
    pub fn drain_bg_output_into_synthetic_turn(&self) -> Option<SyntheticTurn> {
        let blocks = {
            let mut reg = self.bg.lock().unwrap();
            reg.drain_outputs(std::time::Instant::now())?
        };
        self.update_bg_state();
        Some(SyntheticTurn::from_blocks(blocks))
    }

    /// Refresh the `bg` slice of `AppState`. Called after every registry
    /// mutation so the TUI status counter `🛰 N bg` stays in sync.
    pub fn update_bg_state(&self) {
        let snapshot = {
            let reg = self.bg.lock().unwrap();
            let running_count = reg.running_count();
            let recent: Vec<BgSummary> = reg
                .list()
                .into_iter()
                .take(5)
                .map(|e| BgSummary {
                    id: e.id,
                    command: e.command,
                    label: e.label,
                    status: match e.status {
                        BgStatus::Running { .. } => "running".to_string(),
                        BgStatus::Exited { .. } => "exited".to_string(),
                    },
                    exit_code: match e.status {
                        BgStatus::Exited { code, .. } => Some(code),
                        _ => None,
                    },
                })
                .collect();
            BgState {
                running_count,
                recent_summaries: recent,
            }
        };
        {
            let mut state = self.state.write().unwrap();
            state.bg = snapshot;
        }
        let state = self.state.read().unwrap();
        self.notify_update(&state);
    }

    // ── Foreground bash panel (`make-term-great-again.md`) ──────────────────

    /// Transition the bash panel to [`BashPanelState::Running`].
    ///
    /// Called by the foreground `bash` tool the moment the PTY child is
    /// spawned (slice 3). `started_at` is stamped to `now` so the
    /// renderer's elapsed timer starts at zero. `tail` is empty until
    /// the first reader debounce fires [`Self::update_bash_panel_tail`].
    ///
    /// **Producer→view write (intentional).** Also resets
    /// [`AppState::bash_panel_visibility`] to `Auto`. This is the only
    /// producer-side write of the visibility field and it exists for
    /// one specific contract: a new bash starting always re-opens the
    /// panel. The user's prior `Ctrl+B` dismissal was about the
    /// *previous* output — it does not extend to "and I want all
    /// future bash invisible." See `bash-panel-as-real-panel.md` for
    /// the orthogonality tradeoff (one intentional coupling here
    /// replaces three accidental reset chokepoints — user messages,
    /// bg-synthetic turns, conversation-reset paths — that the v1
    /// design needed).
    pub fn start_bash_panel(&self, command: String, pid: u32) {
        {
            let mut state = self.state.write().unwrap();
            state.bash_panel = BashPanelState::Running {
                command,
                pid,
                started_at: chrono::Local::now(),
                tail: Vec::new(),
            };
            state.bash_panel_visibility = BashPanelVisibility::Auto;
        }
        let state = self.state.read().unwrap();
        self.notify_update(&state);
    }

    /// Replace the live tail of the running bash panel. No-op (and no
    /// notify) when the panel is not currently `Running` — the producer
    /// shouldn't push tail updates after `finish_bash_panel`, but the
    /// guard keeps a late reader-thread debounce from corrupting a
    /// `Finished` snapshot. Caller is responsible for trimming `tail`
    /// to ≤ 5 lines.
    pub fn update_bash_panel_tail(&self, tail: Vec<String>) {
        {
            let mut state = self.state.write().unwrap();
            if let BashPanelState::Running { tail: t, .. } = &mut state.bash_panel {
                *t = tail;
            } else {
                return;
            }
        }
        let state = self.state.read().unwrap();
        self.notify_update(&state);
    }

    /// Transition the bash panel to [`BashPanelState::Finished`].
    ///
    /// Carries over the `command` from the `Running` variant so the
    /// renderer can keep displaying it. If the panel is not currently
    /// `Running` (e.g. a stray finish for a panel that was already
    /// cleared), the call is silently dropped — the producer-side
    /// `bash` tool is the only legitimate caller and it never finishes
    /// without first starting.
    pub fn finish_bash_panel(&self, exit_code: i32, final_tail: Vec<String>) {
        {
            let mut state = self.state.write().unwrap();
            let (command, started_at) = match &state.bash_panel {
                BashPanelState::Running {
                    command,
                    started_at,
                    ..
                } => (command.clone(), *started_at),
                _ => return,
            };
            let duration_secs = (chrono::Local::now() - started_at).num_seconds().max(0) as u64;
            state.bash_panel = BashPanelState::Finished {
                command,
                exit_code,
                duration_secs,
                tail: final_tail,
            };
        }
        let state = self.state.read().unwrap();
        self.notify_update(&state);
    }

    /// Reset the bash panel to defaults: [`BashPanelState::Idle`] and
    /// [`BashPanelVisibility::Auto`]. Called by every "fresh
    /// conversation" boundary — `/new`, `/load`, `/model` rebuilds.
    /// Idempotent: when state is already Idle AND visibility is
    /// already Auto, no notify is emitted.
    ///
    /// Replaces the pre-v2 `clear_bash_panel` (state-only). The rename
    /// is deliberate — "clear" suggested emptying a buffer; this
    /// restores defaults across the full (state, visibility) pair.
    pub fn reset_bash_panel(&self) {
        {
            let mut state = self.state.write().unwrap();
            let already_clean = state.bash_panel.is_idle()
                && matches!(state.bash_panel_visibility, BashPanelVisibility::Auto);
            if already_clean {
                return;
            }
            state.bash_panel = BashPanelState::Idle;
            state.bash_panel_visibility = BashPanelVisibility::Auto;
        }
        let state = self.state.read().unwrap();
        self.notify_update(&state);
    }

    /// Toggle the foreground bash panel's visibility.
    ///
    /// Used by the REPL's `Ctrl+B` keybind. Toggles based on the
    /// **current effective visibility** (the rendering rule, not the
    /// raw enum value), so the user-visible outcome is always a flip:
    /// - visible right now (any reason) → set [`BashPanelVisibility::ClosedByUser`]
    /// - hidden right now (any reason)  → set [`BashPanelVisibility::OpenedByUser`]
    ///
    /// Works in every state, including `Idle` — that's the "open it
    /// anytime, like the tasks panel" contract.
    pub fn toggle_bash_panel_visibility(&self) {
        {
            let mut state = self.state.write().unwrap();
            let currently_visible = state.bash_panel_visibility.is_visible(&state.bash_panel);
            state.bash_panel_visibility = if currently_visible {
                BashPanelVisibility::ClosedByUser
            } else {
                BashPanelVisibility::OpenedByUser
            };
        }
        let state = self.state.read().unwrap();
        self.notify_update(&state);
    }

    // ── Foreground bash stdin forwarding (slice 4) ──────────────────────────

    /// Register the foreground `bash` tool's stdin sender. Called once
    /// by `BashTool::call` after the PTY child is spawned and before the
    /// wait loop enters its `select!`.
    ///
    /// Overwrites any prior sender — the foreground `bash` tool is
    /// single-call (the agent loop awaits its `call()` future), so a
    /// stale sender in the slot is a contract violation upstream, not
    /// something this method tries to defend against.
    pub fn set_bash_stdin_tx(&self, tx: mpsc::UnboundedSender<String>) {
        *self.bash_stdin_tx.write().unwrap() = Some(tx);
    }

    /// Clear the foreground bash stdin sender. Called by `BashTool::call`
    /// **before** [`Self::finish_bash_panel`] on the loop exit path so a
    /// late UI send during the `Running → Finished` window can't land on
    /// a dropped receiver. Idempotent on an already-empty slot.
    pub fn clear_bash_stdin_tx(&self) {
        *self.bash_stdin_tx.write().unwrap() = None;
    }

    /// True iff a foreground bash stdin sender is currently registered.
    /// Test-facing helper — the UI doesn't need this because it gates
    /// focus on `bash_panel.is_running()` instead.
    pub fn has_active_bash_stdin(&self) -> bool {
        self.bash_stdin_tx.read().unwrap().is_some()
    }

    /// Forward a line of user-typed input to the running foreground
    /// `bash` child's stdin. `Ok(())` iff a sender was present and
    /// `send` succeeded; `Err(StdinNotActive)` otherwise (no live
    /// foreground bash, or the receiver was dropped between
    /// `clear_bash_stdin_tx` and the UI's send).
    ///
    /// The error is a *recovery contract*: the UI keeps the typed
    /// buffer on `Err` so a user typing a password into a stale channel
    /// doesn't lose the bytes.
    pub fn try_forward_bash_stdin(&self, line: String) -> Result<(), StdinNotActive> {
        // Snapshot the sender out of the lock — `send` is sync but we
        // never hold the lock across any potentially-blocking call.
        let tx = {
            let guard = self.bash_stdin_tx.read().unwrap();
            guard.clone()
        };
        match tx {
            Some(tx) => tx.send(line).map_err(|_| StdinNotActive),
            None => Err(StdinNotActive),
        }
    }
}

/// The foreground `bash` tool is not currently accepting stdin —
/// either no child is running, or the receiver was dropped between the
/// tool's `clear_bash_stdin_tx` call and the UI's send. The UI's
/// recovery contract is documented on
/// [`StateManager::try_forward_bash_stdin`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StdinNotActive;

impl std::fmt::Display for StdinNotActive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("no active foreground bash stdin channel")
    }
}

impl std::error::Error for StdinNotActive {}

/// Payload returned by `drain_bg_output_into_synthetic_turn`.
///
/// The caller appends this as a synthetic user turn and runs an agent
/// turn. The `proc_ids` are persisted on the resulting [`ChatMessage`]
/// via [`crate::ui::app_state::MessageSource::Background`].
#[derive(Debug, Clone)]
pub struct SyntheticTurn {
    /// Pre-rendered `[bg output]` block, ready to ship as a user-role
    /// `Message::Text` at the wire boundary.
    pub text: String,
    /// Ids of processes whose output contributed to this turn.
    pub proc_ids: Vec<u32>,
}

impl SyntheticTurn {
    fn from_blocks(blocks: Vec<DrainedBlock>) -> Self {
        let mut text = String::from("[bg output]\n");
        let mut proc_ids: Vec<u32> = Vec::with_capacity(blocks.len());
        for b in &blocks {
            proc_ids.push(b.id);
            let label_part = b
                .label
                .as_ref()
                .map(|l| format!(" [{l}]"))
                .unwrap_or_default();
            let header = match &b.status_after {
                BgStatus::Exited { code, .. } => format!(
                    "─── #{id} `{cmd}`{lbl} (exited, code {code}, {n} final lines) ───",
                    id = b.id,
                    cmd = b.command,
                    lbl = label_part,
                    code = code,
                    n = b.lines.len(),
                ),
                BgStatus::Running { .. } => format!(
                    "─── #{id} `{cmd}`{lbl} ({n} new lines) ───",
                    id = b.id,
                    cmd = b.command,
                    lbl = label_part,
                    n = b.lines.len(),
                ),
            };
            text.push_str(&header);
            text.push('\n');
            for line in &b.lines {
                text.push_str(line);
                text.push('\n');
            }
        }
        Self { text, proc_ids }
    }
}

/// Turn builder (file-uploads design §5.4): a user `ChatMessage` → rig
/// `UserContent`.
///
/// 1. **Image parts** — for each attachment, iff `supports_vision`,
///    `kind == Image`, the mime maps to a media type, and the stored file
///    reads back: `[Image*, Text]` order, base64 of the stored bytes. A
///    read error skips the part with a warning (the note still lists the
///    path, so the model can find the file missing if it looks).
/// 2. **Text part** — `msg.content` joined to the model note with `\n\n`
///    (the note lists ALL attachments, images included; empty content lets
///    the note stand alone).
/// 3. With no attachments the output is `OneOrMany::one(Text(content))`,
///    byte-identical to the pre-uploads wire.
fn user_content_from_chat_message(
    msg: &crate::ui::app_state::ChatMessage,
    supports_vision: bool,
    store: &crate::attachments::UploadStore,
) -> rig_core::one_or_many::OneOrMany<rig_core::completion::message::UserContent> {
    use crate::attachments::{AttachmentKind, model_note};
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use rig_core::completion::message::{
        DocumentSourceKind, Image, ImageDetail, Text, UserContent,
    };
    use rig_core::one_or_many::OneOrMany;

    let note = model_note(store, &msg.attachments);
    let text = if note.is_empty() {
        msg.content.clone()
    } else if msg.content.is_empty() {
        note
    } else {
        format!("{}\n\n{}", msg.content, note)
    };

    let mut parts: Vec<UserContent> = Vec::new();
    if supports_vision {
        for a in &msg.attachments {
            if a.kind != AttachmentKind::Image {
                continue;
            }
            // I4: kind == Image ⇒ mime is one of the four sniffed mimes, so
            // this is a type-level total match, not a defensive check.
            let Some(media_type) = crate::vision::media_type_from_mime(&a.mime) else {
                continue;
            };
            let Ok(bytes) = std::fs::read(store.path(a)) else {
                tracing::warn!(
                    attachment = %a.id,
                    "attachment file missing; skipping image part"
                );
                continue;
            };
            parts.push(UserContent::Image(Image {
                data: DocumentSourceKind::Base64(STANDARD.encode(bytes)),
                media_type: Some(media_type),
                // rig's OpenAI provider rejects base64 images without a
                // detail — `Auto` is the uniform default.
                detail: Some(ImageDetail::Auto),
                additional_params: None,
            }));
        }
    }
    parts.push(UserContent::Text(Text::new(text)));

    // `OneOrMany::many` errors on empty input; the text part is always there.
    OneOrMany::many(parts).expect("the text part is always pushed")
}

impl Default for StateManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod allocation_tests;

#[cfg(test)]
mod lineage_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    // Only the deadlock probes need this — the production state moved off
    // atomics onto `AppState`.
    use std::sync::atomic::AtomicBool;

    #[test]
    fn test_new_state_manager() {
        let sm = StateManager::new();
        let state = sm.get_state();
        assert!(state.chat.messages.is_empty());
        assert!(state.todo.items.is_empty());
    }

    #[test]
    fn test_update_welcome_for_model_patches_model_fields() {
        let sm = StateManager::new();
        sm.set_welcome(WelcomeState {
            provider_name: "openrouter".to_string(),
            model: "anthropic/claude-3.7-sonnet".to_string(),
            max_tokens: 8192,
            builtin_tools_count: 11,
            mcp_tools_count: 2,
            skills_count: 5,
            searxng_enabled: true,
            searxng_url: None,
            cost_tracking_enabled: true,
            compaction_enabled: true,
            compaction_threshold: 0.8,
            compaction_keep_recent: 5,
            conversation_persistence_enabled: true,
            cwd: std::path::PathBuf::from("/tmp"),
            peakbot_version: "test".to_string(),
        });

        sm.update_welcome_for_model(
            "openrouter".to_string(),
            "anthropic/claude-opus-4".to_string(),
            16384,
            false,
        );

        let w = sm.get_state().welcome.expect("welcome set");
        // Model-scoped fields reflect the switch.
        assert_eq!(w.model, "anthropic/claude-opus-4");
        assert_eq!(w.max_tokens, 16384);
        assert!(!w.cost_tracking_enabled);
        // Session-wide fields are preserved.
        assert_eq!(w.skills_count, 5);
        assert_eq!(w.mcp_tools_count, 2);
    }

    #[test]
    fn test_update_welcome_for_model_noop_when_unset() {
        let sm = StateManager::new();
        // No welcome set yet — must not panic and must stay None.
        sm.update_welcome_for_model("p".to_string(), "m".to_string(), 1, false);
        assert!(sm.get_state().welcome.is_none());
    }

    #[test]
    fn test_update_welcome_cwd_patches_cwd() {
        let sm = StateManager::new();
        sm.set_welcome(WelcomeState {
            provider_name: "p".into(),
            model: "m".into(),
            max_tokens: 1,
            builtin_tools_count: 0,
            mcp_tools_count: 0,
            skills_count: 0,
            searxng_enabled: false,
            searxng_url: None,
            cost_tracking_enabled: false,
            compaction_enabled: false,
            compaction_threshold: 0.0,
            compaction_keep_recent: 0,
            conversation_persistence_enabled: false,
            cwd: std::path::PathBuf::from("/old"),
            peakbot_version: String::new(),
        });
        sm.update_welcome_cwd(std::path::PathBuf::from("/new/dir"));
        let w = sm.get_state().welcome.expect("welcome set");
        assert_eq!(w.cwd, std::path::PathBuf::from("/new/dir"));
    }

    #[test]
    fn test_session_cwd_defaults_to_process_cwd() {
        let sm = StateManager::new();
        assert_eq!(sm.session_cwd(), std::env::current_dir().unwrap());
    }

    #[test]
    fn test_set_session_cwd_replaces_value() {
        let sm = StateManager::new();
        let target = std::path::PathBuf::from("/some/session/dir");
        sm.set_session_cwd(target.clone());
        assert_eq!(sm.session_cwd(), target);
    }

    /// Contract for `/cd` and `/load` at the SM level. The handlers mutate
    /// `sm.session_cwd` and persist a new `cwd` on the freshly-minted
    /// conversation — *without* touching the process-global cwd. This test
    /// exercises the same SM-level operations the handlers do and asserts
    /// (a) the SM's `session_cwd` reflects the new value, (b) the new
    /// conversation's persisted `cwd` reflects it too, and (c) the process
    /// cwd is byte-for-byte unchanged across the whole sequence. The grep
    /// test `no_set_current_dir_in_src` (in `tests/scenarios`) is the
    /// source-level lock for the same invariant.
    #[test]
    fn test_cd_handlers_never_mutate_process_cwd() {
        use crate::storage::InMemoryStorage;

        let storage: Arc<dyn crate::storage::ConversationStorage> =
            Arc::new(InMemoryStorage::default());
        let sm = StateManager::new_arc_with_storage(storage.clone());
        // Seed at the process cwd so the seed value is whatever the test
        // process happens to be in — the point is the *delta*.
        sm.set_session_cwd(std::env::current_dir().unwrap());

        let process_cwd_before = std::env::current_dir().unwrap();
        let target = std::path::PathBuf::from("/new/session/tree/for/cd");

        // Same operations `/cd` performs: flip the SM's session_cwd, mint
        // a new conversation persisting the new cwd, stamp wire identity.
        sm.set_session_cwd(target.clone());
        sm.create_conversation(
            "after /cd".into(),
            "test-prov".into(),
            "test-model".into(),
            target.to_string_lossy().into_owned(),
        );

        // (a) SM reflects the new session cwd.
        assert_eq!(
            sm.session_cwd(),
            target,
            "SM.session_cwd must reflect the post-/cd value"
        );
        // (b) The new conversation persists the new cwd.
        let conv = sm.get_current_conversation().expect("current conversation");
        assert_eq!(
            PathBuf::from(&conv.cwd),
            target,
            "freshly-minted conversation's cwd must equal the new session cwd"
        );
        // (c) The process-global cwd is byte-for-byte unchanged.
        assert_eq!(
            std::env::current_dir().unwrap(),
            process_cwd_before,
            "session-cwd flip must not mutate the process-global cwd"
        );
    }

    /// `peek_conversation_cwd` returns the saved cwd without loading the
    /// conversation. The current slot stays untouched — important because
    /// `create_session` calls this on the resume path *before* building the
    /// agent, and a partial-state teardown there would be a real desync.
    #[test]
    fn test_peek_conversation_cwd_returns_saved_cwd() {
        use crate::storage::InMemoryStorage;

        let storage = Arc::new(InMemoryStorage::default());
        let sm = StateManager::new_arc_with_storage(storage.clone());

        let saved = Conversation::new(
            "peeking".into(),
            "test-prov".into(),
            "test-model".into(),
            "/saved/cwd/from/conversation".into(),
        );
        let id = saved.id;
        storage.save(&saved).unwrap();

        // No current conversation yet — peek must still succeed.
        assert!(!sm.has_current_conversation());
        assert_eq!(
            sm.peek_conversation_cwd(id).unwrap(),
            "/saved/cwd/from/conversation"
        );
        assert!(
            !sm.has_current_conversation(),
            "peek must not load the conversation"
        );
    }

    /// `peek_conversation_cwd` is an Err (not a panic) when storage is
    /// disabled — the caller falls back to the boot cwd.
    #[test]
    fn test_peek_conversation_cwd_no_storage_errors() {
        let sm = StateManager::new();
        let bogus = Uuid::new_v4();
        assert!(sm.peek_conversation_cwd(bogus).is_err());
    }

    /// Pre-cwd files persist `cwd = ""`. `peek_conversation_cwd` returns
    /// that empty string verbatim — the caller (`create_session`) treats
    /// it as "no saved cwd" and falls back to the boot cwd.
    #[test]
    fn test_peek_conversation_cwd_returns_empty_for_pre_cwd_files() {
        use crate::storage::InMemoryStorage;

        let storage = Arc::new(InMemoryStorage::default());
        let sm = StateManager::new_arc_with_storage(storage.clone());

        let pre_cwd = Conversation::new(
            "legacy".into(),
            "test-prov".into(),
            "test-model".into(),
            String::new(), // pre-cwd file
        );
        let id = pre_cwd.id;
        storage.save(&pre_cwd).unwrap();

        assert_eq!(sm.peek_conversation_cwd(id).unwrap(), "");
    }

    /// `create_conversation` stamps the session's selection onto every
    /// conversation it mints, so the choice survives persistence/reload —
    /// and `/new` keeps the current bound.
    #[test]
    fn create_conversation_stamps_selection() {
        use crate::config::resolve::Selection;

        let sm = StateManager::new();

        // Default session: no selection.
        sm.create_conversation("a".into(), "prov".into(), "model".into(), String::new());
        assert!(sm.get_current_conversation().unwrap().agent.is_none());
        assert!(sm.get_current_conversation().unwrap().profile.is_none());

        // A session with a selection → the minted conversation carries it.
        sm.set_selection(Selection {
            profile: "dev".to_string(),
            agent: "team".to_string(),
            ..Default::default()
        });
        sm.create_conversation("b".into(), "prov".into(), "model".into(), String::new());
        let conv = sm.get_current_conversation().unwrap();
        assert_eq!(conv.agent.as_deref(), Some("team"));
        assert_eq!(conv.profile.as_deref(), Some("dev"));
    }

    /// **I-3 divergence pin.** `Conversation.{pipeline,profile}` (persisted
    /// truth) and `AppState.selection` (live mirror) must agree for the
    /// CURRENT conversation at every point a rebuild can observe them — the
    /// rebuild seam derives the active bound from the mirror, so a mint that
    /// stamps the conversation but clears the mirror strands the agent while
    /// the file still names the bound, and `/load` on that file resurrects a
    /// bound the user thought they'd left.
    /// Documented behaviour: agents.md — "`/new` keeps the current selection."
    #[test]
    fn create_conversation_keeps_live_mirror_and_persisted_selection_in_sync() {
        use crate::config::resolve::Selection;

        let sel = Selection {
            profile: "dev".to_string(),
            agent: "team".to_string(),
            ..Default::default()
        };
        let sm = StateManager::new();
        sm.create_conversation("a".into(), "prov".into(), "model".into(), String::new());
        sm.set_selection(sel.clone());

        // The `/new` / `/cd` / `/model` mint.
        sm.create_conversation("b".into(), "prov".into(), "model".into(), String::new());

        assert_eq!(
            sm.get_current_conversation().unwrap().agent.as_deref(),
            Some("team"),
            "persisted truth: the minted conversation carries the selection"
        );
        assert_eq!(
            sm.selection(),
            sel,
            "live mirror MUST agree with the current conversation's \
             selection — clearing it here strands the rebuild seam (no \
             subagents, prompt reverted) while the persisted conversation \
             still names the bound (I-3 divergence)"
        );
    }

    #[test]
    fn test_reset_conversation_state_clears_all_surfaces() {
        let sm = StateManager::new();
        // Seed chat + todos so we can prove they're cleared.
        sm.add_user_message("hello".to_string());
        sm.add_todos(vec!["task".to_string()]);
        assert!(!sm.get_state().chat.messages.is_empty());
        assert!(!sm.get_todo_list().list().is_empty());

        sm.reset_conversation_state();

        assert!(
            sm.get_state().chat.messages.is_empty(),
            "chat must be cleared"
        );
        assert!(
            sm.get_todo_list().list().is_empty(),
            "todos must be cleared"
        );
    }

    #[test]
    fn test_update_chat() {
        let sm = StateManager::new();
        let message = ChatMessage::user("Hello".to_string());
        sm.update_chat(message);
        let state = sm.get_state();
        assert_eq!(state.chat.messages.len(), 1);
        assert_eq!(state.chat.messages[0].content, "Hello");
    }

    #[test]
    fn test_add_request() {
        let sm = StateManager::new();
        sm.add_request(
            &crate::ui::app_state::MessageSource::Human,
            100,
            50,
            0.123,
            sm.compaction_generation(),
        );
        let state = sm.get_state();
        assert_eq!(state.stats.total_input_tokens, 100);
        assert_eq!(state.stats.total_output_tokens, 50);
        assert_eq!(state.stats.total_api_calls, 1);
        assert!((state.stats.total_cost - 0.123).abs() < f64::EPSILON);
    }

    /// Per-lane stats reach the live `AppState` so the web Agents panel can
    /// scope `/stats` to a role. Orchestrator (Human) and a sub-agent role
    /// bucket separately; the orchestrator lane sorts first.
    #[test]
    fn add_request_exposes_lane_breakdown_on_state() {
        use crate::ui::app_state::MessageSource;
        let sm = StateManager::new();
        sm.add_request(
            &MessageSource::Human,
            100,
            40,
            0.10,
            sm.compaction_generation(),
        );
        sm.add_request(
            &MessageSource::SubAgent {
                role: "researcher".into(),
            },
            200,
            80,
            0.20,
            sm.compaction_generation(),
        );

        let lanes = sm.get_state().stats.lanes;
        // Orchestrator first (Human buckets under "orchestrator"), then the role.
        assert_eq!(lanes.len(), 2);
        assert_eq!(lanes[0].lane, "orchestrator");
        assert_eq!(lanes[0].input_tokens, 100);
        assert!((lanes[0].cost - 0.10).abs() < f64::EPSILON);

        assert_eq!(lanes[1].lane, "researcher");
        assert_eq!(lanes[1].input_tokens, 200);
        assert_eq!(lanes[1].api_calls, 1);
        assert!((lanes[1].cost - 0.20).abs() < f64::EPSILON);
    }

    /// A fresh session's lane rows must be true cumulative sums by the time
    /// they reach the wire, and the model must be named per role. This is the
    /// whole Session-panel contract: every row's `in ÷ calls` stays a plausible
    /// per-request size, and no lane's tokens are a single request's count.
    #[test]
    fn fresh_session_lane_rows_are_cumulative_and_carry_the_model() {
        use crate::config::file::TabColor;
        use crate::config::resolve::{AgentInfo, ProfileInfo, Selection, SubagentInfo};
        use crate::ui::app_state::MessageSource;
        let sm = StateManager::new();
        sm.set_model_alias("opus-5".to_string());
        // Subagent models are derived from the bound agent's roster in the
        // catalogue.
        sm.set_catalog(vec![ProfileInfo {
            name: "dev".to_string(),
            origin: "global".to_string(),
            overrides_global: false,
            color: TabColor::derived("dev"),
            machine: None,
            agents: vec![AgentInfo {
                name: "team".to_string(),
                model: "opus-5".to_string(),
                subagents: vec![SubagentInfo {
                    name: "junior".to_string(),
                    model: "qwen3.6-27B".to_string(),
                    inherited: false,
                }],
            }],
        }]);
        sm.set_selection(Selection {
            profile: "dev".to_string(),
            agent: "team".to_string(),
            ..Default::default()
        });

        let junior = MessageSource::SubAgent {
            role: "junior".into(),
        };
        // Three orchestrator requests and two junior ones, all realistic sizes.
        sm.add_request(
            &MessageSource::Human,
            4_000,
            200,
            0.01,
            sm.compaction_generation(),
        );
        sm.add_request(&junior, 5_000, 300, 0.02, sm.compaction_generation());
        sm.add_request(
            &MessageSource::Human,
            4_500,
            250,
            0.01,
            sm.compaction_generation(),
        );
        sm.add_request(&junior, 6_000, 400, 0.02, sm.compaction_generation());
        sm.add_request(
            &MessageSource::Human,
            5_000,
            100,
            0.01,
            sm.compaction_generation(),
        );

        let lanes = sm.get_state().stats.lanes;
        let orch = &lanes[0];
        assert_eq!(orch.lane, "orchestrator");
        assert_eq!(orch.input_tokens, 13_500, "4000 + 4500 + 5000");
        assert_eq!(orch.output_tokens, 550, "200 + 250 + 100");
        assert_eq!(orch.api_calls, 3);
        assert_eq!(
            orch.model, "opus-5",
            "the orchestrator row derives its model from the active alias"
        );

        let jr = &lanes[1];
        assert_eq!(jr.lane, "junior");
        assert_eq!(jr.input_tokens, 11_000, "5000 + 6000");
        assert_eq!(jr.output_tokens, 700, "300 + 400");
        assert_eq!(jr.api_calls, 2);
        assert_eq!(
            jr.model, "qwen3.6-27B",
            "roles carry their configured model"
        );

        // The regression guard: last-request semantics would put in/call far
        // below one request's size (the 36-tokens-per-call symptom).
        for l in &lanes {
            let per_call = l.input_tokens / l.api_calls;
            assert!(
                per_call >= 4_000,
                "lane {} shows {per_call} input tokens per call — tokens are not accumulating",
                l.lane
            );
        }
    }

    /// The opt-in lock signal ignores system banners: a fresh conversation
    /// showing only a welcome/warning is still "not started".
    #[test]
    fn conversation_has_turns_ignores_system_messages() {
        let sm = StateManager::new();
        assert!(!sm.conversation_has_turns());

        sm.add_system_message("welcome banner".to_string());
        assert!(
            !sm.conversation_has_turns(),
            "system banners must not count as a turn"
        );

        sm.add_user_message("hello".to_string());
        assert!(sm.conversation_has_turns());
    }

    #[test]
    fn test_stats_accumulation() {
        let sm = StateManager::new();
        sm.add_request(
            &crate::ui::app_state::MessageSource::Human,
            100,
            50,
            0.10,
            sm.compaction_generation(),
        );
        sm.add_request(
            &crate::ui::app_state::MessageSource::Human,
            200,
            100,
            0.20,
            sm.compaction_generation(),
        );
        let state = sm.get_state();
        // Tokens are overwritten per request (not accumulated)
        assert_eq!(state.stats.total_input_tokens, 200); // last value
        assert_eq!(state.stats.total_output_tokens, 100); // last value
        assert_eq!(state.stats.total_api_calls, 2);
        // Cost accumulates across requests
        assert!((state.stats.total_cost - 0.30).abs() < f64::EPSILON);
    }

    #[test]
    fn test_reset_stats() {
        let sm = StateManager::new();
        sm.add_request(
            &crate::ui::app_state::MessageSource::Human,
            100,
            50,
            0.10,
            sm.compaction_generation(),
        );
        sm.reset_stats();
        let state = sm.get_state();
        assert_eq!(state.stats.total_input_tokens, 0);
        assert_eq!(state.stats.total_output_tokens, 0);
        assert_eq!(state.stats.total_api_calls, 0);
        assert!((state.stats.total_cost - 0.0).abs() < f64::EPSILON);
    }

    /// Regression test for the `/load` stats bug: a saved conversation must
    /// round-trip its session stats so that loading it later repopulates the
    /// status bar with that conversation's tokens / API calls / cost — not
    /// the previous session's stale values.
    #[test]
    fn test_load_conversation_restores_stats() {
        use crate::storage::InMemoryStorage;

        let storage = Arc::new(InMemoryStorage::default());
        let sm = StateManager::new_arc_with_storage(storage);

        // Session A: create, accumulate stats, save.
        sm.create_conversation(
            "Session A".into(),
            "test-prov".into(),
            "test-model".into(),
            String::new(),
        );
        sm.add_request(
            &crate::ui::app_state::MessageSource::Human,
            1234,
            567,
            0.42,
            sm.compaction_generation(),
        );
        sm.add_request(
            &crate::ui::app_state::MessageSource::Human,
            2000,
            800,
            0.10,
            sm.compaction_generation(),
        ); // cost accumulates → 0.52
        let conv_a_id = sm.get_current_conversation_id().expect("convo A id");
        sm.save_conversation().expect("save conversation");

        // Switch to a fresh session and pile up unrelated stats — these are
        // what the buggy /load would leave behind in the status bar.
        sm.clear_history();
        sm.reset_stats();
        sm.create_conversation(
            "Session B".into(),
            "test-prov".into(),
            "test-model".into(),
            String::new(),
        );
        sm.add_request(
            &crate::ui::app_state::MessageSource::Human,
            99,
            99,
            9.99,
            sm.compaction_generation(),
        );

        // Load A back. Its stats should override the session-B stats.
        sm.load_conversation(conv_a_id).expect("load A");
        let state = sm.get_state();
        assert_eq!(state.stats.total_input_tokens, 2000, "last input restored");
        assert_eq!(state.stats.total_output_tokens, 800, "last output restored");
        assert_eq!(state.stats.total_api_calls, 2, "api calls restored");
        assert!(
            (state.stats.total_cost - 0.52).abs() < 1e-9,
            "cost restored, got {}",
            state.stats.total_cost
        );
        // Status bar's live context-size indicator reads `last_input_tokens`,
        // which must also be hydrated (not None) after restore.
        assert_eq!(
            sm.get_stats().last_input_tokens(),
            Some(2000),
            "last_input_tokens must reflect loaded conversation"
        );
        assert_eq!(
            state.context.current_usage, 2000,
            "AppState.context.current_usage must follow last_input_tokens"
        );
    }

    /// Regression: the orchestrator-scoped context meter must survive a
    /// save/load round-trip even when the *last* persisted request was a
    /// sub-agent's.
    ///
    /// Today `SessionStats::total_input_tokens` is lane-blind — it stores
    /// the input tokens of the last request on *any* lane — and
    /// `StateManager::sync_to_conversation` snapshots that value into
    /// `conv.metadata.total_input_tokens` on every persist. When the
    /// orchestrator's last API response was small (4_000) and a subsequent
    /// sub-agent's last API response was large (60_000), the metadata
    /// records 60_000. On `/load`, `SessionStats::restore` seeds
    /// `last_orchestrator_input_tokens = Some(total_input_tokens)` from
    /// that lane-blind value, and `sync_stats_to_ui` copies it into
    /// `AppState.context.current_usage`. Result: the status bar shows the
    /// sub-agent's context size (60_000), not the orchestrator's (4_000),
    /// until the orchestrator's next response arrives.
    ///
    /// Scenario: orchestrator turn → sub-agent turn → save → fresh
    /// `StateManager` loads the same conversation → assert the meter
    /// shows the orchestrator's last input, not the sub-agent's.
    #[test]
    fn orchestrator_context_meter_does_not_show_subagent_after_save_load_reload() {
        use crate::storage::InMemoryStorage;
        use crate::ui::app_state::MessageSource;

        let storage = Arc::new(InMemoryStorage::default());
        let sm = StateManager::new_arc_with_storage(storage.clone());

        // 1. Mint a fresh conversation so we have something to persist.
        sm.create_conversation(
            "orch-vs-sub".into(),
            "test-prov".into(),
            "test-model".into(),
            String::new(),
        );

        // 2. Orchestrator turn — this is what the meter must keep showing.
        sm.add_request(
            &MessageSource::Human,
            4_000,
            200,
            0.01,
            sm.compaction_generation(),
        );
        // 3. Sub-agent turn afterwards — must not move the orchestrator signal.
        sm.add_request(
            &MessageSource::SubAgent {
                role: "researcher".into(),
            },
            60_000,
            400,
            0.02,
            sm.compaction_generation(),
        );

        // Pre-persist sanity: the orchestrator-scoped signal must be the
        // orchestrator's last input (4_000), not the sub-agent's (60_000).
        // This part already works today; it's the load-side bug under test.
        assert_eq!(
            sm.stats_arc()
                .lock()
                .unwrap()
                .last_orchestrator_input_tokens(),
            Some(4_000),
            "sub-agent request must not move the orchestrator-scoped signal"
        );

        // 4. Persist the conversation (this snapshots stats into metadata).
        sm.save_conversation().expect("save conversation");
        let conv_id = sm.get_current_conversation_id().expect("convo id");

        // 5. Fresh session loading the same conversation from storage.
        let sm2 = StateManager::new_arc_with_storage(storage.clone());
        sm2.load_conversation(conv_id).expect("load conversation");

        // 6a. The context meter (status bar / web Session panel) must show
        // the orchestrator's last input (4_000), not the sub-agent's 60_000.
        // Today `sync_stats_to_ui` copies the lane-blind `last_orchestrator_input_tokens`
        // (poisoned by `restore` reading `total_input_tokens`) into
        // `context.current_usage` — this assertion is what fails RED.
        let state = sm2.get_state();
        assert_eq!(
            state.context.current_usage, 4_000,
            "context meter must show the orchestrator's last input (4_000) \
             after save/load, not the sub-agent's 60_000 (got {})",
            state.context.current_usage
        );

        // 6b. The SessionStats-level signal must also be the orchestrator's
        // value, not poisoned by the lane-blind `total_input_tokens` snapshot.
        let stats_arc = sm2.stats_arc();
        let loaded = stats_arc.lock().unwrap();
        assert_eq!(
            loaded.last_orchestrator_input_tokens(),
            Some(4_000),
            "loaded SessionStats must seed last_orchestrator_input_tokens from \
             the orchestrator lane, not from the lane-blind total_input_tokens \
             (got {:?})",
            loaded.last_orchestrator_input_tokens()
        );
    }

    /// Back-compat pin for the orchestrator-scope fix: a
    /// `ConversationMetadata` JSON written before the fix (no
    /// `last_orchestrator_input_tokens` field) must (a) still deserialize,
    /// and (b) the `restore` path must still seed the orchestrator signal
    /// from `total_input_tokens` rather than losing it entirely. This test
    /// passes both before and after the fix — its purpose is to keep the
    /// fix implementer from over-correcting and leaving legacy files with
    /// `last_orchestrator_input_tokens() == None` after load.
    #[test]
    fn conversation_metadata_without_orchestrator_field_falls_back_to_total_input_tokens() {
        use crate::conversation::{Conversation, ConversationMetadata};
        use crate::storage::InMemoryStorage;

        let legacy = r#"{
            "message_count": 1,
            "total_input_tokens": 999,
            "total_output_tokens": 50,
            "total_api_calls": 1,
            "total_cost": 0.01
        }"#;

        // (a) Back-compat deserialize: a JSON without the new field must
        // parse cleanly (the fix must add `#[serde(default)]`).
        let meta: ConversationMetadata = serde_json::from_str(legacy)
            .expect("legacy metadata without orchestrator field must still deserialize");

        // (b) Load-path back-compat: with the new field absent, restore
        // must seed `last_orchestrator_input_tokens = Some(total_input_tokens)`
        // (the old behaviour) so a legacy file's orchestrator signal isn't
        // silently dropped to None.
        let storage = Arc::new(InMemoryStorage::default());
        let mut conv = Conversation::new(
            "legacy".into(),
            "test-prov".into(),
            "test-model".into(),
            String::new(),
        );
        conv.metadata = meta;
        let id = conv.id;
        storage.save(&conv).expect("save legacy");

        let sm2 = StateManager::new_arc_with_storage(storage.clone());
        sm2.load_conversation(id).expect("load legacy");

        let stats = sm2.stats_arc();
        let stats = stats.lock().unwrap();
        assert_eq!(
            stats.last_orchestrator_input_tokens(),
            Some(999),
            "back-compat: when last_orchestrator_input_tokens is absent, restore \
             must fall back to Some(total_input_tokens) so the orchestrator \
             signal isn't lost (got {:?})",
            stats.last_orchestrator_input_tokens()
        );
    }

    /// `ensure_boot_conversation` mints exactly one conversation from the
    /// stamped wire identity when none exists. The caller-supplied cwd is
    /// persisted verbatim — no internal `current_dir()` read.
    #[test]
    fn ensure_boot_conversation_mints_from_wire_identity() {
        let sm = StateManager::new_arc();
        sm.set_provider_name("openrouter".into());
        sm.set_model("anthropic/claude-3.7-sonnet".into());
        assert!(!sm.has_current_conversation());

        sm.ensure_boot_conversation(std::path::Path::new("/caller/passed/cwd"), "fallback-model");

        let conv = sm.get_current_conversation().expect("minted");
        assert_eq!(conv.provider_name, "openrouter");
        assert_eq!(conv.model, "anthropic/claude-3.7-sonnet");
        assert_eq!(conv.cwd, "/caller/passed/cwd");
    }

    /// Idempotent: a second call does not replace an existing conversation
    /// (so a pre-created or resumed session is never clobbered).
    #[test]
    fn ensure_boot_conversation_is_idempotent() {
        let sm = StateManager::new_arc();
        sm.set_model("m".into());
        sm.ensure_boot_conversation(std::path::Path::new("/first/cwd"), "fallback");
        let id = sm.get_current_conversation_id().expect("first mint");

        sm.ensure_boot_conversation(std::path::Path::new("/second/cwd"), "fallback");
        assert_eq!(
            sm.get_current_conversation_id(),
            Some(id),
            "second call must not mint a new conversation"
        );
        // The second call's cwd must not have replaced the first.
        assert_eq!(sm.get_current_conversation().unwrap().cwd, "/first/cwd");
    }

    /// The fallback model is used only when no model was stamped (harness path).
    #[test]
    fn ensure_boot_conversation_uses_fallback_when_model_empty() {
        let sm = StateManager::new_arc();
        // No set_model → get_model() is empty → fallback applies.
        sm.ensure_boot_conversation(std::path::Path::new("/cwd"), "fallback-model");
        assert_eq!(
            sm.get_current_conversation().expect("minted").model,
            "fallback-model"
        );
    }

    /// `create_conversation` persists the caller-supplied cwd argument
    /// (`cwd` is an explicit constructor parameter, not an implicit
    /// `std::env::current_dir()` read). The persisted value is the exact
    /// string passed in, not whatever the process cwd is.
    #[test]
    fn create_conversation_persists_explicit_cwd() {
        let sm = StateManager::new_arc();
        sm.set_provider_name("openrouter".into());
        sm.set_model("anthropic/claude-3.7-sonnet".into());

        let explicit = "/explicit/cwd/from/the/caller";
        sm.create_conversation(
            "Test".into(),
            "openrouter".into(),
            "anthropic/claude-3.7-sonnet".into(),
            explicit.into(),
        );

        let conv = sm.get_current_conversation().expect("minted");
        assert_eq!(conv.cwd, explicit);
    }

    /// `create_conversation` with the empty string persists empty (the
    /// same default `#[serde(default)]` provides for pre-cwd files).
    #[test]
    fn create_conversation_persists_empty_cwd() {
        let sm = StateManager::new_arc();
        sm.set_provider_name("openrouter".into());
        sm.set_model("m".into());

        sm.create_conversation(
            "Test".into(),
            "openrouter".into(),
            "m".into(),
            String::new(),
        );

        let conv = sm.get_current_conversation().expect("minted");
        assert_eq!(conv.cwd, "");
    }

    #[test]
    fn test_subscribe_initial_state() {
        let sm = StateManager::new();
        let _receiver = sm.subscribe();
        // With async mpsc, initial state is sent via try_send
        let state = sm.get_state();
        assert!(state.chat.messages.is_empty());
    }

    /// The sticky-session web URL binding reads `AppState.conversation.id`;
    /// it must be populated on create and refreshed on load (issue: it was
    /// always `None`, so the `?convo=` URL never synced).
    #[test]
    fn conversation_state_mirrors_current_conversation() {
        use crate::storage::InMemoryStorage;

        let storage = Arc::new(InMemoryStorage::default());
        let sm = StateManager::new_arc_with_storage(storage);

        // Fresh manager: no conversation → no mirror.
        assert!(sm.get_state().conversation.is_none());

        // Create → mirror populated with the new id.
        sm.create_conversation(
            "Session A".into(),
            "prov".into(),
            "model-a".into(),
            String::new(),
        );
        let a_id = sm.get_current_conversation_id().expect("A id");
        let mirror = sm.get_state().conversation.expect("mirror after create");
        assert_eq!(mirror.id, a_id.to_string());
        assert_eq!(mirror.model, "model-a");
        sm.save_conversation().expect("save conversation");

        // Move to B, then load A back → mirror must follow to A's id.
        sm.create_conversation(
            "Session B".into(),
            "prov".into(),
            "model-b".into(),
            String::new(),
        );
        assert_ne!(
            sm.get_state().conversation.expect("B mirror").id,
            a_id.to_string()
        );
        sm.load_conversation(a_id).expect("load A");
        assert_eq!(
            sm.get_state().conversation.expect("A mirror after load").id,
            a_id.to_string(),
            "loaded conversation id must be mirrored into AppState"
        );
    }

    #[test]
    fn test_revision_starts_at_zero_and_bumps_on_mutation() {
        let sm = StateManager::new();
        assert_eq!(sm.revision(), 0, "fresh manager should have revision 0");

        sm.add_user_message("hello".to_string());
        let r1 = sm.revision();
        assert!(r1 > 0, "mutation must bump revision, got {r1}");

        sm.add_assistant_message("world".to_string());
        let r2 = sm.revision();
        assert!(r2 > r1, "second mutation must bump again ({r1} -> {r2})");
    }

    #[test]
    fn test_revision_stable_on_pure_reads() {
        let sm = StateManager::new();
        sm.add_user_message("hi".to_string());
        let before = sm.revision();

        // Pure reads must not bump — otherwise idle-tick skipping is broken.
        let _ = sm.get_state();
        let _ = sm.get_state();
        let _ = sm.revision();

        assert_eq!(sm.revision(), before, "reads must not bump revision");
    }

    #[test]
    fn test_app_state_sync() {
        let sm = StateManager::new();

        // Add stats via StateManager
        sm.add_request(
            &crate::ui::app_state::MessageSource::Human,
            100,
            50,
            0.01,
            sm.compaction_generation(),
        );

        // Get AppState and verify stats are synced
        let app_state = sm.get_state();

        assert_eq!(app_state.stats.total_input_tokens, 100);
        assert_eq!(app_state.stats.total_output_tokens, 50);
        assert_eq!(app_state.stats.total_api_calls, 1);
    }

    #[test]
    fn test_stats_arc_sharing() {
        let sm = StateManager::new();
        let stats_arc = sm.stats_arc();

        // Add request first
        sm.add_request(
            &crate::ui::app_state::MessageSource::Human,
            100,
            50,
            0.01,
            sm.compaction_generation(),
        );

        // Verify the Arc contains the updated data (testing Arc sharing)
        let stats = stats_arc.lock().unwrap();
        assert_eq!(
            stats.total_api_calls, 1,
            "Arc reference should see the shared data"
        );
    }

    /// Test that get_agent_history() includes ToolCall and ToolResult messages
    /// as proper rig message types (AssistantContent::ToolCall and UserContent::ToolResult).
    #[test]
    fn test_get_agent_history_includes_tool_messages() {
        let sm = StateManager::new();

        // Add a realistic conversation with tool calls
        sm.add_user_message("List the files".to_string());
        sm.add_tool_call(
            MessageSource::Human,
            None,
            "bash".to_string(),
            r#"{"command":"ls"}"#.to_string(),
            Some("call_1".to_string()),
        );
        sm.add_tool_result(
            MessageSource::Human,
            "bash".to_string(),
            r#"{"command":"ls"}"#.to_string(),
            "file1.txt\nfile2.txt".to_string(),
            Some("call_1".to_string()),
        );
        sm.add_assistant_message("Here are the files: file1.txt and file2.txt".to_string());

        // StateManager should have 4 messages in its chat state
        let state = sm.get_state();
        assert_eq!(
            state.chat.messages.len(),
            4,
            "StateManager should have 4 chat messages (user, tool_call, tool_result, assistant)"
        );

        // get_agent_history() MUST return all 4 messages including tool messages.
        // The compaction algorithm's find_needed_tool_calls() depends on seeing
        // ToolCall messages to preserve tool call/result integrity.
        let history = sm.get_agent_history();
        assert_eq!(
            history.len(),
            4,
            "get_agent_history() should return all 4 messages including tool messages. \
             Got {} -- tool messages are being silently dropped.",
            history.len()
        );
    }

    /// Test that get_agent_history() produces proper rig ToolCall messages (not text approximations).
    /// The result is added too because an orphan call would be answered as
    /// INTERRUPTED at the wire boundary.
    #[test]
    fn test_get_agent_history_tool_call_is_structured() {
        use rig_core::completion::message::{AssistantContent, Message as RigMessage};

        let sm = StateManager::new();
        sm.add_tool_call(
            MessageSource::Human,
            None,
            "bash".to_string(),
            r#"{"command":"ls -la"}"#.to_string(),
            Some("call_42".to_string()),
        );
        sm.add_tool_result(
            MessageSource::Human,
            "bash".to_string(),
            r#"{"command":"ls -la"}"#.to_string(),
            "ok".to_string(),
            Some("call_42".to_string()),
        );

        let history = sm.get_agent_history();
        assert_eq!(history.len(), 2);

        match &history[0] {
            RigMessage::Assistant { content, .. } => {
                let first = content.first();
                match first {
                    AssistantContent::ToolCall(tc) => {
                        assert_eq!(tc.function.name, "bash");
                        assert_eq!(tc.id, "call_42");
                        assert_eq!(
                            tc.function.arguments,
                            serde_json::json!({"command": "ls -la"})
                        );
                    }
                    other => panic!("Expected ToolCall, got {:?}", other),
                }
            }
            other => panic!("Expected Assistant message, got {:?}", other),
        }
    }

    /// Test that get_agent_history() produces proper rig ToolResult messages.
    /// The call is added too because a stray result without its call is
    /// dropped at the wire boundary.
    #[test]
    fn test_get_agent_history_tool_result_is_structured() {
        use rig_core::completion::message::{
            Message as RigMessage, ToolResultContent, UserContent,
        };

        let sm = StateManager::new();
        sm.add_tool_call(
            MessageSource::Human,
            None,
            "bash".to_string(),
            r#"{"command":"ls"}"#.to_string(),
            Some("call_42".to_string()),
        );
        sm.add_tool_result(
            MessageSource::Human,
            "bash".to_string(),
            r#"{"command":"ls"}"#.to_string(),
            "file1.txt\nfile2.txt".to_string(),
            Some("call_42".to_string()),
        );

        let history = sm.get_agent_history();
        assert_eq!(history.len(), 2);

        match &history[1] {
            RigMessage::User { content } => {
                let first = content.first();
                match first {
                    UserContent::ToolResult(tr) => {
                        assert_eq!(tr.id, "call_42");
                        match tr.content.first() {
                            ToolResultContent::Text(t) => {
                                assert_eq!(t.text, "file1.txt\nfile2.txt");
                            }
                            other => panic!("Expected Text, got {:?}", other),
                        }
                    }
                    other => panic!("Expected ToolResult, got {:?}", other),
                }
            }
            other => panic!("Expected User message, got {:?}", other),
        }
    }

    // Historical note: the old StateManager-level regression test was removed
    // because the fix lives at the call-site layer — see
    // `tests/scenarios/queued_input_tests.rs`.

    /// ChatMessage structured fields are correctly populated for tool messages
    #[test]
    fn test_chat_message_structured_fields() {
        let sm = StateManager::new();

        sm.add_user_message("List files".to_string());
        sm.add_tool_call(
            MessageSource::Human,
            None,
            "bash".to_string(),
            r#"{"command":"ls"}"#.to_string(),
            Some("call_1".to_string()),
        );
        sm.add_tool_result(
            MessageSource::Human,
            "bash".to_string(),
            r#"{"command":"ls"}"#.to_string(),
            "file1.txt\nfile2.txt".to_string(),
            Some("call_1".to_string()),
        );
        sm.add_assistant_message("Here are the files.".to_string());

        let state = sm.get_state();
        assert_eq!(state.chat.messages.len(), 4);

        // User message has no tool fields
        let user_msg = &state.chat.messages[0];
        assert!(user_msg.tool_name.is_none());

        // Tool call preserves structured data
        let tc_msg = &state.chat.messages[1];
        assert_eq!(tc_msg.tool_name.as_deref(), Some("bash"));
        assert_eq!(tc_msg.tool_args.as_deref(), Some(r#"{"command":"ls"}"#));
        assert_eq!(tc_msg.call_id.as_deref(), Some("call_1"));

        // Tool result preserves structured data
        let tr_msg = &state.chat.messages[2];
        assert_eq!(tr_msg.tool_name.as_deref(), Some("bash"));
        assert_eq!(tr_msg.tool_args.as_deref(), Some(r#"{"command":"ls"}"#));
        assert_eq!(tr_msg.tool_result.as_deref(), Some("file1.txt\nfile2.txt"));
        assert_eq!(tr_msg.call_id.as_deref(), Some("call_1"));

        // Assistant message has no tool fields
        let asst_msg = &state.chat.messages[3];
        assert!(asst_msg.tool_name.is_none());
    }

    /// Roundtrip: Conversation JSON -> ChatMessage -> rig Message preserves tool data
    #[test]
    fn test_roundtrip_conversation_json_to_rig_messages() {
        use crate::conversation::{Conversation, Message as ConvMsg};
        use rig_core::completion::message::{
            AssistantContent, Message as RigMessage, ToolResultContent, UserContent,
        };

        // Simulate loading a conversation from JSON
        let mut conv = Conversation::new(
            "test".to_string(),
            "test-prov".to_string(),
            "test-model".to_string(),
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

        // Serialize to JSON and back (simulating file persistence)
        let json = serde_json::to_string_pretty(&conv).unwrap();
        let loaded: Conversation = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.messages.len(), 4);

        // Verify tool call survived JSON roundtrip
        match &loaded.messages[1] {
            ConvMsg::ToolCall {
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

        // Verify tool result survived JSON roundtrip
        match &loaded.messages[2] {
            ConvMsg::ToolResult {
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

        // Convert to rig messages (the path used by convert_conversation_to_rig_messages)
        let rig_messages = crate::convert_conversation_to_rig_messages(&loaded);
        assert_eq!(
            rig_messages.len(),
            4,
            "All 4 messages should convert to rig messages"
        );

        // Verify rig tool call is structured
        match &rig_messages[1] {
            RigMessage::Assistant { content, .. } => match content.first() {
                AssistantContent::ToolCall(tc) => {
                    assert_eq!(tc.function.name, "bash");
                    assert_eq!(tc.id, "call_1");
                }
                other => panic!("Expected ToolCall content, got {:?}", other),
            },
            other => panic!("Expected Assistant, got {:?}", other),
        }

        // Verify rig tool result is structured
        match &rig_messages[2] {
            RigMessage::User { content } => match content.first() {
                UserContent::ToolResult(tr) => {
                    assert_eq!(tr.id, "call_1");
                    match tr.content.first() {
                        ToolResultContent::Text(t) => {
                            assert_eq!(t.text, "file1.txt\nfile2.txt");
                        }
                        other => panic!("Expected Text result, got {:?}", other),
                    }
                }
                other => panic!("Expected ToolResult content, got {:?}", other),
            },
            other => panic!("Expected User, got {:?}", other),
        }
    }

    // ─── compaction persistence roundtrip (issue #59) ────────────────────
    //
    // A compacted conversation must reload with its `compacted` flags and
    // Summary intact — else the full history resurfaces and re-trips the
    // threshold.
    #[test]
    fn compaction_survives_save_load_roundtrip() {
        use crate::ui::app_state::MessageRole;

        let sm = StateManager::new();

        // Post-compaction layout: tagged old messages, Summary at the
        // boundary, recent tail. The tool pair guards the tool-pair case.
        let mut old_user = ChatMessage::user("old question".into());
        old_user.compacted = true;
        let mut old_call = ChatMessage::tool_call("bash", "{}", Some("c1".into()));
        old_call.compacted = true;
        let mut old_result =
            ChatMessage::tool_result("bash", "{}", "old output", Some("c1".into()));
        old_result.compacted = true;
        let summary = ChatMessage::summary("Summary of earlier work".into());
        let recent_user = ChatMessage::user("recent question".into());
        let recent_agent = ChatMessage::agent("recent answer".into());

        {
            let mut state = sm.state.write().unwrap();
            state.chat.messages = vec![
                old_user,
                old_call,
                old_result,
                summary,
                recent_user,
                recent_agent,
            ];
        }

        let conv = Conversation::new("test".into(), "prov".into(), "model".into(), String::new());
        *sm.current_conversation.lock().unwrap() = Some(conv);

        // Save, wipe the live chat, reload — the real persistence path.
        sm.sync_to_conversation();
        {
            let mut state = sm.state.write().unwrap();
            state.chat.messages.clear();
        }
        sm.sync_from_conversation();

        let state = sm.get_state();
        let msgs = &state.chat.messages;

        // Nothing lost: 3 compacted + Summary + 2 recent = 6.
        assert_eq!(
            msgs.len(),
            6,
            "all messages (incl. Summary) must survive the roundtrip"
        );

        assert!(msgs[0].compacted && msgs[0].role == MessageRole::User);
        assert!(msgs[1].compacted && msgs[1].role == MessageRole::ToolCall);
        assert!(msgs[2].compacted && msgs[2].role == MessageRole::ToolResult);

        assert_eq!(msgs[3].role, MessageRole::Summary);
        assert!(!msgs[3].compacted);
        assert_eq!(msgs[3].content, "Summary of earlier work");

        assert!(!msgs[4].compacted && msgs[4].role == MessageRole::User);
        assert!(!msgs[5].compacted && msgs[5].role == MessageRole::Agent);

        // Compaction must not be undone by the reload (the #59 symptom).
        let uncompacted = msgs.iter().filter(|m| !m.compacted).count();
        assert_eq!(
            uncompacted, 3,
            "Summary + 2 recent — compaction must not be undone by reload"
        );
    }

    /// Pin /load survival of an orchestrator `ToolCall`/`ToolResult` pair whose
    /// adjacency is broken by a sub-agent's intervening turns. The load-time
    /// sanitizer is lane-blind and matches only on adjacent `ToolCall` →
    /// `ToolResult`; a `delegate` call followed by sub-agent rows followed by
    /// the delegate result currently loses both orchestrator rows (#271).
    #[test]
    fn load_conversation_preserves_delegate_pair_split_by_sub_agent_turns() {
        use crate::conversation::{Conversation, Message};
        use crate::storage::{ConversationStorage, InMemoryStorage};
        use crate::ui::app_state::{MessageRole, MessageSource};
        use rig_core::completion::message::{AssistantContent, Message as RigMessage, UserContent};
        use std::sync::Arc;

        let storage: Arc<dyn ConversationStorage> = Arc::new(InMemoryStorage::default());
        let sm = StateManager::new_arc_with_storage(storage.clone());

        let mut conv = Conversation::new(
            "delegation".into(),
            "test-prov".into(),
            "test-model".into(),
            String::new(),
        );
        // Push via struct literals so sub-agent rows can carry
        // `MessageSource::SubAgent { role }` — the `add_*` helpers hard-code Human.
        conv.messages.push(Message::User {
            content: "research this".into(),
            attachments: Vec::new(),
            compacted: false,
            source: MessageSource::Human,
            timestamp: chrono::Utc::now(),
        });
        conv.messages.push(Message::ToolCall {
            tool_name: "delegate".into(),
            arguments: "{}".into(),
            call_id: Some("call-1".into()),
            compacted: false,
            source: MessageSource::Human,
            thinking: Vec::new(),
            timestamp: chrono::Utc::now(),
            response_id: None,
        });
        conv.messages.push(Message::ToolCall {
            tool_name: "bash".into(),
            arguments: "{}".into(),
            call_id: Some("sub-1".into()),
            compacted: false,
            source: MessageSource::SubAgent {
                role: "researcher".into(),
            },
            thinking: Vec::new(),
            timestamp: chrono::Utc::now(),
            response_id: None,
        });
        conv.messages.push(Message::ToolResult {
            tool_name: "bash".into(),
            arguments: "{}".into(),
            result: "sub output".into(),
            call_id: Some("sub-1".into()),
            compacted: false,
            source: MessageSource::SubAgent {
                role: "researcher".into(),
            },
            images: Vec::new(),
            timestamp: chrono::Utc::now(),
        });
        conv.messages.push(Message::ToolResult {
            tool_name: "delegate".into(),
            arguments: "{}".into(),
            result: "findings".into(),
            call_id: Some("call-1".into()),
            compacted: false,
            source: MessageSource::Human,
            images: Vec::new(),
            timestamp: chrono::Utc::now(),
        });
        conv.messages.push(Message::Assistant {
            content: "here is the answer".into(),
            compacted: false,
            source: MessageSource::Human,
            thinking: Vec::new(),
            timestamp: chrono::Utc::now(),
            response_id: None,
        });

        // Go through the real /load path so the MessageSource serde round-trip
        // is exercised alongside `sync_from_conversation`.
        let id = conv.id;
        storage.save(&conv).unwrap();
        sm.load_conversation(id).unwrap();

        // (i) Transcript — the six rows must come back unchanged.
        let msgs = &sm.get_state().chat.messages;
        assert_eq!(
            msgs.len(),
            6,
            "sub-agent turns must not cause /load to drop orchestrator tool rows"
        );
        assert_eq!(
            msgs.iter().map(|m| m.role).collect::<Vec<_>>(),
            vec![
                MessageRole::User,
                MessageRole::ToolCall,
                MessageRole::ToolCall,
                MessageRole::ToolResult,
                MessageRole::ToolResult,
                MessageRole::Agent,
            ]
        );
        assert_eq!(msgs[1].role, MessageRole::ToolCall);
        assert_eq!(msgs[1].tool_name.as_deref(), Some("delegate"));
        assert_eq!(msgs[1].call_id.as_deref(), Some("call-1"));
        assert_eq!(msgs[1].source, MessageSource::Human);
        assert_eq!(msgs[4].role, MessageRole::ToolResult);
        assert_eq!(msgs[4].tool_name.as_deref(), Some("delegate"));
        assert_eq!(msgs[4].call_id.as_deref(), Some("call-1"));
        assert_eq!(msgs[4].source, MessageSource::Human);
        assert_eq!(msgs[2].role, MessageRole::ToolCall);
        assert_eq!(
            msgs[2].source,
            MessageSource::SubAgent {
                role: "researcher".into()
            }
        );
        assert_eq!(msgs[3].role, MessageRole::ToolResult);
        assert_eq!(
            msgs[3].source,
            MessageSource::SubAgent {
                role: "researcher".into()
            }
        );

        // (ii) Wire — sub-agent rows are filtered out by `is_orchestrator_context`,
        // and the surviving orchestrator rows form a `ToolCall` → `ToolResult`
        // pair that the wire layer must emit intact.
        let history = sm.get_agent_history();
        assert_eq!(
            history.len(),
            4,
            "wire history must carry the orchestrator tool pair alongside User+Agent"
        );
        let tc_id = match &history[1] {
            RigMessage::Assistant { content, .. } => content
                .iter()
                .find_map(|c| match c {
                    AssistantContent::ToolCall(tc) => Some(tc.id.clone()),
                    _ => None,
                })
                .expect("delegate ToolCall at index 1"),
            other => panic!("expected Assistant ToolCall at index 1, got {other:?}"),
        };
        let tr_id = match &history[2] {
            RigMessage::User { content } => content
                .iter()
                .find_map(|c| match c {
                    UserContent::ToolResult(tr) => Some(tr.id.clone()),
                    _ => None,
                })
                .expect("delegate ToolResult at index 2"),
            other => panic!("expected User ToolResult at index 2, got {other:?}"),
        };
        assert_eq!(tc_id, "call-1");
        assert_eq!(tr_id, "call-1");
    }

    /// An orphan ToolCall persisted by a crash mid-tool must survive the load
    /// into the display transcript (load no longer mutates) and reach the
    /// provider ANSWERED — the wire boundary in `get_agent_history` emits the
    /// call followed by a synthesized `INTERRUPTED` result, never a silent
    /// drop. Closes the gap left when
    /// `sync_from_conversation_sanitizes_orphan_call` was deleted in #271.
    /// This is the on-disk orphan (#262) contract.
    #[test]
    fn load_conversation_with_orphan_tool_call_yields_valid_wire_on_next_prompt() {
        use crate::conversation::{Conversation, Message};
        use crate::storage::{ConversationStorage, InMemoryStorage};
        use crate::ui::app_state::{MessageRole, MessageSource};
        use rig_core::completion::message::{
            AssistantContent, Message as RigMessage, ToolResultContent, UserContent,
        };
        use std::sync::Arc;

        let storage: Arc<dyn ConversationStorage> = Arc::new(InMemoryStorage::default());
        let sm = StateManager::new_arc_with_storage(storage.clone());

        let mut conv = Conversation::new(
            "orphan-recovery".into(),
            "test-prov".into(),
            "test-model".into(),
            String::new(),
        );
        conv.messages.push(Message::User {
            content: "run the thing".into(),
            attachments: Vec::new(),
            compacted: false,
            source: MessageSource::Human,
            timestamp: chrono::Utc::now(),
        });
        // Orphan: ToolCall with no following ToolResult, the shape left by a
        // crash that landed the model message but never reached the result row.
        conv.messages.push(Message::ToolCall {
            tool_name: "bash".into(),
            arguments: "{}".into(),
            call_id: Some("call-9".into()),
            compacted: false,
            source: MessageSource::Human,
            thinking: Vec::new(),
            timestamp: chrono::Utc::now(),
            response_id: None,
        });

        let id = conv.id;
        storage.save(&conv).unwrap();
        sm.load_conversation(id).unwrap();

        // (i) Load is honest — the orphan survives into the display transcript.
        let msgs = &sm.get_state().chat.messages;
        assert_eq!(
            msgs.len(),
            2,
            "orphan must survive /load (load no longer sanitises the transcript)"
        );
        assert_eq!(msgs[1].role, MessageRole::ToolCall);
        assert_eq!(msgs[1].call_id.as_deref(), Some("call-9"));

        // (ii) Simulate the next user prompt; it is re-supplied to the
        // provider separately and stripped from the wire history.
        sm.add_user_message("what happened?".to_string());

        let history = sm.get_agent_history();

        // Wire invariant walk (forward): every ToolCall is immediately
        // followed by a User carrying a matching ToolResult. Mirrors the
        // idiom in `get_agent_history_repairs_wedged_bg_user_between_tool_call_and_result`.
        for (idx, msg) in history.iter().enumerate() {
            let RigMessage::Assistant { content, .. } = msg else {
                continue;
            };
            let tool_call_ids: Vec<&str> = content
                .iter()
                .filter_map(|c| match c {
                    AssistantContent::ToolCall(tc) => Some(tc.id.as_str()),
                    _ => None,
                })
                .collect();
            if tool_call_ids.is_empty() {
                continue;
            }
            let next = history.get(idx + 1).unwrap_or_else(|| {
                panic!("orphan ToolCall leaked to wire at idx {idx}: {history:?}")
            });
            let RigMessage::User {
                content: next_content,
            } = next
            else {
                panic!(
                    "ToolCall at idx {idx} must be followed by a User message, got {next:?} (history: {history:?})"
                );
            };
            let result_ids: Vec<&str> = next_content
                .iter()
                .filter_map(|c| match c {
                    UserContent::ToolResult(tr) => Some(tr.id.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                result_ids, tool_call_ids,
                "ToolCall(s) at idx {idx} ({tool_call_ids:?}) must be immediately followed by ToolResult(s) with matching ids, got {result_ids:?} (history: {history:?})"
            );
        }

        // Wire invariant walk (inverse): no ToolResult without its preceding
        // matching ToolCall. Catches a ToolCall/Result reversal as well as a
        // stray Result that sanitize would have stripped.
        for (idx, msg) in history.iter().enumerate() {
            let RigMessage::User { content } = msg else {
                continue;
            };
            for c in content.iter() {
                let UserContent::ToolResult(tr) = c else {
                    continue;
                };
                let prev = if idx == 0 {
                    panic!(
                        "ToolResult {} at idx 0 has no preceding message: {history:?}",
                        tr.id
                    )
                } else {
                    &history[idx - 1]
                };
                let RigMessage::Assistant {
                    content: prev_content,
                    ..
                } = prev
                else {
                    panic!(
                        "ToolResult {} at idx {idx} must be preceded by an Assistant message, got {prev:?} (history: {history:?})",
                        tr.id
                    );
                };
                let prev_tc_ids: Vec<&str> = prev_content
                    .iter()
                    .filter_map(|c| match c {
                        AssistantContent::ToolCall(tc) => Some(tc.id.as_str()),
                        _ => None,
                    })
                    .collect();
                assert!(
                    prev_tc_ids.iter().any(|id| *id == tr.id),
                    "ToolResult {} at idx {idx} has no preceding matching ToolCall (prev tool calls: {prev_tc_ids:?}, history: {history:?})",
                    tr.id
                );
            }
        }

        // The orphan call must appear on the wire — answered by a
        // synthesized INTERRUPTED result, never silently dropped.
        let call_idx = history
            .iter()
            .position(|msg| {
                matches!(msg, RigMessage::Assistant { content, .. }
                if content.iter().any(|c| matches!(
                    c,
                    AssistantContent::ToolCall(tc) if tc.id == "call-9"
                )))
            })
            .expect("orphan ToolCall call-9 must appear on the wire (history: {history:?})");
        let next = history
            .get(call_idx + 1)
            .expect("call-9 must be immediately followed by its answer (history: {history:?})");
        let result = match next {
            RigMessage::User { content } => content
                .iter()
                .find_map(|c| match c {
                    UserContent::ToolResult(tr) if tr.id == "call-9" => Some(tr),
                    _ => None,
                })
                .expect("call-9 must be answered by a ToolResult with the same id (history: {history:?})"),
            other => panic!("expected the User ToolResult after call-9, got {other:?}"),
        };
        let text = result
            .content
            .iter()
            .find_map(|part| match part {
                ToolResultContent::Text(t) => Some(t.text.as_str()),
                _ => None,
            })
            .unwrap_or_default();
        assert!(
            text.starts_with("INTERRUPTED: no result was recorded"),
            "the orphan must be answered with UNRECORDED_RESULT, got: {text}"
        );

        // Read-time repair is pure (I4): the transcript is untouched.
        assert_eq!(
            sm.get_state().chat.messages.len(),
            3,
            "get_agent_history must not write synthesized rows back to the transcript"
        );
    }

    // ─── todo persistence roundtrip ──────────────────────────────────────

    /// Todo items round-trip through sync_to_conversation / sync_from_conversation.
    #[test]
    fn todo_roundtrip_through_sync() {
        use crate::tools::todo::TodoStatus;

        let sm = StateManager::new();

        // Add some todos
        {
            let mut list = sm.todo_list.lock().unwrap();
            list.add("Fix auth bug".into());
            list.add("Write tests".into());
            list.update_status(1, TodoStatus::InProgress);
        }

        // Build a conversation and set it as current
        let mut conv =
            Conversation::new("test".into(), "prov".into(), "model".into(), String::new());
        conv.add_user_message("hello".into());
        *sm.current_conversation.lock().unwrap() = Some(conv);

        // Save todos into conversation
        sm.sync_to_conversation();

        // Verify conversation has todos
        {
            let guard = sm.current_conversation.lock().unwrap();
            let conv = guard.as_ref().unwrap();
            assert_eq!(conv.todos.list().len(), 2);
            assert_eq!(conv.todos.list()[0].task, "Fix auth bug");
            assert_eq!(conv.todos.list()[0].status, TodoStatus::InProgress);
            assert_eq!(conv.todos.list()[1].task, "Write tests");
            assert_eq!(conv.todos.list()[1].status, TodoStatus::Pending);
        }

        // Clear the live todo list (simulate new session)
        {
            let mut list = sm.todo_list.lock().unwrap();
            *list = crate::tools::todo::TodoList::new();
        }

        // Load todos back from conversation
        sm.sync_from_conversation();

        // Verify todos restored
        {
            let list = sm.todo_list.lock().unwrap();
            assert_eq!(list.list().len(), 2);
            assert_eq!(list.list()[0].task, "Fix auth bug");
            assert_eq!(list.list()[0].status, TodoStatus::InProgress);
            assert_eq!(list.list()[1].task, "Write tests");
            assert_eq!(list.list()[1].status, TodoStatus::Pending);
        }

        // Verify next_id preserved (adding a new task gets id=3, not 1)
        {
            let mut list = sm.todo_list.lock().unwrap();
            let result = list.add("Third task".into());
            assert_eq!(result.id, 3, "next_id must survive roundtrip");
        }
    }

    /// Loading a conversation preserves each message's original timestamp
    /// (converted UTC→Local for display) instead of stamping the load time.
    /// Also covers the save half: sync_to_conversation must carry the live
    /// timestamp through rather than clobbering it with Utc::now().
    #[test]
    fn sync_preserves_original_message_timestamps() {
        use crate::conversation::Message as ConvMsg;
        use chrono::{DateTime, Local, TimeZone, Utc};

        // Two known, distinct times well in the past so they can never be
        // confused with Local::now() / Utc::now().
        let t_user: DateTime<Utc> = Utc.with_ymd_and_hms(2021, 3, 4, 8, 15, 0).unwrap();
        let t_agent: DateTime<Utc> = Utc.with_ymd_and_hms(2021, 3, 4, 8, 16, 30).unwrap();

        // ── Load half ──────────────────────────────────────────────────
        // Build a conversation whose messages carry the known timestamps.
        let mut conv =
            Conversation::new("test".into(), "prov".into(), "model".into(), String::new());
        conv.messages.push(ConvMsg::User {
            content: "hello".into(),
            attachments: Vec::new(),
            compacted: false,
            source: crate::ui::app_state::MessageSource::Human,
            timestamp: t_user,
        });
        conv.messages.push(ConvMsg::Assistant {
            content: "hi there".into(),
            compacted: false,
            source: crate::ui::app_state::MessageSource::Human,
            thinking: Vec::new(),
            timestamp: t_agent,
            response_id: None,
        });

        let sm = StateManager::new();
        *sm.current_conversation.lock().unwrap() = Some(conv);
        sm.sync_from_conversation();

        let state = sm.get_state();
        assert_eq!(state.chat.messages.len(), 2);
        assert_eq!(
            state.chat.messages[0].timestamp,
            t_user.with_timezone(&Local),
            "user message must keep its original timestamp, not the load time"
        );
        assert_eq!(
            state.chat.messages[1].timestamp,
            t_agent.with_timezone(&Local),
            "agent message must keep its original timestamp, not the load time"
        );

        // ── Save half ──────────────────────────────────────────────────
        // Saving must carry the live ChatMessage timestamp back into the
        // persisted Message, not overwrite it with the save time.
        sm.sync_to_conversation();
        let guard = sm.current_conversation.lock().unwrap();
        let saved = guard.as_ref().unwrap();
        match &saved.messages[0] {
            ConvMsg::User { timestamp, .. } => assert_eq!(
                *timestamp, t_user,
                "save must preserve the original timestamp, not stamp Utc::now()"
            ),
            other => panic!("expected User, got {other:?}"),
        }
        match &saved.messages[1] {
            ConvMsg::Assistant { timestamp, .. } => assert_eq!(
                *timestamp, t_agent,
                "save must preserve the original timestamp, not stamp Utc::now()"
            ),
            other => panic!("expected Assistant, got {other:?}"),
        }
    }

    /// Pre-todo-persistence conversation JSON loads with empty todos.
    #[test]
    fn pre_todo_persistence_conversation_loads_with_empty_todos() {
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
        assert!(conv.todos.list().is_empty());
    }

    /// Loading a conversation with todos auto-shows the todo panel.
    #[test]
    fn sync_from_conversation_with_todos_auto_shows_panel() {
        let sm = StateManager::new();

        // Build a conversation that has todos
        let mut conv =
            Conversation::new("test".into(), "prov".into(), "model".into(), String::new());
        conv.add_user_message("hello".into());
        conv.todos.add("Task from saved convo".into());
        *sm.current_conversation.lock().unwrap() = Some(conv);

        // Panel starts hidden
        assert!(!sm.get_state().todo.visible);

        // Load the conversation
        sm.sync_from_conversation();

        // Panel should now be visible because the convo has todos
        assert!(sm.get_state().todo.visible);
    }

    /// Loading a conversation without todos does NOT auto-show the panel.
    #[test]
    fn sync_from_conversation_without_todos_keeps_panel_hidden() {
        let sm = StateManager::new();

        let mut conv =
            Conversation::new("test".into(), "prov".into(), "model".into(), String::new());
        conv.add_user_message("hello".into());
        *sm.current_conversation.lock().unwrap() = Some(conv);

        assert!(!sm.get_state().todo.visible);
        sm.sync_from_conversation();
        assert!(!sm.get_state().todo.visible);
    }

    // ─── workin-baby: working-indicator state transitions ────────────────

    #[test]
    fn set_running_true_stamps_run_started_at() {
        let sm = StateManager::new();
        let before = sm.get_state();
        assert!(
            before.run_started_at.is_none(),
            "idle state has no start time"
        );
        assert!(!before.is_running);

        sm.set_running(true);

        let after = sm.get_state();
        assert!(after.is_running, "is_running flips to true");
        assert!(after.run_started_at.is_some(), "run_started_at is stamped");
    }

    #[test]
    fn set_running_false_clears_run_started_at_and_status() {
        let sm = StateManager::new();
        sm.set_running(true);
        sm.set_status(Some("bash".to_string()));

        // Mid-run: both fields populated.
        let mid = sm.get_state();
        assert!(mid.is_running);
        assert!(mid.run_started_at.is_some());
        assert_eq!(mid.status_message.as_deref(), Some("bash"));

        sm.set_running(false);

        let after = sm.get_state();
        assert!(!after.is_running, "is_running flips to false");
        assert!(
            after.run_started_at.is_none(),
            "run_started_at must be cleared on stop"
        );
        assert!(
            after.status_message.is_none(),
            "status_message must be cleared on stop (per workin-baby §5.2)"
        );
    }

    #[test]
    fn set_running_toggle_restamps_run_started_at() {
        let sm = StateManager::new();
        sm.set_running(true);
        let first = sm.get_state().run_started_at.expect("stamped on start");

        std::thread::sleep(std::time::Duration::from_millis(5));

        sm.set_running(false);
        sm.set_running(true);
        let second = sm
            .get_state()
            .run_started_at
            .expect("re-stamped on restart");

        assert!(second > first);
    }

    // ─── /exit command: StateManager-side signal ─────────────────────────
    //
    // `/exit` can't call `ReplUi::running = false` directly — the command
    // dispatcher runs in the agent loop, not the view. Instead it sets
    // `AppState.exit_requested = true`, which the view observes on its
    // next tick and uses to break its run loop. Same pattern as
    // `is_running`: state lives in the Model, Views react.

    #[test]
    fn exit_requested_defaults_to_false() {
        let sm = StateManager::new();
        assert!(!sm.get_state().exit_requested);
        assert!(!sm.exit_requested());
    }

    #[test]
    fn request_exit_sets_the_flag() {
        let sm = StateManager::new();
        sm.request_exit();
        assert!(sm.get_state().exit_requested);
        assert!(sm.exit_requested());
    }

    #[test]
    fn request_exit_notifies_subscribers() {
        // The REPL's skip-idle-tick guard only redraws on revision bumps
        // or local_dirty. If request_exit didn't notify, the view could
        // stay parked in its idle branch and never observe the flag.
        let sm = StateManager::new();
        let before = sm.revision();
        sm.request_exit();
        assert!(
            sm.revision() > before,
            "request_exit must bump revision so the UI wakes up"
        );
    }

    // ── Context State Sync ──────────────────────────────────────────────────
    // The status bar reads AppState.context.usage_percentage(). That number
    // is computed from current_usage / window_size. If we never populate
    // those fields the indicator is stuck at 0% forever — which is exactly
    // what users saw before these tests existed.

    fn sm_with_context_size(window: usize) -> Arc<StateManager> {
        use crate::config::ContextConfig;
        let sm = StateManager::new_arc();
        let cfg = ContextConfig {
            threshold: 0.8,
            keep_recent: 5,
            enabled: true,
            compaction_model: None,
        };
        // No compaction model — we're not exercising compact() here.
        let cm = ContextManager::new(cfg, window, None);
        sm.init_context_manager(cm);
        sm
    }

    /// The delegate tool sizes each sub-agent's budget from this fraction
    /// against the *role's* context size, so it must reflect config exactly.
    #[test]
    fn compaction_threshold_reports_fraction_when_enabled() {
        let sm = sm_with_context_size(128_000);
        assert_eq!(sm.compaction_threshold(), Some(0.8));
    }

    /// No `ContextManager` (or compaction disabled) means no budget — the
    /// sub-agent gate then stays off rather than guessing a threshold.
    #[test]
    fn compaction_threshold_none_without_manager_or_when_disabled() {
        use crate::config::ContextConfig;

        let bare = StateManager::new_arc();
        assert_eq!(bare.compaction_threshold(), None);

        let sm = StateManager::new_arc();
        let cfg = ContextConfig {
            threshold: 0.8,
            keep_recent: 5,
            enabled: false,
            compaction_model: None,
        };
        sm.init_context_manager(ContextManager::new(cfg, 128_000, None));
        assert_eq!(sm.compaction_threshold(), None);
    }

    #[test]
    fn context_size_populated_after_init_context_manager() {
        let sm = sm_with_context_size(128_000);
        let state = sm.get_state();
        assert_eq!(
            state.context.window_size, 128_000,
            "window_size must be seeded at init so usage_percentage() isn't stuck on 0/0"
        );
        assert!(
            state.context.compaction_enabled,
            "compaction_enabled must flow from ContextConfig into AppState"
        );
        assert!(
            (state.context.compaction_threshold - 0.8).abs() < f64::EPSILON,
            "compaction_threshold must flow from ContextConfig into AppState"
        );
    }

    /// The context meter measures the ORCHESTRATOR's context, not "whatever
    /// lane spoke last". A sub-agent's request runs on its own model with its
    /// own window and must never move the orchestrator's meter — otherwise a
    /// delegate call visibly collapses the user's context gauge to the
    /// sub-agent's tiny wire size.
    ///
    /// Pinned by the multi-pipeline plan § 6 (bonus): `sync_stats_to_ui` reads
    /// `last_orchestrator_input_tokens()`, the same signal the compaction gate
    /// already uses — not `last_input_tokens()` (last request on ANY lane).
    #[test]
    fn context_meter_tracks_orchestrator_lane_only() {
        use crate::ui::app_state::MessageSource;
        let sm = StateManager::new();

        // The orchestrator turn sets the meter.
        sm.add_request(
            &MessageSource::Human,
            1_000,
            100,
            0.0,
            sm.compaction_generation(),
        );
        assert_eq!(
            sm.get_state().context.current_usage,
            1_000,
            "orchestrator request must set the meter"
        );

        // A sub-agent turn must NOT clobber it, however small.
        sm.add_request(
            &MessageSource::SubAgent {
                role: "junior".into(),
            },
            50,
            10,
            0.0,
            sm.compaction_generation(),
        );
        assert_eq!(
            sm.get_state().context.current_usage,
            1_000,
            "a sub-agent's request must not move the orchestrator's context meter"
        );
    }

    /// The meter and the compaction gate must read the SAME number. Today they
    /// can disagree — the meter shows a sub-agent's last wire size while the
    /// gate reads the orchestrator's — which is how `/context` ends up
    /// contradicting its own threshold warning.
    #[test]
    fn context_meter_agrees_with_compaction_gate() {
        use crate::ui::app_state::MessageSource;
        // 1_000-token window, 0.8 threshold → the gate fires above 800.
        let sm = sm_with_context_size(1_000);

        // Enough traffic to clear the `keep_recent` floor (5) so the gate can
        // reach its token branch at all.
        for i in 0..5 {
            sm.add_user_message(format!("u{i}"));
            sm.add_assistant_message(format!("a{i}"));
        }

        sm.add_request(
            &MessageSource::Human,
            1_000,
            100,
            0.0,
            sm.compaction_generation(),
        );
        sm.add_request(
            &MessageSource::SubAgent {
                role: "junior".into(),
            },
            50,
            10,
            0.0,
            sm.compaction_generation(),
        );

        // The one invariant: what the user sees IS what the gate decides on.
        assert_eq!(
            sm.get_state().context.current_usage as usize,
            sm.current_input_tokens(),
            "the context meter must display the same token count the compaction gate reads"
        );

        // And that shared reading is over threshold, so the meter cannot show a
        // comfortable number while compaction is firing behind it.
        assert!(
            sm.needs_compaction(),
            "precondition: 1000 > 800 threshold on the orchestrator lane"
        );
        assert!(
            sm.get_state().context.current_usage > 800,
            "meter must show the over-threshold value that triggered compaction"
        );
    }

    /// `StateManager::needs_compaction()` is the new public accessor used by
    /// `SessionHook::on_completion_call` to gate in-loop compaction. It must
    /// reflect the same answer the internal trigger sites already use.
    ///
    /// Pinned by the in-loop compaction plan (`mid-compaction.md` § 3 Step 1).
    #[test]
    fn needs_compaction_accessor_matches_trigger_logic() {
        let sm = sm_with_context_size(1_000);

        // Empty conversation — never compact.
        assert!(!sm.needs_compaction());

        // Push some traffic but stay under the message-count fallback (keep_recent*3 = 15).
        for i in 0..3 {
            sm.add_user_message(format!("u{i}"));
            sm.add_assistant_message(format!("a{i}"));
        }
        assert!(
            !sm.needs_compaction(),
            "below message-count threshold and no token signal — must not compact"
        );

        // Drive last_input_tokens past 80% of 1_000 = 800.
        sm.add_request(
            &crate::ui::app_state::MessageSource::Human,
            900,
            50,
            0.0,
            sm.compaction_generation(),
        );
        assert!(
            sm.needs_compaction(),
            "token branch must fire when last_input_tokens > threshold"
        );
    }

    /// **The actual loop guard for in-loop compaction.** After
    /// `apply_compaction` (via `force_compact`) runs, the next
    /// `needs_compaction()` MUST return false even though no API call has
    /// happened yet — otherwise terminate-and-restart from
    /// `on_completion_call` infinite-loops (the `compactfuck.md` regression).
    ///
    /// Mechanism: `apply_compaction` calls `clear_last_input_tokens()` so the
    /// stale pre-compaction wire-size estimate stops driving the threshold,
    /// and the message-count fallback (which dropped to ~`keep_recent` after
    /// compaction) takes over.
    ///
    /// Pinned by `mid-compaction.md` § 3 Step 2.
    #[tokio::test]
    async fn force_compact_makes_needs_compaction_return_false() {
        use crate::config::ContextConfig;
        use crate::context_manager::ContextManager;

        // Build a SM with a real compaction model so `force_compact` does work.
        // We don't actually need to run an LLM — we just need enough messages
        // queued that compaction has something to summarize. Use the mock
        // compaction model from providers.
        let sm = StateManager::new_arc();
        let cfg = ContextConfig {
            threshold: 0.5, // 500 tokens of a 1000 window
            keep_recent: 3,
            enabled: true,
            compaction_model: None,
        };

        #[cfg(feature = "mock")]
        let compaction_model = {
            let (model, mock) = crate::providers::create_mock_compaction_model();
            mock.add_response(crate::mock::MockResponse::text("Summary."));
            Some(std::sync::Arc::new(model))
        };
        #[cfg(not(feature = "mock"))]
        let compaction_model = None;

        let cm = ContextManager::new(cfg, 1_000, compaction_model);
        sm.init_context_manager(cm);

        // Pile up enough messages to give compaction something to do.
        // (No fire-and-forget compaction fires from message-adds anymore —
        // `add_user_message` is now compaction-free; the hook gates it instead.)
        for i in 0..10 {
            sm.add_user_message(format!("user msg {i}"));
            sm.add_assistant_message(format!("assistant reply {i}"));
        }

        // Push last_input_tokens above the threshold (600 > 500).
        sm.add_request(
            &crate::ui::app_state::MessageSource::Human,
            600,
            50,
            0.0,
            sm.compaction_generation(),
        );
        assert!(
            sm.needs_compaction(),
            "precondition: needs_compaction must be true before we compact"
        );

        // Run compaction synchronously (the path the new 'compact' cancellation handler uses).
        #[cfg(feature = "mock")]
        {
            let result = sm.force_compact().await;
            assert!(
                result.is_some(),
                "force_compact must produce a result with mock summarizer queued"
            );

            // The whole point: post-compaction, needs_compaction must read false
            // even though no fresh API call has refreshed last_input_tokens yet.
            assert!(
                !sm.needs_compaction(),
                "needs_compaction must return false post-compaction (loop guard)"
            );
        }
        // Without the mock feature this test can't drive compaction; skip silently.
        #[cfg(not(feature = "mock"))]
        let _ = compaction_model;
    }

    // ── Compaction meter regressions (meter-and-focus ticket) ──────────────
    //
    // The "Orchestrator context" meter (`AppState.context.current_usage`)
    // and the compaction gate read the SAME signal:
    // `SessionStats::last_orchestrator_input_tokens`. Compaction clears it
    // (`apply_compaction` → `clear_last_input_tokens`) so the meter reads 0
    // while the session is live. These tests pin that the zero STICKS —
    // across save/load, across `/new`-style resets, and against a late
    // usage event for a request issued before the compaction.
    //
    // WARNING: these drive the meter at the StateManager level on purpose.
    // `TestRunner::process_session_hook_events` (src/test_runner.rs) replays
    // hook requests and re-seeds the old value — the scenarios harness
    // cannot see this bug. Do not port these to tests/scenarios.

    /// Context manager with a queued mock summary — the shape the neighbours
    /// build inline, factored so a test can stamp one on TWO StateManagers
    /// (pre- and post-reload). 1_000 window @ 0.5 → threshold 500,
    /// `keep_recent` 3.
    #[cfg(feature = "mock")]
    fn mock_compaction_cm() -> ContextManager {
        use crate::config::ContextConfig;
        let (model, mock) = crate::providers::create_mock_compaction_model();
        mock.add_response(crate::mock::MockResponse::text("Summary."));
        let cfg = ContextConfig {
            threshold: 0.5,
            keep_recent: 3,
            enabled: true,
            compaction_model: None,
        };
        ContextManager::new(cfg, 1_000, Some(Arc::new(model)))
    }

    /// Same manager, no compaction model — the not(mock) stand-in so the
    /// tests compile without the feature (they then can't drive compaction
    /// and skip their mock-gated asserts, like the neighbours).
    #[cfg(not(feature = "mock"))]
    fn mock_compaction_cm() -> ContextManager {
        use crate::config::ContextConfig;
        let cfg = ContextConfig {
            threshold: 0.5,
            keep_recent: 3,
            enabled: true,
            compaction_model: None,
        };
        ContextManager::new(cfg, 1_000, None)
    }

    /// **Persistence of the post-compaction zero (Bug A).** `apply_compaction`
    /// zeroes the live meter, but `clear_last_input_tokens` leaves
    /// `total_input_tokens` at the pre-compaction value and the
    /// orchestrator-scoped field is `None` (skipped in serialization,
    /// src/conversation.rs). `SessionStats::restore` on `/load` then re-seeds
    /// `last_orchestrator_input_tokens = Some(total_input_tokens)` from that
    /// stale value — so after a reload the meter shows the PRE-compaction
    /// size and `needs_compaction()` fires again on a conversation that was
    /// just compacted. The persisted fallback must round-trip the cleared
    /// reading, not the stale grand total.
    #[tokio::test]
    async fn compaction_then_reload_keeps_meter_zero() {
        use crate::storage::InMemoryStorage;

        let storage = Arc::new(InMemoryStorage::default());
        let sm = StateManager::new_arc_with_storage(storage.clone());
        sm.init_context_manager(mock_compaction_cm());

        sm.create_conversation(
            "post-compact".into(),
            "test-prov".into(),
            "test-model".into(),
            String::new(),
        );

        // Enough messages to clear the `keep_recent` floor and give the
        // summarizer work.
        for i in 0..10 {
            sm.add_user_message(format!("user msg {i}"));
            sm.add_assistant_message(format!("assistant reply {i}"));
        }

        // 600 > 500 threshold → the gate is live.
        sm.add_request(
            &MessageSource::Human,
            600,
            50,
            0.0,
            sm.compaction_generation(),
        );
        assert!(
            sm.needs_compaction(),
            "precondition: needs_compaction must be true before we compact"
        );

        #[cfg(feature = "mock")]
        {
            assert!(
                sm.force_compact().await.is_some(),
                "force_compact must produce a result with mock summarizer queued"
            );
            assert_eq!(
                sm.get_state().context.current_usage,
                0,
                "precondition: the live meter reads 0 immediately after compaction"
            );

            sm.save_conversation().expect("save conversation");
            let conv_id = sm.get_current_conversation_id().expect("convo id");

            // A FRESH StateManager (the reload path): same context-manager
            // config as boot, so the gate is live and can observe a stale
            // value.
            let sm2 = StateManager::new_arc_with_storage(storage.clone());
            sm2.init_context_manager(mock_compaction_cm());
            sm2.load_conversation(conv_id).expect("load conversation");

            assert_eq!(
                sm2.get_state().context.current_usage,
                0,
                "the meter must stay 0 after reload — today restore() re-seeds \
                 it from the stale pre-compaction total_input_tokens (got {})",
                sm2.get_state().context.current_usage
            );
            assert!(
                !sm2.needs_compaction(),
                "a just-compacted conversation must not re-fire the compaction \
                 gate after reload"
            );
        }
        #[cfg(not(feature = "mock"))]
        let _ = storage;
    }

    /// **`/new` / `/reset` must zero the meter (Bug C).** `reset_stats` calls
    /// `SessionStats::reset`, which clears the cumulative totals but NOT
    /// `last_orchestrator_input_tokens` — so the context meter keeps showing
    /// the previous session's wire size after a reset (and the compaction
    /// gate would fire on a brand-new conversation).
    #[test]
    fn reset_stats_zeroes_context_meter() {
        let sm = StateManager::new();
        sm.add_request(
            &MessageSource::Human,
            600,
            50,
            0.0,
            sm.compaction_generation(),
        );
        assert_eq!(
            sm.get_state().context.current_usage,
            600,
            "precondition: the meter shows the last orchestrator request"
        );

        sm.reset_stats();

        assert_eq!(
            sm.get_state().context.current_usage,
            0,
            "reset_stats must zero the context meter — today reset() leaves \
             last_orchestrator_input_tokens behind (got {})",
            sm.get_state().context.current_usage
        );
    }

    /// **Characterization (GREEN today):** the last broadcast frame after
    /// `force_compact` carries `current_usage == 0`. Web clients render the
    /// meter from these frames; this pins that the post-compaction frame —
    /// the one a client sees while `/compact` runs — is zero, so the
    /// focus-mode regression (Bug 2) can't hide behind a stale frame.
    #[tokio::test]
    async fn force_compact_broadcasts_zero_meter() {
        let sm = StateManager::new_arc();
        sm.init_context_manager(mock_compaction_cm());

        for i in 0..10 {
            sm.add_user_message(format!("user msg {i}"));
            sm.add_assistant_message(format!("assistant reply {i}"));
        }
        sm.add_request(
            &MessageSource::Human,
            600,
            50,
            0.0,
            sm.compaction_generation(),
        );

        let mut rx = sm.subscribe();
        // Drain the initial "current state" frame so what we read below is
        // strictly the frames compaction produced.
        while rx.try_recv().is_ok() {}

        #[cfg(feature = "mock")]
        {
            assert!(
                sm.force_compact().await.is_some(),
                "force_compact must produce a result with mock summarizer queued"
            );
            // Everything after the model await is synchronous — every
            // notification is already in the channel.
            let mut last = None;
            while let Ok(s) = rx.try_recv() {
                last = Some(s);
            }
            let last = last.expect("compaction must broadcast at least one frame");
            assert_eq!(
                last.context.current_usage, 0,
                "the last broadcast frame after force_compact must carry a zeroed meter"
            );
        }
        #[cfg(not(feature = "mock"))]
        let _ = rx;
    }

    /// **Late usage event for a pre-compaction request (Bug B).** The
    /// event-task path (src/lib.rs `process_event_for_ui` →
    /// `sm.add_request`) records the usage of an LLM request that was issued
    /// BEFORE compaction but whose response event is processed AFTER it.
    /// The event carries the compaction generation live when the hook saw
    /// the response; `SessionStats` refuses to let a stamp older than the
    /// current generation move the orchestrator gate, so the stale reading
    /// can't walk back in and re-fire the gate on a just-compacted
    /// conversation.
    ///
    /// The test drives the EXACT production write — `sm.add_request` is the
    /// event task's only write path — and expresses "pre-compaction" the way
    /// production does: by stamp. The late write reuses the pre-compaction
    /// generation; the fresh write carries the current one. The contract:
    /// the meter stays 0 and the gate stays false after the late event — and
    /// a genuinely NEW post-compaction request MUST still set the meter
    /// (the companion assertion guards against an over-corrective
    /// "never set after compaction" fix).
    #[tokio::test]
    async fn late_pre_compaction_event_does_not_resurrect_meter() {
        let sm = StateManager::new_arc();
        sm.init_context_manager(mock_compaction_cm());

        for i in 0..10 {
            sm.add_user_message(format!("user msg {i}"));
            sm.add_assistant_message(format!("assistant reply {i}"));
        }
        // The stamp this request carries: the generation live at hook time.
        let pre_compaction = sm.compaction_generation();
        sm.add_request(&MessageSource::Human, 600, 50, 0.0, pre_compaction);

        assert!(
            sm.needs_compaction(),
            "precondition: needs_compaction must be true before we compact"
        );

        #[cfg(feature = "mock")]
        {
            assert!(
                sm.force_compact().await.is_some(),
                "force_compact must produce a result with mock summarizer queued"
            );
            assert_eq!(
                sm.get_state().context.current_usage,
                0,
                "precondition: the meter is zero right after compaction"
            );

            // The late event-task write: the usage event of the 600-token
            // pre-compaction request, processed after the compaction landed.
            // Same stamp as before — now stale.
            sm.add_request(&MessageSource::Human, 600, 50, 0.0, pre_compaction);

            assert_eq!(
                sm.get_state().context.current_usage,
                0,
                "a late pre-compaction usage event must not resurrect the meter \
                 (got {})",
                sm.get_state().context.current_usage
            );
            assert!(
                !sm.needs_compaction(),
                "the compaction gate must not re-fire from a stale pre-compaction event"
            );

            // A genuinely fresh post-compaction request still sets the meter
            // — the fix must discriminate by request age, not blanket-ignore
            // post-compaction readings.
            sm.add_request(
                &MessageSource::Human,
                700,
                40,
                0.0,
                sm.compaction_generation(),
            );
            assert_eq!(
                sm.get_state().context.current_usage,
                700,
                "a NEW post-compaction request must set the meter"
            );
        }
    }

    /// **New wire field (Bug 2, locked design):** `AppState.command_running`
    /// is `true` while a slash command runs — the Command arm and the
    /// SwitchModel/ChangeCwd/Select arms that also `set_running` — and false
    /// after. It is distinct from `is_running`: the frontend must NOT treat
    /// `is_running` alone as "a turn is in flight" during a command, or
    /// focus mode hides the last answer.
    ///
    /// RED by compile: `AppState::command_running` and
    /// `StateManager::set_command_running` do not exist yet. The fix adds
    /// the field (manual `Serialize` — the `serialize_struct` count goes
    /// 26 → 27) plus the StateManager setter.
    #[test]
    fn set_command_running_round_trips() {
        let sm = StateManager::new();
        assert!(!sm.get_state().command_running, "default is false");

        sm.set_command_running(true);
        assert!(
            sm.get_state().command_running,
            "set_command_running(true) must set the field"
        );
        let json = serde_json::to_string(&sm.get_state()).expect("serialize AppState");
        assert!(
            json.contains("\"command_running\":true"),
            "the wire JSON must carry command_running, got: {json}"
        );

        sm.set_command_running(false);
        assert!(
            !sm.get_state().command_running,
            "set_command_running(false) must clear the field"
        );
        let json = serde_json::to_string(&sm.get_state()).expect("serialize AppState");
        assert!(
            json.contains("\"command_running\":false"),
            "the wire JSON must carry command_running=false, got: {json}"
        );
    }

    // ── Vision / multimodal history ───────────────────────────────────────

    /// A reference-only attachment (no file on disk) — enough for wire
    /// shape tests that never read bytes.
    fn sample_attachment(name: &str) -> crate::attachments::Attachment {
        use crate::attachments::{Attachment, AttachmentKind};
        Attachment {
            id: uuid::Uuid::new_v4(),
            convo: uuid::Uuid::new_v4(),
            name: name.to_string(),
            mime: "image/png".to_string(),
            size: 4,
            kind: AttachmentKind::Image,
        }
    }

    /// A store rooted at a path that never exists — for tests that only
    /// exercise the no-attachment / text-only wire paths.
    fn dummy_store() -> crate::attachments::UploadStore {
        crate::attachments::UploadStore::new(
            std::path::PathBuf::from("/nonexistent-uploads-root"),
            crate::config::UploadsConfig::default(),
        )
    }

    #[test]
    fn get_agent_history_emits_text_only_user_when_no_attachments() {
        use rig_core::completion::message::{Message as RigMessage, UserContent};

        let sm = StateManager::new();
        sm.add_user_message("first".to_string());
        sm.add_assistant_message("reply".to_string());
        sm.add_user_message("second".to_string());

        // Trailing user is excluded; only the first User + Assistant show up.
        let history = sm.get_agent_history();
        assert_eq!(history.len(), 2);
        match &history[0] {
            RigMessage::User { content } => {
                let parts: Vec<_> = content.iter().collect();
                assert_eq!(parts.len(), 1);
                assert!(matches!(parts[0], UserContent::Text(_)));
            }
            _ => panic!("expected User message at index 0"),
        }
    }

    #[tokio::test]
    async fn get_agent_history_emits_image_then_text_order_when_attachments_present() {
        use base64::Engine;
        use rig_core::completion::message::{Message as RigMessage, UserContent};

        let tmp = tempfile::tempdir().unwrap();
        let store = crate::attachments::UploadStore::new(
            tmp.path().to_path_buf(),
            crate::config::UploadsConfig::default(),
        );
        let png = base64::engine::general_purpose::STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==")
            .expect("valid base64 fixture");
        let convo = Uuid::new_v4();
        let a = store
            .store(convo, "a.png", &png[..])
            .await
            .expect("store a");
        let b = store
            .store(convo, "b.png", &png[..])
            .await
            .expect("store b");

        let sm = StateManager::new().with_uploads(store);
        sm.set_supports_vision(true);
        sm.add_user_message_with_attachments("what's this?".to_string(), vec![a, b]);
        sm.add_assistant_message("a cat".to_string());
        // Add a trailing text user to push the multimodal message *into* history.
        sm.add_user_message("follow-up".to_string());

        let history = sm.get_agent_history();
        assert_eq!(history.len(), 2, "trailing user must be excluded");
        match &history[0] {
            RigMessage::User { content } => {
                let parts: Vec<_> = content.iter().collect();
                assert_eq!(parts.len(), 3, "expected [Image, Image, Text]");
                assert!(matches!(parts[0], UserContent::Image(_)));
                assert!(matches!(parts[1], UserContent::Image(_)));
                assert!(matches!(parts[2], UserContent::Text(_)));
            }
            other => panic!("expected User message, got {other:?}"),
        }
    }

    /// An image tool result (the JSON shape `view_image` emits) must be
    /// reconstructed as a rig `ToolResultContent::Image`, not flattened to a
    /// base64 text blob — otherwise the model never sees the picture.
    #[test]
    fn get_agent_history_reconstructs_image_tool_result_as_image() {
        use rig_core::completion::message::{
            Message as RigMessage, ToolResultContent, UserContent,
        };

        let sm = StateManager::new();
        sm.add_user_message("look".to_string());
        sm.add_tool_call(
            MessageSource::Human,
            None,
            "view_image".to_string(),
            r#"{"path":"/tmp/x.png"}"#.to_string(),
            Some("call_1".to_string()),
        );
        // Exactly the shape `view_image` returns.
        sm.add_tool_result(
            MessageSource::Human,
            "view_image".to_string(),
            r#"{"path":"/tmp/x.png"}"#.to_string(),
            r#"{"type":"image","data":"aGVsbG8=","mimeType":"image/png"}"#.to_string(),
            Some("call_1".to_string()),
        );
        // A trailing user turn so the tool result is not the excluded last msg.
        sm.add_user_message("describe it".to_string());

        let history = sm.get_agent_history();
        let tool_result = history
            .iter()
            .find_map(|m| match m {
                RigMessage::User { content } => content.iter().find_map(|c| match c {
                    UserContent::ToolResult(tr) => Some(tr.clone()),
                    _ => None,
                }),
                _ => None,
            })
            .expect("a tool result must be present in history");

        assert!(
            matches!(tool_result.content.first(), ToolResultContent::Image(_)),
            "image tool result must reconstruct as Image, got {:?}",
            tool_result.content.first()
        );
    }

    #[cfg(feature = "mock")]
    #[tokio::test]
    async fn apply_compaction_elides_newly_hidden_view_image_rows_and_keeps_refs() {
        use crate::storage::InMemoryStorage;
        use crate::tools::view_image;
        use crate::ui::app_state::{MessageRole, MessageSource};
        use std::sync::Arc;

        let sm = StateManager::new_arc_with_storage(Arc::new(InMemoryStorage::default()));
        sm.init_context_manager(mock_compaction_cm());
        sm.create_conversation(
            "compaction-image".into(),
            "p".into(),
            "m".into(),
            String::new(),
        );
        // A real cache entry is what licenses elision (the raw payload is no
        // longer the only copy), so spill actual bytes rather than fabricating
        // a ref that nothing backs.
        let bytes = format!("peakbot-compaction-image-{}", uuid::Uuid::new_v4()).into_bytes();
        let r = crate::image_cache::spill(
            &bytes,
            rig_core::completion::message::ImageMediaType::PNG,
            "shot.png",
        )
        .expect("spill must succeed into the real cache");
        assert!(
            crate::image_cache::path_for(&r.id).is_some(),
            "test fixture: the ref must resolve to a cache file"
        );
        let args = r#"{"path":"shot.png"}"#;
        let payload = serde_json::json!({ "type": "image", "data": "A".repeat(200_000),
            "mimeType": "image/png", "image_ref": r })
        .to_string();
        sm.add_tool_call(
            MessageSource::Human,
            None,
            view_image::NAME.into(),
            args.into(),
            Some("img-1".into()),
        );
        sm.add_tool_result(
            MessageSource::Human,
            view_image::NAME.into(),
            args.into(),
            payload,
            Some("img-1".into()),
        );
        sm.add_assistant_message("saw it".into());
        for i in 0..4 {
            sm.add_user_message(format!("u{i}"));
            sm.add_assistant_message(format!("a{i}"));
        }
        // A delegate pair that straddles the boundary: its call is rescued by
        // `needed_tc`, its result stays live.
        sm.add_tool_call(
            MessageSource::Human,
            None,
            "delegate".into(),
            r#"{"role":"mid","task":"survey"}"#.into(),
            Some("c1".into()),
        );
        let sub = MessageSource::SubAgent { role: "mid".into() };
        for i in 0..6 {
            sm.add_tool_call(
                sub.clone(),
                None,
                "bash".into(),
                format!("{{\"i\":{i}}}"),
                Some(format!("sub-{i}")),
            );
            sm.add_tool_result(
                sub.clone(),
                "bash".into(),
                format!("{{\"i\":{i}}}"),
                format!("out-{i}"),
                Some(format!("sub-{i}")),
            );
        }
        sm.add_assistant_message_sourced(sub, "sub-agent done".into());
        sm.add_tool_result(
            MessageSource::Human,
            "delegate".into(),
            r#"{"role":"mid","task":"survey"}"#.into(),
            "DELEGATE_RESULT".into(),
            Some("c1".into()),
        );
        sm.add_assistant_message("done".into());

        assert!(
            sm.force_compact().await.is_some(),
            "compaction must run with the mock model"
        );
        let messages = sm.get_state().chat.messages;
        let image_row = messages
            .iter()
            .find(|m| m.role == MessageRole::ToolResult && m.call_id.as_deref() == Some("img-1"))
            .expect("image row must survive compaction");
        assert!(image_row.compacted, "the row is behind the boundary");
        assert!(
            image_row
                .tool_result
                .as_ref()
                .is_some_and(|s| s.len() < 512),
            "newly hidden rows must be elided, was {:?} bytes",
            image_row.tool_result.as_ref().map(|s| s.len())
        );
        assert_eq!(image_row.images, vec![r.clone()]);
        assert_eq!(image_row.content, "🖼 shot.png");
        let rescued = messages
            .iter()
            .find(|m| m.role == MessageRole::ToolCall && m.call_id.as_deref() == Some("c1"))
            .expect("rescued delegate call");
        assert!(
            !rescued.compacted,
            "a needed tool call must stay in the live context"
        );

        let value =
            serde_json::to_value(sm.get_current_conversation().unwrap()).expect("serialize");
        let persisted = value["messages"]
            .as_array()
            .expect("messages array")
            .iter()
            .find(|m| m["role"] == "ToolResult" && m["call_id"] == "img-1")
            .expect("persisted ToolResult");
        assert!(
            persisted["result"].as_str().unwrap_or_default().len() < 512,
            "compaction's persist must write the elided payload"
        );
        assert_eq!(persisted["images"][0]["id"], serde_json::json!(r.id));

        if let Some(p) = crate::image_cache::path_for(&r.id) {
            let _ = std::fs::remove_file(p);
        }
    }

    /// H1 regression: a nonlive view_image row whose ImageRef has no
    /// resolvable cache file must keep its raw base64 payload through
    /// compaction — if the ref doesn't resolve the raw data is the only
    /// copy, and eliding it destroys the image.
    #[cfg(feature = "mock")]
    #[tokio::test]
    async fn apply_compaction_preserves_raw_payload_when_image_ref_unresolvable() {
        use crate::image_cache::ImageRef;
        use crate::storage::InMemoryStorage;
        use crate::tools::view_image;
        use crate::ui::app_state::{MessageRole, MessageSource};
        use std::sync::Arc;

        let sm = StateManager::new_arc_with_storage(Arc::new(InMemoryStorage::default()));
        sm.init_context_manager(mock_compaction_cm());
        sm.create_conversation(
            "compaction-unresolvable-ref".into(),
            "p".into(),
            "m".into(),
            String::new(),
        );

        // ImageRef with a cache ID that does NOT exist on disk. A distinct
        // sentinel id from the sibling test keeps the two independent even if
        // that fixture is later made resolvable.
        let r = ImageRef {
            id: format!("{}.png", "ab".repeat(32)),
            display_name: "shot.png".into(),
        };
        // Precondition: nothing backs this ref, so the raw payload is the only
        // copy of the image. Clear any stray entry to keep the test hermetic.
        if let Some(stale) = crate::image_cache::path_for(&r.id) {
            let _ = std::fs::remove_file(stale);
        }
        assert!(
            crate::image_cache::path_for(&r.id).is_none(),
            "test precondition: the ImageRef must not resolve to a cache file"
        );
        let args = r#"{"path":"shot.png"}"#;
        let large_payload = serde_json::json!({ "type": "image", "data": "A".repeat(200_000),
            "mimeType": "image/png", "image_ref": r })
        .to_string();
        sm.add_tool_call(
            MessageSource::Human,
            None,
            view_image::NAME.into(),
            args.into(),
            Some("img-1".into()),
        );
        sm.add_tool_result(
            MessageSource::Human,
            view_image::NAME.into(),
            args.into(),
            large_payload.clone(),
            Some("img-1".into()),
        );

        // Push the image row behind the compaction boundary.
        for i in 0..6 {
            sm.add_user_message(format!("u{i}"));
            sm.add_assistant_message(format!("a{i}"));
        }

        assert!(
            sm.force_compact().await.is_some(),
            "compaction must run with the mock model"
        );

        let messages = sm.get_state().chat.messages;
        let image_row = messages
            .iter()
            .find(|m| m.role == MessageRole::ToolResult && m.call_id.as_deref() == Some("img-1"))
            .expect("image row must survive compaction");
        assert!(image_row.compacted, "the row must be behind the boundary");

        // Because the ImageRef cache file does not exist, the row's raw
        // base64 payload must be preserved (not elided) — it is the only copy.
        let result = image_row
            .tool_result
            .as_deref()
            .expect("image row must still have a tool_result");
        assert!(
            result.starts_with(large_payload.as_str()),
            "a nonlive row whose ImageRef has no resolvable cache file must keep \
             its raw base64 payload through compaction; got {:?} bytes",
            result.len()
        );
    }

    #[test]
    fn get_agent_history_still_excludes_trailing_user_even_with_attachments() {
        let sm = StateManager::new();
        sm.add_user_message_with_attachments("hi".to_string(), vec![sample_attachment("cat.png")]);
        // Trailing user with attachments → excluded (matches existing behaviour).
        let history = sm.get_agent_history();
        assert!(history.is_empty());
    }

    #[test]
    fn get_agent_history_excludes_sub_agent_lane_keeps_background() {
        use crate::ui::app_state::{ChatMessage, MessageSource};
        use rig_core::completion::message::{AssistantContent, Message as RigMessage};

        let sm = StateManager::new();

        // Orchestrator turn (Human lane) + a delegate ToolCall/ToolResult (Human lane).
        sm.add_user_message("orchestrate this".to_string());
        sm.add_assistant_message("delegating".to_string());

        // A sub-agent's internal turns land in the transcript tagged SubAgent.
        // They must NEVER reach the orchestrator wire history.
        sm.update_chat(
            ChatMessage::agent("sub-agent thinking".to_string()).with_source(
                MessageSource::SubAgent {
                    role: "researcher".to_string(),
                },
            ),
        );
        sm.update_chat(ChatMessage::tool_call("bash", "{}", None).with_source(
            MessageSource::SubAgent {
                role: "researcher".to_string(),
            },
        ));

        // A background synthetic turn IS orchestrator-lane input and must survive.
        sm.update_chat(ChatMessage::user_from_background(
            "bg output".to_string(),
            vec![1],
        ));

        // Trailing assistant so the background user turn is not stripped as "trailing user".
        sm.add_assistant_message("done".to_string());

        let history = sm.get_agent_history();

        // No sub-agent content leaked into the orchestrator wire.
        let leaked = history.iter().any(|m| match m {
            RigMessage::Assistant { content, .. } => content.iter().any(|c| match c {
                AssistantContent::Text(t) => t.text.contains("sub-agent thinking"),
                _ => false,
            }),
            _ => false,
        });
        assert!(
            !leaked,
            "sub-agent turn leaked into orchestrator wire history"
        );

        // The background turn survived the lane filter.
        let has_bg = history.iter().any(|m| match m {
            RigMessage::User { content } => content.iter().any(|c| {
                matches!(c, rig_core::completion::message::UserContent::Text(t) if t.text.contains("bg output"))
            }),
            _ => false,
        });
        assert!(
            has_bg,
            "background turn was wrongly filtered from orchestrator wire history"
        );
    }

    /// Regression: a `bash_bg` synthetic user message can land between the
    /// `ToolCall` and its matching `ToolResult` when the event-processor task
    /// and the bg-drain seam race. The wire history must never emit a
    /// `ToolCall` that is not immediately followed by its matching
    /// `ToolResult`, or every provider rejects the next request with 400 and
    /// the conversation wedges permanently.
    #[test]
    fn get_agent_history_repairs_wedged_bg_user_between_tool_call_and_result() {
        use rig_core::completion::message::{AssistantContent, Message as RigMessage, UserContent};

        let sm = StateManager::new();

        sm.add_user_message("do thing".to_string());
        sm.add_assistant_message("thinking".to_string());
        sm.add_tool_call(
            MessageSource::Human,
            None,
            "bash".to_string(),
            "{}".to_string(),
            Some("call_x".to_string()),
        );
        // The wedge: the bg-drain seam lands its user message between the
        // tool call and its matching tool result.
        sm.add_user_message_from_background("bg noise".to_string(), vec![1]);
        sm.add_tool_result(
            MessageSource::Human,
            "bash".to_string(),
            "{}".to_string(),
            "ok".to_string(),
            Some("call_x".to_string()),
        );
        // Trailing user so the wedge is not the trailing-stripped slot.
        sm.add_user_message("next thing".to_string());

        let history = sm.get_agent_history();

        // Wire invariant: every ToolCall in the history is immediately
        // followed by a User message carrying a ToolResult with the same id.
        for (idx, msg) in history.iter().enumerate() {
            let RigMessage::Assistant { content, .. } = msg else {
                continue;
            };
            let tool_call_ids: Vec<&str> = content
                .iter()
                .filter_map(|c| match c {
                    AssistantContent::ToolCall(tc) => Some(tc.id.as_str()),
                    _ => None,
                })
                .collect();
            if tool_call_ids.is_empty() {
                continue;
            }
            let next = history.get(idx + 1).unwrap_or_else(|| {
                panic!("ToolCall at idx {idx} has no following message: {history:?}")
            });
            let RigMessage::User {
                content: next_content,
            } = next
            else {
                panic!(
                    "ToolCall at idx {idx} must be followed by a User message, got {next:?} (history: {history:?})"
                );
            };
            let result_ids: Vec<&str> = next_content
                .iter()
                .filter_map(|c| match c {
                    UserContent::ToolResult(tr) => Some(tr.id.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                result_ids, tool_call_ids,
                "ToolCall(s) at idx {idx} ({tool_call_ids:?}) must be immediately followed by ToolResult(s) with matching ids, got {result_ids:?} (history: {history:?})"
            );
        }
    }

    /// Inverse regression: a canonical transcript (ToolCall immediately
    /// followed by its ToolResult, then a user turn) must pass through
    /// `get_agent_history` untouched. Guards against an overzealous fix that
    /// mangles valid history.
    #[test]
    fn get_agent_history_preserves_canonical_tool_call_then_tool_result_pair() {
        use rig_core::completion::message::{AssistantContent, Message as RigMessage, UserContent};

        let sm = StateManager::new();

        sm.add_user_message("do thing".to_string());
        sm.add_assistant_message("thinking".to_string());
        sm.add_tool_call(
            MessageSource::Human,
            None,
            "bash".to_string(),
            "{}".to_string(),
            Some("call_x".to_string()),
        );
        sm.add_tool_result(
            MessageSource::Human,
            "bash".to_string(),
            "{}".to_string(),
            "ok".to_string(),
            Some("call_x".to_string()),
        );
        // Trailing user so the tool result is not the trailing-stripped slot.
        sm.add_user_message("trailing".to_string());

        let history = sm.get_agent_history();

        // Trailing user is excluded; the surviving 4 messages pass through.
        assert_eq!(history.len(), 4, "history: {history:?}");

        // The ToolCall at index 2 is immediately followed by the ToolResult
        // at index 3 — no orphan, no mangling.
        let tc_id = match &history[2] {
            RigMessage::Assistant { content, .. } => content
                .iter()
                .find_map(|c| match c {
                    AssistantContent::ToolCall(tc) => Some(tc.id.clone()),
                    _ => None,
                })
                .expect("ToolCall at index 2"),
            other => panic!("expected Assistant ToolCall at index 2, got {other:?}"),
        };
        let tr_id = match &history[3] {
            RigMessage::User { content } => content
                .iter()
                .find_map(|c| match c {
                    UserContent::ToolResult(tr) => Some(tr.id.clone()),
                    _ => None,
                })
                .expect("ToolResult at index 3"),
            other => panic!("expected User ToolResult at index 3, got {other:?}"),
        };
        assert_eq!(tc_id, "call_x");
        assert_eq!(tr_id, "call_x");
    }

    #[tokio::test]
    async fn build_current_turn_message_returns_multimodal_when_attachments_present() {
        use base64::Engine;
        use base64::engine::general_purpose::STANDARD;
        use rig_core::completion::message::{
            DocumentSourceKind, Message as RigMessage, UserContent,
        };

        // A stored PNG + a vision-flagged SM: the turn must be [Image, Text].
        let tmp = tempfile::tempdir().unwrap();
        let store = crate::attachments::UploadStore::new(
            tmp.path().to_path_buf(),
            crate::config::UploadsConfig::default(),
        );
        let sm = StateManager::new().with_uploads(store.clone());
        sm.set_supports_vision(true);

        let png = STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==")
            .expect("valid base64 fixture");
        let att = store
            .store(Uuid::new_v4(), "x.png", &png[..])
            .await
            .expect("store the PNG");

        sm.add_user_message_with_attachments("explain".to_string(), vec![att]);

        let msg = sm.build_current_turn_message().expect("user msg exists");
        match msg {
            RigMessage::User { content } => {
                let parts: Vec<_> = content.iter().collect();
                assert_eq!(parts.len(), 2);
                let UserContent::Image(img) = &parts[0] else {
                    panic!("first part must be the image: {parts:?}")
                };
                let DocumentSourceKind::Base64(b64) = &img.data else {
                    panic!("image must be base64 of the stored file: {img:?}");
                };
                assert_eq!(STANDARD.decode(b64).expect("valid base64"), png);
                assert!(matches!(parts[1], UserContent::Text(_)));
            }
            _ => panic!("expected User message"),
        }
    }

    /// Regression: rig-core's OpenAI provider rejects base64 images that don't
    /// carry an `ImageDetail` (`"OpenAI image URI must have image detail"`).
    /// The turn builder MUST default to `ImageDetail::Auto` on every image
    /// part it emits.
    #[tokio::test]
    async fn turn_builder_defaults_image_detail_to_auto() {
        use base64::Engine;
        use base64::engine::general_purpose::STANDARD;
        use rig_core::completion::message::{ImageDetail, UserContent};

        let tmp = tempfile::tempdir().unwrap();
        let store = crate::attachments::UploadStore::new(
            tmp.path().to_path_buf(),
            crate::config::UploadsConfig::default(),
        );
        let png = STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==")
            .expect("valid base64 fixture");
        let att = store
            .store(Uuid::new_v4(), "cat.png", &png[..])
            .await
            .expect("store the PNG");

        let msg = ChatMessage::user_with_attachments("see".to_string(), vec![att]);
        let content = user_content_from_chat_message(&msg, true, &store);
        let UserContent::Image(img) = content.first_ref() else {
            panic!("first part must be the image: {content:?}");
        };
        assert_eq!(
            img.detail,
            Some(ImageDetail::Auto),
            "image parts must carry a detail at the wire boundary"
        );
    }

    #[test]
    fn build_current_turn_message_returns_text_only_when_no_attachments() {
        use rig_core::completion::message::{Message as RigMessage, UserContent};

        let sm = StateManager::new();
        sm.add_user_message("hello".to_string());

        let msg = sm.build_current_turn_message().expect("user msg exists");
        match msg {
            RigMessage::User { content } => {
                let parts: Vec<_> = content.iter().collect();
                assert_eq!(parts.len(), 1);
                assert!(matches!(parts[0], UserContent::Text(_)));
            }
            _ => panic!("expected User message"),
        }
    }

    #[test]
    fn build_current_turn_message_returns_none_when_no_user_messages() {
        let sm = StateManager::new();
        sm.add_system_message("startup banner".to_string());
        sm.add_assistant_message("hi, how can I help?".to_string());

        assert!(sm.build_current_turn_message().is_none());
    }

    /// `build_current_turn_message` skips compacted messages, so when the
    /// in-loop compaction handler rebuilds `current_turn` after `force_compact`,
    /// it correctly picks up the latest non-compacted user message.
    ///
    /// Pinned by `mid-compaction.md` § 5 test 4.
    #[test]
    fn build_current_turn_message_skips_compacted_users() {
        use crate::ui::app_state::ChatMessage;
        use rig_core::completion::message::{Message as RigMessage, UserContent};

        let sm = StateManager::new();

        // Insert messages directly so we can mark some as compacted without
        // running the full compaction pipeline.
        let mut old_user = ChatMessage::user("ancient turn".to_string());
        old_user.compacted = true;
        sm.update_chat(old_user);

        let summary = ChatMessage::summary("[summary of ancient turn]".to_string());
        sm.update_chat(summary);

        sm.add_user_message("recent turn".to_string());

        let msg = sm
            .build_current_turn_message()
            .expect("a non-compacted user must exist");
        match msg {
            RigMessage::User { content } => {
                let texts: Vec<String> = content
                    .iter()
                    .filter_map(|c| match c {
                        UserContent::Text(t) => Some(t.text.clone()),
                        _ => None,
                    })
                    .collect();
                assert!(
                    texts.iter().any(|t| t.contains("recent turn")),
                    "rebuilt turn must point at the latest *non-compacted* user, got {texts:?}"
                );
                assert!(
                    !texts.iter().any(|t| t.contains("ancient turn")),
                    "rebuilt turn must NOT include the compacted user, got {texts:?}"
                );
            }
            _ => panic!("expected User message"),
        }
    }

    /// `build_resumption_from_tail` returns the last non-compacted message
    /// (whatever its role) as the prompt, with everything before it as history.
    ///
    /// This is the load-bearing regression pin for the "crazy loop" bug: when
    /// compaction fires mid-action (after a ToolResult but before the next
    /// model response), the resumption prompt must be the ToolResult, not the
    /// stale User that `build_current_turn_message` always returns.
    #[test]
    fn build_resumption_from_tail_does_not_duplicate_user_prompt() {
        let sm = StateManager::new();

        // Simulate mid-action state: User → Agent → ToolCall → ToolResult
        // Compaction fires after the ToolResult. The resumption prompt
        // should be the ToolResult, and history should be [User, Agent, ToolCall].
        sm.add_user_message("list files".to_string());
        sm.add_assistant_message("I'll run ls for you".to_string());
        sm.add_tool_call(
            MessageSource::Human,
            None,
            "bash".to_string(),
            r#"{"command":"ls"}"#.to_string(),
            Some("call_1".to_string()),
        );
        sm.add_tool_result(
            MessageSource::Human,
            "bash".to_string(),
            r#"{"command":"ls"}"#.to_string(),
            "file1.txt\nfile2.txt".to_string(),
            Some("call_1".to_string()),
        );

        let (prompt, history) = sm
            .build_resumption_from_tail()
            .expect("non-empty conversation must produce resumption");

        // The prompt must be the ToolResult — NOT the User message.
        // If it's the User, the model sees a duplicate on the wire and
        // re-runs the same tool call, blowing context again → infinite loop.
        let prompt_text = extract_resumption_text(&prompt);
        assert!(
            prompt_text.contains("file1.txt") || prompt_text.contains("ls"),
            "prompt must be the ToolResult, got: {prompt_text}"
        );

        // History must contain the User message (it's part of conversation history).
        // The bug was that User appeared BOTH in history AND as the prompt (duplicate).
        // With the fix, User is ONLY in history, not as a separate prompt.
        let history_text = format!("{:?}", history);
        assert!(
            history_text.contains("list files"),
            "User must appear in history, got: {history_text}"
        );
    }

    /// Defensive boundary: empty state must return None, not panic.
    #[test]
    fn build_resumption_from_tail_returns_none_on_empty_state() {
        let sm = StateManager::new();
        assert!(
            sm.build_resumption_from_tail().is_none(),
            "empty state must return None"
        );
    }

    /// No-regression for fresh-turn compaction (compaction fires before any
    /// tool round-trip). In this case the last message IS a User, so both
    /// `build_resumption_from_tail` and `build_current_turn_message` should
    /// agree on the User.
    #[test]
    fn build_resumption_from_tail_handles_trailing_user() {
        let sm = StateManager::new();
        sm.add_user_message("a fresh turn".to_string());
        sm.add_assistant_message("hi".to_string());

        let (prompt, history) = sm
            .build_resumption_from_tail()
            .expect("non-empty conversation must produce resumption");

        // The prompt should be the Assistant message ("hi"), not the User.
        // History should be [User].
        let prompt_text = extract_resumption_text(&prompt);
        assert!(
            prompt_text.contains("hi"),
            "prompt must be the Assistant, got: {prompt_text}"
        );

        let history_text = format!("{:?}", history);
        assert!(
            history_text.contains("a fresh turn"),
            "history must contain the User message, got: {history_text}"
        );
    }

    /// The straddle case B3.3 exists to catch. A naive fix would sanitize
    /// `messages[..last_idx]` alone, which orphans the ToolCall whose
    /// ToolResult is the tail — `sanitize_tool_pairs` would then answer the
    /// call with a synthetic result and the real one would duplicate it, a
    /// guaranteed hard 400. Sanitizing the full live sequence (including the
    /// tail) before splitting keeps the pair intact.
    #[test]
    fn resumption_keeps_a_toolcall_result_pair_across_the_split() {
        use rig_core::completion::message::{AssistantContent, Message as RigMessage};

        let sm = StateManager::new();
        sm.add_user_message("read the file".to_string());
        sm.add_assistant_message("looking".to_string());
        sm.add_tool_call(
            MessageSource::Human,
            None,
            "bash".to_string(),
            "{}".to_string(),
            Some("c1".to_string()),
        );
        sm.add_tool_result(
            MessageSource::Human,
            "bash".to_string(),
            "{}".to_string(),
            "ok".to_string(),
            Some("c1".to_string()),
        );

        let (prompt, history) = sm
            .build_resumption_from_tail()
            .expect("non-empty conversation must produce resumption");

        let prompt_text = extract_resumption_text(&prompt);
        assert!(
            prompt_text.contains("ok"),
            "prompt must be the ToolResult tail, got: {prompt_text}"
        );

        let last = history
            .last()
            .expect("history must not be empty when a pair straddles the split");
        let tc_id = match last {
            RigMessage::Assistant { content, .. } => content.iter().find_map(|c| match c {
                AssistantContent::ToolCall(tc) => Some(tc.id.clone()),
                _ => None,
            }),
            _ => None,
        };
        assert_eq!(
            tc_id.as_deref(),
            Some("c1"),
            "the ToolCall matching the tail ToolResult must survive as history's \
             last entry, not be orphaned and dropped; history={history:?}"
        );
    }

    /// An orphan ToolCall (no matching ToolResult in the live sequence) is a
    /// guaranteed hard 400 on the wire, so it must be answered — not dropped.
    /// The resumption history carries the call immediately followed by the
    /// synthesized INTERRUPTED result (UNRECORDED_RESULT); silent deletion
    /// would lie to the model about a call whose side effects may have
    /// happened.
    #[test]
    fn resumption_closes_an_orphan_toolcall_with_interrupted_result() {
        use crate::tool_use_validator::UNRECORDED_RESULT;
        use rig_core::completion::message::{
            AssistantContent, Message as RigMessage, ToolResultContent, UserContent,
        };

        let sm = StateManager::new();
        sm.add_user_message("read the file".to_string());
        sm.add_assistant_message("looking".to_string());
        sm.add_tool_call(
            MessageSource::Human,
            None,
            "bash".to_string(),
            "{}".to_string(),
            Some("c1".to_string()),
        );
        // No matching tool_result — "c1" is orphaned. Another assistant
        // row follows so the ToolCall is not the live tail.
        sm.add_assistant_message("never got a result".to_string());

        let (_prompt, history) = sm
            .build_resumption_from_tail()
            .expect("non-empty conversation must produce resumption");

        let call_idx = history
            .iter()
            .position(|m| {
                matches!(m, RigMessage::Assistant { content, .. }
                if content.iter().any(|c| matches!(
                    c,
                    AssistantContent::ToolCall(tc) if tc.id == "c1"
                )))
            })
            .expect(
                "the orphan ToolCall c1 must survive into resumption history; history={history:?}",
            );

        let result = match history.get(call_idx + 1) {
            Some(RigMessage::User { content }) => content
                .iter()
                .find_map(|c| match c {
                    UserContent::ToolResult(tr) if tr.id == "c1" => Some(tr),
                    _ => None,
                })
                .expect(
                    "the orphan call must be immediately answered by a ToolResult with the same id; history={history:?}",
                ),
            other => panic!(
                "expected the User ToolResult after the orphan call, got {other:?}"
            ),
        };
        let text = result
            .content
            .iter()
            .find_map(|part| match part {
                ToolResultContent::Text(t) => Some(t.text.as_str()),
                _ => None,
            })
            .unwrap_or_default();
        assert!(
            text.contains(UNRECORDED_RESULT),
            "the synthetic answer must be UNRECORDED_RESULT, got: {text}"
        );
    }

    /// No-regression guard for the `last_idx == 0` → `head.is_empty()`
    /// guard-clause swap: a single-message transcript still has nothing to
    /// resume from and must return `None`.
    #[test]
    fn resumption_returns_none_for_a_single_message_transcript() {
        let sm = StateManager::new();
        sm.add_user_message("only message".to_string());

        assert!(
            sm.build_resumption_from_tail().is_none(),
            "a single-message transcript is a fresh turn, not a resumption"
        );
    }

    /// Extract text from a rig Message for test assertions.
    fn extract_resumption_text(msg: &rig_core::completion::message::Message) -> String {
        use rig_core::completion::message::{AssistantContent, ToolResultContent, UserContent};

        match msg {
            rig_core::completion::message::Message::User { content } => {
                // OneOrMany has first + rest fields, not enum variants.
                // Check for ToolResult content first (from build_resumption_from_tail).
                let first = content.first_ref();
                if let UserContent::ToolResult(tr) = first {
                    // ToolResult wraps ToolResultContent::Text
                    let first_content = tr.content.first_ref();
                    if let ToolResultContent::Text(t) = first_content {
                        return t.text.clone();
                    }
                }
                // Fall back to text content
                let mut texts = Vec::new();
                if let UserContent::Text(t) = first {
                    texts.push(t.text.clone());
                }
                for item in content.rest() {
                    if let UserContent::Text(t) = item {
                        texts.push(t.text.clone());
                    }
                }
                texts.join(" ")
            }
            rig_core::completion::message::Message::Assistant { content, .. } => {
                // OneOrMany has first + rest fields, not enum variants.
                let mut texts = Vec::new();
                if let AssistantContent::Text(t) = content.first_ref() {
                    texts.push(t.text.clone());
                }
                for item in content.rest() {
                    if let AssistantContent::Text(t) = item {
                        texts.push(t.text.clone());
                    }
                }
                texts.join(" ")
            }
            _ => String::new(),
        }
    }

    /// Regression: `/new` → first prompt → first LLM response used to hang
    /// because two paths grabbed `state` and `stats` in opposite orders:
    ///
    /// - `sync_to_conversation` (the persistence primitive
    ///   `flush_conversation`, used by `/save`, boundaries and compaction)
    ///   takes `state.read` → `current_conversation.lock` → `stats.lock`.
    /// - `sync_stats_to_ui` (called from `add_request` on the event-processor
    ///   task when `CompletionResponse` arrives) used to take `stats.lock` →
    ///   `state.write`.
    ///
    /// Cross those two on a multi-threaded runtime and `state.write` blocks
    /// behind the held `state.read`, while `stats.lock` blocks the
    /// reader-side path that's waiting for it — classic A→B vs B→A
    /// deadlock. The fix is to drop `stats.lock` before acquiring
    /// `state.write` in `sync_stats_to_ui`. This test reproduces the race
    /// by hammering both entry points from two threads at once. With the
    /// bug present it deadlocks; with the fix it completes in
    /// milliseconds.
    ///
    /// Implementation note: the watchdog must NOT touch any of the locks
    /// involved (state / stats / current_conversation). A lock-touching
    /// watchdog would itself block on the deadlock and never get to fire
    /// its panic. Progress is observed via two `AtomicU64` counters that
    /// the producers bump after each successful round-trip — if either
    /// counter stops advancing for the watchdog window, we declare a
    /// deadlock.
    #[test]
    fn add_request_and_flush_conversation_do_not_deadlock() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::thread;
        use std::time::{Duration, Instant};

        let sm = Arc::new(StateManager::new());
        // Seed a current conversation so the flush primitive actually walks
        // the state.read → current_conv.lock → stats.lock chain.
        sm.create_conversation(
            "deadlock-probe".to_string(),
            "test-prov".to_string(),
            "test-model".to_string(),
            String::new(),
        );
        // Seed at least one user/assistant message so sync_to_conversation
        // has something non-trivial to copy under the locks.
        sm.add_user_message("hello".to_string());

        let stop = Arc::new(AtomicBool::new(false));
        let count_a = Arc::new(AtomicU64::new(0));
        let count_b = Arc::new(AtomicU64::new(0));

        // Producer A: simulates the event-processor task calling
        // `add_request` for every completion response.
        let sm_a = sm.clone();
        let stop_a = stop.clone();
        let count_a_t = count_a.clone();
        let t_a = thread::spawn(move || {
            while !stop_a.load(Ordering::Relaxed) {
                sm_a.add_request(
                    &crate::ui::app_state::MessageSource::Human,
                    100,
                    50,
                    0.001,
                    sm_a.compaction_generation(),
                );
                count_a_t.fetch_add(1, Ordering::Relaxed);
            }
        });

        // Producer B: simulates a persistence caller (`save_conversation` /
        // a turn boundary) — `flush_conversation` → `sync_to_conversation`,
        // the inverted-order path.
        let sm_b = sm.clone();
        let stop_b = stop.clone();
        let count_b_t = count_b.clone();
        let t_b = thread::spawn(move || {
            while !stop_b.load(Ordering::Relaxed) {
                sm_b.save_conversation().ok();
                count_b_t.fetch_add(1, Ordering::Relaxed);
            }
        });

        // Watchdog thread: pure atomic polling, never touches any of the
        // locks held by the producers. If both counters stop advancing for
        // the watchdog window, kill the process — the test runner will
        // surface that as a failure rather than hanging the suite.
        //
        // We can't `panic!` from this thread to fail the test cleanly: a
        // panic here unwinds only the watchdog thread, the producers stay
        // stuck on the deadlock, and the main thread still hangs in `join`.
        // `std::process::exit(101)` is the standard "test failed" code,
        // matching what `panic!` would produce on the main thread.
        let stop_w = stop.clone();
        let count_a_w = count_a.clone();
        let count_b_w = count_b.clone();
        let _watchdog = thread::spawn(move || {
            let mut last_a = 0u64;
            let mut last_b = 0u64;
            let mut stuck_since: Option<Instant> = None;
            while !stop_w.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(50));
                let now_a = count_a_w.load(Ordering::Relaxed);
                let now_b = count_b_w.load(Ordering::Relaxed);
                if now_a == last_a && now_b == last_b {
                    let since = stuck_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= Duration::from_secs(2) {
                        // `process::abort` (SIGABRT) rather than `process::exit`
                        // because libtest's stdio capture has been observed to
                        // jam mid-test; abort dies regardless of stdio state and
                        // CI surfaces it as a clear failure.
                        eprintln!(
                            "deadlock detected: counters frozen at A={now_a}, B={now_b} for >2s"
                        );
                        std::process::abort();
                    }
                } else {
                    stuck_since = None;
                    last_a = now_a;
                    last_b = now_b;
                }
            }
        });

        // Run the workload for a fixed budget. With the fix in place both
        // producers happily make tens of thousands of iterations a second.
        thread::sleep(Duration::from_millis(500));
        stop.store(true, Ordering::Relaxed);
        t_a.join().expect("producer A must not panic");
        t_b.join().expect("producer B must not panic");

        // Sanity: both producers must have made forward progress. If either
        // counter is zero something else is wrong and we shouldn't pretend
        // the test exercised the race.
        assert!(
            count_a.load(Ordering::Relaxed) > 0,
            "producer A made no progress"
        );
        assert!(
            count_b.load(Ordering::Relaxed) > 0,
            "producer B made no progress"
        );
    }

    /// Regression for the `todo_list ↔ state` lock-order inversion (the
    /// second occurrence of the class the test above guards for `stats`).
    ///
    /// - `sync_to_conversation` (via the persistence primitive
    ///   `flush_conversation`) takes `state.read` and, still holding it,
    ///   reaches for `todo_list`.
    /// - `update_todo_status` (todo tool) used to take `todo_list` and, still
    ///   holding it, call `sync_todo_to_ui` → `state.write`.
    ///
    /// Crossed on a multi-threaded runtime, `state.write` blocks behind the
    /// held `state.read` while `todo_list` blocks the reader path waiting for
    /// it — the same A→B vs B→A deadlock. The fix makes `todo_list` a leaf:
    /// `sync_todo_to_ui` snapshots under `todo_list` and drops it before
    /// `state.write` (mirroring `sync_stats_to_ui`). With the bug present this
    /// deadlocks; with the fix it completes in milliseconds.
    ///
    /// Watchdog discipline matches the sibling test: pure `AtomicU64`
    /// polling, touching none of the involved locks, aborting on a frozen
    /// counter.
    #[test]
    fn update_todo_and_flush_conversation_do_not_deadlock() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::thread;
        use std::time::{Duration, Instant};

        let sm = Arc::new(StateManager::new());
        sm.create_conversation(
            "todo-deadlock-probe".to_string(),
            "test-prov".to_string(),
            "test-model".to_string(),
            String::new(),
        );
        sm.add_user_message("hello".to_string());
        // Seed a todo so update_todo_status actually mutates and syncs,
        // walking its full todo_list → state.write chain.
        sm.add_todos(vec!["task one".to_string()]);

        let stop = Arc::new(AtomicBool::new(false));
        let count_a = Arc::new(AtomicU64::new(0));
        let count_b = Arc::new(AtomicU64::new(0));

        // Producer A: persistence caller (state.read → … → todo_list).
        let sm_a = sm.clone();
        let stop_a = stop.clone();
        let count_a_t = count_a.clone();
        let t_a = thread::spawn(move || {
            while !stop_a.load(Ordering::Relaxed) {
                sm_a.save_conversation().ok();
                count_a_t.fetch_add(1, Ordering::Relaxed);
            }
        });

        // Producer B: todo tool mutating (todo_list → state.write via
        // sync_todo_to_ui) — the inverted-order path.
        let sm_b = sm.clone();
        let stop_b = stop.clone();
        let count_b_t = count_b.clone();
        let t_b = thread::spawn(move || {
            while !stop_b.load(Ordering::Relaxed) {
                sm_b.update_todo_status(1, TodoStatus::InProgress);
                sm_b.update_todo_status(1, TodoStatus::Pending);
                count_b_t.fetch_add(1, Ordering::Relaxed);
            }
        });

        let stop_w = stop.clone();
        let count_a_w = count_a.clone();
        let count_b_w = count_b.clone();
        let _watchdog = thread::spawn(move || {
            let mut last_a = 0u64;
            let mut last_b = 0u64;
            let mut stuck_since: Option<Instant> = None;
            while !stop_w.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(50));
                let now_a = count_a_w.load(Ordering::Relaxed);
                let now_b = count_b_w.load(Ordering::Relaxed);
                if now_a == last_a && now_b == last_b {
                    let since = stuck_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= Duration::from_secs(2) {
                        eprintln!(
                            "deadlock detected: counters frozen at A={now_a}, B={now_b} for >2s"
                        );
                        std::process::abort();
                    }
                } else {
                    stuck_since = None;
                    last_a = now_a;
                    last_b = now_b;
                }
            }
        });

        thread::sleep(Duration::from_millis(500));
        stop.store(true, Ordering::Relaxed);
        t_a.join().expect("producer A must not panic");
        t_b.join().expect("producer B must not panic");

        assert!(
            count_a.load(Ordering::Relaxed) > 0,
            "producer A made no progress"
        );
        assert!(
            count_b.load(Ordering::Relaxed) > 0,
            "producer B made no progress"
        );
    }

    // ── Pending-input counter ──────────────────────────────────────────────
    //
    // Drives the `⏳ N queued` status-bar hint introduced in
    // `make-flow-great-again.md`. The increment happens on enqueue (event
    // loop), the decrement on dequeue (agent loop), and `set_pending_input_count(0)`
    // is called by the event loop on /stop to zero the count immediately.
    // These are tiny but load-bearing — pin them.

    #[test]
    fn pending_input_starts_at_zero() {
        let sm = StateManager::new();
        assert_eq!(sm.get_state().pending_input_count, 0);
    }

    #[test]
    fn increment_pending_input_bumps_state_and_broadcasts() {
        let sm = StateManager::new();
        let mut rx = sm.subscribe();
        sm.increment_pending_input();
        assert_eq!(sm.get_state().pending_input_count, 1);
        // At least one broadcast landed (we don't assert exact count because
        // earlier mutators in this test may have queued a value too).
        assert!(rx.try_recv().is_ok(), "expected broadcast on increment");
    }

    #[test]
    fn decrement_pending_input_saturates_at_zero() {
        let sm = StateManager::new();
        sm.decrement_pending_input(); // underflow guard
        assert_eq!(sm.get_state().pending_input_count, 0);
        sm.increment_pending_input();
        sm.increment_pending_input();
        sm.decrement_pending_input();
        assert_eq!(sm.get_state().pending_input_count, 1);
    }

    #[test]
    fn set_pending_input_count_clears_to_zero() {
        let sm = StateManager::new();
        sm.increment_pending_input();
        sm.increment_pending_input();
        sm.increment_pending_input();
        assert_eq!(sm.get_state().pending_input_count, 3);
        sm.set_pending_input_count(0);
        assert_eq!(sm.get_state().pending_input_count, 0);
    }

    // ── Conversation title fixes (issue #40) ───────────────────────────────

    /// `/rename` must set the `title` field (not just `name`) so the change
    /// is visible in the `/conversations` listing, and must persist the change.
    #[test]
    fn rename_conversation_sets_title_and_persists() {
        use crate::storage::InMemoryStorage;

        let storage = Arc::new(InMemoryStorage::default());
        let sm = StateManager::new_arc_with_storage(storage.clone());

        sm.create_conversation(
            "Original Name".to_string(),
            "test-prov".to_string(),
            "test-model".to_string(),
            String::new(),
        );
        sm.add_user_message("hello".to_string());
        sm.add_assistant_message("hi".to_string());
        sm.save_conversation().expect("save conversation");

        let id = sm.get_current_conversation_id().unwrap();
        let before = storage.load(id).unwrap();
        let before_updated = before.updated_at;

        // Rename
        sm.rename_conversation("New Title".to_string()).unwrap();

        // Title field must be set (takes display precedence)
        let conv = sm.get_current_conversation().unwrap();
        assert_eq!(conv.title.as_deref(), Some("New Title"));

        // Must be persisted
        let after = storage.load(id).unwrap();
        assert_eq!(after.title.as_deref(), Some("New Title"));
        assert!(
            after.updated_at > before_updated,
            "updated_at must be bumped"
        );
    }

    /// `/rename` on a conversation that already has an auto-generated title
    /// must overwrite it so the user's explicit rename is always visible.
    #[test]
    fn rename_conversation_overwrites_existing_title() {
        use crate::storage::InMemoryStorage;

        let storage = Arc::new(InMemoryStorage::default());
        let sm = StateManager::new_arc_with_storage(storage.clone());

        sm.create_conversation(
            "Original".to_string(),
            "test-prov".to_string(),
            "test-model".to_string(),
            String::new(),
        );
        // Simulate an auto-generated title
        {
            let mut guard = sm.current_conversation.lock().unwrap();
            guard
                .as_mut()
                .unwrap()
                .set_definitive_title("Auto Title".to_string());
        }
        sm.save_conversation().expect("save conversation");

        let id = sm.get_current_conversation_id().unwrap();
        let before = storage.load(id).unwrap();
        assert_eq!(before.title.as_deref(), Some("Auto Title"));

        // User renames — must overwrite the auto title
        sm.rename_conversation("User Title".to_string()).unwrap();

        let after = storage.load(id).unwrap();
        assert_eq!(after.title.as_deref(), Some("User Title"));
    }

    /// `maybe_generate_title` must not short-circuit when the first turn
    /// involves tool calls (user + tool_call + tool_result + assistant = 4
    /// messages, not 2). The old `msg_count != 2` check broke this.
    ///
    /// This test verifies the short-circuit logic directly: with a title model
    /// present and no title yet, the method should proceed to spawn the async
    /// task even when msg_count > 2.
    #[tokio::test]
    async fn maybe_generate_title_does_not_short_circuit_on_tool_calls() {
        use crate::providers::create_mock_compaction_model;

        let sm = StateManager::new_arc();
        let (model, _mock) = create_mock_compaction_model();
        sm.init_title_model(Arc::new(model));

        sm.create_conversation(
            "Test".to_string(),
            "test-prov".to_string(),
            "test-model".to_string(),
            String::new(),
        );

        // Simulate a first turn with tool calls: 4 messages total
        sm.add_user_message("List files".to_string());
        sm.add_tool_call(
            MessageSource::Human,
            None,
            "bash".to_string(),
            r#"{"command":"ls"}"#.to_string(),
            Some("call_1".to_string()),
        );
        sm.add_tool_result(
            MessageSource::Human,
            "bash".to_string(),
            r#"{"command":"ls"}"#.to_string(),
            "file1.txt".to_string(),
            Some("call_1".to_string()),
        );
        sm.add_assistant_message("Here are the files.".to_string());

        // The conversation must still owe a definitive title: the first user
        // message only stamps the provisional (LLM-free) opening title.
        assert!(
            sm.get_current_conversation()
                .unwrap()
                .needs_definitive_title()
        );

        // With the old `msg_count != 2` check this would return immediately.
        // With the fix, it should proceed (spawn an async task) because:
        // - the conversation still needs a definitive title
        // - there's at least one user and one assistant message
        sm.maybe_generate_title();

        // Give the async task a moment to run.
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
    }

    /// `maybe_generate_title` must be a no-op when the conversation already
    /// has a definitive title, regardless of message count.
    #[test]
    fn maybe_generate_title_is_noop_when_title_is_definitive() {
        let sm = StateManager::new_arc();

        sm.create_conversation(
            "Test".to_string(),
            "test-prov".to_string(),
            "test-model".to_string(),
            String::new(),
        );
        sm.add_user_message("hello".to_string());
        sm.add_assistant_message("hi".to_string());

        // Pre-set a definitive title
        {
            let mut guard = sm.current_conversation.lock().unwrap();
            guard
                .as_mut()
                .unwrap()
                .set_definitive_title("Existing".to_string());
        }

        // Should short-circuit immediately without spawning a task
        sm.maybe_generate_title();

        // Title must remain unchanged
        assert_eq!(
            sm.get_current_conversation().unwrap().title.as_deref(),
            Some("Existing")
        );
    }

    // ── Two-phase conversation titling (provisional → definitive) ────────
    //
    // The opening user message stamps a local, LLM-free provisional title;
    // `maybe_generate_title` upgrades it exactly once (end of the first turn,
    // or the escape hatch on a later user message); `/rename` is terminal.
    // `apply_definitive_title` is the single synchronous write point the
    // spawned task funnels into.

    /// The opening user message stamps a provisional title derived from the
    /// text itself — no title model is registered, which proves the path is
    /// LLM-free — and the stamp is persisted.
    #[test]
    fn first_user_message_sets_provisional_title_and_persists() {
        use crate::storage::InMemoryStorage;

        let storage = Arc::new(InMemoryStorage::default());
        let sm = StateManager::new_arc_with_storage(storage.clone());

        // Deliberately NO `init_title_model` — the provisional path must
        // not need one.
        sm.create_conversation(
            "Original Name".to_string(),
            "test-prov".to_string(),
            "test-model".to_string(),
            String::new(),
        );
        sm.add_user_message("Fix the sudo bug in the bash tool".to_string());

        let conv = sm.get_current_conversation().unwrap();
        assert_eq!(
            conv.title.as_deref(),
            Some("Fix the sudo bug in the bash tool")
        );
        assert!(
            conv.title_provisional,
            "opening-message title must be provisional"
        );

        let id = sm.get_current_conversation_id().unwrap();
        assert_eq!(
            storage.load(id).unwrap().title.as_deref(),
            Some("Fix the sudo bug in the bash tool"),
            "provisional title must be persisted with the message"
        );
    }

    /// Stamping the provisional title must refresh the live `AppState`
    /// mirror so Views see the new name immediately.
    #[test]
    fn provisional_title_mirrors_into_app_state() {
        use crate::storage::InMemoryStorage;

        let storage = Arc::new(InMemoryStorage::default());
        let sm = StateManager::new_arc_with_storage(storage.clone());

        sm.create_conversation(
            "Original Name".to_string(),
            "test-prov".to_string(),
            "test-model".to_string(),
            String::new(),
        );
        sm.add_user_message("Fix the sudo bug in the bash tool".to_string());

        let state = sm.get_state();
        assert_eq!(
            state.conversation.as_ref().unwrap().name,
            "Fix the sudo bug in the bash tool",
            "AppState mirror must carry the provisional title"
        );
    }

    /// An image-only opening message has no text to derive a title from:
    /// the title stays `None` and the mirror keeps the creation name.
    #[test]
    fn image_only_first_message_keeps_title_none() {
        use crate::storage::InMemoryStorage;

        let storage = Arc::new(InMemoryStorage::default());
        let sm = StateManager::new_arc_with_storage(storage.clone());

        sm.create_conversation(
            "Original Name".to_string(),
            "test-prov".to_string(),
            "test-model".to_string(),
            String::new(),
        );
        sm.add_user_message_with_attachments(String::new(), vec![sample_attachment("cat.png")]);

        assert!(
            sm.get_current_conversation().unwrap().title.is_none(),
            "image-only opening must not stamp a provisional title"
        );
        let state = sm.get_state();
        assert_eq!(
            state.conversation.as_ref().unwrap().name,
            "Original Name",
            "no stamp ⇒ no mirror refresh; creation name stays"
        );
    }

    /// The provisional title belongs to the opening message: a second user
    /// message must not replace it.
    #[test]
    fn second_user_message_does_not_replace_provisional_title() {
        let sm = StateManager::new_arc();

        sm.create_conversation(
            "Test".to_string(),
            "test-prov".to_string(),
            "test-model".to_string(),
            String::new(),
        );
        sm.add_user_message("A".to_string());
        sm.add_user_message("B".to_string());

        let conv = sm.get_current_conversation().unwrap();
        assert_eq!(
            conv.title.as_deref(),
            Some("A"),
            "opening title must survive later messages"
        );
        assert!(
            conv.title_provisional,
            "later user messages must not clear provisional-ness"
        );
    }

    /// A conversation loaded from storage already has a transcript, so its
    /// next user message is NOT its opening: no provisional title is
    /// stamped — only the LLM path may title it.
    #[test]
    fn loaded_conversation_with_messages_gets_no_provisional_title() {
        use crate::storage::InMemoryStorage;

        let storage = Arc::new(InMemoryStorage::default());
        let sm = StateManager::new_arc_with_storage(storage.clone());

        let mut conv = Conversation::new(
            "Old Chat".to_string(),
            "test-prov".to_string(),
            "test-model".to_string(),
            String::new(),
        );
        conv.messages.push(crate::conversation::Message::user(
            "old question".to_string(),
        ));
        conv.messages.push(crate::conversation::Message::assistant(
            "old reply".to_string(),
        ));
        storage.save(&conv).unwrap();

        sm.load_conversation(conv.id).unwrap();
        sm.add_user_message("something new".to_string());

        assert!(
            sm.get_current_conversation().unwrap().title.is_none(),
            "a loaded transcript is not an opening message — title must stay None"
        );
    }

    /// Gate G: the opening message alone (1 user row, 0 assistant rows) must
    /// never trigger an LLM call — the provisional title stands until a
    /// reply lands or a second user message arrives.
    #[tokio::test]
    async fn maybe_generate_title_skips_the_opening_message() {
        use crate::providers::create_mock_compaction_model;

        let sm = StateManager::new_arc();
        let (model, mock) = create_mock_compaction_model();
        sm.init_title_model(Arc::new(model));

        sm.create_conversation(
            "Test".to_string(),
            "test-prov".to_string(),
            "test-model".to_string(),
            String::new(),
        );
        sm.add_user_message("hello".to_string());

        sm.maybe_generate_title();
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        let conv = sm.get_current_conversation().unwrap();
        assert_eq!(conv.title.as_deref(), Some("hello"));
        assert!(
            conv.title_provisional,
            "opening message must stay provisional"
        );
        assert_eq!(
            mock.request_count(),
            0,
            "opening message must not trigger an LLM call"
        );
    }

    /// Gate G (escape hatch): two user rows with no assistant reply yet are
    /// enough to fire — the interrupted conversation gets its definitive
    /// title from whatever exists.
    #[tokio::test]
    async fn maybe_generate_title_fires_on_second_user_message_without_assistant() {
        use crate::providers::create_mock_compaction_model;
        use crate::storage::InMemoryStorage;

        let storage = Arc::new(InMemoryStorage::default());
        let sm = StateManager::new_arc_with_storage(storage.clone());
        let (model, mock) = create_mock_compaction_model();
        mock.add_response(crate::mock::MockResponse::text("Two Open Questions"));
        sm.init_title_model(Arc::new(model));

        sm.create_conversation(
            "Test".to_string(),
            "test-prov".to_string(),
            "test-model".to_string(),
            String::new(),
        );
        sm.add_user_message("First question".to_string());
        sm.add_user_message("Second question".to_string());

        sm.maybe_generate_title();
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let conv = sm.get_current_conversation().unwrap();
        assert_eq!(conv.title.as_deref(), Some("Two Open Questions"));
        assert!(
            !conv.title_provisional,
            "LLM upgrade must clear provisional-ness"
        );
        let id = sm.get_current_conversation_id().unwrap();
        assert_eq!(
            storage.load(id).unwrap().title.as_deref(),
            Some("Two Open Questions"),
            "upgraded title must be persisted"
        );
    }

    /// The escape-hatch prompt is built from the transcript as it stands:
    /// with no assistant reply yet it carries the user rows and nothing else.
    #[tokio::test]
    async fn escape_hatch_prompt_contains_only_user_rows() {
        use crate::providers::create_mock_compaction_model;
        use crate::storage::InMemoryStorage;

        let storage = Arc::new(InMemoryStorage::default());
        let sm = StateManager::new_arc_with_storage(storage.clone());
        let (model, mock) = create_mock_compaction_model();
        mock.add_response(crate::mock::MockResponse::text("Two Open Questions"));
        sm.init_title_model(Arc::new(model));

        sm.create_conversation(
            "Test".to_string(),
            "test-prov".to_string(),
            "test-model".to_string(),
            String::new(),
        );
        sm.add_user_message("First question".to_string());
        sm.add_user_message("Second question".to_string());

        sm.maybe_generate_title();
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let requests = mock.get_recorded_requests();
        assert_eq!(
            requests.len(),
            1,
            "escape hatch must make exactly one LLM call"
        );

        // The prompt lands as a User message in the agent's chat_history.
        // Concatenate every text part of every User message so we can assert
        // on substring presence without depending on message-splitting.
        let prompt_text: String = requests[0]
            .chat_history
            .iter()
            .flat_map(|m| match m {
                rig_core::completion::message::Message::User { content } => {
                    let parts: Vec<String> = content
                        .iter()
                        .filter_map(|c| match c {
                            rig_core::completion::message::UserContent::Text(t) => {
                                Some(t.text.clone())
                            }
                            _ => None,
                        })
                        .collect();
                    parts
                }
                _ => Vec::new(),
            })
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            prompt_text.contains("user:"),
            "transcript must carry the user rows; got:\n{prompt_text}"
        );
        assert!(
            !prompt_text.contains("assistant:"),
            "user-only transcript must not carry assistant rows; got:\n{prompt_text}"
        );
    }

    /// End of the first successful turn: the provisional title is
    /// overwritten by the LLM's, persisted, and mirrored into AppState.
    #[tokio::test]
    async fn end_of_turn_upgrade_overwrites_provisional_title() {
        use crate::providers::create_mock_compaction_model;
        use crate::storage::InMemoryStorage;

        let storage = Arc::new(InMemoryStorage::default());
        let sm = StateManager::new_arc_with_storage(storage.clone());
        let (model, mock) = create_mock_compaction_model();
        mock.add_response(crate::mock::MockResponse::text("Sudo Bug Fix"));
        sm.init_title_model(Arc::new(model));

        sm.create_conversation(
            "Test".to_string(),
            "test-prov".to_string(),
            "test-model".to_string(),
            String::new(),
        );
        sm.add_user_message("Fix the sudo bug in the bash tool".to_string());
        sm.add_assistant_message("Fixed it.".to_string());

        sm.maybe_generate_title();
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let conv = sm.get_current_conversation().unwrap();
        assert_eq!(conv.title.as_deref(), Some("Sudo Bug Fix"));
        assert!(
            !conv.title_provisional,
            "end-of-turn upgrade must clear provisional-ness"
        );
        let id = sm.get_current_conversation_id().unwrap();
        assert_eq!(
            storage.load(id).unwrap().title.as_deref(),
            Some("Sudo Bug Fix"),
            "upgraded title must be persisted"
        );
        let state = sm.get_state();
        assert_eq!(
            state.conversation.as_ref().unwrap().name,
            "Sudo Bug Fix",
            "AppState mirror must carry the upgraded title"
        );
    }

    /// Race fix: the id is captured at gate time; if the slot has moved on
    /// to a different conversation by the time the title lands, the title
    /// is dropped — it must not land on the new conversation or in storage.
    #[test]
    fn apply_definitive_title_ignores_a_stale_conversation_id() {
        use crate::storage::InMemoryStorage;

        let storage = Arc::new(InMemoryStorage::default());
        let sm = StateManager::new_arc_with_storage(storage.clone());

        sm.create_conversation(
            "A".to_string(),
            "test-prov".to_string(),
            "test-model".to_string(),
            String::new(),
        );
        sm.add_user_message("first question".to_string());
        let id_a = sm.get_current_conversation_id().unwrap();

        // The slot moves on to a different conversation (e.g. `/new`).
        sm.create_conversation(
            "B".to_string(),
            "test-prov".to_string(),
            "test-model".to_string(),
            String::new(),
        );

        // A title task that captured A's id at gate time lands late.
        sm.apply_definitive_title(id_a, "Stale".to_string());

        assert!(
            sm.get_current_conversation().unwrap().title.is_none(),
            "stale id must not title the conversation now in the slot"
        );
        assert_eq!(
            storage.load(id_a).unwrap().title.as_deref(),
            Some("first question"),
            "stale id must not rewrite the old conversation"
        );
        for summary in sm.list_conversations().unwrap() {
            assert_ne!(
                summary.title.as_deref(),
                Some("Stale"),
                "'Stale' must not land anywhere in storage"
            );
        }
    }

    /// One-upgrade rule: the first definitive title wins; a second call
    /// (e.g. a duplicate spawn) must not overwrite it.
    #[test]
    fn apply_definitive_title_only_lands_once() {
        use crate::storage::InMemoryStorage;

        let storage = Arc::new(InMemoryStorage::default());
        let sm = StateManager::new_arc_with_storage(storage.clone());

        sm.create_conversation(
            "Test".to_string(),
            "test-prov".to_string(),
            "test-model".to_string(),
            String::new(),
        );
        sm.add_user_message("opening question".to_string());
        let id = sm.get_current_conversation_id().unwrap();

        sm.apply_definitive_title(id, "First Title".to_string());
        sm.apply_definitive_title(id, "Second Title".to_string());

        let conv = sm.get_current_conversation().unwrap();
        assert_eq!(
            conv.title.as_deref(),
            Some("First Title"),
            "first definitive title wins"
        );
        assert!(!conv.title_provisional);
        assert_eq!(
            storage.load(id).unwrap().title.as_deref(),
            Some("First Title"),
            "the loser must not be persisted"
        );
    }

    /// A landed title must agree in all three places: the live
    /// conversation, storage, and the AppState mirror.
    #[test]
    fn apply_definitive_title_persists_and_mirrors() {
        use crate::storage::InMemoryStorage;

        let storage = Arc::new(InMemoryStorage::default());
        let sm = StateManager::new_arc_with_storage(storage.clone());

        sm.create_conversation(
            "Original Name".to_string(),
            "test-prov".to_string(),
            "test-model".to_string(),
            String::new(),
        );
        sm.add_user_message("opening question".to_string());
        let id = sm.get_current_conversation_id().unwrap();

        sm.apply_definitive_title(id, "Definitive Title".to_string());

        let conv = sm.get_current_conversation().unwrap();
        assert_eq!(conv.title.as_deref(), Some("Definitive Title"));
        assert!(!conv.title_provisional);
        assert_eq!(
            storage.load(id).unwrap().title.as_deref(),
            Some("Definitive Title")
        );
        let state = sm.get_state();
        assert_eq!(
            state.conversation.as_ref().unwrap().name,
            "Definitive Title"
        );
    }

    /// `/rename` is terminal: it clears provisional-ness, so a later hatch
    /// call must not overwrite the user's name with an LLM title.
    #[tokio::test]
    async fn rename_clears_provisional_and_blocks_later_upgrade() {
        use crate::providers::create_mock_compaction_model;
        use crate::storage::InMemoryStorage;

        let storage = Arc::new(InMemoryStorage::default());
        let sm = StateManager::new_arc_with_storage(storage.clone());
        let (model, mock) = create_mock_compaction_model();
        sm.init_title_model(Arc::new(model));

        sm.create_conversation(
            "Test".to_string(),
            "test-prov".to_string(),
            "test-model".to_string(),
            String::new(),
        );
        sm.add_user_message("Fix the sudo bug".to_string());

        sm.rename_conversation("My Name".to_string()).unwrap();

        let conv = sm.get_current_conversation().unwrap();
        assert_eq!(conv.title.as_deref(), Some("My Name"));
        assert!(
            !conv.title_provisional,
            "rename must clear provisional-ness"
        );

        sm.maybe_generate_title();
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        let conv = sm.get_current_conversation().unwrap();
        assert_eq!(conv.title.as_deref(), Some("My Name"), "rename is terminal");
        assert!(!conv.title_provisional);
        assert_eq!(
            mock.request_count(),
            0,
            "renamed conversation must not trigger an LLM call"
        );
    }

    /// A rename must refresh the live `AppState` mirror so Views see the
    /// new name immediately.
    #[test]
    fn rename_conversation_mirrors_into_app_state() {
        use crate::storage::InMemoryStorage;

        let storage = Arc::new(InMemoryStorage::default());
        let sm = StateManager::new_arc_with_storage(storage.clone());

        sm.create_conversation(
            "Original Name".to_string(),
            "test-prov".to_string(),
            "test-model".to_string(),
            String::new(),
        );
        sm.add_user_message("Fix the sudo bug".to_string());

        sm.rename_conversation("My Name".to_string()).unwrap();

        let state = sm.get_state();
        assert_eq!(state.conversation.as_ref().unwrap().name, "My Name");
    }

    // ── Bash panel lifecycle (slice 2 of #11) ──────────────────────────

    #[test]
    fn bash_panel_starts_idle() {
        let sm = StateManager::new_arc();
        let snap = sm.get_state();
        assert!(snap.bash_panel.is_idle());
    }

    #[test]
    fn start_bash_panel_transitions_to_running() {
        let sm = StateManager::new_arc();
        sm.start_bash_panel("ls -la".to_string(), 4242);
        let snap = sm.get_state();
        match snap.bash_panel {
            BashPanelState::Running { command, pid, .. } => {
                assert_eq!(command, "ls -la");
                assert_eq!(pid, 4242);
            }
            other => panic!("expected Running, got {other:?}"),
        }
    }

    #[test]
    fn update_bash_panel_tail_replaces_lines() {
        let sm = StateManager::new_arc();
        sm.start_bash_panel("yes".to_string(), 1);
        sm.update_bash_panel_tail(vec!["a".into(), "b".into()]);
        sm.update_bash_panel_tail(vec!["x".into(), "y".into(), "z".into()]);
        let snap = sm.get_state();
        match snap.bash_panel {
            BashPanelState::Running { tail, .. } => {
                assert_eq!(tail, vec!["x", "y", "z"]);
            }
            _ => panic!("expected Running"),
        }
    }

    #[test]
    fn update_bash_panel_tail_is_noop_when_not_running() {
        // If we push tail bytes against an `Idle` (or `Finished`) panel,
        // nothing should happen — guard exists so a late reader-thread
        // debounce can't corrupt a `Finished` snapshot.
        let sm = StateManager::new_arc();
        sm.update_bash_panel_tail(vec!["leaked".into()]);
        assert!(sm.get_state().bash_panel.is_idle());
    }

    #[test]
    fn finish_bash_panel_transitions_running_to_finished() {
        let sm = StateManager::new_arc();
        sm.start_bash_panel("make".to_string(), 7);
        sm.finish_bash_panel(0, vec!["done".into()]);
        let snap = sm.get_state();
        match snap.bash_panel {
            BashPanelState::Finished {
                command,
                exit_code,
                tail,
                ..
            } => {
                assert_eq!(command, "make");
                assert_eq!(exit_code, 0);
                assert_eq!(tail, vec!["done"]);
            }
            other => panic!("expected Finished, got {other:?}"),
        }
    }

    #[test]
    fn finish_bash_panel_without_running_is_noop() {
        let sm = StateManager::new_arc();
        sm.finish_bash_panel(0, vec!["ghost".into()]);
        assert!(sm.get_state().bash_panel.is_idle());
    }

    #[test]
    fn reset_bash_panel_restores_idle_and_auto() {
        // Replaces the pre-v2 `clear_bash_panel_resets_to_idle` —
        // the new name covers state AND visibility, so the test
        // does too.
        let sm = StateManager::new_arc();
        sm.start_bash_panel("sleep 1".to_string(), 9);
        sm.finish_bash_panel(0, vec![]);
        sm.toggle_bash_panel_visibility(); // ClosedByUser
        assert!(!sm.get_state().bash_panel.is_idle());
        assert!(!matches!(
            sm.get_state().bash_panel_visibility,
            BashPanelVisibility::Auto
        ));
        sm.reset_bash_panel();
        let snap = sm.get_state();
        assert!(snap.bash_panel.is_idle());
        assert!(matches!(
            snap.bash_panel_visibility,
            BashPanelVisibility::Auto
        ));
    }

    #[test]
    fn reset_bash_panel_is_idempotent_when_already_default() {
        let sm = StateManager::new_arc();
        sm.reset_bash_panel();
        sm.reset_bash_panel();
        let snap = sm.get_state();
        assert!(snap.bash_panel.is_idle());
        assert!(matches!(
            snap.bash_panel_visibility,
            BashPanelVisibility::Auto
        ));
    }

    // ── Foreground bash panel visibility (bash-panel-as-real-panel.md) ───

    #[test]
    fn bash_panel_visibility_starts_auto() {
        // Fresh state — nobody has pressed Ctrl+B yet.
        let sm = StateManager::new_arc();
        let snap = sm.get_state();
        assert!(matches!(
            snap.bash_panel_visibility,
            BashPanelVisibility::Auto
        ));
    }

    #[test]
    fn toggle_bash_panel_visibility_on_idle_opens_then_closes() {
        // The "open it anytime, like the tasks panel" contract:
        // Ctrl+B on Idle ⇒ OpenedByUser (renders empty frame).
        // Second Ctrl+B ⇒ ClosedByUser (collapses again).
        let sm = StateManager::new_arc();
        assert!(sm.get_state().bash_panel.is_idle());
        sm.toggle_bash_panel_visibility();
        assert!(matches!(
            sm.get_state().bash_panel_visibility,
            BashPanelVisibility::OpenedByUser
        ));
        sm.toggle_bash_panel_visibility();
        assert!(matches!(
            sm.get_state().bash_panel_visibility,
            BashPanelVisibility::ClosedByUser
        ));
    }

    #[test]
    fn toggle_bash_panel_visibility_on_running_closes_first() {
        // Auto + Running ⇒ effectively visible. First Ctrl+B should
        // close (set ClosedByUser), not open. Pins the
        // toggle-based-on-effective-visibility rule.
        let sm = StateManager::new_arc();
        sm.start_bash_panel("sleep 5".to_string(), 42);
        // start_bash_panel resets visibility to Auto (producer write).
        assert!(matches!(
            sm.get_state().bash_panel_visibility,
            BashPanelVisibility::Auto
        ));
        sm.toggle_bash_panel_visibility();
        assert!(matches!(
            sm.get_state().bash_panel_visibility,
            BashPanelVisibility::ClosedByUser
        ));
    }

    #[test]
    fn user_close_survives_new_user_message() {
        // The cardinal reversal pin: PR #67 cleared the hide on every
        // user message. The user-reported bug was "sending a message
        // re-opens it." Spec is now "Ctrl+B is the only user gesture
        // that flips it." Typing a follow-up does NOT re-open.
        let sm = StateManager::new_arc();
        sm.start_bash_panel("yes".to_string(), 7);
        sm.toggle_bash_panel_visibility(); // ClosedByUser
        sm.add_user_message("anything".to_string());
        assert!(
            matches!(
                sm.get_state().bash_panel_visibility,
                BashPanelVisibility::ClosedByUser
            ),
            "new user message must NOT reset the close override (the user-reported bug)"
        );
    }

    #[test]
    fn user_close_survives_user_message_with_attachments() {
        // Vision turns are also user prompts — they must NOT reset
        // visibility either. Sibling pin to user_close_survives_new_user_message.
        let sm = StateManager::new_arc();
        sm.start_bash_panel("yes".to_string(), 7);
        sm.toggle_bash_panel_visibility(); // ClosedByUser
        sm.add_user_message_with_attachments("look".to_string(), Vec::new());
        assert!(matches!(
            sm.get_state().bash_panel_visibility,
            BashPanelVisibility::ClosedByUser
        ));
    }

    #[test]
    fn user_close_survives_bg_synthetic_turn() {
        // Bg synthetic turns are agent-side input, not the user
        // taking an action — must not reset visibility. Corollary
        // of the same "only user gestures flip it" rule.
        let sm = StateManager::new_arc();
        sm.toggle_bash_panel_visibility(); // OpenedByUser (on Idle)
        sm.toggle_bash_panel_visibility(); // ClosedByUser
        sm.add_user_message_from_background("[bg output]".to_string(), vec![1]);
        assert!(matches!(
            sm.get_state().bash_panel_visibility,
            BashPanelVisibility::ClosedByUser
        ));
    }

    #[test]
    fn producer_clears_user_close_on_new_bash() {
        // The other half of the contract: a new bash invocation
        // re-opens the panel. User intent "I dismissed the previous
        // output" does NOT extend to "and I want all future bash
        // invisible." See start_bash_panel doc-comment.
        let sm = StateManager::new_arc();
        sm.start_bash_panel("first".to_string(), 1);
        sm.toggle_bash_panel_visibility(); // ClosedByUser
        // Agent calls bash again — Idle could be elided, but the
        // producer would always be called by BashTool::call.
        sm.start_bash_panel("second".to_string(), 2);
        assert!(
            matches!(
                sm.get_state().bash_panel_visibility,
                BashPanelVisibility::Auto
            ),
            "new bash invocation must clear ClosedByUser back to Auto (so its output is visible)"
        );
    }

    // ── Foreground bash stdin sidecar (slice 4) ──────────────────────────

    #[test]
    fn try_forward_bash_stdin_returns_err_when_no_active_tx() {
        let sm = StateManager::new_arc();
        assert!(!sm.has_active_bash_stdin());
        let res = sm.try_forward_bash_stdin("hello".to_string());
        assert_eq!(res, Err(StdinNotActive));
    }

    #[test]
    fn try_forward_bash_stdin_returns_ok_when_tx_set_and_delivers() {
        let sm = StateManager::new_arc();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        sm.set_bash_stdin_tx(tx);
        assert!(sm.has_active_bash_stdin());

        let res = sm.try_forward_bash_stdin("password\n".to_string());
        assert!(res.is_ok());

        // The line lands on the receiver as-is — the tool is the one
        // that decides whether to append a newline (write_stdin appends the Enter).
        let got = rx.try_recv().expect("line should be queued");
        assert_eq!(got, "password\n");
    }

    #[test]
    fn clear_bash_stdin_tx_idempotent_on_unset() {
        let sm = StateManager::new_arc();
        // Empty → empty: no panic, slot stays empty.
        sm.clear_bash_stdin_tx();
        sm.clear_bash_stdin_tx();
        assert!(!sm.has_active_bash_stdin());

        // Set → clear → clear: still no panic, slot stays empty.
        let (tx, _rx) = mpsc::unbounded_channel::<String>();
        sm.set_bash_stdin_tx(tx);
        assert!(sm.has_active_bash_stdin());
        sm.clear_bash_stdin_tx();
        sm.clear_bash_stdin_tx();
        assert!(!sm.has_active_bash_stdin());
    }

    #[test]
    fn try_forward_bash_stdin_returns_err_after_receiver_dropped() {
        // Models the "Running → Finished" race: tool dropped the rx
        // (via clear_bash_stdin_tx) but the UI still holds a stale view
        // through the slot. We replicate by dropping rx ourselves while
        // the slot still has the tx, then sending. send() should fail
        // and we should report StdinNotActive (the user-facing meaning
        // is identical to slot=None: "nothing's reading").
        let sm = StateManager::new_arc();
        let (tx, rx) = mpsc::unbounded_channel::<String>();
        sm.set_bash_stdin_tx(tx);
        drop(rx);
        let res = sm.try_forward_bash_stdin("hi".to_string());
        assert_eq!(res, Err(StdinNotActive));
    }

    // ── Compaction × sub-agent lane (RED for tickets/compaction-subagent-lane) ─
    //
    // These tests pin the bug described in `tickets/compaction-subagent-lane.md`:
    // a sub-agent's internal turns (sourced `MessageSource::SubAgent { role }`)
    // must never count toward or feed into the orchestrator's compaction, and
    // the compaction summary must never splice into a rescued tool-call pair.

    /// Spec § 8.1 — `uncompacted_count_excludes_sub_agent_lane`.
    ///
    /// `uncompacted_message_count` is the count consumed by
    /// `ContextManager::needs_compaction` (the gate) and the
    /// `live.len() <= keep_recent` early-out in `compact()`. It must
    /// reflect only the orchestrator's live context — sub-agent rows
    /// live in the transcript (display + persistence) but never the
    /// orchestrator's wire context.
    #[test]
    fn uncompacted_count_excludes_sub_agent_lane() {
        let sm = StateManager::new();

        // 3 orchestrator-lane rows.
        sm.add_user_message("orch u".to_string());
        sm.add_assistant_message("orch a".to_string());
        sm.add_tool_call(
            crate::ui::app_state::MessageSource::Human,
            None,
            "bash".to_string(),
            "{}".to_string(),
            Some("orch-tc-1".to_string()),
        );

        // 20 sub-agent-lane rows: mix of tool_call/tool_result/agent rows.
        let sub = crate::ui::app_state::MessageSource::SubAgent {
            role: "junior".to_string(),
        };
        for i in 0..10 {
            sm.add_tool_call(
                sub.clone(),
                None,
                "bash".to_string(),
                format!("{{\"i\":{i}}}"),
                Some(format!("sub-tc-{i}")),
            );
            sm.add_tool_result(
                sub.clone(),
                "bash".to_string(),
                format!("{{\"i\":{i}}}"),
                format!("out-{i}"),
                Some(format!("sub-tc-{i}")),
            );
        }

        // Sanity: 23 rows total — confirms the lane-blind filter sees them all.
        let total = sm.get_state().chat.messages.len();
        assert_eq!(
            total, 23,
            "sanity: should have 3 orchestrator + 20 sub-agent rows"
        );

        // The pin: only the 3 orchestrator-lane rows count.
        assert_eq!(
            sm.uncompacted_message_count(),
            3,
            "uncompacted_message_count must exclude the 20 sub-agent rows; got {} (bug: counts all lanes)",
            sm.uncompacted_message_count(),
        );
    }

    /// Spec § 8.3 — `apply_compaction_never_wedges_summary_between_a_rescued_pair`.
    ///
    /// Models the bf7d62d3 repro conversation: an orchestrator `delegate`
    /// ToolCall followed (non-adjacently) by many sub-agent rows and then
    /// the orchestrator `delegate` ToolResult. After compaction, the
    /// rescued ToolCall and its ToolResult must remain adjacent on the
    /// wire — never separated by the inserted summary, or Anthropic
    /// rejects the turn ("tool_use without tool_result immediately
    /// after").
    ///
    /// Deviation from the spec (§8.3 says `keep_recent: 2`): we use
    /// `keep_recent: 3`. With `keep_recent: 2` and the existing
    /// `snap_boundary_past_tool_results` helper (still present today —
    /// §2.3 of the design deletes it in T3), the boundary snaps past the
    /// ToolResult and *the entire pair is dropped*, which masks the
    /// wedged-summary failure mode. With `keep_recent: 3`, the boundary
    /// lands on a sub-agent row (not a ToolResult), the snap does not
    /// apply, the ToolCall is rescued, and today's bug manifests as
    /// "Summary lands between the rescued ToolCall and its ToolResult" —
    /// the literal RED the spec describes.
    #[tokio::test]
    async fn apply_compaction_never_wedges_summary_between_a_rescued_pair() {
        use rig_core::completion::message::{AssistantContent, Message as RigMessage, UserContent};

        // Build a SM with a real compaction model so `force_compact` does work.
        let sm = StateManager::new_arc();
        let cfg = crate::config::ContextConfig {
            threshold: 0.5,
            keep_recent: 3, // see deviation note in the doc-comment above
            enabled: true,
            compaction_model: None,
        };
        let (model, mock) = crate::providers::create_mock_compaction_model();
        mock.add_response(crate::mock::MockResponse::text("SUMMARY"));
        let cm = crate::context_manager::ContextManager::new(
            cfg,
            1_000,
            Some(std::sync::Arc::new(model)),
        );
        sm.init_context_manager(cm);

        // Arrange the bf7d62d3-shaped transcript:
        //   User m1, Agent, User m2, Agent,
        //   ToolCall(delegate, c1) [orchestrator],
        //   12 SubAgent{junior} rows,
        //   ToolResult(delegate, c1) [orchestrator],
        //   Agent("done")
        sm.add_user_message("m1".to_string());
        sm.add_assistant_message("a1".to_string());
        sm.add_user_message("m2".to_string());
        sm.add_assistant_message("a2".to_string());
        sm.add_tool_call(
            crate::ui::app_state::MessageSource::Human,
            None,
            "delegate".to_string(),
            r#"{"role":"researcher","task":"survey"}"#.to_string(),
            Some("c1".to_string()),
        );
        let sub = crate::ui::app_state::MessageSource::SubAgent {
            role: "junior".to_string(),
        };
        // 11 sub-agent rows ending with an Agent message so the compaction
        // boundary lands on the Agent (not a ToolResult) — without that,
        // `snap_boundary_past_tool_results` (still present today, deleted
        // by §2.3 of the design) silently drops the rescued pair and
        // masks the wedged-summary failure mode we want to pin.
        for i in 0..5 {
            sm.add_tool_call(
                sub.clone(),
                None,
                "bash".to_string(),
                format!("{{\"i\":{i}}}"),
                Some(format!("sub-c-{i}")),
            );
            sm.add_tool_result(
                sub.clone(),
                "bash".to_string(),
                format!("{{\"i\":{i}}}"),
                format!("sub-out-{i}"),
                Some(format!("sub-c-{i}")),
            );
        }
        sm.add_assistant_message_sourced(sub.clone(), "sub-agent done thinking".to_string());
        sm.add_tool_result(
            crate::ui::app_state::MessageSource::Human,
            "delegate".to_string(),
            r#"{"role":"researcher","task":"survey"}"#.to_string(),
            "DELEGATE_RESULT".to_string(),
            Some("c1".to_string()),
        );
        sm.add_assistant_message("done".to_string());

        // Act
        let result = sm.force_compact().await;
        assert!(
            result.is_some(),
            "force_compact must produce a result with mock summarizer queued"
        );

        // Assert on the orchestrator wire.
        let wire = sm.get_agent_history();

        // 1. The Summary User-text appears BEFORE the delegate ToolCall.
        let delegate_tc_pos = wire
            .iter()
            .position(|m| {
                matches!(m, RigMessage::Assistant { content, .. }
                if content.iter().any(|c| matches!(c, AssistantContent::ToolCall(tc)
                    if tc.id == "c1")))
            })
            .expect("delegate ToolCall(c1) must be on the wire");
        let summary_pos = wire
            .iter()
            .position(|m| {
                matches!(m, RigMessage::User { content }
                if content.iter().any(|c| matches!(c, UserContent::Text(t)
                    if t.text.contains("[Conversation summary]"))))
            })
            .expect("summary User-text must be on the wire (compaction happened)");
        assert!(
            summary_pos < delegate_tc_pos,
            "Summary (pos={summary_pos}) must precede the rescued delegate ToolCall (pos={delegate_tc_pos}); \
             current wire order wedges the pair — Anthropic would reject"
        );

        // 2. Pair adjacency: every Assistant(ToolCall X) is immediately
        //    followed by a User(ToolResult X) with matching call_id.
        for (i, m) in wire.iter().enumerate() {
            if let RigMessage::Assistant { content, .. } = m
                && let Some(AssistantContent::ToolCall(tc)) = content.iter().next()
            {
                let call_id = tc.id.clone();
                let next = wire
                    .get(i + 1)
                    .unwrap_or_else(|| panic!("ToolCall {call_id:?} is the last wire element — no matching ToolResult follows"));
                match next {
                    RigMessage::User { content } => {
                        let found = content.iter().any(|c| match c {
                            UserContent::ToolResult(tr) => tr.id == call_id,
                            _ => false,
                        });
                        assert!(
                            found,
                            "ToolCall {call_id:?} must be immediately followed by ToolResult {call_id:?}; got {next:?}"
                        );
                    }
                    other => panic!(
                        "ToolCall {call_id:?} must be immediately followed by a User ToolResult; got {other:?}"
                    ),
                }
            }
        }

        // 3. No wire element contains any sub-agent marker.
        for (i, m) in wire.iter().enumerate() {
            let leaked = match m {
                RigMessage::Assistant { content, .. } => content.iter().any(|c| match c {
                    AssistantContent::Text(t) => {
                        t.text.contains("sub-out-")
                            || t.text.contains("sub-c-")
                            || t.text.contains("sub-agent done")
                    }
                    AssistantContent::ToolCall(tc) => tc.id.starts_with("sub-c-"),
                    _ => false,
                }),
                RigMessage::User { content } => content.iter().any(|c| match c {
                    UserContent::Text(t) => {
                        t.text.contains("sub-out-")
                            || t.text.contains("sub-c-")
                            || t.text.contains("sub-agent done")
                    }
                    UserContent::ToolResult(tr) => tr.id.starts_with("sub-c-"),
                    _ => false,
                }),
                RigMessage::System { .. } => false,
            };
            assert!(
                !leaked,
                "sub-agent content leaked into the orchestrator wire at index {i}: {m:?}"
            );
        }
    }

    /// Spec § 8.4 — `sub_agent_request_does_not_move_the_compaction_gate`.
    ///
    /// The compaction gate reads the orchestrator-lane's last request, not
    /// the session-wide last request. A sub-agent's 900-token request must
    /// NOT trigger the orchestrator's 500-token gate. Companion assertion:
    /// the status-bar reading (session-wide last) still shows the sub-agent
    /// request — the fix must not hide it.
    ///
    /// Note: this test does not exercise `last_orchestrator_input_tokens()`
    /// directly (it lands with task T4). It exercises the public
    /// `StateManager::needs_compaction()` gate plus the public
    /// `SessionStats::last_input_tokens()` display value — both exist today.
    #[test]
    fn sub_agent_request_does_not_move_the_compaction_gate() {
        use crate::config::ContextConfig;
        use crate::context_manager::ContextManager;

        let sm = StateManager::new_arc();
        // 500-token threshold; no compaction model needed for this assertion.
        let cfg = ContextConfig {
            threshold: 0.5,
            keep_recent: 5, // default
            enabled: true,
            compaction_model: None,
        };
        sm.init_context_manager(ContextManager::new(cfg, 1_000, None));

        // 6 orchestrator-lane rows so uncompacted_count (6) > keep_recent (5)
        // — only then does `needs_compaction` reach the token branch.
        for i in 0..3 {
            sm.add_user_message(format!("u{i}"));
            sm.add_assistant_message(format!("a{i}"));
        }

        // Orchestrator's last request: 100 tokens — well below the 500-token gate.
        sm.add_request(
            &crate::ui::app_state::MessageSource::Human,
            100,
            10,
            0.0,
            sm.compaction_generation(),
        );

        // A sub-agent then makes a 900-token request. Today this overwrites
        // `last_input_tokens` → 900 → `needs_compaction()` reads true.
        sm.add_request(
            &crate::ui::app_state::MessageSource::SubAgent {
                role: "junior".to_string(),
            },
            900,
            10,
            0.0,
            sm.compaction_generation(),
        );

        // The pin: a sub-agent's 900-token request must NOT trip the
        // orchestrator's 500-token gate. The orchestrator's last request was
        // only 100 tokens.
        assert!(
            !sm.needs_compaction(),
            "sub-agent's 900-token request must not trip the orchestrator's 500-token gate \
             (RED: today the gate is session-wide and reads true)"
        );

        // Companion: the status-bar reading is the session-wide last value
        // and must be UNCHANGED by the fix (still Some(900)).
        assert_eq!(
            sm.get_stats().last_input_tokens(),
            Some(900),
            "the session-wide last-input reading (status bar) must still show 900 — \
             the fix must not hide the sub-agent's request from the UI"
        );
    }
    // ── 0.24 cutover: selection state (catalog / selection / pin) ──────────
    //
    // These pin the cutover: the per-conversation selection state lives on
    // `Conversation.{agent,profile}` (persisted) and is mirrored into `AppState.selection` for the live UI.
    // The old nullable-string pair (`selected_pipeline` + `active_profile`)
    // is replaced by one concrete `Selection { profile, agent }` — a
    // selection is always a pair, never "cleared" to `None`.

    /// `set_selection(sel)` mirrors the choice into the current
    /// conversation's persisted fields AND into `AppState.selection`. The
    /// `Selection` is the single source of truth for both surfaces.
    #[test]
    fn set_selection_writes_conversation_and_app_state() {
        use crate::config::resolve::Selection;

        let sel = Selection {
            profile: "dev".to_string(),
            agent: "team".to_string(),
            ..Default::default()
        };
        let sm = StateManager::new();
        // Seed a current conversation — the persisted mirror requires it.
        sm.create_conversation(
            "select".into(),
            "test-prov".into(),
            "test-model".into(),
            String::new(),
        );

        // Default = no selection.
        assert_eq!(sm.get_state().selection, Selection::default());

        // Set — both surfaces must reflect.
        sm.set_selection(sel.clone());
        assert_eq!(sm.get_state().selection, sel);
        assert_eq!(
            sm.get_current_conversation()
                .expect("current conversation")
                .agent
                .as_deref(),
            Some("team"),
            "the conversation's persisted `agent` field must mirror the selection"
        );
        assert_eq!(
            sm.get_current_conversation()
                .expect("current conversation")
                .profile
                .as_deref(),
            Some("dev"),
            "the conversation's persisted `profile` field must mirror the profile"
        );

        // Replace — the new pair overwrites both surfaces wholesale.
        let sel2 = Selection {
            profile: "default".to_string(),
            agent: "main".to_string(),
            ..Default::default()
        };
        sm.set_selection(sel2.clone());
        assert_eq!(sm.get_state().selection, sel2);
        assert_eq!(
            sm.get_current_conversation()
                .expect("current conversation")
                .agent
                .as_deref(),
            Some("main")
        );
        assert_eq!(
            sm.get_current_conversation()
                .expect("current conversation")
                .profile
                .as_deref(),
            Some("default")
        );
    }

    /// `selection()` reads through `AppState.selection` — it's the getter
    /// half of the seam `set_selection` writes. Pinning it as a separate
    /// test catches an implementer who wires the setter to one source and
    /// the getter to another.
    #[test]
    fn selection_getter_reads_app_state() {
        use crate::config::resolve::Selection;

        let sm = StateManager::new();
        assert_eq!(sm.selection(), Selection::default());
        sm.set_selection(Selection {
            profile: "dev".to_string(),
            agent: "team".to_string(),
            ..Default::default()
        });
        assert_eq!(
            sm.selection(),
            Selection {
                profile: "dev".to_string(),
                agent: "team".to_string(),
                ..Default::default()
            }
        );
    }

    /// Resuming a conversation with a saved selection stamps it into
    /// `AppState.selection` so the rebuilt agent boots on its bound.
    #[test]
    fn load_conversation_restores_selection() {
        use crate::config::resolve::Selection;
        use crate::conversation::Conversation;
        use crate::storage::InMemoryStorage;
        let storage = Arc::new(InMemoryStorage::default());
        let sm = StateManager::new_arc_with_storage(storage.clone());

        let mut conv =
            Conversation::new("bound".into(), "prov".into(), "model".into(), String::new());
        conv.agent = Some("team".into());
        conv.profile = Some("dev".into());
        let id = conv.id;
        storage.save(&conv).unwrap();

        // Session default is no selection; loading the bound conversation
        // restores the pair.
        assert_eq!(sm.selection(), Selection::default());
        sm.load_conversation(id).unwrap();
        assert_eq!(
            sm.selection(),
            Selection {
                profile: "dev".to_string(),
                agent: "team".to_string(),
                ..Default::default()
            }
        );
        assert_eq!(
            sm.get_state().selection,
            Selection {
                profile: "dev".to_string(),
                agent: "team".to_string(),
                ..Default::default()
            }
        );
    }

    /// `peek_conversation_selection(id)` returns the saved selection
    /// WITHOUT loading the conversation into the current slot — the same
    /// pre-flight pattern as `peek_conversation_wire_id`. Used by
    /// `create_session` on the resume path so the agent can be built on
    /// the right bound before the conversation is loaded.
    #[test]
    fn peek_conversation_selection_returns_saved_pair() {
        use crate::config::resolve::Selection;
        use crate::conversation::Conversation;
        use crate::storage::InMemoryStorage;
        let storage = Arc::new(InMemoryStorage::default());
        let sm = StateManager::new_arc_with_storage(storage.clone());

        let mut conv = Conversation::new(
            "peek-target".into(),
            "prov".into(),
            "model".into(),
            String::new(),
        );
        conv.agent = Some("team".into());
        conv.profile = Some("dev".into());
        let id = conv.id;
        storage.save(&conv).unwrap();

        let peeked = sm
            .peek_conversation_selection(id)
            .expect("peek must succeed when storage is configured");
        assert_eq!(
            peeked,
            Some(Selection {
                profile: "dev".to_string(),
                agent: "team".to_string(),
                ..Default::default()
            })
        );

        // Peek must NOT mutate current_conversation — the session can
        // still load a *different* conversation after peeking.
        assert!(
            !sm.has_current_conversation(),
            "peek must not touch the slot"
        );
    }

    /// A legacy conversation (one written before the selection fields
    /// existed) has no `pipeline`/`profile` keys. The selection resumes as
    /// the default `Selection` — there is NO legacy-mapping code path.
    /// Pin: a loaded legacy conversation has `selection() == default`, and
    /// `peek_conversation_selection` returns `None`.
    #[test]
    fn legacy_conversation_without_selection_fields_defaults() {
        use crate::config::resolve::Selection;
        use crate::conversation::Conversation;
        use crate::storage::InMemoryStorage;
        let storage = Arc::new(InMemoryStorage::default());
        let sm = StateManager::new_arc_with_storage(storage.clone());

        // JSON-shape legacy: neither `pipeline` nor `profile` keys.
        let legacy_json = r#"{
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
        let parsed: Conversation = serde_json::from_str(legacy_json)
            .expect("legacy JSON must parse (unknown keys are dropped)");
        let id = parsed.id;
        storage.save(&parsed).unwrap();

        sm.load_conversation(id).unwrap();

        assert_eq!(
            sm.selection(),
            Selection::default(),
            "a legacy conversation resumes with the default selection; \
             no legacy-mapping code path"
        );
        assert_eq!(
            sm.peek_conversation_selection(id).unwrap(),
            None,
            "peek must report None for a legacy conversation"
        );
    }

    /// Lock-order sibling of
    /// `add_request_and_flush_conversation_do_not_deadlock`. The new
    /// pipeline API touches `state` and `current_conversation` from
    /// `set_selection` (writes to both) — if any future caller
    /// holds both guards simultaneously the same A→B vs B→A deadlock
    /// class appears. This test hammers create + select + persist from
    /// two threads and demands forward progress. With the lock rule
    /// "never hold state + current_conversation together" (plan §3) the
    /// producers run tens of thousands of iterations; without it they
    /// wedge.
    #[test]
    fn set_selection_and_flush_conversation_do_not_deadlock() {
        use std::sync::Arc as StdArc;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::thread;
        use std::time::{Duration, Instant};

        let sm = StdArc::new(StateManager::new());
        // Seed a conversation so the flush primitive has a current slot to
        // walk. Mirrors the deadlock-probe fixture.
        sm.create_conversation(
            "select-pipeline-deadlock-probe".into(),
            "test-prov".into(),
            "test-model".into(),
            String::new(),
        );
        // Seed a real turn so sync_to_conversation has work to copy under
        // the locks (mirrors the other deadlock pins).
        sm.add_user_message("hello".into());

        let stop = StdArc::new(AtomicBool::new(false));
        let count_a = StdArc::new(AtomicU64::new(0));
        let count_b = StdArc::new(AtomicU64::new(0));

        // Producer A: hammers `set_selection`, alternating two pairs — the
        // new API that touches both `state` and
        // `current_conversation`.
        let sm_a = sm.clone();
        let stop_a = stop.clone();
        let count_a_t = count_a.clone();
        let t_a = thread::spawn(move || {
            let mut toggle = false;
            while !stop_a.load(Ordering::Relaxed) {
                sm_a.set_selection(crate::config::resolve::Selection {
                    profile: if toggle {
                        "dev".into()
                    } else {
                        "default".into()
                    },
                    agent: if toggle { "team".into() } else { "main".into() },
                    ..Default::default()
                });
                toggle = !toggle;
                count_a_t.fetch_add(1, Ordering::Relaxed);
            }
        });

        // Producer B: hammers the persistence path (`save_conversation` →
        // `flush_conversation` → `sync_to_conversation`, which takes
        // state.read → current_conversation.lock). If the new
        // `set_selection` holds both guards together, this is
        // the inverse-order path that wedges.
        let sm_b = sm.clone();
        let stop_b = stop.clone();
        let count_b_t = count_b.clone();
        let t_b = thread::spawn(move || {
            while !stop_b.load(Ordering::Relaxed) {
                sm_b.save_conversation().ok();
                count_b_t.fetch_add(1, Ordering::Relaxed);
            }
        });

        // Watchdog — mirror the existing deadlock pin: pure atomic
        // polling, never touches any involved lock.
        let stop_w = stop.clone();
        let count_a_w = count_a.clone();
        let count_b_w = count_b.clone();
        let _watchdog = thread::spawn(move || {
            let mut last_a = 0u64;
            let mut last_b = 0u64;
            let mut stuck_since: Option<Instant> = None;
            while !stop_w.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(50));
                let now_a = count_a_w.load(Ordering::Relaxed);
                let now_b = count_b_w.load(Ordering::Relaxed);
                if now_a == last_a && now_b == last_b {
                    let since = stuck_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= Duration::from_secs(2) {
                        eprintln!(
                            "deadlock detected: select-pipeline counters frozen at A={now_a}, B={now_b} for >2s"
                        );
                        std::process::abort();
                    }
                } else {
                    stuck_since = None;
                    last_a = now_a;
                    last_b = now_b;
                }
            }
        });

        thread::sleep(Duration::from_millis(500));
        stop.store(true, Ordering::Relaxed);
        t_a.join().expect("producer A must not panic");
        t_b.join().expect("producer B must not panic");

        assert!(
            count_a.load(Ordering::Relaxed) > 0,
            "producer A (set_selection) made no progress"
        );
        assert!(
            count_b.load(Ordering::Relaxed) > 0,
            "producer B (save_conversation) made no progress"
        );
    }

    // ─────────────────────────────────────────────────────────────────────
    // #183 — "Stop button stops *everything*"
    //
    // The contracts below are the test plan from `issue-183-design.md` §5
    // (T1, T2, T5). They are written against the *new* API the design names
    // (`StateManager::turn_cancel_token`, `StateManager::stop_turn_processes`,
    // and the [`StopTally`] snapshot). Against the current code those
    // methods are **signature-only stubs** (marked `// #183: stub` inline)
    // that compile but do nothing — so these tests go RED on behaviour, not
    // on a missing API.
    // ─────────────────────────────────────────────────────────────────────

    /// Build the canonical T1 fixture: a `StateManager` with two live bg
    /// processes (`sleep 30` — they take 30 s to exit naturally, so they're
    /// still running when the test body finishes), a `Running` bash panel,
    /// and a registered bash-stdin sender. Mirrors the design §8 T1 recipe.
    #[cfg(feature = "host")]
    fn build_t1_fixture() -> Arc<StateManager> {
        use crate::tools::ShellKind;
        use std::time::Duration;

        let sm = StateManager::new_arc();
        // The bg registry refuses starts until a notify channel is attached
        // (see start_bg at `state_manager.rs:2043-2060`); do that first.
        let (bg_tx, _bg_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        sm.attach_bg_notify(bg_tx);

        // Mint a fresh turn token (in production: this is what the
        // implementation does inside `set_running(true)`).
        sm.set_running(true);

        // Two bg PTY-attached processes, each running `sleep 30`.
        // PR2: `shell` is a `ShellKind` (was a `String` filled in by
        // `set_shell`); the fixture pins an explicit Bash kind.
        for _ in 0..2 {
            sm.start_bg(StartParams {
                command: "sleep 30".into(),
                capture_cap: 0,
                cwd: None,
                label: None,
                cooldown: Duration::ZERO,
                env: None,
                shell: ShellKind::Bash {
                    path: "sh".to_string(),
                },
            })
            .expect("start_bg must succeed once a notify channel is attached");
        }

        // Foreground shell — drive the panel to Running directly. The pid
        // value is a placeholder; the bash panel's pid field doesn't have
        // to be a real process for the stop_turn_processes path.
        sm.start_bash_panel("sleep 30".into(), 4242);

        // Register a foreground bash stdin sender so the
        // `!has_active_bash_stdin()` post-stop assertion has something to
        // observe going away.
        let (stdin_tx, _stdin_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        sm.set_bash_stdin_tx(stdin_tx);

        sm
    }

    /// T1 — `stop_turn_processes_kills_and_reports` (design §8, T1).
    ///
    /// Asserts that calling `sm.stop_turn_processes()` on a fixture with two
    /// bg processes and a live foreground shell:
    ///   1. returns the snapshotted tally `{ shell: true }`,
    ///   2. leaves `bg_running_count() == 2` — Stop deliberately spares bg
    ///      (`clear_bg` lives on the rebuild paths, not Stop),
    ///   3. leaves `state.bash_panel.is_idle()` (panel was reset to Idle),
    ///   4. leaves `!has_active_bash_stdin()` (the foreground shell's stdin
    ///      slot was cleared),
    ///   5. leaves `turn_cancel_token().is_cancelled() == true` (the token
    ///      that `process_message_internal` raced against was cancelled,
    ///      which is what drops the turn's future at the next poll).
    #[cfg(feature = "host")]
    #[test]
    fn stop_turn_processes_kills_and_reports() {
        let sm = build_t1_fixture();

        // Sanity: the fixture is actually in the state we expect.
        assert_eq!(
            sm.bg_running_count(),
            2,
            "fixture: both bg processes must be running before stop_turn_processes"
        );
        assert!(
            !sm.get_state().bash_panel.is_idle(),
            "fixture: bash panel must be Running before stop_turn_processes"
        );
        assert!(
            sm.has_active_bash_stdin(),
            "fixture: bash stdin sender must be registered before stop_turn_processes"
        );

        // The act — production body (design §4 step 5) snapshots the tally,
        // cancels the token, clears stdin, resets the panel. Background
        // processes are deliberately spared.
        let tally = sm.stop_turn_processes();

        // (1) The tally reports the foreground-shell kill; bg is not
        // reported because Stop does not kill bg.
        assert_eq!(
            tally,
            StopTally { shell: true },
            "stop_turn_processes must return {{ shell: true }} on the T1 fixture"
        );

        // (2) The bg registry is untouched — the two `sleep 30` children
        // survive Stop. (`BgRegistry::drop` on the test teardown will
        // SIGHUP them; that cleanup is per-StateManager, so it does not
        // leak into other tests.)
        assert_eq!(
            sm.bg_running_count(),
            2,
            "stop_turn_processes must NOT kill bg — Stop spares them"
        );

        // (3) The bash panel is back to Idle.
        assert!(
            sm.get_state().bash_panel.is_idle(),
            "stop_turn_processes must reset the bash panel to Idle"
        );

        // (4) The bash stdin sender is gone.
        assert!(
            !sm.has_active_bash_stdin(),
            "stop_turn_processes must clear the bash-stdin sender"
        );

        // (5) The turn-cancel token is cancelled. Production: this is what
        // `process_message_internal`'s `select!` observed and what made
        // the turn's future be dropped.
        assert!(
            sm.turn_cancel_token().is_cancelled(),
            "stop_turn_processes must cancel the turn's cancellation token"
        );
    }

    /// T2 — `stop_turn_processes_is_idempotent` (design §8, T2).
    ///
    /// Pins the idempotence half: a second call kills nothing and returns
    /// `StopTally::default()`. Background (`bash_bg`) processes are
    /// deliberately spared by Stop in both calls, so they survive unchanged
    /// — pinning that here too.
    ///
    /// Note: the second-call tally assertion *currently* passes on the stub
    /// (which always returns `default()`), so the test's RED signal is the
    /// "leaves the panel idle and the stdin slot cleared after the first
    /// call" assertion — which fails on the stub because the first call
    /// does not touch the panel or stdin.
    #[cfg(feature = "host")]
    #[test]
    fn stop_turn_processes_is_idempotent() {
        let sm = build_t1_fixture();

        // First call. Production: returns { shell: true } and unwinds.
        let first = sm.stop_turn_processes();
        assert_eq!(
            first,
            StopTally { shell: true },
            "first stop_turn_processes on the T1 fixture must report the tally"
        );
        // The structural "exactly once" property: after the first call,
        // every state transition is already done — panel Idle, stdin slot
        // cleared. Production satisfies this; the stub does not.
        assert!(
            sm.get_state().bash_panel.is_idle(),
            "after the first stop_turn_processes, the bash panel must be Idle"
        );
        assert!(
            !sm.has_active_bash_stdin(),
            "after the first stop_turn_processes, the bash stdin sender must be cleared"
        );
        // Background processes are untouched (Stop spares them) — both
        // calls leave the same `bg_running_count()`.
        assert_eq!(
            sm.bg_running_count(),
            2,
            "stop must not touch bg — both bg children survive"
        );

        // Second call. Production: a no-op that returns default() because
        // (a) cancel of an already-cancelled token is a no-op, (b)
        // clearing an already-cleared stdin slot is a no-op, (c)
        // resetting an already-Idle panel is a no-op.
        let second = sm.stop_turn_processes();
        assert_eq!(
            second,
            StopTally::default(),
            "a second stop_turn_processes on a clean fixture must return StopTally::default()"
        );
        // The state survives the second call.
        assert!(sm.get_state().bash_panel.is_idle(), "panel must stay Idle");
        assert!(!sm.has_active_bash_stdin(), "stdin slot must stay cleared");
        assert_eq!(
            sm.bg_running_count(),
            2,
            "second stop must still leave bg untouched"
        );
    }

    /// T5 — `set_running_true_mints_a_fresh_token` (design §8, T5, D-D).
    ///
    /// Pins the freshness invariant: a `set_running(true)` write that
    /// transitions the SM from idle to running must replace the turn-cancel
    /// token with a fresh one. Concretely: after `stop_turn_processes()`
    /// (which cancels the *current* turn's token), the token must read
    /// cancelled; after `set_running(true)`, the next read must return a
    /// fresh, uncancelled token (so the next turn starts on a clean slate).
    #[test]
    fn set_running_true_mints_a_fresh_token() {
        let sm = StateManager::new_arc();
        // No set_running() yet ⇒ no current turn. We mint the first turn
        // explicitly so we have a known token to cancel.
        sm.set_running(true);
        let a = sm.turn_cancel_token();
        assert!(
            !a.is_cancelled(),
            "freshly-minted token must not be cancelled"
        );

        // Stop the turn. Production: cancels `a`; with the stub, no-op.
        sm.stop_turn_processes();
        assert!(
            a.is_cancelled(),
            "stop_turn_processes must cancel the current turn's token"
        );

        // Start the next turn. Production: mints a fresh token `b` that is
        // independent of `a`. The stub does not re-mint, so `b` equals
        // `a` and inherits its cancelled state.
        sm.set_running(true);
        let b = sm.turn_cancel_token();
        assert!(
            !b.is_cancelled(),
            "the next turn's token must be fresh (not cancelled from a prior turn)"
        );
        assert!(
            a.is_cancelled(),
            "the previous turn's token must remain cancelled \
             (so a stale token from a prior turn cannot leak into the next turn)"
        );
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Per-response segmentation — unit tests for the `begin_response` /
    // `current_response_id` / `claim_thinking` triplet, the `response_id`
    // field on `Message::ToolCall` (persisted high-water-mark resumption),
    // and `last_msg_to_rig`'s wire-side drop of thinking on a lone ToolCall
    // row.
    //
    // These live here (not in the integration scenarios) because they
    // exercise private seams — `last_msg_to_rig`, `claim_thinking`,
    // `Message::Assistant { response_id, .. }` construction — that
    // aren't reachable from `tests/`.
    // ─────────────────────────────────────────────────────────────────────────

    /// **T8 — `last_msg_to_rig` never emits reasoning for a single
    /// ToolCall row.**
    ///
    /// `build_resumption_from_tail` calls `last_msg_to_rig` on the
    /// *single trailing row* of the live context. When that row is a
    /// `Message::ToolCall` carrying thinking, the wire conversion must
    /// NOT emit a `Reasoning` block — the row stands alone on the
    /// prompt seam (Anthropic 400s on a lone signature outside an
    /// assistant bundle).
    #[test]
    #[allow(unreachable_patterns)] // rig's AssistantContent is non_exhaustive; the trailing _ catches future variants
    fn last_msg_to_rig_never_emits_reasoning() {
        let mut msg = ChatMessage::tool_call("bash", "{}", Some("c1".to_string()));
        msg.thinking = vec![crate::reasoning::ThinkingBlock::Thinking {
            text: "thinking text".to_string(),
            signature: "sig.SGXabc123XYZ-==".to_string(),
        }];
        let rig = StateManager::last_msg_to_rig(&msg, false, &dummy_store())
            .expect("a ToolCall row converts");
        match rig {
            rig_core::completion::message::Message::Assistant { content, .. } => {
                let kinds: Vec<&str> = content
                    .iter()
                    .map(|c| match c {
                        rig_core::completion::message::AssistantContent::Reasoning(_) => {
                            "Reasoning"
                        }
                        rig_core::completion::message::AssistantContent::Text(_) => "Text",
                        rig_core::completion::message::AssistantContent::ToolCall(_) => "ToolCall",
                        rig_core::completion::message::AssistantContent::Image(_) => "Image",
                        _ => "Other",
                    })
                    .collect();
                assert_eq!(
                    kinds,
                    vec!["ToolCall"],
                    "last_msg_to_rig on a ToolCall row must emit exactly [ToolCall] — no Reasoning, even when the row carries thinking",
                );
            }
            other => panic!("last_msg_to_rig(ToolCall) must be Message::Assistant, got {other:?}"),
        }
    }

    /// **T9 — A stale `response_id` does not steal another response's
    /// thinking.**
    ///
    /// `add_tool_call(Human, Some(a), …)` after `begin_response(b)` has
    /// already opened response b's slot must:
    ///   - leave the b slot untouched (still holding b's blocks),
    ///   - record ZERO thinking blocks on the appended ToolCall row,
    ///
    /// so a later `add_tool_call(Human, Some(b), …)` still finds b's
    /// blocks in the slot. This is the load-bearing regression lock
    /// for the "every row that does not know its response never
    /// replays reasoning" contract.
    #[test]
    fn stale_response_id_does_not_steal_another_responses_thinking() {
        let sm = StateManager::new();

        let a = sm.begin_response(vec![crate::reasoning::ThinkingBlock::Thinking {
            text: "alpha".to_string(),
            signature: "sig.AAA-==".to_string(),
        }]);
        let b = sm.begin_response(vec![crate::reasoning::ThinkingBlock::Thinking {
            text: "beta".to_string(),
            signature: "sig.BBB-==".to_string(),
        }]);

        // Append a ToolCall claiming response a — but b's slot is
        // currently active. The row must adopt NO blocks; b's slot
        // must remain untouched.
        sm.add_tool_call(
            MessageSource::Human,
            Some(a),
            "bash".to_string(),
            "{}".to_string(),
            Some("c1".to_string()),
        );

        let state = sm.get_state();
        let tool_row = state
            .chat
            .messages
            .iter()
            .find(|m| {
                m.role == crate::ui::app_state::MessageRole::ToolCall
                    && m.call_id.as_deref() == Some("c1")
            })
            .expect("the stale-id ToolCall row must exist");
        assert!(
            tool_row.thinking.is_empty(),
            "a row claimed against a stale response id must NOT adopt another response's thinking — got {:?}",
            tool_row.thinking,
        );

        // Now append a second ToolCall claiming response b. The slot
        // must still hold b's blocks, and the row must adopt them.
        sm.add_tool_call(
            MessageSource::Human,
            Some(b),
            "bash".to_string(),
            "{}".to_string(),
            Some("c2".to_string()),
        );

        let state = sm.get_state();
        let second_row = state
            .chat
            .messages
            .iter()
            .find(|m| {
                m.role == crate::ui::app_state::MessageRole::ToolCall
                    && m.call_id.as_deref() == Some("c2")
            })
            .expect("the b-id ToolCall row must exist");
        assert_eq!(
            second_row.thinking,
            vec![crate::reasoning::ThinkingBlock::Thinking {
                text: "beta".to_string(),
                signature: "sig.BBB-==".to_string(),
            }],
            "a row claimed against the current response must adopt the slot's blocks verbatim — b's slot was untouched by the stale claim",
        );
    }

    /// **T10 — `response_id`s resume above the persisted high-water
    /// mark.**
    ///
    /// After loading a conversation whose persisted rows carry
    /// `response_id` up to 7, the next `begin_response(vec![])` must
    /// return 8 — NOT 1. Otherwise the freshly-loaded StateManager
    /// could mint a duplicate response id and the rebuild helper would
    /// splice rows from two unrelated conversations into one wire
    /// bundle, repeating the original 400 in a new shape.
    #[test]
    fn response_ids_resume_above_the_persisted_high_water_mark() {
        use crate::conversation::{Conversation, Message as ConvMsg};
        use crate::ui::app_state::MessageRole;

        // Build a `Conversation` whose persisted rows carry
        // `response_id` values up to 7. We use `sync_to_conversation`
        // on a hand-built `ChatMessage` set so the field is set
        // directly.
        let mut conv = Conversation::new(
            "hwm-test".into(),
            "anthropic".into(),
            "claude-3-5-sonnet-latest".into(),
            String::new(),
        );
        conv.add_user_message("go".into());
        conv.messages.push(ConvMsg::ToolCall {
            tool_name: "bash".to_string(),
            arguments: "{}".to_string(),
            call_id: Some("c1".to_string()),
            compacted: false,
            source: MessageSource::Human,
            thinking: vec![],
            timestamp: chrono::Utc::now(),
            response_id: Some(7),
        });

        // Wire the conversation through a fresh StateManager so
        // `begin_response` can read the persisted high-water mark.
        let storage: Arc<dyn crate::storage::ConversationStorage> =
            Arc::new(crate::storage::InMemoryStorage::default());
        storage.save(&conv).expect("seed storage");
        let sm = StateManager::new_arc_with_storage(storage);
        sm.load_conversation(conv.id).expect("load");

        // Pre-implementation sanity: the row's `response_id` round-
        // trips through `sync_from_conversation`. The field doesn't
        // exist on `ConvMsg::ToolCall` today — this assertion is the
        // RED compile-error anchor.
        let state = sm.get_state();
        let tool_row = state
            .chat
            .messages
            .iter()
            .find(|m| m.role == MessageRole::ToolCall)
            .expect("loaded ToolCall row must exist");
        assert_eq!(
            tool_row.response_id,
            Some(7),
            "the persisted response_id (7) must round-trip into ChatMessage on load",
        );

        // The new response id must be strictly above the persisted
        // high-water mark (7), not restart from 1.
        let next_id = sm.begin_response(vec![]);
        assert_eq!(
            next_id, 8,
            "begin_response must return max(persisted response_id) + 1 (= 8), got the value above — a fresh start from 1 would mint a duplicate id and silently merge rows from two conversations",
        );
    }

    // ── Byte-identity guard for the per-response segmentation ────────────
    //
    // The segmentation rewrite is only allowed to change the wire for the
    // case it exists to fix (a run spanning several responses, with
    // replayable blocks). Everything else must come out byte-identical to
    // the pre-change rebuild. `legacy_convert_history_to_rig` below is that
    // pre-change rebuild, copied verbatim: one flat-mapped block set per
    // RUN, no `response_id` anywhere. The test compares serialised wire
    // JSON, so "identical" means identical bytes, not merely equal shape.

    /// The pre-change `convert_history_to_rig`, kept as a reference
    /// implementation for the byte-identity property. Do not "fix" this —
    /// its bug (flat-mapping thinking across a whole run) is the point of
    /// comparison.
    fn legacy_convert_history_to_rig(
        sanitized: &[ChatMessage],
        wire_reasoning: bool,
    ) -> Vec<rig_core::completion::message::Message> {
        use crate::ui::app_state::MessageRole;
        use rig_core::completion::message::{
            AssistantContent, Message as RigMessage, Reasoning, Text, ToolCall, ToolFunction,
            ToolResult, ToolResultContent, UserContent,
        };
        use rig_core::one_or_many::OneOrMany;

        let mut out: Vec<RigMessage> = Vec::new();
        let mut i = 0;
        while i < sanitized.len() {
            let msg = &sanitized[i];
            match msg.role {
                MessageRole::User => {
                    // Pre-change behaviour: text-only (the reference
                    // transcripts carry no attachments).
                    out.push(RigMessage::User {
                        content: OneOrMany::one(UserContent::Text(Text::new(msg.content.clone()))),
                    });
                    i += 1;
                }
                MessageRole::Summary => {
                    out.push(RigMessage::User {
                        content: OneOrMany::one(UserContent::Text(Text::new(format!(
                            "[Conversation summary] {}",
                            msg.content
                        )))),
                    });
                    i += 1;
                }
                MessageRole::System => {
                    i += 1;
                }
                MessageRole::Agent | MessageRole::ToolCall => {
                    let run_start = i;
                    let mut j = i;
                    while j < sanitized.len() {
                        match sanitized[j].role {
                            MessageRole::Agent
                            | MessageRole::ToolCall
                            | MessageRole::ToolResult => j += 1,
                            _ => break,
                        }
                    }
                    let run = &sanitized[run_start..j];

                    let agent_row = run.iter().find(|m| m.role == MessageRole::Agent);
                    let tool_call_rows: Vec<&ChatMessage> = run
                        .iter()
                        .filter(|m| m.role == MessageRole::ToolCall)
                        .collect();
                    let tool_result_rows: Vec<&ChatMessage> = run
                        .iter()
                        .filter(|m| m.role == MessageRole::ToolResult)
                        .collect();

                    let blocks: Vec<crate::reasoning::ThinkingBlock> = run
                        .iter()
                        .flat_map(|m| m.thinking.iter().cloned())
                        .collect();
                    let blocks_kept: Vec<crate::reasoning::ThinkingBlock> = if wire_reasoning {
                        blocks
                            .into_iter()
                            .filter(|b| match b {
                                crate::reasoning::ThinkingBlock::Thinking { signature, .. } => {
                                    !signature.is_empty()
                                }
                                crate::reasoning::ThinkingBlock::Redacted { .. } => true,
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };

                    if blocks_kept.is_empty() {
                        for m in run {
                            match m.role {
                                MessageRole::Agent => {
                                    out.push(RigMessage::Assistant {
                                        id: None,
                                        content: OneOrMany::one(AssistantContent::Text(Text::new(
                                            m.content.clone(),
                                        ))),
                                    });
                                }
                                MessageRole::ToolCall => {
                                    let Some(tool_name) = m.tool_name.as_deref() else {
                                        continue;
                                    };
                                    let args_str = m.tool_args.as_deref().unwrap_or("{}");
                                    let arguments = serde_json::from_str(args_str).unwrap_or(
                                        serde_json::Value::Object(serde_json::Map::new()),
                                    );
                                    let call_id =
                                        m.call_id.clone().unwrap_or_else(|| tool_name.to_string());
                                    out.push(RigMessage::Assistant {
                                        id: None,
                                        content: OneOrMany::one(AssistantContent::ToolCall(
                                            ToolCall::new(
                                                call_id,
                                                ToolFunction::new(tool_name.to_string(), arguments),
                                            ),
                                        )),
                                    });
                                }
                                MessageRole::ToolResult => {
                                    let Some(tool_name) = m.tool_name.as_deref() else {
                                        continue;
                                    };
                                    let result_text = m.tool_result.as_deref().unwrap_or("");
                                    let call_id =
                                        m.call_id.clone().unwrap_or_else(|| tool_name.to_string());
                                    out.push(RigMessage::User {
                                        content: OneOrMany::one(UserContent::ToolResult(
                                            ToolResult {
                                                id: call_id,
                                                call_id: None,
                                                content: ToolResultContent::from_tool_output(
                                                    result_text,
                                                ),
                                            },
                                        )),
                                    });
                                }
                                _ => {}
                            }
                        }
                    } else {
                        let mut content: Vec<AssistantContent> = Vec::new();
                        for b in &blocks_kept {
                            match b {
                                crate::reasoning::ThinkingBlock::Thinking { text, signature } => {
                                    content.push(AssistantContent::Reasoning(
                                        Reasoning::new_with_signature(
                                            text,
                                            Some(signature.clone()),
                                        ),
                                    ));
                                }
                                crate::reasoning::ThinkingBlock::Redacted { data } => {
                                    content.push(AssistantContent::Reasoning(Reasoning::redacted(
                                        data.clone(),
                                    )));
                                }
                            }
                        }
                        if let Some(agent) = agent_row
                            && !agent.content.is_empty()
                        {
                            content.push(AssistantContent::Text(Text::new(agent.content.clone())));
                        }
                        for tc in &tool_call_rows {
                            let Some(tool_name) = tc.tool_name.as_deref() else {
                                continue;
                            };
                            let args_str = tc.tool_args.as_deref().unwrap_or("{}");
                            let arguments = serde_json::from_str(args_str)
                                .unwrap_or(serde_json::Value::Object(serde_json::Map::new()));
                            let call_id =
                                tc.call_id.clone().unwrap_or_else(|| tool_name.to_string());
                            content.push(AssistantContent::ToolCall(ToolCall::new(
                                call_id,
                                ToolFunction::new(tool_name.to_string(), arguments),
                            )));
                        }
                        out.push(RigMessage::Assistant {
                            id: None,
                            content: OneOrMany::many(content)
                                .expect("non-empty: at least one thinking block"),
                        });

                        for tr in &tool_result_rows {
                            let Some(tool_name) = tr.tool_name.as_deref() else {
                                continue;
                            };
                            let result_text = tr.tool_result.as_deref().unwrap_or("");
                            let call_id =
                                tr.call_id.clone().unwrap_or_else(|| tool_name.to_string());
                            out.push(RigMessage::User {
                                content: OneOrMany::one(UserContent::ToolResult(ToolResult {
                                    id: call_id,
                                    call_id: None,
                                    content: ToolResultContent::from_tool_output(result_text),
                                })),
                            });
                        }
                    }

                    i = j;
                }
                MessageRole::ToolResult => {
                    let tool_name = match msg.tool_name.as_deref() {
                        Some(n) => n,
                        None => {
                            i += 1;
                            continue;
                        }
                    };
                    let result_text = msg.tool_result.as_deref().unwrap_or("");
                    let call_id = msg.call_id.clone().unwrap_or_else(|| tool_name.to_string());
                    out.push(RigMessage::User {
                        content: OneOrMany::one(UserContent::ToolResult(ToolResult {
                            id: call_id,
                            call_id: None,
                            content: ToolResultContent::from_tool_output(result_text),
                        })),
                    });
                    i += 1;
                }
            }
        }
        out
    }

    /// Build a two-response transcript: r1 issues c1 and c2, r2 issues c3.
    /// `blocks` decides whether the rows carry thinking; `ids` decides
    /// whether they carry a `response_id` at all.
    fn two_response_transcript(blocks: bool, ids: bool) -> Vec<ChatMessage> {
        let sig = |s: &str| crate::reasoning::ThinkingBlock::Thinking {
            text: format!("plan {s}"),
            signature: format!("sig.{s}-=="),
        };
        let mut rows = vec![ChatMessage::user("go".to_string())];
        for (call, resp, tag) in [("c1", 1u64, "A"), ("c2", 1, "A"), ("c3", 2, "B")] {
            let mut tc = ChatMessage::tool_call("bash", r#"{"command":"ls"}"#, Some(call.into()));
            if ids {
                tc.response_id = Some(resp);
            }
            // Only the first call of each response carries that response's
            // blocks — the same shape `claim_thinking` produces.
            if blocks && (call == "c1" || call == "c3") {
                tc.thinking = vec![sig(tag)];
            }
            rows.push(tc);
            rows.push(ChatMessage::tool_result(
                "bash",
                r#"{"command":"ls"}"#,
                "ok",
                Some(call.into()),
            ));
        }
        let mut agent = ChatMessage::agent("done".to_string());
        if ids {
            agent.response_id = Some(2);
        }
        rows.push(agent);
        rows
    }

    fn wire_json(msgs: &[rig_core::completion::message::Message]) -> String {
        serde_json::to_string(msgs).expect("rig messages serialise")
    }

    /// The cases the rewrite must leave BYTE-IDENTICAL to the pre-change
    /// rebuild.
    ///
    /// The cases that deliberately differ — ids-bearing rows (moved to
    /// `wire_coalesces_each_response_into_one_assistant_message`) and a
    /// transcript with blocks but no `response_id` (a legacy file, pinned by
    /// `rows_without_response_id_never_replay_reasoning`) — are the fix.
    #[test]
    fn segmentation_is_byte_identical_to_the_legacy_rebuild_for_unchanged_cases() {
        // 3. All-`None` transcript (legacy rows), no blocks.
        let t = two_response_transcript(false, false);
        assert_eq!(
            wire_json(&StateManager::convert_history_to_rig(
                &t,
                true,
                false,
                &dummy_store()
            )),
            wire_json(&legacy_convert_history_to_rig(&t, true)),
            "an all-None transcript must be byte-identical to the legacy rebuild",
        );

        // 4. A run that is a single response — blocks, ids, gate open. The
        //    whole run is one segment, so the coalesced shape is unchanged.
        let mut t = two_response_transcript(true, true);
        for m in t.iter_mut() {
            if m.response_id.is_some() {
                m.response_id = Some(1);
            }
            // Fold r2's blocks into the single response too.
            if m.call_id.as_deref() == Some("c3")
                && m.role == crate::ui::app_state::MessageRole::ToolCall
            {
                m.thinking = vec![crate::reasoning::ThinkingBlock::Thinking {
                    text: "plan B".to_string(),
                    signature: "sig.B-==".to_string(),
                }];
            }
        }
        assert_eq!(
            wire_json(&StateManager::convert_history_to_rig(
                &t,
                true,
                false,
                &dummy_store()
            )),
            wire_json(&legacy_convert_history_to_rig(&t, true)),
            "a run that is a single response must be byte-identical to the legacy rebuild",
        );

        // Poison check: the ONE case the rewrite exists to change must NOT
        // be byte-identical. Without this, every assertion above could pass
        // for a rebuild that never segments at all.
        let t = two_response_transcript(true, true);
        assert_ne!(
            wire_json(&StateManager::convert_history_to_rig(
                &t,
                true,
                false,
                &dummy_store()
            )),
            wire_json(&legacy_convert_history_to_rig(&t, true)),
            "a two-response run with replayable blocks MUST differ from the legacy rebuild — \
             that difference is the fix",
        );
    }

    /// The former byte-identical cases 1–2, now expecting the NEW shape:
    /// every ids-bearing response coalesces into ONE Assistant message
    /// ([Reasoning…, Text, ToolCall…]), followed by one User per ToolResult.
    /// The final reply "done" is its OWN response (id 3) — in production the
    /// final text response always gets a fresh id, so it is never merged
    /// into the tool-call response's message.
    #[test]
    fn wire_coalesces_each_response_into_one_assistant_message() {
        use rig_core::completion::message::{
            AssistantContent, Message as RigMessage, Text, ToolCall, ToolFunction, ToolResult,
            ToolResultContent, UserContent,
        };
        use rig_core::one_or_many::OneOrMany;

        let sig = |s: &str| crate::reasoning::ThinkingBlock::Thinking {
            text: format!("plan {s}"),
            signature: format!("sig.{s}-=="),
        };
        let transcript = |blocks: bool| {
            let mut tc1 = ChatMessage::tool_call("bash", r#"{"command":"ls"}"#, Some("c1".into()));
            tc1.response_id = Some(1);
            if blocks {
                tc1.thinking = vec![sig("A")];
            }
            let mut tc2 = ChatMessage::tool_call("bash", r#"{"command":"ls"}"#, Some("c2".into()));
            tc2.response_id = Some(1);
            let mut tc3 = ChatMessage::tool_call("bash", r#"{"command":"ls"}"#, Some("c3".into()));
            tc3.response_id = Some(2);
            if blocks {
                tc3.thinking = vec![sig("B")];
            }
            let mut done = ChatMessage::agent("done".to_string());
            done.response_id = Some(3);
            vec![
                ChatMessage::user("go".to_string()),
                tc1,
                ChatMessage::tool_result("bash", r#"{"command":"ls"}"#, "ok", Some("c1".into())),
                tc2,
                ChatMessage::tool_result("bash", r#"{"command":"ls"}"#, "ok", Some("c2".into())),
                tc3,
                ChatMessage::tool_result("bash", r#"{"command":"ls"}"#, "ok", Some("c3".into())),
                done,
            ]
        };

        let tc = |id: &str| {
            AssistantContent::ToolCall(ToolCall::new(
                id.to_string(),
                ToolFunction::new("bash".to_string(), serde_json::json!({"command": "ls"})),
            ))
        };
        let tr = |id: &str| RigMessage::User {
            content: OneOrMany::one(UserContent::ToolResult(ToolResult {
                id: id.to_string(),
                call_id: None,
                content: ToolResultContent::from_tool_output("ok"),
            })),
        };
        let expected = vec![
            RigMessage::User {
                content: OneOrMany::one(UserContent::Text(Text::new("go"))),
            },
            RigMessage::Assistant {
                id: None,
                content: OneOrMany::many(vec![tc("c1"), tc("c2")]).expect("two tool calls"),
            },
            tr("c1"),
            tr("c2"),
            RigMessage::Assistant {
                id: None,
                content: OneOrMany::one(tc("c3")),
            },
            tr("c3"),
            RigMessage::Assistant {
                id: None,
                content: OneOrMany::one(AssistantContent::Text(Text::new("done"))),
            },
        ];

        // 1. wire_reasoning == false — blocks and ids present, gate closed:
        //    no Reasoning parts, the coalesced shape stands.
        let t = transcript(true);
        assert_eq!(
            wire_json(&StateManager::convert_history_to_rig(
                &t,
                false,
                false,
                &dummy_store()
            )),
            wire_json(&expected),
            "gate closed: one Assistant message per response, no Reasoning"
        );

        // 2. No captured blocks anywhere (ids still present), gate open.
        let t = transcript(false);
        assert_eq!(
            wire_json(&StateManager::convert_history_to_rig(
                &t,
                true,
                false,
                &dummy_store()
            )),
            wire_json(&expected),
            "no blocks: the coalesced shape is identical"
        );
    }

    /// N1 — no-thinking wire faithfulness: rows
    /// `U go · A"Let me look"#1 · TC c1#1 · TR c1 · A"Done"#2` replay as
    /// `User go · Asst[Text "Let me look", TC c1] · User[TR c1] ·
    /// Asst[Text "Done"]` — exactly.
    #[test]
    fn n1_no_thinking_wire_replays_one_assistant_message_per_response() {
        use rig_core::completion::message::{
            AssistantContent, Message as RigMessage, Text, ToolCall, ToolFunction, ToolResult,
            ToolResultContent, UserContent,
        };
        use rig_core::one_or_many::OneOrMany;

        let mut a1 = ChatMessage::agent("Let me look".to_string());
        a1.response_id = Some(1);
        let mut tc1 = ChatMessage::tool_call("bash", r#"{"command":"ls"}"#, Some("c1".into()));
        tc1.response_id = Some(1);
        let mut a2 = ChatMessage::agent("Done".to_string());
        a2.response_id = Some(2);
        let rows = vec![
            ChatMessage::user("go".to_string()),
            a1,
            tc1,
            ChatMessage::tool_result("bash", r#"{"command":"ls"}"#, "ok", Some("c1".into())),
            a2,
        ];

        let expected = vec![
            RigMessage::User {
                content: OneOrMany::one(UserContent::Text(Text::new("go"))),
            },
            RigMessage::Assistant {
                id: None,
                content: OneOrMany::many(vec![
                    AssistantContent::Text(Text::new("Let me look")),
                    AssistantContent::ToolCall(ToolCall::new(
                        "c1".to_string(),
                        ToolFunction::new("bash".to_string(), serde_json::json!({"command": "ls"})),
                    )),
                ])
                .expect("text + tool call"),
            },
            RigMessage::User {
                content: OneOrMany::one(UserContent::ToolResult(ToolResult {
                    id: "c1".to_string(),
                    call_id: None,
                    content: ToolResultContent::from_tool_output("ok"),
                })),
            },
            RigMessage::Assistant {
                id: None,
                content: OneOrMany::one(AssistantContent::Text(Text::new("Done"))),
            },
        ];

        assert_eq!(
            wire_json(&StateManager::convert_history_to_rig(
                &rows,
                false,
                false,
                &dummy_store()
            )),
            wire_json(&expected),
            "no-thinking wire: one Assistant message per response, Text + ToolCalls, \
             then one User per ToolResult"
        );
    }

    /// N2 — the same rows with thinking blocks and the wire gate open lead
    /// the merged message with [Reasoning, …]; with the Reasoning parts
    /// stripped, the wire equals the no-thinking N1 shape.
    #[test]
    fn n2_thinking_on_leads_the_merged_message_and_stripping_equals_n1() {
        use rig_core::completion::message::{
            AssistantContent, Message as RigMessage, Reasoning, Text, ToolCall, ToolFunction,
            ToolResult, ToolResultContent, UserContent,
        };
        use rig_core::one_or_many::OneOrMany;

        let mut a1 = ChatMessage::agent("Let me look".to_string());
        a1.response_id = Some(1);
        a1.thinking = vec![crate::reasoning::ThinkingBlock::Thinking {
            text: "the model thought".to_string(),
            signature: "sig-1".to_string(),
        }];
        let mut tc1 = ChatMessage::tool_call("bash", r#"{"command":"ls"}"#, Some("c1".into()));
        tc1.response_id = Some(1);
        let mut a2 = ChatMessage::agent("Done".to_string());
        a2.response_id = Some(2);
        let rows = vec![
            ChatMessage::user("go".to_string()),
            a1,
            tc1,
            ChatMessage::tool_result("bash", r#"{"command":"ls"}"#, "ok", Some("c1".into())),
            a2,
        ];

        let tr = RigMessage::User {
            content: OneOrMany::one(UserContent::ToolResult(ToolResult {
                id: "c1".to_string(),
                call_id: None,
                content: ToolResultContent::from_tool_output("ok"),
            })),
        };
        let tc = AssistantContent::ToolCall(ToolCall::new(
            "c1".to_string(),
            ToolFunction::new("bash".to_string(), serde_json::json!({"command": "ls"})),
        ));
        let expected = vec![
            RigMessage::User {
                content: OneOrMany::one(UserContent::Text(Text::new("go"))),
            },
            RigMessage::Assistant {
                id: None,
                content: OneOrMany::many(vec![
                    AssistantContent::Reasoning(Reasoning::new_with_signature(
                        "the model thought",
                        Some("sig-1".to_string()),
                    )),
                    AssistantContent::Text(Text::new("Let me look")),
                    tc,
                ])
                .expect("reasoning + text + tool call"),
            },
            tr,
            RigMessage::Assistant {
                id: None,
                content: OneOrMany::one(AssistantContent::Text(Text::new("Done"))),
            },
        ];

        let wire = StateManager::convert_history_to_rig(&rows, true, false, &dummy_store());
        assert_eq!(
            wire_json(&wire),
            wire_json(&expected),
            "gate open: [Reasoning, Text, ToolCall] in ONE Assistant message"
        );

        // With the Reasoning parts stripped, the wire equals the no-thinking
        // N1 shape.
        let stripped: Vec<RigMessage> = wire
            .into_iter()
            .map(|m| match m {
                RigMessage::Assistant { id, content } => {
                    let parts: Vec<AssistantContent> = content
                        .into_iter()
                        .filter(|c| !matches!(c, AssistantContent::Reasoning(_)))
                        .collect();
                    RigMessage::Assistant {
                        id,
                        content: OneOrMany::many(parts).expect("a non-reasoning part remains"),
                    }
                }
                other => other,
            })
            .collect();
        let expected_no_reasoning: Vec<RigMessage> = expected
            .into_iter()
            .map(|m| match m {
                RigMessage::Assistant { id, content } => {
                    let parts: Vec<AssistantContent> = content
                        .into_iter()
                        .filter(|c| !matches!(c, AssistantContent::Reasoning(_)))
                        .collect();
                    RigMessage::Assistant {
                        id,
                        content: OneOrMany::many(parts).expect("a non-reasoning part remains"),
                    }
                }
                other => other,
            })
            .collect();
        assert_eq!(
            wire_json(&stripped),
            wire_json(&expected_no_reasoning),
            "stripping Reasoning must leave the no-thinking shape"
        );
    }

    /// N3 — multiple tool calls in one response: one Asst[Text, TC c1,
    /// TC c2] followed by one User per result.
    #[test]
    fn n3_multiple_tool_calls_in_one_response_share_one_assistant_message() {
        use rig_core::completion::message::{
            AssistantContent, Message as RigMessage, Text, ToolCall, ToolFunction, ToolResult,
            ToolResultContent, UserContent,
        };
        use rig_core::one_or_many::OneOrMany;

        let mut a1 = ChatMessage::agent("Two of them".to_string());
        a1.response_id = Some(1);
        let mut tc1 = ChatMessage::tool_call("bash", r#"{"command":"ls"}"#, Some("c1".into()));
        tc1.response_id = Some(1);
        let mut tc2 = ChatMessage::tool_call("bash", r#"{"command":"pwd"}"#, Some("c2".into()));
        tc2.response_id = Some(1);
        let rows = vec![
            ChatMessage::user("go".to_string()),
            a1,
            tc1,
            tc2,
            ChatMessage::tool_result("bash", r#"{"command":"ls"}"#, "ok1", Some("c1".into())),
            ChatMessage::tool_result("bash", r#"{"command":"pwd"}"#, "ok2", Some("c2".into())),
        ];

        let tc = |id: &str, args: serde_json::Value| {
            AssistantContent::ToolCall(ToolCall::new(
                id.to_string(),
                ToolFunction::new("bash".to_string(), args),
            ))
        };
        let tr = |id: &str, output: &str| RigMessage::User {
            content: OneOrMany::one(UserContent::ToolResult(ToolResult {
                id: id.to_string(),
                call_id: None,
                content: ToolResultContent::from_tool_output(output),
            })),
        };
        let expected = vec![
            RigMessage::User {
                content: OneOrMany::one(UserContent::Text(Text::new("go"))),
            },
            RigMessage::Assistant {
                id: None,
                content: OneOrMany::many(vec![
                    AssistantContent::Text(Text::new("Two of them")),
                    tc("c1", serde_json::json!({"command": "ls"})),
                    tc("c2", serde_json::json!({"command": "pwd"})),
                ])
                .expect("text + two tool calls"),
            },
            tr("c1", "ok1"),
            tr("c2", "ok2"),
        ];

        assert_eq!(
            wire_json(&StateManager::convert_history_to_rig(
                &rows,
                false,
                false,
                &dummy_store()
            )),
            wire_json(&expected),
            "both tool calls ride the response's ONE Assistant message, then two TRs"
        );
    }

    /// N4 — rows with no `response_id` keep the legacy one-message-per-row
    /// shape (a no-regression pin: this output must NOT change).
    #[test]
    fn n4_rows_without_response_id_keep_the_one_message_per_row_shape() {
        use rig_core::completion::message::{
            AssistantContent, Message as RigMessage, Text, ToolCall, ToolFunction, ToolResult,
            ToolResultContent, UserContent,
        };
        use rig_core::one_or_many::OneOrMany;

        // No ids stamped — the legacy shape.
        let rows = vec![
            ChatMessage::user("go".to_string()),
            ChatMessage::agent("hi".to_string()),
            ChatMessage::tool_call("bash", r#"{"command":"ls"}"#, Some("c1".into())),
            ChatMessage::tool_result("bash", r#"{"command":"ls"}"#, "ok", Some("c1".into())),
        ];

        let expected = vec![
            RigMessage::User {
                content: OneOrMany::one(UserContent::Text(Text::new("go"))),
            },
            RigMessage::Assistant {
                id: None,
                content: OneOrMany::one(AssistantContent::Text(Text::new("hi"))),
            },
            RigMessage::Assistant {
                id: None,
                content: OneOrMany::one(AssistantContent::ToolCall(ToolCall::new(
                    "c1".to_string(),
                    ToolFunction::new("bash".to_string(), serde_json::json!({"command": "ls"})),
                ))),
            },
            RigMessage::User {
                content: OneOrMany::one(UserContent::ToolResult(ToolResult {
                    id: "c1".to_string(),
                    call_id: None,
                    content: ToolResultContent::from_tool_output("ok"),
                })),
            },
        ];

        assert_eq!(
            wire_json(&StateManager::convert_history_to_rig(
                &rows,
                true,
                false,
                &dummy_store()
            )),
            wire_json(&expected),
            "id-less rows stay one message per row, gate open or closed"
        );
    }

    /// N5 — an old MERGED row (`TC#1 · TR · A"N1\n\nF"#2`, the #294 shape)
    /// replays byte-exact: the merged text is ONE Text part, never split or
    /// rejoined.
    #[test]
    fn n5_legacy_merged_row_replays_byte_exact() {
        use rig_core::completion::message::{
            AssistantContent, Message as RigMessage, Text, ToolCall, ToolFunction, ToolResult,
            ToolResultContent, UserContent,
        };
        use rig_core::one_or_many::OneOrMany;

        let mut tc1 = ChatMessage::tool_call("bash", r#"{"command":"ls"}"#, Some("c1".into()));
        tc1.response_id = Some(1);
        let mut merged = ChatMessage::agent("N1\n\nF".to_string());
        merged.response_id = Some(2);
        let rows = vec![
            ChatMessage::user("go".to_string()),
            tc1,
            ChatMessage::tool_result("bash", r#"{"command":"ls"}"#, "ok", Some("c1".into())),
            merged,
        ];

        let expected = vec![
            RigMessage::User {
                content: OneOrMany::one(UserContent::Text(Text::new("go"))),
            },
            RigMessage::Assistant {
                id: None,
                content: OneOrMany::one(AssistantContent::ToolCall(ToolCall::new(
                    "c1".to_string(),
                    ToolFunction::new("bash".to_string(), serde_json::json!({"command": "ls"})),
                ))),
            },
            RigMessage::User {
                content: OneOrMany::one(UserContent::ToolResult(ToolResult {
                    id: "c1".to_string(),
                    call_id: None,
                    content: ToolResultContent::from_tool_output("ok"),
                })),
            },
            RigMessage::Assistant {
                id: None,
                content: OneOrMany::one(AssistantContent::Text(Text::new("N1\n\nF"))),
            },
        ];

        assert_eq!(
            wire_json(&StateManager::convert_history_to_rig(
                &rows,
                false,
                false,
                &dummy_store()
            )),
            wire_json(&expected),
            "the legacy merged row is ONE byte-exact Text part"
        );
    }

    /// N6 — an old blank Agent row carrying a `response_id` emits NO message.
    #[test]
    fn n6_blank_agent_row_with_id_emits_no_message() {
        use rig_core::completion::message::{Message as RigMessage, Text, UserContent};
        use rig_core::one_or_many::OneOrMany;

        let mut blank = ChatMessage::agent(String::new());
        blank.response_id = Some(1);
        let rows = vec![ChatMessage::user("go".to_string()), blank];

        let expected = vec![RigMessage::User {
            content: OneOrMany::one(UserContent::Text(Text::new("go"))),
        }];

        assert_eq!(
            wire_json(&StateManager::convert_history_to_rig(
                &rows,
                false,
                false,
                &dummy_store()
            )),
            wire_json(&expected),
            "a blank ids-bearing Agent row must not reach the wire"
        );
    }

    /// N7 — System rows never reach the resumption wire:
    /// `build_resumption_from_tail` after `…TC · TR · S"Context compacted"`
    /// prompts with User[TR] — not the System text — and the history carries
    /// no System text. (N7b below pins the `get_agent_history` half.)
    #[test]
    fn n7_system_rows_never_reach_the_wire() {
        use rig_core::completion::message::{
            AssistantContent, Message as RigMessage, Text, ToolCall, ToolFunction, UserContent,
        };
        use rig_core::one_or_many::OneOrMany;

        // …TC · TR · S.
        let sm = StateManager::new();
        sm.add_user_message("go".to_string());
        sm.add_tool_call(
            crate::ui::app_state::MessageSource::Human,
            None,
            "bash".to_string(),
            r#"{"command":"ls"}"#.to_string(),
            Some("c1".to_string()),
        );
        sm.add_tool_result(
            crate::ui::app_state::MessageSource::Human,
            "bash".to_string(),
            r#"{"command":"ls"}"#.to_string(),
            "ok".to_string(),
            Some("c1".to_string()),
        );
        sm.add_system_message("Context compacted: 5 → 2 messages, 3 compacted".to_string());

        let (prompt, history) = sm
            .build_resumption_from_tail()
            .expect("a resumption is available");
        assert!(
            matches!(
                &prompt,
                RigMessage::User { content }
                    if content.iter().any(|c| matches!(
                        c,
                        UserContent::ToolResult(tr) if tr.id == "c1"
                    ))
            ),
            "the resumption prompt must be the ToolResult, not the System text; prompt={prompt:?}"
        );
        assert!(
            !wire_json(&history).contains("Context compacted")
                && !wire_json(std::slice::from_ref(&prompt)).contains("Context compacted"),
            "no System text may reach the resumption wire; history={history:?}"
        );
        // The history itself is the faithful replay of the pre-tail rows.
        let expected_history = vec![
            RigMessage::User {
                content: OneOrMany::one(UserContent::Text(Text::new("go"))),
            },
            RigMessage::Assistant {
                id: None,
                content: OneOrMany::one(AssistantContent::ToolCall(ToolCall::new(
                    "c1".to_string(),
                    ToolFunction::new("bash".to_string(), serde_json::json!({"command": "ls"})),
                ))),
            },
        ];
        assert_eq!(
            wire_json(&history),
            wire_json(&expected_history),
            "the history is everything before the ToolResult, System row excluded"
        );
    }

    /// N7b — `get_agent_history` on `[.., U, S]` still strips the trailing
    /// User: a System row does not shield it (the user turn is the prompt,
    /// never history).
    #[test]
    fn n7b_system_row_does_not_shield_the_trailing_user_from_history() {
        let sm = StateManager::new();
        sm.add_user_message("q".to_string());
        sm.add_system_message("a note".to_string());
        assert!(
            sm.get_agent_history().is_empty(),
            "the trailing User is stripped even when a System row follows it"
        );
    }

    // ─── close_interrupted_tool_call (interrupted-tool-results design §5) ───

    /// b1 — the forensics shape: an orchestrator `delegate` call left in
    /// flight by a Stop, with the sub-agent's persisted work behind it. The
    /// helper must answer the orchestrator-lane tail with an INTERRUPTED
    /// result that quotes the sub-agent's LAST message only, leave the wire
    /// valid, and be idempotent (Stop then teardown). Persistence belongs to
    /// the caller's boundary, so this test snapshots explicitly.
    #[test]
    fn close_interrupted_tool_call_answers_orphan_delegate_in_orchestrator_lane() {
        use crate::storage::InMemoryStorage;
        use crate::ui::app_state::MessageRole;
        use rig_core::completion::message::{AssistantContent, Message as RigMessage};
        use std::sync::Arc;

        let storage: Arc<dyn ConversationStorage> = Arc::new(InMemoryStorage::new());
        let sm = StateManager::new_arc_with_storage(storage.clone());
        sm.ensure_boot_conversation(std::path::Path::new("."), "mock-model");

        // The forensics shape: the orchestrator's delegate call is in flight;
        // the sub-agent's rows are already persisted behind it.
        sm.add_user_message("Fix it".to_string());
        sm.add_tool_call(
            MessageSource::Human,
            None,
            "delegate".to_string(),
            r#"{"role":"junior"}"#.to_string(),
            Some("d1".to_string()),
        );
        sm.add_tool_call(
            MessageSource::SubAgent {
                role: "junior".into(),
            },
            None,
            "bash".to_string(),
            r#"{"command":"telegram send"}"#.to_string(),
            Some("s1".to_string()),
        );
        sm.add_tool_result(
            MessageSource::SubAgent {
                role: "junior".into(),
            },
            "bash".to_string(),
            r#"{"command":"telegram send"}"#.to_string(),
            "sent".to_string(),
            Some("s1".to_string()),
        );
        sm.add_assistant_message_sourced(
            MessageSource::SubAgent {
                role: "junior".into(),
            },
            "Telegram sent.".to_string(),
        );
        sm.add_assistant_message_sourced(
            MessageSource::SubAgent {
                role: "junior".into(),
            },
            "All steps complete. Finalizing todos:".to_string(),
        );
        // The sub-agent's own in-flight call — sub-agent lane, never
        // answered by the helper (orchestrator lane only).
        sm.add_tool_call(
            MessageSource::SubAgent {
                role: "junior".into(),
            },
            None,
            "todo".to_string(),
            r#"{"action":"add"}"#.to_string(),
            Some("s2".to_string()),
        );

        let before = sm.get_state().chat.messages.len();
        assert!(
            sm.close_interrupted_tool_call(),
            "the repair must report that it appended a row"
        );

        // Exactly one new row, at the end.
        let msgs = sm.get_state().chat.messages;
        assert_eq!(msgs.len(), before + 1, "exactly one synthesized row");
        let row = msgs.last().expect("the transcript is non-empty");
        assert_eq!(row.role, MessageRole::ToolResult);
        assert_eq!(row.call_id.as_deref(), Some("d1"));
        assert_eq!(row.tool_name.as_deref(), Some("delegate"));
        assert_eq!(
            row.source,
            MessageSource::Human,
            "the answer sits on the orchestrator lane (I2)"
        );
        let text = row.tool_result.as_deref().unwrap_or_default();
        assert!(
            text.starts_with("INTERRUPTED: the turn was stopped before `delegate` returned."),
            "got: {text}"
        );
        assert!(text.contains("sub-agent `junior`"), "got: {text}");
        assert!(
            text.contains("All steps complete. Finalizing todos:"),
            "the sub-agent's LAST message must be quoted; got: {text}"
        );
        assert!(
            !text.contains("Telegram sent."),
            "only the last sub-agent message is quoted; got: {text}"
        );

        // Persisted — the notice survives reload. The repair itself is
        // mutation-only; the controller's boundary (or /save) snapshots it.
        sm.save_conversation().expect("boundary save");
        let id = sm
            .get_current_conversation_id()
            .expect("boot conversation exists");
        let conv = storage.load(id).expect("conversation persists");
        assert!(
            conv.messages.iter().any(|m| {
                matches!(m, crate::conversation::Message::ToolResult { call_id, .. }
                    if call_id.as_deref() == Some("d1"))
            }),
            "the INTERRUPTED delegate result must be on disk"
        );

        // Wire: the delegate call is followed by its answer; no other
        // sub-agent text leaks onto the orchestrator wire.
        sm.add_user_message("continue".to_string());
        let history = sm.get_agent_history();
        assert_eq!(
            history.len(),
            3,
            "User + answered delegate pair; history={history:?}"
        );
        let tc_id = match &history[1] {
            RigMessage::Assistant { content, .. } => content
                .iter()
                .find_map(|c| match c {
                    AssistantContent::ToolCall(tc) => Some(tc.id.clone()),
                    _ => None,
                })
                .expect("the delegate ToolCall must be on the wire; history={history:?}"),
            other => panic!("expected the delegate ToolCall, got {other:?}"),
        };
        assert_eq!(tc_id, "d1");
        let wire = wire_json(&history);
        assert!(
            wire.contains("All steps complete"),
            "the answer must quote the sub-agent's last message; wire={wire}"
        );
        assert!(
            !wire.contains("Telegram sent."),
            "no other sub-agent text may reach the wire; wire={wire}"
        );

        // Idempotent: a second call (Stop then teardown) is a no-op.
        let count = sm.get_state().chat.messages.len();
        assert!(
            !sm.close_interrupted_tool_call(),
            "a second repair call must report no change"
        );
        assert_eq!(
            sm.get_state().chat.messages.len(),
            count,
            "the lane tail is now a ToolResult — the helper must not double-answer"
        );
    }

    /// b2 — the helper acts only when the orchestrator lane's TAIL is a
    /// ToolCall. Every other tail shape is a no-op, including a
    /// sub-agent-lane tail (sub-agent calls are never answered here).
    #[test]
    fn close_interrupted_tool_call_is_noop_unless_lane_tail_is_a_call() {
        // tail [User]
        let sm = StateManager::new_arc();
        sm.add_user_message("hi".to_string());
        let n = sm.get_state().chat.messages.len();
        sm.close_interrupted_tool_call();
        assert_eq!(
            sm.get_state().chat.messages.len(),
            n,
            "tail [User] must be a no-op"
        );

        // tail [User, Agent]
        let sm = StateManager::new_arc();
        sm.add_user_message("hi".to_string());
        sm.add_assistant_message("hello".to_string());
        let n = sm.get_state().chat.messages.len();
        sm.close_interrupted_tool_call();
        assert_eq!(
            sm.get_state().chat.messages.len(),
            n,
            "tail [User, Agent] must be a no-op"
        );

        // tail [User, TC c, TR c] — the pair is complete
        let sm = StateManager::new_arc();
        sm.add_user_message("hi".to_string());
        sm.add_tool_call(
            MessageSource::Human,
            None,
            "bash".to_string(),
            "{}".to_string(),
            Some("c".to_string()),
        );
        sm.add_tool_result(
            MessageSource::Human,
            "bash".to_string(),
            "{}".to_string(),
            "ok".to_string(),
            Some("c".to_string()),
        );
        let n = sm.get_state().chat.messages.len();
        sm.close_interrupted_tool_call();
        assert_eq!(
            sm.get_state().chat.messages.len(),
            n,
            "a complete pair must be a no-op"
        );

        // tail [] — empty transcript
        let sm = StateManager::new_arc();
        let n = sm.get_state().chat.messages.len();
        sm.close_interrupted_tool_call();
        assert_eq!(
            sm.get_state().chat.messages.len(),
            n,
            "an empty transcript must be a no-op"
        );

        // tail [TC(Human) c, TR(Human) c, TC(SubAgent) s] — the lane tail is
        // the completed pair; the sub-agent's in-flight call is never
        // answered by this helper.
        let sm = StateManager::new_arc();
        sm.add_tool_call(
            MessageSource::Human,
            None,
            "bash".to_string(),
            "{}".to_string(),
            Some("c".to_string()),
        );
        sm.add_tool_result(
            MessageSource::Human,
            "bash".to_string(),
            "{}".to_string(),
            "ok".to_string(),
            Some("c".to_string()),
        );
        sm.add_tool_call(
            MessageSource::SubAgent {
                role: "junior".into(),
            },
            None,
            "todo".to_string(),
            "{}".to_string(),
            Some("s".to_string()),
        );
        let n = sm.get_state().chat.messages.len();
        sm.close_interrupted_tool_call();
        assert_eq!(
            sm.get_state().chat.messages.len(),
            n,
            "a sub-agent-lane tail must be a no-op (orchestrator lane only)"
        );
    }

    // ── pause-subagents: StateManager sub-agent pause API ────────────────────
    //
    // These assert the contract the StateManager + gate must satisfy: the
    // pause/resume lifecycle, idempotency, and the guard's RAII cleanup
    // (clear slot + reset gate on drop).

    use crate::ui::app_state::{PauseState, SubAgentRun};

    /// request_pause with no sub-agent running is a no-op: the slot stays
    /// `None` and the gate is never asked to pause.
    #[test]
    fn request_pause_with_no_sub_agent_is_a_noop() {
        let sm = StateManager::new();
        sm.request_pause();

        assert_eq!(
            sm.get_state().sub_agent,
            None,
            "no sub-agent running → sub_agent must stay None"
        );
        assert!(
            !sm.pause_gate().is_pause_requested(),
            "no sub-agent running → gate must not have a pause requested"
        );
    }

    /// A non-pausable sub-agent ignores pause requests: state stays
    /// `Running` and the gate is never asked.
    #[test]
    fn request_pause_on_non_pausable_sub_agent_is_a_noop() {
        let sm = StateManager::new();
        let guard = sm.begin_sub_agent("researcher", false);
        sm.request_pause();

        let state = sm.get_state();
        assert_eq!(
            state.sub_agent,
            Some(SubAgentRun {
                role: "researcher".to_string(),
                pausable: false,
                pause: PauseState::Running,
            }),
            "non-pausable sub-agent must stay Running after request_pause"
        );
        assert!(
            !sm.pause_gate().is_pause_requested(),
            "non-pausable sub-agent → gate must not have a pause requested"
        );
        drop(guard);
    }

    /// The full pause/resume lifecycle for a pausable sub-agent:
    /// begin → Running; request_pause → Pausing + gate requested;
    /// resume → Running + gate not requested. request_pause twice and
    /// resume twice must be idempotent.
    #[test]
    fn pause_resume_lifecycle_is_idempotent() {
        let sm = StateManager::new();
        let guard = sm.begin_sub_agent("researcher", true);

        // begin_sub_agent stamps the slot as Running.
        assert_eq!(
            sm.get_state().sub_agent,
            Some(SubAgentRun {
                role: "researcher".to_string(),
                pausable: true,
                pause: PauseState::Running,
            })
        );

        // request_pause → Pausing + gate requested.
        sm.request_pause();
        assert_eq!(
            sm.get_state().sub_agent.as_ref().unwrap().pause,
            PauseState::Pausing,
            "request_pause must move the sub-agent to Pausing"
        );
        assert!(
            sm.pause_gate().is_pause_requested(),
            "request_pause must set the gate's pause request"
        );

        // request_pause twice → idempotent (still Pausing, gate still set).
        sm.request_pause();
        assert_eq!(
            sm.get_state().sub_agent.as_ref().unwrap().pause,
            PauseState::Pausing,
            "a second request_pause must be idempotent"
        );

        // resume → Running + gate not requested.
        sm.resume();
        assert_eq!(
            sm.get_state().sub_agent.as_ref().unwrap().pause,
            PauseState::Running,
            "resume must move the sub-agent back to Running"
        );
        assert!(
            !sm.pause_gate().is_pause_requested(),
            "resume must clear the gate's pause request"
        );

        // resume twice → idempotent (still Running, gate still clear).
        sm.resume();
        assert_eq!(
            sm.get_state().sub_agent.as_ref().unwrap().pause,
            PauseState::Running,
            "a second resume must be idempotent"
        );
        drop(guard);
    }

    /// Dropping the guard clears the sub-agent slot and resets the gate.
    /// A fresh begin_sub_agent afterwards starts in Running with the gate
    /// not requested (no stale pause request carried over).
    #[test]
    fn guard_drop_clears_sub_agent_and_resets_gate() {
        // `new_arc` sets `self_ref` so the guard's `Weak` can upgrade and
        // clear the slot on drop.
        let sm = StateManager::new_arc();
        {
            let guard = sm.begin_sub_agent("researcher", true);
            sm.request_pause();
            assert_eq!(
                sm.get_state().sub_agent.as_ref().unwrap().pause,
                PauseState::Pausing,
                "sanity: pause was requested before the guard drops"
            );
            drop(guard);
        }

        assert_eq!(
            sm.get_state().sub_agent,
            None,
            "dropping the guard must clear sub_agent to None"
        );
        assert!(
            !sm.pause_gate().is_pause_requested(),
            "dropping the guard must reset the gate (no stale pause request)"
        );

        // A fresh run starts clean: Running, gate not requested.
        let guard2 = sm.begin_sub_agent("reviewer", true);
        assert_eq!(
            sm.get_state().sub_agent,
            Some(SubAgentRun {
                role: "reviewer".to_string(),
                pausable: true,
                pause: PauseState::Running,
            }),
            "a fresh begin_sub_agent must start in Running"
        );
        assert!(
            !sm.pause_gate().is_pause_requested(),
            "a fresh begin_sub_agent must not inherit a stale pause request"
        );
        drop(guard2);
    }

    /// **Stop while paused** — the critical behavior: a sub-agent parked at
    /// the pause gate must be aborted promptly when the turn is cancelled
    /// (the Stop path: `request_stop_and_drain` cancels the per-turn token,
    /// and `process_message_internal`'s `select!` drops the turn's future),
    /// and the unwind must leave the session clean — `sub_agent` is `None`
    /// and the gate is neither parked nor requested — so the next delegation
    /// starts clean.
    ///
    /// Seam: the future the real turn drops owns both the
    /// [`SubAgentRunGuard`] (held by `DelegateTool::call` for the whole
    /// delegation) and the parked `checkpoint()` (the sub-agent's hook awaits
    /// the gate at the top of `on_completion_call`). We reproduce that
    /// future, park it, then cancel it through a `CancellationToken`
    /// `select!` exactly like the real turn does.
    #[tokio::test]
    async fn stop_while_parked_aborts_delegation_and_resets_state() {
        use std::time::{Duration, Instant};

        let sm = StateManager::new_arc();
        let gate = sm.pause_gate();

        // The turn's future: owns the guard, checkpoints like the sub-agent's
        // hook, and does work (the LLM call) between checkpoints. The work
        // ends when the test signals it — that signal is sent only after the
        // pause has been requested, so the second checkpoint is guaranteed to
        // see the request and park.
        let (work_done_tx, work_done_rx) = tokio::sync::oneshot::channel::<()>();
        let mut work_done_tx = Some(work_done_tx);
        let mut turn = Box::pin(async {
            let guard = sm.begin_sub_agent("researcher", true);
            gate.checkpoint().await; // first checkpoint — no pause yet
            let _ = work_done_rx.await; // sub-agent work (the LLM call)
            gate.checkpoint().await; // second checkpoint — parks (paused)
            drop(guard);
        });

        // Drive until in-flight, request a pause (what /pause does), end the
        // work, then drive until genuinely parked.
        loop {
            if gate.is_parked() {
                break;
            }
            if sm.get_state().sub_agent.is_some() && !gate.is_pause_requested() {
                sm.request_pause();
                if let Some(tx) = work_done_tx.take() {
                    tx.send(()).ok(); // the LLM call "returns"
                }
            }
            if tokio::time::timeout(Duration::from_millis(20), &mut turn)
                .await
                .is_ok()
            {
                panic!("the turn must not complete while parking");
            }
        }
        assert!(
            gate.is_parked(),
            "sanity: the checkpoint is genuinely parked"
        );

        // The park watcher mirrors the park onto the UI (Pausing → Paused).
        let mut waited = Duration::from_millis(0);
        while sm.get_state().sub_agent.as_ref().map(|run| run.pause) != Some(PauseState::Paused) {
            tokio::time::sleep(Duration::from_millis(1)).await;
            waited += Duration::from_millis(1);
            assert!(
                waited < Duration::from_secs(2),
                "the park watcher must mirror the park as Paused"
            );
        }

        // STOP — exactly what the real turn does: `select! { biased; _ =
        // cancel.cancelled() => Stopped, r = prompt }`. Cancelling the token
        // makes the cancel arm win and drops the turn's future — which owns
        // the parked checkpoint and the guard.
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        let started = Instant::now();
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {}
            _ = turn => panic!("a parked turn must not complete on Stop"),
        }
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "Stop must drop a parked turn promptly, took {:?}",
            started.elapsed()
        );

        // The unwind must leave the session clean for the next delegation.
        assert_eq!(
            sm.get_state().sub_agent,
            None,
            "Stop must clear the sub-agent slot"
        );
        assert!(
            !gate.is_pause_requested(),
            "Stop must reset the gate's pause request (not left 'requested')"
        );
        assert!(
            !gate.is_parked(),
            "Stop must clear the parked clock (not left 'parked')"
        );
        assert_eq!(
            gate.paused_total(),
            Duration::ZERO,
            "parked time must not leak into the next run's budget"
        );

        // The next delegation starts clean: Running, no stale request.
        let guard = sm.begin_sub_agent("reviewer", true);
        assert_eq!(
            sm.get_state().sub_agent,
            Some(SubAgentRun {
                role: "reviewer".to_string(),
                pausable: true,
                pause: PauseState::Running,
            }),
            "a fresh begin_sub_agent after Stop must start in Running"
        );
        assert!(
            !gate.is_pause_requested(),
            "a fresh begin_sub_agent after Stop must not inherit a stale request"
        );
        drop(guard);
    }

    // ── 0.24 cutover: `set_visible_tabs` / `set_catalog` ──────────────────
    //
    // The old profile-view pair (`profiles: Vec<String>` + `visible_tabs`)
    // collapsed into the catalogue (`set_catalog`) plus the tabs stamp.
    // `set_visible_tabs` writes `AppState.visible_tabs` in one lock
    // acquisition — the bound profile's `tabs`, server-computed,
    // replace-not-merge. (The profile axis of the old Layer C tests is now
    // `Selection` — pinned by the cutover cluster above.)

    /// A fresh `StateManager` starts with the view fields empty — the
    /// pre-session-build baseline ("empty is the no-profiles-configured
    /// baseline").
    #[test]
    fn fresh_state_manager_has_empty_view() {
        let sm = StateManager::new();
        assert_eq!(
            sm.get_state().catalog,
            Vec::<crate::config::resolve::ProfileInfo>::new()
        );
        assert_eq!(
            sm.get_state().selection,
            crate::config::resolve::Selection::default()
        );
        assert!(!sm.get_state().profile_pinned);
        assert_eq!(sm.get_state().visible_tabs, Vec::<String>::new());
    }

    /// `set_visible_tabs` lands in `AppState.visible_tabs` verbatim and
    /// publishes through the same `get_state()` read path as every other
    /// view — no separate "commit" step.
    #[test]
    fn set_visible_tabs_writes_app_state() {
        let sm = StateManager::new();
        sm.set_visible_tabs(vec!["session".to_string(), "todo".to_string()]);
        assert_eq!(
            sm.get_state().visible_tabs,
            vec!["session".to_string(), "todo".to_string()],
            "visible_tabs must land in AppState.visible_tabs verbatim"
        );
    }

    /// A later call REPLACES the previous set wholesale — no accumulation,
    /// no merge. Re-stamping after a reload must not leave a stale
    /// profile's tab set behind.
    #[test]
    fn set_visible_tabs_replaces_previous_view_wholesale() {
        let sm = StateManager::new();
        sm.set_visible_tabs(vec!["session".to_string(), "bash".to_string()]);
        sm.set_visible_tabs(vec!["session".to_string()]);
        assert_eq!(
            sm.get_state().visible_tabs,
            vec!["session".to_string()],
            "the second call must replace, not merge with, the first"
        );
    }

    /// `set_catalog` lands in `AppState.catalog` verbatim (repo first — the
    /// caller orders it) and is visible via `get_state()` immediately.
    #[test]
    fn set_catalog_writes_app_state() {
        use crate::config::file::TabColor;
        use crate::config::resolve::ProfileInfo;

        let sm = StateManager::new();
        sm.set_catalog(vec![
            ProfileInfo {
                name: "dev".to_string(),
                origin: "repo".to_string(),
                overrides_global: true,
                color: TabColor::derived("dev"),
                agents: Vec::new(),
                machine: None,
            },
            ProfileInfo {
                name: "default".to_string(),
                origin: "global".to_string(),
                overrides_global: false,
                color: TabColor::derived("default"),
                agents: Vec::new(),
                machine: None,
            },
        ]);
        let state = sm.get_state();
        assert_eq!(state.catalog.len(), 2);
        assert_eq!(state.catalog[0].name, "dev");
        assert_eq!(state.catalog[0].origin, "repo");
        assert_eq!(state.catalog[1].name, "default");
        assert_eq!(state.catalog[1].origin, "global");
    }

    // ── T6 — attachment turn building (file-uploads design §5.4 / §5.5) ────
    //
    // **Status: compile-fail until T5/T6 land.** Written against the locked
    // design interface:
    // - `crate::attachments::{UploadStore, Attachment, AttachmentKind,
    //   model_note}` (new module, §3.1/§5.1).
    // - `StateManager::with_uploads(store)` (§5.5).
    // - `user_content_from_chat_message(msg, supports_vision, store)` — the
    //   3-arg turn builder (§5.4), still a private free fn in this module.
    //
    // The turn-builder tests drive the private fn directly with a tempdir
    // store (deterministic, no SM state needed); the delete_conversation
    // test exercises the SM seam.

    use crate::attachments::{AttachmentKind, UploadStore, model_note};
    use crate::config::UploadsConfig;
    use crate::storage::FileStorage;
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use rig_core::completion::message::{DocumentSourceKind, ImageMediaType, UserContent};

    /// Minimal valid 1x1 PNG (same fixture as `tests/attachments_tests.rs`).
    fn t6_png_1x1() -> Vec<u8> {
        STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==")
            .expect("valid base64 fixture")
    }

    fn t6_limits() -> UploadsConfig {
        UploadsConfig {
            max_file_mb: 50,
            max_files: 10,
        }
    }

    #[tokio::test]
    async fn turn_vision_image_emits_image_part_and_note() {
        let tmp = tempfile::tempdir().unwrap();
        let store = UploadStore::new(tmp.path().to_path_buf(), t6_limits());
        let convo = Uuid::new_v4();
        let png = t6_png_1x1();
        let att = store
            .store(convo, "cat.png", &png[..])
            .await
            .expect("store the PNG");

        let msg = ChatMessage::user_with_attachments("what's this?".to_string(), vec![att.clone()]);
        let content = user_content_from_chat_message(&msg, true, &store);

        assert_eq!(
            content.len(),
            2,
            "vision + Image must be [Image, Text]: {content:?}"
        );
        let UserContent::Image(img) = content.first_ref() else {
            panic!("first part must be the image: {content:?}");
        };
        let DocumentSourceKind::Base64(b64) = &img.data else {
            panic!("the image must be base64 of the stored file, not a URL: {img:?}");
        };
        assert_eq!(
            STANDARD.decode(b64).expect("valid base64"),
            png,
            "the image part must be the stored file bytes"
        );
        assert_eq!(img.media_type, Some(ImageMediaType::PNG));

        let UserContent::Text(t) = content.last_ref() else {
            panic!("second part must be the text: {content:?}");
        };
        let expected = format!(
            "what's this?\n\n{}",
            model_note(&store, std::slice::from_ref(&att))
        );
        assert_eq!(
            t.text, expected,
            "the text part must be content + the fixed-format note"
        );
    }

    #[tokio::test]
    async fn turn_non_vision_image_is_text_only_with_note() {
        let tmp = tempfile::tempdir().unwrap();
        let store = UploadStore::new(tmp.path().to_path_buf(), t6_limits());
        let convo = Uuid::new_v4();
        let png = t6_png_1x1();
        let att = store
            .store(convo, "cat.png", &png[..])
            .await
            .expect("store the PNG");

        let msg = ChatMessage::user_with_attachments("what's this?".to_string(), vec![att.clone()]);
        let content = user_content_from_chat_message(&msg, false, &store);

        // No image part — the vision fallback is simply its absence.
        assert_eq!(
            content.len(),
            1,
            "non-vision must be [Text] only: {content:?}"
        );
        let UserContent::Text(t) = content.first_ref() else {
            panic!("the single part must be text: {content:?}");
        };
        let expected = format!(
            "what's this?\n\n{}",
            model_note(&store, std::slice::from_ref(&att))
        );
        assert_eq!(
            t.text, expected,
            "the note must still list the image (the model reads it as a file)"
        );
    }

    #[tokio::test]
    async fn turn_file_attachment_is_text_only_with_note() {
        let tmp = tempfile::tempdir().unwrap();
        let store = UploadStore::new(tmp.path().to_path_buf(), t6_limits());
        let convo = Uuid::new_v4();
        let att = store
            .store(convo, "spec.pdf", &b"%PDF-1.4 fake bytes"[..])
            .await
            .expect("store the PDF");
        assert_eq!(att.kind, AttachmentKind::File, "PDF must classify as File");

        let msg =
            ChatMessage::user_with_attachments("summarise this".to_string(), vec![att.clone()]);
        // Even on a vision model a File attachment never becomes an image part.
        let content = user_content_from_chat_message(&msg, true, &store);

        assert_eq!(content.len(), 1, "File must be [Text] only: {content:?}");
        let UserContent::Text(t) = content.first_ref() else {
            panic!("the single part must be text: {content:?}");
        };
        let expected = format!(
            "summarise this\n\n{}",
            model_note(&store, std::slice::from_ref(&att))
        );
        assert_eq!(t.text, expected);
    }

    #[tokio::test]
    async fn turn_deleted_image_file_skips_part_without_panic() {
        let tmp = tempfile::tempdir().unwrap();
        let store = UploadStore::new(tmp.path().to_path_buf(), t6_limits());
        let convo = Uuid::new_v4();
        let png = t6_png_1x1();
        let att = store
            .store(convo, "cat.png", &png[..])
            .await
            .expect("store the PNG");

        // The stored file vanishes after the fact (design §4.4 failure row).
        std::fs::remove_file(store.path(&att)).expect("delete the stored file");

        let msg = ChatMessage::user_with_attachments("what's this?".to_string(), vec![att.clone()]);
        // Must not panic: the image part is skipped with a warning…
        let content = user_content_from_chat_message(&msg, true, &store);

        assert_eq!(content.len(), 1, "deleted file → [Text] only: {content:?}");
        let UserContent::Text(t) = content.first_ref() else {
            panic!("the single part must be text: {content:?}");
        };
        // …and the note still lists the path, so the model can find the
        // (missing) file with its tools.
        let expected = format!(
            "what's this?\n\n{}",
            model_note(&store, std::slice::from_ref(&att))
        );
        assert_eq!(t.text, expected);
    }

    #[tokio::test]
    async fn turn_no_attachments_is_plain_text_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let store = UploadStore::new(tmp.path().to_path_buf(), t6_limits());

        let msg = ChatMessage::user("hello".to_string());
        let content = user_content_from_chat_message(&msg, true, &store);

        // Byte-identical to today: a single Text part, no note.
        assert_eq!(
            content.len(),
            1,
            "text-only must stay one part: {content:?}"
        );
        let UserContent::Text(t) = content.first_ref() else {
            panic!("the single part must be text: {content:?}");
        };
        assert_eq!(t.text, "hello");
    }

    #[tokio::test]
    async fn delete_conversation_removes_upload_dir() {
        let storage_dir = tempfile::tempdir().unwrap();
        let uploads_root = tempfile::tempdir().unwrap();
        let store = UploadStore::new(uploads_root.path().to_path_buf(), t6_limits());
        let mut sm = StateManager::new().with_uploads(store.clone());
        // Test seam: this module is a child of `state_manager`, so it may set
        // the private `storage` field directly (no public ctor takes both
        // storage and uploads; `with_uploads` consumes self before the Arc).
        sm.storage = Some(Arc::new(
            FileStorage::new(storage_dir.path().to_path_buf()).expect("file storage"),
        ));

        let id = Uuid::new_v4();
        let mut conv = Conversation::new(
            "doomed".into(),
            "mock".into(),
            "mock-model".into(),
            ".".into(),
        );
        conv.id = id;
        sm.storage
            .as_ref()
            .unwrap()
            .save(&conv)
            .expect("save the conversation");

        let png = t6_png_1x1();
        store
            .store(id, "cat.png", &png[..])
            .await
            .expect("store an upload under the conversation");
        let convo_dir = uploads_root.path().join(id.to_string());
        assert!(
            convo_dir.exists(),
            "the upload dir must exist before delete"
        );

        sm.delete_conversation(id).expect("delete must succeed");

        assert!(
            !convo_dir.exists(),
            "delete_conversation must remove <root>/<id> (best-effort store cleanup)"
        );
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// RED tests (selection-models plan §9.1, items 19–22): the selection's
// `subagent_models` must travel with the conversation — set, `/new`, `/load`
// and the resume peek all carry the alias map.
// ─────────────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod subagent_models_tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use super::StateManager;
    use crate::config::resolve::Selection;
    use crate::conversation::Conversation;
    use crate::storage::{ConversationStorage, InMemoryStorage};

    fn selection_with_overrides(map: BTreeMap<String, String>) -> Selection {
        Selection {
            profile: "dev".to_string(),
            agent: "team".to_string(),
            subagent_models: map,
        }
    }

    fn tester_opus() -> BTreeMap<String, String> {
        let mut map = BTreeMap::new();
        map.insert("tester".to_string(), "opus".to_string());
        map
    }

    /// `set_selection` writes the map onto the CURRENT conversation (persisted
    /// on the next save) and into the live mirror.
    #[test]
    fn set_selection_persists_subagent_models_on_conversation() {
        let sm = StateManager::new_arc();
        sm.create_conversation("a".into(), "prov".into(), "model".into(), String::new());

        let sel = selection_with_overrides(tester_opus());
        sm.set_selection(sel.clone());

        let conv = sm
            .get_current_conversation()
            .expect("a current conversation");
        assert_eq!(
            conv.subagent_models,
            tester_opus(),
            "the conversation carries the overrides"
        );
        assert_eq!(sm.selection(), sel, "the live mirror agrees");
    }

    /// `/new` (`create_conversation`) copies the selection's map onto the
    /// fresh conversation — "same team setup, fresh transcript".
    #[test]
    fn create_conversation_carries_subagent_models() {
        let sm = StateManager::new_arc();
        sm.set_selection(selection_with_overrides(tester_opus()));

        sm.create_conversation("b".into(), "prov".into(), "model".into(), String::new());
        let conv = sm
            .get_current_conversation()
            .expect("the minted conversation");
        assert_eq!(
            conv.subagent_models,
            tester_opus(),
            "the mint carries the overrides"
        );
        assert_eq!(
            sm.selection().subagent_models,
            tester_opus(),
            "the mirror still agrees after the mint"
        );
    }

    /// `/load` restores the saved map into the live selection.
    #[test]
    fn load_conversation_restores_subagent_models_into_selection() {
        let storage = Arc::new(InMemoryStorage::default());
        let sm = StateManager::new_arc_with_storage(storage.clone());

        let mut conv =
            Conversation::new("bound".into(), "prov".into(), "model".into(), String::new());
        conv.agent = Some("team".into());
        conv.profile = Some("dev".into());
        conv.subagent_models = tester_opus();
        let id = conv.id;
        storage.save(&conv).unwrap();

        sm.load_conversation(id).unwrap();
        assert_eq!(
            sm.selection().subagent_models,
            tester_opus(),
            "the loaded conversation's overrides resume in the selection"
        );
        assert_eq!(
            sm.get_state().selection.subagent_models,
            tester_opus(),
            "the AppState mirror carries them too"
        );
    }

    /// The resume peek includes the map (still `None` only when agent AND
    /// profile are both absent).
    #[test]
    fn peek_conversation_selection_includes_subagent_models() {
        let storage = Arc::new(InMemoryStorage::default());
        let sm = StateManager::new_arc_with_storage(storage.clone());

        let mut conv = Conversation::new(
            "peek-target".into(),
            "prov".into(),
            "model".into(),
            String::new(),
        );
        conv.agent = Some("team".into());
        conv.profile = Some("dev".into());
        conv.subagent_models = tester_opus();
        let id = conv.id;
        storage.save(&conv).unwrap();

        let peeked = sm
            .peek_conversation_selection(id)
            .expect("peek must succeed when storage is configured");
        assert_eq!(
            peeked,
            Some(selection_with_overrides(tester_opus())),
            "the peeked selection carries the saved overrides"
        );
    }
}

// ─── Two-stage Stop (TDD: written before the implementation) ────────────────
//
// Contract under test (design):
//   * 1st press while running  → `StopStep::Graceful`: sets `stop_pending`,
//     does NOT cancel the turn token, kills nothing.
//   * 2nd press                → `StopStep::Immediate(tally)`: today's abort
//     (`stop_turn_processes`), clears `stop_pending`.
//   * further presses / idle   → `StopStep::Noop`.
//   * Ollama (hookless) or a sub-agent that is Pausing/Paused → the first
//     press is already Immediate (no hook will ever honour the flag).
//   * `set_running(_)` (true AND false) clears `stop_pending`.
//   * `AppState.stop_pending` mirrors the flag so UIs can render it.
#[cfg(test)]
mod two_stage_stop_tests {
    use super::*;

    /// A manager with a running turn and nothing else — graceful is possible.
    fn running_sm() -> Arc<StateManager> {
        let sm = StateManager::new_arc();
        sm.set_running(true);
        sm
    }

    #[test]
    fn request_stop_idle_is_noop() {
        let sm = StateManager::new_arc();
        assert_eq!(sm.request_stop(), StopStep::Noop);
        assert!(!sm.stop_pending(), "an idle press must not arm a stop");
        assert!(!sm.get_state().stop_pending);
        assert!(
            !sm.turn_cancel_token().is_cancelled(),
            "an idle press must not cancel (and so poison) anything"
        );
    }

    #[test]
    fn request_stop_after_turn_ended_is_noop() {
        let sm = running_sm();
        sm.set_running(false);
        assert_eq!(sm.request_stop(), StopStep::Noop);
        assert!(!sm.stop_pending());
    }

    #[test]
    fn request_stop_first_press_is_graceful_and_does_not_cancel() {
        let sm = running_sm();
        let token = sm.turn_cancel_token();

        assert_eq!(sm.request_stop(), StopStep::Graceful);

        assert!(sm.stop_pending(), "a graceful press arms stop_pending");
        assert!(
            sm.get_state().stop_pending,
            "the AppState snapshot must mirror stop_pending for the UIs"
        );
        assert!(
            !token.is_cancelled(),
            "graceful must NOT cancel the turn token (the in-flight tool keeps running)"
        );
        assert!(
            sm.is_running(),
            "graceful leaves the turn running until the hook ends it"
        );
    }

    #[test]
    fn request_stop_graceful_does_not_kill_the_foreground_shell() {
        let sm = running_sm();
        sm.start_bash_panel("sleep 30".into(), 4242);
        let (stdin_tx, _stdin_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        sm.set_bash_stdin_tx(stdin_tx);

        assert_eq!(sm.request_stop(), StopStep::Graceful);

        assert!(
            !sm.get_state().bash_panel.is_idle(),
            "graceful must leave the running shell alone so it records its REAL result"
        );
        assert!(sm.has_active_bash_stdin());
    }

    #[test]
    fn request_stop_second_press_escalates_to_immediate() {
        let sm = running_sm();
        let token = sm.turn_cancel_token();
        assert_eq!(sm.request_stop(), StopStep::Graceful);

        let step = sm.request_stop();

        assert_eq!(
            step,
            StopStep::Immediate(StopTally::default()),
            "second press = today's abort; nothing was running in a shell"
        );
        assert!(token.is_cancelled(), "immediate cancels the turn token");
        assert!(
            !sm.stop_pending(),
            "escalation consumes the pending flag (it is now an abort)"
        );
        assert!(!sm.get_state().stop_pending);
    }

    #[test]
    fn request_stop_second_press_reports_the_killed_shell_in_the_tally() {
        let sm = running_sm();
        sm.start_bash_panel("sleep 30".into(), 4242);
        let (stdin_tx, _stdin_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        sm.set_bash_stdin_tx(stdin_tx);
        assert_eq!(sm.request_stop(), StopStep::Graceful);

        assert_eq!(
            sm.request_stop(),
            StopStep::Immediate(StopTally { shell: true })
        );
        assert!(
            sm.get_state().bash_panel.is_idle(),
            "immediate kills the shell"
        );
        assert!(!sm.has_active_bash_stdin());
    }

    #[test]
    fn request_stop_third_press_is_noop() {
        let sm = running_sm();
        assert_eq!(sm.request_stop(), StopStep::Graceful);
        assert!(matches!(sm.request_stop(), StopStep::Immediate(_)));

        assert_eq!(
            sm.request_stop(),
            StopStep::Noop,
            "the token is already cancelled — further presses do nothing"
        );
        assert_eq!(sm.request_stop(), StopStep::Noop);
        assert!(!sm.stop_pending(), "a no-op press must not re-arm the flag");
    }

    #[test]
    fn request_stop_after_plain_stop_turn_processes_is_noop() {
        // The old path (stop_turn_processes called directly) must also make
        // later presses no-ops: the token is already cancelled.
        let sm = running_sm();
        sm.stop_turn_processes();
        assert_eq!(sm.request_stop(), StopStep::Noop);
        assert!(!sm.stop_pending());
    }

    #[test]
    fn request_stop_ollama_degrades_to_immediate() {
        let sm = running_sm();
        sm.set_provider_name("ollama".into());
        let token = sm.turn_cancel_token();

        assert!(
            matches!(sm.request_stop(), StopStep::Immediate(_)),
            "Ollama is hookless: no hook would ever honour a graceful flag"
        );
        assert!(token.is_cancelled());
        assert!(!sm.stop_pending(), "no pending flag may be left behind");
    }

    #[test]
    fn request_stop_hooked_provider_is_graceful() {
        // Regression guard for the Ollama special case: any other provider
        // name keeps the two-stage behaviour.
        let sm = running_sm();
        sm.set_provider_name("openrouter".into());
        assert_eq!(sm.request_stop(), StopStep::Graceful);
    }

    #[test]
    fn request_stop_while_command_running_is_immediate() {
        // A slash command (/compact) has no hook boundary to stop gracefully
        // at, so a graceful flag would never be honoured. The FIRST press
        // must abort — otherwise it looks ignored until a second press.
        let sm = running_sm();
        sm.set_command_running(true);
        let token = sm.turn_cancel_token();

        assert_eq!(
            sm.request_stop(),
            StopStep::Immediate(StopTally::default()),
            "a command claims no graceful boundary: the first press must abort"
        );
        assert!(token.is_cancelled(), "the first press cancels the command");
        assert!(
            !sm.stop_pending(),
            "no graceful flag is armed for a command"
        );
    }

    #[test]
    fn request_stop_after_command_finishes_is_graceful_again() {
        // Control: the command gate is scoped to `command_running`, not a
        // permanent downgrade of the two-stage stop.
        let sm = running_sm();
        sm.set_command_running(true);
        sm.set_command_running(false);
        assert_eq!(sm.request_stop(), StopStep::Graceful);
    }

    #[test]
    fn request_stop_with_running_subagent_is_graceful() {
        // `delegate` counts as ONE orchestrator tool call: a sub-agent that
        // is actively Running is waited for.
        let sm = running_sm();
        let _guard = sm.begin_sub_agent("reviewer", true);
        assert_eq!(sm.request_stop(), StopStep::Graceful);
        assert!(sm.stop_pending());
    }

    #[test]
    fn request_stop_with_pausing_subagent_is_immediate() {
        let sm = running_sm();
        let _guard = sm.begin_sub_agent("reviewer", true);
        sm.request_pause();
        assert_eq!(
            sm.get_state().sub_agent.as_ref().map(|r| r.pause),
            Some(crate::ui::app_state::PauseState::Pausing),
            "sanity: the sub-agent is Pausing"
        );

        assert!(
            matches!(sm.request_stop(), StopStep::Immediate(_)),
            "a pausing sub-agent parks before its next boundary; the flag would never be seen"
        );
        assert!(!sm.stop_pending());
    }

    #[test]
    fn request_stop_with_parked_subagent_is_immediate() {
        let sm = running_sm();
        let _guard = sm.begin_sub_agent("reviewer", true);
        sm.request_pause();
        sm.set_sub_agent_pause(true); // the park watcher's transition
        assert_eq!(
            sm.get_state().sub_agent.as_ref().map(|r| r.pause),
            Some(crate::ui::app_state::PauseState::Paused),
            "sanity: the sub-agent is Paused"
        );

        let token = sm.turn_cancel_token();
        assert!(matches!(sm.request_stop(), StopStep::Immediate(_)));
        assert!(token.is_cancelled());
        assert!(!sm.stop_pending());
    }

    #[test]
    fn stop_pending_resets_on_set_running_false() {
        let sm = running_sm();
        assert_eq!(sm.request_stop(), StopStep::Graceful);
        assert!(sm.stop_pending());

        sm.set_running(false);

        assert!(!sm.stop_pending(), "turn end clears the flag");
        assert!(!sm.get_state().stop_pending);
    }

    #[test]
    fn stop_pending_resets_on_set_running_true() {
        // A pending flag must never leak into the NEXT turn, even if the
        // turn end was never observed (e.g. the loop restarted a turn).
        let sm = running_sm();
        assert_eq!(sm.request_stop(), StopStep::Graceful);

        sm.set_running(true);

        assert!(
            !sm.stop_pending(),
            "a fresh turn starts with no pending stop"
        );
        assert!(!sm.get_state().stop_pending);
        assert!(!sm.turn_cancel_token().is_cancelled());
    }

    #[test]
    fn next_turn_after_graceful_stop_can_be_stopped_again_gracefully() {
        let sm = running_sm();
        assert_eq!(sm.request_stop(), StopStep::Graceful);
        sm.set_running(false);
        sm.set_running(true);

        assert_eq!(
            sm.request_stop(),
            StopStep::Graceful,
            "the second turn's first press is graceful again"
        );
    }

    #[test]
    fn next_turn_after_immediate_stop_can_be_stopped_gracefully() {
        let sm = running_sm();
        assert_eq!(sm.request_stop(), StopStep::Graceful);
        assert!(matches!(sm.request_stop(), StopStep::Immediate(_)));
        sm.set_running(false);
        sm.set_running(true);

        assert_eq!(sm.request_stop(), StopStep::Graceful);
    }

    #[test]
    fn stop_turn_processes_is_unchanged_by_two_stage_stop() {
        // Byte-for-byte contract: the abort primitive itself neither reads nor
        // writes the pending flag's semantics — it still cancels and tallies.
        let sm = running_sm();
        sm.start_bash_panel("sleep 30".into(), 4242);
        let token = sm.turn_cancel_token();

        assert_eq!(sm.stop_turn_processes(), StopTally { shell: true });
        assert!(token.is_cancelled());
        assert_eq!(sm.stop_turn_processes(), StopTally::default(), "idempotent");
    }
}

// =========================================================================
// ─── orchestrator reply: faithful rows (ticket #294 rework) ────────────────
//
// Written FIRST against the locked design. `stage_prose` / `commit_reply` /
// `turn_prose` are being DELETED by the fix; the contract under test is
// `add_assistant_message` and the row the hook writes for it:
//   * `add_assistant_message(content)` is a NO-OP on blank (trim-empty)
//     content — never a blank orchestrator Agent row.
//   * Otherwise it pushes the content BYTE-IDENTICAL (no trim/join/dedupe),
//     stamped with the open response's id and claiming that response's
//     thinking blocks.
//   * The wire replays the row with its blocks: [Reasoning, Text].
#[cfg(test)]
mod orchestrator_reply_tests {
    use super::*;
    use crate::reasoning::ThinkingBlock;
    use crate::ui::app_state::MessageRole;

    /// SM-1 — blank (trim-empty) assistant text pushes no row.
    #[test]
    fn add_assistant_message_ignores_blank_text() {
        let sm = StateManager::new();
        let before = sm.get_state().chat.messages.len();
        sm.add_assistant_message("  ".to_string());
        sm.add_assistant_message(String::new());

        assert_eq!(
            sm.get_state().chat.messages.len(),
            before,
            "blank assistant text must push no row"
        );
    }

    /// SM-3 — a row appended while a response is open carries that
    /// response's thinking blocks, and the wire rebuild replays
    /// [Reasoning, Text].
    #[test]
    fn assistant_row_carries_the_open_response_thinking_and_wire_replays_reasoning_first() {
        let blocks = vec![ThinkingBlock::Thinking {
            text: "the model thought".to_string(),
            signature: "sig-1".to_string(),
        }];

        let sm = StateManager::new();
        sm.set_wire_reasoning(true);
        sm.add_user_message("q".to_string());
        sm.begin_response(blocks.clone());
        sm.add_assistant_message("x".to_string());
        let msgs = sm.get_state().chat.messages;
        let last = msgs.last().expect("the row exists");
        assert_eq!(last.role, MessageRole::Agent);
        assert_eq!(last.content, "x");
        assert_eq!(
            last.thinking, blocks,
            "the row carries the open response's blocks"
        );

        // Wire shape: [Reasoning, Text].
        use rig_core::completion::message::{AssistantContent, Message as RigMessage, Text};
        let history = sm.get_agent_history();
        let assistant = history
            .iter()
            .rev()
            .find_map(|m| match m {
                RigMessage::Assistant { content, .. } => Some(content),
                _ => None,
            })
            .expect("an assistant message is on the wire");
        let items: Vec<&AssistantContent> = assistant.iter().collect();
        assert_eq!(
            items.len(),
            2,
            "wire content is [Reasoning, Text], got {items:?}"
        );
        let first = items[0];
        assert!(
            matches!(first, AssistantContent::Reasoning(_)),
            "first wire item is the reasoning, got {first:?}"
        );
        match items[1] {
            AssistantContent::Text(t) => assert_eq!(t, &Text::new("x")),
            other => panic!("second wire item must be the text, got {other:?}"),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// PR-B §9.2: turn-end feed on the StateManager.
//
// Written BEFORE the implementation: `begin_turn`/`end_turn` exist as TDD
// stubs that only flip `is_running` and publish nothing, so every test that
// expects a `TurnEnd` on the channel is RED for the right reason (no
// publisher), while the negative tests (nothing to publish) are already
// green. The `#[cfg(test)] use` above the tests module is unchanged — these
// tests live in the existing `mod tests` scope.
// ─────────────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod turn_end_tests {
    use super::*;
    use crate::notify::{TurnEnd, TurnOutcome, TurnSource};
    use crate::storage::InMemoryStorage;
    use tokio::sync::broadcast;

    fn sm_with_channel() -> (Arc<StateManager>, broadcast::Receiver<TurnEnd>) {
        let storage: Arc<dyn ConversationStorage> = Arc::new(InMemoryStorage::new());
        let sm = StateManager::new_arc_for_session(
            Some(storage),
            crate::attachments::UploadStore::new(
                std::env::temp_dir().join("peakbot-test-uploads"),
                crate::config::UploadsConfig::default(),
            ),
            Some(crate::notify::turn_end_channel()),
        );
        let tx = sm.turn_ends.clone().expect("channel wired");
        (sm, tx.subscribe())
    }

    fn no_events(rx: &mut broadcast::Receiver<TurnEnd>) {
        assert!(
            rx.try_recv().is_err(),
            "no TurnEnd must be on the channel (got: {:?})",
            rx.try_recv().ok()
        );
    }

    /// I1: one `TurnEnd` per begun turn, carrying the current convo id, the
    /// turn's source and the outcome — and then nothing.
    #[tokio::test]
    async fn end_turn_publishes_one_event_with_convo_and_source() {
        let (sm, mut rx) = sm_with_channel();
        sm.ensure_boot_conversation(std::path::Path::new("."), "mock-model");
        let convo = sm.get_current_conversation_id().expect("boot conversation");

        sm.begin_turn(TurnSource::Background);
        sm.end_turn(TurnOutcome::Stopped);

        let ev = rx
            .try_recv()
            .expect("begin_turn + end_turn must publish exactly one event");
        assert_eq!(ev.convo, convo, "the event names the current conversation");
        assert_eq!(ev.source, TurnSource::Background);
        assert_eq!(ev.outcome, TurnOutcome::Stopped);
        no_events(&mut rx);
    }

    /// I2: a consumer reacting by reading state sees the turn already ended
    /// when the event arrives.
    #[tokio::test]
    async fn end_turn_clears_running_before_publishing() {
        let (sm, mut rx) = sm_with_channel();
        sm.ensure_boot_conversation(std::path::Path::new("."), "mock-model");
        let sm2 = sm.clone();
        let probe = tokio::spawn(async move {
            let ev = rx
                .recv()
                .await
                .expect("the event arrives (and the probe never deadlocks)");
            (ev, sm2.is_running())
        });
        sm.begin_turn(TurnSource::User);
        assert!(sm.is_running(), "begin_turn opens the turn");
        sm.end_turn(TurnOutcome::Ok);
        let (ev, running) = tokio::time::timeout(std::time::Duration::from_secs(10), probe)
            .await
            .expect("the subscriber receives the event within 10s")
            .expect("subscriber task alive");
        assert!(!running, "is_running is false at receipt (state first, I2)");
        assert_eq!(ev.outcome, TurnOutcome::Ok);
    }

    /// Models a panic during a command: `set_running` without a begun turn —
    /// `end_turn` clears the flag and publishes nothing.
    #[tokio::test]
    async fn end_turn_without_begin_publishes_nothing() {
        let (sm, mut rx) = sm_with_channel();
        sm.set_running(true);
        sm.end_turn(TurnOutcome::Error);
        assert!(!sm.is_running(), "end_turn always clears the running flag");
        no_events(&mut rx);
    }

    /// Commands and tests flip `set_running` directly: that must never emit.
    #[tokio::test]
    async fn set_running_alone_never_publishes() {
        let (sm, mut rx) = sm_with_channel();
        sm.set_running(true);
        sm.set_running(false);
        no_events(&mut rx);
    }

    /// A bare SM (no sender) survives begin/end: no panic, nothing to observe.
    #[test]
    fn no_sender_means_no_publish_and_no_panic() {
        let sm = StateManager::new_arc();
        sm.begin_turn(TurnSource::User);
        assert!(sm.is_running());
        sm.end_turn(TurnOutcome::Ok);
        assert!(!sm.is_running());
    }

    /// Q1 pinned: the event's title is `Conversation.title` as-is — the
    /// provisional (opening-message) title on the first turn.
    #[tokio::test]
    async fn title_is_the_conversation_title() {
        let (sm, mut rx) = sm_with_channel();
        sm.ensure_boot_conversation(std::path::Path::new("."), "mock-model");
        sm.add_user_message("hello world".to_string());
        let expected = sm
            .get_current_conversation()
            .expect("current conversation")
            .title
            .clone()
            .expect("add_user_message stamps the provisional title");
        sm.begin_turn(TurnSource::User);
        sm.end_turn(TurnOutcome::Ok);
        let ev = rx.try_recv().expect("one event");
        assert_eq!(
            ev.title,
            Some(expected),
            "title is the conversation title, as-is"
        );
    }
}
