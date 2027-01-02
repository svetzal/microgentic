use crate::project_io::{ProjectFiles, RunIo};
use crate::provenance::HarnessSourceState;
use crate::runtime_events as events;
use anyhow::{Context, Result};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Default)]
pub struct TraceAnalysis {
    pub trace_file: PathBuf,
    pub harness_source_state: Option<HarnessSourceState>,
    pub model: Option<String>,
    pub goal_file: Option<String>,
    pub tool_root: Option<String>,
    pub assembly_policy: Option<String>,
    pub transcript_policy: Option<String>,
    pub context_window_tokens: Option<usize>,
    pub max_model_interactions: Option<usize>,
    pub packet_type: Option<String>,
    pub expected_output_tokens: Option<usize>,
    pub semantic_advisory_call_count: usize,
    pub semantic_advisory_rejection_count: usize,
    pub semantic_advisory_kinds: Vec<String>,
    pub semantic_advisory_models: Vec<String>,
    pub semantic_advisory_duration_ms_total: u64,
    pub semantic_advisory_errors: Vec<String>,
    pub initial_context_catalog_enabled: bool,
    pub initial_context_required_ids: Vec<String>,
    pub initial_context_advisory_selected_ids: Vec<String>,
    pub initial_context_excluded_ids: Vec<String>,
    pub initial_context_guidance_chars: usize,
    pub initial_context_worker_message_chars: usize,
    pub initial_context_components: Vec<Value>,
    pub initial_context_policy_accepted: Option<bool>,
    pub initial_context_policy_violations: Vec<Value>,
    pub initial_context_policy_errors: Vec<String>,
    pub acceptance_ledger_enabled: bool,
    pub acceptance_ledger_entry_count: usize,
    pub acceptance_ledger_delivered_ids: Vec<String>,
    pub acceptance_ledger_evidence_submission_count: usize,
    pub acceptance_ledger_covered_ids: Vec<String>,
    pub acceptance_ledger_latest_incomplete_ids: Vec<String>,
    pub acceptance_ledger_done_rejection_count: usize,
    pub acceptance_ledger_latest_mutation_epoch: Option<usize>,
    pub reasoning_checkpoint_tokens: Option<usize>,
    pub reasoning_checkpoint_enabled: bool,
    pub reasoning_checkpoint_capture_count: usize,
    pub reasoning_checkpoint_delivery_count: usize,
    pub reasoning_checkpoint_max_retained_chars: usize,
    pub reasoning_checkpoint_max_retained_estimated_tokens: usize,
    pub reasoning_checkpoint_total_omitted_prefix_chars: usize,
    pub reasoning_checkpoint_last_sha256: Option<String>,
    // Legacy Slice-13 measurements remain populated for preserved traces.
    pub semantic_context_enabled: bool,
    pub semantic_context_analyzer_model: Option<String>,
    pub semantic_context_candidate_count: usize,
    pub semantic_context_analysis_duration_ms: Option<u64>,
    pub semantic_context_analysis_error: Option<String>,
    pub semantic_context_policy_accepted: Option<bool>,
    pub semantic_context_selected_ids: Vec<String>,
    pub semantic_context_injected_chars: usize,
    pub semantic_context_policy_violations: Vec<Value>,
    pub status: String,
    pub runtime_seconds: Option<f64>,
    pub llm_call_count: usize,
    /// Exact provider-bound request snapshots available for forensic review.
    pub provider_request_snapshot_count: usize,
    /// True when every context-ledger call has a corresponding exact request
    /// snapshot. False for legacy or partially written traces.
    pub provider_request_trace_complete: bool,
    /// Number of final non-empty provider response tool-call batches.
    pub response_tool_call_batch_count: usize,
    /// Aggregate call count reported by final provider response batches.
    pub reported_response_tool_call_count: usize,
    /// Per-call normalized response records retained in the trace.
    pub normalized_response_tool_call_count: usize,
    /// Largest final tool-call batch reported by one provider response.
    pub max_response_tool_call_batch_size: usize,
    /// Normalized calls whose canonical arguments exceeded the trace bound.
    pub truncated_response_tool_call_argument_count: usize,
    /// Whether aggregate and normalized call counts agree. `None` means the
    /// trace contains no non-empty final response batch to assess.
    pub response_tool_call_trace_complete: Option<bool>,
    pub max_llm_call_estimated_tokens: usize,
    pub max_llm_call_utilization: Option<f64>,
    pub max_pressure_band: String,
    pub pressure_band_counts: BTreeMap<String, usize>,
    pub context_delta_chars_total: isize,
    pub appended_message_count: usize,
    pub appended_chars_by_component: BTreeMap<String, usize>,
    pub cumulative_tool_result_estimated_tokens: usize,
    pub largest_tool_result_estimated_tokens: usize,
    pub largest_tool_result_kind: Option<String>,
    pub tool_result_estimated_tokens_by_kind: BTreeMap<String, usize>,
    pub stream_progress_events: usize,
    pub stream_metrics_events: usize,
    pub progress_status_events: usize,
    pub progress_state_counts: BTreeMap<String, usize>,
    pub runner_activity_evidence_events: usize,
    /// Reasoning-only calls interrupted at their protective cap and handed
    /// off to a subsequent action-only turn.
    pub thinking_only_action_transitions: usize,
    pub gpu_utilization_sample_events: usize,
    pub max_gpu_utilization_percent: Option<f64>,
    pub observed_output_tokens: usize,
    pub max_observed_tokens_per_second: Option<f64>,
    pub failed_tool_events: usize,
    pub validation_commands: Vec<ValidationCommandSummary>,
    pub declared_probe_phase_counts: BTreeMap<String, usize>,
    pub declared_probe_phase_events: Vec<Value>,
    pub declared_probe_phase_invalid_count: usize,
    pub final_summary_preview: Option<String>,
    pub outcome: RunOutcome,

    // Slice 1 canonical measurements. Each `Milestone` records the first
    // occurrence of a named canonical event; `None` means the trace carries
    // no evidence for that measurement (legacy trace, or the milestone never
    // happened), not that it definitely did not occur.
    pub first_tool_call: Option<Milestone>,
    pub first_productive_action: Option<Milestone>,
    pub first_source_mutation: Option<Milestone>,
    pub validation_probe_reached: Option<Milestone>,
    pub validation_probe_passed: Option<Milestone>,
    pub hard_stop: Option<HardStop>,
    pub environment_stop: Option<EnvironmentStop>,
    pub manual_stop: Option<ManualStop>,

    /// Whether the harness itself reached a terminal state, and which kind.
    /// Separate from [`Self::independent_validation`]: a run can be
    /// [`HarnessCompletion::Finished`] while independent validation is still
    /// [`IndependentValidation::Unknown`] — `DONE` is not a pass.
    pub harness_completion: HarnessCompletion,
    /// External evidence of whether the produced artifact actually passed
    /// its independent validation. Remains [`IndependentValidation::Unknown`]
    /// unless an explicit event
    /// ([`crate::runtime_events::AGENT_INDEPENDENT_VALIDATION_OBSERVED`]) or
    /// an explicit matrix result record supplies it.
    pub independent_validation: IndependentValidation,
    /// Whether the validation environment itself (as opposed to the
    /// harness or the generated artifact) was valid.
    pub environment_validity: EnvironmentValidity,

    // Slice 2 typed run contract (GENERALIZATION_PLAN.md). `None` for
    // traces recorded before contract resolution was introduced; the
    // runtime always emits both events together, so all three fields are
    // populated or all three are `None`.
    /// `resolved_contract.adapter_kind`, duplicated here as a plain string
    /// for convenient filtering without deserializing the full contract.
    pub contract_adapter_kind: Option<String>,
    /// Number of times adapter-owned probes were rendered into initial worker
    /// context. Current runs emit at most one delivery event.
    pub contract_probe_delivery_count: usize,
    pub delivered_contract_probe_ids: Vec<String>,
    pub delivered_contract_command_probe_ids: Vec<String>,
    pub delivered_contract_assertion_probe_ids: Vec<String>,
    pub contract_probe_worker_message_chars: Option<usize>,
    /// The full resolved contract from [`crate::runtime_events::AGENT_CONTRACT_RESOLVED`].
    pub resolved_contract: Option<crate::contract::ResolvedRunContract>,
    /// What was supplied to resolution, from
    /// [`crate::runtime_events::AGENT_CONTRACT_SUPPLIED`].
    pub supplied_contract: Option<crate::contract::SuppliedContract>,
}

/// The first observed occurrence of a canonical measurement: which event
/// kind supplied the evidence, and an optional human-readable detail.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Milestone {
    pub evidence_event: String,
    pub detail: Option<String>,
}

/// Why a run escalated to a hard stop. Each variant corresponds to exactly
/// one runtime `*_hard_failed` event kind; see
/// [`crate::runtime_events`] for the full mapping.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HardStopReason {
    ActionBoundary,
    HiddenOnlyNoAction,
    ValidationRepair,
    ValidationRepairDepth,
    EmptyResponse,
    InspectionLoop,
    ThinkingOnlyStream,
    NoContentStream,
}

impl HardStopReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            HardStopReason::ActionBoundary => "action_boundary",
            HardStopReason::HiddenOnlyNoAction => "hidden_only_no_action",
            HardStopReason::ValidationRepair => "validation_repair",
            HardStopReason::ValidationRepairDepth => "validation_repair_depth",
            HardStopReason::EmptyResponse => "empty_response",
            HardStopReason::InspectionLoop => "inspection_loop",
            HardStopReason::ThinkingOnlyStream => "thinking_only_stream",
            HardStopReason::NoContentStream => "no_content_stream",
        }
    }
}

/// A hard-stop escalation observed in the trace.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct HardStop {
    pub reason: HardStopReason,
    pub evidence_event: String,
}

/// A validation probe that could not execute in its environment at all
/// (POSIX exit code 127, "command not found"), rather than executing and
/// failing on its own merits.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct EnvironmentStop {
    pub command: String,
    pub status: i64,
    pub evidence_event: String,
}

/// An explicit, operator-initiated stop. See
/// [`crate::runtime_events::AGENT_RUN_MANUAL_STOP`] — documented and
/// additive only; the runtime does not currently emit this event.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ManualStop {
    pub reason: Option<String>,
    pub evidence_event: String,
}

/// Whether the harness itself reached a terminal state, and which kind.
/// This is strictly about the harness's own control flow — it says nothing
/// about whether the produced artifact was independently validated; see
/// [`IndependentValidation`] for that separate fact.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HarnessCompletion {
    /// `run.finished` was observed and no hard-stop or manual stop preceded it.
    Finished,
    /// A hard-stop escalation (`*_hard_failed`) terminated the run.
    HardStopped,
    /// An explicit manual stop terminated the run.
    ManuallyStopped,
    /// `run.failed` was observed.
    Failed,
    /// The trace ended without any terminal event.
    #[default]
    Unfinished,
}

/// Independent (external) evidence of whether the produced artifact passed
/// its validation. This is deliberately never inferred from harness
/// completion: `run.finished`/`DONE` means the harness stopped cleanly, not
/// that anything was independently confirmed correct. It becomes known only
/// from an explicit event
/// ([`crate::runtime_events::AGENT_INDEPENDENT_VALIDATION_OBSERVED`]) or an
/// explicit matrix result record.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum IndependentValidation {
    Passed,
    Failed,
    #[default]
    Unknown,
}

/// Whether the validation environment itself (as opposed to the harness or
/// the generated artifact) was valid — a `command not found` probe failure
/// indicates the environment, not the artifact, was untrustworthy.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EnvironmentValidity {
    Valid,
    Invalid,
    /// The environment was initially invalid but a corrected revalidation
    /// later confirmed the artifact (for example, a Homebrew Ruby
    /// interpreter conflict resolved by an explicit system-Ruby rerun).
    Corrected,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ValidationCommandSummary {
    pub command: String,
    pub status: Option<i64>,
    pub success: Option<bool>,
    pub repair_required: bool,
}

/// A single canonical classification of how a run ended, derived
/// deterministically from events and metrics the runtime already emits.
///
/// This is the Slice 0 exit-condition field: it lets the five representative
/// traces (pass, validation-repair-then-pass, action-boundary stop,
/// hidden-only/no-action stop, environment-invalid validation) be
/// reproduced from canonical analyzer output alone, without reading
/// narrative notes or invoking matrix-specific classification code.
///
/// Variants are checked in the order they are declared below; the first
/// matching rule wins. See `classify_outcome` for the precedence.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunOutcome {
    /// The run's own trace parsing/execution failed (`run.failed`).
    Failed,
    /// Escalated after repeated hidden-reasoning turns at an action
    /// boundary produced no source mutation or validation probe
    /// (`agent.action_boundary.hard_failed`).
    ActionBoundaryStop,
    /// Escalated after repeated turns produced only hidden reasoning with no
    /// visible action at all (`agent.turn.hidden_only_no_action_hard_failed`).
    HiddenOnlyNoActionStop,
    /// A validation probe could not execute in its environment at all,
    /// rather than executing and failing. Detected via the POSIX shell
    /// convention that exit code 127 means "command not found" — a general,
    /// non-matrix-specific signal that the validation environment itself
    /// (not the harness or the generated code) was invalid.
    EnvironmentInvalidValidation,
    /// The run finished, at least one validation probe required repair, and
    /// a later probe then succeeded.
    ValidationRepairPass,
    /// The run finished and at least one validation probe succeeded.
    Pass,
    /// The run finished but no validation probe is recorded as having
    /// succeeded.
    Finished,
    /// A general harness hard stop not represented by a more specific outcome
    /// variant terminated the run.
    HardStopped,
    /// The trace ended without a terminal `run.finished`/`run.failed` event.
    Unfinished,
    /// No classifiable status could be determined.
    #[default]
    Unknown,
}

/// Read and analyze one trace file.
///
/// ```no_run
/// let analysis = adaptive_agent_harness::trace_analysis::analyze_trace("traces/run.jsonl")?;
/// println!("{}", analysis.status);
/// # Ok::<(), anyhow::Error>(())
/// ```
pub fn analyze_trace(path: impl AsRef<Path>) -> Result<TraceAnalysis> {
    analyze_trace_in(RunIo::real().files(), path.as_ref())
}

pub(crate) fn analyze_trace_in(files: &dyn ProjectFiles, path: &Path) -> Result<TraceAnalysis> {
    let content = files
        .read_to_string(path)
        .with_context(|| format!("reading {}", path.display()))?;
    analyze_trace_text(path, &content)
}

/// Analyze a trace file's text; `path` names it in the result and messages.
pub(crate) fn analyze_trace_text(path: &Path, content: &str) -> Result<TraceAnalysis> {
    let mut scan = TraceScan::new(path);
    for (line_number, line) in content.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let record: Value = serde_json::from_str(line)
            .with_context(|| format!("parsing {} line {}", path.display(), line_number + 1))?;
        scan.observe(&record);
    }
    Ok(scan.finish())
}

/// An analysis in progress, built from a trace's records in order.
struct TraceScan {
    analysis: TraceAnalysis,
    first_timestamp: Option<Timestamp>,
    last_timestamp: Option<Timestamp>,
    // Seen at any point in the trace, where `analysis.hard_stop` is only the
    // first hard stop.
    saw_action_boundary_hard_failed: bool,
    saw_hidden_only_no_action_hard_failed: bool,
}

impl TraceScan {
    fn new(path: &Path) -> Self {
        Self {
            analysis: TraceAnalysis {
                trace_file: path.to_path_buf(),
                status: "unknown".to_string(),
                max_pressure_band: "unknown".to_string(),
                ..Default::default()
            },
            first_timestamp: None,
            last_timestamp: None,
            saw_action_boundary_hard_failed: false,
            saw_hidden_only_no_action_hard_failed: false,
        }
    }

    fn observe(&mut self, record: &Value) {
        let kind = record["kind"].as_str().unwrap_or_default();
        let payload = &record["payload"];
        if let Some(timestamp) = record["timestamp"].as_str().and_then(parse_timestamp) {
            self.first_timestamp.get_or_insert(timestamp);
            self.last_timestamp = Some(timestamp);
        }
        if kind.starts_with(events::TOOL_CALL_KIND_PREFIX) && kind != events::TOOL_PAYLOAD_MEASURED
        {
            self.analysis
                .first_tool_call
                .get_or_insert_with(|| Milestone {
                    evidence_event: kind.to_string(),
                    detail: value_string(payload, "path")
                        .or_else(|| value_string(payload, "command")),
                });
        }
        if let Some(reason) = hard_stop_reason(kind) {
            self.note_hard_stop(reason, kind);
        }
        self.apply_event(kind, payload);
    }

    fn note_hard_stop(&mut self, reason: HardStopReason, kind: &str) {
        match reason {
            HardStopReason::ActionBoundary => self.saw_action_boundary_hard_failed = true,
            HardStopReason::HiddenOnlyNoAction => {
                self.saw_hidden_only_no_action_hard_failed = true;
            }
            _ => {}
        }
        set_hard_stop(&mut self.analysis, reason, kind);
    }

    /// Take in what one kind of event says. Hard stops are already noted.
    fn apply_event(&mut self, kind: &str, payload: &Value) {
        let analysis = &mut self.analysis;
        match kind {
            events::RUN_STARTED => apply_run_started(analysis, payload),
            events::RUN_FINISHED => apply_run_finished(analysis, payload),
            events::RUN_FAILED => analysis.status = "failed".to_string(),
            events::AGENT_RUN_MANUAL_STOP => apply_manual_stop(analysis, kind, payload),
            events::AGENT_INDEPENDENT_VALIDATION_OBSERVED => {
                apply_independent_validation(analysis, payload)
            }
            events::AGENT_CONTRACT_SUPPLIED => {
                analysis.supplied_contract =
                    serde_json::from_value(payload["supplied"].clone()).ok();
            }
            events::AGENT_CONTRACT_RESOLVED => apply_contract_resolved(analysis, payload),
            events::AGENT_CONTRACT_PROBES_DELIVERED => {
                apply_contract_probes_delivered(analysis, payload)
            }
            events::SEMANTIC_ADVISORY_REQUESTED => apply_advisory_requested(analysis, payload),
            events::SEMANTIC_ADVISORY_REJECTED => apply_advisory_rejected(analysis, payload),
            events::SEMANTIC_ADVISORY_COMPLETED => add_advisory_duration(analysis, payload),
            events::SEMANTIC_ADVISORY_FAILED => apply_advisory_failed(analysis, payload),
            events::INITIAL_CONTEXT_CATALOG_RESOLVED => {
                apply_initial_context_catalog(analysis, payload)
            }
            events::INITIAL_CONTEXT_POLICY_EVALUATED => {
                apply_initial_context_policy(analysis, payload)
            }
            events::INITIAL_CONTEXT_POLICY_FAILED => {
                let error = value_string(payload, "error");
                analysis.initial_context_policy_errors.extend(error);
            }
            events::INITIAL_CONTEXT_ASSEMBLED => apply_initial_context_assembled(analysis, payload),
            events::ACCEPTANCE_LEDGER_PLANNED => apply_ledger_planned(analysis, payload),
            events::ACCEPTANCE_LEDGER_DELIVERED => apply_ledger_delivered(analysis, payload),
            events::TOOL_SUBMIT_ACCEPTANCE_EVIDENCE => apply_ledger_evidence(analysis, payload),
            events::ACCEPTANCE_LEDGER_DONE_REJECTED => {
                apply_ledger_done_rejected(analysis, payload)
            }
            events::AGENT_REASONING_CHECKPOINT_CAPTURED => {
                apply_reasoning_checkpoint_captured(analysis, payload)
            }
            events::AGENT_REASONING_CHECKPOINT_DELIVERED => {
                apply_reasoning_checkpoint_delivered(analysis)
            }
            events::SEMANTIC_CONTEXT_ANALYSIS_STARTED => {
                apply_semantic_context_started(analysis, payload)
            }
            events::SEMANTIC_CONTEXT_ANALYSIS_COMPLETED => {
                analysis.semantic_context_analysis_duration_ms = payload["duration_ms"].as_u64();
            }
            events::SEMANTIC_CONTEXT_ANALYSIS_FAILED => {
                apply_semantic_context_failed(analysis, payload)
            }
            events::SEMANTIC_CONTEXT_POLICY_EVALUATED => {
                apply_semantic_context_policy(analysis, payload)
            }
            events::SEMANTIC_CONTEXT_INJECTED => {
                analysis.semantic_context_injected_chars =
                    value_usize(payload, "injected_chars").unwrap_or_default();
            }
            events::AGENT_STAGE_FIRST_SOURCE_MUTATION => {
                apply_first_source_mutation(analysis, kind, payload)
            }
            events::AGENT_STAGE_FIRST_VALIDATION_PROBE => {
                apply_first_validation_probe(analysis, kind, payload)
            }
            events::AGENT_VALIDATION_PROBE_OBSERVED => {
                apply_validation_probe_observed(analysis, kind, payload)
            }
            events::AGENT_VALIDATION_PROBE_PHASE_OBSERVED => apply_probe_phase(analysis, payload),
            events::AGENT_VALIDATION_PROBE_PHASE_INVALID => {
                analysis.declared_probe_phase_invalid_count += 1;
            }
            events::LLM_CONTEXT_ASSEMBLY_LEDGER => apply_context_ledger(analysis, payload),
            events::LLM_CONTEXT_ASSEMBLY_APPENDED => apply_context_append(analysis, payload),
            events::LLM_PROVIDER_REQUEST_ASSEMBLED => analysis.provider_request_snapshot_count += 1,
            events::LLM_STREAM_TOOL_CALLS_COMPLETED => apply_tool_call_batch(analysis, payload),
            events::LLM_RESPONSE_TOOL_CALL_NORMALIZED => {
                apply_normalized_tool_call(analysis, payload)
            }
            events::LLM_THINKING_ONLY_STREAM_ACTION_TRANSITIONED => {
                analysis.thinking_only_action_transitions += 1;
            }
            events::LLM_STREAM_PROGRESS => analysis.stream_progress_events += 1,
            events::LLM_PROGRESS_STATUS => apply_progress_status(analysis, payload),
            events::LLM_STREAM_METRICS => apply_stream_metrics(analysis, payload),
            events::TOOL_PAYLOAD_MEASURED => apply_tool_payload(analysis, payload),
            events::TOOL_WRITE_FILE | events::TOOL_EDIT_FILE | events::TOOL_PATCH_FILE => {
                apply_legacy_mutation(analysis, kind, payload)
            }
            events::TOOL_SHELL_COMMAND => apply_shell_command(analysis, kind, payload),
            // Last, so that the tools handled above are not counted here.
            kind if kind.starts_with(events::TOOL_CALL_KIND_PREFIX)
                && is_failed_tool_payload(payload) =>
            {
                analysis.failed_tool_events += 1;
            }
            _ => {}
        }
    }

    /// Conclude from the whole trace what no single event says.
    fn finish(self) -> TraceAnalysis {
        let mut analysis = self.analysis;
        if analysis.status == "unknown" {
            analysis.status = "unfinished".to_string();
        }
        analysis.runtime_seconds = self
            .first_timestamp
            .zip(self.last_timestamp)
            .map(|(first, last)| last.duration_since(first).as_millis() as f64 / 1000.0);
        analysis.provider_request_trace_complete = analysis.llm_call_count > 0
            && analysis.provider_request_snapshot_count == analysis.llm_call_count;
        analysis.response_tool_call_trace_complete = (analysis.response_tool_call_batch_count > 0
            || analysis.normalized_response_tool_call_count > 0)
            .then_some(
                analysis.reported_response_tool_call_count
                    == analysis.normalized_response_tool_call_count,
            );
        analysis.outcome = classify_outcome(
            &analysis,
            self.saw_action_boundary_hard_failed,
            self.saw_hidden_only_no_action_hard_failed,
        );
        analysis.harness_completion = classify_harness_completion(&analysis);
        analysis
    }
}

/// The reason a hard-stop event gives, or `None` for any other event.
fn hard_stop_reason(kind: &str) -> Option<HardStopReason> {
    match kind {
        events::AGENT_ACTION_BOUNDARY_HARD_FAILED => Some(HardStopReason::ActionBoundary),
        events::AGENT_TURN_HIDDEN_ONLY_NO_ACTION_HARD_FAILED => {
            Some(HardStopReason::HiddenOnlyNoAction)
        }
        events::AGENT_VALIDATION_REPAIR_HARD_FAILED => Some(HardStopReason::ValidationRepair),
        events::AGENT_VALIDATION_REPAIR_DEPTH_HARD_FAILED => {
            Some(HardStopReason::ValidationRepairDepth)
        }
        events::AGENT_TURN_EMPTY_RESPONSE_HARD_FAILED => Some(HardStopReason::EmptyResponse),
        events::AGENT_INSPECTION_LOOP_HARD_FAILED => Some(HardStopReason::InspectionLoop),
        events::LLM_THINKING_ONLY_STREAM_HARD_FAILED => Some(HardStopReason::ThinkingOnlyStream),
        events::LLM_NO_CONTENT_STREAM_HARD_FAILED => Some(HardStopReason::NoContentStream),
        _ => None,
    }
}

/// Record a hard-stop, first occurrence wins.
fn set_hard_stop(analysis: &mut TraceAnalysis, reason: HardStopReason, kind: &str) {
    analysis.hard_stop.get_or_insert(HardStop {
        reason,
        evidence_event: kind.to_string(),
    });
}

/// Record a canonical milestone (source mutation or validation-probe-reach)
/// and, on its first occurrence anywhere, also seed the overall
/// first-productive-action milestone. First occurrence wins for both.
fn note_productive_milestone(
    slot: &mut Option<Milestone>,
    productive_action: &mut Option<Milestone>,
    kind: &str,
    detail: Option<String>,
) {
    if slot.is_some() {
        return;
    }
    let milestone = Milestone {
        evidence_event: kind.to_string(),
        detail,
    };
    productive_action.get_or_insert_with(|| milestone.clone());
    *slot = Some(milestone);
}

/// Legacy adapter: when the canonical `agent.stage.first_source_mutation`
/// event is absent from an older trace, infer first source mutation from the
/// first observed file-mutating tool call instead.
fn apply_legacy_mutation(analysis: &mut TraceAnalysis, kind: &str, payload: &Value) {
    if analysis.first_source_mutation.is_none() {
        note_productive_milestone(
            &mut analysis.first_source_mutation,
            &mut analysis.first_productive_action,
            kind,
            value_string(payload, "path"),
        );
    }
}

/// Finalize [`HarnessCompletion`] from state already collected during the
/// scan: failure and stop signals take precedence over a clean finish.
fn classify_harness_completion(analysis: &TraceAnalysis) -> HarnessCompletion {
    if analysis.status == "failed" {
        HarnessCompletion::Failed
    } else if analysis.manual_stop.is_some() {
        HarnessCompletion::ManuallyStopped
    } else if analysis.hard_stop.is_some() {
        HarnessCompletion::HardStopped
    } else if analysis.status == "finished" {
        HarnessCompletion::Finished
    } else {
        HarnessCompletion::Unfinished
    }
}

/// Deterministically classify how a run ended from already-collected
/// analysis state. See [`RunOutcome`] for the meaning of each variant; rules
/// are checked in the order below and the first match wins.
fn classify_outcome(
    analysis: &TraceAnalysis,
    saw_action_boundary_hard_failed: bool,
    saw_hidden_only_no_action_hard_failed: bool,
) -> RunOutcome {
    if analysis.status == "failed" {
        return RunOutcome::Failed;
    }
    if saw_action_boundary_hard_failed {
        return RunOutcome::ActionBoundaryStop;
    }
    if saw_hidden_only_no_action_hard_failed {
        return RunOutcome::HiddenOnlyNoActionStop;
    }
    let environment_invalid = analysis
        .validation_commands
        .iter()
        .any(|probe| probe.success == Some(false) && probe.status == Some(127));
    if environment_invalid {
        return RunOutcome::EnvironmentInvalidValidation;
    }
    if analysis.hard_stop.is_some() {
        return RunOutcome::HardStopped;
    }
    if analysis.status == "finished" {
        let repair_then_pass = analysis
            .validation_commands
            .iter()
            .position(|probe| probe.repair_required)
            .is_some_and(|repair_index| {
                analysis.validation_commands[repair_index + 1..]
                    .iter()
                    .any(|probe| probe.success == Some(true))
            });
        if repair_then_pass {
            return RunOutcome::ValidationRepairPass;
        }
        let any_pass = analysis
            .validation_commands
            .iter()
            .any(|probe| probe.success == Some(true));
        if any_pass {
            return RunOutcome::Pass;
        }
        return RunOutcome::Finished;
    }
    if analysis.status == "unfinished" {
        return RunOutcome::Unfinished;
    }
    RunOutcome::Unknown
}

fn apply_run_started(analysis: &mut TraceAnalysis, payload: &Value) {
    analysis.harness_source_state =
        serde_json::from_value(payload["harness_source_state"].clone()).ok();
    analysis.model = value_string(payload, "model");
    analysis.goal_file = value_string(payload, "goal_file");
    analysis.tool_root = value_string(payload, "tool_root");
    analysis.context_window_tokens = value_usize(payload, "context_window_tokens");
    analysis.max_model_interactions = value_usize(payload, "max_model_interactions")
        .or_else(|| value_usize(payload, "max_tool_iterations"));
    analysis.assembly_policy = value_string(payload, "assembly_policy");
    analysis.transcript_policy = value_string(payload, "transcript_policy");
    analysis.packet_type = value_string(payload, "packet_type");
    analysis.expected_output_tokens = value_usize(payload, "expected_output_tokens");
    analysis.acceptance_ledger_enabled = payload["acceptance_ledger"].as_bool().unwrap_or(false);
    analysis.reasoning_checkpoint_tokens = value_usize(payload, "reasoning_checkpoint_tokens");
    analysis.reasoning_checkpoint_enabled = analysis
        .reasoning_checkpoint_tokens
        .is_some_and(|tokens| tokens > 0);
}

fn apply_run_finished(analysis: &mut TraceAnalysis, payload: &Value) {
    analysis.status = "finished".to_string();
    analysis.final_summary_preview = value_string(payload, "final_summary")
        .map(|summary| summary.chars().take(240).collect::<String>());
}

fn apply_manual_stop(analysis: &mut TraceAnalysis, kind: &str, payload: &Value) {
    analysis.manual_stop.get_or_insert(ManualStop {
        reason: value_string(payload, "reason"),
        evidence_event: kind.to_string(),
    });
}

fn apply_independent_validation(analysis: &mut TraceAnalysis, payload: &Value) {
    analysis.independent_validation = if payload["passed"].as_bool() == Some(true) {
        IndependentValidation::Passed
    } else {
        IndependentValidation::Failed
    };
}

fn apply_contract_resolved(analysis: &mut TraceAnalysis, payload: &Value) {
    analysis.contract_adapter_kind = value_string(payload, "adapter_kind");
    analysis.resolved_contract = serde_json::from_value(payload["resolved"].clone()).ok();
}

fn apply_contract_probes_delivered(analysis: &mut TraceAnalysis, payload: &Value) {
    analysis.contract_probe_delivery_count += 1;
    analysis.delivered_contract_probe_ids = value_string_array(payload, "probe_ids");
    analysis.delivered_contract_command_probe_ids =
        value_string_array(payload, "command_probe_ids");
    analysis.delivered_contract_assertion_probe_ids =
        value_string_array(payload, "assertion_probe_ids");
    analysis.contract_probe_worker_message_chars = value_usize(payload, "worker_message_chars");
}

/// List the advisory's kind and model, each once.
fn note_advisory_identity(analysis: &mut TraceAnalysis, payload: &Value) {
    if let Some(kind) = value_string(payload, "advisory_kind") {
        push_unique(&mut analysis.semantic_advisory_kinds, kind);
    }
    if let Some(model) = value_string(payload, "model") {
        push_unique(&mut analysis.semantic_advisory_models, model);
    }
}

fn add_advisory_duration(analysis: &mut TraceAnalysis, payload: &Value) {
    analysis.semantic_advisory_duration_ms_total = analysis
        .semantic_advisory_duration_ms_total
        .saturating_add(payload["duration_ms"].as_u64().unwrap_or_default());
}

fn apply_advisory_requested(analysis: &mut TraceAnalysis, payload: &Value) {
    analysis.semantic_advisory_call_count += 1;
    note_advisory_identity(analysis, payload);
}

fn apply_advisory_rejected(analysis: &mut TraceAnalysis, payload: &Value) {
    analysis.semantic_advisory_rejection_count += 1;
    note_advisory_identity(analysis, payload);
    analysis
        .semantic_advisory_errors
        .extend(value_string(payload, "error"));
}

fn apply_advisory_failed(analysis: &mut TraceAnalysis, payload: &Value) {
    add_advisory_duration(analysis, payload);
    analysis
        .semantic_advisory_errors
        .extend(value_string(payload, "error"));
}

fn apply_initial_context_catalog(analysis: &mut TraceAnalysis, payload: &Value) {
    analysis.initial_context_catalog_enabled = true;
    analysis.initial_context_required_ids = value_string_array(payload, "required_ids");
    analysis.initial_context_excluded_ids = value_string_array(payload, "excluded_ids");
}

fn apply_initial_context_policy(analysis: &mut TraceAnalysis, payload: &Value) {
    analysis.initial_context_policy_accepted = payload["accepted"].as_bool();
    analysis.initial_context_required_ids = value_string_array(payload, "required_ids");
    analysis.initial_context_advisory_selected_ids =
        value_string_array(payload, "advisory_selected_ids");
    analysis.initial_context_excluded_ids = value_string_array(payload, "excluded_ids");
    analysis.initial_context_guidance_chars =
        value_usize(payload, "total_guidance_chars").unwrap_or_default();
    analysis.initial_context_policy_violations = value_array(payload, "violations");
}

fn apply_initial_context_assembled(analysis: &mut TraceAnalysis, payload: &Value) {
    analysis.initial_context_catalog_enabled =
        payload["catalog_enabled"].as_bool().unwrap_or_default();
    analysis.initial_context_required_ids = value_string_array(payload, "required_ids");
    analysis.initial_context_advisory_selected_ids =
        value_string_array(payload, "advisory_selected_ids");
    analysis.initial_context_excluded_ids = value_string_array(payload, "excluded_ids");
    analysis.initial_context_guidance_chars =
        value_usize(payload, "guidance_chars").unwrap_or_default();
    analysis.initial_context_worker_message_chars =
        value_usize(payload, "worker_message_chars").unwrap_or_default();
    analysis.initial_context_components = value_array(payload, "components");
}

fn apply_ledger_planned(analysis: &mut TraceAnalysis, payload: &Value) {
    analysis.acceptance_ledger_enabled = true;
    analysis.acceptance_ledger_entry_count =
        value_usize(payload, "entry_count").unwrap_or_default();
}

fn apply_ledger_delivered(analysis: &mut TraceAnalysis, payload: &Value) {
    analysis.acceptance_ledger_enabled = true;
    analysis.acceptance_ledger_delivered_ids = value_string_array(payload, "entry_ids");
    analysis.acceptance_ledger_entry_count = value_usize(payload, "entry_count")
        .unwrap_or(analysis.acceptance_ledger_delivered_ids.len());
}

fn apply_ledger_evidence(analysis: &mut TraceAnalysis, payload: &Value) {
    analysis.acceptance_ledger_enabled = true;
    analysis.acceptance_ledger_evidence_submission_count += 1;
    for id in value_string_array(payload, "accepted_ids") {
        push_unique(&mut analysis.acceptance_ledger_covered_ids, id);
    }
    note_ledger_progress(analysis, payload);
}

fn apply_ledger_done_rejected(analysis: &mut TraceAnalysis, payload: &Value) {
    analysis.acceptance_ledger_enabled = true;
    analysis.acceptance_ledger_done_rejection_count += 1;
    note_ledger_progress(analysis, &payload["ledger"]);
}

/// Keep the latest account of what the acceptance ledger still lacks.
fn note_ledger_progress(analysis: &mut TraceAnalysis, ledger: &Value) {
    analysis.acceptance_ledger_latest_incomplete_ids = value_string_array(ledger, "incomplete_ids");
    analysis.acceptance_ledger_latest_mutation_epoch = value_usize(ledger, "mutation_epoch");
}

fn apply_reasoning_checkpoint_captured(analysis: &mut TraceAnalysis, payload: &Value) {
    analysis.reasoning_checkpoint_enabled = true;
    analysis.reasoning_checkpoint_capture_count += 1;
    analysis.reasoning_checkpoint_max_retained_chars = analysis
        .reasoning_checkpoint_max_retained_chars
        .max(value_usize(payload, "retained_chars").unwrap_or_default());
    analysis.reasoning_checkpoint_max_retained_estimated_tokens = analysis
        .reasoning_checkpoint_max_retained_estimated_tokens
        .max(value_usize(payload, "retained_estimated_tokens").unwrap_or_default());
    analysis.reasoning_checkpoint_total_omitted_prefix_chars = analysis
        .reasoning_checkpoint_total_omitted_prefix_chars
        .saturating_add(value_usize(payload, "omitted_prefix_chars").unwrap_or_default());
    analysis.reasoning_checkpoint_last_sha256 = value_string(payload, "retained_sha256");
}

fn apply_reasoning_checkpoint_delivered(analysis: &mut TraceAnalysis) {
    analysis.reasoning_checkpoint_enabled = true;
    analysis.reasoning_checkpoint_delivery_count += 1;
}

fn apply_semantic_context_started(analysis: &mut TraceAnalysis, payload: &Value) {
    analysis.semantic_context_enabled = true;
    analysis.semantic_context_analyzer_model = value_string(payload, "analyzer_model");
    analysis.semantic_context_candidate_count =
        value_usize(payload, "candidate_count").unwrap_or_default();
}

fn apply_semantic_context_failed(analysis: &mut TraceAnalysis, payload: &Value) {
    analysis.semantic_context_analysis_duration_ms = payload["duration_ms"].as_u64();
    analysis.semantic_context_analysis_error = value_string(payload, "error");
}

fn apply_semantic_context_policy(analysis: &mut TraceAnalysis, payload: &Value) {
    analysis.semantic_context_policy_accepted = payload["accepted"].as_bool();
    analysis.semantic_context_selected_ids = value_string_array(payload, "selected_ids");
    analysis.semantic_context_injected_chars =
        value_usize(payload, "injected_chars").unwrap_or_default();
    analysis.semantic_context_policy_violations = value_array(payload, "violations");
}

fn apply_first_source_mutation(analysis: &mut TraceAnalysis, kind: &str, payload: &Value) {
    note_productive_milestone(
        &mut analysis.first_source_mutation,
        &mut analysis.first_productive_action,
        kind,
        value_string(payload, "action"),
    );
}

fn apply_first_validation_probe(analysis: &mut TraceAnalysis, kind: &str, payload: &Value) {
    note_productive_milestone(
        &mut analysis.validation_probe_reached,
        &mut analysis.first_productive_action,
        kind,
        value_string(payload, "command"),
    );
}

fn apply_validation_probe_observed(analysis: &mut TraceAnalysis, kind: &str, payload: &Value) {
    if payload["success"].as_bool() == Some(true) {
        analysis.validation_probe_passed.get_or_insert(Milestone {
            evidence_event: kind.to_string(),
            detail: value_string(payload, "command"),
        });
    }
}

fn apply_probe_phase(analysis: &mut TraceAnalysis, payload: &Value) {
    if let Some(phase) = value_string(payload, "phase") {
        *analysis
            .declared_probe_phase_counts
            .entry(phase)
            .or_default() += 1;
    }
    analysis.declared_probe_phase_events.push(payload.clone());
}

fn apply_tool_call_batch(analysis: &mut TraceAnalysis, payload: &Value) {
    let count = value_usize(payload, "tool_call_count").unwrap_or_default();
    analysis.response_tool_call_batch_count += 1;
    analysis.reported_response_tool_call_count = analysis
        .reported_response_tool_call_count
        .saturating_add(count);
    analysis.max_response_tool_call_batch_size =
        analysis.max_response_tool_call_batch_size.max(count);
}

fn apply_normalized_tool_call(analysis: &mut TraceAnalysis, payload: &Value) {
    analysis.normalized_response_tool_call_count += 1;
    if payload["arguments_complete"].as_bool() == Some(false) {
        analysis.truncated_response_tool_call_argument_count += 1;
    }
}

fn apply_context_ledger(analysis: &mut TraceAnalysis, payload: &Value) {
    analysis.llm_call_count += 1;
    if let Some(tokens) = value_usize(payload, "estimated_tokens") {
        analysis.max_llm_call_estimated_tokens = analysis.max_llm_call_estimated_tokens.max(tokens);
    }
    if let Some(utilization) = payload["utilization"].as_f64() {
        analysis.max_llm_call_utilization = Some(
            analysis
                .max_llm_call_utilization
                .unwrap_or(0.0)
                .max(utilization),
        );
    }
    if let Some(band) = payload["pressure_band"].as_str() {
        *analysis
            .pressure_band_counts
            .entry(band.to_string())
            .or_insert(0) += 1;
        if pressure_rank(band) > pressure_rank(&analysis.max_pressure_band) {
            analysis.max_pressure_band = band.to_string();
        }
    }
    if let Some(delta) = payload["delta_chars_from_previous_call"].as_i64() {
        analysis.context_delta_chars_total += delta as isize;
    }
    if analysis.assembly_policy.is_none() {
        analysis.assembly_policy = value_string(payload, "assembly_policy");
    }
    if analysis.transcript_policy.is_none() {
        analysis.transcript_policy = value_string(payload, "transcript_policy");
    }
}

fn apply_context_append(analysis: &mut TraceAnalysis, payload: &Value) {
    analysis.appended_message_count += 1;
    let component = payload["component"].as_str().unwrap_or("unknown");
    let chars = value_usize(payload, "message_chars")
        .or_else(|| value_usize(payload, "content_chars"))
        .unwrap_or_default();
    *analysis
        .appended_chars_by_component
        .entry(component.to_string())
        .or_insert(0) += chars;
}

fn apply_tool_payload(analysis: &mut TraceAnalysis, payload: &Value) {
    if let Some(tokens) = value_usize(payload, "total_tool_result_estimated_tokens") {
        analysis.cumulative_tool_result_estimated_tokens =
            analysis.cumulative_tool_result_estimated_tokens.max(tokens);
    }
    if let Some(tokens) = value_usize(payload, "max_tool_result_estimated_tokens") {
        analysis.largest_tool_result_estimated_tokens =
            analysis.largest_tool_result_estimated_tokens.max(tokens);
    }
    if let Some(kind) = value_string(payload, "max_tool_result_kind") {
        analysis.largest_tool_result_kind = Some(kind);
    }
    if let Some(kind) = value_string(payload, "kind") {
        *analysis
            .tool_result_estimated_tokens_by_kind
            .entry(kind)
            .or_insert(0) += value_usize(payload, "result_estimated_tokens").unwrap_or_default();
    }
}

fn apply_progress_status(analysis: &mut TraceAnalysis, payload: &Value) {
    analysis.progress_status_events += 1;
    if let Some(state) = value_string(payload, "progress_state") {
        *analysis.progress_state_counts.entry(state).or_insert(0) += 1;
    }
    if payload["runner_activity_evidence"].as_bool() == Some(true) {
        analysis.runner_activity_evidence_events += 1;
    }
    if let Some(utilization) = payload["runner_activity"]["gpu_utilization_percent"].as_f64() {
        analysis.gpu_utilization_sample_events += 1;
        analysis.max_gpu_utilization_percent = Some(
            analysis
                .max_gpu_utilization_percent
                .unwrap_or(0.0)
                .max(utilization),
        );
    }
}

fn apply_stream_metrics(analysis: &mut TraceAnalysis, payload: &Value) {
    analysis.stream_metrics_events += 1;
    analysis.observed_output_tokens += value_usize(payload, "eval_count").unwrap_or_default();
    if let Some(tokens_per_second) = payload["tokens_per_second"].as_f64() {
        analysis.max_observed_tokens_per_second = Some(
            analysis
                .max_observed_tokens_per_second
                .unwrap_or(0.0)
                .max(tokens_per_second),
        );
    }
    if analysis.packet_type.is_none() {
        analysis.packet_type = value_string(payload, "packet_type");
    }
    if analysis.expected_output_tokens.is_none() {
        analysis.expected_output_tokens = value_usize(payload, "expected_output_tokens");
    }
}

fn apply_shell_command(analysis: &mut TraceAnalysis, kind: &str, payload: &Value) {
    if payload["validation_probe"].as_bool().unwrap_or(false) {
        let command = payload["command"].as_str().unwrap_or_default().to_string();
        let status = payload["status"].as_i64();
        let success = payload["success"].as_bool();
        analysis.validation_commands.push(ValidationCommandSummary {
            command: command.clone(),
            status,
            success,
            repair_required: !payload["repair_required"].is_null(),
        });

        // Legacy adapter: older traces may lack
        // `agent.stage.first_validation_probe` / `agent.validation_probe.observed`.
        // Infer the same milestones from the raw shell-command payload.
        note_productive_milestone(
            &mut analysis.validation_probe_reached,
            &mut analysis.first_productive_action,
            kind,
            Some(command.clone()),
        );
        if success == Some(true) {
            analysis.validation_probe_passed.get_or_insert(Milestone {
                evidence_event: kind.to_string(),
                detail: Some(command.clone()),
            });
        }

        // POSIX convention: exit 127 means "command not found" — the
        // validation environment itself was invalid, not the harness or the
        // generated artifact.
        if success == Some(false) && status == Some(127) {
            analysis.environment_stop.get_or_insert(EnvironmentStop {
                command,
                status: 127,
                evidence_event: kind.to_string(),
            });
            analysis.environment_validity = EnvironmentValidity::Invalid;
        }
    }
    if is_failed_tool_payload(payload) {
        analysis.failed_tool_events += 1;
    }
}

fn is_failed_tool_payload(payload: &Value) -> bool {
    payload.get("error").is_some() || payload["success"].as_bool() == Some(false)
}

fn value_string(payload: &Value, key: &str) -> Option<String> {
    payload[key].as_str().map(ToString::to_string)
}

fn value_string_array(payload: &Value, key: &str) -> Vec<String> {
    payload[key]
        .as_array()
        .map(|values| {
            values
                .iter()
                .filter_map(|value| value.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn value_usize(payload: &Value, key: &str) -> Option<usize> {
    payload[key]
        .as_u64()
        .and_then(|value| usize::try_from(value).ok())
}

fn value_array(payload: &Value, key: &str) -> Vec<Value> {
    payload[key].as_array().cloned().unwrap_or_default()
}

fn push_unique(items: &mut Vec<String>, item: String) {
    if !items.contains(&item) {
        items.push(item);
    }
}

fn parse_timestamp(value: &str) -> Option<Timestamp> {
    value.parse().ok()
}

fn pressure_rank(band: &str) -> u8 {
    match band {
        "green" => 1,
        "yellow" => 2,
        "orange" => 3,
        "red" => 4,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A committed trace, read when the tests are compiled.
    macro_rules! fixture {
        ($name:literal) => {
            include_str!(concat!("../fixtures/traces/", $name))
        };
    }

    fn analyze(trace: &str) -> TraceAnalysis {
        analyze_trace_text(Path::new("run-test.jsonl"), trace).unwrap()
    }

    #[test]
    fn a_stored_trace_is_analyzed_as_its_text_and_a_missing_one_is_named() {
        let project = crate::project_io::memory::MemoryProject::new();
        let path = project.path().join("run.jsonl");
        let trace = concat!(
            r#"{"timestamp":"2026-06-11T00:00:00Z","kind":"run.started","payload":{"model":"qwen"}}"#,
            "\n",
            r#"{"timestamp":"2026-06-11T00:00:09Z","kind":"run.finished","payload":{}}"#,
            "\n"
        );
        project.write(&path, trace).unwrap();

        let stored = analyze_trace_in(&project, &path).unwrap();
        assert_eq!(stored.model.as_deref(), Some("qwen"));
        assert_eq!(
            serde_json::to_value(stored).unwrap(),
            serde_json::to_value(analyze_trace_text(&path, trace).unwrap()).unwrap()
        );

        let missing = project.path().join("missing.jsonl");
        let error = analyze_trace_in(&project, &missing).unwrap_err();
        assert_eq!(error.to_string(), format!("reading {}", missing.display()));
    }

    #[test]
    fn analyzes_context_assembly_trace_events() {
        let trace = r#"{"timestamp":"2026-06-11T00:00:00Z","kind":"run.started","payload":{"model":"qwen","goal_file":"/tmp/task.md","max_tool_iterations":50,"context_window_tokens":1000,"packet_type":"narrow-patch","expected_output_tokens":2048,"assembly_policy":"append_summarized_tool_transcript"}}
{"timestamp":"2026-06-11T00:00:01Z","kind":"llm.context_assembly.ledger","payload":{"estimated_tokens":100,"utilization":0.10,"pressure_band":"green","delta_chars_from_previous_call":null,"assembly_policy":"append_summarized_tool_transcript"}}
{"timestamp":"2026-06-11T00:00:01Z","kind":"llm.provider_request.assembled","payload":{"schema_version":"provider_request.v1","turn":1,"llm_call_depth":0,"messages":[]}}
{"timestamp":"2026-06-11T00:00:02Z","kind":"llm.context_assembly.appended","payload":{"component":"tool_result","message_chars":400}}
{"timestamp":"2026-06-11T00:00:03Z","kind":"tool.payload.measured","payload":{"kind":"tool.read_file","result_estimated_tokens":100,"total_tool_result_estimated_tokens":100,"max_tool_result_estimated_tokens":100,"max_tool_result_kind":"tool.read_file"}}
{"timestamp":"2026-06-11T00:00:04Z","kind":"llm.context_assembly.ledger","payload":{"estimated_tokens":250,"utilization":0.25,"pressure_band":"orange","delta_chars_from_previous_call":600,"assembly_policy":"append_summarized_tool_transcript"}}
{"timestamp":"2026-06-11T00:00:04Z","kind":"llm.provider_request.assembled","payload":{"schema_version":"provider_request.v1","turn":1,"llm_call_depth":1,"messages":[]}}
{"timestamp":"2026-06-11T00:00:04Z","kind":"llm.stream.progress","payload":{"frame_index":1}}
{"timestamp":"2026-06-11T00:00:04Z","kind":"llm.progress.status","payload":{"progress_state":"ProgressUnknown","runner_activity_evidence":true,"runner_activity":{"gpu_utilization_percent":38.5}}}
{"timestamp":"2026-06-11T00:00:04Z","kind":"llm.stream.metrics","payload":{"eval_count":200,"tokens_per_second":4.5,"packet_type":"narrow-patch","expected_output_tokens":2048}}
{"timestamp":"2026-06-11T00:00:05Z","kind":"tool.shell_command","payload":{"command":"cargo test","validation_probe":true,"status":101,"success":false,"repair_required":{"active":true}}}
{"timestamp":"2026-06-11T00:00:06Z","kind":"run.finished","payload":{"final_summary":"DONE"}}
"#;

        let analysis = analyze(trace);

        assert_eq!(analysis.status, "finished");
        assert_eq!(analysis.model.as_deref(), Some("qwen"));
        assert_eq!(analysis.llm_call_count, 2);
        assert_eq!(analysis.provider_request_snapshot_count, 2);
        assert!(analysis.provider_request_trace_complete);
        assert_eq!(analysis.max_llm_call_estimated_tokens, 250);
        assert_eq!(analysis.max_pressure_band, "orange");
        assert_eq!(analysis.appended_message_count, 1);
        assert_eq!(analysis.cumulative_tool_result_estimated_tokens, 100);
        assert_eq!(analysis.packet_type.as_deref(), Some("narrow-patch"));
        assert_eq!(analysis.expected_output_tokens, Some(2048));
        assert_eq!(analysis.stream_progress_events, 1);
        assert_eq!(analysis.progress_status_events, 1);
        assert_eq!(
            analysis.progress_state_counts.get("ProgressUnknown"),
            Some(&1)
        );
        assert_eq!(analysis.runner_activity_evidence_events, 1);
        assert_eq!(analysis.gpu_utilization_sample_events, 1);
        assert_eq!(analysis.max_gpu_utilization_percent, Some(38.5));
        assert_eq!(analysis.stream_metrics_events, 1);
        assert_eq!(analysis.observed_output_tokens, 200);
        assert_eq!(analysis.max_observed_tokens_per_second, Some(4.5));
        assert_eq!(analysis.validation_commands.len(), 1);
        assert!(analysis.validation_commands[0].repair_required);
        assert_eq!(analysis.runtime_seconds, Some(6.0));
        assert_eq!(analysis.outcome, RunOutcome::Finished);
        assert!(analysis.harness_source_state.is_none());
    }

    #[test]
    fn analyzes_normalized_response_tool_call_coverage_and_batch_size() {
        let trace = r#"{"timestamp":"2026-08-21T00:00:00Z","kind":"run.started","payload":{"model":"worker"}}
{"timestamp":"2026-08-21T00:00:01Z","kind":"llm.stream.tool_calls_completed","payload":{"tool_call_count":3}}
{"timestamp":"2026-08-21T00:00:01Z","kind":"llm.response.tool_call.normalized","payload":{"response_index":0,"arguments_complete":true}}
{"timestamp":"2026-08-21T00:00:01Z","kind":"llm.response.tool_call.normalized","payload":{"response_index":1,"arguments_complete":false}}
{"timestamp":"2026-08-21T00:00:01Z","kind":"llm.response.tool_call.normalized","payload":{"response_index":2,"arguments_complete":true}}
{"timestamp":"2026-08-21T00:00:02Z","kind":"run.finished","payload":{"final_summary":"DONE"}}
"#;

        let analysis = analyze(trace);

        assert_eq!(analysis.response_tool_call_batch_count, 1);
        assert_eq!(analysis.reported_response_tool_call_count, 3);
        assert_eq!(analysis.normalized_response_tool_call_count, 3);
        assert_eq!(analysis.max_response_tool_call_batch_size, 3);
        assert_eq!(analysis.truncated_response_tool_call_argument_count, 1);
        assert_eq!(analysis.response_tool_call_trace_complete, Some(true));
    }

    #[test]
    fn analyzes_semantic_context_selection_metrics() {
        let trace = r#"{"timestamp":"2026-08-06T00:00:00Z","kind":"run.started","payload":{"model":"worker"}}
{"timestamp":"2026-08-06T00:00:01Z","kind":"semantic_context.analysis.started","payload":{"analyzer_model":"curator","candidate_count":3}}
{"timestamp":"2026-08-06T00:00:02Z","kind":"semantic_context.analysis.completed","payload":{"duration_ms":875}}
{"timestamp":"2026-08-06T00:00:02Z","kind":"semantic_context.policy.evaluated","payload":{"accepted":true,"selected_ids":["format","api"],"injected_chars":640,"violations":[]}}
{"timestamp":"2026-08-06T00:00:02Z","kind":"semantic_context.injected","payload":{"selected_ids":["format","api"],"injected_chars":680}}
{"timestamp":"2026-08-06T00:00:03Z","kind":"run.finished","payload":{"final_summary":"DONE"}}
"#;

        let analysis = analyze(trace);

        assert!(analysis.semantic_context_enabled);
        assert_eq!(
            analysis.semantic_context_analyzer_model.as_deref(),
            Some("curator")
        );
        assert_eq!(analysis.semantic_context_candidate_count, 3);
        assert_eq!(analysis.semantic_context_analysis_duration_ms, Some(875));
        assert_eq!(analysis.semantic_context_policy_accepted, Some(true));
        assert_eq!(
            analysis.semantic_context_selected_ids,
            vec!["format", "api"]
        );
        assert_eq!(analysis.semantic_context_injected_chars, 680);
        assert!(analysis.semantic_context_policy_violations.is_empty());
    }

    #[test]
    fn analyzes_native_initial_context_and_semantic_advisory_metrics() {
        let trace = r#"{"timestamp":"2026-08-06T00:00:00Z","kind":"run.started","payload":{"model":"worker"}}
{"timestamp":"2026-08-06T00:00:01Z","kind":"initial_context.catalog.resolved","payload":{"required_ids":["policy"],"selectable_ids":["format"],"excluded_ids":["private"]}}
{"timestamp":"2026-08-06T00:00:01Z","kind":"semantic_advisory.requested","payload":{"advisory_kind":"initial_context_selection","model":"small"}}
{"timestamp":"2026-08-06T00:00:02Z","kind":"semantic_advisory.completed","payload":{"advisory_kind":"initial_context_selection","duration_ms":425}}
{"timestamp":"2026-08-06T00:00:02Z","kind":"initial_context.policy.evaluated","payload":{"accepted":true,"required_ids":["policy"],"advisory_selected_ids":["format"],"excluded_ids":["private"],"total_guidance_chars":420,"violations":[]}}
{"timestamp":"2026-08-06T00:00:02Z","kind":"initial_context.assembled","payload":{"catalog_enabled":true,"required_ids":["policy"],"advisory_selected_ids":["format"],"excluded_ids":["private"],"guidance_chars":420,"worker_message_chars":900,"components":[{"id":"policy"},{"id":"format"}]}}
{"timestamp":"2026-08-06T00:00:03Z","kind":"run.finished","payload":{"final_summary":"DONE"}}
"#;

        let analysis = analyze(trace);

        assert_eq!(analysis.semantic_advisory_call_count, 1);
        assert_eq!(
            analysis.semantic_advisory_kinds,
            vec!["initial_context_selection"]
        );
        assert_eq!(analysis.semantic_advisory_models, vec!["small"]);
        assert_eq!(analysis.semantic_advisory_duration_ms_total, 425);
        assert!(analysis.initial_context_catalog_enabled);
        assert_eq!(analysis.initial_context_required_ids, vec!["policy"]);
        assert_eq!(
            analysis.initial_context_advisory_selected_ids,
            vec!["format"]
        );
        assert_eq!(analysis.initial_context_excluded_ids, vec!["private"]);
        assert_eq!(analysis.initial_context_guidance_chars, 420);
        assert_eq!(analysis.initial_context_worker_message_chars, 900);
        assert_eq!(analysis.initial_context_components.len(), 2);
        assert_eq!(analysis.initial_context_policy_accepted, Some(true));
    }

    #[test]
    fn analyzes_acceptance_ledger_coverage_and_staleness() {
        let trace = r#"{"timestamp":"2026-09-01T00:00:00Z","kind":"run.started","payload":{"model":"worker","acceptance_ledger":true}}
{"timestamp":"2026-09-01T00:00:01Z","kind":"acceptance_ledger.planned","payload":{"entry_count":3,"authority":"coverage_only"}}
{"timestamp":"2026-09-01T00:00:02Z","kind":"acceptance_ledger.delivered","payload":{"entry_count":3,"entry_ids":["req-a","req-b","inter-ab"]}}
{"timestamp":"2026-09-01T00:00:03Z","kind":"tool.submit_acceptance_evidence","payload":{"accepted_ids":["req-a","req-b"],"mutation_epoch":2,"incomplete_ids":["inter-ab"],"coverage_complete":false,"authority":"coverage_only"}}
{"timestamp":"2026-09-01T00:00:04Z","kind":"tool.submit_acceptance_evidence","payload":{"accepted_ids":["inter-ab"],"mutation_epoch":2,"incomplete_ids":[],"coverage_complete":true,"authority":"coverage_only"}}
{"timestamp":"2026-09-01T00:00:05Z","kind":"acceptance_ledger.done_rejected","payload":{"turn":4,"ledger":{"mutation_epoch":3,"incomplete_ids":["req-a","req-b","inter-ab"]},"authority":"coverage_only"}}
{"timestamp":"2026-09-01T00:00:06Z","kind":"run.finished","payload":{"final_summary":"unfinished"}}
"#;

        let analysis = analyze(trace);

        assert!(analysis.acceptance_ledger_enabled);
        assert_eq!(analysis.acceptance_ledger_entry_count, 3);
        assert_eq!(
            analysis.acceptance_ledger_delivered_ids,
            vec!["req-a", "req-b", "inter-ab"]
        );
        assert_eq!(analysis.acceptance_ledger_evidence_submission_count, 2);
        assert_eq!(
            analysis.acceptance_ledger_covered_ids,
            vec!["req-a", "req-b", "inter-ab"]
        );
        assert_eq!(
            analysis.acceptance_ledger_latest_incomplete_ids,
            vec!["req-a", "req-b", "inter-ab"]
        );
        assert_eq!(analysis.acceptance_ledger_done_rejection_count, 1);
        assert_eq!(analysis.acceptance_ledger_latest_mutation_epoch, Some(3));
    }

    #[test]
    fn analyzes_reasoning_checkpoint_continuity_evidence() {
        let trace = r#"{"timestamp":"2026-09-01T00:00:00Z","kind":"run.started","payload":{"model":"worker","reasoning_checkpoint_tokens":8192}}
{"timestamp":"2026-09-01T00:00:01Z","kind":"agent.reasoning_checkpoint.captured","payload":{"retained_chars":32768,"retained_estimated_tokens":8192,"omitted_prefix_chars":5000,"retained_sha256":"abc123"}}
{"timestamp":"2026-09-01T00:00:02Z","kind":"agent.reasoning_checkpoint.delivered","payload":{"retained_chars":32768,"retained_estimated_tokens":8192,"omitted_prefix_chars":5000,"retained_sha256":"abc123"}}
{"timestamp":"2026-09-01T00:00:03Z","kind":"run.finished","payload":{"final_summary":"DONE"}}
"#;

        let analysis = analyze(trace);

        assert_eq!(analysis.reasoning_checkpoint_tokens, Some(8192));
        assert!(analysis.reasoning_checkpoint_enabled);
        assert_eq!(analysis.reasoning_checkpoint_capture_count, 1);
        assert_eq!(analysis.reasoning_checkpoint_delivery_count, 1);
        assert_eq!(analysis.reasoning_checkpoint_max_retained_chars, 32768);
        assert_eq!(
            analysis.reasoning_checkpoint_max_retained_estimated_tokens,
            8192
        );
        assert_eq!(
            analysis.reasoning_checkpoint_total_omitted_prefix_chars,
            5000
        );
        assert_eq!(
            analysis.reasoning_checkpoint_last_sha256.as_deref(),
            Some("abc123")
        );
    }

    #[test]
    fn analyzes_native_contract_probe_delivery() {
        let trace = r#"{"timestamp":"2026-08-07T00:00:00Z","kind":"run.started","payload":{"model":"worker"}}
{"timestamp":"2026-08-07T00:00:01Z","kind":"agent.contract.probes.delivered","payload":{"probe_ids":["boundary","artifact"],"command_probe_ids":["boundary"],"assertion_probe_ids":["artifact"],"worker_message_chars":2400}}
{"timestamp":"2026-08-07T00:00:02Z","kind":"run.finished","payload":{"final_summary":"DONE"}}
"#;

        let analysis = analyze(trace);

        assert_eq!(analysis.contract_probe_delivery_count, 1);
        assert_eq!(
            analysis.delivered_contract_probe_ids,
            vec!["boundary", "artifact"]
        );
        assert_eq!(
            analysis.delivered_contract_command_probe_ids,
            vec!["boundary"]
        );
        assert_eq!(
            analysis.delivered_contract_assertion_probe_ids,
            vec!["artifact"]
        );
        assert_eq!(analysis.contract_probe_worker_message_chars, Some(2400));
    }

    #[test]
    fn analyzes_semantic_advisory_preflight_rejection() {
        let trace = r#"{"timestamp":"2026-08-06T00:00:00Z","kind":"run.started","payload":{"model":"worker"}}
{"timestamp":"2026-08-06T00:00:01Z","kind":"semantic_advisory.rejected","payload":{"advisory_kind":"failure_classification","model":"small","reason":"input_budget_exceeded","error":"request exceeds budget"}}
{"timestamp":"2026-08-06T00:00:01Z","kind":"run.failed","payload":{"stage":"semantic_advisory","error":"request exceeds budget"}}
"#;

        let analysis = analyze(trace);

        assert_eq!(analysis.semantic_advisory_call_count, 0);
        assert_eq!(analysis.semantic_advisory_rejection_count, 1);
        assert_eq!(
            analysis.semantic_advisory_kinds,
            vec!["failure_classification"]
        );
        assert_eq!(analysis.semantic_advisory_models, vec!["small"]);
        assert_eq!(
            analysis.semantic_advisory_errors,
            vec!["request exceeds budget"]
        );
        assert_eq!(analysis.outcome, RunOutcome::Failed);
    }

    #[test]
    fn an_advisory_requested_then_rejected_is_named_once_and_counted_in_each() {
        let analysis = analyze(
            r#"{"kind":"semantic_advisory.requested","payload":{"advisory_kind":"selection","model":"small"}}
{"kind":"semantic_advisory.rejected","payload":{"advisory_kind":"selection","model":"small"}}
"#,
        );

        assert_eq!(analysis.semantic_advisory_kinds, ["selection"]);
        assert_eq!(analysis.semantic_advisory_models, ["small"]);
        assert_eq!(analysis.semantic_advisory_call_count, 1);
        assert_eq!(analysis.semantic_advisory_rejection_count, 1);
    }

    #[test]
    fn a_failed_advisory_adds_its_duration_and_error() {
        let analysis = analyze(
            r#"{"kind":"semantic_advisory.completed","payload":{"duration_ms":100}}
{"kind":"semantic_advisory.failed","payload":{"duration_ms":25,"error":"advisor timed out"}}
"#,
        );

        assert_eq!(analysis.semantic_advisory_duration_ms_total, 125);
        assert_eq!(analysis.semantic_advisory_errors, ["advisor timed out"]);
    }

    #[test]
    fn a_failed_initial_context_policy_records_its_error() {
        let analysis = analyze(
            r#"{"kind":"initial_context.policy.failed","payload":{"error":"too many records"}}"#,
        );

        assert_eq!(analysis.initial_context_policy_errors, ["too many records"]);
    }

    #[test]
    fn a_delivered_ledger_without_a_count_counts_its_ids() {
        let analysis = analyze(
            r#"{"kind":"acceptance_ledger.delivered","payload":{"entry_ids":["req-a","req-b"]}}"#,
        );

        assert!(analysis.acceptance_ledger_enabled);
        assert_eq!(analysis.acceptance_ledger_entry_count, 2);
    }

    #[test]
    fn the_first_hard_stop_is_kept_but_any_action_boundary_stop_sets_the_outcome() {
        let analysis = analyze(
            r#"{"kind":"agent.validation.repair_hard_failed","payload":{}}
{"kind":"agent.action_boundary.hard_failed","payload":{}}
"#,
        );

        assert_eq!(
            analysis.hard_stop.map(|stop| stop.reason),
            Some(HardStopReason::ValidationRepair)
        );
        assert_eq!(analysis.outcome, RunOutcome::ActionBoundaryStop);
    }

    #[test]
    fn tool_events_with_their_own_handling_are_not_counted_as_failed() {
        for (kind, failures) in [
            ("tool.write_file", 0),
            ("tool.submit_acceptance_evidence", 0),
            ("tool.read_file", 1),
        ] {
            let analysis = analyze(&format!(
                r#"{{"kind":"{kind}","payload":{{"error":"refused","success":false}}}}"#
            ));

            assert_eq!(analysis.failed_tool_events, failures, "{kind}");
        }
    }

    #[test]
    fn analyzes_semantic_context_failure_as_failed_run() {
        let trace = r#"{"timestamp":"2026-08-06T00:00:00Z","kind":"run.started","payload":{"model":"worker"}}
{"timestamp":"2026-08-06T00:00:01Z","kind":"semantic_context.analysis.started","payload":{"analyzer_model":"curator","candidate_count":2}}
{"timestamp":"2026-08-06T00:00:02Z","kind":"semantic_context.analysis.failed","payload":{"duration_ms":700,"error":"structured output decode failed"}}
{"timestamp":"2026-08-06T00:00:02Z","kind":"run.failed","payload":{"stage":"semantic_context","error":"structured output decode failed"}}
"#;

        let analysis = analyze(trace);

        assert_eq!(analysis.status, "failed");
        assert_eq!(analysis.outcome, RunOutcome::Failed);
        assert_eq!(analysis.semantic_context_analysis_duration_ms, Some(700));
        assert_eq!(
            analysis.semantic_context_analysis_error.as_deref(),
            Some("structured output decode failed")
        );
    }

    #[test]
    fn classifies_a_passing_run() {
        let analysis = analyze(fixture!("pass.jsonl"));

        assert_eq!(analysis.outcome, RunOutcome::Pass);
        assert_eq!(analysis.status, "finished");
        assert_eq!(analysis.validation_commands.len(), 1);
        assert_eq!(analysis.validation_commands[0].success, Some(true));
    }

    #[test]
    fn classifies_a_repair_then_pass_run() {
        let analysis = analyze(fixture!("validation_repair_pass.jsonl"));

        assert_eq!(analysis.outcome, RunOutcome::ValidationRepairPass);
        assert_eq!(analysis.status, "finished");
        assert_eq!(analysis.validation_commands.len(), 2);
        assert!(analysis.validation_commands[0].repair_required);
        assert_eq!(analysis.validation_commands[1].success, Some(true));
    }

    #[test]
    fn classifies_an_action_boundary_stop() {
        let analysis = analyze(fixture!("action_boundary_stop.jsonl"));

        assert_eq!(analysis.outcome, RunOutcome::ActionBoundaryStop);
        assert_eq!(analysis.status, "finished");
        assert_eq!(analysis.validation_commands.len(), 0);
    }

    #[test]
    fn classifies_a_hidden_only_no_action_stop() {
        let analysis = analyze(fixture!("hidden_only_no_action_stop.jsonl"));

        assert_eq!(analysis.outcome, RunOutcome::HiddenOnlyNoActionStop);
        assert_eq!(analysis.status, "finished");
        assert_eq!(analysis.validation_commands.len(), 0);
    }

    #[test]
    fn classifies_an_environment_invalid_validation() {
        let analysis = analyze(fixture!("environment_invalid_validation.jsonl"));

        assert_eq!(analysis.outcome, RunOutcome::EnvironmentInvalidValidation);
        assert_eq!(analysis.status, "finished");
        assert_eq!(analysis.validation_commands.len(), 1);
        assert_eq!(analysis.validation_commands[0].status, Some(127));
    }

    #[test]
    fn hard_stop_precedes_incidental_validation_success() {
        let trace = r#"{"timestamp":"2026-08-08T00:00:00Z","kind":"run.started","payload":{}}
{"timestamp":"2026-08-08T00:00:01Z","kind":"agent.validation_probe.observed","payload":{"command":"python3 --version","status":0,"success":true}}
{"timestamp":"2026-08-08T00:00:02Z","kind":"agent.validation.repair_hard_failed","payload":{}}
{"timestamp":"2026-08-08T00:00:03Z","kind":"run.finished","payload":{"final_summary":"repair stopped"}}
"#;

        let analysis = analyze(trace);

        assert_eq!(analysis.outcome, RunOutcome::HardStopped);
        assert_eq!(analysis.harness_completion, HarnessCompletion::HardStopped);
    }

    #[test]
    fn surfaces_harness_provenance_from_run_started() {
        let analysis = analyze(fixture!("action_boundary_stop.jsonl"));

        let source_state = analysis
            .harness_source_state
            .expect("fixture carries harness_source_state");
        assert_eq!(
            source_state.git_head.as_deref(),
            Some("abcdef0123456789abcdef0123456789abcdef01")
        );
        assert_eq!(source_state.git_dirty, Some(true));
    }

    #[test]
    fn classifies_missing_git_provenance() {
        let trace = r#"{"timestamp":"2026-07-17T00:00:00Z","kind":"run.started","payload":{"model":"qwen","harness_source_state":{"manifest_dir":"/repo","git_head":null,"git_dirty":null,"source_state_note":"not a git checkout or git unavailable"}}}
{"timestamp":"2026-07-17T00:00:01Z","kind":"run.finished","payload":{"final_summary":"DONE"}}
"#;

        let analysis = analyze(trace);
        let source_state = analysis
            .harness_source_state
            .expect("null git fields still deserialize into a present HarnessSourceState");
        assert_eq!(source_state.git_head, None);
        assert_eq!(source_state.git_dirty, None);
        assert_eq!(
            source_state.source_state_note,
            "not a git checkout or git unavailable"
        );
    }

    #[test]
    fn analyzer_output_is_deterministic_across_invocations() {
        let first = analyze(fixture!("validation_repair_pass.jsonl"));
        let second = analyze(fixture!("validation_repair_pass.jsonl"));

        assert_eq!(
            serde_json::to_string_pretty(&first).unwrap(),
            serde_json::to_string_pretty(&second).unwrap()
        );
    }

    #[test]
    fn populates_canonical_milestones_for_a_passing_run() {
        let analysis = analyze(fixture!("pass.jsonl"));

        let first_tool_call = analysis.first_tool_call.expect("first tool call recorded");
        assert_eq!(first_tool_call.evidence_event, "tool.write_file");

        let mutation = analysis
            .first_source_mutation
            .clone()
            .expect("first source mutation recorded");
        assert_eq!(mutation.evidence_event, "tool.write_file");

        let probe_reached = analysis
            .validation_probe_reached
            .expect("validation probe reach recorded");
        assert_eq!(probe_reached.evidence_event, "tool.shell_command");

        let probe_passed = analysis
            .validation_probe_passed
            .expect("validation probe pass recorded");
        assert_eq!(probe_passed.evidence_event, "tool.shell_command");

        // The first productive action is whichever of mutation/probe-reach
        // happened first in trace order; here that is the source mutation.
        assert_eq!(
            analysis.first_productive_action,
            analysis.first_source_mutation
        );

        assert_eq!(analysis.harness_completion, HarnessCompletion::Finished);
        assert_eq!(
            analysis.independent_validation,
            IndependentValidation::Unknown
        );
        assert_eq!(analysis.environment_validity, EnvironmentValidity::Unknown);
        assert!(analysis.hard_stop.is_none());
        assert!(analysis.manual_stop.is_none());
        assert!(analysis.environment_stop.is_none());
    }

    #[test]
    fn classifies_hard_stop_reason_for_action_boundary() {
        let analysis = analyze(fixture!("action_boundary_stop.jsonl"));

        let hard_stop = analysis.hard_stop.expect("hard stop recorded");
        assert_eq!(hard_stop.reason, HardStopReason::ActionBoundary);
        assert_eq!(hard_stop.reason.as_str(), "action_boundary");
        assert_eq!(
            hard_stop.evidence_event,
            "agent.action_boundary.hard_failed"
        );
        assert_eq!(analysis.harness_completion, HarnessCompletion::HardStopped);
        assert!(analysis.first_source_mutation.is_none());
        assert!(analysis.validation_probe_reached.is_none());
    }

    #[test]
    fn classifies_hard_stop_reason_for_hidden_only_no_action() {
        let analysis = analyze(fixture!("hidden_only_no_action_stop.jsonl"));

        let hard_stop = analysis.hard_stop.expect("hard stop recorded");
        assert_eq!(hard_stop.reason, HardStopReason::HiddenOnlyNoAction);
        assert_eq!(hard_stop.reason.as_str(), "hidden_only_no_action");
        assert_eq!(analysis.harness_completion, HarnessCompletion::HardStopped);
    }

    #[test]
    fn classifies_thinking_only_stream_hard_stop_before_run_failure() {
        let analysis = analyze(include_str!(
            "../fixtures/traces_slice6/thinking_only_stream_stop.jsonl"
        ));
        let hard_stop = analysis.hard_stop.expect("hard stop recorded");
        assert_eq!(hard_stop.reason, HardStopReason::ThinkingOnlyStream);
        assert_eq!(hard_stop.reason.as_str(), "thinking_only_stream");
        assert_eq!(
            hard_stop.evidence_event,
            "llm.thinking_only_stream.hard_failed"
        );
        assert_eq!(analysis.status, "failed");
    }

    /// The names are literals on purpose: stored traces hold them, so changing
    /// a constant's value must fail here.
    #[test]
    fn classifies_each_published_hard_stop_name() {
        for (kind, reason) in [
            (
                "agent.validation.repair_hard_failed",
                HardStopReason::ValidationRepair,
            ),
            (
                "agent.validation.repair_depth_hard_failed",
                HardStopReason::ValidationRepairDepth,
            ),
            (
                "agent.turn.empty_response_hard_failed",
                HardStopReason::EmptyResponse,
            ),
            (
                "agent.inspection_loop.hard_failed",
                HardStopReason::InspectionLoop,
            ),
            (
                "llm.no_content_stream.hard_failed",
                HardStopReason::NoContentStream,
            ),
        ] {
            let trace =
                format!(r#"{{"timestamp":"2026-01-01T00:00:00Z","kind":"{kind}","payload":{{}}}}"#);

            let hard_stop = analyze(&trace)
                .hard_stop
                .unwrap_or_else(|| panic!("{kind} must record a hard stop"));

            assert_eq!(hard_stop.reason, reason, "{kind}");
            assert_eq!(hard_stop.evidence_event, kind);
        }
    }

    #[test]
    fn classifies_an_environment_stop_from_exit_127() {
        let analysis = analyze(fixture!("environment_invalid_validation.jsonl"));

        let environment_stop = analysis
            .environment_stop
            .expect("environment stop recorded");
        assert_eq!(environment_stop.command, "rspec spec");
        assert_eq!(environment_stop.status, 127);
        assert_eq!(analysis.environment_validity, EnvironmentValidity::Invalid);
        // The harness itself still finished cleanly; only the validation
        // environment was invalid.
        assert_eq!(analysis.harness_completion, HarnessCompletion::Finished);
        assert!(analysis.hard_stop.is_none());
    }

    #[test]
    fn classifies_an_explicit_manual_stop() {
        let analysis = analyze(fixture!("manual_stop.jsonl"));

        let manual_stop = analysis.manual_stop.expect("manual stop recorded");
        assert_eq!(
            manual_stop.reason.as_deref(),
            Some("operator requested stop")
        );
        assert_eq!(manual_stop.evidence_event, "agent.run.manual_stop");
        assert_eq!(
            analysis.harness_completion,
            HarnessCompletion::ManuallyStopped
        );
        assert!(analysis.first_source_mutation.is_some());
    }

    #[test]
    fn legacy_trace_with_only_a_terminal_summary_leaves_evidence_explicitly_absent() {
        let analysis = analyze(fixture!("legacy_missing_evidence.jsonl"));

        assert!(analysis.first_tool_call.is_none());
        assert!(analysis.first_productive_action.is_none());
        assert!(analysis.first_source_mutation.is_none());
        assert!(analysis.validation_probe_reached.is_none());
        assert!(analysis.validation_probe_passed.is_none());
        assert!(analysis.hard_stop.is_none());
        assert!(analysis.environment_stop.is_none());
        assert!(analysis.manual_stop.is_none());

        // The harness finished (`DONE`), but that is not independent
        // validation evidence: it must stay Unknown, not be inferred as a
        // pass.
        assert_eq!(analysis.harness_completion, HarnessCompletion::Finished);
        assert_eq!(analysis.outcome, RunOutcome::Finished);
        assert_eq!(
            analysis.independent_validation,
            IndependentValidation::Unknown
        );
        assert_eq!(analysis.environment_validity, EnvironmentValidity::Unknown);
    }

    #[test]
    fn explicit_independent_validation_event_sets_the_typed_fact() {
        let analysis = analyze(fixture!("independent_validation_observed.jsonl"));

        assert_eq!(
            analysis.independent_validation,
            IndependentValidation::Passed
        );
    }

    #[test]
    fn analyzes_declared_probe_lifecycle_phases() {
        let trace = r#"{"timestamp":"2026-08-07T00:00:00Z","kind":"agent.validation_probe.phase_observed","payload":{"probe_id":"boundary","phase":"ready","stream":"stdout","evidence":{"phase":"ready","workers":2}}}
{"timestamp":"2026-08-07T00:00:01Z","kind":"agent.validation_probe.phase_observed","payload":{"probe_id":"boundary","phase":"signal_sent","stream":"stdout","evidence":{"phase":"signal_sent","signal":"SIGINT"}}}
{"timestamp":"2026-08-07T00:00:02Z","kind":"agent.validation_probe.phase_invalid","payload":{"probe_id":"boundary","reason":"invalid JSON"}}
"#;

        let analysis = analyze(trace);

        assert_eq!(analysis.declared_probe_phase_counts["ready"], 1);
        assert_eq!(analysis.declared_probe_phase_counts["signal_sent"], 1);
        assert_eq!(analysis.declared_probe_phase_events.len(), 2);
        assert_eq!(analysis.declared_probe_phase_invalid_count, 1);
    }

    #[test]
    fn canonical_measurement_fields_round_trip_deterministically() {
        let first = analyze(fixture!("pass.jsonl"));
        let second = analyze(fixture!("pass.jsonl"));

        assert_eq!(
            serde_json::to_string_pretty(&first).unwrap(),
            serde_json::to_string_pretty(&second).unwrap()
        );
    }
}
