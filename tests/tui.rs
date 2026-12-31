//! Integration suite: the conversation on a real pseudo-terminal, with its
//! real worker processes, session files and signals. It needs a terminal and
//! starts processes, so it runs every night and before each release, never in
//! the build gates. To run just this suite:
//!
//! `cargo test --all-features --test tui -- --ignored`
//!
//! Each test here needs the terminal or a process. What the screen shows, how
//! keys and commands act and how replies are presented is proved in process by
//! `tui::journeys` and the other `src/tui` unit tests.
#![cfg(all(
    unix,
    feature = "termination-test-provider",
    microgentic_termination_test_build
))]

#[path = "tui_support/mod.rs"]
mod support;

use support::*;

/// The resting screen with no provider configured and animation off.
fn open_idle() -> (Workspace, ScriptedGateway, Tui) {
    let workspace = Workspace::new();
    let provider = ScriptedGateway::start(Wire::Omlx, |_| Reply::Status(500));
    let mut launch = Launch::new(microgentic())
        .arg("--config")
        .arg(&workspace.config)
        .cwd(&workspace.project)
        .size(24, 90)
        .env("MICROGENTIC_NO_ANIMATION", "1");
    for (key, value) in provider.env() {
        launch = launch.env(key, value);
    }
    let tui = launch.spawn();
    (workspace, provider, tui)
}

#[test]
#[ignore = "integration: needs a pseudo-terminal and starts the microgentic executable"]
fn tui_opens_without_a_provider_and_restores_the_terminal() {
    let (_workspace, provider, mut tui) = open_idle();
    tui.wait_text("Enter send");
    tui.assert_raw_mode_active();
    // A resize and Unicode input reach the running loop without submitting work.
    tui.resize(5, 20);
    tui.paste("世界");
    let resized = tui.wait_text("世界");
    assert_eq!(resized.rows().len(), 5);
    assert!(provider.requests().is_empty());
    assert!(provider.metadata().is_empty());
    tui.quit();
}

// ---------------------------------------------------------------- sessions

/// A TUI session against a scripted gateway in a fresh workspace.
struct Session {
    workspace: Workspace,
    provider: ScriptedGateway,
    tui: Tui,
}

/// Open the TUI on `binary` with saved preferences for `wire`.
fn open_session(
    binary: &str,
    workspace: Workspace,
    provider: ScriptedGateway,
    rows: u16,
    cols: u16,
) -> Session {
    workspace.configure(provider.wire().name(), "test-model", Some("low"));
    let tui = launch_tui(binary, &workspace, &provider, rows, cols);
    Session {
        workspace,
        provider,
        tui,
    }
}

fn launch_tui(
    binary: &str,
    workspace: &Workspace,
    provider: &ScriptedGateway,
    rows: u16,
    cols: u16,
) -> Tui {
    launch_tui_with(binary, workspace, provider, rows, cols, &[])
}

/// `launch_tui` with extra top-level arguments.
fn launch_tui_with(
    binary: &str,
    workspace: &Workspace,
    provider: &ScriptedGateway,
    rows: u16,
    cols: u16,
    args: &[&str],
) -> Tui {
    let mut launch = Launch::new(binary).arg("--config").arg(&workspace.config);
    for arg in args {
        launch = launch.arg(arg);
    }
    let mut launch = launch
        .cwd(&workspace.project)
        .size(rows, cols)
        .env("XDG_STATE_HOME", &workspace.state)
        .env("MICROGENTIC_NO_ANIMATION", "1")
        // Fixtures build inside their own project, not a shared Cargo target.
        .env_remove("CARGO_TARGET_DIR");
    for (key, value) in provider.env() {
        launch = launch.env(key, value);
    }
    let tui = launch.spawn();
    tui.wait_text("Enter send");
    tui
}

const READY: &str = "● Ready for your next message";

impl Session {
    /// Send a message and wait until `answer` shows and the run has settled.
    fn exchange(&mut self, prompt: &str, answer: &str) -> Snapshot {
        self.tui.submit(prompt);
        self.tui
            .wait_for(&format!("{answer:?} and the ready status"), |screen| {
                screen.contains(answer) && screen.contains(READY)
            })
    }

    fn session_state(&self) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(self.workspace.session_file()).unwrap())
            .unwrap()
    }
}

/// The rendered rows after the last row containing `marker`.
fn after_last(screen: &Snapshot, marker: &str) -> String {
    let rows = screen.rows();
    let start = rows
        .iter()
        .rposition(|row| row.contains(marker))
        .expect("marker on screen");
    rows[start..].join("\n")
}

// ---------------------------------------------------------------- dialogue

/// No engineering task is assumed; requested work and checks stay available.
fn dialogue(wire: Wire) {
    let workspace = Workspace::new();
    workspace.write(
        "Cargo.toml",
        "[package]\nname=\"dialogue_fixture\"\nversion=\"0.1.0\"\nedition=\"2021\"\n",
    );
    workspace.write(".gitignore", "target/\n");
    std::fs::create_dir_all(workspace.project.join("src")).unwrap();
    let provider = ScriptedGateway::start(wire, |request| {
        Reply::Stream(match request.number {
            1 => vec![content("Hello! What would you like to talk about?")],
            2 => vec![content("")],
            3 => vec![content("I am ready to chat.")],
            4 => vec![content(
                "That is an example we can discuss without running it.",
            )],
            5 => vec![
                content("I will add the function you requested."),
                tool(
                    "write_file",
                    serde_json::json!({"path": "src/lib.rs", "content": "pub fn answer() -> u8 { 42 }\n"}),
                ),
            ],
            6 => vec![
                content("I will check the source change."),
                tool(
                    "shell_command",
                    serde_json::json!({"command": "cargo check --offline", "timeout_secs": 30}),
                ),
            ],
            7 => vec![content(
                "Added answer() returning 42 and cargo check passed.",
            )],
            _ => vec![content("You are welcome!")],
        })
    });
    let mut session = open_session(microgentic(), workspace, provider, 36, 200);
    // The fixture builds inside its own project, not a shared Cargo target.
    assert_eq!(
        session.provider.request_count(),
        0,
        "opening a TUI assumed a task"
    );

    let greeting = session.exchange("Hello!", "Hello! What would you like to talk about?");
    assert!(
        !after_last(&greeting, "You: Hello!").contains("Evidence:"),
        "ordinary chat received a work footer"
    );
    let requests = session.provider.requests();
    assert_eq!(requests.len(), 1, "a natural reply was forced to continue");
    assert_eq!(
        requests[0]["messages"].as_array().unwrap().last().unwrap()["content"],
        "Hello!"
    );
    assert!(system_message(&requests[0]).contains("No engineering task is assumed"));
    assert!(
        !requests[0]["messages"]
            .to_string()
            .contains("Complete this task inside the project workspace")
    );
    assert!(session.session_state()["last_error"].is_null());

    let ready = session.exchange("Are you ready to chat?", "I am ready to chat.");
    assert!(
        !after_last(&ready, "You: Are you ready").contains("Evidence:"),
        "empty-reply recovery received a work footer"
    );
    let requests = session.provider.requests();
    assert!(
        user_messages(&requests[2])
            .last()
            .unwrap()
            .contains("Answer the user's message naturally")
    );

    let example =
        "Let's discuss this example, without executing it:\n```sh\ntouch SHOULD_NOT_EXIST\n```";
    let discussion = session.exchange(
        example,
        "That is an example we can discuss without running it.",
    );
    assert!(
        !after_last(&discussion, "You: Let's discuss").contains("Evidence:"),
        "quoted examples triggered a work footer"
    );
    assert_eq!(
        user_messages(&session.provider.requests()[3])
            .last()
            .unwrap(),
        example
    );
    assert!(!session.workspace.project.join("src/lib.rs").exists());
    assert!(!session.workspace.project.join("SHOULD_NOT_EXIST").exists());
    assert!(
        !session.workspace.project.join("target").exists(),
        "chat ran a validation command"
    );
    for trace in session.workspace.traces() {
        let resolved = &trace_payloads(&trace, "agent.contract.resolved")[0]["resolved"];
        assert_eq!(
            resolved["probes"],
            serde_json::json!([]),
            "a conversation example became a required probe"
        );
    }

    let work = session.exchange(
        "Please add src/lib.rs with an answer function returning 42 and check it.",
        "Added answer() returning 42 and cargo check passed.",
    );
    assert!(
        after_last(&work, "You: Please add").contains("Evidence:"),
        "source edits and checks lost their trace footer"
    );
    let requests = session.provider.requests();
    assert_eq!(requests.len(), 7);
    let observed = requests[6]["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    assert_eq!(observed["role"], "tool");
    let result: serde_json::Value =
        serde_json::from_str(observed["content"].as_str().unwrap()).unwrap();
    assert!(result["success"].as_bool().unwrap() && result["status"] == 0);
    assert_eq!(
        result["validation_probe"], false,
        "chat checks acquired benchmark acceptance authority"
    );
    assert_eq!(
        session.workspace.read("src/lib.rs"),
        "pub fn answer() -> u8 { 42 }\n"
    );
    assert!(
        session.workspace.project.join("target").exists(),
        "post-edit validation did not run"
    );

    let thanks = session.exchange("Thanks!", "You are welcome!");
    assert!(
        !after_last(&thanks, "You: Thanks!").contains("Evidence:"),
        "work footer leaked into a later chat reply"
    );
    let requests = session.provider.requests();
    assert_eq!(requests.len(), 8);
    assert_eq!(user_messages(&requests[7]).last().unwrap(), "Thanks!");
    assert!(
        !requests[7]["messages"]
            .to_string()
            .contains("previous request stopped")
    );
    assert_eq!(
        session.workspace.traces().len(),
        5,
        "hiding chat footers disabled trace retention"
    );
    session.tui.quit();
}

#[test]
#[ignore = "integration: needs a pseudo-terminal, starts worker processes and builds a fixture project"]
fn tui_chats_naturally_and_can_perform_work_when_requested() {
    for wire in [Wire::Omlx, Wire::Ollama] {
        dialogue(wire);
    }
}

// ---------------------------------------------------------------- conversation

/// The real executable, worker and native conversation for one binary.
fn conversation(binary: &str, wire: Wire) {
    let workspace = Workspace::new();
    workspace.write("memo.txt", "Codename copperfern. Unicode 世界.\n");
    let (release_first, release_cancel) = (Gate::default(), Gate::default());
    let live = format!("FIRST-LIVE-{}-END", "x".repeat(150));
    let (first, cancel, chunk) = (release_first.clone(), release_cancel.clone(), live.clone());
    let provider = ScriptedGateway::start(wire, move |request| {
        Reply::Stream(match request.number {
            1 => vec![
                thinking("Looking at the memo"),
                content(&chunk),
                Step::Hold(first.clone()),
                tool("read_file", serde_json::json!({"path": "memo.txt"})),
            ],
            2 => vec![content("Copperfern stored.\nDONE")],
            3 => vec![content("FOLLOWUP-LIVE copperfern 世界\n"), content("DONE")],
            // Deliberately close without completing the native response.
            4 => vec![
                content("UNFINISHED-REPLY"),
                Step::Hold(cancel.clone()),
                Step::Abort,
            ],
            5 => vec![content("RECOVERED\nDONE")],
            6 | 7 => vec![content("DONE")],
            number => panic!("unexpected provider request {number}"),
        })
    });
    let mut session = open_session(binary, workspace, provider, 30, 240);

    session
        .tui
        .submit("Remember codename copperfern. Read memo.txt, then finish.");
    let screen = session.tui.wait_text(&live);
    assert_eq!(
        session.provider.request_count(),
        1,
        "stream only appeared after task completion"
    );
    assert!(
        screen.rows().iter().any(|row| row.contains(&live)),
        "stream used truncated previews"
    );
    release_first.open();
    let completed = session
        .tui
        .wait_for("the first exchange to settle", |screen| {
            screen.contains("Copperfern stored.") && screen.contains(READY)
        });
    assert!(
        completed.contains("✓ read_file memo.txt"),
        "tool activity missing\n{completed}"
    );
    assert!(
        completed.contains("Evidence:"),
        "read-only project inspection lost its trace footer"
    );

    session.exchange(
        "What codename and Unicode did you see? Do not reread the file.",
        "FOLLOWUP-LIVE",
    );
    let requests = session.provider.requests();
    assert_eq!(requests.len(), 3);
    let messages = requests[2]["messages"].as_array().unwrap();
    let mut contract: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/tui_gateway.json")).unwrap();
    assert_eq!(contract["version"], "microgentic_tui_gateway.v1");
    let benchmark: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/benchmark_continuity.json")).unwrap();
    let mut tools = benchmark["tools"].as_array().unwrap().clone();
    tools.push(contract["calculate"].clone());
    contract["request"]["tools"] = serde_json::json!(tools);
    assert_eq!(
        requests[0], contract["request"],
        "complete initial gateway request"
    );
    let mut expected = contract["request"].clone();
    expected["messages"] = contract["followup_messages"].clone();
    assert_eq!(
        requests[2], expected,
        "complete followup request and native history"
    );
    assert_eq!(messages[0]["role"], "system");
    assert_eq!(messages.iter().filter(|m| m["role"] == "system").count(), 1);
    assert!(messages.iter().any(|m| m["role"] == "user"
        && m["content"] == "Remember codename copperfern. Read memo.txt, then finish."));
    assert!(
        messages
            .iter()
            .any(|m| m["role"] == "assistant" && !m["tool_calls"].is_null())
    );
    assert!(messages.iter().any(|m| {
        m["role"] == "tool"
            && m["content"]
                .as_str()
                .unwrap_or_default()
                .contains("copperfern")
    }));
    assert!(messages.iter().any(|m| {
        m["role"] == "assistant"
            && m["content"]
                .as_str()
                .unwrap_or_default()
                .contains("Copperfern stored.")
    }));
    assert!(
        messages.last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("What codename")
    );

    session.tui.submit("Start a request I will cancel.");
    session.tui.wait_text("UNFINISHED-REPLY");
    session.tui.ctrl_c();
    session.tui.wait_text("You can follow up");
    release_cancel.open();
    let saved = session.session_state();
    assert!(
        !saved["last_error"].is_null(),
        "cancellation was treated as completed conversation"
    );
    assert!(!saved["messages"].to_string().contains("UNFINISHED-REPLY"));
    session.tui.submit("/effort disabled");
    session.tui.wait_text("Conversation history kept.");
    session.exchange(
        "Continue after cancellation; keep our codename.",
        "RECOVERED",
    );
    let requests = session.provider.requests();
    assert_eq!(requests[4]["effort"], "Some(Disabled)");
    assert_eq!(session.workspace.session_files(), 1);
    assert_eq!(session.session_state()["reasoning_effort"], "disabled");
    assert!(
        user_messages(&requests[4])
            .last()
            .unwrap()
            .contains("previous request stopped")
    );
    assert!(requests[4]["messages"].to_string().contains("copperfern"));
    assert!(
        !requests[4]["messages"]
            .to_string()
            .contains("UNFINISHED-REPLY")
    );
    session.tui.quit();

    // Reusing state with another model or project fails before any provider call.
    let session_file = session.workspace.session_file();
    let other = session.workspace.base.join("other-project");
    std::fs::create_dir_all(&other).unwrap();
    for (directory, model) in [
        (&session.workspace.project, "another-model"),
        (&other, "test-model"),
    ] {
        let output = run_binary(
            binary,
            &[
                "conversation-worker",
                "--prompt",
                "wrong session",
                "--session-state",
                session_file.to_str().unwrap(),
                "--provider",
                wire.name(),
                "--model",
                model,
                "--reasoning-effort",
                "low",
            ],
            directory,
            &env_for(&session),
            b"",
        );
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("different project or model"));
    }
    assert_eq!(session.provider.request_count(), 5);

    // A normal run ignores all conversation state, even in the same project.
    let plain = run_binary(
        binary,
        &[
            "--config",
            session.workspace.config.to_str().unwrap(),
            "run",
            "--prompt",
            "A fresh isolated request",
            "--json",
            "--provider",
            wire.name(),
            "--model",
            "test-model",
            "--reasoning-effort",
            "low",
        ],
        &session.workspace.project,
        &env_for(&session),
        b"",
    );
    assert!(
        plain.status.success(),
        "{}",
        String::from_utf8_lossy(&plain.stderr)
    );
    let summary: serde_json::Value = serde_json::from_slice(&plain.stdout).unwrap();
    assert_eq!(summary["final_summary"], "DONE");
    let requests = session.provider.requests();
    assert_eq!(requests[5]["messages"].as_array().unwrap().len(), 2);
    assert!(!requests[5]["messages"].to_string().contains("copperfern"));
    let controls = [
        "completion",
        "num_ctx",
        "max_tokens",
        "temperature",
        "effort",
    ];
    for control in controls {
        let mut expected = requests[0][control].clone();
        if control == "completion" && binary == legacy_binary() {
            // The compatibility executable's run keeps the historical model
            // interaction limit; the conversation uses the everyday one.
            expected = serde_json::json!(
                expected
                    .as_str()
                    .unwrap()
                    .replace("max_tool_iterations: 100 }", "max_tool_iterations: 75 }")
            );
        }
        assert_eq!(expected, requests[5][control], "{control}");
    }
    let conversation_tools = requests[0]["tools"].as_array().unwrap().clone();
    let mut run_tools = requests[5]["tools"].as_array().unwrap().clone();
    let start_task = run_tools
        .iter()
        .position(|tool| tool["function"]["name"] == "start_task");
    if binary == legacy_binary() {
        // The compatibility executable's run keeps its historical tool set;
        // only everyday runs and conversations add calculate.
        assert_eq!(start_task, None);
        let mut expected = conversation_tools.clone();
        expected.retain(|tool| tool["function"]["name"] != "calculate");
        assert_eq!(expected, run_tools);
    } else {
        // Everyday `run` also starts engineering tasks; the conversation does
        // not offer start_task until the user can approve the brief.
        assert_eq!(start_task, Some(run_tools.len() - 1));
        run_tools.pop();
        assert_eq!(conversation_tools, run_tools);
    }
    assert!(
        !conversation_tools
            .iter()
            .any(|tool| tool["function"]["name"] == "start_task")
    );

    // Opening a second TUI starts a new conversation and never resumes.
    let mut second = launch_tui(binary, &session.workspace, &session.provider, 30, 240);
    second.submit("Start a separate conversation.");
    second.wait_for("the separate conversation to settle", |_| {
        session.provider.request_count() == 7
    });
    second.wait_text(READY);
    assert_eq!(
        session.provider.requests()[6]["messages"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    second.quit();
}

fn env_for(session: &Session) -> Vec<(&'static str, String)> {
    let mut env = session.provider.env();
    env.push((
        "XDG_STATE_HOME",
        session.workspace.state.display().to_string(),
    ));
    env.push(("MICROGENTIC_NO_ANIMATION", "1".into()));
    env
}

/// Both executables and both providers' tool-call identities.
#[test]
#[ignore = "integration: needs a pseudo-terminal and starts worker processes"]
fn tui_streams_and_keeps_native_history() {
    for binary in [microgentic(), legacy_binary()] {
        for wire in [Wire::Omlx, Wire::Ollama] {
            conversation(binary, wire);
        }
    }
}

fn resume_saved_conversation(wire: Wire, interrupted: bool) {
    let workspace = Workspace::new();
    workspace.write("memo.txt", "Original workspace observation: copperfern.\n");
    let agent = workspace.write(
        "reviewer.md",
        "---\nname: retained-reviewer\n---\nInspect the project carefully before making changes.\n",
    );
    let release = Gate::default();
    let held = release.clone();
    let provider = ScriptedGateway::start(wire, move |request| {
        Reply::Stream(match request.number {
            1 => vec![tool("read_file", serde_json::json!({"path":"memo.txt"}))],
            2 => vec![content("I saved the copperfern project decision.")],
            3 if interrupted => vec![
                content("PARTIAL-NOT-REPLAYABLE"),
                Step::Hold(held.clone()),
                Step::Abort,
            ],
            _ => vec![content("RESUMED-WITH-CONTEXT")],
        })
    });
    let mut session = open_session(microgentic(), workspace, provider, 40, 180);
    // Start with an explicit agent, then prove it survives a separate process.
    session.tui.quit();
    session.tui = launch_tui_with(
        microgentic(),
        &session.workspace,
        &session.provider,
        40,
        180,
        &[
            "--agent",
            agent.to_str().unwrap(),
            "--max-tokens",
            if interrupted { "16384" } else { "32768" },
        ],
    );
    session.exchange(
        "Implement the copperfern project. Read memo.txt before continuing.",
        "I saved the copperfern",
    );
    if interrupted {
        session
            .tui
            .submit("Try a request that will be interrupted.");
        session.tui.wait_text("PARTIAL-NOT-REPLAYABLE");
        session.tui.ctrl_c();
        session.tui.wait_text("You can follow up");
        release.open();
    }
    // Persist an effort change even when no further request is sent before quit.
    session.tui.submit("/effort disabled");
    session.tui.wait_text("Conversation history kept.");
    let path = session.workspace.session_file();
    let id = path
        .parent()
        .unwrap()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let saved = session.session_state();
    assert_eq!(saved["agent_path"], agent.to_str().unwrap());
    assert_eq!(saved["reasoning_effort"], "disabled");
    let before_requests = session.provider.request_count();
    let listing = run_binary(
        microgentic(),
        &["session", "list", "--json"],
        &session.workspace.project,
        &env_for(&session),
        b"",
    );
    assert!(
        listing.status.success(),
        "{}",
        String::from_utf8_lossy(&listing.stderr)
    );
    let rows: serde_json::Value = serde_json::from_slice(&listing.stdout).unwrap();
    assert_eq!(rows[0]["id"], id);
    assert_eq!(rows[0]["status"], "active");
    assert_eq!(
        session.provider.request_count(),
        before_requests,
        "listing invoked the model"
    );

    let launch_resume = |session: &Session| {
        let mut launch = Launch::new(microgentic())
            .arg("--config")
            .arg(&session.workspace.config)
            .arg("session")
            .arg("resume")
            .arg(&id)
            .cwd(&session.workspace.base)
            .size(40, 180);
        if interrupted {
            launch = launch
                .arg("--max-tokens")
                .arg("32768")
                .arg("--max-model-interactions")
                .arg("120");
        }
        for (key, value) in env_for(session) {
            launch = launch.env(key, value);
        }
        launch.spawn()
    };
    let mut competing = launch_resume(&session);
    competing.wait_text("session is already open");
    assert!(!competing.wait_exit());
    session.tui.quit();
    let worker_lease = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path.parent().unwrap().join("worker.lock"))
        .unwrap();
    worker_lease.try_lock().unwrap();
    let mut orphaned = launch_resume(&session);
    orphaned.wait_text("worker is still running");
    assert!(!orphaned.wait_exit());
    worker_lease.unlock().unwrap();
    drop(worker_lease);
    session.workspace.write(
        "memo.txt",
        "Workspace has changed since the saved observation.\n",
    );
    session
        .workspace
        .configure(wire.name(), "other-model", Some("high"));
    let mut resumed = launch_resume(&session);
    let screen = resumed.wait_text(&format!("Resumed {id}"));
    assert!(screen.contains("I saved the copperfern"), "{screen}");
    assert!(screen.contains("historical"), "{screen}");
    assert!(screen.contains("retained-reviewer"), "{screen}");
    assert_eq!(
        session.provider.request_count(),
        before_requests,
        "resume started coding automatically"
    );
    resumed.submit("Continue with the decisions from before quitting.");
    resumed.wait_for("the resumed reply", |screen| {
        screen.contains("RESUMED-WITH-CONTEXT") && screen.contains(READY)
    });
    let request = session.provider.requests().last().unwrap().clone();
    assert_eq!(request["model"], "test-model");
    assert_eq!(request["effort"], "Some(Disabled)");
    assert_eq!(request["max_tokens"], 32768);
    assert_eq!(session.session_state()["max_tokens"], 32768);
    // The everyday interaction limit is recorded with the session and kept
    // on resume, unless the resume overrides it.
    let interactions = if interrupted { 120 } else { 100 };
    assert!(
        request["completion"]
            .as_str()
            .unwrap()
            .ends_with(&format!("max_tool_iterations: {interactions} }}")),
        "{}",
        request["completion"]
    );
    assert_eq!(
        session.session_state()["max_model_interactions"],
        interactions
    );
    assert!(
        request["messages"]
            .to_string()
            .contains("Original workspace observation: copperfern")
    );
    assert!(
        request["messages"]
            .to_string()
            .contains("reopened after quitting")
    );
    assert!(
        request["messages"]
            .to_string()
            .contains("obtain fresh validation")
    );
    assert!(
        request["messages"]
            .to_string()
            .contains("Inspect the project carefully")
    );
    assert!(
        !request["messages"]
            .to_string()
            .contains("PARTIAL-NOT-REPLAYABLE")
    );
    assert_eq!(session.workspace.session_files(), 1);
    resumed.quit();
}

/// Resume runs in a new process and competes for the session's leases.
#[test]
#[ignore = "integration: needs a pseudo-terminal and starts competing processes"]
fn session_resume_restores_completed_and_interrupted_conversations() {
    resume_saved_conversation(Wire::Omlx, false);
    resume_saved_conversation(Wire::Ollama, true);
}

#[test]
#[ignore = "integration: needs a pseudo-terminal, worker process and real agent and conversation files"]
fn tui_session_commands_use_the_real_files() {
    let workspace = Workspace::new();
    workspace.configure("omlx", "test-model", Some("low"));
    let config = std::fs::read(&workspace.config).unwrap();
    let agent = workspace.write(
        "reviewer.md",
        "---\nname: original-reviewer\n---\nReview the work.\n",
    );
    let provider = ScriptedGateway::start(Wire::Omlx, |_| {
        Reply::Stream(vec![content("FILE-ADAPTER-READY")])
    });
    let tui = launch_tui_with(
        microgentic(),
        &workspace,
        &provider,
        40,
        180,
        &["--agent", agent.to_str().unwrap()],
    );
    let mut session = Session {
        workspace,
        provider,
        tui,
    };
    session.exchange("Keep this conversation.", "FILE-ADAPTER-READY");
    let path = session.workspace.session_file();
    let mut expected = session.session_state();
    assert_eq!(expected["reasoning_effort"], "low");

    std::fs::write(
        &agent,
        "---\nname: updated-reviewer\n---\nReview with care.\n",
    )
    .unwrap();
    session.tui.submit("/agent");
    session.tui.wait_text("Working as updated-reviewer");

    session.tui.submit("/effort high");
    session
        .tui
        .wait_text("Effort set to high for the next request.");
    expected["reasoning_effort"] = serde_json::json!("high");
    let saved = std::fs::read(&path).unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&saved).unwrap(),
        expected
    );

    session.tui.submit("/clear");
    session.tui.wait_text("Started a new conversation.");
    assert_eq!(std::fs::read(&path).unwrap(), saved);
    assert_eq!(std::fs::read(&session.workspace.config).unwrap(), config);
    session.tui.quit();
}

// ---------------------------------------------------------------- residency

/// The worker discovers the window once, keeps it with the session and the
/// screen's gauge shows it. Its presentation is proved in process.
#[test]
#[ignore = "integration: needs a pseudo-terminal, worker processes and their session file"]
fn tui_keeps_the_discovered_window_with_the_conversation() {
    for wire in [Wire::Omlx, Wire::Ollama] {
        let provider = ScriptedGateway::start(wire, |request| {
            Reply::Stream(vec![content(&format!("REPLY-{}", request.number))])
        });
        provider.advertise_window(100_000);
        let mut session = open_session(microgentic(), Workspace::new(), provider, 40, 200);
        let screen = session.exchange("First message.", "REPLY-1");
        let bar = screen.row(38);
        assert!(bar.contains("ctx:[") && bar.ends_with('%'), "{bar}");
        session.exchange("Second message.", "REPLY-2");
        assert_eq!(
            session.provider.metadata(),
            vec![serde_json::json!({"operation":"window", "model":"test-model"})],
            "the second exchange asked the provider again"
        );
        let state = session.session_state();
        assert_eq!(state["context_window"]["tokens"], 100_000);
        assert_eq!(state["context_window"]["source"], "provider");
        session.tui.quit();
    }
}

// ---------------------------------------------------------------- ending

/// The terminal's other end closes, as when its emulator quits or a parent
/// that owned the pseudo-terminal exits. The loop must notice and end,
/// rather than spin on a descriptor that reads nothing.
#[test]
#[ignore = "integration: needs a pseudo-terminal whose other end closes"]
fn tui_ends_when_its_terminal_hangs_up() {
    let workspace = Workspace::new();
    let provider = ScriptedGateway::start(Wire::Omlx, |_| Reply::Status(500));
    let status = Launch::new(microgentic())
        .arg("--config")
        .arg(&workspace.config)
        .cwd(&workspace.project)
        .size(24, 90)
        .env("MICROGENTIC_NO_ANIMATION", "1")
        .env("MICROGENTIC_TUI_SCRIPT", &provider.env()[0].1)
        .spawn_and_hang_up("Enter send");
    assert!(provider.requests().is_empty());
    assert!(provider.metadata().is_empty());
    // The loop notices the hang-up and reports it; the forced exit after
    // SIGHUP (status 129) would mean it was spinning until then.
    assert_eq!(
        status.exit_code(),
        1,
        "a lost terminal is an error the loop reports itself"
    );
}

/// `kill` on an idle conversation ends it cleanly, with the terminal's
/// modes restored.
#[test]
#[ignore = "integration: needs a pseudo-terminal and signals the microgentic executable"]
fn tui_ends_on_a_termination_signal_and_restores_the_terminal() {
    for signal in [libc::SIGTERM, libc::SIGHUP] {
        let (_workspace, provider, mut tui) = open_idle();
        tui.wait_text("Enter send");
        assert!(provider.requests().is_empty());
        assert!(provider.metadata().is_empty());
        tui.signal(signal);
        let status = tui.exit_status();
        assert!(status.success(), "signal {signal} ended with an error");
        tui.assert_terminal_restored();
    }
}

/// `kill` while a reply streams interrupts the worker, waits for it, and
/// then ends the conversation.
#[test]
#[ignore = "integration: needs a pseudo-terminal, a worker process and a signal"]
fn tui_ends_on_sigterm_while_a_reply_streams() {
    for wire in [Wire::Omlx, Wire::Ollama] {
        let hold = Gate::default();
        let provider = ScriptedGateway::replying(
            wire,
            vec![content("UNFINISHED-REPLY"), Step::Hold(hold.clone())],
        );
        let mut session = open_session(microgentic(), Workspace::new(), provider, 24, 90);
        session
            .tui
            .submit("Start a request that will be interrupted.");
        session.tui.wait_text("UNFINISHED-REPLY");
        session.tui.signal(libc::SIGTERM);
        let status = session.tui.exit_status();
        assert!(
            status.success(),
            "termination while streaming failed: {status:?}"
        );
        session.tui.assert_terminal_restored();
        let saved = session.session_state();
        assert!(!saved["last_error"].is_null());
        assert!(!saved["messages"].to_string().contains("UNFINISHED-REPLY"));
        hold.open();
    }
}
