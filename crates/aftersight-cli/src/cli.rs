//! The clap command tree. No argument takes a token.

use std::path::PathBuf;

use clap::{ArgGroup, Args, Parser, Subcommand};

use crate::time::{parse_duration, parse_minutes, parse_timestamp};

const AFTER_HELP: &str = "\
Authentication:
  The CLI uses AFTERSIGHT_TOKEN when it is set. Otherwise it asks the daemon for
  its CLI session over the Unix socket; the daemon checks that you are the same
  user. Tokens are never accepted as arguments.

Environment:
  AFTERSIGHT_TOKEN   bearer to use instead of the CLI session
  AFTERSIGHT_SOCKET  daemon socket path

Exit codes:
  0 ok, 1 error, 2 usage, 3 daemon unavailable, 4 permission, 5 feature disabled";

#[derive(Debug, Parser)]
#[command(name = "aftersight", version, about = "Control and query the Aftersight daemon.", after_help = AFTER_HELP)]
pub struct Cli {
    /// Print one JSON object on stdout (errors go to stderr as JSON). See docs/CLI.md.
    #[arg(long, global = true)]
    pub json: bool,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Health, state, reasons, and the age of the last frame.
    Status,
    /// Start the daemon (launchd on macOS, the systemd user service on Linux).
    Start,
    /// Stop the daemon (launchd on macOS, the systemd user service on Linux).
    Stop,
    /// Restart the daemon (launchd on macOS, the systemd user service on Linux).
    Restart,
    /// Pause capture, until resume or for N minutes.
    Pause {
        /// Resume automatically after this many minutes (1 to 10080).
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=10_080))]
        minutes: Option<u32>,
    },
    /// Resume capture.
    Resume,
    /// Drop the semantic index and rebuild it in the background. Captured
    /// text is kept; search uses keywords only until vectors exist again.
    Reindex,
    /// Permanently delete frames from a time window.
    Forget(ForgetArgs),
    /// Search captured text.
    Search(SearchArgs),
    /// Create, list, and revoke API tokens.
    Token {
        #[command(subcommand)]
        action: TokenAction,
    },
    /// Check permissions, keychain, database, disk, socket, settings, and the audit chain.
    Doctor(DoctorArgs),
    /// Start the MCP server on stdio.
    Mcp,
    /// Linux passphrase mode: type the passphrase the daemon is waiting for.
    /// It is read from the terminal with echo off, never from arguments or
    /// the environment, and never remembered.
    Unlock(UnlockArgs),
    /// Write a decrypted, unencrypted copy of a time range to a directory.
    Export(ExportArgs),
    /// Audio capture: status, enable, disable, mute, unmute.
    Audio {
        #[command(subcommand)]
        action: AudioAction,
    },
    /// Meetings and their transcripts.
    Meetings {
        #[command(subcommand)]
        action: MeetingsAction,
    },
    /// Search transcripts.
    Transcripts {
        #[command(subcommand)]
        action: TranscriptAction,
    },
    /// Signed on-device models.
    Models {
        #[command(subcommand)]
        action: ModelsAction,
    },
    /// The semantic index.
    Index {
        #[command(subcommand)]
        action: IndexAction,
    },
    /// Ask the local model. The question is an argument unless `--stdin` is set.
    Ask(AskArgs),
    /// Speaker names.
    Speakers {
        #[command(subcommand)]
        action: SpeakersAction,
    },
    /// Cloud chat providers (opt-in). Add one and choose its model in the
    /// desktop app; the key can be set here.
    Cloud {
        #[command(subcommand)]
        action: CloudAction,
    },
}

#[derive(Debug, Subcommand)]
pub enum CloudAction {
    /// Configured providers: kind, model, whether a key is stored.
    Providers,
    /// Store a provider's API key. The daemon checks it with the provider's
    /// model list first. The key is read from the terminal with echo off,
    /// or with `--stdin` from one line of stdin; never from an argument or
    /// the environment.
    SetKey(CloudSetKeyArgs),
}

#[derive(Debug, Args)]
pub struct CloudSetKeyArgs {
    /// Provider id from `aftersight cloud providers`. May be left out when
    /// exactly one provider is configured.
    #[arg(long, value_parser = clap::value_parser!(i64).range(1..))]
    pub provider: Option<i64>,
    /// Read the key from one line of stdin instead of the terminal.
    #[arg(long)]
    pub stdin: bool,
}

#[derive(Debug, Subcommand)]
pub enum AudioAction {
    /// Whether audio is on, muted, and in a meeting.
    Status,
    /// Turn audio on. Refuses until the desktop consent flow has been completed.
    Enable,
    /// Turn audio off.
    Disable,
    /// Mute audio, optionally for N minutes (1 to 1440).
    Mute {
        /// Unmute after this many minutes.
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=1440))]
        minutes: Option<u32>,
    },
    /// Unmute audio.
    Unmute,
}

#[derive(Debug, Subcommand)]
pub enum MeetingsAction {
    /// Meetings newest first.
    List {
        /// Only meetings that overlap this recent window, such as 7d.
        #[arg(long, value_parser = parse_duration)]
        since: Option<i64>,
    },
    /// One meeting and its scrubbed transcript.
    Show {
        /// Meeting id.
        #[arg(value_parser = clap::value_parser!(i64).range(1..))]
        id: i64,
    },
    /// Permanently delete one meeting and its transcript.
    Forget {
        /// Meeting id.
        #[arg(value_parser = clap::value_parser!(i64).range(1..))]
        id: i64,
        /// Do not ask for confirmation.
        #[arg(long)]
        yes: bool,
    },
    /// Start a meeting by hand.
    Start,
    /// Stop the meeting in progress.
    Stop,
}

#[derive(Debug, Subcommand)]
pub enum TranscriptAction {
    /// Search scrubbed transcripts.
    Search(TranscriptArgs),
}

#[derive(Debug, Args)]
pub struct TranscriptArgs {
    /// Words to find.
    pub query: String,
    /// Speaker id from `aftersight speakers list`.
    #[arg(long, value_parser = clap::value_parser!(i64).range(1..))]
    pub speaker: Option<i64>,
    /// Only speech newer than this, such as 2h.
    #[arg(long, value_parser = parse_duration)]
    pub since: Option<i64>,
}

#[derive(Debug, Subcommand)]
pub enum ModelsAction {
    /// The signed manifest and what is installed.
    List,
    /// Download and verify one model. Progress is on stderr.
    Install {
        /// Model id from `aftersight models list`.
        id: String,
    },
    /// Delete one installed model.
    Remove {
        /// Model id.
        id: String,
    },
    /// Hash every installed model again.
    Verify,
}

#[derive(Debug, Subcommand)]
pub enum IndexAction {
    /// How far the semantic index is.
    Status,
    /// Drop every vector and rebuild. Captured text is kept.
    Rebuild {
        /// Do not ask for confirmation.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Args)]
pub struct AskArgs {
    /// The question. It is visible in the process list. Use `--stdin` to avoid that.
    pub question: Option<String>,
    /// Read the question from stdin instead of an argument.
    #[arg(long)]
    pub stdin: bool,
    /// Limit retrieval to this recent window, such as 7d.
    #[arg(long, value_parser = parse_duration)]
    pub since: Option<i64>,
}

#[derive(Debug, Subcommand)]
pub enum SpeakersAction {
    /// Every speaker.
    List,
    /// Give a speaker a name.
    Rename {
        /// Speaker id.
        #[arg(value_parser = clap::value_parser!(i64).range(1..))]
        id: i64,
        /// The name to store.
        label: String,
    },
    /// Move one speaker's turns into another, then delete the first.
    Merge {
        /// The speaker that stays.
        #[arg(value_parser = clap::value_parser!(i64).range(1..))]
        keep: i64,
        /// The speaker that is deleted.
        #[arg(value_parser = clap::value_parser!(i64).range(1..))]
        merge: i64,
        /// Do not ask for confirmation.
        #[arg(long)]
        yes: bool,
    },
    /// Delete a speaker.
    Delete {
        /// Speaker id.
        #[arg(value_parser = clap::value_parser!(i64).range(1..))]
        id: i64,
        /// Do not ask for confirmation.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Args)]
#[command(group(ArgGroup::new("window").required(true).args(["last", "from"])))]
pub struct ForgetArgs {
    /// The last N minutes, such as 15m or 2h (at most 24h).
    #[arg(long, value_parser = parse_minutes, conflicts_with_all = ["from", "to"])]
    pub last: Option<u32>,
    /// Start of the range: RFC 3339, Unix milliseconds, `now`, or `2h ago`.
    #[arg(long, value_parser = parse_timestamp, requires = "to")]
    pub from: Option<i64>,
    /// End of the range, inclusive.
    #[arg(long, value_parser = parse_timestamp, requires = "from")]
    pub to: Option<i64>,
    /// Do not ask for confirmation.
    #[arg(long)]
    pub yes: bool,
}

#[derive(Debug, Args)]
pub struct SearchArgs {
    /// Words to find.
    pub query: String,
    /// Only this app (bundle id).
    #[arg(long)]
    pub app: Option<String>,
    /// Only frames newer than this, such as 2h or 7d.
    #[arg(long, value_parser = parse_duration)]
    pub since: Option<i64>,
    /// Hits per page (1 to 200).
    #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=200))]
    pub limit: u32,
    /// Cursor from a previous page (`next` in --json output).
    #[arg(long)]
    pub cursor: Option<String>,
    /// `keyword`, `semantic`, or `hybrid`.
    #[arg(long, value_parser = search_mode)]
    pub mode: Option<String>,
    /// `screen`, `audio`, or `screen,audio`. The default is screen.
    #[arg(long, value_parser = search_sources)]
    pub sources: Option<String>,
}

fn search_mode(text: &str) -> Result<String, String> {
    match text {
        "keyword" | "semantic" | "hybrid" => Ok(text.to_owned()),
        _ => Err("mode is keyword, semantic, or hybrid".to_owned()),
    }
}

fn search_sources(text: &str) -> Result<String, String> {
    let mut parts: Vec<&str> =
        text.split(',').map(str::trim).filter(|part| !part.is_empty()).collect();
    parts.sort_unstable();
    parts.dedup();
    if parts.is_empty() || parts.iter().any(|part| *part != "audio" && *part != "screen") {
        return Err("sources is screen, audio, or screen,audio".to_owned());
    }
    Ok(parts.join(","))
}

#[derive(Debug, Subcommand)]
pub enum TokenAction {
    /// Create a token. The secret is printed once.
    Create {
        /// Label stored with the token. Not a secret.
        #[arg(long)]
        name: String,
        /// `read`, `control`, `admin`, or scopes joined by commas, such as
        /// `read,read_audio`. Only a token created with `read_audio` can read
        /// transcripts and meetings; give one to an MCP client only if it
        /// should see what was said.
        #[arg(long)]
        scope: String,
    },
    /// List tokens that have not been revoked. Secrets are not shown.
    List,
    /// Revoke a token by id.
    Revoke {
        /// Token id from `aftersight token list`.
        #[arg(value_parser = clap::value_parser!(i64).range(1..))]
        id: i64,
    },
}

#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Offer fixes that change permissions or restart the daemon. Never deletes data.
    #[arg(long)]
    pub repair: bool,
    /// With --repair, apply every offered fix without asking.
    #[arg(long, requires = "repair")]
    pub yes: bool,
}

#[derive(Debug, Args)]
pub struct ExportArgs {
    /// Start of the range: RFC 3339, Unix milliseconds, `now`, or `2h ago`.
    #[arg(long, value_parser = parse_timestamp)]
    pub from: i64,
    /// End of the range, inclusive.
    #[arg(long, value_parser = parse_timestamp)]
    pub to: i64,
    /// Directory to create. It must not exist, or must be empty.
    #[arg(long)]
    pub out: PathBuf,
    /// Also write decrypted audio (Ogg/Opus). The files are not encrypted.
    /// Vectors and speaker embeddings are never exported.
    #[arg(long)]
    pub include_audio: bool,
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory, Parser};

    use super::{Cli, Command, TokenAction};

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("aftersight").chain(args.iter().copied()))
    }

    #[test]
    fn a_cloud_key_is_never_an_argument() {
        assert!(parse(&["cloud", "set-key", "--stdin"]).is_ok());
        assert!(parse(&["cloud", "set-key", "--provider", "2", "--stdin"]).is_ok());
        assert!(parse(&["cloud", "set-key", "--key", "abcdefgh123"]).is_err());
        assert!(parse(&["cloud", "set-key", "abcdefgh123"]).is_err());
        assert!(parse(&["cloud", "set-key", "--provider", "0"]).is_err());
        assert!(parse(&["cloud", "providers"]).is_ok());
    }

    #[test]
    fn the_tree_is_well_formed() {
        Cli::command().debug_assert();
    }

    #[test]
    fn no_command_accepts_a_token_argument() {
        let secret = "as_read_1_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        for args in [
            vec!["token", "create", "--name", "a", "--scope", "read", "--token", secret],
            vec!["status", "--token", secret],
            vec!["search", "x", "--token", secret],
            vec!["--token", secret, "status"],
            vec!["--bearer", secret, "status"],
        ] {
            assert!(parse(&args).is_err(), "{args:?}");
        }
        for command in Cli::command().get_subcommands() {
            for arg in command.get_arguments() {
                let id = arg.get_id().as_str();
                assert!(
                    !id.contains("token") && !id.contains("bearer"),
                    "{} --{id}",
                    command.get_name()
                );
            }
        }
    }

    #[test]
    fn commands_parse_as_documented() {
        let cli =
            parse(&["token", "create", "--name", "agent", "--scope", "read"]).expect("create");
        assert!(matches!(cli.command, Command::Token { action: TokenAction::Create { .. } }));
        assert!(parse(&["token", "revoke", "0"]).is_err());
        assert!(parse(&["status", "--json"]).expect("status").json);
        assert!(parse(&["pause", "--minutes", "0"]).is_err());
        assert!(parse(&["pause", "--minutes", "30"]).is_ok());
        assert!(parse(&["forget"]).is_err());
        assert!(parse(&["forget", "--last", "15m", "--yes"]).is_ok());
        assert!(parse(&["forget", "--last", "15m", "--from", "now", "--to", "now"]).is_err());
        assert!(parse(&["forget", "--from", "2h ago"]).is_err());
        assert!(parse(&["forget", "--from", "2h ago", "--to", "now"]).is_ok());
        assert!(parse(&["forget", "--last", "25h"]).is_err());
        assert!(parse(&["search", "x", "--since", "2h", "--limit", "20", "--app", "com.a"]).is_ok());
        assert!(parse(&["search", "x", "--mode", "hybrid", "--sources", "screen,audio"]).is_ok());
        assert!(parse(&["search", "x", "--mode", "fuzzy"]).is_err());
        assert!(parse(&["search", "x", "--limit", "201"]).is_err());
        assert!(parse(&["audio", "enable"]).is_ok());
        assert!(parse(&["audio", "mute", "--minutes", "15"]).is_ok());
        assert!(parse(&["audio", "mute", "--minutes", "0"]).is_err());
        assert!(parse(&["meetings", "list", "--since", "7d"]).is_ok());
        assert!(parse(&["meetings", "forget", "4"]).is_ok());
        assert!(parse(&["meetings", "show", "0"]).is_err());
        assert!(
            parse(&["transcripts", "search", "hello", "--speaker", "3", "--since", "2h"]).is_ok()
        );
        assert!(parse(&["models", "verify"]).is_ok());
        assert!(parse(&["index", "rebuild"]).is_ok());
        assert!(parse(&["ask", "--stdin", "--since", "7d"]).is_ok());
        assert!(parse(&["ask"]).is_ok());
        assert!(parse(&["speakers", "rename", "2", "Ada"]).is_ok());
        assert!(parse(&["speakers", "merge", "1", "2", "--yes"]).is_ok());
        assert!(parse(&["doctor", "--yes"]).is_err());
        assert!(parse(&["doctor", "--repair", "--yes"]).is_ok());
        assert!(parse(&["export", "--from", "1h ago", "--to", "now", "--out", "x"]).is_ok());
        assert!(parse(&["export", "--from", "1h ago", "--out", "x"]).is_err());
    }
}

/// `aftersight unlock`.
#[derive(Debug, clap::Args)]
pub struct UnlockArgs {
    /// Read the passphrase from stdin instead of the terminal (one line).
    /// For scripted setups only; anything that stores the passphrase
    /// defeats passphrase mode.
    #[arg(long)]
    pub stdin: bool,
}
