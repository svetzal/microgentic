//! Shared in-process CLI driver with a scripted model gateway.
use super::*;
use crate::outcome_test_io::OutcomeIo;
use crate::project_io::memory::{MemoryProject, Reply};
use mojentic::llm::{gateway::StreamChunk, models::LlmToolCall};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

/// A project in memory with state and config beside it.
pub(super) struct Workspace {
    pub(super) files: MemoryProject,
    pub(super) base: PathBuf,
    pub(super) project: PathBuf,
    pub(super) state: PathBuf,
    pub(super) config: PathBuf,
    /// What each run is given, apart from its model. Its environment names
    /// `state` and nothing else.
    pub(super) io: RunIo,
}

/// Where [`Workspace`] keeps state, as the variable that names it.
pub(super) fn state_variable(name: &str) -> Option<std::ffi::OsString> {
    (name == "XDG_STATE_HOME").then(|| "/memory/state".into())
}

impl Workspace {
    pub(super) fn new() -> Self {
        let files = MemoryProject::new();
        let project = files.path().to_owned();
        let base = project
            .parent()
            .expect("the project has a parent")
            .to_owned();
        script_commands(&files);
        Self {
            io: RunIo {
                variable: state_variable,
                ..files.run_io()
            },
            state: base.join("state"),
            config: base.join("config.json"),
            project,
            base,
            files,
        }
    }

    /// Write a project file, creating its directories.
    pub(super) fn write(&self, path: &str, text: &str) -> PathBuf {
        let full = self.project.join(path);
        self.files
            .create_dir_all(full.parent().expect("file parent"))
            .expect("file directory");
        self.files
            .write(&full, text)
            .expect("writing a project file");
        full
    }

    pub(super) fn read(&self, path: &str) -> String {
        self.files
            .read_to_string(self.project.join(path))
            .expect("reading a project file")
    }

    /// Saved preferences for the TUI and everyday `run`.
    pub(super) fn configure(&self, provider: &str, model: &str, effort: Option<&str>) {
        let config = serde_json::json!({
            "schema_version": "microgentic_config.v1",
            "provider": provider,
            "model": model,
            "reasoning_effort": effort,
        });
        self.files
            .write(&self.config, config.to_string())
            .expect("writing the config");
    }

    /// Make the project a Git repository with one commit of its files.
    pub(super) fn git_init(&self) {
        self.files.commands.git_init(&self.project);
    }

    /// Run trace files.
    pub(super) fn traces(&self) -> Vec<PathBuf> {
        self.run_directories("run-")
            .into_iter()
            .flat_map(|run| self.files.read_dir(run.join("traces")).unwrap_or_default())
            .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
            .collect()
    }

    fn run_directories(&self, prefix: &str) -> Vec<PathBuf> {
        self.files
            .read_dir(self.state.join("microgentic/runs"))
            .unwrap_or_default()
            .into_iter()
            .filter(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with(prefix))
            })
            .collect()
    }

    /// The records of one JSONL trace.
    pub(super) fn trace_records(&self, path: &Path) -> Vec<Value> {
        self.files
            .read_to_string(path)
            .expect("reading a trace")
            .lines()
            .map(|line| serde_json::from_str(line).expect("trace line is JSON"))
            .collect()
    }

    /// Payloads of every record of `kind` in a trace.
    pub(super) fn trace_payloads(&self, path: &Path, kind: &str) -> Vec<Value> {
        self.trace_records(path)
            .into_iter()
            .filter(|record| record["kind"] == kind)
            .map(|record| record["payload"].clone())
            .collect()
    }
}

/// What the shell commands in these tests do.
fn script_commands(files: &MemoryProject) {
    let commands = &files.commands;
    for command in ["true", "exit 0"] {
        commands.on(command, |_| Reply::exit(0));
    }
    for (command, file, pattern) in [
        ("grep -c 'a + b' calc.py", "calc.py", "a + b"),
        ("grep -c Hello greeting.txt", "greeting.txt", "Hello"),
        (
            "grep -c 'Hello there' greeting.txt",
            "greeting.txt",
            "Hello there",
        ),
    ] {
        commands.on(command, move |call| {
            let text = call.read(file).unwrap_or_default();
            let count = text.lines().filter(|line| line.contains(pattern)).count();
            Reply::exit(i32::from(count == 0)).stdout(format!("{count}\n"))
        });
    }
    commands.on("grep -q hi hello.txt", |call| {
        match call.read("hello.txt") {
            Some(text) => Reply::exit(i32::from(!text.contains("hi"))),
            None => Reply::exit(2).stderr("grep: hello.txt: No such file or directory\n"),
        }
    });
    commands.on("printf new > new.txt && rm old.txt", |call| {
        call.write("new.txt", "new");
        call.remove("old.txt");
        Reply::exit(0)
    });
    commands.on("git stash push -q", |call| {
        call.git_stash_push();
        Reply::exit(0)
    });
    commands.on("printf new > tracked.txt && git stash push -q", |call| {
        call.write("tracked.txt", "new");
        call.git_stash_push();
        Reply::exit(0)
    });
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Wire {
    Omlx,
    Ollama,
    Vllm,
    Lmstudio,
}
impl Wire {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Omlx => "omlx",
            Self::Ollama => "ollama",
            Self::Vllm => "vllm",
            Self::Lmstudio => "lmstudio",
        }
    }
}
pub(super) struct ScriptedGateway {
    wire: Wire,
    turns: Vec<Vec<StreamChunk>>,
    calls: AtomicUsize,
    requests: Mutex<Vec<Value>>,
    metadata_models: Mutex<Vec<String>>,
    metadata: Option<mojentic::llm::gateway::ModelContextWindow>,
}
impl ScriptedGateway {
    pub(super) fn turns(wire: Wire, turns: Vec<Vec<StreamChunk>>) -> Self {
        Self {
            wire,
            turns,
            calls: AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
            metadata_models: Mutex::new(Vec::new()),
            metadata: None,
        }
    }
    pub(super) fn replying(wire: Wire, steps: Vec<StreamChunk>) -> Self {
        Self::turns(wire, vec![steps])
    }
    pub(super) fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }
    pub(super) fn metadata_models(&self) -> Vec<String> {
        self.metadata_models.lock().unwrap().clone()
    }
    pub(super) fn with_metadata(
        mut self,
        metadata: mojentic::llm::gateway::ModelContextWindow,
    ) -> Self {
        self.metadata = Some(metadata);
        self
    }
    pub(super) fn request_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
    pub(super) fn wire(&self) -> Wire {
        self.wire
    }
}
pub(super) fn content(text: &str) -> StreamChunk {
    StreamChunk::Content(text.into())
}
pub(super) fn tool(name: &str, arguments: Value) -> StreamChunk {
    tool_with_id(&format!("call-{name}"), name, arguments)
}
pub(super) fn tool_with_id(id: &str, name: &str, arguments: Value) -> StreamChunk {
    StreamChunk::ToolCalls(vec![LlmToolCall {
        id: Some(id.into()),
        name: name.into(),
        arguments: serde_json::from_value(arguments).unwrap(),
    }])
}
pub(super) fn microgentic() -> &'static str {
    "microgentic"
}
pub(super) fn legacy_binary() -> &'static str {
    "adaptive-agent-harness"
}
pub(super) struct Output {
    pub(super) status: Status,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}
pub(super) struct Status(ExitCode);
impl Status {
    pub(super) fn success(&self) -> bool {
        self.0 == ExitCode::SUCCESS
    }
    pub(super) fn code(&self) -> Option<i32> {
        (0..=255u8)
            .find(|n| self.0 == ExitCode::from(*n))
            .map(i32::from)
    }
}
pub(super) fn execute(
    binary: &str,
    args: &[&str],
    provider: &ScriptedGateway,
    workspace: &Workspace,
) -> Output {
    execute_input(binary, args, provider, workspace, b"")
}

pub(super) fn execute_input(
    binary: &str,
    args: &[&str],
    provider: &ScriptedGateway,
    workspace: &Workspace,
    stdin: &[u8],
) -> Output {
    execute_input_result(binary, args, provider, workspace, stdin).unwrap()
}

/// Preserve dispatch errors so rejection tests inspect the real error, not a
/// synthetic process status or an outcome constructed by the test driver.
pub(super) fn execute_input_result(
    binary: &str,
    args: &[&str],
    provider: &ScriptedGateway,
    workspace: &Workspace,
    stdin: &[u8],
) -> Result<Output> {
    let mut argv = vec![binary];
    if !args.contains(&"--config") {
        argv.extend(["--config", workspace.config.to_str().unwrap()]);
    }
    argv.extend_from_slice(args);
    let parse = |argv: &[&str]| command_definition().try_get_matches_from(argv).unwrap();
    // A bare conversation takes no `--dir`.
    let has_command = parse(&argv).subcommand_name().is_some();
    if has_command && !args.contains(&"--dir") && !args.contains(&"setup") {
        argv.extend(["--dir", workspace.project.to_str().unwrap()]);
    }
    let cli = Cli::from_arg_matches(&parse(&argv)).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let metadata = provider.metadata.clone();
    let io = Arc::new(OutcomeIo {
        streams: Mutex::new(provider.turns.clone().into()),
        calls: AtomicUsize::new(0),
        discoveries: AtomicUsize::new(0),
        metadata: Box::new(move || Box::pin(std::future::ready(Ok(metadata.clone())))),
        requests: Mutex::new(Vec::new()),
        metadata_models: Mutex::new(Vec::new()),
    });
    let sequential = matches!(
        &cli.command,
        Some(Command::RunSequential(_))
            | Some(Command::Benchmark {
                command: BenchmarkCommand::RunSequential(_)
            })
    );
    let everyday = binary != legacy_binary()
        && matches!(&cli.command, Some(Command::Run(run)) if run.experiment.is_none() && run.contract.is_none());
    let run_io = RunIo {
        models: Arc::new(io.clone()),
        ..workspace.io.clone()
    };
    // No input stands for a terminal, which is never read.
    let mut stdin = stdin;
    let result = runtime.block_on(dispatch_cli(
        &run_io,
        cli,
        binary == legacy_binary(),
        false,
        (!stdin.is_empty()).then_some(&mut stdin as &mut (dyn Read + Send)),
        &mut stdout,
        &mut stderr,
    ));
    if everyday && result.is_ok() {
        assert_eq!(
            io.discoveries.load(Ordering::SeqCst),
            1,
            "everyday metadata lookup uses the in-process gateway"
        );
    }
    provider
        .calls
        .fetch_add(io.calls.load(Ordering::SeqCst), Ordering::SeqCst);
    provider
        .requests
        .lock()
        .unwrap()
        .extend(io.requests.lock().unwrap().iter().cloned());
    provider
        .metadata_models
        .lock()
        .unwrap()
        .extend(io.metadata_models.lock().unwrap().iter().cloned());
    if let Ok(summary) = serde_json::from_slice::<Value>(&stdout)
        && !sequential
    {
        assert_eq!(summary["provider"], provider.wire.name());
    }
    result.map(|code| Output {
        status: Status(code),
        stdout,
        stderr,
    })
}
pub(super) fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("stdout is UTF-8")
}

pub(super) fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

pub(super) fn summary(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "the summary is JSON: {error}\n{}\n{}",
            stdout(output),
            stderr(output)
        )
    })
}
