use std::{
    collections::{HashMap, HashSet},
    env,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    os::unix::{fs::MetadataExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{Mode, OFlags, open, openat};
use serde_json::{Value, json};
use uuid::Uuid;
use wait_timeout::ChildExt;

use super::super::{Route, WakeError, command, field};
use super::{connect, published_route};
use crate::{
    handoff::{Entry, History, Provider, Session, choice_label, clean_command},
    model::Fault,
};

const TRANSCRIPT_BYTES: u64 = 4 * 1024 * 1024;
const CONTEXT_ENTRIES: usize = 128;
const ENTRY_BYTES: usize = 12 * 1024;
const CONTEXT_BYTES: usize = 64 * 1024;
const TITLE_ROW_BYTES: u64 = 64 * 1024;
const TITLE_BYTES: usize = 240;
const PREVIEW_BYTES: usize = 400;
const SESSION_LIST_LIMIT: usize = 80;
const REGISTRY_WAIT: Duration = Duration::from_secs(6);

fn native_id(id: &str) -> Result<&str> {
    ensure!(
        Uuid::try_parse(id).is_ok_and(|value| value.to_string() == id),
        "Use an exact Claude session UUID"
    );
    Ok(id)
}

pub(crate) fn configured_profile() -> Option<PathBuf> {
    env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn profile() -> Result<PathBuf> {
    configured_profile()
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".claude")))
        .context("Cannot locate the Claude profile")
}

fn owned(metadata: &fs::Metadata) -> bool {
    metadata.uid() == rustix::process::getuid().as_raw()
}

struct Transcript {
    project: OsString,
    id: String,
    updated: i64,
}

struct Projects {
    path: PathBuf,
    dir: File,
}

impl Projects {
    fn open(profile: &Path) -> Result<Option<Self>> {
        let path = profile.join("projects");
        let dir = match open(
            &path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => File::from(fd),
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(error) => return Err(error).context("Open the selected Claude projects directory"),
        };
        ensure!(
            owned(&dir.metadata()?),
            "The Claude projects directory belongs to another user"
        );
        Ok(Some(Self { path, dir }))
    }

    fn candidates(&self, id: Option<&str>) -> Result<Vec<Transcript>> {
        let mut output = Vec::new();
        for project in fs::read_dir(&self.path)? {
            let project = project?;
            if !project.file_type()?.is_dir() {
                continue;
            }
            if let Some(id) = id {
                let path = project.path().join(format!("{id}.jsonl"));
                if let Some(candidate) = Self::candidate(project.file_name(), &path)? {
                    output.push(candidate);
                }
            } else {
                for child in fs::read_dir(project.path())? {
                    let child = child?;
                    if let Some(candidate) = Self::candidate(project.file_name(), &child.path())? {
                        output.push(candidate);
                    }
                }
            }
        }
        Ok(output)
    }

    fn candidate(project: OsString, path: &Path) -> Result<Option<Transcript>> {
        if path.extension() != Some(OsStr::new("jsonl")) {
            return Ok(None);
        }
        let Some(id) = path
            .file_stem()
            .and_then(OsStr::to_str)
            .and_then(|id| native_id(id).ok())
        else {
            return Ok(None);
        };
        let entry = match path.symlink_metadata() {
            Ok(entry) => entry,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if !entry.is_file() || !owned(&entry) {
            return Ok(None);
        }
        let updated = entry
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |value| value.as_secs() as i64);
        Ok(Some(Transcript {
            project,
            id: id.into(),
            updated,
        }))
    }

    fn file(&self, transcript: &Transcript) -> Result<File> {
        let project = File::from(
            openat(
                &self.dir,
                &transcript.project,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .context("Open the local Claude transcript project")?,
        );
        ensure!(
            owned(&project.metadata()?),
            "Claude project directory belongs to another user"
        );
        let file = File::from(
            openat(
                &project,
                format!("{}.jsonl", transcript.id),
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .context("Open the selected Claude transcript")?,
        );
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file() && owned(&metadata),
            "Expected a transcript owned by the current user"
        );
        Ok(file)
    }

    fn read(&self, transcript: &Transcript) -> Result<Parsed> {
        let mut file = self.file(transcript)?;
        let length = file.metadata()?.len();
        let offset = length.saturating_sub(TRANSCRIPT_BYTES);
        if offset > 0 {
            file.seek(SeekFrom::Start(offset - 1))?;
        }
        let mut reader = BufReader::new(file.take(length.saturating_sub(offset.saturating_sub(1))));
        if offset > 0 {
            reader.skip_until(b'\n')?;
        }
        read_history(reader, &transcript.id, offset > 0)
    }

    fn title(&self, transcript: &Transcript) -> Result<Option<String>> {
        let file = self.file(transcript)?;
        let length = file.metadata()?.len();
        read_title(BufReader::new(file.take(length)), &transcript.id)
    }
}

struct Turn {
    parent: Option<String>,
    compact_parent: Option<String>,
    compact_boundary: bool,
    order: usize,
    cwd: Option<PathBuf>,
    entries: Vec<Entry>,
    shortened: bool,
    has_answered: bool,
}

#[derive(Default)]
struct Parsed {
    history: History,
    title: Option<String>,
    title_complete: bool,
    cwd: Option<PathBuf>,
}

#[derive(Default)]
struct Titles {
    custom: Option<String>,
    automatic: Option<String>,
}

impl Titles {
    fn record(&mut self, row: &Value) {
        let (entry, key) = match field(row, "type") {
            Some("custom-title") => (&mut self.custom, "customTitle"),
            Some("ai-title") => (&mut self.automatic, "aiTitle"),
            _ => return,
        };
        *entry = field(row, key)
            .filter(|title| visible_text(title))
            .map(str::to_owned);
    }

    fn title(self) -> Option<String> {
        self.custom.or(self.automatic)
    }
}

fn in_session(row: &Value, id: &str) -> bool {
    field(row, "sessionId") == Some(id)
        && row["isSidechain"] != true
        && field(row, "agentId").is_none()
}

fn read_title(mut reader: impl BufRead, id: &str) -> Result<Option<String>> {
    let mut titles = Titles::default();
    let mut first_user = None;
    let mut can_find_first_user = true;
    let mut line = Vec::new();
    loop {
        line.clear();
        let size = (&mut reader)
            .take(TITLE_ROW_BYTES)
            .read_until(b'\n', &mut line)?;
        if size == 0 {
            break;
        }
        if size as u64 == TITLE_ROW_BYTES && !line.ends_with(b"\n") {
            reader.skip_until(b'\n')?;
            can_find_first_user = false;
            continue;
        }
        let looking_for_first_user = can_find_first_user && first_user.is_none();
        let title_record = line
            .split(|&byte| byte == b'"')
            .any(|part| matches!(part, b"custom-title" | b"ai-title"));
        if (looking_for_first_user || title_record)
            && let Ok(row) = serde_json::from_slice::<Value>(&line)
            && in_session(&row, id)
        {
            titles.record(&row);
            if looking_for_first_user
                && row["type"] == "user"
                && let Some(uuid) = field(&row, "uuid").and_then(|id| native_id(id).ok())
            {
                first_user = visible_entries(&row, uuid)
                    .0
                    .first()
                    .map(|entry| snippet(&entry.text, 120));
            }
        }
    }
    Ok(titles.title().or(first_user))
}

fn absolute_path(row: &Value, key: &str) -> Option<PathBuf> {
    field(row, key)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

fn bounded(text: &str, limit: usize) -> String {
    text[..text.floor_char_boundary(limit.min(text.len()))].into()
}

fn snippet(text: &str, limit: usize) -> String {
    bounded(text, limit)
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}

fn visible_text(text: &str) -> bool {
    let text = text.trim();
    let internal_json = text.starts_with('{')
        && (text.contains("\"dm-handoff-context\"") || text.contains("\"session-mail\""))
        && serde_json::from_str::<Value>(text).is_ok_and(|value| {
            matches!(
                field(&value, "source"),
                Some("dm-handoff-context" | "session-mail")
            )
        });
    !text.is_empty()
        && !text.starts_with("[dm handoff ")
        && !text.starts_with("Another Claude session sent a message:")
        && !internal_json
        && !text.contains("<system-reminder>")
        && ![
            "<command-name>",
            "<local-command-",
            "<tool_result>",
            "<user-prompt-submit-hook>",
            "<user_prompt_submit_hook>",
            "This session is being continued from a previous conversation",
        ]
        .iter()
        .any(|prefix| text.starts_with(prefix))
}

fn visible_entries(row: &Value, uuid: &str) -> (Vec<Entry>, bool) {
    let message = &row["message"];
    let role = field(row, "type").unwrap_or_default();
    if !matches!(role, "user" | "assistant")
        || field(message, "role") != Some(role)
        || field(message, "model") == Some("<synthetic>")
        || [
            "isMeta",
            "isCompactSummary",
            "isApiErrorMessage",
            "isVisibleInTranscriptOnly",
        ]
        .iter()
        .any(|key| row[key] == true)
    {
        return (vec![], false);
    }

    let mut entries = Vec::new();
    let mut shortened = false;
    let mut append = |index: usize, text: &str| {
        if visible_text(text) {
            shortened |= text.len() > ENTRY_BYTES;
            entries.push(Entry {
                key: format!("{uuid}:{index}"),
                role: role.into(),
                text: bounded(text, ENTRY_BYTES),
            });
        }
    };
    let content = &message["content"];
    if let Some(text) = content.as_str() {
        append(0, text);
    } else if let Some(blocks) = content.as_array() {
        for (index, block) in blocks.iter().enumerate() {
            if block["type"] == "text"
                && let Some(text) = field(block, "text")
            {
                append(index, text);
            }
        }
    }
    (entries, shortened)
}

fn read_history(mut reader: impl BufRead, id: &str, from_tail: bool) -> Result<Parsed> {
    let mut parsed = Parsed::default();
    parsed.history.truncated = from_tail;
    let mut titles = Titles::default();
    let mut first_user = None;
    let mut leaf = None;
    let mut turns = HashMap::new();
    let mut order = 0;
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line)? != 0 {
        order += 1;
        let row = serde_json::from_slice::<Value>(&line);
        line.clear();
        let Ok(row) = row else {
            parsed.history.truncated = true;
            continue;
        };
        if !in_session(&row, id) {
            continue;
        }
        let kind = field(&row, "type");
        if kind == Some("last-prompt") {
            if let Some(id) = field(&row, "leafUuid").filter(|id| turns.contains_key(*id)) {
                leaf = Some(id.to_owned());
            }
            continue;
        }
        titles.record(&row);
        if !matches!(kind, Some("user" | "assistant" | "system" | "attachment")) {
            continue;
        }
        let Some(uuid) = field(&row, "uuid").and_then(|id| native_id(id).ok()) else {
            continue;
        };
        let compact_boundary = kind == Some("system") && row["subtype"] == "compact_boundary";
        let (entries, shortened) = visible_entries(&row, uuid);
        let has_answered = kind == Some("assistant")
            && !entries.is_empty()
            && match row["message"].get("stop_reason") {
                None => true,
                Some(reason) => matches!(
                    reason.as_str(),
                    Some("end_turn" | "stop_sequence" | "max_tokens" | "refusal")
                ),
            };
        if !from_tail && first_user.is_none() && kind == Some("user") {
            first_user = entries.first().map(|entry| snippet(&entry.text, 120));
        }
        let parent = field(&row, "parentUuid").map(str::to_owned);
        let compact_parent = compact_boundary
            .then(|| field(&row, "logicalParentUuid").map(str::to_owned))
            .flatten();
        turns.insert(
            uuid.to_owned(),
            Turn {
                parent,
                compact_parent,
                compact_boundary,
                order,
                cwd: absolute_path(&row, "cwd"),
                entries,
                shortened,
                has_answered,
            },
        );
        leaf = Some(uuid.to_owned());
    }

    // A custom title in the tail supersedes older names. An automatic title in
    // the same tail does not establish that an earlier custom title is absent.
    parsed.title_complete = !from_tail || titles.custom.is_some();
    parsed.title = titles.title().or(first_user);
    let mut visited = HashSet::new();
    let mut bytes = 0;
    let mut current = leaf.as_deref();
    'chain: while let Some(id) = current {
        let Some(turn) = turns.get(id).filter(|_| visited.insert(id)) else {
            parsed.history.truncated = true;
            break;
        };
        if parsed.cwd.is_none() {
            parsed.cwd.clone_from(&turn.cwd);
        }
        parsed.history.truncated |= turn.compact_boundary || turn.shortened;
        parsed.history.has_answered |= turn.has_answered;
        parsed.history.user_requests += usize::from(turn.entries.iter().any(|e| e.role == "user"));
        for entry in turn.entries.iter().rev() {
            bytes += entry.text.len() + entry.key.len();
            if bytes > CONTEXT_BYTES || parsed.history.entries.len() == CONTEXT_ENTRIES {
                parsed.history.truncated = true;
                break 'chain;
            }
            parsed.history.entries.push(entry.clone());
        }
        current = turn.parent.as_deref().or_else(|| {
            turn.compact_parent.as_deref().filter(|id| {
                turns
                    .get(*id)
                    .is_some_and(|parent| parent.order < turn.order)
            })
        });
    }
    parsed.history.entries.reverse();
    Ok(parsed)
}

fn active_rows(all: bool) -> Result<Vec<Value>> {
    let args: &[_] = if all {
        &["agents", "--json", "--all"]
    } else {
        &["agents", "--json"]
    };
    let result = command::json("claude", args, None)?;
    match result {
        Value::Array(rows) => Ok(rows),
        _ => bail!("Invalid Claude session inventory"),
    }
}

fn unique_row<'a>(rows: &'a [Value], id: &str) -> Result<Option<&'a Value>> {
    let mut matches = rows
        .iter()
        .filter(|row| field(row, "sessionId") == Some(id));
    let found = matches.next();
    ensure!(
        matches.next().is_none(),
        "Multiple Claude sessions claim {id}"
    );
    Ok(found)
}

fn last_user(history: &History) -> Option<&str> {
    history
        .entries
        .iter()
        .rev()
        .find(|entry| entry.role == "user")
        .map(|entry| entry.text.as_str())
}

fn session(id: &str, updated: i64, parsed: Parsed, live: Option<&Value>) -> Result<Session> {
    let cwd = live
        .and_then(|row| absolute_path(row, "cwd"))
        .or(parsed.cwd)
        .context("Claude session has no verified working directory")?;
    let users = parsed
        .history
        .entries
        .iter()
        .filter(|entry| entry.role == "user");
    let preview =
        last_user(&parsed.history).map_or_else(String::new, |text| snippet(text, PREVIEW_BYTES));
    let title = live
        .and_then(native_title)
        .map(|name| snippet(name, TITLE_BYTES))
        .or_else(|| parsed.title.map(|title| snippet(&title, TITLE_BYTES)))
        .or_else(|| users.take(1).next().map(|entry| snippet(&entry.text, 120)))
        .unwrap_or_else(|| id.to_owned());
    let updated = updated.max(
        live.and_then(|row| row["startedAt"].as_i64())
            .unwrap_or_default()
            / 1000,
    );
    Ok(Session {
        provider: Provider::Claude,
        id: id.into(),
        title,
        cwd,
        updated,
        preview,
    })
}

pub(crate) fn list() -> Result<Vec<Session>> {
    let live = active_rows(false).unwrap_or_default();
    let mut sessions = Vec::new();
    let mut saved = HashSet::new();
    if let Some(projects) = Projects::open(&profile()?)? {
        let mut candidates = projects.candidates(None)?;
        candidates.sort_by_key(|file| std::cmp::Reverse(file.updated));
        let mut counts = HashMap::<String, usize>::new();
        for file in &candidates {
            *counts.entry(file.id.clone()).or_default() += 1;
        }
        for file in candidates {
            saved.insert(file.id.clone());
            if sessions.len() < SESSION_LIST_LIMIT
                && counts[&file.id] == 1
                && let Ok(parsed) = projects.read(&file)
                && let Ok(row) = unique_row(&live, &file.id)
                && let Ok(session) = session(&file.id, file.updated, parsed, row)
            {
                sessions.push(session);
            }
        }
    }
    for row in &live {
        if let Some(id) = field(row, "sessionId").and_then(|id| native_id(id).ok())
            && !saved.contains(id)
            && unique_row(&live, id).is_ok()
            && let Ok(session) = session(id, 0, Parsed::default(), Some(row))
        {
            sessions.push(session);
        }
    }
    sessions.sort_by_key(|session| std::cmp::Reverse(session.updated));
    Ok(sessions)
}

#[derive(Clone, Copy)]
enum Search<'a> {
    TitleOrPreview(&'a str),
    Directory(&'a Path),
}

fn native_title(row: &Value) -> Option<&str> {
    field(row, "name").filter(|title| visible_text(title))
}

fn matches_choice(text: &str, query: &str, limit: usize) -> bool {
    if text.trim() == query {
        return true;
    }
    let summary = snippet(text, limit);
    summary.trim() == query || choice_label(&summary).trim() == query
}

fn same_directory(cwd: Option<&Path>, expected: &Path) -> bool {
    cwd.and_then(|path| path.canonicalize().ok()).as_deref() == Some(expected)
}

fn search_in(profile: &Path, live: &[Value], query: Search<'_>) -> Result<Vec<Session>> {
    let mut sessions = Vec::new();
    let mut saved = HashMap::<String, usize>::new();
    if let Some(projects) = Projects::open(profile)? {
        let candidates = projects.candidates(None)?;
        for file in &candidates {
            *saved.entry(file.id.clone()).or_default() += 1;
        }
        for file in candidates {
            let row = unique_row(live, &file.id)?;
            let mut parsed = projects.read(&file)?;
            match query {
                Search::TitleOrPreview(name) => {
                    let from_live = row.and_then(native_title);
                    if from_live.is_none() && !parsed.title_complete {
                        parsed.title = projects.title(&file)?;
                    }
                    let title = from_live.or(parsed.title.as_deref()).unwrap_or(&file.id);
                    if !matches_choice(title, name, TITLE_BYTES)
                        && !last_user(&parsed.history)
                            .is_some_and(|text| matches_choice(text, name, PREVIEW_BYTES))
                    {
                        continue;
                    }
                }
                Search::Directory(cwd) => {
                    let live_cwd = row.and_then(|row| absolute_path(row, "cwd"));
                    if !same_directory(live_cwd.as_deref().or(parsed.cwd.as_deref()), cwd) {
                        continue;
                    }
                }
            }
            ensure!(
                saved[&file.id] == 1,
                "More than one local Claude transcript matches {}",
                file.id
            );
            sessions.push(session(&file.id, file.updated, parsed, row)?);
        }
    }
    for row in live.iter().filter(|row| match query {
        Search::TitleOrPreview(name) => {
            native_title(row).is_some_and(|title| matches_choice(title, name, TITLE_BYTES))
        }
        Search::Directory(cwd) => same_directory(absolute_path(row, "cwd").as_deref(), cwd),
    }) {
        if let Some(id) = field(row, "sessionId").and_then(|id| native_id(id).ok())
            && !saved.contains_key(id)
        {
            let row = unique_row(live, id)?;
            sessions.push(session(id, 0, Parsed::default(), row)?);
        }
    }
    sessions.sort_by_key(|session| std::cmp::Reverse(session.updated));
    Ok(sessions)
}

pub(crate) fn named(title: &str) -> Result<Vec<Session>> {
    let live = active_rows(false).unwrap_or_default();
    search_in(&profile()?, &live, Search::TitleOrPreview(title))
}

pub(crate) fn in_directory(cwd: &Path) -> Result<Vec<Session>> {
    let cwd = cwd.canonicalize()?;
    let live = active_rows(false)?;
    search_in(&profile()?, &live, Search::Directory(&cwd))
}

fn saved_transcript(id: &str) -> Result<Option<(Parsed, i64)>> {
    let Some(projects) = Projects::open(&profile()?)? else {
        return Ok(None);
    };
    let candidates = projects.candidates(Some(id))?;
    match candidates.as_slice() {
        [] => Ok(None),
        [file] => Ok(Some((projects.read(file)?, file.updated))),
        _ => bail!("More than one local Claude transcript matches {id}"),
    }
}

pub(crate) fn lookup(id: &str) -> Result<Session> {
    let id = native_id(id)?;
    let live = active_rows(false).unwrap_or_default();
    let row = unique_row(&live, id)?;
    let saved = saved_transcript(id)?;
    ensure!(
        row.is_some() || saved.is_some(),
        "No Claude conversation found for {id} in this profile"
    );
    let (parsed, updated) = saved.unwrap_or_default();
    session(id, updated, parsed, row)
}

pub(crate) fn history(id: &str) -> Result<History> {
    let id = native_id(id)?;
    if let Some((parsed, _)) = saved_transcript(id)? {
        return Ok(parsed.history);
    }
    let live = active_rows(false)?;
    ensure!(
        unique_row(&live, id)?.is_some(),
        "No Claude conversation found for {id} in this profile"
    );
    Ok(History::default())
}

fn start_claim(rows: &[Value], name: &str, cwd: &Path) -> Result<Option<String>> {
    let mut matches = rows.iter().filter(|row| field(row, "name") == Some(name));
    let Some(row) = matches.next() else {
        return Ok(None);
    };
    ensure!(
        matches.next().is_none(),
        "Multiple Claude sessions claim the same handoff"
    );
    ensure!(
        row["kind"] == "background",
        "A different Claude session already claims the handoff name"
    );
    ensure!(
        absolute_path(row, "cwd")
            .and_then(|path| path.canonicalize().ok())
            .as_deref()
            == Some(cwd),
        "The background Claude session uses a different working directory"
    );
    let id =
        field(row, "sessionId").context("Claude did not report the background session UUID")?;
    Ok(Some(native_id(id)?.to_owned()))
}

fn launch_background(cwd: &Path, name: &str) -> Result<()> {
    let mut stderr = tempfile::tempfile()?;
    let mut cmd = Command::new("claude");
    clean_command(&mut cmd);
    for key in [
        "CLAUDE_CODE_MESSAGING_TOKEN",
        "CLAUDE_CODE_ENTRYPOINT",
        "CLAUDE_CODE_LAUNCHED_BY_SESSION_IDS",
        "CLAUDE_CODE_CHILD_NOTES_DIR",
        "CLAUDE_CODE_COORDINATOR_MODE",
        "CLAUDE_BG_AUTH_SNAPSHOT_PATH",
        "CLAUDE_BG_SOCKET_TOKENS_PATH",
    ] {
        cmd.env_remove(key);
    }
    if let Some(profile) = configured_profile() {
        cmd.env("CLAUDE_CONFIG_DIR", std::path::absolute(profile)?);
    }
    let mut child = cmd
        .args(["--bg", "--name", name])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr.try_clone()?)
        .process_group(0)
        .spawn()
        .context("Start background Claude")?;
    let Some(status) = child.wait_timeout(Duration::from_secs(15))? else {
        let _ = child.kill();
        let _ = child.wait();
        bail!("Claude did not confirm background startup");
    };
    if !status.success() {
        stderr.rewind()?;
        let mut detail = String::new();
        stderr.take(4096).read_to_string(&mut detail).ok();
        bail!("Claude background startup failed: {}", detail.trim());
    }
    Ok(())
}

pub(crate) fn start(cwd: &Path, request_id: &str) -> Result<String> {
    let name = format!("dm-{}", native_id(request_id)?);
    let cwd = cwd
        .canonicalize()
        .context("Resolve the receiving working directory")?;
    if let Some(id) = start_claim(&active_rows(true)?, &name, &cwd)? {
        return Ok(id);
    }
    let launch = launch_background(&cwd, &name);
    let cutoff = Instant::now() + REGISTRY_WAIT;
    loop {
        if let Some(id) = start_claim(&active_rows(true)?, &name, &cwd)? {
            return Ok(id);
        }
        if launch.is_err() || Instant::now() >= cutoff {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    launch?;
    bail!("Claude did not identify the new background session {name}")
}

fn background_address(row: &Value) -> Option<&str> {
    let address = field(row, "id")?;
    (row["kind"] == "background"
        && (8..=36).contains(&address.len())
        && address
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-'))
    .then_some(address)
}

fn open_command_in(id: &str, rows: &[Value], closed: impl FnOnce() -> bool) -> Option<String> {
    if let Some(row) = unique_row(rows, id).ok()? {
        let address = background_address(row)?;
        return (rows
            .iter()
            .filter(|row| background_address(row) == Some(address))
            .count()
            == 1)
            .then(|| format!("claude attach {address}"));
    }
    closed().then(|| format!("claude --resume {id}"))
}

pub(crate) fn open_command(id: &str) -> Option<String> {
    let id = native_id(id).ok()?;
    let rows = active_rows(false).ok()?;
    open_command_in(id, &rows, || {
        saved_transcript(id)
            .ok()
            .flatten()
            .is_some_and(|(parsed, _)| parsed.cwd.is_some() && !parsed.history.entries.is_empty())
    })
}

fn receive_route(id: &str) -> Result<Route> {
    let profile = profile()?;
    let alias = format!("claude/{id}");
    let cutoff = Instant::now() + REGISTRY_WAIT;
    loop {
        let rows = active_rows(false)?;
        let row = unique_row(&rows, id)?.context("The linked Claude session is offline")?;
        if let Some(route) = published_route(&profile, row, &alias) {
            return Ok(route);
        }
        if background_address(row).is_none() || Instant::now() >= cutoff {
            bail!("The linked Claude session has no verified receiving socket")
        }
        thread::sleep(Duration::from_millis(100));
    }
}

pub(crate) fn deliver(id: &str, prompt: &str, request_id: &str) -> Result<()> {
    let prepare = || -> Result<_> {
        let id = native_id(id)?;
        let request_id = native_id(request_id)?;
        ensure!(
            prompt.starts_with(&format!("[dm handoff {request_id}]")) && prompt.len() <= 4096,
            "Expected a short Claude handoff ticket hint"
        );
        let mut packet = serde_json::to_vec(&json!({
            "type":"user", "session_id":id, "uuid":request_id,
            "message":{"role":"user", "content":prompt}
        }))?;
        packet.push(b'\n');
        Ok((connect(&receive_route(id)?)?, packet))
    };
    let (mut stream, packet) =
        prepare().map_err(|error| Fault::new("not_sent", format!("{error:#}")))?;
    stream.write_all(&packet).map_err(WakeError::unknown)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Cursor, os::unix::fs::symlink};

    const SESSION: &str = "8fadd648-73ac-49ef-84bb-a9606ff0d9a8";

    fn node(index: u128) -> String {
        Uuid::from_u128(index).to_string()
    }

    fn turn(index: u128, parent: Option<u128>, role: &str, content: Value) -> Value {
        json!({"type":role,"uuid":node(index),"parentUuid":parent.map(node),"sessionId":SESSION,
            "cwd":"/example/worktree","isSidechain":false,"message":{"role":role,"content":content}})
    }

    fn rows(values: &[Value]) -> String {
        values.iter().map(|value| format!("{value}\n")).collect()
    }

    fn read(values: &[Value]) -> Parsed {
        read_history(Cursor::new(rows(values)), SESSION, false).unwrap()
    }

    #[test]
    fn a_first_turn_with_progress_and_a_tool_call_has_no_completed_reply() {
        let user = turn(
            1,
            None,
            "user",
            json!([{"type":"text","text":"Continue the work."},{"type":"text","text":"Use dm."}]),
        );
        let mut assistant = turn(
            2,
            Some(1),
            "assistant",
            json!([{"type":"text","text":"Reading the handoff."},{"type":"tool_use","name":"Bash"}]),
        );
        assistant["message"]["stop_reason"] = json!("tool_use");
        let current = read(&[user.clone(), assistant.clone()]).history;
        assert_eq!(current.user_requests, 1);
        assert!(!current.has_answered);
        assistant["message"]["stop_reason"] = json!("end_turn");
        assert!(read(&[user, assistant]).history.has_answered);
    }

    #[test]
    fn the_selected_leaf_excludes_other_branches_and_private_scaffolding() {
        let records = [
            turn(1, None, "user", json!("Original request")),
            turn(2, Some(1), "assistant", json!("Abandoned earlier branch")),
            turn(3, Some(1), "user", json!("Keep the corrected requirement")),
            turn(4, Some(3), "user", json!("[dm handoff test] resuming")),
            turn(
                5,
                Some(4),
                "user",
                json!([
                    {"type":"tool_result","content":"A private restored body"},
                    {"type":"text","text":"<system-reminder>Hidden instructions</system-reminder>"}
                ]),
            ),
            turn(
                6,
                Some(5),
                "assistant",
                json!([
                    {"type":"thinking","thinking":"Private reasoning"},
                    {"type":"tool_use","input":{"secret":123}},
                    {"type":"text","text":"Verified the corrected requirement"},
                    {"type":"text","text":"{\"payload\":\"private\",\"source\":\"dm-handoff-context\"}"},
                    {"type":"text","text":"Ready to proceed"}
                ]),
            ),
            turn(
                7,
                Some(2),
                "assistant",
                json!("Late abandoned branch entry"),
            ),
            json!({"type":"last-prompt","sessionId":SESSION,"leafUuid":node(6)}),
            json!({"type":"assistant","sessionId":SESSION,"uuid":node(8),"isSidechain":true,
                "parentUuid":node(6),"message":{"role":"assistant","content":"Subagent text"}}),
            json!({"type":"user","sessionId":node(97),"uuid":node(9),
                "parentUuid":node(6),"message":{"role":"user","content":"Another session"}}),
        ];
        let parsed = read(&records);
        let answers: Vec<_> = parsed
            .history
            .entries
            .iter()
            .map(|entry| entry.text.as_str())
            .collect();
        assert_eq!(
            answers,
            [
                "Original request",
                "Keep the corrected requirement",
                "Verified the corrected requirement",
                "Ready to proceed"
            ]
        );
        assert_eq!(parsed.history.entries[2].key, format!("{}:2", node(6)));
        assert_eq!(parsed.history.entries[3].key, format!("{}:4", node(6)));
        assert!(!parsed.history.truncated);
    }

    #[test]
    fn compacted_history_recovers_retained_user_turns_without_transferring_the_summary() {
        let mut summary = turn(3, Some(2), "user", json!("Private compacted summary"));
        summary["isCompactSummary"] = json!(true);
        let records = [
            turn(1, None, "user", json!("Before compaction")),
            json!({"type":"system","subtype":"compact_boundary","sessionId":SESSION,
                "uuid":node(2),"parentUuid":null,"logicalParentUuid":node(1)}),
            summary,
            turn(4, Some(3), "user", json!("After compaction")),
            turn(5, Some(4), "assistant", json!("Visible response")),
        ];
        let parsed = read(&records);
        assert_eq!(
            parsed
                .history
                .entries
                .iter()
                .map(|entry| entry.text.as_str())
                .collect::<Vec<_>>(),
            ["Before compaction", "After compaction", "Visible response"]
        );
        assert!(parsed.history.truncated);
    }

    #[test]
    fn recent_history_caps_text_and_skips_unavailable_ancestors() {
        let parse = read(&[turn(1, Some(99), "user", json!("오".repeat(ENTRY_BYTES)))]);
        let entries = parse.history.entries;
        assert_eq!(entries.len(), 1);
        assert!(entries[0].text.len() <= ENTRY_BYTES);
        assert!(!entries[0].text.is_empty());
        assert!(parse.history.truncated);
    }

    #[test]
    fn candidates_are_exact_owned_files_beneath_one_projects_directory() -> Result<()> {
        let profile = tempfile::tempdir()?;
        let root = profile.path().join("projects");
        let first = root.join("worktree");
        let second = root.join("copied");
        let name = format!("{SESSION}.jsonl");
        fs::create_dir_all(&first)?;
        fs::create_dir_all(&second)?;
        let contents = rows(&[turn(1, None, "user", json!("Local transcript"))]);
        fs::write(first.join(&name), contents.as_bytes())?;
        symlink(first.join(&name), second.join(&name))?;
        symlink(&first, root.join("linked-project"))?;
        let projects = Projects::open(profile.path())?.unwrap();
        let matches = projects.candidates(Some(SESSION))?;
        assert_eq!(matches.len(), 1);
        assert_eq!(
            projects.read(&matches[0])?.history.entries[0].text,
            "Local transcript"
        );
        fs::remove_file(second.join(&name))?;
        fs::write(second.join(&name), contents)?;
        assert_eq!(projects.candidates(Some(SESSION))?.len(), 2);
        assert!(native_id("../../transcript").is_err());
        Ok(())
    }

    #[test]
    fn background_claim_matches_native_name_session_and_exact_cwd() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cwd = root.path().canonicalize()?;
        let name = format!("dm-{}", node(37));
        let row =
            json!({"kind":"background","name":name,"sessionId":SESSION,"cwd":cwd,"id":"8fadd648"});
        assert_eq!(
            start_claim(std::slice::from_ref(&row), &name, &cwd)?.as_deref(),
            Some(SESSION)
        );
        assert!(start_claim(std::slice::from_ref(&row), &name, &cwd.join("another")).is_err());
        assert!(start_claim(&[row.clone(), row.clone()], &name, &cwd).is_err());
        assert_eq!(background_address(&row), Some("8fadd648"));
        Ok(())
    }

    #[test]
    fn exact_titles_find_old_sessions_and_keep_equal_titles_ambiguous() -> Result<()> {
        let profile = tempfile::tempdir()?;
        let project = profile.path().join("projects/worktree");
        fs::create_dir_all(&project)?;
        let cwd = profile.path().canonicalize()?;
        let title = "에이전트 전환 검증";
        let request = format!(
            "Keep the exact last request\n{}",
            "검증해 주세요. ".repeat(40)
        );
        let oldest = node(100);
        let latest_match = node(101);
        for (index, id) in [&oldest, &latest_match].into_iter().enumerate() {
            let mut record = turn(1, None, "user", json!(request));
            record["sessionId"] = json!(id);
            record["cwd"] = json!(cwd);
            let mut file = File::create(project.join(format!("{id}.jsonl")))?;
            writeln!(
                file,
                "{}",
                json!({"sessionId":id,"type":"custom-title","customTitle":title})
            )?;
            if index == 0 {
                writeln!(
                    file,
                    "{}",
                    json!({"type":"tool-result","payload":"x".repeat(TRANSCRIPT_BYTES as usize)})
                )?;
            }
            writeln!(file, "{record}")?;
            file.set_times(
                std::fs::FileTimes::new()
                    .set_modified(UNIX_EPOCH + Duration::from_secs(10 + index as u64)),
            )?;
        }
        for index in 0..SESSION_LIST_LIMIT {
            let id = node(10_000 + index as u128);
            fs::write(
                project.join(format!("{id}.jsonl")),
                rows(&[
                    json!({"sessionId":id,"type":"custom-title","customTitle":format!("Other task {index}")}),
                ]),
            )?;
        }
        let exact = search_in(profile.path(), &[], Search::TitleOrPreview(title))?;
        assert_eq!(
            exact
                .iter()
                .map(|session| session.id.as_str())
                .collect::<Vec<_>>(),
            [latest_match.as_str(), oldest.as_str()]
        );
        assert!(
            search_in(profile.path(), &[], Search::TitleOrPreview("에이전트 전환"))?.is_empty()
        );
        let preview = &exact[0].preview;
        for choice in [request.trim(), preview.trim(), choice_label(preview).trim()] {
            let matches = search_in(profile.path(), &[], Search::TitleOrPreview(choice))?;
            assert_eq!(matches.len(), 2, "Selector {choice:?}");
        }
        let here = search_in(profile.path(), &[], Search::Directory(&cwd))?;
        assert_eq!(
            here.iter()
                .map(|session| session.id.as_str())
                .collect::<Vec<_>>(),
            [latest_match.as_str(), oldest.as_str()]
        );
        Ok(())
    }

    #[test]
    fn a_native_resume_command_requires_a_confirmed_closed_conversation() {
        let foreground = json!({"kind":"interactive","sessionId":SESSION});
        assert!(
            open_command_in(SESSION, &[foreground], || panic!(
                "a live foreground must not be reopened"
            ))
            .is_none()
        );
        let bg = json!({"kind":"background","sessionId":SESSION,"id":"8fadd648"});
        assert_eq!(
            open_command_in(SESSION, std::slice::from_ref(&bg), || false).as_deref(),
            Some("claude attach 8fadd648")
        );
        assert!(open_command_in(SESSION, &[bg.clone(), bg], || true).is_none());
        assert_eq!(
            open_command_in(SESSION, &[], || true).as_deref(),
            Some(format!("claude --resume {SESSION}").as_str())
        );
        assert!(open_command_in(SESSION, &[], || false).is_none());
    }
}
