//! Internal language contract. The default implementation uses Tree-sitter for
//! every operation. A language can reuse individual operations independently.
use std::fmt::Debug;

use anyhow::Result;
use swiftide_core::indexing::{Metadata, TextNode};

use super::{CodeSplitter, CodeTree, ReferencesAndDefinitions, syntax::TreeSitter};

pub(super) trait LanguageSupport: Debug + Sync {
    fn syntax(&self) -> &TreeSitter;

    fn parse<'a>(&self, code: &'a str) -> Result<CodeTree<'a>> {
        self.syntax().parse(code)
    }

    fn outline(&self, code: &str) -> Result<String> {
        self.syntax().outline(code)
    }

    fn split(&self, code: &str, splitter: &CodeSplitter) -> Result<Vec<String>> {
        Ok(splitter.split_tree(code, &self.syntax().tree(code)?))
    }

    /// Indexers can retain document context here, before chunks become independent nodes.
    fn chunks(&self, code: &str, splitter: &CodeSplitter) -> Result<Vec<CodeChunk>> {
        let parts = self.split(code, splitter)?;
        Ok(CodeChunk::from_parts(code, parts))
    }

    fn has_symbols(&self, _node: &TextNode) -> bool {
        false
    }
}

pub(super) trait ParsedSource: Send + Sync {
    fn symbols(&self) -> Result<ReferencesAndDefinitions>;

    fn metadata(&self) -> Result<Metadata> {
        let mut metadata = Metadata::default();
        self.symbols()?.write_to(&mut metadata);
        Ok(metadata)
    }
}

/// A byte offset in the original document and optional analysis of this chunk.
pub(super) struct CodeChunk {
    pub text: String,
    pub offset: usize,
    pub metadata: Metadata,
}

impl CodeChunk {
    pub fn from_parts(source: &str, parts: Vec<String>) -> Vec<Self> {
        let mut offset = 0;
        parts
            .into_iter()
            .map(|text| {
                // Range splitting may omit pieces below the minimum size.
                let start = source
                    .get(offset..)
                    .and_then(|rest| {
                        rest.strip_prefix(&text)
                            .map(|_| 0)
                            .or_else(|| rest.find(&text))
                    })
                    .map_or(offset, |gap| offset + gap);
                offset = start + text.len();
                Self {
                    text,
                    offset: start,
                    metadata: Metadata::default(),
                }
            })
            .collect()
    }
}
