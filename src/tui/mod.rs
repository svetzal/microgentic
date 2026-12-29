//! Terminal conversation with native history and a live worker event stream.
mod canvas;
mod commands;
mod context_panel;
mod history;
mod input;
#[cfg(test)]
mod journeys;
mod launch;
mod picker;
mod session;
mod shell;
mod status_bar;
mod styled;
mod thinking;
mod tool_lines;
mod wrap;

use crate::conversation::ConversationEvent;
use crate::project_io::{CommandControl, CommandRequest, RunIo, RunningCommand};
use anyhow::{Context, Result};
use canvas::Canvas;
use commands::{Command, Submission, complete, footer, parse_submission};
use context_panel::{ContextPanel, Split};
use crossterm::{
    cursor::{Hide, Show},
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind,
        KeyModifiers,
    },
    execute,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use history::History;
use launch::Scene;
use picker::{Outcome, Panel, PickerKey, Purpose};
use session::{
    CommandIo, Session, SystemCommandIo, finish_model_listing, run_command, run_command_with_io,
};
use status_bar::{BarState, ContextUsage, join_segments, status_segments};
use std::ffi::OsString;
use std::io::{Write, stdout};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use styled::{Palette, Role, Styled, wrap_chars};
use thinking::Ending;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::task::JoinHandle;
use tool_lines::{SPINNER_FRAME, ToolLine, result_note, spinner, touches_project};
use wrap::{first_row, wrap};

/// About 30 frames a second while the launch animation plays.
const LAUNCH_FRAME: Duration = Duration::from_millis(33);
/// How long the loop waits for input while a run or a spinner needs turns.
const BUSY_WAIT: Duration = Duration::from_millis(50);
/// How long the loop waits for input while nothing on the screen changes.
const IDLE_WAIT: Duration = Duration::from_millis(200);

struct Screen;
impl Screen {
    fn enter() -> Result<Self> {
        terminal::enable_raw_mode()?;
        let screen = Self;
        execute!(stdout(), EnterAlternateScreen, EnableBracketedPaste, Hide)?;
        Ok(screen)
    }
}
impl Screen {
    /// Give the terminal back. Safe to repeat, and safe from any thread, so a
    /// forced exit can call it while the event loop is elsewhere.
    fn restore() {
        let _ = execute!(stdout(), DisableBracketedPaste, Show, LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}
impl Drop for Screen {
    fn drop(&mut self) {
        Self::restore();
    }
}

struct ActiveRun {
    control: Box<dyn CommandControl>,
    /// When the reply started, on the conversation's own clock.
    started: Duration,
    cancelled: bool,
    result: JoinHandle<std::io::Result<Output>>,
    events: UnboundedReceiver<ConversationEvent>,
    activity: String,
    streamed_text: String,
    /// The "Microgentic:" heading appears once per exchange, not per model turn.
    replied: bool,
    used_project_tools: bool,
    terminal_reported: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Ready,
    Working,
    Stopped,
}

/// The status line. The label carries the meaning; the marker colour repeats it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Status {
    phase: Phase,
    label: String,
}

impl Status {
    fn new(phase: Phase, label: impl Into<String>) -> Self {
        Self {
            phase,
            label: label.into(),
        }
    }

    fn line(&self) -> Styled {
        let marker = match self.phase {
            Phase::Ready => Role::Ready,
            Phase::Working => Role::Working,
            Phase::Stopped => Role::Stopped,
        };
        Styled::default()
            .with(marker, "●")
            .with(Role::Plain, " ")
            .with(Role::Plain, &self.label)
    }
}

struct View {
    history: History,
    input: String,
    shell_mode: bool,
    scroll: usize,
    status: Status,
    /// A loading notice or picker above the input. While open, it owns the
    /// arrow keys, Enter, and Esc.
    panel: Option<Panel>,
    /// The latest context estimate for this conversation; `None` until the
    /// first request and after a new conversation starts.
    context: Option<ContextUsage>,
    /// Standing items in the latest request, from the worker's residency
    /// record; `None` until then, when the view's own guidance count shows.
    standing: Option<usize>,
    /// Nested guidance files the model has been shown in this conversation.
    guidance_shown: std::collections::BTreeSet<String>,
    /// What the model received in its latest request, beside the conversation.
    context_panel: ContextPanel,
    /// The launch animation plays from the start until it ends or input arrives.
    launching: bool,
    /// The user's home directory, so evidence paths under it start with `~`.
    home: Option<std::ffi::OsString>,
}

impl View {
    /// The conversation is starting over, so its context no longer applies.
    fn forget_context(&mut self) {
        self.context = None;
        self.standing = None;
        self.context_panel.forget();
    }
}

/// Give a key to the open panel. Returns false when no panel is open, so the
/// key keeps its usual meaning.
fn handle_panel_key(view: &mut View, session: &mut Session, key: event::KeyEvent) -> bool {
    let Some(panel) = &mut view.panel else {
        return false;
    };
    let picker_key = match key.code {
        KeyCode::Esc => PickerKey::Cancel,
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => PickerKey::Cancel,
        KeyCode::Up => PickerKey::Up,
        KeyCode::Down => PickerKey::Down,
        KeyCode::Home => PickerKey::Home,
        KeyCode::End => PickerKey::End,
        KeyCode::Enter => PickerKey::Choose,
        _ => return true,
    };
    let outcome = match panel {
        Panel::Loading(_) if picker_key == PickerKey::Cancel => Outcome::Cancelled,
        Panel::Loading(_) => Outcome::Open,
        Panel::Choose(picker) => picker.handle(picker_key),
    };
    match outcome {
        Outcome::Open => {}
        Outcome::Cancelled => view.panel = None,
        Outcome::Chosen(choice) => {
            let purpose = match view.panel.take() {
                Some(Panel::Choose(picker)) => picker.purpose,
                _ => return true,
            };
            let command = match purpose {
                Purpose::Model => Command::SetModel(choice),
                Purpose::Effort => Command::SetEffort((choice != "default").then_some(choice)),
            };
            run_command(view, session, command);
        }
    }
    true
}

/// The bottom line: the open panel's keys, or command hints and key help.
/// When the context panel is open but does not fit, the line says so.
fn hints(view: &View, split: Option<Split>) -> Styled {
    if view.shell_mode {
        return Styled::default().with(
            Role::Muted,
            "Shell command | Enter run | Ctrl-C return to agent",
        );
    }
    match &view.panel {
        Some(Panel::Loading(_)) => Styled::default().with(Role::Muted, "Esc cancel"),
        Some(Panel::Choose(_)) => Styled::default().with(
            Role::Muted,
            "↑/↓ move | Home/End first/last | Enter choose | Esc cancel",
        ),
        None if view.context_panel.visible && split.is_none() && !view.input.starts_with('/') => {
            Styled::default().with(Role::Working, &context_panel::too_small_hint())
        }
        None => footer(&view.input, split.is_some()),
    }
}

/// Where the context panel goes, when it is open and the terminal fits it.
fn context_split(view: &View, columns: u16, lines: u16) -> Option<Split> {
    view.context_panel
        .visible
        .then(|| context_panel::split(columns, lines))
        .flatten()
}

/// Keys for the context panel, which work whatever else is open. Returns
/// false when the key has another meaning.
fn handle_context_key(view: &mut View, key: event::KeyEvent, (columns, lines): (u16, u16)) -> bool {
    // Without room for the panel, Shift- and Alt-PgUp scroll the conversation.
    let shown = context_split(view, columns, lines).is_some();
    let scroll_modifier = key
        .modifiers
        .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT);
    match key.code {
        KeyCode::Char('o') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            view.context_panel.toggle()
        }
        KeyCode::PageUp if shown && scroll_modifier => view.context_panel.scroll_back(),
        KeyCode::PageDown if shown && scroll_modifier => view.context_panel.scroll_forward(),
        _ => return false,
    }
    true
}

fn panel_rows(panel: &Panel, height: usize, frame: usize) -> Vec<Styled> {
    match panel {
        Panel::Loading(label) => vec![
            Styled::default()
                .with(Role::Working, spinner(frame))
                .with(Role::System, &format!(" {label}")),
        ],
        Panel::Choose(picker) => picker.rows(height),
    }
}

/// What the status bar shows. Before the first request, a known context
/// window shows as an empty gauge; an unknown one shows nothing.
fn bar_state<'a>(view: &View, session: &'a Session) -> BarState<'a> {
    let window = crate::cli::model_context_window_tokens(&session.settings.model);
    BarState {
        model: &session.settings.model,
        effort: session.settings.reasoning_effort.as_deref(),
        folder: session
            .root
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("/"),
        git: session.git.as_ref(),
        agent: session.agent.as_ref().map(|agent| agent.name.as_str()),
        standing: view.standing.unwrap_or_else(|| session.guidance_count()),
        context: view.context.or(window.map(|window| ContextUsage {
            used_tokens: 0,
            window_tokens: Some(window),
        })),
    }
}

/// Act on Enter. Messages wait while a reply is active; commands other than
/// `/help` are refused then, so a run never changes settings underneath it.
fn submit(
    view: &mut View,
    session: &mut Session,
    active: &mut Option<ActiveRun>,
    now: Duration,
) -> Result<()> {
    let mut io = SystemCommandIo {
        io: session.io.clone(),
    };
    submit_with_io(view, session, active, now, &mut io)
}

fn submit_with_io(
    view: &mut View,
    session: &mut Session,
    active: &mut Option<ActiveRun>,
    now: Duration,
    io: &mut impl CommandIo,
) -> Result<()> {
    let submission = parse_submission(&view.input);
    if active.is_some() && matches!(submission, Submission::Message(_)) {
        // The draft stays in the input until the current reply settles.
        return Ok(());
    }
    let typed = std::mem::take(&mut view.input);
    view.scroll = 0;
    match submission {
        Submission::Message(prompt) => {
            view.history.start_block();
            view.history.push(Role::UserLabel, "You:");
            view.history.push(Role::Plain, &format!(" {prompt}\n"));
            view.context_panel.begin_exchange(session.state.is_none());
            *active = start_reply(view, session, &prompt, now)?;
        }
        Submission::Command(command) => {
            view.history.start_block();
            view.history
                .push(Role::Muted, &format!("{}\n", typed.trim()));
            if active.is_some() && !command.allowed_while_replying() {
                let name = typed.split_whitespace().next().unwrap_or_default();
                view.history.push(Role::Error, &format!("{name} is unavailable while Microgentic is replying. Wait for the reply or press Ctrl-C to cancel it, then try again.\n"));
            } else {
                run_command_with_io(view, session, command, io);
            }
        }
        Submission::Invalid(message) => {
            view.history.start_block();
            view.history
                .push(Role::Muted, &format!("{}\n", typed.trim()));
            view.history.push(Role::Error, &format!("{message}\n"));
        }
    }
    Ok(())
}

/// The worker's arguments for one message: the session's current settings,
/// its conversation state and the agent file resolved at start.
fn worker_arguments(session: &Session, prompt: &str, state: &Path) -> Vec<OsString> {
    let mut arguments: Vec<OsString> = Vec::new();
    // The worker finds the same user-level guidance beside this config file.
    if let Some(config) = &session.config_path {
        arguments.extend(["--config".into(), config.into()]);
    }
    let settings = &session.settings;
    arguments.extend([
        "conversation-worker".into(),
        "--prompt".into(),
        prompt.into(),
        "--session-state".into(),
        state.into(),
        "--provider".into(),
        settings.provider.as_str().into(),
        "--model".into(),
        settings.model.as_str().into(),
    ]);
    if let Some(effort) = &settings.reasoning_effort {
        arguments.extend(["--reasoning-effort".into(), effort.into()]);
    }
    if let Some(limit) = settings.max_tokens {
        arguments.extend(["--max-tokens".into(), limit.to_string().into()]);
    }
    if let Some(limit) = settings.max_model_interactions {
        arguments.extend(["--max-model-interactions".into(), limit.to_string().into()]);
    }
    if session.preserve_reasoning {
        arguments.push("--preserve-reasoning".into());
    }
    // The worker reads the same agent file, by the path resolved at start.
    if let Some(agent) = &session.agent {
        arguments.extend(["--agent".into(), agent.path.as_os_str().into()]);
    }
    arguments
}

/// Start a worker for one message with the session's current settings.
fn start_reply(
    view: &mut View,
    session: &mut Session,
    prompt: &str,
    now: Duration,
) -> Result<Option<ActiveRun>> {
    session.stop_summary();
    let state = match &session.state {
        Some(state) => state.clone(),
        None => session
            .state
            .insert(create_session(&session.io, &session.root)?)
            .clone(),
    };
    if session.owner.is_none() {
        session.owner = Some(crate::sessions::Lease::owner(session.io.files(), &state)?);
    }
    // The worker shares this process group: it handles its own cancellation
    // and cleanup, so nothing here kills it.
    let started = session.io.project.commands.start(CommandRequest {
        program: (session.io.executable)()?.into(),
        args: worker_arguments(session, prompt, &state),
        cwd: Some(session.root.clone()),
        ..CommandRequest::default()
    });
    let RunningCommand {
        stdout,
        finished,
        control,
    } = match started {
        Ok(running) => running,
        Err(error) => {
            view.history.start_line();
            view.history
                .push(Role::Error, &format!("Could not start run: {error}\n"));
            return Ok(None);
        }
    };
    let (sender, events) = unbounded_channel();
    let reader = tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Some(line) = lines.next_line().await? {
            let event = serde_json::from_str(&line).map_err(std::io::Error::other)?;
            let _ = sender.send(event);
        }
        Ok::<_, std::io::Error>(())
    });
    Ok(Some(ActiveRun {
        control,
        started: now,
        cancelled: false,
        result: tokio::spawn(async move {
            let output = finished.await?;
            reader.await.map_err(std::io::Error::other)??;
            Ok(output)
        }),
        events,
        activity: "Working".into(),
        streamed_text: String::new(),
        replied: false,
        used_project_tools: false,
        terminal_reported: false,
    }))
}

/// Compose the screen, top to bottom: history, a rule, the working/ready
/// status line, any open panel, the input, the status bar, and the key hints.
/// An open context panel takes the right side above the status bar, and the
/// conversation wraps to the columns left of it.
fn compose(view: &View, session: &Session, frame: usize, columns: u16, lines: u16) -> Scene {
    let full_width = usize::from(columns.saturating_sub(2)).max(1);
    let split = context_split(view, columns, lines);
    let width = split.map_or(full_width, |split| split.left_columns - 2);
    let mut canvas = Canvas::new(usize::from(lines), usize::from(columns));
    let margin = usize::from(columns > 1);
    if let Some(split) = split {
        let height = usize::from(lines.saturating_sub(2));
        for row in 0..height {
            canvas.put_str(row, split.separator, "│", Role::Muted);
        }
        for (index, row) in view
            .context_panel
            .rows(split.width, height)
            .iter()
            .enumerate()
        {
            canvas.put(index, split.column, row);
        }
    }
    let input = Styled::default()
        .with(Role::Prompt, if view.shell_mode { "! " } else { "> " })
        .with(Role::Plain, &view.input);
    let input_rows = wrap_chars(&input, width);
    let input_height = input_rows.len().min(4) as u16;
    let panel = view
        .panel
        .as_ref()
        .map(|panel| panel_rows(panel, usize::from(lines / 2).min(9), frame))
        .unwrap_or_default();
    let input_top = lines.saturating_sub(input_height + 2);
    let panel_top = input_top.saturating_sub(panel.len() as u16);
    let status_row = panel_top.saturating_sub(1);
    let rule_row = status_row.saturating_sub(1);
    // Very short terminals drop the rule and the history first.
    if rule_row > 0 {
        let rule = Styled::default().with(Role::Muted, &"─".repeat(width));
        canvas.put(usize::from(rule_row), margin, &first_row(&rule, width));
    }
    let history = wrap(&view.history.render(frame, width), width);
    let end = history.len().saturating_sub(view.scroll.min(history.len()));
    let start = end.saturating_sub(usize::from(rule_row));
    for (index, row) in history[start..end].iter().enumerate() {
        canvas.put(index, margin, row);
    }
    canvas.put(
        usize::from(status_row),
        margin,
        &first_row(&view.status.line(), width),
    );
    for (index, row) in panel.iter().enumerate() {
        canvas.put(
            usize::from(panel_top) + index,
            margin,
            &first_row(row, width),
        );
    }
    for (index, row) in input_rows[input_rows.len() - usize::from(input_height)..]
        .iter()
        .enumerate()
    {
        canvas.put(usize::from(input_top) + index, margin, row);
    }
    // The status bar and key hints stay full width.
    let segments = status_segments(&bar_state(view, session), full_width);
    let bar_row = usize::from(lines.saturating_sub(2));
    canvas.put(
        bar_row,
        margin,
        &first_row(&join_segments(&segments), full_width),
    );
    let hint_row = usize::from(lines.saturating_sub(1));
    canvas.put(
        hint_row,
        margin,
        &first_row(&hints(view, split), full_width),
    );
    Scene {
        rest: canvas,
        history_rows: usize::from(rule_row),
        chrome_rows: usize::from(rule_row)..usize::from(input_top + input_height),
        bar_row,
        hint_row,
        segments,
    }
}

/// The spinner frame at `now`, only while something on the screen animates,
/// so an idle screen does not redraw.
fn spinner_frame(view: &View, now: Duration) -> Option<usize> {
    let animating = view.history.has_running() || matches!(view.panel, Some(Panel::Loading(_)));
    animating.then(|| (now.as_millis() / SPINNER_FRAME.as_millis()) as usize)
}

/// How far the launch animation has played at `now`. It starts with the
/// conversation, and once it has ended or input skipped it, it stays over.
fn launch_elapsed(view: &mut View, now: Duration) -> Option<Duration> {
    let elapsed = view
        .launching
        .then_some(now)
        .filter(|elapsed| *elapsed < launch::duration());
    view.launching = elapsed.is_some();
    elapsed
}

/// The bytes for one frame: the resting screen, or the launch frame while it
/// plays. Each frame is one synchronized update, so a terminal that supports
/// it (DEC mode 2026) never shows half a frame. Others ignore the mode.
fn paint(
    view: &View,
    session: &Session,
    frame: usize,
    launch: Option<Duration>,
    (columns, lines): (u16, u16),
    palette: Palette,
) -> Result<Vec<u8>> {
    let scene = compose(view, session, frame, columns, lines);
    let canvas = match launch {
        Some(elapsed) => launch::frame(&scene, elapsed),
        None => scene.rest,
    };
    Ok(canvas.paint(palette)?)
}

fn draw(bytes: &[u8]) -> Result<()> {
    let mut out = stdout();
    out.write_all(bytes)?;
    out.flush()?;
    Ok(())
}

/// What the loop does after an input event.
#[derive(Debug, PartialEq, Eq)]
enum Flow {
    Stay,
    Leave,
}

/// Act on one input event. Any key, paste or resize skips the launch
/// animation to the resting screen, and the event still has its usual effect.
fn handle_event(
    view: &mut View,
    session: &mut Session,
    active: &mut Option<ActiveRun>,
    shell_run: &mut Option<shell::ShellRun>,
    event: Event,
    size: (u16, u16),
    now: Duration,
) -> Result<Flow> {
    view.launching = false;
    match event {
        Event::Paste(text) => {
            let text = if view.input.is_empty() && !view.shell_mode && text.starts_with('!') {
                view.shell_mode = true;
                &text[1..]
            } else {
                &text
            };
            view.input
                .extend(text.chars().filter(|ch| !ch.is_control() || *ch == '\n'));
        }
        Event::Key(key)
            if key.kind == KeyEventKind::Press && handle_context_key(view, key, size) => {}
        Event::Key(key)
            if key.kind == KeyEventKind::Press && handle_panel_key(view, session, key) => {}
        Event::Key(key)
            if key.kind == KeyEventKind::Press
                && shell::key(view, session, shell_run, key, active.is_some()) => {}
        Event::Key(key) if key.kind == KeyEventKind::Press => match key.code {
            KeyCode::Esc => {
                if active.is_none() && shell_run.is_none() {
                    return Ok(Flow::Leave);
                }
            }
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(run) = active {
                    interrupt(run);
                } else if view.input.is_empty() {
                    return Ok(Flow::Leave);
                } else {
                    view.input.clear();
                }
            }
            KeyCode::PageUp => view.scroll = view.scroll.saturating_add(8),
            KeyCode::PageDown => view.scroll = view.scroll.saturating_sub(8),
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::ALT) => view.input.push('\n'),
            KeyCode::Enter if !view.input.trim().is_empty() => {
                submit(view, session, active, now)?;
            }
            KeyCode::Tab => {
                if let Some(completed) = complete(&view.input) {
                    view.input = completed;
                }
            }
            KeyCode::Backspace => {
                view.input.pop();
            }
            KeyCode::Char(ch)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                view.input.push(ch)
            }
            _ => {}
        },
        _ => {}
    }
    Ok(Flow::Stay)
}

/// Request limits given on the command line for this conversation. Each
/// one replaces the saved setting and is kept with a resumed session.
#[derive(Debug, Default, Clone, Copy)]
pub struct Overrides {
    pub max_tokens: Option<usize>,
    pub max_model_interactions: Option<usize>,
}

pub(crate) async fn run(
    io: RunIo,
    config: Option<PathBuf>,
    agent: Option<crate::agent_file::AgentFile>,
    overrides: Overrides,
) -> Result<()> {
    run_session(io, config, agent, None, overrides).await
}

pub(crate) async fn resume(
    io: RunIo,
    config: Option<PathBuf>,
    id: &str,
    agent: Option<String>,
    overrides: Overrides,
) -> Result<()> {
    let path = crate::sessions::resolve(io.files(), &crate::preferences::state_root_in(&io)?, id)?;
    let owner = crate::sessions::Lease::owner(io.files(), &path)?;
    let worker = crate::sessions::Lease::worker(io.files(), &path)?;
    let state = crate::conversation::load_saved(io.files(), &path)?;
    if !io.files().is_dir(&state.root) {
        anyhow::bail!(
            "saved project {} is unavailable; restore it before resuming",
            state.root.display()
        );
    }
    let prefs = crate::sessions::preferences(&state)?;
    let config = config.or(state.config_path.clone());
    let agent = if let Some(agent) = agent {
        Some(crate::cli::load_agent(&io, &agent, config.as_deref())?)
    } else {
        state
            .agent_path
            .as_deref()
            .map(|path| crate::agent_file::load_in(io.files(), path))
            .transpose()?
    };
    drop(worker);
    run_session(
        io,
        config,
        agent,
        Some((path, state, prefs, owner)),
        overrides,
    )
    .await
}

async fn run_session(
    io: RunIo,
    config: Option<PathBuf>,
    agent: Option<crate::agent_file::AgentFile>,
    resumed: Option<(
        PathBuf,
        crate::conversation::SessionState,
        crate::preferences::Preferences,
        crate::sessions::Lease,
    )>,
    overrides: Overrides,
) -> Result<()> {
    let path =
        (io.working_dir)()?.join(crate::preferences::config_path_in(&io, config.as_deref())?);
    let mut session = Session::new(
        io.clone(),
        (io.working_dir)()?,
        if resumed.is_some() {
            Default::default()
        } else {
            crate::preferences::load_in(&io, &path)?.unwrap_or_default()
        },
    );
    let mut restored = None;
    if let Some((path, mut state, prefs, owner)) = resumed {
        session.root = state.root.clone();
        session.settings = prefs;
        session.state = Some(path.clone());
        session.owner = Some(owner);
        session.preserve_reasoning = state.preserve_reasoning;
        state.resume_notice = true;
        crate::conversation::save_saved(io.files(), &path, &state)?;
        restored = Some(state);
    }
    if let Some(limit) = overrides.max_tokens {
        session.settings.max_tokens = Some(limit);
        if let Some(state) = &mut restored {
            state.max_tokens = Some(limit);
        }
    }
    if let Some(limit) = overrides.max_model_interactions {
        session.settings.max_model_interactions = Some(limit);
        if let Some(state) = &mut restored {
            state.max_model_interactions = Some(limit);
        }
    }
    if let Some(state) = &restored
        && (overrides.max_tokens.is_some() || overrides.max_model_interactions.is_some())
    {
        crate::conversation::save_saved(
            io.files(),
            session.state.as_ref().context("resumed session path")?,
            state,
        )?;
    }
    session.config_path = Some(path.clone());
    // A file too large for the model's known window is refused before the
    // conversation opens; each worker checks again against the window the
    // provider reports.
    if let Some(agent) = &agent {
        agent.check_budget(crate::cli::model_context_window_tokens(
            &session.settings.model,
        ))?;
    }
    session.agent = agent;
    session.refresh_git();
    session.refresh_guidance();
    let palette = Palette::from_no_color(std::env::var_os("NO_COLOR").as_deref());
    let _screen = Screen::enter()?;
    let leaving = Arc::new(AtomicBool::new(false));
    let requested_exit = leaving.clone();
    // A termination signal asks the loop to leave, which interrupts any run
    // and waits for its worker. If that takes too long, the terminal is
    // restored and the process ends anyway.
    // The worker gets the standard grace from its own SIGINT, so the
    // conversation allows it a little longer before giving up on it.
    let signal = crate::signals::on_termination(
        crate::signals::GRACE + Duration::from_secs(1),
        move |_signal| requested_exit.store(true, Ordering::Relaxed),
        |signal| {
            Screen::restore();
            // The terminal may already be gone, so a failed write must not
            // panic this task before the exit below.
            let _ = writeln!(
                std::io::stderr(),
                "microgentic: {} ended the conversation before its run could stop",
                crate::signals::name(signal)
            );
            std::process::exit(crate::signals::exit_status(signal));
        },
    )?;
    let mut view = View {
        history: History::default(),
        input: String::new(),
        shell_mode: false,
        scroll: 0,
        status: Status::new(Phase::Ready, "Ready"),
        panel: None,
        context: None,
        standing: None,
        guidance_shown: Default::default(),
        context_panel: Default::default(),
        launching: false,
        home: std::env::var_os("HOME"),
    };
    view.history.reset();
    let resuming = restored.is_some();
    if let Some(state) = restored {
        view.history.restore(&state.messages, &io.credentials());
        view.history.start_block();
        let id = session
            .state
            .as_ref()
            .and_then(|path| path.parent())
            .and_then(|path| path.file_name())
            .unwrap_or_default()
            .to_string_lossy();
        view.history.push(
            Role::System,
            &format!(
                "Resumed {id}. Earlier tool results are historical; new work needs fresh checks.\n"
            ),
        );
        if let Some(error) = state.last_error {
            view.history
                .push(Role::Error, &format!("Previous request stopped: {error}\n"));
        }
        view.status = ready_for_next();
    }
    // The one real clock: every turn reads it once and passes the time on.
    let epoch = std::time::Instant::now();
    let (columns, lines) = terminal::size()?;
    view.launching = !resuming
        && launch::should_play(
            std::env::var_os("MICROGENTIC_NO_ANIMATION").as_deref(),
            std::env::var_os("TERM").as_deref(),
            columns,
            lines,
        );
    let mut conversation = Conversation {
        view,
        session,
        active: None,
        shell: None,
    };
    let mut command_io = SystemCommandIo {
        io: conversation.session.io.clone(),
    };
    let mut redraw = Redraw::new(palette);
    let outcome: Result<()> = async {
        loop {
            let now = epoch.elapsed();
            if leaving.load(Ordering::Relaxed) {
                if let Some(run) = &conversation.shell {
                    shell::ShellRun::cancel(run);
                }
                if let Some(run) = &mut conversation.active {
                    if !run.cancelled {
                        interrupt(run);
                    }
                } else {
                    break;
                }
            }
            let wait = conversation
                .turn(&mut redraw, now, &mut command_io, terminal::size, draw)
                .await?;
            if input::wait(wait)? == input::Wait::Closed {
                anyhow::bail!("the terminal closed; the conversation ended");
            }
            // A signal that arrived during the wait is handled at the top of
            // the loop, before crossterm touches a terminal that may be gone.
            if leaving.load(Ordering::Relaxed) {
                continue;
            }
            // crossterm reads only what the wait found. The terminal can still
            // close between the wait and this poll; the forced exit after a
            // hang-up's SIGHUP bounds that case.
            if !event::poll(Duration::ZERO)? {
                tokio::task::yield_now().await;
                continue;
            }
            let event = event::read()?;
            let size = terminal::size()?;
            let flow = handle_event(
                &mut conversation.view,
                &mut conversation.session,
                &mut conversation.active,
                &mut conversation.shell,
                event,
                size,
                epoch.elapsed(),
            )?;
            if flow == Flow::Leave {
                break;
            }
        }
        Ok(())
    }
    .await;
    signal.abort();
    if let Some(mut run) = conversation.active {
        interrupt(&mut run);
        // A display/input error still lets the runtime settle its own cancellation.
        let _ = run.result.await;
    }
    outcome
}

struct Conversation {
    view: View,
    session: Session,
    active: Option<ActiveRun>,
    shell: Option<shell::ShellRun>,
}

struct Redraw {
    palette: Palette,
    last_draw: Option<FrameSignature>,
}

impl Redraw {
    fn new(palette: Palette) -> Self {
        Self {
            palette,
            last_draw: None,
        }
    }
}

#[derive(PartialEq, Eq)]
struct FrameSignature {
    launch_tick: Option<u128>,
    spinner: Option<usize>,
    model: String,
    reasoning_effort: Option<String>,
    git: Option<status_bar::GitStatus>,
    guidance_count: usize,
    agent: Option<String>,
    context: Option<ContextUsage>,
    history_revision: usize,
    input: String,
    shell_mode: bool,
    scroll: usize,
    status: Status,
    panel: Option<Panel>,
    context_panel: (bool, u64, usize),
    size: (u16, u16),
}

impl Conversation {
    /// Poll pending work and emit a frame when the visible state changes.
    async fn turn(
        &mut self,
        redraw: &mut Redraw,
        now: Duration,
        io: &mut impl CommandIo,
        mut terminal_size: impl FnMut() -> std::io::Result<(u16, u16)>,
        emit: impl FnOnce(&[u8]) -> Result<()>,
    ) -> Result<Duration> {
        let Self {
            view,
            session,
            active,
            shell,
        } = self;
        advance_exchange(view, session, active, io).await?;
        if let Some(run) = active {
            view.status = Status::new(
                Phase::Working,
                format!(
                    "{} · {}s · Ctrl-C to cancel",
                    if run.cancelled {
                        "Cancellation requested"
                    } else {
                        &run.activity
                    },
                    now.saturating_sub(run.started).as_secs()
                ),
            );
        }
        if shell.as_ref().is_some_and(|run| run.result.is_finished()) {
            shell::finish(view, shell, session).await;
        }
        finish_model_listing(view, session).await;
        session.finish_git_refresh().await;
        session.finish_guidance_refresh().await;

        // Track animation frames only while an animation plays.
        let frame = spinner_frame(view, now);
        let launch = launch_elapsed(view, now);
        let signature = FrameSignature {
            launch_tick: launch.map(|elapsed| elapsed.as_millis() / LAUNCH_FRAME.as_millis()),
            spinner: frame,
            model: session.settings.model.clone(),
            reasoning_effort: session.settings.reasoning_effort.clone(),
            git: session.git.clone(),
            guidance_count: session.guidance_count(),
            agent: session.agent.as_ref().map(|agent| agent.name.clone()),
            context: view.context,
            history_revision: view.history.revision,
            input: view.input.clone(),
            shell_mode: view.shell_mode,
            scroll: view.scroll,
            status: view.status.clone(),
            panel: view.panel.clone(),
            context_panel: (
                view.context_panel.visible,
                view.context_panel.revision,
                view.context_panel.scroll(),
            ),
            size: terminal_size()?,
        };
        if redraw.last_draw.as_ref() != Some(&signature) {
            emit(&paint(
                view,
                session,
                frame.unwrap_or(0),
                launch,
                terminal_size()?,
                redraw.palette,
            )?)?;
            redraw.last_draw = Some(signature);
        }

        // A run or animation needs frequent turns. An idle screen can wait.
        Ok(if launch.is_some() {
            LAUNCH_FRAME
        } else if active.is_some() || shell.is_some() || frame.is_some() {
            BUSY_WAIT
        } else {
            IDLE_WAIT
        })
    }
}

async fn advance_exchange(
    view: &mut View,
    session: &mut Session,
    active: &mut Option<ActiveRun>,
    io: &mut impl CommandIo,
) -> Result<()> {
    if let Some(run) = active {
        while let Ok(event) = run.events.try_recv() {
            apply_event(view, run, event);
        }
    }
    if active.as_ref().is_some_and(|run| run.result.is_finished()) {
        let run = active.take().expect("completed run exists");
        match run.result.await.context("waiting for agent run")? {
            Ok(output) if output.status.success() && run.terminal_reported => {
                view.status = ready_for_next();
            }
            Ok(output) => {
                if !run.terminal_reported {
                    view.history.start_line();
                    view.history.push(Role::Error, &format!(
                        "[Request stopped; any unfinished reply is incomplete]\nRun error: {}\n",
                        String::from_utf8_lossy(&output.stderr)
                    ));
                }
                view.status = stopped();
            }
            Err(error) => {
                view.history.start_line();
                view.history
                    .push(Role::Error, &format!("Run error: {error}\n"));
                view.status = Status::new(Phase::Stopped, "Run could not start.");
            }
        }
        // Calls that never reported a result must not spin on, and
        // thinking cut off by the run's end must not stay expanded.
        view.history.end_thinking(Ending::Stopped);
        view.history.stop_running();
        session.request_git_refresh(io);
        session.request_guidance_refresh(io);
        session.refresh_summary();
        view.scroll = 0;
    }
    Ok(())
}

fn create_session(io: &RunIo, root: &std::path::Path) -> Result<PathBuf> {
    let files = io.files();
    let state = crate::preferences::state_root_in(io)?;
    files.create_dir_all(&state)?;
    if files.canonicalize(&state)?.starts_with(root) {
        anyhow::bail!(
            "Microgentic state must be outside the project; set XDG_STATE_HOME to another directory"
        );
    }
    Ok(files
        .create_unique_dir(&state, "session-")?
        .join("conversation.json"))
}

fn ready_for_next() -> Status {
    Status::new(Phase::Ready, "Ready for your next message. Esc to quit.")
}

fn stopped() -> Status {
    Status::new(Phase::Stopped, "Stopped. You can follow up or Esc to quit.")
}

/// Show a path under the home directory as `~/…`, so the evidence footer
/// fits more often. Other paths are unchanged.
fn home_relative(path: &str, home: Option<&std::ffi::OsStr>) -> String {
    let home = home.and_then(|home| home.to_str()).unwrap_or_default();
    match path.strip_prefix(home) {
        Some(rest) if !home.is_empty() && rest.starts_with('/') => format!("~{rest}"),
        _ => path.to_owned(),
    }
}

/// The runtime runs a batch in order, so the oldest running call is the
/// one executing; later calls in the batch are still waiting.
fn tool_activity(history: &History) -> String {
    match history.oldest_running() {
        Some(name) => format!("Using {name}"),
        None => "Working".into(),
    }
}

fn apply_event(view: &mut View, run: &mut ActiveRun, event: ConversationEvent) {
    match event {
        ConversationEvent::ReplyStarted => {
            // A new model turn: thinking left open by the last turn collapses.
            view.history.end_thinking(Ending::TurnEnded);
            view.history.start_line();
            view.history.begin_reply();
            if !run.replied {
                view.history.push(Role::AgentLabel, "Microgentic:");
                view.history.push(Role::Plain, " ");
                run.replied = true;
            }
            if !run.streamed_text.is_empty() && !run.streamed_text.ends_with('\n') {
                run.streamed_text.push('\n');
            }
            run.activity = "Waiting for response".into();
        }
        ConversationEvent::ThinkingDelta { text } => {
            view.history.think(&text);
        }
        ConversationEvent::GuidanceInjected { path } => {
            view.guidance_shown.insert(path);
        }
        ConversationEvent::Content { text } => {
            view.history.push_reply(&text);
            run.streamed_text.push_str(&text);
            run.activity = "Replying".into();
        }
        ConversationEvent::ToolStarted {
            call_id,
            name,
            arguments,
        } => {
            // Evidence follows project work; arithmetic alone is not that.
            run.used_project_tools |= touches_project(&name);
            view.history
                .start_tool(ToolLine::started(&call_id, &name, &arguments));
            run.activity = tool_activity(&view.history);
        }
        ConversationEvent::ToolFinished {
            call_id,
            name,
            ok,
            preview,
        } => {
            let note = result_note(&name, ok, &preview);
            view.history
                .finish_tool_with_result(&call_id, &name, ok, note);
            run.activity = tool_activity(&view.history);
        }
        ConversationEvent::ContextUsage {
            used_tokens,
            window_tokens,
            standing_items,
        } => {
            view.context = Some(ContextUsage {
                used_tokens,
                window_tokens,
            });
            if standing_items.is_some() {
                view.standing = standing_items;
            }
        }
        ConversationEvent::ContextSnapshot { snapshot } => {
            view.context_panel.receive(snapshot);
        }
        ConversationEvent::Activity { message } => {
            if message.starts_with("Context shortened") {
                view.history.start_line();
                view.history.push(Role::Muted, &format!("  {message}\n"));
            }
            run.activity = message;
        }
        ConversationEvent::Finished { summary } => {
            view.history.end_thinking(Ending::TurnEnded);
            view.history.stop_running();
            let final_summary = summary["final_summary"].as_str().unwrap_or("No summary");
            if run.streamed_text.is_empty() || !run.streamed_text.contains(final_summary) {
                view.history.start_line();
                view.history
                    .push(Role::Plain, &format!("Result: {final_summary}\n"));
            }
            // A run that did not finish its work says why, in the runtime's
            // words; an ordinary reply needs no scorecard.
            let unfinished = unfinished_outcome(&summary);
            if let Some(outcome) = &unfinished {
                view.history.start_line();
                view.history.push(Role::Error, &format!("{outcome}\n"));
            }
            // Trace visibility follows this exchange's actual work, never its
            // wording or tool history retained from an earlier prompt.
            if run.used_project_tools {
                for line in run_report_lines(&summary) {
                    view.history.start_line();
                    view.history.push(Role::Evidence, &format!("{line}\n"));
                }
                view.history.start_line();
                let trace = summary["trace_file"].as_str().unwrap_or("unknown");
                let evidence =
                    format!("Evidence: {}\n", home_relative(trace, view.home.as_deref()));
                view.history.push(Role::Evidence, &evidence);
            }
            view.status = if unfinished.is_some() {
                stopped()
            } else {
                ready_for_next()
            };
            run.terminal_reported = true;
        }
        ConversationEvent::Failed { message } => {
            view.history.end_thinking(Ending::Stopped);
            view.history.stop_running();
            view.history.start_line();
            view.history.push(
                Role::Error,
                &format!("[Request stopped; unfinished reply is incomplete]\n{message}\n"),
            );
            view.status = stopped();
            run.terminal_reported = true;
        }
    }
}

/// What the exchange changed and checked, as the command line reports it,
/// each line starting with a capital. A summary without the report renders
/// nothing.
fn run_report_lines(summary: &serde_json::Value) -> Vec<String> {
    let (Ok(changes), Ok(checks)) = (
        serde_json::from_value::<crate::run_report::WorkspaceChanges>(summary["changes"].clone()),
        serde_json::from_value::<crate::run_report::RunChecks>(summary["checks"].clone()),
    ) else {
        return Vec::new();
    };
    crate::run_report::report_lines(&changes, &checks)
        .into_iter()
        .map(|line| {
            let mut chars = line.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().chain(chars).collect())
                .unwrap_or_default()
        })
        .collect()
}

/// The run outcome in a finished worker's summary, when the run did not
/// finish its work. A summary without a readable outcome counts as finished.
fn unfinished_outcome(summary: &serde_json::Value) -> Option<crate::outcome::RunOutcome> {
    serde_json::from_value::<crate::outcome::RunOutcome>(summary["outcome"].clone())
        .ok()
        .filter(|outcome| !outcome.is_success())
}

/// Only our worker is signalled; its runtime owns cancellation and cleanup.
fn interrupt(run: &mut ActiveRun) {
    run.control.interrupt();
    run.cancelled = true;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preferences::Preferences;
    use crate::project_io::ProjectIo;
    use styled::rows_text;

    fn session() -> Session {
        let mut session = Session::new(
            crate::project_io::memory::MemoryProject::new().run_io(),
            PathBuf::from("/p"),
            Preferences {
                model: "first".into(),
                reasoning_effort: Some("low".into()),
                ..Default::default()
            },
        );
        session.state = Some(PathBuf::from("/state/session-1/conversation.json"));
        session
    }

    fn view() -> View {
        let mut view = View {
            history: History::default(),
            input: String::new(),
            shell_mode: false,
            scroll: 3,
            status: Status::new(Phase::Ready, "Ready"),
            panel: None,
            context: None,
            standing: None,
            guidance_shown: Default::default(),
            context_panel: Default::default(),
            launching: false,
            home: None,
        };
        view.history.reset();
        view
    }

    fn history_text(view: &View) -> String {
        view.history
            .render(0, 200)
            .runs
            .iter()
            .map(|(_, text)| text.as_str())
            .collect()
    }

    #[test]
    fn shell_mode_changes_prompt_and_ctrl_c_returns_to_agent_even_when_empty() {
        let mut view = view();
        let session = session();
        let mut run = None;
        for draft in ["", "touch should-not-run"] {
            assert!(shell::key(
                &mut view,
                &session,
                &mut run,
                event::KeyEvent::new(KeyCode::Char('!'), KeyModifiers::SHIFT),
                false
            ));
            view.input = draft.into();
            let scene = compose(&view, &session, 0, 100, 24);
            assert!(scene.rest.find("! ").is_some());
            assert!(
                hints(&view, None)
                    .runs
                    .iter()
                    .any(|(_, text)| text.contains("Enter run"))
            );
            assert!(shell::key(
                &mut view,
                &session,
                &mut run,
                event::KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                false
            ));
            assert!(!view.shell_mode);
            assert!(view.input.is_empty());
            assert!(run.is_none());
        }
        view.input = "Tell me!".into();
        assert!(!shell::key(
            &mut view,
            &session,
            &mut run,
            key(KeyCode::Char('!')),
            false
        ));
        assert!(!view.shell_mode);
    }

    #[test]
    fn shell_draft_waits_for_agent_reply_and_slash_commands_stay_shell_text() {
        let mut view = view();
        let session = session();
        let mut run = None;
        shell::key(&mut view, &session, &mut run, key(KeyCode::Char('!')), true);
        view.input = "/bin/echo hello".into();
        assert!(shell::key(
            &mut view,
            &session,
            &mut run,
            key(KeyCode::Tab),
            true
        ));
        assert!(shell::key(
            &mut view,
            &session,
            &mut run,
            key(KeyCode::Enter),
            true
        ));
        assert_eq!(view.input, "/bin/echo hello");
        assert!(view.shell_mode);
        assert!(run.is_none());
    }

    #[test]
    fn a_shell_command_that_cannot_start_returns_to_the_agent_with_a_visible_error() {
        let mut view = view();
        let mut run = None;
        let error = std::io::Error::other("no such directory");
        shell::show_start(&mut view, &mut run, Err(error));
        assert!(run.is_none());
        assert!(history_text(&view).contains("Could not start shell command: no such directory\n"));
        assert_eq!(view.status, ready_for_next());
    }

    #[test]
    fn a_finished_shell_command_shows_both_outputs_and_its_status() {
        use crate::project_io::memory::Reply;
        let mut view = view();
        let output = Reply::exit(7)
            .stdout("hello shell")
            .stderr("failure detail")
            .output();
        shell::show_result(&mut view, Ok(Ok(output)));
        let history = history_text(&view);
        assert!(history.contains("hello shell\n"), "{history}");
        assert!(history.contains("failure detail\n"), "{history}");
        assert!(history.contains("exit status: 7"), "{history}");
        assert_eq!(view.status, ready_for_next());
        assert_eq!(view.scroll, 0);
    }

    #[tokio::test]
    #[ignore = "integration: a real shell"]
    async fn shell_start_failure_returns_to_agent_with_a_visible_error() {
        let mut view = view();
        let workspace = tempfile::tempdir().unwrap();
        let mut session = session();
        session.io.project = ProjectIo::real();
        session.root = workspace.path().join("missing-directory");
        let mut run = None;
        shell::key(
            &mut view,
            &session,
            &mut run,
            key(KeyCode::Char('!')),
            false,
        );
        view.input = "printf hello".into();
        shell::key(&mut view, &session, &mut run, key(KeyCode::Enter), false);
        assert!(!view.shell_mode);
        assert!(run.is_none());
        assert!(history_text(&view).contains("Could not start shell command:"));
        assert_eq!(view.status, ready_for_next());
    }

    #[tokio::test]
    #[ignore = "integration: a real shell"]
    async fn shell_enter_executes_in_project_and_shows_output_without_starting_conversation() {
        let workspace = tempfile::tempdir().unwrap();
        let mut session = session();
        session.io.project = ProjectIo::real();
        session.root = workspace.path().to_owned();
        session.state = None;
        let mut view = view();
        let mut run = None;
        shell::key(
            &mut view,
            &session,
            &mut run,
            key(KeyCode::Char('!')),
            false,
        );
        view.input =
            "printf 'hello shell'; printf 'failure detail' >&2; printf data > result; exit 7"
                .into();
        assert!(shell::key(
            &mut view,
            &session,
            &mut run,
            key(KeyCode::Enter),
            false
        ));
        assert!(!view.shell_mode);
        assert!(view.input.is_empty());
        assert!(run.is_some());
        // Enter cannot start an agent exchange while the shell is active.
        view.input = "next message".into();
        assert!(shell::key(
            &mut view,
            &session,
            &mut run,
            key(KeyCode::Enter),
            false
        ));
        assert_eq!(view.input, "next message");
        shell::finish(&mut view, &mut run, &mut session).await;
        assert!(run.is_none());
        assert!(session.state.is_none());
        assert_eq!(
            std::fs::read_to_string(workspace.path().join("result")).unwrap(),
            "data"
        );
        let history = history_text(&view);
        assert!(history.contains("hello shell\n"), "{history}");
        assert!(history.contains("failure detail\n"), "{history}");
        assert!(history.contains("exit status: 7"), "{history}");
        assert_eq!(view.status, ready_for_next());
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "integration: a real shell, mkfifo"]
    async fn shell_ctrl_c_kills_the_command_and_its_descendants() {
        use std::io::{BufRead, Read};
        let workspace = tempfile::tempdir().unwrap();
        for name in ["events", "control"] {
            assert!(
                std::process::Command::new("mkfifo")
                    .arg(workspace.path().join(name))
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let _control = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(workspace.path().join("control"))
            .unwrap();
        let events = workspace.path().join("events");
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let reader = std::thread::spawn(move || {
            let mut input = std::io::BufReader::new(std::fs::File::open(events).unwrap());
            let mut line = String::new();
            input.read_line(&mut line).unwrap();
            ready_tx.send(line).unwrap();
            let mut tail = String::new();
            input.read_to_string(&mut tail).unwrap();
            tail
        });
        let mut session = session();
        session.io.project = ProjectIo::real();
        session.root = workspace.path().to_owned();
        session.state = None;
        let mut view = view();
        let mut run = None;
        shell::key(
            &mut view,
            &session,
            &mut run,
            key(KeyCode::Char('!')),
            false,
        );
        view.input = "(exec 3>events; printf 'ready\\n' >&3; read -r release < control; printf late > late) & wait".into();
        shell::key(&mut view, &session, &mut run, key(KeyCode::Enter), false);
        assert_eq!(ready_rx.await.unwrap(), "ready\n");
        assert!(shell::key(
            &mut view,
            &session,
            &mut run,
            event::KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            false
        ));
        shell::finish(&mut view, &mut run, &mut session).await;
        assert_eq!(reader.join().unwrap(), "");
        assert!(!workspace.path().join("late").exists());
        assert_eq!(view.status, ready_for_next());
    }

    #[tokio::test]
    async fn empty_shell_enter_returns_to_agent_without_starting_process() {
        let mut view = view();
        let session = session();
        let mut run = None;
        shell::key(
            &mut view,
            &session,
            &mut run,
            key(KeyCode::Char('!')),
            false,
        );
        assert!(shell::key(
            &mut view,
            &session,
            &mut run,
            key(KeyCode::Enter),
            false
        ));
        assert!(!view.shell_mode);
        assert!(run.is_none());
    }

    #[test]
    fn status_labels_carry_meaning_without_colour() {
        let line = Status::new(Phase::Stopped, "Stopped. You can follow up or Esc to quit.").line();
        assert_eq!(
            rows_text(&wrap(&line, 80)),
            ["● Stopped. You can follow up or Esc to quit."]
        );
        assert_eq!(line.runs[0].0, Role::Stopped);
    }

    /// A finished placeholder run that stands in for an active reply.
    fn placeholder_run() -> ActiveRun {
        let (_sender, events) = unbounded_channel();
        ActiveRun {
            control: crate::project_io::memory::no_command(),
            started: Duration::ZERO,
            cancelled: false,
            result: tokio::spawn(async { Err(std::io::Error::other("unused")) }),
            events,
            activity: String::new(),
            streamed_text: String::new(),
            replied: false,
            used_project_tools: false,
            terminal_reported: false,
        }
    }

    #[tokio::test]
    async fn tool_calls_render_as_one_line_each_under_the_reply() {
        let mut view = view();
        let mut run = placeholder_run();
        let events = [
            ConversationEvent::ReplyStarted,
            ConversationEvent::Content {
                text: "Checking.".into(),
            },
            ConversationEvent::ToolStarted {
                call_id: "a".into(),
                name: "read_file".into(),
                arguments: serde_json::json!({"path": "notes.txt", "line_start": 1, "line_end": 2}),
            },
            ConversationEvent::ToolStarted {
                call_id: "b".into(),
                name: "shell_command".into(),
                arguments: serde_json::json!({"command": "read -r release < tool-control"}),
            },
        ];
        for event in events {
            apply_event(&mut view, &mut run, event);
        }
        // read_file started first, so it is the call executing.
        assert_eq!(run.activity, "Using read_file");
        assert!(view.history.has_running());
        apply_event(
            &mut view,
            &mut run,
            ConversationEvent::ToolFinished {
                call_id: "b".into(),
                name: "shell_command".into(),
                ok: false,
                preview: String::new(),
            },
        );
        assert_eq!(run.activity, "Using read_file");
        apply_event(
            &mut view,
            &mut run,
            ConversationEvent::ToolFinished {
                call_id: "a".into(),
                name: "read_file".into(),
                ok: true,
                preview: String::new(),
            },
        );
        for event in [
            ConversationEvent::ReplyStarted,
            ConversationEvent::Content {
                text: "Done.".into(),
            },
            ConversationEvent::Finished {
                summary: serde_json::json!({"final_summary": "Done.", "trace_file": "t.jsonl"}),
            },
        ] {
            apply_event(&mut view, &mut run, event);
        }
        let text = history_text(&view);
        assert!(
            text.ends_with(
                "Microgentic: Checking.\n  ✓ read_file notes.txt:1-2\n  ✗ shell_command read -r release < tool-control\n\nDone.\nEvidence: t.jsonl\n"
            ),
            "{text}"
        );
        assert!(!text.contains("Using") && !text.contains("finished"));
    }

    /// A run that did not finish its work says why under the reply and
    /// stops; a finished reply, with or without an outcome field, is just
    /// ready for the next message.
    #[tokio::test]
    async fn an_unfinished_outcome_is_shown_and_stops_the_status() {
        let mut withheld = view();
        let mut withheld_run = placeholder_run();
        for event in [
            ConversationEvent::ReplyStarted,
            ConversationEvent::Content {
                text: "DONE".into(),
            },
            ConversationEvent::Finished {
                summary: serde_json::json!({
                    "final_summary": "DONE",
                    "trace_file": "t.jsonl",
                    "outcome": {
                        "kind": "withheld",
                        "gate": "validation",
                        "detail": "edits were not validated before the reply",
                    },
                }),
            },
        ] {
            apply_event(&mut withheld, &mut withheld_run, event);
        }
        let text = history_text(&withheld);
        assert!(
            text.ends_with(
                "DONE\ncompletion withheld by the validation gate: edits were not validated before the reply\n"
            ),
            "{text}"
        );
        assert_eq!(
            rows_text(&wrap(&withheld.status.line(), 80)),
            ["● Stopped. You can follow up or Esc to quit."]
        );

        for outcome in [
            serde_json::json!({"kind": "replied"}),
            serde_json::Value::Null,
        ] {
            let mut view = view();
            let mut run = placeholder_run();
            for event in [
                ConversationEvent::ReplyStarted,
                ConversationEvent::Content {
                    text: "Hello.".into(),
                },
                ConversationEvent::Finished {
                    summary: serde_json::json!({
                        "final_summary": "Hello.",
                        "trace_file": "t.jsonl",
                        "outcome": outcome,
                    }),
                },
            ] {
                apply_event(&mut view, &mut run, event);
            }
            let text = history_text(&view);
            assert!(text.ends_with("Microgentic: Hello."), "{text}");
            assert_eq!(
                rows_text(&wrap(&view.status.line(), 80)),
                ["● Ready for your next message. Esc to quit."]
            );
        }
    }

    /// After project-tool work the exchange says what changed and what was
    /// checked, between the outcome and the evidence line; a reply with no
    /// project tools shows none of it.
    #[tokio::test]
    async fn the_run_report_follows_project_tool_work_before_the_evidence_line() {
        let report = serde_json::json!({
            "final_summary": "Fixed it.",
            "trace_file": "t.jsonl",
            "outcome": {"kind": "replied"},
            "changes": {
                "complete": true,
                "note": null,
                "files": [
                    {"path": "src/parser.rs", "change": "modified", "edited_before_run": true},
                    {"path": "notes/new.md", "change": "created", "edited_before_run": false},
                ],
                "edited_before_run": ["src/parser.rs"],
            },
            "checks": {
                "declared": [],
                "observed": [{"command": "cargo test", "exit_code": 101}],
                "unchecked_paths": ["src/parser.rs"],
            },
        });
        let mut worked = view();
        let mut worked_run = placeholder_run();
        for event in [
            ConversationEvent::ReplyStarted,
            tool(
                "a",
                "edit_file",
                serde_json::json!({"path": "src/parser.rs"}),
            ),
            ConversationEvent::ToolFinished {
                call_id: "a".into(),
                name: "edit_file".into(),
                ok: true,
                preview: String::new(),
            },
            ConversationEvent::ReplyStarted,
            ConversationEvent::Content {
                text: "Fixed it.".into(),
            },
            ConversationEvent::Finished {
                summary: report.clone(),
            },
        ] {
            apply_event(&mut worked, &mut worked_run, event);
        }
        let text = history_text(&worked);
        assert!(
            text.ends_with(
                "Fixed it.\nChanged 2 files: src/parser.rs (modified, edited before the run), notes/new.md (created)\nCommands run: `cargo test` exit 101\nUnchecked: src/parser.rs changed after the last passing check\nEvidence: t.jsonl\n"
            ),
            "{text}"
        );

        let mut chat = view();
        let mut chat_run = placeholder_run();
        for event in [
            ConversationEvent::ReplyStarted,
            ConversationEvent::Content {
                text: "Fixed it.".into(),
            },
            ConversationEvent::Finished { summary: report },
        ] {
            apply_event(&mut chat, &mut chat_run, event);
        }
        let text = history_text(&chat);
        assert!(text.ends_with("Microgentic: Fixed it."), "{text}");
    }

    fn tool(id: &str, name: &str, arguments: serde_json::Value) -> ConversationEvent {
        ConversationEvent::ToolStarted {
            call_id: id.into(),
            name: name.into(),
            arguments,
        }
    }

    fn done(id: &str, name: &str) -> ConversationEvent {
        ConversationEvent::ToolFinished {
            call_id: id.into(),
            name: name.into(),
            ok: true,
            preview: String::new(),
        }
    }

    fn content(text: &str) -> ConversationEvent {
        ConversationEvent::Content { text: text.into() }
    }

    /// The content chunks and tool calls of a real oMLX run (Qwen3.8-27B,
    /// 2026-10-15), where whitespace-only chunks before each tool group
    /// opened blank rows.
    #[tokio::test]
    async fn the_real_run_shows_no_blank_rows_between_tool_groups() {
        use serde_json::json;
        let mut view = view();
        let mut run = placeholder_run();
        let turns: Vec<Vec<ConversationEvent>> = vec![
            vec![
                content("\n\n"),
                content("\n"),
                content("\n"),
                tool(
                    "t1",
                    "shell_command",
                    json!({"command": "grep -rniE \"pacing\" src | head"}),
                ),
                tool("t2", "shell_command", json!({"command": "ls src/tui"})),
                tool("t3", "list_tree", json!({"path": ".", "max_depth": 3})),
                done("t1", "shell_command"),
                done("t2", "shell_command"),
                done("t3", "list_tree"),
            ],
            vec![
                content("\n\n"),
                tool("t4", "read_file", json!({"path": "src/tui/launch.rs"})),
                done("t4", "read_file"),
            ],
            vec![
                content("\n\n"),
                tool(
                    "t5",
                    "shell_command",
                    json!({"command": "grep -rn \"PACE\" src/tui"}),
                ),
                done("t5", "shell_command"),
            ],
            vec![
                content("\n\n"),
                tool(
                    "t6",
                    "read_file",
                    json!({"path": "src/tui/mod.rs", "line_start": 460, "line_end": 540}),
                ),
                done("t6", "read_file"),
            ],
            vec![
                content("\n\n"),
                content("Found"),
                content(" it."),
                content(" The pace is set by `PACE`.\n\n"),
                content("```rust\nconst PACE: f64 = 2.0;\n```"),
            ],
        ];
        for events in turns {
            apply_event(&mut view, &mut run, ConversationEvent::ReplyStarted);
            for event in events {
                apply_event(&mut view, &mut run, event);
            }
        }
        let text = history_text(&view);
        let exchange = &text[text.find("Microgentic:").unwrap()..];
        assert_eq!(
            exchange,
            "Microgentic: \n  ✓ shell_command grep -rniE \"pacing\" src | head\n  ✓ shell_command ls src/tui\n  ✓ list_tree . depth 3\n  ✓ read_file src/tui/launch.rs\n  ✓ shell_command grep -rn \"PACE\" src/tui\n  ✓ read_file src/tui/mod.rs:460-540\n\nFound it. The pace is set by `PACE`.\n\n```rust\nconst PACE: f64 = 2.0;\n```"
        );
        assert!(!text.contains("\n\n\n"));
    }

    #[test]
    fn evidence_paths_under_home_start_with_a_tilde() {
        use std::ffi::OsStr;
        let home = Some(OsStr::new("/Users/svetzal"));
        assert_eq!(
            home_relative("/Users/svetzal/.local/state/run/t.jsonl", home),
            "~/.local/state/run/t.jsonl"
        );
        assert_eq!(
            home_relative("/Users/svetzalx/t.jsonl", home),
            "/Users/svetzalx/t.jsonl"
        );
        assert_eq!(home_relative("/tmp/t.jsonl", home), "/tmp/t.jsonl");
        assert_eq!(home_relative("/tmp/t.jsonl", None), "/tmp/t.jsonl");
        assert_eq!(
            home_relative("/tmp/t.jsonl", Some(OsStr::new(""))),
            "/tmp/t.jsonl"
        );
    }

    #[tokio::test]
    async fn a_failed_run_stops_calls_that_were_still_running() {
        let mut view = view();
        let mut run = placeholder_run();
        apply_event(&mut view, &mut run, ConversationEvent::ReplyStarted);
        apply_event(
            &mut view,
            &mut run,
            ConversationEvent::ToolStarted {
                call_id: "a".into(),
                name: "list_tree".into(),
                arguments: serde_json::json!({"path": "src", "max_depth": 2}),
            },
        );
        apply_event(
            &mut view,
            &mut run,
            ConversationEvent::Failed {
                message: "cancelled".into(),
            },
        );
        assert!(!view.history.has_running());
        assert!(
            history_text(&view).contains("  – list_tree src depth 2 · stopped\n[Request stopped")
        );
    }

    fn key(code: KeyCode) -> event::KeyEvent {
        event::KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn the_effort_picker_changes_effort_or_cancels_without_change() {
        let mut view = view();
        let mut session = session();
        session.state = None;
        run_command(&mut view, &mut session, Command::ShowEffort);
        assert!(matches!(view.panel, Some(Panel::Choose(_))));
        // The current value ("low") starts selected; Down moves to "medium".
        assert!(handle_panel_key(
            &mut view,
            &mut session,
            key(KeyCode::Down)
        ));
        assert!(handle_panel_key(
            &mut view,
            &mut session,
            key(KeyCode::Enter)
        ));
        assert!(view.panel.is_none());
        assert_eq!(session.settings.reasoning_effort.as_deref(), Some("medium"));
        assert!(history_text(&view).contains("Effort set to medium for the next request."));

        run_command(&mut view, &mut session, Command::ShowEffort);
        handle_panel_key(&mut view, &mut session, key(KeyCode::Home));
        handle_panel_key(&mut view, &mut session, key(KeyCode::Esc));
        assert!(view.panel.is_none());
        assert_eq!(session.settings.reasoning_effort.as_deref(), Some("medium"));

        run_command(&mut view, &mut session, Command::ShowEffort);
        handle_panel_key(&mut view, &mut session, key(KeyCode::Home));
        handle_panel_key(&mut view, &mut session, key(KeyCode::Enter));
        assert_eq!(
            session.settings.reasoning_effort, None,
            "default unsets effort"
        );
    }

    #[test]
    fn ctrl_c_closes_an_open_panel_and_other_keys_are_held() {
        let mut view = view();
        let mut session = session();
        run_command(&mut view, &mut session, Command::ShowEffort);
        assert!(handle_panel_key(
            &mut view,
            &mut session,
            key(KeyCode::Char('x'))
        ));
        assert!(view.panel.is_some() && view.input.is_empty());
        let ctrl_c = event::KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(handle_panel_key(&mut view, &mut session, ctrl_c));
        assert!(view.panel.is_none());
        assert!(
            !handle_panel_key(&mut view, &mut session, ctrl_c),
            "a closed panel took a key"
        );
    }

    #[tokio::test]
    async fn the_model_picker_opens_when_the_listing_arrives() {
        let mut view = view();
        let mut session = session();
        session.model_listing = Some(tokio::spawn(async {
            Ok(vec!["first".to_owned(), "second".to_owned()])
        }));
        run_command(&mut view, &mut session, Command::ShowModel);
        assert!(matches!(view.panel, Some(Panel::Loading(_))));
        while !session.model_listing.as_ref().unwrap().is_finished() {
            tokio::task::yield_now().await;
        }
        finish_model_listing(&mut view, &mut session).await;
        handle_panel_key(&mut view, &mut session, key(KeyCode::Down));
        handle_panel_key(&mut view, &mut session, key(KeyCode::Enter));
        assert_eq!(session.settings.model, "second");
        assert!(
            session.state.is_none(),
            "a model change kept the old conversation"
        );
    }

    #[tokio::test]
    async fn a_cancelled_or_failed_listing_never_opens_a_picker() {
        let mut view = view();
        let mut session = session();
        session.model_listing = Some(tokio::spawn(async { Ok(vec!["first".to_owned()]) }));
        run_command(&mut view, &mut session, Command::ShowModel);
        handle_panel_key(&mut view, &mut session, key(KeyCode::Esc));
        while !session.model_listing.as_ref().unwrap().is_finished() {
            tokio::task::yield_now().await;
        }
        finish_model_listing(&mut view, &mut session).await;
        assert!(view.panel.is_none());

        session.model_listing = Some(tokio::spawn(async { Err("refused".to_owned()) }));
        run_command(&mut view, &mut session, Command::ShowModel);
        while !session.model_listing.as_ref().unwrap().is_finished() {
            tokio::task::yield_now().await;
        }
        finish_model_listing(&mut view, &mut session).await;
        assert!(view.panel.is_none());
        assert!(history_text(&view).ends_with("Could not list models from omlx: refused\n"));
    }

    fn bar_text(view: &View, session: &Session) -> String {
        join_segments(&status_segments(&bar_state(view, session), 200))
            .runs
            .iter()
            .map(|(_, text)| text.as_str())
            .collect()
    }

    #[tokio::test]
    async fn the_gauge_follows_ledger_events_and_resets_with_the_conversation() {
        use session::tests::{MemoryIo, submit};

        let mut view = view();
        let mut session = session();
        let mut io = MemoryIo::default();
        session.settings.model = "qwen3.8:27b-mxfp8".into();
        // A known window shows an empty gauge before the first request.
        assert!(bar_text(&view, &session).ends_with("📁 p  ctx:[··········]0%"));
        let mut run = placeholder_run();
        apply_event(
            &mut view,
            &mut run,
            ConversationEvent::ContextUsage {
                used_tokens: 81_265,
                window_tokens: Some(262_144),
                standing_items: None,
            },
        );
        assert!(bar_text(&view, &session).ends_with("ctx:[███·······]31%"));
        submit(&mut view, &mut session, &mut io, "/clear");
        assert!(bar_text(&view, &session).ends_with("ctx:[··········]0%"));

        // An unknown window shows the estimate alone, and nothing before it.
        submit(&mut view, &mut session, &mut io, "/model test-model");
        assert!(bar_text(&view, &session).ends_with("📁 p"));
        apply_event(
            &mut view,
            &mut run,
            ConversationEvent::ContextUsage {
                used_tokens: 12_400,
                window_tokens: None,
                standing_items: None,
            },
        );
        assert!(bar_text(&view, &session).ends_with("ctx: 12.4k"));
        assert!(bar_text(&view, &session).starts_with("🤖 test-model  🧠 low  📁 p"));
    }

    #[test]
    fn the_launch_animation_lands_on_the_real_resting_screen() {
        let view = view();
        let session = session();
        let scene = compose(&view, &session, 0, 90, 24);
        assert_eq!(scene.rest.find("Microgentic"), Some((0, 9)));
        assert_eq!(launch::frame(&scene, launch::duration()), scene.rest);
        // Mid-way the real status bar is sprouting below the landed word.
        let sprouting = launch::frame(&scene, launch::start_of(9));
        assert!(sprouting.row_text(scene.bar_row).starts_with(" 🤖 first"));
        assert_eq!(sprouting.role_at(0, 9), Some(Role::Wordmark));
        assert_eq!(scene.rest.role_at(0, 9), Some(Role::Muted));
    }

    #[test]
    fn the_context_panel_takes_the_right_side_above_a_full_width_status_bar() {
        let mut view = view();
        view.scroll = 0;
        let session = session();
        view.history
            .push(Role::Plain, &format!("{}\n", "conversation ".repeat(30)));
        view.input = "a draft ".repeat(20);
        view.context_panel.toggle();
        let (columns, lines) = (100, 24);
        let split = context_panel::split(columns, lines).unwrap();
        let scene = compose(&view, &session, 0, columns, lines);
        assert_eq!(
            scene.rest.find("Context of the latest request"),
            Some((0, split.column))
        );
        assert_eq!(scene.rest.find("No request yet."), Some((1, split.column)));
        for row in 0..scene.bar_row {
            let text = scene.rest.row_text(row);
            assert_eq!(
                text.chars().nth(split.separator),
                Some('│'),
                "row {row}: {text:?}"
            );
            assert!(
                !text
                    .chars()
                    .take(split.separator)
                    .collect::<String>()
                    .ends_with(|c: char| c != ' '),
                "the conversation ran into the separator on row {row}: {text:?}"
            );
        }
        // Wrapping follows the narrower width; nothing is clipped.
        let left: String = (0..scene.bar_row)
            .map(|row| {
                scene
                    .rest
                    .row_text(row)
                    .chars()
                    .take(split.separator)
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(left.matches("conversation").count(), 30, "{left}");
        // The status bar and hints keep the whole width.
        assert!(scene.rest.row_text(scene.bar_row).starts_with(" 🤖 first"));
        assert!(
            scene
                .rest
                .row_text(scene.hint_row)
                .contains("Alt-PgUp/PgDn context | Ctrl-O hide")
        );
    }

    #[test]
    fn a_terminal_too_small_for_the_panel_keeps_the_layout_and_says_why() {
        let mut view = view();
        view.context_panel.toggle();
        let session = session();
        let scene = compose(&view, &session, 0, 70, 24);
        assert!(scene.rest.find("│").is_none());
        assert!(scene.rest.find("Context of the latest request").is_none());
        assert_eq!(
            scene.rest.row_text(scene.hint_row),
            format!(" {}", context_panel::too_small_hint())
        );
        // Command hints still win while one is typed.
        view.input = "/he".into();
        let scene = compose(&view, &session, 0, 70, 24);
        assert!(scene.rest.row_text(scene.hint_row).starts_with(" /help"));
    }

    #[test]
    fn ctrl_o_toggles_the_panel_and_modified_page_keys_scroll_it_only_when_shown() {
        let mut view = view();
        let ctrl_o = event::KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);
        let alt_page_up = event::KeyEvent::new(KeyCode::PageUp, KeyModifiers::ALT);
        let shift_page_down = event::KeyEvent::new(KeyCode::PageDown, KeyModifiers::SHIFT);
        let wide = (120, 40);
        assert!(!handle_context_key(&mut view, alt_page_up, wide));
        assert!(handle_context_key(&mut view, ctrl_o, wide));
        assert!(view.context_panel.visible);
        assert!(handle_context_key(&mut view, alt_page_up, wide));
        assert!(handle_context_key(&mut view, shift_page_down, wide));
        // Plain paging keeps scrolling the conversation.
        assert!(!handle_context_key(&mut view, key(KeyCode::PageUp), wide));
        // On a small terminal the panel is not shown, so the keys pass on.
        assert!(!handle_context_key(&mut view, alt_page_up, (60, 40)));
        assert!(handle_context_key(&mut view, ctrl_o, (60, 40)));
        assert!(!view.context_panel.visible);
    }

    #[tokio::test]
    async fn the_context_command_toggles_the_panel_even_during_a_reply() {
        let mut view = view();
        let mut session = session();
        let mut active = Some(placeholder_run());
        view.input = "/context".into();
        submit(&mut view, &mut session, &mut active, Duration::ZERO).unwrap();
        assert!(view.context_panel.visible);
        assert!(history_text(&view).contains("Context panel shown."));
        view.input = "/context".into();
        submit(&mut view, &mut session, &mut active, Duration::ZERO).unwrap();
        assert!(!view.context_panel.visible);
        assert!(history_text(&view).ends_with("Context panel hidden.\n"));
    }

    #[tokio::test]
    async fn active_runs_refuse_commands_except_help() {
        let mut view = view();
        let mut session = session();
        let mut active = Some(placeholder_run());
        view.input = "/model other".into();
        submit(&mut view, &mut session, &mut active, Duration::ZERO).unwrap();
        assert_eq!(session.settings.model, "first");
        assert!(
            history_text(&view).contains("/model is unavailable while Microgentic is replying.")
        );
        view.input = "/help".into();
        submit(&mut view, &mut session, &mut active, Duration::ZERO).unwrap();
        assert!(history_text(&view).contains("Commands:"));
        view.input = "A drafted message".into();
        submit(&mut view, &mut session, &mut active, Duration::ZERO).unwrap();
        assert_eq!(
            view.input, "A drafted message",
            "a draft was consumed during a reply"
        );
    }
}
