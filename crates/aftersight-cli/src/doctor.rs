//! `aftersight doctor`. Read-only unless `--repair`.
//!
//! Local checks (socket and runtime directory ownership and modes, daemon
//! reachable) run here. Everything that needs the database, the audit key, the
//! keychain, or the settings in force runs in the daemon (`GET /v1/doctor`);
//! the CLI never opens those itself.
//!
//! `--repair` offers only these fixes, each after its own confirmation:
//! tighten the runtime directory to 0700, tighten the socket to 0600, start
//! the daemon, restart the daemon. None of them deletes anything.

use std::path::{Path, PathBuf};

use aftersight_api::{CheckStatus, DoctorCheckId, Scope};

use crate::auth;
use crate::cli::DoctorArgs;
use crate::exit::{Exit, Failure};
use crate::output::{self, Check, Repair, JSON_VERSION};
use crate::private_fs::{self, Kind};
use crate::service;
use crate::term::clean;

#[derive(Clone, Debug, Eq, PartialEq)]
enum Fix {
    ChmodDir(PathBuf),
    ChmodSocket(PathBuf),
    Start,
    Restart,
}

impl Fix {
    const fn id(&self) -> &'static str {
        match self {
            Self::ChmodDir(_) => "runtime_dir_mode",
            Self::ChmodSocket(_) => "socket_mode",
            Self::Start => "start_daemon",
            Self::Restart => "restart_daemon",
        }
    }

    fn describe(&self) -> String {
        match self {
            Self::ChmodDir(path) => format!("set {} to mode 0700", path.display()),
            Self::ChmodSocket(path) => format!("set {} to mode 0600", path.display()),
            Self::Start => "start the daemon with launchd".to_owned(),
            Self::Restart => "restart the daemon with launchd (no data is removed)".to_owned(),
        }
    }
}

struct Findings {
    checks: Vec<Check>,
    fixes: Vec<Fix>,
    exit: Exit,
}

impl Findings {
    fn push(&mut self, id: &str, status: CheckStatus, summary: String, fix: Option<&str>) {
        self.checks.push(Check {
            id: id.to_owned(),
            source: "local",
            status: status_name(status),
            summary,
            fix: fix.map(str::to_owned),
        });
    }

    fn escalate(&mut self, exit: Exit) {
        let rank = |exit: Exit| match exit {
            Exit::Ok => 0,
            Exit::Error | Exit::Usage | Exit::Disabled => 1,
            Exit::Permission => 2,
            Exit::Unavailable => 3,
        };
        if rank(exit) > rank(self.exit) {
            self.exit = exit;
        }
    }
}

const fn status_name(status: CheckStatus) -> &'static str {
    match status {
        CheckStatus::Ok => "ok",
        CheckStatus::Warn => "warn",
        CheckStatus::Fail => "fail",
    }
}

pub async fn run(args: DoctorArgs, json: bool) -> Result<(), Failure> {
    let socket = auth::socket_path()?;
    let mut found = Findings { checks: Vec::new(), fixes: Vec::new(), exit: Exit::Ok };
    if let Some(dir) = socket.parent() {
        check_dir(&mut found, dir);
    }
    let socket_exists = check_socket(&mut found, &socket);
    if service::answers().await {
        found.push("daemon", CheckStatus::Ok, "The daemon answers on its socket.".to_owned(), None);
        daemon_checks(&mut found).await;
    } else {
        // No socket at all is what a stopped daemon looks like: one finding,
        // not a second "socket" failure whose fix would contradict a failed
        // last start.
        let (summary, fix) = if socket_exists {
            ("The daemon does not answer on its socket.", "Run `aftersight start`.")
        } else {
            (
                "The daemon is not running: there is no socket.",
                "Run `aftersight start`. If the daemon runs elsewhere, set AFTERSIGHT_SOCKET.",
            )
        };
        let unlock = aftersight_api::unlock_socket_beside(&socket);
        if std::fs::symlink_metadata(&unlock).is_ok() {
            // Linux passphrase mode: running, but locked until the passphrase.
            found.push(
                "daemon",
                CheckStatus::Fail,
                "The daemon is waiting for the passphrase.".to_owned(),
                Some("Run `aftersight unlock`."),
            );
            found.escalate(Exit::Unavailable);
            return finish(found, &args, json);
        }
        found.push("daemon", CheckStatus::Fail, summary.to_owned(), Some(fix));
        found.fixes.push(Fix::Start);
        found.escalate(Exit::Unavailable);
        if let Some(failure) = socket.parent().and_then(aftersight_api::read_start_failure) {
            found.push("last_start", CheckStatus::Fail, failure.summary(), Some(failure.fix()));
            // Starting again cannot help until the cause is fixed.
            found.fixes.retain(|fix| *fix != Fix::Start);
        }
    }
    finish(found, &args, json)
}

/// Repairs when asked, prints the report and sets the exit code.
fn finish(mut found: Findings, args: &DoctorArgs, json: bool) -> Result<(), Failure> {
    if found.checks.iter().any(|check| check.status == "fail") {
        found.escalate(Exit::Error);
    }
    let repairs = if args.repair { repair(&found.fixes, args.yes) } else { Vec::new() };
    let ok = found.exit == Exit::Ok;
    let failed = found.checks.iter().filter(|check| check.status == "fail").count();
    if json {
        output::json(&output::Doctor { version: JSON_VERSION, ok, checks: found.checks, repairs })?;
    } else {
        print_report(&found.checks, &repairs, args.repair, found.fixes.is_empty());
    }
    if ok {
        return Ok(());
    }
    Err(Failure::new(found.exit, format!("{failed} check(s) failed")))
}

fn check_dir(found: &mut Findings, dir: &Path) {
    match private_fs::inspect(dir, 0o077) {
        None => found.push(
            "runtime_dir",
            CheckStatus::Fail,
            format!("The runtime directory {} does not exist.", dir.display()),
            Some("Run `aftersight start`; the daemon creates it."),
        ),
        Some(entry) if entry.kind != Kind::Dir || !entry.mine => {
            found.push(
                "runtime_dir",
                CheckStatus::Fail,
                format!("{} is not a directory owned by you.", dir.display()),
                Some("Move it aside by hand and run `aftersight restart`. Doctor will not change it."),
            );
            found.escalate(Exit::Permission);
        }
        Some(entry) if entry.loose => {
            found.push(
                "runtime_dir",
                CheckStatus::Fail,
                format!(
                    "{} has {}; other users can reach the socket.",
                    dir.display(),
                    entry.describe()
                ),
                Some("Run `aftersight doctor --repair` to set it to 0700."),
            );
            found.fixes.push(Fix::ChmodDir(dir.to_path_buf()));
        }
        Some(_) => found.push(
            "runtime_dir",
            CheckStatus::Ok,
            "The runtime directory is 0700 and yours.".to_owned(),
            None,
        ),
    }
}

/// Checks the socket file; `false` when there is none (reported by the
/// daemon check instead).
fn check_socket(found: &mut Findings, socket: &Path) -> bool {
    match private_fs::inspect(socket, 0o177) {
        // Windows serves a named pipe: there is never a socket file.
        None => return false,
        Some(entry) if entry.kind != Kind::Socket => found.push(
            "socket",
            CheckStatus::Fail,
            format!("{} is not a socket.", socket.display()),
            Some("Move the file aside by hand, then run `aftersight restart`. Doctor will not remove it."),
        ),
        Some(entry) if !entry.mine => {
            found.push(
                "socket",
                CheckStatus::Fail,
                "The socket belongs to another user.".to_owned(),
                Some("Run the CLI as the user who runs Aftersight."),
            );
            found.escalate(Exit::Permission);
        }
        Some(entry) if entry.loose => {
            found.push(
                "socket",
                CheckStatus::Fail,
                format!("The socket has {}, not 0600.", entry.describe()),
                Some("Run `aftersight doctor --repair`, or `aftersight restart`."),
            );
            found.fixes.push(Fix::ChmodSocket(socket.to_path_buf()));
        }
        Some(_) => found.push("socket", CheckStatus::Ok, "The socket is 0600 and yours.".to_owned(), None),
    }
    true
}

async fn daemon_checks(found: &mut Findings) {
    let report = match auth::client(Scope::Admin).await {
        Ok(client) => client.doctor().await.map_err(Failure::from),
        Err(failure) => Err(failure),
    };
    let report = match report {
        Ok(report) => report,
        Err(failure) => {
            found.push(
                "daemon_checks",
                CheckStatus::Fail,
                format!("The daemon's checks could not run: {}.", failure.message),
                failure.fix,
            );
            found.escalate(failure.exit);
            return;
        }
    };
    for check in report.checks {
        let restart = check.status == CheckStatus::Fail
            && matches!(
                check.id,
                DoctorCheckId::Database | DoctorCheckId::Capture | DoctorCheckId::Keychain
            );
        if restart && !found.fixes.contains(&Fix::Restart) {
            found.fixes.push(Fix::Restart);
        }
        let id = serde_json::to_value(check.id)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_default();
        found.checks.push(Check {
            id,
            source: "daemon",
            status: status_name(check.status),
            summary: check.summary,
            fix: check.fix,
        });
    }
}

fn repair(fixes: &[Fix], yes: bool) -> Vec<Repair> {
    let mut done = Vec::new();
    for fix in fixes {
        let action = fix.describe();
        let approved = if yes { Ok(true) } else { ask(&action) };
        let outcome = match approved {
            Err(()) => "skipped_no_terminal",
            Ok(false) => "declined",
            Ok(true) => {
                if apply(fix).is_ok() {
                    "applied"
                } else {
                    "failed"
                }
            }
        };
        done.push(Repair { id: fix.id(), action, outcome });
    }
    done
}

fn ask(action: &str) -> Result<bool, ()> {
    crate::term::confirm(&format!("Repair: {action}?"), "yes").map_err(|_| ())
}

fn apply(fix: &Fix) -> Result<(), Failure> {
    match fix {
        Fix::ChmodDir(path) => chmod(path, true),
        Fix::ChmodSocket(path) => chmod(path, false),
        Fix::Start => service::start(),
        Fix::Restart => service::restart(),
    }
}

/// `0700` for a directory, `0600` for the socket (Windows: owner-only DACL).
fn chmod(path: &Path, dir: bool) -> Result<(), Failure> {
    private_fs::tighten(path, dir).map_err(|_| Failure::error("the mode could not be changed"))
}

fn print_report(checks: &[Check], repairs: &[Repair], repairing: bool, no_fixes: bool) {
    for check in checks {
        let mark = match check.status {
            "ok" => "ok  ",
            "warn" => "warn",
            _ => "FAIL",
        };
        println!("[{mark}] {:<16} {}", check.id, clean(&check.summary, 400));
        if let Some(fix) = &check.fix {
            println!("       fix: {}", clean(fix, 400));
        }
    }
    for repair in repairs {
        println!(
            "repair {:<16} {} ({})",
            repair.id,
            repair.action,
            repair.outcome.replace('_', " ")
        );
    }
    if repairing && !repairs.is_empty() {
        println!("Run `aftersight doctor` again to confirm.");
    } else if !repairing && !no_fixes {
        println!(
            "Some of these can be fixed with `aftersight doctor --repair`. It never deletes data."
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{check_dir, Findings};
    use crate::exit::Exit;
    use crate::private_fs;

    #[test]
    fn a_tightened_runtime_dir_passes_with_no_fix() {
        let dir = tempfile::tempdir().expect("temp");
        private_fs::tighten(dir.path(), true).expect("tighten");
        let mut found = Findings { checks: Vec::new(), fixes: Vec::new(), exit: Exit::Ok };
        check_dir(&mut found, dir.path());
        assert_eq!(found.checks[0].status, "ok");
        assert!(found.fixes.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_loose_runtime_dir_fails_and_offers_only_a_chmod() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("temp");
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
        let mut found = Findings { checks: Vec::new(), fixes: Vec::new(), exit: Exit::Ok };
        check_dir(&mut found, dir.path());
        assert_eq!(found.checks[0].status, "fail");
        assert_eq!(found.fixes, [super::Fix::ChmodDir(dir.path().to_path_buf())]);
        super::apply(&found.fixes[0]).expect("apply");
        assert!(!private_fs::inspect(dir.path(), 0o077).expect("entry").loose);
        let mut again = Findings { checks: Vec::new(), fixes: Vec::new(), exit: Exit::Ok };
        check_dir(&mut again, dir.path());
        assert_eq!(again.checks[0].status, "ok");
        assert!(again.fixes.is_empty());
    }
}
