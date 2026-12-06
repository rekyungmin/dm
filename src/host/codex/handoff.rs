use std::{
    collections::{BTreeSet, HashMap, HashSet},
    io::{BufRead, BufReader, Read, Seek, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use wait_timeout::ChildExt;

use super::{BUDGET, Rpc, field, identity, primary_socket, setting, unix};
use crate::handoff::{Entry, History, Provider, Session, choice_label, clean_command};
use crate::{install::shell_word, model::Fault};

const MAX_RECORDS: usize = 400;
const MAX_TEXT: usize = 160 * 1024;
const MAX_PER_RECORD: usize = 16 * 1024;
const MAX_RESPONSE: u64 = 32 * 1024 * 1024;
const PICKER_LIMIT: usize = 80;

struct StdioReader {
    child: Child,
    lines: Receiver<Result<Vec<u8>>>,
    sequence: u64,
}

impl Drop for StdioReader {
    fn drop(&mut self) {
        self.child.stdin.take();
        if !matches!(
            self.child.wait_timeout(Duration::from_millis(250)),
            Ok(Some(_))
        ) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

impl StdioReader {
    fn start() -> Result<Self> {
        let mut command = Command::new("codex");
        clean_command(&mut command);
        let mut child = command
            .args(["app-server", "--stdio"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("Start a local Codex App Server to read saved conversations")?;
        let stdout = child
            .stdout
            .take()
            .context("Missing Codex history response pipe")?;
        let (send, lines) = mpsc::sync_channel(1);
        let mut reader = Self {
            child,
            lines,
            sequence: 0,
        };
        // Ordinary pipes work in the host's restricted shell even when AF_UNIX
        // is denied. Closing stdin and reaping the child releases this reader.
        std::thread::Builder::new()
            .name("codex-history".into())
            .spawn(move || {
                let mut stream = BufReader::new(stdout);
                loop {
                    let mut line = Vec::new();
                    let result = (|| {
                        let size = (&mut stream)
                            .take(MAX_RESPONSE + 1)
                            .read_until(b'\n', &mut line)?;
                        ensure!(size > 0, "Codex closed its history reader");
                        ensure!(
                            size as u64 <= MAX_RESPONSE,
                            "Codex history page exceeds the response limit"
                        );
                        Ok(line)
                    })();
                    let end = result.is_err();
                    if send.send(result).is_err() || end {
                        break;
                    }
                }
            })?;
        reader.request(
            "initialize",
            json!({
                "clientInfo":{"name":"dm","version":env!("CARGO_PKG_VERSION")},
                "capabilities":{"experimentalApi":true}
            }),
        )?;
        reader.write(&json!({"method":"initialized"}))?;
        Ok(reader)
    }

    fn write(&mut self, packet: &Value) -> Result<()> {
        writeln!(
            self.child
                .stdin
                .as_mut()
                .context("Codex history input is closed")?,
            "{packet}"
        )?;
        Ok(())
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.sequence += 1;
        let id = self.sequence;
        self.write(&json!({"id":id,"method":method,"params":params}))?;
        let deadline = Instant::now() + BUDGET;
        loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .filter(|value| !value.is_zero())
                .context("Codex history request timed out")?;
            let line = self
                .lines
                .recv_timeout(remaining)
                .context("Wait for the Codex history reader")??;
            let mut packet: Value = serde_json::from_slice(&line)?;
            if packet.get("method").is_some() || packet["id"].as_u64() != Some(id) {
                continue;
            }
            if let Some(error) = packet.get("error") {
                bail!(
                    "{method}: {}",
                    field(error, "message").unwrap_or("Codex RPC error")
                );
            }
            ensure!(
                packet.get("result").is_some(),
                "Codex returned no result for {method}"
            );
            return Ok(packet["result"].take());
        }
    }
}

enum Client {
    Shared(Box<Rpc>),
    Reader(StdioReader),
}

fn open_socket(path: &Path) -> Result<Rpc> {
    let route = unix::route("codex", "", path)?;
    Rpc::open(&route)
}

fn absent(error: &anyhow::Error) -> bool {
    error.downcast_ref::<std::io::Error>().is_some_and(|e| {
        matches!(
            e.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
        )
    })
}

fn socket_overridden() -> bool {
    setting("DM_CODEX_SOCKET").is_some() || setting("SESSION_MAIL_CODEX_SOCKET").is_some()
}

pub(crate) fn configured_socket() -> Option<PathBuf> {
    if !socket_overridden() {
        return None;
    }
    let path = std::path::absolute(primary_socket()?).ok()?;
    Some(
        path.parent()
            .and_then(|p| p.canonicalize().ok())
            .zip(path.file_name())
            .map_or_else(|| path.clone(), |(parent, name)| parent.join(name)),
    )
}

pub(crate) fn open_command(id: &str) -> String {
    let remote = configured_socket()
        .map(|path| {
            format!(
                " --remote {}",
                shell_word(&format!("unix://{}", path.display()))
            )
        })
        .unwrap_or_default();
    format!("codex{remote} resume {}", shell_word(id))
}

fn not_sent(error: impl std::fmt::Display) -> anyhow::Error {
    Fault::new("not_sent", error.to_string()).into()
}

impl Client {
    fn reader() -> Result<Self> {
        let path = primary_socket().context("Missing Codex home or socket path")?;
        match open_socket(&path) {
            Ok(rpc) => Ok(Self::Shared(Box::new(rpc))),
            Err(error)
                if absent(&error)
                    || error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied) =>
            {
                // A sandbox may deny AF_UNIX while allowing the user's own saved
                // profile to be read. This child inherits that same sandbox.
                Ok(Self::Reader(StdioReader::start()?))
            }
            Err(error) => Err(error).with_context(|| format!("Read Codex at {}", path.display())),
        }
    }

    fn target() -> Result<Self> {
        let path = primary_socket().context("Missing Codex home or socket path")?;
        match open_socket(&path) {
            Ok(rpc) => return Ok(Self::Shared(Box::new(rpc))),
            Err(error) if absent(&error) => {}
            Err(error) => return Err(error).context("Connect to the target Codex App Server"),
        }
        ensure!(
            !socket_overridden() || default_socket_matches(&path),
            "The configured Codex App Server at {} is offline",
            path.display()
        );
        // The host manages the durable daemon. Do not change its permissions, install
        // a system service, enable Remote Control, or borrow a different account.
        let mut diagnostic = tempfile::tempfile()?;
        let mut command = Command::new("codex");
        clean_command(&mut command);
        let mut child = command
            .args(["app-server", "daemon", "start"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(diagnostic.try_clone()?)
            .spawn()
            .context("Start the shared Codex App Server")?;
        let status = child.wait_timeout(Duration::from_secs(30))?;
        if status.is_none() {
            let _ = child.kill();
            let _ = child.wait();
        }
        match open_socket(&path) {
            Ok(rpc) => Ok(Self::Shared(Box::new(rpc))),
            Err(error) => {
                diagnostic.rewind()?;
                let mut message = String::new();
                let _ = diagnostic.take(2048).read_to_string(&mut message);
                Err(error).with_context(|| {
                    format!("Start Codex at {}: {}", path.display(), message.trim())
                })
            }
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        match self {
            Self::Shared(rpc) => {
                rpc.deadline = Instant::now() + BUDGET;
                Ok(rpc.request(method, params)?)
            }
            Self::Reader(reader) => reader.request(method, params),
        }
    }

    fn thread(&mut self, id: &str) -> Result<Value> {
        ensure!(identity(id), "Invalid Codex thread ID");
        let mut reply = self.request("thread/read", json!({"threadId":id,"includeTurns":false}))?;
        ensure!(
            field(&reply["thread"], "id") == Some(id),
            "Codex returned a different thread"
        );
        Ok(reply["thread"].take())
    }
}

fn default_socket_matches(path: &Path) -> bool {
    profile_home()
        .is_some_and(|home| home.join("app-server-control/app-server-control.sock") == path)
}

fn profile_home() -> Option<PathBuf> {
    std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".codex")))
}

fn session(raw: &Value) -> Result<Session> {
    let id = field(raw, "id")
        .filter(|id| identity(id))
        .context("Codex returned no thread ID")?;
    let cwd = PathBuf::from(field(raw, "cwd").context("Codex returned no working directory")?);
    ensure!(
        cwd.is_absolute(),
        "Codex returned a relative working directory"
    );
    let preview = field(raw, "preview")
        .filter(|s| !handoff_input(s))
        .unwrap_or_default();
    Ok(Session {
        provider: Provider::Codex,
        id: id.into(),
        title: field(raw, "name")
            .filter(|s| !handoff_input(s))
            .unwrap_or_else(|| preview.lines().next().unwrap_or("Codex"))
            .to_owned(),
        preview: preview.chars().take(400).collect(),
        cwd,
        updated: raw["updatedAt"]
            .as_i64()
            .or_else(|| raw["createdAt"].as_i64())
            .unwrap_or(0),
    })
}

/// The successor cursor is opaque. A repeating cursor would yield duplicate rows forever.
fn advance(page: &Value, seen: &mut HashSet<String>) -> Result<Option<String>> {
    let next = field(page, "nextCursor");
    if let Some(cursor) = next {
        ensure!(
            seen.insert(cursor.to_owned()),
            "Codex repeated a pagination cursor"
        );
    }
    Ok(next.map(str::to_owned))
}

fn rows(page: &Value) -> Result<&Vec<Value>> {
    page["data"]
        .as_array()
        .context("Codex returned an invalid page")
}

enum Catalog<'a> {
    Recent,
    All,
    Indexed,
    Directories(&'a BTreeSet<PathBuf>),
}

fn collect_sessions(client: &mut Client, scope: Catalog<'_>) -> Result<Vec<Session>> {
    let recent_only = matches!(scope, Catalog::Recent);
    let mut sessions = HashMap::new();
    for archived in [false, true] {
        let mut seen = HashSet::new();
        let mut cursor = None;
        loop {
            let mut params = json!({
                "archived":archived,"modelProviders":[],"sortKey":"updated_at","limit":PICKER_LIMIT,"cursor":cursor,
                "sourceKinds":["cli","vscode","exec","appServer","subAgentThreadSpawn","subAgentOther"]
            });
            match scope {
                Catalog::Indexed => params["useStateDbOnly"] = json!(true),
                Catalog::Directories(paths) => params["cwd"] = json!(paths),
                Catalog::Recent | Catalog::All => {}
            }
            let page = client
                .request("thread/list", params)
                .context("List saved Codex conversations")?;
            for raw in rows(&page)? {
                let item = session(raw)?;
                sessions.insert(item.id.clone(), item);
            }
            cursor = advance(&page, &mut seen)?;
            if recent_only || cursor.is_none() {
                break;
            }
        }
    }
    let mut result: Vec<_> = sessions.into_values().collect();
    result.sort_by(|a, b| b.updated.cmp(&a.updated).then_with(|| a.id.cmp(&b.id)));
    if recent_only {
        result.truncate(PICKER_LIMIT);
    }
    Ok(result)
}

fn previews(client: &mut Client, sessions: &mut [Session]) {
    for row in sessions {
        // The native preview is the FIRST request, unlike the latest request
        // shown by the picker. One broken rollout should not hide the others.
        row.preview = last_user(client, &row.id)
            .unwrap_or_default()
            .chars()
            .take(400)
            .collect();
    }
}

pub(crate) fn list() -> Result<Vec<Session>> {
    let mut client = Client::reader()?;
    let mut sessions = collect_sessions(&mut client, Catalog::Recent)?;
    previews(&mut client, &mut sessions);
    Ok(sessions)
}

pub(crate) fn in_directory(cwd: &Path) -> Result<Vec<Session>> {
    directory_sessions(&mut Client::reader()?, cwd)
}

fn directory_sessions(client: &mut Client, cwd: &Path) -> Result<Vec<Session>> {
    let canonical = cwd
        .canonicalize()
        .context("Resolve the directory for Codex conversations")?;
    let mut paths: BTreeSet<_> = collect_sessions(client, Catalog::Indexed)?
        .into_iter()
        .map(|row| row.cwd)
        .collect();
    paths.retain(|p| *p == canonical || p.canonicalize().is_ok_and(|q| q == canonical));
    paths.insert(cwd.to_owned());
    paths.insert(canonical.clone());
    let mut sessions = collect_sessions(client, Catalog::Directories(&paths))?;
    sessions
        .retain(|s| paths.contains(&s.cwd) || s.cwd.canonicalize().is_ok_and(|p| p == canonical));
    previews(client, &mut sessions);
    Ok(sessions)
}

pub(crate) fn named(title: &str) -> Result<Vec<Session>> {
    let mut client = Client::reader()?;
    let mut matches = Vec::new();
    for mut row in collect_sessions(&mut client, Catalog::All)? {
        let last = last_user(&mut client, &row.id).unwrap_or_default();
        row.preview = last.chars().take(400).collect();
        if row.title == title
            || choice_label(&row.title) == title
            || row.id == title
            || (!last.is_empty()
                && (last == title || row.preview == title || choice_label(&row.preview) == title))
        {
            matches.push(row);
        }
    }
    Ok(matches)
}

pub(crate) fn lookup(id: &str) -> Result<Session> {
    let mut client = Client::reader()?;
    let mut result = session(&client.thread(id)?)?;
    result.preview = last_user(&mut client, id)?.chars().take(400).collect();
    Ok(result)
}

fn handoff_input(text: &str) -> bool {
    text.trim_start().starts_with("[dm handoff ")
}

fn text_parts(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.to_owned();
    }
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter(|part| {
            matches!(
                field(part, "type"),
                Some("text" | "inputText" | "outputText" | "input_text" | "output_text")
            )
        })
        .filter_map(|part| field(part, "text"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn retrieval_command(command: &str) -> bool {
    command.contains("resume")
        && command.contains("--context")
        && (command.contains("--ticket")
            || command.contains("dm")
            || command.contains("session-mail"))
}

fn context_output(text: &str) -> bool {
    text.contains("dm-handoff-context") && text.contains("ticket") && text.contains("entries")
}

fn entry(turn: &str, item: &Value) -> Option<Entry> {
    let id = field(item, "id")?;
    let (role, text) = match field(item, "type")? {
        "userMessage" => {
            let text = text_parts(&item["content"]);
            if handoff_input(&text) {
                return None;
            }
            ("user", text)
        }
        "agentMessage"
            if item
                .pointer("/moderation/moderated")
                .and_then(Value::as_bool)
                != Some(true) =>
        {
            ("assistant", field(item, "text")?.to_owned())
        }
        "plan" => ("assistant", field(item, "text")?.to_owned()),
        "commandExecution" => {
            if field(item, "command").is_some_and(retrieval_command) {
                return None;
            }
            let output = field(item, "aggregatedOutput").unwrap_or_default();
            let status = field(item, "status").unwrap_or("unknown");
            let exit = item["exitCode"]
                .as_i64()
                .map(|n| format!(", exit {n}"))
                .unwrap_or_default();
            ("tool", format!("Command {status}{exit}\n{output}"))
        }
        "fileChange" => {
            let changes = item["changes"]
                .as_array()?
                .iter()
                .filter_map(|change| field(change, "path"))
                .collect::<Vec<_>>();
            if changes.is_empty() {
                return None;
            }
            (
                "tool",
                format!(
                    "File changes ({})\n{}",
                    field(item, "status").unwrap_or("unknown"),
                    changes.join("\n")
                ),
            )
        }
        "functionCallOutput" => {
            let content = text_parts(&item["output"]);
            if content.is_empty() {
                return None;
            }
            ("tool", format!("{}\n{content}", field(item, "name")?))
        }
        "mcpToolCall" | "dynamicToolCall" => {
            let content = if item["type"] == "mcpToolCall" {
                text_parts(&item["result"]["content"])
            } else {
                text_parts(&item["contentItems"])
            };
            let text = if content.is_empty() {
                field(&item["error"], "message")?.to_owned()
            } else {
                content
            };
            ("tool", format!("{}\n{text}", field(item, "tool")?))
        }
        // Do not propagate reasoning, hooks, policy, or serialized tool arguments.
        _ => return None,
    };
    if text.trim().is_empty() || (role == "tool" && context_output(&text)) {
        return None;
    }
    Some(Entry {
        key: format!("{turn}/{id}"),
        role: role.into(),
        text,
    })
}

fn clamp_text(text: &mut String, max: usize) -> bool {
    if text.len() <= max {
        return false;
    }
    const OMISSION: &str = "\n[…]\n";
    if max < OMISSION.len() {
        text.truncate(text.floor_char_boundary(max));
        return true;
    }
    let keep = max - OMISSION.len();
    let first = text.floor_char_boundary(keep / 2);
    let last = text.ceil_char_boundary(text.len() - (keep - first));
    text.replace_range(first..last, OMISSION);
    true
}

fn visit_turn(turn: &Value, visit: &mut impl FnMut(&str, &Value) -> Result<bool>) -> Result<bool> {
    let turn_id = field(turn, "id").context("Codex returned a turn without an ID")?;
    let items = turn["items"]
        .as_array()
        .context("Codex returned a turn without items")?;
    for item in items.iter().rev() {
        if !visit(turn_id, item)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Reads host-normalized items once, newest first. A legacy store exposes the
/// same item representation in thread/read rather than paginated turns.
fn scan_turns(
    client: &mut Client,
    id: &str,
    view: &str,
    mut visit: impl FnMut(&str, &Value) -> Result<bool>,
) -> Result<()> {
    let mut seen = HashSet::new();
    let mut cursor = None;
    loop {
        let result = client.request(
            "thread/turns/list",
            json!({
                "threadId":id,"sortDirection":"desc","itemsView":view,"limit":3,"cursor":cursor
            }),
        );
        let page = match result {
            Err(e) if cursor.is_none() && e.to_string().contains("not materialized yet") => {
                return Ok(());
            }
            Err(e) if cursor.is_none() && e.to_string().contains("list_turns is not supported") => {
                let result =
                    client.request("thread/read", json!({"threadId":id,"includeTurns":true}));
                let page = match result {
                    Err(e) if e.to_string().contains("not materialized yet") => return Ok(()),
                    result => result?,
                };
                let thread = &page["thread"];
                ensure!(
                    field(thread, "id") == Some(id),
                    "Codex returned a different thread"
                );
                for turn in thread["turns"]
                    .as_array()
                    .context("Codex returned no saved turns")?
                    .iter()
                    .rev()
                {
                    if !visit_turn(turn, &mut visit)? {
                        break;
                    }
                }
                return Ok(());
            }
            result => result?,
        };
        for turn in rows(&page)? {
            if !visit_turn(turn, &mut visit)? {
                return Ok(());
            }
        }
        cursor = advance(&page, &mut seen)?;
        if cursor.is_none() {
            return Ok(());
        }
    }
}

fn last_user(client: &mut Client, id: &str) -> Result<String> {
    let mut latest = String::new();
    scan_turns(client, id, "summary", |turn, item| {
        if item["type"] == "userMessage"
            && let Some(user) = entry(turn, item)
        {
            latest = user.text;
            return Ok(false);
        }
        Ok(true)
    })?;
    Ok(latest)
}

pub(crate) fn history(id: &str) -> Result<History> {
    history_from(&mut Client::reader()?, id)
}

fn history_from(client: &mut Client, id: &str) -> Result<History> {
    client.thread(id)?;
    let mut history = History::default();
    let mut used = 0;
    let mut seen = HashSet::new();
    scan_turns(client, id, "full", |turn, item| {
        if item["type"] == "contextCompaction" {
            history.truncated = true;
        }
        let Some(mut record) = entry(turn, item) else {
            return Ok(true);
        };
        if !seen.insert(record.key.clone()) {
            return Ok(true);
        }
        history.has_answered |= item["type"] == "agentMessage" && item["phase"] != "commentary";
        history.user_requests += usize::from(record.role == "user");
        if history.entries.len() == MAX_RECORDS || MAX_TEXT - used < 32 {
            history.truncated = true;
            return Ok(false);
        }
        history.truncated |= clamp_text(&mut record.text, MAX_PER_RECORD.min(MAX_TEXT - used));
        used += record.text.len();
        history.entries.push(record);
        Ok(true)
    })?;
    history.entries.reverse();
    Ok(history)
}

fn ticket_name(ticket: &str) -> Result<String> {
    Ok(format!(
        "dm-handoff-{}",
        uuid::Uuid::try_parse(ticket).context("Invalid Codex handoff ticket")?
    ))
}

fn named_ids(reader: impl BufRead, name: &str) -> Result<HashSet<String>> {
    let mut ids = HashSet::new();
    for line in reader.lines() {
        let line = line?;
        if !line.contains(name) {
            continue;
        }
        let record: Value =
            serde_json::from_str(&line).context("Read the Codex thread name index")?;
        if field(&record, "thread_name") == Some(name)
            && let Some(id) = field(&record, "id").filter(|id| identity(id))
        {
            ids.insert(id.to_owned());
        }
    }
    Ok(ids)
}

/// Newly named blank threads are persisted but hidden from thread/list. Codex
/// keeps their IDs in its local name index. Treat that index as a hint and
/// require the native API to verify the name, ID, worktree, and empty history.
pub(crate) fn recover_start(cwd: &Path, ticket: &str) -> Result<Option<String>> {
    let name = ticket_name(ticket)?;
    let path = profile_home()
        .context("Missing Codex profile")?
        .join("session_index.jsonl");
    let file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).context("Read Codex's local thread name index"),
    };
    let ids = named_ids(BufReader::new(file), &name)?;
    if ids.is_empty() {
        return Ok(None);
    }
    let mut client = Client::reader()?;
    let cwd = cwd.canonicalize()?;
    let mut found = None;
    for id in ids {
        let raw = client.thread(&id)?;
        if field(&raw, "name") != Some(name.as_str()) {
            continue;
        }
        ensure!(
            raw["ephemeral"] != true && session(&raw)?.cwd.canonicalize()? == cwd,
            "Codex handoff name belongs to a different worktree or ephemeral thread"
        );
        let queue = client.request("thread/queue/list", json!({"threadId":id,"limit":1}))?;
        ensure!(
            rows(&queue)?.is_empty(),
            "Codex's unbound handoff thread already has pending input"
        );
        scan_turns(&mut client, &id, "full", |_, item| {
            ensure!(
                matches!(
                    field(item, "type"),
                    Some("hookPrompt" | "contextCompaction")
                ),
                "Codex's unbound handoff thread already contains activity"
            );
            Ok(true)
        })?;
        ensure!(
            found.replace(id).is_none(),
            "Multiple Codex threads claim this handoff"
        );
    }
    Ok(found)
}

pub(crate) fn start(cwd: &Path, ticket: &str) -> Result<String> {
    let cwd = cwd
        .canonicalize()
        .context("Resolve the target Codex working directory")
        .map_err(not_sent)?;
    if !cwd.is_dir() {
        return Err(not_sent("Codex needs an existing working directory"));
    }
    let name = ticket_name(ticket).map_err(not_sent)?;
    let mut client = Client::target().map_err(not_sent)?;
    let result = client.request("thread/start", json!({"cwd":cwd,"ephemeral":false}))?;
    let created = session(&result["thread"])?;
    ensure!(
        created.cwd.canonicalize()? == cwd,
        "Codex opened a different working directory"
    );
    ensure!(
        result["thread"]["ephemeral"] != true,
        "Codex created an ephemeral thread"
    );
    // Naming materializes a blank rollout without submitting any model input.
    // From this point a failure is ambiguous and must not trigger a second start.
    client
        .request(
            "thread/name/set",
            json!({"threadId":created.id,"name":name}),
        )
        .map_err(|e| {
            anyhow::anyhow!(
                "Codex created {} but did not confirm its handoff name: {e}",
                created.id
            )
        })?;
    let saved = client
        .thread(&created.id)
        .map_err(|e| anyhow::anyhow!("Verify Codex's newly named thread {}: {e}", created.id))?;
    ensure!(
        field(&saved, "name") == Some(name.as_str()),
        "Codex did not preserve the new handoff name"
    );
    Ok(created.id)
}

fn matching_message(content: &Value, prompt: &str) -> Result<()> {
    ensure!(
        text_parts(content) == prompt,
        "The Codex handoff request ID belongs to a different input"
    );
    Ok(())
}

#[derive(PartialEq)]
enum Delivery {
    New,
    Queued,
    Recorded,
}

fn delivery_state(client: &mut Client, id: &str, prompt: &str, key: &str) -> Result<Delivery> {
    let mut cursor = None;
    let mut seen = HashSet::new();
    loop {
        let page = client.request(
            "thread/queue/list",
            json!({"threadId":id,"limit":100,"cursor":cursor}),
        )?;
        for item in rows(&page)? {
            if field(item, "clientUserMessageId") == Some(key) {
                matching_message(&item["input"], prompt)?;
                return Ok(Delivery::Queued);
            }
        }
        cursor = advance(&page, &mut seen)?;
        if cursor.is_none() {
            break;
        }
    }
    let mut found = false;
    scan_turns(client, id, "full", |_, item| {
        if item["type"] == "userMessage" {
            if field(item, "clientId") == Some(key) {
                matching_message(&item["content"], prompt)?;
                found = true;
            } else if handoff_input(prompt) && text_parts(&item["content"]) == prompt {
                // Older histories may retain the input text without its client ID.
                found = true;
            }
        }
        Ok(!found)
    })?;
    Ok(if found {
        Delivery::Recorded
    } else {
        Delivery::New
    })
}

pub(crate) fn deliver(id: &str, prompt: &str, request_id: &str) -> Result<()> {
    if uuid::Uuid::try_parse(request_id).is_err()
        || !prompt.starts_with(&format!("[dm handoff {request_id}]"))
    {
        return Err(not_sent(
            "Expected a Codex handoff ticket hint matching its request ID",
        ));
    }
    let mut client = Client::target().map_err(not_sent)?;
    let thread = client.thread(id).map_err(not_sent)?;
    if thread["canAcceptDirectInput"] == false {
        return Err(not_sent("This Codex thread does not accept direct input"));
    }
    let unloaded = match field(&thread["status"], "type") {
        Some("notLoaded") => true,
        Some("idle" | "active") => false,
        status => {
            return Err(not_sent(format!(
                "Codex thread cannot receive a handoff in state {status:?}"
            )));
        }
    };
    let state = delivery_state(&mut client, id, prompt, request_id).map_err(not_sent)?;
    if state == Delivery::Recorded {
        return Ok(());
    }
    if state == Delivery::New {
        let result = client.request(
            "thread/queue/add",
            json!({
                "threadId":id,"input":[{"type":"text","text":prompt,"text_elements":[]}],
                "clientUserMessageId":request_id
            }),
        )?;
        let receipt = &result["queuedSubmission"];
        ensure!(
            field(receipt, "id").is_some()
                && field(receipt, "clientUserMessageId") == Some(request_id),
            "Codex did not acknowledge the handoff request ID"
        );
    }
    if unloaded {
        let result = client
            .request("thread/resume", json!({"threadId":id,"excludeTurns":true}))
            .map_err(|err| {
                anyhow::anyhow!("Codex accepted the handoff but could not resume its thread: {err}")
            })?;
        ensure!(
            field(&result["thread"], "id") == Some(id),
            "Codex resumed a different thread"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use std::thread::{self, JoinHandle};
    use tungstenite::{Message, WebSocket, protocol::Role};

    // An isolated socket pair exercises the same wire format as the shared daemon.
    fn scripted(replies: Vec<(&'static str, Value)>) -> (Client, JoinHandle<Vec<Value>>) {
        let (client, server) = UnixStream::pair().unwrap();
        let handle = thread::spawn(move || {
            let mut socket = WebSocket::from_raw_socket(server, Role::Server, None);
            let mut requests = Vec::new();
            for (method, reply) in replies {
                let packet: Value =
                    serde_json::from_str(socket.read().unwrap().to_text().unwrap()).unwrap();
                assert_eq!(packet["method"], method);
                let mut reply = reply;
                reply["id"] = packet["id"].clone();
                socket.send(Message::text(reply.to_string())).unwrap();
                requests.push(packet["params"].clone());
            }
            requests
        });
        let stream = super::super::TimedStream {
            stream: client,
            deadline: Instant::now() + BUDGET,
        };
        let rpc = Rpc {
            ws: WebSocket::from_raw_socket(stream, Role::Client, None),
            next_id: 0,
            deadline: Instant::now() + BUDGET,
        };
        (Client::Shared(Box::new(rpc)), handle)
    }

    fn user(id: &str, text: &str) -> Value {
        json!({"type":"userMessage","id":id,"content":[{"type":"text","text":text}]})
    }

    #[test]
    fn fork_metadata_uses_native_thread_and_unix_seconds() {
        let data = json!({"id":"fork","sessionId":"shared","forkedFromId":"parent","cwd":"/tmp",
            "updatedAt":81,"createdAt":30,"name":"named fork","preview":"first user input"});
        let session = session(&data).unwrap();
        assert_eq!(session.id, "fork");
        assert_eq!(session.title, "named fork");
        assert_eq!(session.updated, 81);
    }

    #[test]
    fn name_search_reads_later_pages_and_archives() {
        let source = |id: &str, time: i64| json!({"id":id,"cwd":"/tmp","name":"same title","updatedAt":time});
        let (mut client, server) = scripted(vec![
            (
                "thread/list",
                json!({"result":{"data":[source("new",30)],"nextCursor":"older"}}),
            ),
            ("thread/list", json!({"result":{"data":[source("old",9)]}})),
            (
                "thread/list",
                json!({"result":{"data":[source("archived",15)]}}),
            ),
        ]);
        let rows = collect_sessions(&mut client, Catalog::All).unwrap();
        assert_eq!(
            rows.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            ["new", "archived", "old"]
        );
        let requests = server.join().unwrap();
        assert_eq!(requests[1]["cursor"], "older");
        assert_eq!(requests[2]["archived"], true);
    }

    #[test]
    fn name_index_uses_exact_ticket_not_a_prefix_or_a_display_name() {
        let ticket = "dm-handoff-123";
        let data = concat!(
            "{\"id\":\"longer\",\"thread_name\":\"dm-handoff-1234\"}\n",
            "{\"id\":\"target\",\"thread_name\":\"dm-handoff-123\"}\n",
            "{\"id\":\"target\",\"thread_name\":\"dm-handoff-123\"}\n",
            "{\"id\":\"../elsewhere\",\"thread_name\":\"dm-handoff-123\"}\n"
        );
        assert_eq!(
            named_ids(data.as_bytes(), ticket).unwrap(),
            HashSet::from(["target".into()])
        );
    }

    #[test]
    fn pages_restore_original_chronology_and_omit_injected_or_hidden_items() {
        let command = json!({"type":"commandExecution","id":"tool","status":"completed","exitCode":2,
            "command":"a-command-with-private-arguments","aggregatedOutput":"build failed"});
        let ticket_tool = json!({"type":"commandExecution","id":"read","command":"dm resume --ticket abc --context --json",
            "aggregatedOutput":"original handoff content"});
        let inline_tool = json!({"type":"commandExecution","id":"inline","command":"/opt/bin/dm resume --from claude/xyz --context --json",
            "aggregatedOutput":"an incomplete restored JSON result without the marker"});
        let ticket_result = json!({"type":"functionCallOutput","name":"exec","id":"another",
            "output":[{"type":"input_text","text":"{\"source\":\"dm-handoff-context\",\"ticket\":\"abc\",\"entries\":[]}"}]});
        let page1 = json!({"data":[{"id":"new","items":[user("request","repeat"),command,
            {"type":"agentMessage","id":"answer","text":"fix the build"}]}],"nextCursor":"older"});
        let page2 = json!({"data":[{"id":"old","items":[user("request","repeat"),user("wake","[dm handoff abc] read the ticket"),
            ticket_tool,ticket_result,inline_tool,{"type":"reasoning","id":"secret","summary":"private"},
            {"type":"hookPrompt","id":"hook","fragments":[]},{"type":"contextCompaction","id":"compact"}]}],"nextCursor":null});
        let (mut client, server) = scripted(vec![
            (
                "thread/read",
                json!({"result":{"thread":{"id":"fork","sessionId":"shared"}}}),
            ),
            ("thread/turns/list", json!({"result":page1})),
            ("thread/turns/list", json!({"result":page2})),
        ]);
        let history = history_from(&mut client, "fork").unwrap();
        let requests = server.join().unwrap();
        assert_eq!(requests[2]["cursor"], "older");
        assert_eq!(requests[2]["threadId"], "fork");
        assert_eq!(requests[1]["itemsView"], "full");
        assert!(history.truncated);
        let rows: Vec<_> = history
            .entries
            .iter()
            .map(|e| (e.key.as_str(), e.role.as_str(), e.text.as_str()))
            .collect();
        assert_eq!(
            rows,
            vec![
                ("old/request", "user", "repeat"),
                ("new/request", "user", "repeat"),
                (
                    "new/tool",
                    "tool",
                    "Command completed, exit 2\nbuild failed"
                ),
                ("new/answer", "assistant", "fix the build")
            ]
        );
    }

    #[test]
    fn directory_lookup_indexes_aliases_then_scans_only_the_selected_paths() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().canonicalize().unwrap();
        let alias = cwd.join("alias");
        std::os::unix::fs::symlink(&cwd, &alias).unwrap();
        let outside = cwd.parent().unwrap();
        let source = |id: &str, path: &Path| json!({"id":id,"cwd":path,"name":id,"updatedAt":1});
        let page = |rows: Value| json!({"result":{"data":rows,"nextCursor":null}});
        let (mut client, server) = scripted(vec![
            ("thread/list", page(json!([source("other", outside)]))),
            ("thread/list", page(json!([source("saved-alias", &alias)]))),
            (
                "thread/list",
                page(json!([source("fresh", &cwd), source("other", outside)])),
            ),
            ("thread/list", page(json!([source("saved-alias", &alias)]))),
            ("thread/turns/list", page(json!([]))),
            ("thread/turns/list", page(json!([]))),
        ]);
        let matches = directory_sessions(&mut client, &cwd).unwrap();
        assert_eq!(
            matches.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["fresh", "saved-alias"]
        );
        let requests = server.join().unwrap();
        assert_eq!(requests[0]["useStateDbOnly"], true);
        assert_eq!(requests[1]["useStateDbOnly"], true);
        let paths = json!([cwd, alias]);
        for req in &requests[2..4] {
            assert_eq!(req["cwd"], paths);
            assert!(req.get("useStateDbOnly").is_none());
        }
        assert_eq!(requests[3]["archived"], true);
    }

    #[test]
    fn preview_skips_newest_ticket_and_legacy_read_confirms_thread() {
        let (mut client, server) = scripted(vec![
            (
                "thread/turns/list",
                json!({"error":{"code":-32601,"message":"list_turns is not supported yet"}}),
            ),
            (
                "thread/read",
                json!({"result":{"thread":{"id":"thread","turns":[
                {"id":"first","items":[user("a","first")]},{"id":"last","items":[user("b","last human request")]},
                {"id":"wake","items":[user("c","[dm handoff abc] go")]}]}}}),
            ),
        ]);
        assert_eq!(
            last_user(&mut client, "thread").unwrap(),
            "last human request"
        );
        let requests = server.join().unwrap();
        assert_eq!(requests[0]["itemsView"], "summary");
        assert_eq!(requests[1]["includeTurns"], true);
        let (mut client, server) = scripted(vec![(
            "thread/read",
            json!({"result":{"thread":{"sessionId":"thread","id":"unrelated"}}}),
        )]);
        assert!(history_from(&mut client, "thread").is_err());
        server.join().unwrap();
    }

    #[test]
    fn saved_and_queued_request_ids_are_checked_against_the_bound_input() {
        let prompt = "[dm handoff fixture] resume";
        let (mut client, server) = scripted(vec![
            (
                "thread/queue/list",
                json!({"result":{"data":[],"nextCursor":null}}),
            ),
            (
                "thread/turns/list",
                json!({"result":{"data":[{"id":"turn","items":[user("a",prompt)]}]}}),
            ),
        ]);
        assert!(
            delivery_state(&mut client, "thread", prompt, "fixture").unwrap() == Delivery::Recorded
        );
        server.join().unwrap();
        for (waiting, successful) in [(prompt, true), ("different", false)] {
            let (mut client, server) = scripted(vec![
                (
                    "thread/queue/list",
                    json!({"result":{"data":[],"nextCursor":"next"}}),
                ),
                (
                    "thread/queue/list",
                    json!({"result":{"data":[{"clientUserMessageId":"fixture",
                    "input":[{"type":"text","text":waiting}]}]}}),
                ),
            ]);
            let result = delivery_state(&mut client, "thread", prompt, "fixture");
            assert_eq!(result.is_ok_and(|s| s == Delivery::Queued), successful);
            assert_eq!(server.join().unwrap()[1]["cursor"], "next");
        }
    }

    #[test]
    fn clips_at_character_boundaries_and_omits_nontext_function_results() {
        let mut body = "시작".repeat(20) + "마지막";
        assert!(clamp_text(&mut body, 24));
        assert!(body.len() <= 24 && body.starts_with("시") && body.ends_with("마지막"));
        let tool = json!({"id":"f","type":"mcpToolCall","tool":"build","arguments":{"token":"private"},
            "result":{"content":[{"type":"image","data":"image bytes"},{"type":"text","text":"compiled"}]}});
        assert_eq!(entry("turn", &tool).unwrap().text, "build\ncompiled");
        assert!(entry("turn",&json!({"id":"a","type":"agentMessage","text":"hidden","moderation":{"moderated":true}})).is_none());
    }
}
