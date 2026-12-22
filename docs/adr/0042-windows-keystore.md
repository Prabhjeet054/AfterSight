# ADR 0042: Windows keystore: TPM-wrapped master key via CNG, DPAPI fallback

## Status

Accepted (Phase 2 design, Prompt 02). Plan number: "ADR 0020". Implemented by P2-05. P2-05 records the exact `windows`-crate API names and signatures it used, verified against current Microsoft documentation, in an "As built" section here.

## Context

On macOS the 256-bit master key lives in the login Keychain with `kSecAttrAccessibleWhenUnlockedThisDeviceOnly` ([ADR 0008](0008-key-hierarchy.md)). Windows has no exact equivalent. Two options exist without extra software:

- **DPAPI** (`CryptProtectData` in user scope) encrypts a blob with a key derived from the user's logon credentials. It is always available. Any process running as the same user can call `CryptUnprotectData` on the blob; the optional entropy value is a speed bump, not a secret, because it ships in our binary.
- **The Microsoft Platform Crypto Provider** (CNG over the TPM) can hold a non-exportable key per user. Wrapping the master key with it binds the data to this machine's TPM: copying the data directory and the DPAPI-equivalent secrets to another machine is useless. A same-user process can still ask the TPM to unwrap while the user is logged in.

Neither protects against same-user malware (T16). TPM wrapping does protect against offline copies of the disk and the user profile (T08), which DPAPI alone does not if the attacker also has the user's password.

## Decision

1. **Preferred:** on first run, create a non-exportable RSA or ECDH key in the Microsoft Platform Crypto Provider for the current user and use it to wrap the 32-byte master key. Store the wrapped blob at `data_dir\keys\master.wrapped` with an owner-only protected DACL ([ADR 0041](0041-platform-abstraction-and-conformance.md) `SecurePerms`).
2. **Fallback:** when there is no TPM or the provider errors at creation time, wrap with DPAPI in user scope with `CRYPTPROTECT_UI_FORBIDDEN` and a fixed application entropy value.
3. `KeyStore::kind()` reports `Tpm` or `Dpapi`. Health, `aftersight doctor` and the onboarding screen show it, so the user knows which protection they have.
4. **No silent downgrade.** A data directory created with TPM wrapping whose key later fails to unwrap (TPM cleared, motherboard replaced, BitLocker recovery) is `KeyUnavailable` with recovery guidance. The daemon never falls back to DPAPI and never creates a new key for an existing data directory.
5. The master key is held in `zeroize`/`secrecy` buffers as on macOS (S5). The data directory is `%LOCALAPPDATA%\Aftersight`, never Roaming, so the wrapped blob does not follow a roaming profile.
6. Delete-all removes the TPM key and the wrapped blob (crypto-shred, P2-29).

## Consequences

- TPM-backed installs cannot be restored on another machine from a file backup. This matches "ThisDeviceOnly" on macOS and is documented in TESTERS.md and PLATFORM_SUPPORT.md.
- DPAPI-only machines (no TPM 2.0, some VMs) have weaker offline protection; the UI says so.
- Same-user malware can unwrap through the TPM or DPAPI while the user is logged in. This is the same boundary as macOS (T16, T51).
- Clearing the TPM loses the data, by design. Recovery means delete-all and a fresh start.

## Alternatives

- **Windows Credential Manager (`CredWrite`).** Rejected: stored under the same DPAPI protection with no TPM binding, and items can roam with enterprise credential roaming.
- **DPAPI only.** Rejected as the default: no hardware binding. Kept as the fallback.
- **Windows Hello / `KeyCredentialManager`** (user-presence gated key). Rejected for Phase 2: it would prompt at every daemon start, and the daemon must start at logon without UI. Revisit for an optional "require Hello to open history" mode later.
- **A passphrase mode as on Linux.** Not offered by default; Windows always has DPAPI. Could be added if users ask.

## As built (P2-05)

P2-05 implements every Windows platform trait in `crates/aftersight-platform/src/windows/` (not only the keystore, so this record covers all of them). It uses the official [`windows`](https://crates.io/crates/windows) crate **0.101.0**. Each name below was checked against the 0.101.0 bindings, which are generated from Microsoft's Win32 metadata, and against the Win32 documentation on learn.microsoft.com. Every `unsafe` block has a `// SAFETY:` comment and a unit or conformance test.

**Not run on Windows yet.** This was written and linted on macOS (`cargo clippy --target x86_64-pc-windows-msvc`, clean with `-D warnings`). No test has run on Windows. `docs/testing/windows-platform.md` is the run sheet.

### Keystore (`keystore.rs`, `tpm.rs`, `dpapi.rs`)

| Purpose | API (crate signature) |
| --- | --- |
| Open the TPM provider | `NCryptOpenStorageProvider(*mut NCRYPT_PROV_HANDLE, MS_PLATFORM_CRYPTO_PROVIDER, 0) -> Result<()>` |
| Create the per-user key | `NCryptCreatePersistedKey(prov, *mut NCRYPT_KEY_HANDLE, BCRYPT_RSA_ALGORITHM, name, 0, NCRYPT_FLAGS(0))`: RSA-2048, user scope (no `NCRYPT_MACHINE_KEY_FLAG`) |
| Properties | `NCryptSetProperty(key, NCRYPT_LENGTH_PROPERTY, &2048u32, ..)`, `NCRYPT_EXPORT_POLICY_PROPERTY` = 0 (non-exportable) |
| Persist | `NCryptFinalizeKey(key, NCRYPT_SILENT_FLAG)` |
| Open, delete, free | `NCryptOpenKey(..)` (`NTE_BAD_KEYSET` means no key), `NCryptDeleteKey(key, 0)`, `NCryptFreeObject(handle)` |
| Wrap / unwrap | `NCryptEncrypt` / `NCryptDecrypt(key, Option<&[u8]>, Option<*const c_void>, Option<&mut [u8]>, *mut u32, NCRYPT_PAD_OAEP_FLAG \| NCRYPT_SILENT_FLAG)` with `BCRYPT_OAEP_PADDING_INFO { pszAlgId: BCRYPT_SHA256_ALGORITHM, .. }` |
| DPAPI | `CryptProtectData(*const CRYPT_INTEGER_BLOB, description, Some(&entropy), None, None, CRYPTPROTECT_UI_FORBIDDEN, *mut CRYPT_INTEGER_BLOB) -> Result<()>` and `CryptUnprotectData(..)`; the output is freed with `LocalFree` after it is copied and zeroed |

- **Blob file:** `keys\master.wrapped`. It holds the magic `ASKW`, a version, the kind (1 = TPM, 2 = DPAPI), the TPM key name, then the wrapped bytes. A rotation writes `keys\master.pending.wrapped`.
- **Writes:** a new temp file, then `sync_all`, then an owner-only DACL, then a rename.
- **Entropy:** `com.aftersight.master-key.dpapi.v1`.
- **Unwrap:** only with the backend the blob records. A recorded TPM blob that fails to unwrap is `KeyStoreError::Unavailable`, and `is_available()` reports `Availability::Unavailable`. The daemon then exits with `StartFailureKind::KeyUnavailable` and recovery text. It never falls back and never creates a new key.
- **Fallback to DPAPI:** happens only when the first key is created (`WrapBackend::Auto`) and logs a warning. `WrapBackend::DpapiOnly` forces DPAPI for tests (Testing 05 item 1).
- **Cleared-TPM test hook:** `WindowsKeyStore::simulate_tpm_cleared()`, available only with the `testing` feature.
- **Shown to the user:** `kind()` reports the wrap recorded in the file (before the first key: TPM if the provider opens, else DPAPI). The daemon passes it to the API (`ApiDeps.keystore`), and the doctor's key check names it, for example "kept in the TPM" or "kept in Windows DPAPI". A failure gets recovery text for that store.

### Permissions and data folder (`perms.rs`, `util.rs`)

| Purpose | API |
| --- | --- |
| Build the protected DACL | `ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl, SDDL_REVISION_1, *mut PSECURITY_DESCRIPTOR, None)`, `GetSecurityDescriptorDacl(..)` |
| Apply | `SetNamedSecurityInfoW(path, SE_FILE_OBJECT, DACL_SECURITY_INFORMATION \| PROTECTED_DACL_SECURITY_INFORMATION, None, None, Some(dacl), None) -> WIN32_ERROR` |
| Read | `GetNamedSecurityInfoW(path, SE_FILE_OBJECT, OWNER \| DACL, Some(*mut PSID), None, Some(*mut *mut ACL), None, *mut PSECURITY_DESCRIPTOR)`, `GetAclInformation(.., AclSizeInformation)`, `GetAce` |
| SIDs | `OpenProcessToken`, `GetTokenInformation(TokenUser)`, `ConvertSidToStringSidW` |
| Network drive | `GetDriveTypeW(root) == DRIVE_REMOTE` (4), plus UNC path prefixes |
| Data folder | `SHGetKnownFolderPath(&FOLDERID_LocalAppData, KF_FLAG_DEFAULT, None) -> Result<PWSTR>`, freed with `CoTaskMemFree`, plus `\Aftersight` |

- **SDDL:** a directory gets `D:P(A;OICI;FA;;;<user SID>)(A;OICI;FA;;;SY)`; a file gets the same without `OICI`.
- **Why SYSTEM stays:** it already has every file through privileges. Removing it would break backup, Defender and Volume Shadow Copy without stopping an administrator (T29).
- **`verify()` reports:**
  - inherited ACEs (`INHERITED_ACE`);
  - any allow entry for someone other than the user and SYSTEM, with `Everyone`, `Users`, `Authenticated Users` and `Guests` named in `PermReport.broad_access`;
  - links and junctions;
  - loose children, up to 8 levels deep;
  - `network_mount`;
  - `synced_folder`.
- **Synced folders:** a folder counts as synced if it is under `%OneDrive%`, `%OneDriveConsumer%` or `%OneDriveCommercial%`, or if any ancestor has a Cloud Files placeholder attribute (`RECALL_ON_OPEN`, `RECALL_ON_DATA_ACCESS`, `PINNED` or `UNPINNED`).
- **Refusals:** `secure_dir` refuses network and synced locations with `PermError::Location(guidance)` before it creates anything.

### Local API pipe (`pipe.rs`)

- **Name:** `\\.\pipe\aftersight-<first 16 hex digits of SHA-256(user SID)>-<name>`.
- **Server:** tokio `ServerOptions` with `first_pipe_instance(true)` (`FILE_FLAG_FIRST_PIPE_INSTANCE`) and `reject_remote_clients(true)` (`PIPE_REJECT_REMOTE_CLIENTS`). It is created with `create_with_security_attributes_raw` and the SDDL `D:P(D;;GA;;;NU)(A;;GA;;;<user SID>)`.
- **Taken name:** if the name already exists, `ERROR_ACCESS_DENIED` or `ERROR_PIPE_BUSY` becomes `IpcError::InUse` (T52).
- **Server side:** `GetNamedPipeClientProcessId` identifies each client, and a client running as another user is dropped. The waiting instance stays in the listener until a client connects, so cancelling `accept` never frees the name. A new instance is always created before the old one is handed out or dropped, and a client that leaves before the connect completes (`ERROR_NO_DATA`) is skipped.
- **Client side:**
  1. `GetNamedPipeServerProcessId` identifies the server before anything is written.
  2. The server must run as the same user.
  3. Its image (`QueryFullProcessImageNameW`) must be in the install folder: the client's own folder, or `PipeIpc::with_install_dir`.
  4. Its Authenticode signer must match the client's: the same publisher and the same issuing CA (both unsigned in a dev build).
  5. If any check fails, the result is `IpcError::Unsafe`, and `LocalClient` reports its reason. The bearer token (S3) is unchanged and is sent only after these checks.
- **Wiring:** `aftersight_platform::ipc()` returns the pipe on Windows, so `aftersight-api` `listen` and `LocalClient` use it with no code change.
- **Limit:** `aftersight-fs`, `aftersight-api` and `aftersightd` do not build for Windows yet. `aftersight-fs` uses POSIX calls, and porting it is out of scope for P2-05. Until it builds, only the platform crate's own tests exercise the pipe.

### Session, power, process, autostart

- **Session:**
  - `WTSQuerySessionInformationW(None, WTS_CURRENT_SESSION, WTSSessionInfoEx, ..)` provides `SessionFlags`: `WTS_SESSIONSTATE_LOCK` = 0, `UNLOCK` = 1, and unknown counts as locked. Memory is freed with `WTSFreeMemory`.
  - `WTSConnectState` other than `WTSActive` means switched away. `GetSystemMetrics(SM_REMOTESESSION)` detects remote sessions.
  - Events: one message-only window (`RegisterClassW`, `CreateWindowExW(.., HWND_MESSAGE, ..)`) receives `WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION)` and maps each `WM_WTSSESSION_CHANGE` code to a `SessionEvent`:
    - `WTS_SESSION_LOCK`/`UNLOCK` → `Locked`/`Unlocked`
    - `WTS_REMOTE_CONNECT`/`DISCONNECT` → `RemoteConnected`/`RemoteDisconnected`
    - `WTS_CONSOLE_DISCONNECT`/`CONNECT` → `SwitchedAway`/`SwitchedBack`
  - Capture policy: the portable `capture_pause_reason(session, pause_on_lock, pause_on_remote)`. A new setting, `platform.windows.pause_on_remote_session` (default `true`), pauses capture in RDP sessions.
- **Power:**
  - `GetSystemPowerStatus` reads mains power from `ACLineStatus`. `BatteryFlag` 128 means no battery. `BatteryLifePercent` is 0–100, and 255 means unknown. `SystemStatusFlag == 1` means battery saver.
  - `PowerRegisterSuspendResumeNotification(DEVICE_NOTIFY_CALLBACK, &DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, ..)` reports `PBT_APMSUSPEND` (4) and `PBT_APMRESUMEAUTOMATIC` (18) as `PowerEvent`.
  - Thermal state is `Unknown`, because there is no unprivileged API. The governor treats it as normal.
- **Process:**
  - `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)` then `QueryFullProcessImageNameW(.., PROCESS_NAME_WIN32, ..)`.
  - Signer: `WinVerifyTrust(HWND(0), &WINTRUST_ACTION_GENERIC_VERIFY_V2, &WINTRUST_DATA { dwUIChoice: WTD_UI_NONE, fdwRevocationChecks: WTD_REVOKE_NONE, dwProvFlags: WTD_CACHE_ONLY_URL_RETRIEVAL | WTD_REVOCATION_CHECK_NONE, .. })` never touches the network. Then `WTHelperProvDataFromStateData`, `WTHelperGetProvSignerFromChain` and `CertGetNameStringW(CERT_NAME_SIMPLE_DISPLAY_TYPE[, CERT_NAME_ISSUER_FLAG])`. The publisher goes in `team_id` and the issuer in `identifier`.
  - TCP listeners: `GetExtendedTcpTable(.., AF_INET | AF_INET6, TCP_TABLE_OWNER_PID_LISTENER, 0)`.
- **Autostart:**
  - Never a service.
  - `RunKeyAutostart` (the default; setting `platform.windows.autostart = "run_key"`): `RegCreateKeyExW(HKEY_CURRENT_USER, Software\Microsoft\Windows\CurrentVersion\Run, ..)`, then `RegSetValueExW(REG_SZ, "\"<exe>\"")`, `RegDeleteValueW` and `RegGetValueW(RRF_RT_REG_SZ)`.
  - `LogonTaskAutostart` (`"logon_task"`): `%SystemRoot%\System32\schtasks.exe /Create /TN \<label> /XML <utf-16 file> /F`. The task XML has a `LogonTrigger` for the user SID, `LogonType` `InteractiveToken` and `RunLevel` `LeastPrivilege`. Removal is `/Delete`; the check is `/Query`.
- **Feature list** (`Cargo.toml`): Foundation, Graphics_Gdi, NetworkManagement_IpHelper, Networking_WinSock, Security (+ Authorization, Cryptography, Cryptography_Catalog, Cryptography_Sip, WinTrust), Storage_FileSystem, System_Com, System_LibraryLoader, System_Pipes, System_Power, System_Registry, System_RemoteDesktop, System_SystemServices, System_Threading, UI_Shell, UI_WindowsAndMessaging.
