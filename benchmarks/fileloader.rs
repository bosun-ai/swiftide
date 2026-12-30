use criterion::{Criterion, criterion_group, criterion_main};
use futures_util::TryStreamExt;
use swiftide::{indexing::loaders::FileLoader, traits::Loader};
use temp_dir::TempDir;

fn criterion_benchmark(c: &mut Criterion) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    for count in [1, 10] {
        let dir = TempDir::new().unwrap();
        for index in 0..count {
            std::fs::write(
                dir.child(format!("{index}.rs")),
                include_bytes!("fileloader.rs"),
            )
            .unwrap();
        }
        c.bench_function(&format!("load_files_{count}"), |b| {
            b.to_async(&runtime).iter(|| async {
                let mut stream = FileLoader::new(dir.path())
                    .with_extensions(&["rs"])
                    .into_stream();
                let mut loaded = 0;
                while stream.try_next().await.unwrap().is_some() {
                    loaded += 1;
                }
                assert_eq!(loaded, count);
            });
        });
    }
}
criterion_group!(benches, criterion_benchmark);
criterion_main!(benches);
