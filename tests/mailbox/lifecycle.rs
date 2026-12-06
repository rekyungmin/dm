use super::{Mail, cursor, id, messages};
use serde_json::{Value, json};
use std::io::Write;
use std::process::Stdio;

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
