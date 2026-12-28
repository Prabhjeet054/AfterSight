//! `aftersight` command-line client.
//!
//! # Purpose
//!
//! Control and query the daemon over its Unix socket: status, start, stop,
//! restart, pause, resume, reindex, forget, search, tokens, doctor, MCP, and export.
//! Commands, `--json` shapes, and exit codes are documented in `docs/CLI.md`.
//!
//! # Invariants
//!
//! - The daemon is reached only through the Unix socket (`AFTERSIGHT_SOCKET`
//!   or `<runtime dir>/aftersight.sock`, `api.sock` on Linux), never TCP.
//! - The bearer is `AFTERSIGHT_TOKEN`, or the CLI session the daemon returns to
//!   a same-uid peer (ADR 0016). A token is never accepted on argv.
//! - `token create` prints the bearer once, to stdout.
//! - Captured text printed to a terminal has control characters replaced.
//! - Exit codes: 0 ok, 1 error, 2 usage, 3 daemon unavailable, 4 permission,
//!   5 feature disabled or not configured.
//!
//! # Must never
//!
//! - Write a token to a file, an environment variable, argv, or a log line.
//! - Read `secrets.db` or the keychain.
//! - Delete data without an explicit confirmation (`forget`), or at all (`doctor --repair`).

#![forbid(unsafe_code)]

mod auth;
mod cli;
mod cloud;
mod commands;
mod doctor;
mod exit;
mod export;
mod mcp;
mod output;
mod private_fs;
mod service;
mod term;
mod time;
mod unlock;
mod v2;

use std::process::ExitCode;

use clap::Parser;

use crate::cli::{Cli, Command};
use crate::exit::{Exit, Failure};
use crate::service::Action;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    quiet_on_closed_stdout();
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => {
            let _ = err.print();
            let code = if err.use_stderr() { Exit::Usage } else { Exit::Ok };
            return ExitCode::from(code.code());
        }
    };
    let json = cli.json;
    match run(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            report(&failure, json);
            ExitCode::from(failure.exit.code())
        }
    }
}

async fn run(cli: Cli) -> Result<(), Failure> {
    let json = cli.json;
    match cli.command {
        Command::Status => commands::status(json).await,
        Command::Start => service::run(Action::Start, json).await,
        Command::Stop => service::run(Action::Stop, json).await,
        Command::Restart => service::run(Action::Restart, json).await,
        Command::Pause { minutes } => commands::pause(minutes, json).await,
        Command::Resume => commands::resume(json).await,
        Command::Reindex => commands::reindex(json).await,
        Command::Forget(args) => commands::forget(args, json).await,
        Command::Search(args) => commands::search(args, json).await,
        Command::Token { action } => commands::token(action, json).await,
        Command::Doctor(args) => doctor::run(args, json).await,
        Command::Mcp => commands::mcp().await,
        Command::Unlock(args) => unlock::run(&args, json).await,
        Command::Export(args) => export::run(args, json).await,
        Command::Audio { action } => v2::audio(action, json).await,
        Command::Meetings { action } => v2::meetings(action, json).await,
        Command::Transcripts { action: crate::cli::TranscriptAction::Search(args) } => {
            v2::transcripts(args, json).await
        }
        Command::Models { action } => v2::models(action, json).await,
        Command::Index { action } => v2::index(action, json).await,
        Command::Ask(args) => v2::ask(args, json).await,
        Command::Speakers { action } => v2::speakers(action, json).await,
        Command::Cloud { action } => cloud::run(action, json).await,
    }
}

fn report(failure: &Failure, json: bool) {
    if json {
        if let Ok(line) = serde_json::to_string(&output::Error::from_failure(failure)) {
            eprintln!("{line}");
            return;
        }
    }
    match &failure.code {
        Some(code) => eprintln!("error: {} ({code})", failure.message),
        None => eprintln!("error: {}", failure.message),
    }
    if let Some(fix) = failure.fix {
        eprintln!("  fix: {fix}");
    }
}

/// `aftersight status | head` closes stdout early; `println!` then panics
/// with a broken pipe. Exit as a program killed by SIGPIPE would (128 + 13),
/// silently, and leave every other panic to the default hook.
fn quiet_on_closed_stdout() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = info
            .payload()
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| info.payload().downcast_ref::<&str>().copied())
            .unwrap_or("");
        if message.starts_with("failed printing to stdout")
            && message.to_ascii_lowercase().contains("broken pipe")
        {
            std::process::exit(141);
        }
        default(info);
    }));
}
