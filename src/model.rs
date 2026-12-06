use rusqlite::Row;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .min(i64::MAX as u128) as i64
}

pub fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[derive(Debug)]
pub struct Fault {
    pub code: &'static str,
    pub message: String,
    pub details: Value,
}
impl Fault {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: json!({}),
        }
    }
    pub fn with(mut self, details: Value) -> Self {
        self.details = details;
        self
    }
}
impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.message.fmt(f)
    }
}
impl std::error::Error for Fault {}

#[derive(Clone, Debug, Serialize)]
pub struct Mailbox {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub cwd: String,
    pub project: String,
    pub cursor: i64,
}
impl Mailbox {
    pub fn row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            name: row.get("name")?,
            provider: row.get("provider")?,
            cwd: row.get("cwd")?,
            project: row.get("project")?,
            cursor: row.get("cursor")?,
        })
    }
    pub fn record(&self) -> Value {
        json!({"id":self.id,"address":self.id,"name":self.name,"provider":self.provider,"cwd":self.cwd,"project":self.project,"registered":true,"state":"registered","reachable":true})
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Message {
    pub seq: i64,
    pub id: String,
    pub conversation_id: String,
    pub kind: String,
    pub sender: String,
    pub recipient: String,
    pub selector: String,
    pub body: String,
    #[serde(skip_serializing)]
    pub body_hash: Option<Vec<u8>>,
    pub request_id: Option<String>,
    pub reply_to: Option<String>,
    pub created_at: i64,
    pub delivery: String,
    pub error: String,
    pub notify_state: String,
    pub notify_error: String,
}
impl Message {
    pub fn row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            seq: row.get("seq")?,
            id: row.get("id")?,
            conversation_id: row.get("conversation_id")?,
            kind: row.get("kind")?,
            sender: row.get("sender")?,
            recipient: row.get("recipient")?,
            selector: row.get("selector")?,
            body: row.get("body")?,
            body_hash: row.get("body_hash")?,
            request_id: row.get("request_id")?,
            reply_to: row.get("reply_to")?,
            created_at: row.get("created_at")?,
            delivery: row.get("delivery")?,
            error: row.get("error")?,
            notify_state: row.get("notify_state")?,
            notify_error: row.get("notify_error")?,
        })
    }
    pub fn matches_body(&self, body: &str) -> bool {
        match &self.body_hash {
            Some(hash) => Sha256::digest(body.as_bytes()).as_slice() == hash,
            None => self.body == body,
        }
    }
    pub fn record(&self) -> Value {
        let mut v = json!(self);
        v["body_expired"] = json!(self.body_hash.is_some());
        v["in_reply_to"] = json!(self.reply_to);
        if self.body_hash.is_some() {
            v["body"] = Value::Null;
        }
        v
    }
}
