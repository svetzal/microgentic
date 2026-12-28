//! The bounded protocol shared by every acceptance proposal stage.
//!
//! A stage asks for a semantic advisory, checks the shape of the proposal,
//! decodes it, evaluates it with deterministic policy, and asks for a repair
//! until policy accepts it or the attempts run out. [`run_proposal_stage`] owns
//! that sequence, its limits, and its trace events. A [`ProposalStage`] supplies
//! only what differs: messages, schema, checks, and names.

use crate::project_io::RunIo;
use crate::semantic_advisory::{
    SemanticAdvisoryKind, SemanticAdvisoryRequest, request_semantic_advisory,
};
use crate::trace::TraceRecorder;
use anyhow::{Result, bail};
use mojentic::llm::LlmGateway;
use mojentic::llm::models::LlmMessage;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use tokio::time::Instant;

pub(crate) const MAX_PROPOSAL_ATTEMPTS: usize = 3;
const PROPOSAL_TEMPERATURE: f32 = 0.2;
const MAX_ID_BYTES: usize = 100;

/// What one acceptance stage contributes to the shared protocol.
pub(crate) trait ProposalStage {
    type Proposal: DeserializeOwned;
    type Policy: Serialize;

    const ADVISORY_KIND: SemanticAdvisoryKind;
    /// The version recorded with each policy evaluation.
    const SCHEMA_VERSION: &'static str;
    const MAX_INPUT_CHARS: usize;
    const ATTEMPT_FINISHED_EVENT: &'static str;
    const POLICY_EVALUATED_EVENT: &'static str;
    /// Names the stage in the error that reports exhausted attempts.
    const STAGE_LABEL: &'static str;
    /// Names the proposal in the error that reports a failed decode.
    const PROPOSAL_LABEL: &'static str;

    fn response_schema(&self) -> Value;
    fn initial_messages(&self) -> Result<Vec<LlmMessage>>;
    fn repair_messages(&self, previous: &Value, feedback: &str) -> Result<Vec<LlmMessage>>;
    fn shape_violations(&self, proposal: &Value) -> Vec<String>;
    fn evaluate(&self, proposal: &Self::Proposal) -> Self::Policy;
    /// The feedback for a rejected proposal, or `None` when policy accepted it.
    fn rejection(policy: &Self::Policy) -> Result<Option<String>>;
    /// The fields that identify what policy evaluated, for the policy event.
    fn policy_subject(&self, proposal: &Self::Proposal) -> Vec<(&'static str, Value)>;
}

/// A proposal that deterministic policy accepted, and what it took to get it.
pub(crate) struct AcceptedProposal<S: ProposalStage> {
    pub(crate) trace_file: PathBuf,
    pub(crate) duration_ms: u128,
    pub(crate) attempts: usize,
    pub(crate) proposal: S::Proposal,
    pub(crate) policy: S::Policy,
}

/// Run `stage` until policy accepts a proposal or the attempts run out, with
/// the trace written through `io`.
pub(crate) async fn run_proposal_stage<S: ProposalStage, G: LlmGateway + ?Sized>(
    io: &RunIo,
    gateway: &G,
    stage: &S,
    model: &str,
    trace_dir: &Path,
    max_output_tokens: usize,
) -> Result<AcceptedProposal<S>> {
    let trace = TraceRecorder::create_in(io, trace_dir)?;
    let started = Instant::now();
    let mut messages = stage.initial_messages()?;
    let mut last_error = "no attempt completed".to_string();

    for attempt in 1..=MAX_PROPOSAL_ATTEMPTS {
        let response = request_semantic_advisory(
            gateway,
            SemanticAdvisoryRequest {
                advisory_kind: S::ADVISORY_KIND,
                model,
                messages: &messages,
                response_schema: stage.response_schema(),
                max_input_chars: S::MAX_INPUT_CHARS,
                max_output_tokens,
                temperature: PROPOSAL_TEMPERATURE,
                capture_reasoning: true,
            },
            &trace,
        )
        .await;
        let raw_proposal = match response {
            Ok(response) => response.raw_proposal,
            Err(error) => {
                // There is no proposal to repair, so ask the same question again.
                last_error = error.to_string();
                trace_attempt::<S>(&trace, attempt, "advisory_failed", Some(&last_error))?;
                continue;
            }
        };

        let outcome = match decode(stage, &raw_proposal) {
            Err(error) => {
                last_error = error;
                "decode_failed"
            }
            Ok(proposal) => {
                let policy = stage.evaluate(&proposal);
                trace.event(
                    S::POLICY_EVALUATED_EVENT,
                    policy_event(stage, attempt, &proposal, &policy)?,
                )?;
                let Some(rejection) = S::rejection(&policy)? else {
                    trace_attempt::<S>(&trace, attempt, "accepted", None)?;
                    return Ok(AcceptedProposal {
                        trace_file: trace.path().to_path_buf(),
                        duration_ms: started.elapsed().as_millis(),
                        attempts: attempt,
                        proposal,
                        policy,
                    });
                };
                last_error = rejection;
                "policy_rejected"
            }
        };
        trace_attempt::<S>(&trace, attempt, outcome, Some(&last_error))?;
        messages = stage.repair_messages(&raw_proposal, &last_error)?;
    }

    bail!(
        "{} exhausted {MAX_PROPOSAL_ATTEMPTS} attempts: {last_error}",
        S::STAGE_LABEL
    )
}

/// Decode a proposal whose shape is valid, or say what a repair must change.
fn decode<S: ProposalStage>(
    stage: &S,
    raw_proposal: &Value,
) -> std::result::Result<S::Proposal, String> {
    let violations = stage.shape_violations(raw_proposal);
    if !violations.is_empty() {
        return Err(json!(violations).to_string());
    }
    serde_json::from_value(raw_proposal.clone())
        .map_err(|error| format!("decoding {}: {error}", S::PROPOSAL_LABEL))
}

fn policy_event<S: ProposalStage>(
    stage: &S,
    attempt: usize,
    proposal: &S::Proposal,
    policy: &S::Policy,
) -> Result<Map<String, Value>> {
    let mut event = Map::new();
    event.insert("schema_version".into(), S::SCHEMA_VERSION.into());
    event.insert("attempt".into(), attempt.into());
    for (field, value) in stage.policy_subject(proposal) {
        event.insert(field.into(), value);
    }
    event.insert("policy".into(), serde_json::to_value(policy)?);
    event.insert("authority".into(), "measurement_only".into());
    Ok(event)
}

fn trace_attempt<S: ProposalStage>(
    trace: &TraceRecorder,
    attempt: usize,
    outcome: &str,
    error: Option<&str>,
) -> Result<()> {
    trace.event(
        S::ATTEMPT_FINISHED_EVENT,
        json!({
            "attempt": attempt,
            "maximum_attempts": MAX_PROPOSAL_ATTEMPTS,
            "outcome": outcome,
            "error": error,
        }),
    )
}

/// Whether `id` is short and plain enough to be a stable identifier. Callers
/// report an empty ID separately.
pub(crate) fn valid_id(id: &str) -> bool {
    id.len() <= MAX_ID_BYTES
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stage whose shape check only wants an object, so that the typed
    /// decode can fail on its own.
    struct CountStage;

    #[derive(Debug, PartialEq, serde::Deserialize)]
    struct Count {
        count: u8,
    }

    impl ProposalStage for CountStage {
        type Proposal = Count;
        type Policy = bool;

        const ADVISORY_KIND: SemanticAdvisoryKind = SemanticAdvisoryKind::SituationAnalysis;
        const SCHEMA_VERSION: &'static str = "count.v1";
        const MAX_INPUT_CHARS: usize = 100;
        const ATTEMPT_FINISHED_EVENT: &'static str = "count.attempt_finished";
        const POLICY_EVALUATED_EVENT: &'static str = "count.policy_evaluated";
        const STAGE_LABEL: &'static str = "counting";
        const PROPOSAL_LABEL: &'static str = "count proposal";

        fn response_schema(&self) -> Value {
            json!({})
        }

        fn initial_messages(&self) -> Result<Vec<LlmMessage>> {
            Ok(Vec::new())
        }

        fn repair_messages(&self, _previous: &Value, _feedback: &str) -> Result<Vec<LlmMessage>> {
            Ok(Vec::new())
        }

        fn shape_violations(&self, proposal: &Value) -> Vec<String> {
            if proposal.is_object() {
                Vec::new()
            } else {
                vec!["root must be \"an object\"".into(), "count it".into()]
            }
        }

        fn evaluate(&self, _proposal: &Count) -> bool {
            true
        }

        fn rejection(_policy: &bool) -> Result<Option<String>> {
            Ok(None)
        }

        fn policy_subject(&self, proposal: &Count) -> Vec<(&'static str, Value)> {
            vec![("count", proposal.count.into())]
        }
    }

    #[test]
    fn decode_returns_a_well_shaped_proposal() {
        assert_eq!(
            decode(&CountStage, &json!({"count": 3})),
            Ok(Count { count: 3 })
        );
    }

    #[test]
    fn decode_reports_every_shape_violation_as_json() {
        assert_eq!(
            decode(&CountStage, &json!([])),
            Err(r#"["root must be \"an object\"","count it"]"#.to_string())
        );
    }

    #[test]
    fn decode_names_the_proposal_when_typed_decoding_fails() {
        let error = decode(&CountStage, &json!({"count": "three"})).unwrap_err();

        assert!(
            error.starts_with("decoding count proposal: invalid type: string \"three\""),
            "{error}"
        );
    }

    #[test]
    fn an_id_is_at_most_one_hundred_plain_characters() {
        assert!(valid_id("Limit_clean-up2"));
        assert!(valid_id(&"a".repeat(100)));
        assert!(!valid_id(&"a".repeat(101)));
        assert!(!valid_id("limit cleanup"));
    }
}
