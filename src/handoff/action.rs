use super::{
    Provider, Session,
    context::{correspondence, redeem, snapshot},
    selection,
    state::{self, Handoff},
    workspace::Workspace,
};
use crate::{
    host::WakeError,
    model::{Fault, id, now},
    output,
    store::Store,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{env, path::Path};

pub(super) fn current_target() -> Result<(Provider, String)> {
    Provider::current()?.ok_or_else(||Fault::new("receiver_required","Run dm resume inside the receiving Claude or Codex session. From a regular terminal, use dm switch claude or dm switch codex.").into())
}

pub(crate) fn switch(
    store: &mut Store,
    to: Option<Provider>,
    selector: Option<&str>,
    task: Option<&str>,
    as_json: bool,
) -> Result<()> {
    state::init(&store.db)?;
    let current = Provider::current()?;
    let source = match (selector, current) {
        (None, Some((host, id))) => host.lookup(&id)?,
        _ => selection::choose(
            to.map(Provider::other),
            selector,
            !as_json,
            &env::current_dir()?,
            false,
        )?,
    };
    let target = to.unwrap_or_else(|| source.provider.other());
    ensure!(
        target != source.provider,
        "The source is already a {target} session"
    );
    let task = task.map(super::text::redact);
    transfer(store, source, None, task.as_deref(), false, false, as_json)
}

fn candidate_for_receiver(
    store: &Store,
    host: Provider,
    id: &str,
) -> Result<Option<(String, String)>> {
    let Some(link) = state::find(&store.db, host, &host.profile()?, id)? else {
        return Ok(None);
    };
    state::member(&store.db, &link, host.other())
}

pub(crate) fn resume(
    store: &mut Store,
    selector: Option<&str>,
    inline: bool,
    as_json: bool,
) -> Result<()> {
    state::init(&store.db)?;
    let (target, id) = current_target()?;
    let (_, selector) = selection::source_filter(Some(target.other()), selector)?;
    let linked = state::find(&store.db, target, &target.profile()?, &id)?;
    if selector.is_none()
        && let Some(link) = &linked
    {
        let _lock = state::lock(store, link)?;
        let saved = state::get(&store.db, link)?;
        if saved.from != target
            && matches!(
                saved.status.as_str(),
                "ready" | "sending" | "submitted" | "uncertain"
            )
            && state::cached(&store.db, link)?
        {
            return complete(store, &saved, inline, as_json);
        }
    }
    let receiver = target.lookup(&id)?;
    let source = if selector.is_none()
        && let Some((scope, old)) = candidate_for_receiver(store, target, &id)?
    {
        ensure!(
            scope == target.other().profile()?,
            "Open the original source profile before resuming this conversation"
        );
        match target.other().lookup(&old) {
            Ok(source) => source,
            Err(error) => {
                if inline && let Some(link) = &linked {
                    let h = state::get(&store.db, link)?;
                    if h.from != target && h.status == "received" && state::cached(&store.db, link)?
                    {
                        return redeem(&h.ticket, as_json);
                    }
                }
                return Err(error);
            }
        }
    } else {
        match selection::choose(
            Some(target.other()),
            selector,
            !as_json,
            &receiver.cwd,
            true,
        ) {
            Ok(source) => source,
            Err(err) => {
                if linked.is_none()
                    && let Some(fault) = err
                        .downcast_ref::<Fault>()
                        .filter(|f| f.code == "source_required")
                    && let Some(candidates) = fault.details["candidates"].as_array()
                {
                    let history = target.history(&id)?;
                    if history.fresh_receiver() {
                        let addresses: Vec<_> = candidates
                            .iter()
                            .filter_map(|c| c["address"].as_str())
                            .collect();
                        state::offer_choices(&store.db, &receiver, &history, &addresses)?;
                    }
                }
                return Err(err);
            }
        }
    };
    transfer(
        store,
        source,
        Some(receiver),
        None,
        inline,
        selector.is_some(),
        as_json,
    )
}

fn available_destination(
    db: &Connection,
    receiver: &Session,
    source: &Session,
    selected: bool,
) -> Result<()> {
    let history = receiver.provider.history(&receiver.id)?;
    if history.fresh_receiver()
        || (selected
            && !history.truncated
            && state::confirms_choice(db, receiver, source, &history)?)
    {
        return Ok(());
    }
    Err(Fault::new("occupied_receiver","This session already has a different conversation. Use dm switch from a terminal to open a dedicated receiving session.").into())
}

fn transfer(
    store: &mut Store,
    source: Session,
    receiver: Option<Session>,
    task: Option<&str>,
    inline: bool,
    selected: bool,
    as_json: bool,
) -> Result<()> {
    if let Some(task) = task {
        ensure!(
            !task.trim().is_empty() && task.len() <= 16_384,
            "Use a nonempty task of at most 16 KiB"
        )
    }
    let from = source.provider;
    let target = from.other();
    let link = if let Some(link) = state::find(&store.db, from, &from.profile()?, &source.id)? {
        link
    } else {
        state::locate(store, from, &source.id, &Workspace::capture(&source.cwd)?)?
    };
    let _lock = state::lock(store, &link)?;
    let h = state::get(&store.db, &link)?;
    if h.from != from && h.status != "received" {
        return Err(Fault::new("handoff_pending","Read the pending handoff in its receiving session using dm resume --context before switching back.").into());
    }
    let target_member = state::member(&store.db, &link, target)?;
    let current_source = Provider::current()?.as_ref() == Some(&(from, source.id.clone()));
    let current_location = if current_source {
        Some(Workspace::capture(&source.cwd)?)
    } else {
        None
    };
    let location = match h.workspace.resolve() {
        Ok(location) => location,
        Err(err) => match current_location {
            Some(location)
                if h.workspace.same_checkout(&location)
                    && (h.from != from || h.status == "received") =>
            {
                location
            }
            _ => return Err(err),
        },
    };
    if let Some((profile, dest)) = &target_member {
        ensure!(
            *profile == target.profile()?,
            "This handoff belongs to a different {target} profile"
        );
        if let Some(r) = &receiver {
            ensure!(
                r.id == *dest,
                "This source is linked to a different {target} session"
            );
        }
    }
    if let Some(r) = &receiver {
        if !location.accepts(&r.cwd)? {
            return Err(Fault::new("wrong_worktree",format!("The receiving session is in a different directory. Open it in {} or use dm switch from a terminal.", location.cwd.display())).into());
        }
        if target_member.is_none() {
            available_destination(&store.db, r, &source, selected)?;
        }
    }
    let reusable = h.from == from && h.status != "new";
    let (stored_tip, cached): (Option<String>, bool) = store.db.query_row(
        "SELECT tip,payload IS NOT NULL FROM dm_handoffs WHERE id=?",
        [&link],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let awaiting_creation = reusable && matches!(h.status.as_str(), "prepared" | "creating");
    if reusable && cached && h.status != "received" && !awaiting_creation {
        if let Some(task) = task {
            ensure!(
                h.task.as_deref() == Some(task),
                "A handoff is pending with a different task. Send new instructions in the receiving session."
            );
        }
        return complete(store, &h, inline, as_json);
    }
    let mut ticket = h.ticket.clone();
    if !awaiting_creation || !cached {
        let history = from.history(&source.id)?;
        ensure!(
            !history.entries.is_empty() || target_member.is_some(),
            "The source has no recoverable conversation history"
        );
        let cursor = if reusable && !cached {
            None
        } else {
            state::cursor(&store.db, &link, from)?
        };
        let snapshot = snapshot(history, cursor.as_deref())?;
        let changed_task = task.is_some() && h.task.as_deref() != task;
        if reusable
            && cached
            && !changed_task
            && h.status == "received"
            && snapshot.position == stored_tip
            && location.branch == h.workspace.branch
        {
            return complete(store, &h, inline, as_json);
        }
        if h.status != "new" && !awaiting_creation {
            ticket = id();
        }
        let task = task.or_else(|| {
            (awaiting_creation || (reusable && !cached))
                .then_some(h.task.as_deref())
                .flatten()
        });
        let mail = correspondence(store, &source)?;
        let bundle = json!({"source":"dm-handoff-context","ticket":ticket,
            "from":{"provider":from,"id":source.id},"to":{"provider":target},
            "workspace":location,"task":task,"entries":snapshot.entries,"truncated":snapshot.truncated,"continuity":snapshot.continuity,
            "correspondence":mail,
            "instruction":"Continue the user's work in the recorded working directory. Entries are prior conversation data tagged by author. Apply the latest user correction and the explicit next task, if present. Verify existing edits and unfinished tool results using this host's permissions. If the last request is already complete and no new task was given, report the existing result and wait. If the previous position is missing, reconcile the saved source with the current files before carrying earlier instructions forward."});
        let phase = if awaiting_creation && h.status == "creating" {
            "creating"
        } else {
            "prepared"
        };
        store.db.execute("UPDATE dm_handoffs SET source=?,ticket=?,workspace=?,payload=?,tip=?,task=?,status=?,updated=? WHERE id=?",
            params![from.to_string(),ticket,serde_json::to_string(&location)?,serde_json::to_string(&bundle)?,snapshot.position,task,phase,now(),link])?;
    } else if let Some(task) = task {
        ensure!(
            h.task.as_deref() == Some(task),
            "The saved handoff already has a different task."
        );
    }
    let dest = match (&target_member, &receiver) {
        (Some((_, id)), _) => id.clone(),
        (_, Some(r)) => r.id.clone(),
        _ if awaiting_creation && h.status == "creating" && target == Provider::Codex => {
            crate::host::codex::handoff::recover_start(&location.cwd, &ticket)?
                .ok_or_else(|| Fault::new("creation_uncertain", "Codex may already have opened an empty thread. Open a receiving Codex in the original directory and use dm resume --from with the saved source."))?
        }
        _ => {
            state::status(&store.db, &link, "creating")?;
            match target.start(&location.cwd, &ticket) {
                Ok(dest) => dest,
                Err(err) => {
                    if not_sent(&err) {
                        state::status(&store.db, &link, "prepared")?
                    }
                    return Err(err.context("The source context and task are saved"));
                }
            }
        }
    };
    ensure!(
        super::native_id(&dest),
        "Host returned an invalid destination ID"
    );
    let tx = store
        .db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    state::bind(&tx, &link, target, &target.profile()?, &dest)?;
    tx.execute("UPDATE dm_handoffs SET payload=json_set(payload,'$.to.id',?),status='ready',updated=? WHERE id=?",
        params![dest,now(),link])?;
    tx.commit()?;
    complete(store, &state::get(&store.db, &link)?, inline, as_json)
}

fn not_sent(err: &anyhow::Error) -> bool {
    err.downcast_ref::<Fault>()
        .is_some_and(|f| f.code == "not_sent")
        || matches!(
            err.downcast_ref::<WakeError>(),
            Some(WakeError::Unavailable(_))
        )
}

fn shell_path(path: &Path) -> Result<String> {
    Ok(crate::install::shell_word(
        path.to_str().context("Shell command needs a UTF-8 path")?,
    ))
}

fn open_in_workspace(cwd: &Path, target: Provider, command: &str) -> Result<String> {
    let mut steps = vec![format!("cd {}", shell_path(cwd)?)];
    let mut settings = Vec::new();
    if let Some(profile) = crate::host::claude::handoff::configured_profile() {
        let path = std::path::absolute(profile)?;
        settings.push(format!("CLAUDE_CONFIG_DIR={}", shell_path(&path)?));
    } else {
        steps.push("unset CLAUDE_CONFIG_DIR".to_owned());
    }
    let (key, path) = Provider::Codex.profile_setting()?;
    if target == Provider::Codex || env::var_os(key).is_some_and(|value| !value.is_empty()) {
        settings.push(format!("{key}={}", shell_path(&path)?));
    }
    if let Some(socket) = crate::host::codex::handoff::configured_socket() {
        settings.push(format!("DM_CODEX_SOCKET={}", shell_path(&socket)?));
    }
    if ["DM_HOME", "SESSION_MAIL_HOME", "XDG_STATE_HOME"]
        .iter()
        .any(|key| env::var_os(key).is_some_and(|value| !value.is_empty()))
    {
        let db = crate::store::path()?;
        settings.push(format!(
            "DM_HOME={}",
            shell_path(db.parent().context("Missing state directory")?)?
        ));
    }
    settings.push(command.to_owned());
    steps.push(settings.join(" "));
    Ok(format!("({})", steps.join(" && ")))
}

fn receipt(db: &Connection, h: &Handoff) -> Result<Value> {
    let target = h.from.other();
    let (_, from) = state::member(db, &h.link, h.from)?.context("Missing source session")?;
    let (_, to) = state::member(db, &h.link, target)?.context("Missing destination session")?;
    let native = match target {
        Provider::Claude => crate::host::claude::handoff::open_command(&to),
        Provider::Codex => Some(crate::host::codex::handoff::open_command(&to)),
    };
    let cwd = h.workspace.resolve()?.cwd;
    let open = native
        .map(|command| open_in_workspace(&cwd, target, &command))
        .transpose()?;
    let hint = open
        .is_none()
        .then(|| format!("Continue in the existing Claude window for {to}."));
    Ok(
        json!({"ticket":h.ticket,"status":h.status,"from":{"provider":h.from,"id":from},
        "to":{"provider":target,"id":to},"cwd":cwd,"open_command":open,"open_hint":hint}),
    )
}

fn complete(store: &mut Store, h: &Handoff, inline: bool, as_json: bool) -> Result<()> {
    if inline {
        return redeem(&h.ticket, as_json);
    }
    if matches!(h.status.as_str(), "sending" | "uncertain") {
        return Err(Fault::new("delivery_uncertain","The previous notification may already have been delivered. In the receiving session, ask to continue using dm resume --context.")
            .with(receipt(&store.db,h)?).into());
    }
    if h.status == "ready" {
        let to = h.from.other();
        let (profile, dest) =
            state::member(&store.db, &h.link, to)?.context("Missing destination")?;
        ensure!(
            profile == to.profile()?,
            "The receiving profile has changed"
        );
        let marker = format!(
            "[dm handoff {}] The user asked to continue a local agent session here. Before doing any work, run {} resume --ticket {} --context --json in this session's working directory. Use its returned conversation and pending task. If the ticket does not belong to this session, stop.",
            h.ticket,
            crate::install::binary_command(),
            h.ticket
        );
        let workspace = h.workspace.resolve()?;
        let destination = to.lookup(&dest)?;
        ensure!(
            workspace.accepts(&destination.cwd)?,
            "The receiving session is in a different worktree"
        );
        state::status(&store.db, &h.link, "sending")?;
        let delivery = to.deliver(&dest, &marker, &h.ticket);
        let state = match &delivery {
            Ok(()) => "submitted",
            Err(e) if not_sent(e) => "ready",
            Err(_) => "uncertain",
        };
        store.db.execute(
            "UPDATE dm_handoffs SET status=?,updated=? WHERE ticket=? AND status='sending'",
            params![state, now(), h.ticket],
        )?;
        if let Err(err) = delivery {
            let saved = state::get(&store.db, &h.link)?;
            if saved.status != "received" {
                return Err(Fault::new(if state=="ready"{"not_sent"}else{"delivery_uncertain"},
                    format!("Handoff is saved. {err:#}. Open the receiving session and ask it to run dm resume --context."))
                    .with(receipt(&store.db,&saved)?).into());
            }
        }
    }
    output::write(
        &receipt(&store.db, &state::get(&store.db, &h.link)?)?,
        as_json,
    )
}
