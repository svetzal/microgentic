//! The isolated planning commands: each asks an advisor model for one
//! artifact and prints its summary.

use super::{AdvisorArgs, contract_source};
use crate::acceptance_interactions::{
    AcceptanceInteractionCandidate, author_interaction_evidence_with_gateway,
    plan_acceptance_interactions_with_gateway,
};
use crate::acceptance_plan::{AcceptancePlan, plan_acceptance_with_gateway};
use crate::contract::{Budgets, resolve_contract};
use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use std::path::{Path, PathBuf};

pub(super) async fn plan_task(
    goal: Option<PathBuf>,
    contract: Option<PathBuf>,
    trace_dir: &Path,
    advisor: AdvisorArgs,
    max_items: usize,
    max_output_tokens: usize,
) -> Result<()> {
    require_positive("--max-items", max_items)?;
    require_positive("--max-output-tokens", max_output_tokens)?;
    let resolved = resolve_contract(contract_source(goal, contract)?, Budgets::default())?;
    let (provider, model) = advisor.resolve();
    let gateway = provider.gateway()?;
    let summary = plan_acceptance_with_gateway(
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
    goal: Option<PathBuf>,
    contract: Option<PathBuf>,
    plan: &Path,
    trace_dir: &Path,
    advisor: AdvisorArgs,
    max_scenarios: usize,
    max_output_tokens: usize,
) -> Result<()> {
    require_positive("--max-scenarios", max_scenarios)?;
    require_positive("--max-output-tokens", max_output_tokens)?;
    let resolved = resolve_contract(contract_source(goal, contract)?, Budgets::default())?;
    let plan = load_plan(plan)?;
    let (provider, model) = advisor.resolve();
    let gateway = provider.gateway()?;
    let summary = plan_acceptance_interactions_with_gateway(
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
    goal: Option<PathBuf>,
    contract: Option<PathBuf>,
    plan: &Path,
    candidate: &Path,
    trace_dir: &Path,
    advisor: AdvisorArgs,
    max_output_tokens: usize,
) -> Result<()> {
    require_positive("--max-output-tokens", max_output_tokens)?;
    let resolved = resolve_contract(contract_source(goal, contract)?, Budgets::default())?;
    let plan = load_plan(plan)?;
    let candidate: AcceptanceInteractionCandidate =
        load_json("interaction candidate file", candidate)?;
    let (provider, model) = advisor.resolve();
    let gateway = provider.gateway()?;
    let summary = author_interaction_evidence_with_gateway(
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

fn load_plan(path: &Path) -> Result<AcceptancePlan> {
    load_json("atomic plan file", path)
}

/// Read and decode the JSON file at `path`. Errors call it `what`.
fn load_json<T: DeserializeOwned>(what: &str, path: &Path) -> Result<T> {
    let text = std::fs::read_to_string(path)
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
