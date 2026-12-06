use crate::host::{self, Host};
use crate::model::{Fault, Mailbox};
use crate::store::{
    Store,
    sessions::{self, Registration},
};
use anyhow::Result;
use serde_json::{Value, json};
use std::env;
use std::path::Path;
use std::process::Command;

pub fn project(cwd: &str) -> String {
    Command::new("git")
        .args([
            "-C",
            cwd,
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
        ])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|p| p.trim_end().to_owned())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| {
            Path::new(cwd)
                .canonicalize()
                .unwrap_or_else(|_| cwd.into())
                .to_string_lossy()
                .into_owned()
        })
}

pub struct Directory {
    pub cwd: String,
    pub project: String,
}
impl Directory {
    pub fn here() -> Result<Self> {
        let cwd = env::current_dir()?.to_string_lossy().into_owned();
        Ok(Self {
            project: project(&cwd),
            cwd,
        })
    }

    pub fn exact(&self, store: &Store, selector: &str) -> Result<Option<Mailbox>> {
        if let Some(mailbox) = sessions::by_id(&store.db, selector)? {
            return Ok(Some(mailbox));
        }
        if let Some(id) = sessions::binding(&store.db, selector)? {
            return sessions::by_id(&store.db, &id);
        }
        choose(selector, sessions::aliases(&store.db, selector)?)
    }

    fn discovered(&self, store: &Store) -> Result<(Vec<Host>, Vec<String>)> {
        if env::var_os("DM_NO_DISCOVERY").is_some() {
            return Ok((vec![], vec![]));
        }
        Ok(host::discover(&sessions::routes(&store.db, None)?))
    }

    pub fn listing(&self, store: &Store, me: Option<&Mailbox>, all: bool) -> Result<Value> {
        let mut rows: Vec<_> = sessions::mailboxes(&store.db)?
            .into_iter()
            .filter(|m| me.is_none_or(|me| m.id != me.id) && (all || m.project == self.project))
            .map(|m| m.record())
            .collect();
        let (live, warnings) = self.discovered(store)?;
        for h in live {
            if !all && project(&h.cwd) != self.project {
                continue;
            }
            if let Some(id) = sessions::host_owner(&store.db, &h)? {
                if let Some(row) = rows.iter_mut().find(|r| r["id"] == id)
                    && h.name != h.alias.split_once('/').map_or("", |p| p.1)
                    && row["name"] != h.name
                {
                    if h.alias
                        .split_once('/')
                        .is_some_and(|(_, id)| row["name"] == id)
                    {
                        row["name"] = json!(h.name);
                    } else {
                        row["host_name"] = json!(h.name);
                    }
                }
                continue;
            }
            rows.push(json!({"address":h.key,"provider":h.provider,"name":h.name,"cwd":h.cwd,
                "registered":false,"reachable":h.route.is_some(),"state":if h.route.is_some(){"discovered"}else if h.key.starts_with("claude/"){"mailbox_only"}else{"connect_required"}}));
        }
        rows.sort_by(|a, b| {
            (a["name"].as_str(), a["address"].as_str())
                .cmp(&(b["name"].as_str(), b["address"].as_str()))
        });
        Ok(json!({"sessions":rows,"warnings":warnings}))
    }

    pub fn resolve(
        &self,
        store: &mut Store,
        me: &Mailbox,
        selector: &str,
        all: bool,
    ) -> Result<Mailbox> {
        if let Some(m) = sessions::by_id(&store.db, selector)? {
            return other(me, m);
        }
        let by_alias = sessions::aliases(&store.db, selector)?;
        let (live, _) = self.discovered(store)?;
        let mut matches = Vec::new();
        let mut discovered = Vec::new();
        let bound = sessions::binding(&store.db, selector)?;
        for m in sessions::mailboxes(&store.db)? {
            let exact = by_alias.iter().any(|a| a.id == m.id) || bound.as_ref() == Some(&m.id);
            if m.id != me.id
                && (exact
                    || ((all || m.project == self.project)
                        && named(selector, &m.name, &m.provider)))
            {
                matches.push(m);
            }
        }
        for h in live {
            if h.key == selector
                || h.alias == selector
                || ((all || project(&h.cwd) == self.project)
                    && named(selector, &h.name, &h.provider))
            {
                if let Some(id) = sessions::host_owner(&store.db, &h)? {
                    if id != me.id
                        && !matches.iter().any(|m| m.id == id)
                        && let Some(m) = sessions::by_id(&store.db, &id)?
                    {
                        matches.push(m);
                    }
                } else {
                    discovered.push(h);
                }
            }
        }
        if matches.len() + discovered.len() > 1 {
            let candidates = matches
                .iter()
                .map(Mailbox::record)
                .chain(
                    discovered
                        .iter()
                        .map(|h| json!({"address":h.key,"name":h.name,"cwd":h.cwd})),
                )
                .collect::<Vec<_>>();
            return Err(ambiguous(selector, candidates));
        }
        if let Some(m) = matches.pop() {
            return Ok(m);
        }
        if let Some(h) = discovered.pop() {
            if h.route.is_none() && !h.key.starts_with("claude/") {
                return Err(Fault::new(
                    "connect_required",
                    format!("{selector} must run dm connect before it can receive messages"),
                )
                .into());
            }
            let cwd = h.cwd.clone();
            let m = store.register(Registration {
                owner: None,
                name: None,
                provider: &h.provider,
                cwd: &cwd,
                project: &project(&cwd),
                hosts: std::slice::from_ref(&h),
                hook: false,
            })?;
            return other(me, m);
        }
        Err(Fault::new(
            "unknown_target",
            format!("No peer matches {selector:?}; run dm list --all to see available addresses"),
        )
        .into())
    }
}

fn named(selector: &str, name: &str, provider: &str) -> bool {
    selector == name || selector == provider || selector.split_once(':') == Some((provider, name))
}

fn ambiguous(selector: &str, candidates: Vec<Value>) -> anyhow::Error {
    Fault::new(
        "ambiguous_target",
        format!("{selector:?} matches several mailboxes. Choose an address"),
    )
    .with(json!({"candidates":candidates}))
    .into()
}
fn choose(selector: &str, mut list: Vec<Mailbox>) -> Result<Option<Mailbox>> {
    if list.len() > 1 {
        return Err(ambiguous(
            selector,
            list.iter().map(Mailbox::record).collect(),
        ));
    }
    Ok(list.pop())
}
fn other(me: &Mailbox, target: Mailbox) -> Result<Mailbox> {
    if target.id == me.id {
        return Err(Fault::new("self_target", "Choose another mailbox").into());
    }
    Ok(target)
}
