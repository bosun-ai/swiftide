//! Static SQL sources and column candidates. Skip ambiguous column inference for
//! compound queries and unqualified names in joins.
use super::{Kind, Module, Token, keyword, scope::Scope};

mod table;
use table::{Table, qualified};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Clause {
    Statement,
    Sources,
    Assignments,
    InsertColumns,
    Expression,
}

impl Clause {
    fn is_write_target(self, tokens: &[Token<'_>], i: usize) -> bool {
        match self {
            Self::InsertColumns => true,
            Self::Assignments => {
                i > 0
                    && matches!(tokens[i - 1].upper.as_str(), "SET" | ",")
                    && tokens.get(i + 1).is_some_and(|next| next.text == "=")
            }
            _ => false,
        }
    }
}

// Parentheses suspend the enclosing clause. A nested SELECT starts its own query,
// while FROM in EXTRACT or TRIM still belongs to the expression.
fn clauses<'a>(tokens: &'a [Token<'_>], mut clause: Clause) -> impl Iterator<Item = Clause> + 'a {
    let mut outer = Vec::new();
    tokens.iter().enumerate().map(move |(i, t)| {
        clause = match t.upper.as_str() {
            "(" => {
                outer.push(clause);
                if i > 0 && tokens[i - 1].upper == "INSERT" {
                    Clause::InsertColumns
                } else {
                    Clause::Expression
                }
            }
            ")" => outer.pop().unwrap_or(Clause::Statement),
            "SET" => Clause::Assignments,
            "SELECT" | "WHERE" | "GROUP" | "ORDER" | "VALUES" | "UNION" | "HAVING" | "LOOP"
            | "FOR" | "CONNECT" | "START" => Clause::Statement,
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
    let mut merge_source = false;
    for (i, clause) in clauses(tokens, initial).enumerate() {
        let t = &tokens[i];
        if expect_table && t.identifier() && !keyword(&t.upper) {
            module.refer(owner, Kind::Table, t.text, t.span.clone());
            tables.push(Table::new(t.text, tokens.get(i + 1)));
        }
        let prev = i.checked_sub(1).map(|j| tokens[j].upper.as_str());
        expect_table = match t.upper.as_str() {
            "FROM" | "JOIN" | "," => clause == Clause::Sources,
            "UPDATE" => prev != Some("FOR"),
            "INTO" if prev == Some("MERGE") => {
                merge_source = true;
                true
            }
            "USING" => std::mem::take(&mut merge_source),
            "INTO" => prev == Some("INSERT"),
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
    // Nested statements can reuse aliases. Preserve their table references,
    // but do not infer columns across query blocks.
    // UPDATE, INSERT and DELETE can all be actions within a single MERGE.
    // Only another SELECT introduces a separate set of source aliases.
    let mut statements = tokens.iter().filter(|t| {
        matches!(
            t.upper.as_str(),
            "SELECT" | "UPDATE" | "INSERT" | "DELETE" | "MERGE"
        )
    });
    let merge_target = statements
        .next()
        .filter(|t| t.upper == "MERGE")
        .and_then(|_| tables.first());
    if tables.is_empty() || statements.any(|t| t.upper == "SELECT") {
        return;
    }
    let mut fields = false;
    for (i, clause) in clauses(tokens, Clause::Statement).enumerate() {
        let t = &tokens[i];
        match t.upper.as_str() {
            "SELECT" | "WHERE" | "ON" | "SET" | "CONNECT" | "START" => fields = true,
            "FROM" if clause == Clause::Expression => {}
            "," if clause == Clause::Sources => fields = false,
            "INTO" | "FROM" | "JOIN" | "GROUP" | "ORDER" | "LOOP" | "FOR" => fields = false,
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
            let mut matching = tables.iter().filter(|table| table.exposes(prefix));
            let (Some(table), None) = (matching.next(), matching.next()) else {
                continue;
            };
            format!("{}.{column}", table.name)
        } else if let Some(table) = merge_target
            && clause.is_write_target(tokens, i)
        {
            format!("{}.{}", table.name, t.text)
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
