//! Integration suite: the real executable's exit status and configuration
//! file. It starts processes and writes temporary files, so it runs every
//! night and before each release, never in the build gates. To run just this
//! suite:
//!
//! `cargo test --all-features --test microgentic_cli -- --ignored`
//!
//! The decisions behind these results are proved in process by
//! `cli::command_line`; this suite checks that the executable wires them up.
use std::io::Write;
use std::process::{Command, Output, Stdio};

fn microgentic(args: &[&str], config: &std::path::Path, stdin: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_microgentic"))
        .arg("--config")
        .arg(config)
        .args(args)
        // A provider is never reached; an unroutable host proves it.
        .env("OMLX_HOST", "http://127.0.0.1:1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
#[ignore = "integration: starts the microgentic executable"]
fn failures_end_with_their_status_and_never_reach_a_provider() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("config.json");
    let file = temp.path().join("not-a-directory");
    std::fs::write(&file, "x").unwrap();
    let file = file.display().to_string();
    for (args, stdin, status, message) in [
        (vec!["run"], "", 2, "run requires a nonempty prompt"),
        (
            vec!["run", "--prompt", ""],
            "",
            2,
            "--prompt must not be empty",
        ),
        (vec!["run"], " \n\n", 2, "run requires a nonempty prompt"),
        (
            vec!["run", "--prompt", "Hi", "--dir", &file],
            "",
            2,
            "--dir must name a project directory",
        ),
        (vec!["run", "positional"], "", 2, "unexpected argument"),
        // Without a terminal there is no conversation to hold.
        (vec![], "", 1, "microgentic run"),
    ] {
        let output = microgentic(&args, &config, stdin.as_bytes());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(status), "{args:?}: {stderr}");
        assert!(stderr.contains(message), "{args:?}: {stderr}");
        assert!(!stderr.contains("Connection refused"), "{args:?}: {stderr}");
        assert!(output.stdout.is_empty(), "{args:?}");
    }
    assert!(!config.exists(), "a failed command wrote the configuration");
}

#[test]
#[ignore = "integration: starts the microgentic executable and writes its configuration file"]
fn setup_previews_before_saving() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("nested/config.json");
    let args = [
        "setup",
        "--provider",
        "ollama",
        "--model",
        "test-model",
        "--reasoning-effort",
        "default",
        "--json",
    ];
    let preview = microgentic(&args, &config, b"");
    assert!(preview.status.success());
    assert!(!config.exists(), "a preview saved the configuration");
    let mut apply = args.to_vec();
    apply.push("--apply");
    assert!(microgentic(&apply, &config, b"").status.success());
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(config).unwrap()).unwrap();
    assert!(saved["reasoning_effort"].is_null());
    assert_eq!(saved["model"], "test-model");
}
