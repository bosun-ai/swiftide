//! Keep source format and procedure context across physical chunk boundaries.
use super::{Cobol, ReferencesAndDefinitions};
use crate::treesitter::metadata_refs_defs_code::{NAME_DEFINITIONS, NAME_REFERENCES};
use crate::treesitter::support::LanguageSupport;
use std::collections::HashSet;
use swiftide_core::indexing::Metadata;

pub(super) struct Layout {
    free: bool,
    procedure: bool,
}

impl Layout {
    pub fn initial(code: &str) -> Self {
        let free = code
            .lines()
            .take_while(|line| !line.trim_start().starts_with(">>"))
            .any(|line| {
                let start = line.trim_start();
                !start.is_empty()
                    && !start.starts_with('*')
                    && line
                        .as_bytes()
                        .iter()
                        .take(6)
                        .any(|b| !b.is_ascii_whitespace() && !b.is_ascii_digit())
            });
        Self {
            free,
            procedure: false,
        }
    }

    pub(super) fn line<'a>(&mut self, line: &'a str) -> Option<(char, &'a str, bool)> {
        let (indicator, body) = if self.free {
            (' ', line)
        } else {
            let indicator = char::from(line.as_bytes().get(6).copied().unwrap_or(b' '));
            let body = line
                .get(7..line.floor_char_boundary(72))
                .unwrap_or_default();
            (indicator, body)
        };
        let directive = line.trim_start().strip_prefix(">>").or_else(|| {
            (indicator == ' ')
                .then(|| body.trim_start().strip_prefix(">>"))
                .flatten()
        });
        if let Some(directive) = directive {
            let mut words = directive.split_ascii_whitespace();
            if words
                .next()
                .is_some_and(|word| word.eq_ignore_ascii_case("source"))
            {
                for word in words {
                    if word.eq_ignore_ascii_case("fixed") {
                        self.free = false;
                    }
                    if word.eq_ignore_ascii_case("free") {
                        self.free = true;
                    }
                }
            }
            return None;
        }
        if matches!(indicator, '*' | '/' | 'D' | 'd') {
            return None;
        }
        Some((indicator, body, self.free))
    }

    // Resolve symbols while the layout is available. Only the results are embeddable.
    pub fn annotate(&mut self, code: &str, metadata: &mut Metadata) {
        self.annotate_with(code, metadata, |source| {
            Cobol.parse(source)?.references_and_definitions()
        });
    }

    fn annotate_with(
        &mut self,
        code: &str,
        metadata: &mut Metadata,
        extract: impl FnOnce(&str) -> anyhow::Result<ReferencesAndDefinitions>,
    ) {
        let source = self.source(code);
        self.advance(code);
        let symbols = extract(&source).unwrap_or_else(|error| {
            tracing::warn!(%error, "Falling back to lexical COBOL symbols");
            let code = super::parser_source(&source, |_| {});
            super::symbols(&code, HashSet::new(), HashSet::new())
        });
        metadata.insert(NAME_DEFINITIONS, symbols.definitions.join(","));
        metadata.insert(NAME_REFERENCES, symbols.references.join(","));
    }

    pub fn advance(&mut self, code: &str) {
        for line in code.lines() {
            let Some((_, body, _)) = self.line(line) else {
                continue;
            };
            let mut words = body.split_ascii_whitespace();
            if let (Some(first), Some(second)) = (words.next(), words.next())
                && second
                    .trim_end_matches('.')
                    .eq_ignore_ascii_case("division")
            {
                self.procedure = first.eq_ignore_ascii_case("procedure");
            }
        }
    }

    fn source(&self, code: &str) -> String {
        let format = if self.free { "free" } else { "fixed" };
        let division = if self.procedure {
            "       identification division.\n       procedure division.\n"
        } else {
            ""
        };
        format!("       >>source {format}\n{division}{code}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_extraction_preserves_the_chunk_and_advances_its_layout() {
        let code = "       >>source free\nprocedure division.\ncall 'EARLY'.\n";
        let mut layout = Layout::initial(code);
        let mut first = Metadata::default();
        layout.annotate_with(code, &mut first, |_| anyhow::bail!("parser unavailable"));
        assert_eq!(first.get(NAME_REFERENCES).unwrap(), "EARLY");

        let mut second = Metadata::default();
        let code = format!("       display-totals.\n{}call 'LATE'.", " ".repeat(74));
        layout.annotate(&code, &mut second);
        assert_eq!(second.get(NAME_REFERENCES).unwrap(), "LATE");
        assert_eq!(second.get(NAME_DEFINITIONS).unwrap(), "display-totals");
    }
}
