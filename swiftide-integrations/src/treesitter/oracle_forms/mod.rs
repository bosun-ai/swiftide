//! Oracle Forms XML, PLD source libraries and FRM50 text objects.
//!
//! Use [`Module::parse`] on a complete export. All locations are UTF-8 byte ranges in the
//! original file, including for encoded XML attributes. A definition's starting offset identifies
//! it within the file even when several objects share a name. References are static candidates.
//! Call [`links()`] with paths and parsed modules to find cross-file navigation and calls.
//! SQL and PL/SQL extraction is lexical. Computed targets, dynamic SQL, overload selection
//! and runtime dispatch are outside its scope. Binary modules require a text export.
//!
//! [`super::chunk_code::ChunkCode`] parses before splitting and attaches the portion of the
//! module starting in each chunk under [`METADATA`]. A raw string fragment has no parent scope.

mod chunks;
mod fmt;
mod language;
mod links;
mod plsql;
mod source;
mod xml;

use std::{collections::BTreeMap, ops::Range};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::{ReferencesAndDefinitions, support::LanguageSupport};
pub use chunks::METADATA;
pub(super) use language::OracleForms;
pub use links::{Link, links};

/// Named objects and the dependencies found at individual source locations.
#[derive(Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Module {
    pub definitions: Vec<Definition>,
    pub references: Vec<Reference>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Definition {
    pub kind: String,
    pub name: String,
    pub span: Range<usize>,
    /// Start of the enclosing definition's name, if any.
    pub parent: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Reference {
    pub owner: String,
    /// Start of the owner's definition, possibly in an earlier chunk.
    pub owner_start: usize,
    pub kind: ReferenceKind,
    pub target: String,
    /// Byte offset of a nested routine that takes precedence over attached libraries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_definition: Option<usize>,
    pub span: Range<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ReferenceKind {
    Call,
    Read,
    Write,
    Table,
    Column,
    Sequence,
    Form,
    Block,
    Item,
    Alert,
    Key,
    Library,
    Menu,
    MenuModule,
    ObjectLibrary,
    Relation,
    Summary,
    Window,
    Canvas,
    Lov,
    RecordGroup,
}

impl Module {
    /// Extract symbols and dependencies without loading DTDs or running the application.
    ///
    /// # Errors
    /// Returns an error if the XML grammar cannot load or produce a tree.
    pub fn parse(source: &str) -> Result<Self> {
        if is_text(source) {
            return Ok(Self::text(source));
        }
        let tree = OracleForms.syntax().tree(source)?;
        Ok(xml::extract(tree.root_node(), source))
    }

    fn text(source: &str) -> Self {
        if source
            .trim_start_matches('\u{feff}')
            .trim_start()
            .starts_with("DESCRIBE")
        {
            fmt::objects(source)
        } else {
            plsql::library(source)
        }
    }

    fn names(&self) -> ReferencesAndDefinitions {
        ReferencesAndDefinitions {
            definitions: unique(self.definitions.iter().map(|d| d.name.as_str())),
            references: unique(self.references.iter().map(|r| r.target.as_str())),
        }
    }

    fn define(
        &mut self,
        kind: &str,
        name: String,
        span: Range<usize>,
        parent: Option<usize>,
    ) -> usize {
        let index = self.definitions.len();
        self.definitions.push(Definition {
            kind: kind.to_owned(),
            name,
            span,
            parent: parent.map(|i| self.definitions[i].span.start),
        });
        index
    }

    fn refer(&mut self, owner: usize, kind: ReferenceKind, target: &str, span: Range<usize>) {
        self.record(owner, kind, target, span, None);
    }

    fn record(
        &mut self,
        owner: usize,
        kind: ReferenceKind,
        target: &str,
        span: Range<usize>,
        local_definition: Option<usize>,
    ) {
        if target.is_empty() {
            return;
        }
        let owner = &self.definitions[owner];
        self.references.push(Reference {
            owner: owner.name.clone(),
            owner_start: owner.span.start,
            kind,
            target: target.to_owned(),
            local_definition,
            span,
        });
    }
}

fn unique<'a>(names: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut keys = BTreeMap::new();
    for name in names {
        keys.entry(name.to_ascii_uppercase()).or_insert(name);
    }
    let mut names: Vec<_> = keys.into_values().map(str::to_owned).collect();
    names.sort_unstable();
    names
}

fn is_text(source: &str) -> bool {
    !source
        .trim_start_matches('\u{feff}')
        .trim_start()
        .starts_with('<')
}
