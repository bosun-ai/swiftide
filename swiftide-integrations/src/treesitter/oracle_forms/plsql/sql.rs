//! Static SQL sources and column candidates. Skip ambiguous column inference for
//! compound queries and unqualified names in joins.
use super::{Kind, Module, Token, keyword, scope::Scope};

pub(super) struct Table<'a> {
    name: &'a str,
    qualifier: &'a str,
}

// Dots inside quoted identifiers are part of the name.
fn qualified(name: &str) -> Option<(&str, &str)> {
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Clause {
    Statement,
    Sources,
    Expression,
}

// Parentheses suspend the enclosing clause. A nested SELECT starts its own query,
// while FROM in EXTRACT or TRIM still belongs to the expression.
fn clauses<'a>(tokens: &'a [Token<'_>], mut clause: Clause) -> impl Iterator<Item = Clause> + 'a {
    let mut outer = Vec::new();
    tokens.iter().map(move |t| {
        clause = match t.upper.as_str() {
            "(" => {
                outer.push(clause);
                Clause::Expression
            }
            ")" => outer.pop().unwrap_or(Clause::Statement),
            "SELECT" | "WHERE" | "GROUP" | "ORDER" | "SET" | "VALUES" | "UNION" | "HAVING"
            | "LOOP" | "FOR" => Clause::Statement,
            "FROM" if clause != Clause::Expression => Clause::Sources,
            "JOIN" => Clause::Sources,
            _ => clause,
        };
        clause
    })
}

pub(super) fn sources<'a>(
    module: &mut Module,
    owner: usize,
    tokens: &[Token<'a>],
    source_list: bool,
) -> Vec<Table<'a>> {
    let mut tables = Vec::new();
    let initial = if source_list {
        Clause::Sources
    } else {
        Clause::Statement
    };
    let mut expect_table = source_list;
    for (i, clause) in clauses(tokens, initial).enumerate() {
        let t = &tokens[i];
        if expect_table && t.identifier() && !keyword(&t.upper) {
            module.refer(owner, Kind::Table, t.text, t.span.clone());
            let alias = tokens.get(i + 1).filter(|a| {
                a.identifier()
                    && !keyword(&a.upper)
                    && !matches!(
                        a.upper.as_str(),
                        "LEFT" | "RIGHT" | "INNER" | "FULL" | "OUTER" | "CROSS" | "NATURAL"
                    )
            });
            let qualifier = alias.map_or_else(
                || qualified(t.text).map_or(t.text, |(_, name)| name),
                |a| a.text,
            );
            tables.push(Table {
                name: t.text,
                qualifier,
            });
        }
        let prev = i.checked_sub(1).map(|j| tokens[j].upper.as_str());
        expect_table = match t.upper.as_str() {
            "FROM" | "JOIN" | "," => clause == Clause::Sources,
            "UPDATE" => prev != Some("FOR"),
            "INTO" => matches!(prev, Some("INSERT" | "MERGE")),
            _ => false,
        };
    }
    tables
}

fn column_position(tokens: &[Token<'_>], i: usize) -> bool {
    let name = tokens[i].upper.as_str();
    if matches!(name, "DATE" | "TIMESTAMP" | "INTERVAL")
        && tokens.get(i + 1).is_some_and(|t| t.text.starts_with('\''))
    {
        return false;
    }
    let Some((previous, before)) = tokens[..i].split_last() else {
        return false;
    };
    match previous.upper.as_str() {
        // Both grouping and function arguments can contain columns, but the
        // first token in EXTRACT is a unit and TRIM may start with a modifier.
        "(" => match before.last().map(|t| t.upper.as_str()) {
            Some("EXTRACT") => false,
            Some("TRIM") => !matches!(name, "BOTH" | "LEADING" | "TRAILING"),
            _ => true,
        },
        "SELECT" | "DISTINCT" | "," | "FROM" | "WHERE" | "AND" | "OR" | "SET" | "|" | "+" | "-"
        | "*" | "/" | "=" | "<" | ">" => true,
        _ => false,
    }
}

pub(super) fn extract(module: &mut Module, owner: usize, tokens: &[Token<'_>], scope: &Scope<'_>) {
    let tables = sources(module, owner, tokens, false);
    if tables.is_empty()
        || tokens
            .iter()
            .filter(|t| t.upper == "SELECT")
            .nth(1)
            .is_some()
    {
        return;
    }
    let mut fields = false;
    for (i, clause) in clauses(tokens, Clause::Statement).enumerate() {
        let t = &tokens[i];
        match t.upper.as_str() {
            "SELECT" | "WHERE" | "ON" | "SET" => fields = true,
            "FROM" if clause == Clause::Expression => {}
            "INTO" | "FROM" | "GROUP" | "ORDER" | "LOOP" | "FOR" => fields = false,
            _ => {}
        }
        if !fields
            || !t.identifier()
            || keyword(&t.upper)
            || tokens.get(i + 1).is_some_and(|v| v.text == "(")
        {
            continue;
        }
        let target = if let Some((prefix, column)) = qualified(t.text) {
            let Some(table) = tables.iter().find(|table| {
                if prefix.starts_with('"') {
                    table.qualifier == prefix
                } else {
                    table.qualifier.eq_ignore_ascii_case(prefix)
                }
            }) else {
                continue;
            };
            format!("{}.{column}", table.name)
        } else if let [table] = tables.as_slice() {
            if scope.variable(&t.upper) || !column_position(tokens, i) {
                continue;
            }
            format!("{}.{}", table.name, t.text)
        } else {
            continue;
        };
        module.refer(owner, Kind::Column, &target, t.span.clone());
    }
}
