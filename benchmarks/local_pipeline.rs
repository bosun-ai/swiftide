use anyhow::Result;
use criterion::{Criterion, criterion_group, criterion_main};
use swiftide::{
    indexing::Pipeline,
    indexing::loaders::FileLoader,
    indexing::persist::MemoryStorage,
    indexing::transformers::{ChunkMarkdown, Embed},
    integrations::fastembed::FastEmbed,
};

/// Indexes the README with local embeddings into memory, once.
async fn run_pipeline(model: FastEmbed) -> Result<()> {
    let stats = Pipeline::from_loader(
        FileLoader::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../README.md"))
            .with_extensions(&["md"]),
    )
    .then_chunk(ChunkMarkdown::from_chunk_range(20..256))
    .then_in_batch(Embed::new(model))
    .then_store_with(MemoryStorage::default())
    .run()
    .await?;
    anyhow::ensure!(stats.nodes_stored > 0);
    Ok(())
}

fn criterion_benchmark(c: &mut Criterion) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let model = FastEmbed::builder().batch_size(10).build().unwrap();
    c.bench_function("index_readme_fastembed", |b| {
        b.to_async(&runtime)
            .iter(|| async { run_pipeline(model.clone()).await.unwrap() })
    });
}

criterion_group!(benches, criterion_benchmark);
criterion_main!(benches);
