//! Gateways to the files and processes a run touches.
//!
//! Everything that decides takes these traits, so the suite that runs on
//! every build drives it against [`memory`], which does no I/O. The real
//! implementations only forward to the standard library and Tokio.
use crate::model_gateways::{ModelGateways, ProviderGateways};
use crate::openai_compatible::Dialect;
use crate::provenance::HarnessSourceState;
use crate::signals::StopRequest;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use std::ffi::{OsStr, OsString};
use std::fmt::Debug;
use std::fs::TryLockError;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Arc;
use std::time::SystemTime;
use tokio::io::AsyncRead;
use tokio::task::JoinHandle;

#[cfg(test)]
pub(crate) mod memory;

/// What a path names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileKind {
    File,
    Directory,
    Symlink,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileInfo {
    pub(crate) kind: FileKind,
    pub(crate) len: u64,
    pub(crate) modified: Option<SystemTime>,
}

impl FileInfo {
    pub(crate) fn is_file(&self) -> bool {
        self.kind == FileKind::File
    }

    pub(crate) fn is_dir(&self) -> bool {
        self.kind == FileKind::Directory
    }
}

/// One child of a directory. `info` describes the entry itself: a symbolic
/// link is reported as a link, not as its target.
#[derive(Debug)]
pub(crate) struct DirectoryEntry {
    pub(crate) path: PathBuf,
    pub(crate) info: io::Result<FileInfo>,
}

/// A file being appended to.
pub(crate) trait AppendFile: Write + Debug + Send {}
impl<T: Write + Debug + Send> AppendFile for T {}

/// An exclusive lock, released when dropped.
pub(crate) trait Lock: Debug + Send + Sync {}
pub(crate) type HeldLock = Box<dyn Lock>;

pub(crate) trait ProjectFiles: Debug + Send + Sync {
    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf>;
    /// Follows symbolic links.
    fn metadata(&self, path: &Path) -> io::Result<FileInfo>;
    fn read(&self, path: &Path) -> io::Result<Vec<u8>>;
    /// At most the first `limit` bytes.
    fn read_up_to(&self, path: &Path, limit: u64) -> io::Result<Vec<u8>>;
    fn write(&self, path: &Path, content: &[u8]) -> io::Result<()>;
    /// Replace a file whole and durably; readers see the old content or the
    /// new, never part of either.
    fn replace(&self, path: &Path, content: &[u8]) -> io::Result<()>;
    /// Add to the end of a file, creating it when it is missing.
    fn append(&self, path: &Path, content: &[u8]) -> io::Result<()>;
    /// Create a file that must not exist yet, for appending.
    fn create_new(&self, path: &Path) -> io::Result<Box<dyn AppendFile>>;
    /// Create a directory in `parent` with a name nothing else has.
    fn create_unique_dir(&self, parent: &Path, prefix: &str) -> io::Result<PathBuf>;
    /// Create a file in `parent` with a name nothing else has.
    fn create_unique_file(
        &self,
        parent: &Path,
        prefix: &str,
        suffix: &str,
        content: &[u8],
    ) -> io::Result<PathBuf>;
    fn list(&self, directory: &Path) -> io::Result<Vec<io::Result<DirectoryEntry>>>;
    /// Everything visible below `root`: not hidden and not ignored by Git
    /// rules. Symbolic links are reported, not followed.
    fn walk_visible(&self, root: &Path, max_depth: usize) -> Vec<(PathBuf, FileKind)>;
    /// `root` and everything below it, hidden entries included. Git ignore
    /// rules apply only inside a repository. Symbolic links are reported, not
    /// followed, and an entry that cannot be read is an error in its place.
    fn walk_unignored(&self, root: &Path) -> Vec<io::Result<(PathBuf, FileKind)>>;
    fn create_dir_all(&self, path: &Path) -> io::Result<()>;
    fn remove_file(&self, path: &Path) -> io::Result<()>;
    /// Take the exclusive lock on a file, creating it when it is missing. The
    /// outer error is a file that cannot be opened.
    fn try_lock(&self, path: &Path) -> io::Result<Result<HeldLock, TryLockError>>;
    /// Whether another owner holds the lock on an existing lock file.
    fn lock_is_held(&self, path: &Path) -> bool;

    fn exists(&self, path: &Path) -> bool {
        self.metadata(path).is_ok()
    }

    fn is_file(&self, path: &Path) -> bool {
        self.metadata(path).is_ok_and(|info| info.is_file())
    }

    fn is_dir(&self, path: &Path) -> bool {
        self.metadata(path).is_ok_and(|info| info.is_dir())
    }

    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        utf8(self.read(path)?)
    }
}

pub(crate) fn utf8(bytes: Vec<u8>) -> io::Result<String> {
    // The standard library's own error, so messages stay the same.
    let mut text = String::new();
    bytes.as_slice().read_to_string(&mut text)?;
    Ok(text)
}

/// Run a file operation off the async runtime, as `tokio::fs` does.
async fn off_runtime<T: Send + 'static>(
    operation: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(operation)
        .await
        .unwrap_or_else(|_| Err(io::Error::other("background task failed")))
}

/// The files and commands of one project.
#[derive(Debug, Clone)]
pub(crate) struct ProjectIo {
    pub(crate) files: Arc<dyn ProjectFiles>,
    pub(crate) commands: Arc<dyn ProjectCommands>,
}

impl ProjectIo {
    pub(crate) fn real() -> Self {
        Self {
            files: Arc::new(DiskFiles),
            commands: Arc::new(SystemCommands),
        }
    }

    pub(crate) async fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        let (files, path) = (Arc::clone(&self.files), path.to_owned());
        off_runtime(move || files.read(&path)).await
    }

    pub(crate) async fn read_to_string(&self, path: &Path) -> io::Result<String> {
        utf8(self.read(path).await?)
    }

    pub(crate) async fn write(&self, path: &Path, content: impl AsRef<[u8]>) -> io::Result<()> {
        let (files, path) = (Arc::clone(&self.files), path.to_owned());
        let content = content.as_ref().to_vec();
        off_runtime(move || files.write(&path, &content)).await
    }

    pub(crate) async fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        let (files, path) = (Arc::clone(&self.files), path.to_owned());
        off_runtime(move || files.create_dir_all(&path)).await
    }

    pub(crate) async fn remove_file(&self, path: &Path) -> io::Result<()> {
        let (files, path) = (Arc::clone(&self.files), path.to_owned());
        off_runtime(move || files.remove_file(&path)).await
    }
}

#[derive(Debug)]
pub(crate) struct DiskFiles;

#[derive(Debug)]
struct DiskLock(std::fs::File);
impl Lock for DiskLock {}
impl Drop for DiskLock {
    fn drop(&mut self) {
        // An unrelated concurrent fork can briefly inherit this descriptor
        // before exec. Explicit unlock avoids leaving its copy holding a lock.
        let _ = self.0.unlock();
    }
}

fn file_info(metadata: &std::fs::Metadata) -> FileInfo {
    let kind = metadata.file_type();
    FileInfo {
        kind: file_kind(kind),
        len: metadata.len(),
        modified: metadata.modified().ok(),
    }
}

fn file_kind(kind: std::fs::FileType) -> FileKind {
    if kind.is_dir() {
        FileKind::Directory
    } else if kind.is_file() {
        FileKind::File
    } else if kind.is_symlink() {
        FileKind::Symlink
    } else {
        FileKind::Other
    }
}

impl ProjectFiles for DiskFiles {
    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        path.canonicalize()
    }

    fn metadata(&self, path: &Path) -> io::Result<FileInfo> {
        std::fs::metadata(path).map(|metadata| file_info(&metadata))
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        std::fs::read(path)
    }

    fn read_up_to(&self, path: &Path, limit: u64) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take(limit)
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    fn write(&self, path: &Path, content: &[u8]) -> io::Result<()> {
        std::fs::write(path, content)
    }

    fn replace(&self, path: &Path, content: &[u8]) -> io::Result<()> {
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        file.write_all(content)?;
        file.as_file().sync_all()?;
        file.persist(path).map_err(|error| error.error)?;
        Ok(())
    }

    fn append(&self, path: &Path, content: &[u8]) -> io::Result<()> {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?
            .write_all(content)
    }

    fn create_new(&self, path: &Path) -> io::Result<Box<dyn AppendFile>> {
        let file = std::fs::OpenOptions::new()
            .create_new(true)
            .append(true)
            .open(path)?;
        Ok(Box::new(file))
    }

    fn create_unique_dir(&self, parent: &Path, prefix: &str) -> io::Result<PathBuf> {
        Ok(tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in(parent)?
            .keep())
    }

    fn create_unique_file(
        &self,
        parent: &Path,
        prefix: &str,
        suffix: &str,
        content: &[u8],
    ) -> io::Result<PathBuf> {
        let mut file = tempfile::Builder::new()
            .prefix(prefix)
            .suffix(suffix)
            .tempfile_in(parent)?;
        file.write_all(content)?;
        Ok(file.keep().map_err(|error| error.error)?.1)
    }

    fn list(&self, directory: &Path) -> io::Result<Vec<io::Result<DirectoryEntry>>> {
        let entries = std::fs::read_dir(directory)?;
        Ok(entries
            .map(|entry| {
                entry.map(|entry| DirectoryEntry {
                    path: entry.path(),
                    info: entry.metadata().map(|metadata| file_info(&metadata)),
                })
            })
            .collect())
    }

    fn walk_visible(&self, root: &Path, max_depth: usize) -> Vec<(PathBuf, FileKind)> {
        ignore::WalkBuilder::new(root)
            .hidden(true)
            .follow_links(false)
            .max_depth(Some(max_depth))
            .require_git(false)
            .build()
            .flatten()
            .filter_map(|entry| {
                let kind = file_kind(entry.file_type()?);
                Some((entry.into_path(), kind))
            })
            .collect()
    }

    fn walk_unignored(&self, root: &Path) -> Vec<io::Result<(PathBuf, FileKind)>> {
        ignore::WalkBuilder::new(root)
            .hidden(false)
            .build()
            .map(|entry| {
                let entry = entry.map_err(io::Error::other)?;
                let kind = entry.file_type().map_or(FileKind::Other, file_kind);
                Ok((entry.into_path(), kind))
            })
            .collect()
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        std::fs::create_dir_all(path)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        std::fs::remove_file(path)
    }

    fn try_lock(&self, path: &Path) -> io::Result<Result<HeldLock, TryLockError>> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        Ok(match file.try_lock() {
            Ok(()) => Ok(Box::new(DiskLock(file))),
            Err(error) => Err(error),
        })
    }

    fn lock_is_held(&self, path: &Path) -> bool {
        let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
        else {
            return false;
        };
        if file.try_lock().is_err() {
            return true;
        }
        let _ = file.unlock();
        false
    }
}

/// What a shell command is prefixed with, so a failure anywhere in a pipeline
/// is the command's failure where the shell supports it.
pub(crate) const PIPEFAIL_PREAMBLE: &str = "(set -o pipefail) 2>/dev/null && set -o pipefail; ";

/// One program to run, with its output captured.
#[derive(Debug, Clone, Default)]
pub(crate) struct CommandRequest {
    pub(crate) program: OsString,
    pub(crate) args: Vec<OsString>,
    /// The harness's own working directory when `None`.
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) env: Vec<(&'static str, &'static str)>,
    /// Written whole, then closed. The harness's own input when `None`.
    pub(crate) stdin: Option<Vec<u8>>,
    /// Give the command its own process group, ended with it when the caller
    /// stops waiting.
    pub(crate) process_group: bool,
    /// Fail, and end the command, once it prints more than this many bytes.
    /// Its error output is then discarded.
    pub(crate) stdout_limit: Option<u64>,
}

impl CommandRequest {
    pub(crate) fn new(program: impl Into<OsString>, args: &[&str]) -> Self {
        Self {
            program: program.into(),
            args: args.iter().map(OsString::from).collect(),
            ..Self::default()
        }
    }

    pub(crate) fn in_directory(mut self, cwd: &Path) -> Self {
        self.cwd = Some(cwd.to_owned());
        self
    }
}

/// The stage at which running a command failed. A command that ran and
/// reported failure is an [`Output`], not one of these.
#[derive(Debug)]
pub(crate) enum CommandFailure {
    Spawn(io::Error),
    Input(io::Error),
    Wait(io::Error),
}

impl CommandFailure {
    pub(crate) fn into_io(self) -> io::Error {
        match self {
            Self::Spawn(error) | Self::Input(error) | Self::Wait(error) => error,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommandSignal {
    Interrupt,
    Kill,
}

/// Signals a started command. Does nothing where the platform has no signals.
pub(crate) trait CommandControl: Debug + Send + Sync {
    /// Ask the command itself to stop. Its children are not signalled.
    fn interrupt(&self);
    /// End the command, with its whole process group when it has its own.
    fn kill(&self);
}

/// A command that started and may still be running.
pub(crate) struct RunningCommand {
    pub(crate) stdout: Box<dyn AsyncRead + Send + Unpin>,
    /// The exit status and error output. Its `stdout` is empty: that goes to
    /// the reader above, which must be read for the command to finish.
    pub(crate) finished: BoxFuture<'static, io::Result<Output>>,
    pub(crate) control: Box<dyn CommandControl>,
}

#[async_trait]
pub(crate) trait ProjectCommands: Debug + Send + Sync {
    /// Run a command to completion. Dropping the future kills the command.
    async fn run(&self, request: CommandRequest) -> Result<Output, CommandFailure>;
    /// Start a command and return while it runs, with no input to read; the
    /// request's `stdin` and `stdout_limit` do not apply. Dropping `finished`
    /// kills a command with its own process group and leaves any other alone.
    fn start(&self, request: CommandRequest) -> io::Result<RunningCommand>;
    /// The shell that runs model-written and declared commands.
    fn shell(&self) -> PathBuf;
}

#[derive(Debug)]
pub(crate) struct SystemCommands;

fn system_command(request: &CommandRequest) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(&request.program);
    command
        .args(&request.args)
        .envs(request.env.iter().copied());
    if let Some(cwd) = &request.cwd {
        command.current_dir(cwd);
    }
    #[cfg(unix)]
    if request.process_group {
        command.process_group(0);
    }
    command
}

#[async_trait]
impl ProjectCommands for SystemCommands {
    async fn run(&self, request: CommandRequest) -> Result<Output, CommandFailure> {
        use std::process::Stdio;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut command = system_command(&request);
        command
            .stdout(Stdio::piped())
            .stderr(match request.stdout_limit {
                Some(_) => Stdio::null(),
                None => Stdio::piped(),
            })
            .kill_on_drop(true);
        if request.stdin.is_some() {
            command.stdin(Stdio::piped());
        }
        let mut child = command.spawn().map_err(CommandFailure::Spawn)?;
        // Declared before the wait below takes the child, so that dropping
        // this future kills the child first and then the rest of its group.
        let mut group = ProcessGroup(child.id().filter(|_| request.process_group));
        if let (Some(input), Some(mut stdin)) = (&request.stdin, child.stdin.take()) {
            stdin
                .write_all(input)
                .await
                .map_err(CommandFailure::Input)?;
        }
        let mut limited = None;
        if let Some(limit) = request.stdout_limit
            && let Some(stdout) = child.stdout.take()
        {
            let mut bytes = Vec::new();
            stdout
                .take(limit + 1)
                .read_to_end(&mut bytes)
                .await
                .map_err(CommandFailure::Wait)?;
            if bytes.len() as u64 > limit {
                return Err(CommandFailure::Wait(io::Error::other("too much output")));
            }
            limited = Some(bytes);
        }
        let output = child.wait_with_output().await.map_err(CommandFailure::Wait);
        group.0 = None;
        output.map(|output| Output {
            stdout: limited.unwrap_or(output.stdout),
            ..output
        })
    }

    fn start(&self, request: CommandRequest) -> io::Result<RunningCommand> {
        use std::process::Stdio;
        let mut child = system_command(&request)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(request.process_group)
            .spawn()?;
        let stdout = child.stdout.take().expect("stdout is piped above");
        let control = SystemControl {
            pid: child.id(),
            process_group: request.process_group,
        };
        Ok(RunningCommand {
            stdout: Box::new(stdout),
            finished: Box::pin(child.wait_with_output()),
            control: Box::new(control),
        })
    }

    fn shell(&self) -> PathBuf {
        select_shell_path(
            std::env::var_os("SHELL").as_deref(),
            &[Path::new("/bin/bash"), Path::new("/bin/sh")],
            Path::is_file,
        )
    }
}

/// The configured shell when it is a file, else the first fallback that is.
fn select_shell_path(
    configured: Option<&OsStr>,
    fallbacks: &[&Path],
    is_file: impl Fn(&Path) -> bool,
) -> PathBuf {
    configured
        .map(Path::new)
        .into_iter()
        .chain(fallbacks.iter().copied())
        .find(|path| is_file(path))
        .map_or_else(|| PathBuf::from("/bin/sh"), Path::to_path_buf)
}

/// Kills a command's process group when dropped, unless the command already
/// finished.
struct ProcessGroup(Option<u32>);

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        signal_child(self.0, true, CommandSignal::Kill);
    }
}

#[derive(Debug)]
struct SystemControl {
    pid: Option<u32>,
    process_group: bool,
}

impl CommandControl for SystemControl {
    fn interrupt(&self) {
        signal_child(self.pid, false, CommandSignal::Interrupt);
    }

    fn kill(&self) {
        signal_child(self.pid, self.process_group, CommandSignal::Kill);
    }
}

/// Signal a child this process started: the child alone, or the process group
/// it was started to lead.
#[cfg_attr(not(unix), allow(unused_variables))]
fn signal_child(pid: Option<u32>, whole_group: bool, signal: CommandSignal) {
    #[cfg(unix)]
    if let Some(pid) = pid.and_then(|pid| i32::try_from(pid).ok()) {
        let signal = match signal {
            CommandSignal::Interrupt => libc::SIGINT,
            CommandSignal::Kill => libc::SIGKILL,
        };
        // SAFETY: kill(2) takes two integers and touches no memory here. `pid`
        // came from a child this process spawned, so it is positive. A
        // negative target signals only the group with that id, which callers
        // ask for only when the child was started as that group's leader.
        unsafe {
            libc::kill(if whole_group { -pid } else { pid }, signal);
        }
    }
}

/// The time of day. Durations come from Tokio's clock, which tests pause.
pub(crate) trait Clock: Debug + Send + Sync {
    fn utc_now(&self) -> DateTime<Utc>;
}

#[derive(Debug)]
pub(crate) struct SystemClock;

impl Clock for SystemClock {
    fn utc_now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// Everything outside the process that one agent run reads or changes.
#[derive(Debug, Clone)]
pub(crate) struct RunIo {
    pub(crate) project: ProjectIo,
    pub(crate) harness_source_state: fn() -> HarnessSourceState,
    /// Look up one environment variable.
    pub(crate) variable: fn(&str) -> Option<OsString>,
    pub(crate) working_dir: fn() -> io::Result<PathBuf>,
    /// This program's own executable, which conversation workers run.
    pub(crate) executable: fn() -> io::Result<PathBuf>,
    /// Change the working directory.
    pub(crate) enter_dir: fn(&Path) -> io::Result<()>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) models: Arc<dyn ModelGateways>,
    /// Watch for a request from the operating system to stop, and pass on the
    /// signal's number. Abort the returned task once the work has ended.
    pub(crate) watch_termination: fn(StopRequest) -> anyhow::Result<JoinHandle<()>>,
}

impl RunIo {
    pub(crate) fn real() -> Self {
        let variable = |name: &str| std::env::var_os(name);
        Self {
            project: ProjectIo::real(),
            harness_source_state: crate::provenance::capture,
            variable,
            working_dir: std::env::current_dir,
            executable: std::env::current_exe,
            enter_dir: |path| std::env::set_current_dir(path),
            clock: Arc::new(SystemClock),
            models: Arc::new(ProviderGateways { variable }),
            watch_termination: crate::signals::end_run_on_termination,
        }
    }

    /// The provider keys this process was given, which no trace, capture or
    /// saved text may contain.
    pub(crate) fn credentials(&self) -> Vec<String> {
        [
            "OMLX_API_KEY",
            "OPENAI_API_KEY",
            "OLLAMA_API_KEY",
            Dialect::Vllm.key_variable(),
            Dialect::Lmstudio.key_variable(),
        ]
        .into_iter()
        .filter_map(|key| (self.variable)(key)?.into_string().ok())
        .filter(|secret| !secret.is_empty())
        .collect()
    }

    pub(crate) fn files(&self) -> &dyn ProjectFiles {
        self.project.files.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_selection_prefers_the_configured_shell_then_the_first_fallback() {
        let fallbacks = [Path::new("/bin/bash"), Path::new("/bin/sh")];
        let select = |configured: Option<&str>, present: &[&str]| {
            select_shell_path(configured.map(OsStr::new), &fallbacks, |path| {
                present.iter().any(|name| Path::new(name) == path)
            })
        };
        let all = ["/opt/zsh", "/bin/bash", "/bin/sh"];
        assert_eq!(select(Some("/opt/zsh"), &all), Path::new("/opt/zsh"));
        assert_eq!(select(Some("/missing"), &all), Path::new("/bin/bash"));
        assert_eq!(select(None, &["/bin/sh"]), Path::new("/bin/sh"));
        assert_eq!(select(None, &[]), Path::new("/bin/sh"));
    }

    #[test]
    fn credentials_are_the_nonempty_provider_keys_of_the_given_environment() {
        let io = RunIo {
            variable: |name| match name {
                "OMLX_API_KEY" => Some("omlx-key".into()),
                "OPENAI_API_KEY" => Some("".into()),
                "VLLM_API_KEY" => Some("vllm-key".into()),
                "UNRELATED_API_KEY" => Some("unrelated".into()),
                _ => None,
            },
            ..memory::MemoryProject::new().run_io()
        };
        assert_eq!(io.credentials(), ["omlx-key", "vllm-key"]);
    }
}
