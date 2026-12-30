//! Tools that look at the workspace: `read_file` and `list_tree`.

use super::text_edit::select_lines;
use super::workspace_view::{TreeCollectContext, collect_tree};
use super::{ToolScope, limit_text, required_str, to_mojentic_error};
use crate::runtime_events as events;
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use mojentic::llm::tools::{FunctionDescriptor, LlmTool, ToolDescriptor, ToolRunCtx};
use serde_json::{Value, json};
use std::collections::HashMap;

const DEFAULT_READ_MAX_BYTES: usize = 20_000;
const DEFAULT_TREE_MAX_DEPTH: usize = 4;
const DEFAULT_TREE_MAX_ENTRIES: usize = 200;

#[derive(Debug, Clone)]
pub struct ReadFileTool {
    pub(super) scope: ToolScope,
}

#[async_trait]
impl LlmTool for ReadFileTool {
    async fn run(
        &self,
        args: &HashMap<String, Value>,
        _ctx: &ToolRunCtx,
    ) -> mojentic::Result<Value> {
        self.scope.note_tool_call();
        let result = self.read(args).await.map_err(to_mojentic_error);
        let payload = match &result {
            Ok(value) => value.clone(),
            Err(error) => json!({ "error": error.to_string() }),
        };
        self.scope.trace_tool_event(events::TOOL_READ_FILE, payload);
        result
    }

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            r#type: "function".to_string(),
            function: FunctionDescriptor {
                name: "read_file".to_string(),
                description: "Read a named UTF-8 file under the active project root, including gitignored local references. Task read restrictions still apply.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "line_start": { "type": "integer", "minimum": 1 },
                        "line_end": { "type": "integer", "minimum": 1 },
                        "max_bytes": { "type": "integer", "minimum": 1 }
                    },
                    "required": ["path"]
                }),
            },
        }
    }

    fn clone_box(&self) -> Box<dyn LlmTool> {
        Box::new(self.clone())
    }
}

impl ReadFileTool {
    pub(super) async fn read(&self, args: &HashMap<String, Value>) -> Result<Value> {
        let path_arg = required_str(args, "path")?;
        let max_bytes = args
            .get("max_bytes")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_READ_MAX_BYTES as u64) as usize;
        let line_start = args.get("line_start").and_then(Value::as_u64);
        let line_end = args.get("line_end").and_then(Value::as_u64);
        validate_line_range(line_start, line_end)?;
        let path = self.scope.resolve_existing_or_new(path_arg)?;
        // A named read is explicit access, not workspace discovery. Git ignore
        // rules keep references out of discovery and Git, not out of this read.
        self.scope
            .check_access("read", &path, &self.scope.access.read_allow)?;
        let canonical = self
            .scope
            .files()
            .canonicalize(&path)
            .with_context(|| format!("canonicalizing read path {}", path.display()))?;
        self.scope
            .check_access("read", &canonical, &self.scope.access.read_allow)?;
        self.scope.relative_path(&canonical)?;
        self.scope.note_read_target(&canonical);
        let content = self
            .scope
            .io
            .read_to_string(&canonical)
            .await
            .with_context(|| format!("reading {}", path.display()))?;
        let lines = select_lines(&content, line_start, line_end);
        let byte_limited = limit_text(&lines.content, max_bytes);
        Ok(json!({
            "path": self.scope.relative_display(&path),
            "content": byte_limited.content,
            "line_start": lines.selected_start,
            "line_end": lines.selected_end,
            "total_lines": lines.total_lines,
            "truncated_by_lines": lines.truncated,
            "truncated_by_bytes": byte_limited.truncated
        }))
    }
}

#[derive(Debug, Clone)]
pub struct ListTreeTool {
    pub(super) scope: ToolScope,
}

#[async_trait]
impl LlmTool for ListTreeTool {
    async fn run(
        &self,
        args: &HashMap<String, Value>,
        _ctx: &ToolRunCtx,
    ) -> mojentic::Result<Value> {
        self.scope.note_tool_call();
        let result = self.list(args).map_err(to_mojentic_error);
        let payload = match &result {
            Ok(value) => value.clone(),
            Err(error) => json!({ "error": error.to_string() }),
        };
        self.scope.trace_tool_event(events::TOOL_LIST_TREE, payload);
        result
    }

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            r#type: "function".to_string(),
            function: FunctionDescriptor {
                name: "list_tree".to_string(),
                description: "List files and directories under the active experiment root with depth and entry limits. Respects the workspace .gitignore.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "max_depth": { "type": "integer", "minimum": 0, "maximum": 12 },
                        "max_entries": { "type": "integer", "minimum": 1, "maximum": 2000 },
                        "include_hidden": { "type": "boolean" }
                    }
                }),
            },
        }
    }

    fn clone_box(&self) -> Box<dyn LlmTool> {
        Box::new(self.clone())
    }
}

impl ListTreeTool {
    pub(super) fn list(&self, args: &HashMap<String, Value>) -> Result<Value> {
        let root = self
            .scope
            .resolve_existing_dir(args.get("path").and_then(Value::as_str))?;
        if !self.scope.is_read_visible(&root) {
            self.scope.check_read(&root)?;
        }
        let max_depth = args
            .get("max_depth")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_TREE_MAX_DEPTH as u64)
            .min(12) as usize;
        let max_entries = args
            .get("max_entries")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_TREE_MAX_ENTRIES as u64)
            .min(2000) as usize;
        let include_hidden = args
            .get("include_hidden")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut entries = Vec::new();
        let mut truncated = false;
        let ignore = self.scope.workspace_ignore()?;
        let mut context = TreeCollectContext {
            scope: &self.scope,
            max_depth,
            max_entries,
            include_hidden,
            ignore,
        };
        collect_tree(&mut context, &root, 0, &mut entries, &mut truncated)?;
        Ok(json!({
            "path": self.scope.relative_display(&root),
            "max_depth": max_depth,
            "max_entries": max_entries,
            "include_hidden": include_hidden,
            "entries": entries,
            "entry_count": entries.len(),
            "truncated": truncated
        }))
    }
}

fn validate_line_range(line_start: Option<u64>, line_end: Option<u64>) -> Result<()> {
    if let (Some(start), Some(end)) = (line_start, line_end)
        && end < start
    {
        bail!("line_end must be greater than or equal to line_start");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_inverted_line_ranges() {
        assert!(validate_line_range(Some(10), Some(2)).is_err());
    }
}
