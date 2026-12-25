use super::{ShellCommandTool, disk_scope};
use serde_json::json;
use std::{collections::HashMap, sync::Arc};
use tokio::time::Duration;

#[tokio::test]
#[ignore = "integration: a real shell, named pipes and process groups"]
async fn timed_out_declared_probe_kills_descendant_process_group() {
    assert_timeout_kills_descendants(Some("timeout-probe")).await;
}

async fn assert_timeout_kills_descendants(declared: Option<&str>) {
    use std::io::{BufRead, Read};
    let temp = tempfile::tempdir().unwrap();
    for name in ["events", "control"] {
        assert!(
            std::process::Command::new("mkfifo")
                .arg(temp.path().join(name))
                .status()
                .unwrap()
                .success()
        );
    }
    let mut control_pipe = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(temp.path().join("control"))
        .unwrap();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
    let events = temp.path().join("events");
    let reader = std::thread::spawn(move || {
        let mut input = std::io::BufReader::new(std::fs::File::open(events).unwrap());
        let mut ready = String::new();
        input.read_line(&mut ready).unwrap();
        ready_tx.send(ready).unwrap();
        let mut tail = String::new();
        input.read_to_string(&mut tail).unwrap();
        closed_tx.send(tail).unwrap();
    });
    let tool = ShellCommandTool {
        scope: disk_scope(&temp),
    };
    let args = HashMap::from([
        (
            "command".to_string(),
            json!(
                "(exec 3>events; printf 'descendant-ready\n' >&3; read -r release < control; printf late > late.txt) & wait"
            ),
        ),
        ("timeout_secs".to_string(), json!(1)),
    ]);
    let clock = Arc::new(crate::test_clock::Clock::default());
    crate::test_clock::ACTIVE
        .scope(clock.clone(), async {
            let control = async {
                assert_eq!(ready_rx.await.unwrap(), "descendant-ready\n");
                assert_eq!(clock.requested(), [Duration::from_secs(1)]);
                clock.advance(Duration::from_millis(999));
                tokio::task::yield_now().await;
                assert!(!temp.path().join("late.txt").exists());
                clock.advance(Duration::from_millis(1));
            };
            let (result, ()) = tokio::join!(tool.shell_effect(&args, declared), control);
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("timed out after 1s")
            );
        })
        .await;
    // Release any survivor so a broken group kill fails on its marker
    // instead of leaving a test blocked on EOF.
    std::io::Write::write_all(&mut control_pipe, b"release\n").unwrap();
    assert_eq!(closed_rx.await.unwrap(), "");
    reader.join().unwrap();
    assert!(!temp.path().join("late.txt").exists());
}

#[tokio::test]
#[ignore = "integration: a real shell, named pipes and process groups"]
async fn timed_out_shell_command_kills_descendant_process_group() {
    assert_timeout_kills_descendants(None).await;
}
