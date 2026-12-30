//! TUI-only continuity and presentation. Ordinary runs never create this state.
use crate::agent::{AgentRunConfig, AgentRunSummary, Provider};
pub(crate) use crate::context_snapshot::ContextSnapshot;
use crate::context_snapshot::RequestFacts;
use crate::project_io::{ProjectFiles, RunIo};
use crate::runtime_events as events;
use anyhow::{Context, Result, bail};
use mojentic::llm::gateway::ReasoningEffort;
use mojentic::llm::models::{LlmMessage, MessageRole};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

/// Private worker protocol; never emitted by `run` or benchmark adapters.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
pub(crate) enum ConversationEvent {
    ReplyStarted,
    Content {
        text: String,
    },
    /// A piece of the model's thinking, as the provider streams it.
    ThinkingDelta {
        text: String,
    },
    /// Nested project guidance was shown to the model.
    GuidanceInjected {
        path: String,
    },
    /// A model-requested tool call, before it runs. `call_id` is empty when the
    /// provider gave none; the view then matches results by name and order.
    ToolStarted {
        call_id: String,
        name: String,
        arguments: Value,
    },
    ToolFinished {
        call_id: String,
        name: String,
        ok: bool,
        /// The start of the tool's result, for presenters that show it.
        preview: String,
    },
    /// The runtime's token estimate for the next model request, and the
    /// context window when the model table or provider gives one.
    ContextUsage {
        used_tokens: usize,
        window_tokens: Option<usize>,
        /// Standing items in the request (guidance files now, skills later),
        /// when the run records residency.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        standing_items: Option<usize>,
    },
    /// What the model received in the request just assembled, bounded for
    /// the view's context panel.
    ContextSnapshot {
        snapshot: ContextSnapshot,
    },
    Activity {
        message: String,
    },
    Finished {
        summary: Value,
    },
    Failed {
        message: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SessionState {
    schema_version: String,
    pub(crate) root: PathBuf,
    pub(crate) provider: Provider,
    pub(crate) model: String,
    pub(crate) reasoning_effort: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) max_tokens: Option<usize>,
    /// The model interaction limit the last exchange used; sessions saved
    /// before it was recorded have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) max_model_interactions: Option<usize>,
    pub(crate) preserve_reasoning: bool,
    pub(crate) messages: Vec<LlmMessage>,
    pub(crate) last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) agent_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) config_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) standing_context_limit: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) guidance_fraction: Option<f64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) resume_notice: bool,
    /// Paths and hashes of the project guidance the last exchange used.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    guidance: Vec<(String, String)>,
    /// The model's context window as the provider gave it, so later
    /// exchanges do not ask again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context_window: Option<crate::context_window::ContextWindow>,
}

const MAX_STATE_BYTES: usize = 64 * 1024 * 1024;

pub(crate) fn load_saved(files: &dyn ProjectFiles, path: &Path) -> Result<SessionState> {
    let bytes = files
        .read_up_to(path, MAX_STATE_BYTES as u64 + 1)
        .with_context(|| format!("reading saved conversation {}", path.display()))?;
    let state = decode_state(&bytes)?;
    if state.schema_version != "microgentic_conversation.v1" {
        bail!("unsupported saved conversation version");
    }
    validate_history(&state.messages)?;
    Ok(state)
}

fn decode_state(bytes: &[u8]) -> Result<SessionState> {
    if bytes.len() > MAX_STATE_BYTES {
        bail!("conversation state exceeds the 64 MiB limit");
    }
    serde_json::from_slice(bytes).context("reading conversation state")
}

pub(crate) fn save_saved(
    files: &dyn ProjectFiles,
    path: &Path,
    state: &SessionState,
) -> Result<()> {
    let mut content = serde_json::to_vec(state)?;
    content.push(b'\n');
    files
        .replace(path, &content)
        .context("saving conversation state")
}

#[derive(Debug)]
pub(crate) struct ConversationRun {
    state: Mutex<SessionState>,
    prompt: String,
    protected_users: usize,
    events: UnboundedSender<ConversationEvent>,
    pub(crate) omitted_exchanges: usize,
    requests: Mutex<RequestTracking>,
    /// Removed from everything the view is told.
    secrets: Vec<String>,
}

/// What the context panel needs to remember between requests in one exchange.
#[derive(Debug, Default)]
struct RequestTracking {
    count: usize,
    /// Fingerprints of the messages in the previous request, or of the
    /// retained history before the first one.
    previous: HashSet<u64>,
    /// From the latest context ledger, which precedes each request.
    window_tokens: Option<usize>,
    /// The latest ledger's residency records, for the panel.
    residency: Vec<Value>,
}

/// Fingerprints of retained history, redacted as the trace recorder redacts
/// the request it is later compared with.
fn history_fingerprints(messages: &[LlmMessage], secrets: &[String]) -> HashSet<u64> {
    messages
        .iter()
        .filter_map(|message| serde_json::to_value(message).ok())
        .map(|mut message| {
            crate::recovery::redact_value(&mut message, secrets);
            crate::context_snapshot::fingerprint(&message)
        })
        .collect()
}

pub(crate) fn system_guidance() -> String {
    [
        "You are Microgentic, a helpful conversational assistant with coding tools available.",
        "Respond to the user's message in the context of this conversation. No engineering task is assumed.",
        "Greetings, questions, explanations, and discussion can receive ordinary conversational replies without tools or validation.",
        "Perform work only when the user requests it, including clear follow-up authorization in the conversation. Discussed possibilities and quoted examples are not instructions to execute. Ask a concise question if the intended work is unclear.",
        "Use tools when the requested work or answer requires them. Do not inspect the project, create files, change code, or run commands just because this conversation is open.",
        "All file tool paths and shell commands are rooted at the current project directory.",
        "When working on code, inspect relevant files before guessing their contents. Use bounded file reads and focused edits; preserve unrelated work and existing Git stashes.",
        "Use edit_file for existing source edits. Use write_file for new files, or for existing source only after reading the complete current file and preserving unrelated content.",
        "After source changes, obtain fresh deterministic validation before claiming the work is complete. Repair reported failures narrowly and rerun the appropriate check. Earlier conversation observations are not fresh validation.",
        "For requested new projects, use the requested language and layout, and create an appropriate .gitignore. Do not assume Rust or create Cargo files without a request for that project.",
        "Ignore generated build, dependency, cache, and virtual-environment directories unless the request requires them.",
        "Answer naturally with useful results, explanations, or concrete blockers. A visible conversational reply ends the exchange; DONE and FAIL tokens are not required.",
    ].join("\n")
}

pub(crate) fn message_document(message: String) -> String {
    // Conversation examples are data, not declared acceptance probes.
    json!({"guidance": message, "probes": []}).to_string()
}

impl ConversationRun {
    fn open(
        io: &RunIo,
        path: &Path,
        config: &AgentRunConfig,
        prompt: String,
        events: UnboundedSender<ConversationEvent>,
    ) -> Result<Self> {
        let root = io.files().canonicalize(&(io.working_dir)()?)?;
        let parent = path
            .parent()
            .context("session state needs a parent directory")?;
        if io.files().canonicalize(parent)?.starts_with(&root) {
            bail!("conversation state must be outside the project directory");
        }
        let saved = io.files().read_up_to(path, MAX_STATE_BYTES as u64 + 1);
        let mut state = match saved {
            Ok(bytes) => decode_state(&bytes)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => SessionState {
                schema_version: "microgentic_conversation.v1".into(),
                root: root.clone(),
                provider: config.provider,
                model: config.model.clone(),
                reasoning_effort: config.reasoning_effort,
                max_tokens: config.max_tokens,
                max_model_interactions: Some(config.max_model_interactions),
                preserve_reasoning: config.preserve_reasoning,
                messages: Vec::new(),
                last_error: None,
                agent_path: None,
                config_path: None,
                standing_context_limit: None,
                guidance_fraction: None,
                resume_notice: false,
                guidance: Vec::new(),
                context_window: None,
            },
            Err(error) => return Err(error.into()),
        };
        if state.schema_version != "microgentic_conversation.v1"
            || state.root != root
            || state.provider != config.provider
            || state.model != config.model
            || state.preserve_reasoning != config.preserve_reasoning
        {
            bail!(
                "conversation belongs to different project or model settings; start a new TUI session"
            );
        }
        validate_history(&state.messages)?;
        // Effort is a request control, not conversation identity. Retain the
        // completed native history and record the setting used for this request.
        state.reasoning_effort = config.reasoning_effort;
        state.max_tokens = Some(
            config
                .max_tokens
                .unwrap_or(crate::agent::DEFAULT_MAX_TOKENS),
        );
        state.max_model_interactions = Some(config.max_model_interactions);
        state.agent_path = config.agent.as_ref().map(|agent| agent.path.clone());
        state.standing_context_limit = config.standing_context_limit;
        state.guidance_fraction = config.guidance_fraction;
        // Reserve half the input allowance for the new task, tools and repairs.
        // Remove complete oldest exchanges only; never split a tool-call batch.
        let output_limit = config
            .max_tokens
            .unwrap_or(crate::agent::DEFAULT_MAX_TOKENS);
        let input_allowance = match config.context_window_tokens {
            Some(window) if output_limit >= window => {
                bail!(
                    "output token limit {output_limit} leaves no input space in the configured context window of {window} tokens; resume with a smaller --max-tokens value"
                );
            }
            Some(window) => window - output_limit,
            // The fallback is a history budget, not evidence of the provider's
            // context size. Preserve its ordinary input allowance when the
            // requested output limit exceeds that unverified estimate.
            None => 32768usize.saturating_sub(output_limit).max(16384),
        };
        let allowance = input_allowance.saturating_mul(4) / 2;
        let omitted_exchanges = trim_history(&mut state.messages, allowance);
        let protected_users = state
            .messages
            .iter()
            .filter(|m| m.role == MessageRole::User)
            .count()
            + 1;
        let secrets = io.credentials();
        let requests = Mutex::new(RequestTracking {
            previous: history_fingerprints(&state.messages, &secrets),
            ..RequestTracking::default()
        });
        Ok(Self {
            state: Mutex::new(state),
            prompt,
            protected_users,
            events,
            omitted_exchanges,
            requests,
            secrets,
        })
    }

    /// Record this exchange's guidance, and return a notice for the model
    /// when it differs from what the conversation used before. The first
    /// exchange needs no notice.
    pub(crate) fn note_guidance(&self, current: Vec<(String, String)>) -> Option<String> {
        let mut state = self.state.lock().expect("conversation mutex poisoned");
        let notice = if state.messages.is_empty() {
            None
        } else {
            crate::guidance::change_notice(&state.guidance, &current)
        };
        state.guidance = current;
        notice
    }

    /// The accounting window: the one this conversation already learned from
    /// the provider, or a fresh discovery, which is kept when it succeeds.
    async fn context_window(
        &self,
        io: &RunIo,
        configured: crate::context_window::ContextWindow,
        provider: Provider,
        model: &str,
    ) -> crate::context_window::ContextWindow {
        use crate::context_window::WindowSource;
        if configured.source != WindowSource::Explicit {
            let cached = self
                .state
                .lock()
                .expect("conversation mutex poisoned")
                .context_window
                .clone();
            if let Some(window) = cached {
                return crate::context_window::ContextWindow {
                    cached: true,
                    discovery_ms: None,
                    ..window
                };
            }
        }
        let window = configured
            .discover_in(io.models.as_ref(), provider, model)
            .await;
        if window.source == WindowSource::Provider {
            self.state
                .lock()
                .expect("conversation mutex poisoned")
                .context_window = Some(window.clone());
        }
        window
    }

    pub(crate) fn protected_users(&self) -> usize {
        self.protected_users
    }

    pub(crate) fn initial_messages(&self, system: String, mut task: String) -> Vec<LlmMessage> {
        let state = self.state.lock().expect("conversation mutex poisoned");
        if state.resume_notice {
            task.push_str("\n\n[Microgentic session notice: this conversation was reopened after quitting. Earlier messages and tool results are historical observations. Inspect current project state and obtain fresh validation before relying on earlier results. Do not replay completed tool calls. No interrupted generation or engineering execution has been resumed.]");
        }
        if let Some(error) = &state.last_error {
            task.push_str(&format!("\n\n[Microgentic session notice: the previous request stopped: {error}. Only completed responses and tool batches were retained. Inspect current project state before relying on earlier tool observations.]"));
        }
        let mut messages = vec![LlmMessage::system(system)];
        messages.extend(state.messages.clone());
        messages.push(LlmMessage::user(task));
        messages
    }

    /// Save only complete native responses/tool batches, not partial streams or
    /// old task-scoped system/probe/repair instructions. Keep actual user prompts.
    pub(crate) fn checkpoint(&self, messages: &[LlmMessage]) {
        let mut users = 0;
        let history: Vec<_> = messages
            .iter()
            .filter_map(|message| match message.role {
                MessageRole::System => None,
                MessageRole::User => {
                    users += 1;
                    if users > self.protected_users {
                        None
                    } else if users == self.protected_users {
                        Some(LlmMessage::user(&self.prompt))
                    } else {
                        Some(message.clone())
                    }
                }
                _ => Some(message.clone()),
            })
            .collect();
        // A partially completed multi-tool batch must never become replayable.
        if validate_history(&history).is_ok() {
            self.state
                .lock()
                .expect("conversation mutex poisoned")
                .messages = history;
        }
    }

    pub(crate) fn emit(&self, event: ConversationEvent) {
        let _ = self.events.send(event);
    }

    /// Tell the view about a requested call. The arguments are the model's
    /// own, credential-redacted like traces and with long strings shortened,
    /// because the view only needs enough to summarize the call.
    pub(crate) fn tool_requested(&self, call: &mojentic::llm::models::LlmToolCall) {
        let mut arguments = call
            .arguments
            .iter()
            .collect::<std::collections::BTreeMap<_, _>>()
            .into_iter()
            .map(|(key, value)| (key.clone(), shorten_strings(value)))
            .collect::<serde_json::Map<_, _>>()
            .into();
        crate::recovery::redact_value(&mut arguments, &self.secrets);
        self.emit(ConversationEvent::ToolStarted {
            call_id: call.id.clone().unwrap_or_default(),
            name: call.name.clone(),
            arguments,
        });
    }

    /// Tell the view a call finished. The preview is redacted like traces and
    /// bounded, because presenters show at most a short result.
    pub(crate) fn tool_finished(
        &self,
        call: &mojentic::llm::models::LlmToolCall,
        ok: bool,
        content: &str,
    ) {
        let mut preview = Value::String(content.chars().take(VIEW_PREVIEW_CHARS).collect());
        crate::recovery::redact_value(&mut preview, &self.secrets);
        self.emit(ConversationEvent::ToolFinished {
            call_id: call.id.clone().unwrap_or_default(),
            name: call.name.clone(),
            ok,
            preview: preview.as_str().unwrap_or_default().to_owned(),
        });
    }

    /// Turn the exact assembled request into the context panel's bounded
    /// snapshot. The payload is the trace record's, so already redacted.
    fn snapshot_request(&self, payload: &Value) {
        let mut requests = self.requests.lock().expect("request tracking poisoned");
        requests.count += 1;
        let facts = RequestFacts {
            request: requests.count,
            protected_users: self.protected_users,
            current_prompt: &self.prompt,
            omitted_exchanges: self.omitted_exchanges,
            window_tokens: requests.window_tokens,
        };
        let (mut snapshot, seen) =
            crate::context_snapshot::build(payload, &facts, &requests.previous);
        crate::context_snapshot::attach_residency(&mut snapshot, &requests.residency);
        requests.previous = seen;
        drop(requests);
        self.emit(ConversationEvent::ContextSnapshot { snapshot });
    }

    pub(crate) fn observe(&self, kind: &str, payload: &Value) {
        if kind == events::CONTEXT_GUIDANCE_NESTED_INJECTED {
            self.emit(ConversationEvent::GuidanceInjected {
                path: payload["path"].as_str().unwrap_or_default().into(),
            });
            return;
        }
        if kind == events::LLM_PROVIDER_REQUEST_ASSEMBLED {
            self.snapshot_request(payload);
            return;
        }
        let message = match kind {
            events::LLM_STREAM_THINKING => {
                format!("Thinking · {} characters", payload["total_thinking_chars"])
            }
            events::LLM_CONTEXT_ASSEMBLY_LEDGER => {
                if let Some(usage) = context_usage(payload) {
                    if let ConversationEvent::ContextUsage { window_tokens, .. } = &usage {
                        let mut requests = self.requests.lock().expect("request tracking poisoned");
                        requests.window_tokens = *window_tokens;
                        requests.residency =
                            payload["residency"].as_array().cloned().unwrap_or_default();
                    }
                    self.emit(usage);
                }
                format!(
                    "Requesting response · context {}",
                    payload["known_window"]["pressure_band"]
                        .as_str()
                        .or_else(|| payload["pressure_band"].as_str())
                        .unwrap_or("unknown")
                )
            }
            events::LLM_STREAM_PROGRESS
                if payload["accumulated_tool_call_count"].as_u64().unwrap_or(0) > 0 =>
            {
                "Preparing tool request".into()
            }
            events::LLM_PROGRESS_STATUS => {
                progress_label(payload["progress_state"].as_str().unwrap_or_default()).into()
            }
            _ => return,
        };
        self.emit(ConversationEvent::Activity { message });
    }

    pub(crate) fn label_ledger(&self, payload: &mut Value) {
        let mut users = 0;
        if let Some(components) = payload["components"].as_array_mut() {
            for component in components {
                if component["role"] == "user" {
                    users += 1;
                    component["inclusion_reason"] = json!(if users < self.protected_users {
                        "retained_conversation_user_prompt"
                    } else if users == self.protected_users {
                        "authoritative_initial_context_packet"
                    } else {
                        "agent_loop_instruction_or_repair_prompt"
                    });
                }
            }
        }
    }

    fn save(&self, files: &dyn ProjectFiles, path: &Path, error: Option<String>) -> Result<()> {
        let mut state = self.state.lock().expect("conversation mutex poisoned");
        state.last_error = error;
        state.resume_notice = false;
        save_saved(files, path, &state)
    }
}

/// The view's context gauge, from a context-assembly ledger: the runtime's
/// token estimate and the window size, when known. Nothing is invented.
fn context_usage(ledger: &Value) -> Option<ConversationEvent> {
    Some(ConversationEvent::ContextUsage {
        used_tokens: usize::try_from(ledger["estimated_tokens"].as_u64()?).ok()?,
        // The known window, when the run resolved one, else the configured one.
        window_tokens: ledger["known_window"]["tokens"]
            .as_u64()
            .or_else(|| ledger["context_window_tokens"].as_u64())
            .and_then(|window| usize::try_from(window).ok()),
        standing_items: ledger["standing_context"]["items"]
            .as_u64()
            .and_then(|items| usize::try_from(items).ok()),
    })
}

/// Plain words for the runtime's model progress states.
fn progress_label(state: &str) -> &'static str {
    match state {
        "WaitingForFirstToken" => "Waiting for the model",
        "Generating" => "Generating",
        "GeneratingToolCall" => "Preparing a tool call",
        "PossiblyStalled" => "No output for a while",
        "Stalled" => "Stalled",
        "DoneFrame" => "Finishing",
        _ => "Working",
    }
}

/// Longest tool-result preview, in characters, sent to the view.
const VIEW_PREVIEW_CHARS: usize = 400;

/// Longest string, in characters, sent to the view in tool arguments.
const VIEW_ARGUMENT_CHARS: usize = 2_000;

fn shorten_strings(value: &Value) -> Value {
    match value {
        Value::String(text) if text.chars().count() > VIEW_ARGUMENT_CHARS => {
            Value::String(text.chars().take(VIEW_ARGUMENT_CHARS).collect())
        }
        Value::Array(items) => Value::Array(items.iter().map(shorten_strings).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, value)| (key.clone(), shorten_strings(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn validate_history(messages: &[LlmMessage]) -> Result<()> {
    let mut pending = Vec::new();
    for message in messages {
        if message.role == MessageRole::System {
            bail!("conversation cannot retain system instructions");
        }
        if message.role == MessageRole::Tool {
            let calls = message.tool_calls.as_deref().unwrap_or_default();
            if calls.len() != 1 || pending.is_empty() {
                bail!("conversation has an orphaned tool result");
            }
            let expected: &mojentic::llm::models::LlmToolCall = pending.remove(0);
            if calls[0].id != expected.id || calls[0].name != expected.name {
                bail!("conversation tool result does not match its request");
            }
        } else {
            if !pending.is_empty() {
                bail!("conversation has an incomplete tool batch");
            }
            if let Some(calls) = &message.tool_calls {
                if message.role != MessageRole::Assistant && !calls.is_empty() {
                    bail!("conversation tool requests must be assistant messages");
                }
                pending.extend(calls);
            }
        }
    }
    if !pending.is_empty() {
        bail!("conversation has an incomplete tool batch");
    }
    Ok(())
}

fn trim_history(messages: &mut Vec<LlmMessage>, max_chars: usize) -> usize {
    let mut omitted = 0;
    while serde_json::to_vec(messages).map_or(usize::MAX, |v| v.len()) > max_chars
        && !messages.is_empty()
    {
        let end = messages
            .iter()
            .enumerate()
            .skip(1)
            .find(|(_, m)| m.role == MessageRole::User)
            .map_or(messages.len(), |(i, _)| i);
        messages.drain(..end);
        omitted += 1;
    }
    omitted
}

pub(crate) async fn run_worker(
    io: RunIo,
    mut config: AgentRunConfig,
    prompt: String,
    path: PathBuf,
    config_path: Option<PathBuf>,
) -> Result<()> {
    let _worker = crate::sessions::Lease::worker(io.files(), &path)?;
    let (events, mut receiver) = unbounded_channel();
    let conversation = Arc::new(ConversationRun::open(&io, &path, &config, prompt, events)?);
    conversation
        .state
        .lock()
        .expect("conversation mutex poisoned")
        .config_path = config_path;
    if let Some(configured) = config.context_window.take() {
        config.context_window = Some(
            conversation
                .context_window(&io, configured, config.provider, &config.model)
                .await,
        );
    }
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(event) = receiver.recv().await {
            let mut line = serde_json::to_vec(&event)?;
            line.push(b'\n');
            stdout.write_all(&line).await?;
            stdout.flush().await?;
        }
        Ok::<_, anyhow::Error>(())
    });
    let result: Result<AgentRunSummary> =
        crate::agent::run_agent_in(io.clone(), config, Some(conversation.clone())).await;
    let error = result
        .as_ref()
        .err()
        .map(|e| crate::completion_failure::message(e, true));
    // A run that ended without finishing its work leaves the runtime's own
    // account of why for the next request.
    let continuity_warning = result
        .as_ref()
        .err()
        .map(|error| {
            error
                .downcast_ref::<crate::completion_failure::OutputLimit>()
                .map_or_else(|| format!("{error:#}"), ToString::to_string)
        })
        .or_else(|| {
            result.as_ref().ok().and_then(|summary| {
                (!summary.outcome.is_success()).then(|| summary.outcome.to_string())
            })
        });
    let saved = conversation.save(io.files(), &path, continuity_warning);
    match (&result, &saved) {
        (Ok(summary), Ok(())) => conversation.emit(ConversationEvent::Finished {
            summary: json!(summary),
        }),
        (_, Err(error)) => conversation.emit(ConversationEvent::Failed {
            message: format!("Could not retain conversation: {error:#}"),
        }),
        (Err(_), Ok(())) => conversation.emit(ConversationEvent::Failed {
            message: error.unwrap_or_default(),
        }),
    }
    drop(conversation);
    let written = writer.await.context("waiting for conversation output")?;
    saved?;
    result?;
    written
}

#[cfg(test)]
mod tests {
    use super::*;
    use mojentic::llm::models::LlmToolCall;
    use std::collections::HashMap;

    #[test]
    fn a_known_window_and_standing_items_reach_the_view() {
        let usage = context_usage(&json!({
            "estimated_tokens": 26_214,
            "context_window_tokens": null,
            "known_window": {"tokens": 262_144, "source": "provider"},
            "standing_context": {"items": 2},
        }));
        assert!(matches!(
            usage,
            Some(ConversationEvent::ContextUsage {
                used_tokens: 26_214,
                window_tokens: Some(262_144),
                standing_items: Some(2),
            })
        ));
    }

    #[test]
    fn ledgers_report_context_use_without_inventing_a_window() {
        let known =
            context_usage(&json!({"estimated_tokens": 81_265, "context_window_tokens": 262_144}));
        assert!(matches!(
            known,
            Some(ConversationEvent::ContextUsage {
                used_tokens: 81_265,
                window_tokens: Some(262_144),
                standing_items: None,
            })
        ));
        let unknown =
            context_usage(&json!({"estimated_tokens": 1_200, "context_window_tokens": null}));
        assert!(matches!(
            unknown,
            Some(ConversationEvent::ContextUsage {
                used_tokens: 1_200,
                window_tokens: None,
                standing_items: None,
            })
        ));
        assert!(context_usage(&json!({"pressure_band": "green"})).is_none());
    }

    #[test]
    fn progress_states_read_as_plain_words() {
        assert_eq!(
            progress_label("WaitingForFirstToken"),
            "Waiting for the model"
        );
        assert_eq!(progress_label("Generating"), "Generating");
        assert_eq!(
            progress_label("GeneratingToolCall"),
            "Preparing a tool call"
        );
        assert_eq!(progress_label("ProgressUnknown"), "Working");
        assert_eq!(progress_label("PossiblyStalled"), "No output for a while");
        assert_eq!(progress_label("Stalled"), "Stalled");
        assert_eq!(progress_label("DoneFrame"), "Finishing");
        assert_eq!(progress_label(""), "Working");
    }

    #[test]
    fn view_arguments_are_shortened_but_keep_their_shape() {
        let long = "x".repeat(VIEW_ARGUMENT_CHARS + 10);
        let shortened = shorten_strings(&json!({"path": "a.rs", "edits": [{"new": long}], "n": 3}));
        assert_eq!(shortened["path"], "a.rs");
        assert_eq!(shortened["n"], 3);
        assert_eq!(
            shortened["edits"][0]["new"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            VIEW_ARGUMENT_CHARS
        );
    }

    fn conversation(history: Vec<LlmMessage>) -> ConversationRun {
        let protected_users = history
            .iter()
            .filter(|m| m.role == MessageRole::User)
            .count()
            + 1;
        let (events, _) = unbounded_channel();
        ConversationRun {
            state: Mutex::new(SessionState {
                schema_version: "microgentic_conversation.v1".into(),
                root: "/project".into(),
                provider: Provider::Omlx,
                model: "test".into(),
                reasoning_effort: None,
                max_tokens: None,
                max_model_interactions: None,
                preserve_reasoning: true,
                messages: history,
                last_error: None,
                agent_path: None,
                config_path: None,
                standing_context_limit: None,
                guidance_fraction: None,
                resume_notice: false,
                guidance: Vec::new(),
                context_window: None,
            }),
            prompt: "new actual prompt".into(),
            protected_users,
            events,
            omitted_exchanges: 0,
            requests: Mutex::default(),
            secrets: Vec::new(),
        }
    }

    fn tool_exchange() -> Vec<LlmMessage> {
        let calls = ["first", "second"].map(|id| LlmToolCall {
            id: Some(id.into()),
            name: "read_file".into(),
            arguments: HashMap::new(),
        });
        let mut assistant =
            LlmMessage::assistant("reading").with_reasoning("native completed reasoning");
        assistant.tool_calls = Some(calls.to_vec());
        let mut result = vec![assistant];
        for call in calls {
            result.push(LlmMessage {
                role: MessageRole::Tool,
                content: Some("observed data".into()),
                tool_calls: Some(vec![call]),
                image_paths: None,
                reasoning_content: None,
                native_items: None,
            });
        }
        result
    }

    #[test]
    fn checkpoint_keeps_native_batches_and_actual_prompts_without_old_task_policy() {
        let session = conversation(vec![
            LlmMessage::user("old actual prompt"),
            LlmMessage::assistant("old answer"),
        ]);
        let mut messages =
            session.initial_messages("fresh system".into(), "fresh task/probe packet".into());
        messages.extend(tool_exchange());
        messages.push(LlmMessage::user("automatic repair directive"));
        messages.push(LlmMessage::assistant("DONE"));
        session.checkpoint(&messages);
        let state = session.state.lock().unwrap();
        assert_eq!(
            state
                .messages
                .iter()
                .filter(|m| m.role == MessageRole::User)
                .count(),
            2
        );
        assert_eq!(
            state.messages[2].content.as_deref(),
            Some("new actual prompt")
        );
        assert_eq!(
            state.messages[3].reasoning_content.as_deref(),
            Some("native completed reasoning")
        );
        assert!(state.messages.iter().all(|m| m.role != MessageRole::System));
        assert!(
            !serde_json::to_string(&state.messages)
                .unwrap()
                .contains("automatic repair directive")
        );
        validate_history(&state.messages).unwrap();
    }

    #[test]
    fn each_assembled_request_reaches_the_view_as_a_bounded_snapshot() {
        let history = vec![
            LlmMessage::user("old actual prompt"),
            LlmMessage::assistant("old answer"),
        ];
        let (events, mut receiver) = unbounded_channel();
        let mut session = conversation(history.clone());
        session.events = events;
        session.requests = Mutex::new(RequestTracking {
            previous: history_fingerprints(&history, &[]),
            ..RequestTracking::default()
        });
        let mut messages =
            session.initial_messages("fresh system".into(), "new actual prompt".into());
        let request = |messages: &[LlmMessage]| {
            json!({
                "model": "test",
                "messages": messages,
                "tools": [],
                "completion": {"preserve_reasoning": false},
            })
        };
        session.observe(
            "llm.context_assembly.ledger",
            &json!({"estimated_tokens": 10, "context_window_tokens": 32_768}),
        );
        session.observe(
            crate::runtime_events::LLM_PROVIDER_REQUEST_ASSEMBLED,
            &request(&messages),
        );
        messages.extend(tool_exchange());
        session.observe(
            crate::runtime_events::LLM_PROVIDER_REQUEST_ASSEMBLED,
            &request(&messages),
        );
        let snapshots: Vec<ContextSnapshot> = std::iter::from_fn(|| receiver.try_recv().ok())
            .filter_map(|event| match event {
                ConversationEvent::ContextSnapshot { snapshot } => Some(snapshot),
                _ => None,
            })
            .collect();
        assert_eq!(snapshots.len(), 2);
        let (first, second) = (&snapshots[0], &snapshots[1]);
        assert_eq!((first.request, second.request), (1, 2));
        assert_eq!(first.window_tokens, Some(32_768));
        let new = |snapshot: &ContextSnapshot| -> Vec<bool> {
            snapshot.elements.iter().map(|e| e.new).collect()
        };
        // History is kept; the system prompt and current prompt are new.
        assert_eq!(new(first), [true, false, false, true]);
        assert_eq!(new(second), [false, false, false, false, true, true, true]);
        use crate::context_snapshot::ElementKind;
        assert_eq!(first.elements[1].kind, ElementKind::RetainedUserPrompt);
        assert_eq!(first.elements[3].kind, ElementKind::CurrentUserPrompt);
        // The worker protocol carries the snapshot as one JSON line.
        let line = serde_json::to_string(&ConversationEvent::ContextSnapshot {
            snapshot: second.clone(),
        })
        .unwrap();
        assert!(
            line.starts_with("{\"event\":\"context-snapshot\""),
            "{line}"
        );
        assert!(matches!(
            serde_json::from_str::<ConversationEvent>(&line).unwrap(),
            ConversationEvent::ContextSnapshot { snapshot } if &snapshot == second
        ));
    }

    #[test]
    fn interrupted_tool_batch_cannot_replace_a_complete_checkpoint() {
        let session = conversation(Vec::new());
        let mut messages = session.initial_messages("system".into(), "packet".into());
        session.checkpoint(&messages);
        messages.extend(tool_exchange().into_iter().take(2));
        session.checkpoint(&messages);
        assert_eq!(session.state.lock().unwrap().messages.len(), 1);
        assert!(validate_history(&messages[1..]).is_err());
    }

    #[test]
    fn context_trimming_drops_whole_exchanges_including_tool_pairs() {
        let mut messages = vec![LlmMessage::user("older task")];
        messages.extend(tool_exchange());
        let newest = vec![
            LlmMessage::user("newer task"),
            LlmMessage::assistant("answer"),
        ];
        messages.extend(newest.clone());
        let budget = serde_json::to_vec(&newest).unwrap().len();
        assert_eq!(trim_history(&mut messages, budget), 1);
        assert_eq!(
            serde_json::to_value(&messages).unwrap(),
            serde_json::to_value(&newest).unwrap()
        );
        validate_history(&messages).unwrap();
    }
}
