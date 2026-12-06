mod app;
mod cli;
mod directory;
mod events;
mod handoff;
mod host;
mod identity;
mod install;
mod model;
mod output;
mod runner;
mod store;
mod wake;

use clap::Parser;
use std::io::{self, Write};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args = match cli::Cli::try_parse() {
        Ok(args) => args,
        Err(err) => {
            let json = std::env::args_os()
                .skip(1)
                .take_while(|s| s != "--")
                .any(|s| s == "--json");
            if json && err.use_stderr() {
                let _ = writeln!(
                    io::stdout().lock(),
                    "{}",
                    serde_json::json!({"error":{"code":"usage_error","message":err.to_string()}})
                );
                return ExitCode::from(2);
            }
            err.exit()
        }
    };
    let json = args.json;
    match app::execute(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            output::error(&err, json);
            ExitCode::FAILURE
        }
    }
}
