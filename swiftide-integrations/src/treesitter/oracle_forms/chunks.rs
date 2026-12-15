use std::ops::Range;

use anyhow::{Result, ensure};

use super::Module;
use crate::treesitter::support::{CodeChunk, ParsedSource};

/// JSON representation of [`Module`] in a Swiftide node's metadata.
pub const METADATA: &str = "Oracle Forms";

/// Range minima are a packing preference. A small input or an indivisible UTF-8 tail
/// must survive even when no partition can satisfy both limits.
pub(super) fn split(mut source: &str, min: usize, max: usize) -> Result<Vec<Range<usize>>> {
    ensure!(max > 0 && min <= max, "Invalid Oracle Forms chunk size");
    let mut chunks = Vec::new();
    let mut start = 0;
    while !source.is_empty() {
        let size = if min == 0 {
            max
        } else {
            source.len().div_ceil(source.len().div_ceil(max))
        };
        let end = source.floor_char_boundary(size);
        let end = if end < min {
            source
                .ceil_char_boundary(size)
                .min(source.floor_char_boundary(max))
        } else {
            end
        };
        ensure!(end > 0, "Chunk size cannot fit the next UTF-8 character");
        chunks.push(start..start + end);
        start += end;
        source = &source[end..];
    }
    Ok(chunks)
}

impl Module {
    // A reference may belong to a definition in an earlier chunk. Its original
    // owner and span must survive even when the XML attribute itself is split.
    pub(super) fn distribute(self, chunks: &mut [CodeChunk]) -> Result<()> {
        let mut parts: Vec<_> = chunks.iter().map(|_| Self::default()).collect();
        let index = |start| chunks.partition_point(|c| c.offset + c.text.len() <= start);
        for definition in self.definitions {
            parts[index(definition.span.start)]
                .definitions
                .push(definition);
        }
        for reference in self.references {
            parts[index(reference.span.start)]
                .references
                .push(reference);
        }
        for (chunk, part) in chunks.iter_mut().zip(parts) {
            chunk.metadata = part.metadata()?;
        }
        Ok(())
    }
}
