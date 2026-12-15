#![cfg(feature = "tree-sitter")]

use swiftide_integrations::treesitter::SupportedLanguages;

#[test]
fn cobol_is_opt_in() {
    assert_eq!(
        "COBOL".parse::<SupportedLanguages>().is_ok(),
        cfg!(feature = "tree-sitter-cobol")
    );
}

#[cfg(feature = "tree-sitter-cobol")]
mod cobol {
    use super::*;
    use swiftide_integrations::treesitter::{CodeOutliner, CodeParser, CodeSplitter};

    #[test]
    fn decimals_do_not_start_data_declarations() {
        let source = ">>source free
identification division.
program-id. Billing.
data division.
working-storage section.
01 rate pic 9v99.
05 cents pic 99.
procedure division.
move 0.05 to rate.
move -0.05 to rate.
move .05 to rate.
multiply rate by 1.15 giving rate.";
        let symbols = CodeParser::from_language(SupportedLanguages::Cobol)
            .parse(source)
            .unwrap()
            .references_and_definitions()
            .unwrap();
        assert_eq!(symbols.definitions, ["Billing", "cents", "rate"]);
    }

    #[test]
    fn free_format_distinguishes_named_and_inline_perform_and_literal_calls() {
        let language = "cobol".parse::<SupportedLanguages>().unwrap();
        assert_eq!(language.file_extensions(), ["cob", "cbl", "cpy"]);
        let source = r#"       >>SOURCE FORMAT IS FREE
identification division.
program-id. Sales.
data division.
working-storage section.
copy "Account.cpy".
procedure division.
Main.
    perform check-total
    perform until done
        call "Charge"
    end-perform
    call dynamic-name
    display "call 'Fake'" *> perform skipped
    stop run.
Check-Total.
    perform External-Check."#;
        let symbols = CodeParser::from_language(language)
            .parse(source)
            .unwrap()
            .references_and_definitions()
            .unwrap();
        assert_eq!(symbols.definitions, ["Check-Total", "Main", "Sales"]);
        assert_eq!(
            symbols.references,
            ["Account.cpy", "Charge", "External-Check"]
        );
        let outline = CodeOutliner::new(language).outline(source).unwrap();
        assert!(outline.contains("Check-Total."));
        assert!(!outline.contains("Charge"));
        assert_eq!(
            CodeSplitter::new(language).split(source).unwrap().concat(),
            source
        );
    }

    #[test]
    fn fixed_format_honors_sequence_numbers_comments_and_the_identification_area() {
        let source = format!(
            "000100 IDENTIFICATION DIVISION.\n000200 PROGRAM-ID. ACCOUNTS.\n000300 PROCEDURE DIVISION.\n  ******************\n000400*    CALL 'COMMENT'.\n000500 RUN-IT SECTION.\n{:<72}CALL 'X'",
            "000600     CALL 'POST'."
        );
        let symbols = CodeParser::from_language(SupportedLanguages::Cobol)
            .parse(&source)
            .unwrap()
            .references_and_definitions()
            .unwrap();
        assert_eq!(symbols.definitions, ["ACCOUNTS", "RUN-IT"]);
        assert_eq!(symbols.references, ["POST"]);
    }

    #[test]
    fn copybook_fields_and_includes_are_available_without_a_program_header() {
        let source = "01 CUSTOMER-ROW.\n  05 CUST-ID PIC 9(8).\nCOPY BOOKNAME.";
        let symbols = CodeParser::from_language(SupportedLanguages::Cobol)
            .parse(source)
            .unwrap()
            .references_and_definitions()
            .unwrap();
        assert_eq!(symbols.definitions, ["CUST-ID", "CUSTOMER-ROW"]);
        assert_eq!(symbols.references, ["BOOKNAME"]);
    }

    #[test]
    fn chunks_keep_the_original_bytes_across_long_lines() {
        let source = "       >>source free\r\ndisplay '€€€€€€€€€€€€€€€€€€'.\r\n";
        let chunks = CodeSplitter::builder()
            .try_language("cobol")
            .unwrap()
            .chunk_size(17usize)
            .build()
            .unwrap()
            .split(source)
            .unwrap();
        assert_eq!(chunks.concat(), source);
        assert!(chunks.iter().all(|chunk| chunk.len() <= 17));
    }

    #[test]
    fn free_format_keeps_calls_past_the_fixed_right_margin() {
        let source = ">>source free\nidentification division.\nprogram-id. Orders.\nprocedure division.\nif total greater than 100 and account-status equal 'active' then call 'Invoice' end-if.";
        let symbols = CodeParser::from_language(SupportedLanguages::Cobol)
            .parse(source)
            .unwrap()
            .references_and_definitions()
            .unwrap();
        assert_eq!(symbols.references, ["Invoice"]);
    }

    #[test]
    fn file_sections_and_dialect_statements_keep_their_dependencies() {
        let source = r#">>source free
identification division.
program-id. Billing.
environment division.
input-output section.
file-control.
copy "select.cob".
data division.
file section.
copy "bills.cob".
working-storage section.
01 bill-count pic 9.
procedure division.
do-work section.
    perform validate-bill
    call 'validate-bill'
    stop run.
validate-bill section.
    exit section."#;
        let symbols = CodeParser::from_language(SupportedLanguages::Cobol)
            .parse(source)
            .unwrap()
            .references_and_definitions()
            .unwrap();
        assert_eq!(
            symbols.definitions,
            ["Billing", "bill-count", "do-work", "validate-bill"]
        );
        assert_eq!(
            symbols.references,
            ["bills.cob", "select.cob", "validate-bill"]
        );
    }

    #[test]
    fn file_description_copybooks_declare_records_and_fields() {
        let symbols = CodeParser::from_language(SupportedLanguages::Cobol)
            .parse("fd Customer-File.\n01 Customer-Row.\n  03 Account-Id pic 9.")
            .unwrap()
            .references_and_definitions()
            .unwrap();
        assert_eq!(
            symbols.definitions,
            ["Account-Id", "Customer-File", "Customer-Row"]
        );
    }
}

#[cfg(feature = "tree-sitter-cobol")]
#[tokio::test]
async fn later_chunks_inherit_source_format_without_changing_original_text() {
    use futures_util::TryStreamExt;
    use swiftide_core::{ChunkerTransformer, Transformer, indexing::TextNode};
    use swiftide_integrations::treesitter::{
        chunk_code::ChunkCode,
        metadata_refs_defs_code::{MetadataRefsDefsCode, NAME_DEFINITIONS, NAME_REFERENCES},
    };
    let split = ChunkCode::try_for_language_and_chunk_size(SupportedLanguages::Cobol, 120).unwrap();
    let meta = MetadataRefsDefsCode::try_from_language(SupportedLanguages::Cobol).unwrap();
    let padding = " ".repeat(74);
    let source = format!(
        "       >>SOURCE FORMAT FREE\nidentification division.\nprogram-id. Ledger.\n*> ledger totals\nprocedure division.\n      display-totals.\n{padding}call 'POST'.\n       >>SOURCE FORMAT FIXED\n000100     CALL 'KEEP'.\n{padding}CALL 'IGNORE'.\n"
    );
    let chunks: Vec<_> = split
        .transform_node(TextNode::new(source.clone()))
        .await
        .try_collect()
        .await
        .unwrap();
    assert!(chunks.len() > 2);
    let mut defs = Vec::new();
    let mut refs = Vec::new();
    for chunk in chunks {
        assert_eq!(
            source[chunk.offset..chunk.offset + chunk.chunk.len()],
            chunk.chunk
        );
        assert!(
            chunk
                .as_embeddables()
                .iter()
                .all(|(_, text)| !text.contains("COBOL layout"))
        );
        assert!(chunk.metadata.get(NAME_REFERENCES).is_some());
        assert!(chunk.metadata.get(NAME_DEFINITIONS).is_some());
        let encoded = serde_json::to_vec(&chunk).unwrap();
        let restored: TextNode = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(restored, chunk);
        let node = meta.transform_node(restored).await.unwrap();
        assert!(node.metadata.get("COBOL layout").is_none());
        for (key, names) in [(NAME_DEFINITIONS, &mut defs), (NAME_REFERENCES, &mut refs)] {
            if let Some(value) = node.metadata.get(key) {
                names.extend(
                    value
                        .as_str()
                        .unwrap()
                        .split_terminator(',')
                        .map(str::to_owned),
                );
            }
        }
    }
    assert!(defs.contains(&"display-totals".to_owned()), "{defs:?}");
    assert_eq!(refs, ["POST", "KEEP"]);
}

#[cfg(feature = "tree-sitter-cobol")]
#[tokio::test]
async fn a_fixed_line_keeps_its_indicator_and_margin_when_cut_into_fragments() {
    use futures_util::TryStreamExt;
    use swiftide_core::{ChunkerTransformer, indexing::TextNode};
    use swiftide_integrations::treesitter::{
        chunk_code::ChunkCode, metadata_refs_defs_code::NAME_REFERENCES,
    };

    let source = format!(
        "000100 {padding}DISPLAY 'X'. CALL 'KEEP'.{tail}CALL 'MARGIN'.\n000200*{padding}DISPLAY 'Y'. CALL 'COMMENT'.\n",
        padding = " ".repeat(23),
        tail = " ".repeat(20)
    );
    let chunker =
        ChunkCode::try_for_language_and_chunk_size(SupportedLanguages::Cobol, 24).unwrap();
    let chunks: Vec<_> = chunker
        .transform_node(TextNode::new(source.clone()))
        .await
        .try_collect()
        .await
        .unwrap();
    let mut calls = Vec::new();
    for chunk in &chunks {
        assert!(chunk.chunk.len() <= 24);
        assert!(source[chunk.offset..].starts_with(&chunk.chunk));
        calls.extend(
            chunk
                .metadata
                .get(NAME_REFERENCES)
                .unwrap()
                .as_str()
                .unwrap()
                .split_terminator(','),
        );
    }
    assert_eq!(calls, ["KEEP"]);
}

#[cfg(feature = "tree-sitter-cobol")]
#[tokio::test]
async fn derived_nodes_do_not_inherit_their_parents_calls() {
    use futures_util::TryStreamExt;
    use swiftide_core::{ChunkerTransformer, Transformer, indexing::TextNode};
    use swiftide_integrations::treesitter::{
        chunk_code::ChunkCode,
        metadata_refs_defs_code::{MetadataRefsDefsCode, NAME_REFERENCES},
    };
    let chunker = ChunkCode::try_for_language(SupportedLanguages::Cobol).unwrap();
    let transformer = MetadataRefsDefsCode::try_from_language(SupportedLanguages::Cobol).unwrap();
    let parent = chunker
        .transform_node(TextNode::new("CALL 'A'.\nCALL 'B'."))
        .await
        .try_next()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(parent.metadata.get(NAME_REFERENCES).unwrap(), "A,B");
    let children = parent.into_chunks(["CALL 'A'.", "CALL 'B'.", "STOP RUN."].map(str::to_owned));
    for (child, expected) in children.zip(["A", "B", ""]) {
        let node = transformer.transform_node(child).await.unwrap();
        assert_eq!(
            node.metadata
                .get(NAME_REFERENCES)
                .and_then(|v| v.as_str())
                .unwrap_or_default(),
            expected
        );
    }
}
