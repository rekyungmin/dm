use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;

use super::{
    Host, Inventory, Route, WakeError, command, field, identity, native_identity, orca_identity,
    setting,
};

#[derive(Default)]
pub(super) struct Owner {
    session: Option<String>,
    terminal: Option<String>,
    pane: Option<String>,
}

impl Owner {
    pub(super) fn from_env() -> Result<Self> {
        let session = setting("ORCA_AGENT_SESSION_ID")
            .map(|s| s.strip_prefix("orca_session_id:").unwrap_or(&s).to_owned());
        let terminal = setting("ORCA_TERMINAL_HANDLE");
        let pane = setting("ORCA_PANE_KEY");
        let agent_pane = setting("ORCA_AGENT_PANE");
        ensure!(
            session.as_deref().is_none_or(identity),
            "invalid Orca session identifier"
        );
        ensure!(
            terminal.as_deref().is_none_or(valid_handle),
            "invalid Orca terminal handle"
        );
        ensure!(
            pane.is_none() || agent_pane.is_none() || pane == agent_pane,
            "Orca pane identities disagree"
        );
        Ok(Self {
            session,
            terminal,
            pane: pane.or(agent_pane),
        })
    }

    pub(super) fn is_present(&self) -> bool {
        self.session.is_some() || self.terminal.is_some() || self.pane.is_some()
    }
}

fn valid_handle(value: &str) -> bool {
    value.strip_prefix("term_").is_some_and(identity)
}

#[derive(Clone, Debug)]
pub(super) struct Candidate {
    pub host: Host,
    pub native_id: Option<String>,
    pane: String,
    terminal: Option<String>,
    kind: String,
    has_terminal_incarnation: bool,
}

impl Candidate {
    pub(super) fn confirms_native(&self, id: &str, owner: &Owner) -> bool {
        self.native_id.as_deref().map_or_else(
            || {
                owner
                    .session
                    .as_deref()
                    .is_some_and(|s| self.host.alias == format!("orca/{s}"))
            },
            |native| native == id,
        )
    }
}

fn binary() -> String {
    setting("ORCA_CLI_COMMAND").unwrap_or_else(|| {
        if setting("ORCA_DEV_REPO_ROOT").is_some() {
            "orca-dev".into()
        } else if cfg!(target_os = "linux") && setting("ORCA_TERMINAL_HANDLE").is_none() {
            "orca-ide".into()
        } else {
            "orca".into()
        }
    })
}

fn call(args: &[&str], input: Option<&[u8]>) -> Result<Value, command::Failure> {
    let mut args = args.to_vec();
    args.extend(["--environment", "local", "--json"]);
    command::json(&binary(), &args, input)
}

fn local(row: &Value, key: &str) -> bool {
    field(row, key).is_none_or(|id| id == "local")
}

fn provider(name: &str) -> &str {
    if name == "claude-agent-teams" {
        "claude"
    } else {
        name
    }
}

fn titles<'a>(value: &'a Value, names: &mut HashMap<&'a str, &'a str>) {
    match value {
        Value::Object(object) => {
            if let (Some(id), Some(title)) = (field(value, "tabId"), field(value, "title")) {
                names.insert(id, title);
            }
            for child in object.values() {
                titles(child, names);
            }
        }
        Value::Array(items) => {
            for child in items {
                titles(child, names);
            }
        }
        _ => {}
    }
}

struct Snapshot {
    entries: Vec<Candidate>,
    all_agents: bool,
    all_terminals: bool,
    warnings: Vec<String>,
    runtime: Option<String>,
}

impl Snapshot {
    fn parse(agents: &Value, terminals: Option<&Value>) -> Result<Self> {
        let rows = agents
            .get("agents")
            .and_then(Value::as_array)
            .context("invalid Orca agent list")?;
        let mut warnings = Vec::new();
        let all_agents = agents.get("truncated") != Some(&Value::Bool(true));
        let terminal_rows = terminals
            .and_then(|t| t.get("terminals"))
            .and_then(Value::as_array);
        let all_terminals = terminal_rows.is_some()
            && terminals.and_then(|t| t.get("truncated")) != Some(&Value::Bool(true));
        if !all_agents || (terminals.is_some() && !all_terminals) {
            warnings.push("Orca returned an incomplete agent or terminal list".into());
        }

        let mut by_pane = HashMap::<String, Vec<&Value>>::new();
        let mut by_handle = HashMap::<&str, usize>::new();
        for t in terminal_rows
            .into_iter()
            .flatten()
            .filter(|t| local(t, "executionHostId"))
        {
            if let (Some(tab), Some(leaf), Some(handle)) =
                (field(t, "tabId"), field(t, "leafId"), field(t, "handle"))
            {
                by_pane.entry(format!("{tab}:{leaf}")).or_default().push(t);
                *by_handle.entry(handle).or_default() += 1;
            }
        }
        let mut panes = HashMap::<&str, usize>::new();
        for row in rows.iter().filter(|r| local(r, "hostId")) {
            if let Some(pane) = field(row, "paneKey") {
                *panes.entry(pane).or_default() += 1;
            }
        }
        let mut tab_names = HashMap::new();
        if let Some(layout) = terminals.and_then(|t| t.get("visualLayouts")) {
            titles(layout, &mut tab_names);
        }
        let mut entries = Vec::new();
        for row in rows.iter().filter(|r| local(r, "hostId")) {
            let (Some(raw_id), Some(agent), Some(kind)) = (
                field(row, "orcaSessionId"),
                field(row, "agent"),
                field(row, "kind"),
            ) else {
                continue;
            };
            let id = raw_id.strip_prefix("orca_session_id:").unwrap_or(raw_id);
            let agent = provider(agent);
            if !identity(id)
                || matches!(agent, "shell" | "unknown")
                || !matches!(kind, "terminal" | "chat")
            {
                continue;
            }
            let alias = format!("orca/{id}");
            let pane = field(row, "paneKey").unwrap_or("");
            let terminal = by_pane.get(pane).and_then(|t| match t.as_slice() {
                [terminal]
                    if panes.get(pane) == Some(&1)
                        && field(terminal, "agentIdentity")
                            .is_none_or(|p| provider(p) == agent)
                        && field(terminal, "handle")
                            .is_some_and(|h| by_handle.get(h) == Some(&1)) =>
                {
                    Some(*terminal)
                }
                _ => None,
            });
            let handle = terminal
                .and_then(|t| field(t, "handle"))
                .filter(|h| valid_handle(h));
            let mut endpoint = None;
            if all_agents {
                if kind == "chat" {
                    endpoint = Some(format!("orca_session_id:{id}"));
                } else if all_terminals
                    && terminal.is_some_and(|t| {
                        t.get("connected") == Some(&Value::Bool(true))
                            && t.get("writable") == Some(&Value::Bool(true))
                            && t.get("orphaned") == Some(&Value::Bool(false))
                    })
                {
                    endpoint = handle.map(str::to_owned);
                }
            }
            let route = endpoint.map(|endpoint| Route {
                kind: "orca".into(),
                address: alias.clone(),
                endpoint,
                fingerprint: serde_json::json!([
                    agent,
                    kind,
                    if kind == "terminal" { pane } else { "" },
                    terminal
                        .filter(|_| kind == "terminal")
                        .and_then(|t| field(t, "incarnationId"))
                        .unwrap_or("")
                ])
                .to_string(),
            });
            let name = terminal
                .and_then(|t| field(t, "tabId"))
                .and_then(|t| tab_names.get(t).copied())
                .or_else(|| field(row, "title"))
                .unwrap_or(id);
            let cwd = terminal
                .and_then(|t| field(t, "worktreePath"))
                .or_else(|| {
                    field(row, "worktreeId").and_then(|s| s.split_once("::").map(|(_, p)| p))
                })
                .unwrap_or("");
            let host = Host {
                key: alias.clone(),
                alias,
                provider: agent.into(),
                name: name.into(),
                cwd: cwd.into(),
                route,
            };
            entries.push(Candidate {
                host,
                native_id: field(row, "providerSessionId").map(str::to_owned),
                kind: kind.into(),
                pane: pane.into(),
                terminal: handle.map(str::to_owned),
                has_terminal_incarnation: terminal
                    .and_then(|t| field(t, "incarnationId"))
                    .is_some(),
            });
        }
        let mut sessions = BTreeMap::new();
        for entry in &entries {
            *sessions.entry(entry.host.alias.clone()).or_insert(0) += 1;
        }
        for entry in &mut entries {
            if sessions[&entry.host.alias] > 1 {
                entry.host.route = None;
            }
        }
        Ok(Self {
            entries,
            all_agents,
            all_terminals,
            warnings,
            runtime: None,
        })
    }

    fn owner(&self, owner: &Owner) -> Result<&Candidate> {
        ensure!(self.all_agents, "incomplete Orca agent inventory");
        let matches: Vec<_> = self
            .entries
            .iter()
            .filter(|candidate| {
                if let Some(id) = &owner.session {
                    candidate.host.alias == format!("orca/{id}")
                } else if let Some(handle) = &owner.terminal {
                    candidate.terminal.as_ref() == Some(handle)
                } else {
                    false
                }
            })
            .collect();
        let [candidate] = matches.as_slice() else {
            bail!("Orca sender is missing or ambiguous")
        };
        ensure!(
            owner
                .terminal
                .as_ref()
                .is_none_or(|h| self.all_terminals && candidate.terminal.as_ref() == Some(h)),
            "Orca session and terminal ownership disagree"
        );
        ensure!(
            owner.pane.as_ref().is_none_or(|p| *p == candidate.pane),
            "Orca session and pane ownership disagree"
        );
        Ok(candidate)
    }

    fn owner_with_native(&self, owner: &Owner, native: Option<(&str, &str)>) -> Result<Candidate> {
        let mut candidate = self.owner(owner)?.clone();
        if owner.session.is_none()
            && owner.terminal.is_some()
            && owner.pane.is_some()
            && candidate.kind == "terminal"
            && candidate.host.provider == "codex"
            && candidate.has_terminal_incarnation
            && candidate.host.route.is_some()
            && candidate.native_id.is_none()
            && let Some(("codex", id)) = native
            && let Some(runtime) = self.runtime.as_deref()
            && let Some(orca_id) = candidate.host.alias.strip_prefix("orca/")
            && orca_identity::confirms(&binary(), runtime, id, orca_id)
        {
            candidate.native_id = Some(id.to_owned());
        }
        Ok(candidate)
    }

    fn presence(&self, route: &Route) -> Option<bool> {
        if !self.all_agents {
            return None;
        }
        let mut matches = self
            .entries
            .iter()
            .filter(|c| c.host.alias == route.address);
        let Some(entry) = matches.next() else {
            return Some(false);
        };
        if matches.next().is_some() || entry.kind == "terminal" && !self.all_terminals {
            return None;
        }
        Some(entry.host.route.as_ref() == Some(route))
    }

    fn discover(self, registered: &[Route]) -> Inventory {
        let registered: HashSet<&Route> = registered
            .iter()
            .filter(|route| route.kind == "orca")
            .collect();
        let hosts = self
            .entries
            .into_iter()
            .map(|entry| {
                let mut host = entry.host;
                if entry.kind == "terminal"
                    && host.route.as_ref().is_some_and(|r| !registered.contains(r))
                {
                    host.route = None;
                }
                host
            })
            .collect();
        (hosts, self.warnings)
    }
}

fn snapshot() -> Result<Snapshot> {
    let raw = call(&["agent", "list"], None)?;
    let agents = raw
        .get("result")
        .context("missing Orca agent-list result")?;
    let terminal_result = call(
        &[
            "terminal",
            "list",
            "--include-visual-layouts",
            "--limit",
            "10000",
        ],
        None,
    );
    let terminals = terminal_result.as_ref().ok().and_then(|v| v.get("result"));
    let mut snapshot = Snapshot::parse(agents, terminals)?;
    if let Some(runtime) = orca_identity::runtime_id(&raw)
        && terminal_result
            .as_ref()
            .ok()
            .and_then(orca_identity::runtime_id)
            == Some(runtime)
    {
        snapshot.runtime = Some(runtime.into());
    }
    if let Err(error) = terminal_result {
        snapshot
            .warnings
            .push(format!("Orca terminal discovery: {error}"));
    } else if terminals.is_none() {
        snapshot
            .warnings
            .push("Orca terminal discovery returned no result".into());
    }
    Ok(snapshot)
}

pub(super) fn current(owner: &Owner) -> Result<Candidate> {
    let claude = setting("CLAUDE_CODE_SESSION_ID");
    let codex = setting("CODEX_THREAD_ID");
    let native = native_identity(None, claude.as_deref(), codex.as_deref())?;
    current_for(owner, native)
}

pub(super) fn current_for(owner: &Owner, native: Option<(&str, &str)>) -> Result<Candidate> {
    let snapshot = snapshot()?;
    let candidate = snapshot.owner_with_native(owner, native)?;
    if owner.session.is_none() {
        ensure!(
            native.is_some_and(|(provider, id)| provider == candidate.host.provider
                && candidate.native_id.as_deref() == Some(id)),
            "Orca supplied only a reusable terminal handle; this session needs an explicit dm identity"
        );
    }
    Ok(candidate)
}

pub(super) fn discover(registered: &[Route]) -> Inventory {
    match snapshot() {
        Ok(snapshot) => snapshot.discover(registered),
        Err(err)
            if err
                .downcast_ref::<command::Failure>()
                .is_some_and(command::Failure::missing)
                && setting("ORCA_CLI_COMMAND").is_none() =>
        {
            (vec![], vec![])
        }
        Err(err) => (vec![], vec![format!("Orca discovery: {err:#}")]),
    }
}

pub(super) fn presence(route: &Route) -> Option<bool> {
    snapshot().ok()?.presence(route)
}

pub(super) fn notify(route: &Route, envelope: &Value, sender: &[Route]) -> Result<(), WakeError> {
    let verified = || -> Result<String> {
        let owner = Owner::from_env()?;
        ensure!(
            owner.is_present() && sender.iter().any(|r| r.kind == "orca"),
            "no registered Orca sender for this request"
        );
        let snapshot = snapshot()?;
        let claude = setting("CLAUDE_CODE_SESSION_ID");
        let codex = setting("CODEX_THREAD_ID");
        let native = native_identity(None, claude.as_deref(), codex.as_deref())?;
        let origin = snapshot.owner_with_native(&owner, native)?;
        let from = origin
            .host
            .route
            .as_ref()
            .context("Orca sender has no live endpoint")?;
        ensure!(
            sender.contains(from),
            "the current Orca endpoint does not own the sending mailbox"
        );
        if let Some((provider, id)) = native {
            ensure!(
                provider == origin.host.provider && origin.confirms_native(id, &owner),
                "Orca cannot confirm the native sender"
            );
        } else {
            ensure!(
                owner.session.is_some(),
                "Orca cannot verify ownership from a reusable terminal handle"
            );
        }
        ensure!(
            snapshot.presence(route) == Some(true),
            "Orca recipient has moved, disconnected, or cannot be verified"
        );
        Ok(from.endpoint.clone())
    };
    let from = verified().map_err(WakeError::unavailable)?;
    let notice = if valid_handle(&route.endpoint) {
        super::inbox_hint()
    } else {
        envelope.clone()
    };
    let kind = field(&notice, "kind").unwrap_or("send");
    let message_type = if kind == "ask" { "question" } else { "status" };
    let subject = format!("dm {kind}");
    let body = notice.to_string();
    let response = call(
        &[
            "orchestration",
            "send",
            "--from",
            &from,
            "--to",
            &route.endpoint,
            "--type",
            message_type,
            "--subject",
            &subject,
            "--body-file",
            "-",
        ],
        Some(body.as_bytes()),
    )
    .map_err(|err| {
        if err.started {
            WakeError::unknown(err)
        } else {
            WakeError::unavailable(err)
        }
    })?;
    let receipt = response.get("result").and_then(|r| {
        field(r, "messageId")
            .or_else(|| field(r, "id"))
            .or_else(|| r.get("message").and_then(|m| field(m, "id")))
    });
    if receipt.is_none() {
        return Err(WakeError::unknown("Orca returned no message receipt"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn agent(id: &str, pane: &str, kind: &str) -> Value {
        json!({"agent":"pi","kind":kind,"orcaSessionId":id,"paneKey":pane})
    }
    fn terminal() -> Value {
        json!({"tabId":"tab","leafId":"leaf","handle":"term_one","agentIdentity":"pi",
            "incarnationId":"instance-one","connected":true,"writable":true,"orphaned":false})
    }
    fn parse(rows: &[Value], terminals: &[Value]) -> Snapshot {
        Snapshot::parse(
            &json!({"agents":rows}),
            Some(&json!({"terminals":terminals})),
        )
        .unwrap()
    }

    #[test]
    fn reused_terminal_cannot_receive_for_a_previous_session() {
        let old = parse(&[agent("old", "tab:leaf", "terminal")], &[terminal()]);
        let target = old.entries[0].host.route.clone().unwrap();
        let now = parse(&[agent("new", "tab:leaf", "terminal")], &[terminal()]);
        assert_eq!(now.presence(&target), Some(false));
        let owner = Owner {
            session: Some("old".into()),
            terminal: Some("term_one".into()),
            ..Owner::default()
        };
        assert!(now.owner(&owner).is_err());
    }

    #[test]
    fn duplicate_sessions_and_ambiguous_panes_cannot_be_selected() {
        let attached_twice = parse(
            &[agent("same", "a:b", "chat"), agent("same", "c:d", "chat")],
            &[],
        );
        assert!(
            attached_twice
                .entries
                .iter()
                .all(|x| x.host.route.is_none())
        );
        assert!(
            attached_twice
                .owner(&Owner {
                    session: Some("same".into()),
                    ..Owner::default()
                })
                .is_err()
        );
        let shared = parse(
            &[
                agent("first", "tab:leaf", "terminal"),
                agent("second", "tab:leaf", "terminal"),
            ],
            &[terminal()],
        );
        assert!(shared.entries.iter().all(|x| x.host.route.is_none()));
        assert!(
            shared
                .owner(&Owner {
                    terminal: Some("term_one".into()),
                    ..Owner::default()
                })
                .is_err()
        );
    }

    #[test]
    fn incomplete_terminal_inventory_is_not_proof_of_disappearance() {
        let a = agent("one", "tab:leaf", "terminal");
        let previous = parse(std::slice::from_ref(&a), &[terminal()]);
        let target = previous.entries[0].host.route.as_ref().unwrap();
        let unavailable = Snapshot::parse(&json!({"agents":[a]}), None).unwrap();
        assert_eq!(unavailable.presence(target), None);
        let truncated = Snapshot::parse(
            &json!({"agents":[],"truncated":true}),
            Some(&json!({"terminals":[]})),
        )
        .unwrap();
        assert_eq!(truncated.presence(target), None);
    }

    #[test]
    fn injected_chat_is_not_replaced_by_a_terminal_handle() {
        let snapshot = parse(
            &[
                agent("chat", "", "chat"),
                agent("other", "tab:leaf", "terminal"),
            ],
            &[terminal()],
        );
        let conflict = Owner {
            session: Some("chat".into()),
            terminal: Some("term_one".into()),
            ..Owner::default()
        };
        assert!(snapshot.owner(&conflict).is_err());
        let owner = Owner {
            session: Some("chat".into()),
            ..Owner::default()
        };
        let chat = snapshot.owner(&owner).unwrap();
        assert_eq!(
            chat.host.route.as_ref().unwrap().endpoint,
            "orca_session_id:chat"
        );
    }

    #[test]
    fn unregistered_terminals_require_connect_and_bound_terminals_stay_reachable() {
        let rows = [
            agent("one", "tab:leaf", "terminal"),
            agent("two", "", "chat"),
        ];
        let snapshot = parse(&rows, &[terminal()]);
        let bound = snapshot.entries[0].host.route.clone().unwrap();
        let (new, _) = snapshot.discover(&[]);
        assert!(new[0].route.is_none());
        assert!(new[1].route.is_some());
        let (known, _) = parse(&rows, &[terminal()]).discover(std::slice::from_ref(&bound));
        assert_eq!(known[0].route.as_ref(), Some(&bound));
    }
}
