//! What happens around the turn loop: loading and checking a run's input,
//! capturing its starting state, assembling its first messages, and
//! reporting how it ended.

use super::prompts::{worker_message_with_acceptance_ledger, worker_message_with_declared_probes};
use super::turn_policy::exhausted_outcome;
use super::{
    ACCEPTANCE_LEDGER_ADVISORY_OUTPUT_TOKENS, AgentRunConfig, AgentRunSummary,
    CONTEXT_INSTRUMENTATION_VERSION, LoopEnd, Provider, agent_completion_config, canonicalize_goal,
    declared_checks, harness_path, requested_num_ctx, workspace_snapshot,
};
use crate::acceptance_interactions::{DEFAULT_MAX_INTERACTION_SCENARIOS, plan_interactions_in};
use crate::acceptance_ledger::AcceptanceLedgerSpec;
use crate::acceptance_plan::{DEFAULT_MAX_PLAN_ITEMS, plan_acceptance_in};
use crate::context_window::ContextWindow;
use crate::contract::{Probe, ResolvedRunContract, SuppliedContract};
use crate::conversation::ConversationRun;
use crate::guidance::NestedGuidance;
use crate::initial_context::InitialContextPacket;
use crate::profile::DomainProfile;
use crate::project_io::{ProjectFiles, RunIo};
use crate::runtime_events as events;
use crate::tools::{FileFingerprint, ToolScope, ToolSurface, tools_for_profile};
use crate::trace::TraceRecorder;
use anyhow::{Context, Result};
use mojentic::llm::models::LlmMessage;
use mojentic::llm::tools::LlmTool;
use mojentic::llm::{CompletionConfig, LlmGateway};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// A run's resolved paths and contract.
pub(super) struct RunInput {
    pub(super) experiment_dir: PathBuf,
    pub(super) goal_file: PathBuf,
    pub(super) tool_root: PathBuf,
    trace_dir: PathBuf,
    supplied_contract: SuppliedContract,
    pub(super) contract: ResolvedRunContract,
    pub(super) requested_validation_commands: Vec<String>,
}

/// The project as the run found it, to report what the run changed.
pub(super) struct RunBaseline {
    pub(super) stash: crate::stash::Inventory,
    workspace: crate::run_report::Snapshot<FileFingerprint>,
    edited_before_run: Option<Vec<String>>,
    /// Paths the harness itself writes, left out of the comparison.
    harness_files: Vec<PathBuf>,
}

pub(super) struct PlannedAcceptance {
    spec: AcceptanceLedgerSpec,
    plan_trace_file: PathBuf,
    interaction_trace_file: PathBuf,
}

/// Everything a run's turns use and its summary reports.
pub(super) struct PreparedRun {
    pub(super) io: RunIo,
    pub(super) config: AgentRunConfig,
    pub(super) completion_config: CompletionConfig,
    /// Reply like the conversation, without DONE or FAIL tokens.
    pub(super) conversational: bool,
    pub(super) input: RunInput,
    pub(super) baseline: RunBaseline,
    pub(super) trace: Arc<TraceRecorder>,
    pub(super) profile: &'static dyn DomainProfile,
    pub(super) scope: ToolScope,
    pub(super) tools: Vec<Box<dyn LlmTool>>,
    pub(super) nested_guidance: Option<NestedGuidance>,
    /// Leading user messages that pruning must keep.
    pub(super) protected_users: usize,
    initial_context: InitialContextPacket,
    acceptance: Option<PlannedAcceptance>,
    harness_source_state: crate::provenance::HarnessSourceState,
}

/// Where a run works: its project directory and the way to reach it.
pub(crate) struct Workplace {
    pub(crate) io: RunIo,
    pub(crate) tool_root: PathBuf,
}

/// Set a run up to the point of its first turn. Returns it with the
/// messages that turn starts from.
pub(super) async fn prepare_run<G: LlmGateway + ?Sized>(
    Workplace { io, tool_root }: Workplace,
    config: AgentRunConfig,
    gateway: &G,
    recovery_evidence: Option<Arc<crate::recovery::Evidence>>,
    conversation: Option<Arc<ConversationRun>>,
    cancellation: CancellationToken,
    shared_gateway: Option<Arc<dyn LlmGateway>>,
) -> Result<(PreparedRun, Vec<LlmMessage>)> {
    let completion_config = run_completion_config(&config)?;
    let input = load_run_input(&io, &config, &tool_root).await?;

    // Everyday runs reply like the conversation without keeping its session.
    let conversational = config.conversational || conversation.is_some();
    let window = WindowAccounting::resolve(&config, &completion_config);
    // An agent file too large for this window stops the run before it starts.
    if let Some(agent) = &config.agent {
        agent.check_budget(window.tokens)?;
    }
    let trace = open_run_trace(
        &io,
        &input,
        &window,
        conversation.as_ref(),
        conversational,
        recovery_evidence.as_deref(),
    )?;
    let baseline = capture_baseline(&io, &input, &trace).await;
    let harness_source_state = (io.harness_source_state)();
    let tool_surface = ToolSurface::from_variable(io.variable)?;
    trace_run_started(
        &config,
        &input,
        (io.working_dir)().ok(),
        tool_surface,
        &harness_source_state,
        &trace,
    )?;
    trace_window_settings(&config, &window, &trace)?;
    trace_starting_state(&input, &baseline, &trace)?;

    let profile = crate::profile::profile_by_ref(&input.contract.profile)?;
    let loaded = load_initial_context(
        io.files(),
        &config,
        &input,
        conversational,
        profile,
        gateway,
        &trace,
    )
    .await;
    let initial_context = fail_run_on_error(&trace, "initial_context", loaded)?;
    let planned = plan_acceptance(&io, &config, &input, gateway, &trace).await;
    let acceptance = fail_run_on_error(&trace, "acceptance_ledger", planned)?;

    let scope = configure_scope(
        &io,
        &input,
        cancellation.clone(),
        tool_surface,
        acceptance.as_ref().map(|plan| &plan.spec),
        &trace,
    )?;
    let tools = run_tools(RunToolParts {
        io: &io,
        config: &config,
        input: &input,
        context_window: window.window.as_ref(),
        profile,
        scope: &scope,
        shared_gateway,
        recovery_evidence,
        cancellation,
        trace: &trace,
    })?;
    let first_turn = assemble_first_turn(FirstTurnParts {
        io: &io,
        config: &config,
        input: &input,
        window: &window,
        conversation: conversation.as_deref(),
        conversational,
        tool_surface,
        profile,
        entry_stash: &baseline.stash,
        initial_context: &initial_context,
        acceptance: acceptance.as_ref(),
        trace: &trace,
    })?;
    trace.conversation_checkpoint(&first_turn.messages);

    let run = PreparedRun {
        io,
        config,
        completion_config,
        conversational,
        input,
        baseline,
        trace,
        profile,
        scope,
        tools,
        nested_guidance: first_turn.nested_guidance,
        protected_users: first_turn.protected_users,
        initial_context,
        acceptance,
        harness_source_state,
    };
    Ok((run, first_turn.messages))
}

/// The request controls every turn starts from.
fn run_completion_config(config: &AgentRunConfig) -> Result<CompletionConfig> {
    let mut completion_config = agent_completion_config(
        config.max_model_interactions,
        config.max_tokens,
        config.context_window_tokens,
        config.reasoning_effort,
    )?;
    completion_config.reasoning_profile = config.reasoning_profile.clone();
    completion_config.preserve_reasoning = config.preserve_reasoning;
    completion_config.validate_reasoning()?;
    Ok(completion_config)
}

/// The window the run's context is accounted against.
struct WindowAccounting {
    /// The known window, as far as the provider will use it.
    window: Option<ContextWindow>,
    /// Accounting uses the known window; `num_ctx` and run policies keep
    /// `context_window_tokens`.
    tokens: Option<usize>,
    residency: crate::residency::Settings,
}

impl WindowAccounting {
    fn resolve(config: &AgentRunConfig, completion_config: &CompletionConfig) -> Self {
        // Ollama runs each request with the num_ctx it is sent, so that bounds
        // the window Microgentic accounts against.
        let window = config
            .context_window
            .clone()
            .map(|window| match config.provider {
                Provider::Ollama => window.within_num_ctx(requested_num_ctx(completion_config)),
                Provider::Omlx | Provider::Vllm | Provider::Lmstudio => window,
            });
        Self {
            tokens: window
                .as_ref()
                .map_or(config.context_window_tokens, |window| window.tokens),
            window,
            residency: crate::residency::Settings::with(
                config.standing_context_limit,
                config.guidance_fraction,
            ),
        }
    }
}

/// Create the run's trace and connect what reports through it.
fn open_run_trace(
    io: &RunIo,
    input: &RunInput,
    window: &WindowAccounting,
    conversation: Option<&Arc<ConversationRun>>,
    conversational: bool,
    recovery_evidence: Option<&crate::recovery::Evidence>,
) -> Result<Arc<TraceRecorder>> {
    let trace = TraceRecorder::create_for_conversation(
        io,
        &input.trace_dir,
        conversation.cloned(),
        conversational,
    )?;
    let trace = Arc::new(match &window.window {
        Some(known) => trace.with_residency(crate::residency::Residency::new(
            known.clone(),
            window.residency,
        )),
        None => trace,
    });
    if let Some(session) = conversation {
        report_retained_conversation(session, &trace)?;
    }
    if let Some(evidence) = recovery_evidence {
        evidence.bind(trace.clone());
    }
    Ok(trace)
}

fn trace_window_settings(
    config: &AgentRunConfig,
    window: &WindowAccounting,
    trace: &TraceRecorder,
) -> Result<()> {
    if let Some(known) = &window.window {
        trace.event("context.window.resolved", known)?;
    }
    // Explicit settings are recorded in every mode; benchmark runs have no
    // ledger residency to carry them.
    if config.standing_context_limit.is_some() || config.guidance_fraction.is_some() {
        trace.event("context.residency.settings", window.residency)?;
    }
    Ok(())
}

/// Tool access to the project, with everything the run's tools enforce.
fn configure_scope(
    io: &RunIo,
    input: &RunInput,
    cancellation: CancellationToken,
    tool_surface: ToolSurface,
    acceptance: Option<&AcceptanceLedgerSpec>,
    trace: &Arc<TraceRecorder>,
) -> Result<ToolScope> {
    let scope = project_scope(io, input, trace)?.with_cancellation(cancellation);
    scope.configure_tool_surface(tool_surface);
    scope.configure_probes(input.contract.probes.clone())?;
    if let Some(spec) = acceptance {
        scope.configure_acceptance_ledger(spec.clone())?;
    }
    Ok(scope)
}

fn starts_tasks(config: &AgentRunConfig) -> bool {
    config.start_task == crate::start_task::StartTaskMode::Immediate
}

/// What the run's tools are built from, including what a `start_task`
/// subagent shares with this run.
struct RunToolParts<'a> {
    io: &'a RunIo,
    config: &'a AgentRunConfig,
    input: &'a RunInput,
    context_window: Option<&'a ContextWindow>,
    profile: &'a dyn DomainProfile,
    scope: &'a ToolScope,
    shared_gateway: Option<Arc<dyn LlmGateway>>,
    recovery_evidence: Option<Arc<crate::recovery::Evidence>>,
    cancellation: CancellationToken,
    trace: &'a Arc<TraceRecorder>,
}

fn run_tools(parts: RunToolParts<'_>) -> Result<Vec<Box<dyn LlmTool>>> {
    let mut tools = tools_for_profile(parts.scope, parts.profile);
    if parts.config.calculator {
        tools.push(Box::new(crate::calculator::CalculateTool));
    }
    if starts_tasks(parts.config) {
        let gateway = parts
            .shared_gateway
            .context("start_task needs a gateway the subagent can share")?;
        tools.push(Box::new(crate::start_task::StartTaskTool::new(
            crate::start_task::Subagent {
                io: parts.io.clone(),
                coordinator: parts.config.clone(),
                context_window: parts.context_window.cloned(),
                gateway,
                tool_root: parts.input.tool_root.clone(),
                evidence: parts.recovery_evidence,
                cancellation: parts.cancellation,
                trace: Arc::clone(parts.trace),
                state_dir: parts.input.experiment_dir.clone(),
                started: Default::default(),
            },
        )));
    }
    Ok(tools)
}

/// What the first turn's messages are assembled from.
struct FirstTurnParts<'a> {
    io: &'a RunIo,
    config: &'a AgentRunConfig,
    input: &'a RunInput,
    window: &'a WindowAccounting,
    conversation: Option<&'a ConversationRun>,
    conversational: bool,
    tool_surface: ToolSurface,
    profile: &'static dyn DomainProfile,
    entry_stash: &'a crate::stash::Inventory,
    initial_context: &'a InitialContextPacket,
    acceptance: Option<&'a PlannedAcceptance>,
    trace: &'a TraceRecorder,
}

struct FirstTurn {
    messages: Vec<LlmMessage>,
    nested_guidance: Option<NestedGuidance>,
    protected_users: usize,
}

/// Load the remaining guidance and assemble the messages that carry it,
/// recording what they deliver. The run's tools are already fixed.
fn assemble_first_turn(parts: FirstTurnParts<'_>) -> Result<FirstTurn> {
    let FirstTurnParts {
        io,
        config,
        input,
        window,
        conversation,
        conversational,
        tool_surface,
        profile,
        entry_stash,
        initial_context,
        acceptance,
        trace,
    } = parts;
    let agent_section = load_agent_section(config, window.tokens, trace)?;
    // Project guidance is read after the tool set is fixed and never changes
    // tools, permissions or stop policy.
    let guidance = if config.project_guidance {
        let budget_tokens =
            crate::guidance::budget_for(window.tokens, window.residency.guidance_fraction);
        discover_guidance(
            io,
            config,
            &input.tool_root,
            budget_tokens,
            conversation,
            trace,
        )?
    } else {
        ProjectGuidance::default()
    };
    let system_prompt = assemble_system_prompt(SystemPromptParts {
        base: tool_surface.adapt_system_guidance(if conversational {
            crate::conversation::system_guidance()
        } else {
            profile.system_guidance()
        }),
        calculator: config.calculator.then_some(crate::calculator::GUIDANCE),
        start_task: starts_tasks(config).then_some(crate::start_task::GUIDANCE),
        agent: agent_section.as_deref(),
        project_guidance: guidance.system_section.as_deref(),
    });
    let stash_guidance = if conversational {
        None
    } else {
        crate::stash::entry_prompt(entry_stash)
    };
    let worker_message = assemble_worker_message(WorkerMessageParts {
        base: &initial_context.worker_message,
        acceptance: acceptance.map(|plan| &plan.spec),
        probes: &input.contract.probes,
        stash_guidance: stash_guidance.as_deref(),
    });
    trace_deliveries(acceptance, input, &worker_message, trace)?;
    let protected_users = conversation.map_or(1, |session| session.protected_users());
    if let Some(residency) = trace.residency() {
        residency.set_protected_users(protected_users);
    }
    Ok(FirstTurn {
        messages: first_messages(
            conversation,
            system_prompt,
            with_guidance_notice(worker_message, guidance.notice.as_deref()),
        ),
        nested_guidance: guidance.nested,
        protected_users,
    })
}

/// Record the agent file, if the run has one, and render its system text.
fn load_agent_section(
    config: &AgentRunConfig,
    window_tokens: Option<usize>,
    trace: &TraceRecorder,
) -> Result<Option<String>> {
    let Some(agent) = &config.agent else {
        return Ok(None);
    };
    let delivery = if starts_tasks(config) {
        crate::agent_file::Delivery::SubagentNote
    } else {
        crate::agent_file::Delivery::FullSection
    };
    trace.event(
        crate::agent_file::LOADED_EVENT,
        agent.trace_payload(delivery, window_tokens),
    )?;
    Ok(Some(agent.system_text(delivery)))
}

/// The messages the first turn sends: the conversation so far with this
/// request, or this request alone.
fn first_messages(
    conversation: Option<&ConversationRun>,
    system_prompt: String,
    worker_message: String,
) -> Vec<LlmMessage> {
    match conversation {
        Some(session) => session.initial_messages(system_prompt, worker_message),
        None => vec![
            LlmMessage::system(system_prompt),
            LlmMessage::user(worker_message),
        ],
    }
}

/// Resolve the run's paths and typed contract, before any tool scope, trace,
/// prompt or LLM effect (GENERALIZATION_PLAN.md Slice 2). The legacy coding
/// adapter wraps shell-fence scraping, so `requested_validation_commands`
/// carries its ordered, deduped command strings.
async fn load_run_input(io: &RunIo, config: &AgentRunConfig, tool_root: &Path) -> Result<RunInput> {
    let files = io.files();
    let experiment_dir = files
        .canonicalize(&config.experiment_dir)
        .with_context(|| format!("canonicalizing {}", config.experiment_dir.display()))?;
    let goal_file = canonicalize_goal(
        files,
        &experiment_dir,
        config.contract_file.as_ref().unwrap_or(&config.goal_file),
    )?;
    let goal = io
        .project
        .read_to_string(&goal_file)
        .await
        .with_context(|| format!("reading goal file {}", goal_file.display()))?;
    let source = if config.contract_file.is_some() {
        crate::contract::ContractSource::Explicit {
            source_path: Some(goal_file.display().to_string()),
            json_text: goal,
        }
    } else {
        crate::contract::ContractSource::Legacy {
            goal_path: goal_file.display().to_string(),
            goal_text: goal,
        }
    };
    let budgets = crate::contract::Budgets {
        max_iterations: config.max_iterations,
        max_model_interactions: config.max_model_interactions,
        context_window_tokens: config.context_window_tokens,
        max_thinking_only_tokens: config.max_thinking_only_tokens,
        repair_exit_thinking_tokens: config.repair_exit_thinking_tokens,
    };
    let supplied_contract = crate::contract::supplied_contract_for(&source);
    let contract = crate::contract::resolve_contract(source, budgets)?;
    let requested_validation_commands = contract
        .probes
        .iter()
        .filter(|probe| !probe.command.is_empty())
        .map(|probe| probe.command.clone())
        .collect();
    let tool_root = files
        .canonicalize(tool_root)
        .with_context(|| format!("canonicalizing tool root {}", tool_root.display()))?;
    let trace_dir = config
        .trace_dir
        .clone()
        .unwrap_or_else(|| experiment_dir.join("traces"));
    Ok(RunInput {
        experiment_dir,
        goal_file,
        tool_root,
        trace_dir,
        supplied_contract,
        contract,
        requested_validation_commands,
    })
}

fn report_retained_conversation(session: &ConversationRun, trace: &TraceRecorder) -> Result<()> {
    trace.event(
        "session.context.retained",
        serde_json::json!({
            "protected_user_messages": session.protected_users(),
            "omitted_oldest_exchanges": session.omitted_exchanges,
            "scope": "tui-conversation",
            "task_policy": "fresh-per-request",
        }),
    )?;
    if session.omitted_exchanges > 0 {
        session.emit(crate::conversation::ConversationEvent::Activity {
            message: format!(
                "Context shortened: {} oldest exchanges omitted",
                session.omitted_exchanges
            ),
        });
    }
    Ok(())
}

/// Record the stash and workspace before the run touches either.
async fn capture_baseline(io: &RunIo, input: &RunInput, trace: &Arc<TraceRecorder>) -> RunBaseline {
    let commands = io.project.commands.as_ref();
    let harness_path = |path: &Path| harness_path(io.files(), path);
    let RunInput {
        tool_root,
        trace_dir,
        ..
    } = input;
    let stash = crate::stash::capture_in(commands, tool_root).await;
    // Files the harness itself writes during the run are left out. A trace
    // directory that holds the whole project (`--trace-dir .`) cannot be
    // skipped as a whole, so its trace file and planning output are.
    let mut harness_files = if tool_root.starts_with(harness_path(trace_dir)) {
        vec![
            harness_path(trace.path()),
            harness_path(&trace_dir.join("acceptance-plan")),
            harness_path(&trace_dir.join("acceptance-interactions")),
        ]
    } else {
        vec![harness_path(trace_dir)]
    };
    harness_files.push(harness_path(
        &input.experiment_dir.join("model-throughput.jsonl"),
    ));
    let edited_before_run = crate::run_report::edited_before_run(commands, tool_root).await;
    let workspace = match project_scope(io, input, trace) {
        Ok(scope) => workspace_snapshot(scope, harness_files.clone()).await,
        Err(error) => Err(format!("{error:#}")),
    };
    RunBaseline {
        stash,
        workspace,
        edited_before_run,
        harness_files,
    }
}

/// Tool access to the project as the contract allows it.
fn project_scope(io: &RunIo, input: &RunInput, trace: &Arc<TraceRecorder>) -> Result<ToolScope> {
    let rules = |scope: &crate::contract::Scope| match scope {
        crate::contract::Scope::Unrestricted => Vec::new(),
        crate::contract::Scope::Rules(rules) => rules.clone(),
    };
    ToolScope::new_profiled_in(
        io.project.clone(),
        input.tool_root.clone(),
        Arc::clone(trace),
        input.contract.profile.clone(),
        rules(&input.contract.read_scope),
        rules(&input.contract.write_scope),
    )
}

fn trace_run_started(
    config: &AgentRunConfig,
    input: &RunInput,
    process_cwd: Option<PathBuf>,
    tool_surface: ToolSurface,
    harness_source_state: &crate::provenance::HarnessSourceState,
    trace: &TraceRecorder,
) -> Result<()> {
    trace.event(
        events::RUN_STARTED,
        serde_json::json!({
            "experiment_dir": input.experiment_dir,
            "tool_root": input.tool_root,
            "process_cwd": process_cwd,
            "goal_file": input.goal_file,
            "model": config.model,
            "max_iterations": config.max_iterations,
            "max_model_interactions": config.max_model_interactions,
            "context_window_tokens": config.context_window_tokens,
            "packet_type": config.packet_type,
            "expected_output_tokens": config.expected_output_tokens,
            "provider": config.provider,
            "recovery": &config.recovery,
            "max_tokens": config.max_tokens,
            "reasoning_effort": config.reasoning_effort,
            "reasoning_profile": config.reasoning_profile,
            "preserve_reasoning": config.preserve_reasoning,
            "max_thinking_only_tokens": config.max_thinking_only_tokens,
            "repair_exit_thinking_tokens": config.repair_exit_thinking_tokens,
            "repair_handoff_policy": config.repair_handoff_policy,
            "action_boundary_interrupt_tokens": config.action_boundary_interrupt_tokens,
            "reasoning_checkpoint_tokens": config.reasoning_checkpoint_tokens,
            "assembly_policy": config.transcript_policy.as_str(),
            "transcript_policy": config.transcript_policy,
            "initial_context_catalog_file": config.initial_context_catalog_file,
            "semantic_advisor_model": config.semantic_advisor_model,
            "acceptance_ledger": config.acceptance_ledger,
            "tool_surface": tool_surface,
            "requested_validation_commands": &input.requested_validation_commands,
            "context_instrumentation_version": CONTEXT_INSTRUMENTATION_VERSION,
            "harness_package_version": env!("CARGO_PKG_VERSION"),
            "harness_source_state": harness_source_state,
        }),
    )
}

/// The stash, workspace, scope and contract the run starts from.
fn trace_starting_state(
    input: &RunInput,
    baseline: &RunBaseline,
    trace: &TraceRecorder,
) -> Result<()> {
    trace.event("agent.git_stash.entry", &baseline.stash)?;
    trace.event(
        "run.workspace.baseline",
        serde_json::json!({
            "file_count": baseline.workspace.as_ref().map_or(0, BTreeMap::len),
            "complete": baseline.workspace.is_ok(),
            "note": baseline.workspace.as_ref().err(),
            "edited_before_run": &baseline.edited_before_run,
        }),
    )?;
    trace.event(
        "packet.scope",
        serde_json::json!({
            "tool_root": input.tool_root,
            "read_allow": ["."],
            "write_allow": ["."],
            "note": "Tools are rooted at the generated project workspace."
        }),
    )?;
    let contract = &input.contract;
    trace.event(
        crate::runtime_events::AGENT_CONTRACT_SUPPLIED,
        serde_json::json!({
            "adapter_kind": contract.adapter_kind,
            "supplied": &input.supplied_contract,
        }),
    )?;
    trace.event(
        crate::runtime_events::AGENT_CONTRACT_RESOLVED,
        serde_json::json!({
            "schema_version": &contract.schema_version,
            "adapter_kind": contract.adapter_kind,
            "resolved": contract,
        }),
    )
}

/// Record a setup stage's error as the run's failure.
fn fail_run_on_error<T>(trace: &TraceRecorder, stage: &str, result: Result<T>) -> Result<T> {
    if let Err(error) = &result {
        trace.event(
            crate::runtime_events::RUN_FAILED,
            serde_json::json!({
                "stage": stage,
                "error": error.to_string(),
            }),
        )?;
    }
    result
}

fn advisor_model(config: &AgentRunConfig) -> &str {
    config
        .semantic_advisor_model
        .as_deref()
        .unwrap_or(&config.model)
}

async fn load_initial_context<G: LlmGateway + ?Sized>(
    files: &dyn ProjectFiles,
    config: &AgentRunConfig,
    input: &RunInput,
    conversational: bool,
    profile: &dyn DomainProfile,
    gateway: &G,
    trace: &TraceRecorder,
) -> Result<InitialContextPacket> {
    let catalog = match &config.initial_context_catalog_file {
        Some(catalog_file) => {
            let catalog_file = canonicalize_goal(files, &input.experiment_dir, catalog_file)?;
            Some(crate::initial_context::InitialContextCatalog::read_from(
                files,
                &catalog_file,
            )?)
        }
        None => None,
    };
    let guidance = &input.contract.guidance;
    crate::initial_context::assemble_initial_context(
        gateway,
        advisor_model(config),
        guidance,
        if conversational {
            guidance.clone()
        } else {
            profile.run_guidance(guidance)
        },
        catalog.as_ref(),
        trace,
    )
    .await
}

/// Ask the advisor for the acceptance ledger, when the run keeps one.
async fn plan_acceptance<G: LlmGateway + ?Sized>(
    io: &RunIo,
    config: &AgentRunConfig,
    input: &RunInput,
    gateway: &G,
    trace: &TraceRecorder,
) -> Result<Option<PlannedAcceptance>> {
    if !config.acceptance_ledger {
        return Ok(None);
    }
    let advisor_model = advisor_model(config);
    let plan_summary = plan_acceptance_in(
        io,
        gateway,
        advisor_model,
        &input.contract.guidance,
        &input.trace_dir.join("acceptance-plan"),
        DEFAULT_MAX_PLAN_ITEMS,
        ACCEPTANCE_LEDGER_ADVISORY_OUTPUT_TOKENS,
    )
    .await?;
    let interaction_summary = plan_interactions_in(
        io,
        gateway,
        advisor_model,
        &input.contract.guidance,
        &plan_summary.plan,
        &input.trace_dir.join("acceptance-interactions"),
        DEFAULT_MAX_INTERACTION_SCENARIOS,
        ACCEPTANCE_LEDGER_ADVISORY_OUTPUT_TOKENS,
    )
    .await?;
    let spec =
        AcceptanceLedgerSpec::from_plans(&plan_summary.plan, &interaction_summary.interactions)?;
    trace.event(
        crate::runtime_events::ACCEPTANCE_LEDGER_PLANNED,
        serde_json::json!({
            "authority": "coverage_only",
            "advisor_model": advisor_model,
            "atomic_item_count": plan_summary.plan.items.len(),
            "interaction_scenario_count": interaction_summary.interactions.scenarios.len(),
            "entry_count": spec.entries.len(),
            "plan_attempts": plan_summary.attempts,
            "interaction_attempts": interaction_summary.attempts,
            "plan_trace_file": plan_summary.trace_file,
            "interaction_trace_file": interaction_summary.trace_file,
        }),
    )?;
    Ok(Some(PlannedAcceptance {
        spec,
        plan_trace_file: plan_summary.trace_file,
        interaction_trace_file: interaction_summary.trace_file,
    }))
}

#[derive(Default)]
struct ProjectGuidance {
    system_section: Option<String>,
    /// Says which guidance changed since the conversation's last request.
    notice: Option<String>,
    nested: Option<NestedGuidance>,
}

fn discover_guidance(
    io: &RunIo,
    config: &AgentRunConfig,
    tool_root: &Path,
    budget_tokens: usize,
    conversation: Option<&ConversationRun>,
    trace: &TraceRecorder,
) -> Result<ProjectGuidance> {
    let home = (io.variable)("HOME").map(PathBuf::from);
    let discovery = crate::guidance::discover_in(
        io.files(),
        &crate::guidance::Sources {
            project: tool_root,
            home: home.as_deref(),
            user_file: config.user_guidance_file.as_deref(),
            budget_tokens,
        },
    );
    trace.event(
        "context.guidance.discovered",
        crate::guidance::trace_payload(&discovery),
    )?;
    if let Some(residency) = trace.residency() {
        residency.activate_guidance(trace, &discovery)?;
    }
    let notice = conversation
        .and_then(|session| session.note_guidance(crate::guidance::fingerprints(&discovery)));
    if let Some(notice) = &notice {
        trace.event(
            "context.guidance.changed",
            serde_json::json!({ "notice": notice }),
        )?;
    }
    Ok(ProjectGuidance {
        system_section: crate::guidance::system_section(&discovery),
        notice,
        nested: Some(NestedGuidance::new(&discovery)),
    })
}

/// The system prompt's sections, already loaded, in the order they appear.
struct SystemPromptParts<'a> {
    base: String,
    // A tool's guidance travels with the tool, so runs without it are
    // unchanged.
    calculator: Option<&'a str>,
    start_task: Option<&'a str>,
    // An agent file, like project guidance, is text in the system context
    // and changes nothing else. It comes before project guidance, which is
    // more specific and wins where the two conflict.
    agent: Option<&'a str>,
    project_guidance: Option<&'a str>,
}

fn assemble_system_prompt(parts: SystemPromptParts<'_>) -> String {
    let mut prompt = parts.base;
    for tool_guidance in [parts.calculator, parts.start_task].into_iter().flatten() {
        prompt.push('\n');
        prompt.push_str(tool_guidance);
    }
    for section in [parts.agent, parts.project_guidance].into_iter().flatten() {
        prompt.push_str(section);
    }
    prompt
}

/// The first user message's sections, in the order they appear.
struct WorkerMessageParts<'a> {
    base: &'a str,
    acceptance: Option<&'a AcceptanceLedgerSpec>,
    probes: &'a [Probe],
    stash_guidance: Option<&'a str>,
}

fn assemble_worker_message(parts: WorkerMessageParts<'_>) -> String {
    let message = worker_message_with_acceptance_ledger(parts.base, parts.acceptance);
    let message = worker_message_with_declared_probes(&message, parts.probes);
    match parts.stash_guidance {
        Some(guidance) => format!("{message}\n\n{guidance}"),
        None => message,
    }
}

/// Add the guidance change notice, which ends the message and is left out of
/// the delivered-contract measurements.
fn with_guidance_notice(message: String, notice: Option<&str>) -> String {
    match notice {
        Some(notice) => format!("{message}\n\n{notice}"),
        None => message,
    }
}

/// Record the acceptance ledger and probes the worker message carries.
fn trace_deliveries(
    acceptance: Option<&PlannedAcceptance>,
    input: &RunInput,
    worker_message: &str,
    trace: &TraceRecorder,
) -> Result<()> {
    let worker_message_chars = worker_message.chars().count();
    if let Some(plan) = acceptance {
        let entries = &plan.spec.entries;
        trace.event(
            crate::runtime_events::ACCEPTANCE_LEDGER_DELIVERED,
            serde_json::json!({
                "authority": "coverage_only",
                "entry_ids": entries.iter().map(|entry| entry.id.as_str()).collect::<Vec<_>>(),
                "entry_count": entries.len(),
                "worker_message_chars": worker_message_chars,
                "plan_trace_file": plan.plan_trace_file,
                "interaction_trace_file": plan.interaction_trace_file,
            }),
        )?;
    }
    let probes = &input.contract.probes;
    if !probes.is_empty() {
        let ids = |wanted: fn(&Probe) -> bool| {
            probes
                .iter()
                .filter(|probe| wanted(probe))
                .map(|probe| probe.id.as_str())
                .collect::<Vec<_>>()
        };
        trace.event(
            crate::runtime_events::AGENT_CONTRACT_PROBES_DELIVERED,
            serde_json::json!({
                "probe_ids": ids(|_| true),
                "command_probe_ids": ids(|probe| !probe.command.is_empty()),
                "assertion_probe_ids": ids(|probe| probe.assertion.is_some()),
                "worker_message_chars": worker_message_chars,
            }),
        )?;
    }
    Ok(())
}

/// Tools that act on source or run a probe without a free-form command.
pub(super) fn is_action_only_tool(name: &str) -> bool {
    matches!(
        name,
        "edit_file"
            | "replace_file_lines"
            | "insert_file_lines"
            | "apply_patch"
            | "apply_change_set"
            | "write_file"
            | "execute_probe"
    )
}

/// Tools a constrained repair may use: the action-only ones and the shell.
pub(super) fn is_repair_tool(name: &str) -> bool {
    is_action_only_tool(name) || name == "shell_command"
}

/// Compare the project with its baseline and report how the run ended.
pub(super) async fn finish_run(run: PreparedRun, end: LoopEnd) -> Result<AgentRunSummary> {
    let PreparedRun {
        io,
        config,
        input,
        baseline,
        trace,
        scope,
        initial_context,
        acceptance,
        harness_source_state,
        ..
    } = run;
    let LoopEnd {
        outcome,
        withheld,
        final_summary,
        messages,
        requested_validation_ledger,
    } = end;
    // No outcome means the turns ran out before one was reached.
    if outcome.is_none() {
        let final_policy = scope.policy_snapshot();
        if final_policy.validation_required_after_write {
            trace.event(
                "agent.validation.required_after_edit_at_max_iterations",
                serde_json::json!({
                    "max_iterations": config.max_iterations,
                    "policy": final_policy,
                    "final_summary": final_summary,
                }),
            )?;
        }
    }
    let outcome = outcome
        .unwrap_or_else(|| exhausted_outcome(withheld, config.max_iterations, &final_summary));
    let stash_final =
        crate::stash::capture_in(io.project.commands.as_ref(), &input.tool_root).await;
    trace.event(
        "agent.git_stash.exit",
        serde_json::json!({
            "baseline": baseline.stash, "current": stash_final,
            "comparison": crate::stash::compare(&baseline.stash, &stash_final),
        }),
    )?;
    scope.observe_runtime(crate::runtime::RuntimeEvent::RunFinished);
    let mut harness_files = baseline.harness_files;
    if let Some(plan) = &acceptance {
        harness_files.extend([
            harness_path(io.files(), &plan.plan_trace_file),
            harness_path(io.files(), &plan.interaction_trace_file),
        ]);
    }
    let workspace_final = match &baseline.workspace {
        Ok(_) => workspace_snapshot(scope.clone(), harness_files).await,
        // A second walk would only repeat why the first one failed.
        Err(note) => Err(note.clone()),
    };
    let changes = crate::run_report::workspace_changes(
        &baseline.workspace,
        &workspace_final,
        baseline.edited_before_run,
    );
    let state = scope.runtime_state_snapshot();
    let checks = crate::run_report::RunChecks {
        declared: declared_checks(&input.contract.probes, &state, &requested_validation_ledger),
        observed: scope.observed_commands(),
        unchecked_paths: state.pending_evidence_paths.into_keys().collect(),
    };

    let summary = AgentRunSummary {
        provider: config.provider,
        experiment_dir: input.experiment_dir,
        tool_root: input.tool_root,
        goal_file: input.goal_file,
        trace_file: trace.path().to_path_buf(),
        model: config.model,
        max_iterations: config.max_iterations,
        max_model_interactions: config.max_model_interactions,
        context_window_tokens: config.context_window_tokens,
        packet_type: config.packet_type,
        expected_output_tokens: config.expected_output_tokens,
        max_tokens: config.max_tokens,
        reasoning_effort: config.reasoning_effort,
        reasoning_profile: config.reasoning_profile,
        preserve_reasoning: config.preserve_reasoning,
        max_thinking_only_tokens: config.max_thinking_only_tokens,
        repair_exit_thinking_tokens: config.repair_exit_thinking_tokens,
        repair_handoff_policy: config.repair_handoff_policy,
        action_boundary_interrupt_tokens: config.action_boundary_interrupt_tokens,
        reasoning_checkpoint_tokens: config.reasoning_checkpoint_tokens,
        transcript_policy: config.transcript_policy,
        initial_context_catalog_file: config.initial_context_catalog_file,
        semantic_advisor_model: config.semantic_advisor_model,
        acceptance_ledger: config.acceptance_ledger,
        acceptance_ledger_entry_count: acceptance
            .as_ref()
            .map_or(0, |plan| plan.spec.entries.len()),
        acceptance_plan_trace_file: acceptance.as_ref().map(|plan| plan.plan_trace_file.clone()),
        acceptance_interactions_trace_file: acceptance.map(|plan| plan.interaction_trace_file),
        required_initial_context_ids: initial_context.required_ids,
        advisory_selected_context_ids: initial_context.advisory_selected_ids,
        excluded_initial_context_ids: initial_context.excluded_ids,
        final_summary,
        outcome,
        changes,
        checks,
        harness_source_state,
    };
    trace.event(events::RUN_FINISHED, &summary)?;
    trace.conversation_checkpoint(&messages);
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The accounting for a run on `provider` that configures 8,192 tokens.
    fn accounting(provider: Provider, known: Option<ContextWindow>) -> WindowAccounting {
        let config = AgentRunConfig {
            provider,
            context_window_tokens: Some(8_192),
            context_window: known,
            ..crate::recovery_test_io::config(Path::new("/project"))
        };
        WindowAccounting::resolve(&config, &run_completion_config(&config).unwrap())
    }

    #[test]
    fn only_ollama_limits_the_known_window_to_num_ctx() {
        let known = ContextWindow::configured(Some(262_144), None);
        let limited = accounting(Provider::Ollama, Some(known.clone()));
        assert_eq!(limited.tokens, Some(8_192));
        assert_eq!(
            limited.window,
            Some(ContextWindow {
                tokens: Some(8_192),
                advertised_tokens: Some(262_144),
                ..known.clone()
            })
        );

        for provider in [Provider::Omlx, Provider::Vllm, Provider::Lmstudio] {
            let whole = accounting(provider, Some(known.clone()));
            assert_eq!(whole.tokens, Some(262_144), "{provider:?}");
            assert_eq!(whole.window, Some(known.clone()), "{provider:?}");
        }
    }

    #[test]
    fn without_a_known_window_accounting_uses_the_configured_tokens() {
        let fallback = accounting(Provider::Ollama, None);
        assert_eq!(fallback.tokens, Some(8_192));
        assert_eq!(fallback.window, None);
    }

    #[test]
    fn system_prompt_sections_keep_their_order_and_separators() {
        let parts = || SystemPromptParts {
            base: "BASE".into(),
            calculator: None,
            start_task: None,
            agent: None,
            project_guidance: None,
        };
        assert_eq!(assemble_system_prompt(parts()), "BASE");
        assert_eq!(
            assemble_system_prompt(SystemPromptParts {
                calculator: Some("CALCULATOR"),
                start_task: Some("START TASK"),
                agent: Some("\n\nAGENT"),
                project_guidance: Some("\n\nPROJECT"),
                ..parts()
            }),
            "BASE\nCALCULATOR\nSTART TASK\n\nAGENT\n\nPROJECT"
        );
    }

    #[test]
    fn worker_message_sections_keep_their_order() {
        let acceptance = AcceptanceLedgerSpec {
            schema_version: "test".into(),
            entries: Vec::new(),
        };
        let probes = [Probe::command("check", "make check")];
        let message = assemble_worker_message(WorkerMessageParts {
            base: "BASE",
            acceptance: Some(&acceptance),
            probes: &probes,
            stash_guidance: Some("STASH"),
        });
        let message = with_guidance_notice(message, Some("NOTICE"));
        let positions: Vec<usize> = [
            "BASE",
            &acceptance.render_worker_packet(),
            "Authoritative validation contract:",
            "\n\nSTASH",
            "\n\nNOTICE",
        ]
        .iter()
        .map(|section| message.find(*section).expect("every section is present"))
        .collect();
        assert!(positions.is_sorted(), "{message}");
        assert!(message.ends_with("STASH\n\nNOTICE"));
    }

    #[test]
    fn a_run_with_no_extras_gets_its_message_unchanged() {
        let message = assemble_worker_message(WorkerMessageParts {
            base: "BASE",
            acceptance: None,
            probes: &[],
            stash_guidance: None,
        });
        assert_eq!(with_guidance_notice(message, None), "BASE");
    }

    #[test]
    fn only_a_repair_that_may_diagnose_gets_the_shell() {
        for name in [
            "edit_file",
            "replace_file_lines",
            "insert_file_lines",
            "apply_patch",
            "apply_change_set",
            "write_file",
            "execute_probe",
        ] {
            assert!(is_repair_tool(name) && is_action_only_tool(name), "{name}");
        }
        assert!(is_repair_tool("shell_command"));
        assert!(!is_action_only_tool("shell_command"));
        for name in ["read_file", "start_task", "calculate"] {
            assert!(
                !is_repair_tool(name) && !is_action_only_tool(name),
                "{name}"
            );
        }
    }
}
