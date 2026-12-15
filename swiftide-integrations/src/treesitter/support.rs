//! Internal language contract. The default implementation uses Tree-sitter for
//! every operation. A language can reuse individual operations independently.
use std::{fmt::Debug, ops::Range};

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

    fn split_ranges(&self, code: &str, splitter: &CodeSplitter) -> Result<Vec<Range<usize>>> {
        Ok(splitter.split_tree(&self.syntax().tree(code)?, code.len()))
    }

    /// Indexers can retain document context here, before chunks become independent nodes.
    fn annotate_chunks(&self, _code: &str, _chunks: &mut [CodeChunk]) -> Result<()> {
        Ok(())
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
