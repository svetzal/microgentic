//! The conversation's screens, in process: keys and pastes go through the
//! same event handler as the terminal's, worker events through the same
//! presenter, and each frame's bytes into a `vt100` screen. Time is a value
//! the test chooses. Nothing here opens a terminal, starts a process, reads
//! the environment or touches a file.
use super::*;
use crate::preferences::Preferences;
use crate::project_io::CommandSignal;
use crate::project_io::memory::{EXECUTABLE, MemoryProject, Reply};
use crossterm::event::{KeyEvent, KeyEventState};
use serde_json::json;
use session::tests::MemoryIo;
use status_bar::GitStatus;
use tokio::sync::oneshot;
use tokio::task::AbortHandle;

const WIDE: (u16, u16) = (160, 40);
const COLOUR: Palette = Palette { colour: true };

fn session(root: &str, model: &str) -> Session {
    Session::new(
        crate::project_io::memory::MemoryProject::new().run_io(),
        PathBuf::from(root),
        Preferences {
            model: model.into(),
            reasoning_effort: Some("low".into()),
            ..Default::default()
        },
    )
}

fn view() -> View {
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
        home: None,
    };
    view.history.reset();
    view
}

/// A reply in progress, fed by the test instead of a worker.
fn reply() -> ActiveRun {
    let (_sender, events) = unbounded_channel();
    scripted_reply(tokio::spawn(std::future::pending()), events)
}

fn scripted_reply(
    result: JoinHandle<std::io::Result<Output>>,
    events: UnboundedReceiver<ConversationEvent>,
) -> ActiveRun {
    ActiveRun {
        control: crate::project_io::memory::no_command(),
        started: Duration::ZERO,
        cancelled: false,
        result,
        events,
        activity: String::new(),
        streamed_text: String::new(),
        replied: false,
        used_project_tools: false,
        terminal_reported: false,
    }
}

impl Conversation {
    fn new(session: Session) -> Self {
        Self {
            view: view(),
            session,
            active: None,
            shell: None,
        }
    }

    fn send(&mut self, event: Event) -> Flow {
        handle_event(
            &mut self.view,
            &mut self.session,
            &mut self.active,
            &mut self.shell,
            event,
            WIDE,
            Duration::ZERO,
        )
        .unwrap()
    }

    fn press(&mut self, code: KeyCode) -> Flow {
        self.send(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)))
    }

    fn ctrl(&mut self, letter: char) -> Flow {
        self.send(Event::Key(KeyEvent::new(
            KeyCode::Char(letter),
            KeyModifiers::CONTROL,
        )))
    }

    fn type_text(&mut self, text: &str) {
        for ch in text.chars() {
            self.press(KeyCode::Char(ch));
        }
    }

    /// Type a slash command and press Enter.
    fn command(&mut self, text: &str) {
        assert!(text.starts_with('/'), "messages start a worker");
        self.type_text(text);
        self.press(KeyCode::Enter);
    }

    /// The frame the loop paints at `now`.
    fn screen(&mut self, now: Duration, size: (u16, u16)) -> Screen {
        Screen::paint(&mut self.view, &self.session, now, size, COLOUR)
    }
}

/// A painted frame, as a terminal shows it.
struct Screen {
    parser: vt100::Parser,
    bytes: Vec<u8>,
}

impl Screen {
    fn paint(
        view: &mut View,
        session: &Session,
        now: Duration,
        (columns, lines): (u16, u16),
        palette: Palette,
    ) -> Self {
        let frame = spinner_frame(view, now);
        let launch = launch_elapsed(view, now);
        let bytes = super::paint(
            view,
            session,
            frame.unwrap_or(0),
            launch,
            (columns, lines),
            palette,
        )
        .unwrap();
        Self::from_bytes(bytes, (columns, lines))
    }

    fn from_bytes(bytes: Vec<u8>, (columns, lines): (u16, u16)) -> Self {
        let mut parser = vt100::Parser::new(
            std::num::NonZeroU16::new(lines).unwrap(),
            std::num::NonZeroU16::new(columns).unwrap(),
            0,
        );
        parser.process(&bytes);
        Self { parser, bytes }
    }

    fn rows(&self) -> Vec<String> {
        let (_, columns) = self.parser.screen().size();
        self.parser
            .screen()
            .rows(0, columns.get())
            .map(|row| row.trim_end().to_owned())
            .collect()
    }

    /// Rows without the one-column margin on the left.
    fn content_rows(&self) -> Vec<String> {
        self.rows()
            .into_iter()
            .map(|row| row.strip_prefix(' ').map(str::to_owned).unwrap_or(row))
            .collect()
    }

    fn text(&self) -> String {
        self.rows().join("\n")
    }

    fn contains(&self, needle: &str) -> bool {
        self.rows().iter().any(|row| row.contains(needle))
    }

    fn hint_row(&self) -> String {
        self.rows().last().cloned().unwrap_or_default()
    }

    /// The cell where `needle` starts, counting wide characters as one.
    fn cell_at(&self, needle: &str) -> &vt100::Cell {
        let screen = self.parser.screen();
        let (rows, columns) = screen.size();
        for row in 0..rows.get() {
            let mut text = String::new();
            let mut starts = Vec::new();
            for col in 0..columns.get() {
                let cell = screen.cell(row, col).unwrap();
                if cell.is_wide_continuation() {
                    continue;
                }
                starts.push((text.len(), col));
                text.push_str(if cell.has_contents() {
                    cell.contents()
                } else {
                    " "
                });
            }
            if let Some(byte) = text.find(needle) {
                let (_, col) = starts.iter().rev().find(|(at, _)| *at <= byte).unwrap();
                return screen.cell(row, *col).unwrap();
            }
        }
        panic!("{needle:?} is not on the screen:\n{}", self.text());
    }

    fn painted(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

fn apply(view: &mut View, run: &mut ActiveRun, events: Vec<ConversationEvent>) {
    for event in events {
        apply_event(view, run, event);
    }
}

fn content(text: &str) -> ConversationEvent {
    ConversationEvent::Content { text: text.into() }
}

fn thinking(text: &str) -> ConversationEvent {
    ConversationEvent::ThinkingDelta { text: text.into() }
}

fn tool(id: &str, name: &str, arguments: serde_json::Value) -> ConversationEvent {
    ConversationEvent::ToolStarted {
        call_id: id.into(),
        name: name.into(),
        arguments,
    }
}

fn finished(id: &str, name: &str, ok: bool, preview: &str) -> ConversationEvent {
    ConversationEvent::ToolFinished {
        call_id: id.into(),
        name: name.into(),
        ok,
        preview: preview.into(),
    }
}

fn done(summary: serde_json::Value) -> ConversationEvent {
    ConversationEvent::Finished { summary }
}

/// A conversation in `project`, whose state is kept beside it.
fn conversation_in(project: &MemoryProject) -> Conversation {
    let mut session = session("", "test-model");
    session.root = project.path().to_owned();
    session.io = RunIo {
        variable: |name| (name == "HOME").then(|| "/memory/home".into()),
        ..project.run_io()
    };
    Conversation::new(session)
}

/// Take turns until the started worker or shell command has settled, and
/// return the last frame.
async fn settle(conversation: &mut Conversation) -> Screen {
    let mut redraw = Redraw::new(COLOUR);
    let mut io = MemoryIo::default();
    for _ in 0..100 {
        exchange_frame(conversation, &mut redraw, &mut io).await;
        if conversation.active.is_none() && conversation.shell.is_none() {
            return conversation.screen(Duration::ZERO, WIDE);
        }
        tokio::task::yield_now().await;
    }
    panic!("the command did not settle");
}

// ---------------------------------------------------------------- resting screen

#[test]
fn the_resting_screen_greets_and_marks_ready_in_one_synchronized_frame() {
    let mut conversation = Conversation::new(session("/work/project", "test-model"));
    let screen = conversation.screen(Duration::ZERO, (90, 24));
    assert!(screen.contains("Talk to Microgentic."), "{}", screen.text());
    assert!(screen.hint_row().contains("Enter send"));
    let marker = screen.cell_at("● Ready");
    assert_eq!(
        marker.fgcolor(),
        vt100::Color::Idx(2),
        "the marker is green"
    );
    assert!(marker.bold());
    let painted = screen.painted();
    assert!(
        painted.contains("\x1b[38;5;"),
        "the default view has colour"
    );
    // One frame is one synchronized update that clears and repaints.
    assert!(
        painted.starts_with("\x1b[?2026h\x1b[1;1H\x1b[2J"),
        "{painted:?}"
    );
    assert!(painted.ends_with("\x1b[?2026l"), "{painted:?}");
    assert_eq!(painted.matches("\x1b[2J").count(), 1);
}

#[test]
fn no_color_removes_colour_but_keeps_labels_and_attributes() {
    let mut conversation = Conversation::new(session("/work/project", "test-model"));
    let without = Screen::paint(
        &mut conversation.view,
        &conversation.session,
        Duration::ZERO,
        (90, 24),
        Palette::from_no_color(Some(std::ffi::OsStr::new("1"))),
    );
    assert!(
        !without.painted().contains("\x1b[38;5;"),
        "NO_COLOR kept colour"
    );
    let marker = without.cell_at("● Ready");
    assert_eq!(marker.fgcolor(), vt100::Color::Default);
    assert!(marker.bold(), "attributes remain without colour");
    // An empty NO_COLOR is no request at all.
    let empty = Screen::paint(
        &mut conversation.view,
        &conversation.session,
        Duration::ZERO,
        (90, 24),
        Palette::from_no_color(Some(std::ffi::OsStr::new(""))),
    );
    assert!(empty.painted().contains("\x1b[38;5;"));
}

#[test]
fn a_tiny_terminal_still_shows_pasted_unicode_in_the_input() {
    let mut conversation = Conversation::new(session("/work/project", "test-model"));
    conversation.send(Event::Paste("世界".into()));
    let screen = conversation.screen(Duration::ZERO, (20, 5));
    assert_eq!(screen.rows().len(), 5);
    assert!(screen.contains("> 世界"), "{}", screen.text());
}

#[test]
fn esc_or_ctrl_c_on_an_empty_input_ends_the_conversation() {
    let mut conversation = Conversation::new(session("/work/project", "test-model"));
    assert_eq!(conversation.press(KeyCode::Esc), Flow::Leave);
    conversation.type_text("draft");
    assert_eq!(
        conversation.ctrl('c'),
        Flow::Stay,
        "Ctrl-C clears a draft first"
    );
    assert!(conversation.view.input.is_empty());
    assert_eq!(conversation.ctrl('c'), Flow::Leave);
}

// ---------------------------------------------------------------- launch

#[test]
fn the_launch_animation_plays_then_settles_on_the_resting_screen() {
    let mut conversation = Conversation::new(session("/work/project", "test-model"));
    conversation.view.launching = true;
    let mut at = |ms| {
        conversation
            .screen(Duration::from_millis(ms), (90, 24))
            .text()
    };
    let seed = at(0);
    assert!(seed.contains('·'), "the seed is first:\n{seed}");
    assert!(
        !seed.contains("Talk to Microgentic."),
        "it plays before resting"
    );
    let flare = at(400);
    assert!(flare.contains('✦'), "the seed flares:\n{flare}");
    let word = at(900);
    assert!(
        word.contains("microgentic"),
        "the letters assemble:\n{word}"
    );
    let resting = at(2000);
    assert!(resting.contains("Talk to Microgentic."), "{resting}");
    assert!(resting.contains("Type /help for commands."), "{resting}");
    assert!(
        !resting.contains('✦') && !resting.contains('✧'),
        "{resting}"
    );
    // Once it has ended, it never plays again.
    let again = at(0);
    assert!(again.contains("Talk to Microgentic."), "{again}");
}

#[test]
fn a_key_skips_the_launch_animation_and_still_lands_in_the_input() {
    let mut conversation = Conversation::new(session("/work/project", "test-model"));
    conversation.view.launching = true;
    let early = Duration::from_millis(200);
    assert!(
        !conversation
            .screen(early, (90, 24))
            .contains("Talk to Microgentic.")
    );
    conversation.type_text("x");
    let screen = conversation.screen(early, (90, 24));
    assert!(screen.contains("Talk to Microgentic."), "{}", screen.text());
    assert!(screen.content_rows().iter().any(|row| row == "> x"));
    // The animation does not come back for a later moment or key.
    conversation.type_text("y");
    let later = conversation
        .screen(Duration::from_millis(300), (90, 24))
        .text();
    assert!(later.contains("> xy") && !later.contains('✧'), "{later}");
}

// ---------------------------------------------------------------- commands

#[tokio::test]
async fn slash_commands_stay_local_and_change_the_settings_the_bar_shows() {
    let mut conversation = Conversation::new(session("/work/project", "test-model"));
    conversation.command("/help");
    assert!(
        conversation
            .screen(Duration::ZERO, WIDE)
            .contains("Start a new conversation")
    );
    conversation.command("/nope");
    conversation.command("/effort extreme");
    let screen = conversation.screen(Duration::ZERO, WIDE);
    assert!(screen.contains("Unknown command /nope. Type /help to see commands."));
    assert!(
        screen.contains("Unknown effort \"extreme\""),
        "{}",
        screen.text()
    );

    // The effort picker opens on the current effort; Esc changes nothing.
    conversation.command("/effort");
    let picker = conversation.screen(Duration::ZERO, WIDE);
    assert!(picker.contains("› low (current)"), "{}", picker.text());
    assert!(picker.hint_row().contains("Enter choose | Esc cancel"));
    conversation.press(KeyCode::Down);
    conversation.press(KeyCode::Esc);
    assert!(
        conversation
            .screen(Duration::ZERO, WIDE)
            .hint_row()
            .contains("Enter send")
    );
    assert_eq!(
        conversation.session.settings.reasoning_effort.as_deref(),
        Some("low")
    );

    // Down twice from low is high.
    conversation.command("/effort");
    conversation.press(KeyCode::Down);
    conversation.press(KeyCode::Down);
    conversation.press(KeyCode::Enter);
    let screen = conversation.screen(Duration::ZERO, WIDE);
    assert!(screen.contains("Effort set to high for the next request."));
    assert!(
        screen.contains("🤖 test-model  🧠 high"),
        "{}",
        screen.text()
    );

    // The model picker lists what the provider reported.
    conversation.session.model_listing = Some(tokio::spawn(async {
        Ok(vec!["test-model".to_owned(), "other-model".to_owned()])
    }));
    conversation.command("/model");
    assert!(
        conversation
            .screen(Duration::ZERO, WIDE)
            .contains("Model: test-model on omlx")
    );
    while !conversation
        .session
        .model_listing
        .as_ref()
        .unwrap()
        .is_finished()
    {
        tokio::task::yield_now().await;
    }
    finish_model_listing(&mut conversation.view, &mut conversation.session).await;
    let picker = conversation.screen(Duration::ZERO, WIDE);
    assert!(
        picker.contains("Choose a model from omlx"),
        "{}",
        picker.text()
    );
    let rows = picker.rows();
    let current = rows
        .iter()
        .position(|row| row.contains("› test-model (current)"))
        .unwrap();
    assert!(
        rows[current + 1].contains("  other-model"),
        "{}",
        picker.text()
    );
    conversation.press(KeyCode::Down);
    conversation.press(KeyCode::Enter);
    let screen = conversation.screen(Duration::ZERO, WIDE);
    assert!(screen.contains("Model set to other-model for this session."));
    assert!(
        screen.contains("🤖 other-model  🧠 high"),
        "{}",
        screen.text()
    );

    conversation.command("/effort default");
    assert!(
        conversation
            .screen(Duration::ZERO, WIDE)
            .contains("Effort set to model default for the next request.")
    );
    assert_eq!(conversation.session.settings.reasoning_effort, None);
}

#[tokio::test]
async fn a_failed_model_listing_is_reported_and_the_input_stays_usable() {
    let mut conversation = Conversation::new(session("/work/project", "test-model"));
    conversation.session.model_listing = Some(tokio::spawn(async {
        Err("LLM gateway error: fixture listing unavailable".to_owned())
    }));
    conversation.command("/model");
    while !conversation
        .session
        .model_listing
        .as_ref()
        .unwrap()
        .is_finished()
    {
        tokio::task::yield_now().await;
    }
    finish_model_listing(&mut conversation.view, &mut conversation.session).await;
    conversation.type_text("still typing");
    let screen = conversation.screen(Duration::ZERO, WIDE);
    assert!(
        screen.contains(
            "Could not list models from omlx: LLM gateway error: fixture listing unavailable"
        ),
        "{}",
        screen.text()
    );
    assert!(screen.contains("> still typing"));
    assert!(screen.hint_row().contains("Enter send"));
    assert_eq!(conversation.session.settings.model, "test-model");
}

#[test]
fn each_message_starts_a_worker_with_the_sessions_current_settings() {
    let mut session = session("/work/project", "other-model");
    session.settings.reasoning_effort = Some("high".into());
    session.settings.max_tokens = Some(32_768);
    session.settings.max_model_interactions = Some(120);
    session.config_path = Some(PathBuf::from("/config/microgentic.json"));
    session.agent = Some(crate::agent_file::AgentFile {
        path: PathBuf::from("/agents/careful-reviewer.md"),
        name: "careful-reviewer".into(),
        body: "Read every changed line.".into(),
        sha256: String::new(),
        bytes: 0,
        ignored_keys: Vec::new(),
    });
    let arguments = |session: &Session| -> Vec<String> {
        worker_arguments(session, "Hello.", Path::new("/state/s-1/conversation.json"))
            .into_iter()
            .map(|argument| argument.into_string().unwrap())
            .collect()
    };
    assert_eq!(
        arguments(&session),
        [
            "--config",
            "/config/microgentic.json",
            "conversation-worker",
            "--prompt",
            "Hello.",
            "--session-state",
            "/state/s-1/conversation.json",
            "--provider",
            "omlx",
            "--model",
            "other-model",
            "--reasoning-effort",
            "high",
            "--max-tokens",
            "32768",
            "--max-model-interactions",
            "120",
            "--agent",
            "/agents/careful-reviewer.md",
        ]
    );
    // The model's own default effort sends no effort at all.
    session.settings.reasoning_effort = None;
    session.preserve_reasoning = true;
    let plain = arguments(&session);
    assert!(
        !plain.contains(&"--reasoning-effort".to_owned()),
        "{plain:?}"
    );
    assert!(
        plain.contains(&"--preserve-reasoning".to_owned()),
        "{plain:?}"
    );
}

// ---------------------------------------------------------------- tool lines

#[tokio::test]
async fn tool_calls_spin_while_they_run_and_resolve_in_place_with_coloured_marks() {
    let mut conversation = Conversation::new(session("/work/project", "test-model"));
    let mut run = reply();
    apply(
        &mut conversation.view,
        &mut run,
        vec![
            ConversationEvent::ReplyStarted,
            content("Checking two things."),
            tool(
                "c1",
                "shell_command",
                json!({"command": "read -r release < tool-control"}),
            ),
            tool(
                "c2",
                "read_file",
                json!({"path": "notes.txt", "line_start": 1, "line_end": 2}),
            ),
        ],
    );
    let (shell, read) = (
        "shell_command read -r release < tool-control",
        "read_file notes.txt:1-2",
    );
    let mut glyph = |now: Duration| {
        let rows = conversation.screen(now, WIDE).content_rows();
        let row = rows
            .iter()
            .find(|row| row.ends_with(shell))
            .unwrap()
            .clone();
        assert!(
            rows.iter()
                .any(|row| row.ends_with(read) && !row.contains('✓')),
            "both calls run at once:\n{}",
            rows.join("\n")
        );
        row.trim_start().chars().next().unwrap()
    };
    let first = glyph(Duration::ZERO);
    assert_ne!(first, glyph(SPINNER_FRAME), "the spinner did not move");
    assert!(!['✓', '✗'].contains(&first));

    apply(
        &mut conversation.view,
        &mut run,
        vec![
            finished("c2", "read_file", true, ""),
            finished("c1", "shell_command", true, ""),
            ConversationEvent::ReplyStarted,
            tool("c3", "read_file", json!({"path": "missing.txt"})),
            finished("c3", "read_file", false, "no such file"),
            ConversationEvent::ReplyStarted,
            tool("c4", "calculate", json!({"expression": "1474 / 1.1"})),
            finished(
                "c4",
                "calculate",
                true,
                &json!({"results": ["1474 / 1.1 = 1340"]}).to_string(),
            ),
            ConversationEvent::ReplyStarted,
            content("All done."),
            done(json!({"final_summary": "All done.", "trace_file": "/traces/t.jsonl"})),
        ],
    );
    let screen = conversation.screen(SPINNER_FRAME * 3, WIDE);
    let rows = screen.content_rows();
    for line in [
        "  ✓ shell_command read -r release < tool-control",
        "  ✓ read_file notes.txt:1-2",
        "  ✗ read_file missing.txt",
        "  ✓ calculate 1474 / 1.1 = 1340",
    ] {
        assert!(
            rows.iter().any(|row| row == line),
            "{line} missing\n{}",
            screen.text()
        );
    }
    assert_eq!(
        screen.cell_at("✓ shell_command").fgcolor(),
        vt100::Color::Idx(2)
    );
    assert_eq!(
        screen.cell_at("✗ read_file").fgcolor(),
        vt100::Color::Idx(1)
    );
    let text = screen.text();
    assert!(
        !text.contains("finished") && !text.contains("Using "),
        "{text}"
    );
    assert!(
        text.contains("Evidence: /traces/t.jsonl"),
        "project work shows its evidence"
    );
    assert!(
        spinner_frame(&conversation.view, Duration::ZERO).is_none(),
        "nothing spins"
    );
}

#[tokio::test]
async fn ordinary_chat_shows_no_evidence_line() {
    let mut conversation = Conversation::new(session("/work/project", "test-model"));
    let mut run = reply();
    apply(
        &mut conversation.view,
        &mut run,
        vec![
            ConversationEvent::ReplyStarted,
            tool("c1", "calculate", json!({"expression": "6 * 7"})),
            finished(
                "c1",
                "calculate",
                true,
                &json!({"results": ["6 * 7 = 42"]}).to_string(),
            ),
            ConversationEvent::ReplyStarted,
            content("It is 42."),
            done(json!({"final_summary": "It is 42.", "trace_file": "/traces/t.jsonl"})),
        ],
    );
    let text = conversation.screen(Duration::ZERO, WIDE).text();
    assert!(text.contains("It is 42."), "{text}");
    assert!(
        !text.contains("Evidence:"),
        "arithmetic is not project work:\n{text}"
    );
}

// ---------------------------------------------------------------- status bar

#[test]
fn the_status_bar_shows_identity_git_state_and_a_known_window_in_colour() {
    let mut conversation = Conversation::new(session("/work/project", "qwen3.8:27b-mxfp8"));
    conversation.session.git = Some(GitStatus {
        branch: "main".into(),
        changed: 1,
        untracked: 1,
        ..GitStatus::default()
    });
    let screen = conversation.screen(Duration::ZERO, (160, 30));
    let bar = &screen.rows()[28];
    assert_eq!(
        bar,
        " 🤖 qwen3.8:27b-mxfp8  🧠 low  📁 project  🌿 main ●1 …1  ctx:[··········]0%"
    );
    assert_eq!(
        screen.cell_at("🤖").fgcolor(),
        vt100::Color::Idx(2),
        "model"
    );
    assert_eq!(
        screen.cell_at("🧠").fgcolor(),
        vt100::Color::Idx(3),
        "effort"
    );
    assert_eq!(
        screen.cell_at("🌿").fgcolor(),
        vt100::Color::Idx(6),
        "branch"
    );
    assert_eq!(
        screen.cell_at("●1").fgcolor(),
        vt100::Color::Idx(208),
        "changes"
    );

    // Outside git and with an unknown window, the bar shows only what it knows.
    let mut outside = Conversation::new(session("/work/project", "test-model"));
    let screen = outside.screen(Duration::ZERO, (160, 30));
    assert_eq!(screen.rows()[28], " 🤖 test-model  🧠 low  📁 project");
    assert!(!screen.painted().contains('🌿'));
}

fn pending_result<T: Send + 'static>() -> (oneshot::Sender<T>, JoinHandle<T>) {
    let (send, receive) = oneshot::channel();
    (send, tokio::spawn(async move { receive.await.unwrap() }))
}

async fn release_result<T>(send: oneshot::Sender<T>, task: AbortHandle, result: T) {
    assert!(send.send(result).is_ok());
    // Let the released task finish before the loop's nonblocking poll.
    while !task.is_finished() {
        tokio::task::yield_now().await;
    }
}

async fn exchange_refreshes_git(
    final_event: Option<ConversationEvent>,
    completion_label: &str,
    updated_git: Option<GitStatus>,
    updated_bar: &str,
) {
    const ROOT: &str = "/work/project";
    const INITIAL_BAR: &str = " 🤖 test-model  🧠 low  📁 project  🌿 main ●1 …2 ↑3 ↓4";

    let mut conversation = Conversation::new(session(ROOT, "test-model"));
    // Crossterm's colour formatter consults the environment.
    let mut redraw = Redraw::new(Palette { colour: false });
    let mut io = MemoryIo::default();
    let (initial_git, result) = pending_result();
    let initial_task = result.abort_handle();
    io.git_result = Some(result);
    conversation.session.request_git_refresh(&mut io);
    release_result(
        initial_git,
        initial_task,
        Some(GitStatus {
            branch: "main".into(),
            changed: 1,
            untracked: 2,
            ahead: 3,
            behind: 4,
        }),
    )
    .await;
    let initial = exchange_frame(&mut conversation, &mut redraw, &mut io)
        .await
        .expect("the initial turn must emit a frame");
    let bar_row = usize::from(WIDE.1 - 2);
    assert_eq!(initial.rows()[bar_row], INITIAL_BAR);

    let (send_event, events) = unbounded_channel();
    let (worker, result) = pending_result();
    let worker_task = result.abort_handle();
    conversation.active = Some(scripted_reply(result, events));
    send_event.send(ConversationEvent::ReplyStarted).unwrap();
    send_event.send(content("I edited the project.")).unwrap();

    let (git, result) = pending_result();
    let git_task = result.abort_handle();
    io.git_result = Some(result);
    let working = exchange_frame(&mut conversation, &mut redraw, &mut io)
        .await
        .expect("the streamed reply must emit a frame");
    assert_eq!(io.git_requests, [Path::new(ROOT)]);
    assert!(working.contains("I edited the project."));

    if let Some(event) = final_event {
        send_event.send(event).unwrap();
    }
    release_result(
        worker,
        worker_task,
        Ok(Output {
            status: Default::default(),
            stdout: Vec::new(),
            stderr: b"worker ended before reporting a result".to_vec(),
        }),
    )
    .await;
    let pending = exchange_frame(&mut conversation, &mut redraw, &mut io)
        .await
        .expect("exchange completion must emit a frame");
    assert!(pending.contains(completion_label));
    assert_eq!(pending.rows()[bar_row], INITIAL_BAR);
    assert_eq!(io.git_requests, [Path::new(ROOT), Path::new(ROOT)]);
    assert!(
        exchange_frame(&mut conversation, &mut redraw, &mut io)
            .await
            .is_none(),
        "an idle turn with Git still pending must emit no frame"
    );

    release_result(git, git_task, updated_git).await;
    let updated = exchange_frame(&mut conversation, &mut redraw, &mut io)
        .await
        .expect("the idle turn that receives the Git result must emit a frame");
    assert_eq!(updated.rows()[bar_row], updated_bar);
    assert_eq!(io.git_requests, [Path::new(ROOT), Path::new(ROOT)]);
}

async fn exchange_frame(
    conversation: &mut Conversation,
    redraw: &mut Redraw,
    io: &mut MemoryIo,
) -> Option<Screen> {
    let mut emitted = None;
    conversation
        .turn(
            redraw,
            Duration::ZERO,
            io,
            || Ok(WIDE),
            |bytes| {
                emitted = Some(bytes.to_vec());
                Ok(())
            },
        )
        .await
        .unwrap();
    emitted.map(|bytes| Screen::from_bytes(bytes, WIDE))
}

#[tokio::test(start_paused = true)]
async fn git_status_after_exchange_shows_the_new_branch_and_counts_after_success() {
    exchange_refreshes_git(
        Some(done(json!({"final_summary": "I edited the project."}))),
        "Ready for your next message.",
        Some(GitStatus {
            branch: "feature/success".into(),
            changed: 5,
            untracked: 6,
            ahead: 7,
            behind: 8,
        }),
        " 🤖 test-model  🧠 low  📁 project  🌿 feature/success ●5 …6 ↑7 ↓8",
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn git_status_after_exchange_shows_the_new_branch_and_counts_after_stop() {
    exchange_refreshes_git(
        None,
        "Stopped. You can follow up",
        Some(GitStatus {
            branch: "feature/stopped".into(),
            changed: 2,
            untracked: 1,
            ahead: 0,
            behind: 5,
        }),
        " 🤖 test-model  🧠 low  📁 project  🌿 feature/stopped ●2 …1 ↓5",
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn git_status_after_exchange_omits_the_segment_when_status_is_unavailable() {
    exchange_refreshes_git(
        Some(done(json!({"final_summary": "I edited the project."}))),
        "Ready for your next message.",
        None,
        " 🤖 test-model  🧠 low  📁 project",
    )
    .await;
}

// ---------------------------------------------------------------- worker

#[tokio::test(start_paused = true)]
async fn a_message_runs_the_worker_and_shows_the_events_it_prints() {
    let project = MemoryProject::new();
    let mut conversation = conversation_in(&project);
    let (started, mut requests) = unbounded_channel();
    project.commands.on(EXECUTABLE, move |call| {
        started.send(call.request.clone()).unwrap();
        let events = [
            ConversationEvent::ReplyStarted,
            content("Hello from the worker."),
            done(json!({"final_summary": "Hello from the worker."})),
        ];
        Reply::exit(0).stdout(
            events
                .iter()
                .map(|event| serde_json::to_string(event).unwrap() + "\n")
                .collect::<String>(),
        )
    });
    conversation.type_text("Hi");
    conversation.press(KeyCode::Enter);
    let screen = settle(&mut conversation).await;

    assert!(
        screen.contains("Microgentic: Hello from the worker."),
        "{}",
        screen.text()
    );
    assert!(screen.contains("Ready for your next message."));
    let request = requests.try_recv().unwrap();
    let session = &conversation.session;
    assert_eq!(
        request.args,
        worker_arguments(session, "Hi", session.state.as_deref().unwrap())
    );
    assert_eq!(request.cwd.as_deref(), Some(project.path()));
    assert!(!request.process_group, "the worker cleans up after itself");
    assert_eq!(project.commands.signals(), []);
}

#[tokio::test]
async fn a_worker_that_cannot_start_is_reported() {
    let project = MemoryProject::new();
    let mut conversation = conversation_in(&project);
    conversation.type_text("Hi");
    conversation.press(KeyCode::Enter);
    assert!(conversation.active.is_none());
    let screen = conversation.screen(Duration::ZERO, WIDE);
    assert!(
        screen.contains("Could not start run: No such file or directory"),
        "{}",
        screen.text()
    );
}

#[tokio::test(start_paused = true)]
async fn a_malformed_worker_line_is_a_run_error() {
    let project = MemoryProject::new();
    project
        .commands
        .on(EXECUTABLE, |_| Reply::exit(0).stdout("not an event\n"));
    let mut conversation = conversation_in(&project);
    conversation.type_text("Hi");
    conversation.press(KeyCode::Enter);
    let screen = settle(&mut conversation).await;
    assert!(screen.contains("Run error: expected"), "{}", screen.text());
}

#[tokio::test]
async fn ctrl_c_interrupts_the_worker_and_never_kills_it() {
    let project = MemoryProject::new();
    project.commands.on(EXECUTABLE, |_| Reply::never());
    let mut conversation = conversation_in(&project);
    conversation.type_text("Hi");
    conversation.press(KeyCode::Enter);
    assert_eq!(conversation.ctrl('c'), Flow::Stay);
    assert!(conversation.active.as_ref().unwrap().cancelled);
    drop(conversation);
    assert_eq!(project.commands.signals(), [CommandSignal::Interrupt]);
}

// ---------------------------------------------------------------- thinking

#[tokio::test]
async fn thinking_streams_dim_and_collapses_to_one_line_above_its_tools() {
    let mut conversation = Conversation::new(session("/work/project", "test-model"));
    let mut run = reply();
    apply(
        &mut conversation.view,
        &mut run,
        vec![
            ConversationEvent::ReplyStarted,
            thinking("\nThe user wants"),
            thinking(" the pacing constant."),
            thinking("\nLet me search"),
            thinking(" for it first.\n"),
        ],
    );
    let live = conversation.screen(Duration::ZERO, (120, 36));
    assert!(
        live.content_rows()
            .iter()
            .any(|row| row.trim() == "The user wants the pacing constant."),
        "{}",
        live.text()
    );
    let cell = live.cell_at("The user wants");
    assert!(cell.dim() && cell.italic(), "live thinking is dim italic");

    apply(
        &mut conversation.view,
        &mut run,
        vec![
            content("\n\n"),
            tool(
                "c1",
                "read_file",
                json!({"path": "notes.txt", "line_start": 1, "line_end": 2}),
            ),
            tool("c2", "list_tree", json!({"path": ".", "max_depth": 2})),
            finished("c1", "read_file", true, ""),
            finished("c2", "list_tree", true, ""),
            ConversationEvent::ReplyStarted,
            thinking("\nThe constant is likely"),
            thinking(" in notes.txt.\n"),
            content("\n\n"),
            tool("c3", "read_file", json!({"path": "notes.txt"})),
            finished("c3", "read_file", true, ""),
            ConversationEvent::ReplyStarted,
            thinking("\nI have what I need.\n"),
            content("\n\n"),
            content("The pace is "),
            content("set by PACE."),
        ],
    );
    let done = conversation.screen(Duration::ZERO, (120, 36));
    let rows = done.content_rows();
    let heading = rows
        .iter()
        .position(|row| row.starts_with("Microgentic:"))
        .unwrap();
    let last = rows
        .iter()
        .position(|row| row.starts_with("The pace is set by PACE."))
        .unwrap();
    assert_eq!(
        rows[heading..=last],
        [
            "Microgentic:",
            "  ∴ Let me search for it first.",
            "  ✓ read_file notes.txt:1-2",
            "  ✓ list_tree . depth 2",
            "  ∴ The constant is likely in notes.txt.",
            "  ✓ read_file notes.txt",
            "",
            "The pace is set by PACE.",
        ],
        "{}",
        done.text()
    );
    assert!(
        done.cell_at("∴ Let me search").italic(),
        "a collapsed thought stays italic"
    );
    assert!(!done.contains("The user wants"), "the full thinking stayed");
    assert!(
        !done.contains("I have what I need."),
        "thinking before the reply stayed"
    );
}

// ---------------------------------------------------------------- word wrap

/// Longer than two rows at 60 columns, so it must be shortened rather than split.
const LONG_URL: &str = concat!(
    "https://github.com/svetzal/microgentic/releases/download/v0.2.0/",
    "microgentic-0.2.0-aarch64-apple-darwin-with-a-deliberately-long-asset-name.tar.gz"
);

#[tokio::test]
async fn replies_wrap_at_words_and_keep_their_indentation() {
    let reply_text = format!(
        "Found it. The launch animation's pace is set by a single constant, and every stage of the \
         timeline is divided by it, so the proportions never change when you adjust the speed.\n\n\
         The release notes are at {LONG_URL} if you want the details.\n\n\
         ```rust\n    const PACE: f64 = 1.1;\n    \
         let hold = prototype_ms / PACE; // milliseconds for each stage of the burst\n```\n\n\
         - Raise PACE to make the whole animation play faster than the prototype timeline\n\
         - Lower it to slow everything down evenly"
    );
    let mut conversation = Conversation::new(session("/work/project", "test-model"));
    let mut run = reply();
    let mut events = vec![
        ConversationEvent::ReplyStarted,
        content("\n\n"),
        tool("c1", "read_file", json!({"path": "notes.txt"})),
        finished("c1", "read_file", true, ""),
        ConversationEvent::ReplyStarted,
    ];
    let chars: Vec<char> = reply_text.chars().collect();
    events.extend(
        chars
            .chunks(17)
            .map(|chunk| content(&chunk.iter().collect::<String>())),
    );
    apply(&mut conversation.view, &mut run, events);
    let screen = conversation.screen(Duration::ZERO, (60, 48));
    let rows = screen.content_rows();
    let tool_row = rows
        .iter()
        .position(|row| row.contains("✓ read_file notes.txt"))
        .unwrap();
    let first = rows
        .iter()
        .position(|row| row.starts_with("Found it."))
        .unwrap();
    assert_eq!(
        (first, rows[tool_row + 1].as_str()),
        (tool_row + 2, ""),
        "{}",
        screen.text()
    );
    let last = rows
        .iter()
        .position(|row| row.contains("slow everything down evenly"))
        .unwrap();
    let wrapped = &rows[first..=last];
    for row in wrapped {
        assert!(row.chars().count() <= 58, "row too wide: {row:?}");
        let leading = row.len() - row.trim_start_matches(' ').len();
        assert!([0, 2, 4].contains(&leading), "stray leading space: {row:?}");
    }
    assert!(
        wrapped
            .iter()
            .any(|row| row == "    const PACE: f64 = 1.1;"),
        "code indentation lost"
    );
    let original: std::collections::HashSet<&str> = reply_text.split_whitespace().collect();
    let joined = wrapped.join(" ");
    for token in joined.split_whitespace() {
        assert!(
            original.contains(token) || token.contains('…'),
            "split or altered: {token:?}"
        );
    }
    let urls: Vec<&str> = joined
        .split_whitespace()
        .filter(|t| t.starts_with("https://"))
        .collect();
    assert_eq!(urls.len(), 1, "{urls:?}");
    assert!(
        urls[0].contains('…') && urls[0].ends_with("asset-name.tar.gz"),
        "{urls:?}"
    );
    assert!(urls[0].chars().count() <= 58);
    assert!(wrapped.iter().any(|row| row.starts_with("- Raise PACE")));
    assert!(wrapped.iter().any(|row| row.starts_with("- Lower it")));
    assert!(
        wrapped
            .iter()
            .any(|row| row.starts_with("  ") && !row.starts_with("    ")),
        "no list hanging indent\n{}",
        screen.text()
    );
}

// ---------------------------------------------------------------- context panel

#[test]
fn ctrl_o_opens_the_context_panel_beside_the_conversation_and_says_when_it_cannot() {
    let mut conversation = Conversation::new(session("/work/project", "test-model"));
    conversation.ctrl('o');
    let screen = conversation.screen(Duration::ZERO, WIDE);
    assert!(
        screen.contains("Context of the latest request"),
        "{}",
        screen.text()
    );
    assert!(screen.contains("No request yet."));
    assert!(
        screen.hint_row().contains("Ctrl-O hide"),
        "{}",
        screen.hint_row()
    );
    let narrow = conversation.screen(Duration::ZERO, (70, 30));
    assert!(
        narrow.contains("Context panel needs 80×12 or larger"),
        "{}",
        narrow.text()
    );
    assert!(!narrow.contains("Context of the latest request"));
    conversation.ctrl('o');
    let hidden = conversation.screen(Duration::ZERO, WIDE);
    assert!(!hidden.contains("Context of the latest request"));
    assert!(hidden.hint_row().contains("Ctrl-O context"));
}

// ---------------------------------------------------------------- shell mode

#[test]
fn shell_mode_opens_from_a_key_or_a_paste_and_ctrl_c_returns_to_the_agent() {
    let mut conversation = Conversation::new(session("/work/project", "test-model"));
    conversation.type_text("!");
    let screen = conversation.screen(Duration::ZERO, WIDE);
    assert!(
        screen
            .hint_row()
            .contains("Shell command | Enter run | Ctrl-C return to agent")
    );
    assert!(
        screen.content_rows().iter().any(|row| row == "!"),
        "{}",
        screen.text()
    );
    conversation.type_text("touch cancelled-draft");
    assert_eq!(conversation.ctrl('c'), Flow::Stay);
    assert!(!conversation.view.shell_mode && conversation.view.input.is_empty());
    assert!(conversation.shell.is_none(), "a cancelled draft never ran");
    assert!(
        conversation
            .screen(Duration::ZERO, WIDE)
            .hint_row()
            .contains("Enter send")
    );

    conversation.send(Event::Paste("! printf 'pasted-shell'".into()));
    assert!(conversation.view.shell_mode);
    assert_eq!(conversation.view.input, " printf 'pasted-shell'");
    // A paste that does not start an empty input stays text.
    conversation.ctrl('c');
    conversation.type_text("say ");
    conversation.send(Event::Paste("!important".into()));
    assert!(!conversation.view.shell_mode);
    assert_eq!(conversation.view.input, "say !important");
}

#[tokio::test(start_paused = true)]
async fn a_shell_command_runs_as_typed_in_the_project_and_shows_how_it_ended() {
    let project = MemoryProject::new();
    let mut conversation = conversation_in(&project);
    let root = project.path().to_owned();
    project.commands.on(" printf hi | tee x", move |call| {
        assert_eq!(call.request.args[0], "-c");
        assert_eq!(call.request.args[1], " printf hi | tee x");
        assert_eq!(call.request.cwd.as_deref(), Some(root.as_path()));
        assert!(call.request.process_group);
        Reply::exit(7)
            .stdout("hello shell")
            .stderr("failure detail")
    });
    conversation.type_text("! printf hi | tee x");
    conversation.press(KeyCode::Enter);
    let screen = settle(&mut conversation).await;
    for line in [
        "hello shell",
        "failure detail",
        "Shell command: exit status: 7",
    ] {
        assert!(screen.contains(line), "{line}:\n{}", screen.text());
    }
    assert!(conversation.session.state.is_none(), "no exchange started");
    assert_eq!(project.commands.signals(), []);
}

#[tokio::test]
async fn a_shell_command_in_a_missing_project_reports_that_it_did_not_start() {
    let project = MemoryProject::new();
    let mut conversation = conversation_in(&project);
    conversation.session.root = project.path().join("missing");
    conversation.type_text("!printf hi");
    conversation.press(KeyCode::Enter);
    assert!(conversation.shell.is_none());
    let screen = conversation.screen(Duration::ZERO, WIDE);
    assert!(
        screen.contains("Could not start shell command: No such file or directory"),
        "{}",
        screen.text()
    );
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn ctrl_c_kills_a_shell_command_once_and_keeps_what_it_printed() {
    let project = MemoryProject::new();
    project
        .commands
        .on("serve", |_| Reply::never().stdout("partial output"));
    let mut conversation = conversation_in(&project);
    conversation.type_text("!serve");
    conversation.press(KeyCode::Enter);
    conversation.ctrl('c');
    let screen = settle(&mut conversation).await;
    assert!(screen.contains("partial output"), "{}", screen.text());
    assert!(screen.contains("signal: 9"), "{}", screen.text());
    assert_eq!(project.commands.signals(), [CommandSignal::Kill]);
}

#[test]
fn key_releases_and_repeats_of_other_kinds_are_ignored() {
    let mut conversation = Conversation::new(session("/work/project", "test-model"));
    let release = KeyEvent {
        code: KeyCode::Char('x'),
        modifiers: KeyModifiers::NONE,
        kind: KeyEventKind::Release,
        state: KeyEventState::NONE,
    };
    assert_eq!(conversation.send(Event::Key(release)), Flow::Stay);
    assert!(conversation.view.input.is_empty());
}
