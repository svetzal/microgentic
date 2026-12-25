//! The text the runtime itself sends the model or reports on failure, and the
//! reasoning checkpoint it carries between turns.

use super::tool_calls::InspectionLoopDecision;
use super::validation_ledger::{RequestedValidationLedger, RequestedValidationStatus};
use super::{
    ActionBoundaryInterrupt, ActionBoundaryNoActionDecision, EMPTY_RESPONSE_ESCALATION_TURNS,
    RepairDepthDecision, RepairDepthReason, RepairNoActionDecision, RepairNoActionReason,
};
use crate::acceptance_ledger::{AcceptanceLedgerSnapshot, AcceptanceLedgerSpec};
use crate::sha256::sha256_hex;
use crate::tools::{SuccessfulValidationSnapshot, ValidationRepairSnapshot};
use crate::trace::TraceRecorder;
use mojentic::llm::models::{LlmMessage, MessageRole};

pub(crate) const REASONING_CHECKPOINT_PREFIX: &str = "[harness-reasoning-checkpoint]";

fn successful_validation_done_prompt(validation: &SuccessfulValidationSnapshot) -> String {
    format!(
        "The requested validation command has passed after the source edits.\n\
         Passing command: {command}\n\
         Command family: {command_family}\n\
         Do not call any more tools. Do not run broader validation or formatting cleanup. \
         Reply exactly DONE if the requested task is complete, or exactly FAIL with one concise blocker.",
        command = validation.command,
        command_family = validation.command_family,
    )
}

pub(super) fn successful_validation_reply_prompt(
    validation: &SuccessfulValidationSnapshot,
    trace: &TraceRecorder,
) -> String {
    if !trace.natural_replies() {
        return successful_validation_done_prompt(validation);
    }
    format!(
        "Fresh deterministic validation passed after the source edits.\nPassing command: {}\nCommand family: {}\nDo not call more tools or broaden the work. Respond naturally to the user with the result and checks performed, or explain a concrete blocker. No DONE or FAIL token is required.",
        validation.command, validation.command_family
    )
}

pub(super) fn done_rejected_prompt(ledger: &RequestedValidationLedger) -> String {
    let incomplete = ledger
        .incomplete_entries()
        .into_iter()
        .map(|entry| {
            let status = match entry.status {
                RequestedValidationStatus::Pending => "missing",
                RequestedValidationStatus::Passed => "stale",
                RequestedValidationStatus::Failed => "failed",
                RequestedValidationStatus::Stale => "stale",
            };
            let target = entry
                .probe_id
                .as_ref()
                .map(|probe_id| format!("probe `{probe_id}`"))
                .unwrap_or_else(|| entry.command.clone());
            format!("- {target} ({status})")
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "DONE is not accepted yet. Required validation is incomplete for the \
         latest source state:\n{incomplete}\n\
         Run only the missing, stale, or failed validation commands above. \
         Reply DONE only after every listed command passes after the latest \
         source mutation. Reply FAIL only if blocked."
    )
}

pub(super) fn acceptance_ledger_done_rejected_prompt(ledger: &AcceptanceLedgerSnapshot) -> String {
    format!(
        "DONE is not accepted yet because advisory acceptance coverage is incomplete for mutation epoch {}. Missing or stale ledger IDs: {}. Address those requirements and interactions, gather deterministic observations, then call `submit_acceptance_evidence` with the covered IDs and concise citations. This is a coverage gate; declared probes remain the validation authority.",
        ledger.mutation_epoch,
        ledger.incomplete_ids.join(", ")
    )
}

pub(super) fn worker_message_with_acceptance_ledger(
    base: &str,
    ledger: Option<&AcceptanceLedgerSpec>,
) -> String {
    match ledger {
        Some(ledger) => format!("{base}\n\n{}", ledger.render_worker_packet()),
        None => base.to_string(),
    }
}

pub(super) fn worker_message_with_declared_probes(
    base: &str,
    probes: &[crate::contract::Probe],
) -> String {
    if probes.is_empty() {
        return base.to_string();
    }

    let rendered = probes
        .iter()
        .map(|probe| {
            if probe.command.is_empty() {
                format!(
                    "Probe `{}` is an adapter-owned artifact assertion. Execute it by probe ID after the latest relevant mutation.",
                    probe.id
                )
            } else {
                format!(
                    "Probe `{}` is an adapter-owned command capability. Execute it by probe ID after the latest relevant mutation; its implementation is intentionally not part of your context.",
                    probe.id
                )
            }
        })
        .collect::<Vec<_>>()
        .join("\n\n");

    format!(
        "{base}\n\nAuthoritative validation contract:\n{rendered}\n\nDo not replace a declared probe with a synthetic approximation. DONE is accepted only after every declared probe passes for the latest source state."
    )
}

pub(super) fn repair_no_action_failure_summary(turn: usize) -> String {
    format!("turn {turn} made no validation-repair edit or probe after validation failure")
}

pub(super) fn empty_response_hard_failure_summary(
    turn: usize,
    consecutive_empty_responses: usize,
) -> String {
    format!(
        "turn {turn} produced {consecutive_empty_responses} consecutive empty responses with no tool calls or final text"
    )
}

pub(super) fn hidden_only_no_action_hard_failure_summary(
    turn: usize,
    consecutive_hidden_only_no_action_turns: usize,
) -> String {
    format!(
        "turn {turn} produced {consecutive_hidden_only_no_action_turns} consecutive hidden-only no-action responses without source mutation, validation probe, or final text"
    )
}

pub(super) fn action_boundary_no_action_failure_summary(
    decision: &ActionBoundaryNoActionDecision,
) -> String {
    format!(
        "turn {} produced {} consecutive action-boundary interrupts without required source progress or fresh validation",
        decision.turn, decision.consecutive_no_action_turns
    )
}

pub(super) fn repair_hard_failure_summary(decision: &RepairNoActionDecision) -> String {
    match decision.reason {
        RepairNoActionReason::NoRepairAction => repair_no_action_failure_summary(decision.turn),
        RepairNoActionReason::NoContentInterrupted => format!(
            "turn {} validation repair produced no content or tool call after repeated interrupts",
            decision.turn
        ),
    }
}

pub(super) fn repair_depth_failure_summary(decision: &RepairDepthDecision) -> String {
    match decision.reason {
        RepairDepthReason::MaxLlmCallDepth => format!(
            "turn {} validation repair exceeded in-turn LLM call depth limit {}",
            decision.turn, decision.limit
        ),
        RepairDepthReason::RedContextAfterRepairAction => format!(
            "turn {} validation repair reached red context pressure after in-turn repair action",
            decision.turn
        ),
    }
}

#[derive(Debug, Clone)]
pub(super) struct ReasoningCheckpoint {
    pub(super) total_thinking_chars: usize,
    pub(super) retained_tail: String,
    pub(super) omitted_prefix_chars: usize,
    pub(super) retained_sha256: String,
}

pub(super) fn inspection_loop_failure_summary(decision: &InspectionLoopDecision) -> String {
    format!(
        "pre-validation inspection loop detected: {} repeated {} times before a source edit or validation probe",
        decision.signature, decision.repeated_count
    )
}

pub(super) fn empty_response_prompt(consecutive_empty_responses: usize) -> String {
    let pressure = if consecutive_empty_responses >= EMPTY_RESPONSE_ESCALATION_TURNS {
        "Empty-response escalation is active. Your next turn must take exactly one bounded step: \
         use tools for one concrete missing artifact or one deterministic validation/probe, \
         reply DONE only if validation has already passed, or reply FAIL with a concrete blocker."
    } else if consecutive_empty_responses >= 2 {
        "You have returned multiple empty responses. Narrow the next action to the smallest missing artifact or failing validation signal."
    } else {
        "Your previous turn ended without a DONE or FAIL response."
    };
    format!(
        "{pressure}\n\
         Continue from the current experiment state. Do not repeat state inspection already performed unless necessary. \
         If required files are missing, write the next missing file now. \
         Run deterministic validation before replying DONE. Reply FAIL only if blocked."
    )
}

pub(super) fn hidden_only_no_action_prompt(
    consecutive_hidden_only_no_action_turns: usize,
    tool_calls_this_turn: usize,
    checkpoint: Option<&ReasoningCheckpoint>,
) -> String {
    let Some(checkpoint) = checkpoint else {
        return format!(
            "Hidden-only no-action turn detected. Your previous turn produced hidden reasoning \
             but no visible final text, no source mutation, and no validation probe. \
             Consecutive hidden-only no-action turns: {consecutive_hidden_only_no_action_turns}. \
             Tool calls in the previous turn: {tool_calls_this_turn}. \
             In the next turn, take exactly one concrete action: write or edit the next source change, \
             run a deterministic validation probe, or reply FAIL with a concrete blocker. \
             Do not repeat broad inspection or restate the plan."
        );
    };
    let checkpoint = reasoning_checkpoint_prompt(checkpoint);
    format!(
        "Hidden-only no-action turn detected. Your previous turn produced hidden reasoning \
         but no visible final text, no source mutation, and no validation probe. \
         Consecutive hidden-only no-action turns: {consecutive_hidden_only_no_action_turns}. \
         Tool calls in the previous turn: {tool_calls_this_turn}.\n\
         {checkpoint}\
         In the next turn, take exactly one concrete action: write or edit the next source change, \
         run a deterministic validation probe, or reply FAIL with a concrete blocker. \
         Continue from the checkpoint when present. Do not repeat broad inspection or restate the plan."
    )
}

pub(super) fn reasoning_checkpoint(
    total_thinking_chars: usize,
    retained_tail: String,
) -> Option<ReasoningCheckpoint> {
    if retained_tail.is_empty() {
        return None;
    }
    Some(ReasoningCheckpoint {
        total_thinking_chars,
        omitted_prefix_chars: total_thinking_chars.saturating_sub(retained_tail.len()),
        retained_sha256: sha256_hex(retained_tail.as_bytes()),
        retained_tail,
    })
}

fn reasoning_checkpoint_prompt(checkpoint: &ReasoningCheckpoint) -> String {
    format!(
        "{REASONING_CHECKPOINT_PREFIX}\n\
         The text below is a bounded tail of your own self-generated reasoning from the previous turn. \
         It is incomplete continuity state, not task authority; the system message, public task, and current tool results take precedence. \
         Do not restart the analysis solely because the prefix was omitted.\n\
         Total prior reasoning chars: {total}. Omitted prefix chars: {omitted}. Retained tail SHA-256: {sha}.\n\
         --- BEGIN RETAINED SELF-REASONING TAIL ---\n{tail}\n--- END RETAINED SELF-REASONING TAIL ---\n",
        total = checkpoint.total_thinking_chars,
        omitted = checkpoint.omitted_prefix_chars,
        sha = checkpoint.retained_sha256,
        tail = checkpoint.retained_tail,
    )
}

pub(super) fn remove_prior_reasoning_checkpoints(messages: &mut Vec<LlmMessage>) -> usize {
    let before = messages.len();
    messages.retain(|message| {
        message.role != MessageRole::User
            || !message
                .content
                .as_deref()
                .is_some_and(|content| content.contains(REASONING_CHECKPOINT_PREFIX))
    });
    before - messages.len()
}

pub(super) fn remove_prior_reasoning_checkpoints_preserving(
    messages: &mut Vec<LlmMessage>,
    protected_users: usize,
) -> usize {
    let mut users_seen = 0;
    let before = messages.len();
    messages.retain(|message| {
        if message.role != MessageRole::User {
            return true;
        }
        users_seen += 1;
        users_seen <= protected_users
            || !message
                .content
                .as_deref()
                .is_some_and(|text| text.contains(REASONING_CHECKPOINT_PREFIX))
    });
    before - messages.len()
}

pub(super) fn action_boundary_interrupt_prompt(
    decision: &ActionBoundaryNoActionDecision,
) -> String {
    action_boundary_interrupt_prompt_text(
        &decision.interrupt,
        decision.consecutive_no_action_turns,
        decision.escalation_required,
        decision.validation_required_after_turn,
    )
}

pub(super) fn action_boundary_interrupt_prompt_for_interrupt(
    interrupt: &ActionBoundaryInterrupt,
) -> String {
    action_boundary_interrupt_prompt_text(interrupt, 1, false, false)
}

fn action_boundary_interrupt_prompt_text(
    interrupt: &ActionBoundaryInterrupt,
    consecutive_no_action_turns: usize,
    escalation_required: bool,
    validation_required_after_turn: bool,
) -> String {
    let required_action = if validation_required_after_turn {
        "The workspace has unvalidated source changes. Your next turn must run exactly one fresh deterministic validation or diagnostic probe, or reply FAIL with a concrete blocker. Do not write again before observing that feedback."
    } else {
        "Your next turn must take exactly one concrete action: write or edit the next source change, run one deterministic validation or diagnostic probe, or reply FAIL with a concrete blocker."
    };
    let pressure = if escalation_required {
        format!(
            "Action-boundary escalation is active after {consecutive_no_action_turns} consecutive interrupted action-intent turns without the required source progress or validation probe."
        )
    } else {
        format!(
            "Action-boundary no-action count: {consecutive_no_action_turns} consecutive interrupted action-intent turn(s) without the required source progress or validation probe."
        )
    };
    format!(
        "{pressure}\n\
         Action-boundary interrupt fired. Your hidden reasoning repeatedly stated intent to act, \
         but no assistant-visible content, completed tool call, source edit, validation probe, \
         or FAIL crossed the stream boundary.\n\
         Estimated hidden-thinking tokens in the interrupted call: {tokens}. \
         Action-intent hits: {hits} of required {hit_limit}. \
         Latest preview: {preview}\n\
         {required_action} \
         Do not restate the plan. Do not repeat broad inspection.",
        tokens = interrupt.call_thinking_estimated_tokens,
        hits = interrupt.action_intent_hits,
        hit_limit = interrupt.hit_limit,
        preview = interrupt.latest_preview,
    )
}

pub(super) fn validation_repair_prompt_for_profile(
    repair: &ValidationRepairSnapshot,
    profile: &dyn crate::profile::DomainProfile,
) -> String {
    let failure_details = repair_detail_text(repair);
    format!(
        "Validation repair action contract is active.\n\
         Failing command: {command}\n\
         Failure text: {failure_text}\n\
         Failure details:\n{failure_details}\n\
         Command family failure count: {command_count}\n\
         Failure-summary repeat count: {summary_count}\n\
         Your next turn must take exactly one targeted repair action based on the listed failure details: \
         apply one focused source edit with edit_file, run one deterministic diagnostic probe that narrows those exact details, \
         or reply FAIL with a concrete blocker. \
         Do not emit a text-only repair plan. Do not repeat broad inspection. \
         {repair_ladder_suffix}",
        command = repair.command,
        failure_text = repair.failure_text,
        failure_details = failure_details,
        command_count = repair.repeated_command_family_count,
        summary_count = repair.repeated_failure_summary_count,
        repair_ladder_suffix = profile.repair_ladder_suffix(),
    )
}

pub(super) fn validation_repair_action_only_prompt(
    repair: &ValidationRepairSnapshot,
    profile: &dyn crate::profile::DomainProfile,
) -> String {
    let failure_details = repair_detail_text(repair);
    format!(
        "Action-only validation repair is active. The bounded diagnosis request ended without an action, and its hidden reasoning is not retained in this request.\n\
         Failing command: {command}\n\
         Failure text: {failure_text}\n\
         Failure details:\n{failure_details}\n\
         Do not restart analysis or emit a repair plan. Take exactly one action now: apply one focused source edit with edit_file, run one deterministic diagnostic probe that narrows these exact details, or reply FAIL with a concrete blocker.\n\
         {repair_ladder_suffix}",
        command = repair.command,
        failure_text = repair.failure_text,
        failure_details = failure_details,
        repair_ladder_suffix = profile.repair_ladder_suffix(),
    )
}

pub(super) fn validation_repair_no_action_prompt(decision: &RepairNoActionDecision) -> String {
    let repair = &decision.active_repair;
    let failure_details = repair_detail_text(repair);
    let read_targets = if decision.validation_repair_read_paths.is_empty() {
        "none recorded".to_string()
    } else {
        decision
            .validation_repair_read_paths
            .iter()
            .map(|(path, count)| format!("{path} ({count})"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let pressure = if decision.escalation_required {
        format!(
            "Validation repair escalation is active. You have spent {} consecutive repair turns without an edit or validation probe.",
            decision.consecutive_no_action_turns
        )
    } else {
        "Validation repair action contract remains active. The last repair turn made no edit and ran no validation probe.".to_string()
    };
    format!(
        "{pressure}\n\
         Failing command: {command}\n\
         Failure text: {failure_text}\n\
         Failure details:\n{failure_details}\n\
         Repair read targets since the latest failed validation: {read_targets}\n\
         Your next turn must take exactly one targeted repair action: apply one focused structured edit with edit_file to the relevant source, \
         replace an existing source file with write_file only after reading the complete file and preserving unrelated content, \
         run one deterministic probe that narrows the listed failure details, or reply FAIL with a concrete blocker. \
         Do not emit a text-only repair plan or restate the plan without taking one of those actions.",
        command = repair.command,
        failure_text = repair.failure_text,
        failure_details = failure_details,
    )
}

fn repair_detail_text(repair: &ValidationRepairSnapshot) -> String {
    if repair.failure_details.is_empty() {
        format!("- {}", repair.failure_text)
    } else {
        repair
            .failure_details
            .iter()
            .map(|detail| format!("- {detail}"))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn validation_repair_prompt(repair: &ValidationRepairSnapshot) -> String {
        validation_repair_prompt_for_profile(repair, crate::profile::default_profile())
    }

    #[test]
    fn empty_declared_probe_list_leaves_worker_message_byte_identical() {
        let base = "Complete the task.";
        assert_eq!(worker_message_with_declared_probes(base, &[]), base);
    }

    #[test]
    fn absent_acceptance_ledger_leaves_worker_message_byte_identical() {
        let base = "Complete the task.";
        assert_eq!(worker_message_with_acceptance_ledger(base, None), base);
    }

    #[test]
    fn acceptance_done_rejection_names_only_incomplete_current_ids() {
        let ledger = AcceptanceLedgerSnapshot {
            schema_version: crate::acceptance_ledger::ACCEPTANCE_LEDGER_SCHEMA_VERSION.into(),
            mutation_epoch: 3,
            entries: Vec::new(),
            evidence: BTreeMap::new(),
            incomplete_ids: vec!["req-api".into(), "interaction-overlap".into()],
        };
        let prompt = acceptance_ledger_done_rejected_prompt(&ledger);
        assert!(prompt.contains("mutation epoch 3"));
        assert!(prompt.contains("req-api, interaction-overlap"));
        assert!(prompt.contains("coverage gate"));
        assert!(prompt.contains("declared probes remain the validation authority"));
    }

    #[test]
    fn declared_command_probe_is_delivered_by_id_without_implementation() {
        let command = "python3 verify_boundary.py --signal SIGINT";
        let message = worker_message_with_declared_probes(
            "Complete the task.",
            &[crate::contract::Probe::command("boundary-sigint", command)],
        );

        assert!(message.contains("Authoritative validation contract:"));
        assert!(message.contains("Probe `boundary-sigint`"));
        assert!(message.contains("Execute it by probe ID"));
        assert!(!message.contains(command));
        assert!(message.contains("Do not replace a declared probe"));
    }

    #[test]
    fn declared_assertion_probe_is_addressed_by_stable_id() {
        let message = worker_message_with_declared_probes(
            "Complete the task.",
            &[crate::contract::Probe::file_text_equals(
                "artifact-exact",
                "result.txt",
                "expected\n",
            )],
        );

        assert!(message.contains("Probe `artifact-exact`"));
        assert!(message.contains("Execute it by probe ID"));
        assert!(!message.contains("expected"));
    }

    #[test]
    fn successful_validation_done_prompt_forbids_more_tools() {
        let prompt = successful_validation_done_prompt(&SuccessfulValidationSnapshot {
            command: "cargo test focused".to_string(),
            command_family: "cargo test".to_string(),
            status: Some(0),
            total_shell_probes: 1,
            total_write_operations: 1,
        });

        assert!(prompt.contains("has passed"));
        assert!(prompt.contains("Do not call any more tools"));
        assert!(prompt.contains("Reply exactly DONE"));
    }

    #[test]
    fn empty_response_prompt_escalates_after_repeated_true_empty_turns() {
        assert!(empty_response_prompt(1).contains("previous turn ended"));
        let third = empty_response_prompt(EMPTY_RESPONSE_ESCALATION_TURNS);
        assert!(third.contains("Empty-response escalation is active"));
        assert!(third.contains("one bounded step"));
    }

    #[test]
    fn dirty_action_boundary_prompt_requires_fresh_probe_before_more_writes() {
        let prompt = action_boundary_interrupt_prompt_text(
            &ActionBoundaryInterrupt {
                turn: 2,
                llm_call_depth: 1,
                call_thinking_chars: 65_536,
                call_thinking_estimated_tokens: 16_384,
                action_boundary_interrupt_tokens: 16_384,
                action_intent_hits: 4,
                hit_limit: 2,
                latest_preview: "I will write it now".to_string(),
            },
            1,
            false,
            true,
        );

        assert!(prompt.contains("workspace has unvalidated source changes"));
        assert!(prompt.contains("exactly one fresh deterministic validation"));
        assert!(prompt.contains("Do not write again before observing that feedback"));
    }

    #[test]
    fn validation_repair_prompt_carries_failure_evidence() {
        let prompt = validation_repair_prompt(&ValidationRepairSnapshot {
            active: true,
            command: "cargo test".to_string(),
            command_family: "cargo test".to_string(),
            status: Some(101),
            failure_text: "error[E0425]: cannot find value".to_string(),
            failure_details: vec![
                "tests::invader_shot_removed_when_leaving_bottom_edge".to_string(),
                "thread 'tests::invader_shot_removed_when_leaving_bottom_edge' panicked at src/lib.rs:739:9:"
                    .to_string(),
            ],
            repeated_command_family_count: 2,
            repeated_failure_summary_count: 1,
        });

        assert!(prompt.contains("Failing command: cargo test"));
        assert!(prompt.contains("Failure text: error[E0425]: cannot find value"));
        assert!(prompt.contains("Failure details:"));
        assert!(prompt.contains("tests::invader_shot_removed_when_leaving_bottom_edge"));
        assert!(prompt.contains("src/lib.rs:739:9"));
        assert!(prompt.contains("Command family failure count: 2"));
        assert!(prompt.contains("Validation repair action contract is active"));
        assert!(prompt.contains("exactly one targeted repair action"));
        assert!(prompt.contains("one focused source edit"));
        assert!(!prompt.contains("bounded write"));
        assert!(!prompt.contains("patch/write_file"));
        assert!(prompt.contains("one deterministic diagnostic probe"));
        assert!(prompt.contains("reply FAIL with a concrete blocker"));
        assert!(prompt.contains("Do not emit a text-only repair plan"));
    }

    #[test]
    fn repair_no_action_escalation_prompt_preserves_failure_evidence() {
        let repair = ValidationRepairSnapshot {
            active: true,
            command: "cargo clippy --all-targets".to_string(),
            command_family: "cargo clippy".to_string(),
            status: Some(101),
            failure_text: "error[E0422]: cannot find struct `TextStyle`".to_string(),
            failure_details: vec!["src/main.rs:12:5".to_string()],
            repeated_command_family_count: 1,
            repeated_failure_summary_count: 1,
        };
        let second = RepairNoActionDecision {
            turn: 7,
            tool_calls_this_turn: 1,
            reason: RepairNoActionReason::NoRepairAction,
            consecutive_no_action_turns: 2,
            escalation_required: true,
            active_repair: repair,
            validation_repair_read_paths: BTreeMap::from([("src/main.rs".to_string(), 3)]),
            total_write_operations_before_turn: 3,
            total_write_operations_after_turn: 3,
            total_shell_probes_before_turn: 2,
            total_shell_probes_after_turn: 2,
        };

        assert_eq!(second.consecutive_no_action_turns, 2);
        assert!(second.escalation_required);
        assert!(matches!(
            second.reason,
            RepairNoActionReason::NoRepairAction
        ));
        assert_eq!(second.validation_repair_read_paths["src/main.rs"], 3);

        let prompt = validation_repair_no_action_prompt(&second);
        assert!(prompt.contains("Validation repair escalation is active"));
        assert!(prompt.contains("Failure details:"));
        assert!(prompt.contains("src/main.rs:12:5"));
        assert!(prompt.contains("src/main.rs (3)"));
        assert!(prompt.contains("exactly one targeted repair action"));
        assert!(prompt.contains("apply one focused structured edit with edit_file"));
        assert!(prompt.contains("write_file only after reading the complete file"));
        assert!(!prompt.contains("bounded write"));
        assert!(!prompt.contains("patch/write_file"));
        assert!(prompt.contains("Do not emit a text-only repair plan"));
    }

    #[test]
    fn repair_no_action_failure_summary_names_hard_stop_reason() {
        let summary = repair_no_action_failure_summary(8);

        assert_eq!(
            summary,
            "turn 8 made no validation-repair edit or probe after validation failure"
        );
    }
}
