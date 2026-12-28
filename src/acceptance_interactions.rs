//! Proposal-only interaction planning over a validated acceptance plan.
//!
//! Atomic requirements are fixed input. A bounded semantic advisory proposes
//! combined risk scenarios, and deterministic policy validates identity,
//! linkage, and structure. Results remain measurement only.

use crate::acceptance_plan::{AcceptancePlan, evaluate_plan};
use crate::acceptance_proposal::{ProposalStage, run_proposal_stage, valid_id};
use crate::project_io::RunIo;
use crate::semantic_advisory::SemanticAdvisoryKind;
use anyhow::{Result, anyhow, bail};
use mojentic::llm::LlmGateway;
use mojentic::llm::gateways::OmlxGateway;
use mojentic::llm::models::LlmMessage;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub const ACCEPTANCE_INTERACTIONS_SCHEMA_VERSION: &str = "acceptance_interactions.v1";
pub const DEFAULT_MAX_INTERACTION_SCENARIOS: usize = 12;
pub const DEFAULT_MAX_INTERACTION_INPUT_CHARS: usize = 16_000;
pub const DEFAULT_MAX_INTERACTION_OUTPUT_TOKENS: usize = 2_048;
pub const ACCEPTANCE_INTERACTION_CANDIDATE_SCHEMA_VERSION: &str =
    "acceptance_interaction_candidate.v1";
pub const ACCEPTANCE_INTERACTION_EVIDENCE_SCHEMA_VERSION: &str =
    "acceptance_interaction_evidence.v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptanceInteractionScenario {
    pub id: String,
    pub item_ids: Vec<String>,
    pub risk: String,
    pub suggested_evidence: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptanceInteractions {
    pub schema_version: String,
    pub scenarios: Vec<AcceptanceInteractionScenario>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptanceInteractionCandidate {
    pub schema_version: String,
    pub id: String,
    pub item_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptanceInteractionEvidence {
    pub schema_version: String,
    pub candidate_id: String,
    pub item_ids: Vec<String>,
    pub risk: String,
    pub suggested_evidence: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AcceptanceInteractionEvidenceViolation {
    WrongSchema {
        actual: String,
    },
    WrongCandidateId {
        expected: String,
        actual: String,
    },
    WrongItemIds {
        expected: Vec<String>,
        actual: Vec<String>,
    },
    DuplicateItemId {
        item_id: String,
    },
    EmptyRisk,
    EmptySuggestedEvidence,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AcceptanceInteractionEvidencePolicyOutcome {
    pub accepted: bool,
    pub violations: Vec<AcceptanceInteractionEvidenceViolation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AcceptanceInteractionViolation {
    WrongSchema {
        actual: String,
    },
    NoScenarios,
    TooManyScenarios {
        maximum: usize,
        actual: usize,
    },
    EmptyId {
        index: usize,
    },
    InvalidId {
        id: String,
    },
    DuplicateId {
        id: String,
    },
    TooFewItemIds {
        id: String,
    },
    DuplicateItemId {
        scenario_id: String,
        item_id: String,
    },
    UnknownItemId {
        scenario_id: String,
        item_id: String,
    },
    EmptyRisk {
        id: String,
    },
    EmptySuggestedEvidence {
        id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AcceptanceInteractionPolicyOutcome {
    pub accepted: bool,
    pub scenario_count: usize,
    pub violations: Vec<AcceptanceInteractionViolation>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AcceptanceInteractionPlanningSummary {
    pub model: String,
    pub trace_file: PathBuf,
    pub duration_ms: u128,
    pub max_output_tokens: usize,
    pub attempts: usize,
    pub interactions: AcceptanceInteractions,
    pub policy: AcceptanceInteractionPolicyOutcome,
}

#[derive(Debug, Clone, Serialize)]
pub struct AcceptanceInteractionEvidenceSummary {
    pub model: String,
    pub trace_file: PathBuf,
    pub duration_ms: u128,
    pub max_output_tokens: usize,
    pub attempts: usize,
    pub evidence: AcceptanceInteractionEvidence,
    pub policy: AcceptanceInteractionEvidencePolicyOutcome,
}

pub async fn plan_acceptance_interactions(
    model: &str,
    guidance: &str,
    plan: &AcceptancePlan,
    trace_dir: &Path,
    max_scenarios: usize,
    max_output_tokens: usize,
) -> Result<AcceptanceInteractionPlanningSummary> {
    let gateway = OmlxGateway::new();
    plan_acceptance_interactions_with_gateway(
        &gateway,
        model,
        guidance,
        plan,
        trace_dir,
        max_scenarios,
        max_output_tokens,
    )
    .await
}

pub async fn plan_acceptance_interactions_with_gateway<G: LlmGateway + ?Sized>(
    gateway: &G,
    model: &str,
    guidance: &str,
    plan: &AcceptancePlan,
    trace_dir: &Path,
    max_scenarios: usize,
    max_output_tokens: usize,
) -> Result<AcceptanceInteractionPlanningSummary> {
    plan_interactions_in(
        &RunIo::real(),
        gateway,
        model,
        guidance,
        plan,
        trace_dir,
        max_scenarios,
        max_output_tokens,
    )
    .await
}

/// Plan with the trace written through `io`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn plan_interactions_in<G: LlmGateway + ?Sized>(
    io: &RunIo,
    gateway: &G,
    model: &str,
    guidance: &str,
    plan: &AcceptancePlan,
    trace_dir: &Path,
    max_scenarios: usize,
    max_output_tokens: usize,
) -> Result<AcceptanceInteractionPlanningSummary> {
    let plan_policy = evaluate_plan(guidance, plan, plan.items.len().max(1));
    if !plan_policy.accepted {
        bail!(
            "interaction planning requires a valid atomic plan: {}",
            serde_json::to_string(&plan_policy.violations)?
        );
    }

    let stage = InteractionStage {
        guidance,
        plan,
        max_scenarios,
    };
    let accepted =
        run_proposal_stage(io, gateway, &stage, model, trace_dir, max_output_tokens).await?;
    Ok(AcceptanceInteractionPlanningSummary {
        model: model.to_string(),
        trace_file: accepted.trace_file,
        duration_ms: accepted.duration_ms,
        max_output_tokens,
        attempts: accepted.attempts,
        interactions: accepted.proposal,
        policy: accepted.policy,
    })
}

/// Proposes at most `max_scenarios` combined risks over a validated plan.
struct InteractionStage<'a> {
    guidance: &'a str,
    plan: &'a AcceptancePlan,
    max_scenarios: usize,
}

impl ProposalStage for InteractionStage<'_> {
    type Proposal = AcceptanceInteractions;
    type Policy = AcceptanceInteractionPolicyOutcome;

    const ADVISORY_KIND: SemanticAdvisoryKind = SemanticAdvisoryKind::AcceptanceInteractionPlanning;
    const SCHEMA_VERSION: &'static str = ACCEPTANCE_INTERACTIONS_SCHEMA_VERSION;
    const MAX_INPUT_CHARS: usize = DEFAULT_MAX_INTERACTION_INPUT_CHARS;
    const ATTEMPT_FINISHED_EVENT: &'static str =
        crate::runtime_events::ACCEPTANCE_INTERACTIONS_ATTEMPT_FINISHED;
    const POLICY_EVALUATED_EVENT: &'static str =
        crate::runtime_events::ACCEPTANCE_INTERACTIONS_POLICY_EVALUATED;
    const STAGE_LABEL: &'static str = "interaction planning";
    const PROPOSAL_LABEL: &'static str = "interaction proposal";

    fn response_schema(&self) -> Value {
        interaction_schema(self.max_scenarios, self.plan.items.len())
    }

    fn initial_messages(&self) -> Result<Vec<LlmMessage>> {
        interaction_messages(self.guidance, self.plan, self.max_scenarios)
    }

    fn repair_messages(&self, previous: &Value, feedback: &str) -> Result<Vec<LlmMessage>> {
        repair_messages(
            self.guidance,
            self.plan,
            self.max_scenarios,
            previous,
            feedback,
        )
    }

    fn shape_violations(&self, proposal: &Value) -> Vec<String> {
        shape_violations(proposal, self.max_scenarios)
    }

    fn evaluate(&self, proposal: &Self::Proposal) -> Self::Policy {
        evaluate_interactions(self.plan, proposal, self.max_scenarios)
    }

    fn rejection(policy: &Self::Policy) -> Result<Option<String>> {
        if policy.accepted {
            return Ok(None);
        }
        Ok(Some(serde_json::to_string(&policy.violations)?))
    }

    fn policy_subject(&self, proposal: &Self::Proposal) -> Vec<(&'static str, Value)> {
        vec![("interactions", json!(proposal))]
    }
}

pub async fn author_interaction_evidence(
    model: &str,
    guidance: &str,
    plan: &AcceptancePlan,
    candidate: &AcceptanceInteractionCandidate,
    trace_dir: &Path,
    max_output_tokens: usize,
) -> Result<AcceptanceInteractionEvidenceSummary> {
    let gateway = OmlxGateway::new();
    author_interaction_evidence_with_gateway(
        &gateway,
        model,
        guidance,
        plan,
        candidate,
        trace_dir,
        max_output_tokens,
    )
    .await
}

pub async fn author_interaction_evidence_with_gateway<G: LlmGateway + ?Sized>(
    gateway: &G,
    model: &str,
    guidance: &str,
    plan: &AcceptancePlan,
    candidate: &AcceptanceInteractionCandidate,
    trace_dir: &Path,
    max_output_tokens: usize,
) -> Result<AcceptanceInteractionEvidenceSummary> {
    author_evidence_in(
        &RunIo::real(),
        gateway,
        model,
        guidance,
        plan,
        candidate,
        trace_dir,
        max_output_tokens,
    )
    .await
}

/// Author evidence with the trace written through `io`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn author_evidence_in<G: LlmGateway + ?Sized>(
    io: &RunIo,
    gateway: &G,
    model: &str,
    guidance: &str,
    plan: &AcceptancePlan,
    candidate: &AcceptanceInteractionCandidate,
    trace_dir: &Path,
    max_output_tokens: usize,
) -> Result<AcceptanceInteractionEvidenceSummary> {
    validate_candidate(guidance, plan, candidate)?;
    let stage = EvidenceStage {
        guidance,
        plan,
        candidate,
    };
    let accepted =
        run_proposal_stage(io, gateway, &stage, model, trace_dir, max_output_tokens).await?;
    Ok(AcceptanceInteractionEvidenceSummary {
        model: model.to_string(),
        trace_file: accepted.trace_file,
        duration_ms: accepted.duration_ms,
        max_output_tokens,
        attempts: accepted.attempts,
        evidence: accepted.proposal,
        policy: accepted.policy,
    })
}

/// Authors one combined risk and probe for a validated candidate.
struct EvidenceStage<'a> {
    guidance: &'a str,
    plan: &'a AcceptancePlan,
    candidate: &'a AcceptanceInteractionCandidate,
}

impl ProposalStage for EvidenceStage<'_> {
    type Proposal = AcceptanceInteractionEvidence;
    type Policy = AcceptanceInteractionEvidencePolicyOutcome;

    const ADVISORY_KIND: SemanticAdvisoryKind = SemanticAdvisoryKind::AcceptanceInteractionEvidence;
    const SCHEMA_VERSION: &'static str = ACCEPTANCE_INTERACTION_EVIDENCE_SCHEMA_VERSION;
    const MAX_INPUT_CHARS: usize = DEFAULT_MAX_INTERACTION_INPUT_CHARS;
    const ATTEMPT_FINISHED_EVENT: &'static str =
        crate::runtime_events::ACCEPTANCE_INTERACTION_EVIDENCE_ATTEMPT_FINISHED;
    const POLICY_EVALUATED_EVENT: &'static str =
        crate::runtime_events::ACCEPTANCE_INTERACTION_EVIDENCE_POLICY_EVALUATED;
    const STAGE_LABEL: &'static str = "interaction evidence";
    const PROPOSAL_LABEL: &'static str = "supplied-interaction evidence";

    fn response_schema(&self) -> Value {
        evidence_schema(self.plan.items.len())
    }

    fn initial_messages(&self) -> Result<Vec<LlmMessage>> {
        evidence_messages(self.guidance, self.plan, self.candidate)
    }

    fn repair_messages(&self, previous: &Value, feedback: &str) -> Result<Vec<LlmMessage>> {
        evidence_repair_messages(self.guidance, self.plan, self.candidate, previous, feedback)
    }

    fn shape_violations(&self, proposal: &Value) -> Vec<String> {
        evidence_shape_violations(proposal)
    }

    fn evaluate(&self, proposal: &Self::Proposal) -> Self::Policy {
        evaluate_evidence(self.candidate, proposal)
    }

    fn rejection(policy: &Self::Policy) -> Result<Option<String>> {
        if policy.accepted {
            return Ok(None);
        }
        Ok(Some(serde_json::to_string(&policy.violations)?))
    }

    fn policy_subject(&self, proposal: &Self::Proposal) -> Vec<(&'static str, Value)> {
        vec![
            ("candidate", json!(self.candidate)),
            ("evidence", json!(proposal)),
        ]
    }
}

pub fn evaluate_evidence(
    candidate: &AcceptanceInteractionCandidate,
    evidence: &AcceptanceInteractionEvidence,
) -> AcceptanceInteractionEvidencePolicyOutcome {
    let mut violations = Vec::new();
    if evidence.schema_version != ACCEPTANCE_INTERACTION_EVIDENCE_SCHEMA_VERSION {
        violations.push(AcceptanceInteractionEvidenceViolation::WrongSchema {
            actual: evidence.schema_version.clone(),
        });
    }
    if evidence.candidate_id != candidate.id {
        violations.push(AcceptanceInteractionEvidenceViolation::WrongCandidateId {
            expected: candidate.id.clone(),
            actual: evidence.candidate_id.clone(),
        });
    }
    let expected = candidate.item_ids.iter().cloned().collect::<HashSet<_>>();
    let actual = evidence.item_ids.iter().cloned().collect::<HashSet<_>>();
    if expected != actual || evidence.item_ids.len() != candidate.item_ids.len() {
        violations.push(AcceptanceInteractionEvidenceViolation::WrongItemIds {
            expected: candidate.item_ids.clone(),
            actual: evidence.item_ids.clone(),
        });
    }
    let mut seen = HashSet::new();
    for item_id in &evidence.item_ids {
        if !seen.insert(item_id.as_str()) {
            violations.push(AcceptanceInteractionEvidenceViolation::DuplicateItemId {
                item_id: item_id.clone(),
            });
        }
    }
    if evidence.risk.trim().is_empty() {
        violations.push(AcceptanceInteractionEvidenceViolation::EmptyRisk);
    }
    if evidence.suggested_evidence.trim().is_empty() {
        violations.push(AcceptanceInteractionEvidenceViolation::EmptySuggestedEvidence);
    }
    AcceptanceInteractionEvidencePolicyOutcome {
        accepted: violations.is_empty(),
        violations,
    }
}

fn validate_candidate(
    guidance: &str,
    plan: &AcceptancePlan,
    candidate: &AcceptanceInteractionCandidate,
) -> Result<()> {
    let plan_policy = evaluate_plan(guidance, plan, plan.items.len().max(1));
    if !plan_policy.accepted {
        bail!(
            "interaction evidence requires a valid atomic plan: {}",
            serde_json::to_string(&plan_policy.violations)?
        );
    }
    if candidate.schema_version != ACCEPTANCE_INTERACTION_CANDIDATE_SCHEMA_VERSION {
        bail!(
            "candidate schema_version must equal `{ACCEPTANCE_INTERACTION_CANDIDATE_SCHEMA_VERSION}`"
        );
    }
    if candidate.id.trim().is_empty() || !valid_id(&candidate.id) {
        bail!("candidate id must be a non-empty stable ID");
    }
    if candidate.item_ids.len() < 2 {
        bail!("candidate must link at least two item IDs");
    }
    let known_ids = plan
        .items
        .iter()
        .map(|item| item.id.as_str())
        .collect::<HashSet<_>>();
    let mut seen = HashSet::new();
    for item_id in &candidate.item_ids {
        if !seen.insert(item_id.as_str()) {
            bail!("candidate contains duplicate item ID `{item_id}`");
        }
        if !known_ids.contains(item_id.as_str()) {
            bail!("candidate contains unknown item ID `{item_id}`");
        }
    }
    Ok(())
}

pub fn evaluate_interactions(
    plan: &AcceptancePlan,
    interactions: &AcceptanceInteractions,
    max_scenarios: usize,
) -> AcceptanceInteractionPolicyOutcome {
    let mut violations = Vec::new();
    if interactions.schema_version != ACCEPTANCE_INTERACTIONS_SCHEMA_VERSION {
        violations.push(AcceptanceInteractionViolation::WrongSchema {
            actual: interactions.schema_version.clone(),
        });
    }
    if interactions.scenarios.is_empty() {
        violations.push(AcceptanceInteractionViolation::NoScenarios);
    }
    if interactions.scenarios.len() > max_scenarios {
        violations.push(AcceptanceInteractionViolation::TooManyScenarios {
            maximum: max_scenarios,
            actual: interactions.scenarios.len(),
        });
    }

    let known_ids = plan
        .items
        .iter()
        .map(|item| item.id.as_str())
        .collect::<HashSet<_>>();
    let mut scenario_ids = HashSet::new();
    for (index, scenario) in interactions.scenarios.iter().enumerate() {
        if scenario.id.trim().is_empty() {
            violations.push(AcceptanceInteractionViolation::EmptyId { index });
        } else {
            if !valid_id(&scenario.id) {
                violations.push(AcceptanceInteractionViolation::InvalidId {
                    id: scenario.id.clone(),
                });
            }
            if !scenario_ids.insert(scenario.id.as_str()) {
                violations.push(AcceptanceInteractionViolation::DuplicateId {
                    id: scenario.id.clone(),
                });
            }
        }
        if scenario.item_ids.len() < 2 {
            violations.push(AcceptanceInteractionViolation::TooFewItemIds {
                id: scenario.id.clone(),
            });
        }
        let mut linked_ids = HashSet::new();
        for item_id in &scenario.item_ids {
            if !linked_ids.insert(item_id.as_str()) {
                violations.push(AcceptanceInteractionViolation::DuplicateItemId {
                    scenario_id: scenario.id.clone(),
                    item_id: item_id.clone(),
                });
            }
            if !known_ids.contains(item_id.as_str()) {
                violations.push(AcceptanceInteractionViolation::UnknownItemId {
                    scenario_id: scenario.id.clone(),
                    item_id: item_id.clone(),
                });
            }
        }
        if scenario.risk.trim().is_empty() {
            violations.push(AcceptanceInteractionViolation::EmptyRisk {
                id: scenario.id.clone(),
            });
        }
        if scenario.suggested_evidence.trim().is_empty() {
            violations.push(AcceptanceInteractionViolation::EmptySuggestedEvidence {
                id: scenario.id.clone(),
            });
        }
    }

    AcceptanceInteractionPolicyOutcome {
        accepted: violations.is_empty(),
        scenario_count: interactions.scenarios.len(),
        violations,
    }
}

fn interaction_messages(
    guidance: &str,
    plan: &AcceptancePlan,
    max_scenarios: usize,
) -> Result<Vec<LlmMessage>> {
    Ok(vec![
        LlmMessage::system(
            "You are an isolated acceptance-interaction advisor. Atomic requirements and their ordinary evidence are already fixed. Identify high-risk combined scenarios where each requirement could pass independently while their interaction still fails. Consider sequencing, limits, interruption, failure, cleanup, and lifecycle boundaries when supported by the inputs. Do not solve the task, use tools, invent requirements, or claim completion. The root keys must be exactly `schema_version` and `scenarios`, with schema_version exactly `acceptance_interactions.v1`. Every scenario must have exactly `id`, `item_ids`, `risk`, and `suggested_evidence`. item_ids must contain at least two distinct IDs copied from the atomic plan. Return exactly one JSON object without Markdown or code fences.",
        ),
        LlmMessage::user(format!(
            "Task guidance:\n{guidance}\n\nValidated atomic plan:\n{}\n\nReturn at most {max_scenarios} necessary interaction scenarios. suggested_evidence must exercise the linked requirements together, not as separate probes.",
            serde_json::to_string_pretty(plan)?
        )),
    ])
}

fn evidence_messages(
    guidance: &str,
    plan: &AcceptancePlan,
    candidate: &AcceptanceInteractionCandidate,
) -> Result<Vec<LlmMessage>> {
    Ok(vec![
        LlmMessage::system(
            "You are an isolated interaction-evidence advisor. Deterministic policy has already selected one exact group of acceptance requirements. Author one risk and one deterministic probe that exercises every supplied item together in a single scenario. Do not split the items into separate probes, change their identity, solve the task, use tools, or claim completion. The root keys must be exactly `schema_version`, `candidate_id`, `item_ids`, `risk`, and `suggested_evidence`, with schema_version exactly `acceptance_interaction_evidence.v1`. Copy candidate_id and every item_id exactly from the supplied candidate. Return exactly one JSON object without Markdown or code fences.",
        ),
        LlmMessage::user(format!(
            "Task guidance:\n{guidance}\n\nValidated atomic plan:\n{}\n\nSupplied interaction candidate:\n{}\n\nThe suggested evidence must state a concrete setup, intervention, and observable outcomes that exercise all candidate items simultaneously.",
            serde_json::to_string_pretty(plan)?,
            serde_json::to_string_pretty(candidate)?
        )),
    ])
}

fn evidence_repair_messages(
    guidance: &str,
    plan: &AcceptancePlan,
    candidate: &AcceptanceInteractionCandidate,
    previous: &Value,
    feedback: &str,
) -> Result<Vec<LlmMessage>> {
    if previous.is_null() {
        return Err(anyhow!("evidence repair requires a previous proposal"));
    }
    Ok(vec![
        LlmMessage::system(
            "Repair only the rejected interaction-evidence proposal. Copy every already-valid field unchanged and make only the changes named by deterministic feedback. The root keys must be exactly `schema_version`, `candidate_id`, `item_ids`, `risk`, and `suggested_evidence`, with schema_version exactly `acceptance_interaction_evidence.v1`. Copy candidate_id and every supplied item_id exactly. Return exactly one JSON object without Markdown or code fences.",
        ),
        LlmMessage::user(format!(
            "Task guidance:\n{guidance}\n\nValidated atomic plan:\n{}\n\nSupplied interaction candidate:\n{}\n\nPrevious proposal:\n{}\n\nDeterministic validation feedback:\n{feedback}\n\nReturn one corrected combined-evidence proposal.",
            serde_json::to_string_pretty(plan)?,
            serde_json::to_string_pretty(candidate)?,
            serde_json::to_string_pretty(previous)?
        )),
    ])
}

fn evidence_shape_violations(proposal: &Value) -> Vec<String> {
    let Some(root) = proposal.as_object() else {
        return vec!["root must be a JSON object".to_string()];
    };
    let mut violations = Vec::new();
    let fields = [
        "schema_version",
        "candidate_id",
        "item_ids",
        "risk",
        "suggested_evidence",
    ];
    for field in fields {
        if !root.contains_key(field) {
            violations.push(format!("root is missing required field `{field}`"));
        }
    }
    for field in root.keys() {
        if !fields.contains(&field.as_str()) {
            violations.push(format!("root has unsupported field `{field}`; remove it"));
        }
    }
    if let Some(version) = root.get("schema_version")
        && version.as_str() != Some(ACCEPTANCE_INTERACTION_EVIDENCE_SCHEMA_VERSION)
    {
        violations.push(format!(
            "schema_version must equal `{ACCEPTANCE_INTERACTION_EVIDENCE_SCHEMA_VERSION}`"
        ));
    }
    for field in [
        "schema_version",
        "candidate_id",
        "risk",
        "suggested_evidence",
    ] {
        if let Some(value) = root.get(field)
            && !value.is_string()
        {
            violations.push(format!("root.{field} must be a string"));
        }
    }
    if let Some(item_ids) = root.get("item_ids") {
        match item_ids.as_array() {
            Some(item_ids) => {
                if item_ids.len() < 2 {
                    violations.push("root.item_ids must contain at least two IDs".to_string());
                }
                for (index, item_id) in item_ids.iter().enumerate() {
                    if !item_id.is_string() {
                        violations.push(format!("root.item_ids[{index}] must be a string"));
                    }
                }
            }
            None => violations.push("root.item_ids must be an array".to_string()),
        }
    }
    violations
}

fn evidence_schema(max_item_ids: usize) -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": [
            "schema_version",
            "candidate_id",
            "item_ids",
            "risk",
            "suggested_evidence"
        ],
        "properties": {
            "schema_version": {
                "type": "string",
                "const": ACCEPTANCE_INTERACTION_EVIDENCE_SCHEMA_VERSION
            },
            "candidate_id": { "type": "string" },
            "item_ids": {
                "type": "array",
                "minItems": 2,
                "maxItems": max_item_ids,
                "uniqueItems": true,
                "items": { "type": "string" }
            },
            "risk": { "type": "string" },
            "suggested_evidence": { "type": "string" }
        }
    })
}

fn repair_messages(
    guidance: &str,
    plan: &AcceptancePlan,
    max_scenarios: usize,
    previous: &Value,
    feedback: &str,
) -> Result<Vec<LlmMessage>> {
    if previous.is_null() {
        return Err(anyhow!("interaction repair requires a previous proposal"));
    }
    Ok(vec![
        LlmMessage::system(
            "Repair only the rejected interaction proposal. Copy every already-valid field unchanged and make only the changes named by deterministic feedback. The root keys must be exactly `schema_version` and `scenarios`, with schema_version exactly `acceptance_interactions.v1`. Every scenario must have exactly `id`, `item_ids`, `risk`, and `suggested_evidence`; item_ids must contain at least two distinct IDs from the atomic plan. Return exactly one JSON object without Markdown or code fences.",
        ),
        LlmMessage::user(format!(
            "Task guidance:\n{guidance}\n\nValidated atomic plan:\n{}\n\nPrevious proposal:\n{}\n\nDeterministic validation feedback:\n{feedback}\n\nReturn at most {max_scenarios} corrected interaction scenarios.",
            serde_json::to_string_pretty(plan)?,
            serde_json::to_string_pretty(previous)?
        )),
    ])
}

fn shape_violations(proposal: &Value, max_scenarios: usize) -> Vec<String> {
    let Some(root) = proposal.as_object() else {
        return vec!["root must be a JSON object".to_string()];
    };
    let mut violations = Vec::new();
    let root_fields = ["schema_version", "scenarios"];
    for field in root_fields {
        if !root.contains_key(field) {
            violations.push(format!("root is missing required field `{field}`"));
        }
    }
    for field in root.keys() {
        if !root_fields.contains(&field.as_str()) {
            violations.push(format!("root has unsupported field `{field}`; remove it"));
        }
    }
    if let Some(version) = root.get("schema_version")
        && version.as_str() != Some(ACCEPTANCE_INTERACTIONS_SCHEMA_VERSION)
    {
        violations.push(format!(
            "schema_version must equal `{ACCEPTANCE_INTERACTIONS_SCHEMA_VERSION}`"
        ));
    }
    let Some(scenarios) = root.get("scenarios") else {
        return violations;
    };
    let Some(scenarios) = scenarios.as_array() else {
        violations.push("`scenarios` must be an array".to_string());
        return violations;
    };
    if scenarios.is_empty() {
        violations.push("`scenarios` must contain at least one scenario".to_string());
    }
    if scenarios.len() > max_scenarios {
        violations.push(format!(
            "`scenarios` must contain at most {max_scenarios} scenarios"
        ));
    }
    let fields = ["id", "item_ids", "risk", "suggested_evidence"];
    for (index, scenario) in scenarios.iter().enumerate() {
        let Some(scenario) = scenario.as_object() else {
            violations.push(format!("scenarios[{index}] must be a JSON object"));
            continue;
        };
        for field in fields {
            if !scenario.contains_key(field) {
                violations.push(format!(
                    "scenarios[{index}] is missing required field `{field}`"
                ));
            }
        }
        for field in scenario.keys() {
            if !fields.contains(&field.as_str()) {
                violations.push(format!(
                    "scenarios[{index}] has unsupported field `{field}`; remove it"
                ));
            }
        }
        for field in ["id", "risk", "suggested_evidence"] {
            if let Some(value) = scenario.get(field)
                && !value.is_string()
            {
                violations.push(format!("scenarios[{index}].{field} must be a string"));
            }
        }
        if let Some(item_ids) = scenario.get("item_ids") {
            match item_ids.as_array() {
                Some(item_ids) => {
                    if item_ids.len() < 2 {
                        violations.push(format!(
                            "scenarios[{index}].item_ids must contain at least two IDs"
                        ));
                    }
                    for (item_index, item_id) in item_ids.iter().enumerate() {
                        if !item_id.is_string() {
                            violations.push(format!(
                                "scenarios[{index}].item_ids[{item_index}] must be a string"
                            ));
                        }
                    }
                }
                None => violations.push(format!("scenarios[{index}].item_ids must be an array")),
            }
        }
    }
    violations
}

fn interaction_schema(max_scenarios: usize, max_item_ids: usize) -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["schema_version", "scenarios"],
        "properties": {
            "schema_version": {
                "type": "string",
                "const": ACCEPTANCE_INTERACTIONS_SCHEMA_VERSION
            },
            "scenarios": {
                "type": "array",
                "minItems": 1,
                "maxItems": max_scenarios,
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["id", "item_ids", "risk", "suggested_evidence"],
                    "properties": {
                        "id": { "type": "string" },
                        "item_ids": {
                            "type": "array",
                            "minItems": 2,
                            "maxItems": max_item_ids,
                            "uniqueItems": true,
                            "items": { "type": "string" }
                        },
                        "risk": { "type": "string" },
                        "suggested_evidence": { "type": "string" }
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acceptance_plan::{
        ACCEPTANCE_PLAN_SCHEMA_VERSION, AcceptanceItem, AcceptanceItemKind,
    };
    use crate::project_io::memory::MemoryProject;
    use async_trait::async_trait;
    use mojentic::MojenticError;
    use mojentic::llm::CompletionConfig;
    use mojentic::llm::gateway::StreamChunk;
    use mojentic::llm::models::LlmGatewayResponse;
    use mojentic::llm::tools::LlmTool;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::time::Duration;

    fn plan() -> AcceptancePlan {
        AcceptancePlan {
            schema_version: ACCEPTANCE_PLAN_SCHEMA_VERSION.into(),
            items: vec![
                AcceptanceItem {
                    id: "limit".into(),
                    requirement: "Limit active work.".into(),
                    kind: AcceptanceItemKind::Behavior,
                    source_excerpt: "Limit active work.".into(),
                    suggested_evidence: "Measure active work.".into(),
                },
                AcceptanceItem {
                    id: "cleanup".into(),
                    requirement: "Cleanup interrupted work.".into(),
                    kind: AcceptanceItemKind::Behavior,
                    source_excerpt: "Cleanup interrupted work.".into(),
                    suggested_evidence: "Interrupt and observe cleanup.".into(),
                },
            ],
        }
    }

    fn accepted_interactions() -> AcceptanceInteractions {
        AcceptanceInteractions {
            schema_version: ACCEPTANCE_INTERACTIONS_SCHEMA_VERSION.into(),
            scenarios: vec![AcceptanceInteractionScenario {
                id: "limit_cleanup".into(),
                item_ids: vec!["limit".into(), "cleanup".into()],
                risk: "Queued work may not clean up.".into(),
                suggested_evidence: "Interrupt excess work and observe cleanup.".into(),
            }],
        }
    }

    fn candidate() -> AcceptanceInteractionCandidate {
        AcceptanceInteractionCandidate {
            schema_version: ACCEPTANCE_INTERACTION_CANDIDATE_SCHEMA_VERSION.into(),
            id: "limit_cleanup".into(),
            item_ids: vec!["limit".into(), "cleanup".into()],
        }
    }

    fn accepted_evidence() -> AcceptanceInteractionEvidence {
        AcceptanceInteractionEvidence {
            schema_version: ACCEPTANCE_INTERACTION_EVIDENCE_SCHEMA_VERSION.into(),
            candidate_id: "limit_cleanup".into(),
            item_ids: vec!["limit".into(), "cleanup".into()],
            risk: "Queued work may not clean up.".into(),
            suggested_evidence: "Interrupt excess work and observe cleanup.".into(),
        }
    }

    struct ProposalGateway {
        proposals: Mutex<VecDeque<Value>>,
    }

    #[async_trait]
    impl LlmGateway for ProposalGateway {
        async fn complete(
            &self,
            _model: &str,
            _messages: &[LlmMessage],
            _tools: Option<&[Box<dyn LlmTool>]>,
            config: &CompletionConfig,
        ) -> std::result::Result<LlmGatewayResponse, MojenticError> {
            assert_eq!(config.max_tool_iterations, 0);
            let proposal = self
                .proposals
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted interaction proposal");
            tokio::time::advance(Duration::from_millis(37)).await;
            Ok(LlmGatewayResponse {
                evidence: Default::default(),
                content: Some(serde_json::to_string(&proposal).unwrap()),
                object: None,
                tool_calls: Vec::new(),
                thinking: Some("interaction reasoning".into()),
                native_items: None,
            })
        }

        async fn complete_json(
            &self,
            _model: &str,
            _messages: &[LlmMessage],
            _schema: Value,
            _config: &CompletionConfig,
        ) -> std::result::Result<Value, MojenticError> {
            unreachable!("interaction planning captures reasoning through complete")
        }

        async fn get_available_models(&self) -> std::result::Result<Vec<String>, MojenticError> {
            Ok(Vec::new())
        }

        async fn calculate_embeddings(
            &self,
            _text: &str,
            _model: Option<&str>,
        ) -> std::result::Result<Vec<f32>, MojenticError> {
            Ok(Vec::new())
        }

        fn complete_stream<'a>(
            &'a self,
            _model: &'a str,
            _messages: &'a [LlmMessage],
            _tools: Option<&'a [Box<dyn LlmTool>]>,
            _config: &'a CompletionConfig,
        ) -> std::pin::Pin<
            Box<
                dyn futures::Stream<Item = std::result::Result<StreamChunk, MojenticError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(futures::stream::empty())
        }
    }

    /// The payloads of every `kind` event in the project's only trace file.
    fn traced(project: &MemoryProject, kind: &str) -> Vec<Value> {
        let files = project.read_dir(project.path()).unwrap();
        assert_eq!(files.len(), 1, "one transaction writes one trace");
        project
            .read_to_string(&files[0])
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|event| event["kind"] == kind)
            .map(|event| event["payload"].clone())
            .collect()
    }

    fn finished(attempt: usize, outcome: &str, error: Option<&str>) -> Value {
        json!({
            "attempt": attempt,
            "maximum_attempts": 3,
            "outcome": outcome,
            "error": error,
        })
    }

    const GUIDANCE: &str = "Limit active work. Cleanup interrupted work.";
    const RISKLESS_SCENARIO: &str = r#"[{"kind":"empty_risk","id":"limit_cleanup"}]"#;
    const RISKLESS_EVIDENCE: &str = r#"[{"kind":"empty_risk"}]"#;

    /// Well-shaped interactions that policy rejects with [`RISKLESS_SCENARIO`].
    fn riskless_interactions() -> AcceptanceInteractions {
        let mut interactions = accepted_interactions();
        interactions.scenarios[0].risk.clear();
        interactions
    }

    /// Well-shaped evidence that policy rejects with [`RISKLESS_EVIDENCE`].
    fn riskless_evidence() -> AcceptanceInteractionEvidence {
        AcceptanceInteractionEvidence {
            risk: String::new(),
            ..accepted_evidence()
        }
    }

    fn scripted(proposals: Vec<Value>) -> ProposalGateway {
        ProposalGateway {
            proposals: Mutex::new(proposals.into()),
        }
    }

    async fn interactions_in(
        project: &MemoryProject,
        gateway: &ProposalGateway,
    ) -> Result<AcceptanceInteractionPlanningSummary> {
        plan_interactions_in(
            &project.run_io(),
            gateway,
            "small-model",
            GUIDANCE,
            &plan(),
            project.path(),
            4,
            64,
        )
        .await
    }

    async fn evidence_in(
        project: &MemoryProject,
        gateway: &ProposalGateway,
    ) -> Result<AcceptanceInteractionEvidenceSummary> {
        author_evidence_in(
            &project.run_io(),
            gateway,
            "small-model",
            GUIDANCE,
            &plan(),
            &candidate(),
            project.path(),
            64,
        )
        .await
    }

    #[test]
    fn policy_rejects_single_unknown_and_duplicate_links() {
        let mut interactions = accepted_interactions();
        interactions.scenarios[0].item_ids = vec!["missing".into(), "missing".into()];

        let outcome = evaluate_interactions(&plan(), &interactions, 4);

        assert!(!outcome.accepted);
        assert!(outcome.violations.iter().any(|violation| matches!(
            violation,
            AcceptanceInteractionViolation::DuplicateItemId { .. }
        )));
        assert!(outcome.violations.iter().any(|violation| matches!(
            violation,
            AcceptanceInteractionViolation::UnknownItemId { .. }
        )));
    }

    #[tokio::test(start_paused = true)]
    async fn interaction_planning_repairs_shape_and_remains_measurement_only() {
        let project = MemoryProject::new();
        let gateway = ProposalGateway {
            proposals: Mutex::new(
                vec![
                    json!({"interactions": [{"description": "wrong"}]}),
                    serde_json::to_value(accepted_interactions()).unwrap(),
                ]
                .into(),
            ),
        };

        let summary = plan_interactions_in(
            &project.run_io(),
            &gateway,
            "small-model",
            "Limit active work. Cleanup interrupted work.",
            &plan(),
            project.path(),
            4,
            64,
        )
        .await
        .unwrap();

        assert_eq!(summary.attempts, 2);
        assert!(summary.policy.accepted);
        let events = project.read_to_string(summary.trace_file).unwrap();
        assert!(events.contains("acceptance_interactions.policy_evaluated"));
        assert!(events.contains("\"authority\":\"measurement_only\""));
        assert!(events.contains("\"outcome\":\"decode_failed\""));
        assert!(events.contains("\"thinking_chars\":21"));
    }

    #[tokio::test(start_paused = true)]
    async fn both_summaries_report_the_time_their_model_calls_took() {
        let project = MemoryProject::new();
        let gateway = ProposalGateway {
            proposals: Mutex::new(
                vec![
                    serde_json::to_value(accepted_interactions()).unwrap(),
                    serde_json::to_value(accepted_evidence()).unwrap(),
                ]
                .into(),
            ),
        };
        let guidance = "Limit active work. Cleanup interrupted work.";
        let interactions = plan_interactions_in(
            &project.run_io(),
            &gateway,
            "small-model",
            guidance,
            &plan(),
            project.path(),
            4,
            64,
        )
        .await
        .unwrap();
        assert_eq!(interactions.duration_ms, 37);
        let evidence = author_evidence_in(
            &project.run_io(),
            &gateway,
            "small-model",
            guidance,
            &plan(),
            &candidate(),
            project.path(),
            64,
        )
        .await
        .unwrap();
        assert_eq!(evidence.duration_ms, 37);
    }

    #[test]
    fn supplied_evidence_requires_the_exact_candidate_identity() {
        let mut evidence = accepted_evidence();
        evidence.item_ids = vec!["limit".into(), "missing".into()];

        let outcome = evaluate_evidence(&candidate(), &evidence);

        assert!(!outcome.accepted);
        assert!(outcome.violations.iter().any(|violation| matches!(
            violation,
            AcceptanceInteractionEvidenceViolation::WrongItemIds { .. }
        )));
    }

    #[tokio::test(start_paused = true)]
    async fn supplied_evidence_repairs_shape_and_remains_measurement_only() {
        let project = MemoryProject::new();
        let gateway = ProposalGateway {
            proposals: Mutex::new(
                vec![
                    json!({"scenario": {"description": "wrong"}}),
                    serde_json::to_value(accepted_evidence()).unwrap(),
                ]
                .into(),
            ),
        };

        let summary = author_evidence_in(
            &project.run_io(),
            &gateway,
            "small-model",
            "Limit active work. Cleanup interrupted work.",
            &plan(),
            &candidate(),
            project.path(),
            64,
        )
        .await
        .unwrap();

        assert_eq!(summary.attempts, 2);
        assert!(summary.policy.accepted);
        let events = project.read_to_string(summary.trace_file).unwrap();
        assert!(events.contains("acceptance_interaction_evidence.policy_evaluated"));
        assert!(events.contains("\"authority\":\"measurement_only\""));
        assert!(events.contains("\"outcome\":\"decode_failed\""));
    }

    #[tokio::test(start_paused = true)]
    async fn interaction_planning_repairs_shape_then_policy_and_traces_each_attempt() {
        let project = MemoryProject::new();
        let gateway = scripted(vec![
            json!([]),
            json!(riskless_interactions()),
            json!(accepted_interactions()),
        ]);

        let summary = interactions_in(&project, &gateway).await.unwrap();

        assert_eq!(summary.attempts, 3);
        assert_eq!(summary.duration_ms, 111);
        assert_eq!(summary.interactions, accepted_interactions());
        assert_eq!(
            traced(&project, "acceptance_interactions.attempt_finished"),
            [
                finished(
                    1,
                    "decode_failed",
                    Some(r#"["root must be a JSON object"]"#)
                ),
                finished(2, "policy_rejected", Some(RISKLESS_SCENARIO)),
                finished(3, "accepted", None),
            ]
        );
        assert_eq!(
            traced(&project, "acceptance_interactions.policy_evaluated"),
            [
                json!({
                    "schema_version": "acceptance_interactions.v1",
                    "attempt": 2,
                    "interactions": riskless_interactions(),
                    "policy": { "accepted": false, "scenario_count": 1, "violations": [{ "kind": "empty_risk", "id": "limit_cleanup" }] },
                    "authority": "measurement_only",
                }),
                json!({
                    "schema_version": "acceptance_interactions.v1",
                    "attempt": 3,
                    "interactions": accepted_interactions(),
                    "policy": { "accepted": true, "scenario_count": 1, "violations": [] },
                    "authority": "measurement_only",
                }),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn interaction_planning_stops_after_three_policy_rejections() {
        let project = MemoryProject::new();
        let gateway = scripted(vec![json!(riskless_interactions()); 3]);

        let error = interactions_in(&project, &gateway).await.unwrap_err();

        assert_eq!(
            error.to_string(),
            format!("interaction planning exhausted 3 attempts: {RISKLESS_SCENARIO}")
        );
        assert!(gateway.proposals.lock().unwrap().is_empty());
        assert_eq!(
            traced(&project, "acceptance_interactions.attempt_finished"),
            [1, 2, 3].map(|attempt| finished(attempt, "policy_rejected", Some(RISKLESS_SCENARIO)))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn evidence_authoring_repairs_shape_then_policy_and_traces_each_attempt() {
        let project = MemoryProject::new();
        let gateway = scripted(vec![
            json!([]),
            json!(riskless_evidence()),
            json!(accepted_evidence()),
        ]);

        let summary = evidence_in(&project, &gateway).await.unwrap();

        assert_eq!(summary.attempts, 3);
        assert_eq!(summary.duration_ms, 111);
        assert_eq!(summary.evidence, accepted_evidence());
        assert_eq!(
            traced(&project, "acceptance_interaction_evidence.attempt_finished"),
            [
                finished(
                    1,
                    "decode_failed",
                    Some(r#"["root must be a JSON object"]"#)
                ),
                finished(2, "policy_rejected", Some(RISKLESS_EVIDENCE)),
                finished(3, "accepted", None),
            ]
        );
        assert_eq!(
            traced(&project, "acceptance_interaction_evidence.policy_evaluated"),
            [
                json!({
                    "schema_version": "acceptance_interaction_evidence.v1",
                    "attempt": 2,
                    "candidate": candidate(),
                    "evidence": riskless_evidence(),
                    "policy": { "accepted": false, "violations": [{ "kind": "empty_risk" }] },
                    "authority": "measurement_only",
                }),
                json!({
                    "schema_version": "acceptance_interaction_evidence.v1",
                    "attempt": 3,
                    "candidate": candidate(),
                    "evidence": accepted_evidence(),
                    "policy": { "accepted": true, "violations": [] },
                    "authority": "measurement_only",
                }),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn evidence_authoring_stops_after_three_policy_rejections() {
        let project = MemoryProject::new();
        let gateway = scripted(vec![json!(riskless_evidence()); 3]);

        let error = evidence_in(&project, &gateway).await.unwrap_err();

        assert_eq!(
            error.to_string(),
            format!("interaction evidence exhausted 3 attempts: {RISKLESS_EVIDENCE}")
        );
        assert!(gateway.proposals.lock().unwrap().is_empty());
        assert_eq!(
            traced(&project, "acceptance_interaction_evidence.attempt_finished"),
            [1, 2, 3].map(|attempt| finished(attempt, "policy_rejected", Some(RISKLESS_EVIDENCE)))
        );
    }
}
