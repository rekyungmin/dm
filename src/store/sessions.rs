use super::Store;
use crate::host::{Host, Route};
use crate::model::{Fault, Mailbox, id, now};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

pub fn by_id(db: &Connection, id: &str) -> Result<Option<Mailbox>> {
    Ok(db
        .query_row("SELECT * FROM dm_mailboxes WHERE id=?", [id], Mailbox::row)
        .optional()?)
}

pub fn binding(db: &Connection, key: &str) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT mailbox_id FROM dm_bindings WHERE binding=?",
            [key],
            |r| r.get(0),
        )
        .optional()?)
}

pub fn aliases(db: &Connection, alias: &str) -> Result<Vec<Mailbox>> {
    let mut s=db.prepare("SELECT m.* FROM dm_aliases a JOIN dm_mailboxes m ON m.id=a.mailbox_id WHERE a.alias=? ORDER BY m.id")?;
    Ok(s.query_map([alias], Mailbox::row)?
        .collect::<rusqlite::Result<_>>()?)
}

pub fn host_owner(db: &Connection, host: &Host) -> Result<Option<String>> {
    if let Some(owner) = binding(db, &host.key)? {
        return Ok(Some(owner));
    }
    let Some(route) = host.route.as_ref().filter(|r| r.kind == "codex") else {
        return Ok(None);
    };
    let prefix = format!("{}@{}#", route.address, route.endpoint);
    let mut query = db.prepare(
        "SELECT DISTINCT mailbox_id FROM dm_bindings WHERE substr(binding,1,length(?1))=?1
         AND instr(substr(binding,length(?1)+1),'#')=0 LIMIT 2",
    )?;
    let owners = query
        .query_map([prefix], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    match owners.as_slice() {
        [] => Ok(None),
        [owner] => Ok(Some(owner.clone())),
        _ => Err(Fault::new(
            "identity_conflict",
            "Multiple mailboxes claim this Codex thread on this server path",
        )
        .into()),
    }
}

pub fn codex_locator(db: &Connection, mailbox: &str) -> Result<Option<Route>> {
    let mut query = db.prepare(
        "SELECT binding FROM dm_bindings
        WHERE mailbox_id=? AND binding LIKE 'codex/%@%#%' LIMIT 2",
    )?;
    let keys = query
        .query_map([mailbox], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let [key] = keys.as_slice() else {
        return Ok(None);
    };
    Ok(key.split_once('@').and_then(|(address, location)| {
        let (endpoint, fingerprint) = location.rsplit_once('#')?;
        Some(Route {
            kind: "codex".into(),
            address: address.into(),
            endpoint: endpoint.into(),
            fingerprint: fingerprint.into(),
        })
    }))
}

pub fn mailboxes(db: &Connection) -> Result<Vec<Mailbox>> {
    let mut s = db.prepare("SELECT * FROM dm_mailboxes ORDER BY name,provider,id")?;
    Ok(s.query_map([], Mailbox::row)?
        .collect::<rusqlite::Result<_>>()?)
}

pub fn routes(db: &Connection, owner: Option<&str>) -> Result<Vec<Route>> {
    let mut s=db.prepare("SELECT kind,address,endpoint,fingerprint FROM dm_routes WHERE (?1 IS NULL OR mailbox_id=?1) ORDER BY (kind='orca'),kind")?;
    Ok(s.query_map([owner], |r| {
        Ok(Route {
            kind: r.get(0)?,
            address: r.get(1)?,
            endpoint: r.get(2)?,
            fingerprint: r.get(3)?,
        })
    })?
    .collect::<rusqlite::Result<_>>()?)
}

pub struct Registration<'a> {
    pub owner: Option<&'a str>,
    pub name: Option<&'a str>,
    pub provider: &'a str,
    pub cwd: &'a str,
    pub project: &'a str,
    pub hosts: &'a [Host],
    pub hook: bool,
}

pub fn other_claude(db: &Connection, owner: &str, key: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS (SELECT 1 FROM dm_bindings
         WHERE mailbox_id=? AND binding LIKE 'claude/%' AND binding!=?)",
        params![owner, key],
        |r| r.get(0),
    )?)
}

pub fn can_resume(db: &Connection, owner: &str) -> Result<bool> {
    let Ok(key) = std::env::var("DM_RESUME_KEY") else {
        return Ok(false);
    };
    Ok(key.starts_with("resume/") && binding(db, &key)?.as_deref() == Some(owner))
}

impl Store {
    pub fn register(&mut self, input: Registration<'_>) -> Result<Mailbox> {
        let endpoint = input
            .hosts
            .iter()
            .filter_map(|h| h.route.as_ref())
            .find(|r| r.kind == "claude");
        let _endpoint_lock = endpoint
            .map(|r| crate::wake::lock(&self.path, "endpoint", &r.endpoint))
            .transpose()?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(owner) = input.owner
            && !input.hosts.is_empty()
            && can_resume(&tx, owner)?
        {
            for r in routes(&tx, Some(owner))? {
                let same = input.hosts.iter().any(|h| h.route.as_ref() == Some(&r));
                if !same && crate::host::presence(&r) == Some(true) {
                    return Err(Fault::new(
                        "session_in_use",
                        "A previous host is still using this mailbox",
                    )
                    .into());
                }
            }
            tx.execute("DELETE FROM dm_routes WHERE mailbox_id=?", [owner])?;
            tx.execute(
                "DELETE FROM dm_bindings WHERE mailbox_id=? AND binding!='shell/local'",
                [owner],
            )?;
        }
        let mut owner = input.owner.map(str::to_owned);
        for host in input.hosts {
            if let Some(bound) = host_owner(&tx, host)? {
                if owner.as_ref().is_some_and(|o| *o != bound) {
                    return Err(Fault::new("identity_conflict","These host identities belong to different mailboxes; use their original sessions").into());
                }
                owner = Some(bound);
            }
        }
        let owner = owner.unwrap_or_else(id);
        if let Some(native) = input.hosts.iter().find(|h| h.key.starts_with("claude/"))
            && other_claude(&tx, &owner, &native.key)?
        {
            return Err(Fault::new(
                "identity_conflict",
                "A different Claude session already owns this mailbox",
            )
            .into());
        }
        if let Some(h) = input.hosts.iter().find(|h| h.key.starts_with("codex/")) {
            if let Some(r) = h.route.as_ref().filter(|r| r.kind == "codex") {
                let prefix = format!("{}@{}#", r.address, r.endpoint);
                tx.execute("DELETE FROM dm_bindings WHERE mailbox_id=?1 AND binding!=?2
                    AND substr(binding,1,length(?3))=?3 AND instr(substr(binding,length(?3)+1),'#')=0",
                    params![owner,h.key,prefix])?;
            }
            let conflict: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM dm_bindings
                 WHERE mailbox_id=? AND binding LIKE 'codex/%@%#%' AND binding!=?)",
                params![owner, h.key],
                |r| r.get(0),
            )?;
            if conflict {
                return Err(Fault::new("identity_conflict","This mailbox is bound to a different Codex server instance. Use dm connect in the new session to register its own mailbox").into());
            }
        }
        let old = by_id(&tx, &owner)?;
        let preferred = input
            .hosts
            .iter()
            .find(|h| h.route.as_ref().is_some_and(|r| r.kind != "orca"))
            .or(input.hosts.first());
        let provider = preferred.map_or(input.provider, |h| h.provider.as_str());
        let name = input
            .name
            .or_else(|| old.as_ref().map(|s| s.name.as_str()))
            .or_else(|| preferred.map(|h| h.name.as_str()))
            .unwrap_or(provider);
        if name.trim().is_empty() {
            bail!("A mailbox name cannot be blank")
        }
        let provider = if provider == "generic" {
            old.as_ref().map_or(provider, |s| s.provider.as_str())
        } else {
            provider
        };
        tx.execute(
            "INSERT INTO dm_mailboxes(id,name,provider,cwd,project) VALUES(?,?,?,?,?)
             ON CONFLICT(id) DO UPDATE SET name=excluded.name, provider=excluded.provider,
                 cwd=excluded.cwd, project=excluded.project",
            params![owner, name, provider, input.cwd, input.project],
        )?;
        for host in input.hosts {
            tx.execute(
                "INSERT OR IGNORE INTO dm_bindings(binding,mailbox_id) VALUES(?,?)",
                params![host.key, owner],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO dm_aliases(alias,mailbox_id) VALUES(?,?)",
                params![host.alias, owner],
            )?;
            if let Some(r) = &host.route {
                if r.kind == "claude" {
                    if !input.hook {
                        let claimed: bool = tx.query_row(
                            "SELECT EXISTS(SELECT 1 FROM dm_routes
                             WHERE kind='claude' AND endpoint=? AND fingerprint=? AND address!=?)",
                            params![r.endpoint, r.fingerprint, r.address],
                            |row| row.get(0),
                        )?;
                        if claimed && !crate::host::claude_currently_claims(r) {
                            return Err(Fault::new("identity_conflict","Another Claude session owns this socket. Reconnect through SessionStart").into());
                        }
                    }
                    tx.execute("DELETE FROM dm_routes WHERE kind='claude' AND endpoint=? AND mailbox_id!=?",params![r.endpoint,owner])?;
                }
                let old_route = routes(&tx, Some(&owner))?
                    .into_iter()
                    .find(|old| old.kind == r.kind);
                if let Some(old) = old_route
                    && r.kind == "claude"
                    && old.endpoint != r.endpoint
                    && crate::host::presence(&old) == Some(true)
                {
                    return Err(Fault::new(
                        "identity_conflict",
                        "The same Claude session still has a live socket at another address",
                    )
                    .into());
                }
                tx.execute(
                    "INSERT INTO dm_routes(mailbox_id,kind,address,endpoint,fingerprint,checked_at)
                     VALUES(?,?,?,?,?,?) ON CONFLICT(mailbox_id,kind) DO UPDATE SET
                     address=excluded.address, endpoint=excluded.endpoint,
                     fingerprint=excluded.fingerprint, missing_since=NULL, checked_at=excluded.checked_at",
                    params![owner,r.kind,r.address,r.endpoint,r.fingerprint,now()],
                )?;
            }
        }
        let result = by_id(&tx, &owner)?.context("Mailbox registration disappeared")?;
        tx.commit()?;
        Ok(result)
    }
}
