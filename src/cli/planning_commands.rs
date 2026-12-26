//! The isolated planning commands: each asks an advisor model for one
//! artifact and prints its summary.

use super::{AdvisorArgs, TaskFile, contract_source};
use crate::acceptance_interactions::{
    AcceptanceInteractionCandidate, author_evidence_in, plan_interactions_in,
};
use crate::acceptance_plan::{AcceptancePlan, plan_acceptance_in};
use crate::contract::{Budgets, resolve_contract};
use crate::project_io::RunIo;
use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use std::path::Path;

pub(super) async fn plan_task(
    io: &RunIo,
    task: TaskFile,
    trace_dir: &Path,
    advisor: AdvisorArgs,
    max_items: usize,
    max_output_tokens: usize,
) -> Result<()> {
    require_positive("--max-items", max_items)?;
    require_positive("--max-output-tokens", max_output_tokens)?;
    let resolved = resolve_contract(contract_source(io, task)?, Budgets::default())?;
    let (provider, model) = advisor.resolve();
    let gateway = io.models.direct(provider)?;
    let summary = plan_acceptance_in(
        io,
        gateway.as_ref(),
        &model,
        &resolved.guidance,
        trace_dir,
        max_items,
        max_output_tokens,
    )
    .await?;
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

pub(super) async fn plan_interactions(
    io: &RunIo,
    task: TaskFile,
    plan: &Path,
    trace_dir: &Path,
    advisor: AdvisorArgs,
    max_scenarios: usize,
    max_output_tokens: usize,
) -> Result<()> {
    require_positive("--max-scenarios", max_scenarios)?;
    require_positive("--max-output-tokens", max_output_tokens)?;
    let resolved = resolve_contract(contract_source(io, task)?, Budgets::default())?;
    let plan = load_plan(io, plan)?;
    let (provider, model) = advisor.resolve();
    let gateway = io.models.direct(provider)?;
    let summary = plan_interactions_in(
        io,
        gateway.as_ref(),
        &model,
        &resolved.guidance,
        &plan,
        trace_dir,
        max_scenarios,
        max_output_tokens,
    )
    .await?;
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

pub(super) async fn author_interaction_evidence(
    io: &RunIo,
    task: TaskFile,
    plan: &Path,
    candidate: &Path,
    trace_dir: &Path,
    advisor: AdvisorArgs,
    max_output_tokens: usize,
) -> Result<()> {
    require_positive("--max-output-tokens", max_output_tokens)?;
    let resolved = resolve_contract(contract_source(io, task)?, Budgets::default())?;
    let plan = load_plan(io, plan)?;
    let candidate: AcceptanceInteractionCandidate =
        load_json(io, "interaction candidate file", candidate)?;
    let (provider, model) = advisor.resolve();
    let gateway = io.models.direct(provider)?;
    let summary = author_evidence_in(
        io,
        gateway.as_ref(),
        &model,
        &resolved.guidance,
        &plan,
        &candidate,
        trace_dir,
        max_output_tokens,
    )
    .await?;
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

fn require_positive(flag: &str, value: usize) -> Result<()> {
    if value == 0 {
        bail!("{flag} must be greater than zero");
    }
    Ok(())
}

fn load_plan(io: &RunIo, path: &Path) -> Result<AcceptancePlan> {
    load_json(io, "atomic plan file", path)
}

/// Read and decode the JSON file at `path`. Errors call it `what`.
fn load_json<T: DeserializeOwned>(io: &RunIo, what: &str, path: &Path) -> Result<T> {
    let text = io
        .files()
        .read_to_string(path)
        .with_context(|| format!("reading {what} {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("decoding {what} {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_zero_limit_is_refused_by_the_name_of_its_flag() {
        assert_eq!(
            require_positive("--max-items", 0).unwrap_err().to_string(),
            "--max-items must be greater than zero"
        );
        assert!(require_positive("--max-items", 1).is_ok());
    }
}
