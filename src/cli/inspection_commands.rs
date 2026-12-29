//! Commands that read traces, contracts and the preserved baseline without
//! calling a model.

use super::{TaskFile, contract_source};
use crate::baseline::{load_matrix_baseline, summarize_matrix};
use crate::contract::{Budgets, resolve_contract};
use crate::project_io::RunIo;
use crate::transcript::RenderTranscriptConfig;
use anyhow::Result;
use std::path::PathBuf;

pub(super) fn analyze_trace(io: &RunIo, traces: &[PathBuf]) -> Result<()> {
    let summaries = traces
        .iter()
        .map(|path| crate::trace_analysis::analyze_trace_in(io.files(), path))
        .collect::<Result<Vec<_>>>()?;
    println!("{}", serde_json::to_string_pretty(&summaries)?);
    Ok(())
}

pub(super) fn render_transcript(io: &RunIo, config: RenderTranscriptConfig) -> Result<()> {
    let summary = crate::transcript::render_transcript_in(io.files(), config)?;
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

pub(super) fn matrix_summary() -> Result<()> {
    let baseline = load_matrix_baseline();
    let summary = summarize_matrix(&baseline.cells);
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

pub(super) fn resolved_contract(io: &RunIo, task: TaskFile) -> Result<()> {
    let source = contract_source(io, task)?;
    let resolved = resolve_contract(source, Budgets::default())?;
    println!("{}", serde_json::to_string_pretty(&resolved)?);
    Ok(())
}
