use super::{History, Provider, Session, workspace::Workspace};
use crate::{
    model::{Fault, id, now},
    store::{self, Store},
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::fs::File;

const SCHEMA:&str = "
CREATE TABLE IF NOT EXISTS dm_handoffs (
 id TEXT PRIMARY KEY NOT NULL, workspace TEXT NOT NULL, source TEXT NOT NULL,
 ticket TEXT NOT NULL UNIQUE, status TEXT NOT NULL, task TEXT, payload TEXT, tip TEXT,
 updated INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS dm_handoff_members (
 link TEXT NOT NULL REFERENCES dm_handoffs(id), provider TEXT NOT NULL, profile TEXT NOT NULL,
 native_id TEXT NOT NULL, cursor TEXT, PRIMARY KEY(link,provider), UNIQUE(provider,profile,native_id)
);
CREATE TABLE IF NOT EXISTS dm_handoff_mailboxes (
 provider TEXT NOT NULL, profile TEXT NOT NULL, native_id TEXT NOT NULL, mailbox TEXT NOT NULL REFERENCES dm_mailboxes(id),
 PRIMARY KEY(provider,profile,native_id)
);
CREATE TABLE IF NOT EXISTS dm_handoff_choices (
 provider TEXT NOT NULL, profile TEXT NOT NULL, native_id TEXT NOT NULL, source_profile TEXT NOT NULL,
 candidates TEXT NOT NULL, first_request TEXT, user_requests INTEGER NOT NULL, updated INTEGER NOT NULL,
 PRIMARY KEY(provider,profile,native_id)
);";

pub(super) fn init(db: &Connection) -> Result<()> {
    db.execute_batch(SCHEMA)?;
    Ok(())
}

pub(super) fn cached(db: &Connection, link: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT payload IS NOT NULL FROM dm_handoffs WHERE id=?",
        [link],
        |r| r.get(0),
    )?)
}

pub(super) fn offer_choices(
    db: &Connection,
    receiver: &Session,
    history: &History,
    addresses: &[&str],
) -> Result<()> {
    db.execute(
        "INSERT INTO dm_handoff_choices(provider,profile,native_id,source_profile,candidates,first_request,user_requests,updated)
         VALUES(?,?,?,?,?,?,?,?) ON CONFLICT(provider,profile,native_id) DO UPDATE SET
         source_profile=excluded.source_profile,candidates=excluded.candidates,first_request=excluded.first_request,
         user_requests=excluded.user_requests,updated=excluded.updated",
        params![receiver.provider.to_string(),receiver.provider.profile()?,receiver.id,receiver.provider.other().profile()?,
            serde_json::to_string(addresses)?,history.first_user_key(),i64::try_from(history.user_requests)?,now()],
    )?;
    Ok(())
}

pub(super) fn confirms_choice(
    db: &Connection,
    receiver: &Session,
    source: &Session,
    history: &History,
) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM dm_handoff_choices c, json_each(c.candidates) candidate
         WHERE c.provider=? AND c.profile=? AND c.native_id=? AND c.source_profile=? AND candidate.value=?
         AND (c.first_request IS NULL OR c.first_request=?) AND ? BETWEEN c.user_requests AND c.user_requests+1)",
        params![receiver.provider.to_string(),receiver.provider.profile()?,receiver.id,source.provider.profile()?,
            format!("{}/{}",source.provider,source.id),history.first_user_key(),i64::try_from(history.user_requests)?],
        |r| r.get(0),
    )?)
}

pub(crate) fn note_mailbox(
    db: &Connection,
    provider: Provider,
    native_id: &str,
    mailbox: &str,
) -> Result<()> {
    init(db)?;
    db.execute("INSERT INTO dm_handoff_mailboxes VALUES (?,?,?,?) ON CONFLICT(provider,profile,native_id) DO UPDATE SET mailbox=excluded.mailbox",
        params![provider.to_string(),provider.profile()?,native_id,mailbox])?;
    Ok(())
}

pub(super) fn known_mailbox(
    db: &Connection,
    provider: Provider,
    profile: &str,
    id: &str,
) -> Result<Option<String>> {
    Ok(db.query_row("SELECT mailbox FROM dm_handoff_mailboxes WHERE provider=? AND profile=? AND native_id=?",
        params![provider.to_string(),profile,id],|r| r.get(0)).optional()?)
}

pub(crate) fn usage(db: &Connection) -> Result<(i64, i64)> {
    let exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='dm_handoffs')",
        [],
        |r| r.get(0),
    )?;
    if !exists {
        return Ok((0, 0));
    }
    Ok(db.query_row(
        "SELECT count(*),coalesce(sum(length(CAST(payload AS BLOB))),0) FROM dm_handoffs",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?)
}

pub(super) fn find(
    db: &Connection,
    provider: Provider,
    scope: &str,
    native_id: &str,
) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT link FROM dm_handoff_members WHERE provider=? AND profile=? AND native_id=?",
            params![provider.to_string(), scope, native_id],
            |r| r.get(0),
        )
        .optional()?)
}

pub(super) fn member(
    db: &Connection,
    link: &str,
    provider: Provider,
) -> Result<Option<(String, String)>> {
    Ok(db
        .query_row(
            "SELECT profile,native_id FROM dm_handoff_members WHERE link=? AND provider=?",
            params![link, provider.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

pub(super) fn bind(
    db: &Connection,
    link: &str,
    provider: Provider,
    scope: &str,
    native_id: &str,
) -> Result<()> {
    if let Some((existing, id)) = member(db, link, provider)? {
        ensure!(
            existing == scope && id == native_id,
            "This conversation is already linked to a different {provider} session"
        );
    } else {
        if find(db, provider, scope, native_id)?.is_some() {
            return Err(Fault::new("session_in_use","That receiving session belongs to another handoff. Open it in a new session instead.").into());
        }
        db.execute(
            "INSERT INTO dm_handoff_members (link,provider,profile,native_id) VALUES (?,?,?,?)",
            params![link, provider.to_string(), scope, native_id],
        )?;
        db.execute(
            "DELETE FROM dm_handoff_choices WHERE provider=? AND profile=? AND native_id=?",
            params![provider.to_string(), scope, native_id],
        )?;
    }
    Ok(())
}

pub(super) fn locate(
    store: &mut Store,
    from: Provider,
    native_id: &str,
    workspace: &Workspace,
) -> Result<String> {
    let scope = from.profile()?;
    let tx = store
        .db
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let link = if let Some(id) = find(&tx, from, &scope, native_id)? {
        id
    } else {
        let link = id();
        tx.execute("INSERT INTO dm_handoffs(id,workspace,source,ticket,status,updated) VALUES (?,?,?,?,'new',?)",
            params![link,serde_json::to_string(workspace)?,from.to_string(),id(),now()])?;
        bind(&tx, &link, from, &scope, native_id)?;
        link
    };
    tx.commit()?;
    Ok(link)
}

pub(super) fn lock(store: &Store, link: &str) -> Result<File> {
    ensure!(uuid::Uuid::try_parse(link).is_ok(), "Invalid handoff link");
    let file = store::private_file(&store.path.with_file_name(format!(".handoff-{link}.lock")))?;
    file.lock()?;
    Ok(file)
}

pub(super) struct Handoff {
    pub link: String,
    pub workspace: Workspace,
    pub from: Provider,
    pub ticket: String,
    pub status: String,
    pub task: Option<String>,
}

pub(super) fn get(db: &Connection, link: &str) -> Result<Handoff> {
    let (location, provider, ticket, status, task): (
        String,
        String,
        String,
        String,
        Option<String>,
    ) = db.query_row(
        "SELECT workspace,source,ticket,status,task FROM dm_handoffs WHERE id=?",
        [link],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?;
    let from = match provider.as_str() {
        "claude" => Provider::Claude,
        "codex" => Provider::Codex,
        _ => anyhow::bail!("Invalid handoff provider"),
    };
    Ok(Handoff {
        link: link.into(),
        workspace: serde_json::from_str(&location)?,
        from,
        ticket,
        status,
        task,
    })
}

pub(super) fn for_ticket(db: &Connection, ticket: &str) -> Result<Handoff> {
    let link: Option<String> = db
        .query_row("SELECT id FROM dm_handoffs WHERE ticket=?", [ticket], |r| {
            r.get(0)
        })
        .optional()?;
    get(
        db,
        &link.ok_or_else(|| {
            Fault::new(
                "unknown_ticket",
                "This handoff is unknown or has been superseded.",
            )
        })?,
    )
}

pub(super) fn status(db: &Connection, link: &str, state: &str) -> Result<()> {
    db.execute(
        "UPDATE dm_handoffs SET status=?,updated=? WHERE id=?",
        params![state, now(), link],
    )?;
    Ok(())
}

pub(super) fn cursor(db: &Connection, link: &str, source: Provider) -> Result<Option<String>> {
    Ok(db.query_row(
        "SELECT cursor FROM dm_handoff_members WHERE link=? AND provider=?",
        params![link, source.to_string()],
        |r| r.get(0),
    )?)
}

pub(super) fn acknowledge(db: &mut Connection, ticket: &str) -> Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let changed=tx.execute("UPDATE dm_handoffs SET status='received',updated=? WHERE ticket=? AND payload IS NOT NULL AND status!='received'",params![now(),ticket])?;
    if changed == 1 {
        tx.execute("UPDATE dm_handoff_members AS m SET cursor=h.tip FROM dm_handoffs AS h WHERE h.ticket=? AND m.link=h.id AND m.provider=h.source AND h.tip IS NOT NULL",[ticket])?;
    }
    tx.commit()?;
    Ok(())
}

pub(crate) fn cleanup(db: &Connection, cutoff: i64, dry: bool) -> Result<i64> {
    let exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='dm_handoffs')",
        [],
        |r| r.get(0),
    )?;
    if !exists {
        return Ok(0);
    }
    let count = db.query_row(
        "SELECT COUNT(*) FROM dm_handoffs WHERE updated<=? AND status='received' AND payload IS NOT NULL",
        [cutoff],
        |r| r.get(0),
    )?;
    if !dry {
        let has_choices: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='dm_handoff_choices')",
            [],
            |r| r.get(0),
        )?;
        if has_choices {
            db.execute("DELETE FROM dm_handoff_choices WHERE updated<=?", [cutoff])?;
        }
        db.execute(
            "UPDATE dm_handoffs SET payload=NULL,task=NULL WHERE updated<=? AND status='received' AND payload IS NOT NULL",
            [cutoff],
        )
        .context("Expire cached handoff context")?;
    }
    Ok(count)
}
