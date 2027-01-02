use crate::project_io::{FileKind, ProjectFiles, RunIo};
use crate::runtime_events as events;
use anyhow::{Context, Result, bail};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const TEMPLATE: &str = include_str!("transcript_template.html");
const EVIDENCE_SCHEMA: &str = "transcript_evidence.v1";

#[derive(Debug, Clone)]
pub struct RenderTranscriptConfig {
    pub inputs: Vec<PathBuf>,
    pub output: PathBuf,
    pub title: String,
    pub evidence_file: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RenderTranscriptSummary {
    pub output: PathBuf,
    pub session_count: usize,
    pub model_call_count: usize,
    pub exact_request_snapshot_count: usize,
}

#[derive(Debug, Clone, Deserialize)]
struct EvidenceFile {
    schema_version: String,
    #[serde(default)]
    sessions: Vec<IndependentEvidence>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
struct IndependentEvidence {
    #[serde(default)]
    trace: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    reward: Option<String>,
    #[serde(default)]
    passed: usize,
    #[serde(default)]
    failed: usize,
    #[serde(default)]
    output: String,
}

#[derive(Debug, Clone, Serialize)]
struct TranscriptDocument<'a> {
    title: &'a str,
    sessions: &'a [Session],
}

#[derive(Debug, Clone, Serialize)]
struct Session {
    id: String,
    trace: String,
    model: Option<String>,
    profile: Option<String>,
    runtime_seconds: Option<f64>,
    turns: usize,
    calls: Vec<ModelCall>,
    reasoning_chars: usize,
    request_snapshot_count: usize,
    exact_request_trace: bool,
    final_summary: String,
    hard_stop: Option<EventCard>,
    evidence: IndependentEvidence,
    legacy_initial_user_message: Option<String>,
    fidelity_notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct ModelCall {
    index: usize,
    turn: usize,
    depth: usize,
    at: Option<f64>,
    context: Value,
    request: Option<Value>,
    request_messages: Vec<Value>,
    reasoning: String,
    reasoning_reported_chars: usize,
    reasoning_complete: bool,
    assistant: String,
    assistant_reported_chars: usize,
    assistant_complete: bool,
    response: Value,
    response_tool_calls: Vec<Value>,
    tools: Vec<ToolCard>,
    harness: Vec<EventCard>,
}

#[derive(Debug, Clone, Serialize)]
struct ToolCard {
    kind: String,
    name: String,
    at: Option<f64>,
    summary: String,
    success: Option<bool>,
    payload: Value,
}

#[derive(Debug, Clone, Serialize)]
struct EventCard {
    kind: String,
    at: Option<f64>,
    title: String,
    summary: String,
    severity: &'static str,
    payload: Value,
}

#[derive(Debug)]
struct TraceRecord {
    timestamp: Option<Timestamp>,
    kind: String,
    payload: Value,
}

/// Render trace files, and those found below directories, as one HTML page.
///
/// ```no_run
/// use adaptive_agent_harness::transcript::{RenderTranscriptConfig, render_transcript};
///
/// let summary = render_transcript(RenderTranscriptConfig {
///     inputs: vec!["traces".into()],
///     output: "transcript.html".into(),
///     title: "Runs".into(),
///     evidence_file: None,
/// })?;
/// println!("{} sessions", summary.session_count);
/// # Ok::<(), anyhow::Error>(())
/// ```
pub fn render_transcript(config: RenderTranscriptConfig) -> Result<RenderTranscriptSummary> {
    render_transcript_in(RunIo::real().files(), config)
}

pub(crate) fn render_transcript_in(
    files: &dyn ProjectFiles,
    config: RenderTranscriptConfig,
) -> Result<RenderTranscriptSummary> {
    if config.inputs.is_empty() {
        bail!("at least one trace file or directory is required");
    }
    let evidence = match &config.evidence_file {
        Some(path) => {
            let text = files
                .read_to_string(path)
                .with_context(|| format!("reading transcript evidence {}", path.display()))?;
            parse_evidence(path, &text)?
        }
        None => Vec::new(),
    };
    let trace_files = discover_trace_files(files, &config.inputs)?;
    if trace_files.is_empty() {
        bail!("no harness JSONL traces found");
    }

    let mut sessions = Vec::new();
    for path in trace_files {
        let bytes = files
            .read(&path)
            .with_context(|| format!("opening trace {}", path.display()))?;
        let text = crate::project_io::utf8(bytes)
            .with_context(|| format!("reading {}", path.display()))?;
        sessions.extend(traced_session(&path, &text, &evidence)?);
    }
    let (html, summary) = render_sessions(sessions, config.output, &config.title)?;
    if let Some(parent) = summary
        .output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
    {
        files
            .create_dir_all(parent)
            .with_context(|| format!("creating transcript directory {}", parent.display()))?;
    }
    files
        .write(&summary.output, html.as_bytes())
        .with_context(|| format!("writing transcript {}", summary.output.display()))?;
    Ok(summary)
}

/// The session a trace's text records, with the evidence supplied for it.
/// `None` when the trace is not of a run.
fn traced_session(
    path: &Path,
    text: &str,
    evidence: &[IndependentEvidence],
) -> Result<Option<Session>> {
    Ok(parse_session(path, text)?.map(|mut session| {
        session.evidence = match_evidence(evidence, path, &session.id);
        session
    }))
}

/// The transcript page for these sessions and what it holds.
fn render_sessions(
    mut sessions: Vec<Session>,
    output: PathBuf,
    title: &str,
) -> Result<(String, RenderTranscriptSummary)> {
    if sessions.is_empty() {
        bail!("no input contained a run.started harness event");
    }
    sessions.sort_by(|left, right| left.id.cmp(&right.id));

    let data = serde_json::to_string(&TranscriptDocument {
        title,
        sessions: &sessions,
    })?
    .replace("</", "<\\/");
    let html = TEMPLATE
        .replace("__TRANSCRIPT_TITLE__", &escape_html(title))
        .replace("__TRANSCRIPT_DATA__", &data);
    let summary = RenderTranscriptSummary {
        output,
        session_count: sessions.len(),
        model_call_count: sessions.iter().map(|session| session.calls.len()).sum(),
        exact_request_snapshot_count: sessions
            .iter()
            .map(|session| session.request_snapshot_count)
            .sum(),
    };
    Ok((html, summary))
}

/// The page and summary for trace texts already in memory.
#[cfg(test)]
pub(crate) fn render_traces(
    traces: &[(PathBuf, String)],
    title: &str,
) -> Result<(String, RenderTranscriptSummary)> {
    let mut sessions = Vec::new();
    for (path, text) in traces {
        sessions.extend(traced_session(path, text, &[])?);
    }
    render_sessions(sessions, PathBuf::from("transcript.html"), title)
}

fn discover_trace_files(files: &dyn ProjectFiles, inputs: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut traces = BTreeSet::new();
    for input in inputs {
        if files.is_file(input) {
            traces.insert(
                files
                    .canonicalize(input)
                    .with_context(|| format!("canonicalizing trace file {}", input.display()))?,
            );
            continue;
        }
        if !files.is_dir(input) {
            bail!("trace input does not exist: {}", input.display());
        }
        for entry in files.walk_unignored(input) {
            let (path, kind) = entry.with_context(|| format!("walking {}", input.display()))?;
            if kind == FileKind::File
                && path.extension().and_then(|value| value.to_str()) == Some("jsonl")
            {
                traces.insert(
                    files
                        .canonicalize(&path)
                        .with_context(|| format!("canonicalizing trace file {}", path.display()))?,
                );
            }
        }
    }
    Ok(traces.into_iter().collect())
}

/// The sessions an evidence file's text describes; `path` is for messages.
fn parse_evidence(path: &Path, text: &str) -> Result<Vec<IndependentEvidence>> {
    let evidence: EvidenceFile = serde_json::from_str(text)
        .with_context(|| format!("decoding transcript evidence {}", path.display()))?;
    if evidence.schema_version != EVIDENCE_SCHEMA {
        bail!(
            "unsupported transcript evidence schema {:?}; expected {EVIDENCE_SCHEMA}",
            evidence.schema_version
        );
    }
    for item in &evidence.sessions {
        if item.trace.is_none() && item.label.is_none() {
            bail!("each transcript evidence entry requires trace or label");
        }
    }
    Ok(evidence.sessions)
}

fn match_evidence(items: &[IndependentEvidence], trace: &Path, label: &str) -> IndependentEvidence {
    let trace_text = trace.display().to_string();
    items
        .iter()
        .find(|item| {
            item.trace.as_deref() == Some(trace_text.as_str())
                || item.label.as_deref() == Some(label)
        })
        .cloned()
        .unwrap_or_else(|| IndependentEvidence {
            output: "No independent evidence supplied for this session.".to_string(),
            ..Default::default()
        })
}

fn parse_session(path: &Path, text: &str) -> Result<Option<Session>> {
    let records = parse_records(path, text)?;
    if !records
        .iter()
        .any(|record| record.kind == events::RUN_STARTED)
    {
        return Ok(None);
    }
    let started = records.first().and_then(|record| record.timestamp);
    let last = records.last().and_then(|record| record.timestamp);
    let mut session = SessionBuilder::new(started);
    for record in records {
        session.observe(record);
    }
    Ok(Some(session.finish(path, last)))
}

/// A session in progress, built from a trace's records in order.
#[derive(Default)]
struct SessionBuilder {
    started: Option<Timestamp>,
    model: Option<String>,
    profile: Option<String>,
    legacy_initial_user_message: Option<String>,
    calls: Vec<ModelCall>,
    final_summary: String,
    /// The last hard stop seen.
    hard_stop: Option<EventCard>,
}

impl SessionBuilder {
    fn new(started: Option<Timestamp>) -> Self {
        Self {
            started,
            ..Self::default()
        }
    }

    /// Take in one record. What a model call did belongs to the last call
    /// opened; before the first one there is nothing to attach it to.
    fn observe(&mut self, record: TraceRecord) {
        let at = elapsed_seconds(self.started, record.timestamp);
        let TraceRecord { kind, payload, .. } = record;
        let current_call = self.calls.last_mut();
        match kind.as_str() {
            events::RUN_STARTED => self.model = owned_text(payload.get("model")),
            events::AGENT_CONTRACT_RESOLVED => {
                self.profile = owned_text(payload.pointer("/resolved/profile/id"));
            }
            events::INITIAL_CONTEXT_ASSEMBLED => {
                self.legacy_initial_user_message = owned_text(payload.get("worker_message"));
            }
            events::LLM_CONTEXT_ASSEMBLY_LEDGER => {
                let index = self.calls.len() + 1;
                self.calls.push(ModelCall::opened(index, at, payload));
            }
            events::LLM_PROVIDER_REQUEST_ASSEMBLED => {
                if let Some(call) = current_call.filter(|call| call.matches(&payload)) {
                    call.request = Some(payload);
                }
            }
            events::LLM_RECOVERY_LIFECYCLE | events::LLM_RECOVERY_FINAL_FAILURE => {
                if let Some(call) = current_call {
                    call.harness.push(recovery_card(kind, at, payload));
                }
            }
            events::LLM_STREAM_THINKING => {
                if let Some(call) = current_call {
                    append_stream_text(
                        &mut call.reasoning,
                        &mut call.reasoning_reported_chars,
                        &mut call.reasoning_complete,
                        &payload,
                    );
                }
            }
            events::AGENT_STREAM_CHUNK | events::LLM_STREAM_CONTENT => {
                if let Some(call) = current_call {
                    append_stream_text(
                        &mut call.assistant,
                        &mut call.assistant_reported_chars,
                        &mut call.assistant_complete,
                        &payload,
                    );
                }
            }
            events::LLM_CONTEXT_ASSEMBLY_RESPONSE => {
                if let Some(call) = current_call {
                    call.response = payload;
                }
            }
            events::LLM_RESPONSE_TOOL_CALL_NORMALIZED => {
                if let Some(call) = current_call.filter(|call| call.matches(&payload)) {
                    call.response_tool_calls.push(payload);
                }
            }
            events::AGENT_TURN_FINISHED => {
                if let Some(call) = current_call {
                    call.fill_missing_reply(&payload);
                }
            }
            kind if is_tool_event(kind) => {
                if let Some(call) = current_call {
                    call.tools.push(tool_card(kind, at, payload));
                }
            }
            kind if is_harness_event(kind) => self.record_harness_event(kind, at, payload),
            _ => {}
        }
    }

    fn record_harness_event(&mut self, kind: &str, at: Option<f64>, payload: Value) {
        let (mut title, summary) = harness_summary(kind, &payload);
        let mut severity = severity_for(kind, &payload);
        if kind == events::RUN_FINISHED {
            // Only a stop recorded before this event explains the finish.
            if self.hard_stop.is_some() {
                title = "Harness stopped".to_string();
                severity = "danger";
            }
            self.final_summary = owned_text(payload.get("final_summary")).unwrap_or_default();
        }
        let card = EventCard {
            kind: kind.to_string(),
            at,
            title,
            summary,
            severity,
            payload,
        };
        if kind.contains("hard_failed") {
            self.hard_stop = Some(card.clone());
        }
        if let Some(call) = self.calls.last_mut() {
            call.harness.push(card);
        }
    }

    /// The session, with its totals. `last` is the time of the last record.
    fn finish(self, path: &Path, last: Option<Timestamp>) -> Session {
        let mut calls = self.calls;
        annotate_request_messages(&mut calls);
        let request_snapshot_count = calls.iter().filter(|call| call.request.is_some()).count();
        let exact_request_trace = !calls.is_empty() && request_snapshot_count == calls.len();
        Session {
            id: label_for_trace(path),
            trace: path.display().to_string(),
            model: self.model,
            profile: self.profile,
            runtime_seconds: elapsed_seconds(self.started, last),
            turns: calls.iter().map(|call| call.turn).max().unwrap_or_default(),
            reasoning_chars: calls.iter().map(|call| call.reasoning_reported_chars).sum(),
            request_snapshot_count,
            exact_request_trace,
            final_summary: self.final_summary,
            hard_stop: self.hard_stop,
            evidence: IndependentEvidence::default(),
            legacy_initial_user_message: self.legacy_initial_user_message,
            fidelity_notes: fidelity_notes(
                exact_request_trace,
                request_snapshot_count,
                calls.len(),
            ),
            calls,
        }
    }
}

impl ModelCall {
    /// The call a context ledger starts, before anything came back.
    fn opened(index: usize, at: Option<f64>, payload: Value) -> Self {
        Self {
            index,
            turn: value_usize(&payload, "turn"),
            depth: value_usize(&payload, "llm_call_depth"),
            at,
            context: payload,
            request: None,
            request_messages: Vec::new(),
            reasoning: String::new(),
            reasoning_reported_chars: 0,
            reasoning_complete: true,
            assistant: String::new(),
            assistant_reported_chars: 0,
            assistant_complete: true,
            response: Value::Null,
            response_tool_calls: Vec::new(),
            tools: Vec::new(),
            harness: Vec::new(),
        }
    }

    /// Whether `payload` names this call's turn and depth.
    fn matches(&self, payload: &Value) -> bool {
        value_usize(payload, "turn") == self.turn
            && value_usize(payload, "llm_call_depth") == self.depth
    }

    /// Use the finished turn's response when no reply text was streamed.
    fn fill_missing_reply(&mut self, payload: &Value) {
        if self.assistant.is_empty()
            && let Some(response) = owned_text(payload.get("response"))
        {
            self.assistant_reported_chars = response.chars().count();
            self.assistant = response;
        }
    }
}

fn recovery_card(kind: String, at: Option<f64>, payload: Value) -> EventCard {
    let failed = payload
        .get("failure")
        .is_some_and(|failure| !failure.is_null())
        || kind.ends_with("failure");
    EventCard {
        kind,
        at,
        title: "Request recovery".to_string(),
        summary: owned_text(payload.get("transition"))
            .unwrap_or_else(|| "Final failure".to_string()),
        severity: if failed { "warning" } else { "info" },
        payload,
    }
}

fn tool_card(kind: &str, at: Option<f64>, payload: Value) -> ToolCard {
    ToolCard {
        kind: kind.to_string(),
        name: kind
            .trim_start_matches(events::TOOL_CALL_KIND_PREFIX)
            .to_string(),
        at,
        summary: tool_summary(kind, &payload),
        success: payload.get("success").and_then(Value::as_bool),
        payload,
    }
}

/// What the reader may conclude about the requests shown.
fn fidelity_notes(
    exact_request_trace: bool,
    request_snapshot_count: usize,
    call_count: usize,
) -> Vec<String> {
    if exact_request_trace {
        vec![format!(
            "Exact provider-bound requests retained for all {call_count} model calls."
        )]
    } else {
        vec![
            format!(
                "Legacy or partial trace: exact provider-bound requests retained for {request_snapshot_count} of {call_count} model calls."
            ),
            "Missing request text cannot be reconstructed from component measurements or policy events.".to_string(),
        ]
    }
}

fn owned_text(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).map(str::to_string)
}

/// A trace's records. An incomplete last line, left by a run that is still
/// going or was killed, is dropped.
fn parse_records(path: &Path, text: &str) -> Result<Vec<TraceRecord>> {
    let mut records = Vec::new();
    for (index, line) in text.split_inclusive('\n').enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let value: Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(_) if !line.ends_with('\n') => break,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("decoding {} line {}", path.display(), index + 1));
            }
        };
        records.push(TraceRecord {
            timestamp: value
                .get("timestamp")
                .and_then(Value::as_str)
                .and_then(parse_time),
            kind: value
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            payload: value.get("payload").cloned().unwrap_or(Value::Null),
        });
    }
    Ok(records)
}

fn annotate_request_messages(calls: &mut [ModelCall]) {
    let mut previous = Vec::new();
    for call in calls {
        let messages = call
            .request
            .as_ref()
            .and_then(|request| request.get("messages"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let components = call
            .context
            .get("components")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        call.request_messages = messages
            .iter()
            .enumerate()
            .map(|(index, message)| {
                let continuity = if previous.is_empty() {
                    "initial"
                } else if index >= previous.len() {
                    "new"
                } else if previous[index] == *message {
                    "retained"
                } else {
                    "changed"
                };
                let mut annotated = message
                    .as_object()
                    .cloned()
                    .unwrap_or_else(|| Map::from_iter([("content".to_string(), message.clone())]));
                annotated.insert("index".to_string(), json!(index));
                annotated.insert("continuity".to_string(), json!(continuity));
                annotated.insert(
                    "inclusion_reason".to_string(),
                    components
                        .get(index)
                        .and_then(|component| component.get("inclusion_reason"))
                        .cloned()
                        .unwrap_or_else(|| json!("provider_bound_message")),
                );
                Value::Object(annotated)
            })
            .collect();
        if !messages.is_empty() {
            previous = messages;
        }
    }
}

fn append_stream_text(
    target: &mut String,
    reported_chars: &mut usize,
    complete: &mut bool,
    payload: &Value,
) {
    let preview = payload
        .get("preview")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let chars = payload
        .get("chars")
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or_else(|| preview.chars().count());
    target.push_str(preview);
    *reported_chars += chars;
    if preview.chars().count() != chars {
        *complete = false;
    }
}

fn parse_time(value: &str) -> Option<Timestamp> {
    value.parse().ok()
}

fn elapsed_seconds(start: Option<Timestamp>, end: Option<Timestamp>) -> Option<f64> {
    start
        .zip(end)
        .map(|(start, end)| end.duration_since(start).as_millis() as f64 / 1_000.0)
}

fn value_usize(value: &Value, key: &str) -> usize {
    value
        .get(key)
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or_default()
}

fn label_for_trace(path: &Path) -> String {
    path.components()
        .filter_map(|component| component.as_os_str().to_str())
        .find(|component| {
            let bytes = component.as_bytes();
            bytes.len() > 4
                && bytes.first() == Some(&b'r')
                && bytes.get(1).is_some_and(u8::is_ascii_digit)
                && bytes.get(2).is_some_and(u8::is_ascii_digit)
                && bytes.get(3) == Some(&b'-')
        })
        .map(str::to_string)
        .or_else(|| {
            path.file_stem()
                .and_then(|value| value.to_str())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "session".to_string())
}

fn is_tool_event(kind: &str) -> bool {
    matches!(
        kind,
        events::TOOL_LIST_TREE
            | events::TOOL_READ_FILE
            | events::TOOL_WRITE_FILE
            | events::TOOL_EDIT_FILE
            | events::TOOL_PATCH_FILE
            | events::TOOL_SHELL_COMMAND
            | events::TOOL_EXECUTE_PROBE
    )
}

fn is_harness_event(kind: &str) -> bool {
    kind == events::RUN_FINISHED
        || kind == events::RUN_FAILED
        || kind.starts_with("agent.validation")
        || kind.starts_with("agent.stage")
        || kind.starts_with("agent.terminal")
        || kind.starts_with("agent.action_boundary")
        || kind.starts_with("agent.pre_source_action_only")
        || kind.starts_with("agent.turn.empty")
        || kind.starts_with("agent.turn.hidden")
        || kind.starts_with("agent.contract.probes")
        || kind.starts_with("agent.git_stash")
        || kind.starts_with("llm.thinking_only_stream")
}

fn tool_summary(kind: &str, payload: &Value) -> String {
    match kind {
        events::TOOL_SHELL_COMMAND => {
            let command = payload
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .lines()
                .next()
                .unwrap_or_default();
            let status = payload
                .get("status")
                .map_or("?".to_string(), Value::to_string);
            format!("{} · exit {status}", truncate(command, 96))
        }
        events::TOOL_WRITE_FILE => format!(
            "{} · {} bytes written",
            payload.get("path").and_then(Value::as_str).unwrap_or("?"),
            value_usize(payload, "bytes_written")
        ),
        events::TOOL_LIST_TREE => format!("{} entries", value_usize(payload, "entry_count")),
        _ => payload
            .get("path")
            .or_else(|| payload.get("probe_id"))
            .and_then(Value::as_str)
            .unwrap_or(kind)
            .to_string(),
    }
}

fn harness_summary(kind: &str, payload: &Value) -> (String, String) {
    match kind {
        events::AGENT_VALIDATION_REPAIR_REQUIRED => (
            "Repair mode entered".to_string(),
            payload
                .get("failure_text")
                .and_then(Value::as_str)
                .unwrap_or("Validation failed")
                .to_string(),
        ),
        events::AGENT_VALIDATION_REPAIR_NO_ACTION => (
            "Repair turn produced no action".to_string(),
            format!(
                "Consecutive no-action turns: {}",
                value_usize(payload, "consecutive_no_action_turns")
            ),
        ),
        events::AGENT_STAGE_FIRST_SOURCE_MUTATION => (
            "First source mutation".to_string(),
            payload
                .get("paths")
                .and_then(Value::as_array)
                .map(|paths| {
                    paths
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default(),
        ),
        events::AGENT_VALIDATION_PROBE_OBSERVED => (
            format!(
                "Validation {}",
                if payload.get("success").and_then(Value::as_bool) == Some(true) {
                    "passed"
                } else {
                    "failed"
                }
            ),
            truncate(
                payload
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                180,
            ),
        ),
        events::LLM_THINKING_ONLY_STREAM_ACTION_TRANSITIONED => (
            "Thinking cap transitioned to action".to_string(),
            "The next call was constrained toward a concrete action.".to_string(),
        ),
        "agent.pre_source_action_only.scheduled" => (
            "Pre-source action-only handoff scheduled".to_string(),
            "The next outer turn will disable reasoning and expose action tools only.".to_string(),
        ),
        "agent.pre_source_action_only.started" => (
            "Pre-source action-only handoff started".to_string(),
            "Native reasoning is disabled; read, list, and arbitrary shell tools are withheld."
                .to_string(),
        ),
        "agent.pre_source_action_only.completed" => (
            "Pre-source action-only handoff completed".to_string(),
            format!(
                "Source mutation: {}; validation probe: {}",
                payload
                    .get("source_mutated")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                payload
                    .get("validation_probed")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            ),
        ),
        "agent.pre_source_action_only.aborted" => (
            "Pre-source action-only aborted".to_string(),
            format!(
                "Reason: {}; source mutation: {}; validation probe: {}",
                payload
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown"),
                payload
                    .get("source_mutated")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                payload
                    .get("validation_probed")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            ),
        ),
        events::RUN_FINISHED => (
            "Harness finished".to_string(),
            payload
                .get("final_summary")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        ),
        events::RUN_FAILED => (
            "Harness failed".to_string(),
            payload
                .get("error")
                .or_else(|| payload.get("stage"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        ),
        _ if kind.contains("repair_hard_failed") => (
            "Repair hard stop".to_string(),
            "The harness stopped repeated repair reasoning without an edit or probe.".to_string(),
        ),
        _ => (kind.replace(['.', '_'], " "), String::new()),
    }
}

fn severity_for(kind: &str, payload: &Value) -> &'static str {
    if kind.contains("hard_failed") || kind == events::RUN_FAILED {
        "danger"
    } else if payload.get("success").and_then(Value::as_bool) == Some(false)
        || kind.contains("repair")
        || kind.contains("no_action")
        || kind == events::AGENT_GIT_STASH_DONE_REJECTED
    {
        "warning"
    } else if payload.get("success").and_then(Value::as_bool) == Some(true)
        || kind.ends_with("resolved")
        || kind == events::RUN_FINISHED
    {
        "success"
    } else {
        "neutral"
    }
}

fn truncate(value: &str, limit: usize) -> String {
    value.chars().take(limit).collect()
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_io::memory::MemoryProject;

    #[test]
    fn renders_exact_context_continuity_and_generic_evidence() {
        let records = [
            json!({"timestamp":"2026-01-01T00:00:00Z","kind":"run.started","payload":{"model":"qwen"}}),
            json!({"timestamp":"2026-01-01T00:00:01Z","kind":"llm.context_assembly.ledger","payload":{"turn":1,"llm_call_depth":0,"utilization":0.1}}),
            json!({"timestamp":"2026-01-01T00:00:01Z","kind":"llm.provider_request.assembled","payload":{"turn":1,"llm_call_depth":0,"messages":[{"role":"system","content":"system"},{"role":"user","content":"task"}],"tools":[],"completion":{}}}),
            json!({"timestamp":"2026-01-01T00:00:02Z","kind":"llm.stream.thinking","payload":{"preview":"inspect","chars":7}}),
            json!({"timestamp":"2026-01-01T00:00:02Z","kind":"llm.response.tool_call.normalized","payload":{"schema_version":"response_tool_call.v1","turn":1,"llm_call_depth":0,"response_index":0,"response_tool_call_count":1,"tool_call_id":"call-0","tool_name":"read_file","arguments_json":"{\"path\":\"src/lib.rs\"}","arguments_complete":true}}),
            json!({"timestamp":"2026-01-01T00:00:03Z","kind":"tool.list_tree","payload":{"entry_count":0}}),
            json!({"timestamp":"2026-01-01T00:00:04Z","kind":"llm.context_assembly.ledger","payload":{"turn":1,"llm_call_depth":1,"utilization":0.2}}),
            json!({"timestamp":"2026-01-01T00:00:04Z","kind":"llm.provider_request.assembled","payload":{"turn":1,"llm_call_depth":1,"messages":[{"role":"system","content":"system"},{"role":"user","content":"task"},{"role":"tool","content":"empty"}],"tools":[],"completion":{}}}),
            json!({"timestamp":"2026-01-01T00:00:04Z","kind":"agent.validation.repair_hard_failed","payload":{}}),
            json!({"timestamp":"2026-01-01T00:00:05Z","kind":"run.finished","payload":{"final_summary":"DONE"}}),
        ];
        let trace: String = records.iter().map(|record| format!("{record}\n")).collect();
        let evidence = parse_evidence(
            Path::new("evidence.json"),
            &json!({"schema_version":EVIDENCE_SCHEMA,"sessions":[{"label":"r01-adaptive-test","reward":"1","passed":2,"failed":0,"output":"PASSED"}]}).to_string(),
        )
        .unwrap();
        let session = traced_session(
            Path::new("r01-adaptive-test/traces/run.jsonl"),
            &trace,
            &evidence,
        )
        .unwrap()
        .expect("the trace records a run");
        assert_eq!(session.evidence.output, "PASSED");

        let (html, summary) =
            render_sessions(vec![session], "transcript.html".into(), "Test </script>").unwrap();

        assert_eq!(summary.session_count, 1);
        assert_eq!(summary.model_call_count, 2);
        assert_eq!(summary.exact_request_snapshot_count, 2);
        assert!(html.starts_with("<!doctype html>"));
        assert!(html.contains("Causal exchange timeline"));
        assert!(html.contains("\\/script>"));
        assert!(html.contains("\"continuity\":\"retained\""));
        assert!(html.contains("\"continuity\":\"new\""));
        assert!(html.contains("\"response_tool_calls\":[{"));
        assert!(html.contains("src/lib.rs"));
        assert!(html.contains("\"title\":\"Harness stopped\""));
        assert!(html.contains("\"severity\":\"danger\""));
        assert!(!html.contains("<script src="));
        assert!(!html.contains("<link"));
    }

    #[test]
    fn a_declared_probe_call_has_a_tool_card_named_by_its_id() {
        let trace: String = [
            json!({"timestamp":"2026-01-01T00:00:00Z","kind":"run.started","payload":{}}),
            json!({"timestamp":"2026-01-01T00:00:01Z","kind":"llm.context_assembly.ledger","payload":{"turn":1,"llm_call_depth":0}}),
            json!({"timestamp":"2026-01-01T00:00:02Z","kind":"tool.execute_probe","payload":{"probe_id":"unit-tests","success":true}}),
        ]
        .iter()
        .map(|record| format!("{record}\n"))
        .collect();

        let session = parse_session(Path::new("run.jsonl"), &trace)
            .unwrap()
            .expect("the trace records a run");

        let [card] = session.calls[0].tools.as_slice() else {
            panic!("expected one tool card: {:?}", session.calls[0].tools);
        };
        assert_eq!(card.name, "execute_probe");
        assert_eq!(card.summary, "unit-tests");
        assert_eq!(card.success, Some(true));
    }

    #[test]
    fn a_partial_trace_keeps_each_part_of_its_session() {
        let context = |turn: usize| json!({"turn":turn,"llm_call_depth":0});
        let request =
            json!({"turn":2,"llm_call_depth":0,"messages":[{"role":"user","content":"task"}]});
        let recovered = json!({"transition":"retrying","failure":null});
        let exhausted = json!({"transition":"exhausted","failure":"timeout"});
        let trace: String = [
            (0, "run.started", json!({"model":"qwen"})),
            (
                1,
                "agent.contract.resolved",
                json!({"resolved":{"profile":{"id":"coding"}}}),
            ),
            (
                1,
                "initial_context.assembled",
                json!({"worker_message":"Do the task."}),
            ),
            // Before the first model call, so it belongs to none.
            (1, "tool.read_file", json!({"path":"early.txt"})),
            (2, "llm.context_assembly.ledger", context(1)),
            // Another call's request and tool call.
            (
                2,
                "llm.provider_request.assembled",
                json!({"turn":1,"llm_call_depth":1,"messages":[]}),
            ),
            (
                2,
                "llm.provider_request.assembled",
                json!({"turn":9,"llm_call_depth":0,"messages":[]}),
            ),
            (
                2,
                "llm.response.tool_call.normalized",
                json!({"turn":1,"llm_call_depth":1,"tool_name":"read_file"}),
            ),
            (
                3,
                "llm.stream.thinking",
                json!({"preview":"plan","chars":4}),
            ),
            (3, "agent.stream.chunk", json!({"preview":"Hel","chars":10})),
            (4, "llm.recovery.lifecycle", recovered.clone()),
            (4, "llm.recovery.lifecycle", exhausted.clone()),
            (4, "llm.recovery.final_failure", json!({})),
            (4, "agent.turn.finished", json!({"response":"Hello there"})),
            (5, "agent.validation.repair_hard_failed", json!({})),
            (6, "llm.context_assembly.ledger", context(2)),
            (6, "llm.provider_request.assembled", request.clone()),
            // Nothing streamed, so the finished turn supplies the reply.
            (7, "agent.turn.finished", json!({"response":"caf\u{e9}"})),
            (7, "agent.action_boundary.hard_failed", json!({"turn":2})),
            (8, "run.finished", json!({"final_summary":"stopped"})),
        ]
        .into_iter()
        .map(|(second, kind, payload)| {
            let timestamp = format!("2026-01-01T00:00:0{second}Z");
            format!(
                "{}\n",
                json!({"timestamp":timestamp,"kind":kind,"payload":payload})
            )
        })
        .collect();

        let session = parse_session(Path::new("run.jsonl"), &trace)
            .unwrap()
            .expect("the trace records a run");

        let last_hard_stop = json!({
            "kind": "agent.action_boundary.hard_failed",
            "at": 7.0,
            "title": "agent action boundary hard failed",
            "summary": "",
            "severity": "danger",
            "payload": {"turn": 2},
        });
        let recovery = |kind: &str, summary: &str, severity: &str, payload: Value| {
            json!({
                "kind": kind,
                "at": 4.0,
                "title": "Request recovery",
                "summary": summary,
                "severity": severity,
                "payload": payload,
            })
        };
        assert_eq!(
            serde_json::to_value(session).unwrap(),
            json!({
                "id": "run",
                "trace": "run.jsonl",
                "model": "qwen",
                "profile": "coding",
                "runtime_seconds": 8.0,
                "turns": 2,
                "calls": [
                    {
                        "index": 1,
                        "turn": 1,
                        "depth": 0,
                        "at": 2.0,
                        "context": context(1),
                        "request": null,
                        "request_messages": [],
                        "reasoning": "plan",
                        "reasoning_reported_chars": 4,
                        "reasoning_complete": true,
                        "assistant": "Hel",
                        "assistant_reported_chars": 10,
                        "assistant_complete": false,
                        "response": null,
                        "response_tool_calls": [],
                        "tools": [],
                        "harness": [
                            recovery("llm.recovery.lifecycle", "retrying", "info", recovered),
                            recovery("llm.recovery.lifecycle", "exhausted", "warning", exhausted),
                            recovery(
                                "llm.recovery.final_failure",
                                "Final failure",
                                "warning",
                                json!({}),
                            ),
                            {
                                "kind": "agent.validation.repair_hard_failed",
                                "at": 5.0,
                                "title": "Repair hard stop",
                                "summary": "The harness stopped repeated repair reasoning without an edit or probe.",
                                "severity": "danger",
                                "payload": {},
                            },
                        ],
                    },
                    {
                        "index": 2,
                        "turn": 2,
                        "depth": 0,
                        "at": 6.0,
                        "context": context(2),
                        "request": request,
                        "request_messages": [{
                            "role": "user",
                            "content": "task",
                            "index": 0,
                            "continuity": "initial",
                            "inclusion_reason": "provider_bound_message",
                        }],
                        "reasoning": "",
                        "reasoning_reported_chars": 0,
                        "reasoning_complete": true,
                        "assistant": "caf\u{e9}",
                        "assistant_reported_chars": 4,
                        "assistant_complete": true,
                        "response": null,
                        "response_tool_calls": [],
                        "tools": [],
                        "harness": [
                            last_hard_stop,
                            {
                                "kind": "run.finished",
                                "at": 8.0,
                                "title": "Harness stopped",
                                "summary": "stopped",
                                "severity": "danger",
                                "payload": {"final_summary": "stopped"},
                            },
                        ],
                    },
                ],
                "reasoning_chars": 4,
                "request_snapshot_count": 1,
                "exact_request_trace": false,
                "final_summary": "stopped",
                "hard_stop": last_hard_stop,
                "evidence": {
                    "trace": null,
                    "label": null,
                    "reward": null,
                    "passed": 0,
                    "failed": 0,
                    "output": "",
                },
                "legacy_initial_user_message": "Do the task.",
                "fidelity_notes": [
                    "Legacy or partial trace: exact provider-bound requests retained for 1 of 2 model calls.",
                    "Missing request text cannot be reconstructed from component measurements or policy events.",
                ],
            })
        );
    }

    fn trace(model: &str) -> String {
        [
            json!({"timestamp":"2026-01-01T00:00:00Z","kind":"run.started","payload":{"model":model}}),
            json!({"timestamp":"2026-01-01T00:00:05Z","kind":"run.finished","payload":{"final_summary":"DONE"}}),
        ]
        .iter()
        .map(|record| format!("{record}\n"))
        .collect()
    }

    fn store(project: &MemoryProject, path: &str, content: &str) -> PathBuf {
        let path = project.path().join(path);
        project.create_dir_all(path.parent().unwrap()).unwrap();
        project.write(&path, content).unwrap();
        path
    }

    fn render(
        project: &MemoryProject,
        inputs: Vec<PathBuf>,
        output: PathBuf,
    ) -> Result<RenderTranscriptSummary> {
        render_transcript_in(
            project,
            RenderTranscriptConfig {
                inputs,
                output,
                title: "Runs".into(),
                evidence_file: None,
            },
        )
    }

    #[test]
    fn nested_and_hidden_traces_are_found_once_and_the_page_is_written() {
        let project = MemoryProject::new();
        let nested = store(&project, "traces/a/one.jsonl", &trace("one"));
        let hidden = store(&project, "traces/.kept/two.jsonl", &trace("two"));
        store(&project, "traces/notes.txt", "not a trace");
        let inputs = vec![nested.clone(), project.path().join("traces")];
        assert_eq!(
            discover_trace_files(&project, &inputs).unwrap(),
            [hidden, nested]
        );

        let output = project.path().join("reports/new/transcript.html");
        let summary = render(&project, inputs, output.clone()).unwrap();

        assert_eq!(summary.session_count, 2);
        let html = project.read_to_string(&output).unwrap();
        assert!(html.starts_with("<!doctype html>"));
        assert!(html.contains("\"model\":\"one\"") && html.contains("\"model\":\"two\""));
    }

    #[test]
    fn missing_inputs_and_directories_without_traces_are_refused() {
        let project = MemoryProject::new();
        let output = project.path().join("transcript.html");
        let missing = project.path().join("missing");
        let error = render(&project, vec![missing.clone()], output.clone()).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("trace input does not exist: {}", missing.display())
        );

        store(&project, "notes.txt", "not a trace");
        let root = project.path().to_owned();
        let error = render(&project, vec![root], output.clone()).unwrap_err();
        assert_eq!(error.to_string(), "no harness JSONL traces found");
        assert!(!project.exists(output));
    }

    /// Hidden traces are found, and `.gitignore` applies only once the
    /// directory is in a repository.
    fn ignore_rules_need_a_repository(files: &dyn ProjectFiles, root: &Path) {
        for directory in [".kept", "logs/deep"] {
            files.create_dir_all(&root.join(directory)).unwrap();
        }
        for (path, content) in [
            (".gitignore", "ignored.jsonl\n"),
            (".kept/run.jsonl", ""),
            ("logs/deep/ignored.jsonl", ""),
            ("logs/deep/run.jsonl", ""),
        ] {
            files.write(&root.join(path), content.as_bytes()).unwrap();
        }
        let root = files.canonicalize(root).unwrap();
        let found = |input: &str| -> Vec<PathBuf> {
            discover_trace_files(files, &[root.join(input)])
                .unwrap()
                .into_iter()
                .map(|path| path.strip_prefix(&root).unwrap().to_owned())
                .collect()
        };
        let all = [
            ".kept/run.jsonl",
            "logs/deep/ignored.jsonl",
            "logs/deep/run.jsonl",
        ];
        assert_eq!(found(""), all.map(PathBuf::from));

        files.create_dir_all(&root.join(".git")).unwrap();
        assert_eq!(found(""), [all[0], all[2]].map(PathBuf::from));
        // The repository's rules also reach an input below its root.
        assert_eq!(found("logs"), [PathBuf::from(all[2])]);
    }

    #[test]
    fn hidden_traces_are_found_and_ignore_rules_need_a_repository() {
        let project = MemoryProject::new();
        ignore_rules_need_a_repository(&project, project.path());
    }

    #[test]
    #[ignore = "integration: the real file system, with the temporary directory outside any repository"]
    fn the_real_walk_finds_hidden_traces_and_ignore_rules_need_a_repository() {
        let directory = tempfile::tempdir().unwrap();
        for ancestor in directory.path().canonicalize().unwrap().ancestors() {
            assert!(
                !ancestor.join(".git").exists() && !ancestor.join(".jj").exists(),
                "{} is a repository; set TMPDIR to a directory outside one",
                ancestor.display()
            );
        }
        ignore_rules_need_a_repository(&crate::project_io::DiskFiles, directory.path());
    }

    #[test]
    fn trace_label_accepts_generic_replicate_arm_names() {
        let path = Path::new("/benchmark/runs/cell/r02-repair-2k/job/trial/agent/traces/run.jsonl");

        assert_eq!(label_for_trace(path), "r02-repair-2k");
    }

    #[test]
    fn rejects_unknown_evidence_schema() {
        let evidence = r#"{"schema_version":"unknown","sessions":[]}"#;

        let error = parse_evidence(Path::new("evidence.json"), evidence).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("unsupported transcript evidence schema")
        );
    }

    #[test]
    fn ignores_an_incomplete_final_trace_record() {
        let trace = concat!(
            "{\"timestamp\":\"2026-01-01T00:00:00Z\",\"kind\":\"run.started\",\"payload\":{}}\n",
            "{\"timestamp\":\"2026-01-01T00:00:01Z\",\"kind\":\"llm.stream.progress\"",
        );

        let records = parse_records(Path::new("run.jsonl"), trace).unwrap();

        assert_eq!(records.len(), 1);
        assert_eq!(records[0].kind, "run.started");
    }

    #[test]
    fn rejects_a_malformed_complete_trace_record() {
        let error = parse_records(Path::new("run.jsonl"), "{not-json}\n").unwrap_err();

        assert!(error.to_string().contains("line 1"));
    }
}
