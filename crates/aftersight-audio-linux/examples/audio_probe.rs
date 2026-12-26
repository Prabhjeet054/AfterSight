//! Prints what the Linux audio backend sees: the server, the guidance
//! shown without PipeWire, and a summary of the graph (counts only: no
//! names). Run sheet: `docs/testing/linux-audio.md`.
//!
//! `cargo run -p aftersight-audio-linux --example audio_probe`

#[cfg(target_os = "linux")]
fn main() {
    use aftersight_audio_linux::model::{AudioOs, MediaClass};
    use aftersight_audio_linux::rules;
    use aftersight_audio_linux::sys::PipeWireOs;

    let Ok(os) = PipeWireOs::start() else {
        println!("could not start the PipeWire thread");
        return;
    };
    let server = os.server();
    println!("server: {server:?} (sandboxed: {})", os.sandboxed());
    if let Some(text) = rules::server_guidance(server, os.sandboxed()) {
        println!("guidance: {text}");
    }
    let graph = os.graph();
    let count = |class| graph.nodes.iter().filter(|node| node.class == class).count();
    println!(
        "sources {} sinks {} app streams out {} in {} links {} default source {} default sink {} clock {:?}",
        count(MediaClass::Source),
        count(MediaClass::Sink),
        count(MediaClass::StreamOutput),
        count(MediaClass::StreamInput),
        graph.links.len(),
        graph.default_source.is_some(),
        graph.default_sink.is_some(),
        graph.clock_rate,
    );
    println!("availability: {:?}", rules::availability(server, os.links_refused()));
}

#[cfg(not(target_os = "linux"))]
fn main() {
    println!("audio_probe runs on Linux only");
}
