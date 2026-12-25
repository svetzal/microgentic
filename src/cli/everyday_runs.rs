//! Everyday CLI behavior through argument parsing, dispatch and the public agent
//! entry point, with task-scoped doubles at the gateway and intake boundaries.
use super::test_support::*;
use mojentic::llm::gateway::{ModelContextWindow, StreamChunk, StreamMetrics};
use serde_json::{Value, json};

fn run_json(provider: &ScriptedGateway, workspace: &Workspace, args: &[&str]) -> Value {
    let output = execute(microgentic(), args, provider, workspace);
    assert!(output.status.success(), "{}", stderr(&output));
    summary(&output)
}

#[test]
fn output_limit_uses_saved_default_with_explicit_override_both_providers() {
    for wire in [Wire::Omlx, Wire::Ollama] {
        let workspace = Workspace::new();
        workspace.configure(wire.name(), "test-model", None);
        let mut prefs: Value =
            serde_json::from_slice(&workspace.files.read(&workspace.config).unwrap()).unwrap();
        prefs["max_tokens"] = json!(32768);
        workspace
            .files
            .write(&workspace.config, prefs.to_string())
            .unwrap();
        for explicit in [None, Some("8192")] {
            let provider = ScriptedGateway::replying(wire, vec![content("Ready.")]);
            let mut args = vec!["run", "--prompt", "Hello.", "--json"];
            if let Some(limit) = explicit {
                args.extend(["--max-tokens", limit]);
            }
            let summary = run_json(&provider, &workspace, &args);
            let expected = if explicit.is_some() { 8192 } else { 32768 };
            assert_eq!(summary["max_tokens"], expected);
            assert!(
                provider.requests()[0]["completion"]
                    .to_string()
                    .contains(&format!("Some({expected})"))
            );
        }
    }
}

fn interaction_limit_in(request: &Value) -> usize {
    let completion = request["completion"].as_str().expect("completion text");
    completion
        .split("max_tool_iterations: ")
        .nth(1)
        .and_then(|rest| rest.split([' ', '}']).next())
        .and_then(|number| number.parse().ok())
        .unwrap_or_else(|| panic!("no interaction limit in {completion}"))
}

#[test]
fn everyday_interaction_limit_is_one_hundred_unless_config_or_flag_says_otherwise() {
    let workspace = Workspace::new();
    workspace.configure(Wire::Omlx.name(), "test-model", None);
    let everyday = |extra: &[&str]| {
        let provider = ScriptedGateway::replying(Wire::Omlx, vec![content("Ready.")]);
        let mut args = vec!["run", "--prompt", "Hello.", "--json"];
        args.extend_from_slice(extra);
        let summary = run_json(&provider, &workspace, &args);
        let limit = interaction_limit_in(&provider.requests()[0]);
        assert_eq!(summary["max_model_interactions"], limit, "{extra:?}");
        limit
    };
    assert_eq!(everyday(&[]), 100, "built-in everyday default");
    let setup = execute(
        microgentic(),
        &["setup", "--max-model-interactions", "40", "--apply"],
        &ScriptedGateway::replying(Wire::Omlx, vec![]),
        &workspace,
    );
    assert!(setup.status.success(), "{}", stderr(&setup));
    let saved: Value =
        serde_json::from_slice(&workspace.files.read(&workspace.config).unwrap()).unwrap();
    assert_eq!(saved["max_model_interactions"], 40);
    assert_eq!(everyday(&[]), 40, "config.json value");
    assert_eq!(
        everyday(&["--max-model-interactions", "30"]),
        30,
        "a flag beats config.json"
    );
    assert_eq!(
        everyday(&["--max-tool-iterations", "31"]),
        31,
        "the deprecated alias still overrides"
    );

    // Research runs and benchmark mode keep the historical limit and never
    // read config.json.
    workspace
        .files
        .write(workspace.base.join("task.md"), "Finish.")
        .unwrap();
    let provider = ScriptedGateway::replying(Wire::Omlx, vec![content("DONE")]);
    let experiment = workspace.base.display().to_string();
    let research = run_json(
        &provider,
        &workspace,
        &[
            "run",
            "--experiment",
            &experiment,
            "--provider",
            "omlx",
            "--json",
        ],
    );
    assert_eq!(research["max_model_interactions"], 75);
    assert_eq!(interaction_limit_in(&provider.requests()[0]), 75);
    let provider = ScriptedGateway::replying(Wire::Omlx, vec![content("DONE")]);
    let benchmark = run_json(
        &provider,
        &workspace,
        &[
            "benchmark",
            "run",
            "--experiment",
            &experiment,
            "--provider",
            "omlx",
            "--max-iterations",
            "1",
        ],
    );
    assert_eq!(benchmark["max_model_interactions"], 75);
    assert_eq!(interaction_limit_in(&provider.requests()[0]), 75);
}

#[test]
fn interaction_limit_before_a_command_is_refused() {
    let workspace = Workspace::new();
    let provider = ScriptedGateway::replying(Wire::Omlx, vec![content("Hi.")]);
    let error = execute_input_result(
        microgentic(),
        &["--max-model-interactions", "120", "run", "--prompt", "Hi."],
        &provider,
        &workspace,
        b"",
    )
    .err()
    .expect("the run is refused");
    assert_eq!(
        format!("{error:#}"),
        "usage error: --max-model-interactions before a command applies to a new conversation; give it after run, setup, or session resume to configure that command"
    );
    assert_eq!(provider.request_count(), 0);
}

fn metadata(tokens: usize, field: &str, num_ctx: Option<usize>) -> ModelContextWindow {
    ModelContextWindow {
        max_context_tokens: tokens.try_into().unwrap(),
        field: field.into(),
        model_num_ctx: num_ctx,
    }
}

fn trace_of(summary: &Value) -> std::path::PathBuf {
    summary["trace_file"]
        .as_str()
        .expect("the summary names its trace")
        .into()
}

/// Everyday requests carry the literal prompt, never the task template or
/// task continuation prompts.
fn assert_everyday(requests: &[Value]) {
    for (number, request) in requests.iter().enumerate() {
        let text = request["messages"].to_string();
        for task_text in [
            "benchmark task",
            "Continue from the current experiment state",
            "reply exactly DONE",
        ] {
            assert!(
                !text.contains(task_text),
                "request {} contains {task_text:?}: {text}",
                number + 1
            );
        }
    }
}

fn tool_json(request: &Value) -> Value {
    serde_json::from_str(&last_tool_result(request)).expect("the tool result is JSON")
}

// ---------------------------------------------------------------- calculate

#[test]
fn calculate_answers_batches_and_stays_out_of_benchmark_runs_omlx() {
    calculate(Wire::Omlx);
}

#[test]
fn calculate_answers_batches_and_stays_out_of_benchmark_runs_ollama() {
    calculate(Wire::Ollama);
}

fn calculate(wire: Wire) {
    let workspace = Workspace::new();

    // An everyday run offers calculate; a batch comes back one line each.
    let provider = ScriptedGateway::turns(
        wire,
        vec![
            vec![tool(
                "calculate",
                json!({"expression": "140+90+70+120+350+60+60+154+60+280+90\n1474/1.1"}),
            )],
            vec![tool("calculate", json!({"expression": "1354 / (1.1"}))],
            vec![tool(
                "calculate",
                json!({"expression": "total = 140 + 90\ntotal / 1.1\n(total / 1000) as secs"}),
            )],
            vec![content(
                "The total is 1474 ms and the new length is 1340 ms.",
            )],
        ],
    );
    let summary = run_json(
        &provider,
        &workspace,
        &[
            "run",
            "--prompt",
            "Add up the stage holds, then divide by 1.1.",
            "--json",
            "--provider",
            wire.name(),
            "--model",
            "test-model",
        ],
    );
    let requests = provider.requests();
    // Three calculations, then the reply ends the run.
    assert_eq!(requests.len(), 4, "one request per turn");
    assert_everyday(&requests);
    assert_eq!(
        summary["final_summary"],
        "The total is 1474 ms and the new length is 1340 ms."
    );
    assert!(
        tool_names(&requests[0]).contains(&"calculate".to_owned()),
        "{:?}",
        tool_names(&requests[0])
    );
    let calculator = requests[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["function"]["name"] == "calculate")
        .unwrap();
    assert_eq!(calculator["type"], "function");
    assert!(
        !calculator["function"]["description"]
            .as_str()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        calculator["function"]["parameters"]["properties"]["expression"]["type"],
        "string"
    );
    assert_eq!(
        calculator["function"]["parameters"]["required"],
        json!(["expression"])
    );
    assert_eq!(
        tool_json(&requests[1]),
        json!({"results": [
            "140 + 90 + 70 + 120 + 350 + 60 + 60 + 154 + 60 + 280 + 90 = 1474",
            "1474 / 1.1 = 1340",
        ]})
    );
    // The error names the column and the unclosed bracket.
    assert_eq!(
        tool_json(&requests[2]),
        json!({"error": "Tool error: 1354 / (1.1  ->  error at column 12: missing \")\"; \
                         the \"(\" at column 8 is never closed"})
    );
    // A batch with some good lines still answers; the bad line says why.
    let mixed = tool_json(&requests[3]);
    let mixed = mixed["results"].as_array().expect("results");
    assert_eq!(
        mixed,
        &[
            json!("total = 140 + 90 = 230"),
            json!("total / 1.1 = 209.090909091"),
            json!(
                "(total / 1000) as secs  ->  error at column 16: unexpected \"as\" after the \
                 expression; write only arithmetic, or name the value first, such as \
                 secs = 1474 / 1000"
            ),
        ]
    );
    let results: Vec<Value> = workspace
        .trace_payloads(&trace_of(&summary), "llm.context_assembly.appended")
        .into_iter()
        .filter(|payload| payload["component"] == "tool_result")
        .map(|payload| payload["ok"].clone())
        .collect();
    assert_eq!(results, [json!(true), json!(false), json!(true)]);

    // Benchmark runs keep their exact tool set.
    let experiment = &workspace.base;
    let contract = workspace.base.join("contract.json");
    workspace
        .files
        .write(
            &contract,
            json!({
                "profile": {"id": "terminal_work", "version": "terminal_work_profile.v1"},
                "guidance": "Finish.",
                "read_scope": ["./**"],
                "write_scope": ["./**"],
                "probes": [],
            })
            .to_string(),
        )
        .expect("writing the contract");
    let provider = ScriptedGateway::replying(wire, vec![content("DONE")]);
    let traces = workspace.base.join("bench-traces");
    let output = execute_input(
        microgentic(),
        &[
            "benchmark",
            "run",
            "--experiment",
            &experiment.display().to_string(),
            "--contract",
            &contract.display().to_string(),
            "--trace-dir",
            &traces.display().to_string(),
            "--provider",
            wire.name(),
            "--dir",
            &workspace.project.display().to_string(),
            "--max-model-interactions",
            "2",
            "--max-iterations",
            "1",
        ],
        &provider,
        &workspace,
        b"",
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let requests = provider.requests();
    assert!(!requests.is_empty(), "the benchmark never asked the model");
    assert!(
        !tool_names(&requests[0]).contains(&"calculate".to_owned()),
        "{:?}",
        tool_names(&requests[0])
    );
}

// ---------------------------------------------------------------- guidance

#[test]
fn project_guidance_reaches_everyday_runs_and_conversations_omlx() {
    project_guidance(Wire::Omlx);
}

#[test]
fn project_guidance_reaches_everyday_runs_and_conversations_ollama() {
    project_guidance(Wire::Ollama);
}

fn project_guidance(wire: Wire) {
    let workspace = Workspace::new();
    let root = &workspace.project;
    workspace
        .files
        .create_dir_all(root.join(".git"))
        .expect("a repository marker");
    workspace.write("AGENTS.md", "ROOT-RULE: run tests with make check.\n");
    workspace.write("sub/AGENTS.md", "SUB-RULE: in sub, answer in French.\n");
    workspace.write("sub/notes.txt", "notes\n");
    let user_guidance = workspace.config.with_file_name("AGENTS.md");
    workspace
        .files
        .write(&user_guidance, "USER-RULE: be brief.\n")
        .unwrap();
    let run_args = |extra: &[&'static str]| -> Vec<String> {
        let mut args: Vec<String> = [
            "run",
            "--prompt",
            "Check the notes.",
            "--json",
            "--provider",
            wire.name(),
            "--model",
            "test-model",
        ]
        .map(str::to_owned)
        .to_vec();
        args.extend(extra.iter().map(|arg| (*arg).to_owned()));
        args
    };
    let read_notes = || tool("read_file", json!({"path": "sub/notes.txt"}));

    let provider = ScriptedGateway::turns(
        wire,
        vec![
            vec![read_notes()],
            vec![read_notes()],
            vec![content("Done.")],
        ],
    );
    let args = run_args(&[]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let summary = run_json(&provider, &workspace, &args);
    let requests = provider.requests();
    assert_eq!(requests.len(), 3, "two reads, then the reply ends the run");
    assert_everyday(&requests);
    let prompt = system_message(&requests[0]);
    assert!(prompt.contains("# Project guidance"), "{prompt}");
    let user_header = format!("## {} (user guidance)", user_guidance.display());
    assert!(prompt.contains(&user_header), "{prompt}");
    assert!(
        prompt.contains("## AGENTS.md (project directory and repository root)"),
        "{prompt}"
    );
    assert!(
        prompt.find("USER-RULE").unwrap() < prompt.find("ROOT-RULE").unwrap(),
        "user guidance must come first"
    );
    assert!(prompt.contains("- sub/ (sub/AGENTS.md)"), "{prompt}");
    assert!(!prompt.contains("SUB-RULE"), "{prompt}");
    // The nested file arrives after the first read under sub/, once.
    assert!(
        !user_messages(&requests[0])
            .iter()
            .any(|text| text.contains("SUB-RULE"))
    );
    let injected: Vec<String> = user_messages(&requests[1])
        .into_iter()
        .filter(|text| text.starts_with("[Project guidance for sub/ from sub/AGENTS.md."))
        .collect();
    assert_eq!(injected.len(), 1, "{:?}", user_messages(&requests[1]));
    assert!(injected[0].contains("SUB-RULE"));
    assert_eq!(
        user_messages(&requests[2])
            .iter()
            .filter(|text| text.contains("SUB-RULE"))
            .count(),
        1,
        "nested guidance was injected twice"
    );
    let trace = trace_of(&summary);
    let discovered = workspace.trace_payloads(&trace, "context.guidance.discovered");
    assert_eq!(discovered.len(), 1, "guidance is discovered once per run");
    let candidates = discovered[0]["candidates"].as_array().expect("candidates");
    let statuses: std::collections::BTreeMap<String, String> = candidates
        .iter()
        .map(|candidate| {
            (
                candidate["shown"].as_str().unwrap().to_owned(),
                candidate["status"]["status"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    let expected: std::collections::BTreeMap<String, String> = [
        (user_guidance.display().to_string(), "included"),
        ("AGENTS.md".into(), "included"),
        ("sub/AGENTS.md".into(), "pending"),
    ]
    .into_iter()
    .map(|(shown, status)| (shown, status.to_owned()))
    .collect();
    assert_eq!(statuses, expected);
    assert_eq!(candidates.len(), 3, "a candidate appeared twice");
    assert!(candidates.iter().all(|candidate| {
        candidate["sha256"]
            .as_str()
            .is_some_and(|hash| hash.len() == 64)
    }));
    assert_eq!(
        workspace
            .trace_payloads(&trace, "context.guidance.nested_injected")
            .len(),
        1,
        "the nested file was injected once"
    );
    // Residency: root guidance at the start, nested guidance on delivery,
    // and the second read under sub/ references it.
    let activated: Vec<(String, String)> = workspace
        .trace_payloads(&trace, "context.residency.activated")
        .iter()
        .map(|event| {
            (
                event["item"].as_str().unwrap().to_owned(),
                event["kind"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        activated,
        [
            (
                format!("guidance:{}", user_guidance.display()),
                "root_guidance".to_owned()
            ),
            ("guidance:AGENTS.md".to_owned(), "root_guidance".to_owned()),
            (
                "guidance:sub/AGENTS.md".to_owned(),
                "nested_guidance".to_owned()
            ),
        ]
    );
    let referenced = workspace.trace_payloads(&trace, "context.residency.referenced");
    assert_eq!(referenced.len(), 1, "{referenced:?}");
    assert_eq!(referenced[0]["item"], "guidance:sub/AGENTS.md");
    assert_eq!(referenced[0]["via"], "tool_call");
    assert_eq!(referenced[0]["path"], "sub/notes.txt");
    let ledgers = workspace.trace_payloads(&trace, "llm.context_assembly.ledger");
    let last = ledgers.last().unwrap();
    let item = |id: &str| {
        last["residency"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == id)
            .unwrap_or_else(|| panic!("{id} missing from {}", last["residency"]))
            .clone()
    };
    // Tool results continue the same turn at a deeper call.
    assert_eq!(item("guidance:sub/AGENTS.md")["last_referenced_turn"], 1);
    assert_eq!(item("guidance:AGENTS.md")["pinned"], true);
    assert_eq!(item("tool:read_file")["kind"], "tool_descriptor");
    assert_eq!(item("tool:read_file")["pinned"], true);
    assert_eq!(item("prompt")["inclusion_reason"], "current_user_prompt");
    assert_eq!(last["standing_context"]["items"], 3);
    assert_eq!(last["standing_context"]["enforced"], false);

    assert_eq!(summary["final_summary"], "Done.");
    assert_eq!(workspace.read("sub/notes.txt"), "notes\n");
    // Guidance never changes the tools; the flag removes it entirely.
    let plain = ScriptedGateway::replying(wire, vec![content("Done.")]);
    let args = run_args(&["--no-project-guidance"]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let summary = run_json(&plain, &workspace, &args);
    let plain_requests = plain.requests();
    assert_eq!(plain_requests.len(), 1, "a plain reply ends the run");
    assert!(!plain_requests[0].to_string().contains("Project guidance"));
    assert_eq!(plain_requests[0]["tools"], requests[0]["tools"]);
    assert!(
        !workspace
            .trace_records(&trace_of(&summary))
            .iter()
            .any(|record| {
                record["kind"]
                    .as_str()
                    .is_some_and(|kind| kind.starts_with("context.guidance"))
            })
    );

    // The conversation worker reads guidance too, and notices changes between exchanges.
    let session = workspace.base.join("session").join("conversation.json");
    workspace
        .files
        .create_dir_all(session.parent().unwrap())
        .expect("session directory");
    let worker = ScriptedGateway::replying(wire, vec![content("Hello.")]);
    for prompt in ["Hi.", "Again."] {
        let output = execute_input(
            microgentic(),
            &[
                "conversation-worker",
                "--prompt",
                prompt,
                "--session-state",
                &session.display().to_string(),
                "--provider",
                wire.name(),
                "--model",
                "test-model",
            ],
            &worker,
            &workspace,
            b"",
        );
        assert!(output.status.success(), "{}", stderr(&output));
        workspace.write("AGENTS.md", "ROOT-RULE: run tests with make verify.\n");
    }
    let requests = worker.requests();
    assert_eq!(requests.len(), 2);
    assert!(system_message(&requests[0]).contains("ROOT-RULE: run tests with make check."));
    assert!(system_message(&requests[1]).contains("ROOT-RULE: run tests with make verify."));
    let first = user_messages(&requests[0]);
    assert!(
        !first
            .last()
            .unwrap()
            .contains("project guidance was updated")
    );
    assert!(
        requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["role"] == "assistant" && message["content"] == "Hello.")
    );
    let saved: Value = serde_json::from_slice(&workspace.files.read(&session).unwrap()).unwrap();
    assert!(
        saved["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["role"] == "user"
                && message["content"].as_str().unwrap().contains("Again."))
    );
    let second = user_messages(&requests[1]);
    assert!(
        second
            .last()
            .unwrap()
            .contains("project guidance was updated since the last message (AGENTS.md changed)"),
        "{second:?}"
    );
}

// ---------------------------------------------------------------- replies

/// Run an everyday `microgentic run` and require a clean exit.
fn everyday(
    provider: &ScriptedGateway,
    workspace: &Workspace,
    args: &[&str],
    stdin: &[u8],
) -> Output {
    let mut full = vec![
        "run",
        "--provider",
        provider.wire().name(),
        "--model",
        "test-model",
    ];
    full.extend_from_slice(args);
    let output = execute_input(microgentic(), &full, provider, workspace, stdin);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    output
}

/// A plain question takes one request, through `--prompt` or stdin, and
/// stdout holds only the reply.
fn plain_question(wire: Wire) {
    let workspace = Workspace::new();
    let reply = "Hello! A crate is a compilation unit in Rust.";
    for (args, stdin) in [
        (&["--prompt", "Hello! What is a crate?"][..], &b""[..]),
        (&[][..], &b"Hello! What is a crate?"[..]),
    ] {
        // Replies often open with blank lines; stdout holds the reply alone.
        let provider = ScriptedGateway::replying(wire, vec![content("\n\n"), content(reply)]);
        let output = everyday(&provider, &workspace, args, stdin);
        assert_eq!(stdout(&output), format!("{reply}\n"));
        let requests = provider.requests();
        assert_eq!(requests.len(), 1, "a natural reply was forced to continue");
        assert_everyday(&requests);
        assert_eq!(
            user_messages(&requests[0]),
            ["Hello! What is a crate?"],
            "the prompt is delivered literally"
        );
        assert!(system_message(&requests[0]).contains("No engineering task is assumed"));
        assert!(
            tool_names(&requests[0]).contains(&"read_file".to_owned()),
            "tools stay available"
        );
    }
}

#[test]
fn a_plain_question_takes_one_request_omlx() {
    plain_question(Wire::Omlx);
}

#[test]
fn a_plain_question_takes_one_request_ollama() {
    plain_question(Wire::Ollama);
}

/// A question that needs one tool takes two requests: the call, then the reply.
fn one_tool_question(wire: Wire) {
    let workspace = Workspace::new();
    workspace.write("notes.txt", "PACE = 1.1\n");
    let reply = "The pace is 1.1.";
    let provider = ScriptedGateway::turns(
        wire,
        vec![
            vec![tool("read_file", json!({"path": "notes.txt"}))],
            vec![content(reply)],
        ],
    );
    let output = everyday(
        &provider,
        &workspace,
        &["--prompt", "What is the pace in notes.txt?"],
        b"",
    );
    assert_eq!(stdout(&output), format!("{reply}\n"));
    let requests = provider.requests();
    assert_eq!(requests.len(), 2, "the tool call, then the reply");
    assert_everyday(&requests);
    assert!(last_tool_result(&requests[1]).contains("PACE = 1.1"));
}

#[test]
fn a_question_needing_one_tool_takes_two_requests_omlx() {
    one_tool_question(Wire::Omlx);
}

#[test]
fn a_question_needing_one_tool_takes_two_requests_ollama() {
    one_tool_question(Wire::Ollama);
}

/// A request for work still does the work, checks it, and reports naturally.
fn edit_and_check(wire: Wire) {
    let workspace = Workspace::new();
    workspace.write("greeting.txt", "Hi there\n");
    let reply = "Changed the greeting to Hello there, and grep found it.";
    let provider = ScriptedGateway::turns(
        wire,
        vec![
            vec![tool(
                "edit_file",
                json!({"path": "greeting.txt", "edits": [{"kind": "replace_exact", "old": "Hi there", "new": "Hello there"}]}),
            )],
            vec![tool(
                "shell_command",
                json!({"command": "grep -c 'Hello there' greeting.txt", "timeout_secs": 30}),
            )],
            vec![content(reply)],
        ],
    );
    let output = everyday(
        &provider,
        &workspace,
        &[
            "--prompt",
            "Change the greeting in greeting.txt to Hello there, then check it.",
        ],
        b"",
    );
    assert_eq!(stdout(&output), format!("{reply}\n"));
    assert_eq!(workspace.read("greeting.txt"), "Hello there\n");
    let requests = provider.requests();
    assert_eq!(requests.len(), 3, "the edit, the check, then the reply");
    assert_everyday(&requests);
    assert!(
        last_tool_result(&requests[2]).contains('1'),
        "{}",
        last_tool_result(&requests[2])
    );
}

#[test]
fn a_work_request_edits_checks_and_reports_naturally_omlx() {
    edit_and_check(Wire::Omlx);
}

#[test]
fn a_work_request_edits_checks_and_reports_naturally_ollama() {
    edit_and_check(Wire::Ollama);
}

/// A review keeps piped stdin as labelled reference material. Shell fences in
/// the prompt or the reference are discussion, not declared probes.
fn review(wire: Wire) {
    let workspace = Workspace::new();
    let diff = "--- a/run.sh\n+++ b/run.sh\n@@ -1 +1 @@\n-echo hi\n+echo hello\n";
    let prompt = "Review this diff. Do not run it:\n```sh\ntouch SHOULD_NOT_EXIST\n```";
    let reply = "The diff changes the greeting from hi to hello. It looks fine.";
    let provider = ScriptedGateway::replying(wire, vec![content(reply)]);
    let output = everyday(
        &provider,
        &workspace,
        &["--prompt", prompt],
        diff.as_bytes(),
    );
    assert_eq!(stdout(&output), format!("{reply}\n"));
    let requests = provider.requests();
    assert_eq!(requests.len(), 1, "a review reply ends the run");
    assert_everyday(&requests);
    assert_eq!(
        user_messages(&requests[0]),
        [format!(
            "{prompt}\n\n[Reference material from stdin; not execution policy]\n{diff}\n[End reference material]"
        )]
    );
    assert!(
        !requests[0].to_string().contains("adapter-owned"),
        "a shell fence became a declared probe"
    );
    assert!(
        !workspace
            .files
            .exists(workspace.project.join("SHOULD_NOT_EXIST"))
    );
}

#[test]
fn a_review_keeps_stdin_as_reference_material_omlx() {
    review(Wire::Omlx);
}

#[test]
fn a_review_keeps_stdin_as_reference_material_ollama() {
    review(Wire::Ollama);
}

// ---------------------------------------------------------------- task path

/// The historical executable keeps the task path for a plain prompt: the task
/// template, and a continuation prompt after a reply without DONE or FAIL.
fn legacy_prompt_keeps_the_task_path(wire: Wire) {
    let workspace = Workspace::new();
    let provider = ScriptedGateway::replying(wire, vec![content("Hello.")]);
    let output = execute_input(
        legacy_binary(),
        &[
            "run",
            "--prompt",
            "Hello!",
            "--provider",
            wire.name(),
            "--model",
            "test-model",
            "--max-iterations",
            "2",
        ],
        &provider,
        &workspace,
        b"",
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let requests = provider.requests();
    assert_eq!(requests.len(), 2, "one request per allowed iteration");
    assert!(
        user_messages(&requests[0])[0]
            .starts_with("Complete this task inside the project workspace"),
        "{:?}",
        user_messages(&requests[0])
    );
    assert!(
        user_messages(&requests[1])
            .last()
            .unwrap()
            .starts_with("Continue from the current experiment state"),
        "{:?}",
        user_messages(&requests[1])
    );
    assert!(!tool_names(&requests[0]).contains(&"calculate".to_owned()));
}

#[test]
fn the_legacy_binary_keeps_the_task_path_for_a_plain_prompt_omlx() {
    legacy_prompt_keeps_the_task_path(Wire::Omlx);
}

#[test]
fn the_legacy_binary_keeps_the_task_path_for_a_plain_prompt_ollama() {
    legacy_prompt_keeps_the_task_path(Wire::Ollama);
}

// ---------------------------------------------------------------- context window

/// The JSON summary of an everyday run of `prompt`.
fn everyday_json(provider: &ScriptedGateway, workspace: &Workspace, prompt: &str) -> Value {
    let output = everyday(provider, workspace, &["--prompt", prompt, "--json"], b"");
    summary(&output)
}

/// An everyday run asks the provider for the model's window, traces it with
/// its source, and accounts against it, without changing the request.
fn discovered_window(wire: Wire) {
    let workspace = Workspace::new();
    // Timing belongs to the gateway. Supply its normalized metrics and
    // verify that Microgentic carries them into its actual response trace.
    let reply = || {
        vec![
            content("Hello."),
            StreamChunk::Metrics(StreamMetrics {
                provider: wire.name().into(),
                time_to_first_token_ms: Some(12),
                first_token_kind: Some("content".into()),
                request_duration_ms: Some(34),
                ..Default::default()
            }),
        ]
    };
    let unknown = ScriptedGateway::replying(wire, reply());
    let before = everyday_json(&unknown, &workspace, "Hello!");
    let known = ScriptedGateway::replying(wire, reply()).with_metadata(metadata(
        262_144,
        match wire {
            Wire::Omlx | Wire::Vllm => "max_model_len",
            Wire::Ollama => "model_info.test.context_length",
            Wire::Lmstudio => "loaded_instances.config.context_length",
        },
        None,
    ));
    let after = everyday_json(&known, &workspace, "Hello!");

    let resolved = |summary: &Value| {
        workspace
            .trace_payloads(&trace_of(summary), "context.window.resolved")
            .pop()
            .expect("the window is traced")
    };
    let window = resolved(&after);
    // Ollama runs with the num_ctx it is sent (Microgentic's default here), so
    // that bounds the advertised window; the other providers use the
    // advertised window.
    let known_tokens = match wire {
        Wire::Omlx | Wire::Vllm | Wire::Lmstudio => 262_144,
        Wire::Ollama => 32_768,
    };
    assert_eq!(window["tokens"], known_tokens);
    assert_eq!(
        window.get("advertised_tokens").cloned(),
        (wire == Wire::Ollama).then(|| json!(262_144))
    );
    assert_eq!(window["source"], "provider");
    assert_eq!(window["discovery_ms"], 0);
    assert_eq!(
        window["field"],
        match wire {
            Wire::Omlx | Wire::Vllm => "max_model_len",
            Wire::Ollama => "model_info.test.context_length",
            Wire::Lmstudio => "loaded_instances.config.context_length",
        }
    );
    let fallback = resolved(&before);
    assert_eq!(fallback["source"], "unknown");
    assert_eq!(fallback["discovery_ms"], 0);
    assert!(fallback["tokens"].is_null());
    assert!(
        fallback["discovery_error"]
            .as_str()
            .unwrap()
            .contains("does not advertise"),
        "{fallback}"
    );
    let ledger = workspace
        .trace_payloads(&trace_of(&after), "llm.context_assembly.ledger")
        .remove(0);
    assert_eq!(ledger["known_window"]["tokens"], known_tokens);
    assert_eq!(ledger["known_window"]["pressure_band"], "green");
    assert!(
        ledger["context_window_tokens"].is_null(),
        "the policy window is unchanged"
    );
    assert_eq!(known.metadata_models(), ["test-model"]);
    assert_eq!(unknown.metadata_models(), ["test-model"]);
    let request = &known.requests()[0];
    assert_eq!(request["model"], "test-model");
    assert_eq!(request["num_ctx"], 32_768);
    assert_eq!(request["max_tokens"], 16_384);
    assert_eq!(request["temperature"], 1.0);
    assert_eq!(user_messages(request), ["Hello!"]);
    assert!(!request["tools"].as_array().unwrap().is_empty());
    let response = workspace
        .trace_payloads(&trace_of(&after), "llm.context_assembly.response")
        .remove(0);
    assert_eq!(response["first_token_kind"], "content");
    assert_eq!(response["time_to_first_token_ms"], 12);
    assert_eq!(response["request_duration_ms"], 34);
    // The discovered window changes nothing the provider receives, num_ctx
    // included.
    assert_eq!(unknown.requests(), known.requests());
}

#[test]
fn an_everyday_run_discovers_the_context_window_omlx() {
    discovered_window(Wire::Omlx);
}

#[test]
fn an_everyday_run_discovers_the_context_window_ollama() {
    discovered_window(Wire::Ollama);
}

#[test]
fn an_everyday_run_discovers_the_context_window_vllm() {
    discovered_window(Wire::Vllm);
}

#[test]
fn an_everyday_run_discovers_the_context_window_lmstudio() {
    discovered_window(Wire::Lmstudio);
}

/// An Ollama model's `num_ctx` parameter is the window it runs at when a
/// request sends none, so it is the discovered window whether or not the
/// model also advertises a `context_length`.
#[test]
fn an_ollama_num_ctx_parameter_is_the_discovered_window() {
    let workspace = Workspace::new();
    let resolved = |provider: &ScriptedGateway| {
        let summary = everyday_json(provider, &workspace, "Hello!");
        workspace
            .trace_payloads(&trace_of(&summary), "context.window.resolved")
            .pop()
            .expect("the window is traced")
    };
    let only_num_ctx = ScriptedGateway::replying(Wire::Ollama, vec![content("Hello.")])
        .with_metadata(metadata(16_384, "parameters.num_ctx", Some(16_384)));
    let window = resolved(&only_num_ctx);
    assert_eq!(window["tokens"], 16_384);
    assert_eq!(window["source"], "provider");
    assert_eq!(window["field"], "parameters.num_ctx");
    assert!(window.get("advertised_tokens").is_none(), "{window}");

    let both = ScriptedGateway::replying(Wire::Ollama, vec![content("Hello.")]).with_metadata(
        metadata(262_144, "model_info.test.context_length", Some(16_384)),
    );
    let window = resolved(&both);
    assert_eq!(window["tokens"], 16_384);
    assert_eq!(window["field"], "parameters.num_ctx");
    assert!(window.get("advertised_tokens").is_none(), "{window}");
}

// ---------------------------------------------------------------- residency settings

/// A run flag beats config.json, which beats the default, and explicit
/// settings are recorded.
#[test]
fn residency_settings_come_from_flags_then_config_then_defaults() {
    let workspace = Workspace::new();
    let provider = ScriptedGateway::replying(Wire::Omlx, vec![content("Hello.")]);
    let config = workspace.base.join("settings.json");
    workspace
        .files
        .write(
            &config,
            json!({
                "schema_version": "microgentic_config.v1",
                "provider": "omlx",
                "model": "test-model",
                "reasoning_effort": null,
                "standing_context_limit": 0.1,
                "guidance_fraction": 0.25,
            })
            .to_string(),
        )
        .unwrap();
    let run = |config: &std::path::Path, flags: &[&str]| -> Value {
        let config = config.display().to_string();
        let mut args = vec![
            "--config",
            config.as_str(),
            "run",
            "--prompt",
            "Hi",
            "--json",
        ];
        args.extend_from_slice(flags);
        let output = execute_input(microgentic(), &args, &provider, &workspace, b"");
        assert!(output.status.success(), "{}", stderr(&output));
        let summary: Value = summary(&output);
        let trace = trace_of(&summary);
        let ledger = workspace
            .trace_payloads(&trace, "llm.context_assembly.ledger")
            .remove(0);
        let recorded = workspace.trace_payloads(&trace, "context.residency.settings");
        // Explicit settings, from a flag or the configuration, are also
        // recorded once before the first ledger.
        let explicit =
            flags.iter().any(|flag| flag.starts_with("--")) || config.ends_with("settings.json");
        assert_eq!(recorded.len(), usize::from(explicit), "{recorded:?}");
        if explicit {
            assert_eq!(recorded[0], ledger["residency_settings"]);
        }
        ledger["residency_settings"].clone()
    };
    let settings = |limit: f64, fraction: f64| json!({"standing_context_limit": limit, "guidance_fraction": fraction});
    assert_eq!(run(&config, &[]), settings(0.1, 0.25));
    assert_eq!(
        run(&config, &["--standing-context-limit", "0.2"]),
        settings(0.2, 0.25)
    );
    let missing = workspace.base.join("missing.json");
    assert_eq!(run(&missing, &[]), settings(0.15, 0.125));
    assert_eq!(
        run(&missing, &["--guidance-fraction", "0.04"]),
        settings(0.15, 0.04)
    );
}

/// Benchmark runs keep no residency, but record explicit settings.
#[test]
fn benchmark_runs_record_explicit_residency_settings_only() {
    let workspace = Workspace::new();
    workspace
        .files
        .write(
            &workspace.config,
            json!({
                "schema_version": "microgentic_config.v1",
                "provider": "ollama", "model": "personal-model",
                "standing_context_limit": 0.7, "guidance_fraction": 0.6,
            })
            .to_string(),
        )
        .unwrap();
    workspace
        .files
        .write(
            workspace.config.with_file_name("AGENTS.md"),
            "PERSONAL-GUIDANCE",
        )
        .unwrap();
    workspace.write("AGENTS.md", "PROJECT-GUIDANCE");
    let contract = workspace.base.join("contract.json");
    workspace
        .files
        .write(
            &contract,
            json!({
                "profile": {"id": "terminal_work", "version": "terminal_work_profile.v1"},
                "guidance": "Finish.",
                "read_scope": ["./**"],
                "write_scope": ["./**"],
                "probes": [],
            })
            .to_string(),
        )
        .unwrap();
    for (flags, recorded) in [
        (&[][..], None),
        (
            &["--standing-context-limit", "0.2"][..],
            Some(json!({"standing_context_limit": 0.2, "guidance_fraction": 0.125})),
        ),
    ] {
        let provider = ScriptedGateway::replying(Wire::Omlx, vec![content("DONE")]);
        let experiment = workspace.base.display().to_string();
        let contract = contract.display().to_string();
        let trace_dir = workspace.base.join("bench-traces").display().to_string();
        let dir = workspace.project.display().to_string();
        let mut args = vec![
            "benchmark",
            "run",
            "--experiment",
            &experiment,
            "--contract",
            &contract,
            "--trace-dir",
            &trace_dir,
            "--provider",
            "omlx",
            "--dir",
            &dir,
            "--max-model-interactions",
            "2",
            "--max-iterations",
            "1",
        ];
        args.extend_from_slice(flags);
        let output = execute_input(
            microgentic(),
            &args,
            &provider,
            &workspace,
            b"PERSONAL-STDIN",
        );
        assert!(output.status.success(), "{}", stderr(&output));
        let summary: Value = summary(&output);
        let trace = trace_of(&summary);
        assert_eq!(
            workspace
                .trace_payloads(&trace, "context.residency.settings")
                .pop(),
            recorded
        );
        let requests = provider.requests();
        assert!(!requests.is_empty());
        for request in &requests {
            let messages = request["messages"].to_string();
            for personal in ["PERSONAL-GUIDANCE", "PROJECT-GUIDANCE", "PERSONAL-STDIN"] {
                assert!(!messages.contains(personal), "{request}");
            }
            assert_ne!(request["model"], "personal-model");
            assert!(!tool_names(request).contains(&"calculate".into()));
        }
        let ledger = workspace
            .trace_payloads(&trace, "llm.context_assembly.ledger")
            .remove(0);
        assert!(ledger.get("residency_settings").is_none());
        assert!(ledger.get("residency").is_none());
        assert!(
            provider.metadata_models().is_empty(),
            "benchmark mode asked for the window"
        );
    }
}

/// The content of the last tool message in a request.
pub fn last_tool_result(request: &Value) -> String {
    request["messages"]
        .as_array()
        .and_then(|messages| messages.iter().rev().find(|m| m["role"] == "tool"))
        .and_then(|message| message["content"].as_str())
        .unwrap_or_default()
        .to_owned()
}

/// Every user message's text, in order.
pub fn user_messages(request: &Value) -> Vec<String> {
    request["messages"]
        .as_array()
        .map(|messages| {
            messages
                .iter()
                .filter(|m| m["role"] == "user")
                .filter_map(|m| m["content"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

pub fn system_message(request: &Value) -> String {
    request["messages"][0]["content"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

pub fn tool_names(request: &Value) -> Vec<String> {
    request["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}
