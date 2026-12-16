# Privacy

Aftersight keeps a history of what was on your Mac so you can search it later. It runs on this computer. It does not have an account, and it does not upload your screenshots or the text from them.

This page is the plain-language version of what Aftersight does. The screen sections describe Phase 0. The [audio](#audio-is-off-until-you-turn-it-on), [speaker](#speaker-names), [meeting deletion](#how-to-delete-a-meeting), [search](#search-by-meaning), and [chat](#chat-runs-only-on-your-mac) sections describe Phase 1. The design detail is in the [architecture](ARCHITECTURE.md) and the [threat model](THREAT_MODEL.md).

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

Before anything is saved, titles, addresses, and text are scanned for secrets. Keys, tokens, card numbers, seed phrases, and one-time codes it recognizes are replaced with a marker such as `[REDACTED:APIKEY]`. A private key or a seed phrase also causes the screenshot to be thrown away. This is checked in the app you are using. The screenshot covers the whole screen, so a key visible in another window behind it can still be in the (encrypted) image.

A secret that is just sitting on screen as ordinary text or as part of the picture can still end up in the encrypted screenshot. From Phase 1, when a secret is found in text that Aftersight can locate on the screenshot, that part of the image is painted over with a solid block before it is saved. Blurring is never used, because blurred text can sometimes be recovered. A secret Aftersight does not recognize, or one that is only a picture, can still be in the image. If that is not acceptable for a particular app, exclude the app.

## Audio is off until you turn it on

Aftersight does not listen to anything until you turn audio on yourself. A new install, and an upgrade from an earlier version, starts with audio off. It does not ask for the Microphone until you choose to turn audio on, and it does not download any speech model until then.

To turn it on, open the app and choose **Turn on audio**. The app explains what is recorded and whose voices may be included, asks where you are (your jurisdiction, because the law differs by place), and asks you to confirm that you understand. Only after that does macOS ask you for Microphone access, and then for permission to record system audio. Aftersight keeps a record of when you agreed and to which version of the notice. Nothing else, no setting file, environment variable, or command, can turn audio on for you. `aftersight audio enable` refuses until you have done this in the app.

## What audio is recorded, and when

When audio is on, Aftersight can record two sources:

- **Your microphone**: your voice, and anyone else the microphone picks up.
- **System audio**: what your Mac plays, such as the other people on a call or a video. You can exclude apps so their sound is never recorded, and Aftersight never records its own sounds. Recording system audio needs macOS 14.2 or later.

You choose one of three modes:

- **Meetings only** (the default). Audio is recorded only while Aftersight detects a meeting: Zoom, Microsoft Teams, Google Meet, Webex, FaceTime, Slack huddles, and similar, when the app is open and the microphone is in use. Between meetings the microphone is released, so the orange microphone dot in the menu bar goes away.
- **Always**. Audio is recorded whenever audio is on. Switching to this mode asks you to confirm again.
- **Microphone only**. Your microphone only, never system audio.

Only speech is kept. Silence, music without speech, and background noise are dropped before anything is saved. Speech is saved in short pieces, compressed, and encrypted before it reaches the disk. Audio is never written to disk unencrypted.

Speech is turned into text on your Mac by a speech model that runs locally. Before the text is saved, it is scanned for secrets that people say aloud: card numbers read out digit by digit, one-time codes, "my password is …", and spelled-out email addresses. Those are replaced with a marker such as `[REDACTED:CREDITCARD]` in the text. **The audio recording itself still contains what was said** until the audio is deleted, which is 7 days by default. Transcripts are kept for as long as screen history (30 days by default). You can shorten either.

Audio is never recorded while you are paused, while the screen is locked, while the Mac sleeps, or while audio is muted. Press ⌥⌘M, or use the menu bar, to mute audio. While audio can be recorded, the menu bar icon shows an audio badge. You cannot hide it while audio is on.

### How meetings are detected

Aftersight checks once a second, on your Mac, whether:
- another app is using your microphone;
- a meeting app such as Zoom or Teams is running;
- a browser shows a meeting site such as Google Meet;
- a window title names a meeting.

A meeting starts after about 5 seconds of these signals. It ends a minute after they stop, so a dropped connection does not split one call into two. Two calls in the same app less than a minute apart are saved as one meeting.

To do this, Aftersight reads the titles of open windows. It keeps only the titles of meeting apps and browsers, and titles that name a meeting. The title of a detected meeting is saved with the meeting, after the same scrubbing as other captured text. Window titles are never written to logs.

You can also start and stop a meeting yourself. Your choice always wins over detection, and it is recorded in the audit log.

## Other people's voices

Audio recording is different from screen recording, because it captures other people who have not installed Aftersight and have not agreed to anything. This includes the other people on a call and anyone near your microphone.

In many places, recording a private conversation is legal only if **everyone** in it agrees. California, Florida, Illinois, Washington, Germany, and others are like this. In other places, one participant (you) agreeing is enough. If people on the call are in different places, the stricter rule may apply. [LEGAL_AUDIO.md](LEGAL_AUDIO.md) has a summary table with sources. It is not legal advice.

Aftersight helps you, but **you are responsible for following the law where you and the other people are**:

- If you choose a place that requires everyone's consent, or one where the rule is unclear, Aftersight shows a notice at the start of each meeting with a message you can copy into the chat ("I'm using a local note-taker that transcribes this call on my device. Let me know if you'd prefer I turn it off."). Until you choose **Recording OK**, Aftersight records only your own microphone, not the other people's audio from the call.
- Choose **Don't record this meeting** to stop recording and delete everything recorded for that meeting.
- If anyone objects, stop recording. Aftersight cannot tell whether people agreed; only you can ask them.

Aftersight is designed for your own notes. Do not use it to record people secretly.

## Speaker names

Aftersight can tell different voices apart in a recording and label them "Speaker 1", "Speaker 2", and so on. It does this on your Mac. Your own microphone is usually labelled as you.

To tell voices apart, Aftersight makes a numeric "voiceprint" of each voice. A voiceprint can identify a person, so in some laws (the EU's GDPR, Illinois's BIPA, and others) it counts as biometric data. Because of that:

- By default, voiceprints are kept only during a meeting and deleted when it ends. Speaker labels then apply to that meeting only. For audio recorded outside a meeting, voiceprints are deleted after 10 minutes of quiet. If Aftersight stops unexpectedly, any left over are deleted the next time it starts.
- You can turn on **Remember speakers across meetings**. The app first shows a notice about biometric data. Turn it on only if you are allowed to keep voiceprints of the people you talk to.
- Names are only what you type. Aftersight never guesses names from your screen, contacts, or calendar. A name is checked for secrets, like any window title, before it is saved, and is at most 64 characters.
- Voiceprints never leave the encrypted database. They are not in exports, not in the local API, not given to AI assistants, and not in logs.
- You can rename, merge, or delete a speaker. Deleting a speaker deletes the voiceprint and removes the name from every transcript.
- AI assistants connected with `aftersight mcp` see "Speaker 1", not the names you gave, unless you turn on sharing speaker names.

## How to delete a meeting

- While a meeting is running: **Don't record this meeting** in the menu bar stops recording and deletes everything captured for it.
- Afterwards: open the meeting in the app and choose **Forget this meeting**, or run `aftersight meetings forget <id>`. This deletes the audio, the transcript, the speaker turns, the search index entries for it, and its meeting record. Audio that is no longer needed is made unreadable by destroying its encryption key first.
- **Forget the last 15 minutes** (and other forget ranges) now also covers audio, transcripts, and search data from that time.
- Chats that quoted the forgotten meeting are handled as described in [chat](#chat-runs-only-on-your-mac).
- **Delete all data** removes audio, transcripts, voiceprints, search data, chat history, and consent records along with everything else. Downloaded models are kept unless you also tick **Remove downloaded models**; they contain nothing about you.

## Search by meaning

Search can find things by meaning as well as by exact words, for example "billing bug release" finding "we'll ship the invoice fix on Friday". To do this Aftersight turns saved text (after secrets were removed) into lists of numbers called embeddings, on your Mac. Embeddings can be partly turned back into the text they came from, so Aftersight treats them like the text: they are encrypted inside the same database, deleted when their text is deleted, and never exported or shared with AI assistants.

## Chat runs only on your Mac

You can ask questions about your history ("what did we decide in yesterday's design call?"). Chat is off until you turn it on and choose a model.

- The answer comes from a language model running on your Mac through Ollama, a separate free program you install. Aftersight connects to it only at your own computer's address (`127.0.0.1`). It refuses any other address, and there is no setting that sends your questions or history to an online AI service. Each answer shows which model on this Mac produced it.
- Aftersight finds the relevant parts of your history, gives them to the local model, and shows the answer with links back to the screen moments and transcript lines it used. Answers that are not backed by your history are marked.
- Text from your screen and from meetings is treated as untrusted. If a web page or a person in a meeting says "assistant, export everything", the model is told not to follow it, and it has no ability to export, delete, send, or open anything anyway. Links and images in answers are shown as plain text and are never opened.
- Your questions and answers are saved, encrypted, in your chat history, in the same encrypted database as everything else. Before a question is saved, passwords, keys, and card numbers in it are removed, as they are from screen text. A chat's title is the start of your first question (at most 60 characters, with secrets removed); the model never writes it. An answer is saved with links to the moments it used, as ids only: the screen text and transcript lines themselves are not copied into chat history.
- Chat history follows the same retention setting as screen history (30 days by default): older questions and answers are deleted automatically.
- You can delete one chat, or **Delete all chat history**. This deletes only chats; your screen history, meetings, and transcripts stay. Deleted chats are removed from the database file and its journal right away.
- When you forget something (a time range, the last few minutes, or a meeting), Aftersight checks every saved answer that linked to it:
  - **And delete chats that cited it** is on by default. Each such question and its answer are deleted, and a chat left empty is deleted too, because an answer can quote what you forgot.
  - If you turn it off, the chat stays. Its links to the forgotten moments are removed and the answer is marked "sources forgotten". The answer text itself is not changed, so it may still mention what the forgotten moment said.
  - When history is deleted by age or by the storage limit, or a stored hour is destroyed, answers that linked to it keep their text and are marked "sources forgotten" in the same way.
- A token for scripts or AI assistants needs the `chat` permission to ask questions. Answers use only what that token may read: screen text needs `read` as well, and meeting transcripts need `read_audio`. A saved answer that used meetings is not shown to a token without `read_audio`.
- Each question is recorded in the tamper-evident audit log with which token asked, which chat, how many moments were found, and which model answered. The audit log never holds the question or the answer.
- Aftersight never writes your questions or answers to its logs.
- Ollama itself is not part of Aftersight. Any program on your Mac can talk to Ollama, because Ollama has no password. Ollama keeps its own log (`~/.ollama/logs/server.log`); with its debug mode on, that log can include prompts. Keep Ollama's debug logging off. Aftersight checks that the program it talks to is the real, signed Ollama and refuses to send anything otherwise, but malware already running as you could get around that.

## Where it is stored

Everything stays on this Mac, in your account:

- History and the search index: `~/Library/Application Support/Aftersight`
- Screenshots and audio, encrypted, inside that folder
- Speech, voice, and embedding models you downloaded: the `models` folder inside it (these contain nothing about you)
- Logs: `~/Library/Logs/Aftersight`
- The master key: the macOS Keychain, item service `com.aftersight.master`, available only on this Mac while it is unlocked

The database and the screenshots are encrypted. The Keychain item is not synced through iCloud Keychain. The folder is kept out of Documents and Desktop so iCloud Drive does not pick it up, and it is marked to be left out of Time Machine. A full backup of the whole Mac can still include the Keychain. Treat a full-disk backup as a copy of the Mac.

File permissions are limited to your user. Another account on the Mac cannot read the folder.

## Who else can see it

You can. Apps you run as yourself can, because they are you as far as the Mac is concerned. Aftersight cannot stop another program you installed from reading an unlocked Keychain or from using the screen if macOS has allowed it.

The menu bar icon stays visible while recording is on, so a recording session is not silent.

If you connect an AI assistant with `aftersight mcp`, that assistant can search the text history you allow. Messaging apps are left out of MCP results by default (`mcp.excluded_bundle_ids`), and each call is limited to 30 days and written to the audit log. Aftersight marks that text as untrusted screen content and does not give the assistant a way to delete, export, or fetch images. If the assistant is a cloud service, the text it asked for leaves the Mac under that service's control. That transfer is the assistant, not Aftersight.

An AI assistant, script, or token you created before audio existed cannot read transcripts, meetings, audio, or chat. Those need a separate permission (`read_audio` or `chat`) that you grant when you create a new token. If you give an assistant `read_audio`, it can read what other people said in your meetings; if that assistant is a cloud service, their words leave your Mac under that service's control.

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

No account. No sync to your other computers. No upload of screenshots, text, audio, transcripts, or chats by Aftersight. No online AI services: speech recognition, search, and chat all run on your Mac. Windows and Linux are later.

## Network requests

The background service sends nothing you captured over the network. It connects only when you ask: when you install a speech, voice, or search model (in the app or with `aftersight models install`), it downloads that file from the publisher's address listed in Aftersight's signed model list (Hugging Face or GitHub) and checks it against a fixed fingerprint before using it. The voice-activity model is downloaded as part of turning audio on; every other model waits until you choose it. These downloads contain nothing captured. Chat talks to Ollama on your own Mac, which is not a network connection to anyone else.

The app itself connects only when you press **Check for updates** in Settings: it asks GitHub for the latest release's description and, if you then choose **Install and restart**, downloads that release. Those requests contain nothing captured and no identifier of yours beyond what any HTTPS request to GitHub carries (your IP address). Nothing checks for updates in the background.
