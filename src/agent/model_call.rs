//! One provider call: stream its chunks, trace each one and stop when a
//! policy says so. [`super::stream_policy`] decides and
//! [`super::stream_events`] words the trace; this module measures and acts.

use super::context_ledger::APPROX_CHARS_PER_TOKEN;
use super::prompts::reasoning_checkpoint;
use super::stream_events::{self, CallFacts, CallTiming, ProviderRequest};
use super::stream_policy::{CallProgress, StreamDecision, TurnTotals};
use super::throughput::{
    ModelProgressProjection, ThroughputSample, host_signature, matching_throughput_samples,
    model_progress_projection,
};
use super::validation_ledger::RequestedValidationLedger;
use super::{
    ActionBoundaryInterrupt, RepairDepthDecision, StreamResponseRequest, StreamResponseResult,
    hard_stop_error,
};
use crate::outcome::HardStopCause;
use crate::runtime_events as events;
use anyhow::Result;
use futures::StreamExt;
use mojentic::error::MojenticError;
use mojentic::llm::LlmGateway;
use mojentic::llm::gateway::{StreamChunk, StreamMetrics, StreamProgress};
use mojentic::llm::models::{LlmMessage, LlmToolCall};
use mojentic::llm::tools::LlmTool;
use std::ops::ControlFlow;
use std::time::Duration;
use tokio::time::{Instant, MissedTickBehavior};

const ACTION_BOUNDARY_INTENT_BUFFER_CHARS: usize = 4_096;

/// What a turn's model calls accumulate.
#[derive(Default)]
pub(super) struct TurnStream {
    pub(super) totals: TurnTotals,
    pub(super) response: String,
    reasoning_checkpoint_tail: String,
    pub(super) repair_no_content_interrupted: bool,
    pub(super) action_boundary_interrupted: Option<ActionBoundaryInterrupt>,
}

impl TurnStream {
    pub(super) fn into_result(
        self,
        messages: Vec<LlmMessage>,
        requested_validation_ledger: RequestedValidationLedger,
        repair_depth_hard_stop: Option<RepairDepthDecision>,
        authoritative_constrained_handoff_required: bool,
    ) -> StreamResponseResult {
        let thinking_chars = self.totals.thinking_chars;
        StreamResponseResult {
            response: self.response,
            messages,
            thinking_chars,
            reasoning_checkpoint: reasoning_checkpoint(
                thinking_chars,
                self.reasoning_checkpoint_tail,
            ),
            repair_no_content_interrupted: self.repair_no_content_interrupted,
            action_boundary_interrupted: self.action_boundary_interrupted,
            repair_depth_hard_stop,
            authoritative_constrained_handoff_required,
            requested_validation_ledger,
        }
    }
}

/// What stays fixed across a turn's model calls and tool rounds.
pub(super) struct StreamContext<'a, G: LlmGateway + ?Sized> {
    pub(super) request: &'a StreamResponseRequest<'a, G>,
    pub(super) profile: &'static dyn crate::profile::DomainProfile,
    pub(super) correlation_id: String,
}

/// One provider call within a turn.
pub(super) struct ModelCall<'a> {
    pub(super) depth: usize,
    pub(super) messages: &'a [LlmMessage],
    pub(super) tools: &'a [Box<dyn LlmTool>],
    pub(super) pressure_band: &'static str,
    pub(super) validation_repair_active: bool,
}

/// What one provider stream produced.
pub(super) struct CallOutcome {
    pub(super) content: String,
    pub(super) reasoning: String,
    pub(super) tool_calls: Vec<LlmToolCall>,
    /// A policy ended the stream, so its text is not a finished message.
    pub(super) interrupted: bool,
}

/// Stream one provider call to its end, or until a policy interrupts it.
pub(super) async fn consume_model_call<G: LlmGateway + ?Sized>(
    context: &StreamContext<'_, G>,
    call: &ModelCall<'_>,
    turn_stream: &mut TurnStream,
) -> Result<CallOutcome> {
    let request = context.request;
    let mut run = CallRun::start(context, call, turn_stream)?;
    let mut stream = request.gateway.complete_stream(
        request.model,
        call.messages,
        Some(call.tools),
        &request.completion_config,
    );
    let mut status_interval = tokio::time::interval(request.progress.status_interval());
    status_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    status_interval.tick().await;

    loop {
        let chunk = tokio::select! {
            chunk = stream.next() => chunk,
            _ = status_interval.tick() => {
                run.check_status().await?;
                continue;
            }
        };
        let Some(chunk) = chunk else {
            break;
        };
        if run.observe(chunk)?.is_break() {
            break;
        }
    }
    drop(stream);
    run.finish()
}

/// One provider call while it streams.
struct CallRun<'a, G: LlmGateway + ?Sized> {
    context: &'a StreamContext<'a, G>,
    call: &'a ModelCall<'a>,
    turn_stream: &'a mut TurnStream,
    facts: CallFacts<'a>,
    projection: ModelProgressProjection,
    progress: CallProgress,
    content: String,
    reasoning: String,
    tool_calls: Vec<LlmToolCall>,
    interrupted: bool,
    /// Recent thinking, searched for announcements of an action.
    action_intent_buffer: String,
    /// Mojentic stamps its client timing (first token, request duration) on
    /// the completion's terminal metrics chunk.
    terminal_metrics: Option<StreamMetrics>,
    started: Instant,
    last_observable_progress: Instant,
}

impl<'a, G: LlmGateway + ?Sized> CallRun<'a, G> {
    /// Project how long the call may take, start its clock and trace the
    /// request about to be sent.
    fn start(
        context: &'a StreamContext<'a, G>,
        call: &'a ModelCall<'a>,
        turn_stream: &'a mut TurnStream,
    ) -> Result<Self> {
        let request = context.request;
        let trace = request.trace;
        let facts = CallFacts {
            turn: request.turn,
            depth: call.depth,
            model: request.model,
            packet_type: request.packet_type,
            context_band: call.pressure_band,
            limits: request.limits,
        };
        let projection = model_progress_projection(
            &matching_throughput_samples(
                request.progress.throughput_samples(),
                request.provider,
                request.model,
                call.pressure_band,
                &host_signature(),
            ),
            request.limits.expected_output_tokens,
        );
        trace.event(
            "llm.stream.projection",
            stream_events::projection(&facts, &projection),
        )?;

        let progress = CallProgress::new(
            request.limits,
            call.validation_repair_active,
            turn_stream.totals,
        );
        let started = Instant::now();
        let opening = CallTiming {
            elapsed: started.elapsed(),
            since_observable_progress: Duration::ZERO,
        };
        trace.event(
            events::LLM_PROGRESS_STATUS,
            stream_events::progress_status(&facts, &progress, opening, &projection, None, false),
        )?;
        trace.event(
            crate::runtime_events::LLM_PROVIDER_REQUEST_ASSEMBLED,
            stream_events::provider_request(
                &facts,
                ProviderRequest {
                    provider: request.provider,
                    messages: call.messages,
                    tools: call.tools,
                    completion_config: &request.completion_config,
                    validation_repair_active: call.validation_repair_active,
                },
            ),
        )?;
        trace.reply_started();
        Ok(Self {
            context,
            call,
            turn_stream,
            facts,
            projection,
            progress,
            content: String::new(),
            reasoning: String::new(),
            tool_calls: Vec::new(),
            interrupted: false,
            action_intent_buffer: String::new(),
            terminal_metrics: None,
            started,
            last_observable_progress: started,
        })
    }

    fn timing(&self) -> CallTiming {
        CallTiming {
            elapsed: self.started.elapsed(),
            since_observable_progress: self.last_observable_progress.elapsed(),
        }
    }

    /// Record an event of this call.
    fn trace(&self, kind: &str, payload: impl serde::Serialize) -> Result<()> {
        self.context.request.trace.event(kind, payload)
    }

    /// Judge a stream that has been quiet for one status interval.
    async fn check_status(&mut self) -> Result<()> {
        let runner_activity = self.context.request.progress.runner_activity().await;
        let timing = self.timing();
        let decision = self.progress.observe_status_check(
            timing.elapsed,
            timing.since_observable_progress,
            self.projection.allowed_seconds,
            &runner_activity,
        );
        let automatic_interrupt = decision == StreamDecision::Stalled;
        self.trace(
            events::LLM_PROGRESS_STATUS,
            stream_events::progress_status(
                &self.facts,
                &self.progress,
                self.timing(),
                &self.projection,
                Some(&runner_activity),
                automatic_interrupt,
            ),
        )?;
        if automatic_interrupt {
            self.trace(
                "llm.progress.interrupted",
                stream_events::stall_interrupted(
                    &self.facts,
                    &self.progress,
                    self.timing(),
                    &self.projection,
                    &runner_activity,
                ),
            )?;
            anyhow::bail!(
                "interrupted stalled model call after {:.3}s; projected allowance was {:.3}s",
                self.started.elapsed().as_secs_f64(),
                self.projection.allowed_seconds
            );
        }
        Ok(())
    }

    /// Take in what the stream yielded. `Break` ends the call early.
    fn observe(&mut self, chunk: mojentic::Result<StreamChunk>) -> Result<ControlFlow<()>> {
        // Only Mojentic's OpenAI Responses API sends `Completed`, and microgentic does not
        // use it. It is not evidence of progress.
        if !matches!(chunk, Ok(StreamChunk::Completed { .. })) {
            self.last_observable_progress = Instant::now();
        }
        match chunk {
            Ok(StreamChunk::Content(content)) => self.on_content(&content),
            Ok(StreamChunk::ToolCalls(calls)) => self.on_tool_calls(calls),
            Ok(StreamChunk::Thinking(thinking)) => self.on_thinking(&thinking),
            Ok(StreamChunk::Progress(frame)) => self.on_progress_frame(&frame),
            Ok(StreamChunk::Metrics(metrics)) => self.on_metrics(metrics),
            Ok(StreamChunk::Completed { .. }) => Ok(ControlFlow::Continue(())),
            Err(error) => Err(self.stream_error(error)),
        }
    }

    fn on_content(&mut self, chunk: &str) -> Result<ControlFlow<()>> {
        self.progress.observe_content(chunk.len());
        let response = &mut self.turn_stream.response;
        if self.content.is_empty() && !response.is_empty() && !response.ends_with('\n') {
            response.push('\n');
        }
        self.content.push_str(chunk);
        response.push_str(chunk);
        self.trace(
            events::AGENT_STREAM_CHUNK,
            stream_events::content_chunk(&self.facts, &self.progress, chunk),
        )?;
        self.context.request.trace.stream_content(chunk);
        Ok(ControlFlow::Continue(()))
    }

    fn on_tool_calls(&mut self, calls: Vec<LlmToolCall>) -> Result<ControlFlow<()>> {
        self.progress.observe_tool_calls(calls.len());
        self.trace(
            crate::runtime_events::LLM_STREAM_TOOL_CALLS_COMPLETED,
            stream_events::tool_calls_completed(&self.facts, &calls),
        )?;
        for (response_index, call) in calls.iter().enumerate() {
            self.trace(
                crate::runtime_events::LLM_RESPONSE_TOOL_CALL_NORMALIZED,
                stream_events::normalized_tool_call(&self.facts, &calls, response_index)?,
            )?;
            self.context.request.trace.tool_requested(call);
        }
        self.tool_calls = calls;
        Ok(ControlFlow::Continue(()))
    }

    fn on_thinking(&mut self, thinking: &str) -> Result<ControlFlow<()>> {
        let request = self.context.request;
        if request.completion_config.preserve_reasoning {
            self.reasoning.push_str(thinking);
        }
        push_bounded_buffer(
            &mut self.turn_stream.reasoning_checkpoint_tail,
            thinking,
            request
                .limits
                .reasoning_checkpoint_tokens
                .saturating_mul(APPROX_CHARS_PER_TOKEN),
        );
        request.trace.stream_thinking(thinking);
        push_bounded_buffer(
            &mut self.action_intent_buffer,
            thinking,
            ACTION_BOUNDARY_INTENT_BUFFER_CHARS,
        );
        let decision = self.progress.observe_thinking(
            thinking.len(),
            action_intent_signal_for_profile(&self.action_intent_buffer, self.context.profile),
        );
        self.trace(
            events::LLM_STREAM_THINKING,
            stream_events::thinking_chunk(&self.facts, &self.progress, thinking),
        )?;
        match decision {
            StreamDecision::InterruptAtActionBoundary => {
                let interrupt = stream_events::action_boundary_interrupt(
                    &self.facts,
                    &self.progress,
                    &self.action_intent_buffer,
                );
                self.trace(events::AGENT_ACTION_BOUNDARY_INTERRUPTED, &interrupt)?;
                self.turn_stream.action_boundary_interrupted = Some(interrupt);
            }
            StreamDecision::TransitionThinkingOnly => self.trace(
                crate::runtime_events::LLM_THINKING_ONLY_STREAM_ACTION_TRANSITIONED,
                stream_events::thinking_only_transition(&self.facts, &self.progress, thinking),
            )?,
            StreamDecision::ExitRepairThinking => {
                self.turn_stream.repair_no_content_interrupted = true;
                self.trace(
                    "agent.validation.repair_exit_interrupted",
                    stream_events::repair_exit_interrupted(&self.facts, &self.progress, thinking),
                )?;
            }
            _ => return Ok(ControlFlow::Continue(())),
        }
        Ok(self.interrupt())
    }

    fn on_progress_frame(&mut self, frame: &StreamProgress) -> Result<ControlFlow<()>> {
        let decision = self.progress.observe_progress_frame(
            frame.tool_call_count > 0 || frame.accumulated_tool_call_count > 0,
            frame.content_chars > 0,
            frame.thinking_chars > 0,
        );
        self.trace(
            events::LLM_STREAM_PROGRESS,
            stream_events::progress_frame(&self.facts, &self.progress, frame),
        )?;
        if decision != StreamDecision::InterruptRepairWithoutContent {
            return Ok(ControlFlow::Continue(()));
        }
        self.turn_stream.repair_no_content_interrupted = true;
        self.trace(
            events::AGENT_VALIDATION_REPAIR_NO_CONTENT_INTERRUPTED,
            stream_events::repair_no_content_interrupted(
                &self.facts,
                &self.progress,
                self.call.validation_repair_active,
            ),
        )?;
        Ok(self.interrupt())
    }

    /// The metrics and the throughput sample are recorded even when the
    /// metrics show that the call must stop.
    fn on_metrics(&mut self, metrics: StreamMetrics) -> Result<ControlFlow<()>> {
        let request = self.context.request;
        let decision = self
            .progress
            .observe_metrics(metrics.eval_count.unwrap_or_default() as usize);
        self.trace(
            events::LLM_STREAM_METRICS,
            stream_events::metrics(&self.facts, &self.progress, &metrics),
        )?;
        if let Some(sample) = throughput_sample(&self.facts, &metrics, request.progress.now()) {
            request.progress.append_throughput_sample(&sample)?;
            self.trace("llm.throughput.sample", &sample)?;
        }
        self.terminal_metrics = Some(metrics);
        if decision == StreamDecision::HardStopNoContent {
            self.trace(
                events::LLM_NO_CONTENT_STREAM_HARD_FAILED,
                stream_events::no_content_hard_failed(&self.facts, &self.progress),
            )?;
            return Err(hard_stop_error(
                HardStopCause::NoContentStream,
                format!(
                    "no assistant content after {} observed output tokens since the latest content or tool call; expected output budget was {}",
                    self.progress.turn.no_content_segment_tokens,
                    self.facts.limits.expected_output_tokens
                ),
            ));
        }
        Ok(ControlFlow::Continue(()))
    }

    /// Trace a failed stream and give the error its output-limit context. The
    /// stream's own error matters more than a failure to trace it.
    fn stream_error(&self, error: MojenticError) -> anyhow::Error {
        let output_limit = crate::completion_failure::OutputLimit::from_error(
            &error,
            self.context.request.completion_config.max_tokens,
        );
        if let Some(limit) = &output_limit {
            let _ = self.trace("llm.completion.output_limit", limit);
        }
        let _ = self.trace(
            "agent.stream.failed",
            stream_events::stream_failed(&self.facts, &self.progress, &error.to_string()),
        );
        let error = anyhow::Error::new(error);
        match output_limit {
            Some(limit) => error.context(limit),
            None => error,
        }
    }

    fn interrupt(&mut self) -> ControlFlow<()> {
        self.interrupted = true;
        ControlFlow::Break(())
    }

    /// Add the call to the turn's totals and trace the whole response.
    fn finish(self) -> Result<CallOutcome> {
        let trace = self.context.request.trace;
        self.turn_stream.totals = self.progress.turn;
        if let Some(residency) = trace.residency() {
            residency.reference_text(trace, &self.content, self.facts.turn)?;
        }
        self.trace(
            events::LLM_CONTEXT_ASSEMBLY_RESPONSE,
            stream_events::response(
                &self.facts,
                &self.progress,
                self.started.elapsed(),
                self.terminal_metrics.as_ref(),
                &self.tool_calls,
            ),
        )?;
        Ok(CallOutcome {
            content: self.content,
            reasoning: self.reasoning,
            tool_calls: self.tool_calls,
            interrupted: self.interrupted,
        })
    }
}

fn throughput_sample(
    facts: &CallFacts<'_>,
    metrics: &StreamMetrics,
    timestamp: chrono::DateTime<chrono::Utc>,
) -> Option<ThroughputSample> {
    Some(ThroughputSample {
        timestamp,
        model: facts.model.to_string(),
        provider: metrics.provider.clone(),
        host_signature: host_signature(),
        context_band: facts.context_band.to_string(),
        packet_type: facts.packet_type.to_string(),
        expected_output_tokens: facts.limits.expected_output_tokens,
        turn: facts.turn,
        llm_call_depth: facts.depth,
        prompt_eval_count: metrics.prompt_eval_count,
        prompt_eval_duration_ns: metrics.prompt_eval_duration_ns,
        eval_count: metrics.eval_count?,
        eval_duration_ns: metrics.eval_duration_ns?,
        tokens_per_second: metrics.tokens_per_second?,
    })
}

pub(super) fn action_intent_signal_for_profile(
    thinking: &str,
    profile: &dyn crate::profile::DomainProfile,
) -> bool {
    let text = thinking.to_ascii_lowercase();
    let intent = [
        "let me",
        "i will",
        "i'll",
        "i'm going to",
        "i am going to",
        "i should",
        "i need to",
        "now i",
        "next i",
    ]
    .iter()
    .any(|phrase| text.contains(phrase));
    let action = [
        "write",
        "patch",
        "edit",
        "implement",
        "create",
        "add ",
        "call write_file",
        "use write_file",
        "call edit_file",
        "use edit_file",
    ]
    .iter()
    .any(|phrase| text.contains(phrase))
        || profile
            .action_intent_phrases()
            .iter()
            .any(|phrase| text.contains(phrase));
    intent && action
}

fn push_bounded_buffer(buffer: &mut String, chunk: &str, max_chars: usize) {
    if max_chars == 0 {
        buffer.clear();
        return;
    }
    buffer.push_str(chunk);
    if buffer.len() <= max_chars {
        return;
    }
    let mut start = buffer.len() - max_chars;
    while !buffer.is_char_boundary(start) {
        start += 1;
    }
    buffer.drain(..start);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn action_intent_signal(thinking: &str) -> bool {
        action_intent_signal_for_profile(thinking, crate::profile::default_profile())
    }

    #[test]
    fn action_intent_signal_requires_intent_and_action_language() {
        assert!(action_intent_signal(
            "Let me write the missing implementation now."
        ));
        assert!(action_intent_signal(
            "I will use edit_file to edit src/lib.rs."
        ));
        assert!(action_intent_signal(
            "I'm going to write the first source file."
        ));
        assert!(!action_intent_signal(
            "The code probably needs more structure."
        ));
        assert!(!action_intent_signal("Let me think about the design."));
        assert!(!action_intent_signal(
            "Write operations are tracked by the harness."
        ));
    }
}
