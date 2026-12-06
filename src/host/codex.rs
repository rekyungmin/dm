pub(crate) mod handoff;

use std::{
    collections::{BTreeSet, HashSet},
    env,
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::{Value, json};
use tungstenite::{Message, WebSocket, client::client_with_config, protocol::WebSocketConfig};

use super::{
    Host, Inventory, Notification, Route, WakeError, field, identity, orca, setting, unix,
};

const BUDGET: Duration = Duration::from_secs(8);

struct TimedStream {
    stream: UnixStream,
    deadline: Instant,
}

impl TimedStream {
    fn remaining(&self) -> io::Result<Duration> {
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|time| !time.is_zero())
            .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "Codex socket timed out"))
    }
}

impl Read for TimedStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(Some(self.remaining()?))?;
        self.stream.read(buf)
    }
}

impl Write for TimedStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(Some(self.remaining()?))?;
        self.stream.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

struct Rpc {
    ws: WebSocket<TimedStream>,
    next_id: u32,
    deadline: Instant,
}

impl Rpc {
    fn open(route: &Route) -> Result<Self> {
        let stream = TimedStream {
            stream: unix::connect(route)?,
            deadline: Instant::now() + unix::IO_TIMEOUT,
        };
        let config = WebSocketConfig::default()
            .max_message_size(Some(16 << 20))
            .max_frame_size(Some(16 << 20));
        let (ws, _) = client_with_config("ws://localhost/", stream, Some(config))
            .map_err(|err| anyhow!("Codex WebSocket handshake failed: {err}"))?;
        let mut rpc = Self {
            ws,
            next_id: 0,
            deadline: Instant::now() + BUDGET,
        };
        rpc.request(
            "initialize",
            json!({"clientInfo":{"name":"dm","version":env!("CARGO_PKG_VERSION")},"capabilities":{"experimentalApi":true}}),
        )?;
        rpc.ws.send(Message::text(r#"{"method":"initialized"}"#))?;
        Ok(rpc)
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, WakeError> {
        if Instant::now() >= self.deadline {
            return Err(WakeError::unavailable("Codex request deadline expired"));
        }
        self.next_id += 1;
        let id = self.next_id;
        self.ws.get_mut().deadline = if method == "thread/list" {
            self.deadline
        } else {
            self.deadline.min(Instant::now() + unix::IO_TIMEOUT)
        };
        let packet = json!({"id":id,"method":method,"params":params});
        self.ws
            .send(Message::text(packet.to_string()))
            .map_err(WakeError::unknown)?;
        loop {
            self.ws.get_ref().remaining().map_err(WakeError::unknown)?;
            match self.ws.read().map_err(WakeError::unknown)? {
                Message::Text(text) => {
                    let reply: Value = serde_json::from_str(&text).map_err(WakeError::unknown)?;
                    if reply.get("method").is_some()
                        || reply.get("id").and_then(Value::as_u64) != Some(u64::from(id))
                    {
                        continue;
                    }
                    if let Some(error) = reply.get("error") {
                        let detail = field(error, "message").unwrap_or("Codex RPC error");
                        let rejected_before_execution = matches!(
                            error.get("code").and_then(Value::as_i64),
                            Some(-32602..=-32600)
                        );
                        return Err(
                            if matches!(method, "turn/start" | "thread/queue/add" | "thread/start")
                                && !rejected_before_execution
                            {
                                WakeError::unknown(detail)
                            } else {
                                WakeError::unavailable(detail)
                            },
                        );
                    }
                    return reply
                        .get("result")
                        .cloned()
                        .ok_or_else(|| WakeError::unknown("missing Codex RPC result"));
                }
                Message::Close(_) => return Err(WakeError::unknown("Codex closed the connection")),
                Message::Ping(_) | Message::Pong(_) => continue,
                _ => return Err(WakeError::unknown("unexpected Codex WebSocket frame")),
            }
        }
    }

    fn thread(&mut self, id: &str) -> Result<Value> {
        let value = self.request("thread/read", json!({"threadId":id,"includeTurns":false}))?;
        let thread = value
            .get("thread")
            .context("thread/read returned no thread")?;
        ensure!(
            field(thread, "id") == Some(id),
            "Codex answered for a different thread"
        );
        Ok(thread.clone())
    }

    fn loaded(&mut self) -> Result<Vec<String>> {
        let mut ids = BTreeSet::new();
        let mut seen = HashSet::new();
        let mut cursor = Value::Null;
        loop {
            let page = self.request("thread/loaded/list", json!({"cursor":cursor,"limit":100}))?;
            let data = page
                .get("data")
                .and_then(Value::as_array)
                .context("invalid Codex thread list")?;
            for item in data {
                let id = item
                    .as_str()
                    .filter(|id| identity(id))
                    .context("invalid Codex thread ID")?;
                ids.insert(id.to_owned());
            }
            let Some(next) = field(&page, "nextCursor") else {
                break;
            };
            ensure!(
                seen.insert(next.to_owned()) && seen.len() <= 100,
                "Codex thread list is incomplete"
            );
            cursor = Value::String(next.into());
        }
        Ok(ids.into_iter().collect())
    }
}

fn live(thread: &Value) -> Option<bool> {
    match thread.get("status").and_then(|v| field(v, "type"))? {
        "idle" | "active" => Some(true),
        "notLoaded" => Some(false),
        _ => None,
    }
}

fn primary_socket() -> Option<PathBuf> {
    for key in ["DM_CODEX_SOCKET", "SESSION_MAIL_CODEX_SOCKET"] {
        if let Some(path) = setting(key) {
            if let Some(relative) = path.strip_prefix("~/") {
                return env::var_os("HOME").map(|home| PathBuf::from(home).join(relative));
            }
            return Some(PathBuf::from(path));
        }
    }
    let home = env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|v| PathBuf::from(v).join(".codex")))?;
    Some(home.join("app-server-control/app-server-control.sock"))
}

fn native_key(route: &Route) -> String {
    format!("{}@{}#{}", route.address, route.endpoint, route.fingerprint)
}

pub fn lifecycle_id(packet: &Value) -> Result<&str> {
    ensure!(
        packet["hook_event_name"] == "SessionStart",
        "expected Codex SessionStart"
    );
    let id = field(packet, "session_id")
        .filter(|id| identity(id))
        .context("invalid Codex hook session ID")?;
    ensure!(
        setting("CODEX_THREAD_ID").is_none_or(|env_id| env_id == id),
        "Codex hook and environment identify different threads"
    );
    Ok(id)
}

pub fn lifecycle_host(id: &str) -> Option<Host> {
    let alias = format!("codex/{id}");
    let route = unix::route("codex", &alias, &primary_socket()?).ok()?;
    Some(Host {
        key: native_key(&route),
        alias,
        provider: "codex".into(),
        name: id.into(),
        cwd: String::new(),
        route: Some(route),
    })
}

fn denied_binding(
    id: &str,
    path: &Path,
    probe: impl FnOnce(&Path) -> io::Result<bool>,
) -> Option<(String, String)> {
    let alias = format!("codex/{id}");
    let expected = unix::route("codex", &alias, path).ok()?;
    if !probe(Path::new(&expected.endpoint)).ok()?
        || unix::route("codex", &alias, path).ok()? != expected
    {
        return None;
    }
    Some((native_key(&expected), alias))
}

pub fn denied_codex_identity() -> Option<(String, String)> {
    let id = setting("CODEX_THREAD_ID").filter(|s| identity(s))?;
    if [
        "CLAUDE_CODE_SESSION_ID",
        "CLAUDE_CODE_MESSAGING_SOCKET",
        "CLAUDECODE",
    ]
    .iter()
    .any(|key| setting(key).is_some())
        || (setting("DM_CODEX_SOCKET").is_none() && setting("SESSION_MAIL_CODEX_SOCKET").is_none())
    {
        return None;
    }
    let path = primary_socket()?;
    if !path.is_absolute() {
        return None;
    }
    denied_binding(&id, &path, unix::access_denied)
}

fn host(thread: &Value, route: Route) -> Result<Host> {
    let id = field(thread, "id")
        .filter(|id| identity(id))
        .context("invalid Codex thread ID")?;
    let alias = format!("codex/{id}");
    ensure!(route.address == alias, "Codex route and thread disagree");
    let key = native_key(&route);
    Ok(Host {
        key,
        alias,
        provider: "codex".into(),
        name: field(thread, "name").unwrap_or(id).into(),
        cwd: field(thread, "cwd").unwrap_or("").into(),
        route: (live(thread) == Some(true)).then_some(route),
    })
}

pub(super) fn current(id: &str, cwd: &str, orca: Option<&orca::Candidate>) -> Result<Vec<Host>> {
    let path = primary_socket().context("Codex is missing its local app-server path")?;
    let alias = format!("codex/{id}");
    let route = unix::route("codex", &alias, &path);
    let verified = || -> Result<Host> {
        let route = route.as_ref().map_err(|e| anyhow!("{e}"))?;
        let thread = Rpc::open(route)?.thread(id)?;
        ensure!(
            live(&thread) == Some(true),
            "the configured Codex server is not hosting this live thread"
        );
        host(&thread, route.clone())
    };
    let source = setting("CODEX_SESSION_ID")
        .filter(|nonce| identity(nonce) && nonce != id)
        .map(|nonce| format!("session={nonce}"))
        .or_else(|| {
            orca.filter(|c| {
                c.host.provider == "codex" && c.native_id.as_deref().is_none_or(|n| n == id)
            })
            .map(|c| c.host.key.clone())
        });
    let path = std::path::absolute(path)?;
    let path_text = path.to_str().context("non-UTF-8 Codex socket path")?;
    let binding = source.map(|source| {
        let (endpoint, generation) = route
            .as_ref()
            .map(|r| (r.endpoint.as_str(), r.fingerprint.as_str()))
            .unwrap_or((path_text, "unavailable"));
        Host {
            key: format!("codex-local/{id}@{endpoint}#{generation}#{source}"),
            alias: alias.clone(),
            provider: "codex".into(),
            name: id.into(),
            cwd: cwd.into(),
            route: None,
        }
    });
    match verified() {
        Ok(host) => Ok(std::iter::once(host).chain(binding).collect()),
        Err(error) => {
            let bound = binding.with_context(|| {
                format!(
                    "cannot verify {alias} on {}: {error:#}; use an explicit dm session",
                    path.display()
                )
            })?;
            Ok(vec![bound])
        }
    }
}

fn inspect(
    path: &Path,
    deadline: Instant,
    hosts: &mut Vec<Host>,
    warnings: &mut Vec<String>,
) -> Result<()> {
    let base = unix::route("codex", "", path)?;
    let mut rpc = Rpc::open(&base)?;
    rpc.deadline = rpc.deadline.min(deadline);
    for id in rpc.loaded()? {
        if Instant::now() >= rpc.deadline {
            bail!("Codex discovery timed out before reading all threads");
        }
        let thread = match rpc.thread(&id) {
            Ok(thread) => thread,
            Err(error) => {
                warnings.push(format!("Codex thread {id}: {error}"));
                continue;
            }
        };
        if live(&thread) != Some(false) {
            let route = Route {
                address: format!("codex/{id}"),
                ..base.clone()
            };
            hosts.push(host(&thread, route)?);
        }
    }
    Ok(())
}

pub(super) fn discover(routes: &[Route]) -> Inventory {
    let deadline = Instant::now() + super::DISCOVERY_BUDGET;
    let mut paths = BTreeSet::new();
    paths.extend(primary_socket());
    if let Some(home) = env::var_os("HOME")
        && setting("DM_CODEX_SOCKET").is_none()
        && setting("SESSION_MAIL_CODEX_SOCKET").is_none()
    {
        paths.insert(PathBuf::from(home).join(".codex/app-server-control/app-server-control.sock"));
    }
    paths.extend(
        routes
            .iter()
            .filter(|r| r.kind == "codex")
            .map(|r| PathBuf::from(&r.endpoint)),
    );
    let mut hosts = Vec::new();
    let mut warnings = Vec::new();
    let mut seen = HashSet::new();
    for path in paths {
        if Instant::now() >= deadline {
            warnings
                .push("Codex discovery timed out before checking all registered servers".into());
            break;
        }
        match unix::fingerprint(&path) {
            Ok(fingerprint) if seen.insert(fingerprint.clone()) => {
                if let Err(error) = inspect(&path, deadline, &mut hosts, &mut warnings) {
                    warnings.push(format!("Codex discovery at {}: {error:#}", path.display()));
                }
            }
            Err(error) if !unix::gone(&error) => {
                warnings.push(format!("Codex at {}: {error}", path.display()))
            }
            _ => {}
        }
    }
    (hosts, warnings)
}

fn target(route: &Route) -> Result<&str> {
    route
        .address
        .strip_prefix("codex/")
        .filter(|id| identity(id))
        .context("invalid Codex route address")
}

pub(super) fn refreshed(previous: &Route) -> Option<Host> {
    let id = target(previous).ok()?;
    let route = unix::route("codex", &previous.address, Path::new(&previous.endpoint)).ok()?;
    let thread = Rpc::open(&route).ok()?.thread(id).ok()?;
    live(&thread)?;
    let mut candidate = host(&thread, route.clone()).ok()?;
    candidate.route = Some(route);
    Some(candidate)
}

pub(super) fn presence(route: &Route, include_unloaded: bool) -> Option<bool> {
    let id = target(route).ok()?;
    let mut rpc = match Rpc::open(route) {
        Ok(rpc) => rpc,
        Err(err) if err.downcast_ref::<io::Error>().is_some_and(unix::gone) => return Some(false),
        Err(_) => return None,
    };
    match rpc.thread(id) {
        Ok(thread) => live(&thread).map(|loaded| loaded || include_unloaded),
        Err(_) => {
            let loaded = rpc.loaded().ok()?;
            if loaded.iter().any(|t| t == id) {
                None
            } else {
                Some(false)
            }
        }
    }
}

fn queue_hint(rpc: &mut Rpc, id: &str, envelope: &Value) -> Result<Notification, WakeError> {
    let message_id =
        field(envelope, "id").ok_or_else(|| WakeError::unavailable("missing message ID"))?;
    let command = field(envelope, "inbox_command")
        .ok_or_else(|| WakeError::unavailable("missing inbox command"))?;
    let hint = json!({"source":"session-mail","kind":"inbox","read_command":command,
        "instruction":"Read your dm inbox with read_command. Handle incoming messages and reply to any unanswered incoming questions by ID."});
    let result = rpc.request(
        "thread/queue/add",
        json!({"threadId":id,"clientUserMessageId":message_id,
        "input":[{"type":"text","text":hint.to_string(),"text_elements":[]}]}),
    )?;
    if !result.get("queuedSubmission").is_some_and(|item| {
        field(item, "id").is_some() && field(item, "clientUserMessageId") == Some(message_id)
    }) {
        return Err(WakeError::unknown(
            "Codex did not acknowledge the queued message ID",
        ));
    }
    Ok(Notification::Queued)
}

pub(super) fn notify(route: &Route, envelope: &Value) -> Result<Notification, WakeError> {
    let id = target(route).map_err(WakeError::unavailable)?;
    let mut rpc = Rpc::open(route).map_err(WakeError::unavailable)?;
    let thread = rpc.thread(id).map_err(WakeError::unavailable)?;
    match live(&thread) {
        Some(false) => return queue_hint(&mut rpc, id, envelope),
        None => {
            return Err(WakeError::unavailable(
                "Codex thread is not active on the registered server",
            ));
        }
        Some(true) => {}
    }
    let response = rpc.request("turn/start", json!({
        "threadId": id, "input": [],
        "toolOutput":{"name":"incoming_message","namespace":"session_mail","output":envelope.to_string()}
    }))?;
    if response
        .get("turn")
        .and_then(|turn| field(turn, "id"))
        .is_none()
    {
        return Err(WakeError::unknown("Codex did not return a turn ID"));
    }
    Ok(Notification::Submitted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::net::UnixListener, thread};

    fn receive(ws: &mut WebSocket<UnixStream>) -> Value {
        serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap()
    }

    fn fixture(
        reported: &'static str,
        turn_expected: bool,
        acknowledgement: Option<Value>,
    ) -> Result<Notification, WakeError> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("codex");
        let listener = UnixListener::bind(&path).unwrap();
        let route = unix::route("codex", "codex/target", &path).unwrap();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(unix::IO_TIMEOUT)).unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let init = receive(&mut ws);
            assert_eq!(init["method"], "initialize");
            ws.send(Message::text(
                json!({"id":init["id"],"result":{}}).to_string(),
            ))
            .unwrap();
            assert_eq!(receive(&mut ws)["method"], "initialized");
            let lookup = receive(&mut ws);
            assert_eq!(lookup["params"]["threadId"], "target");
            ws.send(Message::text(
                json!({"id":lookup["id"],"result":{"thread":{
                "id":reported,"status":{"type":"active"}}}})
                .to_string(),
            ))
            .unwrap();
            if turn_expected {
                let turn = receive(&mut ws);
                assert_eq!(turn["method"], "turn/start");
                assert_eq!(turn["params"]["threadId"], "target");
                let body: Value =
                    serde_json::from_str(turn["params"]["toolOutput"]["output"].as_str().unwrap())
                        .unwrap();
                assert_eq!(body["id"], "private-id");
                if let Some(mut response) = acknowledgement {
                    response["id"] = turn["id"].clone();
                    ws.send(Message::text(response.to_string())).unwrap();
                }
            } else {
                assert!(ws.read().is_err());
            }
        });
        let result = notify(&route, &json!({"id":"private-id","body":"private message"}));
        server.join().unwrap();
        result
    }

    #[test]
    fn mismatching_server_reply_prevents_turn_submission() {
        assert!(matches!(
            fixture("different", false, None),
            Err(WakeError::Unavailable(_))
        ));
    }

    #[test]
    fn missing_ack_after_turn_submission_is_unknown() {
        assert!(matches!(
            fixture("target", true, None),
            Err(WakeError::Unknown(_))
        ));
    }

    #[test]
    fn successful_or_retryable_turn_outcomes_require_definitive_receipts() {
        assert!(
            fixture(
                "target",
                true,
                Some(json!({"result":{"turn":{"id":"abc"}}}))
            )
            .is_ok()
        );
        assert!(matches!(
            fixture("target", true, Some(json!({"result":{}}))),
            Err(WakeError::Unknown(_))
        ));
        assert!(matches!(
            fixture(
                "target",
                true,
                Some(json!({"error":{"code":-32602,"message":"invalid params"}}))
            ),
            Err(WakeError::Unavailable(_))
        ));
        assert!(matches!(
            fixture(
                "target",
                true,
                Some(json!({"error":{"code":-32603,"message":"internal error"}}))
            ),
            Err(WakeError::Unknown(_))
        ));
    }

    #[test]
    fn same_thread_on_two_servers_has_distinct_ownership() {
        let thread = json!({"id":"same","status":{"type":"idle"}});
        let route = Route {
            kind: "codex".into(),
            address: "codex/same".into(),
            endpoint: "/a".into(),
            fingerprint: "1:2".into(),
        };
        let a = host(&thread, route.clone()).unwrap();
        let b = host(
            &thread,
            Route {
                endpoint: "/b".into(),
                ..route.clone()
            },
        )
        .unwrap();
        let restarted = host(
            &thread,
            Route {
                fingerprint: "1:3".into(),
                ..route
            },
        )
        .unwrap();
        assert_eq!(a.alias, b.alias);
        assert_ne!(a.key, b.key);
        assert_ne!(a.key, restarted.key);
    }

    #[test]
    fn denied_lookup_requires_an_unchanged_exact_socket_and_permission_denial() {
        use std::fs;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("codex");
        let _first = UnixListener::bind(&path).unwrap();
        let expected = unix::route("codex", "codex/one", &path).unwrap();
        assert!(denied_binding("one", &path, |_| Ok(false)).is_none());
        assert!(
            denied_binding("one", &path, |_| Err(io::Error::other("unknown result"))).is_none()
        );
        assert_eq!(
            denied_binding("one", &path, |_| Ok(true)),
            Some((native_key(&expected), "codex/one".to_owned()))
        );
        let replaced = denied_binding("one", &path, |_| {
            fs::rename(&path, dir.path().join("removed"))?;
            let _new = UnixListener::bind(&path)?;
            Ok(true)
        });
        assert!(replaced.is_none());
    }
}
