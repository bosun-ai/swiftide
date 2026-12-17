use super::support::CodeChunk;
use anyhow::{Context as _, Result};
use std::ops::Range;
use swiftide_core::indexing::Metadata;
use tree_sitter::{Node, Tree};

use derive_builder::Builder;

use super::supported_languages::SupportedLanguages;

// TODO: Instead of counting bytes, count tokens with titktoken
const DEFAULT_MAX_BYTES: usize = 1500;

#[derive(Debug, Builder, Clone)]
/// Splits code files into meaningful chunks
///
/// Supports splitting code files into chunks based on a maximum size or a range of bytes.
#[builder(setter(into), build_fn(error = "anyhow::Error"))]
pub struct CodeSplitter {
    /// Maximum size of a chunk in bytes or a range of bytes
    #[builder(default, setter(into))]
    chunk_size: ChunkSize,
    #[builder(setter(custom))]
    language: SupportedLanguages,
}

impl CodeSplitterBuilder {
    /// Attempts to set the language for the `CodeSplitter`.
    ///
    /// # Arguments
    ///
    /// * `language` - A value that can be converted into `SupportedLanguages`.
    ///
    /// # Returns
    ///
    /// * `Result<Self>` - The builder instance with the language set, or an error if the language
    ///   is not supported.
    ///
    /// # Errors
    ///
    /// Errors if language is not supported
    pub fn try_language(mut self, language: impl TryInto<SupportedLanguages>) -> Result<Self> {
        self.language = Some(
            language
                .try_into()
                .ok()
                .context("Treesitter language not supported")?,
        );
        Ok(self)
    }
}

#[derive(Debug, Clone)]
/// Represents the size of a chunk, either as a fixed number of bytes or a range of bytes.
pub enum ChunkSize {
    Bytes(usize),
    Range(Range<usize>),
}

impl From<usize> for ChunkSize {
    /// Converts a `usize` into a `ChunkSize::Bytes` variant.
    fn from(size: usize) -> Self {
        ChunkSize::Bytes(size)
    }
}

impl From<Range<usize>> for ChunkSize {
    /// Converts a `Range<usize>` into a `ChunkSize::Range` variant.
    fn from(range: Range<usize>) -> Self {
        ChunkSize::Range(range)
    }
}

impl Default for ChunkSize {
    /// Provides a default value for `ChunkSize`, which is `ChunkSize::Bytes(DEFAULT_MAX_BYTES)`.
    fn default() -> Self {
        ChunkSize::Bytes(DEFAULT_MAX_BYTES)
    }
}

impl CodeSplitter {
    /// Creates a new `CodeSplitter` with the specified language and default chunk size.
    ///
    /// # Arguments
    ///
    /// * `language` - The programming language for which the code will be split.
    ///
    /// # Returns
    ///
    /// * `Self` - A new instance of `CodeSplitter`.
    pub fn new(language: SupportedLanguages) -> Self {
        Self {
            chunk_size: ChunkSize::default(),
            language,
        }
    }

    /// Creates a new builder for `CodeSplitter`.
    ///
    /// # Returns
    ///
    /// * `CodeSplitterBuilder` - A new builder instance for `CodeSplitter`.
    pub fn builder() -> CodeSplitterBuilder {
        CodeSplitterBuilder::default()
    }

    /// Keep a single unfinished range while descending into large syntax nodes.
    /// Skipping a node must never join text from opposite sides of the gap.
    fn chunk_node(
        &self,
        node: Node<'_>,
        source: &str,
        current: &mut Range<usize>,
        chunks: &mut Vec<Range<usize>>,
    ) {
        for child in node.children(&mut node.walk()) {
            let end = child.end_byte();
            if end - current.end > self.max_bytes() {
                if child.child_count() == 0 {
                    // A leaf (for example a long comment or string) has nothing to descend
                    // into, so split it by bytes instead of dropping it.
                    self.finish_chunk(current, chunks);
                    *current = current.end..end;
                    self.split_leaf(source, current, chunks);
                } else {
                    self.chunk_node(child, source, current, chunks);
                }
            } else {
                if end - current.start >= self.max_bytes() {
                    self.finish_chunk(current, chunks);
                }
                current.end = end;
            }
        }
    }

    /// Splits `current` into pieces of at most `max_bytes`, respecting utf8 character boundaries.
    /// The last piece stays in `current` so following nodes can be appended to it, unless it is a
    /// single character wider than the maximum, which is finished right away.
    fn split_leaf(&self, source: &str, current: &mut Range<usize>, chunks: &mut Vec<Range<usize>>) {
        while current.len() > self.max_bytes() {
            let mut cut = current.start + self.max_bytes();
            while !source.is_char_boundary(cut) {
                cut -= 1;
            }
            if cut == current.start {
                // A single character is larger than the maximum, keep it whole
                cut += source[current.start..]
                    .chars()
                    .next()
                    .map_or(1, char::len_utf8);
            }
            // Like elsewhere, pieces that are not larger than the minimum are discarded
            if cut - current.start > self.min_bytes() {
                chunks.push(current.start..cut);
            }
            current.start = cut;
        }
    }

    fn finish_chunk(&self, current: &mut Range<usize>, chunks: &mut Vec<Range<usize>>) {
        if current.len() > self.min_bytes() {
            chunks.push(current.clone());
        }
        current.start = current.end;
    }

    /// Splits the given code into chunks based on the chunk size.
    ///
    /// # Arguments
    ///
    /// * `code` - The source code to be split.
    ///
    /// # Returns
    ///
    /// * `Result<Vec<String>>` - A result containing a vector of code chunks as strings, or an
    ///   error if the code could not be parsed.
    ///
    /// # Errors
    ///
    /// Returns an error if the node cannot be found or fails to parse
    pub fn split(&self, code: &str) -> Result<Vec<String>> {
        Ok(self
            .language
            .support()
            .split_ranges(code, self)?
            .into_iter()
            .map(|range| code[range].to_owned())
            .collect())
    }

    pub(super) fn chunks(&self, code: &str) -> Result<Vec<CodeChunk>> {
        let support = self.language.support();
        let mut chunks: Vec<_> = support
            .split_ranges(code, self)?
            .into_iter()
            .map(|range| CodeChunk {
                offset: range.start,
                text: code[range].to_owned(),
                metadata: Metadata::default(),
            })
            .collect();
        support.annotate_chunks(code, &mut chunks)?;
        Ok(chunks)
    }

    pub(super) fn split_tree(&self, tree: &Tree, source: &str) -> Vec<Range<usize>> {
        let root = tree.root_node();
        if root.has_error() {
            tracing::warn!("Syntax error parsing code");
            return std::iter::once(0..source.len()).collect();
        }

        let mut chunks = Vec::new();
        let mut current = 0..0;
        self.chunk_node(root, source, &mut current, &mut chunks);
        self.finish_chunk(&mut current, &mut chunks);
        chunks
    }

    /// Returns the maximum number of bytes allowed in a chunk.
    ///
    /// # Returns
    ///
    /// * `usize` - The maximum number of bytes in a chunk.
    pub(super) fn max_bytes(&self) -> usize {
        match &self.chunk_size {
            ChunkSize::Bytes(size) => *size,
            ChunkSize::Range(range) => range.end,
        }
    }

    /// Returns the minimum number of bytes allowed in a chunk.
    ///
    /// # Returns
    ///
    /// * `usize` - The minimum number of bytes in a chunk.
    pub(super) fn min_bytes(&self) -> usize {
        if let ChunkSize::Range(range) = &self.chunk_size {
            range.start
        } else {
            0
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use indoc::indoc;

    #[test]
    fn test_split_single_chunk() {
        let code = "fn hello_world() {}";

        let splitter = CodeSplitter::new(SupportedLanguages::Rust);

        let chunks = splitter.split(code);

        assert_eq!(chunks.unwrap(), vec!["fn hello_world() {}"]);
    }

    #[test]
    fn test_chunk_lines() {
        let splitter = CodeSplitter::new(SupportedLanguages::Rust);

        let text = indoc! {r#"
            fn main() {
                println!("Hello");
                println!("World");
                println!("!");
            }
        "#};

        let chunks = splitter.split(text).unwrap();

        dbg!(&chunks);
        assert_eq!(chunks.len(), 1);
        assert_eq!(
            chunks[0],
            "fn main() {\n    println!(\"Hello\");\n    println!(\"World\");\n    println!(\"!\");\n}"
        );
    }

    #[test]
    fn test_max_bytes_limit() {
        let splitter = CodeSplitter::builder()
            .try_language(SupportedLanguages::Rust)
            .unwrap()
            .chunk_size(50)
            .build()
            .unwrap();

        let text = indoc! {r#"
            fn main() {
                println!("Hello, World!");
                println!("Goodbye, World!");
            }
        "#};
        let chunks = splitter.split(text).unwrap();

        assert!(chunks.iter().all(|chunk| chunk.len() <= 50));
        assert!(
            chunks
                .windows(2)
                .all(|pair| pair.iter().map(String::len).sum::<usize>() >= 50)
        );

        assert_eq!(
            chunks,
            vec![
                "fn main() {\n    println!(\"Hello, World!\");",
                "\n    println!(\"Goodbye, World!\");\n}",
            ]
        );
    }

    #[test]
    fn test_leaf_larger_than_max_bytes_is_not_dropped() {
        let splitter = CodeSplitter::builder()
            .try_language(SupportedLanguages::Python)
            .unwrap()
            .chunk_size(40)
            .build()
            .unwrap();

        let text = "x = 1\n# a comment that is longer than the maximum chunk size ééé\ny = 2\n";
        let chunks = splitter.split(text).unwrap();

        assert!(chunks.iter().all(|chunk| chunk.len() <= 40));
        assert_eq!(chunks.concat(), text.trim_end());
    }

    #[test]
    fn test_leaf_is_split_on_char_boundaries() {
        let splitter = CodeSplitter::builder()
            .try_language(SupportedLanguages::Python)
            .unwrap()
            .chunk_size(4)
            .build()
            .unwrap();

        let text = "#abcé€é\n";
        let chunks = splitter.split(text).unwrap();

        // Never splits inside a multibyte character, and nothing is lost
        assert_eq!(chunks.concat(), text.trim_end());
        assert!(
            chunks
                .iter()
                .all(|chunk| chunk.len() <= 4 || chunk.chars().count() == 1)
        );
    }

    #[test]
    fn test_oversized_character_leaf_keeps_chunk_invariant() {
        let splitter = CodeSplitter::builder()
            .try_language(SupportedLanguages::Python)
            .unwrap()
            .chunk_size(2)
            .build()
            .unwrap();

        let text = "#€\nx = 1\n";
        let chunks = splitter.split(text).unwrap();

        assert_eq!(chunks.concat(), text.trim_end());
    }

    #[test]
    fn test_leaf_pieces_respect_min_bytes() {
        let splitter = CodeSplitter::builder()
            .try_language(SupportedLanguages::Python)
            .unwrap()
            .chunk_size(39..40)
            .build()
            .unwrap();

        let text = format!("#{}€\n", "a".repeat(40));
        let chunks = splitter.split(&text).unwrap();

        // The first piece is kept, the short remainder is discarded like any short chunk
        assert_eq!(chunks, vec![format!("#{}", "a".repeat(39))]);
    }

    #[test]
    fn test_whitespace_only_text() {
        let splitter = CodeSplitter::builder()
            .try_language(SupportedLanguages::Python)
            .unwrap()
            .chunk_size(50)
            .build()
            .unwrap();

        let chunks = splitter.split("  \n\n").unwrap();
        assert!(chunks.is_empty(), "{chunks:?}");
    }

    #[test]
    fn test_empty_text() {
        let splitter = CodeSplitter::builder()
            .try_language(SupportedLanguages::Rust)
            .unwrap()
            .chunk_size(50)
            .build()
            .unwrap();

        let text = "";
        let chunks = splitter.split(text).unwrap();

        dbg!(&chunks);
        assert_eq!(chunks.len(), 0);
    }

    #[test]
    fn test_range_max() {
        let splitter = CodeSplitter::builder()
            .try_language(SupportedLanguages::Rust)
            .unwrap()
            .chunk_size(0..50)
            .build()
            .unwrap();

        let text = indoc! {r#"
            fn main() {
                println!("Hello, World!");
                println!("Goodbye, World!");
            }
        "#};
        let chunks = splitter.split(text).unwrap();
        assert_eq!(
            chunks,
            vec![
                "fn main() {\n    println!(\"Hello, World!\");",
                "\n    println!(\"Goodbye, World!\");\n}",
            ]
        );
    }

    #[test]
    fn test_range_min_and_max() {
        let splitter = CodeSplitter::builder()
            .try_language(SupportedLanguages::Rust)
            .unwrap()
            .chunk_size(20..50)
            .build()
            .unwrap();
        let text = indoc! {r#"
            fn main() {
                println!("Hello, World!");
                println!("Goodbye, World!");
            }
        "#};
        let chunks = splitter.split(text).unwrap();

        assert!(chunks.iter().all(|chunk| chunk.len() <= 50));
        assert!(
            chunks
                .windows(2)
                .all(|pair| pair.iter().map(String::len).sum::<usize>() > 50)
        );
        assert!(chunks.iter().all(|chunk| chunk.len() >= 20));

        assert_eq!(
            chunks,
            vec![
                "fn main() {\n    println!(\"Hello, World!\");",
                "\n    println!(\"Goodbye, World!\");\n}"
            ]
        );
    }

    #[test]
    fn test_on_self() {
        // read the current file
        let code = include_str!("splitter.rs");
        // try chunking with varying ranges of bytes, give me ten with different min and max
        let ranges = vec![
            10..200,
            50..100,
            100..150,
            150..200,
            200..250,
            250..300,
            300..350,
            350..400,
            400..450,
            450..500,
        ];

        for range in ranges {
            let min = range.start;
            let max = range.end;
            let splitter = CodeSplitter::builder()
                .try_language("rust")
                .unwrap()
                .chunk_size(range)
                .build()
                .unwrap();

            assert_eq!(splitter.min_bytes(), min);
            assert_eq!(splitter.max_bytes(), max);

            let chunks = splitter.split(code).unwrap();

            assert!(chunks.iter().all(|chunk| chunk.len() <= max));
            let chunk_pairs_that_are_smaller_than_max = chunks
                .windows(2)
                .filter(|pair| pair.iter().map(String::len).sum::<usize>() < max);
            assert!(
                chunk_pairs_that_are_smaller_than_max.clone().count() == 0,
                "max: {}, {} + {}, {:?}",
                max,
                chunk_pairs_that_are_smaller_than_max
                    .clone()
                    .next()
                    .unwrap()[0]
                    .len(),
                chunk_pairs_that_are_smaller_than_max
                    .clone()
                    .next()
                    .unwrap()[1]
                    .len(),
                chunk_pairs_that_are_smaller_than_max
                    .collect::<Vec<_>>()
                    .first()
            );
            assert!(chunks.iter().all(|chunk| chunk.len() >= min));

            assert!(
                chunks.iter().all(|chunk| chunk.len() >= min),
                "{:?}",
                chunks
                    .iter()
                    .filter(|chunk| chunk.len() < min)
                    .collect::<Vec<_>>()
            );
            assert!(
                chunks.iter().all(|chunk| chunk.len() <= max),
                "max = {}, chunks = {:?}",
                max,
                chunks
                    .iter()
                    .filter(|chunk| chunk.len() > max)
                    .collect::<Vec<_>>()
            );
        }

        // assert there are no nodes smaller than 10
    }
}
