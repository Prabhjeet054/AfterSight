//! Encrypt and atomically write a 400 KB buffer, the stage budget for one JPEG.
//!
//! On Apple Silicon the cipher is under 1 ms. `encrypt_to_file` also fsyncs the
//! file and the parent directory, and that flush is most of the measured time.

use std::hint::black_box;
use std::io::Cursor;
use std::time::Duration;

use criterion::{criterion_group, criterion_main, Criterion};
use tempfile::tempdir;

use aftersight_core::FrameId;
use aftersight_crypto::{encrypt_to_file, MediaKeyId, SegmentKey};

fn encrypt_write_400kb(c: &mut Criterion) {
    let key = SegmentKey::new([0x3c; 32]);
    let key_id = MediaKeyId::new([0x4d; 16]);
    let frame = FrameId::from_raw(1);
    let jpeg = vec![0xa5u8; 400 * 1024];
    let dir = tempdir().expect("temporary directory");
    let dest = dir.path().join("frame.asm");

    let mut group = c.benchmark_group("asm1");
    group.sample_size(30);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(4));
    group.bench_function("encrypt_write_400kb", |b| {
        b.iter(|| {
            encrypt_to_file(
                black_box(&key),
                black_box(&key_id),
                black_box(frame),
                Cursor::new(black_box(jpeg.as_slice())),
                black_box(&dest),
            )
            .expect("encrypt and write");
        });
    });
    group.finish();
}

criterion_group!(benches, encrypt_write_400kb);
criterion_main!(benches);
