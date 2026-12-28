//! `aftersight unlock`: types the passphrase a Linux daemon in passphrase
//! mode waits for (ADR 0043).
//!
//! The passphrase is read from the terminal with echo off (or, with
//! `--stdin`, one line of stdin), held in a `secrecy` box, sent once over
//! `unlock.sock`, and dropped. It is never taken from arguments or the
//! environment, and never stored.

use std::io::BufRead;

use aftersight_api::{unlock_socket_beside, ExposeSecret, SecretString, UnlockReply};
use zeroize::Zeroize;

use crate::auth;
use crate::cli::UnlockArgs;
use crate::exit::{Exit, Failure};
use crate::output::{self, JSON_VERSION};

pub async fn run(args: &UnlockArgs, json: bool) -> Result<(), Failure> {
    let socket = unlock_socket_beside(&auth::socket_path()?);
    if std::fs::symlink_metadata(&socket).is_err() {
        return Err(Failure::new(Exit::Unavailable, "the daemon is not waiting for a passphrase")
            .with_fix(
                "Only a Linux daemon in passphrase mode waits for one. Run `aftersight doctor`.",
            ));
    }
    let first_use = !passphrase_set();
    let passphrase = if args.stdin {
        read_stdin_line()?
    } else {
        if first_use {
            eprintln!(
                "No passphrase is set yet. Choose one of at least 12 characters. It cannot be \
                 recovered: forgetting it means losing everything Aftersight recorded."
            );
        }
        let first = read_hidden("Passphrase: ")?;
        if first_use {
            let again = read_hidden("Type it again: ")?;
            if again.expose_secret() != first.expose_secret() {
                return Err(Failure::usage("the two passphrases differ; nothing was sent"));
            }
        }
        first
    };
    let reply = send(&socket, &passphrase).await?;
    drop(passphrase);
    match reply {
        UnlockReply::Unlocked => {
            if json {
                return output::json(&output::Unlock { version: JSON_VERSION, unlocked: true });
            }
            println!("Unlocked. The daemon is starting.");
            Ok(())
        }
        UnlockReply::Wrong => {
            Err(Failure::new(Exit::Permission, "the passphrase did not unlock the master key"))
        }
        UnlockReply::TooShort => {
            Err(Failure::usage("a new passphrase needs at least 12 characters"))
        }
        UnlockReply::Failed => Err(Failure::error("the daemon could not use the passphrase")
            .with_fix("Run `aftersight doctor`, and check the daemon log.")),
    }
}

async fn send(socket: &std::path::Path, passphrase: &SecretString) -> Result<UnlockReply, Failure> {
    let runtime = socket.parent().unwrap_or(std::path::Path::new("."));
    aftersight_api::send_passphrase(runtime, passphrase)
        .await
        .map_err(|err| Failure::new(Exit::Unavailable, err.to_string()))
}

fn passphrase_set() -> bool {
    aftersight_api::passphrase_is_set().unwrap_or(true)
}

pub(crate) fn read_stdin_line() -> Result<SecretString, Failure> {
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|_| Failure::error("could not read stdin"))?;
    let secret = SecretString::from(line.trim_end_matches(['\r', '\n']).to_owned());
    line.zeroize();
    Ok(secret)
}

/// Asks on stderr and reads one line from the terminal with echo off.
#[cfg(unix)]
pub(crate) fn read_hidden(prompt: &str) -> Result<SecretString, Failure> {
    use std::io::{IsTerminal, Write};

    use rustix::termios::{tcgetattr, tcsetattr, LocalModes, OptionalActions};

    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        return Err(Failure::usage("stdin is not a terminal")
            .with_fix("Run it in a terminal, or pass --stdin for a scripted setup."));
    }
    let before = tcgetattr(&stdin).map_err(|_| Failure::error("could not read the terminal"))?;
    let mut quiet = before.clone();
    quiet.local_modes.remove(LocalModes::ECHO);
    quiet.local_modes.insert(LocalModes::ECHONL);
    let mut stderr = std::io::stderr().lock();
    let _ = write!(stderr, "{prompt}");
    let _ = stderr.flush();
    tcsetattr(&stdin, OptionalActions::Flush, &quiet)
        .map_err(|_| Failure::error("could not turn terminal echo off"))?;
    let mut line = String::new();
    let read = stdin.lock().read_line(&mut line);
    // Echo comes back whatever the read did.
    let _ = tcsetattr(&stdin, OptionalActions::Flush, &before);
    read.map_err(|_| Failure::error("could not read from the terminal"))?;
    let secret = SecretString::from(line.trim_end_matches(['\r', '\n']).to_owned());
    line.zeroize();
    Ok(secret)
}

#[cfg(not(unix))]
pub(crate) fn read_hidden(_prompt: &str) -> Result<SecretString, Failure> {
    Err(Failure::usage("this terminal cannot hide what is typed")
        .with_fix("Pass --stdin and pipe the value in."))
}
