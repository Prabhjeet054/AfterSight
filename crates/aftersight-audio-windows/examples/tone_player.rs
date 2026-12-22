//! A test fixture for `tests/live_windows.rs`: plays a sine tone on the
//! default render device through WASAPI shared mode, as its own process
//! with its own audio session.
//!
//! ```text
//! tone_player --freq 1000 [--seconds 60] [--amp 0.3]
//! ```
//!
//! Prints `ready pid=<pid> freq=<hz>` once the stream has started, then plays
//! until `--seconds` pass or it is killed. The live tests copy the built
//! binary under other names (`aftersight-fake-meeting.exe`,
//! `aftersight-other-player.exe`) so that one fixture can be the "meeting
//! app" and another the "other player" or the excluded app: Windows matches
//! processes by image name.

#[cfg(not(windows))]
fn main() {
    eprintln!("tone_player plays through WASAPI and runs on Windows only");
}

#[cfg(windows)]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let value = |name: &str, default: f64| {
        args.iter()
            .position(|arg| arg == name)
            .and_then(|index| args.get(index + 1))
            .and_then(|text| text.parse().ok())
            .unwrap_or(default)
    };
    let freq = value("--freq", 1_000.0);
    let seconds = value("--seconds", 60.0);
    let amp = value("--amp", 0.3);
    if let Err(error) = win::play(freq, seconds, amp) {
        eprintln!("tone_player: {error}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
mod win {
    use std::io::Write;
    use std::time::{Duration, Instant};

    use windows::Win32::Media::Audio::{
        eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator,
        MMDeviceEnumerator, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
        AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
    };
    use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
    };

    const RATE: u32 = 48_000;
    const CHANNELS: u16 = 2;

    pub fn play(freq: f64, seconds: f64, amp: f64) -> windows::core::Result<()> {
        // SAFETY: joins the MTA on this thread for the process's lifetime.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok()?;
        // SAFETY: plain COM activation and calls on live interfaces below.
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }?;
        // SAFETY: as above.
        let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }?;
        // SAFETY: as above.
        let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }?;
        let block = CHANNELS * 4;
        let format = WAVEFORMATEX {
            wFormatTag: u16::try_from(WAVE_FORMAT_IEEE_FLOAT).unwrap_or(3),
            nChannels: CHANNELS,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * u32::from(block),
            nBlockAlign: block,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        // SAFETY: `format` is complete and outlives the call.
        unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                2_000_000,
                0,
                &raw const format,
                None,
            )
        }?;
        // SAFETY: the client is initialized.
        let buffer_frames = unsafe { client.GetBufferSize() }?;
        // SAFETY: as above.
        let render: IAudioRenderClient = unsafe { client.GetService() }?;
        // SAFETY: as above.
        unsafe { client.Start() }?;
        println!("ready pid={} freq={freq}", std::process::id());
        let _ = std::io::stdout().flush();

        let step = std::f64::consts::TAU * freq / f64::from(RATE);
        let mut phase = 0.0_f64;
        let started = Instant::now();
        while started.elapsed().as_secs_f64() < seconds {
            // SAFETY: the client is started.
            let padding = unsafe { client.GetCurrentPadding() }?;
            let free = buffer_frames.saturating_sub(padding);
            if free > 0 {
                // SAFETY: `free` frames fit; the buffer is ours until
                // ReleaseBuffer.
                let data = unsafe { render.GetBuffer(free) }?;
                let samples = free as usize * usize::from(CHANNELS);
                // SAFETY: WASAPI returned `free` frames of the float
                // format above: `samples` aligned f32 values.
                let out = unsafe { std::slice::from_raw_parts_mut(data.cast::<f32>(), samples) };
                for frame in out.chunks_exact_mut(usize::from(CHANNELS)) {
                    #[allow(clippy::cast_possible_truncation)]
                    let value = (phase.sin() * amp) as f32;
                    frame.fill(value);
                    phase = (phase + step) % std::f64::consts::TAU;
                }
                // SAFETY: releases exactly the frames taken.
                unsafe { render.ReleaseBuffer(free, 0) }?;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        // SAFETY: the client is started.
        unsafe { client.Stop() }?;
        Ok(())
    }
}
