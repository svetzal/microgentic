//! In-memory files and scripted commands for the suite that runs on every
//! build. Never compiled into a binary. There are no symbolic links here:
//! escaping a scope through one is for the integration tests to show.
use super::*;
use std::collections::{BTreeMap, HashMap};
use std::path::Component;
use std::sync::Mutex;
use std::time::Duration;

/// A time of day that moves only by its own step, once per reading.
#[derive(Debug)]
pub(crate) struct SteppingClock {
    next: Mutex<DateTime<Utc>>,
    step: chrono::Duration,
}

impl SteppingClock {
    pub(crate) fn new(start: DateTime<Utc>, step: chrono::Duration) -> Self {
        Self {
            next: Mutex::new(start),
            step,
        }
    }

    pub(crate) fn fixed(at: DateTime<Utc>) -> Self {
        Self::new(at, chrono::Duration::zero())
    }
}

impl Clock for SteppingClock {
    fn utc_now(&self) -> DateTime<Utc> {
        let mut next = self.next.lock().expect("clock mutex poisoned");
        let now = *next;
        *next += self.step;
        now
    }
}

/// For runs that must not ask for a model.
#[derive(Debug)]
struct NoModels;

#[async_trait]
impl ModelGateways for NoModels {
    fn direct(
        &self,
        provider: crate::agent::Provider,
    ) -> mojentic::Result<Arc<dyn mojentic::llm::LlmGateway>> {
        panic!(
            "unexpected {} gateway: none was scripted",
            provider.as_str()
        )
    }

    async fn worker(
        &self,
        provider: crate::agent::Provider,
        _: &crate::recovery::RecoverySettings,
        _: mojentic::llm::recovery::RecoveryCall,
        _: Arc<crate::recovery::Evidence>,
    ) -> anyhow::Result<Arc<dyn mojentic::llm::LlmGateway>> {
        panic!("unexpected {} worker: none was scripted", provider.as_str())
    }
}

/// Where every memory project is.
const ROOT: &str = "/memory/project";
/// What a memory run starts as its own executable.
pub(crate) const EXECUTABLE: &str = "/memory/bin/microgentic";

#[derive(Debug, Clone)]
enum Node {
    Directory,
    File { content: Vec<u8>, version: u64 },
}

/// Which entries a walk passes over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Walk {
    /// Hidden entries, and what `.gitignore` files name anywhere.
    Visible,
    /// Only what `.gitignore` files name inside a repository.
    Unignored,
}

/// The `.gitignore` files that apply, outermost first. `None` where none can.
type IgnoreRules = Option<Vec<ignore::gitignore::Gitignore>>;

#[derive(Debug, Default)]
struct State {
    nodes: BTreeMap<PathBuf, Node>,
    /// Stands in for the clock: later writes have later modification times.
    version: u64,
    unique: u64,
    /// Writes at or below these paths fail.
    unwritable: Vec<PathBuf>,
    locked: std::collections::BTreeSet<PathBuf>,
}

/// A project that exists only in memory. Its methods take the shapes of
/// `std::fs` functions, so a test reads the way it would against a disk.
#[derive(Debug, Clone)]
pub(crate) struct MemoryProject {
    root: PathBuf,
    state: Arc<Mutex<State>>,
    pub(crate) commands: ScriptedCommands,
}

/// `path` without `.` and `..`, taken from `/` when relative.
fn normal(path: &Path) -> PathBuf {
    let mut result = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::Normal(name) => result.push(name),
            Component::ParentDir => {
                result.pop();
            }
            _ => {}
        }
    }
    result
}

/// The error an operating system gives, so messages read the same.
fn missing() -> io::Error {
    io::Error::from_raw_os_error(libc::ENOENT)
}

impl State {
    fn get(&self, path: &Path) -> io::Result<&Node> {
        self.nodes.get(&normal(path)).ok_or_else(missing)
    }

    fn content(&self, path: &Path) -> io::Result<&[u8]> {
        match self.get(path)? {
            Node::File { content, .. } => Ok(content),
            Node::Directory => Err(io::Error::from_raw_os_error(libc::EISDIR)),
        }
    }

    fn check_writable(&self, path: &Path) -> io::Result<()> {
        if self.unwritable.iter().any(|root| path.starts_with(root)) {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        Ok(())
    }

    fn put(&mut self, path: &Path, content: Vec<u8>) -> io::Result<()> {
        let path = normal(path);
        self.check_writable(&path)?;
        match path.parent().map(|parent| self.get(parent)) {
            Some(Ok(Node::Directory)) => {}
            Some(Ok(Node::File { .. })) => {
                return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
            }
            _ => return Err(missing()),
        }
        if matches!(self.nodes.get(&path), Some(Node::Directory)) {
            return Err(io::Error::from_raw_os_error(libc::EISDIR));
        }
        self.version += 1;
        let version = self.version;
        self.nodes.insert(path, Node::File { content, version });
        Ok(())
    }

    fn make_directories(&mut self, path: &Path) -> io::Result<()> {
        let path = normal(path);
        if path
            .ancestors()
            .any(|ancestor| matches!(self.nodes.get(ancestor), Some(Node::File { .. })))
        {
            return Err(io::Error::from_raw_os_error(libc::EEXIST));
        }
        for ancestor in path.ancestors() {
            self.nodes.insert(ancestor.to_owned(), Node::Directory);
        }
        Ok(())
    }

    fn info(node: &Node) -> FileInfo {
        match node {
            Node::Directory => FileInfo {
                kind: FileKind::Directory,
                len: 0,
                modified: None,
            },
            Node::File { content, version } => FileInfo {
                kind: FileKind::File,
                len: content.len() as u64,
                modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(*version)),
            },
        }
    }

    fn children(&self, directory: &Path) -> Vec<(PathBuf, FileInfo)> {
        let directory = normal(directory);
        self.nodes
            .range(directory.clone()..)
            .take_while(|(path, _)| path.starts_with(&directory))
            .filter(|(path, _)| path.parent() == Some(&directory))
            .map(|(path, node)| (path.clone(), Self::info(node)))
            .collect()
    }

    /// The rules in force inside `directory`, given those around it.
    fn rules_within(&self, directory: &Path, walk: Walk, mut rules: IgnoreRules) -> IgnoreRules {
        if walk == Walk::Unignored && self.get(&directory.join(".git")).is_ok() {
            rules = Some(Vec::new());
        }
        if let Some(rules) = &mut rules
            && let Ok(content) = self.content(&directory.join(".gitignore"))
        {
            let mut builder = ignore::gitignore::GitignoreBuilder::new(directory);
            for line in String::from_utf8_lossy(content).lines() {
                builder.add_line(None, line).unwrap();
            }
            rules.push(builder.build().unwrap());
        }
        rules
    }

    fn walk(
        &self,
        directory: &Path,
        depth: usize,
        walk: Walk,
        rules: IgnoreRules,
        found: &mut Vec<(PathBuf, FileKind)>,
    ) {
        let rules = self.rules_within(directory, walk, rules);
        for (path, info) in self.children(directory) {
            let hidden = walk == Walk::Visible
                && path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with('.'));
            let ignored = rules
                .iter()
                .flatten()
                .rev()
                .map(|rule| rule.matched(&path, info.is_dir()))
                .find(|matched| !matched.is_none())
                .is_some_and(|matched| matched.is_ignore());
            if hidden || ignored {
                continue;
            }
            found.push((path.clone(), info.kind));
            if info.is_dir() && depth > 1 {
                self.walk(&path, depth - 1, walk, rules.clone(), found);
            }
        }
    }
}

impl MemoryProject {
    /// An empty project directory.
    pub(crate) fn new() -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let project = Self {
            root: PathBuf::from(ROOT),
            commands: ScriptedCommands::new(Arc::clone(&state)),
            state,
        };
        project.create_dir_all(&project.root).unwrap();
        project
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("memory project mutex poisoned")
    }

    pub(crate) fn path(&self) -> &Path {
        &self.root
    }

    pub(crate) fn io(&self) -> ProjectIo {
        ProjectIo {
            files: Arc::new(self.clone()),
            commands: Arc::new(self.commands.clone()),
        }
    }

    /// A run in this project, with an empty environment, a fixed clock, an
    /// unknown harness checkout, no model and no termination signal.
    pub(crate) fn run_io(&self) -> RunIo {
        RunIo {
            project: self.io(),
            harness_source_state: HarnessSourceState::default,
            variable: |_| None,
            working_dir: || Ok(PathBuf::from(ROOT)),
            executable: || Ok(PathBuf::from(EXECUTABLE)),
            enter_dir: |path| {
                if path == Path::new(ROOT) {
                    Ok(())
                } else {
                    Err(missing())
                }
            },
            clock: Arc::new(SteppingClock::fixed(DateTime::UNIX_EPOCH)),
            models: Arc::new(NoModels),
            watch_termination: |_| Ok(tokio::spawn(async {})),
        }
    }

    pub(crate) fn write(
        &self,
        path: impl AsRef<Path>,
        content: impl AsRef<[u8]>,
    ) -> io::Result<()> {
        self.state().put(path.as_ref(), content.as_ref().to_vec())
    }

    /// Make every later write at or below `path` fail.
    pub(crate) fn fail_writes(&self, path: &Path) {
        self.state().unwritable.push(normal(path));
    }

    pub(crate) fn read(&self, path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
        self.state().content(path.as_ref()).map(<[u8]>::to_vec)
    }

    pub(crate) fn read_to_string(&self, path: impl AsRef<Path>) -> io::Result<String> {
        utf8(self.read(path)?)
    }

    pub(crate) fn create_dir_all(&self, path: impl AsRef<Path>) -> io::Result<()> {
        self.state().make_directories(path.as_ref())
    }

    pub(crate) fn remove_file(&self, path: impl AsRef<Path>) -> io::Result<()> {
        let mut state = self.state();
        state.content(path.as_ref())?;
        state.nodes.remove(&normal(path.as_ref()));
        Ok(())
    }

    /// Paths of a directory's children, in name order.
    pub(crate) fn read_dir(&self, directory: impl AsRef<Path>) -> io::Result<Vec<PathBuf>> {
        let state = self.state();
        state.get(directory.as_ref())?;
        let children = state.children(directory.as_ref());
        Ok(children.into_iter().map(|(path, _)| path).collect())
    }

    pub(crate) fn exists(&self, path: impl AsRef<Path>) -> bool {
        self.state().get(path.as_ref()).is_ok()
    }

    pub(crate) fn is_file(&self, path: impl AsRef<Path>) -> bool {
        matches!(self.state().get(path.as_ref()), Ok(Node::File { .. }))
    }

    pub(crate) fn is_dir(&self, path: impl AsRef<Path>) -> bool {
        matches!(self.state().get(path.as_ref()), Ok(Node::Directory))
    }
}

#[derive(Debug)]
struct MemoryAppend {
    path: PathBuf,
    state: Arc<Mutex<State>>,
}

impl Write for MemoryAppend {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut state = self.state.lock().expect("memory project mutex poisoned");
        state.check_writable(&self.path)?;
        state.version += 1;
        let now = state.version;
        // An open file outlives its name, so a removed one takes the bytes.
        if let Some(Node::File { content, version }) = state.nodes.get_mut(&self.path) {
            content.extend_from_slice(bytes);
            *version = now;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Debug)]
struct MemoryLock {
    path: PathBuf,
    state: Arc<Mutex<State>>,
}
impl Lock for MemoryLock {}
impl Drop for MemoryLock {
    fn drop(&mut self) {
        let mut state = self.state.lock().expect("memory project mutex poisoned");
        state.locked.remove(&self.path);
    }
}

impl ProjectFiles for MemoryProject {
    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        self.state().get(path)?;
        Ok(normal(path))
    }

    fn metadata(&self, path: &Path) -> io::Result<FileInfo> {
        self.state().get(path).map(State::info)
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        MemoryProject::read(self, path)
    }

    fn read_up_to(&self, path: &Path, limit: u64) -> io::Result<Vec<u8>> {
        let mut content = MemoryProject::read(self, path)?;
        content.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        Ok(content)
    }

    fn write(&self, path: &Path, content: &[u8]) -> io::Result<()> {
        MemoryProject::write(self, path, content)
    }

    fn replace(&self, path: &Path, content: &[u8]) -> io::Result<()> {
        MemoryProject::write(self, path, content)
    }

    fn append(&self, path: &Path, content: &[u8]) -> io::Result<()> {
        let mut state = self.state();
        let mut whole = match state.content(path) {
            Ok(before) => before.to_vec(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        whole.extend_from_slice(content);
        state.put(path, whole)
    }

    fn create_new(&self, path: &Path) -> io::Result<Box<dyn AppendFile>> {
        let mut state = self.state();
        if state.get(path).is_ok() {
            return Err(io::Error::from_raw_os_error(libc::EEXIST));
        }
        state.put(path, Vec::new())?;
        Ok(Box::new(MemoryAppend {
            path: normal(path),
            state: Arc::clone(&self.state),
        }))
    }

    fn create_unique_dir(&self, parent: &Path, prefix: &str) -> io::Result<PathBuf> {
        let mut state = self.state();
        state.get(parent)?;
        state.unique += 1;
        let path = parent.join(format!("{prefix}{:06}", state.unique));
        state.make_directories(&path)?;
        Ok(path)
    }

    fn create_unique_file(
        &self,
        parent: &Path,
        prefix: &str,
        suffix: &str,
        content: &[u8],
    ) -> io::Result<PathBuf> {
        let mut state = self.state();
        state.unique += 1;
        let path = parent.join(format!("{prefix}{:06}{suffix}", state.unique));
        state.put(&path, content.to_vec())?;
        Ok(path)
    }

    fn list(&self, directory: &Path) -> io::Result<Vec<io::Result<DirectoryEntry>>> {
        let state = self.state();
        state.get(directory)?;
        Ok(state
            .children(directory)
            .into_iter()
            .map(|(path, info)| {
                Ok(DirectoryEntry {
                    path,
                    info: Ok(info),
                })
            })
            .collect())
    }

    fn walk_visible(&self, root: &Path, max_depth: usize) -> Vec<(PathBuf, FileKind)> {
        let mut found = Vec::new();
        self.state()
            .walk(root, max_depth, Walk::Visible, Some(Vec::new()), &mut found);
        found
    }

    fn walk_unignored(&self, root: &Path) -> Vec<io::Result<(PathBuf, FileKind)>> {
        let state = self.state();
        let kind = match state.get(root) {
            Ok(node) => State::info(node).kind,
            Err(error) => return vec![Err(error)],
        };
        let mut found = vec![(root.to_owned(), kind)];
        let around: Vec<_> = root.ancestors().skip(1).collect();
        let rules = around.into_iter().rev().fold(None, |rules, directory| {
            state.rules_within(directory, Walk::Unignored, rules)
        });
        state.walk(root, usize::MAX, Walk::Unignored, rules, &mut found);
        found.into_iter().map(Ok).collect()
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        MemoryProject::create_dir_all(self, path)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        MemoryProject::remove_file(self, path)
    }

    fn try_lock(&self, path: &Path) -> io::Result<Result<HeldLock, TryLockError>> {
        let path = normal(path);
        let mut state = self.state();
        if state.get(&path).is_err() {
            state.put(&path, Vec::new())?;
        }
        if !state.locked.insert(path.clone()) {
            return Ok(Err(TryLockError::WouldBlock));
        }
        Ok(Ok(Box::new(MemoryLock {
            path,
            state: Arc::clone(&self.state),
        })))
    }

    fn lock_is_held(&self, path: &Path) -> bool {
        self.state().locked.contains(&normal(path))
    }
}

/// What a scripted command prints and how it exits.
#[derive(Debug, Clone, Default)]
pub(crate) struct Reply {
    code: i32,
    stdout: String,
    stderr: String,
    hangs: bool,
}

impl Reply {
    /// A command that never finishes, unless it was started and is killed.
    pub(crate) fn never() -> Self {
        Self {
            hangs: true,
            ..Self::default()
        }
    }

    pub(crate) fn exit(code: i32) -> Self {
        Self {
            code,
            ..Self::default()
        }
    }

    pub(crate) fn stdout(mut self, text: impl Into<String>) -> Self {
        self.stdout = text.into();
        self
    }

    pub(crate) fn stderr(mut self, text: impl Into<String>) -> Self {
        self.stderr = text.into();
        self
    }

    pub(crate) fn output(self) -> Output {
        Output {
            status: exit_status(self.code),
            stdout: self.stdout.into_bytes(),
            stderr: self.stderr.into_bytes(),
        }
    }
}

#[cfg(unix)]
fn exit_status(code: i32) -> std::process::ExitStatus {
    std::os::unix::process::ExitStatusExt::from_raw(code << 8)
}

#[cfg(windows)]
fn exit_status(code: i32) -> std::process::ExitStatus {
    std::os::windows::process::ExitStatusExt::from_raw(code as u32)
}

/// How a command ended by [`CommandControl::kill`] exits.
fn killed_status() -> std::process::ExitStatus {
    #[cfg(unix)]
    return std::os::unix::process::ExitStatusExt::from_raw(libc::SIGKILL);
    #[cfg(windows)]
    return exit_status(1);
}

/// Records the signals a scripted command is sent.
#[derive(Debug, Default)]
struct ScriptedControl {
    signals: Arc<Mutex<Vec<CommandSignal>>>,
    killed: Arc<tokio::sync::Notify>,
}

impl CommandControl for ScriptedControl {
    fn interrupt(&self) {
        self.signals.lock().unwrap().push(CommandSignal::Interrupt);
    }

    fn kill(&self) {
        self.signals.lock().unwrap().push(CommandSignal::Kill);
        self.killed.notify_one();
    }
}

/// For a test's stand-in run that no command is behind.
pub(crate) fn no_command() -> Box<dyn CommandControl> {
    Box::new(ScriptedControl::default())
}

/// One scripted command's view of the project it runs in.
pub(crate) struct Invocation<'a> {
    cwd: PathBuf,
    pub(crate) request: &'a CommandRequest,
    commands: &'a ScriptedCommands,
}

impl Invocation<'_> {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.commands
            .state
            .lock()
            .expect("memory project mutex poisoned")
    }

    /// Write a file relative to the command's directory, creating its parents.
    pub(crate) fn write(&self, path: &str, content: &str) {
        let path = self.cwd.join(path);
        let mut state = self.state();
        state.make_directories(path.parent().unwrap()).unwrap();
        state.put(&path, content.into()).unwrap();
    }

    pub(crate) fn append(&self, path: &str, content: &str) {
        let before = self.read(path).unwrap_or_default();
        self.write(path, &(before + content));
    }

    pub(crate) fn read(&self, path: &str) -> Option<String> {
        let state = self.state();
        let content = state.content(&self.cwd.join(path)).ok()?;
        Some(String::from_utf8(content.to_vec()).unwrap())
    }

    pub(crate) fn remove(&self, path: &str) {
        let path = normal(&self.cwd.join(path));
        assert!(self.state().nodes.remove(&path).is_some());
    }

    /// `git stash push`: put the committed files back and keep an entry.
    pub(crate) fn git_stash_push(&self) {
        self.commands.git_stash_push();
    }

    pub(crate) fn git_stash_drop(&self) {
        self.commands.git_stash_drop();
    }
}

type Script = Arc<dyn Fn(&Invocation<'_>) -> Reply + Send + Sync>;

#[derive(Debug)]
struct Repository {
    root: PathBuf,
    committed: BTreeMap<PathBuf, Vec<u8>>,
    /// Object IDs, newest first.
    stashes: Vec<String>,
    stash_count: usize,
}

/// Commands that answer from a script. Shell commands match on their exact
/// text and other programs on their name; anything else is a program that is
/// not installed. Git answers from a small model of one repository, unless a
/// script is given for it.
#[derive(Clone)]
pub(crate) struct ScriptedCommands {
    state: Arc<Mutex<State>>,
    scripts: Arc<Mutex<HashMap<String, Script>>>,
    repository: Arc<Mutex<Option<Repository>>>,
    signals: Arc<Mutex<Vec<CommandSignal>>>,
}

impl Debug for ScriptedCommands {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ScriptedCommands")
    }
}

impl ScriptedCommands {
    fn new(state: Arc<Mutex<State>>) -> Self {
        Self {
            state,
            scripts: Arc::default(),
            repository: Arc::default(),
            signals: Arc::default(),
        }
    }

    /// Every signal sent to a started command, oldest first.
    pub(crate) fn signals(&self) -> Vec<CommandSignal> {
        self.signals.lock().unwrap().clone()
    }

    /// The scripted answer to a request, or the error of a program that is
    /// not installed.
    fn reply(&self, request: &CommandRequest) -> io::Result<Reply> {
        let program = request.program.to_string_lossy().into_owned();
        let shell_text = (program == "/bin/sh").then(|| {
            let text = request.args.last().unwrap().to_str().unwrap();
            text.strip_prefix(PIPEFAIL_PREAMBLE)
                .unwrap_or(text)
                .to_owned()
        });
        let name = shell_text.as_ref().unwrap_or(&program);
        let script = self.scripts.lock().unwrap().get(name).cloned();
        let Some(script) = script else {
            if program == "git" {
                return Ok(self.git(request));
            }
            assert!(shell_text.is_none(), "unscripted shell command {name:?}");
            return Err(missing());
        };
        Ok(script(&Invocation {
            cwd: request.cwd.clone().unwrap_or_default(),
            request,
            commands: self,
        }))
    }

    /// Answer a shell command, or a program run directly, with `script`.
    pub(crate) fn on(
        &self,
        command: &str,
        script: impl Fn(&Invocation<'_>) -> Reply + Send + Sync + 'static,
    ) {
        self.scripts
            .lock()
            .unwrap()
            .insert(command.to_owned(), Arc::new(script));
    }

    /// Make `root` a Git repository whose one commit holds its files.
    pub(crate) fn git_init(&self, root: &Path) {
        let mut state = self.state.lock().unwrap();
        state.make_directories(&root.join(".git")).unwrap();
        *self.repository.lock().unwrap() = Some(Repository {
            root: root.to_owned(),
            committed: tracked(&state, root),
            stashes: Vec::new(),
            stash_count: 0,
        });
    }

    pub(crate) fn git_stash_push(&self) {
        let mut state = self.state.lock().unwrap();
        let mut repository = self.repository.lock().unwrap();
        let repository = repository.as_mut().expect("a Git repository");
        for (path, content) in &repository.committed {
            state.put(path, content.clone()).unwrap();
        }
        repository.stash_count += 1;
        let id = format!("{:040x}", repository.stash_count);
        repository.stashes.insert(0, id);
    }

    pub(crate) fn git_stash_drop(&self) {
        let mut repository = self.repository.lock().unwrap();
        let repository = repository.as_mut().expect("a Git repository");
        repository.stashes.remove(0);
    }

    pub(crate) fn git_stashes(&self) -> Vec<String> {
        let repository = self.repository.lock().unwrap();
        repository
            .as_ref()
            .expect("a Git repository")
            .stashes
            .clone()
    }

    fn git(&self, request: &CommandRequest) -> Reply {
        let repository = self.repository.lock().unwrap();
        let cwd = request.cwd.as_deref().expect("Git runs in a directory");
        let Some(repository) = repository
            .as_ref()
            .filter(|repository| cwd.starts_with(&repository.root))
        else {
            return Reply::exit(128)
                .stderr("fatal: not a git repository (or any of the parent directories): .git\n");
        };
        let args: Vec<_> = request
            .args
            .iter()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        let lines = |lines: Vec<String>| {
            Reply::exit(0).stdout(
                lines
                    .iter()
                    .map(|line| format!("{line}\n"))
                    .collect::<String>(),
            )
        };
        match args.as_slice() {
            ["rev-parse", "--absolute-git-dir"] => {
                lines(vec![repository.root.join(".git").display().to_string()])
            }
            ["rev-parse", "--show-prefix"] => {
                let prefix = cwd
                    .strip_prefix(&repository.root)
                    .unwrap()
                    .display()
                    .to_string();
                lines(vec![if prefix.is_empty() {
                    prefix
                } else {
                    prefix + "/"
                }])
            }
            ["stash", "list", ..] => lines(repository.stashes.clone()),
            ["status", "--porcelain=v1", "-z", ..] => {
                let now = tracked(&self.state.lock().unwrap(), &repository.root);
                let before = &repository.committed;
                let paths: std::collections::BTreeSet<_> =
                    before.keys().chain(now.keys()).collect();
                Reply::exit(0).stdout(
                    paths
                        .into_iter()
                        .filter_map(|path| {
                            let status = match (before.get(path), now.get(path)) {
                                (None, _) => "??",
                                (_, None) => " D",
                                (old, new) if old != new => " M",
                                _ => return None,
                            };
                            let path = path.strip_prefix(&repository.root).unwrap();
                            Some(format!("{status} {}\0", path.display()))
                        })
                        .collect::<String>(),
                )
            }
            other => panic!("unscripted git command {other:?}"),
        }
    }
}

/// The files Git would see under `root`.
fn tracked(state: &State, root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    state
        .nodes
        .iter()
        .filter(|(path, _)| path.starts_with(root) && !path.starts_with(root.join(".git")))
        .filter_map(|(path, node)| match node {
            Node::File { content, .. } => Some((path.clone(), content.clone())),
            Node::Directory => None,
        })
        .collect()
}

#[async_trait]
impl ProjectCommands for ScriptedCommands {
    async fn run(&self, request: CommandRequest) -> Result<Output, CommandFailure> {
        let reply = self.reply(&request).map_err(CommandFailure::Spawn)?;
        if reply.hangs {
            std::future::pending::<()>().await;
        }
        Ok(reply.output())
    }

    /// Fails as a system does when the working directory is missing.
    fn start(&self, request: CommandRequest) -> io::Result<RunningCommand> {
        if let Some(cwd) = &request.cwd {
            self.state.lock().unwrap().get(cwd)?;
        }
        let reply = self.reply(&request)?;
        let hangs = reply.hangs;
        let mut output = reply.output();
        let stdout = std::mem::take(&mut output.stdout);
        let killed = Arc::new(tokio::sync::Notify::new());
        let control = ScriptedControl {
            signals: Arc::clone(&self.signals),
            killed: Arc::clone(&killed),
        };
        Ok(RunningCommand {
            stdout: Box::new(io::Cursor::new(stdout)),
            finished: Box::pin(async move {
                if hangs {
                    killed.notified().await;
                    output.status = killed_status();
                }
                Ok(output)
            }),
            control: Box::new(control),
        })
    }

    fn shell(&self) -> PathBuf {
        PathBuf::from("/bin/sh")
    }
}
