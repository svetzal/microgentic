use crate::project_io::{AppendFile, ProjectFiles, RunIo};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[cfg(test)]
tokio::task_local! {
    static TRACE_TIMES: std::cell::RefCell<std::vec::IntoIter<DateTime<Utc>>>;
}

#[cfg(not(test))]
fn trace_now() -> DateTime<Utc> {
    Utc::now()
}

#[cfg(test)]
fn trace_now() -> DateTime<Utc> {
    // Tests without a time script still have a fixed clock.
    TRACE_TIMES
        .try_with(|times| {
            times
                .borrow_mut()
                .next()
                .expect("trace time script exhausted")
        })
        .unwrap_or(DateTime::UNIX_EPOCH)
}

/// Where trace lines go: the run's file, or memory for tests that do no I/O.
#[derive(Debug)]
enum Sink {
    File(Box<dyn AppendFile>),
    #[cfg(test)]
    Memory(Vec<u8>),
}

impl Write for Sink {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::File(file) => file.write(bytes),
            #[cfg(test)]
            Self::Memory(buffer) => buffer.write(bytes),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::File(file) => file.flush(),
            #[cfg(test)]
            Self::Memory(_) => Ok(()),
        }
    }
}

#[derive(Debug)]
pub struct TraceRecorder {
    path: PathBuf,
    sink: Mutex<Sink>,
    conversation: Option<Arc<crate::conversation::ConversationRun>>,
    /// Ask for natural replies instead of DONE/FAIL tokens. True for the TUI
    /// conversation and everyday `run`.
    natural_replies: bool,
    /// Context residency recording; everyday runs and the conversation only.
    residency: Option<crate::residency::Residency>,
}

impl TraceRecorder {
    pub fn create(dir: &Path) -> Result<Self> {
        Self::create_in(RunIo::current().files(), dir)
    }

    pub(crate) fn create_in(files: &dyn ProjectFiles, dir: &Path) -> Result<Self> {
        Self::create_for_conversation(files, dir, None, false)
    }

    pub(crate) fn create_for_conversation(
        files: &dyn ProjectFiles,
        dir: &Path,
        conversation: Option<Arc<crate::conversation::ConversationRun>>,
        natural_replies: bool,
    ) -> Result<Self> {
        files
            .create_dir_all(dir)
            .with_context(|| format!("creating trace directory {}", dir.display()))?;
        let (path, file) = create_unique_trace(files, dir, trace_now())?;
        Ok(Self {
            path,
            sink: Mutex::new(Sink::File(file)),
            conversation,
            natural_replies,
            residency: None,
        })
    }

    /// A recorder that keeps its events in memory, for tests that do no I/O.
    #[cfg(test)]
    pub(crate) fn in_memory() -> Self {
        Self {
            path: PathBuf::from("in-memory-trace.jsonl"),
            sink: Mutex::new(Sink::Memory(Vec::new())),
            conversation: None,
            natural_replies: false,
            residency: None,
        }
    }

    /// The JSON Lines text an in-memory recorder holds, as a trace file
    /// would contain it.
    #[cfg(test)]
    pub(crate) fn recorded_jsonl(&self) -> String {
        match &*self.sink.lock().expect("trace mutex poisoned") {
            Sink::Memory(buffer) => {
                String::from_utf8(buffer.clone()).expect("serde_json writes UTF-8")
            }
            Sink::File(_) => panic!("only an in-memory recorder can be read back"),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn event(&self, kind: &str, payload: impl Serialize) -> Result<()> {
        let payload = serde_json::to_value(payload)?;
        self.value_event(kind, payload)
    }

    pub fn value_event(&self, kind: &str, mut payload: Value) -> Result<()> {
        if kind == "llm.context_assembly.ledger"
            && let Some(conversation) = &self.conversation
        {
            conversation.label_ledger(&mut payload);
        }
        let credential_redacted =
            crate::recovery::redact_value(&mut payload, &crate::recovery::credentials());
        let record = TraceEvent {
            timestamp: trace_now(),
            kind,
            payload,
            credential_redacted: credential_redacted.then_some(true),
            exact: credential_redacted.then_some(false),
        };
        {
            let mut sink = self.sink.lock().expect("trace mutex poisoned");
            serde_json::to_writer(&mut *sink, &record)?;
            sink.write_all(b"\n")?;
            sink.flush()?;
        }
        if let Some(conversation) = &self.conversation {
            conversation.observe(kind, &record.payload);
        }
        // Today's compaction passes, seen as residency demotions.
        if let Some(residency) = &self.residency {
            for (kind, payload) in residency.observe(kind, &record.payload) {
                self.value_event(kind, payload)?;
            }
        }
        Ok(())
    }

    pub(crate) fn conversation_checkpoint(&self, messages: &[mojentic::llm::models::LlmMessage]) {
        if let Some(conversation) = &self.conversation {
            conversation.checkpoint(messages);
        }
    }

    /// Stream the model's thinking to an open conversation view. Traces keep
    /// their own bounded previews; this does not change them.
    pub(crate) fn stream_thinking(&self, text: &str) {
        if let Some(conversation) = &self.conversation {
            conversation
                .emit(crate::conversation::ConversationEvent::ThinkingDelta { text: text.into() });
        }
    }

    /// Report a requested tool call to an open conversation view.
    pub(crate) fn tool_requested(&self, call: &mojentic::llm::models::LlmToolCall) {
        if let Some(conversation) = &self.conversation {
            conversation.tool_requested(call);
        }
    }

    /// Report a finished tool call, with the start of its result, to an open
    /// conversation view.
    pub(crate) fn tool_finished(
        &self,
        call: &mojentic::llm::models::LlmToolCall,
        ok: bool,
        content: &str,
    ) {
        if let Some(conversation) = &self.conversation {
            conversation.tool_finished(call, ok, content);
        }
    }

    /// Record context residency in this trace.
    pub(crate) fn with_residency(mut self, residency: crate::residency::Residency) -> Self {
        self.residency = Some(residency);
        self
    }

    pub(crate) fn residency(&self) -> Option<&crate::residency::Residency> {
        self.residency.as_ref()
    }

    pub(crate) fn natural_replies(&self) -> bool {
        self.natural_replies
    }

    pub(crate) fn reply_started(&self) {
        if let Some(conversation) = &self.conversation {
            conversation.emit(crate::conversation::ConversationEvent::ReplyStarted);
        }
    }

    pub(crate) fn stream_content(&self, text: &str) {
        if let Some(conversation) = &self.conversation {
            conversation
                .emit(crate::conversation::ConversationEvent::Content { text: text.into() });
        } else {
            eprint!("{text}");
            if let Some(last) = text.chars().last() {
                STDERR_MID_LINE.store(last != '\n', Ordering::Relaxed);
            }
        }
    }
}

/// How many numbered alternatives to try when runs start at the same instant.
const MAX_TRACE_NAME_ATTEMPTS: usize = 1000;

/// The trace file name for a run that started at `started`. The timestamp
/// has nanosecond precision so names sort in start order, which transcripts
/// rely on. `attempt` 0 is the plain name; later attempts add `_01`, `_02`,
/// and so on, which sort after the plain name and in order.
fn trace_file_name(started: DateTime<Utc>, attempt: usize) -> String {
    let stamp = started.format("%Y%m%dT%H%M%S%.9fZ");
    match attempt {
        0 => format!("run-{stamp}.jsonl"),
        n => format!("run-{stamp}_{n:02}.jsonl"),
    }
}

/// Create a new trace file in `dir` without overwriting one that exists.
/// Each name is claimed with an exclusive create, so runs that start at the
/// same instant, in this process or another, each get their own file and
/// never wait.
fn create_unique_trace(
    files: &dyn ProjectFiles,
    dir: &Path,
    started: DateTime<Utc>,
) -> Result<(PathBuf, Box<dyn AppendFile>)> {
    for attempt in 0..MAX_TRACE_NAME_ATTEMPTS {
        let path = dir.join(trace_file_name(started, attempt));
        match files.create_new(&path) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("creating trace file {}", path.display()));
            }
        }
    }
    anyhow::bail!(
        "creating a trace file in {}: {MAX_TRACE_NAME_ATTEMPTS} names for {} already exist",
        dir.display(),
        started.format("%Y%m%dT%H%M%S%.9fZ")
    )
}

/// Whether streamed model text has left standard error in the middle of a
/// line. Standard error is one process-wide stream, so this is too.
static STDERR_MID_LINE: AtomicBool = AtomicBool::new(false);

/// End a streamed line left open on standard error, so a message that
/// follows starts on its own line.
pub(crate) fn end_open_stderr_line() {
    if STDERR_MID_LINE.swap(false, Ordering::Relaxed) {
        eprintln!();
    }
}

#[derive(Debug, Serialize)]
struct TraceEvent<'a> {
    timestamp: DateTime<Utc>,
    kind: &'a str,
    payload: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    credential_redacted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exact: Option<bool>,
}

pub fn error_payload(error: &anyhow::Error) -> Value {
    json!({ "error": error.to_string() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_io::{
        DiskFiles,
        memory::{MemoryProject, RUN_IO},
    };
    use chrono::TimeZone;
    use std::cell::RefCell;
    use std::collections::BTreeSet;

    fn instant() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, 17, 9, 30, 5).unwrap()
            + chrono::Duration::nanoseconds(123_456_789)
    }

    fn with_trace_times<T>(
        project: &MemoryProject,
        times: Vec<DateTime<Utc>>,
        run: impl FnOnce() -> T,
    ) -> T {
        RUN_IO.sync_scope(project.run_io(), || {
            TRACE_TIMES.sync_scope(RefCell::new(times.into_iter()), run)
        })
    }

    #[test]
    fn public_recorder_writes_scripted_timestamps_and_events_in_order() {
        let project = MemoryProject::new();
        let dir = project.path().join("traces");
        let times = vec![
            instant(),
            instant() + chrono::Duration::nanoseconds(1),
            instant() + chrono::Duration::nanoseconds(2),
        ];
        let path = with_trace_times(&project, times, || {
            let recorder = TraceRecorder::create(&dir).unwrap();
            recorder.event("run.started", json!({"turn": 1})).unwrap();
            recorder
                .value_event("run.finished", json!({"turn": 2}))
                .unwrap();
            recorder.path().to_path_buf()
        });
        assert_eq!(path, dir.join("run-20261017T093005.123456789Z.jsonl"));
        let events: Vec<Value> = project
            .read_to_string(&path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            events,
            [
                json!({"timestamp": "2026-10-17T09:30:05.123456790Z", "kind": "run.started", "payload": {"turn": 1}}),
                json!({"timestamp": "2026-10-17T09:30:05.123456791Z", "kind": "run.finished", "payload": {"turn": 2}}),
            ]
        );
    }

    #[test]
    fn an_in_memory_recorder_reads_back_its_events_in_order() {
        let recorder = TraceRecorder::in_memory();
        recorder.event("run.started", json!({"turn": 1})).unwrap();
        recorder.event("run.finished", json!({"turn": 2})).unwrap();
        let events: Vec<(Value, Value)> = recorder
            .recorded_jsonl()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .map(|event| (event["kind"].clone(), event["payload"].clone()))
            .collect();
        assert_eq!(
            events,
            [
                (json!("run.started"), json!({"turn": 1})),
                (json!("run.finished"), json!({"turn": 2})),
            ]
        );
    }

    #[test]
    fn public_recorders_number_collisions_and_preserve_the_existing_trace() {
        let project = MemoryProject::new();
        let dir = project.path();
        let taken = dir.join("run-20261017T093005.123456789Z.jsonl");
        let prior = b"{\"prior\":true}\r\n";
        project.write(&taken, prior).unwrap();

        let created: Vec<PathBuf> = with_trace_times(&project, vec![instant(); 12], || {
            let first = TraceRecorder::create(dir).unwrap();
            first.event("run.started", json!({})).unwrap();
            std::iter::once(first.path().to_path_buf())
                .chain((0..10).map(|_| TraceRecorder::create(dir).unwrap().path().to_path_buf()))
                .collect()
        });

        assert_eq!(
            created[0],
            dir.join("run-20261017T093005.123456789Z_01.jsonl")
        );
        assert_eq!(
            created[1],
            dir.join("run-20261017T093005.123456789Z_02.jsonl")
        );
        assert_eq!(
            created[10],
            dir.join("run-20261017T093005.123456789Z_11.jsonl")
        );
        assert_eq!(project.read(&taken).unwrap(), prior);
        // A sorted directory listing reflects creation order and contains each file once.
        let expected: Vec<_> = std::iter::once(taken).chain(created).collect();
        assert_eq!(project.read_dir(dir).unwrap(), expected);
    }

    /// Recorders created back to back, and from many threads at once, in
    /// one directory all succeed with their own files.
    #[test]
    #[ignore = "integration: exclusive file creation"]
    fn rapid_and_concurrent_recorders_share_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let sequential: Vec<PathBuf> = (0..20)
            .map(|_| {
                TraceRecorder::create_in(&DiskFiles, dir.path())
                    .unwrap()
                    .path()
                    .to_path_buf()
            })
            .collect();
        let concurrent: Vec<PathBuf> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..16)
                .map(|_| {
                    scope.spawn(|| {
                        let recorder = TraceRecorder::create_in(&DiskFiles, dir.path()).unwrap();
                        recorder.event("run.started", json!({})).unwrap();
                        recorder.path().to_path_buf()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect()
        });
        let all: BTreeSet<PathBuf> = sequential.iter().chain(&concurrent).cloned().collect();
        assert_eq!(all.len(), 36);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 36);
        for path in &concurrent {
            let text = std::fs::read_to_string(path).unwrap();
            assert_eq!(text.lines().count(), 1, "{}: {text}", path.display());
        }
    }
}
