pub(crate) mod handoff;

use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Instant,
};

use anyhow::Result;
use serde_json::{Value, json};

use super::{Host, Inventory, Route, WakeError, command, field, identity, setting, unix};

fn host(id: &str, name: &str, cwd: &str) -> Host {
    let alias = format!("claude/{id}");
    Host {
        key: alias.clone(),
        alias,
        provider: "claude".into(),
        name: name.into(),
        cwd: cwd.into(),
        route: None,
    }
}

pub(super) fn current(id: &str, cwd: &str) -> Host {
    let mut host = host(id, id, cwd);
    if let Some(endpoint) = setting("CLAUDE_CODE_MESSAGING_SOCKET") {
        let path = Path::new(endpoint.strip_prefix("uds:").unwrap_or(&endpoint));
        if path.is_absolute()
            && let Ok(route) = unix::route("claude", &host.alias, path)
            && presence(&route) == Some(true)
        {
            host.route = Some(route);
        }
    }
    host
}

fn published_route(config: &Path, row: &Value, alias: &str) -> Option<Route> {
    let pid = u32::try_from(row["pid"].as_u64()?)
        .ok()
        .filter(|p| *p > 0)?;
    let file = File::options()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(config.join("sessions").join(format!("{pid}.json")))
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.uid() != rustix::process::getuid().as_raw() || meta.len() > 64 * 1024
    {
        return None;
    }
    let record: Value = serde_json::from_reader(file.take(64 * 1024 + 1)).ok()?;
    if record["pid"] != row["pid"]
        || record["sessionId"] != row["sessionId"]
        || row
            .get("startedAt")
            .is_some_and(|v| record.get("startedAt") != Some(v))
    {
        return None;
    }
    let endpoint = field(&record, "messagingSocketPath")?;
    let path = Path::new(endpoint.strip_prefix("uds:").unwrap_or(endpoint));
    if !path.is_absolute() {
        return None;
    }
    let route = unix::route("claude", alias, path).ok()?;
    (presence(&route) == Some(true)).then_some(route)
}

pub(super) fn discover(routes: &[Route]) -> Inventory {
    let deadline = Instant::now() + super::DISCOVERY_BUDGET;
    let mut peers = BTreeMap::new();
    let mut warnings = Vec::new();
    let config = setting("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| setting("HOME").map(|home| PathBuf::from(home).join(".claude")));
    let mut sockets = BTreeMap::<String, Vec<Route>>::new();
    match command::json("claude", &["agents", "--json"], None) {
        Ok(value) => {
            if let Some(rows) = value.as_array() {
                for row in rows {
                    if let Some(id) = field(row, "sessionId").filter(|id| identity(id)) {
                        let peer = host(
                            id,
                            field(row, "name").unwrap_or(id),
                            field(row, "cwd").unwrap_or(""),
                        );
                        if Instant::now() < deadline
                            && let Some(route) = config
                                .as_deref()
                                .and_then(|c| published_route(c, row, &peer.alias))
                        {
                            sockets.entry(peer.alias.clone()).or_default().push(route);
                        }
                        peers.insert(peer.alias.clone(), peer);
                    }
                }
            } else {
                warnings.push("Claude returned an invalid agent list".into());
            }
        }
        Err(error) if !error.missing() => warnings.push(format!("Claude discovery: {error}")),
        Err(_) => {}
    }
    for route in routes.iter().filter(|r| r.kind == "claude") {
        if Instant::now() >= deadline {
            warnings
                .push("Claude discovery timed out before checking all registered sockets".into());
            break;
        }
        if route.address.strip_prefix("claude/").is_some_and(identity)
            && presence(route) == Some(true)
        {
            sockets
                .entry(route.address.clone())
                .or_default()
                .push(route.clone());
        }
    }
    for (alias, mut candidates) in sockets {
        let id = &alias["claude/".len()..];
        let peer = peers
            .entry(alias.clone())
            .or_insert_with(|| host(id, id, ""));
        candidates
            .sort_by(|a, b| (&a.endpoint, &a.fingerprint).cmp(&(&b.endpoint, &b.fingerprint)));
        candidates.dedup();
        if candidates.len() == 1 {
            peer.route = candidates.pop();
        } else {
            warnings.push(format!("multiple live Claude sockets claim {}", peer.alias));
        }
    }
    (peers.into_values().collect(), warnings)
}

pub(crate) fn currently_claims(route: &Route) -> bool {
    let mut claims = discover(&[])
        .0
        .into_iter()
        .filter_map(|h| h.route)
        .filter(|r| {
            (r.endpoint.as_str(), r.fingerprint.as_str())
                == (route.endpoint.as_str(), route.fingerprint.as_str())
        });
    claims.next().as_ref() == Some(route) && claims.next().is_none()
}

fn connect(route: &Route) -> io::Result<std::os::unix::net::UnixStream> {
    if !route.address.strip_prefix("claude/").is_some_and(identity) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid Claude route address",
        ));
    }
    unix::connect(route)
}

pub(super) fn presence(route: &Route) -> Option<bool> {
    match connect(route) {
        Ok(_) => Some(true),
        Err(error) if unix::gone(&error) => Some(false),
        Err(_) => None,
    }
}

pub(super) fn notify(route: &Route) -> Result<(), WakeError> {
    let mut stream = connect(route).map_err(WakeError::unavailable)?;
    let hint = super::inbox_hint();
    let packet = json!({"type":"user", "message":{"role":"user","content":hint.to_string()}});
    let mut bytes = packet.to_string().into_bytes();
    bytes.push(b'\n');
    stream.write_all(&bytes).map_err(WakeError::unknown)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::{fs, os::unix::net::UnixListener};

    #[test]
    fn discovery_requires_the_listed_process_and_session_to_publish_the_same_socket() {
        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("sessions");
        fs::create_dir(&registry).unwrap();
        let path = dir.path().join("peer.sock");
        let _listener = UnixListener::bind(&path).unwrap();
        let row = json!({"pid":104,"sessionId":"existing","startedAt":87});
        let file = registry.join("104.json");
        let mut record = row.clone();
        record["messagingSocketPath"] = json!(path);
        fs::write(&file, record.to_string()).unwrap();
        assert_eq!(
            published_route(dir.path(), &row, "claude/existing"),
            unix::route("claude", "claude/existing", &path).ok()
        );
        for (key, wrong) in [
            ("pid", json!(105)),
            ("sessionId", json!("other")),
            ("startedAt", json!(86)),
            ("messagingSocketPath", json!("relative")),
        ] {
            let mut invalid = record.clone();
            invalid[key] = wrong;
            fs::write(&file, invalid.to_string()).unwrap();
            assert!(published_route(dir.path(), &row, "claude/existing").is_none());
        }
        fs::remove_file(&file).unwrap();
        let elsewhere = dir.path().join("elsewhere");
        fs::write(&elsewhere, record.to_string()).unwrap();
        std::os::unix::fs::symlink(elsewhere, &file).unwrap();
        assert!(published_route(dir.path(), &row, "claude/existing").is_none());
    }

    #[test]
    fn disconnected_and_replaced_sockets_do_not_receive() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claude");
        let old = UnixListener::bind(&path).unwrap();
        let route = unix::route("claude", "claude/one", &path).unwrap();
        drop(old);
        assert_eq!(presence(&route), Some(false));
        assert!(matches!(notify(&route), Err(WakeError::Unavailable(_))));
        fs::rename(&path, dir.path().join("old")).unwrap();
        let new = UnixListener::bind(&path).unwrap();
        assert_eq!(presence(&route), Some(false));
        assert!(matches!(notify(&route), Err(WakeError::Unavailable(_))));
        new.set_nonblocking(true).unwrap();
        assert_eq!(new.accept().unwrap_err().kind(), io::ErrorKind::WouldBlock);
    }

    #[test]
    fn socket_receives_only_a_content_free_inbox_hint() {
        use std::io::Read;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claude");
        let listener = UnixListener::bind(&path).unwrap();
        let route = unix::route("claude", "claude/one", &path).unwrap();
        let envelope = json!({"id":"private-id","from":"sender-id","body":"private contents"});
        super::super::notify(&route, &envelope, &[]).unwrap();
        let (stream, _) = listener.accept().unwrap();
        let mut wire = String::new();
        stream.take(4096).read_to_string(&mut wire).unwrap();
        let packet: Value = serde_json::from_str(&wire).unwrap();
        let hint: Value =
            serde_json::from_str(packet["message"]["content"].as_str().unwrap()).unwrap();
        assert_eq!(hint, super::super::inbox_hint());
        assert!(
            hint["read_command"]
                .as_str()
                .unwrap()
                .ends_with(" inbox --wait --timeout 0s --json")
        );
        assert!(!wire.contains("private") && !wire.contains("sender-id"));
    }
}
