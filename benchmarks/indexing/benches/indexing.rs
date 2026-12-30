use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use indexing_benchmarks::{CASES, Case, Fixture};
use tokio::runtime::Builder;

fn indexing(c: &mut Criterion) {
    let serial = Builder::new_current_thread().enable_all().build().unwrap();
    let parallel = Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    for &(name, case) in CASES {
        let runtime = if matches!(case, Case::Index(4)) {
            &parallel
        } else {
            &serial
        };
        let fixture = Fixture::new(case).unwrap();
        let mut group = c.benchmark_group(name);
        group.nresamples(10_000);
        group.throughput(fixture.bytes().map_or_else(
            || Throughput::Elements(fixture.node_count() as u64),
            |b| Throughput::Bytes(b as u64),
        ));
        group.bench_function("run", |b| {
            b.to_async(runtime).iter_batched(
                || fixture.inputs(),
                |nodes| async { fixture.run(nodes).await.unwrap() },
                BatchSize::PerIteration,
            );
        });
        group.finish();
    }
}
criterion_group!(benches, indexing);
criterion_main!(benches);
