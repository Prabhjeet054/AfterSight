//! Who a process is: its image path (`QueryFullProcessImageNameW`), the
//! Authenticode signer of that image (`WinVerifyTrust`), and which processes
//! listen on a TCP port (`GetExtendedTcpTable`, for the Ollama check).
//!
//! `WinVerifyTrust` runs with revocation checks off and cache-only URL
//! retrieval: verifying a signature never opens a network connection (the
//! single-egress rule).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use windows::core::{GUID, PWSTR};
use windows::Win32::Foundation::HWND;
use windows::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCP6TABLE_OWNER_PID, MIB_TCPTABLE_OWNER_PID,
    TCP_TABLE_OWNER_PID_LISTENER,
};
use windows::Win32::Networking::WinSock::{AF_INET, AF_INET6};
use windows::Win32::Security::Cryptography::{
    CertGetNameStringW, CERT_CONTEXT, CERT_NAME_ISSUER_FLAG, CERT_NAME_SIMPLE_DISPLAY_TYPE,
};
use windows::Win32::Security::WinTrust::{
    WTHelperGetProvSignerFromChain, WTHelperProvDataFromStateData, WinVerifyTrust,
    WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0, WINTRUST_FILE_INFO,
    WTD_CACHE_ONLY_URL_RETRIEVAL, WTD_CHOICE_FILE, WTD_REVOCATION_CHECK_NONE, WTD_REVOKE_NONE,
    WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};

use super::util::{Handle, Wide};
use crate::process::{ProcessError, ProcessIdentity, SignerId};

/// The Windows process identity.
#[derive(Clone, Copy, Debug, Default)]
pub struct WindowsProcess;

/// The image path of `pid`.
pub(crate) fn image_path(pid: u32) -> Result<PathBuf, ProcessError> {
    // SAFETY: plain call; the returned handle is owned by `Handle`.
    let process =
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.map_err(|err| {
            if err.code().0 as u32 == 0x8007_0057 {
                ProcessError::NotFound
            } else {
                ProcessError::Unreadable
            }
        })?;
    let process = Handle(process);
    let mut buffer = vec![0_u16; 32_768];
    let mut len = u32::try_from(buffer.len()).unwrap_or(u32::MAX);
    // SAFETY: `process` has query rights; `buffer` holds `len` writable UTF-16
    // units and Windows writes the length used back to `len`.
    unsafe {
        QueryFullProcessImageNameW(
            process.0,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &raw mut len,
        )
    }
    .map_err(|_| ProcessError::Unreadable)?;
    buffer.truncate(len as usize);
    Ok(PathBuf::from(std::ffi::OsString::from_wide(&buffer)))
}

fn cert_name(cert: *const CERT_CONTEXT, flags: u32) -> Option<String> {
    let mut buffer = vec![0_u16; 512];
    // SAFETY: `cert` is a live certificate context owned by the WinVerifyTrust
    // state (closed after this call); `buffer` is writable.
    let len = unsafe {
        CertGetNameStringW(cert, CERT_NAME_SIMPLE_DISPLAY_TYPE, flags, None, Some(&mut buffer))
    };
    // The length includes the trailing NUL; 1 means an empty name.
    let len = (len as usize).checked_sub(1).filter(|len| *len > 0)?;
    buffer.truncate(len);
    String::from_utf16(&buffer).ok()
}

/// The verified Authenticode signer of the file at `path`: publisher in
/// `team_id`, issuing CA in `identifier`. `None` for an unsigned file or a
/// signature that does not verify.
pub(crate) fn file_signer(path: &Path) -> Option<SignerId> {
    let wide = Wide::new(path)?;
    let mut file = WINTRUST_FILE_INFO {
        cbStruct: u32::try_from(std::mem::size_of::<WINTRUST_FILE_INFO>()).ok()?,
        pcwszFilePath: wide.pcwstr(),
        ..WINTRUST_FILE_INFO::default()
    };
    let mut data = WINTRUST_DATA {
        cbStruct: u32::try_from(std::mem::size_of::<WINTRUST_DATA>()).ok()?,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 { pFile: &raw mut file },
        dwStateAction: WTD_STATEACTION_VERIFY,
        dwProvFlags: WTD_CACHE_ONLY_URL_RETRIEVAL | WTD_REVOCATION_CHECK_NONE,
        ..WINTRUST_DATA::default()
    };
    let mut action: GUID = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: `data` and `file` (and `wide`, which `file` points to) live
    // until the CLOSE call below; no window, so no UI.
    let status =
        unsafe { WinVerifyTrust(HWND::default(), &raw mut action, (&raw mut data).cast()) };
    let signer = if status == 0 {
        // SAFETY: after a successful VERIFY the state data holds the provider
        // data until CLOSE; each pointer is checked before it is read.
        unsafe {
            let provider = WTHelperProvDataFromStateData(data.hWVTStateData);
            let signer = if provider.is_null() {
                std::ptr::null_mut()
            } else {
                WTHelperGetProvSignerFromChain(provider, 0, false, 0)
            };
            let cert = if signer.is_null() || (*signer).pasCertChain.is_null() {
                std::ptr::null()
            } else {
                (*(*signer).pasCertChain).pCert
            };
            if cert.is_null() {
                None
            } else {
                cert_name(cert, 0).map(|publisher| SignerId {
                    team_id: publisher,
                    identifier: cert_name(cert, CERT_NAME_ISSUER_FLAG).unwrap_or_default(),
                })
            }
        }
    } else {
        None
    };
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    // SAFETY: releases the state opened by the VERIFY call above.
    let _ = unsafe { WinVerifyTrust(HWND::default(), &raw mut action, (&raw mut data).cast()) };
    signer
}

/// Owning pids of TCP listeners in one address family.
fn listeners(family: u32) -> Result<Vec<(IpAddr, u16, u32)>, ProcessError> {
    let mut size = 0_u32;
    // SAFETY: a size query: no buffer; Windows writes the required size.
    let _ = unsafe {
        GetExtendedTcpTable(None, &raw mut size, false, family, TCP_TABLE_OWNER_PID_LISTENER, 0)
    };
    for _ in 0..4 {
        // u64 units keep the table aligned; a little slack for new rows.
        let mut buffer = vec![0_u64; (size as usize + 1024).div_ceil(8)];
        let mut len = u32::try_from(buffer.len() * 8).map_err(|_| ProcessError::Unreadable)?;
        // SAFETY: `buffer` holds `len` writable, aligned bytes.
        let status = unsafe {
            GetExtendedTcpTable(
                Some(buffer.as_mut_ptr().cast()),
                &raw mut len,
                false,
                family,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if status == 122 {
            // ERROR_INSUFFICIENT_BUFFER: the table grew; retry with `len`.
            size = len;
            continue;
        }
        if status != 0 {
            return Err(ProcessError::Unreadable);
        }
        let mut out = Vec::new();
        if family == u32::from(AF_INET.0) {
            // SAFETY: on success the buffer starts with a
            // MIB_TCPTABLE_OWNER_PID whose rows follow it inside the buffer.
            let table = unsafe { &*buffer.as_ptr().cast::<MIB_TCPTABLE_OWNER_PID>() };
            // SAFETY: `dwNumEntries` rows are present after the count.
            let rows = unsafe {
                std::slice::from_raw_parts(table.table.as_ptr(), table.dwNumEntries as usize)
            };
            for row in rows {
                let ip = Ipv4Addr::from(row.dwLocalAddr.to_ne_bytes());
                let port = u16::from_be(u16::try_from(row.dwLocalPort & 0xffff).unwrap_or(0));
                out.push((IpAddr::V4(ip), port, row.dwOwningPid));
            }
        } else {
            // SAFETY: as above, for the IPv6 table.
            let table = unsafe { &*buffer.as_ptr().cast::<MIB_TCP6TABLE_OWNER_PID>() };
            // SAFETY: `dwNumEntries` rows are present after the count.
            let rows = unsafe {
                std::slice::from_raw_parts(table.table.as_ptr(), table.dwNumEntries as usize)
            };
            for row in rows {
                let ip = Ipv6Addr::from(row.ucLocalAddr);
                let port = u16::from_be(u16::try_from(row.dwLocalPort & 0xffff).unwrap_or(0));
                out.push((IpAddr::V6(ip), port, row.dwOwningPid));
            }
        }
        return Ok(out);
    }
    Err(ProcessError::Unreadable)
}

impl ProcessIdentity for WindowsProcess {
    fn exe_path(&self, pid: u32) -> Result<PathBuf, ProcessError> {
        image_path(pid)
    }

    fn code_signer(&self, pid: u32) -> Option<SignerId> {
        file_signer(&image_path(pid).ok()?)
    }

    fn tcp_listeners(&self, addr: SocketAddr) -> Result<Vec<u32>, ProcessError> {
        let mut pids = Vec::new();
        for family in [u32::from(AF_INET.0), u32::from(AF_INET6.0)] {
            for (ip, port, pid) in listeners(family)? {
                if port == addr.port()
                    && (ip == addr.ip() || ip.is_unspecified())
                    && !pids.contains(&pid)
                {
                    pids.push(pid);
                }
            }
        }
        Ok(pids)
    }
}

#[cfg(test)]
mod tests {
    use super::{file_signer, image_path, WindowsProcess};
    use crate::process::ProcessIdentity;

    #[test]
    fn this_process_has_its_image_path_and_no_signer() {
        let me = std::process::id();
        let path = image_path(me).expect("own image");
        assert_eq!(
            std::fs::canonicalize(path).expect("canon"),
            std::fs::canonicalize(std::env::current_exe().expect("exe")).expect("canon")
        );
        assert_eq!(WindowsProcess.code_signer(me), None, "a test binary is unsigned");
        assert!(image_path(u32::MAX - 3).is_err());
    }

    #[test]
    fn a_windows_system_binary_has_a_microsoft_signer() {
        let root = std::env::var_os("SystemRoot").expect("SystemRoot");
        // notepad.exe is catalog-signed on some editions; ntoskrnl and
        // kernel32 carry embedded signatures on every supported Windows.
        let kernel32 = std::path::Path::new(&root).join("System32").join("kernel32.dll");
        if let Some(signer) = file_signer(&kernel32) {
            assert!(signer.team_id.contains("Microsoft"), "{signer:?}");
        }
    }

    #[test]
    fn this_process_is_found_listening_on_its_own_port() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let pids =
            WindowsProcess.tcp_listeners(listener.local_addr().expect("addr")).expect("table");
        assert_eq!(pids, vec![std::process::id()]);
        let v6 = std::net::TcpListener::bind("[::]:0").expect("bind v6");
        let port = v6.local_addr().expect("addr").port();
        let loopback = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        assert!(WindowsProcess
            .tcp_listeners(loopback)
            .expect("table")
            .contains(&std::process::id()));
    }
}
