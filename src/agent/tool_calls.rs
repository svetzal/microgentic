//! Running the tools one response asked for, and reading what their results
//! mean: repairs, source edits, atomic batches and repeated inspections.

use super::validation_ledger::is_validation_probe_result;
use mojentic::llm::models::LlmToolCall;
use mojentic::llm::tools::{LlmTool, ToolRunCtx};
use serde::Serialize;
use std::collections::BTreeMap;
use tokio::time::Instant;

pub(super) fn tool_result_requires_repair(result: &ToolCallRunResult) -> bool {
    serde_json::from_str::<serde_json::Value>(&result.content)
        .ok()
        .and_then(|value| value.get("repair_required").cloned())
        .is_some_and(|repair| !repair.is_null())
}

#[derive(Debug)]
pub(super) struct ToolCallRunResult {
    pub(super) ok: bool,
    pub(super) content: String,
    pub(super) duration_ms: u128,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct InspectionLoopDecision {
    pub(super) signature: String,
    pub(super) repeated_count: usize,
    pub(super) limit: usize,
    pub(super) turn: usize,
    pub(super) llm_call_depth: usize,
}

#[derive(Debug, Default)]
pub(super) struct InspectionLoopTracker {
    pub(super) runtime: crate::runtime::RuntimeState,
}

impl InspectionLoopTracker {
    pub(super) fn observe(
        &mut self,
        turn: usize,
        llm_call_depth: usize,
        call: &LlmToolCall,
        result: &ToolCallRunResult,
        profile: &dyn crate::profile::DomainProfile,
    ) -> Option<InspectionLoopDecision> {
        if self.runtime.meaningful_action_seen {
            return None;
        }
        if is_meaningful_source_edit(call, result, profile) || is_validation_probe_result(result) {
            self.runtime.meaningful_action_seen = true;
            self.runtime.repeated_inspections.clear();
            return None;
        }

        let signature = inspection_signature(call)?;
        let event = crate::runtime::RuntimeEvent::Inspection {
            signature: signature.clone(),
        };
        let decision = crate::runtime::RuntimePolicy.decide(&self.runtime, &event);
        self.runtime.reduce(&event);
        match decision {
            crate::runtime::RuntimeDecision::StopRepeatedInspection { count, .. } => {
                Some(InspectionLoopDecision {
                    signature,
                    repeated_count: count,
                    limit: crate::runtime::MAX_PRE_VALIDATION_REPEATED_INSPECTIONS,
                    turn,
                    llm_call_depth,
                })
            }
            _ => None,
        }
    }
}

pub(super) async fn run_tool_call(
    call: &LlmToolCall,
    tools: &[Box<dyn LlmTool>],
    correlation_id: &str,
) -> ToolCallRunResult {
    let started = Instant::now();
    let ctx = ToolRunCtx {
        correlation_id: Some(correlation_id.to_string()),
        source: Some("adaptive-agent-harness".to_string()),
        ..Default::default()
    };
    let Some(tool) = tools.iter().find(|tool| tool.matches(&call.name)) else {
        return ToolCallRunResult {
            ok: false,
            content: serde_json::json!({
                "error": format!("Tool {:?} not found", call.name)
            })
            .to_string(),
            duration_ms: started.elapsed().as_millis(),
        };
    };

    match tool.run(&call.arguments, &ctx).await {
        Ok(value) => ToolCallRunResult {
            ok: true,
            content: serde_json::to_string(&value).unwrap_or_else(|error| {
                serde_json::json!({ "error": error.to_string() }).to_string()
            }),
            duration_ms: started.elapsed().as_millis(),
        },
        Err(error) => ToolCallRunResult {
            ok: false,
            content: serde_json::json!({ "error": error.to_string() }).to_string(),
            duration_ms: started.elapsed().as_millis(),
        },
    }
}

pub(super) async fn run_response_atomic_line_mutation_batches(
    calls: &[LlmToolCall],
    tools: &[Box<dyn LlmTool>],
    correlation_id: &str,
) -> BTreeMap<usize, ToolCallRunResult> {
    let mut groups = BTreeMap::<String, Vec<(usize, &LlmToolCall)>>::new();
    for (call_index, call) in calls.iter().enumerate() {
        let is_line_mutation = matches!(
            call.name.as_str(),
            "replace_file_lines" | "insert_file_lines"
        ) || (call.name == "edit_file"
            && call
                .arguments
                .get("operation")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|operation| {
                    matches!(
                        operation,
                        "create" | "replace" | "insert_before" | "insert_after"
                    )
                }));
        if !is_line_mutation {
            continue;
        }
        let Some(path) = call
            .arguments
            .get("path")
            .and_then(serde_json::Value::as_str)
        else {
            continue;
        };
        groups
            .entry(path.to_string())
            .or_default()
            .push((call_index, call));
    }

    let mut results = BTreeMap::new();
    for (path, group) in groups.into_iter().filter(|(_, group)| group.len() > 1) {
        let batch_items = group
            .iter()
            .map(|(call_index, call)| {
                serde_json::json!({
                    "call_index": call_index,
                    "tool_name": call.name,
                    "arguments": call.arguments,
                })
            })
            .collect::<Vec<_>>();
        let synthetic_tool_name = if group.iter().all(|(_, call)| call.name == "edit_file") {
            "edit_file"
        } else {
            "replace_file_lines"
        };
        let synthetic = LlmToolCall {
            id: Some(format!("harness-atomic-line-mutation-{path}")),
            name: synthetic_tool_name.to_string(),
            arguments: std::collections::HashMap::from([(
                "__harness_atomic_batch".to_string(),
                serde_json::Value::Array(batch_items),
            )]),
        };
        let batch_result = run_tool_call(&synthetic, tools, correlation_id).await;
        let parsed = batch_result
            .ok
            .then(|| serde_json::from_str::<serde_json::Value>(&batch_result.content).ok())
            .flatten()
            .and_then(|value| {
                value
                    .get("results")
                    .and_then(serde_json::Value::as_array)
                    .cloned()
            });
        let Some(items) = parsed else {
            for (call_index, _) in group {
                results.insert(
                    call_index,
                    ToolCallRunResult {
                        ok: false,
                        content: serde_json::json!({
                            "error": "atomic line-mutation batch returned an invalid result",
                            "batch_error": batch_result.content,
                        })
                        .to_string(),
                        duration_ms: batch_result.duration_ms,
                    },
                );
            }
            continue;
        };
        for item in items {
            let Some(call_index) = item
                .get("call_index")
                .and_then(serde_json::Value::as_u64)
                .and_then(|value| usize::try_from(value).ok())
            else {
                continue;
            };
            let ok = item
                .get("ok")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let content = item.get("content").cloned().unwrap_or_else(
                || serde_json::json!({ "error": "atomic line-mutation result omitted content" }),
            );
            results.insert(
                call_index,
                ToolCallRunResult {
                    ok,
                    content: content.to_string(),
                    duration_ms: batch_result.duration_ms,
                },
            );
        }
        for (call_index, _) in group {
            results
                .entry(call_index)
                .or_insert_with(|| ToolCallRunResult {
                    ok: false,
                    content: serde_json::json!({
                        "error": "atomic line-mutation batch omitted a call result"
                    })
                    .to_string(),
                    duration_ms: batch_result.duration_ms,
                });
        }
    }
    results
}

fn inspection_signature(call: &LlmToolCall) -> Option<String> {
    match call.name.as_str() {
        "read_file" => {
            let path = call.arguments.get("path")?.as_str()?.trim();
            let line_start = call
                .arguments
                .get("line_start")
                .and_then(serde_json::Value::as_u64)
                .map(|value| value.to_string())
                .unwrap_or_else(|| "*".to_string());
            let line_end = call
                .arguments
                .get("line_end")
                .and_then(serde_json::Value::as_u64)
                .map(|value| value.to_string())
                .unwrap_or_else(|| "*".to_string());
            Some(format!("read_file:{path}:{line_start}-{line_end}"))
        }
        _ => None,
    }
}

pub(super) fn is_meaningful_source_edit(
    call: &LlmToolCall,
    result: &ToolCallRunResult,
    profile: &dyn crate::profile::DomainProfile,
) -> bool {
    if !result.ok {
        return false;
    }
    match call.name.as_str() {
        "edit_file" => call
            .arguments
            .get("path")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|path| profile.path_requires_validation_after_write(path)),
        "patch_file" | "apply_patch" | "apply_change_set" => true,
        "replace_file_lines" | "insert_file_lines" => call
            .arguments
            .get("path")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|path| profile.path_requires_validation_after_write(path)),
        "write_file" => call
            .arguments
            .get("path")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|path| profile.path_requires_validation_after_write(path)),
        _ => false,
    }
}

pub(super) fn atomic_line_range_batch_identity(result: &ToolCallRunResult) -> Option<String> {
    let value = serde_json::from_str::<serde_json::Value>(&result.content).ok()?;
    let batch = value.get("atomic_batch")?.as_object()?;
    Some(format!(
        "{}:{}:{}",
        batch.get("path")?.as_str()?,
        batch.get("after_sha256")?.as_str()?,
        batch.get("mutation_epoch")?.as_u64()?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_io::memory::MemoryProject;
    use crate::tools::ToolScope;
    use crate::tools::{ToolSurface, coding_tools};
    use crate::trace::TraceRecorder;
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::Arc;

    #[tokio::test(start_paused = true)]
    async fn sibling_line_range_calls_share_the_observed_coordinate_space() {
        let project = MemoryProject::new();
        let file = project.path().join("example.txt");
        project
            .write(&file, "one\ntwo\nthree\nfour\nfive\nsix\nseven\n")
            .unwrap();
        let scope = unrestricted_scope(&project);
        scope.configure_tool_surface(ToolSurface::LineRange);
        let tools = coding_tools(&scope);
        let calls = vec![
            LlmToolCall {
                id: Some("first".to_string()),
                name: "replace_file_lines".to_string(),
                arguments: HashMap::from([
                    ("path".to_string(), json!("example.txt")),
                    ("start_line".to_string(), json!(2)),
                    ("end_line".to_string(), json!(2)),
                    ("replacement".to_string(), json!("TWO-A\nTWO-B")),
                ]),
            },
            LlmToolCall {
                id: Some("second".to_string()),
                name: "replace_file_lines".to_string(),
                arguments: HashMap::from([
                    ("path".to_string(), json!("example.txt")),
                    ("start_line".to_string(), json!(6)),
                    ("end_line".to_string(), json!(6)),
                    ("replacement".to_string(), json!("SIX")),
                ]),
            },
        ];

        let results = run_response_atomic_line_mutation_batches(&calls, &tools, "test").await;

        assert_eq!(results.len(), 2);
        assert!(results.values().all(|result| result.ok));
        assert_eq!(
            project.read_to_string(file).unwrap(),
            "one\nTWO-A\nTWO-B\nthree\nfour\nfive\nSIX\nseven\n"
        );
        let policy = scope.policy_snapshot();
        assert_eq!(policy.total_tool_calls, 2);
        assert_eq!(policy.total_write_operations, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn sibling_insert_and_replace_calls_share_the_observed_coordinate_space() {
        let project = MemoryProject::new();
        let file = project.path().join("example.txt");
        project
            .write(&file, "one\ntwo\nthree\nfour\nfive\n")
            .unwrap();
        let scope = unrestricted_scope(&project);
        scope.configure_tool_surface(ToolSurface::LineRangeInsert);
        let tools = coding_tools(&scope);
        let calls = vec![
            LlmToolCall {
                id: Some("insert".to_string()),
                name: "insert_file_lines".to_string(),
                arguments: HashMap::from([
                    ("path".to_string(), json!("example.txt")),
                    ("anchor_line".to_string(), json!(2)),
                    ("position".to_string(), json!("after")),
                    ("content".to_string(), json!("TWO-AND-A-HALF")),
                ]),
            },
            LlmToolCall {
                id: Some("replace".to_string()),
                name: "replace_file_lines".to_string(),
                arguments: HashMap::from([
                    ("path".to_string(), json!("example.txt")),
                    ("start_line".to_string(), json!(4)),
                    ("end_line".to_string(), json!(4)),
                    ("replacement".to_string(), json!("FOUR")),
                ]),
            },
        ];

        let results = run_response_atomic_line_mutation_batches(&calls, &tools, "test").await;

        assert_eq!(results.len(), 2);
        assert!(results.values().all(|result| result.ok));
        assert_eq!(
            project.read_to_string(file).unwrap(),
            "one\ntwo\nTWO-AND-A-HALF\nthree\nFOUR\nfive\n"
        );
        assert_eq!(scope.policy_snapshot().total_write_operations, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn sibling_unified_edits_share_the_observed_coordinate_space() {
        let project = MemoryProject::new();
        let file = project.path().join("example.txt");
        project
            .write(&file, "one\ntwo\nthree\nfour\nfive\n")
            .unwrap();
        let scope = unrestricted_scope(&project);
        scope.configure_tool_surface(ToolSurface::UnifiedLineEdit);
        let tools = coding_tools(&scope);
        let calls = vec![
            LlmToolCall {
                id: Some("insert".to_string()),
                name: "edit_file".to_string(),
                arguments: HashMap::from([
                    ("path".to_string(), json!("example.txt")),
                    ("operation".to_string(), json!("insert_after")),
                    ("line".to_string(), json!(2)),
                    ("content".to_string(), json!("TWO-AND-A-HALF")),
                ]),
            },
            LlmToolCall {
                id: Some("replace".to_string()),
                name: "edit_file".to_string(),
                arguments: HashMap::from([
                    ("path".to_string(), json!("example.txt")),
                    ("operation".to_string(), json!("replace")),
                    ("line".to_string(), json!(4)),
                    ("end_line".to_string(), json!(4)),
                    ("content".to_string(), json!("FOUR")),
                ]),
            },
        ];

        let results = run_response_atomic_line_mutation_batches(&calls, &tools, "test").await;

        assert_eq!(results.len(), 2);
        assert!(results.values().all(|result| result.ok));
        assert_eq!(
            project.read_to_string(file).unwrap(),
            "one\ntwo\nTWO-AND-A-HALF\nthree\nFOUR\nfive\n"
        );
        assert_eq!(scope.policy_snapshot().total_write_operations, 1);
    }

    fn unrestricted_scope(project: &MemoryProject) -> ToolScope {
        ToolScope::new_profiled_in(
            project.io(),
            project.path().to_owned(),
            Arc::new(TraceRecorder::in_memory()),
            crate::profile::default_profile().profile_ref(),
            Vec::new(),
            Vec::new(),
        )
        .unwrap()
    }
}
