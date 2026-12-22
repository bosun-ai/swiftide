//! Delphi identifiers ignore case. Keep one stable spelling for each symbol.
use crate::treesitter::{
    ReferencesAndDefinitions,
    syntax::{Queries, TreeSitter},
};
use itertools::Itertools;
use std::collections::HashSet;

pub(in crate::treesitter) const SUPPORT: TreeSitter = TreeSitter {
    grammar: || tree_sitter_delphi::LANGUAGE.into(),
    extensions: &["pas", "dpr", "dpk", "lpr"],
    queries: Some(Queries {
        definitions: DEFS,
        references: REFS,
        collect: symbols,
    }),
    omit: Some(|node, _| {
        matches!(
            node.kind(),
            "block_statement" | "asm_statement" | "block" | "asm_block"
        )
    }),
};

fn symbols(_: &str, defs: HashSet<String>, refs: HashSet<String>) -> ReferencesAndDefinitions {
    let mut seen = HashSet::new();
    let mut unique = |names: HashSet<String>| {
        names
            .into_iter()
            .sorted()
            .filter(|name| seen.insert(name.to_ascii_uppercase()))
            .collect()
    };
    ReferencesAndDefinitions {
        definitions: unique(defs),
        references: unique(refs),
    }
}

const DEFS: &str = r"
        (file_header name: (_) @name)
        (type_declaration name: (_) @name)
        (function_declaration name: (function_name name: (_) @name))
    ";

const REFS: &str = r"
        (unit_reference name: (_) @name)
        (base_list (_) @name)
        (call_expression (identifier) @name)
        (call_expression function: (member_access_expression name: (identifier) @name))
        (call_statement (member_access_expression name: (identifier) @name))
    ";
