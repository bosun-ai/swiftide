//! Run each workload in a fresh process so peak RSS belongs to this run alone.
use anyhow::{Result, ensure};
use indexing_benchmarks::{Cache, Model, Sink, document};
use stats_alloc::{INSTRUMENTED_SYSTEM, StatsAlloc};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use swiftide_core::indexing::{IndexingStream, TextNode};
use swiftide_indexing::{
    Pipeline,
    transformers::{ChunkText, Embed},
};

#[global_allocator]
static ALLOC: &StatsAlloc<std::alloc::System> = &INSTRUMENTED_SYSTEM;

fn sample(phase: &str, sources: usize, outputs: usize) {
    let stats = ALLOC.stats();
    let live = stats.bytes_allocated - stats.bytes_deallocated;
    let proc_info = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let kib = |key: &str| {
        proc_info
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .and_then(|v| v.split_whitespace().next())
            .unwrap_or("")
    };
    println!(
        "{phase},{sources},{outputs},{live},{},{}",
        kib("VmRSS:"),
        kib("VmHWM:")
    );
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mode = args.next().unwrap_or_default();
    let count = args
        .next()
        .unwrap_or_else(|| "16384".into())
        .parse::<usize>()?;
    ensure!(count >= 16);
    let (kib, expected) = match mode.as_str() {
        "pipeline" => (4, count * 4),
        "cache" => (1, count),
        "errors" => (1, count.div_ceil(2)),
        _ => anyhow::bail!("expected pipeline, cache or errors"),
    };
    println!("phase,sources,outputs,live_bytes,rss_kib,peak_kib");
    let stored = Arc::new(AtomicUsize::default());
    let progress = stored.clone();
    let source = IndexingStream::iter((0..count).map(move |i| {
        if i % (count / 16) == 0 {
            sample("input", i, progress.load(Ordering::Relaxed));
        }
        let mut node = TextNode::new(document(kib));
        node.path = format!("docs/{i:012}.md").into();
        node.offset = i;
        Ok(node)
    }));
    let pipeline = Pipeline::from_stream(source).with_concurrency(4);
    let cache = Cache::default();
    let pipeline = match mode.as_str() {
        "pipeline" => pipeline
            .then_chunk(ChunkText::from_max_characters(1024))
            .then_in_batch(Embed::new(Model).with_batch_size(32)),
        "cache" => pipeline.filter_cached(cache.clone()),
        "errors" => pipeline
            .then(|node: TextNode| {
                ensure!(node.offset.is_multiple_of(2), "odd offset");
                Ok(node)
            })
            .filter_errors(),
        _ => unreachable!(),
    };
    let stats = pipeline
        .then_store_with(Sink(None))
        .filter(move |item| {
            if item.is_ok() {
                stored.fetch_add(1, Ordering::Relaxed);
            }
            true
        })
        .run()
        .await?;
    ensure!(stats.nodes_stored == expected as u64);
    ensure!(cache.writes.load(Ordering::Relaxed) == if mode == "cache" { count } else { 0 });
    sample("done", count, expected);
    Ok(())
}
