//! Process identity from `/proc`.
//!
//! - Executable: `/proc/<pid>/exe`.
//! - Code signer: always `None`. Linux has no OS-verified code signature
//!   for a running process (IMA/EVM appraisal is not on desktop distros).
//!   [`ProcessIdentity::package_owner`] is reported instead: the package
//!   manager that owns a root-owned, non-writable executable.
//! - TCP listeners: sockets in state LISTEN from `/proc/net/tcp` and
//!   `/proc/net/tcp6` owned by this uid, matched to processes through the
//!   `socket:[inode]` links in `/proc/<pid>/fd`. Other users' processes
//!   cannot be inspected and are not listed (as on macOS).

use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::process::{ProcessError, ProcessIdentity, SignerId};

/// `/proc` executables, listeners and package ownership.
#[derive(Clone, Copy, Debug, Default)]
pub struct LinuxProcess;

/// The executable of `pid`, from `/proc/<pid>/exe`.
pub(crate) fn exe_path(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(PathBuf::from("/proc").join(pid.to_string()).join("exe")).ok()
}

/// The TCP `LISTEN` state in `/proc/net/tcp*`.
const LISTEN: &str = "0A";

/// One listening socket: local address, owner uid and inode.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Listening {
    pub(crate) local: SocketAddr,
    pub(crate) uid: u32,
    pub(crate) inode: u64,
}

/// Parses `/proc/net/tcp` or `/proc/net/tcp6` text: the listening sockets.
pub(crate) fn parse_net_tcp(text: &str) -> Vec<Listening> {
    text.lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() < 10 || fields[3] != LISTEN {
                return None;
            }
            let local = parse_endpoint(fields[1])?;
            Some(Listening { local, uid: fields[7].parse().ok()?, inode: fields[9].parse().ok()? })
        })
        .collect()
}

/// `0100007F:2CAB` or a 32-digit IPv6 form: each 32-bit word is printed in
/// host byte order; the port is printed as a plain number.
fn parse_endpoint(text: &str) -> Option<SocketAddr> {
    let (address, port) = text.split_once(':')?;
    let port = u16::from_str_radix(port, 16).ok()?;
    let word = |chunk: &str| u32::from_str_radix(chunk, 16).ok().map(u32::to_ne_bytes);
    let ip = match address.len() {
        8 => IpAddr::V4(Ipv4Addr::from(word(address)?)),
        32 => {
            let mut bytes = [0_u8; 16];
            for (index, chunk) in bytes.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                chunk.copy_from_slice(&word(address.get(index * 8..index * 8 + 8)?)?);
            }
            IpAddr::V6(Ipv6Addr::from(bytes))
        }
        _ => return None,
    };
    Some(SocketAddr::new(ip, port))
}

/// Whether a socket bound to `local` accepts connections to `wanted`: the
/// same port, and the same address, a wildcard, or the IPv4-mapped form.
pub(crate) fn serves(local: SocketAddr, wanted: SocketAddr) -> bool {
    if local.port() != wanted.port() {
        return false;
    }
    let local_ip = match local.ip() {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 => v4,
    };
    local_ip.is_unspecified() || local_ip == wanted.ip()
}

/// Pids of this uid holding one of `inodes`, from `/proc/<pid>/fd`.
fn pids_with_sockets(inodes: &[u64], uid: u32) -> Result<Vec<u32>, ProcessError> {
    let entries = std::fs::read_dir("/proc").map_err(|_| ProcessError::Unreadable)?;
    let wanted: Vec<String> = inodes.iter().map(|inode| format!("socket:[{inode}]")).collect();
    let mut pids = Vec::new();
    for entry in entries.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|name| name.parse::<u32>().ok()) else {
            continue;
        };
        let proc_dir = entry.path();
        if std::fs::metadata(&proc_dir).map(|meta| meta.uid()).ok() != Some(uid)
            && pid != std::process::id()
        {
            continue;
        }
        let Ok(fds) = std::fs::read_dir(proc_dir.join("fd")) else { continue };
        let holds = fds.flatten().any(|fd| {
            std::fs::read_link(fd.path())
                .is_ok_and(|target| wanted.iter().any(|w| target.as_os_str() == w.as_str()))
        });
        if holds {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    pids.dedup();
    Ok(pids)
}

/// Absolute paths of the package-manager queries, tried in order.
const DPKG_QUERY: &str = "/usr/bin/dpkg-query";
const RPM: &str = "/usr/bin/rpm";
const PACMAN: &str = "/usr/bin/pacman";
const QUERY_TIMEOUT: Duration = Duration::from_secs(5);

/// Runs `program args` with a clean environment, at most [`QUERY_TIMEOUT`];
/// its standard output when it succeeded.
fn query(program: &str, args: &[&std::ffi::OsStr]) -> Option<String> {
    if !Path::new(program).is_file() {
        return None;
    }
    let mut child = Command::new(program)
        .args(args)
        .env_clear()
        .env("LC_ALL", "C")
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut out = String::new();
                child.stdout.take()?.read_to_string(&mut out).ok()?;
                return status.success().then_some(out);
            }
            Ok(None) if started.elapsed() < QUERY_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(20))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// `dpkg-query -S` output: `pkg[:arch][, pkg2]: /path`. Diversion lines and
/// multiple owners are refused.
pub(crate) fn parse_dpkg(out: &str, path: &Path) -> Option<String> {
    let mut owners =
        out.lines().filter(|line| !line.starts_with("diversion by")).filter_map(|line| {
            let (packages, listed) = line.rsplit_once(": ")?;
            (Path::new(listed.trim()) == path).then(|| packages.trim().to_owned())
        });
    let packages = owners.next()?;
    if owners.next().is_some() || packages.contains(',') {
        return None;
    }
    let name = packages.split(':').next()?.trim();
    (!name.is_empty()).then(|| format!("dpkg:{name}"))
}

/// One package name per line; exactly one line.
fn single_line(out: &str, manager: &str) -> Option<String> {
    let mut lines = out.lines().map(str::trim).filter(|line| !line.is_empty());
    let name = lines.next()?;
    let plain = name.bytes().all(|b| b.is_ascii_alphanumeric() || b"+-._@".contains(&b));
    (lines.next().is_none() && plain).then(|| format!("{manager}:{name}"))
}

/// The file and every ancestor are root-owned and not group/other writable.
pub(crate) fn root_controlled(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else { return false };
    if !meta.is_file() {
        return false;
    }
    path.ancestors().all(|ancestor| {
        std::fs::symlink_metadata(ancestor)
            .is_ok_and(|meta| meta.uid() == 0 && meta.permissions().mode() & 0o022 == 0)
    })
}

/// The owning package of `path`.
pub(crate) fn package_owner(path: &Path) -> Option<String> {
    let canonical = std::fs::canonicalize(path).ok()?;
    if !root_controlled(&canonical) {
        return None;
    }
    // usrmerge: dpkg may list `/bin/x` for what resolves to `/usr/bin/x`.
    let mut candidates = vec![canonical.clone()];
    if let Ok(rest) = canonical.strip_prefix("/usr") {
        candidates.push(Path::new("/").join(rest));
    }
    for candidate in &candidates {
        let os = candidate.as_os_str();
        if let Some(owner) =
            query(DPKG_QUERY, &["-S".as_ref(), os]).and_then(|out| parse_dpkg(&out, candidate))
        {
            return Some(owner);
        }
        let rpm_args = ["-qf".as_ref(), "--queryformat".as_ref(), "%{NAME}\\n".as_ref(), os];
        if let Some(owner) = query(RPM, &rpm_args).and_then(|out| single_line(&out, "rpm")) {
            return Some(owner);
        }
        if let Some(owner) =
            query(PACMAN, &["-Qoq".as_ref(), os]).and_then(|out| single_line(&out, "pacman"))
        {
            return Some(owner);
        }
    }
    None
}

impl ProcessIdentity for LinuxProcess {
    fn exe_path(&self, pid: u32) -> Result<PathBuf, ProcessError> {
        exe_path(pid).ok_or(ProcessError::NotFound)
    }

    fn code_signer(&self, _pid: u32) -> Option<SignerId> {
        None
    }

    fn tcp_listeners(&self, addr: SocketAddr) -> Result<Vec<u32>, ProcessError> {
        let uid = rustix::process::geteuid().as_raw();
        let mut inodes = Vec::new();
        let mut read_any = false;
        for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
            let Ok(text) = std::fs::read_to_string(table) else { continue };
            read_any = true;
            inodes.extend(
                parse_net_tcp(&text)
                    .into_iter()
                    .filter(|socket| socket.uid == uid && serves(socket.local, addr))
                    .map(|socket| socket.inode),
            );
        }
        if !read_any {
            return Err(ProcessError::Unreadable);
        }
        if inodes.is_empty() {
            return Ok(Vec::new());
        }
        pids_with_sockets(&inodes, uid)
    }

    fn package_owner(&self, path: &Path) -> Option<String> {
        package_owner(path)
    }

    fn root_controlled(&self, path: &Path) -> bool {
        std::fs::canonicalize(path).is_ok_and(|canonical| root_controlled(&canonical))
    }

    fn tcp_listener_accounts(&self, addr: SocketAddr) -> Result<Vec<String>, ProcessError> {
        let me = rustix::process::geteuid().as_raw();
        let mut uids = Vec::new();
        let mut read_any = false;
        for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
            let Ok(text) = std::fs::read_to_string(table) else { continue };
            read_any = true;
            uids.extend(
                parse_net_tcp(&text)
                    .into_iter()
                    .filter(|socket| socket.uid != me && serves(socket.local, addr))
                    .map(|socket| socket.uid),
            );
        }
        if !read_any {
            return Err(ProcessError::Unreadable);
        }
        uids.sort_unstable();
        uids.dedup();
        let uid_min = std::fs::read_to_string(LOGIN_DEFS)
            .ok()
            .and_then(|text| login_uid_min(&text))
            .unwrap_or(DEFAULT_UID_MIN);
        let passwd = std::fs::read_to_string(PASSWD).unwrap_or_default();
        Ok(uids
            .into_iter()
            .map(|uid| {
                if uid == 0 || uid >= uid_min {
                    // Root runs anything; a login account is a person.
                    return format!("uid:{uid}");
                }
                account_name(&passwd, uid).unwrap_or_else(|| format!("uid:{uid}"))
            })
            .collect())
    }
}

const LOGIN_DEFS: &str = "/etc/login.defs";
const PASSWD: &str = "/etc/passwd";
/// `UID_MIN` when `/etc/login.defs` does not set it (shadow-utils default).
const DEFAULT_UID_MIN: u32 = 1000;

/// `UID_MIN` from `/etc/login.defs`.
pub(crate) fn login_uid_min(text: &str) -> Option<u32> {
    text.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        (words.next() == Some("UID_MIN")).then(|| words.next()?.parse().ok()).flatten()
    })
}

/// The name of `uid` in `/etc/passwd` text; `None` when absent or listed
/// twice (an ambiguous entry names nobody).
pub(crate) fn account_name(passwd: &str, uid: u32) -> Option<String> {
    let mut names = passwd.lines().filter_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        let _password = fields.next()?;
        (fields.next()?.parse::<u32>().ok()? == uid).then(|| name.to_owned())
    });
    let name = names.next()?;
    names.next().is_none().then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_net_tcp_lines_parse_on_this_byte_order() {
        // Built the way the kernel prints: each 32-bit word of the address in
        // host order, `%08X`.
        let v4 = u32::from_ne_bytes([127, 0, 0, 1]);
        let v6_words: Vec<String> = Ipv6Addr::LOCALHOST
            .octets()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| format!("{:08X}", u32::from_ne_bytes(*chunk)))
            .collect();
        let text = format!(
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
             \x20  0: {v4:08X}:2CAB 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 4242 1 0000 100 0 0 10 0\n\
             \x20  1: {v4:08X}:2CAC 0100007F:9999 01 00000000:00000000 00:00000000 00000000  1000        0 4343 1 0000 100 0 0 10 0\n\
             \x20  2: {}:0050 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 77 1\n",
            v6_words.concat()
        );
        let parsed = parse_net_tcp(&text);
        assert_eq!(
            parsed,
            vec![
                Listening {
                    local: "127.0.0.1:11435".parse().expect("addr"),
                    uid: 1000,
                    inode: 4242
                },
                Listening { local: "[::1]:80".parse().expect("addr"), uid: 0, inode: 77 },
            ]
        );
    }

    #[test]
    fn wildcards_and_mapped_addresses_serve_the_wanted_address() {
        let wanted: SocketAddr = "127.0.0.1:11434".parse().expect("addr");
        assert!(serves("127.0.0.1:11434".parse().expect("a"), wanted));
        assert!(serves("0.0.0.0:11434".parse().expect("a"), wanted));
        assert!(serves("[::]:11434".parse().expect("a"), wanted));
        assert!(serves("[::ffff:127.0.0.1]:11434".parse().expect("a"), wanted));
        assert!(!serves("127.0.0.2:11434".parse().expect("a"), wanted));
        assert!(!serves("127.0.0.1:11435".parse().expect("a"), wanted));
    }

    #[test]
    fn dpkg_output_names_exactly_one_package() {
        let path = Path::new("/usr/bin/ollama");
        assert_eq!(parse_dpkg("ollama: /usr/bin/ollama\n", path), Some("dpkg:ollama".to_owned()));
        assert_eq!(
            parse_dpkg("ollama:amd64: /usr/bin/ollama\n", path),
            Some("dpkg:ollama".to_owned())
        );
        assert_eq!(parse_dpkg("a, b: /usr/bin/ollama\n", path), None);
        assert_eq!(parse_dpkg("ollama: /usr/bin/other\n", path), None);
        assert_eq!(single_line("ollama\n", "rpm"), Some("rpm:ollama".to_owned()));
        assert_eq!(single_line("a\nb\n", "rpm"), None);
        assert_eq!(single_line("bad name\n", "pacman"), None);
    }

    #[test]
    fn system_accounts_are_named_from_passwd_and_login_defs() {
        let defs = "# comment\nUID_MIN\t\t\t 500\nUID_MAX 60000\n";
        assert_eq!(login_uid_min(defs), Some(500));
        assert_eq!(login_uid_min("UID_MAX 1\n"), None);
        let passwd = "root:x:0:0::/root:/bin/sh\nollama:x:998:998::/usr/share/ollama:/bin/false\n\
                      twin:x:997:997::/:/bin/false\nother:x:997:997::/:/bin/false\n";
        assert_eq!(account_name(passwd, 998).as_deref(), Some("ollama"));
        assert_eq!(account_name(passwd, 997), None, "a uid listed twice names nobody");
        assert_eq!(account_name(passwd, 5), None);
    }

    #[test]
    fn listeners_of_this_user_are_not_reported_as_accounts() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let accounts = LinuxProcess.tcp_listener_accounts(addr).expect("read");
        assert!(accounts.is_empty(), "{accounts:?}");
        assert_eq!(LinuxProcess.tcp_listeners(addr).expect("read"), vec![std::process::id()]);
    }

    #[test]
    fn a_user_owned_binary_has_no_package_and_a_system_one_may() {
        let dir = tempfile::tempdir().expect("temp");
        let mine = dir.path().join("ollama");
        std::fs::write(&mine, b"#!/bin/sh\n").expect("write");
        assert_eq!(package_owner(&mine), None, "user-writable: never a package");
        assert!(!root_controlled(&mine));
        if Path::new(DPKG_QUERY).is_file() && root_controlled(Path::new("/usr/bin/dpkg-query")) {
            assert_eq!(package_owner(Path::new(DPKG_QUERY)), Some("dpkg:dpkg".to_owned()));
        }
    }
}
