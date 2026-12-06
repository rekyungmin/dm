use clap::{Args, Parser, Subcommand};
use std::ffi::OsString;
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "dm",
    version,
    about = "Message local agents and continue a conversation in Claude or Codex",
    after_help = "Find a session: dm list\nAsk a peer:     dm ask reviewer 'Ready?' --wait 2m\nHand off work:  dm switch codex\nContinue here:  dm resume"
)]
pub struct Cli {
    #[arg(long, global = true, help = "Print one JSON document")]
    pub json: bool,
    #[arg(
        long,
        global = true,
        value_name = "ID",
        help = "Use this mailbox for messaging (default: DM_SESSION_ID or the current host)"
    )]
    pub session: Option<String>,
    #[arg(
        long,
        global = true,
        help = "Include other projects when finding messaging peers"
    )]
    pub all: bool,
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand)]
pub enum Command {
    #[command(flatten)]
    Mailbox(Action),
    #[command(
        about = "Continue this conversation in Claude or Codex",
        after_help = "From Claude: ! dm switch codex\nFrom a terminal: dm switch claude --from 'Login tests' --task 'Run the failing test'"
    )]
    Switch {
        #[arg(
            value_enum,
            value_name = "AGENT",
            help = "Receiving agent (default: the other provider)"
        )]
        to: Option<crate::handoff::Provider>,
        #[arg(
            long,
            value_name = "SOURCE",
            help = "Choose a provider, exact title, last request or provider/ID"
        )]
        from: Option<String>,
        #[arg(
            long,
            value_name = "TEXT",
            help = "Give the receiving agent its next task"
        )]
        task: Option<String>,
    },
    #[command(
        about = "Take over a saved conversation in this agent session",
        after_help = "In the receiving CLI: ! dm resume\nIn an agent tool call: dm resume --context --json"
    )]
    Resume {
        #[arg(
            long,
            value_name = "SOURCE",
            conflicts_with = "ticket",
            help = "Choose a provider, exact title, last request or provider/ID"
        )]
        from: Option<String>,
        #[arg(
            long,
            help = "Read the restored context directly in the current model turn"
        )]
        context: bool,
        #[arg(long, requires = "context", hide = true)]
        ticket: Option<String>,
    },
    #[command(about = "Install this dm executable and configure local agent integrations")]
    Install(crate::install::Options),
}

#[derive(Subcommand)]
pub enum Action {
    #[command(about = "Find peers in this project (the default command)")]
    List,
    #[command(about = "Register this session and print its stable mailbox ID")]
    Connect {
        #[arg(long)]
        name: Option<String>,
        #[arg(long, hide = true)]
        hook: bool,
        #[arg(long, hide = true, conflicts_with = "hook")]
        codex_hook: bool,
    },
    #[command(about = "Run a program with its own mailbox")]
    Run {
        #[arg(long, conflicts_with = "resume")]
        name: Option<String>,
        #[arg(long, value_name = "ID")]
        resume: Option<String>,
        #[arg(last=true, required=true, num_args=1.., value_name="PROGRAM [ARG...]")]
        program: Vec<OsString>,
    },
    #[command(about = "Send a question and optionally wait for its direct reply")]
    Ask {
        #[command(flatten)]
        message: Outgoing,
        #[arg(long, value_parser=duration, value_name="DURATION")]
        wait: Option<Duration>,
    },
    #[command(about = "Send a message")]
    Send(Outgoing),
    #[command(about = "Reply to a received message (defaults to the only unanswered question)")]
    Reply {
        #[arg(value_name = "TEXT", help = "Message text, or - for standard input")]
        body: String,
        #[arg(long, value_name = "ID")]
        to_message: Option<String>,
        #[arg(long, value_name = "KEY")]
        request_id: Option<String>,
    },
    #[command(visible_alias = "receive", about = "Read incoming messages in order")]
    Inbox {
        #[arg(
            long,
            help = "Wait for new messages and advance the read position after output"
        )]
        wait: bool,
        #[arg(long, value_name="CURSOR", value_parser=clap::value_parser!(i64).range(0..), help="Read after this cursor without changing the saved position")]
        after: Option<i64>,
        #[arg(long)]
        pending: bool,
        #[arg(long, conflicts_with_all=["wait","pending"], help="Recover unread mail and unanswered questions in both directions")]
        context: bool,
        #[arg(long, default_value_t=50, value_parser=clap::value_parser!(i64).range(1..))]
        limit: i64,
        #[arg(long, requires="wait", value_parser=duration)]
        timeout: Option<Duration>,
    },
    #[command(about = "Read a message and its direct reply")]
    Status { id: String },
    #[command(about = "Wait for direct replies to all specified messages")]
    Wait {
        #[arg(required=true, num_args=1..)]
        ids: Vec<String>,
        #[arg(long, default_value="2m", value_parser=duration)]
        timeout: Duration,
    },
    #[command(about = "Show message counts and actual SQLite file sizes")]
    Storage,
    #[command(about = "Immediately remove expired bodies, receipts and missing routes")]
    Cleanup {
        #[arg(long, help = "Preview without changing any state files")]
        dry_run: bool,
    },
}

#[derive(Args)]
pub struct Outgoing {
    #[arg(help = "Mailbox ID, name, provider or provider:name")]
    pub target: String,
    #[arg(value_name = "TEXT", help = "Message text, or - for standard input")]
    pub body: String,
    #[arg(long = "in", value_name = "CONVERSATION")]
    pub conversation: Option<String>,
    #[arg(long, value_name = "KEY")]
    pub request_id: Option<String>,
}

fn duration(value: &str) -> Result<Duration, String> {
    let value = if value.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        format!("{value}s")
    } else {
        value.to_owned()
    };
    humantime::parse_duration(&value).map_err(|err| err.to_string())
}
