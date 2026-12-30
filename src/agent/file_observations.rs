//! Replacing repeated file reads in the transcript with one line-numbered view
//! per file and mutation epoch.

use super::context_ledger::{estimate_tokens, message_chars};
use crate::runtime_events as events;
use crate::trace::TraceRecorder;
use anyhow::Result;
use mojentic::llm::models::{LlmMessage, LlmToolCall, MessageRole};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub(crate) const FILE_OBSERVATION_PREFIX: &str = "[harness-consolidated-file-observation]";

/// Call IDs the harness gives the read requests it writes when it
/// consolidates earlier file reads.
pub(crate) const FILE_OBSERVATION_CALL_ID_PREFIX: &str = "harness-file-observation-";
const FILE_OBSERVATION_METADATA_PREFIX: &str = "Metadata: ";
const FILE_OBSERVATION_CONTENT_START: &str = "--- BEGIN LINE-NUMBERED CONTENT ---";
const FILE_OBSERVATION_CONTENT_END: &str = "--- END LINE-NUMBERED CONTENT ---";
const FILE_OBSERVATION_CONTENT_MIN_CHARS: usize = 20_000;
const FILE_OBSERVATION_CONTENT_MAX_CHARS: usize = 120_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FileObservationRange {
    line_start: usize,
    line_end: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FileObservationSegment {
    line_start: usize,
    line_end: usize,
    content: String,
    last_line_complete: bool,
    last_observed_sequence: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FileObservationSegmentMetadata {
    line_start: usize,
    line_end: usize,
    last_line_complete: bool,
    last_observed_sequence: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ConsolidatedFileObservationMetadata {
    schema_version: String,
    path: String,
    epoch: usize,
    source_read_count: usize,
    unique_read_signatures: Vec<String>,
    requested_ranges: Vec<FileObservationRange>,
    historically_observed_ranges: Vec<FileObservationRange>,
    retained_ranges: Vec<FileObservationRange>,
    content_status: String,
    missing_ranges: Vec<FileObservationRange>,
    content_budget_chars: usize,
    total_lines: usize,
    line_number_width: usize,
    segments: Vec<FileObservationSegmentMetadata>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ConsolidatedFileObservation {
    schema_version: String,
    path: String,
    epoch: usize,
    source_read_count: usize,
    unique_read_signatures: Vec<String>,
    #[serde(alias = "reported_ranges")]
    requested_ranges: Vec<FileObservationRange>,
    #[serde(alias = "observed_ranges")]
    historically_observed_ranges: Vec<FileObservationRange>,
    retained_ranges: Vec<FileObservationRange>,
    #[serde(default)]
    content_status: String,
    #[serde(alias = "omitted_ranges")]
    missing_ranges: Vec<FileObservationRange>,
    content_budget_chars: usize,
    total_lines: usize,
    segments: Vec<FileObservationSegment>,
}

#[derive(Debug, Clone)]
struct RawFileObservation {
    path: String,
    content: String,
    line_start: usize,
    line_end: usize,
    total_lines: usize,
    truncated_by_bytes: bool,
    signature: String,
}

#[derive(Debug, Default)]
struct FileObservationAccumulator {
    source_read_count: usize,
    unique_read_signatures: Vec<String>,
    reported_ranges: Vec<FileObservationRange>,
    observed_ranges: Vec<FileObservationRange>,
    total_lines: Option<usize>,
    lines: BTreeMap<usize, (String, bool, usize)>,
    observation_sequence: usize,
    conflict: bool,
}

pub(super) fn coalesce_retained_file_observations(
    messages: &mut Vec<LlmMessage>,
    trace: &TraceRecorder,
    turn: usize,
    llm_call_depth: usize,
    context_window_tokens: usize,
) -> Result<()> {
    let original = std::mem::take(messages);
    let mut output = Vec::with_capacity(original.len());
    let mut epoch_messages = Vec::new();
    let mut epoch = 0;
    let mut index = 0;

    while index < original.len() {
        let span = assistant_tool_exchange_span(&original, index).unwrap_or(1);
        let exchange = &original[index..index + span];
        let mutation_barrier = file_observation_mutation_barrier(exchange);

        if mutation_barrier {
            flush_file_observation_epoch(
                &mut output,
                std::mem::take(&mut epoch_messages),
                epoch,
                trace,
                turn,
                llm_call_depth,
                context_window_tokens,
            )?;
            output.extend(exchange.iter().cloned());
            epoch += 1;
        } else {
            epoch_messages.extend(exchange.iter().cloned());
        }
        index += span;
    }

    flush_file_observation_epoch(
        &mut output,
        epoch_messages,
        epoch,
        trace,
        turn,
        llm_call_depth,
        context_window_tokens,
    )?;
    retain_latest_file_observation_epochs(&mut output, trace, turn, llm_call_depth)?;
    *messages = output;
    Ok(())
}

fn retain_latest_file_observation_epochs(
    messages: &mut Vec<LlmMessage>,
    trace: &TraceRecorder,
    turn: usize,
    llm_call_depth: usize,
) -> Result<()> {
    let mut latest_epochs = BTreeMap::<String, usize>::new();
    let mut index = 0;
    while index < messages.len() {
        let span = assistant_tool_exchange_span(messages, index).unwrap_or(1);
        if let Some(observations) = parse_read_exchange(&messages[index..index + span]) {
            for observation in observations {
                if let ParsedFileObservation::Consolidated(value) = observation.observation {
                    latest_epochs
                        .entry(value.path)
                        .and_modify(|epoch| *epoch = (*epoch).max(value.epoch))
                        .or_insert(value.epoch);
                }
            }
        }
        index += span;
    }
    if latest_epochs.is_empty() {
        return Ok(());
    }

    let original = std::mem::take(messages);
    let mut retained = Vec::with_capacity(original.len());
    let mut removed_projection_count = 0;
    let mut cursor = 0;
    while cursor < original.len() {
        let span = assistant_tool_exchange_span(&original, cursor).unwrap_or(1);
        let exchange = &original[cursor..cursor + span];
        let Some(observations) = parse_read_exchange(exchange) else {
            retained.extend(exchange.iter().cloned());
            cursor += span;
            continue;
        };
        let calls = exchange[0]
            .tool_calls
            .as_ref()
            .expect("parsed read exchange has tool calls");
        let removed_ordinals = observations
            .iter()
            .filter_map(|observation| match &observation.observation {
                ParsedFileObservation::Consolidated(value)
                    if latest_epochs
                        .get(&value.path)
                        .is_some_and(|epoch| *epoch > value.epoch) =>
                {
                    Some(observation.ordinal)
                }
                _ => None,
            })
            .collect::<std::collections::BTreeSet<_>>();
        removed_projection_count += removed_ordinals.len();
        let retained_ordinals = (0..calls.len())
            .filter(|ordinal| !removed_ordinals.contains(ordinal))
            .collect::<Vec<_>>();
        if !retained_ordinals.is_empty() {
            let mut assistant = exchange[0].clone();
            assistant.tool_calls = Some(
                retained_ordinals
                    .iter()
                    .map(|ordinal| calls[*ordinal].clone())
                    .collect(),
            );
            retained.push(assistant);
            retained.extend(
                retained_ordinals
                    .iter()
                    .map(|ordinal| exchange[*ordinal + 1].clone()),
            );
        } else if exchange[0].reasoning_content.is_some() {
            let mut reasoning_turn = exchange[0].clone();
            reasoning_turn.tool_calls = None;
            retained.push(reasoning_turn);
        }
        cursor += span;
    }
    *messages = retained;
    if removed_projection_count > 0 {
        trace.event(
            events::LLM_CONTEXT_ASSEMBLY_SUPERSEDED_FILE_OBSERVATIONS_REMOVED,
            serde_json::json!({
                "schema_version": "latest_file_observation.v1",
                "turn": turn,
                "llm_call_depth": llm_call_depth,
                "removed_projection_count": removed_projection_count,
                "latest_epochs": latest_epochs,
                "raw_history_retained_in_trace_only": true,
            }),
        )?;
    }
    Ok(())
}

fn flush_file_observation_epoch(
    output: &mut Vec<LlmMessage>,
    epoch_messages: Vec<LlmMessage>,
    epoch: usize,
    trace: &TraceRecorder,
    turn: usize,
    llm_call_depth: usize,
    context_window_tokens: usize,
) -> Result<()> {
    if epoch_messages.is_empty() {
        return Ok(());
    }
    let original_message_count = epoch_messages.len();
    let original_chars = epoch_messages.iter().map(message_chars).sum::<usize>();
    let mut exchanges = Vec::new();
    let mut index = 0;
    while index < epoch_messages.len() {
        let span = assistant_tool_exchange_span(&epoch_messages, index).unwrap_or(1);
        if let Some(parsed) = parse_read_exchange(&epoch_messages[index..index + span]) {
            exchanges.push((index, span, parsed));
        }
        index += span;
    }

    let mut path_read_counts = BTreeMap::<String, usize>::new();
    for observation in exchanges
        .iter()
        .flat_map(|(_, _, observations)| observations)
    {
        *path_read_counts
            .entry(parsed_observation_path(&observation.observation).to_string())
            .or_default() += parsed_observation_source_count(&observation.observation);
    }
    let projected_paths = path_read_counts
        .keys()
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    if projected_paths.is_empty() {
        output.extend(epoch_messages);
        return Ok(());
    }
    let source_read_count = projected_paths
        .iter()
        .filter_map(|path| path_read_counts.get(path))
        .sum::<usize>();
    let file_count = projected_paths.len();

    let mut accumulators = BTreeMap::<String, FileObservationAccumulator>::new();
    for observation in exchanges
        .iter()
        .flat_map(|(_, _, observations)| observations)
        .filter(|observation| {
            projected_paths.contains(parsed_observation_path(&observation.observation))
        })
        .cloned()
    {
        merge_parsed_file_observation(&mut accumulators, observation.observation);
    }
    if accumulators
        .values()
        .any(|accumulator| accumulator.conflict)
    {
        trace.event(
            "llm.context_assembly.file_observation_coalescing_skipped",
            serde_json::json!({
                "turn": turn,
                "llm_call_depth": llm_call_depth,
                "epoch": epoch,
                "reason": "conflicting_content_or_total_lines_within_unchanged_file_epoch",
                "source_read_count": source_read_count,
                "file_count": file_count,
            }),
        )?;
        output.extend(epoch_messages);
        return Ok(());
    }

    let consolidated = accumulators
        .into_iter()
        .map(|(path, accumulator)| accumulator.finish(path, epoch, context_window_tokens))
        .collect::<Vec<_>>();
    let (assistant, tools) = consolidated_file_observation_messages(&consolidated);
    let last_exchange_start = exchanges
        .iter()
        .rev()
        .find(|(_, _, observations)| {
            observations.iter().any(|observation| {
                projected_paths.contains(parsed_observation_path(&observation.observation))
            })
        })
        .map(|(start, _, _)| *start)
        .unwrap_or(0);
    let exchange_starts = exchanges
        .iter()
        .map(|(start, span, observations)| (*start, (*span, observations)))
        .collect::<BTreeMap<_, _>>();
    let mut candidate = Vec::with_capacity(epoch_messages.len());
    let mut cursor = 0;
    while cursor < epoch_messages.len() {
        if let Some((span, observations)) = exchange_starts.get(&cursor) {
            candidate.extend(retained_read_exchange(
                &epoch_messages[cursor..cursor + *span],
                observations,
                &projected_paths,
            ));
            if cursor == last_exchange_start {
                candidate.push(assistant.clone());
                candidate.extend(tools.iter().cloned());
            }
            cursor += *span;
        } else {
            candidate.push(epoch_messages[cursor].clone());
            cursor += 1;
        }
    }
    let retained_message_count = candidate.len();
    let retained_chars = candidate.iter().map(message_chars).sum::<usize>();
    output.extend(candidate);
    trace.event(
        events::LLM_CONTEXT_ASSEMBLY_FILE_OBSERVATIONS_COALESCED,
        serde_json::json!({
            "schema_version": "file_observation_coalescing.v2",
            "turn": turn,
            "llm_call_depth": llm_call_depth,
            "epoch": epoch,
            "source_read_count": source_read_count,
            "file_count": file_count,
            "original_message_count": original_message_count,
            "retained_message_count": retained_message_count,
            "original_chars": original_chars,
            "retained_chars": retained_chars,
            "character_delta": retained_chars as i128 - original_chars as i128,
            "estimated_token_delta": estimate_tokens(retained_chars) as i128
                - estimate_tokens(original_chars) as i128,
            "files": consolidated.iter().map(|value| serde_json::json!({
                "path": value.path,
                "source_read_count": value.source_read_count,
                "unique_read_count": value.unique_read_signatures.len(),
                "requested_ranges": value.requested_ranges,
                "historically_observed_ranges": value.historically_observed_ranges,
                "retained_ranges": value.retained_ranges,
                "content_status": value.content_status,
                "missing_ranges": value.missing_ranges,
                "content_budget_chars": value.content_budget_chars,
                "total_lines": value.total_lines,
            })).collect::<Vec<_>>(),
            "raw_tool_events_preserved_in_trace_only": true,
            "authoritative_provider_projection": true,
        }),
    )?;
    Ok(())
}

#[derive(Debug, Clone)]
enum ParsedFileObservation {
    Raw(RawFileObservation),
    Consolidated(ConsolidatedFileObservation),
}

#[derive(Debug, Clone)]
struct ParsedReadObservation {
    ordinal: usize,
    observation: ParsedFileObservation,
}

fn parsed_observation_path(observation: &ParsedFileObservation) -> &str {
    match observation {
        ParsedFileObservation::Raw(value) => &value.path,
        ParsedFileObservation::Consolidated(value) => &value.path,
    }
}

fn parsed_observation_source_count(observation: &ParsedFileObservation) -> usize {
    match observation {
        ParsedFileObservation::Raw(_) => 1,
        ParsedFileObservation::Consolidated(value) => value.source_read_count,
    }
}

fn retained_read_exchange(
    exchange: &[LlmMessage],
    observations: &[ParsedReadObservation],
    removed_paths: &std::collections::BTreeSet<String>,
) -> Vec<LlmMessage> {
    let assistant = &exchange[0];
    let calls = assistant.tool_calls.as_ref().expect("parsed read exchange");
    let removed_ordinals = observations
        .iter()
        .filter_map(|observation| {
            removed_paths
                .contains(parsed_observation_path(&observation.observation))
                .then_some(observation.ordinal)
        })
        .collect::<std::collections::BTreeSet<_>>();
    let retained_ordinals = (0..calls.len())
        .filter(|ordinal| !removed_ordinals.contains(ordinal))
        .collect::<Vec<_>>();
    if retained_ordinals.is_empty() {
        // The tool payload is projected separately, but its decision reasoning
        // still belongs to this assistant turn. Do not attach it to synthetic calls.
        if assistant.reasoning_content.is_some() {
            let mut reasoning_turn = assistant.clone();
            reasoning_turn.tool_calls = None;
            return vec![reasoning_turn];
        }
        return Vec::new();
    }
    let mut retained_assistant = assistant.clone();
    retained_assistant.tool_calls = Some(
        retained_ordinals
            .iter()
            .map(|ordinal| calls[*ordinal].clone())
            .collect(),
    );
    let mut retained = vec![retained_assistant];
    retained.extend(
        retained_ordinals
            .iter()
            .map(|ordinal| exchange[*ordinal + 1].clone()),
    );
    retained
}

fn assistant_tool_exchange_span(messages: &[LlmMessage], index: usize) -> Option<usize> {
    let message = messages.get(index)?;
    if message.role != MessageRole::Assistant {
        return None;
    }
    let calls = message.tool_calls.as_ref()?;
    if calls.is_empty() || index + calls.len() >= messages.len() {
        return None;
    }
    messages[index + 1..=index + calls.len()]
        .iter()
        .all(|message| message.role == MessageRole::Tool)
        .then_some(calls.len() + 1)
}

fn parse_read_exchange(messages: &[LlmMessage]) -> Option<Vec<ParsedReadObservation>> {
    let assistant = messages.first()?;
    let calls = assistant.tool_calls.as_ref()?;
    if calls.is_empty() || messages.len() != calls.len() + 1 {
        return None;
    }
    let observations = calls
        .iter()
        .zip(messages.iter().skip(1))
        .enumerate()
        .filter_map(|(ordinal, (call, message))| {
            (call.name == "read_file")
                .then(|| parse_read_tool_message(call, message))
                .flatten()
                .map(|observation| ParsedReadObservation {
                    ordinal,
                    observation,
                })
        })
        .collect::<Vec<_>>();
    (!observations.is_empty()).then_some(observations)
}

fn parse_read_tool_message(
    call: &LlmToolCall,
    message: &LlmMessage,
) -> Option<ParsedFileObservation> {
    if message.role != MessageRole::Tool {
        return None;
    }
    let message_call = message.tool_calls.as_ref()?.first()?;
    if message_call.name != "read_file" || message_call.id != call.id {
        return None;
    }
    let content = message.content.as_deref()?;
    if let Some(json) = content.strip_prefix(FILE_OBSERVATION_PREFIX) {
        let value = parse_consolidated_file_observation(json.trim())?;
        return Some(ParsedFileObservation::Consolidated(value));
    }
    let value = serde_json::from_str::<serde_json::Value>(content).ok()?;
    if value.get("error").is_some() {
        return None;
    }
    let path = value.get("path")?.as_str()?.to_string();
    let file_content = value.get("content")?.as_str()?.to_string();
    let line_start = usize::try_from(value.get("line_start")?.as_u64()?).ok()?;
    let line_end = usize::try_from(value.get("line_end")?.as_u64()?).ok()?;
    let total_lines = usize::try_from(value.get("total_lines")?.as_u64()?).ok()?;
    let truncated_by_bytes = value
        .get("truncated_by_bytes")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let signature = short_observation_signature(
        &path,
        line_start,
        line_end,
        total_lines,
        truncated_by_bytes,
        &file_content,
    );
    Some(ParsedFileObservation::Raw(RawFileObservation {
        path,
        content: file_content,
        line_start,
        line_end,
        total_lines,
        truncated_by_bytes,
        signature,
    }))
}

fn parse_consolidated_file_observation(content: &str) -> Option<ConsolidatedFileObservation> {
    if !content.starts_with(FILE_OBSERVATION_METADATA_PREFIX) {
        return serde_json::from_str(content).ok();
    }
    let mut lines = content.split('\n');
    let metadata_line = lines.next()?;
    let metadata = serde_json::from_str::<ConsolidatedFileObservationMetadata>(
        metadata_line.strip_prefix(FILE_OBSERVATION_METADATA_PREFIX)?,
    )
    .ok()?;
    if !lines.any(|line| line == FILE_OBSERVATION_CONTENT_START) {
        return None;
    }
    let mut numbered_lines = BTreeMap::<usize, String>::new();
    let mut saw_content_end = false;
    for line in &mut lines {
        if line == FILE_OBSERVATION_CONTENT_END {
            saw_content_end = true;
            break;
        }
        let (prefix, file_content) = line.split_once('|')?;
        if prefix.len() != metadata.line_number_width {
            return None;
        }
        let line_number = prefix.trim().parse::<usize>().ok()?;
        numbered_lines.insert(line_number, file_content.to_string());
    }
    if !saw_content_end {
        return None;
    }
    let mut segments = Vec::with_capacity(metadata.segments.len());
    for segment in metadata.segments {
        let content = (segment.line_start..=segment.line_end)
            .map(|line| numbered_lines.get(&line).cloned())
            .collect::<Option<Vec<_>>>()?
            .join("\n");
        segments.push(FileObservationSegment {
            line_start: segment.line_start,
            line_end: segment.line_end,
            content,
            last_line_complete: segment.last_line_complete,
            last_observed_sequence: segment.last_observed_sequence,
        });
    }
    Some(ConsolidatedFileObservation {
        schema_version: metadata.schema_version,
        path: metadata.path,
        epoch: metadata.epoch,
        source_read_count: metadata.source_read_count,
        unique_read_signatures: metadata.unique_read_signatures,
        requested_ranges: metadata.requested_ranges,
        historically_observed_ranges: metadata.historically_observed_ranges,
        retained_ranges: metadata.retained_ranges,
        content_status: metadata.content_status,
        missing_ranges: metadata.missing_ranges,
        content_budget_chars: metadata.content_budget_chars,
        total_lines: metadata.total_lines,
        segments,
    })
}

fn file_observation_mutation_barrier(exchange: &[LlmMessage]) -> bool {
    let Some(assistant) = exchange.first() else {
        return false;
    };
    let Some(calls) = assistant.tool_calls.as_ref() else {
        return false;
    };
    calls
        .iter()
        .zip(exchange.iter().skip(1))
        .any(|(call, result)| tool_result_reports_mutation(&call.name, result.content.as_deref()))
}

fn tool_result_reports_mutation(tool_name: &str, content: Option<&str>) -> bool {
    if !matches!(
        tool_name,
        "write_file"
            | "edit_file"
            | "replace_file_lines"
            | "insert_file_lines"
            | "patch_file"
            | "apply_patch"
            | "apply_change_set"
            | "shell_command"
            | "execute_probe"
    ) {
        return false;
    }
    let Some(value) =
        content.and_then(|content| serde_json::from_str::<serde_json::Value>(content).ok())
    else {
        return true;
    };
    if value.get("error").is_some() {
        return false;
    }
    match tool_name {
        "write_file" | "edit_file" | "replace_file_lines" | "insert_file_lines" | "patch_file"
        | "apply_patch" | "apply_change_set" => value
            .get("content_changed")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true),
        "shell_command" | "execute_probe" => {
            value
                .get("shell_mutation_snapshot_error")
                .is_some_and(|error| !error.is_null())
                || value
                    .get("shell_mutation_sensed")
                    .and_then(serde_json::Value::as_bool)
                    .or_else(|| {
                        value
                            .get("caused_mutation")
                            .and_then(serde_json::Value::as_bool)
                    })
                    .unwrap_or(true)
        }
        _ => false,
    }
}

fn merge_parsed_file_observation(
    accumulators: &mut BTreeMap<String, FileObservationAccumulator>,
    observation: ParsedFileObservation,
) {
    let path = parsed_observation_path(&observation).to_string();
    let accumulator = accumulators.entry(path).or_default();
    match observation {
        ParsedFileObservation::Raw(value) => accumulator.merge_raw(value),
        ParsedFileObservation::Consolidated(value) => accumulator.merge_consolidated(value),
    }
}

impl FileObservationAccumulator {
    fn merge_raw(&mut self, value: RawFileObservation) {
        self.source_read_count += 1;
        self.observation_sequence += 1;
        let observation_sequence = self.observation_sequence;
        if !self.unique_read_signatures.contains(&value.signature) {
            self.unique_read_signatures.push(value.signature);
        }
        self.note_total_lines(value.total_lines);
        if value.line_start > 0 && value.line_end >= value.line_start {
            self.reported_ranges.push(FileObservationRange {
                line_start: value.line_start,
                line_end: value.line_end,
            });
        }
        if value.content.is_empty() || value.line_start == 0 {
            return;
        }
        let lines = value.content.split('\n').collect::<Vec<_>>();
        let available = value
            .line_end
            .saturating_sub(value.line_start)
            .saturating_add(1)
            .min(lines.len());
        if available > 0 {
            self.observed_ranges.push(FileObservationRange {
                line_start: value.line_start,
                line_end: value.line_start + available - 1,
            });
        }
        for (offset, content) in lines.into_iter().take(available).enumerate() {
            let line_number = value.line_start + offset;
            let complete = !value.truncated_by_bytes || offset + 1 < available;
            self.merge_line(
                line_number,
                content.to_string(),
                complete,
                observation_sequence,
            );
        }
    }

    fn merge_consolidated(&mut self, value: ConsolidatedFileObservation) {
        self.source_read_count += value.source_read_count;
        self.observation_sequence = self.observation_sequence.max(value.source_read_count);
        for signature in value.unique_read_signatures {
            if !self.unique_read_signatures.contains(&signature) {
                self.unique_read_signatures.push(signature);
            }
        }
        self.reported_ranges.extend(value.requested_ranges);
        self.observed_ranges
            .extend(value.historically_observed_ranges);
        self.note_total_lines(value.total_lines);
        for segment in value.segments {
            let lines = segment.content.split('\n').collect::<Vec<_>>();
            let available = segment
                .line_end
                .saturating_sub(segment.line_start)
                .saturating_add(1)
                .min(lines.len());
            for (offset, content) in lines.into_iter().take(available).enumerate() {
                let complete = segment.last_line_complete || offset + 1 < available;
                self.merge_line(
                    segment.line_start + offset,
                    content.to_string(),
                    complete,
                    segment.last_observed_sequence,
                );
            }
        }
    }

    fn note_total_lines(&mut self, total_lines: usize) {
        if let Some(previous) = self.total_lines
            && previous != total_lines
        {
            self.conflict = true;
        }
        self.total_lines = Some(total_lines);
    }

    fn merge_line(
        &mut self,
        line_number: usize,
        content: String,
        complete: bool,
        observation_sequence: usize,
    ) {
        match self.lines.get(&line_number) {
            None => {
                self.lines
                    .insert(line_number, (content, complete, observation_sequence));
            }
            Some((previous, previous_complete, _)) if previous == &content => {
                self.lines.insert(
                    line_number,
                    (
                        content,
                        complete || *previous_complete,
                        observation_sequence,
                    ),
                );
            }
            Some((previous, true, _)) if !complete && previous.starts_with(&content) => {
                self.lines
                    .insert(line_number, (previous.clone(), true, observation_sequence));
            }
            Some((previous, false, _)) if complete && content.starts_with(previous) => {
                self.lines
                    .insert(line_number, (content, true, observation_sequence));
            }
            Some(_) => self.conflict = true,
        }
    }

    fn finish(
        mut self,
        path: String,
        epoch: usize,
        context_window_tokens: usize,
    ) -> ConsolidatedFileObservation {
        self.unique_read_signatures.sort();
        self.unique_read_signatures.dedup();
        let continuation_read = self.unique_read_signatures.len() > 1;
        let content_budget_chars = file_observation_content_budget(context_window_tokens);
        let total_lines = self.total_lines.unwrap_or_default();
        let line_number_width = file_observation_line_number_width(total_lines);
        let requested_ranges = merge_file_observation_ranges(self.reported_ranges);
        let historically_observed_ranges = merge_file_observation_ranges(self.observed_ranges);
        let retained_lines = bounded_file_observation_lines(
            &self.lines,
            content_budget_chars,
            continuation_read,
            line_number_width,
        );
        let retained_ranges = merge_file_observation_ranges(
            retained_lines
                .keys()
                .map(|line| FileObservationRange {
                    line_start: *line,
                    line_end: *line,
                })
                .collect(),
        );
        let complete_retained_ranges = merge_file_observation_ranges(
            retained_lines
                .iter()
                .filter_map(|(line, (_, complete, _))| {
                    complete.then_some(FileObservationRange {
                        line_start: *line,
                        line_end: *line,
                    })
                })
                .collect(),
        );
        let full_file_range = (total_lines > 0).then_some(FileObservationRange {
            line_start: 1,
            line_end: total_lines,
        });
        let missing_ranges = subtract_file_observation_ranges(
            full_file_range
                .as_ref()
                .map(std::slice::from_ref)
                .unwrap_or(&historically_observed_ranges),
            &complete_retained_ranges,
        );
        let content_status = if total_lines > 0 && missing_ranges.is_empty() {
            "complete"
        } else {
            "partial"
        };
        let segments = file_observation_segments(&retained_lines);
        ConsolidatedFileObservation {
            schema_version: "file_observation.v3".to_string(),
            path,
            epoch,
            source_read_count: self.source_read_count,
            unique_read_signatures: self.unique_read_signatures,
            requested_ranges,
            historically_observed_ranges,
            retained_ranges,
            content_status: content_status.to_string(),
            missing_ranges,
            content_budget_chars,
            total_lines,
            segments,
        }
    }
}

fn file_observation_content_budget(context_window_tokens: usize) -> usize {
    context_window_tokens.clamp(
        FILE_OBSERVATION_CONTENT_MIN_CHARS,
        FILE_OBSERVATION_CONTENT_MAX_CHARS,
    )
}

fn file_observation_line_number_width(total_lines: usize) -> usize {
    total_lines.max(1).to_string().len()
}

fn merge_file_observation_ranges(
    mut ranges: Vec<FileObservationRange>,
) -> Vec<FileObservationRange> {
    ranges.sort_by_key(|range| (range.line_start, range.line_end));
    let mut merged: Vec<FileObservationRange> = Vec::new();
    for range in ranges {
        if let Some(previous) = merged.last_mut()
            && range.line_start <= previous.line_end.saturating_add(1)
        {
            previous.line_end = previous.line_end.max(range.line_end);
            continue;
        }
        merged.push(range);
    }
    merged
}

fn subtract_file_observation_ranges(
    observed: &[FileObservationRange],
    retained: &[FileObservationRange],
) -> Vec<FileObservationRange> {
    let retained_lines = retained
        .iter()
        .flat_map(|range| range.line_start..=range.line_end)
        .collect::<std::collections::BTreeSet<_>>();
    merge_file_observation_ranges(
        observed
            .iter()
            .flat_map(|range| range.line_start..=range.line_end)
            .filter(|line| !retained_lines.contains(line))
            .map(|line| FileObservationRange {
                line_start: line,
                line_end: line,
            })
            .collect(),
    )
}

fn bounded_file_observation_lines(
    lines: &BTreeMap<usize, (String, bool, usize)>,
    max_chars: usize,
    prefer_recent: bool,
    line_number_width: usize,
) -> BTreeMap<usize, (String, bool, usize)> {
    let content_chars = lines
        .values()
        .map(|(content, _, _)| {
            content
                .len()
                .saturating_add(line_number_width)
                .saturating_add(2)
        })
        .sum::<usize>();
    if content_chars <= max_chars {
        return lines.clone();
    }
    let mut candidates = lines.iter().collect::<Vec<_>>();
    if prefer_recent {
        candidates.sort_by_key(|(line, (_, _, sequence))| (std::cmp::Reverse(*sequence), **line));
    }
    let mut retained = BTreeMap::new();
    let mut retained_chars = 0usize;
    for (line, (content, complete, sequence)) in candidates {
        let line_chars = content
            .len()
            .saturating_add(line_number_width)
            .saturating_add(2);
        if retained_chars.saturating_add(line_chars) > max_chars {
            break;
        }
        retained.insert(*line, (content.clone(), *complete, *sequence));
        retained_chars += line_chars;
    }
    retained
}

fn file_observation_segments(
    lines: &BTreeMap<usize, (String, bool, usize)>,
) -> Vec<FileObservationSegment> {
    let mut segments = Vec::new();
    let mut current_start = None;
    let mut current_end = 0;
    let mut current_lines = Vec::new();
    let mut last_complete = true;
    let mut current_sequence = 0;
    for (line_number, (content, complete, sequence)) in lines {
        if current_start.is_some() && *line_number != current_end + 1 {
            segments.push(FileObservationSegment {
                line_start: current_start.unwrap_or_default(),
                line_end: current_end,
                content: current_lines.join("\n"),
                last_line_complete: last_complete,
                last_observed_sequence: current_sequence,
            });
            current_start = None;
            current_lines.clear();
            current_sequence = 0;
        }
        current_start.get_or_insert(*line_number);
        current_end = *line_number;
        current_lines.push(content.clone());
        last_complete = *complete;
        current_sequence = current_sequence.max(*sequence);
    }
    if let Some(line_start) = current_start {
        segments.push(FileObservationSegment {
            line_start,
            line_end: current_end,
            content: current_lines.join("\n"),
            last_line_complete: last_complete,
            last_observed_sequence: current_sequence,
        });
    }
    segments
}

fn consolidated_file_observation_messages(
    observations: &[ConsolidatedFileObservation],
) -> (LlmMessage, Vec<LlmMessage>) {
    let calls = observations
        .iter()
        .map(|observation| {
            let digest = short_digest(&format!(
                "{}:{}:{:?}",
                observation.path, observation.epoch, observation.unique_read_signatures
            ));
            let mut arguments = std::collections::HashMap::new();
            arguments.insert("path".to_string(), serde_json::json!(observation.path));
            LlmToolCall {
                id: Some(format!("{FILE_OBSERVATION_CALL_ID_PREFIX}{digest}")),
                name: "read_file".to_string(),
                arguments,
            }
        })
        .collect::<Vec<_>>();
    let assistant = LlmMessage {
        role: MessageRole::Assistant,
        content: Some(
            "Consolidated prior read_file results for unchanged files in this epoch.".to_string(),
        ),
        tool_calls: Some(calls.clone()),
        image_paths: None,
        reasoning_content: None,
        native_items: None,
    };
    let tools = calls
        .into_iter()
        .zip(observations)
        .map(|(call, observation)| LlmMessage {
            role: MessageRole::Tool,
            content: Some(render_consolidated_file_observation(observation)),
            tool_calls: Some(vec![call]),
            image_paths: None,
            reasoning_content: None,
            native_items: None,
        })
        .collect();
    (assistant, tools)
}

fn render_consolidated_file_observation(observation: &ConsolidatedFileObservation) -> String {
    let line_number_width = file_observation_line_number_width(observation.total_lines);
    let metadata = ConsolidatedFileObservationMetadata {
        schema_version: observation.schema_version.clone(),
        path: observation.path.clone(),
        epoch: observation.epoch,
        source_read_count: observation.source_read_count,
        unique_read_signatures: observation.unique_read_signatures.clone(),
        requested_ranges: observation.requested_ranges.clone(),
        historically_observed_ranges: observation.historically_observed_ranges.clone(),
        retained_ranges: observation.retained_ranges.clone(),
        content_status: observation.content_status.clone(),
        missing_ranges: observation.missing_ranges.clone(),
        content_budget_chars: observation.content_budget_chars,
        total_lines: observation.total_lines,
        line_number_width,
        segments: observation
            .segments
            .iter()
            .map(|segment| FileObservationSegmentMetadata {
                line_start: segment.line_start,
                line_end: segment.line_end,
                last_line_complete: segment.last_line_complete,
                last_observed_sequence: segment.last_observed_sequence,
            })
            .collect(),
    };
    let mut rendered = format!(
        "{FILE_OBSERVATION_PREFIX}\n\
         {FILE_OBSERVATION_METADATA_PREFIX}{}\n\
         File: {}\n\
         Mutation epoch: {}\n\
         Status: {}\n\
         Retained ranges: {}\n\
         Missing ranges: {}\n\
         Line format: <absolute line>|<file content>; the prefix is display metadata, not file content.\n\
         {FILE_OBSERVATION_CONTENT_START}\n",
        serde_json::to_string(&metadata).unwrap_or_default(),
        observation.path,
        observation.epoch,
        observation.content_status,
        render_file_observation_ranges(&observation.retained_ranges),
        render_file_observation_ranges(&observation.missing_ranges),
    );
    for segment in &observation.segments {
        for (offset, content) in segment.content.split('\n').enumerate() {
            let line_number = segment.line_start + offset;
            rendered.push_str(&format!("{line_number:>line_number_width$}|{content}\n"));
        }
    }
    rendered.push_str(FILE_OBSERVATION_CONTENT_END);
    rendered
}

fn render_file_observation_ranges(ranges: &[FileObservationRange]) -> String {
    if ranges.is_empty() {
        return "none".to_string();
    }
    ranges
        .iter()
        .map(|range| {
            if range.line_start == range.line_end {
                range.line_start.to_string()
            } else {
                format!("{}-{}", range.line_start, range.line_end)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn short_observation_signature(
    path: &str,
    line_start: usize,
    line_end: usize,
    total_lines: usize,
    truncated_by_bytes: bool,
    content: &str,
) -> String {
    short_digest(&format!(
        "{path}\0{line_start}\0{line_end}\0{total_lines}\0{truncated_by_bytes}\0{content}"
    ))
}

fn short_digest(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::context_ledger::{ContextAssemblyInput, context_assembly_ledger};
    use crate::agent::stream_events::{CallFacts, ProviderRequest, provider_request};
    use crate::agent::stream_policy::StreamLimits;
    use crate::agent::tool_result_compaction::{
        TOOL_RESULT_SUMMARY_PREFIX, compact_retained_tool_results,
    };
    use crate::agent::{Provider, TranscriptPolicy};
    use mojentic::llm::CompletionConfig;
    use serde_json::{Value, json};
    use std::collections::HashMap;
    use std::path::PathBuf;

    fn read_exchange(
        id: &str,
        path: &str,
        line_start: usize,
        line_end: usize,
        total_lines: usize,
        content: &str,
        truncated_by_bytes: bool,
    ) -> Vec<LlmMessage> {
        let call = LlmToolCall {
            id: Some(id.to_string()),
            name: "read_file".to_string(),
            arguments: HashMap::from([
                ("path".to_string(), json!(path)),
                ("line_start".to_string(), json!(line_start)),
                ("line_end".to_string(), json!(line_end)),
            ]),
        };
        vec![
            LlmMessage {
                role: MessageRole::Assistant,
                content: Some("Let me continue reading the file.".to_string()),
                tool_calls: Some(vec![call.clone()]),
                image_paths: None,
                reasoning_content: None,
                native_items: None,
            },
            LlmMessage {
                role: MessageRole::Tool,
                content: Some(
                    json!({
                        "path": path,
                        "content": content,
                        "line_start": line_start,
                        "line_end": line_end,
                        "total_lines": total_lines,
                        "truncated_by_lines": line_start > 1 || line_end < total_lines,
                        "truncated_by_bytes": truncated_by_bytes,
                    })
                    .to_string(),
                ),
                tool_calls: Some(vec![call]),
                image_paths: None,
                reasoning_content: None,
                native_items: None,
            },
        ]
    }

    #[test]
    fn canonical_file_projection_retains_each_native_reasoning_turn_once() {
        let trace = TraceRecorder::in_memory();
        let mut messages = Vec::new();
        for id in ["read-1", "read-2"] {
            let mut exchange = read_exchange(id, "src/main.rs", 1, 1, 1, "fn main() {}", false);
            exchange[0].reasoning_content = Some(format!("reason-{id}"));
            messages.extend(exchange);
        }
        coalesce_retained_file_observations(&mut messages, &trace, 1, 2, 131_072).unwrap();
        let reasons: Vec<_> = messages
            .iter()
            .filter_map(|m| m.reasoning_content.as_deref())
            .collect();
        assert_eq!(reasons, vec!["reason-read-1", "reason-read-2"]);
        assert!(
            messages
                .iter()
                .filter(|m| m.reasoning_content.is_some())
                .all(|m| m.tool_calls.is_none())
        );
        assert_eq!(
            messages
                .iter()
                .filter(|m| m.role == MessageRole::Tool)
                .count(),
            1
        );
        let once = serde_json::to_value(&messages).unwrap();
        coalesce_retained_file_observations(&mut messages, &trace, 1, 3, 131_072).unwrap();
        assert_eq!(serde_json::to_value(&messages).unwrap(), once);
    }

    #[test]
    fn coalesces_repeated_continuation_reads_into_one_file_observation() {
        let trace = TraceRecorder::in_memory();
        let lines = (1..=200)
            .map(|line| format!("line-{line:03}-{}", "x".repeat(60)))
            .collect::<Vec<_>>();
        let first_half = lines[..100].join("\n");
        let second_half = lines[100..].join("\n");
        let mut messages = Vec::new();
        messages.extend(read_exchange(
            "read-1",
            "src/main.rs",
            1,
            100,
            200,
            &first_half,
            false,
        ));
        messages.extend(read_exchange(
            "read-2",
            "src/main.rs",
            101,
            200,
            200,
            &second_half,
            false,
        ));
        messages.extend(read_exchange(
            "read-3",
            "src/main.rs",
            1,
            100,
            200,
            &first_half,
            false,
        ));
        let original_chars = messages.iter().map(message_chars).sum::<usize>();

        coalesce_retained_file_observations(&mut messages, &trace, 2, 4, 131_072).unwrap();

        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, MessageRole::Assistant);
        assert_eq!(messages[1].role, MessageRole::Tool);
        let content = messages[1].content.as_deref().unwrap();
        assert!(content.starts_with(FILE_OBSERVATION_PREFIX));
        let observation = parse_consolidated_file_observation(
            content
                .strip_prefix(FILE_OBSERVATION_PREFIX)
                .unwrap()
                .trim(),
        )
        .unwrap();
        assert_eq!(observation.path, "src/main.rs");
        assert_eq!(observation.schema_version, "file_observation.v3");
        assert_eq!(observation.content_status, "complete");
        assert!(observation.missing_ranges.is_empty());
        assert_eq!(observation.source_read_count, 3);
        assert_eq!(observation.unique_read_signatures.len(), 2);
        assert_eq!(
            observation.retained_ranges,
            vec![FileObservationRange {
                line_start: 1,
                line_end: 200,
            }]
        );
        assert_eq!(
            observation
                .segments
                .iter()
                .map(|segment| segment.content.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
            lines.join("\n")
        );
        assert!(messages.iter().map(message_chars).sum::<usize>() < original_chars);
        let trace_content = trace.recorded_jsonl();
        assert!(trace_content.contains("llm.context_assembly.file_observations_coalesced"));
        assert!(trace_content.contains("\"authoritative_provider_projection\":true"));
        assert!(content.contains("  1|line-001-"));
        assert!(content.contains("200|line-200-"));
    }

    #[test]
    fn first_read_becomes_an_authoritative_line_numbered_projection() {
        let trace = TraceRecorder::in_memory();
        let lines = (1..=120)
            .map(|line| format!("content-{line:03}-{}", "x".repeat(60)))
            .collect::<Vec<_>>();
        let mut messages = read_exchange(
            "read-1",
            "src/lib.rs",
            1,
            120,
            120,
            &lines.join("\n"),
            false,
        );

        coalesce_retained_file_observations(&mut messages, &trace, 1, 1, 131_072).unwrap();
        compact_retained_tool_results(
            &mut messages,
            &[],
            &trace,
            1,
            1,
            TranscriptPolicy::SummarizedTranscript,
            Some(1_000),
        )
        .unwrap();

        assert_eq!(messages.len(), 2);
        let content = messages[1].content.as_deref().unwrap();
        assert!(content.starts_with(FILE_OBSERVATION_PREFIX));
        assert!(!content.starts_with(TOOL_RESULT_SUMMARY_PREFIX));
        assert!(content.contains("  1|content-001-"));
        assert!(content.contains("120|content-120-"));
        assert!(content.contains("Status: complete"));
        assert!(content.contains("Missing ranges: none"));
    }

    #[test]
    fn mixed_tool_batch_projects_reads_and_preserves_other_tool_results() {
        let trace = TraceRecorder::in_memory();
        let read_call = LlmToolCall {
            id: Some("mixed-read".to_string()),
            name: "read_file".to_string(),
            arguments: HashMap::from([("path".to_string(), json!("src/lib.rs"))]),
        };
        let shell_call = LlmToolCall {
            id: Some("mixed-shell".to_string()),
            name: "shell_command".to_string(),
            arguments: HashMap::from([("command".to_string(), json!("git status"))]),
        };
        let mut messages = vec![LlmMessage {
            role: MessageRole::Assistant,
            content: Some("Inspecting file and status.".to_string()),
            tool_calls: Some(vec![read_call.clone(), shell_call.clone()]),
            image_paths: None,
            reasoning_content: None,
            native_items: None,
        }];
        messages.push(LlmMessage {
            role: MessageRole::Tool,
            content: Some(
                json!({
                    "path": "src/lib.rs",
                    "content": "alpha\nbeta",
                    "line_start": 1,
                    "line_end": 2,
                    "total_lines": 2,
                    "truncated_by_lines": false,
                    "truncated_by_bytes": false,
                })
                .to_string(),
            ),
            tool_calls: Some(vec![read_call]),
            image_paths: None,
            reasoning_content: None,
            native_items: None,
        });
        messages.push(LlmMessage {
            role: MessageRole::Tool,
            content: Some(
                json!({
                    "status": 0,
                    "stdout": "clean",
                    "shell_mutation_sensed": false,
                })
                .to_string(),
            ),
            tool_calls: Some(vec![shell_call]),
            image_paths: None,
            reasoning_content: None,
            native_items: None,
        });

        coalesce_retained_file_observations(&mut messages, &trace, 1, 1, 131_072).unwrap();

        assert!(messages.iter().any(|message| {
            message
                .tool_calls
                .as_ref()
                .is_some_and(|calls| calls.iter().any(|call| call.name == "shell_command"))
        }));
        let projection = messages
            .iter()
            .find_map(|message| {
                message
                    .content
                    .as_deref()?
                    .strip_prefix(FILE_OBSERVATION_PREFIX)
            })
            .expect("mixed read must become a canonical projection");
        let observation = parse_consolidated_file_observation(projection.trim()).unwrap();
        assert_eq!(observation.path, "src/lib.rs");
        assert_eq!(observation.content_status, "complete");
        assert_eq!(observation.segments[0].content, "alpha\nbeta");
    }

    #[test]
    fn observational_shell_does_not_split_the_canonical_file_projection() {
        let trace = TraceRecorder::in_memory();
        let lines = (1..=120)
            .map(|line| format!("line-{line:03}-{}", "x".repeat(40)))
            .collect::<Vec<_>>();
        let mut messages = read_exchange(
            "read-1",
            "src/main.rs",
            1,
            60,
            120,
            &lines[..60].join("\n"),
            false,
        );
        let shell_call = LlmToolCall {
            id: Some("shell-status".to_string()),
            name: "shell_command".to_string(),
            arguments: HashMap::from([("command".to_string(), json!("git status"))]),
        };
        messages.push(LlmMessage {
            role: MessageRole::Assistant,
            content: Some("Checking the workspace.".to_string()),
            tool_calls: Some(vec![shell_call.clone()]),
            image_paths: None,
            reasoning_content: None,
            native_items: None,
        });
        messages.push(LlmMessage {
            role: MessageRole::Tool,
            content: Some(
                json!({
                    "status": 0,
                    "shell_mutation_sensed": false,
                    "shell_mutation_paths": [],
                })
                .to_string(),
            ),
            tool_calls: Some(vec![shell_call]),
            image_paths: None,
            reasoning_content: None,
            native_items: None,
        });
        messages.extend(read_exchange(
            "read-2",
            "src/main.rs",
            61,
            120,
            120,
            &lines[60..].join("\n"),
            false,
        ));
        messages.extend(read_exchange(
            "read-3",
            "src/main.rs",
            1,
            60,
            120,
            &lines[..60].join("\n"),
            false,
        ));

        coalesce_retained_file_observations(&mut messages, &trace, 2, 4, 131_072).unwrap();

        let observations = messages
            .iter()
            .filter_map(|message| {
                message
                    .content
                    .as_deref()?
                    .strip_prefix(FILE_OBSERVATION_PREFIX)
                    .and_then(|content| parse_consolidated_file_observation(content.trim()))
            })
            .collect::<Vec<_>>();
        assert_eq!(observations.len(), 1);
        assert_eq!(observations[0].content_status, "complete");
        assert!(observations[0].missing_ranges.is_empty());
        assert!(messages.iter().any(|message| {
            message
                .tool_calls
                .as_ref()
                .is_some_and(|calls| calls.iter().any(|call| call.name == "shell_command"))
        }));
    }

    #[test]
    fn constrained_projection_reports_missing_ranges_for_the_known_file() {
        let trace = TraceRecorder::in_memory();
        let lines = (1..=600)
            .map(|line| format!("line-{line:03}-{}", "x".repeat(60)))
            .collect::<Vec<_>>();
        let mut messages = read_exchange(
            "read-1",
            "src/main.rs",
            1,
            300,
            600,
            &lines[..300].join("\n"),
            false,
        );
        messages.extend(read_exchange(
            "read-2",
            "src/main.rs",
            301,
            600,
            600,
            &lines[300..].join("\n"),
            false,
        ));

        coalesce_retained_file_observations(&mut messages, &trace, 2, 4, 20_000).unwrap();

        let observation = messages
            .iter()
            .find_map(|message| {
                message
                    .content
                    .as_deref()?
                    .strip_prefix(FILE_OBSERVATION_PREFIX)
                    .and_then(|content| parse_consolidated_file_observation(content.trim()))
            })
            .unwrap();
        assert_eq!(observation.content_status, "partial");
        assert!(!observation.missing_ranges.is_empty());
        assert_eq!(observation.total_lines, 600);
        assert_eq!(observation.content_budget_chars, 20_000);
        assert_eq!(
            observation.missing_ranges,
            subtract_file_observation_ranges(
                &[FileObservationRange {
                    line_start: 1,
                    line_end: 600,
                }],
                &observation.retained_ranges,
            )
        );
    }

    #[test]
    fn file_observation_coalescing_does_not_cross_mutation_boundaries() {
        let trace = TraceRecorder::in_memory();
        let content = "unchanged line ".repeat(1_000);
        let mut messages = read_exchange("read-before", "src/main.rs", 1, 1, 1, &content, false);
        let write_call = LlmToolCall {
            id: Some("write".to_string()),
            name: "write_file".to_string(),
            arguments: HashMap::from([("path".to_string(), json!("src/main.rs"))]),
        };
        messages.push(LlmMessage {
            role: MessageRole::Assistant,
            content: Some("Updating the file.".to_string()),
            tool_calls: Some(vec![write_call.clone()]),
            image_paths: None,
            reasoning_content: None,
            native_items: None,
        });
        messages.push(LlmMessage {
            role: MessageRole::Tool,
            content: Some(json!({ "content_changed": true }).to_string()),
            tool_calls: Some(vec![write_call]),
            image_paths: None,
            reasoning_content: None,
            native_items: None,
        });
        messages.extend(read_exchange(
            "read-after",
            "src/main.rs",
            1,
            1,
            1,
            &content,
            false,
        ));
        coalesce_retained_file_observations(&mut messages, &trace, 2, 4, 131_072).unwrap();
        let observations = messages
            .iter()
            .filter_map(|message| {
                message
                    .content
                    .as_deref()?
                    .strip_prefix(FILE_OBSERVATION_PREFIX)
                    .and_then(|content| parse_consolidated_file_observation(content.trim()))
            })
            .collect::<Vec<_>>();
        assert_eq!(observations.len(), 1);
        assert_eq!(observations[0].epoch, 1);
    }

    #[test]
    fn confirmed_mutation_keeps_file_projection_versions_isolated() {
        let trace = TraceRecorder::in_memory();
        let before = "before mutation ".repeat(200);
        let after = "after mutation ".repeat(200);
        let mut messages = read_exchange("read-before-1", "src/main.rs", 1, 1, 1, &before, false);
        messages.extend(read_exchange(
            "read-before-2",
            "src/main.rs",
            1,
            1,
            1,
            &before,
            false,
        ));
        let write_call = LlmToolCall {
            id: Some("write".to_string()),
            name: "write_file".to_string(),
            arguments: HashMap::from([("path".to_string(), json!("src/main.rs"))]),
        };
        messages.push(LlmMessage {
            role: MessageRole::Assistant,
            content: Some("Updating the file.".to_string()),
            tool_calls: Some(vec![write_call.clone()]),
            image_paths: None,
            reasoning_content: None,
            native_items: None,
        });
        messages.push(LlmMessage {
            role: MessageRole::Tool,
            content: Some(
                json!({
                    "path": "src/main.rs",
                    "content_changed": true,
                })
                .to_string(),
            ),
            tool_calls: Some(vec![write_call]),
            image_paths: None,
            reasoning_content: None,
            native_items: None,
        });
        messages.extend(read_exchange(
            "read-after-1",
            "src/main.rs",
            1,
            1,
            1,
            &after,
            false,
        ));
        messages.extend(read_exchange(
            "read-after-2",
            "src/main.rs",
            1,
            1,
            1,
            &after,
            false,
        ));

        coalesce_retained_file_observations(&mut messages, &trace, 2, 4, 131_072).unwrap();

        let observations = messages
            .iter()
            .filter_map(|message| {
                message
                    .content
                    .as_deref()?
                    .strip_prefix(FILE_OBSERVATION_PREFIX)
                    .and_then(|content| parse_consolidated_file_observation(content.trim()))
            })
            .collect::<Vec<_>>();
        assert_eq!(observations.len(), 1);
        assert_eq!(observations[0].epoch, 1);
        assert!(
            observations[0].segments[0]
                .content
                .contains("after mutation")
        );
        assert!(
            !observations[0].segments[0]
                .content
                .contains("before mutation")
        );
    }

    #[test]
    fn file_observation_coalescing_rejects_conflicting_overlap() {
        let trace = TraceRecorder::in_memory();
        let mut messages = read_exchange(
            "read-1",
            "src/main.rs",
            1,
            1,
            1,
            &"first".repeat(2_000),
            false,
        );
        messages.extend(read_exchange(
            "read-2",
            "src/main.rs",
            1,
            1,
            1,
            &"second".repeat(2_000),
            false,
        ));
        let original = serde_json::to_string(&messages).unwrap();

        coalesce_retained_file_observations(&mut messages, &trace, 2, 4, 131_072).unwrap();

        assert_eq!(serde_json::to_string(&messages).unwrap(), original);
        let trace_content = trace.recorded_jsonl();
        assert!(trace_content.contains("file_observation_coalescing_skipped"));
        assert!(trace_content.contains("conflicting_content_or_total_lines"));
    }

    #[test]
    #[ignore = "integration: set HARNESS_FILE_OBSERVATION_REPLAY_TRACE to a preserved JSONL trace"]
    fn replay_preserved_file_observations() {
        let trace_path = std::env::var("HARNESS_FILE_OBSERVATION_REPLAY_TRACE")
            .expect("HARNESS_FILE_OBSERVATION_REPLAY_TRACE is required");
        let target_path = std::env::var("HARNESS_FILE_OBSERVATION_REPLAY_PATH")
            .unwrap_or_else(|_| "igel/igel.py".to_string());
        let trace_content = std::fs::read_to_string(trace_path).unwrap();
        let mut messages = Vec::new();
        let mut read_count = 0;
        for line in trace_content.lines() {
            let event = serde_json::from_str::<Value>(line).unwrap();
            if event.get("kind").and_then(Value::as_str) != Some("tool.read_file") {
                continue;
            }
            let payload = event.get("payload").unwrap();
            let Some(payload_path) = payload.get("path").and_then(Value::as_str) else {
                continue;
            };
            if target_path != "*" && payload_path != target_path {
                continue;
            }
            let Some(line_start) = payload.get("line_start").and_then(Value::as_u64) else {
                continue;
            };
            let Some(line_end) = payload.get("line_end").and_then(Value::as_u64) else {
                continue;
            };
            let Some(total_lines) = payload.get("total_lines").and_then(Value::as_u64) else {
                continue;
            };
            let Some(content) = payload.get("content").and_then(Value::as_str) else {
                continue;
            };
            read_count += 1;
            messages.extend(read_exchange(
                &format!("replay-{read_count}"),
                payload_path,
                line_start as usize,
                line_end as usize,
                total_lines as usize,
                content,
                payload
                    .get("truncated_by_bytes")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            ));
        }
        let original_message_count = messages.len();
        let original_chars = messages.iter().map(message_chars).sum::<usize>();
        let temp = tempfile::tempdir().unwrap();
        let replay_trace_dir = std::env::var("HARNESS_FILE_OBSERVATION_REPLAY_OUTPUT_TRACE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| temp.path().join("traces"));
        let replay_trace = TraceRecorder::create(&replay_trace_dir).unwrap();
        replay_trace
            .event(
                "run.started",
                json!({
                    "model": "deterministic-context-replay",
                    "packet_type": "file-observation-coalescing-v2",
                    "assembly_policy": "append_summarized_tool_transcript",
                    "context_window_tokens": 131072,
                }),
            )
            .unwrap();
        let completion_config = CompletionConfig::default();
        let baseline_ledger = context_assembly_ledger(ContextAssemblyInput {
            model: "deterministic-context-replay",
            turn: 1,
            llm_call_depth: 0,
            messages: &messages,
            tools: &[],
            completion_config: &completion_config,
            context_window_tokens: Some(131_072),
            previous_call_total_chars: None,
            transcript_policy: TranscriptPolicy::SummarizedTranscript,
        });
        replay_trace
            .event("llm.context_assembly.ledger", &baseline_ledger)
            .unwrap();
        let trace_request = |depth, messages: &[LlmMessage]| {
            let facts = CallFacts {
                turn: 1,
                depth,
                model: "deterministic-context-replay",
                packet_type: "multi-file-patch",
                context_band: "unknown",
                limits: StreamLimits {
                    expected_output_tokens: 0,
                    max_thinking_only_tokens: 0,
                    repair_exit_thinking_tokens: 0,
                    action_boundary_interrupt_tokens: 0,
                    reasoning_checkpoint_tokens: 0,
                },
            };
            let request = ProviderRequest {
                provider: Provider::Omlx,
                messages,
                tools: &[],
                completion_config: &completion_config,
                validation_repair_active: false,
            };
            replay_trace
                .event(
                    crate::runtime_events::LLM_PROVIDER_REQUEST_ASSEMBLED,
                    provider_request(&facts, request),
                )
                .unwrap();
        };
        trace_request(0, &messages);

        coalesce_retained_file_observations(&mut messages, &replay_trace, 1, 1, 131_072).unwrap();

        let retained_chars = messages.iter().map(message_chars).sum::<usize>();
        let retained_ledger = context_assembly_ledger(ContextAssemblyInput {
            model: "deterministic-context-replay",
            turn: 1,
            llm_call_depth: 1,
            messages: &messages,
            tools: &[],
            completion_config: &completion_config,
            context_window_tokens: Some(131_072),
            previous_call_total_chars: Some(baseline_ledger.total_chars),
            transcript_policy: TranscriptPolicy::SummarizedTranscript,
        });
        replay_trace
            .event("llm.context_assembly.ledger", &retained_ledger)
            .unwrap();
        trace_request(1, &messages);
        let observations = messages
            .iter()
            .filter_map(|message| {
                message
                    .content
                    .as_deref()
                    .and_then(|content| content.strip_prefix(FILE_OBSERVATION_PREFIX))
                    .and_then(|content| parse_consolidated_file_observation(content.trim()))
            })
            .collect::<Vec<_>>();
        assert!(!observations.is_empty());
        eprintln!(
            "{}",
            json!({
                "path": target_path,
                "source_read_count": read_count,
                "original_message_count": original_message_count,
                "retained_message_count": messages.len(),
                "original_chars": original_chars,
                "retained_chars": retained_chars,
                "character_delta": retained_chars as i128 - original_chars as i128,
                "original_estimated_tokens": estimate_tokens(original_chars),
                "retained_estimated_tokens": estimate_tokens(retained_chars),
                "estimated_token_delta": estimate_tokens(retained_chars) as i128
                    - estimate_tokens(original_chars) as i128,
                "files": observations.iter().map(|observation| json!({
                    "path": observation.path,
                    "source_read_count": observation.source_read_count,
                    "unique_read_count": observation.unique_read_signatures.len(),
                    "requested_ranges": observation.requested_ranges,
                    "historically_observed_ranges": observation.historically_observed_ranges,
                    "retained_ranges": observation.retained_ranges,
                    "content_status": observation.content_status,
                    "missing_ranges": observation.missing_ranges,
                    "content_budget_chars": observation.content_budget_chars,
                    "total_lines": observation.total_lines,
                })).collect::<Vec<_>>(),
            })
        );
        replay_trace
            .event(
                "run.finished",
                json!({
                    "final_summary": "Deterministic replay completed; no model was invoked.",
                    "source_read_count": read_count,
                    "original_message_count": original_message_count,
                    "retained_message_count": messages.len(),
                    "original_chars": original_chars,
                    "retained_chars": retained_chars,
                    "saved_chars": original_chars - retained_chars,
                }),
            )
            .unwrap();
    }

    #[test]
    #[ignore = "integration: set HARNESS_FILE_OBSERVATION_REPLAY_TRACE to a preserved JSONL trace"]
    fn replay_preserved_provider_request_as_one_file_projection() {
        let trace_path = std::env::var("HARNESS_FILE_OBSERVATION_REPLAY_TRACE")
            .expect("HARNESS_FILE_OBSERVATION_REPLAY_TRACE is required");
        let target_path = std::env::var("HARNESS_FILE_OBSERVATION_REPLAY_PATH")
            .unwrap_or_else(|_| "igel/igel.py".to_string());
        let target_turn = std::env::var("HARNESS_FILE_OBSERVATION_REPLAY_TURN")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(7);
        let target_depth = std::env::var("HARNESS_FILE_OBSERVATION_REPLAY_DEPTH")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(6);
        let trace_content = std::fs::read_to_string(trace_path).unwrap();
        let mut messages = trace_content
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find_map(|event| {
                (event.get("kind").and_then(Value::as_str)
                    == Some(crate::runtime_events::LLM_PROVIDER_REQUEST_ASSEMBLED)
                    && event["payload"]["turn"].as_u64() == Some(target_turn)
                    && event["payload"]["llm_call_depth"].as_u64() == Some(target_depth))
                .then(|| {
                    serde_json::from_value::<Vec<LlmMessage>>(event["payload"]["messages"].clone())
                        .unwrap()
                })
            })
            .expect("matching provider request");
        let original_observation_count = messages
            .iter()
            .filter(|message| {
                message
                    .content
                    .as_deref()
                    .is_some_and(|content| content.starts_with(FILE_OBSERVATION_PREFIX))
            })
            .count();
        let replay_trace = TraceRecorder::in_memory();

        coalesce_retained_file_observations(
            &mut messages,
            &replay_trace,
            target_turn as usize,
            target_depth as usize,
            131_072,
        )
        .unwrap();

        let observations = messages
            .iter()
            .filter_map(|message| {
                message
                    .content
                    .as_deref()?
                    .strip_prefix(FILE_OBSERVATION_PREFIX)
                    .and_then(|content| parse_consolidated_file_observation(content.trim()))
            })
            .filter(|observation| observation.path == target_path)
            .collect::<Vec<_>>();
        assert!(original_observation_count > 1);
        assert_eq!(observations.len(), 1);
        assert_eq!(observations[0].content_status, "complete");
        assert!(observations[0].missing_ranges.is_empty());
        assert_eq!(
            observations[0].retained_ranges,
            vec![FileObservationRange {
                line_start: 1,
                line_end: observations[0].total_lines,
            }]
        );
        eprintln!(
            "{}",
            json!({
                "path": target_path,
                "original_projection_count": original_observation_count,
                "retained_projection_count": observations.len(),
                "content_status": observations[0].content_status,
                "retained_ranges": observations[0].retained_ranges,
                "missing_ranges": observations[0].missing_ranges,
            })
        );
    }
}
