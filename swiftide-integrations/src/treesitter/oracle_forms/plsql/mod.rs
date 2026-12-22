//! Static PL/SQL dependencies. Keep literals separate from code so dynamic statements
//! and computed Forms targets are never treated as literal names.
mod scope;
mod sql;

use super::{Module, ReferenceKind as Kind, source::Source};
use regex::Regex;
use std::{ops::Range, sync::LazyLock};

struct Token<'a> {
    text: &'a str,
    upper: String,
    span: Range<usize>,
}

impl Token<'_> {
    fn identifier(&self) -> bool {
        self.text.starts_with('"')
            || self
                .text
                .starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
    }
}

fn tokens<'a>(source: &'a Source<'_>) -> Vec<Token<'a>> {
    static LEX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r#"(?is)--[^\r\n]*|/\*.*?(?:\*/|\z)|'(?:''|[^'])*(?:'|\z)"#,
            r#"|:?(?:[a-z_][\w$#]*|"(?:""|[^"])*")(?:\.(?:[a-z_][\w$#]*|"(?:""|[^"])*"))*"#,
            r"|:=|\d+|\S",
        ))
        .expect("PL/SQL tokens")
    });
    LEX.find_iter(&source.text)
        .filter_map(|m| {
            let text = m.as_str();
            if text.starts_with("--") || text.starts_with("/*") {
                return None;
            }
            Some(Token {
                text,
                upper: text.to_ascii_uppercase(),
                span: source.span(m.range()),
            })
        })
        .collect()
}

pub(super) fn sources(module: &mut Module, owner: usize, source: &Source<'_>) {
    sql::sources(module, owner, &tokens(source), true);
}

pub(super) fn body(module: &mut Module, owner: usize, source: &Source<'_>, join: bool) {
    let code = tokens(source);
    if join {
        for token in &code {
            if token.identifier() && token.text.contains('.') {
                module.refer(owner, Kind::Read, token.text, token.span.clone());
            }
        }
    } else {
        scope::extract(module, Some(owner), &code);
    }
}

pub(super) fn library(source: &str) -> Module {
    let mut module = Module::default();
    let source = Source::plain(source);
    let code = tokens(&source);
    scope::extract(&mut module, None, &code);
    module
}

fn dependencies(module: &mut Module, owner: usize, code: &[Token<'_>], scope: &scope::Scope<'_>) {
    for statement in code.split(|t| t.text == ";").filter(|s| !s.is_empty()) {
        sql::extract(module, owner, statement, scope);
        let mut into = false;
        for (i, word) in statement.iter().enumerate() {
            let prev = i.checked_sub(1).map_or("", |j| statement[j].upper.as_str());
            let next = statement.get(i + 1).map_or(";", |t| t.text);
            let key = word.upper.as_str();
            match key {
                "INTO" => into = !matches!(prev, "INSERT" | "MERGE"),
                "FROM" | "VALUES" | "USING" => into = false,
                _ => {}
            }
            if let Some(field) = word
                .text
                .strip_prefix(':')
                .filter(|field| field.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_'))
            {
                let kind = if next == ":=" || into {
                    Kind::Write
                } else {
                    Kind::Read
                };
                module.refer(owner, kind, field, word.span.clone());
                continue;
            }
            if !word.identifier() {
                continue;
            }
            if let Some((seq, part)) = word.text.rsplit_once('.')
                && (part.eq_ignore_ascii_case("nextval") || part.eq_ignore_ascii_case("currval"))
            {
                module.refer(owner, Kind::Sequence, seq, word.span.clone());
                continue;
            }
            let bare =
                next == ";" && (i == 0 || matches!(prev, "BEGIN" | "THEN" | "ELSE" | "LOOP"));
            if !(bare || next == "(")
                || keyword(key)
                || scope.cursor(key)
                || matches!(
                    prev,
                    "PROCEDURE" | "FUNCTION" | "CURSOR" | "TABLE" | "INTO" | "FROM" | "JOIN"
                )
            {
                continue;
            }
            let local = scope.routine(key);
            module.record(owner, Kind::Call, word.text, word.span.clone(), local);
            if local.is_some() {
                continue;
            }
            if let Some(kind) = builtin_target(key)
                && next == "("
                && let [literal, delimiter, ..] = &statement[i + 2..]
                && matches!(delimiter.text, "," | ")")
                && let Some(name) = literal
                    .text
                    .strip_prefix('\'')
                    .and_then(|v| v.strip_suffix('\''))
            {
                module.refer(
                    owner,
                    kind,
                    name.trim_start_matches(':'),
                    literal.span.clone(),
                );
            }
        }
    }
}

fn builtin_target(call: &str) -> Option<Kind> {
    Some(match call {
        "OPEN_FORM" | "CALL_FORM" | "GO_FORM" | "NEW_FORM" | "FIND_FORM" => Kind::Form,
        "GO_BLOCK" | "FIND_BLOCK" | "GET_BLOCK_PROPERTY" | "SET_BLOCK_PROPERTY" => Kind::Block,
        "GO_ITEM" | "FIND_ITEM" | "GET_ITEM_PROPERTY" | "SET_ITEM_PROPERTY" => Kind::Item,
        "NAME_IN" => Kind::Read,
        "SHOW_ALERT" | "FIND_ALERT" | "SET_ALERT_PROPERTY" => Kind::Alert,
        "DO_KEY" | "EXECUTE_TRIGGER" => Kind::Key,
        "GET_RELATION_PROPERTY" | "SET_RELATION_PROPERTY" | "FIND_RELATION" => Kind::Relation,
        "FIND_WINDOW"
        | "GET_WINDOW_PROPERTY"
        | "SET_WINDOW_PROPERTY"
        | "SHOW_WINDOW"
        | "HIDE_WINDOW" => Kind::Window,
        "SHOW_VIEW" | "HIDE_VIEW" | "SET_CANVAS_PROPERTY" => Kind::Canvas,
        "SHOW_LOV" | "FIND_LOV" => Kind::Lov,
        "FIND_GROUP" => Kind::RecordGroup,
        _ => return None,
    })
}

fn keyword(word: &str) -> bool {
    matches!(
        word,
        "IF" | "ELSIF"
            | "WHILE"
            | "IN"
            | "VALUES"
            | "WHEN"
            | "EXISTS"
            | "FROM"
            | "ON"
            | "AS"
            | "INTO"
            | "SELECT"
            | "WHERE"
            | "RETURN"
            | "AND"
            | "OR"
            | "NOT"
            | "NUMBER"
            | "VARCHAR2"
            | "VARCHAR"
            | "CHAR"
            | "DECIMAL"
            | "USING"
            | "UNION"
            | "CASE"
            | "THEN"
            | "ELSE"
            | "NULL"
            | "END"
            | "LOOP"
            | "BEGIN"
            | "EXIT"
            | "RAISE"
            | "COMMIT"
            | "ROLLBACK"
            | "DECLARE"
            | "EXCEPTION"
            | "TRUE"
            | "FALSE"
            | "IS"
            | "ORDER"
            | "BY"
            | "DISTINCT"
            | "ALL"
            | "HAVING"
            | "JOIN"
            | "WITH"
            | "OVER"
            | "SET"
            | "FOR"
            | "LIKE"
            | "GROUP"
            | "DEFAULT"
    )
}
