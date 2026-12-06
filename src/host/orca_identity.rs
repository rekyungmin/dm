use std::{fs, io::Read, os::unix::fs::MetadataExt, path::Path};

use serde_json::Value;

use super::{command, field, identity, setting};

pub(super) fn runtime_id(response: &Value) -> Option<&str> {
    response
        .get("_meta")
        .and_then(|v| field(v, "runtimeId"))
        .filter(|id| identity(id))
}

fn installation_matches(profile: &Path, source: &str) -> bool {
    let read = || -> Option<Value> {
        if !profile.is_absolute() {
            return None;
        }
        let owner = rustix::process::getuid().as_raw();
        let directory = fs::metadata(profile).ok()?;
        if !directory.is_dir() || directory.uid() != owner || directory.mode() & 0o022 != 0 {
            return None;
        }
        let path = profile.join("host-installation.json");
        let info = fs::symlink_metadata(&path).ok()?;
        if !info.is_file() || info.uid() != owner || info.mode() & 0o022 != 0 || info.len() > 4096 {
            return None;
        }
        let file = fs::File::open(path).ok()?;
        let opened = file.metadata().ok()?;
        if info.dev() != opened.dev() || info.ino() != opened.ino() {
            return None;
        }
        serde_json::from_reader(file.take(4097)).ok()
    };
    read().as_ref().and_then(|v| field(v, "installationId")) == Some(source)
}

fn unique_provider_link(reply: &Value, runtime: &str, thread: &str, orca_id: &str) -> bool {
    let expected = format!(
        "{thread} is the agent's own conversation id, not its Orca session ID. Address it as orca_session_id:{orca_id}."
    );
    runtime_id(reply) == Some(runtime)
        && reply.get("ok") == Some(&Value::Bool(false))
        && reply.get("error").is_some_and(|error| {
            field(error, "code") == Some("agent_provider_id")
                && field(error, "message") == Some(expected.as_str())
        })
}

pub(super) fn confirms(program: &str, runtime: &str, thread: &str, orca_id: &str) -> bool {
    let Some(source) = setting("ORCA_RUNTIME_SOURCE_ID").filter(|v| identity(v)) else {
        return false;
    };
    let Some(profile) = setting("ORCA_RUNTIME_SOURCE_PROFILE_PATH") else {
        return false;
    };
    if setting("ORCA_RUNTIME_SOURCE_INCARNATION").as_deref() != Some(runtime)
        || !installation_matches(Path::new(&profile), &source)
    {
        return false;
    }
    let args = ["agent", "show", thread, "--environment", "local", "--json"];
    command::diagnostic(program, &args, "agent_provider_id")
        .is_ok_and(|reply| unique_provider_link(&reply, runtime, thread, orca_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn provider_link_requires_the_actual_thread_one_destination_and_the_same_runtime() {
        let reply = |destination: &str| {
            json!({"ok":false,"_meta":{"runtimeId":"current"},
            "error":{"code":"agent_provider_id","message":format!("parent is the agent's own conversation id, not its Orca session ID. Address it as {destination}.")}})
        };
        let exact = reply("orca_session_id:pane");
        assert!(unique_provider_link(&exact, "current", "parent", "pane"));
        assert!(!unique_provider_link(&exact, "current", "nested", "pane"));
        assert!(!unique_provider_link(&exact, "stale", "parent", "pane"));
        assert!(!unique_provider_link(
            &exact, "current", "parent", "another"
        ));
        assert!(!unique_provider_link(
            &reply("orca_session_id:pane or orca_session_id:other"),
            "current",
            "parent",
            "pane"
        ));
    }

    #[test]
    fn source_stamp_requires_its_owner_controlled_installation_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host-installation.json");
        fs::write(&path, br#"{"installationId":"expected"}"#).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(installation_matches(dir.path(), "expected"));
        assert!(!installation_matches(dir.path(), "foreign"));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
        assert!(!installation_matches(dir.path(), "expected"));
    }
}
