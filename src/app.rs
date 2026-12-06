use crate::cli::{Action, Cli, Command, Outgoing};
use crate::directory::Directory;
use crate::events;
use crate::model::{Fault, Mailbox, now};
use crate::store::{
    self, Store,
    mail::{self, Draft},
    retention,
};
use crate::{output, wake};
use anyhow::{Context, Result};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::io::{self, Read};
use std::path::Path;
use std::time::Duration;

fn read(text: String) -> Result<String> {
    let body = if text == "-" {
        let mut body = String::new();
        io::stdin().read_to_string(&mut body)?;
        body
    } else {
        text
    };
    if body.trim().is_empty() {
        return Err(Fault::new("empty_message", "Enter a nonempty message").into());
    }
    Ok(body)
}

fn wait(store: &Store, ids: &[String], timeout: Duration) -> Result<Value> {
    let snapshots = || {
        ids.iter()
            .map(|id| mail::status(&store.db, &mail::get(&store.db, id)?))
            .collect::<Result<Vec<_>>>()
    };
    let done = events::wait(&store.path, Some(timeout), || {
        let list = snapshots()?;
        if list.iter().any(|m| m["reply"]["body_expired"] == true) {
            return Err(Fault::new(
                "reply_expired",
                "The stored reply has passed its body retention period",
            )
            .with(json!({"questions":list}))
            .into());
        }
        Ok(list
            .iter()
            .all(|m| !m["reply"].is_null())
            .then(|| json!({"questions":list})))
    })?;
    done.ok_or_else(|| {
        Fault::new("wait_timeout", "Timed out waiting for a direct reply")
            .with(json!({"questions":snapshots().unwrap_or_default()}))
            .into()
    })
}

fn send(
    store: &mut Store,
    dir: &Directory,
    me: &Mailbox,
    all: bool,
    kind: &'static str,
    args: Outgoing,
    timeout: Option<Duration>,
) -> Result<Value> {
    let body = read(args.body)?;
    let draft = Draft {
        sender: &me.id,
        kind,
        selector: Some(&args.target),
        body: &body,
        key: args.request_id.as_deref(),
        conversation: args.conversation.as_deref(),
    };
    let message = if let Some(previous) = draft.replay(&store.db)? {
        previous
    } else {
        match dir.resolve(store, me, &args.target, all) {
            Ok(recipient) => store.append(&draft, Some(&recipient.id))?,
            Err(err) => draft.replay(&store.db)?.ok_or(err)?,
        }
    };
    let message = wake::dispatch(store, &message.id)?;
    if let Some(timeout) = timeout {
        wait(store, &[message.id], timeout)
    } else {
        Ok(message.record())
    }
}

fn preview(path: &Path) -> Result<Value> {
    let mut db = if path.try_exists()? {
        retention::preview(path)?
    } else {
        let mut memory = Connection::open_in_memory()?;
        store::initialize(&mut memory)?;
        memory
    };
    retention::cleanup(&mut db, now(), true)
}

fn restore_context(
    store: &Store,
    owner: Option<&str>,
    provider: crate::handoff::Provider,
    packet: &Value,
) -> Result<()> {
    let mut hints = Vec::new();
    if let Some(native) = packet["session_id"].as_str()
        && let Some(hint) = crate::handoff::hook_instruction(
            &store.db,
            provider,
            native,
            packet["source"].as_str(),
        )?
    {
        hints.push(hint);
    }
    if let Some(owner) = owner
        && mail::has_context(&store.db, owner)?
    {
        let binary = crate::install::binary_command();
        hints.push(format!(
            "This session has unfinished dm correspondence. Run {binary} inbox --context --session {owner} --json. Handle incoming messages. Answer open incoming questions with {binary} reply --session {owner} --to-message <id> 'answer'. Outgoing questions are already sent. If has_more is true, request the next page with --after <next_cursor>."
        ));
    }
    if !hints.is_empty() {
        output::write(
            &json!({"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":hints.join("\n")}}),
            true,
        )?;
    }
    Ok(())
}

pub fn execute(cli: Cli) -> Result<()> {
    if cli.session.is_some()
        && matches!(
            cli.command,
            Some(Command::Switch { .. } | Command::Resume { .. })
        )
    {
        return Err(Fault::new("native_identity_required","A mailbox ID cannot identify a native handoff session. Use --from to select the original conversation.").into());
    }
    let action = match cli.command {
        Some(Command::Switch { to, from, task }) => {
            let mut state=Store::open(store::path()?).context("Open the local dm state for writing. If this tool is read-only, enter ! dm switch in the source CLI or use dm switch in a regular terminal")?;
            return crate::handoff::switch(
                &mut state,
                to,
                from.as_deref(),
                task.as_deref(),
                cli.json,
            );
        }
        Some(Command::Resume {
            from,
            context,
            ticket,
        }) => {
            if let Some(ticket) = ticket {
                return crate::handoff::redeem(&ticket, cli.json);
            }
            let mut state = match Store::open(store::path()?) {
                Ok(state) => state,
                Err(err) => {
                    if context
                        && from.is_none()
                        && crate::handoff::cached_context(cli.json).unwrap_or(false)
                    {
                        return Ok(());
                    }
                    return Err(err.context("Open local dm state for writing. If this tool is read-only, enter ! dm resume in the receiving CLI."));
                }
            };
            return crate::handoff::resume(&mut state, from.as_deref(), context, cli.json);
        }
        Some(Command::Install(options)) => {
            let binary = crate::install::run(options)?;
            return output::write(&json!({"installed": binary}), cli.json);
        }
        Some(Command::Mailbox(action)) => action,
        None => Action::List,
    };
    let path = store::path()?;
    if matches!(action, Action::Cleanup { dry_run: true }) {
        return output::write(&preview(&path)?, cli.json);
    }
    let mut store = Store::open(path)?;
    let dir = Directory::here()?;
    let me = |store: &mut Store| dir.current(store, cli.session.as_deref(), None, false, None);
    let result = match action {
        Action::Run {
            name,
            resume,
            program,
        } => return crate::runner::run(store, &dir, name.as_deref(), resume.as_deref(), &program),
        Action::Storage => retention::storage(&store.db, &store.path)?,
        Action::Cleanup { dry_run } => retention::cleanup(&mut store.db, now(), dry_run)?,
        Action::Status { id } => mail::status(&store.db, &wake::reconcile(&store, &id)?)?,
        Action::Wait { ids, timeout } => wait(&store, &ids, timeout)?,
        Action::Connect {
            name,
            hook,
            codex_hook,
        } => {
            let packet: Option<Value> = if hook || codex_hook {
                Some(
                    serde_json::from_reader(io::stdin().lock())
                        .context("Invalid SessionStart payload")?,
                )
            } else {
                None
            };
            if codex_hook {
                let packet = packet.as_ref().unwrap();
                let owner = dir.codex_hook_owner(&mut store, packet)?;
                if let Some(owner) = &owner {
                    let native = crate::host::codex_lifecycle_id(packet)?;
                    crate::handoff::note_mailbox(
                        &store.db,
                        crate::handoff::Provider::Codex,
                        native,
                        owner,
                    )?;
                }
                return restore_context(
                    &store,
                    owner.as_deref(),
                    crate::handoff::Provider::Codex,
                    packet,
                );
            }
            let mailbox = dir.current(
                &mut store,
                cli.session.as_deref(),
                name.as_deref(),
                true,
                packet.as_ref(),
            )?;
            wake::recover(&mut store, &mailbox.id)?;
            if hook {
                if let Some(id) = packet.as_ref().and_then(|v| v["session_id"].as_str()) {
                    crate::handoff::note_mailbox(
                        &store.db,
                        crate::handoff::Provider::Claude,
                        id,
                        &mailbox.id,
                    )?;
                }
                return restore_context(
                    &store,
                    Some(&mailbox.id),
                    crate::handoff::Provider::Claude,
                    packet.as_ref().unwrap(),
                );
            }
            let mut record = mailbox.record();
            if mailbox.provider == "generic" {
                record["use_session"] = json!(format!("export DM_SESSION_ID={}", mailbox.id));
            }
            record
        }
        Action::List => match me(&mut store) {
            Ok(me) => dir.listing(&store, Some(&me), cli.all)?,
            Err(err)
                if cli.session.is_none()
                    && std::env::var_os("DM_SESSION_ID").is_none()
                    && err
                        .downcast_ref::<Fault>()
                        .is_some_and(|f| f.code == "unknown_sender") =>
            {
                let mut list = dir.listing(&store, None, cli.all)?;
                if let Some(warnings) = list["warnings"].as_array_mut() {
                    warnings.push(json!(format!("Your session is unverified: {err}. Run dm connect --name NAME to get a mailbox ID.")));
                }
                list
            }
            Err(err) => return Err(err),
        },
        Action::Send(args) => {
            let me = me(&mut store)?;
            send(&mut store, &dir, &me, cli.all, "send", args, None)?
        }
        Action::Ask { message, wait } => {
            let me = me(&mut store)?;
            send(&mut store, &dir, &me, cli.all, "ask", message, wait)?
        }
        Action::Reply {
            body,
            to_message,
            request_id,
        } => {
            let me = me(&mut store)?;
            let body = read(body)?;
            let draft = Draft {
                kind: "reply",
                sender: &me.id,
                selector: to_message.as_deref(),
                body: &body,
                key: request_id.as_deref(),
                conversation: None,
            };
            let msg = store.append(&draft, None)?;
            wake::dispatch(&mut store, &msg.id)?.record()
        }
        Action::Inbox {
            wait,
            after,
            pending,
            context,
            limit,
            timeout,
        } => {
            let me = me(&mut store)?;
            if context {
                let start = after.unwrap_or(0);
                let result = store.context(&me.id, start, limit)?;
                output::write(&result, cli.json)?;
                return store.acknowledge_context(
                    &me.id,
                    start,
                    result["next_cursor"].as_i64().unwrap_or(start),
                );
            }
            let start = after.or(wait.then_some(me.cursor));
            let check = || {
                let (messages, cursor) = store.inbox(&me.id, start, limit, pending)?;
                Ok((!wait || !messages.is_empty()).then_some((messages, cursor)))
            };
            let (messages, cursor) = if wait {
                events::wait(&store.path, timeout, check)?.ok_or_else(|| {
                    Fault::new("wait_timeout", "Timed out waiting for an incoming message")
                })?
            } else {
                check()?.context("Could not read inbox")?
            };
            output::write(&json!({"messages":messages,"next_cursor":cursor}), cli.json)?;
            if wait && after.is_none() && !pending {
                store.acknowledge(&me.id, cursor)?;
            }
            return Ok(());
        }
    };
    output::write(&result, cli.json)
}
