#![cfg(feature = "tree-sitter-oracle-forms")]

use futures_util::TryStreamExt;
use serde::Deserialize;
use swiftide_core::{ChunkerTransformer, Transformer, indexing::TextNode};
use swiftide_integrations::treesitter::oracle_forms::{METADATA, Module, ReferenceKind as Kind};
use swiftide_integrations::treesitter::{
    CodeParser, CodeSplitter, SupportedLanguages,
    chunk_code::ChunkCode,
    metadata_refs_defs_code::{MetadataRefsDefsCode, NAME_DEFINITIONS, NAME_REFERENCES},
};

const LANG: SupportedLanguages = SupportedLanguages::OracleForms;
const FORM: &str = r#"<FormModule Name="Shop">
<Block Name="Lines">
<Item Name="Price"/>
<Item Name="Total" Formula=":Lines.Price * :Lines.Qty"/>
<Trigger Name="Save" TriggerText="-- tax €&amp;#10;:Lines.Price := 1; COMMIT_FORM; OPEN_FORM('Orders');"/>
</Block>
</FormModule>"#;

#[test]
fn forms_retain_business_dependencies() {
    let names = CodeParser::from_language(LANG)
        .parse(FORM)
        .unwrap()
        .references_and_definitions()
        .unwrap();
    for target in ["Lines.Price", "Lines.Qty", "COMMIT_FORM", "Orders"] {
        assert!(
            names.references.iter().any(|name| name == target),
            "{target} missing from {:?}",
            names.references
        );
    }
}

#[tokio::test]
async fn metadata_survives_splitting_in_the_middle_of_an_attribute() {
    let split = ChunkCode::try_for_language_and_chunk_size(LANG, 37).unwrap();
    let meta = MetadataRefsDefsCode::try_from_language(LANG).unwrap();
    let chunks: Vec<_> = split
        .transform_node(TextNode::new(FORM.to_owned()))
        .await
        .try_collect()
        .await
        .unwrap();
    let mut actual = Module::default();
    let mut defs = Vec::new();
    let mut refs = Vec::new();
    let mut offset = 0;
    for chunk in chunks {
        let node = meta.transform_node(chunk).await.unwrap();
        assert_eq!(node.offset, offset);
        offset += node.chunk.len();
        let data = Module::deserialize(node.metadata.get(METADATA).unwrap()).unwrap();
        assert!(
            data.references
                .iter()
                .all(|r| (node.offset..offset).contains(&r.span.start))
        );
        actual.definitions.extend(data.definitions);
        actual.references.extend(data.references);
        for (key, names) in [(NAME_DEFINITIONS, &mut defs), (NAME_REFERENCES, &mut refs)] {
            if let Some(value) = node.metadata.get(key) {
                names.extend(value.as_str().unwrap().split(',').map(str::to_owned));
            }
        }
    }
    assert_eq!(offset, FORM.len());
    assert_eq!(actual, Module::parse(FORM).unwrap());
    assert!(defs.contains(&"Lines.Save".to_owned()));
    assert!(refs.contains(&"Orders".to_owned()));
}

#[test]
fn chunk_ranges_preserve_multibyte_tails_and_reject_impossible_sizes() {
    let split = |range| {
        CodeSplitter::builder()
            .try_language(LANG)
            .unwrap()
            .chunk_size(range)
            .build()
            .unwrap()
    };
    let source = "€".repeat(7);
    let chunks = split(4usize..10).split(&source).unwrap();
    assert_eq!(chunks.concat(), source);
    assert!(chunks.iter().all(|s| (4..=10).contains(&s.len())));
    assert!(split(0usize..2).split(&source).is_err());
    assert!(split(0usize..0).split("abc").is_err());
}

fn targets(module: &Module, owner: &str, kind: Kind) -> Vec<String> {
    module
        .references
        .iter()
        .filter(|r| r.owner == owner && r.kind == kind)
        .map(|r| r.target.clone())
        .collect()
}

#[test]
fn customer_validation_preserves_read_write_and_query_locations_after_xml_decoding() {
    let source = r#"<FormModule Name="Orders">
        <Block Name="Lines"><Item Name="Customer">
          <Trigger Name="Validate" TriggerText="-- € &amp; &unknown;&amp;#10;SELECT C.Name, E.Id INTO :Lines.Name, :Lines.Rep FROM Customers C, Employees E WHERE C.Id = :Lines.Customer; IF :Lines.Total &lt; 0 THEN :Lines.Price := 0; END IF;"/>
        </Item></Block>
    </FormModule>"#;
    let m = Module::parse(source).unwrap();
    let owner = "Lines.Customer.Validate";
    assert_eq!(
        targets(&m, owner, Kind::Write),
        ["Lines.Name", "Lines.Rep", "Lines.Price"]
    );
    assert_eq!(
        targets(&m, owner, Kind::Read),
        ["Lines.Customer", "Lines.Total"]
    );
    assert_eq!(targets(&m, owner, Kind::Table), ["Customers", "Employees"]);
    assert_eq!(
        targets(&m, owner, Kind::Column),
        ["Customers.Name", "Employees.Id", "Customers.Id"]
    );
    let price = m
        .references
        .iter()
        .find(|r| r.target == "Lines.Price")
        .unwrap();
    assert_eq!(&source[price.span.clone()], ":Lines.Price");
    assert!(source[price.owner_start..].starts_with("Validate"));
}

#[test]
fn a_menu_dispatch_and_a_bare_call_keep_their_owners() {
    let menu = Module::parse(
        r#"<MenuModule Name="Main"><Menu Name="File">
        <MenuItem Name="Save" MenuItemCode="DO_KEY(&apos;COMMIT_FORM&apos;);"/>
        </Menu></MenuModule>"#,
    )
    .unwrap();
    assert_eq!(targets(&menu, "File.Save", Kind::Key), ["COMMIT_FORM"]);
    let m = Module::parse(FORM).unwrap();
    assert_eq!(
        targets(&m, "Lines.Save", Kind::Call),
        ["COMMIT_FORM", "OPEN_FORM"]
    );
    assert_eq!(targets(&m, "Lines.Save", Kind::Form), ["Orders"]);
    assert_eq!(
        targets(&m, "Lines.Total", Kind::Read),
        ["Lines.Price", "Lines.Qty"]
    );
}

#[test]
fn joins_formulas_and_queries_are_dependencies_of_the_declaring_object() {
    let m=Module::parse(r#"<FormModule Name="Shop">
        <Block Name="Lines">
            <Item Name="Total" SummaryItemName="LineTotal" SummaryBlockName="Lines" SummaryFunction="Sum"/>
            <Relation Name="Orders_Lines" JoinCondition="Orders.ID = Lines.Order_ID" DetailBlock="Lines"/>
            <Trigger Name="Add" TriggerText="SELECT Line_ID.nextval INTO :Lines.ID FROM SYS.DUAL;"/>
        </Block>
        <RecordGroup Name="PriceList" RecordGroupQuery="select name, id from products order by name"/>
        <Canvas Name="Main"/><Window Name="Main"/>
        </FormModule>"#).unwrap();
    assert_eq!(
        targets(&m, "Lines.Total", Kind::Summary),
        ["Lines.LineTotal"]
    );
    assert_eq!(targets(&m, "Lines.Total", Kind::Call), ["Sum"]);
    assert_eq!(
        targets(&m, "Orders_Lines", Kind::Read),
        ["Orders.ID", "Lines.Order_ID"]
    );
    assert_eq!(targets(&m, "Orders_Lines", Kind::Block), ["Lines"]);
    assert_eq!(targets(&m, "Lines.Add", Kind::Sequence), ["Line_ID"]);
    assert_eq!(targets(&m, "PriceList", Kind::Table), ["products"]);
    let objects: Vec<_> = m.definitions.iter().filter(|d| d.name == "Main").collect();
    assert_eq!(objects.len(), 2);
    assert_ne!(objects[0].span, objects[1].span);
    assert_ne!(objects[0].kind, objects[1].kind);
}

#[test]
fn dynamic_targets_comments_and_sql_keywords_are_not_calls() {
    let m=Module::parse(r#"<FormModule Name="Shop">
        <Trigger Name="Open" TriggerText="CALL_FORM('pre' || v); GO_FORM(v); -- NEW_FORM('fake')&#10; GO_BLOCK('Lines'); SHOW_ALERT('Invalid');"/>
        <Trigger Name="Load" TriggerText="SELECT name FROM customers WHERE (id IN (1,2)) UNION (SELECT name FROM clients); SELECT id FROM a JOIN b USING (id);"/>
        </FormModule>"#).unwrap();
    assert!(targets(&m, "Shop.Open", Kind::Form).is_empty());
    assert_eq!(targets(&m, "Shop.Open", Kind::Block), ["Lines"]);
    assert_eq!(targets(&m, "Shop.Open", Kind::Alert), ["Invalid"]);
    assert!(targets(&m, "Shop.Load", Kind::Call).is_empty());
}

#[test]
fn cursor_arguments_and_column_aliases_are_not_external_dependencies() {
    let m=Module::parse(r#"<FormModule Name="Shop"><ProgramUnit Name="Load" ProgramUnitText="procedure Load is cursor items(p_id number) is select name label, id from product where id = p_id; begin for row in items(5) loop render(row); end loop; end;"/></FormModule>"#).unwrap();
    assert_eq!(targets(&m, "Load", Kind::Call), ["render"]);
    assert_eq!(
        targets(&m, "Load", Kind::Column),
        ["product.name", "product.id", "product.id"]
    );
}

#[test]
fn navigation_and_qualified_calls_link_to_unambiguous_exports() {
    use swiftide_integrations::treesitter::oracle_forms::links;
    let shop=Module::parse(r#"<FormModule Name="Shop" MenuModule="Bar">
        <AttachedLibrary Name="Calendar" LibraryLocation="cal.pll"/>
        <Trigger Name="Choose" TriggerText="OPEN_FORM('Orders'); dates.show_day; GO_FORM('Missing');"/>
        </FormModule>"#).unwrap();
    let orders = Module::parse(r#"<FormModule Name="ORDERS"/>"#).unwrap();
    let menu = Module::parse(r#"<MenuModule Name="Bar"/>"#).unwrap();
    let dates=Module::parse("package dates is procedure show_day; end; package body dates is procedure show_day is begin null; end; end;").unwrap();
    let exports = [
        ("shop.xml", &shop),
        ("orders.xml", &orders),
        ("bar.xml", &menu),
        ("cal.pld", &dates),
    ];
    let linked = links(exports);
    let destinations: Vec<_> = linked
        .iter()
        .map(|l| {
            (
                l.reference.owner.as_str(),
                l.target_file,
                l.definition.name.as_str(),
            )
        })
        .collect();
    assert_eq!(
        destinations,
        [
            ("Shop", "bar.xml", "Bar"),
            ("Shop.Choose", "orders.xml", "ORDERS"),
            ("Shop.Choose", "cal.pld", "dates.show_day")
        ]
    );

    let ambiguous = links([
        ("shop.xml", &shop),
        ("orders.xml", &orders),
        ("old.xml", &orders),
        ("other.pld", &dates),
    ]);
    assert!(ambiguous.is_empty());
}

#[tokio::test]
async fn splitting_an_indexed_document_does_not_inherit_the_whole_files_symbols() {
    let meta = MetadataRefsDefsCode::try_from_language(LANG).unwrap();
    let mut node = TextNode::new(FORM);
    node.metadata.insert("project", "Shop");
    let indexed = meta.transform_node(node).await.unwrap();
    let split = ChunkCode::try_for_language_and_chunk_size(LANG, 37).unwrap();
    let chunks: Vec<_> = split
        .transform_node(indexed)
        .await
        .try_collect()
        .await
        .unwrap();

    for chunk in chunks {
        let node = meta.transform_node(chunk).await.unwrap();
        assert_eq!(node.metadata.get("project").unwrap(), "Shop");
        let part = Module::deserialize(node.metadata.get(METADATA).unwrap()).unwrap();
        for (key, empty) in [
            (NAME_DEFINITIONS, part.definitions.is_empty()),
            (NAME_REFERENCES, part.references.is_empty()),
        ] {
            let names = node
                .metadata
                .get(key)
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            assert_eq!(names.is_empty(), empty, "wrong {key} at {}", node.offset);
        }
    }
}
