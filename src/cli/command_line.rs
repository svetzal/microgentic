//! The command line's own decisions, in process: argument grammar, help,
//! intake validation, process status and setup's settings. Nothing here opens
//! a file, reads the environment, starts a process or needs a terminal.
use super::test_support::{
    Output, ScriptedGateway, Wire, Workspace, content, execute_input_result, microgentic,
};
use super::*;

fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
    let mut argv = vec!["microgentic"];
    argv.extend_from_slice(args);
    command_definition()
        .try_get_matches_from(argv)
        .and_then(|matches| Cli::from_arg_matches(&matches))
}

fn help(args: &[&str]) -> String {
    let Err(error) = parse(args) else {
        panic!("help is shown instead of a command")
    };
    assert_eq!(error.kind(), clap::error::ErrorKind::DisplayHelp);
    error.render().to_string()
}

/// Dispatch without a terminal; the error and anything written to stdout.
fn dispatch_without_terminal(args: &[&str]) -> (anyhow::Error, Vec<u8>) {
    let cli = parse(args).expect("the arguments parse");
    let mut stdout = Vec::new();
    let error = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(dispatch_cli(
            &crate::project_io::memory::MemoryProject::new().run_io(),
            cli,
            false,
            false,
            None,
            &mut stdout,
            &mut Vec::new(),
        ))
        .expect_err("the command fails");
    (error, stdout)
}

#[test]
fn missing_and_blank_prompts_are_usage_errors_with_status_two() {
    for (explicit, input, message) in [
        // Nothing on a closed stdin and no --prompt.
        (None, Some(""), "run requires a nonempty prompt"),
        // Blank stdin is no prompt either.
        (None, Some(" \n\n"), "run requires a nonempty prompt"),
        (None, None, "run requires a prompt"),
        (Some(""), None, "--prompt must not be empty"),
        (Some(" "), Some("reference"), "--prompt must not be empty"),
    ] {
        let error = prompt_text(explicit.map(Into::into), input.map(Into::into))
            .expect_err("a missing prompt is refused");
        assert!(format!("{error:#}").contains(message), "{error:#}");
        assert_eq!(error_status(&error, false), 2, "{message}");
        assert_eq!(error_status(&error, true), 1, "the legacy status is 1");
    }
}

#[test]
fn failures_without_an_outcome_end_with_status_one() {
    assert_eq!(error_status(&anyhow::anyhow!("disk full"), false), 1);
    let error = usage_error("--dir must name a project directory");
    assert_eq!(error_status(&error, false), 2);
}

#[test]
fn mismatched_contract_prompt_is_rejected_before_creating_the_trace_directory() {
    let workspace = Workspace::new();
    workspace.write(
        "contract.json",
        r#"{"guidance":"original prompt","probes":[]}"#,
    );
    let trace_dir = workspace.base.join("requested-traces");
    let gateway = ScriptedGateway::turns(Wire::Omlx, vec![]);

    let result = execute_input_result(
        microgentic(),
        &[
            "run",
            "--prompt",
            "changed prompt",
            "--experiment",
            workspace.project.to_str().unwrap(),
            "--contract",
            "contract.json",
            "--trace-dir",
            trace_dir.to_str().unwrap(),
            "--provider",
            gateway.wire().name(),
        ],
        &gateway,
        &workspace,
        b"",
    );

    let error = result
        .err()
        .expect("the mismatched prompt must be rejected");
    assert_eq!(
        format!("{error:#}"),
        "--prompt must exactly match --contract guidance; the contract is authoritative"
    );
    assert_eq!(error_status(&error, false), 1);
    assert!(
        !workspace.files.exists(&trace_dir),
        "the explicitly requested trace directory must remain absent: {}",
        trace_dir.display()
    );
    assert!(gateway.requests().is_empty());
    assert!(gateway.metadata_models().is_empty());
}

/// Run an everyday `run` with `args` on `stdin`, with one scripted reply.
fn everyday_run(args: &[&str], stdin: &[u8]) -> (Result<Output>, ScriptedGateway, Workspace) {
    let workspace = Workspace::new();
    let gateway = ScriptedGateway::replying(Wire::Omlx, vec![content("Hello.")]);
    let mut argv = vec!["run"];
    argv.extend_from_slice(args);
    let result = execute_input_result(microgentic(), &argv, &gateway, &workspace, stdin);
    (result, gateway, workspace)
}

/// The message a run that sent no request and left no trace stopped with.
fn refusal((result, gateway, workspace): (Result<Output>, ScriptedGateway, Workspace)) -> String {
    let error = result.err().expect("the run is refused");
    assert!(gateway.requests().is_empty());
    assert!(workspace.traces().is_empty());
    format!("{error:#}")
}

#[test]
fn a_successful_everyday_run_leaves_a_trace_where_state_is_kept() {
    let (result, gateway, workspace) = everyday_run(&[], b"Hello!");
    assert!(result.unwrap().status.success());
    assert_eq!(gateway.request_count(), 1);
    assert_eq!(workspace.traces().len(), 1);
}

#[test]
fn stdin_may_hold_one_mebibyte_and_no_more() {
    let limit = usize::try_from(MAX_STDIN_BYTES).unwrap();
    let (result, _, _) = everyday_run(&[], &vec![b'x'; limit]);
    assert!(result.unwrap().status.success());
    assert_eq!(
        refusal(everyday_run(&[], &vec![b'x'; limit + 1])),
        "stdin exceeds the 1 MiB input limit; supply a smaller prompt or reference"
    );
}

#[test]
fn stdin_that_is_not_utf8_is_refused() {
    let message = refusal(everyday_run(&[], b"caf\xe9"));
    assert!(message.starts_with("stdin must be UTF-8 text"), "{message}");
}

#[test]
fn a_terminal_on_stdin_is_not_a_prompt_and_not_reference_material() {
    let message = refusal(everyday_run(&[], b""));
    assert!(message.contains("run requires a prompt"), "{message}");
    let (result, gateway, _) = everyday_run(&["--prompt", "Hello!"], b"");
    assert!(result.unwrap().status.success());
    assert!(
        !gateway.requests()[0]
            .to_string()
            .contains("Reference material")
    );
}

#[test]
fn an_invalid_recovery_setting_is_refused_before_any_request_or_trace() {
    assert_eq!(
        refusal(everyday_run(&["--recovery-max-attempts", "2"], b"Hello!")),
        "recovery tuning requires --recover-requests; one-attempt capture is allowed independently"
    );
}

#[test]
fn malformed_run_arguments_are_refused_before_any_command_runs() {
    for (args, kind) in [
        (
            &["run", "positional"][..],
            clap::error::ErrorKind::UnknownArgument,
        ),
        (
            &["run", "--prompt", "one", "--prompt", "two"][..],
            clap::error::ErrorKind::ArgumentConflict,
        ),
    ] {
        let Err(error) = parse(args) else {
            panic!("{args:?} are refused")
        };
        assert_eq!(error.kind(), kind, "{args:?}");
        // clap exits with the usage status itself.
        assert_eq!(error.exit_code(), 2, "{args:?}");
    }
}

#[test]
fn the_conversation_without_a_terminal_points_at_run_and_exits_one() {
    let (error, stdout) = dispatch_without_terminal(&["--config", "/unused/config.json"]);
    let message = format!("{error:#}");
    assert!(message.contains("needs a terminal"), "{message}");
    assert!(message.contains("microgentic run"), "{message}");
    assert_eq!(error_status(&error, false), 1);
    assert!(stdout.is_empty());
}

#[test]
fn session_resume_without_a_terminal_points_at_the_listing() {
    let (error, stdout) = dispatch_without_terminal(&["session", "resume", "abc123"]);
    let message = format!("{error:#}");
    assert!(
        message.contains("session resume needs a terminal"),
        "{message}"
    );
    assert!(message.contains("session list --json"), "{message}");
    assert!(stdout.is_empty());
}

#[test]
fn benchmark_help_explains_isolated_file_intake() {
    let text = help(&["benchmark", "run", "--help"]);
    assert!(text.contains("--experiment <EXPERIMENT>"), "{text}");
    assert!(text.contains("--goal <GOAL>"), "{text}");
    assert!(
        text.contains("stdin, --config, and TUI history are ignored"),
        "{text}"
    );
    assert!(!text.contains("echo 'Hello!'"), "{text}");
}

#[test]
fn a_benchmark_refuses_a_prompt_before_reading_any_task_file() {
    let (error, stdout) =
        dispatch_without_terminal(&["benchmark", "run", "--experiment", ".", "--prompt", "hello"]);
    assert!(
        format!("{error:#}").contains("benchmark mode reads task files"),
        "{error:#}"
    );
    assert!(stdout.is_empty());
}

#[test]
fn run_help_explains_wire_attempts_with_examples() {
    let text = help(&["run", "--help"]);
    assert!(text.contains("Wire attempts"), "{text}");
    assert!(text.contains("Examples:"), "{text}");
}

#[test]
fn a_prompt_given_with_a_contract_must_be_its_guidance_word_for_word() {
    let contract = serde_json::json!({"guidance": "original prompt", "probes": []});
    assert!(require_contract_prompt("original prompt", &contract).is_ok());
    for prompt in ["changed prompt", "original prompt ", ""] {
        let error = require_contract_prompt(prompt, &contract).unwrap_err();
        assert!(
            error.to_string().contains("must exactly match"),
            "{prompt:?}"
        );
    }
    let without_guidance = serde_json::json!({"probes": []});
    assert!(require_contract_prompt("original prompt", &without_guidance).is_err());
}

#[test]
fn setup_keeps_a_default_effort_unset_and_a_new_provider_starts_from_its_defaults() {
    use crate::preferences::Preferences;
    let saved = Preferences {
        provider: Provider::Omlx,
        model: "saved-model".into(),
        reasoning_effort: Some("high".into()),
        ..Default::default()
    };
    let changed = configured(
        saved.clone(),
        Provider::Ollama,
        Some("test-model".into()),
        Some("default".into()),
    );
    assert_eq!(changed.provider, Provider::Ollama);
    assert_eq!(changed.model, "test-model");
    assert_eq!(
        changed.reasoning_effort, None,
        "default leaves effort unset"
    );

    let reset = configured(saved.clone(), Provider::Ollama, None, None);
    assert_eq!(reset.model, Provider::Ollama.default_model());
    assert_eq!(reset.reasoning_effort, None);

    let kept = configured(saved.clone(), Provider::Omlx, None, Some("low".into()));
    assert_eq!(
        kept.model, "saved-model",
        "the same provider keeps its model"
    );
    assert_eq!(kept.reasoning_effort.as_deref(), Some("low"));
}
