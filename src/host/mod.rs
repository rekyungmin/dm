pub(crate) mod claude;
pub(crate) mod codex;
mod command;
mod orca;
mod orca_identity;
mod unix;

use std::{env, fmt, thread, time::Duration};

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Host {
    pub key: String,
    pub alias: String,
    pub provider: String,
    pub name: String,
    pub cwd: String,
    pub route: Option<Route>,
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct Route {
    pub kind: String,
    pub address: String,
    pub endpoint: String,
    pub fingerprint: String,
}

#[derive(Debug)]
pub enum WakeError {
    Unavailable(String),
    Unknown(String),
}

impl fmt::Display for WakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(detail) | Self::Unknown(detail) => f.write_str(detail),
        }
    }
}

impl std::error::Error for WakeError {}

impl WakeError {
    fn unavailable(error: impl fmt::Display) -> Self {
        Self::Unavailable(error.to_string())
    }

    fn unknown(error: impl fmt::Display) -> Self {
        Self::Unknown(error.to_string())
    }
}

type Inventory = (Vec<Host>, Vec<String>);
const DISCOVERY_BUDGET: Duration = Duration::from_secs(8);

pub(crate) use claude::currently_claims as claude_currently_claims;
pub use codex::denied_codex_identity;
pub use codex::lifecycle_host as codex_lifecycle_host;
pub use codex::lifecycle_id as codex_lifecycle_id;

pub fn codex_lifecycle_orca(id: &str) -> Option<Host> {
    let owner = orca::Owner::from_env().ok()?;
    if !owner.is_present() {
        return None;
    }
    let candidate = orca::current_for(&owner, Some(("codex", id))).ok()?;
    (candidate.host.provider == "codex" && candidate.native_id.as_deref() == Some(id))
        .then_some(candidate.host)
}

fn setting(key: &str) -> Option<String> {
    env::var(key).ok().filter(|v| !v.is_empty())
}

fn field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key)?.as_str().filter(|s| !s.is_empty())
}

fn identity(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn native_identity<'a>(
    hook: Option<&'a Value>,
    claude_id: Option<&'a str>,
    thread: Option<&'a str>,
) -> Result<Option<(&'static str, &'a str)>> {
    let claude = if let Some(hook) = hook {
        ensure!(
            hook.get("hook_event_name")
                .is_none_or(|event| event.as_str() == Some("SessionStart")),
            "only a Claude SessionStart hook can bind its session"
        );
        let id = field(hook, "session_id")
            .ok_or_else(|| anyhow::anyhow!("Claude hook has no session_id"))?;
        ensure!(
            claude_id.is_none_or(|env_id| env_id == id),
            "Claude hook and environment identify different sessions"
        );
        Some(id)
    } else {
        claude_id
    };
    let value = match (claude, thread) {
        (Some(_), Some(_)) => bail!("both Claude and Codex claim the current session"),
        (Some(id), None) => Some(("claude", id)),
        (None, Some(id)) => Some(("codex", id)),
        (None, None) => None,
    };
    ensure!(
        value.is_none_or(|(_, id)| identity(id)),
        "invalid native session identifier"
    );
    Ok(value)
}

pub fn current(hook: Option<&Value>) -> Result<Vec<Host>> {
    let claude_id = setting("CLAUDE_CODE_SESSION_ID");
    let thread = setting("CODEX_THREAD_ID");
    let native = native_identity(hook, claude_id.as_deref(), thread.as_deref())?;
    let claude_marked = hook.is_some()
        || claude_id.is_some()
        || ["CLAUDECODE", "CLAUDE_CODE_MESSAGING_SOCKET"]
            .iter()
            .any(|key| setting(key).is_some());
    let codex_marked = thread.is_some()
        || ["CODEX_SESSION_ID", "CODEX_TOOL_CALL_ID", "CODEX_SANDBOX"]
            .iter()
            .any(|key| setting(key).is_some());
    ensure!(
        !(claude_marked && codex_marked),
        "the environment contains markers from both Claude and Codex; use an explicit dm session"
    );
    let cwd = env::current_dir()?.to_string_lossy().into_owned();
    let owner = orca::Owner::from_env()?;
    let orca = if owner.is_present() {
        Some(orca::current_for(&owner, native))
    } else {
        None
    };
    if let Some((provider, id)) = native {
        let mut hosts = if provider == "claude" {
            let mut current =
                claude::current(id, hook.and_then(|v| field(v, "cwd")).unwrap_or(&cwd));
            if let Some(title) = hook.and_then(|v| field(v, "session_title")) {
                current.name = title.into();
            }
            vec![current]
        } else {
            codex::current(id, &cwd, orca.as_ref().and_then(|v| v.as_ref().ok()))?
        };
        if let Some(Ok(candidate)) = orca {
            ensure!(
                candidate.host.provider == provider,
                "native session and Orca identify different providers"
            );
            if candidate.confirms_native(id, &owner) {
                hosts.push(candidate.host);
            }
        }
        return Ok(hosts);
    }
    if let Some(candidate) = orca {
        let host = candidate?.host;
        ensure!(
            (!claude_marked || host.provider == "claude")
                && (!codex_marked || host.provider == "codex"),
            "agent environment and Orca identify different providers"
        );
        return Ok(vec![host]);
    }
    if claude_marked || codex_marked {
        bail!(
            "agent environment has no verified session identity; connect using an explicit dm session"
        )
    }
    Ok(Vec::new())
}

pub fn discover(routes: &[Route]) -> Inventory {
    thread::scope(|scope| {
        let claude = scope.spawn(|| claude::discover(routes));
        let codex = scope.spawn(|| codex::discover(routes));
        let orca = scope.spawn(|| orca::discover(routes));
        let mut hosts = Vec::new();
        let mut warnings = Vec::new();
        for (name, source) in [("Claude", claude), ("Codex", codex), ("Orca", orca)] {
            match source.join() {
                Ok((items, problems)) => {
                    hosts.extend(items);
                    warnings.extend(problems);
                }
                Err(_) => warnings.push(format!("{name} discovery stopped unexpectedly")),
            }
        }
        (hosts, warnings)
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Notification {
    Submitted,
    Queued,
}

pub fn notify(
    route: &Route,
    envelope: &Value,
    sender: &[Route],
) -> Result<Notification, WakeError> {
    match route.kind.as_str() {
        "claude" => claude::notify(route).map(|()| Notification::Submitted),
        "codex" => codex::notify(route, envelope),
        "orca" => orca::notify(route, envelope, sender).map(|()| Notification::Submitted),
        other => Err(WakeError::Unavailable(format!(
            "unknown wake route {other}"
        ))),
    }
}

fn inbox_hint() -> Value {
    let binary = crate::install::binary_command();
    let read = format!("{binary} inbox --wait --timeout 0s --json");
    serde_json::json!({"source":"session-mail","kind":"inbox",
        "read_command":read,
        "instruction":format!("Run {read} in this session. Handle the returned messages. Answer each open question with {binary} reply --to-message <id> 'answer'. If a page is full, read again.")})
}

pub fn rediscover(provider: &str, routes: &[Route]) -> Vec<Host> {
    match provider {
        "claude" => claude::discover(routes).0,
        "codex" => {
            if let Some(previous) = routes.iter().find(|r| r.kind == "codex") {
                codex::refreshed(previous).into_iter().collect()
            } else {
                codex::discover(routes).0
            }
        }
        _ => vec![],
    }
}

pub fn presence(route: &Route) -> Option<bool> {
    match route.kind.as_str() {
        "claude" => claude::presence(route),
        "codex" => codex::presence(route, false),
        "orca" => orca::presence(route),
        _ => None,
    }
}

pub fn route_available(route: &Route) -> Option<bool> {
    if route.kind == "codex" {
        codex::presence(route, true)
    } else {
        presence(route)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn conflicting_native_markers_never_select_a_session() {
        let hook = json!({"session_id":"one"});
        assert!(native_identity(Some(&hook), Some("two"), None).is_err());
        assert!(native_identity(Some(&hook), None, Some("two")).is_err());
        assert!(native_identity(None, Some("one"), Some("two")).is_err());
        assert!(native_identity(None, Some("one@other"), None).is_err());
        assert!(
            native_identity(
                Some(&json!({"session_id":"one","hook_event_name":"SessionEnd"})),
                None,
                None
            )
            .is_err()
        );
        assert_eq!(
            native_identity(Some(&hook), Some("one"), None).unwrap(),
            Some(("claude", "one"))
        );
    }
}
