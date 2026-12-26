use super::{ShellCommandTool, disk_scope};
use serde_json::json;
use std::collections::HashMap;
use tokio::time::Duration;

#[tokio::test(start_paused = true)]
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
    // Paused time moves by itself only while no blocking task runs. This one
    // lasts until every writer is gone, so only the test moves time.
    let reader = tokio::task::spawn_blocking(move || {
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
    let running = tool.shell_effect(&args, declared);
    tokio::pin!(running);
    tokio::select! {
        biased;
        _ = &mut running => panic!("finished without time passing"),
        ready = ready_rx => assert_eq!(ready.unwrap(), "descendant-ready\n"),
    }
    tokio::time::advance(Duration::from_millis(999)).await;
    assert!(futures::poll!(&mut running).is_pending());
    assert!(!temp.path().join("late.txt").exists());
    tokio::time::advance(Duration::from_millis(1)).await;
    assert!(
        running
            .await
            .unwrap_err()
            .to_string()
            .contains("timed out after 1s")
    );
    // Release any survivor so a broken group kill fails on its marker
    // instead of leaving a test blocked on EOF.
    std::io::Write::write_all(&mut control_pipe, b"release\n").unwrap();
    assert_eq!(closed_rx.await.unwrap(), "");
    reader.await.unwrap();
    assert!(!temp.path().join("late.txt").exists());
}

#[tokio::test(start_paused = true)]
#[ignore = "integration: a real shell, named pipes and process groups"]
async fn timed_out_shell_command_kills_descendant_process_group() {
    assert_timeout_kills_descendants(None).await;
}
