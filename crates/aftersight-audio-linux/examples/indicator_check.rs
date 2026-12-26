//! Opens and destroys our streams in phases, for checking the desktop's
//! microphone indicator by eye or screenshot (`docs/testing/linux-audio.md`,
//! item 4). Each phase prints a line and holds for `HOLD_S` seconds
//! (default 8): the microphone stream open, then closed (what lock and
//! pause do), then the system-audio capture open, then closed.
//!
//! Needs a default source (a real microphone, or the virtual one the run
//! sheet makes with `pw-loopback`).
//!
//! `cargo run -p aftersight-audio-linux --example indicator_check`

#[cfg(target_os = "linux")]
fn main() {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use aftersight_audio::engine::system::{SystemPlatform, SystemScope};
    use aftersight_audio::{ring_for, AudioSource};
    use aftersight_audio_linux::sys::PipeWireOs;
    use aftersight_audio_linux::{LinuxMicrophone, LinuxSystemAudio};

    let hold =
        Duration::from_secs(std::env::var("HOLD_S").ok().and_then(|s| s.parse().ok()).unwrap_or(8));
    let deadline = || Instant::now() + Duration::from_secs(2);
    let os = PipeWireOs::start().expect("the PipeWire thread");
    let mic = LinuxMicrophone::new(Arc::clone(&os)).expect("microphone");
    let snapshot =
        aftersight_audio::engine::mic::MicPlatform::snapshot(&mic, deadline()).expect("snapshot");
    let device = snapshot
        .devices
        .iter()
        .find(|info| Some(info.uid_hash) == snapshot.default_input)
        .cloned()
        .expect("a default source");

    let (producer, consumer) = ring_for(device.sample_rate, device.channels);
    mic.start(&device.uid_hash, producer, deadline()).expect("mic started");
    println!("PHASE mic-open");
    std::thread::sleep(hold);
    mic.stop(&device.uid_hash, deadline()).expect("mic stopped");
    println!("PHASE mic-closed (callbacks {})", consumer.callbacks());
    std::thread::sleep(hold);

    let system = LinuxSystemAudio::new(Arc::clone(&os)).expect("system audio");
    let snapshot = system.snapshot(deadline()).expect("snapshot");
    let plan = system.plan(&SystemScope::Global, &[], &snapshot).expect("plan");
    system.set_plan(plan);
    let info = system.device();
    let (producer, _consumer) = ring_for(info.sample_rate, 1);
    system.start(&info.uid_hash, producer, deadline()).expect("system started");
    println!("PHASE system-open");
    std::thread::sleep(hold);
    system.stop(&info.uid_hash, deadline()).expect("system stopped");
    println!("PHASE system-closed");
    std::thread::sleep(hold);
    println!("PHASE done");
}

#[cfg(not(target_os = "linux"))]
fn main() {
    println!("indicator_check runs on Linux only");
}
