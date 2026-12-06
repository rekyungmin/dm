use crate::model::Fault;
use anyhow::Result;
use serde_json::{Value, json};
use std::io::{self, Write};

fn s<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or("")
}

fn human(w: &mut impl Write, v: &Value) -> io::Result<()> {
    if let Some(action) = v["open_command"]
        .as_str()
        .or_else(|| v["open_hint"].as_str())
    {
        writeln!(
            w,
            "{} → {} · {}\n{}\n{}",
            s(&v["from"], "provider"),
            s(&v["to"], "provider"),
            s(v, "status"),
            s(v, "cwd"),
            action
        )?;
    } else if v["source"] == "dm-handoff-context" {
        serde_json::to_writer_pretty(&mut *w, v)?;
        writeln!(w)?;
    } else if let Some(sessions) = v["sessions"].as_array() {
        if sessions.is_empty() {
            writeln!(
                w,
                "No peers in this project. Use dm list --all to see other projects."
            )?;
        }
        for m in sessions {
            writeln!(
                w,
                "{}:{}  {}  {}\n  {}",
                s(m, "provider"),
                s(m, "name"),
                s(m, "cwd"),
                s(m, "state"),
                s(m, "address")
            )?;
        }
        for warning in v["warnings"].as_array().into_iter().flatten() {
            writeln!(w, "{}", warning.as_str().unwrap_or_default())?;
        }
    } else if let Some(messages) = v["messages"].as_array() {
        if messages.is_empty() {
            writeln!(w, "No incoming messages.")?;
        }
        for m in messages {
            let outgoing = m["direction"] == "outgoing";
            writeln!(
                w,
                "{} {} {}  {}\n{}",
                s(m, "kind"),
                if outgoing { "to" } else { "from" },
                s(m, if outgoing { "recipient" } else { "sender" }),
                s(m, "id"),
                m["body"].as_str().unwrap_or("[body expired]")
            )?;
        }
    } else if let Some(questions) = v["questions"].as_array() {
        for question in questions {
            human(w, question)?
        }
    } else if v.get("delivery").is_some() {
        writeln!(
            w,
            "{} {}  {} → {}  {}",
            s(v, "delivery"),
            s(v, "kind"),
            s(v, "sender"),
            s(v, "recipient"),
            s(v, "id")
        )?;
        if !v["reply"].is_null() {
            writeln!(
                w,
                "Reply {}\n{}",
                s(&v["reply"], "id"),
                v["reply"]["body"].as_str().unwrap_or("[body expired]")
            )?;
        }
        if !s(v, "notify_error").is_empty() {
            writeln!(
                w,
                "Host notification {} · {}",
                s(v, "notify_state"),
                s(v, "notify_error")
            )?;
        } else if v["notify_state"] == "queued" {
            writeln!(w, "Queued on Codex for the next session resume")?;
        }
    } else if v.get("address").is_some() {
        writeln!(w, "{}  {}", s(v, "name"), s(v, "address"))?;
        if let Some(command) = v["use_session"].as_str() {
            writeln!(w, "{command}")?;
        }
    } else if let Some(path) = v["installed"].as_str() {
        writeln!(w, "{path}")?;
    } else if v.get("database_bytes").is_some() {
        writeln!(
            w,
            "{}\n{} messages ({} replies), {} body bytes\nSQLite {} bytes, WAL {} bytes, shared memory {} bytes",
            s(v, "path"),
            v["messages"],
            v["replies"],
            v["body_bytes"],
            v["database_bytes"],
            v["wal_bytes"],
            v["shared_memory_bytes"]
        )?;
        if v["handoffs"].as_i64().unwrap_or(0) > 0 {
            writeln!(
                w,
                "{} handoff links, {} cached context bytes",
                v["handoffs"], v["handoff_context_bytes"]
            )?;
        }
    } else if v.get("dry_run").is_some() {
        writeln!(
            w,
            "{} · {} bodies ({} bytes), {} receipts, {} routes",
            if v["dry_run"] == true {
                "Preview"
            } else {
                "Cleaned"
            },
            v["bodies"],
            v["body_bytes"],
            v["receipts"],
            v["registrations"]
        )?;
        if v["review_count"].as_i64().unwrap_or(0) > 0 {
            writeln!(w, "Unresolved for at least 90 days: {}", v["review_ids"])?;
        }
        if v["handoff_contexts"].as_i64().unwrap_or(0) > 0 {
            writeln!(w, "{} expired handoff contexts", v["handoff_contexts"])?;
        }
    } else {
        writeln!(w, "{v}")?;
    }
    Ok(())
}

pub fn write(value: &Value, json: bool) -> Result<()> {
    let mut stdout = io::stdout().lock();
    if json {
        serde_json::to_writer(&mut stdout, value)?;
        writeln!(stdout)?;
    } else {
        human(&mut stdout, value)?;
    }
    Ok(stdout.flush()?)
}

pub fn error(err: &anyhow::Error, as_json: bool) {
    let fault = err.downcast_ref::<Fault>();
    let mut value = fault.map_or_else(|| json!({}), |f| f.details.clone());
    value["code"] = json!(fault.map_or("runtime_error", |f| f.code));
    value["message"] = json!(format!("{err:#}"));
    if as_json {
        let _ = write(&json!({"error":value}), true);
    } else {
        let mut stderr = io::stderr().lock();
        let _ = writeln!(stderr, "{}", s(&value, "message"));
        for candidate in value["candidates"].as_array().into_iter().flatten() {
            let _ = writeln!(
                stderr,
                "  {}",
                candidate
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!(
                        "{}  {}  {}",
                        s(candidate, "address"),
                        s(candidate, "name"),
                        s(candidate, "cwd")
                    ))
            );
        }
        for q in value["questions"].as_array().into_iter().flatten() {
            let _ = human(&mut stderr, q);
        }
        if let Some(command) = value["open_command"]
            .as_str()
            .or_else(|| value["open_hint"].as_str())
        {
            let _ = writeln!(stderr, "{}\n{}", s(&value, "cwd"), command);
        }
    }
}
