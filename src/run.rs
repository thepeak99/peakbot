//! The pure contract of `peakbot run` (NIGERO plan T2): result types,
//! prompt/selection validation, transcript extraction, usage projection,
//! exit-code mapping, and the single-line JSON writer — plus the driver
//! half (T7): [`TurnEnding`], [`run_one_prompt`], [`shutdown_signal`] and
//! [`build_result`]. The CLI wiring in `main.rs` is the remaining task
//! (T8).

use serde::Serialize;
use std::collections::BTreeMap;
use std::future::Future;
use std::io::{self, Write};
use std::sync::Arc;
use uuid::Uuid;

use crate::UiAction;
use crate::config::{Catalog, Origin, Selection};
use crate::hooks::SessionStats;
use crate::notify::{TurnEnd, TurnOutcome, TurnSource};
use crate::state::StateManager;
use crate::ui::app_state::{AppState, MessageRole};
use tokio::sync::{broadcast, broadcast::error::RecvError, mpsc::UnboundedSender};

/// Result JSON schema version, locked at 1.
pub const RESULT_VERSION: u32 = 1;

/// Usage for one run: cumulative tokens and total cost across every request
/// of the conversation (all lanes, all requests) — see [`project_usage`].
#[derive(Debug, Clone, Serialize)]
pub struct RunUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
}

/// The outcome of one run. The tag is flattened into the result object so
/// that `response` exists only on `ok` and `error` only on `error` —
/// invalid combinations cannot be serialized.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum RunOutcome {
    Ok { response: Option<String> },
    Error { error: String },
    Stopped,
}

/// The single-line JSON result written to stdout by `peakbot run`.
#[derive(Debug, Clone, Serialize)]
pub struct RunResult {
    pub v: u32,
    pub conversation_id: Uuid,
    pub usage: RunUsage,
    #[serde(flatten)]
    pub outcome: RunOutcome,
}

/// Validate a prompt: trim-empty is rejected, everything else is returned
/// verbatim. The check is trim-EMPTY, not trim-normalize — leading/trailing
/// whitespace and newlines survive byte for byte.
pub fn validate_prompt(prompt: &str) -> Result<String, String> {
    if prompt.trim().is_empty() {
        Err("prompt must not be empty or whitespace only".to_string())
    } else {
        Ok(prompt.to_string())
    }
}

/// Resolve the `(profile, agent)` a run uses, with the existing catalog
/// semantics: a pin names a global local profile (remotes are refused), the
/// default is the first local profile, and the agent resolves inside the
/// selected profile — defaulting to its first. Unknown names are hard
/// errors, never a silent fallback.
pub fn resolve_selection(
    catalog: &Catalog,
    pin: Option<&str>,
    agent: Option<&str>,
) -> Result<Selection, String> {
    let profile = match pin {
        Some(pin) => {
            if catalog.remote(pin).is_some() {
                return Err(format!("--profile can't pin a remote profile ('{pin}')"));
            }
            let profile = catalog
                .iter()
                .find(|p| p.name == pin && matches!(p.origin, Origin::Global))
                .cloned();
            let Some(profile) = profile else {
                let configured: Vec<&str> = catalog
                    .iter()
                    .filter(|p| matches!(p.origin, Origin::Global))
                    .map(|p| p.name.as_str())
                    .collect();
                return Err(format!(
                    "--profile '{pin}': unknown profile. Configured profiles: {}",
                    configured.join(", ")
                ));
            };
            profile
        }
        None => catalog.iter().next().cloned().ok_or_else(|| {
            "config.yaml has no local profile — remote profiles open in the web UI".to_string()
        })?,
    };

    let agent_index = match agent {
        Some(agent) => profile
            .agents
            .iter()
            .position(|a| a.main.name == agent)
            .ok_or_else(|| format!("profile '{}' has no agent '{}'", profile.name, agent))?,
        None => 0,
    };

    Ok(Selection {
        profile: profile.name.clone(),
        agent: profile.agents[agent_index].main.name.clone(),
        subagent_models: BTreeMap::new(),
    })
}

/// The current turn's reply: reverse scan of the transcript, skipping
/// sub-agent-lane rows and Background user rows, stopping at the latest
/// Human user row, returning the first orchestrator Agent row verbatim — or
/// `None` when the turn produced no orchestrator prose.
///
/// The Human user row is the turn boundary. Background user rows are not: a
/// synthetic `[bg output]` turn can land in the tiny window after `end_turn`,
/// before teardown, and must not hide the reply.
pub fn extract_response(state: &AppState) -> Option<String> {
    for msg in state.chat.messages.iter().rev() {
        if !msg.source.is_orchestrator_lane() {
            continue;
        }
        match msg.role {
            MessageRole::User if msg.source.is_human() => return None,
            MessageRole::User => continue, // background user row: skip, not a boundary
            MessageRole::Agent => return Some(msg.content.clone()),
            _ => {}
        }
    }
    None
}

/// The current turn's error: the first orchestrator-lane System row starting
/// with `❌` after the latest Human user row, else `"turn failed"`. The
/// post-turn `⏱ worked for …` row cannot match, and sub-agent rows never
/// count.
pub fn extract_turn_error(state: &AppState) -> String {
    let messages = &state.chat.messages;
    // Current turn = everything after the latest Human user row. Background
    // user rows are not boundaries; with no Human row, the whole transcript
    // is the turn.
    let start = messages
        .iter()
        .rposition(|m| m.role == MessageRole::User && m.source.is_human())
        .map_or(0, |idx| idx + 1);
    for msg in &messages[start..] {
        if msg.source.is_orchestrator_lane()
            && msg.role == MessageRole::System
            && msg.content.starts_with('❌')
        {
            return msg.content.clone();
        }
    }
    "turn failed".to_string()
}

/// Project the session stats onto a run's [`RunUsage`]: cumulative tokens
/// across ALL requests and lanes, plus total cost. Never the flat
/// `total_input_tokens` / `total_output_tokens` fields — those hold the
/// LAST request's values, not the run's totals.
pub fn project_usage(stats: &SessionStats) -> RunUsage {
    RunUsage {
        input_tokens: stats.cumulative_input_tokens(),
        output_tokens: stats.cumulative_output_tokens(),
        cost_usd: stats.total_cost,
    }
}

/// The process exit code for a run outcome: `0` for ok (even a blank
/// reply), `1` for a failed turn, `3` for stopped by signal.
pub fn exit_code(outcome: &RunOutcome) -> i32 {
    match outcome {
        RunOutcome::Ok { .. } => 0,
        RunOutcome::Error { .. } => 1,
        RunOutcome::Stopped => 3,
    }
}

/// Serialize the result and write it to `out` as exactly one compact JSON
/// line, newline-terminated, in a single write. The whole result is built in
/// memory first so the stream never carries a partial line; serde and IO
/// failures both surface as `io::Error`.
pub fn write_result(result: &RunResult, out: &mut impl Write) -> io::Result<()> {
    let mut line = serde_json::to_string(result).map_err(io::Error::other)?;
    line.push('\n');
    out.write_all(line.as_bytes())?;
    out.flush()
}

// ─────────────────────────────────────────────────────────────────────────────
// The driver (NIGERO T7): one prompt in, one settling [`TurnEnding`] out.
// ─────────────────────────────────────────────────────────────────────────────

/// How [`run_one_prompt`] settled. The driver NEVER infers completion from
/// `is_running`/`is_final` — only the matching `TurnEnd` event yields
/// `Ended`; the other variants say why no such event was ever seen.
#[derive(Debug, PartialEq)]
pub enum TurnEnding {
    /// The conversation's user-source `TurnEnd` arrived; carries its
    /// outcome (Ok / Error / Stopped).
    Ended(TurnOutcome),
    /// The `SendPrompt` send failed — the prompt never became a turn
    /// (the run loop's action channel is closed).
    NotStarted,
    /// The turn-end feed closed before a matching event arrived.
    ChannelClosed,
}

/// Drive exactly one user turn: send the prompt as a literal
/// `UiAction::SendPrompt` (no slash classification, no attachments), then
/// settle on the `TurnEnd` matching BOTH `conversation_id` and
/// [`TurnSource::User`] — other conversations' and background turns' events
/// are ignored, `Lagged` continues, `Closed` yields [`TurnEnding::ChannelClosed`].
///
/// `stop` is the caller's shutdown-signal future. On its first completion
/// the stop is *armed*, not applied: `begin_turn` re-mints a fresh
/// cancellation token on every turn start (D-D I1), so a cancel fired
/// before the turn begins would land on the idle token and be discarded.
/// The arming therefore starts a branch that waits for the turn to exist
/// and then calls [`StateManager::stop_turn_processes`] exactly once — and
/// the feed branch stays live throughout, so a turn that outruns the wait
/// still settles. The event, never the signal, decides the ending.
///
/// `action_sender` is BORROWED: no clone outlives the send, so dropping the
/// session's sender after this returns still lets the run loop exit.
pub async fn run_one_prompt(
    sm: &Arc<StateManager>,
    action_sender: &UnboundedSender<UiAction>,
    turn_rx: &mut broadcast::Receiver<TurnEnd>,
    conversation_id: Uuid,
    prompt: String,
    stop: impl Future<Output = ()>,
) -> TurnEnding {
    if action_sender.send(UiAction::SendPrompt(prompt)).is_err() {
        return TurnEnding::NotStarted;
    }
    let mut stop = std::pin::pin!(stop);
    let mut stop_armed = false;
    let mut stop_applied = false;
    loop {
        tokio::select! {
            biased;
            // The event branch first: an actual TurnEnd outranks an
            // already-ready stop signal — the event is the truth.
            received = turn_rx.recv() => match received {
                Ok(turn_end)
                    if turn_end.convo == conversation_id
                        && turn_end.source == TurnSource::User =>
                {
                    return TurnEnding::Ended(turn_end.outcome);
                }
                // Another conversation's turn, a background turn, or lag —
                // keep waiting for THIS conversation's user turn.
                Ok(_) | Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => return TurnEnding::ChannelClosed,
            },
            _ = &mut stop, if !stop_armed => {
                stop_armed = true;
            }
            _ = wait_for_turn(sm), if stop_armed && !stop_applied => {
                sm.stop_turn_processes();
                stop_applied = true;
            }
        }
    }
}

/// Resolves once a turn is running. A stop armed before the turn begins
/// must not cancel the idle token — `begin_turn` re-mints on every start,
/// so the cancel would be discarded and the turn would run to completion.
async fn wait_for_turn(sm: &StateManager) {
    while !sm.is_running() {
        tokio::task::yield_now().await;
    }
}

/// Resolves on the first shutdown signal: Ctrl+C everywhere, plus SIGTERM
/// on Unix. No internal timeout — the caller owns wall-clock.
pub async fn shutdown_signal() {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            // Unregisterable SIGTERM degrades to Ctrl+C-only rather
            // than panicking the run.
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

/// Assemble the process's single JSON result from the settled ending. The
/// CLI calls this only AFTER `session.shutdown().await`, so the transcript
/// and stats are final. Usage comes from [`project_usage`] over
/// [`StateManager::get_stats`] — cumulative totals across every request and
/// lane, never AppState's last-request fields.
pub fn build_result(sm: &StateManager, conversation_id: Uuid, ending: TurnEnding) -> RunResult {
    let usage = project_usage(&sm.get_stats());
    let outcome = match ending {
        TurnEnding::Ended(TurnOutcome::Ok) => RunOutcome::Ok {
            response: extract_response(&sm.get_state()),
        },
        TurnEnding::Ended(TurnOutcome::Error) => RunOutcome::Error {
            error: extract_turn_error(&sm.get_state()),
        },
        TurnEnding::Ended(TurnOutcome::Stopped) => RunOutcome::Stopped,
        TurnEnding::NotStarted => RunOutcome::Error {
            error: "the prompt never started a turn: the session's action channel is closed"
                .to_string(),
        },
        TurnEnding::ChannelClosed => RunOutcome::Error {
            error: "the turn-end feed closed before this conversation's user turn ended"
                .to_string(),
        },
    };
    RunResult {
        v: RESULT_VERSION,
        conversation_id,
        usage,
        outcome,
    }
}
