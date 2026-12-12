//! Testing prompt 05, item 5: silence is not failure. Two minutes of
//! all-zero buffers keep a device Healthy and store nothing; ten seconds with
//! no buffers at all raise exactly one `DeviceStalled` event, at 10 s and not
//! before.

mod common;

use aftersight_audio::{AudioEvent, DeviceChange, DeviceState, PipelineConfig};
use common::{rig, START_TS};

#[test]
fn zero_valued_buffers_are_healthy_and_no_buffers_for_ten_seconds_stall() {
    let rig = rig(48_000, 2, PipelineConfig::default(), &["x"]);
    let id = rig.device.uid_hash;
    let mut events = rig.pipeline.subscribe();

    // Two minutes of zeros, as 10 ms callbacks.
    rig.play(&vec![0.0_f32; 48_000 * 2 * 120]);
    let health = rig.pipeline.health(&id).unwrap();
    assert_eq!(health.state, DeviceState::Healthy);
    assert_eq!(health.last_buffer_at, Some(START_TS + 120_000));
    assert_eq!(health.overruns, 0);
    assert_eq!(rig.store.chunks().len(), 0, "silence is not stored");
    assert!(
        std::iter::from_fn(|| events.try_recv().ok())
            .all(|event| !matches!(event, AudioEvent::DeviceStalled { .. })),
        "silence raised a stall"
    );

    // No buffers at all: 9.99 s is fine, 10 s is a stall.
    for _ in 0..999 {
        rig.clock.advance(10);
        rig.pipeline.pump();
    }
    assert_eq!(rig.pipeline.health(&id).unwrap().state, DeviceState::Healthy);
    rig.clock.advance(10);
    rig.pipeline.pump();
    assert_eq!(rig.pipeline.health(&id).unwrap().state, DeviceState::Stalled);
    // A long stall is still one event.
    for _ in 0..100 {
        rig.clock.advance(100);
        rig.pipeline.pump();
    }
    let stalls: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
        .filter(|event| matches!(event, AudioEvent::DeviceStalled { .. }))
        .collect();
    assert_eq!(stalls, [AudioEvent::DeviceStalled { device: id }]);

    // Buffers again (still silent): Healthy, with a Recovered event.
    rig.play(&vec![0.0_f32; 48_000 * 2 / 10]);
    assert_eq!(rig.pipeline.health(&id).unwrap().state, DeviceState::Healthy);
    assert!(std::iter::from_fn(|| events.try_recv().ok())
        .any(|event| event
            == AudioEvent::DeviceChanged { device: id, change: DeviceChange::Recovered }));
}
