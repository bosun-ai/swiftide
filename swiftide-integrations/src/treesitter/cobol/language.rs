use std::ops::Range;

use anyhow::Result;
use swiftide_core::indexing::TextNode;

use super::{DEFS, Layout, REFS, outline, parser_source, split, symbols};
use crate::treesitter::{
    CodeSplitter, CodeTree,
    metadata_refs_defs_code::{NAME_DEFINITIONS, NAME_REFERENCES},
    support::{CodeChunk, LanguageSupport},
    syntax::{Queries, TreeSitter},
};

static QUERIES: Queries = Queries::new(DEFS, REFS).with_collector(symbols);

#[derive(Debug)]
pub(in crate::treesitter) struct Cobol;

impl LanguageSupport for Cobol {
    fn syntax(&self) -> &TreeSitter {
        static SYNTAX: TreeSitter = TreeSitter {
            grammar: || arborium_cobol::language().into(),
            extensions: super::EXTENSIONS,
            queries: Some(&QUERIES),
            omit: None,
        };
        &SYNTAX
    }

    fn parse<'a>(&self, code: &'a str) -> Result<CodeTree<'a>> {
        self.syntax().parse(parser_source(code, |_| {}))
    }

    fn outline(&self, code: &str) -> Result<String> {
        outline(code)
    }

    fn split_ranges(&self, code: &str, splitter: &CodeSplitter) -> Result<Vec<Range<usize>>> {
        Ok(split(code, splitter.min_bytes(), splitter.max_bytes()))
    }

    fn annotate_chunks(&self, code: &str, chunks: &mut [CodeChunk]) -> Result<()> {
        let mut layout = Layout::initial(code);
        // A physical line belongs to the chunk where it starts. Parse it once,
        // even if the size limit cuts a token or a format directive in half.
        let mut next_line = 0;
        for chunk in chunks {
            // Only complete skipped lines can advance the layout. A short
            // UTF-8 prefix can have been omitted by the minimum size filter.
            if let Some(skipped) = code.get(next_line..chunk.offset)
                && let Some(newline) = skipped.rfind('\n')
            {
                layout.advance(&skipped[..=newline]);
                next_line += newline + 1;
            }
            let end = chunk.offset + chunk.text.len();
            if end <= next_line {
                chunk.metadata.insert(NAME_DEFINITIONS, "");
                chunk.metadata.insert(NAME_REFERENCES, "");
                continue;
            }
            let rest = &code[end..];
            let line_end = if code[..end].ends_with('\n') {
                end
            } else {
                rest.find('\n').map_or(code.len(), |i| end + i + 1)
            };
            layout.annotate(&code[next_line..line_end], &mut chunk.metadata);
            next_line = line_end;
        }
        Ok(())
    }

    fn has_symbols(&self, node: &TextNode) -> bool {
        // A second parse of a fragment would lack the original source directives.
        node.parent_id.is_some()
            && node.metadata.get(NAME_DEFINITIONS).is_some()
            && node.metadata.get(NAME_REFERENCES).is_some()
    }
}
