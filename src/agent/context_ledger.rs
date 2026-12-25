//! What each model call's context is made of, and how much of the window it
//! fills.

use super::TranscriptPolicy;
use super::file_observations::FILE_OBSERVATION_PREFIX;
use super::tool_result_compaction::TOOL_RESULT_SUMMARY_PREFIX;
use crate::tools::ToolPolicySnapshot;
use mojentic::llm::CompletionConfig;
use mojentic::llm::models::{LlmMessage, MessageRole};
use mojentic::llm::tools::LlmTool;
use serde::Serialize;
use std::collections::BTreeMap;

pub(super) const APPROX_CHARS_PER_TOKEN: usize = 4;

#[derive(Debug, Clone, Serialize)]
pub(super) struct ContextAssemblyLedger {
    pub(super) model: String,
    pub(super) turn: usize,
    pub(super) llm_call_depth: usize,
    pub(super) message_count: usize,
    pub(super) components: Vec<ContextComponentLedger>,
    role_counts: BTreeMap<String, usize>,
    role_chars: BTreeMap<String, usize>,
    pub(super) message_chars: usize,
    tool_descriptor_chars: usize,
    pub(super) total_chars: usize,
    pub(super) estimated_tokens: usize,
    pub(super) context_window_tokens: Option<usize>,
    pub(super) utilization: Option<f64>,
    pub(super) pressure_band: &'static str,
    pub(super) previous_call_total_chars: Option<usize>,
    delta_chars_from_previous_call: Option<isize>,
    completion_temperature: Option<f32>,
    pub(super) max_model_interactions: usize,
    assembly_policy: &'static str,
    pub(super) transcript_policy: TranscriptPolicy,
}

impl ContextAssemblyLedger {
    pub(super) fn total_chars(&self) -> Option<usize> {
        Some(self.total_chars)
    }
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct ContextComponentLedger {
    index: usize,
    role: String,
    pub(super) inclusion_reason: &'static str,
    content_chars: usize,
    reasoning_chars: usize,
    tool_call_chars: usize,
    total_chars: usize,
    estimated_tokens: usize,
    tool_call_count: usize,
    tool_names: Vec<String>,
}

pub(super) struct ContextAssemblyInput<'a> {
    pub(super) model: &'a str,
    pub(super) turn: usize,
    pub(super) llm_call_depth: usize,
    pub(super) messages: &'a [LlmMessage],
    pub(super) tools: &'a [Box<dyn LlmTool>],
    pub(super) completion_config: &'a CompletionConfig,
    pub(super) context_window_tokens: Option<usize>,
    pub(super) previous_call_total_chars: Option<usize>,
    pub(super) transcript_policy: TranscriptPolicy,
}

pub(super) fn context_assembly_ledger(input: ContextAssemblyInput<'_>) -> ContextAssemblyLedger {
    let components = input
        .messages
        .iter()
        .enumerate()
        .map(|(index, message)| component_ledger(index, message))
        .collect::<Vec<_>>();
    let mut role_counts = BTreeMap::new();
    let mut role_chars = BTreeMap::new();
    for component in &components {
        *role_counts.entry(component.role.clone()).or_insert(0) += 1;
        *role_chars.entry(component.role.clone()).or_insert(0) += component.total_chars;
    }
    let message_chars = components
        .iter()
        .map(|component| component.total_chars)
        .sum::<usize>();
    let tool_descriptor_chars = input
        .tools
        .iter()
        .map(|tool| {
            serde_json::to_string(&tool.descriptor())
                .unwrap_or_default()
                .len()
        })
        .sum::<usize>();
    let total_chars = message_chars + tool_descriptor_chars;
    let estimated_tokens = estimate_tokens(total_chars);
    let utilization = input
        .context_window_tokens
        .filter(|tokens| *tokens > 0)
        .map(|tokens| estimated_tokens as f64 / tokens as f64);
    let delta_chars_from_previous_call = input
        .previous_call_total_chars
        .map(|previous| total_chars as isize - previous as isize);

    ContextAssemblyLedger {
        model: input.model.to_string(),
        turn: input.turn,
        llm_call_depth: input.llm_call_depth,
        message_count: input.messages.len(),
        components,
        role_counts,
        role_chars,
        message_chars,
        tool_descriptor_chars,
        total_chars,
        estimated_tokens,
        context_window_tokens: input.context_window_tokens,
        utilization,
        pressure_band: pressure_band(utilization),
        previous_call_total_chars: input.previous_call_total_chars,
        delta_chars_from_previous_call,
        completion_temperature: input.completion_config.temperature,
        max_model_interactions: input.completion_config.max_tool_iterations,
        assembly_policy: input.transcript_policy.as_str(),
        transcript_policy: input.transcript_policy,
    }
}

fn component_ledger(index: usize, message: &LlmMessage) -> ContextComponentLedger {
    let content_chars = message.content.as_deref().unwrap_or_default().len();
    let tool_call_chars = message
        .tool_calls
        .as_ref()
        .map(|calls| serde_json::to_string(calls).unwrap_or_default().len())
        .unwrap_or_default();
    let tool_names = message
        .tool_calls
        .as_ref()
        .map(|calls| calls.iter().map(|call| call.name.clone()).collect())
        .unwrap_or_default();
    let reasoning_chars = message
        .reasoning_content
        .as_deref()
        .unwrap_or_default()
        .len();
    let total_chars = content_chars + reasoning_chars + tool_call_chars;
    ContextComponentLedger {
        index,
        role: role_label(message.role).to_string(),
        inclusion_reason: inclusion_reason(index, message),
        content_chars,
        reasoning_chars,
        tool_call_chars,
        total_chars,
        estimated_tokens: estimate_tokens(total_chars),
        tool_call_count: message
            .tool_calls
            .as_ref()
            .map(Vec::len)
            .unwrap_or_default(),
        tool_names,
    }
}

pub(super) fn inclusion_reason(index: usize, message: &LlmMessage) -> &'static str {
    match message.role {
        MessageRole::System => "base_system_prompt",
        MessageRole::User if index == 1 => "authoritative_initial_context_packet",
        MessageRole::User => "agent_loop_instruction_or_repair_prompt",
        MessageRole::Assistant
            if message
                .tool_calls
                .as_ref()
                .is_some_and(|calls| !calls.is_empty()) =>
        {
            "retained_assistant_tool_request"
        }
        MessageRole::Assistant => "retained_assistant_text",
        MessageRole::Tool
            if message
                .content
                .as_deref()
                .is_some_and(|content| content.starts_with(TOOL_RESULT_SUMMARY_PREFIX)) =>
        {
            "retained_summarized_tool_result"
        }
        MessageRole::Tool
            if message
                .content
                .as_deref()
                .is_some_and(|content| content.starts_with(FILE_OBSERVATION_PREFIX)) =>
        {
            "retained_consolidated_file_observation"
        }
        MessageRole::Tool => "retained_raw_tool_result",
    }
}

fn role_label(role: MessageRole) -> &'static str {
    match role {
        MessageRole::System => "system",
        MessageRole::User => "user",
        MessageRole::Assistant => "assistant",
        MessageRole::Tool => "tool",
    }
}

pub(crate) fn pressure_band(utilization: Option<f64>) -> &'static str {
    match utilization {
        None => "unknown",
        Some(value) if value < 0.15 => "green",
        Some(value) if value < 0.25 => "yellow",
        Some(value) if value < 0.40 => "orange",
        Some(_) => "red",
    }
}

pub(crate) fn message_chars(message: &LlmMessage) -> usize {
    message.content.as_deref().unwrap_or_default().len()
        + message
            .reasoning_content
            .as_deref()
            .unwrap_or_default()
            .len()
        + message
            .tool_calls
            .as_ref()
            .map(|calls| serde_json::to_string(calls).unwrap_or_default().len())
            .unwrap_or_default()
}

pub(super) fn estimate_prompt_tokens(messages: &[LlmMessage], tools: &[Box<dyn LlmTool>]) -> usize {
    let message_chars = messages.iter().map(message_chars).sum::<usize>();
    let tool_descriptor_chars = tools
        .iter()
        .map(|tool| {
            serde_json::to_string(&tool.descriptor())
                .unwrap_or_default()
                .len()
        })
        .sum::<usize>();
    estimate_tokens(message_chars + tool_descriptor_chars)
}

pub(super) fn context_snapshot(
    messages: &[LlmMessage],
    tools: &[Box<dyn LlmTool>],
    policy: &ToolPolicySnapshot,
    context_window_tokens: Option<usize>,
    transcript_policy: TranscriptPolicy,
) -> serde_json::Value {
    let message_chars: usize = messages.iter().map(message_chars).sum();
    let tool_descriptor_chars: usize = tools
        .iter()
        .map(|tool| {
            serde_json::to_string(&tool.descriptor())
                .unwrap_or_default()
                .len()
        })
        .sum();
    let outer_chars = message_chars + tool_descriptor_chars;
    let estimated_tokens = estimate_tokens(outer_chars);
    let utilization = context_window_tokens
        .filter(|tokens| *tokens > 0)
        .map(|tokens| estimated_tokens as f64 / tokens as f64);
    let inferred_effective_chars = outer_chars;
    let inferred_effective_tokens = estimate_tokens(inferred_effective_chars);
    let inferred_effective_utilization = context_window_tokens
        .filter(|tokens| *tokens > 0)
        .map(|tokens| inferred_effective_tokens as f64 / tokens as f64);

    serde_json::json!({
        "message_count": messages.len(),
        "role_counts": role_counts(messages),
        "message_chars": message_chars,
        "tool_descriptor_chars": tool_descriptor_chars,
        "estimated_total_chars": outer_chars,
        "approx_chars_per_token": APPROX_CHARS_PER_TOKEN,
        "estimated_tokens": estimated_tokens,
        "context_window_tokens": context_window_tokens,
        "utilization": utilization,
        "cumulative_tool_result_chars": policy.total_tool_result_chars,
        "cumulative_tool_result_estimated_tokens": policy.total_tool_result_estimated_tokens,
        "max_tool_result_chars": policy.max_tool_result_chars,
        "max_tool_result_estimated_tokens": policy.max_tool_result_estimated_tokens,
        "max_tool_result_kind": policy.max_tool_result_kind,
        "tool_result_chars_by_kind": policy.tool_result_chars_by_kind,
        "transcript_policy": transcript_policy,
        "assembly_policy": transcript_policy.as_str(),
        "inferred_effective_chars": inferred_effective_chars,
        "inferred_effective_tokens": inferred_effective_tokens,
        "inferred_effective_utilization": inferred_effective_utilization,
        "note": "estimated_tokens and inferred_effective_tokens estimate retained prompt content. Cumulative tool-result fields track raw evidence observed in traces, not necessarily prompt-retained content after summarization."
    })
}

pub(crate) fn estimate_tokens(chars: usize) -> usize {
    chars.div_ceil(APPROX_CHARS_PER_TOKEN)
}

fn role_counts(messages: &[LlmMessage]) -> serde_json::Value {
    let mut system = 0usize;
    let mut user = 0usize;
    let mut assistant = 0usize;
    let mut tool = 0usize;
    for message in messages {
        match message.role {
            MessageRole::System => system += 1,
            MessageRole::User => user += 1,
            MessageRole::Assistant => assistant += 1,
            MessageRole::Tool => tool += 1,
        }
    }
    serde_json::json!({
        "system": system,
        "user": user,
        "assistant": assistant,
        "tool": tool,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mojentic::llm::models::LlmToolCall;

    #[test]
    fn estimates_tokens_with_ceil_division() {
        assert_eq!(estimate_tokens(0), 0);
        assert_eq!(estimate_tokens(1), 1);
        assert_eq!(estimate_tokens(4), 1);
        assert_eq!(estimate_tokens(5), 2);
    }

    #[test]
    fn counts_message_roles() {
        let counts = role_counts(&[
            LlmMessage::system("system"),
            LlmMessage::user("user"),
            LlmMessage::assistant("assistant"),
        ]);
        assert_eq!(counts["system"], 1);
        assert_eq!(counts["user"], 1);
        assert_eq!(counts["assistant"], 1);
        assert_eq!(counts["tool"], 0);
    }

    #[test]
    fn context_snapshot_includes_inferred_tool_pressure() {
        let policy = ToolPolicySnapshot {
            total_tool_calls: 3,
            writes_since_shell_probe: 0,
            writes_since_shell_probe_paths: BTreeMap::new(),
            validation_required_after_write: false,
            total_write_operations: 0,
            total_shell_probes: 1,
            validation_repair: None,
            validation_repair_read_paths: BTreeMap::new(),
            latest_successful_validation_after_write: None,
            patch_fallbacks: vec![],
            total_tool_result_chars: 4_000,
            total_tool_result_estimated_tokens: 1_000,
            max_tool_result_chars: 2_000,
            max_tool_result_estimated_tokens: 500,
            max_tool_result_kind: Some("tool.read_file".to_string()),
            tool_result_chars_by_kind: std::collections::BTreeMap::from([(
                "tool.read_file".to_string(),
                4_000,
            )]),
        };
        let snapshot = context_snapshot(
            &[LlmMessage::system("system"), LlmMessage::user("task")],
            &[],
            &policy,
            Some(8_000),
            TranscriptPolicy::SummarizedTranscript,
        );

        assert_eq!(snapshot["cumulative_tool_result_chars"], 4_000);
        assert_eq!(snapshot["cumulative_tool_result_estimated_tokens"], 1_000);
        assert_eq!(snapshot["max_tool_result_kind"], "tool.read_file");
        assert_eq!(
            snapshot["inferred_effective_tokens"],
            snapshot["estimated_tokens"]
        );
        assert!(
            snapshot["note"]
                .as_str()
                .unwrap()
                .contains("raw evidence observed in traces")
        );
    }

    #[test]
    fn context_assembly_ledger_explains_components_and_deltas() {
        let messages = vec![
            LlmMessage::system("system"),
            LlmMessage::user("task"),
            LlmMessage {
                role: MessageRole::Assistant,
                content: Some("reading".to_string()),
                tool_calls: Some(vec![LlmToolCall {
                    id: Some("call-1".to_string()),
                    name: "read_file".to_string(),
                    arguments: std::collections::HashMap::new(),
                }]),
                image_paths: None,
                reasoning_content: None,
                native_items: None,
            },
            LlmMessage {
                role: MessageRole::Tool,
                content: Some("{\"content\":\"file\"}".to_string()),
                tool_calls: None,
                image_paths: None,
                reasoning_content: None,
                native_items: None,
            },
        ];
        let config = CompletionConfig {
            temperature: Some(0.2),
            max_tool_iterations: 50,
            ..Default::default()
        };

        let ledger = context_assembly_ledger(ContextAssemblyInput {
            model: "qwen-test",
            turn: 3,
            llm_call_depth: 1,
            messages: &messages,
            tools: &[],
            completion_config: &config,
            context_window_tokens: Some(100),
            previous_call_total_chars: Some(10),
            transcript_policy: TranscriptPolicy::SummarizedTranscript,
        });

        assert_eq!(ledger.turn, 3);
        assert_eq!(ledger.llm_call_depth, 1);
        assert_eq!(ledger.components[0].inclusion_reason, "base_system_prompt");
        assert_eq!(
            ledger.components[1].inclusion_reason,
            "authoritative_initial_context_packet"
        );
        assert_eq!(
            ledger.components[2].inclusion_reason,
            "retained_assistant_tool_request"
        );
        assert_eq!(
            ledger.components[3].inclusion_reason,
            "retained_raw_tool_result"
        );
        assert!(ledger.delta_chars_from_previous_call.unwrap() > 0);
        assert_ne!(ledger.pressure_band, "unknown");
    }

    #[test]
    fn pressure_bands_are_trace_visible() {
        assert_eq!(pressure_band(None), "unknown");
        assert_eq!(pressure_band(Some(0.10)), "green");
        assert_eq!(pressure_band(Some(0.20)), "yellow");
        assert_eq!(pressure_band(Some(0.30)), "orange");
        assert_eq!(pressure_band(Some(0.50)), "red");
    }
}
