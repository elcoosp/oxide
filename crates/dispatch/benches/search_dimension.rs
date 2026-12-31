//! Criterion bench for the V2-E02 tail — the declared search dimension's
//! per-request cost. The route stage folds `search_dimension` into the §11
//! L0 params spelling for routes whose `page.server.ts` declares a
//! `searchSchema`; the canonical (query-less) request is the `no_query`
//! arm — a `None` pass-through, byte-identical to the pre-E02 key paths.

use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use oxide_fw_dispatch::url::search_dimension;

fn bench_search_dimension(c: &mut Criterion) {
    let mut g = c.benchmark_group("search_dimension");
    g.bench_function("no_query", |b| {
        b.iter(|| {
            black_box(search_dimension(black_box("/blog/oxide")));
        });
    });
    g.bench_function("two_pairs_sorted", |b| {
        b.iter(|| {
            black_box(search_dimension(black_box("/blog/oxide?b=2&a=1")));
        });
    });
    g.bench_function("eight_pairs_repeated_keys", |b| {
        b.iter(|| {
            black_box(search_dimension(black_box(
                "/blog/oxide?tag=b&tag=a&page=2&q=oxide&x=1&flag&y=9&z=0",
            )));
        });
    });
    g.finish();
}

criterion_group!(benches, bench_search_dimension);
criterion_main!(benches);
