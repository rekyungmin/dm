pub mod mail;
pub mod retention;
pub mod sessions;

use crate::model::Fault;
use anyhow::{Context, Result};
use rusqlite::{Connection, TransactionBehavior};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

const SCHEMA_VERSION: i64 = 3;

pub fn path() -> Result<PathBuf> {
    let env_path = |key: &str| {
        env::var_os(key)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let home = env_path("DM_HOME")
        .or_else(|| env_path("SESSION_MAIL_HOME"))
        .or_else(|| env_path("XDG_STATE_HOME").map(|p| p.join("session-mail")))
        .or_else(|| env_path("HOME").map(|p| p.join(".local/state/session-mail")))
        .context("Set DM_HOME or HOME to a local state directory")?;
    Ok(std::path::absolute(home)?.join("mail.sqlite3"))
}

pub fn private_file(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
}

pub struct Store {
    pub db: Connection,
    pub path: PathBuf,
}

fn needs_schema(db: &Connection) -> Result<bool> {
    let (version, empty): (i64, bool) = db.query_row(
        "SELECT user_version, NOT EXISTS (SELECT 1 FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*')
         FROM pragma_user_version",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    match (version, empty) {
        (SCHEMA_VERSION, _) => Ok(false),
        (0, true) => Ok(true),
        _ => Err(Fault::new(
            "unsupported_schema",
            format!("This dm requires database version {SCHEMA_VERSION}. Found version {version}."),
        )
        .into()),
    }
}

pub(super) fn initialize(db: &mut Connection) -> Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if needs_schema(&tx)? {
        tx.execute_batch(include_str!("schema.sql"))?;
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    }
    tx.commit()?;
    Ok(())
}

impl Store {
    pub fn open(path: PathBuf) -> Result<Self> {
        let root = path.parent().context("Missing state directory")?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root)?;
        private_file(&path)?;
        let mut db = Connection::open(&path)?;
        db.busy_timeout(Duration::from_secs(10))?;
        db.pragma_update(None, "foreign_keys", true)?;
        let journal = |db: &Connection| {
            db.pragma_query_value(None, "journal_mode", |r| r.get::<_, String>(0))
        };
        if needs_schema(&db)? || journal(&db)? != "wal" {
            let lock = private_file(&root.join(".init.lock"))?;
            lock.lock()?;
            initialize(&mut db)?;
            if journal(&db)? != "wal" {
                db.pragma_update(None, "journal_mode", "WAL")?;
            }
        }
        Ok(Self { db, path })
    }
}
