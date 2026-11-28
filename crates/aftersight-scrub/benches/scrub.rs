//! Scrub 10 KB of mixed text. The stage budget is under 2 ms.

use std::hint::black_box;

use criterion::{criterion_group, criterion_main, Criterion};

use aftersight_scrub::{scrub, ScrubLevel};

fn mixed_10kb() -> String {
    let piece = "\
fn capture(frame: u32) -> bool { frame > 0 && frame < 4096 }
The quick brown fox jumps over the lazy dog on 2024-11-28.
uuid 550e8400-e29b-41d4-a716-446655440000 sha 0123456789abcdef0123456789abcdef01234567
https://example.com/docs?page=2&lang=en price $19.99 order 100200
Enter your password to continue. The secret of good design is restraint.
";
    let mut text = String::new();
    while text.len() < 10 * 1024 {
        text.push_str(piece);
        text.push_str(concat!(" sk-live-", "FAKEKEY1234567890abcd "));
        text.push_str("4111 1111 1111 1111 ");
    }
    text.truncate(10 * 1024);
    while !text.is_char_boundary(text.len()) {
        text.pop();
    }
    text
}

fn scrub_10kb(c: &mut Criterion) {
    let text = mixed_10kb();
    let mut group = c.benchmark_group("scrub");
    group.sample_size(30);
    group.bench_function("mixed_10kb_standard", |bencher| {
        bencher.iter(|| scrub(black_box(&text), black_box(ScrubLevel::Standard)));
    });
    group.finish();
}

criterion_group!(benches, scrub_10kb);
criterion_main!(benches);
