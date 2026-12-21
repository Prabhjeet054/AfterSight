//! POSIX code shared by macOS and Linux: `0700`/`0600` permissions and the
//! Unix-socket transport. No `unsafe`: `rustix`, `std` and `tokio` only.
//!
//! The permission primitives (`ensure_private_dir`, the atomic writers) stay
//! in `aftersight-fs`, which is below this crate and used by every crate that
//! writes a file. [`PosixPerms`] uses them and adds `verify`.

mod ipc;
mod perms;

pub use ipc::UnixIpc;
pub use perms::PosixPerms;

use crate::ipc::UserId;

/// The effective uid of this process.
pub(crate) fn current_user() -> Option<UserId> {
    Some(UserId::Uid(rustix::process::geteuid().as_raw()))
}
