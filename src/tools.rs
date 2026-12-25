mod edit;
mod patch;
mod patch_text;
mod probe;
mod read;
mod shell;
mod text_edit;
mod workspace_view;

pub use self::edit::{
    ApplyChangeSetTool, EditFileTool, InsertFileLinesTool, ReplaceFileLinesTool,
    UnifiedLineEditTool, WriteFileTool,
};
pub use self::patch::PatchFileTool;
pub use self::probe::{ExecuteProbeTool, SubmitAcceptanceEvidenceTool};
pub use self::read::{ListTreeTool, ReadFileTool};
pub use self::shell::ShellCommandTool;

use self::shell::CapturedOutput;
use self::workspace_view::{
    PathRule, SnapshotFilter, WorkspaceIgnore, collect_snapshot, parse_path_rules,
};
use crate::acceptance_ledger::{
    AcceptanceLedgerSnapshot, AcceptanceLedgerSpec, AcceptanceLedgerState,
};
use crate::contract::{FileAssertion, Probe};
use crate::profile::{DomainProfile, ProfileRef, ToolCapability};
use crate::project_io::{ProjectFiles, ProjectIo};
use crate::run_report::{MAX_SNAPSHOT_FILES, ObservedCommand};
use crate::runtime::{
    MutationSource, RuntimeDecision, RuntimeEvent, RuntimePolicy, RuntimeState,
    SuccessfulValidation, ValidationRepair,
};
use crate::sha256::sha256_hex;
use crate::trace::TraceRecorder;
use anyhow::{Context, Result, bail};
use mojentic::llm::tools::LlmTool;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

const APPROX_CHARS_PER_TOKEN: usize = 4;
const DECLARED_PROBE_EVENT_PREFIX: &str = "HARNESS_PROBE_EVENT\t";
const MAX_DECLARED_PROBE_PHASE_EVENTS: usize = 64;
const MISMATCH_CONTEXT_BEFORE_BYTES: usize = 16;
const MISMATCH_CONTEXT_AFTER_BYTES: usize = 32;
const EXPERIMENTAL_TOOL_SURFACE_ENV: &str = "HARNESS_EXPERIMENTAL_TOOL_SURFACE";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolSurface {
    #[default]
    Control,
    Receipts,
    LineRange,
    LineRangeInsert,
    UnifiedLineEdit,
    ApplyPatch,
    ApplyPatchChoice,
    AtomicChangeSet,
    NaturalShell,
}

impl ToolSurface {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "control" => Some(Self::Control),
            "receipts" => Some(Self::Receipts),
            "line-range" => Some(Self::LineRange),
            "line-range-insert" => Some(Self::LineRangeInsert),
            "unified-line-edit" => Some(Self::UnifiedLineEdit),
            "apply-patch" => Some(Self::ApplyPatch),
            "apply-patch-choice" => Some(Self::ApplyPatchChoice),
            "atomic-change-set" => Some(Self::AtomicChangeSet),
            "natural-shell" => Some(Self::NaturalShell),
            _ => None,
        }
    }

    pub fn from_environment() -> Result<Self> {
        Self::from_variable(|name| std::env::var_os(name))
    }

    /// The surface the experiment variable asks for, given a way to look a
    /// variable up.
    pub(crate) fn from_variable(
        variable: impl Fn(&str) -> Option<std::ffi::OsString>,
    ) -> Result<Self> {
        let Some(value) = variable(EXPERIMENTAL_TOOL_SURFACE_ENV) else {
            return Ok(Self::Control);
        };
        let value = value.to_string_lossy();
        Self::parse(&value).with_context(|| {
            format!(
                "invalid {EXPERIMENTAL_TOOL_SURFACE_ENV}={value:?}; expected control, receipts, \
line-range, line-range-insert, unified-line-edit, apply-patch, apply-patch-choice, atomic-change-set, or natural-shell"
            )
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Control => "control",
            Self::Receipts => "receipts",
            Self::LineRange => "line-range",
            Self::LineRangeInsert => "line-range-insert",
            Self::UnifiedLineEdit => "unified-line-edit",
            Self::ApplyPatch => "apply-patch",
            Self::ApplyPatchChoice => "apply-patch-choice",
            Self::AtomicChangeSet => "atomic-change-set",
            Self::NaturalShell => "natural-shell",
        }
    }

    fn mutation_receipts(self) -> bool {
        !matches!(self, Self::Control | Self::NaturalShell)
    }

    pub fn adapt_system_guidance(self, guidance: String) -> String {
        if self != Self::UnifiedLineEdit {
            return guidance;
        }
        let mut lines = guidance.lines();
        let mut adapted = Vec::new();
        if let Some(identity) = lines.next() {
            adapted.push(identity.to_string());
        }
        adapted.push(
            "Use edit_file as the only way to create or change a file. For additions, choose insert_after or insert_before so the anchor line remains untouched. Choose replace only for existing lines that must be rewritten, and create only for a new path."
                .to_string(),
        );
        adapted.extend(
            lines
                .filter(|line| {
                    !line.contains("write_file")
                        && !line.contains("unified diff")
                        && !line.contains("apply_patch")
                        && !line.contains("patch_file")
                        && !line.contains("replace_file_lines")
                        && !line.contains("insert_file_lines")
                })
                .map(str::to_string),
        );
        adapted.join("\n")
    }
}

#[derive(Debug, Clone)]
pub struct ToolScope {
    root: Arc<PathBuf>,
    trace: Arc<TraceRecorder>,
    runtime: Arc<Mutex<RuntimeState>>,
    measurements: Arc<Mutex<ToolMeasurements>>,
    io: ProjectIo,
    access: Arc<AccessPolicy>,
    profile: ProfileRef,
    probes: Arc<Mutex<BTreeMap<String, Probe>>>,
    acceptance_ledger: Arc<Mutex<AcceptanceLedgerState>>,
    tool_surface: Arc<Mutex<ToolSurface>>,
    /// Model-run shell commands that are not declared probes, in run order.
    observed_commands: Arc<Mutex<Vec<ObservedCommand>>>,
    /// Cancelled when the run is asked to stop; a running command is killed.
    cancellation: CancellationToken,
}

#[derive(Debug, Default)]
struct ToolMeasurements {
    patch_fallbacks_by_file: BTreeMap<String, PatchFallbackState>,
    total_tool_result_chars: usize,
    max_tool_result_chars: usize,
    max_tool_result_kind: Option<String>,
    tool_result_chars_by_kind: BTreeMap<String, usize>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ToolPolicySnapshot {
    pub total_tool_calls: usize,
    pub writes_since_shell_probe: usize,
    pub writes_since_shell_probe_paths: BTreeMap<String, usize>,
    pub validation_required_after_write: bool,
    pub total_write_operations: usize,
    pub total_shell_probes: usize,
    pub validation_repair: Option<ValidationRepairSnapshot>,
    pub validation_repair_read_paths: BTreeMap<String, usize>,
    pub latest_successful_validation_after_write: Option<SuccessfulValidationSnapshot>,
    pub patch_fallbacks: Vec<PatchFallbackSnapshot>,
    pub total_tool_result_chars: usize,
    pub total_tool_result_estimated_tokens: usize,
    pub max_tool_result_chars: usize,
    pub max_tool_result_estimated_tokens: usize,
    pub max_tool_result_kind: Option<String>,
    pub tool_result_chars_by_kind: BTreeMap<String, usize>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ValidationRepairSnapshot {
    pub active: bool,
    pub command: String,
    pub command_family: String,
    pub status: Option<i32>,
    pub failure_text: String,
    pub failure_details: Vec<String>,
    pub repeated_command_family_count: usize,
    pub repeated_failure_summary_count: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SuccessfulValidationSnapshot {
    pub command: String,
    pub command_family: String,
    pub status: Option<i32>,
    pub total_shell_probes: usize,
    pub total_write_operations: usize,
}

impl From<&SuccessfulValidation> for SuccessfulValidationSnapshot {
    fn from(state: &SuccessfulValidation) -> Self {
        Self {
            command: state.command.clone(),
            command_family: state.command_family.clone(),
            status: state.status,
            total_shell_probes: state.probe_epoch,
            total_write_operations: state.total_write_operations,
        }
    }
}

impl From<&ValidationRepair> for ValidationRepairSnapshot {
    fn from(state: &ValidationRepair) -> Self {
        Self {
            active: true,
            command: state.command.clone(),
            command_family: state.command_family.clone(),
            status: state.status,
            failure_text: state.failure_text.clone(),
            failure_details: state.failure_details.clone(),
            repeated_command_family_count: state.repeated_command_family_count,
            repeated_failure_summary_count: state.repeated_failure_summary_count,
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PatchFallbackSnapshot {
    pub path: String,
    pub attempts: usize,
    pub reason: String,
    pub guidance: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PatchFallbackState {
    attempts: usize,
    reason: String,
    guidance: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct ToolPayloadMeasurement {
    kind: String,
    result_chars: usize,
    result_estimated_tokens: usize,
    total_tool_result_chars: usize,
    total_tool_result_estimated_tokens: usize,
    max_tool_result_chars: usize,
    max_tool_result_estimated_tokens: usize,
    max_tool_result_kind: Option<String>,
}

/// A file's length, modification time and (up to 2 MB) content hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileFingerprint {
    len: u64,
    modified_nanos: Option<u128>,
    content_hash: Option<u64>,
}

#[derive(Debug, Default)]
struct AccessPolicy {
    read_allow: Vec<PathRule>,
    write_allow: Vec<PathRule>,
}

impl ToolScope {
    pub fn new(root: PathBuf, trace: Arc<TraceRecorder>) -> Result<Self> {
        Self::new_with_policy(
            ProjectIo::real(),
            root,
            trace,
            AccessPolicy::default(),
            crate::profile::default_profile().profile_ref(),
        )
    }

    pub fn new_restricted(
        root: PathBuf,
        trace: Arc<TraceRecorder>,
        read_allow: Vec<String>,
        write_allow: Vec<String>,
    ) -> Result<Self> {
        Self::new_with_policy(
            ProjectIo::real(),
            root,
            trace,
            AccessPolicy {
                read_allow: parse_path_rules(read_allow)?,
                write_allow: parse_path_rules(write_allow)?,
            },
            crate::profile::default_profile().profile_ref(),
        )
    }

    pub fn new_profiled(
        root: PathBuf,
        trace: Arc<TraceRecorder>,
        profile: ProfileRef,
        read_allow: Vec<String>,
        write_allow: Vec<String>,
    ) -> Result<Self> {
        Self::new_profiled_in(
            ProjectIo::real(),
            root,
            trace,
            profile,
            read_allow,
            write_allow,
        )
    }

    /// [`Self::new_profiled`] on the given files and commands.
    pub(crate) fn new_profiled_in(
        io: ProjectIo,
        root: PathBuf,
        trace: Arc<TraceRecorder>,
        profile: ProfileRef,
        read_allow: Vec<String>,
        write_allow: Vec<String>,
    ) -> Result<Self> {
        crate::profile::profile_by_ref(&profile)?;
        Self::new_with_policy(
            io,
            root,
            trace,
            AccessPolicy {
                read_allow: parse_path_rules(read_allow)?,
                write_allow: parse_path_rules(write_allow)?,
            },
            profile,
        )
    }

    fn new_with_policy(
        io: ProjectIo,
        root: PathBuf,
        trace: Arc<TraceRecorder>,
        access: AccessPolicy,
        profile: ProfileRef,
    ) -> Result<Self> {
        let root = io
            .files
            .canonicalize(&root)
            .with_context(|| format!("canonicalizing tool root {}", root.display()))?;
        Ok(Self {
            root: Arc::new(root),
            io,
            trace,
            runtime: Arc::new(Mutex::new(RuntimeState::default())),
            measurements: Arc::new(Mutex::new(ToolMeasurements::default())),
            access: Arc::new(access),
            profile,
            probes: Arc::new(Mutex::new(BTreeMap::new())),
            acceptance_ledger: Arc::new(Mutex::new(AcceptanceLedgerState::default())),
            tool_surface: Arc::new(Mutex::new(ToolSurface::Control)),
            observed_commands: Arc::new(Mutex::new(Vec::new())),
            cancellation: CancellationToken::new(),
        })
    }

    /// Share the run's cancellation with the tools, so a project command
    /// that is still running when the run is cancelled is killed.
    pub fn with_cancellation(mut self, cancellation: CancellationToken) -> Self {
        self.cancellation = cancellation;
        self
    }

    pub fn configure_tool_surface(&self, surface: ToolSurface) {
        *self
            .tool_surface
            .lock()
            .expect("tool surface mutex poisoned") = surface;
    }

    pub fn tool_surface(&self) -> ToolSurface {
        *self
            .tool_surface
            .lock()
            .expect("tool surface mutex poisoned")
    }

    fn files(&self) -> &dyn ProjectFiles {
        self.io.files.as_ref()
    }

    fn profile(&self) -> &'static dyn DomainProfile {
        crate::profile::profile_by_ref(&self.profile).expect("validated domain profile")
    }

    fn resolve_existing_or_new(&self, input: &str) -> Result<PathBuf> {
        let path = Path::new(input);
        if path.as_os_str().is_empty() {
            bail!("path must not be empty");
        }
        let relative = if path.is_absolute() {
            path.strip_prefix(&*self.root).with_context(|| {
                format!(
                    "absolute path is outside the tool scope: {}",
                    path.display()
                )
            })?
        } else {
            path
        };
        for component in relative.components() {
            match component {
                Component::Normal(_) | Component::CurDir => {}
                _ => bail!("path escapes the tool scope: {input}"),
            }
        }
        Ok(self.root.join(relative))
    }

    fn resolve_scoped_path_input(&self, input: &str) -> Result<PathBuf> {
        let trimmed = input.trim();
        if trimmed.is_empty() || trimmed == "." || trimmed == "/" {
            return Ok((*self.root).clone());
        }
        let path = Path::new(trimmed);
        if path.is_absolute() {
            let canonical = self
                .files()
                .canonicalize(path)
                .with_context(|| format!("canonicalizing scoped path {}", path.display()))?;
            if !canonical.starts_with(&*self.root) {
                bail!("path escapes the tool scope: {}", canonical.display());
            }
            return Ok(canonical);
        }
        self.resolve_existing_or_new(trimmed)
    }

    fn check_read(&self, path: &Path) -> Result<()> {
        self.check_not_ignored("read", path, self.files().is_dir(path))?;
        self.check_access("read", path, &self.access.read_allow)
    }

    fn check_write(&self, path: &Path) -> Result<()> {
        self.check_not_ignored("write", path, self.files().is_dir(path))?;
        self.check_access("write", path, &self.access.write_allow)
    }

    fn check_not_ignored(&self, operation: &str, path: &Path, is_dir: bool) -> Result<()> {
        if self.relative_path(path)? == Path::new(".gitignore") {
            return Ok(());
        }
        if !self.workspace_ignore()?.is_ignored(self, path, is_dir)? {
            return Ok(());
        }
        let relative = self.relative_path(path)?;
        let payload = json!({
            "operation": operation,
            "path": relative.display().to_string(),
            "reason": "path is ignored by workspace visibility policy",
        });
        let _ = self.trace.value_event("tool.access.denied", payload);
        bail!(
            "{operation} denied because path is ignored by workspace visibility policy: {}",
            relative.display()
        )
    }

    fn workspace_ignore(&self) -> Result<WorkspaceIgnore> {
        WorkspaceIgnore::load(self.files(), &self.root)
    }

    fn check_access(&self, operation: &str, path: &Path, rules: &[PathRule]) -> Result<()> {
        if rules.is_empty() {
            return Ok(());
        }
        let relative = self.relative_path(path)?;
        if rules.iter().any(|rule| rule.matches(&relative)) {
            return Ok(());
        }
        let payload = json!({
            "operation": operation,
            "path": relative.display().to_string(),
            "reason": "path is outside the active packet scope",
        });
        let _ = self.trace.value_event("tool.access.denied", payload);
        bail!("{operation} denied by packet scope: {}", relative.display())
    }

    fn is_read_visible(&self, path: &Path) -> bool {
        if self
            .workspace_ignore()
            .and_then(|policy| policy.is_ignored(self, path, self.files().is_dir(path)))
            .unwrap_or(true)
        {
            return false;
        }
        self.is_read_allowed_by_scope(path)
    }

    fn is_read_allowed_by_scope(&self, path: &Path) -> bool {
        if self.access.read_allow.is_empty() {
            return true;
        }
        let Ok(relative) = self.relative_path(path) else {
            return false;
        };
        if relative == Path::new(".") {
            return true;
        }
        self.access
            .read_allow
            .iter()
            .any(|rule| rule.matches(&relative) || rule.is_descendant_of(&relative))
    }

    fn relative_path(&self, path: &Path) -> Result<PathBuf> {
        let relative = path
            .strip_prefix(&*self.root)
            .with_context(|| format!("path escapes the tool scope: {}", path.display()))?;
        Ok(if relative.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            relative.to_path_buf()
        })
    }

    fn resolve_existing_dir(&self, relative: Option<&str>) -> Result<PathBuf> {
        let dir = match relative {
            Some(value) if !value.trim().is_empty() => self.resolve_scoped_path_input(value)?,
            _ => (*self.root).clone(),
        };
        let canonical = self
            .files()
            .canonicalize(&dir)
            .with_context(|| format!("canonicalizing directory {}", dir.display()))?;
        if !canonical.starts_with(&*self.root) {
            bail!("directory escapes the tool scope: {}", canonical.display());
        }
        if !self.files().is_dir(&canonical) {
            bail!("not a directory: {}", canonical.display());
        }
        Ok(canonical)
    }

    fn resolve_shell_cwd(&self, relative: Option<&str>) -> Result<PathBuf> {
        if relative.is_some_and(|value| !value.trim().is_empty()) {
            return self.resolve_existing_dir(relative);
        }
        if let Some(dir) = self.default_shell_cwd() {
            return Ok(dir);
        }
        self.resolve_existing_dir(None)
    }

    fn default_shell_cwd(&self) -> Option<PathBuf> {
        self.access
            .write_allow
            .iter()
            .filter(|rule| rule.recursive)
            .map(|rule| self.root.join(&rule.path))
            .find(|path| self.files().is_dir(path))
    }

    fn relative_display(&self, path: &Path) -> String {
        path.strip_prefix(&*self.root)
            .unwrap_or(path)
            .display()
            .to_string()
    }

    fn note_write_intent(&self, paths: &[PathBuf]) -> Result<()> {
        let relative_paths = paths
            .iter()
            .map(|path| self.relative_display(path))
            .collect::<Vec<_>>();
        let source_paths = relative_paths
            .iter()
            .filter(|path| self.profile().path_requires_validation_after_write(path))
            .cloned()
            .collect::<Vec<_>>();
        let event = RuntimeEvent::ToolMutation {
            paths: relative_paths.clone(),
            evidence_invalidating_paths: source_paths.clone(),
            source: MutationSource::Write,
        };
        let mut runtime = self.runtime.lock().expect("runtime state mutex poisoned");
        let first_source_mutation =
            !source_paths.is_empty() && !runtime.emitted_first_source_mutation;
        let first_post_validation_repair_action = !source_paths.is_empty()
            && runtime.validation_repair.is_some()
            && !runtime.emitted_first_post_repair_action;
        let active_repair = runtime
            .validation_repair
            .as_ref()
            .map(ValidationRepairSnapshot::from);
        if let RuntimeDecision::RejectMutation { reason } = RuntimePolicy.decide(&runtime, &event) {
            bail!(reason);
        }
        runtime.reduce(&event);
        let total_write_operations = runtime.total_write_operations;
        drop(runtime);
        if first_source_mutation {
            self.trace.event(
                "agent.stage.first_source_mutation",
                json!({
                    "action": "write_intent",
                    "paths": source_paths,
                    "total_write_operations": total_write_operations,
                }),
            )?;
        }
        if first_post_validation_repair_action {
            self.trace.event(
                "agent.stage.first_post_validation_repair_action",
                json!({
                    "action": "write_intent",
                    "paths": source_paths,
                    "total_write_operations": total_write_operations,
                    "active_repair": active_repair,
                }),
            )?;
        }
        Ok(())
    }

    fn note_sensed_shell_mutation(&self, paths: &[String]) {
        if paths.is_empty() {
            return;
        }
        let source_paths = paths
            .iter()
            .filter(|path| self.profile().path_requires_validation_after_write(path))
            .cloned()
            .collect::<Vec<_>>();
        let event = RuntimeEvent::ToolMutation {
            paths: paths.to_vec(),
            evidence_invalidating_paths: source_paths.clone(),
            source: MutationSource::Shell,
        };
        let mut runtime = self.runtime.lock().expect("runtime state mutex poisoned");
        let first_source_mutation =
            !source_paths.is_empty() && !runtime.emitted_first_source_mutation;
        let first_post_validation_repair_action = !source_paths.is_empty()
            && runtime.validation_repair.is_some()
            && !runtime.emitted_first_post_repair_action;
        let active_repair = runtime
            .validation_repair
            .as_ref()
            .map(ValidationRepairSnapshot::from);
        runtime.reduce(&event);
        let total_write_operations = runtime.total_write_operations;
        drop(runtime);
        if first_source_mutation {
            let _ = self.trace.event(
                "agent.stage.first_source_mutation",
                json!({
                    "action": "shell_mutation",
                    "paths": source_paths,
                    "total_write_operations": total_write_operations,
                }),
            );
        }
        if first_post_validation_repair_action {
            let _ = self.trace.event(
                "agent.stage.first_post_validation_repair_action",
                json!({
                    "action": "shell_mutation",
                    "paths": source_paths,
                    "total_write_operations": total_write_operations,
                    "active_repair": active_repair,
                }),
            );
        }
    }

    fn shell_mutation_snapshot(&self) -> Result<BTreeMap<String, FileFingerprint>> {
        let ignore = self.workspace_ignore()?;
        let mut snapshot = BTreeMap::new();
        let filter = SnapshotFilter {
            include: &|relative| {
                self.profile()
                    .path_requires_validation_after_write(relative)
            },
            excluded: &[],
            max_files: None,
        };
        collect_snapshot(self, &self.root, &ignore, &filter, &mut snapshot)?;
        Ok(snapshot)
    }

    /// Every visible project file, under the same visibility rules and
    /// fingerprints as shell-mutation sensing. Paths under `excluded`
    /// (absolute; the harness's own files) are skipped. A project with more
    /// than `MAX_SNAPSHOT_FILES` files is an error naming that limit.
    pub(crate) fn workspace_snapshot(
        &self,
        excluded: &[PathBuf],
    ) -> Result<BTreeMap<String, FileFingerprint>> {
        let ignore = self.workspace_ignore()?;
        let mut snapshot = BTreeMap::new();
        let filter = SnapshotFilter {
            include: &|_| true,
            excluded,
            max_files: Some(MAX_SNAPSHOT_FILES),
        };
        collect_snapshot(self, &self.root, &ignore, &filter, &mut snapshot)?;
        Ok(snapshot)
    }

    /// Model-run shell commands that were not declared probes, in run order.
    pub fn observed_commands(&self) -> Vec<ObservedCommand> {
        self.observed_commands
            .lock()
            .expect("observed commands mutex poisoned")
            .clone()
    }

    fn note_observed_command(&self, command: &str, exit_code: Option<i32>) {
        self.observed_commands
            .lock()
            .expect("observed commands mutex poisoned")
            .push(ObservedCommand {
                command: command.to_owned(),
                exit_code,
            });
    }

    fn note_read_target(&self, path: &Path) {
        let relative = self.relative_display(path);
        self.runtime
            .lock()
            .expect("runtime state mutex poisoned")
            .reduce(&RuntimeEvent::ToolRead { path: relative });
    }

    #[cfg(test)]
    fn note_validation_probe(&self) {
        self.runtime
            .lock()
            .expect("runtime state mutex poisoned")
            .reduce(&RuntimeEvent::ValidationProbe {
                probe_id: None,
                command: "validation probe".to_string(),
                command_family: "validation".to_string(),
                status: Some(0),
                success: true,
                clears_pending_mutations: true,
                caused_mutation: false,
                failure_text: String::new(),
                failure_details: Vec::new(),
            });
    }

    fn note_validation_probe_result(
        &self,
        probe_id: Option<&str>,
        command: &str,
        output: &std::process::Output,
        stdout: &CapturedOutput,
        stderr: &CapturedOutput,
    ) -> Result<Option<ValidationRepairSnapshot>> {
        let reported_command = probe_id
            .map(|probe_id| format!("probe:{probe_id}"))
            .unwrap_or_else(|| command.to_string());
        let command_family = probe_id
            .map(|_| "declared_command_probe".to_string())
            .unwrap_or_else(|| self.profile().command_family(command));
        let failure_text = failure_summary(&stderr.content, &stdout.content);
        let failure_details = self
            .profile()
            .failure_details(&stderr.content, &stdout.content);
        let success = output.status.success();
        let mut runtime = self.runtime.lock().expect("runtime state mutex poisoned");
        let pending_paths_before_probe = runtime.writes_since_probe_paths.clone();
        let had_pending_source_writes = runtime
            .writes_since_probe_paths
            .keys()
            .any(|path| self.profile().path_requires_validation_after_write(path));
        let cleared_pending_source_writes = had_pending_source_writes && success;
        let first_validation_probe = !runtime.emitted_first_validation_probe;
        let first_post_validation_repair_action =
            runtime.validation_repair.is_some() && !runtime.emitted_first_post_repair_action;
        let active_repair = if first_post_validation_repair_action {
            runtime
                .validation_repair
                .as_ref()
                .map(ValidationRepairSnapshot::from)
        } else {
            None
        };
        let previous_repair = runtime.validation_repair.is_some();
        let event = RuntimeEvent::ValidationProbe {
            probe_id: probe_id.map(str::to_string),
            command: reported_command.clone(),
            command_family: command_family.clone(),
            status: output.status.code(),
            success,
            clears_pending_mutations: cleared_pending_source_writes,
            caused_mutation: false,
            failure_text,
            failure_details,
        };
        runtime.reduce(&event);
        let total_shell_probes = runtime.total_validation_probes;
        let total_write_operations = runtime.total_write_operations;
        let repair = runtime
            .validation_repair
            .as_ref()
            .map(ValidationRepairSnapshot::from);
        drop(runtime);

        if first_validation_probe {
            self.trace.event(
                "agent.stage.first_validation_probe",
                json!({
                    "probe_id": probe_id,
                    "command": &reported_command,
                    "command_family": &command_family,
                    "status": output.status.code(),
                    "success": success,
                    "total_shell_probes": total_shell_probes,
                }),
            )?;
        }
        self.trace.event(
            "agent.validation_probe.observed",
            json!({
                "probe_id": probe_id,
                "command": &reported_command,
                "command_family": &command_family,
                "status": output.status.code(),
                "success": success,
                "had_pending_source_writes": had_pending_source_writes,
                "cleared_pending_source_writes": cleared_pending_source_writes,
                "pending_paths_before_probe": pending_paths_before_probe,
                "total_shell_probes": total_shell_probes,
                "total_write_operations": total_write_operations,
            }),
        )?;
        if first_post_validation_repair_action {
            self.trace.event(
                "agent.stage.first_post_validation_repair_action",
                json!({
                    "probe_id": probe_id,
                    "action": "validation_probe",
                    "command": &reported_command,
                    "command_family": &command_family,
                    "status": output.status.code(),
                    "success": success,
                    "total_shell_probes": total_shell_probes,
                    "active_repair": active_repair,
                }),
            )?;
        }

        if success {
            if previous_repair {
                self.trace.event(
                    "agent.validation.repair_resolved",
                    json!({
                        "command": &reported_command,
                        "command_family": command_family,
                    }),
                )?;
            }
            return Ok(None);
        }
        let snapshot = repair.expect("failed validation activates repair state");
        self.trace
            .event("agent.validation.repair_required", &snapshot)?;
        Ok(Some(snapshot))
    }

    fn declared_command_probe_id(&self, command: &str) -> Option<String> {
        let command = command.trim();
        self.probes
            .lock()
            .expect("probe map mutex poisoned")
            .values()
            .find(|probe| !probe.command.is_empty() && probe.command.trim() == command)
            .map(|probe| probe.id.clone())
    }

    fn note_declared_probe_phases(
        &self,
        command: &str,
        stdout: &CapturedOutput,
        stderr: &CapturedOutput,
    ) -> Result<()> {
        let Some(probe_id) = self.declared_command_probe_id(command) else {
            return Ok(());
        };
        let command_family = self.profile().command_family(command);
        let mut observed = 0usize;
        for (stream, content) in [("stdout", &stdout.content), ("stderr", &stderr.content)] {
            for line in content.lines() {
                let Some(marker) = line.strip_prefix(DECLARED_PROBE_EVENT_PREFIX) else {
                    continue;
                };
                if observed >= MAX_DECLARED_PROBE_PHASE_EVENTS {
                    self.trace.event(
                        crate::runtime_events::AGENT_VALIDATION_PROBE_PHASE_INVALID,
                        json!({
                            "probe_id": probe_id,
                            "command_family": command_family,
                            "stream": stream,
                            "reason": "phase event limit exceeded",
                            "marker_preview": marker.chars().take(200).collect::<String>(),
                        }),
                    )?;
                    return Ok(());
                }
                observed += 1;
                match serde_json::from_str::<Value>(marker) {
                    Ok(evidence)
                        if evidence.is_object()
                            && evidence["phase"]
                                .as_str()
                                .is_some_and(|phase| !phase.trim().is_empty()) =>
                    {
                        self.trace.event(
                            crate::runtime_events::AGENT_VALIDATION_PROBE_PHASE_OBSERVED,
                            json!({
                                "probe_id": probe_id,
                                "command_family": command_family,
                                "stream": stream,
                                "phase": evidence["phase"],
                                "evidence": evidence,
                            }),
                        )?;
                    }
                    Ok(_) => self.trace.event(
                        crate::runtime_events::AGENT_VALIDATION_PROBE_PHASE_INVALID,
                        json!({
                            "probe_id": probe_id,
                            "command_family": command_family,
                            "stream": stream,
                            "reason": "marker must be an object with a non-empty phase string",
                            "marker_preview": marker.chars().take(200).collect::<String>(),
                        }),
                    )?,
                    Err(error) => self.trace.event(
                        crate::runtime_events::AGENT_VALIDATION_PROBE_PHASE_INVALID,
                        json!({
                            "probe_id": probe_id,
                            "command_family": command_family,
                            "stream": stream,
                            "reason": error.to_string(),
                            "marker_preview": marker.chars().take(200).collect::<String>(),
                        }),
                    )?,
                }
            }
        }
        Ok(())
    }

    fn note_tool_call(&self) {
        self.runtime
            .lock()
            .expect("runtime state mutex poisoned")
            .reduce(&RuntimeEvent::ModelToolCall {
                name: "tool".to_string(),
            });
    }

    fn trace_tool_event(&self, kind: &str, payload: Value) {
        let result_chars = serde_json::to_string(&payload)
            .map(|content| content.len())
            .unwrap_or_default();
        let snapshot = {
            let mut measurements = self
                .measurements
                .lock()
                .expect("tool measurements mutex poisoned");
            measurements.total_tool_result_chars += result_chars;
            if result_chars > measurements.max_tool_result_chars {
                measurements.max_tool_result_chars = result_chars;
                measurements.max_tool_result_kind = Some(kind.to_string());
            }
            *measurements
                .tool_result_chars_by_kind
                .entry(kind.to_string())
                .or_insert(0) += result_chars;
            ToolPayloadMeasurement {
                kind: kind.to_string(),
                result_chars,
                result_estimated_tokens: estimate_tokens(result_chars),
                total_tool_result_chars: measurements.total_tool_result_chars,
                total_tool_result_estimated_tokens: estimate_tokens(
                    measurements.total_tool_result_chars,
                ),
                max_tool_result_chars: measurements.max_tool_result_chars,
                max_tool_result_estimated_tokens: estimate_tokens(
                    measurements.max_tool_result_chars,
                ),
                max_tool_result_kind: measurements.max_tool_result_kind.clone(),
            }
        };
        let _ = self.trace.event("tool.payload.measured", &snapshot);
        let _ = self.trace.value_event(kind, payload);
    }

    pub fn policy_snapshot(&self) -> ToolPolicySnapshot {
        let runtime = self.runtime.lock().expect("runtime state mutex poisoned");
        let measurements = self
            .measurements
            .lock()
            .expect("tool measurements mutex poisoned");
        ToolPolicySnapshot {
            total_tool_calls: runtime.total_tool_calls,
            writes_since_shell_probe: runtime.writes_since_probe,
            writes_since_shell_probe_paths: runtime.writes_since_probe_paths.clone(),
            validation_required_after_write: runtime.validation_required(),
            total_write_operations: runtime.total_write_operations,
            total_shell_probes: runtime.total_validation_probes,
            validation_repair: runtime
                .validation_repair
                .as_ref()
                .map(ValidationRepairSnapshot::from),
            validation_repair_read_paths: runtime.validation_repair_read_paths.clone(),
            latest_successful_validation_after_write: runtime
                .latest_successful_validation
                .as_ref()
                .map(SuccessfulValidationSnapshot::from),
            patch_fallbacks: measurements
                .patch_fallbacks_by_file
                .iter()
                .map(|(path, state)| PatchFallbackSnapshot {
                    path: path.clone(),
                    attempts: state.attempts,
                    reason: state.reason.clone(),
                    guidance: state.guidance.clone(),
                })
                .collect(),
            total_tool_result_chars: measurements.total_tool_result_chars,
            total_tool_result_estimated_tokens: estimate_tokens(
                measurements.total_tool_result_chars,
            ),
            max_tool_result_chars: measurements.max_tool_result_chars,
            max_tool_result_estimated_tokens: estimate_tokens(measurements.max_tool_result_chars),
            max_tool_result_kind: measurements.max_tool_result_kind.clone(),
            tool_result_chars_by_kind: measurements.tool_result_chars_by_kind.clone(),
        }
    }

    /// Feed an orchestration observation through the same pure state/policy
    /// core used by tool effects. The decision is computed before the event is
    /// reduced, preserving policy precedence at the adapter boundary.
    pub fn observe_runtime(&self, event: RuntimeEvent) -> RuntimeDecision {
        let mut runtime = self.runtime.lock().expect("runtime state mutex poisoned");
        let decision = RuntimePolicy.decide(&runtime, &event);
        runtime.reduce(&event);
        decision
    }

    pub fn runtime_state_snapshot(&self) -> RuntimeState {
        self.runtime
            .lock()
            .expect("runtime state mutex poisoned")
            .clone()
    }

    pub fn configure_requested_probes(&self, probe_ids: Vec<String>) {
        let mut runtime = self.runtime.lock().expect("runtime state mutex poisoned");
        assert_eq!(
            runtime.total_tool_calls, 0,
            "requested probes must be configured before effects begin"
        );
        *runtime = RuntimeState::new(probe_ids);
    }

    pub fn configure_probes(&self, probes: Vec<Probe>) -> Result<()> {
        let mut by_id = BTreeMap::new();
        let mut ids = Vec::with_capacity(probes.len());
        for probe in probes {
            if let Some(FileAssertion::FileTextEquals { path, .. }) = &probe.assertion {
                let target = self.resolve_existing_or_new(path)?;
                self.check_read(&target)?;
                self.check_write(&target)?;
                self.reject_symlink_escape_before_effect(&target)?;
            }
            ids.push(probe.id.clone());
            if by_id.insert(probe.id.clone(), probe).is_some() {
                bail!("duplicate probe id during tool configuration");
            }
        }
        let validation_enforced = !ids.is_empty();
        let mut runtime = self.runtime.lock().expect("runtime state mutex poisoned");
        assert_eq!(
            runtime.total_tool_calls, 0,
            "requested probes must be configured before effects begin"
        );
        *runtime = RuntimeState::new_with_validation_authority(ids, validation_enforced);
        drop(runtime);
        *self.probes.lock().expect("probe map mutex poisoned") = by_id;
        Ok(())
    }

    fn has_configured_probes(&self) -> bool {
        !self
            .probes
            .lock()
            .expect("probe map mutex poisoned")
            .is_empty()
    }

    pub fn configure_acceptance_ledger(&self, spec: AcceptanceLedgerSpec) -> Result<()> {
        let runtime = self.runtime.lock().expect("runtime state mutex poisoned");
        assert_eq!(
            runtime.total_tool_calls, 0,
            "acceptance ledger must be configured before effects begin"
        );
        drop(runtime);
        self.acceptance_ledger
            .lock()
            .expect("acceptance ledger mutex poisoned")
            .configure(spec)
    }

    fn has_configured_acceptance_ledger(&self) -> bool {
        self.acceptance_ledger
            .lock()
            .expect("acceptance ledger mutex poisoned")
            .is_configured()
    }

    pub fn acceptance_ledger_snapshot(&self) -> AcceptanceLedgerSnapshot {
        let mutation_epoch = self
            .runtime
            .lock()
            .expect("runtime state mutex poisoned")
            .mutation_epoch;
        self.acceptance_ledger
            .lock()
            .expect("acceptance ledger mutex poisoned")
            .snapshot(mutation_epoch)
    }

    fn submit_acceptance_evidence(
        &self,
        acceptance_ids: &[String],
        evidence: &str,
    ) -> Result<AcceptanceLedgerSnapshot> {
        let mutation_epoch = self
            .runtime
            .lock()
            .expect("runtime state mutex poisoned")
            .mutation_epoch;
        self.acceptance_ledger
            .lock()
            .expect("acceptance ledger mutex poisoned")
            .record(acceptance_ids, evidence, mutation_epoch)
    }

    fn reject_symlink_escape_before_effect(&self, target: &Path) -> Result<()> {
        let existing = if self.files().exists(target) {
            target
        } else {
            target.parent().context("assertion path has no parent")?
        };
        let canonical = self
            .files()
            .canonicalize(existing)
            .with_context(|| format!("canonicalizing assertion path {}", existing.display()))?;
        if !canonical.starts_with(&*self.root) {
            bail!("assertion path escapes the tool scope through a symlink");
        }
        Ok(())
    }

    async fn execute_probe(&self, probe_id: &str) -> Result<Value> {
        let probe = self
            .probes
            .lock()
            .expect("probe map mutex poisoned")
            .get(probe_id)
            .cloned()
            .with_context(|| format!("unknown declared probe id {probe_id:?}"))?;
        if !probe.command.is_empty() {
            let command_sha256 = sha256_hex(probe.command.as_bytes());
            let mut result = ShellCommandTool {
                scope: self.clone(),
            }
            .shell_declared_probe(probe_id, &probe.command)
            .await?;
            result["probe_id"] = json!(probe_id);
            result["command"] = json!(format!("probe:{probe_id}"));
            result["command_family"] = json!("declared_command_probe");
            result["registered_command_sha256"] = json!(command_sha256);
            if let Some(repair) = result
                .get_mut("repair_required")
                .and_then(Value::as_object_mut)
            {
                repair.insert("command".to_string(), json!(format!("probe:{probe_id}")));
                repair.insert(
                    "command_family".to_string(),
                    json!("declared_command_probe"),
                );
            }
            return Ok(result);
        }
        let Some(FileAssertion::FileTextEquals { path, expected }) = probe.assertion else {
            bail!("probe {probe_id:?} has no executable effect");
        };
        let unresolved = self.resolve_existing_or_new(&path)?;
        let result =
            async {
                let canonical = self
                    .files()
                    .canonicalize(&unresolved)
                    .with_context(|| format!("resolving asserted file {path:?}"))?;
                if !canonical.starts_with(&*self.root) {
                    bail!("asserted file escapes the tool scope through a symlink");
                }
                self.check_read(&canonical)?;
                let bytes = self
                    .io
                    .read(&canonical)
                    .await
                    .with_context(|| format!("reading asserted file {path:?}"))?;
                let actual = String::from_utf8(bytes)
                    .with_context(|| format!("asserted file {path:?} is not valid UTF-8"))?;
                Ok::<Option<String>, anyhow::Error>((actual != expected).then(|| {
                    exact_text_mismatch_detail(&path, expected.as_bytes(), actual.as_bytes())
                }))
            }
            .await;
        let (success, failure_details) = match result {
            Ok(None) => (true, Vec::new()),
            Ok(Some(detail)) => (false, vec![detail]),
            Err(error) => (false, vec![error.to_string()]),
        };
        self.note_assertion_result(probe_id, &path, success, &failure_details)?;
        Ok(json!({
            "validation_probe": true,
            "probe_id": probe_id,
            "command": format!("probe:{probe_id}"),
            "command_family": "file_text_equals",
            "assertion_kind": "file_text_equals",
            "path": path,
            "status": if success { 0 } else { 1 },
            "success": success,
            "validation_probe_clears_pending_source_writes": success,
            "shell_mutation_requires_validation": false,
            "failure_details": failure_details,
        }))
    }

    fn note_assertion_result(
        &self,
        probe_id: &str,
        path: &str,
        success: bool,
        failure_details: &[String],
    ) -> Result<()> {
        let command = format!("probe:{probe_id}");
        let mut runtime = self.runtime.lock().expect("runtime state mutex poisoned");
        let first = !runtime.emitted_first_validation_probe;
        let pending_paths = runtime.writes_since_probe_paths.clone();
        let had_pending = !runtime.pending_evidence_paths.is_empty();
        let event = RuntimeEvent::ValidationProbe {
            probe_id: Some(probe_id.to_string()),
            command: command.clone(),
            command_family: "file_text_equals".to_string(),
            status: Some(if success { 0 } else { 1 }),
            success,
            clears_pending_mutations: success,
            caused_mutation: false,
            failure_text: failure_details.join("\n"),
            failure_details: failure_details.to_vec(),
        };
        runtime.reduce(&event);
        let total_probes = runtime.total_validation_probes;
        let total_writes = runtime.total_write_operations;
        drop(runtime);
        let payload = json!({
            "probe_id": probe_id,
            "command": command,
            "command_family": "file_text_equals",
            "assertion_kind": "file_text_equals",
            "path": path,
            "status": if success { 0 } else { 1 },
            "success": success,
            "failure_details": failure_details,
            "had_pending_source_writes": had_pending,
            "cleared_pending_source_writes": success && had_pending,
            "pending_paths_before_probe": pending_paths,
            "total_shell_probes": total_probes,
            "total_write_operations": total_writes,
        });
        if first {
            self.trace
                .event("agent.stage.first_validation_probe", &payload)?;
        }
        self.trace
            .event("agent.validation_probe.observed", &payload)?;
        Ok(())
    }

    fn note_patch_fallback_choice(
        &self,
        paths: &[PathBuf],
        choice: &str,
        patch_bytes: Option<usize>,
    ) -> Result<()> {
        let active = self.patch_fallbacks_for(paths)?;
        if active.is_empty() {
            return Ok(());
        }
        self.trace.event(
            "tool.patch_file.fallback_choice",
            json!({
                "choice": choice,
                "patch_bytes": patch_bytes,
                "fallbacks": active,
            }),
        )
    }

    fn note_patch_failure(
        &self,
        paths: &[PathBuf],
        reason: &str,
    ) -> Result<Vec<PatchFallbackSnapshot>> {
        let relative_paths = paths
            .iter()
            .map(|path| self.relative_display(path))
            .collect::<Vec<_>>();
        let mut policy = self
            .measurements
            .lock()
            .expect("tool measurements mutex poisoned");
        for path in &relative_paths {
            let fallback =
                policy
                    .patch_fallbacks_by_file
                    .entry(path.clone())
                    .or_insert_with(|| PatchFallbackState {
                        attempts: 0,
                        reason: String::new(),
                        guidance: "Retry with a smaller unified diff. write_file replaces the entire file; use it on existing source only after reading the complete current file and preserving unrelated content.".to_string(),
                    });
            fallback.attempts += 1;
            fallback.reason = reason.to_string();
        }
        let snapshots = policy
            .patch_fallbacks_by_file
            .iter()
            .filter(|(path, _)| relative_paths.contains(path))
            .map(|(path, state)| PatchFallbackSnapshot {
                path: path.clone(),
                attempts: state.attempts,
                reason: state.reason.clone(),
                guidance: state.guidance.clone(),
            })
            .collect::<Vec<_>>();
        drop(policy);
        self.trace.event(
            "tool.patch_file.fallback_recommended",
            json!({
                "paths": relative_paths,
                "reason": reason,
                "fallbacks": snapshots,
            }),
        )?;
        Ok(snapshots)
    }

    fn patch_fallbacks_for(&self, paths: &[PathBuf]) -> Result<Vec<PatchFallbackSnapshot>> {
        let relative_paths = paths
            .iter()
            .map(|path| self.relative_display(path))
            .collect::<Vec<_>>();
        let policy = self
            .measurements
            .lock()
            .expect("tool measurements mutex poisoned");
        Ok(policy
            .patch_fallbacks_by_file
            .iter()
            .filter(|(path, _)| relative_paths.contains(path))
            .map(|(path, state)| PatchFallbackSnapshot {
                path: path.clone(),
                attempts: state.attempts,
                reason: state.reason.clone(),
                guidance: state.guidance.clone(),
            })
            .collect())
    }
}

fn exact_text_mismatch_detail(path: &str, expected: &[u8], actual: &[u8]) -> String {
    let first_difference = expected
        .iter()
        .zip(actual)
        .position(|(expected, actual)| expected != actual)
        .unwrap_or_else(|| expected.len().min(actual.len()));
    let expected_excerpt = bounded_escaped_byte_excerpt(expected, first_difference);
    let actual_excerpt = bounded_escaped_byte_excerpt(actual, first_difference);
    format!(
        "exact UTF-8 content mismatch for {path:?}: expected {} bytes, actual {} bytes; \
first differing byte {first_difference}; expected {expected_excerpt}; actual {actual_excerpt}",
        expected.len(),
        actual.len()
    )
}

fn bounded_escaped_byte_excerpt(bytes: &[u8], first_difference: usize) -> String {
    let start = first_difference.saturating_sub(MISMATCH_CONTEXT_BEFORE_BYTES);
    let end = bytes
        .len()
        .min(first_difference.saturating_add(MISMATCH_CONTEXT_AFTER_BYTES));
    let escaped = bytes[start..end]
        .iter()
        .map(|byte| match byte {
            b'\n' => "\\n".to_string(),
            b'\r' => "\\r".to_string(),
            b'\t' => "\\t".to_string(),
            b'\\' => "\\\\".to_string(),
            b'\"' => "\\\"".to_string(),
            0x20..=0x7e => char::from(*byte).to_string(),
            _ => format!("\\x{byte:02x}"),
        })
        .collect::<String>();
    format!("bytes[{start}..{end}] \"{escaped}\"")
}

pub fn coding_tools(scope: &ToolScope) -> Vec<Box<dyn LlmTool>> {
    tools_for_profile(scope, crate::profile::default_profile())
}

pub fn tools_for_profile(scope: &ToolScope, profile: &dyn DomainProfile) -> Vec<Box<dyn LlmTool>> {
    let mut capabilities = profile.tool_capabilities().to_vec();
    if scope.has_configured_probes() && !capabilities.contains(&ToolCapability::ExecuteProbe) {
        capabilities.push(ToolCapability::ExecuteProbe);
    }
    if scope.has_configured_acceptance_ledger()
        && !capabilities.contains(&ToolCapability::SubmitAcceptanceEvidence)
    {
        capabilities.push(ToolCapability::SubmitAcceptanceEvidence);
    }
    let surface = scope.tool_surface();
    let mut tools = Vec::<Box<dyn LlmTool>>::new();
    for capability in capabilities {
        match capability {
            ToolCapability::ListTree => tools.push(Box::new(ListTreeTool {
                scope: scope.clone(),
            })),
            ToolCapability::ReadFile => tools.push(Box::new(ReadFileTool {
                scope: scope.clone(),
            })),
            ToolCapability::WriteFile => {
                if !matches!(
                    surface,
                    ToolSurface::AtomicChangeSet | ToolSurface::UnifiedLineEdit
                ) {
                    tools.push(Box::new(WriteFileTool {
                        scope: scope.clone(),
                    }));
                }
            }
            ToolCapability::EditFile => match surface {
                ToolSurface::Control | ToolSurface::Receipts => {
                    tools.push(Box::new(EditFileTool {
                        scope: scope.clone(),
                    }));
                }
                ToolSurface::LineRange => tools.push(Box::new(ReplaceFileLinesTool {
                    scope: scope.clone(),
                })),
                ToolSurface::LineRangeInsert => {
                    tools.push(Box::new(ReplaceFileLinesTool {
                        scope: scope.clone(),
                    }));
                    tools.push(Box::new(InsertFileLinesTool {
                        scope: scope.clone(),
                    }));
                }
                ToolSurface::UnifiedLineEdit => tools.push(Box::new(UnifiedLineEditTool {
                    scope: scope.clone(),
                })),
                ToolSurface::ApplyPatch => tools.push(Box::new(PatchFileTool {
                    scope: scope.clone(),
                })),
                ToolSurface::ApplyPatchChoice => {
                    tools.push(Box::new(EditFileTool {
                        scope: scope.clone(),
                    }));
                    tools.push(Box::new(PatchFileTool {
                        scope: scope.clone(),
                    }));
                }
                ToolSurface::AtomicChangeSet => tools.push(Box::new(ApplyChangeSetTool {
                    scope: scope.clone(),
                })),
                ToolSurface::NaturalShell => {}
            },
            ToolCapability::ShellCommand => tools.push(Box::new(ShellCommandTool {
                scope: scope.clone(),
            })),
            ToolCapability::ExecuteProbe => tools.push(Box::new(ExecuteProbeTool {
                scope: scope.clone(),
            })),
            ToolCapability::SubmitAcceptanceEvidence => {
                tools.push(Box::new(SubmitAcceptanceEvidenceTool {
                    scope: scope.clone(),
                }));
            }
        }
    }
    tools
}

fn required_str<'a>(args: &'a HashMap<String, Value>, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .with_context(|| format!("missing required string argument {key:?}"))
}

fn required_array<'a>(args: &'a HashMap<String, Value>, key: &str) -> Result<&'a Vec<Value>> {
    args.get(key)
        .and_then(Value::as_array)
        .filter(|value| !value.is_empty())
        .with_context(|| format!("missing required non-empty array argument {key:?}"))
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct LimitedText {
    pub(crate) content: String,
    pub(crate) truncated: bool,
}

pub(crate) fn limit_text(content: &str, max_bytes: usize) -> LimitedText {
    if content.len() <= max_bytes {
        return LimitedText {
            content: content.to_string(),
            truncated: false,
        };
    }
    LimitedText {
        content: content.chars().take(max_bytes).collect(),
        truncated: true,
    }
}

fn failure_summary(stderr: &str, stdout: &str) -> String {
    let source = if stderr.trim().is_empty() {
        stdout
    } else {
        stderr
    };
    source
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| limit_text(line, 240).content)
        .unwrap_or_else(|| "validation command failed without output".to_string())
}

fn estimate_tokens(chars: usize) -> usize {
    chars.div_ceil(APPROX_CHARS_PER_TOKEN)
}

fn to_mojentic_error(error: anyhow::Error) -> mojentic::MojenticError {
    mojentic::MojenticError::ToolError(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::edit::run_atomic_line_range_batch;
    use super::patch::validate_patch_paths;
    use super::text_edit::AtomicLineRangeBatchCall;
    use super::*;
    use crate::project_io::PIPEFAIL_PREAMBLE;
    use crate::project_io::memory::{MemoryProject, Reply};
    use mojentic::llm::tools::ToolRunCtx;
    use tokio::time::Duration;

    fn scope_in(io: ProjectIo, root: &Path, read: &[&str], write: &[&str]) -> ToolScope {
        ToolScope::new_profiled_in(
            io,
            root.to_path_buf(),
            Arc::new(TraceRecorder::in_memory()),
            crate::profile::default_profile().profile_ref(),
            read.iter().map(|rule| rule.to_string()).collect(),
            write.iter().map(|rule| rule.to_string()).collect(),
        )
        .unwrap()
    }

    const RESTRICTED_READS: [&str; 2] = ["task-model-first.md", "workspace/**"];

    const RESTRICTED_WRITES: [&str; 1] = ["workspace/**"];

    fn scope(temp: &MemoryProject) -> ToolScope {
        scope_in(temp.io(), temp.path(), &[], &[])
    }

    fn restricted_scope(temp: &MemoryProject) -> ToolScope {
        scope_in(
            temp.io(),
            temp.path(),
            &RESTRICTED_READS,
            &RESTRICTED_WRITES,
        )
    }

    fn recursive_root_scope(temp: &MemoryProject) -> ToolScope {
        scope_in(temp.io(), temp.path(), &["./**"], &["./**"])
    }

    /// Scopes on real files and processes, for the integration tests.
    fn disk_scope(temp: &tempfile::TempDir) -> ToolScope {
        scope_in(ProjectIo::real(), temp.path(), &[], &[])
    }

    fn restricted_disk_scope(temp: &tempfile::TempDir) -> ToolScope {
        scope_in(
            ProjectIo::real(),
            temp.path(),
            &RESTRICTED_READS,
            &RESTRICTED_WRITES,
        )
    }

    fn text_scope_in(io: ProjectIo, root: &Path) -> ToolScope {
        ToolScope::new_profiled_in(
            io,
            root.to_path_buf(),
            Arc::new(TraceRecorder::in_memory()),
            crate::profile::text_transform::TextTransformProfile.profile_ref(),
            vec!["input.txt".into(), "brief.md".into()],
            vec!["brief.md".into()],
        )
        .unwrap()
    }

    fn text_scope(temp: &MemoryProject) -> ToolScope {
        text_scope_in(temp.io(), temp.path())
    }

    fn exact_probe(expected: &str) -> Probe {
        Probe::file_text_equals("brief-exact", "brief.md", expected)
    }

    fn acceptance_spec() -> AcceptanceLedgerSpec {
        AcceptanceLedgerSpec {
            schema_version: crate::acceptance_ledger::ACCEPTANCE_LEDGER_SCHEMA_VERSION.into(),
            entries: vec![crate::acceptance_ledger::AcceptanceLedgerEntry {
                id: "interaction-order-remove".into(),
                kind: crate::acceptance_ledger::AcceptanceLedgerEntryKind::Interaction,
                statement: "Exclusion follows ordered inclusion.".into(),
                suggested_evidence: "Exercise one name in both lists.".into(),
                source_excerpt: None,
                linked_item_ids: vec!["include-order".into(), "exclude-remove".into()],
            }],
        }
    }

    #[test]
    fn rejects_parent_paths() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        assert!(scope.resolve_existing_or_new("../outside").is_err());
    }

    #[test]
    fn rejects_absolute_paths() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        assert!(scope.resolve_existing_or_new("/tmp/outside").is_err());
    }

    #[test]
    fn accepts_absolute_paths_inside_tool_root() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        let inside = scope.root.join("nested/file.txt");

        assert_eq!(
            scope
                .resolve_existing_or_new(inside.to_str().unwrap())
                .unwrap(),
            inside
        );
    }

    #[test]
    fn configured_acceptance_ledger_adds_coverage_tool_and_tracks_mutation_epoch() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        scope
            .configure_acceptance_ledger(acceptance_spec())
            .unwrap();
        let tools = tools_for_profile(&scope, crate::profile::default_profile());
        assert!(
            tools
                .iter()
                .any(|tool| { tool.descriptor().function.name == "submit_acceptance_evidence" })
        );

        let ids = vec!["interaction-order-remove".to_string()];
        assert!(
            scope
                .submit_acceptance_evidence(&ids, "focused overlap test passed")
                .unwrap()
                .is_complete()
        );
        scope.observe_runtime(RuntimeEvent::ToolMutation {
            paths: vec!["src/example.rs".into()],
            evidence_invalidating_paths: vec!["src/example.rs".into()],
            source: MutationSource::Write,
        });
        assert!(!scope.acceptance_ledger_snapshot().is_complete());
    }

    #[tokio::test]
    async fn recursive_root_scope_allows_structured_descendant_tools() {
        let temp = MemoryProject::new();
        let scope = recursive_root_scope(&temp);
        let absolute = scope.root.join("nested/run.py");

        let write = WriteFileTool {
            scope: scope.clone(),
        };
        write
            .write(&HashMap::from([
                (
                    "path".to_string(),
                    json!(absolute.to_string_lossy().to_string()),
                ),
                ("content".to_string(), json!("print('old')\n")),
            ]))
            .await
            .unwrap();

        let read = ReadFileTool {
            scope: scope.clone(),
        };
        let read_result = read
            .read(&HashMap::from([(
                "path".to_string(),
                json!(absolute.to_string_lossy().to_string()),
            )]))
            .await
            .unwrap();
        assert_eq!(read_result["content"], "print('old')");

        let edit = EditFileTool {
            scope: scope.clone(),
        };
        edit.edit(&HashMap::from([
            ("path".to_string(), json!("nested/run.py")),
            (
                "edits".to_string(),
                json!([{
                    "kind": "replace_exact",
                    "old": "old",
                    "new": "new"
                }]),
            ),
        ]))
        .await
        .unwrap();

        assert_eq!(temp.read_to_string(absolute).unwrap(), "print('new')\n");
    }

    #[tokio::test]
    async fn write_file_reports_content_identity_without_exposing_content() {
        let temp = MemoryProject::new();
        let scope = recursive_root_scope(&temp);
        let write = WriteFileTool {
            scope: scope.clone(),
        };
        let args = HashMap::from([
            ("path".to_string(), json!("run.py")),
            ("content".to_string(), json!("print('one')\n")),
        ]);

        let created = write.write(&args).await.unwrap();
        assert_eq!(created["previous_bytes"], Value::Null);
        assert_eq!(created["content_changed"], true);
        assert_eq!(created["before_sha256"], Value::Null);
        assert_eq!(created["after_sha256"].as_str().unwrap().len(), 64);
        assert!(created.get("content").is_none());

        let unchanged = write.write(&args).await.unwrap();
        assert_eq!(unchanged["previous_bytes"], 13);
        assert_eq!(unchanged["content_changed"], false);
        assert_eq!(unchanged["before_sha256"], unchanged["after_sha256"]);

        let changed = write
            .write(&HashMap::from([
                ("path".to_string(), json!("run.py")),
                ("content".to_string(), json!("print('two')\n")),
            ]))
            .await
            .unwrap();
        assert_eq!(changed["previous_bytes"], 13);
        assert_eq!(changed["content_changed"], true);
        assert_ne!(changed["before_sha256"], changed["after_sha256"]);
    }

    #[test]
    fn profile_capabilities_select_text_tools_without_shell() {
        let temp = MemoryProject::new();
        let scope = text_scope(&temp);
        let profile = crate::profile::profile_by_ref(&scope.profile).unwrap();
        let names = tools_for_profile(&scope, profile)
            .iter()
            .map(|tool| tool.descriptor().function.name)
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            vec![
                "list_tree",
                "read_file",
                "write_file",
                "edit_file",
                "execute_probe"
            ]
        );
        assert!(!names.iter().any(|name| name == "shell_command"));
    }

    #[test]
    fn declared_probe_adds_execute_probe_to_terminal_profile_tools() {
        let temp = MemoryProject::new();
        let trace = Arc::new(TraceRecorder::in_memory());
        let scope = ToolScope::new_profiled_in(
            temp.io(),
            temp.path().to_path_buf(),
            trace,
            crate::profile::terminal::TerminalWorkProfile.profile_ref(),
            vec!["./**".into()],
            vec!["./**".into()],
        )
        .unwrap();
        scope
            .configure_probes(vec![Probe::command(
                "workspace-check",
                "test -f output.txt",
            )])
            .unwrap();
        let profile = crate::profile::profile_by_ref(&scope.profile).unwrap();
        let names = tools_for_profile(&scope, profile)
            .iter()
            .map(|tool| tool.descriptor().function.name)
            .collect::<Vec<_>>();

        assert!(names.iter().any(|name| name == "shell_command"));
        assert!(names.iter().any(|name| name == "execute_probe"));
    }

    #[tokio::test]
    async fn exact_file_assertion_fails_passes_and_tracks_freshness() {
        let temp = MemoryProject::new();
        temp.write(temp.path().join("input.txt"), "seed\n").unwrap();
        let scope = text_scope(&temp);
        scope
            .configure_probes(vec![exact_probe("expected\n")])
            .unwrap();

        temp.write(temp.path().join("brief.md"), "wrong\n").unwrap();
        scope
            .note_write_intent(&[temp.path().join("brief.md")])
            .unwrap();
        let failed = scope.execute_probe("brief-exact").await.unwrap();
        assert_eq!(failed["success"], false);
        assert_eq!(
            failed["failure_details"][0],
            "exact UTF-8 content mismatch for \"brief.md\": expected 9 bytes, actual 6 \
bytes; first differing byte 0; expected bytes[0..9] \"expected\\n\"; actual \
bytes[0..6] \"wrong\\n\""
        );
        assert!(!scope.runtime_state_snapshot().terminal_readiness);

        temp.write(temp.path().join("brief.md"), "expected\n")
            .unwrap();
        scope
            .note_write_intent(&[temp.path().join("brief.md")])
            .unwrap();
        let passed = scope.execute_probe("brief-exact").await.unwrap();
        assert_eq!(passed["success"], true);
        assert!(scope.runtime_state_snapshot().terminal_readiness);

        scope
            .note_write_intent(&[temp.path().join("brief.md")])
            .unwrap();
        assert!(!scope.runtime_state_snapshot().terminal_readiness);
        assert_eq!(
            scope.runtime_state_snapshot().requested_probes[0].status,
            crate::runtime::ProbeStatus::Stale
        );
        scope.execute_probe("brief-exact").await.unwrap();
        assert!(scope.runtime_state_snapshot().terminal_readiness);

        let trace = scope.trace.recorded_jsonl();
        assert!(trace.contains(r#""probe_id":"brief-exact""#));
        assert!(trace.contains(r#""assertion_kind":"file_text_equals""#));
        assert!(trace.contains(r#""path":"brief.md""#));
    }

    #[test]
    fn exact_mismatch_detail_is_bounded_and_reports_length_only_suffixes() {
        let shared = "a".repeat(80);
        let expected = format!("{shared}EXPECTED-SECRET-SUFFIX-{}", "x".repeat(80));
        let actual = format!("{shared}actual-short");

        let detail = exact_text_mismatch_detail("out.txt", expected.as_bytes(), actual.as_bytes());

        assert!(detail.contains("expected 183 bytes, actual 92 bytes"));
        assert!(detail.contains("first differing byte 80"));
        assert!(detail.contains("expected bytes[64..112]"));
        assert!(detail.contains("actual bytes[64..92]"));
        assert!(!detail.contains("SECRET-SUFFIX-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"));
        assert!(!detail.contains(&expected));
    }

    #[test]
    fn exact_mismatch_detail_escapes_non_ascii_bytes_deterministically() {
        let detail =
            exact_text_mismatch_detail("out.txt", "café\n".as_bytes(), "cafe\n".as_bytes());
        assert_eq!(
            detail,
            "exact UTF-8 content mismatch for \"out.txt\": expected 6 bytes, actual 5 bytes; \
first differing byte 3; expected bytes[0..6] \"caf\\xc3\\xa9\\n\"; actual \
bytes[0..5] \"cafe\\n\""
        );
    }

    #[test]
    fn denied_assertion_is_rejected_before_probe_effects() {
        let temp = MemoryProject::new();
        temp.write(temp.path().join("input.txt"), "seed\n").unwrap();
        let scope = text_scope(&temp);
        let result =
            scope.configure_probes(vec![Probe::file_text_equals("outside", "outside.md", "x")]);
        assert!(result.is_err());
        assert_eq!(scope.runtime_state_snapshot().total_validation_probes, 0);
        assert!(
            scope
                .probes
                .lock()
                .expect("probe map mutex poisoned")
                .is_empty()
        );
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "integration: real symbolic links"]
    fn assertion_symlink_escape_is_rejected_before_probe_effects() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("input.txt"), "seed\n").unwrap();
        std::fs::write(outside.path().join("brief.md"), "x").unwrap();
        symlink(
            outside.path().join("brief.md"),
            temp.path().join("brief.md"),
        )
        .unwrap();
        let scope = text_scope_in(ProjectIo::real(), temp.path());
        assert!(scope.configure_probes(vec![exact_probe("x")]).is_err());
        assert_eq!(scope.runtime_state_snapshot().total_validation_probes, 0);
    }

    #[test]
    fn validates_patch_paths() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        let patch =
            "diff --git a/src/main.rs b/src/main.rs\n--- a/src/main.rs\n+++ b/src/main.rs\n";
        assert!(validate_patch_paths(&scope, patch).is_ok());
    }

    #[tokio::test]
    #[ignore = "integration: the patch program"]
    async fn patch_tool_uses_system_patch_without_git_repo() {
        let temp = tempfile::tempdir().unwrap();
        let scope = restricted_disk_scope(&temp);
        std::fs::create_dir_all(temp.path().join("workspace/src")).unwrap();
        std::fs::write(temp.path().join("workspace/src/lib.rs"), "old\n").unwrap();

        let tool = PatchFileTool { scope };
        let mut args = HashMap::new();
        args.insert(
            "patch".to_string(),
            json!("--- workspace/src/lib.rs\n+++ workspace/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n"),
        );
        let result = tool.patch(&args).await.unwrap();

        assert_eq!(result["strip_level"], 0);
        assert_eq!(
            std::fs::read_to_string(temp.path().join("workspace/src/lib.rs")).unwrap(),
            "new\n"
        );
    }

    #[tokio::test]
    async fn successful_patch_does_not_leave_patch_artifacts() {
        let temp = MemoryProject::new();
        temp.commands.on("patch", |patch| {
            if !patch.request.args.iter().any(|arg| arg == "--dry-run") {
                patch.write("workspace/src/main.rs", "new\n");
                patch.write("workspace/src/main.rs.orig", "old\n");
            }
            Reply::exit(0)
        });
        let scope = restricted_scope(&temp);
        temp.create_dir_all(temp.path().join("workspace/src"))
            .unwrap();
        let file = temp.path().join("workspace/src/main.rs");
        temp.write(&file, "old\n").unwrap();

        let tool = PatchFileTool { scope };
        let mut args = HashMap::new();
        args.insert(
            "patch".to_string(),
            json!(
                "--- workspace/src/main.rs\n+++ workspace/src/main.rs\n@@ -1 +1 @@\n-old\n+new\n"
            ),
        );

        tool.patch(&args).await.unwrap();

        assert_eq!(temp.read_to_string(&file).unwrap(), "new\n");
        assert!(!temp.exists(temp.path().join("workspace/src/main.rs.orig")));
        assert!(!temp.exists(temp.path().join("workspace/src/main.rs.rej")));
    }

    #[tokio::test]
    async fn patch_tool_dry_run_prevents_reject_artifacts() {
        let temp = MemoryProject::new();
        let scope = restricted_scope(&temp);
        temp.create_dir_all(temp.path().join("workspace/src"))
            .unwrap();
        let file = temp.path().join("workspace/src/main.rs");
        temp.write(&file, "actual\n").unwrap();

        let tool = PatchFileTool { scope };
        let mut args = HashMap::new();
        args.insert(
            "patch".to_string(),
            json!(
                "--- workspace/src/main.rs\n+++ workspace/src/main.rs\n@@ -1 +1 @@\n-expected\n+changed\n"
            ),
        );

        assert!(tool.patch(&args).await.is_err());
        assert_eq!(temp.read_to_string(&file).unwrap(), "actual\n");
        assert!(!temp.exists(temp.path().join("workspace/src/main.rs.orig")));
        assert!(!temp.exists(temp.path().join("workspace/src/main.rs.rej")));
    }

    #[tokio::test]
    async fn patch_dry_run_failure_records_fallback_guidance() {
        let temp = MemoryProject::new();
        temp.commands.on("patch", |_| {
            Reply::exit(1).stdout("1 out of 1 hunk FAILED\n")
        });
        let scope = restricted_scope(&temp);
        temp.create_dir_all(temp.path().join("workspace/src"))
            .unwrap();
        let file = temp.path().join("workspace/src/main.rs");
        temp.write(&file, "actual\n").unwrap();

        let tool = PatchFileTool {
            scope: scope.clone(),
        };
        let mut args = HashMap::new();
        args.insert(
            "patch".to_string(),
            json!(
                "--- workspace/src/main.rs\n+++ workspace/src/main.rs\n@@ -1 +1 @@\n-expected\n+changed\n"
            ),
        );

        let error = tool.patch(&args).await.unwrap_err().to_string();
        let snapshot = scope.policy_snapshot();

        assert!(error.contains("patch fallback recommended"));
        assert_eq!(snapshot.patch_fallbacks.len(), 1);
        assert_eq!(snapshot.patch_fallbacks[0].path, "workspace/src/main.rs");
        assert_eq!(snapshot.patch_fallbacks[0].attempts, 1);
        assert!(snapshot.patch_fallbacks[0].reason.contains("dry-run"));
        assert!(
            snapshot.patch_fallbacks[0]
                .guidance
                .contains("write_file replaces the entire file")
        );
        assert!(
            !snapshot.patch_fallbacks[0]
                .guidance
                .contains("bounded write_file")
        );
    }

    #[tokio::test]
    async fn edit_file_replace_exact_updates_unique_snippet() {
        let temp = MemoryProject::new();
        let scope = restricted_scope(&temp);
        temp.create_dir_all(temp.path().join("workspace/src"))
            .unwrap();
        let file = temp.path().join("workspace/src/lib.rs");
        temp.write(&file, "pub fn value() -> i32 {\n    1\n}\n")
            .unwrap();

        let tool = EditFileTool {
            scope: scope.clone(),
        };
        let result = tool
            .edit(&HashMap::from([
                ("path".to_string(), json!("workspace/src/lib.rs")),
                (
                    "edits".to_string(),
                    json!([
                        {
                            "kind": "replace_exact",
                            "old": "    1\n",
                            "new": "    2\n"
                        }
                    ]),
                ),
            ]))
            .await
            .unwrap();

        assert_eq!(result["edit_count"], 1);
        assert_eq!(
            temp.read_to_string(&file).unwrap(),
            "pub fn value() -> i32 {\n    2\n}\n"
        );
        assert_eq!(scope.policy_snapshot().writes_since_shell_probe, 1);
    }

    #[tokio::test]
    async fn edit_file_rejects_ambiguous_exact_match_without_writing() {
        let temp = MemoryProject::new();
        let scope = restricted_scope(&temp);
        temp.create_dir_all(temp.path().join("workspace/src"))
            .unwrap();
        let file = temp.path().join("workspace/src/lib.rs");
        temp.write(&file, "same\nsame\n").unwrap();

        let tool = EditFileTool {
            scope: scope.clone(),
        };
        let error = tool
            .edit(&HashMap::from([
                ("path".to_string(), json!("workspace/src/lib.rs")),
                (
                    "edits".to_string(),
                    json!([
                        {
                            "kind": "replace_exact",
                            "old": "same",
                            "new": "changed"
                        }
                    ]),
                ),
            ]))
            .await
            .unwrap_err()
            .to_string();

        assert!(error.contains("ambiguous"));
        assert_eq!(temp.read_to_string(&file).unwrap(), "same\nsame\n");
        assert_eq!(scope.policy_snapshot().writes_since_shell_probe, 0);
    }

    #[test]
    fn coding_tools_exposes_edit_file_instead_of_patch_file() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        let tools = coding_tools(&scope);
        let names = tools
            .iter()
            .map(|tool| tool.descriptor().function.name)
            .collect::<Vec<_>>();

        assert!(names.contains(&"edit_file".to_string()));
        assert!(!names.contains(&"patch_file".to_string()));
    }

    #[test]
    fn experimental_surfaces_expose_the_intended_mutation_tools() {
        let cases = [
            (ToolSurface::Control, vec!["write_file", "edit_file"]),
            (ToolSurface::Receipts, vec!["write_file", "edit_file"]),
            (
                ToolSurface::LineRange,
                vec!["write_file", "replace_file_lines"],
            ),
            (
                ToolSurface::LineRangeInsert,
                vec!["write_file", "replace_file_lines", "insert_file_lines"],
            ),
            (ToolSurface::UnifiedLineEdit, vec!["edit_file"]),
            (ToolSurface::ApplyPatch, vec!["write_file", "apply_patch"]),
            (
                ToolSurface::ApplyPatchChoice,
                vec!["write_file", "edit_file", "apply_patch"],
            ),
            (ToolSurface::AtomicChangeSet, vec!["apply_change_set"]),
            (ToolSurface::NaturalShell, vec!["write_file"]),
        ];
        for (surface, expected_mutation_tools) in cases {
            let temp = MemoryProject::new();
            let scope = scope(&temp);
            scope.configure_tool_surface(surface);
            let names = coding_tools(&scope)
                .iter()
                .map(|tool| tool.descriptor().function.name)
                .collect::<Vec<_>>();
            let actual = names
                .iter()
                .filter(|name| {
                    matches!(
                        name.as_str(),
                        "write_file"
                            | "edit_file"
                            | "replace_file_lines"
                            | "insert_file_lines"
                            | "apply_patch"
                            | "apply_change_set"
                    )
                })
                .map(String::as_str)
                .collect::<Vec<_>>();
            assert_eq!(actual, expected_mutation_tools, "surface {surface:?}");
        }
    }

    #[test]
    fn unified_surface_guidance_names_only_the_available_mutation_tool() {
        let original = crate::profile::default_profile().system_guidance();
        let adapted = ToolSurface::UnifiedLineEdit.adapt_system_guidance(original);

        assert!(adapted.contains("Use edit_file as the only way to create or change a file."));
        assert!(adapted.contains("insert_after"));
        assert!(adapted.contains("insert_before"));
        for unavailable in [
            "write_file",
            "unified diff",
            "apply_patch",
            "patch_file",
            "replace_file_lines",
            "insert_file_lines",
        ] {
            assert!(!adapted.contains(unavailable), "found {unavailable:?}");
        }
    }

    #[tokio::test]
    async fn replace_file_lines_returns_numbered_receipt_and_rejects_stale_hash() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        let file = temp.path().join("example.txt");
        temp.write(&file, "one\ntwo\nthree\n").unwrap();
        let tool = ReplaceFileLinesTool { scope };
        let result = tool
            .replace(&HashMap::from([
                ("path".to_string(), json!("example.txt")),
                ("start_line".to_string(), json!(2)),
                ("end_line".to_string(), json!(2)),
                ("replacement".to_string(), json!("TWO\n")),
            ]))
            .await
            .unwrap();
        assert_eq!(temp.read_to_string(&file).unwrap(), "one\nTWO\nthree\n");
        assert!(
            result["mutation_receipt"]["after_view"]
                .as_str()
                .unwrap()
                .contains("2|TWO")
        );

        let error = tool
            .replace(&HashMap::from([
                ("path".to_string(), json!("example.txt")),
                ("start_line".to_string(), json!(2)),
                ("end_line".to_string(), json!(2)),
                ("replacement".to_string(), json!("bad\n")),
                ("expected_file_sha256".to_string(), json!("stale")),
            ]))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("no mutation occurred"));
        assert_eq!(temp.read_to_string(&file).unwrap(), "one\nTWO\nthree\n");
    }

    #[tokio::test]
    async fn replace_file_lines_preserves_the_selected_trailing_line_boundary() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        let file = temp.path().join("example.rs");
        temp.write(&file, "fn example() {\n    old();\n}\n")
            .unwrap();
        let tool = ReplaceFileLinesTool { scope };

        let result = tool
            .replace(&HashMap::from([
                ("path".to_string(), json!("example.rs")),
                ("start_line".to_string(), json!(2)),
                ("end_line".to_string(), json!(2)),
                ("replacement".to_string(), json!("    new();")),
            ]))
            .await
            .unwrap();

        assert_eq!(
            temp.read_to_string(&file).unwrap(),
            "fn example() {\n    new();\n}\n"
        );
        assert_eq!(result["line_boundary_normalized"], json!(true));
        assert_eq!(result["requested_replacement_bytes"], json!(10));
        assert_eq!(result["normalized_replacement_bytes"], json!(11));
        assert!(
            result["mutation_receipt"]["after_view"]
                .as_str()
                .unwrap()
                .contains("3|}")
        );
    }

    #[tokio::test]
    async fn replace_file_lines_does_not_invent_an_eof_newline_or_block_deletion() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        let file = temp.path().join("example.txt");
        temp.write(&file, "one\ntwo").unwrap();
        let tool = ReplaceFileLinesTool {
            scope: scope.clone(),
        };

        let eof_result = tool
            .replace(&HashMap::from([
                ("path".to_string(), json!("example.txt")),
                ("start_line".to_string(), json!(2)),
                ("end_line".to_string(), json!(2)),
                ("replacement".to_string(), json!("TWO")),
            ]))
            .await
            .unwrap();
        assert_eq!(temp.read_to_string(&file).unwrap(), "one\nTWO");
        assert_eq!(eof_result["line_boundary_normalized"], json!(false));

        let delete_result = ReplaceFileLinesTool { scope }
            .replace(&HashMap::from([
                ("path".to_string(), json!("example.txt")),
                ("start_line".to_string(), json!(1)),
                ("end_line".to_string(), json!(1)),
                ("replacement".to_string(), json!("")),
            ]))
            .await
            .unwrap();
        assert_eq!(temp.read_to_string(&file).unwrap(), "TWO");
        assert_eq!(delete_result["line_boundary_normalized"], json!(false));
    }

    #[tokio::test]
    async fn insert_file_lines_preserves_the_anchor_and_line_boundaries() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        let file = temp.path().join("example.rs");
        temp.write(&file, "struct Item {\n    first: usize,\n}\n")
            .unwrap();
        let tool = InsertFileLinesTool { scope };

        let result = tool
            .insert(&HashMap::from([
                ("path".to_string(), json!("example.rs")),
                ("anchor_line".to_string(), json!(2)),
                ("position".to_string(), json!("after")),
                ("content".to_string(), json!("    second: usize,")),
            ]))
            .await
            .unwrap();

        assert_eq!(
            temp.read_to_string(&file).unwrap(),
            "struct Item {\n    first: usize,\n    second: usize,\n}\n"
        );
        assert_eq!(result["anchor_line"], json!(2));
        assert_eq!(result["position"], json!("after"));
        assert_eq!(result["line_boundary_normalized"], json!(true));
        assert!(
            result["mutation_receipt"]["after_view"]
                .as_str()
                .unwrap()
                .contains("3|    second: usize,")
        );
    }

    #[tokio::test]
    async fn insert_file_lines_after_unterminated_eof_adds_the_missing_separator() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        let file = temp.path().join("example.txt");
        temp.write(&file, "one\ntwo").unwrap();
        let tool = InsertFileLinesTool { scope };

        tool.insert(&HashMap::from([
            ("path".to_string(), json!("example.txt")),
            ("anchor_line".to_string(), json!(2)),
            ("position".to_string(), json!("after")),
            ("content".to_string(), json!("three")),
        ]))
        .await
        .unwrap();

        assert_eq!(temp.read_to_string(file).unwrap(), "one\ntwo\nthree");
    }

    #[tokio::test]
    async fn unified_line_edit_is_the_only_surface_and_handles_all_operations() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        scope.configure_tool_surface(ToolSurface::UnifiedLineEdit);
        let tools = coding_tools(&scope);
        let mutation_names = tools
            .iter()
            .map(|tool| tool.descriptor().function.name)
            .filter(|name| {
                matches!(
                    name.as_str(),
                    "write_file"
                        | "edit_file"
                        | "replace_file_lines"
                        | "insert_file_lines"
                        | "apply_patch"
                        | "apply_change_set"
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(mutation_names, vec!["edit_file"]);

        let tool = UnifiedLineEditTool {
            scope: scope.clone(),
        };
        tool.edit(&HashMap::from([
            ("path".to_string(), json!("src/example.rs")),
            ("operation".to_string(), json!("create")),
            (
                "content".to_string(),
                json!("struct Item {\n    first: usize,\n}\n"),
            ),
        ]))
        .await
        .unwrap();
        tool.edit(&HashMap::from([
            ("path".to_string(), json!("src/example.rs")),
            ("operation".to_string(), json!("insert_after")),
            ("line".to_string(), json!(2)),
            ("content".to_string(), json!("    second: usize,")),
        ]))
        .await
        .unwrap();
        let result = tool
            .edit(&HashMap::from([
                ("path".to_string(), json!("src/example.rs")),
                ("operation".to_string(), json!("replace")),
                ("line".to_string(), json!(2)),
                ("content".to_string(), json!("    primary: usize,")),
            ]))
            .await
            .unwrap();

        assert_eq!(
            temp.read_to_string(temp.path().join("src/example.rs"))
                .unwrap(),
            "struct Item {\n    primary: usize,\n    second: usize,\n}\n"
        );
        assert_eq!(result["operation"], json!("replace"));
        assert!(
            result["mutation_receipt"]["after_view"]
                .as_str()
                .unwrap()
                .contains("4|}")
        );
    }

    #[tokio::test]
    async fn unified_sibling_operations_share_one_original_snapshot() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        let file = temp.path().join("example.txt");
        temp.write(&file, "one\ntwo\nthree\nfour\nfive\n").unwrap();

        let results = run_atomic_line_range_batch(
            &scope,
            &[
                AtomicLineRangeBatchCall {
                    call_index: 0,
                    tool_name: "edit_file".to_string(),
                    arguments: HashMap::from([
                        ("path".to_string(), json!("example.txt")),
                        ("operation".to_string(), json!("insert_after")),
                        ("line".to_string(), json!(2)),
                        ("content".to_string(), json!("TWO-AND-A-HALF")),
                    ]),
                },
                AtomicLineRangeBatchCall {
                    call_index: 1,
                    tool_name: "edit_file".to_string(),
                    arguments: HashMap::from([
                        ("path".to_string(), json!("example.txt")),
                        ("operation".to_string(), json!("replace")),
                        ("line".to_string(), json!(4)),
                        ("end_line".to_string(), json!(4)),
                        ("content".to_string(), json!("FOUR")),
                    ]),
                },
            ],
        )
        .await;

        assert!(results.iter().all(|result| result.ok));
        assert_eq!(
            temp.read_to_string(file).unwrap(),
            "one\ntwo\nTWO-AND-A-HALF\nthree\nFOUR\nfive\n"
        );
        assert_eq!(scope.policy_snapshot().total_write_operations, 1);
        assert!(
            results
                .iter()
                .all(|result| result.content.contains("operation"))
        );
    }

    #[tokio::test]
    async fn unified_batch_rejects_create_mixed_with_same_path_edit() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        let results = run_atomic_line_range_batch(
            &scope,
            &[
                AtomicLineRangeBatchCall {
                    call_index: 0,
                    tool_name: "edit_file".to_string(),
                    arguments: HashMap::from([
                        ("path".to_string(), json!("example.txt")),
                        ("operation".to_string(), json!("create")),
                        ("content".to_string(), json!("one\n")),
                    ]),
                },
                AtomicLineRangeBatchCall {
                    call_index: 1,
                    tool_name: "edit_file".to_string(),
                    arguments: HashMap::from([
                        ("path".to_string(), json!("example.txt")),
                        ("operation".to_string(), json!("insert_after")),
                        ("line".to_string(), json!(1)),
                        ("content".to_string(), json!("two")),
                    ]),
                },
            ],
        )
        .await;

        assert!(results.iter().all(|result| !result.ok));
        assert!(
            results
                .iter()
                .all(|result| result.content.contains("create cannot be combined"))
        );
        assert!(!temp.exists(temp.path().join("example.txt")));
        assert_eq!(scope.policy_snapshot().total_write_operations, 0);
    }

    #[tokio::test]
    async fn mixed_insert_and_replace_batch_share_one_original_snapshot() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        let file = temp.path().join("example.txt");
        temp.write(&file, "one\ntwo\nthree\nfour\nfive\n").unwrap();

        let results = run_atomic_line_range_batch(
            &scope,
            &[
                AtomicLineRangeBatchCall {
                    call_index: 0,
                    tool_name: "insert_file_lines".to_string(),
                    arguments: HashMap::from([
                        ("path".to_string(), json!("example.txt")),
                        ("anchor_line".to_string(), json!(2)),
                        ("position".to_string(), json!("after")),
                        ("content".to_string(), json!("TWO-AND-A-HALF")),
                    ]),
                },
                AtomicLineRangeBatchCall {
                    call_index: 1,
                    tool_name: "replace_file_lines".to_string(),
                    arguments: HashMap::from([
                        ("path".to_string(), json!("example.txt")),
                        ("start_line".to_string(), json!(4)),
                        ("end_line".to_string(), json!(4)),
                        ("replacement".to_string(), json!("FOUR")),
                    ]),
                },
            ],
        )
        .await;

        assert!(results.iter().all(|result| result.ok));
        assert_eq!(
            temp.read_to_string(file).unwrap(),
            "one\ntwo\nTWO-AND-A-HALF\nthree\nFOUR\nfive\n"
        );
        assert_eq!(scope.policy_snapshot().total_write_operations, 1);
    }

    #[tokio::test]
    async fn mixed_batch_rejects_insertion_inside_replaced_range() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        let file = temp.path().join("example.txt");
        let original = "one\ntwo\nthree\nfour\n";
        temp.write(&file, original).unwrap();

        let results = run_atomic_line_range_batch(
            &scope,
            &[
                AtomicLineRangeBatchCall {
                    call_index: 0,
                    tool_name: "replace_file_lines".to_string(),
                    arguments: HashMap::from([
                        ("path".to_string(), json!("example.txt")),
                        ("start_line".to_string(), json!(2)),
                        ("end_line".to_string(), json!(3)),
                        ("replacement".to_string(), json!("middle")),
                    ]),
                },
                AtomicLineRangeBatchCall {
                    call_index: 1,
                    tool_name: "insert_file_lines".to_string(),
                    arguments: HashMap::from([
                        ("path".to_string(), json!("example.txt")),
                        ("anchor_line".to_string(), json!(2)),
                        ("position".to_string(), json!("before")),
                        ("content".to_string(), json!("inserted")),
                    ]),
                },
            ],
        )
        .await;

        assert!(results.iter().all(|result| !result.ok));
        assert!(
            results
                .iter()
                .all(|result| result.content.contains("overlapping"))
        );
        assert_eq!(temp.read_to_string(file).unwrap(), original);
        assert_eq!(scope.policy_snapshot().total_write_operations, 0);
    }

    #[tokio::test]
    async fn atomic_line_range_batch_uses_one_shared_coordinate_space() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        let file = temp.path().join("example.txt");
        temp.write(&file, "one\ntwo\nthree\nfour\nfive\nsix\nseven\n")
            .unwrap();

        let results = run_atomic_line_range_batch(
            &scope,
            &[
                AtomicLineRangeBatchCall {
                    call_index: 0,
                    tool_name: "replace_file_lines".to_string(),
                    arguments: HashMap::from([
                        ("path".to_string(), json!("example.txt")),
                        ("start_line".to_string(), json!(2)),
                        ("end_line".to_string(), json!(2)),
                        ("replacement".to_string(), json!("TWO-A\nTWO-B")),
                    ]),
                },
                AtomicLineRangeBatchCall {
                    call_index: 1,
                    tool_name: "replace_file_lines".to_string(),
                    arguments: HashMap::from([
                        ("path".to_string(), json!("example.txt")),
                        ("start_line".to_string(), json!(6)),
                        ("end_line".to_string(), json!(6)),
                        ("replacement".to_string(), json!("SIX")),
                    ]),
                },
            ],
        )
        .await;

        assert!(results.iter().all(|result| result.ok));
        assert_eq!(
            temp.read_to_string(&file).unwrap(),
            "one\nTWO-A\nTWO-B\nthree\nfour\nfive\nSIX\nseven\n"
        );
        let policy = scope.policy_snapshot();
        assert_eq!(policy.total_tool_calls, 2);
        assert_eq!(policy.total_write_operations, 1);
        let content = scope.trace.recorded_jsonl();
        assert!(content.contains("tool.line_mutation.atomic_batch"));
        assert!(content.contains("shared_pre_mutation_snapshot"));
    }

    #[tokio::test]
    async fn atomic_line_range_batch_rejects_overlap_without_mutating() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        let file = temp.path().join("example.txt");
        let original = "one\ntwo\nthree\nfour\n";
        temp.write(&file, original).unwrap();

        let results = run_atomic_line_range_batch(
            &scope,
            &[
                AtomicLineRangeBatchCall {
                    call_index: 0,
                    tool_name: "replace_file_lines".to_string(),
                    arguments: HashMap::from([
                        ("path".to_string(), json!("example.txt")),
                        ("start_line".to_string(), json!(2)),
                        ("end_line".to_string(), json!(3)),
                        ("replacement".to_string(), json!("middle")),
                    ]),
                },
                AtomicLineRangeBatchCall {
                    call_index: 1,
                    tool_name: "replace_file_lines".to_string(),
                    arguments: HashMap::from([
                        ("path".to_string(), json!("example.txt")),
                        ("start_line".to_string(), json!(3)),
                        ("end_line".to_string(), json!(4)),
                        ("replacement".to_string(), json!("tail")),
                    ]),
                },
            ],
        )
        .await;

        assert!(results.iter().all(|result| !result.ok));
        assert!(
            results
                .iter()
                .all(|result| result.content.contains("overlapping"))
        );
        assert_eq!(temp.read_to_string(&file).unwrap(), original);
        let policy = scope.policy_snapshot();
        assert_eq!(policy.total_tool_calls, 2);
        assert_eq!(policy.total_write_operations, 0);
    }

    #[tokio::test]
    async fn atomic_line_range_batch_rejects_stale_hash_without_mutating() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        let file = temp.path().join("example.txt");
        let original = "one\ntwo\nthree\n";
        temp.write(&file, original).unwrap();

        let calls = [
            AtomicLineRangeBatchCall {
                call_index: 0,
                tool_name: "replace_file_lines".to_string(),
                arguments: HashMap::from([
                    ("path".to_string(), json!("example.txt")),
                    ("start_line".to_string(), json!(1)),
                    ("end_line".to_string(), json!(1)),
                    ("replacement".to_string(), json!("ONE")),
                    ("expected_file_sha256".to_string(), json!("stale")),
                ]),
            },
            AtomicLineRangeBatchCall {
                call_index: 1,
                tool_name: "replace_file_lines".to_string(),
                arguments: HashMap::from([
                    ("path".to_string(), json!("example.txt")),
                    ("start_line".to_string(), json!(3)),
                    ("end_line".to_string(), json!(3)),
                    ("replacement".to_string(), json!("THREE")),
                ]),
            },
        ];
        let results = run_atomic_line_range_batch(&scope, &calls).await;

        assert!(results.iter().all(|result| !result.ok));
        assert!(
            results
                .iter()
                .all(|result| result.content.contains("stale"))
        );
        assert_eq!(temp.read_to_string(&file).unwrap(), original);
        assert_eq!(scope.policy_snapshot().total_write_operations, 0);
    }

    #[tokio::test]
    async fn apply_change_set_changes_multiple_files_after_complete_preflight() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        temp.write(temp.path().join("one.txt"), "old one\n")
            .unwrap();
        temp.write(temp.path().join("two.txt"), "old two\n")
            .unwrap();
        let tool = ApplyChangeSetTool { scope };
        let result = tool
            .apply(&HashMap::from([(
                "changes".to_string(),
                json!([
                    {
                        "kind": "replace_lines",
                        "path": "one.txt",
                        "start_line": 1,
                        "end_line": 1,
                        "replacement": "new one\n"
                    },
                    {
                        "kind": "replace_lines",
                        "path": "two.txt",
                        "start_line": 1,
                        "end_line": 1,
                        "replacement": "new two\n"
                    }
                ]),
            )]))
            .await
            .unwrap();
        assert_eq!(result["change_count"], json!(2));
        assert_eq!(
            temp.read_to_string(temp.path().join("one.txt")).unwrap(),
            "new one\n"
        );
        assert_eq!(
            temp.read_to_string(temp.path().join("two.txt")).unwrap(),
            "new two\n"
        );
    }

    #[tokio::test]
    async fn apply_change_set_preflight_failure_leaves_every_file_unchanged() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        temp.write(temp.path().join("one.txt"), "old one\n")
            .unwrap();
        temp.write(temp.path().join("two.txt"), "old two\n")
            .unwrap();
        let tool = ApplyChangeSetTool { scope };
        assert!(
            tool.apply(&HashMap::from([(
                "changes".to_string(),
                json!([
                    {
                        "kind": "replace_lines",
                        "path": "one.txt",
                        "start_line": 1,
                        "end_line": 1,
                        "replacement": "new one\n"
                    },
                    {
                        "kind": "replace_lines",
                        "path": "two.txt",
                        "start_line": 99,
                        "end_line": 99,
                        "replacement": "bad\n"
                    }
                ]),
            )]))
            .await
            .is_err()
        );
        assert_eq!(
            temp.read_to_string(temp.path().join("one.txt")).unwrap(),
            "old one\n"
        );
        assert_eq!(
            temp.read_to_string(temp.path().join("two.txt")).unwrap(),
            "old two\n"
        );
    }

    #[test]
    fn limits_text_by_bytes() {
        let limited = limit_text("abcdef", 3);
        assert_eq!(limited.content, "abc");
        assert!(limited.truncated);
    }

    #[test]
    fn list_tree_respects_depth_hidden_defaults_and_gitignore() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        temp.create_dir_all(temp.path().join("workspace/src"))
            .unwrap();
        temp.create_dir_all(temp.path().join("target/debug"))
            .unwrap();
        temp.create_dir_all(temp.path().join("node_modules/pkg"))
            .unwrap();
        temp.create_dir_all(temp.path().join(".venv/lib")).unwrap();
        temp.write(temp.path().join("task.md"), "task").unwrap();
        temp.write(
            temp.path().join(".gitignore"),
            "target/\nnode_modules/\n.venv/\n",
        )
        .unwrap();
        temp.write(temp.path().join(".secret"), "secret").unwrap();
        temp.write(temp.path().join("workspace/src/lib.rs"), "lib")
            .unwrap();
        temp.write(temp.path().join("target/debug/build-output"), "noise")
            .unwrap();
        temp.write(temp.path().join("node_modules/pkg/index.js"), "noise")
            .unwrap();
        temp.write(temp.path().join(".venv/lib/site.py"), "noise")
            .unwrap();

        let tool = ListTreeTool { scope };
        let mut args = HashMap::new();
        args.insert("max_depth".to_string(), json!(1));
        let result = tool.list(&args).unwrap();
        let entries = result["entries"].as_array().unwrap();
        let paths = entries
            .iter()
            .map(|entry| entry["path"].as_str().unwrap())
            .collect::<Vec<_>>();

        assert!(paths.contains(&"task.md"));
        assert!(paths.contains(&"workspace"));
        assert!(paths.contains(&"workspace/src"));
        assert!(!paths.contains(&".secret"));
        assert!(!paths.contains(&"target"));
        assert!(!paths.contains(&"target/debug"));
        assert!(!paths.contains(&"node_modules"));
        assert!(!paths.contains(&".venv"));
        assert!(!paths.contains(&"workspace/src/lib.rs"));
    }

    #[test]
    fn list_tree_hides_profile_ignored_directories_without_gitignore() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        temp.create_dir_all(temp.path().join("target/debug"))
            .unwrap();
        temp.write(temp.path().join("target/debug/build-output"), "noise")
            .unwrap();

        let tool = ListTreeTool { scope };
        let mut args = HashMap::new();
        args.insert("max_depth".to_string(), json!(1));
        let result = tool.list(&args).unwrap();
        let entries = result["entries"].as_array().unwrap();
        let paths = entries
            .iter()
            .map(|entry| entry["path"].as_str().unwrap())
            .collect::<Vec<_>>();

        assert!(!paths.contains(&"target"));
        assert!(!paths.contains(&"target/debug"));
    }

    #[tokio::test]
    async fn named_reads_allow_ignored_files_without_enabling_writes_or_discovery() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        temp.write(temp.path().join(".gitignore"), "ignored.txt\ncache/\n")
            .unwrap();
        temp.write(temp.path().join("ignored.txt"), "secret\n")
            .unwrap();
        temp.create_dir_all(temp.path().join("cache")).unwrap();
        temp.write(temp.path().join("cache/value.txt"), "generated\n")
            .unwrap();

        let reader = ReadFileTool {
            scope: scope.clone(),
        };
        for (path, expected) in [("ignored.txt", "secret"), ("cache/value.txt", "generated")] {
            let result = reader
                .read(&HashMap::from([("path".to_string(), json!(path))]))
                .await
                .unwrap();
            assert_eq!(result["content"], expected);
        }
        assert_eq!(
            temp.read_to_string(temp.path().join(".gitignore")).unwrap(),
            "ignored.txt\ncache/\n"
        );

        let writer = WriteFileTool {
            scope: scope.clone(),
        };
        let write_error = writer
            .write(&HashMap::from([
                ("path".to_string(), json!("cache/new.txt")),
                ("content".to_string(), json!("new\n")),
            ]))
            .await
            .unwrap_err()
            .to_string();
        assert!(write_error.contains("ignored by workspace visibility policy"));
        assert!(!temp.exists(temp.path().join("cache/new.txt")));

        let tree = ListTreeTool { scope };
        let result = tree.list(&HashMap::new()).unwrap();
        let paths = result["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["path"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert!(!paths.contains(&"ignored.txt"));
        assert!(!paths.contains(&"cache"));
    }

    #[tokio::test]
    async fn named_ignored_reference_read_preserves_task_scope_and_line_selection() {
        let temp = MemoryProject::new();
        let scope = restricted_scope(&temp);
        temp.create_dir_all(temp.path().join("workspace/local"))
            .unwrap();
        temp.write(
            temp.path().join(".gitignore"),
            "workspace/local/\nprivate.md\n",
        )
        .unwrap();
        temp.write(
            temp.path().join("workspace/local/reference.md"),
            "heading\nrelevant passage\nother\n",
        )
        .unwrap();
        temp.write(temp.path().join("private.md"), "outside task")
            .unwrap();
        let reader = ReadFileTool { scope };
        let result = reader
            .read(&HashMap::from([
                ("path".into(), json!("workspace/local/reference.md")),
                ("line_start".into(), json!(2)),
                ("line_end".into(), json!(2)),
            ]))
            .await
            .unwrap();
        assert_eq!(result["content"], "relevant passage");
        let error = reader
            .read(&HashMap::from([("path".into(), json!("private.md"))]))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("packet scope"));
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "integration: real symbolic links"]
    async fn named_reference_reads_reject_symlink_escape_and_task_scope_bypass() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("workspace/local")).unwrap();
        std::fs::write(outside.path().join("reference.md"), "outside root").unwrap();
        std::fs::write(temp.path().join("private.md"), "outside task").unwrap();
        symlink(outside.path(), temp.path().join("workspace/local/external")).unwrap();
        symlink(
            temp.path().join("private.md"),
            temp.path().join("workspace/local/private.md"),
        )
        .unwrap();
        let reader = ReadFileTool {
            scope: disk_scope(&temp),
        };
        let error = reader
            .read(&HashMap::from([(
                "path".into(),
                json!("workspace/local/external/reference.md"),
            )]))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("escapes the tool scope"));
        let reader = ReadFileTool {
            scope: restricted_disk_scope(&temp),
        };
        let error = reader
            .read(&HashMap::from([(
                "path".into(),
                json!("workspace/local/private.md"),
            )]))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("packet scope"));
    }

    #[test]
    fn a_workspace_snapshot_sees_every_visible_file_except_the_harness_own() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        let root = scope.root.as_ref().clone();
        for (path, text) in [
            ("notes.md", "notes\n"),
            ("src/lib.rs", "pub fn f() {}\n"),
            ("traces/run.jsonl", "{}\n"),
            ("ignored.log", "x\n"),
            (".gitignore", "*.log\n"),
            ("throughput.jsonl", "{}\n"),
        ] {
            let full = root.join(path);
            temp.create_dir_all(full.parent().unwrap()).unwrap();
            temp.write(full, text).unwrap();
        }
        let snapshot = scope
            .workspace_snapshot(&[root.join("traces"), root.join("throughput.jsonl")])
            .unwrap();
        assert_eq!(
            snapshot.keys().map(String::as_str).collect::<Vec<_>>(),
            [".gitignore", "notes.md", "src/lib.rs"]
        );
        // Shell-mutation sensing still keeps only files that need validation.
        let sensed = scope.shell_mutation_snapshot().unwrap();
        assert!(sensed.contains_key("src/lib.rs"));
        assert!(!sensed.contains_key("notes.md") && !sensed.contains_key(".gitignore"));
        let ignore = scope.workspace_ignore().unwrap();
        let mut capped = BTreeMap::new();
        let error = collect_snapshot(
            &scope,
            &root,
            &ignore,
            &SnapshotFilter {
                include: &|_| true,
                excluded: &[],
                max_files: Some(2),
            },
            &mut capped,
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "more than 2 files; changes not tracked");
    }

    #[tokio::test]
    async fn model_run_commands_are_observed_and_declared_probes_are_not() {
        let temp = MemoryProject::new();
        temp.commands.on("true", |_| Reply::exit(0));
        temp.commands.on("exit 3", |_| Reply::exit(3));
        let scope = scope(&temp);
        let tool = ShellCommandTool {
            scope: scope.clone(),
        };
        tool.shell(&HashMap::from([("command".to_string(), json!("true"))]))
            .await
            .unwrap();
        tool.shell_declared_probe("check", "true").await.unwrap();
        tool.shell(&HashMap::from([("command".to_string(), json!("exit 3"))]))
            .await
            .unwrap();
        assert_eq!(
            scope.observed_commands(),
            [
                ObservedCommand {
                    command: "true".into(),
                    exit_code: Some(0)
                },
                ObservedCommand {
                    command: "exit 3".into(),
                    exit_code: Some(3)
                },
            ]
        );
    }

    /// The run report's unchecked paths are the pending evidence paths:
    /// source files written since the last passing check.
    #[test]
    fn source_writes_stay_unchecked_until_a_passing_check() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        scope
            .note_write_intent(&[scope.root.join("src/lib.rs"), scope.root.join("README.md")])
            .unwrap();
        let pending = |scope: &ToolScope| {
            scope
                .runtime_state_snapshot()
                .pending_evidence_paths
                .into_keys()
                .collect::<Vec<_>>()
        };
        assert_eq!(pending(&scope), ["src/lib.rs"]);
        scope.note_validation_probe();
        assert!(pending(&scope).is_empty());
    }

    #[tokio::test]
    async fn generated_python_cache_does_not_count_as_shell_mutation() {
        let temp = MemoryProject::new();
        temp.commands.on(
            "mkdir -p __pycache__ && printf generated > __pycache__/run.pyc",
            |shell| {
                shell.write("__pycache__/run.pyc", "generated");
                Reply::exit(0)
            },
        );
        let scope = scope(&temp);
        temp.write(temp.path().join("run.py"), "value = 1\n")
            .unwrap();
        let tool = ShellCommandTool {
            scope: scope.clone(),
        };

        let result = tool
            .shell(&HashMap::from([(
                "command".to_string(),
                json!("mkdir -p __pycache__ && printf generated > __pycache__/run.pyc"),
            )]))
            .await
            .unwrap();

        assert!(temp.is_dir(temp.path().join("__pycache__")));
        assert_eq!(result["shell_mutation_sensed"], false);
        assert_eq!(result["shell_mutation_paths"], json!([]));
        assert_eq!(scope.policy_snapshot().total_write_operations, 0);
        let trace = scope.trace.recorded_jsonl();
        assert!(!trace.contains("agent.stage.first_source_mutation"));
        assert!(!trace.contains("agent.stage.first_post_validation_repair_action"));
    }

    #[tokio::test]
    async fn gitignored_shell_artifact_does_not_count_as_mutation() {
        let temp = MemoryProject::new();
        temp.commands
            .on("printf generated > generated.log", |shell| {
                shell.write("generated.log", "generated");
                Reply::exit(0)
            });
        let scope = scope(&temp);
        temp.write(temp.path().join(".gitignore"), "generated.log\n")
            .unwrap();
        let tool = ShellCommandTool {
            scope: scope.clone(),
        };

        let result = tool
            .shell(&HashMap::from([(
                "command".to_string(),
                json!("printf generated > generated.log"),
            )]))
            .await
            .unwrap();

        assert!(temp.is_file(temp.path().join("generated.log")));
        assert_eq!(result["shell_mutation_sensed"], false);
        assert_eq!(result["shell_mutation_paths"], json!([]));
        assert_eq!(scope.policy_snapshot().total_write_operations, 0);
    }

    #[tokio::test]
    async fn malformed_gitignore_can_be_repaired_through_write_file() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        temp.write(temp.path().join(".gitignore"), "[unterminated\n")
            .unwrap();
        let writer = WriteFileTool { scope };

        writer
            .write(&HashMap::from([
                ("path".to_string(), json!(".gitignore")),
                ("content".to_string(), json!("target/\n")),
            ]))
            .await
            .unwrap();

        assert_eq!(
            temp.read_to_string(temp.path().join(".gitignore")).unwrap(),
            "target/\n"
        );
    }

    #[test]
    fn restricted_scope_hides_sibling_tasks_from_tree() {
        let temp = MemoryProject::new();
        let scope = restricted_scope(&temp);
        temp.create_dir_all(temp.path().join("workspace/src"))
            .unwrap();
        temp.write(temp.path().join("task.md"), "broad task")
            .unwrap();
        temp.write(temp.path().join("task-model-first.md"), "narrow task")
            .unwrap();
        temp.write(temp.path().join("notes.md"), "notes").unwrap();
        temp.write(temp.path().join("workspace/src/lib.rs"), "lib")
            .unwrap();

        let tool = ListTreeTool { scope };
        let result = tool.list(&HashMap::new()).unwrap();
        let entries = result["entries"].as_array().unwrap();
        let paths = entries
            .iter()
            .map(|entry| entry["path"].as_str().unwrap())
            .collect::<Vec<_>>();

        assert!(paths.contains(&"task-model-first.md"));
        assert!(paths.contains(&"workspace"));
        assert!(paths.contains(&"workspace/src/lib.rs"));
        assert!(!paths.contains(&"task.md"));
        assert!(!paths.contains(&"notes.md"));
    }

    #[test]
    fn restricted_scope_denies_direct_sibling_reads_and_writes() {
        let temp = MemoryProject::new();
        let scope = restricted_scope(&temp);
        temp.create_dir_all(temp.path().join("workspace")).unwrap();
        temp.write(temp.path().join("task.md"), "broad task")
            .unwrap();
        let sibling = scope.resolve_existing_or_new("task.md").unwrap();
        let workspace = scope.resolve_existing_or_new("workspace/lib.rs").unwrap();

        assert!(scope.check_read(&sibling).is_err());
        assert!(scope.check_write(&sibling).is_err());
        assert!(scope.check_write(&workspace).is_ok());
    }

    #[test]
    fn restricted_shell_defaults_to_writable_workspace() {
        let temp = MemoryProject::new();
        let scope = restricted_scope(&temp);
        temp.create_dir_all(temp.path().join("workspace")).unwrap();

        let cwd = scope.resolve_shell_cwd(None).unwrap();

        assert_eq!(scope.relative_display(&cwd), "workspace");
    }

    #[test]
    fn resolves_shell_cwd_root_aliases_inside_tool_root() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        temp.create_dir_all(temp.path().join("src")).unwrap();

        let slash = scope.resolve_shell_cwd(Some("/")).unwrap();
        let absolute_root = scope
            .resolve_shell_cwd(Some(temp.path().to_str().unwrap()))
            .unwrap();
        let absolute_child = scope
            .resolve_shell_cwd(Some(temp.path().join("src").to_str().unwrap()))
            .unwrap();

        assert_eq!(slash, *scope.root);
        assert_eq!(absolute_root, *scope.root);
        assert_eq!(scope.relative_display(&absolute_child), "src");
    }

    #[test]
    fn repeated_writes_do_not_require_a_shell_checkpoint() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        let source_path = scope.root.join("src/main.rs");
        for _ in 0..10 {
            assert!(
                scope
                    .note_write_intent(std::slice::from_ref(&source_path))
                    .is_ok()
            );
        }
        let trace = scope.trace.recorded_jsonl();
        assert!(!trace.contains("agent.write_budget.exhausted"));
        assert_eq!(scope.policy_snapshot().total_write_operations, 10);
    }

    #[test]
    fn tracks_writes_since_last_shell_probe() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        let source_path = scope.root.join("src/main.rs");

        assert_eq!(scope.policy_snapshot().writes_since_shell_probe, 0);
        assert_eq!(scope.policy_snapshot().total_tool_calls, 0);
        scope
            .note_write_intent(std::slice::from_ref(&source_path))
            .unwrap();
        scope.note_tool_call();
        let dirty = scope.policy_snapshot();
        assert_eq!(dirty.total_tool_calls, 1);
        assert_eq!(dirty.writes_since_shell_probe, 1);
        assert_eq!(dirty.writes_since_shell_probe_paths["src/main.rs"], 1);
        assert!(dirty.validation_required_after_write);
        assert_eq!(dirty.total_write_operations, 1);
        assert_eq!(dirty.total_shell_probes, 0);

        scope.note_validation_probe();
        let clean = scope.policy_snapshot();
        assert_eq!(clean.writes_since_shell_probe, 0);
        assert!(clean.writes_since_shell_probe_paths.is_empty());
        assert!(!clean.validation_required_after_write);
        assert_eq!(clean.total_write_operations, 1);
        assert_eq!(clean.total_shell_probes, 1);
    }

    #[test]
    fn docs_only_writes_do_not_require_validation_after_probe() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        let readme_path = scope.root.join("README.md");

        scope
            .note_write_intent(std::slice::from_ref(&readme_path))
            .unwrap();
        let snapshot = scope.policy_snapshot();

        assert_eq!(snapshot.writes_since_shell_probe, 1);
        assert_eq!(snapshot.writes_since_shell_probe_paths["README.md"], 1);
        assert!(!snapshot.validation_required_after_write);
    }

    // `command_family` and `failure_details` moved to
    // `crate::profile::coding` in Slice 3, along with their unit tests.

    #[test]
    fn summarizes_generic_failure_text() {
        assert_eq!(
            failure_summary("", " \nerror[E0425]: cannot find value `x`\nnext"),
            "error[E0425]: cannot find value `x`"
        );
    }

    #[tokio::test]
    async fn failed_validation_probe_activates_repair_state() {
        let temp = MemoryProject::new();
        temp.commands
            .on("cargo test --manifest-path missing/Cargo.toml", |_| {
                Reply::exit(101)
                    .stderr("error: manifest path `missing/Cargo.toml` does not exist\n")
            });
        let scope = scope(&temp);
        let tool = ShellCommandTool {
            scope: scope.clone(),
        };
        let result = tool
            .shell_declared_probe(
                "cargo-test",
                "cargo test --manifest-path missing/Cargo.toml",
            )
            .await
            .unwrap();
        let snapshot = scope.policy_snapshot();
        let repair = snapshot.validation_repair.unwrap();

        assert_eq!(result["validation_probe"], true);
        assert_eq!(result["success"], false);
        assert_eq!(repair.command, "probe:cargo-test");
        assert_eq!(repair.command_family, "declared_command_probe");
        assert_eq!(repair.repeated_command_family_count, 1);
        assert!(!repair.failure_text.is_empty());
    }

    #[tokio::test]
    async fn failed_pending_validation_does_not_restrict_repair_writes() {
        let temp = MemoryProject::new();
        temp.commands
            .on("cargo check --manifest-path missing/Cargo.toml", |_| {
                Reply::exit(101)
                    .stderr("error: manifest path `missing/Cargo.toml` does not exist\n")
            });
        let scope = scope(&temp);
        let source_path = scope.root.join("src/lib.rs");
        for _ in 0..3 {
            scope
                .note_write_intent(std::slice::from_ref(&source_path))
                .unwrap();
        }
        let tool = ShellCommandTool {
            scope: scope.clone(),
        };

        let result = tool
            .shell_declared_probe(
                "cargo-check",
                "cargo check --manifest-path missing/Cargo.toml",
            )
            .await
            .unwrap();

        assert_eq!(result["validation_probe"], true);
        assert_eq!(result["success"], false);
        assert_eq!(
            result["validation_probe_clears_pending_source_writes"],
            false
        );
        assert!(scope.policy_snapshot().validation_required_after_write);
        scope
            .note_write_intent(std::slice::from_ref(&source_path))
            .unwrap();
        scope
            .note_write_intent(std::slice::from_ref(&source_path))
            .unwrap();
        let trace = scope.trace.recorded_jsonl();

        assert!(!trace.contains("agent.validation.repair_write_allowance"));
        assert!(scope.policy_snapshot().validation_required_after_write);
    }

    #[tokio::test]
    async fn traces_validation_probe_observation() {
        let temp = MemoryProject::new();
        temp.commands
            .on("cargo check --manifest-path missing/Cargo.toml", |_| {
                Reply::exit(101)
                    .stderr("error: manifest path `missing/Cargo.toml` does not exist\n")
            });
        let scope = scope(&temp);
        scope
            .note_write_intent(std::slice::from_ref(&scope.root.join("src/lib.rs")))
            .unwrap();
        let tool = ShellCommandTool {
            scope: scope.clone(),
        };
        tool.shell_declared_probe(
            "cargo-check",
            "cargo check --manifest-path missing/Cargo.toml",
        )
        .await
        .unwrap();

        let trace = scope.trace.recorded_jsonl();

        assert!(trace.contains("\"kind\":\"agent.validation_probe.observed\""));
        assert!(trace.contains("\"command_family\":\"declared_command_probe\""));
        assert!(trace.contains("\"success\":false"));
        assert!(trace.contains("\"had_pending_source_writes\":true"));
        assert!(trace.contains("\"cleared_pending_source_writes\":false"));
        assert!(trace.contains("\"src/lib.rs\":1"));
        assert!(scope.policy_snapshot().validation_required_after_write);
    }

    #[tokio::test]
    async fn traces_structured_phases_only_for_exact_declared_probe_command() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        let command = r#"printf 'HARNESS_PROBE_EVENT\t{"phase":"ready","workers":2}\n'"#;
        temp.commands.on(command, |_| {
            Reply::exit(0).stdout("HARNESS_PROBE_EVENT\t{\"phase\":\"ready\",\"workers\":2}\n")
        });
        scope
            .configure_probes(vec![Probe::command("synchronized", command)])
            .unwrap();
        let tool = ShellCommandTool {
            scope: scope.clone(),
        };

        tool.shell(&HashMap::from([("command".to_string(), json!(command))]))
            .await
            .unwrap();

        let trace = scope.trace.recorded_jsonl();
        assert!(trace.contains("\"kind\":\"agent.validation_probe.phase_observed\""));
        assert!(trace.contains("\"probe_id\":\"synchronized\""));
        assert!(trace.contains("\"phase\":\"ready\""));
        assert!(trace.contains("\"workers\":2"));
    }

    #[tokio::test]
    async fn command_probe_executes_registered_effect_by_id_without_returning_command() {
        let temp = MemoryProject::new();

        let scope = scope(&temp);
        let command = r#"printf 'exact registered bytes\n' > effect.txt; printf 'HARNESS_PROBE_EVENT\t{"phase":"passed"}\n'"#;
        temp.commands.on(command, |shell| {
            shell.write("effect.txt", "exact registered bytes\n");
            Reply::exit(0).stdout("HARNESS_PROBE_EVENT\t{\"phase\":\"passed\"}\n")
        });
        scope
            .configure_probes(vec![Probe::command("registered-effect", command)])
            .unwrap();

        let result = scope.execute_probe("registered-effect").await.unwrap();
        let serialized = serde_json::to_string(&result).unwrap();
        let trace = scope.trace.recorded_jsonl();

        assert_eq!(
            temp.read_to_string(temp.path().join("effect.txt")).unwrap(),
            "exact registered bytes\n"
        );
        assert_eq!(result["probe_id"], "registered-effect");
        assert_eq!(result["command"], "probe:registered-effect");
        assert_eq!(result["success"], true);
        assert!(!serialized.contains(command));
        assert!(trace.contains("\"probe_id\":\"registered-effect\""));
        assert!(trace.contains("\"phase\":\"passed\""));
    }

    #[tokio::test]
    async fn failed_command_probe_enters_repair_and_fresh_rerun_can_pass() {
        let temp = MemoryProject::new();
        let scope = scope(&temp);
        let command = "test -f repaired.txt";
        temp.commands.on(command, |shell| {
            Reply::exit(i32::from(shell.read("repaired.txt").is_none()))
        });
        scope
            .configure_probes(vec![Probe::command("repairable", command)])
            .unwrap();

        let failed = scope.execute_probe("repairable").await.unwrap();
        assert_eq!(failed["success"], false);
        assert_eq!(failed["repair_required"]["command"], "probe:repairable");
        assert_eq!(
            failed["repair_required"]["command_family"],
            "declared_command_probe"
        );
        let repair = scope.policy_snapshot().validation_repair.unwrap();
        assert_eq!(repair.command, "probe:repairable");
        assert_eq!(repair.command_family, "declared_command_probe");

        temp.write(temp.path().join("repaired.txt"), "ready\n")
            .unwrap();
        let passed = scope.execute_probe("repairable").await.unwrap();
        assert_eq!(passed["success"], true);
        assert!(scope.policy_snapshot().validation_repair.is_none());
        assert_eq!(scope.policy_snapshot().total_shell_probes, 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "integration: a real shell, named pipes and process groups"]
    async fn timed_out_declared_probe_kills_descendant_process_group() {
        assert_timeout_kills_descendants(Some("timeout-probe")).await;
    }

    #[cfg(unix)]
    async fn assert_timeout_kills_descendants(declared: Option<&str>) {
        use std::io::{BufRead, Read};
        let temp = tempfile::tempdir().unwrap();
        for name in ["events", "control"] {
            assert!(
                std::process::Command::new("mkfifo")
                    .arg(temp.path().join(name))
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let mut control_pipe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(temp.path().join("control"))
            .unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
        let events = temp.path().join("events");
        let reader = std::thread::spawn(move || {
            let mut input = std::io::BufReader::new(std::fs::File::open(events).unwrap());
            let mut ready = String::new();
            input.read_line(&mut ready).unwrap();
            ready_tx.send(ready).unwrap();
            let mut tail = String::new();
            input.read_to_string(&mut tail).unwrap();
            closed_tx.send(tail).unwrap();
        });
        let tool = ShellCommandTool {
            scope: disk_scope(&temp),
        };
        let args = HashMap::from([
            (
                "command".to_string(),
                json!(
                    "(exec 3>events; printf 'descendant-ready\n' >&3; read -r release < control; printf late > late.txt) & wait"
                ),
            ),
            ("timeout_secs".to_string(), json!(1)),
        ]);
        let clock = Arc::new(crate::test_clock::Clock::default());
        crate::test_clock::ACTIVE
            .scope(clock.clone(), async {
                let control = async {
                    assert_eq!(ready_rx.await.unwrap(), "descendant-ready\n");
                    assert_eq!(clock.requested(), [Duration::from_secs(1)]);
                    clock.advance(Duration::from_millis(999));
                    tokio::task::yield_now().await;
                    assert!(!temp.path().join("late.txt").exists());
                    clock.advance(Duration::from_millis(1));
                };
                let (result, ()) = tokio::join!(tool.shell_effect(&args, declared), control);
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("timed out after 1s")
                );
            })
            .await;
        // Release any survivor so a broken group kill fails on its marker
        // instead of leaving a test blocked on EOF.
        std::io::Write::write_all(&mut control_pipe, b"release\n").unwrap();
        assert_eq!(closed_rx.await.unwrap(), "");
        reader.join().unwrap();
        assert!(!temp.path().join("late.txt").exists());
    }

    #[tokio::test]
    async fn ignores_structured_phase_markers_from_undeclared_commands() {
        let temp = MemoryProject::new();
        let command = r#"printf 'HARNESS_PROBE_EVENT\t{"phase":"forged"}\n'"#;
        temp.commands.on(command, |_| {
            Reply::exit(0).stdout("HARNESS_PROBE_EVENT\t{\"phase\":\"forged\"}\n")
        });
        let scope = scope(&temp);
        scope
            .configure_probes(vec![Probe::command("declared", "printf declared")])
            .unwrap();
        let tool = ShellCommandTool {
            scope: scope.clone(),
        };

        tool.shell(&HashMap::from([("command".to_string(), json!(command))]))
            .await
            .unwrap();

        let trace = scope.trace.recorded_jsonl();
        assert!(!trace.contains("agent.validation_probe.phase_observed"));
        assert!(!trace.contains("agent.validation_probe.phase_invalid"));
    }

    #[tokio::test]
    async fn successful_validation_probe_clears_pending_source_writes() {
        let temp = MemoryProject::new();
        temp.commands.on("cargo check --help", |_| Reply::exit(0));
        let scope = scope(&temp);
        temp.create_dir_all(temp.path().join("src")).unwrap();
        temp.write(
            temp.path().join("Cargo.toml"),
            "[package]\nname = \"successful-probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        temp.write(
            temp.path().join("src/lib.rs"),
            "pub fn value() -> i32 { 1 }\n",
        )
        .unwrap();
        scope
            .note_write_intent(std::slice::from_ref(&scope.root.join("src/lib.rs")))
            .unwrap();
        let tool = ShellCommandTool {
            scope: scope.clone(),
        };
        let result = tool
            .shell_declared_probe("cargo-check", "cargo check --help")
            .await
            .unwrap();

        let trace = scope.trace.recorded_jsonl();

        assert_eq!(result["validation_probe"], true);
        assert_eq!(result["success"], true);
        assert_eq!(
            result["validation_probe_clears_pending_source_writes"],
            true
        );
        assert!(trace.contains("\"cleared_pending_source_writes\":true"));
        assert!(!scope.policy_snapshot().validation_required_after_write);
    }

    #[tokio::test]
    async fn validation_repair_tracks_read_targets() {
        let temp = MemoryProject::new();
        temp.commands
            .on("cargo clippy --manifest-path missing/Cargo.toml", |_| {
                Reply::exit(101)
                    .stderr("error: manifest path `missing/Cargo.toml` does not exist\n")
            });
        let scope = scope(&temp);
        temp.create_dir_all(temp.path().join("src")).unwrap();
        temp.write(temp.path().join("src/main.rs"), "fn main() {}\n")
            .unwrap();

        let shell = ShellCommandTool {
            scope: scope.clone(),
        };
        shell
            .shell_declared_probe(
                "cargo-clippy",
                "cargo clippy --manifest-path missing/Cargo.toml",
            )
            .await
            .unwrap();

        let reader = ReadFileTool {
            scope: scope.clone(),
        };
        reader
            .read(&HashMap::from([("path".to_string(), json!("src/main.rs"))]))
            .await
            .unwrap();

        let snapshot = scope.policy_snapshot();
        assert_eq!(snapshot.validation_repair_read_paths["src/main.rs"], 1);
    }

    #[tokio::test]
    async fn model_authored_shell_does_not_change_validation_state() {
        let temp = MemoryProject::new();
        temp.commands
            .on("echo test", |_| Reply::exit(0).stdout("test\n"));
        let scope = scope(&temp);
        scope
            .note_write_intent(std::slice::from_ref(&scope.root.join("src/main.rs")))
            .unwrap();
        let tool = ShellCommandTool {
            scope: scope.clone(),
        };
        let mut args = HashMap::new();
        args.insert("command".to_string(), json!("echo test"));
        let result = tool.shell(&args).await.unwrap();

        assert_eq!(result["validation_probe"], false);
        assert!(result.get("operational_check").is_none());
        assert_eq!(scope.policy_snapshot().writes_since_shell_probe, 1);
        assert_eq!(scope.policy_snapshot().total_shell_probes, 0);
        assert!(!scope.runtime_state_snapshot().terminal_readiness);
    }

    #[tokio::test]
    async fn no_probe_contract_completion_does_not_depend_on_shell_status() {
        let temp = MemoryProject::new();
        temp.commands.on("exit 1", |_| Reply::exit(1));
        let scope = scope(&temp);
        scope.configure_probes(Vec::new()).unwrap();
        assert!(scope.runtime_state_snapshot().terminal_readiness);
        scope
            .note_write_intent(std::slice::from_ref(&scope.root.join("src/main.rs")))
            .unwrap();
        assert!(scope.runtime_state_snapshot().terminal_readiness);
        let tool = ShellCommandTool {
            scope: scope.clone(),
        };

        let result = tool
            .shell(&HashMap::from([("command".to_string(), json!("exit 1"))]))
            .await
            .unwrap();

        assert_eq!(result["success"], false);
        assert!(result.get("operational_check").is_none());
        assert_eq!(scope.policy_snapshot().total_shell_probes, 0);
        assert!(scope.runtime_state_snapshot().terminal_readiness);
    }

    #[tokio::test]
    async fn model_authored_test_named_shell_command_is_observation_only() {
        let temp = MemoryProject::new();
        temp.commands
            .on("printf 'pytest 8.0\\n' | grep pytest", |_| {
                Reply::exit(0).stdout("pytest 8.0\n")
            });
        let scope = scope(&temp);
        let tool = ShellCommandTool {
            scope: scope.clone(),
        };

        let result = tool
            .shell(&HashMap::from([(
                "command".to_string(),
                json!("printf 'pytest 8.0\\n' | grep pytest"),
            )]))
            .await
            .unwrap();

        assert_eq!(result["success"], true);
        assert_eq!(result["validation_probe"], false);
        assert_eq!(scope.policy_snapshot().total_shell_probes, 0);
        let trace = scope.trace.recorded_jsonl();
        assert!(!trace.contains("\"kind\":\"agent.validation_probe.observed\""));
    }

    #[tokio::test]
    async fn validation_probe_is_allowed_while_validation_is_pending() {
        let temp = MemoryProject::new();
        temp.commands.on("cargo test", |_| Reply::exit(0));
        let scope = scope(&temp);
        temp.create_dir_all(temp.path().join("src")).unwrap();
        temp.write(
            temp.path().join("Cargo.toml"),
            "[package]\nname = \"pending-validation\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        temp.write(
            temp.path().join("src/lib.rs"),
            "pub fn value() -> i32 { 1 }\n",
        )
        .unwrap();
        scope
            .note_write_intent(std::slice::from_ref(&scope.root.join("src/lib.rs")))
            .unwrap();
        let tool = ShellCommandTool {
            scope: scope.clone(),
        };

        let result = tool
            .shell_declared_probe("cargo-test", "cargo test")
            .await
            .unwrap();

        assert_eq!(result["validation_probe"], true);
        assert_eq!(result["success"], true);
        assert_eq!(scope.policy_snapshot().total_shell_probes, 1);
    }

    #[tokio::test]
    async fn source_mutating_shell_command_counts_as_write() {
        let temp = MemoryProject::new();
        temp.commands.on(
            "printf 'pub fn value() -> i32 { 2 }\\n' > src/lib.rs",
            |shell| {
                shell.write("src/lib.rs", "pub fn value() -> i32 { 2 }\n");
                Reply::exit(0)
            },
        );
        let scope = scope(&temp);
        temp.create_dir_all(temp.path().join("src")).unwrap();
        temp.write(
            temp.path().join("src/lib.rs"),
            "pub fn value() -> i32 { 1 }\n",
        )
        .unwrap();
        let tool = ShellCommandTool {
            scope: scope.clone(),
        };
        let mut args = HashMap::new();
        args.insert(
            "command".to_string(),
            json!("printf 'pub fn value() -> i32 { 2 }\\n' > src/lib.rs"),
        );

        let result = tool.shell(&args).await.unwrap();
        let snapshot = scope.policy_snapshot();

        assert_eq!(result["validation_probe"], false);
        assert_eq!(result["success"], true);
        assert_eq!(result["shell_mutation_sensed"], true);
        assert_eq!(result["shell_mutation_paths"], json!(["src/lib.rs"]));
        assert_eq!(snapshot.total_write_operations, 1);
        assert_eq!(snapshot.writes_since_shell_probe, 1);
        assert_eq!(snapshot.writes_since_shell_probe_paths["src/lib.rs"], 1);
        assert!(snapshot.validation_required_after_write);
    }

    #[tokio::test]
    async fn recursive_root_scope_senses_shell_mutations() {
        let temp = MemoryProject::new();
        temp.commands.on("printf 'print(1)\n' > run.py", |shell| {
            shell.write("run.py", "print(1)\n");
            Reply::exit(0)
        });
        let scope = recursive_root_scope(&temp);
        let tool = ShellCommandTool {
            scope: scope.clone(),
        };
        let args = HashMap::from([("command".to_string(), json!("printf 'print(1)\n' > run.py"))]);

        let result = tool.shell(&args).await.unwrap();

        assert_eq!(result["shell_mutation_sensed"], true);
        assert_eq!(result["shell_mutation_paths"], json!(["run.py"]));
        assert!(scope.policy_snapshot().validation_required_after_write);
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "integration: a real shell, named pipes and process groups"]
    async fn timed_out_shell_command_kills_descendant_process_group() {
        assert_timeout_kills_descendants(None).await;
    }

    #[tokio::test]
    async fn mutating_validation_probe_counts_as_write_after_probe_reset() {
        let temp = MemoryProject::new();
        temp.commands.on("cargo fmt", |shell| {
            shell.write("src/lib.rs", "pub fn value() -> i32 {\n    1\n}\n");
            Reply::exit(0)
        });
        let scope = scope(&temp);
        temp.create_dir_all(temp.path().join("src")).unwrap();
        temp.write(
            temp.path().join("Cargo.toml"),
            "[package]\nname = \"formatter-probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        temp.write(temp.path().join("src/lib.rs"), "pub fn value()->i32{1}\n")
            .unwrap();
        let tool = ShellCommandTool {
            scope: scope.clone(),
        };
        let result = tool
            .shell_declared_probe("cargo-fmt", "cargo fmt")
            .await
            .unwrap();
        let snapshot = scope.policy_snapshot();

        assert_eq!(result["validation_probe"], true);
        assert_eq!(result["success"], true);
        assert_eq!(result["shell_mutation_sensed"], true);
        assert_eq!(result["shell_mutation_paths"], json!(["src/lib.rs"]));
        assert_eq!(snapshot.total_shell_probes, 1);
        assert_eq!(snapshot.total_write_operations, 1);
        assert_eq!(snapshot.writes_since_shell_probe, 1);
        assert_eq!(snapshot.writes_since_shell_probe_paths["src/lib.rs"], 1);
        assert!(snapshot.validation_required_after_write);
    }

    #[tokio::test]
    async fn tool_payload_measurement_tracks_cumulative_bytes() {
        let temp = MemoryProject::new();
        temp.commands
            .on("printf measured", |_| Reply::exit(0).stdout("measured"));
        let scope = scope(&temp);
        let tool = ShellCommandTool {
            scope: scope.clone(),
        };
        let mut args = HashMap::new();
        args.insert("command".to_string(), json!("printf measured"));

        tool.run(&args, &ToolRunCtx::default()).await.unwrap();
        let snapshot = scope.policy_snapshot();
        let trace = scope.trace.recorded_jsonl();

        assert!(snapshot.total_tool_result_chars > 0);
        assert!(snapshot.total_tool_result_estimated_tokens > 0);
        assert_eq!(
            snapshot.max_tool_result_kind,
            Some("tool.shell_command".to_string())
        );
        assert!(snapshot.tool_result_chars_by_kind["tool.shell_command"] > 0);
        assert!(trace.contains("\"kind\":\"tool.payload.measured\""));
        assert!(trace.contains("\"kind\":\"tool.shell_command\""));
    }

    #[tokio::test]
    async fn shell_commands_ask_for_pipefail_and_their_own_process_group() {
        let temp = MemoryProject::new();
        temp.commands.on("false | true", |call| {
            let text = call.request.args.last().unwrap().to_str().unwrap();
            assert_eq!(text, format!("{PIPEFAIL_PREAMBLE}false | true"));
            assert!(call.request.process_group);
            Reply::exit(1)
        });
        let tool = ShellCommandTool {
            scope: scope(&temp),
        };
        let args = HashMap::from([("command".to_string(), json!("false | true"))]);
        let result = tool.shell(&args).await.unwrap();

        assert_eq!(result["success"], false);
    }

    #[tokio::test]
    async fn a_shell_command_times_out_at_its_limit_and_not_before() {
        for declared in [None, Some("timeout-probe")] {
            let temp = MemoryProject::new();
            temp.commands.on("sleep 9", |_| Reply::never());
            let tool = ShellCommandTool {
                scope: scope(&temp),
            };
            let args = HashMap::from([
                ("command".to_string(), json!("sleep 9")),
                ("timeout_secs".to_string(), json!(1)),
            ]);
            let clock = Arc::new(crate::test_clock::Clock::default());
            crate::test_clock::ACTIVE
                .scope(clock.clone(), async {
                    let waiting = tool.shell_effect(&args, declared);
                    tokio::pin!(waiting);
                    tokio::select! {
                        biased;
                        _ = &mut waiting => panic!("finished without time passing"),
                        () = clock.wait_for(Duration::from_secs(1)) => {}
                    }
                    clock.advance(Duration::from_millis(999));
                    assert!(futures::poll!(&mut waiting).is_pending());
                    clock.advance(Duration::from_millis(1));
                    let error = waiting.await.unwrap_err();
                    assert_eq!(error.to_string(), "command timed out after 1s");
                })
                .await;
        }
    }

    #[tokio::test]
    #[ignore = "integration: a real shell"]
    async fn shell_command_uses_pipefail() {
        let temp = tempfile::tempdir().unwrap();
        let tool = ShellCommandTool {
            scope: disk_scope(&temp),
        };
        let mut args = HashMap::new();
        args.insert("command".to_string(), json!("false | true"));
        let result = tool.shell(&args).await.unwrap();

        assert_eq!(result["success"], false);
    }

    #[tokio::test]
    #[ignore = "integration: a real shell and PATH"]
    async fn shell_preserves_inherited_path() {
        let temp = tempfile::tempdir().unwrap();
        let tool = ShellCommandTool {
            scope: disk_scope(&temp),
        };
        let expected = std::env::var("PATH").unwrap();
        let result = tool
            .shell(&HashMap::from([(
                "command".to_string(),
                json!("printf '%s' \"$PATH\""),
            )]))
            .await
            .unwrap();
        assert_eq!(result["status"], 0);
        assert_eq!(result["stdout"], expected);
    }
}
