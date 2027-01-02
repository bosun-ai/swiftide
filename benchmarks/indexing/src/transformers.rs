use std::hint::black_box;

use anyhow::{Result, ensure};
use async_trait::async_trait;
use futures_util::TryStreamExt;
use swiftide_core::{
    SparseEmbedding, SparseEmbeddings,
    chat_completion::errors::LanguageModelError,
    indexing::{
        BatchableTransformer, ChunkerTransformer, EmbeddedField, SimplePrompt,
        SparseEmbeddingModel, TextNode, Transformer,
    },
    prompt::Prompt,
};
use swiftide_indexing::transformers::{
    MetadataKeywords, MetadataQAText, MetadataSummary, MetadataTitle, SparseEmbed,
};
use swiftide_integrations::treesitter::transformers::{
    ChunkCode, CompressCodeOutline, MetadataQACode, MetadataRefsDefsCode, OutlineCodeTreeSitter,
};

use swiftide_integrations::treesitter::{CodeParser, SupportedLanguages, oracle_forms::Module};

use super::{Model, consume, document};

const MODEL_RESPONSE: &str = "A deterministic answer about the input.";

#[async_trait]
impl SimplePrompt for Model {
    async fn prompt(&self, prompt: Prompt) -> Result<String, LanguageModelError> {
        let rendered = prompt.render().expect("valid prompt template");
        assert!(!black_box(rendered).is_empty());
        Ok(MODEL_RESPONSE.to_owned())
    }
}

#[async_trait]
impl SparseEmbeddingModel for Model {
    async fn sparse_embed(
        &self,
        input: Vec<String>,
    ) -> Result<SparseEmbeddings, LanguageModelError> {
        Ok(input
            .iter()
            .map(|_| SparseEmbedding {
                indices: (0..32).collect(),
                values: vec![0.5; 32],
            })
            .collect())
    }
}

pub(super) fn source(extension: &str) -> String {
    use std::fmt::Write as _;
    let mut code = String::new();
    if extension == "php" {
        code.push_str("<?php\n");
    }
    for i in 0..48 {
        if extension == "php" {
            writeln!(
                code,
                "function item{i}($value) {{ return abs($value) + {i}; }}"
            )
            .unwrap();
        } else {
            writeln!(
                code,
                "pub fn item{i}(value: i32) -> i32 {{ value.abs() + {i} }}"
            )
            .unwrap();
        }
    }
    code
}

#[derive(Clone, Copy, Debug)]
pub enum Stage {
    Identity,
    Fanout,
    Rust,
    Php,
    Outline,
    Compress,
    Symbols,
    Cobol,
    Forms,
    CodeQa,
    TextQa,
    Title,
    Keywords,
    Summary,
    Sparse,
}

impl Stage {
    pub(super) fn inputs(self) -> Vec<TextNode> {
        let data = match self {
            Self::Rust | Self::Outline | Self::Symbols | Self::CodeQa | Self::Compress => {
                source("rs")
            }
            Self::Php => source("php"),
            Self::Cobol => "       IDENTIFICATION DIVISION.\n       PROGRAM-ID. DAILY.\n       PROCEDURE DIVISION.\n           CALL 'POSTING'.\n           STOP RUN.\n".to_owned(),
            Self::Forms => r#"<FormModule Name="Daily"><Block Name="Invoices"><Trigger Name="Next" TriggerText="IF :Invoices.Total &gt; 0 THEN OPEN_FORM('Posting'); END IF;"/></Block></FormModule>"#.to_owned(),
            _ => document(1),
        };
        let mut node = TextNode::new(data);
        node.path = "src/example.rs".into();
        if matches!(self, Self::Compress) {
            node.metadata
                .insert("Outline", "pub fn item(value: i32) -> i32");
        }
        if matches!(self, Self::Fanout) {
            node.metadata.insert("repository", "example");
        }
        vec![node; 32]
    }

    pub(super) async fn run(self, nodes: Vec<TextNode>) -> Result<()> {
        ensure!(nodes.len() == 32);
        match self {
            Self::Identity => {
                for node in nodes {
                    black_box(node.id());
                }
            }
            Self::Fanout => {
                for node in nodes {
                    for child in node.into_chunks((0..8).map(|_| "child".to_owned())) {
                        black_box(child);
                    }
                }
            }
            Self::Rust | Self::Php => {
                let (language, count) = if matches!(self, Self::Rust) {
                    ("rust", 3)
                } else {
                    ("php", 3)
                };
                let chunker = ChunkCode::try_for_language_and_chunk_size(language, 100..1024)?;
                for node in nodes {
                    consume(chunker.transform_node(node).await, count, false).await?;
                }
            }
            Self::Cobol => {
                for node in nodes {
                    let symbols = CodeParser::from_language(SupportedLanguages::Cobol)
                        .parse(&node.chunk)?
                        .references_and_definitions()?;
                    ensure!(symbols.definitions.iter().any(|d| d == "DAILY"));
                    ensure!(symbols.references.iter().any(|r| r == "POSTING"));
                    black_box(symbols);
                }
            }
            Self::Forms => {
                for node in nodes {
                    let module = Module::parse(&node.chunk)?;
                    ensure!(
                        module.definitions.len() == 3
                            && module
                                .references
                                .iter()
                                .any(|r| r.target.eq_ignore_ascii_case("Posting"))
                    );
                    black_box(module);
                }
            }
            Self::Sparse => {
                let mut stream = SparseEmbed::new(Model).batch_transform(nodes).await;
                let mut count = 0;
                while let Some(node) = stream.try_next().await? {
                    let vectors = node.sparse_vectors.unwrap();
                    let v = &vectors[&EmbeddedField::Combined];
                    ensure!(v.indices.len() == 32 && v.values.len() == 32);
                    black_box(vectors);
                    count += 1;
                }
                ensure!(count == 32);
            }
            Self::Outline => {
                annotate(
                    OutlineCodeTreeSitter::try_for_language("rust", None)?,
                    nodes,
                )
                .await?;
            }
            Self::Symbols => {
                annotate(MetadataRefsDefsCode::try_from_language("rust")?, nodes).await?;
            }
            Self::Compress => compress(nodes).await?,
            Self::CodeQa => {
                annotate(MetadataQACode::builder().client(Model).build()?, nodes).await?;
            }
            Self::TextQa => {
                annotate(MetadataQAText::builder().client(Model).build()?, nodes).await?;
            }
            Self::Title => annotate(MetadataTitle::builder().client(Model).build()?, nodes).await?,
            Self::Summary => {
                annotate(MetadataSummary::builder().client(Model).build()?, nodes).await?;
            }
            Self::Keywords => {
                annotate(MetadataKeywords::builder().client(Model).build()?, nodes).await?;
            }
        }
        Ok(())
    }
}

async fn annotate(
    transformer: impl Transformer<Input = String, Output = String>,
    nodes: Vec<TextNode>,
) -> Result<()> {
    for node in nodes {
        let result = transformer.transform_node(node).await?;
        ensure!(!black_box(result).metadata.is_empty());
    }
    Ok(())
}

async fn compress(nodes: Vec<TextNode>) -> Result<()> {
    let transformer = CompressCodeOutline::builder().client(Model).build()?;
    for node in nodes {
        let result = transformer.transform_node(node).await?;
        ensure!(
            black_box(&result)
                .metadata
                .get("Outline")
                .and_then(serde_json::Value::as_str)
                == Some(MODEL_RESPONSE),
            "expected the model response to replace the input outline"
        );
    }
    Ok(())
}
