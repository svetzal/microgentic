//! What a model stream should do next, decided from plain data.
//!
//! [`CallProgress`] watches one provider call and [`ToolRoundState`] keeps
//! validation bookkeeping across a turn's tool results. Neither does I/O or
//! reads a clock: `stream_response` measures, traces and acts on what they
//! return.

use super::context_ledger::estimate_tokens;
use super::runner_activity::RunnerActivitySample;
use super::tool_calls::{
    ToolCallRunResult, atomic_line_range_batch_identity, tool_result_requires_repair,
};
use super::validation_ledger::{
    RequestedValidationLedger, RequestedValidationObservation,
    successful_validation_from_tool_result,
};
use crate::tools::SuccessfulValidationSnapshot;
// `core::time` has durations but no clock.
use core::time::Duration;
use std::collections::BTreeSet;

pub(super) const DEFAULT_PROGRESS_STATUS_INTERVAL_SECONDS: u64 = 30;
pub(super) const STALLED_CONFIRMATION_CHECKS: usize = 2;
pub(super) const NO_ASSISTANT_CONTENT_OUTPUT_MULTIPLIER: usize = 20;
pub(super) const REPAIR_NO_CONTENT_PROGRESS_FRAME_LIMIT: usize = 1_024;
pub(super) const ACTION_BOUNDARY_INTENT_HIT_LIMIT: usize = 2;
pub(super) const ACTION_BOUNDARY_INTENT_HIT_GAP_TOKENS: usize = 512;

/// Token limits one model stream runs under. Zero disables a limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct StreamLimits {
    pub(super) expected_output_tokens: usize,
    pub(super) max_thinking_only_tokens: usize,
    pub(super) repair_exit_thinking_tokens: usize,
    pub(super) action_boundary_interrupt_tokens: usize,
    pub(super) reasoning_checkpoint_tokens: usize,
}

impl StreamLimits {
    /// Output tokens allowed without any content, thinking or tool call.
    pub(super) fn no_assistant_content_tokens(&self) -> usize {
        self.expected_output_tokens
            .saturating_mul(NO_ASSISTANT_CONTENT_OUTPUT_MULTIPLIER)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ModelProgressState {
    WaitingForFirstToken,
    Generating,
    GeneratingToolCall,
    ProgressUnknown,
    PossiblyStalled,
    Stalled,
}

impl ModelProgressState {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::WaitingForFirstToken => "WaitingForFirstToken",
            Self::Generating => "Generating",
            Self::GeneratingToolCall => "GeneratingToolCall",
            Self::ProgressUnknown => "ProgressUnknown",
            Self::PossiblyStalled => "PossiblyStalled",
            Self::Stalled => "Stalled",
        }
    }

    fn has_progress_evidence(self) -> bool {
        matches!(
            self,
            Self::Generating | Self::GeneratingToolCall | Self::ProgressUnknown
        )
    }
}

/// What the shell must do after an observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StreamDecision {
    Continue,
    /// Hidden reasoning kept announcing an action without taking one.
    InterruptAtActionBoundary,
    /// Hidden reasoning passed the thinking-only cap; prompt for an action.
    TransitionThinkingOnly,
    /// Repair reasoning passed its own cap.
    ExitRepairThinking,
    /// Repair produced progress frames but nothing in them.
    InterruptRepairWithoutContent,
    /// Output tokens kept arriving with no content, thinking or tool call.
    HardStopNoContent,
    Stalled,
}

/// Counts that last a whole turn, across its model calls.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct TurnTotals {
    pub(super) content_chunks: usize,
    pub(super) content_chars: usize,
    pub(super) thinking_chunks: usize,
    pub(super) thinking_chars: usize,
    pub(super) progress_frames: usize,
    pub(super) tool_call_progress_frames: usize,
    /// Output tokens since the latest content, thinking or tool call. A new
    /// call does not reset it.
    pub(super) no_content_segment_tokens: usize,
}

/// One provider call's progress, and the turn totals it adds to.
#[derive(Debug, Clone)]
pub(super) struct CallProgress {
    limits: StreamLimits,
    validation_repair_active: bool,
    pub(super) turn: TurnTotals,
    pub(super) state: ModelProgressState,
    pub(super) stalled_candidate_checks: usize,
    pub(super) content_chars: usize,
    pub(super) tool_call_count: usize,
    pub(super) thinking_chunks: usize,
    pub(super) thinking_chars: usize,
    pub(super) progress_frames: usize,
    pub(super) tool_call_progress_frames: usize,
    pub(super) action_intent_hits: usize,
    last_action_intent_hit_token: Option<usize>,
}

impl CallProgress {
    pub(super) fn new(
        limits: StreamLimits,
        validation_repair_active: bool,
        turn: TurnTotals,
    ) -> Self {
        Self {
            limits,
            validation_repair_active,
            turn,
            state: ModelProgressState::WaitingForFirstToken,
            stalled_candidate_checks: 0,
            content_chars: 0,
            tool_call_count: 0,
            thinking_chunks: 0,
            thinking_chars: 0,
            progress_frames: 0,
            tool_call_progress_frames: 0,
            action_intent_hits: 0,
            last_action_intent_hit_token: None,
        }
    }

    pub(super) fn thinking_estimated_tokens(&self) -> usize {
        estimate_tokens(self.thinking_chars)
    }

    pub(super) fn observe_content(&mut self, chars: usize) {
        self.stalled_candidate_checks = 0;
        self.state = ModelProgressState::Generating;
        self.turn.no_content_segment_tokens = 0;
        self.turn.content_chunks += 1;
        self.turn.content_chars += chars;
        self.content_chars += chars;
    }

    pub(super) fn observe_tool_calls(&mut self, count: usize) {
        self.stalled_candidate_checks = 0;
        self.state = ModelProgressState::GeneratingToolCall;
        self.turn.no_content_segment_tokens = 0;
        self.tool_call_count = count;
    }

    /// `intent_signal` says whether recent reasoning announces an action.
    pub(super) fn observe_thinking(&mut self, chars: usize, intent_signal: bool) -> StreamDecision {
        self.stalled_candidate_checks = 0;
        self.state = ModelProgressState::Generating;
        self.turn.no_content_segment_tokens = 0;
        self.turn.thinking_chunks += 1;
        self.turn.thinking_chars += chars;
        self.thinking_chunks += 1;
        self.thinking_chars += chars;

        let tokens = self.thinking_estimated_tokens();
        if intent_signal
            && self
                .last_action_intent_hit_token
                .is_none_or(|last| tokens >= last + ACTION_BOUNDARY_INTENT_HIT_GAP_TOKENS)
        {
            self.action_intent_hits += 1;
            self.last_action_intent_hit_token = Some(tokens);
        }

        let hidden_only = self.content_chars == 0
            && self.tool_call_count == 0
            && self.tool_call_progress_frames == 0;
        if !hidden_only {
            return StreamDecision::Continue;
        }
        let over = |limit: usize| limit > 0 && tokens > limit;
        if !self.validation_repair_active
            && over(self.limits.action_boundary_interrupt_tokens)
            && self.action_intent_hits >= ACTION_BOUNDARY_INTENT_HIT_LIMIT
        {
            StreamDecision::InterruptAtActionBoundary
        } else if over(self.limits.max_thinking_only_tokens) {
            StreamDecision::TransitionThinkingOnly
        } else if self.validation_repair_active && over(self.limits.repair_exit_thinking_tokens) {
            StreamDecision::ExitRepairThinking
        } else {
            StreamDecision::Continue
        }
    }

    /// The flags say what the provider's progress frame reported.
    pub(super) fn observe_progress_frame(
        &mut self,
        has_tool_call: bool,
        has_content: bool,
        has_thinking: bool,
    ) -> StreamDecision {
        self.stalled_candidate_checks = 0;
        self.turn.progress_frames += 1;
        self.progress_frames += 1;
        if has_tool_call {
            self.turn.tool_call_progress_frames += 1;
            self.tool_call_progress_frames += 1;
            self.state = ModelProgressState::GeneratingToolCall;
        } else if has_content || has_thinking {
            self.state = ModelProgressState::Generating;
        }
        if self.validation_repair_active
            && !has_content
            && !has_thinking
            && !has_tool_call
            && self.has_no_output()
            && self.progress_frames >= REPAIR_NO_CONTENT_PROGRESS_FRAME_LIMIT
        {
            StreamDecision::InterruptRepairWithoutContent
        } else {
            StreamDecision::Continue
        }
    }

    /// `output_tokens` is the evaluation count a metrics chunk reported.
    pub(super) fn observe_metrics(&mut self, output_tokens: usize) -> StreamDecision {
        self.stalled_candidate_checks = 0;
        if !self.has_no_output() {
            return StreamDecision::Continue;
        }
        self.turn.no_content_segment_tokens = self
            .turn
            .no_content_segment_tokens
            .saturating_add(output_tokens);
        let limit = self.limits.no_assistant_content_tokens();
        if limit > 0 && self.turn.no_content_segment_tokens > limit {
            StreamDecision::HardStopNoContent
        } else {
            StreamDecision::Continue
        }
    }

    /// A periodic check while no chunk has arrived.
    pub(super) fn observe_status_check(
        &mut self,
        elapsed: Duration,
        since_observable_progress: Duration,
        allowed_seconds: f64,
        runner_activity: &RunnerActivitySample,
    ) -> StreamDecision {
        self.state = classify_model_progress(
            self.state,
            elapsed,
            since_observable_progress,
            allowed_seconds,
            Some(runner_activity),
            self.stalled_candidate_checks,
        );
        if self.state == ModelProgressState::PossiblyStalled {
            self.stalled_candidate_checks += 1;
        } else if self.state.has_progress_evidence() {
            self.stalled_candidate_checks = 0;
        }
        if self.state == ModelProgressState::Stalled {
            StreamDecision::Stalled
        } else {
            StreamDecision::Continue
        }
    }

    fn has_no_output(&self) -> bool {
        self.content_chars == 0 && self.thinking_chars == 0 && self.tool_call_count == 0
    }
}

pub(super) fn classify_model_progress(
    latest_visible_state: ModelProgressState,
    elapsed: Duration,
    since_observable_progress: Duration,
    allowed_seconds: f64,
    runner_activity: Option<&RunnerActivitySample>,
    stalled_candidate_checks: usize,
) -> ModelProgressState {
    if runner_activity.is_some_and(RunnerActivitySample::has_activity_evidence) {
        return match latest_visible_state {
            ModelProgressState::Generating | ModelProgressState::GeneratingToolCall => {
                latest_visible_state
            }
            _ => ModelProgressState::ProgressUnknown,
        };
    }

    if elapsed.as_secs_f64() <= allowed_seconds {
        return latest_visible_state;
    }

    if latest_visible_state.has_progress_evidence()
        && since_observable_progress.as_secs_f64()
            <= DEFAULT_PROGRESS_STATUS_INTERVAL_SECONDS as f64
    {
        return latest_visible_state;
    }

    if !runner_activity.is_some_and(RunnerActivitySample::has_inactivity_evidence) {
        return ModelProgressState::ProgressUnknown;
    }

    if stalled_candidate_checks + 1 >= STALLED_CONFIRMATION_CHECKS {
        ModelProgressState::Stalled
    } else {
        ModelProgressState::PossiblyStalled
    }
}

/// What the shell knows about one finished tool call.
pub(super) struct ToolResultFacts<'a> {
    pub(super) result: &'a ToolCallRunResult,
    /// The call changed source that needs validation.
    pub(super) source_edit: bool,
    /// The call ran a declared probe through `execute_probe`.
    pub(super) declared_probe: bool,
}

/// What one tool result means for validation, in the order to trace it.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ToolResultObservation {
    pub(super) ledger: Option<RequestedValidationObservation>,
    pub(super) handoff_required: bool,
    /// The passing validation that now leaves only the final reply.
    pub(super) ending_validation: Option<SuccessfulValidationSnapshot>,
}

/// Validation bookkeeping across one turn's tool results.
#[derive(Debug)]
pub(super) struct ToolRoundState<'a> {
    requested_commands: &'a [String],
    constrained_handoff: bool,
    ledger: RequestedValidationLedger,
    pending_after_write: bool,
    repair_active: bool,
    handoff_required: bool,
    final_response_only: bool,
    recorded_atomic_batches: BTreeSet<String>,
}

impl<'a> ToolRoundState<'a> {
    pub(super) fn new(
        requested_commands: &'a [String],
        constrained_handoff: bool,
        ledger: RequestedValidationLedger,
        pending_after_write: bool,
        repair_active: bool,
    ) -> Self {
        Self {
            requested_commands,
            constrained_handoff,
            ledger,
            pending_after_write,
            repair_active,
            handoff_required: false,
            final_response_only: false,
            recorded_atomic_batches: BTreeSet::new(),
        }
    }

    pub(super) fn ledger(&self) -> &RequestedValidationLedger {
        &self.ledger
    }

    pub(super) fn into_ledger(self) -> RequestedValidationLedger {
        self.ledger
    }

    pub(super) fn repair_active(&self) -> bool {
        self.repair_active
    }

    pub(super) fn handoff_required(&self) -> bool {
        self.handoff_required
    }

    pub(super) fn final_response_only(&self) -> bool {
        self.final_response_only
    }

    /// Start one response's tool calls. Results of one atomic batch count as
    /// a single mutation only within the round.
    pub(super) fn begin_round(&mut self) {
        self.recorded_atomic_batches.clear();
    }

    pub(super) fn observe(&mut self, facts: ToolResultFacts<'_>) -> ToolResultObservation {
        let ToolResultFacts {
            result,
            source_edit,
            declared_probe,
        } = facts;
        if source_edit {
            self.pending_after_write = true;
            if atomic_line_range_batch_identity(result)
                .is_none_or(|identity| self.recorded_atomic_batches.insert(identity))
            {
                self.ledger.note_source_mutation();
            }
        }
        let observation = self.ledger.observe_tool_result(result);
        if observation
            .as_ref()
            .is_some_and(|observation| observation.source_mutation)
        {
            self.pending_after_write = true;
        }

        let probe_requires_repair = declared_probe && tool_result_requires_repair(result);
        let handoff_required = probe_requires_repair && self.constrained_handoff;
        self.handoff_required |= handoff_required;
        self.repair_active |= probe_requires_repair;

        let ending_validation = self.ending_validation(result);
        if ending_validation.is_some() {
            self.final_response_only = true;
            self.pending_after_write = false;
        }
        ToolResultObservation {
            ledger: observation,
            handoff_required,
            ending_validation,
        }
    }

    fn ending_validation(
        &self,
        result: &ToolCallRunResult,
    ) -> Option<SuccessfulValidationSnapshot> {
        if self.final_response_only {
            None
        } else if self.requested_commands.is_empty() {
            successful_validation_from_tool_result(
                result,
                self.requested_commands,
                self.pending_after_write,
            )
        } else if self.ledger.is_satisfied() {
            self.ledger.latest_successful_validation()
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const LIMITS: StreamLimits = StreamLimits {
        expected_output_tokens: 10,
        max_thinking_only_tokens: 0,
        repair_exit_thinking_tokens: 0,
        action_boundary_interrupt_tokens: 0,
        reasoning_checkpoint_tokens: 0,
    };

    fn call(limits: StreamLimits, repair: bool) -> CallProgress {
        CallProgress::new(limits, repair, TurnTotals::default())
    }

    /// Characters that estimate to exactly `tokens`.
    fn chars(tokens: usize) -> usize {
        tokens * 4
    }

    #[test]
    fn thinking_caps_trip_only_above_their_limit_and_zero_disables_them() {
        let cap = |limits: StreamLimits, repair, tokens| {
            call(limits, repair).observe_thinking(chars(tokens), false)
        };
        let ordinary = StreamLimits {
            max_thinking_only_tokens: 100,
            ..LIMITS
        };
        let repair = StreamLimits {
            repair_exit_thinking_tokens: 100,
            ..LIMITS
        };
        for tokens in [99, 100] {
            assert_eq!(cap(ordinary, false, tokens), StreamDecision::Continue);
            assert_eq!(cap(repair, true, tokens), StreamDecision::Continue);
        }
        assert_eq!(
            cap(ordinary, false, 101),
            StreamDecision::TransitionThinkingOnly
        );
        assert_eq!(cap(repair, true, 101), StreamDecision::ExitRepairThinking);
        // The repair cap needs an active repair.
        assert_eq!(cap(repair, false, 101), StreamDecision::Continue);
        assert_eq!(cap(LIMITS, true, 1_000_000), StreamDecision::Continue);
    }

    #[test]
    fn action_boundary_needs_two_spaced_hits_and_more_than_its_limit() {
        let limits = |tokens| StreamLimits {
            action_boundary_interrupt_tokens: tokens,
            ..LIMITS
        };
        let second_hit = |limit, gap| {
            let mut call = call(limits(limit), false);
            assert_eq!(
                call.observe_thinking(chars(1), true),
                StreamDecision::Continue
            );
            let decision = call.observe_thinking(chars(gap), true);
            (decision, call.action_intent_hits)
        };
        let gap = ACTION_BOUNDARY_INTENT_HIT_GAP_TOKENS;
        assert_eq!(second_hit(1, gap - 1), (StreamDecision::Continue, 1));
        for further in [gap, gap + 1] {
            assert_eq!(
                second_hit(1, further),
                (StreamDecision::InterruptAtActionBoundary, 2)
            );
        }
        // The call then holds `gap + 1` tokens: at, just above, just below.
        assert_eq!(second_hit(gap + 1, gap), (StreamDecision::Continue, 2));
        assert_eq!(second_hit(gap + 2, gap), (StreamDecision::Continue, 2));
        assert_eq!(
            second_hit(gap, gap),
            (StreamDecision::InterruptAtActionBoundary, 2)
        );
        assert_eq!(second_hit(0, gap), (StreamDecision::Continue, 2));
    }

    #[test]
    fn simultaneous_thinking_limits_apply_boundary_then_cap_then_repair_exit() {
        let all = StreamLimits {
            max_thinking_only_tokens: 1,
            repair_exit_thinking_tokens: 1,
            action_boundary_interrupt_tokens: 1,
            ..LIMITS
        };
        let decide = |limits, repair| {
            let mut call = call(limits, repair);
            call.observe_thinking(chars(1), true);
            call.observe_thinking(chars(ACTION_BOUNDARY_INTENT_HIT_GAP_TOKENS), true)
        };
        assert_eq!(
            decide(all, false),
            StreamDecision::InterruptAtActionBoundary
        );
        // An active repair rules the boundary out; the ordinary cap is next.
        assert_eq!(decide(all, true), StreamDecision::TransitionThinkingOnly);
        let without_cap = StreamLimits {
            max_thinking_only_tokens: 0,
            ..all
        };
        assert_eq!(
            decide(without_cap, true),
            StreamDecision::ExitRepairThinking
        );
    }

    #[test]
    fn visible_output_or_a_forming_tool_call_disarms_thinking_limits() {
        let limits = StreamLimits {
            max_thinking_only_tokens: 1,
            ..LIMITS
        };
        let outputs: [fn(&mut CallProgress); 3] = [
            |call| call.observe_content(1),
            |call| call.observe_tool_calls(1),
            |call| {
                call.observe_progress_frame(true, false, false);
            },
        ];
        for output in outputs {
            let mut call = call(limits, false);
            output(&mut call);
            assert_eq!(
                call.observe_thinking(chars(100), false),
                StreamDecision::Continue
            );
        }
    }

    #[test]
    fn empty_progress_frames_interrupt_only_a_repair_at_the_frame_limit() {
        let last_of = |frames: usize, repair| {
            let mut call = call(LIMITS, repair);
            (0..frames)
                .map(|_| call.observe_progress_frame(false, false, false))
                .last()
                .unwrap()
        };
        let limit = REPAIR_NO_CONTENT_PROGRESS_FRAME_LIMIT;
        assert_eq!(last_of(limit - 1, true), StreamDecision::Continue);
        for frames in [limit, limit + 1] {
            assert_eq!(
                last_of(frames, true),
                StreamDecision::InterruptRepairWithoutContent
            );
            assert_eq!(last_of(frames, false), StreamDecision::Continue);
        }

        let mut call = call(LIMITS, true);
        for _ in 0..limit - 1 {
            call.observe_progress_frame(false, false, false);
        }
        // A frame that reports something is not an empty one.
        for (tool_call, content, thinking) in [
            (false, true, false),
            (false, false, true),
            (true, false, false),
        ] {
            assert_eq!(
                call.observe_progress_frame(tool_call, content, thinking),
                StreamDecision::Continue
            );
        }
    }

    #[test]
    fn output_tokens_without_content_hard_stop_above_twenty_times_the_budget() {
        let limit = LIMITS.no_assistant_content_tokens();
        assert_eq!(limit, 200);
        for (tokens, decision) in [
            (limit - 1, StreamDecision::Continue),
            (limit, StreamDecision::Continue),
            (limit + 1, StreamDecision::HardStopNoContent),
        ] {
            assert_eq!(call(LIMITS, false).observe_metrics(tokens), decision);
        }
        let disabled = StreamLimits {
            expected_output_tokens: 0,
            ..LIMITS
        };
        assert_eq!(
            call(disabled, false).observe_metrics(1_000_000),
            StreamDecision::Continue
        );
    }

    #[test]
    fn the_no_content_segment_spans_calls_while_call_counters_restart() {
        let mut first = call(LIMITS, true);
        first.observe_progress_frame(false, false, false);
        assert_eq!(first.observe_metrics(150), StreamDecision::Continue);

        let mut second = CallProgress::new(LIMITS, true, first.turn);
        assert_eq!(second.progress_frames, 0);
        assert_eq!(second.turn.progress_frames, 1);
        assert_eq!(
            second.observe_metrics(51),
            StreamDecision::HardStopNoContent
        );

        // Any output ends the segment, and that call's tokens do not count.
        let mut resumed = CallProgress::new(LIMITS, true, first.turn);
        resumed.observe_content(1);
        assert_eq!(resumed.observe_metrics(500), StreamDecision::Continue);
        assert_eq!(resumed.turn.no_content_segment_tokens, 0);
    }

    fn runner(active: Option<bool>) -> RunnerActivitySample {
        RunnerActivitySample {
            source: "test".into(),
            process_active: active,
            model_loaded: active,
            accelerator_resident: active,
            accelerator_label: None,
            gpu_utilization_percent: active.map(|active| if active { 50.0 } else { 0.0 }),
            raw_summary: None,
            error: None,
        }
    }

    #[test]
    fn a_stall_needs_two_inactive_checks_past_the_allowance() {
        let check = |call: &mut CallProgress, seconds, activity: &RunnerActivitySample| {
            let elapsed = Duration::from_secs(seconds);
            call.observe_status_check(elapsed, elapsed, 100.0, activity)
        };
        let (idle, busy) = (runner(Some(false)), runner(Some(true)));

        let mut call = call(LIMITS, false);
        for seconds in [99, 100] {
            assert_eq!(check(&mut call, seconds, &idle), StreamDecision::Continue);
            // Unchanged: still waiting is neither a candidate nor evidence.
            assert_eq!(call.state, ModelProgressState::WaitingForFirstToken);
            assert_eq!(call.stalled_candidate_checks, 0);
        }
        // Increment: the first check past the allowance is a candidate.
        assert_eq!(check(&mut call, 101, &idle), StreamDecision::Continue);
        assert_eq!(call.state, ModelProgressState::PossiblyStalled);
        assert_eq!(call.stalled_candidate_checks, 1);

        // Reset: runner activity, or any chunk, starts the count again.
        let mut active = call.clone();
        assert_eq!(check(&mut active, 131, &busy), StreamDecision::Continue);
        assert_eq!(active.stalled_candidate_checks, 0);
        let chunks: [fn(&mut CallProgress); 5] = [
            |call| call.observe_content(1),
            |call| call.observe_tool_calls(1),
            |call| {
                call.observe_thinking(1, false);
            },
            |call| {
                call.observe_progress_frame(false, false, false);
            },
            |call| {
                call.observe_metrics(1);
            },
        ];
        for chunk in chunks {
            let mut call = call.clone();
            chunk(&mut call);
            assert_eq!(call.stalled_candidate_checks, 0);
        }

        // Confirmed: the count stays what it was when the call is stopped.
        assert_eq!(check(&mut call, 131, &idle), StreamDecision::Stalled);
        assert_eq!(call.stalled_candidate_checks, 1);
    }

    fn result(ok: bool, content: serde_json::Value) -> ToolCallRunResult {
        ToolCallRunResult {
            ok,
            content: content.to_string(),
            duration_ms: 0,
        }
    }

    fn probe(command: &str, success: bool) -> ToolCallRunResult {
        result(
            success,
            json!({
                "validation_probe": true,
                "validation_probe_clears_pending_source_writes": true,
                "command": command,
                "success": success,
                "status": if success { 0 } else { 1 },
                "repair_required": if success { json!(null) } else { json!({"command": command}) },
            }),
        )
    }

    fn edit() -> ToolCallRunResult {
        result(true, json!({"path": "src/a"}))
    }

    fn facts(result: &ToolCallRunResult, source_edit: bool) -> ToolResultFacts<'_> {
        ToolResultFacts {
            result,
            source_edit,
            declared_probe: !source_edit,
        }
    }

    fn round<'a>(requested: &'a [String], constrained: bool) -> ToolRoundState<'a> {
        ToolRoundState::new(
            requested,
            constrained,
            RequestedValidationLedger::new(requested.to_vec()),
            false,
            false,
        )
    }

    #[test]
    fn an_edit_then_a_passing_probe_leaves_only_the_final_reply() {
        for requested in [vec![], vec!["make check".to_string()]] {
            let mut round = round(&requested, false);
            let after_edit = round.observe(facts(&edit(), true));
            assert_eq!(after_edit.ending_validation, None);
            assert!(round.pending_after_write);

            let passed = round.observe(facts(&probe("make check", true), false));
            assert_eq!(passed.ending_validation.unwrap().command, "make check");
            assert!(!passed.handoff_required);
            assert!(round.final_response_only());
            assert!(!round.pending_after_write);
            assert!(!round.repair_active());

            // The success prompt fires once a turn.
            let again = round.observe(facts(&probe("make check", true), false));
            assert_eq!(again.ending_validation, None);
        }
    }

    #[test]
    fn a_failing_probe_activates_repair_and_hands_off_only_when_constrained() {
        let requested = ["make check".to_string()];
        for constrained in [false, true] {
            let mut round = round(&requested, constrained);
            round.observe(facts(&edit(), true));
            let failed = round.observe(facts(&probe("make check", false), false));
            assert_eq!(failed.ending_validation, None);
            assert_eq!(failed.handoff_required, constrained);
            assert_eq!(round.handoff_required(), constrained);
            assert!(round.repair_active());
            assert!(round.pending_after_write);
            assert!(!round.final_response_only());
        }
        // The same failure from an ordinary shell command changes neither.
        let mut round = round(&requested, true);
        round.observe(ToolResultFacts {
            result: &probe("make check", false),
            source_edit: false,
            declared_probe: false,
        });
        assert!(!round.repair_active());
        assert!(!round.handoff_required());
    }

    #[test]
    fn a_pass_goes_stale_when_a_later_edit_changes_the_source() {
        let requested = ["make check".to_string(), "make lint".to_string()];
        let mut round = round(&requested, false);
        round.observe(facts(&probe("make check", true), false));
        round.observe(facts(&edit(), true));
        let lint = round.observe(facts(&probe("make lint", true), false));
        assert_eq!(lint.ending_validation, None);
        assert_eq!(round.ledger().incomplete_account(), "`make check` stale");
        let check = round.observe(facts(&probe("make check", true), false));
        assert!(check.ending_validation.is_some());
    }

    #[test]
    fn one_atomic_batch_is_one_mutation_within_its_round_only() {
        let requested = ["make check".to_string()];
        let mut round = round(&requested, false);
        let batch = result(
            true,
            json!({"atomic_batch": {"path": "a", "after_sha256": "x", "mutation_epoch": 1}}),
        );
        round.begin_round();
        round.observe(facts(&batch, true));
        round.observe(facts(&batch, true));
        assert_eq!(round.ledger().generation, 1);
        round.begin_round();
        round.observe(facts(&batch, true));
        assert_eq!(round.ledger().generation, 2);
    }
}
