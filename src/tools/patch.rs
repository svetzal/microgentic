//! The `patch_file` tool: a unified diff applied by the system `patch`.

use super::patch_text::{patch_path_names, patch_strip_level};
use super::text_edit::mutation_receipt;
use super::{PatchFallbackSnapshot, ToolScope, required_str, to_mojentic_error};
use crate::project_io::{CommandFailure, CommandRequest, ProjectFiles, ProjectIo};
#[cfg(test)]
use crate::test_clock::timeout;
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use mojentic::llm::tools::{FunctionDescriptor, LlmTool, ToolDescriptor, ToolRunCtx};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use tokio::time::Duration;
#[cfg(not(test))]
use tokio::time::timeout;

pub(super) const PATCH_TIMEOUT_SECS: u64 = 300;

#[derive(Debug, Clone)]
pub struct PatchFileTool {
    pub(super) scope: ToolScope,
}

#[async_trait]
impl LlmTool for PatchFileTool {
    async fn run(
        &self,
        args: &HashMap<String, Value>,
        _ctx: &ToolRunCtx,
    ) -> mojentic::Result<Value> {
        self.scope.note_tool_call();
        let result = self.patch(args).await.map_err(to_mojentic_error);
        let payload = match &result {
            Ok(value) => value.clone(),
            Err(error) => json!({ "error": error.to_string() }),
        };
        self.scope.trace_tool_event("tool.patch_file", payload);
        result
    }

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            r#type: "function".to_string(),
            function: FunctionDescriptor {
                name: "apply_patch".to_string(),
                description: "Apply a unified diff under the active experiment root after a complete dry run. A failed dry run leaves every file unchanged."
                    .to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "patch": { "type": "string" }
                    },
                    "required": ["patch"]
                }),
            },
        }
    }

    fn clone_box(&self) -> Box<dyn LlmTool> {
        Box::new(self.clone())
    }
}

impl PatchFileTool {
    pub(super) async fn patch(&self, args: &HashMap<String, Value>) -> Result<Value> {
        let patch = required_str(args, "patch")?;
        let touched_paths = patch_paths(&self.scope, patch)?;
        validate_patch_paths(&self.scope, patch)?;
        let before = touched_paths
            .iter()
            .map(|path| {
                let content = self.scope.files().read_to_string(path).ok();
                (path.clone(), content)
            })
            .collect::<BTreeMap<_, _>>();
        self.scope.note_write_intent(&touched_paths)?;
        self.scope.note_patch_fallback_choice(
            &touched_paths,
            "patch_file_retry",
            Some(patch.len()),
        )?;
        let strip_level = patch_strip_level(patch);
        let artifacts = patch_artifact_paths(&self.scope, patch)?;
        let pre_existing_artifacts = existing_paths(self.scope.files(), &artifacts);

        let dry_run =
            match run_patch_command(&self.scope.io, &self.scope.root, patch, strip_level, true)
                .await
            {
                Ok(output) => output,
                Err(error) => {
                    let reason = error.to_string();
                    let fallbacks = self.scope.note_patch_failure(&touched_paths, &reason)?;
                    bail!(
                        "{reason}; patch fallback recommended: {}",
                        fallback_text(&fallbacks)
                    );
                }
            };
        if !dry_run.status.success() {
            let reason = format!(
                "patch dry-run failed with status {}: {}{}",
                dry_run.status,
                String::from_utf8_lossy(&dry_run.stderr),
                String::from_utf8_lossy(&dry_run.stdout)
            );
            let fallbacks = self.scope.note_patch_failure(&touched_paths, &reason)?;
            bail!(
                "{reason}; patch fallback recommended: {}",
                fallback_text(&fallbacks)
            );
        }

        let output =
            match run_patch_command(&self.scope.io, &self.scope.root, patch, strip_level, false)
                .await
            {
                Ok(output) => output,
                Err(error) => {
                    cleanup_new_patch_artifacts(
                        self.scope.files(),
                        &artifacts,
                        &pre_existing_artifacts,
                    )?;
                    let reason = error.to_string();
                    let fallbacks = self.scope.note_patch_failure(&touched_paths, &reason)?;
                    bail!(
                        "{reason}; patch fallback recommended: {}",
                        fallback_text(&fallbacks)
                    );
                }
            };
        if !output.status.success() {
            cleanup_new_patch_artifacts(self.scope.files(), &artifacts, &pre_existing_artifacts)?;
            let reason = format!(
                "patch failed with status {}: {}{}",
                output.status,
                String::from_utf8_lossy(&output.stderr),
                String::from_utf8_lossy(&output.stdout)
            );
            let fallbacks = self.scope.note_patch_failure(&touched_paths, &reason)?;
            bail!(
                "{reason}; patch fallback recommended: {}",
                fallback_text(&fallbacks)
            );
        }
        cleanup_new_patch_artifacts(self.scope.files(), &artifacts, &pre_existing_artifacts)?;
        let mutation_epoch = self.scope.runtime_state_snapshot().mutation_epoch;
        let receipts = touched_paths
            .iter()
            .filter_map(|path| {
                self.scope.files().read_to_string(path).ok().map(|after| {
                    json!({
                        "path": self.scope.relative_display(path),
                        "mutation_receipt": mutation_receipt(
                            before.get(path).and_then(Option::as_deref),
                            &after,
                            mutation_epoch,
                        ),
                    })
                })
            })
            .collect::<Vec<_>>();
        Ok(json!({
            "strip_level": strip_level,
            "status": output.status.code(),
            "stdout": String::from_utf8_lossy(&output.stdout),
            "stderr": String::from_utf8_lossy(&output.stderr),
            "content_changed": true,
            "changes": receipts,
        }))
    }
}

async fn run_patch_command(
    io: &ProjectIo,
    root: &Path,
    patch: &str,
    strip_level: u8,
    dry_run: bool,
) -> Result<std::process::Output> {
    let strip = format!("-p{strip_level}");
    let mut args = vec![strip.as_str(), "-N"];
    if dry_run {
        args.push("--dry-run");
    }
    let mut request = CommandRequest::new("patch", &args).in_directory(root);
    request.stdin = Some(patch.as_bytes().to_vec());
    timeout(
        Duration::from_secs(PATCH_TIMEOUT_SECS),
        io.commands.run(request),
    )
    .await
    .with_context(|| format!("patch timed out after {PATCH_TIMEOUT_SECS}s"))?
    .map_err(|failure| match failure {
        CommandFailure::Spawn(error) => anyhow::Error::new(error).context("spawning patch"),
        CommandFailure::Input(error) => error.into(),
        CommandFailure::Wait(error) => anyhow::Error::new(error).context("running patch"),
    })
}

pub(super) fn validate_patch_paths(scope: &ToolScope, patch: &str) -> Result<()> {
    for path in patch_paths(scope, patch)? {
        scope.check_write(&path)?;
    }
    Ok(())
}

fn patch_paths(scope: &ToolScope, patch: &str) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for relative in patch_path_names(patch) {
        let path = scope.resolve_existing_or_new(relative)?;
        if !paths.iter().any(|existing| existing == &path) {
            paths.push(path);
        }
    }
    Ok(paths)
}

fn patch_artifact_paths(scope: &ToolScope, patch: &str) -> Result<Vec<PathBuf>> {
    let mut artifacts = Vec::new();
    for path in patch_paths(scope, patch)? {
        for suffix in ["orig", "rej"] {
            let artifact = sibling_with_suffix(&path, suffix);
            if !artifacts.iter().any(|existing| existing == &artifact) {
                artifacts.push(artifact);
            }
        }
    }
    Ok(artifacts)
}

fn sibling_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    path.with_file_name(format!("{file_name}.{suffix}"))
}

fn existing_paths(files: &dyn ProjectFiles, paths: &[PathBuf]) -> HashSet<PathBuf> {
    paths
        .iter()
        .filter(|path| files.exists(path))
        .cloned()
        .collect()
}

fn cleanup_new_patch_artifacts(
    files: &dyn ProjectFiles,
    artifacts: &[PathBuf],
    pre_existing_artifacts: &HashSet<PathBuf>,
) -> Result<()> {
    for artifact in artifacts {
        if files.exists(artifact) && !pre_existing_artifacts.contains(artifact) {
            files
                .remove_file(artifact)
                .with_context(|| format!("removing patch artifact {}", artifact.display()))?;
        }
    }
    Ok(())
}

fn fallback_text(fallbacks: &[PatchFallbackSnapshot]) -> String {
    fallbacks
        .iter()
        .map(|fallback| {
            format!(
                "{} attempt {}: {}",
                fallback.path, fallback.attempts, fallback.guidance
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_io::memory::MemoryProject;

    #[test]
    fn patch_cleanup_removes_only_new_artifacts() {
        let temp = MemoryProject::new();
        let new_orig = temp.path().join("workspace/src/main.rs.orig");
        let existing_rej = temp.path().join("workspace/src/main.rs.rej");
        temp.create_dir_all(existing_rej.parent().unwrap()).unwrap();
        temp.write(&new_orig, "temporary backup\n").unwrap();
        temp.write(&existing_rej, "pre-existing reject\n").unwrap();

        let artifacts = vec![new_orig.clone(), existing_rej.clone()];
        let pre_existing_artifacts = HashSet::from([existing_rej.clone()]);
        cleanup_new_patch_artifacts(&temp, &artifacts, &pre_existing_artifacts).unwrap();

        assert!(!temp.exists(&new_orig));
        assert!(temp.exists(&existing_rej));
    }
}
