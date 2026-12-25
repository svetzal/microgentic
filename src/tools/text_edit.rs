//! Editing text: exact and anchored edits, line edits planned against one
//! original, and the receipt that shows the result. Nothing here reads or
//! writes a file.

use super::required_str;
use crate::sha256::sha256_hex;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::HashMap;

const MUTATION_RECEIPT_CONTEXT_LINES: usize = 4;
const MUTATION_RECEIPT_MAX_LINES: usize = 40;

pub(super) fn mutation_receipt(before: Option<&str>, after: &str, mutation_epoch: usize) -> Value {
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

/// Apply `edits` to `original` in order, each seeing the ones before it.
/// Returns the edited text and a summary of each edit. Any edit that does not
/// apply rejects them all.
pub(super) fn apply_text_edits(original: &str, edits: &[Value]) -> Result<(String, Vec<Value>)> {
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
pub(super) struct AtomicLineRangeBatchCall {
    pub(super) call_index: usize,
    pub(super) tool_name: String,
    pub(super) arguments: HashMap<String, Value>,
}

#[derive(Debug)]
pub(super) struct PreparedLineRangeEdit {
    pub(super) call_index: usize,
    pub(super) tool_name: String,
    pub(super) start_line: u64,
    pub(super) end_line: u64,
    pub(super) start_index: usize,
    pub(super) end_index: usize,
    pub(super) replacement: String,
    pub(super) normalized: NormalizedReplacement,
    pub(super) position: Option<String>,
}

/// Resolve every call against the same original text. Any call that does not
/// apply, or that overlaps another, rejects them all.
pub(super) fn plan_line_edits(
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
pub(super) fn in_application_order(edits: &[PreparedLineRangeEdit]) -> Vec<&PreparedLineRangeEdit> {
    let mut ordered = edits.iter().collect::<Vec<_>>();
    ordered.sort_by_key(|edit| std::cmp::Reverse(edit.start_index));
    ordered
}

/// Apply planned edits, whose line indices all refer to `original`.
pub(super) fn splice_line_edits(original: &str, edits: &[PreparedLineRangeEdit]) -> String {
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

pub(super) fn required_u64(args: &HashMap<String, Value>, key: &str) -> Result<u64> {
    args.get(key)
        .and_then(Value::as_u64)
        .with_context(|| format!("missing required positive integer argument {key:?}"))
}

pub(super) fn verify_optional_file_hash(
    args: &HashMap<String, Value>,
    content: &str,
) -> Result<()> {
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

/// The content one change leaves in its file, given what the file holds now
/// (`None` when it does not exist).
pub(super) fn planned_content(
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

pub(super) fn required_edit_str<'a>(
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

pub(super) fn split_lines_preserving_newlines(content: &str) -> Vec<String> {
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
pub(super) struct NormalizedReplacement {
    pub(super) text: String,
    pub(super) line_boundary_normalized: bool,
}

pub(super) fn line_range_replacement(selected: &str, replacement: &str) -> NormalizedReplacement {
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

pub(super) fn selected_line_range(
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

#[derive(Debug, PartialEq, Eq)]
pub(super) struct SelectedLines {
    pub(super) content: String,
    pub(super) selected_start: usize,
    pub(super) selected_end: usize,
    pub(super) total_lines: usize,
    pub(super) truncated: bool,
}

pub(super) fn select_lines(
    content: &str,
    line_start: Option<u64>,
    line_end: Option<u64>,
) -> SelectedLines {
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

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn selects_bounded_line_ranges() {
        let selected = select_lines("one\ntwo\nthree\nfour", Some(2), Some(3));
        assert_eq!(selected.content, "two\nthree");
        assert_eq!(selected.selected_start, 2);
        assert_eq!(selected.selected_end, 3);
        assert_eq!(selected.total_lines, 4);
        assert!(selected.truncated);
    }
}
