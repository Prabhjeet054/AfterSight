//! `ProcessIdentity` for macOS (ADR 0027): which process listens on a local
//! port, its executable, and its Developer ID signer. Moved from
//! `aftersight-capture-macos` (`MacPortOwnerProbe`) in P2-04.
//!
//! libproc lists the processes and their sockets; Security.framework checks
//! the running process's signature (`SecCodeCopyGuestWithAttributes` by pid,
//! then `SecCodeCheckValidity` against Apple's Developer ID chain) and only
//! then reads its team and identifier. `aftersight-llm` decides what is
//! acceptable; this module only reports.
//!
//! The `socket_fdinfo` layout is not in `libc`. The structs below mirror
//! `<sys/proc_info.h>` up to the TCP part of the protocol union, which is
//! all that is read; the trailing padding keeps the buffer larger than the
//! kernel's struct, which `proc_pidfdinfo` requires. The tests read this
//! process's own listening sockets to prove the layout.
// The structs mirror the C header field for field: names and unread fields
// are there for the layout.
#![allow(clippy::struct_field_names, dead_code)]

use std::ffi::{c_int, c_void, OsStr};
use std::mem::{offset_of, size_of};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::ptr;

use crate::process::{ProcessError, ProcessIdentity, SignerId};
use core_foundation::base::{CFRelease, CFType, CFTypeRef, TCFType};
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::number::CFNumber;
use core_foundation::string::{CFString, CFStringRef};
use security_framework_sys::code_signing::{
    kSecGuestAttributePid, SecCodeCheckValidity, SecCodeCopyGuestWithAttributes, SecCodeRef,
    SecRequirementCreateWithString, SecRequirementRef, SecStaticCodeRef,
};

// Not in security-framework-sys. Declared as in <Security/SecCode.h>.
#[link(name = "Security", kind = "framework")]
extern "C" {
    static kSecCodeInfoTeamIdentifier: CFStringRef;
    static kSecCodeInfoIdentifier: CFStringRef;
    fn SecCodeCopySigningInformation(
        code: SecStaticCodeRef,
        flags: u32,
        information: *mut CFDictionaryRef,
    ) -> i32;
}

/// `kSecCSSigningInformation`: include the team and identifier.
const SEC_CS_SIGNING_INFORMATION: u32 = 1 << 1;

/// Apple's Developer ID chain: an Apple anchor, the Developer ID
/// intermediate, and a Developer ID Application leaf.
pub const DEVELOPER_ID_REQUIREMENT: &str = "anchor apple generic \
    and certificate 1[field.1.2.840.113635.100.6.2.6] exists \
    and certificate leaf[field.1.2.840.113635.100.6.1.13] exists";

/// The macOS [`ProcessIdentity`]: libproc and Security.framework.
#[derive(Clone, Copy, Debug, Default)]
pub struct MacProcess;

impl ProcessIdentity for MacProcess {
    fn exe_path(&self, pid: u32) -> Result<PathBuf, ProcessError> {
        let pid = i32::try_from(pid).map_err(|_| ProcessError::NotFound)?;
        pid_path(pid).ok_or(ProcessError::NotFound)
    }

    fn code_signer(&self, pid: u32) -> Option<SignerId> {
        developer_id_signer(i32::try_from(pid).ok()?)
    }

    fn tcp_listeners(&self, addr: SocketAddr) -> Result<Vec<u32>, ProcessError> {
        let pids = listening_pids(addr).map_err(|()| ProcessError::Unreadable)?;
        Ok(pids.into_iter().filter_map(|pid| u32::try_from(pid).ok()).collect())
    }
}

const PROX_FDTYPE_SOCKET: u32 = 2;
const PROC_PIDFDSOCKETINFO: c_int = 3;
const SOCKINFO_TCP: i32 = 2;
const TSI_S_LISTEN: i32 = 1;
const INI_IPV4: u8 = 0x1;
const INI_IPV6: u8 = 0x2;
const SEC_CS_DEFAULT_FLAGS: u32 = 0;

#[repr(C)]
struct ProcFileinfo {
    fi_openflags: u32,
    fi_status: u32,
    fi_offset: i64,
    fi_type: i32,
    fi_guardflags: u32,
}

#[repr(C)]
struct VinfoStat {
    vst_dev: u32,
    vst_mode: u16,
    vst_nlink: u16,
    vst_ino: u64,
    vst_uid: u32,
    vst_gid: u32,
    vst_times: [i64; 8],
    vst_size: i64,
    vst_blocks: i64,
    vst_blksize: i32,
    vst_flags: u32,
    vst_gen: u32,
    vst_rdev: u32,
    vst_qspare: [i64; 2],
}

#[repr(C)]
struct SockbufInfo {
    sbi_counts: [u32; 5],
    sbi_flags: i16,
    sbi_timeo: i16,
}

#[repr(C)]
struct In6Extra {
    in6_hlim: u8,
    in6_cksum: i32,
    in6_ifindex: u16,
    in6_hops: i16,
}

#[repr(C)]
struct InSockinfo {
    insi_fport: i32,
    insi_lport: i32,
    insi_gencnt: u64,
    insi_flags: u32,
    insi_flow: u32,
    insi_vflag: u8,
    insi_ip_ttl: u8,
    rfu_1: u32,
    insi_faddr: [u32; 4],
    insi_laddr: [u32; 4],
    insi_v4: u8,
    insi_v6: In6Extra,
}

#[repr(C)]
struct TcpSockinfo {
    tcpsi_ini: InSockinfo,
    tcpsi_state: i32,
    tcpsi_timer: [i32; 4],
    tcpsi_mss: i32,
    tcpsi_flags: u32,
    rfu_1: u32,
    tcpsi_tp: u64,
}

#[repr(C)]
struct SocketInfo {
    soi_stat: VinfoStat,
    soi_so: u64,
    soi_pcb: u64,
    soi_type: i32,
    soi_protocol: i32,
    soi_family: i32,
    soi_options: i16,
    soi_linger: i16,
    soi_state: i16,
    soi_qlen: i16,
    soi_incqlen: i16,
    soi_qlimit: i16,
    soi_timeo: i16,
    soi_error: u16,
    soi_oobmark: u32,
    soi_rcv: SockbufInfo,
    soi_snd: SockbufInfo,
    soi_kind: i32,
    rfu_1: u32,
    soi_proto: TcpSockinfo,
    // The rest of the protocol union (its largest member is about 528 bytes).
    _union_rest: [u8; 1024],
}

#[repr(C)]
struct SocketFdinfo {
    pfi: ProcFileinfo,
    psi: SocketInfo,
}

/// Bytes the kernel must have written for the fields read below.
const NEEDED: usize = offset_of!(SocketFdinfo, psi.soi_proto) + size_of::<TcpSockinfo>();

/// Processes of this user with a TCP socket listening on `addr`'s port at
/// `addr`'s address or a wildcard address. Processes of other users cannot
/// be inspected and are not listed.
fn listening_pids(addr: SocketAddr) -> Result<Vec<i32>, ()> {
    let mut found = Vec::new();
    for pid in all_pids()? {
        let listens = socket_fds(pid)
            .into_iter()
            .filter_map(|fd| tcp_listener(pid, fd))
            .any(|(ip, port)| port == addr.port() && (ip == addr.ip() || ip.is_unspecified()));
        if listens {
            found.push(pid);
        }
    }
    Ok(found)
}

fn all_pids() -> Result<Vec<i32>, ()> {
    // SAFETY: a null buffer of size 0 asks for the number of processes only.
    let count = unsafe { libc::proc_listallpids(ptr::null_mut(), 0) };
    let count = usize::try_from(count).map_err(|_| ())?;
    let mut pids = vec![0_i32; count + 64];
    let bytes = c_int::try_from(pids.len() * size_of::<i32>()).map_err(|_| ())?;
    // SAFETY: `pids` is a live, writable buffer of exactly `bytes` bytes.
    let got = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast::<c_void>(), bytes) };
    let got = usize::try_from(got).map_err(|_| ())?;
    pids.truncate(got.min(pids.len()));
    pids.retain(|pid| *pid > 0);
    Ok(pids)
}

fn socket_fds(pid: i32) -> Vec<i32> {
    // SAFETY: a null buffer of size 0 asks for the size of the fd list only.
    let needed = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, ptr::null_mut(), 0) };
    let Ok(needed) = usize::try_from(needed) else {
        return Vec::new();
    };
    if needed == 0 {
        return Vec::new();
    }
    let slots = needed / size_of::<libc::proc_fdinfo>() + 32;
    let mut fds = vec![libc::proc_fdinfo { proc_fd: 0, proc_fdtype: 0 }; slots];
    let Ok(bytes) = c_int::try_from(slots * size_of::<libc::proc_fdinfo>()) else {
        return Vec::new();
    };
    // SAFETY: `fds` is a live, writable buffer of exactly `bytes` bytes of
    // `proc_fdinfo`, the type PROC_PIDLISTFDS writes.
    let got = unsafe {
        libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, fds.as_mut_ptr().cast::<c_void>(), bytes)
    };
    let Ok(got) = usize::try_from(got) else {
        return Vec::new();
    };
    fds.truncate((got / size_of::<libc::proc_fdinfo>()).min(slots));
    fds.into_iter().filter(|fd| fd.proc_fdtype == PROX_FDTYPE_SOCKET).map(|fd| fd.proc_fd).collect()
}

fn tcp_listener(pid: i32, fd: i32) -> Option<(IpAddr, u16)> {
    // SAFETY: every field of `SocketFdinfo` is an integer or an array of
    // integers, for which all-zero bytes are a valid value.
    let mut info: Box<SocketFdinfo> = Box::new(unsafe { std::mem::zeroed() });
    let size = c_int::try_from(size_of::<SocketFdinfo>()).ok()?;
    // SAFETY: `info` is a live, writable, properly aligned `SocketFdinfo` of
    // `size` bytes, larger than the kernel's `socket_fdinfo`.
    let got = unsafe {
        libc::proc_pidfdinfo(
            pid,
            fd,
            PROC_PIDFDSOCKETINFO,
            ptr::from_mut::<SocketFdinfo>(&mut info).cast::<c_void>(),
            size,
        )
    };
    if usize::try_from(got).ok()? < NEEDED {
        return None;
    }
    let tcp = &info.psi.soi_proto;
    if info.psi.soi_kind != SOCKINFO_TCP || tcp.tcpsi_state != TSI_S_LISTEN {
        return None;
    }
    let inet = &tcp.tcpsi_ini;
    // The kernel stores the port in network byte order in the low 16 bits.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let port = u16::from_be(inet.insi_lport as u16);
    let words = inet.insi_laddr;
    let mut bytes = [0_u8; 16];
    for (chunk, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        *chunk = word.to_ne_bytes();
    }
    let ip = if inet.insi_vflag & INI_IPV4 != 0 {
        IpAddr::V4(Ipv4Addr::new(bytes[12], bytes[13], bytes[14], bytes[15]))
    } else if inet.insi_vflag & INI_IPV6 != 0 {
        IpAddr::V6(Ipv6Addr::from(bytes))
    } else {
        return None;
    };
    Some((ip, port))
}

/// The executable of `pid`.
pub(super) fn pid_path(pid: i32) -> Option<PathBuf> {
    let mut buffer = vec![0_u8; usize::try_from(libc::PROC_PIDPATHINFO_MAXSIZE).ok()?];
    let size = u32::try_from(buffer.len()).ok()?;
    // SAFETY: `buffer` is a live, writable buffer of exactly `size` bytes.
    let got = unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast::<c_void>(), size) };
    let got = usize::try_from(got).ok().filter(|got| *got > 0)?;
    Some(PathBuf::from(OsStr::from_bytes(&buffer[..got.min(buffer.len())])))
}

/// Releases a Core Foundation object this module was given under the create rule.
struct Owned(CFTypeRef);

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer came from a Copy/Create call, is owned by
            // this guard alone, and is released exactly once.
            unsafe { CFRelease(self.0) };
        }
    }
}

/// True when the running process `pid` satisfies the code `requirement`.
fn pid_satisfies(pid: i32, requirement: &str) -> bool {
    guest(pid).is_some_and(|code| satisfies(&code, requirement))
}

/// The Developer ID signer of the running process `pid`, when its signature
/// is valid and chains to Apple's Developer ID authority.
fn developer_id_signer(pid: i32) -> Option<SignerId> {
    let code = guest(pid)?;
    if !satisfies(&code, DEVELOPER_ID_REQUIREMENT) {
        return None;
    }
    let mut info: CFDictionaryRef = ptr::null();
    // SAFETY: `code.0` is a live SecCode (a SecStaticCode subtype, which the
    // call accepts) and `info` a valid out pointer.
    let status = unsafe {
        SecCodeCopySigningInformation(
            code.0.cast_mut().cast(),
            SEC_CS_SIGNING_INFORMATION,
            &raw mut info,
        )
    };
    if status != 0 || info.is_null() {
        return None;
    }
    // SAFETY: `info` was returned by a Copy call; the wrapper takes that
    // reference and releases it.
    let info: CFDictionary<CFString, CFType> =
        unsafe { CFDictionary::wrap_under_create_rule(info) };
    let text = |key: CFStringRef| -> Option<String> {
        // SAFETY: the keys are constant CFStrings exported by Security.framework.
        let key = unsafe { CFString::wrap_under_get_rule(key) };
        info.find(&key)
            .and_then(|value| value.downcast::<CFString>())
            .map(|value| value.to_string())
    };
    // SAFETY: reading the addresses of two framework-exported statics.
    let (team_key, id_key) = unsafe { (kSecCodeInfoTeamIdentifier, kSecCodeInfoIdentifier) };
    Some(SignerId { team_id: text(team_key)?, identifier: text(id_key)? })
}

/// The running process `pid` as a `SecCode`.
fn guest(pid: i32) -> Option<Owned> {
    // SAFETY: `kSecGuestAttributePid` is a constant CFString exported by
    // Security.framework; get-rule wrapping retains it for this use.
    let key = unsafe { CFString::wrap_under_get_rule(kSecGuestAttributePid) };
    let attributes: CFDictionary<CFType, CFType> =
        CFDictionary::from_CFType_pairs(&[(key.as_CFType(), CFNumber::from(pid).as_CFType())]);
    let mut code: SecCodeRef = ptr::null_mut();
    // SAFETY: a null host means the system's guests; `attributes` is a live
    // dictionary and `code` a valid out pointer.
    let status = unsafe {
        SecCodeCopyGuestWithAttributes(
            ptr::null_mut(),
            attributes.as_concrete_TypeRef(),
            SEC_CS_DEFAULT_FLAGS,
            &raw mut code,
        )
    };
    let owned = Owned(code.cast_const().cast());
    (status == 0 && !code.is_null()).then_some(owned)
}

/// True when the `SecCode` `code` satisfies `requirement` now.
fn satisfies(code: &Owned, requirement: &str) -> bool {
    let text = CFString::new(requirement);
    let mut parsed: SecRequirementRef = ptr::null_mut();
    // SAFETY: `text` is a live CFString and `parsed` a valid out pointer.
    let status = unsafe {
        SecRequirementCreateWithString(
            text.as_concrete_TypeRef(),
            SEC_CS_DEFAULT_FLAGS,
            &raw mut parsed,
        )
    };
    let _requirement = Owned(parsed.cast_const().cast());
    if status != 0 || parsed.is_null() {
        return false;
    }
    // SAFETY: both references are live and owned by their guards.
    unsafe { SecCodeCheckValidity(code.0.cast_mut().cast(), SEC_CS_DEFAULT_FLAGS, parsed) == 0 }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::path::Path;

    use core_foundation::url::CFURL;
    use security_framework_sys::code_signing::{
        SecStaticCodeCheckValidity, SecStaticCodeCreateWithPath, SecStaticCodeRef,
    };

    use super::*;

    /// The on-disk signature of `path` against `requirement`: the positive
    /// case for the requirement without running Ollama.
    fn file_satisfies(path: &Path, requirement: &str) -> bool {
        let Some(url) = CFURL::from_path(path, false) else {
            return false;
        };
        let mut code: SecStaticCodeRef = ptr::null_mut();
        // SAFETY: `url` is a live CFURL and `code` a valid out pointer.
        let status = unsafe {
            SecStaticCodeCreateWithPath(
                url.as_concrete_TypeRef(),
                SEC_CS_DEFAULT_FLAGS,
                &raw mut code,
            )
        };
        let _code = Owned(code.cast_const().cast());
        if status != 0 || code.is_null() {
            return false;
        }
        let text = CFString::new(requirement);
        let mut parsed: SecRequirementRef = ptr::null_mut();
        // SAFETY: `text` is a live CFString and `parsed` a valid out pointer.
        let status = unsafe {
            SecRequirementCreateWithString(
                text.as_concrete_TypeRef(),
                SEC_CS_DEFAULT_FLAGS,
                &raw mut parsed,
            )
        };
        let _requirement = Owned(parsed.cast_const().cast());
        if status != 0 || parsed.is_null() {
            return false;
        }
        // SAFETY: both references are live and owned by the guards above.
        unsafe { SecStaticCodeCheckValidity(code, SEC_CS_DEFAULT_FLAGS, parsed) == 0 }
    }

    #[test]
    fn the_installed_ollama_binary_satisfies_the_requirement_and_apple_binaries_do_not() {
        let requirement = format!("{DEVELOPER_ID_REQUIREMENT} and certificate leaf[subject.OU] = \"3MU9H2V9Y9\" and identifier \"ai.ollama.ollama\"");
        assert!(
            !file_satisfies(Path::new("/bin/ls"), &requirement),
            "an Apple binary is not Ollama"
        );
        let ollama = Path::new("/Applications/Ollama.app/Contents/Resources/ollama");
        if ollama.exists() {
            assert!(file_satisfies(ollama, &requirement), "Ollama's own signed binary passes");
        } else {
            eprintln!("Ollama.app is not installed: the positive case is not checked");
        }
    }

    #[test]
    fn this_process_is_found_listening_on_its_own_port() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let pids = listening_pids(addr).expect("process table");
        let me = i32::try_from(std::process::id()).expect("pid");
        assert_eq!(pids, vec![me], "the layout reads the right port and address");
        // Another address on the same port: not this listener.
        let other = SocketAddr::from(([127, 0, 0, 2], addr.port()));
        assert_eq!(listening_pids(other).expect("table"), Vec::<i32>::new());
        drop(listener);
        assert_eq!(listening_pids(addr).expect("table"), Vec::<i32>::new(), "closed: no listener");
    }

    #[test]
    fn an_ipv6_wildcard_listener_is_found_for_the_loopback_address() {
        let Ok(listener) = TcpListener::bind("[::]:0") else {
            return; // no IPv6 on this host
        };
        let port = listener.local_addr().expect("addr").port();
        let me = i32::try_from(std::process::id()).expect("pid");
        let v6 = SocketAddr::from((Ipv6Addr::LOCALHOST, port));
        assert_eq!(listening_pids(v6).expect("table"), vec![me]);
    }

    #[test]
    fn the_path_of_this_process_is_its_test_binary() {
        let me = i32::try_from(std::process::id()).expect("pid");
        let path = pid_path(me).expect("path");
        let current = std::env::current_exe().expect("exe");
        assert_eq!(
            std::fs::canonicalize(path).expect("canonical"),
            std::fs::canonicalize(current).expect("canonical")
        );
    }

    #[test]
    fn this_unsigned_test_process_has_no_developer_id_signer() {
        let me = i32::try_from(std::process::id()).expect("pid");
        assert!(!pid_satisfies(me, DEVELOPER_ID_REQUIREMENT));
        assert_eq!(developer_id_signer(me), None, "the test binary has no Developer ID");
        // The check itself works: every process satisfies a trivially true requirement.
        assert!(pid_satisfies(me, "always"));
        assert!(!pid_satisfies(me, "never"));
        assert!(!pid_satisfies(me, "this is not a requirement"));
    }
}

#[cfg(test)]
mod trait_tests {
    use std::net::TcpListener;

    use super::*;

    #[test]
    fn the_trait_reports_this_process_with_its_path_and_no_signer() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let pids = MacProcess.tcp_listeners(listener.local_addr().expect("addr")).expect("probe");
        assert_eq!(pids, vec![std::process::id()]);
        assert!(MacProcess.exe_path(pids[0]).is_ok());
        assert_eq!(MacProcess.code_signer(pids[0]), None);
        assert_eq!(MacProcess.exe_path(u32::MAX).err(), Some(ProcessError::NotFound));
    }
}
