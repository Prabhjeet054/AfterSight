# Privacy

Aftersight keeps a history of what was on your Mac so you can search it later. It runs on this computer. It does not have an account, and it does not upload your screenshots or the text from them.

This page is the plain-language version of what Phase 0 does. The design detail is in the [architecture](ARCHITECTURE.md) and the [threat model](THREAT_MODEL.md).

## When recording starts

Nothing is recorded until you finish the first-run steps in the app. The background service starts with recording off. The app shows you what is captured and what is never captured, lets you choose excluded apps, and asks for Screen Recording and Accessibility, explaining each first. Then it takes one test capture and shows you the image and the text it kept, after secrets were removed. Recording starts only when you then choose Start recording.

The service keeps running when you close or quit the app, and starts when you log in. Stop it from the app's settings.

## What is captured

While recording is on, Aftersight takes a still image when something meaningful changes. That is an app switch, a window or browser-tab change, or a slow idle check while you are actively using the computer. It is not a video recording, and it does not log your keystrokes.

For each still, it stores:

- The time, the screen, and the app.
- The window title and, for browsers it understands, the address.
- The text it can read from the window.
- A compressed screenshot.

Text is read from the app's accessibility information first. If that text is missing, the Mac's built-in text recognition reads the image on the machine. The image is not sent anywhere for recognition.

An idle check runs about every 30 seconds by default, and only if you have used the keyboard or mouse in the last minute. Unchanged screens are skipped.

## What is never captured

Aftersight skips a moment entirely in these cases:

- You paused it, the screen is locked, or the Mac is sleeping.
- The frontmost app is on your exclusion list. The defaults include 1Password, Bitwarden, LastPass, Dashlane, KeePassXC, Apple Passwords, Keychain Access, and System Settings.
- The window title matches a pattern you excluded.
- The window is a private or incognito browser window it recognizes.
- You are focused in a password field. The password is not read, and the screenshot of that moment is not taken.
- The system marks the content as protected (DRM).

Before anything is saved, titles, addresses, and text are scanned for secrets. Keys, tokens, card numbers, seed phrases, and one-time codes it recognizes are replaced with a marker such as `[REDACTED:APIKEY]`. A private key or a seed phrase in the app you are using also causes the screenshot to be thrown away. The screenshot covers the whole screen, so a key visible in another window behind it can still be in the (encrypted) image.

A secret that is just sitting on screen as ordinary text or as part of the picture can still end up in the encrypted screenshot. Covering those parts of the image is later work. If that is not acceptable for a particular app, exclude the app.

## Where it is stored

Everything stays on this Mac, in your account:

- History and the search index: `~/Library/Application Support/Aftersight`
- Screenshots, encrypted, inside that folder
- Logs: `~/Library/Logs/Aftersight`
- The master key: the macOS Keychain, item service `com.aftersight.master`, available only on this Mac while it is unlocked

The database and the screenshots are encrypted. The Keychain item is not synced through iCloud Keychain. The folder is kept out of Documents and Desktop so iCloud Drive does not pick it up, and it is marked to be left out of Time Machine. A full backup of the whole Mac can still include the Keychain. Treat a full-disk backup as a copy of the Mac.

File permissions are limited to your user. Another account on the Mac cannot read the folder.

## Who else can see it

You can. Apps you run as yourself can, because they are you as far as the Mac is concerned. Aftersight cannot stop another program you installed from reading an unlocked Keychain or from using the screen if macOS has allowed it.

The menu bar icon stays visible while recording is on, so a recording session is not silent.

If you connect an AI assistant with `aftersight mcp`, that assistant can search the text history you allow. Messaging apps are left out of MCP results by default (`mcp.excluded_bundle_ids`), and each call is limited to 30 days and written to the audit log. Aftersight marks that text as untrusted screen content and does not give the assistant a way to delete, export, or fetch images. If the assistant is a cloud service, the text it asked for leaves the Mac under that service's control. That transfer is the assistant, not Aftersight.

## How to pause

Use the menu bar, the app, the shortcut ⌥⌘P (change it in the app's settings), or:

```bash
aftersight pause --minutes 15
aftersight resume
```

Pause also happens on its own when the screen locks or the Mac sleeps.

## How to delete

Deletion is real only when both the encrypted files and, for a full wipe, the key are gone.

- Forget the last 5, 15, or 60 minutes from the menu bar or the app, or run `aftersight forget --last 15m`. The command asks you to confirm.
- Forget a specific minute from the frame viewer, or a range with `aftersight forget --from <time> --to <time>`.
- History older than 30 days is removed automatically. You can change the number of days. If the folder grows past the storage cap (20 GB by default), the oldest hours are removed first.
- Delete all data in the app's Privacy screen. The app asks twice; the second time you type `delete all data`. Aftersight first destroys the master key in the Keychain, which makes every encrypted screenshot and the database unreadable at once. It then removes the data and log folders, including settings, tokens, and the audit log, and restarts with recording off. If removing a file fails, what is left is ciphertext with no key.

Removing the app does not remove the folder. To delete history after the app is gone, delete `~/Library/Application Support/Aftersight`, delete `~/Library/Logs/Aftersight`, and delete the Keychain item `com.aftersight.master`.

An export you created with `aftersight export` is a decrypted copy in a folder you chose. Forgetting inside Aftersight does not delete that folder. Delete the export yourself if you do not want a plaintext copy.

## What this product does not do in this version

No audio. No account. No sync to your other computers. No upload of captures by Aftersight. Windows and Linux are later.

## The only network request

The background service makes no network connections. The app makes one kind, and only when you press **Check for updates** in Settings: it asks GitHub for the latest release's description and, if you then choose **Install and restart**, downloads that release. Those requests contain nothing captured and no identifier of yours beyond what any HTTPS request to GitHub carries (your IP address). Nothing checks for updates in the background.
