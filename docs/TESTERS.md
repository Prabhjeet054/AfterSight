# Aftersight 0.2 — guide for early testers

Thank you for testing. Aftersight keeps a searchable, encrypted history of what
was on your screen, and, only if you turn it on, what was said, on your Mac
only. This is a pre-release: expect rough edges, and please tell us about them.

Before you start, read [PRIVACY.md](PRIVACY.md) (ten minutes). It says exactly
what is captured, what never is, and where it lives.

## Requirements

- A Mac with Apple silicon, macOS 14 (Sonoma) or later.
- About 1.5 GB of free disk per day of use (the default cap is 20 GB, 30 days).

## Install

1. Download `Aftersight_0.2.0_aarch64.dmg` and `SHA256SUMS` from the
   [releases page](https://github.com/Prabhjeet054/AfterSight/releases).
2. Optional but encouraged, in Terminal:
   ```sh
   cd ~/Downloads && shasum -a 256 -c SHA256SUMS --ignore-missing
   ```
   It must print `Aftersight_0.2.0_aarch64.dmg: OK`.
3. Open the DMG and drag Aftersight to Applications. It is signed and
   notarized: macOS should open it without a warning. If macOS says it cannot
   check the app for malicious software, **stop** and report it (see below);
   do not override the warning.
4. Open Aftersight and follow the first-run steps. Nothing is recorded until
   you finish them and press **Start recording**.

### Permissions it asks for

| Permission | Why | Without it |
| --- | --- | --- |
| Screen Recording | to take the screenshots | nothing is captured |
| Accessibility | to read text from apps directly (faster and more accurate than reading pixels) | text comes from on-device OCR only |
| Microphone | to hear you, only after you turn audio on | audio stays off |
| System audio | to hear a call or a meeting, only after you allow it | other people's audio is not recorded |

Grant them in System Settings → Privacy & Security when the app asks. It
never asks for Full Disk Access, Input Monitoring, or the camera, and it does
not log keystrokes. Audio stays off until you finish the consent screen.

**Building it yourself.** macOS keys these grants to the app's code
signature. An ad-hoc signature (`macos-sign.sh --adhoc`, or none) changes on
every rebuild, so the grants stop applying and Aftersight shows *Faulted:
Screen Recording permission was removed*. Sign local builds with a stable
identity instead, then grant the permissions once:

```sh
(cd apps/desktop && npm run app:build)
scripts/release/macos-sign.sh --app apps/desktop/src-tauri/target/release/bundle/macos/Aftersight.app \
  --out /tmp/aftersight-dev --dev "Apple Development: <Name> (<TEAMID>)"
for s in ScreenCapture Accessibility Microphone AudioCapture; do tccutil reset "$s" com.aftersight.app; done
aftersight restart
```

Keep one copy of Aftersight.app. A second copy (an old one in
/Applications) shows up in System Settings under the same name, and turning
it on does not help the daemon that is running.

### The command line (optional)

The `aftersight` command is not in the DMG for 0.1. If you want it (for
`status`, `search`, `pause`, `forget`, or the AI-assistant bridge):

```sh
git clone https://github.com/Prabhjeet054/AfterSight && cd AfterSight
git checkout v0.2.0
cargo install --locked --path crates/aftersight-cli
aftersight status
```

## Daily use

- **Menu bar icon:** visible whenever recording is on. Use it to pause, forget
  the last few minutes, or open the app.
- **Pause:** ⌥⌘P, the menu bar, or `aftersight pause --minutes 15`. Recording
  also pauses when the screen locks or the Mac sleeps.
- **Excluded apps:** Settings → Privacy. Password managers, private browser
  windows, and password fields are never captured, whatever you set.
- **Search:** the Search screen, or `aftersight search "words"`. Smart search
  covers the screen and transcripts.
- **Audio, if you want it:** Settings → Audio. Read the consent screen. Pick
  the place you are in. Meetings-only records while a meeting is detected and
  is the setting to keep if you are unsure. Do not turn on "always" in a
  shared room. Tell the other people in a call before you record them, and
  press "Recording OK" only when they have agreed. The menu-bar indicator
  stays visible while audio is on. Pause with ⌥⌘P or mute audio with ⌥⌘M.
- **Delete one meeting:** open the meeting and choose delete, or
  `aftersight meetings forget <id>`. That removes its audio, transcript, and
  chat citations. It does not remove the rest of your history.
- **Ask:** the question goes to a model running in Ollama on this Mac.
  Aftersight does not upload the question, the answer, or the history it
  used. You can see "nothing left your device" on the answer. If Ollama is
  not installed, Ask does not run.

If you see something captured that should not have been (a password, a card
number, a private window), forget it right away (below) and report the *kind*
of thing and the app — not the content.

## Updates

Aftersight does not check for updates on its own. Go to **Settings → Updates →
Check for updates** every few days, or when we tell you a fix is out. If an
update is available you see its version and notes, and it installs only when
you press **Install and restart**.

Every update is signed; the app refuses an update whose signature does not
match the key built into it, an older version, or a package whose contents do
not match the version it claims. You cannot turn these checks off.

## Deleting your data

| What | How |
| --- | --- |
| The last 5, 15, or 60 minutes | menu bar → Forget, or `aftersight forget --last 15m` |
| One moment | open the frame in the viewer → Forget this minute |
| A time range | `aftersight forget --from "2h ago" --to "1h ago"` |
| **Everything** | app → Privacy → **Delete all data**. It asks twice; the second time you type `delete all data`. The encryption key is destroyed first, so everything recorded becomes unreadable at once, then the files are removed and recording restarts **off**. |

An export you made with `aftersight export` is a plain, unencrypted copy in
the folder you chose. Delete it yourself.

## Uninstalling

1. In the app: **Settings → Background service → Stop recording service** (so
   it does not start at the next login), then **Privacy → Delete all data** if you want your
   history gone.
2. Quit Aftersight from the menu bar and drag it from Applications to the Trash.
3. To be sure nothing is left (or if you skipped step 1):
   ```sh
   launchctl bootout "gui/$(id -u)/com.aftersight.daemon" 2>/dev/null
   rm -rf ~/Library/Application\ Support/Aftersight ~/Library/Logs/Aftersight
   security delete-generic-password -s com.aftersight.master
   ```
   and remove Aftersight from System Settings → Privacy & Security → Screen
   Recording, Accessibility, Microphone, and System Audio, and from General →
   Login Items.

## Reporting bugs

Open an issue on GitHub with: what you did, what you expected, what happened,
your macOS version, and the output of `aftersight status --json` (it contains
counters and settings state, no captured content). **Do not attach
screenshots of Aftersight showing your history, exports, or the database.**

## Reporting a security or privacy problem — privately

If you find anything that could expose captured data, let another program or
person control Aftersight, bypass pause/exclusions/scrubbing, or tamper with
updates, **do not open a public issue.** Use GitHub's private reporting:

**<https://github.com/Prabhjeet054/AfterSight/security/advisories/new>**

Only the maintainers can see it. Describe the problem and how to reproduce it
with fake data; never include real secrets or captured content. We reply
within 3 working days. Details: [SECURITY.md](SECURITY.md).

## Known limitations in 0.1

- Screenshots can still show a secret whose *text* was removed. A private key
  or seed phrase in the app you are using drops the screenshot, but the
  screenshot is the whole screen: a key visible in a window *behind* it stays
  in the image. Pixel-level redaction
  comes later. Exclude apps where secrets are shown often.
- Apple silicon only; macOS only.
- The command line is installed separately.
- Performance numbers in [PERF_BUDGET.md](PERF_BUDGET.md) are targets; the
  60-minute bench has not yet been recorded on tester hardware.
