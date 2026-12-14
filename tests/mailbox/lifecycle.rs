use super::{Mail, cursor, id, messages};
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

#[test]
fn recovering_context_preserves_open_questions_and_consumes_unread_pages_in_order() {
    let dm = Mail::new();
    let reader = dm.connect("reader");
    let peer = dm.connect("peer");
    let incoming = dm.ok(Some(&peer), &["ask", &reader, "incoming"]);
    dm.ok(Some(&reader), &["inbox", "--wait", "--timeout", "0s"]);
    let outgoing = dm.ok(Some(&reader), &["ask", &peer, "outgoing"]);
    let update = dm.ok(Some(&peer), &["send", &reader, "one-way update"]);

    let inbox = |args: &[&str]| dm.ok(Some(&reader), &[&["inbox", "--context"][..], args].concat());
    assert!(messages(&inbox(&["--after", "99999"])).is_empty());
    let first = inbox(&["--limit", "1"]);
    assert_eq!(first["has_more"], true);
    assert_eq!(first["messages"][0]["id"], incoming["id"]);
    assert_eq!(first["messages"][0]["direction"], "incoming");
    let rest = inbox(&["--after", &cursor(&first)]);
    assert_eq!(rest["has_more"], false);
    assert_eq!(
        messages(&rest).iter().map(id).collect::<Vec<_>>(),
        [id(&outgoing), id(&update)]
    );
    assert_eq!(rest["messages"][0]["direction"], "outgoing");
    assert_eq!(messages(&inbox(&[])).len(), 2);

    dm.ok(
        Some(&reader),
        &["reply", "--to-message", id(&incoming), "incoming handled"],
    );
    let answer = dm.ok(
        Some(&peer),
        &["reply", "--to-message", id(&outgoing), "outgoing answered"],
    );
    assert_eq!(
        messages(&inbox(&[])).iter().map(id).collect::<Vec<_>>(),
        [id(&answer)]
    );
    assert!(messages(&inbox(&[])).is_empty());
}

#[test]
fn claude_compact_restores_read_unanswered_work_and_leaves_a_quiet_session_alone() {
    let dm = Mail::new();
    let native = "same-claude";
    let hook = |source: &str| {
        let mut child = dm
            .command(None, &["connect", "--hook"])
            .env("CLAUDE_CODE_SESSION_ID", native)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let payload = json!({"hook_event_name":"SessionStart","source":source,"session_id":native,"cwd":dm.root.path()});
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };
    assert!(hook("startup").is_empty());
    let writer = dm.connect("writer");
    let question = dm.ok(
        Some(&writer),
        &["ask", "claude/same-claude", "private pending text"],
    );
    let owner = question["recipient"].as_str().unwrap();
    dm.ok(Some(owner), &["inbox", "--wait", "--timeout", "0s"]);
    for source in ["compact", "resume"] {
        let restored: Value = serde_json::from_str(&hook(source)).unwrap();
        let text = restored["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(text.contains("inbox --context") && text.contains(owner));
        assert!(!text.contains("private pending text"));
    }
    dm.ok(
        Some(owner),
        &["reply", "--to-message", id(&question), "done"],
    );
    assert!(hook("compact").is_empty());
}

#[test]
fn claude_in_an_orca_terminal_registers_its_orca_route_and_wakes_peers_through_orca() {
    let dm = Mail::new();
    let orca = dm.root.path().join("orca");
    fs::create_dir(&orca).unwrap();
    fs::set_permissions(&orca, fs::Permissions::from_mode(0o700)).unwrap();
    let installation = orca.join("host-installation.json");
    fs::write(&installation, r#"{"installationId":"install"}"#).unwrap();
    fs::set_permissions(&installation, fs::Permissions::from_mode(0o600)).unwrap();
    let meta = json!({"runtimeId":"runtime"});
    let (mut agents, mut terminals) = (vec![], vec![]);
    for s in ["a", "b"] {
        agents.push(json!({"agent":"claude","kind":"terminal","orcaSessionId":format!("orca-{s}"),"paneKey":format!("tab:{s}")}));
        terminals.push(
            json!({"tabId":"tab","leafId":s,"handle":format!("term_{s}"),"agentIdentity":"claude",
            "incarnationId":s,"connected":true,"writable":true,"orphaned":false}),
        );
        let link = format!(
            "claude-{s} is the agent's own conversation id, not its Orca session ID. Address it as orca_session_id:orca-{s}."
        );
        let reply =
            json!({"ok":false,"_meta":meta,"error":{"code":"agent_provider_id","message":link}});
        fs::write(orca.join(format!("show-claude-{s}")), reply.to_string()).unwrap();
    }
    let lists = [
        ("agents", "agents", agents),
        ("terminals", "terminals", terminals),
    ];
    for (file, key, rows) in lists {
        let list = json!({"result":{key:rows},"_meta":meta});
        fs::write(orca.join(file), list.to_string()).unwrap();
    }
    let cli = orca.join("orca-cli");
    fs::write(
        &cli,
        format!(
            r#"#!/bin/sh
cd '{}' || exit 2
case "$1 $2" in
'agent list') exec /bin/cat agents ;;
'terminal list') exec /bin/cat terminals ;;
'agent show') /bin/cat "show-$3"; exit 1 ;;
'orchestration send') printf '%s\n' "$*" >> sent; /bin/cat >/dev/null; printf '%s' '{{"result":{{"messageId":"orca-message"}}}}' ;;
*) exit 2 ;;
esac
"#,
            orca.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    let in_orca = |cmd: &mut Command, s: &str| {
        cmd.env("ORCA_CLI_COMMAND", &cli)
            .env("ORCA_TERMINAL_HANDLE", format!("term_{s}"))
            .env("ORCA_PANE_KEY", format!("tab:{s}"))
            .env("ORCA_RUNTIME_SOURCE_ID", "install")
            .env("ORCA_RUNTIME_SOURCE_PROFILE_PATH", &orca)
            .env("ORCA_RUNTIME_SOURCE_INCARNATION", "runtime");
    };
    let start = |cmd: &mut Command, s: &str| -> Value {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let payload = json!({"hook_event_name":"SessionStart","source":"startup","session_id":format!("claude-{s}"),"cwd":dm.root.path()});
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
        dm.ok(None, &["list", "--all"])["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["name"] == format!("claude-{s}"))
            .cloned()
            .unwrap()
    };

    let mut hook = dm.command(None, &["connect", "--hook"]);
    in_orca(&mut hook, "b");
    let reader = start(&mut hook, "b");
    let mut hook = dm.command(None, &["connect", "--hook"]);
    let writer = start(hook.env("CLAUDE_CODE_SESSION_ID", "claude-a"), "a");

    let mut send = dm.command(None, &["send", id(&reader), "wake up"]);
    in_orca(send.env("CLAUDE_CODE_SESSION_ID", "claude-a"), "a");
    let out = send.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let sent: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(sent["sender"], writer["id"]);
    assert_eq!(sent["notify_state"], "submitted", "{sent}");
    let wire = fs::read_to_string(orca.join("sent")).unwrap();
    assert!(
        wire.starts_with("orchestration send --from term_a --to term_b "),
        "{wire}"
    );
    assert!(!wire.contains("wake up"));
}
