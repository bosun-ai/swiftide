use std::ops::Range;

use anyhow::Result;
use swiftide_core::indexing::{Metadata, TextNode};

use super::{METADATA, Module, chunks, is_text, xml};
use crate::treesitter::{
    CodeSplitter, CodeTree, ReferencesAndDefinitions,
    metadata_refs_defs_code::{NAME_DEFINITIONS, NAME_REFERENCES},
    support::{CodeChunk, LanguageSupport, ParsedSource},
    syntax::TreeSitter,
};

#[derive(Debug)]
pub(in crate::treesitter) struct OracleForms;

impl LanguageSupport for OracleForms {
    fn syntax(&self) -> &TreeSitter {
        &TreeSitter {
            grammar: || tree_sitter_xml::LANGUAGE_XML.into(),
            extensions: &["xml", "pld", "fmt"],
            queries: None,
            omit: Some(xml::is_body),
        }
    }

    fn parse<'a>(&self, code: &'a str) -> Result<CodeTree<'a>> {
        Ok(CodeTree::new(Module::parse(code)?))
    }

    fn outline(&self, code: &str) -> Result<String> {
        if is_text(code) {
            return Ok(Module::text(code).names().definitions.join("\n"));
        }
        self.syntax().outline(code)
    }

    fn split_ranges(&self, code: &str, splitter: &CodeSplitter) -> Result<Vec<Range<usize>>> {
        chunks::split(code, splitter.min_bytes(), splitter.max_bytes())
    }

    fn annotate_chunks(&self, code: &str, chunks: &mut [CodeChunk]) -> Result<()> {
        Module::parse(code)?.distribute(chunks)
    }

    fn has_symbols(&self, node: &TextNode) -> bool {
        node.metadata.get(METADATA).is_some()
    }
}

impl ParsedSource for Module {
    fn symbols(&self) -> Result<ReferencesAndDefinitions> {
        Ok(self.names())
    }

    fn metadata(&self) -> Result<Metadata> {
        let mut metadata = Metadata::default();
        // Empty lists override any whole-document names inherited by the chunk.
        let names = self.names();
        metadata.insert(NAME_DEFINITIONS, names.definitions.join(","));
        metadata.insert(NAME_REFERENCES, names.references.join(","));
        metadata.insert(METADATA, serde_json::to_value(self)?);
        Ok(metadata)
    }
}
