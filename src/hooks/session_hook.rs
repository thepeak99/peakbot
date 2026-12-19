//! Session hook for PeakBot.
//!
//! This module provides a PromptHook that emits events for tracking agent activity.
//! Events are streamed to handlers via async channels.

use anyhow::{Result, anyhow};
use chrono::Utc;
use rig_core::agent::{
    HookAction, InvalidToolCallContext, InvalidToolCallHookAction, PromptHook, ToolCallHookAction,
};
use rig_core::completion::message::AssistantContent;
use rig_core::completion::{CompletionModel, CompletionResponse, message::Message};
use rig_core::one_or_many::OneOrMany;
use serde::Deserialize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::mpsc;

use crate::hooks::events::AgentEvent;
use crate::hooks::events::SourcedEvent;
use crate::hooks::events::TokenUsage as EventTokenUsage;
use crate::ui::app_state::MessageSource;

/// `PromptCancelled` reason for a graceful (first-press) Stop.
pub const STOP_REASON: &str = "stop";

/// Tool result recorded for a call the model requested after a graceful Stop.
const SKIPPED_BY_STOP: &str = "Skipped: stopped by user before this tool ran.";

/// Pricing information for a model (cost per token)
#[derive(Clone, Debug)]
pub struct ModelPricing {
    /// Cost per input token (USD)
    pub input_per_token: f64,
    /// Cost per output token (USD)
    pub output_per_token: f64,
}

impl Default for ModelPricing {
    fn default() -> Self {
        // Default to Claude 3.7 Sonnet pricing (approx $3.00/M input, $15.00/M output)
        Self {
            input_per_token: 0.000003,
            output_per_token: 0.000015,
        }
    }
}

/// Statistics for a single API request
#[derive(Clone, Debug)]
pub struct RequestStats {
    /// Number of input tokens in this request
    pub input_tokens: u64,
    /// Number of output tokens in this request
    pub output_tokens: u64,
    /// Cost of this request in USD
    pub cost: f64,
}

/// One bucket per lane label (`"orchestrator"` or a sub-agent role). Every
/// field accumulates — unlike the flat totals, whose input/output are the last
/// request's. A lane's question is "what did this agent consume over the whole
/// session", not "how big was its last context".
#[derive(Clone, Debug, Default)]
pub struct LaneStats {
    /// Input tokens summed across every request on this lane.
    pub input_tokens: u64,
    /// Output tokens summed across every request on this lane.
    pub output_tokens: u64,
    /// API calls made on this lane.
    pub api_calls: u64,
    /// Accumulated cost (USD) on this lane.
    pub cost: f64,
}

/// Accumulated session statistics
///
/// NOTE: `total_input_tokens` and `total_output_tokens` are OVERWRITTEN per
/// request (not accumulated). They reflect the LAST request's token counts.
/// This mirrors rig's per-request usage reporting where input_tokens is the
/// full context size sent to the LLM. For the true cumulative sum across all
/// requests, use `cumulative_input_tokens()`.
#[derive(Clone, Debug, Default)]
pub struct SessionStats {
    /// Input tokens from the LAST request (overwritten, not accumulated)
    pub total_input_tokens: u64,
    /// Output tokens from the LAST request (overwritten, not accumulated)
    pub total_output_tokens: u64,
    /// Total number of API calls
    pub total_api_calls: u64,
    /// Total cost in USD
    pub total_cost: f64,
    /// Per-request history for debugging
    requests: Vec<RequestStats>,
    /// Per-lane breakdown, keyed by lane label. Empty until the
    /// first lane-attributed request; the flat totals above are the
    /// authoritative grand total and are never derived from this map.
    lanes: std::collections::HashMap<String, LaneStats>,
    /// Input tokens of the last orchestrator-lane request.
    /// The compaction gate reads this; a sub-agent's request must not move it.
    /// `None` = no reading yet (gate falls through to the message-count heuristic).
    /// Deliberately NOT derived from `lanes`: that map is display state for
    /// `/stats`, and the compaction loop-guard has to zero this without lying
    /// to the user about what the orchestrator's last request cost.
    last_orchestrator_input_tokens: Option<u64>,
    /// Bumped by every wholesale invalidation of the gate reading
    /// (`clear_last_input_tokens`, `reset`, `restore`). A usage event stamped
    /// with an OLDER generation is a pre-compaction (or pre-reset) reading:
    /// it still books tokens/cost honestly, but must not move the gate.
    compaction_generation: u64,
}

impl SessionStats {
    /// Create a new empty SessionStats
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a request's stats to the session, attributed to a lane.
    ///
    /// Token counts (input/output) are overwritten per request — only the most recent
    /// request's token usage is tracked. This mirrors rig's per-request usage reporting.
    /// API call count and total cost accumulate across all requests. The lane's
    /// bucket accumulates everything, tokens included.
    ///
    /// `generation` is the compaction generation live when this request's
    /// response was seen (the hook stamps it at that instant). Only a reading
    /// from the CURRENT generation may move the orchestrator gate — a usage
    /// event for a pre-compaction request must not resurrect the meter the
    /// compaction just cleared.
    pub fn add_request(&mut self, lane: &str, input: u64, output: u64, cost: f64, generation: u64) {
        self.total_input_tokens = input;
        self.total_output_tokens = output;
        self.total_api_calls += 1;
        self.total_cost += cost;
        self.requests.push(RequestStats {
            input_tokens: input,
            output_tokens: output,
            cost,
        });

        let bucket = self.lanes.entry(lane.to_string()).or_default();
        bucket.input_tokens += input;
        bucket.output_tokens += output;
        bucket.api_calls += 1;
        bucket.cost += cost;

        if lane == crate::ui::app_state::ORCHESTRATOR_LANE
            && generation >= self.compaction_generation
        {
            self.last_orchestrator_input_tokens = Some(input);
        }
    }

    /// The compaction generation this stats object currently accepts —
    /// the stamp a live request must carry to move the orchestrator gate.
    pub fn compaction_generation(&self) -> u64 {
        self.compaction_generation
    }

    /// Per-lane breakdown, sorted with `"orchestrator"` first then roles
    /// alphabetically — a stable order for the `/stats` breakdown.
    pub fn lanes_sorted(&self) -> Vec<(String, LaneStats)> {
        let mut rows: Vec<(String, LaneStats)> = self
            .lanes
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        rows.sort_by(|a, b| match (a.0.as_str(), b.0.as_str()) {
            ("orchestrator", "orchestrator") => std::cmp::Ordering::Equal,
            ("orchestrator", _) => std::cmp::Ordering::Less,
            (_, "orchestrator") => std::cmp::Ordering::Greater,
            (x, y) => x.cmp(y),
        });
        rows
    }

    /// Get a summary string of the session stats
    pub fn summary(&self) -> String {
        format!(
            "Total API Calls: {}\nTotal Input Tokens: {}\nTotal Output Tokens: {}\nTotal Tokens: {}\nTotal Cost: ${:.4}",
            self.total_api_calls,
            self.total_input_tokens,
            self.total_output_tokens,
            self.total_input_tokens + self.total_output_tokens,
            self.total_cost
        )
    }

    /// Format stats for a single request with running total
    pub fn format_per_request(&self, input: u64, output: u64, cost: f64) -> String {
        format!(
            "[Tokens: {} in / {} out | Cost: ${:.4} | Total: ${:.4}]",
            input, output, cost, self.total_cost
        )
    }

    /// Reset all statistics
    ///
    /// Also clears the orchestrator gate reading and bumps the generation:
    /// a fresh conversation starts with no live reading, and any usage event
    /// still in flight from the retired conversation is stamped with the old
    /// generation, so it can't seed the new conversation's meter or gate.
    pub fn reset(&mut self) {
        self.total_input_tokens = 0;
        self.total_output_tokens = 0;
        self.total_api_calls = 0;
        self.total_cost = 0.0;
        self.requests.clear();
        self.lanes.clear();
        self.last_orchestrator_input_tokens = None;
        self.compaction_generation += 1;
    }

    /// Restore stats from a persisted snapshot (e.g. after `/load`).
    ///
    /// Replaces the current stats wholesale with the supplied values and seeds
    /// `requests` with a single synthetic entry so that `last_input_tokens()`
    /// — which the status bar uses as the live context-size indicator —
    /// returns the loaded conversation's last input count instead of `None`.
    pub fn restore(&mut self, input: u64, output: u64, api_calls: u64, cost: f64) {
        self.total_input_tokens = input;
        self.total_output_tokens = output;
        self.total_api_calls = api_calls;
        self.total_cost = cost;
        self.requests.clear();
        // Seed exactly one synthetic request so `last_input_tokens()` returns
        // the persisted value. We don't reconstruct full per-request history
        // (that detail isn't persisted) — just enough for the status bar.
        if api_calls > 0 || input > 0 || output > 0 {
            self.requests.push(RequestStats {
                input_tokens: input,
                output_tokens: output,
                cost,
            });
        }
        // /load must not blind the gate — seed it with the persisted input count.
        self.last_orchestrator_input_tokens = Some(input);
        // Wholesale replacement: any usage event still in flight from the
        // previous conversation is stamped with the old generation.
        self.compaction_generation += 1;
    }

    /// Replace the per-lane breakdown wholesale (e.g. after `/load`). The flat
    /// totals restored by [`Self::restore`] stay authoritative; this only
    /// rehydrates the per-lane buckets so a resumed conversation can scope the
    /// Session panel to a sub-agent instead of reading zeros.
    pub fn restore_lanes(&mut self, lanes: impl IntoIterator<Item = (String, LaneStats)>) {
        self.lanes = lanes.into_iter().collect();
    }

    /// Get the last request's stats
    pub fn last_request(&self) -> Option<RequestStats> {
        self.requests.last().cloned()
    }

    /// Get total input tokens used so far (approximates context size)
    /// This is the sum of all input tokens from all requests
    pub fn total_input_tokens(&self) -> u64 {
        self.total_input_tokens
    }

    /// Get the sum of all input tokens across all requests.
    /// Unlike total_input_tokens which stores the last request's value,
    /// this computes the cumulative sum of all requests.
    pub fn cumulative_input_tokens(&self) -> u64 {
        self.requests.iter().map(|r| r.input_tokens).sum()
    }

    /// Get the sum of all output tokens across all requests, symmetric with
    /// `cumulative_input_tokens`.
    pub fn cumulative_output_tokens(&self) -> u64 {
        self.requests.iter().map(|r| r.output_tokens).sum()
    }

    /// Get all request stats for detailed inspection.
    pub fn all_requests(&self) -> Vec<RequestStats> {
        self.requests.clone()
    }

    /// Get total output tokens used so far
    pub fn total_output_tokens(&self) -> u64 {
        self.total_output_tokens
    }

    /// Get total tokens (input + output)
    pub fn total_tokens(&self) -> u64 {
        self.total_input_tokens + self.total_output_tokens
    }

    /// Get the input tokens from the most recent request
    /// This approximates the current context size (history + new message)
    pub fn last_input_tokens(&self) -> Option<u64> {
        self.requests.last().map(|r| r.input_tokens)
    }

    /// Input tokens of the last orchestrator-lane request.
    /// The compaction gate's reading — a sub-agent's request never moves it.
    /// `None` → gate falls back to the message-count heuristic.
    pub fn last_orchestrator_input_tokens(&self) -> Option<u64> {
        self.last_orchestrator_input_tokens
    }

    /// Override the orchestrator-scoped reading from a persisted snapshot
    /// (lane-aware metadata on disk) so /load can correct a lane-blind
    /// `total_input_tokens` left over from a mid-delegation save.
    pub fn restore_orchestrator_input_tokens(&mut self, v: u64) {
        self.last_orchestrator_input_tokens = Some(v);
    }

    /// Reset the "live context size" signal to 0 *without* touching cumulative
    /// `total_cost` / `total_api_calls` or the per-lane buckets.
    ///
    /// Called from `StateManager::apply_compaction` so the next
    /// `last_input_tokens()` reads `Some(0)`, which makes
    /// `ContextManager::needs_compaction` skip its token-based branch and
    /// fall through to the message-count fallback. Without this clear, a
    /// terminate-and-restart cycle in `SessionHook::on_completion_call`
    /// reads the *pre-compaction* wire size from the last real request,
    /// re-fires the threshold, and infinite-loops — see `compactfuck.md`
    /// (Bug #2/#3) and the regression pin
    /// `force_compact_makes_needs_compaction_return_false`.
    ///
    /// Also zeroes `total_input_tokens` — the LAST-request value (not the
    /// cumulative sum), which `flush_conversation` writes (via
    /// `sync_to_conversation`) and `restore` re-seeds
    /// the gate from on `/load`. Left stale, it would resurrect the
    /// pre-compaction meter on reload. And bumps the generation so a usage
    /// event for a pre-compaction request, processed late, books its tokens
    /// and cost but cannot move the gate.
    ///
    /// Implementation: pushes a synthetic zero-token entry rather than
    /// popping/clearing real history. Symmetric with the seed trick in
    /// `restore()`: same one-extra-Vec-entry cost, no behaviour difference
    /// for `total_cost` / `total_api_calls` because none of those increment
    /// via direct `requests.push`.
    pub fn clear_last_input_tokens(&mut self) {
        self.requests.push(RequestStats {
            input_tokens: 0,
            output_tokens: 0,
            cost: 0.0,
        });
        // The persisted fallback for the gate — zero it with the live reading.
        self.total_input_tokens = 0;
        // Loop guard, same reason: the gate must not re-fire post-compaction.
        self.last_orchestrator_input_tokens = None;
        self.compaction_generation += 1;
    }
}

// Manual implementation of Send + Sync for SessionStats since Mutex guards are not Send
unsafe impl Send for SessionStats {}
unsafe impl Sync for SessionStats {}

/// OpenRouter API response structure for models list
#[derive(Deserialize, Debug)]
struct OpenRouterModelsResponse {
    data: Vec<OpenRouterModel>,
}

/// Individual model from OpenRouter API
#[derive(Deserialize, Debug)]
struct OpenRouterModel {
    id: String,
    pricing: Pricing,
}

/// Pricing structure from OpenRouter API (3 fields: prompt=input, completion=output, web_search=ignored)
#[derive(Deserialize, Debug)]
struct Pricing {
    /// Cost per input token (as string, e.g., "0.00003" = $0.03/M)
    #[serde(rename = "prompt")]
    prompt: String,
    /// Cost per output token (as string, e.g., "0.00018" = $0.18/M)
    #[serde(rename = "completion")]
    completion: String,
    /// Cost for web search (not used for token cost calculation)
    #[allow(unused)] //We'll allow this for now
    #[serde(rename = "web_search")]
    #[serde(default)]
    web_search: Option<String>,
}

/// Fetches model pricing from OpenRouter API.
///
/// # Arguments
/// * `api_key` - OpenRouter API key
/// * `model` - Model ID (e.g., "anthropic/claude-3.7-sonnet")
///
/// # Returns
/// * `Ok(ModelPricing)` - The pricing information for the model
/// * `Err` - If the API call fails or model is not found
pub async fn fetch_model_pricing(api_key: &str, model: &str) -> Result<ModelPricing> {
    let client = crate::http::client();
    let response = client
        .get("https://openrouter.ai/api/v1/models")
        .header("Authorization", format!("Bearer {}", api_key))
        .header("User-Agent", "PeakBot/1.0")
        .send()
        .await?;

    if !response.status().is_success() {
        return Err(anyhow!("OpenRouter API error: {}", response.status()));
    }

    let models: OpenRouterModelsResponse = response.json().await?;
    get_model_pricing(models.data, model)
}

fn get_model_pricing(models: Vec<OpenRouterModel>, model: &str) -> Result<ModelPricing> {
    // Find our model (API returns average price already per model)
    if let Some(model_info) = models.iter().find(|m| m.id == model) {
        // Parse the pricing fields directly - API already returns average price
        // prompt = input price, completion = output price
        let input_per_token = model_info
            .pricing
            .prompt
            .parse::<f64>()
            .map_err(|_| anyhow!("Failed to parse input price"))?;
        let output_per_token = model_info
            .pricing
            .completion
            .parse::<f64>()
            .map_err(|_| anyhow!("Failed to parse output price"))?;

        // OpenRouter returns prices per token (e.g., 0.000003 = $3.00 per million tokens)
        Ok(ModelPricing {
            input_per_token,
            output_per_token,
        })
    } else {
        // Fallback to defaults if model not found
        tracing::warn!(
            "Model {} not found in OpenRouter, using default pricing",
            model
        );
        Ok(ModelPricing::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `input_context_tokens` must recover the TRUE prompt size across the two
    /// provider usage shapes, and degrade gracefully when `total_tokens` is unset.
    #[test]
    fn input_context_tokens_normalizes_across_providers() {
        let mut u = rig_core::completion::Usage::new();

        // Anthropic + caching: input_tokens is the uncached slice only;
        // total - output_tokens recovers the full prompt (4005, not 5).
        u.input_tokens = 5;
        u.cached_input_tokens = 3000;
        u.cache_creation_input_tokens = 1000;
        u.output_tokens = 200;
        u.total_tokens = 5 + 3000 + 1000 + 200;
        assert_eq!(input_context_tokens(&u), 4005);

        // OpenAI/OpenRouter: input_tokens already folds in cached tokens, so it
        // must NOT be double-counted. total = prompt + completion.
        let mut o = rig_core::completion::Usage::new();
        o.input_tokens = 4005; // includes the 3000 cached as a subset
        o.cached_input_tokens = 3000;
        o.output_tokens = 200;
        o.total_tokens = 4205;
        assert_eq!(input_context_tokens(&o), 4005);

        // Degenerate provider that leaves total_tokens at 0: fall back to the
        // raw input_tokens rather than reporting 0.
        let mut d = rig_core::completion::Usage::new();
        d.input_tokens = 1234;
        d.output_tokens = 56;
        d.total_tokens = 0;
        assert_eq!(input_context_tokens(&d), 1234);
    }

    /// A tool call must contribute nothing to the prose lane, whether or not
    /// the same turn also carried text.
    #[test]
    fn tool_call_alongside_prose_yields_prose_only() {
        let choice = OneOrMany::many([
            AssistantContent::text("Reading the file."),
            AssistantContent::tool_call("1", "file_read", serde_json::json!({"path": "a.txt"})),
        ])
        .unwrap();

        let parts = extract_content_from_response(&choice);
        let text = parts.text;
        let reasoning = parts.reasoning;
        assert_eq!(text, "Reading the file.");
        assert!(!text.contains("[tool call]"));
        assert!(reasoning.is_none());

        // Text split around a tool call joins with a single newline and leaves
        // no dangling separator where the tool call used to sit.
        let split = OneOrMany::many([
            AssistantContent::text("a"),
            AssistantContent::tool_call("1", "file_read", serde_json::json!({})),
            AssistantContent::text("b"),
        ])
        .unwrap();

        let parts = extract_content_from_response(&split);
        let text = parts.text;
        let reasoning = parts.reasoning;
        assert_eq!(text, "a\nb");
        assert!(reasoning.is_none());
    }

    /// A pure tool-call turn produces empty prose. Downstream,
    /// `process_event_for_ui`'s `!content.trim().is_empty()` guard (src/lib.rs)
    /// turns that into "no transcript bubble", while the 🔧 entry arrives
    /// separately via `AgentEvent::ToolCall`.
    #[test]
    fn tool_call_only_response_yields_empty_prose() {
        let choice = OneOrMany::one(AssistantContent::tool_call(
            "1",
            "file_read",
            serde_json::json!({"path": "a.txt"}),
        ));

        let parts = extract_content_from_response(&choice);
        let text = parts.text;
        let reasoning = parts.reasoning;
        assert!(text.is_empty());
        assert!(reasoning.is_none());
    }

    /// Assistant images are never rendered — `ChatMessage.attachments` is
    /// user-only — so they must not leak a placeholder into the prose lane.
    #[test]
    fn assistant_image_contributes_no_prose() {
        let choice = OneOrMany::many([
            AssistantContent::text("Here it is."),
            AssistantContent::image_base64("aGVsbG8=", None, None),
        ])
        .unwrap();

        let parts = extract_content_from_response(&choice);
        let text = parts.text;
        let reasoning = parts.reasoning;
        assert_eq!(text, "Here it is.");
        assert!(!text.contains("[image]"));
        assert!(reasoning.is_none());
    }

    #[test]
    fn test_get_model_pricing_minimax() {
        // JSON data from OpenRouter API for MiniMax M2.5 model
        let json_data = r#"[
            {
                "id": "minimax/minimax-m2.5",
                "canonical_slug": "minimax/minimax-m2.5-20260211",
                "hugging_face_id": "MiniMaxAI/MiniMax-M2.5",
                "name": "MiniMax: MiniMax M2.5",
                "created": 1770908502,
                "description": "MiniMax-M2.5 is a SOTA large language model",
                "context_length": 196608,
                "architecture": {
                    "modality": "text->text",
                    "input_modalities": ["text"],
                    "output_modalities": ["text"],
                    "tokenizer": "Other",
                    "instruct_type": null
                },
                "pricing": {
                    "prompt": "0.000000295",
                    "completion": "0.0000012",
                    "input_cache_read": "0.00000003"
                },
                "top_provider": {
                    "context_length": 196608,
                    "max_completion_tokens": 196608,
                    "is_moderated": false
                },
                "per_request_limits": null,
                "supported_parameters": ["frequency_penalty", "include_reasoning"],
                "default_parameters": {
                    "temperature": 1,
                    "top_p": 0.95,
                    "frequency_penalty": null
                },
                "expiration_date": null
            }
        ]"#;

        // Parse JSON into Vec<OpenRouterModel>
        let models: Vec<OpenRouterModel> =
            serde_json::from_str(json_data).expect("Failed to parse JSON test data");

        // Verify we parsed one model
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "minimax/minimax-m2.5");

        // Call get_model_pricing
        let pricing = get_model_pricing(models, "minimax/minimax-m2.5")
            .expect("get_model_pricing should succeed");

        // Verify output pricing values
        assert_eq!(pricing.input_per_token, 0.000000295);
        assert_eq!(pricing.output_per_token, 0.0000012);
    }

    #[test]
    fn test_get_model_pricing_not_found() {
        // Empty models list - model not found
        let models: Vec<OpenRouterModel> = vec![];

        // Call get_model_pricing with non-existent model
        let pricing = get_model_pricing(models, "nonexistent/model")
            .expect("get_model_pricing should succeed even when model not found");

        // Should return default pricing
        assert_eq!(pricing.input_per_token, 0.000003);
        assert_eq!(pricing.output_per_token, 0.000015);
    }

    /// `clear_last_input_tokens` makes `last_input_tokens()` return Some(0)
    /// so `ContextManager::needs_compaction` skips its token-based branch
    /// and falls through to the message-count fallback. The CUMULATIVE
    /// bookkeeping (`total_cost`, `total_api_calls`, per-lane buckets) MUST
    /// be untouched — `/stats` stays honest across compactions. The
    /// LAST-request `total_input_tokens` value IS zeroed (it is the persisted
    /// fallback for the gate, not a cumulative sum).
    ///
    /// Pinned by the in-loop compaction plan: the previous attempt
    /// (`compactfuck.md`) infinite-looped because nothing reset the stale
    /// `last_input_tokens` between terminate-and-restart cycles. This is
    /// the loop guard.
    #[test]
    fn clear_last_input_tokens_zeroes_last_without_touching_cumulative() {
        let mut stats = SessionStats::new();
        stats.add_request(
            "orchestrator",
            500,
            200,
            0.05,
            stats.compaction_generation(),
        );
        stats.add_request(
            "orchestrator",
            800,
            300,
            0.08,
            stats.compaction_generation(),
        );

        // Sanity: pre-clear, last_input_tokens reflects the most recent request.
        assert_eq!(stats.last_input_tokens(), Some(800));
        assert_eq!(stats.total_input_tokens, 800);
        assert_eq!(stats.total_api_calls, 2);
        let cost_before = stats.total_cost;

        stats.clear_last_input_tokens();

        // last_input_tokens now reads 0 (or None) — the token branch in
        // needs_compaction skips and the message-count fallback takes over.
        assert!(
            stats.last_input_tokens().unwrap_or(0) == 0,
            "last_input_tokens must read 0 after clear, got {:?}",
            stats.last_input_tokens()
        );

        // Cumulative bookkeeping is preserved: /stats keeps reporting honestly.
        assert_eq!(stats.total_api_calls, 2, "api call count must not change");
        assert!(
            (stats.total_cost - cost_before).abs() < f64::EPSILON,
            "total cost must not change"
        );

        // The orchestrator gate scalar is also cleared — the compaction gate
        // must not re-fire from a stale orchestrator-lane reading.
        assert!(
            stats.last_orchestrator_input_tokens().is_none(),
            "orchestrator gate must be cleared (None) after clear_last_input_tokens"
        );
    }

    /// `restore` seeds the orchestrator gate so `/load` does not blind it.
    /// Without this, a resumed conversation would see `None` and the gate
    /// would fall through to the message-count heuristic indefinitely.
    #[test]
    fn restore_seeds_the_orchestrator_gate_reading() {
        let mut stats = SessionStats::new();
        stats.restore(5_000, 200, 10, 1.50);
        assert_eq!(
            stats.last_orchestrator_input_tokens(),
            Some(5_000),
            "restore must seed the orchestrator gate with the persisted input count"
        );
    }

    /// `reset` must clear the orchestrator gate reading. `/new` and `/reset`
    /// funnel through `StateManager::reset_stats` → `SessionStats::reset`,
    /// and a stale `last_orchestrator_input_tokens` is exactly how the
    /// "Orchestrator context" meter survives a reset (and how
    /// `needs_compaction()` would fire on a brand-new conversation) —
    /// meter-and-focus ticket, Bug C.
    #[test]
    fn reset_clears_last_orchestrator_input_tokens() {
        let mut stats = SessionStats::new();
        stats.add_request("orchestrator", 600, 50, 0.05, stats.compaction_generation());
        assert_eq!(
            stats.last_orchestrator_input_tokens(),
            Some(600),
            "precondition: the gate reads the last orchestrator request"
        );

        stats.reset();

        assert!(
            stats.last_orchestrator_input_tokens().is_none(),
            "reset must clear last_orchestrator_input_tokens (got {:?}) — a stale \
             reading keeps the context meter alive across /new and /reset",
            stats.last_orchestrator_input_tokens()
        );
    }

    /// Per-lane aggregation keeps a bucket per lane while the flat
    /// grand total still accumulates across all lanes. Two lanes → two
    /// buckets, orchestrator sorted first.
    #[test]
    fn add_request_buckets_stats_per_lane() {
        let mut stats = SessionStats::new();
        stats.add_request("orchestrator", 100, 20, 0.01, stats.compaction_generation());
        stats.add_request("reviewer", 200, 40, 0.02, stats.compaction_generation());
        stats.add_request("reviewer", 300, 60, 0.03, stats.compaction_generation());

        // Flat grand total accumulates across lanes.
        assert_eq!(stats.total_api_calls, 3);
        assert!((stats.total_cost - 0.06).abs() < 1e-9);

        let lanes = stats.lanes_sorted();
        assert_eq!(lanes.len(), 2);
        // orchestrator sorts first.
        assert_eq!(lanes[0].0, "orchestrator");
        assert_eq!(lanes[0].1.api_calls, 1);
        assert!((lanes[0].1.cost - 0.01).abs() < 1e-9);
        // reviewer bucket: 2 calls, cost and tokens accumulate.
        assert_eq!(lanes[1].0, "reviewer");
        assert_eq!(lanes[1].1.api_calls, 2);
        assert!((lanes[1].1.cost - 0.05).abs() < 1e-9);
        assert_eq!(lanes[1].1.input_tokens, 500);
        assert_eq!(lanes[1].1.output_tokens, 100);
    }

    /// A resumed conversation must ADD to its persisted lane totals, not
    /// restart from zero and not double-count the restored base. This is the
    /// `/load`-then-keep-working path.
    #[test]
    fn add_request_accumulates_on_top_of_restored_lanes() {
        let mut stats = SessionStats::new();
        stats.restore_lanes([(
            "junior".to_string(),
            LaneStats {
                input_tokens: 10_000,
                output_tokens: 500,
                api_calls: 3,
                cost: 0.1,
            },
        )]);

        stats.add_request("junior", 2_000, 100, 0.02, stats.compaction_generation());
        stats.add_request("junior", 3_000, 150, 0.03, stats.compaction_generation());

        let (_, junior) = stats
            .lanes_sorted()
            .into_iter()
            .find(|(n, _)| n == "junior")
            .expect("junior lane present");
        assert_eq!(junior.input_tokens, 15_000, "10k base + 2k + 3k");
        assert_eq!(junior.output_tokens, 750, "500 base + 100 + 150");
        assert_eq!(junior.api_calls, 5, "3 base + 2 new");
        assert!((junior.cost - 0.15).abs() < 1e-9);
    }

    /// `restore_lanes` rehydrates the per-lane breakdown wholesale (the /load
    /// path) so a resumed conversation can scope the Session panel to a
    /// sub-agent instead of reading zeros.
    #[test]
    fn restore_lanes_rehydrates_breakdown() {
        let mut stats = SessionStats::new();
        assert!(stats.lanes_sorted().is_empty());

        stats.restore_lanes([
            (
                "reviewer".to_string(),
                LaneStats {
                    input_tokens: 500,
                    output_tokens: 40,
                    api_calls: 5,
                    cost: 0.05,
                },
            ),
            (
                "orchestrator".to_string(),
                LaneStats {
                    input_tokens: 100,
                    output_tokens: 20,
                    api_calls: 3,
                    cost: 0.01,
                },
            ),
        ]);

        let lanes = stats.lanes_sorted();
        assert_eq!(lanes.len(), 2);
        // lanes_sorted still orders orchestrator first regardless of input order.
        assert_eq!(lanes[0].0, "orchestrator");
        assert_eq!(lanes[1].0, "reviewer");
        assert_eq!(lanes[1].1.input_tokens, 500);
        assert_eq!(lanes[1].1.api_calls, 5);

        // Restoring again replaces (not merges) the breakdown.
        stats.restore_lanes([("developer".to_string(), LaneStats::default())]);
        let lanes = stats.lanes_sorted();
        assert_eq!(lanes.len(), 1);
        assert_eq!(lanes[0].0, "developer");
    }

    // ── Invalid tool-call recovery (ticket #223) ─────────────────────────────
    //
    // When the model emits a tool call for a name that isn't registered,
    // PeakBot should feed it a synthetic "unknown tool" result and let it
    // self-correct — instead of killing the turn with
    // `PromptError::UnknownToolCall`. The planned fix overrides
    // `PromptHook::on_invalid_tool_call` on `SessionHook` and returns
    // `InvalidToolCallHookAction::Skip { reason }` with a reason string that
    // (a) names the bad tool and (b) lists the registered tools so the
    // model can pick a real one on retry.
    //
    // These tests pin BOTH branches of the reason formatter:
    //   - empty available_tools → "(no tools available)"
    //   - non-empty available_tools → comma-separated list
    //
    // They will not compile until the fix lands (the hook method doesn't
    // exist on `SessionHook` yet), so the failure mode is a compile error
    // pointing at the missing `on_invalid_tool_call` override — the
    // intended RED.

    /// Helper: build a minimal `InvalidToolCallContext` for the
    /// reason-formatter tests. All fields on `InvalidToolCallContext` are
    /// `pub` (verified against the vendored rig-core 0.38.2 source at
    /// `~/.cargo/registry/src/.../rig-core-0.38.2/src/agent/prompt_request/hooks.rs`),
    /// so direct struct construction is the right shape.
    fn make_invalid_tool_call_context(
        tool_name: &str,
        available_tools: Vec<String>,
    ) -> rig_core::agent::InvalidToolCallContext {
        rig_core::agent::InvalidToolCallContext {
            tool_name: tool_name.to_string(),
            tool_call_id: Some("call_test_1".to_string()),
            internal_call_id: Some("internal_test_1".to_string()),
            args: Some("{}".to_string()),
            available_tools,
            allowed_tools: vec![],
            tool_choice: None,
            chat_history: vec![],
            is_streaming: false,
        }
    }

    /// Branch 1: when `available_tools` is empty, the synthetic reason
    /// must name the bad tool AND include the literal
    /// "(no tools available)". The model needs both pieces — the tool
    /// name so it can correct itself, and the empty-list marker so it
    /// doesn't keep retrying with a hallucinated tool.
    #[tokio::test]
    async fn invalid_tool_call_reason_names_bad_tool_when_no_tools_available() {
        // Hook needs an event channel so SessionHook::new is happy — but
        // we don't assert anything on events here, only on the returned
        // reason. We pin `M = MockCompletionModel` via turbofish so the
        // compiler can resolve which `PromptHook<M>` impl block we're
        // invoking (production code never has this problem because the
        // hook is always paired with a concrete completion model at
        // agent-construction time).
        let hook = SessionHook::new(None);
        let ctx = make_invalid_tool_call_context("nope", vec![]);

        // The trait `PromptHook<M>` is generic over `M` even though the
        // method itself is not — turbofish on the trait disambiguates
        // which impl block we're invoking. Production code never has
        // this problem because the hook is always paired with a
        // concrete completion model at agent-construction time.
        let action =
            rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_invalid_tool_call(
                &hook, &ctx,
            )
            .await;

        // The fix MUST return Skip (not Fail, Retry, or Repair) so
        // rig-core feeds the synthetic reason back as a ToolResult and
        // loops. Asserting the exact variant pins the contract.
        match action {
            rig_core::agent::InvalidToolCallHookAction::Skip { reason } => {
                assert!(
                    reason.contains("unknown tool `nope`"),
                    "reason must name the bad tool with backticks, got: {reason:?}"
                );
                assert!(
                    reason.contains("(no tools available)"),
                    "reason must include the empty-list marker, got: {reason:?}"
                );
            }
            other => panic!(
                "expected Skip {{ reason }}, got {other:?} — \
                 SessionHook::on_invalid_tool_call must not fail-fast on unknown tools \
                 (ticket #223: this would abort the turn with PromptError::UnknownToolCall)"
            ),
        }
    }

    /// Branch 2: when `available_tools` is non-empty, the synthetic
    /// reason must name the bad tool AND every available tool (so the
    /// model can pick a real one). We check three representative tool
    /// names so the test pins ordering/comma-separation, not just
    /// membership of a single token.
    #[tokio::test]
    async fn invalid_tool_call_reason_lists_every_available_tool() {
        let hook = SessionHook::new(None);
        let available = vec![
            "bash".to_string(),
            "file_read".to_string(),
            "think".to_string(),
        ];
        let ctx = make_invalid_tool_call_context("totally_made_up", available.clone());

        // See the empty-list test for the turbofish rationale.
        let action =
            rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_invalid_tool_call(
                &hook, &ctx,
            )
            .await;

        match action {
            rig_core::agent::InvalidToolCallHookAction::Skip { reason } => {
                assert!(
                    reason.contains("unknown tool `totally_made_up`"),
                    "reason must name the bad tool with backticks, got: {reason:?}"
                );
                for tool in &available {
                    assert!(
                        reason.contains(tool),
                        "reason must mention available tool `{tool}`, got: {reason:?}"
                    );
                }
                // And — crucially — it must NOT use the empty-list marker
                // when we have tools to list.
                assert!(
                    !reason.contains("(no tools available)"),
                    "reason must NOT say 'no tools available' when tools ARE available, got: {reason:?}"
                );
            }
            other => panic!(
                "expected Skip {{ reason }}, got {other:?} — \
                 SessionHook::on_invalid_tool_call must not fail-fast on unknown tools"
            ),
        }
    }

    /// A sub-agent's hook is the same `SessionHook` with a lane + budget gate,
    /// so a hallucinated tool name must be skipped there too — a delegation
    /// dying on an unknown tool would reach `handoff::classify` as a failure
    /// instead of letting the sub-agent self-correct.
    #[tokio::test]
    async fn sub_agent_hook_skips_unknown_tool_call_like_the_orchestrator() {
        let hook = SessionHook::new(None)
            .with_source(MessageSource::SubAgent {
                role: "reviewer".to_string(),
            })
            .with_sub_agent_gate(Some(1_000));
        let ctx = make_invalid_tool_call_context("teleport", vec!["bash".to_string()]);

        // See the empty-list test for the turbofish rationale.
        let action =
            rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_invalid_tool_call(
                &hook, &ctx,
            )
            .await;

        match action {
            rig_core::agent::InvalidToolCallHookAction::Skip { reason } => {
                assert!(
                    reason.contains("unknown tool `teleport`") && reason.contains("bash"),
                    "reason must name the bad tool and the real ones, got: {reason:?}"
                );
            }
            other => panic!(
                "expected Skip {{ reason }}, got {other:?} — a sub-agent must recover \
                 from an unknown tool call exactly like the orchestrator does"
            ),
        }
    }

    // ── Sub-agent gate ──────────────────────────────────────────────────────

    fn user_msg(text: &str) -> Message {
        Message::user(text)
    }

    /// The snapshot must be `history ++ [prompt]` — exactly what rig would put
    /// in a `PromptCancelled` at that instant — and it must be visible through
    /// a *clone* of the hook, since the agent holds one clone and the delegate
    /// tool holds another.
    #[tokio::test]
    async fn sub_agent_gate_snapshots_history_through_clones() {
        let hook = SessionHook::new(None).with_sub_agent_gate(None);
        let clone = hook.clone();
        assert!(
            hook.history_snapshot().is_empty(),
            "empty before any request"
        );

        let history = vec![user_msg("task"), Message::assistant("working")];
        let prompt = user_msg("next");
        let action =
            rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_completion_call(
                &hook, &prompt, &history,
            )
            .await;

        assert!(
            matches!(action, HookAction::Continue),
            "no budget = no gate"
        );
        let snap = clone.history_snapshot();
        assert_eq!(snap.len(), 3, "snapshot must be history ++ [prompt]");
        assert_eq!(snap[2], prompt);
    }

    /// The gate fires on the request *after* the one that blew the budget —
    /// terminating before the oversized request is what makes it proactive.
    #[tokio::test]
    async fn sub_agent_gate_terminates_over_budget() {
        let stats = Arc::new(Mutex::new(SessionStats::new()));
        let hook = SessionHook::with_context_tracking(None, stats.clone())
            .with_sub_agent_gate(Some(1_000));

        let prompt = user_msg("next");
        let under =
            rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_completion_call(
                &hook,
                &prompt,
                &[],
            )
            .await;
        assert!(
            matches!(under, HookAction::Continue),
            "no usage reported yet must not trip the gate"
        );

        let stamp = stats.lock().unwrap().compaction_generation();
        stats
            .lock()
            .unwrap()
            .add_request("reviewer", 1_001, 10, 0.0, stamp);
        let over =
            rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_completion_call(
                &hook,
                &prompt,
                &[],
            )
            .await;
        match over {
            HookAction::Terminate { reason } => assert_eq!(reason, "subagent-context"),
            other => panic!("expected terminate(subagent-context), got {other:?}"),
        }
        assert_eq!(
            hook.history_snapshot().len(),
            1,
            "the gate must still snapshot before firing"
        );
    }

    /// An orchestrator hook has no gate at all: no snapshot, no terminate.
    #[tokio::test]
    async fn orchestrator_hook_has_no_sub_agent_gate() {
        let stats = Arc::new(Mutex::new(SessionStats::new()));
        let stamp = stats.lock().unwrap().compaction_generation();
        stats
            .lock()
            .unwrap()
            .add_request("orchestrator", 999_999, 10, 0.0, stamp);
        let hook = SessionHook::with_context_tracking(None, stats);

        let prompt = user_msg("next");
        let action =
            rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_completion_call(
                &hook,
                &prompt,
                &[],
            )
            .await;
        assert!(matches!(action, HookAction::Continue));
        assert!(hook.history_snapshot().is_empty());
    }

    /// rig 0.38.2's `PromptHook` never hands the hook the provider's real
    /// tool id (`tool_call.id`, the `toolu_…`) — only `tool_call.call_id`
    /// (`None` on every provider PeakBot registers) and a rig-internal
    /// nanoid (`hooks.rs:116-136`, `prompt_request/mod.rs:972`). So the
    /// `call_id` persisted here is PeakBot's own correlation handle, not
    /// the provider's. What actually matters — and what
    /// `sanitize_tool_pairs` (`tool_use_validator.rs`) depends on, since it
    /// pairs call/result rows on `call_id` equality — is that the call row
    /// and its result row agree. This pins that property so a future id
    /// change can't silently break pairing and lose the real result at the
    /// wire boundary.
    #[tokio::test]
    async fn tool_call_and_tool_result_rows_share_one_call_id() {
        let (hook, mut rx) = SessionHook::with_channel();
        let internal_id = "internal-1";
        let args = r#"{"path":"/tmp/x.txt"}"#;

        let _ = rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_tool_call(
            &hook,
            "file_read",
            None,
            internal_id,
            args,
        )
        .await;
        let _ = rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_tool_result(
            &hook,
            "file_read",
            None,
            internal_id,
            args,
            "ok",
        )
        .await;

        let call_event = rx.try_recv().expect("on_tool_call must emit an event");
        let result_event = rx.try_recv().expect("on_tool_result must emit an event");

        let call_id = match call_event.event {
            AgentEvent::ToolCall { call_id, .. } => call_id,
            other => panic!("expected AgentEvent::ToolCall, got {other:?}"),
        };
        let result_id = match result_event.event {
            AgentEvent::ToolResult { call_id, .. } => call_id,
            other => panic!("expected AgentEvent::ToolResult, got {other:?}"),
        };

        assert!(call_id.is_some(), "ToolCall row must carry a call_id");
        assert!(result_id.is_some(), "ToolResult row must carry a call_id");
        assert_eq!(
            call_id, result_id,
            "the ToolCall and ToolResult rows for one round-trip must share \
             exactly one call_id, or sanitize_tool_pairs will answer the call as INTERRUPTED"
        );
    }

    // ── Pause gate (pause sub-agents) ───────────────────────────────────────
    //
    // A hook built with `with_pause` must park at `gate.checkpoint()` at the
    // very TOP of `on_completion_call` and `on_tool_call` — before any event
    // emission — so a paused sub-agent halts at the next LLM-call or
    // tool-dispatch boundary, never mid-tool. These tests drive the
    // PromptHook methods directly (same seam as the sub-agent-gate tests
    // above, pinned to `MockCompletionModel` via turbofish) and use
    // `start_paused = true` virtual time: a parked checkpoint must not
    // complete no matter how much virtual time passes. The "not paused" /
    // "no gate" tests are regression guards: a hook without a pause gate
    // must behave exactly as today.

    /// Drive `on_completion_call` in a spawned task so the test can observe
    /// the gate while the call is in flight.
    async fn spawn_completion_call(
        hook: &SessionHook,
        prompt: &Message,
    ) -> tokio::task::JoinHandle<HookAction> {
        let hook = hook.clone();
        let prompt = prompt.clone();
        tokio::spawn(async move {
            rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_completion_call(
                &hook,
                &prompt,
                &[],
            )
            .await
        })
    }

    /// Yield until the gate reports a parked checkpoint, so the assertions
    /// below run against a genuinely parked call, not a not-yet-polled one.
    async fn wait_until_parked(gate: &crate::state::PauseGate) {
        while !gate.is_parked() {
            tokio::task::yield_now().await;
        }
    }

    /// Gate paused: `on_completion_call` parks at the checkpoint — it does
    /// not complete within 1 virtual second, `is_parked()` is true, and a
    /// single `resume()` releases it so the call completes normally. The
    /// checkpoint must sit at the very TOP: no event may be emitted while
    /// the call is parked, and the request event arrives only after release.
    #[tokio::test(start_paused = true)]
    async fn pause_gate_parks_on_completion_call_and_releases_on_resume() {
        let gate = Arc::new(crate::state::PauseGate::new());
        let (hook, mut rx) = SessionHook::with_channel();
        let hook = hook.with_pause(gate.clone());
        gate.request_pause();

        let mut h = spawn_completion_call(&hook, &user_msg("next")).await;
        wait_until_parked(&gate).await;

        let r = tokio::time::timeout(std::time::Duration::from_secs(1), &mut h).await;
        assert!(
            r.is_err(),
            "on_completion_call must not complete while the gate is paused"
        );
        assert!(
            gate.is_parked(),
            "the parked checkpoint must be visible on the gate"
        );
        assert!(
            rx.try_recv().is_err(),
            "no event may be emitted before the checkpoint (park, then emit — never the reverse)"
        );

        gate.resume();
        let action = tokio::time::timeout(std::time::Duration::from_secs(1), h)
            .await
            .expect("the call must complete promptly after resume")
            .expect("the hook task must not panic");
        assert!(
            matches!(action, HookAction::Continue),
            "a released checkpoint must fall through to normal hook behaviour"
        );
        assert!(
            !gate.is_parked(),
            "the gate must not stay parked after release"
        );
        assert!(
            rx.try_recv().is_ok(),
            "the request event must be emitted once the checkpoint is released"
        );
    }

    /// Gate paused: `on_tool_call` parks at the checkpoint too — the
    /// sub-agent halts at the tool-dispatch boundary, never mid-tool.
    #[tokio::test(start_paused = true)]
    async fn pause_gate_parks_on_tool_call_and_releases_on_resume() {
        let gate = Arc::new(crate::state::PauseGate::new());
        let hook = SessionHook::new(None).with_pause(gate.clone());
        gate.request_pause();

        let mut h = tokio::spawn({
            let hook = hook.clone();
            async move {
                rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_tool_call(
                    &hook,
                    "file_read",
                    None,
                    "internal-1",
                    r#"{"path":"a.txt"}"#,
                )
                .await
            }
        });
        wait_until_parked(&gate).await;

        let r = tokio::time::timeout(std::time::Duration::from_secs(1), &mut h).await;
        assert!(
            r.is_err(),
            "on_tool_call must not complete while the gate is paused"
        );
        assert!(
            gate.is_parked(),
            "the parked checkpoint must be visible on the gate"
        );

        gate.resume();
        tokio::time::timeout(std::time::Duration::from_secs(1), h)
            .await
            .expect("the call must complete promptly after resume")
            .expect("the hook task must not panic");
        assert!(
            !gate.is_parked(),
            "the gate must not stay parked after release"
        );
    }

    /// Gate paused and the call parked, then the in-flight future is dropped
    /// (Stop cancels the turn): the drop must unwind the gate — afterwards
    /// `is_parked()` is false. A gate that believed it was still parked would
    /// wedge `pause_aware_timeout` and any parked-based decision after Stop.
    #[tokio::test(start_paused = true)]
    async fn dropping_parked_hook_future_unwinds_the_gate() {
        let gate = Arc::new(crate::state::PauseGate::new());
        let hook = SessionHook::new(None).with_pause(gate.clone());
        gate.request_pause();

        let h = spawn_completion_call(&hook, &user_msg("next")).await;
        wait_until_parked(&gate).await;

        // Cancel the in-flight call the way Stop cancels a turn. `abort` is
        // asynchronous: tokio marks the task cancelled and schedules it, and
        // the future (with its `ParkGuard`) is dropped only when the runtime
        // next polls it. Await the handle so the drop — and the gate unwind it
        // triggers — has completed before asserting.
        h.abort();
        let err = h
            .await
            .expect_err("an aborted task must not complete normally");
        assert!(err.is_cancelled(), "the abort must cancel the task");

        assert!(
            !gate.is_parked(),
            "dropping a parked checkpoint must clear the parked state \
             (Stop-while-paused unwinds cleanly)"
        );
    }

    /// Gate attached but NOT paused: both calls complete immediately — the
    /// checkpoint must be a no-op pass-through when no pause is requested.
    #[tokio::test(start_paused = true)]
    async fn hook_with_unpaused_gate_completes_immediately() {
        let gate = Arc::new(crate::state::PauseGate::new());
        let hook = SessionHook::new(None).with_pause(gate);
        let prompt = user_msg("next");

        let action = tokio::time::timeout(
            std::time::Duration::from_millis(1),
            rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_completion_call(
                &hook,
                &prompt,
                &[],
            ),
        )
        .await
        .expect("on_completion_call must complete when the gate is not paused");
        assert!(matches!(action, HookAction::Continue));

        tokio::time::timeout(
            std::time::Duration::from_millis(1),
            rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_tool_call(
                &hook,
                "file_read",
                None,
                "internal-1",
                r#"{"path":"a.txt"}"#,
            ),
        )
        .await
        .expect("on_tool_call must complete when the gate is not paused");
    }

    /// No gate at all (the orchestrator's hook): both calls complete
    /// immediately — regression guard that `with_pause` is opt-in and a
    /// gateless hook behaves exactly as today.
    #[tokio::test(start_paused = true)]
    async fn hook_without_pause_gate_completes_immediately() {
        let hook = SessionHook::new(None);
        let prompt = user_msg("next");

        let action = tokio::time::timeout(
            std::time::Duration::from_millis(1),
            rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_completion_call(
                &hook,
                &prompt,
                &[],
            ),
        )
        .await
        .expect("on_completion_call must complete without a pause gate");
        assert!(matches!(action, HookAction::Continue));

        tokio::time::timeout(
            std::time::Duration::from_millis(1),
            rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_tool_call(
                &hook,
                "file_read",
                None,
                "internal-1",
                r#"{"path":"a.txt"}"#,
            ),
        )
        .await
        .expect("on_tool_call must complete without a pause gate");
    }

    /// The orchestrator's hook — built by
    /// `providers::build_anthropic_session_hook`, which never calls
    /// `with_pause` — must not park even when the session's gate carries a
    /// pending pause request (a sub-agent is paused). Pause is sub-agents
    /// only; the orchestrator keeps running.
    #[tokio::test(start_paused = true)]
    async fn orchestrator_hook_has_no_pause_gate_even_when_sub_agent_is_paused() {
        let sm = crate::state::StateManager::new_arc();
        let (sender, _rx) = tokio::sync::mpsc::unbounded_channel();
        let hook =
            crate::providers::build_anthropic_session_hook(sender, sm.stats_arc(), &sm, false);

        // A pausable sub-agent is running and paused: the session's gate
        // carries a pending pause request.
        let _guard = sm.begin_sub_agent("researcher", true);
        sm.request_pause();
        assert!(
            sm.pause_gate().is_pause_requested(),
            "sanity: the gate has a pending pause request"
        );

        // The orchestrator's hook must pass straight through — no park.
        let prompt = user_msg("next");
        let action = tokio::time::timeout(
            std::time::Duration::from_millis(1),
            rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_completion_call(
                &hook,
                &prompt,
                &[],
            ),
        )
        .await
        .expect("the orchestrator's hook must never park at the pause gate");
        assert!(
            matches!(action, HookAction::Continue),
            "the orchestrator's on_completion_call must continue"
        );
    }

    /// The snapshot is the failed request itself: `history ++ [prompt]`,
    /// where the prompt is the request's LAST message. Resumption pops that
    /// prompt and re-sends the rest — so the snapshot must end with the
    /// prompt, and every tool call in it must carry its result (an orphaned
    /// tool call would 400 on replay).
    #[tokio::test]
    async fn sub_agent_snapshot_ends_with_prompt_and_pairs_complete() {
        use rig_core::completion::message::{ToolResultContent, UserContent};

        let hook = SessionHook::new(None).with_sub_agent_gate(None);

        let task = user_msg("task");
        let tool_call = Message::Assistant {
            id: None,
            content: OneOrMany::one(AssistantContent::tool_call(
                "call-1",
                "bash",
                serde_json::json!({ "command": "echo 1" }),
            )),
        };
        let tool_result = Message::User {
            content: OneOrMany::one(UserContent::tool_result(
                "call-1",
                OneOrMany::one(ToolResultContent::text("ok")),
            )),
        };

        let action =
            rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_completion_call(
                &hook,
                &tool_result,
                &[task, tool_call],
            )
            .await;
        assert!(
            matches!(action, HookAction::Continue),
            "no budget = no gate"
        );

        let snap = hook.history_snapshot();
        assert_eq!(snap.len(), 3, "snapshot must be history ++ [prompt]");
        assert_eq!(
            snap.last(),
            Some(&tool_result),
            "the snapshot must end with the prompt — popping it yields the failed request"
        );

        // Every tool call in the snapshot has its result paired on the same
        // id, so the replayed request is wire-legal (no orphaned tool call).
        let mut calls: Vec<String> = Vec::new();
        let mut results: Vec<String> = Vec::new();
        for m in &snap {
            match m {
                Message::Assistant { content, .. } => {
                    for c in content.iter() {
                        if let AssistantContent::ToolCall(tc) = c {
                            calls.push(tc.call_id.clone().unwrap_or_else(|| tc.id.clone()));
                        }
                    }
                }
                Message::User { content } => {
                    for c in content.iter() {
                        if let UserContent::ToolResult(tr) = c {
                            results.push(tr.call_id.clone().unwrap_or_else(|| tr.id.clone()));
                        }
                    }
                }
                _ => {}
            }
        }
        assert_eq!(
            calls,
            vec!["call-1".to_string()],
            "one tool call in the snapshot"
        );
        assert!(
            results.iter().any(|r| calls.contains(r)),
            "every tool call must have its matching result in the snapshot; calls={calls:?} results={results:?}"
        );
    }

    // ── Two-stage Stop (TDD: written before the implementation) ────────────
    //
    // The orchestrator's hook (the one holding a weak StateManager) honours a
    // graceful-stop request at the two boundaries it controls:
    //   * `on_completion_call` → terminate("stop") BEFORE anything else
    //     (sniff, CompletionRequest event, compaction gate): no further LLM
    //     call is made.
    //   * `on_tool_call` → the call is SKIPPED, with a paired ToolCall +
    //     ToolResult{SKIPPED, success:false} event so the transcript stays
    //     well-formed.
    // Sub-agent hooks hold no StateManager and are never affected: `delegate`
    // is one orchestrator tool call and finishes on its own.

    const SKIPPED_TEXT: &str = "Skipped: stopped by user before this tool ran.";

    /// A running manager whose first Stop press has landed (graceful).
    fn sm_with_pending_stop() -> Arc<crate::state::StateManager> {
        let sm = crate::state::StateManager::new_arc();
        sm.set_running(true);
        assert_eq!(
            sm.request_stop(),
            crate::state::StopStep::Graceful,
            "fixture: the first press must be graceful"
        );
        sm
    }

    #[test]
    fn stop_reason_constant_is_stop() {
        assert_eq!(STOP_REASON, "stop");
    }

    #[tokio::test]
    async fn stop_pending_terminates_on_completion_call_with_stop_reason() {
        let sm = sm_with_pending_stop();
        let (hook, _rx) = SessionHook::with_channel();
        let hook = hook.with_state_manager(&sm);

        let action =
            rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_completion_call(
                &hook,
                &user_msg("next"),
                &[],
            )
            .await;

        assert_eq!(action, HookAction::terminate(STOP_REASON));
    }

    #[tokio::test]
    async fn stop_terminate_emits_no_completion_request_event() {
        // The stop check precedes the CompletionRequest event: no request is
        // going out, so none may be announced to observers.
        let sm = sm_with_pending_stop();
        let (hook, mut rx) = SessionHook::with_channel();
        let hook = hook.with_state_manager(&sm);

        let _ =
            rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_completion_call(
                &hook,
                &user_msg("next"),
                &[],
            )
            .await;

        assert!(
            rx.try_recv().is_err(),
            "a stop-terminated completion call must not emit CompletionRequest"
        );
    }

    #[tokio::test]
    async fn completion_call_continues_when_no_stop_is_pending() {
        let sm = crate::state::StateManager::new_arc();
        sm.set_running(true);
        let (hook, mut rx) = SessionHook::with_channel();
        let hook = hook.with_state_manager(&sm);

        let action =
            rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_completion_call(
                &hook,
                &user_msg("next"),
                &[],
            )
            .await;

        assert_eq!(action, HookAction::Continue);
        assert!(
            matches!(
                rx.try_recv().map(|e| e.event),
                Ok(AgentEvent::CompletionRequest { .. })
            ),
            "regression guard: the normal path still announces the request"
        );
    }

    #[tokio::test]
    async fn completion_call_continues_after_the_pending_flag_is_cleared() {
        // set_running(false) at turn end clears the flag; the next turn's
        // hook calls must not see a stale stop.
        let sm = sm_with_pending_stop();
        sm.set_running(false);
        sm.set_running(true);
        let (hook, _rx) = SessionHook::with_channel();
        let hook = hook.with_state_manager(&sm);

        let action =
            rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_completion_call(
                &hook,
                &user_msg("next"),
                &[],
            )
            .await;

        assert_eq!(action, HookAction::Continue);
    }

    #[tokio::test]
    async fn stop_check_precedes_compaction_gate() {
        use crate::config::ContextConfig;
        use crate::context_manager::ContextManager;

        // 1_000-token window, 0.8 threshold → compaction fires above 800.
        let sm = crate::state::StateManager::new_arc();
        sm.init_context_manager(ContextManager::new(
            ContextConfig {
                threshold: 0.8,
                keep_recent: 5,
                enabled: true,
                compaction_model: None,
            },
            1_000,
            None,
        ));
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
        assert!(sm.needs_compaction(), "fixture: compaction would fire");
        sm.set_running(true);

        let (hook, _rx) = SessionHook::with_channel();
        let hook = hook.with_state_manager(&sm);

        // Sanity: without a pending stop the compaction gate is what fires.
        let before =
            rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_completion_call(
                &hook,
                &user_msg("next"),
                &[],
            )
            .await;
        assert_eq!(before, HookAction::terminate("compact"));

        // With a pending stop, "stop" wins: the user asked to end the turn,
        // not to spend a compaction (an LLM call) first.
        assert_eq!(sm.request_stop(), crate::state::StopStep::Graceful);
        let after =
            rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_completion_call(
                &hook,
                &user_msg("next"),
                &[],
            )
            .await;
        assert_eq!(after, HookAction::terminate(STOP_REASON));
    }

    #[tokio::test]
    async fn stop_pending_skips_tool_call_and_emits_paired_events() {
        let sm = sm_with_pending_stop();
        let (hook, mut rx) = SessionHook::with_channel();
        let hook = hook.with_state_manager(&sm);
        let args = r#"{"command":"rm -rf /tmp/never"}"#;

        let action = rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_tool_call(
            &hook,
            "bash",
            None,
            "internal-9",
            args,
        )
        .await;

        assert_eq!(action, ToolCallHookAction::skip(SKIPPED_TEXT));

        let call = rx.try_recv().expect("a ToolCall event is emitted first");
        let result = rx.try_recv().expect("then a ToolResult event");
        assert!(rx.try_recv().is_err(), "exactly two events");

        let call_id = match call.event {
            AgentEvent::ToolCall {
                tool_name,
                arguments,
                call_id,
                ..
            } => {
                assert_eq!(tool_name, "bash");
                assert_eq!(arguments, args);
                call_id
            }
            other => panic!("expected AgentEvent::ToolCall first, got {other:?}"),
        };
        match result.event {
            AgentEvent::ToolResult {
                tool_name,
                arguments,
                result,
                success,
                call_id: result_call_id,
                ..
            } => {
                assert_eq!(tool_name, "bash");
                assert_eq!(arguments, args);
                assert_eq!(result, SKIPPED_TEXT);
                assert!(!success, "a skipped call is not a success");
                assert!(result_call_id.is_some());
                assert_eq!(
                    result_call_id, call_id,
                    "ToolCall and ToolResult must share one call_id (sanitize_tool_pairs pairs on it)"
                );
            }
            other => panic!("expected AgentEvent::ToolResult second, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn skipped_tool_pair_uses_the_providers_call_id_when_given() {
        let sm = sm_with_pending_stop();
        let (hook, mut rx) = SessionHook::with_channel();
        let hook = hook.with_state_manager(&sm);

        let _ = rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_tool_call(
            &hook,
            "file_read",
            Some("toolu_abc".to_string()),
            "internal-1",
            "{}",
        )
        .await;

        let ids: Vec<Option<String>> = [rx.try_recv().unwrap(), rx.try_recv().unwrap()]
            .into_iter()
            .map(|e| match e.event {
                AgentEvent::ToolCall { call_id, .. } | AgentEvent::ToolResult { call_id, .. } => {
                    call_id
                }
                other => panic!("unexpected event {other:?}"),
            })
            .collect();
        assert_eq!(
            ids,
            vec![Some("toolu_abc".into()), Some("toolu_abc".into())]
        );
    }

    #[tokio::test]
    async fn tool_call_continues_and_emits_only_the_call_when_no_stop_is_pending() {
        let sm = crate::state::StateManager::new_arc();
        sm.set_running(true);
        let (hook, mut rx) = SessionHook::with_channel();
        let hook = hook.with_state_manager(&sm);

        let action = rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_tool_call(
            &hook,
            "bash",
            None,
            "internal-1",
            "{}",
        )
        .await;

        assert_eq!(action, ToolCallHookAction::Continue);
        assert!(matches!(
            rx.try_recv().map(|e| e.event),
            Ok(AgentEvent::ToolCall { .. })
        ));
        assert!(
            rx.try_recv().is_err(),
            "no synthetic ToolResult when the tool really runs"
        );
    }

    #[tokio::test]
    async fn on_tool_result_still_records_the_real_result_while_stop_is_pending() {
        // The in-flight tool finishes and records its REAL result: the
        // result hook must not rewrite it to SKIPPED.
        let sm = sm_with_pending_stop();
        let (hook, mut rx) = SessionHook::with_channel();
        let hook = hook.with_state_manager(&sm);

        let action =
            rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_tool_result(
                &hook,
                "bash",
                None,
                "internal-1",
                "{}",
                "REAL_OUTPUT",
            )
            .await;

        assert_eq!(action, HookAction::Continue);
        match rx.try_recv().expect("result event").event {
            AgentEvent::ToolResult {
                result, success, ..
            } => {
                assert_eq!(result, "REAL_OUTPUT");
                assert!(success);
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    /// A text-only answer arriving after the press completes normally: the
    /// response hook has no business in the stop.
    #[tokio::test]
    async fn stop_pending_does_not_affect_on_completion_response() {
        use rig_core::completion::CompletionResponse;

        let sm = sm_with_pending_stop();
        let (hook, _rx) = SessionHook::with_channel();
        let hook = hook.with_state_manager(&sm);

        let response = CompletionResponse {
            choice: OneOrMany::one(AssistantContent::Text(
                rig_core::completion::message::Text::new("final answer"),
            )),
            usage: rig_core::completion::Usage::default(),
            raw_response: crate::mock::completion_model::MockModelResponse {
                content: "final answer".into(),
                is_tool_call: false,
            },
            message_id: None,
        };

        let action =
            rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_completion_response(
                &hook,
                &user_msg("next"),
                &response,
            )
            .await;

        assert_eq!(action, HookAction::Continue);
        assert!(
            sm.stop_pending(),
            "the flag stays set until the next LLM boundary"
        );
    }

    // ── Orchestrator reply: the hook writes the prose row (ticket #294) ───
    //
    // Written FIRST against the locked design. `on_completion_response`
    // writes ONE Agent row, via `StateManager::add_assistant_message`, for an
    // orchestrator-lane response that carried a tool call: the response's
    // `parts.text` byte-identical, stamped with the response it just opened.
    // A text-only response writes nothing (the turn loop owns the final row).
    // Sub-agent hooks carry no StateManager and never write.

    /// H-1 — a response carrying [Text "A", ToolCall] sets `has_tool_call`
    /// and the hook writes exactly one Agent row "A" stamped with the open
    /// response's id; a [Text "A"]-only response writes no row.
    #[tokio::test]
    async fn orchestrator_hook_writes_the_prose_row_only_when_the_response_carried_a_tool_call() {
        use crate::state::StateManager;
        use crate::ui::app_state::MessageRole;

        // (a) extract_content_from_response: the flag follows the ToolCall.
        let choice_with_call = OneOrMany::many([
            AssistantContent::text("A"),
            AssistantContent::tool_call("1", "todo", serde_json::json!({})),
        ])
        .unwrap();
        let parts = extract_content_from_response(&choice_with_call);
        assert!(
            parts.has_tool_call,
            "a response with a tool call must set has_tool_call"
        );
        assert_eq!(parts.text, "A");

        let choice_text_only = OneOrMany::one(AssistantContent::text("A"));
        let parts = extract_content_from_response(&choice_text_only);
        assert!(
            !parts.has_tool_call,
            "a text-only response must not set has_tool_call"
        );

        // (b) on_completion_response writes the row for (a): exactly one
        //     Agent row "A", stamped with the response the hook opened.
        let sm = StateManager::new_arc();
        let (hook, _rx) = SessionHook::with_channel();
        let hook = hook.with_state_manager(&sm);
        let response = CompletionResponse {
            choice: choice_with_call,
            usage: rig_core::completion::Usage::default(),
            raw_response: crate::mock::completion_model::MockModelResponse {
                content: "A".into(),
                is_tool_call: true,
            },
            message_id: None,
        };
        let action =
            rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_completion_response(
                &hook,
                &user_msg("next"),
                &response,
            )
            .await;
        assert_eq!(action, HookAction::Continue);
        let state = sm.get_state();
        let agent_rows: Vec<&crate::ui::app_state::ChatMessage> = state
            .chat
            .messages
            .iter()
            .filter(|m| m.role == MessageRole::Agent)
            .collect();
        assert_eq!(
            agent_rows.len(),
            1,
            "the hook writes exactly one row; transcript={:?}",
            state.chat.messages
        );
        assert_eq!(agent_rows[0].content, "A");
        assert!(
            agent_rows[0].response_id.is_some(),
            "the row is stamped with the response the hook opened"
        );
        assert_eq!(
            agent_rows[0].response_id,
            sm.current_response_id(),
            "the row's response_id is the open response's id"
        );

        // (c) the text-only response writes NO row — the turn loop owns the
        //     final reply's row.
        let sm = StateManager::new_arc();
        let (hook, _rx) = SessionHook::with_channel();
        let hook = hook.with_state_manager(&sm);
        let response = CompletionResponse {
            choice: choice_text_only,
            usage: rig_core::completion::Usage::default(),
            raw_response: crate::mock::completion_model::MockModelResponse {
                content: "A".into(),
                is_tool_call: false,
            },
            message_id: None,
        };
        let action =
            rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_completion_response(
                &hook,
                &user_msg("next"),
                &response,
            )
            .await;
        assert_eq!(action, HookAction::Continue);
        assert!(
            sm.get_state().chat.messages.is_empty(),
            "a text-only response must write no row"
        );
    }

    /// H-2 — the row is the response text BYTE-IDENTICAL: no trim, and a
    /// tool-call response whose text is blank writes no row at all.
    #[tokio::test]
    async fn orchestrator_hook_row_is_byte_identical_and_blank_prose_writes_no_row() {
        use crate::state::StateManager;
        use crate::ui::app_state::MessageRole;

        async fn on_response(hook: &SessionHook, choice: OneOrMany<AssistantContent>) {
            let response = CompletionResponse {
                choice,
                usage: rig_core::completion::Usage::default(),
                raw_response: crate::mock::completion_model::MockModelResponse {
                    content: String::new(),
                    is_tool_call: true,
                },
                message_id: None,
            };
            let action =
                rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_completion_response(
                    hook,
                    &user_msg("next"),
                    &response,
                )
                .await;
            assert_eq!(action, HookAction::Continue);
        }

        // Surrounding whitespace survives: no trim.
        let sm = StateManager::new_arc();
        let (hook, _rx) = SessionHook::with_channel();
        let hook = hook.with_state_manager(&sm);
        let choice = OneOrMany::many([
            AssistantContent::text("  padded\n\n"),
            AssistantContent::tool_call("1", "todo", serde_json::json!({})),
        ])
        .unwrap();
        on_response(&hook, choice).await;
        let rows: Vec<String> = sm
            .get_state()
            .chat
            .messages
            .iter()
            .filter(|m| m.role == MessageRole::Agent)
            .map(|m| m.content.clone())
            .collect();
        assert_eq!(rows, vec!["  padded\n\n".to_string()], "byte-identical");

        // Blank prose + a tool call: no row (never a blank Agent row).
        let sm = StateManager::new_arc();
        let (hook, _rx) = SessionHook::with_channel();
        let hook = hook.with_state_manager(&sm);
        let choice = OneOrMany::many([
            AssistantContent::text("   "),
            AssistantContent::tool_call("1", "todo", serde_json::json!({})),
        ])
        .unwrap();
        on_response(&hook, choice).await;
        assert!(
            sm.get_state().chat.messages.is_empty(),
            "blank prose must write no row"
        );
    }

    /// N10 — a response that will produce NO row (blank text, no tool call)
    /// must not leave its thinking staged: the NEXT row appended
    /// (`add_assistant_message("x")`) carries no thinking blocks. (I5 —
    /// thinking is staged only for responses that produce a row.)
    #[tokio::test]
    async fn rowless_response_does_not_leak_its_thinking_into_the_next_row() {
        use crate::state::StateManager;

        let sm = StateManager::new_arc();
        let (hook, _rx) = SessionHook::with_channel();
        let hook = hook.with_state_manager(&sm).with_preserve_reasoning(true);

        // Blank text, no tool call, WITH a thinking block.
        let choice = OneOrMany::many([
            AssistantContent::Reasoning(
                rig_core::completion::message::Reasoning::new_with_signature(
                    "private thoughts",
                    Some("sig-1".to_string()),
                ),
            ),
            AssistantContent::text(""),
        ])
        .unwrap();
        let response = CompletionResponse {
            choice,
            usage: rig_core::completion::Usage::default(),
            raw_response: crate::mock::completion_model::MockModelResponse {
                content: String::new(),
                is_tool_call: false,
            },
            message_id: None,
        };
        let action =
            rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_completion_response(
                &hook,
                &user_msg("next"),
                &response,
            )
            .await;
        assert_eq!(action, HookAction::Continue);

        sm.add_assistant_message("x".to_string());
        let state = sm.get_state();
        let last = state.chat.messages.last().expect("the row exists");
        assert_eq!(last.content, "x");
        assert!(
            last.thinking.is_empty(),
            "a row-less response's thinking must not attach to a later row; got {:?}",
            last.thinking
        );
    }

    #[tokio::test]
    async fn subagent_hook_ignores_stop_pending() {
        // Sub-agent hooks are built without a StateManager: a pending
        // orchestrator stop must never reach them (delegate = one tool call).
        let sm = sm_with_pending_stop();
        let (hook, mut rx) = SessionHook::with_channel();
        let hook = hook
            .with_source(MessageSource::SubAgent {
                role: "reviewer".into(),
            })
            .with_sub_agent_gate(None);

        let action =
            rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_completion_call(
                &hook,
                &user_msg("next"),
                &[],
            )
            .await;
        assert_eq!(action, HookAction::Continue);

        let tool = rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_tool_call(
            &hook,
            "bash",
            None,
            "internal-1",
            "{}",
        )
        .await;
        assert_eq!(tool, ToolCallHookAction::Continue);

        // Events: CompletionRequest + ToolCall only — no synthetic result.
        assert!(matches!(
            rx.try_recv().map(|e| e.event),
            Ok(AgentEvent::CompletionRequest { .. })
        ));
        assert!(matches!(
            rx.try_recv().map(|e| e.event),
            Ok(AgentEvent::ToolCall { .. })
        ));
        assert!(rx.try_recv().is_err());
        assert!(
            sm.stop_pending(),
            "sanity: the orchestrator stop stayed pending"
        );
    }

    #[tokio::test]
    async fn hook_whose_state_manager_was_dropped_ignores_stop() {
        let sm = sm_with_pending_stop();
        let (hook, _rx) = SessionHook::with_channel();
        let hook = hook.with_state_manager(&sm);
        drop(sm);

        let action =
            rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_completion_call(
                &hook,
                &user_msg("next"),
                &[],
            )
            .await;
        assert_eq!(action, HookAction::Continue);
        let tool = rig_core::agent::PromptHook::<crate::mock::MockCompletionModel>::on_tool_call(
            &hook,
            "bash",
            None,
            "internal-1",
            "{}",
        )
        .await;
        assert_eq!(tool, ToolCallHookAction::Continue);
    }
}

/// Sub-agent-only hook state. `SessionHook: Clone` shallow-copies Arc handles,
/// so `last_history` must stay behind an `Arc` — otherwise the clone handed to
/// the agent and the `Arc<SessionHook>` handed to the caller would diverge.
#[derive(Clone)]
struct SubAgentGate {
    /// Terminate before a request whose predecessor already reported more
    /// input tokens than this. `None` = gate disabled; snapshotting still happens.
    budget: Option<usize>,
    /// History as of the most recent `on_completion_call` — exactly the full
    /// history rig would carry in a `PromptCancelled` at that instant. Empty
    /// until the first call (and forever under hookless Ollama).
    last_history: Arc<Mutex<Vec<Message>>>,
}

#[derive(Clone)] // NOTE: Clone only shallow-copies the Arc handles
pub struct SessionHook {
    /// Channel sender for streaming events
    event_sender: Option<mpsc::UnboundedSender<SourcedEvent>>,
    /// The lane every emitted event is stamped with. Defaults to
    /// [`MessageSource::Human`] (the orchestrator); a sub-agent's hook sets
    /// [`MessageSource::SubAgent`] via [`SessionHook::with_source`] so its
    /// events reach the shared receiver tagged with the role.
    source: MessageSource,
    /// Reference to session stats for token tracking
    #[allow(dead_code)]
    stats: Arc<Mutex<SessionStats>>,
    /// Weak reference to the `StateManager`, used by `on_completion_call` to
    /// gate in-loop compaction (see `mid-compaction.md` § 3 Step 1). Weak so
    /// the hook never extends the manager's lifetime — the agent owns the
    /// hook, and the manager owns the agent indirectly via the registry, so
    /// an `Arc` here would cycle.
    state_manager: Option<Weak<crate::state::StateManager>>,
    /// Set only on a sub-agent's hook (by `build_sub_agent`): the context
    /// budget gate plus the per-request history snapshot the delegate tool
    /// reads to summarise an interrupted delegation.
    sub_agent: Option<SubAgentGate>,
    /// Cooperative pause gate for pausable sub-agents, set via
    /// [`SessionHook::with_pause`]. When present, `on_completion_call` and
    /// `on_tool_call` must park at [`crate::state::PauseGate::checkpoint`]
    /// before doing anything else, so a paused sub-agent halts at the next
    /// LLM-call or tool-dispatch boundary — never mid-tool.
    pause_gate: Option<Arc<crate::state::PauseGate>>,
    /// Resolved-at-construction copy of the provider's
    /// `preserve_reasoning` knob. When `false`, the capture seam drops
    /// every thinking block before it can reach `AgentEvent` — single
    /// strip seam per design §3.3; defaults `false` so a hook that was
    /// never told about the knob cannot accidentally start capturing.
    preserve_reasoning: bool,
    /// Pairing id of the in-flight sniffed call, stashed by
    /// `on_completion_call` for `on_completion_response` to echo. `Arc`
    /// because `SessionHook: Clone` — the agent runs on a clone of the hook
    /// the builder returned, and both must see the same counter.
    sniff_id: Arc<AtomicU64>,
    /// Provider/model names for the sniff record. The hook is generic over
    /// the model *type*, which carries no name, so the pair is stamped in at
    /// agent-build time via [`SessionHook::with_wire_label`].
    wire: Option<crate::sniff::WireLabel>,
}

impl SessionHook {
    /// Create a new session hook
    pub fn new(event_sender: Option<mpsc::UnboundedSender<SourcedEvent>>) -> Self {
        Self {
            event_sender,
            source: MessageSource::Human,
            stats: Arc::new(Mutex::new(SessionStats::new())),
            state_manager: None,
            sub_agent: None,
            pause_gate: None,
            preserve_reasoning: false,
            sniff_id: Arc::new(AtomicU64::new(0)),
            wire: None,
        }
    }

    /// Create a new session hook with shared stats tracking
    pub fn with_context_tracking(
        event_sender: Option<mpsc::UnboundedSender<SourcedEvent>>,
        stats: Arc<Mutex<SessionStats>>,
    ) -> Self {
        Self {
            event_sender,
            source: MessageSource::Human,
            stats,
            state_manager: None,
            sub_agent: None,
            pause_gate: None,
            preserve_reasoning: false,
            sniff_id: Arc::new(AtomicU64::new(0)),
            wire: None,
        }
    }

    /// Stamp this hook's emitted events with a lane. Builder-style; returns
    /// `self` for chaining. Defaults to [`MessageSource::Human`]; a sub-agent
    /// hook sets [`MessageSource::SubAgent`] so its `ToolCall`/`ToolResult`/
    /// `CompletionResponse` events reach the shared receiver tagged with the
    /// role.
    pub fn with_source(mut self, source: MessageSource) -> Self {
        self.source = source;
        self
    }

    /// Wire this hook to a `StateManager` so it can gate in-loop compaction
    /// from `on_completion_call`. Builder-style; returns `self` for chaining.
    ///
    /// The hook stores a `Weak`, so passing a fresh `Arc` is safe — the hook
    /// will silently no-op if the manager has been dropped.
    pub fn with_state_manager(mut self, sm: &Arc<crate::state::StateManager>) -> Self {
        self.state_manager = Some(Arc::downgrade(sm));
        self
    }

    /// Mark this hook as a sub-agent's and give it a context budget in input
    /// tokens. Called only from `build_sub_agent`. A `None` budget disables the
    /// proactive gate; history snapshotting happens either way.
    pub fn with_sub_agent_gate(mut self, budget: Option<usize>) -> Self {
        self.sub_agent = Some(SubAgentGate {
            budget,
            last_history: Arc::new(Mutex::new(Vec::new())),
        });
        self
    }

    /// Attach the cooperative pause gate of a pausable sub-agent. Builder-
    /// style; returns `self` for chaining. Called from `build_sub_agent` for
    /// every sub-agent — the Ollama lane never attaches this hook to its
    /// agent (hookless by type), so its gate is never awaited and it is not
    /// pausable. With a gate, `on_completion_call` and `on_tool_call`
    /// park at [`crate::state::PauseGate::checkpoint`] at the very top —
    /// before any event emission — so a paused sub-agent halts at the next
    /// LLM-call or tool-dispatch boundary, never mid-tool. A hook without a
    /// gate behaves exactly as before.
    pub fn with_pause(mut self, gate: Arc<crate::state::PauseGate>) -> Self {
        self.pause_gate = Some(gate);
        self
    }

    /// The history as of the last `on_completion_call`. Empty for an
    /// orchestrator hook, for a hookless (Ollama) sub-agent, and before the
    /// first request.
    pub fn history_snapshot(&self) -> Vec<Message> {
        self.sub_agent
            .as_ref()
            .map(|gate| gate.last_history.lock().unwrap().clone())
            .unwrap_or_default()
    }

    /// The lane this hook stamps on its emitted events.
    pub fn source(&self) -> &MessageSource {
        &self.source
    }

    /// Get a clone of the current session stats
    pub fn get_stats(&self) -> SessionStats {
        self.stats.lock().unwrap().clone()
    }

    /// Create a new session hook with a new event channel (backward compatible)
    pub fn with_channel() -> (Self, mpsc::UnboundedReceiver<SourcedEvent>) {
        let (sender, receiver) = mpsc::unbounded_channel();
        (
            Self {
                event_sender: Some(sender),
                source: MessageSource::Human,
                stats: Arc::new(Mutex::new(SessionStats::new())),
                state_manager: None,
                sub_agent: None,
                pause_gate: None,
                preserve_reasoning: false,
                sniff_id: Arc::new(AtomicU64::new(0)),
                wire: None,
            },
            receiver,
        )
    }

    /// Tell this hook whether to capture Anthropic thinking blocks at the
    /// capture seam. Builder-style; returns `self` for chaining. Defaults
    /// to `false` on the struct; the Anthropic agent-build path passes the
    /// resolved bool so its captures honour the configured knob from the
    /// first prompt.
    pub fn with_preserve_reasoning(mut self, preserve: bool) -> Self {
        self.preserve_reasoning = preserve;
        self
    }

    /// Observation seam for the `preserve_reasoning` knob — the value the
    /// capture seam will consult on the next prompt.
    pub fn preserve_reasoning(&self) -> bool {
        self.preserve_reasoning
    }

    /// Stamp this hook with the provider/model names the `PEAKBOT_SNIFF`
    /// records carry. Builder-style; returns `self` for chaining. Called at
    /// every agent-build site, because that is the only place where the model
    /// *type* the hook is generic over has a name.
    pub fn with_wire_label(mut self, provider: String, model: String) -> Self {
        self.wire = Some(crate::sniff::WireLabel { provider, model });
        self
    }

    /// A graceful Stop is pending. Only the orchestrator hook holds a
    /// `StateManager`, so sub-agent hooks never see it (`delegate` finishes).
    fn stop_requested(&self) -> bool {
        self.state_manager
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|sm| sm.stop_pending())
    }

    fn emit(&self, event: AgentEvent) {
        if let Some(ref sender) = self.event_sender {
            let _ = sender.send(SourcedEvent {
                source: self.source.clone(),
                event,
            });
        }
    }
}

/// Provider-agnostic input token count. Under caching, `input_tokens` is
/// unreliable (Anthropic = uncached only; OpenAI = folded). Use
/// `total_tokens - output_tokens`, falling back to `input_tokens` if unset.
fn input_context_tokens(usage: &rig_core::completion::Usage) -> u64 {
    usage
        .total_tokens
        .saturating_sub(usage.output_tokens)
        .max(usage.input_tokens)
}

/// Everything we keep from one assistant response.
struct AssistantParts {
    /// Prose for the transcript.
    text: String,
    /// Flattened reasoning text — the existing display/telemetry string.
    /// Kept as-is so nothing downstream of the current behaviour moves.
    reasoning: Option<String>,
    /// Lossless thinking blocks for wire replay. Empty when the knob is
    /// off, when the provider is not Anthropic, or when the model did
    /// not think. Order is wire order.
    thinking: Vec<crate::reasoning::ThinkingBlock>,
    /// Whether the response requested a tool call (so it is not rig's final one).
    has_tool_call: bool,
}

/// Map one rig `ReasoningContent` to one or zero `ThinkingBlock`s.
///
/// `ReasoningContent::Summary` is OpenAI-shaped and never carries a
/// signature, so it doesn't reach the thinking-array path — it only
/// contributes to the flattened display string.
fn reasoning_content_to_thinking(
    rc: &rig_core::completion::message::ReasoningContent,
) -> Option<crate::reasoning::ThinkingBlock> {
    use crate::reasoning::ThinkingBlock;
    use rig_core::completion::message::ReasoningContent;
    match rc {
        ReasoningContent::Text { text, signature } => Some(ThinkingBlock::Thinking {
            text: text.clone(),
            // Anthropic: signature is a provider-issued MAC, opaque in / opaque
            // out. The wire seam later drops the block when this is empty
            // (replaying an unsigned block is a guaranteed 400).
            signature: signature.clone().unwrap_or_default(),
        }),
        ReasoningContent::Redacted { data } => Some(ThinkingBlock::Redacted { data: data.clone() }),
        // Encrypted is the same wall as Redacted from a routing standpoint:
        // opaque ciphertext to replay, nothing to display, summarise, or log.
        // Same variant simplifies the boundary — there is one type-level
        // "opaque" payload, not two.
        ReasoningContent::Encrypted(data) => Some(ThinkingBlock::Redacted { data: data.clone() }),
        // Summary is OpenAI-shaped reasoning summary text — Anthropic has no
        // signature to honour, and the design routes summaries through the
        // display string only.
        ReasoningContent::Summary(_) => None,
        _ => None,
    }
}

/// Extract text, reasoning, and the lossless thinking blocks from the
/// response choice. The thinking-blocks path runs for every rig
/// AssistantContent variant today; the SessionHook capture seam
/// applies the `preserve_reasoning` knob and zeroes the vec when off.
fn extract_content_from_response(choice: &OneOrMany<AssistantContent>) -> AssistantParts {
    let mut text = String::new();
    let mut reasoning = None;
    let mut thinking: Vec<crate::reasoning::ThinkingBlock> = Vec::new();
    let mut has_tool_call = false;

    for item in choice.iter() {
        match item {
            AssistantContent::Text(t) => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&t.to_string());
            }
            AssistantContent::Reasoning(r) => {
                // Build the existing display string for backwards compatibility
                // (the display path and stats counters read it) and the lossless
                // thinking-block vec in one pass.
                let mut reasonings = String::new();
                for rc in &r.content {
                    if let Some(block) = reasoning_content_to_thinking(rc) {
                        thinking.push(block);
                    }
                    match rc {
                        rig_core::completion::message::ReasoningContent::Text {
                            text: t, ..
                        } => {
                            if !reasonings.is_empty() {
                                reasonings.push('\n');
                            }
                            reasonings.push_str(t);
                        }
                        rig_core::completion::message::ReasoningContent::Summary(s) => {
                            if !reasonings.is_empty() {
                                reasonings.push('\n');
                            }
                            reasonings.push_str(s);
                        }
                        _ => {}
                    }
                }
                if !reasonings.is_empty() {
                    reasoning = Some(reasonings);
                }
            }
            // Tool calls and images are not prose — they reach the UI as their
            // own ChatMessage (or not at all); synthesising a text placeholder
            // here leaks a literal into the transcript.
            AssistantContent::ToolCall(_) => has_tool_call = true,
            AssistantContent::Image(_) => {}
        }
    }

    AssistantParts {
        text,
        reasoning,
        thinking,
        has_tool_call,
    }
}

impl<M: CompletionModel> PromptHook<M> for SessionHook {
    /// Called before the prompt is sent. Three responsibilities:
    /// 1. Emit a `CompletionRequest` event for observers (cost tracker, UI).
    /// 2. **Sub-agent gate** (sub-agent hooks only): snapshot the history rig
    ///    is about to send — the delegate tool summarises it if the run fails —
    ///    and terminate with reason `"subagent-context"` when the previous
    ///    request already blew the role's context budget.
    /// 3. **Gate in-loop compaction**: if the wired `StateManager` says
    ///    `needs_compaction()`, terminate the agentic loop with reason
    ///    `"compact"`. The caller (`process_message_internal`) catches this,
    ///    runs `force_compact().await` synchronously, and re-enters
    ///    `prompt_with_history` with the compacted state.
    ///
    /// This is the right boundary because `on_completion_call` fires
    /// *immediately before each wire request* — the request that's about to
    /// blow the context. The loop guard against infinite terminate-restart
    /// cycles lives in `apply_compaction` (which clears
    /// `last_input_tokens`), not here. See `mid-compaction.md` for the full
    /// design.
    async fn on_completion_call(&self, prompt: &Message, history: &[Message]) -> HookAction {
        // Park before anything else: a paused sub-agent halts at this
        // boundary without emitting the request event (park, then emit).
        if let Some(g) = &self.pause_gate {
            g.checkpoint().await;
        }
        // Graceful Stop: no further LLM call. Checked before the sniff and the
        // CompletionRequest event, since no request is going out.
        if self.stop_requested() {
            return HookAction::terminate(STOP_REASON);
        }
        // Sniff first: the `req` line must be on disk before the call leaves,
        // so a hung or killed request still leaves its input behind.
        if crate::sniff::enabled() {
            let id = crate::sniff::next_id();
            self.sniff_id.store(id, Ordering::Relaxed);
            crate::sniff::write_record(&crate::sniff::request_record(
                id,
                self.source.lane_label(),
                self.wire.clone(),
                prompt,
                history,
            ));
        }

        if let Some(ref sender) = self.event_sender {
            let event = AgentEvent::CompletionRequest {
                message_count: history.len() + 1,
                estimated_tokens: None,
                timestamp: Utc::now(),
            };
            let _ = sender.send(SourcedEvent {
                source: self.source.clone(),
                event,
            });
        }

        // Sub-agent budget gate. `history ++ [prompt]` is exactly what rig
        // would put in a `PromptCancelled` here, so snapshot before deciding —
        // the gate-fire and the error paths then see identical history.
        if let Some(gate) = &self.sub_agent {
            let mut full = history.to_vec();
            full.push(prompt.clone());
            *gate.last_history.lock().unwrap() = full;

            let last_input = self.stats.lock().unwrap().last_input_tokens().unwrap_or(0) as usize;
            if let Some(budget) = gate.budget
                && last_input > budget
            {
                tracing::info!(
                    last_input,
                    budget,
                    "Sub-agent context budget crossed, terminating before the oversized request"
                );
                return HookAction::terminate("subagent-context");
            }
        }

        // In-loop compaction gate. Only fires when a StateManager is wired.
        if let Some(weak) = self.state_manager.as_ref()
            && let Some(sm) = weak.upgrade()
            && sm.needs_compaction()
        {
            tracing::info!("Compaction threshold crossed mid-loop, terminating to compact");
            return HookAction::terminate("compact");
        }

        HookAction::Continue
    }

    /// Called after response - emit event and check for interruptions.
    /// This is the right place for interruption checks because we have usage data here
    /// and it fires at LLM boundaries (before tool execution).
    async fn on_completion_response(
        &self,
        _prompt: &Message,
        response: &CompletionResponse<M::Response>,
    ) -> HookAction {
        let usage = &response.usage;
        let input_tokens = input_context_tokens(usage);

        // Log the provider-native `raw` next to rig's normalised `choice`:
        // a thinking block present in one and missing from the other
        // localises rig-mapping loss in a single glance (design §1).
        if crate::sniff::enabled() {
            let usage_json = serde_json::to_value(usage).unwrap_or(serde_json::Value::Null);
            crate::sniff::write_record(&crate::sniff::response_record(
                self.sniff_id.load(Ordering::Relaxed),
                self.source.lane_label(),
                self.wire.clone(),
                &response.raw_response,
                &response.choice,
                &usage_json,
            ));
        }

        // Update the session stats with this request's usage
        // This is critical for ContextManager to track actual token counts.
        // The stamp is read here, at response time: it is the freshness fact
        // for the gate, and the same value rides the event so the UI task's
        // write of this same response is judged against the same generation.
        let generation = match self.stats.lock() {
            Ok(mut stats) => {
                let generation = stats.compaction_generation();
                stats.add_request(
                    self.source.lane_label(),
                    input_tokens,
                    usage.output_tokens,
                    0.0, // Cost is calculated externally
                    generation,
                );
                generation
            }
            Err(_) => 0,
        };

        // Extract content and reasoning from response using rig's API.
        let parts = extract_content_from_response(&response.choice);

        // Strip seam (design §3.3): knob-off means the blocks never
        // exist for us — not stored, not persisted, not rendered, not
        // replayed. Anywhere later would leave signatures on disk that
        // a knob flip could silently resurrect.
        let thinking = if self.preserve_reasoning {
            parts.thinking
        } else {
            Vec::new()
        };

        // Open the response here, not from the event-processor task: rig awaits
        // this hook inline and `prompt_with_history` only returns afterwards, so
        // the main loop's `add_assistant_message` is guaranteed to see the
        // blocks. The spawned task had no such happens-before edge and lost
        // text-turn thinking. The gate is the lane predicate — sub-agent hooks
        // carry no StateManager, so the lane check is what excludes them.
        //
        // Blocks are staged only for a response that produces a transcript
        // row — it speaks, or it carries a tool call (whose row the hook
        // writes right below). A row-less response stages nothing, so its
        // blocks cannot leak onto the next row; the call itself still runs,
        // because a response without thinking must close the previous
        // response's group.
        if self.source.is_orchestrator_lane()
            && let Some(weak) = self.state_manager.as_ref()
            && let Some(sm) = weak.upgrade()
        {
            let speaks = !parts.text.trim().is_empty();
            sm.begin_response(if speaks || parts.has_tool_call {
                thinking.clone()
            } else {
                Vec::new()
            });
            // Inline (not via the event task) so the row lands before rig
            // returns and precedes this response's ToolCall rows. A blank
            // text writes no row — never a blank Agent row.
            if parts.has_tool_call {
                sm.add_assistant_message(parts.text.clone());
            }
        }

        if let Some(ref sender) = self.event_sender {
            // Emit event with per-request token counts; no cost model, so cost rides at 0.0.
            let event = AgentEvent::CompletionResponse {
                content: parts.text,
                reasoning: parts.reasoning,
                thinking,
                usage: EventTokenUsage {
                    input_tokens,
                    output_tokens: usage.output_tokens,
                    total_tokens: input_tokens + usage.output_tokens,
                    cost: 0.0, // no cost model in live events
                    generation,
                },
                timestamp: Utc::now(),
            };
            let _ = sender.send(SourcedEvent {
                source: self.source.clone(),
                event,
            });
        }

        // Context compaction is handled by ContextManager at the top of the
        // AgentRunner loop (before the next LLM call), not here. Terminating
        // mid-response would throw away the LLM's output and previously caused
        // an infinite retry loop (see compactfuck.md Bug #2 and #3).
        HookAction::Continue
    }

    /// A hallucinated tool name must not abort the whole turn (#223): hand the
    /// model a synthetic error naming the real tools so it can self-correct.
    /// `Skip` degrades to `Fail` under `ToolChoice::None`, which PeakBot never sets.
    async fn on_invalid_tool_call(
        &self,
        ctx: &InvalidToolCallContext,
    ) -> InvalidToolCallHookAction {
        let available = if ctx.available_tools.is_empty() {
            "(no tools available)".to_string()
        } else {
            ctx.available_tools.join(", ")
        };
        let reason = format!(
            "Error: unknown tool `{}`. Available tools: {}. Pick one of those and retry.",
            ctx.tool_name, available
        );

        // Surface it in the transcript — otherwise the recovery is invisible and
        // the wasted round-trip looks like the model stalling.
        if let Some(weak) = self.state_manager.as_ref()
            && let Some(sm) = weak.upgrade()
        {
            sm.add_system_message(format!(
                "⚠️  Model called unknown tool `{}` — sent a synthetic error and asked it to retry.",
                ctx.tool_name
            ));
        }

        InvalidToolCallHookAction::skip(reason)
    }

    /// Called before tool invocation - emit event
    async fn on_tool_call(
        &self,
        tool_name: &str,
        tool_call_id: Option<String>,
        internal_call_id: &str,
        args: &str,
    ) -> ToolCallHookAction {
        // Park before dispatching: a paused sub-agent halts at the tool
        // boundary, never mid-tool.
        if let Some(g) = &self.pause_gate {
            g.checkpoint().await;
        }
        // rig 0.38.2 never hands hooks the provider's real tool_call.id
        // (mod.rs builds the wire result from it two lines later) — this
        // is PeakBot's own correlation handle, paired by equality with
        // the ToolResult row in `sanitize_tool_pairs`.
        let call_id = tool_call_id.or(Some(internal_call_id.to_string()));
        if self.event_sender.is_some() {
            // Stamp the call with the response that requested it. The
            // transcript row is appended later by the event-processing task,
            // which cannot recover this after the fact — off the orchestrator
            // lane there is no response to name.
            let response_id = if self.source.is_orchestrator_lane() {
                self.state_manager
                    .as_ref()
                    .and_then(|weak| weak.upgrade())
                    .and_then(|sm| sm.current_response_id())
            } else {
                None
            };
            self.emit(AgentEvent::ToolCall {
                tool_name: tool_name.to_string(),
                arguments: args.to_string(),
                call_id: call_id.clone(),
                response_id,
                timestamp: Utc::now(),
            });
        }
        if self.stop_requested() {
            // rig skips `on_tool_result` for a skipped call, so the pair's
            // result row is emitted here.
            self.emit(AgentEvent::ToolResult {
                tool_name: tool_name.to_string(),
                arguments: args.to_string(),
                result: SKIPPED_BY_STOP.to_string(),
                success: false,
                call_id,
                timestamp: Utc::now(),
            });
            return ToolCallHookAction::skip(SKIPPED_BY_STOP);
        }
        ToolCallHookAction::Continue
    }

    /// Called after tool result - just emit event, no interruption logic here.
    /// All interruption checks happen in on_completion_response.
    async fn on_tool_result(
        &self,
        tool_name: &str,
        tool_call_id: Option<String>,
        internal_call_id: &str,
        args: &str,
        result: &str,
    ) -> HookAction {
        if let Some(ref sender) = self.event_sender {
            let event = AgentEvent::ToolResult {
                tool_name: tool_name.to_string(),
                arguments: args.to_string(),
                result: result.to_string(),
                success: !result.starts_with("Error:"),
                // Correlation handle, not the provider's id — see on_tool_call above.
                call_id: tool_call_id.or(Some(internal_call_id.to_string())),
                timestamp: Utc::now(),
            };
            let _ = sender.send(SourcedEvent {
                source: self.source.clone(),
                event,
            });
        }
        HookAction::Continue
    }
}
