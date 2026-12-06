use super::Store;
use crate::events;
use crate::model::{Fault, Message, id, now};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};

pub fn get(db: &Connection, id: &str) -> Result<Message> {
    db.query_row("SELECT * FROM dm_messages WHERE id=?", [id], Message::row)
        .optional()?
        .ok_or_else(|| Fault::new("unknown_message", format!("Unknown message {id}")).into())
}
pub fn direct_reply(db: &Connection, parent: &str) -> Result<Option<Message>> {
    Ok(db
        .query_row(
            "SELECT * FROM dm_messages WHERE reply_to=?",
            [parent],
            Message::row,
        )
        .optional()?)
}
pub fn for_request(db: &Connection, owner: &str, key: Option<&str>) -> Result<Option<Message>> {
    let Some(key) = key else { return Ok(None) };
    ensure!(!key.trim().is_empty(), "Request ID cannot be blank");
    Ok(db
        .query_row(
            "SELECT * FROM dm_messages WHERE sender=? AND request_id=?",
            params![owner, key],
            Message::row,
        )
        .optional()?)
}
pub fn status(db: &Connection, message: &Message) -> Result<Value> {
    let mut value = message.record();
    let reply = direct_reply(db, &message.id)?;
    value["answered"] = json!(reply.is_some());
    value["reply"] = json!(reply.map(|r| r.record()));
    Ok(value)
}

const CONTEXT_FROM: &str = "FROM dm_messages m
    WHERE (m.recipient=?1 OR (m.sender=?1 AND m.kind='ask'))
      AND m.body_hash IS NULL AND m.seq>?2
      AND ((m.kind='ask' AND m.completed_at IS NULL)
           OR (m.recipient=?1 AND m.kind!='ask' AND m.seq>(SELECT cursor FROM dm_mailboxes WHERE id=?1)))";

pub fn has_context(db: &Connection, owner: &str) -> Result<bool> {
    Ok(db.query_row(
        &format!("SELECT EXISTS(SELECT 1 {CONTEXT_FROM})"),
        params![owner, 0],
        |r| r.get(0),
    )?)
}

pub struct Draft<'a> {
    pub kind: &'static str,
    pub sender: &'a str,
    pub selector: Option<&'a str>,
    pub body: &'a str,
    pub key: Option<&'a str>,
    pub conversation: Option<&'a str>,
}

impl Draft<'_> {
    pub fn replay(&self, db: &Connection) -> Result<Option<Message>> {
        let Some(previous) = for_request(db, self.sender, self.key)? else {
            return Ok(None);
        };
        let previous_conversation =
            (previous.conversation_id != previous.id).then_some(previous.conversation_id.as_str());
        if previous.kind != self.kind
            || !previous.matches_body(self.body)
            || self.selector.is_some_and(|selector| {
                selector != previous.selector
                    && !(self.kind == "reply" && previous.reply_to.as_deref() == Some(selector))
            })
            || (self.kind != "reply" && self.conversation != previous_conversation)
        {
            return Err(Fault::new(
                "request_conflict",
                "The request ID already belongs to a different message",
            )
            .with(json!({"id":previous.id}))
            .into());
        }
        Ok(Some(previous))
    }
}

fn unresolved(db: &Connection, owner: &str) -> Result<String> {
    let mut s = db.prepare(
        "SELECT id FROM dm_messages m WHERE recipient=? AND kind='ask'
         AND NOT EXISTS(SELECT 1 FROM dm_messages r WHERE r.reply_to=m.id) ORDER BY seq",
    )?;
    let ids: Vec<String> = s
        .query_map([owner], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    match ids.as_slice() {
        [only] => Ok(only.clone()),
        [] => Err(Fault::new(
            "no_pending_question",
            "There is no unanswered question in this mailbox",
        )
        .into()),
        _ => Err(Fault::new(
            "ambiguous_question",
            "Choose a received question with --to-message ID",
        )
        .with(json!({"candidates":ids}))
        .into()),
    }
}

impl Store {
    pub fn append(&mut self, draft: &Draft<'_>, recipient: Option<&str>) -> Result<Message> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(previous) = draft.replay(&tx)? {
            return Ok(previous);
        }
        let message_id = id();
        let parent = if draft.kind == "reply" {
            let parent = match draft.selector {
                Some(p) => p.to_owned(),
                None => unresolved(&tx, draft.sender)?,
            };
            let message = get(&tx, &parent)?;
            if message.recipient != draft.sender {
                return Err(Fault::new(
                    "wrong_recipient",
                    "Only the recipient can reply to this message",
                )
                .into());
            }
            if let Some(reply) = direct_reply(&tx, &parent)? {
                if reply.matches_body(draft.body) {
                    if let Some(key) = draft.key {
                        if reply.request_id.as_deref().is_some_and(|old| old != key) {
                            return Err(Fault::new(
                                "request_conflict",
                                "The existing reply already has a different request ID",
                            )
                            .with(json!({"id":reply.id}))
                            .into());
                        }
                        tx.execute(
                            "UPDATE dm_messages SET request_id=? WHERE id=? AND request_id IS NULL",
                            params![key, reply.id],
                        )?;
                        let result = get(&tx, &reply.id)?;
                        tx.commit()?;
                        return Ok(result);
                    }
                    return Ok(reply);
                }
                return Err(Fault::new(
                    "already_answered",
                    "A different reply already exists for this message",
                )
                .with(json!({"id":reply.id}))
                .into());
            }
            Some(message)
        } else {
            None
        };
        let recipient = parent
            .as_ref()
            .map(|p| p.sender.as_str())
            .or(recipient)
            .ok_or_else(|| Fault::new("unknown_target", "Missing recipient"))?;
        let conversation = if let Some(p) = &parent {
            p.conversation_id.as_str()
        } else if let Some(c) = draft.conversation {
            let belongs: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM dm_messages WHERE conversation_id=?1
                 AND ((sender=?2 AND recipient=?3) OR (sender=?3 AND recipient=?2)))",
                params![c, draft.sender, recipient],
                |r| r.get(0),
            )?;
            if !belongs {
                return Err(Fault::new(
                    "invalid_conversation",
                    "This conversation does not belong to these two mailboxes",
                )
                .into());
            }
            c
        } else {
            &message_id
        };
        let timestamp = now();
        let parent_id = parent.as_ref().map(|p| p.id.as_str());
        let selector = draft.selector.or(parent_id).unwrap_or(recipient);
        tx.execute(
            "INSERT INTO dm_messages(id, conversation_id, kind, sender, recipient, selector,
                 body, request_id, reply_to, created_at, completed_at) VALUES(?,?,?,?,?,?,?,?,?,?,?)",
            params![message_id, conversation, draft.kind, draft.sender, recipient, selector,
                draft.body, draft.key, parent_id, timestamp, (draft.kind!="ask").then_some(timestamp)],
        )?;
        if let Some(parent) = parent_id {
            tx.execute("UPDATE dm_messages SET completed_at=COALESCE(completed_at,?),delivery='submitted',error='' WHERE id=?",params![timestamp,parent])?;
        }
        let result = get(&tx, &message_id)?;
        tx.commit()?;
        events::signal(&self.path);
        Ok(result)
    }

    pub fn inbox(
        &self,
        owner: &str,
        after: Option<i64>,
        limit: i64,
        pending: bool,
    ) -> Result<(Vec<Value>, i64)> {
        let common = "SELECT m.*, EXISTS(SELECT 1 FROM dm_messages r WHERE r.reply_to=m.id) AS answered
            FROM dm_messages m WHERE recipient=?1 AND body_hash IS NULL AND (?2 IS NULL OR seq>?2)
            AND (NOT ?3 OR (kind='ask' AND NOT EXISTS(SELECT 1 FROM dm_messages r WHERE r.reply_to=m.id)))";
        let order = if after.is_some() { "ASC" } else { "DESC" };
        let mut stmt = self
            .db
            .prepare(&format!("{common} ORDER BY seq {order} LIMIT ?4"))?;
        let mut rows = stmt
            .query_map(params![owner, after, pending, limit], |row| {
                let message = Message::row(row)?;
                let mut value = message.record();
                value["answered"] = json!(row.get::<_, bool>("answered")?);
                Ok((message.seq, value))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if after.is_none() {
            rows.reverse()
        }
        let next = rows.last().map_or(after.unwrap_or(0), |r| r.0);
        Ok((rows.into_iter().map(|r| r.1).collect(), next))
    }

    pub fn acknowledge(&self, owner: &str, cursor: i64) -> Result<()> {
        self.db.execute(
            "UPDATE dm_mailboxes SET cursor=MAX(cursor,?) WHERE id=?",
            params![cursor, owner],
        )?;
        Ok(())
    }

    pub fn context(&self, owner: &str, after: i64, limit: i64) -> Result<Value> {
        let mut stmt = self.db.prepare(&format!(
            "SELECT m.* {CONTEXT_FROM} ORDER BY m.seq LIMIT ?3"
        ))?;
        let mut messages = stmt
            .query_map(params![owner, after, limit.saturating_add(1)], |row| {
                let m = Message::row(row)?;
                let mut record = m.record();
                record["direction"] = json!(if m.sender == owner {
                    "outgoing"
                } else {
                    "incoming"
                });
                Ok(record)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let more = messages.len() as i64 > limit;
        if more {
            messages.pop();
        }
        let next = messages
            .last()
            .and_then(|m| m["seq"].as_i64())
            .unwrap_or(after);
        Ok(json!({"messages":messages,"next_cursor":next,"has_more":more}))
    }

    pub fn acknowledge_context(&self, owner: &str, after: i64, next: i64) -> Result<()> {
        self.db.execute(
            "UPDATE dm_mailboxes SET cursor=?3 WHERE id=?1 AND cursor>=?2 AND cursor<?3",
            params![owner, after, next],
        )?;
        Ok(())
    }
}
