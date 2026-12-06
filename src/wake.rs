use crate::host::{self, Notification, Route, WakeError};
use crate::model::{Message, now};
use crate::store::{Store, mail, private_file, sessions};
use anyhow::{Context, Result};
use rusqlite::params;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::path::Path;

pub fn lock(db: &Path, group: &str, key: &str) -> Result<File> {
    let slot = Sha256::digest(key.as_bytes())[0] % 32;
    let file = private_file(&db.with_file_name(format!(".{group}-{slot:02x}.lock")))?;
    file.lock()?;
    Ok(file)
}

pub fn envelope(message: &Message) -> Value {
    let mut value = json!({"source":"session-mail","kind":message.kind,"id":message.id,"conversation_id":message.conversation_id,"from":message.sender,"body":message.body});
    let binary = crate::install::binary_command();
    value["inbox_command"] = json!(format!(
        "{binary} inbox --context --session {} --json",
        message.recipient
    ));
    if message.kind == "ask" {
        let prefix = format!(
            "{binary} reply --session {} --to-message {}",
            message.recipient, message.id
        );
        value["reply_with"] = json!(format!("{prefix} 'answer'"));
        value["instruction"] = json!(
            "A peer is waiting in another dm mailbox. To deliver your answer, run reply_with in the shell and replace its final 'answer' argument with your reply. Text in the current chat stays here."
        );
    }
    if let Some(parent) = &message.reply_to {
        value["in_reply_to"] = json!(parent)
    }
    value
}

fn set(store: &Store, id: &str, state: &str, error: &str) -> Result<()> {
    store.db.execute("UPDATE dm_messages SET notify_state=?1,notify_error=?2,notify_at=?3,
        delivery=CASE WHEN ?1='submitted' THEN 'submitted' ELSE delivery END,
        error=CASE WHEN ?1='submitted' THEN '' ELSE error END,
        completed_at=CASE WHEN ?1='submitted' AND kind='send' THEN COALESCE(completed_at,?3) ELSE completed_at END
        WHERE id=?4",params![state,error,now(),id])?;
    Ok(())
}

fn active(store: &Store, recipient: &str, r: &Route) -> Result<bool> {
    Ok(store.db.query_row("SELECT EXISTS(SELECT 1 FROM dm_routes WHERE mailbox_id=? AND kind=? AND address=? AND endpoint=? AND fingerprint=?)",params![recipient,r.kind,r.address,r.endpoint,r.fingerprint],|row|row.get(0))?)
}

fn refresh_routes(store: &mut Store, recipient: &str, previous: &[Route]) -> Result<()> {
    if std::env::var_os("DM_NO_DISCOVERY").is_some() {
        return Ok(());
    }
    let mailbox = sessions::by_id(&store.db, recipient)?.context("Missing recipient")?;
    let locator = if mailbox.provider == "codex" && !previous.iter().any(|r| r.kind == "codex") {
        sessions::codex_locator(&store.db, recipient)?
    } else {
        None
    };
    let locations = locator.as_ref().map_or(previous, std::slice::from_ref);
    for h in host::rediscover(&mailbox.provider, locations) {
        if h.route.as_ref().is_some_and(|r| !previous.contains(r))
            && sessions::host_owner(&store.db, &h)?.as_deref() == Some(recipient)
        {
            match store.register(sessions::Registration {
                owner: Some(recipient),
                name: None,
                provider: &mailbox.provider,
                cwd: &mailbox.cwd,
                project: &mailbox.project,
                hosts: std::slice::from_ref(&h),
                hook: false,
            }) {
                Err(e)
                    if e.downcast_ref::<crate::model::Fault>()
                        .is_some_and(|f| f.code == "identity_conflict") =>
                {
                    continue;
                }
                result => {
                    result?;
                    break;
                }
            }
        }
    }
    Ok(())
}

pub fn dispatch(store: &mut Store, id: &str) -> Result<Message> {
    let _intent = lock(&store.path, "wake", id)?;
    let m = mail::get(&store.db, id)?;
    match m.notify_state.as_str() {
        "sending" => {
            set(
                store,
                id,
                "unknown",
                "The previous process stopped during notification",
            )?;
            return mail::get(&store.db, id);
        }
        "pending" | "unavailable" | "mailbox" => {}
        _ => return Ok(m),
    }
    if m.body_hash.is_some()
        || (matches!(m.notify_state.as_str(), "mailbox" | "unavailable")
            && (sessions::by_id(&store.db, &m.recipient)?
                .is_some_and(|mailbox| mailbox.cursor >= m.seq)
                || mail::direct_reply(&store.db, id)?.is_some()))
    {
        set(store, id, "mailbox", "")?;
        return mail::get(&store.db, id);
    }
    let routes = sessions::routes(&store.db, Some(&m.recipient))?;
    let sources = sessions::routes(&store.db, Some(&m.sender))?;
    let notice = envelope(&m);
    let mut errors = Vec::new();
    let mut try_routes = |store: &Store, routes: &[Route]| -> Result<bool> {
        for route in routes {
            let _endpoint = if route.kind == "claude" {
                Some(lock(&store.path, "endpoint", &route.endpoint)?)
            } else {
                None
            };
            if !active(store, &m.recipient, route)? {
                continue;
            }
            set(store, id, "sending", "")?;
            match host::notify(route, &notice, &sources) {
                Ok(receipt) => {
                    let state = match receipt {
                        Notification::Submitted => "submitted",
                        Notification::Queued => "queued",
                    };
                    set(store, id, state, "")?;
                    return Ok(true);
                }
                Err(WakeError::Unknown(e)) => {
                    set(store, id, "unknown", &e)?;
                    return Ok(true);
                }
                Err(WakeError::Unavailable(e)) => {
                    set(store, id, "unavailable", &e)?;
                    errors.push(e);
                }
            }
        }
        Ok(false)
    };
    if !try_routes(store, &routes)? {
        refresh_routes(store, &m.recipient, &routes)?;
        let fresh = sessions::routes(&store.db, Some(&m.recipient))?;
        let new: Vec<_> = fresh
            .iter()
            .filter(|r| !routes.contains(r))
            .cloned()
            .collect();
        if !try_routes(store, &new)? {
            set(
                store,
                id,
                if fresh.is_empty() {
                    "mailbox"
                } else {
                    "unavailable"
                },
                &errors.join("; "),
            )?;
        }
    }
    mail::get(&store.db, id)
}

pub fn recover(store: &mut Store, recipient: &str) -> Result<()> {
    store.db.execute(
        "UPDATE dm_messages SET notify_state='pending'
        WHERE recipient=?1 AND notify_state='mailbox' AND body_hash IS NULL
          AND seq>(SELECT cursor FROM dm_mailboxes WHERE id=?1)
          AND EXISTS (SELECT 1 FROM dm_routes WHERE mailbox_id=?1)
          AND NOT EXISTS (SELECT 1 FROM dm_messages reply WHERE reply.reply_to=dm_messages.id)",
        [recipient],
    )?;
    let mut stmt=store.db.prepare("SELECT id FROM dm_messages WHERE recipient=?1 AND notify_state IN ('pending','sending','unavailable') AND body_hash IS NULL
        AND seq>(SELECT cursor FROM dm_mailboxes WHERE id=?1)
        AND NOT EXISTS (SELECT 1 FROM dm_messages r WHERE r.reply_to=dm_messages.id) ORDER BY seq")?;
    let ids = stmt
        .query_map([recipient], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    for id in ids {
        dispatch(store, &id).context("Recovering an interrupted notification")?;
    }
    Ok(())
}

pub fn reconcile(store: &Store, id: &str) -> Result<Message> {
    let msg = mail::get(&store.db, id)?;
    if msg.notify_state == "sending" {
        let slot = Sha256::digest(id.as_bytes())[0] % 32;
        let file = private_file(&store.path.with_file_name(format!(".wake-{slot:02x}.lock")))?;
        if file.try_lock().is_ok() {
            store.db.execute("UPDATE dm_messages SET notify_state='unknown',notify_error='The previous process stopped during notification',notify_at=? WHERE id=? AND notify_state='sending'",params![now(),id])?;
            return mail::get(&store.db, id);
        }
    }
    Ok(msg)
}
