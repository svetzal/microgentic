//! What an agent turn may do, what follows it, and when a run may finish,
//! decided from plain data.
//!
//! The turn loop gathers the facts and does everything a decision asks for:
//! traces, messages, runtime events and the Git stash check. Nothing here
//! has effects. The order of the checks in [`decide_turn`] and
//! [`decide_completion`] is policy.

use super::validation_ledger::RequestedValidationLedger;
use super::{is_done_response, is_fail_response};
use crate::acceptance_ledger::AcceptanceLedgerSnapshot;
use crate::outcome::{HardStopCause, RunOutcome, WithheldGate};
use crate::runtime::{RuntimeDecision, TerminalToken, terminal_token};
use crate::stash::Comparison;
use crate::tools::{SuccessfulValidationSnapshot, ToolPolicySnapshot};

const HIDDEN_ONLY_NO_ACTION_ESCALATION_TURNS: usize = 2;

/// A restriction the last turn placed on the next one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum NextTurn {
    #[default]
    Normal,
    FinalResponseOnly,
    RepairActionOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ToolSet {
    All,
    None,
    Repair,
    ActionOnly,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct TurnPlanFacts {
    pub(super) next: NextTurn,
    /// The run's handoff policy constrains repair turns.
    pub(super) constrained_policy: bool,
    /// A failed declared probe started the repair.
    pub(super) authoritative_repair: bool,
    pub(super) repair_active: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TurnPlan {
    pub(super) tools: ToolSet,
    pub(super) constrained_repair: bool,
    /// Ask for an action with reasoning turned off.
    pub(super) repair_action_only: bool,
}

pub(super) fn plan_turn(facts: TurnPlanFacts) -> TurnPlan {
    let constrained_repair =
        facts.constrained_policy && facts.authoritative_repair && facts.repair_active;
    let repair_action_only = constrained_repair && facts.next == NextTurn::RepairActionOnly;
    TurnPlan {
        tools: if facts.next == NextTurn::FinalResponseOnly {
            ToolSet::None
        } else if repair_action_only {
            ToolSet::ActionOnly
        } else if constrained_repair {
            ToolSet::Repair
        } else {
            ToolSet::All
        },
        constrained_repair,
        repair_action_only,
    }
}

/// What a turn did, from the tool counters on either side of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TurnActivity {
    pub(super) tool_calls: usize,
    pub(super) wrote: bool,
    pub(super) probed: bool,
    pub(super) tool_result_chars: usize,
}

impl TurnActivity {
    pub(super) fn between(before: &ToolPolicySnapshot, after: &ToolPolicySnapshot) -> Self {
        Self {
            tool_calls: after.total_tool_calls - before.total_tool_calls,
            wrote: after.total_write_operations > before.total_write_operations,
            probed: after.total_shell_probes > before.total_shell_probes,
            tool_result_chars: after
                .total_tool_result_chars
                .saturating_sub(before.total_tool_result_chars),
        }
    }
}

/// What was already satisfied when a turn started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ValidationReadiness {
    /// The runtime accepts a terminal reply.
    pub(super) terminal: bool,
    /// Every validation the run requested has passed.
    pub(super) requested: bool,
}

/// The validation with which this turn satisfied everything the run asked
/// for: a probe that made the run ready to finish, or the last requested
/// command to pass. `policy` and `requested` are as the turn left them.
pub(super) fn newly_passed_validation(
    before: ValidationReadiness,
    terminal_after: bool,
    activity: TurnActivity,
    policy: &ToolPolicySnapshot,
    requested: &RequestedValidationLedger,
) -> Option<SuccessfulValidationSnapshot> {
    let became_ready = !before.terminal && terminal_after && activity.probed;
    became_ready
        .then(|| policy.latest_successful_validation_after_write.clone())
        .flatten()
        .or_else(|| {
            // An empty ledger is never satisfied, so this needs a request.
            (!before.requested && requested.is_satisfied())
                .then(|| requested.latest_successful_validation())
                .flatten()
        })
}

/// How firmly the runtime answers a turn that took no required action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NoAction {
    Prompt,
    HardStop,
}

pub(super) fn repair_no_action(decision: &RuntimeDecision) -> Option<NoAction> {
    match decision {
        RuntimeDecision::EscalateRepair => Some(NoAction::Prompt),
        RuntimeDecision::HardStopRepairNoAction => Some(NoAction::HardStop),
        _ => None,
    }
}

/// The runtime also reports a boundary stop for a turn that was not itself
/// interrupted; only an interrupted turn is answered here.
pub(super) fn action_boundary_no_action(
    decision: &RuntimeDecision,
    interrupted: bool,
) -> Option<NoAction> {
    match decision {
        RuntimeDecision::PromptActionBoundary if interrupted => Some(NoAction::Prompt),
        RuntimeDecision::HardStopActionBoundary if interrupted => Some(NoAction::HardStop),
        _ => None,
    }
}

/// A finished turn, after its tools ran and the runtime judged it.
#[derive(Debug, Clone, Copy)]
pub(super) struct TurnFacts<'a> {
    pub(super) response: &'a str,
    pub(super) runtime: &'a RuntimeDecision,
    pub(super) repair_depth_exceeded: bool,
    pub(super) action_boundary_interrupted: bool,
    pub(super) constrained_handoff_required: bool,
    /// This turn ran as a constrained repair.
    pub(super) constrained_repair_turn: bool,
    /// The handoff policy retries an actionless repair without reasoning.
    pub(super) action_only_retry: bool,
    pub(super) repair_active: bool,
    pub(super) repair_no_content_interrupted: bool,
    pub(super) validation_required_after_write: bool,
    pub(super) thought: bool,
    pub(super) used_tools: bool,
    pub(super) wrote: bool,
    pub(super) probed: bool,
    pub(super) consecutive_hidden_only_turns: usize,
    /// This turn's validation satisfied everything the run asked for.
    pub(super) validation_passed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TurnDecision {
    Stop(HardStopCause),
    /// The runtime answers an action-boundary interrupt.
    PromptActionBoundary,
    /// A declared probe failed: drop old guidance and start a repair.
    HandOffToRepair,
    PromptConstrainedRepair {
        action_only: bool,
    },
    RequireValidation,
    PromptRepairNoAction,
    /// An interrupt the runtime had no answer for.
    PromptActionBoundaryInterrupt,
    PromptHiddenOnly,
    PromptAfterTools {
        validation_passed: bool,
    },
    PromptEmptyResponse,
    /// There is visible text: check whether it completes the run.
    CheckCompletion,
}

impl TurnDecision {
    pub(super) fn next_turn(self) -> NextTurn {
        match self {
            Self::PromptConstrainedRepair { action_only: true } => NextTurn::RepairActionOnly,
            Self::PromptAfterTools {
                validation_passed: true,
            } => NextTurn::FinalResponseOnly,
            _ => NextTurn::Normal,
        }
    }
}

/// Everything up to the completion gates.
pub(super) fn decide_turn(facts: &TurnFacts<'_>) -> TurnDecision {
    let repair_no_action = repair_no_action(facts.runtime);
    if repair_no_action == Some(NoAction::HardStop) && !is_fail_response(facts.response) {
        return TurnDecision::Stop(HardStopCause::RepairNoAction);
    }
    if facts.repair_depth_exceeded {
        return TurnDecision::Stop(HardStopCause::RepairDepth);
    }
    match action_boundary_no_action(facts.runtime, facts.action_boundary_interrupted) {
        Some(NoAction::HardStop) => return TurnDecision::Stop(HardStopCause::ActionBoundary),
        Some(NoAction::Prompt) => return TurnDecision::PromptActionBoundary,
        None => {}
    }
    if facts.constrained_handoff_required {
        return TurnDecision::HandOffToRepair;
    }
    if !facts.response.trim().is_empty() {
        return TurnDecision::CheckCompletion;
    }

    if facts.constrained_repair_turn && facts.repair_active {
        TurnDecision::PromptConstrainedRepair {
            action_only: facts.action_only_retry && facts.repair_no_content_interrupted,
        }
    } else if facts.validation_required_after_write {
        TurnDecision::RequireValidation
    } else if repair_no_action.is_some() {
        TurnDecision::PromptRepairNoAction
    } else if facts.action_boundary_interrupted {
        TurnDecision::PromptActionBoundaryInterrupt
    } else if facts.thought && !facts.wrote && !facts.probed {
        if facts.consecutive_hidden_only_turns >= HIDDEN_ONLY_NO_ACTION_ESCALATION_TURNS {
            TurnDecision::Stop(HardStopCause::ThinkingOnly)
        } else {
            TurnDecision::PromptHiddenOnly
        }
    } else if facts.used_tools {
        TurnDecision::PromptAfterTools {
            validation_passed: facts.validation_passed,
        }
    } else if *facts.runtime == RuntimeDecision::HardStopEmptyResponse {
        TurnDecision::Stop(HardStopCause::EmptyResponse)
    } else {
        TurnDecision::PromptEmptyResponse
    }
}

/// Whether a reply claims completion, so the stash must be compared first.
/// A conversational reply that used no tools cannot have changed it.
pub(super) fn needs_stash_check(
    response: &str,
    conversational: bool,
    total_tool_calls: usize,
) -> bool {
    if conversational {
        total_tool_calls > 0
    } else {
        is_done_response(response)
    }
}

/// A turn with visible text, after the stash check.
#[derive(Debug, Clone, Copy)]
pub(super) struct CompletionFacts<'a> {
    pub(super) response: &'a str,
    pub(super) conversational: bool,
    /// `None` when no stash check was needed.
    pub(super) stash: Option<&'a Comparison>,
    pub(super) validation_required_after_write: bool,
    pub(super) probes_satisfied: bool,
    pub(super) requested_validation: &'a RequestedValidationLedger,
    /// `None` when the run keeps no acceptance ledger.
    pub(super) acceptance: Option<&'a AcceptanceLedgerSnapshot>,
    pub(super) repair_active: bool,
    /// This turn's validation satisfied everything the run asked for.
    pub(super) validation_passed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CompletionDecision {
    /// The reply does not count yet. This becomes the outcome only when the
    /// iteration budget then runs out.
    Withhold {
        gate: WithheldGate,
        detail: String,
    },
    /// The run is over. `token` is `None` for a conversational reply.
    Finish {
        outcome: RunOutcome,
        token: Option<TerminalToken>,
    },
    PromptFinalReply,
    PromptRepair,
    Continue,
}

impl CompletionDecision {
    pub(super) fn next_turn(&self) -> NextTurn {
        match self {
            Self::PromptFinalReply => NextTurn::FinalResponseOnly,
            _ => NextTurn::Normal,
        }
    }
}

pub(super) fn decide_completion(facts: &CompletionFacts<'_>) -> CompletionDecision {
    let withhold = |gate, detail| CompletionDecision::Withhold { gate, detail };
    if let Some(comparison) = facts.stash.filter(|comparison| comparison.blocks_done()) {
        return withhold(WithheldGate::Stash, comparison.summary());
    }
    if facts.validation_required_after_write {
        return withhold(
            WithheldGate::Validation,
            "edits were not validated before the reply".to_string(),
        );
    }
    let claims_completion = facts.conversational || is_done_response(facts.response);
    if claims_completion && !facts.probes_satisfied {
        return withhold(
            WithheldGate::Probes,
            facts.requested_validation.incomplete_account(),
        );
    }
    if let Some(acceptance) = facts
        .acceptance
        .filter(|acceptance| claims_completion && !acceptance.is_complete())
    {
        return withhold(
            WithheldGate::AcceptanceLedger,
            format!(
                "acceptance coverage incomplete for mutation epoch {}: {}",
                acceptance.mutation_epoch,
                acceptance.incomplete_ids.join(", ")
            ),
        );
    }
    if facts.conversational && !facts.repair_active {
        return CompletionDecision::Finish {
            outcome: RunOutcome::Replied,
            token: None,
        };
    }
    if let Some(token) = terminal_token(facts.response) {
        return CompletionDecision::Finish {
            outcome: match token {
                TerminalToken::Done => RunOutcome::Done,
                TerminalToken::Fail => RunOutcome::Failed {
                    reason: facts.response.to_string(),
                },
            },
            token: Some(token),
        };
    }
    if facts.validation_passed {
        CompletionDecision::PromptFinalReply
    } else if facts.repair_active {
        CompletionDecision::PromptRepair
    } else {
        CompletionDecision::Continue
    }
}

/// How a run ends when its iteration budget runs out. `withheld` is the gate
/// that refused the last turn's reply, if one did.
pub(super) fn exhausted_outcome(
    withheld: Option<(WithheldGate, String)>,
    max_iterations: usize,
    last_summary: &str,
) -> RunOutcome {
    match withheld {
        Some((gate, detail)) => RunOutcome::Withheld { gate, detail },
        None => RunOutcome::HardStop {
            cause: HardStopCause::IterationBudget,
            detail: format!("{max_iterations} turns used; last: {last_summary}"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::super::validation_ledger::RequestedValidationStatus;
    use super::*;

    #[test]
    fn a_turn_gets_the_tools_and_reasoning_its_state_allows() {
        let plan = |next, constrained_policy, authoritative_repair, repair_active| {
            plan_turn(TurnPlanFacts {
                next,
                constrained_policy,
                authoritative_repair,
                repair_active,
            })
        };
        let expect = |tools, constrained_repair, repair_action_only| TurnPlan {
            tools,
            constrained_repair,
            repair_action_only,
        };
        use NextTurn::{FinalResponseOnly, Normal, RepairActionOnly};
        assert_eq!(
            plan(Normal, true, true, true),
            expect(ToolSet::Repair, true, false)
        );
        assert_eq!(
            plan(RepairActionOnly, true, true, true),
            expect(ToolSet::ActionOnly, true, true)
        );
        assert_eq!(
            plan(FinalResponseOnly, true, true, true),
            expect(ToolSet::None, true, false)
        );
        assert_eq!(
            plan(FinalResponseOnly, false, false, false),
            expect(ToolSet::None, false, false)
        );
        // Constraint needs the policy, a failed declared probe and a repair.
        for (policy, authoritative, active) in [
            (false, true, true),
            (true, false, true),
            (true, true, false),
        ] {
            for next in [Normal, RepairActionOnly] {
                assert_eq!(
                    plan(next, policy, authoritative, active),
                    expect(ToolSet::All, false, false)
                );
            }
        }
    }

    /// Tool counters before any tool ran.
    fn untouched() -> ToolPolicySnapshot {
        ToolPolicySnapshot {
            total_tool_calls: 0,
            writes_since_shell_probe: 0,
            writes_since_shell_probe_paths: Default::default(),
            validation_required_after_write: false,
            total_write_operations: 0,
            total_shell_probes: 0,
            validation_repair: None,
            validation_repair_read_paths: Default::default(),
            latest_successful_validation_after_write: None,
            patch_fallbacks: Vec::new(),
            total_tool_result_chars: 0,
            total_tool_result_estimated_tokens: 0,
            max_tool_result_chars: 0,
            max_tool_result_estimated_tokens: 0,
            max_tool_result_kind: None,
            tool_result_chars_by_kind: Default::default(),
        }
    }

    #[test]
    fn turn_activity_is_what_changed_since_the_turn_started() {
        let before = ToolPolicySnapshot {
            total_tool_calls: 3,
            total_write_operations: 1,
            total_shell_probes: 1,
            total_tool_result_chars: 100,
            ..untouched()
        };
        assert_eq!(
            TurnActivity::between(&before, &before),
            TurnActivity {
                tool_calls: 0,
                wrote: false,
                probed: false,
                tool_result_chars: 0,
            }
        );
        let after = ToolPolicySnapshot {
            total_tool_calls: 5,
            total_write_operations: 2,
            total_tool_result_chars: 140,
            ..before.clone()
        };
        assert_eq!(
            TurnActivity::between(&before, &after),
            TurnActivity {
                tool_calls: 2,
                wrote: true,
                probed: false,
                tool_result_chars: 40,
            }
        );
        let probed = ToolPolicySnapshot {
            total_shell_probes: 2,
            ..before.clone()
        };
        assert!(TurnActivity::between(&before, &probed).probed);
    }

    #[test]
    fn a_validation_passes_once_by_readiness_or_by_the_requested_commands() {
        let policy = ToolPolicySnapshot {
            latest_successful_validation_after_write: Some(SuccessfulValidationSnapshot {
                command: "make ready".into(),
                command_family: "make".into(),
                status: Some(0),
                total_shell_probes: 1,
                total_write_operations: 1,
            }),
            ..untouched()
        };
        let pending = RequestedValidationLedger::new(vec!["make check".into()]);
        let mut satisfied = pending.clone();
        satisfied.entries[0].status = RequestedValidationStatus::Passed;
        satisfied.entries[0].generation = Some(satisfied.generation);
        satisfied.entries[0].status_code = Some(0);
        assert!(satisfied.is_satisfied());

        let passed = |terminal, requested, terminal_after, probed, ledger| {
            let activity = TurnActivity {
                tool_calls: 1,
                wrote: false,
                probed,
                tool_result_chars: 0,
            };
            newly_passed_validation(
                ValidationReadiness {
                    terminal,
                    requested,
                },
                terminal_after,
                activity,
                &policy,
                ledger,
            )
            .map(|validation| validation.command)
        };
        let ready = Some("make ready".to_string());
        let check = Some("make check".to_string());

        // A probe made the run ready; that answer comes before the ledger's.
        assert_eq!(passed(false, false, true, true, &pending), ready);
        assert_eq!(passed(false, false, true, true, &satisfied), ready);
        // The last requested command passed.
        assert_eq!(passed(false, false, false, true, &satisfied), check);
        assert_eq!(passed(true, false, true, true, &satisfied), check);
        // Both were satisfied before the turn.
        assert_eq!(passed(true, true, true, true, &satisfied), None);
        // Readiness without a probe this turn is not a pass.
        assert_eq!(passed(false, false, true, false, &pending), None);
        // Nothing is satisfied yet.
        assert_eq!(passed(false, false, false, true, &pending), None);
    }

    /// An empty turn with nothing to report.
    fn quiet(runtime: &RuntimeDecision) -> TurnFacts<'_> {
        TurnFacts {
            response: "",
            runtime,
            repair_depth_exceeded: false,
            action_boundary_interrupted: false,
            constrained_handoff_required: false,
            constrained_repair_turn: false,
            action_only_retry: false,
            repair_active: false,
            repair_no_content_interrupted: false,
            validation_required_after_write: false,
            thought: false,
            used_tools: false,
            wrote: false,
            probed: false,
            consecutive_hidden_only_turns: 0,
            validation_passed: false,
        }
    }

    #[test]
    fn turn_checks_apply_in_order() {
        // Each step adds the condition checked just before the last one, and
        // that condition must win while every later one still holds.
        let empty = RuntimeDecision::PromptEmptyResponse;
        let mut facts = quiet(&empty);
        assert_eq!(decide_turn(&facts), TurnDecision::PromptEmptyResponse);
        facts.used_tools = true;
        assert_eq!(
            decide_turn(&facts),
            TurnDecision::PromptAfterTools {
                validation_passed: false
            }
        );
        facts.thought = true;
        assert_eq!(decide_turn(&facts), TurnDecision::PromptHiddenOnly);
        facts.action_boundary_interrupted = true;
        assert_eq!(
            decide_turn(&facts),
            TurnDecision::PromptActionBoundaryInterrupt
        );
        let escalate = RuntimeDecision::EscalateRepair;
        facts.runtime = &escalate;
        assert_eq!(decide_turn(&facts), TurnDecision::PromptRepairNoAction);
        facts.validation_required_after_write = true;
        assert_eq!(decide_turn(&facts), TurnDecision::RequireValidation);
        facts.constrained_repair_turn = true;
        facts.repair_active = true;
        assert_eq!(
            decide_turn(&facts),
            TurnDecision::PromptConstrainedRepair { action_only: false }
        );
        facts.response = "text";
        assert_eq!(decide_turn(&facts), TurnDecision::CheckCompletion);
        facts.constrained_handoff_required = true;
        assert_eq!(decide_turn(&facts), TurnDecision::HandOffToRepair);
        let prompt = RuntimeDecision::PromptActionBoundary;
        facts.runtime = &prompt;
        assert_eq!(decide_turn(&facts), TurnDecision::PromptActionBoundary);
        let boundary = RuntimeDecision::HardStopActionBoundary;
        facts.runtime = &boundary;
        assert_eq!(
            decide_turn(&facts),
            TurnDecision::Stop(HardStopCause::ActionBoundary)
        );
        facts.repair_depth_exceeded = true;
        assert_eq!(
            decide_turn(&facts),
            TurnDecision::Stop(HardStopCause::RepairDepth)
        );
        let repair = RuntimeDecision::HardStopRepairNoAction;
        facts.runtime = &repair;
        assert_eq!(
            decide_turn(&facts),
            TurnDecision::Stop(HardStopCause::RepairNoAction)
        );
    }

    #[test]
    fn a_fail_reply_is_not_overridden_by_the_repair_hard_stop() {
        let repair = RuntimeDecision::HardStopRepairNoAction;
        let facts = TurnFacts {
            response: "FAIL blocked",
            ..quiet(&repair)
        };
        assert_eq!(decide_turn(&facts), TurnDecision::CheckCompletion);
        // The depth limit still stops it.
        assert_eq!(
            decide_turn(&TurnFacts {
                repair_depth_exceeded: true,
                ..facts
            }),
            TurnDecision::Stop(HardStopCause::RepairDepth)
        );
    }

    #[test]
    fn a_boundary_answer_needs_this_turn_to_have_been_interrupted() {
        for runtime in [
            RuntimeDecision::PromptActionBoundary,
            RuntimeDecision::HardStopActionBoundary,
        ] {
            assert_eq!(
                decide_turn(&quiet(&runtime)),
                TurnDecision::PromptEmptyResponse
            );
        }
    }

    #[test]
    fn hidden_only_turns_stop_at_the_second_and_only_without_action() {
        let runtime = RuntimeDecision::Continue;
        let hidden = |turns| TurnFacts {
            thought: true,
            consecutive_hidden_only_turns: turns,
            ..quiet(&runtime)
        };
        assert_eq!(decide_turn(&hidden(1)), TurnDecision::PromptHiddenOnly);
        for turns in [2, 3] {
            assert_eq!(
                decide_turn(&hidden(turns)),
                TurnDecision::Stop(HardStopCause::ThinkingOnly)
            );
        }
        for (wrote, probed) in [(true, false), (false, true)] {
            let acted = TurnFacts {
                wrote,
                probed,
                used_tools: true,
                validation_passed: true,
                ..hidden(2)
            };
            let decision = decide_turn(&acted);
            assert_eq!(
                decision,
                TurnDecision::PromptAfterTools {
                    validation_passed: true
                }
            );
            assert_eq!(decision.next_turn(), NextTurn::FinalResponseOnly);
        }
    }

    #[test]
    fn the_runtime_decides_when_empty_replies_stop_the_run() {
        let stop = RuntimeDecision::HardStopEmptyResponse;
        assert_eq!(
            decide_turn(&quiet(&stop)),
            TurnDecision::Stop(HardStopCause::EmptyResponse)
        );
    }

    #[test]
    fn an_actionless_repair_retries_without_reasoning_only_under_that_policy() {
        let runtime = RuntimeDecision::EscalateRepair;
        for (action_only_retry, repair_no_content_interrupted) in
            [(true, true), (true, false), (false, true)]
        {
            let decision = decide_turn(&TurnFacts {
                constrained_repair_turn: true,
                repair_active: true,
                action_only_retry,
                repair_no_content_interrupted,
                ..quiet(&runtime)
            });
            let action_only = action_only_retry && repair_no_content_interrupted;
            assert_eq!(
                decision,
                TurnDecision::PromptConstrainedRepair { action_only }
            );
            assert_eq!(
                decision.next_turn(),
                if action_only {
                    NextTurn::RepairActionOnly
                } else {
                    NextTurn::Normal
                }
            );
        }
    }

    #[test]
    fn the_stash_is_checked_when_a_reply_claims_completion() {
        assert!(needs_stash_check("DONE", false, 0));
        assert!(!needs_stash_check("FAIL blocked", false, 5));
        assert!(!needs_stash_check("Still working", false, 5));
        assert!(needs_stash_check("Here is the answer", true, 1));
        assert!(!needs_stash_check("DONE", true, 0));
    }

    fn stash(blocked: bool) -> Comparison {
        Comparison {
            added_object_ids: if blocked { vec!["new".into()] } else { vec![] },
            removed_baseline_object_ids: vec![],
            attribution: "test",
            inventory_unknown_or_repository_changed: false,
        }
    }

    fn acceptance(incomplete: &[&str]) -> AcceptanceLedgerSnapshot {
        AcceptanceLedgerSnapshot {
            schema_version: "test".into(),
            mutation_epoch: 3,
            entries: vec![],
            evidence: Default::default(),
            incomplete_ids: incomplete.iter().map(|id| id.to_string()).collect(),
        }
    }

    fn gate(decision: &CompletionDecision) -> Option<(WithheldGate, &str)> {
        match decision {
            CompletionDecision::Withhold { gate, detail } => Some((*gate, detail)),
            _ => None,
        }
    }

    #[test]
    fn completion_checks_apply_in_order() {
        // As above, from the last check to the first. A reply cannot be both
        // conversational and token-terminated without a repair, so the
        // repair flag moves where the order needs it.
        let requested = RequestedValidationLedger::new(vec!["make check".into()]);
        let (blocked, incomplete) = (stash(true), acceptance(&["AC-1", "AC-2"]));
        let mut facts = CompletionFacts {
            response: "Working on it",
            conversational: false,
            stash: None,
            validation_required_after_write: false,
            probes_satisfied: true,
            requested_validation: &requested,
            acceptance: None,
            repair_active: false,
            validation_passed: false,
        };
        assert_eq!(decide_completion(&facts), CompletionDecision::Continue);
        facts.repair_active = true;
        assert_eq!(decide_completion(&facts), CompletionDecision::PromptRepair);
        facts.validation_passed = true;
        let prompt = decide_completion(&facts);
        assert_eq!(prompt, CompletionDecision::PromptFinalReply);
        assert_eq!(prompt.next_turn(), NextTurn::FinalResponseOnly);
        facts.response = "DONE";
        assert_eq!(
            decide_completion(&facts),
            CompletionDecision::Finish {
                outcome: RunOutcome::Done,
                token: Some(TerminalToken::Done)
            }
        );
        facts.conversational = true;
        // An active repair keeps a conversational reply from finishing the run.
        assert!(matches!(
            decide_completion(&facts),
            CompletionDecision::Finish { token: Some(_), .. }
        ));
        facts.repair_active = false;
        assert_eq!(
            decide_completion(&facts),
            CompletionDecision::Finish {
                outcome: RunOutcome::Replied,
                token: None
            }
        );
        facts.acceptance = Some(&incomplete);
        assert_eq!(
            gate(&decide_completion(&facts)),
            Some((
                WithheldGate::AcceptanceLedger,
                "acceptance coverage incomplete for mutation epoch 3: AC-1, AC-2"
            ))
        );
        facts.probes_satisfied = false;
        assert_eq!(
            gate(&decide_completion(&facts)),
            Some((WithheldGate::Probes, "`make check` missing"))
        );
        facts.validation_required_after_write = true;
        assert_eq!(
            gate(&decide_completion(&facts)),
            Some((
                WithheldGate::Validation,
                "edits were not validated before the reply"
            ))
        );
        facts.stash = Some(&blocked);
        let decision = decide_completion(&facts);
        assert_eq!(
            gate(&decision),
            Some((WithheldGate::Stash, blocked.summary().as_str()))
        );
        assert_eq!(decision.next_turn(), NextTurn::Normal);
    }

    #[test]
    fn fail_skips_the_done_gates_but_not_unvalidated_edits() {
        let requested = RequestedValidationLedger::new(vec!["make check".into()]);
        let (clean, incomplete) = (stash(false), acceptance(&["AC-1"]));
        let facts = CompletionFacts {
            response: "FAIL blocked",
            conversational: false,
            stash: Some(&clean),
            validation_required_after_write: false,
            probes_satisfied: false,
            requested_validation: &requested,
            acceptance: Some(&incomplete),
            repair_active: true,
            validation_passed: false,
        };
        assert_eq!(
            decide_completion(&facts),
            CompletionDecision::Finish {
                outcome: RunOutcome::Failed {
                    reason: "FAIL blocked".into()
                },
                token: Some(TerminalToken::Fail)
            }
        );
        let unvalidated = decide_completion(&CompletionFacts {
            validation_required_after_write: true,
            ..facts
        });
        assert_eq!(
            gate(&unvalidated).map(|(gate, _)| gate),
            Some(WithheldGate::Validation)
        );
        // Ordinary text claims nothing, so it meets no completion gate.
        assert_eq!(
            decide_completion(&CompletionFacts {
                response: "Still working",
                ..facts
            }),
            CompletionDecision::PromptRepair
        );
    }

    #[test]
    fn a_gate_on_the_last_turn_becomes_the_outcome() {
        assert_eq!(
            exhausted_outcome(Some((WithheldGate::Probes, "detail".into())), 4, "DONE"),
            RunOutcome::Withheld {
                gate: WithheldGate::Probes,
                detail: "detail".into()
            }
        );
        assert_eq!(
            exhausted_outcome(None, 4, "Still working"),
            RunOutcome::HardStop {
                cause: HardStopCause::IterationBudget,
                detail: "4 turns used; last: Still working".into()
            }
        );
    }
}
