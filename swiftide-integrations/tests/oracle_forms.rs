#![cfg(feature = "tree-sitter")]

use swiftide_integrations::treesitter::SupportedLanguages;

#[test]
fn oracle_forms_is_opt_in() {
    assert_eq!(
        "oracle-forms".parse::<SupportedLanguages>().is_ok(),
        cfg!(feature = "tree-sitter-oracle-forms")
    );
}

#[cfg(feature = "tree-sitter-oracle-forms")]
mod forms {
    use super::*;
    use swiftide_integrations::treesitter::{CodeOutliner, CodeParser, CodeSplitter};

    #[test]
    fn exported_triggers_keep_their_item_and_reference_external_code() {
        let language = "OracleForms".parse::<SupportedLanguages>().unwrap();
        assert_eq!(language.file_extensions(), ["xml", "pld", "fmt"]);
        let source = r#"<Module xmlns="http://xmlns.oracle.com/Forms">
  <FormModule Name="Orders">
    <Block QueryDataSourceName="ORDER_ROWS" Name="Lines">
      <Item Name="Price">
        <Trigger Name="WHEN-VALIDATE-ITEM" TriggerText="IF :Lines.Price &lt; 0 THEN warn(:Other.Total); END IF;&#10;-- ignored(x)"/>
      </Item>
      <Item Name="Count">
        <Trigger Name="WHEN-VALIDATE-ITEM" TriggerText="Recalc(1);"/>
      </Item>
    </Block>
    <ProgramUnit Name="RECALC" ProgramUnitText="PROCEDURE Recalc IS BEGIN audit_pkg.save('fake(x)'); END;"/>
  </FormModule>
</Module>"#;
        let symbols = CodeParser::from_language(language)
            .parse(source)
            .unwrap()
            .references_and_definitions()
            .unwrap();
        assert_eq!(
            symbols.definitions,
            [
                "Lines",
                "Lines.Count",
                "Lines.Count.WHEN-VALIDATE-ITEM",
                "Lines.Price",
                "Lines.Price.WHEN-VALIDATE-ITEM",
                "Orders",
                "RECALC"
            ]
        );
        assert_eq!(
            symbols.references,
            [
                "Lines.Price",
                "ORDER_ROWS",
                "Other.Total",
                "Recalc",
                "audit_pkg.save",
                "warn"
            ]
        );
        let outline = CodeOutliner::new(language).outline(source).unwrap();
        assert!(outline.contains("WHEN-VALIDATE-ITEM"));
        assert!(!outline.contains("TriggerText"));
        assert!(!outline.contains("ProgramUnitText"));
        assert_eq!(
            CodeSplitter::new(language).split(source).unwrap().concat(),
            source
        );
    }

    #[test]
    fn ordinary_xml_has_no_forms_metadata() {
        let tree = CodeParser::from_language(SupportedLanguages::OracleForms)
            .parse(r#"<catalog><Item Name="unrelated"/></catalog>"#)
            .unwrap();
        let symbols = tree.references_and_definitions().unwrap();
        assert!(symbols.definitions.is_empty() && symbols.references.is_empty());
    }

    #[test]
    fn large_trigger_bodies_survive_chunking() {
        let body = "charge(:Lines.Price, '€');".repeat(150);
        let source = format!(
            r#"<FormModule Name="Orders"><Trigger Name="Save" TriggerText="{body}"/></FormModule>"#
        );
        let chunks = CodeSplitter::new(SupportedLanguages::OracleForms)
            .split(&source)
            .unwrap();
        assert_eq!(chunks.concat(), source);
        assert!(chunks.len() > 1);
    }

    fn symbols(source: &str) -> swiftide_integrations::treesitter::ReferencesAndDefinitions {
        CodeParser::from_language(SupportedLanguages::OracleForms)
            .parse(source)
            .unwrap()
            .references_and_definitions()
            .unwrap()
    }

    #[test]
    fn block_and_table_can_share_a_name_and_forms_can_escape_newlines_twice() {
        let names = symbols(
            r#"<Module><FormModule Name="Shop" MenuModule="sales_menu">
            <AttachedLibrary Name="DATES" LibraryLocation="dates"/>
            <Block Name="ORDERS" QueryDataSourceName="ORDERS">
              <Trigger Name="CHECK" TriggerText="-- ignored(x)&amp;#10;date_lov.get_date(sysdate);"/>
            </Block></FormModule></Module>"#,
        );
        assert_eq!(
            names.references,
            ["ORDERS", "date_lov.get_date", "dates", "sales_menu"]
        );
    }

    #[test]
    fn text_libraries_connect_qualified_calls_to_package_members() {
        let source = r"package dates is
 procedure show_day(p_day date);
end;
package body dates is
 -- procedure absent;
 procedure show_day(p_day date) is
 begin
   message('function fake()');
   audit.log(p_day);
   return (p_day);
 end;
end;
";
        let names = symbols(source);
        assert_eq!(names.definitions, ["dates", "dates.show_day"]);
        assert_eq!(names.references, ["audit.log", "message"]);
        let language = SupportedLanguages::OracleForms;
        let outline = CodeOutliner::new(language).outline(source).unwrap();
        assert!(outline.contains("dates.show_day"));
        assert!(!outline.contains("message"));
        assert_eq!(
            CodeSplitter::new(language).split(source).unwrap().concat(),
            source
        );
    }

    #[test]
    fn text_forms_follow_object_parents_for_item_triggers() {
        let source = r#"DESCRIBE FRM50_IDFO
  IDFOS_OID NUMBER
END
DEFINE  FRM50_IDFO
BEGIN
  IDFOS_OID = 1
  IDFOS_NAM = <<"Shop">>
  IDFOS_TYP = 22
  IDFOS_POI = 0
END
DEFINE  FRM50_IDFO
BEGIN
  IDFOS_OID = 4
  IDFOS_NAM = <<"Orders">>
  IDFOS_TYP = 7
  IDFOS_POI = 1
END
DEFINE  FRM50_IDFO
BEGIN
  IDFOS_OID = 5
  IDFOS_NAM = <<"Total">>
  IDFOS_TYP = 30
  IDFOS_POI = 4
END
DEFINE  FRM50_IDFO
BEGIN
  IDFOS_OID = 6
  IDFOS_NAM = <<"CHECK">>
  IDFOS_TYP = 68
  IDFOS_POI = 5
END"#;
        let names = symbols(source);
        assert_eq!(
            names.definitions,
            ["Orders", "Orders.Total", "Orders.Total.CHECK", "Shop"]
        );
    }

    #[test]
    fn unknown_entities_and_sql_keywords_do_not_hide_other_symbols() {
        let names = symbols(
            r#"<FormModule Name="Shop">
          <Trigger Name="Check" TriggerText="-- &nbsp;"/>
          <Trigger Name="Load" TriggerText="IF EXISTS (SELECT x FROM (SELECT f(1) FROM t) WHERE (n = 1)) THEN show_row(1); END IF;"/>
        </FormModule>"#,
        );
        assert_eq!(names.definitions, ["Shop", "Shop.Check", "Shop.Load"]);
        assert_eq!(names.references, ["f", "show_row", "t"]);
    }

    #[test]
    fn long_triggers_keep_their_tail_with_a_chunk_size_range() {
        let source = format!(
            r#"<FormModule Name="Shop"><Trigger Name="Load" TriggerText="{}"/></FormModule>"#,
            "a".repeat(2100)
        );
        let chunks = CodeSplitter::builder()
            .try_language("oracle-forms")
            .unwrap()
            .chunk_size(200..1000)
            .build()
            .unwrap()
            .split(&source)
            .unwrap();
        assert_eq!(chunks.concat(), source);
        assert!(chunks.iter().all(|c| (200..=1000).contains(&c.len())));
    }
}
