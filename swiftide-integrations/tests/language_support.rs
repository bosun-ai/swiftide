#![cfg(feature = "tree-sitter")]

use swiftide_integrations::treesitter::{
    CodeOutliner, CodeParser, CodeSplitter, SupportedLanguages,
};

#[test]
fn grammars_without_queries_can_still_parse_and_split_source() {
    let source = "int main() { return 0; }";
    let language = SupportedLanguages::C;
    let tree = CodeParser::from_language(language).parse(source).unwrap();
    assert_eq!(CodeSplitter::new(language).split(source).unwrap(), [source]);
    assert!(tree.references_and_definitions().is_err());
    assert!(CodeOutliner::new(language).outline(source).is_err());
}

#[test]
fn a_parsed_source_can_be_queried_after_the_parser_is_dropped() {
    let source = String::from("fn run() { run(); save(); }");
    let parsed = CodeParser::from_language(SupportedLanguages::Rust)
        .parse(&source)
        .unwrap();
    for _ in 0..2 {
        let symbols = parsed.references_and_definitions().unwrap();
        assert_eq!(symbols.definitions, ["run"]);
        assert_eq!(symbols.references, ["save"]);
    }
}

#[tokio::test]
async fn offsets_account_for_small_pieces_omitted_by_a_chunk_range() {
    use futures_util::TryStreamExt;
    use swiftide_core::{ChunkerTransformer, indexing::TextNode};
    use swiftide_integrations::treesitter::chunk_code::ChunkCode;

    let source = "fn a() {}\nfn process_orders() {}";
    let chunker =
        ChunkCode::try_for_language_and_chunk_size(SupportedLanguages::Rust, 10usize..25).unwrap();
    let chunks: Vec<_> = chunker
        .transform_node(TextNode::new(source))
        .await
        .try_collect()
        .await
        .unwrap();
    assert_eq!(chunks.len(), 1);
    let node = &chunks[0];
    assert_eq!(
        &source[node.offset..node.offset + node.chunk.len()],
        node.chunk
    );
}

#[tokio::test]
async fn repeated_javascript_keeps_its_own_offset_after_an_oversized_comment() {
    use futures_util::TryStreamExt;
    use swiftide_core::{ChunkerTransformer, indexing::TextNode};
    use swiftide_integrations::treesitter::chunk_code::ChunkCode;

    let comment = "/*\nlet x = 1;\n01234567890123456789\n*/";
    let source = format!("{comment}\nlet x = 1;");
    let chunker =
        ChunkCode::try_for_language_and_chunk_size(SupportedLanguages::Javascript, 20).unwrap();
    let chunks: Vec<_> = chunker
        .transform_node(TextNode::new(source))
        .await
        .try_collect()
        .await
        .unwrap();
    let last = chunks.last().unwrap();
    assert_eq!(last.chunk, "\nlet x = 1;");
    assert_eq!(last.offset, comment.len());
}
