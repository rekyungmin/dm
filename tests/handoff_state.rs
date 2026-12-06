#![cfg(unix)]

use rusqlite::Connection;
use serde_json::{Value, json};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use tempfile::TempDir;
use uuid::Uuid;

const SOURCE: &str = "af07af93-ffb6-4125-aef2-c12bf118042e";
const DEST: &str = "7acc147d-533f-43cf-9512-04b5280ca841";
const FORK: &str = "1628ac77-189b-4c7f-ad35-afd41ed5ec47";
const FIRST: &str = "Resume the refund review without issuing any payments.";
const TASK: &str = "Check the queue state and report.";
const CODEX_PROFILE: &str = "Codex user's profile";

#[derive(Default)]
struct Codex {
    starts: usize,
    name: Option<String>,
    queued: Vec<Value>,
    turns: Vec<Value>,
    lose_start: bool,
    lose_name: bool,
    lose_delivery: bool,
}

impl Codex {
    fn reply(&mut self, request: &Value, cwd: &Path) -> Option<Value> {
        let p = &request["params"];
        let info =
            |id: &str| json!({"id": id, "cwd":cwd, "status":{"type":"idle"}, "name":self.name});
        let result = match request["method"].as_str().unwrap() {
            "initialize" => json!({}),
            "thread/start" => {
                self.starts += 1;
                assert_eq!(Path::new(p["cwd"].as_str().unwrap()), cwd);
                if std::mem::take(&mut self.lose_start) {
                    return None;
                }
                json!({"thread": info(DEST)})
            }
            "thread/name/set" => {
                assert_eq!(p["threadId"], DEST);
                self.name = Some(p["name"].as_str().unwrap().to_owned());
                if std::mem::take(&mut self.lose_name) {
                    return None;
                }
                json!({})
            }
            "thread/read" => json!({"thread":info(p["threadId"].as_str().unwrap())}),
            "thread/list" => json!({"data": [], "nextCursor":null}),
            "thread/turns/list" => json!({"data": self.turns, "nextCursor":null}),
            "thread/queue/list" => json!({"data":self.queued, "nextCursor":null}),
            "thread/queue/add" => {
                let item = json!({"id":format!("submission-{}",self.queued.len()), "clientUserMessageId":p["clientUserMessageId"],"input":p["input"]});
                self.queued.push(item.clone());
                if std::mem::take(&mut self.lose_delivery) {
                    return None;
                }
                json!({"queuedSubmission":item})
            }
            method => panic!("unexpected mock Codex method {method}"),
        };
        Some(json!({"id": request["id"], "result": result}))
    }
}

struct Fixture {
    root: TempDir,
    work: PathBuf,
    cwd: PathBuf,
    profile: PathBuf,
    transcript: PathBuf,
    socket: PathBuf,
    codex: Arc<Mutex<Codex>>,
    stop: Arc<AtomicBool>,
    server: Option<thread::JoinHandle<()>>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(server) = self.server.take() {
            let result = server.join();
            if !thread::panicking() {
                result.unwrap();
            }
        }
    }
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().canonicalize().unwrap().join("refund's project");
        let cwd = work.join("src");
        let profile = root.path().join("claude profile");
        let projects = profile.join("projects/test");
        fs::create_dir_all(&projects).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir(root.path().join(CODEX_PROFILE)).unwrap();
        let transcript = projects.join(format!("{SOURCE}.jsonl"));
        let socket = root.path().join("codex.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let codex = Arc::new(Mutex::new(Codex::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let server = {
            let stop = Arc::clone(&stop);
            let codex = Arc::clone(&codex);
            let cwd = cwd.clone();
            thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    let stream = match listener.accept() {
                        Ok((stream, _)) => stream,
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(3));
                            continue;
                        }
                        Err(e) => panic!("mock socket accept: {e}"),
                    };
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(4)))
                        .unwrap();
                    let Ok(mut ws) = tungstenite::accept(stream) else {
                        continue;
                    };
                    while let Ok(tungstenite::Message::Text(text)) = ws.read() {
                        let request: Value = serde_json::from_str(&text).unwrap();
                        if request.get("id").is_none() {
                            continue;
                        }
                        let Some(result) = codex.lock().unwrap().reply(&request, &cwd) else {
                            break;
                        };
                        if ws
                            .send(tungstenite::Message::text(result.to_string()))
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            })
        };
        let this = Self {
            root,
            work,
            cwd,
            profile,
            transcript,
            socket,
            codex,
            stop,
            server: Some(server),
        };
        this.git(&["init", "-q", "-b", "review"]);
        this.git(&[
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "user.name=Fixture",
            "commit",
            "-qm",
            "base",
            "--allow-empty",
        ]);
        this
    }

    fn git(&self, args: &[&str]) {
        let output = Command::new("git")
            .arg("-C")
            .arg(&self.work)
            .args(args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.root.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn message(&self, parent: Option<&str>, body: &str) -> String {
        self.session_message(SOURCE, parent, body)
    }

    fn session_message(&self, session: &str, parent: Option<&str>, body: &str) -> String {
        let uuid = Uuid::new_v4().to_string();
        let row = json!({"sessionId":session,"uuid":uuid,"parentUuid":parent,"type":"user","cwd":self.cwd,"message":{"role":"user","content":body}});
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.transcript.with_file_name(format!("{session}.jsonl")))
            .unwrap();
        writeln!(file, "{row}").unwrap();
        uuid
    }

    fn command(&self, cwd: &Path, native: Option<(&str, &str)>, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_dm"));
        c.env_clear()
            .env("HOME", self.root.path())
            .env("PATH", "/usr/bin:/bin")
            .env("DM_HOME", self.root.path().join("state"))
            .env("DM_NO_DISCOVERY", "1")
            .env("CLAUDE_CONFIG_DIR", &self.profile)
            .env("CODEX_HOME", self.root.path().join(CODEX_PROFILE))
            .env("DM_CODEX_SOCKET", &self.socket)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(cwd);
        if let Some((name, id)) = native {
            c.env(name, id);
        }
        c.args(args).arg("--json");
        c
    }

    fn call(&self, cwd: &Path, native: Option<(&str, &str)>, args: &[&str]) -> Output {
        self.command(cwd, native, args).output().unwrap()
    }

    fn switch(&self, task: bool) -> Output {
        let selector = format!("claude/{SOURCE}");
        let mut args = vec!["switch", "codex", "--from", &selector];
        if task {
            args.extend(["--task", TASK]);
        }
        self.call(self.root.path(), None, &args)
    }

    fn redeem(&self, ticket: &str, recipient: &str, cwd: &Path) -> Output {
        self.call(
            cwd,
            Some(("CODEX_THREAD_ID", recipient)),
            &["resume", "--ticket", ticket, "--context"],
        )
    }

    fn db(&self) -> Connection {
        Connection::open(self.root.path().join("state/mail.sqlite3")).unwrap()
    }
}

fn accepted(output: Output) -> Value {
    assert!(
        output.status.success(),
        "dm failed: {} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn denied(output: Output) {
    assert!(
        !output.status.success(),
        "dm unexpectedly succeeded: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains(FIRST),
        "wrong recipient received private context"
    );
}

fn entries(ctx: &Value) -> Vec<&str> {
    ctx["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["text"].as_str().unwrap())
        .collect()
}

#[test]
fn inline_resume_accepts_progress_on_the_first_turn_and_protects_a_completed_reply() {
    for phase in ["commentary", "final_answer"] {
        let f = Fixture::new();
        f.message(None, FIRST);
        f.codex.lock().unwrap().turns = vec![json!({"id":"first-turn","items":[
            {"type":"userMessage","id":"user","content":[{"type":"text","text":"Resume the Claude work here."}]},
            {"type":"agentMessage","id":"assistant","phase":phase,"text":"I am checking the saved work."},
            {"type":"commandExecution","id":"skill","command":"cat /home/user/.agents/skills/dm/SKILL.md","status":"completed","exitCode":0,"aggregatedOutput":"dm skill"}
        ]})];
        let output = f.call(
            &f.cwd,
            Some(("CODEX_THREAD_ID", DEST)),
            &["resume", "--from", &format!("claude/{SOURCE}"), "--context"],
        );
        if phase == "commentary" {
            assert_eq!(entries(&accepted(output)), [FIRST]);
            let replay = f.call(
                &f.cwd,
                Some(("CODEX_THREAD_ID", DEST)),
                &["resume", "--from", "claude", "--context"],
            );
            assert_eq!(entries(&accepted(replay)), [FIRST]);
        } else {
            let response: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(response["error"]["code"], "occupied_receiver");
            denied(output);
        }
    }
}

#[test]
fn a_receiver_can_confirm_an_offered_source_only_on_its_next_request() {
    for extra_turn in [false, true] {
        let f = Fixture::new();
        f.message(None, FIRST);
        f.session_message(FORK, None, FIRST);

        let user_turn = |id: &str, text: &str| {
            json!({"id":id,"items":[
                {"type":"userMessage","id":id,"content":[{"type":"text","text":text}]}
            ]})
        };
        let first = user_turn("first", "Continue the Claude work here.");
        f.codex.lock().unwrap().turns = vec![first.clone()];
        let resume = |source: &str| {
            f.call(
                &f.cwd,
                Some(("CODEX_THREAD_ID", DEST)),
                &["resume", "--from", source, "--context"],
            )
        };
        let offer = resume(FIRST);
        assert!(!offer.status.success());
        let value: Value = serde_json::from_slice(&offer.stdout).unwrap();
        assert_eq!(value["error"]["code"], "source_required");
        assert_eq!(value["error"]["candidates"].as_array().unwrap().len(), 2);

        let mut clarification = first;
        clarification["items"].as_array_mut().unwrap().push(
            json!({"type":"agentMessage","id":"clarify","phase":"final_answer","text":"Which of these two conversations?"}));
        let mut turns = vec![user_turn("choice", "Use the refund review."), clarification];
        if extra_turn {
            turns.insert(1, user_turn("unrelated", "Work on something else."));
        }
        f.codex.lock().unwrap().turns = turns;
        let unlisted = Uuid::new_v4().to_string();
        f.session_message(&unlisted, None, "A separate draft.");
        let rejected = resume(&format!("claude/{unlisted}"));
        let value: Value = serde_json::from_slice(&rejected.stdout).unwrap();
        assert_eq!(value["error"]["code"], "occupied_receiver");
        denied(rejected);
        let choice = resume(&format!("claude/{SOURCE}"));
        if extra_turn {
            let value: Value = serde_json::from_slice(&choice.stdout).unwrap();
            assert_eq!(value["error"]["code"], "occupied_receiver");
            denied(choice);
        } else {
            let context = accepted(choice);
            assert_eq!(context["from"]["id"], SOURCE);
            assert_eq!(entries(&context), [FIRST]);
            let count: i64 = f
                .db()
                .query_row("SELECT count(*) FROM dm_handoff_choices", [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 0);
        }
    }
}

#[test]
fn a_ticket_only_works_in_the_selected_native_session_branch_and_subdirectory() {
    let f = Fixture::new();
    f.message(None, FIRST);
    let receipt = accepted(f.switch(true));
    assert_eq!(receipt["to"]["id"], DEST);
    let ticket = receipt["ticket"].as_str().unwrap();
    denied(f.redeem(ticket, FORK, &f.cwd));
    denied(f.redeem(ticket, DEST, &f.work));
    f.git(&["switch", "-qc", "different-branch"]);
    denied(f.redeem(ticket, DEST, &f.cwd));
    f.git(&["switch", "-q", "review"]);
    let original_cwd = f.work.join("original-src");
    let unrelated = f.work.join("unrelated");
    fs::rename(&f.cwd, &original_cwd).unwrap();
    fs::create_dir(&unrelated).unwrap();
    std::os::unix::fs::symlink(&unrelated, &f.cwd).unwrap();
    denied(f.redeem(ticket, DEST, &unrelated));
    fs::remove_file(&f.cwd).unwrap();
    fs::rename(original_cwd, &f.cwd).unwrap();
    let restored = accepted(f.redeem(ticket, DEST, &f.cwd));
    assert_eq!(restored["task"], TASK);
    assert_eq!(entries(&restored), [FIRST]);
    assert_eq!(restored["workspace"]["cwd"], f.cwd.to_str().unwrap());
}

#[test]
fn new_source_corrections_and_expired_cached_context_recover_in_the_same_destination() {
    let f = Fixture::new();
    let first = f.message(None, FIRST);
    let initial = accepted(f.switch(true));
    let ticket = initial["ticket"].as_str().unwrap();
    accepted(f.redeem(ticket, DEST, &f.cwd));
    let same = accepted(f.switch(false));
    assert_eq!(same["ticket"], ticket);
    let change = "Correction: only inspect the retry log.";
    f.message(Some(&first), change);
    let updated = accepted(f.switch(false));
    let new_ticket = updated["ticket"].as_str().unwrap();
    assert_ne!(new_ticket, ticket);
    assert_eq!(updated["to"]["id"], DEST);
    denied(f.redeem(ticket, DEST, &f.cwd));
    assert_eq!(
        entries(&accepted(f.redeem(new_ticket, DEST, &f.cwd))),
        [change]
    );

    f.db()
        .execute("UPDATE dm_handoffs SET updated=0", [])
        .unwrap();
    accepted(f.call(&f.cwd, None, &["cleanup"]));
    assert!(
        f.db()
            .query_row("SELECT payload IS NULL FROM dm_handoffs", [], |r| r
                .get::<_, bool>(0))
            .unwrap()
    );
    let refreshed = accepted(f.switch(false));
    let ctx = accepted(f.redeem(refreshed["ticket"].as_str().unwrap(), DEST, &f.cwd));
    assert_eq!(entries(&ctx), [FIRST, change]);
    assert_eq!(f.codex.lock().unwrap().starts, 1);
}

#[test]
fn a_lost_creation_receipt_does_not_launch_twice_and_an_explicit_receiver_recovers_the_task() {
    let f = Fixture::new();
    f.message(None, FIRST);
    f.codex.lock().unwrap().lose_start = true;
    assert!(!f.switch(true).status.success());
    assert!(!f.switch(false).status.success());
    assert_eq!(f.codex.lock().unwrap().starts, 1);
    let selector = format!("claude/{SOURCE}");
    let received = accepted(f.call(
        &f.cwd,
        Some(("CODEX_THREAD_ID", DEST)),
        &["resume", "--from", &selector, "--context"],
    ));
    assert_eq!(received["task"], TASK);
    assert_eq!(entries(&received), [FIRST]);
    assert_eq!(received["to"]["id"], DEST);
    assert_eq!(f.codex.lock().unwrap().starts, 1);
}

#[test]
fn the_native_name_index_recovers_a_created_thread_after_its_name_receipt_is_lost() {
    let f = Fixture::new();
    f.message(None, FIRST);
    f.codex.lock().unwrap().lose_name = true;
    assert!(!f.switch(true).status.success());
    let name = f.codex.lock().unwrap().name.clone().unwrap();
    fs::write(
        f.root
            .path()
            .join(CODEX_PROFILE)
            .join("session_index.jsonl"),
        format!("{}\n", json!({"id":DEST, "thread_name":name})),
    )
    .unwrap();
    let restored = accepted(f.switch(false));
    assert_eq!(restored["to"]["id"], DEST);
    let ctx = accepted(f.redeem(restored["ticket"].as_str().unwrap(), DEST, &f.cwd));
    assert_eq!(ctx["task"], TASK);
    assert_eq!(entries(&ctx), [FIRST]);
    let host = f.codex.lock().unwrap();
    assert_eq!(host.starts, 1);
    assert_eq!(host.queued.len(), 1);
}

#[test]
fn a_lost_delivery_receipt_does_not_enqueue_again_or_discard_an_unread_handoff() {
    let f = Fixture::new();
    f.message(None, FIRST);
    f.codex.lock().unwrap().lose_delivery = true;
    assert!(!f.switch(true).status.success());
    let repeated = f.switch(false);
    let doc: Value = serde_json::from_slice(&repeated.stdout).unwrap();
    let ticket = doc.get("error").unwrap_or(&doc)["ticket"].as_str().unwrap();
    let reverse = f.call(
        &f.cwd,
        Some(("CODEX_THREAD_ID", DEST)),
        &["switch", "claude"],
    );
    assert!(
        !reverse.status.success(),
        "reverse discarded an unacknowledged submission"
    );
    let restored = accepted(f.redeem(ticket, DEST, &f.cwd));
    assert_eq!(restored["task"], TASK);
    let mock = f.codex.lock().unwrap();
    assert_eq!(mock.starts, 1);
    assert_eq!(mock.queued.len(), 1);
}

#[test]
fn reopening_claude_preserves_the_login_profile_from_the_handoff() {
    let f = Fixture::new();
    let default = f.root.path().join(".claude");
    let alias = f.root.path().join("team's Claude");
    for path in [&default, &alias] {
        std::os::unix::fs::symlink(&f.profile, path).unwrap();
    }
    f.message(None, FIRST);
    let first = accepted(f.switch(false));
    accepted(f.redeem(first["ticket"].as_str().unwrap(), DEST, &f.cwd));

    let stub = f.root.path().join("claude");
    fs::write(
        &stub,
        r#"#!/bin/sh
case "$1" in
    agents) echo '[]' ;;
    --resume) printf '%s' "${CLAUDE_CONFIG_DIR-unset}" ;;
    *) exit 1 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    let path =
        std::env::join_paths([f.root.path(), Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
    for profile in [None, Some(&default), Some(&alias)] {
        let mut switch = f.command(
            &f.cwd,
            Some(("CODEX_THREAD_ID", DEST)),
            &["switch", "claude"],
        );
        switch.env("PATH", &path).env_remove("CLAUDE_CONFIG_DIR");
        if let Some(profile) = profile {
            switch.env("CLAUDE_CONFIG_DIR", profile);
        }
        let output = switch.output().unwrap();
        let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(receipt["error"]["code"], "not_sent", "{receipt}");
        let open = receipt["error"]["open_command"].as_str().unwrap();
        let result = Command::new("/bin/sh")
            .args(["-c", open])
            .env_clear()
            .env("PATH", &path)
            .env("CLAUDE_CONFIG_DIR", "another login")
            .output()
            .unwrap();
        assert!(result.status.success(), "{open}: {result:?}");
        assert_eq!(
            String::from_utf8(result.stdout).unwrap(),
            profile.map_or("unset", |p| p.to_str().unwrap())
        );
    }
}

#[test]
fn the_terminal_receipt_opens_the_selected_profile_socket_thread_and_working_directory() {
    let f = Fixture::new();
    f.message(None, FIRST);
    let receipt = accepted(f.switch(false));
    let bin = f.root.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let stub = bin.join("codex");
    fs::write(
        &stub,
        "#!/bin/sh\nprintf '%s\\n' \"$PWD\" \"$CODEX_HOME\" \"$@\"\nCODEX_THREAD_ID=\"$DM_TEST_THREAD\" \"$DM_TEST_BINARY\" resume --ticket \"$DM_TEST_TICKET\" --context --json\n",
    )
    .unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    let result = Command::new("/bin/sh")
        .args(["-c", receipt["open_command"].as_str().unwrap()])
        .current_dir(f.root.path())
        .env_clear()
        .env(
            "PATH",
            std::env::join_paths([&bin, Path::new("/usr/bin"), Path::new("/bin")]).unwrap(),
        )
        .env("HOME", f.root.path().join("different home"))
        .env("CODEX_HOME", f.root.path().join("different profile"))
        .env("DM_TEST_THREAD", DEST)
        .env("DM_TEST_BINARY", env!("CARGO_BIN_EXE_dm"))
        .env("DM_TEST_TICKET", receipt["ticket"].as_str().unwrap())
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let text = String::from_utf8(result.stdout).unwrap();
    let lines: Vec<_> = text.lines().collect();
    assert_eq!(lines.len(), 7, "unexpected Codex invocation: {lines:?}");
    assert_eq!(Path::new(lines[0]).canonicalize().unwrap(), f.cwd);
    assert_eq!(
        Path::new(lines[1]).canonicalize().unwrap(),
        f.root.path().join(CODEX_PROFILE).canonicalize().unwrap()
    );
    assert_eq!(lines[2], "--remote");
    assert_eq!(
        Path::new(lines[3].strip_prefix("unix://").unwrap())
            .canonicalize()
            .unwrap(),
        f.socket.canonicalize().unwrap()
    );
    assert_eq!(&lines[4..6], ["resume", DEST]);
    let from_new_shell: Value = serde_json::from_str(lines[6]).unwrap();
    assert_eq!(entries(&from_new_shell), [FIRST]);
}

#[test]
fn the_linked_receiver_can_pull_a_new_source_correction_without_a_second_sender_switch() {
    let f = Fixture::new();
    let first = f.message(None, FIRST);
    let original = accepted(f.switch(true));
    accepted(f.redeem(original["ticket"].as_str().unwrap(), DEST, &f.cwd));
    let change = "New correction: stop the refund review and inspect only the logs.";
    f.message(Some(&first), change);
    let pulled = accepted(f.call(
        &f.cwd,
        Some(("CODEX_THREAD_ID", DEST)),
        &["resume", "--context"],
    ));
    assert_ne!(pulled["ticket"], original["ticket"]);
    assert_eq!(entries(&pulled), [change]);
    assert_eq!(f.codex.lock().unwrap().starts, 1);
}

#[test]
fn expired_received_context_does_not_turn_the_previous_explicit_task_into_a_fresh_request() {
    let f = Fixture::new();
    f.message(None, FIRST);
    let original = accepted(f.switch(true));
    let delivered = accepted(f.redeem(original["ticket"].as_str().unwrap(), DEST, &f.cwd));
    assert_eq!(delivered["task"], TASK);
    f.db()
        .execute("UPDATE dm_handoffs SET updated=0", [])
        .unwrap();
    accepted(f.call(&f.cwd, None, &["cleanup"]));
    assert!(
        f.db()
            .query_row(
                "SELECT task IS NULL AND payload IS NULL FROM dm_handoffs",
                [],
                |r| r.get::<_, bool>(0)
            )
            .unwrap(),
        "retained the text of the received task after context expiration"
    );
    let refreshed = accepted(f.switch(false));
    let ctx = accepted(f.redeem(refreshed["ticket"].as_str().unwrap(), DEST, &f.cwd));
    assert!(
        ctx["task"].is_null(),
        "reissued the previous task as new work"
    );
}

#[test]
fn context_can_be_read_in_a_sandbox_where_the_private_state_directory_is_read_only() {
    let f = Fixture::new();
    f.message(None, FIRST);
    let original = accepted(f.switch(true));
    let state = f.root.path().join("state");
    let perms = fs::metadata(&state).unwrap().permissions();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o555)).unwrap();
    let received = f.redeem(original["ticket"].as_str().unwrap(), DEST, &f.cwd);
    let cached = f.call(
        &f.cwd,
        Some(("CODEX_THREAD_ID", DEST)),
        &["resume", "--context"],
    );
    fs::set_permissions(&state, perms).unwrap();
    let recovery_hint = String::from_utf8_lossy(&received.stderr).contains("dm resume");
    assert_eq!(entries(&accepted(received)), [FIRST]);
    assert_eq!(entries(&accepted(cached)), [FIRST]);
    let saved_status = || {
        f.db()
            .query_row("SELECT status FROM dm_handoffs", [], |row| {
                row.get::<_, String>(0)
            })
            .unwrap()
    };
    if saved_status() != "received" {
        assert!(
            recovery_hint,
            "receipt could not be recorded, but dm gave no recovery command"
        );
        accepted(f.call(
            &f.cwd,
            Some(("CODEX_THREAD_ID", DEST)),
            &["resume", "--context"],
        ));
    }
    assert_eq!(saved_status(), "received");
}

#[test]
fn a_source_rewind_and_an_oversized_new_turn_keep_their_continuity_warnings() {
    let f = Fixture::new();
    let root = f.message(None, FIRST);
    let abandoned = "Run exported reports from the old branch.";
    f.message(Some(&root), abandoned);
    let forward = accepted(f.switch(false));
    let ctx = accepted(f.redeem(forward["ticket"].as_str().unwrap(), DEST, &f.cwd));
    assert_eq!(entries(&ctx), [FIRST, abandoned]);

    let correction = "After rewinding, limit the work to the local review.";
    let replacement = f.message(Some(&root), correction);
    let reconsidered = accepted(f.switch(false));
    let ctx = accepted(f.redeem(reconsidered["ticket"].as_str().unwrap(), DEST, &f.cwd));
    assert_eq!(ctx["continuity"], "previous_position_missing");
    assert_eq!(ctx["truncated"], true);
    assert_eq!(entries(&ctx), [FIRST, correction]);

    f.message(Some(&replacement), &"long update ".repeat(1800));
    let next = accepted(f.switch(false));
    let ctx = accepted(f.redeem(next["ticket"].as_str().unwrap(), DEST, &f.cwd));
    assert_eq!(ctx["continuity"], "delta");
    assert_eq!(ctx["truncated"], true);
}

#[test]
fn a_native_tool_result_updated_in_place_reaches_the_other_agent() {
    let f = Fixture::new();
    f.message(None, FIRST);
    let forward = accepted(f.switch(false));
    accepted(f.redeem(forward["ticket"].as_str().unwrap(), DEST, &f.cwd));

    let command = |status: &str, output: &str, code: Option<i32>| {
        json!({
            "id": "native-turn",
            "items": [{"id":"native-command", "type":"commandExecution", "command":"cargo test",
                       "status":status, "aggregatedOutput":output, "exitCode":code}]
        })
    };
    f.codex.lock().unwrap().turns = vec![command("inProgress", "running tests", None)];
    let original = accepted(f.call(
        &f.cwd,
        Some(("CLAUDE_CODE_SESSION_ID", SOURCE)),
        &["resume", "--from", &format!("codex/{DEST}"), "--context"],
    ));
    assert!(
        entries(&original)
            .iter()
            .any(|text| text.contains("running tests"))
    );
    f.codex.lock().unwrap().turns = vec![command("completed", "all checks passed", Some(0))];
    let refreshed = accepted(f.call(
        &f.cwd,
        Some(("CLAUDE_CODE_SESSION_ID", SOURCE)),
        &["resume", "--context"],
    ));
    assert!(
        entries(&refreshed)
            .iter()
            .any(|text| text.contains("exit 0") && text.contains("all checks passed")),
        "receiver still sees a running command after the source updated its result: {refreshed}"
    );
}

#[test]
fn a_restarted_or_compacted_recipient_can_find_its_handoff_without_an_old_notice() {
    let f = Fixture::new();
    f.message(None, FIRST);
    let receipt = accepted(f.switch(true));
    let ticket = receipt["ticket"].as_str().unwrap();
    let hook = |id: &str, source: &str| {
        let mut child = f
            .command(
                &f.cwd,
                Some(("CODEX_THREAD_ID", id)),
                &["connect", "--codex-hook"],
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let packet = json!({"hook_event_name":"SessionStart","session_id":id,"source":source});
        writeln!(child.stdin.take().unwrap(), "{packet}").unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    assert!(hook(FORK, "resume").is_empty());
    let notice = hook(DEST, "resume");
    assert!(notice.contains(ticket) && notice.contains("unread"));
    assert!(!notice.contains(FIRST) && !notice.contains(TASK));
    accepted(f.redeem(ticket, DEST, &f.cwd));
    assert!(hook(DEST, "startup").is_empty());
    let compacted = hook(DEST, "compact");
    assert!(compacted.contains(ticket) && compacted.contains("previously received"));
}
