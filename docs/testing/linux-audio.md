# Linux audio

This is the run sheet and the results for `aftersight-audio-linux` (P2-10) on GNOME Wayland with PipeWire. It covers:

- the conformance suite;
- the microphone and device switching;
- per-app system audio;
- our own audio;
- live linking;
- the lock;
- a real Meet call;
- the inference backends.

The design is in [ADR 0045 "As built (P2-10)"](../adr/0045-linux-capture-wayland-x11.md#as-built-p2-10).

**Status (2026-12-25): items 1 to 6 and 8 pass on the Fedora 45 test VM under GNOME 51.2 (Wayland, GDM), with PipeWire 1.6.12 and WirePlumber. Item 7 (a real Google Meet call) has not been run.** The test is written and lints clean, but it needs a Google account and a second participant, which this run did not have.

The VM has no sound hardware, so devices are simulated:

- the microphones are `pw-loopback` virtual sources fed by `pw-play`;
- the "USB microphone" is a kernel sound card (`snd-aloop`), unplugged and replugged by unbinding and rebinding its driver;
- the "Bluetooth headset" is a virtual source at headset priority;
- the apps are `pw-play` players tagged by binary, name and node name.

No real microphone, USB device or Bluetooth headset was used; see [Not tested](#not-tested).

## Results

All 13 live tests passed in one run (`tests/live_linux.rs`, 328 s). The portable tests also pass: 23 unit, 13 conformance (fake graph), and 3 for the tone analyser.

| Item | Test | Result |
| --- | --- | --- |
| 1. Conformance suite | `t1_the_audio_conformance_suite_passes_on_real_pipewire` | **Pass.** The shared `AudioSource` contract passes on the PipeWire microphone (0.7 s) and on per-app system audio (0.7 s). The locked-session contract on both kept 0 chunks. Over the fake graph, `tests/conformance.rs` also passes 13/13. |
| 2a. Mic tone, FFT peak | `t2a_the_microphone_hears_a_1khz_tone_for_30_s` | **Pass.** 30.04 s recorded at 48 kHz mono. Peak at 1000.5 Hz, 198 dB above the floor. The floor is digital silence: a virtual source has no noise. |
| 2b. Default-source switching | `t2b_capture_follows_the_default_source_with_one_restart_per_device_per_10_s` | **Pass (simulated devices).** 12 changes, 12 followed, 13 stream opens, 12 supervisor restarts. The first 11 were 15 s apart, and each stream opened 56 to 248 ms after the change was seen. The 12th came 3 s after the 11th: the 10 s guard held it, and it followed after 6.2 s. The closest reopen of the same device was 17.4 s apart, so the limit of one restart per device per 10 s held. |
| 3. Per-app capture | `t3_per_app_capture_keeps_only_the_meeting_apps_1khz` | **Pass.** The fake meeting app played 1 kHz and another app 2 kHz. In `meetings_only` (the meeting app only) and in `always` with the 2 kHz app excluded, the peak was 1000.5 Hz with 2 kHz 171.5 dB lower (the target was over 40). |
| 4. Our own audio never captured | `t4_our_own_playback_never_reaches_the_capture` | **Pass.** This process played 3.3 kHz from a node carrying only our pid: not our name prefix, not our app ids. Our node was never linked, and 3.3 kHz was 113 dB below the meeting app's 1 kHz (the target was over 60). |
| 5. New app linked within 1 s; excluded app never | `t5_a_new_app_is_linked_within_1_s_and_an_excluded_app_never` | **Pass.** Five apps started mid-capture in `always` mode. Each was linked 5 to 15 ms after its node appeared, and at most 29 ms after its process started. The excluded app, started twice and watched for 5 s each time, was never linked, and its 2 kHz did not reach the capture. |
| 6. Lock: indicator off within 2 s; no chunks | `t6_locking_turns_the_mic_indicator_off_within_2_s_and_keeps_nothing`, plus screenshots | **Pass.** See below for the full timings, chunks and screenshots. |
| 7. Real Meet call in Firefox | `aftersight-daemon/tests/live_linux_meeting.rs`: `t7_a_real_meet_call_is_detected_within_15_s_transcribed_and_ends_within_90_s` | **Not run:** no Google account or second participant was available. The test is written, lints clean on Linux, and is ready to run. |
| 8. RTF per backend | `scripts/bench/linux-stt-rtf.sh` | **Recorded** (see [below](#8-rtf-per-backend)). On the VM's CPU, `whisper-small` misses the 0.5 target. |

### 6. The lock, in detail

The run locked with `loginctl lock-session`. Timings:

- `LockedHint` turned on 58 ms after the command.
- Our last node left the graph 467 ms after `LockedHint`; the target is 2 s.
- The session stayed locked for 20.3 s.

Chunks:

- 0 overlapped the locked interval;
- 2 before the lock and 2 after unlock (microphone and system audio), so the check was not empty;
- recording resumed 293 ms after unlock.

The screenshots match:

| When | GNOME microphone indicator |
| --- | --- |
| Recording, before the lock | On (orange, top bar) |
| Lock screen, woken 2 s after the lock | **Off** |
| Control: lock screen while `pw-record` keeps recording | On. The lock screen does show the indicator, so "off" above is a real result. |
| After unlock | On again |

GNOME turns the display off as soon as it locks. The lock-screen shots were taken after a Shift key press woke it.

### 7. A real Meet call, ready to run

The test runs what the daemon runs, with an in-memory store:

- PipeWire meeting signals;
- the Firefox URL, read over AT-SPI as screen capture reads it;
- the meeting state machine;
- the microphone and the meeting app's system audio through the real pipeline.

Then it writes the call's audio as 16 kHz clips and transcribes them with `stt_eval` (`whisper-small`). Some clip must have words. The criteria:

- detected within 15 s of `JOIN NOW`;
- not ended during 3 minutes in the call;
- a transcript;
- ended within 90 s of `LEAVE NOW`.

Both times include your reaction time.

### 8. RTF per backend

From the same VM (aarch64, 4 vCPU, no GPU), with the `eval` profile; the full table is in [PERF_BUDGET](../PERF_BUDGET.md#linux-inference-backends):

| Model | Backend | RTF | LibriSpeech WER | Meetings WER |
| --- | --- | --- | --- | --- |
| `whisper-small` | CPU, shipped build (`GGML_NATIVE=OFF`) | **1.354** (target under 0.5) | 3.67% | 0.81% |
| `whisper-small` | CPU, `GGML_NATIVE=ON` | 0.765 | 3.67% | 0.81% |
| `whisper-small` | Vulkan on llvmpipe (meetings set) | 0.989 | n/a | n/a |
| `parakeet-tdt-0.6b-v3` | ONNX Runtime CPU | 0.026 | 2.50% | 0.94% |

The CPU miss is recorded in ADR 0045. The decision waits for a run on x86_64 reference hardware. CUDA was not run, because the VM has no NVIDIA device.

## Run

Use a GNOME Wayland session started by **GDM**. GNOME Shell's lock screen works only with GDM: under another display manager it does not lock, and `org.gnome.ScreenSaver` is missing from the bus.

```sh
# portable: rules, mixer, adapters and the conformance suite over a fake graph
cargo test -p aftersight-audio-linux
cargo test -p aftersight-audio --test tone_analysis

# items 1 to 6 (one at a time is fine: add a name filter such as t3_)
cargo test -p aftersight-audio-linux --test live_linux -- --ignored --nocapture --test-threads=1
```

The tests make their own sources and players. Environment:

- `AFTERSIGHT_LIVE_DRIVER=vm`: `t2b` makes the device changes itself. Needs `sudo -n`, and `snd-aloop` from `kernel-modules-extra` on Fedora. Unset, `t2b` asks you to unplug and replug a USB microphone and to connect and disconnect a Bluetooth headset 10 times, waiting for each `followed` line.
- `AFTERSIGHT_LIVE_LOCK=loginctl`: `t6` locks and unlocks the session itself. Unset, it asks you to press Super+L, wait about 20 s, and unlock.
- Over SSH, set `XDG_SESSION_ID` to the desktop's session (the `seat0` row of `loginctl list-sessions`). Otherwise the lock signal reads the SSH session.
- For the item 6 screenshots: GNOME blanks the display on lock, so press a key about 1 s after locking to wake the lock screen. The control is to lock while `pw-record /tmp/x.wav` runs.

**Item 7** needs:

- accessibility on (`gsettings set org.gnome.desktop.interface toolkit-accessibility true`);
- `whisper-small` fetched (`python3 -I evals/stt/fetch_models.py whisper-small`) and `stt_eval` built (`scripts/bench/linux-stt-rtf.sh cpu` builds it);
- a Google account and a second person in the call.

```sh
AFTERSIGHT_STT_EVAL=target/stt-rtf-cpu/eval/examples/stt_eval \
  cargo test -p aftersight-daemon --test live_linux_meeting -- --ignored --nocapture
```

When `JOIN NOW` prints, join the call in Firefox with the microphone on, with the call's tab focused, and talk. Leave when `LEAVE NOW` prints.

**Item 8:**

```sh
python3 -I evals/stt/fetch_models.py whisper-small parakeet-tdt-0.6b-v3
scripts/bench/linux-stt-rtf.sh cpu vulkan onnx-cpu     # add cuda and onnx-cuda on an NVIDIA machine
```

**Component checks:** `l1` to `l6` in the same file cover the graph read, the microphone contract on a virtual source, links by policy, lock and pause, a default-source move, and another app recording as a meeting signal. All passed in the same run. The probe and indicator examples:

```sh
cargo run -p aftersight-audio-linux --example audio_probe
PIPEWIRE_REMOTE=nonexistent-remote cargo run -p aftersight-audio-linux --example audio_probe   # PulseAudio-only, simulated
HOLD_S=10 cargo run -p aftersight-audio-linux --example indicator_check
```

The live tests need:

- `pw-play`, `pw-record`, `pw-link`, `pw-cli`, `pw-loopback` and `pw-metadata` (from `pipewire-utils`);
- `wpctl` (from `wireplumber`);
- `loginctl`.

## Machine

- Fedora 45 aarch64 under QEMU (HVF) on an Apple M-series Mac, with 4 vCPU, 6 GB and kernel 7.2.11. Also installed: `kernel-modules-extra` (for `snd-aloop`) and Mesa Vulkan (llvmpipe).
- PipeWire 1.6.12, WirePlumber and pipewire-pulse.
- GNOME 51.2 on Wayland, through GDM with autologin.

## Fixed while testing

- **The live tests measured too little audio.** `RingConsumer::drain` clears its output before it fills it. The earlier helpers kept only the last batch, about 50 ms, so `l2` and `l3` (P2-10 build) measured tone shares on that batch instead of the intended second. The helpers now gather every batch. `l2` and `l3` still pass; `l3`'s shares (1.000, 0.500 and 1.001) are the same as before.
- **`t4`'s first tone sat on a harmonic.** Our own tone was first 3 kHz, which is an odd harmonic of the 16-bit 1 kHz tone (sine quantization adds odd harmonics, about 92 dB down). The test now uses 3.3 kHz and asserts the gap to 1 kHz, not "above the floor": synthetic audio has almost no floor.
- **`t6` first passed with nothing to check.** It kept no chunks at all, so "zero while locked" was empty. It now cuts chunks before the lock and records after unlock, and it asserts both are there.
- **The FFT analyser moved.** It was a Windows test helper and is now `aftersight_audio::conformance::tone`, shared by both backends. Its tests moved to `aftersight-audio/tests/tone_analysis.rs`.

## Not tested

- **Item 7, a real Google Meet call.** It needs your Google account and a second participant. Run it with the command above and add the numbers here.
- **Real devices.** No real microphone, USB hot-plug or Bluetooth headset was used. The USB stand-in is a real kernel sound card, unbound like an unplug; the headset is a virtual source at Bluetooth priority. Real Bluetooth profile switches (A2DP to HFP) were not exercised.
- **A real PulseAudio-only system.** It was only simulated (`PIPEWIRE_REMOTE` pointed at a missing socket).
- **Flatpak** (P2-30), the full daemon audio path on Linux, and **CUDA**.
