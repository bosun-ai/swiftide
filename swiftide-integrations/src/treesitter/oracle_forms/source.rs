//! Translate offsets from decoded PL/SQL back to the original XML attribute.
use std::{borrow::Cow, ops::Range, sync::LazyLock};

use regex::Regex;

pub(super) struct Source<'a> {
    pub text: Cow<'a, str>,
    start: usize,
    // At each decoded entity's end, how many original bytes have been removed so far?
    shifts: Vec<(usize, usize)>,
}

impl<'a> Source<'a> {
    pub fn plain(text: &'a str) -> Self {
        Self {
            text: Cow::Borrowed(text),
            start: 0,
            shifts: Vec::new(),
        }
    }

    pub fn attribute(raw: &'a str, start: usize) -> Self {
        let mut source = Self {
            start,
            ..Self::plain(raw)
        };
        if !raw.contains('&') {
            return source;
        }
        static ENTITY: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"&(?:amp;#(?:10|13)|#(?:x[0-9a-fA-F]+|[0-9]+)|[a-zA-Z]+);")
                .expect("XML entity")
        });
        let mut decoded = String::with_capacity(raw.len());
        let mut end = 0;
        for entity in ENTITY.find_iter(raw) {
            // Forms2XML sometimes escapes newlines twice. Leave unknown entities intact.
            let value = match entity.as_str() {
                "&amp;#10;" => Cow::Borrowed("\n"),
                "&amp;#13;" => Cow::Borrowed("\r"),
                text => {
                    let Ok(value) = quick_xml::escape::unescape(text) else {
                        continue;
                    };
                    value
                }
            };
            decoded.push_str(&raw[end..entity.start()]);
            decoded.push_str(&value);
            end = entity.end();
            source.shifts.push((decoded.len(), end - decoded.len()));
        }
        decoded.push_str(&raw[end..]);
        source.text = Cow::Owned(decoded);
        source
    }

    fn offset(&self, byte: usize) -> usize {
        let count = self.shifts.partition_point(|(end, _)| *end <= byte);
        self.start
            + byte
            + if count == 0 {
                0
            } else {
                self.shifts[count - 1].1
            }
    }

    pub fn span(&self, range: Range<usize>) -> Range<usize> {
        self.offset(range.start)..self.offset(range.end)
    }

    pub fn range(&self) -> Range<usize> {
        self.span(0..self.text.len())
    }
}
