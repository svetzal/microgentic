//! Commands that run an agent: `run`, the conversation worker, `benchmark`
//! and the historical `run-sequential`.

use super::{
    BenchmarkCommand, RunArgs, SequentialArgs, absolute, prepare_benchmark_run, prepare_run,
    prepare_run_with_mode, usage_error,
};
use crate::agent::{AgentRunConfig, run_agent};
use crate::project_io::RunIo;
use crate::retry::SequentialRunConfig;
use anyhow::{Context, Result, bail};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

pub(super) async fn run(
    run: RunArgs,
    config_path: Option<&Path>,
    legacy: bool,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
) -> Result<ExitCode> {
    let json = run.json || legacy;
    let mut config = prepare_run(run, config_path, legacy)?;
    if let Some(window) = config.context_window.take() {
        config.context_window = Some(window.discover(config.provider, &config.model).await);
    }
    let summary = run_agent(config).await?;
    let output = if json {
        serde_json::to_string_pretty(&summary)?
    } else {
        // Models often open a reply with blank lines after thinking or
        // tool calls; stdout carries the reply itself.
        plain_reply(&summary.final_summary).to_owned()
    };
    writeln!(stdout, "{output}")?;
    // Plain output says on standard error what the run changed and
    // checked; JSON carries the same report in the summary.
    if !json {
        let lines = crate::run_report::report_lines(&summary.changes, &summary.checks);
        if !lines.is_empty() {
            crate::trace::end_open_stderr_line();
            for line in lines {
                writeln!(stderr, "microgentic: {line}")?;
            }
        }
    }
    // The compatibility executable keeps its historical status; the
    // public one says on standard error how a run ended when it did
    // not finish its work, and exits accordingly.
    if !legacy && !summary.outcome.is_success() {
        crate::trace::end_open_stderr_line();
        writeln!(
            stderr,
            "microgentic: {}; evidence: {}",
            summary.outcome,
            summary.trace_file.display()
        )?;
        return Ok(ExitCode::from(summary.outcome.exit_code()));
    }
    Ok(ExitCode::SUCCESS)
}

pub(super) async fn conversation_worker(
    run: RunArgs,
    session_state: &Path,
    config_path: Option<PathBuf>,
) -> Result<()> {
    if run.experiment.is_some() || run.goal.is_some() || run.contract.is_some() {
        bail!("conversation workers cannot accept benchmark contracts or experiments");
    }
    let prompt = run
        .prompt
        .clone()
        .context("conversation worker requires --prompt")?;
    let session_state = absolute(&RunIo::current(), session_state)?;
    // The TUI already resolved and sealed its settings at session entry.
    let config = prepare_run_with_mode(run, config_path.as_deref(), true, true)?;
    crate::conversation::run_worker(config, prompt, session_state, config_path).await
}

pub(super) async fn benchmark(
    command: BenchmarkCommand,
    stdout: &mut (dyn Write + Send),
) -> Result<()> {
    match command {
        BenchmarkCommand::Run(run) => {
            let summary = run_agent(prepare_benchmark_run(run)?).await?;
            writeln!(stdout, "{}", serde_json::to_string_pretty(&summary)?)?;
            Ok(())
        }
        BenchmarkCommand::RunSequential(args) => {
            run_attempts(args, prepare_benchmark_run, stdout).await
        }
    }
}

pub(super) async fn run_sequential(
    args: SequentialArgs,
    config_path: Option<&Path>,
    legacy: bool,
    stdout: &mut (dyn Write + Send),
) -> Result<()> {
    if args.run.agent.is_some() {
        return Err(usage_error(
            "run-sequential does not accept --agent; use it with microgentic run or the conversation",
        ));
    }
    run_attempts(args, |run| prepare_run(run, config_path, legacy), stdout).await
}

/// Run the attempts `args` asks for, on the run `prepare` makes of its flags.
async fn run_attempts(
    args: SequentialArgs,
    prepare: impl FnOnce(RunArgs) -> Result<AgentRunConfig>,
    stdout: &mut (dyn Write + Send),
) -> Result<()> {
    let summary = crate::retry::run_sequential(SequentialRunConfig {
        agent: prepare(args.run)?,
        artifact: args.artifact,
        expected_artifact: args.expected_artifact,
        max_attempts: args.max_attempts,
        max_failed_repair_cycles: args.max_failed_repair_cycles,
        max_consecutive_unchanged_attempts: args.max_consecutive_unchanged_attempts,
    })
    .await?;
    #[cfg(not(test))]
    {
        // Production prints directly; only tests capture this output.
        let _ = stdout;
        println!("{}", serde_json::to_string_pretty(&summary)?);
    }
    #[cfg(test)]
    writeln!(stdout, "{}", serde_json::to_string_pretty(&summary)?)?;
    Ok(())
}

/// The reply without surrounding blank lines or trailing whitespace. Leading
/// spaces on the first line are kept, so an indented block stays intact.
fn plain_reply(reply: &str) -> &str {
    reply.trim_start_matches(['\n', '\r']).trim_end()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_replies_drop_surrounding_blank_lines_but_keep_indentation() {
        assert_eq!(plain_reply("\n\n\nHello.\n\n"), "Hello.");
        assert_eq!(
            plain_reply("\r\n    indented\nnext  \n"),
            "    indented\nnext"
        );
        assert_eq!(plain_reply("DONE"), "DONE");
    }
}
