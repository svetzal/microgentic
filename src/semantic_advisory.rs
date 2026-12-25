//! Isolated semantic advisory effects.
//!
//! Advisory calls may interpret ambiguous information, but they cannot mutate
//! runtime state or invoke tools. Their structured output is always a proposal
//! that an owning deterministic policy must validate before use.

use crate::sha256::sha256_hex;
use crate::trace::TraceRecorder;
use anyhow::{Context, Result, bail};
use mojentic::llm::LlmGateway;
use mojentic::llm::gateway::{CompletionConfig, ResponseFormat};
use mojentic::llm::models::LlmMessage;
use serde::Serialize;
use serde_json::{Value, json};

#[cfg(not(test))]
fn advisory_now() -> std::time::Instant {
    std::time::Instant::now()
}

#[cfg(test)]
fn advisory_now() -> std::time::Duration {
    // Tests that do not advance advisory time use a fixed starting point.
    crate::test_clock::ACTIVE
        .try_with(|clock| clock.now())
        .unwrap_or_default()
}

pub const SEMANTIC_ADVISORY_SCHEMA_VERSION: &str = "semantic_advisory.v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SemanticAdvisoryKind {
    InitialContextSelection,
    AcceptancePlanning,
    AcceptanceInteractionPlanning,
    AcceptanceInteractionEvidence,
    SituationAnalysis,
    FailureClassification,
}

impl SemanticAdvisoryKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InitialContextSelection => "initial_context_selection",
            Self::AcceptancePlanning => "acceptance_planning",
            Self::AcceptanceInteractionPlanning => "acceptance_interaction_planning",
            Self::AcceptanceInteractionEvidence => "acceptance_interaction_evidence",
            Self::SituationAnalysis => "situation_analysis",
            Self::FailureClassification => "failure_classification",
        }
    }
}

pub struct SemanticAdvisoryRequest<'a> {
    pub advisory_kind: SemanticAdvisoryKind,
    pub model: &'a str,
    pub messages: &'a [LlmMessage],
    pub response_schema: Value,
    pub max_input_chars: usize,
    pub max_output_tokens: usize,
    pub temperature: f32,
    /// Use the ordinary non-streaming completion path so provider-exposed
    /// thinking can be measured when structured content is empty.
    pub capture_reasoning: bool,
}

#[derive(Debug, Clone)]
#[must_use = "semantic advisory proposals require deterministic policy evaluation"]
pub struct SemanticAdvisoryResponse {
    pub raw_proposal: Value,
    pub duration_ms: u128,
}

/// Request a structured proposal and record its outcome in the trace.
///
/// The caller must validate the proposal before acting on it.
///
/// ```no_run
/// use adaptive_agent_harness::{
///     semantic_advisory::{SemanticAdvisoryKind, SemanticAdvisoryRequest, request_semantic_advisory},
///     trace::TraceRecorder,
/// };
/// use mojentic::llm::{LlmGateway, models::LlmMessage};
/// use serde_json::json;
///
/// async fn assess(gateway: &impl LlmGateway, trace: &TraceRecorder) -> anyhow::Result<()> {
///     let response = request_semantic_advisory(
///         gateway,
///         SemanticAdvisoryRequest {
///             advisory_kind: SemanticAdvisoryKind::SituationAnalysis,
///             model: "small-model",
///             messages: &[LlmMessage::user("Summarize the supplied evidence.")],
///             response_schema: json!({
///                 "type": "object",
///                 "properties": {"summary": {"type": "string"}},
///                 "required": ["summary"]
///             }),
///             max_input_chars: 1_000,
///             max_output_tokens: 64,
///             temperature: 0.0,
///             capture_reasoning: false,
///         },
///         trace,
///     ).await?;
///     // Check the proposal's shape before using the summary.
///     let summary = response.raw_proposal["summary"]
///         .as_str()
///         .ok_or_else(|| anyhow::anyhow!("advisory omitted a string summary"))?;
///     println!("{summary}");
///     Ok(())
/// }
/// ```
pub async fn request_semantic_advisory<G: LlmGateway + ?Sized>(
    gateway: &G,
    request: SemanticAdvisoryRequest<'_>,
    trace: &TraceRecorder,
) -> Result<SemanticAdvisoryResponse> {
    if request.messages.is_empty() {
        bail!("semantic advisory requires at least one message");
    }
    if request.max_output_tokens == 0 {
        bail!("semantic advisory max_output_tokens must be greater than zero");
    }
    if request.max_input_chars == 0 {
        bail!("semantic advisory max_input_chars must be greater than zero");
    }
    if !request.temperature.is_finite() || request.temperature < 0.0 {
        bail!("semantic advisory temperature must be finite and non-negative");
    }

    let request_chars = request
        .messages
        .iter()
        .map(|message| {
            message
                .content
                .as_deref()
                .unwrap_or_default()
                .chars()
                .count()
        })
        .sum::<usize>();
    if request_chars > request.max_input_chars {
        let error = format!(
            "semantic advisory request is {request_chars} chars, exceeding max_input_chars {}",
            request.max_input_chars
        );
        trace.event(
            crate::runtime_events::SEMANTIC_ADVISORY_REJECTED,
            json!({
                "schema_version": SEMANTIC_ADVISORY_SCHEMA_VERSION,
                "advisory_kind": request.advisory_kind.as_str(),
                "model": request.model,
                "request_chars": request_chars,
                "max_input_chars": request.max_input_chars,
                "reason": "input_budget_exceeded",
                "error": &error,
            }),
        )?;
        bail!(error);
    }
    trace.event(
        crate::runtime_events::SEMANTIC_ADVISORY_REQUESTED,
        json!({
            "schema_version": SEMANTIC_ADVISORY_SCHEMA_VERSION,
            "advisory_kind": request.advisory_kind.as_str(),
            "model": request.model,
            "messages": request.messages,
            "request_chars": request_chars,
            "max_input_chars": request.max_input_chars,
            "response_schema": &request.response_schema,
            "max_output_tokens": request.max_output_tokens,
            "temperature": request.temperature,
            "isolated": true,
            "tools_available": false,
            "authority": "proposal_only",
        }),
    )?;

    let started = advisory_now();
    // Advisory requests always carried Mojentic 2.1's default Ollama context
    // size; keep sending it so provider requests stay identical.
    let completion_config = CompletionConfig {
        temperature: Some(request.temperature),
        num_ctx: Some(crate::agent::DEFAULT_CONTEXT_WINDOW_TOKENS),
        max_tokens: Some(request.max_output_tokens),
        max_tool_iterations: 0,
        response_format: Some(ResponseFormat::JsonObject {
            schema: Some(request.response_schema.clone()),
        }),
        ..Default::default()
    };
    let mut thinking_chars = None;
    let mut content_chars = None;
    let mut content_sha256 = None;
    let mut content_preview = None;
    let result = if request.capture_reasoning {
        match gateway
            .complete(request.model, request.messages, None, &completion_config)
            .await
        {
            Ok(response) => {
                thinking_chars = Some(
                    response
                        .thinking
                        .as_deref()
                        .unwrap_or_default()
                        .chars()
                        .count(),
                );
                let content = response.content.unwrap_or_default();
                content_chars = Some(content.chars().count());
                content_sha256 = Some(sha256_hex(content.as_bytes()));
                content_preview = Some(content.chars().take(256).collect::<String>());
                serde_json::from_str(&content)
                    .context("decoding structured semantic advisory content")
            }
            Err(error) => Err(error.into()),
        }
    } else {
        gateway
            .complete_json(
                request.model,
                request.messages,
                request.response_schema,
                &completion_config,
            )
            .await
            .map_err(anyhow::Error::from)
    };
    let duration_ms = (advisory_now() - started).as_millis();

    match result {
        Ok(raw_proposal) => {
            trace.event(
                crate::runtime_events::SEMANTIC_ADVISORY_COMPLETED,
                json!({
                    "schema_version": SEMANTIC_ADVISORY_SCHEMA_VERSION,
                    "advisory_kind": request.advisory_kind.as_str(),
                    "model": request.model,
                    "duration_ms": duration_ms,
                    "raw_proposal": &raw_proposal,
                    "capture_reasoning": request.capture_reasoning,
                    "thinking_chars": thinking_chars,
                    "content_chars": content_chars,
                    "content_sha256": content_sha256,
                }),
            )?;
            Ok(SemanticAdvisoryResponse {
                raw_proposal,
                duration_ms,
            })
        }
        Err(error) => {
            trace.event(
                crate::runtime_events::SEMANTIC_ADVISORY_FAILED,
                json!({
                    "schema_version": SEMANTIC_ADVISORY_SCHEMA_VERSION,
                    "advisory_kind": request.advisory_kind.as_str(),
                    "model": request.model,
                    "duration_ms": duration_ms,
                    "error": error.to_string(),
                    "capture_reasoning": request.capture_reasoning,
                    "thinking_chars": thinking_chars,
                    "content_chars": content_chars,
                    "content_sha256": content_sha256,
                    "content_preview": content_preview,
                }),
            )?;
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_clock::{ACTIVE, Clock};
    use async_trait::async_trait;
    use mojentic::MojenticError;
    use mojentic::llm::gateway::StreamChunk;
    use mojentic::llm::models::LlmGatewayResponse;
    use mojentic::llm::tools::LlmTool;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    struct ProposalGateway {
        result: std::result::Result<Value, &'static str>,
        clock: Arc<Clock>,
        complete_json_calls: Mutex<usize>,
        requests: Mutex<Vec<Value>>,
    }

    impl ProposalGateway {
        fn new(result: std::result::Result<Value, &'static str>) -> Self {
            let clock = Arc::new(Clock::default());
            clock.advance(Duration::from_secs(2));
            Self {
                result,
                clock,
                complete_json_calls: Mutex::new(0),
                requests: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl LlmGateway for ProposalGateway {
        async fn complete(
            &self,
            _model: &str,
            _messages: &[LlmMessage],
            _tools: Option<&[Box<dyn LlmTool>]>,
            _config: &CompletionConfig,
        ) -> std::result::Result<LlmGatewayResponse, MojenticError> {
            unreachable!("semantic advisories use structured completion")
        }

        async fn complete_json(
            &self,
            model: &str,
            messages: &[LlmMessage],
            schema: Value,
            config: &CompletionConfig,
        ) -> std::result::Result<Value, MojenticError> {
            assert_eq!(config.max_tool_iterations, 0);
            *self.complete_json_calls.lock().unwrap() += 1;
            self.requests.lock().unwrap().push(json!({"model": model, "messages": messages, "schema": schema, "completion": format!("{config:?}")}));
            self.clock.advance(Duration::from_millis(37));
            self.result
                .clone()
                .map_err(|error| MojenticError::IoError(std::io::Error::other(error)))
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

    #[tokio::test]
    async fn structured_advisory_preserves_complete_request_and_response() {
        let gateway = ProposalGateway::new(Ok(json!({"accepted": true})));
        let trace = TraceRecorder::in_memory();
        let messages = [LlmMessage::user("Assess the proposal.")];
        let schema = json!({"type":"object", "properties":{"accepted":{"type":"boolean"}}, "required":["accepted"], "additionalProperties":false});
        let request = request_semantic_advisory(
            &gateway,
            SemanticAdvisoryRequest {
                advisory_kind: SemanticAdvisoryKind::AcceptancePlanning,
                model: "test-qwen",
                messages: &messages,
                response_schema: schema.clone(),
                max_input_chars: 1024,
                max_output_tokens: 256,
                temperature: 0.2,
                capture_reasoning: false,
            },
            &trace,
        );
        let response = ACTIVE.scope(gateway.clock.clone(), request).await.unwrap();
        assert_eq!(response.raw_proposal, json!({"accepted":true}));
        assert_eq!(response.duration_ms, 37);
        assert_eq!(
            advisory_event(&trace, "semantic_advisory.completed")["payload"]["duration_ms"],
            37
        );
        assert_eq!(
            *gateway.requests.lock().unwrap(),
            [json!({
                "model":"test-qwen", "messages":[{"role":"user", "content":"Assess the proposal."}],
                "schema":schema,
                "completion":"CompletionConfig { temperature: Some(0.2), num_ctx: Some(32768), max_tokens: Some(256), top_p: None, top_k: None, response_format: Some(JsonObject { schema: Some(Object {\"additionalProperties\": Bool(false), \"properties\": Object {\"accepted\": Object {\"type\": String(\"boolean\")}}, \"required\": Array [String(\"accepted\")], \"type\": String(\"object\")}) }), reasoning_effort: None, reasoning_profile: None, preserve_reasoning: false, max_tool_iterations: 0 }"
            })]
        );
    }

    fn advisory_event(trace: &TraceRecorder, kind: &str) -> Value {
        trace
            .recorded_jsonl()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|event| event["kind"] == kind)
            .unwrap_or_else(|| panic!("missing trace event {kind}"))
    }

    #[tokio::test]
    async fn advisory_failure_records_elapsed_time() {
        let trace = TraceRecorder::in_memory();
        let gateway = ProposalGateway::new(Err("scripted provider failure"));
        let messages = [LlmMessage::user("Assess the proposal.")];
        let request = request_semantic_advisory(
            &gateway,
            SemanticAdvisoryRequest {
                advisory_kind: SemanticAdvisoryKind::AcceptancePlanning,
                model: "test-qwen",
                messages: &messages,
                response_schema: json!({"type": "object"}),
                max_input_chars: 1024,
                max_output_tokens: 256,
                temperature: 0.2,
                capture_reasoning: false,
            },
            &trace,
        );
        let error = ACTIVE
            .scope(gateway.clock.clone(), request)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("scripted provider failure"));
        let event = advisory_event(&trace, "semantic_advisory.failed");
        let payload = &event["payload"];
        assert_eq!(payload["duration_ms"], 37);
        assert_eq!(payload["error"], error.to_string());
    }

    #[tokio::test]
    async fn advisory_is_structured_isolated_and_traceable() {
        let trace = TraceRecorder::in_memory();
        let gateway = ProposalGateway::new(Ok(json!({"classification": "relevant"})));
        let messages = vec![LlmMessage::user("Classify the supplied evidence.")];

        let request = request_semantic_advisory(
            &gateway,
            SemanticAdvisoryRequest {
                advisory_kind: SemanticAdvisoryKind::SituationAnalysis,
                model: "small-model",
                messages: &messages,
                response_schema: json!({"type": "object"}),
                max_input_chars: 1_000,
                max_output_tokens: 64,
                temperature: 0.0,
                capture_reasoning: false,
            },
            &trace,
        );
        let response = ACTIVE.scope(gateway.clock.clone(), request).await.unwrap();

        assert_eq!(response.raw_proposal["classification"], "relevant");
        assert_eq!(*gateway.complete_json_calls.lock().unwrap(), 1);
        let events = trace.recorded_jsonl();
        assert!(events.contains("semantic_advisory.requested"));
        assert!(events.contains("\"authority\":\"proposal_only\""));
        assert!(events.contains("\"tools_available\":false"));
    }

    #[tokio::test]
    async fn advisory_rejects_oversized_input_before_calling_provider() {
        let trace = TraceRecorder::in_memory();
        let gateway = ProposalGateway::new(Ok(json!({"classification": "relevant"})));
        let messages = vec![LlmMessage::user("oversized advisory packet")];

        let error = request_semantic_advisory(
            &gateway,
            SemanticAdvisoryRequest {
                advisory_kind: SemanticAdvisoryKind::FailureClassification,
                model: "small-model",
                messages: &messages,
                response_schema: json!({"type": "object"}),
                max_input_chars: 4,
                max_output_tokens: 64,
                temperature: 0.0,
                capture_reasoning: false,
            },
            &trace,
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("max_input_chars"));
        assert_eq!(*gateway.complete_json_calls.lock().unwrap(), 0);
        let events = trace.recorded_jsonl();
        assert!(events.contains("semantic_advisory.rejected"));
        assert!(!events.contains("semantic_advisory.requested"));
    }
}
