#[path = "mailbox/lifecycle.rs"]
mod lifecycle;
#[path = "mailbox/storage.rs"]
mod storage;

use serde_json::Value;
use std::process::{Child, Command, Output, Stdio};
use std::sync::Barrier;
use std::thread;
use std::time::Duration;
use tempfile::TempDir;
use wait_timeout::ChildExt;

struct Mail {
    root: TempDir,
}

impl Mail {
    fn new() -> Self {
        Self {
            root: tempfile::tempdir().unwrap(),
        }
    }

    fn command(&self, session: Option<&str>, args: &[&str]) -> Command {
        let root = self.root.path();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_dm"));
        cmd.env_clear()
            .env("HOME", root)
            .env("PATH", root)
            .env("DM_HOME", root.join("state"))
            .env("SESSION_MAIL_HOME", root.join("state"))
            .env("XDG_STATE_HOME", root.join("xdg"))
            .current_dir(root);
        if let Some(id) = session {
            cmd.env("DM_SESSION_ID", id);
        }
        cmd.args(args).arg("--json");
        cmd
    }

    fn start(&self, session: Option<&str>, args: &[&str]) -> Child {
        self.command(session, args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    fn output(&self, session: Option<&str>, args: &[&str]) -> Output {
        finish(self.start(session, args), args)
    }

    fn ok(&self, session: Option<&str>, args: &[&str]) -> Value {
        let output = self.output(session, args);
        assert!(
            output.status.success(),
            "dm {args:?}: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn rejects(&self, session: Option<&str>, args: &[&str]) {
        let output = self.output(session, args);
        assert!(
            !output.status.success(),
            "dm {args:?} unexpectedly succeeded: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    fn connect(&self, name: &str) -> String {
        let value = self.ok(None, &["connect", "--name", name]);
        value
            .get("id")
            .or_else(|| value.get("address"))
            .and_then(Value::as_str)
            .unwrap()
            .to_owned()
    }
}

fn finish(mut child: Child, args: &[&str]) -> Output {
    if child
        .wait_timeout(Duration::from_secs(10))
        .unwrap()
        .is_none()
    {
        child.kill().unwrap();
        let _ = child.wait();
        panic!("dm {args:?} timed out");
    }
    child.wait_with_output().unwrap()
}

fn id(value: &Value) -> &str {
    value["id"].as_str().unwrap()
}

fn messages(value: &Value) -> &Vec<Value> {
    value["messages"].as_array().unwrap()
}

fn cursor(value: &Value) -> String {
    match &value["next_cursor"] {
        Value::String(cursor) => cursor.clone(),
        Value::Number(cursor) => cursor.to_string(),
        other => panic!("expected a next_cursor, got {other}"),
    }
}

#[test]
fn fresh_generic_processes_exchange_four_messages_and_resume_the_conversation() {
    let dm = Mail::new();
    let planner = dm.connect("planner");
    let reviewer = dm.connect("reviewer");
    let bystander = dm.connect("bystander");
    assert_ne!(planner, reviewer);

    let visible = dm.ok(Some(&planner), &["list"]);
    let names: Vec<_> = visible["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["name"].as_str())
        .collect();
    assert!(names.contains(&"reviewer"));
    assert!(!names.contains(&"planner"));

    let question = dm.ok(
        None,
        &[
            "--session",
            &planner,
            "ask",
            "reviewer",
            "Is the retry safe?",
        ],
    );
    let conversation = question["conversation_id"].as_str().unwrap();
    dm.rejects(Some(&planner), &["wait", id(&question), "--timeout", "0s"]);
    dm.rejects(
        Some(&bystander),
        &["reply", "--to-message", id(&question), "not my message"],
    );

    let reply = dm.ok(Some(&reviewer), &["reply", "Yes, including a restart."]);
    assert_eq!(reply["reply_to"], id(&question));
    let repeated = dm.ok(
        Some(&reviewer),
        &[
            "reply",
            "--to-message",
            id(&question),
            "Yes, including a restart.",
        ],
    );
    assert_eq!(id(&repeated), id(&reply));
    dm.rejects(
        Some(&reviewer),
        &["reply", "--to-message", id(&question), "different answer"],
    );
    let waited = dm.ok(Some(&planner), &["wait", id(&question), "--timeout", "0s"]);
    assert_eq!(
        waited["questions"][0]["reply"]["body"],
        "Yes, including a restart."
    );

    let follow_up = dm.ok(
        Some(&planner),
        &["reply", "--to-message", id(&reply), "And after a timeout?"],
    );
    let final_reply = dm.ok(
        Some(&reviewer),
        &["reply", "--to-message", id(&follow_up), "Also covered."],
    );
    for message in [&reply, &follow_up, &final_reply] {
        assert_eq!(message["conversation_id"], conversation);
    }
    assert_eq!(final_reply["reply_to"], id(&follow_up));
    let status = dm.ok(Some(&planner), &["status", id(&follow_up)]);
    assert_eq!(status["reply"]["body"], "Also covered.");
    let note = dm.ok(
        Some(&planner),
        &["send", "reviewer", "Thanks", "--in", conversation],
    );
    assert_eq!(note["conversation_id"], conversation);
    dm.rejects(
        Some(&planner),
        &[
            "send",
            "bystander",
            "not this conversation",
            "--in",
            conversation,
        ],
    );
    dm.rejects(
        Some(&bystander),
        &["ask", "reviewer", "new participant", "--in", conversation],
    );
}

#[test]
fn concurrent_request_replays_survive_a_new_ambiguous_name() {
    let dm = Mail::new();
    let sender = dm.connect("sender");
    let first_peer = dm.connect("duplicate name");
    let args = [
        "ask",
        "duplicate name",
        "same body",
        "--request-id",
        "job-17",
    ];
    let barrier = Barrier::new(6);
    let results = thread::scope(|threads| {
        let handles: Vec<_> = (0..6)
            .map(|_| {
                threads.spawn(|| {
                    barrier.wait();
                    dm.ok(Some(&sender), &args)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert!(results.iter().all(|message| id(message) == id(&results[0])));

    let second_peer = dm.connect("duplicate name");
    let replay = dm.ok(Some(&sender), &args);
    assert_eq!(id(&replay), id(&results[0]));
    dm.rejects(
        Some(&sender),
        &[
            "ask",
            "duplicate name",
            "edited body",
            "--request-id",
            "job-17",
        ],
    );
    dm.rejects(Some(&sender), &["ask", "duplicate name", "fresh request"]);
    assert_eq!(messages(&dm.ok(Some(&first_peer), &["inbox"])).len(), 1);
    assert!(messages(&dm.ok(Some(&second_peer), &["inbox"])).is_empty());
}

#[test]
fn receiving_is_ordered_and_manual_cursors_leave_the_default_read_position_alone() {
    let dm = Mail::new();
    let author = dm.connect("author");
    let reader = dm.connect("reader");
    let questions: Vec<_> = ["first", "second", "third"]
        .iter()
        .map(|body| dm.ok(Some(&author), &["ask", "reader", body]))
        .collect();
    let listing = dm.ok(Some(&reader), &["inbox"]);
    assert_eq!(messages(&listing).len(), 3);
    let first = dm.ok(Some(&reader), &["inbox", "--wait", "--limit", "1"]);
    assert_eq!(id(&messages(&first)[0]), id(&questions[0]));
    let after_first = cursor(&first);

    let second = dm.ok(
        Some(&reader),
        &["receive", "--after", &after_first, "--limit", "1"],
    );
    assert_eq!(id(&messages(&second)[0]), id(&questions[1]));
    let repeated = dm.ok(
        Some(&reader),
        &["inbox", "--after", &after_first, "--limit", "1"],
    );
    assert_eq!(id(&messages(&repeated)[0]), id(&questions[1]));
    assert_eq!(cursor(&repeated), cursor(&second));
    let after_second = cursor(&second);

    let rest = dm.ok(Some(&reader), &["inbox", "--wait", "--limit", "2"]);
    let ids: Vec<_> = messages(&rest).iter().map(id).collect();
    assert_eq!(ids, [id(&questions[1]), id(&questions[2])]);
    let third = dm.ok(
        Some(&reader),
        &["inbox", "--after", &after_second, "--limit", "1"],
    );
    assert_eq!(id(&messages(&third)[0]), id(&questions[2]));
    let pending = dm.ok(Some(&reader), &["inbox", "--pending"]);
    assert_eq!(messages(&pending).len(), 3);
    dm.rejects(Some(&reader), &["reply", "ambiguous"]);
}

#[cfg(unix)]
#[test]
fn a_broken_output_pipe_does_not_acknowledge_a_received_message() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    let dm = Mail::new();
    let writer = dm.connect("writer");
    let reader = dm.connect("reader");
    let message = dm.ok(Some(&writer), &["send", "reader", "retain until printed"]);
    let (output, abandoned) = UnixStream::pair().unwrap();
    drop(abandoned);
    let args = ["inbox", "--wait", "--limit", "1"];
    let child = dm
        .command(Some(&reader), &args)
        .stdout(Stdio::from(OwnedFd::from(output)))
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    finish(child, &args);
    let retry = dm.ok(Some(&reader), &["inbox", "--wait", "--limit", "1"]);
    assert_eq!(id(&messages(&retry)[0]), id(&message));
}

#[test]
fn a_waiting_receiver_and_asker_wake_up_in_independent_processes() {
    let dm = Mail::new();
    let asker = dm.connect("asker");
    let receiver = dm.connect("receiver");
    let read_args = ["inbox", "--wait", "--limit", "1"];
    let mut read = dm.start(Some(&receiver), &read_args);
    thread::sleep(Duration::from_millis(100));
    assert!(
        read.try_wait().unwrap().is_none(),
        "an empty inbox waiter exited"
    );

    let ask_args = ["ask", "receiver", "answer me", "--wait", "6s"];
    let ask = dm.start(Some(&asker), &ask_args);
    let received = finish(read, &read_args);
    assert!(
        received.status.success(),
        "{}",
        String::from_utf8_lossy(&received.stderr)
    );
    let inbox: Value = serde_json::from_slice(&received.stdout).unwrap();
    let question = &messages(&inbox)[0];
    assert_eq!(question["body"], "answer me");
    dm.ok(
        Some(&receiver),
        &["reply", "--to-message", id(question), "awake"],
    );
    let result = finish(ask, &ask_args);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let answer: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(answer["questions"][0]["reply"]["body"], "awake");
}

#[cfg(unix)]
#[test]
fn retry_recovers_after_precommit_death_and_after_a_lost_submission_receipt() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    let dm = Mail::new();
    let author = dm.connect("author");
    let reader = dm.connect("reader");
    let args = [
        "ask",
        "reader",
        "exactly one question",
        "--request-id",
        "recoverable job",
    ];
    let db = rusqlite::Connection::open(dm.root.path().join("state/mail.sqlite3")).unwrap();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    let mut blocked = dm.start(Some(&author), &args);
    thread::sleep(Duration::from_millis(60));
    assert!(blocked.try_wait().unwrap().is_none());
    blocked.kill().unwrap();
    blocked.wait().unwrap();
    db.execute_batch("ROLLBACK").unwrap();
    assert!(messages(&dm.ok(Some(&reader), &["inbox"])).is_empty());

    let (output, abandoned) = UnixStream::pair().unwrap();
    drop(abandoned);
    let no_receipt = dm
        .command(Some(&author), &args)
        .stdout(Stdio::from(OwnedFd::from(output)))
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    finish(no_receipt, &args);
    let already_saved = dm.ok(Some(&reader), &["inbox"]);
    assert_eq!(messages(&already_saved).len(), 1);
    let retry = dm.ok(Some(&author), &args);
    assert_eq!(id(&retry), id(&messages(&already_saved)[0]));
    assert_eq!(messages(&dm.ok(Some(&reader), &["inbox"])).len(), 1);
}

#[test]
fn simultaneous_first_connections_create_distinct_mailboxes() {
    let dm = Mail::new();
    let barrier = Barrier::new(8);
    let sessions = thread::scope(|threads| {
        let handles: Vec<_> = (0..8)
            .map(|n| {
                let name = format!("worker-{n}");
                let barrier = &barrier;
                let dm = &dm;
                threads.spawn(move || {
                    barrier.wait();
                    dm.connect(&name)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|child| child.join().unwrap())
            .collect::<Vec<_>>()
    });
    let unique: std::collections::HashSet<_> = sessions.iter().collect();
    assert_eq!(unique.len(), 8);
    let list = dm.ok(Some(&sessions[0]), &["list"]);
    assert_eq!(list["sessions"].as_array().unwrap().len(), 7);
}

#[test]
fn a_filtered_pending_read_does_not_skip_an_earlier_notification() {
    let dm = Mail::new();
    let author = dm.connect("author");
    let reader = dm.connect("reader");
    let notice = dm.ok(Some(&author), &["send", "reader", "a notification"]);
    let question = dm.ok(Some(&author), &["ask", "reader", "a question"]);
    let filtered = dm.output(
        Some(&reader),
        &[
            "inbox",
            "--pending",
            "--wait",
            "--limit",
            "1",
            "--timeout",
            "2s",
        ],
    );
    if filtered.status.success() {
        let document: Value = serde_json::from_slice(&filtered.stdout).unwrap();
        assert_eq!(id(&messages(&document)[0]), id(&question));
    }
    let all_kinds = dm.ok(
        Some(&reader),
        &["inbox", "--wait", "--limit", "1", "--timeout", "1s"],
    );
    assert_eq!(id(&messages(&all_kinds)[0]), id(&notice));
}

#[cfg(unix)]
#[test]
fn a_second_live_claude_socket_cannot_read_the_first_instances_inbox() {
    use std::os::unix::net::UnixListener;

    let dm = Mail::new();
    let first_path = dm.root.path().join("a.sock");
    let second_path = dm.root.path().join("b.sock");
    let _first_listener = UnixListener::bind(&first_path).unwrap();
    let _second_listener = UnixListener::bind(&second_path).unwrap();
    let identity = "66cb6d51-1269-4544-ba26-247bed4e65ee";
    let run = |session: Option<&str>, socket: &std::path::Path, args: &[&str]| {
        let mut cmd = dm.command(session, args);
        cmd.env("CLAUDE_CODE_SESSION_ID", identity)
            .env("CLAUDE_CODE_MESSAGING_SOCKET", socket)
            .env("DM_NO_DISCOVERY", "1")
            .output()
            .unwrap()
    };
    let connected = run(None, &first_path, &["connect", "--name", "first Claude"]);
    assert!(
        connected.status.success(),
        "{}",
        String::from_utf8_lossy(&connected.stdout)
    );
    let first: Value = serde_json::from_slice(&connected.stdout).unwrap();
    let sender = dm.connect("sender");
    let question = dm.ok(
        Some(&sender),
        &["ask", id(&first), "for the original Claude only"],
    );

    for inherited in [None, Some(id(&first))] {
        let other = run(inherited, &second_path, &["inbox"]);
        assert!(
            !other.status.success(),
            "the other live socket received {}",
            String::from_utf8_lossy(&other.stdout)
        );
        assert!(!String::from_utf8_lossy(&other.stdout).contains("for the original Claude only"));
    }
    let valid = run(None, &first_path, &["inbox"]);
    assert!(valid.status.success());
    let original: Value = serde_json::from_slice(&valid.stdout).unwrap();
    assert_eq!(id(&messages(&original)[0]), id(&question));
}

#[test]
fn a_key_accepted_on_a_duplicate_direct_reply_cannot_authorize_another_message() {
    let dm = Mail::new();
    let asker = dm.connect("asker");
    let reviewer = dm.connect("reviewer");
    let q = dm.ok(Some(&asker), &["ask", "reviewer", "request"]);
    let original = dm.ok(
        Some(&reviewer),
        &["reply", "--to-message", id(&q), "answer"],
    );
    let duplicate = dm.output(
        Some(&reviewer),
        &[
            "reply",
            "--to-message",
            id(&q),
            "answer",
            "--request-id",
            "retry-key",
        ],
    );
    if duplicate.status.success() {
        let record: Value = serde_json::from_slice(&duplicate.stdout).unwrap();
        assert_eq!(id(&record), id(&original));
        dm.rejects(
            Some(&reviewer),
            &[
                "send",
                "asker",
                "different operation",
                "--request-id",
                "retry-key",
            ],
        );
    }
    assert_eq!(
        dm.ok(Some(&asker), &["status", id(&q)])["reply"]["id"],
        id(&original)
    );
}

#[cfg(unix)]
#[test]
fn an_inherited_mailbox_cannot_move_a_live_codex_thread_to_another_server() {
    use serde_json::json;
    use std::io::ErrorKind;
    use std::os::unix::net::UnixListener;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct Shutdown(Arc<AtomicBool>);
    impl Drop for Shutdown {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let dm = Mail::new();
    let paths = [
        dm.root.path().join("codex-a"),
        dm.root.path().join("codex-b"),
    ];
    let calls = [AtomicUsize::new(0), AtomicUsize::new(0)];
    thread::scope(|threads| {
        let stopping = Arc::new(AtomicBool::new(false));
        let _shutdown = Shutdown(Arc::clone(&stopping));
        for (path, count) in paths.iter().zip(calls.iter()) {
            let listener = UnixListener::bind(path).unwrap();
            listener.set_nonblocking(true).unwrap();
            let stopping = Arc::clone(&stopping);
            threads.spawn(move || {
                while !stopping.load(Ordering::SeqCst) {
                    let stream = match listener.accept() {
                        Ok((stream, _)) => stream,
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(3));
                            continue;
                        }
                        Err(e) => panic!("mock Codex socket: {e}"),
                    };
                    stream.set_nonblocking(false).unwrap();
                    stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                    let Ok(mut rpc) = tungstenite::accept(stream) else { continue };
                    while let Ok(tungstenite::Message::Text(raw)) = rpc.read() {
                        let request: Value = serde_json::from_str(&raw).unwrap();
                        let Some(id) = request.get("id") else {continue};
                        let result = match request["method"].as_str().unwrap() {
                            "thread/read" => json!({"thread":{"id":"same-thread","name":"worker","cwd":"/work","status":{"type":"idle"}}}),
                            "turn/start" => {count.fetch_add(1, Ordering::SeqCst); json!({"turn":{"id":"mock"}})}
                            "initialize" => json!({}),
                            method => panic!("unexpected Codex RPC method {method}"),
                        };
                        if rpc.send(tungstenite::Message::text(json!({"id":id,"result":result}).to_string())).is_err() {break}
                    }
                }
            });
        }
        let codex = |path: &Path, inherited: Option<&str>, args: &[&str]| {
            let mut cmd = dm.command(inherited, args);
            cmd.env("CODEX_THREAD_ID", "same-thread")
                .env("DM_CODEX_SOCKET", path)
                .env("DM_NO_DISCOVERY", "1");
            if let Some(mailbox) = inherited {
                cmd.env("DM_RUN_SESSION_ID", mailbox);
            }
            cmd.output().unwrap()
        };
        let connected = codex(&paths[0], None, &["connect", "--name", "first Codex"]);
        assert!(
            connected.status.success(),
            "{}",
            String::from_utf8_lossy(&connected.stdout)
        );
        let first: Value = serde_json::from_slice(&connected.stdout).unwrap();
        let writer = dm.connect("writer");
        dm.ok(
            Some(&writer),
            &["send", id(&first), "only the first server should see this"],
        );
        let other = codex(&paths[1], Some(id(&first)), &["inbox"]);
        assert!(
            !String::from_utf8_lossy(&other.stdout)
                .contains("only the first server should see this")
        );
        dm.ok(
            Some(&writer),
            &["send", id(&first), "still addressed to the first server"],
        );
        assert_eq!(calls[0].load(Ordering::SeqCst), 2);
        assert_eq!(calls[1].load(Ordering::SeqCst), 0);
    });
}

#[cfg(unix)]
#[test]
fn resuming_a_run_tracks_the_launched_process_instead_of_its_descriptors_or_helpers() {
    use std::fs;
    use std::time::Instant;

    let dm = Mail::new();
    let root = dm.root.path();
    let owner_gate = root.join("hold-owner");
    let helper_gate = root.join("hold-helper");
    fs::write(&owner_gate, "").unwrap();
    fs::write(&helper_gate, "").unwrap();
    let args = [
        "--json",
        "run",
        "--name",
        "owner",
        "--",
        "/bin/sh",
        "-c",
        r#"exec 3>&- 4>&- 5>&- 6>&- 7>&- 8>&- 9>&-
           printf '%s' "$DM_SESSION_ID" > owner-id
           while [ -f hold-owner ]; do /bin/sleep 0.03; done"#,
    ];
    let mut owner = dm.start(None, &args);
    let deadline = Instant::now() + Duration::from_secs(5);
    let owner_id = loop {
        if let Ok(id) = fs::read_to_string(root.join("owner-id"))
            && !id.is_empty()
        {
            break id;
        }
        assert!(
            owner.try_wait().unwrap().is_none(),
            "launched program exited before registering"
        );
        assert!(
            Instant::now() < deadline,
            "launched program did not register"
        );
        thread::sleep(Duration::from_millis(10));
    };

    let resume = [
        "--json", "run", "--resume", &owner_id, "--", "/bin/sh", "-c", "exit 0",
    ];
    let busy = dm.output(None, &resume);
    fs::remove_file(owner_gate).unwrap();
    assert!(finish(owner, &args).status.success());
    assert!(
        !busy.status.success(),
        "a live owner that closed inherited descriptors was replaced"
    );

    let helper = dm.output(
        None,
        &[
            "--json",
            "run",
            "--resume",
            &owner_id,
            "--",
            "/bin/sh",
            "-c",
            "(while [ -f hold-helper ]; do /bin/sleep 0.03; done) </dev/null >/dev/null 2>&1 &",
        ],
    );
    let resumed = dm.output(None, &resume);
    fs::remove_file(helper_gate).unwrap();
    assert!(helper.status.success());
    assert!(
        resumed.status.success(),
        "an exited owner's background helper blocked resuming: {}",
        String::from_utf8_lossy(&resumed.stdout)
    );
}

#[cfg(unix)]
#[test]
fn clearing_a_wrapped_claude_keeps_the_two_inboxes_separate_on_the_same_socket() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;

    let dm = Mail::new();
    let socket = dm.root.path().join("wrapped-claude.sock");
    let _listener = UnixListener::bind(&socket).unwrap();
    let wrapper_args = [
        "run",
        "--name",
        "wrapped Claude",
        "--",
        "/bin/sh",
        "-c",
        r#"printf '%s %s\n' "$DM_SESSION_ID" "$DM_RUN_SESSION_ID"; read -r release || :"#,
    ];
    let mut wrapper = dm
        .command(None, &wrapper_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut env_line = String::new();
    BufReader::new(wrapper.stdout.take().unwrap())
        .read_line(&mut env_line)
        .unwrap();
    let inherited: Vec<_> = env_line.split_whitespace().collect();
    assert_eq!(inherited.len(), 2);
    let (wrapper_id, run_id) = (inherited[0], inherited[1]);
    assert_eq!(wrapper_id, run_id);

    let before = "6fbc366f-05c2-43c7-a455-5efea6fd91c4";
    let after = "98362aef-301d-4125-ac33-b63e2244d0af";
    let invoke = |session_id: &str, args: &[&str], source: Option<&str>| {
        let mut cmd = dm.command(Some(wrapper_id), args);
        cmd.env("DM_RUN_SESSION_ID", run_id)
            .env("CLAUDE_CODE_SESSION_ID", session_id)
            .env("CLAUDE_CODE_MESSAGING_SOCKET", &socket)
            .env("DM_NO_DISCOVERY", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if source.is_some() {
            cmd.stdin(Stdio::piped());
        }
        let mut child = cmd.spawn().unwrap();
        if let Some(source) = source {
            let hook = serde_json::json!({
                "source": source, "session_id": session_id, "cwd": dm.root.path()
            });
            serde_json::to_writer(child.stdin.take().unwrap(), &hook).unwrap();
        }
        let output = finish(child, args);
        assert!(
            output.status.success(),
            "dm {args:?}: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };

    assert!(invoke(before, &["connect", "--hook"], Some("startup")).is_empty());
    let sender = dm.connect("writer");
    let original_address = format!("claude/{before}");
    let new_address = format!("claude/{after}");
    let original = dm.ok(
        Some(&sender),
        &[
            "ask",
            &original_address,
            "question for the original session",
        ],
    );
    assert_eq!(original["recipient"], wrapper_id);
    let initial: Value = serde_json::from_slice(&invoke(before, &["inbox"], None)).unwrap();
    assert_eq!(id(&messages(&initial)[0]), id(&original));

    assert!(invoke(after, &["connect", "--hook"], Some("clear")).is_empty());
    let cleared: Value = serde_json::from_slice(&invoke(after, &["inbox"], None)).unwrap();
    assert!(
        messages(&cleared).is_empty(),
        "the new session inherited old messages: {cleared}"
    );

    let old_again = dm.ok(
        Some(&sender),
        &["send", &original_address, "still for the original session"],
    );
    let new = dm.ok(
        Some(&sender),
        &["ask", &new_address, "for the cleared session"],
    );
    assert_eq!(old_again["recipient"], wrapper_id);
    assert_ne!(new["recipient"], wrapper_id);

    let fresh: Value = serde_json::from_slice(&invoke(after, &["inbox"], None)).unwrap();
    assert_eq!(
        messages(&fresh).iter().map(id).collect::<Vec<_>>(),
        [id(&new)]
    );
    let original_box: Value =
        serde_json::from_slice(&invoke(after, &["--session", wrapper_id, "inbox"], None)).unwrap();
    assert_eq!(
        messages(&original_box).iter().map(id).collect::<Vec<_>>(),
        [id(&original), id(&old_again)]
    );
    let direct: Value = serde_json::from_slice(&invoke(
        after,
        &[
            "reply",
            "--to-message",
            id(&new),
            "acknowledged after clear",
        ],
        None,
    ))
    .unwrap();
    assert_eq!(direct["sender"], new["recipient"]);
    assert_eq!(direct["reply_to"], id(&new));

    drop(wrapper.stdin.take());
    assert!(finish(wrapper, &wrapper_args).status.success());
}
