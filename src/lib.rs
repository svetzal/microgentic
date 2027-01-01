pub mod acceptance_interactions;
pub mod acceptance_ledger;
pub mod acceptance_plan;
mod acceptance_proposal;
pub mod agent;
pub mod agent_file;
pub mod baseline;
pub mod calculator;
pub mod cli;
mod completion_failure;
mod context_snapshot;
pub mod context_window;
pub mod contract;
mod conversation;
pub mod guidance;
pub mod initial_context;
mod model_gateways;
mod openai_compatible;
pub mod outcome;
pub mod preferences;
pub mod profile;
mod project_io;
pub mod provenance;
pub mod recovery;
mod residency;
pub mod retry;
pub mod run_report;
pub mod runtime;
pub mod runtime_events;
pub mod semantic_advisory;
mod sessions;
mod sha256;
mod signals;
pub mod start_task;
pub mod stash;
mod timestamps;
pub mod tools;
pub mod trace;
pub mod trace_analysis;
pub mod transcript;
mod tui;

#[cfg(test)]
mod outcome_test_io;

#[cfg(all(
    feature = "termination-test-provider",
    microgentic_termination_test_build,
    unix
))]
#[path = "../tests/support/termination_test_provider.rs"]
mod termination_test_provider;

#[cfg(all(
    feature = "termination-test-provider",
    microgentic_termination_test_build,
    unix
))]
#[path = "../tests/support/tui_test_provider.rs"]
mod tui_test_provider;

#[cfg(test)]
mod recovery_test_io;
