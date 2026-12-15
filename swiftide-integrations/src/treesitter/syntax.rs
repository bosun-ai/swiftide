//! The reusable Tree-sitter parser, queries and outline rules.
use std::{borrow::Cow, collections::HashSet};

use anyhow::{Context as _, Result};
use itertools::Itertools;
use tree_sitter::{Node, Parser, Query, QueryCursor, StreamingIterator as _, Tree};

use super::{
    CodeTree, ReferencesAndDefinitions,
    support::{LanguageSupport, ParsedSource},
};

type CollectSymbols = fn(&str, HashSet<String>, HashSet<String>) -> ReferencesAndDefinitions;
pub(super) type Omit = fn(Node<'_>, &str) -> bool;

#[derive(Debug, Clone, Copy)]
pub(super) struct Queries {
    pub definitions: &'static str,
    pub references: &'static str,
    pub collect: CollectSymbols,
}

impl Queries {
    pub const fn new(definitions: &'static str, references: &'static str) -> Self {
        Self {
            definitions,
            references,
            collect: |_, defs, refs| ReferencesAndDefinitions {
                references: refs
                    .into_iter()
                    .filter(|r| !defs.contains(r))
                    .sorted()
                    .collect(),
                definitions: defs.into_iter().sorted().collect(),
            },
        }
    }
}

#[derive(Debug)]
pub(super) struct TreeSitter {
    pub grammar: fn() -> tree_sitter::Language,
    pub extensions: &'static [&'static str],
    pub queries: Option<Queries>,
    pub omit: Option<Omit>,
}

impl LanguageSupport for TreeSitter {
    fn syntax(&self) -> &TreeSitter {
        self
    }
}

impl TreeSitter {
    pub fn tree(&self, code: &str) -> Result<Tree> {
        let mut parser = Parser::new();
        parser.set_language(&(self.grammar)())?;
        parser.parse(code, None).context("No nodes found")
    }

    pub fn parse<'a>(&self, code: impl Into<Cow<'a, str>>) -> Result<CodeTree<'a>> {
        let code = code.into();
        let ts_tree = self.tree(&code)?;
        Ok(CodeTree::new(SyntaxTree {
            code,
            ts_tree,
            queries: self.queries,
        }))
    }
}

struct SyntaxTree<'a> {
    code: Cow<'a, str>,
    ts_tree: Tree,
    queries: Option<Queries>,
}

impl ParsedSource for SyntaxTree<'_> {
    fn symbols(&self) -> Result<ReferencesAndDefinitions> {
        let queries = self
            .queries
            .context("No symbol queries for this language")?;
        let language = self.ts_tree.language();
        let defs = self.ts_query_for_matches(&Query::new(&language, queries.definitions)?)?;
        let refs = self.ts_query_for_matches(&Query::new(&language, queries.references)?)?;
        Ok((queries.collect)(&self.code, defs, refs))
    }
}

impl SyntaxTree<'_> {
    /// Given a `tree-sitter` query, searches the code and returns a list of matching symbols
    fn ts_query_for_matches(&self, query: &Query) -> Result<HashSet<String>> {
        let mut cursor = QueryCursor::new();

        cursor
            .matches(query, self.ts_tree.root_node(), self.code.as_bytes())
            .map_deref(|m| {
                m.captures
                    .iter()
                    .map(|c| {
                        Ok(c.node
                            .utf8_text(self.code.as_bytes())
                            .context("Failed to parse node")?
                            .to_string())
                    })
                    .collect::<Result<Vec<_>>>()
                    .map(|s| s.join(""))
            })
            .collect::<Result<HashSet<_>>>()
    }
}
