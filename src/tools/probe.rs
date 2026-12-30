//! Tools that report on the work: `execute_probe` and
//! `submit_acceptance_evidence`.

use super::{ToolScope, required_array, required_str, to_mojentic_error};
use crate::runtime_events as events;
use anyhow::{Context, Result};
use async_trait::async_trait;
use mojentic::llm::tools::{FunctionDescriptor, LlmTool, ToolDescriptor, ToolRunCtx};
use serde_json::{Value, json};
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct SubmitAcceptanceEvidenceTool {
    pub(super) scope: ToolScope,
}

#[async_trait]
impl LlmTool for SubmitAcceptanceEvidenceTool {
    async fn run(
        &self,
        args: &HashMap<String, Value>,
        _ctx: &ToolRunCtx,
    ) -> mojentic::Result<Value> {
        self.scope.note_tool_call();
        let ids = required_array(args, "acceptance_ids")
            .and_then(|values| {
                values
                    .iter()
                    .map(|value| {
                        value
                            .as_str()
                            .map(str::to_string)
                            .context("acceptance_ids entries must be strings")
                    })
                    .collect::<Result<Vec<_>>>()
            })
            .map_err(to_mojentic_error)?;
        let evidence = required_str(args, "evidence").map_err(to_mojentic_error)?;
        let result = self
            .scope
            .submit_acceptance_evidence(&ids, evidence)
            .map_err(to_mojentic_error);
        let payload = match &result {
            Ok(snapshot) => json!({
                "accepted_ids": ids,
                "mutation_epoch": snapshot.mutation_epoch,
                "incomplete_ids": snapshot.incomplete_ids,
                "coverage_complete": snapshot.is_complete(),
                "authority": "coverage_only",
            }),
            Err(error) => json!({ "error": error.to_string() }),
        };
        self.scope.trace_tool_event(
            crate::runtime_events::TOOL_SUBMIT_ACCEPTANCE_EVIDENCE,
            payload.clone(),
        );
        result.map(|snapshot| {
            json!({
                "accepted_ids": ids,
                "mutation_epoch": snapshot.mutation_epoch,
                "incomplete_ids": snapshot.incomplete_ids,
                "coverage_complete": snapshot.is_complete(),
                "authority": "coverage_only",
            })
        })
    }

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            r#type: "function".to_string(),
            function: FunctionDescriptor {
                name: "submit_acceptance_evidence".to_string(),
                description: "Record which advisory acceptance-ledger entries are covered by cited observations after the latest workspace mutation. This tracks coverage only and does not replace deterministic validation.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "acceptance_ids": {
                            "type": "array",
                            "items": { "type": "string" },
                            "minItems": 1,
                            "uniqueItems": true
                        },
                        "evidence": {
                            "type": "string",
                            "description": "Concise citation of the command, test, inspection, or observed result covering these IDs."
                        }
                    },
                    "required": ["acceptance_ids", "evidence"]
                }),
            },
        }
    }

    fn clone_box(&self) -> Box<dyn LlmTool> {
        Box::new(self.clone())
    }
}

#[derive(Debug, Clone)]
pub struct ExecuteProbeTool {
    pub(super) scope: ToolScope,
}

#[async_trait]
impl LlmTool for ExecuteProbeTool {
    async fn run(
        &self,
        args: &HashMap<String, Value>,
        _ctx: &ToolRunCtx,
    ) -> mojentic::Result<Value> {
        self.scope.note_tool_call();
        let probe_id = required_str(args, "probe_id").map_err(to_mojentic_error)?;
        let result = self
            .scope
            .execute_probe(probe_id)
            .await
            .map_err(to_mojentic_error);
        let payload = match &result {
            Ok(value) => value.clone(),
            Err(error) => json!({ "error": error.to_string() }),
        };
        self.scope
            .trace_tool_event(events::TOOL_EXECUTE_PROBE, payload);
        result
    }

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            r#type: "function".to_string(),
            function: FunctionDescriptor {
                name: "execute_probe".to_string(),
                description: "Execute one adapter-owned validation probe by stable probe ID. The harness owns the registered implementation; do not recreate it with another tool.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": { "probe_id": { "type": "string" } },
                    "required": ["probe_id"]
                }),
            },
        }
    }

    fn clone_box(&self) -> Box<dyn LlmTool> {
        Box::new(self.clone())
    }
}
