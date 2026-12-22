# Windows platform layer

This is the run sheet for Testing 05. It checks `aftersight-platform` on Windows: key store, permissions, named pipe, session, power and autostart. The design and the exact API list are in [ADR 0042 "As built"](../adr/0042-windows-keystore.md#as-built-p2-05).

**Status: not run on Windows yet.** The code was written on macOS. It passes `cargo clippy -p aftersight-platform --target x86_64-pc-windows-msvc --all-targets --features testing -- -D warnings`, which compiles the tests and the probe but runs nothing. The results table at the end is empty until someone runs this sheet on real machines.

## Machines

- **Primary:** Windows 11 23H2 or later, x64, with TPM 2.0 (`tpm.msc` reports "The TPM is ready for use", specification version 2.0).
- **Optional:** a Windows 10 22H2 VM. Hyper-V with a virtual TPM covers the TPM path; without a virtual TPM only the DPAPI path runs.
- **A second local standard user** for item 3, for example `aftersight-test2`:

  ```powershell
  net user aftersight-test2 * /add    # as administrator; prompts for a password
  ```

- **For item 4:** a second PC with Remote Desktop Connection, and Remote Desktop enabled on the test machine (Settings → System → Remote Desktop). Windows 11 Home cannot host RDP: use Pro, Enterprise or Education.
- **For item 5:** OneDrive signed in, and an SMB share you can map (`\\server\share`).
- **Tools:** Rust 1.100 (MSVC toolchain), `cargo-nextest`, Git.

GitHub's `windows-2022` runner is not a substitute. It has no TPM, no interactive desktop to lock, no RDP and no second user. It runs only the crate's unit tests (`--lib --bins`, CI job `rust (windows-2022)`).

## Known limit: the daemon does not build on Windows yet

`aftersight-fs` uses POSIX calls, so `aftersight-api`, `aftersight-cli` and `aftersightd` don't compile for Windows. Porting it is separate work (`scripts/ci/windows-crates.txt`). Three checks stop at the platform layer until then:

- **Item 3, fake server:** the probe's client stands in for the CLI.
- **Item 4, "capture paused":** nothing captures on Windows yet. The check is the capture decision, `capture_pause_reason`, which the daemon will apply.
- **Item 6, "daemon exits KeyUnavailable":** the check is the key store result. The daemon turns that result into the `KeyUnavailable` exit. Unit tests in `crates/aftersight-daemon/src/boot.rs` cover that step on macOS.

Re-run these three end to end once the daemon builds. Each one says what to do.

## Setup

```powershell
git clone <repo> C:\src\aftersight
cd C:\src\aftersight
cargo build -p aftersight-platform --example windows_probe
$probe = "C:\src\aftersight\target\debug\examples\windows_probe.exe"
```

`windows_probe` drives the real Windows code from the command line. Its file header lists every command. It never prints key material. Its exit codes are:

- 0: success;
- 1: failure;
- 2: usage error;
- 3: refused or in use. This is the expected result of the negative checks.

Times it prints are UTC.

Read the ignored tests before running them on a machine you care about:

- **TPM tests:** they create and delete TPM keys named `Aftersight Master Wrap <16 hex>` and `Aftersight Conformance <pid>`.
- **Logon-task test:** it creates and removes the logon task `\com.aftersight.conformance.<pid>`.

## Checklist

### 1. Conformance suite: TPM path, then DPAPI path

1. Run the automated suite:

   ```powershell
   cargo nextest run -p aftersight-platform
   ```

   - **Expected:** everything passes.
   - This includes `dpapi_keystore_meets_the_contract_and_survives_a_restart`. That test forces DPAPI with the test flag `WrapBackend::DpapiOnly`; its child process gets it through `AFTERSIGHT_CONFORMANCE_WINDOWS_BACKEND=dpapi`.
   - It also includes the IPC, permissions, session, power, process and Run-key tests.
2. Run the TPM path:

   ```powershell
   cargo test -p aftersight-platform --test conformance tpm_keystore -- --ignored --test-threads=1
   cargo test -p aftersight-platform --lib windows::tpm -- --ignored
   ```

   - **Expected:** both pass, and the key store's `kind()` is `Tpm`. On a machine without a TPM the first test fails at `kind()`: record that, and confirm that step 1 passed.
3. Check the stored kind by hand:

   ```powershell
   & $probe keystore C:\Temp\ks-tpm create
   & $probe keystore C:\Temp\ks-tpm status       # kind=Tpm available=Ready master.wrapped=Some(..)
   & $probe keystore C:\Temp\ks-dpapi create-dpapi
   & $probe keystore C:\Temp\ks-dpapi status     # kind=Dpapi available=Ready
   & $probe keystore C:\Temp\ks-tpm delete
   & $probe keystore C:\Temp\ks-dpapi delete
   ```

### 2. ACLs

1. Run the automated check: `cargo nextest run -p aftersight-platform windows_perms_meet_the_contract`. It plants a file that grants Users and checks that `verify()` flags it.
2. Check by hand:

   ```powershell
   & $probe secure C:\Temp\as-data
   icacls C:\Temp\as-data
   icacls C:\Temp\as-data\probe.txt
   ```

   - **Expected, folder:** exactly two entries, `<PC>\<you>:(OI)(CI)(F)` and `NT AUTHORITY\SYSTEM:(OI)(CI)(F)`.
   - **Expected, file:** the same two, with `(F)` only.
   - **Expected, both:** no `(I)` (the DACL is protected), and no `BUILTIN\Users`, `Everyone` or `NT AUTHORITY\Authenticated Users`.
   - **Why SYSTEM is listed:** on purpose, see ADR 0042.
3. Do the same for the key folder:

   ```powershell
   & $probe keystore C:\Temp\as-data create
   icacls C:\Temp\as-data\keys
   icacls C:\Temp\as-data\keys\master.wrapped
   ```

   - **Expected:** the same two entries.
4. Plant a file that inherits a Users entry, then verify:

   ```powershell
   New-Item -ItemType Directory C:\Temp\as-open | Out-Null
   icacls C:\Temp\as-open /grant "*S-1-5-32-545:(OI)(CI)(R)"
   New-Item C:\Temp\as-open\planted.txt | Out-Null                    # gets an inherited Users ACE
   Move-Item C:\Temp\as-open\planted.txt C:\Temp\as-data\planted.txt  # a move on one volume keeps the ACL
   icacls C:\Temp\as-data\planted.txt                                 # shows BUILTIN\Users:(I)(R)
   & $probe verify C:\Temp\as-data
   ```

   - **Expected:** `loose_entries` lists `planted.txt`, and `owner_only` stays true for the folder itself.
   - **Expected:** if `icacls` instead shows no `Users` entry, the move re-inherited from `as-data`. In that case run `icacls C:\Temp\as-data\planted.txt /grant "*S-1-5-32-545:(R)"`, as the automated test does, and verify again.
   - `& $probe verify C:\Temp\as-open` shows `broad_access: ["Users"]` and `inherited_entries: Some(true)`.
5. Clean up: `Remove-Item -Recurse -Force C:\Temp\as-data, C:\Temp\as-open`.

### 3. Named pipe

1. **A second creator of the same name fails.**
   1. In terminal A, run `& $probe serve aftersight.sock`. It prints `serving \\.\pipe\aftersight-<16 hex>-aftersight.sock`.
   2. In terminal B, run `& $probe serve aftersight.sock`.
   - **Expected:** B prints `bind: InUse` and exits with 3, because `FILE_FLAG_FIRST_PIPE_INSTANCE` is set. The automated `windows_named_pipes_meet_the_contract` checks the same in one process.
   - **Optional:** a squatter that holds the name first also makes A's bind fail. Start `[System.IO.Pipes.NamedPipeServerStream]::new('aftersight-<hex>-aftersight.sock')` in PowerShell before A.
2. **A same-user client connects.** With A still serving, run `& $probe connect aftersight.sock` in terminal B.
   - **Expected:** B prints `connected` and a server identity with A's pid and your SID.
   - **Expected:** A prints the client, then `received 12 bytes`.
3. **Another local user is refused.**
   1. With A still serving, run `runas /user:aftersight-test2 powershell`.
   2. In that window, open your full pipe name, the one A printed:

      ```powershell
      $c = [System.IO.Pipes.NamedPipeClientStream]::new('.', 'aftersight-<hex>-aftersight.sock', 'InOut')
      $c.Connect(2000)
      ```

   - **Expected:** `UnauthorizedAccessException` (access denied by the pipe's DACL), and A prints nothing.
   - Also run `<probe path> connect aftersight.sock` as `aftersight-test2`. **Expected:** `connect failed` ("not listening"). That user's pipe name has a different hash, so they never even find yours.
4. **A fake server is refused before the token is sent.**
   1. Stop A. Copy the probe outside the install folder and serve from there. The copy is unsigned, like any fake:

      ```powershell
      New-Item -ItemType Directory C:\Temp\fake | Out-Null
      Copy-Item $probe C:\Temp\fake\
      C:\Temp\fake\windows_probe.exe serve aftersight.sock      # terminal A
      ```

   2. In terminal B, run `& $probe connect aftersight.sock`.
   - **Expected:** B prints `refused before sending anything: the endpoint is not served from the Aftersight install folder` and exits with 3.
   - **Expected:** A prints a client line, but never `received`.
   - The automated `a_server_outside_the_install_folder_is_refused` checks the same.
3. **Signed build (release candidate):**
   1. Install the signed build to `C:\Program Files\Aftersight\`.
   2. Copy the unsigned probe into that folder, as administrator, to simulate a planted binary in the install folder. Serve with it.
   3. Connect with a signed client.
   - **Expected:** `not signed by the Aftersight publisher`.
   - Once the CLI builds, repeat with `aftersight status` as the client.

### 4. Lock, and Remote Desktop

1. Run the automated check: `cargo nextest run -p aftersight-platform session`. It needs an unlocked interactive desktop.
2. **Lock within 2 s.**
   1. Run `& $probe watch`. The first line shows `locked=false remote=false`.
   2. Note the time and press Win+L. Wait about 5 s, then sign back in.
   - **Expected:** an `event: session Locked` line whose UTC time is within 2 s of Win+L. A clock on another device or a phone stopwatch is good enough.
   - **Expected:** the `after:` line shows `locked=true` and a pause reason of `Some("the screen is locked")`.
   - **Expected:** on sign-in, `session Unlocked` and then `locked=false`.
   - Do it three times and record the worst delay.
3. **RDP is reported and capture pauses.**
   1. Start `& $probe watch` on the test machine and leave it running.
   2. From the second PC, connect with Remote Desktop as the same user. This takes over the console session.
   - **Expected:** `session RemoteConnected`. The `after:` line shows `remote=true`, a `pause_reason(lock=on, remote=on)` of `Some("this is a remote desktop session")`, and a `pause_reason(remote=off)` of `None`. That last value is the setting `platform.windows.pause_on_remote_session = false`.
   3. Disconnect the RDP session, then sign in at the console again.
   - **Expected:** `RemoteDisconnected`, then `SwitchedBack` (console connect), and `remote=false` once back at the console.
   4. Optional, fast user switching: Start → user icon → switch to `aftersight-test2`, then come back.
   - **Expected:** `SwitchedAway` (`switched_away=true`, pause reason "switched away"), then `SwitchedBack`.
4. Once the daemon builds, repeat step 3 against `aftersightd`. **Expected:** capture pauses with the reason "this is a remote desktop session", and no frames are written while connected over RDP.

### 5. Data folder in OneDrive or on a network share

1. Run the automated check: `cargo nextest run -p aftersight-platform network_and_onedrive`.
2. Check by hand:

   ```powershell
   & $probe secure "$env:OneDrive\Aftersight"
   Test-Path "$env:OneDrive\Aftersight"            # False
   net use Z: \\server\share
   & $probe secure Z:\Aftersight
   & $probe secure \\server\share\Aftersight
   & $probe verify "$env:OneDrive"                 # synced_folder: Some(true)
   ```

   - **Expected, OneDrive:** exit code 3 and `secure_dir refused: the data folder is inside a OneDrive-synced folder … Use the default folder, %LOCALAPPDATA%\Aftersight (never synced)`. Nothing is created.
   - **Expected, mapped drive and UNC path:** exit code 3 and `… on a network share; Aftersight keeps its data on a local disk only …`.
3. Check the default folder: `aftersight_platform::local_data_dir()` is `C:\Users\<you>\AppData\Local\Aftersight`, never `Roaming`. The automated test asserts this.

### 6. Cleared TPM: KeyUnavailable, and no new key

1. Run the automated check:

   ```powershell
   cargo test -p aftersight-platform --test conformance a_cleared_tpm -- --ignored --test-threads=1
   ```

2. Check by hand:

   ```powershell
   & $probe keystore C:\Temp\as-tpm create                   # kind=Tpm
   $before = (Get-FileHash C:\Temp\as-tpm\keys\master.wrapped).Hash
   & $probe keystore C:\Temp\as-tpm clear-tpm                # TPM key deleted: true
   & $probe keystore C:\Temp\as-tpm status                   # available=Unavailable { .. }
   & $probe keystore C:\Temp\as-tpm load                     # KeyUnavailable, exit 3
   & $probe keystore C:\Temp\as-tpm create                   # KeyUnavailable, exit 3: no new key
   (Get-FileHash C:\Temp\as-tpm\keys\master.wrapped).Hash -eq $before   # True
   & $probe keystore C:\Temp\as-tpm status                   # still kind=Tpm, never Dpapi
   ```

   - **Expected:** exactly as the comments say. `create` must not succeed, the file hash must not change, and the kind must not become `Dpapi`.
   - Clean up with `& $probe keystore C:\Temp\as-tpm delete`.
3. **Once the daemon builds:**
   1. Start `aftersightd` once, so it creates its key.
   2. Stop it, and delete its TPM key. Either use `clear-tpm` on `%LOCALAPPDATA%\Aftersight`, or list keys with `certutil -csp "Microsoft Platform Crypto Provider" -key -user` and delete it.
   3. Start it again.
   - **Expected:** it exits with `KeyUnavailable`, and `run\start-failure.json` carries the recovery text ("Nothing was deleted … move the data directory aside").
   - **Expected:** `keys\master.wrapped` has the same hash as before.
   - **Expected:** `aftersight doctor` names the TPM in the key check.

### 7. Autostart leaves nothing behind

1. Run the automated checks:

   ```powershell
   cargo nextest run -p aftersight-platform run_key
   cargo test -p aftersight-platform --test conformance a_logon_task -- --ignored --test-threads=1
   ```

2. Check the real Run key and Task Scheduler by hand:

   ```powershell
   $exe = "C:\Program Files\Aftersight\aftersightd.exe"    # any absolute path; it is not started
   & $probe autostart run-key com.aftersight.probe $exe install     # installed=true
   reg query HKCU\Software\Microsoft\Windows\CurrentVersion\Run /v com.aftersight.probe
   & $probe autostart run-key com.aftersight.probe $exe uninstall   # installed=false
   & $probe autostart task com.aftersight.probe $exe install        # installed=true
   schtasks /Query /TN \com.aftersight.probe /XML                   # LogonTrigger for your SID, InteractiveToken, LeastPrivilege
   & $probe autostart task com.aftersight.probe $exe uninstall      # installed=false
   ```

3. Confirm nothing is left:

   ```powershell
   reg query HKCU\Software\Microsoft\Windows\CurrentVersion\Run | Select-String -SimpleMatch aftersight   # nothing
   schtasks /Query /FO LIST | Select-String -SimpleMatch aftersight                                      # nothing
   sc.exe query type= service state= all | Select-String -SimpleMatch aftersight                         # nothing: never a service
   reg delete HKCU\Software\Aftersight\Test /f    # the automated tests' empty parent key
   ```

   The automated Run-key tests use per-pid subkeys under `HKCU\Software\Aftersight\Test` and remove their values, but not the empty keys. Deleting the parent removes them.
4. Once the installer exists, repeat with the real install and uninstall.

## Results

Record, for each item: pass or fail, the Windows build (`winver`), the TPM manufacturer and firmware (`Get-Tpm`), and any output that differs from **Expected**.

| Item | Windows 11 (TPM 2.0) | Windows 10 22H2 VM |
| --- | --- | --- |
| 1. Conformance, TPM path / DPAPI path | Not run | Not run |
| 2. icacls owner-only; planted Users ACE flagged | Not run | Not run |
| 3. Pipe: second creator / second user / fake server | Not run | Not run |
| 4. Lock event ≤ 2 s (worst of 3); RDP reported and paused | Not run | Not run |
| 5. OneDrive / network share refused | Not run | Not run |
| 6. TPM cleared → KeyUnavailable, no new key | Not run | Not run |
| 7. Autostart leaves no Run value or task | Not run | Not run |
| End to end with `aftersightd` (items 3, 4, 6) | Blocked: daemon does not build on Windows | Blocked |
