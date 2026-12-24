use crate::acceptance_ledger::{
    AcceptanceLedgerSnapshot, AcceptanceLedgerSpec, AcceptanceLedgerState,
};
use crate::contract::{FileAssertion, Probe};
use crate::profile::{DomainProfile, ProfileRef, ToolCapability};
use crate::project_io::{
    CommandFailure, CommandRequest, DirectoryEntry, FileInfo, PIPEFAIL_PREAMBLE, ProjectFiles,
    ProjectIo,
};
use crate::run_report::{MAX_SNAPSHOT_FILES, ObservedCommand};
use crate::runtime::{
    MutationSource, RuntimeDecision, RuntimeEvent, RuntimePolicy, RuntimeState,
    SuccessfulValidation, ValidationRepair,
};
use crate::sha256::sha256_hex;
#[cfg(test)]
use crate::test_clock::timeout;
use crate::trace::TraceRecorder;
use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use mojentic::llm::tools::{FunctionDescriptor, LlmTool, ToolDescriptor, ToolRunCtx};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::BufRead;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;
use tokio::time::Duration;
#[cfg(not(test))]
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

const MAX_CAPTURED_OUTPUT_BYTES: usize = 20_000;
const DEFAULT_READ_MAX_BYTES: usize = 20_000;
const DEFAULT_TREE_MAX_DEPTH: usize = 4;
const DEFAULT_TREE_MAX_ENTRIES: usize = 200;
const DEFAULT_SHELL_TIMEOUT_SECS: u64 = 300;
const MAX_SHELL_TIMEOUT_SECS: u64 = 1800;
const PATCH_TIMEOUT_SECS: u64 = 300;
const APPROX_CHARS_PER_TOKEN: usize = 4;
const MAX_SHELL_MUTATION_HASH_BYTES: u64 = 2_000_000;
const DECLARED_PROBE_EVENT_PREFIX: &str = "HARNESS_PROBE_EVENT\t";
const MAX_DECLARED_PROBE_PHASE_EVENTS: usize = 64;
const MISMATCH_CONTEXT_BEFORE_BYTES: usize = 16;
const MISMATCH_CONTEXT_AFTER_BYTES: usize = 32;
const MUTATION_RECEIPT_CONTEXT_LINES: usize = 4;
const MUTATION_RECEIPT_MAX_LINES: usize = 40;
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

/// Shared workspace visibility policy for model-facing file tools and
/// mutation sensing. Rules are reloaded per operation so a newly-created
/// `.gitignore` takes effect immediately.
struct WorkspaceIgnore {
    gitignore: Gitignore,
}

#[derive(Debug)]
struct PathRule {
    path: PathBuf,
    recursive: bool,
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

#[derive(Debug, Clone)]
pub struct SubmitAcceptanceEvidenceTool {
    scope: ToolScope,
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
    scope: ToolScope,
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
        self.scope.trace_tool_event("tool.execute_probe", payload);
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

#[derive(Debug, Clone)]
pub struct ReadFileTool {
    scope: ToolScope,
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
        self.scope.trace_tool_event("tool.read_file", payload);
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
    async fn read(&self, args: &HashMap<String, Value>) -> Result<Value> {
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
    scope: ToolScope,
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
        self.scope.trace_tool_event("tool.list_tree", payload);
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
    fn list(&self, args: &HashMap<String, Value>) -> Result<Value> {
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

struct TreeCollectContext<'a> {
    scope: &'a ToolScope,
    max_depth: usize,
    max_entries: usize,
    include_hidden: bool,
    ignore: WorkspaceIgnore,
}

/// A directory's children in path order.
fn sorted_children(files: &dyn ProjectFiles, dir: &Path) -> Result<Vec<DirectoryEntry>> {
    let mut children = files
        .list(dir)
        .with_context(|| format!("reading directory {}", dir.display()))?
        .into_iter()
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("collecting directory {}", dir.display()))?;
    children.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(children)
}

fn collect_tree(
    context: &mut TreeCollectContext<'_>,
    dir: &Path,
    depth: usize,
    entries: &mut Vec<Value>,
    truncated: &mut bool,
) -> Result<()> {
    if depth > context.max_depth || entries.len() >= context.max_entries {
        *truncated = true;
        return Ok(());
    }
    let children = sorted_children(context.scope.files(), dir)?;
    for child in children {
        if entries.len() >= context.max_entries {
            *truncated = true;
            return Ok(());
        }
        let name = child.path.file_name().unwrap_or_default().to_string_lossy();
        if !context.include_hidden && name.starts_with('.') {
            continue;
        }
        let path = child.path;
        let metadata = child
            .info
            .with_context(|| format!("reading metadata {}", path.display()))?;
        if context
            .ignore
            .is_ignored(context.scope, &path, metadata.is_dir())?
        {
            continue;
        }
        if !context.scope.is_read_allowed_by_scope(&path) {
            continue;
        }
        let kind = if metadata.is_dir() {
            "dir"
        } else if metadata.is_file() {
            "file"
        } else {
            "other"
        };
        entries.push(json!({
            "path": context.scope.relative_display(&path),
            "kind": kind,
            "depth": depth,
            "size_bytes": if metadata.is_file() { Some(metadata.len) } else { None },
        }));
        if metadata.is_dir() && depth < context.max_depth {
            collect_tree(context, &path, depth + 1, entries, truncated)?;
        }
    }
    Ok(())
}

fn load_gitignore(files: &dyn ProjectFiles, root: &Path) -> Result<Gitignore> {
    let path = root.join(".gitignore");
    let content = if files.is_file(&path) {
        files
            .read(&path)
            .map_err(|error| anyhow!("loading {0}: {0}: {error}", path.display()))?
    } else {
        Vec::new()
    };
    parse_gitignore(root, &path, &content)
}

/// Rules from the text of the ignore file at `path`, as
/// `GitignoreBuilder::add` reads them from disk: a byte order mark is
/// skipped, and every bad line is reported with its number.
fn parse_gitignore(root: &Path, path: &Path, content: &[u8]) -> Result<Gitignore> {
    let mut builder = GitignoreBuilder::new(root);
    let mut problems = Vec::new();
    for (index, line) in content.lines().enumerate() {
        let added = line.map_err(|error| error.to_string()).and_then(|line| {
            let line = if index == 0 {
                line.trim_start_matches('\u{feff}')
            } else {
                &line
            };
            builder
                .add_line(Some(path.to_path_buf()), line)
                .map(drop)
                .map_err(|error| error.to_string())
        });
        if let Err(problem) = added {
            problems.push(format!("{}: line {}: {problem}", path.display(), index + 1));
        }
    }
    if !problems.is_empty() {
        bail!("loading {}: {}", path.display(), problems.join("\n"));
    }
    builder
        .build()
        .with_context(|| format!("loading gitignore rules from {}", root.display()))
}

impl WorkspaceIgnore {
    fn load(files: &dyn ProjectFiles, root: &Path) -> Result<Self> {
        Ok(Self {
            gitignore: load_gitignore(files, root)?,
        })
    }

    fn is_ignored(&self, scope: &ToolScope, path: &Path, is_dir: bool) -> Result<bool> {
        let relative = scope.relative_path(path)?;
        if relative == Path::new(".") || relative == Path::new(".gitignore") {
            return Ok(false);
        }

        let components = relative
            .components()
            .filter_map(|component| match component {
                Component::Normal(name) => Some(name),
                _ => None,
            })
            .collect::<Vec<_>>();
        let directory_components = if is_dir {
            components.as_slice()
        } else {
            &components[..components.len().saturating_sub(1)]
        };
        if directory_components
            .iter()
            .any(|name| scope.profile().is_ignored_dir(&name.to_string_lossy()))
        {
            return Ok(true);
        }

        let mut ancestor = PathBuf::new();
        for name in directory_components {
            ancestor.push(name);
            if self
                .gitignore
                .matched(scope.root.join(&ancestor), true)
                .is_ignore()
            {
                return Ok(true);
            }
        }

        Ok(self.gitignore.matched(path, is_dir).is_ignore())
    }
}

/// Which visible files a snapshot keeps.
struct SnapshotFilter<'a> {
    /// Keep a file by its project-relative path.
    include: &'a dyn Fn(&str) -> bool,
    /// Absolute paths (files or directories) to skip entirely.
    excluded: &'a [PathBuf],
    /// Stop with an error beyond this many kept files.
    max_files: Option<usize>,
}

fn collect_snapshot(
    scope: &ToolScope,
    dir: &Path,
    ignore: &WorkspaceIgnore,
    filter: &SnapshotFilter<'_>,
    snapshot: &mut BTreeMap<String, FileFingerprint>,
) -> Result<()> {
    let children = sorted_children(scope.files(), dir)?;
    for child in children {
        let path = child.path;
        if filter
            .excluded
            .iter()
            .any(|excluded| path.starts_with(excluded))
        {
            continue;
        }
        let metadata = child
            .info
            .with_context(|| format!("reading metadata {}", path.display()))?;
        if ignore.is_ignored(scope, &path, metadata.is_dir())? {
            continue;
        }
        if !scope.is_read_allowed_by_scope(&path) {
            continue;
        }
        if metadata.is_dir() {
            collect_snapshot(scope, &path, ignore, filter, snapshot)?;
        } else if metadata.is_file() {
            let relative = scope.relative_display(&path);
            if (filter.include)(&relative) {
                if let Some(max) = filter.max_files
                    && snapshot.len() >= max
                {
                    bail!("more than {max} files; changes not tracked");
                }
                snapshot.insert(relative, file_fingerprint(scope.files(), &path, &metadata)?);
            }
        }
    }
    Ok(())
}

fn file_fingerprint(
    files: &dyn ProjectFiles,
    path: &Path,
    metadata: &FileInfo,
) -> Result<FileFingerprint> {
    let modified_nanos = metadata
        .modified
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos());
    let content_hash = if metadata.len <= MAX_SHELL_MUTATION_HASH_BYTES {
        let bytes = files
            .read(path)
            .with_context(|| format!("hashing {}", path.display()))?;
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut hasher);
        Some(hasher.finish())
    } else {
        None
    };
    Ok(FileFingerprint {
        len: metadata.len,
        modified_nanos,
        content_hash,
    })
}

fn changed_shell_mutation_paths(
    before: &BTreeMap<String, FileFingerprint>,
    after: &BTreeMap<String, FileFingerprint>,
) -> Vec<String> {
    let mut paths = before.keys().chain(after.keys()).collect::<Vec<_>>();
    paths.sort();
    paths.dedup();
    paths
        .into_iter()
        .filter(|path| before.get(*path) != after.get(*path))
        .cloned()
        .collect()
}

#[derive(Debug, Clone)]
pub struct WriteFileTool {
    scope: ToolScope,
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
        self.scope.trace_tool_event("tool.write_file", payload);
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
    async fn write(&self, args: &HashMap<String, Value>) -> Result<Value> {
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

fn mutation_receipt(before: Option<&str>, after: &str, mutation_epoch: usize) -> Value {
    let before_lines = before.map(|content| content.lines().collect::<Vec<_>>());
    let after_lines = after.lines().collect::<Vec<_>>();
    let (start_line, end_line) = changed_line_range(before_lines.as_deref(), &after_lines);
    let view_start = start_line
        .saturating_sub(MUTATION_RECEIPT_CONTEXT_LINES)
        .max(1);
    let view_end = end_line
        .saturating_add(MUTATION_RECEIPT_CONTEXT_LINES)
        .min(after_lines.len().max(1));
    json!({
        "mutation_epoch": mutation_epoch,
        "after_sha256": sha256_hex(after.as_bytes()),
        "total_lines": after_lines.len(),
        "changed_range": {
            "line_start": start_line,
            "line_end": end_line,
        },
        "after_view": numbered_line_view(&after_lines, view_start, view_end),
        "after_view_range": {
            "line_start": view_start,
            "line_end": view_end,
        },
        "line_format": "<absolute line>|<file content>",
    })
}

fn changed_line_range(before: Option<&[&str]>, after: &[&str]) -> (usize, usize) {
    let Some(before) = before else {
        return (1, after.len().clamp(1, MUTATION_RECEIPT_MAX_LINES));
    };
    let prefix = before
        .iter()
        .zip(after)
        .take_while(|(left, right)| left == right)
        .count();
    let suffix = before[prefix..]
        .iter()
        .rev()
        .zip(after[prefix..].iter().rev())
        .take_while(|(left, right)| left == right)
        .count();
    let start = prefix.saturating_add(1);
    let end = after.len().saturating_sub(suffix).max(start);
    (start, end.min(start + MUTATION_RECEIPT_MAX_LINES - 1))
}

fn numbered_line_view(lines: &[&str], start_line: usize, end_line: usize) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let start_line = start_line.clamp(1, lines.len());
    let end_line = end_line.clamp(start_line, lines.len());
    let width = end_line.to_string().len();
    (start_line..=end_line)
        .map(|line_number| {
            format!(
                "{line_number:>width$}|{}\n",
                lines[line_number - 1],
                width = width
            )
        })
        .collect()
}

#[derive(Debug, Clone)]
pub struct EditFileTool {
    scope: ToolScope,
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
        self.scope.trace_tool_event("tool.edit_file", payload);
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
    async fn edit(&self, args: &HashMap<String, Value>) -> Result<Value> {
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

/// Apply `edits` to `original` in order, each seeing the ones before it.
/// Returns the edited text and a summary of each edit. Any edit that does not
/// apply rejects them all.
fn apply_text_edits(original: &str, edits: &[Value]) -> Result<(String, Vec<Value>)> {
    let mut content = original.to_owned();
    let mut applied = Vec::new();

    for (index, edit) in edits.iter().enumerate() {
        let object = edit
            .as_object()
            .with_context(|| format!("edits[{index}] must be an object"))?;
        let kind = required_edit_str(object, index, "kind")?;
        let before_edit_len = content.len();
        let summary = match kind {
            "replace_exact" => {
                let old = required_edit_str(object, index, "old")?;
                if old.is_empty() {
                    bail!("edits[{index}].old must not be empty");
                }
                let new = required_edit_str(object, index, "new")?;
                let matches = content.match_indices(old).count();
                match matches {
                    0 => bail!("edits[{index}] replace_exact found no match"),
                    1 => {
                        content = content.replacen(old, new, 1);
                    }
                    count => {
                        bail!("edits[{index}] replace_exact is ambiguous: matched {count} times")
                    }
                }
                json!({
                    "index": index,
                    "kind": kind,
                    "match_count": matches,
                    "old_bytes": old.len(),
                    "new_bytes": new.len(),
                    "bytes_delta": content.len() as isize - before_edit_len as isize,
                })
            }
            "insert_before" | "insert_after" => {
                let anchor = required_edit_str(object, index, "anchor")?;
                if anchor.is_empty() {
                    bail!("edits[{index}].anchor must not be empty");
                }
                let text = required_edit_str(object, index, "text")?;
                let matches = content.match_indices(anchor).count();
                match matches {
                    0 => bail!("edits[{index}] {kind} found no anchor match"),
                    1 => {
                        let offset = content
                            .find(anchor)
                            .expect("exactly one match implies find succeeds");
                        let insertion =
                            line_aware_insertion(&content, offset, anchor.len(), kind, text);
                        content.insert_str(insertion.offset, &insertion.text);
                    }
                    count => bail!("edits[{index}] {kind} is ambiguous: matched {count} times"),
                }
                json!({
                    "index": index,
                    "kind": kind,
                    "match_count": matches,
                    "anchor_bytes": anchor.len(),
                    "inserted_bytes": text.len(),
                    "normalized_inserted_bytes": content.len() - before_edit_len,
                    "line_boundary_normalized": content.len() - before_edit_len != text.len(),
                    "bytes_delta": content.len() as isize - before_edit_len as isize,
                })
            }
            "replace_lines" => {
                let new = required_edit_str(object, index, "new")?;
                let start_line = required_edit_u64(object, index, "start_line")?;
                let end_line = required_edit_u64(object, index, "end_line")?;
                let (start_index, end_index, selected) =
                    selected_line_range(&content, start_line, end_line, index)?;
                verify_expected_context(object, index, &selected)?;
                let mut lines = split_lines_preserving_newlines(&content);
                lines.splice(start_index..end_index, [new.to_string()]);
                content = lines.concat();
                json!({
                    "index": index,
                    "kind": kind,
                    "start_line": start_line,
                    "end_line": end_line,
                    "old_bytes": selected.len(),
                    "new_bytes": new.len(),
                    "bytes_delta": content.len() as isize - before_edit_len as isize,
                })
            }
            "replace_between" => {
                let start_anchor = required_edit_str(object, index, "start_anchor")?;
                if start_anchor.is_empty() {
                    bail!("edits[{index}].start_anchor must not be empty");
                }
                let end_anchor = required_edit_str(object, index, "end_anchor")?;
                if end_anchor.is_empty() {
                    bail!("edits[{index}].end_anchor must not be empty");
                }
                let new = required_edit_str(object, index, "new")?;
                let include_start = optional_edit_bool(object, "include_start").unwrap_or(true);
                let include_end = optional_edit_bool(object, "include_end").unwrap_or(false);
                let start_matches = content.match_indices(start_anchor).count();
                let end_matches = content.match_indices(end_anchor).count();
                if start_matches == 0 {
                    bail!("edits[{index}] replace_between found no start_anchor match");
                }
                if start_matches > 1 {
                    bail!(
                        "edits[{index}] replace_between start_anchor is ambiguous: matched {start_matches} times"
                    );
                }
                if end_matches == 0 {
                    bail!("edits[{index}] replace_between found no end_anchor match");
                }
                if end_matches > 1 {
                    bail!(
                        "edits[{index}] replace_between end_anchor is ambiguous: matched {end_matches} times"
                    );
                }
                let start_offset = content
                    .find(start_anchor)
                    .expect("exactly one start match implies find succeeds");
                let end_offset = content
                    .find(end_anchor)
                    .expect("exactly one end match implies find succeeds");
                let start_anchor_end = start_offset + start_anchor.len();
                let end_anchor_end = end_offset + end_anchor.len();
                if end_offset < start_anchor_end {
                    bail!(
                        "edits[{index}] replace_between end_anchor must occur after start_anchor"
                    );
                }
                let replace_start = if include_start {
                    start_offset
                } else {
                    start_anchor_end
                };
                let replace_end = if include_end {
                    end_anchor_end
                } else {
                    end_offset
                };
                if replace_end < replace_start {
                    bail!("edits[{index}] replace_between selected an inverted range");
                }
                let selected = content[replace_start..replace_end].to_string();
                verify_expected_context(object, index, &selected)?;
                let start_line = line_number_at_byte(&content, replace_start);
                let end_line = line_number_at_byte(&content, replace_end);
                let normalized = line_aware_replace_between_replacement(
                    &content,
                    replace_end,
                    include_end,
                    &selected,
                    new,
                );
                content.replace_range(replace_start..replace_end, &normalized.text);
                let boundary_offset = replace_start + normalized.text.len();
                let boundary_preview =
                    (!include_end).then(|| boundary_preview_around_byte(&content, boundary_offset));
                json!({
                    "index": index,
                    "kind": kind,
                    "start_anchor_bytes": start_anchor.len(),
                    "end_anchor_bytes": end_anchor.len(),
                    "include_start": include_start,
                    "include_end": include_end,
                    "start_line": start_line,
                    "end_line": end_line,
                    "old_bytes": selected.len(),
                    "new_bytes": new.len(),
                    "normalized_new_bytes": normalized.text.len(),
                    "line_boundary_normalized": normalized.line_boundary_normalized,
                    "boundary_preview": boundary_preview,
                    "bytes_delta": content.len() as isize - before_edit_len as isize,
                })
            }
            "delete_lines" => {
                let start_line = required_edit_u64(object, index, "start_line")?;
                let end_line = required_edit_u64(object, index, "end_line")?;
                let (start_index, end_index, selected) =
                    selected_line_range(&content, start_line, end_line, index)?;
                verify_expected_context(object, index, &selected)?;
                let mut lines = split_lines_preserving_newlines(&content);
                lines.drain(start_index..end_index);
                content = lines.concat();
                json!({
                    "index": index,
                    "kind": kind,
                    "start_line": start_line,
                    "end_line": end_line,
                    "deleted_bytes": selected.len(),
                    "bytes_delta": content.len() as isize - before_edit_len as isize,
                })
            }
            other => bail!("edits[{index}].kind is unsupported: {other}"),
        };
        applied.push(summary);
    }
    Ok((content, applied))
}

#[derive(Debug, Clone)]
pub struct ReplaceFileLinesTool {
    scope: ToolScope,
}

#[derive(Debug, Clone)]
struct AtomicLineRangeBatchCall {
    call_index: usize,
    tool_name: String,
    arguments: HashMap<String, Value>,
}

#[derive(Debug)]
struct AtomicLineRangeBatchResult {
    call_index: usize,
    ok: bool,
    content: String,
}

#[derive(Debug)]
struct PreparedLineRangeEdit {
    call_index: usize,
    tool_name: String,
    start_line: u64,
    end_line: u64,
    start_index: usize,
    end_index: usize,
    replacement: String,
    normalized: NormalizedReplacement,
    position: Option<String>,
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
    scope: ToolScope,
}

#[derive(Debug, Clone)]
pub struct UnifiedLineEditTool {
    scope: ToolScope,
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
        self.scope.trace_tool_event("tool.edit_file", payload);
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
    async fn edit(&self, args: &HashMap<String, Value>) -> Result<Value> {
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

    async fn create(&self, args: &HashMap<String, Value>) -> Result<Value> {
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
    async fn insert(&self, args: &HashMap<String, Value>) -> Result<Value> {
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
    async fn replace(&self, args: &HashMap<String, Value>) -> Result<Value> {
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

async fn run_atomic_line_range_batch(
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

/// Resolve every call against the same original text. Any call that does not
/// apply, or that overlaps another, rejects them all.
fn plan_line_edits(
    original: &str,
    calls: &[AtomicLineRangeBatchCall],
) -> Result<Vec<PreparedLineRangeEdit>> {
    let mut edits = Vec::with_capacity(calls.len());
    for call in calls {
        verify_optional_file_hash(&call.arguments, original)?;
        match call.tool_name.as_str() {
            "replace_file_lines" => {
                let start_line = required_u64(&call.arguments, "start_line")?;
                let end_line = required_u64(&call.arguments, "end_line")?;
                let replacement = call
                    .arguments
                    .get("replacement")
                    .and_then(Value::as_str)
                    .context("missing required string argument \"replacement\"")?
                    .to_string();
                let (start_index, end_index, selected) =
                    selected_line_range(original, start_line, end_line, call.call_index)?;
                edits.push(PreparedLineRangeEdit {
                    call_index: call.call_index,
                    tool_name: call.tool_name.clone(),
                    start_line,
                    end_line,
                    start_index,
                    end_index,
                    normalized: line_range_replacement(&selected, &replacement),
                    replacement,
                    position: None,
                });
            }
            "insert_file_lines" => {
                let anchor_line = required_u64(&call.arguments, "anchor_line")?;
                let position = required_str(&call.arguments, "position")?;
                if !matches!(position, "before" | "after") {
                    bail!("position must be \"before\" or \"after\"");
                }
                let insertion = call
                    .arguments
                    .get("content")
                    .and_then(Value::as_str)
                    .context("missing required string argument \"content\"")?
                    .to_string();
                if insertion.is_empty() {
                    bail!("insert_file_lines content must not be empty");
                }
                let lines = split_lines_preserving_newlines(original);
                let anchor_index = usize::try_from(anchor_line.saturating_sub(1))
                    .context("anchor_line does not fit this platform")?;
                if anchor_index >= lines.len() {
                    bail!(
                        "insert_file_lines anchor_line {anchor_line} exceeds file length {}",
                        lines.len()
                    );
                }
                let insertion_index = if position == "before" {
                    anchor_index
                } else {
                    anchor_index + 1
                };
                let normalized =
                    line_range_insertion(original, &lines, insertion_index, &insertion);
                edits.push(PreparedLineRangeEdit {
                    call_index: call.call_index,
                    tool_name: call.tool_name.clone(),
                    start_line: anchor_line,
                    end_line: anchor_line,
                    start_index: insertion_index,
                    end_index: insertion_index,
                    replacement: insertion,
                    normalized,
                    position: Some(position.to_string()),
                });
            }
            "edit_file" => {
                let operation = required_str(&call.arguments, "operation")?;
                match operation {
                    "replace" => {
                        let start_line = required_u64(&call.arguments, "line")?;
                        let end_line = call
                            .arguments
                            .get("end_line")
                            .and_then(Value::as_u64)
                            .unwrap_or(start_line);
                        let replacement = call
                            .arguments
                            .get("content")
                            .and_then(Value::as_str)
                            .context("missing required string argument \"content\"")?
                            .to_string();
                        let (start_index, end_index, selected) =
                            selected_line_range(original, start_line, end_line, call.call_index)?;
                        edits.push(PreparedLineRangeEdit {
                            call_index: call.call_index,
                            tool_name: call.tool_name.clone(),
                            start_line,
                            end_line,
                            start_index,
                            end_index,
                            normalized: line_range_replacement(&selected, &replacement),
                            replacement,
                            position: None,
                        });
                    }
                    "insert_before" | "insert_after" => {
                        let anchor_line = required_u64(&call.arguments, "line")?;
                        let insertion = call
                            .arguments
                            .get("content")
                            .and_then(Value::as_str)
                            .context("missing required string argument \"content\"")?
                            .to_string();
                        if insertion.is_empty() {
                            bail!("edit_file insertion content must not be empty");
                        }
                        let lines = split_lines_preserving_newlines(original);
                        let anchor_index = usize::try_from(anchor_line.saturating_sub(1))
                            .context("line does not fit this platform")?;
                        if anchor_index >= lines.len() {
                            bail!(
                                "edit_file line {anchor_line} exceeds file length {}",
                                lines.len()
                            );
                        }
                        let insertion_index = if operation == "insert_before" {
                            anchor_index
                        } else {
                            anchor_index + 1
                        };
                        let normalized =
                            line_range_insertion(original, &lines, insertion_index, &insertion);
                        edits.push(PreparedLineRangeEdit {
                            call_index: call.call_index,
                            tool_name: call.tool_name.clone(),
                            start_line: anchor_line,
                            end_line: anchor_line,
                            start_index: insertion_index,
                            end_index: insertion_index,
                            replacement: insertion,
                            normalized,
                            position: Some(operation.to_string()),
                        });
                    }
                    "create" => bail!(
                        "edit_file create cannot be combined with other edits to the same path"
                    ),
                    other => bail!("edit_file operation is unsupported: {other}"),
                }
            }
            other => bail!("unsupported atomic line-mutation tool {other:?}"),
        }
    }
    let mut ranges = edits
        .iter()
        .map(|edit| (edit.start_index, edit.end_index, edit.call_index))
        .collect::<Vec<_>>();
    ranges.sort_by_key(|range| range.0);
    for pair in ranges.windows(2) {
        let left = pair[0];
        let right = pair[1];
        if line_mutation_ranges_overlap(left.0, left.1, right.0, right.1) {
            bail!(
                "atomic line-mutation batch has overlapping calls {} and {}; no mutation occurred",
                left.2,
                right.2
            );
        }
    }
    Ok(edits)
}

/// Last line first, so an applied edit never moves one still to come.
fn in_application_order(edits: &[PreparedLineRangeEdit]) -> Vec<&PreparedLineRangeEdit> {
    let mut ordered = edits.iter().collect::<Vec<_>>();
    ordered.sort_by_key(|edit| std::cmp::Reverse(edit.start_index));
    ordered
}

/// Apply planned edits, whose line indices all refer to `original`.
fn splice_line_edits(original: &str, edits: &[PreparedLineRangeEdit]) -> String {
    let mut lines = split_lines_preserving_newlines(original);
    for edit in in_application_order(edits) {
        lines.splice(
            edit.start_index..edit.end_index,
            [edit.normalized.text.clone()],
        );
    }
    lines.concat()
}

fn line_mutation_ranges_overlap(
    left_start: usize,
    left_end: usize,
    right_start: usize,
    right_end: usize,
) -> bool {
    let left_is_insertion = left_start == left_end;
    let right_is_insertion = right_start == right_end;
    match (left_is_insertion, right_is_insertion) {
        (true, true) => left_start == right_start,
        (true, false) => left_start >= right_start && left_start < right_end,
        (false, true) => right_start >= left_start && right_start < left_end,
        (false, false) => left_start < right_end && right_start < left_end,
    }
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

fn line_range_insertion(
    original: &str,
    lines: &[String],
    insertion_index: usize,
    insertion: &str,
) -> NormalizedReplacement {
    let needs_prefix = insertion_index == lines.len()
        && !original.is_empty()
        && !original.ends_with('\n')
        && !insertion.starts_with('\n');
    let needs_suffix = insertion_index < lines.len() && !insertion.ends_with('\n');
    let mut text = String::new();
    if needs_prefix {
        text.push('\n');
    }
    text.push_str(insertion);
    if needs_suffix {
        text.push('\n');
    }
    NormalizedReplacement {
        text,
        line_boundary_normalized: needs_prefix || needs_suffix,
    }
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

fn required_u64(args: &HashMap<String, Value>, key: &str) -> Result<u64> {
    args.get(key)
        .and_then(Value::as_u64)
        .with_context(|| format!("missing required positive integer argument {key:?}"))
}

fn verify_optional_file_hash(args: &HashMap<String, Value>, content: &str) -> Result<()> {
    let Some(expected) = args.get("expected_file_sha256").and_then(Value::as_str) else {
        return Ok(());
    };
    let actual = sha256_hex(content.as_bytes());
    if expected != actual {
        bail!(
            "expected_file_sha256 is stale: expected {expected}, current {actual}; no mutation occurred"
        );
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct ApplyChangeSetTool {
    scope: ToolScope,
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
    async fn apply(&self, args: &HashMap<String, Value>) -> Result<Value> {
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

/// The content one change leaves in its file, given what the file holds now
/// (`None` when it does not exist).
fn planned_content(
    kind: &str,
    object: &serde_json::Map<String, Value>,
    index: usize,
    path_arg: &str,
    before: Option<&str>,
) -> Result<String> {
    match kind {
        "create_file" => {
            if before.is_some() {
                bail!("changes[{index}] create_file target already exists: {path_arg}");
            }
            Ok(required_edit_str(object, index, "content")?.to_string())
        }
        "replace_lines" => {
            let content = before.with_context(|| {
                format!("changes[{index}] replace_lines target does not exist: {path_arg}")
            })?;
            verify_optional_object_file_hash(object, index, content)?;
            let start_line = required_edit_u64(object, index, "start_line")?;
            let end_line = required_edit_u64(object, index, "end_line")?;
            let replacement = required_edit_str(object, index, "replacement")?;
            let (start_index, end_index, _) =
                selected_line_range(content, start_line, end_line, index)?;
            let mut lines = split_lines_preserving_newlines(content);
            lines.splice(start_index..end_index, [replacement.to_string()]);
            Ok(lines.concat())
        }
        other => bail!("changes[{index}].kind is unsupported: {other}"),
    }
}

fn verify_optional_object_file_hash(
    object: &serde_json::Map<String, Value>,
    index: usize,
    content: &str,
) -> Result<()> {
    let Some(expected) = object.get("expected_file_sha256").and_then(Value::as_str) else {
        return Ok(());
    };
    let actual = sha256_hex(content.as_bytes());
    if expected != actual {
        bail!(
            "changes[{index}].expected_file_sha256 is stale: expected {expected}, current {actual}; no mutation occurred"
        );
    }
    Ok(())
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

#[derive(Debug, Clone)]
pub struct PatchFileTool {
    scope: ToolScope,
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
    async fn patch(&self, args: &HashMap<String, Value>) -> Result<Value> {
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

#[derive(Debug, Clone)]
pub struct ShellCommandTool {
    scope: ToolScope,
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
    async fn shell(&self, args: &HashMap<String, Value>) -> Result<Value> {
        self.shell_effect(args, None).await
    }

    async fn shell_declared_probe(&self, probe_id: &str, command: &str) -> Result<Value> {
        self.shell_effect(
            &HashMap::from([("command".to_string(), json!(command))]),
            Some(probe_id),
        )
        .await
    }

    async fn shell_effect(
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

fn required_edit_str<'a>(
    edit: &'a serde_json::Map<String, Value>,
    index: usize,
    key: &str,
) -> Result<&'a str> {
    edit.get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("missing required string argument edits[{index}].{key}"))
}

fn required_edit_u64(
    edit: &serde_json::Map<String, Value>,
    index: usize,
    key: &str,
) -> Result<u64> {
    edit.get(key)
        .and_then(Value::as_u64)
        .filter(|value| *value >= 1)
        .with_context(|| format!("missing required positive integer argument edits[{index}].{key}"))
}

fn optional_edit_bool(edit: &serde_json::Map<String, Value>, key: &str) -> Option<bool> {
    edit.get(key).and_then(Value::as_bool)
}

fn split_lines_preserving_newlines(content: &str) -> Vec<String> {
    if content.is_empty() {
        Vec::new()
    } else {
        content.split_inclusive('\n').map(str::to_string).collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NormalizedInsertion {
    offset: usize,
    text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NormalizedReplacement {
    text: String,
    line_boundary_normalized: bool,
}

fn line_range_replacement(selected: &str, replacement: &str) -> NormalizedReplacement {
    let should_normalize =
        selected.ends_with('\n') && !replacement.is_empty() && !replacement.ends_with('\n');
    let mut text = replacement.to_string();
    if should_normalize {
        text.push('\n');
    }
    NormalizedReplacement {
        text,
        line_boundary_normalized: should_normalize,
    }
}

fn line_aware_insertion(
    content: &str,
    anchor_offset: usize,
    anchor_len: usize,
    kind: &str,
    text: &str,
) -> NormalizedInsertion {
    let anchor_end = anchor_offset + anchor_len;
    let line_start = content[..anchor_offset]
        .rfind('\n')
        .map(|offset| offset + '\n'.len_utf8())
        .unwrap_or(0);
    let line_prefix_before_anchor = &content[line_start..anchor_offset];
    let anchor_at_line_start = anchor_offset == line_start;
    let anchor_at_line_end = anchor_end == content.len() || content[anchor_end..].starts_with('\n');
    let anchor_is_complete_line = anchor_at_line_start && anchor_at_line_end;
    let anchor_is_indented_line_suffix =
        anchor_at_line_end && line_prefix_before_anchor.trim().is_empty();

    if !anchor_is_complete_line && !anchor_is_indented_line_suffix {
        return NormalizedInsertion {
            offset: if kind == "insert_before" {
                anchor_offset
            } else {
                anchor_end
            },
            text: text.to_string(),
        };
    }

    if kind == "insert_after" {
        let offset = if content[anchor_end..].starts_with('\n') {
            anchor_end + '\n'.len_utf8()
        } else {
            anchor_end
        };
        let mut normalized = text.to_string();
        if offset < content.len() && !normalized.ends_with('\n') {
            normalized.push('\n');
        }
        NormalizedInsertion {
            offset,
            text: normalized,
        }
    } else {
        let mut normalized = text.to_string();
        if !normalized.ends_with('\n') {
            normalized.push('\n');
        }
        NormalizedInsertion {
            offset: line_start,
            text: normalized,
        }
    }
}

fn line_aware_replace_between_replacement(
    content: &str,
    replace_end: usize,
    include_end: bool,
    selected: &str,
    new: &str,
) -> NormalizedReplacement {
    let mut text = new.to_string();
    let next_preserved_text = &content[replace_end..];
    let block_replacement = selected.contains('\n') || new.contains('\n');
    let should_normalize = !include_end
        && block_replacement
        && !text.is_empty()
        && !text.ends_with('\n')
        && !next_preserved_text.is_empty()
        && !next_preserved_text.starts_with('\n');
    if should_normalize {
        text.push('\n');
    }
    NormalizedReplacement {
        text,
        line_boundary_normalized: should_normalize,
    }
}

fn boundary_preview_around_byte(content: &str, byte_index: usize) -> Value {
    let lines = split_lines_preserving_newlines(content);
    let mut byte_cursor = 0usize;
    let mut boundary_line_index = lines.len().saturating_sub(1);
    for (index, line) in lines.iter().enumerate() {
        if byte_index <= byte_cursor + line.len() {
            boundary_line_index = index;
            break;
        }
        byte_cursor += line.len();
    }
    let start = boundary_line_index.saturating_sub(2);
    let end = (boundary_line_index + 3).min(lines.len());
    let preview = lines[start..end]
        .iter()
        .enumerate()
        .map(|(offset, line)| {
            json!({
                "line": start + offset + 1,
                "text": line.trim_end_matches('\n'),
            })
        })
        .collect::<Vec<_>>();
    json!({
        "boundary_byte": byte_index,
        "lines": preview,
    })
}

fn line_number_at_byte(content: &str, byte_index: usize) -> usize {
    1 + content[..byte_index]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count()
}

fn selected_line_range(
    content: &str,
    start_line: u64,
    end_line: u64,
    edit_index: usize,
) -> Result<(usize, usize, String)> {
    if end_line < start_line {
        bail!("edits[{edit_index}].end_line must be greater than or equal to start_line");
    }
    let lines = split_lines_preserving_newlines(content);
    let total_lines = lines.len() as u64;
    if start_line > total_lines || end_line > total_lines {
        bail!(
            "edits[{edit_index}] line range {start_line}-{end_line} exceeds file length {total_lines}"
        );
    }
    let start_index = (start_line - 1) as usize;
    let end_index = end_line as usize;
    let selected = lines[start_index..end_index].concat();
    Ok((start_index, end_index, selected))
}

fn verify_expected_context(
    edit: &serde_json::Map<String, Value>,
    index: usize,
    selected: &str,
) -> Result<()> {
    let Some(expected) = edit.get("expected").and_then(Value::as_str) else {
        return Ok(());
    };
    if expected.is_empty() {
        bail!("edits[{index}].expected must not be empty when provided");
    }
    if !selected.contains(expected) {
        bail!("edits[{index}].expected was not found in the selected line range");
    }
    Ok(())
}

fn validate_line_range(line_start: Option<u64>, line_end: Option<u64>) -> Result<()> {
    if let (Some(start), Some(end)) = (line_start, line_end)
        && end < start
    {
        bail!("line_end must be greater than or equal to line_start");
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
struct SelectedLines {
    content: String,
    selected_start: usize,
    selected_end: usize,
    total_lines: usize,
    truncated: bool,
}

fn select_lines(content: &str, line_start: Option<u64>, line_end: Option<u64>) -> SelectedLines {
    let lines = content.lines().collect::<Vec<_>>();
    let total_lines = lines.len();
    if total_lines == 0 {
        return SelectedLines {
            content: String::new(),
            selected_start: 0,
            selected_end: 0,
            total_lines: 0,
            truncated: false,
        };
    }
    let start = line_start.unwrap_or(1).max(1) as usize;
    let end = line_end.unwrap_or(total_lines as u64).max(1) as usize;
    let clamped_start = start.min(total_lines);
    let clamped_end = end.min(total_lines);
    let selected = if clamped_start <= clamped_end {
        lines[(clamped_start - 1)..clamped_end].join("\n")
    } else {
        String::new()
    };
    SelectedLines {
        content: selected,
        selected_start: clamped_start,
        selected_end: clamped_end,
        total_lines,
        truncated: start > 1 || end < total_lines,
    }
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

fn validate_patch_paths(scope: &ToolScope, patch: &str) -> Result<()> {
    for path in patch_paths(scope, patch)? {
        scope.check_write(&path)?;
    }
    Ok(())
}

fn patch_paths(scope: &ToolScope, patch: &str) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for line in patch.lines() {
        let Some(raw) = line
            .strip_prefix("--- ")
            .or_else(|| line.strip_prefix("+++ "))
        else {
            continue;
        };
        let token = raw.split_whitespace().next().unwrap_or_default();
        if token == "/dev/null" {
            continue;
        }
        let relative = token
            .strip_prefix("a/")
            .or_else(|| token.strip_prefix("b/"))
            .unwrap_or(token);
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

fn patch_strip_level(patch: &str) -> u8 {
    for line in patch.lines() {
        if let Some(raw) = line
            .strip_prefix("--- ")
            .or_else(|| line.strip_prefix("+++ "))
        {
            let token = raw.split_whitespace().next().unwrap_or_default();
            if token.starts_with("a/") || token.starts_with("b/") {
                return 1;
            }
        }
        if let Some(raw) = line.strip_prefix("diff --git ")
            && raw.split_whitespace().any(|token| {
                token.starts_with("a/")
                    || token.starts_with("b/")
                    || token.starts_with("\"a/")
                    || token.starts_with("\"b/")
            })
        {
            return 1;
        }
    }
    0
}

fn validate_shell_command(command: &str) -> Result<()> {
    if command.contains('\0') {
        bail!("shell command must not contain a NUL byte");
    }
    Ok(())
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

fn parse_path_rules(values: Vec<String>) -> Result<Vec<PathRule>> {
    values
        .into_iter()
        .map(|value| {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                bail!("packet scope path must not be empty");
            }
            let (raw_path, recursive) = trimmed
                .strip_suffix("/**")
                .map(|path| (path, true))
                .unwrap_or((trimmed, false));
            let path = Path::new(raw_path);
            if path.is_absolute() {
                bail!("packet scope path must be relative: {trimmed}");
            }
            for component in path.components() {
                match component {
                    Component::Normal(_) | Component::CurDir => {}
                    _ => bail!("packet scope path escapes root: {trimmed}"),
                }
            }
            Ok(PathRule {
                path: if raw_path == "." {
                    PathBuf::from(".")
                } else {
                    PathBuf::from(raw_path)
                },
                recursive,
            })
        })
        .collect()
}

impl PathRule {
    fn matches(&self, path: &Path) -> bool {
        if self.recursive {
            self.path == Path::new(".") || path == self.path || path.starts_with(&self.path)
        } else {
            path == self.path
        }
    }

    fn is_descendant_of(&self, path: &Path) -> bool {
        self.path.starts_with(path)
    }
}

#[derive(Debug, PartialEq, Eq)]
struct CapturedOutput {
    content: String,
    truncated: bool,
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

fn estimate_tokens(chars: usize) -> usize {
    chars.div_ceil(APPROX_CHARS_PER_TOKEN)
}

fn to_mojentic_error(error: anyhow::Error) -> mojentic::MojenticError {
    mojentic::MojenticError::ToolError(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_io::memory::{MemoryProject, Reply};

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

    #[test]
    fn chooses_patch_strip_level_from_headers() {
        assert_eq!(
            patch_strip_level(
                "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n"
            ),
            1
        );
        assert_eq!(
            patch_strip_level("--- workspace/src/lib.rs\n+++ workspace/src/lib.rs\n"),
            0
        );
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

    fn text_edits(original: &str, edits: Value) -> (String, Vec<Value>) {
        apply_text_edits(original, edits.as_array().unwrap()).unwrap()
    }

    fn rejected_edits(original: &str, edits: Value) -> String {
        apply_text_edits(original, edits.as_array().unwrap())
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn edit_file_replace_lines_checks_expected_context() {
        let error = rejected_edits(
            "one\ntwo\nthree\n",
            json!([
                {
                    "kind": "replace_lines",
                    "start_line": 2,
                    "end_line": 2,
                    "expected": "missing",
                    "new": "TWO\n"
                }
            ]),
        );
        assert!(error.contains("expected was not found"));
    }

    #[test]
    fn edit_file_supports_line_and_anchor_operations() {
        let (content, _) = text_edits(
            "one\ntwo\nthree\n",
            json!([
                {
                    "kind": "replace_lines",
                    "start_line": 2,
                    "end_line": 2,
                    "expected": "two",
                    "new": "TWO\n"
                },
                {
                    "kind": "insert_after",
                    "anchor": "three\n",
                    "text": "four\n"
                },
                {
                    "kind": "delete_lines",
                    "start_line": 1,
                    "end_line": 1,
                    "expected": "one"
                }
            ]),
        );

        assert_eq!(content, "TWO\nthree\nfour\n");
    }

    #[test]
    fn edit_file_insert_after_complete_line_anchor_starts_next_line() {
        let (content, applied) = text_edits(
            "one\ntwo\nthree\n",
            json!([
                {
                    "kind": "insert_after",
                    "anchor": "two",
                    "text": "inserted"
                }
            ]),
        );

        assert_eq!(content, "one\ntwo\ninserted\nthree\n");
        assert_eq!(applied[0]["line_boundary_normalized"], true);
    }

    #[test]
    fn edit_file_insert_after_indented_line_suffix_anchor_starts_next_line() {
        let (content, applied) = text_edits(
            "pub struct SimulationSummary {\n    pub invaders_remaining: usize,\n    pub steps: usize,\n}\n",
            json!([
                {
                    "kind": "insert_after",
                    "anchor": "pub invaders_remaining: usize,",
                    "text": "    pub projectiles_remaining: usize,"
                }
            ]),
        );

        assert_eq!(
            content,
            "pub struct SimulationSummary {\n    pub invaders_remaining: usize,\n    pub projectiles_remaining: usize,\n    pub steps: usize,\n}\n"
        );
        assert_eq!(applied[0]["line_boundary_normalized"], true);
    }

    #[test]
    fn edit_file_insert_before_complete_line_anchor_ends_inserted_line() {
        let (content, applied) = text_edits(
            "one\ntwo\nthree\n",
            json!([
                {
                    "kind": "insert_before",
                    "anchor": "two",
                    "text": "inserted"
                }
            ]),
        );

        assert_eq!(content, "one\ninserted\ntwo\nthree\n");
        assert_eq!(applied[0]["line_boundary_normalized"], true);
    }

    #[test]
    fn edit_file_insert_before_indented_line_suffix_anchor_uses_line_start() {
        let (content, applied) = text_edits(
            "one\n    two\nthree\n",
            json!([
                {
                    "kind": "insert_before",
                    "anchor": "two",
                    "text": "inserted"
                }
            ]),
        );

        assert_eq!(content, "one\ninserted\n    two\nthree\n");
        assert_eq!(applied[0]["line_boundary_normalized"], true);
    }

    #[test]
    fn edit_file_replace_between_preserves_excluded_end_anchor() {
        let (content, applied) = text_edits(
            "before\nimpl Display {\n    old\n}\n// Tests\nmod tests {}\n",
            json!([
                {
                    "kind": "replace_between",
                    "start_anchor": "impl Display {",
                    "end_anchor": "// Tests",
                    "include_start": true,
                    "include_end": false,
                    "expected": "old",
                    "new": "impl Display {\n    new\n}\n"
                }
            ]),
        );

        assert_eq!(
            content,
            "before\nimpl Display {\n    new\n}\n// Tests\nmod tests {}\n"
        );
        assert_eq!(applied[0]["start_line"], 2);
        assert_eq!(applied[0]["end_line"], 5);
        assert_eq!(applied[0]["line_boundary_normalized"], false);
        assert!(
            applied[0]["boundary_preview"]["lines"]
                .as_array()
                .is_some_and(|lines| lines.iter().any(|line| line["text"] == json!("// Tests")))
        );
    }

    #[test]
    fn edit_file_replace_between_normalizes_preserved_end_anchor_boundary() {
        let (content, applied) = text_edits(
            "before\nimpl std::fmt::Display for SimulationSummary {\n    old\n}\n// \u{2500}\u{2500}\u{2500} Tests\nmod tests {}\n",
            json!([
                {
                    "kind": "replace_between",
                    "start_anchor": "impl std::fmt::Display for SimulationSummary {",
                    "end_anchor": "// \u{2500}\u{2500}\u{2500} Tests",
                    "include_start": true,
                    "include_end": false,
                    "expected": "old",
                    "new": "impl std::fmt::Display for SimulationSummary {\n    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {\n        write!(f, \"ok\")\n    }\n}"
                }
            ]),
        );

        assert_eq!(
            content,
            "before\nimpl std::fmt::Display for SimulationSummary {\n    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {\n        write!(f, \"ok\")\n    }\n}\n// \u{2500}\u{2500}\u{2500} Tests\nmod tests {}\n"
        );
        assert_eq!(applied[0]["line_boundary_normalized"], true);
        assert_eq!(
            applied[0]["normalized_new_bytes"],
            json!("impl std::fmt::Display for SimulationSummary {\n    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {\n        write!(f, \"ok\")\n    }\n}\n".len())
        );
        assert!(
            applied[0]["boundary_preview"]["lines"]
                .as_array()
                .is_some_and(|lines| lines
                    .iter()
                    .any(|line| line["text"] == json!("// \u{2500}\u{2500}\u{2500} Tests")))
        );
    }

    #[test]
    fn edit_file_replace_between_rejects_ambiguous_anchors_without_writing() {
        let original = "start\nold\nend\nstart\nold\nend\n";
        let error = rejected_edits(
            original,
            json!([
                {
                    "kind": "replace_between",
                    "start_anchor": "start",
                    "end_anchor": "end",
                    "new": "replacement\n"
                }
            ]),
        );
        assert!(error.contains("start_anchor is ambiguous"));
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

    fn line_calls(calls: Value) -> Vec<AtomicLineRangeBatchCall> {
        let calls = calls.as_array().unwrap().iter().enumerate();
        calls
            .map(|(call_index, call)| AtomicLineRangeBatchCall {
                call_index,
                tool_name: call[0].as_str().unwrap().to_string(),
                arguments: serde_json::from_value(call[1].clone()).unwrap(),
            })
            .collect()
    }

    /// The text a batch of line edits leaves, or why it was refused.
    fn line_edits(original: &str, calls: Value) -> Result<String, String> {
        plan_line_edits(original, &line_calls(calls))
            .map(|edits| splice_line_edits(original, &edits))
            .map_err(|error| error.to_string())
    }

    #[test]
    fn line_edits_accept_the_first_and_last_lines_and_nothing_beyond() {
        let text = "one\ntwo\nthree\n";
        assert_eq!(
            line_edits(
                text,
                json!([
                    ["edit_file", {"operation": "insert_before", "line": 1, "content": "zero\n"}],
                    ["edit_file", {"operation": "insert_after", "line": 3, "content": "four\n"}],
                ])
            )
            .unwrap(),
            "zero\none\ntwo\nthree\nfour\n"
        );
        assert_eq!(
            line_edits(
                text,
                json!([["replace_file_lines", {"start_line": 1, "end_line": 3, "replacement": "all\n"}]])
            )
            .unwrap(),
            "all\n"
        );
        for beyond in [
            json!([["replace_file_lines", {"start_line": 3, "end_line": 4, "replacement": "x\n"}]]),
            json!([["replace_file_lines", {"start_line": 2, "end_line": 1, "replacement": "x\n"}]]),
            json!([["insert_file_lines", {"anchor_line": 4, "position": "before", "content": "x\n"}]]),
            json!([["edit_file", {"operation": "insert_after", "line": 4, "content": "x\n"}]]),
        ] {
            assert!(line_edits(text, beyond.clone()).is_err(), "{beyond}");
        }
    }

    #[test]
    fn a_mixed_batch_uses_the_original_line_numbers_in_any_call_order() {
        assert_eq!(
            line_edits(
                "one\ntwo\nthree\nfour\n",
                json!([
                    ["edit_file", {"operation": "replace", "line": 1, "content": "ONE\nextra\n"}],
                    ["replace_file_lines", {"start_line": 3, "end_line": 4, "replacement": "END\n"}],
                    ["insert_file_lines", {"anchor_line": 2, "position": "after", "content": "between\n"}],
                ])
            )
            .unwrap_err(),
            "atomic line-mutation batch has overlapping calls 1 and 2; no mutation occurred"
        );
        assert_eq!(
            line_edits(
                "one\ntwo\nthree\nfour\n",
                json!([
                    ["edit_file", {"operation": "replace", "line": 1, "content": "ONE\nextra\n"}],
                    ["replace_file_lines", {"start_line": 4, "end_line": 4, "replacement": "END\n"}],
                    ["insert_file_lines", {"anchor_line": 2, "position": "after", "content": "between\n"}],
                ])
            )
            .unwrap(),
            "ONE\nextra\ntwo\nbetween\nthree\nEND\n"
        );
    }

    #[test]
    fn overlapping_line_edits_are_refused_as_a_batch() {
        let overlap =
            "atomic line-mutation batch has overlapping calls 0 and 1; no mutation occurred";
        for second in [
            json!(["replace_file_lines", {"start_line": 2, "end_line": 3, "replacement": "x\n"}]),
            json!(["insert_file_lines", {"anchor_line": 1, "position": "after", "content": "x\n"}]),
        ] {
            let first = json!(["replace_file_lines", {"start_line": 1, "end_line": 2, "replacement": "y\n"}]);
            assert_eq!(
                line_edits("one\ntwo\nthree\n", json!([first, second])).unwrap_err(),
                overlap
            );
        }
    }

    #[test]
    fn line_edits_check_the_hash_of_the_text_they_were_given() {
        let edit = |hash: &str| {
            line_edits(
                "current\n",
                json!([["edit_file", {
                    "operation": "replace", "line": 1, "content": "new\n",
                    "expected_file_sha256": hash,
                }]]),
            )
        };
        assert_eq!(edit(&sha256_hex(b"current\n")).unwrap(), "new\n");
        let stale = edit(&sha256_hex(b"earlier\n")).unwrap_err();
        assert!(stale.contains("expected_file_sha256 is stale"), "{stale}");
    }

    #[test]
    fn planned_content_creates_only_new_files_and_edits_only_existing_ones() {
        let plan = |kind: &str, change: Value, before: Option<&str>| {
            planned_content(kind, change.as_object().unwrap(), 0, "src/lib.rs", before)
                .map_err(|error| error.to_string())
        };
        let create = json!({"content": "new\n"});
        assert_eq!(plan("create_file", create.clone(), None).unwrap(), "new\n");
        assert_eq!(
            plan("create_file", create, Some("old\n")).unwrap_err(),
            "changes[0] create_file target already exists: src/lib.rs"
        );
        let replace = |hash: &str| json!({"start_line": 2, "end_line": 2, "replacement": "TWO\n", "expected_file_sha256": hash});
        let text = "one\ntwo\nthree\n";
        let current = sha256_hex(text.as_bytes());
        assert_eq!(
            plan("replace_lines", replace(&current), Some(text)).unwrap(),
            "one\nTWO\nthree\n"
        );
        assert_eq!(
            plan("replace_lines", replace(&current), None).unwrap_err(),
            "changes[0] replace_lines target does not exist: src/lib.rs"
        );
        assert!(
            plan("replace_lines", replace(&sha256_hex(b"")), Some(text))
                .unwrap_err()
                .contains("changes[0].expected_file_sha256 is stale")
        );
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
    fn selects_bounded_line_ranges() {
        let selected = select_lines("one\ntwo\nthree\nfour", Some(2), Some(3));
        assert_eq!(selected.content, "two\nthree");
        assert_eq!(selected.selected_start, 2);
        assert_eq!(selected.selected_end, 3);
        assert_eq!(selected.total_lines, 4);
        assert!(selected.truncated);
    }

    #[test]
    fn rejects_inverted_line_ranges() {
        assert!(validate_line_range(Some(10), Some(2)).is_err());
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
    fn shell_timeout_policy_supports_long_local_builds() {
        assert_eq!(DEFAULT_SHELL_TIMEOUT_SECS, 300);
        assert_eq!(MAX_SHELL_TIMEOUT_SECS, 1800);
        assert_eq!(PATCH_TIMEOUT_SECS, 300);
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
