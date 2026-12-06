use super::{Entry, History, Provider, Session, action::current_target, state, text};
use crate::{
    model::Fault,
    output,
    store::{self, Store},
};
use anyhow::{Result, bail, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, env, path::Path, time::Duration};

const MAX_ENTRIES: usize = 128;
const MAX_ENTRY_BYTES: usize = 12 * 1024;
const MAX_BYTES: usize = 64 * 1024;

pub(super) struct Snapshot {
    pub entries: Vec<Entry>,
    pub truncated: bool,
    pub continuity: &'static str,
    pub position: Option<String>,
}

type Position = Vec<(String, String)>;

pub(super) fn snapshot(history: History, previous: Option<&str>) -> Result<Snapshot> {
    let previous: Position = previous
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or_default();
    let mut truncated = history.truncated;
    let mut entries = Vec::new();
    let mut position = Position::new();
    let mut used = 0;
    for mut entry in history.entries.into_iter().rev() {
        entry.text = text::redact(&entry.text);
        let end = entry.text.floor_char_boundary(MAX_ENTRY_BYTES);
        if end < entry.text.len() {
            entry.text.truncate(end);
            truncated = true;
        }
        used += entry.text.len() + entry.key.len();
        if used > MAX_BYTES || entries.len() == MAX_ENTRIES {
            truncated = true;
            break;
        }
        let revision = Sha256::new()
            .chain_update(&entry.role)
            .chain_update([0])
            .chain_update(&entry.text)
            .finalize();
        position.push((entry.key.clone(), format!("{revision:x}")));
        entries.push(entry);
    }
    entries.reverse();
    position.reverse();
    let anchor = previous
        .last()
        .and_then(|(key, _)| entries.iter().rposition(|e| e.key == *key));
    let continuity = if previous.is_empty() {
        "snapshot"
    } else if let Some(anchor) = anchor {
        let revisions: HashMap<_, _> = previous
            .iter()
            .map(|(key, revision)| (key, revision))
            .collect();
        entries = entries
            .into_iter()
            .enumerate()
            .filter_map(|(i, entry)| {
                let changed = revisions
                    .get(&entry.key)
                    .is_some_and(|revision| **revision != position[i].1);
                (i > anchor || changed).then_some(entry)
            })
            .collect();
        "delta"
    } else {
        truncated = true;
        "previous_position_missing"
    };
    let position = if position.is_empty() {
        None
    } else {
        Some(serde_json::to_string(&position)?)
    };
    Ok(Snapshot {
        entries,
        truncated,
        continuity,
        position,
    })
}

pub(super) fn correspondence(store: &mut Store, source: &Session) -> Result<Value> {
    let address = format!("{}/{}", source.provider, source.id);
    let scope = source.provider.profile()?;
    let mut owner = state::known_mailbox(&store.db, source.provider, &scope, &source.id)?;
    if owner.is_none()
        && let [candidate] = crate::store::sessions::aliases(&store.db, &address)?.as_slice()
    {
        let routes = crate::store::sessions::routes(&store.db, Some(&candidate.id))?;
        let hosts = if Provider::current()?.as_ref() == Some(&(source.provider, source.id.clone()))
        {
            crate::host::current(None).unwrap_or_default()
        } else {
            crate::host::rediscover(&source.provider.to_string(), &[])
        };
        if hosts
            .iter()
            .any(|h| h.alias == address && h.route.as_ref().is_some_and(|r| routes.contains(r)))
        {
            owner = Some(candidate.id.clone());
        }
    }
    let Some(owner) = owner else {
        return Ok(Value::Null);
    };
    let mut page = store.context(&owner, 0, 12)?;
    if let Some(rows) = page.get_mut("messages").and_then(Value::as_array_mut) {
        for row in rows {
            if let Some(body) = row["body"].as_str() {
                let visible = super::text::redact(body);
                row["body"] = json!(&visible[..visible.floor_char_boundary(2048)]);
            }
        }
    }
    Ok(page)
}

fn read_store(path: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_secs(3))?;
    match db.query_row("PRAGMA schema_version", [], |r| r.get::<_, i64>(0)) {
        Ok(_) => Ok(db),
        Err(rusqlite::Error::SqliteFailure(error, _))
            if matches!(
                error.code,
                rusqlite::ErrorCode::ReadOnly
                    | rusqlite::ErrorCode::PermissionDenied
                    | rusqlite::ErrorCode::CannotOpen
            ) =>
        {
            store::retention::preview(path)
        }
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn hook_instruction(
    db: &Connection,
    provider: Provider,
    native: &str,
    event_source: Option<&str>,
) -> Result<Option<String>> {
    let exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='dm_handoff_members')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(None);
    }
    let handoff: Option<(String,String)> = db.query_row(
        "SELECT h.ticket,h.status FROM dm_handoff_members m JOIN dm_handoffs h ON h.id=m.link
         WHERE m.provider=? AND m.profile=? AND m.native_id=? AND h.source!=m.provider
         AND h.payload IS NOT NULL AND h.status IN ('ready','sending','submitted','uncertain','received')",
        params![provider.to_string(),provider.profile()?,native], |r| Ok((r.get(0)?,r.get(1)?)),
    ).optional()?;
    let Some((ticket, status)) = handoff else {
        return Ok(None);
    };
    let binary = crate::install::binary_command();
    let read = format!("{binary} resume --ticket {ticket} --context --json");
    if status != "received" {
        return Ok(Some(format!(
            "This session has an unread dm handoff. Read it once with {read} in this session's working directory and continue the pending work."
        )));
    }
    Ok(matches!(event_source, Some("compact" | "resume")).then(|| format!("This session previously received a dm handoff. If you need its earlier context, read it with {read}. Reconcile it with this session's later work before acting.")))
}

pub(crate) fn cached_context(as_json: bool) -> Result<bool> {
    let (provider, native) = current_target()?;
    let path = store::path()?;
    if !path.is_file() {
        return Ok(false);
    }
    let db = read_store(&path)?;
    let exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='dm_handoff_members')",
        [],
        |r| r.get(0),
    )?;
    if !exists {
        return Ok(false);
    }
    if let Some(link) = state::find(&db, provider, &provider.profile()?, &native)? {
        let h = state::get(&db, &link)?;
        if h.from != provider && state::cached(&db, &link)? {
            drop(db);
            redeem(&h.ticket, as_json)?;
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn redeem(ticket: &str, as_json: bool) -> Result<()> {
    ensure!(
        uuid::Uuid::try_parse(ticket).is_ok(),
        "Invalid handoff ticket"
    );
    let (provider, native) = current_target()?;
    let path = store::path()?;
    let db = read_store(&path)?;
    let h = state::for_ticket(&db, ticket)?;
    let member = state::member(&db, &h.link, provider)?;
    if provider == h.from || member != Some((provider.profile()?, native.clone())) {
        return Err(Fault::new(
            "wrong_recipient",
            "This ticket belongs to a different native recipient.",
        )
        .into());
    }
    let location = h.workspace.resolve()?;
    if !location.accepts(&env::current_dir()?)? {
        return Err(Fault::new(
            "wrong_worktree",
            format!("Run the receiving command from {}.", location.cwd.display()),
        )
        .into());
    }
    let payload: Option<String> = db.query_row(
        "SELECT payload FROM dm_handoffs WHERE id=? AND ticket=?",
        params![h.link, ticket],
        |r| r.get(0),
    )?;
    let Some(payload) = payload else {
        bail!(
            "The cached context is unavailable or expired. Select the saved source to start a fresh handoff."
        )
    };
    let mut value: Value = serde_json::from_str(&payload)?;
    value["workspace"] = json!(location);
    output::write(&value, as_json)?;
    drop(db);
    let ack = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(anyhow::Error::from)
        .and_then(|mut db| {
            db.busy_timeout(Duration::from_secs(2))?;
            state::acknowledge(&mut db, ticket)
        });
    if ack.is_err() {
        eprintln!(
            "Read the handoff context. To record receipt from a read-only agent, enter ! dm resume --context in this CLI before switching back."
        );
    }
    Ok(())
}
