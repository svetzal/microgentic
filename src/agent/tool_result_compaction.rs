//! Replacing old, large tool results in the transcript with short summaries.

use super::TranscriptPolicy;
use super::context_ledger::{estimate_prompt_tokens, estimate_tokens, pressure_band};
use super::file_observations::FILE_OBSERVATION_PREFIX;
use super::stream_events::limit_preview;
use crate::runtime_events as events;
use crate::trace::TraceRecorder;
use anyhow::Result;
use mojentic::llm::models::{LlmMessage, MessageRole};
use mojentic::llm::tools::LlmTool;

pub(super) const RETAIN_RAW_TOOL_RESULT_RECENT_COUNT: usize = 4;
pub(super) const RETAIN_RAW_TOOL_RESULT_MAX_CHARS: usize = 6_000;
pub(super) const REPAIR_HANDOFF_RAW_TOOL_RESULT_RECENT_COUNT: usize = 2;
pub(super) const REPAIR_HANDOFF_RAW_TOOL_RESULT_MAX_CHARS: usize = 3_000;
pub(crate) const TOOL_RESULT_SUMMARY_PREFIX: &str = "[harness-retained-tool-result-summary]";

#[derive(Debug, Clone, Copy)]
pub(super) struct ToolResultCompaction {
    pub(super) enabled: bool,
    pub(super) raw_recent_count: usize,
    pub(super) max_raw_tool_result_chars: usize,
    pub(super) preserve_latest_failed_validation: bool,
}

pub(super) fn compact_retained_tool_results(
    messages: &mut [LlmMessage],
    tools: &[Box<dyn LlmTool>],
    trace: &TraceRecorder,
    turn: usize,
    llm_call_depth: usize,
    transcript_policy: TranscriptPolicy,
    context_window_tokens: Option<usize>,
) -> Result<()> {
    let retained_tool_indices = messages
        .iter()
        .enumerate()
        .filter_map(|(index, message)| (message.role == MessageRole::Tool).then_some(index))
        .collect::<Vec<_>>();
    let latest_failed_validation_index =
        latest_failed_validation_tool_index(messages, &retained_tool_indices);
    let effective = effective_tool_result_compaction(
        transcript_policy,
        messages,
        tools,
        context_window_tokens,
        latest_failed_validation_index,
    );
    let compaction = effective.compaction;
    if !compaction.enabled {
        return Ok(());
    }
    if effective.repair_handoff_active {
        trace.event(
            "llm.context_assembly.validation_repair_handoff",
            serde_json::json!({
                "turn": turn,
                "llm_call_depth": llm_call_depth,
                "transcript_policy": transcript_policy,
                "effective_assembly_policy": "append_validation_repair_packet",
                "estimated_tokens_before_compaction": effective.estimated_tokens_before_compaction,
                "utilization_before_compaction": effective.utilization_before_compaction,
                "pressure_band_before_compaction": effective.pressure_band_before_compaction,
                "latest_failed_validation_index": latest_failed_validation_index,
                "raw_recent_tool_results_retained": compaction.raw_recent_count,
                "max_raw_tool_result_chars": compaction.max_raw_tool_result_chars,
            }),
        )?;
    }
    let latest_failed_validation_index = compaction
        .preserve_latest_failed_validation
        .then_some(latest_failed_validation_index)
        .flatten();
    let retain_raw_from = retained_tool_indices
        .len()
        .saturating_sub(compaction.raw_recent_count);

    for (ordinal, message_index) in retained_tool_indices.into_iter().enumerate() {
        if ordinal >= retain_raw_from {
            continue;
        }
        if Some(message_index) == latest_failed_validation_index {
            continue;
        }
        let message = &mut messages[message_index];
        let Some(content) = message.content.as_ref() else {
            continue;
        };
        if content.len() <= compaction.max_raw_tool_result_chars
            || content.starts_with(TOOL_RESULT_SUMMARY_PREFIX)
            || content.starts_with(FILE_OBSERVATION_PREFIX)
        {
            continue;
        }

        let original_chars = content.len();
        let original_estimated_tokens = estimate_tokens(original_chars);
        let tool_name = message
            .tool_calls
            .as_ref()
            .and_then(|calls| calls.first())
            .map(|call| call.name.clone())
            .unwrap_or_else(|| "unknown".to_string());
        let preview = limit_preview(content, 1_200);
        let summary = format!(
            "{TOOL_RESULT_SUMMARY_PREFIX}\n\
             Tool result summary retained in prompt to reduce context pressure.\n\
             Tool: {tool_name}\n\
             Original chars: {original_chars}\n\
             Original estimated tokens: {original_estimated_tokens}\n\
             Raw result remains available in earlier trace tool events.\n\
             Preview:\n{preview}"
        );
        let retained_chars = summary.len();
        message.content = Some(summary);
        trace.event(
            events::LLM_CONTEXT_ASSEMBLY_TOOL_RESULT_COMPACTED,
            serde_json::json!({
                "turn": turn,
                "llm_call_depth": llm_call_depth,
                "message_index": message_index,
                "tool_name": tool_name,
                "original_chars": original_chars,
                "original_estimated_tokens": original_estimated_tokens,
                "retained_chars": retained_chars,
                "retained_estimated_tokens": estimate_tokens(retained_chars),
                "transcript_policy": transcript_policy,
                "effective_repair_handoff": effective.repair_handoff_active,
                "raw_recent_tool_results_retained": compaction.raw_recent_count,
                "max_raw_tool_result_chars": compaction.max_raw_tool_result_chars,
                "preserved_latest_failed_validation_index": latest_failed_validation_index,
            }),
        )?;
    }

    Ok(())
}

#[derive(Debug, Clone, Copy)]
struct EffectiveToolResultCompaction {
    compaction: ToolResultCompaction,
    repair_handoff_active: bool,
    estimated_tokens_before_compaction: usize,
    utilization_before_compaction: Option<f64>,
    pressure_band_before_compaction: &'static str,
}

fn effective_tool_result_compaction(
    transcript_policy: TranscriptPolicy,
    messages: &[LlmMessage],
    tools: &[Box<dyn LlmTool>],
    context_window_tokens: Option<usize>,
    latest_failed_validation_index: Option<usize>,
) -> EffectiveToolResultCompaction {
    let estimated_tokens_before_compaction = estimate_prompt_tokens(messages, tools);
    let utilization_before_compaction = context_window_tokens
        .filter(|tokens| *tokens > 0)
        .map(|tokens| estimated_tokens_before_compaction as f64 / tokens as f64);
    let pressure_band_before_compaction = pressure_band(utilization_before_compaction);
    let repair_handoff_active = transcript_policy == TranscriptPolicy::SummarizedRepairHandoff
        && latest_failed_validation_index.is_some()
        && pressure_band_before_compaction == "red";
    let compaction = if repair_handoff_active {
        ToolResultCompaction {
            enabled: true,
            raw_recent_count: REPAIR_HANDOFF_RAW_TOOL_RESULT_RECENT_COUNT,
            max_raw_tool_result_chars: REPAIR_HANDOFF_RAW_TOOL_RESULT_MAX_CHARS,
            preserve_latest_failed_validation: true,
        }
    } else {
        transcript_policy.compaction()
    };

    EffectiveToolResultCompaction {
        compaction,
        repair_handoff_active,
        estimated_tokens_before_compaction,
        utilization_before_compaction,
        pressure_band_before_compaction,
    }
}

fn latest_failed_validation_tool_index(
    messages: &[LlmMessage],
    retained_tool_indices: &[usize],
) -> Option<usize> {
    retained_tool_indices.iter().rev().copied().find(|index| {
        messages[*index]
            .content
            .as_deref()
            .is_some_and(is_failed_validation_tool_result)
    })
}

fn is_failed_validation_tool_result(content: &str) -> bool {
    content.contains("\"validation_probe\":true")
        && content.contains("\"success\":false")
        && content.contains("\"repair_required\"")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::context_ledger::{ContextAssemblyInput, context_assembly_ledger};
    use mojentic::llm::CompletionConfig;
    use mojentic::llm::models::LlmToolCall;
    use std::collections::HashMap;

    #[test]
    fn compact_retained_tool_results_summarizes_old_large_payloads() {
        let trace = TraceRecorder::in_memory();
        let mut messages = vec![LlmMessage::system("system"), LlmMessage::user("task")];
        for index in 0..=RETAIN_RAW_TOOL_RESULT_RECENT_COUNT {
            messages.push(LlmMessage {
                role: MessageRole::Tool,
                content: Some("x".repeat(RETAIN_RAW_TOOL_RESULT_MAX_CHARS + 100 + index)),
                tool_calls: Some(vec![LlmToolCall {
                    id: Some(format!("call-{index}")),
                    name: "read_file".to_string(),
                    arguments: HashMap::new(),
                }]),
                image_paths: None,
                reasoning_content: None,
                native_items: None,
            });
        }

        compact_retained_tool_results(
            &mut messages,
            &[],
            &trace,
            1,
            2,
            TranscriptPolicy::SummarizedTranscript,
            Some(1_000),
        )
        .unwrap();

        let first_tool = messages
            .iter()
            .find(|message| message.role == MessageRole::Tool)
            .unwrap();
        assert!(
            first_tool
                .content
                .as_deref()
                .unwrap()
                .starts_with(TOOL_RESULT_SUMMARY_PREFIX)
        );
        let raw_tool_count = messages
            .iter()
            .filter(|message| {
                message.role == MessageRole::Tool
                    && !message
                        .content
                        .as_deref()
                        .unwrap_or_default()
                        .starts_with(TOOL_RESULT_SUMMARY_PREFIX)
            })
            .count();
        assert_eq!(raw_tool_count, RETAIN_RAW_TOOL_RESULT_RECENT_COUNT);
        let ledger = context_assembly_ledger(ContextAssemblyInput {
            model: "test",
            turn: 1,
            llm_call_depth: 3,
            messages: &messages,
            tools: &[],
            completion_config: &CompletionConfig::default(),
            context_window_tokens: Some(1_000),
            previous_call_total_chars: None,
            transcript_policy: TranscriptPolicy::SummarizedTranscript,
        });
        assert!(
            ledger
                .components
                .iter()
                .any(|component| component.inclusion_reason == "retained_summarized_tool_result")
        );
        let content = trace.recorded_jsonl();
        assert!(content.contains("\"kind\":\"llm.context_assembly.tool_result_compacted\""));
        assert!(content.contains("\"tool_name\":\"read_file\""));
    }

    #[test]
    fn full_transcript_policy_keeps_large_tool_results_raw() {
        let trace = TraceRecorder::in_memory();
        let mut messages = vec![LlmMessage::system("system"), LlmMessage::user("task")];
        messages.push(LlmMessage {
            role: MessageRole::Tool,
            content: Some("x".repeat(RETAIN_RAW_TOOL_RESULT_MAX_CHARS + 100)),
            tool_calls: Some(vec![LlmToolCall {
                id: Some("call-1".to_string()),
                name: "read_file".to_string(),
                arguments: HashMap::new(),
            }]),
            image_paths: None,
            reasoning_content: None,
            native_items: None,
        });

        compact_retained_tool_results(
            &mut messages,
            &[],
            &trace,
            1,
            2,
            TranscriptPolicy::FullTranscript,
            Some(1_000),
        )
        .unwrap();

        assert!(
            !messages[2]
                .content
                .as_deref()
                .unwrap()
                .starts_with(TOOL_RESULT_SUMMARY_PREFIX)
        );
        let content = trace.recorded_jsonl();
        assert!(!content.contains("llm.context_assembly.tool_result_compacted"));
    }

    #[test]
    fn validation_repair_packet_preserves_latest_failed_validation() {
        let trace = TraceRecorder::in_memory();
        let mut messages = vec![LlmMessage::system("system"), LlmMessage::user("task")];
        messages.push(LlmMessage {
            role: MessageRole::Tool,
            content: Some("old-read".repeat(1_000)),
            tool_calls: Some(vec![LlmToolCall {
                id: Some("call-1".to_string()),
                name: "read_file".to_string(),
                arguments: HashMap::new(),
            }]),
            image_paths: None,
            reasoning_content: None,
            native_items: None,
        });
        let failed_validation = serde_json::json!({
            "validation_probe": true,
            "success": false,
            "repair_required": { "command": "cargo test" },
            "stdout": "failure".repeat(1_000)
        })
        .to_string();
        messages.push(LlmMessage {
            role: MessageRole::Tool,
            content: Some(failed_validation),
            tool_calls: Some(vec![LlmToolCall {
                id: Some("call-2".to_string()),
                name: "shell_command".to_string(),
                arguments: HashMap::new(),
            }]),
            image_paths: None,
            reasoning_content: None,
            native_items: None,
        });
        messages.push(LlmMessage {
            role: MessageRole::Tool,
            content: Some("latest-small".to_string()),
            tool_calls: Some(vec![LlmToolCall {
                id: Some("call-3".to_string()),
                name: "read_file".to_string(),
                arguments: HashMap::new(),
            }]),
            image_paths: None,
            reasoning_content: None,
            native_items: None,
        });

        compact_retained_tool_results(
            &mut messages,
            &[],
            &trace,
            1,
            2,
            TranscriptPolicy::ValidationRepairPacket,
            Some(1_000),
        )
        .unwrap();

        assert!(
            messages[2]
                .content
                .as_deref()
                .unwrap()
                .starts_with(TOOL_RESULT_SUMMARY_PREFIX)
        );
        assert!(
            messages[3]
                .content
                .as_deref()
                .unwrap()
                .contains("\"validation_probe\":true")
        );
    }

    #[test]
    fn summarized_repair_handoff_uses_repair_packet_compaction_only_under_red_pressure() {
        let trace = TraceRecorder::in_memory();
        let failed_validation = serde_json::json!({
            "validation_probe": true,
            "success": false,
            "repair_required": { "command": "cargo test" },
            "stdout": "failure".repeat(2_000)
        })
        .to_string();
        let mut messages = vec![LlmMessage::system("system"), LlmMessage::user("task")];
        for index in 0..=RETAIN_RAW_TOOL_RESULT_RECENT_COUNT {
            messages.push(LlmMessage {
                role: MessageRole::Tool,
                content: Some(format!("old-read-{index}").repeat(1_200)),
                tool_calls: Some(vec![LlmToolCall {
                    id: Some(format!("call-{index}")),
                    name: "read_file".to_string(),
                    arguments: HashMap::new(),
                }]),
                image_paths: None,
                reasoning_content: None,
                native_items: None,
            });
        }
        messages.push(LlmMessage {
            role: MessageRole::Tool,
            content: Some(failed_validation),
            tool_calls: Some(vec![LlmToolCall {
                id: Some("validation-call".to_string()),
                name: "shell_command".to_string(),
                arguments: HashMap::new(),
            }]),
            image_paths: None,
            reasoning_content: None,
            native_items: None,
        });

        compact_retained_tool_results(
            &mut messages,
            &[],
            &trace,
            4,
            8,
            TranscriptPolicy::SummarizedRepairHandoff,
            Some(1_000),
        )
        .unwrap();

        let raw_tool_count = messages
            .iter()
            .filter(|message| {
                message.role == MessageRole::Tool
                    && !message
                        .content
                        .as_deref()
                        .unwrap_or_default()
                        .starts_with(TOOL_RESULT_SUMMARY_PREFIX)
            })
            .count();
        assert_eq!(raw_tool_count, REPAIR_HANDOFF_RAW_TOOL_RESULT_RECENT_COUNT);
        assert!(
            messages
                .last()
                .and_then(|message| message.content.as_deref())
                .is_some_and(|content| content.contains("\"validation_probe\":true"))
        );
        let content = trace.recorded_jsonl();
        assert!(content.contains("\"kind\":\"llm.context_assembly.validation_repair_handoff\""));
        assert!(content.contains("\"effective_repair_handoff\":true"));
    }
}
