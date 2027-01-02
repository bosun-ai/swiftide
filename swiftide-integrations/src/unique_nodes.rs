use std::collections::HashSet;

use swiftide_core::indexing::TextNode;
use uuid::Uuid;

/// Pairs every node with its id, keeping only the last node for each id.
///
/// Identical chunks of the same file share an id. A bulk upsert cannot write the same row twice,
/// so this leaves the node that would remain if the batch was stored one by one.
pub(crate) fn unique_nodes(nodes: &[TextNode]) -> Vec<(Uuid, &TextNode)> {
    let mut seen = HashSet::with_capacity(nodes.len());
    let mut unique = Vec::with_capacity(nodes.len());

    for node in nodes.iter().rev() {
        let id = node.id();
        if seen.insert(id) {
            unique.push((id, node));
        }
    }
    unique.reverse();

    unique
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_keeps_last_node_per_id_in_order() {
        let nodes = [
            TextNode::new("repeated")
                .with_metadata(("filter", "first"))
                .to_owned(),
            TextNode::new("other"),
            TextNode::new("repeated")
                .with_metadata(("filter", "last"))
                .to_owned(),
        ];

        let unique = unique_nodes(&nodes);

        assert_eq!(
            unique,
            vec![(nodes[1].id(), &nodes[1]), (nodes[2].id(), &nodes[2])]
        );
    }

    #[test]
    fn test_empty_batch() {
        assert!(unique_nodes(&[]).is_empty());
    }
}
