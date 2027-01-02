mod context_ledger;
mod file_observations;
mod model_call;
mod progress;
mod prompts;
mod run_setup;
mod runner_activity;
mod stream_events;
mod stream_policy;
mod throughput;
mod tool_calls;
mod tool_result_compaction;
mod turn_policy;
mod validation_ledger;

pub(crate) use self::context_ledger::{estimate_tokens, message_chars, pressure_band};
pub(crate) use self::file_observations::{
    FILE_OBSERVATION_CALL_ID_PREFIX, FILE_OBSERVATION_PREFIX,
};
pub(crate) use self::prompts::REASONING_CHECKPOINT_PREFIX;
pub(crate) use self::tool_result_compaction::TOOL_RESULT_SUMMARY_PREFIX;
pub(crate) use self::validation_ledger::{
    normalize_validation_command, validation_command_masks_failure,
};

use self::context_ledger::{
    ContextAssemblyInput, ContextAssemblyLedger, context_assembly_ledger, context_snapshot,
};
use self::file_observations::coalesce_retained_file_observations;
use self::model_call::{CallOutcome, ModelCall, StreamContext, TurnStream, consume_model_call};
use self::progress::{ProgressSource, SystemProgress};
use self::prompts::{
    ReasoningCheckpoint, acceptance_ledger_done_rejected_prompt, action_boundary_interrupt_prompt,
    action_boundary_interrupt_prompt_for_interrupt, action_boundary_no_action_failure_summary,
    done_rejected_prompt, empty_response_hard_failure_summary, empty_response_prompt,
    hidden_only_no_action_hard_failure_summary, hidden_only_no_action_prompt,
    inspection_loop_failure_summary, remove_prior_reasoning_checkpoints,
    remove_prior_reasoning_checkpoints_preserving, repair_depth_failure_summary,
    repair_hard_failure_summary, repair_no_action_failure_summary,
    successful_validation_reply_prompt, validation_repair_action_only_prompt,
    validation_repair_no_action_prompt, validation_repair_prompt_for_profile,
};
pub(crate) use self::run_setup::Workplace;
use self::run_setup::{PreparedRun, finish_run, is_action_only_tool, is_repair_tool, prepare_run};
use self::stream_policy::{StreamLimits, ToolResultFacts, ToolRoundState, TurnTotals};
use self::tool_calls::{
    InspectionLoopTracker, is_meaningful_source_edit, run_response_atomic_line_mutation_batches,
    run_tool_call,
};
use self::tool_result_compaction::{
    REPAIR_HANDOFF_RAW_TOOL_RESULT_MAX_CHARS, REPAIR_HANDOFF_RAW_TOOL_RESULT_RECENT_COUNT,
    RETAIN_RAW_TOOL_RESULT_MAX_CHARS, RETAIN_RAW_TOOL_RESULT_RECENT_COUNT, ToolResultCompaction,
    compact_retained_tool_results,
};
use self::turn_policy::{
    CompletionDecision, CompletionFacts, NextTurn, NoAction, ToolSet, TurnActivity, TurnDecision,
    TurnFacts, TurnPlan, TurnPlanFacts, ValidationReadiness, action_boundary_no_action,
    decide_completion, decide_turn, needs_stash_check, newly_passed_validation, plan_turn,
    repair_no_action,
};
use self::validation_ledger::{RequestedValidationLedger, RequestedValidationStatus};
use crate::outcome::{HardStopCause, RunOutcome, WithheldGate};
use crate::project_io::{ProjectFiles, RunIo};
use crate::runtime_events as events;
use crate::tools::{
    FileFingerprint, SuccessfulValidationSnapshot, ToolPolicySnapshot, ToolScope,
    ValidationRepairSnapshot,
};
use crate::trace::TraceRecorder;
use anyhow::{Context, Result};
use mojentic::llm::gateway::ReasoningEffort;
use mojentic::llm::models::{LlmMessage, MessageRole};
use mojentic::llm::tools::LlmTool;
use mojentic::llm::{CompletionConfig, LlmGateway};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use tokio_util::sync::CancellationToken;

/// Request controls Microgentic sends when the caller chooses none. Mojentic
/// 3.0 omits any unset control, so these keep provider requests identical to
/// the releases built on Mojentic 2.1, which always sent these values.
pub(crate) const DEFAULT_TEMPERATURE: f32 = 1.0;
pub(crate) const DEFAULT_CONTEXT_WINDOW_TOKENS: usize = 32_768;
pub(crate) const DEFAULT_MAX_TOKENS: usize = 16_384;
const CONTEXT_INSTRUMENTATION_VERSION: &str = "generation4.context_ledger.v1";
const EMPTY_RESPONSE_ESCALATION_TURNS: usize = 3;
const MAX_VALIDATION_REPAIR_LLM_CALL_DEPTH: usize = 12;
const ACCEPTANCE_LEDGER_ADVISORY_OUTPUT_TOKENS: usize = 4_096;

/// Local provider selection; model capabilities remain explicit in Mojentic.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    #[default]
    Omlx,
    Ollama,
    Vllm,
    Lmstudio,
}

impl Provider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Omlx => "omlx",
            Self::Ollama => "ollama",
            Self::Vllm => "vllm",
            Self::Lmstudio => "lmstudio",
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Self::Omlx => "Qwen3.8-27B-MLX-8bit",
            Self::Ollama => "qwen3.8:27b-mxfp8",
            Self::Vllm => "Qwen/Qwen3.8-27B",
            Self::Lmstudio => "qwen/qwen3.8-27b",
        }
    }
}

#[derive(Debug, Clone)]
pub struct AgentRunConfig {
    pub recovery: crate::recovery::RecoverySettings,
    pub provider: Provider,
    pub experiment_dir: PathBuf,
    /// Optional trace destination outside the tool-visible experiment root.
    /// Defaults to `<experiment_dir>/traces` for backward compatibility.
    pub trace_dir: Option<PathBuf>,
    pub goal_file: PathBuf,
    pub contract_file: Option<PathBuf>,
    pub model: String,
    pub max_iterations: usize,
    pub max_model_interactions: usize,
    pub context_window_tokens: Option<usize>,
    pub packet_type: String,
    pub expected_output_tokens: usize,
    pub max_tokens: Option<usize>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub reasoning_profile: Option<mojentic::llm::ReasoningProfile>,
    pub preserve_reasoning: bool,
    pub max_thinking_only_tokens: usize,
    pub repair_exit_thinking_tokens: usize,
    pub repair_handoff_policy: RepairHandoffPolicy,
    pub action_boundary_interrupt_tokens: usize,
    /// Approximate token budget for retaining the tail of a hidden-only
    /// no-action turn into the next ordinary turn. Zero disables retention.
    pub reasoning_checkpoint_tokens: usize,
    pub transcript_policy: TranscriptPolicy,
    /// Optional adapter-owned initial-context catalog. Required, selectable,
    /// and excluded guidance dispositions are enforced by the assembler.
    pub initial_context_catalog_file: Option<PathBuf>,
    /// Optional model override for isolated semantic advisory calls. Defaults
    /// to the worker model when an advisory is required.
    pub semantic_advisor_model: Option<String>,
    /// Generate and retain a proposal-derived acceptance coverage ledger before
    /// the worker loop. Coverage is advisory and never replaces declared probes.
    pub acceptance_ledger: bool,
    /// Deliver the prompt literally under conversational guidance and finish on
    /// a visible reply, after the effect, repair and declared-probe checks.
    /// Everyday `run` sets it; the TUI conversation always replies this way.
    /// Task, benchmark and historical runs leave it off and keep the task
    /// template, terminal tokens and continuation prompts.
    pub conversational: bool,
    /// The window to account context against, with its source. Everyday `run`
    /// and the conversation set it, and it turns on residency recording.
    /// `None` keeps accounting on `context_window_tokens`. It never sets
    /// Ollama's `num_ctx`, which stays `context_window_tokens`.
    pub context_window: Option<crate::context_window::ContextWindow>,
    /// Advanced: the standing-context limit as a fraction of the window,
    /// recorded against, not enforced. `None` is the default, 0.15.
    pub standing_context_limit: Option<f64>,
    /// Advanced: the guidance budget as a fraction of the window. `None` is
    /// the default, 0.125.
    pub guidance_fraction: Option<f64>,
    /// Offer the `calculate` tool. Everyday `run` and the TUI conversation set
    /// it; benchmark and historical runs leave it off so their provider
    /// requests stay identical.
    pub calculator: bool,
    /// Discover `AGENTS.md` guidance in the project. Everyday `run` and the
    /// TUI conversation set it; benchmark and historical runs never do.
    pub project_guidance: bool,
    /// The user-level guidance file beside `config.json`, when discovery is on.
    pub user_guidance_file: Option<PathBuf>,
    /// Offer `start_task`, which hands engineering work to the task-mode
    /// subagent. Everyday `run` starts the task at once; every other mode,
    /// and the subagent itself, leaves it off.
    pub start_task: crate::start_task::StartTaskMode,
    /// An agent definition loaded with `--agent`: text that describes how to
    /// approach the work, never authority over tools, validation, model or
    /// stop rules. A loop that does the work gets its whole body; a
    /// coordinator that delegates through `start_task` gets one line naming
    /// it, and its subagent inherits the file. `None` leaves every request
    /// unchanged. Benchmark and historical runs never set it.
    pub agent: Option<crate::agent_file::AgentFile>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentRunSummary {
    pub provider: Provider,
    pub experiment_dir: PathBuf,
    pub tool_root: PathBuf,
    pub goal_file: PathBuf,
    pub trace_file: PathBuf,
    pub model: String,
    pub max_iterations: usize,
    pub max_model_interactions: usize,
    pub context_window_tokens: Option<usize>,
    pub packet_type: String,
    pub expected_output_tokens: usize,
    pub max_tokens: Option<usize>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub reasoning_profile: Option<mojentic::llm::ReasoningProfile>,
    pub preserve_reasoning: bool,
    pub max_thinking_only_tokens: usize,
    pub repair_exit_thinking_tokens: usize,
    pub repair_handoff_policy: RepairHandoffPolicy,
    pub action_boundary_interrupt_tokens: usize,
    pub reasoning_checkpoint_tokens: usize,
    pub transcript_policy: TranscriptPolicy,
    pub initial_context_catalog_file: Option<PathBuf>,
    pub semantic_advisor_model: Option<String>,
    pub acceptance_ledger: bool,
    pub acceptance_ledger_entry_count: usize,
    pub acceptance_plan_trace_file: Option<PathBuf>,
    pub acceptance_interactions_trace_file: Option<PathBuf>,
    pub required_initial_context_ids: Vec<String>,
    pub advisory_selected_context_ids: Vec<String>,
    pub excluded_initial_context_ids: Vec<String>,
    pub final_summary: String,
    /// How the run ended, as the runtime established it.
    pub outcome: RunOutcome,
    /// What the run changed in the project, relative to its start.
    pub changes: crate::run_report::WorkspaceChanges,
    /// Which declared checks passed, failed or did not run, and which
    /// commands the model ran.
    pub checks: crate::run_report::RunChecks,
    pub harness_source_state: crate::provenance::HarnessSourceState,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepairHandoffPolicy {
    #[default]
    TextOnly,
    Constrained,
    ConstrainedActionOnly,
}

impl RepairHandoffPolicy {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "text-only" | "text" | "legacy" => Some(Self::TextOnly),
            "constrained" | "action-shaped" => Some(Self::Constrained),
            "constrained-action-only" | "action-only" => Some(Self::ConstrainedActionOnly),
            _ => None,
        }
    }

    fn is_constrained(self) -> bool {
        matches!(self, Self::Constrained | Self::ConstrainedActionOnly)
    }

    fn uses_action_only_retry(self) -> bool {
        self == Self::ConstrainedActionOnly
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TranscriptPolicy {
    FullTranscript,
    #[default]
    SummarizedTranscript,
    SummarizedRepairHandoff,
    ValidationRepairPacket,
}

impl TranscriptPolicy {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "full-transcript" | "full" => Some(Self::FullTranscript),
            "summarized-transcript" | "summarized" | "summary" => Some(Self::SummarizedTranscript),
            "summarized-repair-handoff" | "repair-handoff" | "summarized-handoff" => {
                Some(Self::SummarizedRepairHandoff)
            }
            "validation-repair-packet" | "validation-repair" | "repair-packet" => {
                Some(Self::ValidationRepairPacket)
            }
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::FullTranscript => "append_full_tool_transcript",
            Self::SummarizedTranscript => "append_summarized_tool_transcript",
            Self::SummarizedRepairHandoff => {
                "append_summarized_tool_transcript_with_red_repair_handoff"
            }
            Self::ValidationRepairPacket => "append_validation_repair_packet",
        }
    }

    fn compaction(self) -> ToolResultCompaction {
        match self {
            Self::FullTranscript => ToolResultCompaction {
                enabled: false,
                raw_recent_count: usize::MAX,
                max_raw_tool_result_chars: usize::MAX,
                preserve_latest_failed_validation: false,
            },
            Self::SummarizedTranscript => ToolResultCompaction {
                enabled: true,
                raw_recent_count: RETAIN_RAW_TOOL_RESULT_RECENT_COUNT,
                max_raw_tool_result_chars: RETAIN_RAW_TOOL_RESULT_MAX_CHARS,
                preserve_latest_failed_validation: false,
            },
            Self::SummarizedRepairHandoff => ToolResultCompaction {
                enabled: true,
                raw_recent_count: RETAIN_RAW_TOOL_RESULT_RECENT_COUNT,
                max_raw_tool_result_chars: RETAIN_RAW_TOOL_RESULT_MAX_CHARS,
                preserve_latest_failed_validation: false,
            },
            Self::ValidationRepairPacket => ToolResultCompaction {
                enabled: true,
                raw_recent_count: REPAIR_HANDOFF_RAW_TOOL_RESULT_RECENT_COUNT,
                max_raw_tool_result_chars: REPAIR_HANDOFF_RAW_TOOL_RESULT_MAX_CHARS,
                preserve_latest_failed_validation: true,
            },
        }
    }
}

pub fn default_expected_output_tokens(packet_type: &str) -> usize {
    match packet_type {
        "diagnosis-only" => 512,
        "narrow-patch" => 2_048,
        "multi-file-edit" => 4_096,
        "multi-file-patch" => 4_096,
        "full-small-project" => 8_192,
        "validation-repair" => 2_048,
        _ => 4_096,
    }
}

pub fn default_max_thinking_only_tokens(
    expected_output_tokens: usize,
    max_tokens: Option<usize>,
) -> usize {
    let _ = (expected_output_tokens, max_tokens);
    0
}

pub fn default_repair_exit_thinking_tokens() -> usize {
    0
}

pub async fn run_agent(config: AgentRunConfig) -> Result<AgentRunSummary> {
    run_agent_in(RunIo::real(), config, None).await
}

/// Run an agent in the working directory of `io`.
pub(crate) async fn run_agent_in(
    io: RunIo,
    config: AgentRunConfig,
    conversation: Option<Arc<crate::conversation::ConversationRun>>,
) -> Result<AgentRunSummary> {
    let tool_root = (io.working_dir)()
        .and_then(|cwd| io.files().canonicalize(&cwd))
        .context("canonicalizing harness cwd")?;
    run_agent_at(Workplace { io, tool_root }, config, conversation).await
}

pub(crate) async fn run_agent_at(
    place: Workplace,
    config: AgentRunConfig,
    conversation: Option<Arc<crate::conversation::ConversationRun>>,
) -> Result<AgentRunSummary> {
    let io = &place.io;
    config.recovery.validate_in(io, &place.tool_root)?;
    let evidence = crate::recovery::evidence(io, &config.recovery);
    let call = mojentic::llm::recovery::RecoveryCall::default();
    let cancellation = call.cancellation.clone();
    // A termination signal cancels the model request and any project command
    // through this one token.
    let requested = cancellation.clone();
    // The signal that asked the run to stop, so its error can say so; 0 when
    // none has.
    let termination = Arc::new(AtomicI32::new(0));
    let recorded = termination.clone();
    let signal = (io.watch_termination)(Box::new(move |signal| {
        recorded.store(signal, Ordering::SeqCst);
        requested.cancel();
    }))?;
    // Shared with any subagent this run starts, so it reaches the same
    // provider through the same recovery and cancellation.
    let gateway = io
        .models
        .worker(config.provider, &config.recovery, call, evidence.clone())
        .await?;
    let result = run_agent_with_gateway_inner(
        place,
        config,
        gateway.as_ref(),
        Some(evidence.clone()),
        conversation,
        cancellation,
        Some(gateway.clone()),
    )
    .await;
    let settled = evidence.settle().await;
    signal.abort();
    match result {
        Err(error) => match termination.load(Ordering::SeqCst) {
            0 => Err(error),
            signal => Err(error.context(RunOutcome::Cancelled { signal })),
        },
        Ok(summary) => {
            settled?;
            Ok(summary)
        }
    }
}

fn agent_completion_config(
    max_model_interactions: usize,
    max_tokens: Option<usize>,
    context_window_tokens: Option<usize>,
    reasoning_effort: Option<ReasoningEffort>,
) -> Result<CompletionConfig> {
    let max_tokens = max_tokens.unwrap_or(DEFAULT_MAX_TOKENS);
    if max_tokens == 0 {
        anyhow::bail!("max_tokens must be greater than zero");
    }
    Ok(CompletionConfig {
        temperature: Some(DEFAULT_TEMPERATURE),
        num_ctx: Some(context_window_tokens.unwrap_or(DEFAULT_CONTEXT_WINDOW_TOKENS)),
        max_tokens: Some(max_tokens),
        max_tool_iterations: max_model_interactions,
        reasoning_effort,
        ..Default::default()
    })
}

/// The Ollama context size a request carries, which bounds the window
/// Microgentic accounts against. `agent_completion_config` always sets it;
/// the fallback covers configurations assembled elsewhere.
fn requested_num_ctx(completion_config: &CompletionConfig) -> usize {
    completion_config
        .num_ctx
        .unwrap_or(DEFAULT_CONTEXT_WINDOW_TOKENS)
}

#[cfg(test)]
async fn run_agent_with_gateway<G: LlmGateway + ?Sized>(
    io: RunIo,
    config: AgentRunConfig,
    gateway: &G,
    tool_root: PathBuf,
) -> Result<AgentRunSummary> {
    run_agent_with_gateway_inner(
        Workplace { io, tool_root },
        config,
        gateway,
        None,
        None,
        CancellationToken::new(),
        None,
    )
    .await
}

/// Run the engineering subagent `start_task` starts: the task-mode loop,
/// nested in the coordinator's run on its gateway, recovery evidence and
/// cancellation. It installs no signal handler of its own and never moves
/// the process working directory.
pub(crate) fn run_subagent<'a>(
    io: RunIo,
    config: AgentRunConfig,
    gateway: &'a dyn LlmGateway,
    tool_root: PathBuf,
    recovery_evidence: Option<Arc<crate::recovery::Evidence>>,
    cancellation: CancellationToken,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<AgentRunSummary>> + Send + 'a>> {
    Box::pin(run_agent_with_gateway_inner(
        Workplace { io, tool_root },
        config,
        gateway,
        recovery_evidence,
        None,
        cancellation,
        None,
    ))
}

/// `shared_gateway` is the same gateway as `gateway`, as a handle a
/// `start_task` subagent can keep; runs without one cannot offer it.
async fn run_agent_with_gateway_inner<G: LlmGateway + ?Sized>(
    place: Workplace,
    config: AgentRunConfig,
    gateway: &G,
    recovery_evidence: Option<Arc<crate::recovery::Evidence>>,
    conversation: Option<Arc<crate::conversation::ConversationRun>>,
    cancellation: CancellationToken,
    shared_gateway: Option<Arc<dyn LlmGateway>>,
) -> Result<AgentRunSummary> {
    let (run, messages) = prepare_run(
        place,
        config,
        gateway,
        recovery_evidence,
        conversation,
        cancellation,
        shared_gateway,
    )
    .await?;
    let end = TurnLoop::new(&run, gateway, messages).run().await?;
    finish_run(run, end).await
}

/// How a run's turns ended.
struct LoopEnd {
    /// `None` when the iteration budget ran out first.
    outcome: Option<RunOutcome>,
    /// The gate that refused the last turn's reply.
    withheld: Option<(WithheldGate, String)>,
    final_summary: String,
    messages: Vec<LlmMessage>,
    requested_validation_ledger: RequestedValidationLedger,
}

/// Runs turns until one ends the run or the budget is spent. The policies in
/// `turn_policy` decide; this gathers their facts and carries out what they
/// say.
struct TurnLoop<'a, G: LlmGateway + ?Sized> {
    run: &'a PreparedRun,
    gateway: &'a G,
    progress: SystemProgress,
    limits: StreamLimits,
    repair_tools: Vec<Box<dyn LlmTool>>,
    action_only_tools: Vec<Box<dyn LlmTool>>,
    messages: Vec<LlmMessage>,
    requested_validation_ledger: RequestedValidationLedger,
    next_turn: NextTurn,
    /// A failed declared probe started the active repair.
    authoritative_repair: bool,
    /// Trace details of a checkpoint the next turn will deliver.
    pending_checkpoint_delivery: Option<serde_json::Value>,
    withheld: Option<(WithheldGate, String)>,
    final_summary: String,
}

/// One turn's result, with the runtime's judgement of it.
struct FinishedTurn {
    turn: usize,
    response: String,
    thinking_chars: usize,
    reasoning_checkpoint: Option<ReasoningCheckpoint>,
    consumed_reasoning_checkpoints: usize,
    policy: ToolPolicySnapshot,
    tool_calls: usize,
    wrote: bool,
    probed: bool,
    decision: crate::runtime::RuntimeDecision,
    consecutive_empty_responses: usize,
    consecutive_hidden_only_turns: usize,
    repair_no_content_interrupted: bool,
    repair_no_action: Option<RepairNoActionDecision>,
    repair_depth: Option<RepairDepthDecision>,
    action_boundary_interrupt: Option<ActionBoundaryInterrupt>,
    action_boundary_no_action: Option<ActionBoundaryNoActionDecision>,
    constrained_handoff_required: bool,
    constrained_repair_turn: bool,
    /// The validation that satisfied everything the run asked for.
    passed_validation: Option<SuccessfulValidationSnapshot>,
}

impl FinishedTurn {
    fn facts(&self, handoff_policy: RepairHandoffPolicy) -> TurnFacts<'_> {
        TurnFacts {
            response: &self.response,
            runtime: &self.decision,
            repair_depth_exceeded: self.repair_depth.is_some(),
            action_boundary_interrupted: self.action_boundary_interrupt.is_some(),
            constrained_handoff_required: self.constrained_handoff_required,
            constrained_repair_turn: self.constrained_repair_turn,
            action_only_retry: handoff_policy.uses_action_only_retry(),
            repair_active: self.policy.validation_repair.is_some(),
            repair_no_content_interrupted: self.repair_no_content_interrupted,
            validation_required_after_write: self.policy.validation_required_after_write,
            thought: self.thinking_chars > 0,
            used_tools: self.tool_calls > 0,
            wrote: self.wrote,
            probed: self.probed,
            consecutive_hidden_only_turns: self.consecutive_hidden_only_turns,
            validation_passed: self.passed_validation.is_some(),
        }
    }

    fn active_repair(&self) -> &ValidationRepairSnapshot {
        self.policy
            .validation_repair
            .as_ref()
            .expect("repair decisions are made only while a repair is active")
    }
}

/// The scope's state as a turn starts, to tell what the turn changed.
struct TurnStart {
    policy: ToolPolicySnapshot,
    readiness: ValidationReadiness,
}

/// A finished turn as the runtime's answer leaves it, for the records of a
/// turn that took no required action.
struct JudgedTurn<'a> {
    turn: usize,
    activity: TurnActivity,
    before: &'a ToolPolicySnapshot,
    after: &'a ToolPolicySnapshot,
    runtime: &'a crate::runtime::RuntimeState,
}

/// What the runtime is told about a finished turn.
struct TurnObservation<'a> {
    turn: usize,
    response: &'a str,
    thinking_chars: usize,
    activity: TurnActivity,
    repair_was_active_before: bool,
    repair_no_content_interrupted: bool,
    action_boundary_interrupt: Option<&'a ActionBoundaryInterrupt>,
}

impl<'a, G: LlmGateway + ?Sized> TurnLoop<'a, G> {
    fn new(run: &'a PreparedRun, gateway: &'a G, messages: Vec<LlmMessage>) -> Self {
        let tools_where = |wanted: fn(&str) -> bool| {
            run.tools
                .iter()
                .filter(|tool| wanted(&tool.descriptor().function.name))
                .map(|tool| tool.clone_box())
                .collect::<Vec<_>>()
        };
        let config = &run.config;
        Self {
            run,
            gateway,
            progress: SystemProgress {
                provider: config.provider,
                io: run.io.clone(),
                throughput_registry_path: run.input.experiment_dir.join("model-throughput.jsonl"),
            },
            limits: StreamLimits {
                expected_output_tokens: config.expected_output_tokens,
                max_thinking_only_tokens: config.max_thinking_only_tokens,
                repair_exit_thinking_tokens: config.repair_exit_thinking_tokens,
                action_boundary_interrupt_tokens: config.action_boundary_interrupt_tokens,
                reasoning_checkpoint_tokens: config.reasoning_checkpoint_tokens,
            },
            repair_tools: tools_where(is_repair_tool),
            action_only_tools: tools_where(is_action_only_tool),
            messages,
            requested_validation_ledger: RequestedValidationLedger::new_for_probes(
                &run.input.contract.probes,
                run.input.contract.profile.clone(),
            ),
            next_turn: NextTurn::Normal,
            authoritative_repair: false,
            pending_checkpoint_delivery: None,
            withheld: None,
            final_summary: String::new(),
        }
    }

    async fn run(mut self) -> Result<LoopEnd> {
        self.run
            .scope
            .observe_runtime(crate::runtime::RuntimeEvent::RunStarted);
        let mut outcome = None;
        for turn in 1..=self.run.config.max_iterations {
            self.withheld = None;
            outcome = self.run_turn(turn).await?;
            if outcome.is_some() {
                break;
            }
        }
        Ok(LoopEnd {
            outcome,
            withheld: self.withheld,
            final_summary: self.final_summary,
            messages: self.messages,
            requested_validation_ledger: self.requested_validation_ledger,
        })
    }

    /// Run one turn. An outcome ends the run.
    async fn run_turn(&mut self, turn: usize) -> Result<Option<RunOutcome>> {
        let run = self.run;
        run.scope
            .observe_runtime(crate::runtime::RuntimeEvent::TurnStarted { turn });
        if let Some(mut metadata) = self.pending_checkpoint_delivery.take() {
            metadata["delivery_turn"] = serde_json::json!(turn);
            run.trace.event(
                crate::runtime_events::AGENT_REASONING_CHECKPOINT_DELIVERED,
                metadata,
            )?;
        }
        let start = TurnStart {
            policy: run.scope.policy_snapshot(),
            readiness: ValidationReadiness {
                terminal: run.scope.runtime_state_snapshot().terminal_readiness,
                requested: self.requested_validation_ledger.is_satisfied(),
            },
        };
        let plan = plan_turn(TurnPlanFacts {
            next: self.next_turn,
            constrained_policy: run.config.repair_handoff_policy.is_constrained(),
            authoritative_repair: self.authoritative_repair,
            repair_active: start.policy.validation_repair.is_some(),
        });
        let result = self.stream_turn(turn, &plan, &start.policy).await?;
        if start.policy.validation_repair.is_none() {
            self.authoritative_repair = false;
        }
        let finished = self.judge_turn(turn, &plan, &start, result)?;
        let decision = decide_turn(&finished.facts(run.config.repair_handoff_policy));
        self.next_turn = decision.next_turn();
        match decision {
            TurnDecision::CheckCompletion => self.check_completion(finished).await,
            TurnDecision::Stop(cause) => self.stop_run(&finished, cause).map(Some),
            decision => {
                let prompt = self.follow_up(&finished, decision)?;
                self.messages.push(LlmMessage::user(prompt));
                Ok(None)
            }
        }
    }

    /// Record the turn's plan and stream it.
    async fn stream_turn(
        &self,
        turn: usize,
        plan: &TurnPlan,
        policy: &ToolPolicySnapshot,
    ) -> Result<StreamResponseResult> {
        let PreparedRun {
            config,
            input,
            baseline,
            trace,
            ..
        } = self.run;
        let mut completion_config = self.run.completion_config.clone();
        if plan.repair_action_only {
            completion_config.reasoning_effort = Some(ReasoningEffort::Disabled);
            trace.event(
                "agent.validation.repair_action_only_started",
                serde_json::json!({
                    "turn": turn,
                    "reasoning_effort": ReasoningEffort::Disabled,
                    "prior_hidden_reasoning_retained": false,
                    "active_tool_names": self.action_only_tools
                        .iter()
                        .map(|tool| tool.descriptor().function.name)
                        .collect::<Vec<_>>(),
                }),
            )?;
        }
        let tools: &[Box<dyn LlmTool>] = match plan.tools {
            ToolSet::All => &self.run.tools,
            ToolSet::None => &[],
            ToolSet::Repair => &self.repair_tools,
            ToolSet::ActionOnly => &self.action_only_tools,
        };
        trace.event(
            "agent.context.estimated",
            context_snapshot(
                &self.messages,
                tools,
                policy,
                config.context_window_tokens,
                config.transcript_policy,
            ),
        )?;
        trace.event(
            events::AGENT_TURN_STARTED,
            serde_json::json!({
                "turn": turn,
                "max_iterations": config.max_iterations,
                "final_response_only": plan.tools == ToolSet::None,
                "repair_handoff_policy": config.repair_handoff_policy,
                "constrained_repair_turn": plan.constrained_repair,
                "repair_action_only_turn": plan.repair_action_only,
                "active_tool_names": tools
                    .iter()
                    .map(|tool| tool.descriptor().function.name)
                    .collect::<Vec<_>>(),
            }),
        )?;
        let result = stream_response(StreamResponseRequest {
            provider: config.provider,
            gateway: self.gateway,
            model: &config.model,
            messages: &self.messages,
            tools,
            completion_config,
            context_window_tokens: config.context_window_tokens,
            packet_type: &config.packet_type,
            limits: self.limits,
            repair_handoff_policy: config.repair_handoff_policy,
            validation_repair_active: policy.validation_repair.is_some(),
            transcript_policy: config.transcript_policy,
            progress: &self.progress,
            trace,
            turn,
            requested_validation_commands: &input.requested_validation_commands,
            requested_validation_pending_after_write: !input
                .requested_validation_commands
                .is_empty()
                && policy.total_write_operations > 0,
            requested_validation_ledger: self.requested_validation_ledger.clone(),
            nested_guidance: self.run.nested_guidance.as_ref(),
        })
        .await;
        if let Err(error) = &result {
            let current =
                crate::stash::capture_in(self.run.io.project.commands.as_ref(), &input.tool_root)
                    .await;
            let _ = trace.event(
                "agent.git_stash.exit",
                serde_json::json!({
                    "baseline": baseline.stash, "current": current,
                    "comparison": crate::stash::compare(&baseline.stash, &current),
                    "exit_reason": "agent_stream_error",
                }),
            );
            let _ = trace_run_failed(
                trace,
                "agent.stream",
                Some(turn),
                error,
                config,
                &input.tool_root,
                &input.goal_file,
            );
        }
        result
    }

    /// Take in the turn's result and let the runtime judge it.
    fn judge_turn(
        &mut self,
        turn: usize,
        plan: &TurnPlan,
        start: &TurnStart,
        result: StreamResponseResult,
    ) -> Result<FinishedTurn> {
        let PreparedRun { scope, trace, .. } = self.run;
        let StreamResponseResult {
            response,
            messages,
            thinking_chars,
            reasoning_checkpoint,
            repair_no_content_interrupted,
            action_boundary_interrupted: action_boundary_interrupt,
            repair_depth_hard_stop: repair_depth,
            authoritative_constrained_handoff_required: constrained_handoff_required,
            requested_validation_ledger,
        } = result;
        self.requested_validation_ledger = requested_validation_ledger;
        self.report_requested_probes();
        let consumed_reasoning_checkpoints = self.adopt_messages(messages);
        trace.event(
            events::AGENT_TURN_FINISHED,
            serde_json::json!({
                "turn": turn,
                "response": response,
                "thinking_chars_this_turn": thinking_chars,
            }),
        )?;
        let policy = scope.policy_snapshot();
        let activity = TurnActivity::between(&start.policy, &policy);
        let passed_validation = newly_passed_validation(
            start.readiness,
            scope.runtime_state_snapshot().terminal_readiness,
            activity,
            &policy,
            &self.requested_validation_ledger,
        );
        trace.event(
            "agent.context.turn_pressure",
            turn_pressure_payload(turn, activity, &policy, thinking_chars),
        )?;
        let decision = self.observe_finished_turn(TurnObservation {
            turn,
            response: &response,
            thinking_chars,
            activity,
            repair_was_active_before: start.policy.validation_repair.is_some(),
            repair_no_content_interrupted,
            action_boundary_interrupt: action_boundary_interrupt.as_ref(),
        });
        let runtime = scope.runtime_state_snapshot();
        let judged = JudgedTurn {
            turn,
            activity,
            before: &start.policy,
            after: &policy,
            runtime: &runtime,
        };
        let repair_no_action = repair_no_action(&decision).map(|no_action| {
            RepairNoActionDecision::new(&judged, no_action, repair_no_content_interrupted)
        });
        if let Some(record) = &repair_no_action {
            trace.event(events::AGENT_VALIDATION_REPAIR_NO_ACTION, record)?;
            if record.escalation_required {
                trace.event("agent.validation.repair_escalated", record)?;
            }
        }
        let action_boundary_no_action = action_boundary_interrupt.clone().and_then(|interrupt| {
            let no_action = action_boundary_no_action(&decision, true)?;
            Some(ActionBoundaryNoActionDecision::new(
                &judged, no_action, interrupt,
            ))
        });
        Ok(FinishedTurn {
            turn,
            response,
            thinking_chars,
            reasoning_checkpoint,
            consumed_reasoning_checkpoints,
            policy,
            tool_calls: activity.tool_calls,
            wrote: activity.wrote,
            probed: activity.probed,
            decision,
            consecutive_empty_responses: runtime.consecutive_empty_responses,
            consecutive_hidden_only_turns: runtime.consecutive_hidden_only_no_action_turns,
            repair_no_content_interrupted,
            repair_no_action,
            repair_depth,
            action_boundary_interrupt,
            action_boundary_no_action,
            constrained_handoff_required,
            constrained_repair_turn: plan.constrained_repair,
            passed_validation,
        })
    }

    /// Continue from the turn's messages, without the reasoning checkpoints it
    /// consumed. Returns how many there were.
    fn adopt_messages(&mut self, messages: Vec<LlmMessage>) -> usize {
        self.messages = messages;
        if self.run.conversational {
            remove_prior_reasoning_checkpoints_preserving(
                &mut self.messages,
                self.run.protected_users,
            )
        } else {
            remove_prior_reasoning_checkpoints(&mut self.messages)
        }
    }

    /// Report the turn's interrupts and then its end to the runtime, which
    /// answers with what must follow.
    fn observe_finished_turn(
        &self,
        observation: TurnObservation<'_>,
    ) -> crate::runtime::RuntimeDecision {
        use crate::runtime::RuntimeEvent;
        let scope = &self.run.scope;
        let TurnObservation {
            turn,
            response,
            thinking_chars,
            activity,
            repair_was_active_before,
            repair_no_content_interrupted,
            action_boundary_interrupt,
        } = observation;
        if let Some(interrupt) = action_boundary_interrupt {
            scope.observe_runtime(RuntimeEvent::ActionBoundaryInterrupted {
                turn: interrupt.turn,
            });
        }
        if repair_no_content_interrupted {
            scope.observe_runtime(RuntimeEvent::RepairNoContentInterrupted { turn });
        }
        scope.observe_runtime(RuntimeEvent::TurnFinished {
            turn,
            content: !response.trim().is_empty(),
            thinking: thinking_chars > 0,
            tool_calls: activity.tool_calls,
            mutated: activity.wrote,
            probed: activity.probed,
            repair_was_active_before,
            repair_interrupted: repair_no_content_interrupted,
            action_boundary_interrupted: action_boundary_interrupt.is_some(),
        })
    }

    /// Tell the runtime which requested probes have a result for the current
    /// source.
    fn report_requested_probes(&self) {
        let ledger = &self.requested_validation_ledger;
        for entry in &ledger.entries {
            if matches!(
                entry.status,
                RequestedValidationStatus::Passed | RequestedValidationStatus::Failed
            ) && entry.generation == Some(ledger.generation)
            {
                // Where declared probes share a command, the last one names it.
                let probe_id = self
                    .run
                    .input
                    .contract
                    .probes
                    .iter()
                    .rev()
                    .find(|probe| probe.command == entry.command)
                    .map_or_else(|| entry.command.clone(), |probe| probe.id.clone());
                self.run.scope.observe_runtime(
                    crate::runtime::RuntimeEvent::RequestedProbeObserved {
                        probe_id,
                        command: entry
                            .observed_command
                            .clone()
                            .unwrap_or_else(|| entry.command.clone()),
                        status: entry.status_code,
                        success: entry.status == RequestedValidationStatus::Passed,
                    },
                );
            }
        }
    }

    /// Record a hard stop and return it as the run's outcome.
    fn stop_run(&mut self, finished: &FinishedTurn, cause: HardStopCause) -> Result<RunOutcome> {
        let trace = &self.run.trace;
        let turn = finished.turn;
        let summary =
            match cause {
                HardStopCause::RepairNoAction => {
                    let record = finished.repair_no_action.as_ref().expect(
                        "this cause comes from the runtime decision the record is built from",
                    );
                    trace.event(events::AGENT_VALIDATION_REPAIR_HARD_FAILED, record)?;
                    repair_hard_failure_summary(record)
                }
                HardStopCause::RepairDepth => repair_depth_failure_summary(
                    finished
                        .repair_depth
                        .as_ref()
                        .expect("this cause means the stream returned a depth record"),
                ),
                HardStopCause::ActionBoundary => {
                    let record = finished.action_boundary_no_action.as_ref().expect(
                        "this cause comes from the runtime decision the record is built from",
                    );
                    trace.event("agent.action_boundary.no_action", record)?;
                    trace.event(events::AGENT_ACTION_BOUNDARY_HARD_FAILED, record)?;
                    action_boundary_no_action_failure_summary(record)
                }
                HardStopCause::ThinkingOnly => {
                    self.trace_hidden_only_turn(finished, true)?;
                    let turns = finished.consecutive_hidden_only_turns;
                    let summary = hidden_only_no_action_hard_failure_summary(turn, turns);
                    trace.event(
                        "agent.turn.hidden_only_no_action_escalated",
                        serde_json::json!({
                            "turn": turn,
                            "consecutive_hidden_only_no_action_turns": turns,
                            "thinking_chars_this_turn": finished.thinking_chars,
                            "tool_calls_this_turn": finished.tool_calls,
                        }),
                    )?;
                    trace.event(
                        events::AGENT_TURN_HIDDEN_ONLY_NO_ACTION_HARD_FAILED,
                        serde_json::json!({
                            "turn": turn,
                            "consecutive_hidden_only_no_action_turns": turns,
                            "thinking_chars_this_turn": finished.thinking_chars,
                            "tool_calls_this_turn": finished.tool_calls,
                            "final_summary": summary,
                        }),
                    )?;
                    summary
                }
                HardStopCause::EmptyResponse => {
                    self.trace_empty_turn(finished, true)?;
                    let empty = finished.consecutive_empty_responses;
                    trace.event(
                        "agent.turn.empty_response_escalated",
                        serde_json::json!({
                            "turn": turn,
                            "consecutive_empty_responses": empty,
                        }),
                    )?;
                    let summary = empty_response_hard_failure_summary(turn, empty);
                    trace.event(
                        events::AGENT_TURN_EMPTY_RESPONSE_HARD_FAILED,
                        serde_json::json!({
                            "turn": turn,
                            "consecutive_empty_responses": empty,
                            "thinking_chars_this_turn": finished.thinking_chars,
                            "final_summary": summary,
                        }),
                    )?;
                    summary
                }
                HardStopCause::InspectionLoop
                | HardStopCause::NoContentStream
                | HardStopCause::IterationBudget => {
                    unreachable!("streams and the turn budget stop on these, not a finished turn")
                }
            };
        let outcome = hard_stop(cause, &summary);
        self.final_summary = summary;
        Ok(outcome)
    }

    /// Record why a turn needs another one and return the prompt for it.
    fn follow_up(&mut self, finished: &FinishedTurn, decision: TurnDecision) -> Result<String> {
        let PreparedRun {
            config,
            trace,
            profile,
            conversational,
            ..
        } = self.run;
        let (profile, conversational) = (*profile, *conversational);
        let turn = finished.turn;
        let constrained_repair_summary = || {
            format!("turn {turn} entered constrained validation repair after authoritative failure")
        };
        Ok(match decision {
            TurnDecision::PromptActionBoundary => {
                let record = finished.action_boundary_no_action.as_ref().expect(
                    "this decision comes from the runtime decision the record is built from",
                );
                trace.event("agent.action_boundary.no_action", record)?;
                self.final_summary = format!(
                    "turn {turn} action-boundary interrupt after hidden reasoning without required source progress or fresh validation"
                );
                trace.event("agent.action_boundary.prompted", &record.interrupt)?;
                action_boundary_interrupt_prompt(record)
            }
            TurnDecision::HandOffToRepair => {
                self.authoritative_repair = true;
                let removed_user_messages = prune_superseded_agent_loop_guidance(
                    &mut self.messages,
                    self.run.protected_users,
                );
                trace.event(
                    "agent.validation.constrained_handoff_context_pruned",
                    serde_json::json!({
                        "turn": turn,
                        "removed_user_messages": removed_user_messages,
                        "retained_initial_context": true,
                    }),
                )?;
                self.final_summary = constrained_repair_summary();
                validation_repair_prompt_for_profile(finished.active_repair(), profile)
            }
            TurnDecision::PromptConstrainedRepair { action_only } => {
                trace.event(
                    "agent.validation.repair_prompted",
                    serde_json::json!({
                        "turn": turn,
                        "tool_calls_this_turn": finished.tool_calls,
                        "policy": finished.policy,
                        "handoff_policy": config.repair_handoff_policy,
                        "priority": "authoritative_failed_probe",
                    }),
                )?;
                self.final_summary = constrained_repair_summary();
                if action_only {
                    trace.event(
                        "agent.validation.repair_action_only_scheduled",
                        serde_json::json!({
                            "turn": turn,
                            "next_turn": turn + 1,
                            "prior_thinking_chars": finished.thinking_chars,
                            "prior_hidden_reasoning_retained": false,
                            "next_reasoning_effort": ReasoningEffort::Disabled,
                            "reason": "bounded_repair_diagnosis_ended_without_action",
                        }),
                    )?;
                    validation_repair_action_only_prompt(finished.active_repair(), profile)
                } else {
                    validation_repair_prompt_for_profile(finished.active_repair(), profile)
                }
            }
            TurnDecision::RequireValidation => {
                self.trace_validation_required(finished)?;
                self.final_summary =
                    format!("turn {turn} modified files without follow-up validation");
                profile.post_write_validation_nudge(false)
            }
            TurnDecision::PromptRepairNoAction => {
                self.final_summary = repair_no_action_failure_summary(turn);
                validation_repair_no_action_prompt(finished.repair_no_action.as_ref().expect(
                    "this decision comes from the runtime decision the record is built from",
                ))
            }
            TurnDecision::PromptActionBoundaryInterrupt => {
                let interrupt = finished
                    .action_boundary_interrupt
                    .as_ref()
                    .expect("this decision means the turn was interrupted");
                self.final_summary = format!(
                    "turn {turn} action-boundary interrupt after hidden reasoning with no visible action"
                );
                trace.event("agent.action_boundary.prompted", interrupt)?;
                action_boundary_interrupt_prompt_for_interrupt(interrupt)
            }
            TurnDecision::PromptHiddenOnly => {
                self.trace_hidden_only_turn(finished, false)?;
                self.final_summary = format!(
                    "turn {turn} produced hidden reasoning but no source mutation, validation probe, or final text"
                );
                self.capture_reasoning_checkpoint(finished)?;
                if conversational {
                    "Your previous response contained thinking but no visible reply. Respond naturally to the user's message. Use tools only if the conversation calls for them, and explain any concrete blocker.".to_string()
                } else {
                    hidden_only_no_action_prompt(
                        finished.consecutive_hidden_only_turns,
                        finished.tool_calls,
                        finished.reasoning_checkpoint.as_ref(),
                    )
                }
            }
            TurnDecision::PromptAfterTools { .. } => {
                trace.event(
                    "agent.turn.tool_only_response",
                    serde_json::json!({
                        "turn": turn,
                        "tool_calls_this_turn": finished.tool_calls,
                        "policy": finished.policy,
                    }),
                )?;
                self.final_summary = format!("turn {turn} used tools but produced no final text");
                if let Some(validation) = &finished.passed_validation {
                    self.final_reply_prompt(finished, validation)?
                } else if conversational {
                    "You used tools but produced no visible reply. Respond to the user's message using the observations; do additional work only when the conversation calls for it.".to_string()
                } else {
                    "You used tools but produced no final text. Continue from the current project state. \
                     If validation passed, reply exactly DONE. If validation failed, fix the cause and validate again.".to_string()
                }
            }
            TurnDecision::PromptEmptyResponse => {
                self.trace_empty_turn(finished, false)?;
                if conversational {
                    "Your last response was empty. Answer the user's message naturally or explain what information you need. Tools and engineering work are not required for ordinary conversation.".to_string()
                } else {
                    empty_response_prompt(finished.consecutive_empty_responses)
                }
            }
            TurnDecision::Stop(_) | TurnDecision::CheckCompletion => {
                unreachable!("`run_turn` handles these before asking for a follow-up")
            }
        })
    }

    /// Decide whether visible text ends the run, and act on the answer.
    async fn check_completion(&mut self, finished: FinishedTurn) -> Result<Option<RunOutcome>> {
        let PreparedRun {
            config,
            input,
            baseline,
            trace,
            scope,
            profile,
            conversational,
            ..
        } = self.run;
        let turn = finished.turn;
        let policy = &finished.policy;
        self.final_summary.clone_from(&finished.response);
        let comparison =
            if needs_stash_check(&finished.response, *conversational, policy.total_tool_calls) {
                let current = crate::stash::capture_in(
                    self.run.io.project.commands.as_ref(),
                    &input.tool_root,
                )
                .await;
                let comparison = crate::stash::compare(&baseline.stash, &current);
                trace.event(
                    "agent.git_stash.completion_check",
                    serde_json::json!({
                        "turn": turn, "baseline": baseline.stash, "current": current,
                        "comparison": comparison, "done_allowed": !comparison.blocks_done(),
                    }),
                )?;
                Some(comparison)
            } else {
                None
            };
        let acceptance = config
            .acceptance_ledger
            .then(|| scope.acceptance_ledger_snapshot());
        let decision = decide_completion(&CompletionFacts {
            response: &finished.response,
            conversational: *conversational,
            stash: comparison.as_ref(),
            validation_required_after_write: policy.validation_required_after_write,
            probes_satisfied: scope.runtime_state_snapshot().requested_probes_satisfied(),
            requested_validation: &self.requested_validation_ledger,
            acceptance: acceptance.as_ref(),
            repair_active: policy.validation_repair.is_some(),
            validation_passed: finished.passed_validation.is_some(),
        });
        self.next_turn = decision.next_turn();
        let prompt = match decision {
            CompletionDecision::Finish { outcome, token } => {
                match token {
                    None => trace.event(
                        "session.reply.completed",
                        serde_json::json!({"turn": turn, "completion": "visible_conversation_reply"}),
                    )?,
                    Some(token) => {
                        let event = crate::runtime::RuntimeEvent::TerminalToken { token };
                        scope.observe_runtime(event.clone());
                        for legacy in crate::runtime_events::legacy_trace_events(&event) {
                            trace.event(legacy.kind, legacy.payload)?;
                        }
                    }
                }
                return Ok(Some(outcome));
            }
            CompletionDecision::Withhold { gate, detail } => {
                self.withheld = Some((gate, detail));
                match gate {
                    WithheldGate::Stash => {
                        let comparison = comparison
                            .as_ref()
                            .expect("only a stash comparison closes this gate");
                        trace.event(events::AGENT_GIT_STASH_DONE_REJECTED, comparison)?;
                        self.final_summary =
                            "FAIL unresolved Git stash state at completion".to_string();
                        comparison.prompt()
                    }
                    WithheldGate::Validation => {
                        self.trace_validation_required(&finished)?;
                        profile.post_write_validation_nudge(true)
                    }
                    WithheldGate::Probes => {
                        trace.event(
                            "agent.validation.done_rejected",
                            serde_json::json!({
                                "turn": turn,
                                "response": finished.response,
                                "ledger": self.requested_validation_ledger,
                            }),
                        )?;
                        done_rejected_prompt(&self.requested_validation_ledger)
                    }
                    WithheldGate::AcceptanceLedger => {
                        let acceptance = acceptance
                            .as_ref()
                            .expect("only an acceptance ledger closes this gate");
                        trace.event(
                            crate::runtime_events::ACCEPTANCE_LEDGER_DONE_REJECTED,
                            serde_json::json!({
                                "turn": turn,
                                "response": finished.response,
                                "ledger": acceptance,
                                "authority": "coverage_only",
                            }),
                        )?;
                        acceptance_ledger_done_rejected_prompt(acceptance)
                    }
                }
            }
            CompletionDecision::PromptFinalReply => self.final_reply_prompt(
                &finished,
                finished
                    .passed_validation
                    .as_ref()
                    .expect("this decision means the turn's validation passed"),
            )?,
            CompletionDecision::PromptRepair => {
                trace.event(
                    "agent.validation.repair_prompted",
                    serde_json::json!({
                        "turn": turn,
                        "tool_calls_this_turn": finished.tool_calls,
                        "policy": policy,
                    }),
                )?;
                match &finished.repair_no_action {
                    Some(record) => validation_repair_no_action_prompt(record),
                    None => {
                        validation_repair_prompt_for_profile(finished.active_repair(), *profile)
                    }
                }
            }
            CompletionDecision::Continue => {
                "Continue from the current experiment state. Use tools as needed. \
                 Run deterministic validation before replying DONE. Reply FAIL only if blocked."
                    .to_string()
            }
        };
        self.messages.push(LlmMessage::user(prompt));
        Ok(None)
    }

    /// Record that validation passed and ask only for the final reply.
    fn final_reply_prompt(
        &self,
        finished: &FinishedTurn,
        validation: &SuccessfulValidationSnapshot,
    ) -> Result<String> {
        let trace = &self.run.trace;
        trace.event(
            "agent.validation.success_terminal_prompted",
            serde_json::json!({
                "turn": finished.turn,
                "tool_calls_this_turn": finished.tool_calls,
                "validation": validation,
                "requested_validation_commands": &self.run.input.requested_validation_commands,
            }),
        )?;
        Ok(successful_validation_reply_prompt(validation, trace))
    }

    fn trace_validation_required(&self, finished: &FinishedTurn) -> Result<()> {
        self.run.trace.event(
            "agent.validation.required_after_edit",
            serde_json::json!({
                "turn": finished.turn,
                "tool_calls_this_turn": finished.tool_calls,
                "policy": finished.policy,
            }),
        )
    }

    fn trace_hidden_only_turn(
        &self,
        finished: &FinishedTurn,
        escalation_required: bool,
    ) -> Result<()> {
        let trace = &self.run.trace;
        let turns = finished.consecutive_hidden_only_turns;
        trace.event(
            "agent.turn.thinking_only_response",
            serde_json::json!({
                "turn": finished.turn,
                "thinking_chars_this_turn": finished.thinking_chars,
                "consecutive_empty_responses": finished.consecutive_empty_responses,
                "consecutive_hidden_only_no_action_turns": turns,
            }),
        )?;
        trace.event(
            "agent.turn.hidden_only_no_action",
            serde_json::json!({
                "turn": finished.turn,
                "thinking_chars_this_turn": finished.thinking_chars,
                "tool_calls_this_turn": finished.tool_calls,
                "wrote_this_turn": finished.wrote,
                "probed_this_turn": finished.probed,
                "consecutive_hidden_only_no_action_turns": turns,
                "escalation_required": escalation_required,
                "policy": finished.policy,
            }),
        )
    }

    fn trace_empty_turn(&self, finished: &FinishedTurn, escalation_required: bool) -> Result<()> {
        if finished.thinking_chars > 0 {
            self.run.trace.event(
                "agent.turn.thinking_only_response",
                serde_json::json!({
                    "turn": finished.turn,
                    "thinking_chars_this_turn": finished.thinking_chars,
                    "consecutive_empty_responses": finished.consecutive_empty_responses,
                }),
            )?;
        }
        self.run.trace.event(
            "agent.turn.empty_response",
            serde_json::json!({
                "turn": finished.turn,
                "thinking_chars_this_turn": finished.thinking_chars,
                "consecutive_empty_responses": finished.consecutive_empty_responses,
                "escalation_required": escalation_required,
            }),
        )
    }

    /// Record the retained reasoning the next turn will carry.
    fn capture_reasoning_checkpoint(&mut self, finished: &FinishedTurn) -> Result<()> {
        let Some(checkpoint) = &finished.reasoning_checkpoint else {
            return Ok(());
        };
        let metadata = serde_json::json!({
            "source_turn": finished.turn,
            "total_thinking_chars": checkpoint.total_thinking_chars,
            "retained_chars": checkpoint.retained_tail.len(),
            "retained_estimated_tokens": estimate_tokens(checkpoint.retained_tail.len()),
            "omitted_prefix_chars": checkpoint.omitted_prefix_chars,
            "retained_sha256": checkpoint.retained_sha256,
            "removed_consumed_checkpoints": finished.consumed_reasoning_checkpoints,
            "authority": "self_generated_continuity_only",
            "reasoning_disabled_next_turn": false,
            "tool_surface_narrowed_next_turn": false,
        });
        self.run.trace.event(
            crate::runtime_events::AGENT_REASONING_CHECKPOINT_CAPTURED,
            &metadata,
        )?;
        self.pending_checkpoint_delivery = Some(metadata);
        Ok(())
    }
}

/// Every declared check, for the run report: each declared probe in contract
/// order, then each requested validation command the task text asked for.
///
/// The runtime state is the authority for declared probes, because the probe
/// gate reads it: where the ledger and the runtime state disagree about a
/// probe id, the runtime state wins and the ledger entry is not listed. A
/// probe that passed before a later source change is stale, as the gate sees
/// it.
fn declared_checks(
    probes: &[crate::contract::Probe],
    state: &crate::runtime::RuntimeState,
    ledger: &RequestedValidationLedger,
) -> Vec<crate::run_report::DeclaredCheck> {
    use crate::run_report::{CheckStatus, DeclaredCheck};
    use crate::runtime::ProbeStatus;
    let declared = state.requested_probes.iter().map(|probe| {
        let command = probes
            .iter()
            .find(|declared| declared.id == probe.id)
            .map(|declared| match &declared.assertion {
                Some(crate::contract::FileAssertion::FileTextEquals { path, .. }) => {
                    format!("file_text_equals {path}")
                }
                None => declared.command.clone(),
            })
            .unwrap_or_default();
        let status = match probe.status {
            ProbeStatus::Pending => CheckStatus::NotRun,
            ProbeStatus::Passed if probe.mutation_epoch != Some(state.mutation_epoch) => {
                CheckStatus::Stale
            }
            ProbeStatus::Passed => CheckStatus::Passed,
            ProbeStatus::Failed => CheckStatus::Failed,
            ProbeStatus::Stale => CheckStatus::Stale,
        };
        DeclaredCheck {
            probe_id: Some(probe.id.clone()),
            command,
            status,
            exit_code: probe.status_code,
        }
    });
    let requested = ledger
        .entries
        .iter()
        .filter(|entry| entry.probe_id.is_none())
        .map(|entry| DeclaredCheck {
            probe_id: None,
            command: entry.command.clone(),
            status: match entry.status {
                RequestedValidationStatus::Pending => CheckStatus::NotRun,
                RequestedValidationStatus::Passed => CheckStatus::Passed,
                RequestedValidationStatus::Failed => CheckStatus::Failed,
                RequestedValidationStatus::Stale => CheckStatus::Stale,
            },
            exit_code: entry.status_code,
        });
    declared.chain(requested).collect()
}

/// A path the harness writes, canonical where it exists (or where its
/// directory does), so a project snapshot can skip it.
fn harness_path(files: &dyn ProjectFiles, path: &Path) -> PathBuf {
    files.canonicalize(path).unwrap_or_else(|_| {
        let parent = path.parent().map(|parent| files.canonicalize(parent));
        match (parent, path.file_name()) {
            (Some(Ok(parent)), Some(name)) => parent.join(name),
            _ => path.to_path_buf(),
        }
    })
}

/// Walk the project off the async runtime; an error becomes its reason.
async fn workspace_snapshot(
    scope: ToolScope,
    excluded: Vec<PathBuf>,
) -> crate::run_report::Snapshot<FileFingerprint> {
    tokio::task::spawn_blocking(move || scope.workspace_snapshot(&excluded))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("{error:#}"))
}

fn hard_stop(cause: HardStopCause, detail: &str) -> RunOutcome {
    RunOutcome::HardStop {
        cause,
        detail: detail.to_string(),
    }
}

/// A hard stop raised inside a stream: the error keeps the summary as its
/// cause and carries the outcome for the command line to classify.
fn hard_stop_error(cause: HardStopCause, summary: String) -> anyhow::Error {
    anyhow::anyhow!("{summary}").context(hard_stop(cause, &summary))
}

fn trace_run_failed(
    trace: &TraceRecorder,
    phase: &str,
    turn: Option<usize>,
    error: &anyhow::Error,
    config: &AgentRunConfig,
    tool_root: &Path,
    goal_file: &Path,
) -> Result<()> {
    trace.event(
        events::RUN_FAILED,
        serde_json::json!({
            "phase": phase,
            "turn": turn,
            "error": error.to_string(),
            // The typed outcome when the error carries one (a hard stop
            // raised inside a model stream), so readers need not parse
            // `error`; absent for provider and environment errors.
            "outcome": error.downcast_ref::<RunOutcome>(),
            "model": &config.model,
            "experiment_dir": &config.experiment_dir,
            "tool_root": tool_root,
            "goal_file": goal_file,
        }),
    )
}

fn is_done_response(response: &str) -> bool {
    crate::runtime::terminal_token(response) == Some(crate::runtime::TerminalToken::Done)
}

fn is_fail_response(response: &str) -> bool {
    crate::runtime::terminal_token(response) == Some(crate::runtime::TerminalToken::Fail)
}

fn canonicalize_goal(
    files: &dyn ProjectFiles,
    experiment_dir: &Path,
    goal_file: &Path,
) -> Result<PathBuf> {
    let candidate = if goal_file.is_absolute() {
        goal_file.to_path_buf()
    } else {
        experiment_dir.join(goal_file)
    };
    let canonical = files
        .canonicalize(&candidate)
        .with_context(|| format!("canonicalizing goal file {}", candidate.display()))?;
    if !canonical.starts_with(experiment_dir) {
        anyhow::bail!("goal file must be inside experiment dir");
    }
    Ok(canonical)
}

struct StreamResponseRequest<'a, G: LlmGateway + ?Sized> {
    provider: Provider,
    gateway: &'a G,
    model: &'a str,
    messages: &'a [LlmMessage],
    tools: &'a [Box<dyn LlmTool>],
    completion_config: CompletionConfig,
    context_window_tokens: Option<usize>,
    packet_type: &'a str,
    limits: StreamLimits,
    repair_handoff_policy: RepairHandoffPolicy,
    validation_repair_active: bool,
    transcript_policy: TranscriptPolicy,
    progress: &'a dyn ProgressSource,
    trace: &'a TraceRecorder,
    turn: usize,
    requested_validation_commands: &'a [String],
    requested_validation_pending_after_write: bool,
    requested_validation_ledger: RequestedValidationLedger,
    /// Nested project guidance to show when the model first works in its
    /// directory. `None` outside everyday runs.
    nested_guidance: Option<&'a crate::guidance::NestedGuidance>,
}

#[derive(Debug)]
struct StreamResponseResult {
    response: String,
    messages: Vec<LlmMessage>,
    thinking_chars: usize,
    reasoning_checkpoint: Option<ReasoningCheckpoint>,
    repair_no_content_interrupted: bool,
    action_boundary_interrupted: Option<ActionBoundaryInterrupt>,
    repair_depth_hard_stop: Option<RepairDepthDecision>,
    authoritative_constrained_handoff_required: bool,
    requested_validation_ledger: RequestedValidationLedger,
}

#[derive(Debug, Clone, Serialize)]
struct ActionBoundaryInterrupt {
    turn: usize,
    llm_call_depth: usize,
    call_thinking_chars: usize,
    call_thinking_estimated_tokens: usize,
    action_boundary_interrupt_tokens: usize,
    action_intent_hits: usize,
    hit_limit: usize,
    latest_preview: String,
}

#[derive(Debug, Clone, Serialize)]
struct ActionBoundaryNoActionDecision {
    turn: usize,
    tool_calls_this_turn: usize,
    consecutive_no_action_turns: usize,
    escalation_required: bool,
    interrupt: ActionBoundaryInterrupt,
    total_write_operations_before_turn: usize,
    total_write_operations_after_turn: usize,
    total_shell_probes_before_turn: usize,
    total_shell_probes_after_turn: usize,
    validation_required_after_turn: bool,
}

impl ActionBoundaryNoActionDecision {
    fn new(
        judged: &JudgedTurn<'_>,
        no_action: NoAction,
        interrupt: ActionBoundaryInterrupt,
    ) -> Self {
        let JudgedTurn {
            turn,
            activity,
            before,
            after,
            runtime,
        } = judged;
        Self {
            turn: *turn,
            tool_calls_this_turn: activity.tool_calls,
            consecutive_no_action_turns: runtime.consecutive_action_boundary_no_action_turns,
            escalation_required: no_action == NoAction::HardStop,
            interrupt,
            total_write_operations_before_turn: before.total_write_operations,
            total_write_operations_after_turn: after.total_write_operations,
            total_shell_probes_before_turn: before.total_shell_probes,
            total_shell_probes_after_turn: after.total_shell_probes,
            validation_required_after_turn: after.validation_required_after_write,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct RepairNoActionDecision {
    turn: usize,
    tool_calls_this_turn: usize,
    reason: RepairNoActionReason,
    consecutive_no_action_turns: usize,
    escalation_required: bool,
    active_repair: ValidationRepairSnapshot,
    validation_repair_read_paths: BTreeMap<String, usize>,
    total_write_operations_before_turn: usize,
    total_write_operations_after_turn: usize,
    total_shell_probes_before_turn: usize,
    total_shell_probes_after_turn: usize,
}

impl RepairNoActionDecision {
    fn new(judged: &JudgedTurn<'_>, no_action: NoAction, no_content_interrupted: bool) -> Self {
        let JudgedTurn {
            turn,
            activity,
            before,
            after,
            runtime,
        } = judged;
        Self {
            turn: *turn,
            tool_calls_this_turn: activity.tool_calls,
            reason: if no_content_interrupted {
                RepairNoActionReason::NoContentInterrupted
            } else {
                RepairNoActionReason::NoRepairAction
            },
            consecutive_no_action_turns: runtime.consecutive_repair_no_action_turns,
            escalation_required: no_action == NoAction::HardStop,
            active_repair: after
                .validation_repair
                .clone()
                .expect("the runtime counts repair turns only while a repair is active"),
            validation_repair_read_paths: after.validation_repair_read_paths.clone(),
            total_write_operations_before_turn: before.total_write_operations,
            total_write_operations_after_turn: after.total_write_operations,
            total_shell_probes_before_turn: before.total_shell_probes,
            total_shell_probes_after_turn: after.total_shell_probes,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum RepairNoActionReason {
    NoRepairAction,
    NoContentInterrupted,
}

#[derive(Debug, Clone, Serialize)]
struct RepairDepthDecision {
    turn: usize,
    llm_call_depth: usize,
    reason: RepairDepthReason,
    limit: usize,
    estimated_tokens: usize,
    context_window_tokens: Option<usize>,
    utilization: Option<f64>,
    pressure_band: &'static str,
    message_count: usize,
    max_model_interactions: usize,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum RepairDepthReason {
    MaxLlmCallDepth,
    RedContextAfterRepairAction,
}

/// Run one turn: model calls and the tool rounds they ask for, until the
/// model stops calling tools or a policy ends the turn.
async fn stream_response<G: LlmGateway + ?Sized>(
    request: StreamResponseRequest<'_, G>,
) -> Result<StreamResponseResult> {
    let StreamResponseRequest {
        trace,
        turn,
        tools,
        context_window_tokens,
        transcript_policy,
        ..
    } = request;
    let completion_config = &request.completion_config;
    trace.event(
        "agent.stream.started",
        serde_json::json!({
            "turn": turn,
        }),
    )?;
    let context = StreamContext {
        request: &request,
        profile: crate::profile::profile_by_ref(&request.requested_validation_ledger.profile)?,
        correlation_id: stream_correlation_id(turn, request.progress.now()),
    };
    let mut messages = request.messages.to_vec();
    let mut stream = TurnStream::default();
    let mut rounds = ToolRoundState::new(
        request.requested_validation_commands,
        request.repair_handoff_policy.is_constrained(),
        request.requested_validation_ledger.clone(),
        request.requested_validation_pending_after_write,
        request.validation_repair_active,
    );
    let mut inspections = InspectionLoopTracker::default();
    let mut previous_call_total_chars = None;

    for depth in 0..completion_config.max_tool_iterations {
        let active_tools = if rounds.final_response_only() {
            &[]
        } else {
            tools
        };
        let ledger = context_assembly_ledger(ContextAssemblyInput {
            model: request.model,
            turn,
            llm_call_depth: depth,
            messages: &messages,
            tools: active_tools,
            completion_config,
            context_window_tokens,
            previous_call_total_chars,
            transcript_policy,
        });
        previous_call_total_chars = ledger.total_chars();
        let mut ledger_record = serde_json::to_value(&ledger)?;
        if let Some(residency) = trace.residency() {
            residency.annotate_ledger(&mut ledger_record, &messages, active_tools, turn);
        }
        trace.value_event(events::LLM_CONTEXT_ASSEMBLY_LEDGER, ledger_record)?;
        if let Some(decision) = repair_depth_decision(rounds.repair_active(), &ledger) {
            trace.event(events::AGENT_VALIDATION_REPAIR_DEPTH_HARD_FAILED, &decision)?;
            trace_stream_finished(trace, turn, &stream.totals, depth, Some(&decision))?;
            return Ok(stream.into_result(messages, rounds.into_ledger(), Some(decision), false));
        }

        let call = ModelCall {
            depth,
            messages: &messages,
            tools: active_tools,
            pressure_band: ledger.pressure_band,
            validation_repair_active: rounds.repair_active(),
        };
        let outcome = consume_model_call(&context, &call, &mut stream).await?;

        if outcome.tool_calls.is_empty() {
            if !outcome.interrupted
                && (!outcome.content.is_empty() || !outcome.reasoning.is_empty())
            {
                let mut assistant = LlmMessage::assistant(outcome.content);
                assistant.reasoning_content =
                    (!outcome.reasoning.is_empty()).then_some(outcome.reasoning);
                messages.push(assistant);
            }
            trace.conversation_checkpoint(&messages);
            trace_stream_finished(trace, turn, &stream.totals, depth + 1, None)?;
            return Ok(stream.into_result(messages, rounds.into_ledger(), None, false));
        }

        let tool_call_count = outcome.tool_calls.len();
        run_tool_round(
            &context,
            depth,
            active_tools,
            outcome,
            &mut messages,
            &mut rounds,
            &mut inspections,
        )
        .await?;
        coalesce_retained_file_observations(
            &mut messages,
            trace,
            turn,
            depth,
            context_window_tokens.unwrap_or_else(|| requested_num_ctx(completion_config)),
        )?;
        compact_retained_tool_results(
            &mut messages,
            active_tools,
            trace,
            turn,
            depth,
            transcript_policy,
            context_window_tokens,
        )?;
        trace.conversation_checkpoint(&messages);
        if rounds.handoff_required() {
            trace.event(
                "agent.validation.constrained_handoff_started",
                serde_json::json!({
                    "turn": turn,
                    "llm_call_depth": depth,
                    "response_chars": stream.response.len(),
                    "tool_call_count": tool_call_count,
                }),
            )?;
            return Ok(stream.into_result(messages, rounds.into_ledger(), None, true));
        }
    }

    anyhow::bail!(
        "Maximum model interactions exceeded: limit {}",
        completion_config.max_tool_iterations
    )
}

fn trace_stream_finished(
    trace: &TraceRecorder,
    turn: usize,
    totals: &TurnTotals,
    llm_call_count: usize,
    repair_depth_hard_stop: Option<&RepairDepthDecision>,
) -> Result<()> {
    let mut payload = serde_json::json!({
        "turn": turn,
        "chunks": totals.content_chunks,
        "chars": totals.content_chars,
        "thinking_chunks": totals.thinking_chunks,
        "thinking_chars": totals.thinking_chars,
        "llm_call_count": llm_call_count,
    });
    if let Some(decision) = repair_depth_hard_stop {
        payload["repair_depth_hard_stop"] = serde_json::to_value(decision)?;
    }
    trace.event("agent.stream.finished", payload)
}

/// Run the tools one response asked for and append the request, each result
/// and any nested guidance to the messages.
async fn run_tool_round<G: LlmGateway + ?Sized>(
    context: &StreamContext<'_, G>,
    depth: usize,
    tools: &[Box<dyn LlmTool>],
    outcome: CallOutcome,
    messages: &mut Vec<LlmMessage>,
    rounds: &mut ToolRoundState<'_>,
    inspections: &mut InspectionLoopTracker,
) -> Result<()> {
    let StreamResponseRequest {
        trace,
        turn,
        requested_validation_commands,
        nested_guidance,
        ..
    } = *context.request;
    let StreamContext {
        profile,
        correlation_id,
        ..
    } = context;
    let CallOutcome {
        content,
        reasoning,
        tool_calls,
        interrupted,
    } = outcome;
    let assistant_message = LlmMessage {
        role: MessageRole::Assistant,
        content: Some(content),
        tool_calls: Some(tool_calls.clone()),
        image_paths: None,
        reasoning_content: (!interrupted && !reasoning.is_empty()).then_some(reasoning),
        native_items: None,
    };
    let assistant_chars = message_chars(&assistant_message);
    messages.push(assistant_message);
    trace.event(
        events::LLM_CONTEXT_ASSEMBLY_APPENDED,
        serde_json::json!({
            "turn": turn,
            "llm_call_depth": depth,
            "component": "assistant_tool_request",
            "reason": "retained model tool request so the next LLM call can see which tools were requested",
            "message_chars": assistant_chars,
            "estimated_tokens": estimate_tokens(assistant_chars),
            "message_count_after_append": messages.len(),
        }),
    )?;

    let mut atomic_line_range_results =
        run_response_atomic_line_mutation_batches(&tool_calls, tools, correlation_id).await;
    rounds.begin_round();
    for (call_index, call) in tool_calls.iter().enumerate() {
        let tool_result = match atomic_line_range_results.remove(&call_index) {
            Some(result) => result,
            None => run_tool_call(call, tools, correlation_id).await,
        };
        let tool_message = LlmMessage {
            role: MessageRole::Tool,
            content: Some(tool_result.content.clone()),
            tool_calls: Some(vec![call.clone()]),
            image_paths: None,
            reasoning_content: None,
            native_items: None,
        };
        let tool_message_chars = message_chars(&tool_message);
        messages.push(tool_message);
        trace.event(
            events::LLM_CONTEXT_ASSEMBLY_APPENDED,
            serde_json::json!({
                "turn": turn,
                "llm_call_depth": depth,
                "component": "tool_result",
                "reason": "retained raw tool result for the next in-turn LLM call",
                "tool_call_id": &call.id,
                "tool_name": &call.name,
                "ok": tool_result.ok,
                "duration_ms": tool_result.duration_ms,
                "content_chars": tool_result.content.len(),
                "content_estimated_tokens": estimate_tokens(tool_result.content.len()),
                "message_chars": tool_message_chars,
                "estimated_tokens": estimate_tokens(tool_message_chars),
                "message_count_after_append": messages.len(),
            }),
        )?;
        trace.tool_finished(call, tool_result.ok, &tool_result.content);
        if let Some(decision) = inspections.observe(turn, depth, call, &tool_result, *profile) {
            trace.event(events::AGENT_INSPECTION_LOOP_HARD_FAILED, &decision)?;
            return Err(hard_stop_error(
                HardStopCause::InspectionLoop,
                inspection_loop_failure_summary(&decision),
            ));
        }
        let observation = rounds.observe(ToolResultFacts {
            result: &tool_result,
            source_edit: is_meaningful_source_edit(call, &tool_result, *profile),
            declared_probe: call.name == "execute_probe",
        });
        if let Some(ledger_observation) = &observation.ledger {
            trace.event(
                "agent.validation.ledger_observed",
                serde_json::json!({
                    "turn": turn,
                    "llm_call_depth": depth,
                    "tool_call_id": &call.id,
                    "tool_name": &call.name,
                    "observation": ledger_observation,
                    "ledger": rounds.ledger(),
                }),
            )?;
        }
        if observation.handoff_required {
            trace.event(
                "agent.validation.constrained_handoff_required",
                serde_json::json!({
                    "turn": turn,
                    "llm_call_depth": depth,
                    "tool_call_id": &call.id,
                    "tool_name": &call.name,
                    "next_policy": "end_in_flight_turn_and_prompt_repair",
                }),
            )?;
        }
        if let Some(validation) = &observation.ending_validation {
            trace.event(
                "agent.validation.success_terminal_prompted",
                serde_json::json!({
                    "turn": turn,
                    "llm_call_depth": depth,
                    "tool_call_id": &call.id,
                    "tool_name": &call.name,
                    "validation": validation,
                    "requested_validation_commands": requested_validation_commands,
                    "scope": "in_turn",
                }),
            )?;
            messages.push(LlmMessage::user(successful_validation_reply_prompt(
                validation, trace,
            )));
        }
    }
    if let Some(nested) = nested_guidance {
        let arguments: Vec<_> = tool_calls.iter().map(|call| &call.arguments).collect();
        if let Some(residency) = trace.residency() {
            residency.reference_tool_calls(trace, &arguments, turn)?;
        }
        for file in nested.take_for(&arguments) {
            let message = crate::guidance::nested_message(&file);
            trace.event(
                events::CONTEXT_GUIDANCE_NESTED_INJECTED,
                serde_json::json!({
                    "turn": turn,
                    "llm_call_depth": depth,
                    "path": &file.shown,
                    "applies_to": match &file.scope {
                        crate::guidance::Scope::Nested { directory } => directory.as_str(),
                        _ => ".",
                    },
                    "sha256": &file.sha256,
                    "chars": message.chars().count(),
                }),
            )?;
            if let Some(residency) = trace.residency() {
                residency.activate_nested(trace, &file, &message, turn)?;
            }
            messages.push(LlmMessage::user(message));
        }
    }
    trace.conversation_checkpoint(messages);
    Ok(())
}

/// The `agent.context.turn_pressure` record: what the turn's tool results
/// added to the context and what the run's have added so far.
fn turn_pressure_payload(
    turn: usize,
    activity: TurnActivity,
    policy: &ToolPolicySnapshot,
    thinking_chars: usize,
) -> serde_json::Value {
    serde_json::json!({
        "turn": turn,
        "tool_calls_this_turn": activity.tool_calls,
        "tool_result_chars_this_turn": activity.tool_result_chars,
        "tool_result_estimated_tokens_this_turn": estimate_tokens(activity.tool_result_chars),
        "cumulative_tool_result_chars": policy.total_tool_result_chars,
        "cumulative_tool_result_estimated_tokens": policy.total_tool_result_estimated_tokens,
        "max_tool_result_chars": policy.max_tool_result_chars,
        "max_tool_result_estimated_tokens": policy.max_tool_result_estimated_tokens,
        "max_tool_result_kind": policy.max_tool_result_kind,
        "tool_result_chars_by_kind": policy.tool_result_chars_by_kind,
        "thinking_chars_this_turn": thinking_chars,
    })
}

fn stream_correlation_id(turn: usize, now: jiff::Timestamp) -> String {
    format!("harness-turn-{turn}-{}", now.as_millisecond())
}

fn prune_superseded_agent_loop_guidance(
    messages: &mut Vec<LlmMessage>,
    protected_users: usize,
) -> usize {
    let mut users_retained = 0;
    let before = messages.len();
    messages.retain(|message| {
        if message.role != MessageRole::User {
            return true;
        }
        if users_retained < protected_users {
            users_retained += 1;
            return true;
        }
        false
    });
    before - messages.len()
}

fn repair_depth_decision(
    validation_repair_active: bool,
    ledger: &ContextAssemblyLedger,
) -> Option<RepairDepthDecision> {
    if !validation_repair_active {
        return None;
    }

    let reason = if ledger.llm_call_depth >= MAX_VALIDATION_REPAIR_LLM_CALL_DEPTH {
        Some(RepairDepthReason::MaxLlmCallDepth)
    } else if ledger.llm_call_depth > 0 && ledger.pressure_band == "red" {
        Some(RepairDepthReason::RedContextAfterRepairAction)
    } else {
        None
    }?;
    let runtime_reason = match reason {
        RepairDepthReason::MaxLlmCallDepth => crate::runtime::RepairDepthReason::MaxLlmCallDepth,
        RepairDepthReason::RedContextAfterRepairAction => {
            crate::runtime::RepairDepthReason::RedContextAfterRepairAction
        }
    };
    let event = crate::runtime::RuntimeEvent::RepairDepthExceeded {
        turn: ledger.turn,
        reason: runtime_reason,
    };
    if !matches!(
        crate::runtime::RuntimePolicy.decide(&crate::runtime::RuntimeState::default(), &event),
        crate::runtime::RuntimeDecision::HardStopRepairDepth { .. }
    ) {
        return None;
    }

    Some(RepairDepthDecision {
        turn: ledger.turn,
        llm_call_depth: ledger.llm_call_depth,
        reason,
        limit: MAX_VALIDATION_REPAIR_LLM_CALL_DEPTH,
        estimated_tokens: ledger.estimated_tokens,
        context_window_tokens: ledger.context_window_tokens,
        utilization: ledger.utilization,
        pressure_band: ledger.pressure_band,
        message_count: ledger.message_count,
        max_model_interactions: ledger.max_model_interactions,
    })
}

#[cfg(test)]
mod tests {
    use super::model_call::action_intent_signal_for_profile;
    use super::runner_activity::RunnerActivitySample;
    use super::stream_events::RESPONSE_TOOL_CALL_ARGUMENT_MAX_CHARS;
    use super::stream_policy::{
        ACTION_BOUNDARY_INTENT_HIT_GAP_TOKENS, DEFAULT_PROGRESS_STATUS_INTERVAL_SECONDS,
        ModelProgressState, NO_ASSISTANT_CONTENT_OUTPUT_MULTIPLIER,
        REPAIR_NO_CONTENT_PROGRESS_FRAME_LIMIT, STALLED_CONFIRMATION_CHECKS,
        classify_model_progress,
    };
    use super::throughput::{ThroughputSample, host_signature, throughput_record};
    use super::tool_calls::ToolCallRunResult;
    use super::validation_ledger::RequestedValidationEntry;
    use super::*;
    use crate::project_io::memory::{MemoryProject, Reply};
    use crate::sha256::sha256_hex;
    use async_trait::async_trait;
    use futures::stream;
    use mojentic::llm::gateway::{StreamChunk, StreamMetrics};
    use mojentic::llm::models::{LlmGatewayResponse, LlmToolCall};
    use mojentic::llm::tools::{FunctionDescriptor, ToolDescriptor, ToolRunCtx};
    use serde_json::{Value, json};
    use std::collections::{HashMap, VecDeque};
    use std::pin::Pin;
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;

    #[test]
    fn declared_checks_follow_the_runtime_state_and_a_passed_probe_from_an_older_epoch_is_stale() {
        use crate::run_report::CheckStatus;
        use crate::runtime::{ProbeStatus, RequestedProbeState, RuntimeState};
        let probes = vec![
            crate::contract::Probe::command("test", "cargo test"),
            crate::contract::Probe::file_text_equals("greeting", "greeting.txt", "Hello\n"),
            crate::contract::Probe::command("lint", "cargo clippy"),
        ];
        let mut state = RuntimeState::new(vec!["test".into(), "greeting".into(), "lint".into()]);
        state.mutation_epoch = 2;
        let probe = |id: &str, status, code, epoch| RequestedProbeState {
            id: id.into(),
            status,
            observed_command: None,
            status_code: code,
            mutation_epoch: epoch,
        };
        state.requested_probes = vec![
            probe("test", ProbeStatus::Passed, Some(0), Some(1)),
            probe("greeting", ProbeStatus::Pending, None, None),
            probe("lint", ProbeStatus::Passed, Some(0), Some(2)),
        ];
        // The ledger still says `test` passed and adds a requested command;
        // the runtime state wins for probes.
        let mut ledger = RequestedValidationLedger::new_for_probes(
            &probes,
            crate::profile::ProfileRef::default(),
        );
        ledger.entries[0].status = RequestedValidationStatus::Passed;
        ledger.entries.push(RequestedValidationEntry {
            probe_id: None,
            command: "make check".into(),
            status: RequestedValidationStatus::Failed,
            observed_command: None,
            status_code: Some(2),
            generation: None,
        });
        let checks = declared_checks(&probes, &state, &ledger);
        let summary: Vec<_> = checks
            .iter()
            .map(|check| {
                (
                    check.probe_id.as_deref(),
                    check.command.as_str(),
                    check.status,
                    check.exit_code,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                (Some("test"), "cargo test", CheckStatus::Stale, Some(0)),
                (
                    Some("greeting"),
                    "file_text_equals greeting.txt",
                    CheckStatus::NotRun,
                    None
                ),
                (Some("lint"), "cargo clippy", CheckStatus::Passed, Some(0)),
                (None, "make check", CheckStatus::Failed, Some(2)),
            ]
        );
    }

    fn is_terminal_response(response: &str) -> bool {
        crate::runtime::terminal_token(response).is_some()
    }

    #[test]
    fn conversation_tasks_survive_repair_pruning_and_checkpoint_cleanup() {
        let mut messages = vec![
            LlmMessage::system("system"),
            LlmMessage::user("old task"),
            LlmMessage::assistant("old answer"),
            LlmMessage::user("new task"),
            LlmMessage::user("automatic repair instruction"),
        ];
        assert_eq!(prune_superseded_agent_loop_guidance(&mut messages, 2), 1);
        assert_eq!(
            messages.last().unwrap().content.as_deref(),
            Some("new task")
        );
        messages[3] = LlmMessage::user(format!("Task quoting {REASONING_CHECKPOINT_PREFIX}"));
        messages.push(LlmMessage::user(format!(
            "{REASONING_CHECKPOINT_PREFIX} generated tail"
        )));
        assert_eq!(
            remove_prior_reasoning_checkpoints_preserving(&mut messages, 2),
            1
        );
        assert_eq!(messages.len(), 4);
        // Single-run repair still keeps exactly its original first task.
        assert_eq!(prune_superseded_agent_loop_guidance(&mut messages, 1), 1);
        assert_eq!(messages[1].content.as_deref(), Some("old task"));
    }

    #[test]
    fn reasoning_interruption_defaults_are_disabled() {
        assert_eq!(default_expected_output_tokens("multi-file-edit"), 4_096);
        assert_eq!(default_expected_output_tokens("multi-file-patch"), 4_096);
        assert_eq!(default_max_thinking_only_tokens(4_096, None), 0);
        assert_eq!(default_max_thinking_only_tokens(4_096, Some(32_768)), 0);
        assert_eq!(default_max_thinking_only_tokens(4_096, Some(8_000)), 0);
        assert_eq!(default_max_thinking_only_tokens(4_096, Some(0)), 0);
    }

    #[test]
    fn repair_reasoning_interruption_is_disabled_by_default() {
        assert_eq!(default_repair_exit_thinking_tokens(), 0);
    }

    #[test]
    fn resolved_profile_controls_action_and_mutation_classification() {
        let coding = crate::profile::default_profile();
        let text = crate::profile::profile_by_ref(&crate::profile::ProfileRef {
            id: crate::profile::text_transform::TEXT_TRANSFORM_PROFILE_ID.into(),
            version: crate::profile::text_transform::TEXT_TRANSFORM_PROFILE_VERSION.into(),
        })
        .unwrap();
        assert!(!action_intent_signal_for_profile(
            "I will execute assertion now.",
            coding
        ));
        assert!(action_intent_signal_for_profile(
            "I will execute assertion now.",
            text
        ));
        let call = LlmToolCall {
            id: Some("write".into()),
            name: "write_file".into(),
            arguments: HashMap::from([("path".into(), json!("brief.md"))]),
        };
        let result = ToolCallRunResult {
            ok: true,
            content: "{}".into(),
            duration_ms: 0,
        };
        assert!(!is_meaningful_source_edit(&call, &result, coding));
        assert!(is_meaningful_source_edit(&call, &result, text));
    }

    #[test]
    fn gpu_activity_keeps_quiet_runner_progress_unknown() {
        let activity = RunnerActivitySample {
            source: "test".to_string(),
            process_active: Some(true),
            model_loaded: Some(true),
            accelerator_resident: Some(true),
            accelerator_label: Some("100% GPU".to_string()),
            gpu_utilization_percent: None,
            raw_summary: Some("model 100% GPU".to_string()),
            error: None,
        };

        let state = classify_model_progress(
            ModelProgressState::WaitingForFirstToken,
            Duration::from_secs(10_000),
            Duration::from_secs(10_000),
            30.0,
            Some(&activity),
            STALLED_CONFIRMATION_CHECKS,
        );

        assert_eq!(state, ModelProgressState::ProgressUnknown);
    }

    fn inactive_runner() -> RunnerActivitySample {
        RunnerActivitySample {
            source: "test reliable activity channels".to_string(),
            process_active: Some(false),
            model_loaded: Some(false),
            accelerator_resident: Some(false),
            accelerator_label: None,
            gpu_utilization_percent: Some(0.0),
            raw_summary: None,
            error: None,
        }
    }

    #[test]
    fn unknown_or_incomplete_activity_never_authorizes_stall() {
        let mut incomplete = inactive_runner();
        incomplete.gpu_utilization_percent = None;
        let mut failed = inactive_runner();
        failed.error = Some("telemetry unavailable".to_string());
        let unknown = RunnerActivitySample {
            process_active: None,
            model_loaded: None,
            accelerator_resident: None,
            gpu_utilization_percent: None,
            ..inactive_runner()
        };
        for activity in [None, Some(&unknown), Some(&incomplete), Some(&failed)] {
            assert_eq!(
                classify_model_progress(
                    ModelProgressState::Generating,
                    Duration::from_secs(10_000),
                    Duration::from_secs(10_000),
                    30.0,
                    activity,
                    STALLED_CONFIRMATION_CHECKS,
                ),
                ModelProgressState::ProgressUnknown
            );
        }
    }

    #[test]
    fn quiet_runner_requires_repeated_checks_before_stalled() {
        let inactive = inactive_runner();
        let first_check = classify_model_progress(
            ModelProgressState::WaitingForFirstToken,
            Duration::from_secs(90),
            Duration::from_secs(90),
            30.0,
            Some(&inactive),
            0,
        );
        let second_check = classify_model_progress(
            first_check,
            Duration::from_secs(120),
            Duration::from_secs(120),
            30.0,
            Some(&inactive),
            1,
        );
        assert_eq!(first_check, ModelProgressState::PossiblyStalled);
        assert_eq!(second_check, ModelProgressState::Stalled);
        assert_eq!(
            classify_model_progress(
                first_check,
                Duration::from_secs(120),
                Duration::from_secs(120),
                30.0,
                None,
                1
            ),
            ModelProgressState::ProgressUnknown
        );
    }

    #[test]
    fn recent_stream_progress_prevents_projected_allowance_interrupt() {
        let state = classify_model_progress(
            ModelProgressState::Generating,
            Duration::from_secs(10_000),
            Duration::from_millis(10),
            30.0,
            None,
            STALLED_CONFIRMATION_CHECKS,
        );

        assert_eq!(state, ModelProgressState::Generating);
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_stream_interrupts_after_confirmed_stalled() {
        let trace = TraceRecorder::in_memory();
        let progress = FakeProgress::default();
        let error = stream_response(StreamResponseRequest {
            model: "fake-stalled-model",
            context_window_tokens: Some(1_000),
            packet_type: "diagnosis-only",
            transcript_policy: TranscriptPolicy::SummarizedTranscript,
            limits: StreamLimits {
                expected_output_tokens: 1,
                ..STREAM_LIMITS
            },
            ..stream_request(&NeverYieldGateway, &trace, &progress)
        })
        .await
        .unwrap_err();

        assert!(error.to_string().contains("interrupted stalled model call"));
        let content = trace.recorded_jsonl();
        assert!(content.contains("\"kind\":\"llm.progress.interrupted\""));
        assert!(content.contains("\"progress_state\":\"Stalled\""));
        assert!(content.contains("\"automatic_interrupt\":true"));
        // One output token at the default rate allows 362 s. Checks run every
        // 30 s, so the thirteenth is the first past it and the next confirms.
        let mut expected = CALL_OPENING.to_vec();
        expected.extend(["llm.progress.status"; 14]);
        expected.push("llm.progress.interrupted");
        assert_eq!(event_kinds(&content), expected);
        let interrupt = &trace_payloads(&content, "llm.progress.interrupted")[0];
        assert_eq!(interrupt["elapsed_seconds"], json!(420.0));
        assert_eq!(interrupt["stalled_candidate_checks"], json!(1));
    }

    #[tokio::test(start_paused = true)]
    async fn stream_response_hard_stops_repeated_pre_validation_reads() {
        let trace = TraceRecorder::in_memory();
        let progress = FakeProgress::default();
        let tools: Vec<Box<dyn LlmTool>> = vec![Box::new(EchoTool::named("read_file"))];
        let read_args = HashMap::from([
            ("path".to_string(), json!("src/lib.rs")),
            ("line_start".to_string(), json!(1)),
            ("line_end".to_string(), json!(20)),
        ]);
        let gateway = ScriptedGateway::new(vec![
            vec![tool_call_chunk("read_file", read_args.clone())],
            vec![tool_call_chunk("read_file", read_args.clone())],
            vec![tool_call_chunk("read_file", read_args.clone())],
            vec![tool_call_chunk("read_file", read_args)],
        ]);

        let error = stream_response(StreamResponseRequest {
            tools: &tools,
            transcript_policy: TranscriptPolicy::SummarizedTranscript,
            completion_config: stream_config(10),
            ..stream_request(&gateway, &trace, &progress)
        })
        .await
        .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("pre-validation inspection loop detected")
        );
        let content = trace.recorded_jsonl();
        assert!(content.contains("\"kind\":\"agent.inspection_loop.hard_failed\""));
        assert!(content.contains("read_file:src/lib.rs:1-20"));
    }

    #[tokio::test(start_paused = true)]
    async fn stream_response_hard_stops_no_content_stream_runaway() {
        let trace = TraceRecorder::in_memory();
        let progress = FakeProgress::default();
        let gateway = ScriptedGateway::new(vec![vec![StreamChunk::Metrics(stream_metrics(
            (NO_ASSISTANT_CONTENT_OUTPUT_MULTIPLIER + 1) as u64,
        ))]]);

        let error = stream_response(StreamResponseRequest {
            limits: StreamLimits {
                expected_output_tokens: 1,
                ..STREAM_LIMITS
            },
            ..stream_request(&gateway, &trace, &progress)
        })
        .await
        .unwrap_err();

        assert!(error.to_string().contains("no assistant content"));
        let content = trace.recorded_jsonl();
        assert!(content.contains("\"kind\":\"llm.no_content_stream.hard_failed\""));
    }

    #[tokio::test(start_paused = true)]
    async fn stream_response_transitions_thinking_only_stream_to_action_turn() {
        let trace = TraceRecorder::in_memory();
        let progress = FakeProgress::default();
        let gateway = ScriptedGateway::new(vec![vec![StreamChunk::Thinking(
            "I am planning concrete edits but not emitting a tool call.".to_string(),
        )]]);

        let result = stream_response(StreamResponseRequest {
            limits: StreamLimits {
                max_thinking_only_tokens: 1,
                ..STREAM_LIMITS
            },
            ..stream_request(&gateway, &trace, &progress)
        })
        .await
        .unwrap();

        assert!(result.response.is_empty());
        assert!(result.thinking_chars > 0);
        let content = trace.recorded_jsonl();
        assert!(content.contains("\"kind\":\"llm.stream.thinking\""));
        assert!(content.contains("\"kind\":\"llm.thinking_only_stream.action_transitioned\""));
        assert!(content.contains("\"next_policy\":\"action_only_turn\""));
        assert_eq!(
            event_kinds(&content),
            stream_events(&[
                "llm.stream.thinking",
                "llm.thinking_only_stream.action_transitioned",
                "llm.context_assembly.response",
                "agent.stream.finished",
            ])
        );
        assert!(content.contains("\"max_thinking_only_tokens\":1"));
        assert!(content.contains("\"content_chars\":0"));
        assert!(content.contains("\"tool_call_count\":0"));
    }

    #[tokio::test(start_paused = true)]
    async fn stream_response_interrupts_pre_validation_action_boundary() {
        let trace = TraceRecorder::in_memory();
        let progress = FakeProgress::default();
        let gateway = ScriptedGateway::new(vec![vec![
            StreamChunk::Thinking("Let me write the first file. ".to_string()),
            StreamChunk::Thinking("x".repeat(ACTION_BOUNDARY_INTENT_HIT_GAP_TOKENS * 4)),
            StreamChunk::Thinking("I will use write_file for src/lib.rs. ".to_string()),
        ]]);

        let result = stream_response(StreamResponseRequest {
            limits: StreamLimits {
                action_boundary_interrupt_tokens: 1,
                ..STREAM_LIMITS
            },
            ..stream_request(&gateway, &trace, &progress)
        })
        .await
        .unwrap();

        assert_eq!(result.response, "");
        assert!(result.action_boundary_interrupted.is_some());
        assert!(!result.repair_no_content_interrupted);
        let content = trace.recorded_jsonl();
        assert!(content.contains("\"kind\":\"agent.action_boundary.interrupted\""));
        assert!(content.contains("\"action_intent_hits\":2"));
        assert!(!content.contains("\"kind\":\"llm.thinking_only_stream.hard_failed\""));
        assert_eq!(
            event_kinds(&content),
            stream_events(&[
                "llm.stream.thinking",
                "llm.stream.thinking",
                "agent.action_boundary.interrupted",
                "llm.context_assembly.response",
                "agent.stream.finished",
            ])
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stream_response_detects_action_boundary_across_split_thinking_chunks() {
        let trace = TraceRecorder::in_memory();
        let progress = FakeProgress::default();
        let gateway = ScriptedGateway::new(vec![vec![
            StreamChunk::Thinking("I".to_string()),
            StreamChunk::Thinking("'m".to_string()),
            StreamChunk::Thinking(" going".to_string()),
            StreamChunk::Thinking(" to".to_string()),
            StreamChunk::Thinking(" write".to_string()),
            StreamChunk::Thinking(" src/lib.rs".to_string()),
            StreamChunk::Thinking("x".repeat(ACTION_BOUNDARY_INTENT_HIT_GAP_TOKENS * 4)),
            StreamChunk::Thinking(" before calling write_file.".to_string()),
        ]]);

        let result = stream_response(StreamResponseRequest {
            limits: StreamLimits {
                action_boundary_interrupt_tokens: 1,
                ..STREAM_LIMITS
            },
            ..stream_request(&gateway, &trace, &progress)
        })
        .await
        .unwrap();

        assert_eq!(result.response, "");
        assert!(result.action_boundary_interrupted.is_some());
        let content = trace.recorded_jsonl();
        assert!(content.contains("\"kind\":\"agent.action_boundary.interrupted\""));
        assert!(content.contains("\"action_intent_hits\":2"));
    }

    #[tokio::test(start_paused = true)]
    async fn stream_response_interrupts_validation_repair_thinking_exit() {
        let trace = TraceRecorder::in_memory();
        let progress = FakeProgress::default();
        let gateway = ScriptedGateway::new(vec![vec![StreamChunk::Thinking(
            "I am still considering the same repair without choosing a patch or probe.".to_string(),
        )]]);

        let result = stream_response(StreamResponseRequest {
            validation_repair_active: true,
            turn: 5,
            limits: StreamLimits {
                repair_exit_thinking_tokens: 1,
                ..STREAM_LIMITS
            },
            ..stream_request(&gateway, &trace, &progress)
        })
        .await
        .unwrap();

        assert_eq!(result.response, "");
        assert!(result.repair_no_content_interrupted);
        let content = trace.recorded_jsonl();
        assert!(content.contains("\"kind\":\"agent.validation.repair_exit_interrupted\""));
        assert!(content.contains("\"repair_exit_thinking_tokens\":1"));
        let provider_requests = trace_payloads(
            &content,
            crate::runtime_events::LLM_PROVIDER_REQUEST_ASSEMBLED,
        );
        assert_eq!(
            provider_requests[0]["harness_limits"]["effective_thinking_only_cap_tokens"],
            json!(1)
        );
        assert_eq!(
            provider_requests[0]["harness_limits"]["effective_thinking_only_cap_source"],
            json!("validation_repair")
        );
        assert_eq!(
            provider_requests[0]["harness_limits"]["validation_repair_active"],
            json!(true)
        );
        assert!(!content.contains("\"kind\":\"llm.thinking_only_stream.hard_failed\""));
    }

    #[tokio::test(start_paused = true)]
    async fn stream_response_interrupts_validation_repair_no_content_progress() {
        let trace = TraceRecorder::in_memory();
        let progress = FakeProgress::default();
        let progress_frames = (0..REPAIR_NO_CONTENT_PROGRESS_FRAME_LIMIT)
            .map(|index| StreamChunk::Progress(stream_progress(index, 0, 0, 0)))
            .collect::<Vec<_>>();
        let gateway = ScriptedGateway::new(vec![progress_frames]);

        let result = stream_response(StreamResponseRequest {
            validation_repair_active: true,
            turn: 5,
            ..stream_request(&gateway, &trace, &progress)
        })
        .await
        .unwrap();

        assert_eq!(result.response, "");
        assert!(result.repair_no_content_interrupted);
        let content = trace.recorded_jsonl();
        assert!(content.contains("\"kind\":\"agent.validation.repair_no_content_interrupted\""));
        assert!(content.contains("\"validation_repair_active\":true"));
        assert!(content.contains("\"call_stream_progress_frame_count\":1024"));
        assert!(!content.contains("\"kind\":\"llm.no_content_stream.hard_failed\""));
    }

    #[tokio::test(start_paused = true)]
    async fn stream_response_hard_stops_validation_repair_at_depth_limit() {
        let trace = TraceRecorder::in_memory();
        let progress = FakeProgress::default();
        let tools: Vec<Box<dyn LlmTool>> = vec![Box::new(EchoTool::named("echo"))];
        let gateway = ScriptedGateway::new(
            (0..MAX_VALIDATION_REPAIR_LLM_CALL_DEPTH)
                .map(|index| {
                    vec![tool_call_chunk(
                        "echo",
                        HashMap::from([("value".to_string(), json!(format!("step-{index}")))]),
                    )]
                })
                .collect(),
        );

        let result = stream_response(StreamResponseRequest {
            tools: &tools,
            context_window_tokens: Some(131_072),
            validation_repair_active: true,
            transcript_policy: TranscriptPolicy::SummarizedTranscript,
            turn: 5,
            completion_config: stream_config(MAX_VALIDATION_REPAIR_LLM_CALL_DEPTH + 5),
            ..stream_request(&gateway, &trace, &progress)
        })
        .await
        .unwrap();

        let decision = result.repair_depth_hard_stop.unwrap();
        assert!(matches!(
            decision.reason,
            RepairDepthReason::MaxLlmCallDepth
        ));
        assert_eq!(
            decision.llm_call_depth,
            MAX_VALIDATION_REPAIR_LLM_CALL_DEPTH
        );
        let content = trace.recorded_jsonl();
        assert!(content.contains("\"kind\":\"agent.validation.repair_depth_hard_failed\""));
        assert!(content.contains("\"reason\":\"max_llm_call_depth\""));
    }

    #[tokio::test(start_paused = true)]
    async fn stream_response_hard_stops_validation_repair_red_context_after_action() {
        let trace = TraceRecorder::in_memory();
        let progress = FakeProgress::default();
        let tools: Vec<Box<dyn LlmTool>> = vec![Box::new(EchoTool::named("echo"))];
        let gateway = ScriptedGateway::new(vec![vec![tool_call_chunk(
            "echo",
            HashMap::from([("value".to_string(), json!("large enough"))]),
        )]]);

        let result = stream_response(StreamResponseRequest {
            tools: &tools,
            context_window_tokens: Some(1),
            validation_repair_active: true,
            turn: 6,
            completion_config: stream_config(5),
            ..stream_request(&gateway, &trace, &progress)
        })
        .await
        .unwrap();

        let decision = result.repair_depth_hard_stop.unwrap();
        assert!(matches!(
            decision.reason,
            RepairDepthReason::RedContextAfterRepairAction
        ));
        assert_eq!(decision.llm_call_depth, 1);
        assert_eq!(decision.pressure_band, "red");
        let content = trace.recorded_jsonl();
        assert!(content.contains("\"kind\":\"agent.validation.repair_depth_hard_failed\""));
        assert!(content.contains("\"reason\":\"red_context_after_repair_action\""));
    }

    #[tokio::test(start_paused = true)]
    async fn stream_response_hard_stops_later_no_content_segment_after_tool_work() {
        let trace = TraceRecorder::in_memory();
        let progress = FakeProgress::default();
        let tools: Vec<Box<dyn LlmTool>> = vec![Box::new(EchoTool::named("echo"))];
        let gateway = ScriptedGateway::new(vec![
            vec![
                StreamChunk::Content("I will inspect first.".to_string()),
                tool_call_chunk("echo", HashMap::from([("value".to_string(), json!("ok"))])),
            ],
            vec![StreamChunk::Metrics(stream_metrics(
                (NO_ASSISTANT_CONTENT_OUTPUT_MULTIPLIER + 1) as u64,
            ))],
        ]);

        let error = stream_response(StreamResponseRequest {
            tools: &tools,
            completion_config: stream_config(5),
            limits: StreamLimits {
                expected_output_tokens: 1,
                ..STREAM_LIMITS
            },
            ..stream_request(&gateway, &trace, &progress)
        })
        .await
        .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("since the latest content or tool call")
        );
        let content = trace.recorded_jsonl();
        assert!(content.contains("\"kind\":\"llm.no_content_stream.hard_failed\""));
        assert!(content.contains("\"turn_content_chars\":21"));
        assert!(content.contains("\"call_content_chars\":0"));
    }

    /// The events after [`CALL_OPENING`], each with its whole payload.
    fn events_after_opening(content: &str) -> Vec<(String, Value)> {
        assert_eq!(&event_kinds(content)[..CALL_OPENING.len()], CALL_OPENING);
        content
            .lines()
            .skip(CALL_OPENING.len())
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .map(|event| {
                (
                    event["kind"].as_str().unwrap().to_string(),
                    event["payload"].clone(),
                )
            })
            .collect()
    }

    fn expected_events<const N: usize>(events: [(&str, Value); N]) -> Vec<(String, Value)> {
        events
            .into_iter()
            .map(|(kind, payload)| (kind.to_string(), payload))
            .collect()
    }

    /// The `llm.context_assembly.response` payload of a call on turn 1 that
    /// streamed nothing, with `changes` applied.
    fn response_payload(changes: Value) -> Value {
        let mut payload = json!({
            "turn": 1,
            "llm_call_depth": 0,
            "duration_ms": 0,
            "time_to_first_token_ms": null,
            "first_token_kind": null,
            "request_duration_ms": null,
            "content_chars": 0,
            "content_estimated_tokens": 0,
            "thinking_chars": 0,
            "turn_thinking_chars": 0,
            "thinking_chunk_count": 0,
            "stream_progress_frame_count": 0,
            "call_stream_progress_frame_count": 0,
            "tool_call_progress_frame_count": 0,
            "call_tool_call_progress_frame_count": 0,
            "final_progress_state": "Generating",
            "tool_call_count": 0,
            "tool_call_names": [],
        });
        for (field, value) in changes.as_object().unwrap() {
            assert!(payload.get(field).is_some(), "unknown field {field}");
            payload[field] = value.clone();
        }
        payload
    }

    /// The `agent.stream.finished` payload of a one-call turn.
    fn finished_payload(turn: usize, content: [usize; 2], thinking: [usize; 2]) -> Value {
        json!({
            "turn": turn,
            "chunks": content[0],
            "chars": content[1],
            "thinking_chunks": thinking[0],
            "thinking_chars": thinking[1],
            "llm_call_count": 1,
        })
    }

    /// The `llm.stream.metrics` and `llm.throughput.sample` payloads of
    /// `stream_metrics(eval_count)` before any thinking.
    fn metrics_payloads(eval_count: u64, expected_output_tokens: usize) -> [Value; 2] {
        [
            json!({
                "turn": 1,
                "llm_call_depth": 0,
                "provider": "test",
                "total_duration_ns": null,
                "load_duration_ns": null,
                "prompt_eval_count": null,
                "prompt_eval_duration_ns": null,
                "eval_count": eval_count,
                "eval_duration_ns": 1_000_000_000,
                "tokens_per_second": eval_count as f64,
                "packet_type": "multi-file-patch",
                "expected_output_tokens": expected_output_tokens,
                "context_band": "green",
                "turn_thinking_chars": 0,
                "call_thinking_chars": 0,
            }),
            json!({
                "timestamp": "1970-01-01T00:00:00Z",
                "model": "fake-model",
                "provider": "test",
                "host_signature": host_signature(),
                "context_band": "green",
                "packet_type": "multi-file-patch",
                "expected_output_tokens": expected_output_tokens,
                "turn": 1,
                "llm_call_depth": 0,
                "prompt_eval_count": null,
                "prompt_eval_duration_ns": null,
                "eval_count": eval_count,
                "eval_duration_ns": 1_000_000_000,
                "tokens_per_second": eval_count as f64,
            }),
        ]
    }

    #[tokio::test(start_paused = true)]
    async fn stream_event_payloads_pin_the_projection_and_opening_status() {
        let trace = TraceRecorder::in_memory();
        let progress = FakeProgress {
            samples: StdMutex::new(vec![ThroughputSample {
                model: "fake-model".to_string(),
                host_signature: host_signature(),
                ..throughput_record("omlx", 2.0)
            }]),
            ..Default::default()
        };
        let gateway = ScriptedGateway::new(vec![vec![]]);

        stream_response(stream_request(&gateway, &trace, &progress))
            .await
            .unwrap();

        let content = trace.recorded_jsonl();
        // 60 s warm-up, 4,096 tokens at 2 tokens/s and 120 s slack, doubled.
        assert_eq!(
            trace_payloads(&content, "llm.stream.projection"),
            [json!({
                "turn": 1,
                "llm_call_depth": 0,
                "model": "fake-model",
                "packet_type": "multi-file-patch",
                "expected_output_tokens": 4_096,
                "context_band": "green",
                "warmup_seconds": 60.0,
                "tool_call_json_slack_seconds": 120.0,
                "variance_multiplier": 2.0,
                "conservative_tokens_per_second": 2.0,
                "throughput_sample_count": 1,
                "expected_max_seconds": 2_228.0,
                "allowed_seconds": 4_456.0,
                "initial_progress_state": "WaitingForFirstToken",
            })]
        );
        assert_eq!(
            trace_payloads(&content, "llm.progress.status"),
            [json!({
                "turn": 1,
                "llm_call_depth": 0,
                "model": "fake-model",
                "progress_state": "WaitingForFirstToken",
                "elapsed_seconds": 0.0,
                "seconds_since_observable_progress": 0.0,
                "allowed_seconds": 4_456.0,
                "projected_allowance_exceeded": false,
                "runner_activity_evidence": false,
                "runner_inactivity_evidence": false,
                "runner_activity": null,
                "stalled_candidate_checks": 0,
                "automatic_interrupt": false,
            })]
        );
        assert_eq!(
            events_after_opening(&content),
            expected_events([
                (
                    "llm.context_assembly.response",
                    response_payload(json!({"final_progress_state": "WaitingForFirstToken"})),
                ),
                ("agent.stream.finished", finished_payload(1, [0, 0], [0, 0])),
            ])
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stream_event_payloads_pin_an_ordinary_call_in_order() {
        let trace = TraceRecorder::in_memory();
        let progress = FakeProgress::default();
        let mut done_frame = stream_progress(1, 5, 1, 2);
        done_frame.done = true;
        let metrics = StreamMetrics {
            total_duration_ns: Some(5),
            load_duration_ns: Some(1),
            prompt_eval_count: Some(7),
            prompt_eval_duration_ns: Some(2),
            time_to_first_token_ms: Some(11),
            first_token_kind: Some("thinking".to_string()),
            request_duration_ms: Some(22),
            ..stream_metrics(3)
        };
        let gateway = ScriptedGateway::new(vec![vec![
            StreamChunk::Thinking("Plan.".to_string()),
            StreamChunk::Progress(stream_progress(0, 5, 0, 0)),
            StreamChunk::Content("Hello".to_string()),
            StreamChunk::Content(" world".to_string()),
            StreamChunk::Progress(done_frame),
            StreamChunk::Metrics(metrics),
        ]]);

        let result = stream_response(stream_request(&gateway, &trace, &progress))
            .await
            .unwrap();

        assert_eq!(result.response, "Hello world");
        let [mut metrics_event, mut sample] = metrics_payloads(3, 4_096);
        for (field, value) in [
            ("total_duration_ns", 5),
            ("load_duration_ns", 1),
            ("turn_thinking_chars", 5),
            ("call_thinking_chars", 5),
        ] {
            metrics_event[field] = json!(value);
        }
        for payload in [&mut metrics_event, &mut sample] {
            payload["prompt_eval_count"] = json!(7);
            payload["prompt_eval_duration_ns"] = json!(2);
        }
        assert_eq!(
            events_after_opening(&trace.recorded_jsonl()),
            expected_events([
                (
                    "llm.stream.thinking",
                    json!({
                        "turn": 1,
                        "llm_call_depth": 0,
                        "chunk": 1,
                        "call_chunk": 1,
                        "chars": 5,
                        "total_thinking_chars": 5,
                        "call_thinking_chars": 5,
                        "preview": "Plan.",
                    }),
                ),
                (
                    "llm.stream.progress",
                    json!({
                        "turn": 1,
                        "llm_call_depth": 0,
                        "provider": "test",
                        "frame_index": 0,
                        "done": false,
                        "content_chars": 5,
                        "thinking_chars": 0,
                        "tool_call_count": 0,
                        "accumulated_tool_call_count": 0,
                        "stream_progress_frame_count": 1,
                        "call_stream_progress_frame_count": 1,
                        "tool_call_progress_frame_count": 0,
                        "call_tool_call_progress_frame_count": 0,
                        "progress_state": "Generating",
                    }),
                ),
                (
                    "agent.stream.chunk",
                    json!({
                        "turn": 1,
                        "llm_call_depth": 0,
                        "chunk": 1,
                        "chars": 5,
                        "total_chars": 5,
                        "preview": "Hello",
                    }),
                ),
                (
                    "agent.stream.chunk",
                    json!({
                        "turn": 1,
                        "llm_call_depth": 0,
                        "chunk": 2,
                        "chars": 6,
                        "total_chars": 11,
                        "preview": " world",
                    }),
                ),
                (
                    "llm.stream.progress",
                    json!({
                        "turn": 1,
                        "llm_call_depth": 0,
                        "provider": "test",
                        "frame_index": 1,
                        "done": true,
                        "content_chars": 5,
                        "thinking_chars": 0,
                        "tool_call_count": 1,
                        "accumulated_tool_call_count": 2,
                        "stream_progress_frame_count": 2,
                        "call_stream_progress_frame_count": 2,
                        "tool_call_progress_frame_count": 1,
                        "call_tool_call_progress_frame_count": 1,
                        "progress_state": "DoneFrame",
                    }),
                ),
                ("llm.stream.metrics", metrics_event),
                ("llm.throughput.sample", sample),
                (
                    "llm.context_assembly.response",
                    response_payload(json!({
                        "time_to_first_token_ms": 11,
                        "first_token_kind": "thinking",
                        "request_duration_ms": 22,
                        "content_chars": 11,
                        "content_estimated_tokens": 3,
                        "thinking_chars": 5,
                        "turn_thinking_chars": 5,
                        "thinking_chunk_count": 1,
                        "stream_progress_frame_count": 2,
                        "call_stream_progress_frame_count": 2,
                        "tool_call_progress_frame_count": 1,
                        "call_tool_call_progress_frame_count": 1,
                        "final_progress_state": "GeneratingToolCall",
                    })),
                ),
                (
                    "agent.stream.finished",
                    finished_payload(1, [2, 11], [1, 5]),
                ),
            ])
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stream_event_payloads_pin_tool_calls_and_the_response_that_names_them() {
        let trace = TraceRecorder::in_memory();
        let progress = FakeProgress::default();
        let tools: Vec<Box<dyn LlmTool>> = vec![Box::new(EchoTool::named("echo"))];
        let gateway = ScriptedGateway::new(vec![
            vec![tool_call_chunk(
                "echo",
                HashMap::from([("value".to_string(), json!("ok"))]),
            )],
            vec![],
        ]);

        stream_response(StreamResponseRequest {
            tools: &tools,
            completion_config: stream_config(2),
            ..stream_request(&gateway, &trace, &progress)
        })
        .await
        .unwrap();

        let events = events_after_opening(&trace.recorded_jsonl());
        let arguments = r#"{"value":"ok"}"#;
        assert_eq!(
            events[..3],
            expected_events([
                (
                    crate::runtime_events::LLM_STREAM_TOOL_CALLS_COMPLETED,
                    json!({
                        "turn": 1,
                        "llm_call_depth": 0,
                        "tool_call_count": 1,
                        "tool_call_names": ["echo"],
                    }),
                ),
                (
                    crate::runtime_events::LLM_RESPONSE_TOOL_CALL_NORMALIZED,
                    json!({
                        "schema_version": "response_tool_call.v1",
                        "turn": 1,
                        "llm_call_depth": 0,
                        "response_index": 0,
                        "response_tool_call_count": 1,
                        "tool_call_id": "call-echo",
                        "tool_name": "echo",
                        "argument_keys": ["value"],
                        "arguments_json": arguments,
                        "arguments_preview": arguments,
                        "arguments_complete": true,
                        "arguments_json_chars": 14,
                        "arguments_sha256": sha256_hex(arguments.as_bytes()),
                    }),
                ),
                (
                    "llm.context_assembly.response",
                    response_payload(json!({
                        "final_progress_state": "GeneratingToolCall",
                        "tool_call_count": 1,
                        "tool_call_names": ["echo"],
                    })),
                ),
            ])
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stream_event_payloads_pin_a_stall_interrupt() {
        let trace = TraceRecorder::in_memory();
        let progress = FakeProgress::default();

        let error = stream_response(StreamResponseRequest {
            limits: StreamLimits {
                expected_output_tokens: 1,
                ..STREAM_LIMITS
            },
            ..stream_request(&NeverYieldGateway, &trace, &progress)
        })
        .await
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            "interrupted stalled model call after 420.000s; projected allowance was 362.000s"
        );
        let runner_activity = json!({
            "source": "test reliable activity channels",
            "process_active": false,
            "model_loaded": false,
            "accelerator_resident": false,
            "accelerator_label": null,
            "gpu_utilization_percent": 0.0,
            "raw_summary": null,
            "error": null,
        });
        let status = |state: &str, elapsed: f64, checks: usize, interrupt: bool| {
            json!({
                "turn": 1,
                "llm_call_depth": 0,
                "model": "fake-model",
                "progress_state": state,
                "elapsed_seconds": elapsed,
                "seconds_since_observable_progress": elapsed,
                "allowed_seconds": 362.0,
                "projected_allowance_exceeded": elapsed > 362.0,
                "runner_activity_evidence": false,
                "runner_inactivity_evidence": true,
                "runner_activity": runner_activity,
                "stalled_candidate_checks": checks,
                "automatic_interrupt": interrupt,
            })
        };
        let events = events_after_opening(&trace.recorded_jsonl());
        assert_eq!(events.len(), 15);
        assert_eq!(
            events[11..],
            expected_events([
                (
                    "llm.progress.status",
                    status("WaitingForFirstToken", 360.0, 0, false),
                ),
                (
                    "llm.progress.status",
                    status("PossiblyStalled", 390.0, 1, false),
                ),
                ("llm.progress.status", status("Stalled", 420.0, 1, true)),
                (
                    "llm.progress.interrupted",
                    json!({
                        "turn": 1,
                        "llm_call_depth": 0,
                        "model": "fake-model",
                        "progress_state": "Stalled",
                        "elapsed_seconds": 420.0,
                        "allowed_seconds": 362.0,
                        "seconds_since_observable_progress": 420.0,
                        "stalled_candidate_checks": 1,
                        "runner_activity": runner_activity,
                    }),
                ),
            ])
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stream_event_payloads_pin_an_action_boundary_interrupt() {
        let trace = TraceRecorder::in_memory();
        let progress = FakeProgress::default();
        let filler = "x".repeat(ACTION_BOUNDARY_INTENT_HIT_GAP_TOKENS * 4);
        let gateway = ScriptedGateway::new(vec![vec![
            StreamChunk::Thinking("Let me write it. ".to_string()),
            StreamChunk::Thinking(filler.clone()),
        ]]);

        stream_response(StreamResponseRequest {
            limits: StreamLimits {
                action_boundary_interrupt_tokens: 1,
                ..STREAM_LIMITS
            },
            ..stream_request(&gateway, &trace, &progress)
        })
        .await
        .unwrap();

        assert_eq!(
            events_after_opening(&trace.recorded_jsonl())[1..],
            expected_events([
                (
                    "llm.stream.thinking",
                    json!({
                        "turn": 1,
                        "llm_call_depth": 0,
                        "chunk": 2,
                        "call_chunk": 2,
                        "chars": 2_048,
                        "total_thinking_chars": 2_065,
                        "call_thinking_chars": 2_065,
                        "preview": filler[..240],
                    }),
                ),
                (
                    "agent.action_boundary.interrupted",
                    json!({
                        "turn": 1,
                        "llm_call_depth": 0,
                        "call_thinking_chars": 2_065,
                        "call_thinking_estimated_tokens": 517,
                        "action_boundary_interrupt_tokens": 1,
                        "action_intent_hits": 2,
                        "hit_limit": 2,
                        "latest_preview": format!("Let me write it. {}", &filler[..223]),
                    }),
                ),
                (
                    "llm.context_assembly.response",
                    response_payload(json!({
                        "thinking_chars": 2_065,
                        "turn_thinking_chars": 2_065,
                        "thinking_chunk_count": 2,
                    })),
                ),
                (
                    "agent.stream.finished",
                    finished_payload(1, [0, 0], [2, 2_065]),
                ),
            ])
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stream_event_payloads_pin_the_thinking_only_and_repair_exit_interrupts() {
        let thinking = "Still thinking about it.";
        let limits = StreamLimits {
            max_thinking_only_tokens: 1,
            ..STREAM_LIMITS
        };
        let cases = [
            (
                false,
                limits,
                crate::runtime_events::LLM_THINKING_ONLY_STREAM_ACTION_TRANSITIONED,
                json!({"max_thinking_only_tokens": 1, "next_policy": "action_only_turn"}),
            ),
            (
                true,
                StreamLimits {
                    max_thinking_only_tokens: 0,
                    repair_exit_thinking_tokens: 1,
                    ..STREAM_LIMITS
                },
                "agent.validation.repair_exit_interrupted",
                json!({"max_thinking_only_tokens": 0, "repair_exit_thinking_tokens": 1}),
            ),
        ];
        for (validation_repair_active, limits, kind, extra) in cases {
            let trace = TraceRecorder::in_memory();
            let progress = FakeProgress::default();
            let gateway =
                ScriptedGateway::new(vec![vec![StreamChunk::Thinking(thinking.to_string())]]);

            let result = stream_response(StreamResponseRequest {
                validation_repair_active,
                limits,
                ..stream_request(&gateway, &trace, &progress)
            })
            .await
            .unwrap();

            assert_eq!(
                result.repair_no_content_interrupted,
                validation_repair_active
            );
            let mut interrupt = json!({
                "turn": 1,
                "llm_call_depth": 0,
                "call_thinking_chars": 24,
                "call_thinking_estimated_tokens": 6,
                "expected_output_tokens": 4_096,
                "thinking_chunk_count": 1,
                "content_chars": 0,
                "tool_call_count": 0,
                "call_tool_call_progress_frame_count": 0,
                "latest_preview": thinking,
            });
            interrupt
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            assert_eq!(
                events_after_opening(&trace.recorded_jsonl())[1..],
                expected_events([
                    (kind, interrupt),
                    (
                        "llm.context_assembly.response",
                        response_payload(json!({
                            "thinking_chars": 24,
                            "turn_thinking_chars": 24,
                            "thinking_chunk_count": 1,
                        })),
                    ),
                    (
                        "agent.stream.finished",
                        finished_payload(1, [0, 0], [1, 24]),
                    ),
                ])
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stream_event_payloads_pin_a_repair_no_content_interrupt() {
        let trace = TraceRecorder::in_memory();
        let progress = FakeProgress::default();
        let frames = (0..REPAIR_NO_CONTENT_PROGRESS_FRAME_LIMIT)
            .map(|index| StreamChunk::Progress(stream_progress(index, 0, 0, 0)))
            .collect::<Vec<_>>();
        let gateway = ScriptedGateway::new(vec![frames]);

        stream_response(StreamResponseRequest {
            validation_repair_active: true,
            ..stream_request(&gateway, &trace, &progress)
        })
        .await
        .unwrap();

        let events = events_after_opening(&trace.recorded_jsonl());
        assert!(
            events[..1_024]
                .iter()
                .all(|(kind, _)| kind == "llm.stream.progress")
        );
        assert_eq!(
            events[1_024..],
            expected_events([
                (
                    "agent.validation.repair_no_content_interrupted",
                    json!({
                        "turn": 1,
                        "llm_call_depth": 0,
                        "expected_output_tokens": 4_096,
                        "progress_frame_limit": 1_024,
                        "call_stream_progress_frame_count": 1_024,
                        "call_tool_call_progress_frame_count": 0,
                        "stream_progress_frame_count": 1_024,
                        "tool_call_progress_frame_count": 0,
                        "turn_content_chars": 0,
                        "call_content_chars": 0,
                        "turn_thinking_chars": 0,
                        "call_thinking_chars": 0,
                        "validation_repair_active": true,
                    }),
                ),
                (
                    "llm.context_assembly.response",
                    response_payload(json!({
                        "stream_progress_frame_count": 1_024,
                        "call_stream_progress_frame_count": 1_024,
                        "final_progress_state": "WaitingForFirstToken",
                    })),
                ),
                ("agent.stream.finished", finished_payload(1, [0, 0], [0, 0])),
            ])
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stream_event_payloads_pin_metrics_and_sample_before_a_no_content_hard_stop() {
        let trace = TraceRecorder::in_memory();
        let progress = FakeProgress::default();
        let gateway = ScriptedGateway::new(vec![vec![StreamChunk::Metrics(stream_metrics(21))]]);

        let error = stream_response(StreamResponseRequest {
            limits: StreamLimits {
                expected_output_tokens: 1,
                ..STREAM_LIMITS
            },
            ..stream_request(&gateway, &trace, &progress)
        })
        .await
        .unwrap_err();

        assert!(error.to_string().contains(
            "no assistant content after 21 observed output tokens since the latest content or \
             tool call; expected output budget was 1"
        ));
        assert_eq!(progress.throughput_samples().len(), 1);
        let [metrics_event, sample] = metrics_payloads(21, 1);
        assert_eq!(
            events_after_opening(&trace.recorded_jsonl()),
            expected_events([
                ("llm.stream.metrics", metrics_event),
                ("llm.throughput.sample", sample),
                (
                    "llm.no_content_stream.hard_failed",
                    json!({
                        "turn": 1,
                        "llm_call_depth": 0,
                        "observed_output_tokens_without_assistant_content": 21,
                        "expected_output_tokens": 1,
                        "multiplier": 20,
                        "limit": 20,
                        "turn_content_chars": 0,
                        "call_content_chars": 0,
                        "turn_thinking_chars": 0,
                        "call_thinking_chars": 0,
                        "tool_call_progress_frame_count": 0,
                        "stream_progress_frame_count": 0,
                    }),
                ),
            ])
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stream_event_payloads_pin_a_failed_stream() {
        let trace = TraceRecorder::in_memory();
        let progress = FakeProgress::default();
        let gateway = ScriptedGateway::new(vec![vec![StreamChunk::Content("Half".to_string())]])
            .failing_with(mojentic::error::MojenticError::GatewayError(
                "connection reset".to_string(),
            ));

        let error = stream_response(stream_request(&gateway, &trace, &progress))
            .await
            .unwrap_err();

        assert_eq!(error.to_string(), "LLM gateway error: connection reset");
        assert_eq!(
            events_after_opening(&trace.recorded_jsonl())[1..],
            expected_events([(
                "agent.stream.failed",
                json!({
                    "turn": 1,
                    "llm_call_depth": 0,
                    "chunks": 1,
                    "chars": 4,
                    "error": "LLM gateway error: connection reset",
                }),
            )])
        );
    }

    #[test]
    fn agent_completion_config_defaults_to_bounded_output_and_model_reasoning() {
        let config = agent_completion_config(7, None, None, None).unwrap();

        assert_eq!(config.temperature, Some(1.0));
        assert_eq!(config.num_ctx, Some(32_768));
        assert_eq!(config.max_tool_iterations, 7);
        assert_eq!(config.max_tokens, Some(16_384));
        assert!(config.reasoning_effort.is_none());
        assert!(agent_completion_config(7, Some(0), None, None).is_err());
    }

    #[test]
    fn agent_completion_config_applies_context_accounting_and_worker_controls() {
        let config =
            agent_completion_config(7, Some(16_384), Some(131_072), Some(ReasoningEffort::Low))
                .unwrap();

        assert_eq!(config.num_ctx, Some(131_072));
        assert_eq!(config.max_tokens, Some(16_384));
        assert_eq!(config.reasoning_effort, Some(ReasoningEffort::Low));
    }

    #[tokio::test(start_paused = true)]
    async fn stream_response_traces_exact_provider_request_beside_context_ledger() {
        let trace = TraceRecorder::in_memory();
        let progress = FakeProgress::default();
        let gateway = FakeToolGateway;
        let tools: Vec<Box<dyn LlmTool>> = vec![Box::new(EchoTool::named("echo"))];
        let messages = vec![LlmMessage::system("system"), LlmMessage::user("task")];

        let result = stream_response(StreamResponseRequest {
            messages: &messages,
            tools: &tools,
            context_window_tokens: Some(1_000),
            packet_type: "narrow-patch",
            transcript_policy: TranscriptPolicy::SummarizedTranscript,
            completion_config: stream_config(5),
            limits: StreamLimits {
                expected_output_tokens: 2_048,
                ..STREAM_LIMITS
            },
            ..stream_request(&gateway, &trace, &progress)
        })
        .await
        .unwrap();
        let content = trace.recorded_jsonl();

        assert_eq!(result.response, "DONE");
        assert!(
            result
                .messages
                .iter()
                .any(|message| message.role == MessageRole::Tool)
        );
        assert_eq!(
            content
                .matches("\"kind\":\"llm.context_assembly.ledger\"")
                .count(),
            2
        );
        let provider_requests = trace_payloads(
            &content,
            crate::runtime_events::LLM_PROVIDER_REQUEST_ASSEMBLED,
        );
        assert_eq!(provider_requests.len(), 2);
        assert_eq!(
            provider_requests[0]["schema_version"],
            "provider_request.v1"
        );
        assert_eq!(provider_requests[0]["turn"], 1);
        assert_eq!(provider_requests[0]["llm_call_depth"], 0);
        assert_eq!(provider_requests[0]["model"], "fake-model");
        assert_eq!(
            provider_requests[0]["messages"],
            serde_json::to_value(&messages).unwrap()
        );
        assert_eq!(provider_requests[0]["tools"][0]["type"], "function");
        let temperature = provider_requests[0]["completion"]["temperature"]
            .as_f64()
            .unwrap();
        assert!((temperature - 0.2).abs() < 1e-6);
        assert_eq!(provider_requests[1]["llm_call_depth"], 1);
        assert_eq!(provider_requests[1]["messages"][2]["role"], "assistant");
        assert_eq!(provider_requests[1]["messages"][3]["role"], "tool");
        assert_eq!(
            provider_requests[1]["messages"][3]["content"],
            "{\"echo\":\"hello\"}"
        );
        assert!(content.contains("\"kind\":\"llm.context_assembly.appended\""));
        assert!(content.contains("\"component\":\"tool_result\""));
        assert!(content.contains("\"kind\":\"llm.context_assembly.response\""));
        assert!(content.contains("\"kind\":\"llm.progress.status\""));
        assert!(content.contains("\"progress_state\":\"WaitingForFirstToken\""));
        assert!(content.contains("\"assembly_policy\":\"append_summarized_tool_transcript\""));
    }

    #[tokio::test(start_paused = true)]
    async fn stream_response_returns_tool_transcript_for_tool_only_turn() {
        let trace = TraceRecorder::in_memory();
        let progress = FakeProgress::default();
        let gateway = ToolOnlyGateway;
        let tools: Vec<Box<dyn LlmTool>> = vec![Box::new(EchoTool::named("echo"))];
        let messages = vec![LlmMessage::system("system"), LlmMessage::user("task")];

        let result = stream_response(StreamResponseRequest {
            messages: &messages,
            tools: &tools,
            context_window_tokens: Some(1_000),
            packet_type: "narrow-patch",
            transcript_policy: TranscriptPolicy::SummarizedTranscript,
            completion_config: stream_config(5),
            limits: StreamLimits {
                expected_output_tokens: 2_048,
                ..STREAM_LIMITS
            },
            ..stream_request(&gateway, &trace, &progress)
        })
        .await
        .unwrap();

        assert_eq!(result.response, "");
        assert_eq!(result.messages.len(), 4);
        assert_eq!(result.messages[2].role, MessageRole::Assistant);
        assert_eq!(result.messages[3].role, MessageRole::Tool);
        assert!(
            result.messages[3]
                .content
                .as_deref()
                .unwrap()
                .contains("hello")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stream_response_preserves_call_boundary_before_final_status() {
        let trace = TraceRecorder::in_memory();
        let progress = FakeProgress::default();
        let gateway = ContentThenToolGateway;
        let tools: Vec<Box<dyn LlmTool>> = vec![Box::new(EchoTool::named("echo"))];
        let messages = vec![LlmMessage::system("system"), LlmMessage::user("task")];

        let result = stream_response(StreamResponseRequest {
            messages: &messages,
            tools: &tools,
            context_window_tokens: Some(1_000),
            packet_type: "narrow-patch",
            transcript_policy: TranscriptPolicy::SummarizedTranscript,
            completion_config: stream_config(5),
            limits: StreamLimits {
                expected_output_tokens: 2_048,
                ..STREAM_LIMITS
            },
            ..stream_request(&gateway, &trace, &progress)
        })
        .await
        .unwrap();

        assert_eq!(
            event_kinds(&trace.recorded_jsonl()),
            stream_events(&[
                "agent.stream.chunk",
                "llm.stream.tool_calls_completed",
                "llm.response.tool_call.normalized",
                "llm.context_assembly.response",
                "llm.context_assembly.appended",
                "llm.context_assembly.appended",
                "llm.context_assembly.ledger",
                "llm.stream.projection",
                "llm.progress.status",
                "llm.provider_request.assembled",
                "agent.stream.chunk",
                "llm.context_assembly.response",
                "agent.stream.finished",
            ])
        );
        assert_eq!(result.response, "Validation passed: ok\nDONE");
        assert!(is_terminal_response(&result.response));
    }

    #[test]
    fn terminal_response_detection_requires_status_token() {
        assert!(is_terminal_response("DONE"));
        assert!(is_terminal_response(" done \n"));
        assert!(is_terminal_response("All tests pass.\n\nDONE"));
        assert!(is_terminal_response(
            "FAIL compiler cannot resolve dependency"
        ));
        assert!(!is_terminal_response(
            "Several tests are failing; let me inspect them."
        ));
        assert!(!is_terminal_response(
            "I am done editing, now I will validate."
        ));
    }

    #[test]
    fn fail_response_detection_only_checks_first_status_token() {
        assert!(is_fail_response("FAIL compiler cannot resolve dependency"));
        assert!(is_fail_response(" fail \n"));
        assert!(!is_fail_response("Tests still fail; I will inspect."));
        assert!(!is_fail_response("DONE"));
    }

    #[test]
    fn validation_repair_prompt_is_skipped_for_terminal_status() {
        let requested = RequestedValidationLedger::new(Vec::new());
        let decide = |response| {
            decide_completion(&CompletionFacts {
                response,
                conversational: false,
                stash: None,
                validation_required_after_write: false,
                probes_satisfied: true,
                requested_validation: &requested,
                acceptance: None,
                repair_active: true,
                validation_passed: false,
            })
        };

        for terminal in [
            "All validation passed.\nDONE",
            "FAIL dependency unavailable",
        ] {
            assert!(matches!(
                decide(terminal),
                CompletionDecision::Finish { .. }
            ));
        }
        assert_eq!(
            decide("I will inspect the failing clippy warning."),
            CompletionDecision::PromptRepair
        );
    }

    #[test]
    fn run_failed_trace_records_transport_error_context() {
        let trace = TraceRecorder::in_memory();
        let config = AgentRunConfig {
            recovery: Default::default(),
            provider: Provider::Omlx,
            experiment_dir: PathBuf::from("/experiment"),
            trace_dir: None,
            goal_file: PathBuf::from("task.md"),
            contract_file: None,
            model: "qwen3.6:27b-coding-mxfp8".to_string(),
            max_iterations: 10,
            max_model_interactions: 75,
            context_window_tokens: Some(131_072),
            packet_type: "multi-file-patch".to_string(),
            expected_output_tokens: 4_096,
            max_tokens: None,
            reasoning_effort: None,
            reasoning_profile: None,
            preserve_reasoning: false,
            max_thinking_only_tokens: 4_096,
            repair_exit_thinking_tokens: 16_384,
            repair_handoff_policy: RepairHandoffPolicy::TextOnly,
            action_boundary_interrupt_tokens: 0,
            reasoning_checkpoint_tokens: 0,
            transcript_policy: TranscriptPolicy::SummarizedTranscript,
            initial_context_catalog_file: None,
            semantic_advisor_model: None,
            acceptance_ledger: false,
            conversational: false,
            context_window: None,
            standing_context_limit: None,
            guidance_fraction: None,
            calculator: false,
            project_guidance: false,
            user_guidance_file: None,
            start_task: crate::start_task::StartTaskMode::Off,
            agent: None,
        };
        let error = anyhow::anyhow!("HTTP error: unexpected EOF during chunk size line");

        trace_run_failed(
            &trace,
            "agent.stream",
            Some(1),
            &error,
            &config,
            Path::new("/workspace"),
            Path::new("/experiment/task.md"),
        )
        .unwrap();

        let content = trace.recorded_jsonl();
        assert!(content.contains("\"kind\":\"run.failed\""));
        assert!(content.contains("agent.stream"));
        assert!(content.contains("unexpected EOF during chunk size line"));
        assert!(content.contains("qwen3.6:27b-coding-mxfp8"));
        // A provider error carries no typed outcome.
        let record: serde_json::Value =
            serde_json::from_str(content.lines().last().unwrap()).unwrap();
        assert_eq!(record["payload"]["outcome"], serde_json::Value::Null);

        // A hard stop raised inside a stream records its outcome beside the
        // error text, so a reader classifies it without parsing prose.
        let stop = hard_stop_error(
            HardStopCause::InspectionLoop,
            "repeated list_tree before any action".to_string(),
        );
        trace_run_failed(
            &trace,
            "agent.stream",
            Some(2),
            &stop,
            &config,
            Path::new("/workspace"),
            Path::new("/experiment/task.md"),
        )
        .unwrap();
        let content = trace.recorded_jsonl();
        let record: serde_json::Value =
            serde_json::from_str(content.lines().last().unwrap()).unwrap();
        assert_eq!(
            record["payload"]["outcome"],
            serde_json::json!({
                "kind": "hard_stop",
                "cause": "inspection_loop",
                "detail": "repeated list_tree before any action",
            })
        );
    }

    #[tokio::test(start_paused = true)]
    async fn fixture_retains_tool_only_turn_context_across_outer_turns() {
        let fixture = AgentFixture::new("Map the workspace and finish.");
        fixture
            .project
            .write(fixture.workspace.join("src.txt"), "hello")
            .unwrap();
        let gateway = ScriptedGateway::new(vec![
            vec![tool_call_chunk("list_tree", HashMap::new())],
            vec![],
            vec![StreamChunk::Content("DONE".to_string())],
        ]);

        let summary = fixture.run(&gateway, 3).await;

        assert_eq!(summary.final_summary, "DONE");
        let trace = fixture.project.read_to_string(&summary.trace_file).unwrap();
        assert!(trace.contains("\"kind\":\"agent.turn.tool_only_response\""));
        let turn_two_ledgers = trace_payloads(&trace, "llm.context_assembly.ledger")
            .into_iter()
            .filter(|payload| payload["turn"] == 2 && payload["llm_call_depth"] == 0)
            .collect::<Vec<_>>();
        assert_eq!(turn_two_ledgers.len(), 1, "{turn_two_ledgers:?}");
        assert_eq!(turn_two_ledgers[0]["message_count"], 5);
        assert_eq!(turn_two_ledgers[0]["role_counts"]["tool"], 1);
    }

    #[tokio::test(start_paused = true)]
    async fn fixture_writes_traces_outside_the_tool_visible_root_when_configured() {
        let fixture = AgentFixture::new("Stop explicitly.");
        let external_traces = fixture.project.path().join("external-traces");
        let gateway = ScriptedGateway::new(vec![vec![StreamChunk::Content(
            "FAIL intentionally stopped".to_string(),
        )]]);

        let summary = fixture
            .run_with_trace_dir(&gateway, 1, Some(external_traces.clone()))
            .await;

        assert!(summary.trace_file.starts_with(&external_traces));
        assert!(!fixture.project.exists(fixture.experiment.join("traces")));
        assert!(fixture.project.is_file(&summary.trace_file));
    }

    #[tokio::test(start_paused = true)]
    async fn a_known_window_feeds_accounting_but_never_num_ctx() {
        use crate::context_window::{ContextWindow, WindowSource};
        let provider_window = ContextWindow {
            tokens: Some(262_144),
            source: WindowSource::Provider,
            field: Some("model_info.test.context_length".into()),
            discovery_error: None,
            discovery_ms: Some(1),
            cached: false,
            advertised_tokens: None,
        };
        let mut requests = Vec::new();
        for (configured, known) in [
            (None, None),
            (None, Some(provider_window.clone())),
            (Some(8_192), None),
            (Some(8_192), Some(provider_window.clone())),
        ] {
            let fixture = AgentFixture::new("Finish without tools.");
            let gateway =
                ScriptedGateway::new(vec![vec![StreamChunk::Content("DONE".to_string())]]);
            let mut config = fixture.config(1);
            config.provider = Provider::Ollama;
            config.context_window_tokens = configured;
            config.context_window = known.clone();
            let summary = fixture.run_with_config(&gateway, config).await;
            let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
            let request = trace_payloads(&trace, "llm.provider_request.assembled").remove(0);
            let ledger = trace_payloads(&trace, "llm.context_assembly.ledger").remove(0);
            // The policy window and band stay on the configured value.
            assert_eq!(
                ledger["context_window_tokens"],
                serde_json::json!(configured)
            );
            let num_ctx = request["completion"]["num_ctx"].as_u64().unwrap();
            match &known {
                Some(_) => {
                    // Ollama runs with the num_ctx it is sent, which bounds
                    // the advertised window for accounting.
                    assert_eq!(ledger["known_window"]["tokens"], num_ctx);
                    assert_eq!(ledger["known_window"]["source"], "provider");
                    let resolved = trace_payloads(&trace, "context.window.resolved").remove(0);
                    assert_eq!(resolved["tokens"], num_ctx);
                    assert_eq!(resolved["advertised_tokens"], 262_144);
                    assert_eq!(resolved["source"], "provider");
                }
                None => {
                    assert!(ledger.get("known_window").is_none());
                    assert!(trace_payloads(&trace, "context.window.resolved").is_empty());
                }
            }
            requests.push((configured, request["completion"]["num_ctx"].clone()));
        }
        // A discovered window never sets num_ctx where it was not set before.
        assert_eq!(requests[0].1, requests[1].1);
        assert_eq!(requests[2].1, requests[3].1);
        assert_eq!(requests[2].1, 8_192);
        assert_ne!(requests[1].1, 262_144);
    }

    /// The events a run records before its first turn.
    fn setup_event_kinds(trace: &str) -> Vec<String> {
        event_kinds(trace)
            .into_iter()
            .take_while(|kind| kind != events::AGENT_TURN_STARTED)
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn a_plain_run_records_its_setup_in_order() {
        let fixture = AgentFixture::new("Finish without tools.");
        let gateway = ScriptedGateway::new(vec![vec![StreamChunk::Content("DONE".to_string())]]);

        let summary = fixture.run(&gateway, 1).await;

        let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
        assert_eq!(
            setup_event_kinds(&trace),
            [
                "run.started",
                "agent.git_stash.entry",
                "run.workspace.baseline",
                "packet.scope",
                "agent.contract.supplied",
                "agent.contract.resolved",
                "initial_context.assembled",
                "agent.context.estimated",
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_with_every_extra_records_its_setup_in_order() {
        let task = "Create artifact.txt.";
        let fixture = AgentFixture::new(&format!("{task}\n\n```sh\n./cargo test\n```\n"));
        fixture
            .project
            .write(fixture.workspace.join("AGENTS.md"), "Keep it short.")
            .unwrap();
        let item = |id: &str| {
            json!({
                "id": id,
                "requirement": "Create artifact.txt.",
                "kind": "artifact",
                "source_excerpt": task,
                "suggested_evidence": "Inspect artifact.txt."
            })
        };
        let gateway = ScriptedGateway::with_json(
            vec![vec![StreamChunk::Content("FAIL stopped".to_string())]],
            vec![
                json!({
                    "schema_version": "acceptance_plan.v1",
                    "items": [item("artifact"), item("content")]
                }),
                json!({
                    "schema_version": "acceptance_interactions.v1",
                    "scenarios": [{
                        "id": "interaction",
                        "item_ids": ["artifact", "content"],
                        "risk": "The artifact can exist with the wrong content.",
                        "suggested_evidence": "Inspect both together."
                    }]
                }),
            ],
        );
        let mut config = fixture.config(1);
        config.context_window = Some(crate::context_window::ContextWindow::configured(
            Some(65_536),
            None,
        ));
        config.standing_context_limit = Some(0.2);
        config.agent = Some(agent_file("Work in small steps."));
        config.project_guidance = true;
        config.acceptance_ledger = true;

        let summary = fixture.run_with_config(&gateway, config).await;

        let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
        assert_eq!(
            setup_event_kinds(&trace),
            [
                "run.started",
                "context.window.resolved",
                "context.residency.settings",
                "agent.git_stash.entry",
                "run.workspace.baseline",
                "packet.scope",
                "agent.contract.supplied",
                "agent.contract.resolved",
                "initial_context.assembled",
                "acceptance_ledger.planned",
                "context.agent.loaded",
                "context.guidance.discovered",
                "context.residency.activated",
                "acceptance_ledger.delivered",
                "agent.contract.probes.delivered",
                "agent.context.estimated",
            ]
        );
    }

    fn agent_file(body: &str) -> crate::agent_file::AgentFile {
        crate::agent_file::decode("/agents/careful.md".into(), body.len() as u64, body.into())
            .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn an_oversized_agent_file_stops_the_run_before_it_has_a_trace() {
        let fixture = AgentFixture::new("Finish without tools.");
        let mut config = fixture.config(1);
        config.agent = Some(agent_file(&"word ".repeat(20_000)));

        let error = run_agent_with_gateway(
            fixture.project.run_io(),
            config,
            &PanicGateway,
            fixture.workspace.clone(),
        )
        .await
        .unwrap_err();

        assert!(
            error
                .to_string()
                .starts_with("agent file /agents/careful.md is about"),
            "{error:#}"
        );
        assert!(!fixture.project.exists(fixture.experiment.join("traces")));
    }

    #[tokio::test(start_paused = true)]
    async fn each_response_records_the_timing_mojentic_measured() {
        for (first, kind) in [
            (StreamChunk::Content("DONE".to_string()), "content"),
            (StreamChunk::Thinking("Planning.".to_string()), "thinking"),
            (
                StreamChunk::ToolCalls(vec![tool_call("list_tree", HashMap::new())]),
                "tool_call",
            ),
        ] {
            let fixture = AgentFixture::new("Finish.");
            let timed = StreamMetrics {
                time_to_first_token_ms: Some(120),
                first_token_kind: Some(kind.to_string()),
                request_duration_ms: Some(900),
                ..stream_metrics(3)
            };
            let gateway = ScriptedGateway::new(vec![vec![
                first,
                StreamChunk::Content("DONE".to_string()),
                StreamChunk::Metrics(timed),
            ]]);
            let summary = fixture.run(&gateway, 1).await;
            let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
            let response = trace_payloads(&trace, "llm.context_assembly.response").remove(0);
            assert_eq!(response["first_token_kind"], kind);
            assert_eq!(response["time_to_first_token_ms"], 120);
            assert_eq!(response["request_duration_ms"], 900);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_stream_without_terminal_metrics_has_no_timing() {
        let fixture = AgentFixture::new("Finish.");
        let gateway = ScriptedGateway::new(vec![vec![StreamChunk::Content("DONE".to_string())]]);
        let summary = fixture.run(&gateway, 1).await;
        let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
        let response = trace_payloads(&trace, "llm.context_assembly.response").remove(0);
        assert!(response["first_token_kind"].is_null(), "{response}");
        assert!(response["time_to_first_token_ms"].is_null(), "{response}");
        assert!(response["request_duration_ms"].is_null(), "{response}");
    }

    #[tokio::test(start_paused = true)]
    async fn fixture_escalates_repeated_true_empty_responses() {
        let fixture = AgentFixture::new("Finish without tools.");
        let gateway = ScriptedGateway::new(vec![
            vec![],
            vec![],
            vec![],
            vec![StreamChunk::Content("DONE".to_string())],
        ]);

        let summary = fixture.run(&gateway, 4).await;

        assert_eq!(
            summary.final_summary,
            "turn 3 produced 3 consecutive empty responses with no tool calls or final text"
        );
        let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
        assert!(trace.contains("\"kind\":\"agent.turn.empty_response_escalated\""));
        assert!(trace.contains("\"kind\":\"agent.turn.empty_response_hard_failed\""));
        assert!(trace.contains("\"consecutive_empty_responses\":3"));
        // The hard-stop escalates at turn 3 of 4, so the scripted fourth
        // turn's `Content("DONE")` must never be reached: the harness
        // finishes on the escalation summary, not a clean "DONE". (The
        // trace does legitimately contain the literal string "DONE"
        // elsewhere now, as descriptive `terminal.done_token` metadata on
        // the resolved run contract traced before the turn loop starts —
        // see `agent.contract.resolved`. `run.finished` is emitted
        // unconditionally on every loop exit, including this hard-stop, so
        // it is not a useful discriminator here.)
        assert!(!trace.contains("\"final_summary\":\"DONE\""));
    }

    #[tokio::test(start_paused = true)]
    async fn fixture_traces_thinking_only_response_separately_from_empty_stream() {
        let fixture = AgentFixture::new("Finish after thinking.");
        let gateway = ScriptedGateway::new(vec![
            vec![StreamChunk::Thinking(
                "Considering whether to edit files or answer DONE.".to_string(),
            )],
            vec![StreamChunk::Content("DONE".to_string())],
        ]);

        let summary = fixture.run(&gateway, 2).await;

        assert_eq!(summary.final_summary, "DONE");
        let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
        assert!(trace.contains("\"kind\":\"llm.stream.thinking\""));
        assert!(trace.contains("\"kind\":\"agent.turn.thinking_only_response\""));
        assert!(trace.contains("\"thinking_chars_this_turn\":49"));
        assert!(trace.contains("Considering whether to edit files or answer DONE."));
    }

    #[tokio::test(start_paused = true)]
    async fn fixture_escalates_repeated_hidden_only_no_action_turns() {
        let fixture = AgentFixture::new("Inspect, then implement.");
        let gateway = ScriptedGateway::new(vec![
            vec![tool_call_chunk("list_tree", HashMap::new())],
            vec![StreamChunk::Thinking(
                "I should write src/lib.rs now, but I am still planning.".to_string(),
            )],
            vec![StreamChunk::Thinking(
                "I need to stop going in circles and write the code now.".to_string(),
            )],
            vec![tool_call_chunk(
                "write_file",
                HashMap::from([
                    ("path".to_string(), json!("src/lib.rs")),
                    (
                        "content".to_string(),
                        json!("pub fn answer() -> u32 { 42 }\n"),
                    ),
                ]),
            )],
        ]);

        let summary = fixture.run(&gateway, 4).await;

        assert_eq!(
            summary.final_summary,
            "turn 2 produced 2 consecutive hidden-only no-action responses without source mutation, validation probe, or final text"
        );
        let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
        assert!(trace.contains("\"kind\":\"agent.turn.hidden_only_no_action\""));
        assert!(trace.contains("\"kind\":\"agent.turn.hidden_only_no_action_escalated\""));
        assert!(trace.contains("\"kind\":\"agent.turn.hidden_only_no_action_hard_failed\""));
        assert!(trace.contains("\"tool_calls_this_turn\":1"));
        assert!(trace.contains("\"tool_calls_this_turn\":0"));
        assert!(!trace.contains("pub fn answer"));
    }

    #[tokio::test(start_paused = true)]
    async fn fixture_delivers_bounded_reasoning_checkpoint_without_narrowing_next_turn() {
        let fixture = AgentFixture::new("Inspect, then implement.");
        let reasoning = format!(
            "{}Now implement the first source file with write_file.",
            "discarded planning prefix ".repeat(8)
        );
        let gateway = ScriptedGateway::new(vec![
            vec![StreamChunk::Thinking(reasoning.clone())],
            vec![StreamChunk::Content("DONE".to_string())],
        ]);

        let summary = fixture.run_with_reasoning_checkpoint(&gateway, 2, 16).await;

        assert_eq!(summary.final_summary, "DONE");
        assert_eq!(summary.reasoning_checkpoint_tokens, 16);
        let calls = gateway.stream_messages();
        assert_eq!(calls.len(), 2);
        let checkpoint_prompt = calls[1]
            .iter()
            .filter_map(|message| message.content.as_deref())
            .find(|content| content.contains(REASONING_CHECKPOINT_PREFIX))
            .expect("second ordinary turn must receive the checkpoint");
        assert!(checkpoint_prompt.contains("Now implement the first source file with write_file."));
        assert!(!checkpoint_prompt.contains("discarded planning prefix discarded planning prefix"));
        assert!(checkpoint_prompt.contains("incomplete continuity state, not task authority"));
        assert_eq!(gateway.reasoning_efforts(), vec![None, None]);
        assert_eq!(gateway.tool_counts(), vec![5, 5]);

        let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
        assert!(trace.contains("\"kind\":\"agent.reasoning_checkpoint.captured\""));
        assert!(trace.contains("\"kind\":\"agent.reasoning_checkpoint.delivered\""));
        assert!(trace.contains("\"tool_surface_narrowed_next_turn\":false"));
        assert!(trace.contains("\"reasoning_disabled_next_turn\":false"));
        let captured = trace_payloads(
            &trace,
            crate::runtime_events::AGENT_REASONING_CHECKPOINT_CAPTURED,
        );
        assert_eq!(captured.len(), 1);
        assert!(captured[0].get("retained_tail").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn constrained_action_only_does_not_force_a_pre_source_handoff() {
        let fixture = AgentFixture::new("Inspect, then implement.");
        let gateway = ScriptedGateway::new(vec![
            vec![tool_call_chunk("list_tree", HashMap::new())],
            vec![StreamChunk::Thinking(
                "I should write src/lib.rs now, but I am still planning once.".to_string(),
            )],
            vec![StreamChunk::Thinking(
                "I should write src/lib.rs now, but I am still planning twice.".to_string(),
            )],
        ]);

        let summary = fixture.run_with_constrained_action_only(&gateway, 2).await;

        assert!(!fixture.project.exists(fixture.workspace.join("src/lib.rs")));
        assert_eq!(gateway.reasoning_efforts(), vec![None, None, None]);
        assert_eq!(gateway.tool_counts(), vec![5, 5, 5]);
        let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
        let provider_requests = trace_payloads(
            &trace,
            crate::runtime_events::LLM_PROVIDER_REQUEST_ASSEMBLED,
        );
        assert!(
            provider_requests
                .iter()
                .all(|request| request["completion"]["num_ctx"] == json!(131_072))
        );
        assert!(trace.contains("\"kind\":\"agent.turn.hidden_only_no_action_hard_failed\""));
        assert!(!trace.contains("agent.pre_source_action_only"));
    }

    #[tokio::test(start_paused = true)]
    async fn progress_frame_counts_do_not_inflate_final_tool_call_batch() {
        let fixture = AgentFixture::new("Inspect one file, then finish.");
        fixture
            .project
            .write(fixture.workspace.join("one.txt"), "one\n")
            .unwrap();
        let gateway = ScriptedGateway::new(vec![
            vec![
                StreamChunk::Progress(stream_progress(1, 0, 1, 1)),
                StreamChunk::Progress(stream_progress(2, 0, 1, 535)),
                tool_call_chunk(
                    "read_file",
                    HashMap::from([("path".to_string(), json!("one.txt"))]),
                ),
            ],
            vec![StreamChunk::Content("DONE".to_string())],
        ]);

        let summary = fixture.run(&gateway, 2).await;

        assert_eq!(summary.final_summary, "DONE");
        let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
        let normalized = trace_payloads(&trace, "llm.response.tool_call.normalized");
        assert_eq!(normalized.len(), 1);
        assert_eq!(normalized[0]["response_index"], json!(0));
        assert_eq!(normalized[0]["response_tool_call_count"], json!(1));
        assert_eq!(normalized[0]["tool_name"], json!("read_file"));
        assert_eq!(
            normalized[0]["arguments_json"],
            json!(r#"{"path":"one.txt"}"#)
        );
        assert_eq!(trace_payloads(&trace, "tool.read_file").len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn normalized_response_trace_preserves_each_batched_call_identity() {
        let fixture = AgentFixture::new("Inspect the scoped files, then finish.");
        for name in ["one.txt", "two.txt", "three.txt"] {
            fixture
                .project
                .write(fixture.workspace.join(name), format!("{name}\n"))
                .unwrap();
        }
        let calls = ["one.txt", "two.txt", "three.txt"]
            .into_iter()
            .enumerate()
            .map(|(index, path)| LlmToolCall {
                id: Some(format!("call-{index}")),
                name: "read_file".to_string(),
                arguments: HashMap::from([("path".to_string(), json!(path))]),
            })
            .collect::<Vec<_>>();
        let gateway = ScriptedGateway::new(vec![
            vec![StreamChunk::ToolCalls(calls)],
            vec![StreamChunk::Content("DONE".to_string())],
        ]);

        let summary = fixture.run(&gateway, 2).await;

        assert_eq!(summary.final_summary, "DONE");
        let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
        let normalized = trace_payloads(&trace, "llm.response.tool_call.normalized");
        assert_eq!(normalized.len(), 3);
        for (index, path) in ["one.txt", "two.txt", "three.txt"].into_iter().enumerate() {
            assert_eq!(normalized[index]["response_index"], json!(index));
            assert_eq!(normalized[index]["response_tool_call_count"], json!(3));
            assert_eq!(
                normalized[index]["tool_call_id"],
                json!(format!("call-{index}"))
            );
            assert_eq!(
                normalized[index]["arguments_json"],
                json!(format!(r#"{{"path":"{path}"}}"#))
            );
            assert_eq!(normalized[index]["arguments_complete"], json!(true));
            assert_eq!(
                normalized[index]["arguments_sha256"]
                    .as_str()
                    .unwrap()
                    .len(),
                64
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn normalized_response_trace_bounds_large_arguments_with_full_hash() {
        let fixture = AgentFixture::new("Write the requested artifact, then finish.");
        let gateway = ScriptedGateway::new(vec![
            vec![tool_call_chunk(
                "write_file",
                HashMap::from([
                    ("path".to_string(), json!("artifact.txt")),
                    (
                        "content".to_string(),
                        json!("x".repeat(RESPONSE_TOOL_CALL_ARGUMENT_MAX_CHARS + 1_000)),
                    ),
                ]),
            )],
            vec![StreamChunk::Content("DONE".to_string())],
        ]);

        let summary = fixture.run(&gateway, 2).await;

        let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
        let normalized = trace_payloads(&trace, "llm.response.tool_call.normalized");
        assert_eq!(normalized.len(), 1);
        assert_eq!(normalized[0]["arguments_complete"], json!(false));
        assert_eq!(normalized[0]["arguments_json"], Value::Null);
        assert_eq!(
            normalized[0]["arguments_preview"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            RESPONSE_TOOL_CALL_ARGUMENT_MAX_CHARS
        );
        assert_eq!(
            normalized[0]["arguments_sha256"].as_str().unwrap().len(),
            64
        );
        assert!(
            fixture
                .project
                .is_file(fixture.workspace.join("artifact.txt"))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn fixture_hard_stops_repeated_action_boundary_no_action() {
        let fixture = AgentFixture::new("Inspect, then implement.");
        let boundary_thinking = vec![
            StreamChunk::Thinking("I will write the source change now. ".to_string()),
            StreamChunk::Thinking("x".repeat(ACTION_BOUNDARY_INTENT_HIT_GAP_TOKENS * 4)),
            StreamChunk::Thinking("I will use write_file for src/lib.rs. ".to_string()),
        ];
        let gateway =
            ScriptedGateway::new(vec![boundary_thinking.clone(), boundary_thinking.clone()]);

        let summary = fixture
            .run_with_action_boundary_interrupt(&gateway, 3)
            .await;

        assert_eq!(
            summary.final_summary,
            "turn 2 produced 2 consecutive action-boundary interrupts without required source progress or fresh validation"
        );
        let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
        let record = |turn: usize, escalation_required: bool| {
            json!({
                "turn": turn,
                "tool_calls_this_turn": 0,
                "consecutive_no_action_turns": turn,
                "escalation_required": escalation_required,
                "interrupt": {
                    "turn": turn,
                    "llm_call_depth": 0,
                    "call_thinking_chars": 2_084,
                    "call_thinking_estimated_tokens": 521,
                    "action_boundary_interrupt_tokens": 1,
                    "action_intent_hits": 2,
                    "hit_limit": 2,
                    "latest_preview": format!("I will write the source change now. {}", "x".repeat(204)),
                },
                "total_write_operations_before_turn": 0,
                "total_write_operations_after_turn": 0,
                "total_shell_probes_before_turn": 0,
                "total_shell_probes_after_turn": 0,
                "validation_required_after_turn": false,
            })
        };
        let thinking = 2_084;
        assert_eq!(
            judgement_records(&trace),
            expected_events([
                ("agent.turn.finished", turn_finished(1, "", thinking)),
                (
                    "agent.context.turn_pressure",
                    turn_pressure(1, thinking, None, false)
                ),
                ("agent.action_boundary.no_action", record(1, false)),
                ("agent.turn.finished", turn_finished(2, "", thinking)),
                (
                    "agent.context.turn_pressure",
                    turn_pressure(2, thinking, None, false)
                ),
                ("agent.action_boundary.no_action", record(2, true)),
                ("agent.action_boundary.hard_failed", record(2, true)),
            ])
        );
        assert!(trace.contains("\"kind\":\"agent.action_boundary.no_action\""));
        assert!(trace.contains("\"kind\":\"agent.action_boundary.prompted\""));
        assert!(trace.contains("\"kind\":\"agent.action_boundary.hard_failed\""));
        assert!(trace.contains("\"consecutive_no_action_turns\":2"));
        assert!(!trace.contains("pub fn answer"));
    }

    #[tokio::test(start_paused = true)]
    async fn fixture_accepts_done_after_docs_only_write_following_validation() {
        let fixture = AgentFixture::new(
            "Validate, write a README, and finish.\n\n```sh\n./cargo test\n```\n",
        );
        fixture.fake_cargo(0, "ok");
        let gateway = ScriptedGateway::new(vec![
            vec![StreamChunk::ToolCalls(vec![
                tool_call(
                    "execute_probe",
                    HashMap::from([("probe_id".to_string(), json!("cargo-test"))]),
                ),
                tool_call(
                    "write_file",
                    HashMap::from([
                        ("path".to_string(), json!("README.md")),
                        ("content".to_string(), json!("# Done\n")),
                    ]),
                ),
            ])],
            vec![StreamChunk::Content("Validation passed.\nDONE".to_string())],
        ]);

        let summary = fixture.run(&gateway, 3).await;

        assert_eq!(summary.final_summary, "Validation passed.\nDONE");
        let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
        assert!(trace.contains("\"command\":\"./cargo test\""));
        assert!(trace.contains("\"validation_probe\":true"));
        assert!(!trace.contains("\"kind\":\"agent.validation.required_after_edit\""));
        assert!(!trace.contains("\"turn\":2,\"max_iterations\""));
    }

    #[tokio::test(start_paused = true)]
    async fn fixture_records_edit_file_as_source_mutation() {
        let fixture = AgentFixture::new(
            "Edit existing source, validate, and finish.\n\n```sh\n./cargo test\n```\n",
        );
        fixture.fake_cargo(0, "ok");
        fixture
            .project
            .create_dir_all(fixture.workspace.join("src"))
            .unwrap();
        fixture
            .project
            .write(
                fixture.workspace.join("src/lib.rs"),
                "pub fn answer() -> u32 {\n    1\n}\n",
            )
            .unwrap();
        let gateway = ScriptedGateway::new(vec![
            vec![tool_call_chunk(
                "edit_file",
                HashMap::from([
                    ("path".to_string(), json!("src/lib.rs")),
                    (
                        "edits".to_string(),
                        json!([
                            {
                                "kind": "replace_exact",
                                "old": "    1\n",
                                "new": "    42\n"
                            }
                        ]),
                    ),
                ]),
            )],
            vec![tool_call_chunk(
                "execute_probe",
                HashMap::from([("probe_id".to_string(), json!("cargo-test"))]),
            )],
            vec![StreamChunk::Content("DONE".to_string())],
        ]);

        let summary = fixture.run(&gateway, 3).await;

        assert_eq!(summary.final_summary, "DONE");
        assert_eq!(
            fixture
                .project
                .read_to_string(fixture.workspace.join("src/lib.rs"))
                .unwrap(),
            "pub fn answer() -> u32 {\n    42\n}\n"
        );
        let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
        assert!(trace.contains("\"kind\":\"tool.edit_file\""));
        assert!(trace.contains("\"kind\":\"agent.stage.first_source_mutation\""));
        assert!(trace.contains("\"action\":\"write_intent\""));
    }

    #[tokio::test(start_paused = true)]
    async fn fixture_terminalizes_after_successful_post_write_validation() {
        let fixture = AgentFixture::new(
            "Edit existing source, validate, and finish.\n\n```sh\n./cargo test\n```\n",
        );
        fixture.fake_cargo(0, "ok");
        fixture
            .project
            .create_dir_all(fixture.workspace.join("src"))
            .unwrap();
        fixture
            .project
            .write(
                fixture.workspace.join("src/lib.rs"),
                "pub fn answer() -> u32 {\n    1\n}\n",
            )
            .unwrap();
        let gateway = ScriptedGateway::new(vec![
            vec![tool_call_chunk(
                "edit_file",
                HashMap::from([
                    ("path".to_string(), json!("src/lib.rs")),
                    (
                        "edits".to_string(),
                        json!([
                            {
                                "kind": "replace_exact",
                                "old": "    1\n",
                                "new": "    42\n"
                            }
                        ]),
                    ),
                ]),
            )],
            vec![tool_call_chunk(
                "execute_probe",
                HashMap::from([("probe_id".to_string(), json!("cargo-test"))]),
            )],
            vec![StreamChunk::Content("DONE".to_string())],
        ]);

        let summary = fixture.run(&gateway, 2).await;

        assert_eq!(summary.final_summary, "DONE");
        let tool_counts = gateway.tool_counts();
        assert!(
            tool_counts.len() >= 3,
            "expected at least three model calls, got {tool_counts:?}"
        );
        assert!(tool_counts[0] > 0, "{tool_counts:?}");
        assert!(tool_counts[1] > 0, "{tool_counts:?}");
        assert_eq!(tool_counts[2], 0, "{tool_counts:?}");
        let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
        assert!(trace.contains("\"kind\":\"agent.validation.success_terminal_prompted\""));
        assert!(trace.contains("\"scope\":\"in_turn\""));
    }

    #[tokio::test(start_paused = true)]
    async fn fixture_waits_for_requested_validation_before_terminalizing() {
        let fixture = AgentFixture::new(
            "Edit existing source.\n\nRun:\n\n```sh\n./cargo test focused_summary\n```\n",
        );
        fixture.fake_cargo(0, "ok");
        fixture
            .project
            .create_dir_all(fixture.workspace.join("src"))
            .unwrap();
        fixture
            .project
            .write(
                fixture.workspace.join("src/lib.rs"),
                "pub fn answer() -> u32 {\n    1\n}\n",
            )
            .unwrap();
        let gateway = ScriptedGateway::new(vec![
            vec![tool_call_chunk(
                "edit_file",
                HashMap::from([
                    ("path".to_string(), json!("src/lib.rs")),
                    (
                        "edits".to_string(),
                        json!([
                            {
                                "kind": "replace_exact",
                                "old": "    1\n",
                                "new": "    42\n"
                            }
                        ]),
                    ),
                ]),
            )],
            vec![tool_call_chunk(
                "shell_command",
                HashMap::from([("command".to_string(), json!("./cargo build"))]),
            )],
            vec![tool_call_chunk(
                "execute_probe",
                HashMap::from([("probe_id".to_string(), json!("cargo-test-focused-summary"))]),
            )],
            vec![StreamChunk::Content("DONE".to_string())],
        ]);

        let summary = fixture.run(&gateway, 2).await;

        assert_eq!(summary.final_summary, "DONE");
        let tool_counts = gateway.tool_counts();
        assert!(
            tool_counts.len() >= 4,
            "expected at least four model calls, got {tool_counts:?}"
        );
        assert!(tool_counts[0] > 0, "{tool_counts:?}");
        assert!(tool_counts[1] > 0, "{tool_counts:?}");
        assert!(tool_counts[2] > 0, "{tool_counts:?}");
        assert_eq!(tool_counts[3], 0, "{tool_counts:?}");
        let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
        let prompts = trace_payloads(&trace, "agent.validation.success_terminal_prompted");
        assert_eq!(prompts.len(), 1, "{prompts:?}");
        assert_eq!(
            prompts[0]["validation"]["command"],
            "probe:cargo-test-focused-summary"
        );
        assert!(
            trace.contains("\"requested_validation_commands\":[\"./cargo test focused_summary\"]")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn fixture_rejects_done_until_all_requested_validation_passes() {
        let fixture = AgentFixture::new(
            "Edit existing source.\n\nRun:\n\n```sh\n./cargo build\n./cargo test\n```\n",
        );
        fixture.fake_cargo(0, "ok");
        fixture
            .project
            .create_dir_all(fixture.workspace.join("src"))
            .unwrap();
        fixture
            .project
            .write(
                fixture.workspace.join("src/lib.rs"),
                "pub fn answer() -> u32 {\n    1\n}\n",
            )
            .unwrap();
        let gateway = ScriptedGateway::new(vec![
            vec![tool_call_chunk(
                "edit_file",
                HashMap::from([
                    ("path".to_string(), json!("src/lib.rs")),
                    (
                        "edits".to_string(),
                        json!([
                            {
                                "kind": "replace_exact",
                                "old": "    1\n",
                                "new": "    42\n"
                            }
                        ]),
                    ),
                ]),
            )],
            vec![tool_call_chunk(
                "execute_probe",
                HashMap::from([("probe_id".to_string(), json!("cargo-build"))]),
            )],
            vec![StreamChunk::Content("DONE".to_string())],
            vec![tool_call_chunk(
                "execute_probe",
                HashMap::from([("probe_id".to_string(), json!("cargo-test"))]),
            )],
            vec![StreamChunk::Content("DONE".to_string())],
        ]);

        let summary = fixture.run(&gateway, 3).await;

        assert_eq!(summary.final_summary, "DONE");
        let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
        assert!(trace.contains("\"kind\":\"agent.validation.done_rejected\""));
        assert!(trace.contains("./cargo test"));
        let prompts = trace_payloads(&trace, "agent.validation.success_terminal_prompted");
        assert_eq!(prompts.len(), 1, "{prompts:?}");
        assert_eq!(prompts[0]["validation"]["command"], "probe:cargo-test");
        let tool_counts = gateway.tool_counts();
        assert!(
            tool_counts.len() >= 5,
            "expected at least five model calls, got {tool_counts:?}"
        );
        assert!(tool_counts[2] > 0, "{tool_counts:?}");
        assert!(tool_counts[3] > 0, "{tool_counts:?}");
        assert_eq!(tool_counts[4], 0, "{tool_counts:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn fixture_hard_stops_repeated_validation_repair_no_action() {
        let fixture =
            AgentFixture::new("Run validation and repair failures.\n\n```sh\n./cargo test\n```\n");
        fixture.fake_cargo(1, "unit failed");
        let gateway = ScriptedGateway::new(vec![
            vec![tool_call_chunk(
                "execute_probe",
                HashMap::from([("probe_id".to_string(), json!("cargo-test"))]),
            )],
            vec![StreamChunk::Content(
                "I will repair the failing test.".to_string(),
            )],
            vec![],
            vec![],
        ]);

        let summary = fixture.run(&gateway, 5).await;

        assert_eq!(
            summary.final_summary,
            "turn 3 made no validation-repair edit or probe after validation failure"
        );
        let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
        let record = |turn, consecutive, escalation_required| {
            repair_no_action_record(
                turn,
                consecutive,
                escalation_required,
                "no_repair_action",
                "unit failed",
            )
        };
        let probe_result = Some((813, 204));
        assert_eq!(
            judgement_records(&trace),
            expected_events([
                (
                    "agent.turn.finished",
                    turn_finished(1, "I will repair the failing test.", 0)
                ),
                (
                    "agent.context.turn_pressure",
                    turn_pressure(1, 0, probe_result, true)
                ),
                ("agent.turn.finished", turn_finished(2, "", 0)),
                (
                    "agent.context.turn_pressure",
                    turn_pressure(2, 0, probe_result, false)
                ),
                ("agent.validation.repair_no_action", record(2, 1, false)),
                ("agent.turn.finished", turn_finished(3, "", 0)),
                (
                    "agent.context.turn_pressure",
                    turn_pressure(3, 0, probe_result, false)
                ),
                ("agent.validation.repair_no_action", record(3, 2, true)),
                ("agent.validation.repair_escalated", record(3, 2, true)),
                ("agent.validation.repair_hard_failed", record(3, 2, true)),
            ])
        );
        assert!(trace.contains("\"kind\":\"agent.validation.repair_required\""));
        assert!(trace.contains("\"kind\":\"agent.validation.repair_no_action\""));
        assert!(trace.contains("\"kind\":\"agent.validation.repair_escalated\""));
        assert!(trace.contains("\"kind\":\"agent.validation.repair_hard_failed\""));
        assert!(!trace.contains("\"turn\":4,\"max_iterations\""));
    }

    #[tokio::test(start_paused = true)]
    async fn fixture_hard_stops_repeated_validation_repair_no_content_interrupts() {
        let fixture = AgentFixture::new(
            "Run validation and repair no-content failures.\n\n```sh\n./cargo test\n```\n",
        );
        fixture.fake_cargo(1, "compile failed");
        let first_interrupt_frames = (0..REPAIR_NO_CONTENT_PROGRESS_FRAME_LIMIT)
            .map(|index| StreamChunk::Progress(stream_progress(index, 0, 0, 0)))
            .collect::<Vec<_>>();
        let second_interrupt_frames = (0..REPAIR_NO_CONTENT_PROGRESS_FRAME_LIMIT)
            .map(|index| StreamChunk::Progress(stream_progress(index, 0, 0, 0)))
            .collect::<Vec<_>>();
        let gateway = ScriptedGateway::new(vec![
            vec![tool_call_chunk(
                "execute_probe",
                HashMap::from([("probe_id".to_string(), json!("cargo-test"))]),
            )],
            vec![StreamChunk::Content(
                "I will repair the failing validation.".to_string(),
            )],
            first_interrupt_frames,
            second_interrupt_frames,
        ]);

        let summary = fixture.run(&gateway, 5).await;

        assert_eq!(
            summary.final_summary,
            "turn 3 validation repair produced no content or tool call after repeated interrupts"
        );
        let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
        let record = |turn, consecutive, escalation_required| {
            repair_no_action_record(
                turn,
                consecutive,
                escalation_required,
                "no_content_interrupted",
                "compile failed",
            )
        };
        let probe_result = Some((819, 205));
        assert_eq!(
            judgement_records(&trace),
            expected_events([
                (
                    "agent.turn.finished",
                    turn_finished(1, "I will repair the failing validation.", 0)
                ),
                (
                    "agent.context.turn_pressure",
                    turn_pressure(1, 0, probe_result, true)
                ),
                ("agent.turn.finished", turn_finished(2, "", 0)),
                (
                    "agent.context.turn_pressure",
                    turn_pressure(2, 0, probe_result, false)
                ),
                ("agent.validation.repair_no_action", record(2, 1, false)),
                ("agent.turn.finished", turn_finished(3, "", 0)),
                (
                    "agent.context.turn_pressure",
                    turn_pressure(3, 0, probe_result, false)
                ),
                ("agent.validation.repair_no_action", record(3, 2, true)),
                ("agent.validation.repair_escalated", record(3, 2, true)),
                ("agent.validation.repair_hard_failed", record(3, 2, true)),
            ])
        );
        assert!(trace.contains("\"kind\":\"agent.validation.repair_no_content_interrupted\""));
        assert!(trace.contains("\"kind\":\"agent.validation.repair_no_action\""));
        assert!(trace.contains("\"reason\":\"no_content_interrupted\""));
        assert!(trace.contains("\"kind\":\"agent.validation.repair_hard_failed\""));
        assert!(!trace.contains("\"turn\":4,\"max_iterations\""));
    }

    #[tokio::test(start_paused = true)]
    async fn fixture_traces_stage_milestones() {
        let fixture = AgentFixture::new(
            "Run validation, repair source, and probe again.\n\n```sh\n./cargo test\n```\n",
        );
        fixture.fake_cargo(1, "test failed");
        let gateway = ScriptedGateway::new(vec![
            vec![tool_call_chunk(
                "execute_probe",
                HashMap::from([("probe_id".to_string(), json!("cargo-test"))]),
            )],
            vec![tool_call_chunk(
                "write_file",
                HashMap::from([
                    ("path".to_string(), json!("src/lib.rs")),
                    (
                        "content".to_string(),
                        json!("pub fn answer() -> u32 { 42 }\n"),
                    ),
                ]),
            )],
            vec![tool_call_chunk(
                "execute_probe",
                HashMap::from([("probe_id".to_string(), json!("cargo-test"))]),
            )],
        ]);

        let summary = fixture.run(&gateway, 3).await;

        let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
        assert!(trace.contains("\"kind\":\"agent.stage.first_validation_probe\""));
        assert!(trace.contains("\"kind\":\"agent.stage.first_source_mutation\""));
        assert!(trace.contains("\"kind\":\"agent.stage.first_post_validation_repair_action\""));
        assert!(trace.contains("\"action\":\"write_intent\""));
    }

    #[tokio::test(start_paused = true)]
    async fn fixture_records_pending_validation_when_max_iterations_exhausted() {
        let fixture = AgentFixture::new("Edit source once and stop.\n\n```sh\n./cargo test\n```\n");
        fixture
            .project
            .create_dir_all(fixture.workspace.join("src"))
            .unwrap();
        let gateway = ScriptedGateway::new(vec![
            vec![tool_call_chunk(
                "write_file",
                HashMap::from([
                    ("path".to_string(), json!("src/lib.rs")),
                    (
                        "content".to_string(),
                        json!("pub fn answer() -> u32 { 42 }\n"),
                    ),
                ]),
            )],
            vec![StreamChunk::Content("I changed the source.".to_string())],
        ]);

        let summary = fixture.run(&gateway, 1).await;

        assert_eq!(summary.final_summary, "I changed the source.");
        let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
        assert!(trace.contains("\"kind\":\"agent.validation.required_after_edit\""));
        assert!(
            trace.contains("\"kind\":\"agent.validation.required_after_edit_at_max_iterations\"")
        );
        assert!(trace.contains("\"kind\":\"run.finished\""));
    }

    #[tokio::test(start_paused = true)]
    async fn empty_probe_contract_does_not_invent_validation_authority() {
        let fixture = AgentFixture::new("unused legacy task");
        fixture
            .project
            .write(
                fixture.experiment.join("contract.json"),
                serde_json::to_string_pretty(&json!({
                    "guidance": "Write the requested source and finish.",
                    "probes": []
                }))
                .unwrap(),
            )
            .unwrap();
        let gateway = ScriptedGateway::new(vec![
            vec![tool_call_chunk(
                "write_file",
                HashMap::from([
                    ("path".to_string(), json!("src/lib.rs")),
                    (
                        "content".to_string(),
                        json!("pub fn answer() -> u32 { 42 }\n"),
                    ),
                ]),
            )],
            vec![StreamChunk::Content("DONE".to_string())],
        ]);

        let summary = fixture.run_contract(&gateway, 2).await;

        assert_eq!(summary.final_summary, "DONE");
        let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
        assert!(trace.contains("\"kind\":\"agent.stage.first_source_mutation\""));
        assert!(!trace.contains("\"kind\":\"agent.validation.required_after_edit\""));
        assert!(!trace.contains("\"kind\":\"agent.validation_probe.observed\""));
    }

    #[tokio::test(start_paused = true)]
    async fn fixture_runs_explicit_file_assertion_without_a_shell_probe() {
        let expected = "# Project Aurora\n\n- Owner: Mia Chen\n- Status: Blocked\n- Blocker: Vendor API credentials\n- Next step: Contact vendor by Friday\n";
        let fixture = AgentFixture::new("unused legacy task");
        fixture.project.write(
            fixture.workspace.join("input.txt"),
            "Project Aurora status\nowner: Mia Chen\nstatus: blocked\nblocker: vendor API credentials\nnext: contact vendor by Friday\n",
        )
        .unwrap();
        fixture
            .project
            .write(
                fixture.experiment.join("contract.json"),
                serde_json::to_string_pretty(&json!({
                    "profile": {
                        "id": "text_transform",
                        "version": "text_transform_profile.v1"
                    },
                    "guidance": "Create the exact brief from input.txt.",
                    "read_scope": ["input.txt", "brief.md"],
                    "write_scope": ["brief.md"],
                    "probes": [{
                        "id": "brief-exact",
                        "assertion": {
                            "kind": "file_text_equals",
                            "path": "brief.md",
                            "expected": expected
                        }
                    }]
                }))
                .unwrap(),
            )
            .unwrap();
        let gateway = ScriptedGateway::new(vec![
            vec![tool_call_chunk(
                "write_file",
                HashMap::from([
                    ("path".to_string(), json!("brief.md")),
                    ("content".to_string(), json!(expected)),
                ]),
            )],
            vec![tool_call_chunk(
                "execute_probe",
                HashMap::from([("probe_id".to_string(), json!("brief-exact"))]),
            )],
            vec![StreamChunk::Content("DONE".to_string())],
        ]);

        let summary = fixture.run_contract(&gateway, 3).await;

        assert_eq!(summary.final_summary, "DONE");
        assert_eq!(
            fixture
                .project
                .read_to_string(fixture.workspace.join("brief.md"))
                .unwrap(),
            expected
        );
        let trace = fixture.project.read_to_string(&summary.trace_file).unwrap();
        assert!(trace.contains("\"assertion_kind\":\"file_text_equals\""));
        assert!(trace.contains("\"probe_id\":\"brief-exact\""));
        assert!(trace.contains("\"kind\":\"agent.terminal.done_observed\""));
        assert!(!trace.contains("\"kind\":\"tool.shell_command\""));
        let analysis =
            crate::trace_analysis::analyze_trace_text(&summary.trace_file, &trace).unwrap();
        assert!(analysis.validation_probe_reached.is_some());
        assert!(analysis.validation_probe_passed.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn fixture_keeps_registered_command_probe_bytes_out_of_provider_requests() {
        let fixture = AgentFixture::new("unused legacy task");
        let private_command = "test -f output.txt # PRIVATE_REGISTERED_COMMAND_BYTES";
        fixture.file_check(private_command, "output.txt");
        fixture
            .project
            .write(
                fixture.experiment.join("contract.json"),
                serde_json::to_string_pretty(&json!({
                    "profile": {
                        "id": "terminal_work",
                        "version": "terminal_work_profile.v1"
                    },
                    "guidance": "Create output.txt, then execute the declared probe by ID.",
                    "read_scope": ["./**"],
                    "write_scope": ["./**"],
                    "probes": [{
                        "id": "output-present",
                        "command": private_command
                    }]
                }))
                .unwrap(),
            )
            .unwrap();
        let gateway = ScriptedGateway::new(vec![
            vec![tool_call_chunk(
                "write_file",
                HashMap::from([
                    ("path".to_string(), json!("output.txt")),
                    ("content".to_string(), json!("ready\n")),
                ]),
            )],
            vec![tool_call_chunk(
                "execute_probe",
                HashMap::from([("probe_id".to_string(), json!("output-present"))]),
            )],
            vec![StreamChunk::Content("DONE".to_string())],
        ]);

        let summary = fixture.run_contract(&gateway, 3).await;
        let trace = fixture.project.read_to_string(&summary.trace_file).unwrap();
        let provider_requests = trace_payloads(
            &trace,
            crate::runtime_events::LLM_PROVIDER_REQUEST_ASSEMBLED,
        );

        assert_eq!(summary.final_summary, "DONE");
        assert!(provider_requests.len() >= 3);
        assert!(provider_requests.iter().all(|request| {
            !serde_json::to_string(request)
                .unwrap()
                .contains("PRIVATE_REGISTERED_COMMAND_BYTES")
        }));
        assert!(
            provider_requests[0]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["function"]["name"] == "execute_probe")
        );
        assert!(trace.contains("\"kind\":\"tool.execute_probe\""));
        assert!(trace.contains("\"probe_id\":\"output-present\""));
        assert!(trace.contains("\"command\":\"probe:output-present\""));
        assert!(trace.contains("\"success\":true"));
    }

    #[tokio::test(start_paused = true)]
    async fn fixture_keeps_failed_command_probe_bytes_out_of_repair_escalation() {
        let fixture = AgentFixture::new("unused legacy task");
        let private_command = "test -f never-created.txt # PRIVATE_REPAIR_COMMAND_BYTES";
        fixture.file_check(private_command, "never-created.txt");
        fixture
            .project
            .write(
                fixture.experiment.join("contract.json"),
                serde_json::to_string_pretty(&json!({
                    "profile": {
                        "id": "terminal_work",
                        "version": "terminal_work_profile.v1"
                    },
                    "guidance": "Execute the declared probe by ID.",
                    "read_scope": ["./**"],
                    "write_scope": ["./**"],
                    "probes": [{
                        "id": "repair-confidential",
                        "command": private_command
                    }]
                }))
                .unwrap(),
            )
            .unwrap();
        let gateway = ScriptedGateway::new(vec![
            vec![tool_call_chunk(
                "execute_probe",
                HashMap::from([("probe_id".to_string(), json!("repair-confidential"))]),
            )],
            vec![],
            vec![],
        ]);

        let summary = fixture.run_contract(&gateway, 3).await;
        let trace = fixture.project.read_to_string(&summary.trace_file).unwrap();
        let provider_requests = trace_payloads(
            &trace,
            crate::runtime_events::LLM_PROVIDER_REQUEST_ASSEMBLED,
        );

        assert!(summary.final_summary.contains("validation-repair"));
        assert!(provider_requests.iter().all(|request| {
            !serde_json::to_string(request)
                .unwrap()
                .contains("PRIVATE_REPAIR_COMMAND_BYTES")
        }));
        assert!(provider_requests.iter().any(|request| {
            serde_json::to_string(request)
                .unwrap()
                .contains("probe:repair-confidential")
        }));
        assert_eq!(
            provider_requests[1]["harness_limits"]["validation_repair_active"],
            json!(true),
            "the next in-flight request must adopt repair policy immediately"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn constrained_handoff_owns_the_first_request_after_failed_declared_probe() {
        let fixture = AgentFixture::new("unused legacy task");
        fixture.file_check("test -f never-created.txt", "never-created.txt");
        let private_command = "test -f never-created.txt # PRIVATE_HANDOFF_COMMAND_BYTES";
        fixture.file_check(private_command, "never-created.txt");
        fixture
            .project
            .write(
                fixture.experiment.join("contract.json"),
                serde_json::to_string_pretty(&json!({
                    "profile": {
                        "id": "terminal_work",
                        "version": "terminal_work_profile.v1"
                    },
                    "guidance": "Execute the declared probe by ID and repair its failure.",
                    "read_scope": ["./**"],
                    "write_scope": ["./**"],
                    "probes": [{
                        "id": "repair-handoff",
                        "command": private_command
                    }]
                }))
                .unwrap(),
            )
            .unwrap();
        let gateway = ScriptedGateway::new(vec![
            vec![StreamChunk::Content(
                "I will continue from the current state.".to_string(),
            )],
            vec![tool_call_chunk(
                "shell_command",
                HashMap::from([("command".to_string(), json!("test -f never-created.txt"))]),
            )],
            vec![tool_call_chunk(
                "execute_probe",
                HashMap::from([("probe_id".to_string(), json!("repair-handoff"))]),
            )],
            vec![StreamChunk::Content(
                "FAIL deterministic fixture ends after observing the constrained request"
                    .to_string(),
            )],
        ]);

        let summary = fixture
            .run_contract_with_policy(&gateway, 4, RepairHandoffPolicy::Constrained)
            .await;
        let trace = fixture.project.read_to_string(&summary.trace_file).unwrap();
        let provider_requests = trace_payloads(
            &trace,
            crate::runtime_events::LLM_PROVIDER_REQUEST_ASSEMBLED,
        );

        assert_eq!(provider_requests.len(), 4, "{provider_requests:?}");
        let pre_handoff_request = serde_json::to_string(&provider_requests[2]).unwrap();
        assert!(
            pre_handoff_request.contains("Continue from the current experiment state"),
            "{pre_handoff_request}"
        );
        assert!(
            provider_requests[2]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["function"]["name"] == "read_file")
        );
        let repair_request = &provider_requests[3];
        let repair_request_text = serde_json::to_string(repair_request).unwrap();
        assert!(repair_request_text.contains("Validation repair action contract is active"));
        assert!(repair_request_text.contains("probe:repair-handoff"));
        assert!(!repair_request_text.contains("PRIVATE_HANDOFF_COMMAND_BYTES"));
        assert!(!repair_request_text.contains("You used tools but produced no final text"));
        assert!(!repair_request_text.contains("Continue from the current experiment state"));
        assert!(!repair_request_text.contains("Do not edit again yet"));
        let tool_names = repair_request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            tool_names,
            vec!["write_file", "edit_file", "shell_command", "execute_probe"]
        );
        assert!(trace.contains("\"kind\":\"agent.validation.constrained_handoff_required\""));
        assert!(trace.contains("\"kind\":\"agent.validation.constrained_handoff_started\""));
        assert!(trace.contains("\"kind\":\"agent.validation.constrained_handoff_context_pruned\""));
        assert_eq!(
            trace
                .matches("\"kind\":\"agent.validation.constrained_handoff_required\"")
                .count(),
            1
        );
    }

    #[tokio::test(start_paused = true)]
    async fn constrained_action_only_disables_reasoning_after_bounded_repair_no_action() {
        let fixture = AgentFixture::new("unused legacy task");
        fixture.file_check("test -f never-created.txt", "never-created.txt");
        fixture
            .project
            .write(
                fixture.experiment.join("contract.json"),
                serde_json::to_string_pretty(&json!({
                    "profile": {
                        "id": "terminal_work",
                        "version": "terminal_work_profile.v1"
                    },
                    "guidance": "Execute the declared probe and repair its failure.",
                    "read_scope": ["./**"],
                    "write_scope": ["./**"],
                    "probes": [{
                        "id": "action-only-repair",
                        "command": "test -f never-created.txt"
                    }]
                }))
                .unwrap(),
            )
            .unwrap();
        let gateway = ScriptedGateway::new(vec![
            vec![tool_call_chunk(
                "execute_probe",
                HashMap::from([("probe_id".to_string(), json!("action-only-repair"))]),
            )],
            vec![StreamChunk::Thinking(
                "diagnosis exceeded the deliberately tiny fixture cap".to_string(),
            )],
            vec![StreamChunk::Content(
                "FAIL deterministic fixture observed the action-only request".to_string(),
            )],
        ]);

        let summary = fixture
            .run_contract_with_repair_config(
                &gateway,
                3,
                RepairHandoffPolicy::ConstrainedActionOnly,
                1,
            )
            .await;
        let trace = fixture.project.read_to_string(&summary.trace_file).unwrap();
        let provider_requests = trace_payloads(
            &trace,
            crate::runtime_events::LLM_PROVIDER_REQUEST_ASSEMBLED,
        );

        assert_eq!(gateway.reasoning_efforts().len(), 3);
        assert_eq!(gateway.reasoning_efforts()[0], None);
        assert_eq!(gateway.reasoning_efforts()[1], None);
        assert_eq!(
            gateway.reasoning_efforts()[2],
            Some(ReasoningEffort::Disabled)
        );
        assert_eq!(provider_requests.len(), 3);
        assert_eq!(
            provider_requests[2]["completion"]["reasoning_effort"],
            json!("disabled")
        );
        assert_eq!(
            provider_requests[2]["harness_limits"]["effective_thinking_only_cap_source"],
            json!("provider_disabled")
        );
        let action_only_request = serde_json::to_string(&provider_requests[2]).unwrap();
        assert!(action_only_request.contains("hidden reasoning is not retained"));
        assert!(action_only_request.contains("Do not restart analysis"));
        assert!(trace.contains("\"kind\":\"agent.validation.repair_action_only_scheduled\""));
        assert!(trace.contains("\"kind\":\"agent.validation.repair_action_only_started\""));
    }

    #[tokio::test(start_paused = true)]
    async fn fixture_assembles_required_selected_and_excluded_initial_context() {
        let fixture = AgentFixture::new("Create a release note with the required format.");
        fixture
            .project
            .write(
                fixture.experiment.join("context-catalog.json"),
                serde_json::to_string_pretty(&json!({
                    "schema_version": "initial_context_catalog.v2",
                    "max_selected": 1,
                    "max_total_guidance_chars": 3000,
                    "max_advisory_chars": 10000,
                    "min_confidence": 0.7,
                    "records": [
                        {
                            "id": "release-safety",
                            "disposition": "required",
                            "description": "Mandatory release safety rule",
                            "content": "Never claim validation that was not observed.",
                            "source": "release-safety.md"
                        },
                        {
                            "id": "release-format",
                            "disposition": "selectable",
                            "description": "Exact release-note layout",
                            "content": "Use a title followed by exactly two bullet points.",
                            "source": "release-format.md"
                        },
                        {
                            "id": "database-migrations",
                            "disposition": "selectable",
                            "description": "Database migration policy",
                            "content": "Never rewrite an applied migration.",
                            "source": "database.md"
                        },
                        {
                            "id": "private-roadmap",
                            "disposition": "excluded",
                            "description": "Material prohibited from this task",
                            "source": "private-roadmap.md"
                        }
                    ]
                }))
                .unwrap(),
            )
            .unwrap();
        let gateway = ScriptedGateway::with_json(
            vec![vec![StreamChunk::Content(
                "FAIL fixture stops after context inspection".to_string(),
            )]],
            vec![json!({
                "schema_version": "initial_context_decision.v2",
                "selected_ids": ["release-format"],
                "confidence": 0.94,
                "rationale": "The task explicitly requests a release note."
            })],
        );

        let summary = fixture.run_with_initial_context(&gateway).await;

        assert_eq!(summary.required_initial_context_ids, vec!["release-safety"]);
        assert_eq!(
            summary.advisory_selected_context_ids,
            vec!["release-format"]
        );
        assert_eq!(
            summary.excluded_initial_context_ids,
            vec!["private-roadmap"]
        );
        let worker_calls = gateway.stream_messages();
        assert_eq!(worker_calls.len(), 1);
        assert_eq!(worker_calls[0].len(), 2);
        let injected = worker_calls[0][1].content.as_deref().unwrap_or_default();
        assert!(injected.contains("Create a release note with the required format."));
        assert!(injected.contains("Never claim validation that was not observed."));
        assert!(injected.contains("Use a title followed by exactly two bullet points."));
        assert!(!injected.contains("Never rewrite an applied migration."));
        assert!(!injected.contains("private-roadmap"));
        let advisory_calls = gateway.json_messages();
        assert_eq!(advisory_calls.len(), 1);
        let advisory_packet = advisory_calls[0]
            .iter()
            .filter_map(|message| message.content.as_deref())
            .collect::<String>();
        assert!(advisory_packet.contains("release-format"));
        assert!(advisory_packet.contains("database-migrations"));
        assert!(!advisory_packet.contains("release-safety"));
        assert!(!advisory_packet.contains("private-roadmap"));
        let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
        assert!(trace.contains("\"kind\":\"semantic_advisory.requested\""));
        assert!(trace.contains("\"kind\":\"initial_context.policy.evaluated\""));
        assert!(trace.contains("\"kind\":\"initial_context.assembled\""));
        assert!(trace.contains("\"inclusion_reason\":\"authoritative_initial_context_packet\""));
    }

    #[tokio::test(start_paused = true)]
    async fn fixture_task_only_initial_context_makes_no_advisory_call() {
        let fixture = AgentFixture::new("Produce the requested outcome.");
        let gateway = ScriptedGateway::new(vec![vec![StreamChunk::Content(
            "FAIL fixture stops after packet inspection".to_string(),
        )]]);

        let summary = fixture.run(&gateway, 1).await;

        assert!(summary.required_initial_context_ids.is_empty());
        assert!(summary.advisory_selected_context_ids.is_empty());
        assert!(summary.excluded_initial_context_ids.is_empty());
        assert!(gateway.json_messages().is_empty());
        let worker_calls = gateway.stream_messages();
        assert_eq!(worker_calls.len(), 1);
        assert!(
            worker_calls[0][1]
                .content
                .as_deref()
                .unwrap_or_default()
                .contains("Produce the requested outcome.")
        );
        let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
        assert!(trace.contains("\"kind\":\"initial_context.assembled\""));
        assert!(trace.contains("\"catalog_enabled\":false"));
        assert!(!trace.contains("\"kind\":\"semantic_advisory.requested\""));
    }

    #[tokio::test(start_paused = true)]
    async fn fixture_rejects_done_until_current_acceptance_coverage_is_submitted() {
        let task = "Create artifact.txt and validate its exact output.";
        let fixture = AgentFixture::new(task);
        let gateway = ScriptedGateway::with_json(
            vec![
                vec![StreamChunk::Content("DONE".to_string())],
                vec![
                    tool_call_chunk(
                        "submit_acceptance_evidence",
                        HashMap::from([
                            (
                                "acceptance_ids".to_string(),
                                json!(["artifact", "validation", "interaction"]),
                            ),
                            (
                                "evidence".to_string(),
                                json!("exact-output check passed after artifact inspection"),
                            ),
                        ]),
                    ),
                    StreamChunk::Content("DONE".to_string()),
                ],
            ],
            vec![
                json!({
                    "schema_version": "acceptance_plan.v1",
                    "items": [
                        {
                            "id": "artifact",
                            "requirement": "Create artifact.txt.",
                            "kind": "artifact",
                            "source_excerpt": "Create artifact.txt and validate its exact output.",
                            "suggested_evidence": "Inspect artifact.txt."
                        },
                        {
                            "id": "validation",
                            "requirement": "Validate exact output.",
                            "kind": "behavior",
                            "source_excerpt": "Create artifact.txt and validate its exact output.",
                            "suggested_evidence": "Run an exact-output check."
                        }
                    ]
                }),
                json!({
                    "schema_version": "acceptance_interactions.v1",
                    "scenarios": [{
                        "id": "interaction",
                        "item_ids": ["artifact", "validation"],
                        "risk": "The artifact can exist while its exact output is wrong.",
                        "suggested_evidence": "Inspect the artifact and check exact output together."
                    }]
                }),
            ],
        );

        let summary = fixture.run_with_acceptance_ledger(&gateway, 2).await;

        assert_eq!(summary.final_summary, "DONE");
        assert!(summary.acceptance_ledger);
        assert_eq!(summary.acceptance_ledger_entry_count, 3);
        assert_eq!(gateway.json_messages().len(), 2);
        assert!(gateway.stream_messages().len() >= 2);
        assert!(
            gateway.stream_messages()[0][1]
                .content
                .as_deref()
                .unwrap_or_default()
                .contains("submit_acceptance_evidence")
        );
        let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
        assert!(trace.contains("\"kind\":\"acceptance_ledger.delivered\""));
        assert!(trace.contains("\"kind\":\"acceptance_ledger.done_rejected\""));
        assert!(trace.contains("\"kind\":\"tool.submit_acceptance_evidence\""));
        assert!(trace.contains("\"coverage_complete\":true"));
    }

    #[tokio::test(start_paused = true)]
    async fn fixture_required_only_catalog_skips_advisory_and_excludes_content() {
        let fixture = AgentFixture::new("Produce the requested outcome.");
        fixture
            .project
            .write(
                fixture.experiment.join("context-catalog.json"),
                serde_json::to_string_pretty(&json!({
                    "schema_version": "initial_context_catalog.v2",
                    "max_selected": 0,
                    "max_total_guidance_chars": 2000,
                    "max_advisory_chars": 1000,
                    "min_confidence": 0.7,
                    "records": [
                        {
                            "id": "mandatory-policy",
                            "disposition": "required",
                            "description": "Mandatory task policy",
                            "content": "State only observed facts."
                        },
                        {
                            "id": "prohibited-context",
                            "disposition": "excluded",
                            "description": "Must never enter model context"
                        }
                    ]
                }))
                .unwrap(),
            )
            .unwrap();
        let gateway = ScriptedGateway::new(vec![vec![StreamChunk::Content(
            "FAIL fixture stops after packet inspection".to_string(),
        )]]);

        let summary = fixture.run_with_initial_context(&gateway).await;

        assert_eq!(
            summary.required_initial_context_ids,
            vec!["mandatory-policy"]
        );
        assert!(summary.advisory_selected_context_ids.is_empty());
        assert_eq!(
            summary.excluded_initial_context_ids,
            vec!["prohibited-context"]
        );
        assert!(gateway.json_messages().is_empty());
        let worker_packet = gateway.stream_messages()[0][1]
            .content
            .clone()
            .unwrap_or_default();
        assert!(worker_packet.contains("State only observed facts."));
        assert!(!worker_packet.contains("prohibited-context"));
        let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
        assert!(trace.contains("\"kind\":\"initial_context.advisory.skipped\""));
    }

    #[tokio::test(start_paused = true)]
    async fn stash_entry_existing_stash_is_delivered_and_does_not_reject_done() {
        let fixture = AgentFixture::new("Finish without changing existing stashes.");
        fixture.git_repository();
        fixture
            .project
            .write(fixture.workspace.join("tracked.txt"), "prior")
            .unwrap();
        fixture.project.commands.git_stash_push();
        let baseline = fixture.stashes().await;
        let gateway = ScriptedGateway::new(vec![vec![StreamChunk::Content("DONE".into())]]);
        let summary = fixture.run(&gateway, 1).await;
        assert_eq!(summary.final_summary, "DONE");
        assert_eq!(baseline, fixture.stashes().await);
        assert!(gateway.stream_messages()[0].iter().any(|m| {
            m.content
                .as_deref()
                .unwrap_or("")
                .contains("Git stash inventory at entry")
        }));
        let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
        assert!(!trace.contains("agent.git_stash.done_rejected"));
        assert!(trace.contains("agent.git_stash.exit"));
    }

    #[tokio::test(start_paused = true)]
    async fn stash_created_by_agent_tool_rejects_done_and_survives_fail() {
        let fixture = AgentFixture::new("Exercise a stash without discarding it.");
        fixture.git_repository();
        fixture
            .project
            .commands
            .on("printf new > tracked.txt && git stash push", |shell| {
                shell.write("tracked.txt", "new");
                shell.git_stash_push();
                Reply::exit(0)
            });
        let gateway = ScriptedGateway::new(vec![
            vec![tool_call_chunk(
                "shell_command",
                HashMap::from([(
                    "command".into(),
                    serde_json::json!("printf new > tracked.txt && git stash push"),
                )]),
            )],
            vec![StreamChunk::Content("DONE".into())],
            vec![StreamChunk::Content("FAIL unresolved stash".into())],
        ]);
        let summary = fixture.run(&gateway, 2).await;
        assert_eq!(summary.final_summary, "FAIL unresolved stash");
        assert!(
            matches!(fixture.stashes().await, crate::stash::Inventory::Captured { object_ids, .. } if object_ids.len() == 1)
        );
        let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
        assert!(trace.contains("agent.git_stash.done_rejected"));
        assert!(gateway.stream_messages().last().unwrap().iter().any(|m| {
            m.content
                .as_deref()
                .unwrap_or("")
                .contains("DONE withheld: Git stash state")
        }));
    }

    #[tokio::test(start_paused = true)]
    async fn stash_rejection_at_last_turn_never_reports_done() {
        let fixture = AgentFixture::new("Exercise completion at the budget boundary.");
        fixture.git_repository();
        fixture
            .project
            .commands
            .on("printf new > tracked.txt && git stash push", |shell| {
                shell.write("tracked.txt", "new");
                shell.git_stash_push();
                Reply::exit(0)
            });
        let gateway = ScriptedGateway::new(vec![
            vec![tool_call_chunk(
                "shell_command",
                HashMap::from([(
                    "command".into(),
                    serde_json::json!("printf new > tracked.txt && git stash push"),
                )]),
            )],
            vec![StreamChunk::Content("DONE".into())],
        ]);
        let summary = fixture.run(&gateway, 1).await;
        assert_eq!(
            summary.final_summary,
            "FAIL unresolved Git stash state at completion"
        );
        let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
        assert!(trace.contains("agent.git_stash.done_rejected"));
        assert!(!trace.contains("\"final_summary\":\"DONE\""));
    }

    #[tokio::test(start_paused = true)]
    async fn removing_an_entry_stash_rejects_done_without_restoring_it() {
        let fixture = AgentFixture::new("Detect removal of work that predates entry.");
        fixture.git_repository();
        fixture
            .project
            .write(fixture.workspace.join("tracked.txt"), "prior")
            .unwrap();
        fixture.project.commands.git_stash_push();
        fixture.project.commands.on("git stash drop", |shell| {
            shell.git_stash_drop();
            Reply::exit(0)
        });
        let gateway = ScriptedGateway::new(vec![
            vec![tool_call_chunk(
                "shell_command",
                HashMap::from([("command".into(), serde_json::json!("git stash drop"))]),
            )],
            vec![StreamChunk::Content("DONE".into())],
            vec![StreamChunk::Content("FAIL prior stash was removed".into())],
        ]);
        let summary = fixture.run(&gateway, 2).await;
        assert_eq!(summary.final_summary, "FAIL prior stash was removed");
        assert!(
            matches!(fixture.stashes().await, crate::stash::Inventory::Captured { object_ids, .. } if object_ids.is_empty())
        );
        let trace = fixture.project.read_to_string(summary.trace_file).unwrap();
        assert!(trace.contains("removed_baseline_object_ids"));
        assert!(trace.contains("agent.git_stash.done_rejected"));
    }

    struct AgentFixture {
        project: MemoryProject,
        experiment: PathBuf,
        workspace: PathBuf,
    }

    impl AgentFixture {
        fn new(task: &str) -> Self {
            let project = MemoryProject::new();
            let experiment = project.path().join("experiment");
            let workspace = project.path().join("workspace");
            project.create_dir_all(&experiment).unwrap();
            project.create_dir_all(&workspace).unwrap();
            project.write(experiment.join("task.md"), task).unwrap();
            Self {
                project,
                experiment,
                workspace,
            }
        }

        /// Every `./cargo` command prints `output` and exits with `status`.
        fn fake_cargo(&self, status: i32, output: &'static str) {
            for command in [
                "./cargo test",
                "./cargo test focused_summary",
                "./cargo build",
            ] {
                self.project.commands.on(command, move |_| {
                    Reply::exit(status).stdout(format!("{output}\n"))
                });
            }
        }

        /// `command` succeeds when `file` exists in the workspace.
        fn file_check(&self, command: &str, file: &'static str) {
            self.project.commands.on(command, move |shell| {
                Reply::exit(i32::from(shell.read(file).is_none()))
            });
        }

        /// Make the workspace a Git repository with one committed file.
        fn git_repository(&self) {
            self.project
                .write(self.workspace.join("tracked.txt"), "seed")
                .unwrap();
            self.project.commands.git_init(&self.workspace);
        }

        async fn stashes(&self) -> crate::stash::Inventory {
            crate::stash::capture_in(&self.project.commands, &self.workspace).await
        }

        async fn run(&self, gateway: &ScriptedGateway, max_iterations: usize) -> AgentRunSummary {
            self.run_with_trace_dir(gateway, max_iterations, None).await
        }

        async fn run_with_acceptance_ledger(
            &self,
            gateway: &ScriptedGateway,
            max_iterations: usize,
        ) -> AgentRunSummary {
            run_agent_with_gateway(
                self.project.run_io(),
                AgentRunConfig {
                    recovery: Default::default(),
                    provider: Provider::Omlx,
                    experiment_dir: self.experiment.clone(),
                    trace_dir: None,
                    goal_file: PathBuf::from("task.md"),
                    contract_file: None,
                    model: "fake-model".to_string(),
                    max_iterations,
                    max_model_interactions: 10,
                    context_window_tokens: Some(131_072),
                    packet_type: "narrow-patch".to_string(),
                    expected_output_tokens: 2_048,
                    max_tokens: None,
                    reasoning_effort: None,
                    reasoning_profile: None,
                    preserve_reasoning: false,
                    max_thinking_only_tokens: 2_048,
                    repair_exit_thinking_tokens: 16_384,
                    repair_handoff_policy: RepairHandoffPolicy::TextOnly,
                    action_boundary_interrupt_tokens: 0,
                    reasoning_checkpoint_tokens: 0,
                    transcript_policy: TranscriptPolicy::SummarizedTranscript,
                    initial_context_catalog_file: None,
                    semantic_advisor_model: None,
                    acceptance_ledger: true,
                    conversational: false,
                    context_window: None,
                    standing_context_limit: None,
                    guidance_fraction: None,
                    calculator: false,
                    project_guidance: false,
                    user_guidance_file: None,
                    start_task: crate::start_task::StartTaskMode::Off,
                    agent: None,
                },
                gateway,
                self.workspace.clone(),
            )
            .await
            .unwrap()
        }

        async fn run_with_reasoning_checkpoint(
            &self,
            gateway: &ScriptedGateway,
            max_iterations: usize,
            reasoning_checkpoint_tokens: usize,
        ) -> AgentRunSummary {
            run_agent_with_gateway(
                self.project.run_io(),
                AgentRunConfig {
                    recovery: Default::default(),
                    provider: Provider::Omlx,
                    experiment_dir: self.experiment.clone(),
                    trace_dir: None,
                    goal_file: PathBuf::from("task.md"),
                    contract_file: None,
                    model: "fake-model".to_string(),
                    max_iterations,
                    max_model_interactions: 10,
                    context_window_tokens: Some(131_072),
                    packet_type: "narrow-patch".to_string(),
                    expected_output_tokens: 2_048,
                    max_tokens: None,
                    reasoning_effort: None,
                    reasoning_profile: None,
                    preserve_reasoning: false,
                    max_thinking_only_tokens: 2_048,
                    repair_exit_thinking_tokens: 16_384,
                    repair_handoff_policy: RepairHandoffPolicy::TextOnly,
                    action_boundary_interrupt_tokens: 0,
                    reasoning_checkpoint_tokens,
                    transcript_policy: TranscriptPolicy::SummarizedTranscript,
                    initial_context_catalog_file: None,
                    semantic_advisor_model: None,
                    acceptance_ledger: false,
                    conversational: false,
                    context_window: None,
                    standing_context_limit: None,
                    guidance_fraction: None,
                    calculator: false,
                    project_guidance: false,
                    user_guidance_file: None,
                    start_task: crate::start_task::StartTaskMode::Off,
                    agent: None,
                },
                gateway,
                self.workspace.clone(),
            )
            .await
            .unwrap()
        }

        async fn run_with_trace_dir(
            &self,
            gateway: &ScriptedGateway,
            max_iterations: usize,
            trace_dir: Option<PathBuf>,
        ) -> AgentRunSummary {
            let mut config = self.config(max_iterations);
            config.trace_dir = trace_dir;
            self.run_with_config(gateway, config).await
        }

        /// The default fixture configuration, for tests that change a field.
        fn config(&self, max_iterations: usize) -> AgentRunConfig {
            AgentRunConfig {
                recovery: Default::default(),
                provider: Provider::Omlx,
                experiment_dir: self.experiment.clone(),
                trace_dir: None,
                goal_file: PathBuf::from("task.md"),
                contract_file: None,
                model: "fake-model".to_string(),
                max_iterations,
                max_model_interactions: 10,
                context_window_tokens: Some(131_072),
                packet_type: "narrow-patch".to_string(),
                expected_output_tokens: 2_048,
                max_tokens: None,
                reasoning_effort: None,
                reasoning_profile: None,
                preserve_reasoning: false,
                max_thinking_only_tokens: 2_048,
                repair_exit_thinking_tokens: 16_384,
                repair_handoff_policy: RepairHandoffPolicy::TextOnly,
                action_boundary_interrupt_tokens: 0,
                reasoning_checkpoint_tokens: 0,
                transcript_policy: TranscriptPolicy::SummarizedTranscript,
                initial_context_catalog_file: None,
                semantic_advisor_model: None,
                acceptance_ledger: false,
                conversational: false,
                context_window: None,
                standing_context_limit: None,
                guidance_fraction: None,
                calculator: false,
                project_guidance: false,
                user_guidance_file: None,
                start_task: crate::start_task::StartTaskMode::Off,
                agent: None,
            }
        }

        async fn run_with_config(
            &self,
            gateway: &ScriptedGateway,
            config: AgentRunConfig,
        ) -> AgentRunSummary {
            run_agent_with_gateway(
                self.project.run_io(),
                config,
                gateway,
                self.workspace.clone(),
            )
            .await
            .unwrap()
        }

        async fn run_contract(
            &self,
            gateway: &ScriptedGateway,
            max_iterations: usize,
        ) -> AgentRunSummary {
            self.run_contract_with_policy(gateway, max_iterations, RepairHandoffPolicy::TextOnly)
                .await
        }

        async fn run_contract_with_policy(
            &self,
            gateway: &ScriptedGateway,
            max_iterations: usize,
            repair_handoff_policy: RepairHandoffPolicy,
        ) -> AgentRunSummary {
            self.run_contract_with_repair_config(
                gateway,
                max_iterations,
                repair_handoff_policy,
                16_384,
            )
            .await
        }

        async fn run_contract_with_repair_config(
            &self,
            gateway: &ScriptedGateway,
            max_iterations: usize,
            repair_handoff_policy: RepairHandoffPolicy,
            repair_exit_thinking_tokens: usize,
        ) -> AgentRunSummary {
            run_agent_with_gateway(
                self.project.run_io(),
                AgentRunConfig {
                    recovery: Default::default(),
                    provider: Provider::Omlx,
                    experiment_dir: self.experiment.clone(),
                    trace_dir: None,
                    goal_file: PathBuf::from("task.md"),
                    contract_file: Some(PathBuf::from("contract.json")),
                    model: "fake-model".to_string(),
                    max_iterations,
                    max_model_interactions: 10,
                    context_window_tokens: Some(131_072),
                    packet_type: "narrow-patch".to_string(),
                    expected_output_tokens: 2_048,
                    max_tokens: None,
                    reasoning_effort: None,
                    reasoning_profile: None,
                    preserve_reasoning: false,
                    max_thinking_only_tokens: 2_048,
                    repair_exit_thinking_tokens,
                    repair_handoff_policy,
                    action_boundary_interrupt_tokens: 0,
                    reasoning_checkpoint_tokens: 0,
                    transcript_policy: TranscriptPolicy::SummarizedTranscript,
                    initial_context_catalog_file: None,
                    semantic_advisor_model: None,
                    acceptance_ledger: false,
                    conversational: false,
                    context_window: None,
                    standing_context_limit: None,
                    guidance_fraction: None,
                    calculator: false,
                    project_guidance: false,
                    user_guidance_file: None,
                    start_task: crate::start_task::StartTaskMode::Off,
                    agent: None,
                },
                gateway,
                self.workspace.clone(),
            )
            .await
            .unwrap()
        }

        async fn run_with_action_boundary_interrupt(
            &self,
            gateway: &ScriptedGateway,
            max_iterations: usize,
        ) -> AgentRunSummary {
            run_agent_with_gateway(
                self.project.run_io(),
                AgentRunConfig {
                    recovery: Default::default(),
                    provider: Provider::Omlx,
                    experiment_dir: self.experiment.clone(),
                    trace_dir: None,
                    goal_file: PathBuf::from("task.md"),
                    contract_file: None,
                    model: "fake-model".to_string(),
                    max_iterations,
                    max_model_interactions: 10,
                    context_window_tokens: Some(131_072),
                    packet_type: "narrow-patch".to_string(),
                    expected_output_tokens: 2_048,
                    max_tokens: None,
                    reasoning_effort: None,
                    reasoning_profile: None,
                    preserve_reasoning: false,
                    max_thinking_only_tokens: usize::MAX,
                    repair_exit_thinking_tokens: 16_384,
                    repair_handoff_policy: RepairHandoffPolicy::TextOnly,
                    action_boundary_interrupt_tokens: 1,
                    reasoning_checkpoint_tokens: 0,
                    transcript_policy: TranscriptPolicy::SummarizedTranscript,
                    initial_context_catalog_file: None,
                    semantic_advisor_model: None,
                    acceptance_ledger: false,
                    conversational: false,
                    context_window: None,
                    standing_context_limit: None,
                    guidance_fraction: None,
                    calculator: false,
                    project_guidance: false,
                    user_guidance_file: None,
                    start_task: crate::start_task::StartTaskMode::Off,
                    agent: None,
                },
                gateway,
                self.workspace.clone(),
            )
            .await
            .unwrap()
        }

        async fn run_with_constrained_action_only(
            &self,
            gateway: &ScriptedGateway,
            max_iterations: usize,
        ) -> AgentRunSummary {
            run_agent_with_gateway(
                self.project.run_io(),
                AgentRunConfig {
                    recovery: Default::default(),
                    provider: Provider::Omlx,
                    experiment_dir: self.experiment.clone(),
                    trace_dir: None,
                    goal_file: PathBuf::from("task.md"),
                    contract_file: None,
                    model: "fake-model".to_string(),
                    max_iterations,
                    max_model_interactions: 10,
                    context_window_tokens: Some(131_072),
                    packet_type: "narrow-patch".to_string(),
                    expected_output_tokens: 2_048,
                    max_tokens: None,
                    reasoning_effort: None,
                    reasoning_profile: None,
                    preserve_reasoning: false,
                    max_thinking_only_tokens: 2_048,
                    repair_exit_thinking_tokens: 16_384,
                    repair_handoff_policy: RepairHandoffPolicy::ConstrainedActionOnly,
                    action_boundary_interrupt_tokens: 0,
                    reasoning_checkpoint_tokens: 0,
                    transcript_policy: TranscriptPolicy::SummarizedTranscript,
                    initial_context_catalog_file: None,
                    semantic_advisor_model: None,
                    acceptance_ledger: false,
                    conversational: false,
                    context_window: None,
                    standing_context_limit: None,
                    guidance_fraction: None,
                    calculator: false,
                    project_guidance: false,
                    user_guidance_file: None,
                    start_task: crate::start_task::StartTaskMode::Off,
                    agent: None,
                },
                gateway,
                self.workspace.clone(),
            )
            .await
            .unwrap()
        }

        async fn run_with_initial_context(&self, gateway: &ScriptedGateway) -> AgentRunSummary {
            run_agent_with_gateway(
                self.project.run_io(),
                AgentRunConfig {
                    recovery: Default::default(),
                    provider: Provider::Omlx,
                    experiment_dir: self.experiment.clone(),
                    trace_dir: None,
                    goal_file: PathBuf::from("task.md"),
                    contract_file: None,
                    model: "worker-model".to_string(),
                    max_iterations: 1,
                    max_model_interactions: 10,
                    context_window_tokens: Some(131_072),
                    packet_type: "narrow-patch".to_string(),
                    expected_output_tokens: 2_048,
                    max_tokens: None,
                    reasoning_effort: None,
                    reasoning_profile: None,
                    preserve_reasoning: false,
                    max_thinking_only_tokens: 2_048,
                    repair_exit_thinking_tokens: 16_384,
                    repair_handoff_policy: RepairHandoffPolicy::TextOnly,
                    action_boundary_interrupt_tokens: 0,
                    reasoning_checkpoint_tokens: 0,
                    transcript_policy: TranscriptPolicy::SummarizedTranscript,
                    initial_context_catalog_file: Some(PathBuf::from("context-catalog.json")),
                    semantic_advisor_model: Some("context-curator-model".to_string()),
                    acceptance_ledger: false,
                    conversational: false,
                    context_window: None,
                    standing_context_limit: None,
                    guidance_fraction: None,
                    calculator: false,
                    project_guidance: false,
                    user_guidance_file: None,
                    start_task: crate::start_task::StartTaskMode::Off,
                    agent: None,
                },
                gateway,
                self.workspace.clone(),
            )
            .await
            .unwrap()
        }
    }

    fn tool_call_chunk(name: &str, arguments: HashMap<String, Value>) -> StreamChunk {
        StreamChunk::ToolCalls(vec![tool_call(name, arguments)])
    }

    fn tool_call(name: &str, arguments: HashMap<String, Value>) -> LlmToolCall {
        LlmToolCall {
            id: Some(format!("call-{name}")),
            name: name.to_string(),
            arguments,
        }
    }

    fn stream_metrics(eval_count: u64) -> StreamMetrics {
        StreamMetrics {
            provider: "test".to_string(),
            total_duration_ns: None,
            load_duration_ns: None,
            prompt_eval_count: None,
            prompt_eval_duration_ns: None,
            eval_count: Some(eval_count),
            eval_duration_ns: Some(1_000_000_000),
            tokens_per_second: Some(eval_count as f64),
            ..Default::default()
        }
    }

    fn stream_progress(
        frame_index: usize,
        content_chars: usize,
        tool_call_count: usize,
        accumulated_tool_call_count: usize,
    ) -> mojentic::llm::gateway::StreamProgress {
        mojentic::llm::gateway::StreamProgress {
            provider: "test".to_string(),
            frame_index,
            done: false,
            content_chars,
            thinking_chars: 0,
            tool_call_count,
            accumulated_tool_call_count,
        }
    }

    /// Progress evidence held in memory: no registry file, processes or clock.
    struct FakeProgress {
        samples: StdMutex<Vec<ThroughputSample>>,
        activity: RunnerActivitySample,
        now: jiff::Timestamp,
    }

    impl Default for FakeProgress {
        fn default() -> Self {
            Self {
                samples: StdMutex::new(Vec::new()),
                activity: inactive_runner(),
                now: jiff::Timestamp::UNIX_EPOCH,
            }
        }
    }

    #[async_trait]
    impl ProgressSource for FakeProgress {
        fn throughput_samples(&self) -> Vec<ThroughputSample> {
            self.samples.lock().unwrap().clone()
        }

        fn append_throughput_sample(&self, sample: &ThroughputSample) -> Result<()> {
            self.samples.lock().unwrap().push(sample.clone());
            Ok(())
        }

        async fn runner_activity(&self) -> RunnerActivitySample {
            self.activity.clone()
        }

        fn status_interval(&self) -> Duration {
            Duration::from_secs(DEFAULT_PROGRESS_STATUS_INTERVAL_SECONDS)
        }

        fn now(&self) -> jiff::Timestamp {
            self.now
        }
    }

    const STREAM_LIMITS: StreamLimits = StreamLimits {
        expected_output_tokens: 4_096,
        max_thinking_only_tokens: usize::MAX,
        repair_exit_thinking_tokens: 16_384,
        action_boundary_interrupt_tokens: 0,
        reasoning_checkpoint_tokens: 0,
    };

    fn stream_config(max_tool_iterations: usize) -> CompletionConfig {
        CompletionConfig {
            temperature: Some(0.2),
            max_tool_iterations,
            ..Default::default()
        }
    }

    fn task_messages() -> &'static [LlmMessage] {
        static MESSAGES: std::sync::LazyLock<Vec<LlmMessage>> = std::sync::LazyLock::new(|| {
            vec![LlmMessage::system("system"), LlmMessage::user("task")]
        });
        &MESSAGES
    }

    /// A one-call request on turn 1 with no tools, limits or requested
    /// validation. Tests override the fields they are about.
    fn stream_request<'a, G: LlmGateway + ?Sized>(
        gateway: &'a G,
        trace: &'a TraceRecorder,
        progress: &'a FakeProgress,
    ) -> StreamResponseRequest<'a, G> {
        StreamResponseRequest {
            provider: Provider::Omlx,
            gateway,
            model: "fake-model",
            messages: task_messages(),
            tools: &[],
            completion_config: stream_config(1),
            context_window_tokens: Some(8_000),
            packet_type: "multi-file-patch",
            limits: STREAM_LIMITS,
            repair_handoff_policy: RepairHandoffPolicy::TextOnly,
            validation_repair_active: false,
            transcript_policy: TranscriptPolicy::FullTranscript,
            progress,
            trace,
            turn: 1,
            requested_validation_commands: &[],
            requested_validation_pending_after_write: false,
            requested_validation_ledger: RequestedValidationLedger::new(Vec::new()),
            nested_guidance: None,
        }
    }

    /// The events every stream records before its first chunk.
    const CALL_OPENING: [&str; 5] = [
        "agent.stream.started",
        "llm.context_assembly.ledger",
        "llm.stream.projection",
        "llm.progress.status",
        "llm.provider_request.assembled",
    ];

    fn stream_events(after_opening: &[&'static str]) -> Vec<&'static str> {
        [&CALL_OPENING[..], after_opening].concat()
    }

    fn event_kinds(content: &str) -> Vec<String> {
        content
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .map(|event| event["kind"].as_str().unwrap().to_string())
            .collect()
    }

    /// What each finished turn was judged to be, in the order recorded.
    fn judgement_records(content: &str) -> Vec<(String, Value)> {
        content
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .map(|event| {
                (
                    event["kind"].as_str().unwrap().to_string(),
                    event["payload"].clone(),
                )
            })
            .filter(|(kind, _)| {
                [
                    "agent.turn.finished",
                    "agent.context.turn_pressure",
                    "agent.validation.repair_no_action",
                    "agent.validation.repair_escalated",
                    "agent.validation.repair_hard_failed",
                    "agent.action_boundary.no_action",
                    "agent.action_boundary.hard_failed",
                ]
                .contains(&kind.as_str())
            })
            .collect()
    }

    fn turn_finished(turn: usize, response: &str, thinking_chars: usize) -> Value {
        json!({
            "turn": turn,
            "response": response,
            "thinking_chars_this_turn": thinking_chars,
        })
    }

    /// Turn pressure in a run whose only tool result so far, if any, is one
    /// declared probe's, given as its characters and estimated tokens.
    fn turn_pressure(
        turn: usize,
        thinking_chars: usize,
        probe_result: Option<(usize, usize)>,
        probed_this_turn: bool,
    ) -> Value {
        let (chars, tokens) = probe_result.unwrap_or_default();
        let (turn_chars, turn_tokens) = if probed_this_turn {
            (chars, tokens)
        } else {
            (0, 0)
        };
        json!({
            "turn": turn,
            "tool_calls_this_turn": usize::from(probed_this_turn),
            "tool_result_chars_this_turn": turn_chars,
            "tool_result_estimated_tokens_this_turn": turn_tokens,
            "cumulative_tool_result_chars": chars,
            "cumulative_tool_result_estimated_tokens": tokens,
            "max_tool_result_chars": chars,
            "max_tool_result_estimated_tokens": tokens,
            "max_tool_result_kind": probe_result.map(|_| "tool.execute_probe"),
            "tool_result_chars_by_kind": probe_result
                .map(|(chars, _)| ("tool.execute_probe", chars))
                .into_iter()
                .collect::<BTreeMap<_, _>>(),
            "thinking_chars_this_turn": thinking_chars,
        })
    }

    /// A turn without action while the failed `cargo-test` probe of turn 1
    /// keeps a repair active.
    fn repair_no_action_record(
        turn: usize,
        consecutive_no_action_turns: usize,
        escalation_required: bool,
        reason: &str,
        failure_text: &str,
    ) -> Value {
        json!({
            "turn": turn,
            "tool_calls_this_turn": 0,
            "reason": reason,
            "consecutive_no_action_turns": consecutive_no_action_turns,
            "escalation_required": escalation_required,
            "active_repair": {
                "active": true,
                "command": "probe:cargo-test",
                "command_family": "declared_command_probe",
                "status": 1,
                "failure_text": failure_text,
                "failure_details": [],
                "repeated_command_family_count": 1,
                "repeated_failure_summary_count": 1,
            },
            "validation_repair_read_paths": {},
            "total_write_operations_before_turn": 0,
            "total_write_operations_after_turn": 0,
            "total_shell_probes_before_turn": 1,
            "total_shell_probes_after_turn": 1,
        })
    }

    fn trace_payloads(content: &str, kind: &str) -> Vec<Value> {
        content
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|event| event["kind"] == kind)
            .filter_map(|event| event.get("payload").cloned())
            .collect()
    }

    struct ScriptedGateway {
        streams: StdMutex<VecDeque<Vec<StreamChunk>>>,
        json_responses: StdMutex<VecDeque<Value>>,
        json_messages: StdMutex<Vec<Vec<LlmMessage>>>,
        tool_counts: StdMutex<Vec<usize>>,
        stream_messages: StdMutex<Vec<Vec<LlmMessage>>>,
        reasoning_efforts: StdMutex<Vec<Option<ReasoningEffort>>>,
        failure: StdMutex<Option<mojentic::error::MojenticError>>,
    }

    impl ScriptedGateway {
        fn new(streams: Vec<Vec<StreamChunk>>) -> Self {
            Self {
                streams: StdMutex::new(VecDeque::from(streams)),
                json_responses: StdMutex::new(VecDeque::new()),
                json_messages: StdMutex::new(Vec::new()),
                tool_counts: StdMutex::new(Vec::new()),
                stream_messages: StdMutex::new(Vec::new()),
                reasoning_efforts: StdMutex::new(Vec::new()),
                failure: StdMutex::new(None),
            }
        }

        fn with_json(streams: Vec<Vec<StreamChunk>>, json_responses: Vec<Value>) -> Self {
            Self {
                streams: StdMutex::new(VecDeque::from(streams)),
                json_responses: StdMutex::new(VecDeque::from(json_responses)),
                json_messages: StdMutex::new(Vec::new()),
                tool_counts: StdMutex::new(Vec::new()),
                stream_messages: StdMutex::new(Vec::new()),
                reasoning_efforts: StdMutex::new(Vec::new()),
                failure: StdMutex::new(None),
            }
        }

        /// End the first stream with `error` after its scripted chunks.
        fn failing_with(self, error: mojentic::error::MojenticError) -> Self {
            *self.failure.lock().unwrap() = Some(error);
            self
        }

        fn tool_counts(&self) -> Vec<usize> {
            self.tool_counts
                .lock()
                .expect("scripted gateway tool-count mutex poisoned")
                .clone()
        }

        fn stream_messages(&self) -> Vec<Vec<LlmMessage>> {
            self.stream_messages
                .lock()
                .expect("scripted gateway message mutex poisoned")
                .clone()
        }

        fn json_messages(&self) -> Vec<Vec<LlmMessage>> {
            self.json_messages
                .lock()
                .expect("scripted gateway JSON-message mutex poisoned")
                .clone()
        }

        fn reasoning_efforts(&self) -> Vec<Option<ReasoningEffort>> {
            self.reasoning_efforts
                .lock()
                .expect("scripted gateway reasoning-effort mutex poisoned")
                .clone()
        }
    }

    #[async_trait]
    impl LlmGateway for ScriptedGateway {
        async fn complete(
            &self,
            _model: &str,
            messages: &[LlmMessage],
            _tools: Option<&[Box<dyn LlmTool>]>,
            config: &CompletionConfig,
        ) -> mojentic::Result<LlmGatewayResponse> {
            assert_eq!(config.max_tool_iterations, 0);
            self.json_messages
                .lock()
                .expect("scripted gateway JSON-message mutex poisoned")
                .push(messages.to_vec());
            let proposal = self
                .json_responses
                .lock()
                .expect("scripted gateway JSON mutex poisoned")
                .pop_front()
                .expect("unexpected structured-output call");
            Ok(LlmGatewayResponse {
                evidence: Default::default(),
                content: Some(serde_json::to_string(&proposal).unwrap()),
                object: None,
                tool_calls: Vec::new(),
                thinking: Some("scripted advisory reasoning".into()),
                native_items: None,
            })
        }

        async fn complete_json(
            &self,
            _model: &str,
            messages: &[LlmMessage],
            _schema: Value,
            _config: &CompletionConfig,
        ) -> mojentic::Result<Value> {
            self.json_messages
                .lock()
                .expect("scripted gateway JSON-message mutex poisoned")
                .push(messages.to_vec());
            Ok(self
                .json_responses
                .lock()
                .expect("scripted gateway JSON mutex poisoned")
                .pop_front()
                .expect("unexpected structured-output call"))
        }

        async fn get_available_models(&self) -> mojentic::Result<Vec<String>> {
            Ok(vec!["fake-model".to_string()])
        }

        async fn calculate_embeddings(
            &self,
            _text: &str,
            _model: Option<&str>,
        ) -> mojentic::Result<Vec<f32>> {
            Ok(vec![])
        }

        fn complete_stream<'a>(
            &'a self,
            _model: &'a str,
            _messages: &'a [LlmMessage],
            tools: Option<&'a [Box<dyn LlmTool>]>,
            config: &'a CompletionConfig,
        ) -> Pin<Box<dyn futures::Stream<Item = mojentic::Result<StreamChunk>> + Send + 'a>>
        {
            {
                let mut messages = self
                    .stream_messages
                    .lock()
                    .expect("scripted gateway message mutex poisoned");
                messages.push(_messages.to_vec());
            }
            self.tool_counts
                .lock()
                .expect("scripted gateway tool-count mutex poisoned")
                .push(tools.map(|tools| tools.len()).unwrap_or(0));
            self.reasoning_efforts
                .lock()
                .expect("scripted gateway reasoning-effort mutex poisoned")
                .push(config.reasoning_effort);
            let chunks = self
                .streams
                .lock()
                .expect("scripted gateway mutex poisoned")
                .pop_front()
                .unwrap_or_default();
            let failure = self.failure.lock().unwrap().take();
            Box::pin(stream::iter(
                chunks.into_iter().map(Ok).chain(failure.map(Err)),
            ))
        }
    }

    struct FakeToolGateway;

    #[async_trait]
    impl LlmGateway for FakeToolGateway {
        async fn complete(
            &self,
            _model: &str,
            _messages: &[LlmMessage],
            _tools: Option<&[Box<dyn LlmTool>]>,
            _config: &CompletionConfig,
        ) -> mojentic::Result<LlmGatewayResponse> {
            unimplemented!("streaming path only")
        }

        async fn complete_json(
            &self,
            _model: &str,
            _messages: &[LlmMessage],
            _schema: Value,
            _config: &CompletionConfig,
        ) -> mojentic::Result<Value> {
            unimplemented!("streaming path only")
        }

        async fn get_available_models(&self) -> mojentic::Result<Vec<String>> {
            Ok(vec!["fake-model".to_string()])
        }

        async fn calculate_embeddings(
            &self,
            _text: &str,
            _model: Option<&str>,
        ) -> mojentic::Result<Vec<f32>> {
            Ok(vec![])
        }

        fn complete_stream<'a>(
            &'a self,
            _model: &'a str,
            messages: &'a [LlmMessage],
            _tools: Option<&'a [Box<dyn LlmTool>]>,
            _config: &'a CompletionConfig,
        ) -> Pin<Box<dyn futures::Stream<Item = mojentic::Result<StreamChunk>> + Send + 'a>>
        {
            if messages
                .iter()
                .any(|message| message.role == MessageRole::Tool)
            {
                Box::pin(stream::iter(vec![Ok(StreamChunk::Content(
                    "DONE".to_string(),
                ))]))
            } else {
                Box::pin(stream::iter(vec![Ok(StreamChunk::ToolCalls(vec![
                    LlmToolCall {
                        id: Some("call-1".to_string()),
                        name: "echo".to_string(),
                        arguments: HashMap::from([("value".to_string(), json!("hello"))]),
                    },
                ]))]))
            }
        }
    }

    struct ContentThenToolGateway;

    #[async_trait]
    impl LlmGateway for ContentThenToolGateway {
        async fn complete(
            &self,
            _model: &str,
            _messages: &[LlmMessage],
            _tools: Option<&[Box<dyn LlmTool>]>,
            _config: &CompletionConfig,
        ) -> mojentic::Result<LlmGatewayResponse> {
            unimplemented!("streaming path only")
        }

        async fn complete_json(
            &self,
            _model: &str,
            _messages: &[LlmMessage],
            _schema: Value,
            _config: &CompletionConfig,
        ) -> mojentic::Result<Value> {
            unimplemented!("streaming path only")
        }

        async fn get_available_models(&self) -> mojentic::Result<Vec<String>> {
            Ok(vec!["fake-model".to_string()])
        }

        async fn calculate_embeddings(
            &self,
            _text: &str,
            _model: Option<&str>,
        ) -> mojentic::Result<Vec<f32>> {
            Ok(vec![])
        }

        fn complete_stream<'a>(
            &'a self,
            _model: &'a str,
            messages: &'a [LlmMessage],
            _tools: Option<&'a [Box<dyn LlmTool>]>,
            _config: &'a CompletionConfig,
        ) -> Pin<Box<dyn futures::Stream<Item = mojentic::Result<StreamChunk>> + Send + 'a>>
        {
            if messages
                .iter()
                .any(|message| message.role == MessageRole::Tool)
            {
                Box::pin(stream::iter(vec![Ok(StreamChunk::Content(
                    "DONE".to_string(),
                ))]))
            } else {
                Box::pin(stream::iter(vec![
                    Ok(StreamChunk::Content("Validation passed: ok".to_string())),
                    Ok(StreamChunk::ToolCalls(vec![LlmToolCall {
                        id: Some("call-1".to_string()),
                        name: "echo".to_string(),
                        arguments: HashMap::from([("value".to_string(), json!("hello"))]),
                    }])),
                ]))
            }
        }
    }

    struct ToolOnlyGateway;

    #[async_trait]
    impl LlmGateway for ToolOnlyGateway {
        async fn complete(
            &self,
            _model: &str,
            _messages: &[LlmMessage],
            _tools: Option<&[Box<dyn LlmTool>]>,
            _config: &CompletionConfig,
        ) -> mojentic::Result<LlmGatewayResponse> {
            unimplemented!("streaming path only")
        }

        async fn complete_json(
            &self,
            _model: &str,
            _messages: &[LlmMessage],
            _schema: Value,
            _config: &CompletionConfig,
        ) -> mojentic::Result<Value> {
            unimplemented!("streaming path only")
        }

        async fn get_available_models(&self) -> mojentic::Result<Vec<String>> {
            Ok(vec!["fake-model".to_string()])
        }

        async fn calculate_embeddings(
            &self,
            _text: &str,
            _model: Option<&str>,
        ) -> mojentic::Result<Vec<f32>> {
            Ok(vec![])
        }

        fn complete_stream<'a>(
            &'a self,
            _model: &'a str,
            messages: &'a [LlmMessage],
            _tools: Option<&'a [Box<dyn LlmTool>]>,
            _config: &'a CompletionConfig,
        ) -> Pin<Box<dyn futures::Stream<Item = mojentic::Result<StreamChunk>> + Send + 'a>>
        {
            if messages
                .iter()
                .any(|message| message.role == MessageRole::Tool)
            {
                Box::pin(stream::empty())
            } else {
                Box::pin(stream::iter(vec![Ok(StreamChunk::ToolCalls(vec![
                    LlmToolCall {
                        id: Some("call-1".to_string()),
                        name: "echo".to_string(),
                        arguments: HashMap::from([("value".to_string(), json!("hello"))]),
                    },
                ]))]))
            }
        }
    }

    struct NeverYieldGateway;

    #[async_trait]
    impl LlmGateway for NeverYieldGateway {
        async fn complete(
            &self,
            _model: &str,
            _messages: &[LlmMessage],
            _tools: Option<&[Box<dyn LlmTool>]>,
            _config: &CompletionConfig,
        ) -> mojentic::Result<LlmGatewayResponse> {
            unimplemented!("streaming path only")
        }

        async fn complete_json(
            &self,
            _model: &str,
            _messages: &[LlmMessage],
            _schema: Value,
            _config: &CompletionConfig,
        ) -> mojentic::Result<Value> {
            unimplemented!("streaming path only")
        }

        async fn get_available_models(&self) -> mojentic::Result<Vec<String>> {
            Ok(vec!["fake-stalled-model".to_string()])
        }

        async fn calculate_embeddings(
            &self,
            _text: &str,
            _model: Option<&str>,
        ) -> mojentic::Result<Vec<f32>> {
            Ok(vec![])
        }

        fn complete_stream<'a>(
            &'a self,
            _model: &'a str,
            _messages: &'a [LlmMessage],
            _tools: Option<&'a [Box<dyn LlmTool>]>,
            _config: &'a CompletionConfig,
        ) -> Pin<Box<dyn futures::Stream<Item = mojentic::Result<StreamChunk>> + Send + 'a>>
        {
            Box::pin(stream::pending())
        }
    }

    #[derive(Clone)]
    struct EchoTool {
        name: &'static str,
    }

    impl EchoTool {
        fn named(name: &'static str) -> Self {
            Self { name }
        }
    }

    #[async_trait]
    impl LlmTool for EchoTool {
        async fn run(
            &self,
            args: &HashMap<String, Value>,
            _ctx: &ToolRunCtx,
        ) -> mojentic::Result<Value> {
            Ok(json!({ "echo": args.get("value").cloned().unwrap_or(Value::Null) }))
        }

        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                r#type: "function".to_string(),
                function: FunctionDescriptor {
                    name: self.name.to_string(),
                    description: "Echo a value.".to_string(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "value": { "type": "string" }
                        }
                    }),
                },
            }
        }

        fn clone_box(&self) -> Box<dyn LlmTool> {
            Box::new(self.clone())
        }
    }

    /// A gateway that panics if any of its methods are invoked. Used to
    /// prove contract resolution happens before any LLM/tool effect
    /// (GENERALIZATION_PLAN.md Slice 2): `resolve_contract`'s signature has
    /// no gateway parameter at all, so an invalid contract cannot reach one
    /// — this test exercises that ordering concretely by threading a
    /// `PanicGateway` through the same async call site resolution runs in
    /// front of, and asserting the panics never fire.
    struct PanicGateway;

    #[async_trait]
    impl LlmGateway for PanicGateway {
        async fn complete(
            &self,
            _model: &str,
            _messages: &[LlmMessage],
            _tools: Option<&[Box<dyn LlmTool>]>,
            _config: &CompletionConfig,
        ) -> mojentic::Result<LlmGatewayResponse> {
            panic!("PanicGateway::complete must never be called before contract resolution");
        }

        async fn complete_json(
            &self,
            _model: &str,
            _messages: &[LlmMessage],
            _schema: Value,
            _config: &CompletionConfig,
        ) -> mojentic::Result<Value> {
            panic!("PanicGateway::complete_json must never be called before contract resolution");
        }

        async fn get_available_models(&self) -> mojentic::Result<Vec<String>> {
            panic!(
                "PanicGateway::get_available_models must never be called before contract resolution"
            );
        }

        async fn calculate_embeddings(
            &self,
            _text: &str,
            _model: Option<&str>,
        ) -> mojentic::Result<Vec<f32>> {
            panic!(
                "PanicGateway::calculate_embeddings must never be called before contract resolution"
            );
        }

        fn complete_stream<'a>(
            &'a self,
            _model: &'a str,
            _messages: &'a [LlmMessage],
            _tools: Option<&'a [Box<dyn LlmTool>]>,
            _config: &'a CompletionConfig,
        ) -> Pin<Box<dyn futures::Stream<Item = mojentic::Result<StreamChunk>> + Send + 'a>>
        {
            panic!("PanicGateway::complete_stream must never be called before contract resolution");
        }
    }

    /// Mirrors the resolution-before-effect ordering in
    /// `run_agent_with_gateway`: contract resolution is the first
    /// fallible step, performed before `gateway` is touched at all.
    async fn resolve_contract_before_gateway_probe<G: LlmGateway + ?Sized>(
        source: crate::contract::ContractSource,
        budgets: crate::contract::Budgets,
        _gateway: &G,
    ) -> Result<crate::contract::ResolvedRunContract> {
        crate::contract::resolve_contract(source, budgets)
    }

    #[tokio::test(start_paused = true)]
    async fn invalid_explicit_contract_errors_before_any_gateway_effect() {
        let invalid_json =
            include_str!("../fixtures/contracts/invalid/duplicate_probe_id.json").to_owned();
        let source = crate::contract::ContractSource::Explicit {
            source_path: Some("fixtures/contracts/invalid/duplicate_probe_id.json".to_string()),
            json_text: invalid_json,
        };

        let result = resolve_contract_before_gateway_probe(
            source,
            crate::contract::Budgets::default(),
            &PanicGateway,
        )
        .await;

        assert!(
            result.is_err(),
            "invalid explicit contract must fail resolution"
        );
    }
}
