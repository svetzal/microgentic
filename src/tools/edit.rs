//! Tools that write files: whole files, text edits, line edits and change
//! sets. [`super::text_edit`] works out the new text.

use super::text_edit::{
    AtomicLineRangeBatchCall, PreparedLineRangeEdit, apply_text_edits, in_application_order,
    line_range_replacement, mutation_receipt, plan_line_edits, planned_content, required_edit_str,
    required_u64, selected_line_range, splice_line_edits, split_lines_preserving_newlines,
    verify_optional_file_hash,
};
use super::{ToolScope, required_array, required_str, to_mojentic_error};
use crate::project_io::ProjectIo;
use crate::runtime_events as events;
use crate::sha256::sha256_hex;
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use mojentic::llm::tools::{FunctionDescriptor, LlmTool, ToolDescriptor, ToolRunCtx};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct WriteFileTool {
    pub(super) scope: ToolScope,
}

#[async_trait]
impl LlmTool for WriteFileTool {
    async fn run(
        &self,
        args: &HashMap<String, Value>,
        _ctx: &ToolRunCtx,
    ) -> mojentic::Result<Value> {
        self.scope.note_tool_call();
        let result = self.write(args).await.map_err(to_mojentic_error);
        let payload = match &result {
            Ok(value) => value.clone(),
            Err(error) => json!({ "error": error.to_string() }),
        };
        self.scope
            .trace_tool_event(events::TOOL_WRITE_FILE, payload);
        result
    }

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            r#type: "function".to_string(),
            function: FunctionDescriptor {
                name: "write_file".to_string(),
                description: "Create a new UTF-8 file or replace an entire existing UTF-8 file under the active experiment root. For existing source repairs, prefer edit_file; write_file is whole-file replacement and must preserve unrelated content."
                    .to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "content": { "type": "string" }
                    },
                    "required": ["path", "content"]
                }),
            },
        }
    }

    fn clone_box(&self) -> Box<dyn LlmTool> {
        Box::new(self.clone())
    }
}

impl WriteFileTool {
    pub(super) async fn write(&self, args: &HashMap<String, Value>) -> Result<Value> {
        let path_arg = required_str(args, "path")?;
        let content = required_str(args, "content")?;
        let path = self.scope.resolve_existing_or_new(path_arg)?;
        self.scope.check_write(&path)?;
        let previous_content = match self.scope.io.read(&path).await {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
        };
        let new_content = content.as_bytes();
        let content_changed = previous_content.as_deref() != Some(new_content);
        let previous_bytes = previous_content.as_ref().map(Vec::len);
        let before_sha256 = previous_content.as_deref().map(sha256_hex);
        let after_sha256 = sha256_hex(new_content);
        self.scope.note_write_intent(std::slice::from_ref(&path))?;
        self.scope
            .note_patch_fallback_choice(std::slice::from_ref(&path), "write_file", None)?;
        if let Some(parent) = path.parent() {
            self.scope
                .io
                .create_dir_all(parent)
                .await
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        self.scope
            .io
            .write(&path, content)
            .await
            .with_context(|| format!("writing {}", path.display()))?;
        let mut result = json!({
            "path": self.scope.relative_display(&path),
            "bytes_written": content.len(),
            "previous_bytes": previous_bytes,
            "content_changed": content_changed,
            "before_sha256": before_sha256,
            "after_sha256": after_sha256
        });
        if self.scope.tool_surface().mutation_receipts() {
            result["mutation_receipt"] = mutation_receipt(
                previous_content
                    .as_deref()
                    .and_then(|bytes| std::str::from_utf8(bytes).ok()),
                content,
                self.scope.runtime_state_snapshot().mutation_epoch,
            );
        }
        Ok(result)
    }
}

#[derive(Debug, Clone)]
pub struct EditFileTool {
    pub(super) scope: ToolScope,
}

#[async_trait]
impl LlmTool for EditFileTool {
    async fn run(
        &self,
        args: &HashMap<String, Value>,
        _ctx: &ToolRunCtx,
    ) -> mojentic::Result<Value> {
        self.scope.note_tool_call();
        let result = self.edit(args).await.map_err(to_mojentic_error);
        let payload = match &result {
            Ok(value) => value.clone(),
            Err(error) => json!({ "error": error.to_string() }),
        };
        self.scope.trace_tool_event(events::TOOL_EDIT_FILE, payload);
        result
    }

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            r#type: "function".to_string(),
            function: FunctionDescriptor {
                name: "edit_file".to_string(),
                description: "Apply one or more structured text edits to an existing UTF-8 file under the active experiment root. Use replace_exact for a unique snippet, replace_lines/delete_lines for known line ranges, insert_before/insert_after for a unique anchor, and replace_between for a bounded block between unique anchors. Insert operations are line-aware: when the anchor is a complete line, or the anchor is the non-whitespace suffix of an indented line, inserted text is placed on adjacent complete lines instead of being concatenated onto the anchor line. replace_between is also line-aware for preserved end anchors and returns a boundary preview."
                    .to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "edits": {
                            "type": "array",
                            "minItems": 1,
                            "items": {
                                "type": "object",
                                "properties": {
                                    "kind": {
                                        "type": "string",
                                        "enum": [
                                            "replace_exact",
                                            "replace_lines",
                                            "replace_between",
                                            "insert_before",
                                            "insert_after",
                                            "delete_lines"
                                        ]
                                    },
                                    "old": {
                                        "type": "string",
                                        "description": "Existing unique snippet for replace_exact."
                                    },
                                    "new": {
                                        "type": "string",
                                        "description": "Replacement text for replace_exact, replace_lines, or replace_between."
                                    },
                                    "anchor": {
                                        "type": "string",
                                        "description": "Existing unique snippet for insert_before or insert_after."
                                    },
                                    "text": {
                                        "type": "string",
                                        "description": "Inserted text for insert_before or insert_after."
                                    },
                                    "start_anchor": {
                                        "type": "string",
                                        "description": "Unique starting anchor for replace_between."
                                    },
                                    "end_anchor": {
                                        "type": "string",
                                        "description": "Unique ending anchor for replace_between."
                                    },
                                    "include_start": {
                                        "type": "boolean",
                                        "description": "For replace_between, include start_anchor in the replaced region. Defaults to true."
                                    },
                                    "include_end": {
                                        "type": "boolean",
                                        "description": "For replace_between, include end_anchor in the replaced region. Defaults to false."
                                    },
                                    "start_line": { "type": "integer", "minimum": 1 },
                                    "end_line": { "type": "integer", "minimum": 1 },
                                    "expected": {
                                        "type": "string",
                                        "description": "Optional context that must appear in the selected line range or replace_between block."
                                    }
                                },
                                "required": ["kind"]
                            }
                        }
                    },
                    "required": ["path", "edits"]
                }),
            },
        }
    }

    fn clone_box(&self) -> Box<dyn LlmTool> {
        Box::new(self.clone())
    }
}

impl EditFileTool {
    pub(super) async fn edit(&self, args: &HashMap<String, Value>) -> Result<Value> {
        let path_arg = required_str(args, "path")?;
        let edits = required_array(args, "edits")?;
        let path = self.scope.resolve_existing_or_new(path_arg)?;
        self.scope.check_write(&path)?;
        if !self.scope.files().is_file(&path) {
            bail!(
                "edit_file can only edit existing files; use write_file to create {}",
                self.scope.relative_display(&path)
            );
        }

        let original = self
            .scope
            .io
            .read_to_string(&path)
            .await
            .with_context(|| format!("reading {}", path.display()))?;
        let (content, applied) = apply_text_edits(&original, edits)?;

        self.scope.note_write_intent(std::slice::from_ref(&path))?;
        self.scope
            .io
            .write(&path, content.as_bytes())
            .await
            .with_context(|| format!("writing {}", path.display()))?;
        let mut result = json!({
            "path": self.scope.relative_display(&path),
            "edit_count": applied.len(),
            "bytes_before": original.len(),
            "bytes_after": content.len(),
            "edits_applied": applied,
        });
        if self.scope.tool_surface().mutation_receipts() {
            result["mutation_receipt"] = mutation_receipt(
                Some(&original),
                &content,
                self.scope.runtime_state_snapshot().mutation_epoch,
            );
        }
        Ok(result)
    }
}

#[derive(Debug, Clone)]
pub struct ReplaceFileLinesTool {
    pub(super) scope: ToolScope,
}

#[derive(Debug)]
pub(super) struct AtomicLineRangeBatchResult {
    call_index: usize,
    pub(super) ok: bool,
    pub(super) content: String,
}

#[async_trait]
impl LlmTool for ReplaceFileLinesTool {
    async fn run(
        &self,
        args: &HashMap<String, Value>,
        _ctx: &ToolRunCtx,
    ) -> mojentic::Result<Value> {
        if let Some(batch) = args.get("__harness_atomic_batch").and_then(Value::as_array) {
            let calls = batch
                .iter()
                .map(|item| {
                    let call_index = item
                        .get("call_index")
                        .and_then(Value::as_u64)
                        .and_then(|value| usize::try_from(value).ok())
                        .context("atomic line-mutation batch item omitted call_index")?;
                    let arguments = item
                        .get("arguments")
                        .cloned()
                        .and_then(|value| serde_json::from_value(value).ok())
                        .context("atomic line-mutation batch item omitted arguments")?;
                    Ok(AtomicLineRangeBatchCall {
                        call_index,
                        tool_name: item
                            .get("tool_name")
                            .and_then(Value::as_str)
                            .unwrap_or("replace_file_lines")
                            .to_string(),
                        arguments,
                    })
                })
                .collect::<Result<Vec<_>>>()
                .map_err(to_mojentic_error)?;
            let results = run_atomic_line_range_batch(&self.scope, &calls).await;
            return Ok(json!({
                "atomic_batch": true,
                "results": results.into_iter().map(|result| {
                    json!({
                        "call_index": result.call_index,
                        "ok": result.ok,
                        "content": serde_json::from_str::<Value>(&result.content)
                            .unwrap_or_else(|_| json!({ "error": result.content })),
                    })
                }).collect::<Vec<_>>(),
            }));
        }
        self.scope.note_tool_call();
        let result = self.replace(args).await.map_err(to_mojentic_error);
        let payload = match &result {
            Ok(value) => value.clone(),
            Err(error) => json!({ "error": error.to_string() }),
        };
        self.scope
            .trace_tool_event("tool.replace_file_lines", payload);
        result
    }

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            r#type: "function".to_string(),
            function: FunctionDescriptor {
                name: "replace_file_lines".to_string(),
                description: "Replace one inclusive line range in an existing UTF-8 file. Line numbers are the absolute prefixes shown by read_file. If the selected range ends at a line boundary, the replacement remains a complete line even when its text omits the trailing newline. Returns the actual resulting numbered lines and reports any boundary normalization."
                    .to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "start_line": { "type": "integer", "minimum": 1 },
                        "end_line": { "type": "integer", "minimum": 1 },
                        "replacement": { "type": "string" },
                        "expected_file_sha256": {
                            "type": "string",
                            "description": "Optional hash from the newest file view."
                        }
                    },
                    "required": ["path", "start_line", "end_line", "replacement"]
                }),
            },
        }
    }

    fn clone_box(&self) -> Box<dyn LlmTool> {
        Box::new(self.clone())
    }
}

#[derive(Debug, Clone)]
pub struct InsertFileLinesTool {
    pub(super) scope: ToolScope,
}

#[derive(Debug, Clone)]
pub struct UnifiedLineEditTool {
    pub(super) scope: ToolScope,
}

#[async_trait]
impl LlmTool for UnifiedLineEditTool {
    async fn run(
        &self,
        args: &HashMap<String, Value>,
        _ctx: &ToolRunCtx,
    ) -> mojentic::Result<Value> {
        if let Some(batch) = args.get("__harness_atomic_batch").and_then(Value::as_array) {
            let calls = batch
                .iter()
                .map(|item| {
                    let call_index = item
                        .get("call_index")
                        .and_then(Value::as_u64)
                        .and_then(|value| usize::try_from(value).ok())
                        .context("atomic line-mutation batch item omitted call_index")?;
                    let arguments = item
                        .get("arguments")
                        .cloned()
                        .and_then(|value| serde_json::from_value(value).ok())
                        .context("atomic line-mutation batch item omitted arguments")?;
                    Ok(AtomicLineRangeBatchCall {
                        call_index,
                        tool_name: "edit_file".to_string(),
                        arguments,
                    })
                })
                .collect::<Result<Vec<_>>>()
                .map_err(to_mojentic_error)?;
            let results = run_atomic_line_range_batch(&self.scope, &calls).await;
            return Ok(json!({
                "atomic_batch": true,
                "results": results.into_iter().map(|result| {
                    json!({
                        "call_index": result.call_index,
                        "ok": result.ok,
                        "content": serde_json::from_str::<Value>(&result.content)
                            .unwrap_or_else(|_| json!({ "error": result.content })),
                    })
                }).collect::<Vec<_>>(),
            }));
        }

        self.scope.note_tool_call();
        let result = self.edit(args).await.map_err(to_mojentic_error);
        let payload = match &result {
            Ok(value) => value.clone(),
            Err(error) => json!({ "error": error.to_string() }),
        };
        self.scope.trace_tool_event(events::TOOL_EDIT_FILE, payload);
        result
    }

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            r#type: "function".to_string(),
            function: FunctionDescriptor {
                name: "edit_file".to_string(),
                description: "Use this single tool for every file change. For additions, choose insert_after or insert_before so the visible anchor line remains untouched. Choose replace only when existing lines must be rewritten, and create only for a new path. Line numbers are the absolute prefixes from read_file. Concurrent calls for one file share the same pre-edit coordinates."
                    .to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "operation": {
                            "type": "string",
                            "enum": ["insert_after", "insert_before", "replace", "create"],
                            "description": "For additive edits, choose insert_after or insert_before. The anchor line is preserved."
                        },
                        "line": {
                            "type": "integer",
                            "minimum": 1,
                            "description": "Anchor line for insertion, or first inclusive line for replacement. Omit only for create."
                        },
                        "end_line": {
                            "type": "integer",
                            "minimum": 1,
                            "description": "Optional last inclusive replacement line. Defaults to line. Omit for insertion and create."
                        },
                        "content": {
                            "type": "string",
                            "description": "Complete content to create, insert, or replace."
                        },
                        "expected_file_sha256": {
                            "type": "string",
                            "description": "Optional hash from the newest file view."
                        }
                    },
                    "required": ["path", "operation", "content"]
                }),
            },
        }
    }

    fn clone_box(&self) -> Box<dyn LlmTool> {
        Box::new(self.clone())
    }
}

impl UnifiedLineEditTool {
    pub(super) async fn edit(&self, args: &HashMap<String, Value>) -> Result<Value> {
        let operation = required_str(args, "operation")?;
        if operation == "create" {
            return self.create(args).await;
        }
        if !matches!(operation, "replace" | "insert_before" | "insert_after") {
            bail!("operation must be create, replace, insert_before, or insert_after");
        }
        let call = AtomicLineRangeBatchCall {
            call_index: 0,
            tool_name: "edit_file".to_string(),
            arguments: args.clone(),
        };
        let (path, original, mut edits) =
            prepare_atomic_line_range_batch(&self.scope, &[call], 1).await?;
        let edit = edits.pop().context("prepared line edit was missing")?;
        let content = splice_line_edits(&original, std::slice::from_ref(&edit));
        self.scope.note_write_intent(std::slice::from_ref(&path))?;
        self.scope
            .io
            .write(&path, content.as_bytes())
            .await
            .with_context(|| format!("writing {}", path.display()))?;
        Ok(line_mutation_result(
            &self.scope,
            &path,
            &original,
            &content,
            &edit,
            None,
        ))
    }

    pub(super) async fn create(&self, args: &HashMap<String, Value>) -> Result<Value> {
        let path_arg = required_str(args, "path")?;
        let content = args
            .get("content")
            .and_then(Value::as_str)
            .context("missing required string argument \"content\"")?;
        let path = self.scope.resolve_existing_or_new(path_arg)?;
        self.scope.check_write(&path)?;
        if self.scope.files().exists(&path) {
            bail!("create requires a new file; {path_arg:?} already exists");
        }
        if let Some(parent) = path.parent() {
            self.scope
                .io
                .create_dir_all(parent)
                .await
                .with_context(|| format!("creating parent directories for {}", path.display()))?;
        }
        self.scope.note_write_intent(std::slice::from_ref(&path))?;
        self.scope
            .io
            .write(&path, content.as_bytes())
            .await
            .with_context(|| format!("creating {}", path.display()))?;
        Ok(json!({
            "path": self.scope.relative_display(&path),
            "operation": "create",
            "bytes_before": 0,
            "bytes_after": content.len(),
            "mutation_receipt": mutation_receipt(
                None,
                content,
                self.scope.runtime_state_snapshot().mutation_epoch,
            ),
        }))
    }
}

#[async_trait]
impl LlmTool for InsertFileLinesTool {
    async fn run(
        &self,
        args: &HashMap<String, Value>,
        _ctx: &ToolRunCtx,
    ) -> mojentic::Result<Value> {
        self.scope.note_tool_call();
        let result = self.insert(args).await.map_err(to_mojentic_error);
        let payload = match &result {
            Ok(value) => value.clone(),
            Err(error) => json!({ "error": error.to_string() }),
        };
        self.scope
            .trace_tool_event("tool.insert_file_lines", payload);
        result
    }

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            r#type: "function".to_string(),
            function: FunctionDescriptor {
                name: "insert_file_lines".to_string(),
                description: "Insert new complete lines immediately before or after one visible anchor line without replacing that line. Use this for additive edits near braces or neighboring fields. The anchor_line is the absolute prefix shown by read_file. Returns the resulting numbered neighborhood."
                    .to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "anchor_line": { "type": "integer", "minimum": 1 },
                        "position": { "type": "string", "enum": ["before", "after"] },
                        "content": {
                            "type": "string",
                            "description": "The new line or lines. A missing boundary newline is added when needed."
                        },
                        "expected_file_sha256": {
                            "type": "string",
                            "description": "Optional hash from the newest file view."
                        }
                    },
                    "required": ["path", "anchor_line", "position", "content"]
                }),
            },
        }
    }

    fn clone_box(&self) -> Box<dyn LlmTool> {
        Box::new(self.clone())
    }
}

impl InsertFileLinesTool {
    pub(super) async fn insert(&self, args: &HashMap<String, Value>) -> Result<Value> {
        let call = AtomicLineRangeBatchCall {
            call_index: 0,
            tool_name: "insert_file_lines".to_string(),
            arguments: args.clone(),
        };
        let (path, original, mut edits) =
            prepare_atomic_line_range_batch(&self.scope, &[call], 1).await?;
        let edit = edits.pop().context("prepared insertion was missing")?;
        let content = splice_line_edits(&original, std::slice::from_ref(&edit));
        self.scope.note_write_intent(std::slice::from_ref(&path))?;
        self.scope
            .io
            .write(&path, content.as_bytes())
            .await
            .with_context(|| format!("writing {}", path.display()))?;
        Ok(line_mutation_result(
            &self.scope,
            &path,
            &original,
            &content,
            &edit,
            None,
        ))
    }
}

impl ReplaceFileLinesTool {
    pub(super) async fn replace(&self, args: &HashMap<String, Value>) -> Result<Value> {
        let path_arg = required_str(args, "path")?;
        let start_line = required_u64(args, "start_line")?;
        let end_line = required_u64(args, "end_line")?;
        let replacement = args
            .get("replacement")
            .and_then(Value::as_str)
            .context("missing required string argument \"replacement\"")?;
        let path = self.scope.resolve_existing_or_new(path_arg)?;
        self.scope.check_write(&path)?;
        if !self.scope.files().is_file(&path) {
            bail!("replace_file_lines can only edit an existing file: {path_arg}");
        }
        let original = self
            .scope
            .io
            .read_to_string(&path)
            .await
            .with_context(|| format!("reading {}", path.display()))?;
        verify_optional_file_hash(args, &original)?;
        let (start_index, end_index, selected) =
            selected_line_range(&original, start_line, end_line, 0)?;
        let normalized = line_range_replacement(&selected, replacement);
        let mut lines = split_lines_preserving_newlines(&original);
        lines.splice(start_index..end_index, [normalized.text.clone()]);
        let content = lines.concat();
        self.scope.note_write_intent(std::slice::from_ref(&path))?;
        self.scope
            .io
            .write(&path, content.as_bytes())
            .await
            .with_context(|| format!("writing {}", path.display()))?;
        Ok(json!({
            "path": self.scope.relative_display(&path),
            "start_line": start_line,
            "end_line": end_line,
            "bytes_before": original.len(),
            "bytes_after": content.len(),
            "requested_replacement_bytes": replacement.len(),
            "normalized_replacement_bytes": normalized.text.len(),
            "line_boundary_normalized": normalized.line_boundary_normalized,
            "mutation_receipt": mutation_receipt(
                Some(&original),
                &content,
                self.scope.runtime_state_snapshot().mutation_epoch,
            ),
        }))
    }
}

pub(super) async fn run_atomic_line_range_batch(
    scope: &ToolScope,
    calls: &[AtomicLineRangeBatchCall],
) -> Vec<AtomicLineRangeBatchResult> {
    for _ in calls {
        scope.note_tool_call();
    }
    let prepared = prepare_atomic_line_range_batch(scope, calls, 2).await;
    let (path, original, edits) = match prepared {
        Ok(value) => value,
        Err(error) => return atomic_line_range_batch_errors(scope, calls, &error.to_string()),
    };
    let original_sha256 = sha256_hex(original.as_bytes());
    let content = splice_line_edits(&original, &edits);
    if let Err(error) = scope.note_write_intent(std::slice::from_ref(&path)) {
        return atomic_line_range_batch_errors(scope, calls, &error.to_string());
    }
    if let Err(error) = scope
        .io
        .write(&path, content.as_bytes())
        .await
        .with_context(|| format!("writing {}", path.display()))
    {
        return atomic_line_range_batch_errors(scope, calls, &error.to_string());
    }
    let mutation_epoch = scope.runtime_state_snapshot().mutation_epoch;
    let receipt = mutation_receipt(Some(&original), &content, mutation_epoch);
    let after_sha256 = sha256_hex(content.as_bytes());
    let application_order = in_application_order(&edits)
        .into_iter()
        .map(|edit| edit.call_index)
        .collect::<Vec<_>>();
    let batch_payload = json!({
        "path": scope.relative_display(&path),
        "batch_size": edits.len(),
        "coordinate_space": "shared_pre_mutation_snapshot",
        "commit_count": 1,
        "original_sha256": original_sha256,
        "after_sha256": after_sha256,
        "application_order_by_call_index": application_order,
        "mutation_epoch": mutation_epoch,
    });
    scope.trace_tool_event("tool.line_mutation.atomic_batch", batch_payload.clone());

    edits
        .into_iter()
        .map(|edit| {
            let value = line_mutation_result(
                scope,
                &path,
                &original,
                &content,
                &edit,
                Some((&batch_payload, &receipt)),
            );
            scope.trace_tool_event(&format!("tool.{}", edit.tool_name), value.clone());
            AtomicLineRangeBatchResult {
                call_index: edit.call_index,
                ok: true,
                content: value.to_string(),
            }
        })
        .collect()
}

async fn prepare_atomic_line_range_batch(
    scope: &ToolScope,
    calls: &[AtomicLineRangeBatchCall],
    minimum_calls: usize,
) -> Result<(PathBuf, String, Vec<PreparedLineRangeEdit>)> {
    if calls.len() < minimum_calls {
        bail!("line-mutation batch requires at least {minimum_calls} calls");
    }
    let path_arg = calls
        .first()
        .and_then(|call| call.arguments.get("path"))
        .and_then(Value::as_str)
        .context("missing required string argument \"path\"")?;
    if calls
        .iter()
        .any(|call| call.arguments.get("path").and_then(Value::as_str) != Some(path_arg))
    {
        bail!("atomic line-mutation batch calls must target one file");
    }
    if calls.iter().any(|call| {
        call.tool_name == "edit_file"
            && call.arguments.get("operation").and_then(Value::as_str) == Some("create")
    }) {
        bail!("edit_file create cannot be combined with other edits to the same path");
    }
    let path = scope.resolve_existing_or_new(path_arg)?;
    scope.check_write(&path)?;
    if !scope.files().is_file(&path) {
        bail!("replace_file_lines can only edit an existing file: {path_arg}");
    }
    let original = scope
        .io
        .read_to_string(&path)
        .await
        .with_context(|| format!("reading {}", path.display()))?;
    let edits = plan_line_edits(&original, calls)?;
    Ok((path, original, edits))
}

fn atomic_line_range_batch_errors(
    scope: &ToolScope,
    calls: &[AtomicLineRangeBatchCall],
    error: &str,
) -> Vec<AtomicLineRangeBatchResult> {
    let message = format!("atomic line-mutation batch rejected: {error}");
    scope.trace_tool_event(
        "tool.line_mutation.atomic_batch",
        json!({
            "batch_size": calls.len(),
            "committed": false,
            "error": message,
        }),
    );
    calls
        .iter()
        .map(|call| {
            let value = json!({ "error": message, "atomic_batch": true });
            scope.trace_tool_event(&format!("tool.{}", call.tool_name), value.clone());
            AtomicLineRangeBatchResult {
                call_index: call.call_index,
                ok: false,
                content: value.to_string(),
            }
        })
        .collect()
}

fn line_mutation_result(
    scope: &ToolScope,
    path: &Path,
    original: &str,
    content: &str,
    edit: &PreparedLineRangeEdit,
    atomic: Option<(&Value, &Value)>,
) -> Value {
    let receipt = atomic
        .map(|(_, receipt)| (*receipt).clone())
        .unwrap_or_else(|| {
            mutation_receipt(
                Some(original),
                content,
                scope.runtime_state_snapshot().mutation_epoch,
            )
        });
    if let Some(position) = &edit.position {
        let mut value = json!({
            "path": scope.relative_display(path),
            "anchor_line": edit.start_line,
            "bytes_before": original.len(),
            "bytes_after": content.len(),
            "requested_content_bytes": edit.replacement.len(),
            "normalized_content_bytes": edit.normalized.text.len(),
            "line_boundary_normalized": edit.normalized.line_boundary_normalized,
            "mutation_receipt": receipt,
        });
        if edit.tool_name == "edit_file" {
            value["operation"] = json!(position);
        } else {
            value["position"] = json!(position);
        }
        if let Some((batch, _)) = atomic {
            value["atomic_batch"] = batch.clone();
        }
        value
    } else {
        let mut value = json!({
            "path": scope.relative_display(path),
            "start_line": edit.start_line,
            "end_line": edit.end_line,
            "bytes_before": original.len(),
            "bytes_after": content.len(),
            "requested_replacement_bytes": edit.replacement.len(),
            "normalized_replacement_bytes": edit.normalized.text.len(),
            "line_boundary_normalized": edit.normalized.line_boundary_normalized,
            "mutation_receipt": receipt,
        });
        if edit.tool_name == "edit_file" {
            value["operation"] = json!("replace");
        }
        if let Some((batch, _)) = atomic {
            value["atomic_batch"] = batch.clone();
        }
        value
    }
}

#[derive(Debug, Clone)]
pub struct ApplyChangeSetTool {
    pub(super) scope: ToolScope,
}

#[derive(Debug)]
struct PreparedChange {
    path: PathBuf,
    before: Option<String>,
    after: String,
}

#[async_trait]
impl LlmTool for ApplyChangeSetTool {
    async fn run(
        &self,
        args: &HashMap<String, Value>,
        _ctx: &ToolRunCtx,
    ) -> mojentic::Result<Value> {
        self.scope.note_tool_call();
        let result = self.apply(args).await.map_err(to_mojentic_error);
        let payload = match &result {
            Ok(value) => value.clone(),
            Err(error) => json!({ "error": error.to_string() }),
        };
        self.scope
            .trace_tool_event("tool.apply_change_set", payload);
        result
    }

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            r#type: "function".to_string(),
            function: FunctionDescriptor {
                name: "apply_change_set".to_string(),
                description: "Preflight and apply a multi-file change set. Every entry must be valid before any file is changed. Use replace_lines for existing files and create_file for new files. Returns actual numbered results for every changed file."
                    .to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "changes": {
                            "type": "array",
                            "minItems": 1,
                            "items": {
                                "type": "object",
                                "properties": {
                                    "kind": {
                                        "type": "string",
                                        "enum": ["replace_lines", "create_file"]
                                    },
                                    "path": { "type": "string" },
                                    "start_line": { "type": "integer", "minimum": 1 },
                                    "end_line": { "type": "integer", "minimum": 1 },
                                    "replacement": { "type": "string" },
                                    "content": { "type": "string" },
                                    "expected_file_sha256": { "type": "string" }
                                },
                                "required": ["kind", "path"]
                            }
                        }
                    },
                    "required": ["changes"]
                }),
            },
        }
    }

    fn clone_box(&self) -> Box<dyn LlmTool> {
        Box::new(self.clone())
    }
}

impl ApplyChangeSetTool {
    pub(super) async fn apply(&self, args: &HashMap<String, Value>) -> Result<Value> {
        let changes = required_array(args, "changes")?;
        let mut prepared = Vec::with_capacity(changes.len());
        let mut seen = HashSet::new();
        for (index, change) in changes.iter().enumerate() {
            let object = change
                .as_object()
                .with_context(|| format!("changes[{index}] must be an object"))?;
            let kind = required_edit_str(object, index, "kind")?;
            let path_arg = required_edit_str(object, index, "path")?;
            let path = self.scope.resolve_existing_or_new(path_arg)?;
            self.scope.check_write(&path)?;
            if !seen.insert(path.clone()) {
                bail!("changes[{index}] repeats path {path_arg:?}; combine edits for one file");
            }
            let before = match self.scope.io.read_to_string(&path).await {
                Ok(content) => Some(content),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => {
                    return Err(error).with_context(|| format!("reading {}", path.display()));
                }
            };
            let after = planned_content(kind, object, index, path_arg, before.as_deref())?;
            prepared.push(PreparedChange {
                path,
                before,
                after,
            });
        }

        let paths = prepared
            .iter()
            .map(|change| change.path.clone())
            .collect::<Vec<_>>();
        self.scope.note_write_intent(&paths)?;
        let mut written = Vec::new();
        for change in &prepared {
            if let Some(parent) = change.path.parent() {
                self.scope
                    .io
                    .create_dir_all(parent)
                    .await
                    .with_context(|| format!("creating {}", parent.display()))?;
            }
            if let Err(error) = self
                .scope
                .io
                .write(&change.path, change.after.as_bytes())
                .await
            {
                rollback_prepared_changes(&self.scope.io, &prepared, &written).await?;
                return Err(error).with_context(|| format!("writing {}", change.path.display()));
            }
            written.push(change.path.clone());
        }
        let mutation_epoch = self.scope.runtime_state_snapshot().mutation_epoch;
        let receipts = prepared
            .iter()
            .map(|change| {
                json!({
                    "path": self.scope.relative_display(&change.path),
                    "mutation_receipt": mutation_receipt(
                        change.before.as_deref(),
                        &change.after,
                        mutation_epoch,
                    ),
                })
            })
            .collect::<Vec<_>>();
        Ok(json!({
            "change_count": prepared.len(),
            "mutation_epoch": mutation_epoch,
            "changes": receipts,
        }))
    }
}

async fn rollback_prepared_changes(
    io: &ProjectIo,
    prepared: &[PreparedChange],
    written: &[PathBuf],
) -> Result<()> {
    for path in written.iter().rev() {
        let change = prepared
            .iter()
            .find(|change| &change.path == path)
            .expect("written paths come from prepared changes");
        match &change.before {
            Some(content) => io
                .write(path, content)
                .await
                .with_context(|| format!("rolling back {}", path.display()))?,
            None => io
                .remove_file(path)
                .await
                .with_context(|| format!("rolling back {}", path.display()))?,
        }
    }
    Ok(())
}
