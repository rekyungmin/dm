use super::{Provider, Session, choice_label as printable, native_id};
use crate::model::Fault;
use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use std::io::{self, IsTerminal, Write};
use std::path::Path;

fn row(s: &Session) -> Value {
    json!({"address":format!("{}/{}",s.provider,s.id),"name":printable(&s.title),"cwd":s.cwd,
        "last_request":printable(&s.preview),"updated":s.updated})
}

fn last_active(updated: i64) -> String {
    let elapsed = (crate::model::now() / 1_000_000_000)
        .saturating_sub(updated)
        .max(0);
    match elapsed {
        0..60 => "just now".into(),
        60..3600 => format!("{}m ago", elapsed / 60),
        3600..86400 => format!("{}h ago", elapsed / 3600),
        _ => format!("{}d ago", elapsed / 86400),
    }
}

pub(super) fn choose(
    provider: Option<Provider>,
    selector: Option<&str>,
    interactive: bool,
    cwd: &Path,
    receiving: bool,
) -> Result<Session> {
    let (provider, selector) = source_filter(provider, selector)?;
    ensure!(selector != Some(""), "The source selector is empty");
    if let Some((name, id)) = selector.and_then(|s| s.split_once('/'))
        && let Some(host) = match name {
            "claude" => Some(Provider::Claude),
            "codex" => Some(Provider::Codex),
            _ => None,
        }
    {
        ensure!(
            provider.is_none_or(|p| p == host),
            "The source and destination must use different providers"
        );
        ensure!(native_id(id), "Invalid native source ID");
        return host.lookup(id);
    }
    if let (Some(host), Some(id)) = (provider, selector)
        && uuid::Uuid::try_parse(id).is_ok()
    {
        return host.lookup(id);
    }
    let mut sessions = Vec::new();
    let mut warnings = Vec::new();
    if receiving
        && selector.is_none()
        && let Some(source) = provider
    {
        sessions = source.in_directory(cwd)?;
        if sessions.len() == 1 {
            return Ok(sessions.remove(0));
        }
    }
    if sessions.is_empty() {
        for host in [Provider::Claude, Provider::Codex]
            .into_iter()
            .filter(|p| provider.is_none_or(|wanted| wanted == *p))
        {
            match selector.map_or_else(|| host.list(), |name| host.named(name)) {
                Ok(rows) => sessions.extend(rows),
                Err(err) if provider.is_none() => warnings.push(format!("{host}: {err:#}")),
                Err(err) => return Err(err),
            }
        }
    }
    if selector.is_some() && sessions.len() == 1 && warnings.is_empty() {
        return Ok(sessions.remove(0));
    }
    sessions.sort_by(|a, b| {
        let priority = |s: &Session| {
            (
                s.cwd != cwd,
                !cwd.starts_with(&s.cwd),
                std::cmp::Reverse(s.updated),
            )
        };
        priority(a).cmp(&priority(b)).then_with(|| a.id.cmp(&b.id))
    });
    if sessions.is_empty() {
        return Err(Fault::new("source_not_found","No matching saved conversation. Check the source profile or use --from provider/session-id.")
            .with(json!({"warnings":warnings})).into());
    }
    if !interactive || !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        return Err(Fault::new(
            "source_required",
            "Choose a source conversation with --from TITLE or --from provider/session-id.",
        )
        .with(
            json!({"candidates":sessions.iter().map(row).collect::<Vec<_>>(),"warnings":warnings}),
        )
        .into());
    }
    for (index, session) in sessions.iter().enumerate() {
        eprintln!(
            "  {}. {} · {} · {}\n     {}  ({})",
            index + 1,
            session.provider,
            printable(&session.title),
            printable(&session.cwd.to_string_lossy()),
            printable(&session.preview),
            last_active(session.updated)
        );
    }
    eprint!("Choose a conversation (Enter to cancel): ");
    io::stderr().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    if line.trim().is_empty() {
        bail!("Handoff cancelled")
    }
    let index: usize = line.trim().parse()?;
    ensure!(
        (1..=sessions.len()).contains(&index),
        "Choose a listed conversation"
    );
    Ok(sessions.swap_remove(index - 1))
}

pub(super) fn source_filter(
    provider: Option<Provider>,
    selector: Option<&str>,
) -> Result<(Option<Provider>, Option<&str>)> {
    let selector = selector.map(str::trim);
    let source = match selector {
        Some("claude") => Provider::Claude,
        Some("codex") => Provider::Codex,
        _ => return Ok((provider, selector)),
    };
    ensure!(
        provider.is_none_or(|expected| expected == source),
        "Choose the other provider as the source"
    );
    Ok((Some(source), None))
}
