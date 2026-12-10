//! `aftersight` command-line client.
//!
//! # Purpose
//!
//! Talk to the daemon over the Unix socket. `token create` asks the daemon for a
//! bearer. The daemon accepts that request when the peer uid matches.
//!
//! # Invariants
//!
//! - The bearer is printed once, to stdout.
//! - The socket path may come from `AFTERSIGHT_SOCKET`. A token may not.
//!
//! # Must never
//!
//! - Write a token to a file, an environment variable, argv, or a log line.
//! - Read `secrets.db` or the keychain.

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;

use aftersight_api::{create_token_local, default_socket_path};
use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(name = "aftersight")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Create a bearer token. The secret is printed once.
    Token {
        #[command(subcommand)]
        action: TokenAction,
    },
}

#[derive(Debug, Subcommand)]
enum TokenAction {
    /// Ask the daemon for a new token.
    Create {
        /// Label stored with the token. Not a secret.
        #[arg(long)]
        name: String,
        /// `read`, `control`, or `admin`.
        #[arg(long, value_parser = ["read", "control", "admin"])]
        scope: String,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => {
            let _ = err.print();
            return ExitCode::from(2);
        }
    };
    match create(cli).await {
        Ok(token) => {
            println!("{token}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("{err}");
            ExitCode::from(1)
        }
    }
}

async fn create(cli: Cli) -> Result<String, aftersight_core::CoreError> {
    let Command::Token { action: TokenAction::Create { name, scope } } = cli.command;
    let socket = socket_path()?;
    create_token_local(&socket, &name, &scope).await
}

fn socket_path() -> Result<PathBuf, aftersight_core::CoreError> {
    match std::env::var_os("AFTERSIGHT_SOCKET") {
        Some(path) if !path.is_empty() => Ok(PathBuf::from(path)),
        _ => default_socket_path(),
    }
}

#[cfg(test)]
mod tests {
    use super::Cli;
    use clap::Parser;

    #[test]
    fn token_create_takes_a_name_and_a_scope_and_not_a_token() {
        let cli = Cli::try_parse_from([
            "aftersight",
            "token",
            "create",
            "--name",
            "agent",
            "--scope",
            "read",
        ])
        .expect("parse");
        match cli.command {
            super::Command::Token { action: super::TokenAction::Create { name, scope } } => {
                assert_eq!(name, "agent");
                assert_eq!(scope, "read");
            }
        }
        assert!(Cli::try_parse_from([
            "aftersight",
            "token",
            "create",
            "--name",
            "agent",
            "--scope",
            "read",
            "--token",
            "as_read_1_secret",
        ])
        .is_err());
    }
}
