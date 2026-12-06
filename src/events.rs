use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use notify::event::ModifyKind;
use notify::{Event, EventKind, RecursiveMode, Watcher};
use rusqlite::{Connection, ErrorCode, OpenFlags};

fn marker(db: &Path) -> PathBuf {
    db.with_added_extension("wake")
}

pub fn signal(db: &Path) {
    if let Ok(mut file) = OpenOptions::new().write(true).open(marker(db)) {
        let _ = file.write_all(&[1]);
    }
}

fn after_writer(db: &Connection, remaining: Option<Duration>) -> Result<()> {
    let maximum = Duration::from_millis(i32::MAX as u64);
    let timeout = remaining.unwrap_or(maximum).min(maximum);
    db.busy_timeout(timeout)?;
    match db.execute_batch("BEGIN IMMEDIATE; ROLLBACK") {
        Err(e) if e.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) && remaining.is_some() => {
            Ok(())
        }
        result => result.context("waiting for the SQLite writer to finish"),
    }
}

pub fn wait<T>(
    db_path: &Path,
    timeout: Option<Duration>,
    mut check: impl FnMut() -> Result<Option<T>>,
) -> Result<Option<T>> {
    let start = Instant::now();
    let remaining = || timeout.map(|limit| limit.saturating_sub(start.elapsed()));
    let ready = check()?;
    if ready.is_some() || remaining() == Some(Duration::ZERO) {
        return Ok(ready);
    }

    let db = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let mode: String = db.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    ensure!(
        mode == "wal",
        "event-driven waiting requires SQLite WAL mode"
    );
    let mut wal = db_path.as_os_str().to_owned();
    wal.push("-wal");
    let marker = marker(db_path);
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&marker)?;
    let (wake, rx) = mpsc::sync_channel(1);
    let (fail, errors) = mpsc::channel::<notify::Error>();
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<Event>| {
        match event {
            Ok(event) if matches!(event.kind, EventKind::Access(_)) => return,
            Ok(event)
                if matches!(
                    event.kind,
                    EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
                ) =>
            {
                let _ = fail.send(notify::Error::generic(
                    "mailbox watch file moved or removed",
                ));
            }
            Err(error) => {
                let _ = fail.send(error);
            }
            Ok(_) => {}
        }
        let _ = wake.try_send(());
    })
    .context("creating the filesystem watcher")?;
    watcher
        .watch(Path::new(&wal), RecursiveMode::NonRecursive)
        .context("watching the SQLite write-ahead log")?;
    watcher
        .watch(&marker, RecursiveMode::NonRecursive)
        .context("watching the mailbox wake file")?;

    loop {
        after_writer(&db, remaining())?;
        let ready = check()?;
        if ready.is_some() || remaining() == Some(Duration::ZERO) {
            return Ok(ready);
        }
        match remaining() {
            None => rx.recv().context("mailbox watcher stopped")?,
            Some(time) => match rx.recv_timeout(time) {
                Ok(()) => (),
                Err(RecvTimeoutError::Timeout) => return check(),
                Err(RecvTimeoutError::Disconnected) => bail!("mailbox watcher stopped"),
            },
        }
        if let Ok(error) = errors.try_recv() {
            return Err(error).context("watching for a mailbox commit");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::OptionalExtension;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use tempfile::TempDir;

    fn database() -> Result<(TempDir, PathBuf)> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("mail.sqlite3");
        let db = Connection::open(&path)?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.execute("CREATE TABLE incoming(body TEXT)", [])?;
        Ok((dir, path))
    }

    #[test]
    fn ready_and_zero_timeout_leave_the_filesystem_untouched() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("absent");
        assert_eq!(wait(&path, None, || Ok(Some(17)))?, Some(17));
        assert_eq!(wait(&path, Some(Duration::ZERO), || Ok(None::<()>))?, None);
        assert_eq!(dir.path().read_dir()?.count(), 0);
        Ok(())
    }

    #[test]
    fn an_idle_mailbox_only_reads_at_start_registration_and_timeout() -> Result<()> {
        let (_dir, path) = database()?;
        let timeout = Duration::from_millis(250);
        let start = Instant::now();
        let mut reads = 0;
        let result = wait(&path, Some(timeout), || {
            reads += 1;
            Ok(None::<()>)
        })?;
        assert_eq!(result, None);
        assert!(start.elapsed() >= timeout);
        assert_eq!(reads, 3);
        Ok(())
    }

    #[test]
    fn a_commit_between_the_first_read_and_registration_is_visible() -> Result<()> {
        let (_dir, path) = database()?;
        let reader = Connection::open(&path)?;
        let writer = Connection::open(&path)?;
        let mut reads = 0;
        let result = wait(&path, Some(Duration::from_secs(5)), || {
            let answer: Option<String> = reader
                .query_row("SELECT body FROM incoming", [], |r| r.get(0))
                .optional()?;
            reads += 1;
            if reads == 1 {
                writer.execute("INSERT INTO incoming VALUES ('answer')", [])?;
            }
            Ok(answer)
        })?;
        assert_eq!(result.as_deref(), Some("answer"));
        assert_eq!(reads, 2);
        Ok(())
    }

    #[test]
    fn one_signal_wakes_all_registered_waiters() -> Result<()> {
        let (_dir, path) = database()?;
        let (armed, notified) = mpsc::channel();
        let ready = AtomicBool::new(false);
        thread::scope(|scope| -> Result<()> {
            let waiters: Vec<_> = (0..2)
                .map(|_| {
                    scope.spawn(|| -> Result<_> {
                        let mut reads = 0;
                        wait(&path, Some(Duration::from_secs(8)), || {
                            reads += 1;
                            if reads == 2 {
                                armed.send(())?;
                            }
                            Ok(ready.load(Ordering::SeqCst).then_some(()))
                        })
                    })
                })
                .collect();
            for _ in &waiters {
                notified.recv_timeout(Duration::from_secs(3))?;
            }
            ready.store(true, Ordering::SeqCst);
            let start = Instant::now();
            signal(&path);
            for waiter in waiters {
                assert_eq!(waiter.join().unwrap()?, Some(()));
            }
            assert!(start.elapsed() < Duration::from_secs(4));
            Ok(())
        })
    }

    #[test]
    fn an_early_wal_notification_waits_for_the_writer_to_finish() -> Result<()> {
        let (_dir, path) = database()?;
        let writer = Connection::open(&path)?;
        let (read, reads) = mpsc::channel();
        let published = AtomicBool::new(false);
        thread::scope(|scope| -> Result<()> {
            let waiter = scope.spawn(|| {
                wait(&path, Some(Duration::from_secs(8)), || {
                    read.send(())?;
                    Ok(published.load(Ordering::SeqCst).then_some(()))
                })
            });
            for _ in 0..2 {
                reads.recv_timeout(Duration::from_secs(3))?;
            }
            writer.execute_batch("BEGIN IMMEDIATE")?;
            signal(&path);
            let during_write = reads.recv_timeout(Duration::from_millis(100));
            published.store(true, Ordering::SeqCst);
            writer.execute_batch("ROLLBACK")?;
            assert_eq!(during_write, Err(RecvTimeoutError::Timeout));
            reads.recv_timeout(Duration::from_secs(3))?;
            assert_eq!(waiter.join().unwrap()?, Some(()));
            Ok(())
        })
    }

    #[test]
    fn a_writer_exiting_after_commit_wakes_a_waiter_without_a_signal() -> Result<()> {
        const CHILD_DB: &str = "DM_TEST_WRITER_EXIT_DB";
        if let Some(path) = std::env::var_os(CHILD_DB) {
            let writer = Connection::open(path)?;
            writer.execute("INSERT INTO incoming VALUES ('answer')", [])?;
            std::process::exit(0);
        }
        let (_dir, path) = database()?;
        let (seen, progress) = mpsc::channel();
        thread::scope(|scope| -> Result<()> {
            let waiter = scope.spawn(|| -> Result<_> {
                let reader = Connection::open(&path)?;
                let mut reads = 0;
                let mut saw_other = false;
                wait(&path, Some(Duration::from_secs(8)), || {
                    let body: Option<String> = reader
                        .query_row(
                            "SELECT body FROM incoming ORDER BY rowid DESC LIMIT 1",
                            [],
                            |row| row.get(0),
                        )
                        .optional()?;
                    reads += 1;
                    if reads == 2 {
                        seen.send("armed")?;
                    }
                    if body.as_deref() == Some("other") && !saw_other {
                        saw_other = true;
                        seen.send("other")?;
                    }
                    Ok(body.filter(|b| b == "answer"))
                })
            });
            assert_eq!(progress.recv_timeout(Duration::from_secs(3))?, "armed");
            let writer = Connection::open(&path)?;
            writer.execute("INSERT INTO incoming VALUES ('other')", [])?;
            assert_eq!(progress.recv_timeout(Duration::from_secs(3))?, "other");
            let start = Instant::now();
            let output = Command::new(std::env::current_exe()?)
                .args(["--exact", thread::current().name().unwrap()])
                .env(CHILD_DB, &path)
                .output()?;
            assert!(output.status.success(), "{output:?}");
            assert_eq!(waiter.join().unwrap()?.as_deref(), Some("answer"));
            assert!(start.elapsed() < Duration::from_secs(4));
            Ok(())
        })
    }
}
