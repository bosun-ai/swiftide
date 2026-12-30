use std::{
    hint::black_box,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use anyhow::{Result, ensure};
use async_trait::async_trait;
use swiftide_core::indexing::{EmbedMode, IndexingStream, NodeCache, TextNode};
use swiftide_indexing::{
    Pipeline,
    persist::MemoryStorage,
    transformers::{ChunkMarkdown, ChunkText, Embed, MetadataQAText},
};
use swiftide_integrations::treesitter::transformers::{ChunkCode, MetadataQACode};
use uuid::Uuid;

use super::{Model, Sink, document, transformers::source};

#[derive(Debug, Clone, Default)]
pub struct Cache {
    hit: bool,
    pub writes: Arc<AtomicUsize>,
}

#[async_trait]
impl NodeCache for Cache {
    type Input = String;
    async fn get(&self, node: &TextNode) -> bool {
        black_box(node.id());
        self.hit
    }
    async fn set(&self, node: &TextNode) {
        self.set_by_id(node.id()).await;
    }
    async fn set_by_id(&self, id: Uuid) {
        black_box(id);
        self.writes.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Flow {
    Hits,
    Misses,
    Split,
    Expand,
    Recover,
    Graph,
    Docs,
    Repository,
}

fn expand(node: TextNode) -> IndexingStream<String> {
    IndexingStream::iter(
        node.into_chunks(["left".to_owned(), "right".to_owned()])
            .map(Ok),
    )
}

fn extension(node: &TextNode, ext: &str) -> bool {
    node.path.extension().is_some_and(|e| e == ext)
}

impl Flow {
    pub(super) fn inputs(self) -> Vec<TextNode> {
        let formats: &[&str] = match self {
            Self::Docs => &["php", "html", "md", "txt"],
            Self::Repository => &["rs", "md"],
            _ => &["md", "txt"],
        };
        let count = if matches!(self, Self::Docs | Self::Repository) {
            16
        } else {
            256
        };
        (0..count)
            .map(|i| {
                let ext = formats[i % formats.len()];
                let mut node = TextNode::new(match ext {
                    "php" | "rs" => source(ext),
                    "html" => "<p>Example paragraph</p>".repeat(32),
                    _ => document(1),
                });
                node.path = format!("docs/item{i}.{ext}").into();
                node
            })
            .collect()
    }

    pub(super) async fn run(self, nodes: Vec<TextNode>) -> Result<()> {
        let pipeline = Pipeline::from_stream(nodes).with_concurrency(1);
        let cache = Cache {
            hit: matches!(self, Self::Hits),
            ..Default::default()
        };
        let (stats, expected, writes) = match self {
            Self::Hits | Self::Misses => {
                let expected = if cache.hit { 0 } else { 256 };
                (
                    pipeline
                        .filter_cached(cache.clone())
                        .then_store_with(Sink(None))
                        .run()
                        .await?,
                    expected,
                    expected,
                )
            }
            Self::Split => {
                let (md, plain) =
                    pipeline.split_by(|n| n.as_ref().is_ok_and(|n| extension(n, "md")));
                (
                    md.merge(plain).then_store_with(Sink(None)).run().await?,
                    256,
                    0,
                )
            }
            Self::Recover => (
                pipeline
                    .filter_cached(cache.clone())
                    .then(|node: TextNode| {
                        ensure!(extension(&node, "md"), "unsupported input");
                        Ok(node)
                    })
                    .filter_errors()
                    .then_store_with(Sink(Some(24)))
                    .run()
                    .await?,
                128,
                128,
            ),
            Self::Expand => (
                pipeline
                    .then_expand(expand)
                    .filter(|n| n.as_ref().is_ok_and(|n| n.chunk == "left"))
                    .then_store_with(Sink(None))
                    .run()
                    .await?,
                256,
                0,
            ),
            Self::Graph => (
                pipeline
                    .then_chunk(expand)
                    .then_chunk(expand)
                    .then_chunk(|node: TextNode| {
                        if node.chunk == "left" {
                            vec![node].into()
                        } else {
                            Vec::<TextNode>::new().into()
                        }
                    })
                    .then_store_with(Sink(None))
                    .run()
                    .await?,
                512,
                0,
            ),
            Self::Docs => (
                docs(pipeline.filter_cached(cache.clone()))?.run().await?,
                148,
                16,
            ),
            Self::Repository => (
                repository(pipeline.filter_cached(cache.clone()))?
                    .run()
                    .await?,
                88,
                16,
            ),
        };
        ensure!(
            stats.nodes_stored == expected,
            "stored {}, expected {expected}",
            stats.nodes_stored
        );
        ensure!(cache.writes.load(Ordering::Relaxed) as u64 == writes);
        Ok(())
    }
}

fn docs(pipeline: Pipeline<String>) -> Result<Pipeline<String>> {
    let (php, rest) = pipeline
        .with_embed_mode(EmbedMode::SingleWithMetadata)
        .split_by(|n| n.as_ref().is_ok_and(|n| extension(n, "php")));
    let (html, rest) = rest.split_by(|n| n.as_ref().is_ok_and(|n| extension(n, "html")));
    let (md, text) = rest.split_by(|n| n.as_ref().is_ok_and(|n| extension(n, "md")));
    let html = html
        .then(|mut node: TextNode| {
            node.parent_id = Some(node.id());
            node.chunk = node.chunk.replace("<p>", "").replace("</p>", "\n\n");
            Ok(node)
        })
        .then_chunk(ChunkMarkdown::from_chunk_range(0..1024));
    Ok(php
        .then_chunk(ChunkCode::try_for_language_and_chunk_size(
            "php",
            100..1024,
        )?)
        .merge(html)
        .merge(md.then_chunk(ChunkMarkdown::from_chunk_range(100..1024)))
        .merge(text.then_chunk(ChunkText::from_chunk_range(100..1024)))
        .then_in_batch(Embed::new(Model).with_batch_size(16))
        .then_store_with(MemoryStorage::default()))
}

fn repository(pipeline: Pipeline<String>) -> Result<Pipeline<String>> {
    let (md, code) = pipeline
        .with_default_llm_client(Model)
        .split_by(|n| n.as_ref().is_ok_and(|n| extension(n, "md")));
    let code = code
        .then_chunk(ChunkCode::try_for_language_and_chunk_size(
            "rust",
            100..1024,
        )?)
        .then(MetadataQACode::default());
    let md = md
        .then_chunk(ChunkMarkdown::from_chunk_range(100..512))
        .then(MetadataQAText::default());
    Ok(code
        .merge(md)
        .then_in_batch(Embed::new(Model).with_batch_size(16))
        .then(|mut node: TextNode| {
            node.metadata
                .insert("path", node.path.display().to_string());
            node.metadata.insert("repository", "example");
            Ok(node)
        })
        .log_errors()
        .filter_errors()
        .then_store_with(MemoryStorage::default()))
}
