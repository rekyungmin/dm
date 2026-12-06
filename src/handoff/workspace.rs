use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Workspace {
    pub cwd: PathBuf,
    pub root: PathBuf,
    git_dir: Option<PathBuf>,
    identity: (u64, u64),
    pub branch: Option<String>,
}

fn git(cwd: &Path, args: &[&str]) -> Option<String> {
    let mut command = Command::new("git");
    command
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    let result = command.arg("-C").arg(cwd).args(args).output().ok()?;
    result
        .status
        .success()
        .then(|| String::from_utf8(result.stdout).ok())
        .flatten()
        .map(|v| v.trim_end_matches('\n').to_owned())
        .filter(|v| !v.is_empty())
}

fn identity(path: &Path) -> Result<(u64, u64)> {
    let meta = fs::metadata(path)?;
    ensure!(meta.is_dir(), "{} is no longer a directory", path.display());
    Ok((meta.dev(), meta.ino()))
}

impl Workspace {
    pub fn capture(cwd: &Path) -> Result<Self> {
        ensure!(
            cwd.is_absolute(),
            "The host did not report an absolute working directory"
        );
        let cwd = cwd.canonicalize().with_context(|| {
            format!(
                "Original working directory {} is unavailable",
                cwd.display()
            )
        })?;
        let git_dir = git(&cwd, &["rev-parse", "--absolute-git-dir"])
            .map(fs::canonicalize)
            .transpose()?;
        let root = if git_dir.is_some() {
            PathBuf::from(
                git(&cwd, &["rev-parse", "--show-toplevel"])
                    .context("Cannot locate the Git checkout")?,
            )
            .canonicalize()?
        } else {
            cwd.clone()
        };
        let id = identity(git_dir.as_deref().unwrap_or(&root))?;
        ensure!(
            cwd.starts_with(&root),
            "Original directory is outside the reported Git worktree"
        );
        let branch = git_dir.as_ref().and_then(|_| {
            git(&cwd, &["symbolic-ref", "--short", "-q", "HEAD"])
                .or_else(|| git(&cwd, &["rev-parse", "--short", "HEAD"]))
        });
        Ok(Self {
            cwd,
            root,
            git_dir,
            identity: id,
            branch,
        })
    }

    pub fn resolve(&self) -> Result<Self> {
        let relative = self.cwd.strip_prefix(&self.root)?;
        if let Ok(actual) = Self::capture(&self.cwd)
            && actual.identity == self.identity
            && actual.git_dir.is_some() == self.git_dir.is_some()
            && actual.cwd.strip_prefix(&actual.root) == Ok(relative)
        {
            self.check_branch(&actual)?;
            return Ok(actual);
        }
        if let Some(private) = &self.git_dir
            && identity(private).ok() == Some(self.identity)
        {
            let out = Command::new("git")
                .arg("--git-dir")
                .arg(private)
                .args(["worktree", "list", "--porcelain", "-z"])
                .output()?;
            if out.status.success() {
                for field in out.stdout.split(|b| *b == 0) {
                    if let Some(path) = field.strip_prefix(b"worktree ") {
                        let root = Path::new(std::ffi::OsStr::from_bytes(path));
                        if let Ok(actual) = Self::capture(&root.join(relative))
                            && actual.git_dir.is_some()
                            && actual.identity == self.identity
                            && actual.cwd.strip_prefix(&actual.root) == Ok(relative)
                        {
                            self.check_branch(&actual)?;
                            return Ok(actual);
                        }
                    }
                }
            }
        }
        bail!(
            "Original worktree {} is missing or was replaced. Restore it before continuing.",
            self.root.display()
        )
    }

    pub fn accepts(&self, cwd: &Path) -> Result<bool> {
        let target = Self::capture(cwd)?;
        Ok(self.same_checkout(&target) && self.cwd == target.cwd && self.branch == target.branch)
    }

    pub fn same_checkout(&self, other: &Self) -> bool {
        self.identity == other.identity && self.git_dir.is_some() == other.git_dir.is_some()
    }

    fn check_branch(&self, current: &Self) -> Result<()> {
        if self.branch != current.branch {
            return Err(crate::model::Fault::new("worktree_changed",format!("The recorded checkout was on {:?} and now reports {:?}. Start a new handoff from the session working on the current branch.",self.branch,current.branch)).into());
        }
        Ok(())
    }
}
