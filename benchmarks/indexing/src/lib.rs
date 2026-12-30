//! Shared inputs and operations for the timing and heap runners.
mod pipelines;
mod transformers;

pub use pipelines::{Cache, Flow};
use std::hint::black_box;
pub use transformers::Stage;

use anyhow::{Result, ensure};
use async_trait::async_trait;
use futures_util::TryStreamExt;
use swiftide_core::{
    Embeddings,
    chat_completion::errors::LanguageModelError,
    indexing::{
        BatchableTransformer, ChunkerTransformer, EmbedMode, EmbeddedField, EmbeddingModel,
        IndexingStream, Loader, Persist, TextNode,
    },
};
use swiftide_indexing::{
    Pipeline,
    loaders::FileLoader,
    persist::MemoryStorage,
    transformers::{ChunkMarkdown, ChunkText, Embed},
};
use temp_dir::TempDir;

const DIM: usize = 384;
const ROWS: usize = 257;

#[derive(Clone, Copy, Debug)]
pub enum Case {
    Load(usize, usize),
    Text(usize),
    Markdown(usize),
    Prepare(bool),
    EmbedBatch(usize),
    Store(bool),
    Stage(Stage),
    Flow(Flow),
    Overhead,
    Index(usize),
}

use Case::{EmbedBatch, Index, Load, Markdown, Overhead, Prepare, Store, Text};

pub const CASES: &[(&str, Case)] = &[
    ("load_large", Load(1, 1024)),
    ("load_many", Load(100, 4)),
    ("text_small", Text(64)),
    ("text_large", Text(1024)),
    ("markdown_small", Markdown(64)),
    ("markdown_large", Markdown(1024)),
    ("prepare_plain", Prepare(false)),
    ("prepare_metadata", Prepare(true)),
    ("embed_1", EmbedBatch(1)),
    ("embed_32", EmbedBatch(32)),
    ("embed_256", EmbedBatch(256)),
    ("store_single", Store(false)),
    ("store_batch", Store(true)),
    ("node_id", Case::Stage(Stage::Identity)),
    ("node_fanout", Case::Stage(Stage::Fanout)),
    ("chunk_rust", Case::Stage(Stage::Rust)),
    ("chunk_php", Case::Stage(Stage::Php)),
    ("code_outline", Case::Stage(Stage::Outline)),
    ("compress_outline", Case::Stage(Stage::Compress)),
    ("cobol_symbols", Case::Stage(Stage::Cobol)),
    ("oracle_forms", Case::Stage(Stage::Forms)),
    ("code_symbols", Case::Stage(Stage::Symbols)),
    ("qa_code", Case::Stage(Stage::CodeQa)),
    ("qa_text", Case::Stage(Stage::TextQa)),
    ("summary", Case::Stage(Stage::Summary)),
    ("keywords", Case::Stage(Stage::Keywords)),
    ("title", Case::Stage(Stage::Title)),
    ("sparse_embed", Case::Stage(Stage::Sparse)),
    ("cache_hits", Case::Flow(Flow::Hits)),
    ("cache_misses", Case::Flow(Flow::Misses)),
    ("split_merge", Case::Flow(Flow::Split)),
    ("filter_errors_batch_store", Case::Flow(Flow::Recover)),
    ("expand_filter", Case::Flow(Flow::Expand)),
    ("graph_fanout", Case::Flow(Flow::Graph)),
    ("index_docs", Case::Flow(Flow::Docs)),
    ("index_repository", Case::Flow(Flow::Repository)),
    ("pipeline", Overhead),
    ("index_serial", Index(1)),
    ("index_parallel", Index(4)),
];

#[derive(Debug, Clone)]
pub struct Model;

#[async_trait]
impl EmbeddingModel for Model {
    async fn embed(&self, input: Vec<String>) -> Result<Embeddings, LanguageModelError> {
        Ok(input
            .iter()
            .map(|s| vec![f32::from(s.as_bytes()[0]); DIM])
            .collect())
    }
}

#[derive(Debug, Clone)]
pub struct Sink(pub Option<usize>);

#[async_trait]
impl Persist for Sink {
    type Input = String;
    type Output = String;
    fn batch_size(&self) -> Option<usize> {
        self.0
    }
    async fn setup(&self) -> Result<()> {
        Ok(())
    }
    async fn store(&self, node: TextNode) -> Result<TextNode> {
        Ok(node)
    }
    async fn batch_store(&self, nodes: Vec<TextNode>) -> IndexingStream<String> {
        nodes.into()
    }
}

pub struct Fixture {
    case: Case,
    nodes: Vec<TextNode>,
    directory: Option<TempDir>,
}

pub fn document(kib: usize) -> String {
    let mut section = String::from("## Indexing café\n\n");
    section.push_str(&"A paragraph about streaming documents. ".repeat(25));
    section.push_str(&"x".repeat(1022 - section.len()));
    section.push_str("\n\n");
    section.repeat(kib)
}

impl Fixture {
    /// # Errors
    /// Returns file creation errors.
    pub fn new(case: Case) -> Result<Self> {
        let mut directory = None;
        let nodes = match case {
            Case::Stage(stage) => stage.inputs(),
            Case::Flow(flow) => flow.inputs(),
            Load(..) | Index(_) => {
                let (files, kib) = if let Load(n, k) = case {
                    (n, k)
                } else {
                    (8, 32)
                };
                let dir = TempDir::new()?;
                let data = document(kib);
                for i in 0..files {
                    std::fs::write(dir.child(format!("{i:03}.md")), &data)?;
                }
                directory = Some(dir);
                vec![]
            }
            Text(k) | Markdown(k) => vec![TextNode::new(document(k))],
            _ => {
                let mut node = TextNode::new(document(1));
                if matches!(case, Prepare(true)) {
                    node.embed_mode = EmbedMode::Both;
                    for i in 0..8 {
                        node.metadata
                            .insert(format!("field{i}"), "example metadata value");
                    }
                }
                if matches!(case, Store(_)) {
                    node.with_vectors([(EmbeddedField::Combined, vec![1.; DIM])]);
                }
                vec![node; if matches!(case, Overhead) { 1000 } else { ROWS }]
            }
        };
        Ok(Self {
            case,
            nodes,
            directory,
        })
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    pub fn inputs(&self) -> Vec<TextNode> {
        self.nodes.clone()
    }

    pub fn bytes(&self) -> Option<usize> {
        match self.case {
            Load(n, k) => Some(n * k * 1024),
            Markdown(k) | Text(k) => Some(k * 1024),
            Index(_) => Some(8 * 32 * 1024),
            _ => None,
        }
    }

    /// # Errors
    /// Propagates indexing failures and rejects incomplete work.
    pub async fn run(&self, mut nodes: Vec<TextNode>) -> Result<()> {
        let loader = || -> Result<_> {
            Ok(FileLoader::new(
                self.directory
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("missing fixture"))?
                    .path(),
            )
            .with_extensions(&["md"]))
        };
        match self.case {
            Case::Stage(stage) => stage.run(nodes).await?,
            Case::Flow(flow) => flow.run(nodes).await?,
            Load(n, k) => {
                let mut stream = loader()?.into_stream();
                let mut count = 0;
                while let Some(node) = stream.try_next().await? {
                    ensure!(black_box(node).chunk.len() == k * 1024);
                    count += 1;
                }
                ensure!(count == n);
            }
            Text(k) | Markdown(k) => {
                let node = nodes.remove(0);
                let stream = if matches!(self.case, Text(_)) {
                    ChunkText::from_max_characters(1024)
                        .transform_node(node)
                        .await
                } else {
                    ChunkMarkdown::from_max_characters(1024)
                        .transform_node(node)
                        .await
                };
                consume(stream, k, false).await?;
            }
            Prepare(rich) => {
                ensure!(nodes.len() == ROWS);
                for node in nodes {
                    ensure!(black_box(node.as_embeddables()).len() == if rich { 10 } else { 1 });
                }
            }
            EmbedBatch(size) => {
                let embed = Embed::new(Model);
                let mut iter = nodes.into_iter();
                ensure!(iter.len() == ROWS);
                while iter.len() > 0 {
                    let n = size.min(iter.len());
                    let batch = iter.by_ref().take(n).collect();
                    consume(embed.batch_transform(batch).await, n, true).await?;
                }
            }
            Store(batch) => {
                ensure!(nodes.len() == ROWS);
                let storage = MemoryStorage::default();
                if batch {
                    consume(storage.batch_store(nodes).await, ROWS, true).await?;
                } else {
                    for node in nodes {
                        black_box(storage.store(node).await?);
                    }
                }
                black_box(storage);
            }
            Overhead => {
                let stats = Pipeline::from_stream(nodes)
                    .with_concurrency(1)
                    .then(Ok)
                    .then_store_with(Sink(None))
                    .run()
                    .await?;
                ensure!(stats.nodes_stored == 1000);
            }
            Index(concurrency) => {
                let stats = Pipeline::from_loader(loader()?)
                    .with_concurrency(concurrency)
                    .then_chunk(ChunkMarkdown::from_max_characters(1024))
                    .then_in_batch(Embed::new(Model).with_batch_size(32))
                    .then_store_with(MemoryStorage::default())
                    .run()
                    .await?;
                ensure!(stats.nodes_stored == 256, "stored {}", stats.nodes_stored);
            }
        }
        Ok(())
    }
}

async fn consume(mut stream: IndexingStream<String>, expected: usize, vectors: bool) -> Result<()> {
    let mut count = 0;
    while let Some(node) = stream.try_next().await? {
        if vectors {
            ensure!(
                node.vectors
                    .as_ref()
                    .and_then(|v| v.get(&EmbeddedField::Combined))
                    .is_some_and(|v| v.len() == DIM)
            );
        }
        black_box(node);
        count += 1;
    }
    ensure!(count == expected, "expected {expected}, got {count}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn all_workloads_complete_including_partial_batches() -> Result<()> {
        for &(name, case) in CASES {
            let fixture = Fixture::new(case)?;
            fixture
                .run(fixture.inputs())
                .await
                .map_err(|e| anyhow::anyhow!("{name}: {e}"))?;
        }
        Ok(())
    }
    #[tokio::test]
    async fn stream_errors_are_propagated() {
        assert!(
            consume(
                IndexingStream::iter([Err(anyhow::anyhow!("failed"))]),
                0,
                false
            )
            .await
            .is_err()
        );
    }
}
