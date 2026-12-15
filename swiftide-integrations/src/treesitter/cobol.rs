//! COBOL programs and copybooks. Adapt free source to the grammar’s fixed columns while
//! retaining the original line numbers for outlines.

use std::{collections::HashSet, fmt::Write as _, ops::Range, sync::LazyLock};

use anyhow::Result;
use regex::Regex;

use super::ReferencesAndDefinitions;
mod language;
mod layout;
pub(super) use language::Cobol;
use layout::Layout;

const EXTENSIONS: &[&str] = &["cob", "cbl", "cpy"];

const DEFS: &str = r"
    (program_name) @name
    (paragraph_header name: (WORD) @name)
    (section_header name: (WORD) @name)
    (data_description (entry_name) @name)
";

const REFS: &str = r"
    (perform_procedure (label (qualified_word (WORD) @name)))
";

/// COPY is a preprocessor directive. It can appear where a grammar expects expanded
/// declarations, so look for it and literal calls independently of syntax error recovery.
/// A CALL may name an external program even when a local section has the same name.
fn symbols(
    source: &str,
    mut definitions: HashSet<String>,
    performs: HashSet<String>,
) -> ReferencesAndDefinitions {
    static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)'(?:''|[^'\n])*'|"(?:""|[^"\n])*"|[+-]?[0-9]*\.[0-9]+|[a-z0-9_-]+|\S"#)
            .expect("valid COBOL token pattern")
    });
    let mut references = HashSet::new();
    let mut tokens = TOKENS.find_iter(source).map(|m| m.as_str()).peekable();
    let mut sentence_start = true;
    while let Some(word) = tokens.next() {
        let Some(&next) = tokens.peek() else { break };
        let quoted = next.starts_with(['\'', '"']);
        let name = next.trim_matches(['\'', '"']);
        let identifier = next.starts_with(|c: char| c.is_ascii_alphanumeric());
        if (word.eq_ignore_ascii_case("copy") && (quoted || identifier))
            || (word.eq_ignore_ascii_case("call") && quoted)
        {
            references.insert(name.to_owned());
        } else if word.eq_ignore_ascii_case("program-id") && next == "." {
            tokens.next();
            if let Some(program) = tokens.next() {
                definitions.insert(program.trim_matches(['\'', '"']).to_owned());
            }
        } else if sentence_start
            && next.eq_ignore_ascii_case("section")
            && !matches!(
                word.to_ascii_uppercase().as_str(),
                "EXIT"
                    | "FILE"
                    | "INPUT-OUTPUT"
                    | "CONFIGURATION"
                    | "WORKING-STORAGE"
                    | "LOCAL-STORAGE"
                    | "LINKAGE"
                    | "REPORT"
                    | "SCREEN"
                    | "COMMUNICATION"
            )
        {
            definitions.insert(word.to_owned());
        } else if sentence_start
            && identifier
            && (word.eq_ignore_ascii_case("fd")
                || word.eq_ignore_ascii_case("sd")
                || matches!(word.parse::<u8>(), Ok(1..=49 | 66 | 77 | 78 | 88)))
            && !matches!(
                name.to_ascii_uppercase().as_str(),
                "PIC" | "PICTURE" | "REDEFINES" | "VALUE" | "USAGE"
            )
        {
            definitions.insert(name.to_owned());
        }
        sentence_start = word == ".";
    }

    let mut definitions: Vec<_> = definitions
        .into_iter()
        .filter(|s| !s.eq_ignore_ascii_case("FILLER"))
        .collect();
    definitions.sort_unstable();
    let local: HashSet<_> = definitions
        .iter()
        .map(|name| name.to_ascii_uppercase())
        .collect();
    references.extend(
        performs
            .into_iter()
            .filter(|name| !local.contains(&name.to_ascii_uppercase())),
    );
    let mut references: Vec<_> = references.into_iter().collect();
    references.sort_unstable();
    ReferencesAndDefinitions {
        references,
        definitions,
    }
}

/// Convert the code area of each line to the grammar's fixed layout. A file without a format
/// directive can use either layout, including an unindented copybook.
fn parser_source(code: &str, mut record_row: impl FnMut(usize)) -> String {
    let mut layout = Layout::initial(code);
    let mut source = String::with_capacity(code.len());
    for (row, line) in code.lines().enumerate() {
        record_row(row);
        let Some((indicator, body, free)) = layout.line(line) else {
            source.push('\n');
            continue;
        };
        let mut body = body.trim();
        loop {
            let (part, rest) = code_area(body, free);
            writeln!(source, "      {indicator}{part}").expect("writing to a string");
            if rest.is_empty() {
                break;
            }
            record_row(row);
            body = rest;
        }
    }
    source
}

/// A fixed line has 65 bytes after the indicator. Wrap free source between words, never inside
/// a quoted literal. A single token longer than the area is left intact for parser recovery.
fn code_area(line: &str, free: bool) -> (&str, &str) {
    let mut quote = None;
    let mut space = 0;
    for (i, b) in line.bytes().enumerate() {
        if free && i >= 65 && space > 0 {
            return (&line[..space], line[space..].trim_start());
        }
        if let Some(q) = quote {
            if q == b {
                quote = None;
            }
        } else if b == b'\'' || b == b'"' {
            quote = Some(b);
        } else if b == b'*' && line.as_bytes().get(i + 1) == Some(&b'>') {
            return (&line[..i], "");
        } else if b.is_ascii_whitespace() {
            space = i;
        }
    }
    (line, "")
}

/// Keep the data declarations and procedure labels, omitting executable statements.
fn outline(code: &str) -> Result<String> {
    use super::support::LanguageSupport;
    let mut rows = Vec::new();
    let source = parser_source(code, |row| rows.push(row));
    let tree = Cobol.syntax().tree(&source)?;
    let mut omitted = vec![false; rows.len()];
    let mut cursor = tree.walk();
    'visit: loop {
        let node = cursor.node();
        if node
            .parent()
            .is_some_and(|p| p.kind() == "procedure_division")
            && !matches!(
                node.kind(),
                "PROCEDURE" | "DIVISION" | "section_header" | "paragraph_header" | "."
            )
        {
            for &row in rows
                .iter()
                .take(node.end_position().row + 1)
                .skip(node.start_position().row)
            {
                omitted[row] = true;
            }
        } else if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                break 'visit;
            }
        }
    }
    Ok(code
        .split_inclusive('\n')
        .enumerate()
        .filter_map(|(i, line)| (!omitted[i]).then_some(line))
        .collect())
}

/// Split on physical line boundaries, retaining the original sequence area and line endings.
fn split(code: &str, min: usize, max: usize) -> Vec<Range<usize>> {
    let mut chunks = Vec::new();
    let mut start = 0;
    let mut end = 0;
    for line in code.split_inclusive('\n') {
        if end - start + line.len() > max && end > start {
            if end - start > min {
                chunks.push(start..end);
            }
            start = end;
        }
        end += line.len();
        while end - start > max {
            let boundary = code
                .floor_char_boundary(start + max)
                .max(code.ceil_char_boundary(start + 1));
            if boundary - start > min {
                chunks.push(start..boundary);
            }
            start = boundary;
        }
    }
    if end - start > min {
        chunks.push(start..end);
    }
    chunks
}
