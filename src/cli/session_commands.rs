//! The conversation and `microgentic session`.

use super::{SessionCommand, load_agent};
use crate::project_io::RunIo;
use crate::sessions::{Listing, plain};
use crate::tui::Overrides;
use anyhow::{Result, bail};
use std::io::Write;
use std::path::PathBuf;

/// Open a new conversation.
pub(super) async fn converse(
    io: &RunIo,
    config: Option<PathBuf>,
    agent: Option<String>,
    overrides: Overrides,
    terminal: bool,
) -> Result<()> {
    // The agent file is read once, before the conversation opens, so a
    // bad name or file is reported on an ordinary terminal.
    let agent = agent
        .as_deref()
        .map(|value| load_agent(io, value, config.as_deref()))
        .transpose()?;
    if !terminal {
        bail!("interactive mode needs a terminal; try: echo 'Hello!' | microgentic run");
    }
    crate::tui::run(io.clone(), config, agent, overrides).await
}

pub(super) async fn session(
    io: &RunIo,
    command: SessionCommand,
    config: Option<PathBuf>,
    terminal: bool,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
) -> Result<()> {
    match command {
        SessionCommand::List { all, json } => list(io, all, json, stdout, stderr),
        SessionCommand::Resume {
            id,
            agent,
            max_tokens,
            max_model_interactions,
        } => {
            if !terminal {
                bail!(
                    "session resume needs a terminal; use microgentic session list --json to inspect saved sessions"
                );
            }
            let overrides = Overrides {
                max_tokens,
                max_model_interactions,
            };
            crate::tui::resume(io.clone(), config, &id, agent, overrides).await
        }
    }
}

fn list(
    io: &RunIo,
    all: bool,
    json: bool,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
) -> Result<()> {
    let project = io.files().canonicalize(&(io.working_dir)()?)?;
    let (sessions, warnings) = crate::sessions::list(
        io,
        &crate::preferences::state_root_in(io)?,
        (!all).then_some(project.as_path()),
    )?;
    for warning in warnings {
        writeln!(stderr, "{warning}")?;
    }
    if json {
        writeln!(stdout, "{}", serde_json::to_string_pretty(&sessions)?)?;
    } else {
        for line in session_lines(&sessions) {
            writeln!(stdout, "{line}")?;
        }
    }
    Ok(())
}

/// What `session list` prints for a person.
fn session_lines(sessions: &[Listing]) -> Vec<String> {
    if sessions.is_empty() {
        return vec![
            "No saved conversations found. Try microgentic session list --all.".to_string(),
        ];
    }
    let mut lines = Vec::with_capacity(sessions.len() * 3 + 1);
    for session in sessions {
        lines.push(format!(
            "{} · {} · {} UTC",
            session.id,
            session.status,
            session.updated_at.strftime("%Y-%m-%d %H:%M")
        ));
        lines.push(format!("  {}", session.intent));
        lines.push(format!(
            "  {} · {}",
            plain(&session.project.display().to_string(), 240),
            plain(&session.model, 100)
        ));
    }
    lines.push("Resume with: microgentic session resume SESSION_ID".to_string());
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_session_list_says_how_to_look_further() {
        assert_eq!(
            session_lines(&[]),
            ["No saved conversations found. Try microgentic session list --all."]
        );
    }

    #[test]
    fn each_session_takes_three_lines_and_the_list_ends_with_the_resume_command() {
        let session = Listing {
            id: "session-AbCd12".to_string(),
            project: PathBuf::from("/work/my\nproject"),
            model: "small  model".to_string(),
            updated_at: jiff::Timestamp::UNIX_EPOCH,
            status: "waiting",
            intent: "Fix the parser".to_string(),
            intent_source: "message",
        };
        assert_eq!(
            session_lines(&[session]),
            [
                "session-AbCd12 · waiting · 1970-01-01 00:00 UTC",
                "  Fix the parser",
                "  /work/my project · small model",
                "Resume with: microgentic session resume SESSION_ID",
            ]
        );
    }
}
