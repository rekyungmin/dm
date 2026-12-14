use crate::{
    directory::Directory,
    host,
    model::{Fault, id},
    store::{
        self, Store,
        sessions::{self, Registration},
    },
};
use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Seek, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

fn read_owner(file: &mut File) -> Result<Option<(u32, String)>> {
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes).ok())
}

fn process_birth(pid: u32) -> Result<Option<String>> {
    #[cfg(target_os = "linux")]
    {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => {
                let fields = stat
                    .rsplit_once(')')
                    .context("Invalid process stat")?
                    .1
                    .split_whitespace()
                    .collect::<Vec<_>>();
                let birth = fields.get(19).context("Missing process start time")?;
                let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
                Ok((fields.first() != Some(&"Z")).then(|| format!("{}:{birth}", boot.trim())))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let output = Command::new("/bin/ps")
            .args(["-p", &pid.to_string(), "-o", "lstart=", "-o", "stat="])
            .env("LC_ALL", "C")
            .env("TZ", "UTC")
            .output()?;
        if output.status.code() == Some(1) && output.stderr.is_empty() {
            return Ok(None);
        }
        if !output.status.success() {
            anyhow::bail!(
                "Could not inspect process {pid}: {}",
                String::from_utf8_lossy(&output.stderr)
            )
        }
        let text = String::from_utf8(output.stdout)?;
        let (birth, state) = text
            .trim()
            .rsplit_once(char::is_whitespace)
            .context("Incomplete process information")?;
        Ok((!state.starts_with('Z')).then(|| birth.trim().to_owned()))
    }
}

pub fn run(
    mut store: Store,
    dir: &Directory,
    name: Option<&str>,
    resume: Option<&str>,
    program: &[OsString],
) -> Result<()> {
    let command = program.first().context("A program is required after --")?;
    let owner = if let Some(id) = resume {
        dir.exact(&store, id)?
            .ok_or_else(|| Fault::new("unknown_session", format!("Unknown mailbox {id}")))?
            .id
    } else {
        id()
    };
    let path = store
        .path
        .with_file_name(format!(".run-{:x}.lock", Sha256::digest(owner.as_bytes())));
    let mut lock = store::private_file(&path)?;
    if let Err(err) = lock.try_lock() {
        return Err(Fault::new(
            "session_in_use",
            format!("This mailbox already has a running owner ({err})"),
        )
        .into());
    }
    let previous = read_owner(&mut lock)?;
    if let Some((pid, birth)) = previous
        && process_birth(pid)?.as_ref() == Some(&birth)
    {
        return Err(Fault::new(
            "session_in_use",
            format!("Process {pid} still owns this mailbox"),
        )
        .into());
    }
    if resume.is_some()
        && sessions::routes(&store.db, Some(&owner))?
            .iter()
            .any(|r| host::presence(r) == Some(true))
    {
        return Err(Fault::new(
            "session_in_use",
            "A registered host is still using this mailbox",
        )
        .into());
    }
    let resume_key = resume.map(|_| format!("resume/{}", id()));
    if let Some(key) = &resume_key {
        let tx = store
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM dm_bindings WHERE mailbox_id=? AND binding LIKE 'resume/%'",
            [&owner],
        )?;
        tx.execute(
            "INSERT INTO dm_bindings(binding,mailbox_id) VALUES(?,?)",
            [key, &owner],
        )?;
        tx.commit()?;
    } else {
        let label = Path::new(command)
            .file_name()
            .and_then(|p| p.to_str())
            .unwrap_or("program");
        store.register(Registration {
            owner: Some(&owner),
            name: Some(name.unwrap_or(label)),
            provider: "generic",
            cwd: &dir.cwd,
            project: &dir.project,
            hosts: &[],
            hook: false,
        })?;
    }
    drop(store);
    let pid = std::process::id();
    let birth =
        process_birth(pid)?.context("Could not identify the process owning this mailbox")?;
    lock.rewind()?;
    lock.set_len(0)?;
    serde_json::to_writer(&mut lock, &(pid, birth))?;
    lock.flush()?;
    let mut child = Command::new(command);
    child
        .args(&program[1..])
        .env("DM_SESSION_ID", &owner)
        .env("DM_RUN_SESSION_ID", &owner);
    if let Some(key) = resume_key {
        child.env("DM_RESUME_KEY", key);
    } else {
        child.env_remove("DM_RESUME_KEY");
    }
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
    ] {
        child.env_remove(key);
    }
    Err(child.exec()).with_context(|| format!("Could not launch {}", command.to_string_lossy()))
}
