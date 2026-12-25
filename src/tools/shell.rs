//! The `shell_command` tool.

use super::workspace_view::changed_shell_mutation_paths;
use super::{ToolScope, required_str, to_mojentic_error};
use crate::project_io::{CommandFailure, CommandRequest, PIPEFAIL_PREAMBLE};
#[cfg(test)]
use crate::test_clock::timeout;
use anyhow::{Result, bail};
use async_trait::async_trait;
use mojentic::llm::tools::{FunctionDescriptor, LlmTool, ToolDescriptor, ToolRunCtx};
use serde_json::{Value, json};
use std::collections::HashMap;
use tokio::time::Duration;
#[cfg(not(test))]
use tokio::time::timeout;

const MAX_CAPTURED_OUTPUT_BYTES: usize = 20_000;
const DEFAULT_SHELL_TIMEOUT_SECS: u64 = 300;
const MAX_SHELL_TIMEOUT_SECS: u64 = 1800;

#[derive(Debug, Clone)]
pub struct ShellCommandTool {
    pub(super) scope: ToolScope,
}

#[async_trait]
impl LlmTool for ShellCommandTool {
    async fn run(
        &self,
        args: &HashMap<String, Value>,
        _ctx: &ToolRunCtx,
    ) -> mojentic::Result<Value> {
        self.scope.note_tool_call();
        let result = self.shell(args).await.map_err(to_mojentic_error);
        let payload = match &result {
            Ok(value) => value.clone(),
            Err(error) => json!({ "error": error.to_string() }),
        };
        self.scope.trace_tool_event("tool.shell_command", payload);
        result
    }

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            r#type: "function".to_string(),
            function: FunctionDescriptor {
                name: "shell_command".to_string(),
                description: "Run a shell command from the writable workspace by default, or another scoped child directory. The command result is observational unless it matches an executor-owned declared probe."
                    .to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "command": { "type": "string" },
                        "cwd": { "type": "string" },
                        "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 1800 }
                    },
                    "required": ["command"]
                }),
            },
        }
    }

    fn clone_box(&self) -> Box<dyn LlmTool> {
        Box::new(self.clone())
    }
}

impl ShellCommandTool {
    pub(super) async fn shell(&self, args: &HashMap<String, Value>) -> Result<Value> {
        self.shell_effect(args, None).await
    }

    pub(super) async fn shell_declared_probe(
        &self,
        probe_id: &str,
        command: &str,
    ) -> Result<Value> {
        self.shell_effect(
            &HashMap::from([("command".to_string(), json!(command))]),
            Some(probe_id),
        )
        .await
    }

    pub(super) async fn shell_effect(
        &self,
        args: &HashMap<String, Value>,
        declared_probe_id: Option<&str>,
    ) -> Result<Value> {
        let command = required_str(args, "command")?;
        validate_shell_command(command)?;
        let cwd = self
            .scope
            .resolve_shell_cwd(args.get("cwd").and_then(Value::as_str))?;
        self.scope.check_write(&cwd)?;
        let timeout_secs = args
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_SHELL_TIMEOUT_SECS)
            .min(MAX_SHELL_TIMEOUT_SECS);
        // Arbitrary model-authored shell is observational. Only an
        // executor-owned declared probe has acceptance authority.
        let validation_probe = declared_probe_id.is_some();
        let policy_before_command = self.scope.policy_snapshot();
        let command_family = self.scope.profile().command_family(command);
        let before_mutation_snapshot = match self.scope.shell_mutation_snapshot() {
            Ok(snapshot) => Some(snapshot),
            Err(error) => {
                let _ = self.scope.trace.event(
                    "agent.shell.mutation_snapshot_failed",
                    json!({
                        "command": command,
                        "cwd": self.scope.relative_display(&cwd),
                        "phase": "before",
                        "error": error.to_string(),
                    }),
                );
                None
            }
        };
        let commands = &self.scope.io.commands;
        let mut request = CommandRequest::new(
            commands.shell(),
            &["-c", &format!("{PIPEFAIL_PREAMBLE}{command}")],
        )
        .in_directory(&cwd);
        request.process_group = true;
        // Whichever of these ends the wait first drops the command, which
        // kills it and what it started.
        let waited = tokio::select! {
            result = timeout(Duration::from_secs(timeout_secs), commands.run(request)) => Some(result),
            _ = self.scope.cancellation.cancelled() => None,
        };
        let output = match waited {
            Some(Ok(result)) => result.map_err(|failure| {
                let stage = match failure {
                    CommandFailure::Spawn(_) => "spawning",
                    CommandFailure::Input(_) | CommandFailure::Wait(_) => "running",
                };
                anyhow::Error::new(failure.into_io())
                    .context(format!("{stage} command {command:?}"))
            })?,
            Some(Err(_elapsed)) => {
                if !validation_probe {
                    self.scope.note_observed_command(command, None);
                }
                bail!("command timed out after {timeout_secs}s");
            }
            None => {
                if !validation_probe {
                    self.scope.note_observed_command(command, None);
                }
                bail!("command cancelled");
            }
        };
        if !validation_probe {
            self.scope
                .note_observed_command(command, output.status.code());
        }
        let stdout = capture_output(&output.stdout);
        let stderr = capture_output(&output.stderr);
        self.scope
            .note_declared_probe_phases(command, &stdout, &stderr)?;
        let (shell_mutation_paths, shell_mutation_snapshot_error) =
            if let Some(before_snapshot) = before_mutation_snapshot {
                match self.scope.shell_mutation_snapshot() {
                    Ok(after_snapshot) => {
                        let paths = changed_shell_mutation_paths(&before_snapshot, &after_snapshot);
                        (paths, None)
                    }
                    Err(error) => {
                        let error = error.to_string();
                        let _ = self.scope.trace.event(
                            "agent.shell.mutation_snapshot_failed",
                            json!({
                                "command": command,
                                "cwd": self.scope.relative_display(&cwd),
                                "phase": "after",
                                "error": error.clone(),
                            }),
                        );
                        (Vec::new(), Some(error))
                    }
                }
            } else {
                (Vec::new(), None)
            };
        let shell_mutation_sensed = !shell_mutation_paths.is_empty();
        let repair_required = if validation_probe {
            self.scope.note_validation_probe_result(
                declared_probe_id,
                command,
                &output,
                &stdout,
                &stderr,
            )?
        } else {
            None
        };
        let validation_probe_clears_pending_source_writes = validation_probe
            && policy_before_command.validation_required_after_write
            && output.status.success();
        self.scope.note_sensed_shell_mutation(&shell_mutation_paths);
        if shell_mutation_sensed {
            let _ = self.scope.trace.event(
                "agent.shell.mutation_sensed",
                json!({
                    "command": command,
                    "cwd": self.scope.relative_display(&cwd),
                    "paths": shell_mutation_paths.clone(),
                    "validation_required_after_write": true,
                }),
            );
        }
        let policy_snapshot = self.scope.policy_snapshot();
        Ok(json!({
            "cwd": self.scope.relative_display(&cwd),
            "command": command,
            "command_family": command_family,
            "validation_probe": validation_probe,
            "validation_probe_clears_pending_source_writes": validation_probe_clears_pending_source_writes,
            "total_shell_probes": policy_snapshot.total_shell_probes,
            "total_write_operations": policy_snapshot.total_write_operations,
            "status": output.status.code(),
            "success": output.status.success(),
            "stdout": stdout.content,
            "stdout_truncated": stdout.truncated,
            "stderr": stderr.content,
            "stderr_truncated": stderr.truncated,
            "shell_mutation_sensed": shell_mutation_sensed,
            "shell_mutation_paths": shell_mutation_paths,
            "shell_mutation_requires_validation": shell_mutation_sensed,
            "shell_mutation_snapshot_error": shell_mutation_snapshot_error,
            "repair_required": repair_required
        }))
    }
}

fn validate_shell_command(command: &str) -> Result<()> {
    if command.contains('\0') {
        bail!("shell command must not contain a NUL byte");
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct CapturedOutput {
    pub(super) content: String,
    pub(super) truncated: bool,
}

fn capture_output(bytes: &[u8]) -> CapturedOutput {
    let content = String::from_utf8_lossy(bytes);
    if content.len() <= MAX_CAPTURED_OUTPUT_BYTES {
        return CapturedOutput {
            content: content.to_string(),
            truncated: false,
        };
    }
    CapturedOutput {
        content: content.chars().take(MAX_CAPTURED_OUTPUT_BYTES).collect(),
        truncated: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::patch::PATCH_TIMEOUT_SECS;

    #[test]
    fn shell_validation_does_not_infer_paths_from_program_text() {
        assert!(
            validate_shell_command("python -c \"value = Path(root) / 'file'; route = '/predict'\"")
                .is_ok()
        );
        assert!(validate_shell_command("sed -i '/from/a replacement' source.py").is_ok());
    }

    #[test]
    fn shell_validation_rejects_nul_bytes() {
        assert!(validate_shell_command("printf 'before\0after'").is_err());
    }

    #[test]
    fn truncates_long_output() {
        let bytes = vec![b'a'; MAX_CAPTURED_OUTPUT_BYTES + 10];
        let output = capture_output(&bytes);
        assert_eq!(output.content.len(), MAX_CAPTURED_OUTPUT_BYTES);
        assert!(output.truncated);
    }

    #[test]
    fn shell_timeout_policy_supports_long_local_builds() {
        assert_eq!(DEFAULT_SHELL_TIMEOUT_SECS, 300);
        assert_eq!(MAX_SHELL_TIMEOUT_SECS, 1800);
        assert_eq!(PATCH_TIMEOUT_SECS, 300);
    }
}
