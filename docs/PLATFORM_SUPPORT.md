# Platform support

Which operating systems and desktops Aftersight supports, what each needs from you, and what each cannot protect. Windows and Linux support arrives in Phase 2 (version 0.3.0, in development); until then the product runs on macOS. The design is in [ARCHITECTURE.md](ARCHITECTURE.md#platform-traits-per-os), the threats in [THREAT_MODEL.md](THREAT_MODEL.md), and the plain-language version in [PRIVACY.md](PRIVACY.md).

Minimum versions marked "verify" are the plan's targets; the prompt that builds that backend checks them against the vendor's documentation and updates this page.

## Operating systems

| OS | Supported | Notes |
| --- | --- | --- |
| macOS | 14.2 (Sonoma) or later, Apple silicon | 14.2 is needed for system-audio process taps ([ADR 0030](adr/0030-system-audio-via-process-taps.md)). Intel Macs are not supported. |
| Windows 11 | 23H2 or later, x64 | Primary Windows target. ARM64 devices: best effort. |
| Windows 10 | version 2004 or later, x64 | Our windows' exclusion from captures (`WDA_EXCLUDEFROMCAPTURE`) needs 2004. System audio needs process loopback, which Microsoft documents from build 20348 ([ADR 0044](adr/0044-windows-capture-api.md#as-built-p2-07)); no released Windows 10 consumer build (19041 to 19045) has it, so on Windows 10 system audio is unavailable and the microphone still works. Borderless capture is Windows 11 only. |
| Ubuntu | 24.04 LTS, x64 | Primary Linux target. CI runs here. |
| Fedora | 40 or later, x64 | Supported. |
| Other distributions | best effort | Need systemd, PipeWire with pipewire-pulse, D-Bus, and xdg-desktop-portal with a backend for your desktop. |

## Linux desktop environments

| Desktop | Status | Capture backend | Notes |
| --- | --- | --- | --- |
| GNOME on Wayland | Supported (primary) | Portal + PipeWire | The tray icon needs the AppIndicator extension; without it the app shows an in-app status window instead. |
| KDE Plasma on Wayland | Supported | Portal + PipeWire | KDE exposes which windows are visible, so excluded-app detection is better than on GNOME. |
| Sway and other wlroots compositors | Best effort | Portal (`xdg-desktop-portal-wlr`) + PipeWire | The compositor lists every window, so exclusion matches KDE. The wlroots portal keeps no approval, so the screen-share dialog appears at each start. Set `XDG_CURRENT_DESKTOP=sway` so the right portal answers. |
| GNOME or KDE on X11 | Supported, with the X11 notice | X11 | See [X11](#x11-has-no-isolation). |
| Sway, Hyprland, other wlroots | Best effort | Portal (xdg-desktop-portal-wlr) | Often no Secret Service: use passphrase mode. Focus tracking depends on AT-SPI. |
| Others (Xfce, Cinnamon, MATE, …) | Best effort | Usually X11 | Same X11 limits. |

PulseAudio-only systems (no PipeWire) get audio "unavailable" with guidance; screen capture still works.

## What each OS asks of you

| | macOS | Windows | Linux |
| --- | --- | --- | --- |
| Screen | Screen Recording permission (asked once, from onboarding) | No system prompt: capture runs as you. Where Windows shows "Graphics capture" privacy toggles, they must allow desktop apps. Optional: allow borderless capture (Windows 11) to hide the yellow border. | Wayland: the portal's "share your screen" dialog the first time; Aftersight keeps the approval (restore token) so it is not asked again. X11: nothing. |
| Text from apps | Accessibility permission | Nothing (UI Automation) | Accessibility must be on (GNOME: `gsettings set org.gnome.desktop.interface toolkit-accessibility true`); otherwise text comes from OCR only. |
| OCR | Built in | An OCR language pack for your language (Settings → Time & language) | Tesseract language data, installed from Aftersight's signed model list |
| Microphone | Microphone permission | Settings → Privacy & security → Microphone → "Let desktop apps access your microphone" | Nothing beyond PipeWire; GNOME shows a microphone indicator |
| System audio | The system-audio prompt (asked once, from the consent flow) | Nothing (process loopback, build 20348 or later) | Nothing (per-app PipeWire links). GNOME also shows its microphone indicator while system audio is recorded |
| Key storage | Login Keychain (automatic) | Automatic: TPM, or DPAPI when there is no TPM | Unlock your keyring at login; or set up a passphrase if your session has no keyring |
| Start at login | Login item (from the app) | Startup entry in your user account (HKCU `Run` key by default, or a per-user Task Scheduler logon task; no admin rights, never a service) | systemd user service, plus an autostart entry for the tray app |

No OS needs administrator rights, a system service, a driver, a kernel module, udev rules or membership of the `input` group.

## Where data lives

| | macOS | Windows | Linux |
| --- | --- | --- | --- |
| Data | `~/Library/Application Support/Aftersight` | `%LOCALAPPDATA%\Aftersight` (never Roaming) | `$XDG_DATA_HOME/aftersight` (default `~/.local/share/aftersight`) |
| Local API | Unix socket, `0600` | Named pipe, only your account | `$XDG_RUNTIME_DIR/aftersight/api.sock`, `0600` in a `0700` folder (without a runtime folder: `run/` in the data folder) |
| Master key | Keychain item, this device only | TPM-wrapped (or DPAPI) blob in the data folder | Secret Service item "Aftersight master key", or passphrase-wrapped blob `keys/master.passphrase` in the data folder |
| Refused locations | Documents, Desktop (iCloud Drive) | Network shares, OneDrive-synced folders | NFS, CIFS/SMB, Ceph, 9P and FUSE mounts (sshfs, rclone, sync clients); folders under a world-writable directory without the sticky bit |

## Known limitations

### Every OS

These are not missing features. They are limits of running as the user, of third parties, and of pattern matching.

- **Programs you run are you.** Any program running under your account can use your session the way Aftersight does: read the unlocked key store, call the local API with a token it stole, capture the screen itself where the OS allows. See [T16](THREAT_MODEL.md#t16-same-user-malware-with-accessibility-or-screen-recording), [T51](THREAT_MODEL.md#t51-windows-same-user-processes-unwrap-the-master-key-dpapi-tpm), [T54](THREAT_MODEL.md#t54-linux-secret-service-readable-by-every-same-user-process).
- **Cloud providers keep what they receive under their own rules.** Retention, training, staff access, breaches and legal requests are outside Aftersight's control, and forget cannot delete what was sent. Cloud speech-to-text sends raw voices, including spoken secrets and other people ([T47](THREAT_MODEL.md#t47-cloud-provider-retention-training-breach-or-subpoena)).
- **Pseudonyms hide names, not context.** Job titles, projects and relationships can identify a person; names the local model misses pass through ([T48](THREAT_MODEL.md#t48-re-identification-despite-pseudonymization)).
- **A lens with network access can send what it can read** to the website it was allowed, possibly disguised past the outbound scrubber. Lens isolation relies on wasmtime having no exploitable bug ([T49](THREAT_MODEL.md#t49-malicious-or-compromised-lens)).
- **A stolen lens publisher key** can ship a malicious update within permissions you already granted, until revoked and until you check for updates; revocation lists are signed with the same key ([T50](THREAT_MODEL.md#t50-lens-supply-chain-stolen-publisher-key-or-malicious-update)).
- **The single-egress check reads our Rust code.** A dependency or C library opening its own connection is caught only by review and the release canary runs. Ollama, which is not ours, can reach the network for its own model downloads ([T46](THREAT_MODEL.md#t46-content-leaves-the-device-unintentionally)).
- **People in your memory.** While people tracking is on, your computer holds a record of who you interact with; legal duties toward those people stay with you ([T58](THREAT_MODEL.md#t58-entity-profiling-of-third-parties)).
- **Lock screens show that you have suggestions** (a count), never their content ([T59](THREAT_MODEL.md#t59-suggestions-leak-content-through-os-notification-centers-or-lock-screens)).
- **Vectors can be partly inverted** by anyone who can open the decrypted database: text vectors back to scrubbed text, image vectors to an approximation of the stored (already redacted) screenshot ([T38](THREAT_MODEL.md#t38-embedding-inversion-vectors-leak-the-text-they-came-from), [T60](THREAT_MODEL.md#t60-image-embeddings-leak-screenshot-content)).
- **Models can be steered into saying false things** by injected content; they cannot act ([T61](THREAT_MODEL.md#t61-prompt-injection-reaching-cloud-models-lenses-or-suggestion-text)).
- **Your cloud API key is only as safe as your session.** It is stored encrypted and never shown again, but a program running as you can read it from Aftersight's memory or credential store, and the provider sees it on every request. The monthly budget is Aftersight's estimate; the provider's bill is what counts ([T62](THREAT_MODEL.md#t62-cloud-api-key-stolen-or-misused)).
- **An approval is yours to give, and a program running as you can give it too.** Anything holding the desktop app's admin session can approve a preview. A standing grant sends matching requests without asking until it runs out, expires or is revoked ([T63](THREAT_MODEL.md#t63-preview-or-approval-bypassed-what-is-sent-differs-from-what-the-user-approved)).
- **Forget has limits.** It cannot reach what was already sent to a cloud provider or a lens's website, a decrypted export you made, or a backup taken before you forgot. The network ledger keeps a record that a request happened (never its content) until the row expires ([T64](THREAT_MODEL.md#t64-phase-2-data-outlives-forget-retention-uninstall-or-delete-all)).
- **Admin tokens see everything.** The desktop app's session and any `admin` token imply every permission. If you give an AI assistant people and audio access and that assistant is a cloud service, the profiles reach its vendor ([T65](THREAT_MODEL.md#t65-existing-tokens-gain-memory-or-cloud-access-phase-2-scope-creep)).
- **Administrators and elevated backup tools can copy the data folder.** On Windows with a TPM the copy is useless elsewhere; with DPAPI or a Linux passphrase it is protected by your password or passphrase ([T66](THREAT_MODEL.md#t66-windows-or-linux-data-folder-exposed-by-permissions-sync-or-network-mounts), [T29](THREAT_MODEL.md#t29-root-reads-memory-or-copies-the-files)).
- **The scrubber is pattern matching**: unusual secrets, mis-transcribed numbers and other languages can slip through ([T33](THREAT_MODEL.md#t33-spoken-secrets-persisted-in-transcripts)).
- **Consent cannot be verified by software** ([T31](THREAT_MODEL.md#t31-recording-third-parties-without-consent)).

### macOS

- FileVault is not enforced; a powered-off Mac without it is protected only by the login password around the Keychain ([T08](THREAT_MODEL.md#t08-lost-laptop-powered-off)).
- A screenshot can show a secret the text pass did not see (for example in a background window); detected secrets are painted over, undetected ones are not ([T12](THREAT_MODEL.md#t12-screenshot-keeps-a-secret-the-text-scrubber-removed)).
- Remote sessions (Screen Sharing, ARD) are not detected; `is_remote_session` is always false on macOS, so capture does not pause for them.
- The permission check does not inspect ACLs on the data folder; it checks owner, mode bits, writable parents and local mounts.
- Ollama has no authentication; any local process can use it ([T39](THREAT_MODEL.md#t39-a-fake-ollama-listening-on-port-11434), [T40](THREAT_MODEL.md#t40-a-local-process-talks-to-ollama-and-reads-prompts-or-outputs)).

### Windows

- **Key protection is per session, not per app.** Any program running as you can ask DPAPI or the TPM to unwrap the master key while you are logged in. The TPM protects a copied disk, not a live session. Machines without TPM 2.0 (and many VMs) use DPAPI only, which has no hardware binding; the app shows which one you have ([T51](THREAT_MODEL.md#t51-windows-same-user-processes-unwrap-the-master-key-dpapi-tpm)).
- **TPM-protected data cannot move.** Restoring the data folder on another PC, or after the TPM is cleared or the motherboard replaced, does not work; start over with delete-all ([ADR 0042](adr/0042-windows-keystore.md)).
- **Pipe name squatting.** If another account creates Aftersight's pipe name before the service starts, the service refuses to start and says why; it cannot reclaim the name ([T52](THREAT_MODEL.md#t52-windows-named-pipe-squatting-and-impersonation)).
- **UI Automation is open to every program.** Aftersight never reads password fields, but other software on the PC can read other apps' UI, including password controls that do not mark themselves as passwords ([T53](THREAT_MODEL.md#t53-windows-capture-indicators-and-ui-automation-reading-other-processes)).
- **The yellow capture border** appears around the captured window during each grab. Aftersight asks Windows 11 for borderless capture and hides the border only if Windows grants it, which it may not do for a desktop app installed outside the Store; expect the border. If borderless is granted, the tray icon is the only recording indicator ([T53](THREAT_MODEL.md#t53-windows-capture-indicators-and-ui-automation-reading-other-processes)).
- **Window mode is the default.** Aftersight captures only the window in front, so nothing beside it (a reference document, a chat) is in the frame. `platform.windows.capture_mode = "monitor"` captures the whole monitor instead, and then skips every capture while any excluded app has a window anywhere on that monitor, even behind other windows ([ADR 0044](adr/0044-windows-capture-api.md)).
- **Excluded apps are named by program file.** On Windows an exclusion is the program's file name in lowercase, such as `1password.exe` or `keepassxc.exe`. A password manager that runs inside the browser is not a separate program; exclude the browser or rely on the password-field rule.
- **Text recognition needs a Windows language pack.** Windows OCR uses the OCR component of your display languages. Without one, health shows `no_ocr_language` and text comes from accessibility only. Add it in Settings > Time & language > Language & region.
- **Private browser windows** are recognized from the window title and the browser's toolbar for Edge (InPrivate), Chrome (Incognito), Brave and Firefox (Private Browsing). Other browsers' private windows are not recognized; exclude those browsers if you use them privately.
- **System-audio exclusion is coarse.** Windows process loopback can leave out only one process tree, and Aftersight uses that to leave out itself. So while any excluded app has an active playback session (Windows' audio-session list, matched by program file name), **all** system-audio capture pauses (health: `excluded_app_active`; metric `audio_dropped_excluded_app_active`). It resumes when that app's session goes quiet, which can take a few seconds after its sound stops. An excluded app that plays through another process (a browser tab, a shared audio service) is not recognized; exclude the host program instead. In `meetings_only` mode only the meeting app's own process tree is captured, so other apps are never heard.
- **System audio needs build 20348 or later** (every Windows 11). On older builds system audio is unavailable, with guidance; Aftersight never falls back to endpoint loopback, which would capture excluded apps.
- **Microphone privacy.** If "Let desktop apps access your microphone" is off, the microphone shows `no_permission` and the guidance opens Settings > Privacy & security > Microphone (`ms-settings:privacy-microphone`). After turning it back on, press Resume in Aftersight: like a withdrawn permission on macOS, the fault holds until you resume. Screen capture keeps running throughout.
- **Locking the PC or switching user** stops both audio streams and releases the devices, so the taskbar microphone indicator turns off; recording resumes when you return.
- **Remote Desktop.** Capture pauses in an RDP session by default (setting `platform.windows.pause_on_remote_session`).
- **Turning screen capture off in Settings** stops capture at the next grab (health: `permission_revoked`). Turning it back on resumes capture within about a minute, without restarting anything.
- **Signing out may skip the final save.** Windows does not tell a program with windows of its own that you are signing out, so the service may be ended without its last flush; at most the frames from the final seconds are lost, and the database stays consistent.
- **Audio has not been tested on Windows yet.** The Windows audio code is complete but has not run on a real PC ([run sheet](testing/windows-audio.md)).
- **Data folder location.** A data folder on a network share or inside a OneDrive-synced folder is refused with guidance: sync would upload the encrypted data and breaks atomic saves. Use the default `%LOCALAPPDATA%\Aftersight`.
- **Fake local server.** Before sending its token, a client checks that the pipe's server runs as you, from the install folder, signed by the same publisher. An unsigned development build is only checked against other unsigned builds in the same folder.
- Thermal state is unknown on most PCs; the governor treats it as normal.

### Linux

- **The keyring is open to every program once unlocked.** gnome-keyring and KWallet have no per-app access control, so any program running as you can read Aftersight's key while your session is unlocked. Passphrase mode avoids a stored readable key, but a program allowed to `ptrace` (Yama `ptrace_scope` 0) can still read the daemon's memory, and a forgotten passphrase means the data is gone ([T54](THREAT_MODEL.md#t54-linux-secret-service-readable-by-every-same-user-process)).
- **Passphrase mode** means capture starts only after you type the passphrase after each login: `aftersight unlock` in a terminal (the desktop app's prompt comes with the Linux app). `aftersight doctor` tells you when the daemon is waiting. There is no "remember" option, and a forgotten passphrase cannot be recovered.
- **A locked keyring pauses the start, it does not fail it.** If your keyring is locked when the service starts, your desktop shows its own unlock prompt (GNOME "Authentication required", KDE "KDE Wallet Service"); the service waits and continues once the keyring is unlocked, by that prompt or by Passwords and Keys or KWallet Manager. No new key is ever made meanwhile. With no keyring at all (a bare window manager), `aftersight doctor` says so and offers passphrase mode. Fedora's GNOME keyring service (oo7-daemon 0.7.3) shows its prompt only once per login; if it does not appear, unlock the keyring in Passwords and Keys.
- **Changing desktops can change the keyring.** GNOME keeps the key in its keyring, KDE in KWallet. A data folder that already holds data refuses to start with a different keyring (no new key is made); keep one desktop per user account, or use passphrase mode.
- **Portal restore token.** The approval that skips the screen-share dialog is stored encrypted; a program that can read your keyring can read it too ([T55](THREAT_MODEL.md#t55-linux-wayland-portal-restore-tokens)).
- **Wayland exclusion is best effort.** The portal cannot leave windows out of a screen stream, and GNOME does not tell apps which other windows are visible. Aftersight skips a capture when the focused app is excluded, and (default) whenever an excluded app is running with a visible window that accessibility can see. An excluded app that accessibility cannot see may appear behind the focused window. On GNOME, an X11 (Xwayland) window is stored as "Unknown app" with OCR text, because neither accessibility nor GNOME names the app that owns it; KDE and wlroots desktops name it.
- **Capture needs accessibility for text, and Tesseract for the rest.** With accessibility off (GNOME: `gsettings set org.gnome.desktop.interface toolkit-accessibility true`), Aftersight reads text only by OCR and says `no_ax`. OCR needs the English language data: `aftersight models install tesseract-eng`; until then, a window with no accessibility text is not stored and status says `no_ocr_language`. The daemon needs the PipeWire, Tesseract and Leptonica libraries; distribution packages pull them in.
- **Withdrawing the screen share stops capture until you act.** If you stop sharing from the desktop's indicator, or the portal goes away, status shows "permission revoked" and capture stays off until you choose "Share the screen again" (Status screen) and approve the dialog.
- **The backend is shown in status.** `aftersight status` prints `capture: portal on linux` or `x11 on linux`; the app shows it on the Status screen with any notices. `platform.linux.capture_backend` can force `portal` or `x11`, but `x11` is refused inside a Wayland session (it would see only Xwayland windows).
- **Wayland focus tracking** relies on accessibility events. Apps without accessibility support (some Electron, Java and game windows) trigger fewer captures, and their titles may be missing.
- **Accessibility off** means OCR-only text, and password fields cannot be recognized as such; Aftersight shows a degraded status and how to turn it on.
- **X11 has no isolation.** <a id="x11-has-no-isolation"></a>Every X11 program can read every window and watch your keystrokes, with or without Aftersight. Aftersight captures only the focused window by default (`platform.linux.capture_mode = "window"`; `monitor` captures whole screens and skips them while an excluded window is on them) and never monitors input, but it cannot add protection X11 does not have. The app says so once on the first start on X11, and the Status screen always lists it. Use a Wayland session if you can ([T56](THREAT_MODEL.md#t56-linux-x11-lets-any-client-read-any-window-and-keystrokes)).
- **Flatpak is best effort, and there is no Snap package.** Inside Flatpak, Aftersight uses the Secret portal for the key and the PipeWire socket the sandbox allows for audio (there is no audio portal; the manifest needs `--filesystem=xdg-run/pipewire-0`), may lose accessibility text or per-app audio, and reports what it cannot do in its status. Sandbox permissions are controlled by you and your distribution (`flatpak override`) and add no isolation beyond your user account ([T57](THREAT_MODEL.md#t57-linux-flatpak-and-snap-sandbox-differences)).
- **No code signatures for processes.** The Ollama check accepts `/usr/bin/ollama` or `/usr/local/bin/ollama` only when the file and every folder above it are owned by root (so no program running as you can have replaced it); if a distribution package owns it, the package must be `ollama` (or `ollama-cuda`, `ollama-rocm`, …). The Ollama system service (`ollama.service`, from `install.sh` or your distribution) is accepted by its account instead: the port must be held by the system account `ollama`, which only root can create or run programs as. A copy in your home folder, or a port held by any other user, is refused.
- **Thermal state** comes from the trip points in `/sys/class/thermal` (passive, hot, critical); many desktops and every VM have none, and the state is then unknown (treated as normal).
- **logind is required.** Lock, fast user switching and sleep come from systemd-logind (or elogind). Without it the session counts as switched away and capture stays paused. Desktops that do not set logind's lock hint are covered by the screen saver's `ActiveChanged` signal.
- **Remote sessions** are detected when logind marks the session remote (SSH, xrdp) or the session is an xrdp or VNC session of its own. A VNC or RDP server that mirrors your local screen (x11vnc, wayvnc, GNOME screen sharing) is not detectable.
- **The systemd user service is sandboxed** (read-only system and home except the data folder, private `/tmp`, no new privileges, no capabilities, no kernel module or log access; `systemd-analyze --user security` rates it 3.9 to 4.3 "OK", depending on the systemd version). Settings that would hide the GPU or block real-time audio threads are left off. In a user service this needs unprivileged user namespaces; where the kernel disables them the service fails to start and `systemctl --user status com.aftersight.daemon` says why. Window managers that never start `graphical-session.target` rely on the tray app's autostart entry to start the service.
- **Tested on GNOME and KDE Plasma (Wayland), in a VM.** The Linux platform layer passes its tests in headless Debian containers and on Fedora 45 with GNOME 51 and KDE Plasma 6.8: the keyring (GNOME's and KWallet), its lock and unlock prompt, passphrase mode, the screen lock, a second user kept off the sockets, and network-folder refusal. Laptop hardware (battery, thermal, sleep), fast user switching and remote desktop are still open in the [run sheet](testing/linux-platform.md). Capture was tested the same way on GNOME, KDE Plasma, Sway and X11, and the daemon end to end on KDE Plasma and X11; OCR in the daemon, Ubuntu, real browsers and laptops are open in the [capture run sheet](testing/linux-capture.md).
- **`aftersight start`, `stop` and `restart`** control the systemd user service `com.aftersight.daemon`.
