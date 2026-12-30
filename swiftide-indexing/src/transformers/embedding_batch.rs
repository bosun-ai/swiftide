use std::collections::HashMap;

use swiftide_core::indexing::{EmbeddedField, IndexingStream, TextNode};

/// Model inputs and results are flat. Keep their order and the field count of
/// each node without allocating a separate list of keys per node.
pub(super) struct EmbeddingBatch {
    nodes: Vec<TextNode>,
    keys: Vec<EmbeddedField>,
    counts: Vec<usize>,
}

impl EmbeddingBatch {
    pub fn prepare(nodes: Vec<TextNode>) -> (Self, Vec<String>) {
        let mut inputs = Vec::with_capacity(nodes.len());
        let mut keys = Vec::with_capacity(nodes.len());
        let mut counts = Vec::with_capacity(nodes.len());
        for node in &nodes {
            let fields = node.as_embeddables();
            counts.push(fields.len());
            for (key, input) in fields {
                keys.push(key);
                inputs.push(input);
            }
        }
        (
            Self {
                nodes,
                keys,
                counts,
            },
            inputs,
        )
    }

    pub fn attach<V: Send + 'static>(
        self,
        embeddings: Vec<V>,
        assign: fn(&mut TextNode, Option<HashMap<EmbeddedField, V>>),
    ) -> IndexingStream<String> {
        let mut keys = self.keys.into_iter();
        let mut embeddings = embeddings.into_iter();
        IndexingStream::iter(self.nodes.into_iter().zip(self.counts).map(
            move |(mut node, count)| {
                let vectors = keys
                    .by_ref()
                    .take(count)
                    .map(|key| embeddings.next().map(|value| (key, value)))
                    .collect();
                assign(&mut node, vectors);
                Ok(node)
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::TryStreamExt;
    use swiftide_core::indexing::EmbedMode;

    #[tokio::test]
    async fn mixed_modes_keep_model_results_attached_to_the_right_node() {
        let mut rich = TextNode::new("two");
        rich.embed_mode = EmbedMode::Both;
        rich.metadata.insert("title", "second");
        let (batch, inputs) =
            EmbeddingBatch::prepare(vec![TextNode::new("one"), rich, TextNode::new("three")]);
        assert_eq!(
            inputs,
            ["\none", "title: second\ntwo", "two", "second", "\nthree"]
        );
        let nodes: Vec<_> = batch
            .attach(
                vec![vec![1.], vec![2.], vec![3.], vec![4.], vec![5.]],
                |node, v| node.vectors = v,
            )
            .try_collect()
            .await
            .unwrap();
        let vectors = nodes[1].vectors.as_ref().unwrap();
        assert_eq!(vectors[&EmbeddedField::Chunk], [3.]);
        assert_eq!(vectors[&EmbeddedField::Metadata("title".to_owned())], [4.]);
        assert_eq!(
            nodes[2].vectors.as_ref().unwrap()[&EmbeddedField::Combined],
            [5.]
        );
    }
}
