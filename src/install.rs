use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::env;
use std::fs::{self, OpenOptions, Permissions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use tempfile::{Builder, NamedTempFile};

#[derive(Args)]
pub struct Options {
    /// Directory for dm and its session-mail alias [default: ~/.local/bin]
    #[arg(long, value_name = "DIR")]
    bin_dir: Option<PathBuf>,
    /// Link this skill directory into Codex and Claude Code
    #[arg(long, value_name = "DIR", conflicts_with = "cli_only")]
    skill_dir: Option<PathBuf>,
    /// Skip skill links when a plugin or another tool already manages them
    #[arg(long)]
    cli_only: bool,
    /// Skip Claude Code and Codex SessionStart hooks
    #[arg(long)]
    no_hook: bool,
}

fn env_path(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

fn same_path(first: &Path, second: &Path) -> bool {
    first == second
        || fs::canonicalize(first)
            .is_ok_and(|resolved| fs::canonicalize(second).is_ok_and(|other| resolved == other))
}

struct Link {
    path: PathBuf,
    target: PathBuf,
    accepted: Vec<PathBuf>,
}

impl Link {
    fn resolved(&self, target: &Path) -> PathBuf {
        self.path.parent().unwrap().join(target)
    }

    fn previous(&self) -> Result<Option<PathBuf>> {
        match fs::read_link(&self.path) {
            Ok(target) => {
                let old = self.resolved(&target);
                ensure!(
                    same_path(&old, &self.resolved(&self.target))
                        || self
                            .accepted
                            .iter()
                            .any(|p| same_path(&old, &self.resolved(p))),
                    "{} already points to {}",
                    self.path.display(),
                    target.display()
                );
                Ok(Some(target))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(_) => bail!(
                "{} already exists and is not a managed link",
                self.path.display()
            ),
        }
    }

    fn install(&self) -> Result<()> {
        let previous = self.previous()?;
        if previous.as_ref() == Some(&self.target) {
            return Ok(());
        }
        let dir = self.path.parent().unwrap();
        fs::create_dir_all(dir)?;
        if previous.is_some() {
            let staging = Builder::new().prefix(".dm-install-").tempdir_in(dir)?;
            let staged = staging.path().join("link");
            symlink(&self.target, &staged)?;
            fs::rename(&staged, &self.path)?;
        } else {
            symlink(&self.target, &self.path)?;
        }
        Ok(())
    }
}

pub(crate) fn shell_word(raw: &str) -> String {
    if raw
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&c))
    {
        raw.to_owned()
    } else {
        format!("'{}'", raw.replace('\'', "'\"'\"'"))
    }
}

pub fn binary_command() -> String {
    let Ok(exe) = env::current_exe() else {
        return "dm".into();
    };
    let home = env_path("HOME");
    let bin = home.as_ref().map(|p| p.join(".local/bin/dm"));
    let current = env_path("XDG_DATA_HOME")
        .or_else(|| home.map(|p| p.join(".local/share")))
        .map(|p| p.join("dm/current"));
    let path = [bin, current]
        .into_iter()
        .flatten()
        .find(|p| same_path(p, &exe))
        .unwrap_or(exe);
    shell_word(path.to_str().unwrap_or("dm"))
}

fn hook_command(path: &Path, flag: &str) -> Result<String> {
    let binary = shell_word(path.to_str().context("Hook path requires UTF-8")?);
    Ok(format!("{binary} connect {flag}"))
}

fn hook_group(path: &Path, flag: &str) -> Result<Value> {
    Ok(json!({"hooks": [{"type":"command", "command":hook_command(path,flag)?}]}))
}

fn owns_hook(group: &Value, bin: &Path, current: &Path, flag: &str) -> bool {
    let suffix = format!(" connect {flag}");
    let Some(argument) = group["hooks"][0]["command"]
        .as_str()
        .and_then(|cmd| cmd.strip_suffix(&suffix))
    else {
        return false;
    };
    let path = PathBuf::from(
        match argument
            .strip_prefix('\'')
            .and_then(|s| s.strip_suffix('\''))
        {
            Some(quoted) => quoted.replace("'\"'\"'", "'"),
            None => argument.to_owned(),
        },
    );
    let Some("dm" | "session-mail") = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    path.is_absolute()
        && hook_group(&path, flag).is_ok_and(|generated| generated == *group)
        && (path.parent() == Some(bin) || same_path(&path, current))
}

struct Hook {
    path: PathBuf,
    original: Option<Vec<u8>>,
    replacement: Vec<u8>,
}

impl Hook {
    fn prepare(settings: &Path, bin: &Path, current: &Path, flag: &str) -> Result<Option<Self>> {
        let path = if settings.is_symlink() {
            fs::canonicalize(settings).with_context(|| format!("resolve {}", settings.display()))?
        } else {
            settings.to_owned()
        };
        let original = read_optional(&path)?;
        let mut doc: Value = match original.as_deref() {
            None | Some([]) => json!({}),
            Some(bytes) => serde_json::from_slice(bytes)
                .with_context(|| format!("parse hook configuration {}", path.display()))?,
        };
        let hooks = doc
            .as_object_mut()
            .context("Hook configuration must be an object")?
            .entry("hooks")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .context("hooks must be an object")?
            .entry("SessionStart")
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .context("SessionStart hooks must be an array")?;
        let wanted = hook_group(&bin.join("dm"), flag)?;
        let mut updated = Vec::new();
        let mut added = false;
        for h in hooks.iter() {
            if owns_hook(h, bin, current, flag) {
                if !added {
                    updated.push(wanted.clone());
                    added = true;
                }
            } else {
                updated.push(h.clone());
            }
        }
        if !added {
            updated.push(wanted);
        }
        if *hooks == updated {
            return Ok(None);
        }
        *hooks = updated;
        let mut replacement = serde_json::to_vec_pretty(&doc)?;
        replacement.push(b'\n');
        Ok(Some(Self {
            path,
            original,
            replacement,
        }))
    }

    fn install(&self) -> Result<()> {
        let dir = self.path.parent().unwrap();
        fs::create_dir_all(dir)?;
        let mut staged = NamedTempFile::new_in(dir)?;
        if let Some(mode) = fs::metadata(&self.path).ok().map(|info| info.permissions()) {
            staged.as_file().set_permissions(mode)?;
        }
        staged.write_all(&self.replacement)?;
        staged.as_file().sync_all()?;
        ensure!(
            read_optional(&self.path)? == self.original,
            "Hook configuration changed at {}. Rerun the installer",
            self.path.display()
        );
        if self.original.is_none() {
            staged.persist_noclobber(&self.path)?;
        } else {
            staged.persist(&self.path)?;
        }
        Ok(())
    }
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn release_path(target: &Path) -> bool {
    target.parent() == Some(Path::new("releases"))
        && target
            .file_name()
            .and_then(|x| x.to_str())
            .is_some_and(|name| {
                name.len() == 64
                    && name
                        .bytes()
                        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            })
}

fn install_release(path: &Path, bytes: &[u8]) -> Result<()> {
    if path.exists() || path.is_symlink() {
        ensure!(
            fs::symlink_metadata(path)?.file_type().is_file() && fs::read(path)? == bytes,
            "release path already contains different data: {}",
            path.display()
        );
        return Ok(());
    }
    let dir = path.parent().unwrap();
    fs::create_dir_all(dir)?;
    let mut staged = NamedTempFile::new_in(dir)?;
    staged.write_all(bytes)?;
    staged
        .as_file()
        .set_permissions(Permissions::from_mode(0o755))?;
    staged.as_file().sync_all()?;
    staged.persist_noclobber(path)?;
    Ok(())
}

pub fn run(options: Options) -> Result<PathBuf> {
    if let Some(cwd) = env_path("DM_INSTALL_CWD") {
        env::set_current_dir(cwd)?;
    }
    let home = env_path("HOME").context("set HOME")?;
    let data = std::path::absolute(
        env_path("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local/share")),
    )?;
    let config =
        std::path::absolute(env_path("CLAUDE_CONFIG_DIR").unwrap_or_else(|| home.join(".claude")))?;
    let bin = std::path::absolute(options.bin_dir.unwrap_or_else(|| home.join(".local/bin")))?;
    let private = data.join("dm");
    let current = private.join("current");
    let mut links = vec![
        Link {
            path: bin.join("dm"),
            target: current.clone(),
            accepted: vec![],
        },
        Link {
            path: bin.join("session-mail"),
            target: "dm".into(),
            accepted: vec![current.clone()],
        },
    ];
    let explicit_skill = options.skill_dir.is_some();
    if !options.cli_only
        && let Some(skill) = options
            .skill_dir
            .or_else(|| env_path("DM_INSTALL_SKILL_DIR"))
    {
        let skill = fs::canonicalize(&skill)
            .with_context(|| format!("resolve skill {}", skill.display()))?;
        ensure!(
            skill.join("SKILL.md").is_file(),
            "missing SKILL.md in {}",
            skill.display()
        );
        for path in [home.join(".agents/skills/dm"), config.join("skills/dm")] {
            if !explicit_skill && path.join("SKILL.md").is_file() {
                continue;
            }
            links.push(Link {
                path,
                target: skill.clone(),
                accepted: vec![],
            });
        }
    }
    fs::create_dir_all(&private)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(private.join(".install.lock"))?;
    lock.lock()?;
    for link in &links {
        link.previous()?;
    }
    let mut hooks = Vec::new();
    if !options.no_hook {
        let codex =
            std::path::absolute(env_path("CODEX_HOME").unwrap_or_else(|| home.join(".codex")))?;
        for (path, flag) in [
            (config.join("settings.json"), "--hook"),
            (codex.join("hooks.json"), "--codex-hook"),
        ] {
            if let Some(hook) = Hook::prepare(&path, &bin, &current, flag)? {
                hooks.push(hook);
            }
        }
    }
    let binary = env::current_exe()?;
    let bytes = fs::read(&binary).with_context(|| format!("read dm {}", binary.display()))?;
    let version = Path::new("releases").join(digest(&bytes));
    let old = match fs::read_link(&current) {
        Ok(target) => {
            ensure!(
                release_path(&target),
                "unrecognized installation at {}",
                current.display()
            );
            Some(target)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => {
            return Err(e).with_context(|| format!("read managed link {}", current.display()));
        }
    };
    install_release(&private.join(&version), &bytes)?;
    Link {
        path: current,
        target: version.clone(),
        accepted: old.clone().into_iter().collect(),
    }
    .install()?;
    for link in links {
        link.install()?;
    }
    for hook in hooks {
        hook.install()?;
    }
    if let Some(old) = old.filter(|target| *target != version) {
        let path = private.join(&old);
        if let Ok(info) = fs::symlink_metadata(&path)
            && info.is_file()
            && old == Path::new("releases").join(digest(&fs::read(&path)?))
        {
            fs::remove_file(path)?;
        }
    }
    Ok(bin.join("dm"))
}
