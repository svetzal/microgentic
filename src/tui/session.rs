//! Session-only settings and the commands that change them.
use super::View;
use super::commands::{Command, EFFORT_CHOICES, help_text};
use super::picker::{Panel, Picker, Purpose};
use super::status_bar::{GitStatus, git_status};
use super::styled::Role;
use crate::agent::Provider;
use crate::agent_file::{self, AgentFile};
use crate::conversation::SessionState;
use crate::guidance::{Discovery, Scope, Status};
use crate::model_gateways::ModelGateways;
use crate::preferences::Preferences;
use crate::project_io::RunIo;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;

const MODEL_LIST_TIMEOUT: Duration = Duration::from_secs(5);

fn effort_label(settings: &Preferences) -> &str {
    settings
        .reasoning_effort
        .as_deref()
        .unwrap_or("model default")
}

/// Session-only settings and conversation state. Commands change these;
/// nothing here is written to the configuration file.
pub(super) struct Session {
    pub(super) io: RunIo,
    pub(super) root: PathBuf,
    pub(super) settings: Preferences,
    /// None until the first message, and again after `/clear` or a model
    /// change. Effort changes keep the current conversation.
    pub(super) state: Option<PathBuf>,
    pub(super) owner: Option<crate::sessions::Lease>,
    pub(super) preserve_reasoning: bool,
    summary: Option<JoinHandle<()>>,
    pub(super) model_listing: Option<JoinHandle<Result<Vec<String>, String>>>,
    /// The project's git state for the status bar, `None` outside a repository.
    pub(super) git: Option<GitStatus>,
    git_refresh: Option<JoinHandle<Option<GitStatus>>>,
    /// The configuration file the session was opened with; the user-level
    /// guidance file sits beside it.
    pub(super) config_path: Option<PathBuf>,
    /// The project guidance the next message will carry, refreshed like git.
    pub(super) guidance: Discovery,
    guidance_refresh: Option<JoinHandle<Discovery>>,
    /// The agent file given with `--agent`, read at start and again by
    /// `/agent`. Each worker reads it from its path.
    pub(super) agent: Option<AgentFile>,
}

impl Session {
    pub(super) fn new(io: RunIo, root: PathBuf, settings: Preferences) -> Self {
        Self {
            io,
            root,
            settings,
            state: None,
            owner: None,
            preserve_reasoning: false,
            summary: None,
            model_listing: None,
            git: None,
            git_refresh: None,
            config_path: None,
            guidance: Discovery::default(),
            guidance_refresh: None,
            agent: None,
        }
    }

    pub(super) fn stop_summary(&mut self) {
        if let Some(summary) = self.summary.take() {
            summary.abort();
        }
    }

    pub(super) fn refresh_summary(&mut self) {
        self.stop_summary();
        if let Some(path) = self.state.clone() {
            self.summary = Some(tokio::spawn(crate::sessions::refresh_intent(
                self.io.clone(),
                path,
            )));
        }
    }

    /// What discovery needs: the project, the user-level file beside the
    /// config, and a budget for the current model.
    fn guidance_inputs(&self) -> (PathBuf, Option<PathBuf>, usize) {
        let user_file = self
            .config_path
            .as_ref()
            .and_then(|path| path.parent())
            .map(|directory| directory.join("AGENTS.md"));
        let budget = crate::guidance::budget_for(
            crate::cli::model_context_window_tokens(&self.settings.model),
            self.settings
                .guidance_fraction
                .unwrap_or(crate::guidance::DEFAULT_WINDOW_FRACTION),
        );
        (self.root.clone(), user_file, budget)
    }

    /// Discover project guidance off the render loop, as the worker will.
    pub(super) fn refresh_guidance(&mut self) {
        self.request_guidance_refresh(&mut SystemCommandIo {
            io: self.io.clone(),
        });
    }

    pub(super) fn request_guidance_refresh(&mut self, io: &mut impl CommandIo) {
        if self.guidance_refresh.is_none() {
            let (root, user_file, budget) = self.guidance_inputs();
            self.guidance_refresh = io.start_guidance_refresh(root, user_file, budget);
        }
    }

    pub(super) async fn finish_guidance_refresh(&mut self) {
        if let Some(refresh) = self
            .guidance_refresh
            .take_if(|refresh| refresh.is_finished())
            && let Ok(discovery) = refresh.await
        {
            self.guidance = discovery;
        }
    }

    /// Guidance files in context, for the status bar.
    pub(super) fn guidance_count(&self) -> usize {
        self.guidance
            .files
            .iter()
            .filter(|file| matches!(file.status, Status::Included | Status::Truncated { .. }))
            .count()
    }

    /// Ask git for the project state without blocking the view. Called at
    /// start, after each exchange, and after `/clear`; never on a timer.
    pub(super) fn refresh_git(&mut self) {
        self.request_git_refresh(&mut SystemCommandIo {
            io: self.io.clone(),
        });
    }

    pub(super) fn request_git_refresh(&mut self, io: &mut impl CommandIo) {
        if self.git_refresh.is_none() {
            self.git_refresh = io.start_git_refresh(self.root.clone());
        }
    }

    pub(super) async fn finish_git_refresh(&mut self) {
        if let Some(refresh) = self.git_refresh.take_if(|refresh| refresh.is_finished()) {
            self.git = refresh.await.ok().flatten();
        }
    }

    /// The worker binds a conversation to its model, so a model change
    /// starts a new conversation. Old session files stay on disk with traces.
    fn change_model(&mut self, model: String) -> String {
        self.settings.model = model;
        self.stop_summary();
        self.owner = None;
        let mut note = String::new();
        if self.state.take().is_some() {
            note.push_str(" Your next message starts a new conversation, because a conversation keeps the model it began with.");
        }
        note.push_str(" Use microgentic setup to make it the default.");
        note
    }
}

pub(super) trait CommandIo {
    fn load_agent(&mut self, path: &Path) -> anyhow::Result<AgentFile>;
    fn start_git_refresh(&mut self, root: PathBuf) -> Option<JoinHandle<Option<GitStatus>>>;
    fn start_guidance_refresh(
        &mut self,
        root: PathBuf,
        user_file: Option<PathBuf>,
        budget: usize,
    ) -> Option<JoinHandle<Discovery>>;
    fn load_conversation(&mut self, path: &Path) -> anyhow::Result<Option<SessionState>>;
    fn save_conversation(&mut self, path: &Path, state: &SessionState) -> anyhow::Result<()>;
}

/// The commands' effects, through the session's own gateways.
pub(super) struct SystemCommandIo {
    pub(super) io: RunIo,
}

impl CommandIo for SystemCommandIo {
    fn load_agent(&mut self, path: &Path) -> anyhow::Result<AgentFile> {
        agent_file::load_in(self.io.files(), path)
    }

    fn start_git_refresh(&mut self, root: PathBuf) -> Option<JoinHandle<Option<GitStatus>>> {
        let commands = Arc::clone(&self.io.project.commands);
        Some(tokio::spawn(async move {
            git_status(commands.as_ref(), &root).await
        }))
    }

    fn start_guidance_refresh(
        &mut self,
        root: PathBuf,
        user_file: Option<PathBuf>,
        budget: usize,
    ) -> Option<JoinHandle<Discovery>> {
        let io = self.io.clone();
        Some(tokio::task::spawn_blocking(move || {
            discover_guidance(&io, &root, user_file.as_deref(), budget)
        }))
    }

    fn load_conversation(&mut self, path: &Path) -> anyhow::Result<Option<SessionState>> {
        let files = self.io.files();
        files
            .exists(path)
            .then(|| crate::conversation::load_saved(files, path))
            .transpose()
    }

    fn save_conversation(&mut self, path: &Path, state: &SessionState) -> anyhow::Result<()> {
        crate::conversation::save_saved(self.io.files(), path, state)
    }
}

pub(super) fn run_command(view: &mut View, session: &mut Session, command: Command) {
    let mut io = SystemCommandIo {
        io: session.io.clone(),
    };
    run_command_with_io(view, session, command, &mut io);
}

pub(super) fn run_command_with_io(
    view: &mut View,
    session: &mut Session,
    command: Command,
    io: &mut impl CommandIo,
) {
    let output = match command {
        Command::Help => help_text(),
        Command::Guidance => {
            // Asked for directly, so read the files now rather than show a
            // result that may be a moment old.
            let (root, user_file, budget) = session.guidance_inputs();
            session.guidance = discover_guidance(&session.io, &root, user_file.as_deref(), budget);
            guidance_report(&session.guidance, &view.guidance_shown)
        }
        Command::Agent => match &session.agent {
            None => NO_AGENT.into(),
            // Asked for directly, so read the file now, as the next worker will.
            Some(agent) => match io.load_agent(&agent.path) {
                Ok(current) => {
                    let report = agent_report(&current);
                    session.agent = Some(current);
                    report
                }
                Err(error) => format!("{error:#}. The next message will fail until it is fixed.\n"),
            },
        },
        Command::Context => {
            view.context_panel.toggle();
            if view.context_panel.visible {
                "Context panel shown. It lists what the model received in its latest request. Ctrl-O or /context hides it.\n".into()
            } else {
                "Context panel hidden.\n".into()
            }
        }
        Command::Clear => {
            session.stop_summary();
            session.owner = None;
            session.state = None;
            view.forget_context();
            view.guidance_shown.clear();
            session.request_git_refresh(io);
            session.request_guidance_refresh(io);
            view.history.reset();
            view.history.start_block();
            view.history
                .push(Role::System, "Started a new conversation.\n");
            return;
        }
        Command::ShowModel => {
            let provider = session.settings.provider;
            if session.model_listing.is_none() {
                session.model_listing = Some(tokio::spawn(available_models(
                    Arc::clone(&session.io.models),
                    provider,
                )));
            }
            // The picker opens when the provider answers.
            view.panel = Some(Panel::Loading("Loading models…".into()));
            format!(
                "Model: {} on {}. Switch for this session with /model <id>.\n",
                session.settings.model,
                provider.as_str()
            )
        }
        Command::SetModel(model) if model == session.settings.model => {
            format!("Already using {model}.\n")
        }
        Command::SetModel(model) => {
            let note = session.change_model(model.clone());
            view.forget_context();
            format!("Model set to {model} for this session.{note}\n")
        }
        Command::ShowEffort => {
            let current = session
                .settings
                .reasoning_effort
                .as_deref()
                .unwrap_or("default");
            view.panel = Picker::new(
                Purpose::Effort,
                "Choose reasoning effort for this session",
                EFFORT_CHOICES.map(String::from).to_vec(),
                current,
            )
            .map(Panel::Choose);
            format!(
                "Effort: {}. Choose with /effort <level>: {}. default uses the model's own setting.\n",
                effort_label(&session.settings),
                EFFORT_CHOICES.join(", ")
            )
        }
        Command::SetEffort(effort) if effort == session.settings.reasoning_effort => {
            format!("Effort is already {}.\n", effort_label(&session.settings))
        }
        Command::SetEffort(effort) => {
            if let Some(path) = session.state.as_deref() {
                let saved = (|| -> anyhow::Result<()> {
                    let Some(mut state) = io.load_conversation(path)? else {
                        return Ok(());
                    };
                    state.reasoning_effort = effort
                        .as_deref()
                        .map(crate::cli::parse_reasoning_effort)
                        .transpose()
                        .map_err(anyhow::Error::msg)?;
                    io.save_conversation(path, &state)
                })();
                if let Err(error) = saved {
                    view.history.push(
                        Role::Error,
                        &format!("Could not save effort; setting unchanged: {error:#}\n"),
                    );
                    return;
                }
            }
            session.settings.reasoning_effort = effort;
            format!(
                "Effort set to {} for the next request. Conversation history kept. Use microgentic setup to make it the default.\n",
                effort_label(&session.settings)
            )
        }
    };
    view.history.push(Role::System, &output);
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop_summary();
    }
}

fn discover_guidance(
    io: &RunIo,
    root: &std::path::Path,
    user_file: Option<&std::path::Path>,
    budget: usize,
) -> Discovery {
    let home = (io.variable)("HOME").map(PathBuf::from);
    crate::guidance::discover_in(
        io.files(),
        &crate::guidance::Sources {
            project: root,
            home: home.as_deref(),
            user_file,
            budget_tokens: budget,
        },
    )
}

/// Each guidance file with its size and status, most general first.
fn guidance_report(discovery: &Discovery, shown: &std::collections::BTreeSet<String>) -> String {
    if discovery.files.is_empty() && discovery.nested.is_empty() {
        return "No project guidance found. Microgentic reads AGENTS.md (or CLAUDE.md) from this directory up to the repository root, and from beside config.json.\n".into();
    }
    let mut text = String::from("Project guidance, most general first:\n");
    for file in discovery.files.iter().chain(&discovery.nested) {
        let status = match (&file.status, &file.scope) {
            (Status::Included, _) => "included".to_owned(),
            (
                Status::Truncated {
                    shown_chars,
                    total_chars,
                },
                _,
            ) => format!("truncated to {shown_chars} of {total_chars} characters"),
            (Status::Pending, Scope::Nested { directory }) if shown.contains(&file.shown) => {
                format!("nested, shown for {directory}/")
            }
            (Status::Pending, Scope::Nested { directory }) => {
                format!("nested, shown when work reaches {directory}/")
            }
            (Status::Pending, _) => "pending".to_owned(),
            (Status::Excluded { reason }, _) => format!("left out: {reason}"),
        };
        text.push_str(&format!(
            "  {}  {}  {status}\n",
            file.shown,
            size(file.bytes)
        ));
    }
    text
}

const NO_AGENT: &str =
    "No agent file. Start the conversation with microgentic --agent <name|path> to work as one.\n";

/// The agent file the conversation works as: name, path, size and what is
/// ignored.
fn agent_report(agent: &AgentFile) -> String {
    let mut text = format!(
        "Working as {}\n  {}  {}  about {} tokens\n",
        agent.name,
        agent.path.display(),
        size(agent.bytes),
        agent.estimated_tokens()
    );
    if !agent.ignored_keys.is_empty() {
        text.push_str(&format!(
            "  Ignored frontmatter: {}\n",
            agent.ignored_keys.join(", ")
        ));
    }
    text.push_str("Each message carries it before project guidance. It is information: it does not change tools, validation, the model or stop rules.\n");
    text
}

fn size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    }
}

/// Open the model picker once the provider's list arrives. An empty list or
/// an error is reported in the history instead. Nothing is shown when the
/// user cancelled the loading notice.
pub(super) async fn finish_model_listing(view: &mut View, session: &mut Session) {
    let Some(listing) = session
        .model_listing
        .take_if(|listing| listing.is_finished())
    else {
        return;
    };
    let result = listing.await.map_err(|error| error.to_string()).flatten();
    if !matches!(view.panel, Some(Panel::Loading(_))) {
        return;
    }
    let provider = session.settings.provider.as_str();
    view.panel = None;
    match result {
        Ok(models) => match Picker::new(
            Purpose::Model,
            &format!("Choose a model from {provider} for this session"),
            models,
            &session.settings.model,
        ) {
            Some(picker) => view.panel = Some(Panel::Choose(picker)),
            None => {
                view.history.start_line();
                view.history
                    .push(Role::System, &format!("{provider} reported no models.\n"));
            }
        },
        Err(error) => {
            view.history.start_line();
            view.history.push(
                Role::Error,
                &format!("Could not list models from {provider}: {error}\n"),
            );
        }
    }
}

/// Ask the provider for its models, bounded so a stalled server cannot
/// leave the request open.
async fn available_models(
    models: Arc<dyn ModelGateways>,
    provider: Provider,
) -> Result<Vec<String>, String> {
    let request = async { models.direct(provider)?.get_available_models().await };
    match tokio::time::timeout(MODEL_LIST_TIMEOUT, request).await {
        Ok(result) => result.map_err(|error| error.to_string()),
        Err(_) => Err(format!(
            "no answer within {} seconds",
            MODEL_LIST_TIMEOUT.as_secs()
        )),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::history::{History, WELCOME};
    use super::super::{Phase, Status};
    use super::*;
    use anyhow::Context;
    use serde_json::{Value, json};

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
        session.config_path = Some(PathBuf::from("/custom/settings/preferences.json"));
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

    #[derive(Default)]
    pub(in crate::tui) struct MemoryIo {
        agent_file: Option<(PathBuf, &'static str)>,
        agent_reads: Vec<PathBuf>,
        conversation: Option<(PathBuf, Value)>,
        writes: Vec<(PathBuf, Value)>,
        save_error: Option<&'static str>,
        pub(in crate::tui) git_requests: Vec<PathBuf>,
        pub(in crate::tui) git_result: Option<JoinHandle<Option<GitStatus>>>,
        guidance_requests: Vec<(PathBuf, Option<PathBuf>, usize)>,
    }

    impl CommandIo for MemoryIo {
        fn load_agent(&mut self, path: &Path) -> anyhow::Result<AgentFile> {
            self.agent_reads.push(path.to_owned());
            let Some((_, text)) = self.agent_file.as_ref().filter(|(file, _)| file == path) else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "file unavailable",
                ))
                .with_context(|| format!("reading agent file {}", path.display()));
            };
            agent_file::decode(path.to_owned(), text.len() as u64, text.as_bytes().to_vec())
        }

        fn start_git_refresh(&mut self, root: PathBuf) -> Option<JoinHandle<Option<GitStatus>>> {
            self.git_requests.push(root);
            self.git_result.take()
        }

        fn start_guidance_refresh(
            &mut self,
            root: PathBuf,
            user_file: Option<PathBuf>,
            budget: usize,
        ) -> Option<JoinHandle<Discovery>> {
            self.guidance_requests.push((root, user_file, budget));
            None
        }

        fn load_conversation(&mut self, path: &Path) -> anyhow::Result<Option<SessionState>> {
            self.conversation
                .as_ref()
                .filter(|(saved_path, _)| saved_path == path)
                .map(|(_, state)| serde_json::from_value(state.clone()))
                .transpose()
                .map_err(Into::into)
        }

        fn save_conversation(&mut self, path: &Path, state: &SessionState) -> anyhow::Result<()> {
            let write = (path.to_owned(), serde_json::to_value(state)?);
            self.writes.push(write.clone());
            if let Some(error) = self.save_error {
                anyhow::bail!("{error}");
            }
            self.conversation = Some(write);
            Ok(())
        }
    }

    pub(in crate::tui) fn submit(
        view: &mut View,
        session: &mut Session,
        io: &mut MemoryIo,
        input: &str,
    ) {
        view.input = input.into();
        let mut active = None;
        super::super::submit_with_io(view, session, &mut active, Duration::ZERO, io).unwrap();
        assert!(view.input.is_empty());
        assert!(active.is_none());
    }

    fn saved_conversation() -> Value {
        json!({
            "schema_version": "microgentic_conversation.v1",
            "root": "/p",
            "provider": "omlx",
            "model": "first",
            "reasoning_effort": "low",
            "preserve_reasoning": true,
            "messages": [{"role": "user", "content": "Keep this history."}],
            "last_error": null,
            "config_path": "/custom/settings/preferences.json",
            "max_tokens": 4096
        })
    }

    #[test]
    fn effort_saves_only_the_conversation_and_keeps_its_history() {
        let mut view = view();
        let mut session = session();
        let config = session.config_path.clone().unwrap();
        let path = session.state.clone().unwrap();
        let saved = saved_conversation();
        let mut io = MemoryIo {
            conversation: Some((path.clone(), saved.clone())),
            ..MemoryIo::default()
        };
        view.history.push(Role::Plain, "You: Keep this history.\n");

        submit(&mut view, &mut session, &mut io, "/agent");
        submit(&mut view, &mut session, &mut io, "/model first");
        submit(&mut view, &mut session, &mut io, "/effort high");

        let mut expected = saved;
        expected["reasoning_effort"] = json!("high");
        let expected_writes = [(path.clone(), expected)];
        assert_eq!(io.writes, expected_writes);
        assert_eq!(session.config_path, Some(config.clone()));
        assert_eq!(session.state, Some(path));
        assert_eq!(session.settings.reasoning_effort.as_deref(), Some("high"));
        let history = history_text(&view);
        assert!(history.contains("You: Keep this history.\n"));
        assert!(history.ends_with(
            "Effort set to high for the next request. Conversation history kept. Use microgentic setup to make it the default.\n"
        ));

        view.guidance_shown.insert("project guidance".into());
        let preferences = serde_json::to_value(&session.settings).unwrap();
        submit(&mut view, &mut session, &mut io, "/clear");

        assert_eq!(io.writes, expected_writes);
        assert_eq!(session.config_path, Some(config));
        assert!(session.state.is_none());
        assert!(view.guidance_shown.is_empty());
        assert_eq!(
            serde_json::to_value(&session.settings).unwrap(),
            preferences
        );
        assert_eq!(
            history_text(&view),
            format!("{WELCOME}\nStarted a new conversation.\n")
        );
        assert_eq!(io.git_requests, [PathBuf::from("/p")]);
        assert_eq!(
            io.guidance_requests,
            [(
                PathBuf::from("/p"),
                Some(PathBuf::from("/custom/settings/AGENTS.md")),
                8_000
            )]
        );
    }

    #[test]
    fn a_failed_effort_save_reports_the_error_and_keeps_the_current_effort() {
        let mut view = view();
        let mut session = session();
        let path = session.state.clone().unwrap();
        let saved = saved_conversation();
        let mut io = MemoryIo {
            conversation: Some((path.clone(), saved.clone())),
            save_error: Some("disk is full"),
            ..MemoryIo::default()
        };
        view.history.push(Role::Plain, "You: Keep this history.\n");

        submit(&mut view, &mut session, &mut io, "/effort default");

        let mut attempted = saved.clone();
        attempted["reasoning_effort"] = Value::Null;
        assert_eq!(io.writes, [(path.clone(), attempted)]);
        assert_eq!(io.conversation, Some((path.clone(), saved)));
        assert_eq!(session.state, Some(path));
        assert_eq!(session.settings.reasoning_effort.as_deref(), Some("low"));
        assert!(history_text(&view).contains("You: Keep this history.\n"));
        assert_eq!(
            view.history.render(0, 200).runs.last().unwrap(),
            &(
                Role::Error,
                "Could not save effort; setting unchanged: disk is full\n".into()
            )
        );
    }

    #[test]
    fn effort_can_return_to_default_before_the_conversation_file_exists() {
        let mut view = view();
        let mut session = session();
        let path = session.state.clone();
        let mut io = MemoryIo::default();

        submit(&mut view, &mut session, &mut io, "/effort default");

        assert!(io.writes.is_empty());
        assert_eq!(session.state, path);
        assert_eq!(session.settings.reasoning_effort, None);
        assert!(history_text(&view).ends_with(
            "Effort set to model default for the next request. Conversation history kept. Use microgentic setup to make it the default.\n"
        ));
    }

    #[test]
    fn guidance_lists_the_projects_files_and_shows_the_user_file_under_home() {
        let project = crate::project_io::memory::MemoryProject::new();
        project
            .write(project.path().join("AGENTS.md"), "project rules")
            .unwrap();
        project.create_dir_all("/memory/home/settings").unwrap();
        project
            .write("/memory/home/settings/AGENTS.md", "user rules")
            .unwrap();
        let mut session = session();
        session.root = project.path().to_owned();
        session.config_path = Some(PathBuf::from("/memory/home/settings/config.json"));
        session.io = RunIo {
            variable: |name| (name == "HOME").then(|| "/memory/home".into()),
            ..project.run_io()
        };
        let mut view = view();

        submit(
            &mut view,
            &mut session,
            &mut MemoryIo::default(),
            "/guidance",
        );

        assert!(
            history_text(&view).ends_with(
                "Project guidance, most general first:\n  ~/settings/AGENTS.md  10 B  included\n  AGENTS.md  13 B  included\n"
            ),
            "{}",
            history_text(&view)
        );
    }

    #[test]
    fn the_sessions_own_files_hold_the_agent_and_the_conversation() {
        let project = crate::project_io::memory::MemoryProject::new();
        let mut io = SystemCommandIo {
            io: project.run_io(),
        };
        let path = project.path().join("conversation.json");
        assert!(io.load_conversation(&path).unwrap().is_none());
        let state = serde_json::from_value(saved_conversation()).unwrap();
        io.save_conversation(&path, &state).unwrap();
        let loaded = io.load_conversation(&path).unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(loaded).unwrap(),
            serde_json::to_value(state).unwrap()
        );

        let agent = project.path().join("careful.md");
        project
            .write(&agent, "---\nname: careful\n---\nRead closely.\n")
            .unwrap();
        assert_eq!(io.load_agent(&agent).unwrap().name, "careful");
    }

    #[test]
    fn the_guidance_report_lists_files_sizes_and_status() {
        use crate::guidance::{GuidanceFile, Status as Found};
        let file = |shown: &str, scope: Scope, status: Found, bytes: u64| GuidanceFile {
            shown: shown.into(),
            scope,
            sha256: String::new(),
            bytes,
            status,
            text: String::new(),
        };
        let discovery = Discovery {
            files: vec![
                file(
                    "~/.config/microgentic/AGENTS.md",
                    Scope::User,
                    Found::Included,
                    300,
                ),
                file(
                    "AGENTS.md",
                    Scope::Directory {
                        levels_up: 0,
                        repository_root: true,
                    },
                    Found::Truncated {
                        shown_chars: 100,
                        total_chars: 400,
                    },
                    4_096,
                ),
            ],
            nested: vec![
                file(
                    "docs/AGENTS.md",
                    Scope::Nested {
                        directory: "docs".into(),
                    },
                    Found::Pending,
                    50,
                ),
                file(
                    "web/AGENTS.md",
                    Scope::Nested {
                        directory: "web".into(),
                    },
                    Found::Pending,
                    60,
                ),
            ],
            budget_tokens: 8_000,
        };
        let shown = std::collections::BTreeSet::from(["web/AGENTS.md".to_owned()]);
        let report = guidance_report(&discovery, &shown);
        assert_eq!(
            report,
            "Project guidance, most general first:\n  ~/.config/microgentic/AGENTS.md  300 B  included\n  AGENTS.md  4.0 KB  truncated to 100 of 400 characters\n  docs/AGENTS.md  50 B  nested, shown when work reaches docs/\n  web/AGENTS.md  60 B  nested, shown for web/\n"
        );
        assert!(
            guidance_report(&Discovery::default(), &shown)
                .starts_with("No project guidance found.")
        );
    }

    #[test]
    fn agent_reports_no_selection_then_reloads_the_selected_file_and_reports_its_loss() {
        let path = PathBuf::from("/p/careful-reviewer.md");
        let mut view = view();
        let mut session = session();
        let mut io = MemoryIo::default();

        submit(&mut view, &mut session, &mut io, "/agent");

        assert!(history_text(&view).ends_with(
            "No agent file. Start the conversation with microgentic --agent <name|path> to work as one.\n"
        ));
        assert!(io.agent_reads.is_empty());

        let original = b"---\nname: careful\ntools: Read\n---\nRead closely.\n";
        session.agent = Some(
            agent_file::decode(path.clone(), original.len() as u64, original.to_vec()).unwrap(),
        );
        let updated =
            "---\nname: very-careful\ntools: Read\nmodel: opus\n---\nRead every line closely.\n";
        io.agent_file = Some((path.clone(), updated));

        submit(&mut view, &mut session, &mut io, "/agent");

        assert_eq!(io.agent_reads, std::slice::from_ref(&path));
        let report = format!(
            "Working as very-careful\n  /p/careful-reviewer.md  {} B  about 6 tokens\n  Ignored frontmatter: tools, model\nEach message carries it before project guidance. It is information: it does not change tools, validation, the model or stop rules.\n",
            updated.len()
        );
        assert!(history_text(&view).ends_with(&report));
        let selected = session.agent.clone().unwrap();
        assert_eq!(selected.path, path);
        assert_eq!(selected.name, "very-careful");
        assert_eq!(selected.body, "Read every line closely.");

        io.agent_file = None;
        submit(&mut view, &mut session, &mut io, "/agent");

        assert_eq!(io.agent_reads, [path.clone(), path]);
        assert!(history_text(&view).ends_with(
            "reading agent file /p/careful-reviewer.md: file unavailable. The next message will fail until it is fixed.\n"
        ));
        assert_eq!(session.agent, Some(selected));
        assert!(io.writes.is_empty());
    }

    #[test]
    fn selecting_the_current_model_keeps_the_conversation_and_changing_it_resets() {
        let mut view = view();
        let mut session = session();
        let path = session.state.clone();
        let mut io = MemoryIo::default();

        submit(&mut view, &mut session, &mut io, "/model first");

        assert_eq!(session.state, path);
        assert!(history_text(&view).ends_with("Already using first.\n"));

        submit(&mut view, &mut session, &mut io, "/model second");

        assert_eq!(session.settings.model, "second");
        assert!(session.state.is_none());
        assert_eq!(
            view.history.render(0, 200).runs.last().unwrap(),
            &(Role::System, "Model set to second for this session. Your next message starts a new conversation, because a conversation keeps the model it began with. Use microgentic setup to make it the default.\n".into())
        );
        assert!(io.writes.is_empty());
    }
}
