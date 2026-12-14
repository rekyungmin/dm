mod action;
mod context;
mod selection;
mod state;
mod text;
mod workspace;

use crate::host::{claude, codex};
use crate::model::Fault;
use anyhow::{Context, Result, ensure};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::{
    env, fmt,
    path::{Path, PathBuf},
    process::Command,
};

pub(crate) use action::{resume, switch};
pub(crate) use context::{cached_context, hook_instruction, redeem};
pub(crate) use state::{cleanup, note_mailbox, usage};
pub(crate) use text::choice_label;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Provider {
    Claude,
    Codex,
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        })
    }
}

impl Provider {
    fn other(self) -> Self {
        match self {
            Self::Claude => Self::Codex,
            Self::Codex => Self::Claude,
        }
    }

    fn profile_setting(self) -> Result<(&'static str, PathBuf)> {
        let (key, default) = match self {
            Self::Claude => ("CLAUDE_CONFIG_DIR", ".claude"),
            Self::Codex => ("CODEX_HOME", ".codex"),
        };
        let path = env::var_os(key)
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .or_else(|| env::var_os("HOME").map(|p| PathBuf::from(p).join(default)))
            .context("No local agent profile")?;
        let path = path
            .canonicalize()
            .or_else(|_| std::path::absolute(&path))?;
        Ok((key, path))
    }

    fn profile(self) -> Result<String> {
        let (_, path) = self.profile_setting()?;
        let socket = if self == Self::Codex {
            codex::handoff::configured_socket()
        } else {
            None
        };
        Ok(serde_json::to_string(&(path, socket))?)
    }

    fn list(self) -> Result<Vec<Session>> {
        match self {
            Self::Claude => claude::handoff::list(),
            Self::Codex => codex::handoff::list(),
        }
    }

    fn lookup(self, id: &str) -> Result<Session> {
        let session = match self {
            Self::Claude => claude::handoff::lookup(id),
            Self::Codex => codex::handoff::lookup(id),
        }?;
        ensure!(
            session.provider == self && session.id == id,
            "Host returned a different session"
        );
        Ok(session)
    }

    fn named(self, name: &str) -> Result<Vec<Session>> {
        match self {
            Self::Claude => claude::handoff::named(name),
            Self::Codex => codex::handoff::named(name),
        }
    }

    fn in_directory(self, cwd: &Path) -> Result<Vec<Session>> {
        match self {
            Self::Claude => claude::handoff::in_directory(cwd),
            Self::Codex => codex::handoff::in_directory(cwd),
        }
    }

    fn history(self, id: &str) -> Result<History> {
        match self {
            Self::Claude => claude::handoff::history(id),
            Self::Codex => codex::handoff::history(id),
        }
    }

    fn start(self, cwd: &Path, ticket: &str) -> Result<String> {
        match self {
            Self::Claude => claude::handoff::start(cwd, ticket),
            Self::Codex => codex::handoff::start(cwd, ticket),
        }
    }

    fn deliver(self, id: &str, prompt: &str, ticket: &str) -> Result<()> {
        match self {
            Self::Claude => claude::handoff::deliver(id, prompt, ticket),
            Self::Codex => codex::handoff::deliver(id, prompt, ticket),
        }
    }

    fn current() -> Result<Option<(Self, String)>> {
        let get = |key| env::var(key).ok().filter(|id| !id.is_empty());
        let current = match (get("CLAUDE_CODE_SESSION_ID"), get("CODEX_THREAD_ID")) {
            (Some(id),None) => Some((Self::Claude,id)),
            (None,Some(id)) => Some((Self::Codex,id)),
            (None,None) => None,
            _ => return Err(Fault::new("identity_conflict","Both Claude and Codex identify this shell. Open a separate terminal and select the source conversation.").into()),
        };
        if let Some((_, id)) = &current {
            ensure!(native_id(id), "Invalid native session ID");
        }
        Ok(current)
    }
}

fn native_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 256
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && id != "."
        && id != ".."
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Session {
    pub provider: Provider,
    pub id: String,
    pub title: String,
    pub cwd: PathBuf,
    pub updated: i64,
    pub preview: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Entry {
    pub key: String,
    pub role: String,
    pub text: String,
}

#[derive(Debug, Default)]
pub(crate) struct History {
    pub entries: Vec<Entry>,
    pub truncated: bool,
    pub has_answered: bool,
    pub user_requests: usize,
}

impl History {
    fn fresh_receiver(&self) -> bool {
        !self.truncated && self.user_requests <= 1 && !self.has_answered
    }

    fn first_user_key(&self) -> Option<&str> {
        self.entries
            .iter()
            .find(|e| e.role == "user")
            .map(|e| e.key.as_str())
    }
}

pub(crate) fn clean_command(cmd: &mut Command) {
    for key in [
        "CLAUDE_CODE_SESSION_ID",
        "CLAUDE_CODE_MESSAGING_SOCKET",
        "CLAUDECODE",
        "CODEX_THREAD_ID",
        "CODEX_SESSION_ID",
        "CODEX_TOOL_CALL_ID",
        "ORCA_AGENT_SESSION_ID",
        "ORCA_TERMINAL_HANDLE",
        "ORCA_PANE_KEY",
        "ORCA_AGENT_PANE",
        "DM_SESSION_ID",
        "DM_RUN_SESSION_ID",
        "DM_RESUME_KEY",
    ] {
        cmd.env_remove(key);
    }
}
