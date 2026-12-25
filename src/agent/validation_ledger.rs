//! Which requested validation commands have passed since the last source
//! change, and how a command is recognized as one of them.

use super::tool_calls::ToolCallRunResult;
use crate::tools::SuccessfulValidationSnapshot;
use serde::Serialize;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(super) struct RequestedValidationLedger {
    #[serde(skip)]
    pub(super) profile: crate::profile::ProfileRef,
    pub(super) generation: usize,
    pub(super) entries: Vec<RequestedValidationEntry>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(super) struct RequestedValidationEntry {
    pub(super) probe_id: Option<String>,
    pub(super) command: String,
    pub(super) status: RequestedValidationStatus,
    pub(super) observed_command: Option<String>,
    pub(super) status_code: Option<i32>,
    pub(super) generation: Option<usize>,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum RequestedValidationStatus {
    Pending,
    Passed,
    Failed,
    Stale,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(super) struct RequestedValidationObservation {
    pub(super) command: String,
    matched_requested_command: Option<String>,
    pub(super) status: RequestedValidationStatus,
    pub(super) status_code: Option<i32>,
    pub(super) generation: usize,
    pub(super) source_mutation: bool,
}

impl RequestedValidationLedger {
    #[cfg(test)]
    pub(super) fn new(commands: Vec<String>) -> Self {
        Self::new_for_profile(commands, crate::profile::ProfileRef::default())
    }

    #[cfg(test)]
    fn new_for_profile(commands: Vec<String>, profile: crate::profile::ProfileRef) -> Self {
        Self {
            profile,
            generation: 0,
            entries: commands
                .into_iter()
                .map(|command| RequestedValidationEntry {
                    probe_id: None,
                    command,
                    status: RequestedValidationStatus::Pending,
                    observed_command: None,
                    status_code: None,
                    generation: None,
                })
                .collect(),
        }
    }

    pub(super) fn new_for_probes(
        probes: &[crate::contract::Probe],
        profile: crate::profile::ProfileRef,
    ) -> Self {
        Self {
            profile,
            generation: 0,
            entries: probes
                .iter()
                .filter(|probe| !probe.command.is_empty())
                .map(|probe| RequestedValidationEntry {
                    probe_id: Some(probe.id.clone()),
                    command: probe.command.clone(),
                    status: RequestedValidationStatus::Pending,
                    observed_command: None,
                    status_code: None,
                    generation: None,
                })
                .collect(),
        }
    }

    pub(super) fn note_source_mutation(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        self.generation += 1;
        for entry in &mut self.entries {
            if entry.status == RequestedValidationStatus::Passed {
                entry.status = RequestedValidationStatus::Stale;
            }
        }
    }

    pub(super) fn observe_tool_result(
        &mut self,
        result: &ToolCallRunResult,
    ) -> Option<RequestedValidationObservation> {
        let value = serde_json::from_str::<serde_json::Value>(&result.content).ok()?;
        let source_mutation = value
            .get("shell_mutation_requires_validation")
            .and_then(serde_json::Value::as_bool)
            == Some(true);
        if source_mutation {
            self.note_source_mutation();
        }
        if value
            .get("validation_probe")
            .and_then(serde_json::Value::as_bool)
            != Some(true)
        {
            return source_mutation.then(|| RequestedValidationObservation {
                command: value
                    .get("command")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("shell command")
                    .to_string(),
                matched_requested_command: None,
                status: RequestedValidationStatus::Stale,
                status_code: value
                    .get("status")
                    .and_then(serde_json::Value::as_i64)
                    .and_then(|status| i32::try_from(status).ok()),
                generation: self.generation,
                source_mutation,
            });
        }

        let command = value
            .get("command")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("validation command")
            .to_string();
        let status_code = value
            .get("status")
            .and_then(serde_json::Value::as_i64)
            .and_then(|status| i32::try_from(status).ok());
        let observed_probe_id = value.get("probe_id").and_then(serde_json::Value::as_str);
        let matched_index = self.entries.iter().position(|entry| {
            observed_probe_id.is_some_and(|probe_id| entry.probe_id.as_deref() == Some(probe_id))
                || validation_matches_requested_command(
                    &command,
                    std::slice::from_ref(&entry.command),
                )
        });
        let Some(index) = matched_index else {
            return Some(RequestedValidationObservation {
                command,
                matched_requested_command: None,
                status: if result.ok && !source_mutation {
                    RequestedValidationStatus::Passed
                } else {
                    RequestedValidationStatus::Failed
                },
                status_code,
                generation: self.generation,
                source_mutation,
            });
        };

        let status = if result.ok
            && value.get("success").and_then(serde_json::Value::as_bool) == Some(true)
            && !source_mutation
        {
            RequestedValidationStatus::Passed
        } else {
            RequestedValidationStatus::Failed
        };
        let matched_requested_command = self.entries[index].command.clone();
        self.entries[index].status = status;
        self.entries[index].observed_command = Some(command.clone());
        self.entries[index].status_code = status_code;
        self.entries[index].generation = Some(self.generation);

        Some(RequestedValidationObservation {
            command,
            matched_requested_command: Some(matched_requested_command),
            status,
            status_code,
            generation: self.generation,
            source_mutation,
        })
    }

    pub(super) fn is_satisfied(&self) -> bool {
        !self.entries.is_empty()
            && self.entries.iter().all(|entry| {
                entry.status == RequestedValidationStatus::Passed
                    && entry.generation == Some(self.generation)
            })
    }

    pub(super) fn latest_successful_validation(&self) -> Option<SuccessfulValidationSnapshot> {
        self.entries
            .iter()
            .rev()
            .find(|entry| {
                entry.status == RequestedValidationStatus::Passed
                    && entry.generation == Some(self.generation)
            })
            .map(|entry| SuccessfulValidationSnapshot {
                command: entry.observed_command.clone().unwrap_or_else(|| {
                    entry
                        .probe_id
                        .as_ref()
                        .map(|probe_id| format!("probe:{probe_id}"))
                        .unwrap_or_else(|| entry.command.clone())
                }),
                command_family: crate::profile::profile_by_ref(&self.profile)
                    .expect("ledger profile was validated at contract resolution")
                    .validation_command_family(&entry.command),
                status: entry.status_code,
                total_shell_probes: 0,
                total_write_operations: self.generation,
            })
    }

    pub(super) fn incomplete_entries(&self) -> Vec<&RequestedValidationEntry> {
        self.entries
            .iter()
            .filter(|entry| {
                entry.status != RequestedValidationStatus::Passed
                    || entry.generation != Some(self.generation)
            })
            .collect()
    }

    /// One line naming each probe or command that has not passed for the
    /// latest source state, for the run outcome.
    pub(super) fn incomplete_account(&self) -> String {
        self.incomplete_entries()
            .into_iter()
            .map(|entry| {
                let status = match entry.status {
                    RequestedValidationStatus::Pending => "missing",
                    RequestedValidationStatus::Passed | RequestedValidationStatus::Stale => "stale",
                    RequestedValidationStatus::Failed => "failed",
                };
                match &entry.probe_id {
                    Some(probe_id) => format!("probe `{probe_id}` {status}"),
                    None => format!("`{}` {status}", entry.command),
                }
            })
            .collect::<Vec<_>>()
            .join("; ")
    }
}

pub(crate) fn validation_matches_requested_command(command: &str, requested: &[String]) -> bool {
    if validation_command_masks_failure(command) {
        return false;
    }
    if requested.is_empty() {
        return true;
    }
    let actual = normalize_validation_command(command);
    requested
        .iter()
        .any(|expected| actual == *expected || actual.starts_with(&format!("{expected} ")))
}

pub(crate) fn validation_command_masks_failure(command: &str) -> bool {
    let spaced = command
        .replace("||", " || ")
        .replace("&&", " && ")
        .replace(';', " ; ");
    let parts = spaced.split_whitespace().collect::<Vec<_>>();
    parts.iter().enumerate().any(|(index, part)| {
        let part = part.to_ascii_lowercase();
        let next = parts.get(index + 1).map(|value| value.to_ascii_lowercase());
        let after_next = parts.get(index + 2).map(|value| value.to_ascii_lowercase());
        match part.as_str() {
            "||" => {
                matches!(next.as_deref(), Some("true" | ":"))
                    || (matches!(next.as_deref(), Some("exit"))
                        && matches!(after_next.as_deref(), Some("0")))
            }
            ";" => {
                matches!(next.as_deref(), Some("true"))
                    || (matches!(next.as_deref(), Some("exit"))
                        && matches!(after_next.as_deref(), Some("0")))
            }
            _ => false,
        }
    })
}

pub(crate) fn normalize_validation_command(command: &str) -> String {
    let command = command
        .split_once('|')
        .map(|(head, _)| head)
        .unwrap_or(command)
        .trim();
    let mut parts = command.split_whitespace().collect::<Vec<_>>();
    while parts.last().is_some_and(|part| {
        matches!(
            *part,
            "2>&1" | "1>&2" | ">/dev/null" | "1>/dev/null" | "2>/dev/null"
        )
    }) {
        parts.pop();
    }
    parts.join(" ")
}

pub(super) fn is_validation_probe_result(result: &ToolCallRunResult) -> bool {
    serde_json::from_str::<serde_json::Value>(&result.content)
        .ok()
        .and_then(|value| {
            value
                .get("validation_probe")
                .and_then(serde_json::Value::as_bool)
        })
        == Some(true)
}

pub(super) fn successful_validation_from_tool_result(
    result: &ToolCallRunResult,
    requested_validation_commands: &[String],
    requested_validation_pending_after_write: bool,
) -> Option<SuccessfulValidationSnapshot> {
    if !result.ok {
        return None;
    }
    let value = serde_json::from_str::<serde_json::Value>(&result.content).ok()?;
    if value
        .get("validation_probe")
        .and_then(serde_json::Value::as_bool)
        != Some(true)
    {
        return None;
    }
    if value.get("success").and_then(serde_json::Value::as_bool) != Some(true) {
        return None;
    }
    let clears_pending_source_writes = value
        .get("validation_probe_clears_pending_source_writes")
        .and_then(serde_json::Value::as_bool)
        == Some(true);
    if requested_validation_commands.is_empty() && !clears_pending_source_writes {
        return None;
    }
    if !requested_validation_commands.is_empty()
        && !clears_pending_source_writes
        && !requested_validation_pending_after_write
    {
        return None;
    }
    if value
        .get("shell_mutation_requires_validation")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        return None;
    }
    let command = value
        .get("command")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("validation command")
        .to_string();
    if !validation_matches_requested_command(&command, requested_validation_commands) {
        return None;
    }
    Some(SuccessfulValidationSnapshot {
        command,
        command_family: value
            .get("command_family")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("validation")
            .to_string(),
        status: value
            .get("status")
            .and_then(serde_json::Value::as_i64)
            .and_then(|status| i32::try_from(status).ok()),
        total_shell_probes: 0,
        total_write_operations: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{ToolPolicySnapshot, ValidationRepairSnapshot};
    use std::collections::BTreeMap;

    #[test]
    fn successful_validation_terminalization_requires_new_passing_validation() {
        let before = repair_policy_snapshot(1, 0, None, BTreeMap::new());
        let mut after = repair_policy_snapshot(1, 1, None, BTreeMap::new());
        after.latest_successful_validation_after_write = Some(SuccessfulValidationSnapshot {
            command: "cargo test focused".to_string(),
            command_family: "cargo test".to_string(),
            status: Some(0),
            total_shell_probes: 1,
            total_write_operations: 1,
        });

        let decision = should_terminalize_after_successful_validation(&before, &after, &[]);

        assert_eq!(
            decision.map(|validation| validation.command),
            Some("cargo test focused".to_string())
        );

        let mut dirty_after = after.clone();
        dirty_after.validation_required_after_write = true;
        assert!(
            should_terminalize_after_successful_validation(&before, &dirty_after, &[]).is_none()
        );

        let mut stale_before = before;
        stale_before.total_shell_probes = 1;
        assert!(
            should_terminalize_after_successful_validation(&stale_before, &after, &[]).is_none()
        );
    }

    #[test]
    fn validation_matching_rejects_masked_success_commands() {
        let requested = vec!["cargo build".to_string()];

        assert!(!validation_matches_requested_command(
            "cargo build 2>&1 || true",
            &requested
        ));
        assert!(!validation_matches_requested_command(
            "cargo build || exit 0",
            &requested
        ));
        assert!(!validation_matches_requested_command(
            "cargo build || :",
            &requested
        ));
        assert!(!validation_matches_requested_command(
            "cargo build ; true",
            &requested
        ));
        assert!(validation_matches_requested_command(
            "cargo build 2>&1",
            &requested
        ));
    }

    #[test]
    fn successful_validation_terminalization_requires_requested_command_match() {
        let before = repair_policy_snapshot(1, 0, None, BTreeMap::new());
        let requested = vec![
            "cargo test test_deterministic_simulation_terminates_and_reports_summary".to_string(),
        ];
        let mut after = repair_policy_snapshot(1, 1, None, BTreeMap::new());
        after.latest_successful_validation_after_write = Some(SuccessfulValidationSnapshot {
            command: "cargo build 2>&1".to_string(),
            command_family: "cargo build".to_string(),
            status: Some(0),
            total_shell_probes: 1,
            total_write_operations: 1,
        });

        assert!(
            should_terminalize_after_successful_validation(&before, &after, &requested).is_none()
        );

        after.latest_successful_validation_after_write = Some(SuccessfulValidationSnapshot {
            command: "cargo test test_deterministic_simulation_terminates_and_reports_summary 2>&1"
                .to_string(),
            command_family: "cargo test".to_string(),
            status: Some(0),
            total_shell_probes: 1,
            total_write_operations: 1,
        });

        assert_eq!(
            should_terminalize_after_successful_validation(&before, &after, &requested)
                .map(|validation| validation.command),
            Some(
                "cargo test test_deterministic_simulation_terminates_and_reports_summary 2>&1"
                    .to_string()
            )
        );
    }

    #[test]
    fn successful_validation_terminalization_rejects_masked_success_commands() {
        let before = repair_policy_snapshot(1, 0, None, BTreeMap::new());
        let requested = vec!["cargo build".to_string()];
        let mut after = repair_policy_snapshot(1, 1, None, BTreeMap::new());
        after.latest_successful_validation_after_write = Some(SuccessfulValidationSnapshot {
            command: "cargo build 2>&1 || true".to_string(),
            command_family: "cargo build".to_string(),
            status: Some(0),
            total_shell_probes: 1,
            total_write_operations: 1,
        });

        assert!(
            should_terminalize_after_successful_validation(&before, &after, &requested).is_none()
        );
    }

    fn repair_policy_snapshot(
        total_write_operations: usize,
        total_shell_probes: usize,
        validation_repair: Option<ValidationRepairSnapshot>,
        validation_repair_read_paths: BTreeMap<String, usize>,
    ) -> ToolPolicySnapshot {
        ToolPolicySnapshot {
            total_tool_calls: 0,
            writes_since_shell_probe: 0,
            writes_since_shell_probe_paths: BTreeMap::new(),
            validation_required_after_write: false,
            total_write_operations,
            total_shell_probes,
            validation_repair,
            validation_repair_read_paths,
            latest_successful_validation_after_write: None,
            patch_fallbacks: vec![],
            total_tool_result_chars: 0,
            total_tool_result_estimated_tokens: 0,
            max_tool_result_chars: 0,
            max_tool_result_estimated_tokens: 0,
            max_tool_result_kind: None,
            tool_result_chars_by_kind: BTreeMap::new(),
        }
    }

    // `requested_validation_parser_extracts_shell_validation_commands` and
    // `requested_validation_parser_ignores_masked_success_commands` moved to
    // `contract.rs` alongside `requested_validation_commands` itself (see
    // GENERALIZATION_PLAN.md Slice 2).

    fn should_terminalize_after_successful_validation(
        before: &ToolPolicySnapshot,
        after: &ToolPolicySnapshot,
        requested_validation_commands: &[String],
    ) -> Option<SuccessfulValidationSnapshot> {
        let validation = after.latest_successful_validation_after_write.as_ref()?;
        if validation.total_shell_probes <= before.total_shell_probes {
            return None;
        }
        if after.validation_required_after_write || after.validation_repair.is_some() {
            return None;
        }
        if !validation_matches_requested_command(&validation.command, requested_validation_commands)
        {
            return None;
        }
        Some(validation.clone())
    }
}
