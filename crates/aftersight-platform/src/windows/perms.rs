//! Owner-only access on Windows: a protected DACL (no inheritance from the
//! parent) that grants full control to the current user and to SYSTEM only.
//!
//! SYSTEM is kept on purpose: Windows services that run as SYSTEM (the
//! indexer, Defender, Volume Shadow Copy, backup) already have every file on
//! the disk through privileges, and removing it breaks backup and antivirus
//! without stopping an administrator (T29, PLATFORM_SUPPORT.md).
//!
//! The data directory is refused on a network share and inside a OneDrive
//! folder: sync would upload the encrypted data and breaks the atomic renames
//! the stores rely on.

use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf, Prefix};

use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW,
    SetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows::Win32::Security::{
    AclSizeInformation, GetAce, GetAclInformation, GetSecurityDescriptorDacl, ACCESS_ALLOWED_ACE,
    ACE_HEADER, ACL, ACL_SIZE_INFORMATION, DACL_SECURITY_INFORMATION, INHERITED_ACE,
    OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
};
use windows::Win32::Storage::FileSystem::GetDriveTypeW;

use super::util::{ace_sid, current_user_sid, sid_string, Local, Wide};
use crate::perms::{PermError, PermReport, SecurePerms, MAX_LISTED};

/// `LocalSystem`.
const SYSTEM_SID: &str = "S-1-5-18";
/// Groups whose presence in a DACL means "not owner-only", named in reports.
const BROAD_SIDS: [(&str, &str); 4] = [
    ("S-1-1-0", "Everyone"),
    ("S-1-5-32-545", "Users"),
    ("S-1-5-11", "Authenticated Users"),
    ("S-1-5-32-546", "Guests"),
];
/// `ACCESS_ALLOWED_ACE_TYPE`.
const ACCESS_ALLOWED: u8 = 0;
/// `DRIVE_REMOTE` from `GetDriveTypeW`.
const DRIVE_REMOTE: u32 = 4;
/// Cloud Files placeholder attributes (OneDrive Files On-Demand and other
/// sync providers set these on synced folders and files).
const CLOUD_ATTRIBUTES: u32 = 0x0004_0000 // FILE_ATTRIBUTE_RECALL_ON_OPEN
    | 0x0008_0000 // FILE_ATTRIBUTE_PINNED
    | 0x0010_0000 // FILE_ATTRIBUTE_UNPINNED
    | 0x0040_0000; // FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
/// `FILE_ATTRIBUTE_REPARSE_POINT`: symlinks, junctions, mount points.
const REPARSE_POINT: u32 = 0x0400;
/// How deep `verify` walks a directory.
const MAX_DEPTH: usize = 8;

const NETWORK_GUIDANCE: &str = "the data folder is on a network share; Aftersight keeps its data on a local disk only. Use the default folder, %LOCALAPPDATA%\\Aftersight";
const SYNCED_GUIDANCE: &str = "the data folder is inside a OneDrive-synced folder, which would upload the encrypted data and break atomic saves. Use the default folder, %LOCALAPPDATA%\\Aftersight (never synced)";

/// The Windows owner-only permissions.
#[derive(Clone, Debug, Default)]
pub struct WindowsPerms {
    /// Folders treated as synced. Empty means "read the OneDrive environment
    /// variables" (`OneDrive`, `OneDriveConsumer`, `OneDriveCommercial`).
    sync_roots: Vec<PathBuf>,
}

impl WindowsPerms {
    /// Detects OneDrive from the environment.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Treats `roots` as synced folders instead of the OneDrive environment.
    #[must_use]
    pub fn with_sync_roots(roots: Vec<PathBuf>) -> Self {
        Self { sync_roots: roots }
    }

    fn roots(&self) -> Vec<PathBuf> {
        if !self.sync_roots.is_empty() {
            return self.sync_roots.clone();
        }
        ["OneDrive", "OneDriveConsumer", "OneDriveCommercial"]
            .iter()
            .filter_map(std::env::var_os)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .collect()
    }

    /// Why `path` may not hold Aftersight data, with what to do instead.
    /// `None` when the location is acceptable.
    #[must_use]
    pub fn refusal_reason(&self, path: &Path) -> Option<&'static str> {
        if is_network(path) == Some(true) {
            return Some(NETWORK_GUIDANCE);
        }
        if self.is_synced(path) {
            return Some(SYNCED_GUIDANCE);
        }
        None
    }

    fn is_synced(&self, path: &Path) -> bool {
        let lower = |p: &Path| p.to_string_lossy().to_lowercase().trim_end_matches('\\').to_owned();
        let target = lower(path);
        let under_root = self.roots().iter().any(|root| {
            let root = lower(root);
            !root.is_empty() && (target == root || target.starts_with(&format!("{root}\\")))
        });
        under_root
            || path.ancestors().any(|ancestor| {
                std::fs::symlink_metadata(ancestor)
                    .is_ok_and(|meta| meta.file_attributes() & CLOUD_ATTRIBUTES != 0)
            })
    }
}

/// `Some(true)` for UNC paths and mapped network drives.
fn is_network(path: &Path) -> Option<bool> {
    match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::UNC(..) | Prefix::VerbatimUNC(..) => Some(true),
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                let root = Wide::new(format!("{}:\\", char::from(letter)))?;
                // SAFETY: `root` is a NUL-terminated drive root that outlives
                // the call; GetDriveTypeW only reads it.
                Some(unsafe { GetDriveTypeW(root.pcwstr()) } == DRIVE_REMOTE)
            }
            Prefix::DeviceNS(_) | Prefix::Verbatim(_) => None,
        },
        _ => None,
    }
}

fn is_reparse(meta: &std::fs::Metadata) -> bool {
    meta.file_type().is_symlink() || meta.file_attributes() & REPARSE_POINT != 0
}

/// A file's owner and DACL, freed on drop.
struct Security {
    _descriptor: Local,
    owner: PSID,
    dacl: *mut ACL,
}

impl Security {
    fn read(path: &Path) -> Option<Self> {
        let wide = Wide::new(path)?;
        let mut owner = PSID::default();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `wide` outlives the call; the out pointers are valid. The
        // owner and DACL point into `descriptor`, which `Local` frees after
        // every use of them (they live in the same struct).
        let status = unsafe {
            GetNamedSecurityInfoW(
                wide.pcwstr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                Some(&raw mut owner),
                None,
                Some(&raw mut dacl),
                None,
                &raw mut descriptor,
            )
        };
        if status != ERROR_SUCCESS {
            return None;
        }
        Some(Self { _descriptor: Local(descriptor.0), owner, dacl })
    }

    fn owner(&self) -> Option<String> {
        sid_string(self.owner)
    }

    /// `(sid, inherited)` for every allow entry; `None` for a NULL DACL
    /// (everyone has full access) or an entry type this reader does not know.
    fn allowed(&self) -> Option<Vec<(String, bool)>> {
        if self.dacl.is_null() {
            return None;
        }
        let mut size = ACL_SIZE_INFORMATION::default();
        // SAFETY: `dacl` points into the live descriptor; `size` is a valid,
        // correctly sized out buffer for AclSizeInformation.
        unsafe {
            GetAclInformation(
                self.dacl,
                (&raw mut size).cast(),
                u32::try_from(std::mem::size_of::<ACL_SIZE_INFORMATION>()).ok()?,
                AclSizeInformation,
            )
        }
        .ok()?;
        let mut entries = Vec::new();
        for index in 0..size.AceCount {
            let mut ace: *mut core::ffi::c_void = std::ptr::null_mut();
            // SAFETY: `index` is below the ACE count of this live DACL.
            unsafe { GetAce(self.dacl, index, &raw mut ace) }.ok()?;
            // SAFETY: every ACE starts with an ACE_HEADER.
            let header = unsafe { &*ace.cast::<ACE_HEADER>() };
            let inherited = u32::from(header.AceFlags) & INHERITED_ACE.0 != 0;
            match header.AceType {
                ACCESS_ALLOWED => {
                    // SAFETY: the type says this is an ACCESS_ALLOWED_ACE,
                    // whose SID starts at `SidStart` inside the ACE.
                    let allowed = unsafe { &*ace.cast::<ACCESS_ALLOWED_ACE>() };
                    entries.push((ace_sid(&raw const allowed.SidStart)?, inherited));
                }
                // Deny entries only take access away.
                1 => {}
                // Object, callback and other allow types: unknown, so loose.
                _ => return None,
            }
        }
        Some(entries)
    }
}

/// Applies a protected DACL from SDDL to `path`.
fn apply(path: &Path, directory: bool) -> Result<(), PermError> {
    let user = current_user_sid().ok_or(PermError::Io("the current user could not be read"))?;
    let inherit = if directory { "OICI" } else { "" };
    let sddl = format!("D:P(A;{inherit};FA;;;{user})(A;{inherit};FA;;;SY)");
    let sddl = Wide::new(&sddl).ok_or(PermError::Io("bad security descriptor"))?;
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `sddl` outlives the call; `descriptor` receives a LocalAlloc'd
    // descriptor that `_free` releases after the DACL inside it is used.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.pcwstr(),
            SDDL_REVISION_1,
            &raw mut descriptor,
            None,
        )
    }
    .map_err(|_| PermError::Io("the owner-only security descriptor could not be built"))?;
    let _free = Local(descriptor.0);
    let mut present = windows::core::BOOL::default();
    let mut defaulted = windows::core::BOOL::default();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    // SAFETY: `descriptor` is the live descriptor built above; out pointers are valid.
    unsafe {
        GetSecurityDescriptorDacl(descriptor, &raw mut present, &raw mut dacl, &raw mut defaulted)
    }
    .map_err(|_| PermError::Io("the owner-only DACL could not be read"))?;
    let wide = Wide::new(path).ok_or(PermError::NotPlain("the path holds a NUL"))?;
    // SAFETY: `wide` outlives the call and `dacl` points into the live
    // descriptor. PROTECTED_DACL stops inheritance from the parent.
    let status = unsafe {
        SetNamedSecurityInfoW(
            wide.pcwstr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(dacl),
            None,
        )
    };
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(PermError::Io("Windows refused the owner-only access list"))
    }
}

fn check_owner(path: &Path) -> Result<(), PermError> {
    let user = current_user_sid().ok_or(PermError::Io("the current user could not be read"))?;
    let owner = Security::read(path).and_then(|security| security.owner());
    if owner.as_deref() == Some(user.as_str()) {
        Ok(())
    } else {
        Err(PermError::NotOwner)
    }
}

/// True when every allow entry is the current user or SYSTEM.
fn owner_only(entries: &[(String, bool)], user: &str) -> bool {
    entries.iter().all(|(sid, _)| sid == user || sid == SYSTEM_SID)
}

impl SecurePerms for WindowsPerms {
    fn secure_dir(&self, path: &Path) -> Result<(), PermError> {
        if let Some(reason) = self.refusal_reason(path) {
            return Err(PermError::Location(reason));
        }
        match std::fs::symlink_metadata(path) {
            Ok(meta) if is_reparse(&meta) => {
                return Err(PermError::NotPlain("the directory is a link or junction"));
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(PermError::NotPlain("the path is not a directory"))
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir_all(path)
                    .map_err(|_| PermError::Io("the directory could not be created"))?;
            }
            Err(_) => return Err(PermError::Io("the directory could not be read")),
        }
        check_owner(path)?;
        apply(path, true)
    }

    fn secure_file(&self, path: &Path) -> Result<(), PermError> {
        let meta = std::fs::symlink_metadata(path)
            .map_err(|_| PermError::Io("the file could not be read"))?;
        if is_reparse(&meta) {
            return Err(PermError::NotPlain("the file is a link"));
        }
        if !meta.is_file() {
            return Err(PermError::NotPlain("the path is not a file"));
        }
        check_owner(path)?;
        apply(path, false)
    }

    fn verify(&self, path: &Path) -> PermReport {
        let mut report = PermReport {
            network_mount: is_network(path),
            synced_folder: Some(self.is_synced(path)),
            ..PermReport::default()
        };
        let Ok(meta) = std::fs::symlink_metadata(path) else { return report };
        report.exists = true;
        report.is_symlink = is_reparse(&meta);
        let Some(user) = current_user_sid() else { return report };
        if let Some(security) = Security::read(path) {
            report.owned_by_current_user = security.owner().as_deref() == Some(user.as_str());
            match security.allowed() {
                Some(entries) => {
                    report.owner_only = owner_only(&entries, &user);
                    report.broad_access = BROAD_SIDS
                        .iter()
                        .filter(|(sid, _)| entries.iter().any(|(granted, _)| granted == sid))
                        .map(|(_, name)| (*name).to_owned())
                        .collect();
                    report.inherited_entries =
                        Some(entries.iter().any(|(_, inherited)| *inherited));
                }
                None => report.inherited_entries = None,
            }
        }
        if meta.is_dir() && !report.is_symlink {
            walk(path, path, &user, 0, &mut report.loose_entries);
        }
        report
    }
}

/// Lists entries under `dir` that are links, not owned by `user`, or grant
/// access to anyone but `user` and SYSTEM (inherited entries from our own
/// protected directory are expected and fine).
fn walk(root: &Path, dir: &Path, user: &str, depth: usize, loose: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        if loose.len() >= MAX_LISTED {
            return;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
        let relative = path.strip_prefix(root).map(Path::to_path_buf).unwrap_or_default();
        let security = Security::read(&path);
        let fine = !is_reparse(&meta)
            && security.as_ref().is_some_and(|security| {
                security.owner().as_deref() == Some(user)
                    && security.allowed().is_some_and(|entries| owner_only(&entries, user))
            });
        if !fine {
            loose.push(relative);
        } else if meta.is_dir() && depth + 1 < MAX_DEPTH {
            walk(root, &path, user, depth + 1, loose);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{is_network, owner_only, WindowsPerms};
    use crate::perms::SecurePerms;

    #[test]
    fn unc_paths_are_network_and_local_disks_are_not() {
        assert_eq!(is_network(Path::new(r"\\server\share\Aftersight")), Some(true));
        assert_eq!(is_network(Path::new(r"\\?\UNC\server\share\Aftersight")), Some(true));
        let local = std::env::temp_dir();
        assert_eq!(is_network(&local), Some(false), "{}", local.display());
    }

    #[test]
    fn a_onedrive_folder_is_refused_with_guidance() {
        let root = PathBuf::from(r"C:\Users\someone\OneDrive");
        let perms = WindowsPerms::with_sync_roots(vec![root.clone()]);
        let reason = perms.refusal_reason(&root.join("Aftersight")).expect("refused");
        assert!(reason.contains("OneDrive") && reason.contains("LOCALAPPDATA"));
        assert!(perms.refusal_reason(Path::new(r"C:\Users\someone\OneDriveX\a")).is_none());
        let reason = perms.refusal_reason(Path::new(r"\\server\share\a")).expect("refused");
        assert!(reason.contains("network share"));
    }

    #[test]
    fn owner_only_means_the_user_and_system_alone() {
        let user = "S-1-5-21-1-2-3-1001";
        let entry = |sid: &str| (sid.to_owned(), false);
        assert!(owner_only(&[entry(user), entry("S-1-5-18")], user));
        assert!(!owner_only(&[entry(user), entry("S-1-5-32-545")], user));
        assert!(!owner_only(&[entry(user), entry("S-1-1-0")], user));
    }

    #[test]
    fn secured_paths_verify_as_owner_only() {
        let temp = tempfile::tempdir().expect("temp");
        let dir = temp.path().join("data");
        let perms = WindowsPerms::with_sync_roots(vec![PathBuf::from(r"Z:\never-synced")]);
        perms.secure_dir(&dir).expect("secure dir");
        std::fs::write(dir.join("f"), b"x").expect("write");
        perms.secure_file(&dir.join("f")).expect("secure file");
        let report = perms.verify(&dir);
        assert!(report.is_secure(), "{report:?}");
        assert_eq!(report.inherited_entries, Some(false), "protected DACL");
    }
}
