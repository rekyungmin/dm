use crate::directory::Directory;
use crate::host::{self, Host};
use crate::model::{Fault, Mailbox};
use crate::store::{
    Store,
    sessions::{self, Registration},
};
use anyhow::{Context, Result};
use serde_json::Value;
use std::env;

impl Directory {
    pub fn codex_hook_owner(&self, store: &mut Store, packet: &Value) -> Result<Option<String>> {
        let id = host::codex_lifecycle_id(packet)?;
        let native = host::codex_lifecycle_host(id)
            .map(|h| sessions::host_owner(&store.db, &h))
            .transpose()?
            .flatten();
        if let Some(orca) = host::codex_lifecycle_orca(id) {
            let mailbox = store.register(Registration {
                owner: native.as_deref(),
                name: None,
                provider: "codex",
                cwd: &self.cwd,
                project: &self.project,
                hosts: std::slice::from_ref(&orca),
                hook: false,
            })?;
            return Ok(Some(mailbox.id));
        }
        if native.is_some() {
            return Ok(native);
        }
        if let Ok(inherited) = env::var("DM_SESSION_ID")
            && sessions::aliases(&store.db, &format!("codex/{id}"))?
                .iter()
                .any(|m| m.id == inherited)
        {
            return Ok(Some(inherited));
        }
        Ok(None)
    }
    fn restricted_codex(
        &self,
        store: &mut Store,
        owner: Option<&Mailbox>,
        name: Option<&str>,
    ) -> Result<Option<Mailbox>> {
        let Some((key, alias)) = host::denied_codex_identity() else {
            return Ok(None);
        };
        let matches = sessions::aliases(&store.db, &alias)?;
        let bound = sessions::binding(&store.db, &key)?;
        if matches.is_empty() && bound.is_none() {
            return Ok(None);
        }
        if let [mailbox] = matches.as_slice()
            && bound.as_deref() == Some(&mailbox.id)
            && owner.is_none_or(|o| o.id == mailbox.id)
            && sessions::routes(&store.db, Some(&mailbox.id))?
                .iter()
                .any(|r| {
                    r.kind == "codex"
                        && format!("{}@{}#{}", r.address, r.endpoint, r.fingerprint) == key
                })
        {
            if name.is_some() {
                let renamed = store.register(Registration {
                    owner: Some(&mailbox.id),
                    name,
                    provider: "codex",
                    cwd: &self.cwd,
                    project: &self.project,
                    hosts: &[],
                    hook: false,
                })?;
                return Ok(Some(renamed));
            }
            return Ok(Some(mailbox.clone()));
        }
        Err(Fault::new("identity_conflict","Could not verify a unique mailbox for the configured Codex server. Select an explicit mailbox ID").into())
    }

    pub fn current(
        &self,
        store: &mut Store,
        explicit: Option<&str>,
        name: Option<&str>,
        connecting: bool,
        hook: Option<&Value>,
    ) -> Result<Mailbox> {
        let env_id = env::var("DM_SESSION_ID").ok().filter(|s| !s.is_empty());
        let selected = explicit.or(env_id.as_deref());
        let mut owner = selected
            .map(|key| -> Result<Mailbox> {
                self.exact(store, key)?.ok_or_else(|| {
                    Fault::new(
                        "unknown_session",
                        format!("Unknown mailbox {key}; use dm connect to register it"),
                    )
                    .into()
                })
            })
            .transpose()?;
        let native = env::var_os("CODEX_THREAD_ID").is_some()
            || env::var_os("CLAUDE_CODE_SESSION_ID").is_some();
        if let Some(mailbox) = &owner
            && !connecting
            && (explicit.is_some() || !native)
        {
            return Ok(mailbox.clone());
        }
        let mut hosts = match host::current(hook) {
            Ok(hosts) => hosts,
            Err(err) if hook.is_none() => {
                if let Some(mailbox) = self.restricted_codex(store, owner.as_ref(), name)? {
                    return Ok(mailbox);
                }
                if !connecting && let Some(mailbox) = &owner {
                    return Ok(mailbox.clone());
                }
                if connecting && name.is_some() && owner.is_none() {
                    return store.register(Registration {
                        owner: None,
                        name,
                        provider: "generic",
                        cwd: &self.cwd,
                        project: &self.project,
                        hosts: &[],
                        hook: false,
                    });
                }
                return Err(Fault::new("unknown_sender", format!("{err:#}")).into());
            }
            Err(err) => return Err(err),
        };
        if explicit.is_none()
            && let Some(original) = owner.as_ref()
            && env::var("DM_RUN_SESSION_ID").ok().as_deref() == Some(original.id.as_str())
            && let Some(native) = hosts.iter().find(|h| h.key.starts_with("claude/")).cloned()
        {
            let scoped = format!("run/{}/{}", original.id, native.key);
            if let Some(bound) = sessions::binding(&store.db, &scoped)? {
                owner = sessions::by_id(&store.db, &bound)?;
            } else if sessions::other_claude(&store.db, &original.id, &native.key)?
                && !sessions::can_resume(&store.db, &original.id)?
            {
                if hook.is_none() {
                    return Err(Fault::new(
                        "identity_conflict",
                        "Wait for the new Claude SessionStart hook to register this session",
                    )
                    .into());
                }
                owner = None;
            }
            hosts.push(Host {
                key: scoped,
                route: None,
                ..native
            });
        }
        if owner.is_none() && !connecting {
            for h in &hosts {
                if h.key.starts_with("codex-local/")
                    && sessions::binding(&store.db, &h.key)?.is_none()
                    && !sessions::aliases(&store.db, &h.alias)?.is_empty()
                {
                    return Err(Fault::new("unknown_sender","This Codex thread has a registered mailbox on another or inaccessible server. Choose its verified mailbox explicitly").into());
                }
            }
        }
        if connecting && hook.is_some() && hosts.is_empty() && owner.is_none() {
            return Err(Fault::new(
                "unknown_sender",
                "The hook supplied no identifiable session",
            )
            .into());
        }
        if !connecting && !hosts.is_empty() {
            let known = hosts
                .iter()
                .map(|h| sessions::binding(&store.db, &h.key))
                .collect::<Result<Vec<_>>>()?;
            if let Some(first) = known.first().and_then(Option::as_ref)
                && known.iter().all(|item| item.as_ref() == Some(first))
                && owner.as_ref().is_none_or(|m| m.id == *first)
            {
                let routes = sessions::routes(&store.db, Some(first))?;
                for h in &hosts {
                    if h.key.starts_with("claude/")
                        && h.route.is_none()
                        && routes.iter().any(|r| r.kind == "claude")
                    {
                        return Err(Fault::new(
                            "unknown_sender",
                            "Verify the current Claude socket or use an explicit mailbox ID",
                        )
                        .into());
                    }
                }
                if hosts
                    .iter()
                    .all(|h| h.route.as_ref().is_none_or(|r| routes.contains(r)))
                {
                    return sessions::by_id(&store.db, first)?.context("Missing bound mailbox");
                }
            }
        }
        let shell = hosts.is_empty() && owner.is_none() && !connecting;
        if shell && let Some(found) = self.exact(store, "shell/local")? {
            return Ok(found);
        }
        let owner = owner
            .as_ref()
            .map(|m| m.id.as_str())
            .or(shell.then_some("shell/local"));
        store.register(Registration {
            owner,
            name: name.or(shell.then_some("shell")),
            provider: if shell { "shell" } else { "generic" },
            cwd: &self.cwd,
            project: &self.project,
            hosts: &hosts,
            hook: hook.is_some(),
        })
    }
}
