//! SQL table names and the qualifiers exposed in their query block.
use super::{Token, keyword};

pub(in crate::treesitter::oracle_forms::plsql) struct Table<'a> {
    pub(super) name: &'a str,
    alias: Option<&'a str>,
}

impl<'a> Table<'a> {
    pub(super) fn new(name: &'a str, next: Option<&Token<'a>>) -> Self {
        let alias = next
            .filter(|t| {
                t.identifier()
                    && !keyword(&t.upper)
                    && !matches!(
                        t.upper.as_str(),
                        "LEFT"
                            | "RIGHT"
                            | "INNER"
                            | "FULL"
                            | "OUTER"
                            | "CROSS"
                            | "NATURAL"
                            | "CONNECT"
                            | "START"
                            | "MODEL"
                            | "PIVOT"
                            | "UNPIVOT"
                            | "SAMPLE"
                            | "PARTITION"
                            | "SUBPARTITION"
                            | "VERSIONS"
                            | "MATCH_RECOGNIZE"
                            | "MINUS"
                            | "INTERSECT"
                            | "OFFSET"
                            | "FETCH"
                            | "RETURNING"
                    )
            })
            .map(|t| t.text);
        Self { name, alias }
    }

    pub(super) fn exposes(&self, prefix: &str) -> bool {
        if let Some(alias) = self.alias {
            return same_identifier(alias, prefix);
        }
        let Some((schema, table)) = qualified(self.name) else {
            return same_identifier(self.name, prefix);
        };
        match qualified(prefix) {
            Some((owner, name)) => same_identifier(schema, owner) && same_identifier(table, name),
            None => same_identifier(table, prefix),
        }
    }
}

fn same_identifier(left: &str, right: &str) -> bool {
    fn quoted(name: &str) -> Option<&str> {
        name.strip_prefix('"')?.strip_suffix('"')
    }
    match (quoted(left), quoted(right)) {
        (None, None) => left.eq_ignore_ascii_case(right),
        (Some(a), Some(b)) => a == b,
        (Some(a), None) => right.to_ascii_uppercase() == a,
        (None, Some(b)) => left.to_ascii_uppercase() == b,
    }
}

// Dots inside quoted identifiers are part of the name.
pub(super) fn qualified(name: &str) -> Option<(&str, &str)> {
    let mut quoted = false;
    for (i, c) in name.char_indices().rev() {
        match c {
            '"' => quoted = !quoted,
            '.' if !quoted => return Some((&name[..i], &name[i + 1..])),
            _ => {}
        }
    }
    None
}
