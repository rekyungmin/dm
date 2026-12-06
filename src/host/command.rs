use std::{
    fmt,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::process::CommandExt,
    process::{Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use wait_timeout::ChildExt;

const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub(super) struct Failure {
    pub started: bool,
    detail: anyhow::Error,
}

impl Failure {
    fn before(detail: impl Into<anyhow::Error>) -> Self {
        Self {
            started: false,
            detail: detail.into(),
        }
    }

    pub(super) fn missing(&self) -> bool {
        !self.started
            && self
                .detail
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::NotFound)
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#}", self.detail)
    }
}

impl std::error::Error for Failure {}

fn output(file: &mut File, limit: usize) -> Result<Vec<u8>> {
    file.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    file.take((limit + 1) as u64).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= limit,
        "host CLI output exceeded {limit} bytes"
    );
    Ok(bytes)
}

pub(super) fn json(program: &str, args: &[&str], input: Option<&[u8]>) -> Result<Value, Failure> {
    capture(program, args, input, None)
}

pub(super) fn diagnostic(program: &str, args: &[&str], code: &str) -> Result<Value, Failure> {
    capture(program, args, None, Some(code))
}

fn capture(
    program: &str,
    args: &[&str],
    input: Option<&[u8]>,
    expected_error: Option<&str>,
) -> Result<Value, Failure> {
    let prepare = || -> io::Result<_> {
        let stdin = if let Some(body) = input {
            let mut file = tempfile::tempfile()?;
            file.write_all(body)?;
            file.rewind()?;
            Stdio::from(file)
        } else {
            Stdio::null()
        };
        let stdout = tempfile::tempfile()?;
        let stderr = tempfile::tempfile()?;
        let mut cmd = Command::new(program);
        cmd.args(args)
            .process_group(0)
            .stdin(stdin)
            .stdout(stdout.try_clone()?)
            .stderr(stderr.try_clone()?);
        Ok((cmd, stdout, stderr))
    };
    let (mut cmd, mut stdout, mut stderr) = prepare().map_err(Failure::before)?;
    let mut child = cmd
        .spawn()
        .with_context(|| format!("start {program}"))
        .map_err(Failure::before)?;
    let mut result = || -> Result<Value> {
        let status = match child.wait_timeout(TIMEOUT) {
            Ok(Some(status)) => status,
            wait => {
                if let Some(pid) = rustix::process::Pid::from_raw(child.id() as _) {
                    let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
                }
                let _ = child.kill();
                let _ = child.wait();
                wait?;
                bail!("{program} timed out")
            }
        };
        let value = serde_json::from_slice::<Value>(&output(&mut stdout, 32 * 1024 * 1024)?);
        let rejected = value.as_ref().ok().and_then(|v| v.get("ok")) == Some(&Value::Bool(false));
        if rejected
            && let Some(code) = expected_error
            && value
                .as_ref()
                .ok()
                .and_then(|v| v.get("error"))
                .and_then(|e| e.get("code"))
                .and_then(Value::as_str)
                == Some(code)
        {
            return Ok(value?);
        }
        if !status.success() || rejected {
            let detail = value
                .as_ref()
                .ok()
                .and_then(|v| v.get("error"))
                .map(Value::to_string)
                .or_else(|| {
                    output(&mut stderr, 32 * 1024)
                        .ok()
                        .map(|b| String::from_utf8_lossy(&b).into_owned())
                })
                .unwrap_or_default();
            bail!(
                "{program} rejected the request ({status}): {}",
                detail.trim().chars().take(400).collect::<String>()
            )
        }
        value.with_context(|| format!("{program} returned invalid JSON"))
    };
    result().map_err(|detail| Failure {
        started: true,
        detail,
    })
}
