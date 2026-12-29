//! User-entered shell commands, independent of the agent and its tools.
use super::*;
use tokio::io::AsyncReadExt;

pub(super) struct ShellRun {
    control: Box<dyn CommandControl>,
    pub result: JoinHandle<std::io::Result<Output>>,
}

impl ShellRun {
    /// End the shell and everything in its pipeline. What it printed so far
    /// still arrives.
    pub fn cancel(&self) {
        self.control.kill();
        #[cfg(not(unix))]
        self.result.abort();
    }
}

impl Drop for ShellRun {
    fn drop(&mut self) {
        if !self.result.is_finished() {
            self.cancel();
        }
    }
}

fn start(session: &Session, command: &str) -> std::io::Result<ShellRun> {
    let commands = &session.io.project.commands;
    let RunningCommand {
        mut stdout,
        finished,
        control,
    } = commands.start(CommandRequest {
        process_group: true,
        ..CommandRequest::new(commands.shell(), &["-c", command]).in_directory(&session.root)
    })?;
    Ok(ShellRun {
        control,
        result: tokio::spawn(async move {
            let mut printed = Vec::new();
            let (read, output) = tokio::join!(stdout.read_to_end(&mut printed), finished);
            read?;
            Ok(Output {
                stdout: printed,
                ..output?
            })
        }),
    })
}

/// Shell mode owns Enter and Ctrl-C before ordinary conversation handling.
pub(super) fn key(
    view: &mut View,
    session: &Session,
    run: &mut Option<ShellRun>,
    key: event::KeyEvent,
    agent_busy: bool,
) -> bool {
    if key.code == KeyCode::Char('!')
        && !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        && view.input.is_empty()
        && !view.shell_mode
    {
        view.shell_mode = true;
        return true;
    }
    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
        if view.shell_mode {
            view.shell_mode = false;
            view.input.clear();
            return true;
        }
        if let Some(run) = run {
            run.cancel();
            return true;
        }
    }
    if key.code == KeyCode::Tab && view.shell_mode {
        return true;
    }
    if key.code != KeyCode::Enter || key.modifiers.contains(KeyModifiers::ALT) {
        return false;
    }
    if run.is_some() || (agent_busy && view.shell_mode) {
        return true;
    }
    if !view.shell_mode {
        return false;
    }
    view.shell_mode = false;
    let command = std::mem::take(&mut view.input);
    if command.trim().is_empty() {
        return true;
    }
    view.history.start_block();
    view.history
        .push(Role::UserLabel, &format!("! {}\n", command.trim()));
    view.scroll = 0;
    show_start(view, run, start(session, &command));
    true
}

/// Show that a command started, or why it did not.
pub(super) fn show_start(
    view: &mut View,
    run: &mut Option<ShellRun>,
    started: std::io::Result<ShellRun>,
) {
    match started {
        Ok(started) => {
            *run = Some(started);
            view.status = Status::new(Phase::Working, "Running shell command · Ctrl-C to cancel");
        }
        Err(error) => {
            view.history.push(
                Role::Error,
                &format!("Could not start shell command: {error}\n"),
            );
            view.status = ready_for_next();
        }
    }
}

pub(super) async fn finish(view: &mut View, run: &mut Option<ShellRun>, session: &mut Session) {
    let mut finished = run.take().expect("finished shell command");
    show_result(view, (&mut finished.result).await);
    session.refresh_git();
    session.refresh_guidance();
    session.refresh_summary();
}

/// Show what a finished command printed and how it ended.
pub(super) fn show_result(
    view: &mut View,
    result: Result<std::io::Result<Output>, tokio::task::JoinError>,
) {
    match result {
        Ok(Ok(output)) => {
            for (bytes, role) in [(&output.stdout, Role::Plain), (&output.stderr, Role::Error)] {
                view.history.push(role, &String::from_utf8_lossy(bytes));
                view.history.start_line();
            }
            view.history.push(
                if output.status.success() {
                    Role::Muted
                } else {
                    Role::Error
                },
                &format!("Shell command: {}\n", output.status),
            );
        }
        result => view
            .history
            .push(Role::Error, &format!("Shell command failed: {result:?}\n")),
    }
    view.status = ready_for_next();
    view.scroll = 0;
}
