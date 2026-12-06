use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, Transaction, TransactionBehavior, backup::Backup, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::host::{self, Route};

const DAY: i64 = 86_400_000_000_000;

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(suffix);
    PathBuf::from(name)
}

#[derive(PartialEq, Eq)]
struct FileStamp {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

fn stamp(path: &Path) -> io::Result<Option<FileStamp>> {
    let metadata = match path.metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a database file",
        ));
    }
    Ok(Some(FileStamp {
        device: metadata.dev(),
        inode: metadata.ino(),
        size: metadata.len(),
        modified: (metadata.mtime(), metadata.mtime_nsec()),
        changed: (metadata.ctime(), metadata.ctime_nsec()),
    }))
}

struct WalStamp {
    file: FileStamp,
    header: Vec<u8>,
}

impl WalStamp {
    fn read(path: &Path) -> io::Result<Option<Self>> {
        let Some(file) = stamp(path)? else {
            return Ok(None);
        };
        let mut header = vec![0; file.size.min(32) as usize];
        File::open(path)?.read_exact(&mut header)?;
        Ok(Some(Self { file, header }))
    }

    fn same_generation(before: Option<&Self>, after: Option<&Self>) -> bool {
        match (before, after) {
            (Some(a), Some(b)) => {
                a.file.device == b.file.device
                    && a.file.inode == b.file.inode
                    && b.file.size >= a.file.size
                    && a.header == b.header
            }
            (None, None) => true,
            _ => false,
        }
    }
}

fn copy_snapshot(source: &Path, target: &Path) -> io::Result<bool> {
    let journal = sidecar(source, "-journal");
    let wal = sidecar(source, "-wal");
    let database_before = stamp(source)?;
    let journal_before = stamp(&journal)?;
    let wal_before = WalStamp::read(&wal)?;
    if database_before.is_some() {
        fs::copy(source, target)?;
        fs::set_permissions(target, fs::Permissions::from_mode(0o600))?;
    }
    if journal_before.is_some() {
        let copy = sidecar(target, "-journal");
        fs::copy(&journal, &copy)?;
        fs::set_permissions(copy, fs::Permissions::from_mode(0o600))?;
    }
    if let Some(before) = &wal_before {
        let reader = File::open(&wal)?;
        let mut writer = File::create(sidecar(target, "-wal"))?;
        if io::copy(&mut reader.take(before.file.size), &mut writer)? != before.file.size {
            return Ok(false);
        }
    }
    Ok(database_before == stamp(source)?
        && journal_before == stamp(&journal)?
        && WalStamp::same_generation(wal_before.as_ref(), WalStamp::read(&wal)?.as_ref()))
}

pub fn preview(path: &Path) -> Result<Connection> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let temporary = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let copy = temporary.path().join("snapshot.sqlite3");
        let stable = match copy_snapshot(path, &copy) {
            Ok(stable) => stable,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::UnexpectedEof
                ) =>
            {
                false
            }
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        };
        if !stable {
            if Instant::now() >= deadline {
                bail!("the database changed during snapshot creation; retry the preview");
            }
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        let source = Connection::open(copy)?;
        let mut db = Connection::open("")?;
        Backup::new(&source, &mut db)?.run_to_completion(256, Duration::ZERO, None)?;
        db.pragma_update(None, "foreign_keys", true)?;
        super::initialize(&mut db)?;
        return Ok(db);
    }
}

struct RouteObservation {
    mailbox: String,
    route: Route,
    checked_at: i64,
    missing_since: Option<i64>,
    present: Option<bool>,
}

fn observe(db: &Connection) -> Result<Vec<RouteObservation>> {
    let mut routes = {
        let mut query = db.prepare(
            "SELECT mailbox_id, kind, address, endpoint, fingerprint, checked_at, missing_since FROM dm_routes",
        )?;
        query
            .query_map([], |row| {
                Ok(RouteObservation {
                    mailbox: row.get(0)?,
                    route: Route {
                        kind: row.get(1)?,
                        address: row.get(2)?,
                        endpoint: row.get(3)?,
                        fingerprint: row.get(4)?,
                    },
                    checked_at: row.get(5)?,
                    missing_since: row.get(6)?,
                    present: None,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for observation in &mut routes {
        observation.present = host::route_available(&observation.route);
    }
    Ok(routes)
}

fn cleanup_routes(
    tx: &Transaction<'_>,
    observations: &[RouteObservation],
    now: i64,
    dry_run: bool,
) -> Result<(usize, Vec<String>)> {
    let mut expired = 0;
    let mut warnings = Vec::new();
    let mut current = tx.prepare(
        "SELECT EXISTS(SELECT 1 FROM dm_routes WHERE mailbox_id = ? AND kind = ? AND address = ?
         AND endpoint = ? AND fingerprint = ? AND checked_at = ? AND missing_since IS ?)",
    )?;
    for observation in observations {
        let route = &observation.route;
        let missing = observation.present == Some(false);
        if observation.present.is_none() {
            warnings.push(format!("Could not verify {}", route.address));
        }
        let unchanged: bool = current.query_row(
            params![
                observation.mailbox,
                route.kind,
                route.address,
                route.endpoint,
                route.fingerprint,
                observation.checked_at,
                observation.missing_since
            ],
            |row| row.get(0),
        )?;
        if !unchanged || observation.checked_at > now {
            continue;
        }
        if missing
            && observation
                .missing_since
                .is_some_and(|since| since <= now.saturating_sub(7 * DAY))
        {
            expired += 1;
            if !dry_run {
                tx.execute(
                    "DELETE FROM dm_routes WHERE mailbox_id = ? AND kind = ?",
                    params![observation.mailbox, route.kind],
                )?;
            }
        } else if !dry_run {
            let since = missing.then(|| observation.missing_since.unwrap_or(now));
            tx.execute("UPDATE dm_routes SET checked_at = ?, missing_since = ? WHERE mailbox_id = ? AND kind = ?",
                params![now, since, observation.mailbox, route.kind])?;
        }
    }
    Ok((expired, warnings))
}

fn mark_removals(tx: &Transaction<'_>, cutoff: i64) -> Result<()> {
    tx.execute_batch("CREATE TEMP TABLE dm_cleanup_remove (id TEXT PRIMARY KEY) WITHOUT ROWID;")?;
    tx.execute(
        "WITH RECURSIVE ancestors(id) AS (
            SELECT id FROM dm_messages WHERE completed_at IS NULL OR completed_at > ?1
            UNION
            SELECT m.reply_to FROM dm_messages m JOIN ancestors ON m.id = ancestors.id WHERE m.reply_to IS NOT NULL
            UNION
            SELECT m.conversation_id FROM dm_messages m JOIN ancestors ON m.id = ancestors.id WHERE m.conversation_id != m.id
         ), keep(id) AS (
            SELECT id FROM ancestors
            UNION SELECT reply.id FROM dm_messages reply JOIN ancestors ON reply.reply_to = ancestors.id
         )
         INSERT INTO dm_cleanup_remove
         SELECT id FROM dm_messages WHERE completed_at <= ?1 AND id NOT IN (SELECT id FROM keep)",
        [cutoff],
    )?;
    Ok(())
}

fn expire_bodies(tx: &Transaction<'_>, cutoff: i64) -> Result<()> {
    let mut query = tx.prepare(
        "SELECT seq, body FROM dm_messages WHERE seq > ?1 AND body_hash IS NULL AND completed_at <= ?2
         ORDER BY seq LIMIT 64",
    )?;
    let mut update = tx.prepare("UPDATE dm_messages SET body_hash = ?, body = '' WHERE seq = ?")?;
    let mut last = 0;
    loop {
        let mut rows = query.query(params![last, cutoff])?;
        let mut batch = Vec::new();
        while let Some(row) = rows.next()? {
            let body = row.get_ref(1)?.as_str()?;
            batch.push((row.get::<_, i64>(0)?, Sha256::digest(body.as_bytes())));
        }
        if batch.is_empty() {
            return Ok(());
        }
        for (seq, hash) in batch {
            update.execute(params![hash.as_slice(), seq])?;
            last = seq;
        }
    }
}

pub fn cleanup(db: &mut Connection, now: i64, dry_run: bool) -> Result<Value> {
    let observations = observe(db)?;
    let behavior = if dry_run {
        TransactionBehavior::Deferred
    } else {
        TransactionBehavior::Immediate
    };
    let tx = db.transaction_with_behavior(behavior)?;
    let body_cutoff = now.saturating_sub(30 * DAY);
    let handoff_contexts = crate::handoff::cleanup(&tx, body_cutoff, dry_run)?;
    let receipt_cutoff = now.saturating_sub(90 * DAY);
    mark_removals(&tx, receipt_cutoff)?;
    let (bodies, bytes): (i64, i64) = tx.query_row(
        "SELECT count(*), coalesce(sum(length(CAST(body AS BLOB))), 0) FROM dm_messages
         WHERE completed_at <= ? AND body_hash IS NULL",
        [body_cutoff],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let receipts: i64 = tx.query_row("SELECT count(*) FROM dm_cleanup_remove", [], |row| {
        row.get(0)
    })?;
    let keys: i64 = tx.query_row(
        "SELECT count(request_id) FROM dm_messages WHERE completed_at <= ?",
        [receipt_cutoff],
        |r| r.get(0),
    )?;
    let review_count: i64 = tx.query_row(
        "SELECT count(*) FROM dm_messages WHERE completed_at IS NULL AND coalesce(notify_at, created_at) <= ?",
        [receipt_cutoff], |r| r.get(0),
    )?;
    let review_ids: Vec<String> = tx.prepare(
        "SELECT id FROM dm_messages WHERE completed_at IS NULL AND coalesce(notify_at, created_at) <= ?
         ORDER BY coalesce(notify_at, created_at), id LIMIT 20",
    )?.query_map([receipt_cutoff], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?;
    let (registrations, warnings) = cleanup_routes(&tx, &observations, now, dry_run)?;
    if !dry_run {
        tx.execute(
            "DELETE FROM dm_messages WHERE id IN (SELECT id FROM dm_cleanup_remove)",
            [],
        )?;
        tx.execute("UPDATE dm_messages SET request_id = NULL WHERE request_id IS NOT NULL AND completed_at <= ?", [receipt_cutoff])?;
        expire_bodies(&tx, body_cutoff)?;
    }
    tx.execute_batch("DROP TABLE dm_cleanup_remove;")?;
    tx.commit()?;
    Ok(
        json!({"dry_run": dry_run, "bodies": bodies, "body_bytes": bytes, "receipts": receipts, "handoff_contexts":handoff_contexts,
        "request_keys": keys, "review_count": review_count, "review_ids": review_ids,
        "registrations": registrations, "warnings": warnings}),
    )
}

pub fn storage(db: &Connection, path: &Path) -> Result<Value> {
    let (handoffs, handoff_bytes) = crate::handoff::usage(db)?;
    let (messages, receipts, replies, bytes, mailboxes, routes): (i64, i64, i64, i64, i64, i64) = db.query_row(
        "SELECT count(*) - count(body_hash), count(body_hash), count(CASE WHEN body_hash IS NULL THEN reply_to END),
                coalesce(sum(length(CAST(body AS BLOB))), 0), (SELECT count(*) FROM dm_mailboxes), (SELECT count(*) FROM dm_routes)
         FROM dm_messages", [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)),
    )?;
    let size = |file: &Path| -> io::Result<u64> { Ok(stamp(file)?.map_or(0, |stamp| stamp.size)) };
    let database = size(path)?;
    let wal = size(&sidecar(path, "-wal"))?;
    let shared_memory = size(&sidecar(path, "-shm"))?;
    let reusable: i64 = db.query_row(
        "SELECT freelist_count * page_size FROM pragma_freelist_count, pragma_page_size",
        [],
        |r| r.get(0),
    )?;
    Ok(
        json!({"path": path.to_string_lossy(), "messages": messages, "retained_receipts": receipts, "replies": replies,
        "body_bytes": bytes, "mailboxes": mailboxes, "registrations": routes, "database_bytes": database,
        "wal_bytes": wal, "shared_memory_bytes": shared_memory, "total_bytes": database + wal + shared_memory,
        "reusable_bytes": reusable,"handoffs":handoffs,"handoff_context_bytes":handoff_bytes}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observation(
        checked_at: i64,
        missing_since: Option<i64>,
        present: Option<bool>,
    ) -> RouteObservation {
        RouteObservation {
            mailbox: "mailbox".to_owned(),
            route: Route {
                kind: "claude".into(),
                address: "claude/id".into(),
                endpoint: "/old".into(),
                fingerprint: "1:1".into(),
            },
            checked_at,
            missing_since,
            present,
        }
    }

    #[test]
    fn uncertain_observations_restart_the_absence_period_and_reconnections_win() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        crate::store::initialize(&mut db)?;
        db.execute_batch(
            "INSERT INTO dm_mailboxes(id,name,provider,cwd,project) VALUES ('mailbox','b','claude','','');
             INSERT INTO dm_routes(mailbox_id,kind,address,endpoint,fingerprint)
             VALUES ('mailbox','claude','claude/id','/old','1:1');"
        )?;
        let tx = db.transaction()?;
        assert_eq!(
            cleanup_routes(&tx, &[observation(0, None, Some(false))], DAY, false)?.0,
            0
        );
        let missing = || observation(DAY, Some(DAY), Some(false));
        assert_eq!(cleanup_routes(&tx, &[missing()], 8 * DAY, true)?.0, 1);
        assert_eq!(
            cleanup_routes(&tx, &[observation(DAY, Some(DAY), None)], 6 * DAY, true)?.0,
            0
        );
        assert_eq!(
            cleanup_routes(&tx, &[observation(DAY, Some(DAY), None)], 6 * DAY, false)?.0,
            0
        );
        assert_eq!(cleanup_routes(&tx, &[missing()], 8 * DAY, false)?.0, 0);
        assert_eq!(
            cleanup_routes(
                &tx,
                &[observation(6 * DAY, None, Some(false))],
                8 * DAY,
                false
            )?
            .0,
            0
        );
        let absent = || observation(8 * DAY, Some(8 * DAY), Some(false));
        assert_eq!(cleanup_routes(&tx, &[absent()], 15 * DAY, true)?.0, 1);
        tx.execute("UPDATE dm_routes SET endpoint = '/replacement'", [])?;
        assert_eq!(cleanup_routes(&tx, &[absent()], 15 * DAY, false)?.0, 0);
        let mut replacement = absent();
        replacement.route.endpoint = "/replacement".to_owned();
        assert_eq!(cleanup_routes(&tx, &[replacement], 15 * DAY, false)?.0, 1);
        assert_eq!(
            tx.query_row("SELECT count(*) FROM dm_mailboxes", [], |r| r
                .get::<_, i64>(0))?,
            1
        );
        Ok(())
    }

    #[test]
    fn a_recent_conversation_keeps_its_old_root_and_the_existing_answer_receipt() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        crate::store::initialize(&mut db)?;
        db.execute_batch(
            "PRAGMA foreign_keys = ON;
             INSERT INTO dm_mailboxes(id,name,provider,cwd,project) VALUES ('a','a','generic','',''),('b','b','generic','','');
             INSERT INTO dm_messages(id,conversation_id,kind,sender,recipient,selector,body,request_id,reply_to,created_at,completed_at)
             VALUES ('q','q','ask','a','b','b','question','old-key',NULL,0,1),
                    ('a','q','reply','b','a','q','first answer','answer-key','q',1,1);",
        )?;
        db.execute(
            "INSERT INTO dm_messages(id,conversation_id,kind,sender,recipient,selector,body,created_at,completed_at)
             VALUES ('new','q','send','a','b','b','fresh',?1,?1)", [100*DAY],
        )?;
        cleanup(&mut db, 101 * DAY, false)?;
        assert_eq!(db.query_row(
            "SELECT count(*) FROM dm_messages WHERE id IN ('q','a') AND body_hash IS NOT NULL AND request_id IS NULL",
            [], |row| row.get::<_, i64>(0),
        )?, 2);
        assert_eq!(
            db.query_row("SELECT id FROM dm_messages WHERE reply_to='q'", [], |row| {
                row.get::<_, String>(0)
            })?,
            "a"
        );
        cleanup(&mut db, 200 * DAY, false)?;
        assert_eq!(
            db.query_row("SELECT count(*) FROM dm_messages", [], |row| row
                .get::<_, i64>(0))?,
            0
        );
        Ok(())
    }
}
