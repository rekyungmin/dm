#![cfg(unix)]

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::tempdir;
use tungstenite::{Message, WebSocket};
use wait_timeout::ChildExt;

fn dm(root: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_dm"));
    cmd.current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("PATH", root)
        .env("DM_HOME", root.join("state"))
        .args(args);
    cmd
}

fn finish(mut child: Child) -> Output {
    if child
        .wait_timeout(Duration::from_secs(8))
        .unwrap()
        .is_none()
    {
        child.kill().unwrap();
        child.wait().unwrap();
        panic!("timed out waiting for dm run");
    }
    child.wait_with_output().unwrap()
}

fn output(cmd: &mut Command) -> Output {
    finish(
        cmd.stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    )
}

fn connect(root: &Path) -> String {
    let result = output(&mut dm(root, &["--json", "connect", "--name", "parent"]));
    assert!(result.status.success(), "{result:?}");
    let receipt: Value = serde_json::from_slice(&result.stdout).unwrap();
    receipt["id"].as_str().unwrap().to_owned()
}

#[test]
fn fresh_run_has_its_own_mailbox_and_resume_has_one_live_owner() {
    let root = tempdir().unwrap();
    let parent = connect(root.path());
    let (reader, writer) = UnixStream::pair().unwrap();
    reader
        .set_read_timeout(Some(Duration::from_secs(8)))
        .unwrap();
    let mut child = dm(
        root.path(),
        &[
            "run",
            "--name",
            "worker",
            "--",
            "/bin/sh",
            "-c",
            "echo \"$DM_SESSION_ID\"; IFS= read -r release",
        ],
    )
    .env("DM_SESSION_ID", &parent)
    .stdin(Stdio::piped())
    .stdout(Stdio::from(OwnedFd::from(writer)))
    .spawn()
    .unwrap();

    let mut id = String::new();
    BufReader::new(reader).read_line(&mut id).unwrap();
    let id = id.trim();
    assert!(!id.is_empty());
    assert_ne!(id, parent);

    let resume = [
        "run",
        "--resume",
        id,
        "--",
        "/bin/sh",
        "-c",
        "echo \"$DM_SESSION_ID\"",
    ];
    let overlap = output(&mut dm(root.path(), &resume));
    assert!(!overlap.status.success(), "{overlap:?}");
    child.stdin.take().unwrap().write_all(b"release\n").unwrap();
    assert!(finish(child).status.success());

    let restarted = output(&mut dm(root.path(), &resume));
    assert!(restarted.status.success(), "{restarted:?}");
    assert_eq!(String::from_utf8(restarted.stdout).unwrap().trim(), id);
}

#[test]
fn run_child_does_not_inherit_the_parent_orca_pane() {
    let root = tempdir().unwrap();
    let child = [
        "run",
        "--name",
        "worker",
        "--",
        env!("CARGO_BIN_EXE_dm"),
        "--json",
        "connect",
    ];
    let result = output(
        dm(root.path(), &child)
            .env("ORCA_TERMINAL_HANDLE", "term_parent")
            .env("ORCA_PANE_KEY", "tab:parent")
            .env("ORCA_AGENT_PANE", "tab:parent"),
    );
    assert!(result.status.success(), "{result:?}");
    let receipt: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(receipt["name"], "worker");
}

#[test]
fn launch_error_and_child_termination_release_the_mailbox() {
    let root = tempdir().unwrap();
    let id = connect(root.path());
    let missing = output(&mut dm(
        root.path(),
        &["run", "--resume", &id, "--", "./missing-program"],
    ));
    assert!(!missing.status.success());

    let crash = output(&mut dm(
        root.path(),
        &[
            "run",
            "--resume",
            &id,
            "--",
            "/bin/sh",
            "-c",
            "kill -KILL $$",
        ],
    ));
    assert!(!crash.status.success());

    let later = output(&mut dm(
        root.path(),
        &["run", "--resume", &id, "--", "/bin/sh", "-c", "exit 23"],
    ));
    assert_eq!(later.status.code(), Some(23), "{later:?}");
}

fn read_rpc(socket: &mut WebSocket<UnixStream>) -> Value {
    let frame = socket.read().unwrap();
    serde_json::from_str(frame.to_text().unwrap()).unwrap()
}

fn serve_thread(listener: &UnixListener) -> WebSocket<UnixStream> {
    let deadline = Instant::now() + Duration::from_secs(6);
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(err) if err.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(err) => panic!("Codex fixture did not receive a connection: {err}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(4)))
        .unwrap();
    let mut socket = tungstenite::accept(stream).unwrap();
    loop {
        let request = read_rpc(&mut socket);
        let method = request["method"].as_str().unwrap();
        let response = match method {
            "initialize" => json!({}),
            "initialized" => continue,
            "thread/read" => json!({"thread":{"id":"fixture-thread","status":{"type":"idle"}}}),
            other => panic!("unexpected Codex method {other}"),
        };
        socket
            .send(Message::text(
                json!({"id":request["id"],"result":response}).to_string(),
            ))
            .unwrap();
        if method == "thread/read" {
            return socket;
        }
    }
}

#[test]
fn interrupted_external_wake_keeps_the_question_without_dispatching_twice() {
    let root = tempfile::Builder::new()
        .prefix("dm-wake")
        .tempdir_in("/tmp")
        .unwrap();
    let sender = connect(root.path());
    let path = root.path().join("codex.sock");
    let listener = UnixListener::bind(&path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let connecting = dm(root.path(), &["--json", "connect", "--name", "receiver"])
        .env("CODEX_THREAD_ID", "fixture-thread")
        .env("DM_CODEX_SOCKET", &path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(serve_thread(&listener));
    let connected = finish(connecting);
    assert!(connected.status.success(), "{connected:?}");
    let connected: Value = serde_json::from_slice(&connected.stdout).unwrap();
    let recipient = connected["id"].as_str().unwrap();
    let args = [
        "--json",
        "ask",
        recipient,
        "did this arrive?",
        "--request-id",
        "interrupted-native-wake",
    ];

    let mut sending = dm(root.path(), &args)
        .env("DM_SESSION_ID", &sender)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let mut in_flight = serve_thread(&listener);
    let notice = read_rpc(&mut in_flight);
    assert_eq!(notice["method"], "turn/start");
    assert_eq!(notice["params"]["threadId"], "fixture-thread");
    sending.kill().unwrap();
    sending.wait().unwrap();
    drop(in_flight);

    let retry = output(dm(root.path(), &args).env("DM_SESSION_ID", &sender));
    assert!(retry.status.success(), "{retry:?}");
    let retry: Value = serde_json::from_slice(&retry.stdout).unwrap();
    assert_eq!(retry["notify_state"], "unknown");
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    let inbox = output(dm(root.path(), &["--json", "inbox"]).env("DM_SESSION_ID", recipient));
    let inbox: Value = serde_json::from_slice(&inbox.stdout).unwrap();
    let messages = inbox["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["id"], retry["id"]);
    let id = retry["id"].as_str().unwrap();
    let replied = output(
        dm(root.path(), &["reply", "--to-message", id, "received"]).env("DM_SESSION_ID", recipient),
    );
    assert!(replied.status.success(), "{replied:?}");
    let waited = output(
        dm(root.path(), &["--json", "wait", id, "--timeout", "0s"]).env("DM_SESSION_ID", sender),
    );
    assert!(waited.status.success(), "{waited:?}");
    let waited: Value = serde_json::from_slice(&waited.stdout).unwrap();
    assert_eq!(waited["questions"][0]["reply"]["body"], "received");
}
