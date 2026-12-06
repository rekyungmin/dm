use super::{Mail, id, messages};
use rusqlite::{Connection, params};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Barrier;
use std::thread;

fn state(dm: &Mail) -> PathBuf {
    dm.root.path().join("state")
}

fn database(dm: &Mail) -> Connection {
    Connection::open(state(dm).join("mail.sqlite3")).unwrap()
}

fn files(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut result: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (
                PathBuf::from(entry.file_name()),
                fs::read(entry.path()).unwrap(),
            )
        })
        .collect();
    result.sort_by(|a, b| a.0.cmp(&b.0));
    result
}

fn age(db: &Connection, message: &Value, days: i64) {
    assert_eq!(db.execute(
        "UPDATE dm_messages SET created_at=(unixepoch() - ?2 * 86400) * 1000000000,
         completed_at=CASE WHEN completed_at IS NOT NULL THEN (unixepoch() - ?2 * 86400) * 1000000000 END
         WHERE id=?1",
        params![id(message),days],
    ).unwrap(),1);
}

#[test]
fn unsupported_databases_are_rejected_without_changing_their_files() {
    for version in [0, 1, 2, 4] {
        let dm = Mail::new();
        fs::create_dir(state(&dm)).unwrap();
        let db = database(&dm);
        db.execute_batch("CREATE TABLE already_here(value TEXT); INSERT INTO already_here VALUES('preserve me');").unwrap();
        db.pragma_update(None, "user_version", version).unwrap();
        drop(db);
        let original = files(&state(&dm));
        for args in [&["storage"][..], &["cleanup", "--dry-run"][..]] {
            let output = dm.output(None, args);
            assert!(!output.status.success());
            let result: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(result["error"]["code"], "unsupported_schema");
            assert!(
                files(&state(&dm)) == original,
                "version {version} was modified"
            );
        }
    }
}

#[test]
fn previews_read_live_wal_and_closed_read_only_state_without_writes() {
    let dm = Mail::new();
    let sender = dm.connect("sender");
    let peer = dm.connect("peer");
    let sent = dm.ok(Some(&sender), &["send", &peer, "payload"]);
    let dir = state(&dm);
    {
        let writer = database(&dm);
        writer
            .execute_batch("PRAGMA wal_autocheckpoint=0; PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        age(&writer, &sent, 35);
        assert!(dir.join("mail.sqlite3-wal").metadata().unwrap().len() > 32);
        let original = files(&dir);
        let preview = dm.ok(None, &["cleanup", "--dry-run"]);
        assert_eq!(preview["bodies"], 1);
        assert_eq!(preview["body_bytes"], 7);
        assert!(files(&dir) == original);
    }
    let original = files(&dir);
    let permissions = dir.metadata().unwrap().permissions();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
    let preview = dm.output(None, &["cleanup", "--dry-run"]);
    fs::set_permissions(&dir, permissions).unwrap();
    assert!(preview.status.success(), "{preview:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&preview.stdout).unwrap()["bodies"],
        1
    );
    assert!(files(&dir) == original);
}

#[test]
fn expiry_preserves_request_deduplication_unanswered_questions_and_live_conversations() {
    let dm = Mail::new();
    let author = dm.connect("author");
    let reader = dm.connect("reader");
    let send = ["send", &reader, "abc", "--request-id", "notice"];
    let notice = dm.ok(Some(&author), &send);
    let question = dm.ok(
        Some(&author),
        &["ask", &reader, "first", "--request-id", "original"],
    );
    let answer = dm.ok(
        Some(&reader),
        &["reply", "--to-message", id(&question), "answered"],
    );
    let open = dm.ok(Some(&author), &["ask", &reader, "unanswered"]);
    let db = database(&dm);
    for message in [&notice, &question, &answer] {
        age(&db, message, 35);
    }
    age(&db, &open, 120);
    let clean = dm.ok(None, &["cleanup"]);
    assert_eq!(clean["bodies"], 3);
    assert_eq!(id(&dm.ok(Some(&author), &send)), id(&notice));
    dm.rejects(
        Some(&author),
        &["send", &reader, "changed", "--request-id", "notice"],
    );
    let receipt = dm.ok(Some(&author), &["status", id(&question)]);
    assert_eq!(receipt["reply"]["body_expired"], true);
    let wait = dm.output(Some(&author), &["wait", id(&question), "--timeout", "0s"]);
    assert!(!wait.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&wait.stdout).unwrap()["error"]["code"],
        "reply_expired"
    );
    assert!(messages(&dm.ok(Some(&author), &["inbox"])).is_empty());
    let next = dm.ok(
        Some(&author),
        &["reply", "--to-message", id(&answer), "another question"],
    );
    for message in [&notice, &question, &answer] {
        age(&db, message, 100);
    }
    dm.ok(None, &["cleanup"]);
    dm.rejects(Some(&author), &["status", id(&notice)]);
    let next_status = dm.ok(Some(&author), &["status", id(&next)]);
    assert_eq!(next_status["reply_to"], id(&answer));
    assert_eq!(next_status["conversation_id"], id(&question));
    let fresh = dm.ok(
        Some(&author),
        &["ask", &reader, "new question", "--request-id", "original"],
    );
    assert_ne!(id(&fresh), id(&question));
    dm.ok(
        Some(&reader),
        &["reply", "--to-message", id(&open), "late answer"],
    );
    let completed = dm.ok(Some(&author), &["wait", id(&open), "--timeout", "0s"]);
    assert_eq!(completed["questions"][0]["reply"]["body"], "late answer");
}

#[test]
fn simultaneous_cleanups_and_replies_only_expire_each_body_once() {
    let dm = Mail::new();
    let author = dm.connect("author");
    let peer = dm.connect("peer");
    let question = dm.ok(Some(&author), &["ask", &peer, "pending"]);
    let db = database(&dm);
    age(&db, &question, 120);
    for _ in 0..8 {
        age(&db, &dm.ok(Some(&author), &["send", &peer, "due"]), 40);
    }
    drop(db);
    let barrier = Barrier::new(5);
    let (total, answers) = thread::scope(|group| {
        let cleanups: Vec<_> = (0..3)
            .map(|_| {
                group.spawn(|| {
                    barrier.wait();
                    dm.ok(None, &["cleanup"])["bodies"].as_u64().unwrap()
                })
            })
            .collect();
        let answers: Vec<_> = (0..2)
            .map(|_| {
                group.spawn(|| {
                    barrier.wait();
                    dm.ok(
                        Some(&peer),
                        &[
                            "reply",
                            "--to-message",
                            id(&question),
                            "done",
                            "--request-id",
                            "job",
                        ],
                    )
                })
            })
            .collect();
        (
            cleanups.into_iter().map(|h| h.join().unwrap()).sum::<u64>(),
            answers
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect::<Vec<_>>(),
        )
    });
    assert_eq!(total, 8);
    assert_eq!(id(&answers[0]), id(&answers[1]));
    let result = dm.ok(Some(&author), &["wait", id(&question), "--timeout", "0s"]);
    assert_eq!(result["questions"][0]["reply"]["body"], "done");
}
