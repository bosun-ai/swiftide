//! The reusable Tree-sitter parser, queries and outline rules.
use std::{borrow::Cow, collections::HashSet, sync::OnceLock};

use anyhow::{Context as _, Result};
use itertools::Itertools;
use tree_sitter::{
    Language, Node, Parser, Query, QueryCursor, QueryError, StreamingIterator as _, Tree,
};

use super::{
    CodeTree, ReferencesAndDefinitions,
    support::{LanguageSupport, ParsedSource},
};

type CollectSymbols = fn(&str, HashSet<String>, HashSet<String>) -> ReferencesAndDefinitions;
pub(super) type Omit = fn(Node<'_>, &str) -> bool;

#[derive(Debug)]
pub(super) struct Queries {
    compiled: OnceLock<Result<[Query; 2], QueryError>>,
    definitions: &'static str,
    references: &'static str,
    pub collect: CollectSymbols,
}

impl Queries {
    // Each grammar owns one static pair. Match state stays in a cursor per search.
    fn compiled(&'static self, language: &Language) -> Result<&'static [Query; 2]> {
        Ok(self
            .compiled
            .get_or_init(|| {
                Ok([
                    Query::new(language, self.definitions)?,
                    Query::new(language, self.references)?,
                ])
            })
            .as_ref()?)
    }

    #[cfg(any(feature = "tree-sitter-cobol", feature = "tree-sitter-delphi"))]
    pub const fn with_collector(mut self, collect: CollectSymbols) -> Self {
        self.collect = collect;
        self
    }

    pub const fn new(definitions: &'static str, references: &'static str) -> Self {
        Self {
            compiled: OnceLock::new(),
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
    pub queries: Option<&'static Queries>,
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
    queries: Option<&'static Queries>,
}

impl ParsedSource for SyntaxTree<'_> {
    fn symbols(&self) -> Result<ReferencesAndDefinitions> {
        let queries = self
            .queries
            .context("No symbol queries for this language")?;
        let language = self.ts_tree.language();
        let [definitions, references] = queries.compiled(&language)?;
        let defs = self.ts_query_for_matches(definitions)?;
        let refs = self.ts_query_for_matches(references)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::treesitter::{CodeParser, SupportedLanguages};

    #[test]
    fn concurrent_symbol_searches_keep_captures_local() {
        std::thread::scope(|scope| {
            for i in 0..8 {
                scope.spawn(move || {
                    let source = format!("fn item{i}() {{ call{i}(); }}");
                    let parser = CodeParser::from_language(SupportedLanguages::Rust);
                    let result = parser
                        .parse(&source)
                        .unwrap()
                        .references_and_definitions()
                        .unwrap();
                    assert_eq!(result.definitions, [format!("item{i}")]);
                    assert_eq!(result.references, [format!("call{i}")]);
                });
            }
        });
    }

    #[test]
    fn repeated_requests_reuse_the_same_queries() {
        let rust = SupportedLanguages::Rust.support().syntax();
        let queries = rust.queries.unwrap();
        let language = (rust.grammar)();
        assert!(std::ptr::eq(
            queries.compiled(&language).unwrap(),
            queries.compiled(&language).unwrap()
        ));
    }
}
