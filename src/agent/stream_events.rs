//! The payload of each trace event a model call records, built from plain
//! data. The caller records the event.

use super::context_ledger::estimate_tokens;
use super::runner_activity::RunnerActivitySample;
use super::stream_policy::{
    ACTION_BOUNDARY_INTENT_HIT_LIMIT, CallProgress, ModelProgressState,
    NO_ASSISTANT_CONTENT_OUTPUT_MULTIPLIER, REPAIR_NO_CONTENT_PROGRESS_FRAME_LIMIT, StreamLimits,
};
use super::throughput::{
    MODEL_PROGRESS_TOOL_JSON_SLACK_SECONDS, MODEL_PROGRESS_VARIANCE_MULTIPLIER,
    MODEL_PROGRESS_WARMUP_SECONDS, ModelProgressProjection,
};
use super::{ActionBoundaryInterrupt, Provider};
use crate::openai_compatible::Dialect;
use crate::sha256::sha256_hex;
use anyhow::Result;
use mojentic::llm::CompletionConfig;
use mojentic::llm::gateway::{ReasoningEffort, ResponseFormat, StreamMetrics, StreamProgress};
use mojentic::llm::models::{LlmMessage, LlmToolCall};
use mojentic::llm::tools::LlmTool;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Duration;

pub(super) const RESPONSE_TOOL_CALL_ARGUMENT_MAX_CHARS: usize = 4_096;

/// What identifies one model call and stays fixed while it streams.
#[derive(Debug, Clone, Copy)]
pub(super) struct CallFacts<'a> {
    pub(super) turn: usize,
    pub(super) depth: usize,
    pub(super) model: &'a str,
    pub(super) packet_type: &'a str,
    pub(super) context_band: &'static str,
    pub(super) limits: StreamLimits,
}

/// How long a call has run, and how long since it last showed progress.
#[derive(Debug, Clone, Copy)]
pub(super) struct CallTiming {
    pub(super) elapsed: Duration,
    pub(super) since_observable_progress: Duration,
}

/// What one provider request sends, beyond the call's own facts.
pub(super) struct ProviderRequest<'a> {
    pub(super) provider: Provider,
    pub(super) messages: &'a [LlmMessage],
    pub(super) tools: &'a [Box<dyn LlmTool>],
    pub(super) completion_config: &'a CompletionConfig,
    pub(super) validation_repair_active: bool,
}

/// `llm.stream.projection`
pub(super) fn projection(facts: &CallFacts<'_>, projection: &ModelProgressProjection) -> Value {
    json!({
        "turn": facts.turn,
        "llm_call_depth": facts.depth,
        "model": facts.model,
        "packet_type": facts.packet_type,
        "expected_output_tokens": facts.limits.expected_output_tokens,
        "context_band": facts.context_band,
        "warmup_seconds": MODEL_PROGRESS_WARMUP_SECONDS,
        "tool_call_json_slack_seconds": MODEL_PROGRESS_TOOL_JSON_SLACK_SECONDS,
        "variance_multiplier": MODEL_PROGRESS_VARIANCE_MULTIPLIER,
        "conservative_tokens_per_second": projection.conservative_tokens_per_second,
        "throughput_sample_count": projection.sample_count,
        "expected_max_seconds": projection.expected_max_seconds,
        "allowed_seconds": projection.allowed_seconds,
        "initial_progress_state": ModelProgressState::WaitingForFirstToken.as_str(),
    })
}

/// `llm.progress.status`
pub(super) fn progress_status(
    facts: &CallFacts<'_>,
    progress: &CallProgress,
    timing: CallTiming,
    projection: &ModelProgressProjection,
    runner_activity: Option<&RunnerActivitySample>,
    automatic_interrupt: bool,
) -> Value {
    let elapsed_seconds = timing.elapsed.as_secs_f64();
    json!({
        "turn": facts.turn,
        "llm_call_depth": facts.depth,
        "model": facts.model,
        "progress_state": progress.state.as_str(),
        "elapsed_seconds": elapsed_seconds,
        "seconds_since_observable_progress": timing.since_observable_progress.as_secs_f64(),
        "allowed_seconds": projection.allowed_seconds,
        "projected_allowance_exceeded": elapsed_seconds > projection.allowed_seconds,
        "runner_activity_evidence": runner_activity.is_some_and(RunnerActivitySample::has_activity_evidence),
        "runner_inactivity_evidence": runner_activity.is_some_and(RunnerActivitySample::has_inactivity_evidence),
        "runner_activity": runner_activity,
        "stalled_candidate_checks": progress.stalled_candidate_checks,
        "automatic_interrupt": automatic_interrupt,
    })
}

/// `llm.progress.interrupted`
pub(super) fn stall_interrupted(
    facts: &CallFacts<'_>,
    progress: &CallProgress,
    timing: CallTiming,
    projection: &ModelProgressProjection,
    runner_activity: &RunnerActivitySample,
) -> Value {
    json!({
        "turn": facts.turn,
        "llm_call_depth": facts.depth,
        "model": facts.model,
        "progress_state": progress.state.as_str(),
        "elapsed_seconds": timing.elapsed.as_secs_f64(),
        "allowed_seconds": projection.allowed_seconds,
        "seconds_since_observable_progress": timing.since_observable_progress.as_secs_f64(),
        "stalled_candidate_checks": progress.stalled_candidate_checks,
        "runner_activity": runner_activity,
    })
}

/// `llm.provider_request.assembled`
pub(super) fn provider_request(facts: &CallFacts<'_>, request: ProviderRequest<'_>) -> Value {
    let ProviderRequest {
        provider,
        messages,
        tools,
        completion_config,
        validation_repair_active,
    } = request;
    let StreamLimits {
        max_thinking_only_tokens,
        repair_exit_thinking_tokens,
        ..
    } = facts.limits;
    let tool_descriptors = tools
        .iter()
        .map(|tool| tool.descriptor())
        .collect::<Vec<_>>();
    let response_format = match &completion_config.response_format {
        None => Value::Null,
        Some(ResponseFormat::Text) => json!({ "type": "text" }),
        Some(ResponseFormat::JsonObject { schema }) => json!({
            "type": "json_object",
            "schema": schema,
        }),
    };
    let thinking_disabled = completion_config.reasoning_effort == Some(ReasoningEffort::Disabled);
    let (effective_thinking_only_cap_tokens, effective_thinking_only_cap_source) =
        effective_thinking_only_cap(
            max_thinking_only_tokens,
            repair_exit_thinking_tokens,
            validation_repair_active,
            thinking_disabled,
        );

    json!({
        "schema_version": "provider_request.v1",
        "provider": provider,
        "provider_controls": match provider {
            Provider::Omlx => json!({
                "max_tokens": completion_config.max_tokens,
                "enable_thinking": match completion_config.reasoning_effort {
                    Some(ReasoningEffort::Disabled) => Some(false),
                    Some(ReasoningEffort::Enabled) => Some(true),
                    _ => None,
                },
                "reasoning_effort": completion_config.reasoning_effort.filter(|effort| !matches!(effort, ReasoningEffort::Disabled | ReasoningEffort::Enabled)),
                "chat_template_kwargs": completion_config.preserve_reasoning.then(|| json!({"preserve_thinking": true})),
                "context_window_source": "server_model_configuration",
            }),
            Provider::Ollama => json!({
                "num_predict": completion_config.max_tokens,
                "num_ctx": completion_config.num_ctx,
                "think": match completion_config.reasoning_effort {
                    Some(ReasoningEffort::Disabled) => json!(false),
                    Some(ReasoningEffort::Enabled) => json!(true),
                    effort => json!(effort),
                },
                "context_window_source": "request_options",
            }),
            Provider::Vllm => crate::openai_compatible::provider_controls(
                Dialect::Vllm,
                completion_config,
            ),
            Provider::Lmstudio => crate::openai_compatible::provider_controls(
                Dialect::Lmstudio,
                completion_config,
            ),
        },
        "turn": facts.turn,
        "llm_call_depth": facts.depth,
        "model": facts.model,
        "messages": messages,
        "tools": tool_descriptors,
        "completion": {
            "temperature": completion_config.temperature,
            "num_ctx": completion_config.num_ctx,
            "max_tokens": completion_config.max_tokens,
            // Mojentic 3.0 has one output limit, `max_tokens`. The key stays
            // null so provider_request.v1 packets keep their shape.
            "num_predict": Value::Null,
            "top_p": completion_config.top_p,
            "top_k": completion_config.top_k,
            "response_format": response_format,
            "reasoning_effort": completion_config.reasoning_effort,
            "reasoning_profile": completion_config.reasoning_profile,
            "preserve_reasoning": completion_config.preserve_reasoning,
            "max_model_interactions": completion_config.max_tool_iterations,
        },
        "harness_limits": {
            "max_thinking_only_tokens": max_thinking_only_tokens,
            "repair_exit_thinking_tokens": repair_exit_thinking_tokens,
            "validation_repair_active": validation_repair_active,
            "thinking_disabled": thinking_disabled,
            "effective_thinking_only_cap_tokens": effective_thinking_only_cap_tokens,
            "effective_thinking_only_cap_source": effective_thinking_only_cap_source,
        },
    })
}

fn effective_thinking_only_cap(
    max_thinking_only_tokens: usize,
    repair_exit_thinking_tokens: usize,
    validation_repair_active: bool,
    thinking_disabled: bool,
) -> (Option<usize>, &'static str) {
    if thinking_disabled {
        return (None, "provider_disabled");
    }
    let ordinary = (max_thinking_only_tokens > 0).then_some(max_thinking_only_tokens);
    let repair = (validation_repair_active && repair_exit_thinking_tokens > 0)
        .then_some(repair_exit_thinking_tokens);
    match (ordinary, repair) {
        (None, None) => (None, "disabled"),
        (Some(cap), None) => (Some(cap), "ordinary"),
        (None, Some(cap)) => (Some(cap), "validation_repair"),
        (Some(ordinary), Some(repair)) if repair <= ordinary => (Some(repair), "validation_repair"),
        (Some(ordinary), Some(_)) => (Some(ordinary), "ordinary"),
    }
}

/// `agent.stream.chunk`
pub(super) fn content_chunk(facts: &CallFacts<'_>, progress: &CallProgress, chunk: &str) -> Value {
    json!({
        "turn": facts.turn,
        "llm_call_depth": facts.depth,
        "chunk": progress.turn.content_chunks,
        "chars": chunk.len(),
        "total_chars": progress.turn.content_chars,
        "preview": limit_preview(chunk, 120),
    })
}

/// `llm.stream.tool_calls_completed`
pub(super) fn tool_calls_completed(facts: &CallFacts<'_>, calls: &[LlmToolCall]) -> Value {
    json!({
        "turn": facts.turn,
        "llm_call_depth": facts.depth,
        "tool_call_count": calls.len(),
        "tool_call_names": tool_call_names(calls),
    })
}

/// `llm.response.tool_call_normalized`, for the call at `response_index`.
pub(super) fn normalized_tool_call(
    facts: &CallFacts<'_>,
    calls: &[LlmToolCall],
    response_index: usize,
) -> Result<Value> {
    let call = &calls[response_index];
    let canonical_arguments = call.arguments.iter().collect::<BTreeMap<&String, &Value>>();
    let arguments_json = serde_json::to_string(&canonical_arguments)?;
    let arguments_complete =
        arguments_json.chars().count() <= RESPONSE_TOOL_CALL_ARGUMENT_MAX_CHARS;
    Ok(json!({
        "schema_version": "response_tool_call.v1",
        "turn": facts.turn,
        "llm_call_depth": facts.depth,
        "response_index": response_index,
        "response_tool_call_count": calls.len(),
        "tool_call_id": &call.id,
        "tool_name": &call.name,
        "argument_keys": canonical_arguments.keys().copied().collect::<Vec<_>>(),
        "arguments_json": arguments_complete.then_some(arguments_json.as_str()),
        "arguments_preview": limit_preview(
            &arguments_json,
            RESPONSE_TOOL_CALL_ARGUMENT_MAX_CHARS,
        ),
        "arguments_complete": arguments_complete,
        "arguments_json_chars": arguments_json.chars().count(),
        "arguments_sha256": sha256_hex(arguments_json.as_bytes()),
    }))
}

/// `llm.stream.thinking`
pub(super) fn thinking_chunk(
    facts: &CallFacts<'_>,
    progress: &CallProgress,
    thinking: &str,
) -> Value {
    json!({
        "turn": facts.turn,
        "llm_call_depth": facts.depth,
        "chunk": progress.turn.thinking_chunks,
        "call_chunk": progress.thinking_chunks,
        "chars": thinking.len(),
        "total_thinking_chars": progress.turn.thinking_chars,
        "call_thinking_chars": progress.thinking_chars,
        "preview": limit_preview(thinking, 240),
    })
}

/// `agent.action_boundary.interrupted`. `recent_thinking` is the text the
/// intent signal was found in.
pub(super) fn action_boundary_interrupt(
    facts: &CallFacts<'_>,
    progress: &CallProgress,
    recent_thinking: &str,
) -> ActionBoundaryInterrupt {
    ActionBoundaryInterrupt {
        turn: facts.turn,
        llm_call_depth: facts.depth,
        call_thinking_chars: progress.thinking_chars,
        call_thinking_estimated_tokens: progress.thinking_estimated_tokens(),
        action_boundary_interrupt_tokens: facts.limits.action_boundary_interrupt_tokens,
        action_intent_hits: progress.action_intent_hits,
        hit_limit: ACTION_BOUNDARY_INTENT_HIT_LIMIT,
        latest_preview: limit_preview(recent_thinking, 240),
    }
}

/// `llm.thinking_only_stream.action_transitioned`
pub(super) fn thinking_only_transition(
    facts: &CallFacts<'_>,
    progress: &CallProgress,
    thinking: &str,
) -> Value {
    let mut payload = thinking_interruption(facts, progress, thinking);
    payload["next_policy"] = json!("action_only_turn");
    payload
}

/// `agent.validation.repair_exit_interrupted`
pub(super) fn repair_exit_interrupted(
    facts: &CallFacts<'_>,
    progress: &CallProgress,
    thinking: &str,
) -> Value {
    let mut payload = thinking_interruption(facts, progress, thinking);
    payload["repair_exit_thinking_tokens"] = json!(facts.limits.repair_exit_thinking_tokens);
    payload
}

/// What every interruption by a thinking-token cap reports.
fn thinking_interruption(facts: &CallFacts<'_>, progress: &CallProgress, thinking: &str) -> Value {
    json!({
        "turn": facts.turn,
        "llm_call_depth": facts.depth,
        "call_thinking_chars": progress.thinking_chars,
        "call_thinking_estimated_tokens": progress.thinking_estimated_tokens(),
        "max_thinking_only_tokens": facts.limits.max_thinking_only_tokens,
        "expected_output_tokens": facts.limits.expected_output_tokens,
        "thinking_chunk_count": progress.thinking_chunks,
        "content_chars": progress.content_chars,
        "tool_call_count": progress.tool_call_count,
        "call_tool_call_progress_frame_count": progress.tool_call_progress_frames,
        "latest_preview": limit_preview(thinking, 240),
    })
}

/// `llm.stream.progress`
pub(super) fn progress_frame(
    facts: &CallFacts<'_>,
    progress: &CallProgress,
    frame: &StreamProgress,
) -> Value {
    json!({
        "turn": facts.turn,
        "llm_call_depth": facts.depth,
        "provider": &frame.provider,
        "frame_index": frame.frame_index,
        "done": frame.done,
        "content_chars": frame.content_chars,
        "thinking_chars": frame.thinking_chars,
        "tool_call_count": frame.tool_call_count,
        "accumulated_tool_call_count": frame.accumulated_tool_call_count,
        "stream_progress_frame_count": progress.turn.progress_frames,
        "call_stream_progress_frame_count": progress.progress_frames,
        "tool_call_progress_frame_count": progress.turn.tool_call_progress_frames,
        "call_tool_call_progress_frame_count": progress.tool_call_progress_frames,
        "progress_state": if frame.done { "DoneFrame" } else { progress.state.as_str() },
    })
}

/// `agent.validation.repair_no_content_interrupted`
pub(super) fn repair_no_content_interrupted(
    facts: &CallFacts<'_>,
    progress: &CallProgress,
    validation_repair_active: bool,
) -> Value {
    json!({
        "turn": facts.turn,
        "llm_call_depth": facts.depth,
        "expected_output_tokens": facts.limits.expected_output_tokens,
        "progress_frame_limit": REPAIR_NO_CONTENT_PROGRESS_FRAME_LIMIT,
        "call_stream_progress_frame_count": progress.progress_frames,
        "call_tool_call_progress_frame_count": progress.tool_call_progress_frames,
        "stream_progress_frame_count": progress.turn.progress_frames,
        "tool_call_progress_frame_count": progress.turn.tool_call_progress_frames,
        "turn_content_chars": progress.turn.content_chars,
        "call_content_chars": progress.content_chars,
        "turn_thinking_chars": progress.turn.thinking_chars,
        "call_thinking_chars": progress.thinking_chars,
        "validation_repair_active": validation_repair_active,
    })
}

/// `llm.stream.metrics`
pub(super) fn metrics(
    facts: &CallFacts<'_>,
    progress: &CallProgress,
    metrics: &StreamMetrics,
) -> Value {
    json!({
        "turn": facts.turn,
        "llm_call_depth": facts.depth,
        "provider": &metrics.provider,
        "total_duration_ns": metrics.total_duration_ns,
        "load_duration_ns": metrics.load_duration_ns,
        "prompt_eval_count": metrics.prompt_eval_count,
        "prompt_eval_duration_ns": metrics.prompt_eval_duration_ns,
        "eval_count": metrics.eval_count,
        "eval_duration_ns": metrics.eval_duration_ns,
        "tokens_per_second": metrics.tokens_per_second,
        "packet_type": facts.packet_type,
        "expected_output_tokens": facts.limits.expected_output_tokens,
        "context_band": facts.context_band,
        "turn_thinking_chars": progress.turn.thinking_chars,
        "call_thinking_chars": progress.thinking_chars,
    })
}

/// `llm.no_content_stream.hard_failed`
pub(super) fn no_content_hard_failed(facts: &CallFacts<'_>, progress: &CallProgress) -> Value {
    json!({
        "turn": facts.turn,
        "llm_call_depth": facts.depth,
        "observed_output_tokens_without_assistant_content": progress.turn.no_content_segment_tokens,
        "expected_output_tokens": facts.limits.expected_output_tokens,
        "multiplier": NO_ASSISTANT_CONTENT_OUTPUT_MULTIPLIER,
        "limit": facts.limits.no_assistant_content_tokens(),
        "turn_content_chars": progress.turn.content_chars,
        "call_content_chars": progress.content_chars,
        "turn_thinking_chars": progress.turn.thinking_chars,
        "call_thinking_chars": progress.thinking_chars,
        "tool_call_progress_frame_count": progress.turn.tool_call_progress_frames,
        "stream_progress_frame_count": progress.turn.progress_frames,
    })
}

/// `agent.stream.failed`
pub(super) fn stream_failed(facts: &CallFacts<'_>, progress: &CallProgress, error: &str) -> Value {
    json!({
        "turn": facts.turn,
        "llm_call_depth": facts.depth,
        "chunks": progress.turn.content_chunks,
        "chars": progress.turn.content_chars,
        "error": error,
    })
}

/// `llm.context_assembly.response`. `metrics` is the call's terminal metrics
/// chunk, if one arrived.
pub(super) fn response(
    facts: &CallFacts<'_>,
    progress: &CallProgress,
    elapsed: Duration,
    metrics: Option<&StreamMetrics>,
    tool_calls: &[LlmToolCall],
) -> Value {
    json!({
        "turn": facts.turn,
        "llm_call_depth": facts.depth,
        "duration_ms": elapsed.as_millis(),
        "time_to_first_token_ms": metrics.and_then(|metrics| metrics.time_to_first_token_ms),
        "first_token_kind": metrics.and_then(|metrics| metrics.first_token_kind.as_deref()),
        "request_duration_ms": metrics.and_then(|metrics| metrics.request_duration_ms),
        "content_chars": progress.content_chars,
        "content_estimated_tokens": estimate_tokens(progress.content_chars),
        "thinking_chars": progress.thinking_chars,
        "turn_thinking_chars": progress.turn.thinking_chars,
        "thinking_chunk_count": progress.thinking_chunks,
        "stream_progress_frame_count": progress.turn.progress_frames,
        "call_stream_progress_frame_count": progress.progress_frames,
        "tool_call_progress_frame_count": progress.turn.tool_call_progress_frames,
        "call_tool_call_progress_frame_count": progress.tool_call_progress_frames,
        "final_progress_state": progress.state.as_str(),
        "tool_call_count": tool_calls.len(),
        "tool_call_names": tool_call_names(tool_calls),
    })
}

fn tool_call_names(calls: &[LlmToolCall]) -> Vec<&str> {
    calls.iter().map(|call| call.name.as_str()).collect()
}

pub(super) fn limit_preview(content: &str, max_chars: usize) -> String {
    content.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::super::stream_policy::{STALLED_CONFIRMATION_CHECKS, TurnTotals};
    use super::*;

    const FACTS: CallFacts<'static> = CallFacts {
        turn: 3,
        depth: 2,
        model: "test-model",
        packet_type: "narrow-patch",
        context_band: "yellow",
        limits: StreamLimits {
            expected_output_tokens: 100,
            max_thinking_only_tokens: 7,
            repair_exit_thinking_tokens: 5,
            action_boundary_interrupt_tokens: 4,
            reasoning_checkpoint_tokens: 0,
        },
    };

    /// A call that has thought for 40 characters, in a turn that had already
    /// streamed 9 characters of content and 60 of thinking.
    fn thinking_call(validation_repair_active: bool) -> CallProgress {
        let earlier = TurnTotals {
            content_chunks: 1,
            content_chars: 9,
            thinking_chunks: 2,
            thinking_chars: 60,
            progress_frames: 3,
            tool_call_progress_frames: 1,
            no_content_segment_tokens: 0,
        };
        let mut progress = CallProgress::new(FACTS.limits, validation_repair_active, earlier);
        progress.observe_thinking(40, true);
        progress
    }

    fn shared_interruption_fields() -> Value {
        json!({
            "turn": 3,
            "llm_call_depth": 2,
            "call_thinking_chars": 40,
            "call_thinking_estimated_tokens": 10,
            "max_thinking_only_tokens": 7,
            "expected_output_tokens": 100,
            "thinking_chunk_count": 1,
            "content_chars": 0,
            "tool_call_count": 0,
            "call_tool_call_progress_frame_count": 0,
            "latest_preview": "z".repeat(240),
        })
    }

    #[test]
    fn thinking_interruptions_share_the_calls_own_counts_and_a_bounded_preview() {
        assert_eq!(
            thinking_interruption(&FACTS, &thinking_call(false), &"z".repeat(300)),
            shared_interruption_fields()
        );
    }

    #[test]
    fn thinking_only_transition_adds_the_next_policy() {
        let mut expected = shared_interruption_fields();
        expected["next_policy"] = json!("action_only_turn");
        assert_eq!(
            thinking_only_transition(&FACTS, &thinking_call(false), &"z".repeat(300)),
            expected
        );
    }

    #[test]
    fn repair_exit_adds_the_repair_cap() {
        let mut expected = shared_interruption_fields();
        expected["repair_exit_thinking_tokens"] = json!(5);
        assert_eq!(
            repair_exit_interrupted(&FACTS, &thinking_call(true), &"z".repeat(300)),
            expected
        );
    }

    #[test]
    fn action_boundary_interrupt_reports_the_hits_and_the_recent_thinking() {
        let interrupt = action_boundary_interrupt(&FACTS, &thinking_call(false), "Let me write it");
        assert_eq!(
            serde_json::to_value(interrupt).unwrap(),
            json!({
                "turn": 3,
                "llm_call_depth": 2,
                "call_thinking_chars": 40,
                "call_thinking_estimated_tokens": 10,
                "action_boundary_interrupt_tokens": 4,
                "action_intent_hits": 1,
                "hit_limit": 2,
                "latest_preview": "Let me write it",
            })
        );
    }

    #[test]
    fn repair_no_content_interrupt_separates_turn_counts_from_call_counts() {
        let mut progress = thinking_call(true);
        progress.observe_progress_frame(true, false, false);
        assert_eq!(
            repair_no_content_interrupted(&FACTS, &progress, true),
            json!({
                "turn": 3,
                "llm_call_depth": 2,
                "expected_output_tokens": 100,
                "progress_frame_limit": 1_024,
                "call_stream_progress_frame_count": 1,
                "call_tool_call_progress_frame_count": 1,
                "stream_progress_frame_count": 4,
                "tool_call_progress_frame_count": 2,
                "turn_content_chars": 9,
                "call_content_chars": 0,
                "turn_thinking_chars": 100,
                "call_thinking_chars": 40,
                "validation_repair_active": true,
            })
        );
    }

    #[test]
    fn no_content_hard_stop_reports_the_segment_against_its_limit() {
        let mut progress = CallProgress::new(FACTS.limits, false, TurnTotals::default());
        progress.observe_metrics(2_001);
        assert_eq!(
            no_content_hard_failed(&FACTS, &progress),
            json!({
                "turn": 3,
                "llm_call_depth": 2,
                "observed_output_tokens_without_assistant_content": 2_001,
                "expected_output_tokens": 100,
                "multiplier": 20,
                "limit": 2_000,
                "turn_content_chars": 0,
                "call_content_chars": 0,
                "turn_thinking_chars": 0,
                "call_thinking_chars": 0,
                "tool_call_progress_frame_count": 0,
                "stream_progress_frame_count": 0,
            })
        );
    }

    /// A call the runner has shown no sign of working on, and its projection.
    fn stalled_call() -> (CallProgress, ModelProgressProjection, RunnerActivitySample) {
        let mut progress = CallProgress::new(FACTS.limits, false, TurnTotals::default());
        progress.state = ModelProgressState::Stalled;
        progress.stalled_candidate_checks = STALLED_CONFIRMATION_CHECKS;
        let projection = ModelProgressProjection {
            conservative_tokens_per_second: 1.0,
            sample_count: 0,
            expected_max_seconds: 30.0,
            allowed_seconds: 60.0,
        };
        let activity = RunnerActivitySample {
            source: "test".to_string(),
            process_active: Some(false),
            model_loaded: Some(false),
            accelerator_resident: Some(false),
            accelerator_label: None,
            gpu_utilization_percent: Some(0.0),
            raw_summary: None,
            error: None,
        };
        (progress, projection, activity)
    }

    const STALLED_TIMING: CallTiming = CallTiming {
        elapsed: Duration::from_secs(61),
        since_observable_progress: Duration::from_secs(59),
    };

    #[test]
    fn progress_status_records_automatic_interrupt() {
        let (progress, projection, _) = stalled_call();

        let status = progress_status(&FACTS, &progress, STALLED_TIMING, &projection, None, true);

        assert_eq!(status["progress_state"], json!("Stalled"));
        assert_eq!(status["automatic_interrupt"], json!(true));
        assert_eq!(status["projected_allowance_exceeded"], json!(true));
    }

    #[test]
    fn stall_interrupt_reports_the_timing_and_runner_evidence() {
        let (progress, projection, activity) = stalled_call();
        assert_eq!(
            stall_interrupted(&FACTS, &progress, STALLED_TIMING, &projection, &activity),
            json!({
                "turn": 3,
                "llm_call_depth": 2,
                "model": "test-model",
                "progress_state": "Stalled",
                "elapsed_seconds": 61.0,
                "allowed_seconds": 60.0,
                "seconds_since_observable_progress": 59.0,
                "stalled_candidate_checks": 2,
                "runner_activity": {
                    "source": "test",
                    "process_active": false,
                    "model_loaded": false,
                    "accelerator_resident": false,
                    "accelerator_label": null,
                    "gpu_utilization_percent": 0.0,
                    "raw_summary": null,
                    "error": null,
                },
            })
        );
    }
}
